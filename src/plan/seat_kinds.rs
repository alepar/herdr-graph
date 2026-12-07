//! Seat organizational kinds: `seat create`, `activate`, `deactivate`, `rename`, `retire`, `resurrect`.
use super::grammar::{self, Scope, flag, has, parse_enum, positional};
use super::helpers::{
    Acc, SeatFacts, absent, activate_resurrected_seat, activation_effects, app_exclusions,
    basename, clone_slug_for, do_resurrect_seat, do_retire_seat, ensure_ts_live, live_seat,
    mechanism, mm, new_clone_record, parse_args, push_toml_str, read_seat, read_ts, restore_commit,
    retired_by, rev_of, revivable_clones, seat_slug_for, write_action,
};
use super::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use super::managers::first_seat;
use super::managers::reparent::reparent_effects;
use super::types::{Plan, PlanEffect, Reserved};
use crate::daemon::registry::CallerInfo;
use crate::model::action::ActionKind;
use crate::model::change::RequestKind;
use crate::model::common::{Lifecycle, NameChange, NameSource, Retirement, SystemDuty};
use crate::model::effective::resolve_in;
use crate::model::harness::Harness;
use crate::model::seat::SeatRecord;
use crate::model::{ActionId, CloneId, SCHEMA_VERSION, SeatId, TeamspaceId};
use crate::ports::store::RepoPath;
use crate::store::layout;
use crate::store::slug::unique_slug;
use crate::store::tree::TreeRead;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;

#[derive(Deserialize)]
struct SeatCreateArgs {
    name: String,
    teamspace: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    harness: Option<Harness>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    #[serde(alias = "role")]
    system_duty: Option<SystemDuty>,
}

#[derive(Deserialize)]
struct SeatRef {
    seat: String,
}

#[derive(Deserialize)]
struct SeatRenameArgs {
    seat: String,
    name: String,
}

#[derive(Deserialize)]
struct SeatResurrectArgs {
    seat: String,
    #[serde(default)]
    active: bool,
}

fn new_seat_record(
    id: SeatId,
    name: &str,
    ts: &TeamspaceId,
    active: bool,
    a: &SeatCreateArgs,
) -> SeatRecord {
    let mut rec = SeatRecord {
        schema: SCHEMA_VERSION,
        id,
        rev: 0,
        name: name.to_owned(),
        name_history: vec![],
        teamspace: ts.clone(),
        lifecycle: if active {
            Lifecycle::Active
        } else {
            Lifecycle::Dormant
        },
        retired: None,
        system_duty: a.system_duty,
        template_ref: None,
        manager: None,
        applications: vec![],
        overrides: Default::default(),
        participation: Default::default(),
        activation: Default::default(),
        runtime: absent(),
        channel: Default::default(),
        reload_required: false,
        moved_out: false,
    };
    rec.overrides.harness = a.harness;
    rec.overrides.model = a.model.clone();
    rec
}

