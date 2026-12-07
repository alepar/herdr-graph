//! Clone organizational kinds: `clone add`, `clone retire`, `clone purge`.
use super::grammar::{self, Scope, flag, positional};
use super::helpers::{
    Acc, SeatFacts, clone_slug_for, do_retire_seat, live_seat, mechanism, mm, new_clone_record,
    open_clone_effects, parse_args, read_seat, rev_of, write_action,
};
use super::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use super::managers::reparent::reparent_effects;
use super::seat_kinds::seat_retire_effects;
use super::types::{Plan, PlanEffect, Reserved};
use crate::daemon::registry::CallerInfo;
use crate::model::action::ActionKind;
use crate::model::change::RequestKind;
use crate::model::clone::CloneRecord;
use crate::model::common::{CloneLifecycle, Lifecycle, Retirement};
use crate::model::effective::resolve_in;
use crate::model::{ActionId, CloneId};
use crate::ports::store::ObjectLocation;
use crate::store::layout;
use crate::store::record::read_toml;
use crate::store::tree::TreeRead;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct CloneAddArgs {
    seat: String,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct CloneRef {
    clone: String,
}

pub(crate) struct CloneAdd;
impl OrgKind for CloneAdd {
    fn kind(&self) -> RequestKind {
        RequestKind::CloneAdd
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("clone", "add")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let s = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("clone add <seat> [--name n]".into()))?;
        Ok(json!({ "seat": s, "name": flag(words, "--name") }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: CloneAddArgs = parse_args(args)?;
        let f = live_seat(cx.tree, &a.seat)?;
        let id: CloneId = reserved.get_or_mint("clone:0");
        let name = a.name.unwrap_or_else(|| f.rec.name.clone());
        let slug = clone_slug_for(cx.tree, &f.loc.folder, &name, &id)?;
        let mut effects = vec![PlanEffect::new(
            "clone.add",
            id.clone(),
            json!({ "seat": f.rec.id, "name": name, "path": layout::clone_dir(&f.loc.folder, &slug).as_str() }),
        )];
        if f.rec.lifecycle == Lifecycle::Active {
            let cfg = resolve_in(cx.tree, &f.rec)?;
            effects.extend(open_clone_effects(&id, &f.rec.id, &cfg));
        }
        Ok(PlanBody {
            effects,
            relied_on: vec![rev_of(f.rec.id.clone(), f.rec.rev)],
            warnings: vec![],
            repair_required: None,
            summary: format!("add clone {name} to seat {}", f.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: CloneAddArgs = parse_args(args).map_err(mm)?;
        let f = live_seat(&cx.tree, &a.seat).map_err(mm)?;
        let id: CloneId = plan.reserved.require("clone:0")?;
        let name = a.name.unwrap_or_else(|| f.rec.name.clone());
        let slug = clone_slug_for(&cx.tree, &f.loc.folder, &name, &id).map_err(mm)?;
        let mut clone = new_clone_record(&f.rec.id, &name, id);
        cx.tree.put_record(
            layout::clone_record(&layout::clone_dir(&f.loc.folder, &slug)),
            &mut clone,
        )?;
        if f.rec.lifecycle == Lifecycle::Active {
            let mut seat = f.rec.clone();
            seat.activation.last_op = Some(cx.op.clone());
            cx.tree.put_record(f.loc.record_path.clone(), &mut seat)?;
        }
        Ok(Applied {
            summary: format!("add clone {name} to seat {}", f.rec.name),
            action: None,
        })
    }
}

pub(crate) struct CloneRetire;
struct CloneFacts {
    seat: SeatFacts,
    clone: CloneRecord,
    clone_loc: ObjectLocation,
    last_of_active_seat: bool,
}
impl CloneRetire {
    fn facts(tree: &dyn TreeRead, clone_ref: &str) -> Result<CloneFacts, PlanError> {
        let id = grammar::resolve_clone(tree, clone_ref, Scope::Live)?;
        let loc = layout::locate(tree, &id.to_any())?
            .ok_or_else(|| PlanError::Invalid(format!("no clone {id}")))?;
        let clone = read_toml::<CloneRecord>(tree, &loc.record_path)?
            .ok_or_else(|| PlanError::Invalid(format!("no clone {id}")))?;
        if clone.lifecycle == CloneLifecycle::Retired {
            return Err(PlanError::Invalid(format!("clone {id} is already retired")));
        }
        let seat = read_seat(tree, &clone.seat)?;
        if seat.rec.lifecycle == Lifecycle::Retired {
            return Err(PlanError::Invalid(format!(
                "seat {} is retired",
                seat.rec.id
            )));
        }
        let last_of_active_seat = seat.rec.lifecycle == Lifecycle::Active
            && seat.active_clones().all(|(_, c)| c.id == clone.id);
        Ok(CloneFacts {
            seat,
            clone,
            clone_loc: loc,
            last_of_active_seat,
        })
    }
}
impl OrgKind for CloneRetire {
    fn kind(&self) -> RequestKind {
        RequestKind::CloneRetire
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("clone", "retire")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let c =
            positional(words, 0).ok_or_else(|| PlanError::Usage("clone retire <clone>".into()))?;
        Ok(json!({ "clone": c }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: CloneRef = parse_args(args)?;
        let f = Self::facts(cx.tree, &a.clone)?;
        let _act: ActionId = reserved.get_or_mint("act");
        let seat = &f.seat.rec;
        let mut effects = vec![PlanEffect::new(
            "clone.retire",
            f.clone.id.clone(),
            json!({ "seat": seat.id, "name": f.clone.name }),
        )];
        let mut warnings = Vec::new();
        let mut relied_on = vec![rev_of(f.clone.id.clone(), f.clone.rev)];
        if seat.lifecycle == Lifecycle::Active {
            effects.push(PlanEffect::new(
                "runtime.close_pane",
                f.clone.id.clone(),
                json!({ "seat": seat.id }),
            ));
        }
        if f.last_of_active_seat {
            relied_on.push(rev_of(seat.id.clone(), seat.rev));
            effects.extend(seat_retire_effects(cx.tree, &f.seat, true)?);
            effects.extend(reparent_effects(cx.tree, std::slice::from_ref(&seat.id))?);
            warnings.push(format!(
                "retiring the last clone closes the tab and retires seat {}; consider 'seat deactivate {}'",
                seat.name, seat.name
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings,
            repair_required: None,
            summary: format!("retire clone {}", f.clone.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: CloneRef = parse_args(args).map_err(mm)?;
        let f = Self::facts(&cx.tree, &a.clone).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        let mech = mechanism(cx);
        let mut acc = Acc::default();
        if f.last_of_active_seat {
            // The induced seat retirement retires every active clone, this one included.
            do_retire_seat(cx, &f.seat.rec.id, &act, mech, &mut acc, true)?;
        } else {
            let mut c = f.clone.clone();
            c.lifecycle = CloneLifecycle::Retired;
            crate::threads::assignment::clear_restore_on_retire(&mut c);
            c.retired = Some(Retirement {
                op: cx.op.clone(),
                action: Some(act.clone()),
                at: cx.now,
                mechanism: mech,
            });
            cx.tree
                .put_record(f.clone_loc.record_path.clone(), &mut c)?;
            acc.retired.push(c.id.to_any());
            acc.changed(c.id.to_any(), "active", "retired");
            if f.seat.rec.lifecycle == Lifecycle::Active {
                let mut seat = f.seat.rec.clone();
                seat.activation.last_op = Some(cx.op.clone());
                cx.tree
                    .put_record(f.seat.loc.record_path.clone(), &mut seat)?;
            }
        }
        write_action(cx, &act, ActionKind::Retire, acc, toml::Table::new())?;
        Ok(Applied {
            summary: format!("retire clone {}", f.clone.name),
            action: Some(act),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// clone purge (spec §14.1-3): ends a retired clone's undo window
// ---------------------------------------------------------------------------------------------

pub(crate) struct ClonePurge;
impl ClonePurge {
    /// The clone and its location; it must be retired and not already a tombstone.
    fn facts(
        tree: &dyn TreeRead,
        clone_ref: &str,
    ) -> Result<(CloneRecord, ObjectLocation), PlanError> {
        let id = match CloneId::parse(clone_ref) {
            Ok(id) => id,
            Err(_) => match grammar::resolve_clone(tree, clone_ref, Scope::Retired) {
                Ok(id) => id,
                // A live clone of that name gets the "retire it first" refusal below.
                Err(e) => grammar::resolve_clone(tree, clone_ref, Scope::Live).map_err(|_| e)?,
            },
        };
        let loc = layout::locate(tree, &id.to_any())?
            .ok_or_else(|| PlanError::Invalid(format!("no clone {id}")))?;
        let clone = read_toml::<CloneRecord>(tree, &loc.record_path)?
            .ok_or_else(|| PlanError::Invalid(format!("no clone {id}")))?;
        if clone.lifecycle != CloneLifecycle::Retired {
            return Err(PlanError::Invalid(format!(
                "clone {id} is not retired; retire it first"
            )));
        }
        if clone.is_tombstone() {
            return Err(PlanError::Invalid(format!("clone {id} is already purged")));
        }
        Ok((clone, loc))
    }
}
impl OrgKind for ClonePurge {
    fn kind(&self) -> RequestKind {
        RequestKind::ClonePurge
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("clone", "purge")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let c =
            positional(words, 0).ok_or_else(|| PlanError::Usage("clone purge <clone>".into()))?;
        Ok(json!({ "clone": c }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        _: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: CloneRef = parse_args(args)?;
        let (clone, _) = Self::facts(cx.tree, &a.clone)?;
        let tombstone = match crate::threads::assignment::purge_tombstone(
            &clone,
            clone.key_reservation.as_ref().map(|r| r.key.as_str()),
        ) {
            Some(t) => match t.seat_intent {
                Some(crate::model::clone::SeatIntent::ReleaseKey { .. }) => "release_key",
                _ => "finalize",
            },
            None => "none",
        };
        Ok(PlanBody {
            effects: vec![PlanEffect::new(
                "clone.purge",
                clone.id.clone(),
                json!({ "seat": clone.threads_seat, "name": clone.name, "tombstone": tombstone }),
            )],
            relied_on: vec![rev_of(clone.id.clone(), clone.rev)],
            warnings: vec![format!(
                "purging clone {} ends its undo window; it cannot be restored",
                clone.name
            )],
            repair_required: None,
            summary: format!("purge clone {}", clone.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        _: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: CloneRef = parse_args(args).map_err(mm)?;
        let (clone, loc) = Self::facts(&cx.tree, &a.clone).map_err(mm)?;
        match crate::threads::assignment::purge_tombstone(
            &clone,
            clone.key_reservation.as_ref().map(|r| r.key.as_str()),
        ) {
            Some(mut t) => cx.tree.put_record(loc.record_path.clone(), &mut t)?,
            None => cx.tree.delete_file(&loc.record_path),
        }
        Ok(Applied {
            summary: format!("purge clone {}", clone.name),
            action: None,
        })
    }
}
