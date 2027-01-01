//! Private, content-addressed batches. Only host-generated metadata and
//! selected bytes are stored. Guest names are lookup keys, never host paths.
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use capos::handlers::changes::Change;
use capos::handlers::vm::artifacts::{ArtifactGrant, MAX_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profile;

const TTL: u64 = 24 * 3600;
const MAX_MANIFEST: u64 = 128 * 1024;

#[derive(clap::Subcommand)]
pub enum Action {
    /// List verified artifact batches as JSON lines, including expired ones.
    List,
    /// Copy one file to a new destination without executing it or applying edits.
    Get {
        id: String,
        path: String,
        destination: PathBuf,
    },
    /// Remove one batch by full ID.
    Discard { id: String },
    /// Delete verified batches at least 24 hours old.
    Prune {
        #[arg(long, required = true)]
        expired: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    run: String,
    source: String,
    created: u64,
    files: Vec<Entry>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub struct Export {
    config: PathBuf,
    pub grant: Arc<ArtifactGrant>,
}

impl Export {
    pub fn prepare(
        config: Option<PathBuf>,
        paths: &[String],
        inputs: &[PathBuf],
    ) -> Result<Option<Self>> {
        if paths.is_empty() {
            return Ok(None);
        }
        let grant = Arc::new(ArtifactGrant::new(paths)?);
        let config = profile::private_dir(config)?;
        for input in inputs {
            profile::config_path(Some(config.clone()), input)?;
        }
        Ok(Some(Self { config, grant }))
    }

    pub fn publish(&self, source: String) -> Result<()> {
        let mut batch = tempfile::NamedTempFile::new_in(&self.config)?;
        let mut files = Vec::new();
        self.grant.collected()?.replay(|change, data| {
            if let Change::File { path, size, .. } = change {
                let sha256 = copy_file(data, &mut batch, *size)?;
                files.push(Entry {
                    path: path.clone(),
                    bytes: *size,
                    sha256,
                });
            }
            Ok(())
        })?;
        // Identical reports from concurrent runs have independent lifetimes.
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
        let manifest = Manifest {
            run: format!("{:032x}", u128::from_ne_bytes(nonce)),
            source,
            created: now()?,
            files,
        };
        let id = save(batch, &manifest, &self.config)?;
        eprintln!("\ncapos: saved artifact batch {id}");
        Ok(())
    }
}

fn copy_file(input: &mut dyn Read, output: &mut dyn Write, size: u64) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut remaining = size;
    let mut buf = [0; 32768];
    while remaining > 0 {
        let n = remaining.min(buf.len() as u64) as usize;
        input.read_exact(&mut buf[..n])?;
        output.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn digest(file: &mut File) -> Result<String> {
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

// [payloads in manifest order][JSON manifest][manifest length as LE u64].
// A single no-clobber publication makes the whole batch visible at once.
fn save(mut batch: tempfile::NamedTempFile, manifest: &Manifest, config: &Path) -> Result<String> {
    let data = serde_json::to_vec(manifest)?;
    ensure!(
        data.len() as u64 <= MAX_MANIFEST,
        "artifact manifest too large"
    );
    batch.write_all(&data)?;
    batch.write_all(&(data.len() as u64).to_le_bytes())?;
    batch.as_file().sync_all()?;
    let id = digest(batch.as_file_mut())?;
    batch.persist_noclobber(config.join(format!("artifact-{id}")))?;
    Ok(id)
}

fn valid(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn verified(config: &Path, id: &str) -> Result<(File, Manifest)> {
    ensure!(valid(id), "expected full artifact ID");
    let path = config.join(format!("artifact-{id}"));
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_BYTES + MAX_MANIFEST + 8,
        "invalid artifact batch"
    );
    file.try_lock().context("artifact batch busy")?;
    ensure!(digest(&mut file)? == id, "damaged artifact batch");
    file.seek(SeekFrom::End(-8))?;
    let mut len = [0; 8];
    file.read_exact(&mut len)?;
    let len = u64::from_le_bytes(len);
    ensure!(
        len <= MAX_MANIFEST && len + 8 <= meta.len(),
        "invalid artifact manifest length"
    );
    let payload = meta.len() - len - 8;
    file.seek(SeekFrom::Start(payload))?;
    let manifest: Manifest = serde_json::from_reader((&mut file).take(len))?;
    let total = manifest
        .files
        .iter()
        .try_fold(0u64, |n, entry| n.checked_add(entry.bytes));
    ensure!(
        total == Some(payload) && payload <= MAX_BYTES,
        "invalid artifact lengths"
    );
    ensure!(
        path.symlink_metadata()?.ino() == meta.ino(),
        "artifact batch changed"
    );
    file.rewind()?;
    Ok((file, manifest))
}

fn get(config: &Path, id: &str, name: &str, dest: &Path, time: u64) -> Result<()> {
    let (mut file, manifest) = verified(config, id)?;
    ensure!(
        time.checked_sub(manifest.created)
            .is_some_and(|age| age < TTL),
        "expired or future artifact batch"
    );
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    ensure!(
        !parent.starts_with(config),
        "destination must be outside private configuration"
    );
    let target = parent.join(
        dest.file_name()
            .context("expected a destination filename")?,
    );
    for entry in manifest.files {
        if entry.path == name {
            let mut output = tempfile::NamedTempFile::new_in(&parent)?;
            let hash = copy_file(&mut file, &mut output, entry.bytes)?;
            ensure!(hash == entry.sha256, "artifact checksum mismatch");
            output.as_file().sync_all()?;
            output.persist_noclobber(target)?;
            return Ok(());
        }
        file.seek(SeekFrom::Current(entry.bytes as i64))?;
    }
    anyhow::bail!("unknown artifact path")
}

fn scan(config: &Path, prune: bool, time: u64) -> Result<()> {
    for entry in fs::read_dir(config)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix("artifact-"))
            .filter(|id| valid(id))
        else {
            continue;
        };
        let (_lock, manifest) = verified(config, id)?;
        let expired = time
            .checked_sub(manifest.created)
            .is_some_and(|age| age >= TTL);
        if !prune {
            println!(
                "{}",
                serde_json::json!({"id": id, "expired": expired, "manifest": manifest})
            );
        } else if expired {
            fs::remove_file(entry.path())?;
            println!("removed {id}");
        }
    }
    Ok(())
}

pub fn run(config: Option<PathBuf>, action: Action) -> Result<ExitCode> {
    let config = profile::private_dir(config)?;
    match action {
        Action::Get {
            id,
            path,
            destination,
        } => get(&config, &id, &path, &destination, now()?)?,
        Action::List => scan(&config, false, now()?)?,
        Action::Prune { .. } => scan(&config, true, now()?)?,
        Action::Discard { id } => {
            let _batch = verified(&config, &id)?;
            fs::remove_file(config.join(format!("artifact-{id}")))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(config: &Path, created: u64) -> Result<String> {
        let mut tmp = tempfile::NamedTempFile::new_in(config)?;
        let sha256 = copy_file(&mut &b"data"[..], &mut tmp, 4)?;
        save(
            tmp,
            &Manifest {
                run: "sample".into(),
                source: "exec:/work/artifacts".into(),
                created,
                files: vec![Entry {
                    path: "report".into(),
                    bytes: 4,
                    sha256,
                }],
            },
            config,
        )
    }

    #[test]
    fn artifact_expiration_refuses_download_and_prunes_only_expired_batches() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("private");
        fs::create_dir(&config)?;
        let dest = tmp.path().join("report");
        let expired = sample(&config, 1)?;
        let current = sample(&config, 2)?;
        let future = sample(&config, TTL + 2)?;
        for id in [&expired, &future] {
            assert!(get(&config, id, "report", &dest, TTL + 1).is_err());
        }
        assert!(!dest.exists());
        scan(&config, true, TTL + 1)?;
        assert!(!config.join(format!("artifact-{expired}")).exists());
        verified(&config, &future)?;
        get(&config, &current, "report", &dest, TTL + 1)?;
        assert_eq!(fs::read(dest)?, b"data");
        Ok(())
    }

    #[test]
    fn artifact_corruption_or_interrupted_copy_never_publishes_a_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("private");
        fs::create_dir(&config)?;
        let id = sample(&config, 1)?;
        let path = config.join(format!("artifact-{id}"));
        fs::write(&path, b"short")?;
        assert!(get(&config, &id, "report", &tmp.path().join("out"), 1).is_err());
        assert!(scan(&config, true, TTL + 1).is_err());
        assert!(path.exists());
        let mut partial = tempfile::NamedTempFile::new_in(tmp.path())?;
        assert!(copy_file(&mut &b"short"[..], &mut partial, 9).is_err());
        drop(partial);
        assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
        Ok(())
    }
}
