//! Files outside `.git` that a tool on the host acts on by itself.
//!
//! [`super::export_check`] refuses what git would run from inside a `.git`
//! directory. Nobody reviews that place, so those writes are never made.
//!
//! The files here are different. An editor, a shell or a hook also acts on
//! them with nobody deciding, but they are part of the project and a program
//! can have a good reason to change them. So they are not refused. They are
//! pointed out, and who uses the workspace decides what that means:
//!
//! - a workspace that a person reviews shows them first, with the reason
//!   ([`super::hold::Held`]),
//! - a workspace that nobody reviews does not take them
//!   ([`super::fs::Unreviewed`]).
//!
//! What is here:
//!
//! - files that an editor, direnv, a tool that picks versions, a package
//!   manager or cargo reads by itself and takes programs to run from,
//! - the places where the usual tools for git hooks keep the hooks, and the
//!   directory that `core.hooksPath` of the repository names,
//! - files that the `.envrc` on the host loads, such as `flake.nix`,
//! - the start files and settings of the account, when the workspace is in
//!   the home directory.
//!
//! What is not here: a file that runs when a person builds or tests, such
//! as a Makefile, and a file that runs somewhere else after a push, such as
//! a workflow for CI. A person decides to build and to push, and sees the
//! change before.
//!
//! This is a list of known cases. It is not complete and cannot be.

use cap_std::fs::Dir;

/// A workspace, as far as this module has to know it.
pub struct Place<'a> {
    /// The names in the path of the workspace on the host.
    pub root: &'a [String],
    /// The names in the path of the home directory, if it is known.
    pub home: Option<&'a [String]>,
    pub dir: &'a Dir,
}

const DIRENV: &str = "direnv loads it when a shell enters the directory";
const VSCODE: &str = "VS Code acts on it when the folder is opened";
const JETBRAINS: &str = "a JetBrains IDE acts on it when the project is opened";
const ZED: &str = "Zed acts on it when the folder is opened";
const VIM: &str = "Vim or Neovim can run it when started in the directory";
const EMACS: &str = "Emacs acts on it when a file in the directory is opened";
const HOOKS: &str = "a git hook on the host can run what is in it at the next commit";
const SUBMODULES: &str = "git reads it by itself and fetches from the places it names";
const PACKAGES: &str = "the package manager takes programs to run from it";
const VERSIONS: &str = "mise or asdf acts on it when a shell enters the directory";
const CARGO: &str = "cargo and rust-analyzer take programs to run from it";
const ACCOUNT: &str = "your account starts with it or takes its settings from it";

/// A file or directory with one of these names, in any directory.
const BY_NAME: &[(&[&str], &str)] = &[
    (&[".envrc"], DIRENV),
    (&[".vscode", ".devcontainer"], VSCODE),
    (&[".idea"], JETBRAINS),
    (&[".zed"], ZED),
    (&[".nvim.lua", ".nvimrc", ".exrc"], VIM),
    (&[".dir-locals.el", ".dir-locals-2.el"], EMACS),
    (
        &[
            ".husky",
            ".githooks",
            ".pre-commit-config.yaml",
            "lefthook.yml",
            ".lefthook.yml",
            "lefthook-local.yml",
            ".lefthook-local.yml",
        ],
        HOOKS,
    ),
    (&[".gitmodules"], SUBMODULES),
    (&[".npmrc", ".yarnrc", ".yarnrc.yml"], PACKAGES),
    (&["mise.toml", ".mise.toml", ".tool-versions"], VERSIONS),
];

/// A file with the second name in a directory with the first name. The
/// directory alone counts too when it is the end of the path: a link in its
/// place would make any other directory the one that is read.
const BY_TWO_NAMES: &[(&str, &str, &str)] = &[
    (".cargo", "config.toml", CARGO),
    (".cargo", "config", CARGO),
];

/// Names directly in the home directory.
const AT_HOME: &[&str] = &[
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".bash_logout",
    ".bash_aliases",
    ".profile",
    ".zshrc",
    ".zshenv",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".xprofile",
    ".xinitrc",
    ".xsessionrc",
    ".pam_environment",
    ".inputrc",
    ".direnvrc",
    ".gitconfig",
    ".tmux.conf",
    ".vimrc",
    ".vim",
    ".emacs",
    ".emacs.d",
    ".ssh",
    ".gnupg",
    ".config",
    "Library",
];

const AT_HOME_TWO_NAMES: &[(&str, &str)] = &[(".local", "bin")];

/// Largest file that is read to decide about another one.
const MAX_READ: u64 = 256 * 1024;

fn is(name: &str, wanted: &str) -> bool {
    name.eq_ignore_ascii_case(wanted)
}

