//! Runs a program with a set of handlers and nothing else.

use std::sync::{Arc, Mutex};

use wasmtime::component::{Component, HasSelf, Linker, Resource, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

use crate::handlers::{self, Body, Handler, HandlerSet, Outcome};

/// Fuel given to one run. A program that uses it all is stopped.
const FUEL: u64 = 10_000_000_000;
/// Largest response body given to a program. A program receives a body as
/// one value in its memory, so unlike a body that goes to a microVM this one
/// has a limit.
const MAX_RESPONSE: u64 = 64 * 1024 * 1024;
/// Most linear memory one program may grow to.
const MAX_MEMORY: usize = 256 * 1024 * 1024;

pub struct WorkspaceCap(Arc<dyn handlers::Workspace>);
pub struct DestinationCap(Arc<dyn handlers::Destination>);
pub struct ExecutorCap(Arc<dyn handlers::Executor>);

mod bindings {
    wasmtime::component::bindgen!({
        world: "program",
        path: "../../wit",
        with: {
            "capos:sandbox/caps.workspace": super::WorkspaceCap,
            "capos:sandbox/caps.destination": super::DestinationCap,
            "capos:sandbox/caps.executor": super::ExecutorCap,
        },
        imports: { default: trappable },
    });
}

use bindings::capos::sandbox::caps;

/// One call a program made to the host, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Description of the handler the call went to.
    pub capability: String,
    pub operation: &'static str,
    pub detail: String,
    /// `ok`, or the error the program received.
    pub outcome: String,
}

/// What a run produced.
#[derive(Debug)]
pub struct Report {
    /// The value the program returned.
    pub result: Result<String, String>,
    /// Every effect the program asked for, in order, allowed or not.
    pub audit: Vec<AuditEntry>,
}

struct State {
    table: ResourceTable,
    audit: Vec<AuditEntry>,
    limits: StoreLimits,
}

impl State {
    fn record<T>(
        &mut self,
        capability: String,
        operation: &'static str,
        detail: String,
        outcome: &Outcome<T>,
    ) {
        self.audit
            .push(entry(capability, operation, detail, outcome));
    }

    fn give(&mut self, handler: Handler) -> wasmtime::Result<caps::Capability> {
        Ok(match handler {
            Handler::Workspace(h) => caps::Capability::Workspace(self.table.push(WorkspaceCap(h))?),
            Handler::Destination(h) => {
                caps::Capability::Destination(self.table.push(DestinationCap(h))?)
            }
            Handler::Executor(h) => caps::Capability::Executor(self.table.push(ExecutorCap(h))?),
        })
    }

    /// Takes back a handle the program gave away.
    fn take(&mut self, capability: caps::Capability) -> wasmtime::Result<Handler> {
        Ok(match capability {
            caps::Capability::Workspace(r) => Handler::Workspace(self.table.delete(r)?.0),
            caps::Capability::Destination(r) => Handler::Destination(self.table.delete(r)?.0),
            caps::Capability::Executor(r) => Handler::Executor(self.table.delete(r)?.0),
        })
    }
}

fn entry<T>(
    capability: String,
    operation: &'static str,
    detail: String,
    outcome: &Outcome<T>,
) -> AuditEntry {
    AuditEntry {
        capability,
        operation,
        detail,
        outcome: match outcome {
            Ok(_) => "ok".into(),
            Err(error) => error.to_string(),
        },
    }
}

fn request_detail(method: &str, path: &str, body: &Body<'_>) -> String {
    format!("{} {path} ({})", method.to_ascii_uppercase(), body.size())
}

/// Taking the log closes it to workers that outlive the executor.
type ExecLog = Arc<Mutex<Option<Vec<AuditEntry>>>>;

/// Puts a response body on the record when it ends in an error. A body is
/// read after the request itself was recorded as done.
struct Watched {
    body: Body<'static>,
    capability: String,
    detail: String,
    log: ExecLog,
}

impl std::io::Read for Watched {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let result = self.body.read(buffer);
        if let Err(error) = &result
            && let Some(log) = self.log.lock().unwrap().as_mut()
        {
            log.push(AuditEntry {
                capability: self.capability.clone(),
                operation: "response to exec",
                detail: self.detail.clone(),
                outcome: format!("cut short: {error}"),
            });
        }
        result
    }
}

