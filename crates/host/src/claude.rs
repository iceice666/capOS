//! An explicit subscription grant also supplies a private startup login.
//! A single host-side destination handles the Messages API.
use std::fs::{File, OpenOptions, Permissions};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use capos::handlers::Handler;
use capos::handlers::credential::Secret;
use capos::handlers::fs::{DirWorkspace, ReadOnly};
use capos::handlers::net::ClaudeInference;

mod login;
#[cfg(target_os = "macos")]
mod native;
use login::Login;

use super::{Limits, Streams, changeset, execute_vm, profile, vm_executor_with_rootfs};

#[derive(clap::Args)]
pub struct Options {
    /// Use installed macOS Claude Code with Keychain subscription login.
    #[arg(long, conflicts_with_all = ["review", "cpus", "ram_mib", "control_mib"])]
    native: bool,
    /// Load an approved native Claude profile from this project (default current directory).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[arg(long, value_name = "NAME", conflicts_with_all = [
        "native", "binary", "exclude", "exclude_gitignore", "project_mib", "project_entries",
        "review", "subscription", "max_requests", "pipe", "tty", "timeout", "cpus", "ram_mib",
        "control_mib",
    ])]
    profile: Option<String>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[arg(long, hide = true, requires = "profile")]
    activation: Option<String>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[arg(skip)]
    test_config: Option<crate::native::test_broker::TestConfig>,
    /// Linux guest binary (or CAPOS_CLAUDE_BIN). With --native, trusted host CLI (default PATH).
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Expose a copy of this directory to inference. Discard changes.
    /// With --profile, select the approved project root.
    #[arg(long, conflicts_with = "review")]
    project: Option<PathBuf>,
    /// Skip an exact file or directory name at any depth in a native project. Repeatable.
    #[arg(long, requires_all = ["native", "project"], value_name = "NAME", value_parser = exclude_name)]
    exclude: Vec<String>,
    /// Apply project .gitignore files and skip .git at every depth in a native project.
    #[arg(long, requires_all = ["native", "project"])]
    exclude_gitignore: bool,
    /// Native project copy limit in MiB (default 2048).
    #[arg(long, requires_all = ["native", "project"], value_parser = clap::value_parser!(u32).range(1..))]
    project_mib: Option<u32>,
    /// Native project file, directory and symlink count limit (default 100000).
    #[arg(long, requires_all = ["native", "project"], value_parser = clap::value_parser!(u32).range(1..))]
    project_entries: Option<u32>,
    /// Expose this directory and save a change set on success for diff/apply.
    #[arg(long, value_name = "PATH")]
    review: Option<PathBuf>,
    /// Give Claude Code a subscription login from CLAUDE_CODE_OAUTH_TOKEN
    /// or CLAUDE_CONFIG_DIR. The VM can read the access token. No API key fallback.
    #[arg(long)]
    subscription: bool,
    /// Answer inference locally with a synthetic response. No key or upstream.
    #[arg(long)]
    check: bool,
    /// Limit valid Messages attempts per run, including retries and background calls.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_requests: Option<u32>,
    #[command(flatten)]
    streams: Streams,
    #[command(flatten)]
    limits: Limits,
    /// Claude Code arguments. Profiles accept at most one literal prompt.
    /// capOS adds --print unless --tty is used.
    #[arg(last = true, value_name = "ARG")]
    argv: Vec<String>,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Options {
    fn resolve_profile(mut self, config: Option<PathBuf>) -> Result<Self> {
        if let Some(name) = &self.profile {
            ensure!(
                self.argv.len() <= 1 && self.argv.first().is_none_or(|s| !s.starts_with('-')),
                "Claude profiles accept only one prompt that does not begin with '-'"
            );
            let root = self.project.unwrap_or_else(|| ".".into());
            let (preset, approval) = profile::Profile::load(config.clone(), root)?
                .claude(name, self.activation.as_deref())?;
            if preset.socket_tests || preset.pty_tests {
                self.test_config = Some(crate::native::test_broker::TestConfig {
                    agent: "Claude",
                    config,
                    approval: approval.clone(),
                    tools: preset.tools.context("missing test tools")?,
                    sockets: preset.socket_tests,
                    pty: preset.pty_tests,
                    check: self.check,
                });
            }
            self.native = true;
            self.binary = Some(preset.binary);
            self.project = Some(approval.project);
            self.streams.tty = preset.tty && !self.check;
            self.max_requests = preset.max_requests;
            self.limits.timeout = Some(preset.timeout);
        }
        Ok(self)
    }
}

