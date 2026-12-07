//! Pure preview computation for undo (spec §6): what an undo restores, which template
//! fields it patches back, and why it cannot run. `UndoKind::plan` assembles these; `UndoKind::mutate`
//! recomputes the same facts against the writer's overlay.
use crate::model::action::{ActionKind, ActionRecord};
use crate::model::application::ApplicationRecord;
use crate::model::b64::{b64_decode, b64_encode};
use crate::model::change::ReliedOn;
use crate::model::clone::CloneRecord;
use crate::model::common::{AppLifecycle, CloneLifecycle, Lifecycle, Retirement};
use crate::model::manager::Pointers;
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{AnyId, AppId, CloneId, IdKind, SeatId, TeamspaceId, TemplateId, Timestamp};
use crate::plan::helpers::{activation_effects, open_clone_effects, read_seat, read_ts, rev_of};
use crate::plan::kind::{PlanBody, PlanCx, PlanError};
use crate::plan::managers::first_seat;
use crate::plan::managers::reparent::{REPARENTED_KEY, Rewrite};
use crate::plan::managers::{default_manager_effect, seat_manager_effect};
use crate::plan::types::{PlanEffect, Reserved, effect_kind};
use crate::ports::threads::{KEYLESS_OBLIGATIONS_SETTLE_AFTER, KEYLESS_REVERSIBLE_FOR};
use crate::store::instruction_source::{
    self as source, InstructionError, InstructionFile, InstructionTarget, ScopeKind,
};
use crate::store::layout;
use crate::store::record::read_toml;
use crate::store::tree::TreeRead;
use crate::templates::document::{DocumentMember, FieldChange, TemplateDocument};
use crate::templates::structure::read_record_by_id;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};

pub const CLOSES_PANE_WARNING: &str =
    "this undo closes your pane; the op id is printed before it closes";

fn invalid(m: impl Into<String>) -> PlanError {
    PlanError::Invalid(m.into())
}

/// The lifecycle `id` had before `act` ran (`affected.before.lifecycle`).
pub fn before_state(act: &ActionRecord, id: &AnyId) -> Option<String> {
    act.affected
        .iter()
        .find(|a| &a.object == id)
        .and_then(|a| a.before.as_ref())
        .and_then(|b| b.get("lifecycle"))
        .and_then(|l| l.as_str())
        .map(str::to_owned)
}

fn retired_by_act(r: &Option<Retirement>, act: &ActionRecord) -> bool {
    r.as_ref().and_then(|x| x.action.as_ref()) == Some(&act.id)
}

pub(crate) fn read_clone(
    tree: &dyn TreeRead,
    id: &CloneId,
) -> Result<Option<CloneRecord>, PlanError> {
    let Some(loc) = layout::locate(tree, &id.to_any())? else {
        return Ok(None);
    };
    Ok(read_toml::<CloneRecord>(tree, &loc.record_path)?)
}

pub(crate) fn read_application(
    tree: &dyn TreeRead,
    id: &AppId,
) -> Result<Option<ApplicationRecord>, PlanError> {
    let Some(loc) = layout::locate(tree, &id.to_any())? else {
        return Ok(None);
    };
    Ok(read_toml::<ApplicationRecord>(tree, &loc.record_path)?)
}

// ---------------------------------------------------------------------------------------------
// closure cascades, retirements, application retirements: resurrect exactly what the action retired
// ---------------------------------------------------------------------------------------------

/// What an undo of a retiring action brings back: exactly the ids in the action's `retired` that are still
/// retired by that action (never `already_retired`, never objects another action retired since).
#[derive(Debug, Default)]
pub struct Restore {
    /// `(teamspace, active)`: teamspaces come back in the lifecycle they had before.
    pub teamspaces: Vec<(TeamspaceId, bool)>,
    /// `(seat, active)`: a seat that was dormant before stays dormant.
    pub seats: Vec<(SeatId, bool)>,
    /// Every clone coming back (through its seat or on its own).
    pub clones: Vec<CloneId>,
    /// Clones coming back on their own (without their owning seat in `seats`).
    pub standalone_clones: Vec<CloneId>,
    pub app: Option<AppId>,
    /// `retired` ids this undo restores, for the seat-resurrection helper.
    pub set: BTreeSet<AnyId>,
    /// Active seats with no clone to bring back get one new clone `(seat, clone)`.
    pub new_clones: Vec<(SeatId, CloneId)>,
    pub warnings: Vec<String>,
    pub repair: Option<String>,
    /// The first-seat assignment (spec §4.8) when the graph has no live seat and no node manager: the first
    /// restored seat comes back Active and becomes the node manager. Decided at plan time only.
    pub assignment: Option<(PlanEffect, ReliedOn)>,
}

