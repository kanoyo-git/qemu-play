//! Shared modal helpers and player dialogs: Notification Center drawer, Virtual GPS picker,
//! Media Manager, Exit / Minimize-to-Tray & Advanced Exit guard, Crash Recovery (`768x460`),
//! Performance Tips, Uninstall confirmation, Unicode Paste Text, and Gamepad controls dialog.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use chrono::{DateTime, Local, Utc};
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CheckButton, Entry, EventControllerKey,
    Expander, FileDialog, FileFilter, Grid, Justification, Label, Orientation, Popover,
    ScrolledWindow, Separator, TextView, Window, WindowHandle,
};
use qp_core::config::HostLimits;
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::keymap::GamepadMode;
use qp_core::models::{
    AppEntry, InstanceId, NativeGamepadMode, NotificationMute, RendererMode, SavedLocation,
};
use qp_guest::hardware::{export_diagnostic_bundle, reset_mock_location, set_mock_location};
use qp_guest::media::{delete_media_file, list_shared_media, open_media_folder, MediaKind};
use qp_input::gamepad::GamepadConfig;
use qp_input::macro_engine::PlaybackState;
use qp_input::sync::SyncRole;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::assets::icon_image;
use crate::state::{AppState, UiEvent};

const CITY_PRESETS: [(&str, f64, f64); 7] = [
    ("New York", 40.7128, -74.0060),
    ("London", 51.5072, -0.1276),
    ("Paris", 48.8566, 2.3522),
    ("Berlin", 52.5200, 13.4050),
    ("Moscow", 55.7558, 37.6173),
    ("Tokyo", 35.6762, 139.6503),
    ("Seoul", 37.5665, 126.9780),
];

