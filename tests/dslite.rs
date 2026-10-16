//! The dslite client against a fake DSLite server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tiny_hil::dslite::{Connection, Debugger, DsliteError, NO_ARGS};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;

const CPU1: &str = "Texas Instruments XDS110 USB Debug Probe_0/C28xx_CPU1";

/// A fake DSLite. It answers requests in batches, in reverse order, to prove
/// replies are matched by id rather than arrival order, and records every
/// request and handshake subprotocol it sees. `bye` makes it close the
/// connection; `closes` records whether each close was answered.
struct Fake {
    port: u16,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    subprotocols: Arc<Mutex<Vec<Option<String>>>>,
    closes: Arc<Mutex<Vec<bool>>>,
    shutdown: watch::Sender<bool>,
}

impl Fake {
    async fn start(batch: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = Self {
            port,
            requests: Arc::default(),
            subprotocols: Arc::default(),
            closes: Arc::default(),
            shutdown: watch::channel(false).0,
        };
        let (requests, subprotocols, closes, shutdown) = (
            Arc::clone(&fake.requests),
            Arc::clone(&fake.subprotocols),
            Arc::clone(&fake.closes),
            fake.shutdown.clone(),
        );
        tokio::spawn(async move {
            let mut stopped = shutdown.subscribe();
            loop {
                let stream = tokio::select! {
                    accepted = listener.accept() => accepted.unwrap().0,
                    _ = stopped.changed() => return,
                };
                tokio::spawn(serve(
                    stream,
                    port,
                    batch,
                    Arc::clone(&requests),
                    Arc::clone(&subprotocols),
                    Arc::clone(&closes),
                    shutdown.subscribe(),
                ));
            }
        });
        fake
    }

    /// Drops every connection without a closing handshake.
    fn kill(&self) {
        self.shutdown.send_replace(true);
    }

    fn request(&self, command: &str) -> Value {
        let requests = self.requests.lock().unwrap();
        let (_, data) = requests
            .iter()
            .find(|(name, _)| name == command)
            .unwrap_or_else(|| panic!("no {command} request in {requests:?}"));
        data.clone()
    }
}

async fn serve(
    stream: tokio::net::TcpStream,
    port: u16,
    batch: usize,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    subprotocols: Arc<Mutex<Vec<Option<String>>>>,
    closes: Arc<Mutex<Vec<bool>>>,
    mut stopped: watch::Receiver<bool>,
) {
    // The error type is tungstenite's, fixed by its callback API.
    #[allow(clippy::result_large_err)]
    let handshake = |request: &Request, mut response: Response| {
        let subprotocol = request
            .headers()
            .get("Sec-WebSocket-Protocol")
            .map(|value| value.to_str().unwrap().to_owned());
        if let Some(subprotocol) = &subprotocol {
            let value = HeaderValue::from_str(subprotocol).unwrap();
            response
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", value);
        }
        subprotocols.lock().unwrap().push(subprotocol);
        Ok(response)
    };
    let mut socket = tokio_tungstenite::accept_hdr_async(stream, handshake)
        .await
        .unwrap();
    let mut queued = Vec::new();
    loop {
        let message = tokio::select! {
            message = socket.next() => message,
            _ = stopped.changed() => return,
        };
        let Some(Ok(Message::Text(text))) = message else {
            return;
        };
        let request: Value = serde_json::from_str(text.as_str()).unwrap();
        let command = request["command"].as_str().unwrap().to_owned();
        requests
            .lock()
            .unwrap()
            .push((command.clone(), request["data"].clone()));
        if command == "hang" {
            continue;
        }
        if command == "slow" {
            // Answers after a while, unless the client closes first, as a
            // server that stops on close would.
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
                _ = socket.next() => return,
                _ = stopped.changed() => return,
            }
            let id = request["id"].as_u64().unwrap();
            let reply = json!({"response": id, "data": request["data"][0]});
            socket.send(Message::text(reply.to_string())).await.unwrap();
            continue;
        }
        if command == "bye" {
            socket.send(Message::Close(None)).await.unwrap();
            let answered = loop {
                let message = tokio::select! {
                    message = socket.next() => message,
                    _ = stopped.changed() => break false,
                };
                match message {
                    Some(Ok(Message::Close(_))) => break true,
                    Some(Ok(_)) => {}
                    _ => break false,
                }
            };
            closes.lock().unwrap().push(answered);
            return;
        }
        queued.push((
            request["id"].as_u64().unwrap(),
            command,
            request["data"].clone(),
        ));
        if queued.len() < batch {
            continue;
        }
        let event = json!({"event": "targetState.changed", "data": {"halted": false}});
        socket.send(Message::text(event.to_string())).await.unwrap();
        for (id, command, data) in queued.drain(..).rev() {
            let reply = match reply(&command, &data, port) {
                Ok(data) => json!({"response": id, "data": data}),
                Err(message) => json!({"error": id, "data": {"message": message}}),
            };
            socket.send(Message::text(reply.to_string())).await.unwrap();
        }
    }
}

