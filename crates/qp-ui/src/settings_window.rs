//! 10-pane Settings window matching `02-settings-and-profiles.md`:
//! Performance, Display, Graphics, Audio, Gamepad, Preferences (live en_us/ru_ru + theme,
//! isolated ADB off by default, zero root toggle), Device Profile (versioned presets + custom + carrier),
//! Shortcuts (all 25 actions across 5 categories, click-to-capture, conflict highlighting),
//! User Data (.tar.zst backup/restore, `fallocate --dig-holes` cleanup, factory reset),
//! and About & Diagnostics (redacted `.tar.gz` bundle export).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown, Entry,
    EventControllerKey, FileDialog, FileFilter, Grid, Label, Orientation, Scale, ScrolledWindow,
    Separator, SpinButton, Stack, StringList, Switch, Window,
};
use qp_core::config::{
    diff_restart_required, max_fps_for_mode, validate_global_settings, validate_instance_settings,
    validate_resolution, DeviceProfileCatalog, DeviceProfileMode, GlobalSettings, HostLimits,
    InstanceSettings, ShortcutAction, ShortcutCategory, ShortcutConfig, DEFAULT_COUNTRY_CODE,
    DEFAULT_LOCALE_TAG, DEFAULT_TIMEZONE, MAX_DPI, MAX_HIGH_FPS, MAX_ULTRA_HIGH_FPS, MIN_DPI,
    MIN_FPS, MIN_RAM_MB, MIN_RESOLUTION,
};
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::keymap::GamepadMode;
use qp_core::models::{
    AbiMode, AstcMode, AudioProfile, CpuPreset, ExitBehavior, InstanceId, NativeBridgeMode,
    NativeGamepadMode, OrientationMode, RamPreset, RendererMode, ThemeKind,
};
use qp_guest::hardware::{build_host_summary, set_pointer_location, set_show_taps};
use qp_input::eco::{MAX_ECO_FPS, MIN_ECO_FPS};
use qp_input::gamepad::GamepadConfig;
use qp_input::qkey::gdk_event_to_canonical;
use qp_qemu::provision::{
    backup_userdata_tar_zst, compact_sparse_disk, create_sparse_userdata,
    restore_userdata_tar_zst, DEFAULT_USERDATA_SIZE_GB,
};
use tracing::{debug, warn};

use crate::assets::icon_image;
use crate::dialogs::{
    detect_host_limits, format_bytes, is_dir_writable, make_modal_window, show_confirm_dialog,
    spawn_export_diagnostics, with_guard,
};
use crate::state::{AppState, AppStateInner, UiEvent};

const LANDSCAPE_PRESETS: [(u32, u32); 8] = [
    (960, 540),
    (1280, 720),
    (1280, 960),
    (1440, 1080),
    (1600, 900),
    (1920, 1080),
    (1920, 1440),
    (2560, 1440),
];
const PORTRAIT_PRESETS: [(u32, u32); 5] = [
    (540, 960),
    (720, 1280),
    (900, 1600),
    (1080, 1920),
    (1440, 2560),
];

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a.max(1)
}

fn format_aspect_ratio(w: u32, h: u32) -> String {
    if w == 0 || h == 0 {
        return "—".to_string();
    }
    let g = gcd_u32(w, h);
    let rw = w / g;
    let rh = h / g;
    format!("{rw}:{rh}")
}

fn format_preset_label(w: u32, h: u32) -> String {
    let ratio = format_aspect_ratio(w, h);
    if ratio == "4:3" || ratio == "3:4" {
        format!("{w} × {h} ({ratio})")
    } else {
        format!("{w} × {h}")
    }
}

#[derive(Clone, PartialEq)]
struct SettingsSnapshot {
    global: GlobalSettings,
    inst: InstanceSettings,
    shortcuts: ShortcutConfig,
}

pub fn show(parent: &ApplicationWindow, state: AppState) {
    let target_id = state.lock().active_instance_id.clone();
    show_for_instance(parent, state, target_id, 0);
}

