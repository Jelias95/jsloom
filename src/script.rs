use crate::{manager, node::Node, project::Project};
use anyhow::{Context, Result};
#[cfg(unix)]
use std::fmt::Write;
use std::{env, ffi::OsString, path::Path, process::Command};

pub fn run(
    home: &Path,
    node: &Node,
    project: &Project,
    manager: Option<&manager::Manager>,
    script: &str,
    args: &[OsString],
) -> Result<Command> {
    let body = project.scripts[script].as_str().context("missing script")?;
    let pre = format!("pre{script}");
    let post = format!("post{script}");
    let single = !project.scripts[&pre].is_string() && !project.scripts[&post].is_string();
    let direct = single
        && node.version != "none"
        && literal(body)
        && !project.root.join(".pnp.cjs").try_exists()?
        && !project.root.join(".pnp.js").try_exists()?;
    let mut words = body.split_ascii_whitespace();
    let command = if direct {
        match words.next() {
            Some("node") if manager::local_path(project, "node").is_none() => {
                Some(manager::executable(&node.bin, "node"))
            }
            Some(name) if manager.is_some() && local_name(name) => {
                manager::local_path(project, name)
            }
            _ => None,
        }
    } else {
        None
    };
    let mut cmd = if let Some(program) = command {
        let mut cmd = manager::script_command(home, node, project, manager, &program)?;
        cmd.args(words).args(args);
        cmd
    } else if let Some(pm) = manager {
        return pm.run(home, node, &project.package, script, args);
    } else {
        #[cfg(windows)]
        {
            let cwd = env::current_dir()?;
            let mut cmd = manager::command(home, node, &node.bin, "npm")?;
            cmd.current_dir(&project.package)
                .env("INIT_CWD", cwd)
                .args(["run", script, "--"])
                .args(args);
            return Ok(cmd);
        }
        #[cfg(unix)]
        {
            let mut cmd = manager::script_command(home, node, project, None, Path::new("/bin/sh"))?;
            if single {
                cmd.arg("-c");
                if args.is_empty() {
                    cmd.arg(body);
                } else {
                    cmd.arg(format!("{body} \"$@\""));
                }
                cmd.arg("jsl").args(args);
            } else {
                lifecycle(&mut cmd, project, [&pre, script, &post], args)?;
            }
            cmd
        }
    };
    cmd.current_dir(&project.package)
        .env("npm_package_json", project.package.join("package.json"))
        .env("npm_lifecycle_script", body)
        .env("npm_lifecycle_event", script)
        .env("INIT_CWD", env::current_dir()?);
    Ok(cmd)
}

// Only skip the shell when splitting on whitespace is exactly the script's argument grammar.
fn literal(body: &str) -> bool {
    body.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b" \t_./:@=,+-".contains(&b))
}

fn local_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[cfg(unix)]
fn lifecycle(
    cmd: &mut Command,
    project: &Project,
    events: [&str; 3],
    args: &[OsString],
) -> Result<()> {
    let mut line = String::new();
    for event in events {
        let Some(text) = project.scripts[event].as_str() else {
            continue;
        };
        if !line.is_empty() {
            line.push_str(" && ");
        }
        let quote = |s: &str| s.replace('\'', "'\\''");
        let pass = event == events[1] && !args.is_empty();
        let text = quote(text);
        write!(
            line,
            "npm_lifecycle_event='{}' npm_lifecycle_script='{text}' /bin/sh -c '{text}{}' jsl",
            quote(event),
            if pass { " \"$@\"" } else { "" }
        )?;
        if pass {
            line.push_str(" \"$@\"");
        }
    }
    cmd.args(["-c", &line, "jsl"]).args(args);
    Ok(())
}
