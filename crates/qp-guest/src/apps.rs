//! Installed Android app enumeration, APK icon extraction/caching, launch/stop/uninstall
//! helpers, and freedesktop `.desktop` shortcut generation.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use qp_core::config::write_atomic;
use qp_core::models::{AppEntry, AppInstallState, InstanceId};
use qp_core::paths::{sanitize_filename, AppPaths};
use zip::ZipArchive;

use crate::adb::AdbClient;
use crate::apk_meta::extract_apk_label_from_zip;
use crate::{validate_package_id, GuestError, GuestResult};

const APP_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const ICON_PULL_TIMEOUT: Duration = Duration::from_secs(60);
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_ICON_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DesktopShortcutOptions {
    pub package_id: String,
    pub label: String,
    pub instance_id: InstanceId,
    pub icon_path: Option<PathBuf>,
    pub executable: PathBuf,
}

fn load_cached_labels(paths: &AppPaths) -> BTreeMap<String, String> {
    let file = paths.icons_dir().join("app_labels.json");
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_cached_labels(paths: &AppPaths, labels: &BTreeMap<String, String>) {
    let file = paths.icons_dir().join("app_labels.json");
    if let Ok(json) = serde_json::to_vec_pretty(labels) {
        if let Err(err) = write_atomic(&file, &json) {
            tracing::debug!(?err, "failed to persist app_labels.json");
        }
    }
}

/// Enumerates installed Android packages (user apps and optionally launchable system apps).
pub fn list_installed_apps(
    adb: &AdbClient,
    paths: &AppPaths,
    include_system: bool,
) -> GuestResult<Vec<AppEntry>> {
    let mut entries = Vec::new();
    let mut label_cache = load_cached_labels(paths);
    let mut labels_dirty = false;

    let user_out = adb.shell_timeout(&["pm", "list", "packages", "-3", "-f"], APP_CMD_TIMEOUT)?;
    collect_packages(
        adb,
        paths,
        &user_out,
        false,
        &mut label_cache,
        &mut labels_dirty,
        &mut entries,
    );

    if include_system {
        let sys_out = adb.shell_timeout(&["pm", "list", "packages", "-s", "-f"], APP_CMD_TIMEOUT)?;
        collect_packages(
            adb,
            paths,
            &sys_out,
            true,
            &mut label_cache,
            &mut labels_dirty,
            &mut entries,
        );
    }

    if labels_dirty {
        save_cached_labels(paths, &label_cache);
    }

    entries.sort_by(|a, b| {
        a.is_system
            .cmp(&b.is_system)
            .then_with(|| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()))
    });
    Ok(entries)
}

fn collect_packages(
    adb: &AdbClient,
    paths: &AppPaths,
    pm_output: &str,
    is_system: bool,
    label_cache: &mut BTreeMap<String, String>,
    labels_dirty: &mut bool,
    out: &mut Vec<AppEntry>,
) {
    for (remote_apk, package_id) in parse_pm_list_packages(pm_output) {
        let launch_activity = resolve_launcher_activity(adb, &package_id);
        if is_system && launch_activity.is_none() {
            continue;
        }
        let icon_file = paths.app_icon_file(&package_id);
        let has_icon = icon_file.is_file();
        let cached_label = label_cache.get(&package_id).cloned();

        let (icon_path, resolved_label) = if !is_system && (!has_icon || cached_label.is_none()) {
            match cache_app_metadata_from_guest(adb, paths, &package_id, &remote_apk) {
                Ok((icon_opt, lbl_opt)) => {
                    if let Some(ref lbl) = lbl_opt {
                        label_cache.insert(package_id.clone(), lbl.clone());
                        *labels_dirty = true;
                    }
                    (
                        icon_opt.or_else(|| has_icon.then_some(icon_file)),
                        lbl_opt.or(cached_label),
                    )
                }
                Err(err) => {
                    tracing::debug!(?err, package_id, "failed to extract guest app metadata");
                    (has_icon.then_some(icon_file), cached_label)
                }
            }
        } else {
            (has_icon.then_some(icon_file), cached_label)
        };

        let (version_name, version_code) = query_package_version(adb, &package_id);
        let label = resolved_label.unwrap_or_else(|| default_label_from_package(&package_id));
        out.push(AppEntry {
            package_id,
            label,
            version_name,
            version_code,
            launch_activity,
            is_system,
            icon_path,
            install_state: AppInstallState::Installed,
            has_notification: false,
            requires_gles3: false,
        });
    }
}

