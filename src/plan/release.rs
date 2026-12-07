//! `seat release <seat>` and `teamspace release <ts>`: the way back out of an adoption (design 2026-11-07 G4,
//! section 3). A release retires the records with mechanism `released` (history kept), drops their bindings and
//! touches nothing in Herdr or threads: the tab, panes and agents keep running and the threads seat keeps its
//! memberships. Only adopted objects can be released; graph-created ones are retired.
//!
//! Undo of an adoption is a release too (`undo_plan` / `undo_mutate`, called by the undo kind), so it never
//! closes a tab.
use super::grammar::{self, Scope, positional};
use super::helpers::{
    Acc, SeatFacts, TsInfo, basename, do_retire_seat, do_retire_teamspace, mm, parse_args,
    read_seat, read_ts, rev_of, write_action,
};
use super::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use super::managers::reparent::reparent_effects;
use super::managers::retire::release_clearing;
use super::managers::set_node_manager;
use super::types::{Plan, PlanEffect, Reserved};
use crate::daemon::registry::CallerInfo;
use crate::model::action::{ActionKind, ActionRecord};
use crate::model::change::RequestKind;
use crate::model::common::{CloneLifecycle, Lifecycle, RetireMechanism};
use crate::model::{ActionId, AnyId, SeatId, TeamspaceId};
use crate::ports::store::{ObjectLocation, StoreError};
use crate::store::layout;
use crate::store::tree::TreeRead;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;

/// Index of live (not yet undone) `Adopt` actions keyed by the adopted `SeatId` or `TeamspaceId`.
struct LiveAdoptions(HashMap<AnyId, ObjectLocation>);

impl LiveAdoptions {
    fn load(tree: &dyn TreeRead) -> Result<Self, StoreError> {
        let mut by_target = HashMap::new();
        for (loc, a) in layout::list_actions(tree)? {
            if a.kind != ActionKind::Adopt || !a.undone_by.is_empty() {
                continue;
            }
            if let Some(seat) = a.compensation.get("seat").and_then(|v| v.as_str()) {
                if let Ok(id) = SeatId::parse(seat) {
                    by_target.entry(id.to_any()).or_insert(loc);
                }
            } else if let Some(ts) = a.compensation.get("teamspace").and_then(|v| v.as_str())
                && let Ok(id) = TeamspaceId::parse(ts)
            {
                by_target.entry(id.to_any()).or_insert(loc);
            }
        }
        Ok(Self(by_target))
    }

    fn contains(&self, id: &AnyId) -> bool {
        self.0.contains_key(id)
    }

    fn get(&self, id: &AnyId) -> Option<&ObjectLocation> {
        self.0.get(id)
    }
}

/// Whether `id` (a seat or teamspace) has a live (not yet undone/released) `Adopt` action.
pub(crate) fn is_adopted(tree: &dyn TreeRead, id: &AnyId) -> Result<bool, StoreError> {
    Ok(LiveAdoptions::load(tree)?.contains(id))
}

/// A release supersedes the live adopt action of what it releases: the action takes this op into `undone_by`,
/// so it leaves the undo list and a direct undo is refused as already undone. When the release is an undo of
/// that very action, `finalize` finds the op already there.
fn supersede_adoption(
    cx: &mut MutationCx<'_>,
    adoptions: &LiveAdoptions,
    id: &AnyId,
) -> Result<(), MutationError> {
    let Some(loc) = adoptions.get(id) else {
        return Ok(());
    };
    let mut rec: ActionRecord = cx.tree.read_record(&loc.record_path)?.ok_or_else(|| {
        MutationError::Bug(format!("action at {} vanished", loc.record_path.as_str()))
    })?;
    if !rec.undone_by.contains(&cx.op) {
        rec.undone_by.push(cx.op.clone());
    }
    cx.tree.put_record(loc.record_path.clone(), &mut rec)?;
    Ok(())
}

/// Refuse a seat that graph created or added to, or that is already gone.
fn check_seat(adoptions: &LiveAdoptions, f: &SeatFacts) -> Result<(), PlanError> {
    if f.rec.lifecycle == Lifecycle::Retired {
        return Err(PlanError::Invalid(format!(
            "seat {} is already retired",
            f.rec.name
        )));
    }
    if !adoptions.contains(&f.rec.id.to_any()) {
        return Err(PlanError::Invalid(format!(
            "seat {} was created by graph, not adopted; use `seat retire`, which closes its tab",
            f.rec.name
        )));
    }
    if let Some((_, c)) = f
        .clones
        .iter()
        .find(|(_, c)| c.lifecycle != CloneLifecycle::Retired && !c.keyless)
    {
        return Err(PlanError::Invalid(format!(
            "clone {} was added by graph; seat {} cannot be released",
            c.id, f.rec.name
        )));
    }
    Ok(())
}