/// `listed` is the confirmed plan's effects at apply time: the first-seat decision is read from them (never
/// re-decided); at plan time it is `None` and `first_seat::assignment` decides.
pub fn compute_restore(
    tree: &dyn TreeRead,
    act: &ActionRecord,
    reserved: &mut Reserved,
    listed: Option<&[PlanEffect]>,
) -> Result<Restore, PlanError> {
    let mut r = Restore::default();
    let mut standalone: Vec<CloneId> = Vec::new();
    let has_clones = act.retired.iter().any(|id| id.kind() == IdKind::Clone);
    let has_seats = act.retired.iter().any(|id| id.kind() == IdKind::Seat);
    let has_ts = act.retired.iter().any(|id| id.kind() == IdKind::Teamspace);

    let mut clones_by_id: HashMap<CloneId, CloneRecord> = HashMap::new();
    let mut clones_by_seat: HashMap<SeatId, Vec<CloneRecord>> = HashMap::new();
    if has_clones || has_seats {
        for (_, c) in layout::all_clones(tree)? {
            clones_by_seat
                .entry(c.seat.clone())
                .or_default()
                .push(c.clone());
            clones_by_id.insert(c.id.clone(), c);
        }
    }
    let seats_by_id: HashMap<SeatId, SeatRecord> = if has_seats || has_clones {
        layout::all_seats(tree)?
            .into_iter()
            .map(|(_, s)| (s.id.clone(), s))
            .collect()
    } else {
        HashMap::new()
    };
    let ts_by_id: HashMap<TeamspaceId, TeamspaceRecord> = if has_ts || has_seats || has_clones {
        layout::list_teamspaces(tree)?
            .into_iter()
            .map(|(_, t)| (t.id.clone(), t))
            .collect()
    } else {
        HashMap::new()
    };

    // A purged clone's undo window has ended: refuse rather than restore the rest around it.
    for id in act.retired.iter().filter(|id| id.kind() == IdKind::Clone) {
        let c = CloneId::parse(id.as_str()).map_err(|e| invalid(e.to_string()))?;
        if clones_by_id.get(&c).is_none_or(|rec| rec.is_tombstone()) {
            return Err(invalid(format!(
                "clone {c} was purged; its undo window has ended"
            )));
        }
    }
    for id in &act.retired {
        match id.kind() {
            IdKind::Teamspace => {
                let ts_id = TeamspaceId::parse(id.as_str()).map_err(|e| invalid(e.to_string()))?;
                match ts_by_id.get(&ts_id) {
                    Some(rec)
                        if rec.lifecycle == Lifecycle::Retired
                            && retired_by_act(&rec.retired, act) =>
                    {
                        r.teamspaces
                            .push((ts_id, before_state(act, id).as_deref() == Some("active")));
                        r.set.insert(id.clone());
                    }
                    _ => r.warnings.push(format!(
                        "teamspace {id} is no longer retired by this action; left alone"
                    )),
                }
            }
            IdKind::Seat => {
                let seat_id = SeatId::parse(id.as_str()).map_err(|e| invalid(e.to_string()))?;
                let Some(rec) = seats_by_id.get(&seat_id) else {
                    r.warnings
                        .push(format!("seat {id} no longer exists; left alone"));
                    continue;
                };
                if rec.lifecycle != Lifecycle::Retired || !retired_by_act(&rec.retired, act) {
                    r.warnings.push(format!(
                        "seat {id} is no longer retired by this action; left alone"
                    ));
                    continue;
                }
                r.seats.push((
                    seat_id.clone(),
                    before_state(act, id).as_deref() == Some("active"),
                ));
                r.set.insert(id.clone());
                if let Some(cs) = clones_by_seat.get(&seat_id) {
                    for c in cs {
                        if c.lifecycle == CloneLifecycle::Retired
                            && retired_by_act(&c.retired, act)
                            && act.retired.contains(&c.id.to_any())
                        {
                            r.clones.push(c.id.clone());
                            r.set.insert(c.id.to_any());
                        }
                    }
                }
            }
            IdKind::Clone => {
                if let Ok(c) = CloneId::parse(id.as_str()) {
                    standalone.push(c);
                }
            }
            IdKind::Application => {
                let app_id = AppId::parse(id.as_str()).map_err(|e| invalid(e.to_string()))?;
                match read_application(tree, &app_id)? {
                    Some(a)
                        if a.lifecycle == AppLifecycle::Retired
                            && retired_by_act(&a.retired, act) =>
                    {
                        r.app = Some(app_id);
                        r.set.insert(id.clone());
                    }
                    _ => r.warnings.push(format!(
                        "application {id} is no longer retired by this action; left alone"
                    )),
                }
            }
            _ => {}
        }
    }
    for c in standalone {
        if r.clones.contains(&c) {
            continue;
        }
        let Some(rec) = clones_by_id.get(&c) else {
            r.warnings
                .push(format!("clone {c} no longer exists; left alone"));
            continue;
        };
        if rec.lifecycle != CloneLifecycle::Retired || !retired_by_act(&rec.retired, act) {
            r.warnings.push(format!(
                "clone {c} is no longer retired by this action; left alone"
            ));
            continue;
        }
        let seat = seats_by_id
            .get(&rec.seat)
            .ok_or_else(|| invalid(format!("no seat {}", rec.seat)))?;
        if seat.lifecycle == Lifecycle::Retired {
            r.warnings.push(format!(
                "clone {c} belongs to retired seat {}; left alone",
                rec.seat
            ));
            continue;
        }
        r.set.insert(c.to_any());
        r.clones.push(c.clone());
        r.standalone_clones.push(c);
    }
    // Seats whose teamspace stays retired cannot come back.
    for (seat, _) in &r.seats {
        let rec = seats_by_id
            .get(seat)
            .ok_or_else(|| invalid(format!("no seat {seat}")))?;
        let ts = ts_by_id
            .get(&rec.teamspace)
            .ok_or_else(|| invalid(format!("no teamspace {}", rec.teamspace)))?;
        if ts.lifecycle == Lifecycle::Retired && !r.teamspaces.iter().any(|(t, _)| t == &ts.id) {
            r.repair.get_or_insert_with(|| {
                format!(
                    "seat {} ({}) belongs to teamspace {} ({}) which is retired; undo the action that retired the \
                     teamspace first",
                    rec.name, rec.id, ts.name, ts.id
                )
            });
        }
    }
    // The first restored seat becomes the node manager, so it and its teamspace come back Active (C3).
    if let Some((first, active)) = r.seats.first().cloned() {
        let forced = match listed {
            Some(effects) => first_seat::forces_active(effects, &first),
            None => {
                r.assignment = first_seat::assignment(tree, Some(&first))?;
                r.assignment.is_some()
            }
        };
        if forced {
            if !active {
                r.seats[0].1 = true;
            }
            if let Some(rec) = seats_by_id.get(&first)
                && let Some(t) = r.teamspaces.iter_mut().find(|(t, _)| t == &rec.teamspace)
            {
                t.1 = true;
            }
        }
    }
    // An active seat that gets no clone back still needs one.
    for (seat, active) in r.seats.clone() {
        if !active {
            continue;
        }
        let has_clone = clones_by_seat
            .get(&seat)
            .is_some_and(|cs| cs.iter().any(|c| r.clones.contains(&c.id)));
        if !has_clone {
            let id: CloneId = reserved.get_or_mint(&format!("clone:{seat}"));
            r.new_clones.push((seat, id));
        }
    }
    if r.set.is_empty() && r.repair.is_none() {
        return Err(invalid(format!(
            "nothing to restore: everything action {} retired has been restored or retired again since",
            act.id
        )));
    }
    Ok(r)
}

