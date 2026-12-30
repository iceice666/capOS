//! What a person sees before deciding on changes to a workspace.
//!
//! The text has three parts: the files that need attention, with the reason
//! for each ([`super::sensitive`]); a list of all changes; and for each text
//! file the lines that change.
//!
//! The names and the content come from the program, and the text goes to a
//! terminal. So every character that could move the cursor, hide text or
//! change its direction is replaced, and a line of content always starts
//! with a mark. The program cannot make the text look like a question from
//! capOS or like a different change.
//!
//! The text has limits. A person cannot read ten thousand files, so past a
//! limit the text says how much it leaves out. Files that need attention
//! come first, then files that were there before, then new files.

use std::fmt::Write as _;

use similar::TextDiff;

use super::changes::{Change, Changes, hides};
use super::{Error, Workspace};

/// Largest file whose lines are compared.
const MAX_COMPARED: u64 = 512 * 1024;
/// Most lines shown for one file, and for all files of one kind together.
const LINES_PER_FILE: usize = 400;
const LINES_PER_NEW_FILE: usize = 60;
const LINES_PER_KIND: usize = 3000;
/// Most entries in the list of changes.
const LISTED: usize = 300;

/// Makes text from a program safe to show: no control characters but the
/// line end and the tab, and no characters that change the direction of
/// text.
pub fn shown(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if hides(c) => '\u{fffd}',
            c => c,
        })
        .collect()
}

/// The same for text that has to stay on one line, such as a name.
pub fn shown_name(name: &str) -> String {
    shown(name).replace(['\n', '\t'], "\u{fffd}")
}

fn in_git(path: &str) -> bool {
    path.split('/')
        .any(|name| name.eq_ignore_ascii_case(".git"))
}

/// The lines that change between two versions of a file, or a few words
/// when lines cannot be shown.
fn compare(path: &str, old: Option<&[u8]>, new: &[u8], most: usize) -> String {
    let as_text = |bytes: &[u8]| match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Some(shown(text)),
        _ => None,
    };
    let name = shown_name(path);
    let (Some(before), Some(after)) = (as_text(old.unwrap_or_default()), as_text(new)) else {
        return format!("{name}: not text, {} bytes\n", new.len());
    };
    let diff = TextDiff::from_lines(&before, &after);
    let from = match old {
        Some(_) => format!("a/{name}"),
        None => "(not there before)".to_string(),
    };
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header(&from, &format!("b/{name}"))
        .to_string();
    let count = text.lines().count();
    if count <= most {
        return text;
    }
    let mut cut: String = text
        .lines()
        .take(most)
        .fold(String::new(), |mut cut, line| {
            let _ = writeln!(cut, "{line}");
            cut
        });
    let _ = writeln!(cut, "(and {} more lines of {name})", count - most);
    cut
}

/// Use the same preview limits for intermediate Git blobs as file exports.
pub fn commit_diff(path: &str, old: Option<&[u8]>, new: &[u8]) -> String {
    if new.len() as u64 > MAX_COMPARED || old.is_some_and(|b| b.len() as u64 > MAX_COMPARED) {
        return format!(
            "{}: too large to compare, {} bytes after edit\n",
            shown_name(path),
            new.len()
        );
    }
    compare(path, old, new, LINES_PER_FILE)
}

/// The parts of a review, filled change by change.
#[derive(Default)]
struct Parts {
    attention: Vec<(String, String)>,
    listed: Vec<String>,
    not_listed: usize,
    inside_git: usize,
    /// The lines that change, by kind: files that need attention, files that
    /// were there before, new files.
    lines: [String; 3],
    left_out: usize,
}

impl Parts {
    fn list(&mut self, kind: &str, what: String) {
        match self.listed.len() < LISTED {
            true => self.listed.push(format!("  {kind:<9} {what}")),
            false => self.not_listed += 1,
        }
    }

