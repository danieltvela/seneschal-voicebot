//! Manual Herdr smoke test.
//!
//! Run inside a Herdr-managed pane:
//!
//! ```bash
//! cargo run -p seneschal-agents --example herdr_smoke -- \
//!   --agent pi --kind pi --task "Responde solo con: ok"
//! ```

use std::time::Duration;

use seneschal_agents::herdr_session::{
    HerdrPromptResult, HerdrRunner, HerdrSessionManager, ProcessHerdrRunner,
};

fn arg_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn print_raw_json(runner: &dyn HerdrRunner, args: &[&str]) {
    let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    println!("$ herdr {}", owned.join(" "));
    match runner.run(&owned) {
        Ok(value) => println!("{value:#}"),
        Err(error) => println!("ERROR: {error}"),
    }
}

fn print_raw_text(runner: &dyn HerdrRunner, args: &[&str]) {
    let owned: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    println!("$ herdr {}", owned.join(" "));
    match runner.run_text(&owned) {
        Ok(text) => println!("{text}"),
        Err(error) => println!("ERROR: {error}"),
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "usage: herdr_smoke [--agent pi] [--kind pi] [--cwd DIR] [--task TEXT] [--timeout SECS] [--raw]"
        );
        return Ok(());
    }

    let raw = args.iter().any(|arg| arg == "--raw");
    let agent = arg_value(&args, "--agent").unwrap_or_else(|| "pi".to_string());
    let kind = arg_value(&args, "--kind").unwrap_or_else(|| "pi".to_string());
    let cwd = arg_value(&args, "--cwd").unwrap_or_else(|| {
        std::env::current_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string())
    });
    let task = arg_value(&args, "--task").unwrap_or_else(|| "Responde solo con: ok".to_string());
    let timeout_secs = arg_value(&args, "--timeout")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(120);

    let manager = HerdrSessionManager::from_env()?;
    let launch_command = (!kind.is_empty()).then_some(kind.as_str());
    let session = manager.ensure(&agent, launch_command, &cwd)?;

    println!(
        "agent={} pane={} cwd={} created_by_us={}",
        session.agent_name, session.pane_id, session.cwd, session.created_by_us
    );
    println!(
        "status before: {}",
        manager.status(&session.agent_name)?.as_str()
    );

    if raw {
        let runner = ProcessHerdrRunner::new("herdr");
        print_raw_text(&runner, &["status"]);
        print_raw_text(&runner, &["agent"]);
        print_raw_json(&runner, &["agent", "list"]);
        print_raw_json(&runner, &["agent", "get", session.agent_name.as_str()]);
        print_raw_text(
            &runner,
            &[
                "agent",
                "read",
                session.agent_name.as_str(),
                "--source",
                "recent-unwrapped",
                "--lines",
                "120",
            ],
        );
        if !session.pane_id.is_empty() {
            print_raw_text(
                &runner,
                &[
                    "pane",
                    "read",
                    session.pane_id.as_str(),
                    "--source",
                    "recent-unwrapped",
                    "--lines",
                    "120",
                ],
            );
        }
    }

    match manager.prompt(
        &session.agent_name,
        &task,
        Duration::from_secs(timeout_secs),
    ) {
        HerdrPromptResult::Completed { text } => println!("COMPLETED:\n{text}"),
        HerdrPromptResult::Blocked { text } => println!("BLOCKED:\n{text}"),
        HerdrPromptResult::Busy { status, text } => {
            println!("BUSY ({}):\n{text}", status.as_str());
        }
        HerdrPromptResult::Unknown { text } => println!("UNKNOWN:\n{text}"),
        HerdrPromptResult::Timeout { text, uncertain } => {
            println!("TIMEOUT (uncertain={uncertain}):\n{text}");
        }
        HerdrPromptResult::Error(error) => println!("ERROR: {error}"),
    }

    println!(
        "status after: {}",
        manager.status(&session.agent_name)?.as_str()
    );
    Ok(())
}
