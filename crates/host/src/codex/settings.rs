//! Rebuild a private configuration, importing only typed preferences.
//! No raw TOML from the host is interpolated into the sandbox configuration.
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use super::home;

// macOS cannot install Codex's own sandbox a second time inside Seatbelt.
// The outer deny-by-default policy applies to the CLI and every tool process.
// The UI can use its assigned PTY. Shell tools use pipes because opening
// additional terminals would require access to other devices in /dev.
const CONFIG: &str = r#"
model_provider = "capos"
model = "gpt-5.5"
web_search = "disabled"
sandbox_mode = "danger-full-access"
features.plugins = false
features.code_mode = false
features.unified_exec_tty = false
agents.enabled = false
check_for_update_on_startup = false
cli_auth_credentials_store = "file"

[model_providers.capos]
name = "capOS"
base_url = "@BASE_URL@"
wire_api = "responses"
env_key = "CAPOS_PLACEHOLDER"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
"#;

const MAX_FILE: u64 = 1024 * 1024;

// Keep this allowlist typed all the way down. Even tui contains host names
// and connection settings that must stay outside the sandbox.
#[derive(Deserialize, Serialize)]
struct Preferences {
    model: Option<String>,
    model_reasoning_effort: Option<String>,
    model_reasoning_summary: Option<String>,
    model_verbosity: Option<String>,
    plan_mode_reasoning_effort: Option<String>,
    personality: Option<String>,
    tui: Option<Tui>,
    notice: Option<Notice>,
}

#[derive(Deserialize, Serialize)]
struct Tui {
    status_line: Option<Vec<String>>,
    status_line_use_colors: Option<bool>,
    terminal_title: Option<Vec<String>>,
    theme: Option<String>,
    sidebar_width_percent: Option<u8>,
    screen_reader_detection_done: Option<bool>,
    animations: Option<bool>,
    show_tooltips: Option<bool>,
    alternate_screen: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Notice {
    hide_rate_limit_model_nudge: Option<bool>,
}

pub(super) fn render(base_url: &str, inherit: bool, project: Option<&Path>) -> Result<String> {
    let defaults = CONFIG.replace("@BASE_URL@", base_url);
    if !inherit {
        return Ok(defaults);
    }
    let path = home::path().context("cannot locate host Codex config.toml")?;
    import(&defaults, &path, project).context("cannot import host Codex config.toml")
}

fn import(defaults: &str, path: &Path, project: Option<&Path>) -> Result<String> {
    let file = home::open(path, project, c"config.toml")?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o022 == 0 && meta.nlink() == 1,
        "expected a regular file owned by you with one link and no group or other write access"
    );
    let mut raw = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut raw)?;
    ensure!(raw.len() as u64 <= MAX_FILE, "config.toml exceeds 1 MiB");

    // TOML diagnostics can quote lines containing secrets.
    let prefs: Preferences =
        toml::from_str(&raw).map_err(|_| anyhow!("invalid TOML or unexpected preference type"))?;
    let mut config: toml::Table = toml::from_str(defaults)?;
    config.extend(toml::Table::try_from(prefs)?);
    Ok(toml::to_string(&config)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn nested_preferences_cannot_add_commands_or_change_routing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("config.toml"),
            r#"
model_verbosity = "low"
personality = "pragmatic"
[tui]
sidebar_width_percent = 39
terminal_title = ["model"]
theme = 'abc" # trailing'
default_hosts = { private = "host-only" }
[notice]
hide_rate_limit_model_nudge = true
other = "host-only"
"#,
        )
        .unwrap();
        let output = import(CONFIG, dir.path(), None).unwrap();
        assert!(!output.contains("host-only"));
        let config: toml::Table = toml::from_str(&output).unwrap();
        assert_eq!(config["model"].as_str(), Some("gpt-5.5"));
        assert_eq!(config["model_verbosity"].as_str(), Some("low"));
        assert_eq!(
            config["tui"]["sidebar_width_percent"].as_integer(),
            Some(39)
        );
        assert_eq!(config["tui"]["theme"].as_str(), Some(r#"abc" # trailing"#));
        assert_eq!(
            config["notice"]["hide_rate_limit_model_nudge"].as_bool(),
            Some(true)
        );
        assert_eq!(config["model_provider"].as_str(), Some("capos"));
    }

    #[test]
    fn rejects_unsafe_or_oversized_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(import(CONFIG, dir.path(), None).is_ok());
        assert!(import(CONFIG, dir.path(), Some(dir.path())).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(import(CONFIG, dir.path(), None).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, vec![b' '; MAX_FILE as usize + 1]).unwrap();
        assert!(import(CONFIG, dir.path(), None).is_err());
        fs::write(&path, "").unwrap();
        let target = dir.path().join("other");
        fs::hard_link(&path, &target).unwrap();
        assert!(import(CONFIG, dir.path(), None).is_err());
        fs::remove_file(&path).unwrap();
        symlink(target, path).unwrap();
        assert!(import(CONFIG, dir.path(), None).is_err());
    }
}
