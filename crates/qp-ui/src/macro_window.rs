//! Macro Recorder & Manager window: live recording via `InputHandle`, Play/Pause/Resume/Stop,
//! bookmark stars (max 5), Settings modal (3 loop modes, interval, 9 speeds 1.0x..5.0x, singleton
//! auto-run, restart timer, shortcut trigger validation), Rename, dependency-safe Delete,
//! Import/Export, and Merge Composer modal with reorderable segments & flatten/unify.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown, Entry,
    EventControllerKey, FileDialog, FileFilter, Grid, Label, Orientation, ScrolledWindow,
    Separator, SpinButton, StringList, Window,
};
use qp_core::i18n::{tr, tr_fmt};
use qp_core::macro_model::{
    flatten_composite, validate_macro_name, validate_macro_settings, CompositeSegment, MacroKind,
    MacroLoopMode, MacroScript, MacroSettings, MacroSpeed, MAX_BOOKMARKED_MACROS,
};
use qp_input::macro_engine::{
    format_mm_ss_cc, CompositeImportPolicy, ImportConflictPolicy, PlaybackState,
};
use qp_input::qkey::gdk_event_to_canonical;
use tracing::{debug, warn};

use crate::assets::icon_image;
use crate::dialogs::{make_modal_window, show_confirm_dialog, show_text_prompt_dialog, RebuildSlot};
use crate::state::{AppState, UiEvent};

