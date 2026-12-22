//! Deterministic multi-touch slot pool capped to device `MaxSlots` (10 for QEMU `virtio-multitouch-pci`).

use crate::sink::{GuestInputEvent, InputSink, TouchKind};
use crate::InputError;

pub const MAX_POOL_SLOTS: usize = 16;
pub const QEMU_MULTITOUCH_MAX_SLOTS: usize = 10;
const PREFERRED_POINTER_SLOT_16: usize = 13;

/// Identifies the control or subsystem owning a virtual touch contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotOwner {
    DirectPointer,
    DirectTouch(u64),
    Tap { control_idx: u16 },
    RepeatedTap { control_idx: u16 },
    DPad { control_idx: u16 },
    AimPan { control_idx: u16 },
    AimFire { control_idx: u16 },
    FreeLook { control_idx: u16 },
    Swipe { control_idx: u16 },
    Zoom { control_idx: u16, finger: u8 },
    MobaDPad { control_idx: u16 },
    MobaSkill { control_idx: u16 },
    Rotate { control_idx: u16, finger: u8 },
    EdgeScroll { control_idx: u16 },
    Scroll { control_idx: u16 },
    Script { control_idx: u16, slot_hint: u8 },
    Macro { slot_hint: u8 },
    Gamepad { control_idx: u16 },
    Sync { slot_hint: u64 },
}

impl SlotOwner {
    /// Active movement, camera pan, fire, and direct user contacts resist eviction under slot pressure.
    pub fn is_protected(&self) -> bool {
        matches!(
            self,
            Self::AimPan { .. }
                | Self::AimFire { .. }
                | Self::DPad { .. }
                | Self::MobaDPad { .. }
                | Self::DirectPointer
        )
    }

    pub fn is_script(&self) -> bool {
        matches!(self, Self::Script { .. })
    }

    pub fn is_macro(&self) -> bool {
        matches!(self, Self::Macro { .. })
    }
}

#[derive(Debug, Clone)]
struct SlotEntry {
    owner: SlotOwner,
    last_x_px: f64,
    last_y_px: f64,
    last_sent_ix: i32,
    last_sent_iy: i32,
    acquired_seq: u64,
}

fn quantize_guest_px(x_px: f64, y_px: f64, subpixel: bool) -> (f64, f64, i32, i32) {
    if subpixel {
        let qx = (x_px * 16.0).round() as i32;
        let qy = (y_px * 16.0).round() as i32;
        (x_px, y_px, qx, qy)
    } else {
        let rx = x_px.round();
        let ry = y_px.round();
        (rx, ry, rx as i32, ry as i32)
    }
}

/// Manages virtual touch slot lifetimes and guarantees clean `End` emission on release or eviction.
pub struct TouchPool {
    capacity: usize,
    preferred_pointer_slot: usize,
    subpixel: bool,
    slots: [Option<SlotEntry>; MAX_POOL_SLOTS],
    next_seq: u64,
}

impl Default for TouchPool {
    fn default() -> Self {
        Self::new(QEMU_MULTITOUCH_MAX_SLOTS)
    }
}

impl TouchPool {
    pub fn new(max_device_slots: usize) -> Self {
        Self::new_with_subpixel(max_device_slots, false)
    }

    pub fn new_with_subpixel(max_device_slots: usize, subpixel: bool) -> Self {
        let capacity = max_device_slots.clamp(1, MAX_POOL_SLOTS);
        // Reserve slot 13 when a full 16-slot pool is available, otherwise the top valid slot.
        let preferred_pointer_slot = if capacity > PREFERRED_POINTER_SLOT_16 {
            PREFERRED_POINTER_SLOT_16
        } else {
            capacity - 1
        };
        Self {
            capacity,
            preferred_pointer_slot,
            subpixel,
            slots: std::array::from_fn(|_| None),
            next_seq: 0,
        }
    }

    pub fn set_subpixel(&mut self, enabled: bool) {
        self.subpixel = enabled;
    }