/// A destination given to an executor. The program the executor runs does
/// not call the host through the runtime, so this wrapper records its
/// requests instead.
struct Recorded {
    inner: Arc<dyn handlers::Destination>,
    log: ExecLog,
}

impl handlers::Destination for Recorded {
    fn describe(&self) -> String {
        self.inner.describe()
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
    ) -> Outcome<handlers::Response> {
        let capability = self.inner.describe();
        let detail = request_detail(method, path, &body);
        // Reserve the entry before dispatch so a request still waiting
        // at the proxy shutdown deadline is visible in the final report.
        let index = {
            let mut guard = self.log.lock().unwrap();
            let log = guard
                .as_mut()
                .ok_or_else(|| handlers::Error::Denied("execution ended".into()))?;
            let index = log.len();
            log.push(AuditEntry {
                capability: capability.clone(),
                operation: "request from exec",
                detail: detail.clone(),
                outcome: "still pending when execution ended".into(),
            });
            index
        };
        let outcome = self.inner.request(method, path, headers, body);
        if let Some(record) = self.log.lock().unwrap().as_mut().map(|log| &mut log[index]) {
            record.outcome = match &outcome {
                Ok(_) => "ok".into(),
                Err(error) => error.to_string(),
            };
        }
        let response = outcome?;
        let length = response.body.length();
        let watched = Watched {
            body: response.body,
            capability,
            detail,
            log: self.log.clone(),
        };
        Ok(handlers::Response {
            body: Body::from_reader(watched, length),
            ..response
        })
    }

    fn restrict(
        &self,
        methods: &[String],
        path_prefix: &str,
    ) -> Outcome<Arc<dyn handlers::Destination>> {
        Ok(Arc::new(Recorded {
            inner: self.inner.restrict(methods, path_prefix)?,
            log: self.log.clone(),
        }))
    }
}

/// A workspace given to an executor. What the program in the executor
/// changed comes back as one export, which this wrapper records.
struct RecordedWorkspace {
    inner: Arc<dyn handlers::Workspace>,
    log: ExecLog,
}

impl handlers::Workspace for RecordedWorkspace {
    fn describe(&self) -> String {
        self.inner.describe()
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
        self.inner.write(path, data)
    }

    fn subdir(&self, path: &str) -> Outcome<Arc<dyn handlers::Workspace>> {
        Ok(Arc::new(RecordedWorkspace {
            inner: self.inner.subdir(path)?,
            log: self.log.clone(),
        }))
    }

    fn mount(&self) -> Outcome<handlers::Mount> {
        self.inner.mount()
    }

    fn sensitive(&self, path: &str) -> Option<String> {
        self.inner.sensitive(path)
    }

    fn export(
        &self,
        changes: &handlers::changes::Changes,
    ) -> Outcome<Vec<handlers::changes::Refusal>> {
        let outcome = self.inner.export(changes);
        let result = match &outcome {
            Ok(refused) if refused.is_empty() => "ok".to_string(),
            Ok(refused) => {
                let reasons: Vec<String> = refused.iter().map(ToString::to_string).collect();
                format!("ok, but not kept: {}", reasons.join("; "))
            }
            Err(error) => error.to_string(),
        };
        if let Some(log) = self.log.lock().unwrap().as_mut() {
            log.push(AuditEntry {
                capability: self.inner.describe(),
                operation: "export from exec",
                detail: changes.summary(),
                outcome: result,
            });
        }
        outcome
    }
}

fn convert(error: handlers::Error) -> caps::Error {
    match error {
        handlers::Error::Denied(why) => caps::Error::Denied(why),
        handlers::Error::NotFound(what) => caps::Error::NotFound(what),
        handlers::Error::Rejected(why) => caps::Error::Rejected(why),
        handlers::Error::Failed(why) | handlers::Error::TimedOut(why) => caps::Error::Failed(why),
    }
}

impl caps::Host for State {}

impl caps::HostWorkspace for State {
    fn describe(&mut self, this: Resource<WorkspaceCap>) -> wasmtime::Result<String> {
        Ok(self.table.get(&this)?.0.describe())
    }