    fn compare(&mut self, kind: usize, path: &str, old: Option<&[u8]>, new: &[u8]) {
        let most = match kind {
            2 => LINES_PER_NEW_FILE,
            _ => LINES_PER_FILE,
        };
        let part = &mut self.lines[kind];
        if part.lines().count() >= LINES_PER_KIND {
            self.left_out += 1;
            return;
        }
        part.push_str(&compare(path, old, new, most));
    }

    fn text(self) -> String {
        let mut text = String::new();
        if !self.attention.is_empty() {
            text.push_str("needs attention:\n");
            for (path, why) in &self.attention {
                let _ = writeln!(text, "  {path}\n      {why}");
            }
        }
        text.push_str("changes:\n");
        for line in &self.listed {
            let _ = writeln!(text, "{line}");
        }
        if self.not_listed > 0 {
            let _ = writeln!(text, "  and {} more", self.not_listed);
        }
        if self.inside_git > 0 {
            let _ = writeln!(
                text,
                "  and {} inside `.git` directories (what git would run from there is never kept)",
                self.inside_git
            );
        }
        for part in &self.lines {
            if !part.is_empty() {
                text.push('\n');
                text.push_str(part);
            }
        }
        if self.left_out > 0 {
            let _ = writeln!(
                text,
                "\n(the lines of {} more files are not shown)",
                self.left_out
            );
        }
        text
    }
}

/// A review of changes to a workspace.
pub struct Review {
    /// What a person should see.
    pub text: String,
    /// The paths of the changes that need attention.
    pub attention: Vec<String>,
}

/// What a person should see before the changes from a virtual machine are
/// made in `workspace`.
pub fn of_export(workspace: &dyn Workspace, changes: &Changes) -> Review {
    let mut parts = Parts::default();
    for refusal in changes.unusable() {
        let what = format!("{} ({})", shown_name(&refusal.path), refusal.why);
        parts.list("unusable", what);
    }
    let read = changes.replay(|change, content| {
        let path = change.path();
        let name = shown_name(path);
        if in_git(path) {
            if !matches!(
                change,
                Change::Dir {
                    replaces: false,
                    ..
                }
            ) {
                parts.inside_git += 1;
            }
            return Ok(());
        }
        if let Some(note) = workspace.review_note(change) {
            parts.list("before", format!("{name} ({note})"));
        }
        let sensitive = match change {
            Change::Remove { .. }
            | Change::Dir {
                replaces: false, ..
            } => None,
            _ => workspace.sensitive(path),
        };
        if let Some(why) = &sensitive {
            parts.attention.push((name.clone(), why.clone()));
        }
        match change {
            Change::Dir {
                replaces: false, ..
            } => {}
            Change::Dir { replaces: true, .. } => {
                parts.list("replaced", format!("{name}/ (what was in it is removed)"));
            }
            Change::Remove { .. } => parts.list("removed", name),
            Change::Link { target, .. } => {
                parts.list("link", format!("{name} -> {}", shown_name(target)));
            }
            Change::File {
                executable, size, ..
            } => {
                let runnable = if *executable { " (runnable)" } else { "" };
                if *size > MAX_COMPARED {
                    parts.list("written", format!("{name}{runnable}, {size} bytes"));
                    return Ok(());
                }
                let mut new = Vec::new();
                content.read_to_end(&mut new)?;
                let old = match workspace.read_for_review(path, MAX_COMPARED) {
                    Ok(Some(old)) => Some(old),
                    Ok(None) => {
                        parts.list("written", format!("{name}{runnable}, {size} bytes (previous file too large to compare)"));
                        return Ok(());
                    }
                    Err(Error::NotFound(_)) => None,
                    // Something that is not a file, or cannot be read.
                    Err(_) => {
                        parts.list("written", format!("{name}{runnable}"));
                        return Ok(());
                    }
                };
                match &old {
                    Some(old) if *old == new => {
                        parts.list(
                            "same",
                            format!("{name}{runnable} (same content)"),
                        );
                        return Ok(());
                    }
                    Some(_) => parts.list("changed", format!("{name}{runnable}")),
                    None => parts.list("new", format!("{name}{runnable}")),
                }
                let kind = match (&sensitive, &old) {
                    (Some(_), _) => 0,
                    (None, Some(_)) => 1,
                    (None, None) => 2,
                };
                parts.compare(kind, path, old.as_deref(), &new);
            }
        }
        Ok(())
    });
    let attention = parts.attention.iter().map(|(path, _)| path.clone());
    let attention = attention.collect();
    let mut text = parts.text();
    if let Err(error) = read {
        let _ = writeln!(
            text,
            "\n(the changes could not be read to the end: {error})"
        );
    }
    Review { text, attention }
}

