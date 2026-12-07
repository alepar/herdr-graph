//! Shared planning and mutation helpers for organizational kinds.
use super::grammar::{self, Scope};
use super::kind::PlanError;
use super::managers::reparent::{REPARENT_FALLBACK_KEY, REPARENTED_KEY, Rewrite, reparent_cached};
use super::types::{PlanEffect, effect_kind};
use crate::model::action::{ActionKind, ActionRecord, AffectedObject};
use crate::model::application::ApplicationRecord;
use crate::model::change::{ReliedOn, Version};
use crate::model::clone::CloneRecord;
use crate::model::common::{
    Availability, CloneLifecycle, Lifecycle, RetireMechanism, Retirement, Runtime,
};
use crate::model::effective::EffectiveSeatConfig;
use crate::model::harness::Harness;
use crate::model::manager::{PointerEdit, Pointers};
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{
    ActionId, AnyId, AppId, CloneId, MemberId, OpId, SCHEMA_VERSION, SeatId, TeamspaceId,
};
use crate::ports::store::{ObjectLocation, RepoPath};
use crate::store::layout;
use crate::store::record::read_toml;
use crate::store::slug::unique_slug;
use crate::store::tree::TreeRead;
use crate::writer::{MutationCx, MutationError, Reject};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::collections::BTreeSet;

pub(crate) fn parse_args<T: DeserializeOwned>(v: &serde_json::Value) -> Result<T, PlanError> {
    serde_json::from_value(v.clone())
        .map_err(|e| PlanError::Invalid(format!("malformed arguments: {e}")))
}

pub(crate) fn reject(reason: &str, explanation: String) -> MutationError {
    MutationError::Reject(Reject {
        reason: reason.into(),
        explanation,
        current_revs: vec![],
    })
}

/// A state mismatch seen while applying: the op is rejected, not retried.
pub(crate) fn mm(e: PlanError) -> MutationError {
    match e {
        PlanError::Store(s) => MutationError::Store(s),
        other => reject("invalid_request", other.to_string()),
    }
}

pub(crate) fn rev_of(id: impl Into<AnyId>, rev: u64) -> ReliedOn {
    ReliedOn {
        object: id.into(),
        version: Version::Rev(rev),
    }
}

pub(crate) fn lc_value(name: &str) -> toml::Value {
    let mut t = toml::Table::new();
    t.insert("lifecycle".into(), toml::Value::String(name.into()));
    toml::Value::Table(t)
}

pub(crate) fn absent() -> Runtime {
    Runtime {
        availability: Availability::Absent,
        bound: None,
        observed_at: None,
    }
}

/// The restore commit for one clone being brought back (resurrection, undo, seat reactivation): the old pane's
/// occupant and runtime are gone with the closed pane, and a seated clone gets the Restore intent of `op`
/// (succession pre-D2, un-retire post-D2) so the Retired arm does not retire it. A seatless clone gets no intent
/// and is started by the ordinary start rule.
pub(crate) fn restore_commit(c: &mut CloneRecord, op: &OpId) {
    c.occupant = None;
    c.runtime = absent();
    crate::threads::assignment::write_restore_intent(c, op);
}

pub(crate) fn basename(p: &RepoPath) -> &str {
    p.as_str().rsplit('/').next().unwrap_or_default()
}

pub(crate) fn mechanism(cx: &MutationCx<'_>) -> RetireMechanism {
    if cx.request.requester.human {
        RetireMechanism::UserCli
    } else {
        RetireMechanism::AgentRequest
    }
}

/// Seat edits made by an active-seat op carry the op as the seat's last attributed op.
pub(crate) fn attribute(cx: &MutationCx<'_>, seat: &mut SeatRecord) {
    if seat.lifecycle == Lifecycle::Active {
        seat.activation.last_op = Some(cx.op.clone());
    }
}

