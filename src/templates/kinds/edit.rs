use super::common::{
    EditError, Ids, agents_md, agents_placement, create_effects, create_member_seat, invalid,
    read_json_arg, reserved_id, resolve_template, str_array, withdrawal_effects, write_agents,
    write_template_file,
};
use crate::bootstrap::instructions::{cap_warning, template_participation};
use crate::daemon::registry::CallerInfo;
use crate::model::action::{ActionKind, AffectedObject};
use crate::model::application::ApplicationRecord;
use crate::model::b64::{b64_decode, b64_encode};
use crate::model::change::RequestKind;
use crate::model::clone::CloneRecord;
use crate::model::common::{AppLifecycle, CloneLifecycle, Lifecycle, RetireMechanism};
use crate::model::effective::resolve_member_in;
use crate::model::seat::{SeatRecord, TemplateRef};
use crate::model::template::{Relationship, Startup, TemplateKind, TemplateMember, TemplateRecord};
use crate::model::{ActionId, AnyId, AppId, CloneId, MemberId, SeatId, TeamspaceId, TemplateId};
use crate::plan::core_kinds::{
    Acc, TsInfo, clone_slug_for, do_resurrect_seat, do_retire_seat, ensure_ts_live, mm,
    new_clone_record, open_clone_effects, parse_args, read_seat, read_ts, retired_by, retired_with,
    rev_of, seat_slug_for, write_action,
};
use crate::plan::grammar::positional;
use crate::plan::kind::{OrgKind, PlanBody, PlanCx, PlanError};
use crate::plan::line_diff::{self, Side};
use crate::plan::managers::first_seat;
use crate::plan::managers::reparent::reparent_effects;
use crate::plan::types::{Plan, PlanEffect, Reserved};
use crate::ports::store::{ObjectLocation, RepoPath, StoreError};
use crate::store::instruction_source::check_content;
use crate::store::layout;
use crate::store::record::to_toml_bytes;
use crate::store::slug::slugify;
use crate::store::tree::{PatchedTree, TreeRead};
use crate::templates::document::{FieldChange, TemplateDocument};
use crate::templates::seat_definitions::{
    compute_seat_edit, compute_team_replacements, template_dependencies,
};
use crate::templates::structure::{member_seat_record, read_record_by_id};
use crate::templates::withdrawal::{Verdict, ambiguity, classify, membership};
use crate::writer::{Applied, MutationCx, MutationError};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct EditArgs {
    template: String,
    document: TemplateDocument,
    /// Raw bytes (base64) of instruction files to write over the document's text, keyed by change path
    /// (`agents_md`, `members.<key>.agents_md`). `parse` never sets it: only an undo's inverse does, for
    /// bytes `plan` would refuse as text (like `InstructionsKind`'s `content_b64`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    agents_md_raw: BTreeMap<String, String>,
}

pub(crate) enum Outcome {
    /// The mapped seat is already retired or gone: only the mapping is dropped.
    Gone,
    Retire,
    Keep(String),
}

pub(crate) struct WithdrawOp {
    pub(crate) member: MemberId,
    pub(crate) seat: SeatId,
    pub(crate) outcome: Outcome,
}

pub(crate) enum AddOp {
    Create {
        member: TemplateMember,
        seat: SeatId,
        clone: Option<CloneId>,
    },
    Resurrect {
        member: TemplateMember,
        seat: SeatId,
        new_clone: Option<CloneId>,
    },
}

pub(crate) struct AppEdit {
    pub(crate) app: ApplicationRecord,
    pub(crate) ts: TsInfo,
    pub(crate) withdraw: Vec<WithdrawOp>,
    pub(crate) adds: Vec<AddOp>,
    pub(crate) rel_added: Vec<Relationship>,
    pub(crate) rel_removed: Vec<Relationship>,
    /// Seats of this application whose running sessions the edit replaces.
    pub(crate) replaced_seats: Vec<SeatId>,
}

pub(crate) struct EditPlan {
    pub(crate) apps: Vec<AppEdit>,
    /// `session.replace` effects, once per clone.
    pub(crate) replacements: Vec<PlanEffect>,
    pub(crate) dependencies: Vec<crate::model::change::ReliedOn>,
    pub(crate) warnings: Vec<String>,
    pub(crate) repair_required: Option<String>,
}

/// `doc` with `agents_md` filled from the template folder (so a diff against an edit is meaningful).
pub(crate) fn doc_with_agents(
    tree: &dyn TreeRead,
    tpl_dir: &RepoPath,
    rec: &TemplateRecord,
) -> Result<TemplateDocument, StoreError> {
    let mut doc = TemplateDocument::from_record(rec);
    doc.agents_md = Some(
        tree.read_file(&tpl_dir.join("AGENTS.md")?)?
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default(),
    );
    for m in &mut doc.members {
        m.agents_md = Some(
            agents_md(tree, tpl_dir, &m.name)?
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default(),
        );
    }
    Ok(doc)
}

