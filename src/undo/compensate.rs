//! The `undo` organizational kind (spec §6): previews and applies compensating operations. An undo is its
//! own action (`kind = undo`, `undoes = <act_>`); the original action's `undone_by` records the op.
use super::candidates::{is_undoable, read_action};
use super::preview::{
    Inverse, closes_caller, compute_restore, instructions_inverse, pointer_restores,
    read_application, read_clone, restore_preview, template_inverse,
};
use crate::daemon::registry::CallerInfo;
use crate::model::action::{ActionKind, ActionRecord};
use crate::model::application::ApplicationRecord;
use crate::model::change::RequestKind;
use crate::model::clone::CloneRecord;
use crate::model::common::{AppLifecycle, CloneLifecycle, Lifecycle, RetireMechanism};
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::template::Relationship;
use crate::model::{ActionId, AnyId, AppId, IdKind};
use crate::plan::grammar::positional;
use crate::plan::helpers::{
    Acc, activate_resurrected_seat, do_resurrect_seat, do_resurrect_teamspace, mm, parse_args,
    read_seat, read_ts, reject, restore_commit, rev_of, write_action,
};
use crate::plan::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use crate::plan::managers::apply_pointer_effects;
use crate::plan::types::{Plan, Reserved};
use crate::store::layout;
use crate::store::tree::TreeRead;
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// The undo kind. Hydration undo and template-edit undo run through the kinds that own those rules
/// (`application retire`, `template edit`), so they stay in step with them.
pub struct UndoKind {
    pub(crate) app_retire: Arc<dyn OrgKind>,
    pub(crate) template_edit: Arc<dyn OrgKind>,
    pub(crate) instructions: Arc<dyn OrgKind>,
}

#[derive(Deserialize)]
struct UndoArgs {
    act: String,
    #[serde(default)]
    caller_pane: Option<String>,
}

fn invalid(m: impl Into<String>) -> PlanError {
    PlanError::Invalid(m.into())
}

fn act_id(a: &UndoArgs) -> Result<ActionId, PlanError> {
    a.act
        .parse()
        .map_err(|e| PlanError::Usage(format!("undo <act>: {e}")))
}

/// The action to undo, checked to be undoable and not yet undone.
fn target(
    tree: &dyn crate::store::tree::TreeRead,
    id: &ActionId,
) -> Result<ActionRecord, PlanError> {
    let rec = read_action(tree, id)?.ok_or_else(|| invalid(format!("no action {id}")))?;
    if rec.kind == ActionKind::ThreadsReconnect {
        return Err(invalid(format!(
            "threads reconnect crosses an external namespace boundary; ordinary undo is refused. Review a reverse reconnect: herdr-graph plan threads reconnect --from {} --to {} --head <current-main> (legacy is historical only; choose a canonical node)",
            rec.compensation["to"].as_str().unwrap_or("<node>"),
            rec.compensation["from"].as_str().unwrap_or("<node>")
        )));
    }
    if let Some(marker) = crate::threads::namespace::read(tree)? {
        let path = crate::ports::store::RepoPath::new(&format!(
            "mutations/threads-reconnect/{}.json",
            marker.op
        ))?;
        let bytes = tree
            .read_file(&path)?
            .ok_or_else(|| invalid("missing namespace preservation artifact; undo refused"))?;
        let artifact: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        let prior = artifact["prior_actions"]
            .as_array()
            .ok_or_else(|| invalid("missing previous-namespace action provenance; undo refused"))?;
        if prior.iter().any(|a| a.as_str() == Some(id.as_str())) {
            return Err(invalid(format!(
                "action {id} belongs to a previous threads namespace; ordinary undo is refused. Use a reviewed reverse reconnect for the namespace, then a new explicit organizational plan to restore desired objects"
            )));
        }
    }
    if !is_undoable(rec.kind) {
        return Err(invalid(format!(
            "action {id} is a {:?} and cannot be undone",
            rec.kind
        )));
    }
    if let Some(op) = rec.undone_by.first() {
        return Err(invalid(format!("action {id} was already undone by {op}")));
    }
    Ok(rec)
}

fn comp_app(rec: &ActionRecord) -> Result<AppId, PlanError> {
    rec.compensation
        .get("application")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid(format!("action {} names no application", rec.id)))
}

type InverseFn = fn(&dyn TreeRead, &ActionRecord) -> Result<Inverse, PlanError>;

/// Resolved dispatch target for an undoable `ActionRecord`, shared by `plan` and `mutate`.
enum UndoRoute<'a> {
    Restore,
    Hydrate(AppId),
    Inverse(&'a Arc<dyn OrgKind>, InverseFn),
    Adopt,
}

