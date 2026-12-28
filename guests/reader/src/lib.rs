//! The reader: a compiled program that only reads.
//!
//! It stands in for a long-lived program such as a harness or a tool. It
//! calls nothing but `workspace.read`, so that is the only function its
//! component imports, and the host can prove it cannot write, send a request
//! or run anything, whatever handlers it is given.

wit_bindgen::generate!({
    world: "program",
    path: "../../wit",
});

use capos::sandbox::caps::{Capability, Error};

struct Reader;

impl Guest for Reader {
    /// Reads the file named by `input` from the first workspace it was given.
    fn run(handlers: Vec<(String, Capability)>, input: String) -> Result<String, String> {
        let workspace = handlers
            .iter()
            .find_map(|(_, capability)| match capability {
                Capability::Workspace(handle) => Some(handle),
                _ => None,
            })
            .ok_or("no workspace was given")?;
        match workspace.read(input.trim()) {
            Ok(data) => Ok(String::from_utf8_lossy(&data).into_owned()),
            Err(Error::Denied(why)) => Err(format!("denied: {why}")),
            Err(Error::NotFound(what)) => Err(format!("not found: {what}")),
            Err(Error::Rejected(why)) => Err(format!("rejected: {why}")),
            Err(Error::Failed(why)) => Err(format!("failed: {why}")),
        }
    }
}

export!(Reader);
