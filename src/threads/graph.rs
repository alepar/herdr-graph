//! Committed graph snapshot (`teamspaces`, `seats`, `clones`, folder index) and revision cache.
use crate::model::clone::CloneRecord;
use crate::model::common::{Channel, CloneLifecycle, CommitId, Lifecycle};
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{AnyId, CloneId, IdKind, OpId, SeatId, TeamspaceId};
use crate::ports::store::{RepoPath, StoreError};
use crate::ports::threads::ChannelScope;
use crate::store::layout;
use crate::store::tree::TreeRead;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Whether `c` is a live (non-retired, non-tombstone) clone other than `exclude` holding `seat`.
pub(crate) fn is_live_seat_holder(c: &CloneRecord, exclude: &CloneId, seat: &str) -> bool {
    c.id != *exclude
        && c.lifecycle != CloneLifecycle::Retired
        && !c.is_tombstone()
        && c.threads_seat.as_deref() == Some(seat)
}

/// Every teamspace, seat and clone record of one committed revision, plus their folder paths.
#[derive(Default)]
pub(crate) struct Graph {
    pub epoch: String,
    pub(crate) namespace_op: Option<OpId>,
    pub teamspaces: BTreeMap<TeamspaceId, TeamspaceRecord>,
    pub seats: BTreeMap<SeatId, SeatRecord>,
    pub clones: BTreeMap<CloneId, CloneRecord>,
    pub folders: BTreeMap<AnyId, RepoPath>,
}

impl Graph {
    /// Load every teamspace, seat and clone in a single hierarchical tree walk.
    pub fn load(tree: &dyn TreeRead) -> Result<Self, StoreError> {
        let marker = super::namespace::read(tree)?;
        let mut g = Graph {
            epoch: marker.as_ref().map(|t| t.epoch.clone()).unwrap_or_default(),
            namespace_op: marker.and_then(|t| t.op.parse().ok()),
            ..Default::default()
        };
        for (tloc, t) in layout::list_teamspaces(tree)? {
            for (sloc, s) in layout::list_seats(tree, &tloc.folder)? {
                for (cloc, c) in layout::list_clones(tree, &sloc.folder)? {
                    g.folders.insert(c.id.to_any(), cloc.folder);
                    g.clones.insert(c.id.clone(), c);
                }
                g.folders.insert(s.id.to_any(), sloc.folder);
                g.seats.insert(s.id.clone(), s);
            }
            g.folders.insert(t.id.to_any(), tloc.folder);
            g.teamspaces.insert(t.id.clone(), t);
        }
        Ok(g)
    }

    pub fn clone_by_any(&self, id: &AnyId) -> Option<&CloneRecord> {
        CloneId::parse(id.as_str())
            .ok()
            .and_then(|i| self.clones.get(&i))
    }

    pub fn seat_by_any(&self, id: &AnyId) -> Option<&SeatRecord> {
        SeatId::parse(id.as_str())
            .ok()
            .and_then(|i| self.seats.get(&i))
    }

    pub fn teamspace_by_any(&self, id: &AnyId) -> Option<&TeamspaceRecord> {
        TeamspaceId::parse(id.as_str())
            .ok()
            .and_then(|i| self.teamspaces.get(&i))
    }

    /// The clone bound to a Herdr pane (active clones first, then the newest).
    pub fn clone_for_pane(&self, pane: &str) -> Option<&CloneRecord> {
        self.clones
            .values()
            .filter(|c| {
                c.runtime
                    .bound
                    .as_ref()
                    .and_then(|b| b.pane_id.as_ref())
                    .is_some_and(|p| p.0 == pane)
            })
            .max_by_key(|c| (c.lifecycle == CloneLifecycle::Active, c.rev))
    }

    /// The live clone other than `exclude` holding `seat`, if any.
    pub fn live_seat_holder(&self, exclude: &CloneId, seat: &str) -> Option<&CloneRecord> {
        self.clones
            .values()
            .find(|c| is_live_seat_holder(c, exclude, seat))
    }

    fn ts_active(&self, id: &TeamspaceId) -> bool {
        self.teamspaces
            .get(id)
            .is_some_and(|t| t.lifecycle == Lifecycle::Active)
    }