pub(crate) fn push_toml_str(t: &mut toml::Table, k: &str, v: &str) {
    t.insert(k.into(), toml::Value::String(v.into()));
}

#[derive(Clone)]
pub(crate) struct TsInfo {
    pub(crate) loc: ObjectLocation,
    pub(crate) rec: TeamspaceRecord,
}

pub(crate) fn read_ts(tree: &dyn TreeRead, id: &TeamspaceId) -> Result<TsInfo, PlanError> {
    let loc = layout::locate(tree, &id.to_any())?
        .ok_or_else(|| PlanError::Invalid(format!("no teamspace {id}")))?;
    let rec = read_toml::<TeamspaceRecord>(tree, &loc.record_path)?
        .ok_or_else(|| PlanError::Invalid(format!("no teamspace {id}")))?;
    Ok(TsInfo { loc, rec })
}

pub(crate) struct SeatFacts {
    pub(crate) loc: ObjectLocation,
    pub(crate) rec: SeatRecord,
    pub(crate) ts: TsInfo,
    pub(crate) clones: Vec<(ObjectLocation, CloneRecord)>,
}

impl SeatFacts {
    pub(crate) fn active_clones(&self) -> impl Iterator<Item = &(ObjectLocation, CloneRecord)> {
        self.clones
            .iter()
            .filter(|(_, c)| c.lifecycle == CloneLifecycle::Active)
    }
}

pub(crate) fn read_seat(tree: &dyn TreeRead, id: &SeatId) -> Result<SeatFacts, PlanError> {
    let loc = layout::locate(tree, &id.to_any())?
        .ok_or_else(|| PlanError::Invalid(format!("no seat {id}")))?;
    let rec = read_toml::<SeatRecord>(tree, &loc.record_path)?
        .ok_or_else(|| PlanError::Invalid(format!("no seat {id}")))?;
    let ts = read_ts(tree, &rec.teamspace)?;
    let clones = layout::list_clones(tree, &loc.folder)?;
    Ok(SeatFacts {
        loc,
        rec,
        ts,
        clones,
    })
}

pub(crate) fn live_seat(tree: &dyn TreeRead, seat_ref: &str) -> Result<SeatFacts, PlanError> {
    let id = grammar::resolve_seat(tree, seat_ref, Scope::Live)?;
    let f = read_seat(tree, &id)?;
    if f.rec.lifecycle == Lifecycle::Retired {
        return Err(PlanError::Invalid(format!(
            "seat {} is retired; use `seat resurrect`",
            f.rec.id
        )));
    }
    Ok(f)
}

pub(crate) fn seat_slug_for(
    tree: &dyn TreeRead,
    ts_dir: &RepoPath,
    name: &str,
    id: &SeatId,
    own: Option<&str>,
) -> Result<String, PlanError> {
    let parent = ts_dir.join("seats")?;
    let mut taken = layout::taken_slugs(tree, &parent)?;
    if let Some(own) = own {
        taken.remove(own);
    }
    Ok(unique_slug(name, id.suffix6(), &taken))
}

pub(crate) fn clone_slug_for(
    tree: &dyn TreeRead,
    seat_dir: &RepoPath,
    name: &str,
    id: &CloneId,
) -> Result<String, PlanError> {
    let taken = layout::taken_slugs(tree, &seat_dir.join("clones")?)?;
    Ok(unique_slug(name, id.suffix6(), &taken))
}

pub(crate) fn ensure_ts_live(ts: &TsInfo) -> Result<(), PlanError> {
    if ts.rec.lifecycle == Lifecycle::Retired {
        return Err(PlanError::Invalid(format!(
            "teamspace {} is retired; resurrect it first",
            ts.rec.id
        )));
    }
    Ok(())
}

