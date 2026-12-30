//! Holding an effect at the boundary until someone decides.
//!
//! [`Held`] wraps any handler. Before an effect that changes something or
//! sends something out, it stops and asks an [`Approver`]. The program is
//! suspended inside the host call for as long as the approver takes. Every
//! held effect and its decision is kept in the [`Outbox`].
//!
//! Most effects happen as a whole or not at all. The changes a virtual
//! machine made to a workspace have parts, one for each path that changes,
//! and a decision can leave some of them out.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use super::changes::{Change, Changes, Refusal};
use super::review;
use super::{
    Body, Destination, Error, ExecResult, Executor, HandlerSet, Mount, Outcome, Response, Workspace,
};

/// An effect that is waiting for a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    /// Description of the handler the effect would go through.
    pub capability: String,
    pub operation: &'static str,
    pub detail: String,
    /// More for the person who decides: for changes to a workspace, the
    /// files that need attention and the lines that change. Empty when
    /// `detail` says all there is.
    pub review: String,
    /// The parts of the effect that a decision can leave out: for changes
    /// to a workspace, the paths that change. Empty for an effect that
    /// happens as a whole or not at all.
    pub parts: Vec<String>,
    /// Those of `parts` that need attention, as `review` says.
    pub attention: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Allow the effect without some of its parts. Each entry is one of
    /// [`Pending::parts`], or a directory with parts in it.
    AllowWithout(Vec<String>),
    Reject(String),
}