    fn list(
        &mut self,
        this: Resource<WorkspaceCap>,
        path: String,
    ) -> wasmtime::Result<Result<Vec<String>, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let outcome = handler.list(&path);
        self.record(handler.describe(), "list", path, &outcome);
        Ok(outcome.map_err(convert))
    }

    fn read(
        &mut self,
        this: Resource<WorkspaceCap>,
        path: String,
    ) -> wasmtime::Result<Result<Vec<u8>, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let outcome = handler.read(&path);
        self.record(handler.describe(), "read", path, &outcome);
        Ok(outcome.map_err(convert))
    }

    fn write(
        &mut self,
        this: Resource<WorkspaceCap>,
        path: String,
        data: Vec<u8>,
    ) -> wasmtime::Result<Result<(), caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let outcome = handler.write(&path, &data);
        let detail = format!("{path} ({} bytes)", data.len());
        self.record(handler.describe(), "write", detail, &outcome);
        Ok(outcome.map_err(convert))
    }

    fn read_only(
        &mut self,
        this: Resource<WorkspaceCap>,
    ) -> wasmtime::Result<Resource<WorkspaceCap>> {
        let handler = self.table.get(&this)?.0.clone();
        Ok(self
            .table
            .push(WorkspaceCap(handlers::fs::ReadOnly::wrap(handler)))?)
    }

    fn subdir(
        &mut self,
        this: Resource<WorkspaceCap>,
        path: String,
    ) -> wasmtime::Result<Result<Resource<WorkspaceCap>, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let outcome = handler.subdir(&path);
        self.record(handler.describe(), "subdir", path, &outcome);
        Ok(match outcome {
            Ok(narrower) => Ok(self.table.push(WorkspaceCap(narrower))?),
            Err(error) => Err(convert(error)),
        })
    }

    fn drop(&mut self, this: Resource<WorkspaceCap>) -> wasmtime::Result<()> {
        self.table.delete(this)?;
        Ok(())
    }
}

impl caps::HostDestination for State {
    fn describe(&mut self, this: Resource<DestinationCap>) -> wasmtime::Result<String> {
        Ok(self.table.get(&this)?.0.describe())
    }

    fn request(
        &mut self,
        this: Resource<DestinationCap>,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    ) -> wasmtime::Result<Result<caps::Response, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let sent = match &body {
            Some(bytes) => Body::from_slice(bytes),
            None => Body::empty(),
        };
        let detail = request_detail(&method, &path, &sent);
        let outcome = handler
            .request(&method, &path, &headers, sent)
            .and_then(|response| {
                let body = response.body.into_bytes(MAX_RESPONSE).map_err(|e| {
                    handlers::Error::Failed(format!("{} {path}: {e}", method.to_ascii_uppercase()))
                })?;
                Ok(caps::Response {
                    status: response.status,
                    headers: response.headers,
                    body,
                })
            });
        self.record(handler.describe(), "request", detail, &outcome);
        Ok(outcome.map_err(convert))
    }

    fn restrict(
        &mut self,
        this: Resource<DestinationCap>,
        methods: Vec<String>,
        path_prefix: String,
    ) -> wasmtime::Result<Result<Resource<DestinationCap>, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let outcome = handler.restrict(&methods, &path_prefix);
        let detail = format!("[{}] {path_prefix}", methods.join(","));
        self.record(handler.describe(), "restrict", detail, &outcome);
        Ok(match outcome {
            Ok(narrower) => Ok(self.table.push(DestinationCap(narrower))?),
            Err(error) => Err(convert(error)),
        })
    }

    fn drop(&mut self, this: Resource<DestinationCap>) -> wasmtime::Result<()> {
        self.table.delete(this)?;
        Ok(())
    }
}

impl caps::HostExecutor for State {
    fn describe(&mut self, this: Resource<ExecutorCap>) -> wasmtime::Result<String> {
        Ok(self.table.get(&this)?.0.describe())
    }

    fn exec(
        &mut self,
        this: Resource<ExecutorCap>,
        argv: Vec<String>,
        grants: Vec<(String, caps::Capability)>,
    ) -> wasmtime::Result<Result<caps::ExecResult, caps::Error>> {
        let handler = self.table.get(&this)?.0.clone();
        let given = grants
            .into_iter()
            .map(|(name, cap)| Ok((name, self.take(cap)?)))
            .collect::<wasmtime::Result<_>>()?;
        let outcome = execute(handler.as_ref(), &argv, given, &mut self.audit);
        Ok(outcome
            .map(|result| caps::ExecResult {
                exit_code: result.exit_code,
                stdout: String::from_utf8_lossy(&result.stdout.bytes).into_owned(),
                stderr: String::from_utf8_lossy(&result.stderr.bytes).into_owned(),
                refused: result.refused,
            })
            .map_err(convert))
    }

