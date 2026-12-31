use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use wasmtime::Engine;
use wasmtime::component::Component;

use capos::handlers::credential::{Credential, Credentialed, Secret};
use capos::handlers::exec::FakeExecutor;
use capos::handlers::fs::{DirWorkspace, ReadOnly, Unreviewed};
use capos::handlers::hold::{Approver, AskOnTerminal, Decision, Held, Outbox, Pending};
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::{Handler, HandlerSet};
use capos::manifest::Manifest;
use capos::runtime;

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod changeset;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod claude;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod codex;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
mod npm;
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod profile;

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
const SHORT_ID_LEN: usize = 12;

#[derive(Parser)]
#[command(about = "Runs a program whose only way out is the handlers it is given")]
struct Cli {
    /// Private catalog and approval directory (default ~/.config/capos).
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Unprivileged stdio bridge to an already running native session.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[command(hide = true)]
    TestMcp { socket: PathBuf },
    /// Lists every host function a component imports.
    Inspect { component: PathBuf },
    /// Checks that CHILD imports nothing that PARENT does not.
    Check {
        #[arg(long)]
        parent: PathBuf,
        #[arg(long)]
        child: PathBuf,
    },
    /// Lists the capabilities a capos-script will ask for.
    Predict { script: PathBuf },
    /// Becomes a microVM. Started by the microVM executor, not by people.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    #[command(hide = true)]
    VmHelper {
        #[arg(long)]
        libkrun: PathBuf,
        #[arg(long)]
        rootfs: PathBuf,
        #[arg(long)]
        control: PathBuf,
        #[arg(long)]
        cpus: u8,
        #[arg(long)]
        ram_mib: u32,
        /// Linux takes tag:fd:ro|rw. macOS takes a staged workspace tag.
        #[arg(long = "mount")]
        mounts: Vec<String>,
        #[arg(long)]
        proxy_socket: Option<PathBuf>,
        #[arg(long)]
        control_mib: Option<u32>,
    },
    /// Review all project permissions and the current approval status.
    Plan {
        /// Show the full fingerprint (automatic when piping output).
        #[arg(long)]
        full: bool,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Validate arguments for this app. Approval still covers the entire project.
        #[arg(long)]
        app: Option<String>,
        #[arg(last = true, requires = "app")]
        argv: Vec<String>,
    },
    /// Review and approve the entire project interactively.
    Approve {
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Approve without prompting using the full fingerprint from plan --full.
        #[arg(long)]
        fingerprint: Option<String>,
    },
    /// Print the private PATH directory for an approved project.
    Activate {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Invalidate the project's approval and existing wrappers.
    Revoke {
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Fetch locked dependencies from one HTTPS registry, then build in a fresh offline VM.
    NpmBuild(npm::Options),
    /// Run Claude Code with only Anthropic Messages inference (VM by default).
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Claude(claude::Options),
    /// Start an approved offline interactive shell in a filtered project copy.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Shell(native::shell::Options),
    /// Run Codex CLI in macOS Seatbelt with only OpenAI Responses inference.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Codex(codex::Options),
    /// List saved change sets in the private directory, newest first.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    List {
        /// Show full IDs for discard (automatic when piping output).
        #[arg(long)]
        full: bool,
    },
    /// Preview expired change sets across all projects in the private directory.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Prune {
        /// Select only change sets at least 24 hours old.
        #[arg(long, required = true)]
        expired: bool,
        /// Ask on the terminal before deleting the listed change sets.
        #[arg(long)]
        confirm: bool,
    },
    /// Preview changes by ID, unique prefix (12+ hex digits) or "latest" in this project.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Diff { id: String },
    /// Review and apply a change set, including saved Git commits when available.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Apply {
        /// A full ID, unique prefix (12+ hex digits) or "latest" in this project.
        id: String,
        /// Apply only the final file changes, discarding any saved history.
        #[arg(long, conflicts_with = "commits")]
        files_only: bool,
        /// Require saved Git commits. Fail if the set contains only files.
        #[arg(long)]
        commits: bool,
    },
    /// Delete a saved change set by full ID from list --full.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Discard { id: String },
    /// Run an approved offline app in one VM. HTTPS apps cannot use batch.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    Batch {
        #[arg(long)]
        app: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// Repeat for each invocation, e.g. --step '["build","--offline"]'.
        #[arg(long = "step", required = true, value_name = "JSON")]
        steps: Vec<String>,
        /// Save one combined review export after every step succeeds.
        #[arg(long)]
        defer: bool,
        #[command(flatten)]
        limits: Limits,
    },
    /// Run a Linux command in a fresh offline microVM or invoke an approved app.
    Exec {
        /// Use the approved app's entry, workspace and optional HTTPS destination.
        #[arg(long, conflicts_with_all = ["workspaces", "scratch", "review", "pipe", "tty"])]
        app: Option<String>,
        #[arg(long, requires = "app")]
        project: Option<PathBuf>,
        #[arg(long, hide = true, requires = "app")]
        profile: Option<String>,
        /// Mount a directory read-only at /work/NAME. No implicit mounts.
        #[arg(long = "workspace", value_name = "NAME=PATH")]
        workspaces: Vec<String>,
        /// Allow guest-only changes and discard them when the VM stops.
        #[arg(long = "scratch", value_name = "NAME=PATH")]
        scratch: Vec<String>,
        #[command(flatten)]
        limits: Limits,
        /// Allow changes to one snapshot after successful execution and terminal review.
        #[arg(long, value_name = "NAME=PATH")]
        review: Option<String>,
        /// Save a successful review export for later approval (24 hours).
        #[arg(long)]
        defer: bool,
        #[command(flatten)]
        streams: Streams,
        /// Command and arguments inside the guest.
        #[arg(last = true, required_unless_present = "app", value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Runs a component with the handlers named on the command line.
    Run {
        component: PathBuf,
        /// A capos-script to pass as input. Its needs are compared with the
        /// grants before it runs.
        #[arg(long, conflicts_with = "input")]
        script: Option<PathBuf>,
        /// Text to pass as input.
        #[arg(long)]
        input: Option<String>,
        /// NAME=PATH or NAME=PATH:ro. Changes to files that tools on this computer act on by
        /// themselves, such as `.envrc` or `.vscode/tasks.json`, are kept only when the workspace
        /// is held and the changes are allowed.
        #[arg(long = "workspace", value_name = "NAME=PATH[:ro]")]
        workspaces: Vec<String>,
        /// NAME=METHODS@URL, for example registry=GET,HEAD@https://example.org/pkg
        #[arg(long = "destination", value_name = "NAME=METHODS@URL")]
        destinations: Vec<String>,
        /// A credential the handler of destination NAME adds to each
        /// request. The program never receives it. SCHEME is `bearer`,
        /// `basic:USER` or `header:HEADER-NAME`; SOURCE is `env:VARIABLE` or
        /// `file:PATH`. Example: github=basic:x-access-token@env:GH_TOKEN
        #[arg(long = "credential", value_name = "NAME=SCHEME@SOURCE")]
        credentials: Vec<String>,
        /// NAME of a fake executor that records what it is asked to run.
        #[arg(long = "executor", value_name = "NAME")]
        executors: Vec<String>,
        /// NAME of an executor that runs each command in a microVM.
        #[arg(long = "vm", value_name = "NAME")]
        vms: Vec<String>,
        /// NAME of a granted capability whose outward effects wait for a decision. For a
        /// workspace the decision comes with a review: the files that need attention and the
        /// lines that change. The answer can leave some of the changes out.
        #[arg(long = "hold", value_name = "NAME")]
        hold: Vec<String>,
        /// How held effects are decided.
        #[arg(long, value_enum, default_value_t = Approve::Ask)]
        approve: Approve,
    },
}

