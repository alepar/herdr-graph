use crate::daemon::registry::CallerInfo;
use crate::model::action::AffectedObject;
use crate::model::application::ApplicationRecord;
use crate::model::common::{AppLifecycle, CloneLifecycle, Lifecycle};
use crate::model::effective::EffectiveSeatConfig;
use crate::model::seat::SeatRecord;
use crate::model::template::{Startup, TemplateMember, TemplateRecord};
use crate::model::{AnyId, AppId, CloneId, SeatId, TeamspaceId, TemplateId};
use crate::plan::core_kinds::{
    Acc, TsInfo, basename, clone_slug_for, ensure_ts_live, lc_value, mm, new_clone_record,
    open_clone_effects, read_seat, read_ts, seat_slug_for,
};
use crate::plan::grammar::flag;
use crate::plan::kind::PlanError;
use crate::plan::types::{Plan, PlanEffect, Reserved, ReservedId};
use crate::ports::store::{ObjectLocation, RepoPath, StoreError};
use crate::store::layout;
use crate::store::slug::slugify;
use crate::store::tree::TreeRead;
use crate::templates::document::{TemplateDocument, read_document};
use crate::templates::structure::{member_seat_record, read_record_by_id};
use crate::writer::{MutationCx, MutationError};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Error from shared plan/mutate preparation so missing fixed reserved slots surface as `MutationError::Bug`.
pub(super) enum EditError {
    Plan(PlanError),
    Bug(String),
}

impl From<PlanError> for EditError {
    fn from(e: PlanError) -> Self {
        Self::Plan(e)
    }
}

impl From<StoreError> for EditError {
    fn from(e: StoreError) -> Self {
        Self::Plan(PlanError::Store(e))
    }
}

impl EditError {
    pub(super) fn into_plan_error(self) -> PlanError {
        match self {
            Self::Plan(e) => e,
            Self::Bug(m) => PlanError::Invalid(m),
        }
    }

    pub(super) fn into_mutation_error(self) -> MutationError {
        match self {
            Self::Plan(e) => mm(e),
            Self::Bug(m) => MutationError::Bug(m),
        }
    }
}

/// Plan-time ids come from `Reserved` (minted while planning); the writer reads the same slots back.
pub(super) enum Ids<'a> {
    Mint(&'a mut Reserved),
    Fixed(&'a Reserved),
}

impl Ids<'_> {
    pub(super) fn get<I: ReservedId>(&mut self, slot: &str) -> Result<I, EditError> {
        match self {
            Ids::Mint(r) => Ok(r.get_or_mint(slot)),
            Ids::Fixed(r) => r
                .get(slot)
                .ok_or_else(|| EditError::Bug(format!("plan reserved no id for slot {slot}"))),
        }
    }
}

pub(super) fn reserved_id<I: ReservedId>(plan: &Plan, slot: &str) -> Result<I, MutationError> {
    plan.reserved
        .get(slot)
        .ok_or_else(|| MutationError::Bug(format!("plan reserved no id for slot {slot}")))
}

pub(super) fn templates_root() -> RepoPath {
    RepoPath::new("templates").expect("static path")
}

pub(super) fn invalid(e: String) -> PlanError {
    PlanError::Invalid(e)
}

pub(super) fn resolve_template(
    tree: &dyn TreeRead,
    s: &str,
) -> Result<(ObjectLocation, TemplateRecord), PlanError> {
    if let Ok(id) = TemplateId::parse(s) {
        return read_record_by_id::<TemplateRecord>(tree, &id.to_any())?
            .ok_or_else(|| PlanError::Invalid(format!("no template {id}")));
    }
    let mut found: Vec<_> = layout::list_templates(tree)?
        .into_iter()
        .filter(|(_, t)| t.name == s)
        .collect();
    match found.len() {
        0 => Err(PlanError::Invalid(format!("no template named {s:?}"))),
        1 => Ok(found.remove(0)),
        _ => Err(PlanError::Invalid(format!(
            "template name {s:?} is ambiguous; use an id"
        ))),
    }
}

pub(super) fn resolve_application(
    tree: &dyn TreeRead,
    s: &str,
) -> Result<(ObjectLocation, ApplicationRecord), PlanError> {
    let (loc, rec) = if let Ok(id) = AppId::parse(s) {
        read_record_by_id::<ApplicationRecord>(tree, &id.to_any())?
            .ok_or_else(|| PlanError::Invalid(format!("no application {id}")))?
    } else {
        let mut found: Vec<_> = layout::list_applications(tree)?
            .into_iter()
            .filter(|(_, a)| a.name == s && a.lifecycle == AppLifecycle::Active)
            .collect();
        match found.len() {
            0 => return Err(PlanError::Invalid(format!("no application named {s:?}"))),
            1 => found.remove(0),
            _ => {
                return Err(PlanError::Invalid(format!(
                    "application name {s:?} is ambiguous; use an id"
                )));
            }
        }
    };
    if rec.lifecycle == AppLifecycle::Retired {
        return Err(PlanError::Invalid(format!(
            "application {} is already retired",
            rec.id
        )));
    }
    Ok((loc, rec))
}