/// The member of `old` a change path's `<key>` names: its id, or its name when a side has no id.
fn old_member<'a>(old: &'a TemplateRecord, key: &str) -> Option<&'a TemplateMember> {
    old.members
        .iter()
        .find(|m| m.id.to_string() == key || m.name == key)
}

/// The decoded `agents_md_raw` of an undo's edit args (see `EditArgs`).
fn raw_overrides(a: &EditArgs) -> Result<BTreeMap<String, Vec<u8>>, String> {
    a.agents_md_raw
        .iter()
        .map(|(path, b64)| {
            b64_decode(b64)
                .map(|b| (path.clone(), b))
                .map_err(|e| format!("agents_md_raw {path}: {e}"))
        })
        .collect()
}

/// The `instruction_texts` field name of a raw-override path (`members.<id|name>.agents_md` is
/// `members.<name>.agents_md` there), or `None` when the path names no instruction file of `doc`.
fn raw_field(doc: &TemplateDocument, path: &str) -> Option<String> {
    if path == "agents_md" {
        return Some(path.to_owned());
    }
    let key = path.strip_prefix("members.")?.strip_suffix(".agents_md")?;
    let m = doc
        .members
        .iter()
        .find(|m| m.id.as_ref().is_some_and(|i| i.to_string() == key) || m.name == key)?;
    Some(format!("members.{}.agents_md", m.name))
}

/// The displayed `{path, before, after}` of each change, with an instruction `before` that is not
/// admissible text (non-UTF-8, control characters) replaced by `line_diff::vetted`'s placeholder: the
/// document's lossy `before` would otherwise show U+FFFD or raw escape bytes.
fn vetted_changes(
    tree: &dyn TreeRead,
    tpl_dir: &RepoPath,
    old: &TemplateRecord,
    changes: &[FieldChange],
    raw_after: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<serde_json::Value>, StoreError> {
    let mut out = Vec::new();
    for c in changes {
        let raw: Option<Vec<u8>> = if c.path == "agents_md" {
            tree.read_file(&tpl_dir.join("AGENTS.md")?)?
        } else if let Some(key) = c
            .path
            .strip_prefix("members.")
            .and_then(|k| k.strip_suffix(".agents_md"))
        {
            match old_member(old, key) {
                Some(m) => agents_md(tree, tpl_dir, &m.name)?,
                None => None,
            }
        } else if c.path.ends_with(".responsibility") {
            c.before
                .as_ref()
                .and_then(|v| v.as_str())
                .map(|t| t.as_bytes().to_vec())
        } else {
            None
        };
        let before = match raw {
            Some(b) if check_content(&b).is_err() => Some(json!(
                line_diff::vetted(&c.path, &b, Side::Current).trim_end()
            )),
            _ => c.before.clone(),
        };
        // An undo restores raw bytes that `plan` would refuse as text: show a placeholder, not the lossy text.
        let after = match raw_after.get(&c.path) {
            Some(b) if check_content(b).is_err() => Some(json!(
                line_diff::vetted(&c.path, b, Side::Restored).trim_end()
            )),
            _ => c.after.clone(),
        };
        out.push(json!({ "path": c.path, "before": before, "after": after }));
    }
    Ok(out)
}

/// The seat an earlier edit retired by withdrawal for `member` of `app` (the latest one), if any.
fn find_withdrawn<'a>(
    seats: &'a [(ObjectLocation, SeatRecord)],
    tpl: &TemplateId,
    member: &MemberId,
    app: &ApplicationRecord,
) -> Option<&'a (ObjectLocation, SeatRecord)> {
    let want = TemplateRef {
        template: tpl.clone(),
        member: member.clone(),
    };
    seats
        .iter()
        .filter(|(_, s)| {
            s.lifecycle == Lifecycle::Retired
                && s.template_ref.as_ref() == Some(&want)
                && s.teamspace == app.teamspace
                && s.applications.contains(&app.id)
                && s.retired
                    .as_ref()
                    .is_some_and(|r| r.mechanism == RetireMechanism::ApplicationWithdrawal)
        })
        .max_by_key(|(_, s)| s.retired.as_ref().map(|r| r.at))
}

