//! Versioned, machine-readable result for one execution.
//!
//! The host writes this document to a channel the caller chose, never mixed
//! with the command's output. Callers must check the version and the
//! consistency of the fields before treating a command as successful.

use serde::{Deserialize, Serialize};

/// Default schema. Resource reporting is an explicit opt-in.
pub const VERSION: u32 = 1;
pub const METERED_VERSION: u32 = 2;
/// Streaming `env run` only. Cancellation isn't part of `exec --result`.
pub const CONTROLLED_VERSION: u32 = 3;

/// One microVM request. Configuration is not a measurement; missing samples
/// (including when launch is refused) are never substituted with zeroes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub vcpus: u8,
    pub guest_ram_mib: u32,
    pub timeout_seconds: u64,
    pub control_limit_mib: u32,
    pub helper_elapsed_ms: Option<u64>,
    pub helper_sampled_peak_rss_bytes: Option<u64>,
    pub control_sampled_peak_bytes: Option<u64>,
    pub control_exceeded: bool,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Resources>, D::Error> {
    Resources::deserialize(d).map(Some)
}

/// What happened to an execution request as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The command ran and its exit code is known.
    Completed,
    /// The host refused to launch or apply the request.
    Denied,
    /// The host's time limit expired before the command ended.
    TimedOut,
    /// The runtime, helper or control channel failed to produce a command
    /// result.
    EnvironmentError,
    /// The owner cancelled the running command and the VM was reaped.
    Cancelled,
}

/// A stable code for the reason the request ended as it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The host refused the request or a capability.
    Denied,
    /// The host stopped the VM at its deadline.
    Timeout,
    /// The VM runtime, helper or control channel failed.
    EnvironmentFailed,
    /// Explicit cancellation on the owning connection (version 3).
    Cancelled,
    /// Host control storage limit stopped the VM (version 2).
    ControlLimit,
    /// The command exited 0, but not every change could be kept.
    ExportIncomplete,
}

/// One terminal result, independent of guest output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecOutcome {
    pub version: u32,
    pub outcome: Outcome,
    /// The command's exit status when it is known; never a zero placeholder.
    pub exit_code: Option<i32>,
    /// A stable error code, or null when the command completed normally.
    pub error_code: Option<ErrorCode>,
    /// Monotonic elapsed time in milliseconds.
    pub duration_ms: u64,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub resources: Option<Resources>,
}

impl ExecOutcome {
    pub fn completed(exit_code: i32, duration_ms: u64) -> Self {
        Self {
            version: VERSION,
            resources: None,
            outcome: Outcome::Completed,
            exit_code: Some(exit_code),
            error_code: None,
            duration_ms,
        }
    }

    /// The command exited 0 but the host did not keep every change. The CLI
    /// still exits 3, matching its pre-existing export rule.
    pub fn export_incomplete(duration_ms: u64) -> Self {
        Self {
            version: VERSION,
            resources: None,
            outcome: Outcome::Completed,
            exit_code: Some(0),
            error_code: Some(ErrorCode::ExportIncomplete),
            duration_ms,
        }
    }

    pub fn denied(duration_ms: u64) -> Self {
        Self {
            version: VERSION,
            resources: None,
            outcome: Outcome::Denied,
            exit_code: None,
            error_code: Some(ErrorCode::Denied),
            duration_ms,
        }
    }

    pub fn timed_out(duration_ms: u64) -> Self {
        Self {
            version: VERSION,
            resources: None,
            outcome: Outcome::TimedOut,
            exit_code: None,
            error_code: Some(ErrorCode::Timeout),
            duration_ms,
        }
    }

    pub fn environment_error(duration_ms: u64) -> Self {
        Self {
            version: VERSION,
            resources: None,
            outcome: Outcome::EnvironmentError,
            exit_code: None,
            error_code: Some(ErrorCode::EnvironmentFailed),
            duration_ms,
        }
    }

    pub fn cancelled(duration_ms: u64) -> Self {
        Self {
            version: CONTROLLED_VERSION,
            resources: None,
            outcome: Outcome::Cancelled,
            exit_code: None,
            error_code: Some(ErrorCode::Cancelled),
            duration_ms,
        }
    }

    pub fn metered(mut self, resources: Resources) -> Self {
        self.version = METERED_VERSION;
        if resources.control_exceeded {
            self.error_code = Some(ErrorCode::ControlLimit);
        }
        self.resources = Some(resources);
        self
    }

    /// One JSON document with a final newline.
    pub fn to_json(&self) -> String {
        let mut text = serde_json::to_string(self).expect("exec result always serializes");
        text.push('\n');
        text
    }

