//! Low-latency input mapping, macro execution, sync mirroring, and eco-mode engine.

pub mod eco;
pub mod engine;
pub mod evdev_mouse;
pub mod gamepad;
pub mod macro_engine;
pub mod qkey;
pub mod sink;
pub mod sync;
pub mod touch_pool;
pub mod worker;

use std::path::PathBuf;

use thiserror::Error;

/// Errors surfaced by the input, scheme store, macro library, sync, and worker subsystems.
#[derive(Debug, Error)]
pub enum InputError {
    #[error("input sink error: {0}")]
    Sink(String),
    #[error("input runtime channel closed")]
    ChannelClosed,
    #[error("keymap error: {0}")]
    Keymap(#[from] qp_core::keymap::KeymapError),
    #[error("macro error: {0}")]
    Macro(#[from] qp_core::macro_model::MacroError),
    #[error("configuration error: {0}")]
    Config(#[from] qp_core::config::ConfigError),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("maximum of {max} bookmarked items exceeded")]
    TooManyBookmarks { max: usize },
    #[error("control scheme '{0}' not found")]
    SchemeNotFound(String),
    #[error("macro '{0}' not found")]
    MacroNotFound(String),
    #[error("macro '{0}' is already running")]
    MacroAlreadyRunning(String),
    #[error("invalid macro state: {0}")]
    MacroInvalidState(&'static str),
    #[error("cannot import macro from the active scripts directory: {0}")]
    SelfImportRejected(PathBuf),
    #[error("cycle detected while merging macro '{0}'")]
    MacroCycleDetected(String),
    #[error("shortcut '{0}' is already assigned to another action")]
    MacroShortcutCollision(String),
    #[error("sync conflict: {0}")]
    SyncConflict(String),
    #[error("unknown script command on line {line}: '{command}'")]
    UnknownScriptCommand { line: usize, command: String },
    #[error("script error on line {line}: {reason}")]
    ScriptError { line: usize, reason: String },
    #[error("failed to spawn input worker thread: {0}")]
    ThreadSpawn(std::io::Error),
}

pub use eco::{clamp_eco_fps, EcoController, InstanceEcoCaps, DEFAULT_ECO_FPS, MAX_ECO_FPS, MIN_ECO_FPS};
pub use engine::{
    InputGateState, KeymapperEngine, OverlayControlSnapshot, OverlaySnapshot, SchemeStore,
    PAN_STEP_INTERVAL_MS,
};
pub use evdev_mouse::EvdevMouseGrab;
pub use gamepad::{
    apply_deadzone_and_curve, apply_stick_deadzone, button_short_name, format_gamepad_token,
    GamepadConfig, GamepadPollEvent, GamepadPoller, NativeGamepadEvent, MAX_CONTROLLERS,
};
pub use macro_engine::{
    format_mm_ss_cc, speed_options, CompositeImportPolicy, ImportConflictPolicy, MacroLibrary,
    MacroPlaybackStatus, MacroPlayer, MacroRecorder, PlaybackState, RecorderState,
};
pub use qkey::{
    canonical_name_to_qnum, canonicalize_binding_token, evdev_to_qnum, gdk_ascii_keyval_to_qnum,
    gdk_event_to_canonical, gdk_keyval_to_canonical, gdk_keyval_to_qnum, is_host_meta_qnum,
    normalize_binding_token, parse_combo_tokens, qnum_to_canonical, token_matches,
};
pub use sink::{
    GuestInputEvent, GuestOrientation, HostInputEvent, HostMouseButton, InputSink, RectF,
    TouchKind, ViewportGeometry,
};
pub use sync::{
    MirroredInputEvent, SyncController, SyncRegistry, SyncRole, SyncTarget, SyncVisualState,
};
pub use touch_pool::{SlotOwner, TouchPool, MAX_POOL_SLOTS, QEMU_MULTITOUCH_MAX_SLOTS};
pub use worker::{InputHandle, InputRuntime, InputRuntimeConfig};