/// The warning for an undo that closes the caller's own pane: the pane is bound to a clone (or its seat's tab)
/// that `effects` retire or close.
pub fn closes_caller(
    tree: &dyn TreeRead,
    caller_pane: &str,
    effects: &[PlanEffect],
) -> Result<Option<String>, PlanError> {
    if !effects.iter().any(PlanEffect::is_retire_or_close) {
        return Ok(None);
    }
    for (_, c) in layout::all_clones(tree)? {
        let bound_here = c
            .runtime
            .bound
            .as_ref()
            .and_then(|b| b.pane_id.as_ref())
            .is_some_and(|p| p.0 == caller_pane);
        if c.lifecycle != CloneLifecycle::Active || !bound_here {
            continue;
        }
        let (clone, seat) = (c.id.to_any(), c.seat.to_any());
        let closes = effects.iter().any(|e| {
            (matches!(
                e.kind.as_str(),
                effect_kind::CLONE_RETIRE | effect_kind::RUNTIME_CLOSE_PANE
            ) && e.object == clone)
                || (matches!(
                    e.kind.as_str(),
                    effect_kind::SEAT_RETIRE | effect_kind::RUNTIME_CLOSE_TAB
                ) && e.object == seat)
        });
        if closes {
            return Ok(Some(CLOSES_PANE_WARNING.to_owned()));
        }
    }
    Ok(None)
}

