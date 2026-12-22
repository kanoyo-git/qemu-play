//! Operations Synchronizer: leader-to-follower real-time input mirroring with
//! cross-resolution normalization, cycle prevention, and live attach/detach controls.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use qp_core::models::InstanceId;
use serde::{Deserialize, Serialize};

use crate::sink::{GuestInputEvent, TouchKind, ViewportGeometry};
use crate::InputError;

/// Role of an instance inside a synchronized-operations session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncRole {
    Idle,
    Leader,
    Follower { leader_id: InstanceId },
}

/// Snapshot exposed to UI chrome for rendering leader/follower status badges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncVisualState {
    pub role: SyncRole,
    pub paused: bool,
    pub follower_ids: Vec<InstanceId>,
    pub orientation_mismatch: Vec<InstanceId>,
}

impl Default for SyncVisualState {
    fn default() -> Self {
        Self {
            role: SyncRole::Idle,
            paused: false,
            follower_ids: Vec::new(),
            orientation_mismatch: Vec::new(),
        }
    }
}

/// Normalized input packet broadcast from leader to followers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MirroredInputEvent {
    Touch {
        kind: TouchKind,
        slot: u64,
        /// Viewport-normalized percentages `[0.0, 100.0]`.
        x_norm: f64,
        y_norm: f64,
    },
    Key {
        qcode: u32,
        down: bool,
    },
    Text(String),
    NavBack,
    NavHome,
    NavRecent,
    MacroTrigger {
        macro_name: String,
    },
}

impl MirroredInputEvent {
    /// Converts a leader's guest event into a resolution-independent mirrored packet.
    /// Accelerometer tilt is intentionally excluded because games react inconsistently across synced windows.
    pub fn from_guest_event(
        event: &GuestInputEvent,
        leader_viewport: &ViewportGeometry,
    ) -> Option<Self> {
        match event {
            GuestInputEvent::Touch {
                kind,
                slot,
                x_px,
                y_px,
            } => {
                let (x_norm, y_norm) = leader_viewport.guest_px_to_norm(*x_px, *y_px);
                Some(Self::Touch {
                    kind: *kind,
                    slot: *slot,
                    x_norm: x_norm.clamp(0.0, 100.0),
                    y_norm: y_norm.clamp(0.0, 100.0),
                })
            }
            GuestInputEvent::Key { qcode, down } => Some(Self::Key {
                qcode: *qcode,
                down: *down,
            }),
            GuestInputEvent::Text(text) => Some(Self::Text(text.clone())),
            GuestInputEvent::NavBack => Some(Self::NavBack),
            GuestInputEvent::NavHome => Some(Self::NavHome),
            GuestInputEvent::NavRecent => Some(Self::NavRecent),
            GuestInputEvent::Tilt { .. } => None,
        }
    }

    /// Projects a mirrored packet into a follower's guest pixel space.
    /// Returns `None` for macro triggers (handled separately by the follower's macro engine).
    pub fn to_guest_event(&self, follower_viewport: &ViewportGeometry) -> Option<GuestInputEvent> {
        match self {
            Self::Touch {
                kind,
                slot,
                x_norm,
                y_norm,
            } => {
                let (x_px, y_px) = follower_viewport
                    .norm_to_guest_px(x_norm.clamp(0.0, 100.0), y_norm.clamp(0.0, 100.0));
                Some(GuestInputEvent::Touch {
                    kind: *kind,
                    slot: *slot,
                    x_px,
                    y_px,
                })
            }
            Self::Key { qcode, down } => Some(GuestInputEvent::Key {
                qcode: *qcode,
                down: *down,
            }),
            Self::Text(text) => Some(GuestInputEvent::Text(text.clone())),
            Self::NavBack => Some(GuestInputEvent::NavBack),
            Self::NavHome => Some(GuestInputEvent::NavHome),
            Self::NavRecent => Some(GuestInputEvent::NavRecent),
            Self::MacroTrigger { .. } => None,
        }
    }
}

/// Destination handle representing a running follower instance.
pub trait SyncTarget: Send + Sync {
    fn instance_id(&self) -> &InstanceId;
    fn viewport(&self) -> ViewportGeometry;
    fn send_mirrored(&self, event: MirroredInputEvent) -> Result<(), InputError>;
}

/// Shared registry enforcing mutual exclusion across active sync sessions
/// (no self-sync, no `A -> B -> C` chains, no `A <-> B` feedback cycles).
#[derive(Debug, Default)]
pub struct SyncRegistry {
    leaders: HashMap<InstanceId, HashSet<InstanceId>>,
    followers: HashMap<InstanceId, InstanceId>,
}

