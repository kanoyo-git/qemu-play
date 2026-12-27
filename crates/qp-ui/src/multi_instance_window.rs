//! Standalone Multi-Instance Manager window: search/filter, New/Clone instance modal (1..5),
//! Batch Start/Stop/Delete, Arrange Grid/Cascade, Optimization Preferences modal (`600x460`),
//! per-row actions (Start/Stop, Settings, Clone [disabled when running], Rename, Desktop shortcut,
//! Disk cleanup via `fallocate --dig-holes`, Backup `.tar.zst`, Delete), and global Eco Mode footer.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown, Entry, FileDialog,
    Grid, Label, Orientation, Popover, Scale, ScrolledWindow, Separator, SpinButton, StringList,
    Switch, Window,
};
use qp_core::config::{
    validate_resolution, InstanceSettings, MAX_HIGH_FPS, MAX_STANDARD_FPS, MAX_ULTRA_HIGH_FPS,
    MIN_RAM_MB,
};
use qp_core::i18n::{tr, tr_fmt};
use qp_core::models::{
    AbiMode, AndroidVersion, CpuPreset, InstanceId, InstanceState, OrientationMode, RamPreset,
    WindowArrangeLayout,
};
use qp_guest::apps::write_instance_shortcut;
use qp_input::eco::{MAX_ECO_FPS, MIN_ECO_FPS};
use qp_qemu::provision::{
    backup_userdata_tar_zst, clone_instance_disk, compact_sparse_disk, create_sparse_userdata,
    DEFAULT_USERDATA_SIZE_GB,
};
use tracing::warn;

use crate::assets::icon_image;
use crate::dialogs::{
    detect_host_limits, format_bytes, make_modal_window, show_confirm_dialog,
    show_text_prompt_dialog, RebuildSlot,
};
use crate::settings_window;
use crate::state::{AppState, AppStateInner, UiEvent};