/// Preview of undoing a closure cascade, a retirement or an application retirement.
pub fn restore_preview(
    cx: &PlanCx<'_>,
    act: &ActionRecord,
    reserved: &mut Reserved,
) -> Result<PlanBody, PlanError> {
    let tree = cx.tree;
    let r = compute_restore(tree, act, reserved, None)?;
    let restored: BTreeSet<SeatId> = r.seats.iter().map(|(s, _)| s.clone()).collect();
    let (pointer_effects, pointer_warnings) = pointer_restores(tree, act, &restored)?;
    let mut effects = Vec::new();
    let mut relied_on = Vec::new();
    let mut warnings = r.warnings.clone();
    let repair = r.repair.clone();

    for (ts, active) in &r.teamspaces {
        let t = read_ts(tree, ts)?;
        relied_on.push(rev_of(ts.clone(), t.rec.rev));
        effects.push(PlanEffect::new(
            "teamspace.resurrect",
            ts.clone(),
            json!({ "name": t.rec.name, "to": if *active { "active" } else { "dormant" } }),
        ));
        if *active {
            effects.push(PlanEffect::new(
                "runtime.open_workspace",
                ts.clone(),
                json!({ "name": t.rec.name }),
            ));
        }
    }
    let mut activated = BTreeSet::new();
    for (seat, active) in &r.seats {
        let f = read_seat(tree, seat)?;
        relied_on.push(rev_of(seat.clone(), f.rec.rev));
        effects.push(PlanEffect::new(
            effect_kind::SEAT_RESURRECT,
            seat.clone(),
            json!({ "name": f.rec.name, "to": if *active { "active" } else { "dormant" } }),
        ));
        let mut own_revived = Vec::new();
        for (_, c) in &f.clones {
            if r.clones.contains(&c.id) {
                warnings.extend(seat_window_note(c, cx.now));
                effects.push(PlanEffect::new(
                    "clone.resurrect",
                    c.id.clone(),
                    json!({ "seat": seat, "name": c.name }),
                ));
                own_revived.push(c.id.clone());
            }
        }
        if *active {
            let mut as_active = f.rec.clone();
            as_active.lifecycle = Lifecycle::Active;
            let cfg = crate::model::effective::resolve_in(tree, &as_active)?;
            let activate_ts = f.ts.rec.lifecycle == Lifecycle::Dormant
                && !r.teamspaces.iter().any(|(t, _)| t == &f.ts.rec.id)
                && activated.insert(f.ts.rec.id.clone());
            let new_clone = r
                .new_clones
                .iter()
                .find(|(s, _)| s == seat)
                .map(|(_, c)| (c, None));
            effects.extend(activation_effects(
                &f.rec,
                &f.ts.rec,
                &cfg,
                &own_revived,
                new_clone,
                activate_ts,
            ));
        }
    }
    for c in &r.standalone_clones {
        let Some(rec) = read_clone(tree, c)? else {
            continue;
        };
        warnings.extend(seat_window_note(&rec, cx.now));
        relied_on.push(rev_of(c.clone(), rec.rev));
        effects.push(PlanEffect::new(
            "clone.resurrect",
            c.clone(),
            json!({ "seat": rec.seat, "name": rec.name }),
        ));
        let f = read_seat(tree, &rec.seat)?;
        if f.rec.lifecycle == Lifecycle::Active {
            runtime_effects(tree, &f.rec, std::slice::from_ref(c), &mut effects)?;
        }
    }
    if let Some(app) = &r.app {
        let a =
            read_application(tree, app)?.ok_or_else(|| invalid(format!("no application {app}")))?;
        relied_on.push(rev_of(app.clone(), a.rev));
        effects.push(PlanEffect::new(
            "application.resurrect",
            app.clone(),
            json!({ "name": a.name, "to": "active" }),
        ));
    }

    effects.extend(pointer_effects);
    warnings.extend(pointer_warnings);
    if let Some((effect, graph)) = &r.assignment {
        effects.push(effect.clone());
        relied_on.push(graph.clone());
    }
    Ok(PlanBody {
        effects,
        relied_on,
        warnings,
        repair_required: repair,
        summary: format!("undo {}", act.id),
    })
}

/// What an undo brings back of a retired clone's threads seat, named by the window it is in (spec §3), or None
/// when the clone holds no threads seat or is keyed (a keyed seat's retirement is reversible without a window).
/// Reads the committed `seat_fact` (the retire-time read) and `c.retired.at`; the action itself follows the fact
/// at execution, so a close threads has not reported as retired (no fact, or a pre-close read) says so.
pub(crate) fn seat_window_note(c: &CloneRecord, now: Timestamp) -> Option<String> {
    use crate::model::clone::SeatFactState as F;
    let seat = c.threads_seat.as_ref()?;
    let fact = c.seat_fact.as_ref().filter(|f| &f.seat == seat);
    let name = &c.name;
    let (retired_at, suffix) = match fact.map(|f| &f.state) {
        Some(F::Retired { keyed: true, .. }) => return None,
        Some(F::Retired {
            reversible: true,
            retired_at,
            ..
        }) => (retired_at.or(c.retired.as_ref().map(|r| r.at)), ""),
        Some(F::Retired {
            reversible: false, ..
        }) => (None, ""),
        _ if !c.keyless => return None,
        // Unread, or a pre-close read (graph observed the close before threads reported the retirement, the
        // ordinary order): the window counts from graph's close.
        None | Some(_) => (
            c.retired.as_ref().map(|r| r.at),
            " if threads reports the close reversible",
        ),
    };
    let age = retired_at.map(|at| now - at);
    Some(match age {
        Some(age) if age < KEYLESS_OBLIGATIONS_SETTLE_AFTER => format!(
            "clone {name}: threads seat {seat} comes back with everything: memberships, history, pending ACK receipts and invitations (closed less than 24 h ago){suffix}"
        ),
        Some(age) if age < KEYLESS_REVERSIBLE_FOR => format!(
            "clone {name}: threads seat {seat} comes back with its memberships and history; ACK receipts and ordinary invitations owed to it settled at 24 h, and graph re-issues its own seat-wide invitations{suffix}"
        ),
        _ => format!(
            "clone {name}: the closed threads seat {seat} is final; the pane gets a fresh threads seat, graph channels are re-invited, and memberships graph does not own are lost"
        ),
    })
}

