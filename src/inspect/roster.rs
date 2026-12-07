//! `roster` (spec §2.2): the seat/clone roster body and its one builder.
use crate::bootstrap::instructions::render_instructions;
use crate::inspect::inventory::{Inventory, RuntimeView, TranscriptRef};
use crate::inspect::loaded;
use crate::inspect::log::LogQuery;
use crate::inspect::output::{
    InstructionsStatus, InstructionsView, View, fmt_utc_hm, fmt_utc_min, serde_word, short_hash,
};
use crate::inspect::scope::{Member, Scope, ScopePaths};
use crate::model::change::Category;
use crate::model::clone::SeatFactState;
use crate::model::harness::Harness;
use crate::model::manager::Pointers;
use crate::model::{
    Binding, CloneId, CloneLifecycle, CommitId, HerdrPaneId, HerdrTabId, HerdrWorkspaceId,
    Lifecycle, NsId, OpId, SeatId, TeamspaceId, Timestamp,
};
use crate::ports::herdr::{AgentStatus, HerdrSnapshot, PaneInfo};
use crate::ports::store::{RepoPath, Store, StoreError};
use crate::store::GitStore;
use crate::store::history::{HistoryWalker, ScanReport, Touch, is_under};
use crate::store::layout;
use crate::store::tree::CommitView;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::ControlFlow;

