//! A named preset supplies host policy. Narrow optional grants to the project
//! request before producing a plan or passing the preset to a client.
use super::*;
use crate::changeset::Approval;
use crate::codex::tools::DevTools;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodexProfile {
    pub command: String,
    pub binary: PathBuf,
    pub subscription: bool,
    #[serde(default)]
    pub inherit_config: bool,
    #[serde(default)]
    pub inherit_git_config: bool,
    #[serde(default)]
    pub export_commits: bool,
    pub tools: Option<DevTools>,
    // A test-only grant must never configure the agent's own shell.
    #[serde(skip)]
    pub test_tools: Option<DevTools>,
    #[serde(default)]
    pub socket_tests: bool,
    #[serde(default)]
    pub pty_tests: bool,
    pub review: bool,
    pub tty: bool,
    pub model: Option<String>,
    pub max_requests: Option<u32>,
    pub timeout: Option<u64>,
    pub idle_timeout: Option<u64>,
}

fn default_timeout() -> u64 {
    600
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaudeProfile {
    pub command: String,
    pub binary: PathBuf,
    pub tty: bool,
    pub max_requests: Option<u32>,
    pub tools: Option<DevTools>,
    #[serde(default)]
    pub socket_tests: bool,
    #[serde(default)]
    pub pty_tests: bool,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct CodexRequest {
    tools: bool,
    inherit_config: bool,
    inherit_git_config: bool,
    export_commits: bool,
    tests: TestRequest,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ClaudeRequest {
    tests: TestRequest,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct TestRequest {
    socket: Option<String>,
    pty: Option<String>,
}

fn grant(key: &str, requested: bool, allowed: bool) -> Result<bool> {
    ensure!(
        !requested || allowed,
        "{key} not granted by private catalog"
    );
    Ok(requested)
}

impl TestRequest {
    fn resolve(&self, sockets: bool, pty: bool) -> Result<(bool, bool)> {
        let ask = |key: &str, value: Option<&str>, allowed: bool| match value {
            None => Ok(false),
            Some("ask") => grant(key, true, allowed),
            Some(_) => anyhow::bail!("capos.toml: {key} must be \"ask\" or omitted"),
        };
        Ok((
            ask(
                "tests.socket (socket_tests)",
                self.socket.as_deref(),
                sockets,
            )?,
            ask("tests.pty (pty_tests)", self.pty.as_deref(), pty)?,
        ))
    }
}

pub(super) trait Preset {
    fn resolve(&mut self, request: toml::Table, hash: &mut Sha256, root: &Path) -> Result<&str>;
}

pub(super) fn resolve<T: Preset>(
    requested: NativeRequests,
    mut catalog: BTreeMap<String, T>,
    commands: &mut BTreeSet<String>,
    hash: &mut Sha256,
    root: &Path,
) -> Result<BTreeMap<String, T>> {
    let mut profiles = BTreeMap::new();
    for (id, request) in requested {
        ensure!(name(&id), "invalid native profile name");
        // Serde also accepts a struct as a positional array. Require each
        // test capability to be named explicitly in the project file.
        if let Some(tests) = request.get("tests") {
            ensure!(tests.is_table(), "capos.toml: tests must be a table");
        }
        let mut preset = catalog
            .remove(&id)
            .with_context(|| format!("{id} is not in catalog or requested twice"))?;
        let command = preset
            .resolve(request, hash, root)
            .with_context(|| format!("resolving profile {id}"))?;
        ensure!(
            name(command) && command != "capos" && commands.insert(command.to_owned()),
            "{id}: invalid or duplicate command"
        );
        profiles.insert(id, preset);
    }
    Ok(profiles)
}

fn executable(
    hash: &mut Sha256,
    root: &Path,
    path: &Path,
    timeout: u64,
    max_requests: Option<u32>,
) -> Result<PathBuf> {
    ensure!((1..=600).contains(&timeout), "timeout must be 1..=600");
    ensure!(max_requests != Some(0), "max_requests must be positive");
    let binary = trusted(hash, root, path, false)?;
    ensure!(
        binary.metadata()?.mode() & 0o111 != 0,
        "native binary is not executable"
    );
    ensure!(
        !super::is_wrapper(&binary),
        "native binary cannot be a capOS wrapper"
    );
    Ok(binary)
}

impl Preset for CodexProfile {
    fn resolve(&mut self, request: toml::Table, hash: &mut Sha256, root: &Path) -> Result<&str> {
        if let Some(model) = &self.model {
            ensure!(
                !model.is_empty() && !model.chars().any(char::is_control),
                "invalid Codex model"
            );
        }
        ensure!(self.binary.is_absolute(), "Codex binary must be absolute");
        ensure!(
            !self.inherit_git_config || self.tools.is_some(),
            "inherit_git_config requires a Codex tools bundle"
        );
        ensure!(
            !self.export_commits || (self.review && self.tools.is_some()),
            "export_commits requires review=true and a Codex tools bundle"
        );
        if let Some(seconds) = self.idle_timeout {
            ensure!(
                self.tty && seconds > 0,
                "idle_timeout requires tty=true and positive seconds"
            );
            ensure!(
                self.timeout.is_none(),
                "choose either timeout or idle_timeout"
            );
        }
        let native = crate::codex::binary(Some(self.binary.clone()))?;
        self.binary = executable(
            hash,
            root,
            &native,
            self.timeout.unwrap_or_else(default_timeout),
            self.max_requests,
        )?;
        if let Some(helper) = crate::codex::code_mode_host(&self.binary) {
            trusted(hash, root, &helper, false)?;
        }
        if self.socket_tests || self.pty_tests {
            ensure!(
                self.tools.is_some(),
                "socket_tests or pty_tests requires a Codex tools bundle"
            );
        }
        let requested: CodexRequest = request.try_into().context("capos.toml [codex]")?;
        grant("tools", requested.tools, self.tools.is_some())?;
        self.inherit_config = grant(
            "inherit_config",
            requested.inherit_config,
            self.inherit_config,
        )?;
        self.inherit_git_config = grant(
            "inherit_git_config",
            requested.inherit_git_config,
            self.inherit_git_config,
        )?;
        self.export_commits = grant(
            "export_commits",
            requested.export_commits,
            self.export_commits,
        )?;
        ensure!(
            requested.tools || !(self.inherit_git_config || self.export_commits),
            "inherit_git_config and export_commits require tools = true in [codex]"
        );
        (self.socket_tests, self.pty_tests) =
            requested.tests.resolve(self.socket_tests, self.pty_tests)?;
        let tests = self.socket_tests || self.pty_tests;
        if requested.tools || tests {
            let tools = self.tools.as_mut().context("missing Codex tools")?;
            resolve_tools(tools, hash, root)?;
            if tests {
                self.test_tools = Some(tools.clone());
            }
        }
        if !requested.tools {
            self.tools = None;
        }
        Ok(&self.command)
    }
}

fn resolve_tools(tools: &mut DevTools, hash: &mut Sha256, root: &Path) -> Result<()> {
    tools.bundle = trusted(hash, root, &tools.bundle, true)?;
    if let Some(vendor) = &mut tools.vendor {
        *vendor = trusted(hash, root, vendor, true)?;
    }
    tools.validate()
}

fn plan_tests(sockets: bool, pty: bool) {
    if sockets {
        println!(
            "  socket_tests=true | temporary Unix sockets and localhost TCP including host services | wildcard listeners possible"
        );
    }
    if pty {
        println!("  pty_tests=true | newly allocated PTYs in the test sandbox only");
    }
    if sockets || pty {
        println!(
            "  MCP cargo_test | confirm each run | separate sandbox, 300 s | detached processes may persist | test output visible to inference"
        );
    }
}

impl Preset for ClaudeProfile {
    fn resolve(&mut self, request: toml::Table, hash: &mut Sha256, root: &Path) -> Result<&str> {
        self.binary = executable(hash, root, &self.binary, self.timeout, self.max_requests)?;
        ensure!(
            (self.socket_tests || self.pty_tests) == self.tools.is_some(),
            "Claude tools require socket_tests or pty_tests and vice versa"
        );
        let requested: ClaudeRequest = request.try_into().context("capos.toml [claude]")?;
        (self.socket_tests, self.pty_tests) =
            requested.tests.resolve(self.socket_tests, self.pty_tests)?;
        if self.socket_tests || self.pty_tests {
            resolve_tools(
                self.tools.as_mut().context("missing Claude test tools")?,
                hash,
                root,
            )?;
        } else {
            self.tools = None;
        }
        Ok(&self.command)
    }
}

impl ClaudeProfile {
    pub(super) fn plan(&self, id: &str) {
        println!(
            "Claude {id} as {}  native macOS  {:?}",
            self.command, self.binary
        );
        if let Some(tools) = &self.tools {
            plan_tests(self.socket_tests, self.pty_tests);
            println!(
                "  Claude --restricted, strict MCP | test runner only: tools {:?}, Cargo sources {:?}",
                tools.bundle, tools.vendor
            );
        }
        println!(
            "  filtered project copy | Read,Glob,Grep | discard changes | tty={} | timeout={} s | max_requests={}",
            self.tty,
            self.timeout,
            self.max_requests
                .map_or("unlimited".into(), |n| n.to_string())
        );
        println!(
            "  macOS login Keychain access | POST https://api.anthropic.com/v1/messages | inference may transmit project contents"
        );
    }
}

impl CodexProfile {
    pub(super) fn plan(&self, id: &str) {
        println!(
            "Codex {id} as {}  native macOS  {:?}",
            self.command, self.binary
        );
        plan_tests(self.socket_tests, self.pty_tests);
        if let Some(tools) = &self.tools {
            if self.export_commits {
                println!(
                    "  export_commits=true | read host branch and HEAD | save commit authors, messages and intermediate versions | apply updates branch and index after review"
                );
            }
            println!(
                "  inherit_git_config={} (global user.name, user.email, init.defaultBranch, pull.rebase)",
                self.inherit_git_config
            );
            println!(
                "  offline development tools and dependencies {:?} | run temporary builds | local Git snapshot",
                tools.bundle
            );
            if let Some(vendor) = &tools.vendor {
                println!("  read-only Cargo sources {vendor:?}");
            }
        } else if let Some(tools) = &self.test_tools {
            println!(
                "  test runner only: tools {:?}, Cargo sources {:?}",
                tools.bundle, tools.vendor
            );
        }
        let limit = if self.tty && self.timeout.is_none() {
            let idle = self
                .idle_timeout
                .unwrap_or(crate::codex::DEFAULT_IDLE_TIMEOUT);
            format!("idle_timeout={idle} s (terminal input/output resets, no fixed deadline)")
        } else {
            format!("timeout={} s", self.timeout.unwrap_or_else(default_timeout))
        };
        println!(
            "  project copy | {} | tty={} | inherit_config={} | model={:?} | {limit} | max_requests={}",
            if self.review {
                "save for review including partial edits on failure"
            } else {
                "discard changes"
            },
            self.tty,
            self.inherit_config,
            self.model.as_deref().unwrap_or(if self.inherit_config {
                "inherited or default"
            } else {
                "default"
            }),
            self.max_requests
                .map_or("unlimited".into(), |n| n.to_string())
        );
        println!(
            "  {} | inference may transmit project contents",
            if self.subscription {
                "ChatGPT subscription | POST https://chatgpt.com/backend-api/codex/responses"
            } else {
                "OPENAI_API_KEY | POST https://api.openai.com/v1/responses"
            }
        );
    }
}

impl Profile {
    pub(crate) fn claude(
        mut self,
        name: &str,
        activation: Option<&str>,
    ) -> Result<(ClaudeProfile, Approval)> {
        let token = self.check_activation(activation)?;
        let preset = self
            .claude
            .remove(name)
            .context("Claude profile not requested by this project")?;
        Ok((
            preset,
            Approval {
                project: self.root,
                name: name.into(),
                token,
            },
        ))
    }

    pub(crate) fn codex(
        mut self,
        name: &str,
        activation: Option<&str>,
    ) -> Result<(CodexProfile, Approval)> {
        let token = self.check_activation(activation)?;
        let preset = self
            .codex
            .remove(name)
            .context("Codex profile not requested by this project")?;
        Ok((
            preset,
            Approval {
                project: self.root,
                name: name.into(),
                token,
            },
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShellProfile {
    #[serde(default)]
    pub auto_enter: bool,
    pub tools: Option<DevTools>,
    pub idle_timeout: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellRequest {
    profile: String,
    #[serde(default)]
    auto_enter: bool,
    #[serde(default)]
    tools: bool,
}

impl ShellProfile {
    pub(super) fn resolve(
        request: toml::Table,
        mut catalog: BTreeMap<String, Self>,
        hash: &mut Sha256,
        root: &Path,
    ) -> Result<(String, Self)> {
        let request: ShellRequest = request.try_into().context("capos.toml [shell]")?;
        let id = request.profile;
        ensure!(name(&id), "invalid shell profile name");
        let mut preset = catalog
            .remove(&id)
            .with_context(|| format!("shell {id} is not in catalog"))?;
        ensure!(
            preset.idle_timeout != Some(0),
            "idle_timeout must be positive"
        );
        preset.auto_enter = grant("shell.auto_enter", request.auto_enter, preset.auto_enter)?;
        if request.tools {
            resolve_tools(
                preset
                    .tools
                    .as_mut()
                    .context("shell.tools not granted by private catalog")?,
                hash,
                root,
            )?;
        } else {
            preset.tools = None;
        }
        Ok((id, preset))
    }

    pub fn idle_seconds(&self) -> u64 {
        self.idle_timeout
            .unwrap_or(crate::codex::DEFAULT_IDLE_TIMEOUT)
    }

    pub fn fish(&self) -> Option<PathBuf> {
        let binary = self.tools.as_ref()?.bundle.join("bin/fish");
        binary.is_file().then_some(binary)
    }

    pub(super) fn plan(&self, id: &str) {
        println!(
            "Shell {id}  native macOS  /bin/zsh | auto_enter={} | idle_timeout={} s",
            self.auto_enter,
            self.idle_seconds()
        );
        println!(
            "  offline | interactive PTY | filtered project copy | save file edits for review, including partial edits on failure"
        );
        if self.auto_enter {
            println!("  installed shell hook replaces the invoking shell, exit ends the session");
        }
        if let Some(tools) = &self.tools {
            println!(
                "  offline development tools {:?}, Cargo sources {:?} | local Git snapshot | fish={}",
                tools.bundle,
                tools.vendor,
                self.fish().is_some()
            );
        }
    }
}

impl Profile {
    pub(crate) fn shell(self, activation: Option<&str>) -> Result<(ShellProfile, Approval)> {
        let token = self.check_activation(activation)?;
        let (id, preset) = self.shell.context("shell not requested by this project")?;
        ensure!(
            activation.is_none() || preset.auto_enter,
            "automatic shell entry not granted"
        );
        Ok((
            preset,
            Approval {
                project: self.root,
                name: format!("shell:{id}"),
                token,
            },
        ))
    }
}
