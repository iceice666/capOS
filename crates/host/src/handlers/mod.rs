//! Handlers: the host-side objects that perform effects.
//!
//! A capability is a reference to a handler. A program can do only what the
//! handlers it holds do, so:
//!
//! - giving authority is giving a handler,
//! - reducing authority is wrapping a handler ([`fs::ReadOnly`],
//!   [`Destination::restrict`]),
//! - lending a credential without showing it is one more wrapper
//!   ([`credential::Credentialed`]),
//! - holding an effect for a decision is one more wrapper ([`hold::Held`]).
//!
//! A program in a microVM cannot call a handler for each file it writes. It
//! writes to a copy of its own, and what it changed comes to the workspace
//! handler afterwards as one effect, [`Workspace::export`].

pub mod changes;
pub mod credential;
pub mod exec;
pub mod export_check;
pub mod fs;
pub mod hold;
pub mod net;
#[cfg(unix)]
pub mod proxy;
pub mod review;
pub mod sensitive;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod vm;

use std::fmt;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::sync::Arc;

/// Why an effect did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The handler does not carry this authority.
    Denied(String),
    /// The target does not exist.
    NotFound(String),
    /// The effect was held for a decision and the decision was "no".
    Rejected(String),
    /// The effect was allowed, but failed.
    Failed(String),
    /// The host stopped the effect at its time limit. It displays and crosses
    /// the Wasm boundary like [`Error::Failed`]; callers that can report a
    /// structured outcome use the variant to tell a deadline from a fault.
    TimedOut(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Denied(why) => write!(f, "denied: {why}"),
            Error::NotFound(what) => write!(f, "not found: {what}"),
            Error::Rejected(why) => write!(f, "rejected: {why}"),
            Error::Failed(why) | Error::TimedOut(why) => write!(f, "failed: {why}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Outcome<T> = Result<T, Error>;

/// Authority over one directory tree.
pub trait Workspace: Send + Sync {
    fn describe(&self) -> String;
    fn list(&self, path: &str) -> Outcome<Vec<String>>;
    fn read(&self, path: &str) -> Outcome<Vec<u8>>;
    /// Reads at most limit bytes for a review, returning None for larger files.
    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>>;
    fn write(&self, path: &str, data: &[u8]) -> Outcome<()>;
    /// A handler limited to a directory inside this tree. It keeps every
    /// restriction this handler has.
    fn subdir(&self, path: &str) -> Outcome<Arc<dyn Workspace>>;
    /// Gives the directory for a virtual machine to look at. The machine
    /// never writes to it: what it writes stays in a copy of its own, and
    /// comes back through [`Self::export`].
    fn mount(&self) -> Outcome<Mount>;
    /// Says why a tool on the host acts by itself on the file at `path`, if
    /// one does: an editor that reads it when the folder is opened, for
    /// example. The handler only says so. A wrapper decides what follows
    /// from it, see [`sensitive`].
    fn sensitive(&self, path: &str) -> Option<String>;
    /// Extra context from a fixed baseline, when the grant has one.
    fn review_note(&self, _change: &changes::Change) -> Option<String> {
        None
    }
    /// Takes the changes a program made in a virtual machine and makes them
    /// in the workspace. Returns the changes it did not make, with the
    /// reason for each. An error means it made none.
    fn export(&self, changes: &changes::Changes) -> Outcome<Vec<changes::Refusal>>;
}

/// A directory that a virtual machine may look at.
///
/// The directory is an open descriptor, not a path: it names the directory
/// the handler holds, whatever happens to that directory's path afterwards.
#[derive(Debug)]
pub struct Mount {
    pub dir: OwnedFd,
    pub mode: MountMode,
}

/// The underlying directory is always shared read-only with the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountMode {
    ReadOnly,
    /// Write to a guest-only layer and discard it at shutdown.
    Scratch,
    /// Offer the guest layer to the workspace's export policy.
    Export,
}

/// Header names and values, in order. A name may be there more than once.
pub type Headers = Vec<(String, String)>;

/// The body of a request or of a response. It is read as it is needed, so a
/// body of any size passes through without being held in memory.
pub struct Body<'a> {
    reader: Box<dyn Read + 'a>,
    length: Option<u64>,
}