    fn drop(&mut self, this: Resource<ExecutorCap>) -> wasmtime::Result<()> {
        self.table.delete(this)?;
        Ok(())
    }
}

/// Record delegated effects once, followed by the enclosing execution.
pub fn execute(
    handler: &dyn handlers::Executor,
    argv: &[String],
    grants: HandlerSet,
    audit: &mut Vec<AuditEntry>,
) -> Outcome<handlers::ExecResult<handlers::Captured>> {
    let requests = Arc::new(Mutex::new(Some(Vec::new())));
    let mut given: HandlerSet = Vec::with_capacity(grants.len());
    for (name, handler) in grants {
        let granted = match handler {
            Handler::Destination(inner) => Handler::Destination(Arc::new(Recorded {
                inner,
                log: requests.clone(),
            })),
            Handler::Workspace(inner) => Handler::Workspace(Arc::new(RecordedWorkspace {
                inner,
                log: requests.clone(),
            })),
            other => other,
        };
        given.push((name, granted));
    }
    let names: Vec<&str> = given.iter().map(|(name, _)| name.as_str()).collect();
    let detail = format!("{} with [{}]", argv.join(" "), names.join(", "));
    let outcome = handler.exec_bytes(argv, given);
    // What the command asked for while it ran comes before its own end.
    audit.extend(requests.lock().unwrap().take().unwrap());
    audit.push(entry(handler.describe(), "exec", detail, &outcome));
    outcome
}

/// The engine every capOS program runs on.
pub fn engine() -> wasmtime::Result<Engine> {
    let mut config = Config::new();
    config.consume_fuel(true);
    Engine::new(&config)
}

/// Runs `component` with `handlers` as its whole authority.
///
/// The linker holds only the capability interface. A component that imports
/// anything else, WASI included, fails to instantiate.
pub fn run(
    engine: &Engine,
    component: &Component,
    handlers: HandlerSet,
    input: &str,
) -> wasmtime::Result<Report> {
    let mut linker = Linker::<State>::new(engine);
    bindings::Program::add_to_linker::<_, HasSelf<State>>(&mut linker, |state| state)?;

    let state = State {
        table: ResourceTable::new(),
        audit: Vec::new(),
        limits: StoreLimitsBuilder::new().memory_size(MAX_MEMORY).build(),
    };
    let mut store = Store::new(engine, state);
    store.limiter(|state| &mut state.limits);
    store.set_fuel(FUEL)?;

    // Checked before anything runs: every import must be one the linker has.
    let checked = linker
        .instantiate_pre(component)
        .map_err(|error| error.context("the component imports something capOS does not provide"))?;
    let program = bindings::ProgramPre::new(checked)?.instantiate(&mut store)?;

    let mut given = Vec::with_capacity(handlers.len());
    for (name, handler) in handlers {
        given.push((name, store.data_mut().give(handler)?));
    }
    let result = program.call_run(&mut store, &given, input)?;

    Ok(Report {
        result,
        audit: std::mem::take(&mut store.data_mut().audit),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use handlers::Destination;
    use handlers::hold::{Decision, Held, Outbox, Pending};
    use handlers::net::{HttpDestination, Scope};

    #[test]
    fn closing_the_audit_keeps_pending_requests_and_blocks_late_dispatch() {
        let log: ExecLog = Arc::new(Mutex::new(Some(Vec::new())));
        let during_request = log.clone();
        let destination: Arc<dyn Destination> = Arc::new(HttpDestination::new(
            Scope::new("https://example.org/", &["GET"]).unwrap(),
        ));
        let inner = Held::wrap(
            destination,
            Arc::new(move |_: &Pending| {
                let entries = during_request.lock().unwrap().take().unwrap();
                assert_eq!(entries.len(), 1);
                assert!(entries[0].outcome.contains("pending"));
                Decision::Reject("test".into())
            }),
            Outbox::default(),
        );
        let recorded = Recorded { inner, log };
        let request = || recorded.request("GET", "/item", &[], Body::empty());
        assert!(matches!(request(), Err(handlers::Error::Rejected(_))));
        assert!(matches!(request(), Err(handlers::Error::Denied(_))));
    }
}
