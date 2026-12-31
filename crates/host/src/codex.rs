//! A disposable Codex installation and project, backed by one host-held
//! Responses grant. No login files, CLI argument forwarding or shared daemon
//! enter the sandbox, including when the host uses a ChatGPT subscription.
use std::env;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use capos::handlers::credential::Secret;
use capos::handlers::fs::DirWorkspace;
use capos::handlers::net::CodexInference;
use capos::handlers::vm::{Interrupts, WorkspaceCopy};
use capos::handlers::{Error, ExecResult, Executor, Handler, HandlerSet, Outcome, Workspace};

use super::changeset::NativeReview;
use super::native::test_broker::{Broker, TestConfig};
use super::native::{self, Sandbox};
use super::profile::Profile;
use super::{Streams, execute_vm};

mod baseline;
pub(crate) mod export;
mod git_config;
mod home;
mod login;
mod settings;
pub(crate) mod tools;

pub(crate) const DEFAULT_IDLE_TIMEOUT: u64 = 3600;

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("mode").required(true).args(["native", "profile"])))]
pub struct Options {
    /// Run a trusted installed macOS CLI. Requires Apple Silicon.
    #[arg(long)]
    native: bool,
    /// Load an approved Codex profile from this project (default current directory).
    #[arg(long, value_name = "NAME", conflicts_with_all = [
        "binary", "review", "tty", "pipe", "subscription", "inherit_config", "model",
        "timeout", "idle_timeout", "max_requests",
    ])]
    profile: Option<String>,
    #[arg(long, hide = true, requires = "profile", conflicts_with = "native")]
    activation: Option<String>,
    /// Trusted native executable or npm codex.js (default PATH).
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Copy this project, skipping .git, .codex, common secrets and .gitignore matches.
    /// With --profile, select the approved project root.
    #[arg(long)]
    project: Option<PathBuf>,
    /// Save edits for review, including partial edits on timeout or failure.
    #[arg(long, requires = "project")]
    review: bool,
    /// Run interactively. Ctrl-] aborts without saving a change set.
    #[arg(short = 't', long, conflicts_with = "pipe")]
    tty: bool,
    /// Read the prompt from non-terminal stdin.
    #[arg(long, conflicts_with = "prompt")]
    pipe: bool,
    /// Use the host's existing Codex ChatGPT login instead of OPENAI_API_KEY.
    #[arg(long)]
    subscription: bool,
    /// Import selected model and terminal preferences from the host Codex config.toml.
    #[arg(long)]
    inherit_config: bool,
    /// Answer locally without credentials or upstream. Profiles run this check without a TTY.
    #[arg(long)]
    check: bool,
    /// Limit valid inference attempts across all tools and retries.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_requests: Option<u32>,
    /// Fixed time limit in seconds (1..=600, default 600 without --tty).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=600))]
    timeout: Option<u64>,
    /// Seconds without terminal input or output before stopping (default 3600 with --tty).
    #[arg(long, requires = "tty", conflicts_with = "timeout", value_parser = clap::value_parser!(u64).range(1..))]
    idle_timeout: Option<u64>,
    /// Select the Responses model, overriding any inherited model.
    #[arg(long)]
    model: Option<String>,
    /// One literal prompt, never CLI options.
    #[arg(last = true)]
    prompt: Option<String>,
}

// Resolve npm's launcher without running JS outside Seatbelt or granting
// access to the whole node_modules tree.
pub(crate) fn binary(path: Option<PathBuf>) -> Result<PathBuf> {
    let cli = native::executable("codex", path)?;
    if !cli.ends_with("bin/codex.js") {
        return Ok(cli);
    }
    let package = cli
        .parent()
        .and_then(Path::parent)
        .context("invalid npm installation")?;
    let vendor = "vendor/aarch64-apple-darwin/bin/codex";
    for dir in [
        package.join("node_modules/@openai/codex-darwin-arm64"),
        package.join("../codex-darwin-arm64"),
        package.to_owned(),
    ] {
        let path = dir.join(vendor);
        if path.is_file() {
            return native::executable("codex", Some(path));
        }
    }
    bail!("cannot locate npm's native Codex executable. Pass --binary with a trusted native CLI")
}

