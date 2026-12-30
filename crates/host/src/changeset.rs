//! One private file per export. Its ID covers both the target and guest bytes.
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use capos::handlers::changes::Changes;
use capos::handlers::fs::DirWorkspace;
use capos::handlers::hold::{Approver, AskOnTerminal, Decision, Held, Outbox, Pending};
use capos::handlers::vm::Snapshot;
use capos::handlers::{Error, Workspace, review};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::profile::{self, Profile};

const HEADER_LIMIT: u64 = 64 * 1024;
const TTL: u64 = 24 * 3600;

#[derive(Clone, Serialize, Deserialize)]
pub struct Approval {
    pub project: PathBuf,
    pub name: String,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
struct Record {
    target: PathBuf,
    approval: Option<Approval>,
    #[serde(default)]
    codex: bool,
    baseline: String,
    created: u64,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    file.rewind()?;
    Ok(format!("{:x}", hash.finalize()))
}

impl Record {
    fn save(&self, config: &Path, archive: &mut dyn Read) -> Result<String> {
        let mut file = tempfile::NamedTempFile::new_in(config)?;
        serde_json::to_writer(&mut file, self)?;
        file.write_all(b"\n")?;
        ensure!(
            file.stream_position()? < HEADER_LIMIT,
            "change set header too large"
        );
        io::copy(archive, &mut file)?;
        file.as_file().sync_all()?;
        let id = digest(file.as_file_mut())?;
        file.persist_noclobber(config.join(format!("changes-{id}")))?;
        Ok(id)
    }

    fn grant(&self, config: &Path) -> Result<DirWorkspace> {
        ensure!(
            now()?
                .checked_sub(self.created)
                .is_some_and(|age| age < TTL),
            "expired change set"
        );
        let config = profile::config_path(Some(config.to_owned()), &self.target.canonicalize()?)?;
        if let Some(app) = &self.approval {
            let (path, grant) = Profile::load(Some(config), app.project.clone())?
                .review_target(&app.name, &app.token)?;
            ensure!(path == self.target, "review target changed");
            Ok(grant)
        } else {
            Ok(DirWorkspace::open(&self.target)?)
        }
    }
}

#[derive(Default)]
pub struct Receipt(Arc<OnceLock<String>>);

impl Receipt {
    pub fn capture(
        &mut self,
        config: PathBuf,
        target: PathBuf,
        host: DirWorkspace,
        approval: Option<Approval>,
    ) -> Result<Arc<dyn Workspace>> {
        let snapshot = Snapshot::capture(host, &target)?;
        Ok(self.attach(config, target, snapshot, approval, false))
    }

    fn attach(
        &self,
        config: PathBuf,
        target: PathBuf,
        snapshot: Snapshot,
        approval: Option<Approval>,
        codex: bool,
    ) -> Arc<dyn Workspace> {
        let baseline = snapshot.fingerprint();
        let receipt = self.0.clone();
        snapshot.defer(move |archive| {
            let mut save = || -> Result<String> {
                Record {
                    target: target.clone(),
                    approval: approval.clone(),
                    codex,
                    baseline: baseline.clone(),
                    created: now()?,
                }
                .save(&config, archive)
            };
            let id = save().map_err(|e| Error::Failed(format!("saving changes: {e}")))?;
            receipt
                .set(id)
                .map_err(|_| Error::Failed("duplicate export".into()))
        })
    }