/// Parses `pm list packages -f` output into `(remote_apk_path, package_id)` pairs.
pub fn parse_pm_list_packages(output: &str) -> Vec<(String, String)> {
    let mut packages = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("package:") else {
            continue;
        };
        let Some((apk_path, pkg_id)) = rest.rsplit_once('=') else {
            continue;
        };
        let pkg = pkg_id.trim();
        let apk = apk_path.trim();
        if !apk.is_empty() && validate_package_id(pkg).is_ok() {
            packages.push((apk.to_string(), pkg.to_string()));
        }
    }
    packages
}

/// Extracts the best PNG launcher icon from an APK archive without pulling external tools.
/// Returns `Ok(None)` when no valid PNG icon is present (for example WebP-only adaptive icons).
pub fn extract_apk_icon_from_zip(apk_path: &Path) -> GuestResult<Option<Vec<u8>>> {
    let file = File::open(apk_path).map_err(|source| GuestError::io_path(apk_path, source))?;
    let mut archive = ZipArchive::new(file)?;

    let mut best: Option<(i64, Vec<u8>)> = None;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        let name = entry.name().to_ascii_lowercase();
        if !name.starts_with("res/") || !name.ends_with(".png") || name.ends_with(".9.png") {
            continue;
        }
        let base_score = score_icon_path(&name);
        if base_score <= 0 || entry.size() > MAX_ICON_BYTES as u64 {
            continue;
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry
            .read_to_end(&mut bytes)
            .map_err(GuestError::io)?;
        let Some((w, h)) = parse_png_ihdr_dims(&bytes) else {
            continue;
        };
        let area_score = (w as i64).saturating_mul(h as i64).min(512 * 512) / 64;
        let square_bonus = if w == h { 100 } else { -100 };
        let total_score = base_score + area_score + square_bonus;

        if best.as_ref().is_none_or(|(score, _)| total_score > *score) {
            best = Some((total_score, bytes));
        }
    }

    Ok(best.map(|(_, bytes)| bytes))
}

/// Pulls `remote_apk_path` once to a temporary directory, caches its PNG icon into
/// `~/.local/share/qemuplay/icons/<pkg>.png`, and extracts its human-readable display label.
pub fn cache_app_metadata_from_guest(
    adb: &AdbClient,
    paths: &AppPaths,
    package_id: &str,
    remote_apk_path: &str,
) -> GuestResult<(Option<PathBuf>, Option<String>)> {
    validate_package_id(package_id)?;
    let temp = tempfile::Builder::new()
        .prefix("qemuplay-icon-")
        .tempdir()
        .map_err(GuestError::io)?;
    let local_apk = temp.path().join("base.apk");
    adb.pull(remote_apk_path, &local_apk, ICON_PULL_TIMEOUT)?;
    let icon_path = paths.app_icon_file(package_id);
    let saved_icon = if icon_path.is_file() {
        Some(icon_path)
    } else if let Some(png_bytes) = extract_apk_icon_from_zip(&local_apk)? {
        write_atomic(&icon_path, &png_bytes)?;
        Some(icon_path)
    } else {
        None
    };
    let label = extract_apk_label_from_zip(&local_apk, None);
    Ok((saved_icon, label))
}

/// Pulls `remote_apk_path` to a temporary directory, extracts its icon PNG, and saves it
/// atomically into `~/.local/share/qemuplay/icons/<pkg>.png`.
pub fn cache_app_icon_from_guest(
    adb: &AdbClient,
    paths: &AppPaths,
    package_id: &str,
    remote_apk_path: &str,
) -> GuestResult<Option<PathBuf>> {
    Ok(cache_app_metadata_from_guest(adb, paths, package_id, remote_apk_path)?.0)
}

/// Launches an app by explicit component name if known, or via `monkey` launcher intent.
pub fn launch_app(
    adb: &AdbClient,
    package_id: &str,
    launch_activity: Option<&str>,
) -> GuestResult<()> {
    validate_package_id(package_id)?;
    if let Some(activity) = launch_activity.filter(|s| !s.trim().is_empty()) {
        if !activity.contains('/') || activity.contains('\0') {
            return Err(GuestError::InvalidPackageId {
                package_id: activity.to_string(),
            });
        }
        adb.shell_timeout(&["am", "start", "-n", activity], APP_CMD_TIMEOUT)?;
        return Ok(());
    }
    adb.shell_timeout(
        &[
            "monkey",
            "-p",
            package_id,
            "-c",
            "android.intent.category.LAUNCHER",
            "1",
        ],
        APP_CMD_TIMEOUT,
    )?;
    Ok(())
}

