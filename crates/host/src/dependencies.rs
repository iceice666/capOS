//! Two authority phases, three fresh boots. Only the first boot has a
//! destination; only the last sees project code. Neither offline boot can
//! change the frozen inputs or the handoff seen by the other.
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use cap_std::fs::{Dir, OpenOptionsExt};
use capos::handlers::credential::Credentialed;
use capos::handlers::fs::{DirWorkspace, ReadOnly, Unreviewed};
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::vm::Snapshot;
use capos::handlers::{Destination, Handler, Workspace};

use super::{Limits, execute_vm, read_credential, vm_executor};

#[derive(clap::Args)]
pub struct Options {
    /// Project containing the lock file and build script.
    project: PathBuf,
    /// Only GET and HEAD under this HTTPS URL prefix are granted.
    #[arg(long)]
    registry: String,
    /// PEM trust anchor for a private registry, used only by the host.
    #[arg(long)]
    registry_ca: Option<PathBuf>,
    /// Host-side credential, e.g. bearer@env:NPM_TOKEN.
    #[arg(long, value_name = "SCHEME@SOURCE")]
    credential: Option<String>,
    /// Limits apply separately to each boot.
    #[command(flatten)]
    limits: Limits,
}

fn destination(options: &Options) -> Result<Arc<dyn Destination>> {
    ensure!(
        options.registry.starts_with("https://"),
        "registry requires HTTPS"
    );
    let scope = Scope::new(&options.registry, &["GET", "HEAD"]).map_err(|e| anyhow!(e))?;
    let handler = match &options.registry_ca {
        Some(path) => HttpDestination::trusting(scope, &fs::read(path)?).map_err(|e| anyhow!(e))?,
        None => HttpDestination::new(scope),
    };
    let registry = Arc::new(handler);
    if let Some(spec) = &options.credential {
        if let Some((_, path)) = spec.split_once("@file:") {
            let path = Path::new(path).canonicalize()?;
            let meta = path.metadata()?;
            ensure!(
                meta.is_file()
                    && meta.nlink() == 1
                    && !path.starts_with(options.project.canonicalize()?),
                "registry credentials require a private regular file outside the project"
            );
        }
        let (_, credential) = read_credential(&format!("registry={spec}"))?;
        return Credentialed::wrap(registry, credential).map_err(|e| anyhow!(e));
    }
    Ok(registry)
}

fn manifests(project: &Snapshot, target: &Path, names: &[&str]) -> Result<()> {
    const MAX: u64 = 16 * 1024 * 1024;
    let dir = Dir::from_std_file(project.mount()?.dir.into());
    fs::create_dir(target)?;
    for &name in names {
        ensure!(
            dir.symlink_metadata(name)?.is_file(),
            "{name} must be a regular file"
        );
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.read(true);
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        let input = dir.open_with(name, &opts)?;
        ensure!(
            input.metadata()?.is_file(),
            "{name} is no longer a regular file"
        );
        let mut output = fs::File::create_new(target.join(name))?;
        let n = std::io::copy(&mut input.take(MAX + 1), &mut output)?;
        ensure!(n <= MAX, "{name} exceeds 16 MiB");
    }
    Ok(())
}

pub struct Recipe {
    name: &'static str,
    manifests: &'static [&'static str],
    validate: fn(&Path, &dyn Destination) -> Result<()>,
    download: &'static str,
    verify: &'static str,
    build: &'static [&'static str],
    handoff: Handoff,
}

