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
use crate::SHORT_ID_LEN;

mod catalog;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) mod history;
mod prune;
pub use catalog::list;
pub use prune::prune;

const HEADER_LIMIT: u64 = 64 * 1024;
const HISTORY_LIMIT: usize = 32 * 1024 * 1024;
const TTL: u64 = 24 * 3600;

#[derive(PartialEq, Eq)]
enum Age {
    Future,
    Active(u64),
    Expired,
}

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
    #[serde(default)]
    branch: bool,
    #[serde(default)]
    incomplete: bool,
    #[serde(default)]
    commits: usize,
    #[serde(default)]
    history_bytes: usize,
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

    fn age_at(&self, time: u64) -> Age {
        match time.checked_sub(self.created) {
            None => Age::Future,
            Some(age) if age < TTL => Age::Active(TTL - age),
            Some(_) => Age::Expired,
        }
    }

    fn grant(&self, config: &Path) -> Result<DirWorkspace> {
        match self.age_at(now()?) {
            Age::Active(_) => (),
            Age::Future => anyhow::bail!("change set created in the future"),
            Age::Expired => anyhow::bail!("expired change set"),
        }
        let config = profile::config_path(Some(config.to_owned()), &self.target.canonicalize()?)?;
        if let Some(app) = &self.approval {
            let (path, grant) = Profile::load(Some(config), app.project.clone())?
                .review_target(&app.name, &app.token, self.codex)?;
            ensure!(path == self.target, "review target changed");
            Ok(grant)
        } else {
            Ok(DirWorkspace::open(&self.target)?)
        }
    }
}

#[derive(Default)]
pub struct Receipt {
    id: Arc<OnceLock<String>>,
    branch: bool,
    incomplete: bool,
    commits: usize,
    history: Arc<[u8]>,
}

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
        let receipt = self.id.clone();
        let branch = self.branch;
        let incomplete = self.incomplete;
        let commits = self.commits;
        let history = self.history.clone();
        snapshot.defer(move |archive| {
            let save = || -> Result<String> {
                Record {
                    target: target.clone(),
                    approval: approval.clone(),
                    codex,
                    branch,
                    incomplete,
                    commits,
                    history_bytes: history.len(),
                    baseline: baseline.clone(),
                    created: now()?,
                }
                .save(&config, &mut history.as_ref().chain(archive))
            };
            let id = save().map_err(|e| Error::Failed(format!("saving changes: {e}")))?;
            receipt
                .set(id)
                .map_err(|_| Error::Failed("duplicate export".into()))
        })
    }

    /// Branches use the filtered input policy but retain the original VM app
    /// approval (not a native profile) through diff and final confirmation.
    pub fn save_branch(
        config: PathBuf,
        target: PathBuf,
        snapshot: Snapshot,
        approval: Approval,
        branch: &DirWorkspace,
    ) -> Result<String> {
        let changes = snapshot.filtered_changes(branch)?;
        ensure!(!changes.is_empty(), "no file changes on this branch");
        let receipt = Self {
            branch: true,
            ..Self::default()
        };
        receipt
            .attach(config, target, snapshot, Some(approval), false)
            .export(&changes)?;
        receipt
            .id
            .get()
            .cloned()
            .context("missing branch change set")
    }

    pub fn report(&self) {
        if let Some(id) = self.id.get() {
            let mut err = io::stderr().lock();
            if self.incomplete {
                let _ = writeln!(
                    err,
                    "\ncapos: warning: session failed, saved changes may be incomplete"
                );
            }
            if self.commits > 0 {
                let _ = writeln!(
                    err,
                    "capos: {} Git commit(s) saved for review",
                    self.commits
                );
            }
            let id = display_id(id, err.is_terminal());
            let _ = writeln!(err, "\ncapos: saved change set {id}");
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub struct NativeReview {
    config: PathBuf,
    target: PathBuf,
    snapshot: Snapshot,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    tracking: Option<history::Tracking>,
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
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            tracking: None,
        })
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn track_commits(&mut self, work: &Path, bundle: &Path) {
        match history::Tracking::start(&self.target, work, bundle) {
            Ok(tracking) => {
                self.tracking = Some(tracking);
                eprintln!("capos: tracking linear Git commits for review");
            }
            Err(err) => eprintln!(
                "capos: file review only, cannot track commits: {}",
                review::shown_name(&err.to_string())
            ),
        }
    }

    pub fn save(self, approval: Option<Approval>, incomplete: bool) -> Result<()> {
        let changes = self.snapshot.codex_changes()?;
        let receipt = Receipt {
            incomplete,
            ..Receipt::default()
        };
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let receipt = if let Some(tracking) = self.tracking {
            match tracking.finish(&self.snapshot) {
                Ok((commits, history)) => Receipt {
                    commits,
                    history,
                    ..receipt
                },
                Err(err) => {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "capos: Git history omitted, retaining only final file edits: {}",
                        review::shown_name(&err.to_string())
                    );
                    receipt
                }
            }
        } else {
            receipt
        };
        if !changes.is_empty() || receipt.commits > 0 {
            receipt
                .attach(self.config, self.target, self.snapshot, approval, true)
                .export(&changes)?;
            let _ = writeln!(
                io::stderr().lock(),
                "\ncapos: from the project, run `capos diff latest` or `capos apply latest`"
            );
            receipt.report();
        }
        Ok(())
    }
}

