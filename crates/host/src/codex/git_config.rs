//! Rebuild a disposable Git config after creating the baseline. An isolated
//! Git parser sees one verified input descriptor, never the project.
use std::collections::BTreeMap;
use std::env;
use std::fmt::Write;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use super::tools;
use crate::native;

pub(super) fn install(home: &Path, project: &Path, bundle: &Path) -> Result<()> {
    let host = PathBuf::from(env::var_os("HOME").context("missing HOME")?);
    ensure!(host.is_absolute(), "HOME must be absolute");
    let xdg = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| host.join(".config"));
    let mut prefs = BTreeMap::new();
    // Git reads the XDG file first. Later values in ~/.gitconfig win.
    for path in [xdg.join("git/config"), host.join(".gitconfig")] {
        if let Some(file) = source(&path, project)? {
            read(file, bundle, &mut prefs)?;
        }
    }
    fs::create_dir(home)?;
    fs::write(home.join(".gitconfig"), render(&prefs)?)?;
    Ok(())
}

fn source(path: &Path, project: &Path) -> Result<Option<File>> {
    let resolved = match path.canonicalize() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    ensure!(
        !path.starts_with(project) && !resolved.starts_with(project),
        "Git preferences must be outside the project"
    );
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&resolved)?;
    let meta = file.metadata()?;
    // Home Manager links to root-owned immutable files in the Nix store.
    let store = resolved.starts_with("/nix/store") && meta.uid() == 0;
    // SAFETY: geteuid takes no arguments.
    let owned = meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1;
    ensure!(
        meta.is_file() && (store || owned) && meta.mode() & 0o022 == 0,
        "unsafe global Git config file"
    );
    ensure!(meta.len() <= 1024 * 1024, "global Git config exceeds 1 MiB");
    Ok(Some(file))
}

type Preferences = BTreeMap<(&'static str, &'static str), String>;

fn read(file: File, bundle: &Path, prefs: &mut Preferences) -> Result<()> {
    let policy = tools::git_policy(bundle)?;
    let git = bundle.join("bin/git").canonicalize()?;
    native::isolate_descriptors()?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    native::parameter(&mut cmd, "GIT", &git)?;
    let output = cmd
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir("/")
        .arg("-p")
        .arg(policy)
        .arg(git)
        .args([
            "config",
            "--file",
            "-",
            "--no-includes",
            "--null",
            "--get-regexp",
            r"^(user\.(name|email)|init\.defaultbranch|pull\.rebase)$",
        ])
        .stdin(file)
        // Git diagnostics may contain private config data.
        .stderr(Stdio::null())
        .output()?;
    // git config exits 1 if no names matched.
    ensure!(
        output.status.success() || (output.status.code() == Some(1) && output.stdout.is_empty()),
        "cannot parse global Git config"
    );
    collect(&output.stdout, prefs)
}

fn collect(bytes: &[u8], prefs: &mut Preferences) -> Result<()> {
    let text = std::str::from_utf8(bytes).context("non-UTF8 Git preference")?;
    for entry in text.split_terminator('\0') {
        let (name, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        let key = match name {
            "user.name" => ("user", "name"),
            "user.email" => ("user", "email"),
            "init.defaultbranch" => ("init", "defaultBranch"),
            "pull.rebase" => ("pull", "rebase"),
            _ => continue,
        };
        ensure!(
            value.len() <= 1024 && !value.chars().any(char::is_control),
            "invalid value for {name}"
        );
        prefs.insert(key, value.to_owned());
    }
    Ok(())
}

fn render(prefs: &Preferences) -> Result<String> {
    let mut config = String::new();
    for ((section, key), value) in prefs {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        writeln!(config, "[{section}]\n\t{key} = \"{escaped}\"")?;
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_literal_preferences_survive_and_later_values_win() -> Result<()> {
        let mut prefs = Preferences::new();
        collect(
            b"user.name\nFirst\0credential.helper\nsecret\0pull.rebase\0",
            &mut prefs,
        )?;
        collect(
            b"user.name\nA \"B\" \\ #;C\0alias.cmd\n!echo nope\0",
            &mut prefs,
        )?;
        assert_eq!(
            render(&prefs)?,
            "[pull]\n\trebase = \"true\"\n[user]\n\tname = \"A \\\"B\\\" \\\\ #;C\"\n"
        );
        let err = collect(
            b"user.name\nsecret\n[include]\npath=/tmp/secret\0",
            &mut prefs,
        )
        .unwrap_err();
        assert!(!err.to_string().contains("secret"));
        Ok(())
    }

    #[test]
    fn config_links_cannot_select_project_files_or_unsafe_sources() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let project = root.join("project");
        fs::create_dir(&project)?;
        let config = root.join("config");
        let link = root.join(".gitconfig");
        assert!(source(&link, &project)?.is_none());
        fs::write(&config, "")?;
        symlink(&config, &link)?;
        assert!(source(&link, &project)?.is_some());
        fs::set_permissions(&config, fs::Permissions::from_mode(0o666))?;
        assert!(source(&link, &project).is_err());
        fs::write(project.join("config"), "")?;
        symlink(project.join("config"), root.join("other"))?;
        assert!(source(&root.join("other"), &project).is_err());
        Ok(())
    }
}