pub fn show(parent: &ApplicationWindow, state: AppState) {
    let locale = state.lock().locale();
    let win = make_modal_window(parent, tr(locale, "mim.title"), 820, 560, true);
    let root = GtkBox::new(Orientation::Vertical, 10);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(14);

    // Header toolbar: search, New Instance, Batch dropdown, Arrange dropdown, Preferences gear.
    let toolbar = GtkBox::new(Orientation::Horizontal, 8);
    let search_entry = Entry::new();
    search_entry.add_css_class("qp-input");
    search_entry.set_placeholder_text(Some(tr(locale, "common.search")));
    search_entry.set_width_chars(20);

    let new_btn = Button::with_label(tr(locale, "mim.new_instance"));
    new_btn.add_css_class("qp-btn-primary");

    let batch_btn = Button::with_label(tr(locale, "mim.batch"));
    batch_btn.add_css_class("qp-btn-secondary");
    let batch_pop = Popover::new();
    batch_pop.add_css_class("qp-popover");
    batch_pop.set_parent(&batch_btn);
    let batch_menu = GtkBox::new(Orientation::Vertical, 2);
    let b_start = Button::with_label(tr(locale, "common.start"));
    b_start.add_css_class("qp-btn-ghost");
    let b_stop = Button::with_label(tr(locale, "common.stop"));
    b_stop.add_css_class("qp-btn-ghost");
    let b_del = Button::with_label(tr(locale, "common.delete"));
    b_del.add_css_class("qp-btn-ghost");
    batch_menu.append(&b_start);
    batch_menu.append(&b_stop);
    batch_menu.append(&b_del);
    batch_pop.set_child(Some(&batch_menu));

    let arrange_btn = Button::with_label(tr(locale, "mim.arrange"));
    arrange_btn.add_css_class("qp-btn-secondary");
    let arrange_pop = Popover::new();
    arrange_pop.add_css_class("qp-popover");
    arrange_pop.set_parent(&arrange_btn);
    let arrange_menu = GtkBox::new(Orientation::Vertical, 2);
    let arr_grid = Button::with_label(tr(locale, "mim.layout_grid"));
    arr_grid.add_css_class("qp-btn-ghost");
    let arr_diag = Button::with_label(tr(locale, "mim.layout_diagonal"));
    arr_diag.add_css_class("qp-btn-ghost");
    arrange_menu.append(&arr_grid);
    arrange_menu.append(&arr_diag);
    arrange_pop.set_child(Some(&arrange_menu));

    let prefs_btn = Button::new();
    prefs_btn.add_css_class("qp-btn-secondary");
    prefs_btn.set_child(Some(&icon_image("settings", 16)));
    prefs_btn.set_tooltip_text(Some(tr(locale, "mim.opt_title")));

    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);

    let select_all_cb = CheckButton::with_label(tr(locale, "common.select_all"));

    toolbar.append(&select_all_cb);
    toolbar.append(&search_entry);
    toolbar.append(&spacer);
    toolbar.append(&batch_btn);
    toolbar.append(&arrange_btn);
    toolbar.append(&prefs_btn);
    toolbar.append(&new_btn);
    root.append(&toolbar);
    root.append(&Separator::new(Orientation::Horizontal));

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let list_box = GtkBox::new(Orientation::Vertical, 4);
    scroll.set_child(Some(&list_box));
    root.append(&scroll);

    let shortcut_status = Label::new(None);
    shortcut_status.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    shortcut_status.set_visible(false);
    root.append(&shortcut_status);

    // Footer bar: Eco Mode toggle + FPS cap (1..30) + running count badge + Stop all.
    root.append(&Separator::new(Orientation::Horizontal));
    let footer = GtkBox::new(Orientation::Horizontal, 12);
    let (eco_on, eco_fps) = {
        let st = state.lock();
        (
            st.eco_controller.is_global_enabled(),
            st.eco_controller.global_target_fps(),
        )
    };
    let eco_lbl = Label::new(Some(tr(locale, "eco.mode")));
    let eco_sw = Switch::new();
    eco_sw.set_active(eco_on);
    let eco_spin = SpinButton::with_range(MIN_ECO_FPS as f64, MAX_ECO_FPS as f64, 1.0);
    eco_spin.set_value(eco_fps as f64);
    eco_spin.set_width_chars(3);
    eco_spin.set_hexpand(false);
    eco_spin.set_tooltip_text(Some(tr(locale, "eco.fps_hint")));
    let eco_fps_unit = Label::new(Some("FPS"));
    eco_fps_unit.add_css_class("qp-muted");
    let eco_fps_group = GtkBox::new(Orientation::Horizontal, 6);
    eco_fps_group.append(&eco_spin);
    eco_fps_group.append(&eco_fps_unit);
    let running_badge = Label::new(Some("0"));
    running_badge.add_css_class("qp-pill");
    running_badge.add_css_class("qp-tabular");
    let f_spacer = GtkBox::new(Orientation::Horizontal, 0);
    f_spacer.set_hexpand(true);
    let stop_all_btn = Button::with_label(tr(locale, "mim.stop_all"));
    stop_all_btn.add_css_class("qp-btn-danger");

    footer.append(&eco_lbl);
    footer.append(&eco_sw);
    footer.append(&eco_fps_group);
    footer.append(&running_badge);
    footer.append(&f_spacer);
    footer.append(&stop_all_btn);
    root.append(&footer);

    let selected: Rc<RefCell<HashSet<InstanceId>>> = Rc::new(RefCell::new(HashSet::new()));
    let filter_text = Rc::new(RefCell::new(String::new()));
    let rebuild_slot: RebuildSlot = Rc::new(RefCell::new(None));
    let alive = Rc::new(Cell::new(true));

    let rebuild: Rc<dyn Fn()> = {
        let state = Arc::clone(&state);
        let list_box = list_box.clone();
        let selected = Rc::clone(&selected);
        let filter_text = Rc::clone(&filter_text);
        let win_w = win.clone();
        let running_badge = running_badge.clone();
        let stop_all_btn = stop_all_btn.clone();
        let rs = Rc::clone(&rebuild_slot);
        Rc::new(move || {
            while let Some(c) = list_box.first_child() {
                list_box.remove(&c);
            }
            let (instances, states_map, running_count, paths, active_id) = {
                let st = state.lock();
                (
                    st.instances.values().cloned().collect::<Vec<_>>(),
                    st.instance_states.clone(),
                    st.running.len(),
                    st.paths.clone(),
                    st.active_instance_id.clone(),
                )
            };
            running_badge.set_text(&format!(
                "{}: {running_count}",
                tr(locale, "mim.status_running")
            ));
            stop_all_btn.set_visible(running_count > 0);

            let needle = filter_text.borrow().trim().to_ascii_lowercase();
            let visible: Vec<_> = instances
                .into_iter()
                .filter(|i| {
                    needle.is_empty()
                        || i.display_name.to_ascii_lowercase().contains(&needle)
                        || i.instance_id.as_str().to_ascii_lowercase().contains(&needle)
                })
                .collect();

            if visible.is_empty() {
                let empty = Label::new(Some(tr(locale, "mim.empty")));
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

            for (idx, inst) in visible.into_iter().enumerate() {
                let istate = states_map
                    .get(&inst.instance_id)
                    .copied()
                    .unwrap_or(InstanceState::Stopped);
                let is_running = istate == InstanceState::Running;
                let is_stopped = istate == InstanceState::Stopped;

                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.add_css_class(if idx % 2 == 0 {
                    "qp-row-even"
                } else {
                    "qp-row-odd"
                });

                let cb = CheckButton::new();
                cb.set_active(selected.borrow().contains(&inst.instance_id));
                {
                    let sel = Rc::clone(&selected);
                    let id = inst.instance_id.clone();
                    cb.connect_toggled(move |c| {
                        let mut s = sel.borrow_mut();
                        if c.is_active() {
                            s.insert(id.clone());
                        } else {
                            s.remove(&id);
                        }
                    });
                }

                let info_col = GtkBox::new(Orientation::Vertical, 2);
                info_col.set_hexpand(true);
                let top = GtkBox::new(Orientation::Horizontal, 8);
                let name_lbl = Label::new(Some(&inst.display_name));
                name_lbl.set_halign(Align::Start);
                let status_pill = Label::new(Some(tr(locale, status_i18n_key(istate))));
                status_pill.add_css_class("qp-key-badge");
                top.append(&name_lbl);
                top.append(&status_pill);
                if inst.instance_id == active_id {
                    let active = Label::new(Some(tr(locale, "mim.active")));
                    active.add_css_class("qp-pill");
                    top.append(&active);
                }

                let android_ver = api_to_android_version(inst.android_api_level);
                let summary_lbl = Label::new(Some(&format!(
                    "Android {android_ver} · {} CPU · {} MB · {}×{} · {} FPS",
                    inst.vcpu_count,
                    inst.ram_mb,
                    inst.display.width,
                    inst.display.height,
                    inst.fps_cap
                )));
                if matches!(
                    istate,
                    InstanceState::Downloading | InstanceState::Installing
                ) {
                    if let Some(label) = state.lock().provisioning.get(&inst.instance_id) {
                        summary_lbl.set_text(&format!("Android {android_ver} · {label}"));
                    }
                }
                summary_lbl.add_css_class("qp-muted");
                summary_lbl.add_css_class("qp-tabular");
                summary_lbl.set_halign(Align::Start);
                info_col.append(&top);
                info_col.append(&summary_lbl);

                // Keep selection for batch operations separate from opening a profile.
                let open_btn = Button::new();
                open_btn.add_css_class("qp-btn-ghost");
                open_btn.set_child(Some(&info_col));
                open_btn.set_hexpand(true);
                open_btn.set_cursor_from_name(Some("pointer"));
                open_btn.set_tooltip_text(Some(tr(locale, "mim.switch")));
                open_btn.set_sensitive(!matches!(istate, InstanceState::Creating | InstanceState::Deleting));
                {
                    let st = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let win = win_w.clone();
                    open_btn.connect_clicked(move |_| {
                        st.lock().activate_instance(&id);
                        win.close();
                    });
                }

                // Start / Stop button.
                let toggle_btn = Button::with_label(tr(
                    locale,
                    if is_running {
                        "common.stop"
                    } else {
                        "common.start"
                    },
                ));
                toggle_btn.add_css_class(if is_running {
                    "qp-btn-danger"
                } else {
                    "qp-btn-primary"
                });
                toggle_btn.set_size_request(86, -1);
                toggle_btn.set_sensitive(is_stopped || is_running);
                {
                    let st_t = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let name = inst.display_name.clone();
                    let win_t = win_w.clone();
                    let rf = refresh_cb.clone();
                    toggle_btn.connect_clicked(move |_| {
                        if is_running {
                            let body = tr_fmt(locale, "mim.stop_confirm", &[("name", &name)]);
                            let st_s = Arc::clone(&st_t);
                            let id_s = id.clone();
                            let rf_s = rf.clone();
                            show_confirm_dialog(
                                &win_t,
                                locale,
                                tr(locale, "common.stop"),
                                &body,
                                tr(locale, "common.stop"),
                                true,
                                move || {
                                    AppStateInner::stop_instance_async(
                                        Arc::clone(&st_s),
                                        id_s.clone(),
                                        None,
                                    );
                                    rf_s();
                                },
                            );
                        } else {
                            st_t.lock().activate_instance(&id);
                            AppStateInner::start_instance_async(Arc::clone(&st_t), id.clone());
                            win_t.close();
                        }
                    });
                }

                // Per-row Settings button.
                let set_btn = Button::new();
                set_btn.add_css_class("qp-btn-ghost");
                set_btn.set_child(Some(&icon_image("settings", 16)));
                set_btn.set_tooltip_text(Some(tr(locale, "settings.title")));
                {
                    let win_s = win_w.clone();
                    let st_s = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    set_btn.connect_clicked(move |_| {
                        settings_window::show_for_instance(&win_s, Arc::clone(&st_s), id.clone(), 0);
                    });
                }

                // Clone button (disabled with tooltip when running).
                let clone_btn = Button::new();
                clone_btn.add_css_class("qp-btn-ghost");
                clone_btn.set_child(Some(&icon_image("copy", 16)));
                clone_btn.set_sensitive(is_stopped);
                clone_btn.set_tooltip_text(Some(tr(
                    locale,
                    if is_running {
                        "mim.clone_running_err"
                    } else {
                        "mim.clone_instance"
                    },
                )));
                {
                    let win_cl = win_w.clone();
                    let st_cl = Arc::clone(&state);
                    let src_id = inst.instance_id.clone();
                    let rf = refresh_cb.clone();
                    clone_btn.connect_clicked(move |_| {
                        show_create_clone_modal(
                            &win_cl,
                            Arc::clone(&st_cl),
                            Some(src_id.clone()),
                            rf.clone(),
                        );
                    });
                }

                // Overflow menu: Rename, Create desktop shortcut, Disk cleanup, Backup, Delete.
                let more_btn = Button::new();
                more_btn.add_css_class("qp-btn-ghost");
                more_btn.set_child(Some(&icon_image("more", 16)));
                let more_pop = Popover::new();
                more_pop.add_css_class("qp-popover");
                more_pop.set_parent(&more_btn);
                let popover = more_pop.clone();
                more_btn.connect_destroy(move |_| popover.unparent());
                let menu = GtkBox::new(Orientation::Vertical, 2);

                let m_ren = Button::with_label(tr(locale, "common.rename"));
                m_ren.add_css_class("qp-btn-ghost");
                let m_sc = Button::with_label(tr(locale, "mim.create_shortcut"));
                m_sc.add_css_class("qp-btn-ghost");
                let m_clean = Button::with_label(tr(locale, "mim.disk_cleanup"));
                m_clean.add_css_class("qp-btn-ghost");
                m_clean.set_sensitive(is_stopped);
                let m_bak = Button::with_label(tr(locale, "userdata.backup"));
                m_bak.add_css_class("qp-btn-ghost");
                m_bak.set_sensitive(is_stopped);
                let m_del = Button::with_label(tr(locale, "common.delete"));
                m_del.add_css_class("qp-btn-ghost");
                m_del.set_sensitive(is_stopped && !inst.is_default);
                if inst.is_default {
                    m_del.set_tooltip_text(Some(tr(locale, "mim.cannot_delete_default")));
                }

                menu.append(&m_ren);
                menu.append(&m_sc);
                menu.append(&m_clean);
                menu.append(&m_bak);
                menu.append(&Separator::new(Orientation::Horizontal));
                menu.append(&m_del);
                more_pop.set_child(Some(&menu));
                let mp_open = more_pop.clone();
                more_btn.connect_clicked(move |_| mp_open.popup());

                // Rename action.
                {
                    let mp = more_pop.clone();
                    let win_r = win_w.clone();
                    let st_r = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let cur_name = inst.display_name.clone();
                    let rf = refresh_cb.clone();
                    m_ren.connect_clicked(move |_| {
                        mp.popdown();
                        let st_sub = Arc::clone(&st_r);
                        let id_sub = id.clone();
                        let rf_sub = rf.clone();
                        show_text_prompt_dialog(
                            &win_r,
                            locale,
                            tr(locale, "common.rename"),
                            &cur_name,
                            tr(locale, "common.save"),
                            move |new_name| {
                                let trimmed = new_name.trim().to_string();
                                if trimmed.is_empty() {
                                    return Err(tr(locale, "keymap.invalid_name_err").to_string());
                                }
                                let mut st = st_sub.lock();
                                if let Some(target) = st.instances.get_mut(&id_sub) {
                                    target.display_name = trimmed;
                                    let clone = target.clone();
                                    st.persist_instance(&clone);
                                }
                                st.emit(UiEvent::RefreshInstances);
                                drop(st);
                                rf_sub();
                                Ok(())
                            },
                        );
                    });
                }

                // Desktop shortcut action.
                {
                    let mp = more_pop.clone();
                    let status = shortcut_status.clone();
                    let id = inst.instance_id.clone();
                    let name = inst.display_name.clone();
                    m_sc.connect_clicked(move |_| {
                        mp.popdown();
                        let desktop = glib::user_special_dir(glib::UserDirectory::Desktop)
                            .unwrap_or_else(|| glib::home_dir().join("Desktop"));
                        let result = crate::assets::launcher_executable()
                            .and_then(|exe| write_instance_shortcut(&desktop, &exe, &id, &name));
                        let (style, message) = match result {
                            Ok(path) => (
                                "qp-banner-success",
                                format!("{} · {}", tr(locale, "mim.shortcut_created"), path.display()),
                            ),
                            Err(err) => ("qp-banner-error", format!("{} — {err}", desktop.display())),
                        };
                        status.set_css_classes(&[style]);
                        status.set_text(&message);
                        status.set_tooltip_text(Some(&message));
                        status.set_visible(true);
                    });
                }

                // Disk cleanup action.
                {
                    let mp = more_pop.clone();
                    let st_cl = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let disk = paths.instance_userdata_file(&id);
                    let lock_path = paths.compaction_lock();
                    m_clean.connect_clicked(move |_| {
                        mp.popdown();
                        if !disk.is_file() {
                            st_cl.lock().toast(tr(locale, "userdata.disk_cleanup_done"), false);
                            return;
                        }
                        let Some(lock_guard) = settings_window::CompactionLockGuard::acquire(&lock_path) else {
                            st_cl.lock().toast(tr(locale, "mim.disk_cleanup_busy"), true);
                            return;
                        };
                        let tx = st_cl.lock().ui_tx.clone();
                        let disk_c = disk.clone();
                        thread::Builder::new()
                            .name(format!("qp-compact-{id}"))
                            .spawn(move || {
                                let _guard = lock_guard;
                                let res = compact_sparse_disk(&disk_c);
                                match res {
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
                                        warn!(?err, "disk compaction failed");
                                        let _ = tx.send(UiEvent::Toast {
                                            message: tr(locale, "userdata.disk_cleanup_error")
                                                .to_string(),
                                            is_error: true,
                                        });
                                    }
                                }
                            })
                            .ok();
                    });
                }

                // Backup action.
                {
                    let mp = more_pop.clone();
                    let win_b = win_w.clone();
                    let st_b = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let data_dir = paths.instance_data_dir(&id);
                    m_bak.connect_clicked(move |_| {
                        mp.popdown();
                        let dlg = FileDialog::new();
                        dlg.set_initial_name(Some(&format!("qemuplay-{id}-backup.tar.zst")));
                        let st_cb = Arc::clone(&st_b);
                        let src_dir = data_dir.clone();
                        dlg.save(Some(&win_b), gio::Cancellable::NONE, move |res| {
                            if let Ok(file) = res {
                                if let Some(dest) = file.path() {
                                    let tx = st_cb.lock().ui_tx.clone();
                                    thread::spawn(move || {
                                        match backup_userdata_tar_zst(&src_dir, &dest) {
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
                                    });
                                }
                            }
                        });
                    });
                }

                // Delete action.
                {
                    let mp = more_pop.clone();
                    let win_d = win_w.clone();
                    let st_d = Arc::clone(&state);
                    let id = inst.instance_id.clone();
                    let name = inst.display_name.clone();
                    let rf = refresh_cb.clone();
                    m_del.connect_clicked(move |_| {
                        mp.popdown();
                        let body = tr_fmt(locale, "mim.delete_confirm", &[("name", &name)]);
                        let st_sub = Arc::clone(&st_d);
                        let id_sub = id.clone();
                        let rf_sub = rf.clone();
                        show_confirm_dialog(
                            &win_d,
                            locale,
                            tr(locale, "common.delete"),
                            &body,
                            tr(locale, "common.delete"),
                            true,
                            move || {
                                st_sub.lock().remove_instance_from_map(&id_sub);
                                rf_sub();
                            },
                        );
                    });
                }

                row.append(&cb);
                row.append(&open_btn);
                row.append(&toggle_btn);
                row.append(&set_btn);
                row.append(&clone_btn);
                row.append(&more_btn);
                list_box.append(&row);
            }
        })
    };
    *rebuild_slot.borrow_mut() = Some(Rc::clone(&rebuild));

    // Toolbar actions.
    {
        let ft = Rc::clone(&filter_text);
        let rb = Rc::clone(&rebuild);
        search_entry.connect_changed(move |e| {
            *ft.borrow_mut() = e.text().to_string();
            rb();
        });
    }
    {
        let sel = Rc::clone(&selected);
        let st_sa = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        select_all_cb.connect_toggled(move |cb| {
            let mut s = sel.borrow_mut();
            if cb.is_active() {
                let ids: Vec<InstanceId> = st_sa.lock().instances.keys().cloned().collect();
                s.extend(ids);
            } else {
                s.clear();
            }
            drop(s);
            rb();
        });
    }
    {
        let pop = batch_pop.clone();
        batch_btn.connect_clicked(move |_| pop.popup());
    }
    {
        let pop = arrange_pop.clone();
        arrange_btn.connect_clicked(move |_| pop.popup());
    }
    {
        let pop = batch_pop.clone();
        let sel = Rc::clone(&selected);
        let st_bs = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        b_start.connect_clicked(move |_| {
            pop.popdown();
            let ids: Vec<InstanceId> = sel.borrow().iter().cloned().collect();
            let stagger = st_bs.lock().global.manager.batch_start_interval_sec;
            let st_bg = Arc::clone(&st_bs);
            let rb_c = Rc::clone(&rb);
            let mut started_any = false;
            for (i, id) in ids.into_iter().enumerate() {
                let already = st_bg.lock().running.contains_key(&id);
                if already {
                    continue;
                }
                if i == 0 || stagger == 0 {
                    AppStateInner::start_instance_async(Arc::clone(&st_bg), id);
                    started_any = true;
                } else {
                    let st_later = Arc::clone(&st_bg);
                    let delay_ms = (stagger as u64).saturating_mul(1000).saturating_mul(i as u64);
                    let id_later = id.clone();
                    glib::timeout_add_local_once(Duration::from_millis(delay_ms), move || {
                        AppStateInner::start_instance_async(st_later, id_later);
                    });
                }
            }
            sel.borrow_mut().clear();
            if started_any {
                rb_c();
            }
        });
    }
    {
        let pop = batch_pop.clone();
        let sel = Rc::clone(&selected);
        let st_bs = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        b_stop.connect_clicked(move |_| {
            pop.popdown();
            let ids: Vec<InstanceId> = sel.borrow().iter().cloned().collect();
            for id in ids {
                AppStateInner::stop_instance_async(Arc::clone(&st_bs), id, None);
            }
            sel.borrow_mut().clear();
            rb();
        });
    }
    {
        let pop = batch_pop;
        let sel = Rc::clone(&selected);
        let st_bd = Arc::clone(&state);
        let win_bd = win.clone();
        let rb = Rc::clone(&rebuild);
        b_del.connect_clicked(move |_| {
            pop.popdown();
            let ids: Vec<InstanceId> = sel.borrow().iter().cloned().collect();
            if ids.is_empty() {
                return;
            }
            let st_sub = Arc::clone(&st_bd);
            let sel_sub = Rc::clone(&sel);
            let rb_sub = Rc::clone(&rb);
            show_confirm_dialog(
                &win_bd,
                locale,
                tr(locale, "common.delete"),
                tr(locale, "mim.batch_delete_warn"),
                tr(locale, "common.delete"),
                true,
                move || {
                    let mut st = st_sub.lock();
                    for id in &ids {
                        let is_default = st.instances.get(id).is_some_and(|i| i.is_default);
                        let is_running = st.running.contains_key(id);
                        if !is_default && !is_running {
                            st.remove_instance_from_map(id);
                        }
                    }
                    drop(st);
                    sel_sub.borrow_mut().clear();
                    rb_sub();
                },
            );
        });
    }
    for (btn, layout) in [
        (&arr_grid, WindowArrangeLayout::Spread),
        (&arr_diag, WindowArrangeLayout::Overlay),
    ] {
        let pop = arrange_pop.clone();
        let st_ar = Arc::clone(&state);
        btn.connect_clicked(move |_| {
            pop.popdown();
            let mut st = st_ar.lock();
            st.global.manager.arrange_mode = layout;
            st.persist_global();
            st.toast(tr(locale, "common.applied"), false);
        });
    }
    {
        let win_p = win.clone();
        let st_p = Arc::clone(&state);
        prefs_btn.connect_clicked(move |_| {
            show_manager_preferences_modal(&win_p, Arc::clone(&st_p));
        });
    }
    {
        let win_n = win.clone();
        let st_n = Arc::clone(&state);
        let rb = Rc::clone(&rebuild);
        new_btn.connect_clicked(move |_| {
            let rb_c = Rc::clone(&rb);
            show_create_clone_modal(&win_n, Arc::clone(&st_n), None, move || rb_c());
        });
    }

    // Footer Eco Mode & Stop all.
    {
        let st_e = Arc::clone(&state);
        eco_sw.connect_active_notify(move |sw| {
            let mut st = st_e.lock();
            st.eco_controller.set_global_enabled(sw.is_active());
            st.apply_eco_state();
        });
    }
    {
        let st_f = Arc::clone(&state);
        eco_spin.connect_value_changed(move |sb| {
            let mut st = st_f.lock();
            st.eco_controller.set_global_target_fps(sb.value() as u32);
            st.apply_eco_state();
        });
    }
    {
        let st_sa = Arc::clone(&state);
        let win_sa = win.clone();
        let rb = Rc::clone(&rebuild);
        stop_all_btn.connect_clicked(move |_| {
            let st_sub = Arc::clone(&st_sa);
            let rb_sub = Rc::clone(&rb);
            show_confirm_dialog(
                &win_sa,
                locale,
                tr(locale, "mim.stop_all"),
                tr(locale, "mim.stop_all_confirm"),
                tr(locale, "mim.stop_all"),
                true,
                move || {
                    let ids: Vec<InstanceId> = {
                        let st = st_sub.lock();
                        st.running.keys().chain(st.starting.iter()).cloned().collect()
                    };
                    for id in ids {
                        AppStateInner::stop_instance_async(Arc::clone(&st_sub), id, None);
                    }
                    rb_sub();
                },
            );
        });
    }

    // Keep status badges fresh while MIM is open.
    {
        let alive_c = Rc::clone(&alive);
        let rs = Rc::clone(&rebuild_slot);
        win.connect_close_request(move |_| {
            alive_c.set(false);
            rs.borrow_mut().take();
            glib::Propagation::Proceed
        });
    }
    {
        let alive_t = Rc::clone(&alive);
        let rb_t = Rc::clone(&rebuild);
        let st_t = Arc::clone(&state);
        let last_sig = Rc::new(RefCell::new(String::new()));
        glib::timeout_add_local(Duration::from_millis(500), move || {
            if !alive_t.get() {
                return glib::ControlFlow::Break;
            }
            let sig = {
                let st = st_t.lock();
                format!(
                    "{:?}:{:?}:{}",
                    st.instance_states,
                    st.provisioning,
                    st.running.len()
                )
            };
            if *last_sig.borrow() != sig {
                *last_sig.borrow_mut() = sig;
                rb_t();
            }
            glib::ControlFlow::Continue
        });
    }

    rebuild();
    win.set_child(Some(&root));
    win.present();
}

