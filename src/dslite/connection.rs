//! One websocket to DSLite, with pipelined calls.
//!
//! A writer task sends requests as callers make them and a reader task
//! matches replies to callers by id, so concurrent calls overlap on the
//! wire. While a target runs, one memory access has several milliseconds of
//! latency but pipelined accesses complete about every millisecond.

use std::collections::HashMap;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::DsliteError;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Arguments for a command that takes none: serialises as `[]`.
pub const NO_ARGS: [(); 0] = [];

/// Events buffered per subscriber before the slowest one starts losing them.
pub const EVENT_BUFFER: usize = 64;

/// An unsolicited message, such as `targetState.changed` or `gelOutput`.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub name: String,
    pub data: Value,
}

/// A connection to the DSLite root module or to one core. Clones share the
/// connection; calls from any clone are pipelined.
#[derive(Clone, Debug)]
pub struct Connection {
    shared: Arc<Shared>,
    outgoing: mpsc::UnboundedSender<Message>,
    closed: watch::Receiver<Option<Arc<str>>>,
}

#[derive(Debug)]
struct Shared {
    next_id: AtomicU64,
    state: Mutex<State>,
    closed: watch::Sender<Option<Arc<str>>>,
}

#[derive(Debug)]
enum State {
    Open {
        pending: HashMap<u64, Pending>,
        events: broadcast::Sender<Event>,
    },
    Closed {
        reason: Arc<str>,
    },
}

#[derive(Debug)]
struct Pending {
    command: String,
    reply: oneshot::Sender<Result<Value, DsliteError>>,
}

impl Connection {
    /// Connects to a DSLite module on `port`. The root module has no
    /// subprotocol; cores use the one returned by `createSubModule`.
    pub async fn connect(port: u16, subprotocol: Option<&str>) -> Result<Self, DsliteError> {
        let connect_error = |source| DsliteError::Connect {
            port,
            source: Box::new(source),
        };
        let mut request = format!("ws://127.0.0.1:{port}")
            .into_client_request()
            .map_err(connect_error)?;
        if let Some(subprotocol) = subprotocol {
            let value = HeaderValue::from_str(subprotocol)
                .map_err(|_| DsliteError::Subprotocol(subprotocol.to_owned()))?;
            request
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", value);
        }
        // Nagle's algorithm would hold back small pipelined requests.
        let (socket, _) = tokio_tungstenite::connect_async_with_config(request, None, true)
            .await
            .map_err(connect_error)?;
        let (sink, stream) = socket.split();
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (closed_tx, closed) = watch::channel(None);
        let shared = Arc::new(Shared {
            next_id: AtomicU64::new(0),
            state: Mutex::new(State::Open {
                pending: HashMap::new(),
                events,
            }),
            closed: closed_tx,
        });
        let (outgoing, requests) = mpsc::unbounded_channel();
        tokio::spawn(send(Arc::clone(&shared), sink, requests));
        tokio::spawn(receive(Arc::clone(&shared), stream));
        Ok(Self {
            shared,
            outgoing,
            closed,
        })
    }

    /// Sends a command and returns its reply, to await. `args` must
    /// serialise to a JSON array: a tuple such as `(address, count)`, or
    /// [`NO_ARGS`]. Use `serde::de::IgnoredAny` for replies without useful
    /// data.
    ///
    /// The request is queued when `call` is made, not when the reply is
    /// first polled, so requests reach DSLite in the order of the calls.
    pub fn call<T: DeserializeOwned>(&self, command: &str, args: impl Serialize) -> Reply<T> {
        let state = match self.send(command, args) {
            Ok((id, replied)) => Waiting::Sent {
                shared: Arc::clone(&self.shared),
                id,
                replied,
                _open: self.outgoing.clone(),
            },
            Err(err) => Waiting::Failed(Some(err)),
        };
        Reply {
            command: command.to_owned(),
            state,
            _value: PhantomData,
        }
    }

