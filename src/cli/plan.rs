//! `plan`, `apply` — owned by hg-zmi.6 (spec §3.3, §10).
//!
//! `plan [--json] <change…>` sends the raw words to the daemon, which parses them with the registered kinds.
//! A human at a terminal sees the plan and a `[y/n]` prompt; there is no bypass flag. An agent (a terminal
//! with an agent harness marker in its environment counts as one) runs `plan --json`, shows the plan to the
//! user and runs `apply <pl> --confirm <hash> --confirmed-by user-relay`; the harness asks the user to
//! approve that command (spec §3).
use crate::cli::daemon_error;
use crate::daemon::client::{CallMode, EXIT_STILL_RUNNING};
use clap::Subcommand;
use serde_json::{Value, json};

/// Exit code for an apply rejected because the plan was already applied (2 and 3 belong to `daemon::client`).
pub const EXIT_ALREADY_APPLIED: u8 = 4;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

/// Concise summary of plan commands shown by `herdr-graph plan --help`.
pub const PLAN_AFTER_HELP: &str = "\
Plan commands:
  teamspace     create | rename | retire | resurrect | adopt | release
  seat          create | activate | deactivate | rename | retire | resurrect | override | adopt | release
  clone         add | retire | purge
  instructions  set | clear <global|teamspace|seat> [<target>] <file> [--from <path>]
  manager       set | clear <seat|teamspace> [<manager-seat>]
  node-manager  set <seat>
  participation join | leave <seat> <thread>
  template      create | edit | copy <name> [--from <file.toml>]
  application   apply | retire <name> ...
  undo          <action-id>
  threads       reconnect --from <old> --to <new> --head <oid>

Notes:
  To stop managing an adopted tab or workspace without closing it, use `release` (not `retire`).";

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Build a plan for a change (e.g. `plan seat create foreman`).
    #[command(after_help = PLAN_AFTER_HELP)]
    Plan {
        #[arg(long)]
        json: bool,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        change: Vec<String>,
    },
    /// Apply a previously built plan.
    Apply {
        plan: String,
        #[arg(long)]
        confirm: Option<String>,
        #[arg(long)]
        confirmed_by: Option<String>,
    },
}

/// What `plan` does with the plan it just built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// `--json`: print the reply for an agent relay; never apply.
    Json,
    /// Terminal and no `--json`: show the plan and ask `[y/n]`.
    Prompt,
    /// Not a terminal and no `--json`: print the plan and a relay hint; never apply.
    PrintOnly,
}

/// Env vars an agent harness sets in its shell; with one present no `[y/n]` prompt is shown (spec §3.3).
pub const AGENT_MARKERS: [&str; 4] = [
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_SESSION_ID",
    "CODEX_THREAD_ID",
    "HERDR_GRAPH_SEAT",
];

pub fn agent_marker_present(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    AGENT_MARKERS
        .iter()
        .any(|k| get(k).is_some_and(|v| !v.is_empty()))
}

/// A terminal the `[y/n]` prompt may use: stdin is a terminal and no agent harness marker is set.
pub fn prompt_terminal(stdin_tty: bool, get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    stdin_tty && !agent_marker_present(get)
}

/// What an agent is told to do with a plan it cannot confirm itself.
pub fn relay_hint(plan: &str, hash: &str) -> String {
    format!(
        "show this plan to the user, then run herdr-graph apply {plan} --confirm {hash} --confirmed-by user-relay; the harness asks the user to approve it"
    )
}

pub fn decide(tty: bool, json: bool) -> Decision {
    if json {
        Decision::Json
    } else if tty {
        Decision::Prompt
    } else {
        Decision::PrintOnly
    }
}

pub fn run(cmd: Commands) -> anyhow::Result<ExitCode> {
    match cmd {
        Commands::Plan { json, mut change } => {
            // `plan seat create foo --json` lands in the trailing words; honor it as the flag.
            let trailing_json = change.iter().any(|w| w == "--json");
            change.retain(|w| w != "--json");
            plan_flow(change, json || trailing_json)
        }
        Commands::Apply {
            plan,
            confirm,
            confirmed_by,
        } => apply(plan, confirm, confirmed_by),
    }
}

/// The whole plan → confirm flow, reused by other command groups.
pub fn plan_flow(words: Vec<String>, json: bool) -> anyhow::Result<ExitCode> {
    let reply = match daemon_error::call("plan.create", json!({ "words": words }), CallMode::Ensure)
    {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    let tty = prompt_terminal(std::io::stdin().is_terminal(), |k| std::env::var_os(k));
    match decide(tty, json) {
        Decision::Json => {
            println!("{}", serde_json::to_string_pretty(&reply)?);
            Ok(ExitCode::SUCCESS)
        }
        Decision::PrintOnly => {
            print!("{}", reply["rendered"].as_str().unwrap_or_default());
            println!(
                "{}",
                relay_hint(
                    reply["plan_id"].as_str().unwrap_or("<pl>"),
                    reply["hash"].as_str().unwrap_or("<hash>"),
                )
            );
            Ok(ExitCode::SUCCESS)
        }
        Decision::Prompt => {
            print!("{}", reply["rendered"].as_str().unwrap_or_default());
            if reply["plan"]["repair_required"].is_string() {
                println!("not applied");
                return Ok(ExitCode::from(1));
            }
            print!("Apply this plan? [y/n] ");
            std::io::stdout().flush()?;
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line)?;
            if !matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                println!("not applied");
                return Ok(ExitCode::SUCCESS);
            }
            let result = match daemon_error::call(
                "plan.apply",
                json!({ "plan": reply["plan_id"], "confirm": reply["hash"], "mode": "tty" }),
                CallMode::Ensure,
            ) {
                Ok(v) => v,
                Err(code) => return Ok(code),
            };
            report_apply(&result)
        }
    }
}

