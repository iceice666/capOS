//! Read untrusted Git objects through a bounded, read-only Git process.
//! Only rev-parse sees the scratch repository. All object walks use fresh
//! refs and config, with no hooks, grafts, replacement refs or commit graph.
use std::fs;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::tools;
use crate::changeset::history::{Blob, Commit, Edit};
use crate::native;

const MAX_COMMITS: usize = 64;
const MAX_EDITS: usize = 512;
const MAX_BYTES: usize = 16 * 1024 * 1024;

const POLICY: &str = r#"
(allow file-read-metadata (literal "/private") (literal "/private/tmp")
    (literal (param "ROOT")) (literal (param "SCRATCH")) (literal (param "WORK")))
(allow file-read* (subpath (param "REPO")) (subpath (param "OBJECTS")))
"#;

struct Reader<'a> {
    work: &'a Path,
    repo: &'a Path,
    git: PathBuf,
    policy: String,
    deadline: Instant,
}

impl<'a> Reader<'a> {
    fn new(work: &'a Path, bundle: &Path, repo: &'a Path) -> Result<Self> {
        let git = bundle.join("bin/git").canonicalize()?;
        let objects = work.join(".git/objects");
        for path in [work, &work.join(".git"), &objects] {
            ensure!(
                path.symlink_metadata()?.is_dir(),
                "invalid scratch Git directory"
            );
        }
        // The rest of the closure provides libraries. Only Git may run.
        let policy = format!("{}{POLICY}", tools::git_policy(bundle)?);
        Ok(Self {
            work,
            repo,
            git,
            policy,
            deadline: Instant::now() + Duration::from_secs(20),
        })
    }

