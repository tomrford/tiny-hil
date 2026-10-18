//! The daemon: one process per user that owns DSLite and the target, and
//! the CLI's client for it.
//!
//! `tiny-hil start` stops the running daemon, if there is one, then spawns
//! the same binary as `tiny-hil __daemon`, detached, with the resolved
//! [`Settings`]. The daemon takes a lock in the runtime directory and
//! brings the target up, printing a JSON line on stdout for each step,
//! which `start` passes on to its stderr. Only then does it listen on a
//! localhost TCP port, write the port beside the lock, and print a last
//! line, its status or why it failed, which `start` waits for.
//! A daemon whose `start` went away keeps going.
//!
//! While a daemon holds the lock but is not serving, starting up or
//! exiting, every command fails with [`Kind::Busy`].
//!
//! The daemon serves one connection at a time, each carrying one JSON
//! request line and one JSON reply line, so no two commands ever overlap.
//! Like DSLite's own websocket, the port is open to every local user.
//!
//! It exits on `stop` (which a new `start` sends), after its idle timeout,
//! after a failed `restart`, and when DSLite stops answering in time
//! ([`Kind::Lost`]) or goes away. On the way out it sets the target running
//! if it is halted.

use std::fs::File;
use std::io::{self, BufRead as _, Write as _};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, sleep, timeout};

use crate::config::Settings;
use crate::error::{Failure, Kind};
use crate::session::Session;

/// Overrides the runtime directory, for tests and unusual setups.
pub const RUNTIME_DIR_VAR: &str = "TINY_HIL_RUNTIME_DIR";

/// The hidden command that runs the daemon.
pub const DAEMON_COMMAND: &str = "__daemon";

/// How long `stop` waits for the daemon to exit after it replied.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the daemon waits for a connection's request line.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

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

async fn exchange(stream: TcpStream, request: &Request, dir: &Path) -> Result<Json, Failure> {
    let mut line = serde_json::to_string(request).expect("requests serialise");
    line.push('\n');
    let (receiver, mut sender) = stream.into_split();
    sender
        .write_all(line.as_bytes())
        .await
        .map_err(|err| daemon_error("sending to the daemon", &err))?;
    let mut reply = String::new();
    BufReader::new(receiver)
        .read_line(&mut reply)
        .await
        .map_err(|err| daemon_error("reading the daemon's reply", &err))?;
    parse_reply(&reply, dir)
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
    let exe = std::env::current_exe().map_err(|err| failed("finding tiny-hil", err))?;
    let mut command = std::process::Command::new(exe);
    command
        .arg(DAEMON_COMMAND)
        .arg(serde_json::to_string(settings).expect("settings serialise"))
        .stdin(Stdio::null())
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
    command
        .spawn()
        .map_err(|err| failed("starting the daemon", err))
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
    eprintln!("tiny-hil daemon {} serving", std::process::id());

    let reason = loop {
        let accepted = tokio::select! {
            biased;
            reason = session.closed() => break format!("DSLite went away: {reason}"),
            accepted = timeout(idle_timeout, listener.accept()) => accepted,
        };
        match accepted {
            Err(_) => break format!("idle for {idle_timeout:?}"),
            Ok(Err(err)) => eprintln!("accepting: {err}"),
            Ok(Ok((stream, _))) => {
                if let Some(reason) = answer(stream, &session).await {
                    break reason;
                }
            }
        }
    };
    eprintln!("exiting: {reason}");
    drop(listener);
    let _ = std::fs::remove_file(port_file(&dir));
    // A failed restart can leave the target halted at reset or at `main`.
    if !session.release().await {
        eprintln!("could not make sure the target is running");
    }
    Ok(())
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

async fn ready(session: &Session) -> Result<Json, Failure> {
    let mut status = session.status().await?;
    status["state"] = json!("ready");
    Ok(status)
}

/// Answers one connection. Returns why the daemon should exit, if it
/// should.
async fn answer(stream: TcpStream, session: &Session) -> Option<String> {
    let (receiver, mut sender) = stream.into_split();
    let mut line = String::new();
    let read = timeout(READ_TIMEOUT, BufReader::new(receiver).read_line(&mut line)).await;
    if !matches!(read, Ok(Ok(1..))) {
        return None;
    }
    let (result, exit) = match serde_json::from_str::<Request>(&line) {
        Ok(request) => handle(request, session).await,
        Err(err) => (
            Err(Failure::new(
                Kind::Daemon,
                format!("unreadable request: {err}"),
            )),
            None,
        ),
    };
    let reply = match result {
        Ok(json) => Reply::Ok(json),
        Err(failure) => Reply::Error(failure),
    };
    let mut text = serde_json::to_string(&reply).expect("replies serialise");
    text.push('\n');
    if let Err(err) = sender.write_all(text.as_bytes()).await {
        eprintln!("replying: {err}");
    }
    exit
}

/// Carries out one request. Returns its result, and why the daemon should
/// exit after replying, if it should.
async fn handle(request: Request, session: &Session) -> (Result<Json, Failure>, Option<String>) {
    // Whatever failed, a failed restart leaves the target in no known state.
    let restart = request == Request::Restart;
    let result = match request {
        Request::Stop => return (Ok(json!({ "stopped": true })), Some("stop".to_owned())),
        Request::Restart => session
            .restart()
            .await
            .map(|()| json!({ "restarted": true })),
        Request::Status => ready(session).await,
        Request::Get { paths } => session.get(&paths).await.map(Json::Object),
        Request::Set { values } => session
            .set(&values)
            .await
            .map(|()| json!({ "written": values.len() })),
    };
    match result {
        Err(mut failure) => {
            // Whatever failed, if DSLite has gone, that is the failure.
            if session.is_closed() {
                failure.kind = Kind::Lost;
            }
            if restart || failure.kind == Kind::Lost {
                return stopped(failure);
            }
            (Err(failure), None)
        }
        result => (result, None),
    }
}

fn stopped(mut failure: Failure) -> (Result<Json, Failure>, Option<String>) {
    let reason = failure.message.clone();
    failure.message.push_str("; tiny-hil has stopped");
    (Err(failure), Some(reason))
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
            assert_eq!(
                serde_json::from_str::<Request>(&line).unwrap(),
                Request::Stop
            );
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
}
