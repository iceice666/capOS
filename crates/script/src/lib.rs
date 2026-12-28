//! A small command language for exercising capabilities.
//!
//! The probe guest interprets it, so it stands in for the short programs a
//! model writes on each tool call. The host reads the same text with
//! [`predict`] to list the capabilities a script will ask for before it runs.
//! The prediction is for the person who grants authority. It is not the
//! security boundary: the host enforces the handlers at run time whether the
//! prediction is right or wrong.
//!
//! ```text
//! # one command per line
//! list     <workspace> <path>
//! read     <workspace> <path>
//! write    <workspace> <path> <text...>
//! readonly <workspace> as <new-name>
//! subdir   <workspace> <path> as <new-name>
//! get      <destination> <path>
//! post     <destination> <path> <text...>
//! restrict <destination> <METHOD[,METHOD...]> <prefix> as <new-name>
//! exec     <executor> [with <name>[,<name>...]] -- <argv...>
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    List {
        workspace: String,
        path: String,
    },
    Read {
        workspace: String,
        path: String,
    },
    Write {
        workspace: String,
        path: String,
        text: String,
    },
    ReadOnly {
        workspace: String,
        new: String,
    },
    Subdir {
        workspace: String,
        path: String,
        new: String,
    },
    Get {
        destination: String,
        path: String,
    },
    Post {
        destination: String,
        path: String,
        text: String,
    },
    Restrict {
        destination: String,
        methods: Vec<String>,
        prefix: String,
        new: String,
    },
    Exec {
        executor: String,
        grants: Vec<String>,
        argv: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parses a script into steps, each with its 1-based line number.
pub fn parse(source: &str) -> Result<Vec<(usize, Step)>, ParseError> {
    let mut steps = Vec::new();
    for (index, raw) in source.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = index + 1;
        let step = parse_line(line).map_err(|message| ParseError {
            line: number,
            message,
        })?;
        steps.push((number, step));
    }
    Ok(steps)
}

fn parse_line(line: &str) -> Result<Step, String> {
    let (command, rest) = split_word(line);
    match command {
        "list" => {
            let [workspace, path] = words(rest, "list <workspace> <path>")?;
            Ok(Step::List { workspace, path })
        }
        "read" => {
            let [workspace, path] = words(rest, "read <workspace> <path>")?;
            Ok(Step::Read { workspace, path })
        }
        "write" => {
            let (workspace, rest) = split_word(rest);
            let (path, text) = split_word(rest);
            if workspace.is_empty() || path.is_empty() {
                return Err("usage: write <workspace> <path> <text...>".into());
            }
            Ok(Step::Write {
                workspace: workspace.into(),
                path: path.into(),
                text: text.into(),
            })
        }
        "readonly" => {
            let [workspace, keyword, new] = words(rest, "readonly <workspace> as <new-name>")?;
            expect_as(&keyword)?;
            Ok(Step::ReadOnly { workspace, new })
        }
        "subdir" => {
            let [workspace, path, keyword, new] =
                words(rest, "subdir <workspace> <path> as <new-name>")?;
            expect_as(&keyword)?;
            Ok(Step::Subdir {
                workspace,
                path,
                new,
            })
        }
        "get" => {
            let [destination, path] = words(rest, "get <destination> <path>")?;
            Ok(Step::Get { destination, path })
        }
        "post" => {
            let (destination, rest) = split_word(rest);
            let (path, text) = split_word(rest);
            if destination.is_empty() || path.is_empty() {
                return Err("usage: post <destination> <path> <text...>".into());
            }
            Ok(Step::Post {
                destination: destination.into(),
                path: path.into(),
                text: text.into(),
            })
        }
        "restrict" => {
            let [destination, methods, prefix, keyword, new] = words(
                rest,
                "restrict <destination> <METHOD[,METHOD...]> <prefix> as <new-name>",
            )?;
            expect_as(&keyword)?;
            Ok(Step::Restrict {
                destination,
                methods: split_list(&methods),
                prefix,
                new,
            })
        }
        "exec" => {
            let usage = "usage: exec <executor> [with <name>[,<name>...]] -- <argv...>";
            let (head, argv) = rest.split_once("--").ok_or(usage)?;
            let head: Vec<&str> = head.split_whitespace().collect();
            let argv: Vec<String> = argv.split_whitespace().map(String::from).collect();
            if argv.is_empty() {
                return Err(usage.into());
            }
            let (executor, grants) = match head.as_slice() {
                [executor] => (*executor, Vec::new()),
                [executor, "with", names] => (*executor, split_list(names)),
                _ => return Err(usage.into()),
            };
            Ok(Step::Exec {
                executor: executor.into(),
                grants,
                argv,
            })
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

fn split_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    match text.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (text, ""),
    }
}

fn words<const N: usize>(text: &str, usage: &str) -> Result<[String; N], String> {
    let found: Vec<String> = text.split_whitespace().map(String::from).collect();
    found.try_into().map_err(|_| format!("usage: {usage}"))
}

fn expect_as(keyword: &str) -> Result<(), String> {
    if keyword == "as" {
        Ok(())
    } else {
        Err(format!("expected `as`, found `{keyword}`"))
    }
}

fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .filter(|part| !part.is_empty())
        .map(String::from)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Workspace,
    Destination,
    Executor,
    /// Only ever given to `exec`, so the script does not show which kind.
    Unknown,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Workspace => "workspace",
            Kind::Destination => "destination",
            Kind::Executor => "executor",
            Kind::Unknown => "capability",
        })
    }
}

/// What a script asks of one capability that the host must grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub kind: Kind,
    /// Operations the script performs on the capability or on a handle
    /// derived from it: `list`, `read`, `write`, an HTTP method, `exec`, or
    /// `given to exec`. A program run by `exec` can do anything the handle
    /// it receives allows, so `given to exec` stands for all of that.
    pub operations: BTreeSet<String>,
}