pub fn show(parent: &ApplicationWindow, state: AppState) {
    let locale = state.lock().locale();
    let win = make_modal_window(parent, tr(locale, "macro.title"), 760, 500, true);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(16);

    // Header toolbar.
    let hdr = GtkBox::new(Orientation::Horizontal, 8);
    let rec_btn = Button::with_label(tr(locale, "macro.record_new"));
    rec_btn.add_css_class("qp-btn-primary");
    let merge_btn = Button::with_label(tr(locale, "macro.merge_title"));
    merge_btn.add_css_class("qp-btn-secondary");
    let import_btn = Button::with_label(tr(locale, "common.import"));
    import_btn.add_css_class("qp-btn-secondary");
    let export_btn = Button::with_label(tr(locale, "common.export"));
    export_btn.add_css_class("qp-btn-secondary");
    let folder_btn = Button::new();
    folder_btn.add_css_class("qp-btn-ghost");
    folder_btn.set_child(Some(&icon_image("folder", 16)));
    folder_btn.set_tooltip_text(Some(tr(locale, "common.open_folder")));
    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    hdr.append(&rec_btn);
    hdr.append(&merge_btn);
    hdr.append(&import_btn);
    hdr.append(&export_btn);
    hdr.append(&spacer);
    hdr.append(&folder_btn);
    root.append(&hdr);

    // Column header bar aligned with row columns (star spacer + name + shortcut + actions).
    let col_hdr = GtkBox::new(Orientation::Horizontal, 8);
    col_hdr.set_margin_start(10);
    col_hdr.set_margin_end(10);
    let star_spacer = GtkBox::new(Orientation::Horizontal, 0);
    star_spacer.set_size_request(34, -1);
    let c_name = Label::new(Some(tr(locale, "macro.col_name")));
    c_name.add_css_class("qp-muted");
    c_name.set_hexpand(true);
    c_name.set_halign(Align::Start);
    let c_sc = Label::new(Some(tr(locale, "macro.col_shortcut")));
    c_sc.add_css_class("qp-muted");
    c_sc.set_size_request(116, -1);
    c_sc.set_halign(Align::Start);
    let c_act = Label::new(Some(tr(locale, "macro.col_actions")));
    c_act.add_css_class("qp-muted");
    c_act.set_size_request(176, -1);
    c_act.set_halign(Align::End);
    col_hdr.append(&star_spacer);
    col_hdr.append(&c_name);
    col_hdr.append(&c_sc);
    col_hdr.append(&c_act);
    root.append(&col_hdr);
    root.append(&Separator::new(Orientation::Horizontal));

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let list_box = GtkBox::new(Orientation::Vertical, 4);
    scroll.set_child(Some(&list_box));
    root.append(&scroll);

    let rebuild_slot: RebuildSlot = Rc::new(RefCell::new(None));
    let alive = Rc::new(Cell::new(true));

    let rebuild: Rc<dyn Fn()> = {
        let state = Arc::clone(&state);
        let list_box = list_box.clone();
        let win_w = win.clone();
        let rec_btn = rec_btn.clone();
        let export_btn = export_btn.clone();
        let rs = Rc::clone(&rebuild_slot);
        Rc::new(move || {
            while let Some(c) = list_box.first_child() {
                list_box.remove(&c);
            }
            let (scripts, lookup, recording, play_status) = {
                let st = state.lock();
                let h = st.active_input_handle();
                let rec = h.as_ref().is_some_and(|ih| ih.is_macro_recording());
                let ps = h.as_ref().map(|ih| ih.macro_status()).unwrap_or_default();
                (
                    st.macro_library.scripts().to_vec(),
                    st.macro_library.map_by_lowercase_name(),
                    rec,
                    ps,
                )
            };
            let is_playing_any = play_status.state != PlaybackState::Idle;
            rec_btn.set_label(tr(
                locale,
                if recording {
                    "macro.stop_recording"
                } else {
                    "macro.record_new"
                },
            ));
            rec_btn.remove_css_class("qp-btn-primary");
            rec_btn.remove_css_class("qp-btn-danger");
            rec_btn.add_css_class(if recording {
                "qp-btn-danger"
            } else {
                "qp-btn-primary"
            });
            rec_btn.set_sensitive(!is_playing_any);
            export_btn.set_sensitive(!scripts.is_empty());

            if scripts.is_empty() {
                let empty = Label::new(Some(tr(locale, "macro.empty")));
                empty.add_css_class("qp-muted");
                empty.set_margin_top(60);
                list_box.append(&empty);
                return;
            }

            let rs_cb = Rc::clone(&rs);
            let refresh_cb = move || {
                if let Some(ref f) = *rs_cb.borrow() {
                    f();
                }
            };

            for (idx, script) in scripts.iter().enumerate() {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.add_css_class(if idx % 2 == 0 {
                    "qp-row-even"
                } else {
                    "qp-row-odd"
                });

                // Bookmark star toggle (max 5).
                let star_btn = Button::with_label(if script.bookmarked { "★" } else { "☆" });
                star_btn.add_css_class("qp-btn-ghost");
                star_btn.set_size_request(34, -1);
                star_btn.set_tooltip_text(Some(tr(locale, "macro.bookmark_limit")));
                {
                    let st_bm = Arc::clone(&state);
                    let script_bm = script.clone();
                    let rf = refresh_cb.clone();
                    star_btn.connect_clicked(move |_| {
                        let mut updated = script_bm.clone();
                        let mut st = st_bm.lock();
                        if !updated.bookmarked {
                            let count = st
                                .macro_library
                                .scripts()
                                .iter()
                                .filter(|m| m.bookmarked)
                                .count();
                            if count >= MAX_BOOKMARKED_MACROS {
                                st.toast(tr(locale, "macro.bookmark_limit"), true);
                                return;
                            }
                        }
                        updated.bookmarked = !updated.bookmarked;
                        if let Err(err) = st.macro_library.save(updated) {
                            st.toast(err.to_string(), true);
                            return;
                        }
                        drop(st);
                        rf();
                    });
                }

                let name_col = GtkBox::new(Orientation::Vertical, 2);
                name_col.set_hexpand(true);
                let name_row = GtkBox::new(Orientation::Horizontal, 6);
                let name_lbl = Label::new(Some(&script.name));
                name_lbl.set_halign(Align::Start);
                name_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                name_row.append(&name_lbl);
                if script.settings.run_on_instance_start {
                    let badge = Label::new(Some(tr(locale, "macro.auto_run")));
                    badge.add_css_class("qp-key-badge");
                    name_row.append(&badge);
                }
                if script.kind == MacroKind::Composite {
                    let badge = Label::new(Some(tr(locale, "macro.merge_title")));
                    badge.add_css_class("qp-key-badge");
                    name_row.append(&badge);
                }
                name_col.append(&name_row);

                let dur_ms = compute_duration_ms(script, &lookup);
                let meta_lbl = Label::new(Some(&format!(
                    "{} · {}",
                    format_mm_ss_cc(dur_ms),
                    script.settings.speed.label()
                )));
                meta_lbl.add_css_class("qp-muted");
                meta_lbl.add_css_class("qp-tabular");
                meta_lbl.set_halign(Align::Start);
                name_col.append(&meta_lbl);

                let sc_lbl = Label::new(Some(
                    &script
                        .shortcut_key
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|k| format!("Ctrl+Alt+{k}"))
                        .unwrap_or_else(|| tr(locale, "shortcut.unbound").to_string()),
                ));
                sc_lbl.add_css_class("qp-muted");
                sc_lbl.set_size_request(116, -1);
                sc_lbl.set_halign(Align::Start);

                let actions = GtkBox::new(Orientation::Horizontal, 4);
                actions.set_size_request(176, -1);
                actions.set_halign(Align::End);
                let is_this_active =
                    play_status.macro_id.as_deref() == Some(script.id.as_str()) && is_playing_any;
                let is_this_paused = is_this_active && play_status.state == PlaybackState::Paused;

                if is_this_active {
                    let pause_btn = Button::new();
                    pause_btn.add_css_class("qp-btn-secondary");
                    pause_btn.set_child(Some(&icon_image(
                        if is_this_paused { "play" } else { "pause" },
                        14,
                    )));
                    pause_btn.set_tooltip_text(Some(tr(
                        locale,
                        if is_this_paused {
                            "common.resume"
                        } else {
                            "common.pause"
                        },
                    )));
                    let st_pr = Arc::clone(&state);
                    let rf = refresh_cb.clone();
                    pause_btn.connect_clicked(move |_| {
                        if let Some(h) = st_pr.lock().active_input_handle() {
                            let res = if is_this_paused {
                                h.resume_macro_playback()
                            } else {
                                h.pause_macro_playback()
                            };
                            if let Err(err) = res {
                                st_pr.lock().toast(err.to_string(), true);
                            } else {
                                st_pr.lock().emit(UiEvent::MacroStateChanged);
                            }
                        }
                        rf();
                    });

                    let stop_btn = Button::new();
                    stop_btn.add_css_class("qp-btn-danger");
                    stop_btn.set_child(Some(&icon_image("stop", 14)));
                    stop_btn.set_tooltip_text(Some(tr(locale, "common.stop")));
                    let st_sp = Arc::clone(&state);
                    let rf2 = refresh_cb.clone();
                    stop_btn.connect_clicked(move |_| {
                        if let Some(h) = st_sp.lock().active_input_handle() {
                            if let Err(err) = h.stop_macro_playback() {
                                st_sp.lock().toast(err.to_string(), true);
                            } else {
                                st_sp.lock().emit(UiEvent::MacroStateChanged);
                            }
                        }
                        rf2();
                    });
                    actions.append(&pause_btn);
                    actions.append(&stop_btn);
                } else {
                    let play_btn = Button::new();
                    play_btn.add_css_class("qp-btn-ghost");
                    play_btn.set_child(Some(&icon_image("play", 14)));
                    play_btn.set_sensitive(!recording && !is_playing_any);
                    play_btn.set_tooltip_text(Some(tr(locale, "common.start")));
                    let st_pl = Arc::clone(&state);
                    let sc_pl = script.clone();
                    let rf = refresh_cb.clone();
                    play_btn.connect_clicked(move |_| {
                        let st = st_pl.lock();
                        let Some(h) = st.active_input_handle() else {
                            st.toast(tr(locale, "install.err_guest_not_ready"), true);
                            return;
                        };
                        let lib = st.macro_library.map_by_lowercase_name();
                        match h.start_macro_playback(sc_pl.clone(), lib) {
                            Ok(()) => st.emit(UiEvent::MacroStateChanged),
                            Err(err) => {
                                warn!(?err, "macro playback start failed");
                                st.toast(tr(locale, "macro.single_active_err"), true);
                            }
                        }
                        drop(st);
                        rf();
                    });
                    actions.append(&play_btn);
                }

                let gear_btn = Button::new();
                gear_btn.add_css_class("qp-btn-ghost");
                gear_btn.set_child(Some(&icon_image("settings", 14)));
                gear_btn.set_tooltip_text(Some(tr(locale, "macro.settings_title")));
                gear_btn.set_sensitive(!recording && !is_this_active);
                {
                    let win_s = win_w.clone();
                    let st_s = Arc::clone(&state);
                    let sc_s = script.clone();
                    let rf = refresh_cb.clone();
                    gear_btn.connect_clicked(move |_| {
                        show_macro_settings_dialog(&win_s, Arc::clone(&st_s), sc_s.clone(), rf.clone());
                    });
                }

                let ren_btn = Button::new();
                ren_btn.add_css_class("qp-btn-ghost");
                ren_btn.set_child(Some(&icon_image("edit", 14)));
                ren_btn.set_tooltip_text(Some(tr(locale, "common.rename")));
                ren_btn.set_sensitive(!recording && !is_this_active);
                {
                    let win_rn = win_w.clone();
                    let st_rn = Arc::clone(&state);
                    let old_name = script.name.clone();
                    let rf = refresh_cb.clone();
                    ren_btn.connect_clicked(move |_| {
                        let st_sub = Arc::clone(&st_rn);
                        let old_sub = old_name.clone();
                        let rf_sub = rf.clone();
                        show_text_prompt_dialog(
                            &win_rn,
                            locale,
                            tr(locale, "common.rename"),
                            &old_name,
                            tr(locale, "common.save"),
                            move |new_name| {
                                let mut st = st_sub.lock();
                                st.macro_library
                                    .rename(&old_sub, &new_name)
                                    .map_err(|e| e.to_string())?;
                                drop(st);
                                rf_sub();
                                Ok(())
                            },
                        );
                    });
                }

                let exp_one = Button::new();
                exp_one.add_css_class("qp-btn-ghost");
                exp_one.set_child(Some(&icon_image("download", 14)));
                exp_one.set_tooltip_text(Some(tr(locale, "common.export")));
                {
                    let win_ex = win_w.clone();
                    let st_ex = Arc::clone(&state);
                    let m_name = script.name.clone();
                    exp_one.connect_clicked(move |_| {
                        let dlg = FileDialog::new();
                        let st_cb = Arc::clone(&st_ex);
                        let name_cb = m_name.clone();
                        dlg.select_folder(Some(&win_ex), gio::Cancellable::NONE, move |res| {
                            if let Ok(folder) = res {
                                if let Some(dir) = folder.path() {
                                    let st = st_cb.lock();
                                    match st.macro_library.export(&[name_cb.as_str()], &dir) {
                                        Ok(files) => st.toast(
                                            tr_fmt(
                                                locale,
                                                "toast.exported_files",
                                                &[("count", &files.len().to_string())],
                                            ),
                                            false,
                                        ),
                                        Err(err) => st.toast(err.to_string(), true),
                                    }
                                }
                            }
                        });
                    });
                }

                let del_btn = Button::new();
                del_btn.add_css_class("qp-btn-ghost");
                del_btn.set_child(Some(&icon_image("trash", 14)));
                del_btn.set_tooltip_text(Some(tr(locale, "common.delete")));
                del_btn.set_sensitive(!recording && !is_this_active);
                {
                    let win_dl = win_w.clone();
                    let st_dl = Arc::clone(&state);
                    let m_name = script.name.clone();
                    let is_used_by_parent = scripts.iter().any(|p| {
                        p.kind == MacroKind::Composite
                            && p.segments
                                .iter()
                                .any(|seg| seg.macro_names.iter().any(|n| n.eq_ignore_ascii_case(&m_name)))
                    });
                    let rf = refresh_cb.clone();
                    del_btn.connect_clicked(move |_| {
                        let body = if is_used_by_parent {
                            tr(locale, "macro.delete_dependent").to_string()
                        } else {
                            tr_fmt(locale, "macro.delete_confirm", &[("name", &m_name)])
                        };
                        let confirm_lbl = tr(
                            locale,
                            if is_used_by_parent {
                                "macro.delete_anyway"
                            } else {
                                "common.delete"
                            },
                        );
                        let st_sub = Arc::clone(&st_dl);
                        let n_sub = m_name.clone();
                        let rf_sub = rf.clone();
                        show_confirm_dialog(
                            &win_dl,
                            locale,
                            tr(locale, "common.delete"),
                            &body,
                            confirm_lbl,
                            true,
                            move || {
                                let mut st = st_sub.lock();
                                if let Err(err) = st.macro_library.delete(&n_sub) {
                                    st.toast(err.to_string(), true);
                                    return;
                                }
                                drop(st);
                                rf_sub();
                            },
                        );
                    });
                }

                actions.append(&gear_btn);
                actions.append(&ren_btn);
                actions.append(&exp_one);
                actions.append(&del_btn);

                row.append(&star_btn);
                row.append(&name_col);
                row.append(&sc_lbl);
                row.append(&actions);
                list_box.append(&row);
            }
        })
    };

    *rebuild_slot.borrow_mut() = Some(Rc::clone(&rebuild));

    // Record / Stop recording button.
    {
        let st_r = Arc::clone(&state);
        let win_r = win.clone();
        let rb = Rc::clone(&rebuild);
        rec_btn.connect_clicked(move |_| {
            let mut st = st_r.lock();
            let Some(h) = st.active_input_handle() else {
                st.toast(tr(locale, "install.err_guest_not_ready"), true);
                return;
            };
            if h.is_macro_recording() {
                match h.stop_macro_recording() {
                    Ok(Some(events)) if !events.is_empty() => {
                        match st.macro_library.create_recorded(events) {
                            Ok(_) => st.emit(UiEvent::MacroStateChanged),
                            Err(err) => st.toast(err.to_string(), true),
                        }
                    }
                    Ok(_) => st.toast(tr(locale, "macro.empty_recording_err"), true),
                    Err(err) => st.toast(err.to_string(), true),
                }
                drop(st);
                rb();
            } else {
                if let Err(err) = h.start_macro_recording() {
                    st.toast(err.to_string(), true);
                    return;
                }
                st.emit(UiEvent::MacroStateChanged);
                drop(st);
                // Focus guest viewport by closing/hiding the manager while recording.
                win_r.close();
            }
        });
    }

    // Merge Composer button.
    {
        let win_m = win.clone();
        let st_m = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        merge_btn.connect_clicked(move |_| {
            let rb_c = Rc::clone(&rb);
            show_merge_composer_dialog(&win_m, Arc::clone(&st_m), move || rb_c());
        });
    }

    // Import button.
    {
        let win_i = win.clone();
        let st_i = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        import_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let filter = FileFilter::new();
            filter.add_pattern("*.json");
            let filters = gio::ListStore::new::<FileFilter>();
            filters.append(&filter);
            dlg.set_filters(Some(&filters));
            let st_cb = Arc::clone(&st_i);
            let win_cb = win_i.clone();
            let rb_cb = Rc::clone(&rb);
            dlg.open(Some(&win_i), gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else { return };
                let Some(path) = file.path() else { return };
                // Check if composite before importing.
                let is_comp = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|txt| serde_json::from_str::<MacroScript>(&txt).ok())
                    .is_some_and(|doc| doc.kind == MacroKind::Composite);

                if is_comp {
                    let st_all = Arc::clone(&st_cb);
                    let p_all = path.clone();
                    let rb_all = Rc::clone(&rb_cb);
                    show_confirm_dialog(
                        &win_cb,
                        locale,
                        tr(locale, "macro.import_title"),
                        tr(locale, "macro.import_composite"),
                        tr(locale, "macro.import_all"),
                        false,
                        move || {
                            let mut st = st_all.lock();
                            match st.macro_library.import(
                                &p_all,
                                ImportConflictPolicy::RenameAuto,
                                CompositeImportPolicy::ImportAll,
                            ) {
                                Ok(_) => st.toast(tr(locale, "common.saved"), false),
                                Err(err) => st.toast(err.to_string(), true),
                            }
                            drop(st);
                            rb_all();
                        },
                    );
                } else {
                    let mut st = st_cb.lock();
                    match st.macro_library.import(
                        &path,
                        ImportConflictPolicy::RenameAuto,
                        CompositeImportPolicy::ImportAll,
                    ) {
                        Ok(_) => st.toast(tr(locale, "common.saved"), false),
                        Err(err) => st.toast(err.to_string(), true),
                    }
                    drop(st);
                    rb_cb();
                }
            });
        });
    }

    // Export all button.
    {
        let win_e = win.clone();
        let st_e = Arc::clone(&state);
        export_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let st_cb = Arc::clone(&st_e);
            dlg.select_folder(Some(&win_e), gio::Cancellable::NONE, move |res| {
                let Ok(folder) = res else { return };
                let Some(dir) = folder.path() else { return };
                let st = st_cb.lock();
                let names: Vec<String> = st
                    .macro_library
                    .scripts()
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                if names.is_empty() {
                    st.toast(tr(locale, "macro.export_empty_err"), true);
                    return;
                }
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                match st.macro_library.export(&refs, &dir) {
                    Ok(files) => st.toast(
                        tr_fmt(
                            locale,
                            "toast.exported_files",
                            &[("count", &files.len().to_string())],
                        ),
                        false,
                    ),
                    Err(err) => st.toast(err.to_string(), true),
                }
            });
        });
    }

    // Open macros folder button.
    {
        let st_f = Arc::clone(&state);
        folder_btn.connect_clicked(move |_| {
            let dir = st_f.lock().macro_library.dir().to_path_buf();
            if let Err(err) = std::fs::create_dir_all(&dir) {
                warn!(?err, "failed to create macros dir");
                return;
            }
            if let Err(err) = open::that(&dir) {
                warn!(?err, "failed to open macros dir");
            }
        });
    }

    // Refresh playback status periodically while this window stays open.
    {
        let alive_c = Rc::clone(&alive);
        win.connect_close_request(move |_| {
            alive_c.set(false);
            glib::Propagation::Proceed
        });
    }
    {
        let alive_t = Rc::clone(&alive);
        let rb_t = Rc::clone(&rebuild);
        let st_t = Arc::clone(&state);
        let last_state = Rc::new(Cell::new(PlaybackState::Idle));
        glib::timeout_add_local(Duration::from_millis(250), move || {
            if !alive_t.get() {
                return glib::ControlFlow::Break;
            }
            let cur = st_t
                .lock()
                .active_input_handle()
                .map(|h| h.macro_status().state)
                .unwrap_or(PlaybackState::Idle);
            if cur != last_state.get() {
                last_state.set(cur);
                rb_t();
            }
            glib::ControlFlow::Continue
        });
    }

    rebuild();
    win.set_child(Some(&root));
    win.present();
}

