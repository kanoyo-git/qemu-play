//! Live docked Controls Editor overlay (320 px panel, 3x5 15-widget palette, interactive
//! drag/resize/key-capture canvas, 352 px Advanced Inspector popover, inline Script Editor drawer,
//! scheme CRUD/import/export) and 280 px companion Controls Guide drawer.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use cairo::Context;
use gio::prelude::*;
use gtk4::glib;
use gtk4::glib::translate::IntoGlib;
use gtk4::prelude::*;
use gtk4::{
    Align, Box as GtkBox, Button, CheckButton, DrawingArea, DropDown, Entry, EventControllerKey,
    EventControllerLegacy, EventControllerMotion, Expander, FileDialog, FileFilter, GestureClick,
    GestureDrag, Grid, Label, Orientation, Popover, ScrolledWindow, Separator, SpinButton, Stack,
    StringList, Switch, TextView, ToggleButton, Widget,
};
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::keymap::{
    builtin_preset_catalog, default_profile_fallback, find_duplicate_keys, load_builtin_profile,
    validate_scheme, validate_script_lines, ControlItem, ControlKind, ControlScheme,
    ControlSchemeFile, DirectionKeys, ExclusiveConfig, FreeLookInputMode, GamepadBindingMode,
    MobaCancelConfig, MobaCastMode, OverlayConfig, Point2D, RecenterConfig, SchemeOrigin,
    SubActionPoint, MAX_BOOKMARKED_SCHEMES,
};
use qp_core::models::LocalizedText;
use qp_input::qkey::gdk_event_to_canonical;
use qp_input::sink::ViewportGeometry;
use tracing::warn;
use uuid::Uuid;

use crate::assets::icon_image;
use crate::state::AppState;
use crate::viewport::{
    control_anchor, draw_dpad_compass, draw_pill, draw_pill_accent, draw_pill_capturing,
    draw_pill_compact, draw_reticle, short_token,
};

pub const EDITOR_PANEL_WIDTH_PX: i32 = 288;
const DRAG_THRESHOLD_PX: f64 = 4.0;