pub fn stop_app(adb: &AdbClient, package_id: &str) -> GuestResult<()> {
    validate_package_id(package_id)?;
    adb.shell_timeout(&["am", "force-stop", package_id], APP_CMD_TIMEOUT)?;
    Ok(())
}

pub fn clear_app_data(adb: &AdbClient, package_id: &str) -> GuestResult<()> {
    validate_package_id(package_id)?;
    adb.shell_timeout(&["pm", "clear", package_id], APP_CMD_TIMEOUT)?;
    Ok(())
}

/// Uninstalls a user app and cleans up its cached icon and desktop shortcut. Refuses to remove
/// system apps to prevent breaking the guest image.
pub fn uninstall_app(
    adb: &AdbClient,
    package_id: &str,
    is_system: bool,
    paths: Option<&AppPaths>,
    applications_dir: Option<&Path>,
) -> GuestResult<()> {
    validate_package_id(package_id)?;
    if is_system {
        return Err(GuestError::SystemAppProtected {
            package_id: package_id.to_string(),
        });
    }
    let out = adb.shell_timeout(&["pm", "uninstall", package_id], APP_CMD_TIMEOUT)?;
    if !out.to_ascii_lowercase().contains("success") {
        return Err(GuestError::AdbCommandFailed {
            operation: "pm-uninstall",
            code: Some(0),
            detail: out,
        });
    }
    if let Some(app_paths) = paths {
        let icon = app_paths.app_icon_file(package_id);
        if icon.exists() {
            if let Err(err) = fs::remove_file(&icon) {
                tracing::debug!(?err, path = %icon.display(), "failed to remove cached app icon");
            }
        }
    }
    if let Some(apps_dir) = applications_dir {
        if let Err(err) = remove_desktop_shortcut(apps_dir, package_id) {
            tracing::debug!(?err, package_id, "failed to remove desktop shortcut");
        }
    }
    Ok(())
}

/// Formats a freedesktop.org `.desktop` entry with proper string and `Exec` escaping.
pub fn format_desktop_entry(opts: &DesktopShortcutOptions) -> GuestResult<String> {
    validate_package_id(&opts.package_id)?;
    Ok(desktop_entry(
        &opts.executable,
        &opts.instance_id,
        &opts.label,
        opts.icon_path.as_deref(),
        Some(&opts.package_id),
    ))
}

fn desktop_entry(
    executable: &Path,
    instance: &InstanceId,
    label: &str,
    icon: Option<&Path>,
    package: Option<&str>,
) -> String {
    let action = match package {
        Some(pkg) => format!("--launch {}", escape_desktop_exec_arg(pkg)),
        None => "--start".to_string(),
    };
    let exe = escape_desktop_exec_arg(&executable.to_string_lossy());
    let exec_line = escape_desktop_string(&format!("{exe} --instance {instance} {action}"));
    let icon_line = icon
        .map(|p| escape_desktop_string(&p.to_string_lossy()))
        .unwrap_or_else(|| "qemuplay".to_string());
    let name_line = escape_desktop_string(label.trim());

    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name={name_line}\n\
         Exec={exec_line}\n\
         Icon={icon_line}\n\
         Terminal=false\n\
         Categories=Game;Emulator;\n\
         StartupNotify=true\n"
    )
}

/// Publish an executable launcher without leaving config-style .bak files on the desktop.
pub fn write_instance_shortcut(
    desktop: &Path,
    executable: &Path,
    instance: &InstanceId,
    name: &str,
) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let label = format!("QemuPlay — {name}");
    let content = desktop_entry(executable, instance, &label, None, None);
    let dest = desktop.join(format!("qemuplay-instance-{instance}.desktop"));
    fs::create_dir_all(desktop)?;
    let mut tmp = tempfile::NamedTempFile::new_in(desktop)?;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().set_permissions(fs::Permissions::from_mode(0o755))?;
    tmp.persist(&dest)?;
    Ok(dest)
}

/// Writes `~/.local/share/applications/qemuplay-<pkg>.desktop` atomically.
pub fn write_desktop_shortcut(
    applications_dir: &Path,
    opts: &DesktopShortcutOptions,
) -> GuestResult<PathBuf> {
    let content = format_desktop_entry(opts)?;
    let filename = format!("qemuplay-{}.desktop", sanitize_filename(&opts.package_id));
    let dest = applications_dir.join(filename);
    write_atomic(&dest, content.as_bytes())?;
    Ok(dest)
}

