use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qp_core::keymap::{
    default_profile_fallback, AdsModifier, ControlItem, ControlKind, ControlScheme,
    ControlSchemeFile, DirectionKeys, ExclusiveConfig, GamepadMode, MobaCancelConfig, MobaCastMode,
    OverlayConfig, Point2D, RecenterConfig, SchemeOrigin, SpeedModifier, SubActionPoint,
    UnmappedKeyPolicy, SCHEMA_VERSION,
};
use qp_core::macro_model::{
    CompositeSegment, MacroEvent, MacroEventKind, MacroKind, MacroLoopMode, MacroSettings,
    MacroSpeed, PointerButton,
};
use qp_core::models::{InstanceId, LocalizedText};
use qp_core::paths::AppPaths;
use qp_input::eco::{EcoController, DEFAULT_ECO_FPS};
use qp_input::engine::{InputGateState, KeymapperEngine, SchemeStore};
use qp_input::gamepad::{apply_deadzone_and_curve, apply_stick_deadzone, GamepadConfig, GamepadPoller};
use qp_input::macro_engine::{
    CompositeImportPolicy, ImportConflictPolicy, MacroLibrary, MacroPlayer, MacroRecorder,
    PlaybackState, RecorderState,
};
use qp_input::qkey::{
    canonical_name_to_qnum, canonicalize_binding_token, evdev_to_qnum, gdk_event_to_canonical,
    gdk_keyval_to_qnum, parse_combo_tokens,
};
use qp_input::sink::{
    GuestInputEvent, GuestOrientation, HostInputEvent, HostMouseButton, InputSink, TouchKind,
    ViewportGeometry,
};
use qp_input::sync::{MirroredInputEvent, SyncController, SyncRegistry, SyncRole, SyncTarget};
use qp_input::touch_pool::{SlotOwner, TouchPool, QEMU_MULTITOUCH_MAX_SLOTS};
use qp_input::worker::{InputRuntime, InputRuntimeConfig};
use qp_input::InputError;
use tempfile::tempdir;

#[derive(Default)]
struct RecordingSink {
    events: Vec<GuestInputEvent>,
}

impl InputSink for RecordingSink {
    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
        self.events.push(event);
        Ok(())
    }
}

struct SharedSink {
    events: Arc<Mutex<Vec<GuestInputEvent>>>,
}

impl InputSink for SharedSink {
    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
        self.events.lock().push(event);
        Ok(())
    }
}

struct CountingSink {
    count: Arc<AtomicUsize>,
    timestamps_ns: Option<Arc<Mutex<Vec<u64>>>>,
    origin: Instant,
}

impl InputSink for CountingSink {
    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
        if matches!(event, GuestInputEvent::Touch { .. }) {
            self.count.fetch_add(1, Ordering::Relaxed);
            if let Some(ts) = &self.timestamps_ns {
                ts.lock().push(self.origin.elapsed().as_nanos() as u64);
            }
        }
        Ok(())
    }
}

struct MockSyncTarget {
    id: InstanceId,
    viewport: ViewportGeometry,
    received: Arc<Mutex<Vec<MirroredInputEvent>>>,
}

impl SyncTarget for MockSyncTarget {
    fn instance_id(&self) -> &InstanceId {
        &self.id
    }

    fn viewport(&self) -> ViewportGeometry {
        self.viewport
    }

    fn send_mirrored(&self, event: MirroredInputEvent) -> Result<(), InputError> {
        self.received.lock().push(event);
        Ok(())
    }
}

fn make_scheme_file(controls: Vec<ControlItem>) -> ControlSchemeFile {
    ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: "test.game".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Suppress,
        active_scheme_id: "default".to_string(),
        schemes: vec![ControlScheme {
            id: "default".to_string(),
            name: "Default".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls,
        }],
        gamepad_settings: qp_core::keymap::GamepadSettings::default(),
    }
}

fn item(id: &str, kind: ControlKind) -> ControlItem {
    ControlItem {
        id: id.to_string(),
        category: "test".to_string(),
        label: LocalizedText::new(id, id),
        overlay: OverlayConfig::default(),
        exclusive: ExclusiveConfig::default(),
        note: None,
        kind,
    }
}

fn focused_engine(controls: Vec<ControlItem>) -> (KeymapperEngine, RecordingSink, Instant) {
    let vp = ViewportGeometry::new(1600, 900);
    let mut engine = KeymapperEngine::new(make_scheme_file(controls), vp, QEMU_MULTITOUCH_MAX_SLOTS);
    let mut sink = RecordingSink::default();
    let now = Instant::now();
    engine
        .handle_event(HostInputEvent::FocusChanged(true), now, &mut sink)
        .expect("focus");
    assert_eq!(engine.gate_state(), InputGateState::MappingActive);
    (engine, sink, now)
}

#[test]
fn qkey_table_matches_qemu_11_1_4_keycodes() {
    assert_eq!(canonical_name_to_qnum("Escape"), Some(0x01));
    assert_eq!(canonical_name_to_qnum("W"), Some(0x11));
    assert_eq!(canonical_name_to_qnum("KeyA"), Some(0x1e));
    assert_eq!(canonical_name_to_qnum("Digit1"), Some(0x02));
    assert_eq!(canonical_name_to_qnum("Space"), Some(0x39));
    assert_eq!(canonical_name_to_qnum("Enter"), Some(0x1c));
    assert_eq!(canonical_name_to_qnum("ShiftLeft"), Some(0x2a));
    assert_eq!(canonical_name_to_qnum("ControlRight"), Some(0x9d));
    assert_eq!(canonical_name_to_qnum("AltRight"), Some(0xb8));
    assert_eq!(canonical_name_to_qnum("ArrowUp"), Some(0xc8));
    assert_eq!(canonical_name_to_qnum("ArrowDown"), Some(0xd0));
    assert_eq!(canonical_name_to_qnum("ArrowLeft"), Some(0xcb));
    assert_eq!(canonical_name_to_qnum("ArrowRight"), Some(0xcd));
    assert_eq!(canonical_name_to_qnum("Insert"), Some(0xd2));
    assert_eq!(canonical_name_to_qnum("Delete"), Some(0xd3));
    assert_eq!(canonical_name_to_qnum("F11"), Some(0x57));
    assert_eq!(canonical_name_to_qnum("F12"), Some(0x58));
    assert_eq!(canonical_name_to_qnum("Pause"), Some(0xc6));
    assert_eq!(canonical_name_to_qnum("PrintScreen"), Some(0x54));
    assert_eq!(canonical_name_to_qnum("MetaLeft"), Some(0xdb));

    assert_eq!(evdev_to_qnum(103), Some(0xc8));
    assert_eq!(evdev_to_qnum(110), Some(0xd2));
    assert_eq!(evdev_to_qnum(111), Some(0xd3));
    assert_eq!(evdev_to_qnum(97), Some(0x9d));
    assert_eq!(evdev_to_qnum(119), Some(0xc6));
    assert_eq!(gdk_keyval_to_qnum(0xffbe), Some(0x3b)); // F1
    assert_eq!(gdk_keyval_to_qnum(0x0061), Some(0x1e)); // 'a'
    assert_eq!(parse_combo_tokens("Shift + 1"), vec!["shiftleft", "digit1"]);
}

#[test]
fn slot_pool_caps_at_ten_protects_holds_and_never_leaks() {
    let mut pool = TouchPool::new(QEMU_MULTITOUCH_MAX_SLOTS);
    let mut sink = RecordingSink::default();

    assert_eq!(pool.capacity(), 10);
    assert_eq!(pool.preferred_pointer_slot(), 9);

    let dpad = SlotOwner::DPad { control_idx: 0 };
    let pan = SlotOwner::AimPan { control_idx: 1 };
    let ptr = SlotOwner::DirectPointer;

    let s_dpad = pool.begin(dpad, 100.0, 200.0, &mut sink).expect("dpad");
    let s_pan = pool.begin(pan, 800.0, 450.0, &mut sink).expect("pan");
    let s_ptr = pool.begin(ptr, 500.0, 500.0, &mut sink).expect("ptr");
    assert_eq!(s_ptr, 9);
    assert!(s_dpad < 10 && s_pan < 10);

    for i in 0..7 {
        let s = pool
            .begin(
                SlotOwner::Tap {
                    control_idx: 10 + i as u16,
                },
                50.0 + i as f64 * 10.0,
                50.0,
                &mut sink,
            )
            .expect("tap");
        assert!(s < 10);
    }
    assert_eq!(pool.active_count(), 10);

    // Next allocation must evict the oldest non-protected slot (`tap_0`), keeping DPad/AimPan/Pointer alive.
    let overflow = SlotOwner::Tap { control_idx: 99 };
    let s_new = pool.begin(overflow, 900.0, 700.0, &mut sink).expect("evict");
    assert!(s_new < 10);
    assert_eq!(pool.active_count(), 10);
    assert!(pool.slot_of(&dpad).is_some());
    assert!(pool.slot_of(&pan).is_some());
    assert!(pool.slot_of(&ptr).is_some());
    assert!(pool.slot_of(&SlotOwner::Tap { control_idx: 10 }).is_none());

    // Confirm an explicit End event was emitted before slot reuse.
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch {
            kind: TouchKind::End,
            slot,
            ..
        } if *slot == s_new as u64
    )));

    let released = pool.release_all(&mut sink).expect("release_all");
    assert_eq!(released, 10);
    assert_eq!(pool.active_count(), 0);
}

#[test]
fn viewport_converts_norm_and_pixels_with_letterboxing_and_rotation() {
    // 16:9 guest (1600x900) centered inside a taller 1600x1200 surface -> 150px vertical letterbox bars.
    let vp_lb = ViewportGeometry {
        guest_width: 1600,
        guest_height: 900,
        surface_x: 0.0,
        surface_y: 0.0,
        surface_width: 1600.0,
        surface_height: 1200.0,
        orientation: GuestOrientation::Deg0,
        safe_inset_top_pct: 0.0,
        safe_inset_bottom_pct: 0.0,
        safe_inset_left_pct: 0.0,
        safe_inset_right_pct: 0.0,
        stretch_to_fill: false,
    };
    let rect = vp_lb.letterboxed_rect();
    assert!((rect.y - 150.0).abs() < 0.01);
    assert!((rect.height - 900.0).abs() < 0.01);
    assert!(vp_lb.surface_to_norm(800.0, 50.0).is_none()); // inside top letterbox bar
    let (nx, ny) = vp_lb.surface_to_norm(800.0, 600.0).expect("center");
    assert!((nx - 50.0).abs() < 0.01 && (ny - 50.0).abs() < 0.01);

    let (gx, gy) = vp_lb.norm_to_guest_px(50.0, 50.0);
    assert!((gx - 800.0).abs() < 0.01 && (gy - 450.0).abs() < 0.01);
    let (gx_max, gy_max) = vp_lb.norm_to_guest_px(100.0, 100.0);
    assert_eq!(gx_max, 1599.0);
    assert_eq!(gy_max, 899.0);

    // Portrait rotation round-trip (Deg90 and Deg270).
    for ori in [
        GuestOrientation::Deg0,
        GuestOrientation::Deg90,
        GuestOrientation::Deg180,
        GuestOrientation::Deg270,
    ] {
        let vp_rot = ViewportGeometry {
            orientation: ori,
            safe_inset_bottom_pct: 5.0,
            ..ViewportGeometry::new(1600, 900)
        };
        let (px, py) = vp_rot.norm_to_guest_px(25.0, 75.0);
        let (rx, ry) = vp_rot.guest_px_to_norm(px, py);
        assert!((rx - 25.0).abs() < 0.5, "ori={ori:?} rx={rx}");
        assert!((ry - 75.0).abs() < 0.5, "ori={ori:?} ry={ry}");
    }
}

#[test]
fn stretch_to_fill_removes_pillarbox_and_maps_full_surface() {
    let mut vp = ViewportGeometry {
        guest_width: 1440,
        guest_height: 1080,
        surface_x: 0.0,
        surface_y: 0.0,
        surface_width: 2560.0,
        surface_height: 1440.0,
        orientation: GuestOrientation::Deg0,
        ..ViewportGeometry::default()
    };
    let lb = vp.letterboxed_rect();
    assert!((lb.x - 320.0).abs() < 0.01);
    assert!((lb.y - 0.0).abs() < 0.01);
    assert!((lb.width - 1920.0).abs() < 0.01);
    assert!((lb.height - 1440.0).abs() < 0.01);

    vp.stretch_to_fill = true;
    let st = vp.letterboxed_rect();
    assert!((st.x - 0.0).abs() < 0.01);
    assert!((st.y - 0.0).abs() < 0.01);
    assert!((st.width - 2560.0).abs() < 0.01);
    assert!((st.height - 1440.0).abs() < 0.01);
    assert_eq!(vp.surface_to_norm(0.0, 720.0), Some((0.0, 50.0)));
    assert_eq!(vp.surface_to_norm(2560.0, 720.0), Some((100.0, 50.0)));
    let (gx, gy) = vp.surface_to_guest_px(1280.0, 720.0);
    assert!((gx - 720.0).abs() < 0.01 && (gy - 540.0).abs() < 0.01);
    assert_eq!(vp.norm_to_surface_px(100.0, 100.0), (2560.0, 1440.0));
}

