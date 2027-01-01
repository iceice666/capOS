//! A write-only output grant. No guest path is used to open a host file.
use std::collections::BTreeSet;
use std::fs::File;
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};

use crate::handlers::changes::{Change, Changes, hides};

pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

pub struct ArtifactGrant {
    paths: BTreeSet<String>,
    complete: OnceLock<Changes>,
}

impl ArtifactGrant {
    pub fn new(paths: &[String]) -> Result<Self> {
        ensure!((1..=64).contains(&paths.len()), "expected 1–64 artifacts");
        let mut wanted = BTreeSet::new();
        for path in paths {
            ensure!(
                path.len() <= 512
                    && !path.chars().any(hides)
                    && path.split('/').all(|part| !matches!(part, "" | "." | "..")),
                "expected a plain relative artifact path"
            );
            ensure!(wanted.insert(path.clone()), "duplicate artifact path");
        }
        for path in &wanted {
            ensure!(
                !path
                    .match_indices('/')
                    .any(|(i, _)| wanted.contains(&path[..i])),
                "artifact cannot also be a directory"
            );
        }
        Ok(Self {
            paths: wanted,
            complete: OnceLock::new(),
        })
    }

    pub(super) fn receive(&self, archive: File) -> Result<()> {
        let changes = Changes::read_complete(archive)?;
        let mut remaining = self.paths.clone();
        let mut budget = MAX_BYTES;
        for change in changes.list() {
            match change {
                Change::File { path, size, .. } if remaining.remove(path) => {
                    budget = budget
                        .checked_sub(*size)
                        .context("artifacts exceed 64 MiB")?;
                }
                Change::Dir {
                    path,
                    replaces: false,
                } if self.paths.iter().any(|p| {
                    p.strip_prefix(path)
                        .is_some_and(|tail| tail.starts_with('/'))
                }) => {}
                _ => anyhow::bail!(
                    "unexpected artifact entry (only requested regular files allowed)"
                ),
            }
        }
        ensure!(remaining.is_empty(), "missing requested artifacts");
        ensure!(
            self.complete.set(changes).is_ok(),
            "duplicate artifact export"
        );
        Ok(())
    }

    pub fn collected(&self) -> Result<&Changes> {
        self.complete
            .get()
            .context("missing complete artifact export")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::changes::testing::Packed;

    #[test]
    fn artifact_paths_are_exact_and_cannot_overlap() {
        for path in ["", "/out", "../a", "a/../b", "a/./b", "a//b", "a/", "a\nb"] {
            assert!(ArtifactGrant::new(&[path.into()]).is_err());
        }
        for other in ["a", "a/b"] {
            assert!(ArtifactGrant::new(&["a".into(), other.into()]).is_err());
        }
        assert!(ArtifactGrant::new(&(0..65).map(|i| i.to_string()).collect::<Vec<_>>()).is_err());
    }

    #[test]
    fn artifact_batch_rejects_malformed_or_interrupted_exports_in_full() {
        let grant = ArtifactGrant::new(&["ok".into(), "out".into()]).unwrap();
        let start = || Packed::new().file("ok", "report");
        let short = start().file("out", "bytes").archive();
        short
            .set_len(short.metadata().unwrap().len() - 512)
            .unwrap();
        for archive in [
            short,
            start().archive(),
            start().link("out", "ok").archive(),
            start().removed("out").archive(),
            start().device("out").archive(),
            start().file("../out", "bad").archive(),
            start()
                .file("out", "good")
                .file("out", "duplicate")
                .archive(),
            start().file("out", "good").file("other", "extra").archive(),
        ] {
            assert!(grant.receive(archive).is_err());
            assert!(grant.collected().is_err());
        }
        grant
            .receive(start().file("out", "complete").archive())
            .unwrap();
        assert_eq!(grant.collected().unwrap().list().len(), 2);
    }
}