fn reply(command: &str, data: &Value, port: u16) -> Result<Value, String> {
    Ok(match command {
        "echo" => data[0].clone(),
        "big" => json!(["!bi:18446744073709551615", 7]),
        "scripting.versionInfo" => json!({"version": "21.0.0.3406", "major": 21, "minor": 0}),
        "scripting.listCores" => json!({"cores": [CPU1], "nonDebugCores": []}),
        "createSubModule" => json!({"port": port, "subProtocol": "cpu1-protocol"}),
        "scripting.memory.read" => json!([0x1234, "!bi:65535"]),
        "scripting.target.isHalted" => json!(true),
        "scripting.memory.write" | "scripting.target.run" => Value::Null,
        _ => return Err(format!("Unknown command: \"{command}\"")),
    })
}

async fn within<F: Future>(future: F) -> F::Output {
    timeout(Duration::from_secs(5), future)
        .await
        .expect("test timed out")
}

#[tokio::test]
async fn connection_lifecycle() {
    within(async {
        const CALLS: usize = 8;
        let fake = Fake::start(CALLS).await;
        let connection = Connection::connect(fake.port, None).await.unwrap();
        let mut events = connection.subscribe();

        // The server answers only once all calls have arrived, so this
        // deadlocks unless calls are written concurrently.
        let big = connection.call::<Vec<u64>>("big", NO_ARGS);
        let missing = connection.call::<Value>("missing", NO_ARGS);
        let echoes = join_all((2..CALLS as u64).map(|i| connection.call::<u64>("echo", (i,))));
        let (big, missing, echoes) = tokio::join!(big, missing, echoes);

        assert_eq!(big.unwrap(), [u64::MAX, 7]);
        match missing {
            Err(DsliteError::Command {
                command, message, ..
            }) => {
                assert_eq!(command, "missing");
                assert!(message.contains("Unknown command"), "{message}");
            }
            other => panic!("expected a command error, got {other:?}"),
        }
        let echoes: Vec<u64> = echoes.into_iter().map(Result::unwrap).collect();
        assert_eq!(echoes, (2..CALLS as u64).collect::<Vec<_>>());

        let event = events.recv().await.unwrap();
        assert_eq!(event.name, "targetState.changed");
        assert_eq!(event.data, json!({"halted": false}));

        // Abandoning a call leaves the connection usable.
        let abandoned = timeout(
            Duration::from_millis(20),
            connection.call::<Value>("hang", NO_ARGS),
        )
        .await;
        assert!(abandoned.is_err());

        // Losing the server fails outstanding calls, ends subscriptions and
        // fails later calls.
        assert!(!connection.is_closed());
        let outstanding = connection.call::<Value>("hang", NO_ARGS);
        let kill = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            fake.kill();
        };
        let (outstanding, ()) = tokio::join!(outstanding, kill);
        assert!(
            matches!(outstanding, Err(DsliteError::Closed(_))),
            "{outstanding:?}"
        );
        // Already closed by the time a call fails because of it.
        assert!(connection.is_closed());
        assert!(matches!(
            events.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        connection.closed().await;
        let late = connection.call::<Value>("echo", (1,)).await;
        assert!(matches!(late, Err(DsliteError::Closed(_))), "{late:?}");
    })
    .await;
}

#[tokio::test]
async fn calls_are_sent_when_made() {
    within(async {
        // The server answers once all three have arrived, so awaiting the
        // last first only finishes if every call was sent when it was made.
        let fake = Fake::start(3).await;
        let connection = Connection::connect(fake.port, None).await.unwrap();
        let first = connection.call::<u64>("echo", (1,));
        let second = connection.call::<u64>("echo", (2,));
        let third = connection.call::<u64>("echo", (3,));
        assert_eq!(third.await.unwrap(), 3);
        assert_eq!(second.await.unwrap(), 2);
        assert_eq!(first.await.unwrap(), 1);
        let order: Vec<Value> = fake
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, data)| data[0].clone())
            .collect();
        assert_eq!(order, [json!(1), json!(2), json!(3)]);
    })
    .await;
}