#[test]
fn tap_repeated_tap_and_dpad_eight_way_sprint() {
    let controls = vec![
        item(
            "fire",
            ControlKind::Tap {
                anchor: Point2D::new(80.0, 70.0),
                keys: vec!["Space".to_string()],
            },
        ),
        item(
            "burst",
            ControlKind::RepeatedTap {
                anchor: Point2D::new(90.0, 60.0),
                keys: vec!["E".to_string()],
                count: 3,
                delay_ms: 20,
                repeat_until_release: false,
            },
        ),
        item(
            "move",
            ControlKind::DPad {
                center: Point2D::new(20.0, 70.0),
                radius: 10.0,
                speed: 2000.0,
                activation_delay_ms: 0,
                activation_speed: 0.0,
                deadzone_radius: 0.0,
                expiry_time_ms: None,
                keys: DirectionKeys {
                    up: vec!["W".to_string()],
                    left: vec!["A".to_string()],
                    down: vec!["S".to_string()],
                    right: vec!["D".to_string()],
                },
                gamepad_stick: None,
                speed_modifiers: vec![SpeedModifier {
                    keys: vec!["ShiftLeft".to_string()],
                    radius: 20.0,
                }],
                moba_dpad_enabled: false,
            },
        ),
    ];
    let (mut engine, mut sink, t0) = focused_engine(controls);

    // Tap
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "Space".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("tap down");
    engine
        .handle_event(
            HostInputEvent::KeyUp {
                key: "Space".to_string(),
                qcode: None,
            },
            t0 + Duration::from_millis(20),
            &mut sink,
        )
        .expect("tap up");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
        if (*x_px - 1280.0).abs() < 1.0 && (*y_px - 630.0).abs() < 1.0
    )));

    // RepeatedTap (3 cycles)
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "E".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("burst down");
    for step in 1..=10 {
        engine
            .tick(t0 + Duration::from_millis(step * 12), &mut sink)
            .expect("burst tick");
    }
    let begins = sink
        .events
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. }))
        .count();
    let ends = sink
        .events
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. }))
        .count();
    assert_eq!(begins, 3);
    assert_eq!(ends, 3);

    // DPad 8-way (W + D) + sprint modifier (ShiftLeft -> radius 20)
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "W".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("W");
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "D".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("D");
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "ShiftLeft".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("Shift");
    engine
        .tick(t0 + Duration::from_millis(50), &mut sink)
        .expect("dpad tick");
    let last_update = sink.events.iter().rev().find_map(|e| match e {
        GuestInputEvent::Touch {
            kind: TouchKind::Update,
            x_px,
            y_px,
            ..
        } => Some((*x_px, *y_px)),
        _ => None,
    });
    let (ux, uy) = last_update.expect("dpad update");
    // Expected: center (20, 70) + (0.7071 * 20, -0.7071 * 20) = (34.14, 55.86)% of (1600, 900)
    assert!((ux - 546.27).abs() < 3.0, "ux={ux}");
    assert!((uy - 502.72).abs() < 3.0, "uy={uy}");
}

#[test]
fn aim_pan_lock_suspend_ads_and_edge_wrap() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(60.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(85.0, 70.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: Some(AdsModifier {
                keys: vec!["mouse:right".to_string()],
                sensitivity_multiplier: 0.5,
                hold_mode: true,
            }),
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);

    // Lock with F1
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "F1".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("lock");
    assert!(engine.is_pointer_locked());

    // Normal delta (dx=40 -> +6.0%)
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 40.0, dy: 0.0 }, t0, &mut sink)
        .expect("rel");
    // Hold ADS (0.5x) and move dx=40 -> +3.0%
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Right,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("ads down");
    engine
        .handle_event(
            HostInputEvent::MouseMoveRel { dx: 40.0, dy: 0.0 },
            t0 + Duration::from_millis(2),
            &mut sink,
        )
        .expect("rel ads");

    let updates: Vec<f64> = sink
        .events
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch {
                kind: TouchKind::Update,
                x_px,
                ..
            } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert_eq!(updates.len(), 2);
    let first_step = updates[0] - 960.0; // anchor 60% of 1600
    let ads_step = updates[1] - updates[0];
    assert!((ads_step - first_step * 0.5).abs() < 1.0, "first={first_step}, ads={ads_step}");

    // Suspend unlocks cursor temporarily
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "AltLeft".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("suspend");
    assert!(!engine.is_pointer_locked());
    engine
        .handle_event(
            HostInputEvent::KeyUp {
                key: "AltLeft".to_string(),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .expect("resume aim");
    assert!(engine.is_pointer_locked());

    // Release ADS and verify fire sub-action taps independently while locked
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Right,
                down: false,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("ads up");
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("fire down");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
        if (*x_px - 1360.0).abs() < 1.0 && (*y_px - 630.0).abs() < 1.0
    )));
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: false,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("fire up");

    // Push past right edge margin using multiple realistic deltas (single warp deltas clamp at 120 px)
    sink.events.clear();
    for step in 0..4 {
        engine
            .handle_event(
                HostInputEvent::MouseMoveRel { dx: 100.0, dy: 0.0 },
                t0 + Duration::from_millis(step * 4),
                &mut sink,
            )
            .expect("edge wrap");
    }
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::End, .. }
    )));
    engine
        .tick(t0 + Duration::from_millis(30), &mut sink)
        .expect("recenter tick");
    // Right-edge recenter biases anchor left into the safe right-half zone (60% -> 51% = 816 px).
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, .. } if (*x_px - 816.0).abs() < 1.0
    )));
}

#[test]
fn free_look_edge_scroll_scroll_and_tilt_auto_reset() {
    let controls = vec![
        item(
            "fl",
            ControlKind::FreeLook {
                anchor: Point2D::new(70.0, 30.0),
                input_mode: qp_core::keymap::FreeLookInputMode::Mouse,
                hold_keys: vec!["V".to_string()],
                keys: DirectionKeys::default(),
                sensitivity: 1.0,
                speed: 20.0,
                mouse_acceleration: false,
                edge_reset_ms: 0,
            },
        ),
        item(
            "es",
            ControlKind::EdgeScroll {
                center: Point2D::new(50.0, 50.0),
                enabled: true,
                velocity_x: 100.0,
                velocity_y: 100.0,
                margin_x_pct: 2.0,
                margin_y_pct: 2.0,
                reset_delay_ms: 50,
                speed_up_factor: 2.0,
                speed_up_wait_ms: 100,
            },
        ),
        item(
            "scr",
            ControlKind::Scroll {
                anchor: Point2D::new(50.0, 50.0),
                speed: 400.0,
                amplitude: 20.0,
                consume_wheel: true,
            },
        ),
        item(
            "tlt",
            ControlKind::Tilt {
                anchor: Point2D::new(25.0, 25.0),
                radius: 10.0,
                keys: DirectionKeys {
                    up: Vec::new(),
                    left: vec!["ArrowLeft".to_string()],
                    down: Vec::new(),
                    right: vec!["ArrowRight".to_string()],
                },
                max_angle_deg: 20.0,
                speed: 400.0,
                auto_reset: true,
            },
        ),
    ];
    let (mut engine, mut sink, t0) = focused_engine(controls);

    // FreeLook drag while V held
    engine
        .handle_event(HostInputEvent::KeyDown { key: "V".to_string(), qcode: None }, t0, &mut sink)
        .expect("V down");
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 20.0, dy: 0.0 }, t0, &mut sink)
        .expect("fl rel");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "V".to_string(), qcode: None }, t0, &mut sink)
        .expect("V up");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. })));

    // EdgeScroll triggered at left margin
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::MouseMoveAbs { x: 10.0, y: 450.0 }, t0, &mut sink)
        .expect("edge enter");
    engine.tick(t0 + Duration::from_millis(50), &mut sink).expect("edge pan");
    engine
        .handle_event(HostInputEvent::MouseMoveAbs { x: 800.0, y: 450.0 }, t0 + Duration::from_millis(60), &mut sink)
        .expect("edge exit");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })));
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    // Wheel Scroll gesture
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::Scroll { dx: 0.0, dy: 1.0 }, t0, &mut sink)
        .expect("scroll");
    engine.tick(t0 + Duration::from_millis(80), &mut sink).expect("scroll finish");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    // Tilt right then auto-reset back toward level
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "ArrowRight".to_string(), qcode: None }, t0, &mut sink)
        .expect("tilt right");
    engine.tick(t0 + Duration::from_millis(100), &mut sink).expect("tilt ramp");
    let tilted_x = sink.events.iter().rev().find_map(|e| match e {
        GuestInputEvent::Tilt { x, .. } => Some(*x),
        _ => None,
    }).expect("tilt event");
    assert!(tilted_x > 2.0, "tilted_x={tilted_x}");

    engine
        .handle_event(HostInputEvent::KeyUp { key: "ArrowRight".to_string(), qcode: None }, t0 + Duration::from_millis(100), &mut sink)
        .expect("tilt release");
    engine.tick(t0 + Duration::from_millis(250), &mut sink).expect("tilt reset");
    let reset_x = sink.events.iter().rev().find_map(|e| match e {
        GuestInputEvent::Tilt { x, .. } => Some(*x),
        _ => None,
    }).expect("reset tilt event");
    assert!(reset_x.abs() < 0.05, "reset_x={reset_x}");
}

#[test]
fn swipe_zoom_moba_skill_rotate_and_script_cap() {
    let controls = vec![
        item(
            "sw",
            ControlKind::Swipe {
                start: Point2D::new(20.0, 50.0),
                end: Point2D::new(80.0, 50.0),
                speed: 600.0,
                hold: false,
                cancel_on_release: false,
                keys: vec!["J".to_string()],
            },
        ),
        item(
            "zm",
            ControlKind::Zoom {
                center: Point2D::new(50.0, 50.0),
                spread_a: Point2D::new(30.0, 50.0),
                spread_b: Point2D::new(70.0, 50.0),
                keys_in: vec!["Equal".to_string()],
                keys_out: vec!["Minus".to_string()],
                wheel_modifier: Vec::new(),
                speed: 1.0,
                amplitude: 20.0,
                acceleration: 1.0,
                consume_wheel: true,
            },
        ),
        item(
            "rot",
            ControlKind::Rotate {
                center: Point2D::new(50.0, 50.0),
                radius: 15.0,
                starting_angle_deg: 0.0,
                keys_cw: vec!["O".to_string()],
                keys_ccw: vec!["I".to_string()],
                speed: 180.0,
                activation_delay_ms: 0,
            },
        ),
        item(
            "moba_move",
            ControlKind::MobaDPad {
                center: Point2D::new(15.0, 78.0),
                radius: 10.0,
                hero_origin: Point2D::new(50.0, 50.0),
                move_keys: vec!["mouse:right".to_string()],
                dpad_speed: 300.0,
                hero_speed: 20.0,
            },
        ),
        item(
            "skill_q",
            ControlKind::MobaSkillPad {
                anchor: Point2D::new(80.0, 75.0),
                hero_origin: Some(Point2D::new(50.0, 50.0)),
                radius: 10.0,
                deadzone_radius: 1.0,
                y_axis_ratio: 1.0,
                cast_mode: MobaCastMode::Quick,
                keys: vec!["Q".to_string()],
                autocast_toggle_keys: Vec::new(),
                stop_movement_on_cast: true,
                min_skill_time_ms: 0,
                min_skill_hold_time_ms: 0,
                min_swipe_radius: 0.0,
                skill_speed: 200.0,
                cancel: Some(MobaCancelConfig {
                    enabled: true,
                    anchor: Some(Point2D::new(90.0, 20.0)),
                    keys: vec!["T".to_string()],
                    speed: 500.0,
                    no_cancel_on_switch: false,
                    grace_ms: 0,
                }),
            },
        ),
        item(
            "skill_m",
            ControlKind::MobaSkillPad {
                anchor: Point2D::new(72.0, 82.0),
                hero_origin: Some(Point2D::new(50.0, 50.0)),
                radius: 10.0,
                deadzone_radius: 1.0,
                y_axis_ratio: 1.0,
                cast_mode: MobaCastMode::Manual,
                keys: vec!["M".to_string()],
                autocast_toggle_keys: Vec::new(),
                stop_movement_on_cast: false,
                min_skill_time_ms: 0,
                min_skill_hold_time_ms: 0,
                min_swipe_radius: 0.0,
                skill_speed: 200.0,
                cancel: None,
            },
        ),
        item(
            "runaway_script",
            ControlKind::Script {
                anchor: Point2D::new(50.0, 50.0),
                keys: vec!["F".to_string()],
                on_press: vec![
                    "loop 5000".to_string(),
                    "keyDown B".to_string(),
                    "keyUp B".to_string(),
                    "loopend".to_string(),
                ],
                on_release: Vec::new(),
            },
        ),
    ];
    let (mut engine, mut sink, t0) = focused_engine(controls);

    // Swipe trajectory
    engine
        .handle_event(HostInputEvent::KeyDown { key: "J".to_string(), qcode: None }, t0, &mut sink)
        .expect("swipe");
    engine.tick(t0 + Duration::from_millis(50), &mut sink).expect("mid swipe");
    engine.tick(t0 + Duration::from_millis(120), &mut sink).expect("end swipe");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, x_px, .. } if (*x_px - 1280.0).abs() < 2.0)));

    // Zoom two-finger pinch
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "Equal".to_string(), qcode: None }, t0, &mut sink)
        .expect("zoom down");
    let z_begins = sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })).count();
    assert_eq!(z_begins, 2);
    engine.tick(t0 + Duration::from_millis(60), &mut sink).expect("zoom tick");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "Equal".to_string(), qcode: None }, t0 + Duration::from_millis(60), &mut sink)
        .expect("zoom up");

    // Rotate two-finger twist
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "O".to_string(), qcode: None }, t0, &mut sink)
        .expect("rot down");
    let r_begins = sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })).count();
    assert_eq!(r_begins, 2);
    engine.tick(t0 + Duration::from_millis(100), &mut sink).expect("rot tick");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "O".to_string(), qcode: None }, t0 + Duration::from_millis(100), &mut sink)
        .expect("rot up");

    // MOBA skill quick cast + cancel + stop movement
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::MouseButton { button: HostMouseButton::Right, down: true, x: 1120.0, y: 450.0 }, t0, &mut sink)
        .expect("moba move");
    engine
        .handle_event(HostInputEvent::KeyDown { key: "Q".to_string(), qcode: None }, t0, &mut sink)
        .expect("skill Q");
    engine
        .handle_event(HostInputEvent::KeyDown { key: "T".to_string(), qcode: None }, t0 + Duration::from_millis(5), &mut sink)
        .expect("cancel T");
    engine.tick(t0 + Duration::from_millis(300), &mut sink).expect("cancel finish");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, x_px, .. } if (*x_px - 1440.0).abs() < 2.0)));

    // MOBA skill manual cast stays down after key release until left click confirms
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "M".to_string(), qcode: None }, t0, &mut sink)
        .expect("skill M down");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "M".to_string(), qcode: None }, t0 + Duration::from_millis(10), &mut sink)
        .expect("skill M up");
    assert!(!sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));
    engine
        .handle_event(HostInputEvent::MouseButton { button: HostMouseButton::Left, down: false, x: 800.0, y: 450.0 }, t0 + Duration::from_millis(20), &mut sink)
        .expect("confirm manual");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    // Script loop safety cap terminates cleanly at <= 1000 iterations instead of hanging
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F".to_string(), qcode: None }, t0, &mut sink)
        .expect("script start");
    for i in 1..=1050 {
        engine.tick(t0 + Duration::from_millis(i * 2), &mut sink).expect("script tick");
    }
    let key_downs = sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Key { down: true, .. })).count();
    let key_ups = sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Key { down: false, .. })).count();
    assert!(key_downs > 0 && key_downs <= 1000, "downs={key_downs}");
    assert_eq!(key_downs, key_ups, "script must clean up held keys");
}

