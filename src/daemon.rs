//! The daemon: one process per user that owns DSLite and the target, and
//! the CLI's client for it.
//!
//! `tiny-hil start` stops the running daemon, if there is one, then spawns
//! the same binary as `tiny-hil __daemon`, detached, passing the resolved
//! [`Settings`] JSON on stdin. The daemon takes a lock in the runtime
//! directory and brings the target up, printing a JSON line on stdout for
//! each step, which `start` passes on to its stderr. Only then does it
//! listen on a localhost TCP port, write the port beside the lock, and
//! print a last line, its status or why it failed, which `start` waits for.
//! A daemon whose `start` went away keeps going.
//!
//! While a daemon holds the lock but is not serving, starting up or
//! exiting, every command fails with [`Kind::Busy`].
//!
//! Connections carry one JSON request line and one JSON reply line, and are
//! served concurrently. Each request carries the CLI's version, and the
//! daemon refuses one from another version with [`Kind::Version`], except
//! `stop` and `status`: `start` must be able to stop any older daemon, and
//! `status` reports the daemon's version. Their shape (`{"cmd": "stop"}`,
//! `{"cmd": "status"}`) and the reply envelope stay fixed across versions.
//! `status`, `get` and `set` share access to the session and scheduler, while `restart` and `stop` take an exclusive
//! lifecycle lock so no request overlaps a reset or shutdown. Like DSLite's
//! own websocket, the port is open to every local user.
//!
//! It exits on `stop` (which a new `start` sends), after its idle timeout
//! with no active requests (simulation ticks do not count), after a failed
//! `restart` unless only the simulation's script failed, and when DSLite stops
//! answering in time ([`Kind::Lost`]) or goes away. On the way out it sets
//! the target running if it is halted.

use std::fs::File;
use std::future::Future;
use std::io::{self, BufRead as _, Write as _};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until, timeout};

use crate::config::Settings;
use crate::error::{Failure, Kind};
use crate::session::Session;

/// Overrides the runtime directory, for tests and unusual setups.
pub const RUNTIME_DIR_VAR: &str = "TINY_HIL_RUNTIME_DIR";

/// The hidden command that runs the daemon.
pub const DAEMON_COMMAND: &str = "__daemon";

/// How long `stop` waits for the daemon to exit after it replied.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the daemon waits to read a request line or write a reply.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum queued connections drained with `busy` when shutting down.
const MAX_SHUTDOWN_DRAIN: usize = 64;

/// Brief drain after replying `busy` to a client that may still be writing,
/// preventing a TCP RST from discarding the reply in flight.
const LINGER_TIMEOUT: Duration = Duration::from_millis(50);

/// One CLI command, as sent to the daemon.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Stop,
    Restart,
    Status,
    Get { paths: Vec<String> },
    Set { values: Map<String, Json> },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Ok(Json),
    Error(Failure),
}

/// A step of bringing the target up, as the daemon tells `start`.
#[derive(Debug, Serialize, Deserialize)]
struct Progress {
    progress: String,
}

/// Where the lock, the port file and the log live: a folder no other user
/// can create files in. Windows' temporary directory is per user; a Unix
/// `/tmp` is shared, so there it is under the home directory, and never in
/// `/tmp`.
pub fn runtime_dir() -> Result<PathBuf, Failure> {
    if let Some(dir) = std::env::var_os(RUNTIME_DIR_VAR) {
        return Ok(PathBuf::from(dir));
    }
    if cfg!(windows) {
        return Ok(std::env::temp_dir().join("tiny-hil"));
    }
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => Ok(PathBuf::from(home).join(".cache").join("tiny-hil")),
        _ => Err(Failure::new(
            Kind::Config,
            format!(
                "HOME is not set: set it, or set {RUNTIME_DIR_VAR} to a folder only you can write to"
            ),
        )),
    }
}

/// Holds the port the daemon listens on while it serves.
fn port_file(dir: &Path) -> PathBuf {
    dir.join("daemon.port")
}

/// The file a running daemon holds locked.
fn lock_file(dir: &Path) -> PathBuf {
    dir.join("daemon.lock")
}

/// Where the daemon's stderr goes.
fn log_file(dir: &Path) -> PathBuf {
    dir.join("daemon.log")
}

/// Whether a daemon holds the lock. The OS releases it when the daemon's
/// process ends, however it ends.
fn locked(dir: &Path) -> bool {
    File::options()
        .write(true)
        .open(lock_file(dir))
        .is_ok_and(|file| file.try_lock().is_err())
}

/// Connects to the port the daemon wrote. No port file, a port nothing
/// listens on, or no daemon holding the lock (a port file left by one that
/// died) means no daemon serving.
async fn connect(dir: &Path) -> io::Result<TcpStream> {
    if !locked(dir) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no daemon holds the lock",
        ));
    }
    let port: u16 = std::fs::read_to_string(port_file(dir))?
        .trim()
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "unreadable port file"))?;
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Sends one request. `Ok(None)` means there is no daemon.
pub async fn call(request: &Request) -> Result<Option<Json>, Failure> {
    call_in(&runtime_dir()?, request).await
}

