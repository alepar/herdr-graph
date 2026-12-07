//! Change requests → concrete plans, plan hashing, plan store, staleness (spec §3.3). Owned by hg-zmi.6.

pub mod kinds_extra;
pub mod ops;
pub mod reminders;

pub mod adopt;
pub mod apply;
pub mod clone_kinds;
pub mod commands;
pub mod core_kinds;
pub mod grammar;
pub mod hash;
pub mod helpers;
pub mod instructions;
pub mod kind;
pub mod line_diff;
pub mod managers;
pub mod release;
pub mod seat_adopt;
pub mod seat_kinds;
pub mod store;
pub mod teamspace_kinds;
pub mod types;

#[cfg(test)]
mod tests;