    fn run(&self, args: &[&str], input: &str, limit: usize) -> Result<Vec<u8>> {
        native::isolate_descriptors()?;
        let scratch = self.work.parent().context("missing scratch directory")?;
        let root = scratch.parent().context("missing staging root")?;
        let objects = self.work.join(".git/objects");
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        native::parameter(&mut cmd, "ROOT", root)?;
        native::parameter(&mut cmd, "SCRATCH", scratch)?;
        native::parameter(&mut cmd, "WORK", self.work)?;
        native::parameter(&mut cmd, "REPO", self.repo)?;
        native::parameter(&mut cmd, "OBJECTS", &objects)?;
        native::parameter(&mut cmd, "GIT", &self.git)?;
        cmd.current_dir("/")
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOC_LIMIT", "64m")
            .env("GIT_DIR", self.repo)
            .env("GIT_OBJECT_DIRECTORY", objects)
            .args(["-p", &self.policy])
            .arg(&self.git)
            .args([
                "--no-replace-objects",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.commitGraph=false",
                "-c",
                "core.fsmonitor=false",
            ])
            .args(args)
            .stderr(Stdio::null())
            .stdout(Stdio::piped());
        // A bounded batch of hexadecimal IDs. A regular descriptor avoids a
        // deadlock when Git starts writing before consuming its entire input.
        let mut requests = tempfile::tempfile()?;
        requests.write_all(input.as_bytes())?;
        requests.rewind()?;
        let mut child = cmd
            .stdin(requests)
            .spawn()
            .context("cannot start sandboxed history reader")?;
        let op = args[0].to_owned();
        let out = child.stdout.take().unwrap();
        // Drain while waiting. A closed pipe on overflow stops this Git
        // process. Seatbelt forbids it to hand the descriptor to a helper.
        let read = std::thread::spawn(move || {
            let mut data = Vec::new();
            out.take(limit as u64 + 1).read_to_end(&mut data)?;
            ensure!(
                data.len() <= limit,
                "Git history {} output exceeds limit",
                op
            );
            Ok::<_, anyhow::Error>(data)
        });
        loop {
            if let Some(status) = child.try_wait()? {
                let data = read
                    .join()
                    .map_err(|_| anyhow::anyhow!("Git output reader failed"))??;
                ensure!(status.success(), "cannot inspect Git history ({})", args[0]);
                return Ok(data);
            }
            if Instant::now() >= self.deadline {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("Git history inspection timed out");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn oid(value: &str) -> Result<&str> {
    ensure!(
        value.len() == 40
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid sandbox Git object ID"
    );
    Ok(value)
}

pub(crate) fn head(work: &Path, bundle: &Path) -> Result<String> {
    let repo = work.join(".git");
    let reader = Reader::new(work, bundle, &repo)?;
    let raw = reader.run(&["rev-parse", "--verify", "HEAD"], "", 41)?;
    Ok(oid(std::str::from_utf8(&raw)?.trim_end())?.to_owned())
}

pub(crate) fn commits(work: &Path, bundle: &Path, start: &str) -> Result<Vec<Commit>> {
    let tip = head(work, bundle)?;
    if oid(start)? == tip {
        return Ok(Vec::new());
    }
    let repo = native::staging_root()?;
    fs::create_dir(repo.path().join("refs"))?;
    fs::write(repo.path().join("HEAD"), "ref: refs/heads/main\n")?;
    let git = Reader::new(work, bundle, repo.path())?;
    let count = MAX_COMMITS + 1;
    let log = git.run(
        &[
            "rev-list",
            "--first-parent",
            &format!("--max-count={count}"),
            &tip,
            "--",
        ],
        "",
        count * 41,
    )?;
    let mut ids = std::str::from_utf8(&log)?
        .lines()
        .map(oid)
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        ids.first() == Some(&tip.as_str()) && ids.len() <= count && ids.pop() == Some(start),
        "expected at most {MAX_COMMITS} linear commits descending from the session snapshot"
    );
    ids.reverse();
    let input = ids.join("\n") + "\n";
    let metadata = git.run(&["cat-file", "--batch"], &input, 1024 * 1024)?;
    let mut records = metadata.as_slice();
    let mut result = Vec::with_capacity(ids.len());
    let mut parent = start;
    for id in &ids {
        let raw = object(&mut records, id, "commit")?;
        result.push(parse_commit(std::str::from_utf8(raw)?, parent)?);
        parent = id;
    }
    ensure!(records.is_empty(), "unexpected Git metadata");
    let changes = git.run(
        &[
            "diff-tree",
            "--stdin",
            "--no-renames",
            "--always",
            "--raw",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "-r",
            "-z",
        ],
        &input,
        1024 * 1024,
    )?;
    let blobs = parse_edits(std::str::from_utf8(&changes)?, &ids, &mut result)?;
    if !blobs.is_empty() {
        let data = git.run(
            &["cat-file", "--batch"],
            &(blobs.join("\n") + "\n"),
            MAX_BYTES + MAX_EDITS * 2 * 64,
        )?;
        let mut records = data.as_slice();
        let mut budget = MAX_BYTES;
        let sides = result
            .iter_mut()
            .flat_map(|commit| &mut commit.edits)
            .flat_map(|edit| [&mut edit.before, &mut edit.after])
            .flatten();
        for (id, side) in blobs.iter().zip(sides) {
            let bytes = object(&mut records, id, "blob")?;
            budget = budget
                .checked_sub(bytes.len())
                .context("Git history exceeds 16 MiB")?;
            side.data.extend_from_slice(bytes);
        }
        ensure!(records.is_empty(), "unexpected Git blob output");
    }
    Ok(result)
}

fn object<'a>(input: &mut &'a [u8], id: &str, kind: &str) -> Result<&'a [u8]> {
    let newline = input
        .iter()
        .position(|&b| b == b'\n')
        .context("missing Git object header")?;
    let mut fields = std::str::from_utf8(&input[..newline])?.split(' ');
    ensure!(
        fields.next() == Some(id) && fields.next() == Some(kind),
        "unexpected Git object"
    );
    let size = fields
        .next()
        .context("missing Git object size")?
        .parse::<usize>()?;
    let body = &input[newline + 1..];
    ensure!(
        fields.next().is_none() && body.get(size) == Some(&b'\n'),
        "truncated Git object"
    );
    *input = &body[size + 1..];
    Ok(&body[..size])
}

fn parse_commit(text: &str, parent: &str) -> Result<Commit> {
    let (header, message) = text
        .split_once("\n\n")
        .context("missing Git commit message")?;
    let mut lines = header.lines();
    let tree = lines
        .next()
        .and_then(|line| line.strip_prefix("tree "))
        .context("missing Git tree")?;
    oid(tree)?;
    ensure!(
        lines.next().and_then(|line| line.strip_prefix("parent ")) == Some(parent),
        "commit has an unexpected parent"
    );
    let identity = lines
        .next()
        .and_then(|line| line.strip_prefix("author "))
        .context("expected a single-parent commit with an author")?;
    let (author, rest) = identity.rsplit_once(" <").context("invalid Git author")?;
    let (email, date) = rest.split_once("> ").context("invalid Git email")?;
    ensure!(
        lines.next().is_some_and(|l| l.starts_with("committer ")) && lines.next().is_none(),
        "unsupported Git commit headers"
    );
    Ok(Commit {
        author: author.to_owned(),
        email: email.to_owned(),
        date: date.to_owned(),
        message: message.to_owned(),
        edits: Vec::new(),
    })
}

fn parse_edits<'a>(raw: &'a str, ids: &[&str], commits: &mut [Commit]) -> Result<Vec<&'a str>> {
    ensure!(raw.ends_with('\0'), "unterminated Git diff");
    let mut tokens = raw.split_terminator('\0').peekable();
    let mut blobs = Vec::new();
    let mut remaining = MAX_EDITS;
    for (id, commit) in ids.iter().zip(commits) {
        ensure!(tokens.next() == Some(*id), "unexpected diff sequence");
        while tokens.peek().is_some_and(|token| token.starts_with(':')) {
            remaining = remaining
                .checked_sub(1)
                .context("more than 512 Git edits")?;
            let fields = tokens.next().unwrap()[1..].split(' ').collect::<Vec<_>>();
            ensure!(
                fields.len() == 5 && matches!(fields[4], "A" | "D" | "M"),
                "unsupported Git edit"
            );
            let path = tokens.next().context("missing Git path")?;
            let mut side = |mode, hash| -> Result<Option<Blob>> {
                let hash = oid(hash)?;
                if mode == "000000" {
                    ensure!(
                        hash.bytes().all(|b| b == b'0'),
                        "unexpected object for missing file"
                    );
                    return Ok(None);
                }
                ensure!(
                    matches!(mode, "100644" | "100755"),
                    "Git history requires regular files"
                );
                blobs.push(hash);
                Ok(Some(Blob {
                    executable: mode == "100755",
                    data: Vec::new(),
                }))
            };
            commit.edits.push(Edit {
                path: path.to_owned(),
                before: side(fields[0], fields[2])?,
                after: side(fields[1], fields[3])?,
            });
        }
    }
    ensure!(tokens.next().is_none(), "unexpected trailing Git changes");
    Ok(blobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::baseline;
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_merges_and_truncated_objects() {
        let id = "a".repeat(40);
        let input = format!(
            "tree {id}\nparent {id}\nparent {id}\nauthor Ada <a@b> 123 +0000\ncommitter Ada <a@b> 123 +0000\n\nhello"
        );
        assert!(parse_commit(&input, &id).is_err());
        assert!(object(&mut &b"abc blob 3\nx\n"[..], "abc", "blob").is_err());
        assert!(object(&mut &b"abc blob 3\nx\0y\n"[..], "abc", "blob").is_ok());
    }

    #[test]
    fn rejects_oversized_diffs_and_unterminated_paths() -> Result<()> {
        let id = "a".repeat(40);
        let record = format!(
            "tree {id}\nparent {id}\nauthor Ada <a@b> 123 +0000\ncommitter Ada <a@b> 123 +0000\n\nhello"
        );
        let mut commit = [parse_commit(&record, &id)?];
        let edit = format!(":000000 100644 {} {id} A\0file\0", "0".repeat(40));
        let oversized = format!("{id}\0{}", edit.repeat(MAX_EDITS + 1));
        assert!(parse_edits(&oversized, &[&id], &mut commit).is_err());
        let truncated = format!("{id}\0{}", edit.trim_end_matches('\0'));
        assert!(parse_edits(&truncated, &[&id], &mut commit).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
    fn exports_only_commits_after_the_baseline() -> Result<()> {
        let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").context("missing tools")?)
            .canonicalize()?;
        let root = native::staging_root()?;
        let work = root.path().join("scratch/work");
        fs::create_dir_all(&work)?;
        fs::write(work.join("notes"), b"original")?;
        baseline::initialize(&work, &bundle)?;
        let start = head(&work, &bundle)?;
        assert!(commits(&work, &bundle, &start)?.is_empty());
        let run = |args: &[&str]| -> Result<()> {
            let status = Command::new(bundle.join("bin/git"))
                .env_clear()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_DATE", "1234567890 +0800")
                .current_dir(&work)
                .args([
                    "-c",
                    "user.name=Ada Lee",
                    "-c",
                    "user.email=ada@example.invalid",
                ])
                .args(args)
                .status()?;
            ensure!(status.success(), "fixture Git failed ({status})");
            Ok(())
        };
        fs::write(work.join("notes"), b"x\0y")?;
        fs::write(work.join("-option"), b"data")?;
        run(&["add", "--all"])?;
        run(&["commit", "-q", "-m", "first", "-m", "body"])?;
        let first = head(&work, &bundle)?;
        run(&["commit", "-q", "--allow-empty", "-m", "empty"])?;
        fs::remove_file(work.join("notes"))?;
        run(&["update-index", "--chmod=+x", "--", "-option"])?;
        run(&["add", "--", "notes"])?;
        run(&["commit", "-q", "-m", "last"])?;
        fs::write(work.join("-option"), "uncommitted")?;
        let tip = head(&work, &bundle)?;
        // The guest can control the entire .git directory, including refs,
        // graph shortcuts and configuration. Read only actual object parents.
        run(&["replace", &first, &start])?;
        fs::write(work.join(".git/info/grafts"), format!("{tip} {start}\n"))?;
        fs::write(
            work.join(".git/config"),
            "[core]\n\tbare = true\n[diff]\n\texternal = /bin/false\n",
        )?;
        let history = commits(&work, &bundle, &start)?;
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].message, "first\n\nbody\n");
        assert_eq!(history[0].author, "Ada Lee");
        assert_eq!(history[0].email, "ada@example.invalid");
        assert_eq!(history[0].date, "1234567890 +0800");
        assert_eq!(history[0].edits.len(), 2);
        assert!(history[0].edits[0].before.is_none());
        assert_eq!(
            history[0].edits[1].before.as_ref().unwrap().data,
            b"original"
        );
        assert_eq!(history[0].edits[1].after.as_ref().unwrap().data, b"x\0y");
        assert!(history[1].edits.is_empty());
        assert_eq!(history[2].edits[0].path, "-option");
        assert!(history[2].edits[0].after.as_ref().unwrap().executable);
        assert_eq!(history[2].edits[0].after.as_ref().unwrap().data, b"data");
        assert!(history[2].edits[1].after.is_none());
        fs::remove_file(work.join(".git/info/grafts"))?;
        symlink("notes", work.join("shortcut"))?;
        run(&["add", "--", "shortcut"])?;
        run(&["commit", "-q", "-m", "link"])?;
        assert!(commits(&work, &bundle, &start).is_err());
        assert!(commits(&work, &bundle, &"1".repeat(40)).is_err());
        Ok(())
    }
}