pub(super) fn agents_md(
    tree: &dyn TreeRead,
    tpl_dir: &RepoPath,
    member_name: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    tree.read_file(&layout::member_agents_md(tpl_dir, &slugify(member_name)))
}

/// The ordered file writes (`None` = delete) that place a template document's instruction files:
/// the one placement both `write_agents` and the cap estimate apply.
pub(super) fn agents_placement(
    tree: &dyn TreeRead,
    tpl_dir: &RepoPath,
    doc: &TemplateDocument,
    old: Option<&TemplateRecord>,
) -> Result<Vec<(RepoPath, Option<Vec<u8>>)>, StoreError> {
    let mut writes = Vec::new();
    // Snapshot by identity before touching paths: names can swap, and an inverse rename must
    // carry today's instructions rather than the text recorded before the original rename.
    let mut retained = BTreeMap::new();
    if let Some(old) = old {
        for m in &old.members {
            retained.insert(m.id.clone(), agents_md(tree, tpl_dir, &m.name)?);
        }
        for m in &old.members {
            writes.push((layout::member_agents_md(tpl_dir, &slugify(&m.name)), None));
        }
    }
    if let Some(text) = &doc.agents_md {
        let path = tpl_dir.join("AGENTS.md")?;
        writes.push((path, (!text.is_empty()).then(|| text.as_bytes().to_vec())));
    }
    for m in &doc.members {
        let bytes = match &m.agents_md {
            Some(text) => (!text.is_empty()).then(|| text.as_bytes().to_vec()),
            None => m.id.as_ref().and_then(|id| retained.remove(id).flatten()),
        };
        // A new member or a member with absent instructions cannot inherit stale text
        // from the previous owner of its destination path.
        writes.push((layout::member_agents_md(tpl_dir, &slugify(&m.name)), bytes));
    }
    Ok(writes)
}

pub(super) fn write_agents(
    cx: &mut MutationCx<'_>,
    tpl_dir: &RepoPath,
    doc: &TemplateDocument,
    old: Option<&TemplateRecord>,
) -> Result<(), MutationError> {
    for (path, bytes) in agents_placement(&cx.tree, tpl_dir, doc, old)? {
        match bytes {
            Some(bytes) => cx.tree.put_file(path, bytes),
            None => cx.tree.delete_file(&path),
        }
    }
    Ok(())
}

pub(super) fn write_template_file(cx: &mut MutationCx<'_>, path: RepoPath, bytes: Vec<u8>) {
    cx.tree.put_file(path, bytes);
}

pub(super) fn copy_template_agents(
    cx: &mut MutationCx<'_>,
    src_dir: &RepoPath,
    dst_dir: &RepoPath,
    members: &[TemplateMember],
) -> Result<(), MutationError> {
    if let Some(bytes) = cx.tree.read_file(&src_dir.join("AGENTS.md")?)? {
        cx.tree.put_file(dst_dir.join("AGENTS.md")?, bytes);
    }
    for m in members {
        if let Some(bytes) = agents_md(&cx.tree, src_dir, &m.name)? {
            cx.tree
                .put_file(layout::member_agents_md(dst_dir, &slugify(&m.name)), bytes);
        }
    }
    Ok(())
}

pub(super) fn str_array<'a>(items: impl IntoIterator<Item = &'a str>) -> toml::Value {
    toml::Value::Array(
        items
            .into_iter()
            .map(|s| toml::Value::String(s.to_owned()))
            .collect(),
    )
}

pub(super) fn created_object(acc: &mut Acc, id: AnyId, lifecycle: &str) {
    acc.affected.push(AffectedObject {
        object: id,
        before: None,
        after: Some(lc_value(lifecycle)),
    });
}

/// The lifecycle a member seat is created with: its `startup`, unless the plan assigns it the node manager role
/// (`force_active`, spec §4.9 C3), which needs an Active seat.
pub(super) fn member_lifecycle(member: &TemplateMember, force_active: bool) -> &'static str {
    if force_active || member.startup == Startup::Active {
        "active"
    } else {
        "dormant"
    }
}

pub(super) fn read_json_arg(
    words: &[String],
    caller: &CallerInfo,
    usage: &str,
) -> Result<serde_json::Value, PlanError> {
    let from = flag(words, "--from").ok_or_else(|| PlanError::Usage(usage.into()))?;
    let mut path = PathBuf::from(from);
    if path.is_relative()
        && let Some(cwd) = &caller.cwd
    {
        path = cwd.join(path);
    }
    let doc = read_document(&path).map_err(|e| PlanError::Invalid(e.to_string()))?;
    Ok(serde_json::to_value(doc).expect("a template document serializes"))
}