#[derive(clap::Args, Default)]
struct Streams {
    /// Stream stdin, stdout and stderr directly. Requires non-terminal stdin.
    #[arg(long, conflicts_with = "review")]
    pipe: bool,
    /// Run interactively. Ctrl-C goes to the program, Ctrl-] stops the session.
    #[arg(short = 't', long, conflicts_with_all = ["pipe", "review"])]
    tty: bool,
}

#[derive(clap::Args)]
struct Limits {
    /// Virtual CPUs (default 2).
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2))]
    cpus: Option<u8>,
    /// Guest memory in MiB (default 4096).
    #[arg(long, value_parser = clap::value_parser!(u32).range(128..=4096))]
    ram_mib: Option<u32>,
    /// Stop when VM control files and helper log exceed this many MiB.
    #[arg(long, default_value_t = 512, value_parser = clap::value_parser!(u32).range(1..=512))]
    control_mib: u32,
    /// Maximum seconds for boot, execution and packing (default 600).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=600))]
    timeout: Option<u64>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Approve {
    Ask,
    Allow,
    Deny,
}

fn main() -> ExitCode {
    use std::io::Write;

    match real_main() {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr().lock(), "error: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    if let Command::VmHelper {
        libkrun,
        rootfs,
        control,
        cpus,
        ram_mib,
        mounts,
        proxy_socket,
        control_mib,
    } = &cli.command
    {
        let mounts = mounts
            .iter()
            .map(|text| capos::vm_helper::HelperMount::parse(text))
            .collect::<Result<Vec<_>>>()?;
        if let Some(limit) = control_mib {
            capos::vm_helper::limit_files(*limit)?;
        }
        capos::vm_helper::enter(
            libkrun,
            rootfs,
            control,
            *cpus,
            *ram_mib,
            &mounts,
            proxy_socket.as_deref(),
        )?;
        unreachable!("enter returns only with an error");
    }
    let engine = || runtime::engine().map_err(|e| anyhow!("cannot start the engine: {e:#}"));
    match cli.command {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Command::TestMcp { socket } => {
            native::test_mcp::serve(&socket)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Inspect { component } => {
            let engine = engine()?;
            for function in &manifest(&engine, &component)?.0 {
                println!("{function}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Check { parent, child } => {
            let engine = engine()?;
            let extra = manifest(&engine, &child)?.exceeds(&manifest(&engine, &parent)?);
            if extra.is_empty() {
                println!("ok: the child imports nothing the parent does not");
                return Ok(ExitCode::SUCCESS);
            }
            println!("the child imports what the parent does not:");
            for function in extra {
                println!("  {function}");
            }
            Ok(ExitCode::FAILURE)
        }
        Command::Predict { script } => {
            let needs = predict(&script)?;
            print_needs(&needs, None);
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::VmHelper { .. } => unreachable!("handled above"),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Plan {
            project,
            app,
            argv,
            full,
        } => profile::Profile::load(cli.config_dir, project)?.plan(app, &argv, full),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Approve {
            project,
            fingerprint,
        } => match fingerprint {
            Some(value) => profile::Profile::load(cli.config_dir, project)?.approve(&value),
            None => profile::Profile::confirm(cli.config_dir, project),
        },
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Activate { project } => {
            profile::Profile::load(cli.config_dir, project)?.activate()
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Revoke { project } => profile::revoke(cli.config_dir, project),
        #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
        Command::Plan { .. }
        | Command::Approve { .. }
        | Command::Activate { .. }
        | Command::Revoke { .. } => bail!("profiles require Linux or Apple Silicon"),
        Command::NpmBuild(options) => npm::build(options),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Claude(options) => claude::run(cli.config_dir, options),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Command::Shell(options) => native::shell::run(cli.config_dir, options),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Command::Codex(options) => codex::run(cli.config_dir, options),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::List { full } => changeset::list(cli.config_dir, full),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Prune { confirm, .. } => changeset::prune(cli.config_dir, confirm),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Diff { id } => changeset::run(cli.config_dir, id, changeset::Action::Diff),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Apply {
            id,
            files_only,
            commits,
        } => {
            let action = if files_only {
                changeset::Action::FilesOnly
            } else if commits {
                changeset::Action::Commits
            } else {
                changeset::Action::Apply
            };
            changeset::run(cli.config_dir, id, action)
        }
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Discard { id } => changeset::run(cli.config_dir, id, changeset::Action::Discard),
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        Command::Batch {
            app,
            project,
            steps,
            defer,
            limits,
        } => {
            let steps = steps
                .into_iter()
                .enumerate()
                .map(|(i, step)| {
                    let args: Vec<String> = serde_json::from_str(&step)
                        .map_err(|_| anyhow!("step {} requires a JSON array of strings", i + 1))?;
                    if args.iter().any(|arg| arg.contains('\0')) {
                        bail!("step {} contains a NUL byte", i + 1);
                    }
                    Ok(args)
                })
                .collect::<Result<Vec<_>>>()?;
            profile::Profile::load(cli.config_dir, project)?.run(
                &app,
                profile::Invocation::Batch(steps),
                limits,
                defer,
            )
        }
        Command::Exec {
            app,
            project,
            profile,
            workspaces,
            scratch,
            streams,
            limits,
            review,
            defer,
            argv,
        } => {
            if let Some(name) = app {
                #[cfg(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                return profile::Profile::load(
                    cli.config_dir,
                    project.unwrap_or_else(|| ".".into()),
                )?
                .run(
                    &name,
                    profile::Invocation::Exec { profile, argv },
                    limits,
                    defer,
                );
                #[cfg(not(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                )))]
                bail!("app {name} requires Linux or Apple Silicon");
            }
            let mut grants = HandlerSet::new();
            let inputs = workspaces
                .iter()
                .map(|spec| (spec, false))
                .chain(scratch.iter().map(|spec| (spec, true)));
            for (spec, disposable) in inputs {
                let usage = if disposable {
                    "--scratch NAME=PATH"
                } else {
                    "--workspace NAME=PATH"
                };
                let (name, path) = split_grant(spec, usage)?;
                let dir = Arc::new(
                    DirWorkspace::open(Path::new(path))
                        .with_context(|| format!("cannot open workspace {path}"))?,
                );
                let workspace = if disposable {
                    ReadOnly::scratch(dir)
                } else {
                    ReadOnly::wrap(dir)
                };
                grants.push((name.to_owned(), Handler::Workspace(workspace)));
            }
            if defer && review.is_none() {
                bail!("--defer requires --review or a review app");
            }
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            let mut receipt = changeset::Receipt::default();
            if let Some(spec) = review {
                #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
                {
                    use std::io::IsTerminal;
                    let (name, path) = split_grant(&spec, "--review NAME=PATH")?;
                    let workspace = if defer {
                        let path = Path::new(path).canonicalize()?;
                        let config = profile::config_path(cli.config_dir, &path)?;
                        let host = DirWorkspace::open(&path)?;
                        receipt.capture(config, path, host, None)?
                    } else {
                        if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
                            bail!("--review requires a terminal on stdin and stderr");
                        }
                        capos::handlers::vm::reviewed_workspace(
                            Path::new(path),
                            Arc::new(AskOnTerminal),
                        )?
                    };
                    grants.push((name.to_owned(), Handler::Workspace(workspace)));
                }
                #[cfg(not(any(
                    target_os = "linux",
                    all(target_os = "macos", target_arch = "aarch64")
                )))]
                bail!("cannot review {spec} without microVM support");
            }
            let executor = vm_executor(Some(limits), streams)?;
            let result = execute_vm(executor.as_ref(), &argv, grants);
            #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
            receipt.report();
            result
        }
        Command::Run {
            component,
            script,
            input,
            workspaces,
            destinations,
            credentials,
            executors,
            vms,
            hold,
            approve,
        } => {
            let outbox = Outbox::default();
            let grants = Grants {
                workspaces: &workspaces,
                destinations: &destinations,
                credentials: &credentials,
                executors: &executors,
                vms: &vms,
                hold: &hold,
            };
            let handlers = build_handlers(&grants, approver(approve), &outbox)?;

            let input = match (&script, input) {
                (Some(path), _) => {
                    let needs = predict(path)?;
                    eprintln!("the script needs:");
                    print_needs(&needs, Some(&handlers));
                    read(path)?
                }
                (None, Some(text)) => text,
                (None, None) => String::new(),
            };

            let engine = engine()?;
            let component = load(&engine, &component)?;
            let report = runtime::run(&engine, &component, handlers, &input)
                .map_err(|e| anyhow!("the program could not run: {e:#}"))?;

            eprintln!("effects:");
            for entry in &report.audit {
                eprintln!(
                    "  {} {} on {}: {}",
                    entry.operation, entry.detail, entry.capability, entry.outcome
                );
            }
            for (pending, decision) in outbox.entries() {
                let decision = match decision {
                    Decision::Allow => "allowed".to_string(),
                    Decision::AllowWithout(left_out) => {
                        format!("allowed without {}", left_out.join(", "))
                    }
                    Decision::Reject(why) => format!("rejected ({why})"),
                };
                eprintln!("held: {} {}: {decision}", pending.operation, pending.detail);
            }
            match report.result {
                Ok(text) => {
                    print!("{text}");
                    Ok(ExitCode::SUCCESS)
                }
                Err(text) => {
                    eprintln!("the program failed: {text}");
                    Ok(ExitCode::FAILURE)
                }
            }
        }
    }
}

