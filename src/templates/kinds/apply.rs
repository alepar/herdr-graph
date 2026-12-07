use super::common::{
    create_effects, create_member_seat, created_object, reserved_id, resolve_application,
    resolve_template, seat_ids_of, seat_owner, str_array, withdrawal_effects,
};
use super::edit::detach_seat;
use crate::daemon::registry::CallerInfo;
use crate::model::action::{ActionKind, AffectedObject};
use crate::model::application::{ApplicationRecord, CreatedBy, Reuse};
use crate::model::change::{ReliedOn, RequestKind};
use crate::model::common::{AppLifecycle, Lifecycle, RetireMechanism, Retirement};
use crate::model::effective::resolve_member_in;
use crate::model::seat::SeatRecord;
use crate::model::template::{Startup, TemplateKind, TemplateRecord};
use crate::model::{ActionId, AnyId, AppId, CloneId, MemberId, SCHEMA_VERSION, SeatId};
use crate::plan::core_kinds::{
    Acc, SeatFacts, TsInfo, do_retire_seat, ensure_ts_live, lc_value, mechanism, mm, parse_args,
    read_seat, read_ts, rev_of, write_action,
};
use crate::plan::grammar::{self, Scope, flag, flag_values, positional};
use crate::plan::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use crate::plan::managers::first_seat;
use crate::plan::managers::reparent::reparent_effects;
use crate::plan::types::{Plan, PlanEffect, Reserved};
use crate::store::layout;
use crate::templates::seat_definitions::template_dependencies;
use crate::templates::structure::{member_seat_record, read_record_by_id};
use crate::templates::withdrawal::withdraw_plan;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct ApplyArgs {
    template: String,
    teamspace: String,
    name: String,
    #[serde(default)]
    reuse: BTreeMap<String, String>,
}

struct HydratePlan {
    tpl: TemplateRecord,
    deps: Vec<ReliedOn>,
    ts: TsInfo,
    /// Members mapped to an existing seat.
    reused: BTreeMap<MemberId, SeatFacts>,
}

fn hydrate_facts(
    tree: &dyn crate::store::tree::TreeRead,
    a: &ApplyArgs,
) -> Result<HydratePlan, PlanError> {
    let (_, tpl) = resolve_template(tree, &a.template)?;
    if tpl.kind != TemplateKind::Team {
        return Err(PlanError::Invalid(
            "application apply requires a team template".into(),
        ));
    }
    let deps = template_dependencies(tree, &tpl)?;
    let ts_id = grammar::resolve_teamspace(tree, &a.teamspace, Scope::Live)?;
    let ts = read_ts(tree, &ts_id)?;
    ensure_ts_live(&ts)?;
    if a.name.trim().is_empty() {
        return Err(PlanError::Usage(
            "application apply needs a non-empty --name".into(),
        ));
    }
    if layout::list_applications(tree)?
        .iter()
        .any(|(_, x)| x.name == a.name && x.lifecycle == AppLifecycle::Active)
    {
        return Err(PlanError::Invalid(format!(
            "an application named {:?} is already active",
            a.name
        )));
    }
    let mut reused = BTreeMap::new();
    for (mem, seat_ref) in &a.reuse {
        let mem =
            MemberId::parse(mem).map_err(|e| PlanError::Invalid(format!("--reuse {mem}: {e}")))?;
        if !tpl.members.iter().any(|m| m.id == mem) {
            return Err(PlanError::Invalid(format!(
                "--reuse: {mem} is not a member of template {}",
                tpl.name
            )));
        }
        let seat_id = grammar::resolve_seat(tree, seat_ref, Scope::Live)?;
        let f = read_seat(tree, &seat_id)?;
        if f.rec.lifecycle == Lifecycle::Retired {
            return Err(PlanError::Invalid(format!(
                "--reuse: seat {seat_id} is retired"
            )));
        }
        if reused.values().any(|x: &SeatFacts| x.rec.id == seat_id) {
            return Err(PlanError::Invalid(format!(
                "--reuse: seat {seat_id} is mapped to two members"
            )));
        }
        reused.insert(mem, f);
    }
    Ok(HydratePlan {
        tpl,
        deps,
        ts,
        reused,
    })
}