    fn send(
        &self,
        command: &str,
        args: impl Serialize,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, DsliteError>>), DsliteError> {
        #[derive(Serialize)]
        struct Request<'a, A> {
            id: u64,
            command: &'a str,
            data: A,
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let text = serde_json::to_string(&Request {
            id,
            command,
            data: args,
        })
        .map_err(|source| DsliteError::Encode {
            command: command.to_owned(),
            source,
        })?;
        let (reply, replied) = oneshot::channel();
        match &mut *self.shared.state() {
            State::Open { pending, .. } => {
                pending.insert(
                    id,
                    Pending {
                        command: command.to_owned(),
                        reply,
                    },
                );
            }
            State::Closed { reason } => return Err(DsliteError::Closed(reason.to_string())),
        }
        if self.outgoing.send(Message::text(text)).is_err() {
            self.shared.forget(id);
            return Err(self.shared.closed_error());
        }
        Ok((id, replied))
    }

    /// Events received from now on. A subscriber that falls more than
    /// [`EVENT_BUFFER`] events behind loses the oldest; the receiver reports
    /// closed when the connection ends.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        match &*self.shared.state() {
            State::Open { events, .. } => events.subscribe(),
            State::Closed { .. } => broadcast::channel(1).1,
        }
    }

    /// Waits until the connection ends and returns why.
    pub async fn closed(&self) -> Arc<str> {
        let mut closed = self.closed.clone();
        // The sender lives in `Shared`, which this handle keeps alive, so the
        // wait only ends once a reason is set.
        match closed.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap_or_else(|| Arc::from("closed")),
            Err(_) => Arc::from("closed"),
        }
    }

    /// Whether the connection has ended. Set before outstanding calls are
    /// failed, so a call that failed because of it sees it set.
    pub fn is_closed(&self) -> bool {
        matches!(*self.shared.state(), State::Closed { .. })
    }

    /// Closes the connection for every clone and waits until it has ended.
    /// Outstanding calls fail with [`DsliteError::Closed`].
    pub async fn close(&self) {
        let _ = self.outgoing.send(Message::Close(None));
        self.closed().await;
    }
}

/// The reply to a [`Connection::call`], decoded as `T`. Dropping it
/// abandons the reply, but DSLite still runs the command, which was sent
/// when the call was made.
#[must_use = "the command is sent either way; await the reply to see its result"]
pub struct Reply<T> {
    command: String,
    state: Waiting,
    _value: PhantomData<fn() -> T>,
}

enum Waiting {
    /// The request never left; the error is taken when polled.
    Failed(Option<DsliteError>),
    Sent {
        shared: Arc<Shared>,
        id: u64,
        replied: oneshot::Receiver<Result<Value, DsliteError>>,
        /// Keeps the connection open until the reply arrives or is
        /// abandoned: the writer closes it once every sender is gone.
        _open: mpsc::UnboundedSender<Message>,
    },
}

impl<T: DeserializeOwned> Future for Reply<T> {
    type Output = Result<T, DsliteError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let result = match &mut this.state {
            Waiting::Failed(err) => Err(err
                .take()
                .unwrap_or_else(|| DsliteError::Closed("reply already taken".to_owned()))),
            Waiting::Sent {
                shared, replied, ..
            } => match Pin::new(replied).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(result)) => result,
                Poll::Ready(Err(_)) => Err(shared.closed_error()),
            },
        };
        Poll::Ready(result.and_then(|data| {
            T::deserialize(&data).map_err(|source| DsliteError::Decode {
                command: this.command.clone(),
                data: truncate(&data.to_string(), 200),
                source,
            })
        }))
    }
}

impl<T> Drop for Reply<T> {
    /// Removes the pending entry if the reply is abandoned.
    fn drop(&mut self) {
        if let Waiting::Sent { shared, id, .. } = &self.state {
            shared.forget(*id);
        }
    }
}

