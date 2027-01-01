//! capOS host.
//!
//! A program is a Wasm component whose only imports are the capability
//! interface in `wit/capos.wit`. The host gives it a named set of handlers
//! when it starts. An effect the program holds no handler for cannot happen,
//! because the component has no other way to reach the host.

pub mod exec_result;
pub mod handlers;
pub mod manifest;
pub mod runtime;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod vm_helper;
