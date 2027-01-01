//! One-shot environments. Store a binding, not a live grant, writable tree or
//! command. Only a fresh profile and a matching staged input can launch a VM.
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read};
use std::num::NonZeroU16;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result, ensure};
use capos::handlers::Handler;
use capos::handlers::fs::ReadOnly;
use capos::handlers::vm::{Interrupts, Snapshot, VmOwner};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::{
    Limits, Mode, Profile, execute_vm, generation, invocation, lock_config, private_dir, profile_vm,
};
use crate::artifact::Export;
use control::Control;

mod control;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Bind a currently approved offline app to its workspace fingerprint.
    Create {
        #[arg(long)]
        app: String,
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Print the binding, freshness and any unfinished invocation as JSON.
    Inspect { id: String },
    /// Start a fresh VM. Workspace edits are disposable, even for review apps.
    Run(Options),
    /// Remove an idle binding. Does not require the original approval.
    Destroy { id: String },
}

#[derive(clap::Args)]
pub struct Options {
    id: String,
    #[arg(long, default_value = ".")]
    project: PathBuf,
    #[command(flatten)]
    limits: Limits,
    /// Stream stdio and control this run via a dedicated inherited Unix stream socket.
    #[arg(long, value_name = "FD", conflicts_with = "artifacts")]
    control_fd: Option<i32>,
    /// Expose one guest TCP service to all host loopback clients (0 selects a free host port).
    #[arg(long, requires = "control_fd", value_name = "HOST:GUEST", value_parser = ports)]
    forward: Option<(u16, NonZeroU16)>,
    /// Give the command a PTY instead of separate output streams.
    #[arg(long, requires = "control_fd")]
    tty: bool,
    /// Explicitly retain a file from /work/artifacts, not the workspace.
    #[arg(long = "artifact", value_name = "PATH")]
    artifacts: Vec<String>,
    #[arg(last = true)]
    argv: Vec<String>,
}

fn ports(raw: &str) -> Result<(u16, NonZeroU16)> {
    let (host, guest) = raw.split_once(':').context("expected HOST:GUEST")?;
    Ok((host.parse()?, guest.parse()?))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    project: PathBuf,
    app: String,
    generation: String,
    input: String,
    nonce: String,
}

impl Binding {
    fn create(config: &Path, project: PathBuf, name: String) -> Result<()> {
        let profile = Profile::load(Some(config.to_owned()), project)?;
        let token = profile.approval()?;
        let app = profile.apps.get(&name).context("unknown environment app")?;
        ensure!(
            app.https.is_none() && !app.cargo_cache,
            "environments require an offline app without shared caches"
        );
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
        let binding = Self {
            project: profile.root.clone(),
            app: name,
            generation: generation(&token),
            input: Snapshot::input_fingerprint(&app.grant)?,
            nonce: format!("{:032x}", u128::from_ne_bytes(nonce)),
        };
        let bytes = serde_json::to_vec(&binding)?;
        let id = format!("{:x}", Sha256::digest(&bytes));
        let temp = tempfile::tempdir_in(config)?;
        fs::write(temp.path().join("binding"), bytes)?;
        let _lock = lock_config(config)?;
        binding.current(config)?;
        fs::rename(temp.path(), config.join(format!("env-{id}")))?;
        println!("{id}");
        Ok(())
    }

