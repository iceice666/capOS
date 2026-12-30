//! Project the CLI's existing login into a disposable guest configuration.
//! No refresh token, profile, history, plugin or other host settings follow it.
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

const MAX_FILE: u64 = 64 * 1024;
const INFERENCE: &str = "user:inference";

pub enum Login {
    Config(Vec<u8>),
    SetupToken(Vec<u8>),
}

impl Login {
    pub fn load(check: bool, project: Option<&Path>) -> Result<Self> {
        if check {
            return Ok(Self::Config(config("sk-ant-oat01-capos-offline")));
        }
        // Follow the CLI's own precedence for a user-provided setup token.
        if let Some(value) = std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN") {
            let token = value.to_str().context("invalid CLAUDE_CODE_OAUTH_TOKEN")?;
            validate(token)?;
            return Ok(Self::SetupToken(token.as_bytes().to_vec()));
        }
        let source = match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => {
                PathBuf::from(std::env::var_os("HOME").context("missing HOME")?).join(".claude")
            }
        };
        let login = read_config(&source, project).context(
            "cannot use Claude subscription login. Provide a private CLAUDE_CONFIG_DIR/.credentials.json or set CLAUDE_CODE_OAUTH_TOKEN from claude setup-token on the host (macOS Keychain is not mounted)"
        )?;
        Ok(Self::Config(login))
    }
}

fn validate(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty() && token.len() <= 8192 && token.bytes().all(|c| c.is_ascii_graphic()),
        "invalid Claude access token"
    );
    Ok(())
}

fn config(token: &str) -> Vec<u8> {
    serde_json::json!({
        "claudeAiOauth": { "accessToken": token, "scopes": [INFERENCE] }
    })
    .to_string()
    .into_bytes()
}

#[derive(Deserialize)]
struct Credentials {
    #[serde(rename = "claudeAiOauth")]
    login: OAuth,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OAuth {
    access_token: String,
    scopes: Vec<String>,
    expires_at: Option<u64>,
}

fn read_config(path: &Path, project: Option<&Path>) -> Result<Vec<u8>> {
    ensure!(path.is_absolute(), "CLAUDE_CONFIG_DIR must be absolute");
    let root = path.canonicalize()?;
    if let Some(project) = project {
        ensure!(
            !root.starts_with(project) && !project.starts_with(&root),
            "Claude login directory and project must be separate"
        );
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: the descriptor and one fixed NUL-terminated filename live through openat.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c".credentials.json".as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a fresh, owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "Claude credentials must be a private regular file owned by you"
    );
    let mut data = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_FILE,
        "Claude credentials exceed 64 KiB"
    );
    // Parser diagnostics can include the literal token. Never propagate them.
    let Ok(Credentials { login }) = serde_json::from_slice(&data) else {
        bail!("invalid Claude login file");
    };
    ensure!(
        login.scopes.iter().any(|s| s == INFERENCE),
        "missing user:inference scope"
    );
    if let Some(expires) = login.expires_at {
        ensure!(
            u128::from(expires) > SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
            "Claude login expired. Renew it in Claude Code on the host"
        );
    }
    validate(&login.access_token)?;
    Ok(config(&login.access_token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".credentials.json");
        fs::write(
            &file,
            json!({
                "claudeAiOauth": {
                    "accessToken": "test-only-access",
                    "refreshToken": "not-for-guest",
                    "scopes": ["user:profile", INFERENCE],
                    "expiresAt": 4102444800000_u64
                },
                "other": "not-for-guest"
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        (dir, file)
    }

    #[test]
    fn only_the_access_token_and_inference_scope_enter_the_vm() {
        let (dir, file) = fixture();
        fs::write(dir.path().join("settings.json"), "not-for-guest").unwrap();
        let before = fs::read(&file).unwrap();
        let projected = read_config(dir.path(), None).unwrap();
        assert_eq!(projected, config("test-only-access"));
        assert_eq!(fs::read(file).unwrap(), before);
        let project = dir.path().canonicalize().unwrap();
        assert!(read_config(dir.path(), Some(&project)).is_err());
    }

    #[test]
    fn expired_or_invalid_logins_fail_without_printing_secrets() {
        let (dir, file) = fixture();
        for login in [
            json!({"accessToken":"sensitive", "scopes":[INFERENCE], "expiresAt":1}),
            json!({"accessToken":"sensitive", "scopes":["user:profile"]}),
            json!({"accessToken":"sensitive\n", "scopes":[INFERENCE]}),
            json!({"accessToken":"sensitive", "scopes":[INFERENCE], "expiresAt":"sensitive"}),
        ] {
            fs::write(&file, json!({"claudeAiOauth":login}).to_string()).unwrap();
            let error = read_config(dir.path(), None).unwrap_err();
            assert!(!format!("{error:#}").contains("sensitive"));
        }
        fs::write(&file, vec![b' '; MAX_FILE as usize + 1]).unwrap();
        assert!(read_config(dir.path(), None).is_err());
    }

    #[test]
    fn refuses_shared_files_and_symlinks() {
        let (dir, file) = fixture();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_config(dir.path(), None).is_err());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        let target = dir.path().join("elsewhere");
        fs::rename(&file, &target).unwrap();
        symlink(&target, &file).unwrap();
        assert!(read_config(dir.path(), None).is_err());
    }
}
