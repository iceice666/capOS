//! Offline project profiles. Only the private catalog supplies host paths.
//! Activation installs no authority in PATH: every invocation resolves again.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt as _};
use capos::handlers::fs::{DirWorkspace, ReadOnly};
use capos::handlers::hold::AskOnTerminal;
use capos::handlers::vm::{VmConfig, VmExecutor, reviewed_grant};
use capos::handlers::{Handler, Workspace};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Limits, execute_vm};

mod cache;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    helper: PathBuf,
    libkrun: PathBuf,
    apps: BTreeMap<String, Tool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    command: String,
    rootfs: PathBuf,
    entry: String,
    workspace: String,
    access: Mode,
    #[serde(default)]
    arguments: Arguments,
    #[serde(default)]
    environment: Vec<String>,
    #[serde(default)]
    cargo_cache: bool,
}

#[derive(Deserialize, Debug, Default)]
#[serde(rename_all = "lowercase")]
enum Arguments {
    #[default]
    None,
    Paths,
    Any,
}

#[derive(Deserialize, Debug, Copy, Clone, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Ro,
    Scratch,
    Review,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    apps: BTreeMap<String, Request>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    cwd: String,
    workspace: BTreeMap<String, Mode>,
    #[serde(default)]
    environment: Vec<String>,
    #[serde(default)]
    cargo_cache: bool,
}

struct App {
    tool: Tool,
    mode: Mode,
    grant: DirWorkspace,
    lang: bool,
    cargo_cache: bool,
}

pub struct Profile {
    config: PathBuf,
    root: PathBuf,
    cli: PathBuf,
    helper: PathBuf,
    libkrun: PathBuf,
    apps: BTreeMap<String, App>,
    fingerprint: String,
}

fn name(value: &str) -> bool {
    value.len() <= 64
        && value.starts_with(|c: char| c.is_ascii_lowercase())
        && value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"-_.".contains(&c))
}

fn text(path: &Path) -> Result<&str> {
    let s = path.to_str().context("profile paths must be UTF-8")?;
    ensure!(!s.chars().any(char::is_control), "invalid profile path");
    Ok(s)
}

pub fn private_dir(config: Option<PathBuf>) -> Result<PathBuf> {
    let path = match config {
        Some(path) => path,
        None => {
            PathBuf::from(std::env::var_os("HOME").context("missing HOME")?).join(".config/capos")
        }
    };
    ensure!(path.is_absolute(), "config directory must be absolute");
    let path = path
        .canonicalize()
        .context("cannot open private capOS directory")?;
    let meta = path.metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "config directory must belong to you and be private (chmod 700)"
    );
    ensure!(
        !text(&path)?.contains(':'),
        "config directory cannot contain ':'"
    );
    Ok(path)
}

pub fn config_path(config: Option<PathBuf>, root: &Path) -> Result<PathBuf> {
    let path = private_dir(config)?;
    ensure!(
        !path.starts_with(root) && !root.starts_with(&path),
        "config directory and project must be separate"
    );
    Ok(path)
}

fn read_config(dir: &Dir, file: &str) -> Result<String> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    ensure!(
        dir.symlink_metadata(file)?.is_file(),
        "{file} must be a regular file"
    );
    let f = dir.open_with(file, &options)?;
    ensure!(f.metadata()?.is_file(), "invalid {file}");
    let mut data = String::new();
    f.take(1024 * 1024 + 1).read_to_string(&mut data)?;
    ensure!(data.len() <= 1024 * 1024, "{file} exceeds 1 MiB");
    Ok(data)
}

fn field(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}

fn identity(hash: &mut Sha256, meta: &fs::Metadata) {
    hash.update(meta.dev().to_be_bytes());
    hash.update(meta.ino().to_be_bytes());
}

fn trusted(hash: &mut Sha256, root: &Path, path: &Path, directory: bool) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "catalog paths must be absolute");
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", path.display()))?;
    ensure!(
        !path.starts_with(root),
        "runtime and images must be outside the project"
    );
    let meta = path.metadata()?;
    ensure!(
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        },
        "invalid runtime path"
    );
    field(hash, text(&path)?);
    identity(hash, &meta);
    hash.update(meta.ctime().to_be_bytes());
    hash.update(meta.ctime_nsec().to_be_bytes());
    Ok(path)
}

fn active(config: &Path, root: &Path) -> PathBuf {
    config.join(format!(
        "approved-{:x}",
        Sha256::digest(root.as_os_str().as_encoded_bytes())
    ))
}

