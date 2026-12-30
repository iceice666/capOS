//! Save linear, reviewed edits alongside the final workspace archive. Never
//! import an object database, configuration or refs from the scratch copy.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use capos::handlers::changes::{Change, Changes};
use capos::handlers::hold::{Approver, AskOnTerminal, Decision, Pending};
use capos::handlers::vm::Snapshot;
use capos::handlers::{Workspace, review};
use serde::{Deserialize, Serialize};

use super::{Action, HISTORY_LIMIT, Profile, Record};
use crate::codex::export;

pub(crate) mod replay;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct History {
    pub base: replay::Base,
    pub commits: Vec<Commit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Commit {
    pub author: String,
    pub email: String,
    pub date: String,
    pub message: String,
    pub edits: Vec<Edit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Edit {
    pub path: String,
    pub before: Option<Blob>,
    pub after: Option<Blob>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Blob {
    pub executable: bool,
    #[serde(with = "bytes")]
    pub data: Vec<u8>,
}

mod bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(data))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(<&str>::deserialize(deserializer)?)
            .map_err(de::Error::custom)
    }
}

pub(super) struct Tracking {
    base: replay::Base,
    work: PathBuf,
    bundle: PathBuf,
    start: String,
}

impl Tracking {
    pub(super) fn start(project: &Path, work: &Path, bundle: &Path) -> Result<Self> {
        Ok(Self {
            base: replay::base(project, bundle)?,
            work: work.to_owned(),
            bundle: bundle.to_owned(),
            start: export::head(work, bundle)?,
        })
    }

    pub(super) fn finish(self, snapshot: &Snapshot) -> Result<(usize, Arc<[u8]>)> {
        let commits = export::commits(&self.work, &self.bundle, &self.start)?;
        if commits.is_empty() {
            return Ok((0, Arc::default()));
        }
        let history = History {
            base: self.base,
            commits,
        };
        history.validate(snapshot)?;
        let data = serde_json::to_vec(&history)?;
        ensure!(data.len() <= HISTORY_LIMIT, "commit series too large");
        Ok((history.commits.len(), data.into()))
    }
}

fn validate_identity(commit: &Commit) -> Result<()> {
    for value in [&commit.author, &commit.email] {
        ensure!(
            !value.trim().is_empty()
                && value.len() <= 1024
                && !value.contains(['<', '>'])
                && review::shown_name(value) == *value,
            "invalid commit author"
        );
    }
    let (time, zone) = commit.date.split_once(' ').context("missing author date")?;
    ensure!(
        !time.is_empty()
            && time.bytes().all(|b| b.is_ascii_digit())
            && time.len() <= 19
            && zone.len() == 5
            && zone.starts_with(['+', '-'])
            && zone[1..].bytes().all(|b| b.is_ascii_digit()),
        "invalid author date"
    );
    ensure!(
        commit.message.len() <= 64 * 1024 && !commit.message.contains('\0'),
        "invalid commit message"
    );
    Ok(())
}

impl History {
    fn validate(&self, snapshot: &Snapshot) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.commits.len()),
            "invalid commit count"
        );
        let mut paths = BTreeSet::new();
        let mut spellings = BTreeMap::new();
        let mut versions = BTreeMap::new();
        let mut count = 0;
        let mut bytes = 0;
        for commit in &self.commits {
            validate_identity(commit)?;
            let mut touched = BTreeSet::new();
            for edit in &commit.edits {
                count += 1;
                for blob in edit.before.iter().chain(&edit.after) {
                    bytes += blob.data.len();
                }
                ensure!(
                    count <= 512 && bytes <= 16 * 1024 * 1024,
                    "commit series too large"
                );
                let name = edit.path.as_str();
                ensure!(
                    name.len() <= 4096
                        && !name.contains('\\')
                        && review::shown_name(name) == name
                        && name.split('/').all(|part| !matches!(part, "" | "." | "..")
                            && !part.eq_ignore_ascii_case(".git")),
                    "invalid commit path"
                );
                ensure!(
                    touched.insert(name) && edit.before != edit.after,
                    "invalid or duplicate edit"
                );
                for ancestor in Path::new(name)
                    .ancestors()
                    .filter(|a| !a.as_os_str().is_empty())
                {
                    let part = ancestor.to_str().context("non-UTF8 path")?;
                    ensure!(
                        spellings
                            .insert(part.to_lowercase(), part)
                            .is_none_or(|prev| prev == part),
                        "ambiguous path spelling"
                    );
                    paths.insert(part.to_owned());
                }
                match versions.insert(name, &edit.after) {
                    Some(prev) => ensure!(prev == &edit.before, "inconsistent commit chain"),
                    None => snapshot.check_commit_input(
                        name,
                        edit.before
                            .as_ref()
                            .map(|b| (b.data.as_slice(), b.executable)),
                    )?,
                }
            }
        }
        for edit in self.commits.iter().flat_map(|c| &c.edits) {
            if let Some(blob) = &edit.after {
                snapshot.check_commit_file(&edit.path, &blob.data, &paths)?;
            }
        }
        Ok(())
    }
}