/// The pointer restores an undo of `act` performs: for each `reparented` row whose holder still exists and still
/// holds the reparent value (`new`), and whose `old` seat is live or comes back with this undo (`restored`), an
/// effect back to `old`; for each other row, a warning listing it.
pub(crate) fn pointer_restores(
    tree: &dyn TreeRead,
    act: &ActionRecord,
    restored: &BTreeSet<SeatId>,
) -> Result<(Vec<PlanEffect>, Vec<String>), PlanError> {
    let Some(rows) = act
        .compensation
        .get(REPARENTED_KEY)
        .and_then(|v| v.as_array())
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let pointers = Pointers::load(tree)?;
    let (mut effects, mut warnings) = (Vec::new(), Vec::new());
    // One entry per (holder, field), in first-seen order: `old` from its first row, `new` from its last, so
    // chained rows (a -> b, then b -> c) judge and restore as a -> c.
    let mut collapsed: Vec<Rewrite> = Vec::new();
    for row in rows {
        let Some(rw) = Rewrite::from_toml(row) else {
            warnings.push(format!(
                "unreadable manager pointer rewrite {row}; left unchanged"
            ));
            continue;
        };
        match collapsed
            .iter_mut()
            .find(|c| c.holder == rw.holder && c.field == rw.field)
        {
            Some(c) => c.new = rw.new,
            None => collapsed.push(rw),
        }
    }
    for rw in collapsed {
        // `Some(current)` when the holder exists; the pointer it holds is `current`.
        let current: Option<Option<SeatId>> = match (rw.field.as_str(), &rw.holder) {
            ("manager", id) => SeatId::try_from(id.clone())
                .ok()
                .and_then(|s| pointers.seats.get(&s).map(|p| p.manager.clone())),
            ("default_manager", id) => TeamspaceId::try_from(id.clone())
                .ok()
                .and_then(|t| pointers.default_managers.get(&t).cloned()),
            _ => None,
        };
        let Some(current) = current else {
            warnings.push(format!(
                "manager pointer of {} no longer exists; left unchanged",
                rw.holder
            ));
            continue;
        };
        if current != rw.new {
            warnings.push(format!(
                "manager pointer of {} changed since the retirement (now {}); left unchanged",
                rw.holder,
                current.map_or("none".to_string(), |c| c.to_string())
            ));
            continue;
        }
        // Restoring a pointer to a seat that stays retired would leave the holder reporting through an archived
        // seat (or close a cycle the guard refuses, failing the whole undo).
        let old_live = pointers.seats.get(&rw.old).is_some_and(|p| !p.retired);
        if !old_live && !restored.contains(&rw.old) {
            warnings.push(format!(
                "manager pointer of {} not restored to {}: that seat is not brought back by this undo; left unchanged",
                rw.holder, rw.old
            ));
            continue;
        }
        let effect = if rw.field == "manager" {
            seat_manager_effect(
                &SeatId::try_from(rw.holder.clone()).map_err(|e| invalid(e.to_string()))?,
                rw.new.as_ref(),
                Some(&rw.old),
            )
        } else {
            default_manager_effect(
                &TeamspaceId::try_from(rw.holder.clone()).map_err(|e| invalid(e.to_string()))?,
                rw.new.as_ref(),
                Some(&rw.old),
            )
        };
        effects.push(effect);
    }
    Ok((effects, warnings))
}

/// Pane effects for the clones `own` of one restored active seat: each reopens in the seat's own tab.
fn runtime_effects(
    tree: &dyn TreeRead,
    seat: &SeatRecord,
    own: &[CloneId],
    effects: &mut Vec<PlanEffect>,
) -> Result<(), PlanError> {
    let mut as_active = seat.clone();
    as_active.lifecycle = Lifecycle::Active;
    let cfg = crate::model::effective::resolve_in(tree, &as_active)?;
    for c in own {
        effects.extend(open_clone_effects(c, &seat.id, &cfg));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// template edits: inverse patch of the changed fields
// ---------------------------------------------------------------------------------------------

#[derive(Debug)]
pub enum Inverse {
    /// The arguments of the inverse kind's plan: the edit document that puts a template's changed fields
    /// back, or the `instructions set|clear` that restores a file.
    Ready(Value),
    /// A later edit or a seat override touches a changed field, or an instruction file has drifted.
    Conflict(String),
}

fn comp_str<'a>(act: &'a ActionRecord, key: &str) -> Option<&'a str> {
    act.compensation.get(key).and_then(|v| v.as_str())
}

