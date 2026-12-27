//! Embedded SVG icons, theme-colored non-symbolic SVG staging, and GTK4 theme loading.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use gdk4::Display;
use gtk4::glib;
use gtk4::glib::object::ObjectExt;
use gtk4::prelude::WidgetExt;
use gtk4::{CssProvider, IconTheme, Image, STYLE_PROVIDER_PRIORITY_APPLICATION};
use qp_core::models::ThemeKind;
use tracing::warn;

const DARK_ICON_COLOR: &str = "#EAF2FB";
const LIGHT_ICON_COLOR: &str = "#1B212A";

static ACTIVE_THEME: AtomicU8 = AtomicU8::new(0);
static THEMED_ICONS_ROOT: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static BASE_GTK_ICON_THEME: OnceLock<Option<String>> = OnceLock::new();

thread_local! {
    static TRACKED_ICONS: RefCell<Vec<(glib::WeakRef<Image>, String)>> = const { RefCell::new(Vec::new()) };
}

const MONOCHROME_ICONS: &[&str] = &[
    "bell",
    "check",
    "controls-editor",
    "controls-switch-off",
    "controls-switch",
    "copy",
    "download",
    "edit",
    "error",
    "folder",
    "fullscreen-exit",
    "fullscreen",
    "gamepad",
    "guide",
    "info",
    "location",
    "lock-cursor",
    "macro",
    "media-folder",
    "menu",
    "more",
    "multi-instance",
    "nav-back",
    "nav-home",
    "nav-recent",
    "overlay-off",
    "overlay",
    "pause",
    "pin",
    "play",
    "plus",
    "record",
    "reset",
    "rotate",
    "screenshot",
    "search",
    "settings",
    "shake",
    "sidebar-collapse",
    "sidebar-expand",
    "stop",
    "sync",
    "tab-home",
    "trash",
    "upload",
    "volume-mute",
    "volume",
    "warning",
    "win-close",
    "win-max",
    "win-min",
    "win-restore",
];

fn theme_to_u8(kind: ThemeKind) -> u8 {
    match kind {
        ThemeKind::Dark => 0,
        ThemeKind::Light => 1,
    }
}

fn u8_to_theme(raw: u8) -> ThemeKind {
    if raw == 1 {
        ThemeKind::Light
    } else {
        ThemeKind::Dark
    }
}

fn active_theme() -> ThemeKind {
    u8_to_theme(ACTIVE_THEME.load(Ordering::Relaxed))
}

fn theme_subdir(kind: ThemeKind) -> &'static str {
    match kind {
        ThemeKind::Dark => "dark",
        ThemeKind::Light => "light",
    }
}

fn icon_fg_hex(kind: ThemeKind) -> &'static str {
    match kind {
        ThemeKind::Dark => DARK_ICON_COLOR,
        ThemeKind::Light => LIGHT_ICON_COLOR,
    }
}

fn recolor_svg(svg: &str, color_hex: &str) -> String {
    svg.replace("currentColor", color_hex)
}

fn themed_root_slot() -> &'static Mutex<Option<PathBuf>> {
    THEMED_ICONS_ROOT.get_or_init(|| Mutex::new(None))
}

fn themed_icon_path(name: &str, kind: ThemeKind) -> Option<PathBuf> {
    let root = themed_root_slot().lock().ok()?.clone()?;
    let candidate = root.join(theme_subdir(kind)).join(format!("{name}.svg"));
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn track_monochrome_image(image: &Image, name: &str) {
    let name_owned = name.to_string();
    TRACKED_ICONS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|(w, _)| w.upgrade().is_some());
        for (weak, existing_name) in list.iter_mut() {
            if weak.upgrade().as_ref() == Some(image) {
                *existing_name = name_owned;
                return;
            }
        }
        let weak = image.downgrade();
        list.push((weak, name_owned));
    });
}

fn untrack_image(image: &Image) {
    TRACKED_ICONS.with(|slot| {
        slot.borrow_mut()
            .retain(|(w, _)| match w.upgrade() {
                Some(live) => &live != image,
                None => false,
            });
    });
}

/// Updates every live monochrome `Image` widget to match `kind`'s staged SVG files.
pub fn refresh_icon_image_colors(kind: ThemeKind) {
    ACTIVE_THEME.store(theme_to_u8(kind), Ordering::Relaxed);
    TRACKED_ICONS.with(|slot| {
        let mut list = slot.borrow_mut();
        list.retain(|(weak, name)| {
            let Some(img) = weak.upgrade() else {
                return false;
            };
            if let Some(path) = themed_icon_path(name, kind) {
                img.set_from_file(Some(&path));
            }
            true
        });
    });
}