    pub fn is_subpixel(&self) -> bool {
        self.subpixel
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn preferred_pointer_slot(&self) -> usize {
        self.preferred_pointer_slot
    }

    pub fn active_count(&self) -> usize {
        self.slots[..self.capacity]
            .iter()
            .filter(|s| s.is_some())
            .count()
    }

    pub fn slot_of(&self, owner: &SlotOwner) -> Option<usize> {
        self.slots[..self.capacity]
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|e| &e.owner == owner))
    }

    pub fn owner_of(&self, slot: usize) -> Option<&SlotOwner> {
        if slot >= self.capacity {
            return None;
        }
        self.slots[slot].as_ref().map(|e| &e.owner)
    }

    pub fn last_pos(&self, owner: &SlotOwner) -> Option<(f64, f64)> {
        let slot = self.slot_of(owner)?;
        let entry = self.slots[slot].as_ref()?;
        Some((entry.last_x_px, entry.last_y_px))
    }

    /// Starts or re-anchors a contact at pixel coordinates `(x_px, y_px)`.
    pub fn begin(
        &mut self,
        owner: SlotOwner,
        x_px: f64,
        y_px: f64,
        sink: &mut dyn InputSink,
    ) -> Result<usize, InputError> {
        self.begin_excluding_slot(owner, x_px, y_px, None, sink)
    }

    /// Starts a contact while preferring a slot different from `avoid_slot` so Android/Unity
    /// never fuses an edge-recenter `ACTION_POINTER_UP` and `ACTION_POINTER_DOWN` into a jump.
    pub fn begin_excluding_slot(
        &mut self,
        owner: SlotOwner,
        x_px: f64,
        y_px: f64,
        avoid_slot: Option<usize>,
        sink: &mut dyn InputSink,
    ) -> Result<usize, InputError> {
        let (rx, ry, ix, iy) = quantize_guest_px(x_px, y_px, self.subpixel);
        if let Some(existing) = self.slot_of(&owner) {
            let changed = if let Some(entry) = self.slots[existing].as_mut() {
                entry.last_x_px = x_px;
                entry.last_y_px = y_px;
                let diff = ix != entry.last_sent_ix || iy != entry.last_sent_iy;
                if diff {
                    entry.last_sent_ix = ix;
                    entry.last_sent_iy = iy;
                }
                diff
            } else {
                false
            };
            if changed {
                sink.send(GuestInputEvent::Touch {
                    kind: TouchKind::Update,
                    slot: existing as u64,
                    x_px: rx,
                    y_px: ry,
                })?;
            }
            return Ok(existing);
        }

        let slot = self.select_slot_or_evict(&owner, avoid_slot, sink)?;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.slots[slot] = Some(SlotEntry {
            owner,
            last_x_px: x_px,
            last_y_px: y_px,
            last_sent_ix: ix,
            last_sent_iy: iy,
            acquired_seq: self.next_seq,
        });
        sink.send(GuestInputEvent::Touch {
            kind: TouchKind::Begin,
            slot: slot as u64,
            x_px: rx,
            y_px: ry,
        })?;
        Ok(slot)
    }

    /// Updates an active contact owned by `owner`. Returns `false` if the owner has no live slot.
    pub fn update(
        &mut self,
        owner: &SlotOwner,
        x_px: f64,
        y_px: f64,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let Some(slot) = self.slot_of(owner) else {
            return Ok(false);
        };
        let (rx, ry, ix, iy) = quantize_guest_px(x_px, y_px, self.subpixel);
        if let Some(entry) = self.slots[slot].as_mut() {
            entry.last_x_px = x_px;
            entry.last_y_px = y_px;
            // Suppress updates that quantize to the same unit (1 px on stock QEMU, 1/16 px on
            // patched qemuplay-qemu) so active slots never burn virtqueue entries on no-op frames.
            if ix == entry.last_sent_ix && iy == entry.last_sent_iy {
                return Ok(true);
            }
            entry.last_sent_ix = ix;
            entry.last_sent_iy = iy;
        }
        sink.send(GuestInputEvent::Touch {
            kind: TouchKind::Update,
            slot: slot as u64,
            x_px: rx,
            y_px: ry,
        })?;
        Ok(true)
    }

    /// Ends the contact owned by `owner`, emitting `TouchKind::End` at the last known position.
    pub fn end(&mut self, owner: &SlotOwner, sink: &mut dyn InputSink) -> Result<bool, InputError> {
        let Some(slot) = self.slot_of(owner) else {
            return Ok(false);
        };
        self.end_slot(slot, TouchKind::End, sink)?;
        Ok(true)
    }

    /// Ends the contact owned by `owner` at an explicit final coordinate `(x_px, y_px)`.
    pub fn end_at(
        &mut self,
        owner: &SlotOwner,
        x_px: f64,
        y_px: f64,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let Some(slot) = self.slot_of(owner) else {
            return Ok(false);
        };
        let (rx, ry, _, _) = quantize_guest_px(x_px, y_px, self.subpixel);
        self.slots[slot] = None;
        sink.send(GuestInputEvent::Touch {
            kind: TouchKind::End,
            slot: slot as u64,
            x_px: rx,
            y_px: ry,
        })?;
        Ok(true)
    }

    /// Cancels the contact owned by `owner` (used on focus loss or gesture abort).
    pub fn cancel(
        &mut self,
        owner: &SlotOwner,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let Some(slot) = self.slot_of(owner) else {
            return Ok(false);
        };
        // QEMU's virtio-multitouch handler only clears tracking_id on TouchKind::End (2);
        // emitting Cancel (3) leaves the slot stuck active in the guest.
        self.end_slot(slot, TouchKind::End, sink)?;
        Ok(true)
    }

    /// Releases every active slot matching a predicate with `TouchKind::End`.
    pub fn release_matching<F>(
        &mut self,
        mut predicate: F,
        sink: &mut dyn InputSink,
    ) -> Result<usize, InputError>
    where
        F: FnMut(&SlotOwner) -> bool,
    {
        let mut released = 0usize;
        for slot in 0..self.capacity {
            let should_release = self.slots[slot]
                .as_ref()
                .is_some_and(|e| predicate(&e.owner));
            if should_release {
                self.end_slot(slot, TouchKind::End, sink)?;
                released += 1;
            }
        }
        Ok(released)
    }

    /// Releases every active slot in deterministic slot order with `TouchKind::End`.
    pub fn release_all(&mut self, sink: &mut dyn InputSink) -> Result<usize, InputError> {
        let mut released = 0usize;
        for slot in 0..self.capacity {
            if self.slots[slot].is_some() {
                self.end_slot(slot, TouchKind::End, sink)?;
                released += 1;
            }
        }
        Ok(released)
    }

    fn end_slot(
        &mut self,
        slot: usize,
        kind: TouchKind,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        if let Some(entry) = self.slots[slot].take() {
            let (rx, ry, _, _) = quantize_guest_px(entry.last_x_px, entry.last_y_px, self.subpixel);
            sink.send(GuestInputEvent::Touch {
                kind,
                slot: slot as u64,
                x_px: rx,
                y_px: ry,
            })?;
        }
        Ok(())
    }

    fn select_slot_or_evict(
        &mut self,
        owner: &SlotOwner,
        avoid_slot: Option<usize>,
        sink: &mut dyn InputSink,
    ) -> Result<usize, InputError> {
        if matches!(owner, SlotOwner::DirectPointer)
            && avoid_slot != Some(self.preferred_pointer_slot)
            && self.slots[self.preferred_pointer_slot].is_none()
        {
            return Ok(self.preferred_pointer_slot);
        }

        // First pass: allocate lowest free non-preferred slot, skipping avoid_slot when possible.
        for slot in 0..self.capacity {
            if slot == self.preferred_pointer_slot || avoid_slot == Some(slot) {
                continue;
            }
            if self.slots[slot].is_none() {
                return Ok(slot);
            }
        }

        // Second pass: fall back to avoid_slot before touching the preferred pointer slot.
        if let Some(slot) = avoid_slot {
            if slot < self.capacity && slot != self.preferred_pointer_slot && self.slots[slot].is_none() {
                return Ok(slot);
            }
        }

        // Use the preferred pointer slot if it happens to be idle.
        if self.slots[self.preferred_pointer_slot].is_none() {
            return Ok(self.preferred_pointer_slot);
        }

        // All slots busy: evict the oldest non-protected slot first, falling back to oldest overall.
        let mut victim_unprotected: Option<(usize, u64)> = None;
        let mut victim_any: Option<(usize, u64)> = None;
        for (slot, slot_entry) in self.slots.iter().enumerate().take(self.capacity) {
            if let Some(entry) = slot_entry.as_ref() {
                if victim_any.is_none_or(|(_, seq)| entry.acquired_seq < seq) {
                    victim_any = Some((slot, entry.acquired_seq));
                }
                if !entry.owner.is_protected()
                    && victim_unprotected.is_none_or(|(_, seq)| entry.acquired_seq < seq)
                {
                    victim_unprotected = Some((slot, entry.acquired_seq));
                }
            }
        }

        let victim = victim_unprotected
            .or(victim_any)
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        tracing::debug!(
            evicted_slot = victim,
            capacity = self.capacity,
            "touch pool saturated; evicting oldest active slot"
        );
        self.end_slot(victim, TouchKind::End, sink)?;
        Ok(victim)
    }
}
