//! Read only the active ChatGPT grant for the host Responses proxy.
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, ensure};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use capos::handlers::credential::Secret;
use serde::Deserialize;

use super::home;

const MAX_FILE: u64 = 64 * 1024;

pub(super) fn load(project: Option<&Path>) -> Result<(Secret, Secret)> {
    read_login(&home::path()?, project).context(
        "cannot use ChatGPT subscription. Run `codex login` with ChatGPT on the host using file storage ($CODEX_HOME/auth.json)",
    )
}

#[derive(Deserialize)]
struct Login {
    auth_mode: Option<String>,
    #[serde(rename = "OPENAI_API_KEY")]
    api_key: Option<serde::de::IgnoredAny>,
    personal_access_token: Option<serde::de::IgnoredAny>,
    bedrock_api_key: Option<serde::de::IgnoredAny>,
    bedrock_access_keys: Option<serde::de::IgnoredAny>,
    tokens: Tokens,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    account_id: String,
}

fn read_login(path: &Path, project: Option<&Path>) -> Result<(Secret, Secret)> {
    let file = home::open(path, project, c"auth.json")?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0 && meta.nlink() == 1,
        "Codex auth.json must be a private regular file owned by you with a single link"
    );
    let mut data = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= MAX_FILE,
        "Codex auth.json exceeds 64 KiB"
    );

    // Parser diagnostics can contain credential values. Leave inactive sessions,
    // ID tokens and refresh tokens out of the deserialized login entirely.
    let login: Login = serde_json::from_slice(&data).map_err(|_| {
        anyhow!("expected a Codex ChatGPT login with an access token and account ID")
    })?;
    // Codex saves an optional platform key with some ChatGPT logins. Its
    // explicit mode wins. Legacy files infer another mode if a key exists.
    ensure!(
        match login.auth_mode.as_deref() {
            Some("chatgpt") => true,
            None =>
                login.api_key.is_none()
                    && login.personal_access_token.is_none()
                    && login.bedrock_api_key.is_none()
                    && login.bedrock_access_keys.is_none(),
            _ => false,
        },
        "expected a ChatGPT login in Codex auth.json"
    );
    let Tokens {
        access_token,
        account_id,
    } = login.tokens;
    ensure!(
        (1..=256).contains(&account_id.len())
            && account_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "invalid ChatGPT account ID"
    );
    validate_access_token(&access_token)?;
    let access = Secret::new(access_token).map_err(|e| anyhow!(e))?;
    let account = Secret::new(account_id).map_err(|e| anyhow!(e))?;
    Ok((access, account))
}

// Only the fixed ChatGPT upstream authenticates a token. Check a JWT's
// expiration locally to give an actionable error before launching the CLI.
fn validate_access_token(token: &str) -> Result<()> {
    let invalid = || anyhow!("invalid ChatGPT access token");
    let core = token.trim_end_matches('=');
    ensure!(
        !core.is_empty()
            && token.len() <= 16 * 1024
            && core
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._~+/".contains(&c)),
        "invalid ChatGPT access token"
    );
    if !token.contains('.') {
        return Ok(());
    }
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid());
    };
    ensure!(
        !header.is_empty() && !signature.is_empty(),
        "invalid ChatGPT access token"
    );
    #[derive(Deserialize)]
    struct Claims {
        exp: u64,
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload).map_err(|_| invalid())?;
    let claims: Claims = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    ensure!(
        claims.exp > SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        "ChatGPT access token expired"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth.json");
        fs::write(
            &auth,
            json!({
                "auth_mode":"chatgpt", "OPENAI_API_KEY":"unused-api-key",
                "tokens":{"access_token":"host-access", "account_id":"account-123",
                          "id_token":"host-profile", "refresh_token":"host-refresh"},
                "other_sessions":[{"tokens":{"access_token":"inactive"}}]
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
        (dir, auth)
    }

    #[test]
    fn active_login_is_read_only_and_legacy_chatgpt_files_work() {
        let (dir, auth) = fixture();
        let before = fs::read(&auth).unwrap();
        read_login(dir.path(), None).unwrap();
        assert_eq!(fs::read(&auth).unwrap(), before);
        let payload = URL_SAFE_NO_PAD.encode(br#"{"exp":4102444800}"#);
        fs::write(
            &auth,
            json!({
                "tokens":{"access_token":format!("e30.{payload}.c2ln"),"account_id":"account-123"}
            })
            .to_string(),
        )
        .unwrap();
        read_login(dir.path(), None).unwrap();
    }

    #[test]
    fn invalid_or_expired_grants_fail_without_disclosing_credentials() {
        let (dir, auth) = fixture();
        let bad_exp = URL_SAFE_NO_PAD.encode(br#"{"exp":"sensitive"}"#);
        let expired = URL_SAFE_NO_PAD.encode(br#"{"exp":1}"#);
        for value in [
            json!({"OPENAI_API_KEY":"sensitive"}),
            json!({"auth_mode":"apikey","tokens":{"access_token":"sensitive","account_id":"acct"}}),
            json!({"OPENAI_API_KEY":"sensitive","tokens":{"access_token":"test","account_id":"acct"}}),
            json!({"personal_access_token":"sensitive","tokens":{"access_token":"test","account_id":"acct"}}),
            json!({"tokens":{"access_token":"sensitive\n","account_id":"acct"}}),
            json!({"tokens":{"access_token":"sensitive","account_id":"acct\n"}}),
            json!({"tokens":{"access_token":"sensitive","account_id":""}}),
            json!({"tokens":{"access_token":"sensitive","account_id":{"invalid":"sensitive"}}}),
            json!({"tokens":{"access_token":"sensitive"}}),
            json!({"tokens":{"access_token":"sensitive.!.sig","account_id":"acct"}}),
            json!({"tokens":{"access_token":format!("sensitive.{bad_exp}.sig"),"account_id":"acct"}}),
            json!({"tokens":{"access_token":format!("sensitive.{expired}.sig"),"account_id":"acct"}}),
        ] {
            fs::write(&auth, value.to_string()).unwrap();
            let error = read_login(dir.path(), None).unwrap_err();
            assert!(!format!("{error:#}").contains("sensitive"));
        }
        fs::write(&auth, vec![b' '; MAX_FILE as usize + 1]).unwrap();
        assert!(read_login(dir.path(), None).is_err());
    }

    #[test]
    fn rejects_overlapping_projects_and_credential_aliases() {
        let (dir, auth) = fixture();
        let child = dir.path().join("project");
        fs::create_dir(&child).unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let alias = sibling.path().join("alias");
        symlink(dir.path(), &alias).unwrap();
        for project in [dir.path(), dir.path().parent().unwrap(), &child, &alias] {
            assert!(read_login(dir.path(), Some(project)).is_err());
        }
        assert!(read_login(&alias, None).is_err());
        fs::hard_link(&auth, sibling.path().join("copy")).unwrap();
        assert!(read_login(dir.path(), None).is_err());
    }

    #[test]
    fn rejects_shared_files_symbolic_links_and_non_regular_files() {
        let (dir, auth) = fixture();
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_login(dir.path(), None).is_err());
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o600)).unwrap();
        let target = dir.path().join("target");
        fs::rename(&auth, &target).unwrap();
        symlink(&target, &auth).unwrap();
        assert!(read_login(dir.path(), None).is_err());
        fs::remove_file(&auth).unwrap();
        fs::create_dir(&auth).unwrap();
        assert!(read_login(dir.path(), None).is_err());
    }
}