/// Attaches QemuPlay's native CSD titlebar (icon, title, close button) so compositors such as
/// KWin never draw server-side Breeze/KDE decorations on secondary or modal windows.
pub fn attach_native_titlebar(win: &impl IsA<Window>, title: &str, show_icon: bool) -> Label {
    let handle = WindowHandle::new();
    handle.add_css_class("qp-modal-titlebar");

    let bar = GtkBox::new(Orientation::Horizontal, 8);
    bar.add_css_class("qp-dialog-header");
    bar.set_size_request(-1, 40);

    if show_icon {
        let icon = icon_image("qemuplay", 18);
        icon.set_valign(Align::Center);
        bar.append(&icon);
    }

    let lbl = Label::new(Some(title));
    lbl.add_css_class("qp-modal-title");
    lbl.set_hexpand(true);
    lbl.set_halign(Align::Start);
    lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    bar.append(&lbl);

    let close_btn = Button::new();
    close_btn.add_css_class("qp-win-btn");
    close_btn.add_css_class("qp-win-btn-close");
    close_btn.set_child(Some(&icon_image("win-close", 14)));
    close_btn.set_valign(Align::Center);
    {
        let w = win.clone().upcast::<Window>();
        close_btn.connect_clicked(move |_| w.close());
    }
    bar.append(&close_btn);

    handle.set_child(Some(&bar));
    win.set_titlebar(Some(&handle));

    let esc = EventControllerKey::new();
    let w_esc = win.clone().upcast::<Window>();
    let w_ctrl = w_esc.clone();
    esc.connect_key_pressed(move |_, key, _, _| {
        if key == gdk4::Key::Escape {
            w_esc.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    w_ctrl.add_controller(esc);
    lbl
}

/// Creates a styled transient modal window attached to `parent`.
pub fn make_modal_window(
    parent: &impl IsA<Window>,
    title: &str,
    width: i32,
    height: i32,
    resizable: bool,
) -> Window {
    let win = Window::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .default_width(width)
        .default_height(height)
        .resizable(resizable)
        .build();
    win.add_css_class("qp-window");
    let _ = attach_native_titlebar(&win, title, true);
    win
}

/// Computes host resource bounds for vCPU, RAM, and display resolution validators.
pub fn detect_host_limits() -> HostLimits {
    let logical_cores = thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .max(1);
    let total_ram_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|txt| {
            txt.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                Some((kb / 1024) as u32)
            })
        })
        .unwrap_or(8192)
        .max(1024);

    let (mon_w, mon_h) = gdk4::Display::default()
        .and_then(|d| {
            let monitors = d.monitors();
            let first = monitors.item(0)?.downcast::<gdk4::Monitor>().ok()?;
            let geom = first.geometry();
            Some((geom.width().max(1024) as u32, geom.height().max(720) as u32))
        })
        .unwrap_or((1920, 1080));

    HostLimits {
        logical_cores,
        total_ram_mb,
        primary_monitor_width: mon_w,
        primary_monitor_height: mon_h,
        is_fallback_mode: false,
        is_32bit_guest: false,
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_epoch_short(epoch_s: i64) -> String {
    DateTime::<Utc>::from_timestamp(epoch_s, 0)
        .map(|dt| dt.with_timezone(&Local).format("%Y.%m.%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn show_confirm_dialog(
    parent: &impl IsA<Window>,
    locale: Locale,
    title: &str,
    body: &str,
    confirm_label: &str,
    is_danger: bool,
    on_confirm: impl Fn() + 'static,
) {
    let win = make_modal_window(parent, title, 430, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 14);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let msg = Label::new(Some(body));
    msg.add_css_class("qp-muted");
    msg.set_halign(Align::Start);
    msg.set_wrap(true);
    msg.set_max_width_chars(46);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let ok_btn = Button::with_label(confirm_label);
    ok_btn.add_css_class(if is_danger {
        "qp-btn-danger"
    } else {
        "qp-btn-primary"
    });
    footer.append(&cancel_btn);
    footer.append(&ok_btn);

    root.append(&msg);
    root.append(&footer);
    win.set_child(Some(&root));

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());
    let win_ok = win.clone();
    ok_btn.connect_clicked(move |_| {
        on_confirm();
        win_ok.close();
    });
    win.present();
}

pub fn show_info_dialog(
    parent: &impl IsA<Window>,
    locale: Locale,
    title: &str,
    body: &str,
    icon_name: &str,
) {
    let win = make_modal_window(parent, title, 420, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 14);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let row = GtkBox::new(Orientation::Horizontal, 12);
    row.append(&icon_image(icon_name, 28));
    let col = GtkBox::new(Orientation::Vertical, 6);
    col.set_valign(Align::Center);
    let msg = Label::new(Some(body));
    msg.add_css_class("qp-muted");
    msg.set_halign(Align::Start);
    msg.set_wrap(true);
    msg.set_max_width_chars(44);
    col.append(&msg);
    row.append(&col);

    let ok_btn = Button::with_label(tr(locale, "common.ok"));
    ok_btn.add_css_class("qp-btn-primary");
    ok_btn.set_halign(Align::End);
    let win_c = win.clone();
    ok_btn.connect_clicked(move |_| win_c.close());

    root.append(&row);
    root.append(&ok_btn);
    win.set_child(Some(&root));
    win.present();
}

pub fn show_text_prompt_dialog(
    parent: &impl IsA<Window>,
    locale: Locale,
    title: &str,
    initial_value: &str,
    confirm_label: &str,
    on_submit: impl Fn(String) -> Result<(), String> + 'static,
) {
    let win = make_modal_window(parent, title, 380, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let entry = Entry::new();
    entry.add_css_class("qp-input");
    entry.set_text(initial_value);

    let err_lbl = Label::new(None);
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_wrap(true);
    err_lbl.set_visible(false);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let ok_btn = Button::with_label(confirm_label);
    ok_btn.add_css_class("qp-btn-primary");
    footer.append(&cancel_btn);
    footer.append(&ok_btn);

    root.append(&entry);
    root.append(&err_lbl);
    root.append(&footer);
    win.set_child(Some(&root));

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());

    let entry_sub = entry.clone();
    let err_sub = err_lbl.clone();
    let win_sub = win.clone();
    let submit = Rc::new(move || {
        let val = entry_sub.text().to_string();
        match on_submit(val) {
            Ok(()) => win_sub.close(),
            Err(msg) => {
                entry_sub.add_css_class("qp-input-error");
                err_sub.set_text(&msg);
                err_sub.set_visible(true);
            }
        }
    });
    let s1 = Rc::clone(&submit);
    ok_btn.connect_clicked(move |_| s1());
    let key_ctrl = gtk4::EventControllerKey::new();
    let s2 = Rc::clone(&submit);
    key_ctrl.connect_key_pressed(move |_, key, _, _| {
        if key == gdk4::Key::Return || key == gdk4::Key::KP_Enter {
            s2();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    root.add_controller(key_ctrl);
    win.present();
    entry.grab_focus();
}

/// Populates the Notification Center drawer popover (`417 px` tall) with Important & Normal
/// sections, snooze menu (`1h/1d/1w/Forever`), dismiss, Clear All, and empty state.
pub fn populate_notifications_drawer(
    container: &GtkBox,
    parent_pop: &Popover,
    state: &AppState,
    on_changed: impl Fn() + Clone + 'static,
) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
    container.set_size_request(356, 417);

    let (items, locale, mute_mode, snoozed_until) = {
        let st = state.lock();
        (
            st.notifications.clone(),
            st.locale(),
            st.notification_mute,
            st.notification_snoozed_until,
        )
    };

    let now_s = Utc::now().timestamp();
    let is_snoozed = mute_mode == NotificationMute::MutedForever
        || snoozed_until.is_some_and(|until| until > now_s);

    let important: Vec<_> = items.iter().filter(|n| n.is_important).cloned().collect();
    let normal: Vec<_> = items.iter().filter(|n| !n.is_important).cloned().collect();

    // Header row.
    let hdr = GtkBox::new(Orientation::Horizontal, 6);
    hdr.set_size_request(-1, 36);
    let title = Label::new(Some(tr(locale, "notif.title")));
    title.add_css_class("qp-section-heading");
    title.set_hexpand(true);
    title.set_halign(Align::Start);
    let clear_btn = Button::with_label(tr(locale, "notif.clear_all"));
    clear_btn.add_css_class("qp-btn-ghost");
    clear_btn.set_sensitive(!items.is_empty());
    let settings_btn = Button::new();
    settings_btn.add_css_class("qp-btn-ghost");
    settings_btn.set_child(Some(&icon_image("settings", 16)));
    settings_btn.set_tooltip_text(Some(tr(locale, "notif.settings")));
    hdr.append(&title);
    hdr.append(&clear_btn);
    hdr.append(&settings_btn);
    container.append(&hdr);

    if is_snoozed {
        let snooze_banner = GtkBox::new(Orientation::Horizontal, 6);
        snooze_banner.add_css_class("qp-banner-warn");
        snooze_banner.append(&icon_image("bell", 14));
        let lbl = Label::new(Some(tr(locale, "notif.snoozed_banner")));
        lbl.set_hexpand(true);
        lbl.set_halign(Align::Start);
        let resume_btn = Button::with_label(tr(locale, "common.resume"));
        resume_btn.add_css_class("qp-btn-ghost");
        let st_r = Arc::clone(state);
        let oc_r = on_changed.clone();
        resume_btn.connect_clicked(move |_| {
            {
                let mut st = st_r.lock();
                st.notification_mute = NotificationMute::NotMuted;
                st.notification_snoozed_until = None;
            }
            oc_r();
        });
        snooze_banner.append(&lbl);
        snooze_banner.append(&resume_btn);
        container.append(&snooze_banner);
    }

    container.append(&Separator::new(Orientation::Horizontal));

    if items.is_empty() {
        let empty = GtkBox::new(Orientation::Vertical, 10);
        empty.set_size_request(-1, 300);
        empty.set_valign(Align::Center);
        empty.set_halign(Align::Center);
        empty.set_vexpand(true);
        empty.append(&icon_image("bell", 50));
        let empty_lbl = Label::new(Some(tr(locale, "notif.empty")));
        empty_lbl.add_css_class("qp-muted");
        empty.append(&empty_lbl);
        container.append(&empty);
    } else {
        let scroll = ScrolledWindow::new();
        scroll.set_vexpand(true);
        let body_box = GtkBox::new(Orientation::Vertical, 8);

        if !important.is_empty() {
            let imp_hdr = Label::new(Some(tr(locale, "notif.important")));
            imp_hdr.add_css_class("qp-section-heading");
            imp_hdr.set_halign(Align::Start);
            body_box.append(&imp_hdr);
            for item in important {
                body_box.append(&build_notif_card(item, locale, state, on_changed.clone()));
            }
            body_box.append(&Separator::new(Orientation::Horizontal));
        }

        for item in normal {
            body_box.append(&build_notif_card(item, locale, state, on_changed.clone()));
        }
        scroll.set_child(Some(&body_box));
        container.append(&scroll);
    }

    let st_clear = Arc::clone(state);
    let oc_c = on_changed.clone();
    clear_btn.connect_clicked(move |_| {
        {
            let mut st = st_clear.lock();
            st.notifications.clear();
            st.persist_notifications();
        }
        oc_c();
    });

    let st_set = Arc::clone(state);
    let pop_c = parent_pop.clone();
    settings_btn.connect_clicked(move |_| {
        pop_c.popdown();
        st_set.lock().emit(UiEvent::OpenSettings);
    });
}

fn build_notif_card(
    item: qp_core::models::NotificationItem,
    locale: Locale,
    state: &AppState,
    on_changed: impl Fn() + Clone + 'static,
) -> GtkBox {
    let card = GtkBox::new(Orientation::Horizontal, 10);
    card.add_css_class("qp-card");
    if item.is_important {
        card.add_css_class("qp-banner-warn");
    }

    let app_icon = icon_image(if item.is_important { "warning" } else { "bell" }, 32);
    app_icon.set_valign(Align::Start);
    card.append(&app_icon);

    let col = GtkBox::new(Orientation::Vertical, 4);
    col.set_hexpand(true);

    let top_row = GtkBox::new(Orientation::Horizontal, 6);
    let title = Label::new(Some(&item.title));
    title.set_halign(Align::Start);
    title.set_hexpand(true);
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);

    let ts_lbl = Label::new(Some(&format_epoch_short(item.timestamp_epoch_s)));
    ts_lbl.add_css_class("qp-muted");
    ts_lbl.add_css_class("qp-tabular");

    let snooze_btn = Button::new();
    snooze_btn.add_css_class("qp-btn-ghost");
    snooze_btn.set_child(Some(&icon_image("more", 14)));
    snooze_btn.set_tooltip_text(Some(tr(locale, "notif.snooze")));

    let snooze_pop = Popover::new();
    snooze_pop.add_css_class("qp-popover");
    snooze_pop.set_parent(&snooze_btn);
    let snooze_list = GtkBox::new(Orientation::Vertical, 2);
    for (key, mute, secs) in [
        ("notif.snooze_1h", NotificationMute::Muted1Hour, Some(3600i64)),
        ("notif.snooze_1d", NotificationMute::Muted1Day, Some(86_400)),
        ("notif.snooze_1w", NotificationMute::Muted1Week, Some(604_800)),
        ("notif.snooze_forever", NotificationMute::MutedForever, None),
    ] {
        let opt = Button::with_label(tr(locale, key));
        opt.add_css_class("qp-btn-ghost");
        let st_s = Arc::clone(state);
        let pop_s = snooze_pop.clone();
        let oc_s = on_changed.clone();
        opt.connect_clicked(move |_| {
            pop_s.popdown();
            {
                let mut st = st_s.lock();
                st.notification_mute = mute;
                st.notification_snoozed_until = secs.map(|s| Utc::now().timestamp() + s);
            }
            oc_s();
        });
        snooze_list.append(&opt);
    }
    snooze_pop.set_child(Some(&snooze_list));
    let pop_open = snooze_pop.clone();
    snooze_btn.connect_clicked(move |_| pop_open.popup());

    let dismiss_btn = Button::new();
    dismiss_btn.add_css_class("qp-btn-ghost");
    dismiss_btn.set_child(Some(&icon_image("win-close", 14)));
    dismiss_btn.set_tooltip_text(Some(tr(locale, "notif.dismiss")));
    let st_d = Arc::clone(state);
    let nid = item.id.clone();
    let oc_d = on_changed;
    dismiss_btn.connect_clicked(move |_| {
        {
            let mut st = st_d.lock();
            st.notifications.retain(|n| n.id != nid);
            st.persist_notifications();
        }
        oc_d();
    });

    top_row.append(&title);
    top_row.append(&ts_lbl);
    top_row.append(&snooze_btn);
    top_row.append(&dismiss_btn);

    let body = Label::new(Some(&item.body));
    body.add_css_class("qp-muted");
    body.set_wrap(true);
    body.set_halign(Align::Start);

    col.append(&top_row);
    col.append(&body);
    card.append(&col);
    card
}

/// Virtual GPS Mock Location picker (`-90..=90`, `-180..=180`, built-in city presets,
/// saved/recent persistence via `LocationStore`).
pub fn show_location_dialog(parent: &ApplicationWindow, state: AppState) {
    let (locale, current_loc, saved_entries) = {
        let st = state.lock();
        (
            st.locale(),
            st.active_instance().saved_location,
            st.location_store.entries().to_vec(),
        )
    };

    let win = make_modal_window(parent, tr(locale, "gps.title"), 520, 560, true);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    // Status banner.
    let status_banner = GtkBox::new(Orientation::Horizontal, 8);
    status_banner.add_css_class(if current_loc.is_some() {
        "qp-banner-info"
    } else {
        "qp-card"
    });
    status_banner.append(&icon_image("location", 18));
    let status_lbl = Label::new(Some(tr(
        locale,
        if current_loc.is_some() {
            "gps.status_mocked"
        } else {
            "gps.status_host"
        },
    )));
    status_lbl.set_hexpand(true);
    status_lbl.set_halign(Align::Start);
    status_banner.append(&status_lbl);
    root.append(&status_banner);

    // Search / quick paste entry.
    let search_entry = Entry::new();
    search_entry.add_css_class("qp-input");
    search_entry.set_placeholder_text(Some(tr(locale, "gps.search_placeholder")));
    root.append(&search_entry);

    // Lat / Lon grid.
    let grid = Grid::new();
    grid.set_column_spacing(12);
    grid.set_row_spacing(6);
    let lat_lbl = Label::new(Some(tr(locale, "gps.latitude")));
    lat_lbl.set_halign(Align::Start);
    let lon_lbl = Label::new(Some(tr(locale, "gps.longitude")));
    lon_lbl.set_halign(Align::Start);
    let lat_entry = Entry::new();
    lat_entry.add_css_class("qp-input");
    lat_entry.add_css_class("qp-tabular");
    lat_entry.set_hexpand(true);
    let lon_entry = Entry::new();
    lon_entry.add_css_class("qp-input");
    lon_entry.add_css_class("qp-tabular");
    lon_entry.set_hexpand(true);
    if let Some((lat, lon)) = current_loc {
        lat_entry.set_text(&format!("{lat:.6}"));
        lon_entry.set_text(&format!("{lon:.6}"));
    }
    grid.attach(&lat_lbl, 0, 0, 1, 1);
    grid.attach(&lon_lbl, 1, 0, 1, 1);
    grid.attach(&lat_entry, 0, 1, 1, 1);
    grid.attach(&lon_entry, 1, 1, 1, 1);
    root.append(&grid);

    let err_lbl = Label::new(Some(tr(locale, "gps.invalid_coords")));
    err_lbl.add_css_class("qp-banner-error");
    err_lbl.set_visible(false);
    root.append(&err_lbl);

    // City presets row.
    let preset_wrap = gtk4::FlowBox::new();
    preset_wrap.set_selection_mode(gtk4::SelectionMode::None);
    preset_wrap.set_column_spacing(6);
    preset_wrap.set_row_spacing(6);
    for (city, lat, lon) in CITY_PRESETS {
        let btn = Button::with_label(city);
        btn.add_css_class("qp-btn-secondary");
        let la = lat_entry.clone();
        let lo = lon_entry.clone();
        btn.connect_clicked(move |_| {
            la.set_text(&format!("{lat:.6}"));
            lo.set_text(&format!("{lon:.6}"));
        });
        preset_wrap.insert(&btn, -1);
    }
    root.append(&preset_wrap);

    // Saved & Recent list.
    let list_hdr = GtkBox::new(Orientation::Horizontal, 8);
    let saved_lbl = Label::new(Some(tr(locale, "gps.saved_locations")));
    saved_lbl.add_css_class("qp-section-heading");
    saved_lbl.set_hexpand(true);
    saved_lbl.set_halign(Align::Start);
    let bookmark_btn = Button::with_label(tr(locale, "gps.add_bookmark"));
    bookmark_btn.add_css_class("qp-btn-ghost");
    list_hdr.append(&saved_lbl);
    list_hdr.append(&bookmark_btn);
    root.append(&list_hdr);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let saved_box = GtkBox::new(Orientation::Vertical, 4);
    scroll.set_child(Some(&saved_box));
    root.append(&scroll);

    let rebuild_saved = {
        let saved_box = saved_box.clone();
        let state = Arc::clone(&state);
        let lat_entry = lat_entry.clone();
        let lon_entry = lon_entry.clone();
        let entries_ref = Rc::new(RefCell::new(saved_entries));
        Rc::new(move |refresh_from_state: bool| {
            if refresh_from_state {
                *entries_ref.borrow_mut() = state.lock().location_store.entries().to_vec();
            }
            while let Some(c) = saved_box.first_child() {
                saved_box.remove(&c);
            }
            let list = entries_ref.borrow().clone();
            for (idx, item) in list.iter().enumerate() {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.add_css_class(if idx % 2 == 0 {
                    "qp-row-even"
                } else {
                    "qp-row-odd"
                });
                let pick = Button::with_label(&format!(
                    "{} ({:.4}, {:.4})",
                    item.name, item.latitude, item.longitude
                ));
                pick.add_css_class("qp-btn-ghost");
                pick.set_hexpand(true);
                pick.set_halign(Align::Start);
                let la = lat_entry.clone();
                let lo = lon_entry.clone();
                let (ilat, ilon) = (item.latitude, item.longitude);
                pick.connect_clicked(move |_| {
                    la.set_text(&format!("{ilat:.6}"));
                    lo.set_text(&format!("{ilon:.6}"));
                });
                let tag = Label::new(Some(if item.is_recent {
                    tr(locale, "gps.recent_locations")
                } else {
                    ""
                }));
                tag.add_css_class("qp-muted");
                let del = Button::new();
                del.add_css_class("qp-btn-ghost");
                del.set_child(Some(&icon_image("trash", 14)));
                let st_del = Arc::clone(&state);
                let id_del = item.id.clone();
                let sb_del = saved_box.clone();
                let row_del = row.clone();
                del.connect_clicked(move |_| {
                    if let Err(err) = st_del.lock().location_store.remove(&id_del) {
                        warn!(?err, "failed to remove saved location");
                    } else if row_del.parent().is_some() {
                        sb_del.remove(&row_del);
                    }
                });
                row.append(&pick);
                if item.is_recent {
                    row.append(&tag);
                }
                row.append(&del);
                saved_box.append(&row);
            }
        })
    };
    rebuild_saved(false);

    // Quick parse search input ("lat, lon" or city match).
    {
        let la = lat_entry.clone();
        let lo = lon_entry.clone();
        search_entry.connect_changed(move |e| {
            let txt = e.text();
            let trimmed = txt.trim();
            if let Some((a, b)) = trimmed.split_once(',') {
                if let (Ok(lat), Ok(lon)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>()) {
                    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
                        la.set_text(&format!("{lat:.6}"));
                        lo.set_text(&format!("{lon:.6}"));
                    }
                }
            } else {
                let needle = trimmed.to_ascii_lowercase();
                if let Some((_, lat, lon)) = CITY_PRESETS
                    .iter()
                    .find(|(c, _, _)| !needle.is_empty() && c.to_ascii_lowercase().starts_with(&needle))
                {
                    la.set_text(&format!("{lat:.6}"));
                    lo.set_text(&format!("{lon:.6}"));
                }
            }
        });
    }

    let parse_coords = {
        let la = lat_entry.clone();
        let lo = lon_entry.clone();
        let er = err_lbl.clone();
        Rc::new(move || -> Option<(f64, f64)> {
            let lat = la.text().trim().replace(',', ".").parse::<f64>();
            let lon = lo.text().trim().replace(',', ".").parse::<f64>();
            match (lat, lon) {
                (Ok(a), Ok(b))
                    if a.is_finite()
                        && b.is_finite()
                        && (-90.0..=90.0).contains(&a)
                        && (-180.0..=180.0).contains(&b) =>
                {
                    la.remove_css_class("qp-input-error");
                    lo.remove_css_class("qp-input-error");
                    er.set_visible(false);
                    Some((a, b))
                }
                _ => {
                    la.add_css_class("qp-input-error");
                    lo.add_css_class("qp-input-error");
                    er.set_visible(true);
                    None
                }
            }
        })
    };

    // Bookmark current coordinate.
    {
        let st_bm = Arc::clone(&state);
        let parse = Rc::clone(&parse_coords);
        let search = search_entry.clone();
        let rb = Rc::clone(&rebuild_saved);
        bookmark_btn.connect_clicked(move |_| {
            let Some((lat, lon)) = parse() else { return };
            let raw_name = search.text().trim().to_string();
            let name = if raw_name.is_empty() || raw_name.contains(',') {
                format!("{lat:.4}, {lon:.4}")
            } else {
                raw_name
            };
            let entry = SavedLocation {
                id: Uuid::new_v4().to_string(),
                name,
                latitude: lat,
                longitude: lon,
                is_recent: false,
            };
            if let Err(err) = st_bm.lock().location_store.add_saved(entry) {
                warn!(?err, "failed to bookmark location");
            } else {
                rb(true);
            }
        });
    }

    // Footer buttons.
    let footer = GtkBox::new(Orientation::Horizontal, 10);
    let reset_btn = Button::with_label(tr(locale, "gps.reset_location"));
    reset_btn.add_css_class("qp-btn-secondary");
    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let close_btn = Button::with_label(tr(locale, "common.close"));
    close_btn.add_css_class("qp-btn-secondary");
    let apply_btn = Button::with_label(tr(locale, "gps.set_location"));
    apply_btn.add_css_class("qp-btn-primary");
    footer.append(&reset_btn);
    footer.append(&spacer);
    footer.append(&close_btn);
    footer.append(&apply_btn);
    root.append(&footer);

    {
        let st_ap = Arc::clone(&state);
        let parse = Rc::clone(&parse_coords);
        let s_lbl = status_lbl.clone();
        let rb = Rc::clone(&rebuild_saved);
        apply_btn.connect_clicked(move |_| {
            let Some((lat, lon)) = parse() else { return };
            let adb = {
                let mut st = st_ap.lock();
                let clone = {
                    let inst = st.active_instance_mut();
                    inst.saved_location = Some((lat, lon));
                    inst.clone()
                };
                st.persist_instance(&clone);
                if let Err(err) =
                    st.location_store
                        .record_recent(format!("{lat:.4}, {lon:.4}"), lat, lon)
                {
                    debug!(?err, "failed to record recent location");
                }
                st.active_adb()
            };
            s_lbl.set_text(tr(locale, "gps.status_mocked"));
            rb(true);
            if let Some(adb_client) = adb {
                let tx = st_ap.lock().ui_tx.clone();
                thread::spawn(move || {
                    if let Err(err) = set_mock_location(&adb_client, lat, lon) {
                        warn!(?err, "set_mock_location failed");
                        let _ = tx.send(UiEvent::Toast {
                            message: tr(locale, "gps.unsupported").to_string(),
                            is_error: true,
                        });
                    } else {
                        let _ = tx.send(UiEvent::Toast {
                            message: tr(locale, "gps.status_mocked").to_string(),
                            is_error: false,
                        });
                    }
                });
            } else {
                st_ap.lock().toast(tr(locale, "gps.status_mocked"), false);
            }
        });
    }
    {
        let st_rs = Arc::clone(&state);
        let s_lbl = status_lbl.clone();
        reset_btn.connect_clicked(move |_| {
            let adb = {
                let mut st = st_rs.lock();
                let clone = {
                    let inst = st.active_instance_mut();
                    inst.saved_location = None;
                    inst.clone()
                };
                st.persist_instance(&clone);
                st.active_adb()
            };
            s_lbl.set_text(tr(locale, "gps.status_host"));
            if let Some(adb_client) = adb {
                thread::spawn(move || {
                    if let Err(err) = reset_mock_location(&adb_client) {
                        debug!(?err, "reset_mock_location skipped");
                    }
                });
            }
        });
    }
    let win_c = win.clone();
    close_btn.connect_clicked(move |_| win_c.close());

    win.set_child(Some(&root));
    win.present();
}

/// Media Manager browsing screenshots, recordings, and imported shared files.
pub fn show_media_manager(parent: &ApplicationWindow, state: AppState) {
    let (locale, media_base, shared_dir) = {
        let st = state.lock();
        let base = st
            .global
            .media_folder_path
            .clone()
            .unwrap_or_else(|| st.paths.media_dir());
        let shared = st.paths.instance_shared_dir(&st.active_instance_id);
        (st.locale(), base, shared)
    };
    let shots_dir = media_base.join("screenshots");
    let recs_dir = media_base.join("recordings");

    let win = make_modal_window(parent, tr(locale, "media.title"), 680, 500, true);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(16);

    // Header actions.
    let hdr = GtkBox::new(Orientation::Horizontal, 8);
    let tab_shots = Button::with_label(tr(locale, "media.tab_screenshots"));
    let tab_recs = Button::with_label(tr(locale, "media.tab_recordings"));
    let tab_imp = Button::with_label(tr(locale, "media.tab_imported"));
    tab_shots.add_css_class("qp-btn-primary");
    tab_recs.add_css_class("qp-btn-secondary");
    tab_imp.add_css_class("qp-btn-secondary");
    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let import_btn = Button::with_label(tr(locale, "media.import_from_pc"));
    import_btn.add_css_class("qp-btn-secondary");
    let open_dir_btn = Button::with_label(tr(locale, "common.open_folder"));
    open_dir_btn.add_css_class("qp-btn-ghost");
    let refresh_btn = Button::new();
    refresh_btn.add_css_class("qp-btn-ghost");
    refresh_btn.set_child(Some(&icon_image("reset", 16)));
    refresh_btn.set_tooltip_text(Some(tr(locale, "common.refresh")));
    hdr.append(&tab_shots);
    hdr.append(&tab_recs);
    hdr.append(&tab_imp);
    hdr.append(&spacer);
    hdr.append(&import_btn);
    hdr.append(&open_dir_btn);
    hdr.append(&refresh_btn);
    root.append(&hdr);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let list_box = GtkBox::new(Orientation::Vertical, 4);
    scroll.set_child(Some(&list_box));
    root.append(&scroll);

    let active_dir = Rc::new(RefCell::new(shots_dir.clone()));

    let reload = {
        let list_box = list_box.clone();
        let active_dir = Rc::clone(&active_dir);
        let win_r = win.clone();
        let st_r = Arc::clone(&state);
        Rc::new(move || {
            while let Some(c) = list_box.first_child() {
                list_box.remove(&c);
            }
            let dir = active_dir.borrow().clone();
            let items = match list_shared_media(&dir) {
                Ok(v) => v,
                Err(err) => {
                    warn!(?err, dir = %dir.display(), "list_shared_media failed");
                    Vec::new()
                }
            };
            if items.is_empty() {
                let empty = GtkBox::new(Orientation::Vertical, 8);
                empty.set_halign(Align::Center);
                empty.set_valign(Align::Center);
                empty.set_vexpand(true);
                empty.set_margin_top(64);
                empty.append(&icon_image("media-folder", 44));
                let title = Label::new(Some(tr(locale, "media.empty")));
                title.add_css_class("qp-section-heading");
                let hint = Label::new(Some(tr(locale, "media.empty_hint")));
                hint.add_css_class("qp-muted");
                hint.set_wrap(true);
                hint.set_max_width_chars(44);
                hint.set_justify(gtk4::Justification::Center);
                empty.append(&title);
                empty.append(&hint);
                list_box.append(&empty);
                return;
            }
            for (idx, item) in items.into_iter().enumerate() {
                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.add_css_class(if idx % 2 == 0 {
                    "qp-row-even"
                } else {
                    "qp-row-odd"
                });
                let icon_name = match item.kind {
                    MediaKind::Image => "screenshot",
                    MediaKind::Video => "record",
                    MediaKind::Audio => "volume",
                    MediaKind::Other => "folder",
                };
                row.append(&icon_image(icon_name, 18));
                let name_lbl = Label::new(Some(&item.name));
                name_lbl.set_hexpand(true);
                name_lbl.set_halign(Align::Start);
                name_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
                let size_lbl = Label::new(Some(&format_bytes(item.size_bytes)));
                size_lbl.add_css_class("qp-muted");
                size_lbl.add_css_class("qp-tabular");

                let open_btn = Button::new();
                open_btn.add_css_class("qp-btn-ghost");
                open_btn.set_child(Some(&icon_image("folder", 14)));
                let p_open = item.path.clone();
                open_btn.connect_clicked(move |_| {
                    if let Err(err) = open::that(&p_open) {
                        warn!(?err, path = %p_open.display(), "failed to open media item");
                    }
                });

                let export_btn = Button::with_label(tr(locale, "media.export_to_pc"));
                export_btn.add_css_class("qp-btn-ghost");
                let p_exp = item.path.clone();
                let n_exp = item.name.clone();
                let win_e = win_r.clone();
                let st_e = Arc::clone(&st_r);
                export_btn.connect_clicked(move |_| {
                    let dlg = FileDialog::new();
                    dlg.set_initial_name(Some(&n_exp));
                    let p_src = p_exp.clone();
                    let st_cb = Arc::clone(&st_e);
                    dlg.save(Some(&win_e), gio::Cancellable::NONE, move |res| {
                        if let Ok(dest) = res {
                            if let Some(dest_path) = dest.path() {
                                match std::fs::copy(&p_src, &dest_path) {
                                    Ok(_) => st_cb.lock().toast(
                                        tr_fmt(locale, "toast.exported_files", &[("count", "1")]),
                                        false,
                                    ),
                                    Err(err) => st_cb.lock().toast(err.to_string(), true),
                                }
                            }
                        }
                    });
                });

                let del_btn = Button::new();
                del_btn.add_css_class("qp-btn-ghost");
                del_btn.set_child(Some(&icon_image("trash", 14)));
                let p_del = item.path.clone();
                let n_del = item.name.clone();
                let win_d = win_r.clone();
                let lb_d = list_box.clone();
                let row_d = row.clone();
                let st_d = Arc::clone(&st_r);
                del_btn.connect_clicked(move |_| {
                    let p_rm = p_del.clone();
                    let lb_rm = lb_d.clone();
                    let r_rm = row_d.clone();
                    let st_rm = Arc::clone(&st_d);
                    show_confirm_dialog(
                        &win_d,
                        locale,
                        tr(locale, "common.delete"),
                        &n_del,
                        tr(locale, "common.delete"),
                        true,
                        move || match delete_media_file(&p_rm) {
                            Ok(()) => {
                                if r_rm.parent().is_some() {
                                    lb_rm.remove(&r_rm);
                                }
                            }
                            Err(err) => st_rm.lock().toast(tr(locale, err.i18n_key()), true),
                        },
                    );
                });

                row.append(&name_lbl);
                row.append(&size_lbl);
                row.append(&open_btn);
                row.append(&export_btn);
                row.append(&del_btn);
                list_box.append(&row);
            }
        })
    };

    for (idx, (btn, dir)) in [
        (&tab_shots, shots_dir.clone()),
        (&tab_recs, recs_dir.clone()),
        (&tab_imp, shared_dir.clone()),
    ]
    .into_iter()
    .enumerate()
    {
        let ad = Rc::clone(&active_dir);
        let rl = Rc::clone(&reload);
        let b0 = tab_shots.clone();
        let b1 = tab_recs.clone();
        let b2 = tab_imp.clone();
        btn.connect_clicked(move |_| {
            for (bi, b) in [&b0, &b1, &b2].into_iter().enumerate() {
                b.remove_css_class("qp-btn-primary");
                b.remove_css_class("qp-btn-secondary");
                b.add_css_class(if bi == idx {
                    "qp-btn-primary"
                } else {
                    "qp-btn-secondary"
                });
            }
            *ad.borrow_mut() = dir.clone();
            rl();
        });
    }

    {
        let st_imp = Arc::clone(&state);
        let win_i = win.clone();
        let rl = Rc::clone(&reload);
        import_btn.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let filter = FileFilter::new();
            for pat in ["*.png", "*.jpg", "*.jpeg", "*.gif", "*.webp", "*.mp4", "*.mkv", "*.mp3"] {
                filter.add_pattern(pat);
            }
            let filters = gio::ListStore::new::<FileFilter>();
            filters.append(&filter);
            dlg.set_filters(Some(&filters));
            let st_cb = Arc::clone(&st_imp);
            let rl_cb = Rc::clone(&rl);
            dlg.open(Some(&win_i), gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res {
                    if let Some(p) = file.path() {
                        st_cb.lock().import_media_file(p);
                        let rl_c = Rc::clone(&rl_cb);
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(500),
                            move || rl_c(),
                        );
                    }
                }
            });
        });
    }
    {
        let ad = Rc::clone(&active_dir);
        let st_o = Arc::clone(&state);
        open_dir_btn.connect_clicked(move |_| {
            let d = ad.borrow().clone();
            if let Err(err) = open_media_folder(&d) {
                st_o.lock().toast(tr(locale, err.i18n_key()), true);
            }
        });
    }
    {
        let rl = Rc::clone(&reload);
        refresh_btn.connect_clicked(move |_| rl());
    }

    reload();
    win.set_child(Some(&root));
    win.present();
}