fn apply(
    plan: String,
    confirm: Option<String>,
    confirmed_by: Option<String>,
) -> anyhow::Result<ExitCode> {
    let (Some(confirm), Some("user-relay")) = (confirm, confirmed_by.as_deref()) else {
        anyhow::bail!(
            "confirmation required; there is no bypass (apply <pl> --confirm <hash> --confirmed-by user-relay)"
        );
    };
    let result = match daemon_error::call(
        "plan.apply",
        json!({ "plan": plan, "confirm": confirm, "mode": "relay" }),
        CallMode::Ensure,
    ) {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    report_apply(&result)
}

/// Exit code for an operation state: 0 committed, 3 still running (admitted or applying), 1 anything else.
pub fn exit_for_state(state: &str) -> ExitCode {
    match state {
        "committed" => ExitCode::SUCCESS,
        "admitted" | "applying" => ExitCode::from(EXIT_STILL_RUNNING),
        _ => ExitCode::from(1),
    }
}

/// After the `"{op} {state}"` line: say how to follow an op that has not finished.
pub fn print_if_still_running(op: &str, state: &str) {
    if matches!(state, "admitted" | "applying") {
        println!("{op} still running — check with herdr-graph op {op}");
    }
}

/// Print the op id and state; exit 0 committed, 3 still running, 4 already applied, 1 otherwise.
fn report_apply(result: &Value) -> anyhow::Result<ExitCode> {
    let op = result["op"].as_str().unwrap_or("<op>");
    let state = result["state"].as_str().unwrap_or("unknown");
    println!("{op} {state}");
    print_if_still_running(op, state);
    if let Some(c) = result["commit"].as_str() {
        println!("commit {c}");
    }
    if let Some(hint) = result["next_hint"].as_str() {
        println!("{hint}");
    }
    if let Some(r) = result.get("rejection").filter(|r| r.is_object()) {
        println!(
            "{}: {}",
            r["reason"].as_str().unwrap_or("rejected"),
            r["explanation"].as_str().unwrap_or_default()
        );
    }
    if state == "rejected" && result["rejection"]["reason"].as_str() == Some("already_applied") {
        return Ok(ExitCode::from(EXIT_ALREADY_APPLIED));
    }
    Ok(exit_for_state(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(
        key: &'static str,
        value: &'static str,
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |k| (k == key).then(|| std::ffi::OsString::from(value))
    }

    #[test]
    fn agent_marker_blocks_the_prompt_on_a_terminal() {
        for marker in AGENT_MARKERS {
            assert_eq!(
                decide(prompt_terminal(true, env_with(marker, "x")), false),
                Decision::PrintOnly,
                "{marker}"
            );
        }
        assert_eq!(
            decide(prompt_terminal(true, |_| None), false),
            Decision::Prompt
        );
        assert_eq!(
            decide(
                prompt_terminal(true, env_with("CODEX_THREAD_ID", "")),
                false
            ),
            Decision::Prompt,
            "an empty value counts as unset"
        );
        assert_eq!(
            decide(prompt_terminal(false, |_| None), false),
            Decision::PrintOnly
        );
    }

    #[test]
    fn relay_hint_text() {
        assert_eq!(
            relay_hint("pl_1", "abc"),
            "show this plan to the user, then run herdr-graph apply pl_1 --confirm abc --confirmed-by user-relay; the harness asks the user to approve it"
        );
    }

    #[test]
    fn already_applied_reply_maps_to_distinct_exit() {
        let reply = |reason: &str| serde_json::json!({"op":"op_01","state":"rejected","rejection":{"reason":reason,"explanation":"plan pl_x was already applied by op_00"}});
        assert_eq!(
            report_apply(&reply("already_applied")).unwrap(),
            ExitCode::from(EXIT_ALREADY_APPLIED)
        );
        assert_eq!(
            report_apply(&reply("stale_plan")).unwrap(),
            ExitCode::from(1)
        );
    }

    #[test]
    fn exit_for_state_maps_still_running() {
        assert_eq!(
            exit_for_state("admitted"),
            ExitCode::from(EXIT_STILL_RUNNING)
        );
        assert_eq!(
            exit_for_state("applying"),
            ExitCode::from(EXIT_STILL_RUNNING)
        );
        assert_eq!(exit_for_state("committed"), ExitCode::SUCCESS);
        assert_eq!(exit_for_state("rejected"), ExitCode::from(1));
        assert_eq!(EXIT_STILL_RUNNING, 3);
    }

    #[test]
    fn slow_writer_reply_maps_to_still_running_exit() {
        // The daemon's reply for an op that outlived the request budget (see the plan tests).
        let reply = json!({"op": "op_01", "state": "admitted"});
        assert_eq!(
            report_apply(&reply).unwrap(),
            ExitCode::from(EXIT_STILL_RUNNING)
        );
    }
}