/// `seat.release` plus one `clone.release` per live clone. Never a `runtime.*` effect.
fn seat_effects(f: &SeatFacts) -> Vec<PlanEffect> {
    let archive = layout::archived_seat_dir(&f.ts.loc.folder, basename(&f.loc.folder), &f.rec.id);
    let mut effects = vec![PlanEffect::new(
        "seat.release",
        f.rec.id.clone(),
        json!({ "name": f.rec.name, "path_from": f.loc.folder.as_str(), "path_to": archive.as_str() }),
    )];
    for (_, c) in f.active_clones() {
        effects.push(PlanEffect::new(
            "clone.release",
            c.id.clone(),
            json!({ "seat": f.rec.id, "name": c.name }),
        ));
    }
    effects
}

const CLEARS_NODE_MANAGER: &str =
    "this is the node manager and the graph's only live seat: the node manager becomes unassigned";

fn seat_warnings() -> Vec<String> {
    vec![
        "the Herdr tab, its panes and agents keep running; graph forgets them".to_owned(),
        "graph releases its own channel invitations; the threads seat and its other memberships stay".to_owned(),
        "graph's token stays on the Herdr panes; graph ignores a released object's token".to_owned(),
    ]
}

pub(crate) fn seat_plan(
    tree: &dyn TreeRead,
    seat: &SeatId,
    reserved: &mut Reserved,
) -> Result<PlanBody, PlanError> {
    let f = read_seat(tree, seat)?;
    let adoptions = LiveAdoptions::load(tree)?;
    check_seat(&adoptions, &f)?;
    let _act: ActionId = reserved.get_or_mint("act");
    let mut effects = seat_effects(&f);
    effects.extend(reparent_effects(tree, std::slice::from_ref(&f.rec.id))?);
    let mut relied_on = vec![rev_of(f.rec.id.clone(), f.rec.rev)];
    let mut warnings = seat_warnings();
    if let Some((e, g)) = release_clearing(tree, std::slice::from_ref(&f.rec.id))? {
        effects.push(e);
        relied_on.push(g);
        warnings.push(CLEARS_NODE_MANAGER.to_owned());
    }
    Ok(PlanBody {
        effects,
        relied_on,
        warnings,
        repair_required: None,
        summary: format!("release seat {}", f.rec.name),
    })
}

pub(crate) fn seat_mutate(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    act: &ActionId,
) -> Result<Applied, MutationError> {
    let f = read_seat(&cx.tree, seat).map_err(mm)?;
    let adoptions = LiveAdoptions::load(&cx.tree)?;
    check_seat(&adoptions, &f).map_err(mm)?;
    let clear = release_clearing(&cx.tree, std::slice::from_ref(seat))?.is_some();
    supersede_adoption(cx, &adoptions, &seat.to_any())?;
    let mut acc = Acc::default();
    do_retire_seat(cx, seat, act, RetireMechanism::Released, &mut acc, false)?;
    if clear {
        set_node_manager(&mut cx.tree, None)?;
    }
    let mut comp = toml::Table::new();
    comp.insert("seat".into(), toml::Value::String(seat.to_string()));
    write_action(cx, act, ActionKind::Release, acc, comp)?;
    Ok(Applied {
        summary: format!("release seat {}", f.rec.name),
        action: Some(act.clone()),
    })
}

/// Live seats of a teamspace, in listing order.
fn live_seats(tree: &dyn TreeRead, ts: &TsInfo) -> Result<Vec<SeatFacts>, PlanError> {
    let mut out = Vec::new();
    for (loc, rec) in layout::list_seats(tree, &ts.loc.folder)? {
        if rec.lifecycle != Lifecycle::Retired {
            let clones = layout::list_clones(tree, &loc.folder)?;
            out.push(SeatFacts {
                loc,
                rec,
                ts: ts.clone(),
                clones,
            });
        }
    }
    Ok(out)
}

fn check_teamspace(
    tree: &dyn TreeRead,
    adoptions: &LiveAdoptions,
    ts: &TsInfo,
) -> Result<Vec<SeatFacts>, PlanError> {
    if ts.rec.lifecycle == Lifecycle::Retired {
        return Err(PlanError::Invalid(format!(
            "teamspace {} is already retired",
            ts.rec.name
        )));
    }
    if !adoptions.contains(&ts.rec.id.to_any()) {
        return Err(PlanError::Invalid(format!(
            "teamspace {} was created by graph; use `teamspace retire`",
            ts.rec.name
        )));
    }
    let seats = live_seats(tree, ts)?;
    let mut graph_made = Vec::new();
    for f in &seats {
        if !adoptions.contains(&f.rec.id.to_any()) {
            graph_made.push(f.rec.name.clone());
        }
    }
    if !graph_made.is_empty() {
        return Err(PlanError::Invalid(format!(
            "teamspace {} has seats that graph created: {}; release or retire these first",
            ts.rec.name,
            graph_made.join(", ")
        )));
    }
    for f in &seats {
        check_seat(adoptions, f)?;
    }
    Ok(seats)
}

