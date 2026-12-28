//! Executor handlers.

use std::sync::Mutex;

use super::{ExecResult, Executor, HandlerSet, Outcome};

/// One call received by a [`FakeExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub argv: Vec<String>,
    /// Name and description of each handler the caller gave away.
    pub grants: Vec<(String, String)>,
}

/// An executor that runs nothing.
///
/// It records what it was asked to run and with which handlers, and reports
/// that back. Tests use it to see what an executor is handed.
#[derive(Default)]
pub struct FakeExecutor {
    calls: Mutex<Vec<Call>>,
}

impl FakeExecutor {
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl Executor for FakeExecutor {
    fn describe(&self) -> String {
        "executor (fake: runs nothing)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        let call = Call {
            argv: argv.to_vec(),
            grants: grants
                .iter()
                .map(|(name, handler)| (name.clone(), handler.describe()))
                .collect(),
        };
        let mut stdout = format!("not run (fake executor): {}\n", argv.join(" "));
        for (name, description) in &call.grants {
            stdout.push_str(&format!("  would receive {name} = {description}\n"));
        }
        self.calls.lock().unwrap().push(call);
        Ok(ExecResult {
            exit_code: 0,
            stdout,
            stderr: String::new(),
            refused: Vec::new(),
        })
    }
}