// Arguments and HTTP error details can contain secrets, including the
// full URL. Keep the request result category but omit request details.
fn vm_audit_line(entry: &runtime::AuditEntry) -> String {
    use capos::handlers::review::shown_name;
    let outcome = match entry.operation {
        "request from exec" | "response to exec" => {
            let category = entry.outcome.split(':').next().unwrap_or_default();
            match category {
                "ok"
                | "denied"
                | "rejected"
                | "not found"
                | "cut short"
                | "still pending when execution ended" => category,
                _ => "failed",
            }
        }
        _ => &entry.outcome,
    };
    format!(
        "{} on {}: {}",
        entry.operation,
        shown_name(&entry.capability),
        shown_name(outcome)
    )
}

#[test]
fn app_https_audit_omits_private_request_and_error_details() {
    let mut entry = runtime::AuditEntry {
        capability: "destination https://example.org/pkg/ [GET]".into(),
        operation: "request from exec",
        detail: "GET /pkg?private (0 bytes)".into(),
        outcome: "denied: path /pkg?private".into(),
    };
    assert_eq!(
        vm_audit_line(&entry),
        "request from exec on destination https://example.org/pkg/ [GET]: denied"
    );
    entry.operation = "response to exec";
    entry.outcome = "cut short: private".into();
    assert_eq!(
        vm_audit_line(&entry),
        "response to exec on destination https://example.org/pkg/ [GET]: cut short"
    );
}