#[test]
fn gate_transitions_auto_suspend_ime_and_flush_on_blur() {
    let controls = vec![item(
        "tap_w",
        ControlKind::Tap {
            anchor: Point2D::new(50.0, 50.0),
            keys: vec!["W".to_string()],
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);

    // Hold mapped W
    engine
        .handle_event(HostInputEvent::KeyDown { key: "W".to_string(), qcode: None }, t0, &mut sink)
        .expect("W down");
    assert_eq!(engine.gate_state(), InputGateState::MappingActive);

    // IME gains focus -> releases W touch and transitions to TextImeAutoSuspend
    engine
        .handle_event(HostInputEvent::ImeActive(true), t0, &mut sink)
        .expect("ime on");
    assert_eq!(engine.gate_state(), InputGateState::TextImeAutoSuspend);
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    // Typing W in IME forwards raw Key event instead of touch
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::KeyDown { key: "W".to_string(), qcode: None }, t0, &mut sink)
        .expect("raw W");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Key { qcode: 0x11, down: true })));

    // Blur releases forwarded key and transitions to NoFocus
    engine
        .handle_event(HostInputEvent::FocusChanged(false), t0, &mut sink)
        .expect("blur");
    assert_eq!(engine.gate_state(), InputGateState::NoFocus);
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Key { qcode: 0x11, down: false })));

    // RawBypass
    engine
        .handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink)
        .expect("refocus");
    engine
        .handle_event(HostInputEvent::ImeActive(false), t0, &mut sink)
        .expect("ime off");
    engine
        .handle_event(HostInputEvent::SetBypass(true), t0, &mut sink)
        .expect("bypass");
    assert_eq!(engine.gate_state(), InputGateState::RawBypass);
}

#[test]
fn macro_record_save_load_playback_pause_resume_and_merge() {
    let tmp = tempdir().expect("tempdir");
    let mut lib = MacroLibrary::new(tmp.path().join("macros"));
    lib.load_all().expect("load_all");

    // Recorder skips idle moves and subtracts paused wall duration.
    let mut rec = MacroRecorder::new();
    let t0 = Instant::now();
    rec.start(t0);
    assert_eq!(rec.state(), RecorderState::Recording);
    rec.record_pointer_move(t0 + Duration::from_millis(10), 10.0, 10.0); // ignored (not held)
    rec.record_pointer_button(t0 + Duration::from_millis(100), PointerButton::Left, true, 50.0, 50.0);
    rec.pause(t0 + Duration::from_millis(200));
    rec.resume(t0 + Duration::from_millis(700)); // 500ms paused
    rec.record_pointer_button(t0 + Duration::from_millis(800), PointerButton::Left, false, 50.0, 50.0);
    let recorded = rec.stop().expect("non-empty recording");
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].timestamp_ms, 100);
    assert_eq!(recorded[1].timestamp_ms, 300); // 800 - 500 paused

    // Save + auto-run singleton + reload
    let mut m1 = lib.create_recorded(recorded).expect("create m1");
    m1.settings.run_on_instance_start = true;
    lib.save(m1.clone()).expect("save m1");

    let mut m2 = lib
        .create_recorded(vec![MacroEvent {
            timestamp_ms: 0,
            delta_ms: 0,
            event_type: MacroEventKind::KeyDown,
            x_norm: None,
            y_norm: None,
            button: None,
            slot_id: None,
            wheel_delta: None,
            key_name: Some("Space".to_string()),
            text_payload: None,
        }])
        .expect("create m2");
    m2.settings.run_on_instance_start = true;
    lib.save(m2.clone()).expect("save m2");
    assert_eq!(lib.auto_run_macro().map(|m| m.id.as_str()), Some(m2.id.as_str()));

    // Merge into composite macro and verify delete flattens parent
    let comp = lib
        .merge(
            "Combo Run",
            vec![CompositeSegment {
                order_index: 0,
                macro_names: vec![m1.name.clone()],
                loop_count: 2,
                loop_interval_seconds: 1,
                delay_next_seconds: 0,
                speed: MacroSpeed::from_f32(2.0).expect("2.0x"),
            }],
            MacroSettings {
                loop_mode: MacroLoopMode::Count,
                loop_count: 1,
                ..MacroSettings::default()
            },
        )
        .expect("merge");
    assert_eq!(comp.kind, MacroKind::Composite);

    // Self-import guard
    let inside_path = lib.dir().join(format!("{}.json", m1.file_stem));
    assert!(matches!(
        lib.import(&inside_path, ImportConflictPolicy::RenameAuto, CompositeImportPolicy::ImportAll),
        Err(InputError::SelfImportRejected(_))
    ));

    // Delete leaf flattens composite parent
    let flattened = lib.delete(&m1.name).expect("delete leaf");
    assert_eq!(flattened, vec!["Combo Run"]);
    let reloaded = lib.find_by_name("Combo Run").expect("combo survives");
    assert_eq!(reloaded.kind, MacroKind::Single);
    assert_eq!(reloaded.events.len(), 4);
    assert_eq!(reloaded.events[0].timestamp_ms, 50);
    assert_eq!(reloaded.events[1].timestamp_ms, 150);
    assert_eq!(reloaded.events[2].timestamp_ms, 1200);
    assert_eq!(reloaded.events[3].timestamp_ms, 1300);

    // Live playback pause/resume/stop
    let mut player = MacroPlayer::new();
    let mut pool = TouchPool::new(10);
    let mut sink = RecordingSink::default();
    let p0 = Instant::now();
    player.start(p0, reloaded, &HashMap::new()).expect("start playback");
    player.tick(p0 + Duration::from_millis(60), &ViewportGeometry::new(1600, 900), &mut pool, &mut sink).expect("tick1");
    assert_eq!(sink.events.len(), 1);
    player.pause(p0 + Duration::from_millis(70));
    assert_eq!(player.status(p0 + Duration::from_millis(70)).state, PlaybackState::Paused);
    player.tick(p0 + Duration::from_millis(500), &ViewportGeometry::new(1600, 900), &mut pool, &mut sink).expect("paused tick");
    assert_eq!(sink.events.len(), 1); // frozen while paused!
    player.resume(p0 + Duration::from_millis(570)); // +500ms paused
    player.tick(p0 + Duration::from_millis(660), &ViewportGeometry::new(1600, 900), &mut pool, &mut sink).expect("resumed tick");
    assert_eq!(sink.events.len(), 2); // second event fires at 150 + 500 = 650ms
    player.stop(&mut pool, &mut sink).expect("stop");
    assert!(!player.is_running());
}

#[test]
fn sync_mirrors_across_resolutions_and_prevents_cycles() {
    let reg = SyncRegistry::new();
    let a = InstanceId::new("a").expect("id");
    let b = InstanceId::new("b").expect("id");
    let c = InstanceId::new("c").expect("id");

    let mut leader = SyncController::new(a.clone(), Some(Arc::clone(&reg)));
    let rec_b = Arc::new(Mutex::new(Vec::new()));
    let target_b: Arc<dyn SyncTarget> = Arc::new(MockSyncTarget {
        id: b.clone(),
        viewport: ViewportGeometry::new(1920, 1080),
        received: Arc::clone(&rec_b),
    });

    // Self-sync rejected
    let self_target: Arc<dyn SyncTarget> = Arc::new(MockSyncTarget {
        id: a.clone(),
        viewport: ViewportGeometry::new(1280, 720),
        received: Arc::new(Mutex::new(Vec::new())),
    });
    assert!(leader.start(vec![self_target]).is_err());

    leader.start(vec![Arc::clone(&target_b)]).expect("start sync");
    assert_eq!(leader.role(), &SyncRole::Leader);

    // Chaining B -> C rejected while B is following A
    let mut chain_b = SyncController::new(b.clone(), Some(Arc::clone(&reg)));
    let target_c: Arc<dyn SyncTarget> = Arc::new(MockSyncTarget {
        id: c.clone(),
        viewport: ViewportGeometry::new(1280, 720),
        received: Arc::new(Mutex::new(Vec::new())),
    });
    assert!(chain_b.attach_follower(target_c).is_err());

    // Mirror touch from 1280x720 center -> follower 1920x1080 center
    let vp_a = ViewportGeometry::new(1280, 720);
    leader.mirror_guest_event(
        &GuestInputEvent::Touch {
            kind: TouchKind::Begin,
            slot: 0,
            x_px: 640.0,
            y_px: 360.0,
        },
        &vp_a,
    );
    let pkt = rec_b.lock().pop().expect("mirrored");
    let projected = pkt.to_guest_event(&ViewportGeometry::new(1920, 1080)).expect("projected");
    assert!(matches!(
        projected,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
        if (x_px - 960.0).abs() < 1.0 && (y_px - 540.0).abs() < 1.0
    ));

    // Pause blocks mirroring
    leader.pause();
    leader.mirror_guest_event(&GuestInputEvent::NavHome, &vp_a);
    assert!(rec_b.lock().is_empty());

    // Detaching last follower automatically stops leader
    leader.detach_follower(&b);
    assert_eq!(leader.role(), &SyncRole::Idle);
}

#[test]
fn eco_mode_preserves_explicit_mute_across_global_and_instance_toggles() {
    let mut eco = EcoController::new(DEFAULT_ECO_FPS);
    let inst_unmuted = InstanceId::new("i1").expect("id");
    let inst_muted = InstanceId::new("i2").expect("id");
    eco.register_instance(inst_unmuted.clone(), 60, false);
    eco.register_instance(inst_muted.clone(), 120, true);

    eco.set_global_enabled(true);
    assert!(eco.is_global_fps_slider_disabled());
    let c1 = eco.effective_caps(&inst_unmuted).expect("c1");
    let c2 = eco.effective_caps(&inst_muted).expect("c2");
    assert_eq!((c1.effective_fps, c1.muted), (1, true));
    assert_eq!((c2.effective_fps, c2.muted), (1, true));

    // Also turn per-instance eco ON, then global OFF: i1 must stay eco at 5 FPS.
    eco.set_instance_enabled(&inst_unmuted, true, Some(5));
    eco.set_global_enabled(false);
    let c1_after = eco.effective_caps(&inst_unmuted).expect("c1");
    let c2_after = eco.effective_caps(&inst_muted).expect("c2");
    assert_eq!((c1_after.effective_fps, c1_after.muted), (5, true));
    assert_eq!((c2_after.effective_fps, c2_after.muted), (120, true)); // manual mute preserved!

    // Disable per-instance eco on i1: restores 60 FPS and unmuted!
    eco.set_instance_enabled(&inst_unmuted, false, None);
    let c1_restored = eco.effective_caps(&inst_unmuted).expect("c1");
    assert_eq!((c1_restored.effective_fps, c1_restored.muted), (60, false));
}

#[test]
fn scheme_store_saves_loads_exports_imports_and_resets() {
    let tmp = tempdir().expect("tempdir");
    let paths = AppPaths::with_base(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("run"),
    );
    let store = SchemeStore::from_paths(&paths);
    let mut custom = default_profile_fallback("org.supertuxkart.stk");
    custom.schemes[0].overlay_opacity = 0.42;
    store.save_user_scheme(&custom).expect("save json");
    let loaded = store.load_scheme_for_app("org.supertuxkart.stk").expect("load");
    assert!((loaded.schemes[0].overlay_opacity - 0.42).abs() < 1e-4);

    let export_path = tmp.path().join("stk.toml");
    store.export_scheme(&custom, &export_path).expect("export toml");
    let imported = store.import_scheme(&export_path).expect("import toml");
    assert!((imported.schemes[0].overlay_opacity - 0.42).abs() < 1e-4);

    let reset = store.reset_scheme("org.supertuxkart.stk").expect("reset");
    assert_eq!(reset.schemes[0].origin, SchemeOrigin::Builtin);
}

#[test]
fn gamepad_deadzone_shaping_and_graceful_init() {
    assert_eq!(apply_deadzone_and_curve(0.10, 0.15, 0.95, 1.0), 0.0);
    assert!((apply_deadzone_and_curve(1.0, 0.15, 0.95, 1.0) - 1.0).abs() < 1e-5);
    assert_eq!(apply_stick_deadzone(0.05, 0.05, 0.15, 0.95, 1.0), (0.0, 0.0));
    let (sx, sy) = apply_stick_deadzone(0.6, 0.8, 0.15, 0.95, 1.0);
    assert!((sx.hypot(sy) - 1.0).abs() < 1e-5);

    let poller = GamepadPoller::new(GamepadConfig {
        enabled: true,
        mode: GamepadMode::Mapped,
        inner_deadzone: 0.15,
        outer_deadzone: 0.95,
        response_curve_gamma: 1.0,
    });
    let _ = poller.connected_controllers();
}

