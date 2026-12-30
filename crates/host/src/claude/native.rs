//! Run a trusted host CLI using macOS Seatbelt and the same audited Messages
//! destination as the VM. Only the live client gets access to Keychain.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use capos::handlers::fs::{DirWorkspace, ReadOnly};
use capos::handlers::net::ClaudeInference;
use capos::handlers::vm::{Interrupts, WorkspaceCopy};
use capos::handlers::{Error, ExecResult, Executor, Handler, HandlerSet, MountMode, Outcome};

use super::{Options, execute_vm};
use crate::Streams;
use crate::native::socket_tests::{Broker, SocketTests};
use crate::native::{self, Sandbox, parameter};

// Offline checks can also run shell fixtures with system tools.
const CHECK: &str = r#"
(allow process-exec (literal "/bin/sh") (literal "/bin/bash")
    (literal "/usr/bin/curl") (literal "/bin/sleep"))
"#;

const KEYCHAIN: &str = r#"
(allow process-exec (literal "/usr/bin/security"))
(allow mach-lookup (global-name "com.apple.SecurityServer"))
(allow file-read* (literal (param "KEYCHAIN")))
"#;

struct Native<'a> {
    interrupts: &'a Interrupts,
    project_copy: WorkspaceCopy,
    binary: PathBuf,
    root: tempfile::TempDir,
    check: bool,
    socket_tests: Option<SocketTests>,
    streams: Streams,
    timeout: Duration,
}

pub(super) fn run(
    options: Options,
    route: Arc<ClaudeInference>,
    args: &[String],
) -> Result<ExitCode> {
    native::validate(&options.streams)?;
    let interrupts = Interrupts::install()?;
    let profiled = options.profile.is_some();
    let mut project_copy = if profiled {
        // The credential filter includes .claude and .codex at every depth.
        WorkspaceCopy::codex()
    } else {
        WorkspaceCopy {
            exclude: options.exclude.into_iter().map(Into::into).collect(),
            exclude_gitignore: options.exclude_gitignore,
            ..WorkspaceCopy::default()
        }
    };
    if let Some(mib) = options.project_mib {
        project_copy.max_bytes = u64::from(mib) * 1024 * 1024;
    }
    if let Some(entries) = options.project_entries {
        project_copy.max_entries = entries as usize;
    }
    if options.socket_tests.is_some() {
        project_copy
            .exclude
            .extend(["CLAUDE.md", "CLAUDE.local.md", ".mcp.json"].map(Into::into));
    }
    let native = Native {
        interrupts: &interrupts,
        project_copy,
        binary: native::executable("claude", options.binary)?,
        root: native::staging_root()?,
        streams: options.streams,
        check: options.check,
        socket_tests: options.socket_tests,
        timeout: Duration::from_secs(options.limits.timeout.unwrap_or(600)),
    };
    let mut grants = vec![("inference".into(), Handler::Destination(route))];
    if let Some(path) = options.project {
        let path = path.canonicalize().context("cannot open Claude project")?;
        if profiled {
            WorkspaceCopy::check_codex_root(&path)?;
            let home = fs::canonicalize(env::var_os("HOME").context("missing HOME")?)
                .context("cannot resolve HOME")?;
            ensure!(
                !home.starts_with(&path),
                "select a project below HOME instead of the entire home directory"
            );
            if let Some(dir) = env::var_os("CLAUDE_CONFIG_DIR") {
                let dir = fs::canonicalize(dir).context("cannot resolve CLAUDE_CONFIG_DIR")?;
                ensure!(
                    !dir.starts_with(&path) && !path.starts_with(dir),
                    "Claude configuration and project must be separate"
                );
            }
        }
        ensure!(
            !native.root.path().starts_with(&path),
            "the project contains the private staging directory"
        );
        let workspace = ReadOnly::scratch(Arc::new(DirWorkspace::open(&path)?));
        grants.push(("project".into(), Handler::Workspace(workspace)));
    }
    if !native.check {
        eprintln!("capos: native macOS CLI has Keychain access. Only run a trusted binary.");
    }
    execute_vm(&native, args, grants)
}

impl Executor for Native<'_> {
    fn describe(&self) -> String {
        "native Claude Code (macOS Seatbelt)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        let exit_code = self
            .launch(argv, grants)
            .map_err(|e| Error::Failed(format!("{e:#}")))?;
        Ok(ExecResult {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            refused: Vec::new(),
        })
    }
}