pub(crate) fn teamspace_plan(
    tree: &dyn TreeRead,
    id: &TeamspaceId,
    reserved: &mut Reserved,
) -> Result<PlanBody, PlanError> {
    let ts = read_ts(tree, id)?;
    let adoptions = LiveAdoptions::load(tree)?;
    let seats = check_teamspace(tree, &adoptions, &ts)?;
    let _act: ActionId = reserved.get_or_mint("act");
    let archive = layout::archived_teamspace_dir(basename(&ts.loc.folder), id);
    let mut effects = vec![PlanEffect::new(
        "teamspace.release",
        id.clone(),
        json!({ "name": ts.rec.name, "path_from": ts.loc.folder.as_str(), "path_to": archive.as_str() }),
    )];
    let mut relied_on = vec![rev_of(id.clone(), ts.rec.rev)];
    let mut releasing = Vec::new();
    for f in &seats {
        effects.extend(seat_effects(f));
        relied_on.push(rev_of(f.rec.id.clone(), f.rec.rev));
        releasing.push(f.rec.id.clone());
    }
    effects.extend(reparent_effects(tree, &releasing)?);
    let mut warnings = seat_warnings();
    if let Some((e, g)) = release_clearing(tree, &releasing)? {
        effects.push(e);
        relied_on.push(g);
        warnings.push(CLEARS_NODE_MANAGER.to_owned());
    }
    warnings[0] =
        "the Herdr workspace, its tabs, panes and agents keep running; graph forgets them"
            .to_owned();
    Ok(PlanBody {
        effects,
        relied_on,
        warnings,
        repair_required: None,
        summary: format!("release teamspace {}", ts.rec.name),
    })
}

pub(crate) fn teamspace_mutate(
    cx: &mut MutationCx<'_>,
    id: &TeamspaceId,
    act: &ActionId,
) -> Result<Applied, MutationError> {
    let ts = read_ts(&cx.tree, id).map_err(mm)?;
    let adoptions = LiveAdoptions::load(&cx.tree)?;
    let seats = check_teamspace(&cx.tree, &adoptions, &ts).map_err(mm)?;
    let mut acc = Acc::default();
    acc.retiring = seats.iter().map(|f| f.rec.id.clone()).collect();
    let releasing: Vec<SeatId> = acc.retiring.iter().cloned().collect();
    let clear = release_clearing(&cx.tree, &releasing)?.is_some();
    for f in &seats {
        supersede_adoption(cx, &adoptions, &f.rec.id.to_any())?;
    }
    supersede_adoption(cx, &adoptions, &id.to_any())?;
    let seat_ids: Vec<SeatId> = seats.iter().map(|f| f.rec.id.clone()).collect();
    do_retire_teamspace(cx, &ts, &seat_ids, act, RetireMechanism::Released, &mut acc)?;
    if clear {
        set_node_manager(&mut cx.tree, None)?;
    }
    let mut comp = toml::Table::new();
    comp.insert("teamspace".into(), toml::Value::String(id.to_string()));
    write_action(cx, act, ActionKind::Release, acc, comp)?;
    Ok(Applied {
        summary: format!("release teamspace {}", ts.rec.name),
        action: Some(act.clone()),
    })
}

/// What an adopt action bound: the seat it names, else the teamspace.
enum Adopted {
    Seat(SeatId),
    Teamspace(TeamspaceId),
}

fn adopted(orig: &ActionRecord) -> Result<Adopted, PlanError> {
    let s = |k: &str| orig.compensation.get(k).and_then(|v| v.as_str());
    let bad = || {
        PlanError::Invalid(format!(
            "adopt action {} names no seat or teamspace",
            orig.id
        ))
    };
    if let Some(seat) = s("seat") {
        return Ok(Adopted::Seat(seat.parse().map_err(|_| bad())?));
    }
    Ok(Adopted::Teamspace(
        s("teamspace").ok_or_else(bad)?.parse().map_err(|_| bad())?,
    ))
}

/// Undo of an adoption, plan side: the release of what the action adopted.
pub(crate) fn undo_plan(
    tree: &dyn TreeRead,
    orig: &ActionRecord,
    reserved: &mut Reserved,
) -> Result<PlanBody, PlanError> {
    match adopted(orig)? {
        Adopted::Seat(id) => seat_plan(tree, &id, reserved),
        Adopted::Teamspace(id) => teamspace_plan(tree, &id, reserved),
    }
}