    fn load(root: &Path, id: &str) -> Result<Self> {
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join("binding"))?;
        ensure!(file.metadata()?.is_file(), "invalid environment binding");
        let mut bytes = Vec::new();
        file.take(65536).read_to_end(&mut bytes)?;
        ensure!(
            format!("{:x}", Sha256::digest(&bytes)) == id,
            "environment binding changed"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn current(&self, config: &Path) -> Result<Profile> {
        let profile = Profile::load(Some(config.to_owned()), self.project.clone())?;
        ensure!(
            profile.root == self.project && generation(&profile.approval()?) == self.generation,
            "environment approval changed"
        );
        let app = profile
            .apps
            .get(&self.app)
            .context("unknown environment app")?;
        ensure!(
            app.https.is_none() && !app.cargo_cache,
            "environment requires an offline app without shared caches"
        );
        Ok(profile)
    }

    fn inspect(
        &self,
        config: &Path,
        id: &str,
        busy: bool,
        residue: serde_json::Value,
    ) -> Result<()> {
        let current = self.current(config).and_then(|profile| {
            let app = profile.apps.get(&self.app).context("unknown app")?;
            ensure!(
                Snapshot::input_fingerprint(&app.grant)? == self.input,
                "workspace changed"
            );
            Ok(())
        });
        let state = if busy {
            "busy"
        } else if !residue.is_null() {
            "cleanup_unconfirmed"
        } else if current.is_err() {
            "stale"
        } else {
            "ready"
        };
        println!(
            "{}",
            json!({"id": id, "project": self.project, "app": self.app,
            "input": self.input, "mode": "one_shot", "state": state,
            "reason": current.err().map(|e| e.to_string()), "residue": residue})
        );
        Ok(())
    }
}

// A hard crash can leave a live helper. Retain evidence outside guest mounts;
// a later caller must never signal a possibly recycled PID or claim success.
fn residue(root: &Path) -> Result<serde_json::Value> {
    let dir = root.join("run");
    match dir.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_dir(), "invalid run directory {dir:?}"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(serde_json::Value::Null),
        Err(e) => return Err(e.into()),
    }
    let read = |name| -> Option<String> {
        let mut text = String::new();
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(name))
            .ok()?;
        file.take(8192).read_to_string(&mut text).ok()?;
        Some(text)
    };
    Ok(json!({"directory":dir, "scratch":read("scratch"), "helper":read("helper")}))
}

struct Owner {
    approval: Option<(PathBuf, String)>,
    id: String,
    control: Option<Arc<Mutex<Control>>>,
    dir: PathBuf,
    scratch: OnceLock<PathBuf>,
    interrupts: Interrupts,
    parent: libc::pid_t,
}

impl VmOwner for Owner {
    fn staging(&self, scratch: &Path) -> io::Result<()> {
        let scratch = scratch.canonicalize()?;
        self.scratch
            .set(scratch.clone())
            .map_err(|_| io::Error::other("duplicate helper"))?;
        fs::write(
            self.dir.join("scratch"),
            scratch.as_os_str().as_encoded_bytes(),
        )
    }

    fn started(&self, helper: u32) -> io::Result<()> {
        fs::write(self.dir.join("helper"), helper.to_string())?;
        if let Some(control) = &self.control {
            control.lock().unwrap().started(&self.id)?;
        }
        Ok(())
    }

    fn forwarded(&self, host: u16, guest: u16) -> io::Result<()> {
        self.control
            .as_ref()
            .ok_or_else(|| io::Error::other("missing owner connection"))?
            .lock()
            .unwrap()
            .forwarded(host, guest)
    }

    fn poll(&self) -> io::Result<()> {
        // SAFETY: getppid has no arguments or memory preconditions.
        if self.interrupts.interrupted() || unsafe { libc::getppid() } != self.parent {
            return Err(io::Error::other("owner interrupted"));
        }
        if let Some((path, expected)) = &self.approval
            && !fs::read_to_string(path).is_ok_and(|token| generation(&token) == *expected)
        {
            return Err(io::Error::other("forward approval revoked"));
        }
        if let Some(control) = &self.control {
            control.lock().unwrap().poll()?;
        }
        Ok(())
    }
}

impl Owner {
    fn finish(&self) -> Result<()> {
        if let Some(path) = self.scratch.get() {
            ensure!(
                !path.try_exists()?,
                "helper cleanup unconfirmed: {path:?}; retained {:?}",
                self.dir
            );
        }
        fs::remove_dir_all(&self.dir).with_context(|| format!("cleanup failed: {:?}", self.dir))
    }
}