#[test]
fn worker_latency_microbenchmark_10k_taps_under_50us() {
    const TAPS: usize = 5_000; // 5,000 downs + 5,000 ups = 10,000 HostInputEvent taps
    let scheme = make_scheme_file(vec![item(
        "tap_space",
        ControlKind::Tap {
            anchor: Point2D::new(50.0, 50.0),
            keys: vec!["Space".to_string()],
        },
    )]);
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("bench").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;

    let count = Arc::new(AtomicUsize::new(0));
    let sink_events = Arc::new(Mutex::new(Vec::with_capacity(TAPS * 2)));
    let origin = Instant::now();
    let sink = CountingSink {
        count: Arc::clone(&count),
        timestamps_ns: Some(Arc::clone(&sink_events)),
        origin,
    };
    let runtime = InputRuntime::spawn(cfg, sink).expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle.flush().expect("flush");

    let start = Instant::now();
    for _ in 0..TAPS {
        handle
            .send(HostInputEvent::KeyDown {
                key: "Space".to_string(),
                qcode: Some(0x39),
            })
            .expect("down");
        handle
            .send(HostInputEvent::KeyUp {
                key: "Space".to_string(),
                qcode: Some(0x39),
            })
            .expect("up");
    }
    handle.flush().expect("flush bench");
    let total = start.elapsed();

    let emitted = count.load(Ordering::Relaxed);
    assert_eq!(emitted, TAPS * 2);

    let mean_us = total.as_secs_f64() * 1_000_000.0 / (TAPS * 2) as f64;
    let mut deltas_ns: Vec<u64> = {
        let stamps = sink_events.lock();
        stamps.windows(2).map(|w| w[1].saturating_sub(w[0])).collect()
    };
    deltas_ns.sort_unstable();
    let p50_us = deltas_ns[deltas_ns.len() / 2] as f64 / 1000.0;
    let p99_us = deltas_ns[(deltas_ns.len() * 99) / 100] as f64 / 1000.0;

    // Surface timing metrics in test output (`cargo test -- --nocapture`).
    eprintln!(
        "qp-input 10k tap dispatch: total={:.3} ms, mean={:.3} us, p50={:.3} us, p99={:.3} us",
        total.as_secs_f64() * 1000.0,
        mean_us,
        p50_us,
        p99_us
    );
    assert!(mean_us < 50.0, "mean dispatch overhead too high: {mean_us:.3} us");
    assert!(p50_us < 50.0, "p50 dispatch overhead too high: {p50_us:.3} us");

    // Verify SharedSink test compilation isn't flagged as unused.
    let _ = SharedSink {
        events: Arc::new(Mutex::new(Vec::new())),
    };
    runtime.shutdown();
}

#[test]
fn shooter_concurrent_multitouch_and_touch_pool_cancel_emits_end() {
    let controls = vec![
        item(
            "dpad",
            ControlKind::DPad {
                center: Point2D::new(14.0, 74.0),
                radius: 8.5,
                speed: 300.0,
                activation_delay_ms: 0,
                activation_speed: 0.0,
                deadzone_radius: 0.0,
                expiry_time_ms: None,
                keys: DirectionKeys {
                    up: vec!["W".to_string()],
                    left: vec!["A".to_string()],
                    down: vec!["S".to_string()],
                    right: vec!["D".to_string()],
                },
                gamepad_stick: None,
                speed_modifiers: Vec::new(),
                moba_dpad_enabled: false,
            },
        ),
        item(
            "aim",
            ControlKind::AimPanShoot {
                anchor: Point2D::new(65.0, 46.0),
                toggle_keys: vec!["F1".to_string()],
                suspend_keys: Vec::new(),
                sensitivity_x: 0.60,
                sensitivity_ratio_y: 1.0,
                mouse_acceleration: false,
                recenter: RecenterConfig {
                    edge_margin_pct: 14.0,
                    delay_ms: 0,
                },
                fire: Some(SubActionPoint {
                    enabled: true,
                    anchor: Some(Point2D::new(84.5, 68.0)),
                    keys: vec!["mouse:left".to_string()],
                }),
                free_look: None,
                ads_modifier: None,
                gamepad_stick: None,
                gamepad_sensitivity: 1.0,
                auto_disable: false,
            },
        ),
        item(
            "jump",
            ControlKind::Tap {
                anchor: Point2D::new(93.0, 72.0),
                keys: vec!["Space".to_string()],
            },
        ),
        item(
            "scope",
            ControlKind::Tap {
                anchor: Point2D::new(93.0, 54.0),
                keys: vec!["mouse:right".to_string()],
            },
        ),
    ];

    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".to_string(), qcode: None }, t0, &mut sink)
        .expect("lock aim");
    engine
        .handle_event(HostInputEvent::KeyDown { key: "W".to_string(), qcode: None }, t0, &mut sink)
        .expect("W down");
    engine
        .handle_event(HostInputEvent::KeyDown { key: "D".to_string(), qcode: None }, t0, &mut sink)
        .expect("D down");
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 12.0, dy: -8.0 }, t0, &mut sink)
        .expect("aim pan");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("fire down");
    engine
        .handle_event(HostInputEvent::KeyDown { key: "Space".to_string(), qcode: None }, t0, &mut sink)
        .expect("jump down");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Right,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0,
            &mut sink,
        )
        .expect("scope down");

    // All 5 mapped contacts (dpad, aim, fire, jump, scope) must stay active simultaneously.
    assert_eq!(engine.touch_pool_mut().active_count(), 5);
    assert!(!sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Cancel, .. })));

    // TouchPool::cancel must emit TouchKind::End (2), never Cancel (3), for QEMU slot cleanup.
    let mut pool = TouchPool::new(10);
    let mut cancel_sink = RecordingSink::default();
    pool.begin(SlotOwner::DirectPointer, 100.0, 100.0, &mut cancel_sink)
        .expect("begin");
    pool.cancel(&SlotOwner::DirectPointer, &mut cancel_sink)
        .expect("cancel");
    assert!(matches!(
        cancel_sink.events.last(),
        Some(GuestInputEvent::Touch { kind: TouchKind::End, .. })
    ));
}

#[test]
fn aim_vertical_sensitivity_matches_horizontal_in_guest_pixels_and_stays_in_safe_box() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: Vec::new(),
            sensitivity_x: 0.60,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 14.0,
                delay_ms: 0,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls); // 1600x900 (16:9)
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".to_string(), qcode: None }, t0, &mut sink)
        .expect("lock");
    let (start_x, start_y) = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. } => Some((*x_px, *y_px)),
            _ => None,
        })
        .expect("begin");

    sink.events.clear();
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 20.0, dy: 20.0 }, t0, &mut sink)
        .expect("move diag");
    let (end_x, end_y) = sink
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, y_px, .. } => Some((*x_px, *y_px)),
            _ => None,
        })
        .expect("update");
    let dpx_x = (end_x - start_x).abs();
    let dpx_y = (end_y - start_y).abs();
    assert!(
        (dpx_x - dpx_y).abs() < 1.5,
        "16:9 pixel deltas must match when ratio_y=1.0: dx={dpx_x}, dy={dpx_y}"
    );

    // Sweeping far vertically/horizontally must recenter cleanly inside [12%,88%] X/Y without dropping.
    sink.events.clear();
    for step in 1..=20 {
        let t = t0 + Duration::from_millis(step * 4);
        engine
            .handle_event(
                HostInputEvent::MouseMoveRel { dx: -30.0, dy: 40.0 },
                t,
                &mut sink,
            )
            .expect("sweep");
        engine.tick(t, &mut sink).expect("sweep tick");
    }
    engine
        .tick(t0 + Duration::from_millis(120), &mut sink)
        .expect("final recenter tick");
    assert!(
        sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "expected recenter End during large sweep"
    );
    assert!(
        sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })),
        "expected zero-drop recenter Begin during large sweep"
    );
    for ev in &sink.events {
        if let GuestInputEvent::Touch { x_px, y_px, .. } = ev {
            assert!(*y_px >= 900.0 * 0.119 && *y_px <= 900.0 * 0.881, "y_px={y_px} left safe band");
            assert!(*x_px >= 1600.0 * 0.119 && *x_px <= 1600.0 * 0.881, "x_px={x_px} left safe band");
        }
    }
}

#[test]
fn app_scoped_gating_hides_controls_on_launcher_and_enables_for_game() {
    let tmp = tempdir().expect("tempdir");
    let paths = AppPaths::with_base(
        tmp.path().join("cfg"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        tmp.path().join("run"),
    );
    let store = SchemeStore::from_paths(&paths);
    let start = qp_core::keymap::empty_passthrough_scheme_file("default");
    let mut engine = KeymapperEngine::new(start, ViewportGeometry::new(1600, 900), 10)
        .with_store(store);
    let mut sink = RecordingSink::default();
    let t0 = Instant::now();
    engine
        .handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink)
        .expect("focus");

    assert!(!engine.overlay_snapshot().has_active_profile);
    assert_eq!(engine.gate_state(), InputGateState::RawBypass);

    engine
        .load_app_scheme("com.android.launcher3", &mut sink)
        .expect("launcher");
    assert!(!engine.overlay_snapshot().has_active_profile);
    assert_eq!(engine.gate_state(), InputGateState::RawBypass);

    engine
        .load_app_scheme("com.axlebolt.standoff2", &mut sink)
        .expect("standoff2");
    assert!(engine.overlay_snapshot().has_active_profile);
    assert_eq!(engine.gate_state(), InputGateState::MappingActive);

    engine
        .load_app_scheme("com.android.settings", &mut sink)
        .expect("settings");
    assert!(!engine.overlay_snapshot().has_active_profile);
    assert_eq!(engine.gate_state(), InputGateState::RawBypass);
    assert!(!engine.is_pointer_locked());
}

#[test]
fn aim_pan_recenter_while_firing_alternates_touch_slot() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 14.0,
                delay_ms: 0,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(84.5, 68.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock up");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0 + Duration::from_millis(1),
            &mut sink,
        )
        .expect("fire down");

    let fire_slot = sink
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            GuestInputEvent::Touch {
                kind: TouchKind::Begin,
                slot,
                x_px,
                ..
            } if *x_px > 1200.0 => Some(*slot),
            _ => None,
        })
        .expect("fire slot");

    sink.events.clear();
    for step in 0..4 {
        engine
            .handle_event(
                HostInputEvent::MouseMoveRel { dx: 120.0, dy: 0.0 },
                t0 + Duration::from_millis(2 + step * 2),
                &mut sink,
            )
            .expect("pan past edge");
    }
    engine
        .tick(t0 + Duration::from_millis(20), &mut sink)
        .expect("recenter tick");

    let end_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::End, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("recenter end");
    let new_begin_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("recenter begin");

    assert_ne!(end_slot, new_begin_slot, "must alternate slot on immediate recenter");
    assert_ne!(end_slot, fire_slot, "fire slot must not be ended");
    assert_ne!(new_begin_slot, fire_slot, "fire slot must not be overwritten");
}

#[test]
fn aim_pan_delayed_recenter_with_mid_click_avoids_slot_collision() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 14.0,
                delay_ms: 20,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(84.5, 68.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    engine
        .handle_event(HostInputEvent::KeyUp { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock up");

    sink.events.clear();
    for step in 0..4 {
        engine
            .handle_event(
                HostInputEvent::MouseMoveRel { dx: 120.0, dy: 0.0 },
                t0 + Duration::from_millis(step * 2),
                &mut sink,
            )
            .expect("trigger delayed recenter");
    }
    let ended_pan_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::End, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("delayed recenter end");

    // Click LMB during the recenter gap.
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0 + Duration::from_millis(3),
            &mut sink,
        )
        .expect("mid-gap fire");
    let fire_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("fire begin");

    // Tick to the capped 2ms recenter gap (End happened at step 1 => t0+2ms, so due at t0+4ms).
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(4), &mut sink).expect("tick recenter");
    let recenter_begin_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("recenter begin after mid-gap click");
    assert_ne!(recenter_begin_slot, ended_pan_slot, "must avoid prior pan slot");
    assert_ne!(recenter_begin_slot, fire_slot, "must not collide with active fire slot");
    assert!(sink.events.iter().all(|e| !matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));
}

#[test]
fn aim_pan_fast_flick_preserves_full_delta_and_angle() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(50.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 0.5,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls); // 1600x900
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    let (sx, sy) = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. } => Some((*x_px, *y_px)),
            _ => None,
        })
        .expect("begin");

    sink.events.clear();
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 300.0, dy: 60.0 }, t0, &mut sink)
        .expect("fast flick");
    let (ex, ey) = sink
        .events
        .iter()
        .rev()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, y_px, .. } => Some((*x_px, *y_px)),
            _ => None,
        })
        .expect("flick update");
    let dpx_x = ex - sx;
    let dpx_y = ey - sy;
    assert!(dpx_x > 350.0, "fast flick must not clamp at 120px raw: dpx_x={dpx_x}");
    assert!((dpx_x - 360.0).abs() < 1.5, "expected ~360px horizontal move, got {dpx_x}");
    assert!((dpx_y - 72.0).abs() < 1.5, "expected ~72px vertical move, got {dpx_y}");
    assert!(((dpx_x / dpx_y) - 5.0).abs() < 0.05, "flick ratio altered: {dpx_x}/{dpx_y}");
}

#[test]
fn aim_pan_recenter_never_emits_same_tick_update_after_begin() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 12.0,
                delay_ms: 0,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Push past max_x=88% (+30% from 65% = 95%), leaving 7% remainder queued.
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 200.0, dy: 0.0 }, t0, &mut sink)
        .expect("hit edge");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));
    assert!(!sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })));

    // At 1ms gap (delay_ms=0 clamped to min 1ms), Begin emits alone with zero same-tick Update.
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(1), &mut sink).expect("begin tick");
    assert_eq!(
        sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })).count(),
        1
    );
    assert!(
        !sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. })),
        "must not emit Update on the same tick as recenter Begin"
    );

    // Inside the 1ms settle window (t0+1ms -> t0+2ms), queued remainder stays buffered.
    sink.events.clear();
    engine.tick(t0 + Duration::from_micros(1500), &mut sink).expect("settle wait");
    assert!(sink.events.is_empty(), "expected no Update during 1ms post-recenter settle window");

    // Once the 1ms settle window expires at t0+2ms, queued remainder drains immediately via Update
    // without paying an extra PAN_STEP_INTERVAL_MS wait.
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(2), &mut sink).expect("settle drain");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. })));
}