/// A byte entry of an instruction-edit compensation: `<key>` as text or `<key>_b64`.
fn comp_bytes(act: &ActionRecord, key: &str) -> Result<Option<Vec<u8>>, PlanError> {
    if let Some(t) = comp_str(act, key) {
        return Ok(Some(t.as_bytes().to_vec()));
    }
    comp_str(act, &format!("{key}_b64"))
        .map(|b| b64_decode(b).map_err(|e| invalid(format!("action {} `{key}_b64`: {e}", act.id))))
        .transpose()
}

fn comp_doc(act: &ActionRecord, key: &str) -> Result<TemplateDocument, PlanError> {
    act.compensation
        .get(key)
        .cloned()
        .ok_or_else(|| invalid(format!("action {} carries no `{key}` document", act.id)))?
        .try_into::<TemplateDocument>()
        .map_err(|e| invalid(format!("action {} `{key}` document: {e}", act.id)))
}

/// `a` and `b` name the same field, or one contains the other (`members.x` and `members.x.name`).
fn related(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b).is_some_and(|r| r.starts_with('.'))
        || b.strip_prefix(a).is_some_and(|r| r.starts_with('.'))
}

fn patch_json<T: Serialize + DeserializeOwned>(
    t: &mut T,
    key: &str,
    v: Option<&Value>,
) -> Result<(), PlanError> {
    let mut j = serde_json::to_value(&*t).map_err(|e| invalid(e.to_string()))?;
    let obj = j
        .as_object_mut()
        .ok_or_else(|| invalid("expected an object"))?;
    match v {
        Some(v) => obj.insert(key.to_owned(), v.clone()),
        None => obj.remove(key),
    };
    *t = serde_json::from_value(j).map_err(|e| invalid(format!("cannot restore {key}: {e}")))?;
    Ok(())
}

fn member_key(m: &DocumentMember) -> String {
    m.id.as_ref()
        .map_or_else(|| m.name.clone(), |i| i.to_string())
}

fn member_mut<'a>(
    cur: &'a mut TemplateDocument,
    k: &str,
) -> Result<&'a mut DocumentMember, PlanError> {
    cur.members
        .iter_mut()
        .find(|m| member_key(m) == k)
        .ok_or_else(|| invalid(format!("member {k} no longer exists")))
}

/// Put one changed field back to its `before` value in `cur`.
fn restore_field(
    cur: &mut TemplateDocument,
    before_doc: &TemplateDocument,
    path: &str,
    before: Option<&Value>,
    after: Option<&Value>,
) -> Result<(), PlanError> {
    let parts: Vec<&str> = path.split('.').collect();
    match parts.as_slice() {
        ["name"] => {}
        ["agents_md"] => {
            cur.agents_md = Some(before.and_then(Value::as_str).unwrap_or("").to_owned())
        }
        ["defaults", f] => patch_json(&mut cur.defaults, f, before)?,
        ["relationships"] => {
            cur.relationships = match before {
                Some(v) => serde_json::from_value(v.clone()).map_err(|e| invalid(e.to_string()))?,
                None => vec![],
            }
        }
        ["members", k] => {
            if before.is_none() {
                cur.members.retain(|m| member_key(m) != *k);
            } else if after.is_none() {
                let old = before_doc
                    .members
                    .iter()
                    .find(|m| member_key(m) == *k)
                    .ok_or_else(|| invalid(format!("the edit's record has no member {k}")))?;
                cur.members.push(old.clone());
            }
        }
        ["members", k, "defaults", f] => patch_json(&mut member_mut(cur, k)?.defaults, f, before)?,
        ["members", k, "agents_md"] => {
            member_mut(cur, k)?.agents_md =
                Some(before.and_then(Value::as_str).unwrap_or("").to_owned());
        }
        ["members", k, f] => patch_json(member_mut(cur, k)?, f, before)?,
        _ => return Err(invalid(format!("cannot undo a change to {path}"))),
    }
    Ok(())
}

/// The seat override (`harness`, `model`, `args`, `summaries`) a changed template path would shadow:
/// `(member id when the path is member-specific, field)`.
fn override_of(path: &str) -> Option<(Option<&str>, &str)> {
    let parts: Vec<&str> = path.split('.').collect();
    let ok = |f: &str| matches!(f, "harness" | "model" | "args" | "summaries");
    match parts.as_slice() {
        ["defaults", f] if ok(f) => Some((None, f)),
        ["members", k, "defaults", f] if ok(f) => Some((Some(k), f)),
        _ => None,
    }
}