// Some models route even shell commands through this bundled executable.
// Resolve it beside the native CLI, never via PATH or the project directory.
pub(crate) fn code_mode_host(cli: &Path) -> Option<PathBuf> {
    if !cli.ends_with("codex") {
        return None;
    }
    let helper = cli.with_file_name("codex-code-mode-host");
    let meta = helper.symlink_metadata().ok()?;
    (meta.is_file()
        && meta.uid() == cli.metadata().ok()?.uid()
        && meta.mode() & 0o111 != 0
        && meta.mode() & 0o022 == 0)
        .then_some(helper)
}

const CODE_MODE_POLICY: &str = r#"
(allow file-read* file-map-executable process-exec (literal (param "CODE_MODE_HOST")))
"#;

// Codex probes ancestors for optional configuration. Report files outside
// the grant as absent instead of failing startup with EPERM.
const READ_DENIAL: &str = "(deny file-read* (with errno 2))";

// Codex checks managed preferences again at thread/start. Only allow the
// Codex preferences domain, never SecurityServer or the login Keychain.
const POLICY: &str = r#"
(allow mach-lookup (global-name "com.apple.system.opendirectoryd.libinfo")
    (global-name "com.apple.cfprefsd.daemon") (global-name "com.apple.cfprefsd.agent")
    (local-name "com.apple.cfprefsd.agent"))
(allow ipc-posix-shm-read* (ipc-posix-name-prefix "apple.cfprefs."))
(allow user-preference-read (preference-domain "com.openai.codex"))
(allow file-read-metadata (literal "/private") (literal "/private/tmp") (literal (param "ROOT")))
(allow file-read* file-map-executable process-exec (subpath "/bin") (subpath "/usr/bin"))
(allow file-write* (subpath (param "WORK")) (subpath (param "HOME")) (subpath (param "TMP")))
(deny file-write-unlink (literal (param "WORK")))
"#;

struct Codex {
    root: tempfile::TempDir,
    binary: PathBuf,
    settings: String,
    tools: Option<tools::DevTools>,
    test_config: Option<TestConfig>,
    streams: Streams,
    timeout: Duration,
    idle_timeout: Option<Duration>,
    aborted: AtomicBool,
    interrupts: Interrupts,
}