pub const NPM: Recipe = Recipe {
    name: "npm",
    handoff: Handoff::Cache,
    manifests: &["package.json", "package-lock.json"],
    validate: npm_policy,
    download: r#"
        cd /work/project
        npm ci --registry="$1" --cache=/tmp/npm --ignore-scripts --no-audit --no-fund --fetch-retries=0 --no-update-notifier
        if test -d /tmp/npm/_cacache; then cp -R /tmp/npm/_cacache /work/cache/; fi
    "#,
    verify: r#"
        cd /work/project
        npm ci --offline --ignore-scripts --registry="$1" --cache=/work/cache --no-audit --no-fund --no-update-notifier
    "#,
    build: &[r#"
        cd /work/project
        export npm_config_offline=true npm_config_cache=/work/cache
        npm ci --offline --registry="$1" --cache=/work/cache --no-audit --no-fund --no-update-notifier
        npm run build
    "#],
};

// Download only explicitly locked wheels. Let pip resolve the *full* closure
// offline, with no installed packages and no source distribution fallback.
const INSTALL: &str = r#"
    cd /tmp
    pip --isolated --disable-pip-version-check --no-cache-dir --no-input install \
        --target /tmp/site --ignore-installed --no-index --find-links=/work/cache \
        --require-hashes --only-binary=:all: -r /work/project/requirements.lock
"#;

pub const PIP: Recipe = Recipe {
    name: "pip",
    handoff: Handoff::Wheels,
    manifests: &["requirements.lock"],
    validate: pip_policy,
    download: r#"
        cd /tmp
        pip --isolated --disable-pip-version-check --no-cache-dir --no-input download \
            --index-url "$1" --cert /ctl/ca.pem --proxy "$HTTPS_PROXY" --retries 0 \
            --dest /work/cache --require-hashes --only-binary=:all: --no-deps \
            -r /work/project/requirements.lock
    "#,
    verify: INSTALL,
    build: &[
        INSTALL,
        r#"
        cd /work/project
        export PYTHONPATH=/tmp/site PATH=/tmp/site/bin:/bin
        exec sh build.sh
    "#,
    ],
};

// These are input policy checks, not dependency resolution. Reject lock
// entries that could select a VCS, local tree or unverified archive.
fn npm_policy(input: &Path, registry: &dyn Destination) -> Result<()> {
    use base64::Engine;
    // The build must not silently prefer another lock over the verified one.
    ensure!(
        matches!(input.join("npm-shrinkwrap.json").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        "npm-shrinkwrap.json would override the frozen package-lock.json"
    );
    let lock: serde_json::Value =
        serde_json::from_slice(&fs::read(input.join("package-lock.json"))?)?;
    ensure!(
        matches!(lock["lockfileVersion"].as_u64(), Some(2 | 3)),
        "expected npm lockfileVersion 2 or 3"
    );
    let packages = lock["packages"]
        .as_object()
        .context("missing locked packages")?;
    let origin = registry.origin();
    for (name, package) in packages {
        if name.is_empty() {
            continue;
        }
        ensure!(
            name.starts_with("node_modules/") && package.get("link").is_none(),
            "unsupported npm workspace or link"
        );
        let path = package["resolved"]
            .as_str()
            .and_then(|url| url.strip_prefix(&origin))
            .filter(|p| p.starts_with('/'))
            .context("package outside the granted registry")?;
        registry.permits("GET", path)?;
        let (kind, digest) = package["integrity"]
            .as_str()
            .and_then(|s| s.split_once('-'))
            .context("missing npm integrity")?;
        let size = match kind {
            "sha256" => 32,
            "sha384" => 48,
            "sha512" => 64,
            _ => anyhow::bail!("unsupported npm integrity"),
        };
        ensure!(
            base64::engine::general_purpose::STANDARD
                .decode(digest)?
                .len()
                == size,
            "invalid npm integrity"
        );
    }
    Ok(())
}

fn pip_policy(input: &Path, _: &dyn Destination) -> Result<()> {
    // A requirements file can also supply command options, includes, URLs,
    // environment expansion and build backends. Admit just the pin/hash
    // subset. pip is responsible for versions, metadata and hash checks.
    let lock = fs::read_to_string(input.join("requirements.lock"))?;
    ensure!(lock.is_ascii(), "expected an ASCII wheel lock");
    for line in lock.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let mut words = line.split_ascii_whitespace();
        let pin = words.next().unwrap();
        let digest = words
            .next()
            .and_then(|s| s.strip_prefix("--hash=sha256:"))
            .context("expected one SHA-256 hash per pin")?;
        let (name, version) = pin.split_once("==").context("expected a pinned wheel")?;
        ensure!(
            name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && !version.is_empty()
                && version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
                && words.next().is_none(),
            "expected a pinned wheel and SHA-256 hash, not pip options or URLs"
        );
    }
    Ok(())
}

enum Handoff {
    Cache,
    Wheels,
}

impl Handoff {
    // The downloader is gone. Limit what crosses into the next boots even
    // if its export contained valid but unrelated files or symbolic links.
    fn check(&self, root: &Path) -> Result<()> {
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let allowed = match self {
                    Self::Wheels => {
                        kind.is_file() && entry.path().extension().is_some_and(|s| s == "whl")
                    }
                    Self::Cache if dir == root => kind.is_dir() && entry.file_name() == "_cacache",
                    Self::Cache => kind.is_file() || kind.is_dir(),
                };
                ensure!(allowed, "unexpected dependency handoff entry");
                if kind.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Ok(())
    }
}

pub fn build(options: Options, recipe: Recipe) -> Result<ExitCode> {
    let registry = destination(&options)?;
    let executor = vm_executor(Some(options.limits), super::Streams::default())?;
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let source = temp.path().join("source");
    let project = Arc::new(Snapshot::capture_at(
        DirWorkspace::open(&options.project)?,
        &options.project,
        &source,
    )?);
    let input = temp.path().join("manifests");
    manifests(&project, &input, recipe.manifests).context("cannot freeze dependency manifests")?;
    (recipe.validate)(&source, registry.as_ref())?;
    let input = Arc::new(DirWorkspace::open(&input)?);
    let handoff = temp.path().join("cache");
    fs::create_dir(&handoff)?;
    let cache = Arc::new(DirWorkspace::open(&handoff)?);
    let run = |phase: &str,
               script: &str,
               source: Arc<dyn Workspace>,
               destination: Option<Arc<dyn Destination>>| {
        let handoff = if destination.is_some() {
            Unreviewed::wrap(cache.clone())
        } else {
            ReadOnly::scratch(cache.clone())
        };
        let mut grants = vec![
            (
                "project".into(),
                Handler::Workspace(ReadOnly::scratch(source)),
            ),
            ("cache".into(), Handler::Workspace(handoff)),
        ];
        if let Some(destination) = destination {
            grants.push(("registry".into(), Handler::Destination(destination)));
        }
        let argv = [
            "sh".into(),
            "-ec".into(),
            script.into(),
            phase.into(),
            options.registry.clone(),
        ];
        eprintln!("{} {phase}", recipe.name);
        execute_vm(executor.as_ref(), &argv, grants)
            .with_context(|| format!("{} {phase} failed", recipe.name))
    };
    let status = run(
        "download (registry only)",
        recipe.download,
        input.clone(),
        Some(registry),
    )?;
    if status != ExitCode::SUCCESS {
        return Ok(status);
    }
    recipe.handoff.check(&handoff)?;
    let status = run("verify (offline)", recipe.verify, input, None)?;
    if status != ExitCode::SUCCESS {
        return Ok(status);
    }
    run("build (offline)", &recipe.build.join("\n"), project, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn registry() -> HttpDestination {
        HttpDestination::new(Scope::new("https://registry.invalid/pkg/", &["GET"]).unwrap())
    }

    #[test]
    fn wheel_locks_cannot_supply_pip_options_or_alternate_sources() {
        let temp = tempfile::tempdir().unwrap();
        let check = |line: &str| {
            fs::write(temp.path().join("requirements.lock"), line).unwrap();
            pip_policy(temp.path(), &registry())
        };
        let hash = format!("--hash=sha256:{}", "0".repeat(64));
        check(&format!("example-pkg==1.0 {hash}\n")).unwrap();
        for bad in [
            "--no-binary=:all:",
            "--extra-index-url https://other.invalid/",
            "-r other",
            "-e .",
            "file:local.whl",
            "example @ https://other.invalid/x",
            "example==1 --no-binary :all:",
            "example===1",
            "${OTHER}==1",
        ] {
            assert!(check(&format!("{bad} {hash}")).is_err(), "{bad}");
        }
        assert!(check("example==1").is_err());
    }

    #[test]
    fn npm_requires_a_single_registry_lock_with_integrity() {
        let temp = tempfile::tempdir().unwrap();
        let lock = temp.path().join("package-lock.json");
        let write = |url: &str, hash: &str| {
            let doc = serde_json::json!({"lockfileVersion":3,"packages":{"node_modules/demo":{"resolved":url,"integrity":hash}}});
            fs::write(&lock, doc.to_string()).unwrap();
            npm_policy(temp.path(), &registry())
        };
        let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let url = "https://registry.invalid/pkg/demo.tgz";
        write(url, hash).unwrap();
        assert!(write(url, "").is_err());
        assert!(write("https://registry.invalid/other/demo.tgz", hash).is_err());
        assert!(write("file:local.tgz", hash).is_err());
        fs::write(temp.path().join("npm-shrinkwrap.json"), "{}").unwrap();
        assert!(write(url, hash).is_err());
    }

    #[test]
    fn manifest_links_never_reach_the_downloader() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(temp.path().join("private"), b"not a lock").unwrap();
        symlink("../private", root.join("requirements.lock")).unwrap();
        let snapshot = Snapshot::capture_at(
            DirWorkspace::open(&root).unwrap(),
            &root,
            &temp.path().join("source"),
        )
        .unwrap();
        let input = temp.path().join("manifests");
        assert!(manifests(&snapshot, &input, PIP.manifests).is_err());
        assert!(!input.join("requirements.lock").exists());
    }

    #[test]
    fn dependency_handoffs_reject_links_and_unexpected_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("_cacache");
        fs::create_dir(&cache).unwrap();
        Handoff::Cache.check(root).unwrap();
        assert!(Handoff::Wheels.check(root).is_err());
        symlink("outside", cache.join("link")).unwrap();
        assert!(Handoff::Cache.check(root).is_err());
        fs::remove_dir_all(cache).unwrap();
        fs::write(root.join("demo.whl"), []).unwrap();
        Handoff::Wheels.check(root).unwrap();
        assert!(Handoff::Cache.check(root).is_err());
        symlink("outside", root.join("link.whl")).unwrap();
        assert!(Handoff::Wheels.check(root).is_err());
    }
}
