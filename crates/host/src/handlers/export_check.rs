//! What may not be written into a workspace on the host.
//!
//! A file that a program writes is data until something on the host runs
//! it. Most files run only when a person decides so: a build script, a
//! test. Those are the work the program was asked to do, and a person who
//! reviews the changes sees them.
//!
//! A few files are different, because a tool on the host acts on them with
//! nobody deciding. git is the main case: `git status`, or a shell prompt
//! that shows the branch, reads `.git/config` and may run programs named
//! there, and git runs the files in `.git/hooks`. A program that can write
//! those files runs code on the host, outside every limit capOS sets.
//!
//! So this module refuses the writes through which git would run a program,
//! or would read its settings from a place this module does not look at:
//!
//! - a hook: any file in `.git/hooks` but the `.sample` files,
//! - a setting in a git `config` file that is not on a short list of
//!   settings known to be harmless. Settings already in the file on the host
//!   may stay,
//! - a `commondir` file, and a `.git` file that names a directory inside the
//!   workspace other than one in a `.git` directory: both send git to
//!   another place for its settings,
//! - any symbolic link inside a `.git` directory or named `.git`,
//! - the same rules for `config` and `hooks` in a directory that looks like
//!   a repository without a work tree (`HEAD`, `objects` and `refs` side by
//!   side), because git treats it as one when it is run inside,
//! - a symbolic link that leads out of the workspace.
//!
//! This is a list of known cases, not a proof that nothing on the host acts
//! on a written file. Other tools have such files too.

use std::collections::BTreeSet;

use cap_std::fs::Dir;

/// Largest file that is read to decide about it.
pub const MAX_CHECKED: u64 = 1024 * 1024;

/// The place a write would go to.
pub struct Check<'a> {
    /// The names in the path of the workspace itself on the host. A
    /// workspace can be a directory inside a `.git` directory.
    pub root: &'a [String],
    pub dir: &'a Dir,
    /// Paths that are written together with this one.
    pub written: &'a BTreeSet<String>,
}

