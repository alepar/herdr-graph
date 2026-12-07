//! Teamspace organizational kinds: `teamspace create`, `teamspace retire`, `teamspace resurrect`.
use super::grammar::{self, Scope, flag, has, positional};
use super::helpers::{
    Acc, absent, activate_resurrected_seat, activation_effects, basename, do_resurrect_seat,
    do_resurrect_teamspace, do_retire_teamspace, mechanism, mm, parse_args, push_toml_str, read_ts,
    retired_by, retired_with, rev_of, revivable_clones, seat_slug_for, write_action,
};
use super::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use super::managers::first_seat;
use super::managers::reparent::reparent_effects;
use super::types::{Plan, PlanEffect, Reserved};
use crate::daemon::registry::CallerInfo;
use crate::model::action::ActionKind;
use crate::model::change::RequestKind;
use crate::model::common::{CloneLifecycle, Lifecycle, Retirement};
use crate::model::effective::resolve_in;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{ActionId, CloneId, SCHEMA_VERSION, SeatId, TeamspaceId};
use crate::store::layout;
use crate::store::slug::unique_slug;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Deserialize)]
struct TeamspaceCreateArgs {
    name: String,
    #[serde(default)]
    project_repo: Option<String>,
    #[serde(default)]
    active: bool,
}

#[derive(Deserialize)]
struct TeamspaceRef {
    teamspace: String,
}