/// Close / Minimize-to-Tray choice dialog (`490 px`) plus Advanced Exit guard when
/// screen recording, macro playback/recording, or action sync is active.
pub fn show_exit_dialog(
    parent: &ApplicationWindow,
    state: AppState,
    on_quit_confirmed: impl Fn() + 'static,
) {
    let (locale, rec_active, macro_active, sync_active) = {
        let st = state.lock();
        let h = st.active_input_handle();
        let macro_on = h.as_ref().is_some_and(|ih| {
            ih.is_macro_recording() || ih.macro_status().state != PlaybackState::Idle
        });
        let sync_on = h
            .as_ref()
            .is_some_and(|ih| matches!(ih.sync_state().role, SyncRole::Leader));
        (st.locale(), st.is_recording(), macro_on, sync_on)
    };

    if rec_active || macro_active || sync_active {
        let win = make_modal_window(
            parent,
            tr(locale, "dialog.exit_advanced_title"),
            440,
            -1,
            false,
        );
        let root = GtkBox::new(Orientation::Vertical, 12);
        root.set_margin_start(24);
        root.set_margin_end(24);
        root.set_margin_top(18);
        root.set_margin_bottom(20);

        for (on, key) in [
            (rec_active, "dialog.exit_active_recording"),
            (macro_active, "dialog.exit_active_macro"),
            (sync_active, "dialog.exit_active_sync"),
        ] {
            if on {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.add_css_class("qp-banner-warn");
                row.append(&icon_image("warning", 16));
                let l = Label::new(Some(tr(locale, key)));
                l.set_wrap(true);
                l.set_halign(Align::Start);
                row.append(&l);
                root.append(&row);
            }
        }

        let footer = GtkBox::new(Orientation::Horizontal, 10);
        footer.set_halign(Align::End);
        let no_btn = Button::with_label(tr(locale, "common.no"));
        no_btn.add_css_class("qp-btn-secondary");
        no_btn.set_size_request(120, -1);
        let yes_btn = Button::with_label(tr(locale, "common.yes"));
        yes_btn.add_css_class("qp-btn-danger");
        yes_btn.set_size_request(120, -1);
        footer.append(&no_btn);
        footer.append(&yes_btn);
        root.append(&footer);

        let win_c = win.clone();
        no_btn.connect_clicked(move |_| win_c.close());
        let win_y = win.clone();
        yes_btn.connect_clicked(move |_| {
            win_y.close();
            on_quit_confirmed();
        });
        win.set_child(Some(&root));
        win.present();
        return;
    }

    let win = make_modal_window(parent, tr(locale, "dialog.exit_title"), 490, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(16);
    root.set_margin_bottom(18);

    let prompt = Label::new(Some(tr(locale, "dialog.exit_prompt")));
    prompt.add_css_class("qp-muted");
    prompt.set_halign(Align::Start);
    root.append(&prompt);

    let radio_tray = CheckButton::with_label(tr(locale, "dialog.exit_tray"));
    let tray_desc = Label::new(Some(tr(locale, "dialog.exit_tray_desc")));
    tray_desc.add_css_class("qp-muted");
    tray_desc.set_halign(Align::Start);
    tray_desc.set_margin_start(24);

    let radio_quit = CheckButton::with_label(tr(locale, "dialog.exit_quit"));
    radio_quit.set_group(Some(&radio_tray));
    radio_quit.set_active(true);
    let quit_desc = Label::new(Some(tr(locale, "dialog.exit_quit_desc")));
    quit_desc.add_css_class("qp-muted");
    quit_desc.set_halign(Align::Start);
    quit_desc.set_margin_start(24);

    root.append(&radio_tray);
    root.append(&tray_desc);
    root.append(&radio_quit);
    root.append(&quit_desc);

    let dont_ask = CheckButton::with_label(tr(locale, "common.dont_show_again"));
    let hint = Label::new(Some(tr(locale, "dialog.exit_later_hint")));
    hint.add_css_class("qp-muted");
    hint.set_halign(Align::Start);
    hint.set_margin_start(24);
    root.append(&Separator::new(Orientation::Horizontal));
    root.append(&dont_ask);
    root.append(&hint);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let action_btn = Button::with_label(tr(locale, "dialog.exit_quit_btn"));
    action_btn.add_css_class("qp-btn-danger");
    footer.append(&cancel_btn);
    footer.append(&action_btn);
    root.append(&footer);

    {
        let ab = action_btn.clone();
        let rt = radio_tray.clone();
        radio_tray.connect_toggled(move |_| {
            if rt.is_active() {
                ab.set_label(tr(locale, "dialog.exit_minimize_btn"));
                ab.remove_css_class("qp-btn-danger");
                ab.add_css_class("qp-btn-primary");
            } else {
                ab.set_label(tr(locale, "dialog.exit_quit_btn"));
                ab.remove_css_class("qp-btn-primary");
                ab.add_css_class("qp-btn-danger");
            }
        });
    }

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());

    let win_a = win.clone();
    let parent_c = parent.clone();
    let st_a = Arc::clone(&state);
    action_btn.connect_clicked(move |_| {
        let minimize = radio_tray.is_active();
        if dont_ask.is_active() {
            let mut st = st_a.lock();
            st.global.confirm_on_close = false;
            st.persist_global();
            let inst_clone = {
                let inst = st.active_instance_mut();
                inst.dialogs.show_minimize_popup_on_close = false;
                inst.clone()
            };
            st.persist_instance(&inst_clone);
        }
        win_a.close();
        if minimize {
            parent_c.minimize();
        } else {
            on_quit_confirmed();
        }
    });

    win.set_child(Some(&root));
    win.present();
}