impl Native<'_> {
    fn launch(&self, argv: &[String], grants: HandlerSet) -> Result<i32> {
        let root = self.root.path();
        let scratch = root.join("scratch");
        let work = scratch.join("work");
        let tmp = scratch.join("tmp");
        fs::create_dir(&scratch)?;
        let [(name, Handler::Destination(destination)), rest @ ..] = &grants[..] else {
            bail!("missing inference destination");
        };
        ensure!(name == "inference", "unexpected destination");
        let tools = match rest {
            [] => {
                fs::create_dir(&work)?;
                ""
            }
            [(name, Handler::Workspace(project))] if name == "project" => {
                let mount = project.mount()?;
                ensure!(
                    mount.mode == MountMode::Scratch,
                    "expected disposable project"
                );
                self.project_copy.stage(&mount.dir, &work).with_context(|| {
                    format!(
                        "cannot copy project with --project-mib {} and --project-entries {} (try --exclude-gitignore or --exclude NAME)",
                        self.project_copy.max_bytes / (1024 * 1024),
                        self.project_copy.max_entries
                    )
                })?;
                "Read,Glob,Grep"
            }
            _ => bail!("unexpected native grant"),
        };
        let mut sandbox = Sandbox::new(root, &self.binary, destination.clone(), "")?;
        let broker = self
            .socket_tests
            .as_ref()
            .map(|tests| Broker::start(tests, &mut sandbox, root))
            .transpose()?;
        let cmd = &mut sandbox.cmd;
        let policy = &mut sandbox.policy;
        policy.push_str(r#"(allow file-write* (subpath (param "SCRATCH")))"#);
        if self.check {
            policy.push_str(CHECK);
            let home = scratch.join("home");
            let config = home.join(".claude");
            fs::create_dir_all(&config)?;
            cmd.env("HOME", home)
                .env("CLAUDE_CONFIG_DIR", config)
                .env("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-capos-offline");
        } else {
            let home = PathBuf::from(env::var_os("HOME").context("missing HOME")?);
            ensure!(home.is_absolute(), "HOME must be absolute");
            parameter(
                cmd,
                "KEYCHAIN",
                &home.join("Library/Keychains/login.keychain-db"),
            )?;
            policy.push_str(KEYCHAIN);
            cmd.env("HOME", home)
                .env("USER", env::var_os("USER").context("missing USER")?);
            if let Some(dir) = env::var_os("CLAUDE_CONFIG_DIR") {
                ensure!(
                    Path::new(&dir).is_absolute(),
                    "CLAUDE_CONFIG_DIR must be absolute"
                );
                cmd.env("CLAUDE_CONFIG_DIR", dir);
            }
        }
        if self.streams.tty {
            if self.check {
                policy.push_str(
                    "(allow file-read* file-map-executable process-exec (literal \"/bin/stty\"))\n",
                );
            }
            cmd.env("IS_DEMO", "1");
        }
        cmd.env("CLAUDE_CODE_TMPDIR", &tmp)
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
            .env("CLAUDE_CODE_ATTRIBUTION_HEADER", "0")
            .env("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1")
            .env("CLAUDE_CODE_MAX_RETRIES", "0")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("ENABLE_TOOL_SEARCH", "false");
        let mut args = [
            if broker.is_some() {
                "--restricted"
            } else {
                "--safe-mode"
            },
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--tools",
            tools,
            "--disallowedTools=WebSearch,WebFetch",
        ]
        .map(String::from)
        .to_vec();
        if let Some(broker) = &broker {
            cmd.env("MCP_TOOL_TIMEOUT", "410000");
            args.extend([
                "--disable-slash-commands".into(),
                "--allowedTools=mcp__capos__cargo_test".into(),
                "--settings".into(),
                r#"{"disableAllHooks":true}"#.into(),
                "--mcp-config".into(),
                broker.claude(),
            ]);
        }
        if !self.streams.tty {
            args.push("--no-session-persistence".into());
        }
        args.extend_from_slice(argv);
        sandbox.run(&self.streams, self.timeout, self.interrupts, &args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn profile_accepts_only_an_approved_invocation_and_optional_prompt() {
        let parse = |args: &[&str]| {
            crate::Cli::try_parse_from(["capos", "claude"].into_iter().chain(args.iter().copied()))
        };
        assert!(parse(&["--activation", "token", "--check"]).is_err());
        assert!(parse(&["--profile", "review", "--activation", "token", "--"]).is_ok());
        for flag in [
            "--native",
            "--binary=/bin/sh",
            "--review=.",
            "--subscription",
            "--max-requests=1",
            "--timeout=600",
            "--control-mib=512",
            "--pipe",
            "--tty",
        ] {
            assert!(
                parse(&["--profile", "review", "--check", flag]).is_err(),
                "accepted profile override {flag}"
            );
        }
        for args in [
            &["--dangerously-skip-permissions"][..],
            &["-p"],
            &["one", "two"],
        ] {
            let mut argv = vec!["--profile", "review", "--check", "--"];
            argv.extend_from_slice(args);
            let crate::Command::Claude(options) = parse(&argv).unwrap().command else {
                unreachable!()
            };
            let error = options.resolve_profile(None).err().unwrap();
            assert!(error.to_string().contains("only one prompt"), "{error}");
        }
    }

    #[test]
    #[ignore = "interactive, uses the installed Claude Code and the current macOS Keychain login"]
    fn keychain_tui_reaches_local_messages_only() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("README"), "Offline TUI check").unwrap();
        let cli = crate::Cli::parse_from([
            "capos",
            "claude",
            "--native",
            "--tty",
            "--timeout",
            "45",
            "--exclude-gitignore",
            "--project",
            project.path().to_str().unwrap(),
        ]);
        let crate::Command::Claude(options) = cli.command else {
            unreachable!()
        };
        let route = Arc::new(
            ClaudeInference::check_subscription()
                .with_native_tui()
                .with_request_limit(2),
        );
        assert_eq!(run(options, route.clone(), &[]).unwrap(), ExitCode::SUCCESS);
        assert!(route.checked());
    }

    #[test]
    #[ignore = "uses the installed Claude Code and the current macOS Keychain login"]
    fn keychain_login_reaches_local_messages_only() {
        let cli = crate::Cli::parse_from(["capos", "claude", "--native", "--timeout", "30"]);
        let crate::Command::Claude(options) = cli.command else {
            unreachable!()
        };
        let route = Arc::new(ClaudeInference::check_subscription().with_request_limit(1));
        let args = ["--print".into(), "Reply with capos-inference-ok".into()];
        assert_eq!(
            run(options, route.clone(), &args).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(route.checked());
    }
}