async fn call_in(dir: &Path, request: &Request) -> Result<Option<Json>, Failure> {
    let stream = match connect(dir).await {
        Ok(stream) => stream,
        Err(err) if not_running(&err) && locked(dir) => return Err(busy()),
        Err(err) if not_running(&err) => return Ok(None),
        Err(err) => return Err(daemon_error("connecting to the daemon", &err)),
    };
    exchange(stream, request, dir).await.map(Some)
}

fn busy() -> Failure {
    Failure::new(
        Kind::Busy,
        "tiny-hil is starting or stopping: try again shortly, or see `tiny-hil status`",
    )
}

/// Like [`call`], for commands that need a running daemon.
pub async fn call_started(request: &Request) -> Result<Json, Failure> {
    call(request).await?.ok_or_else(|| {
        Failure::new(
            Kind::NotStarted,
            "tiny-hil is not started: run `tiny-hil start`",
        )
    })
}

/// Stops the daemon, if there is one, and waits until it has exited.
pub async fn stop() -> Result<Json, Failure> {
    let stopped = stop_in(&runtime_dir()?).await?;
    Ok(json!({ "stopped": stopped }))
}

/// Stops the daemon in `dir`, if there is one, and waits until it has
/// exited. Returns whether there was one.
async fn stop_in(dir: &Path) -> Result<bool, Failure> {
    if call_in(dir, &Request::Stop).await?.is_none() {
        return Ok(false);
    }
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while locked(dir) {
        if Instant::now() >= deadline {
            return Err(Failure::new(
                Kind::Daemon,
                format!("the daemon is still running after {EXIT_TIMEOUT:?}"),
            ));
        }
        sleep(Duration::from_millis(20)).await;
    }
    Ok(true)
}

/// The daemon's part of `status`: its own status, `null` when there is no
/// daemon, or `"busy"` for one that is starting up or exiting.
pub async fn status() -> Result<Json, Failure> {
    match call(&Request::Status).await {
        Ok(Some(status)) => Ok(status),
        Ok(None) => Ok(Json::Null),
        Err(failure) if failure.kind == Kind::Busy => Ok(json!({ "state": "busy" })),
        Err(failure) => Err(failure),
    }
}

