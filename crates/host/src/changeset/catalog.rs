//! Discover immutable exports in the private directory. Selection grants no
//! access to a workspace. The chosen ID still goes through the locked review.
use super::*;

pub(super) struct Entry {
    pub(super) id: String,
    pub(super) record: Record,
    pub(super) metadata: fs::Metadata,
    modified: SystemTime,
}

impl Entry {
    fn scope(&self) -> &Path {
        match &self.record.approval {
            Some(app) => &app.project,
            None => &self.record.target,
        }
    }

    fn saved(&self) -> (u64, SystemTime) {
        // Older headers have only second precision.
        (self.record.created, self.modified)
    }

    pub(super) fn line(&self, time: u64, short: bool) -> String {
        let record = &self.record;
        let status = match record.age_at(time) {
            Age::Future => "warning: created in the future".to_owned(),
            Age::Expired => "expired".to_owned(),
            Age::Active(left) => format!(
                "expires in {}h {:02}m {:02}s",
                left / 3600,
                left / 60 % 60,
                left % 60
            ),
        };
        let warning = if record.incomplete {
            "incomplete | "
        } else {
            ""
        };
        let target = review::shown_name(&record.target.to_string_lossy());
        let commits = match record.commits {
            1 => "1 commit".to_owned(),
            n => format!("{n} commits"),
        };
        let deadline = record
            .created
            .checked_add(TTL)
            .and_then(|t| i64::try_from(t).ok())
            .and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok())
            .map(|t| {
                format!(
                    "{} {:02}:{:02}:{:02} UTC",
                    t.date(),
                    t.hour(),
                    t.minute(),
                    t.second()
                )
            })
            .unwrap_or_else(|| "out of range".to_owned());
        format!(
            "{}  {warning}{commits} | {} bytes | {status} ({deadline})  {target}",
            display_id(&self.id, short),
            self.metadata.len()
        )
    }
}

pub(super) fn verified_record(file: &mut File, id: &str) -> Result<Record> {
    verify(file, id)?;
    // JSON errors can quote private fields. Only report the outer context.
    header(&mut BufReader::new(file)).context("invalid change set header")
}

fn inspect(path: &Path, id: &str) -> Result<Entry> {
    let mut file = open_set(path)?;
    let metadata = file.metadata()?;
    let record = verified_record(&mut file, id)?;
    Ok(Entry {
        id: id.to_owned(),
        record,
        modified: metadata.modified()?,
        metadata,
    })
}

fn set_id(name: &std::ffi::OsStr) -> Option<&str> {
    name.to_str()?
        .strip_prefix("changes-")
        .filter(|id| valid_id(id))
}

// Count even damaged or linked candidates. Only open and verify the selected
// full ID through the normal locked review path.
pub(super) fn resolve_prefix(config: &Path, prefix: &str) -> Result<String> {
    let mut found = None;
    for entry in fs::read_dir(config)? {
        let name = entry?.file_name();
        if let Some(id) = set_id(&name).filter(|id| id.starts_with(prefix)) {
            ensure!(
                found.is_none(),
                "ambiguous change set ID, use a longer ID from capos list --full"
            );
            found = Some(id.to_owned());
        }
    }
    found.context("no matching change set, run capos list")
}

pub(super) fn scan(
    config: &Path,
    mut unreadable: impl FnMut(&str, &anyhow::Error) -> Result<()>,
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for dirent in fs::read_dir(config)? {
        let dirent = dirent?;
        let name = dirent.file_name();
        let Some(id) = set_id(&name) else {
            continue;
        };
        match inspect(&dirent.path(), id) {
            Ok(entry) => entries.push(entry),
            Err(error) => unreadable(id, &error)?,
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.saved()));
    Ok(entries)
}