fn starts_with(names: &[&str], start: &[&str]) -> bool {
    names.len() >= start.len() && names.iter().zip(start).all(|(a, b)| is(a, b))
}

impl Place<'_> {
    /// Says why a tool on the host acts on the file at `path` by itself, if
    /// one does.
    pub fn sensitive(&self, path: &str) -> Option<String> {
        let own: Vec<&str> = path
            .split('/')
            .filter(|name| !name.is_empty() && *name != ".")
            .collect();
        if own.is_empty() || own.contains(&"..") {
            return None;
        }
        let root = self.root.iter().map(String::as_str);
        let full: Vec<&str> = root.chain(own.iter().copied()).collect();
        // Inside a `.git` directory the other module decides.
        if full.iter().any(|name| is(name, ".git")) {
            return None;
        }
        if self.at_home(&full) {
            return Some(ACCOUNT.into());
        }
        if let Some(why) = by_name(&full) {
            return Some(why.into());
        }
        self.among_the_hooks(&own)
            .or_else(|| self.loaded_by_envrc(&own))
    }

    fn at_home(&self, full: &[&str]) -> bool {
        let Some(home) = self.home else {
            return false;
        };
        let home: Vec<&str> = home.iter().map(String::as_str).collect();
        if home.is_empty() || !starts_with(full, &home) {
            return false;
        }
        match &full[home.len()..] {
            [] => false,
            [first, rest @ ..] => {
                AT_HOME.iter().any(|name| is(first, name))
                    || AT_HOME_TWO_NAMES.iter().any(|(a, b)| {
                        is(first, a) && rest.first().is_none_or(|second| is(second, b))
                    })
            }
        }
    }

    fn small_text(&self, path: &str) -> Option<String> {
        let metadata = self.dir.metadata(path).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_READ {
            return None;
        }
        String::from_utf8(self.dir.read(path).ok()?).ok()
    }

    /// The directory that `core.hooksPath` of the repository names, and the
    /// directories above it: a link in the place of one of those moves the
    /// hooks.
    fn among_the_hooks(&self, own: &[&str]) -> Option<String> {
        let named = hooks_path(&self.small_text(".git/config")?)?;
        let names: Vec<&str> = named
            .split('/')
            .filter(|name| !name.is_empty() && *name != ".")
            .collect();
        let root: Vec<&str> = self.root.iter().map(String::as_str).collect();
        let names = match named.starts_with('/') {
            true if starts_with(&names, &root) => &names[root.len()..],
            // A directory outside the workspace cannot be written.
            true => return None,
            false => &names[..],
        };
        if names.is_empty() || names.contains(&"..") || names[0].starts_with('~') {
            return None;
        }
        (starts_with(own, names) || starts_with(names, own)).then(|| {
            format!(
                "git runs the files in `{}` as hooks, by `core.hooksPath` of this repository",
                names.join("/")
            )
        })
    }

    /// A file that an `.envrc` on the host loads. direnv asks again when
    /// the `.envrc` itself changes, but not when such a file does.
    fn loaded_by_envrc(&self, own: &[&str]) -> Option<String> {
        for depth in (0..own.len()).rev() {
            let directory = own[..depth].join("/");
            let envrc = match depth {
                0 => ".envrc".to_string(),
                _ => format!("{directory}/.envrc"),
            };
            let Some(text) = self.small_text(&envrc) else {
                continue;
            };
            let below = own[depth..].join("/");
            if loaded_files(&text).contains(&below) {
                return Some(format!(
                    "`{envrc}` on the host loads it, and direnv does that when a shell enters \
                     the directory"
                ));
            }
        }
        None
    }
}

fn by_name(full: &[&str]) -> Option<&'static str> {
    // What is below `node_modules` is the content of packages. A tool acts
    // on such a file only when it is started in that very directory.
    if full.iter().any(|name| is(name, "node_modules")) {
        return None;
    }
    for (index, name) in full.iter().enumerate() {
        for (names, why) in BY_NAME {
            if names.iter().any(|wanted| is(name, wanted)) {
                return Some(why);
            }
        }
        if name.to_ascii_lowercase().ends_with(".code-workspace") {
            return Some(VSCODE);
        }
        for (first, second, why) in BY_TWO_NAMES {
            let next = full.get(index + 1);
            if is(name, first) && next.is_none_or(|next| is(next, second)) {
                return Some(why);
            }
        }
    }
    None
}

/// The value of `core.hooksPath` in the text of a git settings file. This
/// is not a check, so it reads the file loosely.
fn hooks_path(config: &str) -> Option<String> {
    let mut in_core = false;
    let mut found = None;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_core = line.to_ascii_lowercase().starts_with("[core]");
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if in_core && key.trim().eq_ignore_ascii_case("hookspath") {
            found = Some(value.trim().trim_matches('"').to_string());
        }
    }
    found.filter(|value| !value.is_empty())
}

