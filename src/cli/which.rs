use crate::{manager, node, registry, shell};
use anyhow::{Result, bail, ensure};
use serde_json::json;
use std::{path::Path, process::ExitCode};

pub fn run(
    home: &Path,
    cwd: &Path,
    preferred: Option<&str>,
    tool: &str,
    machine: bool,
) -> Result<ExitCode> {
    let spec = if tool == "node" {
        shell::selection(cwd, preferred)?.0
    } else if let Some(spec) = tool.strip_prefix("node@") {
        ensure!(!spec.is_empty(), "expected node@SPEC, e.g. node@22");
        spec.to_owned()
    } else {
        bail!("expected node or node@SPEC, got {tool:?}");
    };
    let Some(node) = node::local(home, &spec)? else {
        if machine {
            crate::json(&json!({
                "spec": &spec,
                "selected_node": null,
                "executable": null
            }))?;
        }
        let mut message = format!(
            "no local Node matches {spec}; run `jsl install node@<version>` or `jsl sync` in a trusted project"
        );
        if node::managed_only() {
            message.push_str("; JSLOOM_MANAGED_ONLY=1 disables borrowing");
        }
        eprintln!("jsl: which node: {message}");
        return Ok(ExitCode::FAILURE);
    };
    let selected = registry::selected_node_from(home, node);
    let executable = manager::executable(Path::new(&selected.path), "node");
    ensure!(
        executable.is_absolute(),
        "resolved Node executable is not absolute: {}",
        executable.display()
    );
    if machine {
        crate::json(&json!({
            "spec": &spec,
            "selected_node": &selected,
            "executable": &executable
        }))?;
    } else {
        println!("{}", executable.display());
    }
    Ok(ExitCode::SUCCESS)
}