pub fn list(config: Option<PathBuf>, full: bool) -> Result<ExitCode> {
    let config = profile::private_dir(config)?;
    let mut damaged = false;
    let entries = scan(&config, |id, error| {
        println!("{id}  damaged or unreadable: {error}");
        damaged = true;
        Ok(())
    })?;
    if entries.is_empty() && !damaged {
        eprintln!("No saved change sets.");
    }
    let time = now()?;
    let mut prefixes = std::collections::HashSet::new();
    let short = !full
        && io::stdout().is_terminal()
        && !damaged
        && entries
            .iter()
            .all(|e| prefixes.insert(&e.id[..SHORT_ID_LEN]));
    for entry in entries {
        println!("{}", entry.line(time, short));
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn latest(config: &Path, current: &Path) -> Result<String> {
    // A broken header may belong to the newest set. Never silently substitute
    // an older set, even when its workspace still matches.
    let entries = scan(config, |id, _| {
        anyhow::bail!("damaged or unreadable change set {id}; run capos list and specify an ID")
    })?;
    let missing = "no change sets for the current project or workspace; run capos list";
    // A nested repository or capOS project is its own scope even when it
    // has no saved sets. Never fall back to a parent after a conflict.
    for root in current.ancestors() {
        let mut matches = entries.iter().filter(|e| e.scope() == root);
        if let Some(first) = matches.next() {
            ensure!(
                matches
                    .next()
                    .is_none_or(|other| other.saved() != first.saved()),
                "ambiguous latest change set; run capos list and specify an ID"
            );
            return Ok(first.id.clone());
        }
        for marker in ["capos.toml", ".git"] {
            match root.join(marker).symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
                Ok(_) => anyhow::bail!(missing),
            }
        }
    }
    anyhow::bail!(missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn example(root: &Path, created: u64) -> Record {
        Record {
            target: root.to_owned(),
            approval: None,
            codex: true,
            branch: false,
            incomplete: false,
            commits: 0,
            history_bytes: 0,
            baseline: String::new(),
            created,
        }
    }

    #[test]
    fn latest_respects_nested_project_boundaries_and_profile_workspaces() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path();
        let root = config.join("repo");
        let sub = root.join("src");
        let nested = sub.join("nested");
        fs::create_dir_all(&nested)?;
        fs::create_dir(nested.join(".git"))?;
        fs::write(root.join("capos.toml"), "")?;
        let older = example(&root, 1).save(config, &mut io::empty())?;
        example(&config.join("repo2"), 99).save(config, &mut io::empty())?;
        assert_eq!(latest(config, &sub)?, older);
        assert!(latest(config, &nested).is_err());
        assert!(latest(config, config).is_err());

        let mut profile = example(&sub, 2);
        profile.approval = Some(Approval {
            project: root.clone(),
            name: "edit".into(),
            token: "private".into(),
        });
        let newer = profile.save(config, &mut io::empty())?;
        assert_eq!(latest(config, &root)?, newer);
        assert_eq!(latest(config, &sub)?, newer);
        let direct = example(&sub, 1).save(config, &mut io::empty())?;
        assert_eq!(latest(config, &sub)?, direct);
        assert_eq!(latest(config, &root)?, newer);
        Ok(())
    }

    #[test]
    fn damaged_or_linked_sets_cannot_redirect_latest_to_an_older_export() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path();
        let project = config.join("project");
        let older = example(&project, 1).save(config, &mut io::empty())?;
        let newer = example(&project, 2).save(config, &mut io::empty())?;
        let path = config.join(format!("changes-{newer}"));
        fs::write(&path, "broken")?;
        fs::write(config.join("changes-bad-name"), "unrelated")?;
        assert!(latest(config, &project).is_err());
        let mut unreadable = Vec::new();
        let intact = scan(config, |id, _| {
            unreadable.push(id.to_owned());
            Ok(())
        })?;
        assert_eq!(unreadable, [newer]);
        assert_eq!(intact.len(), 1);
        assert_eq!(intact[0].id, older);
        fs::remove_file(&path)?;
        symlink(config.join(format!("changes-{older}")), &path)?;
        assert!(latest(config, &project).is_err());
        Ok(())
    }

    #[test]
    fn prefix_lookup_counts_damaged_candidates_and_never_guesses() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path();
        assert!(resolve_prefix(config, "abcdef012345").is_err());
        let id = example(config, 1).save(config, &mut io::empty())?;
        let short = display_id(&id, true);
        assert_eq!(short.len(), SHORT_ID_LEN);
        assert!(!valid_prefix(&short[1..]));
        assert!(!valid_prefix("../catalog.toml"));
        assert!(!valid_prefix(&"A".repeat(12)));
        assert_eq!(resolve_prefix(config, short)?, id);
        let other = format!(
            "{short}{}",
            if id.as_bytes()[SHORT_ID_LEN] == b'0' {
                "1"
            } else {
                "0"
            }
        );
        fs::write(config.join(format!("changes-{other:0<64}")), "broken")?;
        let error = resolve_prefix(config, short).unwrap_err();
        assert!(error.to_string().contains("ambiguous"));
        assert_eq!(resolve_prefix(config, &id[..SHORT_ID_LEN + 1])?, id);
        Ok(())
    }

    #[test]
    fn listing_preserves_old_headers_and_marks_incomplete_and_expired_exports() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut old = &br#"{"target":"/old","approval":null,"baseline":"hash","created":1}
"#[..];
        let record = header(&mut old)?;
        assert!(!record.incomplete);
        assert!(!record.codex);
        record.save(tmp.path(), &mut io::empty())?;
        let mut pending = example(Path::new("/new\nfile"), 1 + TTL);
        pending.incomplete = true;
        pending.approval = Some(Approval {
            project: pending.target.clone(),
            name: "edit".into(),
            token: "private".into(),
        });
        let id = pending.save(tmp.path(), &mut io::empty())?;
        let entries = scan(tmp.path(), |_, _| {
            anyhow::bail!("unexpected unreadable set")
        })?;
        let line = entries[0].line(1 + TTL, false);
        assert!(line.starts_with(&id));
        assert!(line.contains("incomplete"));
        assert!(line.contains("expires in 24h"));
        assert!(!line.contains("private") && !line.contains('\n'));
        assert!(entries[1].line(1 + TTL, false).contains("expired"));
        Ok(())
    }
}