fn execute(
    config: &Path,
    binding: &Binding,
    owner: Arc<Owner>,
    options: Options,
) -> Result<ExitCode> {
    ensure!(
        options.project.canonicalize()? == binding.project,
        "different environment project"
    );
    let mut profile = binding.current(config)?;
    profile.app(&binding.app, &options.argv)?;
    let app = profile.apps.remove(&binding.app).context("unknown app")?;
    let target = profile.root.join(&app.tool.workspace);
    let input = Snapshot::capture_at(app.grant, &target, &owner.dir.join("input"))?;
    ensure!(
        input.fingerprint() == binding.input,
        "environment workspace changed; create a new environment"
    );
    let grant = match app.mode {
        Mode::Ro => ReadOnly::wrap(Arc::new(input)),
        Mode::Scratch | Mode::Review => ReadOnly::scratch(Arc::new(input)),
    };
    let command = invocation(&app.tool, app.lang, vec![options.argv])?;
    let grants = vec![(app.tool.workspace, Handler::Workspace(grant))];
    let mut vm =
        profile_vm(profile.runtime, app.tool.rootfs, options.limits)?.with_owner(owner.clone());
    let output = Export::prepare(Some(config.to_owned()), &options.artifacts, &[])?;
    if let Some(export) = &output {
        vm = vm.with_artifacts(export.grant.clone());
    }
    binding.current(config)?;
    if let Some(control) = &owner.control {
        vm = if options.tty {
            vm.with_terminal()
        } else {
            ensure!(!io::stdin().is_terminal(), "redirect stdin or use --tty");
            vm.with_stdio()
        };
        if let Some((host, guest)) = options.forward {
            vm = vm.with_forward(host, guest);
        }
        // No exports or captured output in streaming mode. Keep audit and
        // diagnostics off stderr: it may still be full when cancelled.
        control.lock().unwrap().launching();
        let mut audit = Vec::new();
        let result = capos::runtime::execute(&vm, &command, grants, &mut audit);
        return control.lock().unwrap().record(result, audit);
    }
    let status = execute_vm(&vm, &command, grants)?;
    if status == ExitCode::SUCCESS
        && let Some(export) = output
    {
        let _lock = lock_config(config)?;
        binding.current(config)?;
        owner.poll()?;
        export.publish(format!("env:{}:/work/artifacts", options.id))?;
    }
    Ok(status)
}

pub fn run(config: Option<PathBuf>, action: Action) -> Result<ExitCode> {
    let control = match &action {
        Action::Run(options) => options
            .control_fd
            .map(Control::inherit)
            .transpose()?
            .map(|c| Arc::new(Mutex::new(c))),
        _ => None,
    };
    let status = run_inner(config, action, control.clone());
    if let Some(control) = control {
        return Ok(control.lock().unwrap().finish(status));
    }
    status
}

fn run_inner(
    config: Option<PathBuf>,
    action: Action,
    control: Option<Arc<Mutex<Control>>>,
) -> Result<ExitCode> {
    let config = private_dir(config)?;
    let id = match &action {
        Action::Create { project, app } => {
            Binding::create(&config, project.clone(), app.clone())?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Inspect { id } | Action::Destroy { id } => id,
        Action::Run(options) => &options.id,
    };
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid environment ID"
    );
    let root = config.join(format!("env-{id}"));
    let dir = match File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&root)
    {
        Ok(dir) => dir,
        Err(e)
            if matches!(action, Action::Destroy { .. }) && e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => return Err(e).context("cannot open environment"),
    };
    if matches!(action, Action::Inspect { .. }) {
        // Never take the run lock away from a simultaneous launch. Probe it
        // only for existing runs, to distinguish active work from debris.
        let binding = Binding::load(&root, id)?;
        let mut leftover = residue(&root)?;
        let mut busy = false;
        if !leftover.is_null() {
            match dir.try_lock() {
                Ok(()) => {
                    leftover = residue(&root)?;
                    dir.unlock()?;
                }
                Err(std::fs::TryLockError::WouldBlock) => busy = true,
                Err(e) => return Err(e.into()),
            }
        }
        binding.inspect(&config, id, busy, leftover)?;
        return Ok(ExitCode::SUCCESS);
    }
    dir.try_lock().context("environment busy")?;
    ensure!(
        root.symlink_metadata()?.ino() == dir.metadata()?.ino(),
        "environment changed"
    );
    let binding = Binding::load(&root, id)?;
    let leftover = residue(&root)?;
    ensure!(leftover.is_null(), "cleanup unconfirmed: {leftover}");
    if let Action::Run(options) = action {
        let owner = Arc::new(Owner {
            approval: options.forward.map(|_| {
                (
                    super::active(&config, &binding.project),
                    binding.generation.clone(),
                )
            }),
            id: options.id.clone(),
            control,
            dir: root.join("run"),
            scratch: OnceLock::new(),
            interrupts: Interrupts::install()?,
            // SAFETY: record the foreground caller, never use this PID to signal it.
            parent: unsafe { libc::getppid() },
        });
        fs::create_dir(&owner.dir)?;
        let result = execute(&config, &binding, owner.clone(), options);
        if let Err(cleanup) = owner.finish() {
            if let Some(control) = &owner.control {
                control.lock().unwrap().cleanup_failed();
            }
            return match result {
                Ok(_) => Err(cleanup),
                Err(error) => Err(error.context(cleanup.to_string())),
            };
        }
        return result;
    }
    fs::remove_dir_all(&root).with_context(|| format!("cannot destroy {root:?}"))?;
    Ok(ExitCode::SUCCESS)
}
