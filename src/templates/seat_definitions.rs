//! Live seat-definition dependencies and propagation, sharing the normal template edit transaction.
use crate::model::application::ApplicationRecord;
use crate::model::change::ReliedOn;
use crate::model::common::{AppLifecycle, Lifecycle};
use crate::model::effective::{
    EffectiveSeatConfig, referenced_seat_template, resolve_with_seat_template, session_replacements,
};
use crate::model::seat::SeatRecord;
use crate::model::template::{TemplateKind, TemplateMember, TemplateRecord};
use crate::model::{SeatId, TeamspaceId, TemplateId};
use crate::plan::core_kinds::{TsInfo, rev_of};
use crate::plan::kind::PlanError;
use crate::plan::types::PlanEffect;
use crate::ports::store::{ObjectLocation, StoreError, unresolved};
use crate::store::layout;
use crate::store::tree::TreeRead;
use crate::templates::kinds::{AppEdit, EditPlan, Outcome};
use crate::templates::withdrawal::membership;
use std::collections::{BTreeSet, HashMap};

pub(crate) fn template_dependencies(
    tree: &dyn TreeRead,
    template: &TemplateRecord,
) -> Result<Vec<ReliedOn>, PlanError> {
    let mut revisions = Vec::new();
    let mut seen = BTreeSet::new();
    for member in &template.members {
        if let Some(shared) = referenced_seat_template(tree, Some(member))?
            && seen.insert(shared.id.clone())
        {
            revisions.push(rev_of(shared.id, shared.rev));
        }
    }
    Ok(revisions)
}

fn referenced_seat_template_from<'a>(
    templates: &'a HashMap<TemplateId, TemplateRecord>,
    member: Option<&TemplateMember>,
) -> Result<Option<&'a TemplateRecord>, StoreError> {
    let Some((holder, id)) = member.and_then(|m| Some((&m.id, m.seat_template.as_ref()?))) else {
        return Ok(None);
    };
    let no_template = || unresolved(holder, "seat_template", id);
    let rec = templates.get(id).ok_or_else(no_template)?;
    if rec.kind != TemplateKind::Seat {
        return Err(no_template().because("is not a seat template"));
    }
    if !rec.members.is_empty() || !rec.relationships.is_empty() {
        return Err(no_template().because("is a seat template that contains team structure"));
    }
    Ok(Some(rec))
}

fn template_dependencies_from(
    templates: &HashMap<TemplateId, TemplateRecord>,
    template: &TemplateRecord,
) -> Result<Vec<ReliedOn>, PlanError> {
    let mut revisions = Vec::new();
    let mut seen = BTreeSet::new();
    for member in &template.members {
        if let Some(shared) = referenced_seat_template_from(templates, Some(member))?
            && seen.insert(shared.id.clone())
        {
            revisions.push(rev_of(shared.id.clone(), shared.rev));
        }
    }
    Ok(revisions)
}

struct LoadedOrg {
    templates: HashMap<TemplateId, TemplateRecord>,
    teamspaces: HashMap<TeamspaceId, TsInfo>,
    seats: Vec<(ObjectLocation, SeatRecord)>,
    apps: Vec<(ObjectLocation, ApplicationRecord)>,
}

impl LoadedOrg {
    fn load(tree: &dyn TreeRead) -> Result<Self, StoreError> {
        let templates = layout::list_templates(tree)?
            .into_iter()
            .map(|(_, t)| (t.id.clone(), t))
            .collect();
        let teamspaces = layout::list_teamspaces(tree)?
            .into_iter()
            .map(|(loc, rec)| (rec.id.clone(), TsInfo { loc, rec }))
            .collect();
        let seats = layout::all_seats(tree)?;
        let apps = layout::list_applications(tree)?;
        Ok(Self {
            templates,
            teamspaces,
            seats,
            apps,
        })
    }

    fn ts(&self, id: &TeamspaceId) -> Result<&TsInfo, PlanError> {
        self.teamspaces
            .get(id)
            .ok_or_else(|| PlanError::Invalid(format!("no teamspace {id}")))
    }
}

struct ReplacementScan {
    replacements: Vec<PlanEffect>,
    dependencies: Vec<ReliedOn>,
    affected: BTreeSet<SeatId>,
    replaced: BTreeSet<SeatId>,
}

fn collect_replacements(
    tree: &dyn TreeRead,
    org: &LoadedOrg,
    retiring: &BTreeSet<SeatId>,
    mut dependencies: Vec<ReliedOn>,
    mut resolve: impl FnMut(
        &SeatRecord,
        &mut Vec<ReliedOn>,
    )
        -> Result<Option<(EffectiveSeatConfig, EffectiveSeatConfig)>, PlanError>,
) -> Result<ReplacementScan, PlanError> {
    let mut replacements = Vec::new();
    let mut affected = BTreeSet::new();
    let mut replaced = BTreeSet::new();
    for (loc, seat) in &org.seats {
        if seat.lifecycle == Lifecycle::Retired || retiring.contains(&seat.id) {
            continue;
        }
        if org.ts(&seat.teamspace)?.rec.lifecycle == Lifecycle::Retired {
            continue;
        }
        let Some((old_cfg, new_cfg)) = resolve(seat, &mut dependencies)? else {
            continue;
        };
        dependencies.push(rev_of(seat.id.clone(), seat.rev));
        affected.insert(seat.id.clone());
        let clones: Vec<_> = layout::list_clones(tree, &loc.folder)?
            .into_iter()
            .map(|(_, c)| c)
            .collect();
        dependencies.extend(clones.iter().map(|c| rev_of(c.id.clone(), c.rev)));
        let effects = session_replacements(seat, &clones, &old_cfg, &new_cfg);
        if !effects.is_empty() {
            replaced.insert(seat.id.clone());
            replacements.extend(effects);
        }
    }
    Ok(ReplacementScan {
        replacements,
        dependencies,
        affected,
        replaced,
    })
}