fn exclude_name(name: &str) -> Result<String, String> {
    if matches!(name, "" | "." | "..") || name.contains(['/', '*', '?', '[', ']']) {
        return Err("expected an exact file or directory name without paths or globs".into());
    }
    Ok(name.to_owned())
}

// Never grant the directory the binary came from. It may contain credentials,
// other host binaries, or a package manager's entire installation.
fn stage_binary(path: &Path) -> Result<tempfile::TempDir> {
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .context("cannot open Linux Claude Code binary")?;
    ensure!(input.metadata()?.is_file(), "expected a regular CLI file");
    let dir = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let mut file = File::create_new(dir.path().join("claude"))?;
    const LIMIT: u64 = 512 * 1024 * 1024;
    let size = std::io::copy(&mut input.take(LIMIT + 1), &mut file)?;
    ensure!(
        (1..=LIMIT).contains(&size),
        "empty CLI or larger than 512 MiB"
    );
    file.set_permissions(Permissions::from_mode(0o555))?;
    Ok(dir)
}

const LAUNCH: &str = r#"
    test -s /ctl/ca.pem
    test "$HTTPS_PROXY" = http://127.0.0.1:3128
    export ANTHROPIC_BASE_URL=https://api.anthropic.com
    export CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1
    export CLAUDE_CODE_ATTRIBUTION_HEADER=0 ENABLE_TOOL_SEARCH=false
    if test -d /work/project; then cd /work/project; else cd "$HOME"; fi
    if test "$0" = api; then
        export ANTHROPIC_API_KEY=capos-placeholder
        exec /work/cli/claude --bare --disallowedTools=WebSearch,WebFetch "$@"
    fi
    umask 077
    export CLAUDE_CONFIG_DIR="$HOME/.claude"
    mkdir -m 700 "$CLAUDE_CONFIG_DIR"
    if test "$0" = config; then
        socat -u VSOCK-CONNECT:2:1029 STDOUT > "$CLAUDE_CONFIG_DIR/.credentials.json"
        test -s "$CLAUDE_CONFIG_DIR/.credentials.json"
    else
        CLAUDE_CODE_OAUTH_TOKEN=$(socat -u VSOCK-CONNECT:2:1029 STDOUT)
        test -n "$CLAUDE_CODE_OAUTH_TOKEN"
        export CLAUDE_CODE_OAUTH_TOKEN
    fi
    export CLAUDE_CODE_DISABLE_CLAUDE_MDS=1 CLAUDE_CODE_DISABLE_AUTO_MEMORY=1
    export CLAUDE_CODE_GATEWAY_HINT_HEADERS=1 IS_DEMO=1
    exec /work/cli/claude --safe-mode --setting-sources '' --strict-mcp-config \
        --disallowedTools=WebSearch,WebFetch "$@"
"#;