fn compute_edit(
    tree: &dyn TreeRead,
    old: &TemplateRecord,
    new: &TemplateRecord,
    ids: &mut Ids<'_>,
) -> Result<EditPlan, EditError> {
    if old.kind == TemplateKind::Seat {
        return compute_seat_edit(tree, old, new).map_err(EditError::Plan);
    }
    let mut apps = Vec::new();
    let mut warnings = Vec::new();
    let mut repair_required = None;
    let all_apps: Vec<ApplicationRecord> = layout::list_applications(tree)?
        .into_iter()
        .map(|(_, a)| a)
        .collect();
    let mut all_seats: Option<Vec<(ObjectLocation, SeatRecord)>> = None;
    for app in all_apps
        .iter()
        .filter(|a| a.template == old.id && a.lifecycle == AppLifecycle::Active)
        .cloned()
    {
        let ts = read_ts(tree, &app.teamspace)?;
        if ts.rec.lifecycle == Lifecycle::Retired {
            warnings.push(format!(
                "application {} skipped: its teamspace {} is retired",
                app.name, ts.rec.name
            ));
            continue;
        }
        let others: Vec<ApplicationRecord> = all_apps
            .iter()
            .filter(|a| a.id != app.id && a.lifecycle == AppLifecycle::Active)
            .cloned()
            .collect();
        let mut withdraw = Vec::new();
        for (mem, seat_id) in &app.member_map {
            if new.members.iter().any(|m| &m.id == mem) {
                continue;
            }
            let outcome = match read_record_by_id::<SeatRecord>(tree, &seat_id.to_any())? {
                None => Outcome::Gone,
                Some((_, s)) if s.lifecycle == Lifecycle::Retired => Outcome::Gone,
                Some((loc, s)) => match classify(&app, &others, seat_id) {
                    Verdict::Keep(why) => Outcome::Keep(why),
                    Verdict::Retire => {
                        if repair_required.is_none() {
                            let clones: Vec<CloneRecord> = layout::list_clones(tree, &loc.folder)?
                                .into_iter()
                                .map(|(_, c)| c)
                                .collect();
                            repair_required = ambiguity(&app, &s, &clones, &others, &all_apps);
                        }
                        Outcome::Retire
                    }
                },
            };
            withdraw.push(WithdrawOp {
                member: mem.clone(),
                seat: seat_id.clone(),
                outcome,
            });
        }
        let mut adds = Vec::new();
        for member in new
            .members
            .iter()
            .filter(|m| !app.exclusions.contains(&m.id) && !app.member_map.contains_key(&m.id))
        {
            let mem = &member.id;
            let member = member.clone();
            let seats = match all_seats.as_ref() {
                Some(s) => s,
                None => all_seats.insert(layout::all_seats(tree)?),
            };
            if let Some((loc, seat)) = find_withdrawn(seats, &new.id, mem, &app) {
                let action = seat.retired.as_ref().and_then(|r| r.action.clone());
                let set = retired_by(tree, action.as_ref())?;
                let revived = layout::list_clones(tree, &loc.folder)?
                    .into_iter()
                    .any(|(_, c)| {
                        c.lifecycle == CloneLifecycle::Retired
                            && retired_with(
                                &set,
                                action.as_ref(),
                                &c.id.to_any(),
                                c.retired.as_ref(),
                            )
                    });
                let new_clone = if member.startup == Startup::Active && !revived {
                    Some(ids.get::<CloneId>(&format!("clone:{}:{}", app.id, mem))?)
                } else {
                    None
                };
                adds.push(AddOp::Resurrect {
                    member,
                    seat: seat.id.clone(),
                    new_clone,
                });
            } else {
                let seat = ids.get::<SeatId>(&format!("seat:{}:{}", app.id, mem))?;
                let clone = if member.startup == Startup::Active {
                    Some(ids.get::<CloneId>(&format!("clone:{}:{}", app.id, mem))?)
                } else {
                    None
                };
                adds.push(AddOp::Create {
                    member,
                    seat,
                    clone,
                });
            }
        }
        let rel_added = new
            .relationships
            .iter()
            .filter(|r| !old.relationships.contains(r))
            .cloned()
            .collect::<Vec<_>>();
        let rel_removed = old
            .relationships
            .iter()
            .filter(|r| !new.relationships.contains(r))
            .cloned()
            .collect::<Vec<_>>();
        apps.push(AppEdit {
            app,
            ts,
            withdraw,
            adds,
            rel_added,
            rel_removed,
            replaced_seats: vec![],
        });
    }

    let (replacements, dependencies) = compute_team_replacements(tree, old, new, &mut apps)?;
    Ok(EditPlan {
        apps,
        replacements,
        dependencies,
        warnings,
        repair_required,
    })
}

fn build_new_record(
    old: &TemplateRecord,
    doc: &TemplateDocument,
    ids: &mut Ids<'_>,
) -> Result<TemplateRecord, EditError> {
    doc.validate().map_err(invalid)?;
    if doc.kind != old.kind {
        return Err(PlanError::Invalid("template edit cannot change kind".into()).into());
    }
    if doc.name != old.name {
        return Err(PlanError::Invalid(format!(
            "template edit cannot rename {:?} to {:?}; the document must keep the template's name",
            old.name, doc.name
        ))
        .into());
    }
    // A member written without an id that matches an existing member by name keeps that member's id.
    let by_name: BTreeMap<String, MemberId> = old
        .members
        .iter()
        .map(|m| (m.name.clone(), m.id.clone()))
        .collect();
    let mut rec = doc.try_to_record(old.id.clone(), old.rev, &by_name, |slot| {
        ids.get::<MemberId>(slot)
    })?;
    rec.name_history = old.name_history.clone();
    rec.copied_from = old.copied_from.clone();
    Ok(rec)
}