pub fn run(config: Option<PathBuf>, mut options: Options) -> Result<ExitCode> {
    let mut test_config = None;
    let mut inherit_git_config = false;
    let mut export_commits = false;
    let (binary, project, approval, tools) = if let Some(name) = options.profile {
        let root = options.project.unwrap_or_else(|| ".".into());
        let (profile, approval) =
            Profile::load(config.clone(), root)?.codex(&name, options.activation.as_deref())?;
        if profile.socket_tests || profile.pty_tests {
            test_config = Some(TestConfig {
                agent: "Codex",
                config: config.clone(),
                approval: approval.clone(),
                tools: profile.tools.clone().context("missing test tools")?,
                sockets: profile.socket_tests,
                pty: profile.pty_tests,
                check: options.check,
            });
        }
        options.subscription = profile.subscription;
        options.inherit_config = profile.inherit_config;
        options.review = profile.review;
        options.tty = profile.tty && !options.check;
        options.model = profile.model;
        options.max_requests = profile.max_requests;
        options.timeout = profile.timeout;
        options.idle_timeout = profile.idle_timeout;
        inherit_git_config = profile.inherit_git_config;
        export_commits = profile.export_commits;
        (
            profile.binary,
            Some(approval.project.clone()),
            Some(approval),
            profile.tools,
        )
    } else {
        let project = options
            .project
            .map(|path| path.canonicalize().context("cannot open Codex project"))
            .transpose()?;
        (binary(options.binary)?, project, None, None)
    };
    let streams = Streams {
        pipe: options.pipe,
        tty: options.tty,
    };
    native::validate(&streams)?;
    if !options.check && !options.tty && !options.pipe && options.prompt.is_none() {
        if approval.is_some() {
            bail!("non-interactive Codex profile requires a prompt after --");
        }
        bail!("pass a prompt after -- or use --pipe or --tty");
    }
    let mut route = match (options.subscription, options.check) {
        (true, true) => CodexInference::check_subscription(),
        (false, true) => CodexInference::check(),
        (true, false) => {
            let (token, account) = login::load(project.as_deref())?;
            CodexInference::subscription(token, account).map_err(|e| anyhow!(e))?
        }
        (false, false) => {
            let key = env::var("OPENAI_API_KEY").context(
                "set OPENAI_API_KEY on the host, use --subscription or use --check offline",
            )?;
            let key = Secret::new(key).map_err(|e| anyhow!(e))?;
            CodexInference::new(key).map_err(|e| anyhow!(e))?
        }
    };
    let base_url = route.base_url();
    if options.check {
        eprintln!(
            "capos: offline Codex check (synthetic Responses stream at {base_url}/responses)"
        );
    } else {
        if options.subscription {
            eprintln!("capos: using the host's ChatGPT subscription. No API key fallback.");
        }
        eprintln!(
            "capos: POST {base_url}/responses only. Inference may transmit any data Codex can read."
        );
    }
    if let Some(limit) = options.max_requests {
        route = route.with_request_limit(limit);
    }
    let route = Arc::new(route);
    let session = Codex {
        root: native::staging_root()?,
        binary,
        settings: settings::render(&base_url, options.inherit_config, project.as_deref())?,
        tools,
        test_config,
        streams,
        timeout: Duration::from_secs(options.timeout.unwrap_or(600)),
        idle_timeout: (options.tty && options.timeout.is_none())
            .then(|| Duration::from_secs(options.idle_timeout.unwrap_or(DEFAULT_IDLE_TIMEOUT))),
        aborted: AtomicBool::new(false),
        interrupts: Interrupts::install()?,
    };
    let scratch = session.root.path().join("scratch");
    fs::create_dir(&scratch)?;
    let work = scratch.join("work");
    let mut review = None;
    if let Some(project) = project {
        ensure!(
            !session.root.path().starts_with(&project),
            "project contains staging directory"
        );
        WorkspaceCopy::check_codex_root(&project)?;
        if let Some(home) = env::var_os("HOME").and_then(|p| fs::canonicalize(p).ok()) {
            ensure!(
                !home.starts_with(&project),
                "select a project below HOME instead of the entire home directory"
            );
        }
        if options.review {
            if config.is_none() {
                let dir = PathBuf::from(env::var_os("HOME").context("missing HOME")?)
                    .join(".config/capos");
                ensure!(dir.is_absolute(), "HOME must be absolute");
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .context("cannot create private capOS directory")?;
            }
            review = Some(NativeReview::stage(config, &project, &work)?);
        } else {
            let mount = DirWorkspace::open(&project)?.mount()?;
            WorkspaceCopy::codex().stage(&mount.dir, &work)?;
        }
        if let Some(tools) = &session.tools {
            baseline::initialize(&work, &tools.bundle)?;
            if export_commits && let Some(review) = &mut review {
                review.track_commits(&work, &tools.bundle);
            }
            if inherit_git_config {
                git_config::install(&scratch.join("home"), &project, &tools.bundle)
                    .context("cannot import global Git preferences")?;
            }
        }
    } else {
        fs::create_dir(&work)?;
    }
    let mut args = vec!["--no-daemon".into()];
    if !options.tty {
        args.extend(["exec", "--ephemeral", "--skip-git-repo-check"].map(String::from));
    }
    if let Some(model) = options.model {
        args.push(format!("--model={model}"));
    }
    if let Some(prompt) = options.prompt {
        args.extend(["--".into(), prompt]);
    } else if !options.tty {
        args.push(
            if options.pipe {
                "-"
            } else {
                "Reply with capos-inference-ok"
            }
            .into(),
        );
    }
    eprintln!("capos: macOS Seatbelt isolates Codex and its tools. Codex's inner sandbox is off.");
    if let Some(idle) = session.idle_timeout {
        eprintln!(
            "capos: idle timeout {} s since last terminal input or output",
            idle.as_secs()
        );
    }
    let grants = vec![("inference".into(), Handler::Destination(route.clone()))];
    // The sandbox has stopped. Preserve the original exit status even when
    // recovering partial edits. An explicit Ctrl-] still discards the copy.
    let status = execute_vm(&session, &args, grants);
    let incomplete = !matches!(&status, Ok(code) if *code == ExitCode::SUCCESS);
    if options.check {
        if incomplete {
            return status;
        }
        ensure!(
            route.checked(),
            "no valid Responses request reached the offline check"
        );
    }
    if let Some(review) = review
        && !session.aborted.load(Ordering::Relaxed)
        && let Err(error) = review.save(approval, incomplete)
    {
        return match status {
            Err(failure) => Err(failure.context(format!("could not save edits: {error:#}"))),
            Ok(_) => Err(error.context("could not save edits")),
        };
    }
    status
}