/// Manager Optimization Preferences modal (`600x460`).
fn show_manager_preferences_modal(parent: &Window, state: AppState) {
    let (locale, prefs, eco_active) = {
        let st = state.lock();
        (
            st.locale(),
            st.global.manager.clone(),
            st.eco_controller.is_global_enabled(),
        )
    };
    let win = make_modal_window(parent, tr(locale, "mim.opt_title"), 600, 460, false);
    let root = GtkBox::new(Orientation::Vertical, 14);
    root.set_margin_start(24);
    root.set_margin_end(24);
    root.set_margin_top(20);
    root.set_margin_bottom(20);

    let grid = Grid::new();
    grid.set_column_spacing(16);
    grid.set_row_spacing(12);

    let fps_lbl = Label::new(Some(tr(locale, "mim.global_fps")));
    fps_lbl.set_halign(Align::Start);
    let fps_scale = Scale::with_range(Orientation::Horizontal, 1.0, 60.0, 1.0);
    fps_scale.set_value(prefs.common_fps_cap as f64);
    fps_scale.set_hexpand(true);
    fps_scale.set_draw_value(false);
    fps_scale.set_sensitive(!eco_active);
    let fps_spin = SpinButton::with_range(1.0, 60.0, 1.0);
    fps_spin.set_numeric(true);
    fps_spin.set_value(prefs.common_fps_cap as f64);
    fps_spin.set_width_chars(3);
    fps_spin.add_css_class("qp-tabular");
    fps_spin.set_sensitive(!eco_active);
    let fps_unit_lbl = Label::new(Some("FPS"));
    fps_unit_lbl.add_css_class("qp-muted");
    let fps_row = GtkBox::new(Orientation::Horizontal, 10);
    fps_row.append(&fps_scale);
    fps_row.append(&fps_spin);
    fps_row.append(&fps_unit_lbl);
    let fps_guard = Rc::new(Cell::new(false));
    {
        let sp = fps_spin.clone();
        let g = Rc::clone(&fps_guard);
        fps_scale.connect_value_changed(move |sc| {
            if g.get() {
                return;
            }
            g.set(true);
            sp.set_value(sc.value().round());
            g.set(false);
        });
    }
    {
        let fs = fps_scale.clone();
        let g = Rc::clone(&fps_guard);
        fps_spin.connect_value_changed(move |sp| {
            if g.get() {
                return;
            }
            g.set(true);
            fs.set_value(sp.value().round());
            g.set(false);
        });
    }

    let stagger_lbl = Label::new(Some(tr(locale, "mim.launch_interval")));
    stagger_lbl.set_halign(Align::Start);
    let stagger_spin = SpinButton::with_range(0.0, 99.0, 1.0);
    stagger_spin.set_value(prefs.batch_start_interval_sec as f64);

    let per_row_lbl = Label::new(Some(tr(locale, "mim.instances_per_row")));
    per_row_lbl.set_halign(Align::Start);
    let per_row_spin = SpinButton::with_range(1.0, 16.0, 1.0);
    per_row_spin.set_value(prefs.instances_per_row.max(1) as f64);

    let arrange_lbl = Label::new(Some(tr(locale, "mim.arrange")));
    arrange_lbl.set_halign(Align::Start);
    let r_spread = CheckButton::with_label(tr(locale, "mim.layout_grid"));
    let r_overlay = CheckButton::with_label(tr(locale, "mim.layout_diagonal"));
    r_overlay.set_group(Some(&r_spread));
    if prefs.arrange_mode == WindowArrangeLayout::Overlay {
        r_overlay.set_active(true);
    } else {
        r_spread.set_active(true);
    }
    let arr_row = GtkBox::new(Orientation::Horizontal, 12);
    arr_row.append(&r_spread);
    arr_row.append(&r_overlay);

    grid.attach(&fps_lbl, 0, 0, 1, 1);
    grid.attach(&fps_row, 1, 0, 1, 1);
    grid.attach(&stagger_lbl, 0, 1, 1, 1);
    grid.attach(&stagger_spin, 1, 1, 1, 1);
    grid.attach(&per_row_lbl, 0, 2, 1, 1);
    grid.attach(&per_row_spin, 1, 2, 1, 1);
    grid.attach(&arrange_lbl, 0, 3, 1, 1);
    grid.attach(&arr_row, 1, 3, 1, 1);
    root.append(&grid);

    let remember_cb = CheckButton::with_label(tr(locale, "mim.remember_pos"));
    remember_cb.set_active(prefs.remember_window_position);
    let mute_cb = CheckButton::with_label(tr(locale, "mim.mute_multi"));
    mute_cb.set_active(prefs.mute_all);
    let guide_cb = CheckButton::with_label(tr(locale, "mim.disable_guidance"));
    guide_cb.set_active(prefs.suppress_controls_guide);

    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&remember_cb);
    root.append(&mute_cb);
    root.append(&guide_cb);

    let spacer = GtkBox::new(Orientation::Vertical, 0);
    spacer.set_vexpand(true);
    root.append(&spacer);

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
        fps_spin.update();
        let mut st = state.lock();
        let old_common_fps = st.global.manager.common_fps_cap;
        let common_fps = fps_spin.value().round() as u32;
        let mute_all = mute_cb.is_active();
        st.global.manager.common_fps_cap = common_fps;
        st.global.manager.batch_start_interval_sec = stagger_spin.value() as u32;
        st.global.manager.instances_per_row = per_row_spin.value() as u32;
        st.global.manager.arrange_mode = if r_overlay.is_active() {
            WindowArrangeLayout::Overlay
        } else {
            WindowArrangeLayout::Spread
        };
        st.global.manager.remember_window_position = remember_cb.is_active();
        st.global.manager.mute_all = mute_all;
        st.global.manager.suppress_controls_guide = guide_cb.is_active();
        st.persist_global();

        if common_fps != old_common_fps {
            let ids: Vec<InstanceId> = st.instances.keys().cloned().collect();
            for id in ids {
                if let Some(inst) = st.instances.get_mut(&id) {
                    inst.fps_cap = common_fps;
                    let clone = inst.clone();
                    st.persist_instance(&clone);
                }
                st.eco_controller.set_configured_fps(&id, common_fps);
            }
        }
        let (vol, muted) = (st.volume, st.muted);
        st.apply_volume(vol, muted, mute_all);
        st.toast(tr(locale, "toast.settings_saved"), false);
        win_s.close();
    });

    win.set_child(Some(&root));
    win.present();
}