pub fn show_for_instance(
    parent: &impl IsA<Window>,
    state: AppState,
    target_id: InstanceId,
    initial_tab: usize,
) {
    let (locale, orig, host_caps, selected_gpu, paths, controllers, macro_shortcuts) = {
        let st = state.lock();
        let inst = st
            .instances
            .get(&target_id)
            .cloned()
            .unwrap_or_else(|| st.active_instance().clone());
        let pads = st
            .running
            .get(&target_id)
            .and_then(|r| r.input_handle.as_ref())
            .map(|h| h.connected_gamepads())
            .unwrap_or_default();
        let m_sc: Vec<(String, String)> = st
            .macro_library
            .scripts()
            .iter()
            .filter_map(|m| {
                m.shortcut_key
                    .as_ref()
                    .filter(|k| !k.is_empty())
                    .map(|k| (m.name.clone(), format!("Ctrl + Alt + {k}")))
            })
            .collect();
        (
            st.locale(),
            SettingsSnapshot {
                global: st.global.clone(),
                inst,
                shortcuts: st.shortcuts.clone(),
            },
            st.host_caps.clone(),
            st.selected_gpu.clone(),
            st.paths.clone(),
            pads,
            m_sc,
        )
    };

    let limits = detect_host_limits();
    let orig_ref = Rc::new(RefCell::new(orig.clone()));
    let draft_ref = Rc::new(RefCell::new(orig));
    let guard = Rc::new(Cell::new(false));
    let allow_close = Rc::new(Cell::new(false));
    let res_valid = Rc::new(Cell::new(true));
    let spin_inputs: Rc<RefCell<Vec<SpinButton>>> = Rc::new(RefCell::new(Vec::new()));

    let win = make_modal_window(parent, tr(locale, "settings.title"), 820, 660, true);
    let outer = GtkBox::new(Orientation::Vertical, 0);

    let main_row = GtkBox::new(Orientation::Horizontal, 0);
    main_row.set_vexpand(true);

    // Left navigation rail (`180 px`, `#121421` via `.qp-settings-rail`).
    let rail = GtkBox::new(Orientation::Vertical, 2);
    rail.add_css_class("qp-settings-rail");
    rail.set_size_request(186, -1);

    let stack = Stack::new();
    stack.set_hexpand(true);
    stack.set_vexpand(true);

    let tab_defs: [(&str, &str); 10] = [
        ("perf", tr(locale, "settings.tab_engine")),
        ("display", tr(locale, "settings.tab_display")),
        ("graphics", tr(locale, "wizard.step_gpu")),
        ("audio", tr(locale, "audio.title")),
        ("gamepad", tr(locale, "gamepad.tab_pad")),
        ("prefs", tr(locale, "settings.tab_preferences")),
        ("device", tr(locale, "settings.tab_device_profile")),
        ("shortcuts", tr(locale, "settings.tab_shortcuts")),
        ("userdata", tr(locale, "settings.tab_user_data")),
        ("about", tr(locale, "settings.tab_about")),
    ];

    let mut rail_buttons = Vec::new();
    for (idx, (_id, label)) in tab_defs.iter().enumerate() {
        let btn = Button::with_label(label);
        btn.add_css_class("qp-settings-tab");
        if idx == initial_tab.min(tab_defs.len() - 1) {
            btn.add_css_class("qp-settings-tab-active");
        }
        let lbl_child = btn.child().and_then(|w| w.downcast::<Label>().ok());
        if let Some(l) = lbl_child {
            l.set_halign(Align::Start);
        }
        rail.append(&btn);
        rail_buttons.push(btn);
    }

    // Bottom Save / Apply-hint footer.
    let footer = GtkBox::new(Orientation::Horizontal, 12);
    footer.add_css_class("qp-settings-footer");
    footer.append(&icon_image("info", 16));
    let footer_hint = Label::new(Some(tr(locale, "settings.apply_auto_hint")));
    footer_hint.add_css_class("qp-muted");
    footer_hint.set_hexpand(true);
    footer_hint.set_halign(Align::Start);
    let cancel_btn = Button::with_label(tr(locale, "common.close"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let save_btn = Button::with_label(tr(locale, "common.save"));
    save_btn.add_css_class("qp-btn-primary");
    save_btn.set_sensitive(false);
    footer.append(&footer_hint);
    footer.append(&cancel_btn);
    footer.append(&save_btn);

    let mark_dirty: Rc<dyn Fn()> = {
        let orig_ref = Rc::clone(&orig_ref);
        let draft_ref = Rc::clone(&draft_ref);
        let save_btn = save_btn.clone();
        let footer_hint = footer_hint.clone();
        let res_valid = Rc::clone(&res_valid);
        Rc::new(move || {
            let o = orig_ref.borrow();
            let d = draft_ref.borrow();
            let dirty = *o != *d;
            let needs_restart = diff_restart_required(&o.inst, &d.inst);
            save_btn.set_sensitive(dirty && res_valid.get());
            footer_hint.set_text(tr(
                locale,
                if needs_restart {
                    "settings.apply_restart_hint"
                } else {
                    "settings.apply_auto_hint"
                },
            ));
        })
    };

    // Helper for wrapping each tab page in a clean scrollable padded container.
    let make_page = || {
        let sc = ScrolledWindow::new();
        sc.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        let inner = GtkBox::new(Orientation::Vertical, 14);
        inner.set_margin_start(28);
        inner.set_margin_end(24);
        inner.set_margin_top(22);
        inner.set_margin_bottom(20);
        sc.set_child(Some(&inner));
        (sc, inner)
    };

    // --- TAB 1: Performance ---
    let (p_perf, perf_box) = make_page();
    build_performance_tab(
        &perf_box,
        locale,
        &limits,
        Rc::clone(&draft_ref),
        Rc::clone(&guard),
        Rc::clone(&spin_inputs),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_perf, Some("perf"));

    // --- TAB 2: Display ---
    let (p_disp, disp_box) = make_page();
    build_display_tab(
        &disp_box,
        locale,
        &limits,
        Rc::clone(&draft_ref),
        Rc::clone(&guard),
        Rc::clone(&res_valid),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_disp, Some("display"));

    // --- TAB 3: Graphics ---
    let (p_gfx, gfx_box) = make_page();
    build_graphics_tab(
        &gfx_box,
        locale,
        &host_caps.gpus,
        Rc::clone(&draft_ref),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_gfx, Some("graphics"));

    // --- TAB 4: Audio ---
    let (p_aud, aud_box) = make_page();
    build_audio_tab(
        &aud_box,
        locale,
        Rc::clone(&draft_ref),
        Rc::clone(&guard),
        Rc::clone(&spin_inputs),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_aud, Some("audio"));

    // --- TAB 5: Gamepad ---
    let (p_gp, gp_box) = make_page();
    build_gamepad_tab(
        &gp_box,
        locale,
        &controllers,
        Rc::clone(&draft_ref),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_gp, Some("gamepad"));

    // --- TAB 6: Preferences (live en_us/ru_ru + theme, isolated ADB, NO root toggle!) ---
    let (p_pref, pref_box) = make_page();
    let parent_for_reopen = parent.clone().upcast::<Window>();
    build_preferences_tab(
        &pref_box,
        &win,
        &parent_for_reopen,
        Arc::clone(&state),
        target_id.clone(),
        locale,
        Rc::clone(&orig_ref),
        Rc::clone(&draft_ref),
        Rc::clone(&allow_close),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_pref, Some("prefs"));

    // --- TAB 7: Device Profile (versioned presets + custom + carrier) ---
    let (p_dev, dev_box) = make_page();
    build_device_profile_tab(
        &dev_box,
        locale,
        Rc::clone(&draft_ref),
        Rc::clone(&guard),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_dev, Some("device"));

    // --- TAB 8: Shortcuts (all 25 actions across 5 categories) ---
    let (p_sc, sc_box) = make_page();
    build_shortcuts_tab(
        &sc_box,
        &win,
        locale,
        macro_shortcuts,
        Rc::clone(&draft_ref),
        Rc::clone(&mark_dirty),
    );
    stack.add_named(&p_sc, Some("shortcuts"));

    // --- TAB 9: User Data ---
    let (p_ud, ud_box) = make_page();
    build_user_data_tab(
        &ud_box,
        &win,
        Arc::clone(&state),
        target_id.clone(),
        paths.clone(),
        locale,
    );
    stack.add_named(&p_ud, Some("userdata"));

    // --- TAB 10: About & Diagnostics ---
    let (p_ab, ab_box) = make_page();
    build_about_tab(
        &ab_box,
        &win,
        Arc::clone(&state),
        target_id.clone(),
        paths,
        &host_caps,
        selected_gpu.as_ref(),
        locale,
    );
    stack.add_named(&p_ab, Some("about"));

    // Wire rail navigation buttons.
    for (idx, btn) in rail_buttons.iter().enumerate() {
        let stack_c = stack.clone();
        let all_btns = rail_buttons.clone();
        let name = tab_defs[idx].0;
        btn.connect_clicked(move |_| {
            stack_c.set_visible_child_name(name);
            for (bi, b) in all_btns.iter().enumerate() {
                if bi == idx {
                    b.add_css_class("qp-settings-tab-active");
                } else {
                    b.remove_css_class("qp-settings-tab-active");
                }
            }
        });
    }
    stack.set_visible_child_name(tab_defs[initial_tab.min(tab_defs.len() - 1)].0);

    // Commit helper shared by Save button and Close-with-unsaved prompt.
    let commit_save = {
        let state = Arc::clone(&state);
        let orig_ref = Rc::clone(&orig_ref);
        let draft_ref = Rc::clone(&draft_ref);
        let target_id = target_id.clone();
        let win_s = win.clone();
        let mark_dirty = Rc::clone(&mark_dirty);
        let spin_inputs = Rc::clone(&spin_inputs);
        Rc::new(move |close_after: bool, allow_close_flag: Rc<Cell<bool>>| {
            // Commit manually typed values in SpinButtons even when Save is clicked before blur/Enter.
            for sp in spin_inputs.borrow().iter() {
                sp.update();
            }
            let draft = draft_ref.borrow().clone();
            if let Err(errs) = validate_instance_settings(&draft.inst, &limits) {
                state.lock().toast(errs[0].to_string(), true);
                return;
            }
            if let Err(errs) = validate_global_settings(&draft.global) {
                state.lock().toast(errs[0].to_string(), true);
                return;
            }
            let prev_inst = orig_ref.borrow().inst.clone();
            let fps_changed = prev_inst.fps_cap != draft.inst.fps_cap
                || prev_inst.high_fps_enabled != draft.inst.high_fps_enabled
                || prev_inst.ultra_high_fps_enabled != draft.inst.ultra_high_fps_enabled
                || prev_inst.vsync_enabled != draft.inst.vsync_enabled;
            let needs_restart = diff_restart_required(&prev_inst, &draft.inst);
            let is_running = state.lock().running.contains_key(&target_id);

            let apply_persist = {
                let state = Arc::clone(&state);
                let orig_ref = Rc::clone(&orig_ref);
                let target_id = target_id.clone();
                let mark_dirty = Rc::clone(&mark_dirty);
                let win_p = win_s.clone();
                let allow_c = Rc::clone(&allow_close_flag);
                Rc::new(move |draft_in: SettingsSnapshot, restart_now: bool| {
                    let mut st = state.lock();
                    st.global = draft_in.global.clone();
                    st.persist_global();
                    st.shortcuts = draft_in.shortcuts.clone();
                    st.persist_shortcuts();
                    st.instances.insert(target_id.clone(), draft_in.inst.clone());
                    st.persist_instance(&draft_in.inst);
                    st.reselect_gpu();
                    st.apply_audio_profile(&target_id, draft_in.inst.audio.profile);

                    st.eco_controller
                        .set_global_target_fps(draft_in.global.eco_mode.target_fps);
                    st.eco_controller
                        .set_configured_fps(&target_id, draft_in.inst.fps_cap);

                    if target_id == st.active_instance_id {
                        let vol = draft_in.inst.audio.volume;
                        let muted = draft_in.inst.audio.muted;
                        let mute_all = draft_in.global.manager.mute_all;
                        st.apply_volume(vol, muted, mute_all);
                        if let Some(h) = st.active_input_handle() {
                            let mut gp = GamepadConfig::from_settings(
                                &st.active_scheme_file.gamepad_settings,
                            );
                            gp.enabled = draft_in.global.gamepad_detection_enabled;
                            gp.mode = match draft_in.inst.gamepad.native_mode {
                                NativeGamepadMode::ForceOn => GamepadMode::Native,
                                NativeGamepadMode::ForceOff | NativeGamepadMode::Auto => {
                                    GamepadMode::Mapped
                                }
                            };
                            if let Err(err) = h.set_gamepad_config(gp) {
                                debug!(?err, "failed to push gamepad config");
                            }
                        }
                        if let Some(adb) = st.active_adb() {
                            let taps = draft_in.inst.input_debug_show_taps;
                            let ptr = draft_in.inst.input_debug_pointer_location;
                            let rules_conf = format_bridge_rules_conf(
                                draft_in.inst.native_bridge,
                                &draft_in.inst.per_app_native_bridge,
                            );
                            thread::spawn(move || {
                                if let Err(err) = set_show_taps(&adb, taps) {
                                    debug!(?err, "set_show_taps skipped");
                                }
                                if let Err(err) = set_pointer_location(&adb, ptr) {
                                    debug!(?err, "set_pointer_location skipped");
                                }
                                let cmd = format!(
                                    "printf '%s' '{}' > /data/local/tmp/qp_bridge_rules.conf && chmod 644 /data/local/tmp/qp_bridge_rules.conf",
                                    rules_conf.replace('\'', "'\\''")
                                );
                                if let Err(err) = adb.shell(&["sh", "-c", &cmd]) {
                                    debug!(?err, "live qp_bridge_rules.conf sync skipped");
                                }
                            });
                        }
                    }

                    st.emit(UiEvent::RefreshInstances);
                    st.toast(tr(locale, "toast.settings_saved"), false);
                    let relaunch_for_fps = fps_changed && (restart_now || !is_running);
                    if relaunch_for_fps {
                        st.emit(UiEvent::RelaunchApp {
                            instance_id: target_id.clone(),
                            auto_start: is_running,
                        });
                    }
                    drop(st);

                    if restart_now && !relaunch_for_fps {
                        AppStateInner::restart_instance_async(
                            Arc::clone(&state),
                            target_id.clone(),
                        );
                    }

                    *orig_ref.borrow_mut() = draft_in;
                    mark_dirty();
                    if close_after || relaunch_for_fps {
                        allow_c.set(true);
                        win_p.close();
                    }
                })
            };

            if needs_restart && is_running {
                let prompt = make_modal_window(
                    &win_s,
                    tr(locale, "dialog.restart_required_title"),
                    460,
                    -1,
                    false,
                );
                let col = GtkBox::new(Orientation::Vertical, 14);
                col.set_margin_start(20);
                col.set_margin_end(20);
                col.set_margin_top(18);
                col.set_margin_bottom(18);
                let title = Label::new(Some(tr(locale, "dialog.restart_required_title")));
                title.add_css_class("qp-section-heading");
                title.set_halign(Align::Start);
                let body = Label::new(Some(tr(locale, "dialog.restart_required_body")));
                body.add_css_class("qp-muted");
                body.set_wrap(true);
                body.set_halign(Align::Start);
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.set_halign(Align::End);
                let b_discard = Button::with_label(tr(locale, "common.discard"));
                b_discard.add_css_class("qp-btn-secondary");
                let b_later = Button::with_label(tr(locale, "dialog.restart_later"));
                b_later.add_css_class("qp-btn-secondary");
                let b_now = Button::with_label(tr(locale, "dialog.restart_now"));
                b_now.add_css_class("qp-btn-primary");
                row.append(&b_discard);
                row.append(&b_later);
                row.append(&b_now);
                col.append(&title);
                col.append(&body);
                col.append(&row);
                prompt.set_child(Some(&col));

                {
                    let p = prompt.clone();
                    let d_ref = Rc::clone(&draft_ref);
                    let o_ref = Rc::clone(&orig_ref);
                    let md = Rc::clone(&mark_dirty);
                    let ac = Rc::clone(&allow_close_flag);
                    let wp = win_s.clone();
                    b_discard.connect_clicked(move |_| {
                        *d_ref.borrow_mut() = o_ref.borrow().clone();
                        md();
                        p.close();
                        if close_after {
                            ac.set(true);
                            wp.close();
                        }
                    });
                }
                {
                    let p = prompt.clone();
                    let ap = Rc::clone(&apply_persist);
                    let d_c = draft.clone();
                    b_later.connect_clicked(move |_| {
                        p.close();
                        ap(d_c.clone(), false);
                    });
                }
                {
                    let p = prompt.clone();
                    let ap = Rc::clone(&apply_persist);
                    b_now.connect_clicked(move |_| {
                        p.close();
                        ap(draft.clone(), true);
                    });
                }
                prompt.present();
            } else {
                apply_persist(draft, false);
            }
        })
    };

    {
        let cs = Rc::clone(&commit_save);
        let ac = Rc::clone(&allow_close);
        save_btn.connect_clicked(move |_| cs(false, Rc::clone(&ac)));
    }
    {
        let win_c = win.clone();
        cancel_btn.connect_clicked(move |_| win_c.close());
    }

    // Unsaved changes guard on window close.
    {
        let orig_ref = Rc::clone(&orig_ref);
        let draft_ref = Rc::clone(&draft_ref);
        let ac = Rc::clone(&allow_close);
        let cs = Rc::clone(&commit_save);
        win.connect_close_request(move |w| {
            if ac.get() || *orig_ref.borrow() == *draft_ref.borrow() {
                return glib::Propagation::Proceed;
            }
            let dlg = make_modal_window(w, tr(locale, "dialog.unsaved_title"), 440, -1, false);
            let col = GtkBox::new(Orientation::Vertical, 14);
            col.set_margin_start(20);
            col.set_margin_end(20);
            col.set_margin_top(18);
            col.set_margin_bottom(18);
            let h = Label::new(Some(tr(locale, "dialog.unsaved_title")));
            h.add_css_class("qp-section-heading");
            h.set_halign(Align::Start);
            let b = Label::new(Some(tr(locale, "dialog.unsaved_body")));
            b.add_css_class("qp-muted");
            b.set_wrap(true);
            b.set_halign(Align::Start);
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.set_halign(Align::End);
            let btn_cancel = Button::with_label(tr(locale, "common.cancel"));
            btn_cancel.add_css_class("qp-btn-secondary");
            let btn_disc = Button::with_label(tr(locale, "common.discard"));
            btn_disc.add_css_class("qp-btn-danger");
            let btn_save = Button::with_label(tr(locale, "common.save"));
            btn_save.add_css_class("qp-btn-primary");
            row.append(&btn_cancel);
            row.append(&btn_disc);
            row.append(&btn_save);
            col.append(&h);
            col.append(&b);
            col.append(&row);
            dlg.set_child(Some(&col));

            let dlg_c = dlg.clone();
            btn_cancel.connect_clicked(move |_| dlg_c.close());

            let dlg_d = dlg.clone();
            let w_d = w.clone();
            let ac_d = Rc::clone(&ac);
            btn_disc.connect_clicked(move |_| {
                dlg_d.close();
                ac_d.set(true);
                w_d.close();
            });

            let dlg_s = dlg.clone();
            let cs_s = Rc::clone(&cs);
            let ac_s = Rc::clone(&ac);
            btn_save.connect_clicked(move |_| {
                dlg_s.close();
                cs_s(true, Rc::clone(&ac_s));
            });

            dlg.present();
            glib::Propagation::Stop
        });
    }

    main_row.append(&rail);
    main_row.append(&stack);
    outer.append(&main_row);
    outer.append(&footer);
    win.set_child(Some(&outer));
    win.present();
}

fn section_label(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.add_css_class("qp-section-heading");
    l.set_halign(Align::Start);
    l
}

fn muted_label(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.add_css_class("qp-muted");
    l.set_wrap(true);
    l.set_halign(Align::Start);
    l
}

fn build_performance_tab(
    box_: &GtkBox,
    locale: Locale,
    limits: &HostLimits,
    draft: Rc<RefCell<SettingsSnapshot>>,
    guard: Rc<Cell<bool>>,
    spin_inputs: Rc<RefCell<Vec<SpinButton>>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let max_vcpu = limits.max_vcpu();
    let max_ram = limits.max_ram_mb();
    let min_ram = MIN_RAM_MB.max(1024).min(max_ram);
    let (
        cpu_preset,
        vcpu,
        ram_preset,
        ram_mb,
        fps,
        high_fps,
        ultra_high_fps,
        show_fps,
        vsync,
        hide_hv,
        eco_fps,
    ) = {
        let d = draft.borrow();
        (
            d.inst.cpu_preset,
            d.inst.vcpu_count,
            d.inst.ram_preset,
            d.inst.ram_mb,
            d.inst.fps_cap,
            d.inst.high_fps_enabled,
            d.inst.ultra_high_fps_enabled,
            d.inst.show_fps_overlay,
            d.inst.vsync_enabled,
            d.inst.hide_hypervisor,
            d.global.eco_mode.target_fps,
        )
    };

    box_.append(&section_label(tr(locale, "engine.cpu")));
    let cpu_labels = [
        tr_fmt(locale, "engine.cpu_low", &[("cores", "1")]),
        tr_fmt(
            locale,
            "engine.cpu_medium",
            &[("cores", &max_vcpu.clamp(1, 2).to_string())],
        ),
        tr_fmt(
            locale,
            "engine.cpu_high",
            &[("cores", &max_vcpu.clamp(1, 4).to_string())],
        ),
        tr(locale, "common.custom").to_string(),
    ];
    let cpu_refs: Vec<&str> = cpu_labels.iter().map(String::as_str).collect();
    let cpu_dd = DropDown::new(Some(StringList::new(&cpu_refs)), gtk4::Expression::NONE);
    cpu_dd.set_selected(match cpu_preset {
        CpuPreset::Low => 0,
        CpuPreset::Medium => 1,
        CpuPreset::High => 2,
        CpuPreset::Custom => 3,
    });
    let cpu_scale = Scale::with_range(Orientation::Horizontal, 1.0, max_vcpu.max(2) as f64, 1.0);
    cpu_scale.set_value(vcpu.clamp(1, max_vcpu) as f64);
    cpu_scale.set_draw_value(false);
    cpu_scale.set_hexpand(true);
    let cpu_spin = SpinButton::with_range(1.0, max_vcpu.max(1) as f64, 1.0);
    cpu_spin.set_numeric(true);
    cpu_spin.set_value(vcpu.clamp(1, max_vcpu) as f64);
    cpu_spin.set_width_chars(3);
    cpu_spin.add_css_class("qp-tabular");
    if max_vcpu <= 1 {
        cpu_scale.set_sensitive(false);
        cpu_spin.set_sensitive(false);
    }
    spin_inputs.borrow_mut().push(cpu_spin.clone());
    let cpu_row = GtkBox::new(Orientation::Horizontal, 12);
    cpu_row.append(&cpu_dd);
    cpu_row.append(&cpu_scale);
    cpu_row.append(&cpu_spin);
    box_.append(&cpu_row);

    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let cs = cpu_scale.clone();
        let sp = cpu_spin.clone();
        let md = Rc::clone(&mark_dirty);
        cpu_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            let preset = match dd.selected() {
                0 => CpuPreset::Low,
                1 => CpuPreset::Medium,
                2 => CpuPreset::High,
                _ => CpuPreset::Custom,
            };
            let cores = preset.resolve_cores(max_vcpu, cs.value().round() as u32);
            with_guard(&g, || {
                cs.set_value(cores as f64);
                sp.set_value(cores as f64);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.cpu_preset = preset;
                d.inst.vcpu_count = cores;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = cpu_dd.clone();
        let sp = cpu_spin.clone();
        let md = Rc::clone(&mark_dirty);
        cpu_scale.connect_value_changed(move |sc| {
            if g.get() {
                return;
            }
            let cores = (sc.value().round() as u32).clamp(1, max_vcpu);
            with_guard(&g, || {
                sp.set_value(cores as f64);
                dd.set_selected(3);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.cpu_preset = CpuPreset::Custom;
                d.inst.vcpu_count = cores;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = cpu_dd.clone();
        let cs = cpu_scale.clone();
        let md = Rc::clone(&mark_dirty);
        cpu_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            let cores = (sp.value().round() as u32).clamp(1, max_vcpu);
            with_guard(&g, || {
                cs.set_value(cores as f64);
                dd.set_selected(3);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.cpu_preset = CpuPreset::Custom;
                d.inst.vcpu_count = cores;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = cpu_dd;
        let cs = cpu_scale;
        let md = Rc::clone(&mark_dirty);
        cpu_spin.connect_changed(move |sp| {
            if g.get() {
                return;
            }
            if let Ok(val) = sp.text().trim().parse::<u32>() {
                if (1..=max_vcpu).contains(&val) {
                    with_guard(&g, || {
                        cs.set_value(val as f64);
                        dd.set_selected(3);
                    });
                    let mut d = d_c.borrow_mut();
                    d.inst.cpu_preset = CpuPreset::Custom;
                    d.inst.vcpu_count = val;
                    drop(d);
                    md();
                }
            }
        });
    }

    box_.append(&section_label(tr(locale, "engine.ram")));
    let ram_labels = [
        tr_fmt(locale, "engine.ram_low", &[("mb", &max_ram.min(1024).to_string())]),
        tr_fmt(locale, "engine.ram_medium", &[("mb", &max_ram.min(2048).to_string())]),
        tr_fmt(
            locale,
            "engine.ram_high",
            &[("mb", &RamPreset::High.resolve_ram_mb(limits.total_ram_mb, limits.logical_cores, max_ram, 4096).to_string())],
        ),
        tr(locale, "common.custom").to_string(),
    ];
    let ram_refs: Vec<&str> = ram_labels.iter().map(String::as_str).collect();
    let ram_dd = DropDown::new(Some(StringList::new(&ram_refs)), gtk4::Expression::NONE);
    ram_dd.set_selected(match ram_preset {
        RamPreset::Low => 0,
        RamPreset::Medium => 1,
        RamPreset::High => 2,
        RamPreset::Custom => 3,
    });
    let mb_unit = tr(locale, "unit.mb");
    let ram_scale = Scale::with_range(Orientation::Horizontal, min_ram as f64, max_ram.max(min_ram + 1) as f64, 64.0);
    ram_scale.set_value(ram_mb.clamp(min_ram, max_ram) as f64);
    ram_scale.set_draw_value(false);
    ram_scale.set_hexpand(true);
    let ram_spin = SpinButton::with_range(min_ram as f64, max_ram.max(min_ram) as f64, 64.0);
    ram_spin.set_numeric(true);
    ram_spin.set_value(ram_mb.clamp(min_ram, max_ram) as f64);
    ram_spin.set_width_chars(5);
    ram_spin.add_css_class("qp-tabular");
    spin_inputs.borrow_mut().push(ram_spin.clone());
    let ram_unit_lbl = Label::new(Some(mb_unit));
    ram_unit_lbl.add_css_class("qp-muted");
    let ram_row = GtkBox::new(Orientation::Horizontal, 10);
    ram_row.append(&ram_dd);
    ram_row.append(&ram_scale);
    ram_row.append(&ram_spin);
    ram_row.append(&ram_unit_lbl);
    box_.append(&ram_row);
    box_.append(&muted_label(&tr_fmt(
        locale,
        "engine.ram_recommended",
        &[("mb", &qp_core::config::recommended_ram_mb(limits, true).to_string())],
    )));

    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let rs = ram_scale.clone();
        let sp = ram_spin.clone();
        let md = Rc::clone(&mark_dirty);
        let total_ram = limits.total_ram_mb;
        let cores = limits.logical_cores;
        ram_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            let preset = match dd.selected() {
                0 => RamPreset::Low,
                1 => RamPreset::Medium,
                2 => RamPreset::High,
                _ => RamPreset::Custom,
            };
            let mb = preset.resolve_ram_mb(total_ram, cores, max_ram, rs.value().round() as u32);
            with_guard(&g, || {
                rs.set_value(mb as f64);
                sp.set_value(mb as f64);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.ram_preset = preset;
                d.inst.ram_mb = mb;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = ram_dd.clone();
        let sp = ram_spin.clone();
        let md = Rc::clone(&mark_dirty);
        ram_scale.connect_value_changed(move |sc| {
            if g.get() {
                return;
            }
            let mb = (sc.value().round() as u32).clamp(min_ram, max_ram);
            with_guard(&g, || {
                sp.set_value(mb as f64);
                dd.set_selected(3);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.ram_preset = RamPreset::Custom;
                d.inst.ram_mb = mb;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = ram_dd.clone();
        let rs = ram_scale.clone();
        let md = Rc::clone(&mark_dirty);
        ram_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            let mb = (sp.value().round() as u32).clamp(min_ram, max_ram);
            with_guard(&g, || {
                rs.set_value(mb as f64);
                dd.set_selected(3);
            });
            {
                let mut d = d_c.borrow_mut();
                d.inst.ram_preset = RamPreset::Custom;
                d.inst.ram_mb = mb;
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dd = ram_dd;
        let rs = ram_scale;
        let md = Rc::clone(&mark_dirty);
        ram_spin.connect_changed(move |sp| {
            if g.get() {
                return;
            }
            if let Ok(val) = sp.text().trim().parse::<u32>() {
                if (min_ram..=max_ram).contains(&val) {
                    with_guard(&g, || {
                        rs.set_value(val as f64);
                        dd.set_selected(3);
                    });
                    let mut d = d_c.borrow_mut();
                    d.inst.ram_preset = RamPreset::Custom;
                    d.inst.ram_mb = val;
                    drop(d);
                    md();
                }
            }
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "engine.fps_title")));

    let fps_max = max_fps_for_mode(high_fps, ultra_high_fps);
    let fps_clamped = fps.clamp(MIN_FPS, fps_max);
    let fps_scale = Scale::with_range(Orientation::Horizontal, MIN_FPS as f64, fps_max as f64, 1.0);
    fps_scale.set_value(fps_clamped as f64);
    fps_scale.set_draw_value(false);
    fps_scale.set_hexpand(true);
    let fps_spin = SpinButton::with_range(MIN_FPS as f64, fps_max as f64, 1.0);
    fps_spin.set_numeric(true);
    fps_spin.set_value(fps_clamped as f64);
    fps_spin.set_width_chars(4);
    fps_spin.add_css_class("qp-tabular");
    spin_inputs.borrow_mut().push(fps_spin.clone());
    let fps_unit_lbl = Label::new(Some("FPS"));
    fps_unit_lbl.add_css_class("qp-muted");
    let fps_row = GtkBox::new(Orientation::Horizontal, 10);
    fps_row.append(&fps_scale);
    fps_row.append(&fps_spin);
    fps_row.append(&fps_unit_lbl);
    box_.append(&fps_row);
    box_.append(&muted_label(tr(locale, "engine.fps_hint_single")));

    let high_fps_cb = CheckButton::with_label(tr(locale, "engine.high_fps"));
    high_fps_cb.set_active(high_fps);
    let ultra_fps_box = GtkBox::new(Orientation::Vertical, 4);
    ultra_fps_box.set_margin_start(24);
    ultra_fps_box.set_visible(high_fps);
    let ultra_fps_cb = CheckButton::with_label(tr(locale, "engine.ultra_high_fps"));
    ultra_fps_cb.set_active(high_fps && ultra_high_fps);
    ultra_fps_box.append(&ultra_fps_cb);
    ultra_fps_box.append(&muted_label(tr(locale, "engine.ultra_high_fps_hint")));
    let show_fps_cb = CheckButton::with_label(tr(locale, "engine.show_fps"));
    show_fps_cb.set_active(show_fps);
    let vsync_cb = CheckButton::with_label(tr(locale, "engine.vsync"));
    vsync_cb.set_active(vsync);
    let hide_hv_cb = CheckButton::with_label(tr(locale, "settings.hide_hypervisor"));
    hide_hv_cb.set_active(hide_hv);
    box_.append(&high_fps_cb);
    box_.append(&ultra_fps_box);
    box_.append(&show_fps_cb);
    box_.append(&vsync_cb);
    box_.append(&muted_label(tr(locale, "engine.vsync_hint")));
    box_.append(&hide_hv_cb);
    box_.append(&muted_label(tr(locale, "settings.hide_hypervisor_desc")));

    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let sp = fps_spin.clone();
        let md = Rc::clone(&mark_dirty);
        fps_scale.connect_value_changed(move |sc| {
            if g.get() {
                return;
            }
            let v = sc.value().round() as u32;
            with_guard(&g, || sp.set_value(v as f64));
            d_c.borrow_mut().inst.fps_cap = v;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let fs = fps_scale.clone();
        let md = Rc::clone(&mark_dirty);
        fps_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            let v = sp.value().round() as u32;
            with_guard(&g, || fs.set_value(v as f64));
            d_c.borrow_mut().inst.fps_cap = v;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let fs = fps_scale.clone();
        let md = Rc::clone(&mark_dirty);
        fps_spin.connect_changed(move |sp| {
            if g.get() {
                return;
            }
            if let Ok(val) = sp.text().trim().parse::<u32>() {
                let max = {
                    let d = d_c.borrow();
                    max_fps_for_mode(d.inst.high_fps_enabled, d.inst.ultra_high_fps_enabled)
                };
                if (MIN_FPS..=max).contains(&val) {
                    with_guard(&g, || fs.set_value(val as f64));
                    d_c.borrow_mut().inst.fps_cap = val;
                    md();
                }
            }
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let fs = fps_scale.clone();
        let sp = fps_spin.clone();
        let u_box = ultra_fps_box;
        let u_cb = ultra_fps_cb.clone();
        let md = Rc::clone(&mark_dirty);
        high_fps_cb.connect_toggled(move |cb| {
            if g.get() {
                return;
            }
            let on = cb.is_active();
            let ultra = on && u_cb.is_active();
            if !on {
                with_guard(&g, || u_cb.set_active(false));
            }
            u_box.set_visible(on);
            let max = max_fps_for_mode(on, ultra);
            let cur = (fs.value().round() as u32).clamp(MIN_FPS, max);
            with_guard(&g, || {
                fs.set_range(MIN_FPS as f64, max as f64);
                sp.set_range(MIN_FPS as f64, max as f64);
                fs.set_value(cur as f64);
                sp.set_value(cur as f64);
            });
            let mut d = d_c.borrow_mut();
            d.inst.high_fps_enabled = on;
            d.inst.ultra_high_fps_enabled = ultra;
            d.inst.fps_cap = cur;
            drop(d);
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let fs = fps_scale;
        let sp = fps_spin;
        let md = Rc::clone(&mark_dirty);
        ultra_fps_cb.connect_toggled(move |cb| {
            if g.get() {
                return;
            }
            let ultra = cb.is_active();
            let max = if ultra { MAX_ULTRA_HIGH_FPS } else { MAX_HIGH_FPS };
            let cur = (fs.value().round() as u32).clamp(MIN_FPS, max);
            with_guard(&g, || {
                fs.set_range(MIN_FPS as f64, max as f64);
                sp.set_range(MIN_FPS as f64, max as f64);
                fs.set_value(cur as f64);
                sp.set_value(cur as f64);
            });
            let mut d = d_c.borrow_mut();
            d.inst.ultra_high_fps_enabled = ultra;
            d.inst.fps_cap = cur;
            drop(d);
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        show_fps_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.show_fps_overlay = cb.is_active();
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        vsync_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.vsync_enabled = cb.is_active();
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        hide_hv_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.hide_hypervisor = cb.is_active();
            md();
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    let eco_row = GtkBox::new(Orientation::Horizontal, 12);
    let eco_lbl = Label::new(Some(tr(locale, "eco.mode")));
    eco_lbl.set_hexpand(true);
    eco_lbl.set_halign(Align::Start);
    let eco_spin = SpinButton::with_range(MIN_ECO_FPS as f64, MAX_ECO_FPS as f64, 1.0);
    eco_spin.set_value(eco_fps as f64);
    eco_row.append(&eco_lbl);
    eco_row.append(&eco_spin);
    box_.append(&eco_row);
    box_.append(&muted_label(tr(locale, "eco.fps_hint")));
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        eco_spin.connect_value_changed(move |sb| {
            d_c.borrow_mut().global.eco_mode.target_fps = sb.value() as u32;
            md();
        });
    }
}

fn build_display_tab(
    box_: &GtkBox,
    locale: Locale,
    limits: &HostLimits,
    draft: Rc<RefCell<SettingsSnapshot>>,
    guard: Rc<Cell<bool>>,
    res_valid: Rc<Cell<bool>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let (ori, w, h, dpi, stretch_fs, custom_cursor) = {
        let d = draft.borrow();
        (
            d.inst.display.orientation,
            d.inst.display.width,
            d.inst.display.height,
            d.inst.display.dpi,
            d.inst.display.stretch_fullscreen,
            d.global.cursor_custom_enabled,
        )
    };

    box_.append(&section_label(tr(locale, "display.orientation")));
    let ori_items = [
        tr(locale, "display.landscape"),
        tr(locale, "display.portrait"),
        tr(locale, "display.custom"),
    ];
    let ori_dd = DropDown::new(Some(StringList::new(&ori_items)), gtk4::Expression::NONE);
    ori_dd.set_selected(match ori {
        OrientationMode::Landscape => 0,
        OrientationMode::Portrait => 1,
        OrientationMode::Custom => 2,
    });
    box_.append(&ori_dd);

    box_.append(&section_label(tr(locale, "display.resolution")));
    let preset_dd = DropDown::new(Option::<StringList>::None, gtk4::Expression::NONE);
    let custom_row = GtkBox::new(Orientation::Horizontal, 8);
    let w_entry = Entry::new();
    w_entry.add_css_class("qp-input");
    w_entry.set_width_chars(6);
    w_entry.set_text(&w.to_string());
    let h_entry = Entry::new();
    h_entry.add_css_class("qp-input");
    h_entry.set_width_chars(6);
    h_entry.set_text(&h.to_string());
    let ratio_lbl = Label::new(Some(&tr_fmt(
        locale,
        "display.aspect_ratio_tag",
        &[("ratio", &format_aspect_ratio(w, h))],
    )));
    ratio_lbl.add_css_class("qp-muted");
    ratio_lbl.add_css_class("qp-tabular");
    custom_row.append(&Label::new(Some(tr(locale, "display.width"))));
    custom_row.append(&w_entry);
    custom_row.append(&Label::new(Some(tr(locale, "display.height"))));
    custom_row.append(&h_entry);
    custom_row.append(&ratio_lbl);
    let err_lbl = Label::new(None);
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_visible(false);

    let custom_option_label = tr(locale, "display.resolution_custom");
    let fill_presets = {
        let pdd = preset_dd.clone();
        let g = Rc::clone(&guard);
        move |mode: OrientationMode, cur_w: u32, cur_h: u32| -> bool {
            let list: &[(u32, u32)] = if mode == OrientationMode::Portrait {
                &PORTRAIT_PRESETS
            } else {
                &LANDSCAPE_PRESETS
            };
            let mut labels: Vec<String> = list
                .iter()
                .map(|&(a, b)| format_preset_label(a, b))
                .collect();
            labels.push(custom_option_label.to_string());
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let matched = if mode == OrientationMode::Custom {
                None
            } else {
                list.iter().position(|&(a, b)| a == cur_w && b == cur_h)
            };
            let sel = matched.unwrap_or(list.len()) as u32;
            with_guard(&g, || {
                pdd.set_model(Some(&StringList::new(&refs)));
                pdd.set_selected(sel);
            });
            matched.is_none()
        }
    };
    let show_custom = fill_presets(ori, w, h);
    preset_dd.set_visible(true);
    custom_row.set_visible(show_custom);
    box_.append(&preset_dd);
    box_.append(&custom_row);
    box_.append(&err_lbl);
    box_.append(&muted_label(&tr_fmt(
        locale,
        "display.recommended",
        &[
            ("width", &limits.primary_monitor_width.to_string()),
            ("height", &limits.primary_monitor_height.to_string()),
        ],
    )));

    let stretch_cb = CheckButton::with_label(tr(locale, "display.stretch_fullscreen"));
    stretch_cb.set_active(stretch_fs);
    box_.append(&stretch_cb);
    box_.append(&muted_label(tr(locale, "display.stretch_fullscreen_hint")));
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        stretch_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.display.stretch_fullscreen = cb.is_active();
            md();
        });
    }

    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let cr = custom_row.clone();
        let er = err_lbl.clone();
        let rv = Rc::clone(&res_valid);
        let md = Rc::clone(&mark_dirty);
        let fp = fill_presets.clone();
        let we = w_entry.clone();
        let he = h_entry.clone();
        let rl = ratio_lbl.clone();
        ori_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            let mode = match dd.selected() {
                1 => OrientationMode::Portrait,
                2 => OrientationMode::Custom,
                _ => OrientationMode::Landscape,
            };
            let (cw, ch) = {
                let mut d = d_c.borrow_mut();
                let disp = &mut d.inst.display;
                disp.orientation = mode;
                let needs_swap = (mode == OrientationMode::Portrait && disp.width > disp.height)
                    || (mode == OrientationMode::Landscape && disp.height > disp.width);
                if needs_swap {
                    std::mem::swap(&mut disp.width, &mut disp.height);
                }
                (disp.width, disp.height)
            };
            with_guard(&g, || {
                we.set_text(&cw.to_string());
                he.set_text(&ch.to_string());
            });
            rl.set_text(&tr_fmt(
                locale,
                "display.aspect_ratio_tag",
                &[("ratio", &format_aspect_ratio(cw, ch))],
            ));
            let is_custom = fp(mode, cw, ch);
            cr.set_visible(is_custom);
            if mode != OrientationMode::Custom {
                rv.set(true);
                er.set_visible(false);
            }
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let we = w_entry.clone();
        let he = h_entry.clone();
        let rl = ratio_lbl.clone();
        let cr = custom_row.clone();
        let er = err_lbl.clone();
        let rv = Rc::clone(&res_valid);
        let odd = ori_dd.clone();
        let md = Rc::clone(&mark_dirty);
        preset_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            let cur_mode = d_c.borrow().inst.display.orientation;
            let list: &[(u32, u32)] = if cur_mode == OrientationMode::Portrait {
                &PORTRAIT_PRESETS
            } else {
                &LANDSCAPE_PRESETS
            };
            if let Some(&(pw, ph)) = list.get(dd.selected() as usize) {
                let next_mode = if cur_mode == OrientationMode::Portrait {
                    OrientationMode::Portrait
                } else {
                    OrientationMode::Landscape
                };
                {
                    let mut d = d_c.borrow_mut();
                    d.inst.display.orientation = next_mode;
                    d.inst.display.width = pw;
                    d.inst.display.height = ph;
                }
                with_guard(&g, || {
                    odd.set_selected(if next_mode == OrientationMode::Portrait {
                        1
                    } else {
                        0
                    });
                    we.set_text(&pw.to_string());
                    he.set_text(&ph.to_string());
                });
                rl.set_text(&tr_fmt(
                    locale,
                    "display.aspect_ratio_tag",
                    &[("ratio", &format_aspect_ratio(pw, ph))],
                ));
                cr.set_visible(false);
                er.set_visible(false);
                we.remove_css_class("qp-input-error");
                he.remove_css_class("qp-input-error");
                rv.set(true);
                md();
            } else {
                d_c.borrow_mut().inst.display.orientation = OrientationMode::Custom;
                with_guard(&g, || odd.set_selected(2));
                cr.set_visible(true);
                md();
            }
        });
    }

    let validate_custom = {
        let we = w_entry.clone();
        let he = h_entry.clone();
        let rl = ratio_lbl;
        let er = err_lbl;
        let rv = Rc::clone(&res_valid);
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let md = Rc::clone(&mark_dirty);
        let lim = *limits;
        Rc::new(move || {
            if g.get() {
                return;
            }
            let pw = we.text().trim().parse::<u32>();
            let ph = he.text().trim().parse::<u32>();
            match (pw, ph) {
                (Ok(w_v), Ok(h_v)) if validate_resolution(w_v, h_v, &lim).is_ok() => {
                    we.remove_css_class("qp-input-error");
                    he.remove_css_class("qp-input-error");
                    er.set_visible(false);
                    rv.set(true);
                    rl.set_text(&tr_fmt(
                        locale,
                        "display.aspect_ratio_tag",
                        &[("ratio", &format_aspect_ratio(w_v, h_v))],
                    ));
                    let mut d = d_c.borrow_mut();
                    d.inst.display.width = w_v;
                    d.inst.display.height = h_v;
                    drop(d);
                }
                _ => {
                    we.add_css_class("qp-input-error");
                    he.add_css_class("qp-input-error");
                    er.set_text(&tr_fmt(
                        locale,
                        "display.range_error",
                        &[
                            ("label", tr(locale, "display.resolution")),
                            ("min", &MIN_RESOLUTION.to_string()),
                            ("max", &lim.max_resolution_width().to_string()),
                        ],
                    ));
                    er.set_visible(true);
                    rv.set(false);
                }
            }
            md();
        })
    };
    for e in [&w_entry, &h_entry] {
        let vc = Rc::clone(&validate_custom);
        e.connect_changed(move |_| vc());
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "display.dpi")));
    let d_160 = CheckButton::with_label("160 DPI");
    let d_240 = CheckButton::with_label("240 DPI");
    d_240.set_group(Some(&d_160));
    let d_320 = CheckButton::with_label("320 DPI");
    d_320.set_group(Some(&d_160));
    let d_custom = CheckButton::with_label(tr(locale, "display.dpi_custom"));
    d_custom.set_group(Some(&d_160));
    let dpi_spin = SpinButton::with_range(MIN_DPI as f64, MAX_DPI as f64, 5.0);
    dpi_spin.set_value(dpi.clamp(MIN_DPI, MAX_DPI) as f64);
    dpi_spin.set_width_chars(4);
    match dpi {
        160 => d_160.set_active(true),
        240 => d_240.set_active(true),
        320 => d_320.set_active(true),
        _ => d_custom.set_active(true),
    }
    let dpi_row = GtkBox::new(Orientation::Horizontal, 14);
    dpi_row.append(&d_160);
    dpi_row.append(&d_240);
    dpi_row.append(&d_320);
    dpi_row.append(&d_custom);
    dpi_row.append(&dpi_spin);
    box_.append(&dpi_row);
    for (cb, val) in [(&d_160, 160u32), (&d_240, 240), (&d_320, 320)] {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let sp = dpi_spin.clone();
        let md = Rc::clone(&mark_dirty);
        cb.connect_toggled(move |c| {
            if g.get() || !c.is_active() {
                return;
            }
            with_guard(&g, || sp.set_value(val as f64));
            d_c.borrow_mut().inst.display.dpi = val;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let dc = d_custom.clone();
        let d160 = d_160.clone();
        let d240 = d_240.clone();
        let d320 = d_320.clone();
        let md = Rc::clone(&mark_dirty);
        dpi_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            let val = (sp.value().round() as u32).clamp(MIN_DPI, MAX_DPI);
            with_guard(&g, || match val {
                160 => d160.set_active(true),
                240 => d240.set_active(true),
                320 => d320.set_active(true),
                _ => dc.set_active(true),
            });
            d_c.borrow_mut().inst.display.dpi = val;
            md();
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "app_settings.cursor_style")));
    let cur_sys = CheckButton::with_label(tr(locale, "app_settings.cursor_normal"));
    let cur_custom = CheckButton::with_label(tr(locale, "app_settings.cursor_custom"));
    cur_custom.set_group(Some(&cur_sys));
    if custom_cursor {
        cur_custom.set_active(true);
    } else {
        cur_sys.set_active(true);
    }
    let cur_row = GtkBox::new(Orientation::Horizontal, 16);
    cur_row.append(&cur_sys);
    cur_row.append(&cur_custom);
    box_.append(&cur_row);
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        cur_custom.connect_toggled(move |cb| {
            d_c.borrow_mut().global.cursor_custom_enabled = cb.is_active();
            md();
        });
    }
}

pub(crate) fn abi_options(locale: Locale, a17: bool) -> StringList {
    let abi_items = [
        tr(locale, "graphics.abi_auto64"),
        tr(locale, "graphics.abi_arm64"),
        tr(locale, "graphics.abi_auto"),
        tr(locale, "graphics.abi_arm"),
        tr(locale, "common.custom"),
    ];
    StringList::new(if a17 { &abi_items[..2] } else { &abi_items })
}

fn build_graphics_tab(
    box_: &GtkBox,
    locale: Locale,
    gpus: &[qp_core::models::GpuInfo],
    draft: Rc<RefCell<SettingsSnapshot>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let a17 = draft.borrow().inst.android_api_level == 37;
    let (renderer, astc, astc_hw, abi, bridge, prefer_dgpu) = {
        let d = draft.borrow();
        (
            d.inst.graphics.renderer_api,
            d.inst.graphics.astc_mode,
            d.inst.graphics.astc_hw_supported,
            d.inst.abi_mode,
            d.inst.native_bridge,
            d.inst.graphics.prefer_dedicated_gpu,
        )
    };

    box_.append(&section_label(tr(locale, "graphics.renderer")));
    let ren_items = [
        tr(locale, "graphics.renderer_virgl"),
        tr(locale, "graphics.renderer_venus"),
        tr(locale, "graphics.renderer_rutabaga"),
        tr(locale, "graphics.renderer_software"),
    ];
    let ren_dd = DropDown::new(Some(StringList::new(&ren_items)), gtk4::Expression::NONE);
    ren_dd.set_selected(match renderer {
        RendererMode::VirGl => 0,
        RendererMode::MesaVenus => 1,
        RendererMode::RutabagaVulkan => 2,
        RendererMode::Software => 3,
    });
    box_.append(&ren_dd);
    if a17 {
        box_.append(&muted_label(tr(locale, "graphics.venus_hint")));
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        ren_dd.connect_selected_notify(move |dd| {
            let mode = match dd.selected() {
                1 => RendererMode::MesaVenus,
                2 => RendererMode::RutabagaVulkan,
                3 => RendererMode::Software,
                _ => RendererMode::VirGl,
            };
            d_c.borrow_mut().inst.graphics.renderer_api = mode;
            md();
        });
    }

    let has_discrete = gpus.iter().any(|g| g.is_discrete);
    let dgpu_cb = CheckButton::with_label(tr(locale, "graphics.prefer_dgpu"));
    dgpu_cb.set_active(prefer_dgpu);
    dgpu_cb.set_sensitive(has_discrete);
    box_.append(&dgpu_cb);
    let format_gpu_label = |prefer: bool| {
        qp_qemu::gpu::select_gpu(gpus, prefer)
            .map(|g| format!("{}: {}", tr(locale, "about.gpu_active"), g.name))
            .unwrap_or_else(|| tr(locale, "graphics.dgpu_unavailable").to_string())
    };
    let gpu_lbl = muted_label(&format_gpu_label(prefer_dgpu));
    box_.append(&gpu_lbl);
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        let gpus_owned = gpus.to_vec();
        let gpu_lbl_c = gpu_lbl.clone();
        dgpu_cb.connect_toggled(move |cb| {
            let on = cb.is_active();
            d_c.borrow_mut().inst.graphics.prefer_dedicated_gpu = on;
            let text = qp_qemu::gpu::select_gpu(&gpus_owned, on)
                .map(|g| format!("{}: {}", tr(locale, "about.gpu_active"), g.name))
                .unwrap_or_else(|| tr(locale, "graphics.dgpu_unavailable").to_string());
            gpu_lbl_c.set_text(&text);
            md();
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "graphics.astc_title")));
    let a_off = CheckButton::with_label(tr(locale, "graphics.astc_disabled"));
    let a_sw = CheckButton::with_label(tr(locale, "graphics.astc_software"));
    a_sw.set_group(Some(&a_off));
    let a_hw = CheckButton::with_label(tr(locale, "graphics.astc_hardware"));
    a_hw.set_group(Some(&a_off));
    a_hw.set_sensitive(astc_hw);
    let a_cache = CheckButton::with_label(tr(locale, "graphics.astc_cache"));
    a_cache.set_margin_start(24);
    match astc {
        AstcMode::Disabled => {
            a_off.set_active(true);
            a_cache.set_sensitive(false);
        }
        AstcMode::Software => {
            a_sw.set_active(true);
            a_cache.set_active(false);
        }
        AstcMode::SoftwareCache => {
            a_sw.set_active(true);
            a_cache.set_active(true);
        }
        AstcMode::Hardware => {
            a_hw.set_active(true);
            a_cache.set_sensitive(false);
        }
    }
    box_.append(&a_off);
    box_.append(&a_sw);
    box_.append(&a_cache);
    box_.append(&a_hw);
    box_.append(&muted_label(tr(locale, "graphics.astc_warn")));

    let sync_astc = {
        let d_c = Rc::clone(&draft);
        let a_sw = a_sw.clone();
        let a_hw = a_hw.clone();
        let a_cache = a_cache.clone();
        let md = Rc::clone(&mark_dirty);
        Rc::new(move || {
            let sw = a_sw.is_active();
            a_cache.set_sensitive(sw);
            let mode = if a_hw.is_active() {
                AstcMode::Hardware
            } else if sw && a_cache.is_active() {
                AstcMode::SoftwareCache
            } else if sw {
                AstcMode::Software
            } else {
                AstcMode::Disabled
            };
            d_c.borrow_mut().inst.graphics.astc_mode = mode;
            md();
        })
    };
    for cb in [&a_off, &a_sw, &a_hw, &a_cache] {
        let sa = Rc::clone(&sync_astc);
        cb.connect_toggled(move |_| sa());
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "graphics.abi_title")));
    let abi_dd = DropDown::new(Some(abi_options(locale, a17)), gtk4::Expression::NONE);
    abi_dd.set_selected(match abi {
        AbiMode::Auto64 => 0,
        _ if a17 && abi != AbiMode::Arm64 => 0,
        AbiMode::Arm64 => 1,
        AbiMode::Auto => 2,
        AbiMode::Arm => 3,
        AbiMode::Custom => 4,
    });
    box_.append(&abi_dd);
    box_.append(&muted_label(tr(
        locale,
        if a17 {
            "android.arm64"
        } else {
            "graphics.abi_warn"
        },
    )));
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        abi_dd.connect_selected_notify(move |dd| {
            let mode = match dd.selected() {
                1 => AbiMode::Arm64,
                2 => AbiMode::Auto,
                3 => AbiMode::Arm,
                4 => AbiMode::Custom,
                _ => AbiMode::Auto64,
            };
            d_c.borrow_mut().inst.abi_mode = mode;
            md();
        });
    }

    box_.append(&section_label(tr(locale, "graphics.native_bridge")));
    let bridge_items = [
        tr(locale, "graphics.native_bridge_teto"),
        tr(locale, "graphics.native_bridge_ndk"),
    ];
    let bridge_dd = DropDown::new(Some(StringList::new(&bridge_items)), gtk4::Expression::NONE);
    bridge_dd.set_selected(match bridge {
        NativeBridgeMode::Teto => 0,
        NativeBridgeMode::NdkTranslation => 1,
    });
    box_.append(&bridge_dd);
    box_.append(&muted_label(tr(
        locale,
        if a17 {
            "graphics.native_bridge_a17"
        } else {
            "graphics.native_bridge_hint"
        },
    )));
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        bridge_dd.connect_selected_notify(move |dd| {
            let mode = match dd.selected() {
                1 => NativeBridgeMode::NdkTranslation,
                _ => NativeBridgeMode::Teto,
            };
            d_c.borrow_mut().inst.native_bridge = mode;
            md();
        });
    }

    box_.append(&section_label(tr(locale, "graphics.native_bridge_rules")));
    let rules_list = GtkBox::new(Orientation::Vertical, 6);
    box_.append(&rules_list);

    type RebuildRulesSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
    let rebuild_rules: RebuildRulesSlot = Rc::new(RefCell::new(None));
    let rebuild_fn: Rc<dyn Fn()> = {
        let rules_list = rules_list.clone();
        let draft = Rc::clone(&draft);
        let mark_dirty = Rc::clone(&mark_dirty);
        let rebuild_slot = Rc::clone(&rebuild_rules);
        Rc::new(move || {
            while let Some(child) = rules_list.first_child() {
                rules_list.remove(&child);
            }
            let entries: Vec<(String, NativeBridgeMode)> = draft
                .borrow()
                .inst
                .per_app_native_bridge
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            for (pkg, mode) in entries {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                let pkg_lbl = Label::new(Some(&pkg));
                pkg_lbl.set_hexpand(true);
                pkg_lbl.set_halign(Align::Start);
                pkg_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                pkg_lbl.set_selectable(true);

                let mode_dd = DropDown::new(
                    Some(StringList::new(&["Teto (ARM64)", "NDK Translation"])),
                    gtk4::Expression::NONE,
                );
                mode_dd.set_selected(match mode {
                    NativeBridgeMode::Teto => 0,
                    NativeBridgeMode::NdkTranslation => 1,
                });
                {
                    let d_c = Rc::clone(&draft);
                    let md = Rc::clone(&mark_dirty);
                    let pkg_c = pkg.clone();
                    mode_dd.connect_selected_notify(move |dd| {
                        let next_mode = match dd.selected() {
                            1 => NativeBridgeMode::NdkTranslation,
                            _ => NativeBridgeMode::Teto,
                        };
                        d_c.borrow_mut()
                            .inst
                            .per_app_native_bridge
                            .insert(pkg_c.clone(), next_mode);
                        md();
                    });
                }

                let del_btn = Button::with_label("×");
                del_btn.add_css_class("qp-btn-secondary");
                del_btn.set_tooltip_text(Some(tr(locale, "graphics.native_bridge_remove_rule")));
                {
                    let d_c = Rc::clone(&draft);
                    let md = Rc::clone(&mark_dirty);
                    let pkg_c = pkg.clone();
                    let rb = Rc::clone(&rebuild_slot);
                    del_btn.connect_clicked(move |_| {
                        d_c.borrow_mut().inst.per_app_native_bridge.remove(&pkg_c);
                        md();
                        if let Some(ref f) = *rb.borrow() {
                            f();
                        }
                    });
                }

                row.append(&pkg_lbl);
                row.append(&mode_dd);
                row.append(&del_btn);
                rules_list.append(&row);
            }
        })
    };
    *rebuild_rules.borrow_mut() = Some(Rc::clone(&rebuild_fn));
    rebuild_fn();

    let add_row = GtkBox::new(Orientation::Horizontal, 8);
    let pkg_entry = Entry::new();
    pkg_entry.set_hexpand(true);
    pkg_entry.set_placeholder_text(Some(tr(locale, "graphics.native_bridge_pkg_placeholder")));
    let add_dd = DropDown::new(
        Some(StringList::new(&["Teto (ARM64)", "NDK Translation"])),
        gtk4::Expression::NONE,
    );
    add_dd.set_selected(1);
    let add_btn = Button::with_label(tr(locale, "graphics.native_bridge_add_rule"));
    add_btn.add_css_class("qp-btn-secondary");
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        let rb = Rc::clone(&rebuild_rules);
        let entry_c = pkg_entry.clone();
        let dd_c = add_dd.clone();
        add_btn.connect_clicked(move |_| {
            let clean_pkg: String = entry_c
                .text()
                .trim()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if clean_pkg.is_empty() || clean_pkg == "default64" {
                return;
            }
            let mode = match dd_c.selected() {
                1 => NativeBridgeMode::NdkTranslation,
                _ => NativeBridgeMode::Teto,
            };
            d_c.borrow_mut()
                .inst
                .per_app_native_bridge
                .insert(clean_pkg, mode);
            entry_c.set_text("");
            md();
            if let Some(ref f) = *rb.borrow() {
                f();
            }
        });
    }
    add_row.append(&pkg_entry);
    add_row.append(&add_dd);
    add_row.append(&add_btn);
    box_.append(&add_row);
}

fn format_bridge_rules_conf(
    default_mode: NativeBridgeMode,
    per_app: &std::collections::BTreeMap<String, NativeBridgeMode>,
) -> String {
    let mode_str = |m: NativeBridgeMode| match m {
        NativeBridgeMode::Teto => "teto",
        NativeBridgeMode::NdkTranslation => "ndk",
    };
    let mut out = format!("default64={}\n", mode_str(default_mode));
    for (pkg, mode) in per_app {
        let clean: String = pkg
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .collect();
        if !clean.is_empty() && clean != "default64" {
            out.push_str(&format!("{clean}={}\n", mode_str(*mode)));
        }
    }
    out
}

fn build_audio_tab(
    box_: &GtkBox,
    locale: Locale,
    draft: Rc<RefCell<SettingsSnapshot>>,
    guard: Rc<Cell<bool>>,
    spin_inputs: Rc<RefCell<Vec<SpinButton>>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let (vol, muted, mute_all, profile) = {
        let d = draft.borrow();
        (
            d.inst.audio.volume,
            d.inst.audio.muted,
            d.global.manager.mute_all,
            d.inst.audio.profile,
        )
    };
    box_.append(&section_label(tr(locale, "audio.title")));
    let vol_scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
    vol_scale.set_value(vol as f64);
    vol_scale.set_draw_value(false);
    vol_scale.set_hexpand(true);
    let vol_spin = SpinButton::with_range(0.0, 100.0, 1.0);
    vol_spin.set_numeric(true);
    vol_spin.set_value(vol as f64);
    vol_spin.set_width_chars(3);
    vol_spin.add_css_class("qp-tabular");
    spin_inputs.borrow_mut().push(vol_spin.clone());
    let vol_unit_lbl = Label::new(Some("%"));
    vol_unit_lbl.add_css_class("qp-muted");
    let vol_row = GtkBox::new(Orientation::Horizontal, 10);
    vol_row.append(&vol_scale);
    vol_row.append(&vol_spin);
    vol_row.append(&vol_unit_lbl);
    box_.append(&vol_row);

    let mute_cb = CheckButton::with_label(tr(locale, "tool.volume_mute"));
    mute_cb.set_active(muted);
    let mute_all_cb = CheckButton::with_label(tr(locale, "popover.mute_all"));
    mute_all_cb.set_active(mute_all);
    box_.append(&mute_cb);
    box_.append(&mute_all_cb);

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "audio.profile_title")));
    let profile_labels: Vec<&str> = AudioProfile::ALL
        .iter()
        .map(|p| tr(locale, p.label_key()))
        .collect();
    let profile_dd = DropDown::new(Some(StringList::new(&profile_labels)), gtk4::Expression::NONE);
    let initial_idx = AudioProfile::ALL
        .iter()
        .position(|p| *p == profile)
        .unwrap_or(0);
    profile_dd.set_selected(initial_idx as u32);
    let profile_desc_lbl = muted_label(tr(locale, profile.desc_key()));
    box_.append(&profile_dd);
    box_.append(&profile_desc_lbl);
    box_.append(&muted_label(tr(locale, "audio.profile_live_hint")));

    let backend_card = GtkBox::new(Orientation::Vertical, 4);
    backend_card.add_css_class("qp-card");
    let out_lbl = Label::new(Some(&format!(
        "{}: PipeWire Audio",
        tr(locale, "audio.output_device")
    )));
    out_lbl.set_halign(Align::Start);
    backend_card.append(&out_lbl);
    box_.append(&backend_card);

    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let sp = vol_spin.clone();
        let md = Rc::clone(&mark_dirty);
        vol_scale.connect_value_changed(move |sc| {
            if g.get() {
                return;
            }
            let v = sc.value().round() as u8;
            with_guard(&g, || sp.set_value(v as f64));
            d_c.borrow_mut().inst.audio.volume = v;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let vs = vol_scale.clone();
        let md = Rc::clone(&mark_dirty);
        vol_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            let v = (sp.value().round() as u32).min(100) as u8;
            with_guard(&g, || vs.set_value(v as f64));
            d_c.borrow_mut().inst.audio.volume = v;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let vs = vol_scale;
        let md = Rc::clone(&mark_dirty);
        vol_spin.connect_changed(move |sp| {
            if g.get() {
                return;
            }
            if let Ok(val) = sp.text().trim().parse::<u8>() {
                if val <= 100 {
                    with_guard(&g, || vs.set_value(val as f64));
                    d_c.borrow_mut().inst.audio.volume = val;
                    md();
                }
            }
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let desc = profile_desc_lbl;
        let md = Rc::clone(&mark_dirty);
        profile_dd.connect_selected_notify(move |dd| {
            let idx = dd.selected() as usize;
            let selected = AudioProfile::ALL
                .get(idx)
                .copied()
                .unwrap_or(AudioProfile::Standard);
            desc.set_text(tr(locale, selected.desc_key()));
            d_c.borrow_mut().inst.audio.profile = selected;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        mute_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.audio.muted = cb.is_active();
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        mute_all_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().global.manager.mute_all = cb.is_active();
            md();
        });
    }
}

fn build_gamepad_tab(
    box_: &GtkBox,
    locale: Locale,
    controllers: &[(u8, String)],
    draft: Rc<RefCell<SettingsSnapshot>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let (detect, vib, warn_del, native_mode) = {
        let d = draft.borrow();
        (
            d.global.gamepad_detection_enabled,
            d.global.gamepad_vibration_enabled,
            d.inst.dialogs.warn_delete_scheme,
            d.inst.gamepad.native_mode,
        )
    };
    box_.append(&section_label(tr(locale, "gamepad.section_title")));
    let det_cb = CheckButton::with_label(tr(locale, "gamepad.enable_detection"));
    det_cb.set_active(detect);
    box_.append(&det_cb);

    let mode_box = GtkBox::new(Orientation::Vertical, 6);
    mode_box.set_sensitive(detect);
    let r_auto = CheckButton::with_label(tr(locale, "gamepad.native_auto"));
    let r_on = CheckButton::with_label(tr(locale, "gamepad.native_force_on"));
    r_on.set_group(Some(&r_auto));
    let r_off = CheckButton::with_label(tr(locale, "gamepad.native_force_off"));
    r_off.set_group(Some(&r_auto));
    match native_mode {
        NativeGamepadMode::Auto => r_auto.set_active(true),
        NativeGamepadMode::ForceOn => r_on.set_active(true),
        NativeGamepadMode::ForceOff => r_off.set_active(true),
    }
    let rr = GtkBox::new(Orientation::Horizontal, 16);
    rr.append(&r_auto);
    rr.append(&r_on);
    rr.append(&r_off);
    mode_box.append(&Label::new(Some(tr(locale, "gamepad.native_mode"))));
    mode_box.append(&rr);

    let warn_banner = muted_label(tr(locale, "gamepad.native_warn"));
    warn_banner.add_css_class("qp-banner-warn");
    warn_banner.set_visible(native_mode == NativeGamepadMode::ForceOn);
    mode_box.append(&warn_banner);
    box_.append(&mode_box);

    let vib_cb = CheckButton::with_label(tr(locale, "gamepad.vibration"));
    vib_cb.set_active(vib);
    let warn_del_cb = CheckButton::with_label(tr(locale, "gamepad.warn_delete_scheme"));
    warn_del_cb.set_active(warn_del);
    box_.append(&vib_cb);
    box_.append(&warn_del_cb);

    let card = GtkBox::new(Orientation::Vertical, 4);
    card.add_css_class("qp-card");
    let count_lbl = Label::new(Some(&format!(
        "{}: {}",
        tr(locale, "gamepad.tab_pad"),
        controllers.len()
    )));
    count_lbl.add_css_class("qp-tabular");
    count_lbl.set_halign(Align::Start);
    card.append(&count_lbl);
    for (slot, name) in controllers {
        card.append(&muted_label(&format!("#{slot}  {name}")));
    }
    box_.append(&card);

    {
        let d_c = Rc::clone(&draft);
        let mb = mode_box.clone();
        let md = Rc::clone(&mark_dirty);
        det_cb.connect_toggled(move |cb| {
            let on = cb.is_active();
            mb.set_sensitive(on);
            d_c.borrow_mut().global.gamepad_detection_enabled = on;
            md();
        });
    }
    for (cb, mode) in [
        (&r_auto, NativeGamepadMode::Auto),
        (&r_on, NativeGamepadMode::ForceOn),
        (&r_off, NativeGamepadMode::ForceOff),
    ] {
        let d_c = Rc::clone(&draft);
        let wb = warn_banner.clone();
        let md = Rc::clone(&mark_dirty);
        cb.connect_toggled(move |c| {
            if c.is_active() {
                d_c.borrow_mut().inst.gamepad.native_mode = mode;
                wb.set_visible(mode == NativeGamepadMode::ForceOn);
                md();
            }
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        vib_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().global.gamepad_vibration_enabled = cb.is_active();
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        warn_del_cb.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.dialogs.warn_delete_scheme = cb.is_active();
            md();
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn build_preferences_tab(
    box_: &GtkBox,
    win: &Window,
    _parent_win: &Window,
    state: AppState,
    _target_id: InstanceId,
    locale: Locale,
    orig: Rc<RefCell<SettingsSnapshot>>,
    draft: Rc<RefCell<SettingsSnapshot>>,
    allow_close: Rc<Cell<bool>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let g_snap = draft.borrow().global.clone();
    let i_snap = draft.borrow().inst.clone();

    // Language (live-applies and reopens settings on Preferences tab so every string updates immediately).
    box_.append(&section_label(tr(locale, "pref.language")));
    let lang_dd = DropDown::new(
        Some(StringList::new(&[
            Locale::EnUs.native_name(),
            Locale::RuRu.native_name(),
        ])),
        gtk4::Expression::NONE,
    );
    lang_dd.set_selected(match locale {
        Locale::EnUs => 0,
        Locale::RuRu => 1,
    });
    box_.append(&lang_dd);
    {
        let st_l = Arc::clone(&state);
        let w_c = win.clone();
        let ac = Rc::clone(&allow_close);
        let o_ref = Rc::clone(&orig);
        let d_ref = Rc::clone(&draft);
        lang_dd.connect_selected_notify(move |dd| {
            let chosen = if dd.selected() == 1 {
                Locale::RuRu
            } else {
                Locale::EnUs
            };
            if chosen == locale {
                return;
            }
            let (active_id, was_running) = {
                let mut st = st_l.lock();
                st.set_locale(chosen);
                st.flush_deferred_persist();
                (st.active_instance_id.clone(), st.active_instance_running())
            };
            o_ref.borrow_mut().global.locale = chosen.bcp47().to_string();
            d_ref.borrow_mut().global.locale = chosen.bcp47().to_string();
            ac.set(true);
            w_c.close();
            st_l.lock().emit(UiEvent::RelaunchApp {
                instance_id: active_id,
                auto_start: was_running,
            });
        });
    }

    // Theme (live-applies).
    box_.append(&section_label(tr(locale, "pref.theme")));
    let theme_dd = DropDown::new(
        Some(StringList::new(&[
            tr(locale, "theme.dark"),
            tr(locale, "theme.light"),
        ])),
        gtk4::Expression::NONE,
    );
    theme_dd.set_selected(match g_snap.theme {
        ThemeKind::Dark => 0,
        ThemeKind::Light => 1,
    });
    box_.append(&theme_dd);
    {
        let st_t = Arc::clone(&state);
        let o_ref = Rc::clone(&orig);
        let d_ref = Rc::clone(&draft);
        theme_dd.connect_selected_notify(move |dd| {
            let theme = if dd.selected() == 1 {
                ThemeKind::Light
            } else {
                ThemeKind::Dark
            };
            st_t.lock().reload_theme(theme);
            o_ref.borrow_mut().global.theme = theme;
            d_ref.borrow_mut().global.theme = theme;
        });
    }

    // Exit behavior + Ask on closing + Escape exits fullscreen.
    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "pref.exit_options")));
    let exit_dd = DropDown::new(
        Some(StringList::new(&[
            tr(locale, "pref.exit_close_current"),
            tr(locale, "pref.exit_close_all"),
            tr(locale, "pref.exit_restart_current"),
        ])),
        gtk4::Expression::NONE,
    );
    exit_dd.set_selected(match g_snap.close_action {
        ExitBehavior::CloseCurrent => 0,
        ExitBehavior::CloseAll => 1,
        ExitBehavior::RestartCurrent => 2,
    });
    box_.append(&exit_dd);
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        exit_dd.connect_selected_notify(move |dd| {
            d_c.borrow_mut().global.close_action = match dd.selected() {
                1 => ExitBehavior::CloseAll,
                2 => ExitBehavior::RestartCurrent,
                _ => ExitBehavior::CloseCurrent,
            };
            md();
        });
    }

    let ask_cb = CheckButton::with_label(tr(locale, "pref.ask_on_close"));
    ask_cb.set_active(g_snap.confirm_on_close);
    let esc_cb = CheckButton::with_label(tr(locale, "fullscreen.esc_exit"));
    esc_cb.set_active(g_snap.escape_exits_fullscreen);
    let sc_cb = CheckButton::with_label(tr(locale, "pref.desktop_shortcuts"));
    sc_cb.set_active(g_snap.add_desktop_shortcuts);
    let clip_cb = CheckButton::with_label(tr(locale, "pref.clipboard_sync"));
    clip_cb.set_active(g_snap.clipboard_sync_enabled);
    let rp_cb = CheckButton::with_label(tr(locale, "pref.rich_presence"));
    rp_cb.set_active(g_snap.rich_presence_enabled);
    let trim_cb = CheckButton::with_label(tr(locale, "pref.memory_trim"));
    trim_cb.set_active(g_snap.trim_memory_enabled);

    for cb in [&ask_cb, &esc_cb, &sc_cb, &clip_cb, &rp_cb, &trim_cb] {
        box_.append(cb);
    }
    box_.append(&muted_label(tr(locale, "pref.memory_trim_warn")));

    let wire_global_bool = |cb: &CheckButton, setter: fn(&mut GlobalSettings, bool)| {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        cb.connect_toggled(move |c| {
            setter(&mut d_c.borrow_mut().global, c.is_active());
            md();
        });
    };
    wire_global_bool(&ask_cb, |g, v| g.confirm_on_close = v);
    wire_global_bool(&esc_cb, |g, v| g.escape_exits_fullscreen = v);
    wire_global_bool(&sc_cb, |g, v| g.add_desktop_shortcuts = v);
    wire_global_bool(&clip_cb, |g, v| g.clipboard_sync_enabled = v);
    wire_global_bool(&rp_cb, |g, v| g.rich_presence_enabled = v);
    wire_global_bool(&trim_cb, |g, v| g.trim_memory_enabled = v);

    // Media / shared folder picker with write check.
    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "pref.media_folder")));
    let default_media = state.lock().paths.media_dir();
    let media_lbl = muted_label(
        &g_snap
            .media_folder_path
            .as_ref()
            .unwrap_or(&default_media)
            .display()
            .to_string(),
    );
    let media_btn = Button::with_label(tr(locale, "pref.media_change"));
    media_btn.add_css_class("qp-btn-secondary");
    media_btn.set_halign(Align::Start);
    box_.append(&media_lbl);
    box_.append(&media_btn);
    {
        let win_m = win.clone();
        let d_c = Rc::clone(&draft);
        let ml = media_lbl.clone();
        let st_m = Arc::clone(&state);
        let md = Rc::clone(&mark_dirty);
        media_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let d_cb = Rc::clone(&d_c);
            let ml_cb = ml.clone();
            let st_cb = Arc::clone(&st_m);
            let md_cb = Rc::clone(&md);
            dlg.select_folder(Some(&win_m), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(path) = folder.path() {
                        if !is_dir_writable(&path) {
                            st_cb.lock().toast(tr(locale, "media.invalid_path"), true);
                            return;
                        }
                        ml_cb.set_text(&path.display().to_string());
                        d_cb.borrow_mut().global.media_folder_path = Some(path);
                        md_cb();
                    }
                }
            });
        });
    }

    // Notifications (non-commercial subset only).
    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "settings.tab_notifications")));
    let n_mode = CheckButton::with_label(tr(locale, "pref.notif_mode"));
    n_mode.set_active(g_snap.notifications.background_mode_enabled);
    let n_snd = CheckButton::with_label(tr(locale, "pref.notif_sounds"));
    n_snd.set_active(g_snap.notifications.sounds_enabled);
    let n_toast = CheckButton::with_label(tr(locale, "pref.notif_toasts"));
    n_toast.set_active(g_snap.notifications.toasts_enabled);
    box_.append(&n_mode);
    box_.append(&n_snd);
    box_.append(&n_toast);
    wire_global_bool(&n_mode, |g, v| g.notifications.background_mode_enabled = v);
    wire_global_bool(&n_snd, |g, v| g.notifications.sounds_enabled = v);
    wire_global_bool(&n_toast, |g, v| g.notifications.toasts_enabled = v);

    // Input debug toggles.
    let tap_cb = CheckButton::with_label(tr(locale, "pref.input_debug_taps"));
    tap_cb.set_active(i_snap.input_debug_show_taps);
    let ptr_cb = CheckButton::with_label(tr(locale, "pref.input_debug_pointer"));
    ptr_cb.set_active(i_snap.input_debug_pointer_location);
    box_.append(&tap_cb);
    box_.append(&ptr_cb);
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        tap_cb.connect_toggled(move |c| {
            d_c.borrow_mut().inst.input_debug_show_taps = c.is_active();
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        ptr_cb.connect_toggled(move |c| {
            d_c.borrow_mut().inst.input_debug_pointer_location = c.is_active();
            md();
        });
    }

    // Isolated ADB debug toggle (off by default; read-only dynamic port; NO root toggle!).
    box_.append(&Separator::new(Orientation::Horizontal));
    let adb_row = GtkBox::new(Orientation::Horizontal, 10);
    let adb_lbl = Label::new(Some(tr(locale, "pref.adb_toggle")));
    adb_lbl.set_hexpand(true);
    adb_lbl.set_halign(Align::Start);
    let adb_sw = Switch::new();
    adb_sw.set_active(i_snap.adb.enabled);
    adb_row.append(&adb_lbl);
    adb_row.append(&adb_sw);
    box_.append(&adb_row);

    let adb_eph = CheckButton::with_label(tr(locale, "pref.adb_ephemeral"));
    adb_eph.set_active(i_snap.adb.ephemeral_until_restart);
    adb_eph.set_sensitive(i_snap.adb.enabled);
    box_.append(&adb_eph);

    let adb_warn = GtkBox::new(Orientation::Vertical, 4);
    adb_warn.add_css_class("qp-banner-warn");
    adb_warn.append(&muted_label(tr(locale, "pref.adb_warn")));
    let port_lbl = Label::new(Some(&tr_fmt(
        locale,
        "pref.adb_endpoint",
        &[("port", &i_snap.adb.host_port.to_string())],
    )));
    port_lbl.add_css_class("qp-tabular");
    port_lbl.set_halign(Align::Start);
    adb_warn.append(&port_lbl);
    adb_warn.set_visible(i_snap.adb.enabled);
    box_.append(&adb_warn);

    {
        let d_c = Rc::clone(&draft);
        let aw = adb_warn.clone();
        let ae = adb_eph.clone();
        let md = Rc::clone(&mark_dirty);
        adb_sw.connect_active_notify(move |sw| {
            let on = sw.is_active();
            aw.set_visible(on);
            ae.set_sensitive(on);
            d_c.borrow_mut().inst.adb.enabled = on;
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let md = Rc::clone(&mark_dirty);
        adb_eph.connect_toggled(move |cb| {
            d_c.borrow_mut().inst.adb.ephemeral_until_restart = cb.is_active();
            md();
        });
    }
}

fn build_device_profile_tab(
    box_: &GtkBox,
    locale: Locale,
    draft: Rc<RefCell<SettingsSnapshot>>,
    guard: Rc<Cell<bool>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let profile = draft.borrow().inst.device_profile.clone();

    let warn_box = GtkBox::new(Orientation::Horizontal, 8);
    warn_box.add_css_class("qp-banner-warn");
    warn_box.append(&icon_image("warning", 16));
    warn_box.append(&muted_label(tr(locale, "device.framework_warn")));
    box_.append(&warn_box);

    let r_preset = CheckButton::with_label(tr(locale, "device.mode_preset"));
    let r_custom = CheckButton::with_label(tr(locale, "device.mode_custom"));
    r_custom.set_group(Some(&r_preset));
    if profile.mode == DeviceProfileMode::Custom {
        r_custom.set_active(true);
    } else {
        r_preset.set_active(true);
    }
    box_.append(&r_preset);

    let api = draft.borrow().inst.android_api_level;
    let presets = DeviceProfileCatalog::presets_for(api);
    let preset_labels: Vec<&str> = presets
        .iter()
        .map(|p| tr(locale, p.label_i18n_key))
        .collect();
    let preset_dd = DropDown::new(Some(StringList::new(&preset_labels)), gtk4::Expression::NONE);
    let resolved_preset = DeviceProfileCatalog::resolve_for(api, &profile.preset_id);
    let sel_preset = presets
        .iter()
        .position(|p| p.id == resolved_preset.id)
        .unwrap_or(0) as u32;
    preset_dd.set_selected(sel_preset);
    preset_dd.set_sensitive(profile.mode == DeviceProfileMode::Preset);
    box_.append(&preset_dd);
    box_.append(&muted_label(tr(locale, "device.apply_profile_hint")));

    // Specification card showing full SoC, GPU, display, carrier, build, and fingerprint values.
    let spec_card = GtkBox::new(Orientation::Vertical, 6);
    spec_card.add_css_class("qp-card");
    spec_card.append(&section_label(tr(locale, "device.spec_title")));
    let spec_grid = Grid::new();
    spec_grid.set_column_spacing(16);
    spec_grid.set_row_spacing(6);
    let make_spec_row = |row: i32, key: &str| -> Label {
        let k = Label::new(Some(tr(locale, key)));
        k.add_css_class("qp-muted");
        k.set_halign(Align::Start);
        k.set_valign(Align::Start);
        let v = Label::new(None);
        v.add_css_class("qp-tabular");
        v.set_halign(Align::Start);
        v.set_hexpand(true);
        v.set_wrap(true);
        v.set_selectable(true);
        spec_grid.attach(&k, 0, row, 1, 1);
        spec_grid.attach(&v, 1, row, 1, 1);
        v
    };
    let val_soc = make_spec_row(0, "device.spec_soc");
    let val_gpu = make_spec_row(1, "device.spec_gpu");
    let val_disp = make_spec_row(2, "device.spec_display");
    let val_carrier = make_spec_row(3, "device.spec_carrier_region");
    let val_build = make_spec_row(4, "device.spec_build");
    let val_fp = make_spec_row(5, "device.spec_fingerprint");
    spec_card.append(&spec_grid);
    box_.append(&spec_card);

    let update_spec_card = {
        let val_soc = val_soc.clone();
        let val_gpu = val_gpu.clone();
        let val_disp = val_disp.clone();
        let val_carrier = val_carrier.clone();
        let val_build = val_build.clone();
        let val_fp = val_fp.clone();
        Rc::new(move |preset: &qp_core::config::DeviceProfilePreset, carrier_code: &str| {
            let carrier = DeviceProfileCatalog::resolve_carrier(carrier_code);
            val_soc.set_text(&format!(
                "{} ({} · {})",
                preset.soc_marketing_name, preset.soc_model,
                tr_fmt(locale, "device.soc_detail", &[("cores", &preset.cpu_cores.to_string()), ("ram", &preset.ram_mb.to_string())])
            ));
            val_gpu.set_text(&format!(
                "{} — {} ({})",
                preset.gl_vendor, preset.gl_renderer, preset.gl_version
            ));
            val_disp.set_text(&format!(
                "{}×{} · {} DPI · {} Hz",
                preset.default_width, preset.default_height, preset.default_dpi, preset.default_refresh_hz
            ));
            val_carrier.set_text(&format!(
                "{} ({} · {} · {DEFAULT_LOCALE_TAG} · {DEFAULT_TIMEZONE} · {DEFAULT_COUNTRY_CODE})",
                carrier.alpha, carrier.code, carrier.iso_country
            ));
            val_build.set_text(&format!(
                "{} ({}) · {}",
                preset.display_id, preset.build_id,
                tr_fmt(locale, "device.patch_detail", &[("date", preset.security_patch)])
            ));
            val_fp.set_text(preset.fingerprint);
        })
    };
    update_spec_card(resolved_preset, &profile.carrier_code);

    box_.append(&r_custom);
    let custom_grid = Grid::new();
    custom_grid.set_column_spacing(10);
    custom_grid.set_row_spacing(6);
    custom_grid.set_sensitive(profile.mode == DeviceProfileMode::Custom);
    let e_mfr = Entry::new();
    e_mfr.add_css_class("qp-input");
    e_mfr.set_text(&profile.manufacturer);
    let e_brand = Entry::new();
    e_brand.add_css_class("qp-input");
    e_brand.set_text(&profile.brand);
    let e_model = Entry::new();
    e_model.add_css_class("qp-input");
    e_model.set_text(&profile.model);
    custom_grid.attach(&Label::new(Some(tr(locale, "device.manufacturer"))), 0, 0, 1, 1);
    custom_grid.attach(&Label::new(Some(tr(locale, "device.brand"))), 1, 0, 1, 1);
    custom_grid.attach(&Label::new(Some(tr(locale, "device.model"))), 2, 0, 1, 1);
    custom_grid.attach(&e_mfr, 0, 1, 1, 1);
    custom_grid.attach(&e_brand, 1, 1, 1, 1);
    custom_grid.attach(&e_model, 2, 1, 1, 1);
    box_.append(&custom_grid);

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "device.carrier")));
    let carrier_labels: Vec<&str> = DeviceProfileCatalog::CARRIERS
        .iter()
        .map(|c| c.display_name)
        .collect();
    let carrier_dd = DropDown::new(Some(StringList::new(&carrier_labels)), gtk4::Expression::NONE);
    let resolved_carrier = DeviceProfileCatalog::resolve_carrier(&profile.carrier_code);
    carrier_dd.set_selected(
        DeviceProfileCatalog::CARRIERS
            .iter()
            .position(|c| c.code == resolved_carrier.code)
            .unwrap_or(0) as u32,
    );
    box_.append(&carrier_dd);

    {
        let d_c = Rc::clone(&draft);
        let pdd = preset_dd.clone();
        let cg = custom_grid.clone();
        let md = Rc::clone(&mark_dirty);
        r_preset.connect_toggled(move |cb| {
            let is_p = cb.is_active();
            pdd.set_sensitive(is_p);
            cg.set_sensitive(!is_p);
            d_c.borrow_mut().inst.device_profile.mode = if is_p {
                DeviceProfileMode::Preset
            } else {
                DeviceProfileMode::Custom
            };
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let cdd = carrier_dd.clone();
        let usc = Rc::clone(&update_spec_card);
        let em = e_mfr.clone();
        let eb = e_brand.clone();
        let emo = e_model.clone();
        let md = Rc::clone(&mark_dirty);
        preset_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            if let Some(p) = presets.get(dd.selected() as usize) {
                {
                    let mut d = d_c.borrow_mut();
                    d.inst.apply_device_profile_preset(p);
                }
                with_guard(&g, || {
                    cdd.set_selected(0);
                    em.set_text(p.manufacturer);
                    eb.set_text(p.brand);
                    emo.set_text(p.model);
                });
                usc(p, "310260");
                md();
            }
        });
    }
    for (entry, setter) in [
        (&e_mfr, (|p: &mut qp_core::config::SelectedDeviceProfile, v: String| p.manufacturer = v) as fn(&mut _, String)),
        (&e_brand, |p, v| p.brand = v),
        (&e_model, |p, v| p.model = v),
    ] {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let md = Rc::clone(&mark_dirty);
        entry.connect_changed(move |e| {
            if g.get() {
                return;
            }
            setter(&mut d_c.borrow_mut().inst.device_profile, e.text().to_string());
            md();
        });
    }
    {
        let d_c = Rc::clone(&draft);
        let g = Rc::clone(&guard);
        let usc = Rc::clone(&update_spec_card);
        let md = Rc::clone(&mark_dirty);
        carrier_dd.connect_selected_notify(move |dd| {
            if g.get() {
                return;
            }
            if let Some(c) = DeviceProfileCatalog::CARRIERS.get(dd.selected() as usize) {
                let pid = {
                    let mut d = d_c.borrow_mut();
                    d.inst.device_profile.carrier_code = c.code.to_string();
                    d.inst.device_profile.preset_id.clone()
                };
                usc(DeviceProfileCatalog::resolve_for(api, &pid), c.code);
                md();
            }
        });
    }
}