    pub fn report(&self) {
        if let Some(id) = self.0.get() {
            eprintln!("\ncapos: saved change set {id}");
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub struct NativeReview {
    config: PathBuf,
    target: PathBuf,
    snapshot: Snapshot,
}

#[cfg(any(target_os = "macos", test))]
impl NativeReview {
    pub fn stage(config: Option<PathBuf>, project: &Path, work: &Path) -> Result<Self> {
        let target = project.canonicalize()?;
        let config = profile::config_path(config, &target)?;
        let snapshot = Snapshot::capture_codex(DirWorkspace::open(&target)?, &target, Some(work))?;
        Ok(Self {
            config,
            target,
            snapshot,
        })
    }

    pub fn save(self) -> Result<()> {
        let changes = self.snapshot.codex_changes()?;
        if !changes.is_empty() {
            let receipt = Receipt::default();
            receipt
                .attach(self.config, self.target, self.snapshot, None, true)
                .export(&changes)?;
            receipt.report();
        }
        Ok(())
    }
}

pub enum Action {
    Diff,
    Apply,
    Discard,
}

pub fn run(config: Option<PathBuf>, id: String, action: Action) -> Result<ExitCode> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "invalid change set ID"
    );
    let config = profile::private_dir(config)?;
    let path = config.join(format!("changes-{id}"));
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    file.try_lock().context("change set is busy")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.ino() == path.symlink_metadata()?.ino(),
        "invalid change set file"
    );
    if matches!(action, Action::Discard) {
        fs::remove_file(path)?;
        return Ok(ExitCode::SUCCESS);
    }
    ensure!(
        meta.len() <= HEADER_LIMIT + 256 * 1024 * 1024 && digest(&mut file)? == id,
        "damaged change set"
    );
    let mut reader = BufReader::new(&file);
    let mut header = Vec::new();
    (&mut reader)
        .take(HEADER_LIMIT)
        .read_until(b'\n', &mut header)?;
    ensure!(header.last() == Some(&b'\n'), "invalid change set header");
    let record: Record = serde_json::from_slice(&header)?;
    let grant = record.grant(&config)?;
    let snapshot = if record.codex {
        ensure!(record.approval.is_none(), "invalid native change set");
        Snapshot::capture_codex(grant, &record.target, None)?
    } else {
        Snapshot::capture(grant, &record.target)?
    };
    ensure!(
        record.baseline == snapshot.fingerprint(),
        "conflict: workspace changed since staging"
    );
    let mut archive = tempfile::tempfile()?;
    io::copy(&mut reader, &mut archive)?;
    archive.rewind()?;
    let changes = Changes::read_complete(archive)?;
    eprintln!(
        "change set {id} for {}",
        review::shown_name(&record.target.to_string_lossy())
    );
    if matches!(action, Action::Diff) {
        println!(
            "{}",
            review::shown(&review::of_export(&snapshot, &changes).text)
        );
        return Ok(ExitCode::SUCCESS);
    }
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "apply requires a terminal on stdin and stderr"
    );
    let approve = move |pending: &Pending| {
        let decision = AskOnTerminal.decide(pending);
        if !matches!(decision, Decision::Reject(_))
            && let Err(e) = record.grant(&config)
        {
            return Decision::Reject(format!("rechecking authorization: {e}"));
        }
        decision
    };
    let workspace =
        Held::<dyn Workspace>::wrap(Arc::new(snapshot), Arc::new(approve), Outbox::default());
    let refused = workspace.export(&changes)?;
    fs::remove_file(path).context("applied changes but could not remove the saved set")?;
    for refusal in &refused {
        eprintln!("not kept: {}", review::shown_name(&refusal.to_string()));
    }
    Ok(if refused.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn native_change_set_reopens_filtered_snapshot_and_detects_host_edits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let config = temp.path().join("config");
        let project = temp.path().join("project");
        let work = temp.path().join("work");
        fs::create_dir(&config)?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700))?;
        fs::create_dir_all(project.join(".aws"))?;
        fs::write(project.join(".aws/credentials"), "secret")?;
        fs::write(project.join("file"), "host\n")?;
        let review = NativeReview::stage(Some(config.clone()), &project, &work)?;
        assert!(!work.join(".aws").exists());
        fs::write(work.join("file"), "changed\n")?;
        review.save()?;
        assert_eq!(fs::read(project.join("file"))?, b"host\n");
        let file = fs::read_dir(&config)?.next().unwrap()?;
        let name = file.file_name();
        let id = name
            .to_str()
            .unwrap()
            .strip_prefix("changes-")
            .unwrap()
            .to_owned();
        assert_eq!(
            run(Some(config.clone()), id.clone(), Action::Diff)?,
            ExitCode::SUCCESS
        );
        fs::write(project.join("file"), "host edit\n")?;
        let err = run(Some(config.clone()), id.clone(), Action::Diff).unwrap_err();
        assert!(err.to_string().contains("conflict"), "{err}");
        assert_eq!(run(Some(config), id, Action::Discard)?, ExitCode::SUCCESS);
        Ok(())
    }

    #[test]
    fn expired_sets_can_only_be_discarded_even_without_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().to_owned();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        let record = Record {
            codex: false,
            target: config.join("missing"),
            approval: None,
            baseline: String::new(),
            created: now().unwrap() - TTL,
        };
        let id = record.save(&config, &mut io::empty()).unwrap();
        for action in [Action::Diff, Action::Apply] {
            let err = run(Some(config.clone()), id.clone(), action).unwrap_err();
            assert!(err.to_string().contains("expired"), "{err}");
        }
        assert_eq!(
            run(Some(config.clone()), id, Action::Discard).unwrap(),
            ExitCode::SUCCESS
        );
        assert_eq!(fs::read_dir(config).unwrap().count(), 0);
    }

    #[test]
    fn discard_does_not_follow_links_or_accept_paths() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().to_owned();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        let id = "a".repeat(64);
        let original = config.join("catalog.toml");
        fs::write(&original, "private").unwrap();
        symlink(&original, config.join(format!("changes-{id}"))).unwrap();
        for invalid in [id, "../catalog.toml".to_owned()] {
            assert!(run(Some(config.clone()), invalid, Action::Discard).is_err());
        }
        assert_eq!(fs::read_to_string(original).unwrap(), "private");
    }
}