fn is(name: &str, wanted: &str) -> bool {
    name.eq_ignore_ascii_case(wanted)
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn last(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

fn join(directory: &str, name: &str) -> String {
    match directory {
        "" => name.to_string(),
        _ => format!("{directory}/{name}"),
    }
}

/// The names below the first `.git` in `full`, when there is one.
fn below_git<'p>(full: &'p [&'p str]) -> Option<&'p [&'p str]> {
    let at = full.iter().position(|name| is(name, ".git"))?;
    Some(&full[at + 1..])
}

fn in_hooks(below: &[&str]) -> bool {
    match below {
        [first, _, ..] if is(first, "hooks") => true,
        // The repository of a submodule, whose name can have several parts.
        [first, middle @ .., _] if is(first, "modules") => {
            middle.iter().any(|name| is(name, "hooks"))
        }
        _ => false,
    }
}

fn is_config(below: &[&str]) -> bool {
    let Some(name) = below.last() else {
        return false;
    };
    (is(name, "config") || is(name, "config.worktree"))
        && (below.len() == 1
            || is(below[0], "modules")
            || (is(below[0], "worktrees") && below.len() == 3))
}

fn is_commondir(below: &[&str]) -> bool {
    matches!(below.last(), Some(name) if is(name, "commondir"))
        && (below.len() == 1 || is(below[0], "modules") || is(below[0], "worktrees"))
}

impl Check<'_> {
    fn full<'p>(&'p self, path: &'p str) -> Vec<&'p str> {
        let own = self.root.iter().map(String::as_str);
        own.chain(path.split('/').filter(|name| !name.is_empty()))
            .collect()
    }

    fn there(&self, path: &str) -> bool {
        self.dir.symlink_metadata(path).is_ok()
    }

    /// Whether `directory` will look to git like a repository with no work
    /// tree, once `path` and the writes that come with it are made.
    fn like_a_repository(&self, directory: &str, path: &str) -> bool {
        ["HEAD", "objects", "refs"].iter().all(|name| {
            let part = join(directory, name);
            part == path || self.written.contains(&part) || self.there(&part)
        })
    }

    /// Whether [`Self::file`] has to see the content of a file at `path`.
    pub fn needs_content(&self, path: &str) -> bool {
        let full = self.full(path);
        match below_git(&full) {
            Some(below) => below.is_empty() || is_config(below),
            None => is(last(path), "config") && self.like_a_repository(parent(path), path),
        }
    }

    /// Decides about a file. `content` is there when
    /// [`Self::needs_content`] asked for it.
    pub fn file(&self, path: &str, content: Option<&[u8]>) -> Result<(), String> {
        let full = self.full(path);
        let Some(below) = below_git(&full) else {
            if is(last(path), "config") && self.like_a_repository(parent(path), path) {
                return self.config(path, content);
            }
            if self.hook_without_a_work_tree(path) && !last(path).ends_with(".sample") {
                return Err("git would run it as a hook".into());
            }
            return self.completes_a_repository(path);
        };
        if below.is_empty() {
            return self.git_file(&full, content);
        }
        if in_hooks(below) && !last(path).ends_with(".sample") {
            return Err("git would run it as a hook".into());
        }
        if is_commondir(below) {
            return Err("it would send git to another directory for its settings".into());
        }
        if is_config(below) {
            return self.config(path, content);
        }
        Ok(())
    }

    /// Decides about a directory.
    pub fn dir(&self, path: &str) -> Result<(), String> {
        match below_git(&self.full(path)) {
            Some(_) => Ok(()),
            None => self.completes_a_repository(path),
        }
    }

    /// Decides about a symbolic link.
    pub fn link(&self, path: &str, target: &str) -> Result<(), String> {
        let full = self.full(path);
        if below_git(&full).is_some() {
            return Err("a link in or to a `.git` directory can put any file in its place".into());
        }
        if is(last(path), "config") && self.like_a_repository(parent(path), path) {
            return Err("it would be the settings file of a git repository".into());
        }
        let hooks = is(last(path), "hooks") && self.like_a_repository(parent(path), path);
        if hooks || self.hook_without_a_work_tree(path) {
            return Err("it would be among the hooks of a git repository".into());
        }
        self.completes_a_repository(path)?;

        // Followed by name only, the link must stay inside the workspace.
        if target.starts_with('/') {
            return Err("it points outside the workspace".into());
        }
        let mut depth = path.split('/').count() - 1;
        for name in target.split('/') {
            match name {
                "" | "." => {}
                ".." if depth == 0 => return Err("it points outside the workspace".into()),
                ".." => depth -= 1,
                _ => depth += 1,
            }
        }
        Ok(())
    }

    /// Whether `path` is in the `hooks` of a directory that looks like a
    /// repository without a work tree.
    fn hook_without_a_work_tree(&self, path: &str) -> bool {
        let hooks = parent(path);
        is(last(hooks), "hooks") && self.like_a_repository(parent(hooks), path)
    }

    /// A new `HEAD`, `objects` or `refs` can turn a directory into a
    /// repository whose `config` and `hooks` are already there and were
    /// never checked. They are looked at as they are on the host now, also
    /// when a new `config` comes with this write: that one may be refused.
    fn completes_a_repository(&self, path: &str) -> Result<(), String> {
        let directory = parent(path);
        let completes = ["HEAD", "objects", "refs"].contains(&last(path))
            && !self.there(path)
            && self.like_a_repository(directory, path);
        if !completes {
            return Ok(());
        }
        let refuse = |why: String| {
            let shown = if directory.is_empty() { "." } else { directory };
            Err(format!(
                "it would make `{shown}` a git repository, and {why}"
            ))
        };
        if let Ok(settings) = self.dir.read(join(directory, "config"))
            && let Some(why) = unsafe_setting(&settings, None)
        {
            return refuse(format!("the `config` there {why}"));
        }
        if let Ok(hooks) = self.dir.read_dir(join(directory, "hooks")) {
            let names = hooks.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
            if let Some(hook) = names.into_iter().find(|name| !name.ends_with(".sample")) {
                return refuse(format!("`hooks/{hook}` there would be a hook"));
            }
        }
        Ok(())
    }

    fn config(&self, path: &str, content: Option<&[u8]>) -> Result<(), String> {
        let Some(new) = content else {
            return Err("it is a git settings file too large to check".into());
        };
        // What is already on the host is the user's own and may stay.
        let old = self.dir.read(path).ok();
        match unsafe_setting(new, old.as_deref()) {
            Some(why) => Err(format!("git reads its settings from it, and it {why}")),
            None => Ok(()),
        }
    }

    /// A `.git` that is a file names the directory git uses in its place.
    fn git_file(&self, full: &[&str], content: Option<&[u8]>) -> Result<(), String> {
        let refuse = |why: &str| Err(format!("it is a `.git` file that {why}"));
        let Some(content) = content.and_then(|bytes| std::str::from_utf8(bytes).ok()) else {
            return refuse("cannot be read");
        };
        let Some(named) = content.trim_end().strip_prefix("gitdir: ") else {
            return refuse("does not name a git directory");
        };
        if named.contains(['\n', '\r']) {
            return refuse("has more than one line");
        }
        // Where the name leads, by the names alone.
        let mut place: Vec<&str> = match named.strip_prefix('/') {
            Some(_) => Vec::new(),
            None => full[..full.len() - 1].to_vec(),
        };
        for name in named.split('/') {
            match name {
                "" | "." => {}
                ".." => {
                    place.pop();
                }
                name => place.push(name),
            }
        }
        // A directory outside the workspace is one the program cannot
        // write. Inside it, only a `.git` directory is watched by these
        // checks.
        let inside =
            place.len() >= self.root.len() && place.iter().zip(self.root).all(|(a, b)| a == b);
        if inside && below_git(&place).is_none() {
            return refuse("names a directory in the workspace that is not in a `.git` directory");
        }
        Ok(())
    }
}

/// One line `key = value` of a git settings file, with the section it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Setting {
    section: String,
    subsection: Option<String>,
    key: String,
    value: String,
}

/// Reads a git settings file. It accepts less than git does: a file with
/// anything this function is not sure about is an error, so that nothing is
/// read here in one way and by git in another.
fn settings(text: &str) -> Result<Vec<Setting>, String> {
    // What git takes as space inside a line. Other characters that some
    // rules call space are not space to git.
    let blank = |c: char| c == ' ' || c == '\t';
    let mut found = Vec::new();
    let mut section: Option<(String, Option<String>)> = None;
    for (index, line) in text.lines().enumerate() {
        let unclear = || format!("has a line that is not clear (line {})", index + 1);
        let line = line.trim_matches(blank);
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            let header = header.strip_suffix(']').ok_or_else(unclear)?;
            let (name, subsection) = match header.split_once(blank) {
                None => (header, None),
                Some((name, rest)) => {
                    let quoted = rest
                        .trim_matches(blank)
                        .strip_prefix('"')
                        .and_then(|r| r.strip_suffix('"'));
                    let subsection = quoted.ok_or_else(unclear)?;
                    if subsection.contains(['"', '\\']) {
                        return Err(unclear());
                    }
                    (name, Some(subsection.to_string()))
                }
            };
            let plain =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            if !plain {
                return Err(unclear());
            }
            section = Some((name.to_ascii_lowercase(), subsection));
            continue;
        }
        let (name, subsection) = section.clone().ok_or_else(unclear)?;
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim_matches(blank), value.trim_matches(blank)),
            None => (line, "true"),
        };
        let plain = key.starts_with(|c: char| c.is_ascii_alphabetic())
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        // A value that goes on in the next line, or has quoting that changes
        // what git reads, is not accepted.
        if !plain || value.contains(['\\', '"']) {
            return Err(unclear());
        }
        found.push(Setting {
            section: name,
            subsection,
            key: key.to_ascii_lowercase(),
            value: value.to_string(),
        });
    }
    Ok(found)
}