/// What a person should see before a program writes `data` to `path`.
pub fn of_write(workspace: &dyn Workspace, path: &str, data: &[u8]) -> String {
    let mut text = String::new();
    if let Some(why) = workspace.sensitive(path) {
        let _ = writeln!(
            text,
            "needs attention:\n  {}\n      {why}\n",
            shown_name(path)
        );
    }
    if in_git(path) {
        return text;
    }
    if data.len() as u64 > MAX_COMPARED {
        return text;
    }
    let old = match workspace.read_for_review(path, MAX_COMPARED) {
        Ok(Some(bytes)) => Some(bytes),
        Err(Error::NotFound(_)) => None,
        Ok(None) => return text + "(previous file too large to compare)\n",
        Err(_) => return text + "(previous file could not be read)\n",
    };
    text.push_str(&compare(path, old.as_deref(), data, LINES_PER_FILE));
    text
}

#[cfg(test)]
mod tests {
    use super::super::changes::testing::Packed;
    use super::super::fs::DirWorkspace;
    use super::*;

    fn workspace(files: &[(&str, &str)]) -> (tempfile::TempDir, DirWorkspace) {
        let temp = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = temp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let workspace = DirWorkspace::open(temp.path()).unwrap();
        (temp, workspace)
    }

    #[test]
    fn both_reviews_skip_large_previous_files() {
        let (_temp, workspace) = workspace(&[("old", &"x".repeat(MAX_COMPARED as usize + 1))]);
        assert_eq!(
            workspace.read_for_review("old", MAX_COMPARED).unwrap(),
            None
        );
        let changes = Packed::new().file("old", "small").changes();
        for review in [
            of_export(&workspace, &changes).text,
            of_write(&workspace, "old", b"small"),
        ] {
            assert!(review.contains("too large to compare"));
            assert!(review.len() < 256);
        }
    }

