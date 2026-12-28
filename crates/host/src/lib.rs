//! capOS host.
//!
//! A program is a Wasm component whose only imports are the capability
//! interface in `wit/capos.wit`. The host gives it a named set of handlers
//! when it starts. An effect the program holds no handler for cannot happen,
//! because the component has no other way to reach the host.

pub mod handlers;
pub mod manifest;
pub mod runtime;
#[cfg(target_os = "linux")]
pub mod vm_helper;