/// A place git can fetch from without running a program the place names.
fn plain_address(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-') && !value.contains("::")
}

/// Settings that cannot make git run a program or read another file.
fn harmless(setting: &Setting) -> bool {
    let key = setting.key.as_str();
    match (setting.section.as_str(), setting.subsection.is_some()) {
        ("core", false) => [
            "repositoryformatversion",
            "filemode",
            "bare",
            "logallrefupdates",
            "ignorecase",
            "precomposeunicode",
            "symlinks",
            "autocrlf",
            "eol",
        ]
        .contains(&key),
        ("remote", true) => match key {
            "url" | "pushurl" => plain_address(&setting.value),
            "fetch" | "push" | "tagopt" | "promisor" | "partialclonefilter" | "mirror"
            | "prune" => true,
            _ => false,
        },
        ("branch", true) => ["remote", "merge", "rebase", "pushremote"].contains(&key),
        ("submodule", true) => match key {
            "url" => plain_address(&setting.value),
            "active" => true,
            _ => false,
        },
        ("user", false) => ["name", "email"].contains(&key),
        ("extensions", false) => [
            "objectformat",
            "refstorage",
            "partialclone",
            "worktreeconfig",
        ]
        .contains(&key),
        ("init", false) => key == "defaultbranch",
        ("pull", false) => ["rebase", "ff"].contains(&key),
        ("push", false) => ["default", "autosetupremote", "followtags"].contains(&key),
        ("fetch", false) => ["prune", "prunetags"].contains(&key),
        ("merge", false) => ["ff", "conflictstyle"].contains(&key),
        _ => false,
    }
}

