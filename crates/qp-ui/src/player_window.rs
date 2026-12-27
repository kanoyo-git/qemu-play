//! Frameless main player window (`1280x760`, min `200x200`, `40 px` topbar, `60 px` collapsible
//! right sidebar with 15 dynamic + 5 static tools and automatic `More` overflow, Local Home grid,
//! live zero-copy guest viewport, fullscreen edge-reveal bars, popovers, and shortcut dispatch).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gdk4::prelude::*;
use gdk4::{SurfaceEdge, Texture};
use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown,
    EventControllerKey, EventControllerMotion, FileDialog, FileFilter, FlowBox, GestureClick,
    Image, Label, Orientation, Overlay, Popover, Revealer, RevealerTransitionType, Scale,
    ScrolledWindow, SelectionMode, Separator, Stack, StringList, Switch, WindowHandle,
};
use qp_core::config::{ShortcutAction, ShortcutConfig};
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::models::{
    AppEntry, AppInstallState, BootMilestone, InstanceId, InstanceState, PlayerState, ThemeKind,
};
use qp_input::macro_engine::PlaybackState;
use qp_input::qkey::gdk_event_to_canonical;
use qp_input::sink::GuestOrientation;
use qp_input::sync::SyncRole;
use tracing::debug;

use crate::assets::{apply_theme, icon_image, set_button_icon};
use crate::controls_editor::{ControlsEditor, ControlsGuideDrawer, EDITOR_PANEL_WIDTH_PX};
use crate::dialogs;
use crate::macro_window;
use crate::multi_instance_window;
use crate::settings_window;
use crate::state::{AppState, AppStateInner, UiEvent};
use crate::sync_window;
use crate::viewport::{handle_dropped_files, GuestViewport};

const MIN_WIDTH: i32 = 200;
const MIN_HEIGHT: i32 = 200;
const TOPBAR_HEIGHT_PX: i32 = 40;
const SIDEBAR_WIDTH_PX: i32 = 60;
const WINDOW_BORDER_PX: i32 = 1;
const RESIZE_BORDER_PX: f64 = 5.0;
const TOOL_SLOT_HEIGHT_PX: i32 = 40;
const SIDEBAR_LOWER_RESERVE_PX: i32 = 276;
const INITIAL_DYNAMIC_VISIBLE: usize = 10;