fn build_shortcuts_tab(
    box_: &GtkBox,
    win: &Window,
    locale: Locale,
    macro_shortcuts: Vec<(String, String)>,
    draft: Rc<RefCell<SettingsSnapshot>>,
    mark_dirty: Rc<dyn Fn()>,
) {
    let hdr = GtkBox::new(Orientation::Horizontal, 8);
    let heading = section_label(tr(locale, "settings.tab_shortcuts"));
    heading.set_hexpand(true);
    let restore_btn = Button::with_label(tr(locale, "common.restore_defaults"));
    restore_btn.add_css_class("qp-btn-secondary");
    hdr.append(&heading);
    hdr.append(&restore_btn);
    box_.append(&hdr);

    let err_banner = Label::new(None);
    err_banner.add_css_class("qp-banner-error");
    err_banner.set_wrap(true);
    err_banner.set_visible(false);
    box_.append(&err_banner);

    let rows: Rc<RefCell<HashMap<ShortcutAction, (GtkBox, Button)>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let capturing: Rc<RefCell<Option<ShortcutAction>>> = Rc::new(RefCell::new(None));

    let refresh_rows = {
        let rows = Rc::clone(&rows);
        let draft = Rc::clone(&draft);
        let capturing = Rc::clone(&capturing);
        let macro_shortcuts = macro_shortcuts.clone();
        Rc::new(move || {
            let cfg = draft.borrow().shortcuts.clone();
            let mut colliding: HashSet<ShortcutAction> = HashSet::new();
            let m_refs: Vec<(&str, &str)> = macro_shortcuts
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            // Highlight BOTH rows involved in any duplicate binding.
            let mut by_combo: HashMap<String, Vec<ShortcutAction>> = HashMap::new();
            for action in ShortcutAction::ALL {
                let b = cfg.effective_binding(action);
                if !b.is_empty() {
                    let norm = ShortcutConfig::normalize_combo(b).to_ascii_lowercase();
                    by_combo.entry(norm).or_default().push(action);
                }
            }
            for (_combo, list) in by_combo {
                if list.len() > 1 {
                    for a in list {
                        colliding.insert(a);
                    }
                }
            }
            for (action, _other) in cfg.find_conflicts(&m_refs) {
                colliding.insert(action);
            }

            let cap = *capturing.borrow();
            for (action, (row_box, btn)) in rows.borrow().iter() {
                row_box.remove_css_class("qp-banner-warn");
                btn.remove_css_class("qp-btn-primary");
                if colliding.contains(action) {
                    row_box.add_css_class("qp-banner-warn");
                }
                if cap == Some(*action) {
                    btn.set_label(tr(locale, "shortcut.press_key"));
                    btn.add_css_class("qp-btn-primary");
                } else {
                    let b = cfg.effective_binding(*action);
                    btn.set_label(if b.is_empty() {
                        tr(locale, "shortcut.unbound")
                    } else {
                        b
                    });
                }
            }
        })
    };

    for cat in ShortcutCategory::ALL {
        let cat_lbl = section_label(tr(locale, cat.i18n_key()));
        cat_lbl.set_margin_top(6);
        box_.append(&cat_lbl);
        for (idx, action) in ShortcutAction::ALL
            .into_iter()
            .filter(|a| a.category() == cat)
            .enumerate()
        {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.add_css_class(if idx % 2 == 0 {
                "qp-row-even"
            } else {
                "qp-row-odd"
            });
            let lbl = Label::new(Some(tr(locale, action.i18n_key())));
            lbl.set_hexpand(true);
            lbl.set_halign(Align::Start);

            let capture_btn = Button::new();
            capture_btn.add_css_class("qp-btn-secondary");
            capture_btn.set_size_request(150, -1);

            let clear_btn = Button::new();
            clear_btn.add_css_class("qp-btn-ghost");
            clear_btn.set_child(Some(&icon_image("win-close", 12)));
            clear_btn.set_tooltip_text(Some(tr(locale, "common.reset")));

            {
                let cap_c = Rc::clone(&capturing);
                let rr = Rc::clone(&refresh_rows);
                let er = err_banner.clone();
                capture_btn.connect_clicked(move |_| {
                    er.set_visible(false);
                    *cap_c.borrow_mut() = Some(action);
                    rr();
                });
            }
            {
                let d_c = Rc::clone(&draft);
                let rr = Rc::clone(&refresh_rows);
                let md = Rc::clone(&mark_dirty);
                let er = err_banner.clone();
                clear_btn.connect_clicked(move |_| {
                    d_c.borrow_mut()
                        .shortcuts
                        .user_overrides
                        .insert(action, String::new());
                    er.set_visible(false);
                    rr();
                    md();
                });
            }

            row.append(&lbl);
            row.append(&capture_btn);
            row.append(&clear_btn);
            box_.append(&row);
            rows.borrow_mut().insert(action, (row, capture_btn));
        }
    }

    // Window-level capture key listener when a row is waiting for key press.
    let key_ctrl = EventControllerKey::new();
    key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let cap_k = Rc::clone(&capturing);
        let d_c = Rc::clone(&draft);
        let rr = Rc::clone(&refresh_rows);
        let md = Rc::clone(&mark_dirty);
        let er = err_banner.clone();
        let m_sc = macro_shortcuts;
        key_ctrl.connect_key_pressed(move |_, keyval, keycode, mods| {
            let Some(action) = *cap_k.borrow() else {
                return glib::Propagation::Proceed;
            };
            let Some(canonical) = gdk_event_to_canonical(keycode, keyval.into_glib()) else {
                return glib::Propagation::Stop;
            };
            if canonical == "Escape" && mods.is_empty() {
                *cap_k.borrow_mut() = None;
                rr();
                return glib::Propagation::Stop;
            }
            let combo = build_shortcut_combo(mods, canonical);
            if ShortcutConfig::is_standalone_modifier(&combo) {
                er.set_text(tr(locale, "shortcut.err_modifier_only"));
                er.set_visible(true);
                return glib::Propagation::Stop;
            }
            let m_refs: Vec<(&str, &str)> = m_sc
                .iter()
                .map(|(a, b)| (a.as_str(), b.as_str()))
                .collect();
            let res = d_c.borrow_mut().shortcuts.set_binding(action, &combo, &m_refs);
            match res {
                Ok(()) => {
                    er.set_visible(false);
                    *cap_k.borrow_mut() = None;
                    rr();
                    md();
                }
                Err(qp_core::config::ConfigError::ReservedShortcut { .. }) => {
                    er.set_text(tr(locale, "shortcut.err_reserved"));
                    er.set_visible(true);
                }
                Err(qp_core::config::ConfigError::ShortcutConflict { .. }) => {
                    // Record temporarily so both rows visibly highlight, while surfacing error.
                    d_c.borrow_mut()
                        .shortcuts
                        .user_overrides
                        .insert(action, ShortcutConfig::normalize_combo(&combo));
                    er.set_text(tr(locale, "shortcut.err_conflict"));
                    er.set_visible(true);
                    *cap_k.borrow_mut() = None;
                    rr();
                    md();
                }
                Err(_) => {
                    er.set_text(tr(locale, "shortcut.err_modifier_only"));
                    er.set_visible(true);
                }
            }
            glib::Propagation::Stop
        });
    }
    win.add_controller(key_ctrl);

    {
        let win_r = win.clone();
        let d_c = Rc::clone(&draft);
        let rr = Rc::clone(&refresh_rows);
        let md = Rc::clone(&mark_dirty);
        let er = err_banner;
        restore_btn.connect_clicked(move |_| {
            let d_sub = Rc::clone(&d_c);
            let rr_sub = Rc::clone(&rr);
            let md_sub = Rc::clone(&md);
            let er_sub = er.clone();
            show_confirm_dialog(
                &win_r,
                locale,
                tr(locale, "common.restore_defaults"),
                tr(locale, "shortcut.restore_confirm"),
                tr(locale, "common.restore_defaults"),
                true,
                move || {
                    d_sub.borrow_mut().shortcuts.restore_defaults();
                    er_sub.set_visible(false);
                    rr_sub();
                    md_sub();
                },
            );
        });
    }

    refresh_rows();
}