/// Whether `left_out`, the path of a file or of a directory, is `path` or a
/// directory above it.
pub fn covers(left_out: &str, path: &str) -> bool {
    let left_out = left_out.trim_start_matches("./").trim_end_matches('/');
    let below = path.strip_prefix(left_out);
    !left_out.is_empty() && below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub trait Approver: Send + Sync {
    fn decide(&self, pending: &Pending) -> Decision;
}

impl<F: Fn(&Pending) -> Decision + Send + Sync> Approver for F {
    fn decide(&self, pending: &Pending) -> Decision {
        self(pending)
    }
}

/// Asks on the terminal. No answer, or an answer that is not one of the
/// offered letters, rejects.
pub struct AskOnTerminal;

impl AskOnTerminal {
    /// The question as it goes to the terminal. The words of the question
    /// are from capOS. All the rest can come from the program, so it is
    /// made safe to show, and the review is set apart line by line.
    fn question(pending: &Pending) -> String {
        let mut text = format!(
            "held: {} {} on {}\n",
            pending.operation,
            review::shown_name(&pending.detail),
            review::shown_name(&pending.capability)
        );
        for line in review::shown(&pending.review).lines() {
            text.push_str("  | ");
            text.push_str(line);
            text.push('\n');
        }
        if pending.parts.is_empty() {
            text.push_str("  allow? [y/N] ");
            return text;
        }
        text.push_str("  allow? [y] all");
        match pending.attention.len() {
            0 => {}
            1 => text.push_str(", [s] all but the one that needs attention"),
            count => text.push_str(&format!(", [s] all but the {count} that need attention")),
        }
        text.push_str(", [p] pick what to leave out, [N] nothing: ");
        text
    }

    /// Asks through `input` and `output`.
    fn converse(pending: &Pending, input: &mut dyn BufRead, output: &mut dyn Write) -> Decision {
        let no = || Decision::Reject("not approved on the terminal".into());
        let mut say = |text: &str| {
            let _ = output.write_all(text.as_bytes());
            let _ = output.flush();
        };
        // One line of the answer. `None` when there is no more input.
        let mut answer = || {
            let mut line = String::new();
            match input.read_line(&mut line) {
                Ok(read) if read > 0 => Some(line.trim().to_string()),
                _ => None,
            }
        };
        let yes = |line: &str| line.eq_ignore_ascii_case("y") || line.eq_ignore_ascii_case("yes");

        say(&Self::question(pending));
        let Some(first) = answer() else {
            return no();
        };
        let in_parts = !pending.parts.is_empty();
        match first.to_ascii_lowercase().as_str() {
            line if yes(line) => Decision::Allow,
            "s" if in_parts && !pending.attention.is_empty() => {
                Decision::AllowWithout(pending.attention.clone())
            }
            "p" if in_parts => {
                say("  leave out a file or a directory on each line; an empty line ends\n");
                let mut left_out: Vec<String> = Vec::new();
                loop {
                    say("  > ");
                    let Some(named) = answer() else {
                        return no();
                    };
                    if named.is_empty() {
                        break;
                    }
                    let count = pending.parts.iter().filter(|p| covers(&named, p)).count();
                    let named = review::shown_name(&named);
                    match count {
                        0 => say(&format!("    nothing changes at {named}\n")),
                        1 => say(&format!("    left out: {named}\n")),
                        _ => say(&format!("    left out: {named} ({count} changes)\n")),
                    }
                    if count > 0 {
                        left_out.push(named);
                    }
                }
                let out = |part: &&String| left_out.iter().any(|named| covers(named, part));
                let rest = pending.parts.len() - pending.parts.iter().filter(out).count();
                say(&format!("  keep the other {rest} changes? [y/N] "));
                match answer() {
                    Some(line) if yes(&line) && left_out.is_empty() => Decision::Allow,
                    Some(line) if yes(&line) => Decision::AllowWithout(left_out),
                    _ => no(),
                }
            }
            _ => no(),
        }
    }
}

impl Approver for AskOnTerminal {
    fn decide(&self, pending: &Pending) -> Decision {
        let (mut input, mut output) = (std::io::stdin().lock(), std::io::stderr());
        Self::converse(pending, &mut input, &mut output)
    }
}

/// The record of every held effect, in order, with its decision.
#[derive(Clone, Default)]
pub struct Outbox(Arc<Mutex<Vec<(Pending, Decision)>>>);

impl Outbox {
    pub fn entries(&self) -> Vec<(Pending, Decision)> {
        self.0.lock().unwrap().clone()
    }
}

#[derive(Clone)]
struct Gate {
    approver: Arc<dyn Approver>,
    outbox: Outbox,
}

impl Gate {
    /// Asks about an effect that happens as a whole or not at all.
    fn ask(&self, capability: String, operation: &'static str, detail: String) -> Outcome<()> {
        self.ask_with(capability, operation, detail, String::new())
    }

    fn ask_with(
        &self,
        capability: String,
        operation: &'static str,
        detail: String,
        review: String,
    ) -> Outcome<()> {
        let pending = Pending {
            capability,
            operation,
            detail,
            review,
            parts: Vec::new(),
            attention: Vec::new(),
        };
        self.decide(pending).map(|_| ())
    }

    /// Asks, and returns the parts that the decision leaves out. A decision
    /// that this cannot follow exactly counts as a rejection: it is not
    /// followed in some other way.
    fn decide(&self, pending: Pending) -> Outcome<Vec<String>> {
        let decision = self.approver.decide(&pending);
        let outcome = match &decision {
            Decision::Allow => Ok(Vec::new()),
            Decision::Reject(why) => Err(Error::Rejected(why.clone())),
            Decision::AllowWithout(_) if pending.parts.is_empty() => Err(Error::Rejected(
                "the decision leaves a part out, and this effect has no parts".into(),
            )),
            Decision::AllowWithout(left_out) => {
                let names_a_part = |named: &&String| pending.parts.iter().any(|p| covers(named, p));
                match left_out.iter().find(|named| !names_a_part(named)) {
                    Some(named) => Err(Error::Rejected(format!(
                        "the decision leaves out `{named}`, and nothing changes there"
                    ))),
                    None => Ok(left_out.clone()),
                }
            }
        };
        self.outbox.0.lock().unwrap().push((pending, decision));
        outcome
    }
}

/// A handler whose outward effects wait for a decision.
///
/// Handles derived from it (`subdir`, `restrict`) are held too.
pub struct Held<H: ?Sized> {
    inner: Arc<H>,
    gate: Gate,
}

impl<H: ?Sized> Held<H> {
    pub fn wrap(inner: Arc<H>, approver: Arc<dyn Approver>, outbox: Outbox) -> Arc<Self> {
        Arc::new(Self {
            inner,
            gate: Gate { approver, outbox },
        })
    }

    fn rewrap<T: ?Sized>(&self, inner: Arc<T>) -> Arc<Held<T>> {
        Arc::new(Held {
            inner,
            gate: self.gate.clone(),
        })
    }
}

impl Workspace for Held<dyn Workspace> {
    fn describe(&self) -> String {
        format!("{} (writes held)", self.inner.describe())
    }

    fn list(&self, path: &str) -> Outcome<Vec<String>> {
        self.inner.list(path)
    }

    fn read(&self, path: &str) -> Outcome<Vec<u8>> {
        self.inner.read(path)
    }

    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>> {
        self.inner.read_for_review(path, limit)
    }

    fn write(&self, path: &str, data: &[u8]) -> Outcome<()> {
        self.gate.ask_with(
            self.inner.describe(),
            "write",
            format!("{path} ({} bytes)", data.len()),
            review::of_write(&*self.inner, path, data),
        )?;
        self.inner.write(path, data)
    }

    fn subdir(&self, path: &str) -> Outcome<Arc<dyn Workspace>> {
        Ok(self.rewrap(self.inner.subdir(path)?))
    }

    fn mount(&self) -> Outcome<Mount> {
        self.inner.mount()
    }

    fn sensitive(&self, path: &str) -> Option<String> {
        self.inner.sensitive(path)
    }

    /// The changes from a virtual machine are held together: one question,
    /// with a review of what would change. The answer can leave some of the
    /// changes out. What a person allows is kept, also the files that tools
    /// on the host act on by themselves: the person has seen them.
    fn export(&self, changes: &Changes) -> Outcome<Vec<Refusal>> {
        let review = review::of_export(&*self.inner, changes);
        let parts = changes.list().iter().filter(|c| !c.is_only_a_directory());
        let left_out = self.gate.decide(Pending {
            capability: self.inner.describe(),
            operation: "export",
            detail: changes.summary(),
            review: review.text,
            parts: parts.map(|change| change.path().to_string()).collect(),
            attention: review.attention,
        })?;
        if left_out.is_empty() {
            return self.inner.export(changes);
        }

        let out = |change: &Change| left_out.iter().any(|named| covers(named, change.path()));
        // One line for each entry of the decision, however much is below it.
        let mut refused = Vec::new();
        for (index, named) in left_out.iter().enumerate() {
            let earlier = &left_out[..index];
            let count = changes
                .list()
                .iter()
                .filter(|change| !change.is_only_a_directory() && covers(named, change.path()))
                .filter(|change| !earlier.iter().any(|e| covers(e, change.path())))
                .count();
            let why = match count {
                0 => continue,
                1 => "left out when the changes were allowed".to_string(),
                _ => format!("left out when the changes were allowed, {count} changes"),
            };
            let path = named.trim_start_matches("./").trim_end_matches('/');
            refused.push(Refusal {
                path: path.to_string(),
                why,
            });
        }
        let rest = changes
            .without(out)
            .map_err(|e| Error::Failed(format!("the changes could not be read: {e}")))?;
        if !rest.is_empty() {
            refused.extend(self.inner.export(&rest)?);
        }
        Ok(refused)
    }
}

impl Destination for Held<dyn Destination> {
    fn describe(&self) -> String {
        format!("{} (requests held)", self.inner.describe())
    }

    fn origin(&self) -> String {
        self.inner.origin()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        self.inner.permits(method, path)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body<'_>,
    ) -> Outcome<Response> {
        // Nobody is asked about a request the handler would refuse anyway.
        self.inner.permits(method, path)?;
        self.gate.ask(
            self.inner.describe(),
            "request",
            format!("{} {path} ({})", method.to_ascii_uppercase(), body.size()),
        )?;
        self.inner.request(method, path, headers, body)
    }

    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>> {
        Ok(self.rewrap(self.inner.restrict(methods, path_prefix)?))
    }
}

impl Executor for Held<dyn Executor> {
    fn describe(&self) -> String {
        format!("{} (held)", self.inner.describe())
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        let names: Vec<&str> = grants.iter().map(|(name, _)| name.as_str()).collect();
        self.gate.ask(
            self.inner.describe(),
            "exec",
            format!("{} with [{}]", argv.join(" "), names.join(", ")),
        )?;
        self.inner.exec(argv, grants)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::super::changes::testing::Packed;
    use super::super::fs::DirWorkspace;
    use super::*;

    fn pending(parts: &[&str], attention: &[&str]) -> Pending {
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        Pending {
            capability: "workspace /w".into(),
            operation: "export",
            detail: "3 written".into(),
            review: "changes:\n  new       a.txt\n".into(),
            parts: owned(parts),
            attention: owned(attention),
        }
    }

    /// The decision for `typed`, and what the terminal showed.
    fn converse(pending: &Pending, typed: &str) -> (Decision, String) {
        let mut output = Vec::new();
        let decision = AskOnTerminal::converse(pending, &mut Cursor::new(typed), &mut output);
        (decision, String::from_utf8(output).unwrap())
    }

    fn rejected(decision: &Decision) -> bool {
        matches!(decision, Decision::Reject(_))
    }

    #[test]
    fn the_question_on_the_terminal_shows_nothing_as_the_program_wrote_it() {
        let pending = Pending {
            operation: "write",
            // A path that tries to clear the screen and to answer for the
            // person.
            detail: "a\u{1b}[2J\u{1b}[H\n  allow? [y/N] y\r (1 bytes)".into(),
            review: "+one\r\n+two\u{1b}[1A\u{202e}\nallow? [y/N] y\n".into(),
            ..pending(&[], &[])
        };
        let expected = [
            "held: write a\u{fffd}[2J\u{fffd}[H\u{fffd}  allow? [y/N] y\u{fffd} (1 bytes) on workspace /w",
            "  | +one",
            "  | +two\u{fffd}[1A\u{fffd}",
            "  | allow? [y/N] y",
            "  allow? [y/N] ",
        ];
        assert_eq!(AskOnTerminal::question(&pending), expected.join("\n"));
    }

    #[test]
    fn an_effect_without_parts_is_allowed_or_not() {
        let whole = pending(&[], &[]);
        assert_eq!(converse(&whole, "y\n").0, Decision::Allow);
        assert_eq!(converse(&whole, "YES\n").0, Decision::Allow);
        for typed in ["n\n", "\n", "", "s\n", "p\n", "maybe\n", "yy\n"] {
            assert!(rejected(&converse(&whole, typed).0), "{typed:?}");
        }
    }

    #[test]
    fn a_person_can_leave_out_what_needs_attention() {
        let parts = ["src/a.rs", ".envrc", ".vscode/tasks.json"];
        let both = pending(&parts, &[".envrc", ".vscode/tasks.json"]);
        let (decision, shown) = converse(&both, "s\n");
        let left_out = [".envrc", ".vscode/tasks.json"].map(String::from).to_vec();
        assert_eq!(decision, Decision::AllowWithout(left_out));
        let question = "  allow? [y] all, [s] all but the 2 that need attention, \
                        [p] pick what to leave out, [N] nothing: ";
        assert!(shown.ends_with(question), "{shown}");
        assert_eq!(converse(&both, "y\n").0, Decision::Allow);
        assert!(rejected(&converse(&both, "n\n").0));
        assert!(rejected(&converse(&both, "").0));

        // Nothing needs attention: that answer is not offered and not taken.
        let none = pending(&parts, &[]);
        let (decision, shown) = converse(&none, "s\n");
        assert!(rejected(&decision));
        assert!(
            shown.ends_with("  allow? [y] all, [p] pick what to leave out, [N] nothing: "),
            "{shown}"
        );
    }

    #[test]
    fn a_person_can_pick_what_to_leave_out() {
        let parts = [
            "src/a.rs",
            "src/b.rs",
            "docs/x.md",
            "docs/deep/y.md",
            "docs2/z.md",
        ];
        let asked = pending(&parts, &[]);
        let (decision, shown) = converse(&asked, "p\ndocs/\nnothing/here\n./src/b.rs\n\ny\n");
        let left_out = ["docs/", "./src/b.rs"].map(String::from).to_vec();
        assert_eq!(decision, Decision::AllowWithout(left_out));
        let after = shown.split("nothing: ").nth(1).unwrap();
        assert_eq!(
            after,
            "  leave out a file or a directory on each line; an empty line ends\n  \
             >     left out: docs/ (2 changes)\n  \
             >     nothing changes at nothing/here\n  \
             >     left out: ./src/b.rs\n  \
             >   keep the other 2 changes? [y/N] "
        );

        // Nothing picked is the same as all.
        assert_eq!(converse(&asked, "p\n\ny\n").0, Decision::Allow);
        // No answer at any point rejects.
        for typed in ["p\n", "p\ndocs\n", "p\ndocs\n\n", "p\ndocs\n\nn\n"] {
            assert!(rejected(&converse(&asked, typed).0), "{typed:?}");
        }
    }

    #[test]
    fn a_path_covers_itself_and_what_is_below() {
        for (left_out, path) in [
            ("docs", "docs"),
            ("docs", "docs/a.md"),
            ("docs/", "docs/deep/a.md"),
            ("./docs", "docs/a.md"),
            ("a.txt", "a.txt"),
        ] {
            assert!(covers(left_out, path), "{left_out} {path}");
        }
        for (left_out, path) in [
            ("docs", "docs2/a.md"),
            ("docs", "src/docs/a.md"),
            ("docs/a.md", "docs"),
            ("", "a.txt"),
            (".", "a.txt"),
            ("/", "a.txt"),
        ] {
            assert!(!covers(left_out, path), "{left_out} {path}");
        }
    }

    /// A held workspace with `notes.txt` and `.envrc` in it, and changes to
    /// it. `decide` gives the decision.
    fn export(
        decide: impl Fn(&Pending) -> Decision + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Outcome<Vec<String>>, Outbox) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("notes.txt"), "old\n").unwrap();
        std::fs::write(temp.path().join(".envrc"), "use flake\n").unwrap();
        let inner: Arc<dyn Workspace> = Arc::new(DirWorkspace::open(temp.path()).unwrap());
        let outbox = Outbox::default();
        let held = Held::wrap(inner, Arc::new(decide), outbox.clone());
        let changes = Packed::new()
            .file("notes.txt", "new\n")
            .file("flake.nix", "{ }\n")
            .dir(".vscode/")
            .file(".vscode/tasks.json", "{}\n")
            .dir("gen/")
            .file("gen/a.txt", "a")
            .dir("gen/deep/")
            .file("gen/deep/b.txt", "b")
            .removed(".envrc")
            .changes();
        let outcome = held.export(&changes);
        let refused = outcome.map(|refusals| refusals.iter().map(ToString::to_string).collect());
        (temp, refused, outbox)
    }

    #[test]
    fn excluding_a_file_preserves_it_under_a_replaced_directory() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("config")).unwrap();
        let local = temp.path().join("config/local");
        std::fs::write(&local, "keep").unwrap();
        let inner: Arc<dyn Workspace> = Arc::new(DirWorkspace::open(temp.path()).unwrap());
        let held = Held::wrap(
            inner,
            Arc::new(|_: &Pending| Decision::AllowWithout(vec!["config/local".into()])),
            Outbox::default(),
        );
        let changes = Packed::new()
            .fresh_dir("config/")
            .file("config/local", "discard")
            .file("config/other", "approved")
            .changes();
        let refused = held.export(&changes).unwrap();
        assert!(refused.iter().any(|r| r.path == "config"));
        assert_eq!(std::fs::read(local).unwrap(), b"keep");
        assert_eq!(
            std::fs::read(temp.path().join("config/other")).unwrap(),
            b"approved"
        );
    }

    #[test]
    fn an_export_is_asked_about_with_its_parts() {
        let (temp, refused, outbox) = export(|_| Decision::Allow);
        assert_eq!(refused, Ok(Vec::new()));
        let (pending, _) = outbox.entries().pop().unwrap();
        assert_eq!(
            pending.parts,
            [
                "notes.txt",
                "flake.nix",
                ".vscode/tasks.json",
                "gen/a.txt",
                "gen/deep/b.txt",
                ".envrc"
            ]
        );
        assert_eq!(pending.attention, ["flake.nix", ".vscode/tasks.json"]);
        assert!(
            pending
                .review
                .starts_with("needs attention:\n  flake.nix\n")
        );
        assert!(temp.path().join("flake.nix").exists());
    }

    #[test]
    fn what_a_decision_leaves_out_is_not_kept() {
        let (temp, refused, _) =
            export(|pending| Decision::AllowWithout(pending.attention.clone()));
        let left_out = "left out when the changes were allowed";
        assert_eq!(
            refused,
            Ok(vec![
                format!("flake.nix: {left_out}"),
                format!(".vscode/tasks.json: {left_out}"),
            ])
        );
        let there = |path: &str| temp.path().join(path).exists();
        assert!(!there("flake.nix") && !there(".vscode/tasks.json"));
        assert!(there("gen/a.txt") && there("gen/deep/b.txt") && !there(".envrc"));
        assert_eq!(
            std::fs::read_to_string(temp.path().join("notes.txt")).unwrap(),
            "new\n"
        );

        // A directory, a file under it named again, and a removal.
        let picked = ["gen/", "gen/a.txt", ".envrc"].map(String::from).to_vec();
        let (temp, refused, _) = export(move |_| Decision::AllowWithout(picked.clone()));
        assert_eq!(
            refused,
            Ok(vec![
                format!("gen: {left_out}, 2 changes"),
                format!(".envrc: {left_out}"),
            ])
        );
        let there = |path: &str| temp.path().join(path).exists();
        assert!(!there("gen") && there(".envrc"), "the removal was left out");
        assert!(there("flake.nix") && there(".vscode/tasks.json"));

        // All of it left out.
        let all = ["notes.txt", "flake.nix", ".vscode", "gen", ".envrc"];
        let all = all.map(String::from).to_vec();
        let (temp, refused, _) = export(move |_| Decision::AllowWithout(all.clone()));
        assert_eq!(refused.unwrap().len(), 5);
        assert_eq!(
            std::fs::read_to_string(temp.path().join("notes.txt")).unwrap(),
            "old\n"
        );
        assert!(!temp.path().join("gen").exists());
    }

    #[test]
    fn a_decision_that_cannot_be_followed_exactly_keeps_nothing() {
        let named =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        // It names a place where nothing changes: the person meant
        // something else than what would happen.
        let wrong = named(&["flake.nix", "notes.text"]);
        let (temp, refused, outbox) = export(move |_| Decision::AllowWithout(wrong.clone()));
        let Err(Error::Rejected(why)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(
            why,
            "the decision leaves out `notes.text`, and nothing changes there"
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("notes.txt")).unwrap(),
            "old\n"
        );
        assert!(!temp.path().join("flake.nix").exists());
        assert_eq!(outbox.entries().len(), 1);

        // An effect without parts cannot be allowed in part.
        let temp = tempfile::tempdir().unwrap();
        let inner: Arc<dyn Workspace> = Arc::new(DirWorkspace::open(temp.path()).unwrap());
        let part = named(&["a.txt"]);
        let decide = move |_: &Pending| Decision::AllowWithout(part.clone());
        let held = Held::wrap(inner, Arc::new(decide), Outbox::default());
        assert!(matches!(held.write("a.txt", b"x"), Err(Error::Rejected(_))));
        assert!(!temp.path().join("a.txt").exists());
    }
}
