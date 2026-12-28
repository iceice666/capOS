//! The probe: an interpreter for `capos-script`.
//!
//! It stands in for the interpreter component that would run the short
//! programs a model writes. Its import list is fixed and covers every
//! operation, so what one script can do is decided only by the handlers the
//! host gives it.

use std::collections::BTreeMap;

use capos_script::Step;

wit_bindgen::generate!({
    world: "program",
    path: "../../wit",
});

use capos::sandbox::caps::{Capability, Destination, Error, Executor, Workspace};

struct Probe;

impl Guest for Probe {
    fn run(handlers: Vec<(String, Capability)>, input: String) -> Result<String, String> {
        let steps = capos_script::parse(&input).map_err(|e| e.to_string())?;
        let mut held: BTreeMap<String, Capability> = handlers.into_iter().collect();
        let mut report = String::new();
        for (line, step) in steps {
            // One report line per script line, whatever the text contains.
            let (status, text) = match run_step(&mut held, step) {
                Ok(text) => ("ok", text),
                Err(text) => ("err", text),
            };
            let text = text.trim_end().replace('\n', " | ");
            report.push_str(&format!("{line} {status} {text}\n"));
        }
        Ok(report)
    }
}

export!(Probe);

fn run_step(held: &mut BTreeMap<String, Capability>, step: Step) -> Result<String, String> {
    match step {
        Step::List { workspace, path } => {
            let names = self::workspace(held, &workspace)?
                .list(&path)
                .map_err(show)?;
            Ok(names.join(" "))
        }
        Step::Read { workspace, path } => {
            let data = self::workspace(held, &workspace)?
                .read(&path)
                .map_err(show)?;
            Ok(String::from_utf8_lossy(&data).into_owned())
        }
        Step::Write {
            workspace,
            path,
            text,
        } => {
            self::workspace(held, &workspace)?
                .write(&path, text.as_bytes())
                .map_err(show)?;
            Ok(format!("wrote {path}"))
        }
        Step::ReadOnly { workspace, new } => {
            let narrower = self::workspace(held, &workspace)?.read_only();
            let description = narrower.describe();
            held.insert(new, Capability::Workspace(narrower));
            Ok(description)
        }
        Step::Subdir {
            workspace,
            path,
            new,
        } => {
            let narrower = self::workspace(held, &workspace)?
                .subdir(&path)
                .map_err(show)?;
            let description = narrower.describe();
            held.insert(new, Capability::Workspace(narrower));
            Ok(description)
        }
        Step::Get { destination, path } => {
            let response = self::destination(held, &destination)?
                .request("GET", &path, &[], None)
                .map_err(show)?;
            Ok(format!(
                "{} {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            ))
        }
        Step::Post {
            destination,
            path,
            text,
        } => {
            let response = self::destination(held, &destination)?
                .request("POST", &path, &[], Some(text.as_bytes()))
                .map_err(show)?;
            Ok(format!(
                "{} {}",
                response.status,
                String::from_utf8_lossy(&response.body)
            ))
        }
        Step::Restrict {
            destination,
            methods,
            prefix,
            new,
        } => {
            let narrower = self::destination(held, &destination)?
                .restrict(&methods, &prefix)
                .map_err(show)?;
            let description = narrower.describe();
            held.insert(new, Capability::Destination(narrower));
            Ok(description)
        }
        Step::Exec {
            executor,
            grants,
            argv,
        } => {
            // Check every name first, so that a failed exec gives nothing away.
            if let Some(missing) = grants.iter().find(|name| !held.contains_key(*name)) {
                return Err(missing_capability(missing));
            }
            if grants.contains(&executor) {
                return Err(format!("`{executor}` cannot be granted to itself"));
            }
            self::executor(held, &executor)?;
            let given: Vec<(String, Capability)> = grants
                .into_iter()
                .filter_map(|name| held.remove(&name).map(|capability| (name, capability)))
                .collect();
            let result = self::executor(held, &executor)?
                .exec(&argv, given)
                .map_err(show)?;
            let mut text = format!("exit {} {}", result.exit_code, result.stdout.trim_end());
            text.truncate(text.trim_end().len());
            if !result.stderr.trim().is_empty() {
                text.push_str(&format!("\nstderr: {}", result.stderr.trim_end()));
            }
            for refusal in &result.refused {
                text.push_str(&format!("\nnot kept: {refusal}"));
            }
            Ok(text)
        }
    }
}

fn missing_capability(name: &str) -> String {
    format!("no capability named `{name}`")
}

fn workspace<'a>(
    held: &'a BTreeMap<String, Capability>,
    name: &str,
) -> Result<&'a Workspace, String> {
    match held.get(name) {
        Some(Capability::Workspace(handle)) => Ok(handle),
        Some(_) => Err(format!("`{name}` is not a workspace")),
        None => Err(missing_capability(name)),
    }
}

fn destination<'a>(
    held: &'a BTreeMap<String, Capability>,
    name: &str,
) -> Result<&'a Destination, String> {
    match held.get(name) {
        Some(Capability::Destination(handle)) => Ok(handle),
        Some(_) => Err(format!("`{name}` is not a destination")),
        None => Err(missing_capability(name)),
    }
}

fn executor<'a>(
    held: &'a BTreeMap<String, Capability>,
    name: &str,
) -> Result<&'a Executor, String> {
    match held.get(name) {
        Some(Capability::Executor(handle)) => Ok(handle),
        Some(_) => Err(format!("`{name}` is not an executor")),
        None => Err(missing_capability(name)),
    }
}

fn show(error: Error) -> String {
    match error {
        Error::Denied(why) => format!("denied: {why}"),
        Error::NotFound(what) => format!("not found: {what}"),
        Error::Rejected(why) => format!("rejected: {why}"),
        Error::Failed(why) => format!("failed: {why}"),
    }
}