pub fn remove_desktop_shortcut(applications_dir: &Path, package_id: &str) -> GuestResult<bool> {
    validate_package_id(package_id)?;
    let path = applications_dir.join(format!("qemuplay-{}.desktop", sanitize_filename(package_id)));
    if !path.exists() {
        return Ok(false);
    }
    fs::remove_file(&path).map_err(|source| GuestError::io_path(&path, source))?;
    Ok(true)
}

/// Resolves `$XDG_DATA_HOME/applications` or falls back to `$HOME/.local/share/applications`.
pub fn default_applications_dir() -> GuestResult<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("applications"));
        }
    }
    let home = std::env::var_os("HOME").ok_or_else(|| GuestError::InvalidPath {
        path: PathBuf::from("$HOME"),
        reason: "neither XDG_DATA_HOME nor HOME is set".to_string(),
    })?;
    Ok(PathBuf::from(home).join(".local/share/applications"))
}

fn resolve_launcher_activity(adb: &AdbClient, package_id: &str) -> Option<String> {
    let out = adb
        .shell_timeout(
            &["cmd", "package", "resolve-activity", "--brief", package_id],
            APP_CMD_TIMEOUT,
        )
        .ok()?;
    out.lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with(package_id) && line.contains('/'))
        .map(ToString::to_string)
}

fn query_package_version(adb: &AdbClient, package_id: &str) -> (String, u64) {
    let Ok(out) = adb.shell_timeout(&["dumpsys", "package", package_id], APP_CMD_TIMEOUT) else {
        return (String::new(), 0);
    };
    parse_package_version(&out)
}

fn parse_package_version(dumpsys: &str) -> (String, u64) {
    let mut version_name = String::new();
    let mut version_code = 0u64;
    for line in dumpsys.lines() {
        let trimmed = line.trim();
        if version_name.is_empty() {
            if let Some(val) = trimmed.strip_prefix("versionName=") {
                version_name = val.trim().to_string();
            }
        }
        if version_code == 0 {
            if let Some(val) = trimmed.strip_prefix("versionCode=") {
                if let Some(token) = val.split_whitespace().next() {
                    version_code = token.parse::<u64>().unwrap_or(0);
                }
            }
        }
        if !version_name.is_empty() && version_code != 0 {
            break;
        }
    }
    (version_name, version_code)
}

fn default_label_from_package(package_id: &str) -> String {
    let raw = package_id
        .rsplit('.')
        .next()
        .unwrap_or(package_id)
        .replace('_', " ");
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => raw,
    }
}

fn score_icon_path(lower_path: &str) -> i64 {
    let is_launcher = lower_path.contains("ic_launcher")
        || lower_path.contains("app_icon")
        || lower_path.contains("/icon.png")
        || lower_path.contains("launcher");
    if !is_launcher {
        return 0;
    }
    let mut score = 100;
    if lower_path.contains("ic_launcher.png") {
        score += 400;
    } else if lower_path.contains("ic_launcher") {
        score += 250;
    }
    if lower_path.contains("mipmap-") {
        score += 200;
    } else if lower_path.contains("drawable-") {
        score += 100;
    }
    if lower_path.contains("xxxhdpi") {
        score += 180;
    } else if lower_path.contains("xxhdpi") {
        score += 150;
    } else if lower_path.contains("xhdpi") {
        score += 120;
    } else if lower_path.contains("hdpi") {
        score += 90;
    } else if lower_path.contains("mdpi") {
        score += 60;
    }
    if lower_path.contains("background")
        || lower_path.contains("foreground")
        || lower_path.contains("monochrome")
    {
        score -= 220;
    }
    if lower_path.contains("round") {
        score -= 40;
    }
    score
}

