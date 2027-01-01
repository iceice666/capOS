//! Only the immutable exports shown in this prompt may be removed.
use super::catalog::Entry;
use super::*;

fn preview(config: &Path, time: u64, out: &mut dyn Write) -> Result<Vec<Entry>> {
    writeln!(
        out,
        "Expired change sets across all projects in {}",
        review::shown_name(&config.to_string_lossy())
    )?;
    let entries = catalog::scan(config, |id, error| {
        writeln!(out, "warning: keeping {id} ({error})")?;
        Ok(())
    })?;
    let mut candidates = Vec::new();
    let mut bytes = 0u64;
    for entry in entries {
        if entry.metadata.nlink() != 1 {
            writeln!(out, "warning: keeping {} (hard link)", entry.id)?;
            continue;
        }
        match entry.record.age_at(time) {
            Age::Active(_) => continue,
            Age::Future => writeln!(out, "keeping {}", entry.line(time, false))?,
            Age::Expired => {
                writeln!(out, "{}", entry.line(time, false))?;
                bytes += entry.metadata.len();
                candidates.push(entry);
            }
        }
    }
    writeln!(
        out,
        "{} candidate{}, {bytes} logical bytes",
        candidates.len(),
        if candidates.len() == 1 { "" } else { "s" }
    )?;
    Ok(candidates)
}

fn check_identity(entry: &Entry, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file()
            && metadata.dev() == entry.metadata.dev()
            && metadata.ino() == entry.metadata.ino(),
        "change set replaced"
    );
    ensure!(metadata.nlink() == 1, "hard link");
    Ok(())
}

fn recheck(path: &Path, entry: &Entry, time: u64) -> Result<File> {
    let mut file = open_set(path)?;
    file.try_lock().context("change set is busy")?;
    check_identity(entry, &file.metadata()?)?;
    let record = catalog::verified_record(&mut file, &entry.id)?;
    ensure!(record.age_at(time) == Age::Expired, "no longer expired");
    // The lock protects the opened inode. Check the name again after hashing.
    check_identity(entry, &path.symlink_metadata()?)?;
    Ok(file)
}

fn remove(
    config: &Path,
    candidates: Vec<Entry>,
    time: u64,
    out: &mut dyn Write,
) -> Result<ExitCode> {
    let mut complete = true;
    let still_private = profile::private_dir(Some(config.to_owned()))
        .as_deref()
        .ok()
        == Some(config);
    for entry in candidates {
        let id = &entry.id;
        if !still_private {
            writeln!(
                out,
                "skipped {id}: private directory changed or inaccessible"
            )?;
            complete = false;
            continue;
        }
        let path = config.join(format!("changes-{id}"));
        let _lock = match recheck(&path, &entry, time) {
            Ok(file) => file,
            Err(error) => {
                writeln!(out, "skipped {id}: {error}")?;
                complete = false;
                continue;
            }
        };
        match fs::remove_file(path) {
            Ok(()) => writeln!(out, "removed {id}")?,
            Err(error) => {
                writeln!(out, "failed {id}: {error}")?;
                complete = false;
            }
        }
    }
    Ok(if complete {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(3)
    })
}

pub fn prune(config: Option<PathBuf>, confirm: bool) -> Result<ExitCode> {
    let config = profile::private_dir(config)?;
    if !confirm {
        preview(&config, now()?, &mut io::stdout().lock())?;
        return Ok(ExitCode::SUCCESS);
    }

    // Show the entire selection on the same terminal as the question, even
    // if stdout is redirected. An empty selection needs no interaction.
    let mut out = io::stderr().lock();
    let candidates = preview(&config, now()?, &mut out)?;
    if candidates.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    ensure!(
        io::stdin().is_terminal() && out.is_terminal(),
        "prune --confirm requires a terminal on stdin and stderr"
    );
    ask(&mut io::stdin().lock(), &mut out)?;
    remove(&config, candidates, now()?, &mut out)
}