/// Undo of an adoption, mutation side.
pub(crate) fn undo_mutate(
    cx: &mut MutationCx<'_>,
    orig: &ActionRecord,
    act: &ActionId,
) -> Result<Applied, MutationError> {
    match adopted(orig).map_err(mm)? {
        Adopted::Seat(id) => seat_mutate(cx, &id, act),
        Adopted::Teamspace(id) => teamspace_mutate(cx, &id, act),
    }
}

#[derive(Deserialize)]
struct SeatArgs {
    seat: String,
}

#[derive(Deserialize)]
struct TeamspaceArgs {
    teamspace: String,
}

pub(crate) struct SeatRelease;

impl OrgKind for SeatRelease {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatRelease
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "release")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s =
            positional(words, 0).ok_or_else(|| PlanError::Usage("seat release <seat>".into()))?;
        Ok(json!({ "seat": s }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatArgs = parse_args(args)?;
        let id = grammar::resolve_seat(cx.tree, &a.seat, Scope::Live)?;
        seat_plan(cx.tree, &id, reserved)
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatArgs = parse_args(args).map_err(mm)?;
        let id = grammar::resolve_seat(&cx.tree, &a.seat, Scope::Live).map_err(mm)?;
        seat_mutate(cx, &id, &plan.reserved.require("act")?)
    }
}

pub(crate) struct TeamspaceRelease;

impl OrgKind for TeamspaceRelease {
    fn kind(&self) -> RequestKind {
        RequestKind::TeamspaceRelease
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("teamspace", "release")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let ts = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("teamspace release <teamspace>".into()))?;
        Ok(json!({ "teamspace": ts }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: TeamspaceArgs = parse_args(args)?;
        let id = grammar::resolve_teamspace(cx.tree, &a.teamspace, Scope::Live)?;
        teamspace_plan(cx.tree, &id, reserved)
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: TeamspaceArgs = parse_args(args).map_err(mm)?;
        let id = grammar::resolve_teamspace(&cx.tree, &a.teamspace, Scope::Live).map_err(mm)?;
        teamspace_mutate(cx, &id, &plan.reserved.require("act")?)
    }
}

#[cfg(test)]
mod tests {
    use super::super::commands::{
        admit_apply_with, create_plan, create_plan_facts, create_plan_live,
    };
    use super::super::kind::LiveFacts;
    use super::super::kinds_extra::testkit::{Fx, commit, fx_fresh_with, fx_with, words};
    use super::super::types::StoredPlan;
    use super::*;
    use crate::journal::OpRow;
    use crate::model::clone::CloneRecord;
    use crate::model::common::Incarnation;
    use crate::model::operation::OpState;
    use crate::model::seat::SeatRecord;
    use crate::model::teamspace::TeamspaceRecord;
    use crate::model::{HerdrPaneId, HerdrTabId, HerdrTerminalId, HerdrWorkspaceId, PlanId};
    use crate::ports::herdr::{
        AgentInfo, AgentStatus, HerdrSnapshot, PaneInfo, ProcessInfo, TabInfo, WorkspaceInfo,
    };
    use crate::ports::store::Store;
    use crate::reconcile::planner::TOKEN_KEY;
    use crate::store::tree::CommitView;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn pane(id: &str, agent: Option<&str>, token: Option<String>) -> PaneInfo {
        PaneInfo {
            id: HerdrPaneId(id.into()),
            terminal_id: Some(HerdrTerminalId(format!("t-{id}"))),
            label: None,
            cwd: Some(PathBuf::from("/w")),
            metadata: token
                .map(|t| BTreeMap::from([(TOKEN_KEY.to_owned(), t)]))
                .unwrap_or_default(),
            agent: agent.map(|k| AgentInfo {
                kind: k.into(),
                status: AgentStatus::Idle,
                session: None,
            }),
        }
    }

    /// Workspace `legacy` with an agent tab `legacy` (pane p1) and a shell tab `tools` (pane p3).
    fn snap(p1_token: Option<String>) -> HerdrSnapshot {
        let tab = |l: &str, panes| TabInfo {
            id: HerdrTabId(format!("w1:{l}")),
            label: l.into(),
            panes,
        };
        HerdrSnapshot {
            incarnation: Incarnation {
                generation: 1,
                server_pid: Some(42),
                server_started: None,
            },
            workspaces: vec![WorkspaceInfo {
                id: HerdrWorkspaceId("w1".into()),
                label: "legacy".into(),
                metadata: BTreeMap::new(),
                tabs: vec![
                    tab("legacy", vec![pane("p1", Some("claude"), p1_token)]),
                    tab("tools", vec![pane("p3", None, None)]),
                ],
            }],
        }
    }

