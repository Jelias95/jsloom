use serde_json::Value;
use std::{
    env, fs,
    os::unix::process::CommandExt,
    process::{Command, ExitCode},
};

fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let words = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>();
    let Ok(words) = words else {
        return Ok(ExitCode::FAILURE);
    };
    let [mode, manager, name, tail @ ..] = words.as_slice() else {
        return Ok(2.into());
    };
    if name.is_empty() || name.starts_with('-') {
        return Ok(2.into());
    }
    let (manifest, field, action) = match manager.as_str() {
        "npm" | "bun" => ("package.json", "scripts", "run"),
        "deno" => ("deno.json", "tasks", "task"),
        _ => return Ok(2.into()),
    };
    let text = fs::read_to_string(manifest)?;
    let data: Value = serde_json::from_str(&text)?;
    let Some(script) = data[field][name].as_str().filter(|s| !s.is_empty()) else {
        return Ok(ExitCode::FAILURE);
    };
    if mode == "plan" {
        println!("{script}");
        return Ok(ExitCode::SUCCESS);
    }
    let engine = env::var("DISPATCH_ENGINE").unwrap_or_default();
    if !engine.starts_with('/') {
        return Ok(2.into());
    }
    let mut command = Command::new(engine);
    match mode.as_str() {
        "guarded" => {
            command.args(["run", "--no-sync", name, "--"]);
        }
        "delegate" => {
            command.args([action, name]);
            if manager == "npm" {
                command.arg("--");
            }
        }
        _ => return Ok(2.into()),
    }
    Err(command.args(tail).exec().into())
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    run()
}