/// The roster body: seats and clones with pane, occupant, threads state and instruction status.
///
/// Owns: the roster shape and the one builder ([`build`]) for both the daemon-free and the `--live`
/// modes, retired filtering (`--all`), and the manager and `reload_required` columns. It reserves every
/// later bead's slot up front (`instructions`, `last_change`, `last_change_scanned`, `live`,
/// `threads_live`, `unmanaged`, `live_unavailable`, `scan`) so those beads fill a provider and add no
/// top-level field.
///
/// Must not: enumerate records or join parents (that is `Inventory`), compute instruction status
/// (LoadedInstructions, hg-blw.12), walk history itself or filter changes (it runs one `HistoryWalker` pass
/// and asks `LogQuery::matches` per seat) or resolve HEAD (it takes the invocation's pinned `CommitId`).
///
/// Where new behavior goes: live-only data goes into the overlay slots (`clones[].live`, `threads_live`,
/// `unmanaged`, `live_unavailable`) that only the daemon's `roster.live` handler fills (hg-blw.6); the
/// daemon never builds a second roster.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Roster {
    /// `{herdr?, threads?}` when part of the live read failed; always serialized (null when all was read).
    pub live_unavailable: Option<LiveUnavailable>,
    /// The walker's scan report; present only when the `last_change` pass ran (at least one seat listed).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub scan: Option<ScanReport>,
    /// `{seat_refusals, seat_lost}`; absent outside --live.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub threads_live: Option<ThreadsLive>,
    /// `{workspaces, tabs, panes}`; absent without --unmanaged, null when the snapshot is unavailable.
    /// Outer `None` is absent, `Some(None)` is null.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "present_or_null"
    )]
    pub unmanaged: Option<Option<Unmanaged>>,
    pub teamspaces: Vec<RosterTeamspace>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RosterTeamspace {
    pub id: TeamspaceId,
    pub name: String,
    pub lifecycle: Lifecycle,
    pub seats: Vec<RosterSeat>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RosterSeat {
    pub id: SeatId,
    pub name: String,
    pub lifecycle: Lifecycle,
    /// `None` for the node manager and when the manager chain is an integrity error.
    pub manager: Option<ManagerRef>,
    pub is_node_manager: bool,
    pub reload_required: bool,
    /// The newest change in this seat's scope, as `log seat <s> --limit 1` shows it (bookkeeping kinds are
    /// skipped). `null` when none was found within the scan cap (see `last_change_scanned`).
    pub last_change: Option<LastChange>,
    /// `true` when the walk reached the root commit or found a change; `false` when it stopped at the cap
    /// (older history might hold one); `null` when no pass ran.
    pub last_change_scanned: Option<bool>,
    /// The commit whose tree has a record that does not parse, when the `last_change` search for this seat
    /// stopped there (then `last_change` is `null` and `last_change_scanned` is `false`); `null` otherwise.
    /// Told apart from the scan cap by this field.
    pub last_change_unreadable: Option<CommitId>,
    pub clones: Vec<RosterClone>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ManagerRef {
    pub id: SeatId,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastChange {
    pub at: Timestamp,
    pub op: Option<OpId>,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RosterClone {
    pub id: CloneId,
    pub name: String,
    pub lifecycle: CloneLifecycle,
    /// Inventory's runtime binding, copied.
    pub runtime: RuntimeView,
    pub occupant: Option<OccupantView>,
    pub threads: Option<ThreadsView>,
    /// The shared type: unknown here, error on a failed render, filled by hg-blw.12.
    pub instructions: InstructionsView,
    /// The live overlay; always serialized (null without --live and when the snapshot is unavailable).
    pub live: Option<CloneLive>,
}

/// `Some(inner)` for a present field, so a JSON null stays distinguishable from an absent one.
fn present_or_null<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// One clone's live overlay (spec §2.2 `--live`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CloneLive {
    /// The pane's agent; null when the binding does not match or the pane has no agent.
    pub agent: Option<AgentView>,
    /// True only for a same-server binding whose pane is in that tab and workspace in the snapshot.
    pub live_pane_matches: bool,
    /// The clone's committed binding names an earlier Herdr server (so `live_pane_matches` is false).
    pub binding_from_earlier_server: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentView {
    pub kind: String,
    pub status: AgentStatus,
}

/// Which part of the live read failed, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveUnavailable {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub herdr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub threads: Option<String>,
}

/// The daemon's in-memory threads seat read; each field is null when the seat view is not running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadsLive {
    pub seat_refusals: Option<BTreeMap<String, String>>,
    pub seat_lost: Option<Vec<serde_json::Value>>,
}

/// Herdr objects in the snapshot with no graph binding (spec §5, S1): ids and labels as Herdr reports them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Unmanaged {
    pub workspaces: Vec<UnWorkspace>,
    pub tabs: Vec<UnTab>,
    pub panes: Vec<UnPane>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnWorkspace {
    pub id: HerdrWorkspaceId,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnTab {
    pub id: HerdrTabId,
    pub label: Option<String>,
    pub workspace: HerdrWorkspaceId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnPane {
    pub id: HerdrPaneId,
    pub label: Option<String>,
    pub tab: HerdrTabId,
}

/// The committed bindings the overlay compares with a snapshot.
#[derive(Debug, Clone, Default)]
pub struct Bindings {
    /// Each roster clone's `runtime.bound`.
    pub clones: BTreeMap<CloneId, Binding>,
    /// Every non-retired teamspace, seat and clone binding in the instance (for `--unmanaged`).
    pub all: Vec<Binding>,
}

/// The daemon's threads seat read, or why it is not running.
pub enum ThreadsRead {
    Ok {
        refusals: BTreeMap<String, String>,
        lost: Vec<serde_json::Value>,
    },
    Unavailable(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OccupantView {
    pub harness: Harness,
    pub native_session: NsId,
    pub native_session_id: Option<String>,
    pub transcript: Option<TranscriptRef>,
    pub since: Timestamp,
}

/// `state` is the `SeatFactState` word (`resolved`, `unresolved`, `key_conflict`, `retired`), null without a
/// seat fact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadsView {
    pub seat: String,
    pub state: Option<String>,
    pub read_at: Option<Timestamp>,
}

pub struct RosterQuery {
    pub scope: Scope,
    pub all: bool,
}

fn state_word(s: &SeatFactState) -> &'static str {
    match s {
        SeatFactState::Resolved { .. } => "resolved",
        SeatFactState::Unresolved => "unresolved",
        SeatFactState::KeyConflict { .. } => "key_conflict",
        SeatFactState::Retired { .. } => "retired",
    }
}

impl Roster {
    pub fn clones_mut(&mut self) -> impl Iterator<Item = &mut RosterClone> {
        self.teamspaces
            .iter_mut()
            .flat_map(|t| &mut t.seats)
            .flat_map(|s| &mut s.clones)
    }
}

/// The one roster builder (daemon-free CLI and the daemon's roster.live). `at` is the invocation's pinned HEAD.
pub fn build(store: &GitStore, at: &CommitId, q: &RosterQuery) -> Result<Roster, StoreError> {
    build_with_cap(store, at, q, HistoryWalker::DEFAULT_MAX_SCAN)
}

fn build_with_cap(
    store: &GitStore,
    at: &CommitId,
    q: &RosterQuery,
    max_scan: usize,
) -> Result<Roster, StoreError> {
    build_inner(store, at, q, false, max_scan).map(|(r, _)| r)
}

/// [`build`] plus the committed bindings the live overlay compares with a snapshot. `all_bindings` also
/// collects every non-retired binding of the whole instance (whatever the scope), for `--unmanaged`.
pub fn build_with_bindings(
    store: &GitStore,
    at: &CommitId,
    q: &RosterQuery,
    all_bindings: bool,
) -> Result<(Roster, Bindings), StoreError> {
    build_inner(store, at, q, all_bindings, HistoryWalker::DEFAULT_MAX_SCAN)
}

fn pointers_from_inventory(inv: &Inventory, node_manager_seat: Option<SeatId>) -> Pointers {
    Pointers::from_records(
        inv.teamspaces.iter().map(|t| &t.record),
        inv.teamspaces
            .iter()
            .flat_map(|t| t.seats.iter().map(|s| &s.record)),
        node_manager_seat,
    )
}

fn build_inner(
    store: &GitStore,
    at: &CommitId,
    q: &RosterQuery,
    all_bindings: bool,
    max_scan: usize,
) -> Result<(Roster, Bindings), StoreError> {
    let mut bindings = Bindings::default();
    let inv = Inventory::load(store, at, &q.scope)?;
    let view = CommitView {
        store: store as &dyn Store,
        at: at.clone(),
    };
    let whole_inv = if all_bindings && q.scope != Scope::Instance {
        Some(Inventory::load(store, at, &Scope::Instance)?)
    } else {
        None
    };
    let pointers = if q.scope == Scope::Instance {
        let nm = layout::read_graph(&view)?.node_manager_seat;
        pointers_from_inventory(&inv, nm)
    } else if let Some(whole) = &whole_inv {
        let nm = layout::read_graph(&view)?.node_manager_seat;
        pointers_from_inventory(whole, nm)
    } else if inv.teamspaces.is_empty() {
        Pointers::default()
    } else {
        Pointers::load(&view)?
    };
    let node_manager = pointers.live_node_manager();

    let mut stale_paths: BTreeSet<RepoPath> = BTreeSet::new();
    let mut stale_clones: Vec<(usize, usize, usize, loaded::ComparedInstructions)> = Vec::new();
    let mut teamspaces = Vec::new();
    for t in &inv.teamspaces {
        let ti = teamspaces.len();
        let mut seats = Vec::new();
        for s in &t.seats {
            if s.record.lifecycle == Lifecycle::Retired && !q.all {
                continue;
            }
            let si = seats.len();
            let manager = pointers
                .effective_manager(&s.record.id)
                .ok()
                .flatten()
                .map(|id| ManagerRef {
                    name: pointers.name(&id).unwrap_or(id.as_str()).to_owned(),
                    id,
                });
            let kept_clones: Vec<_> = s
                .clones
                .iter()
                .filter(|c| q.all || c.record.lifecycle != CloneLifecycle::Retired)
                .collect();
            let clones = if kept_clones.is_empty() {
                Vec::new()
            } else {
                // Each clone's loaded record is compared against this seat's single HEAD render.
                let rendered = render_instructions(&view, at, &s.record.id);
                let head_delivery = rendered
                    .as_ref()
                    .ok()
                    .map(loaded::HeadDelivery::from_rendered);
                kept_clones
                    .into_iter()
                    .enumerate()
                    .map(|(ci, c)| {
                        let r = &c.record;
                        let occupant = r.occupant.as_ref().map(|o| {
                            let cur = c.current();
                            OccupantView {
                                harness: o.harness,
                                native_session: o.native_session.clone(),
                                native_session_id: cur.map(|e| e.session.native_session_id.clone()),
                                transcript: cur.and_then(|e| e.transcript.clone()),
                                since: o.since,
                            }
                        });
                        let threads = r.threads_seat.as_ref().map(|seat| ThreadsView {
                            seat: seat.clone(),
                            state: r
                                .seat_fact
                                .as_ref()
                                .map(|f| state_word(&f.state).to_owned()),
                            read_at: r.seat_fact.as_ref().map(|f| f.read_at),
                        });
                        if let Some(b) = &r.runtime.bound {
                            bindings.clones.insert(r.id.clone(), b.clone());
                        }
                        let instructions = match &head_delivery {
                            Some(hd) => {
                                let cmp = loaded::compare_clone(
                                    store.root(),
                                    &r.id,
                                    occupant
                                        .as_ref()
                                        .and_then(|o| o.native_session_id.as_deref()),
                                    hd,
                                );
                                if cmp.view.status == InstructionsStatus::Stale {
                                    stale_paths.extend(cmp.stale_paths().cloned());
                                    stale_clones.push((ti, si, ci, cmp));
                                    InstructionsView::unknown()
                                } else {
                                    cmp.view
                                }
                            }
                            None => {
                                InstructionsView::error(rendered.as_ref().unwrap_err().to_string())
                            }
                        };
                        RosterClone {
                            id: r.id.clone(),
                            name: r.name.clone(),
                            lifecycle: r.lifecycle,
                            runtime: c.runtime.clone(),
                            occupant,
                            threads,
                            instructions,
                            live: None,
                        }
                    })
                    .collect()
            };
            seats.push(RosterSeat {
                id: s.record.id.clone(),
                name: s.record.name.clone(),
                lifecycle: s.record.lifecycle,
                manager,
                is_node_manager: node_manager.as_ref() == Some(&s.record.id),
                reload_required: s.record.reload_required,
                last_change: None,
                last_change_scanned: None,
                last_change_unreadable: None,
                clones,
            });
        }
        let own = q.scope.contains(Member::Teamspace(&t.record.id))
            && matches!(q.scope, Scope::Teamspace(_));
        if !seats.is_empty() || own {
            teamspaces.push(RosterTeamspace {
                id: t.record.id.clone(),
                name: t.record.name.clone(),
                lifecycle: t.record.lifecycle,
                seats,
            });
        }
    }
    if all_bindings {
        let whole = whole_inv.as_ref().unwrap_or(&inv);
        for t in &whole.teamspaces {
            if t.record.lifecycle != Lifecycle::Retired {
                bindings.all.extend(t.record.runtime.bound.clone());
            }
            for s in &t.seats {
                if s.record.lifecycle != Lifecycle::Retired {
                    bindings.all.extend(s.record.runtime.bound.clone());
                }
                for c in &s.clones {
                    if c.record.lifecycle != CloneLifecycle::Retired {
                        bindings.all.extend(c.record.runtime.bound.clone());
                    }
                }
            }
        }
    }
    let (scan, touches) = walk_history(store, at, &mut teamspaces, &stale_paths, max_scan)?;
    for (ti, si, ci, mut cmp) in stale_clones {
        if !touches.is_empty() {
            cmp.fill_touches(&touches);
        }
        teamspaces[ti].seats[si].clones[ci].instructions = cmp.view;
    }
    let roster = Roster {
        live_unavailable: None,
        scan,
        threads_live: None,
        unmanaged: None,
        teamspaces,
    };
    Ok((roster, bindings))
}

fn label(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}

/// Fill the live slots from one snapshot (or its failure). Pure: no I/O.
pub fn overlay(
    roster: &mut Roster,
    bindings: &Bindings,
    snap: Result<&HerdrSnapshot, String>,
    threads: ThreadsRead,
    unmanaged: bool,
) {
    let mut unavailable = LiveUnavailable {
        herdr: None,
        threads: None,
    };
    match &threads {
        ThreadsRead::Ok { refusals, lost } => {
            roster.threads_live = Some(ThreadsLive {
                seat_refusals: Some(refusals.clone()),
                seat_lost: Some(lost.clone()),
            });
        }
        ThreadsRead::Unavailable(reason) => {
            roster.threads_live = Some(ThreadsLive {
                seat_refusals: None,
                seat_lost: None,
            });
            unavailable.threads = Some(reason.clone());
        }
    }
    match snap {
        Err(reason) => {
            unavailable.herdr = Some(reason);
            for c in roster.clones_mut() {
                c.live = None;
            }
            roster.unmanaged = unmanaged.then_some(None);
        }
        Ok(snap) => {
            let mut pane_index: HashMap<(&HerdrWorkspaceId, &HerdrTabId, &HerdrPaneId), &PaneInfo> =
                HashMap::new();
            for ws in &snap.workspaces {
                for tb in &ws.tabs {
                    for pn in &tb.panes {
                        pane_index.entry((&ws.id, &tb.id, &pn.id)).or_insert(pn);
                    }
                }
            }
            for c in roster.clones_mut() {
                let binding = bindings.clones.get(&c.id);
                let same = binding.is_some_and(|b| b.incarnation.same_server(&snap.incarnation));
                let pane = binding
                    .filter(|_| same)
                    .and_then(|b| {
                        Some((
                            b.workspace_id.as_ref()?,
                            b.tab_id.as_ref()?,
                            b.pane_id.as_ref()?,
                        ))
                    })
                    .and_then(|key| pane_index.get(&key).copied());
                c.live = Some(CloneLive {
                    agent: pane.and_then(|p| p.agent.as_ref()).map(|a| AgentView {
                        kind: a.kind.clone(),
                        status: a.status,
                    }),
                    live_pane_matches: pane.is_some(),
                    binding_from_earlier_server: binding.is_some() && !same,
                });
            }
            roster.unmanaged = unmanaged.then(|| Some(unmanaged_of(snap, &bindings.all)));
        }
    }
    roster.live_unavailable =
        (unavailable.herdr.is_some() || unavailable.threads.is_some()).then_some(unavailable);
}

/// Snapshot objects not named by any same-server binding in `bound`.
fn unmanaged_of(snap: &HerdrSnapshot, bound: &[Binding]) -> Unmanaged {
    let mut bound_ws = HashSet::new();
    let mut bound_tabs = HashSet::new();
    let mut bound_panes = HashSet::new();
    for b in bound {
        if b.incarnation.same_server(&snap.incarnation) {
            if let Some(w) = &b.workspace_id {
                bound_ws.insert(w);
            }
            if let Some(t) = &b.tab_id {
                bound_tabs.insert(t);
            }
            if let Some(p) = &b.pane_id {
                bound_panes.insert(p);
            }
        }
    }
    let mut out = Unmanaged {
        workspaces: vec![],
        tabs: vec![],
        panes: vec![],
    };
    for w in &snap.workspaces {
        if !bound_ws.contains(&w.id) {
            out.workspaces.push(UnWorkspace {
                id: w.id.clone(),
                label: label(&w.label),
            });
        }
        for t in &w.tabs {
            if !bound_tabs.contains(&t.id) {
                out.tabs.push(UnTab {
                    id: t.id.clone(),
                    label: label(&t.label),
                    workspace: w.id.clone(),
                });
            }
            for p in &t.panes {
                if !bound_panes.contains(&p.id) {
                    out.panes.push(UnPane {
                        id: p.id.clone(),
                        label: p.label.clone().filter(|l| !l.is_empty()),
                        tab: t.id.clone(),
                    });
                }
            }
        }
    }
    out
}

fn touches_seat_structure(paths: &[RepoPath]) -> bool {
    paths.iter().any(|p| {
        let s = p.as_str();
        s.ends_with("/teamspace.toml") || s.ends_with("/seat.toml")
    })
}

/// One `HistoryWalker` pass for every listed seat and any stale instruction paths; matching is
/// `LogQuery::matches_with` on each seat's scope, with the seats' paths cached across commits that do not
/// touch `teamspace.toml` or `seat.toml`. A commit whose tree cannot be read blocks every seat still unmatched
/// there (and a seat whose own match fails blocks only that seat): the seat reports `last_change_unreadable`
/// and is never matched against older commits. `None` (no pass) when no seat is listed and no stale paths exist.
fn walk_history(
    store: &GitStore,
    at: &CommitId,
    teamspaces: &mut [RosterTeamspace],
    stale_paths: &BTreeSet<RepoPath>,
    max_scan: usize,
) -> Result<(Option<ScanReport>, BTreeMap<RepoPath, Touch>), StoreError> {
    let mut pending: Vec<(&mut RosterSeat, LogQuery)> = teamspaces
        .iter_mut()
        .flat_map(|t| t.seats.iter_mut())
        .map(|s| {
            let q = LogQuery {
                scope: Scope::Seat(s.id.clone()),
                by: None,
                all: false,
                since: None,
                limit: 1,
            };
            (s, q)
        })
        .collect();
    if pending.is_empty() && stale_paths.is_empty() {
        return Ok((None, BTreeMap::new()));
    }
    let all_seat_ids: Vec<SeatId> = pending.iter().map(|(s, _)| s.id.clone()).collect();
    let mut cached_paths: Option<Vec<ScopePaths>> = None;
    let mut found_touches: BTreeMap<RepoPath, Touch> = BTreeMap::new();
    let report = HistoryWalker::new(store, at, max_scan).walk(|c| {
        if found_touches.len() < stale_paths.len() {
            for p in stale_paths {
                if !found_touches.contains_key(p) && c.paths.iter().any(|cp| is_under(cp, p)) {
                    found_touches.insert(
                        p.clone(),
                        Touch {
                            commit: c.commit.clone(),
                            at: c.at,
                        },
                    );
                }
            }
        }
        let bookkeeping = c
            .operation
            .as_ref()
            .is_some_and(|o| o.kind.category() == Category::Bookkeeping);
        if !bookkeeping {
            let open: Vec<usize> = (0..pending.len())
                .filter(|&i| {
                    pending[i].0.last_change.is_none()
                        && pending[i].0.last_change_unreadable.is_none()
                })
                .collect();
            if !open.is_empty() {
                let paths_res = match &cached_paths {
                    Some(p) => Ok(p),
                    None => match Scope::seat_paths_at(&store.at(&c.commit), &all_seat_ids) {
                        Ok(p) => Ok(&*cached_paths.insert(p)),
                        Err(e) => Err(e),
                    },
                };
                match paths_res {
                    Ok(paths) => {
                        for &i in &open {
                            let (seat, q) = &mut pending[i];
                            match q.matches_with(store, c, &paths[i]) {
                                Ok(true) => {
                                    seat.last_change = Some(LastChange {
                                        at: c.at,
                                        op: c.trailers.op.clone(),
                                        summary: c.operation.as_ref().map_or_else(
                                            || c.summary.clone(),
                                            |o| o.summary.clone(),
                                        ),
                                    });
                                }
                                Ok(false) => {}
                                Err(_) => seat.last_change_unreadable = Some(c.commit.clone()),
                            }
                        }
                    }
                    Err(_) => {
                        for &i in &open {
                            pending[i].0.last_change_unreadable = Some(c.commit.clone());
                        }
                    }
                }
            }
        }
        if touches_seat_structure(&c.paths) {
            cached_paths = None;
        }
        let seats_done = pending
            .iter()
            .all(|(s, _)| s.last_change.is_some() || s.last_change_unreadable.is_some());
        let touches_done = found_touches.len() == stale_paths.len();
        if seats_done && touches_done {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })?;
    for (seat, _) in &mut pending {
        seat.last_change_scanned = Some(
            seat.last_change.is_some()
                || (seat.last_change_unreadable.is_none() && !report.stopped_early),
        );
    }
    Ok(((!pending.is_empty()).then_some(report), found_touches))
}

#[cfg(test)]
fn fill_last_changes(
    store: &GitStore,
    at: &CommitId,
    teamspaces: &mut [RosterTeamspace],
    max_scan: usize,
) -> Result<Option<ScanReport>, StoreError> {
    walk_history(store, at, teamspaces, &BTreeSet::new(), max_scan).map(|(scan, _)| scan)
}

fn clone_line(c: &RosterClone) -> String {
    let rt = &c.runtime;
    let pane = if rt.workspace.is_none() && rt.tab.is_none() && rt.pane.is_none() {
        "-".to_owned()
    } else {
        let part = |v: Option<String>| v.unwrap_or_else(|| "?".into());
        format!(
            "{}:{}:{}",
            part(rt.workspace.as_ref().map(|w| w.to_string())),
            part(rt.tab.as_ref().map(|t| t.to_string())),
            part(rt.pane.as_ref().map(|p| p.to_string()))
        )
    };
    let occupant = match &c.occupant {
        None => "-".to_owned(),
        Some(o) => {
            let native = o.native_session_id.as_deref().unwrap_or("-");
            let transcript = o
                .transcript
                .as_ref()
                .map_or("unresolved".to_owned(), |t| t.path.display().to_string());
            format!(
                "{} {} ({native}, {transcript}) since {}",
                serde_word(&o.harness),
                o.native_session,
                fmt_utc_hm(&o.since)
            )
        }
    };
    let (tseat, tstate) = match &c.threads {
        None => ("-".to_owned(), "-".to_owned()),
        Some(t) => (
            t.seat.clone(),
            t.state.clone().unwrap_or_else(|| "-".into()),
        ),
    };
    let mut line = format!(
        "{} ({})  {}  {}  {}  threads {}  {}  instructions: {}",
        c.name,
        c.id,
        serde_word(&rt.availability),
        pane,
        occupant,
        tseat,
        tstate,
        c.instructions.summary_text()
    );
    if let Some(l) = &c.live {
        line.push_str("  ");
        line.push_str(
            &match (&l.agent, l.live_pane_matches, l.binding_from_earlier_server) {
                (Some(a), _, _) => format!("agent {} {}", a.kind, serde_word(&a.status)),
                (None, true, _) => "no agent".to_owned(),
                (None, false, true) => "binding from earlier herdr server".to_owned(),
                (None, false, false) => "no live pane".to_owned(),
            },
        );
    }
    line
}

fn dash(l: &Option<String>) -> &str {
    l.as_deref().unwrap_or("-")
}

impl View for Roster {
    fn render_text(&self, out: &mut String) {
        if let Some(u) = &self.live_unavailable {
            let parts: Vec<String> = [("herdr", &u.herdr), ("threads", &u.threads)]
                .into_iter()
                .filter_map(|(k, v)| v.as_ref().map(|r| format!("{k}: {r}")))
                .collect();
            let _ = writeln!(out, "live data unavailable: {}", parts.join("; "));
        }
        let unreadable = self
            .teamspaces
            .iter()
            .flat_map(|t| &t.seats)
            .filter(|s| s.last_change_unreadable.is_some())
            .count();
        if unreadable > 0 {
            let _ = writeln!(
                out,
                "warning: {unreadable} seats' last change stopped at a commit whose records do not parse (last_change_unreadable)"
            );
        }
        for t in &self.teamspaces {
            let _ = writeln!(out, "{} ({}) {}", t.name, t.id, serde_word(&t.lifecycle));
            for s in &t.seats {
                let mut line = format!("  {} ({}) {}", s.name, s.id, serde_word(&s.lifecycle));
                if let Some(m) = &s.manager {
                    let _ = write!(line, "  manager: {}", m.name);
                }
                if s.is_node_manager {
                    line.push_str("  node-manager");
                }
                if s.reload_required {
                    line.push_str("  reload_required");
                }
                match (&s.last_change, s.last_change_scanned) {
                    (None, _) if s.last_change_unreadable.is_some() => {
                        let at = s.last_change_unreadable.as_ref().map_or("", |c| &c.0);
                        let _ = write!(
                            line,
                            "  last change unknown (unreadable tree at {})",
                            short_hash(at, 12)
                        );
                    }
                    (Some(l), _) => {
                        let _ = write!(line, "  last change {} {}", fmt_utc_min(&l.at), l.summary);
                    }
                    (None, Some(false)) => line.push_str("  last change older than scan"),
                    (None, _) => line.push_str("  last change -"),
                }
                let _ = writeln!(out, "{line}");
                for c in &s.clones {
                    let _ = writeln!(out, "    {}", clone_line(c));
                }
            }
        }
        if let Some(tl) = &self.threads_live {
            for (seat, msg) in tl.seat_refusals.iter().flatten() {
                let _ = writeln!(out, "threads seat refused: {seat}: {msg}");
            }
            for lost in tl.seat_lost.iter().flatten() {
                let _ = writeln!(out, "threads seat lost: {lost}");
            }
        }
        if let Some(Some(u)) = &self.unmanaged {
            let _ = writeln!(out, "unmanaged:");
            for w in &u.workspaces {
                let _ = writeln!(out, "  workspace {} {}", w.id, dash(&w.label));
            }
            for t in &u.tabs {
                let _ = writeln!(out, "  tab {} {} in {}", t.id, dash(&t.label), t.workspace);
            }
            for p in &u.panes {
                let _ = writeln!(out, "  pane {} {} in {}", p.id, dash(&p.label), p.tab);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::fixture::{Fx, session, ts};
    use crate::inspect::output::Envelope;
    use crate::inspect::pin_head;
    use crate::model::clone::SeatFact;
    use crate::model::seat::TemplateRef;
    use crate::model::{
        Availability, Binding, HerdrPaneId, HerdrTabId, HerdrWorkspaceId, Incarnation, MemberId,
        Runtime, TemplateId,
    };
    use crate::ports::store::RepoPath;
    use serde_json::json;

    fn roster(fx: &Fx, scope: Scope, all: bool) -> Roster {
        let at = pin_head(&fx.store).unwrap();
        build(&fx.store, &at, &RosterQuery { scope, all }).unwrap()
    }

    struct World {
        fx: Fx,
        t: TeamspaceId,
        active: SeatId,
        dormant: SeatId,
        retired: SeatId,
        present: CloneId,
        absent: CloneId,
    }

    fn world() -> World {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let active = fx.seat(&t, "foreman", Lifecycle::Active);
        let dormant = fx.seat(&t, "researcher", Lifecycle::Dormant);
        let retired = fx.archived_seat(&t, "old");

        let tr_session = session(
            Harness::Claude,
            "3f2a",
            "2026-11-01T10:42:00Z",
            Some("/t/3f2a.jsonl"),
            None,
        );
        let occ = tr_session.id.clone();
        let present = fx.clone_rec(
            &active,
            "main",
            CloneLifecycle::Active,
            vec![tr_session],
            Some(occ),
        );
        fx.set_runtime(
            &present,
            Runtime {
                availability: Availability::Present,
                bound: Some(Binding {
                    token: None,
                    workspace_id: Some(HerdrWorkspaceId("w3".into())),
                    tab_id: Some(HerdrTabId("t2".into())),
                    pane_id: Some(HerdrPaneId("p7".into())),
                    terminal_id: None,
                    incarnation: Incarnation::default(),
                }),
                observed_at: Some(ts("2026-11-03T00:00:00Z")),
            },
        );
        {
            let c = fx.clone_mut(&present);
            c.threads_seat = Some("sn1".into());
            c.seat_fact = Some(SeatFact {
                seat: "sn1".into(),
                state: SeatFactState::Resolved {
                    pane: HerdrPaneId("p7".into()),
                },
                read_at: ts("2026-11-03T00:00:00Z"),
            });
        }
        let absent = fx.clone_rec(&active, "alt", CloneLifecycle::Active, vec![], None);
        fx.clone_rec(&retired, "gone", CloneLifecycle::Retired, vec![], None);
        fx.commit("c");
        World {
            fx,
            t,
            active,
            dormant,
            retired,
            present,
            absent,
        }
    }

    #[test]
    fn shapes_and_columns() {
        let w = world();
        let r = roster(&w.fx, Scope::Instance, false);
        assert_eq!(r.teamspaces.len(), 1);
        let seats = &r.teamspaces[0].seats;
        let names: Vec<_> = seats.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"foreman") && names.contains(&"researcher"));
        assert!(
            !names.contains(&"old"),
            "retired seat needs --all: {names:?}"
        );
        let foreman = seats.iter().find(|s| s.id == w.active).unwrap();
        assert_eq!(foreman.lifecycle, Lifecycle::Active);
        assert_eq!(
            seats.iter().find(|s| s.id == w.dormant).unwrap().lifecycle,
            Lifecycle::Dormant
        );
        let main = foreman.clones.iter().find(|c| c.id == w.present).unwrap();
        assert_eq!(main.runtime.availability, Availability::Present);
        assert_eq!(main.runtime.pane, Some(HerdrPaneId("p7".into())));
        assert_eq!(main.runtime.tab, Some(HerdrTabId("t2".into())));
        assert_eq!(main.runtime.workspace, Some(HerdrWorkspaceId("w3".into())));
        assert_eq!(main.runtime.observed_at, Some(ts("2026-11-03T00:00:00Z")));
        let occ = main.occupant.as_ref().unwrap();
        assert_eq!(occ.harness, Harness::Claude);
        assert_eq!(occ.native_session_id.as_deref(), Some("3f2a"));
        assert_eq!(
            occ.transcript.as_ref().unwrap().path.to_str(),
            Some("/t/3f2a.jsonl")
        );
        assert_eq!(occ.since, ts("2026-11-01T00:00:00Z"));
        let th = main.threads.as_ref().unwrap();
        assert_eq!(th.seat, "sn1");
        assert_eq!(th.state.as_deref(), Some("resolved"));
        assert_eq!(th.read_at, Some(ts("2026-11-03T00:00:00Z")));
        let alt = foreman.clones.iter().find(|c| c.id == w.absent).unwrap();
        assert_eq!(alt.runtime.availability, Availability::Unknown);
        assert!(alt.occupant.is_none() && alt.threads.is_none());

        let all = roster(&w.fx, Scope::Instance, true);
        let seats = &all.teamspaces[0].seats;
        let old = seats.iter().find(|s| s.id == w.retired).unwrap();
        assert_eq!(old.lifecycle, Lifecycle::Retired);
        assert_eq!(old.clones.len(), 1);
        // a retired clone of a kept seat is also hidden by default
        let mut fx = Fx::new();
        let t = fx.teamspace("p", Lifecycle::Active);
        let s = fx.seat(&t, "s", Lifecycle::Active);
        fx.clone_rec(&s, "live", CloneLifecycle::Active, vec![], None);
        fx.clone_rec(&s, "dead", CloneLifecycle::Retired, vec![], None);
        fx.commit("c");
        let n = |all| {
            roster(&fx, Scope::Instance, all).teamspaces[0].seats[0]
                .clones
                .len()
        };
        assert_eq!((n(false), n(true)), (1, 2));
    }

    #[test]
    fn scopes_filter() {
        let mut w = world();
        let t2 = w.fx.teamspace("other", Lifecycle::Active);
        let s2 = w.fx.seat(&t2, "elsewhere", Lifecycle::Active);
        w.fx.teamspace("empty", Lifecycle::Active);
        w.fx.commit("more");
        assert!(roster(&w.fx, Scope::Global, true).teamspaces.is_empty());
        let only = roster(&w.fx, Scope::Teamspace(w.t.clone()), false);
        assert_eq!(only.teamspaces.len(), 1);
        assert_eq!(only.teamspaces[0].id, w.t);
        let seat = roster(&w.fx, Scope::Seat(s2.clone()), false);
        assert_eq!(seat.teamspaces.len(), 1);
        assert_eq!(seat.teamspaces[0].id, t2);
        assert_eq!(seat.teamspaces[0].seats.len(), 1);
        assert_eq!(seat.teamspaces[0].seats[0].id, s2);
        // a seatless teamspace named by the scope still prints
        let empty = w.fx.teamspace("alone", Lifecycle::Active);
        w.fx.commit("alone");
        let r = roster(&w.fx, Scope::Teamspace(empty.clone()), false);
        assert_eq!(r.teamspaces.len(), 1);
        assert!(r.teamspaces[0].seats.is_empty());
        // ... but is absent from the whole-instance roster
        let all = roster(&w.fx, Scope::Instance, false);
        assert!(all.teamspaces.iter().all(|t| t.id != empty));
    }

    #[test]
    fn manager_and_flags() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let nm = fx.seat(&t, "node-manager", Lifecycle::Active);
        let worker = fx.seat(&t, "worker", Lifecycle::Active);
        let reloader = fx.seat(&t, "reloader", Lifecycle::Dormant);
        fx.seat_mut(&worker).manager = Some(nm.clone());
        fx.seat_mut(&reloader).reload_required = true;
        fx.set_node_manager(&nm);
        fx.commit("c");
        let r = roster(&fx, Scope::Instance, false);
        let seat = |id: &SeatId| r.teamspaces[0].seats.iter().find(|s| &s.id == id).unwrap();
        assert_eq!(
            seat(&worker).manager,
            Some(ManagerRef {
                id: nm.clone(),
                name: "node-manager".into()
            })
        );
        assert!(!seat(&worker).is_node_manager);
        assert!(seat(&nm).is_node_manager);
        assert_eq!(seat(&nm).manager, None);
        assert!(seat(&reloader).reload_required);
        assert!(!seat(&worker).reload_required);
    }

    #[test]
    fn instructions_unknown_and_error_row() {
        let mut w = world();
        let bad = w.fx.seat(&w.t, "broken", Lifecycle::Active);
        w.fx.clone_rec(&bad, "main", CloneLifecycle::Active, vec![], None);
        w.fx.seat_mut(&bad).template_ref = Some(TemplateRef {
            template: TemplateId::new(),
            member: MemberId::new(),
        });
        w.fx.commit("broken");
        let r = roster(&w.fx, Scope::Instance, false);
        let mut seen_ok = 0;
        for s in &r.teamspaces[0].seats {
            for c in &s.clones {
                let v = serde_json::to_value(&c.instructions).unwrap();
                if s.id == bad {
                    assert_eq!(v["status"], json!("error"));
                    assert!(!v["message"].as_str().unwrap().is_empty());
                } else {
                    seen_ok += 1;
                    assert_eq!(v["status"], json!("unknown"));
                    assert_eq!(v["parts"], json!([]));
                    assert_eq!(v["omitted"], json!([]));
                }
            }
        }
        assert_eq!(seen_ok, 2, "both foreman clones render normally");
    }

    #[test]
    fn reserved_slots_serialize() {
        let w = world();
        let at = pin_head(&w.fx.store).unwrap();
        let r = roster(&w.fx, Scope::Instance, false);
        let v = serde_json::to_value(Envelope::new(&at, r).with_live(false)).unwrap();
        assert_eq!(v["schema"], json!(1));
        assert_eq!(v["head"], json!(at.0));
        assert_eq!(v["live"], json!(false));
        assert_eq!(v["live_unavailable"], json!(null));
        let obj = v.as_object().unwrap();
        for k in ["threads_live", "unmanaged"] {
            assert!(!obj.contains_key(k), "{k}");
        }
        assert!(obj.contains_key("scan"), "the last_change pass ran");
        let mut clones = 0;
        for s in v["teamspaces"][0]["seats"].as_array().unwrap() {
            assert!(s["last_change"].is_object() || s["last_change"].is_null());
            assert_eq!(s["last_change_scanned"], json!(true));
            assert!(s["manager"].is_null());
            assert!(s["is_node_manager"].is_boolean() && s["reload_required"].is_boolean());
            for c in s["clones"].as_array().unwrap() {
                clones += 1;
                assert_eq!(c["live"], json!(null));
                for k in ["availability", "pane", "tab", "workspace", "observed_at"] {
                    assert!(c["runtime"].as_object().unwrap().contains_key(k), "{k}");
                }
                assert!(c["instructions"]["parts"].is_array());
            }
        }
        assert_eq!(clones, 2);
        let occ = v["teamspaces"][0]["seats"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|s| s["clones"].as_array().unwrap())
            .map(|c| &c["occupant"])
            .find(|o| !o.is_null())
            .expect("one clone has an occupant");
        assert_eq!(occ["native_session_id"], json!("3f2a"));
        assert_eq!(occ["transcript"]["path"], json!("/t/3f2a.jsonl"));
    }

    #[test]
    fn round_trips() {
        let w = world();
        let r = roster(&w.fx, Scope::Instance, true);
        let back: Roster = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn render_text_pins_one_seat_block() {
        let w = world();
        let r = roster(&w.fx, Scope::Seat(w.active.clone()), false);
        let mut out = String::new();
        r.render_text(&mut out);
        let lines: Vec<_> = out.lines().collect();
        assert_eq!(lines.len(), 4, "{out}");
        assert!(lines[0].starts_with("proj (ts_") && lines[0].ends_with(") active"));
        assert!(
            lines[1].starts_with("  foreman (st_") && lines[1].contains(") active  last change "),
            "{}",
            lines[1]
        );
        let main = lines.iter().find(|l| l.contains("main (cl_")).unwrap();
        assert!(
            main.starts_with("    main (cl_")
                && main.contains(")  present  w3:t2:p7  claude ns_")
                && main.contains("(3f2a, /t/3f2a.jsonl) since 00:00Z  threads sn1  resolved  instructions: unknown"),
            "{main}"
        );
        let alt = lines.iter().find(|l| l.contains("alt (cl_")).unwrap();
        assert!(
            alt.contains(")  unknown  -  -  threads -  -  instructions: unknown"),
            "{alt}"
        );
    }

    fn human() -> crate::model::change::Requester {
        crate::model::change::Requester {
            human: true,
            ..Default::default()
        }
    }

    /// Change the seat's record and commit it under an op with `summary`.
    fn touch(fx: &mut Fx, seat: &SeatId, summary: &str) -> OpId {
        let rec = fx.seat_mut(seat);
        rec.reload_required = !rec.reload_required;
        let op = fx.operation(
            crate::model::change::RequestKind::SeatOverride,
            summary,
            human(),
        );
        fx.commit_with_trailers(summary, Some(&op), None);
        op
    }

    fn seat_of<'a>(r: &'a Roster, id: &SeatId) -> &'a RosterSeat {
        r.teamspaces
            .iter()
            .flat_map(|t| &t.seats)
            .find(|s| &s.id == id)
            .unwrap()
    }

    fn text(r: &Roster) -> String {
        let mut out = String::new();
        r.render_text(&mut out);
        out
    }

    #[test]
    fn last_change_per_seat_single_pass() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.set_time("2026-11-05T10:00:00Z");
        fx.commit("init");
        fx.set_time("2026-11-05T11:00:00Z");
        touch(&mut fx, &a, "old a");
        fx.set_time("2026-11-05T12:00:00Z");
        let op_b = touch(&mut fx, &b, "new b");
        fx.set_time("2026-11-05T13:00:00Z");
        let op_a = touch(&mut fx, &a, "new a");
        let r = roster(&fx, Scope::Instance, false);
        let la = seat_of(&r, &a).last_change.clone().unwrap();
        let lb = seat_of(&r, &b).last_change.clone().unwrap();
        assert_eq!((la.op, la.summary.as_str()), (Some(op_a), "new a"));
        assert_eq!(la.at, ts("2026-11-05T13:00:00Z"));
        assert_eq!((lb.op, lb.summary.as_str()), (Some(op_b), "new b"));
        assert_eq!(seat_of(&r, &a).last_change_scanned, Some(true));
        // one pass stops at the commit that filled the last seat: "new a", "new b" and nothing older
        let scan = r.scan.unwrap();
        assert_eq!((scan.scanned, scan.stopped_early), (2, false));
        let out = text(&r);
        assert!(out.contains("last change 2026-11-05 13:00Z new a"), "{out}");
        assert!(out.contains("last change 2026-11-05 12:00Z new b"), "{out}");
    }

    /// alpha changed at init and after the repair; beta's newest change sits in a tree with a record that
    /// does not parse. Returns the fixture, alpha, beta and the unreadable commit.
    fn unreadable_tree_world() -> (Fx, SeatId, SeatId, CommitId) {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.set_time("2026-11-05T10:00:00Z");
        fx.commit("init");
        fx.set_time("2026-11-05T11:00:00Z");
        fx.put_file(
            RepoPath::new("teamspaces/zz-bad/teamspace.toml").unwrap(),
            b"{not toml".to_vec(),
        );
        touch(&mut fx, &b, "beta while broken");
        let bad = pin_head(&fx.store).unwrap();
        fx.set_time("2026-11-05T12:00:00Z");
        fx.delete_file(RepoPath::new("teamspaces/zz-bad/teamspace.toml").unwrap());
        touch(&mut fx, &a, "alpha after repair");
        (fx, a, b, bad)
    }

    #[test]
    fn roster_last_change_degrades_on_unparseable_historical_tree() {
        let (fx, a, b, bad) = unreadable_tree_world();
        let r = roster(&fx, Scope::Instance, false);
        let sa = seat_of(&r, &a);
        assert_eq!(
            sa.last_change.as_ref().unwrap().summary,
            "alpha after repair"
        );
        assert_eq!(sa.last_change_unreadable, None);
        // beta: the walk reached the unreadable tree while beta was unmatched; it must not fall through to init
        let sb = seat_of(&r, &b);
        assert_eq!(sb.last_change, None);
        assert_eq!(sb.last_change_scanned, Some(false));
        assert_eq!(sb.last_change_unreadable, Some(bad.clone()));
        let v = serde_json::to_value(sb).unwrap();
        assert_eq!(v["last_change_unreadable"], json!(bad.0));
        assert!(serde_json::to_value(sa).unwrap()["last_change_unreadable"].is_null());
    }

    #[test]
    fn roster_text_warns_on_unreadable_historical_tree() {
        let (fx, a, b, bad) = unreadable_tree_world();
        let out = text(&roster(&fx, Scope::Instance, false));
        let short = &bad.0[..12];
        let line_of = |id: &SeatId| {
            out.lines()
                .find(|l| l.contains(&id.to_string()))
                .unwrap()
                .to_string()
        };
        let lb = line_of(&b);
        assert!(
            lb.ends_with(&format!("last change unknown (unreadable tree at {short})")),
            "{lb}"
        );
        assert!(!lb.contains("older than scan"), "{lb}");
        assert!(line_of(&a).contains("last change 2026-11-05 12:00Z alpha after repair"));
        let warnings: Vec<&str> = out.lines().filter(|l| l.starts_with("warning:")).collect();
        assert_eq!(warnings.len(), 1, "{out}");
        assert!(
            warnings[0].contains("1 seats") && warnings[0].contains("last_change_unreadable"),
            "{warnings:?}"
        );
    }

    #[test]
    fn roster_seat_matched_before_the_unreadable_tree_is_unaffected() {
        let (fx, a, _b, _bad) = unreadable_tree_world();
        let r = roster(&fx, Scope::Seat(a.clone()), false);
        let sa = seat_of(&r, &a);
        assert_eq!(
            sa.last_change.as_ref().unwrap().summary,
            "alpha after repair"
        );
        assert_eq!(sa.last_change_scanned, Some(true));
        assert_eq!(sa.last_change_unreadable, None);
        assert!(!text(&r).contains("warning:"));
    }

    #[test]
    fn shared_tree_resolution_matches_single_seat_runs() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.set_time("2026-11-05T10:00:00Z");
        fx.commit("init");
        fx.set_time("2026-11-05T11:00:00Z");
        touch(&mut fx, &b, "b");
        fx.set_time("2026-11-05T12:00:00Z");
        touch(&mut fx, &a, "a");
        fx.set_time("2026-11-05T13:00:00Z");
        touch(&mut fx, &a, "a again");
        let both = roster(&fx, Scope::Instance, false);
        for id in [&a, &b] {
            let single = roster(&fx, Scope::Seat(id.clone()), false);
            let (one, two) = (seat_of(&single, id), seat_of(&both, id));
            assert!(one.last_change.is_some());
            assert_eq!(one.last_change, two.last_change);
            assert_eq!(one.last_change_scanned, two.last_change_scanned);
        }
    }

    /// A seat with one clone whose loaded record is of `rules/a.md` at "a1", then `rules/a.md` changes
    /// (commit `touched`) and an unrelated commit lands on top.
    fn stale_world() -> (Fx, SeatId, CloneId, CommitId) {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let seat = fx.seat(&t, "foreman", Lifecycle::Active);
        let sess = session(Harness::Claude, "s-1", "2026-11-01T10:00:00Z", None, None);
        let occ = sess.id.clone();
        let clone = fx.clone_rec(&seat, "main", CloneLifecycle::Active, vec![sess], Some(occ));
        let rules = RepoPath::new("rules/a.md").unwrap();
        fx.put_file(rules.clone(), b"a1\n".to_vec());
        let loaded_at = fx.commit("rules a1");
        let view = CommitView {
            store: &fx.store as &dyn Store,
            at: loaded_at.clone(),
        };
        let head = render_instructions(&view, &loaded_at, &seat).unwrap();
        let fit = crate::bootstrap::instructions::fit_hook(
            &head,
            crate::bootstrap::instructions::HOOK_RENDER_CAP,
        );
        loaded::record(
            fx.store.root(),
            &clone,
            &head,
            &fit,
            loaded::InjectionSource::Hook,
            Some("s-1".into()),
            true,
            ts("2026-11-01T11:00:00Z"),
        );
        fx.put_file(rules, b"a2\n".to_vec());
        let touched = fx.commit("rules a2");
        fx.put_file(RepoPath::new("unrelated.md").unwrap(), b"x".to_vec());
        fx.commit("elsewhere");
        (fx, seat, clone, touched)
    }

    #[test]
    fn stale_part_walk_honours_the_callers_cap() {
        let (fx, seat, clone, touched) = stale_world();
        let at = pin_head(&fx.store).unwrap();
        let q = RosterQuery {
            scope: Scope::Instance,
            all: false,
        };
        let stale_commit = |r: &Roster| {
            let c = seat_of(r, &seat)
                .clones
                .iter()
                .find(|c| c.id == clone)
                .unwrap();
            assert_eq!(c.instructions.status, InstructionsStatus::Stale);
            c.instructions.stale_parts[0].path_last_touched.clone()
        };
        let full = build_with_cap(&fx.store, &at, &q, 100).unwrap();
        assert_eq!(stale_commit(&full), Some(touched.0));
        // The cap of one commit excludes the touching commit: the column is null, not a wider walk.
        let capped = build_with_cap(&fx.store, &at, &q, 1).unwrap();
        assert_eq!(stale_commit(&capped), None);
    }

    #[test]
    fn older_than_scan() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.commit("init");
        touch(&mut fx, &a, "only a change");
        touch(&mut fx, &b, "b 1");
        touch(&mut fx, &b, "b 2");
        let at = pin_head(&fx.store).unwrap();
        let r = build_with_cap(
            &fx.store,
            &at,
            &RosterQuery {
                scope: Scope::Instance,
                all: false,
            },
            2,
        )
        .unwrap();
        let sa = seat_of(&r, &a);
        assert_eq!(
            (&sa.last_change, sa.last_change_scanned),
            (&None, Some(false))
        );
        assert_eq!(seat_of(&r, &b).last_change_scanned, Some(true));
        let scan = r.scan.unwrap();
        assert_eq!(
            (scan.scanned, scan.max_scan, scan.stopped_early),
            (2, 2, true)
        );
        let out = text(&r);
        let line = out.lines().find(|l| l.contains("alpha (st_")).unwrap();
        assert!(line.ends_with("last change older than scan"), "{line}");
    }

    #[test]
    fn none_after_root() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        fx.seat(&t, "alpha", Lifecycle::Active);
        fx.commit("init");
        // a seat that exists in no commit of the history: its scope matches nothing, the walk reaches the root
        let ghost = SeatId::new();
        let mut teamspaces = vec![RosterTeamspace {
            id: t.clone(),
            name: "proj".into(),
            lifecycle: Lifecycle::Active,
            seats: vec![RosterSeat {
                id: ghost.clone(),
                name: "ghost".into(),
                lifecycle: Lifecycle::Active,
                manager: None,
                is_node_manager: false,
                reload_required: false,
                last_change: None,
                last_change_scanned: None,
                last_change_unreadable: None,
                clones: vec![],
            }],
        }];
        let at = pin_head(&fx.store).unwrap();
        let scan = fill_last_changes(&fx.store, &at, &mut teamspaces, 5000)
            .unwrap()
            .unwrap();
        assert!(!scan.stopped_early);
        let r = Roster {
            live_unavailable: None,
            scan: Some(scan),
            threads_live: None,
            unmanaged: None,
            teamspaces,
        };
        let g = seat_of(&r, &ghost);
        assert_eq!((&g.last_change, g.last_change_scanned), (&None, Some(true)));
        let out = text(&r);
        assert!(out.lines().any(|l| l.ends_with("last change -")), "{out}");
    }

    #[test]
    fn scan_present_only_when_pass_runs() {
        let w = world();
        let at = pin_head(&w.fx.store).unwrap();
        let json = |scope: Scope| {
            serde_json::to_value(Envelope::new(&at, roster(&w.fx, scope, false))).unwrap()
        };
        let with = json(Scope::Instance);
        let scan = with["scan"].as_object().expect("scan object");
        assert_eq!(scan["max_scan"], json!(5000));
        assert_eq!(scan["stopped_early"], json!(false));
        assert!(scan["scanned"].as_u64().unwrap() >= 1);
        // global scope lists no seat, so no pass runs
        let without = json(Scope::Global);
        assert!(!without.as_object().unwrap().contains_key("scan"));
        let empty = Fx::new();
        let at = pin_head(&empty.store).unwrap();
        let v = serde_json::to_value(Envelope::new(&at, roster(&empty, Scope::Instance, false)))
            .unwrap();
        assert!(!v.as_object().unwrap().contains_key("scan"));
    }

    #[test]
    fn matches_log() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.commit("init");
        touch(&mut fx, &a, "a1");
        touch(&mut fx, &b, "b1");
        touch(&mut fx, &a, "a2");
        let at = pin_head(&fx.store).unwrap();
        let r = roster(&fx, Scope::Instance, false);
        for id in [&a, &b] {
            let q = LogQuery {
                scope: Scope::Seat(id.clone()),
                by: None,
                all: false,
                since: None,
                limit: 1,
            };
            let (v, _) = q.run(&HistoryWalker::new(&fx.store, &at, 5000)).unwrap();
            let row = serde_json::to_value(&v.rows[0]).unwrap();
            let lc = seat_of(&r, id).last_change.as_ref().unwrap();
            assert_eq!(row["op"], serde_json::to_value(&lc.op).unwrap());
            assert_eq!(row["summary"], json!(lc.summary));
            assert_eq!(row["at"], serde_json::to_value(lc.at).unwrap());
        }
    }

    #[test]
    fn instructions_text_forms() {
        let mut v = InstructionsView::unknown();
        assert_eq!(v.summary_text(), "unknown");
        v.status = InstructionsStatus::Current;
        v.loaded_rev = Some("1e01e11c4a2b9999".into());
        assert_eq!(v.summary_text(), "current @1e01e11c4a2b");
        v.truncated = true;
        assert_eq!(v.summary_text(), "current @1e01e11c4a2b truncated");
        assert_eq!(
            InstructionsView::error("boom").summary_text(),
            "error: boom"
        );
    }

    // ---- live overlay ----

    use crate::ports::herdr::{AgentInfo, PaneInfo, TabInfo, WorkspaceInfo};

    fn inc(pid: u32) -> Incarnation {
        Incarnation {
            generation: 1,
            server_pid: Some(pid),
            server_started: Some("t0".into()),
        }
    }

    fn pane(id: &str, label: Option<&str>, agent: Option<(&str, AgentStatus)>) -> PaneInfo {
        PaneInfo {
            id: HerdrPaneId(id.into()),
            terminal_id: None,
            label: label.map(str::to_owned),
            cwd: None,
            metadata: Default::default(),
            agent: agent.map(|(k, s)| AgentInfo {
                kind: k.into(),
                status: s,
                session: None,
            }),
        }
    }

    fn tab(id: &str, label: &str, panes: Vec<PaneInfo>) -> TabInfo {
        TabInfo {
            id: HerdrTabId(id.into()),
            label: label.into(),
            panes,
        }
    }

    fn ws(id: &str, label: &str, tabs: Vec<TabInfo>) -> WorkspaceInfo {
        WorkspaceInfo {
            id: HerdrWorkspaceId(id.into()),
            label: label.into(),
            metadata: Default::default(),
            tabs,
        }
    }

    /// w3/t2/p7 (the world's present clone) with an idle claude agent, plus unbound w9/t9/p9 and a second
    /// pane p8 in the bound tab.
    fn snap(pid: u32) -> HerdrSnapshot {
        HerdrSnapshot {
            incarnation: inc(pid),
            workspaces: vec![
                ws(
                    "w3",
                    "graph",
                    vec![tab(
                        "t2",
                        "foreman",
                        vec![
                            pane("p7", None, Some(("claude", AgentStatus::Idle))),
                            pane("p8", Some("scratch"), None),
                        ],
                    )],
                ),
                ws("w9", "", vec![tab("t9", "", vec![pane("p9", None, None)])]),
            ],
        }
    }

    fn live_world(bound_pid: u32) -> (World, Roster, Bindings) {
        let mut w = world();
        let mut b = w.fx.clone_mut(&w.present).runtime.bound.clone().unwrap();
        b.incarnation = inc(bound_pid);
        let rt = Runtime {
            availability: Availability::Present,
            bound: Some(b),
            observed_at: None,
        };
        let present = w.present.clone();
        w.fx.set_runtime(&present, rt);
        w.fx.commit("rebind");
        let at = pin_head(&w.fx.store).unwrap();
        let q = RosterQuery {
            scope: Scope::Instance,
            all: false,
        };
        let (r, b) = build_with_bindings(&w.fx.store, &at, &q, true).unwrap();
        (w, r, b)
    }

    fn clone_of<'a>(r: &'a Roster, id: &CloneId) -> &'a RosterClone {
        r.teamspaces
            .iter()
            .flat_map(|t| &t.seats)
            .flat_map(|s| &s.clones)
            .find(|c| &c.id == id)
            .unwrap()
    }

    fn threads_ok() -> ThreadsRead {
        ThreadsRead::Ok {
            refusals: BTreeMap::from([("sn9".to_owned(), "refused".to_owned())]),
            lost: vec![json!({"seat": "sn8"})],
        }
    }

    #[test]
    fn overlay_matches_same_server() {
        let (w, mut r, b) = live_world(5);
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), false);
        let live = clone_of(&r, &w.present).live.clone().unwrap();
        assert!(live.live_pane_matches && !live.binding_from_earlier_server);
        assert_eq!(
            live.agent,
            Some(AgentView {
                kind: "claude".into(),
                status: AgentStatus::Idle
            })
        );
        // a clone with no binding is live but matches nothing
        let alt = clone_of(&r, &w.absent).live.clone().unwrap();
        assert_eq!((alt.agent, alt.live_pane_matches), (None, false));
        assert!(!alt.binding_from_earlier_server);
        assert!(r.live_unavailable.is_none() && r.unmanaged.is_none());
        let tl = r.threads_live.unwrap();
        assert_eq!(tl.seat_refusals.unwrap()["sn9"], "refused");
        assert_eq!(tl.seat_lost.unwrap().len(), 1);
    }

    #[test]
    fn matches_needs_the_pane_in_that_tab_and_workspace() {
        let (w, mut r, b) = live_world(5);
        let mut s = snap(5);
        // the same pane id now lives in another tab
        let moved = s.workspaces[0].tabs[0].panes.remove(0);
        s.workspaces[1].tabs[0].panes.push(moved);
        overlay(&mut r, &b, Ok(&s), threads_ok(), false);
        let live = clone_of(&r, &w.present).live.clone().unwrap();
        assert!(!live.live_pane_matches && live.agent.is_none());
        assert!(!live.binding_from_earlier_server);
    }

    #[test]
    fn earlier_incarnation_is_false_and_reported() {
        let (w, mut r, b) = live_world(4);
        // the new server (pid 5) reuses w3/t2/p7
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), false);
        let live = clone_of(&r, &w.present).live.clone().unwrap();
        assert!(!live.live_pane_matches);
        assert!(live.binding_from_earlier_server);
        assert!(
            live.agent.is_none(),
            "no agent for a binding of another server"
        );
        let mut out = String::new();
        r.render_text(&mut out);
        assert!(out.contains("binding from earlier herdr server"), "{out}");
    }

    #[test]
    fn degraded_herdr() {
        let (w, mut r, b) = live_world(5);
        overlay(
            &mut r,
            &b,
            Err("no herdr client".into()),
            threads_ok(),
            true,
        );
        for c in r
            .teamspaces
            .iter()
            .flat_map(|t| &t.seats)
            .flat_map(|s| &s.clones)
        {
            assert!(c.live.is_none());
        }
        assert_eq!(
            r.live_unavailable,
            Some(LiveUnavailable {
                herdr: Some("no herdr client".into()),
                threads: None
            })
        );
        assert_eq!(r.unmanaged, Some(None), "null, not an empty list");
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["unmanaged"], json!(null));
        assert!(v.as_object().unwrap().contains_key("unmanaged"));
        assert_eq!(v["live_unavailable"], json!({"herdr": "no herdr client"}));
        let mut out = String::new();
        r.render_text(&mut out);
        assert_eq!(
            out.lines().next(),
            Some("live data unavailable: herdr: no herdr client")
        );
        let _ = w;
    }

    #[test]
    fn degraded_threads() {
        let (w, mut r, b) = live_world(5);
        overlay(
            &mut r,
            &b,
            Ok(&snap(5)),
            ThreadsRead::Unavailable("seat view rejected".into()),
            false,
        );
        assert_eq!(
            r.threads_live,
            Some(ThreadsLive {
                seat_refusals: None,
                seat_lost: None
            })
        );
        assert_eq!(
            r.live_unavailable,
            Some(LiveUnavailable {
                herdr: None,
                threads: Some("seat view rejected".into())
            })
        );
        assert!(
            clone_of(&r, &w.present)
                .live
                .as_ref()
                .unwrap()
                .live_pane_matches
        );
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v["live_unavailable"],
            json!({"threads": "seat view rejected"})
        );
        assert_eq!(
            v["threads_live"],
            json!({"seat_refusals": null, "seat_lost": null})
        );
        let mut out = String::new();
        r.render_text(&mut out);
        assert_eq!(
            out.lines().next(),
            Some("live data unavailable: threads: seat view rejected")
        );
    }

    #[test]
    fn live_unavailable_null_when_all_read() {
        let (_w, mut r, b) = live_world(5);
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), false);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["live_unavailable"], json!(null));
        let mut out = String::new();
        r.render_text(&mut out);
        assert!(!out.contains("unavailable"), "{out}");
    }

    #[test]
    fn unmanaged_lists_only_unbound() {
        let (_w, mut r, mut b) = live_world(5);
        // an earlier-server binding naming w9/t9/p9 does not hide the new server's objects; a retired
        // record's binding is never collected; a same-server one hides its objects
        b.all.push(Binding {
            workspace_id: Some(HerdrWorkspaceId("w9".into())),
            tab_id: Some(HerdrTabId("t9".into())),
            pane_id: Some(HerdrPaneId("p9".into())),
            incarnation: inc(4),
            ..Default::default()
        });
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), true);
        let u = r.unmanaged.clone().unwrap().unwrap();
        let ids = |v: Vec<&str>| v.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(
            u.workspaces
                .iter()
                .map(|w| w.id.0.clone())
                .collect::<Vec<_>>(),
            ids(vec!["w9"])
        );
        assert_eq!(
            u.tabs
                .iter()
                .map(|t| (t.id.0.clone(), t.workspace.0.clone()))
                .collect::<Vec<_>>(),
            vec![("t9".to_owned(), "w9".to_owned())]
        );
        assert_eq!(
            u.panes
                .iter()
                .map(|p| (p.id.0.clone(), p.tab.0.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("p8".to_owned(), "t2".to_owned()),
                ("p9".to_owned(), "t9".to_owned())
            ]
        );
        let mut out = String::new();
        r.render_text(&mut out);
        assert!(out.contains("unmanaged:\n  workspace w9 -\n  tab t9 - in w9\n  pane p8 scratch in t2\n  pane p9 - in t9"), "{out}");
        // the JSON section carries ids, labels and parent ids only
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v["unmanaged"]["panes"][0],
            json!({"id": "p8", "label": "scratch", "tab": "t2"})
        );
    }

    #[test]
    fn unmanaged_collects_only_non_retired_bindings() {
        let mut fx = Fx::new();
        let t = fx.teamspace("p", Lifecycle::Active);
        let s = fx.seat(&t, "s", Lifecycle::Active);
        let bound = |pane: &str| Runtime {
            availability: Availability::Present,
            bound: Some(Binding {
                pane_id: Some(HerdrPaneId(pane.into())),
                incarnation: inc(5),
                ..Default::default()
            }),
            observed_at: None,
        };
        let live = fx.clone_rec(&s, "live", CloneLifecycle::Active, vec![], None);
        let dead = fx.clone_rec(&s, "dead", CloneLifecycle::Retired, vec![], None);
        fx.set_runtime(&live, bound("p1"));
        fx.set_runtime(&dead, bound("p2"));
        fx.commit("c");
        let at = pin_head(&fx.store).unwrap();
        // a seat scope still collects the whole instance's bindings
        let q = RosterQuery {
            scope: Scope::Seat(s),
            all: true,
        };
        let (_r, b) = build_with_bindings(&fx.store, &at, &q, true).unwrap();
        let panes: Vec<_> = b.all.iter().map(|b| b.pane_id.clone().unwrap().0).collect();
        assert_eq!(
            panes,
            vec!["p1".to_owned()],
            "the retired clone's binding is not collected"
        );
        assert!(b.clones.contains_key(&live) && b.clones.contains_key(&dead));
    }

    #[test]
    fn unmanaged_label_null() {
        let (_w, mut r, b) = live_world(5);
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), true);
        let u = r.unmanaged.unwrap().unwrap();
        assert_eq!(u.workspaces[0].label, None);
        assert_eq!(u.tabs[0].label, None);
        assert_eq!(u.panes[0].label.as_deref(), Some("scratch"));
        assert_eq!(u.panes[1].label, None);
    }

    #[test]
    fn unmanaged_absent_without_flag_and_round_trips() {
        let (_w, mut r, b) = live_world(5);
        overlay(&mut r, &b, Ok(&snap(5)), threads_ok(), false);
        let v = serde_json::to_value(&r).unwrap();
        assert!(!v.as_object().unwrap().contains_key("unmanaged"));
        let back: Roster = serde_json::from_value(v).unwrap();
        assert_eq!(back.unmanaged, None);
        // null survives the daemon-to-CLI round trip as null, not as absent
        overlay(&mut r, &b, Err("x".into()), threads_ok(), true);
        let back: Roster = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back.unmanaged, Some(None));
        assert_eq!(back, r);
    }

    #[test]
    fn bookkeeping_skipped_and_rename_invalidates_last_change_cache() {
        let mut fx = Fx::new();
        let t = fx.teamspace("proj", Lifecycle::Active);
        let a = fx.seat(&t, "alpha", Lifecycle::Active);
        let b = fx.seat(&t, "beta", Lifecycle::Active);
        fx.set_time("2026-11-05T10:00:00Z");
        fx.commit("init");
        // alpha's newest non-bookkeeping change happened under its old folder name.
        fx.set_time("2026-11-05T11:00:00Z");
        fx.put_file(
            RepoPath::new("teamspaces/proj/seats/alpha/notes.md").unwrap(),
            b"1".to_vec(),
        );
        let op_a = fx.operation(
            crate::model::change::RequestKind::SeatOverride,
            "alpha old folder",
            human(),
        );
        fx.commit_with_trailers("alpha old folder", Some(&op_a), None);
        // Rename alpha via a bookkeeping commit? No, SeatRename is non-bookkeeping; test
        // bookkeeping on top of beta's change, and rename alpha before beta's newest change.
        fx.set_time("2026-11-05T12:00:00Z");
        fx.rename_seat(&b, "beta2");
        let op_b = fx.operation(
            crate::model::change::RequestKind::SeatRename,
            "beta renamed",
            human(),
        );
        fx.commit_with_trailers("beta renamed", Some(&op_b), None);
        // Bookkeeping commit touching alpha's folder should be skipped for last_change.
        fx.set_time("2026-11-05T13:00:00Z");
        fx.put_file(
            RepoPath::new("teamspaces/proj/seats/alpha/notes.md").unwrap(),
            b"2".to_vec(),
        );
        let op_book = fx.operation(
            crate::model::change::RequestKind::Bookkeeping,
            "bookkeeping",
            crate::model::change::Requester::default(),
        );
        fx.commit_with_trailers("bookkeeping", Some(&op_book), None);

        let r = roster(&fx, Scope::Instance, false);
        assert_eq!(
            seat_of(&r, &a).last_change.as_ref().unwrap().summary,
            "alpha old folder"
        );
        assert_eq!(
            seat_of(&r, &b).last_change.as_ref().unwrap().summary,
            "beta renamed"
        );
    }
}