impl<'a> UndoRoute<'a> {
    fn resolve(kind: &'a UndoKind, orig: &ActionRecord) -> Result<Self, PlanError> {
        match orig.kind {
            ActionKind::ClosureCascade | ActionKind::Retire | ActionKind::ApplicationRetire => {
                Ok(Self::Restore)
            }
            ActionKind::Hydrate => Ok(Self::Hydrate(comp_app(orig)?)),
            ActionKind::TemplateEdit => Ok(Self::Inverse(&kind.template_edit, template_inverse)),
            ActionKind::InstructionsEdit => {
                Ok(Self::Inverse(&kind.instructions, instructions_inverse))
            }
            ActionKind::Adopt => Ok(Self::Adopt),
            ActionKind::ThreadsReconnect
            | ActionKind::Resurrect
            | ActionKind::Undo
            | ActionKind::Release => Err(invalid(format!(
                "action {} is a {:?} and cannot be undone",
                orig.id, orig.kind
            ))),
        }
    }
}

impl OrgKind for UndoKind {
    fn kind(&self) -> RequestKind {
        RequestKind::Undo
    }

    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("undo", "")]
    }

    fn parse(&self, words: &[String], caller: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let act = positional(words, 0).ok_or_else(|| PlanError::Usage("undo <act>".into()))?;
        act.parse::<ActionId>()
            .map_err(|e| PlanError::Usage(format!("undo <act>: {e}")))?;
        Ok(json!({ "act": act, "caller_pane": caller.pane_id }))
    }

    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: UndoArgs = parse_args(args)?;
        let id = act_id(&a)?;
        let _act: ActionId = reserved.get_or_mint("act");
        let orig = target(cx.tree, &id)?;
        let pane = a.caller_pane.as_deref();
        let mut body = match UndoRoute::resolve(self, &orig)? {
            UndoRoute::Restore => restore_preview(cx, &orig, reserved)?,
            UndoRoute::Hydrate(app) => {
                let rec = read_application(cx.tree, &app)?
                    .ok_or_else(|| invalid(format!("no application {app}")))?;
                if rec.lifecycle == AppLifecycle::Retired {
                    return Err(invalid(format!(
                        "application {} ({app}) is already retired",
                        rec.name
                    )));
                }
                self.app_retire
                    .plan(cx, &json!({ "application": app.to_string() }), reserved)?
            }
            UndoRoute::Inverse(kind, compute) => match compute(cx.tree, &orig)? {
                Inverse::Conflict(why) => PlanBody {
                    effects: vec![],
                    relied_on: vec![],
                    warnings: vec![],
                    repair_required: Some(why),
                    summary: String::new(),
                },
                Inverse::Ready(args) => kind.plan(cx, &args, reserved)?,
            },
            UndoRoute::Adopt => crate::plan::release::undo_plan(cx.tree, &orig, reserved)?,
        };
        if matches!(orig.kind, ActionKind::Hydrate | ActionKind::TemplateEdit)
            && let Some(p) = pane
            && let Some(w) = closes_caller(cx.tree, p, &body.effects)?
        {
            body.warnings.push(w);
        }
        body.relied_on.push(rev_of(orig.id.clone(), orig.rev));
        body.summary = format!(
            "undo {} action {}",
            format!("{:?}", orig.kind).to_lowercase(),
            orig.id
        );
        Ok(body)
    }

    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: UndoArgs = parse_args(args).map_err(mm)?;
        let id = act_id(&a).map_err(mm)?;
        let orig = target(&cx.tree, &id).map_err(mm)?;
        let act: ActionId = plan.reserved.require("act")?;
        match UndoRoute::resolve(self, &orig).map_err(mm)? {
            UndoRoute::Restore => restore_mutate(cx, &orig, &act, plan)?,
            UndoRoute::Hydrate(app) => {
                self.app_retire
                    .mutate(cx, &json!({ "application": app.to_string() }), plan)?;
            }
            UndoRoute::Inverse(kind, compute) => match compute(&cx.tree, &orig).map_err(mm)? {
                Inverse::Conflict(why) => return Err(reject("repair_required", why)),
                Inverse::Ready(args) => {
                    kind.mutate(cx, &args, plan)?;
                }
            },
            UndoRoute::Adopt => {
                crate::plan::release::undo_mutate(cx, &orig, &act)?;
            }
        }
        finalize(cx, &orig, &act)?;
        Ok(Applied {
            summary: format!("undo action {}", orig.id),
            action: Some(act),
        })
    }
}

/// `act`'s record becomes the undo action; the original action records the op in `undone_by`; every object
/// the undo retired carries mechanism `undo`.
fn finalize(
    cx: &mut MutationCx<'_>,
    orig: &ActionRecord,
    act: &ActionId,
) -> Result<(), MutationError> {
    let path = layout::action_record(cx.now, act);
    let mut rec: ActionRecord = cx
        .tree
        .read_record(&path)?
        .ok_or_else(|| MutationError::Bug(format!("undo wrote no action record {act}")))?;
    rec.kind = ActionKind::Undo;
    rec.undoes = Some(orig.id.clone());
    cx.tree.put_record(path, &mut rec)?;
    for id in &rec.retired {
        restamp(cx, id, act)?;
    }
    let loc = cx
        .tree
        .locate(&orig.id.to_any())?
        .ok_or_else(|| MutationError::Bug(format!("action {} vanished", orig.id)))?;
    let mut o: ActionRecord = cx
        .tree
        .read_record(&loc.record_path)?
        .ok_or_else(|| MutationError::Bug(format!("action {} vanished", orig.id)))?;
    if !o.undone_by.contains(&cx.op) {
        o.undone_by.push(cx.op.clone());
    }
    cx.tree.put_record(loc.record_path, &mut o)?;
    Ok(())
}