pub enum Action {
    Diff,
    Apply,
    Commits,
    FilesOnly,
    Discard,
}

fn display_id(id: &str, short: bool) -> &str {
    if short { &id[..SHORT_ID_LEN] } else { id }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && valid_prefix(id)
}

fn valid_prefix(id: &str) -> bool {
    (SHORT_ID_LEN..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn open_set(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "invalid change set file");
    Ok(file)
}

fn verify(file: &mut File, id: &str) -> Result<()> {
    ensure!(
        file.metadata()?.len() <= HEADER_LIMIT + HISTORY_LIMIT as u64 + 256 * 1024 * 1024
            && digest(file)? == id,
        "damaged change set"
    );
    Ok(())
}

fn header(reader: &mut impl BufRead) -> Result<Record> {
    let mut header = Vec::new();
    reader.take(HEADER_LIMIT).read_until(b'\n', &mut header)?;
    ensure!(header.last() == Some(&b'\n'), "invalid change set header");
    let record: Record = serde_json::from_slice(&header)?;
    ensure!(
        record.history_bytes <= HISTORY_LIMIT
            && record.commits <= 64
            && (record.history_bytes == 0) == (record.commits == 0)
            && (record.commits == 0 || (record.codex && record.approval.is_some())),
        "invalid Git history header"
    );
    Ok(record)
}

// A second terminal can revoke or replace the approval while the
// reviewer reads the diff. Recheck after the last answer, before export.
pub(super) fn confirm_review(
    recheck: impl Fn() -> Result<()> + Send + Sync + 'static,
) -> Arc<dyn Approver> {
    Arc::new(move |pending: &Pending| {
        let decision = AskOnTerminal.decide(pending);
        if !matches!(decision, Decision::Reject(_))
            && let Err(e) = recheck()
        {
            return Decision::Reject(format!("rechecking authorization: {e}"));
        }
        decision
    })
}

pub fn run(config: Option<PathBuf>, id: String, action: Action) -> Result<ExitCode> {
    let latest = id == "latest" && !matches!(action, Action::Discard);
    if matches!(action, Action::Discard) {
        ensure!(
            valid_id(&id),
            "discard requires a full change set ID from capos list --full"
        );
    }
    ensure!(
        latest || valid_prefix(&id),
        "invalid change set ID, use at least {SHORT_ID_LEN} lowercase hex digits"
    );
    let config = profile::private_dir(config)?;
    let id = if latest {
        catalog::latest(&config, &std::env::current_dir()?.canonicalize()?)?
    } else if valid_id(&id) {
        id
    } else {
        catalog::resolve_prefix(&config, &id)?
    };
    let path = config.join(format!("changes-{id}"));
    let mut file = open_set(&path)?;
    file.try_lock().context("change set is busy")?;
    ensure!(
        file.metadata()?.ino() == path.symlink_metadata()?.ino(),
        "change set changed"
    );
    if matches!(action, Action::Discard) {
        fs::remove_file(path)?;
        return Ok(ExitCode::SUCCESS);
    }
    verify(&mut file, &id)?;
    let mut reader = BufReader::new(&file);
    let record = header(&mut reader)?;
    ensure!(
        !matches!(action, Action::Commits) || record.commits > 0,
        "no Git commits in this change set"
    );
    if record.incomplete {
        eprintln!("capos: warning: session failed, saved changes may be incomplete");
    }
    let grant = record.grant(&config)?;
    let snapshot = if record.codex || record.branch {
        Snapshot::capture_codex(grant, &record.target, None)?
    } else {
        Snapshot::capture(grant, &record.target)?
    };
    ensure!(
        record.baseline == snapshot.fingerprint(),
        "conflict: workspace changed since staging"
    );
    let mut series = vec![0; record.history_bytes];
    reader.read_exact(&mut series)?;
    let mut archive = tempfile::tempfile()?;
    io::copy(&mut reader, &mut archive)?;
    archive.rewind()?;
    let changes = Changes::read_complete(archive)?;
    eprintln!(
        "change set {} for {}",
        display_id(&id, io::stderr().is_terminal()),
        review::shown_name(&record.target.to_string_lossy())
    );
    if !series.is_empty() {
        if matches!(action, Action::FilesOnly) {
            ensure!(
                !changes.is_empty(),
                "no net file edits, use the complete history or discard by ID"
            );
            eprintln!(
                "capos: files only, applying will discard {} saved Git commit(s)",
                record.commits
            );
        } else {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                history::review_series(
                    &id, &config, &record, &snapshot, &changes, &series, &action,
                )?;
                if !matches!(action, Action::Diff) {
                    fs::remove_file(path)
                        .context("applied commits but could not remove the saved set")?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
            anyhow::bail!("Git history requires Apple Silicon macOS");
        }
    }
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
    let approve = confirm_review(move || record.grant(&config).map(drop));
    let workspace = Held::<dyn Workspace>::wrap(Arc::new(snapshot), approve, Outbox::default());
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
        review.save(None, false)?;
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
            branch: false,
            incomplete: false,
            commits: 0,
            history_bytes: 0,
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