#[test]
fn aim_pan_idle_recenter_resets_to_anchor_between_flicks() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    let init_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("initial slot");

    // Drift 27% right (> 25% idle threshold) without hitting the boundary (max_x=94%).
    sink.events.clear();
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 180.0, dy: 0.0 }, t0, &mut sink)
        .expect("drift");
    engine.tick(t0 + Duration::from_millis(219), &mut sink).expect("before idle");
    assert!(!sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    engine.tick(t0 + Duration::from_millis(220), &mut sink).expect("idle end");
    let end_slot = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::End, slot, .. } => Some(*slot),
            _ => None,
        })
        .expect("idle recenter end");
    assert_eq!(end_slot, init_slot);

    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(221), &mut sink).expect("idle re-anchor");
    let (new_slot, new_x) = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, slot, x_px, .. } => Some((*slot, *x_px)),
            _ => None,
        })
        .expect("idle recenter begin");
    assert_ne!(new_slot, end_slot, "idle recenter must alternate slot");
    assert!((new_x - 1600.0 * 0.65).abs() < 1.5, "expected anchor x, got {new_x}");
}

#[test]
fn worker_coalesces_queued_mouse_rel_burst_without_splitting() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(50.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let scheme = ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: "default".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Forward,
        active_scheme_id: "s1".to_string(),
        schemes: vec![ControlScheme {
            id: "s1".to_string(),
            name: "S1".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls,
        }],
        gamepad_settings: Default::default(),
    };
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = SharedSink {
        events: Arc::clone(&events),
    };
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("test").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;
    let runtime = InputRuntime::spawn(cfg, sink).expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle.send(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }).expect("lock");
    handle.flush().expect("flush lock");

    // Seed the coalesce window, then enqueue 5 deltas immediately inside the 4ms window.
    handle.send(HostInputEvent::MouseMoveRel { dx: 1.0, dy: 0.0 }).expect("seed");
    handle.flush().expect("flush seed");
    let seed_count = events
        .lock()
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
        .count();
    assert_eq!(seed_count, 1);

    for _ in 0..5 {
        handle.send(HostInputEvent::MouseMoveRel { dx: 10.0, dy: 0.0 }).expect("burst");
    }
    std::thread::sleep(Duration::from_millis(10));
    handle.flush().expect("flush burst");

    let updates: Vec<f64> = events
        .lock()
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert_eq!(
        updates.len(),
        2,
        "expected 1 seed + 1 summed burst update, got updates={updates:?}"
    );
    let expected_x = 1600.0 * (0.5 + 51.0 * 0.15 / 100.0);
    assert!((updates[1] - expected_x).abs() < 1.5, "got {}, expected {expected_x}", updates[1]);
    runtime.shutdown();
}

#[test]
fn touch_pool_deduplicates_same_integer_pixel_and_preserves_subpixel_accumulator() {
    let mut pool = TouchPool::new(10);
    let mut sink = RecordingSink::default();
    let owner = SlotOwner::AimPan { control_idx: 0 };
    pool.begin(owner, 800.0, 450.0, &mut sink).expect("begin");
    sink.events.clear();

    for i in 1..=100 {
        pool.update(&owner, 800.0 + i as f64 * 0.3, 450.0, &mut sink)
            .expect("subpixel update");
    }
    let updates: Vec<f64> = sink
        .events
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert!(
        (28..=32).contains(&updates.len()),
        "expected ~30 integer pixel updates for 100x0.3px moves, got {}",
        updates.len()
    );
    assert!(
        (*updates.last().expect("last update") - 830.0).abs() <= 1.0,
        "subpixel accumulator drifted: last={:?}",
        updates.last()
    );
}

#[test]
fn touch_pool_subpixel_mode_emits_quarter_px_updates_and_dedups_tiny_jitter() {
    let owner = SlotOwner::AimPan { control_idx: 0 };

    // Stock integer mode suppresses 0.25 px updates.
    let mut stock = TouchPool::new(10);
    let mut stock_sink = RecordingSink::default();
    stock
        .begin(owner, 800.0, 450.0, &mut stock_sink)
        .expect("begin stock");
    stock_sink.events.clear();
    stock
        .update(&owner, 800.25, 450.0, &mut stock_sink)
        .expect("update stock 0.25");
    assert!(
        stock_sink.events.is_empty(),
        "stock mode should deduplicate 0.25 px update, got {:?}",
        stock_sink.events
    );

    // Subpixel mode emits exact f64 coordinates at 1/16 px granularity.
    let mut sub = TouchPool::new_with_subpixel(10, true);
    let mut sub_sink = RecordingSink::default();
    sub.begin(owner, 800.0, 450.0, &mut sub_sink)
        .expect("begin sub");
    sub_sink.events.clear();
    sub.update(&owner, 800.02, 450.0, &mut sub_sink)
        .expect("jitter 0.02");
    assert!(
        sub_sink.events.is_empty(),
        "subpixel mode should deduplicate < 1/32 px jitter, got {:?}",
        sub_sink.events
    );
    for i in 1..=4 {
        sub.update(&owner, 800.0 + i as f64 * 0.25, 450.0, &mut sub_sink)
            .expect("subpixel 0.25 step");
    }
    let updates: Vec<f64> = sub_sink
        .events
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch {
                kind: TouchKind::Update,
                x_px,
                ..
            } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert_eq!(updates, vec![800.25, 800.5, 800.75, 801.0]);
}

#[test]
fn aim_pan_pending_drain_never_bypasses_or_double_emits_on_settle_expiry() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 6,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls); // 1600x900
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Hit right edge cleanly with a large flick -> schedules End + capped 2ms gap.
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 260.0, dy: 0.0 }, t0, &mut sink)
        .expect("edge flick");
    assert_eq!(
        sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. })).count(),
        0,
        "must not emit redundant edge Update immediately before End"
    );
    assert_eq!(
        sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })).count(),
        1
    );

    // Re-anchor Begin at +2ms.
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(2), &mut sink).expect("recenter begin");
    assert_eq!(
        sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })).count(),
        1
    );

    // At the first 2ms drain slot (+4ms after Begin at +2ms), send a new MouseMoveRel AND call tick().
    // The new delta must queue behind pending_dx instead of bypassing it, emitting at most one Update.
    sink.events.clear();
    let t_settle = t0 + Duration::from_millis(4);
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 20.0, dy: 0.0 }, t_settle, &mut sink)
        .expect("delta at settle expiry");
    engine.tick(t_settle, &mut sink).expect("drain tick at settle expiry");
    let first_updates: Vec<f64> = sink
        .events
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert_eq!(first_updates.len(), 1, "expected exactly 1 paced drain update, got {first_updates:?}");
    let reanchor_x = 1600.0 * 0.51;
    let step_px = (first_updates[0] - reanchor_x).abs();
    assert!(
        step_px <= 1600.0 * 0.12 + 1.5,
        "drain step exceeded 6%/ms (12% per 2ms) cap: step_px={step_px} (update={}, anchor={reanchor_x})",
        first_updates[0]
    );

    // Calling tick() 1ms later must NOT emit another Update before the 2ms drain cadence elapses.
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(5), &mut sink).expect("too early drain");
    assert!(sink.events.is_empty(), "expected no double-emit inside 2ms drain interval");

    // Calling tick() at +6ms emits the next paced Update.
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(6), &mut sink).expect("next paced drain");
    assert_eq!(
        sink.events.iter().filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. })).count(),
        1
    );
}

#[test]
fn aim_pan_direction_biased_recenter_gives_wider_rightward_travel() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 6,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls); // 1600x900
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Pan hard right past max_x=95%.
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 250.0, dy: 0.0 }, t0, &mut sink)
        .expect("pan right");
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(2), &mut sink).expect("recenter begin");
    let begin_x = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("recenter begin x");
    let expected = 1600.0 * 0.51;
    assert!(
        (begin_x - expected).abs() <= 2.0,
        "right-edge recenter should bias left to ~51% ({expected}), got {begin_x}"
    );
}

#[test]
fn aim_pan_never_idle_recenters_while_firing_or_short_pause() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(58.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 4.0,
                delay_ms: 6,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(84.5, 68.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0 + Duration::from_millis(1),
            &mut sink,
        )
        .expect("fire down");
    // Drift 30% right (58% -> 88%, still inside max_x=96%).
    engine
        .handle_event(
            HostInputEvent::MouseMoveRel { dx: 200.0, dy: 0.0 },
            t0 + Duration::from_millis(2),
            &mut sink,
        )
        .expect("drift");

    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(502), &mut sink).expect("hold fire 500ms");
    assert!(
        sink.events.iter().all(|e| !matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "must never idle-recenter while firing"
    );

    // Release LMB; short pause (150ms) must not lift camera finger, >=220ms must recenter.
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: false,
                x: 800.0,
                y: 450.0,
            },
            t0 + Duration::from_millis(503),
            &mut sink,
        )
        .expect("fire up");
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(150), &mut sink).expect("short pause");
    assert!(sink.events.iter().all(|e| !matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    // Wait past 220ms after last_move_at (t0 + 2ms).
    sink.events.clear();
    engine.tick(t0 + Duration::from_millis(504), &mut sink).expect("idle recenter after release");
    assert!(
        sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "expected idle recenter End once firing stopped and >220ms elapsed since move"
    );
}

#[test]
fn worker_click_while_aiming_preserves_pan_cadence() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(50.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 0.4,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 4.0,
                delay_ms: 6,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(84.5, 68.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let scheme = ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: "default".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Forward,
        active_scheme_id: "s1".to_string(),
        schemes: vec![ControlScheme {
            id: "s1".to_string(),
            name: "S1".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls,
        }],
        gamepad_settings: Default::default(),
    };
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = SharedSink {
        events: Arc::clone(&events),
    };
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("test").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;
    let runtime = InputRuntime::spawn(cfg, sink).expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle.send(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }).expect("lock");
    handle.flush().expect("flush lock");
    events.lock().clear();

    // Seed initial pan update, then immediately enqueue 8K-style bursts with LMB clicks inside 1ms.
    handle.send(HostInputEvent::MouseMoveRel { dx: 5.0, dy: 0.0 }).expect("seed");
    handle
        .send(HostInputEvent::MouseButton {
            button: HostMouseButton::Left,
            down: true,
            x: 800.0,
            y: 450.0,
        })
        .expect("lmb down");
    for _ in 0..8 {
        handle.send(HostInputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 }).expect("rel");
    }
    handle
        .send(HostInputEvent::MouseButton {
            button: HostMouseButton::Left,
            down: false,
            x: 800.0,
            y: 450.0,
        })
        .expect("lmb up");
    for _ in 0..8 {
        handle.send(HostInputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 }).expect("rel2");
    }
    let mid_updates = events
        .lock()
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
        .count();
    assert!(
        mid_updates <= 1,
        "clicks inside 1ms window must NOT flush extra pan Updates early (got {mid_updates})"
    );

    std::thread::sleep(Duration::from_millis(6));
    handle.flush().expect("flush final");
    let final_updates: Vec<f64> = events
        .lock()
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert!(
        (1..=2).contains(&final_updates.len()),
        "expected 1-2 coalesced 1ms pan updates across clicks, got {final_updates:?}"
    );
    let expected_x = 1600.0 * (0.5 + (5.0 + 32.0) * 0.4 * 0.15 / 100.0);
    assert!(
        (*final_updates.last().expect("last update") - expected_x).abs() <= 1.5,
        "lost delta across clicks: got {:?}, expected {expected_x}",
        final_updates.last()
    );
    runtime.shutdown();
}

#[test]
fn aim_pan_fast_flick_updates_ema_velocity_while_draining() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls); // 1600x900
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Slow pan (0.3 %/ms: 3% per 10ms) until hitting right edge (max_x = 94%).
    let mut t = t0;
    for _ in 0..10 {
        t += Duration::from_millis(10);
        engine
            .handle_event(HostInputEvent::MouseMoveRel { dx: 20.0, dy: 0.0 }, t, &mut sink)
            .expect("slow pan");
    }
    assert!(
        sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "expected right-edge recenter End"
    );

    // Immediately flick fast (4.5 %/ms = 9% per 2ms) across the 2ms recenter gap and first drain tick.
    sink.events.clear();
    for step in 1..=2 {
        let ts = t + Duration::from_millis(step * 2);
        engine
            .handle_event(HostInputEvent::MouseMoveRel { dx: 60.0, dy: 0.0 }, ts, &mut sink)
            .expect("fast flick in gap");
        engine.tick(ts, &mut sink).expect("tick");
    }
    let reanchor_x = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("recenter Begin at +2ms");
    let first_update_x = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("first drain Update at +4ms");
    let step_px = first_update_x - reanchor_x;
    assert!(
        step_px > 1600.0 * 0.04,
        "EMA velocity stayed frozen during recenter gap: first drain step was only {step_px}px"
    );
    assert!(
        step_px <= 1600.0 * 0.12 + 1.5,
        "drain step exceeded 6%/ms (12% per 2ms) cap: {step_px}px"
    );
}