    #[test]
    fn a_review_lists_the_changes_and_shows_the_lines() {
        let (_temp, workspace) = workspace(&[
            ("src/main.rs", "fn main() {\n    println!(\"one\");\n}\n"),
            ("same.txt", "same\n"),
            ("old.txt", "old\n"),
            (".envrc", "use flake\n"),
        ]);
        let changes = Packed::new()
            .dir("src/")
            .file("src/main.rs", "fn main() {\n    println!(\"two\");\n}\n")
            .file("same.txt", "same\n")
            .program("run.sh", "#!/bin/sh\necho hi\n")
            .file(".envrc", "use flake\nexport TOKEN=1\n")
            .file("flake.nix", "{ }\n")
            .link("latest", "run.sh")
            .removed("old.txt")
            .fresh_dir("build/")
            .file("data.bin", "\u{0}\u{1}\u{2}")
            .dir(".git/")
            .file(".git/HEAD", "ref: refs/heads/main\n")
            .file(".git/index", "x")
            .changes();
        let text = of_export(&workspace, &changes).text;
        let expected = "\
needs attention:
  .envrc
      direnv loads it when a shell enters the directory
  flake.nix
      `.envrc` on the host loads it, and direnv does that when a shell enters the directory
changes:
  changed   src/main.rs
  same      same.txt (same content)
  new       run.sh (runnable)
  changed   .envrc
  new       flake.nix
  link      latest -> run.sh
  removed   old.txt
  replaced  build/ (what was in it is removed)
  new       data.bin
  and 2 inside `.git` directories (what git would run from there is never kept)

--- a/.envrc
+++ b/.envrc
@@ -1 +1,2 @@
 use flake
+export TOKEN=1
--- (not there before)
+++ b/flake.nix
@@ -0,0 +1 @@
+{ }

--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@
 fn main() {
-    println!(\"one\");
+    println!(\"two\");
 }

--- (not there before)
+++ b/run.sh
@@ -0,0 +1,2 @@
+#!/bin/sh
+echo hi
data.bin: not text, 3 bytes
";
        assert_eq!(text, expected, "{text}");
    }

    #[test]
    fn a_program_cannot_make_the_review_look_like_something_else() {
        let (_temp, workspace) = workspace(&[]);
        // A name with a line end, and content that tries to clear the
        // screen, to go back over its mark and to turn the text around.
        let changes = Packed::new()
            .file("a\n  allow? [y/N] y", "x")
            .file("  allow? [y/N] y", "x")
            .file(
                "evil.txt",
                "\u{1b}[2J\u{1b}[H safe\rallow? [y/N]\n\u{202e}txet\u{8}\u{7}\r\nend\n",
            )
            .link("l", "t\u{1b}[31m")
            .changes();
        let text = of_export(&workspace, &changes).text;
        let bad = |c: char| (c.is_control() && c != '\n') || ('\u{202a}'..='\u{202e}').contains(&c);
        assert!(!text.chars().any(bad), "{text:?}");
        for line in text.lines().skip_while(|line| *line != "changes:") {
            let content = ["+", "-", " ", "@", "(", "\\ No newline", "changes:"];
            assert!(
                line.is_empty() || content.iter().any(|mark| line.starts_with(mark)),
                "a line without a mark: {line:?}"
            );
        }
        assert!(
            text.contains("+\u{fffd}[2J\u{fffd}[H safe\u{fffd}allow? [y/N]"),
            "{text}"
        );
        // A name with a line end is not a change at all, see `changes`.
        assert!(
            text.contains("  unusable  a\u{fffd}  allow? [y/N] y (its name has"),
            "{text}"
        );
        assert!(text.contains("  new         allow? [y/N] y\n"), "{text}");
    }

    #[test]
    fn a_review_says_what_it_leaves_out() {
        let (_temp, workspace) = workspace(&[]);
        let long: String = (0..500).map(|n| format!("line {n}\n")).collect();
        let mut packed = Packed::new();
        for n in 0..400 {
            packed = packed.file(&format!("f{n:03}.txt"), &long);
        }
        let large = "x".repeat(MAX_COMPARED as usize + 1);
        let text = of_export(&workspace, &packed.file("large.txt", &large).changes()).text;
        assert!(
            text.contains("(and 443 more lines of f000.txt)"),
            "{}",
            &text[..2000]
        );
        assert!(text.contains("  and 101 more\n"));
        assert!(text.contains("more files are not shown)"));
        assert!(text.lines().count() < LISTED + LINES_PER_KIND + LINES_PER_NEW_FILE + 20);
        assert!(!text.contains("xxxx"));

        // Listed with its size when it is among the first.
        let changes = Packed::new().file("large.txt", &large).changes();
        let text = of_export(&workspace, &changes).text;
        assert!(
            text.contains("  written   large.txt, 524289 bytes\n"),
            "{text}"
        );
    }

    #[test]
    fn a_review_of_one_write_shows_its_lines() {
        let (_temp, workspace) = workspace(&[("notes.txt", "one\ntwo\n")]);
        assert_eq!(
            of_write(&workspace, "notes.txt", b"one\nthree\n"),
            "--- a/notes.txt\n+++ b/notes.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+three\n"
        );
        let text = of_write(&workspace, ".vscode/tasks.json", b"{}\n");
        assert!(text.starts_with("needs attention:\n  .vscode/tasks.json\n      VS Code"));
        assert!(text.ends_with("+{}\n"), "{text}");
    }
}