impl SyncRegistry {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::default()))
    }

    pub fn is_participating(&self, id: &InstanceId) -> bool {
        self.leaders.contains_key(id) || self.followers.contains_key(id)
    }

    pub fn is_follower(&self, id: &InstanceId) -> bool {
        self.followers.contains_key(id)
    }

    pub fn leader_of(&self, follower: &InstanceId) -> Option<&InstanceId> {
        self.followers.get(follower)
    }

    /// Lists running instance IDs eligible to join `leader_id`'s sync session.
    pub fn eligible_followers(
        &self,
        leader_id: &InstanceId,
        running_instances: &[InstanceId],
    ) -> Vec<InstanceId> {
        let own_followers = self.leaders.get(leader_id);
        running_instances
            .iter()
            .filter(|cand| {
                if *cand == leader_id {
                    return false;
                }
                if own_followers.is_some_and(|set| set.contains(*cand)) {
                    return true;
                }
                !self.is_participating(cand)
            })
            .cloned()
            .collect()
    }

    pub fn attach(
        &mut self,
        leader_id: &InstanceId,
        follower_id: &InstanceId,
    ) -> Result<(), InputError> {
        if leader_id == follower_id {
            return Err(InputError::SyncConflict(
                "instance cannot synchronize with itself".to_string(),
            ));
        }
        // Prevent chaining (if this leader is already someone's follower).
        if let Some(upstream) = self.followers.get(leader_id) {
            return Err(InputError::SyncConflict(format!(
                "leader '{leader_id}' is already following '{upstream}'"
            )));
        }
        // Prevent pulling another active leader in as a follower (avoids A <-> B or A -> B -> C).
        if self.leaders.contains_key(follower_id) {
            return Err(InputError::SyncConflict(format!(
                "target '{follower_id}' is already leading another sync group"
            )));
        }
        if let Some(existing_leader) = self.followers.get(follower_id) {
            if existing_leader != leader_id {
                return Err(InputError::SyncConflict(format!(
                    "target '{follower_id}' is already following '{existing_leader}'"
                )));
            }
            return Ok(());
        }
        self.followers
            .insert(follower_id.clone(), leader_id.clone());
        self.leaders
            .entry(leader_id.clone())
            .or_default()
            .insert(follower_id.clone());
        Ok(())
    }

    pub fn detach(&mut self, leader_id: &InstanceId, follower_id: &InstanceId) {
        if self
            .followers
            .get(follower_id)
            .is_some_and(|l| l == leader_id)
        {
            self.followers.remove(follower_id);
        }
        let empty = if let Some(set) = self.leaders.get_mut(leader_id) {
            set.remove(follower_id);
            set.is_empty()
        } else {
            false
        };
        if empty {
            self.leaders.remove(leader_id);
        }
    }

    pub fn stop_leader(&mut self, leader_id: &InstanceId) {
        if let Some(set) = self.leaders.remove(leader_id) {
            for follower in set {
                if self
                    .followers
                    .get(&follower)
                    .is_some_and(|l| l == leader_id)
                {
                    self.followers.remove(&follower);
                }
            }
        }
    }

    /// Removes a closed instance whether it acted as leader or follower.
    pub fn instance_closed(&mut self, id: &InstanceId) {
        self.stop_leader(id);
        if let Some(leader) = self.followers.remove(id) {
            let empty = if let Some(set) = self.leaders.get_mut(&leader) {
                set.remove(id);
                set.is_empty()
            } else {
                false
            };
            if empty {
                self.leaders.remove(&leader);
            }
        }
    }
}

/// Per-instance controller managing mirroring membership, pause/resume, and broadcast fanout.
pub struct SyncController {
    instance_id: InstanceId,
    role: SyncRole,
    paused: bool,
    macro_sync_enabled: bool,
    followers: Vec<Arc<dyn SyncTarget>>,
    registry: Option<Arc<Mutex<SyncRegistry>>>,
    leader_viewport: ViewportGeometry,
}