fn not_running(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// A request as sent: tagged with this build's version.
fn request_line(request: &Request) -> String {
    let mut json = serde_json::to_value(request).expect("requests serialise");
    json["version"] = json!(crate::VERSION);
    let mut line = json.to_string();
    line.push('\n');
    line
}

/// The request in `line`, if it comes from this version of tiny-hil or is
/// one every version must answer.
fn parse_request(line: &str) -> Result<Request, Failure> {
    let unreadable = |err: serde_json::Error| {
        Failure::new(
            Kind::Daemon,
            format!(
                "unreadable request: {err}; if tiny-hil was rebuilt since `start`, run \
                 `tiny-hil start` to replace the daemon"
            ),
        )
    };
    let json: Json = serde_json::from_str(line).map_err(unreadable)?;
    let version = json["version"].as_str();
    let any_version = matches!(json["cmd"].as_str(), Some("stop" | "status"));
    if !any_version && version != Some(crate::VERSION) {
        return Err(Failure::new(
            Kind::Version,
            format!(
                "the running daemon is tiny-hil {}, this is tiny-hil {}: run `tiny-hil start` \
                 to replace it",
                crate::VERSION,
                version.unwrap_or("of an older version")
            ),
        ));
    }
    serde_json::from_value(json).map_err(unreadable)
}

async fn exchange(stream: TcpStream, request: &Request, dir: &Path) -> Result<Json, Failure> {
    let line = request_line(request);
    let (receiver, mut sender) = stream.into_split();
    // If the daemon already sent `busy` and shut down while we were writing a
    // large request, still read the reply before surfacing the write error.
    let write_err = sender.write_all(line.as_bytes()).await.err();
    let mut reply = String::new();
    match BufReader::new(receiver).read_line(&mut reply).await {
        Ok(1..) => parse_reply(&reply, dir),
        Ok(0) => match write_err {
            Some(err) => Err(daemon_error("sending to the daemon", &err)),
            None => parse_reply(&reply, dir),
        },
        Err(err) => match write_err {
            Some(write_err) => Err(daemon_error("sending to the daemon", &write_err)),
            None => Err(daemon_error("reading the daemon's reply", &err)),
        },
    }
}

fn parse_reply(line: &str, dir: &Path) -> Result<Json, Failure> {
    if line.is_empty() {
        return Err(Failure::new(
            Kind::Daemon,
            format!(
                "the daemon exited without replying; see {}",
                log_file(dir).display()
            ),
        ));
    }
    match serde_json::from_str(line) {
        Ok(Reply::Ok(json)) => Ok(json),
        Ok(Reply::Error(failure)) => Err(failure),
        Err(err) => Err(Failure::new(
            Kind::Daemon,
            format!("unreadable reply from the daemon: {err}"),
        )),
    }
}

fn daemon_error(doing: &str, err: &io::Error) -> Failure {
    Failure::new(Kind::Daemon, format!("{doing}: {err}"))
}

/// Stops the running daemon, if there is one, then spawns a daemon for
/// `settings` and waits until it has flashed the image and brought the
/// target up, printing each step on stderr. Returns the daemon's status.
pub async fn start(settings: &Settings) -> Result<Json, Failure> {
    let dir = runtime_dir()?;
    if locked(&dir) {
        eprintln!("stopping the running daemon");
        stop_in(&dir).await?;
    }
    let mut child = spawn(settings, &dir)?;
    let mut stdout = io::BufReader::new(child.stdout.take().expect("stdout is piped"));
    // Steps, then one line once the target is up or the start failed;
    // nothing if the daemon died.
    loop {
        let mut line = String::new();
        stdout
            .read_line(&mut line)
            .map_err(|err| daemon_error("reading the daemon's start", &err))?;
        match serde_json::from_str::<Progress>(&line) {
            Ok(step) => eprintln!("{}", step.progress),
            Err(_) => return parse_reply(&line, &dir),
        }
    }
}

fn already_started() -> Failure {
    Failure::new(
        Kind::AlreadyStarted,
        "another `tiny-hil start` took over first: see `tiny-hil status`",
    )
}

fn spawn(settings: &Settings, dir: &Path) -> Result<Child, Failure> {
    let failed = |doing: &str, err: io::Error| daemon_error(doing, &err);
    std::fs::create_dir_all(dir).map_err(|err| failed("creating the runtime directory", err))?;
    // Appended to, so a daemon that loses the race for the lock does not
    // wipe the winner's log; the winner truncates it.
    let log = File::options()
        .create(true)
        .append(true)
        .open(log_file(dir))
        .map_err(|err| failed("opening the daemon log", err))?;
    let payload = serde_json::to_vec(settings).expect("settings serialise");
    let exe = std::env::current_exe().map_err(|err| failed("finding tiny-hil", err))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg(DAEMON_COMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(log);
    // Out of the terminal's process group, so Ctrl-C there leaves it be.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        keep_std_handles_from_children();
    }
    let mut child = command
        .spawn()
        .map_err(|err| failed("starting the daemon", err))?;
    // Hand settings over stdin rather than argv (which Windows caps at 32 KB),
    // then close the pipe so the daemon sees EOF.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin
        .write_all(&payload)
        .map_err(|err| failed("passing settings to the daemon", err))?;
    drop(stdin);
    Ok(child)
}

/// Stops the daemon from inheriting the standard handles of `start`.
///
/// Windows children inherit every inheritable handle of their parent, not
/// only the stdio they are given. `start`'s own stdout and stderr are
/// inheritable when its caller made them pipes, so without this the daemon
/// would hold the write ends open for its whole life, and a caller reading
/// them to the end (`tiny-hil start | ...`, or an agent's shell capturing
/// output) would wait until the daemon exits. Unix replaces the child's
/// descriptors 0 to 2 with the ones it is given, so it has no such leak.
///
/// The standard library offers no safe way to change a handle's
/// inheritance (`CommandExt::inherit_handles` is unstable, and would also
/// keep the daemon's own stdio from it), so this is the crate's one
/// `unsafe` call.
#[cfg(windows)]
#[allow(unsafe_code)]
fn keep_std_handles_from_children() {
    use std::os::windows::io::{AsRawHandle, RawHandle};

    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    let handles = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if handle.is_null() {
            continue;
        }
        // SAFETY: the handle is one of this process's standard handles,
        // valid for its lifetime, and only its inherit flag changes; a
        // handle that cannot take the flag (a console) makes the call fail,
        // which is harmless. The caller's own copy of the handle is not
        // affected.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// The target session as the daemon's serving loop drives it.
trait Target: Send + Sync + 'static {
    fn status(&self) -> impl Future<Output = Result<Json, Failure>> + Send;
    fn restart(&self) -> impl Future<Output = Result<(), Failure>> + Send;
    fn get(
        &self,
        paths: &[String],
    ) -> impl Future<Output = Result<Map<String, Json>, Failure>> + Send;
    fn set(&self, values: &Map<String, Json>) -> impl Future<Output = Result<(), Failure>> + Send;
    fn is_closed(&self) -> bool;
    fn closed(&self) -> impl Future<Output = String> + Send;
}

impl Target for Session {
    fn status(&self) -> impl Future<Output = Result<Json, Failure>> + Send {
        Session::status(self)
    }

    fn restart(&self) -> impl Future<Output = Result<(), Failure>> + Send {
        Session::restart(self)
    }

    fn get(
        &self,
        paths: &[String],
    ) -> impl Future<Output = Result<Map<String, Json>, Failure>> + Send {
        Session::get(self, paths)
    }

    fn set(&self, values: &Map<String, Json>) -> impl Future<Output = Result<(), Failure>> + Send {
        Session::set(self, values)
    }

    fn is_closed(&self) -> bool {
        Session::is_closed(self)
    }

    fn closed(&self) -> impl Future<Output = String> + Send {
        Session::closed(self)
    }
}

/// Runs the daemon: brings the target up, then serves until it exits.
pub async fn serve(settings: Settings) -> Result<(), Failure> {
    let idle_timeout = settings.idle_timeout;
    let up = match bring_up(settings).await {
        Ok(up) => ready(&up.0).await.map(|status| (up, status)),
        Err(failure) => Err(failure),
    };
    // `start` waits for this line, and stdout is not used after it.
    match &up {
        Ok((_, status)) => tell(&Reply::Ok(status.clone())),
        Err(failure) => tell(&Reply::Error(failure.clone())),
    }
    let ((session, listener, dir, _lock), _) = up?;
    let session = Arc::new(session);
    eprintln!("tiny-hil daemon {} serving", std::process::id());

    let reason = serve_loop(
        listener,
        Arc::clone(&session),
        Some(&dir),
        idle_timeout,
        IO_TIMEOUT,
    )
    .await;
    eprintln!("exiting: {reason}");
    // A failed restart can leave the target halted at reset or at `main`.
    if !session.release().await {
        eprintln!("could not make sure the target is running");
    }
    Ok(())
}

/// Accepts and serves connections concurrently until `stop`, a failed
/// `restart`, a lost connection, or `idle_timeout` with no active requests.
/// Drops `listener`, removes the port file (if `dir` is given) and drains
/// in-flight replies before returning the exit reason.
async fn serve_loop<T: Target>(
    listener: TcpListener,
    target: Arc<T>,
    dir: Option<&Path>,
    idle_timeout: Duration,
    io_timeout: Duration,
) -> String {
    let lifecycle = Arc::new(RwLock::new(()));
    let (exit_tx, mut exit_rx) = watch::channel::<Option<String>>(None);
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut idle_until = Instant::now().checked_add(idle_timeout);

    let reason = loop {
        tokio::select! {
            biased;
            _ = exit_rx.changed() => {
                if let Some(reason) = exit_rx.borrow().clone() {
                    break reason;
                }
            }
            reason = target.closed() => {
                let message = format!("DSLite went away: {reason}");
                record_exit(&exit_tx, &message);
                break exit_rx.borrow().clone().unwrap_or(message);
            }
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Err(err) = joined {
                    eprintln!("connection task: {err}");
                }
                if tasks.is_empty() {
                    idle_until = Instant::now().checked_add(idle_timeout);
                }
            }
            _ = wait_idle(idle_until), if tasks.is_empty() => {
                let message = format!("idle for {idle_timeout:?}");
                record_exit(&exit_tx, &message);
                break message;
            }
            accepted = listener.accept() => {
                match accepted {
                    Err(err) => eprintln!("accepting: {err}"),
                    Ok((stream, _)) => {
                        let target = Arc::clone(&target);
                        let lifecycle = Arc::clone(&lifecycle);
                        let exit_tx = exit_tx.clone();
                        tasks.spawn(async move {
                            answer(stream, &*target, &lifecycle, &exit_tx, io_timeout).await;
                        });
                    }
                }
            }
        }
    };
    if let Some(dir) = dir {
        let _ = std::fs::remove_file(port_file(dir));
    }
    record_exit(&exit_tx, &reason);
    // Drain connections already sitting in the OS listen backlog before
    // closing the socket so they receive `busy` rather than a TCP reset.
    if let Ok(std_listener) = listener.into_std() {
        let _ = std_listener.set_nonblocking(true);
        for _ in 0..MAX_SHUTDOWN_DRAIN {
            match std_listener.accept() {
                Ok((stream, _)) => {
                    if stream.set_nonblocking(true).is_ok()
                        && let Ok(stream) = TcpStream::from_std(stream)
                    {
                        tasks.spawn(reply_busy(stream, io_timeout));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
            }
        }
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(err) = joined {
            eprintln!("connection task: {err}");
        }
    }
    reason
}

async fn wait_idle(deadline: Option<Instant>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

fn record_exit(exit_tx: &watch::Sender<Option<String>>, reason: &str) {
    exit_tx.send_if_modified(|current| {
        if current.is_none() {
            *current = Some(reason.to_owned());
            true
        } else {
            false
        }
    });
}

/// Takes the lock, brings the target up and starts listening. The lock
/// file is returned to be held until the daemon exits.
async fn bring_up(settings: Settings) -> Result<(Session, TcpListener, PathBuf, File), Failure> {
    let dir = runtime_dir()?;
    std::fs::create_dir_all(&dir)
        .map_err(|err| daemon_error("creating the runtime directory", &err))?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_file(&dir))
        .map_err(|err| daemon_error("opening the lock file", &err))?;
    // `start` stops a running daemon and waits for it to release the lock,
    // so a daemon that finds it held lost a race with another `start`.
    if lock.try_lock().is_err() {
        return Err(already_started());
    }
    // Ours now: drop what a previous daemon left.
    let _ = File::create(log_file(&dir));
    let _ = std::fs::remove_file(port_file(&dir));
    let progress = |step: &str| {
        tell(&Progress {
            progress: step.to_owned(),
        });
    };
    let session = Session::start(settings, &progress).await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|err| daemon_error("listening", &err))?;
    let port = listener
        .local_addr()
        .map_err(|err| daemon_error("listening", &err))?
        .port();
    // Written whole, then renamed, so a client never reads half a port.
    let partial = dir.join("daemon.port.partial");
    std::fs::write(&partial, port.to_string())
        .and_then(|()| std::fs::rename(&partial, port_file(&dir)))
        .map_err(|err| daemon_error("writing the port file", &err))?;
    Ok((session, listener, dir, lock))
}

/// Prints one line for `start`. Nothing reads it once `start` has gone,
/// which is no reason to stop.
fn tell(line: &impl Serialize) {
    let mut text = serde_json::to_string(line).expect("lines serialise");
    text.push('\n');
    let mut stdout = io::stdout().lock();
    let _ = stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush());
}