pub(super) struct ApplicationApply;
impl OrgKind for ApplicationApply {
    fn kind(&self) -> RequestKind {
        RequestKind::ApplicationApply
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("application", "apply")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = || {
            PlanError::Usage("application apply <template> --teamspace <ts> --name <app-name> [--reuse <mem>=<seat>]…".into())
        };
        let tpl = positional(words, 0).ok_or_else(usage)?;
        let ts = flag(words, "--teamspace").ok_or_else(usage)?;
        let name = flag(words, "--name").ok_or_else(usage)?;
        let mut reuse = BTreeMap::new();
        for pair in flag_values(words, "--reuse") {
            let (m, s) = pair.split_once('=').ok_or_else(|| {
                PlanError::Usage(format!("--reuse expects <mem>=<seat>, got {pair:?}"))
            })?;
            if reuse.insert(m.to_owned(), s.to_owned()).is_some() {
                return Err(PlanError::Usage(format!("--reuse names member {m} twice")));
            }
        }
        Ok(json!({ "template": tpl, "teamspace": ts, "name": name, "reuse": reuse }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: ApplyArgs = parse_args(args)?;
        let h = hydrate_facts(cx.tree, &a)?;
        let graph = layout::read_graph(cx.tree)?;
        let app: AppId = reserved.get_or_mint("app");
        let _act: ActionId = reserved.get_or_mint("act");
        let mut effects = vec![PlanEffect::new(
            "application.create",
            app.clone(),
            json!({ "name": a.name, "template": h.tpl.id, "teamspace": h.ts.rec.id,
                "seat_templates": &h.deps }),
        )];
        let mut relied_on = vec![
            rev_of(h.tpl.id.clone(), h.tpl.rev),
            rev_of(h.ts.rec.id.clone(), h.ts.rec.rev),
        ];
        relied_on.extend(h.deps.iter().cloned());
        let mut activated = BTreeSet::new();
        // The first member (in template order) that is created, not reused, is the node manager candidate.
        let first: Option<SeatId> = h
            .tpl
            .members
            .iter()
            .find(|m| !h.reused.contains_key(&m.id))
            .map(|m| reserved.get_or_mint(&format!("seat:{}", m.id)));
        let assign = first_seat::assignment(cx.tree, first.as_ref())?;
        for m in &h.tpl.members {
            if let Some(f) = h.reused.get(&m.id) {
                let from = seat_owner(cx.tree, &f.rec)?.map(|o| o.id);
                effects.push(PlanEffect::new(
                    "application.reuse",
                    app.clone(),
                    json!({ "member": m.id, "seat": f.rec.id, "from": from }),
                ));
                relied_on.push(rev_of(f.rec.id.clone(), f.rec.rev));
                continue;
            }
            let seat: SeatId = reserved.get_or_mint(&format!("seat:{}", m.id));
            let force_active = assign.is_some() && first.as_ref() == Some(&seat);
            let clone: Option<CloneId> = (m.startup == Startup::Active || force_active)
                .then(|| reserved.get_or_mint(&format!("clone:{}", m.id)));
            let stand_in = member_seat_record(seat.clone(), &h.tpl.id, m, &h.ts.rec.id, &app);
            let cfg =
                resolve_member_in(cx.tree, &graph.defaults, Some(&h.tpl), Some(m), &stand_in)?;
            effects.extend(create_effects(
                &h.tpl.id,
                m,
                &app,
                &h.ts,
                &seat,
                clone.as_ref(),
                &cfg,
                &mut activated,
                force_active,
            ));
        }
        if let Some((effect, graph_rev)) = assign {
            effects.push(effect);
            relied_on.push(graph_rev);
        }
        for r in &h.tpl.relationships {
            effects.push(PlanEffect::new(
                "participation.contribute",
                app.clone(),
                json!({ "thread": r.thread, "kind": "thread_participation" }),
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings: vec![],
            repair_required: None,
            summary: format!("apply template {} as {}", h.tpl.name, a.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: ApplyArgs = parse_args(args).map_err(mm)?;
        let h = hydrate_facts(&cx.tree, &a).map_err(mm)?;
        let app_id: AppId = reserved_id(plan, "app")?;
        let act: ActionId = reserved_id(plan, "act")?;
        let mut acc = Acc::default();
        let mut member_map = BTreeMap::new();
        let mut reused = Vec::new();
        let mut reused_ids = Vec::new();
        for m in &h.tpl.members {
            if let Some(f) = h.reused.get(&m.id) {
                // Reuse is recorded on both sides: here with the providing application, and on the provider.
                let owner = seat_owner(&cx.tree, &f.rec).map_err(MutationError::Store)?;
                reused.push(Reuse {
                    seat: f.rec.id.clone(),
                    from: owner.as_ref().map(|o| o.id.clone()),
                });
                if let Some(o) = owner {
                    let (oloc, mut orec) =
                        read_record_by_id::<ApplicationRecord>(&cx.tree, &o.id.to_any())?
                            .ok_or_else(|| {
                                MutationError::Bug(format!("application {} vanished", o.id))
                            })?;
                    if !orec.reused.iter().any(|r| r.seat == f.rec.id) {
                        orec.reused.push(Reuse {
                            seat: f.rec.id.clone(),
                            from: Some(o.id.clone()),
                        });
                        cx.tree.put_record(oloc.record_path, &mut orec)?;
                    }
                }
                let (sloc, mut srec) =
                    read_record_by_id::<SeatRecord>(&cx.tree, &f.rec.id.to_any())?
                        .ok_or_else(|| MutationError::Bug(format!("seat {} vanished", f.rec.id)))?;
                if !srec.applications.contains(&app_id) {
                    srec.applications.push(app_id.clone());
                    cx.tree.put_record(sloc.record_path, &mut srec)?;
                }
                member_map.insert(m.id.clone(), f.rec.id.clone());
                reused_ids.push(f.rec.id.to_any());
                continue;
            }
            let seat: SeatId = reserved_id(plan, &format!("seat:{}", m.id))?;
            let force_active = first_seat::forces_active(&plan.effects, &seat);
            let clone: Option<CloneId> = if m.startup == Startup::Active || force_active {
                Some(reserved_id(plan, &format!("clone:{}", m.id))?)
            } else {
                None
            };
            create_member_seat(
                cx,
                &h.tpl,
                m,
                &app_id,
                &h.ts.rec.id,
                &seat,
                clone.as_ref(),
                &mut acc,
                force_active,
            )?;
            member_map.insert(m.id.clone(), seat);
        }
        let mut app = ApplicationRecord {
            schema: SCHEMA_VERSION,
            id: app_id.clone(),
            rev: 0,
            name: a.name.clone(),
            template: h.tpl.id.clone(),
            teamspace: h.ts.rec.id.clone(),
            lifecycle: AppLifecycle::Active,
            retired: None,
            member_map,
            additions: vec![],
            exclusions: vec![],
            reused,
            contributions: crate::model::application::Contributions {
                relationships: h.tpl.relationships.clone(),
            },
            created_by: CreatedBy {
                op: cx.op.clone(),
                action: act.clone(),
            },
        };
        cx.tree
            .put_record(layout::application_record(&app_id), &mut app)?;
        created_object(&mut acc, app_id.to_any(), "active");
        first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;

        let created: Vec<AnyId> = std::iter::once(app_id.to_any())
            .chain(seat_ids_of(&acc, true))
            .chain(seat_ids_of(&acc, false))
            .collect();
        let mut comp = toml::Table::new();
        comp.insert(
            "application".into(),
            toml::Value::String(app_id.to_string()),
        );
        comp.insert(
            "created".into(),
            str_array(created.iter().map(|i| i.as_str())),
        );
        comp.insert(
            "reused".into(),
            str_array(reused_ids.iter().map(|i| i.as_str())),
        );
        let rels: Vec<toml::Value> = h
            .tpl
            .relationships
            .iter()
            .filter_map(|r| toml::Value::try_from(r).ok())
            .collect();
        comp.insert("relationships_added".into(), toml::Value::Array(rels));
        write_action(cx, &act, ActionKind::Hydrate, acc, comp)?;
        Ok(Applied {
            summary: format!("apply template {} as {}", h.tpl.name, a.name),
            action: Some(act),
        })
    }
}

#[derive(Deserialize)]
struct RetireArgs {
    application: String,
}

pub(super) struct ApplicationRetire;
impl OrgKind for ApplicationRetire {
    fn kind(&self) -> RequestKind {
        RequestKind::ApplicationRetire
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("application", "retire")]
    }
    fn parse(&self, words: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let app = positional(words, 0)
            .ok_or_else(|| PlanError::Usage("application retire <application>".into()))?;
        Ok(json!({ "application": app }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: RetireArgs = parse_args(args)?;
        let (_, app) = resolve_application(cx.tree, &a.application)?;
        let _act: ActionId = reserved.get_or_mint("act");
        let preview = withdraw_plan(cx.tree, &app)?;
        let mut effects = vec![PlanEffect::new(
            "application.retire",
            app.id.clone(),
            json!({ "name": app.name, "template": app.template }),
        )];
        let mut relied_on = vec![rev_of(app.id.clone(), app.rev)];
        for seat in &preview.retire {
            effects.extend(withdrawal_effects(cx.tree, seat, &app.id)?);
            if let Some((_, s)) = read_record_by_id::<SeatRecord>(cx.tree, &seat.to_any())? {
                relied_on.push(rev_of(s.id.clone(), s.rev));
            }
        }
        effects.extend(reparent_effects(cx.tree, &preview.retire)?);
        for (seat, why) in &preview.keep {
            let name = read_record_by_id::<SeatRecord>(cx.tree, &seat.to_any())?
                .map(|(_, s)| s.name)
                .unwrap_or_default();
            effects.push(PlanEffect::new(
                "seat.keep",
                seat.clone(),
                json!({ "name": name, "reason": why }),
            ));
        }
        for r in &preview.relationships_removed {
            effects.push(PlanEffect::new(
                "participation.withdraw",
                app.id.clone(),
                json!({ "thread": r.thread, "kind": "thread_participation" }),
            ));
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings: vec![],
            repair_required: preview.repair_required,
            summary: format!("retire application {}", app.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: RetireArgs = parse_args(args).map_err(mm)?;
        let (loc, mut app) = resolve_application(&cx.tree, &a.application).map_err(mm)?;
        let act: ActionId = reserved_id(plan, "act")?;
        let preview = withdraw_plan(&cx.tree, &app)?;
        let mut acc = Acc {
            retiring: preview.retire.iter().cloned().collect(),
            ..Acc::default()
        };
        for seat in &preview.retire {
            do_retire_seat(
                cx,
                seat,
                &act,
                RetireMechanism::ApplicationWithdrawal,
                &mut acc,
                false,
            )?;
        }
        for (seat, _) in &preview.keep {
            detach_seat(cx, seat, &app.id)?;
        }
        let removed: Vec<toml::Value> = preview
            .relationships_removed
            .iter()
            .filter_map(|r| toml::Value::try_from(r).ok())
            .collect();
        let kept: Vec<toml::Value> = preview
            .keep
            .iter()
            .map(|(s, why)| {
                let mut t = toml::Table::new();
                t.insert("seat".into(), toml::Value::String(s.to_string()));
                t.insert("reason".into(), toml::Value::String(why.clone()));
                toml::Value::Table(t)
            })
            .collect();
        app.lifecycle = AppLifecycle::Retired;
        app.retired = Some(Retirement {
            op: cx.op.clone(),
            action: Some(act.clone()),
            at: cx.now,
            mechanism: mechanism(cx),
        });
        app.contributions.relationships.clear();
        cx.tree.put_record(loc.record_path, &mut app)?;
        acc.retired.insert(0, app.id.to_any());
        acc.affected.insert(
            0,
            AffectedObject {
                object: app.id.to_any(),
                before: Some(lc_value("active")),
                after: Some(lc_value("retired")),
            },
        );
        let mut comp = toml::Table::new();
        comp.insert(
            "application".into(),
            toml::Value::String(app.id.to_string()),
        );
        comp.insert(
            "retired".into(),
            str_array(preview.retire.iter().map(|s| s.as_str())),
        );
        comp.insert("kept".into(), toml::Value::Array(kept));
        comp.insert("relationships_removed".into(), toml::Value::Array(removed));
        write_action(cx, &act, ActionKind::ApplicationRetire, acc, comp)?;
        Ok(Applied {
            summary: format!("retire application {}", app.name),
            action: Some(act),
        })
    }
}