/// Retirements an undo performs are `undo` retirements, whichever shared path did the retiring.
fn restamp(cx: &mut MutationCx<'_>, id: &AnyId, act: &ActionId) -> Result<(), MutationError> {
    macro_rules! stamp {
        ($ty:ty) => {{
            if let Some(loc) = cx.tree.locate(id)?
                && let Some(mut rec) = cx.tree.read_record::<$ty>(&loc.record_path)?
                && let Some(r) = rec.retired.as_mut()
                && r.action.as_ref() == Some(act)
                && r.mechanism != RetireMechanism::Undo
                && !r.released()
            {
                r.mechanism = RetireMechanism::Undo;
                cx.tree.put_record(loc.record_path, &mut rec)?;
            }
        }};
    }
    match id.kind() {
        IdKind::Teamspace => stamp!(TeamspaceRecord),
        IdKind::Seat => stamp!(SeatRecord),
        IdKind::Clone => stamp!(CloneRecord),
        IdKind::Application => stamp!(ApplicationRecord),
        _ => {}
    }
    Ok(())
}

/// Resurrect exactly what the action retired. Restored clones commit with no runtime: the reconciler reopens
/// each seat's tab in its teamspace's workspace and writes the new pane as the binding. The caller's pane is
/// never adopted.
fn restore_mutate(
    cx: &mut MutationCx<'_>,
    orig: &ActionRecord,
    act: &ActionId,
    plan: &Plan,
) -> Result<(), MutationError> {
    let mut reserved = plan.reserved.clone();
    let r = compute_restore(&cx.tree, orig, &mut reserved, Some(&plan.effects)).map_err(mm)?;
    let mut acc = Acc::default();

    for (ts_id, active) in &r.teamspaces {
        let ts = read_ts(&cx.tree, ts_id).map_err(mm)?;
        do_resurrect_teamspace(cx, &ts, *active, &mut acc)?;
    }

    let set = Some(r.set.clone());
    for (seat, active) in &r.seats {
        do_resurrect_seat(cx, seat, *active, &set, &mut acc)?;
        if *active {
            let new_clone = r
                .new_clones
                .iter()
                .find(|(s, _)| s == seat)
                .map(|(_, c)| c.clone());
            activate_resurrected_seat(cx, seat, new_clone)?;
        }
    }

    crate::plan::managers::first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;

    // After the seats are back, so a pointer restored to a resurrected seat is valid.
    let restored: std::collections::BTreeSet<crate::model::SeatId> =
        r.seats.iter().map(|(s, _)| s.clone()).collect();
    let (pointer_effects, _) = pointer_restores(&cx.tree, orig, &restored).map_err(mm)?;
    apply_pointer_effects(&mut cx.tree, &pointer_effects)?;

    for c in &r.standalone_clones {
        let Some(rec) = read_clone(&cx.tree, c).map_err(mm)? else {
            continue;
        };
        let loc = cx
            .tree
            .locate(&c.to_any())?
            .ok_or_else(|| MutationError::Bug(format!("clone {c} vanished")))?;
        let mut rec = rec;
        rec.lifecycle = CloneLifecycle::Active;
        rec.retired = None;
        restore_commit(&mut rec, &cx.op);
        cx.tree.put_record(loc.record_path, &mut rec)?;
        acc.changed(c.to_any(), "retired", "active");
        let f = read_seat(&cx.tree, &rec.seat).map_err(mm)?;
        if f.rec.lifecycle == Lifecycle::Active {
            let mut seat = f.rec.clone();
            seat.activation.last_op = Some(cx.op.clone());
            cx.tree.put_record(f.loc.record_path.clone(), &mut seat)?;
        }
    }

    if let Some(app) = &r.app {
        let loc = cx
            .tree
            .locate(&app.to_any())?
            .ok_or_else(|| MutationError::Bug(format!("application {app} vanished")))?;
        let mut rec = read_application(&cx.tree, app)
            .map_err(mm)?
            .ok_or_else(|| MutationError::Bug(format!("application {app} vanished")))?;
        rec.lifecycle = AppLifecycle::Active;
        rec.retired = None;
        rec.contributions.relationships = orig
            .compensation
            .get("relationships_removed")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.clone().try_into::<Relationship>().ok())
                    .collect()
            })
            .unwrap_or_default();
        cx.tree.put_record(loc.record_path, &mut rec)?;
        acc.changed(app.to_any(), "retired", "active");
    }

    let mut comp = toml::Table::new();
    comp.insert(
        "undoes_kind".into(),
        toml::Value::String(format!("{:?}", orig.kind).to_lowercase()),
    );
    write_action(cx, act, ActionKind::Undo, acc, comp)?;
    Ok(())
}