pub(crate) struct CompactionLockGuard(std::path::PathBuf);

impl CompactionLockGuard {
    pub(crate) fn acquire(path: &std::path::Path) -> Option<Self> {
        use std::io::Write;
        let try_create = || {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|mut f| {
                    let _ = write!(f, "{}", std::process::id());
                })
        };
        let created = match try_create() {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .is_none_or(|pid| !proc_pid_alive(pid));
                if !stale {
                    return None;
                }
                let _ = std::fs::remove_file(path);
                try_create().is_ok()
            }
            Err(err) => {
                warn!(?err, path = %path.display(), "failed to create compaction lock");
                false
            }
        };
        created.then(|| Self(path.to_path_buf()))
    }
}

impl Drop for CompactionLockGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0) {
            warn!(?err, path = %self.0.display(), "failed to remove compaction lock");
        }
    }
}

fn proc_pid_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.rfind(')') else {
        return false;
    };
    stat[close + 1..]
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| !matches!(c, 'Z' | 'X'))
}

fn build_user_data_tab(
    box_: &GtkBox,
    win: &Window,
    state: AppState,
    target_id: InstanceId,
    paths: qp_core::paths::AppPaths,
    locale: Locale,
) {
    box_.append(&section_label(tr(locale, "userdata.backup_restore")));
    box_.append(&muted_label(tr(locale, "userdata.backup_warn")));

    let btn_row = GtkBox::new(Orientation::Horizontal, 10);
    let backup_btn = Button::with_label(tr(locale, "userdata.backup"));
    backup_btn.add_css_class("qp-btn-primary");
    let restore_btn = Button::with_label(tr(locale, "userdata.restore"));
    restore_btn.add_css_class("qp-btn-secondary");
    btn_row.append(&backup_btn);
    btn_row.append(&restore_btn);
    box_.append(&btn_row);

    {
        let win_b = win.clone();
        let st_b = Arc::clone(&state);
        let data_dir = paths.instance_data_dir(&target_id);
        let tid = target_id.clone();
        backup_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            dlg.set_initial_name(Some(&format!("qemuplay-{tid}-backup.tar.zst")));
            let st_cb = Arc::clone(&st_b);
            let src = data_dir.clone();
            let tid_cb = tid.clone();
            dlg.save(Some(&win_b), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(dest) = file.path() {
                        let tx = st_cb.lock().ui_tx.clone();
                        let src_c = src.clone();
                        AppStateInner::stop_instance_async(
                            Arc::clone(&st_cb),
                            tid_cb.clone(),
                            Some(Box::new(move || {
                                qp_qemu::reset_host_thread_affinity();
                                match backup_userdata_tar_zst(&src_c, &dest) {
                                    Ok(()) => {
                                        let _ = tx.send(UiEvent::Toast {
                                            message: tr(locale, "common.saved").to_string(),
                                            is_error: false,
                                        });
                                    }
                                    Err(err) => {
                                        warn!(?err, "backup failed");
                                        let _ = tx.send(UiEvent::Toast {
                                            message: err.to_string(),
                                            is_error: true,
                                        });
                                    }
                                }
                            })),
                        );
                    }
                }
            });
        });
    }
    {
        let win_r = win.clone();
        let st_r = Arc::clone(&state);
        let data_dir = paths.instance_data_dir(&target_id);
        let tid_r = target_id.clone();
        restore_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let filter = FileFilter::new();
            filter.add_pattern("*.tar.zst");
            let filters = gio::ListStore::new::<FileFilter>();
            filters.append(&filter);
            dlg.set_filters(Some(&filters));
            let win_c = win_r.clone();
            let st_cb = Arc::clone(&st_r);
            let dst = data_dir.clone();
            let tid_c = tid_r.clone();
            dlg.open(Some(&win_r), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(archive) = file.path() {
                        let st_sub = Arc::clone(&st_cb);
                        let dst_sub = dst.clone();
                        let tid_sub = tid_c.clone();
                        show_confirm_dialog(
                            &win_c,
                            locale,
                            tr(locale, "userdata.restore"),
                            tr(locale, "userdata.backup_warn"),
                            tr(locale, "userdata.restore"),
                            true,
                            move || {
                                let tx = st_sub.lock().ui_tx.clone();
                                let arc_p = archive.clone();
                                let d_p = dst_sub.clone();
                                AppStateInner::stop_instance_async(
                                    Arc::clone(&st_sub),
                                    tid_sub.clone(),
                                    Some(Box::new(move || {
                                        qp_qemu::reset_host_thread_affinity();
                                        match restore_userdata_tar_zst(&arc_p, &d_p) {
                                            Ok(()) => {
                                                let _ = tx.send(UiEvent::Toast {
                                                    message: tr(locale, "common.done").to_string(),
                                                    is_error: false,
                                                });
                                            }
                                            Err(err) => {
                                                warn!(?err, "restore failed");
                                                let _ = tx.send(UiEvent::Toast {
                                                    message: err.to_string(),
                                                    is_error: true,
                                                });
                                            }
                                        }
                                    })),
                                );
                            },
                        );
                    }
                }
            });
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "userdata.disk_cleanup")));
    box_.append(&muted_label(tr(locale, "userdata.disk_cleanup_desc")));
    let clean_btn = Button::with_label(tr(locale, "userdata.disk_cleanup"));
    clean_btn.add_css_class("qp-btn-secondary");
    clean_btn.set_halign(Align::Start);
    box_.append(&clean_btn);
    {
        let st_cl = Arc::clone(&state);
        let disk = paths.instance_userdata_file(&target_id);
        let lock_path = paths.compaction_lock();
        let tid_cl = target_id.clone();
        clean_btn.connect_clicked(move |_| {
            if !disk.is_file() {
                st_cl.lock().toast(tr(locale, "userdata.disk_cleanup_done"), false);
                return;
            }
            if st_cl.lock().is_instance_busy(&tid_cl) {
                st_cl.lock().toast(tr(locale, "mim.disk_cleanup_busy"), true);
                return;
            }
            let Some(lock_guard) = CompactionLockGuard::acquire(&lock_path) else {
                st_cl.lock().toast(tr(locale, "mim.disk_cleanup_busy"), true);
                return;
            };
            let tx = st_cl.lock().ui_tx.clone();
            let dp = disk.clone();
            AppStateInner::stop_instance_async(
                Arc::clone(&st_cl),
                tid_cl.clone(),
                Some(Box::new(move || {
                    qp_qemu::reset_host_thread_affinity();
                    let _guard = lock_guard;
                    match compact_sparse_disk(&dp) {
                        Ok(freed) => {
                            let _ = tx.send(UiEvent::Toast {
                                message: format!(
                                    "{} ({})",
                                    tr(locale, "userdata.disk_cleanup_done"),
                                    format_bytes(freed)
                                ),
                                is_error: false,
                            });
                        }
                        Err(err) => {
                            warn!(?err, "disk cleanup failed");
                            let _ = tx.send(UiEvent::Toast {
                                message: tr(locale, "userdata.disk_cleanup_error").to_string(),
                                is_error: true,
                            });
                        }
                    }
                })),
            );
        });
    }

    box_.append(&Separator::new(Orientation::Horizontal));
    box_.append(&section_label(tr(locale, "userdata.factory_reset")));
    box_.append(&muted_label(tr(locale, "userdata.factory_reset_warn")));
    let reset_btn = Button::with_label(tr(locale, "userdata.factory_reset"));
    reset_btn.add_css_class("qp-btn-danger");
    reset_btn.set_halign(Align::Start);
    box_.append(&reset_btn);
    {
        let win_rs = win.clone();
        let st_rs = Arc::clone(&state);
        let disk = paths.instance_userdata_file(&target_id);
        let tid = target_id;
        reset_btn.connect_clicked(move |_| {
            let st_sub = Arc::clone(&st_rs);
            let disk_sub = disk.clone();
            let tid_sub = tid.clone();
            show_confirm_dialog(
                &win_rs,
                locale,
                tr(locale, "userdata.factory_reset"),
                tr(locale, "userdata.factory_reset_warn"),
                tr(locale, "common.reset"),
                true,
                move || {
                    let tx = st_sub.lock().ui_tx.clone();
                    let dp = disk_sub.clone();
                    AppStateInner::stop_instance_async(
                        Arc::clone(&st_sub),
                        tid_sub.clone(),
                        Some(Box::new(move || match create_sparse_userdata(&dp, DEFAULT_USERDATA_SIZE_GB) {
                            Ok(()) => {
                                let _ = tx.send(UiEvent::Toast {
                                    message: tr(locale, "common.done").to_string(),
                                    is_error: false,
                                });
                            }
                            Err(err) => {
                                warn!(?err, "factory reset failed");
                                let _ = tx.send(UiEvent::Toast {
                                    message: err.to_string(),
                                    is_error: true,
                                });
                            }
                        })),
                    );
                },
            );
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn build_about_tab(
    box_: &GtkBox,
    win: &Window,
    state: AppState,
    target_id: InstanceId,
    paths: qp_core::paths::AppPaths,
    host_caps: &qp_qemu::gpu::HostCapabilities,
    selected_gpu: Option<&qp_core::models::GpuInfo>,
    locale: Locale,
) {
    let hdr = GtkBox::new(Orientation::Horizontal, 12);
    hdr.append(&icon_image("qemuplay-dark", 48));
    let col = GtkBox::new(Orientation::Vertical, 2);
    col.append(&section_label(tr(locale, "app.name")));
    col.append(&muted_label(&tr_fmt(
        locale,
        "about.version",
        &[("version", qp_core::APP_VERSION)],
    )));
    hdr.append(&col);
    box_.append(&hdr);

    let limits = detect_host_limits();
    let card = GtkBox::new(Orientation::Vertical, 6);
    card.add_css_class("qp-card");
    card.append(&section_label(tr(locale, "about.runtime_summary")));
    let qemu_ver = host_caps
        .qemu_version
        .as_ref()
        .map(|v| format!("{}.{}.{}", v.major, v.minor, v.patch))
        .unwrap_or_else(|| tr(locale, "common.disabled").to_string());
    let gpu_name = selected_gpu
        .map(|g| g.name.clone())
        .unwrap_or_else(|| tr(locale, "graphics.renderer_software").to_string());
    for line in [
        format!(
            "{}: {}",
            tr(locale, "about.kvm_status"),
            tr(
                locale,
                if host_caps.kvm_accessible {
                    "common.enabled"
                } else {
                    "common.disabled"
                }
            )
        ),
        format!("QEMU: {qemu_ver}"),
        format!("{}: {}", tr(locale, "about.cpu_cores"), limits.logical_cores),
        format!("{}: {} MB", tr(locale, "about.ram_total"), limits.total_ram_mb),
        format!("{}: {gpu_name}", tr(locale, "about.gpu_active")),
        format!("{}: MIT / Apache-2.0", tr(locale, "about.licenses")),
    ] {
        let l = Label::new(Some(&line));
        l.add_css_class("qp-tabular");
        l.set_halign(Align::Start);
        card.append(&l);
    }
    box_.append(&card);

    let btn_row = GtkBox::new(Orientation::Horizontal, 10);
    let copy_btn = Button::with_label(tr(locale, "about.copy_diagnostics"));
    copy_btn.add_css_class("qp-btn-secondary");
    let export_btn = Button::with_label(tr(locale, "about.export_bundle"));
    export_btn.add_css_class("qp-btn-primary");
    btn_row.append(&copy_btn);
    btn_row.append(&export_btn);
    box_.append(&btn_row);
    box_.append(&muted_label(tr(locale, "about.export_privacy")));

    {
        let st_c = Arc::clone(&state);
        copy_btn.connect_clicked(move |_| {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let user = std::env::var("USER").ok();
            let summary = build_host_summary(home.as_deref(), user.as_deref());
            if let Some(display) = gdk4::Display::default() {
                display.clipboard().set_text(&summary);
                st_c.lock().toast(tr(locale, "common.copied"), false);
            }
        });
    }
    {
        let win_e = win.clone();
        let st_e = Arc::clone(&state);
        export_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let paths_c = paths.clone();
            let id_c = target_id.clone();
            let st_cb = Arc::clone(&st_e);
            dlg.select_folder(Some(&win_e), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(dest) = folder.path() {
                        spawn_export_diagnostics(st_cb.clone(), paths_c.clone(), id_c.clone(), dest, locale);
                    }
                }
            });
        });
    }
}

fn build_shortcut_combo(mods: gdk4::ModifierType, key: &str) -> String {
    let mut parts = Vec::new();
    if mods.contains(gdk4::ModifierType::CONTROL_MASK) {
        parts.push("Ctrl");
    }
    if mods.contains(gdk4::ModifierType::ALT_MASK) {
        parts.push("Alt");
    }
    if mods.contains(gdk4::ModifierType::SHIFT_MASK) {
        parts.push("Shift");
    }
    if mods.contains(gdk4::ModifierType::SUPER_MASK) {
        parts.push("Super");
    }
    parts.push(key);
    parts.join(" + ")
}