impl History {
    fn preview(&self, snapshot: &Snapshot, changes: &Changes) -> Result<String> {
        let mut text = format!(
            "Replay {} Git commit(s) on {} at {}\n",
            self.commits.len(),
            review::shown_name(&self.base.branch),
            review::shown_name(&self.base.head)
        );
        let mut first = BTreeMap::new();
        let mut last = BTreeMap::new();
        for (i, commit) in self.commits.iter().enumerate() {
            writeln!(
                text,
                "\ncommit {}/{} by {} <{}> ({})",
                i + 1,
                self.commits.len(),
                commit.author,
                commit.email,
                commit.date
            )?;
            for line in review::shown(&commit.message).lines() {
                writeln!(text, "    {line}")?;
            }
            for edit in &commit.edits {
                first.entry(edit.path.as_str()).or_insert(&edit.before);
                last.insert(edit.path.as_str(), &edit.after);
                if let Some(why) = snapshot.sensitive(&edit.path) {
                    writeln!(text, "  needs attention: {}", review::shown_name(&why))?;
                }
                let mode = |blob: &Option<Blob>| match blob {
                    None => "absent",
                    Some(b) if b.executable => "100755",
                    Some(_) => "100644",
                };
                writeln!(
                    text,
                    "  {} -> {}  {}",
                    mode(&edit.before),
                    mode(&edit.after),
                    edit.path
                )?;
                let before = edit.before.as_ref().map(|b| b.data.as_slice());
                let after = edit.after.as_ref().map_or(&[][..], |b| b.data.as_slice());
                text.push_str(&review::commit_diff(&edit.path, before, after));
            }
        }
        // The archive contains the net edits. A missing path has the same
        // worktree bytes as the baseline, even if a commit changed them.
        let mut unstaged = BTreeSet::new();
        changes.replay(|change, content| {
            let name = change.path();
            let matches = match (last.remove(name), change) {
                (
                    Some(Some(blob)),
                    Change::File {
                        executable, size, ..
                    },
                ) if *executable == blob.executable && *size == blob.data.len() as u64 => {
                    let mut buf = Vec::new();
                    content.read_to_end(&mut buf)?;
                    blob.data == buf
                }
                (Some(None), Change::Remove { .. }) => true,
                _ => false,
            };
            if !matches {
                unstaged.insert(name.to_owned());
            }
            Ok(())
        })?;
        for (path, version) in last {
            if first[path] != version {
                unstaged.insert(path.to_owned());
            }
        }
        if !unstaged.is_empty() {
            writeln!(text, "\nUncommitted after replay:")?;
            for path in unstaged {
                writeln!(text, "  {}", review::shown_name(&path))?;
            }
        }
        writeln!(text, "\nFinal workspace changes since session start:")?;
        text.push_str(&review::of_export(snapshot, changes).text);
        Ok(text)
    }
}

fn recovery(id: &str, has_files: bool) -> String {
    let mut help = String::from(
        "Check `git status` and `git diff --cached` on the host.\n\
         If only staging blocks replay, save staged work before unstaging. Keep HEAD and the working tree unchanged.\n\
         If the snapshot already included conflicting edits, save your work and start a new session from a clean tree.",
    );
    if has_files {
        help.push_str(&format!(
            "\nTo review final file changes only, run `capos apply {id} --files-only`. Completing it discards the saved commits."
        ));
    } else {
        help.push_str("\nThere are no net file changes to apply separately.");
    }
    help
}

pub(super) fn review_series(
    id: &str,
    config: &Path,
    record: &Record,
    snapshot: &Snapshot,
    changes: &Changes,
    bytes: &[u8],
    action: &Action,
) -> Result<()> {
    let app = record
        .approval
        .as_ref()
        .context("missing history approval")?;
    let (profile, approved) =
        Profile::load(Some(config.to_owned()), app.project.clone())?.codex(&app.name, None)?;
    ensure!(
        approved.token == app.token && profile.export_commits && profile.review,
        "commit export is not approved"
    );
    let tools = profile.tools.context("missing approved Git tools")?;
    let history: History = serde_json::from_slice(bytes).context("invalid Git history")?;
    ensure!(
        history.commits.len() == record.commits,
        "commit count mismatch"
    );
    history.validate(snapshot)?;
    let text = history.preview(snapshot, changes)?;
    let recovery = recovery(id, !changes.is_empty());
    if matches!(action, Action::Diff) {
        if let Err(err) = replay::preflight(&record.target, &tools.bundle, &history) {
            println!("Warning: {}\n{recovery}\n", review::shown(&err.to_string()));
        }
        println!("{}", review::shown(&text));
        return Ok(());
    }
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "apply requires a terminal on stdin and stderr"
    );
    let pending = Pending {
        capability: snapshot.describe(),
        operation: "apply",
        detail: if changes.is_empty() {
            format!("{} commits with no net file changes", record.commits)
        } else {
            format!(
                "{} commits and final file changes (use --files-only to skip commits)",
                record.commits
            )
        },
        review: text,
        parts: Vec::new(),
        attention: Vec::new(),
    };
    ensure!(
        matches!(AskOnTerminal.decide(&pending), Decision::Allow),
        "not approved on the terminal"
    );
    record.grant(config)?;
    replay::apply(&record.target, &tools.bundle, &history, &recovery, || {
        record.grant(config)?;
        let refused = snapshot.export(changes)?;
        ensure!(
            refused.is_empty(),
            "file export incomplete, some files may already have changed: {}",
            review::shown_name(&refused[0].to_string())
        );
        Ok(())
    })?;
    eprintln!("capos: applied {} Git commit(s)", record.commits);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_offers_files_only_for_net_changes_and_names_the_reviewed_set() {
        let help = recovery("saved-id", true);
        assert!(help.contains("capos apply saved-id --files-only"));
        assert!(help.contains("discards the saved commits"));
        assert!(!recovery("saved-id", false).contains("--files-only"));
    }
}