/// Resolve a live Herdr workspace or tab by exact id, else unique label.
pub(crate) fn resolve_by_id_or_label<'a, T: Copy>(
    items: &[T],
    what: &str,
    target: &str,
    id_of: impl Fn(T) -> &'a str,
    label_of: impl Fn(T) -> &'a str,
    ctx_of: impl Fn(T) -> &'a str,
) -> Result<T, PlanError> {
    let by_id: Vec<T> = items
        .iter()
        .copied()
        .filter(|x| id_of(*x) == target)
        .collect();
    let found = if by_id.is_empty() {
        items
            .iter()
            .copied()
            .filter(|x| label_of(*x) == target)
            .collect()
    } else {
        by_id
    };
    match found.as_slice() {
        [] => Err(PlanError::Invalid(format!("no {what} {target:?}"))),
        [one] => Ok(*one),
        many => {
            let list = many
                .iter()
                .map(|x| format!("{} ({})", id_of(*x), ctx_of(*x)))
                .collect::<Vec<_>>()
                .join(", ");
            Err(PlanError::Invalid(format!(
                "{what} {target:?} is ambiguous: {list}; use the id"
            )))
        }
    }
}

/// open_pane (+ start_agent unless shell) for one clone of an active seat.
pub(crate) fn open_clone_effects(
    clone: &CloneId,
    seat: &SeatId,
    cfg: &EffectiveSeatConfig,
) -> Vec<PlanEffect> {
    let mut v = vec![PlanEffect::new(
        "runtime.open_pane",
        clone.clone(),
        json!({ "seat": seat }),
    )];
    if cfg.harness != Harness::Shell {
        v.push(PlanEffect::new(
            "runtime.start_agent",
            clone.clone(),
            json!({ "harness": cfg.harness, "model": cfg.model, "args": cfg.args }),
        ));
    }
    v
}

/// `clone.add` (when `new_clone` is given), induced `teamspace.activate` (when `activate_ts`),
/// `runtime.open_tab`, and `open_clone_effects` for every active/new clone of a seat becoming Active.
pub(crate) fn activation_effects(
    seat: &SeatRecord,
    ts: &TeamspaceRecord,
    cfg: &EffectiveSeatConfig,
    active_clones: &[CloneId],
    new_clone: Option<(&CloneId, Option<&str>)>,
    activate_ts: bool,
) -> Vec<PlanEffect> {
    let mut effects = Vec::new();
    if let Some((id, path)) = new_clone {
        let mut detail = json!({ "seat": seat.id, "name": seat.name });
        if let Some(path) = path {
            detail["path"] = json!(path);
        }
        effects.push(PlanEffect::new("clone.add", id.clone(), detail));
    }
    if activate_ts {
        effects.push(
            PlanEffect::new(
                effect_kind::TEAMSPACE_ACTIVATE,
                ts.id.clone(),
                json!({ "name": ts.name }),
            )
            .induced(),
        );
    }
    effects.push(PlanEffect::new(
        "runtime.open_tab",
        seat.id.clone(),
        json!({ "name": seat.name }),
    ));
    for cid in active_clones {
        effects.extend(open_clone_effects(cid, &seat.id, cfg));
    }
    if let Some((id, _)) = new_clone {
        effects.extend(open_clone_effects(id, &seat.id, cfg));
    }
    effects
}

pub(crate) fn new_clone_record(seat: &SeatId, name: &str, id: CloneId) -> CloneRecord {
    CloneRecord {
        schema: SCHEMA_VERSION,
        id,
        rev: 0,
        seat: seat.clone(),
        name: name.to_owned(),
        name_history: vec![],
        lifecycle: CloneLifecycle::Active,
        retired: None,
        runtime: absent(),
        occupant: None,
        sessions: vec![],
        opt_outs: vec![],
        invitations: vec![],
        reload_required: false,
        threads_seat: None,
        threads_seat_history: vec![],
        seat_intent: None,
        seat_fact: None,
        key_reservation: None,
        keyless: false,
    }
}

