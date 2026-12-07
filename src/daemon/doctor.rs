//! `doctor`: installation and instance diagnostics (spec §10).
use super::client::Client;
use crate::bootstrap::instructions::{listed_finding, seat_specific_findings};
use crate::bootstrap::setup_claude;
use crate::config::{Env, InstancePaths, InstanceSource, plugin_config_dir_via_herdr, socket_path};
use crate::journal::{Journal, OpRow};
use crate::model::CloneLifecycle;
use crate::model::common::{Availability, Lifecycle};
use crate::model::operation::OpState;
use crate::model::request::RequestStatus;
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::ports::store::{ObjectLocation, Store, StoreError};
use crate::store::GitStore;
use crate::store::instruction_source::{self, InstructionScope};
use crate::store::layout;
use crate::store::tree::{CommitView, TreeRead};
use crate::threads::discovery::{DiscoveryInputs, Source, resolve_state_dir};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    /// A degraded but working setup: printed `[WARN]`, does not fail doctor (`ok` stays true).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub warn: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<Check>,
}

impl DoctorReport {
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }
}

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        ok,
        warn: false,
        detail: detail.into(),
    }
}

fn warn_check(name: &str, detail: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        ok: true,
        warn: true,
        detail: detail.into(),
    }
}

/// Paths recorded in `.graph-local/worktree_dirty`: JSON lines `{"path":…,"op":…,"at":…}` (written by the writer).
/// Unparsable lines are skipped; a missing file is "no entries".
pub fn read_worktree_dirty(file: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["path"].as_str().map(str::to_owned))
        .collect()
}

/// The `threads` check: where the herdr-threads state dir was found (or why not), then the daemon's own view
/// of the connection. A missing install (discovery `Ok(None)`) is a `[WARN]` unless the daemon reports it is
/// connected: graph works without threads, degraded. A found dir is ok without a daemon and, with one, follows its
/// `connected` (found but disconnected is `[FAIL]`). A discovery error (ambiguous install) is `[FAIL]`.
fn threads_check(
    resolved: Result<Option<(PathBuf, Source)>, String>,
    component: Option<&Value>,
) -> Check {
    let not_found = matches!(resolved, Ok(None));
    let (found, mut detail) = match &resolved {
        Ok(Some((dir, source))) => (true, format!("state dir {} ({source})", dir.display())),
        Ok(None) => (
            false,
            "not found (no herdr-threads state directory in the default places; install/start herdr-threads or set \
             threads_state_dir in config.toml); graph works without threads but has no channels, \
             notifications or summarizer delivery"
                .to_string(),
        ),
        Err(why) => (false, format!("not found ({why})")),
    };
    let Some(c) = component else {
        return if not_found {
            warn_check("threads", detail)
        } else {
            check("threads", found, detail)
        };
    };
    let connected = c["connected"].as_bool().unwrap_or(false);
    if connected {
        detail.push_str(&format!(
            "; daemon connected, capability {}",
            c["capability"]
        ));
    } else {
        let why = c["error"]
            .as_str()
            .or(c["note"].as_str())
            .unwrap_or("no reason reported");
        detail.push_str(&format!("; daemon not connected: {why}"));
        // A daemon older than 3.5.0 refused graph's v4 service session (adapter `level_refused`), or a 3.5.x
        // daemon failed graph's descriptor version check (adapter `daemon_floor`).
        if why.contains("service_session_v4") || why.contains("must be at least 3.6.0") {
            detail.push_str(
                "; upgrade step: install herdr-threads >= 3.6.0 and restart the herdr-threads daemon \
                 (graph registers service_session_v4 and has no fallback to v3)",
            );
        }
    }
    if !connected && not_found {
        warn_check("threads", detail)
    } else {
        check("threads", connected, detail)
    }
}

/// The `restart held` / `resurrect held` check: clones whose seat is still held by threads (the `clones`
/// status component's `restart_held` or `resurrect_held` rows). A `[WARN]` naming each seat, its pane,
/// why, and the operator remedy; `None` when no seat is held.
fn held_check(clones: Option<&Value>, key: &str, label: &str) -> Option<Check> {
    let rows = clones?[key].as_array()?;
    if rows.is_empty() {
        return None;
    }
    let items: Vec<String> = rows
        .iter()
        .map(|r| {
            format!(
                "{} seat {} on pane {}: {}; {}",
                r["name"].as_str().unwrap_or("?"),
                r["seat"].as_str().unwrap_or("?"),
                r["pane"].as_str().unwrap_or("unknown"),
                r["reason"].as_str().unwrap_or("?"),
                r["remedy"].as_str().unwrap_or("?"),
            )
        })
        .collect();
    Some(warn_check(label, capped(&items)))
}

const LIST_CAP: usize = 10;

/// `a; b; c; +N more` for lists longer than [`LIST_CAP`].
fn capped(items: &[String]) -> String {
    let mut out = items
        .iter()
        .take(LIST_CAP)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    if items.len() > LIST_CAP {
        out.push_str(&format!("; +{} more", items.len() - LIST_CAP));
    }
    out
}

/// `writer_halted` is a nullable reason string published by the daemon's `writer` status component.
fn writer_check(component: Option<&Value>) -> Check {
    match component {
        None => check("writer", true, "not reported by daemon"),
        Some(w) => match w["writer_halted"].as_str() {
            Some(reason) => check(
                "writer",
                false,
                format!("halted: {reason} — fix the cause, then run herdr-graph writer resume"),
            ),
            None => check("writer", true, "running"),
        },
    }
}