/// Create / Clone instance modal (`Fresh` vs `Clone`, count `1..5`, CPU/RAM/Res/DPI/FPS/ABI).
fn show_create_clone_modal(
    parent: &Window,
    state: AppState,
    clone_source: Option<InstanceId>,
    on_created: impl Fn() + 'static,
) {
    let (locale, all_instances, paths) = {
        let st = state.lock();
        (
            st.locale(),
            st.instances.values().cloned().collect::<Vec<_>>(),
            st.paths.clone(),
        )
    };
    let limits = detect_host_limits();
    let max_vcpu = limits.max_vcpu();
    let max_ram = limits.max_ram_mb();

    let win = make_modal_window(parent, tr(locale, "mim.new_instance"), 520, 520, false);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let r_fresh = CheckButton::with_label(tr(locale, "mim.fresh_instance"));
    let r_clone = CheckButton::with_label(tr(locale, "mim.clone_instance"));
    r_clone.set_group(Some(&r_fresh));
    if clone_source.is_some() {
        r_clone.set_active(true);
    } else {
        r_fresh.set_active(true);
    }
    let mode_row = GtkBox::new(Orientation::Horizontal, 16);
    mode_row.append(&r_fresh);
    mode_row.append(&r_clone);
    root.append(&mode_row);

    let src_names: Vec<String> = all_instances.iter().map(|i| i.display_name.clone()).collect();
    let src_refs: Vec<&str> = src_names.iter().map(String::as_str).collect();
    let src_dd = DropDown::new(Some(StringList::new(&src_refs)), gtk4::Expression::NONE);
    if let Some(ref sid) = clone_source {
        if let Some(pos) = all_instances.iter().position(|i| i.instance_id == *sid) {
            src_dd.set_selected(pos as u32);
        }
    }
    let src_row = GtkBox::new(Orientation::Horizontal, 10);
    let src_lbl = Label::new(Some(tr(locale, "mim.clone_from")));
    src_lbl.set_hexpand(true);
    src_lbl.set_halign(Align::Start);
    src_row.append(&src_lbl);
    src_row.append(&src_dd);
    src_row.set_visible(clone_source.is_some());
    root.append(&src_row);

    let r_clone_vis = r_clone.clone();
    let src_row_vis = src_row.clone();
    r_clone.connect_toggled(move |_| src_row_vis.set_visible(r_clone_vis.is_active()));

    let grid = Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(10);

    let count_spin = SpinButton::with_range(1.0, 5.0, 1.0);
    count_spin.set_value(1.0);

    let cpu_spin = SpinButton::with_range(1.0, max_vcpu as f64, 1.0);
    cpu_spin.set_value(2.0_f64.min(max_vcpu as f64));

    let min_ram = MIN_RAM_MB.max(1024).min(max_ram);
    let ram_spin = SpinButton::with_range(min_ram as f64, max_ram as f64, 256.0);
    ram_spin.set_value(2048.0_f64.min(max_ram as f64));

    let w_entry = Entry::new();
    w_entry.add_css_class("qp-input");
    w_entry.set_width_chars(6);
    w_entry.set_text("1280");
    let h_entry = Entry::new();
    h_entry.add_css_class("qp-input");
    h_entry.set_width_chars(6);
    h_entry.set_text("720");
    let res_box = GtkBox::new(Orientation::Horizontal, 6);
    res_box.append(&w_entry);
    res_box.append(&Label::new(Some("×")));
    res_box.append(&h_entry);

    let dpi_dd = DropDown::new(
        Some(StringList::new(&["160", "240", "320"])),
        gtk4::Expression::NONE,
    );
    dpi_dd.set_selected(1);

    let fps_spin = SpinButton::with_range(1.0, MAX_ULTRA_HIGH_FPS as f64, 1.0);
    fps_spin.set_numeric(true);
    fps_spin.set_value(60.0);

    let os = crate::setup_wizard::version_dropdown(locale, AndroidVersion::Android13);
    let abi_dd = DropDown::from_strings(&[]);
    let hint = Label::new(Some(tr(locale, "android.arm64")));
    hint.add_css_class("qp-muted");
    hint.set_wrap(true);
    hint.set_max_width_chars(55);
    hint.set_halign(Align::Start);
    let fresh_index = Rc::new(Cell::new(0));
    {
        let abi = abi_dd.clone();
        let cpu = cpu_spin.clone();
        let ram = ram_spin.clone();
        let fps = fps_spin.clone();
        let hint = hint.clone();
        let fresh = Rc::clone(&fresh_index);
        let update = move |os: &DropDown| {
            let a17 = os.selected() == 1;
            abi.set_model(Some(&crate::settings_window::abi_options(locale, a17)));
            abi.set_selected(0);
            hint.set_visible(a17);
            if os.is_sensitive() {
                fresh.set(os.selected());
                cpu.set_value(if a17 { 4.0 } else { 2.0 });
                ram.set_value(if a17 { 6144.0 } else { 2048.0 });
                fps.set_value(if a17 { 240.0 } else { 60.0 });
            }
        };
        update(&os);
        os.connect_selected_notify(update);
    }
    {
        let sources = all_instances.clone();
        let os = os.clone();
        let src = src_dd.clone();
        let cpu = cpu_spin.clone();
        let ram = ram_spin.clone();
        let fps = fps_spin.clone();
        let width = w_entry.clone();
        let height = h_entry.clone();
        let dpi = dpi_dd.clone();
        let abi = abi_dd.clone();
        let sync = move |clone: bool| {
            os.set_sensitive(!clone);
            if let Some(inst) = sources.get(src.selected() as usize).filter(|_| clone) {
                os.set_selected(u32::from(inst.android_api_level == 37));
                cpu.set_value(inst.vcpu_count as f64);
                ram.set_value(inst.ram_mb as f64);
                fps.set_value(inst.fps_cap as f64);
                width.set_text(&inst.display.width.to_string());
                height.set_text(&inst.display.height.to_string());
                dpi.set_selected(match inst.display.dpi {
                    160 => 0,
                    320 => 2,
                    _ => 1,
                });
                abi.set_selected(match inst.abi_mode {
                    AbiMode::Arm64 => 1,
                    _ if inst.android_api_level == 37 => 0,
                    AbiMode::Auto => 2,
                    AbiMode::Arm => 3,
                    AbiMode::Custom => 4,
                    _ => 0,
                });
            } else {
                os.set_selected(fresh_index.get());
                let a17 = os.selected() == 1;
                cpu.set_value(if a17 { 4.0 } else { 2.0 });
                ram.set_value(if a17 { 6144.0 } else { 2048.0 });
                fps.set_value(if a17 { 240.0 } else { 60.0 });
                width.set_text("1280");
                height.set_text("720");
                dpi.set_selected(1);
                abi.set_selected(0);
            }
        };
        sync(r_clone.is_active());
        let sync_src = sync.clone();
        src_dd.connect_selected_notify(move |_| sync_src(true));
        r_clone.connect_toggled(move |button| sync(button.is_active()));
    }

    for (row_i, (label_key, widget)) in [
        ("android.version", os.upcast_ref::<gtk4::Widget>()),
        ("mim.instance_count", count_spin.upcast_ref()),
        ("engine.cpu_cores", cpu_spin.upcast_ref()),
        ("engine.ram", ram_spin.upcast_ref()),
        ("display.resolution", res_box.upcast_ref()),
        ("display.dpi", dpi_dd.upcast_ref()),
        ("engine.fps_title", fps_spin.upcast_ref()),
        ("graphics.abi_title", abi_dd.upcast_ref()),
    ]
    .into_iter()
    .enumerate()
    {
        let lbl = Label::new(Some(tr(locale, label_key)));
        lbl.set_halign(Align::Start);
        lbl.set_hexpand(true);
        grid.attach(&lbl, 0, row_i as i32, 1, 1);
        grid.attach(widget, 1, row_i as i32, 1, 1);
    }
    root.append(&grid);
    root.append(&hint);

    let err_lbl = Label::new(None);
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_wrap(true);
    err_lbl.set_visible(false);
    root.append(&err_lbl);

    let spacer = GtkBox::new(Orientation::Vertical, 0);
    spacer.set_vexpand(true);
    root.append(&spacer);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let create_btn = Button::with_label(tr(locale, "common.continue"));
    create_btn.add_css_class("qp-btn-primary");
    footer.append(&cancel_btn);
    footer.append(&create_btn);
    root.append(&footer);

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());

    let win_ok = win.clone();
    create_btn.connect_clicked(move |_| {
        let Ok(w) = w_entry.text().trim().parse::<u32>() else {
            err_lbl.set_text(tr(locale, "display.resolution"));
            err_lbl.set_visible(true);
            return;
        };
        let Ok(h) = h_entry.text().trim().parse::<u32>() else {
            err_lbl.set_text(tr(locale, "display.resolution"));
            err_lbl.set_visible(true);
            return;
        };
        if let Err(err) = validate_resolution(w, h, &limits) {
            err_lbl.set_text(&err.to_string());
            err_lbl.set_visible(true);
            return;
        }
        let is_clone = r_clone.is_active();
        let src_inst = if is_clone {
            let Some(s) = all_instances.get(src_dd.selected() as usize).cloned() else {
                return;
            };
            if state.lock().instance_states.get(&s.instance_id) != Some(&InstanceState::Stopped) {
                err_lbl.set_text(tr(locale, "mim.clone_running_err"));
                err_lbl.set_visible(true);
                return;
            }
            Some(s)
        } else {
            None
        };

        let count = count_spin.value() as usize;
        let vcpu = cpu_spin.value() as u32;
        let ram = ram_spin.value() as u32;
        let dpi = match dpi_dd.selected() {
            0 => 160,
            2 => 320,
            _ => 240,
        };
        let fps = fps_spin.value() as u32;
        let version = crate::setup_wizard::selected_version(&os);
        let abi = match abi_dd.selected() {
            1 => AbiMode::Arm64,
            2 => AbiMode::Auto,
            3 => AbiMode::Arm,
            4 => AbiMode::Custom,
            _ => AbiMode::Auto64,
        };

        let mut created_specs = Vec::new();
        {
            let mut st = state.lock();
            if let Some(src) = &src_inst {
                st.instance_states.insert(src.instance_id.clone(), InstanceState::Creating);
            }
            for _ in 0..count {
                let mut next_idx = st.instances.len() + 1;
                let id = loop {
                    let cand = InstanceId::new(format!("inst-{next_idx}"))
                        .expect("valid generated instance id");
                    if !st.instances.contains_key(&cand)
                        && !paths.instance_data_dir(&cand).exists()
                        && !paths.instance_config_dir(&cand).exists()
                    {
                        break cand;
                    }
                    next_idx += 1;
                };
                let mut inst = src_inst.clone().unwrap_or_else(|| {
                    InstanceSettings::default().for_android_version(version, st.selected_gpu.is_some())
                });
                inst.instance_id = id.clone();
                inst.display_name = format!("Instance {next_idx}");
                inst.is_default = false;
                inst.cpu_preset = CpuPreset::Custom;
                inst.vcpu_count = vcpu;
                inst.ram_preset = RamPreset::Custom;
                inst.ram_mb = ram;
                inst.display.width = w;
                inst.display.height = h;
                inst.display.dpi = dpi;
                inst.display.orientation = if w >= h {
                    OrientationMode::Landscape
                } else {
                    OrientationMode::Portrait
                };
                inst.fps_cap = fps;
                inst.high_fps_enabled = fps > MAX_STANDARD_FPS;
                inst.ultra_high_fps_enabled = fps > MAX_HIGH_FPS;
                inst.abi_mode = abi;
                inst.adb.host_port = 5555 + (next_idx as u16).min(1000);
                inst.guest_rpc_host_port = 9999 + (next_idx as u16).min(1000);

                let src_disk = src_inst
                    .as_ref()
                    .map(|s| paths.instance_userdata_file(&s.instance_id));
                st.add_instance_to_map(inst.clone());
                st.instance_states.insert(id, InstanceState::Creating);
                created_specs.push((inst, src_disk));
            }
        }

        // Provision/clone disk images off the UI thread.
        let paths_bg = paths.clone();
        let tx = state.lock().ui_tx.clone();
        let creating = Arc::clone(&state);
        let new_ids: Vec<_> = created_specs.iter().map(|(inst, _)| inst.instance_id.clone()).collect();
        let source_id = src_inst.as_ref().map(|inst| inst.instance_id.clone());
        if let Err(err) = thread::Builder::new()
            .name("qp-create-inst".to_string())
            .spawn(move || {
                for (inst, src_disk) in created_specs {
                    let dst_disk = paths_bg.instance_userdata_file(&inst.instance_id);
                    let res = match src_disk {
                        Some(ref s) if s.is_file() => clone_instance_disk(s, &dst_disk),
                        _ => create_sparse_userdata(&dst_disk, DEFAULT_USERDATA_SIZE_GB),
                    };
                    let mut st = creating.lock();
                    st.instance_states.insert(inst.instance_id.clone(), InstanceState::Stopped);
                    if let Err(err) = res {
                        st.remove_instance_from_map(&inst.instance_id);
                        warn!(?err, instance = %inst.instance_id, "instance disk provisioning failed");
                        let _ = tx.send(UiEvent::Toast {
                            message: err.to_string(),
                            is_error: true,
                        });
                    }
                }
                if let Some(source) = src_inst {
                    creating.lock().instance_states.insert(source.instance_id, InstanceState::Stopped);
                }
            })
        {
            let mut st = state.lock();
            if let Some(id) = source_id {
                st.instance_states.insert(id, InstanceState::Stopped);
            }
            for id in new_ids {
                st.instance_states.insert(id.clone(), InstanceState::Stopped);
                st.remove_instance_from_map(&id);
            }
            err_lbl.set_text(&err.to_string());
            err_lbl.set_visible(true);
            return;
        }

        on_created();
        win_ok.close();
    });

    win.set_child(Some(&root));
    win.present();
}

fn status_i18n_key(state: InstanceState) -> &'static str {
    match state {
        InstanceState::Stopped => "mim.status_stopped",
        InstanceState::Running => "mim.status_running",
        InstanceState::Creating => "mim.status_creating",
        InstanceState::Stopping => "mim.status_stopping",
        InstanceState::Deleting => "mim.status_deleting",
        InstanceState::Downloading => "mim.status_downloading",
        InstanceState::Installing => "mim.status_installing",
    }
}

fn api_to_android_version(api: u32) -> &'static str {
    match api {
        37 => "17",
        36 => "16",
        35 => "15",
        34 => "14",
        33 => "13",
        32 => "12L",
        31 => "12",
        30 => "11",
        29 => "10",
        28 => "9",
        25 => "7.1",
        _ => "14",
    }
}