    pub fn seat_active(&self, s: &SeatRecord) -> bool {
        s.lifecycle == Lifecycle::Active && self.ts_active(&s.teamspace)
    }

    pub fn clone_active(&self, c: &CloneRecord) -> bool {
        c.lifecycle == CloneLifecycle::Active
            && self.seats.get(&c.seat).is_some_and(|s| self.seat_active(s))
    }

    /// The threads seat whose memberships this clone holds (spec §3, §14.11): its recorded `threads_seat` while
    /// the clone is active, or retired and not purged. Occupancy does not matter: invitations wait for the
    /// first SessionStart and survive an agent exit, `/clear` or relaunch on the same pane.
    pub(crate) fn membership_seat(&self, c: &CloneRecord) -> Option<String> {
        let seat = c.threads_seat.as_ref()?;
        let live = match c.lifecycle {
            CloneLifecycle::Active => self.clone_active(c),
            CloneLifecycle::Retired => !c.is_tombstone(),
        };
        live.then(|| seat.clone())
    }

    pub(crate) fn rev_of(&self, object: &AnyId) -> Option<u64> {
        match object.kind() {
            IdKind::Teamspace => self.teamspace_by_any(object).map(|r| r.rev),
            IdKind::Seat => self.seat_by_any(object).map(|r| r.rev),
            IdKind::Clone => self.clone_by_any(object).map(|r| r.rev),
            _ => None,
        }
    }

    /// Attribution op of an object (spec §4.4): seat -> its activation op, clone -> its seat's, teamspace ->
    /// the newest among its seats, otherwise the nil op.
    pub(crate) fn op_for(&self, object: &AnyId) -> OpId {
        let nil = OpId::from_ulid(ulid::Ulid::nil());
        match object.kind() {
            IdKind::Seat => self
                .seat_by_any(object)
                .and_then(|s| s.activation.last_op.clone())
                .unwrap_or(nil),
            IdKind::Clone => self
                .clone_by_any(object)
                .and_then(|c| self.seats.get(&c.seat))
                .and_then(|s| s.activation.last_op.clone())
                .unwrap_or(nil),
            IdKind::Teamspace => {
                let Ok(t) = TeamspaceId::parse(object.as_str()) else {
                    return nil;
                };
                self.seats
                    .values()
                    .filter(|s| s.teamspace == t)
                    .filter_map(|s| s.activation.last_op.clone())
                    .max()
                    .unwrap_or(nil)
            }
            _ => nil,
        }
    }

    /// A teamspace or seat channel: scope, record channel, desired topic and whether the owner is active.
    pub(crate) fn channel(&self, object: &AnyId) -> Option<(ChannelScope, &Channel, String, bool)> {
        match object.kind() {
            IdKind::Teamspace => {
                let t = self.teamspace_by_any(object)?;
                Some((
                    ChannelScope::Teamspace,
                    &t.channel,
                    t.name.clone(),
                    t.lifecycle == Lifecycle::Active,
                ))
            }
            IdKind::Seat => {
                let s = self.seat_by_any(object)?;
                let ts = self.teamspaces.get(&s.teamspace)?;
                Some((
                    ChannelScope::Seat,
                    &s.channel,
                    format!("{}/{}", ts.name, s.name),
                    self.seat_active(s),
                ))
            }
            _ => None,
        }
    }

    /// The channel a notification about `object` goes to: the object's own for seats and teamspaces, the
    /// clone's seat's for clones.
    pub(crate) fn notify_channel_owner(&self, object: &AnyId) -> Option<AnyId> {
        match object.kind() {
            IdKind::Clone => self.clone_by_any(object).map(|c| c.seat.to_any()),
            _ => Some(object.clone()),
        }
    }
}

/// Shares the last loaded graph between the source and the executor (one load per committed revision).
#[derive(Default)]
pub(crate) struct GraphCache(Mutex<Option<(CommitId, Arc<Graph>)>>);

impl GraphCache {
    pub fn get(&self, tree: &dyn TreeRead, head: &CommitId) -> Result<Arc<Graph>, StoreError> {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, g)) = slot.as_ref()
            && at == head
        {
            return Ok(g.clone());
        }
        let g = Arc::new(Graph::load(tree)?);
        *slot = Some((head.clone(), g.clone()));
        Ok(g)
    }
}