fn parse_png_ihdr_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes[..8] != PNG_SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn escape_desktop_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_desktop_exec_arg(arg: &str) -> String {
    let doubled = arg.replace('%', "%%");
    let needs_quotes = doubled.is_empty()
        || doubled.chars().any(|c| {
            matches!(
                c,
                ' ' | '\t'
                    | '\n'
                    | '"'
                    | '\''
                    | '\\'
                    | '>'
                    | '<'
                    | '~'
                    | '|'
                    | '&'
                    | ';'
                    | '$'
                    | '*'
                    | '?'
                    | '#'
                    | '('
                    | ')'
                    | '`'
            )
        });
    if !needs_quotes {
        return doubled;
    }
    let mut out = String::with_capacity(doubled.len() + 2);
    out.push('"');
    for ch in doubled.chars() {
        if matches!(ch, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn parses_pm_list_packages_with_equals_in_path() {
        let output = "package:/data/app/~~abc==/com.example.game-xyz==/base.apk=com.example.game\n\
                      package:/system/app/Bad Path/base.apk=invalid/pkg\n";
        let parsed = parse_pm_list_packages(output);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].0,
            "/data/app/~~abc==/com.example.game-xyz==/base.apk"
        );
        assert_eq!(parsed[0].1, "com.example.game");
    }

    #[test]
    fn extracts_highest_density_launcher_png_from_apk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let apk_path = tmp.path().join("sample.apk");
        let small = crate::capture::encode_png_rgba(16, 16, &vec![255u8; 16 * 16 * 4])
            .expect("small png");
        let large = crate::capture::encode_png_rgba(48, 48, &vec![128u8; 48 * 48 * 4])
            .expect("large png");

        let file = File::create(&apk_path).expect("create apk");
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.start_file("res/mipmap-mdpi/ic_launcher.png", opts)
            .expect("mdpi");
        zip.write_all(&small).expect("write small");
        zip.start_file("res/mipmap-xxxhdpi/ic_launcher.png", opts)
            .expect("xxxhdpi");
        zip.write_all(&large).expect("write large");
        zip.finish().expect("finish");

        let extracted = extract_apk_icon_from_zip(&apk_path)
            .expect("extract")
            .expect("icon bytes");
        assert_eq!(parse_png_ihdr_dims(&extracted), Some((48, 48)));
    }

    #[test]
    fn generates_valid_freedesktop_desktop_entry() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let opts = DesktopShortcutOptions {
            package_id: "com.axlebolt.standoff2".to_string(),
            label: "Standoff 2".to_string(),
            instance_id: InstanceId::new("gaming-1").expect("valid id"),
            icon_path: Some(PathBuf::from("/home/player/.local/share/qemuplay/icons/com.axlebolt.standoff2.png")),
            executable: PathBuf::from("/usr/local/bin/my qemuplay"),
        };

        let path = write_desktop_shortcut(tmp.path(), &opts).expect("write shortcut");
        let contents = fs::read_to_string(&path).expect("read shortcut");
        assert!(contents.starts_with("[Desktop Entry]\n"));
        assert!(contents.contains("Type=Application\n"));
        assert!(contents.contains("Name=Standoff 2\n"));
        assert!(contents.contains("Exec=\"/usr/local/bin/my qemuplay\" --instance gaming-1 --launch com.axlebolt.standoff2\n"));
        assert!(contents.contains("Categories=Game;Emulator;\n"));
        assert!(remove_desktop_shortcut(tmp.path(), &opts.package_id).expect("remove shortcut"));
        assert!(!path.exists());
    }

    #[test]
    fn instance_shortcut_starts_only_the_selected_profile() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let desktop = tmp.path().join("Рабочий стол");
        let exe = Path::new("/opt/My QemuPlay/qemuplay");
        let id = InstanceId::new("inst-2").unwrap();
        let path = write_instance_shortcut(&desktop, exe, &id, "Instance 2").unwrap();
        assert_eq!(path, desktop.join("qemuplay-instance-inst-2.desktop"));
        assert_ne!(fs::metadata(&path).unwrap().permissions().mode() & 0o100, 0);
        write_instance_shortcut(&desktop, exe, &id, "Игры\n№2").unwrap();
        assert_eq!(fs::read_dir(&desktop).unwrap().count(), 1);
        let entry = fs::read_to_string(path).unwrap();
        assert!(entry.contains("Name=QemuPlay — Игры\\n№2\n"));
        assert!(entry.contains("Exec=\"/opt/My QemuPlay/qemuplay\" --instance inst-2 --start\n"));
        assert!(!entry.contains("--launch"));
    }

    #[test]
    fn protects_system_apps_from_uninstall() {
        let adb = AdbClient::with_binary(PathBuf::from("/usr/bin/adb"), 5555, false)
            .expect("client");
        let err = uninstall_app(&adb, "com.android.settings", true, None, None).unwrap_err();
        assert!(matches!(err, GuestError::SystemAppProtected { .. }));
        assert_eq!(err.i18n_key(), "home.uninstall_system_denied");
    }
}