/// Trouble-Starting / Crash Recovery dialog (`768x460`) with offline remediation cards.
pub fn show_recovery_dialog(
    parent: &ApplicationWindow,
    state: AppState,
    id: InstanceId,
    reason: String,
) {
    let (locale, paths) = {
        let st = state.lock();
        (st.locale(), st.paths.clone())
    };
    let win = make_modal_window(parent, tr(locale, "recovery.title"), 768, 460, false);
    let root = GtkBox::new(Orientation::Vertical, 16);
    root.set_margin_start(24);
    root.set_margin_end(24);
    root.set_margin_top(20);
    root.set_margin_bottom(20);

    let sub = Label::new(Some(tr(locale, "recovery.subtitle")));
    sub.add_css_class("qp-muted");
    sub.set_halign(Align::Start);
    root.append(&sub);

    let cards = GtkBox::new(Orientation::Horizontal, 14);
    cards.set_homogeneous(true);
    cards.set_vexpand(true);

    let make_card = |icon: &str, heading_key: &str, btn_key: &str, btn_class: &str| {
        let card = GtkBox::new(Orientation::Vertical, 12);
        card.add_css_class("qp-card");
        card.set_valign(Align::Fill);
        let img = icon_image(icon, 64);
        img.set_halign(Align::Center);
        img.set_margin_top(12);
        let lbl = Label::new(Some(tr(locale, heading_key)));
        lbl.set_wrap(true);
        lbl.set_justify(Justification::Center);
        lbl.set_vexpand(true);
        let btn = Button::with_label(tr(locale, btn_key));
        btn.add_css_class(btn_class);
        card.append(&img);
        card.append(&lbl);
        card.append(&btn);
        (card, btn)
    };

    let (c_restart, b_restart) = make_card(
        "reset",
        "recovery.restart_instance",
        "recovery.restart_instance",
        "qp-btn-primary",
    );
    let (c_gfx, b_gfx) = make_card(
        "warning",
        "recovery.switch_graphics",
        "recovery.switch_graphics",
        "qp-btn-secondary",
    );
    let (c_logs, b_logs) = make_card(
        "download",
        "recovery.export_logs",
        "about.export_bundle",
        "qp-btn-secondary",
    );
    cards.append(&c_restart);
    cards.append(&c_gfx);
    cards.append(&c_logs);
    root.append(&cards);

    if !reason.trim().is_empty() {
        let exp = Expander::new(Some(tr(locale, "common.technical_details")));
        let detail = Label::new(Some(&reason));
        detail.add_css_class("qp-muted");
        detail.set_selectable(true);
        detail.set_wrap(true);
        detail.set_halign(Align::Start);
        let sc = ScrolledWindow::new();
        sc.set_max_content_height(90);
        sc.set_child(Some(&detail));
        exp.set_child(Some(&sc));
        root.append(&exp);
    }

    let footer = GtkBox::new(Orientation::Horizontal, 16);
    footer.set_halign(Align::Center);
    let ret_btn = Button::with_label(tr(locale, "common.back"));
    ret_btn.add_css_class("qp-btn-secondary");
    ret_btn.set_size_request(180, -1);
    let close_btn = Button::with_label(tr(locale, "common.close"));
    close_btn.add_css_class("qp-btn-danger");
    close_btn.set_size_request(180, -1);
    footer.append(&ret_btn);
    footer.append(&close_btn);
    root.append(&footer);

    {
        let st_r = Arc::clone(&state);
        let id_r = id.clone();
        let win_r = win.clone();
        b_restart.connect_clicked(move |_| {
            let mut st = st_r.lock();
            st.stop_instance(&id_r);
            if let Err(err) = st.start_instance(&id_r) {
                st.toast(err, true);
            }
            win_r.close();
        });
    }
    {
        let st_g = Arc::clone(&state);
        let id_g = id.clone();
        let win_g = win.clone();
        b_gfx.connect_clicked(move |_| {
            let mut st = st_g.lock();
            st.stop_instance(&id_g);
            if let Some(inst) = st.instances.get_mut(&id_g) {
                inst.graphics.renderer_api = match inst.graphics.renderer_api {
                    RendererMode::MesaVenus | RendererMode::RutabagaVulkan => RendererMode::VirGl,
                    RendererMode::VirGl | RendererMode::Software => RendererMode::Software,
                };
                let clone = inst.clone();
                st.persist_instance(&clone);
            }
            if let Err(err) = st.start_instance(&id_g) {
                st.toast(err, true);
            }
            win_g.close();
        });
    }
    {
        let win_l = win.clone();
        let st_l = Arc::clone(&state);
        let id_l = id;
        b_logs.connect_clicked(move |_| {
            let dlg = FileDialog::new();
            let paths_c = paths.clone();
            let id_c = id_l.clone();
            let st_cb = Arc::clone(&st_l);
            dlg.select_folder(Some(&win_l), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(dest_dir) = folder.path() {
                        spawn_export_diagnostics(st_cb.clone(), paths_c.clone(), id_c.clone(), dest_dir, locale);
                    }
                }
            });
        });
    }
    let w1 = win.clone();
    ret_btn.connect_clicked(move |_| w1.close());
    let w2 = win.clone();
    close_btn.connect_clicked(move |_| w2.close());

    win.set_child(Some(&root));
    win.present();
}