fn attribute_active_apps(
    org: &LoadedOrg,
    scan: &ReplacementScan,
    apps: &mut Vec<AppEdit>,
    extra_consumes: impl Fn(&ApplicationRecord) -> Option<bool>,
) -> Result<(), PlanError> {
    for (_, app) in &org.apps {
        if app.lifecycle != AppLifecycle::Active {
            continue;
        }
        let Some(extra) = extra_consumes(app) else {
            continue;
        };
        let members = membership(app);
        if !extra && !members.iter().any(|id| scan.affected.contains(id)) {
            continue;
        }
        let replaced_seats = members
            .into_iter()
            .filter(|id| scan.replaced.contains(id))
            .collect();
        if let Some(existing) = apps.iter_mut().find(|a| a.app.id == app.id) {
            existing.replaced_seats = replaced_seats;
        } else {
            let ts = org.ts(&app.teamspace)?;
            if ts.rec.lifecycle == Lifecycle::Retired {
                continue;
            }
            apps.push(AppEdit {
                app: app.clone(),
                ts: TsInfo {
                    loc: ts.loc.clone(),
                    rec: ts.rec.clone(),
                },
                withdraw: vec![],
                adds: vec![],
                rel_added: vec![],
                rel_removed: vec![],
                replaced_seats,
            });
        }
    }
    Ok(())
}

pub(crate) fn compute_seat_edit(
    tree: &dyn TreeRead,
    old: &TemplateRecord,
    new: &TemplateRecord,
) -> Result<EditPlan, PlanError> {
    let graph = layout::read_graph(tree)?;
    let org = LoadedOrg::load(tree)?;
    let retiring = BTreeSet::new();
    // A seat may outlive every application after explicit reuse. Its own live reference remains
    // authoritative, and each occupied clone appears only once regardless of application count.
    let scan = collect_replacements(tree, &org, &retiring, Vec::new(), |seat, deps| {
        let Some(reference) = &seat.template_ref else {
            return Ok(None);
        };
        let Some(owner) = org.templates.get(&reference.template) else {
            return Ok(None);
        };
        let member = owner.members.iter().find(|m| m.id == reference.member);
        if member.and_then(|m| m.seat_template.as_ref()) != Some(&old.id) {
            return Ok(None);
        }
        deps.push(rev_of(owner.id.clone(), owner.rev));
        let old_cfg =
            resolve_with_seat_template(&graph.defaults, Some(owner), member, Some(old), seat);
        let new_cfg =
            resolve_with_seat_template(&graph.defaults, Some(owner), member, Some(new), seat);
        Ok(Some((old_cfg, new_cfg)))
    })?;
    let mut apps = Vec::new();
    attribute_active_apps(&org, &scan, &mut apps, |app| {
        let team = org.templates.get(&app.template)?;
        Some(
            team.members
                .iter()
                .any(|m| m.seat_template.as_ref() == Some(&old.id)),
        )
    })?;
    Ok(EditPlan {
        apps,
        replacements: scan.replacements,
        dependencies: scan.dependencies,
        warnings: vec![],
        repair_required: None,
    })
}

/// Team member edits affect canonical references even when the creating application retired.
/// Organizational withdrawal and runtime ownership are independent; only seats actually retired
/// by this edit are excluded. Attribute surviving seats to their current applications separately.
pub(crate) fn compute_team_replacements(
    tree: &dyn TreeRead,
    old: &TemplateRecord,
    new: &TemplateRecord,
    apps: &mut Vec<AppEdit>,
) -> Result<(Vec<PlanEffect>, Vec<ReliedOn>), PlanError> {
    let graph = layout::read_graph(tree)?;
    let org = LoadedOrg::load(tree)?;
    let retiring: BTreeSet<SeatId> = apps
        .iter()
        .flat_map(|a| &a.withdraw)
        .filter(|w| matches!(w.outcome, Outcome::Retire))
        .map(|w| w.seat.clone())
        .collect();
    let initial_deps = template_dependencies_from(&org.templates, old)?;
    let scan = collect_replacements(tree, &org, &retiring, initial_deps, |seat, _| {
        let Some(reference) = &seat.template_ref else {
            return Ok(None);
        };
        if reference.template != old.id {
            return Ok(None);
        }
        let old_member = old.members.iter().find(|m| m.id == reference.member);
        let new_member = new.members.iter().find(|m| m.id == reference.member);
        let old_shared = referenced_seat_template_from(&org.templates, old_member)?;
        let new_shared = referenced_seat_template_from(&org.templates, new_member)?;
        let old_cfg =
            resolve_with_seat_template(&graph.defaults, Some(old), old_member, old_shared, seat);
        let new_cfg =
            resolve_with_seat_template(&graph.defaults, Some(new), new_member, new_shared, seat);
        Ok(Some((old_cfg, new_cfg)))
    })?;
    attribute_active_apps(&org, &scan, apps, |_| Some(false))?;
    Ok((scan.replacements, scan.dependencies))
}