fn execute_vm(
    executor: &dyn capos::handlers::Executor,
    argv: &[String],
    grants: HandlerSet,
) -> Result<ExitCode> {
    let mut audit = Vec::new();
    let result = runtime::execute(executor, argv, grants, &mut audit);
    for entry in audit {
        writeln!(std::io::stderr().lock(), "{}", vm_audit_line(&entry))?;
    }
    let result = result?;
    for refusal in &result.refused {
        eprintln!("not kept: {}", capos::handlers::review::shown_name(refusal));
    }
    use std::io::Write;
    std::io::stdout().lock().write_all(&result.stdout.bytes)?;
    std::io::stderr().lock().write_all(&result.stderr.bytes)?;
    for (name, output) in [("stdout", &result.stdout), ("stderr", &result.stderr)] {
        if output.truncated {
            eprintln!("capos: {name} truncated at {} bytes", output.bytes.len());
        }
    }
    let code = u8::try_from(result.exit_code).context("invalid guest exit code")?;
    if code == 0 && !result.refused.is_empty() {
        eprintln!("guest exit 0, export incomplete");
        return Ok(ExitCode::from(3));
    }
    Ok(ExitCode::from(code))
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn load(engine: &Engine, path: &Path) -> Result<Component> {
    Component::from_file(engine, path)
        .map_err(|e| anyhow!("cannot load component {}: {e:#}", path.display()))
}

fn manifest(engine: &Engine, path: &Path) -> Result<Manifest> {
    Ok(Manifest::of(engine, &load(engine, path)?))
}

fn predict(script: &Path) -> Result<BTreeMap<String, capos_script::Need>> {
    let steps = capos_script::parse(&read(script)?)?;
    Ok(capos_script::predict(&steps)?)
}

fn print_needs(needs: &BTreeMap<String, capos_script::Need>, granted: Option<&HandlerSet>) {
    for (name, need) in needs {
        let operations: Vec<&str> = need.operations.iter().map(String::as_str).collect();
        let status = match granted {
            Some(handlers) if handlers.iter().any(|(given, _)| given == name) => "  (granted)",
            Some(_) => "  (NOT granted)",
            None => "",
        };
        eprintln!(
            "  {name}: {} [{}]{status}",
            need.kind,
            operations.join(", ")
        );
    }
}

fn approver(approve: Approve) -> Arc<dyn Approver> {
    match approve {
        Approve::Ask => Arc::new(AskOnTerminal),
        Approve::Allow => Arc::new(|_: &Pending| Decision::Allow),
        Approve::Deny => Arc::new(|_: &Pending| Decision::Reject("--approve deny".into())),
    }
}

/// The grants as they were written on the command line.
struct Grants<'a> {
    workspaces: &'a [String],
    destinations: &'a [String],
    credentials: &'a [String],
    executors: &'a [String],
    vms: &'a [String],
    hold: &'a [String],
}

