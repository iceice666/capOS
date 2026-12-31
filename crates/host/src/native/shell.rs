//! Interactive Seatbelt session. No agent, proxy, host shell configuration
//! or project-selected command line is involved.
use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use capos::handlers::vm::{Interrupts, WorkspaceCopy};

use super::{TTY, parameter, run_child, staging_root, tty::Terminal, was_aborted};
use crate::changeset::NativeReview;
use crate::profile::Profile;

#[derive(Clone, clap::ValueEnum)]
enum Shell {
    Zsh,
    Fish,
}

#[derive(clap::Args)]
pub struct Options {
    /// Fish requires an approved tools bundle containing bin/fish.
    #[arg(value_enum, default_value = "zsh")]
    shell: Shell,
    #[arg(long, default_value = ".")]
    project: PathBuf,
    #[arg(long, hide = true)]
    activation: Option<String>,
}

const SHELL_POLICY: &str = r#"
(allow file-write* file-map-executable process-exec (subpath (param "WORK")))
(deny file-write-unlink (literal (param "WORK")))
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo"))
(allow file-read* file-map-executable (subpath "/usr/libexec/zsh"))
"#;

pub fn run(config: Option<PathBuf>, options: Options) -> Result<ExitCode> {
    let (preset, approval) =
        Profile::load(config.clone(), options.project)?.shell(options.activation.as_deref())?;
    let binary = match options.shell {
        Shell::Zsh => PathBuf::from("/bin/zsh"),
        Shell::Fish => preset.fish().context(
            "fish requires shell.tools = true and an approved bundle containing bin/fish",
        )?,
    };
    super::validate(&crate::Streams {
        tty: true,
        pipe: false,
    })?;
    let project = &approval.project;
    WorkspaceCopy::check_codex_root(project)?;
    if let Some(home) = std::env::var_os("HOME").and_then(|p| fs::canonicalize(p).ok()) {
        ensure!(
            !home.starts_with(project),
            "cannot stage the entire home directory"
        );
    }
    let interrupts = Interrupts::install()?;
    let root = staging_root()?;
    let scratch = root.path().join("scratch");
    let home = scratch.join("home");
    let tmp = scratch.join("tmp");
    let work = scratch.join("work");
    fs::create_dir(&scratch)?;
    fs::create_dir(&home)?;
    fs::create_dir(&tmp)?;
    let review = NativeReview::stage(config, project, &work)?;
    // Preserve the caller's subdirectory, but never start the host-side
    // sandbox launcher in a directory reached through a staged symlink.
    let cwd = std::env::current_dir()?.canonicalize()?;
    let start = work.join(
        cwd.strip_prefix(project)
            .unwrap_or(std::path::Path::new("")),
    );
    ensure!(
        start.is_dir() && start.canonicalize()? == start,
        "current directory unavailable in filtered project copy"
    );

    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .current_dir(start)
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("LANG", "en_US.UTF-8")
        .env("SHELL", &binary)
        .env("CAPOS_SANDBOX", "1");
    parameter(&mut cmd, "ROOT", root.path())?;
    parameter(&mut cmd, "SCRATCH", &scratch)?;
    parameter(&mut cmd, "WORK", &work)?;
    parameter(&mut cmd, "HOME", &home)?;
    parameter(&mut cmd, "TMP", &tmp)?;
    let mut policy = include_str!("offline.sb").to_owned();
    policy.push_str(SHELL_POLICY);
    policy.push_str(TTY);
    if let Some(tools) = &preset.tools {
        crate::codex::baseline::initialize(&work, &tools.bundle)?;
        tools.configure_command(&mut cmd, &mut policy, &scratch)?;
    }
    let mut terminal = Terminal::prepare(&mut cmd)?;
    parameter(&mut cmd, "PTY", terminal.slave_path())?;
    cmd.arg("-p").arg(policy).arg(binary);
    match options.shell {
        Shell::Zsh => {
            cmd.env("PS1", "[capOS] %1~ %# ").args(["-f", "-i"]);
        }
        Shell::Fish => {
            cmd.args([
                "--no-config",
                "-i",
                "-C",
                "function fish_prompt; printf '[capOS] %s > ' $PWD; end",
            ]);
        }
    }
    let idle = Duration::from_secs(preset.idle_seconds());
    eprintln!(
        "capos: offline macOS shell in a project copy. Exit saves edits for review. Ctrl-] discards."
    );
    let result = run_child(cmd, Some(&mut terminal), idle, Some(idle), &interrupts);
    if result.is_err() {
        terminal.reset_display();
    }
    drop(terminal);
    if !result.as_ref().is_err_and(was_aborted) {
        review.save(Some(approval), !matches!(result, Ok(0)))?;
    }
    Ok(ExitCode::from(result? as u8))
}