// Serialize the final approval check and cache publication with revocation.
// Do not hold this lock during guest execution or user interaction.
fn lock_config(config: &Path) -> Result<File> {
    let directory = File::open(config)?;
    directory.lock()?;
    Ok(directory)
}

pub fn revoke(config: Option<PathBuf>, project: PathBuf) -> Result<ExitCode> {
    let root = project.canonicalize()?;
    let config = config_path(config, &root)?;
    let _lock = lock_config(&config)?;
    fs::remove_file(active(&config, &root)).context("no approval to revoke")?;
    cache::purge(&config, &root)?;
    Ok(ExitCode::SUCCESS)
}

impl Profile {
    pub fn load(config: Option<PathBuf>, project: PathBuf) -> Result<Self> {
        let root = project.canonicalize()?;
        let config = config_path(config, &root)?;
        let directory = Dir::open_ambient_dir(&root, cap_std::ambient_authority())?;
        let policy = read_config(
            &Dir::open_ambient_dir(&config, cap_std::ambient_authority())?,
            "catalog.toml",
        )
        .context("cannot read catalog.toml")?;
        let data = read_config(&directory, "capos.toml").context("cannot read capos.toml")?;
        let mut catalog: Catalog =
            toml::from_str(&policy).map_err(|e| anyhow!("catalog.toml: {}", e.message()))?;
        let project: Project =
            toml::from_str(&data).map_err(|e| anyhow!("capos.toml: {}", e.message()))?;
        ensure!(!project.apps.is_empty(), "no apps requested");

        let mut hash = Sha256::new();
        for part in [
            "capos-profile-v1",
            text(&config)?,
            text(&root)?,
            &policy,
            &data,
        ] {
            field(&mut hash, part);
        }
        identity(
            &mut hash,
            &directory.try_clone()?.into_std_file().metadata()?,
        );
        let cli = trusted(&mut hash, &root, &std::env::current_exe()?, false)?;
        let helper = trusted(&mut hash, &root, &catalog.helper, false)?;
        let libkrun = trusted(&mut hash, &root, &catalog.libkrun, false)?;
        let mut apps = BTreeMap::new();
        let mut commands = BTreeSet::new();
        for (id, request) in project.apps {
            ensure!(name(&id), "invalid project app name");
            let mut tool = catalog
                .apps
                .remove(&id)
                .with_context(|| format!("{id} is not in catalog"))?;
            ensure!(
                name(&tool.command)
                    && tool.command != "capos"
                    && commands.insert(tool.command.clone()),
                "{id}: invalid or duplicate command"
            );
            ensure!(
                tool.entry.strip_prefix("/bin/").is_some_and(name),
                "{id}: expected /bin/PROGRAM"
            );
            tool.rootfs = trusted(&mut hash, &root, &tool.rootfs, true)?;
            ensure!(
                !root.starts_with(&tool.rootfs) && !config.starts_with(&tool.rootfs),
                "{id}: image must not contain the project or private configuration"
            );
            let entry = trusted(&mut hash, &root, &tool.rootfs.join(&tool.entry[1..]), false)?;
            ensure!(
                entry.metadata()?.mode() & 0o111 != 0,
                "{id}: image entry is not executable"
            );
            ensure!(
                name(&tool.workspace)
                    && request.cwd == tool.workspace
                    && request.workspace.len() == 1,
                "{id}: only the catalog workspace may be requested as cwd"
            );
            let mode = *request
                .workspace
                .get(&tool.workspace)
                .context("workspace not granted")?;
            ensure!(
                mode <= tool.access,
                "{id}: workspace exceeds catalog access"
            );
            ensure!(
                request
                    .environment
                    .iter()
                    .all(|key| key == "LANG" && tool.environment.contains(key)),
                "{id}: environment not granted"
            );
            if request.cargo_cache {
                ensure!(tool.cargo_cache, "{id}: Cargo cache not granted by catalog");
                ensure!(
                    tool.entry == "/bin/cargo"
                        && mode == Mode::Scratch
                        && tool.workspace != cache::MOUNT,
                    "{id}: Cargo cache requires /bin/cargo, scratch and a workspace other than {}",
                    cache::MOUNT
                );
                trusted(&mut hash, &root, &tool.rootfs.join("bin/rustc"), false)?;
            }
            let grant = DirWorkspace::project_child(&directory, &root, &tool.workspace)
                .with_context(|| {
                    format!("{id}: workspace must be a direct, non-symlink directory")
                })?;
            identity(&mut hash, &File::from(grant.mount()?.dir).metadata()?);
            apps.insert(
                id,
                App {
                    tool,
                    mode,
                    grant,
                    lang: !request.environment.is_empty(),
                    cargo_cache: request.cargo_cache,
                },
            );
        }
        let fingerprint = format!("{:x}", hash.finalize());
        Ok(Self {
            config,
            root,
            cli,
            helper,
            libkrun,
            apps,
            fingerprint,
        })
    }

