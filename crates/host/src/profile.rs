//! Approved project profiles. Only the private catalog supplies host paths.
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
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::vm::{VmConfig, VmExecutor, reviewed_grant};
use capos::handlers::{Destination, Handler, Workspace};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Limits, execute_vm};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod agents;
mod cache;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use agents::{ClaudeProfile, CodexProfile, ShellProfile};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    helper: Option<PathBuf>,
    libkrun: Option<PathBuf>,
    #[serde(default)]
    apps: BTreeMap<String, Tool>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(default)]
    codex: BTreeMap<String, CodexProfile>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(default)]
    claude: BTreeMap<String, ClaudeProfile>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[serde(default)]
    shell: BTreeMap<String, ShellProfile>,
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
    https: Option<HttpsPolicy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpsPolicy {
    name: String,
    url: String,
    methods: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpsRequest {
    name: String,
    prefix: String,
    methods: Vec<String>,
}

impl HttpsRequest {
    fn resolve(self, tool: &Tool, mode: Mode) -> Result<(String, Arc<dyn Destination>)> {
        let policy = tool
            .https
            .as_ref()
            .context("HTTPS not granted by catalog")?;
        ensure!(mode == Mode::Ro, "HTTPS requires a read-only workspace");
        ensure!(
            name(&self.name) && self.name == policy.name && self.name != tool.workspace,
            "unknown or conflicting HTTPS destination name"
        );
        let url = policy
            .url
            .parse::<ureq::http::Uri>()
            .context("invalid catalog HTTPS URL")?;
        let authority = url.authority().context("missing catalog HTTPS authority")?;
        // Uri accepts non-numeric ports. Require the same host[:port]
        // spelling the proxy will use when matching a CONNECT request.
        let host = authority.host();
        ensure!(
            url.scheme_str() == Some("https")
                && !host.is_empty()
                && (authority.as_str() == host
                    || authority.port_u16().is_some_and(
                        |port| port != 0 && authority.as_str() == format!("{host}:{port}")
                    ))
                && url.query().is_none()
                && policy.url.is_ascii(),
            "expected a catalog HTTPS URL with a plain host[:port] and no query"
        );
        ensure!(
            policy
                .methods
                .iter()
                .chain(&self.methods)
                .all(|m| m.eq_ignore_ascii_case("GET") || m.eq_ignore_ascii_case("HEAD")),
            "HTTPS only supports GET and HEAD"
        );
        ensure!(
            self.prefix.starts_with('/') && self.prefix.is_ascii() && !self.prefix.contains('?'),
            "expected an absolute HTTPS path prefix without a query"
        );
        let methods: Vec<_> = policy.methods.iter().map(String::as_str).collect();
        let scope = Scope::new(&policy.url, &methods)
            .map_err(|_| anyhow!("invalid catalog HTTPS scope"))?;
        let destination = HttpDestination::new(scope)
            .restrict(&self.methods, &self.prefix)
            .map_err(|_| anyhow!("invalid HTTPS methods or prefix outside catalog scope"))?;
        Ok((self.name, destination))
    }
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
    #[serde(default)]
    apps: BTreeMap<String, Request>,
    #[serde(default, deserialize_with = "native_requests")]
    codex: NativeRequests,
    #[serde(default, deserialize_with = "native_requests")]
    claude: NativeRequests,
    shell: Option<toml::Table>,
}

// Keep name lists as shorthand for selecting only the base profile. Decode
// the remaining keys against each client's own schema before granting access.
type NativeRequests = Vec<(String, toml::Table)>;

fn native_requests<'de, D: serde::Deserializer<'de>>(input: D) -> Result<NativeRequests, D::Error> {
    use serde::de::Error;
    match toml::Value::deserialize(input)? {
        toml::Value::Table(mut options) => {
            let Some(toml::Value::String(profile)) = options.remove("profile") else {
                return Err(D::Error::custom(
                    "expected a native profile name in `profile`",
                ));
            };
            Ok(vec![(profile, options)])
        }
        toml::Value::Array(names) => names
            .into_iter()
            .map(|name| match name {
                toml::Value::String(name) => Ok((name, toml::Table::new())),
                _ => Err(D::Error::custom("expected a list of native profile names")),
            })
            .collect(),
        _ => Err(D::Error::custom(
            "expected a native profile table or name list",
        )),
    }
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
    https: Option<HttpsRequest>,
}

struct App {
    tool: Tool,
    mode: Mode,
    grant: DirWorkspace,
    lang: bool,
    cargo_cache: bool,
    https: Option<(String, Arc<dyn Destination>)>,
}

pub enum Invocation {
    Exec {
        profile: Option<String>,
        argv: Vec<String>,
    },
    Batch(Vec<Vec<String>>),
}

pub struct Profile {
    config: PathBuf,
    root: PathBuf,
    cli: PathBuf,
    runtime: Option<(PathBuf, PathBuf)>,
    apps: BTreeMap<String, App>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    codex: BTreeMap<String, CodexProfile>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    claude: BTreeMap<String, ClaudeProfile>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    shell: Option<(String, ShellProfile)>,
    fingerprint: String,
}

// Native wrappers take one literal prompt or an offline check. Keep every
// other switch out of the client and never send CLI options as a paid prompt.
const NATIVE_ARGS: &str = r#"if [ "$#" -gt 1 ]; then
    echo 'capos: unexpected argument (expected one quoted prompt or --check)' >&2
    exit 2
fi
case "${1-}" in
    --check) ;;
    -*) echo 'capos: unsupported option (expected one prompt or --check)' >&2; exit 2 ;;
    *) set -- -- "$@" ;;