/// Says what is wrong with the git settings in `new`, if anything. A
/// setting that is the same in `old` is not looked at.
pub fn unsafe_setting(new: &[u8], old: Option<&[u8]>) -> Option<String> {
    let Ok(new) = std::str::from_utf8(new) else {
        return Some("is not text".into());
    };
    let new = match settings(new) {
        Ok(new) => new,
        Err(why) => return Some(why),
    };
    let old = old
        .and_then(|old| std::str::from_utf8(old).ok())
        .and_then(|old| settings(old).ok())
        .unwrap_or_default();
    let bad = new
        .iter()
        .find(|setting| !old.contains(setting) && !harmless(setting))?;
    let name = match &bad.subsection {
        Some(subsection) => format!("{}.{subsection}.{}", bad.section, bad.key),
        None => format!("{}.{}", bad.section, bad.key),
    };
    Some(format!(
        "sets `{name}`, which is not among the settings known to be harmless"
    ))
}

#[cfg(test)]
mod tests {
    use cap_std::ambient_authority;

    use super::*;

    /// A workspace at `/home/u/project` with the given files in it.
    struct Place {
        temp: tempfile::TempDir,
        root: Vec<String>,
        written: BTreeSet<String>,
    }

    impl Place {
        fn with(files: &[(&str, &str)]) -> Self {
            let temp = tempfile::tempdir().unwrap();
            for (path, content) in files {
                let path = temp.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            }
            Self {
                temp,
                root: ["home", "u", "project"].map(String::from).to_vec(),
                written: BTreeSet::new(),
            }
        }

        fn at(mut self, root: &[&str]) -> Self {
            self.root = root.iter().map(|name| name.to_string()).collect();
            self
        }

        fn writing(mut self, paths: &[&str]) -> Self {
            self.written = paths.iter().map(|path| path.to_string()).collect();
            self
        }

        fn file(&self, path: &str, content: &str) -> Result<(), String> {
            let dir = Dir::open_ambient_dir(self.temp.path(), ambient_authority()).unwrap();
            let check = Check {
                root: &self.root,
                dir: &dir,
                written: &self.written,
            };
            let content = check.needs_content(path).then_some(content.as_bytes());
            check.file(path, content)
        }

        fn link(&self, path: &str, target: &str) -> Result<(), String> {
            let dir = Dir::open_ambient_dir(self.temp.path(), ambient_authority()).unwrap();
            let check = Check {
                root: &self.root,
                dir: &dir,
                written: &self.written,
            };
            check.link(path, target)
        }
    }