    fn facts(s: HerdrSnapshot, seats: &[(&str, &str)]) -> LiveFacts {
        let mut f = LiveFacts::new(s);
        let ids: Vec<HerdrPaneId> = f
            .snap
            .workspaces
            .iter()
            .flat_map(|w| {
                w.tabs
                    .iter()
                    .flat_map(|t| t.panes.iter().map(|p| p.id.clone()))
            })
            .collect();
        for id in ids {
            f.processes.insert(
                id,
                Ok(ProcessInfo {
                    foreground_pid: Some(7),
                    foreground_argv: ["claude", "--model", "opus"].map(String::from).to_vec(),
                    is_shell: false,
                }),
            );
        }
        for (p, s) in seats {
            f.seats
                .insert(HerdrPaneId((*p).into()), Ok(Some((*s).to_owned())));
        }
        f
    }

    fn kinds(k: &mut super::super::kind::KindRegistry) {
        crate::templates::register_kinds(k);
        crate::undo::register_kinds(k);
    }

    fn apply(fx: &Fx, sp: &StoredPlan, seats: &[(&str, &str)]) -> OpRow {
        let mut extra = serde_json::Map::new();
        if !seats.is_empty() {
            let m: serde_json::Map<String, serde_json::Value> = seats
                .iter()
                .map(|(p, s)| ((*p).to_owned(), json!(s)))
                .collect();
            extra.insert("threads_seats".into(), serde_json::Value::Object(m));
        }
        let op = admit_apply_with(
            &fx.deps,
            &CallerInfo::default(),
            sp.plan.id.as_str(),
            Some(&sp.hash),
            "relay",
            extra,
        )
        .unwrap_or_else(|e| panic!("admit: {}", e.message));
        fx.w.drain().unwrap();
        fx.w.journal().get(&op).unwrap().unwrap()
    }

    fn stored(fx: &Fx, v: serde_json::Value) -> StoredPlan {
        let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
        fx.deps.plans.get(&id).unwrap().unwrap()
    }

    /// A plan of a kind that needs no live facts.
    fn plan(fx: &Fx, change: &str) -> Result<StoredPlan, String> {
        create_plan(&fx.deps, &CallerInfo::default(), words(change))
            .map(|v| stored(fx, v))
            .map_err(|e| e.message)
    }

    fn plan_facts(fx: &Fx, change: &str, f: &LiveFacts) -> Result<StoredPlan, String> {
        create_plan_facts(&fx.deps, &CallerInfo::default(), words(change), Some(f))
            .map(|v| stored(fx, v))
            .map_err(|e| e.message)
    }

    fn committed(row: &OpRow) {
        assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    }

    /// An adopted teamspace over workspace `legacy`, and its adopt action.
    fn adopted_ts(fresh: bool) -> (Fx, ActionId) {
        let fx = if fresh {
            fx_fresh_with(kinds)
        } else {
            fx_with(kinds)
        };
        let v = create_plan_live(
            &fx.deps,
            &CallerInfo::default(),
            words("teamspace adopt legacy"),
            Some(&snap(None)),
        )
        .unwrap();
        let sp = stored(&fx, v);
        let row = apply(&fx, &sp, &[]);
        committed(&row);
        (fx, row.action.unwrap())
    }

    /// Adopt the agent tab `legacy` as a seat; returns its adopt action.
    fn adopt_seat(fx: &Fx) -> ActionId {
        let sp = plan_facts(fx, "seat adopt legacy", &facts(snap(None), &[("p1", "s1")])).unwrap();
        let row = apply(fx, &sp, &[("p1", "s1")]);
        committed(&row);
        row.action.unwrap()
    }

    fn view(fx: &Fx) -> CommitView<'_> {
        CommitView {
            store: &*fx.store,
            at: fx.store.head().unwrap(),
        }
    }

    fn seat(fx: &Fx, name: &str) -> SeatRecord {
        layout::all_seats(&view(fx))
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .find(|s| s.name == name)
            .unwrap()
    }

    fn clones(fx: &Fx) -> Vec<CloneRecord> {
        layout::all_clones(&view(fx))
            .unwrap()
            .into_iter()
            .map(|(_, c)| c)
            .collect()
    }

    fn teamspace(fx: &Fx) -> TeamspaceRecord {
        layout::list_teamspaces(&view(fx)).unwrap().remove(0).1
    }

    fn kinds_of(sp: &StoredPlan) -> Vec<&str> {
        sp.plan.effects.iter().map(|e| e.kind.as_str()).collect()
    }

    fn action(fx: &Fx, id: &ActionId) -> ActionRecord {
        layout::list_actions(&view(fx))
            .unwrap()
            .into_iter()
            .map(|(_, a)| a)
            .find(|a| a.id == *id)
            .unwrap()
    }