    fn app(&self, name: &str, args: &[String]) -> Result<&App> {
        let app = self
            .apps
            .get(name)
            .context("app not requested by this project")?;
        let permitted = match app.tool.arguments {
            Arguments::None => args.is_empty(),
            Arguments::Any => true,
            Arguments::Paths => args.iter().all(|arg| {
                !arg.starts_with('-')
                    && !arg.is_empty()
                    && Path::new(arg)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
            }),
        };
        ensure!(permitted, "arguments outside catalog policy");
        Ok(app)
    }

    pub fn plan(&self, name: Option<String>, args: &[String]) -> Result<ExitCode> {
        if let Some(name) = name {
            self.app(&name, args)?;
        }
        println!(
            "project {:?}\nhelper {:?}\nlibkrun {:?}",
            self.root, self.helper, self.libkrun
        );
        println!("offline | 2 CPUs | 4096 MiB | 600 s | 512 MiB control limit");
        for (id, app) in &self.apps {
            let tool = &app.tool;
            println!(
                "{id} as {}  {}  image {:?}  arguments {:?}",
                tool.command, tool.entry, tool.rootfs, tool.arguments
            );
            println!(
                "  {:?} -> /work/{} (cwd)  {}  environment {}",
                self.root.join(&tool.workspace),
                tool.workspace,
                match app.mode {
                    Mode::Ro => "read-only",
                    Mode::Scratch => "scratch, discard changes",
                    Mode::Review => "snapshot, review after success, approval required",
                },
                if app.lang { "LANG" } else { "none" }
            );
            if app.cargo_cache {
                println!(
                    "  private Cargo target cache: executable guest data, 64 MiB, 1 hour, exact inputs only"
                );
            }
        }
        println!("fingerprint {}", self.fingerprint);
        Ok(ExitCode::SUCCESS)
    }

    fn approval(&self) -> Result<String> {
        let token = fs::read_to_string(active(&self.config, &self.root))
            .context("project is not approved")?;
        ensure!(
            token.starts_with(&format!("{}-", self.fingerprint)) && name_token(&token),
            "approval is stale, inspect the new plan"
        );
        Ok(token)
    }