impl Executor for Codex {
    fn describe(&self) -> String {
        "native Codex (macOS Seatbelt)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        let exit_code = self.launch(argv, grants).map_err(|e| {
            // Executor errors are converted to text at this boundary.
            self.aborted
                .store(native::was_aborted(&e), Ordering::Relaxed);
            Error::Failed(format!("{e:#}"))
        })?;
        Ok(ExecResult {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            refused: Vec::new(),
        })
    }
}

impl Codex {
    fn launch(&self, argv: &[String], grants: HandlerSet) -> Result<i32> {
        let [(name, Handler::Destination(destination))] = &grants[..] else {
            bail!("missing inference destination");
        };
        ensure!(name == "inference", "unexpected destination");
        let root = self.root.path();
        let scratch = root.join("scratch");
        let home = scratch.join("home");
        let config = home.join(".codex");
        fs::create_dir_all(&config)?;
        let mut sandbox = Sandbox::new(root, &self.binary, destination.clone(), READ_DENIAL)?;
        let broker = self
            .test_config
            .as_ref()
            .map(|tests| Broker::start(tests, &mut sandbox, root))
            .transpose()?;
        let mut settings = self.settings.clone();
        if let Some(broker) = &broker {
            settings.push_str(&broker.codex()?);
        }
        fs::write(config.join("config.toml"), settings)?;
        sandbox.idle_timeout = self.idle_timeout;
        sandbox.policy.push_str(POLICY);
        if let Some(tools) = &self.tools {
            tools.configure(&mut sandbox, &scratch)?;
            let mut guidance = include_str!("codex/tools.md").to_owned();
            if let Some(tests) = &self.test_config {
                guidance.push_str("Use the capos cargo_test MCP tool to request one offline run. Supply args after cargo test. Only the user may approve. Never retry a denied request without asking.\n");
                if tests.sockets {
                    guidance.push_str("For tests needing local sockets, omit pty.\n");
                }
                if tests.pty {
                    guidance.push_str("For interactive tests needing a pseudo-terminal, set pty=true. This run has no socket access.\n");
                }
            }
            fs::write(config.join("AGENTS.md"), guidance)?;
        }
        if let Some(helper) = code_mode_host(&self.binary) {
            native::parameter(&mut sandbox.cmd, "CODE_MODE_HOST", &helper)?;
            sandbox.policy.push_str(CODE_MODE_POLICY);
        }
        let cmd = &mut sandbox.cmd;
        native::parameter(cmd, "ROOT", root)?;
        native::parameter(cmd, "WORK", &scratch.join("work"))?;
        native::parameter(cmd, "HOME", &home)?;
        native::parameter(cmd, "TMP", &scratch.join("tmp"))?;
        cmd.env("HOME", home)
            .env("CODEX_HOME", config)
            .env("CODEX_CA_CERTIFICATE", root.join("proxy.pem"))
            .env("CAPOS_PLACEHOLDER", "local-only");
        sandbox.run(&self.streams, self.timeout, &self.interrupts, argv)
    }
}

#[cfg(test)]
mod tests;