fn ask(input: &mut dyn BufRead, out: &mut dyn Write) -> Result<()> {
    write!(
        out,
        "Delete these change sets and any saved Git history? [y/N] "
    )?;
    out.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    ensure!(
        answer.ends_with('\n')
            && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        "prune cancelled"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn save(config: &Path, created: u64) -> Result<PathBuf> {
        let record = Record {
            target: "/moved".into(),
            approval: None,
            codex: false,
            branch: false,
            incomplete: false,
            commits: 0,
            history_bytes: 0,
            baseline: String::new(),
            created,
        };
        let id = record.save(config, &mut &b"private changes"[..])?;
        Ok(config.join(format!("changes-{id}")))
    }

    #[test]
    fn only_sets_already_24_hours_old_at_preview_can_be_removed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().canonicalize()?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700))?;
        let at = TTL + 1;
        let paths = [save(&config, 1)?, save(&config, 2)?, save(&config, at + 1)?];
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let mut out = Vec::new();
        let candidates = preview(&config, at, &mut out)?;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].record.created, 1);
        assert!(String::from_utf8(out)?.contains("created in the future"));
        assert_eq!(before, paths.each_ref().map(|path| fs::read(path).unwrap()));

        assert_eq!(
            remove(&config, candidates, at + 1, &mut io::sink())?,
            ExitCode::SUCCESS
        );
        assert!(!paths[0].exists());
        assert_eq!(fs::read(&paths[1])?, before[1]);
        assert_eq!(fs::read(&paths[2])?, before[2]);

        // A clock correction between the prompt and removal can revoke eligibility.
        let candidates = preview(&config, at + 1, &mut io::sink())?;
        assert_eq!(
            remove(&config, candidates, at, &mut io::sink())?,
            ExitCode::from(3)
        );
        assert!(paths[1].exists());
        Ok(())
    }

    #[test]
    fn revalidation_keeps_changed_files_and_continues_after_skips() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().canonicalize()?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700))?;
        let good = save(&config, 1)?;
        let busy = save(&config, 2)?;
        let changed = save(&config, 3)?;
        let replaced = save(&config, 4)?;
        let linked = save(&config, 5)?;
        let missing = save(&config, 6)?;
        let at = 2 * TTL;
        let candidates = preview(&config, at, &mut io::sink())?;
        let file = File::open(&busy)?;
        file.try_lock()?;
        fs::write(&changed, "tampered")?;
        let copy = config.join("copy");
        fs::copy(&replaced, &copy)?;
        fs::rename(copy, &replaced)?;
        fs::hard_link(&linked, config.join("alias"))?;
        fs::remove_file(missing)?;

        let mut out = Vec::new();
        assert_eq!(
            remove(&config, candidates, at, &mut out)?,
            ExitCode::from(3)
        );
        let log = String::from_utf8(out)?;
        assert_eq!(log.matches("skipped ").count(), 5, "{log}");
        for reason in ["busy", "damaged", "replaced", "hard link"] {
            assert!(log.contains(reason), "{log}");
        }
        assert!(!good.exists());
        for kept in [busy, changed, replaced, linked] {
            assert!(kept.exists());
        }
        Ok(())
    }

    #[test]
    fn unlink_failure_reports_the_id_and_keeps_the_set() -> Result<()> {
        // Root can unlink even in a read-only directory.
        // SAFETY: geteuid takes no arguments.
        if unsafe { libc::geteuid() } == 0 {
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().canonicalize()?;
        let path = save(&config, 1)?;
        let candidates = preview(&config, TTL + 1, &mut io::sink())?;
        let id = candidates[0].id.clone();
        let mut out = Vec::new();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o500))?;
        let result = remove(&config, candidates, TTL + 1, &mut out);
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700))?;
        assert_eq!(result?, ExitCode::from(3));
        assert!(String::from_utf8(out)?.contains(&format!("failed {id}:")));
        assert!(path.exists());
        Ok(())
    }

    #[test]
    fn confirmation_needs_a_complete_affirmative_line() {
        for answer in ["", "\n", "n\n", "yes", "yes please\n"] {
            assert!(ask(&mut answer.as_bytes(), &mut io::sink()).is_err());
        }
        for answer in ["y\n", "YES\n"] {
            assert!(ask(&mut answer.as_bytes(), &mut io::sink()).is_ok());
        }
    }
}
