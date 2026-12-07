//! Core organizational kinds facade: registers teamspace, seat, clone, adopt, release, instructions,
//! reconnect, and manager kinds, and re-exports shared helpers for downstream callers.
use super::clone_kinds::{CloneAdd, ClonePurge, CloneRetire};
use super::kind::KindRegistry;
use super::seat_kinds::{SeatCreate, SeatDeactivate, SeatRename, SeatResurrect, SeatRetire};
use super::teamspace_kinds::{TeamspaceCreate, TeamspaceResurrect, TeamspaceRetire};
use std::sync::Arc;

#[allow(unused_imports)]
pub(crate) use super::helpers::*;
pub(crate) use super::seat_kinds::SeatActivate;

/// Registers every core kind.
pub fn register_core_kinds(reg: &mut KindRegistry) {
    reg.register(Arc::new(crate::threads::reconnect::Reconnect));
    reg.register(Arc::new(TeamspaceCreate));
    reg.register(Arc::new(crate::plan::adopt::TeamspaceAdopt));
    reg.register(Arc::new(TeamspaceRetire));
    reg.register(Arc::new(TeamspaceResurrect));
    reg.register(Arc::new(SeatCreate));
    reg.register(Arc::new(SeatActivate));
    reg.register(Arc::new(SeatDeactivate));
    reg.register(Arc::new(SeatRename));
    reg.register(Arc::new(SeatRetire));
    reg.register(Arc::new(SeatResurrect));
    reg.register(Arc::new(crate::plan::seat_adopt::SeatAdopt));
    reg.register(Arc::new(crate::plan::release::SeatRelease));
    reg.register(Arc::new(crate::plan::release::TeamspaceRelease));
    reg.register(Arc::new(CloneAdd));
    reg.register(Arc::new(CloneRetire));
    reg.register(Arc::new(ClonePurge));
    reg.register(Arc::new(crate::plan::instructions::InstructionsKind));
    crate::plan::managers::register_kinds(reg);
}