#[test]
fn aim_pan_drain_to_direct_handoff_never_double_emits() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Hit edge with a modest remainder (cur_x=65 -> +30% = 95%, queued remainder=30%).
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 200.0, dy: 0.0 }, t0, &mut sink)
        .expect("edge");
    engine.tick(t0 + Duration::from_millis(2), &mut sink).expect("begin");
    // Drain all 30% (3 steps at +4, +6, +8ms under 2ms/12% per-step cap).
    let mut t_last_drain = t0 + Duration::from_millis(4);
    for ms in [4u64, 6, 8] {
        t_last_drain = t0 + Duration::from_millis(ms);
        engine.tick(t_last_drain, &mut sink).expect("drain");
    }

    // 200us after final drain step emptied pending_dx, a new MouseMoveRel must buffer until +2ms.
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::MouseMoveRel { dx: 10.0, dy: 0.0 },
            t_last_drain + Duration::from_micros(200),
            &mut sink,
        )
        .expect("early move after drain");
    assert!(
        sink.events.is_empty(),
        "expected early move 200us after drain to wait for 2ms cadence, got {:?}",
        sink.events
    );
    engine
        .tick(t_last_drain + Duration::from_millis(2), &mut sink)
        .expect("paced handoff");
    assert_eq!(
        sink.events
            .iter()
            .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
            .count(),
        1
    );
}

#[test]
fn aim_pan_idle_recenter_only_triggers_near_edge() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 6.0,
                delay_ms: 9,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Drift 27% left (65% -> 38%), leaving 32% runway to min_x=6%: must NOT idle-recenter.
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: -180.0, dy: 0.0 }, t0, &mut sink)
        .expect("drift left");
    engine
        .tick(t0 + Duration::from_millis(260), &mut sink)
        .expect("idle wait left");
    assert!(
        sink.events.iter().all(|e| !matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "must not idle-recenter when ample left runway remains"
    );

    // Drift right to 80% (14% from max_x=94%, <= 16% threshold): MUST idle-recenter after 220ms.
    let t1 = t0 + Duration::from_millis(300);
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 280.0, dy: 0.0 }, t1, &mut sink)
        .expect("drift right");
    sink.events.clear();
    engine
        .tick(t1 + Duration::from_millis(220), &mut sink)
        .expect("idle wait right");
    assert!(
        sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })),
        "expected idle recenter End when parked within 16% of right edge"
    );
}

#[test]
fn dpad_ramp_is_gated_on_tick_step_during_1khz_pan_ticks() {
    let controls = vec![item(
        "move",
        ControlKind::DPad {
            center: Point2D::new(14.0, 74.0),
            radius: 8.5,
            speed: 300.0,
            activation_delay_ms: 0,
            activation_speed: 0.0,
            deadzone_radius: 0.0,
            expiry_time_ms: None,
            keys: DirectionKeys {
                up: vec!["W".to_string()],
                left: vec!["A".to_string()],
                down: vec!["S".to_string()],
                right: vec!["D".to_string()],
            },
            gamepad_stick: None,
            speed_modifiers: Vec::new(),
            moba_dpad_enabled: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "W".into(), qcode: None }, t0, &mut sink)
        .expect("press W");
    sink.events.clear();

    for ms in 1..=16 {
        engine
            .tick(t0 + Duration::from_millis(ms), &mut sink)
            .expect("1khz tick");
    }
    let updates = sink
        .events
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
        .count();
    assert_eq!(
        updates, 2,
        "expected D-pad ramp to emit only at 8ms and 16ms during 1kHz ticks, got {updates}"
    );
}

#[test]
fn aim_pan_slow_pan_edge_recenter_has_no_velocity_spike() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 0.55,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    sink.events.clear();

    // Steady slow pan at 3.6 counts / 2ms (~4.8 px per step on 1600px) across the right edge.
    let mut t = t0;
    for _ in 0..160 {
        t += Duration::from_millis(2);
        engine
            .handle_event(HostInputEvent::MouseMoveRel { dx: 3.6, dy: 0.0 }, t, &mut sink)
            .expect("slow pan");
        engine.tick(t, &mut sink).expect("tick");
    }

    let mut saw_end = false;
    let mut post_recenter_steps = Vec::new();
    let mut prev_x: Option<f64> = None;
    for ev in &sink.events {
        if let GuestInputEvent::Touch { kind, x_px, .. } = ev {
            match kind {
                TouchKind::End => {
                    saw_end = true;
                    prev_x = None;
                }
                TouchKind::Begin => {
                    prev_x = Some(*x_px);
                }
                TouchKind::Update => {
                    if saw_end {
                        if let Some(px) = prev_x {
                            post_recenter_steps.push((*x_px - px).abs());
                        }
                    }
                    prev_x = Some(*x_px);
                }
                TouchKind::Cancel => {}
            }
        }
    }
    assert!(saw_end, "expected slow pan to trigger right-edge recenter");
    assert!(!post_recenter_steps.is_empty(), "expected post-recenter updates");
    let max_step = post_recenter_steps.iter().copied().fold(0.0f64, f64::max);
    // Normal step is 3.6 * 0.55 * 0.15 / 100 * 1600 = 4.752 px; max drain must stay near 1.25x (~6 px), never 4x (19 px).
    assert!(
        max_step <= 8.0,
        "post-recenter drain spiked on steady slow pan: max_step={max_step}px steps={post_recenter_steps:?}"
    );
}

#[test]
fn aim_pan_post_pause_fast_flick_drains_at_flick_velocity() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let (mut engine, mut sink, t0) = focused_engine(controls);
    engine
        .handle_event(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }, t0, &mut sink)
        .expect("lock");
    // Prime with a tiny move then pause 70ms (resting hand).
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 1.0, dy: 0.0 }, t0, &mut sink)
        .expect("seed");
    sink.events.clear();

    // Sudden fast flick (+300 counts = +45% > max_x=95%) after 70ms pause.
    let t_flick = t0 + Duration::from_millis(70);
    engine
        .handle_event(HostInputEvent::MouseMoveRel { dx: 300.0, dy: 0.0 }, t_flick, &mut sink)
        .expect("post-pause flick");
    assert!(sink.events.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::End, .. })));

    sink.events.clear();
    engine.tick(t_flick + Duration::from_millis(2), &mut sink).expect("recenter begin");
    let begin_x = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("recenter begin x");
    sink.events.clear();
    engine.tick(t_flick + Duration::from_millis(4), &mut sink).expect("first drain");
    let upd_x = sink
        .events
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("first drain update");
    let step_px = upd_x - begin_x;
    // Must drain near the 6%/ms cap (12% * 1600 = 192 px), not throttled by dividing by 70ms (~9 px).
    assert!(
        step_px >= 160.0,
        "post-pause flick was throttled by silence interval: step_px={step_px}"
    );
}

#[test]
fn worker_keeps_coalescing_8khz_burst_during_recenter_and_drain() {
    let controls = vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(65.0, 46.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: vec!["AltLeft".to_string()],
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )];
    let scheme = ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: "default".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Forward,
        active_scheme_id: "s1".to_string(),
        schemes: vec![ControlScheme {
            id: "s1".to_string(),
            name: "S1".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls,
        }],
        gamepad_settings: Default::default(),
    };
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = SharedSink {
        events: Arc::clone(&events),
    };
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("test").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;
    let runtime = InputRuntime::spawn(cfg, sink).expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle.send(HostInputEvent::KeyDown { key: "F1".into(), qcode: None }).expect("lock");
    handle.flush().expect("flush lock");
    events.lock().clear();

    // Trigger right-edge recenter (dx=250 -> +37.5% > 95%), then immediately feed 8kHz packets
    // (16 * 10 counts = 160 counts = +24%) across the 2ms recenter gap.
    handle.send(HostInputEvent::MouseMoveRel { dx: 250.0, dy: 0.0 }).expect("edge flick");
    handle.flush().expect("flush edge");
    let start = Instant::now();
    for i in 0..16u64 {
        std::thread::sleep(Duration::from_micros(125));
        handle.send(HostInputEvent::MouseMoveRel { dx: 10.0, dy: 0.0 }).expect("8k");
        let _ = start;
        let _ = i;
    }
    std::thread::sleep(Duration::from_millis(20));
    handle.flush().expect("flush drain");

    let snap = events.lock().clone();
    let recenter_begin = snap
        .iter()
        .position(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. }))
        .expect("recenter begin");
    let first_update_after = snap[recenter_begin + 1..]
        .iter()
        .find_map(|e| match e {
            GuestInputEvent::Touch { kind: TouchKind::Update, x_px, .. } => Some(*x_px),
            _ => None,
        })
        .expect("drain update after recenter begin");
    let begin_x = match snap[recenter_begin] {
        GuestInputEvent::Touch { x_px, .. } => x_px,
        _ => unreachable!(),
    };
    let step_px = first_update_after - begin_x;
    assert!(
        step_px >= 120.0,
        "8kHz burst during recenter corrupted EMA drain speed: step_px={step_px}"
    );
    let overlay_ver = handle.overlay_version();
    assert!(overlay_ver >= 2, "expected overlay_version to advance after lock, got {overlay_ver}");
    runtime.shutdown();
}

#[test]
fn layout_independent_cyrillic_normalization_and_mmb_dispatch() {
    // Physical evdev 27 (']' / 'ъ') with Cyrillic keysym resolves to BracketRight.
    assert_eq!(gdk_event_to_canonical(27 + 8, 0x06df), Some("BracketRight"));
    // Even without a hardware keycode, Cyrillic keysym resolves to physical US-QWERTY token.
    assert_eq!(gdk_event_to_canonical(0, 0x06df), Some("BracketRight"));
    assert_eq!(gdk_event_to_canonical(0, 0x06c3), Some("W"));
    assert_eq!(canonicalize_binding_token("Cyrillic_hardsign"), "BracketRight");
    assert_eq!(canonicalize_binding_token("Cyrillic_tse"), "W");
    assert_eq!(canonicalize_binding_token("ъ"), "BracketRight");
    assert_eq!(canonicalize_binding_token("mouse:middle"), "mouse:middle");
    assert_eq!(canonicalize_binding_token("MMB"), "mouse:middle");

    // SchemeStore auto-normalizes legacy Cyrillic bindings on load.
    let tmp = tempdir().expect("tempdir");
    let store = SchemeStore::new(tmp.path().join("keymaps"));
    let mut legacy = default_profile_fallback("com.example.layout");
    legacy.schemes[0].controls.push(ControlItem {
        id: "tap_legacy".to_string(),
        category: "general".to_string(),
        label: LocalizedText::new("Legacy", "Старый"),
        overlay: OverlayConfig::default(),
        exclusive: ExclusiveConfig::default(),
        note: None,
        kind: ControlKind::Tap {
            anchor: Point2D::new(30.0, 40.0),
            keys: vec!["Cyrillic_hardsign".to_string()],
        },
    });
    store.save_user_scheme(&legacy).expect("save legacy");
    let loaded = store
        .load_app_scheme_optional("com.example.layout")
        .expect("load ok")
        .expect("present");
    let tap_keys = loaded.schemes[0]
        .controls
        .iter()
        .find(|c| c.id == "tap_legacy")
        .map(ControlItem::bound_keys)
        .expect("tap present");
    assert_eq!(tap_keys, vec!["BracketRight".to_string()]);

    // Middle mouse button dispatches both Tap and AimPanShoot fire sub-action.
    let scheme = ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: "com.example.mmb".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Suppress,
        active_scheme_id: "s1".to_string(),
        schemes: vec![ControlScheme {
            id: "s1".to_string(),
            name: "MMB".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.7,
            controls: vec![
                ControlItem {
                    id: "mmb_tap".to_string(),
                    category: "combat".to_string(),
                    label: LocalizedText::new("MMB Tap", "СКМ"),
                    overlay: OverlayConfig::default(),
                    exclusive: ExclusiveConfig::default(),
                    note: None,
                    kind: ControlKind::Tap {
                        anchor: Point2D::new(25.0, 50.0),
                        keys: vec!["mouse:middle".to_string()],
                    },
                },
                ControlItem {
                    id: "mmb_aim".to_string(),
                    category: "camera".to_string(),
                    label: LocalizedText::new("Aim", "Прицел"),
                    overlay: OverlayConfig::default(),
                    exclusive: ExclusiveConfig::default(),
                    note: None,
                    kind: ControlKind::AimPanShoot {
                        anchor: Point2D::new(60.0, 50.0),
                        toggle_keys: vec!["F1".to_string()],
                        suspend_keys: Vec::new(),
                        sensitivity_x: 1.0,
                        sensitivity_ratio_y: 1.0,
                        mouse_acceleration: false,
                        recenter: RecenterConfig::default(),
                        fire: Some(SubActionPoint {
                            enabled: true,
                            anchor: Some(Point2D::new(80.0, 70.0)),
                            keys: vec!["mouse:middle".to_string()],
                        }),
                        free_look: None,
                        ads_modifier: None,
                        gamepad_stick: None,
                        gamepad_sensitivity: 1.0,
                        auto_disable: false,
                    },
                },
            ],
        }],
        gamepad_settings: Default::default(),
    };
    let mut engine = KeymapperEngine::new(scheme, ViewportGeometry::new(1000, 1000), 10);
    let mut sink = RecordingSink::default();
    let t0 = Instant::now();
    engine
        .handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink)
        .expect("focus");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Middle,
                down: true,
                x: 500.0,
                y: 500.0,
            },
            t0,
            &mut sink,
        )
        .expect("mmb down");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
            if (*x_px - 250.0).abs() < 1.0 && (*y_px - 500.0).abs() < 1.0
    )));
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Middle,
                down: false,
                x: 500.0,
                y: 500.0,
            },
            t0 + Duration::from_millis(10),
            &mut sink,
        )
        .expect("mmb up");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::End, x_px, y_px, .. }
            if (*x_px - 250.0).abs() < 1.0 && (*y_px - 500.0).abs() < 1.0
    )));

    // Engage aim mode and confirm MMB triggers the fire sub-action anchor too.
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::KeyDown {
                key: "F1".to_string(),
                qcode: None,
            },
            t0 + Duration::from_millis(20),
            &mut sink,
        )
        .expect("aim on");
    sink.events.clear();
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Middle,
                down: true,
                x: 500.0,
                y: 500.0,
            },
            t0 + Duration::from_millis(30),
            &mut sink,
        )
        .expect("mmb fire down");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
            if (*x_px - 800.0).abs() < 1.0 && (*y_px - 700.0).abs() < 1.0
    )));
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Middle,
                down: false,
                x: 500.0,
                y: 500.0,
            },
            t0 + Duration::from_millis(40),
            &mut sink,
        )
        .expect("mmb fire up");
    assert!(sink.events.iter().any(|e| matches!(
        e,
        GuestInputEvent::Touch { kind: TouchKind::End, x_px, y_px, .. }
            if (*x_px - 800.0).abs() < 1.0 && (*y_px - 700.0).abs() < 1.0
    )));
}