async fn ready<T: Target>(target: &T) -> Result<Json, Failure> {
    let mut status = target.status().await?;
    status["state"] = json!("ready");
    Ok(status)
}

/// Answers one connection. Signals `exit_tx` if the request triggers exit.
async fn answer<T: Target>(
    stream: TcpStream,
    target: &T,
    lifecycle: &RwLock<()>,
    exit_tx: &watch::Sender<Option<String>>,
    io_timeout: Duration,
) {
    let (receiver, mut sender) = stream.into_split();
    let mut reader = BufReader::new(receiver);
    let mut line = String::new();
    let mut exit_rx = exit_tx.subscribe();
    let read = tokio::select! {
        biased;
        read = timeout(io_timeout, reader.read_line(&mut line)) => Some(read),
        _ = exit_rx.wait_for(Option::is_some) => None,
    };
    let result = match read {
        None => {
            write_reply(&mut sender, &Reply::Error(busy()), io_timeout).await;
            let _ = timeout(io_timeout, sender.shutdown()).await;
            linger_drain(&mut reader).await;
            return;
        }
        Some(read) => {
            if !matches!(read, Ok(Ok(1..))) {
                return;
            }
            match parse_request(&line) {
                Ok(request) => handle(request, target, lifecycle, exit_tx).await,
                Err(failure) => Err(failure),
            }
        }
    };
    let reply = match result {
        Ok(json) => Reply::Ok(json),
        Err(failure) => Reply::Error(failure),
    };
    write_reply(&mut sender, &reply, io_timeout).await;
}