fn override_set(seat: &SeatRecord, field: &str) -> bool {
    match field {
        "harness" => seat.overrides.harness.is_some(),
        "model" => seat.overrides.model.is_some(),
        "args" => seat.overrides.args.is_some(),
        "summaries" => seat.overrides.summaries.is_some(),
        _ => false,
    }
}

/// Compensation documents encode omitted instructions as "do not write", not a file state.
/// Compare the expected persisted state: retain the before text on omission, or an absent/empty
/// file for a new member. Normalize a comparison copy only; explicit empty strings remain clears.
/// This also supports historical documents which omitted kind and instruction fields entirely.
fn expected_instruction_state(
    before: &TemplateDocument,
    after: &TemplateDocument,
) -> TemplateDocument {
    let mut expected = after.clone();
    if expected.agents_md.is_none() {
        expected.agents_md = Some(before.agents_md.clone().unwrap_or_default());
    }
    for member in &mut expected.members {
        if member.agents_md.is_none() {
            member.agents_md = Some(
                before
                    .members
                    .iter()
                    .find(|m| member_key(m) == member_key(member))
                    .and_then(|m| m.agents_md.clone())
                    .unwrap_or_default(),
            );
        }
    }
    expected
}

/// The inverse patch of a template edit: each changed field goes back to its recorded before-value. A later
/// edit touching the same field, or a seat override now setting it, makes the undo `repair_required`.
pub fn template_inverse(tree: &dyn TreeRead, act: &ActionRecord) -> Result<Inverse, PlanError> {
    let tpl: TemplateId = comp_str(act, "template")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid(format!("action {} names no template", act.id)))?;
    let before = comp_doc(act, "before")?;
    let after = comp_doc(act, "after")?;
    let Some((loc, rec)) =
        read_record_by_id::<crate::model::template::TemplateRecord>(tree, &tpl.to_any())?
    else {
        return Ok(Inverse::Conflict(format!(
            "template {tpl} no longer exists"
        )));
    };
    let cur = crate::templates::kinds::doc_with_agents(tree, &loc.folder, &rec)?;
    let changes = TemplateDocument::diff(&before, &after);
    let expected = expected_instruction_state(&before, &after);
    let drift: Vec<String> = TemplateDocument::diff(&expected, &cur)
        .into_iter()
        .map(|c| c.path)
        .collect();
    if let Some(c) = changes
        .iter()
        .find(|c| drift.iter().any(|d| related(&c.path, d)))
    {
        let by = layout::list_actions(tree)?
            .into_iter()
            .map(|(_, a)| a)
            .find(|a| {
                a.kind == ActionKind::TemplateEdit
                    && a.id != act.id
                    && (a.at, &a.id) > (act.at, &act.id)
                    && comp_str(a, "template") == Some(tpl.as_str())
                    && a.compensation
                        .get("changed_fields")
                        .and_then(|v| v.as_array())
                        .is_some_and(|f| {
                            f.iter()
                                .filter_map(|x| x.as_str())
                                .any(|p| related(p, &c.path))
                        })
            });
        return Ok(Inverse::Conflict(match by {
            Some(a) => {
                format!(
                    "template field {} was changed again by a later edit ({}); undo that edit first",
                    c.path, a.id
                )
            }
            None => format!("template field {} has changed since this edit", c.path),
        }));
    }
    let override_checks: Vec<(&FieldChange, Option<&str>, &str)> = changes
        .iter()
        .filter_map(|c| override_of(&c.path).map(|(m, f)| (c, m, f)))
        .collect();
    if !override_checks.is_empty() {
        let seats = layout::all_seats(tree)?;
        for (c, member, field) in override_checks {
            for (_, seat) in &seats {
                let Some(tr) = &seat.template_ref else {
                    continue;
                };
                if seat.lifecycle == Lifecycle::Retired
                    || tr.template != tpl
                    || member.is_some_and(|m| m != tr.member.as_str())
                    || !override_set(seat, field)
                {
                    continue;
                }
                return Ok(Inverse::Conflict(format!(
                    "seat {} ({}) overrides {field}, which this edit changed ({}); the override would make the \
                     restored value ambiguous",
                    seat.name, seat.id, c.path
                )));
            }
        }
    }
    // Only instruction fields actually changed by this action become writes in the inverse.
    let mut doc = TemplateDocument::from_record(&rec);
    for c in &changes {
        restore_field(
            &mut doc,
            &before,
            &c.path,
            c.before.as_ref(),
            c.after.as_ref(),
        )?;
    }
    // Instruction files the restore writes: exact bytes come from `before_raw`. Without it, recorded text
    // that is admissible and free of U+FFFD is exact (the only lossy step is `from_utf8_lossy`); anything
    // else is refused.
    let mut raw = serde_json::Map::new();
    for c in &changes {
        let Some((path, text)) = restored_instruction(&before, c) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let Some(b64) = act
            .compensation
            .get("before_raw")
            .and_then(|t| t.get(path.as_str()))
            .and_then(|v| v.as_str())
        else {
            if !text.contains('\u{FFFD}') && source::check_content(text.as_bytes()).is_ok() {
                continue;
            }
            return Ok(Inverse::Conflict(format!(
                "action {} restores {path}, but the record {NO_RAW_BYTES} and its recorded text is lossy \
                 or inadmissible, so the file cannot be restored exactly; restore it by hand or plan \
                 template edit",
                act.id
            )));
        };
        let bytes = b64_decode(b64)
            .map_err(|e| invalid(format!("action {} `before_raw.{path}`: {e}", act.id)))?;
        if source::check_content(&bytes).is_ok_and(|t| t == text) {
            continue;
        }
        raw.insert(path, json!(b64));
    }
    let mut args = template_edit_args(&tpl, &doc);
    if !raw.is_empty() {
        args["agents_md_raw"] = Value::Object(raw);
    }
    Ok(Inverse::Ready(args))
}