#[test]
fn standoff2_shop_script_toggles_cursor_only_when_f1_aim_active() {
    let file = qp_core::keymap::load_builtin_profile("com.axlebolt.standoff2")
        .expect("standoff2 builtin")
        .expect("valid standoff2 profile");
    let vp = ViewportGeometry::new(1600, 900);
    let mut engine = KeymapperEngine::new(file, vp, 10);
    let mut sink = RecordingSink::default();
    let t0 = Instant::now();
    engine.handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink).expect("focus");

    let press_key = |eng: &mut KeymapperEngine, sink: &mut RecordingSink, key: &str, ms: u64| {
        let t = t0 + Duration::from_millis(ms);
        eng.handle_event(HostInputEvent::KeyDown { key: key.to_string(), qcode: None }, t, sink)
            .expect("key down");
        eng.handle_event(HostInputEvent::KeyUp { key: key.to_string(), qcode: None }, t + Duration::from_millis(5), sink)
            .expect("key up");
        eng.tick(t + Duration::from_millis(25), sink).expect("script finish");
    };

    // Scenario 1: F1 ON -> B unlocks cursor & taps anchor -> B again restores F1 aim lock.
    press_key(&mut engine, &mut sink, "F1", 10);
    assert!(engine.is_pointer_locked(), "F1 must lock aim");
    sink.events.clear();
    press_key(&mut engine, &mut sink, "B", 50);
    assert!(!engine.is_pointer_locked(), "entering shop must show cursor");
    assert!(
        sink.events.iter().any(|e| matches!(
            e,
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
                if (*x_px - 320.0).abs() < 2.0 && (*y_px - 126.0).abs() < 2.0
        )),
        "B must tap buy_menu anchor (20%, 14%) => (320, 126)"
    );
    press_key(&mut engine, &mut sink, "B", 100);
    assert!(engine.is_pointer_locked(), "exiting shop must restore F1 aim lock");

    // Scenario 2: F1 OFF -> B opens & closes shop without ever locking cursor.
    press_key(&mut engine, &mut sink, "F1", 150);
    assert!(!engine.is_pointer_locked(), "F1 toggle off");
    press_key(&mut engine, &mut sink, "B", 200);
    assert!(!engine.is_pointer_locked(), "shop open with F1 off keeps cursor unlocked");
    press_key(&mut engine, &mut sink, "B", 250);
    assert!(!engine.is_pointer_locked(), "shop close with F1 off must NOT lock cursor");

    // Scenario 3: F1 ON -> B suspends -> manual F1 clears suspend -> B suspends again.
    press_key(&mut engine, &mut sink, "F1", 300);
    assert!(engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "B", 350);
    assert!(!engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "F1", 400);
    assert!(engine.is_pointer_locked(), "manual F1 re-locks aim");
    press_key(&mut engine, &mut sink, "B", 450);
    assert!(!engine.is_pointer_locked(), "next B unlocks cursor again");

    // Scenario 4: Focus lost while shop suspended clears saved suspension state.
    engine.handle_event(HostInputEvent::FocusChanged(false), t0 + Duration::from_millis(500), &mut sink).expect("blur");
    engine.handle_event(HostInputEvent::FocusChanged(true), t0 + Duration::from_millis(520), &mut sink).expect("refocus");
    press_key(&mut engine, &mut sink, "B", 550);
    assert!(!engine.is_pointer_locked(), "blur must clear suspended aim state");

    let click_norm = |eng: &mut KeymapperEngine, sink: &mut RecordingSink, nx: f64, ny: f64, ms: u64| {
        let x = nx / 100.0 * 1600.0;
        let y = ny / 100.0 * 900.0;
        let t = t0 + Duration::from_millis(ms);
        eng.handle_event(
            HostInputEvent::MouseButton {
                button: qp_input::sink::HostMouseButton::Left,
                down: true,
                x,
                y,
            },
            t,
            sink,
        )
        .expect("mouse down");
        eng.handle_event(
            HostInputEvent::MouseButton {
                button: qp_input::sink::HostMouseButton::Left,
                down: false,
                x,
                y,
            },
            t + Duration::from_millis(5),
            sink,
        )
        .expect("mouse up");
    };

    // Scenario 5: Clicking inside the shop keeps cursor unlocked; clicking top-right X delivers
    // the tap to the guest, schedules a wake deadline, stays unlocked at t=0, and re-locks after 45ms.
    press_key(&mut engine, &mut sink, "F1", 600);
    assert!(engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "B", 650);
    assert!(!engine.is_pointer_locked());
    click_norm(&mut engine, &mut sink, 50.0, 50.0, 700);
    engine.tick(t0 + Duration::from_millis(750), &mut sink).expect("tick");
    assert!(!engine.is_pointer_locked(), "clicking shop center must keep cursor unlocked");
    click_norm(&mut engine, &mut sink, 80.0, 85.0, 780);
    engine.tick(t0 + Duration::from_millis(830), &mut sink).expect("tick");
    assert!(!engine.is_pointer_locked(), "clicking shop bottom-right must keep cursor unlocked");

    sink.events.clear();
    click_norm(&mut engine, &mut sink, 95.0, 6.5, 860);
    assert!(
        sink.events.iter().any(|e| matches!(
            e,
            GuestInputEvent::Touch { kind: TouchKind::Begin, x_px, y_px, .. }
                if (*x_px - 1520.0).abs() < 2.0 && (*y_px - 58.5).abs() < 2.0
        )),
        "close-button click must send Begin tap at (95%, 6.5%)"
    );
    assert!(
        sink.events.iter().any(|e| matches!(
            e,
            GuestInputEvent::Touch { kind: TouchKind::End, x_px, y_px, .. }
                if (*x_px - 1520.0).abs() < 2.0 && (*y_px - 58.5).abs() < 2.0
        )),
        "close-button click must send End tap at (95%, 6.5%)"
    );
    assert!(
        engine.next_deadline().is_some(),
        "close-button click must schedule a wake-up deadline"
    );
    assert!(
        !engine.is_pointer_locked(),
        "cursor must stay unlocked at release so Unity dismisses the buy menu"
    );
    engine.tick(t0 + Duration::from_millis(865 + 45), &mut sink).expect("resume tick");
    assert!(
        engine.is_pointer_locked(),
        "close-button click must restore F1 aim lock after settle delay"
    );

    // Scenario 6: Pressing B again after X-close cleanly unlocks cursor (no desync).
    press_key(&mut engine, &mut sink, "B", 950);
    assert!(!engine.is_pointer_locked(), "next B after X-close must unlock cursor");

    // Scenario 7: Dragging from outside into the close rect must NOT re-lock aim.
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: qp_input::sink::HostMouseButton::Left,
                down: true,
                x: 800.0,
                y: 450.0,
            },
            t0 + Duration::from_millis(1000),
            &mut sink,
        )
        .expect("drag down");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: qp_input::sink::HostMouseButton::Left,
                down: false,
                x: 1520.0,
                y: 58.5,
            },
            t0 + Duration::from_millis(1010),
            &mut sink,
        )
        .expect("drag up");
    engine.tick(t0 + Duration::from_millis(1060), &mut sink).expect("drag tick");
    assert!(!engine.is_pointer_locked(), "drag ending in close rect must not lock aim");

    // Scenario 8: Focus lost during the 40ms post-click window cancels pending auto-lock.
    click_norm(&mut engine, &mut sink, 95.0, 6.5, 1100);
    engine.handle_event(HostInputEvent::FocusChanged(false), t0 + Duration::from_millis(1110), &mut sink).expect("blur");
    engine.handle_event(HostInputEvent::FocusChanged(true), t0 + Duration::from_millis(1120), &mut sink).expect("refocus");
    engine.tick(t0 + Duration::from_millis(1170), &mut sink).expect("post-blur tick");
    assert!(!engine.is_pointer_locked(), "focus loss during settle window must cancel auto-lock");

    // Scenario 9: Pressing B during the 40ms window cancels auto-lock and keeps cursor unlocked.
    press_key(&mut engine, &mut sink, "F1", 1200);
    assert!(engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "B", 1250);
    assert!(!engine.is_pointer_locked());
    click_norm(&mut engine, &mut sink, 95.0, 6.5, 1300);
    press_key(&mut engine, &mut sink, "B", 1315);
    engine.tick(t0 + Duration::from_millis(1370), &mut sink).expect("after B tick");
    assert!(!engine.is_pointer_locked(), "rapid X + B must cancel pending auto-lock");

    // Scenario 10: Pressing F1 during the 40ms window cancels pending auto-lock cleanly.
    press_key(&mut engine, &mut sink, "F1", 1400);
    assert!(engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "B", 1450);
    assert!(!engine.is_pointer_locked());
    click_norm(&mut engine, &mut sink, 95.0, 6.5, 1500);
    press_key(&mut engine, &mut sink, "F1", 1515);
    assert!(engine.is_pointer_locked(), "F1 during settle window locks aim immediately");
    engine.tick(t0 + Duration::from_millis(1570), &mut sink).expect("after F1 tick");
    assert!(engine.is_pointer_locked(), "pending auto-lock must not double-toggle");

    // Scenario 11: F1 OFF -> B -> X click + 50ms tick keeps cursor unlocked.
    press_key(&mut engine, &mut sink, "F1", 1600);
    assert!(!engine.is_pointer_locked());
    press_key(&mut engine, &mut sink, "B", 1650);
    click_norm(&mut engine, &mut sink, 95.0, 6.5, 1700);
    engine.tick(t0 + Duration::from_millis(1755), &mut sink).expect("f1 off tick");
    assert!(!engine.is_pointer_locked(), "X click with F1 off must NOT lock cursor");
}

#[test]
fn upgrade_standoff2_shop_script_preserves_custom_anchor_and_keys() {
    let mut legacy = ControlSchemeFile {
        schema_version: 1,
        package_id: "com.axlebolt.standoff2".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Suppress,
        active_scheme_id: "custom".to_string(),
        schemes: vec![ControlScheme {
            id: "custom".to_string(),
            name: "Custom".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls: vec![item(
                "buy_menu",
                ControlKind::Tap {
                    anchor: Point2D::new(24.7, 86.0),
                    keys: vec!["B".to_string(), "F2".to_string()],
                },
            )],
        }],
        gamepad_settings: qp_core::keymap::GamepadSettings::default(),
    };
    qp_input::engine::upgrade_standoff2_shop_script(&mut legacy);
    match &legacy.schemes[0].controls[0].kind {
        ControlKind::Script {
            anchor,
            keys,
            on_press,
            on_release,
        } => {
            assert!((anchor.x - 24.7).abs() < 1e-4);
            assert!((anchor.y - 86.0).abs() < 1e-4);
            assert_eq!(keys, &vec!["B".to_string(), "F2".to_string()]);
            assert_eq!(
                on_press,
                &vec![
                    "tap anchor 20".to_string(),
                    "toggleCursor 88 0 100 16".to_string()
                ]
            );
            assert!(on_release.is_empty());
        }
        other => panic!("expected upgraded Script control, got {other:?}"),
    }
    // Idempotent on second call.
    let before = legacy.clone();
    qp_input::engine::upgrade_standoff2_shop_script(&mut legacy);
    assert_eq!(legacy, before);

    // Upgrades v1 buy_menu script (`toggleCursor` without close rect) in place.
    let mut v1 = ControlSchemeFile {
        schema_version: 1,
        package_id: "com.axlebolt.standoff2".to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Suppress,
        active_scheme_id: "s".to_string(),
        schemes: vec![ControlScheme {
            id: "s".to_string(),
            name: "S".to_string(),
            origin: SchemeOrigin::User,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls: vec![item(
                "buy_menu",
                ControlKind::Script {
                    anchor: Point2D::new(20.0, 14.0),
                    keys: vec!["B".to_string()],
                    on_press: vec!["tap anchor 20".to_string(), "toggleCursor".to_string()],
                    on_release: Vec::new(),
                },
            )],
        }],
        gamepad_settings: qp_core::keymap::GamepadSettings::default(),
    };
    qp_input::engine::upgrade_standoff2_shop_script(&mut v1);
    match &v1.schemes[0].controls[0].kind {
        ControlKind::Script { on_press, .. } => {
            assert_eq!(
                on_press,
                &vec![
                    "tap anchor 20".to_string(),
                    "toggleCursor 88 0 100 16".to_string()
                ]
            );
        }
        other => panic!("expected upgraded v1 Script control, got {other:?}"),
    }

    // Preserves user-customized scripts untouched.
    let mut custom = v1.clone();
    custom.schemes[0].controls[0].kind = ControlKind::Script {
        anchor: Point2D::new(20.0, 14.0),
        keys: vec!["B".to_string()],
        on_press: vec!["tap anchor 30".to_string(), "toggleCursor 80 0 100 20".to_string()],
        on_release: Vec::new(),
    };
    let custom_before = custom.clone();
    qp_input::engine::upgrade_standoff2_shop_script(&mut custom);
    assert_eq!(custom, custom_before);
}

