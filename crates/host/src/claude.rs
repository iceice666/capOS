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
use login::Login;

use super::{Limits, Streams, changeset, execute_vm, profile, vm_executor_with_rootfs};

#[derive(clap::Args)]
pub struct Options {
    /// Linux Claude Code executable for the guest CPU (or CAPOS_CLAUDE_BIN).
    #[arg(long)]
    binary: Option<PathBuf>,
    /// Expose this whole directory to inference. Discard guest changes.
    #[arg(long, conflicts_with = "review")]
    project: Option<PathBuf>,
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
    /// Limit valid Messages attempts per VM, including retries and background calls.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_requests: Option<u32>,
    #[command(flatten)]
    streams: Streams,
    #[command(flatten)]
    limits: Limits,
    /// Claude Code arguments. capOS adds --print unless --tty is used.
    #[arg(last = true, value_name = "ARG")]
    argv: Vec<String>,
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
    if options.check {
        eprintln!("capos: offline Claude check (synthetic Messages response)");
    }
    let mut route = match (options.subscription, options.check) {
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
    if let Some(limit) = options.max_requests {
        route = route.with_request_limit(limit);
    }
    let route = Arc::new(route);
    let binary = options
        .binary
        .or_else(|| std::env::var_os("CAPOS_CLAUDE_BIN").map(PathBuf::from))
        .context("pass --binary or set CAPOS_CLAUDE_BIN to a Linux Claude Code binary")?;
    let tty = options.streams.tty;
    ensure!(
        options.check || tty || options.streams.pipe || !options.argv.is_empty(),
        "pass a prompt after -- or use --pipe or --tty"
    );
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
    if !tty {
        argv.push("--print".into());
    }
    if options.check && options.argv.is_empty() && !tty {
        argv.push("Reply with capos-inference-ok".into());
    }
    argv.extend(options.argv);
    if !options.check {
        eprintln!(
            "capos: POST https://api.anthropic.com/v1/messages only. Inference may transmit any guest-readable data."
        );
    }
    if options.subscription && !options.check {
        eprintln!("capos: subscription access token visible to the VM. No API key fallback.");
    }
    let result = execute_vm(&executor, &argv, grants);
    receipt.report();
    let status = result?;
    ensure!(
        !options.check || status != ExitCode::SUCCESS || route.checked(),
        "no valid Messages request reached the offline check"
    );
    Ok(status)
}
