//! Optional, prebuilt tools approved in the private catalog. No shell hooks,
//! environment import or Nix evaluation on behalf of a project.
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::native::{Sandbox, parameter};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DevTools {
    pub bundle: PathBuf,
    pub vendor: Option<PathBuf>,
}

// Only whole store outputs. The restrictive name grammar also keeps every
// generated Seatbelt literal and PATH component unambiguous.
fn store_path(path: &Path) -> Result<&str> {
    let s = path.to_str().context("non-UTF8 store path")?;
    let name = s
        .strip_prefix("/nix/store/")
        .context("expected a Nix store output")?;
    ensure!(
        name.len() > 33
            && name.len() <= 255
            && name.as_bytes()[32] == b'-'
            && name
                .bytes()
                .take(32)
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b)),
        "invalid Nix store output"
    );
    Ok(s)
}

fn policy(bundle: &Path, execute_tools: bool) -> Result<String> {
    let output = store_path(bundle)?;
    let manifest = bundle.join("store-paths");
    let meta = manifest
        .symlink_metadata()
        .context("missing tool closure manifest")?;
    ensure!(
        meta.is_file() && meta.len() <= 128 * 1024,
        "invalid tool closure manifest"
    );
    let list = fs::read_to_string(manifest)?;
    ensure!(!list.is_empty(), "empty tool closure");
    let exec = if execute_tools { " process-exec" } else { "" };
    let mut rule = format!(
        "(allow file-read-metadata (literal \"/nix\") (literal \"/nix/store\"))\n(allow file-read* file-map-executable{exec}\n",
    );
    for path in std::iter::once(output).chain(list.lines()) {
        writeln!(rule, "  (subpath \"{}\")", store_path(Path::new(path))?)?;
    }
    rule.push_str(")\n");
    Ok(rule)
}

/// The host's Git helpers can load libraries from the bundle. Only the
/// canonical Git executable named by the host may start.
pub(crate) fn git_policy(bundle: &Path) -> Result<String> {
    Ok(format!(
        "{}{}",
        super::baseline::GIT_POLICY,
        policy(bundle, false)?
    ))
}

impl DevTools {
    // A Nix-built capos links libiconv. The stdio bridge inside a client
    // without Nix access needs this library, not the tool executables.
    pub(crate) fn bridge_libraries(&self) -> Result<String> {
        let mut rule = String::new();
        for path in fs::read_to_string(self.bundle.join("store-paths"))?.lines() {
            let path = store_path(Path::new(path))?;
            if path.contains("-libiconv-") {
                writeln!(
                    rule,
                    r#"(allow file-read* file-map-executable (subpath "{path}/lib"))"#
                )?;
            }
        }
        Ok(rule)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        policy(&self.bundle, true)?;
        for name in ["git", "cargo", "rustc", "nix", "cc"] {
            ensure!(
                self.bundle.join("bin").join(name).is_file(),
                "missing {name} in dev tools"
            );
        }
        if let Some(vendor) = &self.vendor {
            store_path(vendor)?;
        }
        Ok(())
    }

    pub(super) fn configure(&self, sandbox: &mut Sandbox<'_>, scratch: &Path) -> Result<()> {
        self.configure_command(&mut sandbox.cmd, &mut sandbox.policy, scratch)
    }

    pub(crate) fn configure_command(
        &self,
        cmd: &mut std::process::Command,
        policy_text: &mut String,
        scratch: &Path,
    ) -> Result<()> {
        let bin = self.bundle.join("bin");
        let cargo = scratch.join("home/.cargo");
        let build = scratch.join("build");
        fs::create_dir(&cargo)?;
        fs::create_dir(&build)?;
        policy_text.push_str(&policy(&self.bundle, true)?);
        parameter(cmd, "BUILD", &build)?;
        policy_text.push_str(
            r#"
(allow file-write* file-map-executable process-exec (subpath (param "BUILD")))
(allow file-map-executable process-exec (subpath (param "TMP")))
"#,
        );
        let mut config = String::from("[net]\noffline = true\n");
        if let Some(vendor) = &self.vendor {
            parameter(cmd, "VENDOR", vendor)?;
            policy_text.push_str("(allow file-read* (subpath (param \"VENDOR\")))\n");
            writeln!(
                config,
                "[source.crates-io]\nreplace-with = 'vendored'\n[source.vendored]\ndirectory = '{}'",
                store_path(vendor)?
            )?;
        }
        fs::write(cargo.join("config.toml"), config)?;
        cmd.env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("CARGO_HOME", cargo)
        .env("CARGO_TARGET_DIR", build)
        .env(
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS",
            format!("-Lnative={}/lib", self.bundle.display()),
        )
        .env("CARGO_NET_OFFLINE", "true")
        .env("NIX_REMOTE", "dummy://")
        .env(
            "NIX_CONFIG",
            "experimental-features = nix-command flakes\nsubstituters =",
        )
        .env("SDKROOT", self.bundle.join("sdk"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_grants_cannot_cover_parent_paths_or_inject_rules() {
        let ok = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-nix-2.34.9+1";
        assert!(store_path(Path::new(ok)).is_ok());
        for bad in [
            "/nix/store",
            "/nix/store/..",
            "/tmp/private",
            &format!("{ok}/.."),
            &format!("{ok}\"))"),
            &format!("{ok}:extra"),
        ] {
            assert!(store_path(Path::new(bad)).is_err());
        }
    }
}