/// Application exclusions a seat retirement adds (decision 8): live applications that map this seat's member.
pub(crate) fn app_exclusions(
    tree: &dyn TreeRead,
    seat: &SeatRecord,
) -> Result<Vec<(ObjectLocation, ApplicationRecord, MemberId)>, PlanError> {
    let Some(r) = &seat.template_ref else {
        return Ok(vec![]);
    };
    let mut out = Vec::new();
    for app in &seat.applications {
        let Some(loc) = layout::locate(tree, &app.to_any())? else {
            continue;
        };
        let Some(rec) = read_toml::<ApplicationRecord>(tree, &loc.record_path)? else {
            continue;
        };
        if rec.lifecycle == crate::model::common::AppLifecycle::Active
            && !rec.exclusions.contains(&r.member)
        {
            out.push((loc, rec, r.member.clone()));
        }
    }
    Ok(out)
}

/// Accumulator for one retire/resurrect action record.
#[derive(Default)]
pub(crate) struct Acc {
    pub(crate) retired: Vec<AnyId>,
    pub(crate) already: Vec<AnyId>,
    pub(crate) affected: Vec<AffectedObject>,
    /// Application exclusions this retirement added, `(seat, application, member)`; recorded in the
    /// action's compensation so resurrect/undo removes exactly these.
    pub(crate) exclusions_added: Vec<(SeatId, AppId, MemberId)>,
    /// Manager pointers `do_retire_seat` rewrote (plan::managers::reparent); recorded in the compensation.
    pub(crate) reparented: Vec<Rewrite>,
    /// Every seat this mutation retires (routes that retire several seats fill it before their loop); reparent
    /// skips them all (spec §4.11).
    pub(crate) retiring: BTreeSet<SeatId>,
    /// Observed cascades: an integrity error computing the reparent target falls back instead of failing.
    pub(crate) lenient_reparent: bool,
    /// Fallback notes from lenient reparenting.
    pub(crate) notes: Vec<String>,
    /// Cached `Pointers` across multi-seat retirements so `Pointers::load` runs once per action.
    pub(crate) pointers: Option<Pointers>,
}

impl Acc {
    pub(crate) fn changed(&mut self, id: AnyId, before: &str, after: &str) {
        self.affected.push(AffectedObject {
            object: id,
            before: Some(lc_value(before)),
            after: Some(lc_value(after)),
        });
    }
}

pub(crate) fn write_action(
    cx: &mut MutationCx<'_>,
    act: &ActionId,
    kind: ActionKind,
    acc: Acc,
    mut compensation: toml::Table,
) -> Result<(), MutationError> {
    if !acc.exclusions_added.is_empty() && !compensation.contains_key("exclusions_added") {
        let rows = acc
            .exclusions_added
            .iter()
            .map(|(seat, app, member)| {
                let mut t = toml::Table::new();
                push_toml_str(&mut t, "seat", &seat.to_string());
                push_toml_str(&mut t, "application", &app.to_string());
                push_toml_str(&mut t, "member", &member.to_string());
                toml::Value::Table(t)
            })
            .collect();
        compensation.insert("exclusions_added".into(), toml::Value::Array(rows));
    }
    if !acc.reparented.is_empty() && !compensation.contains_key(REPARENTED_KEY) {
        let rows = acc.reparented.iter().map(Rewrite::to_toml).collect();
        compensation.insert(REPARENTED_KEY.into(), toml::Value::Array(rows));
    }
    if !acc.notes.is_empty() && !compensation.contains_key(REPARENT_FALLBACK_KEY) {
        let rows = acc.notes.iter().cloned().map(toml::Value::String).collect();
        compensation.insert(REPARENT_FALLBACK_KEY.into(), toml::Value::Array(rows));
    }
    let mut rec = ActionRecord {
        schema: SCHEMA_VERSION,
        id: act.clone(),
        rev: 0,
        kind,
        at: cx.now,
        ops: vec![cx.op.clone()],
        affected: acc.affected,
        retired: acc.retired,
        already_retired: acc.already,
        compensation,
        undoes: None,
        undone_by: vec![],
    };
    cx.tree
        .put_record(layout::action_record(cx.now, act), &mut rec)?;
    Ok(())
}