    #[test]
    fn seat_release_retires_as_released_and_drops_bindings() {
        let (fx, _) = adopted_ts(false);
        adopt_seat(&fx);
        let sp = plan(&fx, "seat release legacy").unwrap();
        assert_eq!(kinds_of(&sp), ["seat.release", "clone.release"]);
        let row = apply(&fx, &sp, &[]);
        committed(&row);
        let s = seat(&fx, "legacy");
        assert_eq!(s.lifecycle, Lifecycle::Retired);
        assert_eq!(
            s.retired.as_ref().unwrap().mechanism,
            RetireMechanism::Released
        );
        assert!(s.runtime.bound.is_none());
        let loc = layout::locate(&view(&fx), &s.id.to_any()).unwrap().unwrap();
        assert!(
            loc.folder.as_str().contains("archive/seats"),
            "{}",
            loc.folder.as_str()
        );
        let cs = clones(&fx);
        assert_eq!(cs.len(), 1);
        let c = &cs[0];
        assert_eq!(c.lifecycle, CloneLifecycle::Retired);
        assert!(c.retired.as_ref().unwrap().released());
        assert!(c.runtime.bound.is_none());
        assert_eq!(c.threads_seat.as_deref(), Some("s1"));
        let a = action(&fx, row.action.as_ref().unwrap());
        assert_eq!(a.kind, ActionKind::Release);
        assert!(a.retired.contains(&s.id.to_any()));
    }

    #[test]
    fn seat_release_refuses_a_graph_created_seat() {
        let (fx, _) = adopted_ts(false);
        commit(&fx, "seat create made --teamspace legacy");
        let e = plan(&fx, "seat release made").unwrap_err();
        assert!(e.contains("use `seat retire`"), "{e}");
        // A graph-added keyed clone on an adopted seat.
        adopt_seat(&fx);
        commit(&fx, "clone add legacy");
        let e = plan(&fx, "seat release legacy").unwrap_err();
        assert!(e.contains("was added by graph"), "{e}");
    }

    #[test]
    fn teamspace_release_releases_its_adopted_seats() {
        let (fx, _) = adopted_ts(false);
        adopt_seat(&fx);
        let sp = plan(&fx, "teamspace release legacy").unwrap();
        assert_eq!(
            kinds_of(&sp),
            ["teamspace.release", "seat.release", "clone.release"]
        );
        let row = apply(&fx, &sp, &[]);
        committed(&row);
        let ts = teamspace(&fx);
        assert_eq!(ts.lifecycle, Lifecycle::Retired);
        assert!(ts.retired.as_ref().unwrap().released());
        assert!(ts.runtime.bound.is_none());
        let s = seat(&fx, "legacy");
        assert!(s.retired.as_ref().unwrap().released());
        assert!(s.runtime.bound.is_none());
        assert!(clones(&fx)[0].retired.as_ref().unwrap().released());
        assert_eq!(
            action(&fx, row.action.as_ref().unwrap()).kind,
            ActionKind::Release
        );
    }

    #[test]
    fn teamspace_release_refuses_with_a_graph_created_seat() {
        let (fx, _) = adopted_ts(false);
        adopt_seat(&fx);
        commit(&fx, "seat create made --teamspace legacy");
        let e = plan(&fx, "teamspace release legacy").unwrap_err();
        assert!(
            e.contains("made") && e.contains("release or retire these first"),
            "{e}"
        );
        let e = plan(&fx, "teamspace release nonesuch").unwrap_err();
        assert!(!e.is_empty());
    }

    #[test]
    fn teamspace_release_refuses_a_graph_created_teamspace() {
        let fx = fx_with(kinds);
        commit(&fx, "teamspace create mine");
        let e = plan(&fx, "teamspace release mine").unwrap_err();
        assert!(e.contains("use `teamspace retire`"), "{e}");
    }

    fn node_manager(fx: &Fx) -> Option<SeatId> {
        layout::read_graph(&view(fx)).unwrap().node_manager_seat
    }

    fn nm_effect(sp: &StoredPlan) -> &PlanEffect {
        sp.plan
            .effects
            .iter()
            .find(|e| e.kind == "graph.node_manager_seat")
            .unwrap_or_else(|| panic!("no node manager effect in {:?}", kinds_of(sp)))
    }

    #[test]
    fn release_of_the_only_live_seat_clears_the_node_manager() {
        let (fx, _) = adopted_ts(true);
        adopt_seat(&fx);
        let nm = node_manager(&fx).expect("first adopted seat is the node manager");
        let sp = plan(&fx, "seat release legacy").unwrap();
        let e = nm_effect(&sp);
        assert_eq!(e.detail["from"], json!(nm));
        assert!(e.detail["to"].is_null(), "{e:?}");
        assert!(
            sp.plan
                .warnings
                .iter()
                .any(|w| w.contains("node manager becomes unassigned")),
            "{:?}",
            sp.plan.warnings
        );
        committed(&apply(&fx, &sp, &[]));
        assert_eq!(node_manager(&fx), None);
        assert_eq!(seat(&fx, "legacy").lifecycle, Lifecycle::Retired);
    }