struct PreparedEdit {
    raw: BTreeMap<String, Vec<u8>>,
    loc: ObjectLocation,
    old: TemplateRecord,
    new: TemplateRecord,
    before: TemplateDocument,
    after: TemplateDocument,
    changes: Vec<FieldChange>,
    edit: EditPlan,
}

fn prepare_edit(
    tree: &dyn TreeRead,
    a: &EditArgs,
    ids: &mut Ids<'_>,
    reject_unchanged: bool,
) -> Result<PreparedEdit, EditError> {
    let raw = raw_overrides(a).map_err(|e| {
        if reject_unchanged {
            EditError::Plan(PlanError::Invalid(e))
        } else {
            EditError::Bug(e)
        }
    })?;
    let (loc, old) = resolve_template(tree, &a.template)?;
    let new = build_new_record(&old, &a.document, ids)?;
    let before = doc_with_agents(tree, &loc.folder, &old)?;
    let after = merged_after(&new, &a.document);
    let changes = TemplateDocument::diff(&before, &after);
    if reject_unchanged && changes.is_empty() {
        return Err(PlanError::Invalid(format!(
            "template {} is unchanged by this document",
            old.name
        ))
        .into());
    }
    let edit = compute_edit(tree, &old, &new, ids)?;
    Ok(PreparedEdit {
        raw,
        loc,
        old,
        new,
        before,
        after,
        changes,
        edit,
    })
}

