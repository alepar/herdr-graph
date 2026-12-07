//! `daemon` — owned by hg-zmi.4.
use crate::config::Env;
use crate::daemon::client::{EXIT_NO_INSTANCE, instance_or_none};
use crate::daemon::ensure::{EnsureOutcome, STARTUP_WAIT, ensure};
use clap::Subcommand;
use std::process::ExitCode;

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Run the graph daemon (or ensure one is running).
    Daemon {
        #[arg(long)]
        ensure: bool,
    },
}

pub fn run(cmd: Commands) -> anyhow::Result<ExitCode> {
    let Commands::Daemon {
        ensure: ensure_only,
    } = cmd;
    let env = Env::from_process();
    if ensure_only {
        match ensure(&env, STARTUP_WAIT)? {
            EnsureOutcome::NoInstance => {}
            EnsureOutcome::AlreadyRunning { pid } => println!("daemon already running (pid {pid})"),
            EnsureOutcome::Started { pid } => println!("daemon started (pid {pid})"),
        }
        return Ok(ExitCode::SUCCESS);
    }
    let Some(root) = instance_or_none() else {
        return Ok(ExitCode::from(EXIT_NO_INSTANCE));
    };
    crate::daemon::run_foreground(&root, env.herdr_socket.as_deref())?;
    Ok(ExitCode::SUCCESS)
}