    #[test]
    fn teamspace_release_of_the_node_managers_teamspace_clears_it() {
        let (fx, _) = adopted_ts(true);
        adopt_seat(&fx);
        let sp = plan(&fx, "teamspace release legacy").unwrap();
        assert!(nm_effect(&sp).detail["to"].is_null());
        committed(&apply(&fx, &sp, &[]));
        assert_eq!(node_manager(&fx), None);
        let ts = teamspace(&fx);
        assert_eq!(ts.lifecycle, Lifecycle::Retired);
        assert!(ts.retired.as_ref().unwrap().released());
    }

    #[test]
    fn undo_of_the_first_adoption_clears_the_node_manager() {
        let (fx, _) = adopted_ts(true);
        let adopt = adopt_seat(&fx);
        let sp = plan(&fx, &format!("undo {adopt}")).unwrap();
        assert!(
            kinds_of(&sp).contains(&"seat.release"),
            "{:?}",
            kinds_of(&sp)
        );
        assert!(nm_effect(&sp).detail["to"].is_null());
        committed(&apply(&fx, &sp, &[]));
        assert_eq!(node_manager(&fx), None);
        assert_eq!(action(&fx, &adopt).undone_by.len(), 1);
        // The graph is back to pristine: the next adopted seat is the node manager again.
        let released = clones(&fx)[0].id.clone();
        let token = crate::model::launch::graph_token(&released.to_any());
        let f = facts(snap(Some(token)), &[("p1", "s1")]);
        committed(&apply(
            &fx,
            &plan_facts(&fx, "seat adopt legacy", &f).unwrap(),
            &[("p1", "s1")],
        ));
        let live: Vec<_> = layout::all_seats(&view(&fx))
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .filter(|s| s.lifecycle != Lifecycle::Retired)
            .collect();
        assert_eq!(live.len(), 1);
        assert_eq!(node_manager(&fx), Some(live[0].id.clone()));
    }

    #[test]
    fn release_of_the_node_manager_with_another_live_seat_is_refused() {
        let (fx, _) = adopted_ts(true);
        let adopt = adopt_seat(&fx);
        let nm = node_manager(&fx);
        commit(&fx, "teamspace create other");
        commit(&fx, "seat create made --teamspace other");
        for change in [
            "seat release legacy".to_owned(),
            "teamspace release legacy".to_owned(),
            format!("undo {adopt}"),
        ] {
            let e = plan(&fx, &change).unwrap_err();
            assert!(
                e.contains("cannot be released") && e.contains("node-manager set"),
                "{change}: {e}"
            );
        }
        assert_eq!(node_manager(&fx), nm);
    }

    #[test]
    fn released_seat_cannot_be_resurrected() {
        let (fx, _) = adopted_ts(false);
        adopt_seat(&fx);
        let row = apply(&fx, &plan(&fx, "seat release legacy").unwrap(), &[]);
        committed(&row);
        let e = plan(&fx, "seat resurrect legacy").unwrap_err();
        assert!(
            e.contains("was released") && e.contains("`seat adopt`"),
            "{e}"
        );
        let row = apply(&fx, &plan(&fx, "teamspace release legacy").unwrap(), &[]);
        committed(&row);
        let e = plan(&fx, "teamspace resurrect legacy").unwrap_err();
        assert!(
            e.contains("was released") && e.contains("`teamspace adopt`"),
            "{e}"
        );
    }

    #[test]
    fn undo_of_a_seat_adoption_is_a_release() {
        let (fx, _) = adopted_ts(false);
        let adopt = adopt_seat(&fx);
        let sp = plan(&fx, &format!("undo {adopt}")).unwrap();
        assert!(
            kinds_of(&sp).contains(&"seat.release"),
            "{:?}",
            kinds_of(&sp)
        );
        assert!(
            !kinds_of(&sp).iter().any(|k| k.starts_with("runtime.")),
            "{:?}",
            kinds_of(&sp)
        );
        committed(&apply(&fx, &sp, &[]));
        let s = seat(&fx, "legacy");
        assert_eq!(
            s.retired.as_ref().unwrap().mechanism,
            RetireMechanism::Released
        );
        assert_eq!(
            clones(&fx)[0].retired.as_ref().unwrap().mechanism,
            RetireMechanism::Released
        );
        assert!(s.runtime.bound.is_none());
        assert_eq!(action(&fx, &adopt).undone_by.len(), 1);
        assert!(listed(&fx).iter().any(|c| c.act == adopt && c.undone));
    }

