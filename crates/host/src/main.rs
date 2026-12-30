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

#[derive(Parser)]
#[command(about = "Runs a program whose only way out is the handlers it is given")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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

#[derive(Clone, Copy, ValueEnum)]
enum Approve {
    Ask,
    Allow,
    Deny,
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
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
    } = &cli.command
    {
        let mounts = mounts
            .iter()
            .map(|text| capos::vm_helper::HelperMount::parse(text))
            .collect::<Result<Vec<_>>>()?;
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
    let engine = runtime::engine().map_err(|e| anyhow!("cannot start the engine: {e:#}"))?;
    match cli.command {
        Command::Inspect { component } => {
            for function in &manifest(&engine, &component)?.0 {
                println!("{function}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Check { parent, child } => {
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
        let mut handler = vm_executor()?;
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
fn vm_executor() -> Result<Arc<dyn capos::handlers::Executor>> {
    use capos::handlers::vm::{VmConfig, VmExecutor};
    let helper = std::env::current_exe().context("cannot find this program's own path")?;
    let config = VmConfig::from_env(helper).map_err(|e| anyhow!("--vm: {e}"))?;
    Ok(Arc::new(VmExecutor::new(config)))
}

#[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
fn vm_executor() -> Result<Arc<dyn capos::handlers::Executor>> {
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