impl<T> std::fmt::Debug for Reply<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reply")
            .field("command", &self.command)
            .finish_non_exhaustive()
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn forget(&self, id: u64) {
        if let State::Open { pending, .. } = &mut *self.state() {
            pending.remove(&id);
        }
    }

    /// Ends the connection, once: fails outstanding calls, ends
    /// subscriptions and wakes [`Connection::closed`]. Both I/O tasks call
    /// it; the first reason wins.
    fn shutdown(&self, reason: String) {
        let reason: Arc<str> = Arc::from(reason);
        let (pending, events) = {
            let mut state = self.state();
            if matches!(*state, State::Closed { .. }) {
                return;
            }
            let closed = State::Closed {
                reason: Arc::clone(&reason),
            };
            match std::mem::replace(&mut *state, closed) {
                State::Open { pending, events } => (pending, events),
                State::Closed { .. } => unreachable!("checked above"),
            }
        };
        // Dropping the sender ends every subscription.
        drop(events);
        for (_, pending) in pending {
            let _ = pending
                .reply
                .send(Err(DsliteError::Closed(reason.to_string())));
        }
        self.closed.send_replace(Some(reason));
    }

    fn closed_error(&self) -> DsliteError {
        match &*self.state() {
            State::Closed { reason } => DsliteError::Closed(reason.to_string()),
            State::Open { .. } => DsliteError::Closed("closed".to_owned()),
        }
    }

    fn dispatch(&self, text: &str) {
        let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let mut data = message.remove("data").unwrap_or(Value::Null);
        revive_big_ints(&mut data);
        if let Some(id) = message.get("response").and_then(Value::as_u64) {
            self.complete(id, Ok(data));
        } else if let Some(id) = message.get("error").and_then(Value::as_u64) {
            self.complete(id, Err(data));
        } else if let Some(Value::String(name)) = message.remove("event")
            && let State::Open { events, .. } = &*self.state()
        {
            // No subscribers is not an error.
            let _ = events.send(Event { name, data });
        }
    }

    /// Hands a reply to its caller, unless the caller gave up on it.
    fn complete(&self, id: u64, outcome: Result<Value, Value>) {
        let pending = match &mut *self.state() {
            State::Open { pending, .. } => pending.remove(&id),
            State::Closed { .. } => None,
        };
        let Some(pending) = pending else {
            return;
        };
        let result = outcome.map_err(|data| DsliteError::Command {
            message: data
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            command: pending.command,
            data,
        });
        let _ = pending.reply.send(result);
    }
}

async fn send(
    shared: Arc<Shared>,
    mut sink: SplitSink<Socket, Message>,
    mut requests: mpsc::UnboundedReceiver<Message>,
) {
    let mut closed = shared.closed.subscribe();
    loop {
        let message = tokio::select! {
            message = requests.recv() => message,
            // The reader saw the connection end, e.g. DSLite closed it.
            _ = closed.wait_for(Option::is_some) => None,
        };
        let Some(message) = message else {
            break;
        };
        let close = matches!(message, Message::Close(_));
        if let Err(err) = sink.send(message).await {
            return shared.shutdown(format!("sending to DSLite: {err}"));
        }
        if close {
            // The reader ends once DSLite answers the close.
            return;
        }
    }
    // Every handle was dropped, or the connection ended: this sends or
    // answers the close and lets go of the socket.
    let _ = sink.close().await;
}

async fn receive(shared: Arc<Shared>, mut stream: SplitStream<Socket>) {
    let reason = loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => shared.dispatch(text.as_str()),
            Some(Ok(Message::Close(frame))) => {
                break match frame {
                    Some(frame) if !frame.reason.is_empty() => {
                        format!("closed by DSLite: {}", frame.reason)
                    }
                    _ => "closed by DSLite".to_owned(),
                };
            }
            Some(Ok(_)) => {}
            Some(Err(tungstenite::Error::ConnectionClosed)) | None => {
                break "connection ended".to_owned();
            }
            Some(Err(err)) => break err.to_string(),
        }
    };
    shared.shutdown(reason);
}

/// DSLite sends integers that do not fit a JSON double as `"!bi:<decimal>"`
/// strings. Those that fit 64 bits become numbers again.
fn revive_big_ints(value: &mut Value) {
    match value {
        Value::String(text) => {
            let Some(digits) = text.strip_prefix("!bi:") else {
                return;
            };
            if let Ok(number) = digits.parse::<u64>() {
                *value = Value::from(number);
            } else if let Ok(number) = digits.parse::<i64>() {
                *value = Value::from(number);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(revive_big_ints),
        Value::Object(map) => map.values_mut().for_each(revive_big_ints),
        _ => {}
    }
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn big_ints_revive_anywhere_in_a_reply() {
        let mut value = json!([
            "!bi:18446744073709551615",
            {"low": "!bi:-9223372036854775808", "text": "!bi:not a number"},
            "!bi:99999999999999999999",
            "plain",
        ]);
        revive_big_ints(&mut value);
        assert_eq!(
            value,
            json!([
                u64::MAX,
                {"low": i64::MIN, "text": "!bi:not a number"},
                "!bi:99999999999999999999",
                "plain",
            ])
        );
    }
}