esac
"#;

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
        ensure!(
            !project.apps.is_empty()
                || !project.codex.is_empty()
                || !project.claude.is_empty()
                || project.shell.is_some(),
            "no apps requested"
        );
        ensure!(
            (project.codex.is_empty() && project.claude.is_empty() && project.shell.is_none())
                || cfg!(all(target_os = "macos", target_arch = "aarch64")),
            "Native profiles require Apple Silicon macOS"
        );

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
        let runtime = if project.apps.is_empty() {
            None
        } else {
            Some((
                trusted(
                    &mut hash,
                    &root,
                    &catalog.helper.context("missing VM helper")?,
                    false,
                )?,
                trusted(
                    &mut hash,
                    &root,
                    &catalog.libkrun.context("missing libkrun")?,
                    false,
                )?,
            ))
        };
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
            let https = request
                .https
                .map(|https| https.resolve(&tool, mode))
                .transpose()
                .with_context(|| format!("{id}: invalid HTTPS request"))?;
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
                    https,
                },
            );
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let codex = agents::resolve(
            project.codex,
            catalog.codex,
            &mut commands,
            &mut hash,
            &root,
        )?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let claude = agents::resolve(
            project.claude,
            catalog.claude,
            &mut commands,
            &mut hash,
            &root,
        )?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let shell = project
            .shell
            .map(|request| ShellProfile::resolve(request, catalog.shell, &mut hash, &root))
            .transpose()?;
        let fingerprint = format!("{:x}", hash.finalize());
        Ok(Self {
            config,
            root,
            cli,
            runtime,
            apps,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            codex,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            claude,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shell,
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
        println!("project {:?}", self.root);
        if let Some((helper, libkrun)) = &self.runtime {
            println!("helper {helper:?}\nlibkrun {libkrun:?}");
            println!("2 CPUs | 4096 MiB | 600 s | 512 MiB control limit");
        }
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
            if let Some((name, destination)) = &app.https {
                println!(
                    "  {name}: {} (prefix itself and subpaths)",
                    destination.describe()
                );
                println!(
                    "  WARNING: this app can send readable data to this service through URLs and headers."
                );
            } else {
                println!("  offline");
            }
            if app.cargo_cache {
                println!(
                    "  private Cargo target cache: executable guest data, 64 MiB, 1 hour, exact inputs only"
                );
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        for (id, preset) in &self.codex {
            preset.plan(id);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        for (id, preset) in &self.claude {
            preset.plan(id);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some((id, preset)) = &self.shell {
            preset.plan(id);
        }
        println!("fingerprint {}", self.fingerprint);
        Ok(ExitCode::SUCCESS)
    }

    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub(crate) fn approval(&self) -> Result<String> {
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
        let wrappers = self
            .apps
            .iter()
            .map(|(id, app)| (id, &app.tool.command, None::<&str>));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let wrappers = wrappers
            .chain(
                self.codex
                    .iter()
                    .map(|(id, preset)| (id, &preset.command, Some("codex"))),
            )
            .chain(
                self.claude
                    .iter()
                    .map(|(id, preset)| (id, &preset.command, Some("claude"))),
            );
        for (_, command, client) in wrappers.clone() {
            // Only the matching native client may replace its own command.
            // Its executable was pinned outside the project during approval.
            if client == Some(command.as_str()) {
                continue;
            }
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
            for (id, command, client) in wrappers {
                let mut wrapper = File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o700)
                    .open(temp.path().join(command))?;
                let quote = |p: &Path| -> Result<String> {
                    Ok(format!("'{}'", text(p)?.replace('\'', r"'\''")))
                };
                writeln!(wrapper, "#!/bin/sh")?;
                let cli = quote(&self.cli)?;
                let config = quote(&self.config)?;
                let root = quote(&self.root)?;
                if let Some(client) = client {
                    wrapper.write_all(NATIVE_ARGS.as_bytes())?;
                    writeln!(
                        wrapper,
                        r#"exec {cli} --config-dir {config} {client} --profile {id} --project {root} --activation {token} "$@""#
                    )?;
                } else {
                    writeln!(
                        wrapper,
                        r#"exec {cli} --config-dir {config} exec --app {id} --project {root} --profile {token} -- "$@""#
                    )?;
                }
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if self
                .shell
                .as_ref()
                .is_some_and(|(_, preset)| preset.auto_enter)
            {
                File::create_new(temp.path().join(".auto-shell"))?;
            }
            fs::rename(temp.path(), &path)?;
        }
        println!("{}", text(&path)?);
        Ok(ExitCode::SUCCESS)
    }

    pub fn review_target(
        mut self,
        name: &str,
        token: &str,
        codex: bool,
    ) -> Result<(PathBuf, DirWorkspace)> {
        ensure!(self.approval()? == token, "project approval changed");
        if codex {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                // Both use the same filtered snapshot. A colon cannot appear
                // in a Codex profile name.
                if let Some(id) = name.strip_prefix("shell:") {
                    ensure!(
                        self.shell
                            .as_ref()
                            .is_some_and(|(requested, _)| requested == id),
                        "shell review access required"
                    );
                } else {
                    ensure!(
                        self.codex.get(name).is_some_and(|preset| preset.review),
                        "Codex review access required"
                    );
                }
                let workspace = DirWorkspace::open(&self.root)?;
                return Ok((self.root, workspace));
            }
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            anyhow::bail!("Native profiles require Apple Silicon macOS");
        }
        let app = self.apps.remove(name).context("unknown app")?;
        ensure!(app.mode == Mode::Review, "review access required");
        Ok((self.root.join(app.tool.workspace), app.grant))
    }

    fn check_activation(&self, profile: Option<&str>) -> Result<String> {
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
        Ok(token)
    }

    pub fn run(
        mut self,
        name: &str,
        invocation_kind: Invocation,
        limits: Limits,
        defer: bool,
    ) -> Result<ExitCode> {
        let (token, steps) = match invocation_kind {
            Invocation::Exec { profile, argv } => {
                (self.check_activation(profile.as_deref())?, vec![argv])
            }
            Invocation::Batch(steps) => {
                let token = self.check_activation(None)?;
                ensure!(
                    !self.apps.get(name).is_some_and(|app| app.https.is_some()),
                    "batch requires an offline app"
                );
                (token, steps)
            }
        };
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
                let config = self.config.clone();
                let root = self.root.clone();
                let approved = token.clone();
                let approve = super::changeset::confirm_review(move || {
                    let current = Profile::load(Some(config.clone()), root.clone())?;
                    ensure!(current.approval()? == approved, "project approval changed");
                    Ok(())
                });
                reviewed_grant(app.grant, &self.root.join(&tool.workspace), approve)?
            }
        };
        let mut argv = invocation(&tool, app.lang, steps)?;
        let mut grants = vec![(tool.workspace, Handler::Workspace(workspace))];
        if let Some((name, destination)) = app.https {
            grants.push((name, Handler::Destination(destination)));
        }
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
        let (helper, libkrun) = self.runtime.context("missing VM runtime")?;
        let vm = VmExecutor::new(VmConfig {
            helper,
            libkrun,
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

// Native clients must not resolve back to their own activation wrappers.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn is_wrapper(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .is_some_and(name_token)
}

fn name_token(token: &str) -> bool {
    token.len() == 97 && token.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}
