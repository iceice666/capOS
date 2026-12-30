//! The download VM only gets manifests. Its cache is untrusted input for
//! a new offline VM, never a host npm cache or a shared build directory.
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use cap_std::fs::Dir;
use capos::handlers::credential::Credentialed;
use capos::handlers::fs::{DirWorkspace, ReadOnly, Unreviewed};
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::{Destination, Handler, Workspace};

use super::{Limits, execute_vm, read_credential, vm_executor};

#[derive(clap::Args)]
pub struct Options {
    /// Project with package.json, package-lock.json and a build script.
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
        let (_, credential) = read_credential(&format!("registry={spec}"))?;
        return Credentialed::wrap(registry, credential).map_err(|e| anyhow!(e));
    }
    Ok(registry)
}

fn manifests(project: &DirWorkspace, target: &Path) -> Result<()> {
    const MAX: u64 = 16 * 1024 * 1024;
    let dir = Dir::from_std_file(project.mount()?.dir.into());
    fs::create_dir(target)?;
    for name in ["package.json", "package-lock.json"] {
        ensure!(
            dir.symlink_metadata(name)?.is_file(),
            "{name} must be a regular file"
        );
        let mut opts = cap_std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        }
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

pub fn build(options: Options) -> Result<ExitCode> {
    let registry = destination(&options)?;
    let executor = vm_executor(Some(options.limits), super::Streams::default())?;
    let project = Arc::new(DirWorkspace::open(&options.project)?);
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    ensure!(
        !temp
            .path()
            .canonicalize()?
            .starts_with(options.project.canonicalize()?),
        "the project contains the private npm staging directory"
    );
    let input = temp.path().join("manifests");
    manifests(&project, &input).context("cannot prepare npm manifests")?;
    let cache = temp.path().join("cache");
    fs::create_dir(&cache)?;
    let cache = Arc::new(DirWorkspace::open(&cache)?);

    let grants = vec![
        ("registry".into(), Handler::Destination(registry)),
        (
            "project".into(),
            Handler::Workspace(ReadOnly::scratch(Arc::new(DirWorkspace::open(&input)?))),
        ),
        (
            "cache".into(),
            Handler::Workspace(Unreviewed::wrap(cache.clone())),
        ),
    ];
    // Pass the URL as an argument, never as shell syntax. npm logs, config,
    // node_modules and HOME stay in the download VM.
    let fetch = r#"
        cd /work/project
        npm ci --registry="$1" --cache=/tmp/npm --ignore-scripts --no-audit --no-fund --fetch-retries=0 --no-update-notifier
        if test -d /tmp/npm/_cacache; then cp -R /tmp/npm/_cacache /work/cache/; fi
    "#;
    let argv = [
        "sh".into(),
        "-ec".into(),
        fetch.into(),
        "fetch".into(),
        options.registry.clone(),
    ];
    eprintln!("npm download (registry only)");
    let status = execute_vm(executor.as_ref(), &argv, grants).context("npm download failed")?;
    if status != ExitCode::SUCCESS {
        return Ok(status);
    }

    let grants = vec![
        (
            "project".into(),
            Handler::Workspace(ReadOnly::scratch(project)),
        ),
        ("cache".into(), Handler::Workspace(ReadOnly::scratch(cache))),
    ];
    let build = r#"
        cd /work/project
        export npm_config_offline=true npm_config_cache=/work/cache
        npm ci --offline --registry="$1" --cache=/work/cache --no-audit --no-fund --no-update-notifier
        npm run build
    "#;
    let argv = [
        "sh".into(),
        "-ec".into(),
        build.into(),
        "build".into(),
        options.registry,
    ];
    eprintln!("npm build (offline)");
    execute_vm(executor.as_ref(), &argv, grants).context("offline npm build failed")
}