#[tokio::test]
async fn replies_keep_the_connection_open() {
    within(async {
        let fake = Fake::start(1).await;
        let connection = Connection::connect(fake.port, None).await.unwrap();
        let reply = connection.call::<u64>("slow", (7,));
        drop(connection);
        assert_eq!(reply.await.unwrap(), 7);
    })
    .await;
}

#[tokio::test]
async fn server_close_is_answered() {
    within(async {
        let fake = Fake::start(1).await;
        let connection = Connection::connect(fake.port, None).await.unwrap();
        let bye = connection.call::<Value>("bye", NO_ARGS).await;
        assert!(matches!(bye, Err(DsliteError::Closed(_))), "{bye:?}");
        assert_eq!(&*connection.closed().await, "closed by DSLite");
        // The handle is still alive, so only the writer can answer.
        while fake.closes.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*fake.closes.lock().unwrap(), [true]);
        drop(connection);
    })
    .await;
}

#[tokio::test]
async fn typed_commands_use_the_wire_format() {
    within(async {
        let fake = Fake::start(1).await;
        let debugger = Debugger::connect(fake.port).await.unwrap();
        let version = debugger.version().await.unwrap();
        assert_eq!(
            (version.version.as_str(), version.major),
            ("21.0.0.3406", 21)
        );

        let core = debugger.open_core("C28xx_CPU1").await.unwrap();
        assert_eq!(core.name(), CPU1);
        assert_eq!(
            *fake.subprotocols.lock().unwrap(),
            [None, Some("cpu1-protocol".to_owned())]
        );
        assert_eq!(fake.request("createSubModule"), json!([CPU1]));

        assert_eq!(
            core.read(0x100, 2, Some(16)).await.unwrap(),
            [0x1234, 0xFFFF]
        );
        core.write(0x100, &[1, 2], None).await.unwrap();
        core.run().await.unwrap();
        assert!(core.is_halted().await.unwrap());
        assert_eq!(fake.request("scripting.versionInfo"), json!([]));
        assert_eq!(fake.request("scripting.memory.read"), json!([256, 2, 16]));
        assert_eq!(
            fake.request("scripting.memory.write"),
            json!([256, [1, 2], null])
        );
        assert_eq!(fake.request("scripting.target.run"), json!([false]));

        let missing = debugger.open_core("CLA1").await;
        assert!(
            matches!(missing, Err(DsliteError::NoCore { .. })),
            "{missing:?}"
        );
        core.connection().close().await;
    })
    .await;
}

#[cfg(unix)]
mod process {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use tiny_hil::dslite::{DsliteError, Process};

    use super::within;

    fn script(name: &str, body: &str) -> PathBuf {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn start_reads_the_announced_port() {
        within(async {
            // Noise before the port line, then a flood far larger than a pipe
            // buffer: the marker only appears if stdout keeps being drained.
            let marker = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fake-dslite-drained");
            let _ = std::fs::remove_file(&marker);
            let path = script(
                "fake-dslite-ok",
                &format!(
                    "echo starting\necho '{{\"port\":4321}}'\nyes chatter | head -c 1000000\ntouch '{}'\nexec sleep 30",
                    marker.display()
                ),
            );
            let process = Process::start(&path).await.unwrap();
            assert_eq!(process.port(), 4321);
            while !marker.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            process.kill().await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn start_accepts_a_relative_path() {
        within(async {
            // DSLite runs in its own directory, which must not change what a
            // relative path names.
            let path = script(
                "fake-dslite-relative",
                "echo '{\"port\":4322}'\nexec sleep 30",
            );
            let cwd = std::env::current_dir().unwrap();
            let relative = path
                .strip_prefix(&cwd)
                .expect("target dir inside the package");
            let process = Process::start(relative).await.unwrap();
            assert_eq!(process.port(), 4322);
            process.kill().await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn start_reports_an_early_exit() {
        within(async {
            let path = script("fake-dslite-fail", "echo 'missing driver' >&2\nexit 3");
            match Process::start(&path).await {
                Err(DsliteError::NoPort { status, stderr }) => {
                    assert!(status.contains('3'), "{status}");
                    assert_eq!(stderr, "missing driver");
                }
                other => panic!("expected NoPort, got {other:?}"),
            }
        })
        .await;
    }
}
