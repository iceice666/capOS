//! One private, replaceable slot per project/app. The target archive is
//! executable guest data. Never unpack it on the host or share a host target.
use super::*;
use capos::handlers::{HandlerSet, fs::Unreviewed};
use std::io::{self, Seek, SeekFrom};

pub(super) const MOUNT: &str = "capos-cache";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(3600);

// The snapshot key already checks every input byte. Give extracted files
// fresh timestamps because Darwin stages the sources anew on each boot.
// The archive is staged last. Its host mtime can be ahead of the guest
// clock, so use it as the lower bound without changing any source files.
const RESTORE: &str = r#"
    tar --touch -C "$CARGO_TARGET_DIR" -xf /work/capos-cache/target.tar
    find "$CARGO_TARGET_DIR" -type f ! -newer /work/capos-cache/target.tar \
        -exec touch -r /work/capos-cache/target.tar -- {} +
    exec "$@"
"#;
// Keep a failed or oversized cache export from changing Cargo's exit code.
const SAVE: &str = r#"
    "$@"
    set -o pipefail
    file=/work/capos-cache/target.tar
    if ! tar -C "$CARGO_TARGET_DIR" -cf - . | head -c 67108865 > "$file" ||
       [ "$(stat -c %s "$file")" -gt 67108864 ]; then
        rm -f "$file"
    fi
"#;

fn prefix(root: &Path) -> String {
    format!(
        "cargo-{:x}-",
        Sha256::digest(root.as_os_str().as_encoded_bytes())
    )
}

pub(super) fn purge(config: &Path, root: &Path) -> Result<()> {
    let prefix = prefix(root);
    for entry in fs::read_dir(config)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_prefix(&prefix))
            .is_some_and(name)
        {
            match fs::remove_file(entry.path()) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}

fn regular(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected regular cache file"));
    }
    Ok(file)
}

// Hash exactly the bytes that reach the temporary file. Never reopen a
// guest-provided path between verification and copying.
fn copy_archive(mut input: impl Read, mut output: impl Write, len: u64) -> Result<[u8; 32]> {
    ensure!((1..=MAX_BYTES).contains(&len), "invalid cache size");
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut remaining = len as usize;
    while remaining != 0 {
        let n = remaining.min(buffer.len());
        let chunk = &mut buffer[..n];
        input.read_exact(chunk)?;
        output.write_all(chunk)?;
        hash.update(&*chunk);
        remaining -= n;
    }
    ensure!(input.read(&mut buffer[..1])? == 0, "cache grew during copy");
    Ok(hash.finalize().into())
}

pub(super) struct Cache {
    temp: tempfile::TempDir,
    slot: PathBuf,
    key: [u8; 32],
    hit: bool,
}

impl Cache {
    pub(super) fn prepare(
        config: &Path,
        root: &Path,
        app: &str,
        token: &str,
        baseline: &str,
        argv: &[String],
        limits: &Limits,
    ) -> Result<Self> {
        // The random approval token includes the policy/runtime fingerprint.
        let mut hash = Sha256::new();
        for value in ["capos-target-v1", token, app, baseline] {
            field(&mut hash, value);
        }
        hash.update([limits.cpus.unwrap_or(2)]);
        hash.update(limits.ram_mib.unwrap_or(4096).to_be_bytes());
        for arg in argv {
            field(&mut hash, arg);
        }
        let mut cache = Self {
            temp: tempfile::tempdir_in(config)?,
            slot: config.join(format!("{}{app}", prefix(root))),
            key: hash.finalize().into(),
            hit: false,
        };
        cache.hit = cache.restore()?;
        Ok(cache)
    }

    fn restore(&self) -> Result<bool> {
        let mut file = match regular(&self.slot) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let meta = file.metadata()?;
        if !(65..=MAX_BYTES + 64).contains(&meta.len())
            || !meta.modified()?.elapsed().is_ok_and(|age| age < TTL)
        {
            return Ok(false);
        }
        let mut key = [0; 32];
        file.read_exact(&mut key)?;
        if key != self.key {
            return Ok(false);
        }
        let mut expected = [0; 32];
        file.read_exact(&mut expected)?;
        let mut temp = tempfile::NamedTempFile::new_in(self.temp.path())?;
        if copy_archive(file, &mut temp, meta.len() - 64)? != expected {
            return Ok(false);
        }
        temp.persist(self.temp.path().join("target.tar"))?;
        Ok(true)
    }

    pub(super) fn attach(&self, argv: &mut Vec<String>, grants: &mut HandlerSet) -> Result<()> {
        let dir = Arc::new(DirWorkspace::open(self.temp.path())?);
        let (script, workspace): (_, Arc<dyn Workspace>) = if self.hit {
            eprintln!("capos: Cargo cache hit");
            (RESTORE, ReadOnly::wrap(dir))
        } else {
            eprintln!("capos: Cargo cache miss");
            (SAVE, Unreviewed::wrap(dir))
        };
        grants.push((MOUNT.into(), Handler::Workspace(workspace)));
        argv.splice(
            ..0,
            [
                "/bin/bash".into(),
                "-ec".into(),
                script.into(),
                "cache".into(),
            ],
        );
        Ok(())
    }

    pub(super) fn publish(self, config: &Path, root: &Path, token: &str) -> Result<()> {
        if self.hit {
            return Ok(());
        }
        let input = regular(&self.temp.path().join("target.tar"))
            .context("guest could not pack the target directory within 64 MiB")?;
        let len = input.metadata()?.len();
        let mut output = tempfile::NamedTempFile::new_in(config)?;
        output.write_all(&self.key)?;
        let checksum_offset = output.stream_position()?;
        output.write_all(&[0; 32])?;
        let checksum = copy_archive(input, &mut output, len)?;
        output.seek(SeekFrom::Start(checksum_offset))?;
        output.write_all(&checksum)?;
        let _lock = lock_config(config)?;
        let profile = Profile::load(Some(config.into()), root.into())?;
        ensure!(
            profile.approval()? == token,
            "approval changed during build"
        );
        output.persist(self.slot)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_checksum_covers_the_copied_bytes_including_a_partial_block() {
        let bytes: Vec<_> = (0..131_075).map(|n| n as u8).collect();
        let mut saved = Vec::new();
        let checksum = copy_archive(bytes.as_slice(), &mut saved, bytes.len() as u64).unwrap();
        assert_eq!(saved, bytes);
        assert_eq!(checksum[..], Sha256::digest(&saved)[..]);
    }

    #[test]
    fn cache_copy_rejects_truncation_growth_and_invalid_sizes() {
        for len in [0, 2, 4, MAX_BYTES + 1] {
            assert!(copy_archive(&b"abc"[..], io::sink(), len).is_err());
        }
    }
}