fn resolve_asset_subdir(subdir: &str) -> PathBuf {
    if let Some(env_dir) = std::env::var_os("QEMUPLAY_ASSETS_DIR").filter(|v| !v.is_empty()) {
        let cand = PathBuf::from(env_dir).join(subdir);
        if cand.is_dir() {
            return cand;
        }
    }
    if let Some(appdir) = std::env::var_os("APPDIR").filter(|v| !v.is_empty()) {
        let cand = PathBuf::from(appdir)
            .join("usr/share/qemuplay")
            .join(subdir);
        if cand.is_dir() {
            return cand;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            if let Some(parent) = exe_dir.parent() {
                let cand = parent.join("share/qemuplay").join(subdir);
                if cand.is_dir() {
                    return cand;
                }
            }
            let cand = exe_dir.join("assets").join(subdir);
            if cand.is_dir() {
                return cand;
            }
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest_dir.join("../../assets").join(subdir);
    if workspace.is_dir() {
        return workspace;
    }
    let cwd = PathBuf::from("assets").join(subdir);
    if cwd.is_dir() {
        return cwd;
    }
    PathBuf::from("/usr/share/qemuplay").join(subdir)
}

pub fn icons_dir() -> PathBuf {
    resolve_asset_subdir("icons")
}

pub fn themes_dir() -> PathBuf {
    resolve_asset_subdir("themes")
}

/// Returns the user-facing launcher executable path (preferring `$APPIMAGE` when running inside
/// an AppImage mount, so relaunches and `.desktop` shortcuts survive AppImage unmount).
pub fn launcher_executable() -> std::io::Result<PathBuf> {
    for key in ["APPIMAGE", "QEMUPLAY_LAUNCHER_EXE"] {
        if let Some(val) = std::env::var_os(key).filter(|v| !v.is_empty()) {
            let p = PathBuf::from(val);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    std::env::current_exe()
}

pub fn install_hicolor_app_icon() {
    let icons = icons_dir();
    let svg_disk = icons.join("qemuplay-dark.svg");
    let svg_bytes = std::fs::read(&svg_disk).unwrap_or_else(|_| {
        include_str!("../../../assets/icons/qemuplay-dark.svg")
            .as_bytes()
            .to_vec()
    });

    let Some(data_home) = qp_core::paths::AppPaths::from_xdg()
        .ok()
        .and_then(|p| p.data_dir.parent().map(Path::to_path_buf))
        .or_else(|| {
            std::env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    else {
        warn!("could not resolve XDG_DATA_HOME for hicolor app icon installation");
        return;
    };

    let apps_dir = data_home.join("icons/hicolor/scalable/apps");
    if let Err(err) = std::fs::create_dir_all(&apps_dir) {
        warn!(?err, dir = %apps_dir.display(), "failed to create hicolor icon directory");
        return;
    }

    for filename in ["qemuplay.svg", "io.github.qemuplay.QemuPlay.svg"] {
        let dst = apps_dir.join(filename);
        let up_to_date = std::fs::read(&dst)
            .map(|existing| existing == svg_bytes)
            .unwrap_or(false);
        if up_to_date {
            continue;
        }
        if let Err(err) = std::fs::write(&dst, &svg_bytes) {
            warn!(?err, path = %dst.display(), "failed to install hicolor app icon");
        }
    }

    let png_src_dir = icons.join("hicolor");
    for sz in [16u32, 24, 32, 48, 64, 128, 256, 512] {
        let src = png_src_dir.join(format!("QemuPlay-{sz}.png"));
        let Ok(bytes) = std::fs::read(&src) else {
            continue;
        };
        let sz_dir = data_home.join(format!("icons/hicolor/{sz}x{sz}/apps"));
        if let Err(err) = std::fs::create_dir_all(&sz_dir) {
            warn!(?err, dir = %sz_dir.display(), "failed to create hicolor png directory");
            continue;
        }
        for filename in ["qemuplay.png", "io.github.qemuplay.QemuPlay.png"] {
            let dst = sz_dir.join(filename);
            let up_to_date = std::fs::read(&dst)
                .map(|existing| existing == bytes)
                .unwrap_or(false);
            if up_to_date {
                continue;
            }
            if let Err(err) = std::fs::write(&dst, &bytes) {
                warn!(?err, path = %dst.display(), "failed to install hicolor png icon");
            }
        }
    }
}

/// Stages non-symbolic theme-colored `.svg` files under `cache_dir/themed-icons/{dark,light}`
/// so librsvg renders crisp `1.75px` strokes without GTK4's `-symbolic` fill override.
pub fn register_icon_theme(display: &Display, cache_dir: &Path) {
    let theme = IconTheme::for_display(display);
    let src_dir = icons_dir();
    if src_dir.is_dir() {
        theme.add_search_path(&src_dir);
    }

    let themed_root = cache_dir.join("themed-icons");
    for kind in [ThemeKind::Dark, ThemeKind::Light] {
        let out_dir = themed_root.join(theme_subdir(kind));
        if let Err(err) = std::fs::create_dir_all(&out_dir) {
            warn!(?err, dir = %out_dir.display(), "failed to create themed icon cache dir");
            continue;
        }
        let color = icon_fg_hex(kind);
        for name in MONOCHROME_ICONS {
            let src = src_dir.join(format!("{name}.svg"));
            let raw = match std::fs::read_to_string(&src) {
                Ok(content) => content,
                Err(_) => continue,
            };
            let recolored = recolor_svg(&raw, color);
            let dst = out_dir.join(format!("{name}.svg"));
            let up_to_date = std::fs::read_to_string(&dst)
                .map(|existing| existing == recolored)
                .unwrap_or(false);
            if up_to_date {
                continue;
            }
            if let Err(err) = std::fs::write(&dst, recolored.as_bytes()) {
                warn!(?err, path = %dst.display(), icon = name, "failed to write themed icon");
            }
        }
    }

    if let Ok(mut slot) = themed_root_slot().lock() {
        *slot = Some(themed_root);
    }
}

fn is_brand_icon(name: &str) -> bool {
    name == "qemuplay" || name.starts_with("qemuplay-")
}

fn load_icon_path(name: &str) -> Option<PathBuf> {
    if is_brand_icon(name) {
        let path = icons_dir().join(format!("{name}.svg"));
        return path.is_file().then_some(path);
    }
    if MONOCHROME_ICONS.contains(&name) {
        if let Some(themed) = themed_icon_path(name, active_theme()) {
            return Some(themed);
        }
    }
    let path = icons_dir().join(format!("{name}.svg"));
    path.is_file().then_some(path)
}

pub fn icon_image(name: &str, size_px: i32) -> Image {
    let img = if let Some(path) = load_icon_path(name) {
        Image::from_file(&path)
    } else {
        Image::from_icon_name(name)
    };
    if !is_brand_icon(name) && MONOCHROME_ICONS.contains(&name) {
        track_monochrome_image(&img, name);
    }
    img.set_pixel_size(size_px);
    img.add_css_class("qp-icon");
    img
}

pub fn set_button_icon(image: &Image, name: &str) {
    if let Some(path) = load_icon_path(name) {
        image.set_from_file(Some(&path));
    } else {
        image.set_icon_name(Some(name));
    }
    if !is_brand_icon(name) && MONOCHROME_ICONS.contains(&name) {
        track_monochrome_image(image, name);
    } else {
        untrack_image(image);
    }
}

pub fn load_theme_css(kind: ThemeKind) -> String {
    let filename = kind.css_filename();
    let disk_path = themes_dir().join(filename);
    if let Ok(contents) = std::fs::read_to_string(&disk_path) {
        return contents;
    }
    match kind {
        ThemeKind::Dark => include_str!("../../../assets/themes/dark.css").to_string(),
        ThemeKind::Light => include_str!("../../../assets/themes/light.css").to_string(),
    }
}

pub fn apply_theme(display: &Display, provider: &CssProvider, kind: ThemeKind) {
    let settings = gtk4::Settings::for_display(display);
    settings.set_gtk_application_prefer_dark_theme(matches!(kind, ThemeKind::Dark));
    let base_icon_theme = BASE_GTK_ICON_THEME
        .get_or_init(|| settings.gtk_icon_theme_name().map(|s| s.to_string()));
    match kind {
        ThemeKind::Light => {
            if let Some(orig) = base_icon_theme.as_deref() {
                if orig.len() > 5 && orig[orig.len() - 5..].eq_ignore_ascii_case("-dark") {
                    let trimmed = &orig[..orig.len() - 5];
                    if Path::new("/usr/share/icons").join(trimmed).is_dir() {
                        settings.set_gtk_icon_theme_name(Some(trimmed));
                    }
                }
            }
        }
        ThemeKind::Dark => {
            if let Some(orig) = base_icon_theme.as_deref() {
                settings.set_gtk_icon_theme_name(Some(orig));
            }
        }
    }

    let css = load_theme_css(kind);
    provider.load_from_string(&css);
    gtk4::style_context_add_provider_for_display(
        display,
        provider,
        STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    refresh_icon_image_colors(kind);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recolor_svg_replaces_current_color_only() {
        let src = r#"<svg fill="none" stroke="currentColor"><circle fill="currentColor" stroke="none"/></svg>"#;
        let dark = recolor_svg(src, DARK_ICON_COLOR);
        assert!(!dark.contains("currentColor"));
        assert!(dark.contains("stroke=\"#EAF2FB\""));
        assert!(dark.contains("fill=\"#EAF2FB\""));

        let light = recolor_svg(src, LIGHT_ICON_COLOR);
        assert!(light.contains("stroke=\"#1B212A\""));
        assert!(light.contains("fill=\"#1B212A\""));

        let brand = include_str!("../../../assets/icons/qemuplay.svg");
        assert_eq!(recolor_svg(brand, DARK_ICON_COLOR), brand);
    }
}