/// Ids retired by `action` (its record's `retired` list); when the record is missing, an empty set.
pub(crate) fn retired_by(
    tree: &dyn TreeRead,
    action: Option<&ActionId>,
) -> Result<Option<BTreeSet<AnyId>>, PlanError> {
    let Some(action) = action else {
        return Ok(None);
    };
    let Some(loc) = layout::locate(tree, &action.to_any())? else {
        return Ok(None);
    };
    Ok(read_toml::<ActionRecord>(tree, &loc.record_path)?.map(|a| a.retired.into_iter().collect()))
}

pub(crate) fn retired_with(
    set: &Option<BTreeSet<AnyId>>,
    action: Option<&ActionId>,
    id: &AnyId,
    own: Option<&Retirement>,
) -> bool {
    match set {
        Some(s) => s.contains(id),
        None => action.is_some() && own.and_then(|r| r.action.as_ref()) == action,
    }
}

/// True iff `c` is a non-tombstone retired clone that was retired together with `action`/`set`.
pub(crate) fn is_revivable_clone(
    c: &CloneRecord,
    set: &Option<BTreeSet<AnyId>>,
    action: Option<&ActionId>,
) -> bool {
    c.lifecycle == CloneLifecycle::Retired
        && !c.is_tombstone()
        && retired_with(set, action, &c.id.to_any(), c.retired.as_ref())
}

/// Iterate non-tombstone clones in `clones` that were retired together with `action`/`set`.
pub(crate) fn revivable_clones<'a>(
    clones: &'a [(ObjectLocation, CloneRecord)],
    set: &'a Option<BTreeSet<AnyId>>,
    action: Option<&'a ActionId>,
) -> impl Iterator<Item = &'a (ObjectLocation, CloneRecord)> {
    clones
        .iter()
        .filter(move |(_, c)| is_revivable_clone(c, set, action))
}

/// Retire `seat` and its active clones in the overlay; archive its folder. Appends to `acc`.
pub(crate) fn do_retire_seat(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    act: &ActionId,
    mech: RetireMechanism,
    acc: &mut Acc,
    exclusions: bool,
) -> Result<(), MutationError> {
    let f = read_seat(&cx.tree, seat).map_err(mm)?;
    if f.rec.lifecycle == Lifecycle::Retired {
        acc.already.push(f.rec.id.to_any());
        return Ok(());
    }
    let (rewrites, note) = reparent_cached(
        &mut cx.tree,
        seat,
        &acc.retiring,
        acc.lenient_reparent,
        &mut acc.pointers,
    )?;
    acc.reparented.extend(rewrites);
    acc.notes.extend(note);
    let retirement = |cx: &MutationCx<'_>| Retirement {
        op: cx.op.clone(),
        action: Some(act.clone()),
        at: cx.now,
        mechanism: mech,
    };
    for (loc, c) in &f.clones {
        if c.lifecycle == CloneLifecycle::Retired {
            acc.already.push(c.id.to_any());
            continue;
        }
        let mut c = c.clone();
        c.lifecycle = CloneLifecycle::Retired;
        crate::threads::assignment::clear_restore_on_retire(&mut c);
        c.retired = Some(retirement(cx));
        if mech == RetireMechanism::Released {
            c.runtime = absent();
        }
        cx.tree.put_record(loc.record_path.clone(), &mut c)?;
        acc.retired.push(c.id.to_any());
        acc.changed(c.id.to_any(), "active", "retired");
    }
    let before = match f.rec.lifecycle {
        Lifecycle::Active => "active",
        _ => "dormant",
    };
    let mut rec = f.rec.clone();
    rec.lifecycle = Lifecycle::Retired;
    rec.retired = Some(retirement(cx));
    if mech == RetireMechanism::Released {
        rec.runtime = absent();
    }
    rec.activation.last_op = Some(cx.op.clone());
    cx.tree.put_record(f.loc.record_path.clone(), &mut rec)?;
    if let Some(p) = &mut acc.pointers {
        p.apply(&PointerEdit::Retire(rec.id.clone()));
    }
    acc.retired.push(rec.id.to_any());
    acc.changed(rec.id.to_any(), before, "retired");
    let archive = layout::archived_seat_dir(&f.ts.loc.folder, basename(&f.loc.folder), &rec.id);
    cx.tree.move_dir(&f.loc.folder, &archive)?;
    if exclusions {
        for (loc, mut app, member) in app_exclusions(&cx.tree, &f.rec).map_err(mm)? {
            app.exclusions.push(member.clone());
            cx.tree.put_record(loc.record_path, &mut app)?;
            acc.exclusions_added
                .push((f.rec.id.clone(), app.id.clone(), member));
        }
    }
    Ok(())
}