pub(super) struct TemplateEdit;
impl OrgKind for TemplateEdit {
    fn kind(&self) -> RequestKind {
        RequestKind::TemplateEdit
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("template", "edit")]
    }
    fn parse(&self, words: &[String], caller: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        let usage = "template edit <template> --from <file.toml>";
        let tpl = positional(words, 0).ok_or_else(|| PlanError::Usage(usage.into()))?;
        let document = read_json_arg(words, caller, usage)?;
        Ok(json!({ "template": tpl, "document": document }))
    }
    fn plan(
        &self,
        cx: &PlanCx<'_>,
        args: &serde_json::Value,
        reserved: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        let a: EditArgs = parse_args(args)?;
        let raw = raw_overrides(&a).map_err(PlanError::Invalid)?;
        let covered: BTreeSet<String> = raw
            .keys()
            .filter_map(|p| raw_field(&a.document, p))
            .collect();
        for (field, text) in a.document.instruction_texts() {
            if covered.contains(&field) {
                continue;
            }
            check_content(text.as_bytes())
                .map_err(|e| PlanError::Invalid(format!("{field}: {e}")))?;
        }
        let _act: ActionId = reserved.get_or_mint("act");
        let PreparedEdit {
            raw,
            loc,
            old,
            new,
            after,
            changes,
            edit,
            ..
        } = prepare_edit(cx.tree, &a, &mut Ids::Mint(reserved), true)
            .map_err(EditError::into_plan_error)?;

        let mut effects = vec![PlanEffect::new(
            "template.edit",
            old.id.clone(),
            json!({ "name": old.name, "changed_fields": changes.iter().map(|c| c.path.clone()).collect::<Vec<_>>(),
                "changes": vetted_changes(cx.tree, &loc.folder, &old, &changes, &raw)? }),
        )];
        let mut relied_on = vec![rev_of(old.id.clone(), old.rev)];
        relied_on.extend(template_dependencies(cx.tree, &new)?);
        relied_on.extend(edit.dependencies.clone());
        let graph = layout::read_graph(cx.tree)?;
        let mut activated = BTreeSet::new();
        let mut retiring = Vec::new();
        // The first created addition (application, then member order) is the node manager candidate.
        let first: Option<SeatId> = edit.apps.iter().find_map(|ae| {
            ae.adds.iter().find_map(|add| match add {
                AddOp::Create { seat, .. } => Some(seat.clone()),
                AddOp::Resurrect { .. } => None,
            })
        });
        let assign = first_seat::assignment(cx.tree, first.as_ref())?;
        for ae in &edit.apps {
            relied_on.push(rev_of(ae.app.id.clone(), ae.app.rev));
            if let Some((_, tpl)) =
                read_record_by_id::<TemplateRecord>(cx.tree, &ae.app.template.to_any())?
            {
                relied_on.push(rev_of(tpl.id.clone(), tpl.rev));
                relied_on.extend(template_dependencies(cx.tree, &tpl)?);
            }
            for id in membership(&ae.app) {
                if let Some((loc, seat)) = read_record_by_id::<SeatRecord>(cx.tree, &id.to_any())? {
                    relied_on.push(rev_of(seat.id.clone(), seat.rev));
                    if let Some(reference) = &seat.template_ref
                        && let Some((_, owner)) = read_record_by_id::<TemplateRecord>(
                            cx.tree,
                            &reference.template.to_any(),
                        )?
                    {
                        relied_on.push(rev_of(owner.id.clone(), owner.rev));
                        relied_on.extend(template_dependencies(cx.tree, &owner)?);
                    }
                    for (_, clone) in layout::list_clones(cx.tree, &loc.folder)? {
                        relied_on.push(rev_of(clone.id.clone(), clone.rev));
                    }
                }
            }
            effects.push(PlanEffect::new(
                "application.update",
                ae.app.id.clone(),
                json!({
                    "name": ae.app.name, "withdrawn": ae.withdraw.len(), "added": ae.adds.len(),
                    "replaced_seats": ae.replaced_seats,
                }),
            ));
            for w in &ae.withdraw {
                let (outcome, reason) = match &w.outcome {
                    Outcome::Gone => ("gone", None),
                    Outcome::Retire => ("retired", None),
                    Outcome::Keep(why) => ("kept", Some(why.clone())),
                };
                effects.push(PlanEffect::new(
                    "application.unmap",
                    ae.app.id.clone(),
                    json!({ "member": w.member, "seat": w.seat, "outcome": outcome, "reason": reason }),
                ));
                if matches!(w.outcome, Outcome::Retire) {
                    if let Some((_, s)) =
                        read_record_by_id::<SeatRecord>(cx.tree, &w.seat.to_any())?
                    {
                        relied_on.push(rev_of(s.id.clone(), s.rev));
                    }
                    effects.extend(withdrawal_effects(cx.tree, &w.seat, &ae.app.id)?);
                    retiring.push(w.seat.clone());
                }
            }
            for add in &ae.adds {
                match add {
                    AddOp::Create {
                        member,
                        seat,
                        clone,
                    } => {
                        let stand_in = member_seat_record(
                            seat.clone(),
                            &new.id,
                            member,
                            &ae.app.teamspace,
                            &ae.app.id,
                        );
                        let cfg = resolve_member_in(
                            cx.tree,
                            &graph.defaults,
                            Some(&new),
                            Some(member),
                            &stand_in,
                        )?;
                        let force_active = assign.is_some() && first.as_ref() == Some(seat);
                        let forced_clone: Option<CloneId> = match clone {
                            Some(c) => Some(c.clone()),
                            None if force_active => Some(
                                reserved.get_or_mint(&format!("clone:{}:{}", ae.app.id, member.id)),
                            ),
                            None => None,
                        };
                        effects.extend(create_effects(
                            &new.id,
                            member,
                            &ae.app.id,
                            &ae.ts,
                            seat,
                            forced_clone.as_ref(),
                            &cfg,
                            &mut activated,
                            force_active,
                        ));
                        effects.push(PlanEffect::new(
                            "application.map",
                            ae.app.id.clone(),
                            json!({ "member": member.id, "seat": seat }),
                        ));
                    }
                    AddOp::Resurrect {
                        member,
                        seat,
                        new_clone,
                    } => {
                        effects.extend(resurrect_effects(
                            cx.tree,
                            &new,
                            &graph,
                            member,
                            seat,
                            new_clone.as_ref(),
                            &ae.app,
                            &ae.ts,
                            &mut activated,
                        )?);
                        effects.push(PlanEffect::new(
                            "application.map",
                            ae.app.id.clone(),
                            json!({ "member": member.id, "seat": seat, "resurrected": true }),
                        ));
                    }
                }
            }
            for r in &ae.rel_added {
                effects.push(PlanEffect::new(
                    "participation.contribute",
                    ae.app.id.clone(),
                    json!({ "thread": r.thread, "kind": "thread_participation" }),
                ));
            }
            for r in &ae.rel_removed {
                effects.push(PlanEffect::new(
                    "participation.withdraw",
                    ae.app.id.clone(),
                    json!({ "thread": r.thread, "kind": "thread_participation" }),
                ));
            }
        }
        effects.extend(reparent_effects(cx.tree, &retiring)?);
        if let Some((effect, graph_rev)) = assign {
            effects.push(effect);
            relied_on.push(graph_rev);
        }
        effects[0].detail["template_dependencies"] = json!(
            relied_on
                .iter()
                .filter(|r| r.object.kind() == crate::model::IdKind::Template)
                .collect::<Vec<_>>()
        );
        effects.extend(edit.replacements.clone());
        let mut warnings = edit.warnings;
        if changes.iter().any(|c| {
            c.path == "agents_md"
                || c.path.ends_with(".agents_md")
                || c.path.ends_with(".responsibility")
        }) || edit.apps.iter().any(|ae| !ae.adds.is_empty())
        {
            warnings.extend(edit_cap_warnings(cx, &loc, &old, &new, &after, &edit.apps)?);
        }
        Ok(PlanBody {
            effects,
            relied_on,
            warnings,
            repair_required: edit.repair_required,
            summary: format!("edit template {}", old.name),
        })
    }
    fn mutate(
        &self,
        cx: &mut MutationCx<'_>,
        args: &serde_json::Value,
        plan: &Plan,
    ) -> Result<Applied, MutationError> {
        let a: EditArgs = parse_args(args).map_err(mm)?;
        let act: ActionId = reserved_id(plan, "act")?;
        let PreparedEdit {
            raw,
            loc,
            old,
            mut new,
            before,
            after,
            changes,
            edit,
        } = prepare_edit(&cx.tree, &a, &mut Ids::Fixed(&plan.reserved), false)
            .map_err(EditError::into_mutation_error)?;

        // The template itself (the applications below resolve their config against the new record).
        cx.tree.put_record(loc.record_path.clone(), &mut new)?;
        let before_raw = raw_before_files(&cx.tree, &loc.folder, &old, &changes)?;
        write_agents(cx, &loc.folder, &after, Some(&old))?;
        for (path, bytes) in &raw {
            let file = if path == "agents_md" {
                loc.folder.join("AGENTS.md")?
            } else {
                let name = raw_field(&after, path)
                    .and_then(|f| {
                        f.strip_prefix("members.")?
                            .strip_suffix(".agents_md")
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| {
                        MutationError::Bug(format!("agents_md_raw {path}: no such member"))
                    })?;
                layout::member_agents_md(&loc.folder, &slugify(&name))
            };
            write_template_file(cx, file, bytes.clone());
        }

        let mut acc = Acc {
            retiring: edit
                .apps
                .iter()
                .flat_map(|ae| &ae.withdraw)
                .filter(|w| matches!(w.outcome, Outcome::Retire))
                .map(|w| w.seat.clone())
                .collect(),
            ..Acc::default()
        };
        let mut created: Vec<AnyId> = Vec::new();
        let mut resurrected: Vec<AnyId> = Vec::new();
        for ae in edit.apps {
            let mut app = ae.app.clone();
            for w in &ae.withdraw {
                match &w.outcome {
                    Outcome::Retire => do_retire_seat(
                        cx,
                        &w.seat,
                        &act,
                        RetireMechanism::ApplicationWithdrawal,
                        &mut acc,
                        false,
                    )?,
                    Outcome::Keep(_) => detach_seat(cx, &w.seat, &app.id)?,
                    Outcome::Gone => {}
                }
                app.member_map.remove(&w.member);
                app.reused.retain(|r| r.seat != w.seat);
            }
            for add in &ae.adds {
                match add {
                    AddOp::Create {
                        member,
                        seat,
                        clone,
                    } => {
                        let force_active = first_seat::forces_active(&plan.effects, seat);
                        let forced_clone: Option<CloneId> = match clone {
                            Some(c) => Some(c.clone()),
                            None if force_active => Some(reserved_id(
                                plan,
                                &format!("clone:{}:{}", app.id, member.id),
                            )?),
                            None => None,
                        };
                        create_member_seat(
                            cx,
                            &new,
                            member,
                            &app.id,
                            &app.teamspace,
                            seat,
                            forced_clone.as_ref(),
                            &mut acc,
                            force_active,
                        )?;
                        app.member_map.insert(member.id.clone(), seat.clone());
                        created.push(seat.to_any());
                    }
                    AddOp::Resurrect {
                        member,
                        seat,
                        new_clone,
                    } => {
                        resurrect_member_seat(
                            cx,
                            member,
                            seat,
                            new_clone.as_ref(),
                            &app.id,
                            &mut acc,
                        )?;
                        app.member_map.insert(member.id.clone(), seat.clone());
                        resurrected.push(seat.to_any());
                    }
                }
            }
            if !ae.adds.is_empty() {
                acc.pointers = None;
            }
            app.contributions
                .relationships
                .retain(|r| !ae.rel_removed.contains(r));
            for r in &ae.rel_added {
                if !app.contributions.relationships.contains(r) {
                    app.contributions.relationships.push(r.clone());
                }
            }
            let app_loc = layout::locate(&cx.tree, &app.id.to_any())?
                .ok_or_else(|| MutationError::Bug(format!("application {} vanished", app.id)))?;
            cx.tree.put_record(app_loc.record_path, &mut app)?;
        }

        let mut comp = toml::Table::new();
        comp.insert("template".into(), toml::Value::String(old.id.to_string()));
        comp.insert("before".into(), toml::Value::Table(before.to_table()));
        comp.insert("after".into(), toml::Value::Table(after.to_table()));
        comp.insert(
            "changed_fields".into(),
            str_array(changes.iter().map(|c| c.path.as_str())),
        );
        if !before_raw.is_empty() {
            comp.insert("before_raw".into(), toml::Value::Table(before_raw));
        }
        comp.insert(
            "created".into(),
            str_array(created.iter().map(|i| i.as_str())),
        );
        comp.insert(
            "resurrected".into(),
            str_array(resurrected.iter().map(|i| i.as_str())),
        );
        acc.affected.insert(
            0,
            AffectedObject {
                object: old.id.to_any(),
                before: Some(toml::Value::Table(before.to_table())),
                after: Some(toml::Value::Table(after.to_table())),
            },
        );
        first_seat::apply_assignment(&mut cx.tree, &plan.effects)?;
        write_action(cx, &act, ActionKind::TemplateEdit, acc, comp)?;
        Ok(Applied {
            summary: format!("edit template {}", old.name),
            action: Some(act),
        })
    }
}