/// Stable wording of the refusal for a template-edit record without `before_raw` whose recorded text
/// is lossy (U+FFFD) or inadmissible; admissible text without U+FFFD restores exactly without it.
pub const NO_RAW_BYTES: &str = "predates raw-byte undo records";

/// The instruction file restoring change `c` writes: `(raw-record path, recorded before text)`.
fn restored_instruction(
    before_doc: &TemplateDocument,
    c: &FieldChange,
) -> Option<(String, String)> {
    let text = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
    if c.path == "agents_md" {
        return Some((c.path.clone(), text(c.before.as_ref())?));
    }
    let rest = c.path.strip_prefix("members.")?;
    if rest.ends_with(".agents_md") {
        return Some((c.path.clone(), text(c.before.as_ref())?));
    }
    if !rest.contains('.') && c.before.is_some() && c.after.is_none() {
        let m = before_doc.members.iter().find(|m| member_key(m) == rest)?;
        return Some((format!("members.{rest}.agents_md"), m.agents_md.clone()?));
    }
    None
}

/// Arguments of the template edit that applies the inverse patch.
pub fn template_edit_args(template: &TemplateId, doc: &TemplateDocument) -> Value {
    json!({ "template": template.to_string(), "document": doc })
}

/// The inverse of an instruction edit: set(before) or clear when before was absent, when the file still
/// holds `after`; otherwise a conflict (spec §2.5).
pub fn instructions_inverse(tree: &dyn TreeRead, act: &ActionRecord) -> Result<Inverse, PlanError> {
    let bad = |m: &str| PlanError::Invalid(format!("action {} {m}", act.id));
    let file = comp_str(act, "file").ok_or_else(|| bad("names no instruction file"))?;
    let object = &act
        .affected
        .first()
        .ok_or_else(|| bad("affects no object"))?
        .object;
    let (scope, target) = match object.kind() {
        IdKind::Graph => (ScopeKind::Global, None),
        IdKind::Teamspace => (ScopeKind::Teamspace, Some(object.to_string())),
        IdKind::Seat => (ScopeKind::Seat, Some(object.to_string())),
        _ => return Err(bad("affects an object that has no instruction files")),
    };
    let ie = |e: InstructionError| match e {
        InstructionError::Store(s) => PlanError::Store(s),
        other => PlanError::Invalid(other.to_string()),
    };
    let target_ref = InstructionTarget {
        scope: source::resolve_scope(tree, scope, target.as_deref()).map_err(ie)?,
        file: InstructionFile::parse(scope, file).map_err(ie)?,
    };
    let path = source::path(tree, &target_ref).map_err(ie)?;
    let current = tree.read_file(&path)?;
    if current != comp_bytes(act, "after")? {
        return Ok(Inverse::Conflict(format!(
            "{} changed since action {}; resolve it by hand or plan instructions set",
            path.as_str(),
            act.id
        )));
    }
    let before = comp_bytes(act, "before")?;
    // Text that `plan` would refuse (non-UTF-8, control characters) is restored as raw bytes.
    let (content, content_b64) = match &before {
        Some(b) if source::check_content(b).is_err() => (None, Some(b64_encode(b))),
        Some(b) => (Some(String::from_utf8_lossy(b).into_owned()), None),
        None => (None, None),
    };
    let mut args = json!({
        "action": if before.is_some() { "set" } else { "clear" },
        "scope": target_ref.scope.kind().word(),
        "target": target,
        "file": file,
        "content": content,
    });
    if let Some(b) = content_b64 {
        args["content_b64"] = json!(b);
    }
    Ok(Inverse::Ready(args))
}
