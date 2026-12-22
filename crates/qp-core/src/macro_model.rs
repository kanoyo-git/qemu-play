use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

pub const MAX_BOOKMARKED_MACROS: usize = 5;

const FORBIDDEN_MACRO_KEYS: [&str; 12] = [
    "enter",
    "return",
    "escape",
    "esc",
    "space",
    "delete",
    "capslock",
    "capital",
    "leftshift",
    "rightshift",
    "leftctrl",
    "rightctrl",
];

const FORBIDDEN_MACRO_ALT_KEYS: [&str; 2] = ["leftalt", "rightalt"];

const RESERVED_STEMS: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MacroError {
    #[error("macro name cannot be empty")]
    EmptyName,
    #[error("macro name contains illegal characters")]
    IllegalNameCharacters,
    #[error("macro name '{0}' is reserved by the operating system")]
    ReservedName(String),
    #[error("macro '{0}' already exists")]
    DuplicateName(String),
    #[error("loop count must be at least 1")]
    LoopCountZero,
    #[error("duration must be greater than zero seconds")]
    DurationZero,
    #[error("restart interval must be greater than zero minutes")]
    RestartIntervalZero,
    #[error("invalid playback speed {0}; expected 1.0..=5.0 in 0.5 steps")]
    InvalidSpeed(String),
    #[error("key '{0}' cannot be bound as a macro shortcut")]
    ForbiddenShortcutKey(String),
    #[error("maximum of {MAX_BOOKMARKED_MACROS} bookmarked macros exceeded")]
    BookmarkLimitExceeded,
    #[error("segment references missing macro '{0}'")]
    MissingSegmentSource(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MacroKind {
    #[default]
    Single,
    Composite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MacroLoopMode {
    #[default]
    Count,
    Duration,
    Infinite,
}

/// Discrete playback speed options: `1.0x` through `5.0x` in `0.5x` steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct MacroSpeed(u8);

impl MacroSpeed {
    pub const ALL: [Self; 9] = [
        Self(2),
        Self(3),
        Self(4),
        Self(5),
        Self(6),
        Self(7),
        Self(8),
        Self(9),
        Self(10),
    ];

    pub fn one() -> Self {
        Self(2)
    }

    pub fn from_f32(value: f32) -> Result<Self, MacroError> {
        if !value.is_finite() {
            return Err(MacroError::InvalidSpeed(value.to_string()));
        }
        let doubled = (value * 2.0).round();
        if (value * 2.0 - doubled).abs() > 1e-4 {
            return Err(MacroError::InvalidSpeed(value.to_string()));
        }
        let idx = doubled as i32;
        if !(2..=10).contains(&idx) {
            return Err(MacroError::InvalidSpeed(value.to_string()));
        }
        Ok(Self(idx as u8))
    }

    pub fn as_f32(self) -> f32 {
        (self.0 as f32) * 0.5
    }

    pub fn label(self) -> String {
        format!("{:.1}x", self.as_f32())
    }
}

impl Serialize for MacroSpeed {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.as_f32())
    }
}

impl<'de> Deserialize<'de> for MacroSpeed {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let val = f32::deserialize(deserializer)?;
        Self::from_f32(val).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MacroEventKind {
    PointerDown,
    PointerUp,
    PointerMove,
    SecondaryDown,
    SecondaryUp,
    Wheel,
    Touch,
    KeyDown,
    KeyUp,
    Text,
    Wait,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Aux1,
    Aux2,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacroEvent {
    pub timestamp_ms: u64,
    #[serde(default)]
    pub delta_ms: u64,
    pub event_type: MacroEventKind,
    #[serde(default)]
    pub x_norm: Option<f32>,
    #[serde(default)]
    pub y_norm: Option<f32>,
    #[serde(default)]
    pub button: Option<PointerButton>,
    #[serde(default)]
    pub slot_id: Option<u8>,
    #[serde(default)]
    pub wheel_delta: Option<i32>,
    #[serde(default)]
    pub key_name: Option<String>,
    #[serde(default)]
    pub text_payload: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MacroSettings {
    pub loop_mode: MacroLoopMode,
    pub loop_count: u32,
    pub duration_seconds: u32,
    pub loop_interval_seconds: u32,
    pub speed: MacroSpeed,
    pub run_on_instance_start: bool,
    pub hide_manager_on_finish: bool,
    pub restart_instance_enabled: bool,
    pub restart_after_minutes: u32,
}

impl Default for MacroSettings {
    fn default() -> Self {
        Self {
            loop_mode: MacroLoopMode::Count,
            loop_count: 1,
            duration_seconds: 0,
            loop_interval_seconds: 0,
            speed: MacroSpeed::one(),
            run_on_instance_start: false,
            hide_manager_on_finish: false,
            restart_instance_enabled: false,
            restart_after_minutes: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositeSegment {
    pub order_index: usize,
    pub macro_names: Vec<String>,
    #[serde(default = "default_loop_count")]
    pub loop_count: u32,
    #[serde(default)]
    pub loop_interval_seconds: u32,
    #[serde(default)]
    pub delay_next_seconds: u32,
    #[serde(default)]
    pub speed: MacroSpeed,
}

fn default_loop_count() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacroScript {
    pub id: String,
    pub name: String,
    pub file_stem: String,
    pub created_at: String,
    #[serde(default)]
    pub kind: MacroKind,
    #[serde(default)]
    pub events: Vec<MacroEvent>,
    #[serde(default)]
    pub segments: Vec<CompositeSegment>,
    #[serde(default)]
    pub embedded_sources: Vec<MacroScript>,
    #[serde(default)]
    pub settings: MacroSettings,
    #[serde(default)]
    pub shortcut_key: Option<String>,
    #[serde(default)]
    pub bookmarked: bool,
}

pub fn validate_macro_name(name: &str, existing_names: &[&str]) -> Result<(), MacroError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(MacroError::EmptyName);
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(MacroError::IllegalNameCharacters);
    }
    let upper = trimmed.to_ascii_uppercase();
    if RESERVED_STEMS.contains(&upper.as_str()) {
        return Err(MacroError::ReservedName(trimmed.to_string()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if existing_names
        .iter()
        .any(|e| e.trim().to_ascii_lowercase() == lower)
    {
        return Err(MacroError::DuplicateName(trimmed.to_string()));
    }
    Ok(())
}

pub fn validate_macro_settings(settings: &MacroSettings) -> Result<(), MacroError> {
    if settings.loop_mode == MacroLoopMode::Count && settings.loop_count < 1 {
        return Err(MacroError::LoopCountZero);
    }
    if settings.loop_mode == MacroLoopMode::Duration && settings.duration_seconds == 0 {
        return Err(MacroError::DurationZero);
    }
    if settings.restart_instance_enabled && settings.restart_after_minutes == 0 {
        return Err(MacroError::RestartIntervalZero);
    }
    Ok(())
}

pub fn is_forbidden_macro_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    FORBIDDEN_MACRO_KEYS.contains(&lower.as_str())
        || FORBIDDEN_MACRO_ALT_KEYS.contains(&lower.as_str())
}

pub fn validate_macro_shortcut(key: &str) -> Result<(), MacroError> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if is_forbidden_macro_key(trimmed) {
        return Err(MacroError::ForbiddenShortcutKey(trimmed.to_string()));
    }
    Ok(())
}

pub fn next_unique_name(prefix: &str, existing_names: &[&str]) -> String {
    let existing: HashSet<String> = existing_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let mut index = 1u32;
    loop {
        let candidate = format!("{prefix} ({index})");
        if !existing.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        index += 1;
    }
}

/// Flattens a composite macro into a single chronological event sequence by scaling timestamps.
pub fn flatten_composite(
    composite: &MacroScript,
    library: &HashMap<String, MacroScript>,
) -> Result<Vec<MacroEvent>, MacroError> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    flatten_inner(
        composite,
        library,
        composite.settings.speed.as_f32(),
        &mut 0u64,
        &mut visited,
        &mut out,
    )?;
    Ok(out)
}

fn flatten_inner(
    macro_doc: &MacroScript,
    library: &HashMap<String, MacroScript>,
    parent_speed: f32,
    offset_ms: &mut u64,
    visited: &mut HashSet<String>,
    out: &mut Vec<MacroEvent>,
) -> Result<(), MacroError> {
    if macro_doc.kind == MacroKind::Single {
        let mut last_ts = *offset_ms;
        for ev in &macro_doc.events {
            let scaled = (ev.timestamp_ms as f64 / parent_speed as f64).floor() as u64;
            let ts = (*offset_ms).saturating_add(scaled);
            let mut cloned = ev.clone();
            cloned.timestamp_ms = ts;
            cloned.delta_ms = ts.saturating_sub(last_ts);
            last_ts = ts;
            out.push(cloned);
        }
        *offset_ms = last_ts;
        return Ok(());
    }

    if !visited.insert(macro_doc.name.to_ascii_lowercase()) {
        return Ok(());
    }

    let mut segments = macro_doc.segments.clone();
    segments.sort_by_key(|s| s.order_index);

    for seg in segments {
        let effective_speed = (parent_speed * seg.speed.as_f32()).max(0.5);
        for _ in 0..seg.loop_count.max(1) {
            for name in &seg.macro_names {
                let source = library
                    .get(&name.to_ascii_lowercase())
                    .or_else(|| {
                        macro_doc
                            .embedded_sources
                            .iter()
                            .find(|m| m.name.eq_ignore_ascii_case(name))
                    })
                    .ok_or_else(|| MacroError::MissingSegmentSource(name.clone()))?;
                flatten_inner(source, library, effective_speed, offset_ms, visited, out)?;
            }
            *offset_ms = offset_ms.saturating_add((seg.loop_interval_seconds as u64) * 1000);
        }
        *offset_ms = offset_ms.saturating_add((seg.delay_next_seconds as u64) * 1000);
    }

    visited.remove(&macro_doc.name.to_ascii_lowercase());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_options_cover_one_to_five_in_half_steps() {
        assert_eq!(MacroSpeed::ALL.len(), 9);
        assert_eq!(MacroSpeed::ALL[0].label(), "1.0x");
        assert_eq!(MacroSpeed::ALL[8].label(), "5.0x");
        assert!(MacroSpeed::from_f32(0.5).is_err());
        assert!(MacroSpeed::from_f32(5.5).is_err());
        assert!(MacroSpeed::from_f32(1.25).is_err());
        assert_eq!(MacroSpeed::from_f32(2.5).expect("2.5x").label(), "2.5x");
    }

    #[test]
    fn validates_names_settings_and_shortcuts() {
        assert!(validate_macro_name("", &[]).is_err());
        assert!(validate_macro_name("bad/name", &[]).is_err());
        assert!(validate_macro_name("CON", &[]).is_err());
        assert!(validate_macro_name("farm", &["Farm"]).is_err());
        assert!(validate_macro_name("Daily Quest 1", &["Farm"]).is_ok());

        let mut s = MacroSettings::default();
        assert!(validate_macro_settings(&s).is_ok());
        s.loop_count = 0;
        assert_eq!(validate_macro_settings(&s), Err(MacroError::LoopCountZero));

        s.loop_mode = MacroLoopMode::Duration;
        s.duration_seconds = 0;
        assert_eq!(validate_macro_settings(&s), Err(MacroError::DurationZero));

        s.duration_seconds = 30;
        s.restart_instance_enabled = true;
        s.restart_after_minutes = 0;
        assert_eq!(
            validate_macro_settings(&s),
            Err(MacroError::RestartIntervalZero)
        );

        assert!(validate_macro_shortcut("F").is_ok());
        assert!(validate_macro_shortcut("Enter").is_err());
        assert!(validate_macro_shortcut("LeftShift").is_err());
    }

    #[test]
    fn flatten_composite_scales_timestamps_and_adds_delays() {
        let leaf = MacroScript {
            id: "1".to_string(),
            name: "Tap".to_string(),
            file_stem: "tap".to_string(),
            created_at: "20261220T120000".to_string(),
            kind: MacroKind::Single,
            events: vec![
                MacroEvent {
                    timestamp_ms: 0,
                    delta_ms: 0,
                    event_type: MacroEventKind::PointerDown,
                    x_norm: Some(50.0),
                    y_norm: Some(50.0),
                    button: Some(PointerButton::Left),
                    slot_id: Some(0),
                    wheel_delta: None,
                    key_name: None,
                    text_payload: None,
                },
                MacroEvent {
                    timestamp_ms: 1000,
                    delta_ms: 1000,
                    event_type: MacroEventKind::PointerUp,
                    x_norm: Some(50.0),
                    y_norm: Some(50.0),
                    button: Some(PointerButton::Left),
                    slot_id: Some(0),
                    wheel_delta: None,
                    key_name: None,
                    text_payload: None,
                },
            ],
            segments: Vec::new(),
            embedded_sources: Vec::new(),
            settings: MacroSettings::default(),
            shortcut_key: None,
            bookmarked: false,
        };

        let comp = MacroScript {
            id: "2".to_string(),
            name: "Combo".to_string(),
            file_stem: "combo".to_string(),
            created_at: "20261220T120100".to_string(),
            kind: MacroKind::Composite,
            events: Vec::new(),
            segments: vec![CompositeSegment {
                order_index: 0,
                macro_names: vec!["Tap".to_string()],
                loop_count: 2,
                loop_interval_seconds: 1,
                delay_next_seconds: 0,
                speed: MacroSpeed::from_f32(2.0).expect("2.0x"),
            }],
            embedded_sources: vec![leaf],
            settings: MacroSettings::default(),
            shortcut_key: None,
            bookmarked: false,
        };

        let flat = flatten_composite(&comp, &HashMap::new()).expect("flatten");
        assert_eq!(flat.len(), 4);
        assert_eq!(flat[0].timestamp_ms, 0);
        assert_eq!(flat[1].timestamp_ms, 500);
        assert_eq!(flat[2].timestamp_ms, 1500);
        assert_eq!(flat[3].timestamp_ms, 2000);
    }
}
