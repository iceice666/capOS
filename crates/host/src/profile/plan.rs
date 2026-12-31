//! Show all grants before approving, including those outside --app.
use super::*;
use std::io;

impl Profile {
    pub fn plan(&self, name: Option<String>, args: &[String], full: bool) -> Result<ExitCode> {
        if let Some(name) = &name {
            self.app(name, args)?;
        }
        self.show_plan(name.as_deref(), full || !io::stdout().is_terminal(), false)?;
        Ok(ExitCode::SUCCESS)
    }

    fn show_plan(&self, app: Option<&str>, full: bool, confirming: bool) -> Result<()> {
        let token = self.approval_token()?;
        let approved = token.as_deref().is_some_and(|t| self.is_current(t));
        let status = if approved {
            "approved"
        } else if token.is_some() {
            "stale (configuration changed)"
        } else {
            "not approved"
        };
        println!("Project   {:?}", self.root);
        println!("Catalog   {:?}", self.config.join("catalog.toml"));
        println!("Approval  {status}");
        if !full {
            println!("Plan ID   {}", &self.fingerprint[..crate::SHORT_ID_LEN]);
        }
        if let Some(name) = app {
            println!("Arguments accepted for {name}. Approval covers the entire project.");
        }

        for (id, app) in &self.apps {
            let tool = &app.tool;
            println!("\nApp {id} as {}  (Linux VM)", tool.command);
            println!(
                "  Mount      {:?} -> /work/{} (cwd)\n  Files      {}\n  Env        {}",
                self.root.join(&tool.workspace),
                tool.workspace,
                match app.mode {
                    Mode::Ro => "read-only",
                    Mode::Scratch => "scratch, discard changes",
                    Mode::Review => "snapshot, review after success, approval required",
                },
                if app.lang { "LANG" } else { "none" }
            );
            if let Some((name, destination)) = &app.https {
                println!(
                    "  Network    {name}: {} (prefix itself and subpaths)",
                    destination.describe()
                );
                println!(
                    "  WARNING: this app can send readable data to this service through URLs and headers."
                );
            } else {
                println!("  Network    offline");
            }
            println!(
                "  Command    {}  (arguments {:?})",
                tool.entry, tool.arguments
            );
            println!("  Image      {:?}", tool.rootfs);
            if app.cargo_cache {
                println!(
                    "  Cache      private Cargo target cache: executable guest data, 64 MiB, 1 hour, exact inputs only"
                );
            }
        }
        if let Some((helper, libkrun)) = &self.runtime {
            println!("\nVM defaults");
            println!("  Helper     {helper:?}\n  libkrun    {libkrun:?}");
            println!("  Limits     2 CPUs | 4096 MiB | 600 s | 512 MiB control limit");
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        for (id, preset) in &self.codex {
            preset.plan(id);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        for (id, preset) in &self.claude {
            preset.plan(id);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some((id, preset)) = &self.shell {
            preset.plan(id);
        }

        println!();
        if confirming && token.is_some() {
            println!("Reapproval invalidates previous wrappers and pending reviews.");
        } else if !confirming {
            if approved {
                println!("Already approved. No further approval needed.");
            } else {
                println!("Run capos approve to confirm all permissions for this project.");
            }
        }
        // Preserve the final line consumed by scripts.
        if full {
            println!("fingerprint {}", self.fingerprint);
        }
        Ok(())
    }

    pub fn confirm(config: Option<PathBuf>, project: PathBuf) -> Result<ExitCode> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "interactive approval requires a terminal, or use --fingerprint with the full fingerprint from capos plan --full"
        );
        let reviewed = Self::load(config.clone(), project.clone())?;
        reviewed.show_plan(None, false, true)?;
        print!("Approve all permissions for this project? [y/N] ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        ensure!(
            answer.ends_with('\n')
                && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            "approval cancelled"
        );
        // Resolve the original paths again in case a symlink or policy changed
        // while the user was reading. Compare the full reviewed fingerprint.
        let result = Self::load(config, project)?.approve(&reviewed.fingerprint)?;
        println!("Approved {:?}", reviewed.root);
        Ok(result)
    }
}