/// Retire `seats` then retire and archive `ts` in the overlay.
pub(crate) fn do_retire_teamspace(
    cx: &mut MutationCx<'_>,
    ts: &TsInfo,
    seats: &[SeatId],
    act: &ActionId,
    mech: RetireMechanism,
    acc: &mut Acc,
) -> Result<(), MutationError> {
    for seat in seats {
        do_retire_seat(cx, seat, act, mech, acc, false)?;
    }
    // Re-read: retiring the seats may have reparented this teamspace's own default_manager.
    let mut rec = read_ts(&cx.tree, &ts.rec.id).map_err(mm)?.rec;
    let before = if rec.lifecycle == Lifecycle::Active {
        "active"
    } else {
        "dormant"
    };
    rec.lifecycle = Lifecycle::Retired;
    rec.retired = Some(Retirement {
        op: cx.op.clone(),
        action: Some(act.clone()),
        at: cx.now,
        mechanism: mech,
    });
    if mech == RetireMechanism::Released {
        rec.runtime = absent();
    }
    cx.tree.put_record(ts.loc.record_path.clone(), &mut rec)?;
    acc.retired.insert(0, ts.rec.id.to_any());
    acc.changed(ts.rec.id.to_any(), before, "retired");
    cx.tree.move_dir(
        &ts.loc.folder,
        &layout::archived_teamspace_dir(basename(&ts.loc.folder), &ts.rec.id),
    )?;
    Ok(())
}

/// Remove the application exclusions `seat`'s retirement `action` recorded, and only those.
fn remove_recorded_exclusions(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    action: Option<&ActionId>,
) -> Result<(), MutationError> {
    let Some(action) = action else { return Ok(()) };
    let Some(loc) = layout::locate(&cx.tree, &action.to_any())? else {
        return Ok(());
    };
    let Some(rec) = read_toml::<ActionRecord>(&cx.tree, &loc.record_path)? else {
        return Ok(());
    };
    let rows = rec
        .compensation
        .get("exclusions_added")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    for e in &rows {
        let s = |k: &str| e.get(k).and_then(|v| v.as_str());
        if s("seat") != Some(seat.to_string().as_str()) {
            continue;
        }
        let (Some(app), Some(member)) = (s("application"), s("member")) else {
            continue;
        };
        let (Ok(app), Ok(member)) = (AppId::parse(app), MemberId::parse(member)) else {
            continue;
        };
        let Some(aloc) = layout::locate(&cx.tree, &app.to_any())? else {
            continue;
        };
        let Some(mut arec) = read_toml::<ApplicationRecord>(&cx.tree, &aloc.record_path)? else {
            continue;
        };
        let before = arec.exclusions.len();
        arec.exclusions.retain(|m| *m != member);
        if arec.exclusions.len() != before {
            cx.tree.put_record(aloc.record_path, &mut arec)?;
        }
    }
    Ok(())
}