/// Lists the capabilities a script needs, keyed by the name the host must
/// grant them under.
///
/// A name made with `as` is traced back to the granted capability it came
/// from, so the result names only what the host has to provide.
pub fn predict(steps: &[(usize, Step)]) -> Result<BTreeMap<String, Need>, ParseError> {
    let mut roots: BTreeMap<String, String> = BTreeMap::new();
    let mut read_only: BTreeSet<String> = BTreeSet::new();
    let mut needs: BTreeMap<String, Need> = BTreeMap::new();

    for (line, step) in steps {
        let mut touch = |name: &str, kind: Kind, operation: Option<&str>| {
            let root = roots.get(name).cloned().unwrap_or_else(|| name.to_string());
            let need = needs.entry(root.clone()).or_insert_with(|| Need {
                kind,
                operations: BTreeSet::new(),
            });
            if need.kind == Kind::Unknown {
                need.kind = kind;
            }
            if kind != Kind::Unknown && need.kind != kind {
                return Err(ParseError {
                    line: *line,
                    message: format!("`{name}` is used as a {} and as a {kind}", need.kind),
                });
            }
            if let Some(operation) = operation {
                need.operations.insert(operation.to_string());
            }
            Ok(root)
        };

        match step {
            Step::List { workspace, .. } => {
                touch(workspace, Kind::Workspace, Some("list"))?;
            }
            Step::Read { workspace, .. } => {
                touch(workspace, Kind::Workspace, Some("read"))?;
            }
            Step::Write { workspace, .. } => {
                touch(workspace, Kind::Workspace, Some("write"))?;
            }
            Step::ReadOnly { workspace, new } => {
                let root = touch(workspace, Kind::Workspace, None)?;
                roots.insert(new.clone(), root);
                read_only.insert(new.clone());
            }
            Step::Subdir { workspace, new, .. } => {
                let root = touch(workspace, Kind::Workspace, None)?;
                roots.insert(new.clone(), root);
                if read_only.contains(workspace) {
                    read_only.insert(new.clone());
                }
            }
            Step::Get { destination, .. } => {
                touch(destination, Kind::Destination, Some("GET"))?;
            }
            Step::Post { destination, .. } => {
                touch(destination, Kind::Destination, Some("POST"))?;
            }
            Step::Restrict {
                destination, new, ..
            } => {
                let root = touch(destination, Kind::Destination, None)?;
                roots.insert(new.clone(), root);
            }
            Step::Exec {
                executor, grants, ..
            } => {
                touch(executor, Kind::Executor, Some("exec"))?;
                for name in grants {
                    let operation = if read_only.contains(name) {
                        "given to exec (read-only)"
                    } else {
                        "given to exec"
                    };
                    touch(name, Kind::Unknown, Some(operation))?;
                }
            }
        }
    }
    Ok(needs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_command() {
        let steps = parse(
            "# comment\n\
             list ws .\n\
             write ws out.txt hello  world\n\
             readonly ws as ro\n\
             restrict reg GET,HEAD /pkg as narrow\n\
             exec runner with ro,narrow -- cargo build\n\
             exec runner -- true\n",
        )
        .unwrap();
        assert_eq!(steps.len(), 6);
        assert_eq!(
            steps[1].1,
            Step::Write {
                workspace: "ws".into(),
                path: "out.txt".into(),
                text: "hello  world".into(),
            }
        );
        assert_eq!(
            steps[4].1,
            Step::Exec {
                executor: "runner".into(),
                grants: vec!["ro".into(), "narrow".into()],
                argv: vec!["cargo".into(), "build".into()],
            }
        );
        assert_eq!(steps[5].0, 7);
    }

    #[test]
    fn reports_the_line_of_a_bad_command() {
        let error = parse("list ws .\nfrobnicate ws\n").unwrap_err();
        assert_eq!(error.line, 2);
    }

    #[test]
    fn prediction_traces_derived_names_to_the_granted_capability() {
        let steps = parse(
            "readonly ws as ro\n\
             read ro a.txt\n\
             subdir ws src as src\n\
             write src b.txt x\n\
             restrict reg GET /pkg as narrow\n\
             get narrow /pkg/a\n\
             exec runner with ro -- true\n",
        )
        .unwrap();
        let needs = predict(&steps).unwrap();
        assert_eq!(
            needs.keys().collect::<Vec<_>>(),
            ["reg", "runner", "ws"],
            "derived names must not appear"
        );
        let operations = |name: &str| needs[name].operations.iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            operations("ws"),
            ["given to exec (read-only)", "read", "write"]
        );
        assert_eq!(operations("reg"), ["GET"]);
        assert_eq!(operations("runner"), ["exec"]);
    }

    #[test]
    fn prediction_counts_what_is_given_to_exec() {
        let steps = parse(
            "exec runner with repo,cache -- make\n\
             readonly cache as cache_ro\n\
             subdir cache_ro out as out\n\
             exec runner with out -- ls\n",
        )
        .unwrap();
        let needs = predict(&steps).unwrap();
        assert_eq!(needs["repo"].kind, Kind::Unknown);
        assert_eq!(needs["cache"].kind, Kind::Workspace);
        let operations = |name: &str| needs[name].operations.iter().cloned().collect::<Vec<_>>();
        assert_eq!(operations("repo"), ["given to exec"]);
        assert_eq!(
            operations("cache"),
            ["given to exec", "given to exec (read-only)"]
        );
    }

    #[test]
    fn prediction_rejects_one_name_used_as_two_kinds() {
        let steps = parse("read thing a\nget thing /a\n").unwrap();
        assert!(predict(&steps).is_err());
    }
}