/// The files that the text of an `.envrc` loads, as far as the usual ways
/// to write one show them. The paths are as written, from the directory of
/// the `.envrc`.
fn loaded_files(envrc: &str) -> Vec<String> {
    let flake = ["flake.nix", "flake.lock"];
    let nix = ["shell.nix", "default.nix"];
    let mut files: Vec<&str> = Vec::new();
    for line in envrc.lines() {
        let mut words = line
            .split_whitespace()
            .take_while(|word| !word.starts_with('#'))
            .map(|word| word.trim_matches(['"', '\'']));
        let (first, second) = (words.next(), words.next());
        match (first, second) {
            (Some("use"), Some("capos")) | (Some("use_capos"), _) => files.push("capos.toml"),
            (Some("use"), Some("flake")) => match words.next() {
                None | Some(".") => files.extend(flake),
                Some(named) if named.starts_with(".#") => files.extend(flake),
                // A flake somewhere else.
                Some(_) => {}
            },
            (Some("use_flake"), None | Some(".")) => files.extend(flake),
            (Some("use"), Some("nix")) => match words.next() {
                Some(named) if !named.starts_with('-') => files.push(named),
                _ => files.extend(nix),
            },
            (Some("use_nix"), None) => files.extend(nix),
            (Some("use_nix"), Some(named)) if !named.starts_with('-') => files.push(named),
            (Some("dotenv" | "dotenv_if_exists"), named) => files.push(named.unwrap_or(".env")),
            (
                Some(
                    "source_env"
                    | "source_env_if_exists"
                    | "source"
                    | "."
                    | "watch_file"
                    | "nix_direnv_watch_file",
                ),
                Some(named),
            ) => {
                files.push(named);
                files.extend(words);
            }
            _ => {}
        }
    }
    files
        .into_iter()
        .map(|named| named.trim_start_matches("./"))
        .filter(|named| !named.is_empty() && !named.starts_with(['/', '~']))
        .filter(|named| !named.contains('$') && !named.split('/').any(|name| name == ".."))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use cap_std::ambient_authority;

    use super::*;

    /// A workspace at `/home/u/project` with the given files in it.
    struct Tree {
        temp: tempfile::TempDir,
        root: Vec<String>,
    }

    impl Tree {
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
            }
        }

        fn at(mut self, root: &[&str]) -> Self {
            self.root = root.iter().map(|name| name.to_string()).collect();
            self
        }

        fn sensitive(&self, path: &str) -> Option<String> {
            let dir = Dir::open_ambient_dir(self.temp.path(), ambient_authority()).unwrap();
            let home = ["home", "u"].map(String::from);
            let place = Place {
                root: &self.root,
                home: Some(&home),
                dir: &dir,
            };
            place.sensitive(path)
        }
    }

    #[test]
    fn ordinary_work_is_not_sensitive() {
        let tree = Tree::with(&[]);
        for path in [
            "src/main.rs",
            "Makefile",
            "build.rs",
            "package.json",
            "flake.nix",
            "Cargo.toml",
            ".github/workflows/ci.yml",
            ".gitignore",
            ".cargo/registry/index",
            "docs/vscode/settings.json",
            "config.toml",
            ".bashrc",
            ".config/tool.toml",
            // The other module decides about these.
            ".git/config",
            ".git/hooks/pre-commit",
            "sub/.git/modules/x/.envrc",
        ] {
            assert_eq!(tree.sensitive(path), None, "{path}");
        }
    }

    #[test]
    fn files_that_tools_act_on_by_themselves_are_sensitive() {
        let tree = Tree::with(&[]);
        for (path, who) in [
            (".envrc", "direnv"),
            ("services/api/.envrc", "direnv"),
            (".vscode/settings.json", "VS Code"),
            (".vscode/tasks.json", "VS Code"),
            (".VSCode/tasks.json", "VS Code"),
            // The directory itself: a link there moves all of it.
            (".vscode", "VS Code"),
            ("app.code-workspace", "VS Code"),
            (".devcontainer/devcontainer.json", "VS Code"),
            (".idea/workspace.xml", "JetBrains"),
            (".zed/tasks.json", "Zed"),
            (".nvim.lua", "Neovim"),
            (".dir-locals.el", "Emacs"),
            (".husky/pre-commit", "git hook"),
            (".githooks/pre-push", "git hook"),
            (".pre-commit-config.yaml", "git hook"),
            ("lefthook.yml", "git hook"),
            (".gitmodules", "git reads it"),
            (".npmrc", "package manager"),
            ("web/.yarnrc.yml", "package manager"),
            (".tool-versions", "mise or asdf"),
            ("mise.toml", "mise or asdf"),
            (".cargo/config.toml", "cargo"),
            ("crates/x/.cargo/config", "cargo"),
            (".cargo", "cargo"),
        ] {
            let why = tree.sensitive(path);
            assert!(
                why.as_deref().is_some_and(|why| why.contains(who)),
                "{path}: {why:?}"
            );
        }
        // The content of packages is not.
        for path in [
            "node_modules/pkg/.npmrc",
            "node_modules/pkg/.vscode/settings.json",
            "web/node_modules/@scope/pkg/.envrc",
        ] {
            assert_eq!(tree.sensitive(path), None, "{path}");
        }
        // A workspace that is such a directory knows where it is.
        let inside = Tree::with(&[]).at(&["home", "u", "project", ".vscode"]);
        assert!(inside.sensitive("settings.json").is_some());
    }

    #[test]
    fn the_directory_that_git_takes_its_hooks_from_is_sensitive() {
        let config =
            "[core]\n\tbare = false\n\thooksPath = tools/hooks\n[remote \"o\"]\n\turl = x\n";
        let tree = Tree::with(&[(".git/config", config)]);
        let why = tree.sensitive("tools/hooks/pre-commit").unwrap();
        assert!(why.contains("core.hooksPath"), "{why}");
        assert!(tree.sensitive("tools/hooks").is_some());
        assert!(
            tree.sensitive("tools").is_some(),
            "a link there moves the hooks"
        );
        assert_eq!(tree.sensitive("tools/build.sh"), None);
        assert_eq!(tree.sensitive("other/hooks/pre-commit"), None);

        // Named from the root of the file system.
        let config = "[core]\n\thookspath = \"/home/u/project/h\"\n";
        let tree = Tree::with(&[(".git/config", config)]);
        assert!(tree.sensitive("h/pre-commit").is_some());
        assert_eq!(tree.sensitive("g/pre-commit"), None);
        let config = "[core]\n\thooksPath = /usr/share/hooks\n";
        let tree = Tree::with(&[(".git/config", config)]);
        assert_eq!(tree.sensitive("usr/share/hooks/x"), None);
    }

    #[test]
    fn what_the_envrc_on_the_host_loads_is_sensitive() {
        let tree = Tree::with(&[
            (
                ".envrc",
                "# comment\nuse flake\nuse capos\ndotenv_if_exists .env.local\n",
            ),
            (
                "sub/.envrc",
                "source_env ../common.sh\nuse nix\nwatch_file a.txt ./b/c.txt\n",
            ),
            ("plain/.envrc", "export FOO=bar\n"),
        ]);
        for path in [
            "capos.toml",
            "flake.nix",
            "flake.lock",
            ".env.local",
            "sub/shell.nix",
            "sub/default.nix",
            "sub/a.txt",
            "sub/b/c.txt",
        ] {
            let why = tree.sensitive(path);
            assert!(
                why.as_deref().is_some_and(|why| why.contains("direnv")),
                "{path}: {why:?}"
            );
        }
        for path in [
            "sub/flake.nix",
            "plain/flake.nix",
            "shell.nix",
            ".env",
            "common.sh",
            "other/flake.nix",
        ] {
            assert_eq!(tree.sensitive(path), None, "{path}");
        }
        // With no `.envrc`, a flake is ordinary work.
        assert_eq!(Tree::with(&[]).sensitive("flake.nix"), None);
    }

    #[test]
    fn the_start_files_of_the_account_are_sensitive() {
        let home = Tree::with(&[]).at(&["home", "u"]);
        for path in [
            ".bashrc",
            ".zshrc",
            ".profile",
            ".ssh/authorized_keys",
            ".ssh/config",
            ".gitconfig",
            ".config/fish/config.fish",
            ".config/systemd/user/x.service",
            ".local/bin/git",
            ".local",
            "Library/LaunchAgents/x.plist",
        ] {
            let why = home.sensitive(path);
            assert!(
                why.as_deref().is_some_and(|why| why.contains("account")),
                "{path}: {why:?}"
            );
        }
        for path in [
            "notes.txt",
            "code/x/.bashrc",
            ".local/share/data",
            ".cache/x",
        ] {
            assert_eq!(home.sensitive(path), None, "{path}");
        }
        // A workspace inside such a directory.
        let fish = Tree::with(&[]).at(&["home", "u", ".config", "fish"]);
        assert!(fish.sensitive("config.fish").is_some());
        // Another account's home is not known here.
        let other = Tree::with(&[]).at(&["home", "v"]);
        assert_eq!(other.sensitive(".bashrc"), None);
    }
}
