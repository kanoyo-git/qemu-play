//! Eco Mode manager with global and per-instance FPS throttling and non-destructive mute state.

use std::collections::HashMap;
use std::time::Duration;

use qp_core::models::{EcoModeState, InstanceId};
use serde::{Deserialize, Serialize};

pub const MIN_ECO_FPS: u32 = 1;
pub const MAX_ECO_FPS: u32 = 30;
pub const DEFAULT_ECO_FPS: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct PerInstanceEco {
    configured_fps: u32,
    eco_enabled: bool,
    target_fps: u32,
    /// User's explicit mute setting before Eco Mode muted audio.
    pre_eco_muted: bool,
    /// Tracks whether Eco Mode is currently overriding mute/FPS for this instance.
    eco_applied: bool,
}

/// Effective live-apply target returned to player windows and hypervisor controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceEcoCaps {
    pub eco_active: bool,
    pub effective_fps: u32,
    pub muted: bool,
}

/// Manages global and per-instance Eco Mode throttling without clobbering manual mute settings.
#[derive(Debug, Clone)]
pub struct EcoController {
    global_enabled: bool,
    global_target_fps: u32,
    instances: HashMap<InstanceId, PerInstanceEco>,
}

impl Default for EcoController {
    fn default() -> Self {
        Self::new(DEFAULT_ECO_FPS)
    }
}

impl EcoController {
    pub fn new(global_target_fps: u32) -> Self {
        Self {
            global_enabled: false,
            global_target_fps: clamp_eco_fps(global_target_fps),
            instances: HashMap::new(),
        }
    }

    pub fn from_state(state: EcoModeState) -> Self {
        let mut controller = Self::new(state.target_fps);
        controller.global_enabled = state.enabled;
        controller
    }

    pub fn to_state(&self) -> EcoModeState {
        EcoModeState {
            enabled: self.global_enabled,
            target_fps: self.global_target_fps,
            muted_by_eco: self.global_enabled,
        }
    }

    pub fn register_instance(&mut self, id: InstanceId, configured_fps: u32, explicit_muted: bool) {
        let eco_applied = self.global_enabled;
        self.instances.insert(
            id,
            PerInstanceEco {
                configured_fps: configured_fps.max(1),
                eco_enabled: false,
                target_fps: self.global_target_fps,
                pre_eco_muted: explicit_muted,
                eco_applied,
            },
        );
    }

    pub fn unregister_instance(&mut self, id: &InstanceId) {
        self.instances.remove(id);
    }

    /// Updates an instance's normal (non-eco) FPS cap.
    pub fn set_configured_fps(&mut self, id: &InstanceId, fps: u32) {
        if let Some(inst) = self.instances.get_mut(id) {
            inst.configured_fps = fps.max(1);
        }
    }

    /// Updates the user's explicit audio mute flag without breaking Eco Mode restoration.
    pub fn set_explicit_mute(&mut self, id: &InstanceId, muted: bool) {
        if let Some(inst) = self.instances.get_mut(id) {
            inst.pre_eco_muted = muted;
        }
    }

    /// Returns whether the global manager FPS slider should be locked while global Eco is active.
    pub fn is_global_fps_slider_disabled(&self) -> bool {
        self.global_enabled
    }

    pub fn is_global_enabled(&self) -> bool {
        self.global_enabled
    }

    pub fn global_target_fps(&self) -> u32 {
        self.global_target_fps
    }

    pub fn set_global_target_fps(&mut self, fps: u32) {
        self.global_target_fps = clamp_eco_fps(fps);
    }

    /// Enables or disables global Eco Mode across all registered instances.
    pub fn set_global_enabled(&mut self, enabled: bool) -> Vec<(InstanceId, InstanceEcoCaps)> {
        self.global_enabled = enabled;
        let ids: Vec<InstanceId> = self.instances.keys().cloned().collect();
        let mut updates = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(caps) = self.recompute_instance(&id) {
                updates.push((id, caps));
            }
        }
        updates
    }

    /// Toggles per-instance Eco Mode with an optional custom FPS target (`1..=30`).
    pub fn set_instance_enabled(
        &mut self,
        id: &InstanceId,
        enabled: bool,
        target_fps: Option<u32>,
    ) -> Option<InstanceEcoCaps> {
        let inst = self.instances.get_mut(id)?;
        inst.eco_enabled = enabled;
        if let Some(fps) = target_fps {
            inst.target_fps = clamp_eco_fps(fps);
        }
        self.recompute_instance(id)
    }

    pub fn effective_caps(&self, id: &InstanceId) -> Option<InstanceEcoCaps> {
        let inst = self.instances.get(id)?;
        let active = self.global_enabled || inst.eco_enabled;
        let effective_fps = if self.global_enabled && inst.eco_enabled {
            self.global_target_fps.min(inst.target_fps)
        } else if self.global_enabled {
            self.global_target_fps
        } else if inst.eco_enabled {
            inst.target_fps
        } else {
            inst.configured_fps
        };
        let muted = if active { true } else { inst.pre_eco_muted };
        Some(InstanceEcoCaps {
            eco_active: active,
            effective_fps,
            muted,
        })
    }

    /// Returns `Some(fps)` when Eco Mode is active on the instance so player chrome can display an indicator pill.
    pub fn badge_fps(&self, id: &InstanceId) -> Option<u32> {
        let caps = self.effective_caps(id)?;
        caps.eco_active.then_some(caps.effective_fps)
    }

    pub fn all_effective_caps(&self) -> Vec<(InstanceId, InstanceEcoCaps)> {
        self.instances
            .keys()
            .filter_map(|id| self.effective_caps(id).map(|caps| (id.clone(), caps)))
            .collect()
    }

    /// Returns the minimum interval between presented frames while Eco Mode is active on `id`.
    pub fn frame_interval(&self, id: &InstanceId) -> Option<Duration> {
        let caps = self.effective_caps(id)?;
        caps.eco_active
            .then(|| Duration::from_secs_f64(1.0 / caps.effective_fps.max(1) as f64))
    }

    fn recompute_instance(&mut self, id: &InstanceId) -> Option<InstanceEcoCaps> {
        let active = {
            let inst = self.instances.get(id)?;
            self.global_enabled || inst.eco_enabled
        };
        let inst = self.instances.get_mut(id)?;
        inst.eco_applied = active;
        self.effective_caps(id)
    }
}

pub fn clamp_eco_fps(fps: u32) -> u32 {
    fps.clamp(MIN_ECO_FPS, MAX_ECO_FPS)
}