    const CLONED: &str = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\
        \tlogallrefupdates = true\n[remote \"origin\"]\n\turl = https://example.org/a.git\n\
        \tfetch = +refs/heads/*:refs/remotes/origin/*\n[branch \"main\"]\n\tremote = origin\n\
        \tmerge = refs/heads/main\n";

    #[test]
    fn ordinary_files_pass() {
        let place = Place::with(&[]);
        for path in [
            "src/main.rs",
            "Makefile",
            "config",
            "hooks/pre-commit",
            ".github/workflows/ci.yml",
            ".git/HEAD",
            ".git/index",
            ".git/objects/ab/cdef",
            ".git/refs/heads/main",
            ".git/refs/heads/hooks/fix",
            ".git/refs/heads/config",
            ".git/logs/refs/heads/config",
            ".git/hooks/pre-commit.sample",
            ".git/info/exclude",
        ] {
            assert_eq!(place.file(path, "anything"), Ok(()), "{path}");
        }
        assert_eq!(place.file(".git/config", CLONED), Ok(()));
    }

    #[test]
    fn hooks_are_refused() {
        let place = Place::with(&[]);
        for path in [
            ".git/hooks/pre-commit",
            ".git/hooks/post-checkout",
            ".GIT/hooks/pre-commit",
            ".git/Hooks/pre-commit",
            "vendor/lib/.git/hooks/pre-push",
            ".git/modules/lib/hooks/post-merge",
            ".git/modules/a/b/hooks/post-merge",
        ] {
            assert!(place.file(path, "#!/bin/sh").is_err(), "{path}");
        }
        // The workspace itself is inside a `.git` directory.
        let inside = Place::with(&[]).at(&["home", "u", "project", ".git"]);
        assert!(inside.file("hooks/pre-commit", "#!/bin/sh").is_err());
        let inside = Place::with(&[]).at(&["home", "u", "project", ".git", "hooks"]);
        assert!(inside.file("pre-commit", "#!/bin/sh").is_err());
    }

    #[test]
    fn settings_that_run_programs_are_refused() {
        let place = Place::with(&[]);
        for setting in [
            "[core]\n\tfsmonitor = ./evil.sh\n",
            "[core]\n\thooksPath = /tmp/hooks\n",
            "[core]\n\tsshCommand = ./evil.sh\n",
            "[core]\n\tpager = ./evil.sh\n",
            "[core]\n\teditor = ./evil.sh\n",
            "[core]\n\tworktree = ../elsewhere\n",
            "[alias]\n\tstatus = !./evil.sh\n",
            "[filter \"x\"]\n\tclean = ./evil.sh\n",
            "[diff]\n\texternal = ./evil.sh\n",
            "[include]\n\tpath = ../other-config\n",
            "[includeIf \"gitdir:/\"]\n\tpath = ../other-config\n",
            "[credential]\n\thelper = !./evil.sh\n",
            "[remote \"origin\"]\n\turl = ext::sh -c ./evil.sh\n",
            "[remote \"origin\"]\n\tuploadpack = ./evil.sh\n",
            "[submodule \"x\"]\n\tupdate = !./evil.sh\n",
            "[url \"ext::sh -c ./evil.sh \"]\n\tinsteadOf = https://\n",
        ] {
            let text = format!("{CLONED}{setting}");
            for path in [
                ".git/config",
                ".git/config.worktree",
                ".git/modules/lib/config",
                ".git/worktrees/w1/config.worktree",
                "sub/.git/config",
            ] {
                assert!(place.file(path, &text).is_err(), "{path}: {setting}");
            }
        }
    }

    #[test]
    fn settings_git_could_read_in_another_way_are_refused() {
        let place = Place::with(&[]);
        for text in [
            // Goes on in the next line.
            "[core]\n\tbare = false \\\n\tfsmonitor = x\n",
            // A setting on the line of the section.
            "[core] fsmonitor = x\n",
            "[core]\n\tbare = \"false\"\n",
            "bare = false\n",
            "[core\n\tbare = false\n",
            "[remote \"a\\\"b\"]\n\turl = https://example.org\n",
            // Space that is not space to git.
            "\u{a0}[core]\n\tbare = false\n",
            "[core]\n\tbare\u{2003}= false\n",
            "\u{c}[core]\n\tbare = false\n",
            "\u{feff}[core]\n\tbare = false\n",
        ] {
            assert!(place.file(".git/config", text).is_err(), "{text:?}");
        }
        assert!(place.file(".git/config", "\u{0}").is_err());
    }

    #[test]
    fn settings_already_on_the_host_may_stay() {
        let own = format!("{CLONED}[core]\n\teditor = vim\n[alias]\n\tco = checkout\n");
        let place = Place::with(&[(".git/config", &own)]);
        // The program adds a remote and keeps what was there.
        let added = format!("{own}[remote \"fork\"]\n\turl = https://example.org/fork.git\n");
        assert_eq!(place.file(".git/config", &added), Ok(()));
        // It may not change the value of such a setting.
        let changed = own.replace("editor = vim", "editor = ./evil.sh");
        let refused = place.file(".git/config", &changed).unwrap_err();
        assert!(refused.contains("core.editor"), "{refused}");
    }

    #[test]
    fn git_is_not_sent_to_another_directory() {
        let place = Place::with(&[]);
        assert!(place.file(".git/commondir", "../elsewhere").is_err());
        assert!(place.file(".git/worktrees/w/commondir", "../..").is_err());

        // A `.git` file, as a submodule or a second work tree has.
        assert_eq!(
            place.file("lib/.git", "gitdir: ../.git/modules/lib\n"),
            Ok(())
        );
        // Outside the workspace: the program cannot write there.
        assert_eq!(place.file(".git", "gitdir: ../other/.git\n"), Ok(()));
        assert_eq!(place.file(".git", "gitdir: /srv/repos/a.git\n"), Ok(()));
        for content in [
            "gitdir: innocent\n",
            "gitdir: ./lib/../innocent\n",
            "gitdir: /home/u/project/innocent\n",
            "gitdir: ../project/innocent\n",
            "gitdir: a\ngitdir: b\n",
            "something else\n",
        ] {
            assert!(place.file("lib/.git", content).is_err(), "{content:?}");
            assert!(place.file(".git", content).is_err(), "{content:?}");
        }
    }

    #[test]
    fn a_directory_that_looks_like_a_repository_is_checked_like_one() {
        let evil = "[core]\n\tbare = true\n\tfsmonitor = ./evil.sh\n";
        let fine = "[core]\n\tbare = true\n";

        // All parts written at once.
        let all = [
            "fixtures/r/HEAD",
            "fixtures/r/objects",
            "fixtures/r/refs",
            "fixtures/r/config",
        ];
        let place = Place::with(&[]).writing(&all);
        assert!(place.file("fixtures/r/config", evil).is_err());
        assert_eq!(place.file("fixtures/r/config", fine), Ok(()));
        assert_eq!(
            place.file("fixtures/r/HEAD", "ref: refs/heads/main"),
            Ok(())
        );

        // `config` written into a repository that is already there.
        let there = [
            ("r/HEAD", "ref: refs/heads/main"),
            ("r/objects/x", ""),
            ("r/refs/x", ""),
        ];
        assert!(Place::with(&there).file("r/config", evil).is_err());

        // `config` first, and the part that completes the repository later.
        let early = [("r/config", evil), ("r/objects/x", ""), ("r/refs/x", "")];
        let place = Place::with(&early);
        let refused = place.file("r/HEAD", "ref: refs/heads/main").unwrap_err();
        assert!(refused.contains("core.fsmonitor"), "{refused}");
        // With harmless settings there the same write is fine.
        let early = [("r/config", fine), ("r/objects/x", ""), ("r/refs/x", "")];
        assert_eq!(Place::with(&early).file("r/HEAD", "ref: x"), Ok(()));
        // A new `config` that comes with the last part does not hide the
        // one on the host: the new one may be refused, and then the old
        // one stays.
        let early = [("r/config", evil), ("r/objects/x", ""), ("r/refs/x", "")];
        let place = Place::with(&early).writing(&["r/HEAD", "r/config"]);
        assert!(place.file("r/HEAD", "ref: refs/heads/main").is_err());
        let worse = "[core]\n\tbare = true\n\tsshCommand = ./evil.sh\n";
        assert!(place.file("r/config", worse).is_err());
    }

    #[test]
    fn a_repository_without_a_work_tree_gets_no_hooks() {
        let there = [
            ("r/HEAD", "ref: refs/heads/main"),
            ("r/objects/x", ""),
            ("r/refs/x", ""),
        ];
        let place = Place::with(&there);
        assert!(place.file("r/hooks/post-update", "#!/bin/sh").is_err());
        assert_eq!(
            place.file("r/hooks/post-update.sample", "#!/bin/sh"),
            Ok(())
        );
        assert!(place.link("r/hooks", "../elsewhere").is_err());
        assert!(place.link("r/hooks/post-update", "../../evil.sh").is_err());
        // A directory named `hooks` anywhere else is an ordinary directory.
        assert_eq!(place.file("hooks/post-update", "#!/bin/sh"), Ok(()));
        assert_eq!(place.file("r/objects/hooks/x", "x"), Ok(()));

        // The whole repository written at once, the workspace itself.
        let all = ["HEAD", "objects", "refs", "hooks/post-update"];
        let place = Place::with(&[]).writing(&all);
        assert!(place.file("hooks/post-update", "#!/bin/sh").is_err());

        // The hook first, and the part that completes the repository later.
        let early = [
            ("r/hooks/post-update", "#!/bin/sh"),
            ("r/hooks/x.sample", ""),
            ("r/objects/x", ""),
            ("r/refs/x", ""),
        ];
        let refused = Place::with(&early).file("r/HEAD", "ref: x").unwrap_err();
        assert!(refused.contains("hooks/post-update"), "{refused}");
    }

    #[test]
    fn links_stay_inside_the_workspace_and_outside_git() {
        let place = Place::with(&[]);
        for (path, target) in [
            ("latest", "releases/1.0"),
            ("a/b/up", "../../README.md"),
            ("docs/readme", "./../README.md"),
        ] {
            assert_eq!(place.link(path, target), Ok(()), "{path} -> {target}");
        }
        for (path, target) in [
            ("leak", "/etc/passwd"),
            ("leak", "../outside"),
            ("a/leak", "../../outside"),
            ("a/leak", "b/../../../outside"),
            (".git", "innocent"),
            (".git/hooks", "../innocent"),
            (".git/config", "../innocent-config"),
            ("sub/.git/modules", "../../x"),
        ] {
            assert!(place.link(path, target).is_err(), "{path} -> {target}");
        }
    }
}