/// The live application that provides `seat` (its first live application), if any.
pub(super) fn seat_owner(
    tree: &dyn TreeRead,
    seat: &SeatRecord,
) -> Result<Option<ApplicationRecord>, StoreError> {
    for id in &seat.applications {
        if let Some((_, a)) = read_record_by_id::<ApplicationRecord>(tree, &id.to_any())?
            && a.lifecycle == AppLifecycle::Active
        {
            return Ok(Some(a));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_effects(
    tpl: &TemplateId,
    member: &TemplateMember,
    app: &AppId,
    ts: &TsInfo,
    seat: &SeatId,
    clone: Option<&CloneId>,
    cfg: &EffectiveSeatConfig,
    activated: &mut BTreeSet<TeamspaceId>,
    force_active: bool,
) -> Vec<PlanEffect> {
    let mut v = vec![PlanEffect::new(
        "seat.create",
        seat.clone(),
        json!({
            "name": member.name, "teamspace": ts.rec.id, "lifecycle": member_lifecycle(member, force_active),
            "member": member.id, "template": tpl, "application": app,
            "seat_template": member.seat_template, "responsibility": member.responsibility,
        }),
    )];
    if let Some(clone) = clone {
        v.push(PlanEffect::new(
            "clone.add",
            clone.clone(),
            json!({ "seat": seat, "name": member.name }),
        ));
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
        v.push(PlanEffect::new(
            "runtime.open_tab",
            seat.clone(),
            json!({ "name": member.name }),
        ));
        v.extend(open_clone_effects(clone, seat, cfg));
    }
    v
}

/// Retire effects for a seat leaving `app` by withdrawal.
pub(super) fn withdrawal_effects(
    tree: &dyn TreeRead,
    seat: &SeatId,
    app: &AppId,
) -> Result<Vec<PlanEffect>, PlanError> {
    let f = read_seat(tree, seat)?;
    let archive = layout::archived_seat_dir(&f.ts.loc.folder, basename(&f.loc.folder), &f.rec.id);
    let mut v = vec![PlanEffect::new(
        "seat.retire",
        f.rec.id.clone(),
        json!({
            "name": f.rec.name, "mechanism": "application_withdrawal", "application": app,
            "path_from": f.loc.folder.as_str(), "path_to": archive.as_str(),
        }),
    )];
    for (_, c) in f
        .clones
        .iter()
        .filter(|(_, c)| c.lifecycle == CloneLifecycle::Active)
    {
        v.push(PlanEffect::new(
            "clone.retire",
            c.id.clone(),
            json!({ "seat": f.rec.id, "name": c.name }),
        ));
    }
    if f.rec.lifecycle == Lifecycle::Active {
        v.push(PlanEffect::new(
            "runtime.close_tab",
            f.rec.id.clone(),
            json!({ "name": f.rec.name }),
        ));
    }
    Ok(v)
}

/// Seat + clone records for one template member (hydration and live propagation).
/// Member instructions stay in the template folder and render live (spec §4.1 step 3).
#[allow(clippy::too_many_arguments)]
pub(super) fn create_member_seat(
    cx: &mut MutationCx<'_>,
    tpl: &TemplateRecord,
    member: &TemplateMember,
    app: &AppId,
    ts_id: &TeamspaceId,
    seat_id: &SeatId,
    clone_id: Option<&CloneId>,
    acc: &mut Acc,
    force_active: bool,
) -> Result<(), MutationError> {
    let ts = read_ts(&cx.tree, ts_id).map_err(mm)?;
    ensure_ts_live(&ts).map_err(mm)?;
    let slug = seat_slug_for(&cx.tree, &ts.loc.folder, &member.name, seat_id, None).map_err(mm)?;
    let seat_dir = layout::seat_dir(&ts.loc.folder, &slug);
    let mut rec = member_seat_record(seat_id.clone(), &tpl.id, member, ts_id, app);
    let active = member.startup == Startup::Active || force_active;
    if active {
        rec.lifecycle = Lifecycle::Active;
        rec.activation.last_op = Some(cx.op.clone());
        let clone_id = clone_id
            .ok_or_else(|| MutationError::Bug("active member without a clone id".into()))?;
        let cslug = clone_slug_for(&cx.tree, &seat_dir, &member.name, clone_id).map_err(mm)?;
        let mut clone = new_clone_record(seat_id, &member.name, clone_id.clone());
        cx.tree.put_record(
            layout::clone_record(&layout::clone_dir(&seat_dir, &cslug)),
            &mut clone,
        )?;
        created_object(acc, clone_id.to_any(), "active");
        if ts.rec.lifecycle == Lifecycle::Dormant {
            let mut t = ts.rec.clone();
            t.lifecycle = Lifecycle::Active;
            cx.tree.put_record(ts.loc.record_path.clone(), &mut t)?;
        }
    }
    cx.tree
        .put_record(layout::seat_record(&seat_dir), &mut rec)?;
    created_object(
        acc,
        seat_id.to_any(),
        member_lifecycle(member, force_active),
    );
    Ok(())
}

pub(super) fn seat_ids_of(acc: &Acc, prefix_seat: bool) -> Vec<AnyId> {
    acc.affected
        .iter()
        .filter(|a| {
            a.before.is_none()
                && a.object
                    .as_str()
                    .starts_with(if prefix_seat { "st_" } else { "cl_" })
        })
        .map(|a| a.object.clone())
        .collect()
}
