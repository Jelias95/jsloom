use super::LaunchOptions;
use crate::{
    backend::{Checkout, Target},
    native, session,
};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{fs::File, process::ExitCode};

impl LaunchOptions {
    pub(crate) fn execute<'a>(
        &self,
        checkout: impl FnOnce() -> Result<Checkout<'a>>,
        target: Target<'_>,
        usage: &File,
    ) -> Result<ExitCode> {
        if self.dry_run {
            return match checkout().and_then(|checkout| self.preview(&checkout, &target)) {
                Err(err) if self.json => {
                    crate::json(&json!({"state":"blocked", "reason":format!("{err:#}")}))?;
                    Ok(ExitCode::FAILURE)
                }
                result => result,
            };
        }
        let launch = || checkout()?.launch(target, self.mode());
        let Some(path) = &self.report else {
            let (command, active) = launch()?;
            return session::handoff(command, &[usage, &active]);
        };
        let mut options = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .create_new(true)
            .write(true)
            .open(path)
            .with_context(|| format!("creating new report {}", path.display()))?;
        let result = launch().and_then(|(mut command, _active)| {
            command
                .status()
                .with_context(|| format!("launching {:?}", command.get_program()))
        });
        let report = match &result {
            Ok(status) => json!({"phase":"child", "exit_code": crate::exit_code(*status)}),
            Err(err) => json!({"phase":"jsloom", "error":format!("{err:#}")}),
        };
        serde_json::to_writer(file, &report)?;
        result.map(crate::exit)
    }

    fn preview(&self, checkout: &Checkout<'_>, target: &Target<'_>) -> Result<ExitCode> {
        let project = &checkout.project;
        target.validate(project)?;
        let (kind, name) = match target {
            Target::Script { name, .. } => ("script", name),
            Target::Binary { name, .. } => ("binary", name),
        };
        let inspection = checkout.db.inspect(project)?;
        let status = inspection.status;
        let ready = status == "ready";
        ensure!(
            !self.no_sync || ready,
            "{status}: --no-sync requires a current installation"
        );
        ensure!(
            status != "interrupted",
            "interrupted install; run jsl sync to recover first"
        );
        let manager = project.manager.split('@').next().unwrap_or_default();
        let install = if self.prepare {
            ensure!(!project.is_deno(), "Deno uses `jsl sync`, not prepare");
            native::prepare::compatible(project, &checkout.db)?;
            "prepare or reuse"
        } else if ready {
            "none expected"
        } else if manager == "npm"
            && project.locked()
            && !project.root.join("node_modules").try_exists()?
        {
            "npm ci"
        } else if manager == "npm" {
            "npm install"
        } else {
            "sync"
        };
        let can_sync = !self.no_sync && !self.prepare;
        let hooks = can_sync && manager != native::NAME;
        let lock_changes =
            can_sync && (manager == native::NAME || !project.locked() || install == "npm install");
        if self.json {
            crate::json(&json!({
                "state":"planned", "root":project.root, "package":project.package,
                "runtime":project.runtime(), "manager":project.manager, "selected_node":inspection.selected,
                "selected_manager":inspection.selected_tool, "status":status,
                "target": {"kind":kind, "name":name},
                "setup": {"expected":install, "may_download":!self.no_sync,
                    "may_write_dependencies":!self.no_sync, "may_change_lock":lock_changes,
                    "manager_hooks_allowed":hooks},
                "runs_project_code":true
            }))?;
        } else {
            println!("{}  [{status}]", project.package.display());
            println!(
                "  runtime: {}  manager: {}",
                project.runtime(),
                project.manager
            );
            println!("  setup: {install}");
            if self.no_sync {
                println!("  setup downloads and installs disabled");
            } else {
                println!("  setup may download tools and packages and write dependencies");
                if hooks {
                    println!("  install hooks follow manager policy and may modify files");
                } else {
                    println!("  install hooks blocked");
                }
                if lock_changes {
                    println!("  setup may update the lockfile");
                }
            }
            println!(
                "  run {kind}: {} (project code is not sandboxed)",
                name.escape_default()
            );
        }
        Ok(ExitCode::SUCCESS)
    }
}
