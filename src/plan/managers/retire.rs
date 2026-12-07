//! Node-manager retirement guard (hg-k4l.8): `make_plan` refuses a plan whose effects, induced ones included,
//! retire, deactivate, move or close the live node manager, or all of its live clones. The node manager is the
//! root of every escalation chain and must always be open, so the role is moved first (`node-manager set`).
//! The one exception is a release (`seat release`, `teamspace release`, undo of an adoption) that takes the
//! node manager together with every other live seat: the graph's last seat can go, and the release clears
//! graph.toml `node_manager_seat` back to unassigned (`release_clearing`).
//!
//! `clone.rebind` re-points a clone at a pane and does not move the seat; it is not a placement change and stays
//! allowed (it is how a stale binding is repaired). No kind moves a seat between teamspaces today; one that does
//! must emit an effect this table refuses.
use super::{NODE_MANAGER_SET_USAGE, graph_node_manager_effect};
use crate::model::change::ReliedOn;
use crate::model::common::{CloneLifecycle, Lifecycle};
use crate::model::manager::live_node_manager;
use crate::model::{AnyId, CloneId, SeatId};
use crate::plan::kind::PlanError;
use crate::plan::types::{PlanEffect, effect_kind};
use crate::ports::store::StoreError;
use crate::store::layout;
use crate::store::tree::TreeRead;
use std::collections::BTreeSet;

/// A release of `releasing` that takes the live node manager with it is allowed only when no other seat is
/// live: then it clears graph.toml `node_manager_seat` back to unassigned. Returns the clearing effect and its
/// graph.toml relied_on, or None when the release does not touch the node manager or other seats are live.
pub fn release_clearing(
    tree: &dyn TreeRead,
    releasing: &[SeatId],
) -> Result<Option<(PlanEffect, ReliedOn)>, StoreError> {
    let Some(nm) = live_node_manager(tree)? else {
        return Ok(None);
    };
    if !releasing.contains(&nm) {
        return Ok(None);
    }
    let others_live = layout::all_seats(tree)?
        .iter()
        .any(|(_, s)| s.lifecycle != Lifecycle::Retired && !releasing.contains(&s.id));
    if others_live {
        return Ok(None);
    }
    Ok(Some(graph_node_manager_effect(tree, Some(&nm), None)?))
}

pub fn refuse_node_manager_retirement(
    tree: &dyn TreeRead,
    effects: &[PlanEffect],
) -> Result<(), PlanError> {
    if !effects.iter().any(PlanEffect::is_retire_or_close) {
        return Ok(());
    }
    let Some(nm) = layout::read_graph(tree)?.node_manager_seat else {
        return Ok(());
    };
    let all_seats = layout::all_seats(tree)?;
    let Some((loc, rec)) = all_seats.iter().find(|(_, s)| s.id == nm) else {
        return Ok(());
    };
    if rec.lifecycle == Lifecycle::Retired {
        return Ok(());
    }
    let (seat, ts): (AnyId, AnyId) = (nm.to_any(), rec.teamspace.to_any());
    let refuse = |what: &str| {
        Err(PlanError::Invalid(format!(
            "node manager {} ({nm}) cannot be {what}; move the role first with {NODE_MANAGER_SET_USAGE}",
            rec.name
        )))
    };
    let refuse_release = || {
        Err(PlanError::Invalid(format!(
            "node manager {} ({nm}) cannot be released while other seats are live; move the role first with {NODE_MANAGER_SET_USAGE}",
            rec.name
        )))
    };
    // A release is clean only when it clears the role and takes every live seat with it.
    let clears = effects.iter().any(|e| e.clears_node_manager(&nm));
    let clean_release = if clears {
        let released: BTreeSet<SeatId> = effects
            .iter()
            .filter(|e| e.kind == effect_kind::SEAT_RELEASE)
            .filter_map(|e| SeatId::try_from(e.object.clone()).ok())
            .collect();
        all_seats
            .iter()
            .all(|(_, s)| s.lifecycle == Lifecycle::Retired || released.contains(&s.id))
    } else {
        false
    };
    for e in effects {
        match (e.kind.as_str(), &e.object) {
            (effect_kind::SEAT_RETIRE, o) if *o == seat => return refuse("retired"),
            (effect_kind::SEAT_RELEASE, o) if *o == seat && !clean_release => {
                return refuse_release();
            }
            (effect_kind::SEAT_DEACTIVATE, o) if *o == seat => return refuse("deactivated"),
            (effect_kind::RUNTIME_CLOSE_TAB, o) if *o == seat => {
                return refuse("moved or closed");
            }
            (effect_kind::TEAMSPACE_RETIRE | effect_kind::RUNTIME_CLOSE_WORKSPACE, o)
                if *o == ts =>
            {
                return refuse("moved or closed");
            }
            (effect_kind::TEAMSPACE_RELEASE, o) if *o == ts && !clean_release => {
                return refuse_release();
            }
            _ => {}
        }
    }
    let has_clone_effect = effects.iter().any(|e| {
        matches!(
            e.kind.as_str(),
            effect_kind::CLONE_RETIRE | effect_kind::RUNTIME_CLOSE_PANE
        )
    });
    if !has_clone_effect {
        return Ok(());
    }
    let live: BTreeSet<CloneId> = layout::list_clones(tree, &loc.folder)?
        .into_iter()
        .filter(|(_, c)| c.lifecycle != CloneLifecycle::Retired)
        .map(|(_, c)| c.id)
        .collect();
    if live.is_empty() {
        return Ok(());
    }
    let covers_all_clones = |kind: &str| {
        let hit: BTreeSet<CloneId> = effects
            .iter()
            .filter(|e| e.kind == kind)
            .filter_map(|e| CloneId::try_from(e.object.clone()).ok())
            .collect();
        live.is_subset(&hit)
    };
    if covers_all_clones(effect_kind::CLONE_RETIRE) {
        return refuse("retired");
    }
    if covers_all_clones(effect_kind::RUNTIME_CLOSE_PANE) {
        return refuse("deactivated");
    }
    Ok(())
}