/// The raw bytes of every existing instruction file this edit overwrites or deletes, base64, keyed by
/// the instruction path an undo restores (`agents_md`, `members.<key>.agents_md`). The recorded
/// document text is lossy for inadmissible bytes; these let undo restore the file exactly.
fn raw_before_files(
    tree: &dyn TreeRead,
    tpl_dir: &RepoPath,
    old: &TemplateRecord,
    changes: &[FieldChange],
) -> Result<toml::Table, MutationError> {
    let mut out = toml::Table::new();
    for c in changes {
        let (key, bytes) = if c.path == "agents_md" {
            (c.path.clone(), tree.read_file(&tpl_dir.join("AGENTS.md")?)?)
        } else if let Some(k) = c
            .path
            .strip_prefix("members.")
            .and_then(|k| k.strip_suffix(".agents_md"))
        {
            let bytes = match old_member(old, k) {
                Some(m) => agents_md(tree, tpl_dir, &m.name)?,
                None => None,
            };
            (c.path.clone(), bytes)
        } else if let Some(k) = c.path.strip_prefix("members.").filter(|k| !k.contains('.'))
            && c.after.is_none()
        {
            let bytes = match old_member(old, k) {
                Some(m) => agents_md(tree, tpl_dir, &m.name)?,
                None => None,
            };
            (format!("members.{k}.agents_md"), bytes)
        } else {
            continue;
        };
        if let Some(bytes) = bytes {
            out.insert(key, toml::Value::String(b64_encode(&bytes)));
        }
    }
    Ok(out)
}

