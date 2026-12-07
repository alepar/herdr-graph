//! `setup` — owned by hg-zmi.13 (spec §9).
use crate::bootstrap::setup_claude::{self, HookChange, Target};
use clap::Subcommand;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Install integration for a harness.
    Setup {
        #[command(subcommand)]
        target: SetupTarget,
    },
}

#[derive(Subcommand, Debug)]
pub enum SetupTarget {
    /// Install the Claude SessionStart hook and the seat and graph skills.
    Claude {
        /// Remove what setup installed; pre-existing artifacts stay.
        #[arg(long)]
        uninstall: bool,
    },
    /// Install the Codex SessionStart hook and the seat and graph skills.
    Codex {
        /// Remove what setup installed; pre-existing artifacts stay.
        #[arg(long)]
        uninstall: bool,
    },
}

pub fn run(cmd: Commands) -> anyhow::Result<ExitCode> {
    let (target, uninstall) = match cmd {
        Commands::Setup {
            target: SetupTarget::Claude { uninstall },
        } => (&setup_claude::CLAUDE, uninstall),
        Commands::Setup {
            target: SetupTarget::Codex { uninstall },
        } => (&setup_claude::CODEX, uninstall),
    };
    let config = target
        .resolve_dir(env_path(target.env_var).as_deref(), home().as_deref())
        .ok_or_else(|| anyhow::anyhow!("neither {} nor HOME is set", target.env_var))?;
    setup(target, &config, uninstall)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home() -> Option<PathBuf> {
    env_path("HOME")
}

fn setup(target: &Target, config: &Path, uninstall: bool) -> anyhow::Result<ExitCode> {
    let name = target.name;
    if uninstall {
        let r = setup_claude::uninstall_for(target, config)?;
        println!("{name} config: {}", config.display());
        println!(
            "hook: {}",
            if r.hook_removed {
                "removed"
            } else if r.hook_kept {
                "left in place (present before setup)"
            } else {
                "not installed"
            }
        );
        println!(
            "apply gate: {}",
            if r.gate_removed {
                "removed"
            } else if r.gate_kept {
                "rules file left in place (edited since setup wrote it)"
            } else {
                "not installed"
            }
        );
        if r.skills_removed.is_empty() {
            println!("skills: none installed");
        } else {
            println!("skills removed: {}", r.skills_removed.join(", "));
        }
        return Ok(ExitCode::SUCCESS);
    }
    let binary = std::env::current_exe()?.canonicalize()?;
    let r = setup_claude::install_for(target, config, &binary)?;
    println!("{name} config: {}", config.display());
    println!(
        "hook: {}",
        match r.hook {
            HookChange::Installed => "installed",
            HookChange::Updated => "updated",
            HookChange::Unchanged => "already installed",
        }
    );
    println!(
        "apply gate: {}",
        match r.gate {
            HookChange::Installed => "installed",
            HookChange::Updated => "updated",
            HookChange::Unchanged => "already installed",
        }
    );
    if r.skills_written.is_empty() {
        println!("skills: already installed");
    } else {
        println!("skills installed: {}", r.skills_written.join(", "));
    }
    if let Some(note) = target.trust_note(r.hook) {
        println!("{note}");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_trust_note_installed_and_updated_say_re_trust() {
        for change in [HookChange::Installed, HookChange::Updated] {
            let note = setup_claude::CODEX.trust_note(change).unwrap();
            assert!(
                note.contains("changed") && note.contains("re-trust"),
                "{note}"
            );
            assert!(!note.contains("start codex interactively"), "{note}");
        }
        assert_eq!(setup_claude::CLAUDE.trust_note(HookChange::Installed), None);
    }

    #[test]
    fn codex_trust_note_unchanged_says_start_codex() {
        let note = setup_claude::CODEX
            .trust_note(HookChange::Unchanged)
            .unwrap();
        assert!(note.contains("start codex interactively"), "{note}");
        assert!(!note.contains("re-trust"), "{note}");
    }
}