pub fn spawn_export_diagnostics(
    state: AppState,
    paths: qp_core::paths::AppPaths,
    id: InstanceId,
    dest_dir: PathBuf,
    locale: Locale,
) {
    let tx = state.lock().ui_tx.clone();
    thread::Builder::new()
        .name("qp-diag-export".to_string())
        .spawn(move || match export_diagnostic_bundle(&paths, &id, &dest_dir) {
            Ok(out) => {
                let _ = tx.send(UiEvent::Toast {
                    message: format!("{}: {}", tr(locale, "common.saved"), out.display()),
                    is_error: false,
                });
            }
            Err(err) => {
                warn!(?err, "diagnostic bundle export failed");
                let _ = tx.send(UiEvent::Toast {
                    message: tr(locale, err.i18n_key()).to_string(),
                    is_error: true,
                });
            }
        })
        .ok();
}

/// Offline performance checklist dialog showing live KVM, GPU, CPU, and RAM status.
pub fn show_performance_tips_dialog(parent: &ApplicationWindow, state: AppState) {
    let (locale, kvm_ok, gpu_name, vcpu, ram_mb, renderer) = {
        let st = state.lock();
        let inst = st.active_instance();
        (
            st.locale(),
            st.host_caps.kvm_accessible,
            st.selected_gpu
                .as_ref()
                .map(|g| g.name.clone())
                .unwrap_or_else(|| tr(st.locale(), "graphics.renderer_software").to_string()),
            inst.vcpu_count,
            inst.ram_mb,
            inst.graphics.renderer_api,
        )
    };
    let limits = detect_host_limits();
    let win = make_modal_window(parent, tr(locale, "menu.perf_tips"), 500, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let body = Label::new(Some(tr(locale, "menu.perf_tips_body")));
    body.set_wrap(true);
    body.set_halign(Align::Start);
    root.append(&body);

    let make_row = |icon: &str, banner_cls: &str, text: String| {
        let r = GtkBox::new(Orientation::Horizontal, 8);
        r.add_css_class(banner_cls);
        r.append(&icon_image(icon, 16));
        let l = Label::new(Some(&text));
        l.set_wrap(true);
        l.set_halign(Align::Start);
        r.append(&l);
        r
    };

    root.append(&make_row(
        if kvm_ok { "check" } else { "warning" },
        if kvm_ok { "qp-banner-success" } else { "qp-banner-warn" },
        tr(
            locale,
            if kvm_ok {
                "wizard.kvm_ok"
            } else {
                "wizard.kvm_missing"
            },
        )
        .to_string(),
    ));
    root.append(&make_row(
        if renderer.is_hardware() { "check" } else { "warning" },
        if renderer.is_hardware() { "qp-banner-info" } else { "qp-banner-warn" },
        format!("{}: {gpu_name} ({})", tr(locale, "about.gpu_active"), renderer.as_str()),
    ));
    root.append(&make_row(
        "info",
        "qp-card",
        format!(
            "{}: {vcpu} / {} · {}: {ram_mb} / {} MB",
            tr(locale, "engine.cpu_cores"),
            limits.logical_cores,
            tr(locale, "engine.ram"),
            limits.total_ram_mb
        ),
    ));

    let close_btn = Button::with_label(tr(locale, "common.close"));
    close_btn.add_css_class("qp-btn-primary");
    close_btn.set_halign(Align::End);
    let win_c = win.clone();
    close_btn.connect_clicked(move |_| win_c.close());
    root.append(&close_btn);

    win.set_child(Some(&root));
    win.present();
}

/// Confirm uninstall dialog respecting system-app protection.
pub fn show_confirm_uninstall_dialog(parent: &ApplicationWindow, state: AppState, app: AppEntry) {
    let locale = state.lock().locale();
    if app.is_system {
        show_info_dialog(
            parent,
            locale,
            tr(locale, "home.uninstall_confirm_title"),
            tr(locale, "home.uninstall_system_denied"),
            "warning",
        );
        return;
    }
    let body = tr_fmt(locale, "home.uninstall_confirm_body", &[("app", &app.label)]);
    let pkg = app.package_id;
    show_confirm_dialog(
        parent,
        locale,
        tr(locale, "home.uninstall_confirm_title"),
        &body,
        tr(locale, "common.delete"),
        true,
        move || {
            state.lock().uninstall_app_async(pkg.clone());
        },
    );
}

/// Direct Unicode text input modal calling `send_unicode_text_async`.
pub fn show_paste_text_dialog(parent: &ApplicationWindow, state: AppState) {
    let locale = state.lock().locale();
    let win = make_modal_window(parent, tr(locale, "paste.title"), 440, 260, true);
    let root = GtkBox::new(Orientation::Vertical, 10);
    root.set_margin_start(18);
    root.set_margin_end(18);
    root.set_margin_top(16);
    root.set_margin_bottom(16);

    let hint = Label::new(Some(tr(locale, "paste.hint")));
    hint.add_css_class("qp-muted");
    hint.set_wrap(true);
    hint.set_halign(Align::Start);
    root.append(&hint);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let tv = TextView::new();
    tv.add_css_class("qp-input");
    tv.set_wrap_mode(gtk4::WrapMode::WordChar);
    scroll.set_child(Some(&tv));
    root.append(&scroll);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);
    let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
    cancel_btn.add_css_class("qp-btn-secondary");
    let send_btn = Button::with_label(tr(locale, "paste.send"));
    send_btn.add_css_class("qp-btn-primary");
    footer.append(&cancel_btn);
    footer.append(&send_btn);
    root.append(&footer);

    let win_c = win.clone();
    cancel_btn.connect_clicked(move |_| win_c.close());
    let win_s = win.clone();
    send_btn.connect_clicked(move |_| {
        let buf = tv.buffer();
        let text = buf
            .text(&buf.start_iter(), &buf.end_iter(), false)
            .to_string();
        if !text.is_empty() {
            state.lock().send_unicode_text_async(text);
        }
        win_s.close();
    });

    win.set_child(Some(&root));
    win.present();
}

