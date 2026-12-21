//! A client for the debug server (DSLite) shipped with TI Code Composer
//! Studio 20 and later.
//!
//! DSLite started without arguments prints `{"port":N}` on stdout and serves
//! a JSON protocol over a websocket on `127.0.0.1:N`:
//!
//! ```text
//! request  {"id":n,"command":"a.b","data":[args...]}
//! reply    {"response":n,"data":...} or {"error":n,"data":{"message":...}}
//! event    {"event":"name","data":...}
//! ```
//!
//! Integers that do not fit a JSON double arrive as `"!bi:<decimal>"`
//! strings. The root module configures a target from a `.ccxml` file; each
//! debuggable core is then served on its own connection, obtained with
//! `createSubModule`.

mod connection;
mod debugger;
mod error;
mod process;

pub(crate) use connection::EVENT_BUFFER;
pub use connection::{Connection, Event, NO_ARGS, Reply};
pub use debugger::{Core, Cores, Debugger, Version};
pub use error::DsliteError;
pub use process::Process;