fn failed_ops_check(rows: &[OpRow]) -> Check {
    if rows.is_empty() {
        return check("failed ops", true, "none");
    }
    let items: Vec<String> = rows
        .iter()
        .map(|r| {
            let reason = r
                .rejection
                .as_ref()
                .map_or("no reason recorded", |x| x.reason.as_str());
            format!("{} {}: {reason}", r.op, r.request.kind.as_str())
        })
        .collect();
    check(
        "failed ops",
        false,
        format!(
            "{} failed: {} — herdr-graph cancel <op> to dismiss",
            rows.len(),
            capped(&items)
        ),
    )
}

#[cfg(test)]
fn unknown_objects_check(tree: &dyn TreeRead) -> Check {
    let loaded = (|| -> Result<_, StoreError> {
        Ok((layout::list_teamspaces(tree)?, layout::all_seats(tree)?))
    })();
    match loaded {
        Ok((ts, seats)) => unknown_objects_check_with(tree, &ts, &seats),
        Err(e) => check(
            "unknown objects",
            false,
            format!("cannot read the graph: {e}"),
        ),
    }
}

fn unknown_objects_check_with(
    tree: &dyn TreeRead,
    teamspaces: &[(ObjectLocation, TeamspaceRecord)],
    seats: &[(ObjectLocation, SeatRecord)],
) -> Check {
    let mut names = Vec::new();
    for (_, t) in teamspaces {
        if t.lifecycle != Lifecycle::Retired && t.runtime.availability == Availability::Unknown {
            names.push(format!("teamspace {}", t.name));
        }
    }
    for (_, s) in seats {
        if s.lifecycle != Lifecycle::Retired && s.runtime.availability == Availability::Unknown {
            names.push(format!("seat {}", s.name));
        }
    }
    let read = (|| -> Result<(), StoreError> {
        for (loc, _) in seats {
            for (_, c) in layout::list_clones(tree, &loc.folder)? {
                if c.lifecycle != CloneLifecycle::Retired
                    && c.runtime.availability == Availability::Unknown
                {
                    names.push(format!("clone {}", c.name));
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = read {
        return check(
            "unknown objects",
            false,
            format!("cannot read the graph: {e}"),
        );
    }
    if names.is_empty() {
        return check("unknown objects", true, "none");
    }
    check(
        "unknown objects",
        false,
        format!(
            "{} with unknown availability: {}",
            names.len(),
            capped(&names)
        ),
    )
}

/// harness_gate (spec §3.4): per harness whose owned SessionStart hook is installed, the apply gate's presence.
pub fn harness_gate_checks(claude: Option<&Path>, codex: Option<&Path>) -> Vec<Check> {
    use crate::bootstrap::setup_claude::{CLAUDE, CODEX, gate_installed, owned_hook_installed};
    let mut out = Vec::new();
    for (name, target, dir) in [("claude", &CLAUDE, claude), ("codex", &CODEX, codex)] {
        let Some(dir) = dir else { continue };
        let label = format!("harness_gate {name}");
        match owned_hook_installed(target, dir) {
            Ok(false) => continue,
            Err(e) => {
                out.push(warn_check(&label, e.to_string()));
                continue;
            }
            Ok(true) => {}
        }
        out.push(match gate_installed(target, dir) {
            Ok(true) => check(&label, true, "apply ask rule present"),
            Ok(false) => warn_check(&label, format!("run herdr-graph setup {name}")),
            Err(e) => warn_check(&label, e.to_string()),
        });
    }
    out
}

/// harness_hook: per harness with an owned SessionStart hook, whether the installed command is the current one
/// (an older one runs but cannot record the loaded session), and for Codex that a changed hook needs a fresh
/// trust. Graph cannot read Codex trust and never writes it.
pub fn harness_hook_checks(claude: Option<&Path>, codex: Option<&Path>) -> Vec<Check> {
    use crate::bootstrap::setup_claude::{CLAUDE, CODEX, owned_hook_current};
    let mut out = Vec::new();
    for (name, target, dir) in [("claude", &CLAUDE, claude), ("codex", &CODEX, codex)] {
        let Some(dir) = dir else { continue };
        let label = format!("harness_hook {name}");
        match owned_hook_current(target, dir) {
            Ok(None) => {}
            Err(e) => out.push(warn_check(&label, e.to_string())),
            Ok(Some(false)) => out.push(warn_check(
                &label,
                format!("outdated herdr-graph hook; run herdr-graph setup {name}"),
            )),
            Ok(Some(true)) if name == "codex" => out.push(warn_check(
                &label,
                "Codex runs a changed hook only after you trust it in /hooks; graph cannot check Codex trust",
            )),
            Ok(Some(true)) => out.push(check(&label, true, "current")),
        }
    }
    out
}

/// instruction_files (spec §2.2a, §4.1): every part of every live seat's render that the renderer replaces
/// with the placeholder, found through the renderer's own part list.
#[cfg(test)]
pub(crate) fn instruction_files_check(tree: &dyn TreeRead) -> Vec<Check> {
    let loaded = (|| -> Result<_, StoreError> {
        Ok((layout::list_teamspaces(tree)?, layout::all_seats(tree)?))
    })();
    match loaded {
        Ok((ts, seats)) => instruction_files_check_with(tree, &ts, &seats),
        Err(e) => vec![warn_check(
            "instruction_files",
            format!("cannot read the graph: {e}"),
        )],
    }
}

fn instruction_files_check_with(
    tree: &dyn TreeRead,
    teamspaces: &[(ObjectLocation, TeamspaceRecord)],
    seats: &[(ObjectLocation, SeatRecord)],
) -> Vec<Check> {
    let mut scopes = vec![InstructionScope::Global];
    for (_, t) in teamspaces {
        if t.lifecycle != Lifecycle::Retired {
            scopes.push(InstructionScope::Teamspace(t.id.clone()));
        }
    }
    let mut seen = BTreeSet::new();
    let mut details: Vec<String> = Vec::new();
    let mut add = |d: String| {
        if seen.insert(d.clone()) {
            details.push(d);
        }
    };
    for scope in &scopes {
        match instruction_source::list_files(tree, scope) {
            Ok(files) => {
                for f in files {
                    match listed_finding(tree, &f) {
                        Ok(Some(x)) => add(format!("{}: {}", x.path, x.reason)),
                        Ok(None) => {}
                        Err(e) => add(format!("{}: {e}", f.path.as_str())),
                    }
                }
            }
            Err(e) => add(e.to_string()),
        }
    }
    for (loc, seat) in seats {
        if seat.lifecycle == Lifecycle::Retired {
            continue;
        }
        match seat_specific_findings(tree, loc, seat) {
            Ok(findings) => {
                for x in findings {
                    add(format!("{}: {}", x.path, x.reason));
                }
            }
            Err(e) => add(format!(
                "seat {}: cannot render instructions: {e}",
                seat.name
            )),
        }
    }
    if details.is_empty() {
        return vec![check(
            "instruction_files",
            true,
            "all instruction files admissible",
        )];
    }
    details
        .into_iter()
        .map(|d| warn_check("instruction_files", d))
        .collect()
}

fn undeliverable_check(tree: &dyn TreeRead) -> Check {
    let reqs = match layout::list_requests(tree) {
        Ok(r) => r,
        Err(e) => {
            return check(
                "undeliverable requests",
                false,
                format!("cannot read the graph: {e}"),
            );
        }
    };
    let items: Vec<String> = reqs
        .iter()
        .filter(|(_, r)| matches!(r.status, RequestStatus::Pending | RequestStatus::Delivered))
        .filter_map(|(_, r)| {
            r.undeliverable
                .as_ref()
                .map(|why| format!("{}: {why}", r.id))
        })
        .collect();
    if items.is_empty() {
        check("undeliverable requests", true, "none")
    } else {
        check(
            "undeliverable requests",
            false,
            format!("{} stuck: {}", items.len(), capped(&items)),
        )
    }
}

fn worktree_dirty_check(entries: &[String]) -> Check {
    if entries.is_empty() {
        check("worktree_dirty", true, "no entries")
    } else {
        check(
            "worktree_dirty",
            false,
            format!("{} entries: {}", entries.len(), entries.join(", ")),
        )
    }
}

/// Read side of the instance-derived lines: the graph at head and the journal, both read-only.
fn instance_checks(root: &Path, store: Result<&GitStore, &StoreError>, checks: &mut Vec<Check>) {
    let paths = InstancePaths::new(root);
    match store
        .map_err(|e| e.to_string())
        .and_then(|s| s.head().map(|h| (s, h)).map_err(|e| e.to_string()))
    {
        Ok((store, head)) => {
            let view = CommitView { store, at: head };
            let loaded = (|| -> Result<_, StoreError> {
                Ok((layout::list_teamspaces(&view)?, layout::all_seats(&view)?))
            })();
            match loaded {
                Ok((teamspaces, seats)) => {
                    checks.push(unknown_objects_check_with(&view, &teamspaces, &seats));
                    checks.extend(instruction_files_check_with(&view, &teamspaces, &seats));
                }
                Err(e) => {
                    checks.push(check(
                        "unknown objects",
                        false,
                        format!("cannot read the graph: {e}"),
                    ));
                    checks.push(warn_check(
                        "instruction_files",
                        format!("cannot read the graph: {e}"),
                    ));
                }
            }
            checks.push(undeliverable_check(&view));
        }
        Err(e) => {
            checks.push(check(
                "unknown objects",
                false,
                format!("cannot read the graph: {e}"),
            ));
            checks.push(check(
                "undeliverable requests",
                false,
                format!("cannot read the graph: {e}"),
            ));
        }
    }
    if !paths.journal.exists() {
        checks.push(check("failed ops", true, "no journal yet"));
        return;
    }
    let journal = match Journal::open(&paths.journal) {
        Ok(j) => j,
        Err(e) => {
            checks.push(check(
                "failed ops",
                false,
                format!("cannot read the journal: {e}"),
            ));
            return;
        }
    };
    match journal.list(&[OpState::Failed], 50) {
        Ok(rows) => checks.push(failed_ops_check(&rows)),
        Err(e) => checks.push(check(
            "failed ops",
            false,
            format!("cannot read the journal: {e}"),
        )),
    }
    use crate::model::effect::EffectStatus::{BlockedNeedsHuman, Failed, NeedsRevision};
    let pending = journal
        .notice_counts()
        .map(|c| c.get("pending").copied().unwrap_or(0));
    match (
        journal.effects_with_status(&[NeedsRevision, BlockedNeedsHuman, Failed]),
        pending,
    ) {
        (Ok(rows), Ok(pending)) => checks.push(attention_effects_check(&rows, pending)),
        (Err(e), _) => checks.push(check(
            "attention effects",
            false,
            format!("cannot read the journal: {e}"),
        )),
        (_, Err(e)) => checks.push(check(
            "attention effects",
            false,
            format!("cannot read the journal: {e}"),
        )),
    }
}

/// Effects in `NeedsRevision`, `BlockedNeedsHuman` or `Failed`, with their last error, and how many of their
/// notices have not reached the requester yet.
fn attention_effects_check(
    rows: &[crate::model::effect::EffectRecord],
    pending_notices: u64,
) -> Check {
    if rows.is_empty() {
        return check("attention effects", true, "none");
    }
    let items: Vec<String> = rows
        .iter()
        .rev()
        .map(|r| {
            let err = r.last_error.as_deref().unwrap_or("no error recorded");
            format!(
                "{} {} {}: {err}",
                r.kind.as_str(),
                r.object,
                r.status.as_str()
            )
        })
        .collect();
    let mut detail = format!(
        "{} effect(s) need attention: {}",
        rows.len(),
        capped(&items)
    );
    if pending_notices > 0 {
        detail.push_str(&format!("; {pending_notices} notice(s) not yet delivered"));
    }
    warn_check("attention effects", detail)
}

pub fn doctor(env: &Env) -> DoctorReport {
    let mut checks = Vec::new();
    let claude =
        setup_claude::CLAUDE.resolve_dir(env.claude_config_dir.as_deref(), env.home.as_deref());
    let codex = setup_claude::CODEX.resolve_dir(env.codex_home.as_deref(), env.home.as_deref());
    checks.extend(harness_gate_checks(claude.as_deref(), codex.as_deref()));
    checks.extend(harness_hook_checks(claude.as_deref(), codex.as_deref()));
    let Some((root, source)) = crate::config::locate_instance(env, &plugin_config_dir_via_herdr)
    else {
        checks.push(check(
            "instance",
            false,
            "no instance configured — run herdr-graph init",
        ));
        return DoctorReport { checks };
    };
    let src = match &source {
        InstanceSource::EnvVar => {
            format!("{} via HERDR_GRAPH_INSTANCE", crate::config::ENV_INSTANCE)
        }
        InstanceSource::PluginConfig(p) | InstanceSource::UserConfig(p) => {
            format!("via {}", p.display())
        }
    };
    checks.push(check(
        "instance",
        true,
        format!("{} ({src})", root.display()),
    ));

    let store = crate::store::GitStore::open(&root);
    match &store {
        Ok(_) => checks.push(check("instance repo", true, "opens, graph.toml on main")),
        Err(e) => checks.push(check("instance repo", false, e.to_string())),
    }

    let sock = socket_path(&root);
    let mut client = Client::connect(&sock, Duration::from_secs(2)).ok();
    let hello_reply = client
        .as_mut()
        .and_then(|c| c.call("hello", serde_json::json!({})).ok());
    match &hello_reply {
        Some(h) => checks.push(check(
            "daemon",
            true,
            format!("pid {} on {}", h["pid"], sock.display()),
        )),
        None => checks.push(check(
            "daemon",
            false,
            format!("not reachable at {}", sock.display()),
        )),
    }

    match (
        &env.herdr_socket,
        hello_reply
            .as_ref()
            .and_then(|h| h["herdr_socket"].as_str()),
    ) {
        (Some(mine), Some(theirs)) if Path::new(theirs) == mine.as_path() => {
            checks.push(check("daemon herdr socket", true, theirs.to_string()));
        }
        (Some(mine), Some(theirs)) => checks.push(check(
            "daemon herdr socket",
            false,
            format!("daemon uses {theirs}; this pane uses {}", mine.display()),
        )),
        (None, Some(theirs)) => checks.push(check(
            "daemon herdr socket",
            true,
            format!("{theirs} (HERDR_SOCKET_PATH unset here)"),
        )),
        (_, None) => checks.push(check("daemon herdr socket", false, "no daemon to compare")),
    }

    match &env.herdr_socket {
        None => checks.push(check(
            "herdr socket",
            false,
            "HERDR_SOCKET_PATH unset (not inside Herdr)",
        )),
        Some(p) => match std::os::unix::net::UnixStream::connect(p) {
            Ok(_) => checks.push(check(
                "herdr socket",
                true,
                format!("{} reachable", p.display()),
            )),
            Err(e) => checks.push(check(
                "herdr socket",
                false,
                format!("{}: {e}", p.display()),
            )),
        },
    }

    checks.push(worktree_dirty_check(&read_worktree_dirty(
        &InstancePaths::new(&root).worktree_dirty,
    )));
    instance_checks(&root, store.as_ref(), &mut checks);

    let status = if hello_reply.is_some() {
        client
            .as_mut()
            .and_then(|c| c.call("status", serde_json::json!({})).ok())
    } else {
        None
    };
    let comp = |name: &str| {
        status
            .as_ref()
            .and_then(|s| s["components"].get(name))
            .cloned()
    };
    checks.push(writer_check(comp("writer").as_ref()));
    let inputs = DiscoveryInputs {
        env_state_dir: env.threads_state_dir.clone(),
        config_state_dir: crate::config::read_threads_state_dir(env, &plugin_config_dir_via_herdr),
        own_plugin_state_dir: env.plugin_state_dir.clone(),
        xdg_state_home: env.xdg_state_home.clone(),
        home: env.home.clone(),
    };
    checks.push(threads_check(
        resolve_state_dir(&inputs),
        comp("threads").as_ref(),
    ));
    checks.extend(held_check(
        comp("clones").as_ref(),
        "restart_held",
        "restart held",
    ));
    checks.extend(held_check(
        comp("clones").as_ref(),
        "resurrect_held",
        "resurrect held",
    ));
    DoctorReport { checks }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_dirty_parses_lines_and_skips_garbage() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("worktree_dirty");
        std::fs::write(
            &f,
            "{\"path\":\"teamspaces/a/ts.toml\",\"op\":\"write\",\"at\":\"2026-01-01T00:00:00Z\"}\nnot json\n{\"op\":\"x\"}\n{\"path\":\"b\"}\n",
        )
        .unwrap();
        assert_eq!(read_worktree_dirty(&f), vec!["teamspaces/a/ts.toml", "b"]);
        assert!(read_worktree_dirty(&t.path().join("missing")).is_empty());
    }

    use crate::model::common::ByteRange;
    use crate::model::common::Runtime;
    use crate::model::request::{Delivery, ProcessingRequest};
    use crate::model::{OpId, RequestId, SCHEMA_VERSION, TeamspaceId, TranscriptId};
    use crate::ports::store::RepoPath;
    use crate::store::{EditSet, GitStore};
    use serde_json::json;

    fn instance() -> (tempfile::TempDir, GitStore) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("inst");
        crate::store::init::init_instance(&dir).unwrap();
        let store = GitStore::open(&dir).unwrap();
        (tmp, store)
    }

    fn commit(store: &GitStore, e: &EditSet) {
        let head = store.head().unwrap();
        let tree = store.build_tree(&head, e).unwrap();
        store
            .with_repo(|r| {
                let sig = git2::Signature::now("t", "t@localhost")?;
                let parent = r.find_commit(git2::Oid::from_str(&head.0)?)?;
                let oid = r.commit(None, &sig, &sig, "test", &r.find_tree(tree)?, &[&parent])?;
                r.reference("refs/heads/main", oid, true, "test")?;
                Ok(())
            })
            .unwrap();
    }

    fn bytes<R: serde::Serialize>(r: &R) -> Vec<u8> {
        crate::store::record::to_toml_bytes(r).unwrap()
    }

    fn teamspace(
        name: &str,
        availability: Availability,
        lifecycle: Lifecycle,
    ) -> crate::model::teamspace::TeamspaceRecord {
        crate::model::teamspace::TeamspaceRecord {
            schema: SCHEMA_VERSION,
            id: TeamspaceId::new(),
            rev: 1,
            name: name.into(),
            name_history: vec![],
            lifecycle,
            retired: None,
            runtime: Runtime {
                availability,
                bound: None,
                observed_at: None,
            },
            project_repo: None,
            default_manager: None,
            channel: Default::default(),
        }
    }

    fn request(status: RequestStatus, undeliverable: Option<&str>) -> ProcessingRequest {
        ProcessingRequest {
            schema: SCHEMA_VERSION,
            id: RequestId::new(),
            rev: 1,
            transcript: TranscriptId::new(),
            range: ByteRange { start: 0, end: 1 },
            status,
            unresolved: None,
            undeliverable: undeliverable.map(str::to_owned),
            created_by_op: OpId::new(),
            delivery: Delivery::default(),
            result: None,
        }
    }

    #[test]
    fn writer_check_halted_reason_fails() {
        let c = writer_check(Some(
            &json!({"writer_halted": "lock contention on main", "ops": {}}),
        ));
        assert!(!c.ok);
        assert_eq!(
            c.detail,
            "halted: lock contention on main — fix the cause, then run herdr-graph writer resume"
        );
    }

    #[test]
    fn writer_check_null_is_running() {
        let c = writer_check(Some(&json!({"writer_halted": null})));
        assert!(c.ok);
        assert_eq!(c.detail, "running");
    }

    #[test]
    fn writer_check_absent() {
        let c = writer_check(None);
        assert!(c.ok);
        assert_eq!(c.detail, "not reported by daemon");
    }

    #[test]
    fn failed_ops_listed() {
        use crate::model::change::{ChangeRequest, RequestKind, Requester};
        use chrono::TimeZone;
        let t = tempfile::tempdir().unwrap();
        let j = Journal::open(&t.path().join("j.sqlite3")).unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap();
        assert!(failed_ops_check(&[]).ok);
        let mut ops = Vec::new();
        for i in 0..12 {
            let req = ChangeRequest {
                kind: RequestKind::Bookkeeping,
                args: json!({ "n": i }),
                relied_on: vec![],
                requester: Requester::default(),
                supersedes: None,
                confirmed: None,
            };
            let op = j.admit(&req, now).unwrap();
            j.begin_applying(&op, now).unwrap();
            j.finish_failed(&op, &format!("poison {i}"), now).unwrap();
            ops.push(op);
        }
        let rows = j.list(&[OpState::Failed], 50).unwrap();
        let c = failed_ops_check(&rows);
        assert!(!c.ok);
        assert!(c.detail.starts_with("12 failed: "), "{}", c.detail);
        assert!(c.detail.contains("bookkeeping: poison 11"), "{}", c.detail);
        assert!(c.detail.contains("+2 more"), "{}", c.detail);
        assert!(c.detail.contains("herdr-graph cancel <op>"), "{}", c.detail);
        assert!(c.detail.contains(ops[11].as_str()));
        assert!(
            !c.detail.contains("poison 0;") && !c.detail.contains("poison 1;"),
            "only 10 are listed: {}",
            c.detail
        );
    }

    #[test]
    fn unknown_objects_listed() {
        let (_t, store) = instance();
        let mut e = EditSet::default();
        let mystery = teamspace("Mystery", Availability::Unknown, Lifecycle::Active);
        let fine = teamspace("Fine", Availability::Present, Lifecycle::Active);
        let gone = teamspace("Gone", Availability::Unknown, Lifecycle::Retired);
        e.put(
            layout::teamspace_record(&layout::teamspace_dir("mystery")),
            bytes(&mystery),
        );
        e.put(
            layout::teamspace_record(&layout::teamspace_dir("fine")),
            bytes(&fine),
        );
        e.put(
            layout::teamspace_record(&layout::teamspace_dir("gone")),
            bytes(&gone),
        );
        commit(&store, &e);
        let view = CommitView {
            store: &store,
            at: store.head().unwrap(),
        };
        let c = unknown_objects_check(&view);
        assert!(!c.ok);
        assert!(c.detail.contains("teamspace Mystery"), "{}", c.detail);
        assert!(
            !c.detail.contains("Fine") && !c.detail.contains("Gone"),
            "{}",
            c.detail
        );
        assert!(
            c.detail.starts_with("1 with unknown availability"),
            "{}",
            c.detail
        );

        let mut e = EditSet::default();
        e.put(
            layout::teamspace_record(&layout::teamspace_dir("mystery")),
            bytes(&teamspace(
                "Mystery",
                Availability::Present,
                Lifecycle::Active,
            )),
        );
        commit(&store, &e);
        let view = CommitView {
            store: &store,
            at: store.head().unwrap(),
        };
        assert!(unknown_objects_check(&view).ok);
    }

    #[test]
    fn undeliverable_requests_listed() {
        let (_t, store) = instance();
        let stuck = request(RequestStatus::Pending, Some("no seat bound"));
        let done = request(RequestStatus::Completed, Some("old reason"));
        let healthy = request(RequestStatus::Pending, None);
        let mut e = EditSet::default();
        for r in [&stuck, &done, &healthy] {
            e.put(layout::request_record(&r.id), bytes(r));
        }
        commit(&store, &e);
        let view = CommitView {
            store: &store,
            at: store.head().unwrap(),
        };
        let c = undeliverable_check(&view);
        assert!(!c.ok);
        assert_eq!(c.detail, format!("1 stuck: {}: no seat bound", stuck.id));

        let (_t2, empty) = instance();
        let view = CommitView {
            store: &empty,
            at: empty.head().unwrap(),
        };
        assert!(undeliverable_check(&view).ok);
    }

    #[test]
    fn worktree_dirty_check_lists_entries() {
        assert!(worktree_dirty_check(&[]).ok);
        let c = worktree_dirty_check(&["a.toml".into(), "b.toml".into()]);
        assert!(!c.ok);
        assert_eq!(c.detail, "2 entries: a.toml, b.toml");
    }

    #[test]
    fn instance_checks_without_journal_reports_none_yet() {
        let (t, store) = instance();
        let mut checks = Vec::new();
        instance_checks(&t.path().join("inst"), Ok(&store), &mut checks);
        let names: Vec<_> = checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "unknown objects",
                "instruction_files",
                "undeliverable requests",
                "failed ops"
            ]
        );
        assert_eq!(checks[3].detail, "no journal yet");
        assert!(checks.iter().all(|c| c.ok), "{checks:?}");
    }

    fn attention_row(
        status: crate::model::effect::EffectStatus,
        err: Option<&str>,
    ) -> crate::model::effect::EffectRecord {
        use crate::model::effect::{EffectKind, EffectRecord};
        let op = crate::model::OpId::new();
        let object = crate::model::SeatId::new().to_any();
        EffectRecord {
            id: EffectRecord::identity(&op, &object, &EffectKind::CreateTab, 1),
            op,
            object,
            kind: EffectKind::CreateTab,
            object_rev: 1,
            fencing_rev: 1,
            status,
            predicted: vec![],
            nonce_label: None,
            attempts: 1,
            last_error: err.map(str::to_owned),
            updated_at: chrono::Utc::now(),
            sched: Default::default(),
        }
    }

    #[test]
    fn attention_effects_listed_with_last_error() {
        use crate::model::effect::EffectStatus;
        let rows = [attention_row(EffectStatus::Failed, Some("boom"))];
        let c = attention_effects_check(&rows, 1);
        assert!(c.ok && c.warn, "{c:?}");
        assert!(
            c.detail.contains("1 effect(s) need attention"),
            "{}",
            c.detail
        );
        assert!(
            c.detail.contains("create_tab") && c.detail.contains("failed: boom"),
            "{}",
            c.detail
        );
        assert!(
            c.detail.contains("1 notice(s) not yet delivered"),
            "{}",
            c.detail
        );
        let c = attention_effects_check(&rows, 0);
        assert!(!c.detail.contains("not yet delivered"), "{}", c.detail);
    }

    #[test]
    fn resurrect_held_check_names_the_remedy() {
        let clones = serde_json::json!({ "resurrect_held": [{
            "clone": "c1", "name": "foreman", "seat": "seat-A", "pane": "w1:p9",
            "reason": "target_already_owned", "since": "t",
            "remedy": "an operator rebind brings the seat back: herdr-threads human seat rebind seat-A --pane w1:p9 --operator",
        }]});
        let c = held_check(Some(&clones), "resurrect_held", "resurrect held").expect("finding");
        assert_eq!(c.name, "resurrect held");
        assert!(c.ok && c.warn, "{c:?}");
        assert_eq!(
            c.detail,
            "foreman seat seat-A on pane w1:p9: target_already_owned; an operator rebind brings the seat back: herdr-threads human seat rebind seat-A --pane w1:p9 --operator"
        );
        assert!(held_check(None, "resurrect_held", "resurrect held").is_none());
        assert!(
            held_check(
                Some(&serde_json::json!({ "resurrect_held": [] })),
                "resurrect_held",
                "resurrect held",
            )
            .is_none()
        );
    }

    #[test]
    fn attention_effects_none() {
        let c = attention_effects_check(&[], 0);
        assert!(c.ok && !c.warn, "{c:?}");
        assert_eq!(c.detail, "none");
    }

    #[test]
    fn instance_checks_with_journal_reports_attention_effects() {
        let (t, store) = instance();
        let root = t.path().join("inst");
        let j = Journal::open(&InstancePaths::new(&root).journal).unwrap();
        j.upsert_effect(&attention_row(
            crate::model::effect::EffectStatus::NeedsRevision,
            Some("occupant busy"),
        ))
        .unwrap();
        let mut checks = Vec::new();
        instance_checks(&root, Ok(&store), &mut checks);
        let c = checks
            .iter()
            .find(|c| c.name == "attention effects")
            .expect("attention check");
        assert!(c.warn && c.detail.contains("occupant busy"), "{c:?}");
        assert!(checks.iter().all(|c| c.ok), "{checks:?}");
    }

    #[test]
    fn restart_held_check_names_the_operator_remedy() {
        let clones = serde_json::json!({ "restart_held": [{
            "clone": "c1", "name": "foreman", "seat": "seat-1", "pane": "w1:p1",
            "reason": "rebind refused: unauthorized", "since": "2026-01-01T00:00:00+00:00",
            "remedy": "herdr-threads human seat rebind seat-1 --pane w1:p1 --operator",
        }]});
        let c = held_check(Some(&clones), "restart_held", "restart held").expect("a finding");
        assert!(c.ok && c.warn, "{c:?}");
        assert!(
            c.detail
                .contains("herdr-threads human seat rebind seat-1 --pane w1:p1 --operator"),
            "{}",
            c.detail
        );
        assert!(c.detail.contains("foreman") && c.detail.contains("unauthorized"));
        assert!(
            held_check(
                Some(&serde_json::json!({ "restart_held": [] })),
                "restart_held",
                "restart held"
            )
            .is_none()
        );
        assert!(held_check(None, "restart_held", "restart held").is_none());
    }

    #[test]
    fn threads_check_connected_ok() {
        let found = Ok(Some((
            PathBuf::from("/s/herdr-threads"),
            Source::HomeDefault,
        )));
        let c = threads_check(
            found,
            Some(&serde_json::json!({"connected": true, "capability": "service_ack"})),
        );
        assert!(c.ok && !c.warn, "{c:?}");
        assert!(
            c.detail.contains("state dir /s/herdr-threads"),
            "{}",
            c.detail
        );
        assert!(c.detail.contains("daemon connected"), "{}", c.detail);
        // No daemon: ok follows the discovery result.
        assert!(threads_check(Ok(Some((PathBuf::from("/s"), Source::EnvVar))), None).ok);
    }

    #[test]
    fn threads_check_not_found_warns_with_hint() {
        let c = threads_check(Ok(None), None);
        assert!(c.ok && c.warn, "{c:?}");
        assert!(
            c.detail.contains("not found") && c.detail.contains("threads_state_dir"),
            "{}",
            c.detail
        );
        let c = threads_check(Err("both a and b exist".into()), None);
        assert!(!c.ok && !c.warn, "{c:?}");
        assert!(c.detail.contains("both a and b exist"), "{}", c.detail);
    }

    #[test]
    fn threads_check_not_found_with_disconnected_daemon_warns() {
        let c = threads_check(
            Ok(None),
            Some(&serde_json::json!({"connected": false, "error": "no state dir"})),
        );
        assert!(c.ok && c.warn, "{c:?}");
        assert!(c.detail.contains("no state dir"), "{}", c.detail);
    }

    #[test]
    fn warning_does_not_fail_the_report() {
        let r = DoctorReport {
            checks: vec![check("a", true, ""), warn_check("threads", "x")],
        };
        assert!(r.all_ok());
    }

    #[test]
    fn threads_check_daemon_disconnected_fails() {
        let found = Ok(Some((
            PathBuf::from("/s/herdr-threads"),
            Source::XdgDefault,
        )));
        let c = threads_check(
            found,
            Some(&serde_json::json!({"connected": false, "error": "refused"})),
        );
        assert!(!c.ok, "a found dir does not make a disconnected daemon ok");
        assert!(
            c.detail.contains("refused") && c.detail.contains("/s/herdr-threads"),
            "{}",
            c.detail
        );
    }

    #[test]
    fn threads_check_names_the_upgrade_step_for_v4_refusal() {
        let found = || {
            Ok(Some((
                PathBuf::from("/s/herdr-threads"),
                Source::XdgDefault,
            )))
        };
        let refused = crate::threads::adapter::level_refused("unsupported service capability");
        let c = threads_check(
            found(),
            Some(&serde_json::json!({"connected": false, "error": refused.to_string()})),
        );
        assert!(!c.ok, "{c:?}");
        assert!(
            c.detail
                .contains("upgrade step: install herdr-threads >= 3.6.0")
                && c.detail.contains("refused service_session_v4"),
            "{}",
            c.detail
        );
        // Any other disconnect names no upgrade step.
        let c = threads_check(
            found(),
            Some(&serde_json::json!({"connected": false, "error": "refused"})),
        );
        assert!(!c.detail.contains("upgrade step"), "{}", c.detail);
    }

    #[test]
    fn threads_check_names_the_upgrade_step_for_a_3_5_daemon() {
        let found = Ok(Some((
            PathBuf::from("/s/herdr-threads"),
            Source::XdgDefault,
        )));
        let floor = crate::threads::adapter::daemon_floor("3.5.0").unwrap_err();
        let c = threads_check(
            found,
            Some(&serde_json::json!({"connected": false, "error": floor})),
        );
        assert!(!c.ok, "{c:?}");
        assert!(
            c.detail
                .contains("upgrade step: install herdr-threads >= 3.6.0")
                && c.detail.contains("must be at least 3.6.0 (found 3.5.0)"),
            "{}",
            c.detail
        );
    }

    #[test]
    fn doctor_without_instance_fails_first_check() {
        let home = tempfile::tempdir().unwrap();
        let env = Env {
            home: Some(home.path().into()),
            ..Default::default()
        };
        let r = doctor(&env);
        assert_eq!(r.checks.len(), 1);
        assert!(!r.all_ok());
        assert_eq!(r.checks[0].name, "instance");
    }

    fn harness_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (c, x) = (t.path().join("claude"), t.path().join("codex"));
        std::fs::create_dir_all(&c).unwrap();
        std::fs::create_dir_all(&x).unwrap();
        (t, c, x)
    }

    #[test]
    fn harness_gate_skips_without_owned_hook() {
        let (_t, c, x) = harness_dirs();
        assert!(harness_gate_checks(Some(&c), Some(&x)).is_empty());
        assert!(harness_gate_checks(None, None).is_empty());
    }

    #[test]
    fn harness_gate_ok_when_installed() {
        use crate::bootstrap::setup_claude::{CLAUDE, CODEX, install_for};
        let (_t, c, x) = harness_dirs();
        let bin = Path::new("/opt/herdr-graph");
        install_for(&CLAUDE, &c, bin).unwrap();
        install_for(&CODEX, &x, bin).unwrap();
        let checks = harness_gate_checks(Some(&c), Some(&x));
        let names: Vec<_> = checks.iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, ["harness_gate claude", "harness_gate codex"]);
        assert!(checks.iter().all(|k| k.ok && !k.warn), "{checks:?}");
    }

    #[test]
    fn doctor_flags_outdated_hook() {
        use crate::bootstrap::setup_claude::{CLAUDE, CODEX, install_for};
        let (_t, c, x) = harness_dirs();
        let bin = Path::new("/opt/herdr-graph");
        assert!(harness_hook_checks(Some(&c), Some(&x)).is_empty());
        install_for(&CLAUDE, &c, bin).unwrap();
        install_for(&CODEX, &x, bin).unwrap();
        let checks = harness_hook_checks(Some(&c), Some(&x));
        assert_eq!(checks[0].name, "harness_hook claude");
        assert!(checks[0].ok && !checks[0].warn, "{checks:?}");
        assert!(
            checks[1].warn && checks[1].detail.contains("/hooks"),
            "{checks:?}"
        );
        // the hooks as an earlier setup wrote them
        let old = |dir: &Path, file: &str, cmd: &str| {
            let doc = json!({"hooks": {"SessionStart": [
                {"matcher": "", "hooks": [{"type": "command", "command": cmd}]}]}});
            std::fs::write(dir.join(file), serde_json::to_vec(&doc).unwrap()).unwrap();
        };
        old(
            &c,
            "settings.json",
            "/opt/herdr-graph seat --hook-prompt; /opt/herdr-graph session-report --from-hook claude # herdr-graph-owned",
        );
        old(
            &x,
            "hooks.json",
            "/opt/herdr-graph seat --hook-prompt --codex # herdr-graph-owned",
        );
        let checks = harness_hook_checks(Some(&c), Some(&x));
        assert_eq!(checks.len(), 2);
        assert_eq!(
            checks[0].detail,
            "outdated herdr-graph hook; run herdr-graph setup claude"
        );
        assert_eq!(
            checks[1].detail,
            "outdated herdr-graph hook; run herdr-graph setup codex"
        );
    }

    #[test]
    fn harness_gate_warns_when_gate_missing() {
        use crate::bootstrap::setup_claude::{CLAUDE, CODEX, install_for};
        let (_t, c, x) = harness_dirs();
        let bin = Path::new("/opt/herdr-graph");
        install_for(&CLAUDE, &c, bin).unwrap();
        install_for(&CODEX, &x, bin).unwrap();
        let settings = c.join("settings.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
        doc["permissions"]["ask"] = json!([]);
        std::fs::write(&settings, serde_json::to_vec(&doc).unwrap()).unwrap();
        std::fs::remove_file(x.join("rules/herdr-graph.rules")).unwrap();
        let checks = harness_gate_checks(Some(&c), Some(&x));
        assert_eq!(checks.len(), 2);
        assert!(checks.iter().all(|k| k.warn), "{checks:?}");
        assert_eq!(checks[0].detail, "run herdr-graph setup claude");
        assert_eq!(checks[1].detail, "run herdr-graph setup codex");
    }

    #[test]
    fn instruction_files_check_flags_inadmissible_files() {
        let (_t, store) = instance();
        fn view(store: &GitStore) -> CommitView<'_> {
            CommitView {
                store,
                at: store.head().unwrap(),
            }
        }
        // a fresh init instance (rules/.gitkeep) is fine
        let fresh = instruction_files_check(&view(&store));
        assert_eq!(fresh.len(), 1);
        assert!(fresh[0].ok && !fresh[0].warn, "{fresh:?}");

        let rules = |n: &str| RepoPath::root().join(&format!("rules/{n}")).unwrap();
        let mut e = EditSet::default();
        e.put(rules("ok.md"), b"be kind\r\nplease\n".to_vec());
        commit(&store, &e);
        let c = instruction_files_check(&view(&store));
        assert!(c.len() == 1 && c[0].ok && !c[0].warn, "{c:?}");

        let mut e = EditSet::default();
        e.put(rules("Bad.md"), b"x".to_vec());
        commit(&store, &e);
        let c = instruction_files_check(&view(&store));
        assert_eq!(c.len(), 1, "{c:?}");
        assert!(c[0].warn && c[0].detail.contains("rules/Bad.md"), "{c:?}");

        let mut e = EditSet::default();
        e.delete(rules("Bad.md"));
        e.put(rules("sneaky.md"), "hi\u{E0041}".as_bytes().to_vec());
        commit(&store, &e);
        let c = instruction_files_check(&view(&store));
        assert_eq!(c.len(), 1, "{c:?}");
        assert!(
            c[0].warn && c[0].detail.contains("rules/sneaky.md") && c[0].detail.contains("U+E0041"),
            "{c:?}"
        );
    }
}