/// Gamepad controls dialog: detection toggle, native mode selector, connected list, and guide link.
pub fn show_gamepad_dialog(parent: &ApplicationWindow, state: AppState) {
    let (locale, detect_en, vib_en, native_mode, controllers) = {
        let st = state.lock();
        let pads = st
            .active_input_handle()
            .map(|h| h.connected_gamepads())
            .unwrap_or_default();
        (
            st.locale(),
            st.global.gamepad_detection_enabled,
            st.global.gamepad_vibration_enabled,
            st.active_instance().gamepad.native_mode,
            pads,
        )
    };

    let win = make_modal_window(parent, tr(locale, "gamepad.section_title"), 460, -1, false);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    let detect_cb = CheckButton::with_label(tr(locale, "gamepad.enable_detection"));
    detect_cb.set_active(detect_en);
    root.append(&detect_cb);

    let mode_box = GtkBox::new(Orientation::Vertical, 6);
    mode_box.set_sensitive(detect_en);
    let mode_lbl = Label::new(Some(tr(locale, "gamepad.native_mode")));
    mode_lbl.set_halign(Align::Start);
    mode_box.append(&mode_lbl);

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
    let radio_row = GtkBox::new(Orientation::Horizontal, 16);
    radio_row.append(&r_auto);
    radio_row.append(&r_on);
    radio_row.append(&r_off);
    mode_box.append(&radio_row);

    let warn_box = GtkBox::new(Orientation::Horizontal, 8);
    warn_box.add_css_class("qp-banner-warn");
    warn_box.append(&icon_image("warning", 16));
    let warn_lbl = Label::new(Some(tr(locale, "gamepad.native_warn")));
    warn_lbl.set_wrap(true);
    warn_box.append(&warn_lbl);
    warn_box.set_visible(native_mode == NativeGamepadMode::ForceOn);
    mode_box.append(&warn_box);
    root.append(&mode_box);

    let vib_cb = CheckButton::with_label(tr(locale, "gamepad.vibration"));
    vib_cb.set_active(vib_en);
    root.append(&vib_cb);

    root.append(&Separator::new(Orientation::Horizontal));

    let pad_card = GtkBox::new(Orientation::Vertical, 4);
    pad_card.add_css_class("qp-card");
    let count_lbl = Label::new(Some(&format!(
        "{}: {}",
        tr(locale, "gamepad.tab_pad"),
        controllers.len()
    )));
    count_lbl.add_css_class("qp-tabular");
    count_lbl.set_halign(Align::Start);
    pad_card.append(&count_lbl);
    for (slot, name) in controllers {
        let l = Label::new(Some(&format!("#{slot}  {name}")));
        l.add_css_class("qp-muted");
        l.set_halign(Align::Start);
        pad_card.append(&l);
    }
    root.append(&pad_card);

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    let guide_btn = Button::with_label(tr(locale, "menu.shortcuts_guide"));
    guide_btn.add_css_class("qp-btn-secondary");
    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let close_btn = Button::with_label(tr(locale, "common.close"));
    close_btn.add_css_class("qp-btn-primary");
    footer.append(&guide_btn);
    footer.append(&spacer);
    footer.append(&close_btn);
    root.append(&footer);

    let push_cfg = {
        let st_p = Arc::clone(&state);
        let d_cb = detect_cb.clone();
        let v_cb = vib_cb.clone();
        let ra = r_auto.clone();
        let ro = r_on.clone();
        let mb = mode_box.clone();
        let wb = warn_box.clone();
        Rc::new(move || {
            let det = d_cb.is_active();
            let vib = v_cb.is_active();
            let mode = if ro.is_active() {
                NativeGamepadMode::ForceOn
            } else if ra.is_active() {
                NativeGamepadMode::Auto
            } else {
                NativeGamepadMode::ForceOff
            };
            mb.set_sensitive(det);
            wb.set_visible(mode == NativeGamepadMode::ForceOn);
            let mut st = st_p.lock();
            st.global.gamepad_detection_enabled = det;
            st.global.gamepad_vibration_enabled = vib;
            st.persist_global();
            let clone = {
                let inst = st.active_instance_mut();
                inst.gamepad.native_mode = mode;
                inst.clone()
            };
            st.persist_instance(&clone);
            if let Some(h) = st.active_input_handle() {
                let mut gp = GamepadConfig::from_settings(&st.active_scheme_file.gamepad_settings);
                gp.enabled = det;
                gp.mode = match mode {
                    NativeGamepadMode::ForceOn => GamepadMode::Native,
                    NativeGamepadMode::ForceOff | NativeGamepadMode::Auto => GamepadMode::Mapped,
                };
                if let Err(err) = h.set_gamepad_config(gp) {
                    debug!(?err, "failed to push gamepad config");
                }
            }
        })
    };

    for cb in [&detect_cb, &vib_cb, &r_auto, &r_on, &r_off] {
        let pc = Rc::clone(&push_cfg);
        cb.connect_toggled(move |_| pc());
    }
    let st_g = Arc::clone(&state);
    let win_g = win.clone();
    guide_btn.connect_clicked(move |_| {
        win_g.close();
        st_g.lock().emit(UiEvent::OpenControlsGuide);
    });
    let win_c = win.clone();
    close_btn.connect_clicked(move |_| win_c.close());

    win.set_child(Some(&root));
    win.present();
}

/// Checks whether a directory path is writable by creating and deleting a temporary probe file.
pub fn is_dir_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".qp-write-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Shared slot for lazily initialized UI list-rebuild callbacks.
pub type RebuildSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Small helper to avoid repeating `Cell<bool>` guards during programmatic widget updates.
pub fn with_guard(guard: &Rc<Cell<bool>>, f: impl FnOnce()) {
    if guard.get() {
        return;
    }
    guard.set(true);
    f();
    guard.set(false);
}
