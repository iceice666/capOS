//! Project files may name native presets. Only the private catalog can
//! choose executables, authentication, preferences and export policy.
use super::*;
use crate::changeset::Approval;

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
    pub tools: Option<crate::codex::tools::DevTools>,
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
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

pub(super) trait Preset {
    fn resolve(&mut self, hash: &mut Sha256, root: &Path) -> Result<&str>;
}

pub(super) fn resolve<T: Preset>(
    requested: Vec<String>,
    mut catalog: BTreeMap<String, T>,
    commands: &mut BTreeSet<String>,
    hash: &mut Sha256,
    root: &Path,
) -> Result<BTreeMap<String, T>> {
    let mut profiles = BTreeMap::new();
    for id in requested {
        ensure!(name(&id), "invalid native profile name");
        let mut preset = catalog
            .remove(&id)
            .with_context(|| format!("{id} is not in catalog or requested twice"))?;
        let command = preset.resolve(hash, root)?;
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
    fn resolve(&mut self, hash: &mut Sha256, root: &Path) -> Result<&str> {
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
        if let Some(tools) = &mut self.tools {
            tools.bundle = trusted(hash, root, &tools.bundle, true)?;
            if let Some(vendor) = &mut tools.vendor {
                *vendor = trusted(hash, root, vendor, true)?;
            }
            tools.validate()?;
        }
        Ok(&self.command)
    }
}

impl Preset for ClaudeProfile {
    fn resolve(&mut self, hash: &mut Sha256, root: &Path) -> Result<&str> {
        self.binary = executable(hash, root, &self.binary, self.timeout, self.max_requests)?;
        Ok(&self.command)
    }
}

impl ClaudeProfile {
    pub(super) fn plan(&self, id: &str) {
        println!(
            "Claude {id} as {}  native macOS  {:?}",
            self.command, self.binary
        );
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
            self.model.as_deref().unwrap_or("inherited or default"),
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
    ) -> Result<(ClaudeProfile, PathBuf)> {
        self.check_activation(activation)?;
        let preset = self
            .claude
            .remove(name)
            .context("Claude profile not requested by this project")?;
        Ok((preset, self.root))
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