    #[test]
    fn undo_of_a_teamspace_adoption_releases_it() {
        let (fx, adopt) = adopted_ts(false);
        let sp = plan(&fx, &format!("undo {adopt}")).unwrap();
        assert_eq!(kinds_of(&sp), ["teamspace.release"]);
        committed(&apply(&fx, &sp, &[]));
        let ts = teamspace(&fx);
        assert_eq!(ts.lifecycle, Lifecycle::Retired);
        assert_eq!(
            ts.retired.as_ref().unwrap().mechanism,
            RetireMechanism::Released
        );
        assert!(ts.runtime.bound.is_none());
        assert_eq!(action(&fx, &adopt).undone_by.len(), 1);
        assert!(listed(&fx).iter().any(|c| c.act == adopt && c.undone));
    }

    fn listed(fx: &Fx) -> Vec<crate::undo::candidates::Candidate> {
        crate::undo::candidates::list_candidates(&view(fx), crate::undo::candidates::DEFAULT_LIMIT)
            .unwrap()
    }

    #[test]
    fn released_seat_adoption_is_no_longer_an_undo_candidate() {
        let (fx, ts_adopt) = adopted_ts(false);
        let adopt = adopt_seat(&fx);
        let before = listed(&fx);
        let c = before.iter().find(|c| c.act == adopt).unwrap();
        assert!(!c.undone);
        committed(&apply(&fx, &plan(&fx, "seat release legacy").unwrap(), &[]));
        let after = listed(&fx);
        assert!(after.iter().all(|c| c.act != adopt), "{after:?}");
        assert!(after.iter().any(|c| c.act == ts_adopt && !c.undone));
        assert!(
            after.iter().enumerate().all(|(i, c)| c.index == i + 1),
            "indexes stay dense: {after:?}"
        );
        let e = plan(&fx, &format!("undo {adopt}")).unwrap_err();
        assert!(e.contains("already undone"), "{e}");
        assert!(!e.contains("already retired"), "{e}");
    }

    #[test]
    fn released_teamspace_adoptions_are_no_longer_undo_candidates() {
        let (fx, ts_adopt) = adopted_ts(false);
        let seat_adopt = adopt_seat(&fx);
        committed(&apply(
            &fx,
            &plan(&fx, "teamspace release legacy").unwrap(),
            &[],
        ));
        let after = listed(&fx);
        assert!(
            after
                .iter()
                .all(|c| c.act != ts_adopt && c.act != seat_adopt),
            "{after:?}"
        );
    }

    #[test]
    fn readoption_after_release() {
        let (fx, _) = adopted_ts(false);
        adopt_seat(&fx);
        committed(&apply(&fx, &plan(&fx, "seat release legacy").unwrap(), &[]));
        let released = clones(&fx)[0].id.clone();
        let token = crate::model::launch::graph_token(&released.to_any());
        let f = facts(snap(Some(token)), &[("p1", "s1")]);
        let sp = plan_facts(&fx, "seat adopt legacy", &f).unwrap();
        committed(&apply(&fx, &sp, &[("p1", "s1")]));
        let live: Vec<_> = clones(&fx)
            .into_iter()
            .filter(|c| c.lifecycle == CloneLifecycle::Active)
            .collect();
        assert_eq!(live.len(), 1);
        assert_ne!(live[0].id, released);
    }

    #[test]
    fn retiring_adopted_seat_or_teamspace_warns_to_use_release() {
        let (fx, _) = adopted_ts(true);
        // Add a second live seat so `legacy` isn't blocked as the node manager when retiring.
        committed(&apply(
            &fx,
            &plan(&fx, "teamspace create other").unwrap(),
            &[],
        ));
        committed(&apply(
            &fx,
            &plan(&fx, "seat create keeper --teamspace other").unwrap(),
            &[],
        ));
        adopt_seat(&fx);
        let sp = plan(&fx, "seat retire legacy").unwrap();
        assert!(
            sp.plan
                .warnings
                .iter()
                .any(|w| w.contains("plan seat release legacy") && w.contains("CLOSES")),
            "expected release warning on adopted seat retire: {:?}",
            sp.plan.warnings
        );
        let tp = plan(&fx, "teamspace retire legacy").unwrap();
        assert!(
            tp.plan
                .warnings
                .iter()
                .any(|w| w.contains("plan teamspace release legacy") && w.contains("CLOSES")),
            "expected release warning on adopted teamspace retire: {:?}",
            tp.plan.warnings
        );
        // Graph-created seat gets no adoption release warning.
        let created_ts = plan(&fx, "teamspace retire other");
        assert!(created_ts.is_err(), "keeper is node manager");
    }
}