pub(crate) struct TeamspaceCreate;
impl OrgKind for TeamspaceCreate {
    fn kind(&self) -> RequestKind {
        RequestKind::TeamspaceCreate
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("teamspace", "create")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let name = positional(words, 0).ok_or_else(|| {
            PlanError::Usage("teamspace create <name> [--project-repo <path>] [--active]".into())
        })?;
        Ok(
            json!({ "name": name, "project_repo": flag(words, "--project-repo"), "active": has(words, "--active") }),
        )
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: TeamspaceCreateArgs = parse_args(args)?;
        let id: TeamspaceId = reserved.get_or_mint("teamspace");
        let taken = layout::taken_slugs(cx.tree, &layout::teamspaces_root())?;
        let slug = unique_slug(&a.name, id.suffix6(), &taken);
        let path = layout::teamspace_dir(&slug);
        let lifecycle = if a.active { "active" } else { "dormant" };
        let mut effects = vec![PlanEffect::new(
            "teamspace.create",
            id.clone(),
            json!({ "name": a.name, "path": path.as_str(), "lifecycle": lifecycle, "project_repo": a.project_repo }),
        )];
        if a.active {
            effects.push(PlanEffect::new(
                "runtime.open_workspace",
                id,
                json!({ "name": a.name }),
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on: vec![],
            warnings: vec![],
            repair_required: None,
            summary: format!("create teamspace {}", a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: TeamspaceCreateArgs = parse_args(args).map_err(mm)?;
        let id: TeamspaceId = plan.reserved.require("teamspace")?;
        let taken = layout::taken_slugs(&cx.tree, &layout::teamspaces_root())?;
        let dir = layout::teamspace_dir(&unique_slug(&a.name, id.suffix6(), &taken));
        let mut rec = TeamspaceRecord {
            schema: SCHEMA_VERSION,
            id,
            rev: 0,
            name: a.name.clone(),
            name_history: vec![],
            lifecycle: if a.active {
                Lifecycle::Active
            } else {
                Lifecycle::Dormant
            },
            retired: None,
            runtime: absent(),
            project_repo: a.project_repo.map(PathBuf::from),
            default_manager: None,
            channel: Default::default(),
        };
        cx.tree
            .put_record(layout::teamspace_record(&dir), &mut rec)?;
        Ok(Applied {
            summary: format!("create teamspace {}", a.name),
            action: None,
        })
    }
}

pub(crate) struct TeamspaceRetire;
impl OrgKind for TeamspaceRetire {
    fn kind(&self) -> RequestKind {
        RequestKind::TeamspaceRetire
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("teamspace", "retire")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let ts = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("teamspace retire <teamspace>".into()))?;
        Ok(json!({ "teamspace": ts }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: TeamspaceRef = parse_args(args)?;
        let id = grammar::resolve_teamspace(cx.tree, &a.teamspace, Scope::Live)?;
        let ts = read_ts(cx.tree, &id)?;
        if ts.rec.lifecycle == Lifecycle::Retired {
            return Err(PlanError::Invalid(format!(
                "teamspace {id} is already retired"
            )));
        }
        let _act: ActionId = reserved.get_or_mint("act");
        let archive = layout::archived_teamspace_dir(basename(&ts.loc.folder), &id);
        let mut effects = vec![PlanEffect::new(
            "teamspace.retire",
            id.clone(),
            json!({ "name": ts.rec.name, "path_from": ts.loc.folder.as_str(), "path_to": archive.as_str() }),
        )];
        let mut relied_on = vec![rev_of(id.clone(), ts.rec.rev)];
        let mut retiring = Vec::new();
        for (loc, seat) in layout::list_seats(cx.tree, &ts.loc.folder)? {
            if seat.lifecycle == Lifecycle::Retired {
                continue;
            }
            retiring.push(seat.id.clone());
            effects.push(PlanEffect::new(
                "seat.retire",
                seat.id.clone(),
                json!({ "name": seat.name }),
            ));
            relied_on.push(rev_of(seat.id.clone(), seat.rev));
            for (_, c) in layout::list_clones(cx.tree, &loc.folder)? {
                if c.lifecycle == CloneLifecycle::Active {
                    effects.push(PlanEffect::new(
                        "clone.retire",
                        c.id.clone(),
                        json!({ "seat": seat.id, "name": c.name }),
                    ));
                }
            }
        }
        if ts.rec.lifecycle == Lifecycle::Active {
            effects.push(PlanEffect::new(
                "runtime.close_workspace",
                id,
                json!({ "name": ts.rec.name }),
            ));
        }
        effects.extend(reparent_effects(cx.tree, &retiring)?);
        let mut warnings = Vec::new();
        if crate::plan::release::is_adopted(cx.tree, &ts.rec.id.to_any())? {
            warnings.push(format!(
                "teamspace {} was adopted: retire CLOSES the entire Herdr workspace (including unadopted tabs); to stop managing it without closing anything, use `herdr-graph plan teamspace release {}` instead",
                ts.rec.name, ts.rec.name
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings,
            repair_required: None,
            summary: format!("retire teamspace {}", ts.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: TeamspaceRef = parse_args(args).map_err(mm)?;
        let id = grammar::resolve_teamspace(&cx.tree, &a.teamspace, Scope::Live).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        let ts = read_ts(&cx.tree, &id).map_err(mm)?;
        let mech = mechanism(cx);
        let mut acc = Acc::default();
        let seats = layout::list_seats(&cx.tree, &ts.loc.folder)?;
        acc.retiring = seats
            .iter()
            .filter(|(_, s)| s.lifecycle != Lifecycle::Retired)
            .map(|(_, s)| s.id.clone())
            .collect();
        let seat_ids: Vec<SeatId> = seats.into_iter().map(|(_, s)| s.id).collect();
        do_retire_teamspace(cx, &ts, &seat_ids, &act, mech, &mut acc)?;
        let summary = format!("retire teamspace {}", ts.rec.name);
        write_action(cx, &act, ActionKind::Retire, acc, toml::Table::new())?;
        Ok(Applied {
            summary,
            action: Some(act),
        })
    }
}

pub(crate) struct TeamspaceResurrect;
impl OrgKind for TeamspaceResurrect {
    fn kind(&self) -> RequestKind {
        RequestKind::TeamspaceResurrect
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("teamspace", "resurrect")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let ts = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("teamspace resurrect <teamspace>".into()))?;
        Ok(json!({ "teamspace": ts }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: TeamspaceRef = parse_args(args)?;
        let id = grammar::resolve_teamspace(cx.tree, &a.teamspace, Scope::Retired)?;
        let ts = read_ts(cx.tree, &id)?;
        if ts.rec.lifecycle != Lifecycle::Retired {
            return Err(PlanError::Invalid(format!("teamspace {id} is not retired")));
        }
        if ts.rec.retired.as_ref().is_some_and(Retirement::released) {
            return Err(PlanError::Invalid(format!(
                "teamspace {} was released; adopt its workspace again with `teamspace adopt`",
                ts.rec.name
            )));
        }
        let _act: ActionId = reserved.get_or_mint("act");
        let action = ts.rec.retired.as_ref().and_then(|r| r.action.clone());
        let set = retired_by(cx.tree, action.as_ref())?;
        let taken = layout::taken_slugs(cx.tree, &layout::teamspaces_root())?;
        let live = layout::teamspace_dir(&unique_slug(&ts.rec.name, id.suffix6(), &taken));
        let mut effects = vec![PlanEffect::new(
            "teamspace.resurrect",
            id.clone(),
            json!({ "name": ts.rec.name, "to": "dormant", "path_from": ts.loc.folder.as_str(), "path_to": live.as_str() }),
        )];
        let mut revived_seats = Vec::new();
        for (loc, seat) in layout::list_seats(cx.tree, &ts.loc.folder)? {
            if seat.lifecycle == Lifecycle::Retired
                && retired_with(
                    &set,
                    action.as_ref(),
                    &seat.id.to_any(),
                    seat.retired.as_ref(),
                )
            {
                revived_seats.push((loc, seat));
            }
        }
        // The first seat resurrected (listing order) is the node manager candidate.
        let assign = first_seat::assignment(cx.tree, revived_seats.first().map(|(_, s)| &s.id))?;
        let mut relied_on = vec![rev_of(id.clone(), ts.rec.rev)];
        for (loc, seat) in &revived_seats {
            let force_active = assign.is_some() && revived_seats[0].1.id == seat.id;
            effects.push(PlanEffect::new(
                "seat.resurrect",
                seat.id.clone(),
                json!({ "name": seat.name, "to": if force_active { "active" } else { "dormant" } }),
            ));
            let clones = layout::list_clones(cx.tree, &loc.folder)?;
            let mut revived = Vec::new();
            for (_, c) in revivable_clones(&clones, &set, action.as_ref()) {
                effects.push(PlanEffect::new(
                    "clone.resurrect",
                    c.id.clone(),
                    json!({ "seat": seat.id, "name": c.name }),
                ));
                revived.push(c.id.clone());
            }
            if force_active {
                let mut cfg_seat = seat.clone();
                cfg_seat.lifecycle = Lifecycle::Active;
                let cfg = resolve_in(cx.tree, &cfg_seat)?;
                let new_clone = if revived.is_empty() {
                    let cid: CloneId = reserved.get_or_mint("clone:0");
                    let seat_live = layout::seat_dir(
                        &live,
                        &seat_slug_for(cx.tree, &ts.loc.folder, &seat.name, &seat.id, None)?,
                    );
                    let path = layout::clone_dir(
                        &seat_live,
                        &unique_slug(&seat.name, cid.suffix6(), &BTreeSet::new()),
                    )
                    .as_str()
                    .to_owned();
                    Some((cid, path))
                } else {
                    None
                };
                effects.extend(activation_effects(
                    seat,
                    &ts.rec,
                    &cfg,
                    &revived,
                    new_clone.as_ref().map(|(id, p)| (id, Some(p.as_str()))),
                    true,
                ));
            }
        }
        if let Some((effect, graph)) = assign {
            effects.push(effect);
            relied_on.push(graph);
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings: vec![],
            repair_required: None,
            summary: format!("resurrect teamspace {}", ts.rec.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: TeamspaceRef = parse_args(args).map_err(mm)?;
        let id = grammar::resolve_teamspace(&cx.tree, &a.teamspace, Scope::Retired).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        let ts = read_ts(&cx.tree, &id).map_err(mm)?;
        let action = ts.rec.retired.as_ref().and_then(|r| r.action.clone());
        let set = retired_by(&cx.tree, action.as_ref()).map_err(mm)?;
        let seat_ids: Vec<SeatId> = layout::list_seats(&cx.tree, &ts.loc.folder)?
            .into_iter()
            .filter(|(_, s)| {
                s.lifecycle == Lifecycle::Retired
                    && retired_with(&set, action.as_ref(), &s.id.to_any(), s.retired.as_ref())
            })
            .map(|(_, s)| s.id)
            .collect();
        let mut acc = Acc::default();
        do_resurrect_teamspace(cx, &ts, false, &mut acc)?;
        for seat in seat_ids {
            let active = first_seat::forces_active(&plan.effects, &seat);
            let revived_any = do_resurrect_seat(cx, &seat, active, &set, &mut acc)?;
            if active {
                let new_clone = (!revived_any)
                    .then(|| plan.reserved.require::<CloneId>("clone:0"))
                    .transpose()?;
                activate_resurrected_seat(cx, &seat, new_clone)?;
            }
        }
        first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;
        let mut comp = toml::Table::new();
        if let Some(a) = &action {
            push_toml_str(&mut comp, "resurrects", a.as_str());
        }
        write_action(cx, &act, ActionKind::Resurrect, acc, comp)?;
        Ok(Applied {
            summary: format!("resurrect teamspace {}", ts.rec.name),
            action: Some(act),
        })
    }
}