    pub fn approve(&self, fingerprint: &str) -> Result<ExitCode> {
        ensure!(
            fingerprint == self.fingerprint,
            "project or policy changed since plan"
        );
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| anyhow!("{e}"))?;
        let token = format!("{}-{:032x}", fingerprint, u128::from_ne_bytes(bytes));
        let mut record = tempfile::NamedTempFile::new_in(&self.config)?;
        record.write_all(token.as_bytes())?;
        let _lock = lock_config(&self.config)?;
        record.persist(active(&self.config, &self.root))?;
        Ok(ExitCode::SUCCESS)
    }

    pub fn activate(&self) -> Result<ExitCode> {
        let token = self.approval()?;
        let path = self.config.join(&token);
        let search = std::env::var_os("PATH").unwrap_or_default();
        for app in self.apps.values() {
            let command = &app.tool.command;
            for dir in std::env::split_paths(&search) {
                ensure!(
                    dir == path || !dir.join(command).exists(),
                    "{command} already exists in PATH"
                );
            }
        }
        if !path.exists() {
            let temp = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in(&self.config)?;
            for (id, app) in &self.apps {
                let mut wrapper = File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o700)
                    .open(temp.path().join(&app.tool.command))?;
                let quote = |p: &Path| -> Result<String> {
                    Ok(format!("'{}'", text(p)?.replace('\'', r"'\''")))
                };
                writeln!(
                    wrapper,
                    "#!/bin/sh\nexec {} --config-dir {} exec --app {id} --project {} --profile {token} -- \"$@\"",
                    quote(&self.cli)?,
                    quote(&self.config)?,
                    quote(&self.root)?
                )?;
            }
            fs::rename(temp.path(), &path)?;
        }
        println!("{}", text(&path)?);
        Ok(ExitCode::SUCCESS)
    }

    pub fn review_target(mut self, name: &str, token: &str) -> Result<(PathBuf, DirWorkspace)> {
        ensure!(self.approval()? == token, "project approval changed");
        let app = self.apps.remove(name).context("unknown app")?;
        ensure!(app.mode == Mode::Review, "review access required");
        Ok((self.root.join(app.tool.workspace), app.grant))
    }

    pub fn run(
        mut self,
        name: &str,
        profile: Option<String>,
        steps: Vec<Vec<String>>,
        limits: Limits,
        defer: bool,
    ) -> Result<ExitCode> {
        let token = self.approval()?;
        if let Some(profile) = profile {
            ensure!(
                profile == token
                    && std::env::current_dir()?
                        .canonicalize()?
                        .starts_with(&self.root),
                "inactive wrapper or outside approved project"
            );
        }
        ensure!(!steps.is_empty(), "missing app invocation");
        for (index, args) in steps.iter().enumerate() {
            self.app(name, args)
                .with_context(|| format!("step {}", index + 1))?;
        }
        let app = self.apps.remove(name).unwrap();
        ensure!(
            !defer || app.mode == Mode::Review,
            "--defer requires review access"
        );
        let mut receipt = super::changeset::Receipt::default();
        let tool = app.tool;
        let mut snapshot = None;
        let workspace = match app.mode {
            Mode::Scratch if app.cargo_cache => {
                let input = capos::handlers::vm::Snapshot::capture(
                    app.grant,
                    &self.root.join(&tool.workspace),
                )?;
                snapshot = Some(input.fingerprint());
                ReadOnly::scratch(Arc::new(input))
            }
            Mode::Ro => ReadOnly::wrap(Arc::new(app.grant)),
            Mode::Scratch => ReadOnly::scratch(Arc::new(app.grant)),
            Mode::Review if defer => receipt.capture(
                self.config.clone(),
                self.root.join(&tool.workspace),
                app.grant,
                Some(super::changeset::Approval {
                    project: self.root.clone(),
                    name: name.to_owned(),
                    token: token.clone(),
                }),
            )?,
            Mode::Review => {
                ensure!(
                    std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                    "review requires a terminal"
                );
                reviewed_grant(
                    app.grant,
                    &self.root.join(&tool.workspace),
                    Arc::new(AskOnTerminal),
                )?
            }
        };
        let mut argv = invocation(&tool, app.lang, steps)?;
        let mut grants = vec![(tool.workspace, Handler::Workspace(workspace))];
        let cache = if let Some(baseline) = snapshot {
            let cache = cache::Cache::prepare(
                &self.config,
                &self.root,
                name,
                &token,
                &baseline,
                &argv,
                &limits,
            )?;
            cache.attach(&mut argv, &mut grants)?;
            Some(cache)
        } else {
            None
        };
        let vm = VmExecutor::new(VmConfig {
            helper: self.helper,
            libkrun: self.libkrun,
            rootfs: tool.rootfs,
            cpus: limits.cpus.unwrap_or(2),
            ram_mib: limits.ram_mib.unwrap_or(4096),
            timeout: Duration::from_secs(limits.timeout.unwrap_or(600)),
        })
        .export_on_success()
        .with_control_limit(limits.control_mib);
        let result = execute_vm(&vm, &argv, grants)?;
        receipt.report();
        if result == ExitCode::SUCCESS
            && let Some(cache) = cache
            && let Err(e) = cache.publish(&self.config, &self.root, &token)
        {
            eprintln!("capos: Cargo cache not saved: {e}");
        }
        Ok(result)
    }
}

// Only host-generated argument counts enter Bash arithmetic. All user values
// remain positional parameters, including empty strings and shell syntax.
fn invocation(tool: &Tool, lang: bool, steps: Vec<Vec<String>>) -> Result<Vec<String>> {
    let mut command = Vec::new();
    if lang {
        let value = std::env::var("LANG").context("requested LANG is not available")?;
        command.extend(["/bin/env".to_string(), format!("LANG={value}")]);
    }
    command.push(tool.entry.clone());
    let mut argv = vec![
        "/bin/sh".into(),
        "-ec".into(),
        r#"cd "$1"; shift; exec "$@""#.into(),
        "capos".into(),
        format!("/work/{}", tool.workspace),
    ];
    if steps.len() == 1 {
        argv.extend(command);
        argv.extend(steps.into_iter().flatten());
    } else {
        argv[0] = "/bin/bash".into();
        argv[2] = r#"
            cd "$1"
            shift
            while (( $# )); do
                count=$1
                shift
                "${@:1:count}" || exit $?
                shift "$count"
            done
        "#
        .into();
        for args in steps {
            argv.push((command.len() + args.len()).to_string());
            argv.extend(command.iter().cloned());
            argv.extend(args);
        }
    }
    Ok(argv)
}

fn name_token(token: &str) -> bool {
    token.len() == 97 && token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}
