//! Operations Synchronizer window: leader badge, checklist of eligible running follower
//! instances, orientation-mismatch indicators, opt-in macro sync toggle, and Start/Pause/Stop.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gtk4::prelude::*;
use gtk4::{
    Align, ApplicationWindow, Box as GtkBox, Button, CheckButton, Label, Orientation,
    ScrolledWindow, Separator, Switch,
};
use qp_core::i18n::tr;
use qp_core::models::InstanceId;
use qp_input::sync::{SyncRole, SyncTarget};
use qp_input::worker::InputHandle;

use crate::assets::icon_image;
use crate::dialogs::make_modal_window;
use crate::state::{AppState, UiEvent};

type FollowerRow = (CheckButton, Option<InputHandle>);

pub fn show(parent: &ApplicationWindow, state: AppState) {
    let (locale, leader_id, leader_name, leader_handle, running_rows, sync_state) = {
        let st = state.lock();
        let lid = st.active_instance_id.clone();
        let lname = st.active_instance().display_name.clone();
        let lhandle = st.active_input_handle();
        let running_ids: Vec<InstanceId> = st.running.keys().cloned().collect();
        let eligible = st.sync_registry.lock().eligible_followers(&lid, &running_ids);
        let rows: Vec<(InstanceId, String, bool, Option<InputHandle>)> = eligible
            .into_iter()
            .map(|id| {
                let name = st
                    .instances
                    .get(&id)
                    .map(|i| i.display_name.clone())
                    .unwrap_or_else(|| id.to_string());
                let h = st.running.get(&id).and_then(|r| r.input_handle.clone());
                let leader_q = lhandle
                    .as_ref()
                    .is_some_and(|lh| lh.viewport().orientation.is_quarter_turn());
                let mismatch = h
                    .as_ref()
                    .is_some_and(|fh| fh.viewport().orientation.is_quarter_turn() != leader_q);
                (id, name, mismatch, h)
            })
            .collect();
        let sstate = lhandle
            .as_ref()
            .map(|h| h.sync_state())
            .unwrap_or_default();
        (st.locale(), lid, lname, lhandle, rows, sstate)
    };

    let win = make_modal_window(parent, tr(locale, "sync.title"), 460, 440, true);
    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_start(20);
    root.set_margin_end(20);
    root.set_margin_top(18);
    root.set_margin_bottom(18);

    // Leader badge & live status banner.
    let status_card = GtkBox::new(Orientation::Horizontal, 10);
    let is_leading = matches!(sync_state.role, SyncRole::Leader);
    status_card.add_css_class(if is_leading && !sync_state.paused {
        "qp-banner-success"
    } else if sync_state.paused {
        "qp-banner-warn"
    } else {
        "qp-card"
    });
    status_card.append(&icon_image("sync", 20));
    let status_col = GtkBox::new(Orientation::Vertical, 2);
    status_col.set_hexpand(true);
    let leader_lbl = Label::new(Some(&format!("{leader_name} ({leader_id})")));
    leader_lbl.set_halign(Align::Start);
    let status_lbl = Label::new(Some(tr(
        locale,
        if sync_state.paused {
            "sync.paused_badge"
        } else if is_leading {
            "sync.active_title"
        } else {
            "sync.active_desc"
        },
    )));
    status_lbl.add_css_class("qp-muted");
    status_lbl.set_wrap(true);
    status_lbl.set_halign(Align::Start);
    status_col.append(&leader_lbl);
    status_col.append(&status_lbl);
    status_card.append(&status_col);
    root.append(&status_card);

    // Empty state when no other running windows exist.
    if running_rows.is_empty() {
        let empty = GtkBox::new(Orientation::Vertical, 10);
        empty.set_vexpand(true);
        empty.set_valign(Align::Center);
        empty.set_halign(Align::Center);
        empty.append(&icon_image("multi-instance", 48));
        let et = Label::new(Some(tr(locale, "sync.empty_title")));
        et.add_css_class("qp-section-heading");
        let eh = Label::new(Some(tr(locale, "sync.empty_hint")));
        eh.add_css_class("qp-muted");
        eh.set_wrap(true);
        eh.set_max_width_chars(36);
        let open_mim = Button::with_label(tr(locale, "sync.launch_mim"));
        open_mim.add_css_class("qp-btn-primary");
        let st_m = Arc::clone(&state);
        let win_m = win.clone();
        open_mim.connect_clicked(move |_| {
            win_m.close();
            st_m.lock().emit(UiEvent::OpenMultiInstance);
        });
        empty.append(&et);
        empty.append(&eh);
        empty.append(&open_mim);
        root.append(&empty);

        let close_btn = Button::with_label(tr(locale, "common.close"));
        close_btn.add_css_class("qp-btn-secondary");
        close_btn.set_halign(Align::End);
        let win_c = win.clone();
        close_btn.connect_clicked(move |_| win_c.close());
        root.append(&close_btn);
        win.set_child(Some(&root));
        win.present();
        return;
    }

    // Select all checkbox.
    let select_all = CheckButton::with_label(tr(locale, "common.select_all"));
    root.append(&select_all);

    let scroll = ScrolledWindow::new();
    scroll.set_vexpand(true);
    let list_box = GtkBox::new(Orientation::Vertical, 4);
    let checks: Rc<RefCell<Vec<FollowerRow>>> = Rc::new(RefCell::new(Vec::new()));

    for (idx, (id, name, mismatch, handle)) in running_rows.into_iter().enumerate() {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.add_css_class(if idx % 2 == 0 {
            "qp-row-even"
        } else {
            "qp-row-odd"
        });
        let cb = CheckButton::with_label(&format!("{name} ({id})"));
        cb.set_hexpand(true);
        cb.set_active(sync_state.follower_ids.contains(&id));
        cb.set_sensitive(handle.is_some());
        row.append(&cb);

        if mismatch {
            let warn_icon = icon_image("warning", 16);
            warn_icon.set_tooltip_text(Some(tr(locale, "sync.aspect_mismatch")));
            row.append(&warn_icon);
        }
        list_box.append(&row);
        checks.borrow_mut().push((cb, handle));
    }
    scroll.set_child(Some(&list_box));
    root.append(&scroll);

    // Select-all wiring.
    {
        let checks_sa = Rc::clone(&checks);
        select_all.connect_toggled(move |sa| {
            let active = sa.is_active();
            for (cb, handle) in checks_sa.borrow().iter() {
                if handle.is_some() {
                    cb.set_active(active);
                }
            }
        });
    }

    // Opt-in macro sync toggle.
    root.append(&Separator::new(Orientation::Horizontal));
    let macro_row = GtkBox::new(Orientation::Horizontal, 10);
    let macro_lbl = Label::new(Some(&format!(
        "{} — {}",
        tr(locale, "sync.title"),
        tr(locale, "macro.title")
    )));
    macro_lbl.set_hexpand(true);
    macro_lbl.set_halign(Align::Start);
    let macro_sw = Switch::new();
    macro_sw.set_active(false);
    macro_row.append(&macro_lbl);
    macro_row.append(&macro_sw);
    root.append(&macro_row);

    {
        let lh = leader_handle.clone();
        macro_sw.connect_active_notify(move |sw| {
            if let Some(ref h) = lh {
                if let Err(err) = h.sync_set_macro_enabled(sw.is_active()) {
                    tracing::debug!(?err, "failed to toggle macro sync");
                }
            }
        });
    }

    // Controls footer: Start / Pause / Stop / Close.
    let footer = GtkBox::new(Orientation::Horizontal, 8);
    let start_btn = Button::with_label(tr(locale, "common.start"));
    start_btn.add_css_class("qp-btn-primary");
    start_btn.set_sensitive(leader_handle.is_some());

    let pause_btn = Button::with_label(tr(
        locale,
        if sync_state.paused {
            "common.resume"
        } else {
            "common.pause"
        },
    ));
    pause_btn.add_css_class("qp-btn-secondary");
    pause_btn.set_sensitive(is_leading);

    let stop_btn = Button::with_label(tr(locale, "common.stop"));
    stop_btn.add_css_class("qp-btn-danger");
    stop_btn.set_sensitive(is_leading);

    let spacer = GtkBox::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    let close_btn = Button::with_label(tr(locale, "common.close"));
    close_btn.add_css_class("qp-btn-secondary");

    footer.append(&start_btn);
    footer.append(&pause_btn);
    footer.append(&stop_btn);
    footer.append(&spacer);
    footer.append(&close_btn);
    root.append(&footer);

    {
        let lh = leader_handle.clone();
        let checks_st = Rc::clone(&checks);
        let st_s = Arc::clone(&state);
        let s_lbl = status_lbl.clone();
        let s_card = status_card.clone();
        let pb = pause_btn.clone();
        let sb = stop_btn.clone();
        let m_sw = macro_sw.clone();
        start_btn.connect_clicked(move |_| {
            let Some(ref h) = lh else { return };
            let followers: Vec<Arc<dyn SyncTarget>> = checks_st
                .borrow()
                .iter()
                .filter_map(|(cb, fh)| {
                    if cb.is_active() {
                        fh.clone().map(|x| Arc::new(x) as Arc<dyn SyncTarget>)
                    } else {
                        None
                    }
                })
                .collect();
            if followers.is_empty() {
                return;
            }
            if let Err(err) = h.sync_set_macro_enabled(m_sw.is_active()) {
                tracing::debug!(?err, "failed to apply macro sync flag");
            }
            match h.sync_start(followers) {
                Ok(()) => {
                    s_card.remove_css_class("qp-card");
                    s_card.remove_css_class("qp-banner-warn");
                    s_card.add_css_class("qp-banner-success");
                    s_lbl.set_text(tr(locale, "sync.active_title"));
                    pb.set_sensitive(true);
                    pb.set_label(tr(locale, "common.pause"));
                    sb.set_sensitive(true);
                    let st = st_s.lock();
                    st.toast(tr(locale, "sync.started"), false);
                    st.emit(UiEvent::SyncStateChanged);
                }
                Err(err) => {
                    st_s.lock().toast(err.to_string(), true);
                }
            }
        });
    }
    {
        let lh = leader_handle.clone();
        let pb = pause_btn.clone();
        let s_lbl = status_lbl.clone();
        let s_card = status_card.clone();
        let st_p = Arc::clone(&state);
        pause_btn.connect_clicked(move |_| {
            let Some(ref h) = lh else { return };
            let next_paused = !h.sync_state().paused;
            if let Err(err) = h.sync_set_paused(next_paused) {
                st_p.lock().toast(err.to_string(), true);
                return;
            }
            if next_paused {
                pb.set_label(tr(locale, "common.resume"));
                s_lbl.set_text(tr(locale, "sync.paused_badge"));
                s_card.remove_css_class("qp-banner-success");
                s_card.add_css_class("qp-banner-warn");
            } else {
                pb.set_label(tr(locale, "common.pause"));
                s_lbl.set_text(tr(locale, "sync.active_title"));
                s_card.remove_css_class("qp-banner-warn");
                s_card.add_css_class("qp-banner-success");
            }
            st_p.lock().emit(UiEvent::SyncStateChanged);
        });
    }
    {
        let lh = leader_handle;
        let pb = pause_btn;
        let sb = stop_btn;
        let s_lbl = status_lbl;
        let s_card = status_card;
        let st_stop = Arc::clone(&state);
        sb.clone().connect_clicked(move |_| {
            let Some(ref h) = lh else { return };
            if let Err(err) = h.sync_stop() {
                st_stop.lock().toast(err.to_string(), true);
                return;
            }
            s_card.remove_css_class("qp-banner-success");
            s_card.remove_css_class("qp-banner-warn");
            s_card.add_css_class("qp-card");
            s_lbl.set_text(tr(locale, "sync.active_desc"));
            pb.set_sensitive(false);
            sb.set_sensitive(false);
            let st = st_stop.lock();
            st.toast(tr(locale, "sync.stopped"), false);
            st.emit(UiEvent::SyncStateChanged);
        });
    }
    let win_c = win.clone();
    close_btn.connect_clicked(move |_| win_c.close());

    win.set_child(Some(&root));
    win.present();
}