const CATEGORIES: [&str; 7] = [
    "movement", "combat", "camera", "items", "vehicle", "zoom", "general",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindSlot {
    Primary(usize),
    DpadUp(usize),
    DpadDown(usize),
    DpadLeft(usize),
    DpadRight(usize),
    AimFire(usize),
    AimFreeLook(usize),
    MobaCancel(usize),
}

impl BindSlot {
    fn index(self) -> usize {
        match self {
            Self::Primary(i)
            | Self::DpadUp(i)
            | Self::DpadDown(i)
            | Self::DpadLeft(i)
            | Self::DpadRight(i)
            | Self::AimFire(i)
            | Self::AimFreeLook(i)
            | Self::MobaCancel(i) => i,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    Anchor(usize),
    SwipeEnd(usize),
    Radius(usize),
    FireAnchor(usize),
    LookAnchor(usize),
    CancelAnchor(usize),
    HeroOrigin(usize),
}

#[derive(Clone)]
struct EditorModel {
    scheme_file: ControlSchemeFile,
    saved_json: String,
    selected_idx: Option<usize>,
    dragging: Option<DragTarget>,
    drag_moved: bool,
    was_already_selected_on_press: Option<BindSlot>,
    capture_slot: Option<BindSlot>,
    just_captured_mouse_btn: Option<u32>,
    script_edit_idx: Option<usize>,
    hover_norm: (f32, f32),
    inspector_tab_gamepad: bool,
}

impl EditorModel {
    fn active_scheme(&self) -> &ControlScheme {
        let id = &self.scheme_file.active_scheme_id;
        self.scheme_file
            .schemes
            .iter()
            .find(|s| s.id == *id)
            .or_else(|| self.scheme_file.schemes.first())
            .expect("editor scheme file must contain at least one scheme")
    }

    fn active_scheme_mut(&mut self) -> &mut ControlScheme {
        let id = self.scheme_file.active_scheme_id.clone();
        if self.scheme_file.schemes.is_empty() {
            self.scheme_file.schemes = qp_core::keymap::empty_passthrough_scheme_file(
                &self.scheme_file.package_id,
            )
            .schemes;
            self.scheme_file.active_scheme_id = self.scheme_file.schemes[0].id.clone();
        }
        if let Some(pos) = self.scheme_file.schemes.iter().position(|s| s.id == id) {
            &mut self.scheme_file.schemes[pos]
        } else {
            &mut self.scheme_file.schemes[0]
        }
    }

    fn is_dirty(&self) -> bool {
        serde_json::to_string(&self.scheme_file).unwrap_or_default() != self.saved_json
    }

    fn mark_saved(&mut self) {
        self.saved_json = serde_json::to_string(&self.scheme_file).unwrap_or_default();
    }
}

#[derive(Clone)]
pub struct ControlsEditor {
    pub canvas: DrawingArea,
    pub panel: GtkBox,
    model: Rc<RefCell<EditorModel>>,
    state: AppState,
    viewport_geom: Rc<dyn Fn() -> ViewportGeometry>,
    on_close: Rc<dyn Fn()>,
    palette_stack: Stack,
    scheme_btn_label: Label,
    scheme_popover: Popover,
    scheme_list_box: GtkBox,
    inspector_popover: Popover,
    inspector_body: GtkBox,
    inspector_title: Label,
    script_view: TextView,
    script_coords_label: Label,
    script_error_banner: GtkBox,
    script_error_label: Label,
    selection_bar: GtkBox,
    selection_label: Label,
    key_capture_btn: Button,
    opacity_scale: gtk4::Scale,
    opacity_readout: Label,
    syncing_opacity: Rc<Cell<bool>>,
    deferred_persist_source: Rc<RefCell<Option<glib::SourceId>>>,
    status_label: Label,
    dirty_dot: GtkBox,
    dup_keys: Rc<RefCell<HashSet<String>>>,
}

impl ControlsEditor {
    pub fn new(
        state: AppState,
        viewport_geom: impl Fn() -> ViewportGeometry + 'static,
        on_close: impl Fn() + 'static,
    ) -> Self {
        let (initial_file, locale, opacity) = {
            let st = state.lock();
            (
                st.active_scheme_file.clone(),
                st.locale(),
                st.overlay_opacity,
            )
        };
        let saved_json = serde_json::to_string(&initial_file).unwrap_or_default();
        let model = Rc::new(RefCell::new(EditorModel {
            scheme_file: initial_file,
            saved_json,
            selected_idx: None,
            dragging: None,
            drag_moved: false,
            was_already_selected_on_press: None,
            capture_slot: None,
            just_captured_mouse_btn: None,
            script_edit_idx: None,
            hover_norm: (50.0, 50.0),
            inspector_tab_gamepad: false,
        }));
        let dup_keys = Rc::new(RefCell::new(HashSet::new()));

        let viewport_geom: Rc<dyn Fn() -> ViewportGeometry> = Rc::new(viewport_geom);
        let on_close: Rc<dyn Fn()> = Rc::new(on_close);

        // Interactive canvas overlaying the live guest viewport.
        let canvas = DrawingArea::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);
        canvas.set_focusable(true);
        canvas.set_visible(false);

        // Right docked compact panel maximizing live game preview area.
        let panel = GtkBox::new(Orientation::Vertical, 0);
        panel.add_css_class("qp-editor-panel");
        panel.set_size_request(EDITOR_PANEL_WIDTH_PX, -1);
        panel.set_hexpand(false);
        panel.set_vexpand(true);
        panel.set_visible(false);

        // Header (40 px).
        let header = GtkBox::new(Orientation::Horizontal, 8);
        header.add_css_class("qp-dialog-header");
        let title_lbl = Label::new(Some(tr(locale, "keymap.editor_title")));
        title_lbl.add_css_class("qp-section-heading");
        title_lbl.set_hexpand(true);
        title_lbl.set_halign(Align::Start);
        title_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        title_lbl.set_width_chars(1);
        title_lbl.set_max_width_chars(20);
        let dirty_dot = GtkBox::new(Orientation::Horizontal, 0);
        dirty_dot.add_css_class("qp-badge-dot");
        dirty_dot.add_css_class("qp-badge-dot-accent");
        dirty_dot.set_valign(Align::Center);
        dirty_dot.set_visible(false);
        let close_btn = Button::new();
        close_btn.add_css_class("qp-win-btn");
        close_btn.set_child(Some(&icon_image("win-close", 16)));
        close_btn.set_tooltip_text(Some(tr(locale, "common.close")));
        header.append(&title_lbl);
        header.append(&dirty_dot);
        header.append(&close_btn);
        panel.append(&header);

        // Scheme selector + Import / Export / Open folder toolbar.
        let scheme_bar = GtkBox::new(Orientation::Horizontal, 4);
        scheme_bar.set_margin_start(10);
        scheme_bar.set_margin_end(10);
        scheme_bar.set_margin_top(8);
        scheme_bar.set_margin_bottom(6);

        let scheme_btn = Button::new();
        scheme_btn.add_css_class("qp-btn-secondary");
        scheme_btn.set_hexpand(true);
        let sb_inner = GtkBox::new(Orientation::Horizontal, 6);
        let scheme_btn_label = Label::new(Some(&model.borrow().active_scheme().name));
        scheme_btn_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        scheme_btn_label.set_width_chars(1);
        scheme_btn_label.set_max_width_chars(12);
        scheme_btn_label.set_hexpand(true);
        scheme_btn_label.set_halign(Align::Start);
        sb_inner.append(&scheme_btn_label);
        sb_inner.append(&icon_image("more", 14));
        scheme_btn.set_child(Some(&sb_inner));

        let scheme_popover = Popover::new();
        scheme_popover.add_css_class("qp-popover");
        scheme_popover.set_parent(&scheme_btn);
        let scheme_pop_box = GtkBox::new(Orientation::Vertical, 6);
        scheme_pop_box.set_size_request(250, -1);
        let scheme_list_box = GtkBox::new(Orientation::Vertical, 4);
        scheme_pop_box.append(&scheme_list_box);
        scheme_pop_box.append(&Separator::new(Orientation::Horizontal));
        let new_scheme_btn = Button::with_label(tr(locale, "keymap.new_scheme"));
        new_scheme_btn.add_css_class("qp-btn-primary");
        scheme_pop_box.append(&new_scheme_btn);
        scheme_popover.set_child(Some(&scheme_pop_box));

        let import_btn = Button::new();
        import_btn.add_css_class("qp-btn-ghost");
        import_btn.set_child(Some(&icon_image("upload", 16)));
        import_btn.set_tooltip_text(Some(tr(locale, "common.import")));

        let export_btn = Button::new();
        export_btn.add_css_class("qp-btn-ghost");
        export_btn.set_child(Some(&icon_image("download", 16)));
        export_btn.set_tooltip_text(Some(tr(locale, "common.export")));

        let open_dir_btn = Button::new();
        open_dir_btn.add_css_class("qp-btn-ghost");
        open_dir_btn.set_child(Some(&icon_image("folder", 16)));
        open_dir_btn.set_tooltip_text(Some(tr(locale, "common.open_folder")));

        scheme_bar.append(&scheme_btn);
        scheme_bar.append(&import_btn);
        scheme_bar.append(&export_btn);
        scheme_bar.append(&open_dir_btn);
        panel.append(&scheme_bar);

        // Quick selection action bar (key capture, inspector gear, delete).
        let selection_bar = GtkBox::new(Orientation::Horizontal, 6);
        selection_bar.set_margin_start(10);
        selection_bar.set_margin_end(10);
        selection_bar.set_margin_bottom(6);
        selection_bar.add_css_class("qp-card");
        selection_bar.set_visible(false);
        let selection_label = Label::new(None);
        selection_label.set_hexpand(true);
        selection_label.set_halign(Align::Start);
        selection_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        selection_label.set_width_chars(1);
        selection_label.set_max_width_chars(10);
        let key_capture_btn = Button::with_label("...");
        key_capture_btn.add_css_class("qp-btn-secondary");
        let inspect_btn = Button::new();
        inspect_btn.add_css_class("qp-btn-ghost");
        inspect_btn.set_child(Some(&icon_image("settings", 16)));
        inspect_btn.set_tooltip_text(Some(tr(locale, "keymap.prop_developer")));
        let del_sel_btn = Button::new();
        del_sel_btn.add_css_class("qp-btn-ghost");
        del_sel_btn.set_child(Some(&icon_image("trash", 16)));
        del_sel_btn.set_tooltip_text(Some(tr(locale, "common.delete")));
        selection_bar.append(&selection_label);
        selection_bar.append(&key_capture_btn);
        selection_bar.append(&inspect_btn);
        selection_bar.append(&del_sel_btn);
        panel.append(&selection_bar);

        // 352 px Advanced Inspector Popover anchored to selection bar gear button.
        let inspector_popover = Popover::new();
        inspector_popover.add_css_class("qp-popover");
        inspector_popover.set_parent(&inspect_btn);
        inspector_popover.set_position(gtk4::PositionType::Left);
        let insp_root = GtkBox::new(Orientation::Vertical, 8);
        insp_root.set_size_request(352, 420);
        let insp_hdr = GtkBox::new(Orientation::Horizontal, 8);
        let inspector_title = Label::new(None);
        inspector_title.add_css_class("qp-section-heading");
        inspector_title.set_hexpand(true);
        inspector_title.set_halign(Align::Start);
        let insp_close = Button::new();
        insp_close.add_css_class("qp-btn-ghost");
        insp_close.set_child(Some(&icon_image("win-close", 14)));
        insp_hdr.append(&inspector_title);
        insp_hdr.append(&insp_close);
        insp_root.append(&insp_hdr);
        let insp_scroll = ScrolledWindow::new();
        insp_scroll.set_vexpand(true);
        let inspector_body = GtkBox::new(Orientation::Vertical, 8);
        inspector_body.set_margin_end(4);
        insp_scroll.set_child(Some(&inspector_body));
        insp_root.append(&insp_scroll);
        inspector_popover.set_child(Some(&insp_root));

        // Stack swapping between 15-widget grouped palette and inline Script Editor drawer.
        let palette_stack = Stack::new();
        palette_stack.set_vexpand(true);

        let palette_scroll = ScrolledWindow::new();
        palette_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        palette_scroll.set_propagate_natural_width(false);
        palette_scroll.set_vexpand(true);
        let palette_body = GtkBox::new(Orientation::Vertical, 10);
        palette_body.set_margin_start(10);
        palette_body.set_margin_end(10);
        palette_body.set_margin_top(6);
        palette_body.set_margin_bottom(8);
        palette_scroll.set_child(Some(&palette_body));
        palette_stack.add_named(&palette_scroll, Some("palette"));

        // Script Editor drawer.
        let script_box = GtkBox::new(Orientation::Vertical, 8);
        script_box.set_margin_start(10);
        script_box.set_margin_end(10);
        script_box.set_margin_top(6);
        script_box.set_margin_bottom(8);
        let script_hdr = Label::new(Some(tr(locale, "keymap.script_editor_title")));
        script_hdr.add_css_class("qp-section-heading");
        script_hdr.set_halign(Align::Start);
        let script_coords_label = Label::new(Some(&tr_fmt(
            locale,
            "keymap.script_coords",
            &[("x", "50.00"), ("y", "50.00")],
        )));
        script_coords_label.add_css_class("qp-muted");
        script_coords_label.add_css_class("qp-tabular");
        script_coords_label.set_halign(Align::Start);
        let script_hint = Label::new(Some(tr(locale, "keymap.script_hint")));
        script_hint.add_css_class("qp-muted");
        script_hint.set_wrap(true);
        script_hint.set_width_chars(1);
        script_hint.set_max_width_chars(28);
        script_hint.set_halign(Align::Start);
        let script_error_banner = GtkBox::new(Orientation::Horizontal, 6);
        script_error_banner.add_css_class("qp-banner-error");
        script_error_banner.set_visible(false);
        let script_error_label = Label::new(None);
        script_error_label.set_wrap(true);
        script_error_label.set_width_chars(1);
        script_error_label.set_max_width_chars(28);
        script_error_label.set_halign(Align::Start);
        script_error_banner.append(&script_error_label);
        let script_scroll = ScrolledWindow::new();
        script_scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        script_scroll.set_propagate_natural_width(false);
        script_scroll.set_vexpand(true);
        let script_view = TextView::new();
        script_view.add_css_class("qp-input");
        script_view.set_monospace(true);
        script_scroll.set_child(Some(&script_view));
        let script_done_btn = Button::with_label(tr(locale, "common.done"));
        script_done_btn.add_css_class("qp-btn-primary");
        script_done_btn.set_halign(Align::End);
        script_done_btn.set_size_request(100, 30);
        script_box.append(&script_hdr);
        script_box.append(&script_coords_label);
        script_box.append(&script_hint);
        script_box.append(&script_error_banner);
        script_box.append(&script_scroll);
        script_box.append(&script_done_btn);
        palette_stack.add_named(&script_box, Some("script"));

        panel.append(&palette_stack);

        // Opacity strip.
        panel.append(&Separator::new(Orientation::Horizontal));
        let op_row = GtkBox::new(Orientation::Horizontal, 10);
        op_row.set_margin_start(14);
        op_row.set_margin_end(14);
        op_row.set_margin_top(10);
        op_row.set_margin_bottom(8);
        let eye_icon = icon_image("overlay", 18);
        let opacity_scale = gtk4::Scale::with_range(Orientation::Horizontal, 0.0, 1.0, 0.01);
        opacity_scale.set_value(opacity as f64);
        opacity_scale.set_hexpand(true);
        opacity_scale.set_draw_value(false);
        let opacity_readout = Label::new(Some(&format!("{:.0}%", opacity * 100.0)));
        opacity_readout.add_css_class("qp-tabular");
        opacity_readout.set_width_chars(4);
        op_row.append(&eye_icon);
        op_row.append(&opacity_scale);
        op_row.append(&opacity_readout);
        panel.append(&op_row);

        let status_label = Label::new(None);
        status_label.add_css_class("qp-muted");
        status_label.set_wrap(true);
        status_label.set_width_chars(1);
        status_label.set_max_width_chars(28);
        status_label.set_margin_start(10);
        status_label.set_margin_end(10);
        status_label.set_visible(false);
        panel.append(&status_label);

        // Footer bar: compact 2-row layout (Reset / Discard over full-width Save).
        let footer = GtkBox::new(Orientation::Vertical, 6);
        footer.add_css_class("qp-editor-footer");
        let footer_secondary = GtkBox::new(Orientation::Horizontal, 6);
        let reset_btn = Button::with_label(tr(locale, "common.reset"));
        reset_btn.add_css_class("qp-btn-danger-outline");
        reset_btn.set_hexpand(true);
        let discard_btn = Button::with_label(tr(locale, "common.discard"));
        discard_btn.add_css_class("qp-btn-secondary");
        discard_btn.set_hexpand(true);
        footer_secondary.append(&reset_btn);
        footer_secondary.append(&discard_btn);
        let save_btn = Button::with_label(tr(locale, "common.save"));
        save_btn.add_css_class("qp-btn-primary");
        save_btn.set_hexpand(true);
        footer.append(&footer_secondary);
        footer.append(&save_btn);
        panel.append(&footer);

        let editor = Self {
            canvas,
            panel,
            model,
            state,
            viewport_geom,
            on_close,
            palette_stack,
            scheme_btn_label,
            scheme_popover,
            scheme_list_box,
            inspector_popover,
            inspector_body,
            inspector_title,
            script_view,
            script_coords_label,
            script_error_banner,
            script_error_label,
            selection_bar,
            selection_label,
            key_capture_btn,
            opacity_scale,
            opacity_readout,
            syncing_opacity: Rc::new(Cell::new(false)),
            deferred_persist_source: Rc::new(RefCell::new(None)),
            status_label,
            dirty_dot,
            dup_keys,
        };

        editor.populate_palette(&palette_body, locale);
        editor.recompute_duplicates();
        editor.wire_canvas_events();
        editor.wire_panel_events(
            &close_btn,
            &scheme_btn,
            &new_scheme_btn,
            &import_btn,
            &export_btn,
            &open_dir_btn,
            &inspect_btn,
            &insp_close,
            &del_sel_btn,
            &script_done_btn,
            &reset_btn,
            &discard_btn,
            &save_btn,
        );
        editor
    }

    pub fn sync_opacity(&self, opacity: f32) {
        self.opacity_readout
            .set_text(&format!("{:.0}%", opacity * 100.0));
        if (self.opacity_scale.value() - opacity as f64).abs() > 1e-4 {
            self.syncing_opacity.set(true);
            self.opacity_scale.set_value(opacity as f64);
            self.syncing_opacity.set(false);
        }
    }

    pub fn sync_external_scheme(&self, file: &ControlSchemeFile) {
        if !self.panel.is_visible() {
            return;
        }
        let updated = {
            let mut m = self.model.borrow_mut();
            if !m.is_dirty() && m.scheme_file.package_id != file.package_id {
                m.scheme_file = file.clone();
                m.mark_saved();
                m.selected_idx = None;
                m.dragging = None;
                m.capture_slot = None;
                true
            } else {
                false
            }
        };
        if updated {
            self.refresh_ui();
        }
    }

    pub fn open(&self) {
        let (file, opacity) = {
            let mut st = self.state.lock();
            st.set_controls_editor_open(true);
            (st.active_scheme_file.clone(), st.overlay_opacity)
        };
        {
            let mut m = self.model.borrow_mut();
            m.scheme_file = file;
            m.mark_saved();
            m.selected_idx = None;
            m.dragging = None;
            m.drag_moved = false;
            m.was_already_selected_on_press = None;
            m.script_edit_idx = None;
            m.capture_slot = None;
            m.just_captured_mouse_btn = None;
        }
        self.sync_opacity(opacity);
        self.palette_stack.set_visible_child_name("palette");
        self.status_label.set_visible(false);
        self.canvas.set_visible(true);
        self.panel.set_visible(true);
        self.refresh_ui();
    }

    pub fn close_force(&self) {
        if let Some(prev) = self.deferred_persist_source.borrow_mut().take() {
            prev.remove();
        }
        {
            let mut m = self.model.borrow_mut();
            m.capture_slot = None;
            m.dragging = None;
            m.drag_moved = false;
            m.was_already_selected_on_press = None;
            m.just_captured_mouse_btn = None;
        }
        self.inspector_popover.popdown();
        self.scheme_popover.popdown();
        self.canvas.set_visible(false);
        self.panel.set_visible(false);
        let mut st = self.state.lock();
        st.flush_deferred_persist();
        st.set_controls_editor_open(false);
        drop(st);
        (self.on_close)();
    }

    pub fn try_close(&self) {
        let dirty = self.model.borrow().is_dirty();
        if !dirty {
            self.close_force();
            return;
        }
        let locale = self.state.lock().locale();
        let dialog = Popover::new();
        dialog.add_css_class("qp-popover");
        dialog.set_parent(&self.panel);
        let body = GtkBox::new(Orientation::Vertical, 10);
        let lbl = Label::new(Some(tr(locale, "keymap.unsaved_warn")));
        lbl.set_wrap(true);
        lbl.set_max_width_chars(32);
        let btns = GtkBox::new(Orientation::Horizontal, 6);
        let stay = Button::with_label(tr(locale, "common.stay"));
        stay.add_css_class("qp-btn-secondary");
        let discard = Button::with_label(tr(locale, "common.discard"));
        discard.add_css_class("qp-btn-danger");
        let save = Button::with_label(tr(locale, "common.save"));
        save.add_css_class("qp-btn-primary");
        btns.append(&stay);
        btns.append(&discard);
        btns.append(&save);
        body.append(&lbl);
        body.append(&btns);
        dialog.set_child(Some(&body));

        {
            let d = dialog.clone();
            stay.connect_clicked(move |_| d.popdown());
        }
        {
            let d = dialog.clone();
            let ed = self.clone();
            discard.connect_clicked(move |_| {
                d.popdown();
                ed.close_force();
            });
        }
        {
            let d = dialog.clone();
            let ed = self.clone();
            save.connect_clicked(move |_| {
                d.popdown();
                if ed.save_draft() {
                    ed.close_force();
                }
            });
        }
        dialog.popup();
    }

    pub fn is_open(&self) -> bool {
        self.panel.is_visible()
    }

    fn populate_palette(&self, container: &GtkBox, locale: Locale) {
        type PaletteGroup<'a> = (&'a str, &'a [(&'a str, &'a str, &'a str)]);
        // 3 + 6 + 6 = 15 items so every 3-column row stays balanced with zero orphan tiles.
        let groups: [PaletteGroup<'_>; 3] = [
            (
                "keymap.group_core",
                &[
                    ("tap", "keymap.widget.tap", "plus"),
                    ("repeated_tap", "keymap.widget.repeated_tap", "reset"),
                    ("swipe", "keymap.widget.swipe", "nav-back"),
                ],
            ),
            (
                "keymap.group_movement",
                &[
                    ("dpad", "keymap.widget.dpad", "controls-editor"),
                    ("aim_pan_shoot", "keymap.widget.aim_pan_shoot", "lock-cursor"),
                    ("free_look", "keymap.widget.free_look", "overlay"),
                    ("tilt", "keymap.widget.tilt", "rotate"),
                    ("moba_dpad", "keymap.widget.moba_dpad", "controls-switch"),
                    ("moba_skill_pad", "keymap.widget.moba_skill_pad", "play"),
                ],
            ),
            (
                "keymap.group_advanced",
                &[
                    ("scroll", "keymap.widget.scroll", "more"),
                    ("zoom", "keymap.widget.zoom", "search"),
                    ("rotate", "keymap.widget.rotate", "rotate"),
                    ("edge_scroll", "keymap.widget.edge_scroll", "fullscreen"),
                    ("script", "keymap.widget.script", "edit"),
                    ("gamepad_binding", "keymap.widget.gamepad_binding", "gamepad"),
                ],
            ),
        ];

        for (group_key, items) in groups {
            let hdr = Label::new(Some(tr(locale, group_key)));
            hdr.add_css_class("qp-muted");
            hdr.set_halign(Align::Start);
            container.append(&hdr);

            let grid = Grid::new();
            grid.set_column_homogeneous(true);
            grid.set_row_homogeneous(true);
            grid.set_column_spacing(6);
            grid.set_row_spacing(6);

            for (idx, (kind_id, label_key, icon_name)) in items.iter().enumerate() {
                let tile = Button::new();
                tile.add_css_class("qp-palette-tile");
                tile.set_size_request(0, 58);
                tile.set_hexpand(true);
                let col = GtkBox::new(Orientation::Vertical, 4);
                col.set_halign(Align::Center);
                col.set_valign(Align::Center);
                col.append(&icon_image(icon_name, 20));
                let lbl = Label::new(Some(tr(locale, label_key)));
                lbl.set_wrap(true);
                lbl.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
                lbl.set_lines(2);
                lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                lbl.set_justify(gtk4::Justification::Center);
                lbl.set_width_chars(1);
                lbl.set_max_width_chars(14);
                col.append(&lbl);
                tile.set_child(Some(&col));

                let ed = self.clone();
                let kind_owned = (*kind_id).to_string();
                tile.connect_clicked(move |_| {
                    ed.add_control_preset(&kind_owned, None);
                });
                let col_idx = (idx % 2) as i32;
                let row_idx = (idx / 2) as i32;
                grid.attach(&tile, col_idx, row_idx, 1, 1);
            }
            container.append(&grid);
        }
    }

    fn add_control_preset(&self, kind_id: &str, at: Option<Point2D>) {
        let count = self.model.borrow().active_scheme().controls.len();
        let offset = ((count % 5) as f32) * 3.0;
        let center = at.unwrap_or(Point2D::new((50.0 + offset).min(90.0), (50.0 + offset).min(90.0)));
        let id = format!("{kind_id}_{}", &Uuid::new_v4().to_string()[..6]);
        let (label_en, label_ru, cat, kind, overlay_vis) = match kind_id {
            "repeated_tap" => (
                "Repeated tap",
                "Повторный тап",
                "combat",
                ControlKind::RepeatedTap {
                    anchor: center,
                    keys: vec!["E".to_string()],
                    count: 10,
                    delay_ms: 25,
                    repeat_until_release: true,
                },
                true,
            ),
            "dpad" => (
                "Move",
                "Движение",
                "movement",
                ControlKind::DPad {
                    center: Point2D::new(15.0, 75.0),
                    radius: 7.0,
                    speed: 200.0,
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
                    gamepad_stick: Some(qp_core::keymap::GamepadStick::LeftStick),
                    speed_modifiers: Vec::new(),
                    moba_dpad_enabled: false,
                },
                true,
            ),
            "aim_pan_shoot" => (
                "Aim & Shoot",
                "Прицел и стрельба",
                "camera",
                ControlKind::AimPanShoot {
                    anchor: Point2D::new(65.0, 46.0),
                    toggle_keys: vec!["F1".to_string()],
                    suspend_keys: vec!["AltLeft".to_string()],
                    sensitivity_x: 0.5,
                    sensitivity_ratio_y: 1.0,
                    mouse_acceleration: false,
                    recenter: RecenterConfig::default(),
                    fire: Some(SubActionPoint {
                        enabled: true,
                        anchor: Some(Point2D::new(85.0, 72.0)),
                        keys: vec!["mouse:left".to_string()],
                    }),
                    free_look: Some(SubActionPoint {
                        enabled: false,
                        anchor: Some(Point2D::new(72.0, 30.0)),
                        keys: vec!["V".to_string()],
                    }),
                    ads_modifier: None,
                    gamepad_stick: Some(qp_core::keymap::GamepadStick::RightStick),
                    gamepad_sensitivity: 1.0,
                    auto_disable: false,
                },
                true,
            ),
            "free_look" => (
                "Free look",
                "Свободный обзор",
                "camera",
                ControlKind::FreeLook {
                    anchor: center,
                    input_mode: FreeLookInputMode::Mouse,
                    hold_keys: vec!["V".to_string()],
                    keys: DirectionKeys::default(),
                    sensitivity: 1.0,
                    speed: 20.0,
                    mouse_acceleration: false,
                    edge_reset_ms: 50,
                },
                true,
            ),
            "swipe" => (
                "Swipe",
                "Свайп",
                "movement",
                ControlKind::Swipe {
                    start: center,
                    end: Point2D::new(center.x, (center.y - 25.0).max(0.0)),
                    speed: 200.0,
                    hold: false,
                    cancel_on_release: false,
                    keys: vec!["Up".to_string()],
                },
                false,
            ),
            "zoom" => (
                "Zoom",
                "Масштаб",
                "zoom",
                ControlKind::Zoom {
                    center,
                    spread_a: Point2D::new((center.x - 15.0).max(0.0), center.y),
                    spread_b: Point2D::new((center.x + 15.0).min(100.0), center.y),
                    keys_in: vec!["Equal".to_string()],
                    keys_out: vec!["Minus".to_string()],
                    wheel_modifier: vec!["ControlLeft".to_string()],
                    speed: 1.0,
                    amplitude: 20.0,
                    acceleration: 1.0,
                    consume_wheel: true,
                },
                false,
            ),
            "moba_dpad" => (
                "MOBA Move",
                "MOBA движение",
                "movement",
                ControlKind::MobaDPad {
                    center: Point2D::new(14.0, 78.0),
                    radius: 10.0,
                    hero_origin: Point2D::new(50.0, 55.0),
                    move_keys: vec!["mouse:right".to_string()],
                    dpad_speed: 200.0,
                    hero_speed: 17.0,
                },
                false,
            ),
            "moba_skill_pad" => (
                "Skill",
                "Навык",
                "combat",
                ControlKind::MobaSkillPad {
                    anchor: Point2D::new(82.0, 76.0),
                    hero_origin: Some(Point2D::new(50.0, 55.0)),
                    radius: 10.0,
                    deadzone_radius: 0.5,
                    y_axis_ratio: 1.5,
                    cast_mode: MobaCastMode::Quick,
                    keys: vec!["Q".to_string()],
                    autocast_toggle_keys: Vec::new(),
                    stop_movement_on_cast: false,
                    min_skill_time_ms: 0,
                    min_skill_hold_time_ms: 0,
                    min_swipe_radius: 0.0,
                    skill_speed: 200.0,
                    cancel: Some(MobaCancelConfig {
                        enabled: false,
                        anchor: Some(Point2D::new(88.0, 20.0)),
                        keys: vec!["T".to_string()],
                        speed: 300.0,
                        no_cancel_on_switch: false,
                        grace_ms: 150,
                    }),
                },
                true,
            ),
            "rotate" => (
                "Rotate",
                "Вращение",
                "camera",
                ControlKind::Rotate {
                    center,
                    radius: 10.0,
                    starting_angle_deg: 0.0,
                    keys_cw: vec!["E".to_string()],
                    keys_ccw: vec!["Q".to_string()],
                    speed: 90.0,
                    activation_delay_ms: 0,
                },
                false,
            ),
            "edge_scroll" => (
                "Edge scroll",
                "Прокрутка у края",
                "camera",
                ControlKind::EdgeScroll {
                    center,
                    enabled: true,
                    velocity_x: 80.0,
                    velocity_y: 80.0,
                    margin_x_pct: 1.0,
                    margin_y_pct: 1.0,
                    reset_delay_ms: 80,
                    speed_up_factor: 2.0,
                    speed_up_wait_ms: 200,
                },
                false,
            ),
            "scroll" => (
                "Scroll",
                "Прокрутка",
                "general",
                ControlKind::Scroll {
                    anchor: center,
                    speed: 200.0,
                    amplitude: 20.0,
                    consume_wheel: true,
                },
                false,
            ),
            "tilt" => (
                "Tilt",
                "Наклон",
                "vehicle",
                ControlKind::Tilt {
                    anchor: Point2D::new(25.0, 25.0),
                    radius: 10.0,
                    keys: DirectionKeys {
                        up: vec!["ArrowUp".to_string()],
                        left: vec!["ArrowLeft".to_string()],
                        down: vec!["ArrowDown".to_string()],
                        right: vec!["ArrowRight".to_string()],
                    },
                    max_angle_deg: 20.0,
                    speed: 90.0,
                    auto_reset: true,
                },
                false,
            ),
            "script" => (
                "Script",
                "Скрипт",
                "general",
                ControlKind::Script {
                    anchor: center,
                    keys: vec!["F".to_string()],
                    on_press: vec!["tap 50.00 50.00".to_string()],
                    on_release: Vec::new(),
                },
                true,
            ),
            "gamepad_binding" => (
                "Gamepad",
                "Геймпад",
                "general",
                ControlKind::GamepadBinding {
                    anchor: center,
                    gamepad_button: "gamepad:a".to_string(),
                    controller_slot: 0,
                    mode: GamepadBindingMode::Tap,
                    radius: 10.0,
                    axis_sensitivity: 1.0,
                },
                true,
            ),
            _ => (
                "Tap",
                "Тап",
                "general",
                ControlKind::Tap {
                    anchor: center,
                    keys: vec!["Space".to_string()],
                },
                true,
            ),
        };

        let new_idx = {
            let mut m = self.model.borrow_mut();
            let controls = &mut m.active_scheme_mut().controls;
            controls.push(ControlItem {
                id,
                category: cat.to_string(),
                label: LocalizedText::new(label_en, label_ru),
                overlay: OverlayConfig {
                    visible: overlay_vis,
                    offset_x: 0.0,
                    offset_y: 0.0,
                },
                exclusive: ExclusiveConfig::default(),
                note: None,
                kind,
            });
            let idx = controls.len() - 1;
            m.selected_idx = Some(idx);
            idx
        };

        if kind_id == "script" {
            self.open_script_editor(new_idx);
        }
        self.refresh_ui();
    }

    fn open_script_editor(&self, idx: usize) {
        let text = {
            let mut m = self.model.borrow_mut();
            m.script_edit_idx = Some(idx);
            match m.active_scheme().controls.get(idx).map(|c| &c.kind) {
                Some(ControlKind::Script { on_press, on_release, .. }) => {
                    let mut lines = on_press.clone();
                    if !on_release.is_empty() {
                        lines.push("onrelease".to_string());
                        lines.extend(on_release.iter().cloned());
                    }
                    lines.join("\n")
                }
                _ => String::new(),
            }
        };
        self.script_view.buffer().set_text(&text);
        self.script_error_banner.set_visible(false);
        self.palette_stack.set_visible_child_name("script");
    }

    fn apply_script_editor(&self) -> bool {
        let Some(idx) = self.model.borrow().script_edit_idx else {
            return true;
        };
        let buf = self.script_view.buffer();
        let raw = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
        let mut on_press = Vec::new();
        let mut on_release = Vec::new();
        let mut in_release = false;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.eq_ignore_ascii_case("onrelease") {
                in_release = true;
                continue;
            }
            if in_release {
                on_release.push(line.to_string());
            } else {
                on_press.push(line.to_string());
            }
        }

        let scheme_id = self.model.borrow().active_scheme().id.clone();
        let ctrl_id = self
            .model
            .borrow()
            .active_scheme()
            .controls
            .get(idx)
            .map(|c| c.id.clone())
            .unwrap_or_default();

        if let Err(err) = validate_script_lines(&scheme_id, &ctrl_id, &on_press)
            .and_then(|()| validate_script_lines(&scheme_id, &ctrl_id, &on_release))
        {
            let locale = self.state.lock().locale();
            let (line, reason) = match err {
                qp_core::keymap::KeymapError::ScriptSyntax { line, reason, .. } => {
                    (line.to_string(), reason)
                }
                other => ("?".to_string(), other.to_string()),
            };
            self.script_error_label.set_text(&tr_fmt(
                locale,
                "keymap.script_error",
                &[("line", &line), ("reason", &reason)],
            ));
            self.script_error_banner.set_visible(true);
            return false;
        }

        {
            let mut m = self.model.borrow_mut();
            if let Some(item) = m.active_scheme_mut().controls.get_mut(idx) {
                if let ControlKind::Script {
                    on_press: ref mut p,
                    on_release: ref mut r,
                    ..
                } = item.kind
                {
                    *p = on_press;
                    *r = on_release;
                }
            }
            m.script_edit_idx = None;
        }
        self.script_error_banner.set_visible(false);
        self.palette_stack.set_visible_child_name("palette");
        self.refresh_ui();
        true
    }

    fn save_draft(&self) -> bool {
        let file = self.model.borrow().scheme_file.clone();
        for scheme in &file.schemes {
            if let Err(err) = validate_scheme(scheme) {
                self.status_label.set_text(&err.to_string());
                self.status_label.set_visible(true);
                return false;
            }
        }
        let res = self.state.lock().save_active_scheme_file(file);
        match res {
            Ok(()) => {
                self.model.borrow_mut().mark_saved();
                self.status_label.set_visible(false);
                let msg = self.state.lock().tr("common.saved").to_string();
                self.state.lock().toast(msg, false);
                self.refresh_ui();
                true
            }
            Err(err) => {
                warn!(%err, "failed to save control scheme");
                self.status_label.set_text(&err);
                self.status_label.set_visible(true);
                false
            }
        }
    }

    fn recompute_duplicates(&self) {
        let m = self.model.borrow();
        let dups = find_duplicate_keys(m.active_scheme());
        let mut set = self.dup_keys.borrow_mut();
        set.clear();
        for (_key, ids) in dups {
            for id in ids {
                set.insert(id);
            }
        }
    }

    fn refresh_ui(&self) {
        self.recompute_duplicates();
        let locale = self.state.lock().locale();
        let (scheme_name, is_dirty, sel_idx, sel_title, sel_summary, is_dup, capturing) = {
            let m = self.model.borrow();
            let s = m.active_scheme();
            let dups = self.dup_keys.borrow();
            let cap_slot = m.capture_slot;
            let sel = m.selected_idx;
            let info = sel.and_then(|i| {
                let c = s.controls.get(i)?;
                let title = match locale {
                    Locale::EnUs if !c.label.en_us.is_empty() => c.label.en_us.clone(),
                    Locale::RuRu if !c.label.ru_ru.is_empty() => c.label.ru_ru.clone(),
                    _ => control_type_label(&c.kind, locale).to_string(),
                };
                let target_slot = cap_slot
                    .filter(|sl| sl.index() == i)
                    .unwrap_or(BindSlot::Primary(i));
                let key_tok = get_slot_key(c, target_slot)
                    .or_else(|| c.bound_keys().into_iter().next())
                    .unwrap_or_default();
                let is_dup = dups.contains(&c.id);
                let is_cap = cap_slot.is_some_and(|sl| sl.index() == i);
                Some((title, key_tok, is_dup, is_cap))
            });
            let (title, key_tok, is_dup, is_cap) = info.unwrap_or_default();
            (s.name.clone(), m.is_dirty(), sel, title, key_tok, is_dup, is_cap)
        };
        self.scheme_btn_label.set_text(&scheme_name);
        self.dirty_dot.set_visible(is_dirty);
        self.selection_bar.set_visible(sel_idx.is_some());
        if sel_idx.is_some() {
            self.selection_label.set_text(&sel_title);
            let (btn_txt, btn_tip) = if capturing {
                self.key_capture_btn.add_css_class("qp-btn-primary");
                self.key_capture_btn.remove_css_class("qp-btn-secondary");
                ("...".to_string(), Some(tr(locale, "shortcut.press_key")))
            } else {
                self.key_capture_btn.remove_css_class("qp-btn-primary");
                self.key_capture_btn.add_css_class("qp-btn-secondary");
                if sel_summary.is_empty() {
                    ("—".to_string(), Some(tr(locale, "shortcut.unbound")))
                } else {
                    (short_token(&sel_summary), None)
                }
            };
            self.key_capture_btn.set_label(&btn_txt);
            if is_dup {
                self.key_capture_btn.add_css_class("qp-input-warning");
                self.key_capture_btn
                    .set_tooltip_text(Some(tr(locale, "keymap.dup_key_warn")));
            } else {
                self.key_capture_btn.remove_css_class("qp-input-warning");
                self.key_capture_btn.set_tooltip_text(btn_tip);
            }
        }
        self.canvas.queue_draw();
    }

    fn rebuild_scheme_popover_list(&self) {
        while let Some(child) = self.scheme_list_box.first_child() {
            self.scheme_list_box.remove(&child);
        }
        let (active_id, schemes) = {
            let m = self.model.borrow();
            (m.scheme_file.active_scheme_id.clone(), m.scheme_file.schemes.clone())
        };
        let scheme_count = schemes.len();
        let locale = self.state.lock().locale();

        for scheme in schemes {
            let row = GtkBox::new(Orientation::Horizontal, 4);
            let select_btn = Button::with_label(&scheme.name);
            select_btn.add_css_class(if scheme.id == active_id {
                "qp-btn-primary"
            } else {
                "qp-btn-ghost"
            });
            select_btn.set_hexpand(true);
            {
                let ed = self.clone();
                let sid = scheme.id.clone();
                select_btn.connect_clicked(move |_| {
                    {
                        let mut m = ed.model.borrow_mut();
                        m.scheme_file.active_scheme_id = sid.clone();
                        m.selected_idx = None;
                    }
                    ed.scheme_popover.popdown();
                    ed.refresh_ui();
                });
            }

            let pin_btn = Button::new();
            pin_btn.add_css_class("qp-btn-ghost");
            if scheme.bookmarked {
                pin_btn.add_css_class("qp-tool-btn-active");
            }
            pin_btn.set_child(Some(&icon_image("pin", 14)));
            pin_btn.set_tooltip_text(Some(tr(locale, "keymap.bookmark")));
            {
                let ed = self.clone();
                let sid = scheme.id.clone();
                pin_btn.connect_clicked(move |_| {
                    let over_limit = {
                        let mut m = ed.model.borrow_mut();
                        let current_pinned =
                            m.scheme_file.schemes.iter().filter(|s| s.bookmarked).count();
                        if let Some(s) = m.scheme_file.schemes.iter_mut().find(|s| s.id == sid) {
                            if !s.bookmarked && current_pinned >= MAX_BOOKMARKED_SCHEMES {
                                true
                            } else {
                                s.bookmarked = !s.bookmarked;
                                false
                            }
                        } else {
                            false
                        }
                    };
                    if over_limit {
                        let msg = ed.state.lock().tr("keymap.bookmark_limit").to_string();
                        ed.state.lock().toast(msg, true);
                    }
                    ed.rebuild_scheme_popover_list();
                });
            }

            let dup_btn = Button::new();
            dup_btn.add_css_class("qp-btn-ghost");
            dup_btn.set_child(Some(&icon_image("copy", 14)));
            dup_btn.set_tooltip_text(Some(tr(locale, "common.duplicate")));
            {
                let ed = self.clone();
                let src = scheme.clone();
                dup_btn.connect_clicked(move |_| {
                    let mut clone = src.clone();
                    clone.id = format!("scheme_{}", &Uuid::new_v4().to_string()[..6]);
                    clone.name = format!("{} (2)", src.name);
                    clone.origin = SchemeOrigin::User;
                    clone.bookmarked = false;
                    {
                        let mut m = ed.model.borrow_mut();
                        m.scheme_file.active_scheme_id = clone.id.clone();
                        m.scheme_file.schemes.push(clone);
                    }
                    ed.rebuild_scheme_popover_list();
                    ed.refresh_ui();
                });
            }

            let del_btn = Button::new();
            del_btn.add_css_class("qp-btn-ghost");
            del_btn.set_child(Some(&icon_image("trash", 14)));
            del_btn.set_tooltip_text(Some(tr(locale, "common.delete")));
            del_btn.set_sensitive(scheme_count > 1);
            {
                let ed = self.clone();
                let sid = scheme.id.clone();
                del_btn.connect_clicked(move |_| {
                    {
                        let mut m = ed.model.borrow_mut();
                        if m.scheme_file.schemes.len() > 1 {
                            m.scheme_file.schemes.retain(|s| s.id != sid);
                            if m.scheme_file.active_scheme_id == sid {
                                if let Some(first) = m.scheme_file.schemes.first() {
                                    m.scheme_file.active_scheme_id = first.id.clone();
                                }
                            }
                            m.selected_idx = None;
                        }
                    }
                    ed.rebuild_scheme_popover_list();
                    ed.refresh_ui();
                });
            }

            row.append(&select_btn);
            row.append(&pin_btn);
            row.append(&dup_btn);
            row.append(&del_btn);
            self.scheme_list_box.append(&row);
        }

        // Inline rename box for currently active scheme.
        let rename_row = GtkBox::new(Orientation::Horizontal, 4);
        rename_row.set_margin_top(4);
        let active_name = self.model.borrow().active_scheme().name.clone();
        let rename_entry = Entry::new();
        rename_entry.add_css_class("qp-input");
        rename_entry.set_text(&active_name);
        rename_entry.set_hexpand(true);
        let rename_btn = Button::with_label(tr(locale, "common.rename"));
        rename_btn.add_css_class("qp-btn-secondary");
        {
            let ed = self.clone();
            let entry_ref = rename_entry.clone();
            rename_btn.connect_clicked(move |_| {
                let candidate = entry_ref.text().trim().to_string();
                if candidate.is_empty() {
                    let msg = ed.state.lock().tr("keymap.invalid_name_err").to_string();
                    ed.state.lock().toast(msg, true);
                    return;
                }
                let duplicate = {
                    let m = ed.model.borrow();
                    let cur_id = &m.scheme_file.active_scheme_id;
                    m.scheme_file
                        .schemes
                        .iter()
                        .any(|s| s.id != *cur_id && s.name.eq_ignore_ascii_case(&candidate))
                };
                if duplicate {
                    let msg = ed.state.lock().tr("keymap.duplicate_name_err").to_string();
                    ed.state.lock().toast(msg, true);
                    return;
                }
                ed.model.borrow_mut().active_scheme_mut().name = candidate;
                ed.rebuild_scheme_popover_list();
                ed.refresh_ui();
            });
        }
        rename_row.append(&rename_entry);
        rename_row.append(&rename_btn);
        self.scheme_list_box.append(&rename_row);

        // Built-in genre/game control presets loader.
        let preset_sep = Separator::new(Orientation::Horizontal);
        preset_sep.set_margin_top(4);
        self.scheme_list_box.append(&preset_sep);
        let preset_lbl = Label::new(Some(tr(locale, "popover.controls_presets")));
        preset_lbl.add_css_class("qp-muted");
        preset_lbl.set_halign(Align::Start);
        self.scheme_list_box.append(&preset_lbl);

        let catalog = builtin_preset_catalog();
        let names: Vec<&str> = catalog
            .iter()
            .map(|(_, en, ru)| match locale {
                Locale::RuRu => *ru,
                Locale::EnUs => *en,
            })
            .collect();
        let (package_id, active_id) = {
            let m = self.model.borrow();
            (
                m.scheme_file.package_id.clone(),
                m.scheme_file.active_scheme_id.clone(),
            )
        };
        let preset_dd = DropDown::new(Some(StringList::new(&names)), gtk4::Expression::NONE);
        let default_idx = qp_core::keymap::default_preset_catalog_index(&package_id, &active_id);
        preset_dd.set_selected(default_idx as u32);
        preset_dd.set_hexpand(true);
        let preset_load_btn = Button::with_label(tr(locale, "editor.apply_preset"));
        preset_load_btn.add_css_class("qp-btn-secondary");
        let preset_row = GtkBox::new(Orientation::Horizontal, 4);
        preset_row.append(&preset_dd);
        preset_row.append(&preset_load_btn);
        {
            let ed = self.clone();
            let dd_ref = preset_dd.clone();
            preset_load_btn.connect_clicked(move |_| {
                let idx = dd_ref.selected() as usize;
                let Some((pkg, _, _)) = builtin_preset_catalog().get(idx) else {
                    return;
                };
                let applied = {
                    let mut st = ed.state.lock();
                    st.apply_builtin_preset(pkg)
                };
                match applied {
                    Ok(name) => {
                        let new_file = ed.state.lock().active_scheme_file.clone();
                        {
                            let mut m = ed.model.borrow_mut();
                            m.scheme_file = new_file;
                            m.selected_idx = None;
                            m.mark_saved();
                        }
                        let msg = {
                            let st = ed.state.lock();
                            st.tr_fmt("popover.controls_preset_applied", &[("name", &name)])
                        };
                        ed.state.lock().toast(msg, false);
                        ed.scheme_popover.popdown();
                        ed.refresh_ui();
                    }
                    Err(err) => {
                        ed.state.lock().toast(err, true);
                    }
                }
            });
        }
        self.scheme_list_box.append(&preset_row);
    }

    fn rebuild_inspector(&self, idx: usize) {
        while let Some(child) = self.inspector_body.first_child() {
            self.inspector_body.remove(&child);
        }
        let item_opt = self.model.borrow().active_scheme().controls.get(idx).cloned();
        let Some(item) = item_opt else {
            return;
        };
        let locale = self.state.lock().locale();
        self.inspector_title
            .set_text(control_type_label(&item.kind, locale));

        // Category dropdown.
        let cat_labels: Vec<&str> = CATEGORIES
            .iter()
            .map(|c| tr(locale, &format!("keymap.cat.{c}")))
            .collect();
        let cat_dd = DropDown::new(
            Some(StringList::new(&cat_labels)),
            gtk4::Expression::NONE,
        );
        let cur_cat_idx = CATEGORIES
            .iter()
            .position(|c| *c == item.category.as_str())
            .unwrap_or(6);
        cat_dd.set_selected(cur_cat_idx as u32);
        {
            let ed = self.clone();
            cat_dd.connect_selected_notify(move |dd| {
                if let Some(cat) = CATEGORIES.get(dd.selected() as usize) {
                    if let Some(c) = ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx) {
                        c.category = (*cat).to_string();
                    }
                    ed.refresh_ui();
                }
            });
        }
        self.inspector_body
            .append(&labeled_row(tr(locale, "keymap.prop_category"), &cat_dd));

        // Keyboard & mouse / Gamepad tab switcher.
        let tab_row = GtkBox::new(Orientation::Horizontal, 4);
        let kbm_tab = ToggleButton::with_label(tr(locale, "gamepad.tab_kbm"));
        let pad_tab = ToggleButton::with_label(tr(locale, "gamepad.tab_pad"));
        pad_tab.set_group(Some(&kbm_tab));
        kbm_tab.set_hexpand(true);
        pad_tab.set_hexpand(true);
        let is_pad = self.model.borrow().inspector_tab_gamepad;
        kbm_tab.set_active(!is_pad);
        pad_tab.set_active(is_pad);
        {
            let ed = self.clone();
            kbm_tab.connect_toggled(move |b| {
                if b.is_active() {
                    ed.model.borrow_mut().inspector_tab_gamepad = false;
                    ed.rebuild_inspector(idx);
                }
            });
        }
        {
            let ed = self.clone();
            pad_tab.connect_toggled(move |b| {
                if b.is_active() {
                    ed.model.borrow_mut().inspector_tab_gamepad = true;
                    ed.rebuild_inspector(idx);
                }
            });
        }
        tab_row.append(&kbm_tab);
        tab_row.append(&pad_tab);
        self.inspector_body.append(&tab_row);

        // Primitive-specific parameter controls.
        match &item.kind {
            ControlKind::RepeatedTap {
                count,
                delay_ms,
                repeat_until_release,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_repeat_count"),
                    *count as f64,
                    1.0,
                    200.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::RepeatedTap { count, .. } = k {
                            *count = v.max(1.0) as u32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_repeat_delay"),
                    *delay_ms as f64,
                    5.0,
                    500.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::RepeatedTap { delay_ms, .. } = k {
                            *delay_ms = v.max(1.0) as u32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.prop_repeat_hold"),
                    *repeat_until_release,
                    idx,
                    |k, on| {
                        if let ControlKind::RepeatedTap {
                            repeat_until_release,
                            ..
                        } = k
                        {
                            *repeat_until_release = on;
                        }
                    },
                );
            }
            ControlKind::DPad {
                radius,
                speed,
                deadzone_radius,
                moba_dpad_enabled,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    50.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::DPad { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    20.0,
                    2000.0,
                    10.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::DPad { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_deadzone"),
                    *deadzone_radius as f64,
                    0.0,
                    20.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::DPad {
                            deadzone_radius,
                            radius,
                            ..
                        } = k
                        {
                            *deadzone_radius = (v as f32).min((*radius - 0.1).max(0.0));
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.widget.moba_dpad"),
                    *moba_dpad_enabled,
                    idx,
                    |k, on| {
                        if let ControlKind::DPad {
                            moba_dpad_enabled, ..
                        } = k
                        {
                            *moba_dpad_enabled = on;
                        }
                    },
                );
            }
            ControlKind::AimPanShoot {
                sensitivity_x,
                sensitivity_ratio_y,
                mouse_acceleration,
                gamepad_sensitivity,
                fire,
                free_look,
                ..
            } => {
                if is_pad {
                    self.add_spin_row(
                        tr(locale, "app_settings.mouse_sensitivity"),
                        *gamepad_sensitivity as f64,
                        0.1,
                        10.0,
                        0.1,
                        2,
                        idx,
                        |k, v| {
                            if let ControlKind::AimPanShoot {
                                gamepad_sensitivity,
                                ..
                            } = k
                            {
                                *gamepad_sensitivity = v as f32;
                            }
                        },
                    );
                } else {
                    self.add_spin_row(
                        tr(locale, "keymap.prop_sens_x"),
                        *sensitivity_x as f64,
                        0.05,
                        10.0,
                        0.05,
                        2,
                        idx,
                        |k, v| {
                            if let ControlKind::AimPanShoot { sensitivity_x, .. } = k {
                                *sensitivity_x = v as f32;
                            }
                        },
                    );
                    self.add_spin_row(
                        tr(locale, "keymap.prop_sens_ratio_y"),
                        *sensitivity_ratio_y as f64,
                        0.1,
                        5.0,
                        0.05,
                        2,
                        idx,
                        |k, v| {
                            if let ControlKind::AimPanShoot {
                                sensitivity_ratio_y,
                                ..
                            } = k
                            {
                                *sensitivity_ratio_y = v as f32;
                            }
                        },
                    );
                    self.add_switch_row(
                        tr(locale, "keymap.prop_mouse_accel"),
                        *mouse_acceleration,
                        idx,
                        |k, on| {
                            if let ControlKind::AimPanShoot {
                                mouse_acceleration, ..
                            } = k
                            {
                                *mouse_acceleration = on;
                            }
                        },
                    );
                }
                let fire_on = fire.as_ref().is_some_and(|f| f.enabled);
                self.add_switch_row(
                    tr(locale, "keymap.prop_fire_enable"),
                    fire_on,
                    idx,
                    |k, on| {
                        if let ControlKind::AimPanShoot { fire, .. } = k {
                            let f = fire.get_or_insert_with(|| SubActionPoint {
                                enabled: on,
                                anchor: Some(Point2D::new(85.0, 72.0)),
                                keys: vec!["mouse:left".to_string()],
                            });
                            f.enabled = on;
                            if f.anchor.is_none() {
                                f.anchor = Some(Point2D::new(85.0, 72.0));
                            }
                        }
                    },
                );
                let look_on = free_look.as_ref().is_some_and(|f| f.enabled);
                self.add_switch_row(
                    tr(locale, "keymap.prop_look_enable"),
                    look_on,
                    idx,
                    |k, on| {
                        if let ControlKind::AimPanShoot { free_look, .. } = k {
                            let fl = free_look.get_or_insert_with(|| SubActionPoint {
                                enabled: on,
                                anchor: Some(Point2D::new(72.0, 30.0)),
                                keys: vec!["V".to_string()],
                            });
                            fl.enabled = on;
                            if fl.anchor.is_none() {
                                fl.anchor = Some(Point2D::new(72.0, 30.0));
                            }
                        }
                    },
                );
            }
            ControlKind::FreeLook {
                sensitivity,
                speed,
                mouse_acceleration,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_sens_x"),
                    *sensitivity as f64,
                    0.1,
                    10.0,
                    0.1,
                    2,
                    idx,
                    |k, v| {
                        if let ControlKind::FreeLook { sensitivity, .. } = k {
                            *sensitivity = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    1.0,
                    500.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::FreeLook { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.prop_mouse_accel"),
                    *mouse_acceleration,
                    idx,
                    |k, on| {
                        if let ControlKind::FreeLook {
                            mouse_acceleration, ..
                        } = k
                        {
                            *mouse_acceleration = on;
                        }
                    },
                );
            }
            ControlKind::Swipe { speed, hold, .. } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    10.0,
                    2000.0,
                    10.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Swipe { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_switch_row(tr(locale, "keymap.prop_hold_swipe"), *hold, idx, |k, on| {
                    if let ControlKind::Swipe { hold, .. } = k {
                        *hold = on;
                    }
                });
            }
            ControlKind::Zoom {
                speed,
                amplitude,
                consume_wheel,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    0.1,
                    5.0,
                    0.1,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::Zoom { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *amplitude as f64,
                    5.0,
                    80.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Zoom { amplitude, .. } = k {
                            *amplitude = v as f32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.prop_consume_wheel"),
                    *consume_wheel,
                    idx,
                    |k, on| {
                        if let ControlKind::Zoom { consume_wheel, .. } = k {
                            *consume_wheel = on;
                        }
                    },
                );
            }
            ControlKind::MobaDPad {
                radius,
                dpad_speed,
                hero_speed,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    40.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaDPad { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *dpad_speed as f64,
                    20.0,
                    2000.0,
                    10.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaDPad { dpad_speed, .. } = k {
                            *dpad_speed = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *hero_speed as f64,
                    5.0,
                    500.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaDPad { hero_speed, .. } = k {
                            *hero_speed = v as f32;
                        }
                    },
                );
            }
            ControlKind::MobaSkillPad {
                radius,
                deadzone_radius,
                y_axis_ratio,
                cast_mode,
                stop_movement_on_cast,
                cancel,
                ..
            } => {
                let modes = [
                    tr(locale, "keymap.cast_quick"),
                    tr(locale, "keymap.cast_auto"),
                    tr(locale, "keymap.cast_manual"),
                ];
                let mode_dd = DropDown::new(Some(StringList::new(&modes)), gtk4::Expression::NONE);
                mode_dd.set_selected(match cast_mode {
                    MobaCastMode::Quick => 0,
                    MobaCastMode::Auto => 1,
                    MobaCastMode::Manual => 2,
                });
                {
                    let ed = self.clone();
                    mode_dd.connect_selected_notify(move |dd| {
                        let m = match dd.selected() {
                            1 => MobaCastMode::Auto,
                            2 => MobaCastMode::Manual,
                            _ => MobaCastMode::Quick,
                        };
                        if let Some(c) =
                            ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx)
                        {
                            if let ControlKind::MobaSkillPad { cast_mode, .. } = &mut c.kind {
                                *cast_mode = m;
                            }
                        }
                        ed.refresh_ui();
                    });
                }
                self.inspector_body.append(&mode_dd);
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    40.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaSkillPad { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_deadzone"),
                    *deadzone_radius as f64,
                    0.0,
                    20.0,
                    0.2,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaSkillPad {
                            deadzone_radius,
                            radius,
                            ..
                        } = k
                        {
                            *deadzone_radius = (v as f32).min(*radius);
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_y_axis_ratio"),
                    *y_axis_ratio as f64,
                    0.0,
                    5.0,
                    0.1,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::MobaSkillPad { y_axis_ratio, .. } = k {
                            *y_axis_ratio = v as f32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.stop_movement"),
                    *stop_movement_on_cast,
                    idx,
                    |k, on| {
                        if let ControlKind::MobaSkillPad {
                            stop_movement_on_cast,
                            ..
                        } = k
                        {
                            *stop_movement_on_cast = on;
                        }
                    },
                );
                let cancel_on = cancel.as_ref().is_some_and(|c| c.enabled);
                self.add_switch_row(
                    tr(locale, "keymap.prop_cancel_enable"),
                    cancel_on,
                    idx,
                    |k, on| {
                        if let ControlKind::MobaSkillPad { cancel, .. } = k {
                            let cn = cancel.get_or_insert_with(|| MobaCancelConfig {
                                enabled: on,
                                anchor: Some(Point2D::new(88.0, 20.0)),
                                keys: vec!["T".to_string()],
                                ..MobaCancelConfig::default()
                            });
                            cn.enabled = on;
                            if cn.anchor.is_none() {
                                cn.anchor = Some(Point2D::new(88.0, 20.0));
                            }
                        }
                    },
                );
            }
            ControlKind::Rotate {
                radius,
                starting_angle_deg,
                speed,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    40.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::Rotate { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_max_angle"),
                    *starting_angle_deg as f64,
                    0.0,
                    360.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Rotate {
                            starting_angle_deg, ..
                        } = k
                        {
                            *starting_angle_deg = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    10.0,
                    1080.0,
                    10.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Rotate { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
            }
            ControlKind::EdgeScroll {
                enabled,
                velocity_x,
                velocity_y,
                margin_x_pct,
                ..
            } => {
                self.add_switch_row(tr(locale, "common.enabled"), *enabled, idx, |k, on| {
                    if let ControlKind::EdgeScroll { enabled, .. } = k {
                        *enabled = on;
                    }
                });
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *velocity_x as f64,
                    10.0,
                    1000.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::EdgeScroll { velocity_x, .. } = k {
                            *velocity_x = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *velocity_y as f64,
                    10.0,
                    1000.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::EdgeScroll { velocity_y, .. } = k {
                            *velocity_y = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *margin_x_pct as f64,
                    0.5,
                    15.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::EdgeScroll {
                            margin_x_pct,
                            margin_y_pct,
                            ..
                        } = k
                        {
                            *margin_x_pct = v as f32;
                            *margin_y_pct = v as f32;
                        }
                    },
                );
            }
            ControlKind::Scroll {
                speed,
                amplitude,
                consume_wheel,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    10.0,
                    2000.0,
                    10.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Scroll { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *amplitude as f64,
                    2.0,
                    80.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Scroll { amplitude, .. } = k {
                            *amplitude = v as f32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.prop_consume_wheel"),
                    *consume_wheel,
                    idx,
                    |k, on| {
                        if let ControlKind::Scroll { consume_wheel, .. } = k {
                            *consume_wheel = on;
                        }
                    },
                );
            }
            ControlKind::Tilt {
                radius,
                max_angle_deg,
                speed,
                auto_reset,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    40.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::Tilt { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_max_angle"),
                    *max_angle_deg as f64,
                    5.0,
                    90.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Tilt { max_angle_deg, .. } = k {
                            *max_angle_deg = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_speed"),
                    *speed as f64,
                    10.0,
                    500.0,
                    5.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::Tilt { speed, .. } = k {
                            *speed = v as f32;
                        }
                    },
                );
                self.add_switch_row(
                    tr(locale, "keymap.prop_auto_reset"),
                    *auto_reset,
                    idx,
                    |k, on| {
                        if let ControlKind::Tilt { auto_reset, .. } = k {
                            *auto_reset = on;
                        }
                    },
                );
            }
            ControlKind::Script { .. } => {
                let edit_script = Button::with_label(tr(locale, "keymap.script_editor_title"));
                edit_script.add_css_class("qp-btn-secondary");
                let ed = self.clone();
                edit_script.connect_clicked(move |_| {
                    ed.inspector_popover.popdown();
                    ed.open_script_editor(idx);
                });
                self.inspector_body.append(&edit_script);
            }
            ControlKind::GamepadBinding {
                controller_slot,
                radius,
                axis_sensitivity,
                ..
            } => {
                self.add_spin_row(
                    tr(locale, "keymap.widget.gamepad_binding"),
                    *controller_slot as f64,
                    0.0,
                    3.0,
                    1.0,
                    0,
                    idx,
                    |k, v| {
                        if let ControlKind::GamepadBinding {
                            controller_slot, ..
                        } = k
                        {
                            *controller_slot = (v as u8).min(3);
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "keymap.prop_radius"),
                    *radius as f64,
                    2.0,
                    40.0,
                    0.5,
                    1,
                    idx,
                    |k, v| {
                        if let ControlKind::GamepadBinding { radius, .. } = k {
                            *radius = v as f32;
                        }
                    },
                );
                self.add_spin_row(
                    tr(locale, "app_settings.mouse_sensitivity"),
                    *axis_sensitivity as f64,
                    0.1,
                    10.0,
                    0.1,
                    2,
                    idx,
                    |k, v| {
                        if let ControlKind::GamepadBinding {
                            axis_sensitivity, ..
                        } = k
                        {
                            *axis_sensitivity = v as f32;
                        }
                    },
                );
            }
            ControlKind::Tap { .. } => {}
        }

        // Overlay visibility checkbutton.
        let show_cb = CheckButton::with_label(tr(locale, "keymap.show_overlay"));
        show_cb.set_active(item.overlay.visible);
        {
            let ed = self.clone();
            show_cb.connect_toggled(move |cb| {
                if let Some(c) = ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx) {
                    c.overlay.visible = cb.is_active();
                }
                ed.refresh_ui();
            });
        }
        self.inspector_body.append(&show_cb);

        // Collapsed developer / advanced options expander (note + exclusive delay).
        let adv = Expander::new(Some(tr(locale, "keymap.prop_developer")));
        let adv_box = GtkBox::new(Orientation::Vertical, 6);
        let note_entry = Entry::new();
        note_entry.add_css_class("qp-input");
        note_entry.set_placeholder_text(Some(tr(locale, "keymap.prop_note")));
        if let Some(ref note) = item.note {
            note_entry.set_text(note);
        }
        {
            let ed = self.clone();
            note_entry.connect_changed(move |e| {
                let txt = e.text().to_string();
                if let Some(c) = ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx) {
                    c.note = (!txt.is_empty()).then_some(txt);
                }
            });
        }
        adv_box.append(&note_entry);
        adv.set_child(Some(&adv_box));
        self.inspector_body.append(&adv);

        // Delete button.
        let del_btn = Button::with_label(tr(locale, "common.delete"));
        del_btn.add_css_class("qp-btn-danger");
        {
            let ed = self.clone();
            del_btn.connect_clicked(move |_| {
                ed.inspector_popover.popdown();
                ed.delete_control(idx);
            });
        }
        self.inspector_body.append(&del_btn);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_spin_row<F>(
        &self,
        label: &str,
        value: f64,
        min: f64,
        max: f64,
        step: f64,
        digits: u32,
        idx: usize,
        apply: F,
    ) where
        F: Fn(&mut ControlKind, f64) + 'static,
    {
        let spin = SpinButton::with_range(min, max, step);
        spin.set_digits(digits);
        spin.set_value(value);
        let ed = self.clone();
        spin.connect_value_changed(move |s| {
            if let Some(c) = ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx) {
                apply(&mut c.kind, s.value());
            }
            ed.refresh_ui();
        });
        self.inspector_body.append(&labeled_row(label, &spin));
    }

    fn add_switch_row<F>(&self, label: &str, active: bool, idx: usize, apply: F)
    where
        F: Fn(&mut ControlKind, bool) + 'static,
    {
        let sw = Switch::new();
        sw.set_active(active);
        sw.set_valign(Align::Center);
        let ed = self.clone();
        sw.connect_active_notify(move |s| {
            if let Some(c) = ed.model.borrow_mut().active_scheme_mut().controls.get_mut(idx) {
                apply(&mut c.kind, s.is_active());
            }
            ed.refresh_ui();
        });
        self.inspector_body.append(&labeled_row(label, &sw));
    }

    fn delete_control(&self, idx: usize) {
        {
            let mut m = self.model.borrow_mut();
            let controls = &mut m.active_scheme_mut().controls;
            if idx < controls.len() {
                controls.remove(idx);
            }
            m.selected_idx = None;
            m.capture_slot = None;
            m.dragging = None;
            m.drag_moved = false;
            m.was_already_selected_on_press = None;
            m.script_edit_idx = None;
            m.just_captured_mouse_btn = None;
        }
        self.inspector_popover.popdown();
        self.palette_stack.set_visible_child_name("palette");
        self.refresh_ui();
    }

    fn wire_mouse_capture(&self, widget: &impl IsA<Widget>, is_panel: bool) {
        let ctrl = EventControllerLegacy::new();
        ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let ed = self.clone();
        ctrl.connect_event(move |_, event| {
            let Some(btn_ev) = event.downcast_ref::<gdk4::ButtonEvent>() else {
                return glib::Propagation::Proceed;
            };
            let btn = btn_ev.button();
            match event.event_type() {
                gdk4::EventType::ButtonRelease => {
                    let mut m = ed.model.borrow_mut();
                    if m.just_captured_mouse_btn == Some(btn) {
                        m.just_captured_mouse_btn = None;
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                gdk4::EventType::ButtonPress => {
                    if is_panel && btn == 1 {
                        return glib::Propagation::Proceed;
                    }
                    let token = match btn {
                        2 => "mouse:middle",
                        3 => "mouse:right",
                        8 => "mouse:x1",
                        9 => "mouse:x2",
                        _ => return glib::Propagation::Proceed,
                    };
                    let captured = {
                        let mut m = ed.model.borrow_mut();
                        let Some(slot) = m.capture_slot else {
                            return glib::Propagation::Proceed;
                        };
                        if let Some(item) = m.active_scheme_mut().controls.get_mut(slot.index()) {
                            set_slot_key(item, slot, token.to_string());
                        }
                        m.capture_slot = None;
                        m.just_captured_mouse_btn = Some(btn);
                        true
                    };
                    if captured {
                        ed.refresh_ui();
                        return glib::Propagation::Stop;
                    }
                    glib::Propagation::Proceed
                }
                _ => glib::Propagation::Proceed,
            }
        });
        widget.add_controller(ctrl);
    }

    fn wire_key_controller(&self, widget: &impl IsA<Widget>) {
        let keys = EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let ed = self.clone();
        let host = widget.clone().upcast::<Widget>();
        keys.connect_key_pressed(move |_, keyval, keycode, _| {
            if is_text_input_focused(&host) {
                return glib::Propagation::Proceed;
            }
            let canonical = gdk_event_to_canonical(keycode, keyval.into_glib());
            let (cap_slot, sel_idx) = {
                let m = ed.model.borrow();
                (m.capture_slot, m.selected_idx)
            };
            if let Some(slot) = cap_slot {
                let Some(token) = canonical else {
                    return glib::Propagation::Stop;
                };
                if token == "Escape" {
                    ed.model.borrow_mut().capture_slot = None;
                    ed.refresh_ui();
                    return glib::Propagation::Stop;
                }
                if token == "Delete" {
                    ed.delete_control(slot.index());
                    return glib::Propagation::Stop;
                }
                {
                    let mut m = ed.model.borrow_mut();
                    if let Some(item) = m.active_scheme_mut().controls.get_mut(slot.index()) {
                        set_slot_key(item, slot, token.to_string());
                    }
                    m.capture_slot = None;
                }
                ed.refresh_ui();
                return glib::Propagation::Stop;
            }
            if let Some(token) = canonical {
                if token == "Delete" {
                    if let Some(idx) = sel_idx {
                        ed.delete_control(idx);
                        return glib::Propagation::Stop;
                    }
                } else if token == "Escape" && sel_idx.is_some() {
                    ed.model.borrow_mut().selected_idx = None;
                    ed.refresh_ui();
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        widget.add_controller(keys);
    }

    fn wire_canvas_events(&self) {
        {
            let m_ref = Rc::clone(&self.model);
            let dups_ref = Rc::clone(&self.dup_keys);
            let vp_fn = Rc::clone(&self.viewport_geom);
            self.canvas.set_draw_func(move |_area, cr, w, h| {
                let mut vp = vp_fn();
                vp.surface_width = w as f64;
                vp.surface_height = h as f64;
                let m = m_ref.borrow();
                let dups = dups_ref.borrow();
                draw_editor_canvas(
                    cr,
                    &vp,
                    m.active_scheme(),
                    m.selected_idx,
                    m.capture_slot,
                    &dups,
                );
            });
        }

        // Hover coordinate readout for Script Editor.
        let motion = EventControllerMotion::new();
        {
            let ed = self.clone();
            motion.connect_motion(move |_, x, y| {
                let mut vp = (ed.viewport_geom)();
                vp.surface_width = ed.canvas.width() as f64;
                vp.surface_height = ed.canvas.height() as f64;
                let (nx, ny) = vp.surface_to_norm_clamped(x, y);
                ed.model.borrow_mut().hover_norm = (nx as f32, ny as f32);
                let locale = ed.state.lock().locale();
                ed.script_coords_label.set_text(&tr_fmt(
                    locale,
                    "keymap.script_coords",
                    &[
                        ("x", &format!("{nx:.2}")),
                        ("y", &format!("{ny:.2}")),
                    ],
                ));
            });
        }
        self.canvas.add_controller(motion);

        // Mouse button capture (MMB/RMB/MB4/MB5) when assigning a bind inline.
        self.wire_mouse_capture(&self.canvas, false);
        self.wire_mouse_capture(&self.panel, true);

        // Click / double-click to select, bind inline inside displayed button, or place new Tap.
        let click = GestureClick::new();
        click.set_button(0);
        {
            let ed = self.clone();
            click.connect_pressed(move |g, n_press, x, y| {
                ed.canvas.grab_focus();
                let mut vp = (ed.viewport_geom)();
                vp.surface_width = ed.canvas.width() as f64;
                vp.surface_height = ed.canvas.height() as f64;
                let (nx, ny) = vp.surface_to_norm_clamped(x, y);
                let btn = g.current_button();

                let (script_editing, prev_sel, prev_cap, slot_hit, ctrl_hit) = {
                    let mut m = ed.model.borrow_mut();
                    m.drag_moved = false;
                    (
                        m.script_edit_idx.is_some(),
                        m.selected_idx,
                        m.capture_slot,
                        hit_test_bind_slot(&m, &vp, x, y),
                        hit_test_control(&m, &vp, x, y),
                    )
                };

                if script_editing && btn == 3 {
                    let coord_str = format!("{nx:.2} {ny:.2}");
                    ed.script_view.buffer().insert_at_cursor(&coord_str);
                    return;
                }

                if btn == 3 {
                    if let Some(target) = ctrl_hit {
                        let idx = target_index(target);
                        {
                            let mut m = ed.model.borrow_mut();
                            m.selected_idx = Some(idx);
                            m.capture_slot = None;
                            m.was_already_selected_on_press = None;
                        }
                        ed.refresh_ui();
                        ed.rebuild_inspector(idx);
                        ed.inspector_popover.popup();
                    }
                    return;
                }

                if btn != 1 {
                    return;
                }

                // Double-click anywhere on a bind immediately enters inline key/mouse capture.
                if n_press == 2 {
                    let fallback_slot = ctrl_hit.and_then(|t| {
                        let idx = target_index(t);
                        let m = ed.model.borrow();
                        let item = m.active_scheme().controls.get(idx)?;
                        (!matches!(item.kind, ControlKind::Scroll { .. } | ControlKind::EdgeScroll { .. }))
                            .then_some(BindSlot::Primary(idx))
                    });
                    if let Some(slot) = slot_hit.or(fallback_slot) {
                        {
                            let mut m = ed.model.borrow_mut();
                            m.selected_idx = Some(slot.index());
                            m.capture_slot = Some(slot);
                            m.dragging = None;
                            m.drag_moved = false;
                            m.was_already_selected_on_press = None;
                        }
                        ed.refresh_ui();
                    }
                    return;
                }

                if slot_hit.is_none() && ctrl_hit.is_none() {
                    if prev_cap.is_some() {
                        let mut m = ed.model.borrow_mut();
                        m.capture_slot = None;
                        m.was_already_selected_on_press = None;
                        drop(m);
                        ed.refresh_ui();
                    } else {
                        ed.add_control_preset("tap", Some(Point2D::new(nx as f32, ny as f32)));
                        let new_sel = ed.model.borrow().selected_idx;
                        if let Some(idx) = new_sel {
                            ed.model.borrow_mut().capture_slot = Some(BindSlot::Primary(idx));
                            ed.refresh_ui();
                        }
                    }
                    return;
                }

                let idx = slot_hit
                    .map(BindSlot::index)
                    .or_else(|| ctrl_hit.map(target_index))
                    .unwrap_or(0);
                {
                    let mut m = ed.model.borrow_mut();
                    if prev_sel == Some(idx) && slot_hit.is_some() && prev_cap.is_none() {
                        m.was_already_selected_on_press = slot_hit;
                    } else {
                        m.was_already_selected_on_press = None;
                        if prev_cap.is_some() && prev_cap != slot_hit {
                            m.capture_slot = None;
                        }
                    }
                    m.selected_idx = Some(idx);
                }
                ed.refresh_ui();
            });
        }
        {
            let ed = self.clone();
            click.connect_released(move |g, n_press, _, _| {
                if g.current_button() != 1 || n_press != 1 {
                    return;
                }
                let start_cap = {
                    let mut m = ed.model.borrow_mut();
                    let pending = m.was_already_selected_on_press.take();
                    if !m.drag_moved {
                        if let Some(slot) = pending {
                            m.capture_slot = Some(slot);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if start_cap {
                    ed.refresh_ui();
                }
            });
        }
        self.canvas.add_controller(click);

        // Drag to reposition controls, resize handles, swipe endpoints, or composite markers.
        let drag = GestureDrag::new();
        {
            let ed = self.clone();
            drag.connect_drag_begin(move |_, x, y| {
                let mut vp = (ed.viewport_geom)();
                vp.surface_width = ed.canvas.width() as f64;
                vp.surface_height = ed.canvas.height() as f64;
                let mut m = ed.model.borrow_mut();
                m.drag_moved = false;
                if m.capture_slot.is_some() {
                    m.dragging = None;
                    return;
                }
                let target = hit_test_control(&m, &vp, x, y);
                m.dragging = target;
                if let Some(t) = target {
                    m.selected_idx = Some(target_index(t));
                }
            });
        }
        {
            let ed = self.clone();
            drag.connect_drag_update(move |g, ox, oy| {
                let Some((sx, sy)) = g.start_point() else {
                    return;
                };
                let target = {
                    let mut m = ed.model.borrow_mut();
                    let Some(t) = m.dragging else {
                        return;
                    };
                    if !m.drag_moved {
                        if ox.hypot(oy) < DRAG_THRESHOLD_PX {
                            return;
                        }
                        m.drag_moved = true;
                        m.was_already_selected_on_press = None;
                    }
                    t
                };
                let mut vp = (ed.viewport_geom)();
                vp.surface_width = ed.canvas.width() as f64;
                vp.surface_height = ed.canvas.height() as f64;
                let (nx, ny) = vp.surface_to_norm_clamped(sx + ox, sy + oy);
                let pt = Point2D::new(nx as f32, ny as f32);
                {
                    let mut m = ed.model.borrow_mut();
                    apply_drag_target(m.active_scheme_mut(), target, pt);
                }
                ed.canvas.queue_draw();
                let dirty = ed.model.borrow().is_dirty();
                ed.dirty_dot.set_visible(dirty);
            });
        }
        {
            let ed = self.clone();
            drag.connect_drag_end(move |_, _, _| {
                let was_drag = {
                    let mut m = ed.model.borrow_mut();
                    m.dragging = None;
                    m.drag_moved
                };
                if was_drag {
                    ed.refresh_ui();
                }
            });
        }
        self.canvas.add_controller(drag);

        // Layout-independent key capture + Delete + Escape across both canvas and panel.
        self.wire_key_controller(&self.canvas);
        self.wire_key_controller(&self.panel);
    }

    #[allow(clippy::too_many_arguments)]
    fn wire_panel_events(
        &self,
        close_btn: &Button,
        scheme_btn: &Button,
        new_scheme_btn: &Button,
        import_btn: &Button,
        export_btn: &Button,
        open_dir_btn: &Button,
        inspect_btn: &Button,
        insp_close: &Button,
        del_sel_btn: &Button,
        script_done_btn: &Button,
        reset_btn: &Button,
        discard_btn: &Button,
        save_btn: &Button,
    ) {
        {
            let ed = self.clone();
            close_btn.connect_clicked(move |_| ed.try_close());
        }
        {
            let ed = self.clone();
            scheme_btn.connect_clicked(move |_| {
                ed.rebuild_scheme_popover_list();
                ed.scheme_popover.popup();
            });
        }
        {
            let ed = self.clone();
            new_scheme_btn.connect_clicked(move |_| {
                let mut m = ed.model.borrow_mut();
                let n = m.scheme_file.schemes.len() + 1;
                let id = format!("scheme_{}", &Uuid::new_v4().to_string()[..6]);
                m.scheme_file.active_scheme_id = id.clone();
                m.scheme_file.schemes.push(ControlScheme {
                    id,
                    name: format!("Scheme {n}"),
                    origin: SchemeOrigin::User,
                    bookmarked: false,
                    keyboard_layout: "en-US".to_string(),
                    overlay_opacity: 0.65,
                    controls: Vec::new(),
                });
                drop(m);
                ed.scheme_popover.popdown();
                ed.refresh_ui();
            });
        }
        {
            let ed = self.clone();
            import_btn.connect_clicked(move |_| {
                let dlg = FileDialog::new();
                let filter = FileFilter::new();
                filter.add_pattern("*.json");
                filter.add_pattern("*.toml");
                let filters = gio::ListStore::new::<FileFilter>();
                filters.append(&filter);
                dlg.set_filters(Some(&filters));
                let ed_cb = ed.clone();
                let win = ed.panel.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                dlg.open(win.as_ref(), gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res {
                        if let Some(path) = file.path() {
                            let imported = ed_cb.state.lock().scheme_store.import_scheme(&path);
                            match imported {
                                Ok(sf) => {
                                    let mut m = ed_cb.model.borrow_mut();
                                    m.scheme_file.schemes.extend(sf.schemes);
                                    if let Some(last) = m.scheme_file.schemes.last() {
                                        m.scheme_file.active_scheme_id = last.id.clone();
                                    }
                                    drop(m);
                                    ed_cb.refresh_ui();
                                }
                                Err(err) => {
                                    ed_cb.state.lock().toast(err.to_string(), true);
                                }
                            }
                        }
                    }
                });
            });
        }
        {
            let ed = self.clone();
            export_btn.connect_clicked(move |_| {
                let dlg = FileDialog::new();
                dlg.set_initial_name(Some("qemuplay-controls.json"));
                let ed_cb = ed.clone();
                let win = ed.panel.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                dlg.save(win.as_ref(), gio::Cancellable::NONE, move |res| {
                    if let Ok(file) = res {
                        if let Some(path) = file.path() {
                            let sf = ed_cb.model.borrow().scheme_file.clone();
                            match ed_cb.state.lock().scheme_store.export_scheme(&sf, &path) {
                                Ok(()) => {
                                    let msg = tr_fmt(
                                        ed_cb.state.lock().locale(),
                                        "toast.exported_files",
                                        &[("count", "1")],
                                    );
                                    ed_cb.state.lock().toast(msg, false);
                                }
                                Err(err) => ed_cb.state.lock().toast(err.to_string(), true),
                            }
                        }
                    }
                });
            });
        }
        {
            let ed = self.clone();
            open_dir_btn.connect_clicked(move |_| {
                let dir = ed.state.lock().paths.keymaps_dir();
                let _ = std::fs::create_dir_all(&dir);
                if let Err(err) = open::that(&dir) {
                    warn!(?err, "failed to open keymaps folder");
                }
            });
        }
        {
            let ed = self.clone();
            self.key_capture_btn.connect_clicked(move |_| {
                {
                    let mut m = ed.model.borrow_mut();
                    if m.capture_slot.is_some() {
                        m.capture_slot = None;
                    } else if let Some(idx) = m.selected_idx {
                        m.capture_slot = Some(BindSlot::Primary(idx));
                    }
                }
                ed.refresh_ui();
                ed.canvas.grab_focus();
            });
        }
        {
            let ed = self.clone();
            inspect_btn.connect_clicked(move |_| {
                let sel = ed.model.borrow().selected_idx;
                if let Some(idx) = sel {
                    ed.rebuild_inspector(idx);
                    ed.inspector_popover.popup();
                }
            });
        }
        {
            let pop = self.inspector_popover.clone();
            insp_close.connect_clicked(move |_| pop.popdown());
        }
        {
            let ed = self.clone();
            del_sel_btn.connect_clicked(move |_| {
                // Copy index out before calling delete_control so RefCell borrow never overlaps.
                let sel = ed.model.borrow().selected_idx;
                if let Some(idx) = sel {
                    ed.delete_control(idx);
                }
            });
        }
        {
            let ed = self.clone();
            script_done_btn.connect_clicked(move |_| {
                ed.apply_script_editor();
            });
        }
        {
            let ed = self.clone();
            self.opacity_scale.connect_value_changed(move |sc| {
                if ed.syncing_opacity.get() {
                    return;
                }
                let val = crate::state::quantize_opacity(sc.value() as f32);
                ed.opacity_readout.set_text(&format!("{:.0}%", val * 100.0));
                if ed.state.lock().set_overlay_opacity_live(val) {
                    if let Some(prev) = ed.deferred_persist_source.borrow_mut().take() {
                        prev.remove();
                    }
                    let ed_flush = ed.clone();
                    let src_slot = Rc::clone(&ed.deferred_persist_source);
                    let id = glib::timeout_add_local_once(
                        std::time::Duration::from_millis(300),
                        move || {
                            src_slot.borrow_mut().take();
                            ed_flush.state.lock().flush_deferred_persist();
                        },
                    );
                    *ed.deferred_persist_source.borrow_mut() = Some(id);
                }
            });
        }
        {
            let ed = self.clone();
            reset_btn.connect_clicked(move |_| {
                let pkg = ed.model.borrow().scheme_file.package_id.clone();
                let fallback = load_builtin_profile(&pkg)
                    .and_then(Result::ok)
                    .unwrap_or_else(|| default_profile_fallback(&pkg));
                {
                    let mut m = ed.model.borrow_mut();
                    m.scheme_file = fallback;
                    m.selected_idx = None;
                }
                ed.refresh_ui();
            });
        }
        {
            let ed = self.clone();
            discard_btn.connect_clicked(move |_| {
                let orig = {
                    let m = ed.model.borrow();
                    serde_json::from_str::<ControlSchemeFile>(&m.saved_json).ok()
                };
                if let Some(sf) = orig {
                    let mut m = ed.model.borrow_mut();
                    m.scheme_file = sf;
                    m.selected_idx = None;
                }
                ed.status_label.set_visible(false);
                ed.refresh_ui();
            });
        }
        {
            let ed = self.clone();
            save_btn.connect_clicked(move |_| {
                ed.save_draft();
            });
        }
    }
}

/// Companion `280 px` docked Controls Guide drawer with read-only & inline rebinding tabs.
#[derive(Clone)]
pub struct ControlsGuideDrawer {
    pub root: GtkBox,
    list_box: GtkBox,
    scheme_dd: DropDown,
    edit_mode: Rc<Cell<bool>>,
    gamepad_filter: Rc<Cell<bool>>,
    draft_scheme: Rc<RefCell<ControlSchemeFile>>,
    state: AppState,
    footer_view: GtkBox,
    footer_edit: GtkBox,
}

impl ControlsGuideDrawer {
    pub fn new(state: AppState, on_close: impl Fn() + 'static) -> Self {
        let (scheme_file, locale) = {
            let st = state.lock();
            (st.active_scheme_file.clone(), st.locale())
        };
        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("qp-guide-drawer");
        root.set_size_request(280, -1);
        root.set_hexpand(false);
        root.set_vexpand(true);
        root.set_visible(false);

        let edit_mode = Rc::new(Cell::new(false));
        let gamepad_filter = Rc::new(Cell::new(false));
        let draft_scheme = Rc::new(RefCell::new(scheme_file.clone()));

        // Header (40 px) with Controls / Edit keys tabs + close button.
        let hdr = GtkBox::new(Orientation::Horizontal, 4);
        hdr.add_css_class("qp-dialog-header");
        let tab_view = ToggleButton::with_label(tr(locale, "guide.tab_controls"));
        let tab_edit = ToggleButton::with_label(tr(locale, "guide.tab_edit"));
        tab_edit.set_group(Some(&tab_view));
        tab_view.set_active(true);
        tab_view.add_css_class("qp-btn-ghost");
        tab_edit.add_css_class("qp-btn-ghost");
        tab_view.set_hexpand(true);
        tab_edit.set_hexpand(true);
        let close_btn = Button::new();
        close_btn.add_css_class("qp-win-btn");
        close_btn.set_child(Some(&icon_image("win-close", 14)));
        hdr.append(&tab_view);
        hdr.append(&tab_edit);
        hdr.append(&close_btn);
        root.append(&hdr);

        // Scheme dropdown + Keyboard/Gamepad toggle icons.
        let bar = GtkBox::new(Orientation::Horizontal, 6);
        bar.set_margin_start(10);
        bar.set_margin_end(10);
        bar.set_margin_top(8);
        bar.set_margin_bottom(6);
        let scheme_names: Vec<&str> = scheme_file.schemes.iter().map(|s| s.name.as_str()).collect();
        let scheme_dd = DropDown::new(Some(StringList::new(&scheme_names)), gtk4::Expression::NONE);
        scheme_dd.set_hexpand(true);
        let kbm_btn = ToggleButton::new();
        kbm_btn.set_child(Some(&icon_image("controls-editor", 16)));
        kbm_btn.set_active(true);
        kbm_btn.add_css_class("qp-btn-ghost");
        let pad_btn = ToggleButton::new();
        pad_btn.set_group(Some(&kbm_btn));
        pad_btn.set_child(Some(&icon_image("gamepad", 16)));
        pad_btn.add_css_class("qp-btn-ghost");
        bar.append(&scheme_dd);
        bar.append(&kbm_btn);
        bar.append(&pad_btn);
        root.append(&bar);

        let scroll = ScrolledWindow::new();
        scroll.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
        scroll.set_propagate_natural_width(false);
        scroll.set_vexpand(true);
        let list_box = GtkBox::new(Orientation::Vertical, 2);
        list_box.set_margin_start(10);
        list_box.set_margin_end(10);
        scroll.set_child(Some(&list_box));
        root.append(&scroll);

        let footer_view = GtkBox::new(Orientation::Horizontal, 6);
        footer_view.add_css_class("qp-settings-footer");
        let edit_btn = Button::with_label(tr(locale, "common.edit"));
        edit_btn.add_css_class("qp-btn-primary");
        edit_btn.set_hexpand(true);
        let reset_btn = Button::with_label(tr(locale, "common.reset"));
        reset_btn.add_css_class("qp-btn-secondary");
        footer_view.append(&reset_btn);
        footer_view.append(&edit_btn);

        let footer_edit = GtkBox::new(Orientation::Horizontal, 6);
        footer_edit.add_css_class("qp-settings-footer");
        footer_edit.set_visible(false);
        let cancel_btn = Button::with_label(tr(locale, "common.cancel"));
        cancel_btn.add_css_class("qp-btn-secondary");
        cancel_btn.set_hexpand(true);
        let save_btn = Button::with_label(tr(locale, "common.save"));
        save_btn.add_css_class("qp-btn-primary");
        save_btn.set_hexpand(true);
        footer_edit.append(&cancel_btn);
        footer_edit.append(&save_btn);

        root.append(&footer_view);
        root.append(&footer_edit);

        let drawer = Self {
            root,
            list_box,
            scheme_dd,
            edit_mode,
            gamepad_filter,
            draft_scheme,
            state,
            footer_view,
            footer_edit,
        };

        let on_close_rc = Rc::new(on_close);
        {
            let d = drawer.clone();
            let cb = Rc::clone(&on_close_rc);
            close_btn.connect_clicked(move |_| {
                d.root.set_visible(false);
                cb();
            });
        }
        {
            let d = drawer.clone();
            tab_view.connect_toggled(move |b| {
                if b.is_active() {
                    d.set_edit_mode(false);
                }
            });
        }
        {
            let d = drawer.clone();
            tab_edit.connect_toggled(move |b| {
                if b.is_active() {
                    d.set_edit_mode(true);
                }
            });
        }
        {
            let d = drawer.clone();
            let te = tab_edit.clone();
            edit_btn.connect_clicked(move |_| {
                te.set_active(true);
                d.set_edit_mode(true);
            });
        }
        {
            let d = drawer.clone();
            reset_btn.connect_clicked(move |_| {
                let pkg = d.draft_scheme.borrow().package_id.clone();
                let fallback = load_builtin_profile(&pkg)
                    .and_then(Result::ok)
                    .unwrap_or_else(|| default_profile_fallback(&pkg));
                let _ = d.state.lock().save_active_scheme_file(fallback.clone());
                *d.draft_scheme.borrow_mut() = fallback;
                d.refresh();
            });
        }
        {
            let d = drawer.clone();
            let tv = tab_view.clone();
            cancel_btn.connect_clicked(move |_| {
                let current = d.state.lock().active_scheme_file.clone();
                *d.draft_scheme.borrow_mut() = current;
                tv.set_active(true);
                d.set_edit_mode(false);
            });
        }
        {
            let d = drawer.clone();
            let tv = tab_view.clone();
            save_btn.connect_clicked(move |_| {
                let file = d.draft_scheme.borrow().clone();
                if let Err(err) = d.state.lock().save_active_scheme_file(file) {
                    d.state.lock().toast(err, true);
                } else {
                    let msg = d.state.lock().tr("common.saved").to_string();
                    d.state.lock().toast(msg, false);
                }
                tv.set_active(true);
                d.set_edit_mode(false);
            });
        }
        {
            let d = drawer.clone();
            kbm_btn.connect_toggled(move |b| {
                if b.is_active() {
                    d.gamepad_filter.set(false);
                    d.refresh();
                }
            });
        }
        {
            let d = drawer.clone();
            pad_btn.connect_toggled(move |b| {
                if b.is_active() {
                    d.gamepad_filter.set(true);
                    d.refresh();
                }
            });
        }
        {
            let d = drawer.clone();
            drawer.scheme_dd.connect_selected_notify(move |dd| {
                let idx = dd.selected() as usize;
                let sid = d
                    .draft_scheme
                    .borrow()
                    .schemes
                    .get(idx)
                    .map(|s| s.id.clone());
                if let Some(id) = sid {
                    d.draft_scheme.borrow_mut().active_scheme_id = id;
                    d.refresh();
                }
            });
        }

        drawer.refresh();
        drawer
    }

    pub fn sync_from_state(&self) {
        let sf = self.state.lock().active_scheme_file.clone();
        let names: Vec<&str> = sf.schemes.iter().map(|s| s.name.as_str()).collect();
        self.scheme_dd.set_model(Some(&StringList::new(&names)));
        if let Some(pos) = sf.schemes.iter().position(|s| s.id == sf.active_scheme_id) {
            self.scheme_dd.set_selected(pos as u32);
        }
        *self.draft_scheme.borrow_mut() = sf;
        self.refresh();
    }

    fn set_edit_mode(&self, editing: bool) {
        self.edit_mode.set(editing);
        self.footer_view.set_visible(!editing);
        self.footer_edit.set_visible(editing);
        self.refresh();
    }

    pub fn refresh(&self) {
        while let Some(child) = self.list_box.first_child() {
            self.list_box.remove(&child);
        }
        let locale = self.state.lock().locale();
        let sf = self.draft_scheme.borrow().clone();
        let Some(scheme) = sf.active_scheme().or_else(|| sf.schemes.first()) else {
            return;
        };
        let editing = self.edit_mode.get();
        let pad_only = self.gamepad_filter.get();

        let dups: HashSet<String> = find_duplicate_keys(scheme)
            .into_iter()
            .flat_map(|(_, ids)| ids)
            .collect();

        let mut grouped: BTreeMap<String, Vec<(usize, &ControlItem)>> = BTreeMap::new();
        for (idx, item) in scheme.controls.iter().enumerate() {
            let has_pad = item
                .bound_keys()
                .iter()
                .any(|k| k.to_ascii_lowercase().starts_with("gamepad:"));
            if pad_only && !has_pad {
                continue;
            }
            grouped.entry(item.category.clone()).or_default().push((idx, item));
        }

        if grouped.is_empty() {
            let empty = Label::new(Some(tr(locale, "guide.empty")));
            empty.add_css_class("qp-muted");
            empty.set_wrap(true);
            empty.set_margin_top(24);
            self.list_box.append(&empty);
            return;
        }

        for (cat, entries) in grouped {
            let cat_key = format!("keymap.cat.{cat}");
            let cat_label = tr(locale, &cat_key);
            let hdr = Label::new(Some(if cat_label.is_empty() { &cat } else { cat_label }));
            hdr.add_css_class("qp-section-heading");
            hdr.set_halign(Align::Start);
            hdr.set_margin_top(8);
            self.list_box.append(&hdr);

            for (row_i, (ctrl_idx, item)) in entries.into_iter().enumerate() {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.add_css_class(if row_i % 2 == 0 {
                    "qp-row-even"
                } else {
                    "qp-row-odd"
                });
                let desc = match locale {
                    Locale::EnUs if !item.label.en_us.is_empty() => item.label.en_us.clone(),
                    Locale::RuRu if !item.label.ru_ru.is_empty() => item.label.ru_ru.clone(),
                    _ => control_type_label(&item.kind, locale).to_string(),
                };
                let name_lbl = Label::new(Some(&desc));
                name_lbl.set_halign(Align::Start);
                name_lbl.set_hexpand(true);
                name_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                name_lbl.set_width_chars(1);
                row.append(&name_lbl);

                let binding_txt = item
                    .bound_keys()
                    .into_iter()
                    .find(|k| {
                        let is_p = k.to_ascii_lowercase().starts_with("gamepad:");
                        if pad_only { is_p } else { !is_p }
                    })
                    .unwrap_or_default();

                if editing {
                    let entry = Entry::new();
                    entry.add_css_class("qp-input");
                    entry.set_width_chars(8);
                    entry.set_text(&short_token(&binding_txt));
                    if dups.contains(&item.id) {
                        entry.add_css_class("qp-input-warning");
                        entry.set_tooltip_text(Some(tr(locale, "keymap.dup_key_warn")));
                    }
                    let d = self.clone();
                    let key_ctrl = EventControllerKey::new();
                    key_ctrl.connect_key_pressed(move |_, keyval, keycode, _| {
                        let Some(token) = gdk_event_to_canonical(keycode, keyval.into_glib()) else {
                            return glib::Propagation::Stop;
                        };
                        let mut sf_mut = d.draft_scheme.borrow_mut();
                        let active_id = sf_mut.active_scheme_id.clone();
                        if let Some(s) = sf_mut.schemes.iter_mut().find(|s| s.id == active_id) {
                            if let Some(c) = s.controls.get_mut(ctrl_idx) {
                                set_primary_key(&mut c.kind, token.to_string());
                            }
                        }
                        drop(sf_mut);
                        d.refresh();
                        glib::Propagation::Stop
                    });
                    entry.add_controller(key_ctrl);

                    let d_mouse = self.clone();
                    let mouse_ctrl = EventControllerLegacy::new();
                    mouse_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
                    mouse_ctrl.connect_event(move |_, event| {
                        if event.event_type() != gdk4::EventType::ButtonPress {
                            return glib::Propagation::Proceed;
                        }
                        let Some(btn_ev) = event.downcast_ref::<gdk4::ButtonEvent>() else {
                            return glib::Propagation::Proceed;
                        };
                        let token = match btn_ev.button() {
                            2 => "mouse:middle",
                            3 => "mouse:right",
                            8 => "mouse:x1",
                            9 => "mouse:x2",
                            _ => return glib::Propagation::Proceed,
                        };
                        let mut sf_mut = d_mouse.draft_scheme.borrow_mut();
                        let active_id = sf_mut.active_scheme_id.clone();
                        if let Some(s) = sf_mut.schemes.iter_mut().find(|s| s.id == active_id) {
                            if let Some(c) = s.controls.get_mut(ctrl_idx) {
                                set_primary_key(&mut c.kind, token.to_string());
                            }
                        }
                        drop(sf_mut);
                        d_mouse.refresh();
                        glib::Propagation::Stop
                    });
                    entry.add_controller(mouse_ctrl);
                    row.append(&entry);
                } else {
                    let badge = Label::new(Some(&if binding_txt.is_empty() {
                        tr(locale, "shortcut.unbound").to_string()
                    } else {
                        short_token(&binding_txt)
                    }));
                    badge.add_css_class("qp-key-badge");
                    if dups.contains(&item.id) {
                        badge.set_tooltip_text(Some(tr(locale, "keymap.dup_key_warn")));
                    }
                    row.append(&badge);
                }
                self.list_box.append(&row);
            }
        }
    }
}

fn labeled_row(label: &str, control: &impl IsA<Widget>) -> GtkBox {
    let row = GtkBox::new(Orientation::Horizontal, 8);
    let lbl = Label::new(Some(label));
    lbl.set_hexpand(true);
    lbl.set_halign(Align::Start);
    lbl.set_wrap(true);
    row.append(&lbl);
    row.append(control);
    row
}

fn control_type_label(kind: &ControlKind, locale: Locale) -> &'static str {
    let key = match kind {
        ControlKind::Tap { .. } => "keymap.widget.tap",
        ControlKind::RepeatedTap { .. } => "keymap.widget.repeated_tap",
        ControlKind::DPad { .. } => "keymap.widget.dpad",
        ControlKind::AimPanShoot { .. } => "keymap.widget.aim_pan_shoot",
        ControlKind::FreeLook { .. } => "keymap.widget.free_look",
        ControlKind::Swipe { .. } => "keymap.widget.swipe",
        ControlKind::Zoom { .. } => "keymap.widget.zoom",
        ControlKind::MobaDPad { .. } => "keymap.widget.moba_dpad",
        ControlKind::MobaSkillPad { .. } => "keymap.widget.moba_skill_pad",
        ControlKind::Rotate { .. } => "keymap.widget.rotate",
        ControlKind::EdgeScroll { .. } => "keymap.widget.edge_scroll",
        ControlKind::Scroll { .. } => "keymap.widget.scroll",
        ControlKind::Tilt { .. } => "keymap.widget.tilt",
        ControlKind::Script { .. } => "keymap.widget.script",
        ControlKind::GamepadBinding { .. } => "keymap.widget.gamepad_binding",
    };
    tr(locale, key)
}

fn is_text_input_focused(widget: &Widget) -> bool {
    let Some(root) = widget.root() else {
        return false;
    };
    let Some(focused) = gtk4::prelude::RootExt::focus(&root) else {
        return false;
    };
    focused.is::<Entry>()
        || focused.is::<TextView>()
        || focused.is::<SpinButton>()
        || focused.is::<gtk4::Text>()
}

fn get_slot_key(item: &ControlItem, slot: BindSlot) -> Option<String> {
    match slot {
        BindSlot::Primary(_) => match &item.kind {
            ControlKind::Tap { keys, .. }
            | ControlKind::RepeatedTap { keys, .. }
            | ControlKind::Swipe { keys, .. }
            | ControlKind::Script { keys, .. }
            | ControlKind::MobaSkillPad { keys, .. } => keys.first().cloned(),
            ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
                keys.up.first().cloned()
            }
            ControlKind::AimPanShoot { toggle_keys, .. } => toggle_keys.first().cloned(),
            ControlKind::FreeLook { hold_keys, .. } => hold_keys.first().cloned(),
            ControlKind::Zoom { keys_in, .. } => keys_in.first().cloned(),
            ControlKind::MobaDPad { move_keys, .. } => move_keys.first().cloned(),
            ControlKind::Rotate { keys_cw, .. } => keys_cw.first().cloned(),
            ControlKind::GamepadBinding { gamepad_button, .. } => Some(gamepad_button.clone()),
            ControlKind::EdgeScroll { .. } | ControlKind::Scroll { .. } => None,
        },
        BindSlot::DpadUp(_) => match &item.kind {
            ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
                keys.up.first().cloned()
            }
            _ => None,
        },
        BindSlot::DpadDown(_) => match &item.kind {
            ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
                keys.down.first().cloned()
            }
            _ => None,
        },
        BindSlot::DpadLeft(_) => match &item.kind {
            ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
                keys.left.first().cloned()
            }
            _ => None,
        },
        BindSlot::DpadRight(_) => match &item.kind {
            ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
                keys.right.first().cloned()
            }
            _ => None,
        },
        BindSlot::AimFire(_) => match &item.kind {
            ControlKind::AimPanShoot { fire: Some(f), .. } => f.keys.first().cloned(),
            _ => None,
        },
        BindSlot::AimFreeLook(_) => match &item.kind {
            ControlKind::AimPanShoot {
                free_look: Some(fl),
                ..
            } => fl.keys.first().cloned(),
            _ => None,
        },
        BindSlot::MobaCancel(_) => match &item.kind {
            ControlKind::MobaSkillPad {
                cancel: Some(cn), ..
            } => cn.keys.first().cloned(),
            _ => None,
        },
    }
}

fn set_first_key(v: &mut Vec<String>, key: String) {
    if v.is_empty() {
        v.push(key);
    } else {
        v[0] = key;
    }
}

fn set_slot_key(item: &mut ControlItem, slot: BindSlot, key: String) {
    match slot {
        BindSlot::Primary(_) => set_primary_key(&mut item.kind, key),
        BindSlot::DpadUp(_) => {
            if let ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } = &mut item.kind
            {
                set_first_key(&mut keys.up, key);
            }
        }
        BindSlot::DpadDown(_) => {
            if let ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } = &mut item.kind
            {
                set_first_key(&mut keys.down, key);
            }
        }
        BindSlot::DpadLeft(_) => {
            if let ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } = &mut item.kind
            {
                set_first_key(&mut keys.left, key);
            }
        }
        BindSlot::DpadRight(_) => {
            if let ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } = &mut item.kind
            {
                set_first_key(&mut keys.right, key);
            }
        }
        BindSlot::AimFire(_) => {
            if let ControlKind::AimPanShoot { fire: Some(f), .. } = &mut item.kind {
                set_first_key(&mut f.keys, key);
            }
        }
        BindSlot::AimFreeLook(_) => {
            if let ControlKind::AimPanShoot {
                free_look: Some(fl),
                ..
            } = &mut item.kind
            {
                set_first_key(&mut fl.keys, key);
            }
        }
        BindSlot::MobaCancel(_) => {
            if let ControlKind::MobaSkillPad {
                cancel: Some(cn), ..
            } = &mut item.kind
            {
                set_first_key(&mut cn.keys, key);
            }
        }
    }
}

fn set_primary_key(kind: &mut ControlKind, key: String) {
    match kind {
        ControlKind::Tap { keys, .. }
        | ControlKind::RepeatedTap { keys, .. }
        | ControlKind::Swipe { keys, .. }
        | ControlKind::Script { keys, .. }
        | ControlKind::MobaSkillPad { keys, .. } => set_first_key(keys, key),
        ControlKind::DPad { keys, .. } | ControlKind::Tilt { keys, .. } => {
            set_first_key(&mut keys.up, key);
        }
        ControlKind::AimPanShoot { toggle_keys, .. } => set_first_key(toggle_keys, key),
        ControlKind::FreeLook { hold_keys, .. } => set_first_key(hold_keys, key),
        ControlKind::Zoom { keys_in, .. } => set_first_key(keys_in, key),
        ControlKind::MobaDPad { move_keys, .. } => set_first_key(move_keys, key),
        ControlKind::Rotate { keys_cw, .. } => set_first_key(keys_cw, key),
        ControlKind::GamepadBinding { gamepad_button, .. } => *gamepad_button = key,
        ControlKind::EdgeScroll { .. } | ControlKind::Scroll { .. } => {}
    }
}

fn target_index(target: DragTarget) -> usize {
    match target {
        DragTarget::Anchor(i)
        | DragTarget::SwipeEnd(i)
        | DragTarget::Radius(i)
        | DragTarget::FireAnchor(i)
        | DragTarget::LookAnchor(i)
        | DragTarget::CancelAnchor(i)
        | DragTarget::HeroOrigin(i) => i,
    }
}

fn apply_drag_target(scheme: &mut ControlScheme, target: DragTarget, pt: Point2D) {
    let Some(item) = scheme.controls.get_mut(target_index(target)) else {
        return;
    };
    match target {
        DragTarget::Anchor(_) => match &mut item.kind {
            ControlKind::Tap { anchor, .. }
            | ControlKind::RepeatedTap { anchor, .. }
            | ControlKind::AimPanShoot { anchor, .. }
            | ControlKind::FreeLook { anchor, .. }
            | ControlKind::MobaSkillPad { anchor, .. }
            | ControlKind::Scroll { anchor, .. }
            | ControlKind::Tilt { anchor, .. }
            | ControlKind::Script { anchor, .. }
            | ControlKind::GamepadBinding { anchor, .. } => *anchor = pt,
            ControlKind::DPad { center, .. }
            | ControlKind::Zoom { center, .. }
            | ControlKind::MobaDPad { center, .. }
            | ControlKind::Rotate { center, .. }
            | ControlKind::EdgeScroll { center, .. } => *center = pt,
            ControlKind::Swipe { start, .. } => *start = pt,
        },
        DragTarget::SwipeEnd(_) => {
            if let ControlKind::Swipe { end, .. } = &mut item.kind {
                *end = pt;
            }
        }
        DragTarget::Radius(_) => match &mut item.kind {
            ControlKind::DPad { center, radius, .. }
            | ControlKind::MobaDPad { center, radius, .. }
            | ControlKind::Rotate { center, radius, .. } => {
                let dx = pt.x - center.x;
                let dy = pt.y - center.y;
                *radius = (dx * dx + dy * dy).sqrt().clamp(2.5, 45.0);
            }
            ControlKind::MobaSkillPad { anchor, radius, .. }
            | ControlKind::Tilt { anchor, radius, .. } => {
                let dx = pt.x - anchor.x;
                let dy = pt.y - anchor.y;
                *radius = (dx * dx + dy * dy).sqrt().clamp(2.5, 45.0);
            }
            ControlKind::Zoom {
                center, amplitude, ..
            } => {
                let dx = pt.x - center.x;
                let dy = pt.y - center.y;
                *amplitude = (dx * dx + dy * dy).sqrt().clamp(5.0, 60.0);
            }
            _ => {}
        },
        DragTarget::FireAnchor(_) => {
            if let ControlKind::AimPanShoot { fire: Some(f), .. } = &mut item.kind {
                f.anchor = Some(pt);
            }
        }
        DragTarget::LookAnchor(_) => {
            if let ControlKind::AimPanShoot {
                free_look: Some(fl),
                ..
            } = &mut item.kind
            {
                fl.anchor = Some(pt);
            }
        }
        DragTarget::CancelAnchor(_) => {
            if let ControlKind::MobaSkillPad {
                cancel: Some(cn), ..
            } = &mut item.kind
            {
                cn.anchor = Some(pt);
            }
        }
        DragTarget::HeroOrigin(_) => match &mut item.kind {
            ControlKind::MobaDPad { hero_origin, .. } => *hero_origin = pt,
            ControlKind::MobaSkillPad { hero_origin, .. } => *hero_origin = Some(pt),
            _ => {}
        },
    }
}

fn hit_test_control(m: &EditorModel, vp: &ViewportGeometry, x: f64, y: f64) -> Option<DragTarget> {
    let scheme = m.active_scheme();
    let content = vp.content_rect();
    for (idx, item) in scheme.controls.iter().enumerate().rev() {
        // Composite sub-markers and resize/end handles take priority.
        match &item.kind {
            ControlKind::Swipe { end, .. } => {
                let (ex, ey) = vp.norm_to_surface_px(
                    end.x.clamp(0.0, 100.0) as f64,
                    end.y.clamp(0.0, 100.0) as f64,
                );
                // Destination badge sits at `end`, so widen its drag zone to match the 20 px circle.
                if (x - ex).hypot(y - ey) <= 22.0 {
                    return Some(DragTarget::SwipeEnd(idx));
                }
            }
            ControlKind::AimPanShoot { fire, free_look, .. } => {
                if let Some(f) = fire {
                    if f.enabled {
                        if let Some(p) = f.anchor {
                            let (fx, fy) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - fx).hypot(y - fy) <= 16.0 {
                                return Some(DragTarget::FireAnchor(idx));
                            }
                        }
                    }
                }
                if let Some(fl) = free_look {
                    if fl.enabled {
                        if let Some(p) = fl.anchor {
                            let (lx, ly) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - lx).hypot(y - ly) <= 16.0 {
                                return Some(DragTarget::LookAnchor(idx));
                            }
                        }
                    }
                }
            }
            ControlKind::MobaSkillPad {
                cancel,
                hero_origin,
                anchor,
                radius,
                ..
            } => {
                if let Some(cn) = cancel {
                    if cn.enabled {
                        if let Some(p) = cn.anchor {
                            let (kx, ky) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - kx).hypot(y - ky) <= 16.0 {
                                return Some(DragTarget::CancelAnchor(idx));
                            }
                        }
                    }
                }
                if let Some(hp) = hero_origin {
                    let (hx, hy) = vp.norm_to_surface_px(hp.x as f64, hp.y as f64);
                    if (x - hx).hypot(y - hy) <= 14.0 {
                        return Some(DragTarget::HeroOrigin(idx));
                    }
                }
                let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
                let r = (*radius as f64 / 100.0) * content.width.min(content.height);
                if (x - (cx + r * 0.707)).hypot(y - (cy + r * 0.707)) <= 12.0 {
                    return Some(DragTarget::Radius(idx));
                }
            }
            ControlKind::MobaDPad {
                center,
                radius,
                hero_origin,
                ..
            } => {
                let (hx, hy) = vp.norm_to_surface_px(hero_origin.x as f64, hero_origin.y as f64);
                if (x - hx).hypot(y - hy) <= 14.0 {
                    return Some(DragTarget::HeroOrigin(idx));
                }
                let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
                let r = (*radius as f64 / 100.0) * content.width.min(content.height);
                if (x - (cx + r * 0.707)).hypot(y - (cy + r * 0.707)) <= 12.0 {
                    return Some(DragTarget::Radius(idx));
                }
            }
            ControlKind::DPad { center, radius, .. }
            | ControlKind::Rotate { center, radius, .. } => {
                let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
                let r = (*radius as f64 / 100.0) * content.width.min(content.height);
                if (x - (cx + r * 0.707)).hypot(y - (cy + r * 0.707)) <= 12.0 {
                    return Some(DragTarget::Radius(idx));
                }
            }
            ControlKind::Scroll { anchor, .. } => {
                let (ax, ay) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
                if (x - ax).abs() <= 24.0 && (y - (ay + 42.0)).abs() <= 14.0 {
                    return Some(DragTarget::Anchor(idx));
                }
            }
            _ => {}
        }

        let a = control_anchor(&item.kind);
        let (ax, ay) = vp.norm_to_surface_px(a.x as f64, a.y as f64);
        if (x - ax).hypot(y - ay) <= 24.0 {
            return Some(DragTarget::Anchor(idx));
        }
    }
    None
}

fn hit_test_bind_slot(m: &EditorModel, vp: &ViewportGeometry, x: f64, y: f64) -> Option<BindSlot> {
    let scheme = m.active_scheme();
    let content = vp.content_rect();
    for (idx, item) in scheme.controls.iter().enumerate().rev() {
        let a = control_anchor(&item.kind);
        let (cx, cy) = vp.norm_to_surface_px(a.x as f64, a.y as f64);
        match &item.kind {
            ControlKind::DPad { radius, .. } => {
                let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(34.0);
                let off = r * 0.68;
                if (x - cx).hypot(y - (cy - off)) <= 18.0 {
                    return Some(BindSlot::DpadUp(idx));
                }
                if (x - cx).hypot(y - (cy + off)) <= 18.0 {
                    return Some(BindSlot::DpadDown(idx));
                }
                if (x - (cx - off)).hypot(y - cy) <= 18.0 {
                    return Some(BindSlot::DpadLeft(idx));
                }
                if (x - (cx + off)).hypot(y - cy) <= 18.0 {
                    return Some(BindSlot::DpadRight(idx));
                }
            }
            ControlKind::AimPanShoot { fire, free_look, .. } => {
                if let Some(f) = fire {
                    if f.enabled {
                        if let Some(p) = f.anchor {
                            let (fx, fy) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - fx).hypot(y - fy) <= 20.0 {
                                return Some(BindSlot::AimFire(idx));
                            }
                        }
                    }
                }
                if let Some(fl) = free_look {
                    if fl.enabled {
                        if let Some(p) = fl.anchor {
                            let (lx, ly) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - lx).hypot(y - ly) <= 18.0 {
                                return Some(BindSlot::AimFreeLook(idx));
                            }
                        }
                    }
                }
                if (x - cx).hypot(y - (cy + 32.0)) <= 22.0 || (x - cx).hypot(y - cy) <= 24.0 {
                    return Some(BindSlot::Primary(idx));
                }
            }
            ControlKind::Swipe { end, .. } => {
                let (ex, ey) = vp.norm_to_surface_px(
                    end.x.clamp(0.0, 100.0) as f64,
                    end.y.clamp(0.0, 100.0) as f64,
                );
                if (x - ex).hypot(y - ey) <= 24.0 {
                    return Some(BindSlot::Primary(idx));
                }
            }
            ControlKind::MobaSkillPad { cancel, .. } => {
                if let Some(cn) = cancel {
                    if cn.enabled {
                        if let Some(p) = cn.anchor {
                            let (kx, ky) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if (x - kx).hypot(y - ky) <= 18.0 {
                                return Some(BindSlot::MobaCancel(idx));
                            }
                        }
                    }
                }
                if (x - cx).hypot(y - cy) <= 26.0 {
                    return Some(BindSlot::Primary(idx));
                }
            }
            ControlKind::Scroll { .. } | ControlKind::EdgeScroll { .. } => {}
            _ => {
                if (x - cx).hypot(y - cy) <= 26.0 {
                    return Some(BindSlot::Primary(idx));
                }
            }
        }
    }
    None
}

fn draw_editor_canvas(
    cr: &Context,
    vp: &ViewportGeometry,
    scheme: &ControlScheme,
    selected: Option<usize>,
    capture_slot: Option<BindSlot>,
    dups: &HashSet<String>,
) {
    // Dim scrim separating editor canvas from live game behind it.
    cr.new_path();
    cr.set_source_rgba(0.03, 0.04, 0.06, 0.42);
    cr.rectangle(0.0, 0.0, vp.surface_width, vp.surface_height);
    let _ = cr.fill();

    let content = vp.content_rect();
    for (idx, item) in scheme.controls.iter().enumerate() {
        cr.new_path();
        let is_sel = selected == Some(idx);
        let is_dup = dups.contains(&item.id);
        let anchor = control_anchor(&item.kind);
        let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);

        let (mut bx, mut by) = (cx, cy);
        let (r_opt, label) = match &item.kind {
            ControlKind::DPad { radius, keys, .. } => {
                let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(34.0);
                draw_dpad_compass(cr, cx, cy, r, is_sel, 1.0);
                let off = r * 0.68;
                let dir_pills = [
                    (BindSlot::DpadUp(idx), cx, cy - off, keys.up.first().map(String::as_str).unwrap_or("W")),
                    (BindSlot::DpadDown(idx), cx, cy + off, keys.down.first().map(String::as_str).unwrap_or("S")),
                    (BindSlot::DpadLeft(idx), cx - off, cy, keys.left.first().map(String::as_str).unwrap_or("A")),
                    (BindSlot::DpadRight(idx), cx + off, cy, keys.right.first().map(String::as_str).unwrap_or("D")),
                ];
                for (slot, px, py, raw_k) in dir_pills {
                    if capture_slot == Some(slot) {
                        draw_pill_capturing(cr, px, py, "...");
                    } else {
                        draw_pill_compact(cr, px, py, &short_token(raw_k), is_sel, 0.96);
                    }
                }
                draw_handle_dot(cr, cx + r * 0.707, cy + r * 0.707);
                if is_sel || is_dup {
                    draw_selection_ring(cr, cx, cy, r + 4.0, is_dup);
                }
                continue;
            }
            ControlKind::MobaDPad { radius, .. }
            | ControlKind::MobaSkillPad { radius, .. }
            | ControlKind::Rotate { radius, .. }
            | ControlKind::Tilt { radius, .. } => (
                Some((*radius as f64 / 100.0) * content.width.min(content.height)),
                item.bound_keys().into_iter().next().unwrap_or_else(|| "PAD".to_string()),
            ),
            ControlKind::Swipe { end, keys, .. } => {
                let (ex, ey) = vp.norm_to_surface_px(
                    end.x.clamp(0.0, 100.0) as f64,
                    end.y.clamp(0.0, 100.0) as f64,
                );
                let dx = ex - cx;
                let dy = ey - cy;
                let len = (dx * dx + dy * dy).sqrt();
                cr.new_path();
                cr.set_source_rgba(0.23, 0.56, 0.92, 0.90);
                cr.set_line_width(2.0);
                cr.set_line_cap(cairo::LineCap::Round);
                if len > 24.0 {
                    let ux = dx / len;
                    let uy = dy / len;
                    let tip_x = ex - ux * 20.0;
                    let tip_y = ey - uy * 20.0;
                    cr.move_to(cx, cy);
                    cr.line_to(tip_x, tip_y);
                    let _ = cr.stroke();
                    let ah = 8.0;
                    cr.new_path();
                    cr.move_to(tip_x, tip_y);
                    cr.line_to(tip_x - ux * ah - uy * ah * 0.5, tip_y - uy * ah + ux * ah * 0.5);
                    cr.move_to(tip_x, tip_y);
                    cr.line_to(tip_x - ux * ah + uy * ah * 0.5, tip_y - uy * ah - ux * ah * 0.5);
                    let _ = cr.stroke();
                } else {
                    cr.move_to(cx, cy);
                    cr.line_to(ex, ey);
                    let _ = cr.stroke();
                }
                draw_handle_dot(cr, cx, cy);
                bx = ex;
                by = ey;
                (None, keys.first().cloned().unwrap_or_else(|| "SWP".to_string()))
            }
            ControlKind::Scroll { .. } => {
                let wy = cy + 42.0;
                draw_pill_compact(cr, cx, wy, "SCR", is_sel, 0.95);
                if is_dup {
                    draw_selection_ring(cr, cx, wy, 18.0, true);
                }
                continue;
            }
            ControlKind::EdgeScroll { .. } => (None, "EDGE".to_string()),
            ControlKind::AimPanShoot {
                toggle_keys,
                fire,
                free_look,
                ..
            } => {
                draw_reticle(cr, cx, cy, 20.0, is_sel, 1.0);
                if let Some(f) = fire {
                    if f.enabled {
                        if let Some(p) = f.anchor {
                            let (fx, fy) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if is_sel {
                                cr.save().ok();
                                cr.new_path();
                                cr.set_dash(&[4.0, 4.0], 0.0);
                                cr.set_source_rgba(0.91, 0.60, 0.16, 0.55);
                                cr.set_line_width(1.2);
                                cr.move_to(cx, cy);
                                cr.line_to(fx, fy);
                                let _ = cr.stroke();
                                cr.new_path();
                                cr.restore().ok();
                            }
                            if capture_slot == Some(BindSlot::AimFire(idx)) {
                                draw_pill_capturing(cr, fx, fy, "...");
                            } else {
                                let ftag = f
                                    .keys
                                    .first()
                                    .map(|s| short_token(s))
                                    .unwrap_or_else(|| "LMB".to_string());
                                draw_pill_accent(cr, fx, fy, &ftag, false, (0.91, 0.60, 0.16), 0.98);
                            }
                        }
                    }
                }
                if let Some(fl) = free_look {
                    if fl.enabled {
                        if let Some(p) = fl.anchor {
                            let (lx, ly) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                            if capture_slot == Some(BindSlot::AimFreeLook(idx)) {
                                draw_pill_capturing(cr, lx, ly, "...");
                            } else {
                                let ltag = fl
                                    .keys
                                    .first()
                                    .map(|s| short_token(s))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "EYE".to_string());
                                draw_pill_compact(cr, lx, ly, &ltag, false, 0.96);
                            }
                        }
                    }
                }
                if capture_slot == Some(BindSlot::Primary(idx)) {
                    draw_pill_capturing(cr, cx, cy + 32.0, "...");
                } else {
                    let tkey = short_token(toggle_keys.first().map(String::as_str).unwrap_or("F1"));
                    draw_pill_compact(cr, cx, cy + 32.0, &tkey, is_sel, 0.98);
                }
                if is_dup {
                    draw_selection_ring(cr, cx, cy, 26.0, true);
                }
                continue;
            }
            _ => (
                None,
                item.bound_keys().into_iter().next().unwrap_or_default(),
            ),
        };

        if let Some(r) = r_opt {
            let rr = r.max(22.0);
            cr.new_path();
            cr.arc(cx, cy, rr, 0.0, std::f64::consts::TAU);
            cr.set_source_rgba(0.10, 0.14, 0.22, 0.36);
            let _ = cr.fill_preserve();
            if is_sel {
                cr.set_source_rgba(0.23, 0.56, 0.92, 0.95);
            } else {
                cr.set_source_rgba(0.95, 0.97, 1.0, 0.48);
            }
            cr.set_line_width(if is_sel { 2.0 } else { 1.3 });
            let _ = cr.stroke();
            cr.new_path();
            if matches!(
                item.kind,
                ControlKind::DPad { .. }
                    | ControlKind::MobaDPad { .. }
                    | ControlKind::MobaSkillPad { .. }
                    | ControlKind::Rotate { .. }
            ) {
                draw_handle_dot(cr, cx + rr * 0.707, cy + rr * 0.707);
            }
        }

        // Composite hero_origin / cancel markers for MOBA widgets.
        match &item.kind {
            ControlKind::MobaDPad { hero_origin, .. } => {
                let (hx, hy) = vp.norm_to_surface_px(hero_origin.x as f64, hero_origin.y as f64);
                draw_sub_marker(cr, hx, hy, "HERO");
            }
            ControlKind::MobaSkillPad {
                hero_origin,
                cancel,
                ..
            } => {
                if let Some(hp) = hero_origin {
                    let (hx, hy) = vp.norm_to_surface_px(hp.x as f64, hp.y as f64);
                    draw_sub_marker(cr, hx, hy, "HERO");
                }
                if let Some(cn) = cancel {
                    if cn.enabled {
                        if let Some(kp) = cn.anchor {
                            let (kx, ky) = vp.norm_to_surface_px(kp.x as f64, kp.y as f64);
                            if capture_slot == Some(BindSlot::MobaCancel(idx)) {
                                draw_pill_capturing(cr, kx, ky, "...");
                            } else {
                                let ktag = cn
                                    .keys
                                    .first()
                                    .map(|s| short_token(s))
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "X".to_string());
                                draw_sub_marker(cr, kx, ky, &ktag);
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        if capture_slot == Some(BindSlot::Primary(idx)) {
            draw_pill_capturing(cr, bx, by, "...");
            continue;
        }
        let text = {
            let formatted = short_token(&label);
            if formatted.is_empty() {
                "?".to_string()
            } else {
                formatted
            }
        };
        if is_dup {
            draw_pill_accent(cr, bx, by, &text, false, (0.91, 0.60, 0.16), 0.98);
        } else {
            draw_pill(cr, bx, by, &text, is_sel, 0.98);
        }
    }
    cr.new_path();
}

fn draw_selection_ring(cr: &Context, x: f64, y: f64, r: f64, is_dup: bool) {
    cr.new_path();
    cr.arc(x, y, r, 0.0, std::f64::consts::TAU);
    if is_dup {
        cr.set_source_rgba(0.91, 0.60, 0.16, 0.95);
    } else {
        cr.set_source_rgba(0.23, 0.56, 0.92, 0.92);
    }
    cr.set_line_width(2.0);
    let _ = cr.stroke();
    cr.new_path();
}

fn draw_handle_dot(cr: &Context, x: f64, y: f64) {
    cr.new_path();
    cr.arc(x, y, 6.0, 0.0, std::f64::consts::TAU);
    cr.set_source_rgba(0.23, 0.56, 0.92, 1.0);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
    cr.set_line_width(1.2);
    let _ = cr.stroke();
    cr.new_path();
}

fn draw_sub_marker(cr: &Context, x: f64, y: f64, tag: &str) {
    cr.new_path();
    draw_pill_accent(cr, x, y, tag, false, (0.91, 0.60, 0.16), 0.96);
    cr.new_path();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scheme_file() -> ControlSchemeFile {
        ControlSchemeFile {
            schema_version: qp_core::keymap::SCHEMA_VERSION,
            package_id: "com.test.ed".to_string(),
            unmapped_key_policy: qp_core::keymap::UnmappedKeyPolicy::Forward,
            active_scheme_id: "s1".to_string(),
            schemes: vec![ControlScheme {
                id: "s1".to_string(),
                name: "Test".to_string(),
                origin: SchemeOrigin::User,
                bookmarked: false,
                keyboard_layout: "en-US".to_string(),
                overlay_opacity: 0.7,
                controls: vec![
                    ControlItem {
                        id: "dpad1".to_string(),
                        category: "movement".to_string(),
                        label: LocalizedText::new("Move", "Ходьба"),
                        overlay: OverlayConfig::default(),
                        exclusive: ExclusiveConfig::default(),
                        note: None,
                        kind: ControlKind::DPad {
                            center: Point2D::new(20.0, 70.0),
                            radius: 10.0,
                            speed: 200.0,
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
                    },
                    ControlItem {
                        id: "aim1".to_string(),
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
                                anchor: Some(Point2D::new(85.0, 75.0)),
                                keys: vec!["mouse:left".to_string()],
                            }),
                            free_look: None,
                            ads_modifier: None,
                            gamepad_stick: None,
                            gamepad_sensitivity: 1.0,
                            auto_disable: false,
                        },
                    },
                    ControlItem {
                        id: "skill1".to_string(),
                        category: "combat".to_string(),
                        label: LocalizedText::new("Skill", "Навык"),
                        overlay: OverlayConfig::default(),
                        exclusive: ExclusiveConfig::default(),
                        note: None,
                        kind: ControlKind::MobaSkillPad {
                            anchor: Point2D::new(80.0, 40.0),
                            hero_origin: None,
                            radius: 8.0,
                            deadzone_radius: 0.5,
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
                                ..MobaCancelConfig::default()
                            }),
                        },
                    },
                ],
            }],
            gamepad_settings: Default::default(),
        }
    }

    #[test]
    fn bind_slot_get_set_hit_test_and_delete_while_capturing() {
        let sf = test_scheme_file();
        let saved_json = serde_json::to_string(&sf).expect("json");
        let model = RefCell::new(EditorModel {
            scheme_file: sf,
            saved_json,
            selected_idx: Some(1),
            dragging: None,
            drag_moved: false,
            was_already_selected_on_press: None,
            capture_slot: Some(BindSlot::AimFire(1)),
            just_captured_mouse_btn: None,
            script_edit_idx: None,
            hover_norm: (50.0, 50.0),
            inspector_tab_gamepad: false,
        });

        let vp = ViewportGeometry::new(1000, 1000);
        // Hit-test DpadLeft pill, AimFire pill, and MobaCancel pill.
        {
            let m = model.borrow();
            let r = (10.0f64 / 100.0) * 1000.0;
            let off = r * 0.68;
            assert_eq!(hit_test_bind_slot(&m, &vp, 200.0 - off, 700.0), Some(BindSlot::DpadLeft(0)));
            assert_eq!(hit_test_bind_slot(&m, &vp, 850.0, 750.0), Some(BindSlot::AimFire(1)));
            assert_eq!(hit_test_bind_slot(&m, &vp, 900.0, 200.0), Some(BindSlot::MobaCancel(2)));
        }

        // Assign MMB to AimFire and BracketRight to MobaCancel / DpadLeft.
        {
            let mut m = model.borrow_mut();
            set_slot_key(&mut m.active_scheme_mut().controls[0], BindSlot::DpadLeft(0), "BracketRight".to_string());
            set_slot_key(&mut m.active_scheme_mut().controls[1], BindSlot::AimFire(1), "mouse:middle".to_string());
            set_slot_key(&mut m.active_scheme_mut().controls[2], BindSlot::MobaCancel(2), "mouse:middle".to_string());
            assert_eq!(get_slot_key(&m.active_scheme().controls[0], BindSlot::DpadLeft(0)).as_deref(), Some("BracketRight"));
            assert_eq!(get_slot_key(&m.active_scheme().controls[1], BindSlot::AimFire(1)).as_deref(), Some("mouse:middle"));
            assert_eq!(get_slot_key(&m.active_scheme().controls[2], BindSlot::MobaCancel(2)).as_deref(), Some("mouse:middle"));
        }

        // Simulate trash-button click while capturing: read idx out before mutating.
        let sel = model.borrow().selected_idx;
        if let Some(idx) = sel {
            let mut m = model.borrow_mut();
            m.active_scheme_mut().controls.remove(idx);
            m.selected_idx = None;
            m.capture_slot = None;
            m.dragging = None;
            m.drag_moved = false;
            m.was_already_selected_on_press = None;
            m.script_edit_idx = None;
        }
        assert!(model.borrow().capture_slot.is_none());
        assert_eq!(model.borrow().active_scheme().controls.len(), 2);
    }
}