fn show_macro_settings_dialog(
    parent: &Window,
    state: AppState,
    script: MacroScript,
    on_saved: impl Fn() + 'static,
) {
    let locale = state.lock().locale();
    let win = make_modal_window(
        parent,
        &format!("{} — {}", tr(locale, "macro.settings_title"), script.name),
        520,
        -1,
        false,
    );
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let r_count = CheckButton::with_label(tr(locale, "macro.loop_count"));
    let r_dur = CheckButton::with_label(tr(locale, "macro.loop_duration"));
    r_dur.set_group(Some(&r_count));
    let r_inf = CheckButton::with_label(tr(locale, "macro.loop_infinite"));
    r_inf.set_group(Some(&r_count));
    match script.settings.loop_mode {
        MacroLoopMode::Count => r_count.set_active(true),
        MacroLoopMode::Duration => r_dur.set_active(true),
        MacroLoopMode::Infinite => r_inf.set_active(true),
    }

    let count_spin = SpinButton::with_range(1.0, 9999.0, 1.0);
    count_spin.set_value(script.settings.loop_count.max(1) as f64);
    let count_row = GtkBox::new(Orientation::Horizontal, 10);
    r_count.set_hexpand(true);
    count_row.append(&r_count);
    count_row.append(&count_spin);

    let hh_spin = SpinButton::with_range(0.0, 99.0, 1.0);
    let mm_spin = SpinButton::with_range(0.0, 59.0, 1.0);
    let ss_spin = SpinButton::with_range(0.0, 59.0, 1.0);
    hh_spin.set_value((script.settings.duration_seconds / 3600) as f64);
    mm_spin.set_value(((script.settings.duration_seconds % 3600) / 60) as f64);
    ss_spin.set_value((script.settings.duration_seconds % 60) as f64);
    let dur_row = GtkBox::new(Orientation::Horizontal, 6);
    r_dur.set_hexpand(true);
    dur_row.append(&r_dur);
    dur_row.append(&hh_spin);
    dur_row.append(&Label::new(Some(":")));
    dur_row.append(&mm_spin);
    dur_row.append(&Label::new(Some(":")));
    dur_row.append(&ss_spin);

    root.append(&count_row);
    root.append(&dur_row);
    root.append(&r_inf);
    root.append(&Separator::new(Orientation::Horizontal));

    let grid = Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(10);

    let int_lbl = Label::new(Some(tr(locale, "macro.loop_interval")));
    int_lbl.set_halign(Align::Start);
    let int_spin = SpinButton::with_range(0.0, 86_400.0, 1.0);
    int_spin.set_value(script.settings.loop_interval_seconds as f64);

    let speed_lbl = Label::new(Some(tr(locale, "macro.speed")));
    speed_lbl.set_halign(Align::Start);
    let speed_labels: Vec<String> = MacroSpeed::ALL.iter().map(|s| s.label()).collect();
    let speed_refs: Vec<&str> = speed_labels.iter().map(String::as_str).collect();
    let speed_dd = DropDown::new(Some(StringList::new(&speed_refs)), gtk4::Expression::NONE);
    let initial_speed_idx = MacroSpeed::ALL
        .iter()
        .position(|s| *s == script.settings.speed)
        .unwrap_or(0) as u32;
    speed_dd.set_selected(initial_speed_idx);

    let sc_lbl = Label::new(Some(tr(locale, "macro.col_shortcut")));
    sc_lbl.set_halign(Align::Start);
    let sc_box = GtkBox::new(Orientation::Horizontal, 6);
    let prefix = Label::new(Some("Ctrl + Alt +"));
    prefix.add_css_class("qp-muted");
    let sc_entry = Entry::new();
    sc_entry.add_css_class("qp-input");
    sc_entry.set_width_chars(8);
    if let Some(ref k) = script.shortcut_key {
        sc_entry.set_text(k);
    }
    let sc_clear = Button::new();
    sc_clear.add_css_class("qp-btn-ghost");
    sc_clear.set_child(Some(&icon_image("win-close", 12)));
    sc_box.append(&prefix);
    sc_box.append(&sc_entry);
    sc_box.append(&sc_clear);

    // Live capture on key press inside shortcut entry (rejects forbidden keys via library validation).
    let sc_key = EventControllerKey::new();
    let sc_entry_k = sc_entry.clone();
    sc_key.connect_key_pressed(move |_, keyval, keycode, _| {
        if let Some(tok) = gdk_event_to_canonical(keycode, keyval.into_glib()) {
            sc_entry_k.set_text(tok);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    sc_entry.add_controller(sc_key);
    let sc_entry_cl = sc_entry.clone();
    sc_clear.connect_clicked(move |_| sc_entry_cl.set_text(""));

    grid.attach(&int_lbl, 0, 0, 1, 1);
    grid.attach(&int_spin, 1, 0, 1, 1);
    grid.attach(&speed_lbl, 0, 1, 1, 1);
    grid.attach(&speed_dd, 1, 1, 1, 1);
    grid.attach(&sc_lbl, 0, 2, 1, 1);
    grid.attach(&sc_box, 1, 2, 1, 1);
    root.append(&grid);

    let auto_cb = CheckButton::with_label(tr(locale, "macro.auto_run"));
    auto_cb.set_active(script.settings.run_on_instance_start);
    let hide_cb = CheckButton::with_label(tr(locale, "macro.hide_on_finish"));
    hide_cb.set_active(script.settings.hide_manager_on_finish);
    let restart_row = GtkBox::new(Orientation::Horizontal, 8);
    let restart_cb = CheckButton::with_label(tr(locale, "macro.restart_after"));
    restart_cb.set_active(script.settings.restart_instance_enabled);
    restart_cb.set_hexpand(true);
    let restart_spin = SpinButton::with_range(1.0, 1440.0, 1.0);
    restart_spin.set_value(script.settings.restart_after_minutes.max(1) as f64);
    restart_row.append(&restart_cb);
    restart_row.append(&restart_spin);

    root.append(&auto_cb);
    root.append(&hide_cb);
    root.append(&restart_row);

    let err_lbl = Label::new(None);
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_wrap(true);
    err_lbl.set_visible(false);
    root.append(&err_lbl);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let save_btn = Button::with_label(tr(locale, "common.save"));
    save_btn.add_css_class("qp-btn-primary");
    footer.append(&cancel_btn);
    footer.append(&save_btn);
    root.append(&footer);

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());

    let win_s = win.clone();
    save_btn.connect_clicked(move |_| {
        let loop_mode = if r_dur.is_active() {
            MacroLoopMode::Duration
        } else if r_inf.is_active() {
            MacroLoopMode::Infinite
        } else {
            MacroLoopMode::Count
        };
        let duration_seconds =
            (hh_spin.value() as u32) * 3600 + (mm_spin.value() as u32) * 60 + (ss_spin.value() as u32);
        let speed = MacroSpeed::ALL
            .get(speed_dd.selected() as usize)
            .copied()
            .unwrap_or_else(MacroSpeed::one);
        let settings = MacroSettings {
            loop_mode,
            loop_count: count_spin.value() as u32,
            duration_seconds,
            loop_interval_seconds: int_spin.value() as u32,
            speed,
            run_on_instance_start: auto_cb.is_active(),
            hide_manager_on_finish: hide_cb.is_active(),
            restart_instance_enabled: restart_cb.is_active(),
            restart_after_minutes: restart_spin.value() as u32,
        };
        if let Err(err) = validate_macro_settings(&settings) {
            let key = match err {
                qp_core::macro_model::MacroError::LoopCountZero => "macro.loop_zero_err",
                qp_core::macro_model::MacroError::DurationZero => "macro.duration_zero_err",
                qp_core::macro_model::MacroError::RestartIntervalZero => "macro.restart_zero_err",
                _ => "macro.name_invalid",
            };
            err_lbl.set_text(tr(locale, key));
            err_lbl.set_visible(true);
            return;
        }

        let sc_raw = sc_entry.text().trim().to_string();
        let mut st = state.lock();
        let global_ca: Vec<String> = qp_core::config::ShortcutAction::ALL
            .iter()
            .filter_map(|a| {
                let b = st.shortcuts.effective_binding(*a);
                let low = b.to_ascii_lowercase();
                if low.contains("ctrl") && low.contains("alt") {
                    b.split('+').next_back().map(|s| s.trim().to_string())
                } else {
                    None
                }
            })
            .collect();
        let global_refs: Vec<&str> = global_ca.iter().map(String::as_str).collect();
        if let Err(err) = st
            .macro_library
            .check_shortcut_collision(&sc_raw, Some(&script.name), &global_refs)
        {
            debug!(?err, key = %sc_raw, "macro shortcut rejected");
            err_lbl.set_text(tr(locale, "macro.shortcut_in_use"));
            err_lbl.set_visible(true);
            return;
        }

        let mut updated = script.clone();
        updated.settings = settings;
        updated.shortcut_key = (!sc_raw.is_empty()).then_some(sc_raw);
        if let Err(err) = st.macro_library.save(updated) {
            err_lbl.set_text(&err.to_string());
            err_lbl.set_visible(true);
            return;
        }
        drop(st);
        on_saved();
        win_s.close();
    });

    win.set_child(Some(&root));
    win.present();
}

fn show_merge_composer_dialog(
    parent: &Window,
    state: AppState,
    on_saved: impl Fn() + 'static,
) {
    let (locale, available) = {
        let st = state.lock();
        (st.locale(), st.macro_library.scripts().to_vec())
    };
    let win = make_modal_window(parent, tr(locale, "macro.merge_title"), 720, 520, true);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(16);

    let name_row = GtkBox::new(Orientation::Horizontal, 10);
    let name_lbl = Label::new(Some(tr(locale, "macro.col_name")));
    let name_entry = Entry::new();
    name_entry.add_css_class("qp-input");
    name_entry.set_hexpand(true);
    name_row.append(&name_lbl);
    name_row.append(&name_entry);
    root.append(&name_row);

    let panes = GtkBox::new(Orientation::Horizontal, 14);
    panes.set_vexpand(true);

    // Left pane: available macros.
    let left = GtkBox::new(Orientation::Vertical, 6);
    left.set_size_request(240, -1);
    let left_hdr = Label::new(Some(tr(locale, "macro.merge_available")));
    left_hdr.add_css_class("qp-section-heading");
    left_hdr.set_halign(Align::Start);
    left.append(&left_hdr);
    let left_scroll = ScrolledWindow::new();
    left_scroll.set_vexpand(true);
    let left_list = GtkBox::new(Orientation::Vertical, 4);
    left_scroll.set_child(Some(&left_list));
    left.append(&left_scroll);

    // Right pane: reorderable selected segments.
    let right = GtkBox::new(Orientation::Vertical, 6);
    right.set_hexpand(true);
    let right_hdr = Label::new(Some(tr(locale, "macro.merge_selected")));
    right_hdr.add_css_class("qp-section-heading");
    right_hdr.set_halign(Align::Start);
    right.append(&right_hdr);
    let right_scroll = ScrolledWindow::new();
    right_scroll.set_vexpand(true);
    let seg_list = GtkBox::new(Orientation::Vertical, 6);
    right_scroll.set_child(Some(&seg_list));
    right.append(&right_scroll);

    panes.append(&left);
    panes.append(&Separator::new(Orientation::Vertical));
    panes.append(&right);
    root.append(&panes);

    let segments: Rc<RefCell<Vec<CompositeSegment>>> = Rc::new(RefCell::new(Vec::new()));
    let rebuild_slot: RebuildSlot = Rc::new(RefCell::new(None));

    let rebuild_segs: Rc<dyn Fn()> = {
        let seg_list = seg_list.clone();
        let segments = Rc::clone(&segments);
        let rs = Rc::clone(&rebuild_slot);
        Rc::new(move || {
            while let Some(c) = seg_list.first_child() {
                seg_list.remove(&c);
            }
            let list = segments.borrow().clone();
            if list.is_empty() {
                let hint = Label::new(Some(tr(locale, "macro.merge_empty_hint")));
                hint.add_css_class("qp-muted");
                hint.set_wrap(true);
                hint.set_margin_top(40);
                seg_list.append(&hint);
                return;
            }
            let total = list.len();
            for (idx, seg) in list.into_iter().enumerate() {
                let card = GtkBox::new(Orientation::Vertical, 6);
                card.add_css_class("qp-card");

                let top = GtkBox::new(Orientation::Horizontal, 6);
                let title = Label::new(Some(&seg.macro_names.join(" + ")));
                title.set_hexpand(true);
                title.set_halign(Align::Start);

                let up = Button::with_label("↑");
                up.add_css_class("qp-btn-ghost");
                up.set_sensitive(idx > 0);
                {
                    let segs_u = Rc::clone(&segments);
                    let rs_u = Rc::clone(&rs);
                    up.connect_clicked(move |_| {
                        segs_u.borrow_mut().swap(idx - 1, idx);
                        if let Some(ref f) = *rs_u.borrow() {
                            f();
                        }
                    });
                }
                let down = Button::with_label("↓");
                down.add_css_class("qp-btn-ghost");
                down.set_sensitive(idx + 1 < total);
                {
                    let segs_d = Rc::clone(&segments);
                    let rs_d = Rc::clone(&rs);
                    down.connect_clicked(move |_| {
                        segs_d.borrow_mut().swap(idx, idx + 1);
                        if let Some(ref f) = *rs_d.borrow() {
                            f();
                        }
                    });
                }
                let rm = Button::new();
                rm.add_css_class("qp-btn-ghost");
                rm.set_child(Some(&icon_image("trash", 14)));
                {
                    let segs_r = Rc::clone(&segments);
                    let rs_r = Rc::clone(&rs);
                    rm.connect_clicked(move |_| {
                        segs_r.borrow_mut().remove(idx);
                        if let Some(ref f) = *rs_r.borrow() {
                            f();
                        }
                    });
                }
                top.append(&title);
                top.append(&up);
                top.append(&down);
                top.append(&rm);
                card.append(&top);

                let opts = GtkBox::new(Orientation::Horizontal, 8);
                let loop_s = SpinButton::with_range(1.0, 999.0, 1.0);
                loop_s.set_value(seg.loop_count as f64);
                loop_s.set_tooltip_text(Some(tr(locale, "macro.loop_count")));
                let delay_s = SpinButton::with_range(0.0, 3600.0, 1.0);
                delay_s.set_value(seg.delay_next_seconds as f64);
                delay_s.set_tooltip_text(Some(tr(locale, "macro.merge_delay_next")));
                let spd_labels: Vec<String> = MacroSpeed::ALL.iter().map(|s| s.label()).collect();
                let spd_refs: Vec<&str> = spd_labels.iter().map(String::as_str).collect();
                let spd_dd = DropDown::new(Some(StringList::new(&spd_refs)), gtk4::Expression::NONE);
                spd_dd.set_selected(
                    MacroSpeed::ALL
                        .iter()
                        .position(|s| *s == seg.speed)
                        .unwrap_or(0) as u32,
                );

                {
                    let segs_l = Rc::clone(&segments);
                    loop_s.connect_value_changed(move |sb| {
                        if let Some(item) = segs_l.borrow_mut().get_mut(idx) {
                            item.loop_count = sb.value() as u32;
                        }
                    });
                }
                {
                    let segs_d = Rc::clone(&segments);
                    delay_s.connect_value_changed(move |sb| {
                        if let Some(item) = segs_d.borrow_mut().get_mut(idx) {
                            item.delay_next_seconds = sb.value() as u32;
                        }
                    });
                }
                {
                    let segs_sp = Rc::clone(&segments);
                    spd_dd.connect_selected_notify(move |dd| {
                        if let Some(item) = segs_sp.borrow_mut().get_mut(idx) {
                            if let Some(&sp) = MacroSpeed::ALL.get(dd.selected() as usize) {
                                item.speed = sp;
                            }
                        }
                    });
                }

                opts.append(&Label::new(Some("×")));
                opts.append(&loop_s);
                opts.append(&Label::new(Some("s:")));
                opts.append(&delay_s);
                opts.append(&spd_dd);
                card.append(&opts);
                seg_list.append(&card);
            }
        })
    };
    *rebuild_slot.borrow_mut() = Some(Rc::clone(&rebuild_segs));

    for (idx, m) in available.into_iter().enumerate() {
        let row = GtkBox::new(Orientation::Horizontal, 6);
        row.add_css_class(if idx % 2 == 0 {
            "qp-row-even"
        } else {
            "qp-row-odd"
        });
        let lbl = Label::new(Some(&m.name));
        lbl.set_hexpand(true);
        lbl.set_halign(Align::Start);
        lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        let add = Button::new();
        add.add_css_class("qp-btn-ghost");
        add.set_child(Some(&icon_image("plus", 14)));
        let segs_a = Rc::clone(&segments);
        let rs_a = Rc::clone(&rebuild_slot);
        let m_name = m.name;
        add.connect_clicked(move |_| {
            let mut list = segs_a.borrow_mut();
            let order = list.len();
            list.push(CompositeSegment {
                order_index: order,
                macro_names: vec![m_name.clone()],
                loop_count: 1,
                loop_interval_seconds: 0,
                delay_next_seconds: 0,
                speed: MacroSpeed::one(),
            });
            drop(list);
            if let Some(ref f) = *rs_a.borrow() {
                f();
            }
        });
        row.append(&lbl);
        row.append(&add);
        left_list.append(&row);
    }

    let err_lbl = Label::new(None);
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_visible(false);
    root.append(&err_lbl);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let flatten_btn = Button::with_label(tr(locale, "macro.merge_unify"));
    flatten_btn.add_css_class("qp-btn-secondary");
    let save_btn = Button::with_label(tr(locale, "common.save"));
    save_btn.add_css_class("qp-btn-primary");
    footer.append(&cancel_btn);
    footer.append(&spacer);
    footer.append(&flatten_btn);
    footer.append(&save_btn);
    root.append(&footer);

    let on_saved_rc = Rc::new(on_saved);
    let commit = {
        let state = Arc::clone(&state);
        let name_entry = name_entry.clone();
        let segments = Rc::clone(&segments);
        let err_lbl = err_lbl.clone();
        let win = win.clone();
        let on_saved_rc = Rc::clone(&on_saved_rc);
        Rc::new(move |flatten: bool| {
            let name = name_entry.text().trim().to_string();
            let mut segs = segments.borrow().clone();
            if segs.is_empty() {
                err_lbl.set_text(tr(locale, "macro.merge_empty_hint"));
                err_lbl.set_visible(true);
                return;
            }
            for (i, s) in segs.iter_mut().enumerate() {
                s.order_index = i;
            }
            let mut st = state.lock();
            let existing: Vec<&str> = st
                .macro_library
                .scripts()
                .iter()
                .map(|m| m.name.as_str())
                .collect();
            if let Err(err) = validate_macro_name(&name, &existing) {
                err_lbl.set_text(&err.to_string());
                err_lbl.set_visible(true);
                return;
            }
            let created = match st
                .macro_library
                .merge(&name, segs, MacroSettings::default())
            {
                Ok(m) => m,
                Err(err) => {
                    err_lbl.set_text(&err.to_string());
                    err_lbl.set_visible(true);
                    return;
                }
            };
            if flatten {
                if let Err(err) = st.macro_library.unify(&created.name) {
                    st.toast(err.to_string(), true);
                    return;
                }
            }
            drop(st);
            on_saved_rc();
            win.close();
        })
    };

    let c1 = Rc::clone(&commit);
    save_btn.connect_clicked(move |_| c1(false));
    let c2 = Rc::clone(&commit);
    flatten_btn.connect_clicked(move |_| c2(true));
    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());

    rebuild_segs();
    win.set_child(Some(&root));
    win.present();
}

fn compute_duration_ms(
    script: &MacroScript,
    lookup: &std::collections::HashMap<String, MacroScript>,
) -> u64 {
    match script.kind {
        MacroKind::Single => script.events.last().map(|e| e.timestamp_ms).unwrap_or(0),
        MacroKind::Composite => flatten_composite(script, lookup)
            .ok()
            .and_then(|evs| evs.last().map(|e| e.timestamp_ms))
            .unwrap_or(0),
    }
}