pub fn run(config: Option<PathBuf>, options: Options) -> Result<ExitCode> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let options = options.resolve_profile(config.clone())?;
    #[cfg(not(target_os = "macos"))]
    ensure!(!options.native, "--native requires macOS");
    if options.check {
        eprintln!("capos: offline Claude check (synthetic Messages response)");
    }
    let mut route = match (options.native || options.subscription, options.check) {
        (true, true) => ClaudeInference::check_subscription(),
        (true, false) => ClaudeInference::subscription().map_err(|e| anyhow!(e))?,
        (false, true) => ClaudeInference::check(),
        (false, false) => {
            let key = std::env::var("ANTHROPIC_API_KEY").context(
                "set ANTHROPIC_API_KEY on the host, use --subscription, or use --check offline",
            )?;
            let key = Secret::new(key).map_err(|e| anyhow!(e))?;
            ClaudeInference::new(key).map_err(|e| anyhow!(e))?
        }
    };
    if options.native && options.streams.tty {
        route = route.with_native_tui();
    }
    if let Some(limit) = options.max_requests {
        route = route.with_request_limit(limit);
    }
    let route = Arc::new(route);
    let tty = options.streams.tty;
    ensure!(
        options.check || tty || options.streams.pipe || !options.argv.is_empty(),
        "pass a prompt after -- or use --pipe or --tty"
    );
    let mut args = Vec::new();
    if !tty {
        args.push("--print".into());
    }
    if options.check && options.argv.is_empty() && !tty && !options.streams.pipe {
        args.push("Reply with capos-inference-ok".into());
    }
    args.extend(options.argv.iter().cloned());
    if !options.check {
        eprintln!(
            "capos: POST https://api.anthropic.com/v1/messages only. Inference may transmit any data Claude Code can read."
        );
    }
    let check = options.check;
    let status = if options.native {
        #[cfg(target_os = "macos")]
        {
            native::run(options, route.clone(), &args)?
        }
        #[cfg(not(target_os = "macos"))]
        unreachable!()
    } else {
        run_vm(config, options, route.clone(), args)?
    };
    ensure!(
        !check || status != ExitCode::SUCCESS || route.checked(),
        "no valid Messages request reached the offline check"
    );
    Ok(status)
}

fn run_vm(
    config: Option<PathBuf>,
    options: Options,
    route: Arc<ClaudeInference>,
    args: Vec<String>,
) -> Result<ExitCode> {
    let binary = options
        .binary
        .or_else(|| std::env::var_os("CAPOS_CLAUDE_BIN").map(PathBuf::from))
        .context("pass --binary or set CAPOS_CLAUDE_BIN to a Linux Claude Code binary")?;
    let rootfs = std::env::var_os("CAPOS_CLAUDE_ROOTFS").map(PathBuf::from);
    let project = options
        .project
        .as_ref()
        .or(options.review.as_ref())
        .map(|path| path.canonicalize().context("cannot open Claude project"))
        .transpose()?;
    let mut executor = vm_executor_with_rootfs(Some(options.limits), options.streams, rootfs)?;
    let mode = if options.subscription {
        let (mode, input) = match Login::load(options.check, project.as_deref())? {
            Login::Config(data) => ("config", data),
            Login::SetupToken(data) => ("token", data),
        };
        executor = executor.with_boot_input(input);
        mode
    } else {
        "api"
    };
    let cli = stage_binary(&binary)?;
    let mut grants = vec![
        ("inference".into(), Handler::Destination(route.clone())),
        (
            "cli".into(),
            Handler::Workspace(ReadOnly::wrap(Arc::new(DirWorkspace::open(cli.path())?))),
        ),
    ];
    let mut receipt = changeset::Receipt::default();
    if let Some(path) = project {
        ensure!(
            !cli.path().canonicalize()?.starts_with(&path),
            "the project contains the private staging directory"
        );
        let host = DirWorkspace::open(&path)?;
        let workspace = if options.review.is_some() {
            receipt.capture(profile::config_path(config, &path)?, path, host, None)?
        } else {
            ReadOnly::scratch(Arc::new(host))
        };
        grants.push(("project".into(), Handler::Workspace(workspace)));
    }
    let mut argv = vec!["sh".into(), "-ec".into(), LAUNCH.into(), mode.into()];
    argv.extend(args);
    if options.subscription && !options.check {
        eprintln!("capos: subscription access token visible to the VM. No API key fallback.");
    }
    let result = execute_vm(&executor, &argv, grants);
    receipt.report();
    result
}