impl<'a> Body<'a> {
    pub fn empty() -> Self {
        Self::from_reader(io::empty(), Some(0))
    }

    pub fn from_slice(bytes: &'a [u8]) -> Self {
        Self::from_reader(bytes, Some(bytes.len() as u64))
    }

    /// `length` is the number of bytes `reader` gives, when that is known
    /// before it is read.
    pub fn from_reader(reader: impl Read + 'a, length: Option<u64>) -> Self {
        Self {
            reader: Box::new(reader),
            length,
        }
    }

    pub fn length(&self) -> Option<u64> {
        self.length
    }

    pub fn is_empty(&self) -> bool {
        self.length == Some(0)
    }

    /// The size in words, for a record of the request.
    pub fn size(&self) -> String {
        match self.length {
            Some(length) => format!("{length} bytes"),
            None => "length not known".into(),
        }
    }

    /// Reads the whole body into memory. Fails when it is longer than
    /// `limit` bytes.
    pub fn into_bytes(self, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.reader
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::other(format!(
                "the body is longer than {limit} bytes"
            )));
        }
        Ok(bytes)
    }
}

impl Body<'static> {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let length = bytes.len() as u64;
        Self::from_reader(io::Cursor::new(bytes), Some(length))
    }
}

impl Read for Body<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buffer)
    }
}

impl fmt::Debug for Body<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Body({})", self.size())
    }
}

/// The status and headers of a response, and its body still to be read.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Body<'static>,
}

/// Authority to send some HTTP methods to paths under one prefix of one
/// origin.
pub trait Destination: Send + Sync {
    fn describe(&self) -> String;
    /// `scheme://host[:port]` in lower case, without the port when it is the
    /// usual one for the scheme.
    fn origin(&self) -> String;
    /// Says whether this handler carries the authority for a request. It
    /// sends nothing and asks nobody.
    fn permits(&self, method: &str, path: &str) -> Outcome<()>;
    /// Sends one request and returns when the status and headers of the
    /// response are there. The handler decides where the request goes, so
    /// it ignores headers such as `host` that could say otherwise.
    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body<'_>,
    ) -> Outcome<Response>;
    /// A handler with fewer methods, a longer prefix, or both. Asking for
    /// more than this handler has is an error.
    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult<T = String> {
    pub exit_code: i32,
    pub stdout: T,
    pub stderr: T,
    /// Changes the program made to a workspace it was given that were not
    /// kept, each with the name of the workspace and the reason.
    pub refused: Vec<String>,
}

/// A bounded capture of one guest output stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

impl From<String> for Captured {
    fn from(text: String) -> Self {
        Self {
            bytes: text.into_bytes(),
            truncated: false,
        }
    }
}

impl<T> ExecResult<T> {
    pub fn map_output<U>(self, convert: impl Fn(T) -> U) -> ExecResult<U> {
        ExecResult {
            exit_code: self.exit_code,
            stdout: convert(self.stdout),
            stderr: convert(self.stderr),
            refused: self.refused,
        }
    }
}

/// Authority to run a program that the effect system cannot see into.
pub trait Executor: Send + Sync {
    fn describe(&self) -> String;
    /// Runs `argv` with exactly the handlers in `grants`.
    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult>;

    /// Text executors and policy wrappers go through their usual checks.
    fn exec_bytes(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult<Captured>> {
        self.exec(argv, grants)
            .map(|result| result.map_output(Captured::from))
    }
}

/// One handler of any kind.
#[derive(Clone)]
pub enum Handler {
    Workspace(Arc<dyn Workspace>),
    Destination(Arc<dyn Destination>),
    Executor(Arc<dyn Executor>),
}

impl Handler {
    pub fn describe(&self) -> String {
        match self {
            Handler::Workspace(handler) => handler.describe(),
            Handler::Destination(handler) => handler.describe(),
            Handler::Executor(handler) => handler.describe(),
        }
    }
}

/// A named set of handlers: all the authority a program or a child process
/// gets.
pub type HandlerSet = Vec<(String, Handler)>;