impl SyncController {
    pub fn new(instance_id: InstanceId, registry: Option<Arc<Mutex<SyncRegistry>>>) -> Self {
        Self {
            instance_id,
            role: SyncRole::Idle,
            paused: false,
            macro_sync_enabled: false,
            followers: Vec::new(),
            registry,
            leader_viewport: ViewportGeometry::default(),
        }
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    pub fn role(&self) -> &SyncRole {
        &self.role
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn is_leader(&self) -> bool {
        matches!(self.role, SyncRole::Leader)
    }

    pub fn is_follower(&self) -> bool {
        matches!(self.role, SyncRole::Follower { .. })
    }

    pub fn set_macro_sync_enabled(&mut self, enabled: bool) {
        self.macro_sync_enabled = enabled;
    }

    pub fn macro_sync_enabled(&self) -> bool {
        self.macro_sync_enabled
    }

    pub fn update_viewport(&mut self, viewport: ViewportGeometry) {
        self.leader_viewport = viewport;
    }

    /// Starts (or replaces) a leader session targeting the supplied running followers.
    pub fn start(&mut self, targets: Vec<Arc<dyn SyncTarget>>) -> Result<(), InputError> {
        self.stop();
        if targets.is_empty() {
            return Ok(());
        }
        let mut attached = Vec::with_capacity(targets.len());
        let mut seen = HashSet::new();
        for target in targets {
            let fid = target.instance_id().clone();
            if fid == self.instance_id {
                self.rollback_attached(&attached);
                return Err(InputError::SyncConflict(
                    "cannot synchronize an instance with itself".to_string(),
                ));
            }
            if !seen.insert(fid.clone()) {
                continue;
            }
            if let Some(reg) = &self.registry {
                if let Err(err) = reg.lock().attach(&self.instance_id, &fid) {
                    self.rollback_attached(&attached);
                    return Err(err);
                }
            }
            attached.push(fid);
            self.followers.push(target);
        }
        self.role = SyncRole::Leader;
        self.paused = false;
        Ok(())
    }

    /// Live-attaches an additional follower while syncing (or transitions `Idle -> Leader`).
    pub fn attach_follower(&mut self, target: Arc<dyn SyncTarget>) -> Result<(), InputError> {
        let fid = target.instance_id().clone();
        if fid == self.instance_id {
            return Err(InputError::SyncConflict(
                "cannot synchronize an instance with itself".to_string(),
            ));
        }
        if matches!(self.role, SyncRole::Follower { .. }) {
            return Err(InputError::SyncConflict(
                "follower cannot attach downstream followers".to_string(),
            ));
        }
        if self.followers.iter().any(|f| f.instance_id() == &fid) {
            return Ok(());
        }
        if let Some(reg) = &self.registry {
            reg.lock().attach(&self.instance_id, &fid)?;
        }
        self.followers.push(target);
        self.role = SyncRole::Leader;
        Ok(())
    }

    /// Detaches a follower; automatically stops leader broadcasting if zero followers remain.
    pub fn detach_follower(&mut self, follower_id: &InstanceId) {
        self.followers.retain(|f| f.instance_id() != follower_id);
        if let Some(reg) = &self.registry {
            reg.lock().detach(&self.instance_id, follower_id);
        }
        if self.followers.is_empty() && matches!(self.role, SyncRole::Leader) {
            self.role = SyncRole::Idle;
            self.paused = false;
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if matches!(self.role, SyncRole::Leader) {
            self.paused = paused;
        }
    }

    pub fn pause(&mut self) {
        self.set_paused(true);
    }

    pub fn resume(&mut self) {
        self.set_paused(false);
    }

    pub fn stop(&mut self) {
        if let Some(reg) = &self.registry {
            reg.lock().stop_leader(&self.instance_id);
        }
        self.followers.clear();
        self.role = SyncRole::Idle;
        self.paused = false;
    }

    /// Mirrors a leader's emitted guest event to all active followers.
    /// Automatically detaches followers whose channel has closed.
    pub fn mirror_guest_event(
        &mut self,
        event: &GuestInputEvent,
        leader_viewport: &ViewportGeometry,
    ) {
        self.leader_viewport = *leader_viewport;
        if !matches!(self.role, SyncRole::Leader) || self.paused || self.followers.is_empty() {
            return;
        }
        let Some(packet) = MirroredInputEvent::from_guest_event(event, leader_viewport) else {
            return;
        };
        self.broadcast(packet);
    }

    /// Mirrors a macro trigger if explicit opt-in macro sync is enabled.
    pub fn mirror_macro_trigger(&mut self, macro_name: &str) {
        if !self.macro_sync_enabled
            || !matches!(self.role, SyncRole::Leader)
            || self.paused
            || self.followers.is_empty()
        {
            return;
        }
        self.broadcast(MirroredInputEvent::MacroTrigger {
            macro_name: macro_name.to_string(),
        });
    }

    pub fn visual_state(&self) -> SyncVisualState {
        let mut follower_ids = Vec::with_capacity(self.followers.len());
        let mut orientation_mismatch = Vec::new();
        let leader_quarter = self.leader_viewport.orientation.is_quarter_turn();
        for f in &self.followers {
            let fid = f.instance_id().clone();
            if f.viewport().orientation.is_quarter_turn() != leader_quarter {
                orientation_mismatch.push(fid.clone());
            }
            follower_ids.push(fid);
        }
        SyncVisualState {
            role: self.role.clone(),
            paused: self.paused,
            follower_ids,
            orientation_mismatch,
        }
    }

    fn broadcast(&mut self, packet: MirroredInputEvent) {
        let mut dead = Vec::new();
        for target in &self.followers {
            if let Err(err) = target.send_mirrored(packet.clone()) {
                tracing::warn!(
                    follower = %target.instance_id(),
                    ?err,
                    "detaching unreachable sync follower"
                );
                dead.push(target.instance_id().clone());
            }
        }
        for fid in dead {
            self.detach_follower(&fid);
        }
    }

    fn rollback_attached(&self, attached: &[InstanceId]) {
        if let Some(reg) = &self.registry {
            let mut guard = reg.lock();
            for fid in attached {
                guard.detach(&self.instance_id, fid);
            }
        }
    }
}

impl Drop for SyncController {
    fn drop(&mut self) {
        self.stop();
    }
}