/// The §4.4 hook-cap warnings for every live seat taking part in the edited template, sized on the
/// committed tree with the edit laid over it: the template record and instruction files exactly as
/// `write_agents` places them, the seats the edit creates or resurrects, and the application maps.
fn edit_cap_warnings(
    cx: &PlanCx<'_>,
    loc: &ObjectLocation,
    old: &TemplateRecord,
    new: &TemplateRecord,
    after: &TemplateDocument,
    apps: &[AppEdit],
) -> Result<Vec<String>, PlanError> {
    let mut patched = PatchedTree::new(cx.tree);
    patched.put(loc.record_path.clone(), to_toml_bytes(new)?);
    for (path, bytes) in agents_placement(cx.tree, &loc.folder, after, Some(old))? {
        match bytes {
            Some(bytes) => patched.put(path, bytes),
            None => patched.delete(path),
        }
    }
    for ae in apps {
        let mut app = ae.app.clone();
        for w in &ae.withdraw {
            app.member_map.remove(&w.member);
        }
        for add in &ae.adds {
            match add {
                AddOp::Create { member, seat, .. } => {
                    let slug = seat_slug_for(cx.tree, &ae.ts.loc.folder, &member.name, seat, None)?;
                    let stand_in = member_seat_record(
                        seat.clone(),
                        &new.id,
                        member,
                        &ae.app.teamspace,
                        &ae.app.id,
                    );
                    patched.put(
                        layout::seat_record(&layout::seat_dir(&ae.ts.loc.folder, &slug)),
                        to_toml_bytes(&stand_in)?,
                    );
                    app.member_map.insert(member.id.clone(), seat.clone());
                }
                AddOp::Resurrect { member, seat, .. } => {
                    if let Some((seat_loc, mut rec)) =
                        read_record_by_id::<SeatRecord>(cx.tree, &seat.to_any())?
                    {
                        rec.lifecycle = if member.startup == Startup::Active {
                            Lifecycle::Active
                        } else {
                            Lifecycle::Dormant
                        };
                        rec.retired = None;
                        if !rec.applications.contains(&ae.app.id) {
                            rec.applications.push(ae.app.id.clone());
                        }
                        patched.put(seat_loc.record_path, to_toml_bytes(&rec)?);
                    }
                    app.member_map.insert(member.id.clone(), seat.clone());
                }
            }
        }
        if let Some(app_loc) = layout::locate(cx.tree, &app.id.to_any())? {
            patched.put(app_loc.record_path, to_toml_bytes(&app)?);
        }
    }
    let mut out = Vec::new();
    for (_, seat) in layout::all_seats(&patched)? {
        if seat.lifecycle == Lifecycle::Retired {
            continue;
        }
        match template_participation(&patched, &seat) {
            Ok(parts)
                if parts
                    .iter()
                    .any(|p| p.template.record_path == loc.record_path) => {}
            Ok(_) => continue,
            Err(e @ StoreError::Integrity { .. }) => {
                out.push(crate::bootstrap::instructions::unsized_warning(
                    &seat.id, &e,
                ));
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        if let Some(w) = cap_warning(&patched, &cx.at, &seat.id)? {
            out.push(w);
        }
    }
    Ok(out)
}

/// The edited document as stored: ids resolved, `agents_md` kept only where the edit sets it.
fn merged_after(new: &TemplateRecord, doc: &TemplateDocument) -> TemplateDocument {
    let mut after = TemplateDocument::from_record(new);
    after.agents_md = doc.agents_md.clone();
    for m in &mut after.members {
        m.agents_md = doc
            .members
            .iter()
            .find(|d| d.name == m.name)
            .and_then(|d| d.agents_md.clone());
    }
    after
}

/// A kept seat stops being part of `app`.
pub(super) fn detach_seat(
    cx: &mut MutationCx<'_>,
    seat: &SeatId,
    app: &AppId,
) -> Result<(), MutationError> {
    if let Some((loc, mut rec)) = read_record_by_id::<SeatRecord>(&cx.tree, &seat.to_any())?
        && rec.applications.contains(app)
    {
        rec.applications.retain(|a| a != app);
        cx.tree.put_record(loc.record_path, &mut rec)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn resurrect_effects(
    tree: &dyn TreeRead,
    tpl: &TemplateRecord,
    graph: &crate::model::graph::GraphRecord,
    member: &TemplateMember,
    seat: &SeatId,
    new_clone: Option<&CloneId>,
    app: &ApplicationRecord,
    ts: &TsInfo,
    activated: &mut BTreeSet<TeamspaceId>,
) -> Result<Vec<PlanEffect>, PlanError> {
    let f = read_seat(tree, seat)?;
    let active = member.startup == Startup::Active;
    let action = f.rec.retired.as_ref().and_then(|r| r.action.clone());
    let set = retired_by(tree, action.as_ref())?;
    let mut v = vec![PlanEffect::new(
        "seat.resurrect",
        seat.clone(),
        json!({
            "name": f.rec.name, "to": if active { "active" } else { "dormant" },
            "member": member.id, "application": app.id,
        }),
    )];
    let mut revived = Vec::new();
    for (_, c) in &f.clones {
        if c.lifecycle == CloneLifecycle::Retired
            && retired_with(&set, action.as_ref(), &c.id.to_any(), c.retired.as_ref())
        {
            v.push(PlanEffect::new(
                "clone.resurrect",
                c.id.clone(),
                json!({ "seat": seat, "name": c.name }),
            ));
            revived.push(c.id.clone());
        }
    }
    if active {
        let mut cfg_seat = f.rec.clone();
        cfg_seat.lifecycle = Lifecycle::Active;
        let cfg = resolve_member_in(tree, &graph.defaults, Some(tpl), Some(member), &cfg_seat)?;
        if ts.rec.lifecycle == Lifecycle::Dormant && activated.insert(ts.rec.id.clone()) {
            v.push(
                PlanEffect::new(
                    "teamspace.activate",
                    ts.rec.id.clone(),
                    json!({ "name": ts.rec.name }),
                )
                .induced(),
            );
        }
        if let Some(c) = new_clone {
            v.push(PlanEffect::new(
                "clone.add",
                c.clone(),
                json!({ "seat": seat, "name": f.rec.name }),
            ));
        }
        v.push(PlanEffect::new(
            "runtime.open_tab",
            seat.clone(),
            json!({ "name": f.rec.name }),
        ));
        for c in revived.iter().chain(new_clone) {
            v.extend(open_clone_effects(c, seat, &cfg));
        }
    }
    Ok(v)
}

fn resurrect_member_seat(
    cx: &mut MutationCx<'_>,
    member: &TemplateMember,
    seat: &SeatId,
    new_clone: Option<&CloneId>,
    app: &AppId,
    acc: &mut Acc,
) -> Result<(), MutationError> {
    let f = read_seat(&cx.tree, seat).map_err(mm)?;
    ensure_ts_live(&f.ts).map_err(mm)?;
    let active = member.startup == Startup::Active;
    let action = f.rec.retired.as_ref().and_then(|r| r.action.clone());
    let set = retired_by(&cx.tree, action.as_ref()).map_err(mm)?;
    do_resurrect_seat(cx, seat, active, &set, acc)?;
    let (loc, mut rec) = read_record_by_id::<SeatRecord>(&cx.tree, &seat.to_any())?
        .ok_or_else(|| MutationError::Bug("resurrected seat vanished".into()))?;
    if !rec.applications.contains(app) {
        rec.applications.push(app.clone());
        cx.tree.put_record(loc.record_path, &mut rec)?;
    }
    if active {
        if f.ts.rec.lifecycle == Lifecycle::Dormant {
            let mut t = f.ts.rec.clone();
            t.lifecycle = Lifecycle::Active;
            cx.tree.put_record(f.ts.loc.record_path.clone(), &mut t)?;
        }
        if let Some(cid) = new_clone {
            let live = layout::locate(&cx.tree, &seat.to_any())?
                .ok_or_else(|| MutationError::Bug("resurrected seat vanished".into()))?
                .folder;
            let slug = clone_slug_for(&cx.tree, &live, &f.rec.name, cid).map_err(mm)?;
            let mut clone = new_clone_record(seat, &f.rec.name, cid.clone());
            cx.tree.put_record(
                layout::clone_record(&layout::clone_dir(&live, &slug)),
                &mut clone,
            )?;
        }
    }
    Ok(())
}