pub(crate) struct SeatCreate;
impl OrgKind for SeatCreate {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatCreate
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "create")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = || {
            PlanError::Usage(
                "seat create <name> --teamspace <ts> [--active] [--harness h] [--model m] [--system-duty r]".into(),
            )
        };
        let name = positional(words, 0).ok_or_else(usage)?;
        let ts = flag(words, "--teamspace").ok_or_else(usage)?;
        let harness: Option<Harness> = flag(words, "--harness")
            .map(|h| parse_enum("harness", &h))
            .transpose()?;
        let system_duty: Option<SystemDuty> = flag(words, "--system-duty")
            .or_else(|| flag(words, "--role"))
            .map(|r| parse_enum("system_duty", &r))
            .transpose()?;
        Ok(json!({
            "name": name, "teamspace": ts, "active": has(words, "--active"),
            "harness": harness, "model": flag(words, "--model"), "system_duty": system_duty,
        }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatCreateArgs = parse_args(args)?;
        let ts_id = grammar::resolve_teamspace(cx.tree, &a.teamspace, Scope::Live)?;
        let ts = read_ts(cx.tree, &ts_id)?;
        ensure_ts_live(&ts)?;
        let seat_id: SeatId = reserved.get_or_mint("seat");
        let clone_id: CloneId = reserved.get_or_mint("clone:0");
        let assign = first_seat::assignment(cx.tree, Some(&seat_id))?;
        let active = a.active || assign.is_some();
        let slug = seat_slug_for(cx.tree, &ts.loc.folder, &a.name, &seat_id, None)?;
        let seat_dir = layout::seat_dir(&ts.loc.folder, &slug);
        let rec = new_seat_record(seat_id.clone(), &a.name, &ts_id, active, &a);
        let cfg = resolve_in(cx.tree, &rec)?;
        let mut effects = vec![PlanEffect::new(
            "seat.create",
            seat_id,
            json!({
                "name": a.name, "teamspace": ts_id, "path": seat_dir.as_str(),
                "lifecycle": if active { "active" } else { "dormant" },
                "harness": a.harness, "model": a.model, "system_duty": a.system_duty,
            }),
        )];
        if active {
            let cslug = clone_slug_for(cx.tree, &seat_dir, &a.name, &clone_id)?;
            let cpath = layout::clone_dir(&seat_dir, &cslug).as_str().to_owned();
            effects.extend(activation_effects(
                &rec,
                &ts.rec,
                &cfg,
                &[],
                Some((&clone_id, Some(cpath.as_str()))),
                ts.rec.lifecycle == Lifecycle::Dormant,
            ));
        }
        let mut relied_on = vec![rev_of(ts_id, ts.rec.rev)];
        if let Some((effect, graph)) = assign {
            effects.push(effect);
            relied_on.push(graph);
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings: vec![],
            repair_required: None,
            summary: format!("create seat {}", a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatCreateArgs = parse_args(args).map_err(mm)?;
        let ts_id = grammar::resolve_teamspace(&cx.tree, &a.teamspace, Scope::Live).map_err(mm)?;
        let ts = read_ts(&cx.tree, &ts_id).map_err(mm)?;
        ensure_ts_live(&ts).map_err(mm)?;
        let seat_id: SeatId = plan.reserved.require("seat")?;
        let slug = seat_slug_for(&cx.tree, &ts.loc.folder, &a.name, &seat_id, None).map_err(mm)?;
        let seat_dir = layout::seat_dir(&ts.loc.folder, &slug);
        let active = a.active || first_seat::forces_active(&plan.effects, &seat_id);
        let mut rec = new_seat_record(seat_id.clone(), &a.name, &ts_id, active, &a);
        if active {
            rec.activation.last_op = Some(cx.op.clone());
            let clone_id: CloneId = plan.reserved.require("clone:0")?;
            let cslug = clone_slug_for(&cx.tree, &seat_dir, &a.name, &clone_id).map_err(mm)?;
            let cdir = layout::clone_dir(&seat_dir, &cslug);
            let mut clone = new_clone_record(&seat_id, &a.name, clone_id);
            cx.tree
                .put_record(layout::clone_record(&cdir), &mut clone)?;
            if ts.rec.lifecycle == Lifecycle::Dormant {
                let mut t = ts.rec.clone();
                t.lifecycle = Lifecycle::Active;
                cx.tree.put_record(ts.loc.record_path.clone(), &mut t)?;
            }
        }
        cx.tree
            .put_record(layout::seat_record(&seat_dir), &mut rec)?;
        first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;
        Ok(Applied {
            summary: format!("create seat {}", a.name),
            action: None,
        })
    }
}

pub(crate) struct SeatActivate;
impl OrgKind for SeatActivate {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatActivate
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "activate")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s =
            positional(words, 0).ok_or_else(|| PlanError::Usage("seat activate <seat>".into()))?;
        Ok(json!({ "seat": s }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatRef = parse_args(args)?;
        let f = live_seat(cx.tree, &a.seat)?;
        if f.rec.lifecycle == Lifecycle::Active {
            return Err(PlanError::Invalid(format!(
                "seat {} is already active",
                f.rec.id
            )));
        }
        ensure_ts_live(&f.ts)?;
        let cfg = resolve_in(cx.tree, &f.rec)?;
        let active_ids: Vec<CloneId> = f.active_clones().map(|(_, c)| c.id.clone()).collect();
        let new_clone = if active_ids.is_empty() {
            let id: CloneId = reserved.get_or_mint("clone:0");
            let slug = clone_slug_for(cx.tree, &f.loc.folder, &f.rec.name, &id)?;
            Some((
                id,
                layout::clone_dir(&f.loc.folder, &slug).as_str().to_owned(),
            ))
        } else {
            None
        };
        let mut effects = vec![PlanEffect::new(
            "seat.activate",
            f.rec.id.clone(),
            json!({ "name": f.rec.name }),
        )];
        effects.extend(activation_effects(
            &f.rec,
            &f.ts.rec,
            &cfg,
            &active_ids,
            new_clone.as_ref().map(|(id, p)| (id, Some(p.as_str()))),
            f.ts.rec.lifecycle == Lifecycle::Dormant,
        ));
        Ok(PlanBody {
            effects,
            relied_on: vec![rev_of(f.rec.id.clone(), f.rec.rev)],
            warnings: vec![],
            repair_required: None,
            summary: format!("activate seat {}", f.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatRef = parse_args(args).map_err(mm)?;
        let f = live_seat(&cx.tree, &a.seat).map_err(mm)?;
        ensure_ts_live(&f.ts).map_err(mm)?;
        if f.active_clones().next().is_none() {
            let id: CloneId = plan.reserved.require("clone:0")?;
            let slug = clone_slug_for(&cx.tree, &f.loc.folder, &f.rec.name, &id).map_err(mm)?;
            let mut clone = new_clone_record(&f.rec.id, &f.rec.name, id);
            cx.tree.put_record(
                layout::clone_record(&layout::clone_dir(&f.loc.folder, &slug)),
                &mut clone,
            )?;
        }
        if f.ts.rec.lifecycle == Lifecycle::Dormant {
            let mut t = f.ts.rec.clone();
            t.lifecycle = Lifecycle::Active;
            cx.tree.put_record(f.ts.loc.record_path.clone(), &mut t)?;
        }
        // Reactivating a Dormant seat (and its teamspace) is treated like resurrection: the graph's
        // deactivation close made threads retire the pane's seat, so a seated clone needs a Restore intent
        // for succession (pre-D2) or un-retire (post-D2). The old pane's occupant and runtime are cleared as on
        // resurrection, so a stale occupant can neither block the restore launch nor let the clear-on-reattach
        // want clear the intent before an agent runs. A seatless clone is left untouched.
        for (loc, c) in f.active_clones() {
            if c.is_tombstone() || c.threads_seat.is_none() {
                continue;
            }
            let mut c = c.clone();
            restore_commit(&mut c, &cx.op);
            cx.tree.put_record(loc.record_path.clone(), &mut c)?;
        }
        let mut rec = f.rec.clone();
        rec.lifecycle = Lifecycle::Active;
        rec.activation.last_op = Some(cx.op.clone());
        cx.tree.put_record(f.loc.record_path.clone(), &mut rec)?;
        Ok(Applied {
            summary: format!("activate seat {}", rec.name),
            action: None,
        })
    }
}

pub(crate) struct SeatDeactivate;
impl OrgKind for SeatDeactivate {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatDeactivate
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "deactivate")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("seat deactivate <seat>".into()))?;
        Ok(json!({ "seat": s }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        _: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatRef = parse_args(args)?;
        let f = live_seat(cx.tree, &a.seat)?;
        if f.rec.lifecycle != Lifecycle::Active {
            return Err(PlanError::Invalid(format!(
                "seat {} is not active",
                f.rec.id
            )));
        }
        Ok(PlanBody {
            effects: vec![
                PlanEffect::new(
                    "seat.deactivate",
                    f.rec.id.clone(),
                    json!({ "name": f.rec.name }),
                ),
                PlanEffect::new(
                    "runtime.close_tab",
                    f.rec.id.clone(),
                    json!({ "name": f.rec.name }),
                ),
            ],
            relied_on: vec![rev_of(f.rec.id.clone(), f.rec.rev)],
            warnings: vec![],
            repair_required: None,
            summary: format!("deactivate seat {}", f.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        _: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatRef = parse_args(args).map_err(mm)?;
        let f = live_seat(&cx.tree, &a.seat).map_err(mm)?;
        if f.rec.lifecycle != Lifecycle::Active {
            return Err(mm(PlanError::Invalid(format!(
                "seat {} is not active",
                f.rec.id
            ))));
        }
        let mut rec = f.rec.clone();
        rec.lifecycle = Lifecycle::Dormant;
        rec.activation.last_op = Some(cx.op.clone());
        cx.tree.put_record(f.loc.record_path.clone(), &mut rec)?;
        Ok(Applied {
            summary: format!("deactivate seat {}", rec.name),
            action: None,
        })
    }
}

pub(crate) struct SeatRename;
impl SeatRename {
    fn paths(
        tree: &dyn TreeRead,
        f: &SeatFacts,
        new_name: &str,
    ) -> Result<(RepoPath, RepoPath), PlanError> {
        let own = basename(&f.loc.folder).to_owned();
        let slug = seat_slug_for(tree, &f.ts.loc.folder, new_name, &f.rec.id, Some(&own))?;
        Ok((
            f.loc.folder.clone(),
            layout::seat_dir(&f.ts.loc.folder, &slug),
        ))
    }
}
impl OrgKind for SeatRename {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatRename
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "rename")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = || PlanError::Usage("seat rename <seat> <new-name>".into());
        let seat = positional(words, 0).ok_or_else(usage)?;
        let name = positional(words, 1).ok_or_else(usage)?;
        Ok(json!({ "seat": seat, "name": name }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        _: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatRenameArgs = parse_args(args)?;
        let f = live_seat(cx.tree, &a.seat)?;
        if f.rec.name == a.name {
            return Err(PlanError::Invalid(format!(
                "seat {} is already named {:?}",
                f.rec.id, a.name
            )));
        }
        let (from, to) = Self::paths(cx.tree, &f, &a.name)?;
        let mut effects = vec![PlanEffect::new(
            "seat.rename",
            f.rec.id.clone(),
            json!({ "from": f.rec.name, "to": a.name, "path_from": from.as_str(), "path_to": to.as_str() }),
        )];
        if f.rec.lifecycle == Lifecycle::Active {
            effects.push(PlanEffect::new(
                "runtime.rename_tab",
                f.rec.id.clone(),
                json!({ "name": a.name }),
            ));
        }
        // The threads source skips seats that are not active, so this is safe for dormant seats.
        effects.push(PlanEffect::new(
            "threads.notify_rename",
            f.rec.id.clone(),
            json!({ "seat": f.rec.id, "from": f.rec.name, "to": a.name, "path_from": from.as_str(), "path_to": to.as_str() }),
        ));
        Ok(PlanBody {
            effects,
            relied_on: vec![rev_of(f.rec.id.clone(), f.rec.rev)],
            warnings: vec![],
            repair_required: None,
            summary: format!("rename seat {} to {}", f.rec.name, a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        _: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatRenameArgs = parse_args(args).map_err(mm)?;
        let f = live_seat(&cx.tree, &a.seat).map_err(mm)?;
        let (from, to) = Self::paths(&cx.tree, &f, &a.name).map_err(mm)?;
        let mut rec = f.rec.clone();
        rec.name_history.push(NameChange {
            old: rec.name.clone(),
            new: a.name.clone(),
            observed_at: cx.now,
            event_at: None,
            source: NameSource::Request,
        });
        rec.name = a.name.clone();
        if rec.lifecycle == Lifecycle::Active {
            rec.activation.last_op = Some(cx.op.clone());
        }
        cx.tree.put_record(f.loc.record_path.clone(), &mut rec)?;
        if from != to {
            cx.tree.move_dir(&from, &to)?;
        }
        Ok(Applied {
            summary: format!("rename seat {} to {}", f.rec.name, a.name),
            action: None,
        })
    }
}

pub(crate) struct SeatRetire;
impl OrgKind for SeatRetire {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatRetire
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "retire")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s =
            positional(words, 0).ok_or_else(|| PlanError::Usage("seat retire <seat>".into()))?;
        Ok(json!({ "seat": s }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatRef = parse_args(args)?;
        let f = live_seat(cx.tree, &a.seat)?;
        let _act: ActionId = reserved.get_or_mint("act");
        let mut effects = seat_retire_effects(cx.tree, &f, false)?;
        // Explicit clone listing, in listing order, right after the seat itself.
        let clones: Vec<PlanEffect> = f
            .active_clones()
            .map(|(_, c)| {
                PlanEffect::new(
                    "clone.retire",
                    c.id.clone(),
                    json!({ "seat": f.rec.id, "name": c.name }),
                )
            })
            .collect();
        effects.splice(1..1, clones);
        effects.extend(reparent_effects(cx.tree, std::slice::from_ref(&f.rec.id))?);
        let mut warnings = Vec::new();
        if crate::plan::release::is_adopted(cx.tree, &f.rec.id.to_any())? {
            warnings.push(format!(
                "seat {} was adopted: retire CLOSES its Herdr tab; to stop managing it without closing anything, use `herdr-graph plan seat release {}` instead",
                f.rec.name, f.rec.name
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on: vec![rev_of(f.rec.id.clone(), f.rec.rev)],
            warnings,
            repair_required: None,
            summary: format!("retire seat {}", f.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatRef = parse_args(args).map_err(mm)?;
        let f = live_seat(&cx.tree, &a.seat).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        let mech = mechanism(cx);
        let mut acc = Acc::default();
        do_retire_seat(cx, &f.rec.id, &act, mech, &mut acc, true)?;
        write_action(cx, &act, ActionKind::Retire, acc, toml::Table::new())?;
        Ok(Applied {
            summary: format!("retire seat {}", f.rec.name),
            action: Some(act),
        })
    }
}

/// `seat.retire`, `runtime.close_tab` (when active) and `exclusion.add` per application; `induced` marks all of them.
pub(crate) fn seat_retire_effects(
    tree: &dyn TreeRead,
    f: &SeatFacts,
    induced: bool,
) -> Result<Vec<PlanEffect>, PlanError> {
    let archive = layout::archived_seat_dir(&f.ts.loc.folder, basename(&f.loc.folder), &f.rec.id);
    let mark = |e: PlanEffect| if induced { e.induced() } else { e };
    let mut effects = vec![mark(PlanEffect::new(
        "seat.retire",
        f.rec.id.clone(),
        json!({ "name": f.rec.name, "path_from": f.loc.folder.as_str(), "path_to": archive.as_str() }),
    ))];
    if f.rec.lifecycle == Lifecycle::Active {
        effects.push(mark(PlanEffect::new(
            "runtime.close_tab",
            f.rec.id.clone(),
            json!({ "name": f.rec.name }),
        )));
    }
    for (_, app, member) in app_exclusions(tree, &f.rec)? {
        effects.push(mark(PlanEffect::new(
            "exclusion.add",
            app.id.clone(),
            json!({ "member": member, "seat": f.rec.id }),
        )));
    }
    Ok(effects)
}

pub(crate) struct SeatResurrect;
impl OrgKind for SeatResurrect {
    fn kind(&self) -> RequestKind {
        RequestKind::SeatResurrect
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("seat", "resurrect")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("seat resurrect <seat> [--active]".into()))?;
        Ok(json!({ "seat": s, "active": has(words, "--active") }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: SeatResurrectArgs = parse_args(args)?;
        let id = grammar::resolve_seat(cx.tree, &a.seat, Scope::Retired)?;
        let f = read_seat(cx.tree, &id)?;
        if f.rec.lifecycle != Lifecycle::Retired {
            return Err(PlanError::Invalid(format!("seat {id} is not retired")));
        }
        if f.rec.retired.as_ref().is_some_and(Retirement::released) {
            return Err(PlanError::Invalid(format!(
                "seat {} was released; adopt its tab again with `seat adopt`",
                f.rec.name
            )));
        }
        ensure_ts_live(&f.ts)?;
        let _act: ActionId = reserved.get_or_mint("act");
        let assign = first_seat::assignment(cx.tree, Some(&f.rec.id))?;
        let active = a.active || assign.is_some();
        let action = f.rec.retired.as_ref().and_then(|r| r.action.clone());
        let set = retired_by(cx.tree, action.as_ref())?;
        let slug = seat_slug_for(cx.tree, &f.ts.loc.folder, &f.rec.name, &f.rec.id, None)?;
        let live = layout::seat_dir(&f.ts.loc.folder, &slug);
        let mut effects = vec![PlanEffect::new(
            "seat.resurrect",
            f.rec.id.clone(),
            json!({
                "name": f.rec.name, "to": if active { "active" } else { "dormant" },
                "path_from": f.loc.folder.as_str(), "path_to": live.as_str(),
            }),
        )];
        let mut revived: Vec<CloneId> = Vec::new();
        for (_, c) in revivable_clones(&f.clones, &set, action.as_ref()) {
            effects.push(PlanEffect::new(
                "clone.resurrect",
                c.id.clone(),
                json!({ "seat": f.rec.id, "name": c.name }),
            ));
            revived.push(c.id.clone());
        }
        if active {
            let mut cfg_seat = f.rec.clone();
            cfg_seat.lifecycle = Lifecycle::Active;
            let cfg = resolve_in(cx.tree, &cfg_seat)?;
            let new_clone = if revived.is_empty() {
                let id: CloneId = reserved.get_or_mint("clone:0");
                let path = layout::clone_dir(
                    &live,
                    &unique_slug(&f.rec.name, id.suffix6(), &BTreeSet::new()),
                )
                .as_str()
                .to_owned();
                Some((id, path))
            } else {
                None
            };
            effects.extend(activation_effects(
                &f.rec,
                &f.ts.rec,
                &cfg,
                &revived,
                new_clone.as_ref().map(|(id, p)| (id, Some(p.as_str()))),
                f.ts.rec.lifecycle == Lifecycle::Dormant,
            ));
        }
        let mut relied_on = vec![rev_of(f.rec.id.clone(), f.rec.rev)];
        if let Some((effect, graph)) = assign {
            effects.push(effect);
            relied_on.push(graph);
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings: vec![],
            repair_required: None,
            summary: format!("resurrect seat {}", f.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: SeatResurrectArgs = parse_args(args).map_err(mm)?;
        let id = grammar::resolve_seat(&cx.tree, &a.seat, Scope::Retired).map_err(mm)?;
        let f = read_seat(&cx.tree, &id).map_err(mm)?;
        ensure_ts_live(&f.ts).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        let action = f.rec.retired.as_ref().and_then(|r| r.action.clone());
        let set = retired_by(&cx.tree, action.as_ref()).map_err(mm)?;
        let mut acc = Acc::default();
        let active = a.active || first_seat::forces_active(&plan.effects, &id);
        let revived_any = do_resurrect_seat(cx, &id, active, &set, &mut acc)?;
        if active {
            let new_clone = (!revived_any)
                .then(|| plan.reserved.require::<CloneId>("clone:0"))
                .transpose()?;
            activate_resurrected_seat(cx, &id, new_clone)?;
        }
        first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;
        let mut comp = toml::Table::new();
        if let Some(a) = &action {
            push_toml_str(&mut comp, "resurrects", a.as_str());
        }
        write_action(cx, &act, ActionKind::Resurrect, acc, comp)?;
        Ok(Applied {
            summary: format!("resurrect seat {}", f.rec.name),
            action: Some(act),
        })
    }
}