/// Resurrect a retired teamspace (`Active` or `Dormant`), moving its folder back to a live path.
pub(crate) fn do_resurrect_teamspace(
    cx: &mut MutationCx<'_>,
    ts: &TsInfo,
    active: bool,
    acc: &mut Acc,
) -> Result<(), MutationError> {
    let mut rec = ts.rec.clone();
    rec.lifecycle = if active {
        Lifecycle::Active
    } else {
        Lifecycle::Dormant
    };
    rec.retired = None;
    rec.runtime = absent();
    cx.tree.put_record(ts.loc.record_path.clone(), &mut rec)?;
    acc.changed(
        ts.rec.id.to_any(),
        "retired",
        if active { "active" } else { "dormant" },
    );
    let taken = layout::taken_slugs(&cx.tree, &layout::teamspaces_root())?;
    let live = layout::teamspace_dir(&unique_slug(&rec.name, ts.rec.id.suffix6(), &taken));
    cx.tree.move_dir(&ts.loc.folder, &live)?;
    Ok(())
}

/// Resurrect a retired seat (and its revivable clones), moving its folder back to a live path.
/// Returns whether any clone was resurrected.
pub(crate) fn do_resurrect_seat(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    active: bool,
    set: &Option<BTreeSet<AnyId>>,
    acc: &mut Acc,
) -> Result<bool, MutationError> {
    let f = read_seat(&cx.tree, seat).map_err(mm)?;
    let action = f.rec.retired.as_ref().and_then(|r| r.action.clone());
    remove_recorded_exclusions(cx, seat, action.as_ref())?;
    let mut revived_any = false;
    for (loc, c) in revivable_clones(&f.clones, set, action.as_ref()) {
        let mut c = c.clone();
        c.lifecycle = CloneLifecycle::Active;
        c.retired = None;
        restore_commit(&mut c, &cx.op);
        cx.tree.put_record(loc.record_path.clone(), &mut c)?;
        acc.changed(c.id.to_any(), "retired", "active");
        revived_any = true;
    }
    let mut rec = f.rec.clone();
    rec.lifecycle = if active {
        Lifecycle::Active
    } else {
        Lifecycle::Dormant
    };
    rec.retired = None;
    rec.runtime = absent();
    if active {
        rec.activation.last_op = Some(cx.op.clone());
    }
    cx.tree.put_record(f.loc.record_path.clone(), &mut rec)?;
    acc.changed(
        rec.id.to_any(),
        "retired",
        if active { "active" } else { "dormant" },
    );
    let slug = seat_slug_for(&cx.tree, &f.ts.loc.folder, &rec.name, &rec.id, None).map_err(mm)?;
    let live = layout::seat_dir(&f.ts.loc.folder, &slug);
    cx.tree.move_dir(&f.loc.folder, &live)?;
    Ok(revived_any)
}

/// Post-resurrection activation choreography for a seat brought back Active: ensure its dormant
/// teamspace becomes Active and, when `new_clone` is provided, create that reserved fresh clone.
pub(crate) fn activate_resurrected_seat(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    new_clone: Option<CloneId>,
) -> Result<(), MutationError> {
    let f = read_seat(&cx.tree, seat).map_err(mm)?;
    if f.ts.rec.lifecycle == Lifecycle::Dormant {
        let mut t = f.ts.rec.clone();
        t.lifecycle = Lifecycle::Active;
        cx.tree.put_record(f.ts.loc.record_path.clone(), &mut t)?;
    }
    if let Some(cid) = new_clone {
        let slug = clone_slug_for(&cx.tree, &f.loc.folder, &f.rec.name, &cid).map_err(mm)?;
        let mut clone = new_clone_record(seat, &f.rec.name, cid);
        cx.tree.put_record(
            layout::clone_record(&layout::clone_dir(&f.loc.folder, &slug)),
            &mut clone,
        )?;
    }
    Ok(())
}
