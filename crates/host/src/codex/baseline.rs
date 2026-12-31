//! Give a filtered scratch copy a single local commit for status and diff.
//! Git only sees the staged tree. The host's .git is never an input.
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use crate::native;

// The preference reader needs no project access. Only the baseline commands
// get the extra rules below to read the copy and initialize its .git.
pub(super) const GIT_POLICY: &str = r#"
(version 1)
(deny default)
(deny process-fork)
(allow process-exec (literal (param "GIT")))
(deny file-read* (with errno 2))
(allow sysctl-read)
(allow file-read* file-map-executable (subpath "/usr/lib") (subpath "/System"))
(allow file-read* (literal "/") (literal "/dev/null") (literal "/dev/urandom")
    (literal "/dev/random"))
(allow file-write-data (literal "/dev/null"))
"#;

const POLICY: &str = r#"
(allow file-read-metadata (literal "/private") (literal "/private/tmp")
    (literal (param "ROOT")) (literal (param "SCRATCH")))
(allow file-read* (subpath (param "WORK")))
(allow file-write* (subpath (param "REPO")))
"#;

pub(crate) fn initialize(work: &Path, bundle: &Path) -> Result<()> {
    let git = bundle.join("bin/git").canonicalize()?;
    let policy = format!("{}{POLICY}", super::tools::git_policy(bundle)?);
    let scratch = work.parent().context("missing scratch directory")?;
    let root = scratch.parent().context("missing staging root")?;
    let repo = work.join(".git");
    fs::create_dir(&repo).context("expected a fresh project copy without .git")?;
    fs::create_dir(repo.join("info"))?;
    // Preserve the exact bytes of staged files, even for projects declaring
    // custom filters or working-tree encodings in .gitattributes.
    fs::write(
        repo.join("info/attributes"),
        "* !filter !text !eol !ident !working-tree-encoding !crlf\n",
    )?;
    native::isolate_descriptors()?;
    let run = |args: &[&str]| -> Result<()> {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        native::parameter(&mut cmd, "GIT", &git)?;
        native::parameter(&mut cmd, "ROOT", root)?;
        native::parameter(&mut cmd, "SCRATCH", scratch)?;
        native::parameter(&mut cmd, "WORK", work)?;
        native::parameter(&mut cmd, "REPO", &repo)?;
        let status = cmd
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .current_dir(work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .args(["-p", &policy])
            .arg(&git)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "maintenance.auto=false",
            ])
            .args(["-c", "user.name=capOS", "-c", "user.email=capos@localhost"])
            .args(args)
            .status()
            .context("cannot start sandboxed Git")?;
        ensure!(
            status.success(),
            "Git baseline {} failed ({status})",
            args[0]
        );
        Ok(())
    };
    run(&["init", "--quiet", "--template=", "--initial-branch=main"])?;
    run(&["add", "--force", "--all", "--", "."])?;
    run(&[
        "commit",
        "--quiet",
        "--allow-empty",
        "-m",
        "capOS project copy",
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use capos::handlers::Workspace;
    use capos::handlers::fs::DirWorkspace;
    use capos::handlers::vm::WorkspaceCopy;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    #[test]
    #[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
    fn git_diff_starts_at_the_filtered_project_copy() -> Result<()> {
        let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").context("missing tools")?);
        let git = bundle.join("bin/git");
        let project = tempfile::tempdir()?;
        let src = project.path();
        fs::write(src.join(".git"), "gitdir: /outside")?;
        fs::write(src.join(".gitignore"), "ignored\n")?;
        fs::write(
            src.join(".gitattributes"),
            "* working-tree-encoding=BROKEN\n",
        )?;
        fs::write(src.join("ignored"), "omitted")?;
        fs::write(src.join(".env"), "omitted")?;
        fs::write(src.join("-input"), "original\n")?;
        symlink("/outside", src.join("link"))?;
        let root = native::staging_root()?;
        let work = root.path().join("scratch/work");
        fs::create_dir(work.parent().unwrap())?;
        let grant = DirWorkspace::open(src)?.mount()?;
        WorkspaceCopy::codex().stage(&grant.dir, &work)?;
        initialize(&work, &bundle)?;
        let inspect = |args: &[&str]| -> Result<String> {
            let output = Command::new(&git)
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&work)
                .args(args)
                .output()?;
            ensure!(output.status.success(), "Git failed: {output:?}");
            Ok(String::from_utf8(output.stdout)?)
        };
        assert_eq!(inspect(&["status", "--porcelain"])?, "");
        assert_eq!(
            inspect(&["ls-files"])?,
            "-input\n.gitattributes\n.gitignore\nlink\n"
        );
        assert_eq!(inspect(&["remote"])?, "");
        fs::write(work.join("-input"), "edited\n")?;
        assert!(inspect(&["diff", "HEAD"])?.contains("-original\n+edited"));
        assert_eq!(fs::read_to_string(src.join("-input"))?, "original\n");
        assert_eq!(fs::read_to_string(src.join(".git"))?, "gitdir: /outside");
        assert!(initialize(&work, &bundle).is_err());
        Ok(())
    }
}
