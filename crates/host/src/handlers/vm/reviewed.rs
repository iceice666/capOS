//! A one-shot offline grant. Only the held export can reach the live tree.
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::{Error, Mount, Outcome, Workspace, stage};
use crate::handlers::changes::{Change, Changes, Refusal};
use crate::handlers::fs::DirWorkspace;
use crate::handlers::hold::{Approver, Held, Outbox};

struct Snapshot {
    original: PathBuf,
    host: DirWorkspace,
    input: DirWorkspace,
    baseline: stage::Tree,
    _scratch: tempfile::TempDir,
}

/// Review against the VM input, then recheck the entire grant before
/// forwarding approved changes to the normal filesystem policy.
pub fn reviewed_workspace(path: &Path, approver: Arc<dyn Approver>) -> Outcome<Arc<dyn Workspace>> {
    let host = DirWorkspace::open(path).map_err(failed)?;
    reviewed_grant(host, path, approver)
}

/// Keep the project handle selected by the profile through review and apply.
pub fn reviewed_grant(
    host: DirWorkspace,
    path: &Path,
    approver: Arc<dyn Approver>,
) -> Outcome<Arc<dyn Workspace>> {
    let scratch = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .map_err(failed)?;
    if scratch
        .path()
        .canonicalize()
        .map_err(failed)?
        .starts_with(path.canonicalize().map_err(failed)?)
    {
        return Err(Error::Denied(
            "the reviewed workspace contains the staging directory".into(),
        ));
    }
    let root = scratch.path().join("input");
    let baseline = stage::inspect(&host.mount()?.dir, Some(&root)).map_err(failed)?;
    let input = DirWorkspace::open(&root).map_err(failed)?;
    let snapshot: Arc<dyn Workspace> = Arc::new(Snapshot {
        original: path.to_owned(),
        host,
        input,
        baseline,
        _scratch: scratch,
    });
    Ok(Held::wrap(snapshot, approver, Outbox::default()))
}

fn failed(error: io::Error) -> Error {
    Error::Failed(format!("workspace snapshot: {error}"))
}

impl Workspace for Snapshot {
    fn describe(&self) -> String {
        self.host.describe()
    }
    fn list(&self, path: &str) -> Outcome<Vec<String>> {
        self.input.list(path)
    }
    fn read(&self, path: &str) -> Outcome<Vec<u8>> {
        self.input.read(path)
    }
    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>> {
        self.input.read_for_review(path, limit)
    }
    fn write(&self, _: &str, _: &[u8]) -> Outcome<()> {
        Err(Error::Denied("only reviewed exports can write".into()))
    }
    fn subdir(&self, _: &str) -> Outcome<Arc<dyn Workspace>> {
        Err(Error::Denied(
            "review applies to the entire workspace".into(),
        ))
    }
    fn mount(&self) -> Outcome<Mount> {
        self.input.mount()
    }
    fn sensitive(&self, path: &str) -> Option<String> {
        self.host.sensitive(path)
    }
    fn review_note(&self, change: &Change) -> Option<String> {
        match (self.baseline.get(Path::new(change.path()))?, change) {
            (stage::Node::Directory(..), Change::Dir { .. }) => None,
            (stage::Node::Directory(..), _) => {
                Some("directory and its contents will be removed".into())
            }
            (stage::Node::Link(target), _) => Some(format!(
                "link to {}",
                crate::handlers::review::shown_name(&target.to_string_lossy())
            )),
            (stage::Node::File(mode, _), Change::File { executable, .. }) => {
                let was = mode & 0o111 != 0;
                (was != *executable).then(|| {
                    if was {
                        "executable bit removed"
                    } else {
                        "executable bit added"
                    }
                    .into()
                })
            }
            (stage::Node::File(..), Change::Dir { .. }) => {
                Some("file replaced by directory".into())
            }
            _ => None,
        }
    }
    fn export(&self, changes: &Changes) -> Outcome<Vec<Refusal>> {
        // Reopen only to check identity. Writes always use the original handle.
        let current = std::fs::metadata(&self.original).map_err(failed)?;
        let root = stage::Node::Directory(current.dev(), current.ino(), current.mode());
        if self.baseline.get(Path::new("")) != Some(&root)
            || stage::inspect(&self.host.mount()?.dir, None).map_err(failed)? != self.baseline
        {
            return Err(Error::Rejected(
                "conflict: workspace changed since staging".into(),
            ));
        }
        self.host.export(changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::changes::testing::Packed;
    use crate::handlers::hold::{Decision, Pending};
    use std::fs;

    #[test]
    fn review_uses_staged_content_and_rechecks_after_approval() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data");
        fs::write(&file, "original\n").unwrap();
        let path = file.clone();
        let ws = reviewed_workspace(
            dir.path(),
            Arc::new(move |pending: &Pending| {
                assert!(pending.review.contains("-original"));
                fs::write(&path, "host edit\n").unwrap();
                Decision::Allow
            }),
        )
        .unwrap();
        let changes = Packed::new()
            .file("new", "new")
            .file("data", "guest\n")
            .changes();
        assert!(matches!(ws.export(&changes), Err(Error::Rejected(_))));
        assert_eq!(fs::read_to_string(file).unwrap(), "host edit\n");
        assert!(!dir.path().join("new").exists());
    }

    #[test]
    fn directory_replacement_cannot_remove_a_new_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let ws = reviewed_workspace(dir.path(), Arc::new(|_: &Pending| Decision::Allow)).unwrap();
        fs::write(sub.join("late"), "host").unwrap();
        let changes = Packed::new()
            .fresh_dir("sub")
            .file("sub/other", "guest")
            .changes();
        assert!(ws.export(&changes).is_err());
        assert!(sub.join("late").exists());
        assert!(!sub.join("other").exists());
    }
}