fn build_handlers(
    grants: &Grants,
    approver: Arc<dyn Approver>,
    outbox: &Outbox,
) -> Result<HandlerSet> {
    let Grants {
        workspaces,
        destinations,
        credentials,
        executors,
        vms,
        hold,
    } = *grants;
    let mut handlers: HandlerSet = Vec::new();

    for spec in workspaces {
        let (name, rest) = split_grant(spec, "--workspace NAME=PATH[:ro]")?;
        let (path, read_only) = match rest.strip_suffix(":ro") {
            Some(path) => (path, true),
            None => (rest, false),
        };
        let mut handler: Arc<dyn capos::handlers::Workspace> = Arc::new(
            DirWorkspace::open(Path::new(path))
                .with_context(|| format!("cannot open workspace {path}"))?,
        );
        // Somebody has to decide on a change to a file that tools on the
        // host act on by themselves. A held workspace asks. Any other takes
        // no such change.
        handler = match hold.iter().any(|held| held == name) {
            true => Held::wrap(handler, approver.clone(), outbox.clone()),
            false => Unreviewed::wrap(handler),
        };
        if read_only {
            handler = ReadOnly::wrap(handler);
        }
        handlers.push((name.to_string(), Handler::Workspace(handler)));
    }

    let mut credentials = credentials
        .iter()
        .map(|spec| read_credential(spec))
        .collect::<Result<Vec<_>>>()?;

    for spec in destinations {
        let usage = "--destination NAME=METHODS@URL";
        let (name, rest) = split_grant(spec, usage)?;
        let (methods, url) = rest
            .split_once('@')
            .ok_or_else(|| anyhow!("expected {usage}, found `{spec}`"))?;
        let methods: Vec<&str> = methods.split(',').collect();
        let scope = Scope::new(url, &methods).map_err(|e| anyhow!("destination {name}: {e}"))?;
        let mut handler: Arc<dyn capos::handlers::Destination> =
            Arc::new(HttpDestination::new(scope));
        while let Some(index) = credentials.iter().position(|(given, _)| given == name) {
            let (_, credential) = credentials.swap_remove(index);
            handler = Credentialed::wrap(handler, credential)
                .map_err(|e| anyhow!("--credential {name}: {e}"))?;
        }
        if hold.iter().any(|held| held == name) {
            handler = Held::wrap(handler, approver.clone(), outbox.clone());
        }
        handlers.push((name.to_string(), Handler::Destination(handler)));
    }
    if let Some((name, _)) = credentials.first() {
        bail!("--credential {name}: no destination with that name is granted");
    }

    for name in executors {
        let mut handler: Arc<dyn capos::handlers::Executor> = Arc::new(FakeExecutor::default());
        if hold.iter().any(|held| held == name) {
            handler = Held::wrap(handler, approver.clone(), outbox.clone());
        }
        handlers.push((name.clone(), Handler::Executor(handler)));
    }

    for name in vms {
        let mut handler = vm_executor(None, Streams::default())?;
        if hold.iter().any(|held| held == name) {
            handler = Held::wrap(handler, approver.clone(), outbox.clone());
        }
        handlers.push((name.clone(), Handler::Executor(handler)));
    }

    for name in hold {
        if !handlers.iter().any(|(given, _)| given == name) {
            bail!("--hold {name}: no capability with that name is granted");
        }
    }
    let mut names: Vec<&str> = handlers.iter().map(|(name, _)| name.as_str()).collect();
    names.sort_unstable();
    if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        bail!("the name `{}` is granted twice", pair[0]);
    }
    Ok(handlers)
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn vm_executor(
    limits: Option<Limits>,
    streams: Streams,
) -> Result<Arc<dyn capos::handlers::Executor>> {
    Ok(Arc::new(vm_executor_with_rootfs(limits, streams, None)?))
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn vm_executor_with_rootfs(
    limits: Option<Limits>,
    streams: Streams,
    rootfs: Option<PathBuf>,
) -> Result<capos::handlers::vm::VmExecutor> {
    use capos::handlers::vm::{VmConfig, VmExecutor};
    let helper = std::env::current_exe().context("cannot find this program's own path")?;
    let mut config = VmConfig::from_env(helper).map_err(|e| anyhow!("--vm: {e}"))?;
    if let Some(rootfs) = rootfs {
        config.rootfs = rootfs;
    }
    if let Some(limits) = limits {
        config.cpus = limits.cpus.unwrap_or(config.cpus);
        config.ram_mib = limits.ram_mib.unwrap_or(config.ram_mib);
        if let Some(seconds) = limits.timeout {
            config.timeout = std::time::Duration::from_secs(seconds);
        }
        let mut vm = VmExecutor::new(config)
            .export_on_success()
            .with_control_limit(limits.control_mib);
        if streams.tty {
            vm = vm.with_terminal();
        } else if streams.pipe {
            use std::io::IsTerminal;
            if std::io::stdin().is_terminal() {
                bail!("--pipe requires redirected stdin (use </dev/null for no input)");
            }
            vm = vm.with_stdio();
        }
        return Ok(vm);
    }
    Ok(VmExecutor::new(config))
}

#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
fn vm_executor(_: Option<Limits>, _: Streams) -> Result<Arc<dyn capos::handlers::Executor>> {
    bail!("--vm: the microVM executor is available on Linux and Apple Silicon macOS")
}

/// Reads `NAME=SCHEME@SOURCE`. The secret comes from the environment or
/// from a file, never from the command line, which other users of the
/// machine can read.
fn read_credential(spec: &str) -> Result<(String, Credential)> {
    let usage = "--credential NAME=SCHEME@SOURCE, with SCHEME one of bearer, basic:USER, \
                 header:HEADER-NAME and SOURCE one of env:VARIABLE, file:PATH";
    let (name, rest) = split_grant(spec, usage)?;
    let text = if let Some((scheme, variable)) = rest.split_once("@env:") {
        let value = std::env::var(variable)
            .map_err(|_| anyhow!("--credential {name}: the variable {variable} is not set"))?;
        (scheme, value)
    } else if let Some((scheme, path)) = rest.split_once("@file:") {
        let value = std::fs::read_to_string(path)
            .with_context(|| format!("--credential {name}: cannot read {path}"))?;
        (scheme, value.trim_end_matches(['\r', '\n']).to_string())
    } else {
        bail!("expected {usage}");
    };
    let (scheme, secret) = text;
    let invalid = |why: String| anyhow!("--credential {name}: {why}");
    let secret = Secret::new(secret).map_err(invalid)?;
    let credential = match scheme.split_once(':') {
        None if scheme == "bearer" => Credential::bearer(secret),
        Some(("basic", user)) => Credential::basic(user, secret),
        Some(("header", header)) => Credential::header(header, secret),
        _ => bail!("--credential {name}: unknown scheme `{scheme}`; expected {usage}"),
    }
    .map_err(invalid)?;
    Ok((name.to_string(), credential))
}

fn split_grant<'a>(spec: &'a str, usage: &str) -> Result<(&'a str, &'a str)> {
    match spec.split_once('=') {
        Some((name, rest)) if !name.is_empty() && !rest.is_empty() => Ok((name, rest)),
        _ => bail!("expected {usage}, found `{spec}`"),
    }
}