async fn reply_busy(stream: TcpStream, io_timeout: Duration) {
    let (mut receiver, mut sender) = stream.into_split();
    write_reply(&mut sender, &Reply::Error(busy()), io_timeout).await;
    let _ = timeout(io_timeout, sender.shutdown()).await;
    linger_drain(&mut receiver).await;
}

/// Drains unread client bytes briefly until EOF so closing the socket does
/// not emit a TCP RST that wipes a `busy` reply still in flight.
async fn linger_drain(reader: &mut (impl AsyncReadExt + Unpin)) {
    let mut buf = [0u8; 4096];
    let _ = timeout(LINGER_TIMEOUT, async {
        while matches!(reader.read(&mut buf).await, Ok(1..)) {}
    })
    .await;
}

async fn write_reply(
    sender: &mut tokio::net::tcp::OwnedWriteHalf,
    reply: &Reply,
    io_timeout: Duration,
) {
    let mut text = serde_json::to_string(reply).expect("replies serialise");
    text.push('\n');
    match timeout(io_timeout, sender.write_all(text.as_bytes())).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => eprintln!("replying: {err}"),
        Err(_) => eprintln!("replying: timed out after {io_timeout:?}"),
    }
}

/// Carries out one request under the lifecycle lock and signals `exit_tx`
/// when the daemon should exit after replying.
async fn handle<T: Target>(
    request: Request,
    target: &T,
    lifecycle: &RwLock<()>,
    exit_tx: &watch::Sender<Option<String>>,
) -> Result<Json, Failure> {
    let exclusive = matches!(request, Request::Stop | Request::Restart);
    let (_read, _write) = if exclusive {
        (None, Some(lifecycle.write().await))
    } else {
        (Some(lifecycle.read().await), None)
    };
    if exit_tx.borrow().is_some() {
        return Err(busy());
    }
    // A failed restart leaves the target in no known state, unless only the
    // simulation's script failed (see below).
    let restart = request == Request::Restart;
    let result = match request {
        Request::Stop => {
            record_exit(exit_tx, "stop");
            return Ok(json!({ "stopped": true }));
        }
        Request::Restart => target
            .restart()
            .await
            .map(|()| json!({ "restarted": true })),
        Request::Status => ready(target).await,
        Request::Get { paths } => target.get(&paths).await.map(Json::Object),
        Request::Set { values } => target
            .set(&values)
            .await
            .map(|()| json!({ "written": values.len() })),
    };
    match result {
        Err(mut failure) => {
            // Whatever failed, if DSLite has gone, that is the failure.
            if target.is_closed() {
                failure.kind = Kind::Lost;
            }
            // A restart that failed on the script left the target as it was
            // (`config`) or running (`sim`); any other left it unknown.
            let target_known = matches!(failure.kind, Kind::Config | Kind::Sim);
            if (restart && !target_known) || failure.kind == Kind::Lost {
                let reason = failure.message.clone();
                failure.message.push_str("; tiny-hil has stopped");
                record_exit(exit_tx, &reason);
            }
            Err(failure)
        }
        ok => ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_tagged_json() {
        let request = Request::Get {
            paths: vec!["g_block.count".to_owned()],
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(text, r#"{"cmd":"get","paths":["g_block.count"]}"#);
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap(), request);
        let reply =
            serde_json::to_string(&Reply::Error(Failure::new(Kind::NotStarted, "no"))).unwrap();
        assert_eq!(reply, r#"{"error":{"kind":"not_started","message":"no"}}"#);
        // `start` tells steps from its last line by their shape.
        let step = serde_json::to_string(&Progress {
            progress: "flashing".to_owned(),
        })
        .unwrap();
        assert!(serde_json::from_str::<Reply>(&step).is_err());
        assert!(serde_json::from_str::<Progress>(&reply).is_err());
    }

    #[test]
    fn requests_from_another_version_are_refused_but_stop_and_status() {
        let get = Request::Get {
            paths: vec!["g_block.count".to_owned()],
        };
        assert_eq!(parse_request(&request_line(&get)).unwrap(), get);
        for (line, kind) in [
            (r#"{"cmd":"get","paths":["a"]}"#, Some(Kind::Version)),
            (
                r#"{"cmd":"get","paths":["a"],"version":"0.0.1"}"#,
                Some(Kind::Version),
            ),
            (r#"{"cmd":"stop"}"#, None),
            (r#"{"cmd":"status","version":"0.0.1"}"#, None),
            (r#"{"cmd":"frobnicate"}"#, Some(Kind::Version)),
            (r#"not json"#, Some(Kind::Daemon)),
        ] {
            let result = parse_request(line);
            assert_eq!(
                result.as_ref().err().map(|f| f.kind),
                kind,
                "{line}: {result:?}"
            );
        }
        let failure =
            parse_request(r#"{"cmd":"get","paths":["a"],"version":"0.0.1"}"#).unwrap_err();
        assert!(
            failure.message.contains("this is tiny-hil 0.0.1"),
            "{failure}"
        );
        let failure = parse_request(&format!(
            r#"{{"cmd":"frobnicate","version":"{}"}}"#,
            crate::VERSION
        ))
        .unwrap_err();
        assert_eq!(failure.kind, Kind::Daemon);
        assert!(
            failure.message.contains("run `tiny-hil start`"),
            "{failure}"
        );
    }

    #[tokio::test]
    async fn a_daemon_that_is_not_serving_is_busy() {
        let dir = std::env::temp_dir().join(format!("tiny-hil-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(call_in(&dir, &Request::Status).await, Ok(None));
        // Held as a starting daemon holds it, before it writes its port.
        let lock = File::create(lock_file(&dir)).unwrap();
        lock.try_lock().unwrap();
        let failure = call_in(&dir, &Request::Stop).await.unwrap_err();
        assert_eq!(failure.kind, Kind::Busy);
        drop(lock);
        assert_eq!(call_in(&dir, &Request::Stop).await, Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stopping_waits_for_the_daemon_to_let_go() {
        let dir = std::env::temp_dir().join(format!("tiny-hil-stop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(stop_in(&dir).await, Ok(false));
        // A daemon that answers `stop`, then releases the lock as it exits.
        let lock = File::create(lock_file(&dir)).unwrap();
        lock.try_lock().unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(port_file(&dir), port.to_string()).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (receiver, mut sender) = stream.into_split();
            let mut line = String::new();
            BufReader::new(receiver).read_line(&mut line).await.unwrap();
            assert_eq!(parse_request(&line).unwrap(), Request::Stop);
            sender
                .write_all(b"{\"ok\":{\"stopped\":true}}\n")
                .await
                .unwrap();
            sleep(Duration::from_millis(100)).await;
            drop(lock);
        });
        assert_eq!(stop_in(&dir).await, Ok(true));
        assert!(!locked(&dir));
        daemon.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FakeTarget {
        gate: Arc<tokio::sync::Notify>,
        entered: Arc<tokio::sync::Notify>,
        active_reads: std::sync::atomic::AtomicUsize,
        restart_saw_active: std::sync::atomic::AtomicUsize,
        restart_gate: Option<Arc<tokio::sync::Notify>>,
        restart_entered: Arc<tokio::sync::Notify>,
        closed: watch::Receiver<Option<String>>,
    }

    impl FakeTarget {
        fn new(
            restart_gate: Option<Arc<tokio::sync::Notify>>,
        ) -> (Arc<Self>, watch::Sender<Option<String>>) {
            let (closed_tx, closed) = watch::channel(None);
            let target = Arc::new(Self {
                gate: Arc::new(tokio::sync::Notify::new()),
                entered: Arc::new(tokio::sync::Notify::new()),
                active_reads: std::sync::atomic::AtomicUsize::new(0),
                restart_saw_active: std::sync::atomic::AtomicUsize::new(0),
                restart_gate,
                restart_entered: Arc::new(tokio::sync::Notify::new()),
                closed,
            });
            (target, closed_tx)
        }
    }

    impl Target for FakeTarget {
        async fn status(&self) -> Result<Json, Failure> {
            Ok(json!({ "target": "running" }))
        }

        async fn restart(&self) -> Result<(), Failure> {
            let active = self.active_reads.load(std::sync::atomic::Ordering::SeqCst);
            self.restart_saw_active
                .fetch_add(active, std::sync::atomic::Ordering::SeqCst);
            self.restart_entered.notify_one();
            if let Some(gate) = &self.restart_gate {
                gate.notified().await;
            }
            Ok(())
        }

        async fn get(&self, paths: &[String]) -> Result<Map<String, Json>, Failure> {
            self.active_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.notify_one();
            if paths.first().map(String::as_str) == Some("wait") {
                self.gate.notified().await;
            }
            self.active_reads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            let mut out = Map::new();
            for path in paths {
                if path == "huge" {
                    out.insert(path.clone(), json!("x".repeat(4 * 1024 * 1024)));
                } else {
                    out.insert(path.clone(), json!(1));
                }
            }
            Ok(out)
        }

        async fn set(&self, _values: &Map<String, Json>) -> Result<(), Failure> {
            Ok(())
        }

        fn is_closed(&self) -> bool {
            self.closed.borrow().is_some()
        }

        async fn closed(&self) -> String {
            let mut closed = self.closed.clone();
            match closed.wait_for(Option::is_some).await {
                Ok(reason) => reason.clone().unwrap_or_else(|| "closed".to_owned()),
                Err(_) => "closed".to_owned(),
            }
        }
    }

    async fn send_request(port: u16, request: &Request) -> Result<Json, Failure> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        exchange(stream, request, Path::new(".")).await
    }

    #[tokio::test]
    async fn reads_run_concurrently_and_restart_is_exclusive() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let restart_gate = Arc::new(tokio::sync::Notify::new());
        let (target, _closed_tx) = FakeTarget::new(Some(Arc::clone(&restart_gate)));
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            IO_TIMEOUT,
        ));

        // Start a blocked `get`: a second `get` and `status` must complete
        // concurrently while the first is still waiting.
        let first_entered = target.entered.notified();
        let first = tokio::spawn(async move {
            send_request(
                port,
                &Request::Get {
                    paths: vec!["wait".to_owned()],
                },
            )
            .await
        });
        first_entered.await;

        let second = timeout(
            Duration::from_secs(2),
            send_request(
                port,
                &Request::Get {
                    paths: vec!["fast".to_owned()],
                },
            ),
        )
        .await
        .expect("concurrent get must not block behind first get")
        .unwrap();
        assert_eq!(second, json!({ "fast": 1 }));

        // Queue `restart`: it must wait until the active `get` finishes.
        let restart_entered = target.restart_entered.notified();
        let restart = tokio::spawn(async move { send_request(port, &Request::Restart).await });
        sleep(Duration::from_millis(30)).await;
        assert!(
            !restart.is_finished(),
            "restart must wait for active get to finish"
        );
        target.gate.notify_waiters();
        first.await.unwrap().unwrap();
        restart_entered.await;
        assert_eq!(
            target
                .restart_saw_active
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "restart must not overlap active reads"
        );

        // A `get` sent while `restart` runs must wait for `restart` to finish.
        let after = tokio::spawn(async move {
            send_request(
                port,
                &Request::Get {
                    paths: vec!["after".to_owned()],
                },
            )
            .await
        });
        sleep(Duration::from_millis(30)).await;
        assert!(
            !after.is_finished(),
            "get must wait for active restart to finish"
        );
        restart_gate.notify_one();
        restart.await.unwrap().unwrap();
        assert_eq!(after.await.unwrap().unwrap(), json!({ "after": 1 }));

        assert_eq!(
            send_request(port, &Request::Stop).await.unwrap(),
            json!({ "stopped": true })
        );
        assert_eq!(server.await.unwrap(), "stop");
    }

    #[tokio::test]
    async fn stop_rejects_queued_requests_as_busy() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, _closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            IO_TIMEOUT,
        ));

        let entered = target.entered.notified();
        let first = tokio::spawn(async move {
            send_request(
                port,
                &Request::Get {
                    paths: vec!["wait".to_owned()],
                },
            )
            .await
        });
        entered.await;

        // Queue `stop`, then queue a `get` behind it (write-preferring RwLock).
        let stop = tokio::spawn(async move { send_request(port, &Request::Stop).await });
        sleep(Duration::from_millis(20)).await;
        let late = tokio::spawn(async move {
            send_request(
                port,
                &Request::Get {
                    paths: vec!["fast".to_owned()],
                },
            )
            .await
        });
        sleep(Duration::from_millis(20)).await;

        target.gate.notify_waiters();
        assert_eq!(first.await.unwrap().unwrap(), json!({ "wait": 1 }));
        assert_eq!(stop.await.unwrap().unwrap(), json!({ "stopped": true }));
        let late_err = late.await.unwrap().unwrap_err();
        assert_eq!(late_err.kind, Kind::Busy);
        assert_eq!(server.await.unwrap(), "stop");
    }

    #[tokio::test]
    async fn idle_timeout_waits_for_active_requests() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, _closed_tx) = FakeTarget::new(None);
        let idle = Duration::from_millis(120);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            idle,
            IO_TIMEOUT,
        ));

        let entered = target.entered.notified();
        let slow = tokio::spawn(async move {
            send_request(
                port,
                &Request::Get {
                    paths: vec!["wait".to_owned()],
                },
            )
            .await
        });
        entered.await;
        // Stay active well past the idle timeout.
        sleep(Duration::from_millis(200)).await;
        assert!(
            !server.is_finished(),
            "daemon must not time out while a request is active"
        );
        target.gate.notify_waiters();
        assert_eq!(slow.await.unwrap().unwrap(), json!({ "wait": 1 }));

        // Idle countdown starts fresh after the active request finishes.
        sleep(idle / 2).await;
        assert!(
            !server.is_finished(),
            "daemon must wait the full idle timeout after the last reply"
        );

        let reason = timeout(Duration::from_secs(2), server)
            .await
            .expect("daemon exits after becoming idle")
            .unwrap();
        assert!(reason.starts_with("idle for "), "{reason}");
    }

    #[tokio::test]
    async fn stalled_reply_does_not_block_shutdown() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, _closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            Duration::from_millis(80),
        ));

        // Send a request whose 4 MB reply fills the TCP buffers, and never read.
        let mut stalled = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let entered = target.entered.notified();
        let huge = Request::Get {
            paths: vec!["huge".to_owned()],
        };
        stalled
            .write_all(request_line(&huge).as_bytes())
            .await
            .unwrap();
        entered.await;

        assert_eq!(
            send_request(port, &Request::Stop).await.unwrap(),
            json!({ "stopped": true })
        );
        let reason = timeout(Duration::from_secs(2), server)
            .await
            .expect("shutdown must not hang on a stalled reader")
            .unwrap();
        assert_eq!(reason, "stop");
        drop(stalled);
    }

    #[tokio::test]
    async fn connected_client_gets_busy_during_shutdown() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, _closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            IO_TIMEOUT,
        ));

        // Connect before `stop` without sending a request yet.
        let pending = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        sleep(Duration::from_millis(20)).await;

        assert_eq!(
            send_request(port, &Request::Stop).await.unwrap(),
            json!({ "stopped": true })
        );
        let err = exchange(
            pending,
            &Request::Get {
                paths: vec!["fast".to_owned()],
            },
            Path::new("."),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, Kind::Busy);
        assert_eq!(server.await.unwrap(), "stop");
    }

    #[tokio::test]
    async fn unaccepted_backlog_client_gets_busy_during_shutdown() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            IO_TIMEOUT,
        ));
        // Let `serve_loop` enter `select!`, then queue a TCP connection in the
        // kernel backlog AND trigger shutdown before `serve_loop` is polled
        // again, so the biased select breaks on shutdown before `accept()`.
        tokio::task::yield_now().await;
        let backlog = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        backlog.set_nonblocking(true).unwrap();
        let backlog = TcpStream::from_std(backlog).unwrap();
        closed_tx.send_replace(Some("gone".to_owned()));

        let err = exchange(backlog, &Request::Status, Path::new("."))
            .await
            .unwrap_err();
        assert_eq!(err.kind, Kind::Busy);
        assert_eq!(server.await.unwrap(), "DSLite went away: gone");
    }

    #[tokio::test]
    async fn large_request_during_shutdown_still_gets_busy() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(60),
            IO_TIMEOUT,
        ));
        tokio::task::yield_now().await;
        let backlog = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        backlog.set_nonblocking(true).unwrap();
        let backlog = TcpStream::from_std(backlog).unwrap();
        closed_tx.send_replace(Some("gone".to_owned()));

        // A ~2 MB request that cannot fit in the socket send buffer at once.
        let paths = (0..100_000)
            .map(|i| format!("g_signal_{i:06}"))
            .collect::<Vec<_>>();
        let err = exchange(backlog, &Request::Get { paths }, Path::new("."))
            .await
            .unwrap_err();
        assert_eq!(err.kind, Kind::Busy);
        assert_eq!(server.await.unwrap(), "DSLite went away: gone");
    }

    #[tokio::test]
    async fn huge_idle_timeout_does_not_overflow() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (target, _closed_tx) = FakeTarget::new(None);
        let server = tokio::spawn(serve_loop(
            listener,
            Arc::clone(&target),
            None,
            Duration::from_secs(u64::MAX),
            IO_TIMEOUT,
        ));
        assert_eq!(
            send_request(port, &Request::Stop).await.unwrap(),
            json!({ "stopped": true })
        );
        assert_eq!(server.await.unwrap(), "stop");
    }
}