    /// Reads and validates one complete result document.
    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text =
            std::str::from_utf8(bytes).map_err(|_| "result is not valid UTF-8".to_owned())?;
        let result: Self =
            serde_json::from_str(text).map_err(|error| format!("invalid result JSON: {error}"))?;
        result.validate()?;
        Ok(result)
    }

    /// Rejects version mismatches and fields that contradict each other.
    pub fn validate(&self) -> Result<(), String> {
        match (&self.resources, self.version) {
            (None, VERSION | CONTROLLED_VERSION) => (),
            (Some(r), METERED_VERSION)
                if (1..=2).contains(&r.vcpus)
                    && (128..=4096).contains(&r.guest_ram_mib)
                    && (1..=600).contains(&r.timeout_seconds)
                    && (1..=512).contains(&r.control_limit_mib) =>
            {
                if r.control_exceeded {
                    if self.outcome != Outcome::EnvironmentError {
                        return Err("control limit cannot carry a command result".into());
                    }
                    return self.reject_exit_code(ErrorCode::ControlLimit);
                }
            }
            _ => return Err("unsupported result version or invalid resource configuration".into()),
        }
        match self.outcome {
            Outcome::Completed => {
                let Some(code) = self.exit_code else {
                    return Err("completed result requires exit_code".into());
                };
                if !(0..=255).contains(&code) {
                    return Err(format!("exit_code {code} is outside 0-255"));
                }
                match self.error_code {
                    None => {}
                    Some(ErrorCode::ExportIncomplete)
                        if code == 0 && self.version != CONTROLLED_VERSION => {}
                    Some(other) => {
                        return Err(format!(
                            "completed result has incompatible error_code {other:?}"
                        ));
                    }
                }
            }
            Outcome::Denied => self.reject_exit_code(ErrorCode::Denied)?,
            Outcome::TimedOut => self.reject_exit_code(ErrorCode::Timeout)?,
            Outcome::EnvironmentError => self.reject_exit_code(ErrorCode::EnvironmentFailed)?,
            Outcome::Cancelled if self.version == CONTROLLED_VERSION => {
                self.reject_exit_code(ErrorCode::Cancelled)?
            }
            Outcome::Cancelled => return Err("cancellation requires a controlled run".into()),
        }
        Ok(())
    }

    fn reject_exit_code(&self, expected: ErrorCode) -> Result<(), String> {
        if self.exit_code.is_some() {
            return Err(format!(
                "{:?} result must not carry an exit_code",
                self.outcome
            ));
        }
        if self.error_code != Some(expected) {
            return Err(format!(
                "{:?} result requires error_code {expected:?}",
                self.outcome
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_examples_serialize_and_parse_exactly() {
        let examples = [
            (
                ExecOutcome::completed(0, 12),
                "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":12}\n",
            ),
            (
                ExecOutcome::completed(124, 99),
                "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":124,\"error_code\":null,\"duration_ms\":99}\n",
            ),
            (
                ExecOutcome::export_incomplete(40),
                "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":\"export_incomplete\",\"duration_ms\":40}\n",
            ),
            (
                ExecOutcome::denied(3),
                "{\"version\":1,\"outcome\":\"denied\",\"exit_code\":null,\"error_code\":\"denied\",\"duration_ms\":3}\n",
            ),
            (
                ExecOutcome::timed_out(1004),
                "{\"version\":1,\"outcome\":\"timed_out\",\"exit_code\":null,\"error_code\":\"timeout\",\"duration_ms\":1004}\n",
            ),
            (
                ExecOutcome::environment_error(8),
                "{\"version\":1,\"outcome\":\"environment_error\",\"exit_code\":null,\"error_code\":\"environment_failed\",\"duration_ms\":8}\n",
            ),
            (
                ExecOutcome::cancelled(15),
                "{\"version\":3,\"outcome\":\"cancelled\",\"exit_code\":null,\"error_code\":\"cancelled\",\"duration_ms\":15}\n",
            ),
        ];
        for (result, text) in examples {
            assert_eq!(result.to_json(), text);
            assert_eq!(ExecOutcome::parse(text.as_bytes()).unwrap(), result);
        }
    }

    #[test]
    fn incompatible_versions_and_inconsistent_fields_are_rejected() {
        let cases = [
            "{\"version\":1,\"outcome\":\"cancelled\",\"exit_code\":null,\"error_code\":\"cancelled\",\"duration_ms\":1}\n",
            "{\"version\":3,\"outcome\":\"cancelled\",\"exit_code\":0,\"error_code\":\"cancelled\",\"duration_ms\":1}\n",
            "{\"version\":3,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":\"export_incomplete\",\"duration_ms\":1}\n",
            "{\"version\":2,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":null,\"error_code\":null,\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"denied\",\"exit_code\":0,\"error_code\":\"denied\",\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"denied\",\"exit_code\":null,\"error_code\":null,\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"timed_out\",\"exit_code\":null,\"error_code\":\"denied\",\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"environment_error\",\"exit_code\":null,\"error_code\":\"timeout\",\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":\"timeout\",\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":1,\"error_code\":\"export_incomplete\",\"duration_ms\":1}\n",
            "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":1,\"extra\":true}\n",
        ];
        for text in cases {
            assert!(
                ExecOutcome::parse(text.as_bytes()).is_err(),
                "accepted {text}"
            );
        }
    }

    #[test]
    fn truncated_non_utf8_and_empty_results_are_rejected() {
        for bytes in [
            &b""[..],
            &b"{\"version\":1"[..],
            b"{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":0}\x00",
            b"{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":0,\"note\":\"\xff\"}",
        ] {
            assert!(ExecOutcome::parse(bytes).is_err());
        }
    }
}