#[test]
fn next_deadline_advances_without_busy_spin_for_active_controls() {
    let controls = vec![
        item(
            "sw",
            ControlKind::Swipe {
                start: Point2D::new(20.0, 50.0),
                end: Point2D::new(80.0, 50.0),
                speed: 200.0,
                hold: false,
                cancel_on_release: false,
                keys: vec!["J".to_string()],
            },
        ),
        item(
            "scr",
            ControlKind::Scroll {
                anchor: Point2D::new(50.0, 50.0),
                speed: 100.0,
                amplitude: 25.0,
                consume_wheel: true,
            },
        ),
        item(
            "skill_q",
            ControlKind::MobaSkillPad {
                anchor: Point2D::new(80.0, 75.0),
                hero_origin: Some(Point2D::new(50.0, 50.0)),
                radius: 10.0,
                deadzone_radius: 1.0,
                y_axis_ratio: 1.0,
                cast_mode: MobaCastMode::Quick,
                keys: vec!["Q".to_string()],
                autocast_toggle_keys: Vec::new(),
                stop_movement_on_cast: false,
                min_skill_time_ms: 0,
                min_skill_hold_time_ms: 0,
                min_swipe_radius: 0.0,
                skill_speed: 200.0,
                cancel: Some(MobaCancelConfig {
                    enabled: true,
                    anchor: Some(Point2D::new(90.0, 20.0)),
                    keys: vec!["T".to_string()],
                    speed: 100.0,
                    no_cancel_on_switch: false,
                    grace_ms: 0,
                }),
            },
        ),
        item(
            "script_sw",
            ControlKind::Script {
                anchor: Point2D::new(50.0, 50.0),
                keys: vec!["K".to_string()],
                on_press: vec!["swipe 20 50 80 50 120".to_string()],
                on_release: Vec::new(),
            },
        ),
    ];

    // 1. Swipe
    {
        let (mut engine, mut sink, t0) = focused_engine(controls.clone());
        engine
            .handle_event(
                HostInputEvent::KeyDown {
                    key: "J".to_string(),
                    qcode: None,
                },
                t0,
                &mut sink,
            )
            .expect("swipe down");
        let t1 = t0 + Duration::from_millis(16);
        engine.tick(t1, &mut sink).expect("swipe tick");
        let dl = engine.next_deadline().expect("swipe deadline");
        assert!(dl > t1, "swipe busy-spin: dl={dl:?} <= t1={t1:?}");
    }

    // 2. Scroll
    {
        let (mut engine, mut sink, t0) = focused_engine(controls.clone());
        engine
            .handle_event(HostInputEvent::Scroll { dx: 0.0, dy: 1.0 }, t0, &mut sink)
            .expect("scroll");
        let t1 = t0 + Duration::from_millis(16);
        engine.tick(t1, &mut sink).expect("scroll tick");
        let dl = engine.next_deadline().expect("scroll deadline");
        assert!(dl > t1, "scroll busy-spin: dl={dl:?} <= t1={t1:?}");
    }

    // 3. MobaSkillPad::Canceling
    {
        let (mut engine, mut sink, t0) = focused_engine(controls.clone());
        engine
            .handle_event(
                HostInputEvent::KeyDown {
                    key: "Q".to_string(),
                    qcode: None,
                },
                t0,
                &mut sink,
            )
            .expect("skill down");
        engine
            .handle_event(
                HostInputEvent::KeyDown {
                    key: "T".to_string(),
                    qcode: None,
                },
                t0 + Duration::from_millis(5),
                &mut sink,
            )
            .expect("skill cancel");
        let t1 = t0 + Duration::from_millis(16);
        engine.tick(t1, &mut sink).expect("cancel tick");
        let dl = engine.next_deadline().expect("cancel deadline");
        assert!(dl > t1, "moba cancel busy-spin: dl={dl:?} <= t1={t1:?}");
    }

    // 4. Script active_swipe
    {
        let (mut engine, mut sink, t0) = focused_engine(controls);
        engine
            .handle_event(
                HostInputEvent::KeyDown {
                    key: "K".to_string(),
                    qcode: None,
                },
                t0,
                &mut sink,
            )
            .expect("script down");
        let t1 = t0 + Duration::from_millis(16);
        engine.tick(t1, &mut sink).expect("script tick");
        let dl = engine.next_deadline().expect("script swipe deadline");
        assert!(dl > t1, "script swipe busy-spin: dl={dl:?} <= t1={t1:?}");
    }
}

#[test]
fn flick_shot_burst_flushes_pending_pan_before_aim_fire_begin() {
    let scheme = make_scheme_file(vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(60.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: Vec::new(),
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: Some(SubActionPoint {
                enabled: true,
                anchor: Some(Point2D::new(85.0, 70.0)),
                keys: vec!["mouse:left".to_string()],
            }),
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )]);
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("flick").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;

    let events = Arc::new(Mutex::new(Vec::new()));
    let runtime = InputRuntime::spawn(
        cfg,
        SharedSink {
            events: Arc::clone(&events),
        },
    )
    .expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle
        .send(HostInputEvent::KeyDown {
            key: "F1".to_string(),
            qcode: None,
        })
        .expect("lock");
    handle.flush().expect("flush lock");
    assert!(handle.is_pointer_locked());

    // Arm the 2 ms pan pacer, then immediately send flick + fire inside the pacing window.
    handle
        .send(HostInputEvent::MouseMoveRel { dx: 10.0, dy: 0.0 })
        .expect("arm pan");
    handle.flush().expect("flush arm");
    handle
        .send(HostInputEvent::MouseMoveRel { dx: 50.0, dy: 0.0 })
        .expect("flick pan");
    handle
        .send(HostInputEvent::MouseButton {
            button: HostMouseButton::Left,
            down: true,
            x: 800.0,
            y: 450.0,
        })
        .expect("fire down");
    handle.flush().expect("flush burst");
    runtime.shutdown();

    let recorded = events.lock();
    let fire_idx = recorded
        .iter()
        .position(|e| {
            matches!(
                e,
                GuestInputEvent::Touch {
                    kind: TouchKind::Begin,
                    x_px,
                    y_px,
                    ..
                } if (*x_px - 1360.0).abs() < 2.0 && (*y_px - 630.0).abs() < 2.0
            )
        })
        .expect("aim fire Begin must be emitted");
    let pan_updates_before_fire: Vec<f64> = recorded[..fire_idx]
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch {
                kind: TouchKind::Update,
                x_px,
                ..
            } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert!(
        pan_updates_before_fire.len() >= 2,
        "pending flick pan must flush before AimFire Begin: {pan_updates_before_fire:?}"
    );
    let first_x = pan_updates_before_fire[0];
    let last_x = *pan_updates_before_fire.last().expect("last pan update");
    assert!(
        last_x > first_x + 80.0,
        "flick pan delta must precede AimFire Begin: first={first_x}, last={last_x}"
    );
}

#[test]
fn worker_latency_microbenchmark_10k_mouse_rel() {
    const EVENTS: usize = 10_000;
    let scheme = make_scheme_file(vec![item(
        "aim",
        ControlKind::AimPanShoot {
            anchor: Point2D::new(50.0, 50.0),
            toggle_keys: vec!["F1".to_string()],
            suspend_keys: Vec::new(),
            sensitivity_x: 1.0,
            sensitivity_ratio_y: 1.0,
            mouse_acceleration: false,
            recenter: RecenterConfig {
                edge_margin_pct: 5.0,
                delay_ms: 20,
            },
            fire: None,
            free_look: None,
            ads_modifier: None,
            gamepad_stick: None,
            gamepad_sensitivity: 1.0,
            auto_disable: false,
        },
    )]);
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("bench_rel").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;

    let count = Arc::new(AtomicUsize::new(0));
    let sink_events = Arc::new(Mutex::new(Vec::with_capacity(EVENTS)));
    let sink = CountingSink {
        count: Arc::clone(&count),
        timestamps_ns: Some(Arc::clone(&sink_events)),
        origin: Instant::now(),
    };
    let runtime = InputRuntime::spawn(cfg, sink).expect("spawn");
    let handle = runtime.handle();
    handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
    handle
        .send(HostInputEvent::KeyDown {
            key: "F1".to_string(),
            qcode: None,
        })
        .expect("lock");
    handle.flush().expect("flush lock");
    assert!(handle.is_pointer_locked());

    let start = Instant::now();
    for i in 0..EVENTS {
        let dx = if i % 2 == 0 { 1.0 } else { -1.0 };
        handle
            .send(HostInputEvent::MouseMoveRel { dx, dy: 0.0 })
            .expect("mouse rel");
    }
    handle.flush().expect("flush bench");
    let total = start.elapsed();

    let mean_us = total.as_secs_f64() * 1_000_000.0 / EVENTS as f64;
    let mut deltas_ns: Vec<u64> = {
        let stamps = sink_events.lock();
        stamps.windows(2).map(|w| w[1].saturating_sub(w[0])).collect()
    };
    deltas_ns.sort_unstable();
    let (p50_us, p99_us) = if deltas_ns.is_empty() {
        (0.0, 0.0)
    } else {
        (
            deltas_ns[deltas_ns.len() / 2] as f64 / 1000.0,
            deltas_ns[(deltas_ns.len() * 99) / 100] as f64 / 1000.0,
        )
    };
    eprintln!(
        "qp-input 10k mouse_rel dispatch: total={:.3} ms, mean={:.3} us, p50={:.3} us, p99={:.3} us, emitted={}",
        total.as_secs_f64() * 1000.0,
        mean_us,
        p50_us,
        p99_us,
        count.load(Ordering::Relaxed)
    );
    assert!(mean_us < 50.0, "mean mouse_rel dispatch overhead too high: {mean_us:.3} us");
    runtime.shutdown();
}

#[test]
fn direct_pointer_drag_paces_2khz_mouse_move_abs_to_500hz_without_losing_final_pos() {
    let scheme = qp_core::keymap::empty_passthrough_scheme_file("com.test.launcher");
    let vp = ViewportGeometry::new(1600, 900);
    let mut engine = KeymapperEngine::new(scheme, vp, 10);
    let mut sink = RecordingSink::default();
    let t0 = Instant::now();

    engine
        .handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink)
        .expect("focus");
    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: true,
                x: 200.0,
                y: 300.0,
            },
            t0,
            &mut sink,
        )
        .expect("press");

    // Simulate 2000 Hz drag over 10 ms (20 moves, 500 us apart).
    for i in 1..=20 {
        let now = t0 + Duration::from_micros(i * 500);
        engine
            .handle_event(
                HostInputEvent::MouseMoveAbs {
                    x: 200.0 + (i as f64) * 15.0,
                    y: 300.0,
                },
                now,
                &mut sink,
            )
            .expect("drag");
        engine.tick(now, &mut sink).expect("tick");
    }

    let updates: Vec<f64> = sink
        .events
        .iter()
        .filter_map(|e| match e {
            GuestInputEvent::Touch {
                kind: TouchKind::Update,
                x_px,
                ..
            } => Some(*x_px),
            _ => None,
        })
        .collect();
    assert!(
        updates.len() <= 6,
        "2000 Hz drag over 10 ms must pace to <=500 Hz (~5 updates), got {}",
        updates.len()
    );
    assert!(
        updates.len() >= 4,
        "expected regular 500 Hz drag updates, got {}",
        updates.len()
    );

    // Move inside the pacing window without ticking, then verify next_deadline and End coordinate.
    let t_sub = t0 + Duration::from_micros(10_500);
    engine
        .handle_event(
            HostInputEvent::MouseMoveAbs { x: 525.0, y: 310.0 },
            t_sub,
            &mut sink,
        )
        .expect("sub-interval drag");
    assert!(
        engine.next_deadline().is_some(),
        "pending DirectPointer update must arm next_deadline even in RawPassthrough gate"
    );

    engine
        .handle_event(
            HostInputEvent::MouseButton {
                button: HostMouseButton::Left,
                down: false,
                x: 525.0,
                y: 310.0,
            },
            t_sub + Duration::from_micros(200),
            &mut sink,
        )
        .expect("release");
    assert!(
        engine.next_deadline().is_none(),
        "next_deadline must clear on DirectPointer release"
    );
    assert!(matches!(
        sink.events.last(),
        Some(GuestInputEvent::Touch {
            kind: TouchKind::End,
            x_px,
            y_px,
            ..
        }) if (*x_px - 525.0).abs() < 1.0 && (*y_px - 310.0).abs() < 1.0
    ));
}

#[test]
fn worker_coalesces_queued_mouse_move_abs_burst_before_click() {
    let scheme = qp_core::keymap::empty_passthrough_scheme_file("com.test.menu");
    let mut cfg = InputRuntimeConfig::new(
        InstanceId::new("absburst").expect("id"),
        scheme,
        ViewportGeometry::new(1600, 900),
    );
    cfg.gamepad.enabled = false;

    let recorded = Arc::new(Mutex::new(Vec::new()));
    struct SharedRec(Arc<Mutex<Vec<GuestInputEvent>>>);
    impl InputSink for SharedRec {
        fn send(&mut self, event: GuestInputEvent) -> Result<(), qp_input::InputError> {
            self.0.lock().push(event);
            Ok(())
        }
    }

    let rt = InputRuntime::spawn(cfg, SharedRec(Arc::clone(&recorded))).expect("spawn");
    let h = rt.handle();
    h.send(HostInputEvent::FocusChanged(true)).expect("focus");
    h.send(HostInputEvent::MouseButton {
        button: HostMouseButton::Left,
        down: true,
        x: 100.0,
        y: 100.0,
    })
    .expect("press");
    h.flush().expect("flush press");

    // Enqueue 40 absolute drag moves rapidly and release at the final coordinate.
    for i in 1..=40 {
        h.send(HostInputEvent::MouseMoveAbs {
            x: 100.0 + (i as f64) * 10.0,
            y: 120.0,
        })
        .expect("move abs");
    }
    h.send(HostInputEvent::MouseButton {
        button: HostMouseButton::Left,
        down: false,
        x: 500.0,
        y: 120.0,
    })
    .expect("release");
    h.flush().expect("flush");
    rt.shutdown();

    let evs = recorded.lock();
    let update_count = evs
        .iter()
        .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
        .count();
    assert!(
        update_count <= 4,
        "burst of 40 MouseMoveAbs should coalesce/pace cleanly, got {update_count} updates"
    );
    assert!(matches!(
        evs.last(),
        Some(GuestInputEvent::Touch {
            kind: TouchKind::End,
            x_px,
            y_px,
            ..
        }) if (*x_px - 500.0).abs() < 1.0 && (*y_px - 120.0).abs() < 1.0
    ));
}