/// Computes outer window dimensions so the inner guest viewport matches the guest aspect ratio
/// without letterbox bars (`1342x762` for 16:9 landscape with the 60 px sidebar expanded).
pub(crate) fn compute_window_size_for_guest(
    guest_w: u32,
    guest_h: u32,
    orientation: GuestOrientation,
    sidebar_expanded: bool,
) -> (i32, i32) {
    let gw = guest_w.max(1);
    let gh = guest_h.max(1);
    let (eff_w, eff_h) = if orientation.is_quarter_turn() && gw > gh {
        (gh, gw)
    } else {
        (gw, gh)
    };
    let (vp_w, vp_h) = if eff_h > eff_w {
        let h = 760.0f64;
        let w = ((h * eff_w as f64 / eff_h as f64).round() as i32).max(320);
        (w, h as i32)
    } else {
        let h = 720.0f64;
        let w = ((h * eff_w as f64 / eff_h as f64).round() as i32).max(640);
        (w, h as i32)
    };
    let chrome_w = if sidebar_expanded { SIDEBAR_WIDTH_PX } else { 0 } + WINDOW_BORDER_PX * 2;
    let chrome_h = TOPBAR_HEIGHT_PX + WINDOW_BORDER_PX * 2;
    (vp_w + chrome_w, vp_h + chrome_h)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DynamicTool {
    Fullscreen,
    Volume,
    LockCursor,
    Overlay,
    ControlsEditor,
    ControlsSwitch,
    Gamepad,
    Macro,
    Screenshot,
    Record,
    MediaFolder,
    MultiInstance,
    Location,
    Shake,
    Rotate,
}

impl DynamicTool {
    const ALL: [Self; 15] = [
        Self::Fullscreen,
        Self::Volume,
        Self::LockCursor,
        Self::Overlay,
        Self::ControlsEditor,
        Self::ControlsSwitch,
        Self::Gamepad,
        Self::Macro,
        Self::Screenshot,
        Self::Record,
        Self::MediaFolder,
        Self::MultiInstance,
        Self::Location,
        Self::Shake,
        Self::Rotate,
    ];
}

#[derive(Clone)]
pub struct PlayerWindow {
    pub window: ApplicationWindow,
    state: AppState,
    ui_rx: crossbeam_channel::Receiver<UiEvent>,
    css_provider: gtk4::CssProvider,
    viewport: GuestViewport,
    editor: ControlsEditor,
    guide: ControlsGuideDrawer,
    center_stack: Stack,
    home_flow: FlowBox,
    home_empty: GtkBox,
    tab_strip: GtkBox,
    tab_overflow_btn: Button,
    tab_overflow_list: GtkBox,
    tab_overflow_pop: Popover,
    topbar_handle: WindowHandle,
    topbar: GtkBox,
    fs_topbar_revealer: Revealer,
    fs_banner: GtkBox,
    fs_esc_check: CheckButton,
    aim_hint_pill: GtkBox,
    toast_stack: GtkBox,
    sidebar: GtkBox,
    sidebar_toggle_img: Image,
    dynamic_tool_buttons: Vec<(DynamicTool, Button, Image)>,
    more_tool_btn: Button,
    more_tool_pop: Popover,
    more_tool_strip: GtkBox,
    rec_pill: GtkBox,
    rec_timer_lbl: Label,
    macro_pill: GtkBox,
    macro_pill_lbl: Label,
    sync_pill: GtkBox,
    eco_pill: GtkBox,
    eco_pill_lbl: Label,
    notif_badge: Label,
    notif_pop: Popover,
    notif_root: GtkBox,
    max_btn_img: Image,
    pin_switch: Switch,
    vol_scale: Scale,
    vol_readout: Label,
    vol_mute_all_cb: CheckButton,
    vol_mute_img: Image,
    ov_eye_img: Image,
    opacity_scale: Scale,
    opacity_readout: Label,
    macro_bm_box: GtkBox,
    controls_quick_schemes: GtkBox,
    controls_quick_switch: Switch,
    shot_pop: Popover,
    shot_path_lbl: Label,
    win_title_lbl: Label,
    win_ver_lbl: Label,
    home_heading_lbl: Label,
    empty_title_lbl: Label,
    empty_hint_lbl: Label,
    empty_start_btn: Button,
    install_btn: Button,
    uninstall_btn: Button,
    start_vm_btn: Button,
    last_sidebar_h: Rc<Cell<i32>>,
    fs_hide_source: Rc<RefCell<Option<glib::SourceId>>>,
    recovery_banner: GtkBox,
    recovery_lbl: Label,
    last_toast_count: Rc<Cell<usize>>,
    force_close: Rc<Cell<bool>>,
    cached_fullscreen: Rc<Cell<bool>>,
    cached_editor_open: Rc<Cell<bool>>,
    cached_escape_exits_fs: Rc<Cell<bool>>,
    cached_shortcuts: Rc<RefCell<Vec<(gdk4::ModifierType, String, ShortcutAction)>>>,
    syncing_opacity: Rc<Cell<bool>>,
    syncing_volume: Rc<Cell<bool>>,
    deferred_persist_source: Rc<RefCell<Option<glib::SourceId>>>,
    shutting_down: Rc<Cell<bool>>,
    pending_relaunch: Rc<RefCell<Option<(InstanceId, bool)>>>,
    shutdown_scrim: GtkBox,
    shutdown_spinner: gtk4::Spinner,
    shutdown_lbl: Label,
    body_box: GtkBox,
    pre_editor_window_width: Rc<Cell<Option<i32>>>,
}

impl PlayerWindow {
    pub fn build(
        app: &Application,
        state: AppState,
        css_provider: gtk4::CssProvider,
        auto_start: bool,
    ) -> Self {
        let (
            locale,
            active_name,
            _show_fps,
            vol,
            muted,
            mute_all,
            ov_vis,
            ov_op,
            ctrl_en,
            pin,
            esc_fs,
            guest_w,
            guest_h,
            guest_orient,
            sidebar_exp,
        ) = {
            let st = state.lock();
            let inst = st.active_instance();
            (
                st.locale(),
                inst.display_name.clone(),
                inst.show_fps_overlay,
                st.volume,
                st.muted,
                st.mute_all,
                st.overlay_visible,
                st.overlay_opacity,
                st.controls_enabled,
                st.always_on_top,
                st.global.escape_exits_fullscreen,
                inst.display.width,
                inst.display.height,
                GuestOrientation::from_mode(inst.display.orientation),
                st.sidebar_expanded,
            )
        };

        let (init_w, init_h) =
            compute_window_size_for_guest(guest_w, guest_h, guest_orient, sidebar_exp);
        let window = ApplicationWindow::builder()
            .application(app)
            .default_width(init_w)
            .default_height(init_h)
            .decorated(false)
            .build();
        window.set_size_request(MIN_WIDTH, MIN_HEIGHT);
        window.add_css_class("qp-window");
        window.set_title(Some(&format!("{} — {active_name}", tr(locale, "app.name"))));

        // Outer vertical shell: 40 px topbar + body row.
        let shell_overlay = Overlay::new();
        let outer = GtkBox::new(Orientation::Vertical, 0);
        outer.set_hexpand(true);
        outer.set_vexpand(true);
        shell_overlay.set_child(Some(&outer));

        // 40 px Topbar wrapped in WindowHandle for smooth Wayland/X11 drag-to-move & double-click maximize.
        let topbar = GtkBox::new(Orientation::Horizontal, 0);
        topbar.add_css_class("qp-topbar");
        topbar.set_size_request(-1, 40);

        let topbar_handle = WindowHandle::new();
        topbar_handle.set_child(Some(&topbar));

        // Left Identity cluster.
        let identity = GtkBox::new(Orientation::Horizontal, 8);
        identity.add_css_class("qp-identity");
        identity.set_valign(Align::Center);
        let logo = icon_image("qemuplay", 28);
        let id_text = GtkBox::new(Orientation::Vertical, 0);
        id_text.set_valign(Align::Center);
        let win_title_lbl = Label::new(Some(tr(locale, "app.name")));
        win_title_lbl.add_css_class("qp-app-title");
        win_title_lbl.set_halign(Align::Start);
        let win_ver_lbl = Label::new(Some(&format!("v{} · {active_name}", qp_core::APP_VERSION)));
        win_ver_lbl.add_css_class("qp-app-version");
        win_ver_lbl.set_halign(Align::Start);
        win_ver_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        win_ver_lbl.set_max_width_chars(18);
        id_text.append(&win_title_lbl);
        id_text.append(&win_ver_lbl);
        identity.append(&logo);
        identity.append(&id_text);
        identity.set_tooltip_text(Some(&format!("{} — {active_name}", tr(locale, "app.name"))));
        topbar.append(&identity);

        // Center Tab Strip (pinned Home + open app tabs + overflow).
        let tab_strip = GtkBox::new(Orientation::Horizontal, 2);
        tab_strip.add_css_class("qp-tab-strip");
        tab_strip.set_hexpand(true);
        tab_strip.set_valign(Align::End);
        topbar.append(&tab_strip);

        let tab_overflow_btn = Button::new();
        tab_overflow_btn.add_css_class("qp-win-btn");
        tab_overflow_btn.set_child(Some(&icon_image("more", 16)));
        tab_overflow_btn.set_tooltip_text(Some(tr(locale, "shell.tab_overflow")));
        tab_overflow_btn.set_visible(false);
        let tab_overflow_pop = Popover::new();
        tab_overflow_pop.add_css_class("qp-popover");
        tab_overflow_pop.set_parent(&tab_overflow_btn);
        let tab_overflow_list = GtkBox::new(Orientation::Vertical, 4);
        tab_overflow_list.set_size_request(200, -1);
        tab_overflow_pop.set_child(Some(&tab_overflow_list));
        topbar.append(&tab_overflow_btn);

        // Active status pills (32 px height).
        let pills_box = GtkBox::new(Orientation::Horizontal, 4);
        pills_box.set_valign(Align::Center);

        let eco_pill = GtkBox::new(Orientation::Horizontal, 6);
        eco_pill.add_css_class("qp-pill");
        eco_pill.add_css_class("qp-pill-eco");
        eco_pill.set_visible(false);
        let eco_pill_lbl = Label::new(None);
        eco_pill_lbl.add_css_class("qp-tabular");
        eco_pill.append(&eco_pill_lbl);
        pills_box.append(&eco_pill);

        let rec_pill = GtkBox::new(Orientation::Horizontal, 6);
        rec_pill.add_css_class("qp-pill");
        rec_pill.add_css_class("qp-pill-rec");
        rec_pill.set_visible(false);
        rec_pill.append(&icon_image("record", 14));
        let rec_lbl = Label::new(Some(tr(locale, "tool.record")));
        rec_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        rec_lbl.set_max_width_chars(10);
        let rec_timer_lbl = Label::new(Some("00:00:00"));
        rec_timer_lbl.add_css_class("qp-tabular");
        let rec_stop_btn = Button::new();
        rec_stop_btn.add_css_class("qp-btn-ghost");
        rec_stop_btn.set_child(Some(&icon_image("stop", 14)));
        rec_stop_btn.set_tooltip_text(Some(tr(locale, "tool.record_stop")));
        rec_pill.append(&rec_lbl);
        rec_pill.append(&rec_timer_lbl);
        rec_pill.append(&rec_stop_btn);
        pills_box.append(&rec_pill);

        let macro_pill = GtkBox::new(Orientation::Horizontal, 6);
        macro_pill.add_css_class("qp-pill");
        macro_pill.add_css_class("qp-pill-macro");
        macro_pill.set_visible(false);
        macro_pill.append(&icon_image("macro", 14));
        let macro_pill_lbl = Label::new(None);
        macro_pill_lbl.add_css_class("qp-tabular");
        let macro_stop_btn = Button::new();
        macro_stop_btn.add_css_class("qp-btn-ghost");
        macro_stop_btn.set_child(Some(&icon_image("stop", 14)));
        macro_pill.append(&macro_pill_lbl);
        macro_pill.append(&macro_stop_btn);
        pills_box.append(&macro_pill);

        let sync_pill = GtkBox::new(Orientation::Horizontal, 6);
        sync_pill.add_css_class("qp-pill");
        sync_pill.add_css_class("qp-pill-sync");
        sync_pill.set_visible(false);
        sync_pill.append(&icon_image("sync", 14));
        let sync_pause_btn = Button::new();
        sync_pause_btn.add_css_class("qp-btn-ghost");
        sync_pause_btn.set_child(Some(&icon_image("pause", 14)));
        let sync_stop_btn = Button::new();
        sync_stop_btn.add_css_class("qp-btn-ghost");
        sync_stop_btn.set_child(Some(&icon_image("stop", 14)));
        sync_pill.set_tooltip_text(Some(tr(locale, "sync.active_desc")));
        sync_pill.append(&sync_pause_btn);
        sync_pill.append(&sync_stop_btn);
        pills_box.append(&sync_pill);

        topbar.append(&pills_box);

        // Notification Bell (40x40) with counter badge.
        let bell_overlay = Overlay::new();
        let bell_btn = Button::new();
        bell_btn.add_css_class("qp-win-btn");
        bell_btn.set_child(Some(&icon_image("bell", 18)));
        bell_btn.set_tooltip_text(Some(tr(locale, "shell.notifications_tooltip")));
        bell_overlay.set_child(Some(&bell_btn));
        let notif_badge = Label::new(Some("0"));
        notif_badge.add_css_class("qp-badge-counter");
        notif_badge.set_halign(Align::End);
        notif_badge.set_valign(Align::Start);
        notif_badge.set_margin_top(4);
        notif_badge.set_margin_end(4);
        notif_badge.set_can_target(false);
        notif_badge.set_visible(false);
        bell_overlay.add_overlay(&notif_badge);
        topbar.append(&bell_overlay);

        let notif_pop = Popover::new();
        notif_pop.add_css_class("qp-popover");
        notif_pop.set_parent(&bell_btn);
        let notif_root = GtkBox::new(Orientation::Vertical, 8);
        notif_root.set_size_request(356, 417);
        notif_pop.set_child(Some(&notif_root));

        // Hamburger menu (40x40).
        let menu_btn = Button::new();
        menu_btn.add_css_class("qp-win-btn");
        menu_btn.set_child(Some(&icon_image("menu", 18)));
        menu_btn.set_tooltip_text(Some(tr(locale, "shell.menu_tooltip")));
        topbar.append(&menu_btn);

        let menu_pop = Popover::new();
        menu_pop.add_css_class("qp-popover");
        menu_pop.set_parent(&menu_btn);
        let menu_box = GtkBox::new(Orientation::Vertical, 2);
        menu_box.set_size_request(240, -1);

        let m_settings = make_menu_row("settings", tr(locale, "menu.settings"));
        let pin_row = GtkBox::new(Orientation::Horizontal, 10);
        pin_row.set_margin_start(11);
        pin_row.set_margin_end(11);
        pin_row.set_margin_top(2);
        pin_row.set_margin_bottom(2);
        pin_row.set_size_request(-1, 30);
        let pin_icon = icon_image("pin", 16);
        pin_icon.set_valign(Align::Center);
        pin_row.append(&pin_icon);
        let pin_lbl = Label::new(Some(tr(locale, "menu.pin_to_top")));
        pin_lbl.set_hexpand(true);
        pin_lbl.set_halign(Align::Start);
        pin_lbl.set_valign(Align::Center);
        let pin_switch = Switch::new();
        pin_switch.set_valign(Align::Center);
        pin_switch.set_active(pin);
        pin_row.append(&pin_lbl);
        pin_row.append(&pin_switch);

        let m_sync = make_menu_row("sync", tr(locale, "menu.sync_ops"));
        let m_align = make_menu_row("multi-instance", tr(locale, "menu.auto_align"));
        let m_theme_dark = make_menu_row("edit", tr(locale, "theme.dark"));
        let m_theme_light = make_menu_row("edit", tr(locale, "theme.light"));
        let m_paste = make_menu_row("copy", tr(locale, "menu.paste_text"));
        let m_media = make_menu_row("media-folder", tr(locale, "media.title"));
        let m_free_mem = make_menu_row("reset", tr(locale, "menu.free_memory"));
        let m_guide = make_menu_row("guide", tr(locale, "menu.shortcuts_guide"));
        let m_tips = make_menu_row("info", tr(locale, "menu.perf_tips"));

        menu_box.append(&m_settings);
        menu_box.append(&pin_row);
        menu_box.append(&Separator::new(Orientation::Horizontal));
        menu_box.append(&m_sync);
        menu_box.append(&m_align);
        menu_box.append(&Separator::new(Orientation::Horizontal));
        menu_box.append(&m_theme_dark);
        menu_box.append(&m_theme_light);
        menu_box.append(&Separator::new(Orientation::Horizontal));
        menu_box.append(&m_paste);
        menu_box.append(&m_media);
        menu_box.append(&m_free_mem);
        menu_box.append(&Separator::new(Orientation::Horizontal));
        menu_box.append(&m_guide);
        menu_box.append(&m_tips);
        menu_pop.set_child(Some(&menu_box));

        // Window controls: Min / Max / Close (40x40) + Sidebar Toggle (60x40).
        let min_btn = Button::new();
        min_btn.add_css_class("qp-win-btn");
        min_btn.set_child(Some(&icon_image("win-min", 16)));
        min_btn.set_tooltip_text(Some(tr(locale, "shell.win_minimize")));

        let max_btn = Button::new();
        max_btn.add_css_class("qp-win-btn");
        let max_btn_img = icon_image("win-max", 16);
        max_btn.set_child(Some(&max_btn_img));
        max_btn.set_tooltip_text(Some(tr(locale, "shell.win_maximize")));

        let close_btn = Button::new();
        close_btn.add_css_class("qp-win-btn");
        close_btn.add_css_class("qp-win-btn-close");
        close_btn.set_child(Some(&icon_image("win-close", 16)));
        close_btn.set_tooltip_text(Some(tr(locale, "shell.win_close")));

        let sidebar_toggle_btn = Button::new();
        sidebar_toggle_btn.add_css_class("qp-sidebar-toggle");
        sidebar_toggle_btn.set_valign(Align::Center);
        let sidebar_toggle_img = icon_image("sidebar-collapse", 18);
        sidebar_toggle_btn.set_child(Some(&sidebar_toggle_img));
        sidebar_toggle_btn.set_tooltip_text(Some(tr(locale, "shell.sidebar_hide")));

        topbar.append(&min_btn);
        topbar.append(&max_btn);
        topbar.append(&close_btn);
        topbar.append(&sidebar_toggle_btn);
        outer.append(&topbar_handle);

        // Body row: center viewport stack + optional Controls Editor / Guide drawer + 60 px sidebar.
        let body = GtkBox::new(Orientation::Horizontal, 0);
        body.set_hexpand(true);
        body.set_vexpand(true);

        let center_overlay = Overlay::new();
        center_overlay.set_hexpand(true);
        center_overlay.set_vexpand(true);

        let center_stack = Stack::new();
        center_stack.set_hhomogeneous(false);
        center_stack.set_vhomogeneous(false);
        center_stack.set_hexpand(true);
        center_stack.set_vexpand(true);

        // Local Home Launcher Grid.
        let home_root = GtkBox::new(Orientation::Vertical, 14);
        home_root.add_css_class("qp-home");

        let home_hdr = GtkBox::new(Orientation::Horizontal, 10);
        let home_heading_lbl = Label::new(Some(tr(locale, "home.installed_apps")));
        home_heading_lbl.add_css_class("qp-section-heading");
        home_heading_lbl.set_hexpand(true);
        home_heading_lbl.set_halign(Align::Start);
        let start_vm_btn = Button::with_label(tr(locale, "common.start"));
        start_vm_btn.add_css_class("qp-btn-primary");
        let install_btn = Button::with_label(tr(locale, "home.install_package"));
        install_btn.add_css_class("qp-btn-secondary");
        let uninstall_btn = Button::with_label(tr(locale, "home.uninstall_apps"));
        uninstall_btn.add_css_class("qp-btn-ghost");
        home_hdr.append(&home_heading_lbl);
        home_hdr.append(&start_vm_btn);
        home_hdr.append(&install_btn);
        home_hdr.append(&uninstall_btn);
        home_root.append(&home_hdr);

        // Inline recovery banner surfaced on VM boot crash (Part B can replace with full modal).
        let recovery_banner = GtkBox::new(Orientation::Horizontal, 10);
        recovery_banner.add_css_class("qp-banner-error");
        recovery_banner.set_visible(false);
        recovery_banner.append(&icon_image("error", 18));
        let recovery_lbl = Label::new(None);
        recovery_lbl.set_wrap(true);
        recovery_lbl.set_hexpand(true);
        recovery_lbl.set_halign(Align::Start);
        let rec_restart_btn = Button::with_label(tr(locale, "recovery.restart_instance"));
        rec_restart_btn.add_css_class("qp-btn-secondary");
        let rec_sw_btn = Button::with_label(tr(locale, "recovery.switch_graphics"));
        rec_sw_btn.add_css_class("qp-btn-ghost");
        recovery_banner.append(&recovery_lbl);
        recovery_banner.append(&rec_restart_btn);
        recovery_banner.append(&rec_sw_btn);
        home_root.append(&recovery_banner);

        let home_scroll = ScrolledWindow::new();
        home_scroll.set_vexpand(true);
        let home_wrap = GtkBox::new(Orientation::Vertical, 12);

        let home_empty = GtkBox::new(Orientation::Vertical, 10);
        home_empty.set_halign(Align::Center);
        home_empty.set_valign(Align::Center);
        home_empty.set_vexpand(true);
        home_empty.set_margin_top(60);
        home_empty.append(&icon_image("tab-home", 50));
        let empty_title = Label::new(Some(tr(locale, "home.empty_title")));
        empty_title.add_css_class("qp-section-heading");
        let empty_hint = Label::new(Some(tr(locale, "home.empty_hint")));
        empty_hint.add_css_class("qp-muted");
        empty_hint.set_wrap(true);
        empty_hint.set_max_width_chars(44);
        empty_hint.set_justify(gtk4::Justification::Center);
        let empty_start_btn = Button::with_label(tr(locale, "common.start"));
        empty_start_btn.add_css_class("qp-btn-primary");
        empty_start_btn.set_halign(Align::Center);
        empty_start_btn.set_margin_top(6);
        home_empty.append(&empty_title);
        home_empty.append(&empty_hint);
        home_empty.append(&empty_start_btn);

        let home_flow = FlowBox::new();
        home_flow.set_selection_mode(SelectionMode::None);
        home_flow.set_column_spacing(14);
        home_flow.set_row_spacing(14);
        home_flow.set_max_children_per_line(8);
        home_flow.set_valign(Align::Start);

        home_wrap.append(&home_empty);
        home_wrap.append(&home_flow);
        home_scroll.set_child(Some(&home_wrap));
        home_root.append(&home_scroll);

        // Drop target on Home view too so users can drag APK/XAPK before starting the VM.
        let home_drop = gtk4::DropTarget::new(glib::Type::INVALID, gdk4::DragAction::COPY);
        home_drop.set_types(&[gdk4::FileList::static_type(), gio::File::static_type()]);
        {
            let st_hd = Arc::clone(&state);
            home_drop.connect_drop(move |_, val, _, _| {
                let files: Vec<gio::File> = if let Ok(list) = val.get::<gdk4::FileList>() {
                    list.files()
                } else if let Ok(f) = val.get::<gio::File>() {
                    vec![f]
                } else {
                    Vec::new()
                };
                handle_dropped_files(&st_hd, files)
            });
        }
        home_root.add_controller(home_drop);

        center_stack.add_named(&home_root, Some("home"));

        // Live zero-copy DMABUF viewport (Home tab displays Android directly).
        let viewport = GuestViewport::new(Arc::clone(&state));
        if auto_start {
            viewport.set_boot_visible(true);
        }
        center_stack.add_named(&viewport.root, Some("guest"));
        center_stack.set_visible_child_name(if auto_start { "guest" } else { "home" });

        center_overlay.set_child(Some(&center_stack));

        // Controls Editor canvas overlays the guest viewport.
        let pre_editor_window_width: Rc<Cell<Option<i32>>> = Rc::new(Cell::new(None));
        let vp_for_editor = viewport.surface.clone();
        let vp_obj_close = viewport.clone();
        let win_close = window.clone();
        let pre_w_close = Rc::clone(&pre_editor_window_width);
        let st_ed_close = Arc::clone(&state);
        let cached_ed_close: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        let cached_ed_cb = Rc::clone(&cached_ed_close);
        let editor = ControlsEditor::new(
            Arc::clone(&state),
            move || vp_for_editor.viewport_geometry(),
            move || {
                cached_ed_cb.set(false);
                let (maximized, fullscreen) = {
                    let mut st = st_ed_close.lock();
                    st.set_controls_editor_open(false);
                    (win_close.is_maximized(), st.fullscreen)
                };
                vp_obj_close.set_editor_open(false);
                if let Some(orig_w) = pre_w_close.take() {
                    if !maximized && !fullscreen {
                        let cur_h = win_close.height().max(MIN_HEIGHT);
                        win_close.set_default_size(orig_w, cur_h);
                    }
                }
            },
        );
        viewport.root.add_overlay(&editor.canvas);

        let st_gd_close = Arc::clone(&state);
        let guide = ControlsGuideDrawer::new(Arc::clone(&state), move || {
            st_gd_close.lock().guide_drawer_open = false;
        });

        // Floating toast stack (top-right).
        let toast_stack = GtkBox::new(Orientation::Vertical, 6);
        toast_stack.set_halign(Align::End);
        toast_stack.set_valign(Align::Start);
        toast_stack.set_margin_top(12);
        toast_stack.set_margin_end(12);
        toast_stack.set_can_target(true);
        center_overlay.add_overlay(&toast_stack);

        // Fullscreen top-center banner toast (50 px below top edge).
        let fs_banner = GtkBox::new(Orientation::Horizontal, 8);
        fs_banner.add_css_class("qp-toast");
        fs_banner.set_halign(Align::Center);
        fs_banner.set_valign(Align::Start);
        fs_banner.set_margin_top(50);
        fs_banner.set_visible(false);
        fs_banner.append(&Label::new(Some(tr(locale, "fullscreen.exit_banner_prefix"))));
        let f11_badge = Label::new(Some("F11"));
        f11_badge.add_css_class("qp-key-badge");
        fs_banner.append(&f11_badge);
        fs_banner.append(&Label::new(Some(tr(locale, "fullscreen.exit_banner_suffix"))));
        let fs_banner_close = Button::new();
        fs_banner_close.add_css_class("qp-btn-ghost");
        fs_banner_close.set_child(Some(&icon_image("win-close", 12)));
        fs_banner.append(&fs_banner_close);
        center_overlay.add_overlay(&fs_banner);

        // Persistent bottom-center F1 aim hint pill.
        let aim_hint_pill = GtkBox::new(Orientation::Horizontal, 8);
        aim_hint_pill.add_css_class("qp-toast");
        aim_hint_pill.set_halign(Align::Center);
        aim_hint_pill.set_valign(Align::End);
        aim_hint_pill.set_margin_bottom(32);
        aim_hint_pill.set_visible(false);
        let aim_hint_lbl = Label::new(Some(&tr_fmt(
            locale,
            "popover.hint_shoot_mode",
            &[("key", "F1")],
        )));
        let aim_hint_close = Button::new();
        aim_hint_close.add_css_class("qp-btn-ghost");
        aim_hint_close.set_child(Some(&icon_image("win-close", 12)));
        let aim_hint_pop = Popover::new();
        aim_hint_pop.add_css_class("qp-popover");
        aim_hint_pop.set_parent(&aim_hint_close);
        let aim_pop_box = GtkBox::new(Orientation::Vertical, 4);
        let aim_never = Button::with_label(tr(locale, "popover.hint_close_never"));
        aim_never.add_css_class("qp-btn-ghost");
        let aim_just_close = Button::with_label(tr(locale, "common.close"));
        aim_just_close.add_css_class("qp-btn-ghost");
        aim_pop_box.append(&aim_never);
        aim_pop_box.append(&aim_just_close);
        aim_hint_pop.set_child(Some(&aim_pop_box));
        aim_hint_pill.append(&aim_hint_lbl);
        aim_hint_pill.append(&aim_hint_close);
        center_overlay.add_overlay(&aim_hint_pill);

        body.append(&center_overlay);
        body.append(&guide.root);
        body.append(&editor.panel);

        // 60 px Collapsible Right Sidebar (15 upper dynamic tools + overflow More + 5 lower static tools).
        let sidebar = GtkBox::new(Orientation::Vertical, 2);
        sidebar.add_css_class("qp-sidebar");
        sidebar.set_size_request(60, -1);

        // External scroll prevents the 15 dynamic buttons from inflating initial window height beyond 760 px.
        let upper_scroll = ScrolledWindow::new();
        upper_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::External);
        upper_scroll.set_propagate_natural_height(false);
        upper_scroll.set_vexpand(true);

        let upper_stack = GtkBox::new(Orientation::Vertical, 2);
        upper_stack.set_halign(Align::Center);

        let mut dynamic_tool_buttons = Vec::with_capacity(15);
        for (idx, tool) in DynamicTool::ALL.iter().copied().enumerate() {
            let (icon_name, tooltip_key) = tool_meta(tool);
            let btn = Button::new();
            btn.add_css_class("qp-tool-btn");
            let img = icon_image(icon_name, 20);
            btn.set_child(Some(&img));
            btn.set_tooltip_text(Some(tr(locale, tooltip_key)));
            btn.set_visible(idx < INITIAL_DYNAMIC_VISIBLE);
            upper_stack.append(&btn);
            dynamic_tool_buttons.push((tool, btn, img));
        }
        upper_scroll.set_child(Some(&upper_stack));

        let more_tool_btn = Button::new();
        more_tool_btn.add_css_class("qp-tool-btn");
        more_tool_btn.set_halign(Align::Center);
        more_tool_btn.set_child(Some(&icon_image("more", 20)));
        more_tool_btn.set_tooltip_text(Some(tr(locale, "tool.more")));
        more_tool_btn.set_visible(INITIAL_DYNAMIC_VISIBLE < DynamicTool::ALL.len());

        let more_tool_pop = Popover::new();
        more_tool_pop.add_css_class("qp-popover");
        more_tool_pop.set_parent(&more_tool_btn);
        more_tool_pop.set_position(gtk4::PositionType::Left);
        let more_tool_strip = GtkBox::new(Orientation::Horizontal, 4);
        more_tool_pop.set_child(Some(&more_tool_strip));

        sidebar.append(&upper_scroll);
        sidebar.append(&more_tool_btn);
        sidebar.append(&Separator::new(Orientation::Horizontal));

        // 6 Lower Static Utility Slots: Sync, Guide, Settings, Back, Recent, Home.
        let lower_stack = GtkBox::new(Orientation::Vertical, 2);
        lower_stack.set_halign(Align::Center);
        let sync_btn = make_sidebar_btn("sync", tr(locale, "tool.sync"));
        let guide_btn = make_sidebar_btn("guide", tr(locale, "tool.guide"));
        let settings_btn = make_sidebar_btn("settings", tr(locale, "tool.settings"));
        let back_btn = make_sidebar_btn("nav-back", tr(locale, "tool.nav_back"));
        let recent_btn = make_sidebar_btn("nav-recent", tr(locale, "tool.nav_recent"));
        let home_btn = make_sidebar_btn("nav-home", tr(locale, "tool.nav_home"));
        lower_stack.append(&sync_btn);
        lower_stack.append(&guide_btn);
        lower_stack.append(&settings_btn);
        lower_stack.append(&back_btn);
        lower_stack.append(&recent_btn);
        lower_stack.append(&home_btn);
        sidebar.append(&lower_stack);
        body.append(&sidebar);

        outer.append(&body);

        // Fullscreen slide-down top pull-down bar overlay.
        let fs_topbar_revealer = Revealer::new();
        fs_topbar_revealer.set_transition_type(RevealerTransitionType::SlideDown);
        fs_topbar_revealer.set_transition_duration(180);
        fs_topbar_revealer.set_valign(Align::Start);
        fs_topbar_revealer.set_reveal_child(false);
        fs_topbar_revealer.set_visible(false);
        fs_topbar_revealer.connect_child_revealed_notify(|rev| {
            if !rev.is_child_revealed() && !rev.reveals_child() {
                rev.set_visible(false);
            }
        });

        let fs_bar = GtkBox::new(Orientation::Horizontal, 12);
        fs_bar.add_css_class("qp-topbar");
        fs_bar.set_size_request(-1, 40);
        fs_bar.set_margin_start(8);
        fs_bar.set_margin_end(8);
        let fs_back = Button::new();
        fs_back.add_css_class("qp-win-btn");
        fs_back.set_child(Some(&icon_image("nav-back", 18)));
        fs_back.set_tooltip_text(Some(tr(locale, "tool.nav_back")));
        let fs_recent = Button::new();
        fs_recent.add_css_class("qp-win-btn");
        fs_recent.set_child(Some(&icon_image("nav-recent", 18)));
        fs_recent.set_tooltip_text(Some(tr(locale, "tool.nav_recent")));
        let fs_home = Button::new();
        fs_home.add_css_class("qp-win-btn");
        fs_home.set_child(Some(&icon_image("nav-home", 18)));
        fs_home.set_tooltip_text(Some(tr(locale, "tool.nav_home")));
        let fs_hint = Label::new(Some(&format!(
            "{} F11 {}",
            tr(locale, "fullscreen.exit_banner_prefix"),
            tr(locale, "fullscreen.exit_banner_suffix")
        )));
        fs_hint.set_hexpand(true);
        let fs_esc_check = CheckButton::with_label(tr(locale, "fullscreen.esc_exit"));
        fs_esc_check.set_active(esc_fs);
        let fs_exit = Button::new();
        fs_exit.add_css_class("qp-win-btn");
        fs_exit.set_child(Some(&icon_image("fullscreen-exit", 18)));
        fs_exit.set_tooltip_text(Some(tr(locale, "tool.fullscreen_exit")));
        fs_bar.append(&fs_back);
        fs_bar.append(&fs_recent);
        fs_bar.append(&fs_home);
        fs_bar.append(&fs_hint);
        fs_bar.append(&fs_esc_check);
        fs_bar.append(&fs_exit);
        fs_topbar_revealer.set_child(Some(&fs_bar));
        shell_overlay.add_overlay(&fs_topbar_revealer);

        // Non-blocking shutdown overlay shown immediately while QEMU stops on a background thread.
        let shutdown_scrim = GtkBox::new(Orientation::Vertical, 14);
        shutdown_scrim.add_css_class("qp-shutdown-scrim");
        shutdown_scrim.set_halign(Align::Fill);
        shutdown_scrim.set_valign(Align::Fill);
        shutdown_scrim.set_hexpand(true);
        shutdown_scrim.set_vexpand(true);
        shutdown_scrim.set_can_target(true);
        shutdown_scrim.set_visible(false);
        let shutdown_center = GtkBox::new(Orientation::Vertical, 14);
        shutdown_center.set_halign(Align::Center);
        shutdown_center.set_valign(Align::Center);
        shutdown_center.set_hexpand(true);
        shutdown_center.set_vexpand(true);
        let sd_logo = icon_image("qemuplay-stacked-dark", 112);
        sd_logo.set_halign(Align::Center);
        let shutdown_spinner = gtk4::Spinner::new();
        shutdown_spinner.set_size_request(32, 32);
        shutdown_spinner.set_halign(Align::Center);
        let shutdown_lbl = Label::new(Some(tr(locale, "shutdown.stopping")));
        shutdown_lbl.add_css_class("qp-section-heading");
        shutdown_lbl.set_halign(Align::Center);
        shutdown_center.append(&sd_logo);
        shutdown_center.append(&shutdown_spinner);
        shutdown_center.append(&shutdown_lbl);
        shutdown_scrim.append(&shutdown_center);
        shell_overlay.add_overlay(&shutdown_scrim);

        // Sidebar Popovers (Volume, Opacity, Controls Quick, Bookmarked Macros, Screenshot Saved).
        let vol_btn_ref = &dynamic_tool_buttons[1].1;
        let vol_pop = Popover::new();
        vol_pop.add_css_class("qp-popover");
        vol_pop.set_parent(vol_btn_ref);
        vol_pop.set_position(gtk4::PositionType::Left);
        let vol_box = GtkBox::new(Orientation::Vertical, 6);
        vol_box.set_size_request(210, -1);
        let vol_row = GtkBox::new(Orientation::Horizontal, 6);
        let vol_mute_btn = Button::new();
        vol_mute_btn.add_css_class("qp-btn-ghost");
        let vol_mute_img = icon_image(if muted { "volume-mute" } else { "volume" }, 18);
        vol_mute_btn.set_child(Some(&vol_mute_img));
        let vol_scale = Scale::with_range(Orientation::Horizontal, 0.0, 100.0, 1.0);
        vol_scale.set_value(vol as f64);
        vol_scale.set_hexpand(true);
        vol_scale.set_draw_value(false);
        let vol_readout = Label::new(Some(&format!("{vol}")));
        vol_readout.add_css_class("qp-tabular");
        vol_readout.set_width_chars(3);
        vol_row.append(&vol_mute_btn);
        vol_row.append(&vol_scale);
        vol_row.append(&vol_readout);
        let vol_mute_all_cb = CheckButton::with_label(tr(locale, "popover.mute_all"));
        vol_mute_all_cb.set_active(mute_all);
        vol_box.append(&vol_row);
        vol_box.append(&Separator::new(Orientation::Horizontal));
        vol_box.append(&vol_mute_all_cb);
        vol_pop.set_child(Some(&vol_box));

        let ov_btn_ref = &dynamic_tool_buttons[3].1;
        let ov_pop = Popover::new();
        ov_pop.add_css_class("qp-popover");
        ov_pop.set_parent(ov_btn_ref);
        ov_pop.set_position(gtk4::PositionType::Left);
        let ov_box = GtkBox::new(Orientation::Vertical, 6);
        ov_box.set_size_request(190, -1);
        let ov_lbl = Label::new(Some(tr(locale, "popover.overlay_opacity")));
        ov_lbl.set_halign(Align::Start);
        let ov_row = GtkBox::new(Orientation::Horizontal, 6);
        let ov_eye_btn = Button::new();
        ov_eye_btn.add_css_class("qp-btn-ghost");
        let ov_eye_img = icon_image(if ov_vis { "overlay" } else { "overlay-off" }, 18);
        ov_eye_btn.set_child(Some(&ov_eye_img));
        let opacity_scale = Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.01);
        opacity_scale.set_value(ov_op as f64);
        opacity_scale.set_hexpand(true);
        opacity_scale.set_draw_value(false);
        let opacity_readout = Label::new(Some(&format!("{:.0}%", ov_op * 100.0)));
        opacity_readout.add_css_class("qp-tabular");
        ov_row.append(&ov_eye_btn);
        ov_row.append(&opacity_scale);
        ov_row.append(&opacity_readout);
        ov_box.append(&ov_lbl);
        ov_box.append(&ov_row);
        ov_pop.set_child(Some(&ov_box));

        let ed_btn_ref = &dynamic_tool_buttons[4].1;
        let ctrl_quick_pop = Popover::new();
        ctrl_quick_pop.add_css_class("qp-popover");
        ctrl_quick_pop.set_parent(ed_btn_ref);
        ctrl_quick_pop.set_position(gtk4::PositionType::Left);
        let cq_box = GtkBox::new(Orientation::Vertical, 6);
        cq_box.set_size_request(220, -1);
        let cq_hdr = GtkBox::new(Orientation::Horizontal, 8);
        let cq_lbl = Label::new(Some(tr(locale, "popover.controls_quick_title")));
        cq_lbl.set_hexpand(true);
        cq_lbl.set_halign(Align::Start);
        let controls_quick_switch = Switch::new();
        controls_quick_switch.set_active(ctrl_en);
        cq_hdr.append(&cq_lbl);
        cq_hdr.append(&controls_quick_switch);
        let controls_quick_schemes = GtkBox::new(Orientation::Vertical, 4);
        let cq_open_ed = Button::with_label(tr(locale, "popover.controls_open_editor"));
        cq_open_ed.add_css_class("qp-btn-primary");
        cq_box.append(&cq_hdr);
        cq_box.append(&controls_quick_schemes);
        cq_box.append(&Separator::new(Orientation::Horizontal));
        cq_box.append(&cq_open_ed);
        ctrl_quick_pop.set_child(Some(&cq_box));

        let macro_btn_ref = &dynamic_tool_buttons[7].1;
        let macro_pop = Popover::new();
        macro_pop.add_css_class("qp-popover");
        macro_pop.set_parent(macro_btn_ref);
        macro_pop.set_position(gtk4::PositionType::Left);
        let mp_box = GtkBox::new(Orientation::Vertical, 6);
        mp_box.set_size_request(220, -1);
        let macro_bm_box = GtkBox::new(Orientation::Vertical, 4);
        let macro_open_tool = Button::with_label(tr(locale, "popover.macro_open_tool"));
        macro_open_tool.add_css_class("qp-btn-primary");
        mp_box.append(&macro_bm_box);
        mp_box.append(&Separator::new(Orientation::Horizontal));
        mp_box.append(&macro_open_tool);
        macro_pop.set_child(Some(&mp_box));

        let shot_btn_ref = &dynamic_tool_buttons[8].1;
        let shot_pop = Popover::new();
        shot_pop.add_css_class("qp-popover");
        shot_pop.set_parent(shot_btn_ref);
        shot_pop.set_position(gtk4::PositionType::Left);
        let sp_box = GtkBox::new(Orientation::Vertical, 6);
        sp_box.set_size_request(220, -1);
        let sp_title = Label::new(Some(tr(locale, "popover.screenshot_saved")));
        sp_title.add_css_class("qp-section-heading");
        sp_title.set_halign(Align::Start);
        let shot_path_lbl = Label::new(None);
        shot_path_lbl.add_css_class("qp-muted");
        shot_path_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        shot_path_lbl.set_halign(Align::Start);
        let sp_view = Button::with_label(tr(locale, "popover.screenshot_view"));
        sp_view.add_css_class("qp-btn-primary");
        let sp_dir = Button::with_label(tr(locale, "popover.screenshot_open_folder"));
        sp_dir.add_css_class("qp-btn-secondary");
        sp_box.append(&sp_title);
        sp_box.append(&shot_path_lbl);
        sp_box.append(&sp_view);
        sp_box.append(&sp_dir);
        shot_pop.set_child(Some(&sp_box));

        window.set_child(Some(&shell_overlay));

        let (ui_rx, cached_shortcuts) = {
            let guard = state.lock();
            (guard.ui_rx.clone(), build_shortcut_cache(&guard.shortcuts))
        };
        let pw = Self {
            window,
            state,
            ui_rx,
            css_provider,
            viewport,
            editor,
            guide,
            center_stack,
            home_flow,
            home_empty,
            tab_strip,
            tab_overflow_btn: tab_overflow_btn.clone(),
            tab_overflow_list,
            tab_overflow_pop,
            topbar_handle,
            topbar,
            fs_topbar_revealer,
            fs_banner,
            fs_esc_check,
            aim_hint_pill,
            toast_stack,
            sidebar,
            sidebar_toggle_img,
            dynamic_tool_buttons,
            more_tool_btn,
            more_tool_pop,
            more_tool_strip,
            rec_pill,
            rec_timer_lbl,
            macro_pill,
            macro_pill_lbl,
            sync_pill,
            eco_pill,
            eco_pill_lbl,
            notif_badge,
            notif_pop: notif_pop.clone(),
            notif_root,
            max_btn_img,
            pin_switch,
            vol_scale,
            vol_readout,
            vol_mute_all_cb,
            vol_mute_img,
            ov_eye_img,
            opacity_scale,
            opacity_readout,
            macro_bm_box,
            controls_quick_schemes,
            controls_quick_switch,
            shot_pop,
            shot_path_lbl,
            win_title_lbl,
            win_ver_lbl,
            home_heading_lbl,
            empty_title_lbl: empty_title,
            empty_hint_lbl: empty_hint,
            empty_start_btn,
            install_btn,
            uninstall_btn,
            start_vm_btn,
            last_sidebar_h: Rc::new(Cell::new(0)),
            fs_hide_source: Rc::new(RefCell::new(None)),
            recovery_banner,
            recovery_lbl,
            last_toast_count: Rc::new(Cell::new(0)),
            force_close: Rc::new(Cell::new(false)),
            cached_fullscreen: Rc::new(Cell::new(false)),
            cached_editor_open: cached_ed_close,
            cached_escape_exits_fs: Rc::new(Cell::new(esc_fs)),
            cached_shortcuts: Rc::new(RefCell::new(cached_shortcuts)),
            syncing_opacity: Rc::new(Cell::new(false)),
            syncing_volume: Rc::new(Cell::new(false)),
            deferred_persist_source: Rc::new(RefCell::new(None)),
            shutting_down: Rc::new(Cell::new(false)),
            pending_relaunch: Rc::new(RefCell::new(None)),
            shutdown_scrim,
            shutdown_spinner,
            shutdown_lbl,
            body_box: body,
            pre_editor_window_width,
        };

        pw.wire_resize_border();
        pw.wire_window_controls(&min_btn, &max_btn, &close_btn, &sidebar_toggle_btn);
        pw.wire_home_actions(&rec_restart_btn, &rec_sw_btn);
        pw.wire_header_popovers(
            &bell_btn,
            &notif_pop,
            &menu_btn,
            &menu_pop,
            &m_settings,
            &m_sync,
            &m_align,
            &m_theme_dark,
            &m_theme_light,
            &m_paste,
            &m_media,
            &m_free_mem,
            &m_guide,
            &m_tips,
            &tab_overflow_btn,
            &rec_stop_btn,
            &macro_stop_btn,
            &sync_pause_btn,
            &sync_stop_btn,
        );
        pw.wire_sidebar_tools(
            &vol_pop,
            &vol_mute_btn,
            &ov_pop,
            &ov_eye_btn,
            &ctrl_quick_pop,
            &cq_open_ed,
            &macro_pop,
            &macro_open_tool,
            &sp_view,
            &sp_dir,
            &sync_btn,
            &guide_btn,
            &settings_btn,
            &back_btn,
            &recent_btn,
            &home_btn,
        );
        pw.wire_fullscreen_controls(&fs_banner_close, &aim_hint_close, &aim_hint_pop, &aim_never, &aim_just_close, &fs_back, &fs_recent, &fs_home, &fs_exit);
        pw.wire_shortcuts();
        pw.start_frame_and_event_loops();
        pw.rebuild_tabs();
        pw.rebuild_home_grid();
        pw.refresh_notifications();
        pw.refresh_sidebar_states();

        pw
    }

    pub fn present(&self) {
        self.window.present();
    }

    fn wire_resize_border(&self) {
        let click = GestureClick::new();
        click.set_propagation_phase(gtk4::PropagationPhase::Capture);
        click.set_button(1);
        let win = self.window.clone();
        let cached_fs = Rc::clone(&self.cached_fullscreen);
        click.connect_pressed(move |g, _n, x, y| {
            if win.is_maximized() || cached_fs.get() {
                return;
            }
            let w = win.width() as f64;
            let h = win.height() as f64;
            let Some(edge) = detect_resize_edge(x, y, w, h) else {
                return;
            };
            if let Some(surface) = win.surface() {
                if let Ok(toplevel) = surface.downcast::<gdk4::Toplevel>() {
                    if let Some(device) = g.current_event_device() {
                        g.set_state(gtk4::EventSequenceState::Claimed);
                        toplevel.begin_resize(edge, Some(&device), 1, x, y, g.current_event_time());
                    }
                }
            }
        });
        self.window.add_controller(click);
    }

    fn wire_window_controls(
        &self,
        min_btn: &Button,
        max_btn: &Button,
        close_btn: &Button,
        sidebar_toggle_btn: &Button,
    ) {
        {
            let w = self.window.clone();
            min_btn.connect_clicked(move |_| w.minimize());
        }
        {
            let w = self.window.clone();
            let img = self.max_btn_img.clone();
            max_btn.connect_clicked(move |_| {
                if w.is_maximized() {
                    w.unmaximize();
                } else {
                    w.maximize();
                }
                set_button_icon(
                    &img,
                    if w.is_maximized() {
                        "win-restore"
                    } else {
                        "win-max"
                    },
                );
            });
        }
        {
            let img = self.max_btn_img.clone();
            self.window.connect_maximized_notify(move |win| {
                let maximized = win.is_maximized();
                if maximized {
                    win.add_css_class("qp-maximized");
                    set_button_icon(&img, "win-restore");
                } else {
                    win.remove_css_class("qp-maximized");
                    set_button_icon(&img, "win-max");
                }
            });
        }
        {
            let w = self.window.clone();
            close_btn.connect_clicked(move |_| {
                w.close();
            });
        }
        {
            let pw = self.clone();
            let btn = sidebar_toggle_btn.clone();
            sidebar_toggle_btn.connect_clicked(move |_| {
                let expanded = {
                    let mut st = pw.state.lock();
                    st.sidebar_expanded = !st.sidebar_expanded;
                    st.sidebar_expanded
                };
                pw.sidebar.set_visible(expanded);
                if !pw.window.is_maximized() && !pw.state.lock().fullscreen {
                    let cur_w = pw.window.width();
                    let cur_h = pw.window.height();
                    if cur_w > 0 && cur_h > 0 {
                        let next_w = if expanded {
                            cur_w + SIDEBAR_WIDTH_PX
                        } else {
                            (cur_w - SIDEBAR_WIDTH_PX).max(MIN_WIDTH)
                        };
                        pw.window.set_default_size(next_w, cur_h);
                    }
                }
                set_button_icon(
                    &pw.sidebar_toggle_img,
                    if expanded {
                        "sidebar-collapse"
                    } else {
                        "sidebar-expand"
                    },
                );
                let locale = pw.state.lock().locale();
                btn.set_tooltip_text(Some(tr(
                    locale,
                    if expanded {
                        "shell.sidebar_hide"
                    } else {
                        "shell.sidebar_show"
                    },
                )));
            });
        }
        {
            let pw = self.clone();
            self.window.connect_close_request(move |_win| {
                if pw.force_close.get() {
                    return glib::Propagation::Proceed;
                }
                if pw.shutting_down.get() {
                    return glib::Propagation::Stop;
                }
                let (ask, action, active_work) = {
                    let st = pw.state.lock();
                    let h = st.active_input_handle();
                    let macro_on = h.as_ref().is_some_and(|ih| {
                        ih.is_macro_recording() || ih.macro_status().state != PlaybackState::Idle
                    });
                    let sync_on = h
                        .as_ref()
                        .is_some_and(|ih| matches!(ih.sync_state().role, SyncRole::Leader));
                    (
                        st.global.confirm_on_close,
                        st.global.close_action,
                        st.is_recording() || macro_on || sync_on,
                    )
                };
                if ask || active_work {
                    let pw_q = pw.clone();
                    dialogs::show_exit_dialog(&pw.window, Arc::clone(&pw.state), move || {
                        pw_q.begin_async_shutdown();
                    });
                    return glib::Propagation::Stop;
                }
                if action == qp_core::models::ExitBehavior::RestartCurrent {
                    let id = pw.state.lock().active_instance_id.clone();
                    AppStateInner::restart_instance_async(Arc::clone(&pw.state), id);
                    return glib::Propagation::Stop;
                }
                pw.begin_async_shutdown();
                glib::Propagation::Stop
            });
        }
    }

    fn sync_viewport_cache(&self) {
        let (handle, mailbox, metrics, gfx_ready, recording, sl, ed, pl, hw_gl, rec_fps, target_fps, eco_interval) = {
            let st = self.state.lock();
            let inst = st.active_instance();
            let run = st.running.get(&st.active_instance_id);
            let target_fps = qp_qemu::command::resolve_display_target_fps(
                inst.fps_cap,
                inst.high_fps_enabled,
                inst.ultra_high_fps_enabled,
                inst.vsync_enabled,
                None,
            );
            (
                run.and_then(|r| r.input_handle.clone()),
                run.map(|r| r.frame_mailbox.clone()),
                run.and_then(|r| r.runner.display_metrics()),
                run.is_some_and(|r| r.graphics_ready_notified),
                run.is_some_and(|r| r.recording.is_some()),
                st.screen_locked,
                st.controls_editor_open,
                st.pointer_locked,
                inst.graphics.renderer_api.is_hardware(),
                inst.fps_cap.clamp(15, 60),
                target_fps,
                st.active_eco_frame_interval(),
            )
        };
        if let Some(ref h) = handle {
            if h.pan_interval() != qp_input::engine::pan_interval_for_target_fps(target_fps) {
                let _ = h.set_target_fps(target_fps);
            }
        }
        self.viewport.set_eco_frame_interval(eco_interval);
        self.viewport.sync_cached_runtime_state(
            handle,
            mailbox,
            metrics,
            gfx_ready,
            recording,
            sl,
            ed,
            pl,
            hw_gl,
            rec_fps,
        );
    }

    fn schedule_deferred_persist(&self) {
        if let Some(prev) = self.deferred_persist_source.borrow_mut().take() {
            prev.remove();
        }
        let pw = self.clone();
        let src_slot = Rc::clone(&self.deferred_persist_source);
        let id = glib::timeout_add_local_once(Duration::from_millis(300), move || {
            src_slot.borrow_mut().take();
            pw.state.lock().flush_deferred_persist();
        });
        *self.deferred_persist_source.borrow_mut() = Some(id);
    }

    fn flush_deferred_persist_now(&self) {
        if let Some(prev) = self.deferred_persist_source.borrow_mut().take() {
            prev.remove();
        }
        self.state.lock().flush_deferred_persist();
    }

    fn drain_ui_events(&self) {
        const MAX_EVENTS_PER_DRAIN: usize = 64;
        let mut processed = 0usize;
        while processed < MAX_EVENTS_PER_DRAIN {
            let Ok(ev) = self.ui_rx.try_recv() else {
                break;
            };
            processed += 1;
            self.handle_ui_event(ev);
        }
    }

    fn begin_async_shutdown(&self) {
        if self.shutting_down.replace(true) {
            return;
        }
        self.flush_deferred_persist_now();
        self.viewport.set_aim_locked(false);
        let (running, ui_tx) = {
            let mut st = self.state.lock();
            (st.take_all_running(), st.ui_tx.clone())
        };
        self.sync_viewport_cache();
        if running.is_empty() {
            self.finish_shutdown_or_relaunch();
            return;
        }
        self.topbar.set_sensitive(false);
        self.body_box.set_sensitive(false);
        self.shutdown_spinner.start();
        self.shutdown_scrim.set_visible(true);
        let tx_fallback = ui_tx.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("qp-shutdown".to_string())
            .spawn(move || {
                crate::state::AppStateInner::stop_running_instances_blocking(running);
                let _ = ui_tx.send(UiEvent::ShutdownComplete);
            })
        {
            tracing::error!(?err, "failed to spawn shutdown worker thread");
            let _ = tx_fallback.send(UiEvent::ShutdownComplete);
        }
    }

    fn wire_home_actions(&self, rec_restart_btn: &Button, rec_sw_btn: &Button) {
        let launch_active = {
            let pw = self.clone();
            Rc::new(move || {
                let id = pw.state.lock().active_instance_id.clone();
                pw.recovery_banner.set_visible(false);
                pw.center_stack.set_visible_child_name("guest");
                pw.viewport.set_boot_visible(true);
                AppStateInner::start_instance_async(Arc::clone(&pw.state), id);
                pw.refresh_sidebar_states();
            })
        };
        {
            let f = Rc::clone(&launch_active);
            self.start_vm_btn.connect_clicked(move |_| f());
        }
        {
            let f = launch_active;
            self.empty_start_btn.connect_clicked(move |_| f());
        }
        {
            let pw = self.clone();
            self.install_btn.connect_clicked(move |_| {
                let dlg = FileDialog::new();
                let filter = FileFilter::new();
                filter.add_pattern("*.apk");
                filter.add_pattern("*.xapk");
                filter.add_pattern("*.apkm");
                filter.add_pattern("*.apks");
                let filters = gio::ListStore::new::<FileFilter>();
                filters.append(&filter);
                dlg.set_filters(Some(&filters));
                let st_cb = Arc::clone(&pw.state);
                dlg.open(Some(&pw.window), gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res {
                        if let Some(path) = file.path() {
                            st_cb.lock().install_package_async(path);
                        }
                    }
                });
            });
        }
        {
            let pw = self.clone();
            self.uninstall_btn.connect_clicked(move |_| {
                let mut st = pw.state.lock();
                st.uninstall_mode = !st.uninstall_mode;
                drop(st);
                pw.rebuild_home_grid();
            });
        }
        {
            let pw = self.clone();
            rec_restart_btn.connect_clicked(move |_| {
                pw.recovery_banner.set_visible(false);
                let id = pw.state.lock().active_instance_id.clone();
                pw.center_stack.set_visible_child_name("guest");
                pw.viewport.set_boot_visible(true);
                AppStateInner::restart_instance_async(Arc::clone(&pw.state), id);
            });
        }
        {
            let pw = self.clone();
            rec_sw_btn.connect_clicked(move |_| {
                pw.recovery_banner.set_visible(false);
                let id = {
                    let mut st = pw.state.lock();
                    let id = st.active_instance_id.clone();
                    let inst_clone = {
                        let inst = st.active_instance_mut();
                        inst.graphics.renderer_api = qp_core::models::RendererMode::Software;
                        inst.clone()
                    };
                    st.persist_instance(&inst_clone);
                    id
                };
                pw.center_stack.set_visible_child_name("guest");
                pw.viewport.set_boot_visible(true);
                AppStateInner::restart_instance_async(Arc::clone(&pw.state), id);
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_header_popovers(
        &self,
        bell_btn: &Button,
        notif_pop: &Popover,
        menu_btn: &Button,
        menu_pop: &Popover,
        m_settings: &Button,
        m_sync: &Button,
        m_align: &Button,
        m_theme_dark: &Button,
        m_theme_light: &Button,
        m_paste: &Button,
        m_media: &Button,
        m_free_mem: &Button,
        m_guide: &Button,
        m_tips: &Button,
        tab_overflow_btn: &Button,
        rec_stop_btn: &Button,
        macro_stop_btn: &Button,
        sync_pause_btn: &Button,
        sync_stop_btn: &Button,
    ) {
        {
            let pop = notif_pop.clone();
            let pw = self.clone();
            bell_btn.connect_clicked(move |_| {
                pw.refresh_notifications();
                pop.popup();
            });
        }
        {
            let pop = menu_pop.clone();
            menu_btn.connect_clicked(move |_| pop.popup());
        }
        {
            let st = Arc::clone(&self.state);
            self.pin_switch.connect_active_notify(move |sw| {
                let on = sw.is_active();
                let mut st = st.lock();
                if st.always_on_top == on {
                    return;
                }
                st.always_on_top = on;
                let clone = {
                    let inst = st.active_instance_mut();
                    inst.pin_to_top = on;
                    inst.clone()
                };
                st.persist_instance(&clone);
            });
        }
        for (btn, ev) in [
            (m_settings, UiEvent::OpenSettings),
            (m_sync, UiEvent::OpenSyncWindow),
            (m_guide, UiEvent::OpenControlsGuide),
        ] {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            btn.connect_clicked(move |_| {
                pop.popdown();
                st.lock().emit(ev.clone());
            });
        }
        {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            m_align.connect_clicked(move |_| {
                pop.popdown();
                st.lock().emit(UiEvent::OpenMultiInstance);
            });
        }
        {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            m_theme_dark.connect_clicked(move |_| {
                pop.popdown();
                st.lock().reload_theme(ThemeKind::Dark);
            });
        }
        {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            m_theme_light.connect_clicked(move |_| {
                pop.popdown();
                st.lock().reload_theme(ThemeKind::Light);
            });
        }
        {
            let pw = self.clone();
            let pop = menu_pop.clone();
            m_paste.connect_clicked(move |_| {
                pop.popdown();
                dialogs::show_paste_text_dialog(&pw.window, Arc::clone(&pw.state));
            });
        }
        {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            m_media.connect_clicked(move |_| {
                pop.popdown();
                st.lock().emit(UiEvent::OpenMediaManager);
            });
        }
        {
            let st = Arc::clone(&self.state);
            let pop = menu_pop.clone();
            m_free_mem.connect_clicked(move |_| {
                pop.popdown();
                st.lock().free_memory();
            });
        }
        {
            let pw = self.clone();
            let pop = menu_pop.clone();
            m_tips.connect_clicked(move |_| {
                pop.popdown();
                dialogs::show_performance_tips_dialog(&pw.window, Arc::clone(&pw.state));
            });
        }
        {
            let pop = self.tab_overflow_pop.clone();
            tab_overflow_btn.connect_clicked(move |_| pop.popup());
        }
        {
            let st = Arc::clone(&self.state);
            rec_stop_btn.connect_clicked(move |_| st.lock().toggle_recording());
        }
        {
            let st = Arc::clone(&self.state);
            macro_stop_btn.connect_clicked(move |_| {
                if let Some(h) = st.lock().active_input_handle() {
                    let _ = h.stop_macro_playback();
                    let _ = h.stop_macro_recording();
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            sync_pause_btn.connect_clicked(move |_| {
                if let Some(h) = st.lock().active_input_handle() {
                    let paused = h.sync_state().paused;
                    let _ = h.sync_set_paused(!paused);
                }
            });
        }
        {
            let st = Arc::clone(&self.state);
            sync_stop_btn.connect_clicked(move |_| {
                if let Some(h) = st.lock().active_input_handle() {
                    let _ = h.sync_stop();
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_sidebar_tools(
        &self,
        vol_pop: &Popover,
        vol_mute_btn: &Button,
        ov_pop: &Popover,
        ov_eye_btn: &Button,
        ctrl_quick_pop: &Popover,
        cq_open_ed: &Button,
        macro_pop: &Popover,
        macro_open_tool: &Button,
        sp_view: &Button,
        sp_dir: &Button,
        sync_btn: &Button,
        guide_btn: &Button,
        settings_btn: &Button,
        back_btn: &Button,
        recent_btn: &Button,
        home_btn: &Button,
    ) {
        for (tool, btn, _img) in &self.dynamic_tool_buttons {
            let pw = self.clone();
            let vol_pop = vol_pop.clone();
            let ov_pop = ov_pop.clone();
            let ctrl_quick_pop = ctrl_quick_pop.clone();
            let macro_pop = macro_pop.clone();
            let tool = *tool;
            btn.connect_clicked(move |_| match tool {
                DynamicTool::Fullscreen => pw.toggle_fullscreen(),
                DynamicTool::Volume => vol_pop.popup(),
                DynamicTool::LockCursor => pw.toggle_cursor_lock(),
                DynamicTool::Overlay => ov_pop.popup(),
                DynamicTool::ControlsEditor => {
                    pw.refresh_controls_quick_popover();
                    ctrl_quick_pop.popup();
                }
                DynamicTool::ControlsSwitch => {
                    let mut st = pw.state.lock();
                    let next = !st.controls_enabled;
                    st.set_controls_enabled(next);
                    drop(st);
                    pw.refresh_sidebar_states();
                }
                DynamicTool::Gamepad => {
                    dialogs::show_gamepad_dialog(&pw.window, Arc::clone(&pw.state));
                }
                DynamicTool::Macro => {
                    pw.refresh_macro_bookmarks();
                    macro_pop.popup();
                }
                DynamicTool::Screenshot => {
                    let rgba = pw.viewport.capture_rgba();
                    pw.state.lock().take_screenshot(rgba);
                }
                DynamicTool::Record => {
                    pw.state.lock().toggle_recording();
                    pw.refresh_sidebar_states();
                }
                DynamicTool::MediaFolder => pw.state.lock().open_media_folder(),
                DynamicTool::MultiInstance => pw.state.lock().emit(UiEvent::OpenMultiInstance),
                DynamicTool::Location => pw.state.lock().emit(UiEvent::OpenLocationDialog),
                DynamicTool::Shake => pw.state.lock().trigger_shake(),
                DynamicTool::Rotate => pw.state.lock().rotate_active(),
            });
        }

        // More overflow popover.
        {
            let pop = self.more_tool_pop.clone();
            let pw = self.clone();
            self.more_tool_btn.connect_clicked(move |_| {
                pw.rebuild_more_tool_popover();
                pop.popup();
            });
        }

        // Volume popover actions.
        {
            let pw = self.clone();
            let readout = self.vol_readout.clone();
            self.vol_scale.connect_value_changed(move |sc| {
                if pw.syncing_volume.get() {
                    return;
                }
                let v = sc.value().round().clamp(0.0, 100.0) as u8;
                readout.set_text(&format!("{v}"));
                let changed = {
                    let mut st = pw.state.lock();
                    let m = st.muted;
                    let ma = st.mute_all;
                    st.apply_volume_live(v, m, ma)
                };
                if changed {
                    pw.schedule_deferred_persist();
                }
            });
        }
        {
            let pw = self.clone();
            vol_pop.connect_closed(move |_| {
                pw.flush_deferred_persist_now();
            });
        }
        {
            let st = Arc::clone(&self.state);
            let img = self.vol_mute_img.clone();
            vol_mute_btn.connect_clicked(move |_| {
                let mut st = st.lock();
                let next_m = !st.muted;
                let v = st.volume;
                let ma = st.mute_all;
                st.apply_volume(v, next_m, ma);
                set_button_icon(&img, if next_m { "volume-mute" } else { "volume" });
            });
        }
        {
            let pw = self.clone();
            self.vol_mute_all_cb.connect_toggled(move |cb| {
                if pw.syncing_volume.get() {
                    return;
                }
                let mut st = pw.state.lock();
                let v = st.volume;
                let m = st.muted;
                st.apply_volume(v, m, cb.is_active());
            });
        }

        // Overlay opacity popover.
        {
            let pw = self.clone();
            ov_eye_btn.connect_clicked(move |_| {
                let mut st = pw.state.lock();
                let next = !st.overlay_visible;
                st.set_overlay_visible(next);
                drop(st);
                pw.viewport.set_overlay_visible(next);
                pw.refresh_sidebar_states();
            });
        }
        {
            let pw = self.clone();
            self.opacity_scale.connect_value_changed(move |sc| {
                if pw.syncing_opacity.get() {
                    return;
                }
                let val = crate::state::quantize_opacity(sc.value() as f32);
                pw.opacity_readout.set_text(&format!("{:.0}%", val * 100.0));
                pw.viewport.set_overlay_opacity(val);
                if pw.state.lock().set_overlay_opacity_live(val) {
                    pw.schedule_deferred_persist();
                }
            });
        }
        {
            let pw = self.clone();
            ov_pop.connect_closed(move |_| {
                pw.flush_deferred_persist_now();
            });
        }

        // Controls Quick popover.
        {
            let pw = self.clone();
            self.controls_quick_switch.connect_active_notify(move |sw| {
                let on = sw.is_active();
                let mut st = pw.state.lock();
                if st.controls_enabled != on {
                    st.set_controls_enabled(on);
                }
                drop(st);
                pw.refresh_sidebar_states();
            });
        }
        {
            let pw = self.clone();
            let pop = ctrl_quick_pop.clone();
            cq_open_ed.connect_clicked(move |_| {
                pop.popdown();
                pw.open_controls_editor();
            });
        }

        // Macro popover.
        {
            let st = Arc::clone(&self.state);
            let pop = macro_pop.clone();
            macro_open_tool.connect_clicked(move |_| {
                pop.popdown();
                st.lock().emit(UiEvent::OpenMacroManager);
            });
        }

        // Screenshot popover.
        {
            let pw = self.clone();
            sp_view.connect_clicked(move |_| {
                if let Some(ref p) = pw.state.lock().latest_screenshot_path {
                    let _ = open::that(p);
                }
                pw.shot_pop.popdown();
            });
        }
        {
            let pw = self.clone();
            sp_dir.connect_clicked(move |_| {
                pw.state.lock().open_media_folder();
                pw.shot_pop.popdown();
            });
        }

        // Lower 5 static buttons.
        {
            let st = Arc::clone(&self.state);
            sync_btn.connect_clicked(move |_| st.lock().emit(UiEvent::OpenSyncWindow));
        }
        {
            let pw = self.clone();
            guide_btn.connect_clicked(move |_| pw.toggle_guide_drawer());
        }
        {
            let st = Arc::clone(&self.state);
            settings_btn.connect_clicked(move |_| st.lock().emit(UiEvent::OpenSettings));
        }
        {
            let st = Arc::clone(&self.state);
            back_btn.connect_clicked(move |_| st.lock().nav_back());
        }
        {
            let pw = self.clone();
            recent_btn.connect_clicked(move |_| {
                let running = {
                    let st = pw.state.lock();
                    st.active_instance_running()
                };
                pw.center_stack.set_visible_child_name("guest");
                if running {
                    pw.state.lock().nav_recent();
                }
            });
        }
        {
            let pw = self.clone();
            home_btn.connect_clicked(move |_| {
                let (running, id) = {
                    let mut st = pw.state.lock();
                    st.active_tab_pkg = None;
                    (st.active_instance_running(), st.active_instance_id.clone())
                };
                pw.center_stack.set_visible_child_name("guest");
                pw.rebuild_tabs();
                if running {
                    pw.state.lock().nav_home();
                } else {
                    AppStateInner::start_instance_async(Arc::clone(&pw.state), id);
                }
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_fullscreen_controls(
        &self,
        fs_banner_close: &Button,
        aim_hint_close: &Button,
        aim_hint_pop: &Popover,
        aim_never: &Button,
        aim_just_close: &Button,
        fs_back: &Button,
        fs_recent: &Button,
        fs_home: &Button,
        fs_exit: &Button,
    ) {
        {
            let b = self.fs_banner.clone();
            fs_banner_close.connect_clicked(move |_| b.set_visible(false));
        }
        {
            let pop = aim_hint_pop.clone();
            aim_hint_close.connect_clicked(move |_| pop.popup());
        }
        {
            let pw = self.clone();
            let pop = aim_hint_pop.clone();
            aim_never.connect_clicked(move |_| {
                pop.popdown();
                pw.aim_hint_pill.set_visible(false);
                let mut st = pw.state.lock();
                let clone = {
                    let inst = st.active_instance_mut();
                    inst.dialogs.show_shooting_mode_hint = false;
                    inst.clone()
                };
                st.persist_instance(&clone);
            });
        }
        {
            let pill = self.aim_hint_pill.clone();
            let pop = aim_hint_pop.clone();
            aim_just_close.connect_clicked(move |_| {
                pop.popdown();
                pill.set_visible(false);
            });
        }
        {
            let st = Arc::clone(&self.state);
            fs_back.connect_clicked(move |_| st.lock().nav_back());
        }
        {
            let st = Arc::clone(&self.state);
            fs_recent.connect_clicked(move |_| st.lock().nav_recent());
        }
        {
            let st = Arc::clone(&self.state);
            fs_home.connect_clicked(move |_| st.lock().nav_home());
        }
        {
            let pw = self.clone();
            fs_exit.connect_clicked(move |_| pw.toggle_fullscreen());
        }
        {
            let st = Arc::clone(&self.state);
            let esc_cached = Rc::clone(&self.cached_escape_exits_fs);
            self.fs_esc_check.connect_toggled(move |cb| {
                let active = cb.is_active();
                esc_cached.set(active);
                let mut st = st.lock();
                st.global.escape_exits_fullscreen = active;
                st.persist_global();
            });
        }
        // Edge-reveal fullscreen topbar when hovering near y <= 6 px (disabled during FPS aim-lock).
        let edge_motion = EventControllerMotion::new();
        let pw = self.clone();
        edge_motion.connect_motion(move |_, _x, y| {
            if !pw.cached_fullscreen.get() || pw.viewport.is_aim_locked() {
                return;
            }
            if y <= 6.0 {
                pw.fs_topbar_revealer.set_visible(true);
                pw.fs_topbar_revealer.set_reveal_child(true);
                if let Some(src) = pw.fs_hide_source.borrow_mut().take() {
                    src.remove();
                }
            } else if y > 48.0
                && pw.fs_topbar_revealer.reveals_child()
                && pw.fs_hide_source.borrow().is_none()
            {
                let rev = pw.fs_topbar_revealer.clone();
                let slot = Rc::clone(&pw.fs_hide_source);
                let id = glib::timeout_add_local_once(Duration::from_millis(600), move || {
                    rev.set_reveal_child(false);
                    slot.borrow_mut().take();
                });
                *pw.fs_hide_source.borrow_mut() = Some(id);
            }
        });
        self.window.add_controller(edge_motion);
    }

    fn refresh_shortcut_cache(&self) {
        let compiled = build_shortcut_cache(&self.state.lock().shortcuts);
        *self.cached_shortcuts.borrow_mut() = compiled;
    }

    fn wire_shortcuts(&self) {
        let key_ctrl = EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let pw = self.clone();
        let mod_mask = gdk4::ModifierType::CONTROL_MASK
            | gdk4::ModifierType::ALT_MASK
            | gdk4::ModifierType::SHIFT_MASK
            | gdk4::ModifierType::SUPER_MASK;
        key_ctrl.connect_key_pressed(move |_, keyval, keycode, mods| {
            if pw.cached_editor_open.get() {
                return glib::Propagation::Proceed;
            }
            let raw = keyval.into_glib();
            let Some(canonical) = gdk_event_to_canonical(keycode, raw) else {
                return glib::Propagation::Proceed;
            };

            if pw.cached_fullscreen.get()
                && pw.cached_escape_exits_fs.get()
                && canonical == "Escape"
            {
                pw.toggle_fullscreen();
                return glib::Propagation::Stop;
            }
            if canonical == "F8" {
                pw.toggle_cursor_lock();
                return glib::Propagation::Stop;
            }

            let active_mods = mods & mod_mask;
            let matched = pw.cached_shortcuts.borrow().iter().find_map(|(m, k, action)| {
                if *m == active_mods && canonical.eq_ignore_ascii_case(k) {
                    Some(*action)
                } else {
                    None
                }
            });
            match matched {
                Some(action) => {
                    pw.dispatch_shortcut(action);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            }
        });
        self.window.add_controller(key_ctrl);
    }

    fn dispatch_shortcut(&self, action: ShortcutAction) {
        match action {
            ShortcutAction::ToggleFullscreen => self.toggle_fullscreen(),
            ShortcutAction::OpenSettings => self.state.lock().emit(UiEvent::OpenSettings),
            ShortcutAction::BossKey => self.window.minimize(),
            ShortcutAction::VolumeUp => {
                let mut st = self.state.lock();
                let next = st.volume.saturating_add(7).min(100);
                let (m, ma) = (st.muted, st.mute_all);
                st.apply_volume(next, m, ma);
            }
            ShortcutAction::VolumeDown => {
                let mut st = self.state.lock();
                let next = st.volume.saturating_sub(7);
                let (m, ma) = (st.muted, st.mute_all);
                st.apply_volume(next, m, ma);
            }
            ShortcutAction::ToggleMute => {
                let mut st = self.state.lock();
                let (v, m, ma) = (st.volume, !st.muted, st.mute_all);
                st.apply_volume(v, m, ma);
            }
            ShortcutAction::TakeScreenshot => {
                let rgba = self.viewport.capture_rgba();
                self.state.lock().take_screenshot(rgba);
            }
            ShortcutAction::RecordScreen => self.state.lock().toggle_recording(),
            ShortcutAction::AndroidHome => self.state.lock().nav_home(),
            ShortcutAction::AndroidBack => self.state.lock().nav_back(),
            ShortcutAction::Shake => self.state.lock().trigger_shake(),
            ShortcutAction::Rotate => self.state.lock().rotate_active(),
            ShortcutAction::ToggleGameControls => {
                let mut st = self.state.lock();
                let next = !st.controls_enabled;
                st.set_controls_enabled(next);
            }
            ShortcutAction::ToggleGameGuide => self.toggle_guide_drawer(),
            ShortcutAction::OpenControlsEditor => {
                if self.editor.is_open() {
                    self.editor.try_close();
                } else {
                    self.open_controls_editor();
                }
            }
            ShortcutAction::ToggleEcoMode => {
                let mut st = self.state.lock();
                let next = !st.eco_controller.is_global_enabled();
                st.eco_controller.set_global_enabled(next);
                st.apply_eco_state();
            }
            ShortcutAction::ToggleKeyOverlay => {
                let mut st = self.state.lock();
                let next = !st.overlay_visible;
                st.set_overlay_visible(next);
                drop(st);
                self.viewport.set_overlay_visible(next);
            }
            ShortcutAction::ToggleCursorLock => self.toggle_cursor_lock(),
            ShortcutAction::OpenGamepadWindow => {
                dialogs::show_gamepad_dialog(&self.window, Arc::clone(&self.state));
            }
            ShortcutAction::OpenMediaFolder => self.state.lock().open_media_folder(),
            ShortcutAction::OpenMacroRecorder => self.state.lock().emit(UiEvent::OpenMacroManager),
            ShortcutAction::ToggleInstanceManager => {
                self.state.lock().emit(UiEvent::OpenMultiInstance);
            }
            ShortcutAction::OpenSynchronizer => self.state.lock().emit(UiEvent::OpenSyncWindow),
            ShortcutAction::SetLocation => self.state.lock().emit(UiEvent::OpenLocationDialog),
            ShortcutAction::AutoTranslate => {
                debug!("auto-translate shortcut triggered (offline OCR unavailable)");
            }
        }
        self.refresh_sidebar_states();
    }

    pub(crate) fn toggle_fullscreen(&self) {
        let enter_fs = {
            let mut st = self.state.lock();
            st.fullscreen = !st.fullscreen;
            st.fullscreen
        };
        self.cached_fullscreen.set(enter_fs);
        if enter_fs {
            self.window.add_css_class("qp-fullscreen");
            self.window.fullscreen();
            self.topbar_handle.set_visible(false);
            self.topbar.set_visible(false);
            self.fs_topbar_revealer.set_reveal_child(false);
            self.fs_topbar_revealer.set_visible(false);
            self.sidebar.set_visible(false);
            self.fs_banner.set_visible(true);
            let banner = self.fs_banner.clone();
            glib::timeout_add_local_once(Duration::from_secs(3), move || {
                banner.set_visible(false);
            });
        } else {
            self.window.remove_css_class("qp-fullscreen");
            self.window.unfullscreen();
            self.topbar_handle.set_visible(true);
            self.topbar.set_visible(true);
            self.fs_topbar_revealer.set_reveal_child(false);
            self.fs_topbar_revealer.set_visible(false);
            self.fs_banner.set_visible(false);
            let expanded = self.state.lock().sidebar_expanded;
            self.sidebar.set_visible(expanded);
        }
        self.sync_fullscreen_stretch();
        self.refresh_sidebar_states();
    }

    fn sync_fullscreen_stretch(&self) {
        let stretch = self.cached_fullscreen.get()
            && self.state.lock().active_instance().display.stretch_fullscreen;
        self.viewport.set_stretch_to_fill(stretch);
    }

    fn toggle_cursor_lock(&self) {
        let locked = {
            let mut st = self.state.lock();
            st.pointer_locked = !st.pointer_locked;
            st.pointer_locked
        };
        self.viewport.set_aim_locked(locked);
        let msg = {
            let st = self.state.lock();
            if locked {
                st.tr_fmt("popover.hint_release_cursor", &[("key", "F8")])
            } else {
                st.tr_fmt("popover.hint_shoot_mode", &[("key", "F1")])
            }
        };
        self.push_toast(&msg, false);
        self.refresh_sidebar_states();
    }

    fn open_controls_editor(&self) {
        self.drain_ui_events();
        if self.guide.root.is_visible() {
            self.guide.root.set_visible(false);
            self.state.lock().guide_drawer_open = false;
        }
        self.center_stack.set_visible_child_name("guest");
        self.cached_editor_open.set(true);
        self.viewport.set_editor_open(true);
        self.editor.open();
        self.sync_viewport_cache();

        let (maximized, fullscreen) = (self.window.is_maximized(), self.state.lock().fullscreen);
        if !maximized && !fullscreen && self.pre_editor_window_width.get().is_none() {
            let cur_w = self.window.width();
            let cur_h = self.window.height();
            if cur_w > 0 && cur_h > 0 {
                let max_w = self
                    .window
                    .surface()
                    .and_then(|s| gtk4::prelude::WidgetExt::display(&self.window).monitor_at_surface(&s))
                    .map(|m| m.geometry().width() - 40)
                    .unwrap_or(1920);
                let target_w = (cur_w + EDITOR_PANEL_WIDTH_PX).min(max_w.max(cur_w));
                self.pre_editor_window_width.set(Some(cur_w));
                self.window.set_default_size(target_w, cur_h);
            }
        }
    }

    fn toggle_guide_drawer(&self) {
        let open = !self.guide.root.is_visible();
        self.guide.root.set_visible(open);
        self.state.lock().guide_drawer_open = open;
        if open {
            self.guide.sync_from_state();
        }
    }

    fn start_frame_and_event_loops(&self) {
        // Event-driven DMABUF frame pump synced to display vblank that sleeps at 0 Hz when idle.
        self.sync_viewport_cache();
        self.viewport.start_frame_pump(Arc::clone(&self.state));

        // Adaptive UI housekeeping timer: 16 ms while any VM runs/starts, strictly BELOW
        // GDK_PRIORITY_REDRAW (120) and DMABUF wakeups (115) so UI work never preempts frame
        // presentation, relaxing to 100 ms when idle.
        fn schedule_ui_tick(pw: PlayerWindow, pill_tick: Rc<Cell<u8>>, interval_ms: u64) {
            glib::timeout_add_local_full(
                Duration::from_millis(interval_ms),
                glib::Priority::from(130),
                move || {
                    if pw.force_close.get() {
                        return glib::ControlFlow::Break;
                    }
                    pw.drain_ui_events();
                    let vm_active = {
                        let st = pw.state.lock();
                        !st.running.is_empty() || !st.starting.is_empty()
                    };
                    if vm_active {
                        pw.viewport.refresh_overlay_active(&pw.state);
                        let tick = pill_tick.get().wrapping_add(1);
                        if tick >= 16 {
                            pill_tick.set(0);
                            pw.sync_viewport_and_live_pills();
                            pw.update_sidebar_overflow();
                        } else {
                            pill_tick.set(tick);
                        }
                        if interval_ms != 16 {
                            schedule_ui_tick(pw.clone(), Rc::clone(&pill_tick), 16);
                            return glib::ControlFlow::Break;
                        }
                    } else if interval_ms != 100 {
                        schedule_ui_tick(pw.clone(), Rc::clone(&pill_tick), 100);
                        return glib::ControlFlow::Break;
                    }
                    glib::ControlFlow::Continue
                },
            );
        }
        schedule_ui_tick(self.clone(), Rc::new(Cell::new(0u8)), 16);
    }

    fn show_active_instance(&self) {
        let (locale, first_boot, live, ready, provisioning, pin, controls) = {
            let st = self.state.lock();
            let id = &st.active_instance_id;
            let run = st.running.get(id);
            (
                st.locale(),
                st.is_instance_first_boot(id),
                run.is_some() || st.starting.contains(id),
                run.is_some_and(|r| r.graphics_ready_notified || r.boot_completed),
                st.provisioning.get(id).cloned(),
                st.always_on_top,
                st.controls_enabled,
            )
        };
        self.viewport.set_aim_locked(false);
        self.recovery_banner.set_visible(false);
        self.aim_hint_pill.set_visible(false);
        self.pin_switch.set_active(pin);
        self.controls_quick_switch.set_active(controls);
        self.viewport.set_first_boot(first_boot, locale);
        self.viewport.set_boot_visible(live && !ready);
        if let Some(label) = provisioning {
            self.viewport.set_provision_progress(&label, 0.0);
        } else if live && !ready {
            self.viewport
                .set_boot_milestone(BootMilestone::ProcessStarted, locale);
        }
        self.sync_viewport_cache();
        self.center_stack
            .set_visible_child_name(if live { "guest" } else { "home" });
        if live {
            self.viewport.surface.grab_focus();
        }
        self.rebuild_tabs();
        self.rebuild_home_grid();
        self.refresh_sidebar_states();
        self.update_live_pills();
    }

    /// Central event dispatcher for background worker events.
    fn handle_ui_event(&self, ev: UiEvent) {
        match ev {
            UiEvent::Toast { message, is_error } => self.push_toast(&message, is_error),
            UiEvent::ActiveInstanceChanged => self.show_active_instance(),
            UiEvent::InstanceStateChanged { id, state } => {
                if id != self.state.lock().active_instance_id {
                    return;
                }
                self.sync_viewport_cache();
                self.refresh_sidebar_states();
                let (running, any_running, vcpus) = {
                    let st = self.state.lock();
                    (
                        st.active_instance_running(),
                        !st.running.is_empty(),
                        st.active_instance().vcpu_count.max(1) as usize,
                    )
                };
                if state == InstanceState::Running {
                    qp_qemu::apply_host_process_tuning(vcpus);
                } else if !any_running {
                    qp_qemu::reset_host_process_affinity();
                }
                self.start_vm_btn.set_visible(!running);
                self.empty_start_btn.set_visible(!running);
                if !running && state == InstanceState::Stopped {
                    self.viewport.set_boot_visible(false);
                    self.center_stack.set_visible_child_name("home");
                    self.aim_hint_pill.set_visible(false);
                    self.rebuild_tabs();
                }
            }
            UiEvent::PlayerStateChanged { id, state } => {
                let (locale, starting) = {
                    let st = self.state.lock();
                    if id != st.active_instance_id {
                        return;
                    }
                    (st.locale(), st.starting.contains(&id))
                };
                if state == PlayerState::Starting && starting {
                    self.recovery_banner.set_visible(false);
                    self.center_stack.set_visible_child_name("guest");
                    self.viewport.surface.grab_focus();
                    self.viewport.set_boot_visible(true);
                    self.viewport
                        .set_boot_milestone(BootMilestone::ProcessStarted, locale);
                }
                self.sync_viewport_cache();
                debug!(?state, "player state updated");
            }
            UiEvent::Provisioning {
                id,
                label,
                fraction,
            } => {
                if id == self.state.lock().active_instance_id {
                    self.center_stack.set_visible_child_name("guest");
                    self.viewport.set_provision_progress(&label, fraction);
                }
            }
            UiEvent::BootMilestone { id, milestone } => {
                let mut st = self.state.lock();
                if milestone == BootMilestone::BootCompleted {
                    if let Some(run) = st.running.get_mut(&id) {
                        run.boot_completed = true;
                    }
                    let persist_inst = if let Some(inst) = st.instances.get_mut(&id) {
                        if !inst.first_boot_completed {
                            inst.first_boot_completed = true;
                            Some(inst.clone())
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(clone) = persist_inst {
                        st.persist_instance(&clone);
                    }
                }
                if id != st.active_instance_id
                    || (!st.active_instance_running() && !st.starting.contains(&id))
                {
                    return;
                }
                let locale = st.locale();
                if milestone == BootMilestone::BootCompleted {
                    let has_aim = st
                        .active_scheme()
                        .controls
                        .iter()
                        .any(|c| matches!(c.kind, qp_core::keymap::ControlKind::AimPanShoot { .. }));
                    let show_hint = st.active_instance().dialogs.show_shooting_mode_hint && has_aim;
                    drop(st);
                    self.viewport.set_first_boot(false, locale);
                    self.aim_hint_pill.set_visible(show_hint);
                } else {
                    drop(st);
                }
                self.center_stack.set_visible_child_name("guest");
                self.viewport.set_boot_milestone(milestone, locale);
            }
            UiEvent::BootFailed { id, reason } => {
                if id != self.state.lock().active_instance_id {
                    self.push_toast(
                        &format!("{id} — {}", reason.lines().next().unwrap_or("")),
                        true,
                    );
                    return;
                }
                self.viewport.set_boot_visible(false);
                self.center_stack.set_visible_child_name("home");
                let locale = self.state.lock().locale();
                self.recovery_lbl.set_text(&format!(
                    "{}\n{}",
                    tr(locale, "recovery.title"),
                    reason.lines().next().unwrap_or("")
                ));
                self.recovery_banner.set_visible(true);
                dialogs::show_recovery_dialog(&self.window, Arc::clone(&self.state), id, reason);
            }
            UiEvent::AppsRefreshed { id, apps } => {
                {
                    let mut st = self.state.lock();
                    if id == st.active_instance_id {
                        for tab in &mut st.active_app_tabs {
                            if let Some(fresh) = apps.iter().find(|a| a.package_id == tab.package_id)
                            {
                                tab.label = fresh.label.clone();
                                if fresh.icon_path.is_some() {
                                    tab.icon_path = fresh.icon_path.clone();
                                }
                                if fresh.launch_activity.is_some() {
                                    tab.launch_activity = fresh.launch_activity.clone();
                                }
                            }
                        }
                    }
                    st.apps_by_instance.insert(id, apps);
                }
                self.rebuild_tabs();
                self.rebuild_home_grid();
            }
            UiEvent::InstallProgress(p) => {
                self.state.lock().install_progress = Some(p);
                self.rebuild_home_grid();
            }
            UiEvent::InstallFinished => {
                self.state.lock().install_progress = None;
                self.rebuild_home_grid();
            }
            UiEvent::AppInstalled { id, entry } => {
                {
                    let mut st = self.state.lock();
                    let list = st.apps_by_instance.entry(id).or_default();
                    if let Some(existing) = list.iter_mut().find(|a| a.package_id == entry.package_id)
                    {
                        existing.label = entry.label;
                        if entry.icon_path.is_some() {
                            existing.icon_path = entry.icon_path;
                        }
                    } else {
                        list.push(entry);
                        list.sort_by_key(|a| a.label.to_lowercase());
                    }
                }
                self.rebuild_home_grid();
            }
            UiEvent::NotificationAdded(item) => {
                {
                    let mut st = self.state.lock();
                    st.notifications.insert(0, item);
                    st.persist_notifications();
                }
                self.refresh_notifications();
            }
            UiEvent::ScreenshotSaved(path) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("screenshot")
                    .to_string();
                self.state.lock().latest_screenshot_path = Some(path);
                self.shot_path_lbl.set_text(&name);
                self.shot_pop.popup();
            }
            UiEvent::RecordingChanged { id, active, .. } => {
                if !active {
                    let mut st = self.state.lock();
                    if let Some(run) = st.running.get_mut(&id) {
                        run.recording = None;
                    }
                }
                if id != self.state.lock().active_instance_id {
                    return;
                }
                self.sync_viewport_cache();
                self.rec_pill.set_visible(active);
                self.refresh_sidebar_states();
            }
            UiEvent::MacroStateChanged | UiEvent::SyncStateChanged => {
                self.update_live_pills();
            }
            UiEvent::EcoStateChanged(eco) => {
                self.sync_viewport_cache();
                if eco.enabled {
                    let fps = eco.target_fps.to_string();
                    let loc = self.state.lock().locale();
                    self.eco_pill_lbl
                        .set_text(&tr_fmt(loc, "eco.pill", &[("fps", &fps)]));
                    self.eco_pill.set_visible(true);
                } else {
                    self.eco_pill.set_visible(false);
                }
            }
            UiEvent::LocaleChanged(locale) => self.apply_locale(locale),
            UiEvent::ThemeChanged(theme) => {
                apply_theme(
                    &gtk4::prelude::WidgetExt::display(&self.window),
                    &self.css_provider,
                    theme,
                );
            }
            UiEvent::OrientationChanged {
                id,
                width,
                height,
                orientation,
            } => {
                if id != self.state.lock().active_instance_id {
                    return;
                }
                let orient = GuestOrientation::from_mode(orientation);
                self.viewport.set_orientation(width, height, orient);
                let (is_fs, sidebar_exp) = {
                    let st = self.state.lock();
                    (st.fullscreen, st.sidebar_expanded)
                };
                if !self.window.is_maximized() && !is_fs {
                    let (w, h) = compute_window_size_for_guest(width, height, orient, sidebar_exp);
                    self.window.set_default_size(w, h);
                }
            }
            UiEvent::ShakeTriggered { id } => {
                if id == self.state.lock().active_instance_id {
                    self.viewport.trigger_shake();
                }
            }
            UiEvent::RestartRequired { .. } => {
                let msg = self.state.lock().tr("dialog.restart_required_body").to_string();
                self.push_toast(&msg, false);
            }
            UiEvent::ControlsSchemeChanged(file) => {
                let scheme = file
                    .active_scheme()
                    .unwrap_or(&file.schemes[0])
                    .clone();
                let has_aim = scheme
                    .controls
                    .iter()
                    .any(|c| matches!(c.kind, qp_core::keymap::ControlKind::AimPanShoot { .. }));
                let show_hint = {
                    let st = self.state.lock();
                    st.has_active_app_profile
                        && st.active_instance().dialogs.show_shooting_mode_hint
                        && st.active_instance_running()
                        && has_aim
                };
                self.aim_hint_pill.set_visible(show_hint);
                self.viewport.set_scheme(scheme);
                self.guide.sync_from_state();
                self.editor.sync_external_scheme(&file);
            }
            UiEvent::OverlayVisibilityChanged(vis) => {
                self.viewport.set_overlay_visible(vis);
                self.refresh_sidebar_states();
            }
            UiEvent::OverlayOpacityChanged(op) => {
                self.viewport.set_overlay_opacity(op);
                self.opacity_readout.set_text(&format!("{:.0}%", op * 100.0));
                if (self.opacity_scale.value() - op as f64).abs() > 1e-4 {
                    self.syncing_opacity.set(true);
                    self.opacity_scale.set_value(op as f64);
                    self.syncing_opacity.set(false);
                }
                self.editor.sync_opacity(op);
            }
            UiEvent::VolumeChanged {
                volume,
                muted,
                mute_all,
            } => {
                self.syncing_volume.set(true);
                if (self.vol_scale.value() - volume as f64).abs() > 0.5 {
                    self.vol_scale.set_value(volume as f64);
                }
                self.vol_readout.set_text(&format!("{volume}"));
                if self.vol_mute_all_cb.is_active() != mute_all {
                    self.vol_mute_all_cb.set_active(mute_all);
                }
                self.syncing_volume.set(false);
                set_button_icon(
                    &self.vol_mute_img,
                    if muted || mute_all {
                        "volume-mute"
                    } else {
                        "volume"
                    },
                );
            }
            UiEvent::PointerLockChanged(locked) => {
                self.sync_viewport_cache();
                self.viewport.set_aim_locked(locked);
                self.refresh_sidebar_states();
            }
            UiEvent::ForegroundAppChanged {
                id,
                package,
                label,
                preloaded_scheme,
            } => {
                let mut st = self.state.lock();
                if id == st.active_instance_id
                    && package.as_deref().is_some_and(|pkg| {
                        should_ignore_foreground_for_closed(
                            &mut st.recently_closed_pkg,
                            pkg,
                            Instant::now(),
                        )
                    })
                {
                    return;
                }
                if let Some(run) = st.running.get_mut(&id) {
                    if !package.as_deref().is_some_and(is_transient_system_package) {
                        run.foreground_pkg = package.clone();
                    }
                }
                if id == st.active_instance_id {
                    if let Some(pkg) = package {
                        if is_launcher_package(&pkg) {
                            st.active_tab_pkg = None;
                            if let Some(file) = preloaded_scheme {
                                st.apply_preloaded_scheme(file, false);
                            } else {
                                st.load_scheme_for_package(&pkg);
                            }
                            drop(st);
                            self.rebuild_tabs();
                        } else if !is_transient_system_package(&pkg) {
                            let known_app = st
                                .apps_by_instance
                                .get(&id)
                                .and_then(|list| list.iter().find(|a| a.package_id == pkg))
                                .cloned();
                            let existing_label = st
                                .active_app_tabs
                                .iter()
                                .find(|t| t.package_id == pkg)
                                .map(|t| t.label.clone());
                            let resolved_label = resolve_display_label(
                                &pkg,
                                label.as_deref(),
                                known_app.as_ref().map(|a| a.label.as_str()),
                                existing_label.as_deref(),
                            );
                            let icon_file = st.paths.app_icon_file(&pkg);
                            let cached_icon = known_app
                                .as_ref()
                                .and_then(|a| a.icon_path.clone())
                                .or_else(|| icon_file.is_file().then_some(icon_file));

                            if let Some(existing) =
                                st.active_app_tabs.iter_mut().find(|t| t.package_id == pkg)
                            {
                                existing.label = resolved_label;
                                if existing.icon_path.is_none() && cached_icon.is_some() {
                                    existing.icon_path = cached_icon;
                                }
                                if existing.launch_activity.is_none() {
                                    existing.launch_activity =
                                        known_app.and_then(|a| a.launch_activity);
                                }
                            } else {
                                let entry = match known_app {
                                    Some(mut app) => {
                                        app.label = resolved_label;
                                        if app.icon_path.is_none() {
                                            app.icon_path = cached_icon;
                                        }
                                        app
                                    }
                                    None => AppEntry {
                                        package_id: pkg.clone(),
                                        label: resolved_label,
                                        version_name: String::new(),
                                        version_code: 0,
                                        launch_activity: None,
                                        is_system: false,
                                        icon_path: cached_icon,
                                        install_state: AppInstallState::Installed,
                                        has_notification: false,
                                        requires_gles3: false,
                                    },
                                };
                                st.active_app_tabs.push(entry);
                            }
                            st.active_tab_pkg = Some(pkg.clone());
                            if let Some(file) = preloaded_scheme {
                                st.apply_preloaded_scheme(file, false);
                            } else {
                                st.load_scheme_for_package(&pkg);
                            }
                            drop(st);
                            self.rebuild_tabs();
                        }
                    }
                }
            }
            UiEvent::AppStopped { id, package } => {
                let mut st = self.state.lock();
                if id == st.active_instance_id
                    && st
                        .recently_closed_pkg
                        .as_ref()
                        .is_some_and(|(p, _)| p == &package)
                {
                    st.recently_closed_pkg = None;
                }
            }
            UiEvent::ShortcutsChanged => {
                self.refresh_shortcut_cache();
            }
            UiEvent::AppIconReady { id, package, path } => {
                let mut updated = false;
                {
                    let mut st = self.state.lock();
                    if let Some(list) = st.apps_by_instance.get_mut(&id) {
                        for app in list.iter_mut() {
                            if app.package_id == package {
                                app.icon_path = Some(path.clone());
                                updated = true;
                            }
                        }
                    }
                    if id == st.active_instance_id {
                        for tab in &mut st.active_app_tabs {
                            if tab.package_id == package {
                                tab.icon_path = Some(path.clone());
                                updated = true;
                            }
                        }
                    }
                }
                if updated {
                    self.rebuild_tabs();
                    self.rebuild_home_grid();
                }
            }
            UiEvent::OpenControlsEditor => {
                self.open_controls_editor();
            }
            UiEvent::OpenControlsGuide => self.toggle_guide_drawer(),
            UiEvent::OpenMediaManager => {
                dialogs::show_media_manager(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenSettings => {
                settings_window::show(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenSettingsTab(tab) => {
                let id = self.state.lock().active_instance_id.clone();
                settings_window::show_for_instance(&self.window, Arc::clone(&self.state), id, tab);
            }
            UiEvent::OpenMultiInstance => {
                multi_instance_window::show(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenMacroManager => {
                macro_window::show(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenSyncWindow => {
                sync_window::show(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenLocationDialog => {
                dialogs::show_location_dialog(&self.window, Arc::clone(&self.state));
            }
            UiEvent::OpenRecoveryDialog { id, reason } => {
                dialogs::show_recovery_dialog(&self.window, Arc::clone(&self.state), id, reason);
            }
            UiEvent::RefreshInstances => {
                let (loc, name) = {
                    let st = self.state.lock();
                    (st.locale(), st.active_instance().display_name.clone())
                };
                self.win_ver_lbl
                    .set_text(&format!("v{} · {name}", qp_core::APP_VERSION));
                self.window
                    .set_title(Some(&format!("{} — {name}", tr(loc, "app.name"))));
                self.sync_fullscreen_stretch();
            }
            UiEvent::RelaunchApp {
                instance_id,
                auto_start,
            } => {
                self.pending_relaunch
                    .replace(Some((instance_id, auto_start)));
                self.begin_async_shutdown();
            }
            UiEvent::QuitRequested => {
                self.begin_async_shutdown();
            }
            UiEvent::ShutdownComplete => {
                self.shutdown_spinner.stop();
                self.finish_shutdown_or_relaunch();
            }
        }
    }

    fn sync_viewport_and_live_pills(&self) {
        let (
            handle,
            mailbox,
            metrics,
            gfx_ready,
            recording,
            sl,
            ed,
            pl,
            hw_gl,
            rec_fps,
            esc_fs,
            show_fps,
            rec_elapsed,
            macro_txt,
            sync_active,
        ) = {
            let st = self.state.lock();
            let inst = st.active_instance();
            let run = st.running.get(&st.active_instance_id);
            let h = run.and_then(|r| r.input_handle.clone());
            let rec_el = run.and_then(|r| r.recording.as_ref().map(|rh| rh.started_at.elapsed()));
            let m_txt = h.as_ref().and_then(|ih| {
                if !ih.is_macro_active() {
                    None
                } else if ih.is_macro_recording() {
                    Some(tr(st.locale(), "macro.recording_progress").to_string())
                } else {
                    let ms = ih.macro_status();
                    if ms.state != qp_input::macro_engine::PlaybackState::Idle {
                        Some(ms.macro_name.unwrap_or_else(|| "Macro".to_string()))
                    } else {
                        None
                    }
                }
            });
            let s_act = h.as_ref().is_some_and(|ih| ih.is_sync_leader());
            (
                h,
                run.map(|r| r.frame_mailbox.clone()),
                run.and_then(|r| r.runner.display_metrics()),
                run.is_some_and(|r| r.graphics_ready_notified),
                run.is_some_and(|r| r.recording.is_some()),
                st.screen_locked,
                st.controls_editor_open,
                st.pointer_locked,
                inst.graphics.renderer_api.is_hardware(),
                inst.fps_cap.clamp(15, 60),
                st.global.escape_exits_fullscreen,
                inst.show_fps_overlay,
                rec_el,
                m_txt,
                s_act,
            )
        };
        self.cached_editor_open.set(ed);
        self.cached_escape_exits_fs.set(esc_fs);
        self.viewport.sync_cached_runtime_state(
            handle,
            mailbox,
            metrics,
            gfx_ready,
            recording,
            sl,
            ed,
            pl,
            hw_gl,
            rec_fps,
        );
        self.apply_live_pills(show_fps, rec_elapsed, macro_txt, sync_active);
    }

    fn apply_live_pills(
        &self,
        show_fps: bool,
        rec_elapsed: Option<Duration>,
        macro_txt: Option<String>,
        sync_active: bool,
    ) {
        self.viewport
            .set_fps_overlay(show_fps, self.viewport.current_fps());

        if let Some(el) = rec_elapsed {
            let secs = el.as_secs();
            let h = secs / 3600;
            let m = (secs % 3600) / 60;
            let s = secs % 60;
            self.rec_timer_lbl.set_text(&format!("{h:02}:{m:02}:{s:02}"));
            self.rec_pill.set_visible(true);
        } else {
            self.rec_pill.set_visible(false);
        }

        if let Some(txt) = macro_txt {
            self.macro_pill_lbl.set_text(&txt);
            self.macro_pill.set_visible(true);
        } else {
            self.macro_pill.set_visible(false);
        }

        self.sync_pill.set_visible(sync_active);
    }

    fn update_live_pills(&self) {
        let (show_fps, rec_elapsed, macro_txt, sync_active) = {
            let st = self.state.lock();
            let rec_el = st.recording_elapsed();
            let handle = st.active_input_handle();
            let m_txt = handle.as_ref().and_then(|h| {
                if !h.is_macro_active() {
                    None
                } else if h.is_macro_recording() {
                    Some(tr(st.locale(), "macro.recording_progress").to_string())
                } else {
                    let ms = h.macro_status();
                    if ms.state != qp_input::macro_engine::PlaybackState::Idle {
                        Some(ms.macro_name.unwrap_or_else(|| "Macro".to_string()))
                    } else {
                        None
                    }
                }
            });
            let s_act = handle.as_ref().is_some_and(|h| h.is_sync_leader());
            (st.active_instance().show_fps_overlay, rec_el, m_txt, s_act)
        };
        self.apply_live_pills(show_fps, rec_elapsed, macro_txt, sync_active);
    }

    fn update_sidebar_overflow(&self) {
        let h = self.sidebar.height();
        if h <= 0 || h == self.last_sidebar_h.get() {
            return;
        }
        self.last_sidebar_h.set(h);
        let total = self.dynamic_tool_buttons.len();
        let avail = (h - SIDEBAR_LOWER_RESERVE_PX).max(0);
        let (max_visible, overflowed) = if (total as i32) * TOOL_SLOT_HEIGHT_PX <= avail {
            (total, false)
        } else {
            let slots = ((avail - TOOL_SLOT_HEIGHT_PX).max(0) / TOOL_SLOT_HEIGHT_PX) as usize;
            (slots.min(total), true)
        };
        for (idx, (_tool, btn, _img)) in self.dynamic_tool_buttons.iter().enumerate() {
            btn.set_visible(idx < max_visible);
        }
        self.more_tool_btn.set_visible(overflowed);
    }

    fn rebuild_more_tool_popover(&self) {
        while let Some(child) = self.more_tool_strip.first_child() {
            self.more_tool_strip.remove(&child);
        }
        let locale = self.state.lock().locale();
        for (tool, orig_btn, _) in &self.dynamic_tool_buttons {
            if orig_btn.is_visible() {
                continue;
            }
            let (icon_name, tooltip_key) = tool_meta(*tool);
            let b = make_sidebar_btn(icon_name, tr(locale, tooltip_key));
            let orig = orig_btn.clone();
            let pop = self.more_tool_pop.clone();
            b.connect_clicked(move |_| {
                pop.popdown();
                orig.emit_clicked();
            });
            self.more_tool_strip.append(&b);
        }
    }

    fn rebuild_tabs(&self) {
        while let Some(child) = self.tab_strip.first_child() {
            self.tab_strip.remove(&child);
        }
        while let Some(child) = self.tab_overflow_list.first_child() {
            self.tab_overflow_list.remove(&child);
        }

        let (locale, tabs, active_pkg) = {
            let st = self.state.lock();
            (st.locale(), st.active_app_tabs.clone(), st.active_tab_pkg.clone())
        };

        // Pinned Home tab.
        let home_tab = Button::new();
        home_tab.add_css_class("qp-tab");
        if active_pkg.is_none() {
            home_tab.add_css_class("qp-tab-active");
        }
        let home_inner = GtkBox::new(Orientation::Horizontal, 6);
        home_inner.append(&icon_image("tab-home", 16));
        home_inner.append(&Label::new(Some(tr(locale, "shell.tab_home"))));
        home_tab.set_child(Some(&home_inner));
        {
            let pw = self.clone();
            home_tab.connect_clicked(move |_| {
                let (running, id) = {
                    let mut st = pw.state.lock();
                    st.active_tab_pkg = None;
                    (st.active_instance_running(), st.active_instance_id.clone())
                };
                pw.center_stack.set_visible_child_name("guest");
                pw.rebuild_tabs();
                if running {
                    pw.state.lock().nav_home();
                } else {
                    AppStateInner::start_instance_async(Arc::clone(&pw.state), id);
                }
            });
        }
        self.tab_strip.append(&home_tab);

        let max_inline = 4usize;
        let has_overflow = tabs.len() > max_inline;
        self.tab_overflow_btn.set_visible(has_overflow);

        for (i, app) in tabs.iter().enumerate() {
            let is_active = active_pkg.as_deref() == Some(app.package_id.as_str());
            if i < max_inline {
                let tab = self.make_app_tab(app, is_active);
                self.tab_strip.append(&tab);
            } else {
                let row = Button::new();
                row.add_css_class(if is_active {
                    "qp-btn-primary"
                } else {
                    "qp-btn-ghost"
                });
                let row_inner = GtkBox::new(Orientation::Horizontal, 6);
                row_inner.append(&load_app_icon_widget(app, 16));
                let row_lbl = Label::new(Some(&app.label));
                row_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                row_lbl.set_halign(Align::Start);
                row_lbl.set_hexpand(true);
                row_inner.append(&row_lbl);
                row.set_child(Some(&row_inner));
                let pw = self.clone();
                let pkg = app.package_id.clone();
                let act = app.launch_activity.clone();
                let pop = self.tab_overflow_pop.clone();
                row.connect_clicked(move |_| {
                    pop.popdown();
                    let run_launch = {
                        let mut st = pw.state.lock();
                        st.active_tab_pkg = Some(pkg.clone());
                        st.load_scheme_for_package(&pkg);
                        st.active_instance_running()
                    };
                    if run_launch {
                        AppStateInner::launch_app_async(
                            Arc::clone(&pw.state),
                            pkg.clone(),
                            act.clone(),
                        );
                    }
                    pw.center_stack.set_visible_child_name("guest");
                    pw.rebuild_tabs();
                });
                self.tab_overflow_list.append(&row);
            }
        }
    }

    fn make_app_tab(&self, app: &AppEntry, active: bool) -> GtkBox {
        let wrap = GtkBox::new(Orientation::Horizontal, 4);
        wrap.add_css_class("qp-tab");
        if active {
            wrap.add_css_class("qp-tab-active");
        }
        let open_btn = Button::new();
        open_btn.add_css_class("qp-btn-ghost");
        let inner = GtkBox::new(Orientation::Horizontal, 6);
        let icon = load_app_icon_widget(app, 18);
        let lbl = Label::new(Some(&app.label));
        lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        lbl.set_max_width_chars(16);
        inner.append(&icon);
        inner.append(&lbl);
        open_btn.set_child(Some(&inner));
        {
            let pw = self.clone();
            let pkg = app.package_id.clone();
            let act = app.launch_activity.clone();
            open_btn.connect_clicked(move |_| {
                let run_launch = {
                    let mut st = pw.state.lock();
                    st.active_tab_pkg = Some(pkg.clone());
                    st.load_scheme_for_package(&pkg);
                    st.active_instance_running()
                };
                if run_launch {
                    AppStateInner::launch_app_async(
                        Arc::clone(&pw.state),
                        pkg.clone(),
                        act.clone(),
                    );
                }
                pw.center_stack.set_visible_child_name("guest");
                pw.rebuild_tabs();
            });
        }
        let close_btn = Button::new();
        close_btn.add_css_class("qp-tab-close");
        close_btn.set_child(Some(&icon_image("win-close", 12)));
        {
            let pw = self.clone();
            let pkg = app.package_id.clone();
            close_btn.connect_clicked(move |_| {
                let mut launch_next: Option<(String, Option<String>)> = None;
                let mut st = pw.state.lock();
                st.recently_closed_pkg = Some((pkg.clone(), Instant::now()));
                st.active_app_tabs.retain(|t| t.package_id != pkg);
                st.stop_app_async(pkg.clone());
                if st.active_tab_pkg.as_deref() == Some(pkg.as_str()) {
                    if let Some(next_tab) = st.active_app_tabs.last().cloned() {
                        st.active_tab_pkg = Some(next_tab.package_id.clone());
                        st.load_scheme_for_package(&next_tab.package_id);
                        if st.active_instance_running() {
                            launch_next = Some((next_tab.package_id, next_tab.launch_activity));
                        }
                    } else {
                        st.active_tab_pkg = None;
                        let running = st.active_instance_running();
                        if running {
                            st.nav_home();
                        }
                        st.load_scheme_for_package("com.android.launcher3");
                    }
                    drop(st);
                    if let Some((npkg, nact)) = launch_next {
                        AppStateInner::launch_app_async(Arc::clone(&pw.state), npkg, nact);
                    }
                    pw.center_stack.set_visible_child_name("guest");
                } else {
                    drop(st);
                }
                pw.rebuild_tabs();
            });
        }
        wrap.append(&open_btn);
        wrap.append(&close_btn);
        wrap
    }

    fn rebuild_home_grid(&self) {
        while let Some(child) = self.home_flow.first_child() {
            self.home_flow.remove(&child);
        }
        let (apps, uninstall_mode, running, locale) = {
            let st = self.state.lock();
            let list = st
                .apps_by_instance
                .get(&st.active_instance_id)
                .cloned()
                .unwrap_or_default();
            (list, st.uninstall_mode, st.active_instance_running(), st.locale())
        };
        self.start_vm_btn.set_visible(!running);
        self.empty_start_btn.set_visible(!running);
        self.uninstall_btn.set_tooltip_text(Some(tr(locale, "home.uninstall_apps")));
        self.home_empty.set_visible(apps.is_empty());

        for app in apps {
            let ov = Overlay::new();
            let tile = Button::new();
            tile.add_css_class("qp-app-tile");
            tile.set_size_request(106, 118);

            let col = GtkBox::new(Orientation::Vertical, 6);
            col.set_halign(Align::Center);
            col.set_valign(Align::Center);
            let icon = load_app_icon_widget(&app, 68);
            let lbl = Label::new(Some(&app.label));
            lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            lbl.set_max_width_chars(12);
            lbl.set_justify(gtk4::Justification::Center);
            col.append(&icon);
            col.append(&lbl);

            match app.install_state {
                AppInstallState::Installing(frac) => {
                    let pb = gtk4::ProgressBar::new();
                    pb.set_size_request(76, 8);
                    pb.set_fraction(frac.clamp(0.0, 1.0) as f64);
                    col.append(&pb);
                }
                AppInstallState::Launching => {
                    let sp = gtk4::Spinner::new();
                    sp.start();
                    col.append(&sp);
                }
                AppInstallState::Error(_) => {
                    col.append(&icon_image("error", 16));
                }
                AppInstallState::Installed => {}
            }

            tile.set_child(Some(&col));
            {
                let pw = self.clone();
                let entry = app.clone();
                tile.connect_clicked(move |_| {
                    {
                        let mut st = pw.state.lock();
                        if !st.active_app_tabs.iter().any(|t| t.package_id == entry.package_id) {
                            st.active_app_tabs.push(entry.clone());
                        }
                        st.active_tab_pkg = Some(entry.package_id.clone());
                    }
                    AppStateInner::launch_app_async(
                        Arc::clone(&pw.state),
                        entry.package_id.clone(),
                        entry.launch_activity.clone(),
                    );
                    pw.center_stack.set_visible_child_name("guest");
                    pw.rebuild_tabs();
                });
            }
            ov.set_child(Some(&tile));

            if uninstall_mode && !app.is_system {
                let del_badge = Button::new();
                del_badge.add_css_class("qp-badge-counter");
                del_badge.set_child(Some(&icon_image("win-close", 10)));
                del_badge.set_halign(Align::End);
                del_badge.set_valign(Align::Start);
                let pw_u = self.clone();
                let entry_u = app.clone();
                del_badge.connect_clicked(move |_| {
                    dialogs::show_confirm_uninstall_dialog(
                        &pw_u.window,
                        Arc::clone(&pw_u.state),
                        entry_u.clone(),
                    );
                });
                ov.add_overlay(&del_badge);
            }

            self.home_flow.insert(&ov, -1);
        }
    }

    fn refresh_notifications(&self) {
        let unread = self
            .state
            .lock()
            .notifications
            .iter()
            .filter(|n| !n.read)
            .count();
        self.notif_badge.set_visible(unread > 0);
        self.notif_badge.set_text(&unread.to_string());
        let pw = self.clone();
        dialogs::populate_notifications_drawer(
            &self.notif_root,
            &self.notif_pop,
            &self.state,
            move || pw.refresh_notifications(),
        );
    }

    fn refresh_sidebar_states(&self) {
        let (fs, lock, ov_vis, ctrl_en, rec, loc) = {
            let st = self.state.lock();
            (
                st.fullscreen,
                st.pointer_locked,
                st.overlay_visible,
                st.controls_enabled,
                st.is_recording(),
                st.locale(),
            )
        };
        for (tool, btn, img) in &self.dynamic_tool_buttons {
            btn.remove_css_class("qp-tool-btn-active");
            btn.remove_css_class("qp-tool-btn-recording");
            match tool {
                DynamicTool::Fullscreen => {
                    set_button_icon(img, if fs { "fullscreen-exit" } else { "fullscreen" });
                    if fs {
                        btn.add_css_class("qp-tool-btn-active");
                    }
                }
                DynamicTool::LockCursor => {
                    if lock {
                        btn.add_css_class("qp-tool-btn-active");
                        btn.set_tooltip_text(Some(tr(loc, "tool.unlock_cursor")));
                    } else {
                        btn.set_tooltip_text(Some(tr(loc, "tool.lock_cursor")));
                    }
                }
                DynamicTool::Overlay => {
                    let icon = if ov_vis { "overlay" } else { "overlay-off" };
                    set_button_icon(img, icon);
                    set_button_icon(&self.ov_eye_img, icon);
                }
                DynamicTool::ControlsSwitch => {
                    set_button_icon(
                        img,
                        if ctrl_en {
                            "controls-switch"
                        } else {
                            "controls-switch-off"
                        },
                    );
                }
                DynamicTool::Record => {
                    if rec {
                        btn.add_css_class("qp-tool-btn-recording");
                        btn.set_tooltip_text(Some(tr(loc, "tool.record_stop")));
                    } else {
                        btn.set_tooltip_text(Some(tr(loc, "tool.record")));
                    }
                }
                _ => {}
            }
        }
    }

    fn refresh_macro_bookmarks(&self) {
        while let Some(child) = self.macro_bm_box.first_child() {
            self.macro_bm_box.remove(&child);
        }
        let (scripts, locale) = {
            let st = self.state.lock();
            let pinned: Vec<_> = st
                .macro_library
                .scripts()
                .iter()
                .filter(|m| m.bookmarked)
                .take(5)
                .cloned()
                .collect();
            (pinned, st.locale())
        };
        if scripts.is_empty() {
            let empty = Label::new(Some(tr(locale, "popover.macro_no_bookmarks")));
            empty.add_css_class("qp-muted");
            self.macro_bm_box.append(&empty);
            return;
        }
        for script in scripts {
            let b = Button::with_label(&script.name);
            b.add_css_class("qp-btn-ghost");
            let st = Arc::clone(&self.state);
            b.connect_clicked(move |_| {
                let st_lock = st.lock();
                if let Some(h) = st_lock.active_input_handle() {
                    let lib = st_lock.macro_library.map_by_lowercase_name();
                    if let Err(err) = h.start_macro_playback(script.clone(), lib) {
                        st_lock.toast(err.to_string(), true);
                    }
                }
            });
            self.macro_bm_box.append(&b);
        }
    }

    fn refresh_controls_quick_popover(&self) {
        self.drain_ui_events();
        while let Some(child) = self.controls_quick_schemes.first_child() {
            self.controls_quick_schemes.remove(&child);
        }
        let (locale, package_id, schemes, active_id, ctrl_en) = {
            let st = self.state.lock();
            (
                st.locale(),
                st.active_scheme_file.package_id.clone(),
                st.active_scheme_file.schemes.clone(),
                st.active_scheme_file.active_scheme_id.clone(),
                st.controls_enabled,
            )
        };
        self.controls_quick_switch.set_active(ctrl_en);
        for s in schemes {
            let btn = Button::with_label(&s.name);
            btn.add_css_class(if s.id == active_id {
                "qp-btn-primary"
            } else {
                "qp-btn-ghost"
            });
            let st = Arc::clone(&self.state);
            let sid = s.id.clone();
            btn.connect_clicked(move |_| {
                let mut st = st.lock();
                let mut file = st.active_scheme_file.clone();
                file.active_scheme_id = sid.clone();
                if let Err(err) = st.save_active_scheme_file(file) {
                    st.toast(err, true);
                }
            });
            self.controls_quick_schemes.append(&btn);
        }

        let sep = Separator::new(Orientation::Horizontal);
        sep.set_margin_top(4);
        self.controls_quick_schemes.append(&sep);
        let preset_lbl = Label::new(Some(tr(locale, "popover.controls_presets")));
        preset_lbl.add_css_class("qp-muted");
        preset_lbl.set_halign(Align::Start);
        self.controls_quick_schemes.append(&preset_lbl);

        let catalog = qp_core::keymap::builtin_preset_catalog();
        let names: Vec<&str> = catalog
            .iter()
            .map(|(_, en, ru)| match locale {
                Locale::RuRu => *ru,
                Locale::EnUs => *en,
            })
            .collect();
        let preset_dd = DropDown::new(Some(StringList::new(&names)), gtk4::Expression::NONE);
        let default_idx = qp_core::keymap::default_preset_catalog_index(&package_id, &active_id);
        preset_dd.set_selected(default_idx as u32);
        preset_dd.set_hexpand(true);
        let apply_btn = Button::with_label(tr(locale, "editor.apply_preset"));
        apply_btn.add_css_class("qp-btn-secondary");
        let st_apply = Arc::clone(&self.state);
        let dd_ref = preset_dd.clone();
        let pw_ref = self.clone();
        apply_btn.connect_clicked(move |_| {
            let idx = dd_ref.selected() as usize;
            let Some((pkg, _, _)) = qp_core::keymap::builtin_preset_catalog().get(idx) else {
                return;
            };
            let res = st_apply.lock().apply_builtin_preset(pkg);
            match res {
                Ok(name) => {
                    let msg = st_apply
                        .lock()
                        .tr_fmt("popover.controls_preset_applied", &[("name", &name)]);
                    st_apply.lock().toast(msg, false);
                    pw_ref.refresh_controls_quick_popover();
                }
                Err(err) => st_apply.lock().toast(err, true),
            }
        });
        self.controls_quick_schemes.append(&preset_dd);
        self.controls_quick_schemes.append(&apply_btn);
    }

    fn push_toast(&self, msg: &str, is_error: bool) {
        let count = self.last_toast_count.get() + 1;
        self.last_toast_count.set(count);

        let toast = GtkBox::new(Orientation::Horizontal, 8);
        toast.add_css_class("qp-toast");
        if is_error {
            toast.add_css_class("qp-banner-error");
        }
        let lbl = Label::new(Some(msg));
        lbl.set_wrap(true);
        lbl.set_max_width_chars(38);
        let close = Button::new();
        close.add_css_class("qp-btn-ghost");
        close.set_child(Some(&icon_image("win-close", 12)));
        toast.append(&lbl);
        toast.append(&close);
        self.toast_stack.append(&toast);

        let stack_c = self.toast_stack.clone();
        let toast_c = toast.clone();
        close.connect_clicked(move |_| {
            if toast_c.parent().is_some() {
                stack_c.remove(&toast_c);
            }
        });

        let stack_t = self.toast_stack.clone();
        let toast_t = toast.clone();
        glib::timeout_add_local_once(Duration::from_millis(3500), move || {
            if toast_t.parent().is_some() {
                stack_t.remove(&toast_t);
            }
        });
    }

    fn apply_locale(&self, locale: Locale) {
        let name = self.state.lock().active_instance().display_name.clone();
        self.win_title_lbl.set_text(tr(locale, "app.name"));
        self.win_ver_lbl
            .set_text(&format!("v{} · {name}", qp_core::APP_VERSION));
        self.window
            .set_title(Some(&format!("{} — {name}", tr(locale, "app.name"))));
        self.home_heading_lbl
            .set_text(tr(locale, "home.installed_apps"));
        self.empty_title_lbl
            .set_text(tr(locale, "home.empty_title"));
        self.empty_hint_lbl
            .set_text(tr(locale, "home.empty_hint"));
        self.empty_start_btn.set_label(tr(locale, "common.start"));
        self.install_btn.set_label(tr(locale, "home.install_package"));
        self.uninstall_btn.set_label(tr(locale, "home.uninstall_apps"));
        self.start_vm_btn.set_label(tr(locale, "common.start"));
        self.viewport.update_locale(locale);
        self.shutdown_lbl.set_text(tr(locale, "shutdown.stopping"));
        self.rebuild_tabs();
        self.rebuild_home_grid();
        self.refresh_sidebar_states();
    }
    fn finish_shutdown_or_relaunch(&self) {
        if let Some((inst_id, auto_start)) = self.pending_relaunch.borrow_mut().take() {
            spawn_relaunch_process(&inst_id, auto_start);
        }
        self.force_close.set(true);
        self.window.close();
        if let Some(app) = self.window.application() {
            app.quit();
        }
    }
}

fn spawn_relaunch_process(instance_id: &InstanceId, auto_start: bool) {
    let Ok(exe) = crate::assets::launcher_executable() else {
        tracing::error!("failed to locate current executable for relaunch");
        return;
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.args([
        "--instance",
        instance_id.as_str(),
        if auto_start { "--start" } else { "--no-start" },
    ]);
    if let Err(err) = cmd.spawn() {
        tracing::error!(?err, exe = %exe.display(), "failed to spawn relaunched QemuPlay process");
    }
}

fn make_sidebar_btn(icon_name: &str, tooltip: &str) -> Button {
    let btn = Button::new();
    btn.add_css_class("qp-tool-btn");
    btn.set_child(Some(&icon_image(icon_name, 20)));
    btn.set_tooltip_text(Some(tooltip));
    btn
}

fn make_menu_row(icon_name: &str, label: &str) -> Button {
    let btn = Button::new();
    btn.add_css_class("qp-btn-ghost");
    let row = GtkBox::new(Orientation::Horizontal, 10);
    row.append(&icon_image(icon_name, 16));
    let lbl = Label::new(Some(label));
    lbl.set_halign(Align::Start);
    lbl.set_hexpand(true);
    row.append(&lbl);
    btn.set_child(Some(&row));
    btn
}

fn load_app_icon_widget(app: &AppEntry, size_px: i32) -> Image {
    if let Some(ref p) = app.icon_path {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(tex) = Texture::from_bytes(&glib::Bytes::from_owned(bytes)) {
                let img = Image::from_paintable(Some(&tex));
                img.set_pixel_size(size_px);
                img.add_css_class("qp-tab-icon");
                return img;
            }
        }
    }
    icon_image("play", size_px)
}

fn tool_meta(tool: DynamicTool) -> (&'static str, &'static str) {
    match tool {
        DynamicTool::Fullscreen => ("fullscreen", "tool.fullscreen"),
        DynamicTool::Volume => ("volume", "tool.volume"),
        DynamicTool::LockCursor => ("lock-cursor", "tool.lock_cursor"),
        DynamicTool::Overlay => ("overlay", "tool.overlay"),
        DynamicTool::ControlsEditor => ("controls-editor", "tool.controls_editor"),
        DynamicTool::ControlsSwitch => ("controls-switch", "tool.controls_switch"),
        DynamicTool::Gamepad => ("gamepad", "tool.gamepad"),
        DynamicTool::Macro => ("macro", "tool.macro"),
        DynamicTool::Screenshot => ("screenshot", "tool.screenshot"),
        DynamicTool::Record => ("record", "tool.record"),
        DynamicTool::MediaFolder => ("media-folder", "tool.media_folder"),
        DynamicTool::MultiInstance => ("multi-instance", "tool.multi_instance"),
        DynamicTool::Location => ("location", "tool.location"),
        DynamicTool::Shake => ("shake", "tool.shake"),
        DynamicTool::Rotate => ("rotate", "tool.rotate"),
    }
}

fn detect_resize_edge(x: f64, y: f64, w: f64, h: f64) -> Option<SurfaceEdge> {
    let left = x <= RESIZE_BORDER_PX;
    let right = x >= w - RESIZE_BORDER_PX;
    let top = y <= RESIZE_BORDER_PX;
    let bottom = y >= h - RESIZE_BORDER_PX;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(SurfaceEdge::NorthWest),
        (_, true, true, _) => Some(SurfaceEdge::NorthEast),
        (true, _, _, true) => Some(SurfaceEdge::SouthWest),
        (_, true, _, true) => Some(SurfaceEdge::SouthEast),
        (true, _, _, _) => Some(SurfaceEdge::West),
        (_, true, _, _) => Some(SurfaceEdge::East),
        (_, _, true, _) => Some(SurfaceEdge::North),
        (_, _, _, true) => Some(SurfaceEdge::South),
        _ => None,
    }
}

fn build_shortcut_cache(
    shortcuts: &ShortcutConfig,
) -> Vec<(gdk4::ModifierType, String, ShortcutAction)> {
    let mut compiled = Vec::with_capacity(ShortcutAction::ALL.len());
    for action in ShortcutAction::ALL {
        let bound = shortcuts.effective_binding(action);
        if bound.is_empty() {
            continue;
        }
        let norm = ShortcutConfig::normalize_combo(bound);
        let mut mods = gdk4::ModifierType::empty();
        let mut key_tok: Option<String> = None;
        for part in norm.split('+') {
            let t = part.trim();
            if t.is_empty() {
                continue;
            }
            match t.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => mods |= gdk4::ModifierType::CONTROL_MASK,
                "alt" => mods |= gdk4::ModifierType::ALT_MASK,
                "shift" => mods |= gdk4::ModifierType::SHIFT_MASK,
                "super" | "meta" | "win" => mods |= gdk4::ModifierType::SUPER_MASK,
                other => key_tok = Some(other.to_string()),
            }
        }
        if let Some(k) = key_tok {
            compiled.push((mods, k, action));
        }
    }
    compiled
}

fn is_launcher_package(pkg: &str) -> bool {
    matches!(
        pkg,
        "com.android.launcher3"
            | "com.google.android.apps.nexuslauncher"
            | "com.android.launcher"
            | "org.blissos.launcher"
            | "com.teslacoilsw.launcher"
            | "ch.deletescape.lawnchair.plah"
            | "com.microsoft.launcher"
    )
}

fn is_transient_system_package(pkg: &str) -> bool {
    matches!(
        pkg,
        "android"
            | "com.android.systemui"
            | "com.android.permissioncontroller"
            | "com.google.android.permissioncontroller"
            | "com.android.packageinstaller"
            | "com.google.android.packageinstaller"
            | "com.android.inputmethod.latin"
            | "com.google.android.inputmethod.latin"
    )
}

fn known_display_label(pkg: &str) -> Option<&'static str> {
    match pkg {
        "com.axlebolt.standoff2" => Some("Standoff 2"),
        "com.fingersoft.hcr2" => Some("Hill Climb Racing 2"),
        "com.supercell.brawlstars" => Some("Brawl Stars"),
        "com.kiloo.subwaysurf" => Some("Subway Surfers"),
        "com.android.vending" => Some("Play Store"),
        "com.android.settings" => Some("Settings"),
        "com.android.chrome" => Some("Chrome"),
        "org.chromium.webview_shell" => Some("Browser"),
        "com.agateau.tinywheels.android" => Some("Pixel Wheels"),
        _ => None,
    }
}

fn title_case_package_fallback(pkg: &str) -> String {
    let raw = pkg.rsplit('.').next().unwrap_or(pkg).replace('_', " ");
    let mut out = String::new();
    for (idx, word) in raw.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            for ch in first.to_uppercase() {
                out.push(ch);
            }
            out.push_str(chars.as_str());
        }
    }
    if out.is_empty() {
        pkg.to_string()
    } else {
        out
    }
}

fn resolve_display_label(
    pkg: &str,
    guest_label: Option<&str>,
    known_app_label: Option<&str>,
    existing_tab_label: Option<&str>,
) -> String {
    let raw_fallback = pkg.rsplit('.').next().unwrap_or(pkg);
    if let Some(lbl) = guest_label.map(str::trim).filter(|s| !s.is_empty()) {
        return lbl.to_string();
    }
    if let Some(lbl) = known_app_label
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(raw_fallback))
    {
        return lbl.to_string();
    }
    if let Some(lbl) = existing_tab_label
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(raw_fallback))
    {
        return lbl.to_string();
    }
    if let Some(curated) = known_display_label(pkg) {
        return curated.to_string();
    }
    if let Some(lbl) = known_app_label.map(str::trim).filter(|s| !s.is_empty()) {
        return lbl.to_string();
    }
    if let Some(lbl) = existing_tab_label.map(str::trim).filter(|s| !s.is_empty()) {
        return lbl.to_string();
    }
    title_case_package_fallback(pkg)
}

fn should_ignore_foreground_for_closed(
    recently_closed: &mut Option<(String, Instant)>,
    incoming_pkg: &str,
    now: Instant,
) -> bool {
    let Some((closed_pkg, closed_at)) = recently_closed.as_ref() else {
        return false;
    };
    if closed_pkg == incoming_pkg {
        if now.saturating_duration_since(*closed_at) < Duration::from_millis(1500) {
            return true;
        }
        *recently_closed = None;
        return false;
    }
    // Guest moved foreground to another package (e.g. launcher or another tab),
    // so the closed app is gone and any subsequent focus for it is a fresh launch.
    *recently_closed = None;
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recently_closed_suppression_clears_on_launcher_or_expiry() {
        let t0 = Instant::now();
        let mut closed = Some(("com.axlebolt.standoff2".to_string(), t0));

        // Immediate duplicate within 1500 ms is suppressed.
        assert!(should_ignore_foreground_for_closed(
            &mut closed,
            "com.axlebolt.standoff2",
            t0 + Duration::from_millis(100),
        ));
        assert!(closed.is_some());

        // Returning to launcher clears suppression so reopening 200 ms later works immediately.
        assert!(!should_ignore_foreground_for_closed(
            &mut closed,
            "com.android.launcher3",
            t0 + Duration::from_millis(150),
        ));
        assert!(closed.is_none());
        assert!(!should_ignore_foreground_for_closed(
            &mut closed,
            "com.axlebolt.standoff2",
            t0 + Duration::from_millis(200),
        ));

        // Without an intermediate switch, expiry at >= 1500 ms clears suppression.
        let mut closed2 = Some(("com.axlebolt.standoff2".to_string(), t0));
        assert!(!should_ignore_foreground_for_closed(
            &mut closed2,
            "com.axlebolt.standoff2",
            t0 + Duration::from_millis(1500),
        ));
        assert!(closed2.is_none());
    }

    #[test]
    fn launcher_and_transient_filters_work() {
        assert!(is_launcher_package("com.android.launcher3"));
        assert!(!is_launcher_package("com.axlebolt.standoff2"));
        assert!(is_transient_system_package("com.android.systemui"));
        assert!(is_transient_system_package("com.google.android.permissioncontroller"));
        assert!(!is_transient_system_package("com.fingersoft.hcr2"));
    }

    #[test]
    fn resolve_display_label_prefers_real_names_over_package_segment() {
        assert_eq!(
            resolve_display_label(
                "com.fingersoft.hcr2",
                Some("Hill Climb Racing 2"),
                Some("hcr2"),
                None,
            ),
            "Hill Climb Racing 2"
        );
        assert_eq!(
            resolve_display_label("com.axlebolt.standoff2", None, Some("standoff2"), None),
            "Standoff 2"
        );
        assert_eq!(
            resolve_display_label("com.android.vending", None, None, None),
            "Play Store"
        );
        assert_eq!(
            resolve_display_label("com.example.my_game", None, Some("my game"), None),
            "my game"
        );
        assert_eq!(
            resolve_display_label("com.example.my_game", None, None, None),
            "My Game"
        );
    }

    #[test]
    fn compute_window_size_matches_guest_aspect_without_letterbox() {
        assert_eq!(
            compute_window_size_for_guest(1600, 900, GuestOrientation::Deg0, true),
            (1342, 762)
        );
        assert_eq!(
            compute_window_size_for_guest(2560, 1440, GuestOrientation::Deg0, true),
            (1342, 762)
        );
        assert_eq!(
            compute_window_size_for_guest(1600, 900, GuestOrientation::Deg0, false),
            (1282, 762)
        );
        let (pw, ph) = compute_window_size_for_guest(1600, 900, GuestOrientation::Deg90, true);
        assert_eq!(ph, 802);
        assert_eq!(pw, 428 + 62);
        assert_eq!(
            compute_window_size_for_guest(900, 1600, GuestOrientation::Deg0, true),
            (428 + 62, 802)
        );
        // Already-swapped portrait dimensions must not double-swap back to landscape.
        assert_eq!(
            compute_window_size_for_guest(900, 1600, GuestOrientation::Deg90, true),
            (428 + 62, 802)
        );
    }
}
