//! Virtual hardware controls: display orientation/resolution/refresh, shake bursts, mock GPS
//! persistence, guest memory reclaim, PipeWire/PulseAudio volume control, Android navigation,
//! input debug overlays, and redacted diagnostic bundle export.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use chrono::Local;
use flate2::write::GzEncoder;
use flate2::Compression;
use qp_core::config::{load_json, save_json};
use qp_core::models::{InstanceId, SavedLocation};
use qp_core::paths::{sanitize_filename, AppPaths};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
use tar::{Builder, Header};
use tempfile::NamedTempFile;
use walkdir::WalkDir;

use crate::adb::AdbClient;
use crate::{GuestError, GuestResult};

const HW_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const AUDIO_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_AUDIO_CMD_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_RECENT_LOCATIONS: usize = 10;
const MAX_LOG_BYTES_PER_FILE: u64 = 2 * 1024 * 1024;
/// Standard volume adjustment step matching `05-host-guest-and-runtime.md` §6.5.
pub const VOLUME_STEP: u8 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Portrait0 = 0,
    Landscape90 = 1,
    Portrait180 = 2,
    Landscape270 = 3,
}

impl Orientation {
    pub fn from_rotation_code(code: u32) -> Self {
        match code % 4 {
            1 => Self::Landscape90,
            2 => Self::Portrait180,
            3 => Self::Landscape270,
            _ => Self::Portrait0,
        }
    }

    pub fn swapped(self) -> Self {
        match self {
            Self::Portrait0 => Self::Landscape90,
            Self::Landscape90 => Self::Portrait0,
            Self::Portrait180 => Self::Landscape270,
            Self::Landscape270 => Self::Portrait180,
        }
    }

    pub fn code(self) -> u32 {
        self as u32
    }
}

/// Locks auto-rotation off and sets the Android `user_rotation` explicitly.
pub fn set_orientation(adb: &AdbClient, orientation: Orientation) -> GuestResult<()> {
    adb.shell_timeout(
        &["settings", "put", "system", "accelerometer_rotation", "0"],
        HW_CMD_TIMEOUT,
    )?;
    let code = orientation.code().to_string();
    adb.shell_timeout(
        &["settings", "put", "system", "user_rotation", &code],
        HW_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Reads current rotation and flips between portrait and landscape.
pub fn swap_orientation(adb: &AdbClient) -> GuestResult<Orientation> {
    let raw = adb.shell_timeout(
        &["settings", "get", "system", "user_rotation"],
        HW_CMD_TIMEOUT,
    )?;
    let current = Orientation::from_rotation_code(raw.trim().parse::<u32>().unwrap_or(0));
    let next = current.swapped();
    set_orientation(adb, next)?;
    Ok(next)
}

/// Queries guest display dimensions (`wm size`), preferring `Override size` over `Physical size`.
pub fn query_display_size(adb: &AdbClient) -> GuestResult<(u32, u32)> {
    let output = adb.shell_timeout(&["wm", "size"], HW_CMD_TIMEOUT)?;
    parse_wm_size(&output).ok_or(GuestError::AdbCommandFailed {
        operation: "wm-size",
        code: Some(0),
        detail: output,
    })
}

pub fn parse_wm_size(output: &str) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut override_size = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override size:") {
            override_size = parse_wxh(rest.trim());
        } else if let Some(rest) = trimmed.strip_prefix("Physical size:") {
            physical = parse_wxh(rest.trim());
        }
    }
    override_size.or(physical)
}

fn parse_wxh(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Queries guest display density (`wm density`), preferring `Override density`.
pub fn query_display_density(adb: &AdbClient) -> GuestResult<u32> {
    let output = adb.shell_timeout(&["wm", "density"], HW_CMD_TIMEOUT)?;
    parse_wm_density(&output).ok_or(GuestError::AdbCommandFailed {
        operation: "wm-density",
        code: Some(0),
        detail: output,
    })
}

pub fn parse_wm_density(output: &str) -> Option<u32> {
    let mut physical = None;
    let mut override_dpi = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Override density:") {
            override_dpi = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = trimmed.strip_prefix("Physical density:") {
            physical = rest.trim().parse::<u32>().ok();
        }
    }
    override_dpi.or(physical)
}

/// Configures Android display preferred mode and peak/min/user refresh rates (Hz).
pub fn set_preferred_refresh_rate(
    adb: &AdbClient,
    width: u32,
    height: u32,
    hz: u32,
) -> GuestResult<()> {
    let w = width.to_string();
    let h = height.to_string();
    let rate = hz.to_string();
    adb.shell_timeout(
        &[
            "cmd",
            "display",
            "set-user-preferred-display-mode",
            &w,
            &h,
            &rate,
            "0",
        ],
        HW_CMD_TIMEOUT,
    )?;
    // Widen min/peak bounds around `hz` so Android DisplayModeDirector never rejects
    // slightly fractional CVT modes (e.g. 239.96324 Hz < 240.0) and drops back to 60 Hz.
    let min_rate = format!("{}.0", hz.saturating_sub(2).max(1));
    let peak_rate = format!("{}.0", hz.saturating_add(5));
    let user_rate = format!("{hz}.0");
    for (key, val) in [
        ("min_refresh_rate", min_rate.as_str()),
        ("peak_refresh_rate", peak_rate.as_str()),
        ("user_refresh_rate", user_rate.as_str()),
    ] {
        adb.shell_timeout(&["settings", "put", "system", key, val], HW_CMD_TIMEOUT)?;
    }
    Ok(())
}

/// Synthetic accelerometer vector sample in m/s² for shake bursts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AccelerometerSample {
    pub offset_ms: u64,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

/// Generates a damped sinusoidal shake burst returning to resting gravity (`05-host-guest-and-runtime.md` §6.2).
pub fn shake_accelerometer_samples(
    duration_ms: u64,
    sample_interval_ms: u64,
    amplitude_mps2: f64,
    landscape: bool,
) -> Vec<AccelerometerSample> {
    if duration_ms == 0 || sample_interval_ms == 0 {
        return Vec::new();
    }
    let (rest_x, rest_y) = if landscape { (9.81, 0.0) } else { (0.0, 9.81) };
    let mut samples = Vec::new();
    let mut t = 0u64;
    while t <= duration_ms {
        let progress = t as f64 / duration_ms as f64;
        let envelope = (1.0 - progress).max(0.0);
        let wave = (progress * 6.0 * PI).sin();
        let impulse = amplitude_mps2 * envelope * wave;
        samples.push(AccelerometerSample {
            offset_ms: t,
            x: rest_x + impulse,
            y: rest_y + impulse * 0.5,
            z: 0.0,
        });
        t = t.saturating_add(sample_interval_ms);
    }
    samples.push(AccelerometerSample {
        offset_ms: duration_ms,
        x: rest_x,
        y: rest_y,
        z: 0.0,
    });
    samples
}

/// Dispatches a guest shake notification broadcast and returns the matching accelerometer burst.
pub fn trigger_shake(adb: &AdbClient, landscape: bool) -> GuestResult<Vec<AccelerometerSample>> {
    adb.shell_timeout(
        &["am", "broadcast", "-a", "io.github.qemuplay.ACTION_SHAKE"],
        HW_CMD_TIMEOUT,
    )?;
    Ok(shake_accelerometer_samples(600, 20, 18.0, landscape))
}

/// Validates latitude (`-90..=90`) and longitude (`-180..=180`), rejecting NaN/infinite values.
pub fn validate_coordinates(latitude: f64, longitude: f64) -> GuestResult<()> {
    if !latitude.is_finite() || !(-90.0..=90.0).contains(&latitude) {
        return Err(GuestError::InvalidLocation {
            reason: format!("latitude {latitude} out of range -90..=90"),
        });
    }
    if !longitude.is_finite() || !(-180.0..=180.0).contains(&longitude) {
        return Err(GuestError::InvalidLocation {
            reason: format!("longitude {longitude} out of range -180..=180"),
        });
    }
    Ok(())
}

/// Persistent catalog of saved and recent virtual GPS locations stored in `locations.json`.
#[derive(Debug, Clone, Default)]
pub struct LocationStore {
    path: PathBuf,
    entries: Vec<SavedLocation>,
}

impl LocationStore {
    pub fn load(path: PathBuf) -> GuestResult<Self> {
        let entries: Vec<SavedLocation> = if path.exists() {
            load_json(&path)?
        } else {
            Vec::new()
        };
        Ok(Self { path, entries })
    }

    pub fn entries(&self) -> &[SavedLocation] {
        &self.entries
    }

    pub fn add_saved(&mut self, location: SavedLocation) -> GuestResult<()> {
        validate_coordinates(location.latitude, location.longitude)?;
        self.entries.retain(|item| item.id != location.id);
        self.entries.push(location);
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> GuestResult<bool> {
        let before = self.entries.len();
        self.entries.retain(|item| item.id != id);
        if self.entries.len() != before {
            self.save()?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn record_recent(
        &mut self,
        name: String,
        latitude: f64,
        longitude: f64,
    ) -> GuestResult<()> {
        validate_coordinates(latitude, longitude)?;
        let id = format!("recent-{latitude:.5}-{longitude:.5}");
        self.entries.retain(|item| !(item.is_recent && item.id == id));
        self.entries.insert(
            0,
            SavedLocation {
                id,
                name,
                latitude,
                longitude,
                is_recent: true,
            },
        );
        let mut recent_count = 0usize;
        self.entries.retain(|item| {
            if !item.is_recent {
                return true;
            }
            recent_count += 1;
            recent_count <= MAX_RECENT_LOCATIONS
        });
        self.save()
    }

    fn save(&self) -> GuestResult<()> {
        save_json(&self.path, &self.entries)?;
        Ok(())
    }
}

/// Applies mock GPS coordinates via Android's `appops` and `cmd location` test provider.
pub fn set_mock_location(adb: &AdbClient, latitude: f64, longitude: f64) -> GuestResult<()> {
    validate_coordinates(latitude, longitude)?;
    for target in ["com.android.shell", "android"] {
        if let Err(err) = adb.shell_timeout(
            &["appops", "set", target, "android:mock_location", "allow"],
            HW_CMD_TIMEOUT,
        ) {
            tracing::debug!(?err, target, "mock_location appops grant skipped");
        }
    }
    let lat_str = format!("{latitude:.6}");
    let lon_str = format!("{longitude:.6}");
    if let Err(err) = adb.shell_timeout(&["setprop", "persist.qemuplay.mock_lat", &lat_str], HW_CMD_TIMEOUT) {
        tracing::debug!(?err, "failed to persist mock_lat property");
    }
    if let Err(err) = adb.shell_timeout(&["setprop", "persist.qemuplay.mock_lon", &lon_str], HW_CMD_TIMEOUT) {
        tracing::debug!(?err, "failed to persist mock_lon property");
    }
    if let Err(err) = adb.shell_timeout(
        &["cmd", "location", "providers", "add-test-provider", "gps"],
        HW_CMD_TIMEOUT,
    ) {
        tracing::debug!(?err, "gps test provider already exists or could not be added");
    }
    adb.shell_timeout(
        &["cmd", "location", "providers", "set-test-provider-enabled", "gps", "true"],
        HW_CMD_TIMEOUT,
    )?;
    let location_arg = format!("{latitude:.6},{longitude:.6}");
    adb.shell_timeout(
        &[
            "cmd",
            "location",
            "providers",
            "set-test-provider-location",
            "gps",
            "--location",
            &location_arg,
        ],
        HW_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Removes the mock GPS test provider and clears stored mock coordinate properties.
pub fn reset_mock_location(adb: &AdbClient) -> GuestResult<()> {
    if let Err(err) = adb.shell_timeout(
        &["cmd", "location", "providers", "remove-test-provider", "gps"],
        HW_CMD_TIMEOUT,
    ) {
        tracing::debug!(?err, "remove-test-provider gps skipped");
    }
    for prop in ["persist.qemuplay.mock_lat", "persist.qemuplay.mock_lon"] {
        if let Err(err) = adb.shell_timeout(&["setprop", prop, ""], HW_CMD_TIMEOUT) {
            tracing::debug!(?err, prop, "failed to clear mock GPS property");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryTrimReport {
    pub before_available_mb: u64,
    pub after_available_mb: u64,
    pub reclaimed_mb: u64,
}

/// Parses `MemAvailable` in MiB from Linux `/proc/meminfo`, falling back to `MemFree + Buffers + Cached`.
pub fn parse_mem_available_mb(meminfo: &str) -> Option<u64> {
    let mut mem_available_kb = None;
    let mut mem_free_kb = 0u64;
    let mut buffers_kb = 0u64;
    let mut cached_kb = 0u64;
    let mut saw_fallback = false;

    for line in meminfo.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val_str) = parts.next() else { continue };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "MemAvailable:" => mem_available_kb = Some(val),
            "MemFree:" => {
                mem_free_kb = val;
                saw_fallback = true;
            }
            "Buffers:" => buffers_kb = val,
            "Cached:" => cached_kb = val,
            _ => {}
        }
    }

    let kb = mem_available_kb.or_else(|| {
        saw_fallback.then_some(
            mem_free_kb
                .saturating_add(buffers_kb)
                .saturating_add(cached_kb),
        )
    })?;
    Some(kb / 1024)
}

/// Trims cached background guest apps without killing the foreground app and reports reclaimed MiB.
pub fn free_guest_memory(adb: &AdbClient) -> GuestResult<MemoryTrimReport> {
    let before_raw = adb.shell_timeout(&["cat", "/proc/meminfo"], HW_CMD_TIMEOUT)?;
    let before_available_mb = parse_mem_available_mb(&before_raw).unwrap_or(0);
    adb.shell_timeout(&["am", "kill-all"], HW_CMD_TIMEOUT)?;
    thread::sleep(Duration::from_millis(800));
    let after_raw = adb.shell_timeout(&["cat", "/proc/meminfo"], HW_CMD_TIMEOUT)?;
    let after_available_mb = parse_mem_available_mb(&after_raw).unwrap_or(before_available_mb);
    Ok(MemoryTrimReport {
        before_available_mb,
        after_available_mb,
        reclaimed_mb: after_available_mb.saturating_sub(before_available_mb),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    Wpctl,
    Pactl,
}

/// Per-instance host audio sink controller backed by WirePlumber (`wpctl`) or PulseAudio (`pactl`).
pub struct AudioController {
    backend: AudioBackend,
    binary: PathBuf,
    saved_levels: HashMap<InstanceId, u8>,
    instance_muted: HashMap<InstanceId, bool>,
    mute_all: bool,
}

impl AudioController {
    /// Detects `wpctl` first (PipeWire/WirePlumber) and falls back to `pactl`.
    pub fn discover() -> GuestResult<Self> {
        if let Ok(path) = which::which("wpctl") {
            return Ok(Self::with_backend(AudioBackend::Wpctl, path));
        }
        if let Ok(path) = which::which("pactl") {
            return Ok(Self::with_backend(AudioBackend::Pactl, path));
        }
        Err(GuestError::AudioControlUnavailable)
    }

    pub fn with_backend(backend: AudioBackend, binary: PathBuf) -> Self {
        Self {
            backend,
            binary,
            saved_levels: HashMap::new(),
            instance_muted: HashMap::new(),
            mute_all: false,
        }
    }

    pub fn backend(&self) -> AudioBackend {
        self.backend
    }

    pub fn is_mute_all(&self) -> bool {
        self.mute_all
    }

    pub fn saved_level(&self, instance_id: &InstanceId) -> u8 {
        self.saved_levels.get(instance_id).copied().unwrap_or(100)
    }

    pub fn is_instance_muted(&self, instance_id: &InstanceId) -> bool {
        self.instance_muted
            .get(instance_id)
            .copied()
            .unwrap_or(false)
    }

    /// Sets host stream volume `0..=100` for the QEMU sink input matching `pid` or `app_name_hint`.
    /// The player UI keeps this at `100` (unity gain) and controls loudness via Android stream volume.
    pub fn set_volume(
        &mut self,
        instance_id: &InstanceId,
        volume: u8,
        qemu_pid: Option<u32>,
        app_name_hint: Option<&str>,
    ) -> GuestResult<u8> {
        self.set_volume_checked(instance_id, volume, qemu_pid, app_name_hint)
            .map(|_| volume.min(100))
    }

    /// Like `set_volume`, but reports whether a live sink input was found and updated.
    pub fn set_volume_checked(
        &mut self,
        instance_id: &InstanceId,
        volume: u8,
        qemu_pid: Option<u32>,
        app_name_hint: Option<&str>,
    ) -> GuestResult<bool> {
        let clamped = volume.min(100);
        self.saved_levels.insert(instance_id.clone(), clamped);
        if self.mute_all || self.is_instance_muted(instance_id) {
            return Ok(false);
        }
        if let Some(sink_id) = self.find_sink_input_id(qemu_pid, app_name_hint)? {
            self.apply_volume(&sink_id, clamped)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Steps volume up/down (default `VOLUME_STEP = 7`), clamped to `0..=100`.
    pub fn step_volume(
        &mut self,
        instance_id: &InstanceId,
        delta: i16,
        qemu_pid: Option<u32>,
        app_name_hint: Option<&str>,
    ) -> GuestResult<u8> {
        let current = self.saved_level(instance_id) as i16;
        let next = (current + delta).clamp(0, 100) as u8;
        self.set_volume(instance_id, next, qemu_pid, app_name_hint)
    }

    /// Toggles per-instance mute while preserving the pre-mute volume level.
    pub fn set_instance_muted(
        &mut self,
        instance_id: &InstanceId,
        muted: bool,
        qemu_pid: Option<u32>,
        app_name_hint: Option<&str>,
    ) -> GuestResult<()> {
        self.instance_muted.insert(instance_id.clone(), muted);
        let effective_muted = muted || self.mute_all;
        if let Some(sink_id) = self.find_sink_input_id(qemu_pid, app_name_hint)? {
            self.apply_mute(&sink_id, effective_muted)?;
            if !effective_muted {
                let level = self.saved_level(instance_id);
                self.apply_volume(&sink_id, level)?;
            }
        }
        Ok(())
    }

    /// Mutes or restores all active instances without clobbering individual explicit mute flags.
    pub fn set_mute_all(
        &mut self,
        muted: bool,
        instances: &[(InstanceId, Option<u32>, Option<&str>)],
    ) -> GuestResult<()> {
        self.mute_all = muted;
        for (id, pid, hint) in instances {
            let effective_muted = muted || self.is_instance_muted(id);
            if let Some(sink_id) = self.find_sink_input_id(*pid, *hint)? {
                self.apply_mute(&sink_id, effective_muted)?;
                if !effective_muted {
                    let level = self.saved_level(id);
                    self.apply_volume(&sink_id, level)?;
                }
            }
        }
        Ok(())
    }

    fn find_sink_input_id(
        &self,
        qemu_pid: Option<u32>,
        app_name_hint: Option<&str>,
    ) -> GuestResult<Option<String>> {
        match self.backend {
            AudioBackend::Wpctl => {
                let out = run_cmd_with_timeout(&self.binary, &["status"], AUDIO_CMD_TIMEOUT)?;
                if !out.status.success() {
                    return Err(GuestError::AudioControlFailed {
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    });
                }
                let text = String::from_utf8_lossy(&out.stdout);
                Ok(parse_wpctl_stream_id(&text, qemu_pid, app_name_hint))
            }
            AudioBackend::Pactl => {
                let out = run_cmd_with_timeout(
                    &self.binary,
                    &["list", "sink-inputs"],
                    AUDIO_CMD_TIMEOUT,
                )?;
                if !out.status.success() {
                    return Err(GuestError::AudioControlFailed {
                        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
                    });
                }
                let text = String::from_utf8_lossy(&out.stdout);
                Ok(parse_pactl_sink_input_id(&text, qemu_pid, app_name_hint))
            }
        }
    }

    fn apply_volume(&self, sink_id: &str, volume: u8) -> GuestResult<()> {
        let output = match self.backend {
            AudioBackend::Wpctl => {
                let scalar = format!("{:.2}", volume as f32 / 100.0);
                run_cmd_with_timeout(
                    &self.binary,
                    &["set-volume", sink_id, &scalar],
                    AUDIO_CMD_TIMEOUT,
                )?
            }
            AudioBackend::Pactl => {
                let pct = format!("{volume}%");
                run_cmd_with_timeout(
                    &self.binary,
                    &["set-sink-input-volume", sink_id, &pct],
                    AUDIO_CMD_TIMEOUT,
                )?
            }
        };
        if !output.status.success() {
            return Err(GuestError::AudioControlFailed {
                detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(())
    }

    fn apply_mute(&self, sink_id: &str, muted: bool) -> GuestResult<()> {
        let flag = if muted { "1" } else { "0" };
        let output = match self.backend {
            AudioBackend::Wpctl => run_cmd_with_timeout(
                &self.binary,
                &["set-mute", sink_id, flag],
                AUDIO_CMD_TIMEOUT,
            )?,
            AudioBackend::Pactl => run_cmd_with_timeout(
                &self.binary,
                &["set-sink-input-mute", sink_id, flag],
                AUDIO_CMD_TIMEOUT,
            )?,
        };
        if !output.status.success() {
            return Err(GuestError::AudioControlFailed {
                detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
            });
        }
        Ok(())
    }
}

fn run_cmd_with_timeout(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
) -> GuestResult<std::process::Output> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| GuestError::io_path(binary, source))?;

    let mut stdout_pipe = child.stdout.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        GuestError::AudioControlFailed {
            detail: "failed to capture audio command stdout".to_string(),
        }
    })?;
    let mut stderr_pipe = child.stderr.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        GuestError::AudioControlFailed {
            detail: "failed to capture audio command stderr".to_string(),
        }
    })?;

    for fd in [stdout_pipe.as_raw_fd(), stderr_pipe.as_raw_fd()] {
        let flags = unsafe { nix::libc::fcntl(fd, nix::libc::F_GETFL) };
        if flags >= 0 {
            let _ = unsafe { nix::libc::fcntl(fd, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK) };
        }
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out_open = true;
    let mut err_open = true;
    let mut buf = [0u8; 4096];
    let deadline = std::time::Instant::now() + timeout;

    let status = loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GuestError::AudioControlFailed {
                detail: format!(
                    "{} timed out after {} ms",
                    binary.display(),
                    timeout.as_millis()
                ),
            });
        }
        let mut fds = [
            nix::libc::pollfd {
                fd: if out_open { stdout_pipe.as_raw_fd() } else { -1 },
                events: nix::libc::POLLIN,
                revents: 0,
            },
            nix::libc::pollfd {
                fd: if err_open { stderr_pipe.as_raw_fd() } else { -1 },
                events: nix::libc::POLLIN,
                revents: 0,
            },
        ];
        if out_open || err_open {
            let rem_ms = deadline.saturating_duration_since(now).as_millis().min(50) as i32;
            let _ = unsafe { nix::libc::poll(fds.as_mut_ptr(), 2, rem_ms) };
        }
        for (idx, (pipe, dest, open)) in [
            (&mut stdout_pipe as &mut dyn Read, &mut stdout, &mut out_open),
            (&mut stderr_pipe as &mut dyn Read, &mut stderr, &mut err_open),
        ]
        .into_iter()
        .enumerate()
        {
            if *open && (fds[idx].revents & (nix::libc::POLLIN | nix::libc::POLLHUP | nix::libc::POLLERR)) != 0 {
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => {
                            *open = false;
                            break;
                        }
                        Ok(n) => {
                            let avail = MAX_AUDIO_CMD_OUTPUT.saturating_sub(dest.len());
                            if avail > 0 {
                                dest.extend_from_slice(&buf[..n.min(avail)]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            *open = false;
                            break;
                        }
                    }
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        if !out_open && !err_open {
            thread::sleep(Duration::from_millis(5));
        }
    };

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

pub fn parse_wpctl_stream_id(
    status_output: &str,
    qemu_pid: Option<u32>,
    app_name_hint: Option<&str>,
) -> Option<String> {
    let mut in_streams = false;
    let hint_lower = app_name_hint
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "qemu".to_string());
    let pid_str = qemu_pid.map(|p| format!("pid:{p}"));
    let mut hint_match = None;

    for line in status_output.lines() {
        let cleaned = line.trim_start_matches(['│', '├', '└', '─', ' ', '*']);
        if cleaned.starts_with("Streams:") {
            in_streams = true;
            continue;
        }
        if in_streams && (cleaned.starts_with("Video") || cleaned.starts_with("Settings")) {
            break;
        }
        if !in_streams {
            continue;
        }
        let Some((id_part, _)) = cleaned.split_once('.') else {
            continue;
        };
        let id = id_part.trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if pid_str.as_deref().is_some_and(|p| cleaned.contains(p)) {
            return Some(id.to_string());
        }
        if hint_match.is_none() {
            let lower = cleaned.to_ascii_lowercase();
            if lower.contains(&hint_lower) || lower.contains("qemu") {
                hint_match = Some(id.to_string());
            }
        }
    }
    hint_match
}

pub fn parse_pactl_sink_input_id(
    pactl_output: &str,
    qemu_pid: Option<u32>,
    app_name_hint: Option<&str>,
) -> Option<String> {
    let mut current_id: Option<String> = None;
    let mut current_block = String::new();
    let mut hint_match = None;
    let hint_lower = app_name_hint
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "qemu".to_string());
    let pid_needle = qemu_pid.map(|p| format!("application.process.id = \"{p}\""));

    let mut check_block = |id: String, block: &str| -> Option<String> {
        if let Some(ref pid_pat) = pid_needle {
            if block.contains(pid_pat) {
                return Some(id);
            }
        }
        if hint_match.is_none() {
            let lower = block.to_ascii_lowercase();
            if lower.contains(&hint_lower) || lower.contains("qemu") {
                hint_match = Some(id);
            }
        }
        None
    };

    for line in pactl_output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Sink Input #") {
            if let Some(id) = current_id.take() {
                if let Some(exact) = check_block(id, &current_block) {
                    return Some(exact);
                }
            }
            current_id = Some(rest.trim().to_string());
            current_block.clear();
        } else {
            current_block.push_str(trimmed);
            current_block.push('\n');
        }
    }

    if let Some(id) = current_id {
        if let Some(exact) = check_block(id, &current_block) {
            return Some(exact);
        }
    }
    hint_match
}

pub fn nav_back(adb: &AdbClient) -> GuestResult<()> {
    adb.shell_timeout(&["input", "keyevent", "4"], HW_CMD_TIMEOUT)?;
    Ok(())
}

pub fn nav_home(adb: &AdbClient) -> GuestResult<()> {
    adb.shell_timeout(&["input", "keyevent", "3"], HW_CMD_TIMEOUT)?;
    Ok(())
}

pub fn nav_recents(adb: &AdbClient) -> GuestResult<()> {
    adb.shell_timeout(&["input", "keyevent", "187"], HW_CMD_TIMEOUT)?;
    Ok(())
}

/// Suppresses or enables the Android soft keyboard when a hardware keyboard is attached.
pub fn set_soft_keyboard_suppressed(adb: &AdbClient, suppressed: bool) -> GuestResult<()> {
    let val = if suppressed { "0" } else { "1" };
    adb.shell_timeout(
        &["settings", "put", "secure", "show_ime_with_hard_keyboard", val],
        HW_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Diagnostic toggle for Android visual touch feedback (`show_touches`).
pub fn set_show_taps(adb: &AdbClient, enabled: bool) -> GuestResult<()> {
    let val = if enabled { "1" } else { "0" };
    adb.shell_timeout(
        &["settings", "put", "system", "show_touches", val],
        HW_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Diagnostic toggle for Android pointer coordinates overlay (`pointer_location`).
pub fn set_pointer_location(adb: &AdbClient, enabled: bool) -> GuestResult<()> {
    let val = if enabled { "1" } else { "0" };
    adb.shell_timeout(
        &["settings", "put", "system", "pointer_location", val],
        HW_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Redacts home paths, usernames, email addresses, and credential/token values from log text.
pub fn redact_sensitive_text(
    input: &str,
    home_dir: Option<&Path>,
    username: Option<&str>,
) -> String {
    let mut out = input.to_string();

    if let Some(home) = home_dir {
        let home_str = home.to_string_lossy();
        let trimmed = home_str.trim_end_matches('/');
        if !trimmed.is_empty() && trimmed != "/" {
            out = out.replace(trimmed, "$HOME");
        }
    }

    if let Some(user) = username.filter(|u| !u.is_empty()) {
        out = out.replace(&format!("/home/{user}"), "$HOME");
        if user.len() >= 3 {
            out = replace_identifier_token(&out, user, "$USER");
        }
    }

    out = redact_key_value_secrets(&out);
    out = redact_emails(&out);
    out
}

fn replace_identifier_token(text: &str, needle: &str, replacement: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(needle) {
        let before = rest[..pos].chars().next_back();
        let after = rest[pos + needle.len()..].chars().next();
        let left_ok = before.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let right_ok = after.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        result.push_str(&rest[..pos]);
        if left_ok && right_ok {
            result.push_str(replacement);
        } else {
            result.push_str(needle);
        }
        rest = &rest[pos + needle.len()..];
    }
    result.push_str(rest);
    result
}

fn redact_key_value_secrets(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let lower = line.to_ascii_lowercase();
        let mut rewritten = line.to_string();
        for key in ["bearer ", "password=", "api_key=", "token=", "authorization:"] {
            if let Some(pos) = lower.find(key) {
                let value_start = pos + key.len();
                let suffix = &rewritten[value_start..];
                let value_len = suffix
                    .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ';'))
                    .unwrap_or(suffix.trim_end_matches(['\r', '\n']).len());
                if value_len > 0 {
                    rewritten.replace_range(value_start..value_start + value_len, "<redacted>");
                    break;
                }
            }
        }
        out.push_str(&rewritten);
    }
    out
}

fn redact_emails(text: &str) -> String {
    let mut out = Vec::new();
    for segment in text.split(' ') {
        if segment.contains('@') && segment.contains('.') && !segment.contains("://") {
            let trimmed_left = segment.trim_start_matches(['(', '[', '<', '"', '\'']);
            let prefix_len = segment.len() - trimmed_left.len();
            let clean = trimmed_left.trim_end_matches(['\n', '\r', ',', ';', '.', ')', ']', '>', '"', '\'']);
            if let Some((local, domain)) = clean.split_once('@') {
                if !local.is_empty() && domain.contains('.') && !domain.contains('@') {
                    let prefix = &segment[..prefix_len];
                    let suffix = &trimmed_left[clean.len()..];
                    out.push(format!("{prefix}<redacted-email>{suffix}"));
                    continue;
                }
            }
        }
        out.push(segment.to_string());
    }
    out.join(" ")
}

/// Generates a redacted host OS, CPU, memory, KVM, and DRM render-node summary.
pub fn build_host_summary(home_dir: Option<&Path>, username: Option<&str>) -> String {
    let sys = System::new_with_specifics(
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing())
            .with_memory(MemoryRefreshKind::everything()),
    );
    let os_name = System::long_os_version().unwrap_or_else(|| "Linux".to_string());
    let kernel = System::kernel_version().unwrap_or_else(|| "unknown".to_string());
    let cpu_brand = sys
        .cpus()
        .first()
        .map(|c| c.brand().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let cpu_count = sys.cpus().len();
    let total_ram_mb = sys.total_memory() / (1024 * 1024);
    let avail_ram_mb = sys.available_memory() / (1024 * 1024);
    let kvm_present = Path::new("/dev/kvm").exists();

    let mut render_nodes = Vec::new();
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("renderD") {
                render_nodes.push(format!("/dev/dri/{name}"));
            }
        }
    }
    render_nodes.sort();

    let summary = format!(
        "QemuPlay diagnostic summary\n\
         os={os_name}\n\
         kernel={kernel}\n\
         cpu={cpu_brand}\n\
         logical_cpus={cpu_count}\n\
         ram_total_mb={total_ram_mb}\n\
         ram_available_mb={avail_ram_mb}\n\
         kvm_present={kvm_present}\n\
         drm_render_nodes={}\n",
        if render_nodes.is_empty() {
            "none".to_string()
        } else {
            render_nodes.join(",")
        }
    );
    redact_sensitive_text(&summary, home_dir, username)
}

/// Bundles redacted host summary, app logs, `serial.log`, `qemu.stderr.log`, and active config
/// snapshots into a timestamped `.tar.gz` archive written atomically to `output_dir`.
pub fn export_diagnostic_bundle(
    paths: &AppPaths,
    instance_id: &InstanceId,
    output_dir: &Path,
) -> GuestResult<PathBuf> {
    fs::create_dir_all(output_dir).map_err(|source| GuestError::io_path(output_dir, source))?;

    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let username = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .or_else(|| {
            home_dir
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map(ToString::to_string)
        });

    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let safe_id = sanitize_filename(instance_id.as_str());
    let dest = output_dir.join(format!("qemuplay-diagnostics-{safe_id}-{stamp}.tar.gz"));
    let tmp = NamedTempFile::new_in(output_dir)
        .map_err(|source| GuestError::io_path(output_dir, source))?;

    let gz = GzEncoder::new(tmp.as_file(), Compression::default());
    let mut tar = Builder::new(gz);

    let summary = build_host_summary(home_dir.as_deref(), username.as_deref());
    append_bytes(&mut tar, "host-summary.txt", summary.as_bytes())?;

    let candidate_files = [
        ("serial.log", paths.serial_log(instance_id)),
        ("qemu.stderr.log", paths.qemu_stderr_log(instance_id)),
        ("config/settings.toml", paths.settings_file()),
        (
            "config/instance.toml",
            paths.instance_config_file(instance_id),
        ),
    ];
    for (archive_name, path) in candidate_files {
        if path.is_file() {
            let content = read_tail_lossy(&path, MAX_LOG_BYTES_PER_FILE)?;
            let redacted =
                redact_sensitive_text(&content, home_dir.as_deref(), username.as_deref());
            append_bytes(&mut tar, archive_name, redacted.as_bytes())?;
        }
    }

    let logs_dir = paths.logs_dir();
    if logs_dir.is_dir() {
        let mut log_paths: Vec<PathBuf> = WalkDir::new(&logs_dir)
            .max_depth(2)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| e.into_path())
            .collect();
        log_paths.sort();
        for log_path in log_paths {
            let rel = log_path
                .strip_prefix(&logs_dir)
                .unwrap_or(&log_path)
                .to_string_lossy();
            let entry_name = format!("logs/{rel}");
            let content = read_tail_lossy(&log_path, MAX_LOG_BYTES_PER_FILE)?;
            let redacted =
                redact_sensitive_text(&content, home_dir.as_deref(), username.as_deref());
            append_bytes(&mut tar, &entry_name, redacted.as_bytes())?;
        }
    }

    let gz = tar.into_inner().map_err(GuestError::io)?;
    gz.finish().map_err(GuestError::io)?;
    tmp.as_file().sync_all().map_err(GuestError::io)?;
    tmp.persist(&dest)
        .map_err(|err| GuestError::io_path(&dest, err.error))?;
    Ok(dest)
}

fn append_bytes<W: std::io::Write>(
    tar: &mut Builder<W>,
    name: &str,
    bytes: &[u8],
) -> GuestResult<()> {
    let mut header = Header::new_gnu();
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, name, bytes)
        .map_err(GuestError::io)
}

fn read_tail_lossy(path: &Path, max_bytes: u64) -> GuestResult<String> {
    let mut file = File::open(path).map_err(|source| GuestError::io_path(path, source))?;
    let len = file
        .metadata()
        .map_err(|source| GuestError::io_path(path, source))?
        .len();
    if len > max_bytes {
        file.seek(SeekFrom::End(-(max_bytes as i64)))
            .map_err(|source| GuestError::io_path(path, source))?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|source| GuestError::io_path(path, source))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use tar::Archive;

    #[test]
    fn validates_lat_lon_coordinates_and_location_store_recent_cap() {
        assert!(validate_coordinates(55.7558, 37.6173).is_ok());
        assert!(validate_coordinates(90.0, -180.0).is_ok());
        assert!(validate_coordinates(90.1, 0.0).is_err());
        assert!(validate_coordinates(0.0, -181.0).is_err());
        assert!(validate_coordinates(f64::NAN, 0.0).is_err());
        assert!(validate_coordinates(0.0, f64::INFINITY).is_err());

        let tmp = tempfile::tempdir().expect("tempdir");
        let mut store = LocationStore::load(tmp.path().join("locations.json")).expect("load");
        for i in 0..15 {
            store
                .record_recent(format!("Spot {i}"), i as f64, i as f64)
                .expect("record recent");
        }
        let recents = store.entries().iter().filter(|l| l.is_recent).count();
        assert_eq!(recents, 10);
    }

    #[test]
    fn parses_meminfo_available_and_fallback() {
        let with_avail = "MemTotal:       4096000 kB\nMemFree:         512000 kB\nMemAvailable:   2048000 kB\n";
        assert_eq!(parse_mem_available_mb(with_avail), Some(2000));

        let fallback = "MemTotal:       4096000 kB\nMemFree:        1024000 kB\nBuffers:         256000 kB\nCached:          768000 kB\n";
        assert_eq!(parse_mem_available_mb(fallback), Some(2000));
    }

    #[test]
    fn redacts_home_dir_username_tokens_and_emails() {
        let raw = "Opening /home/alice/games/app.apk for user alice (alice@example.org)\n\
                   Authorization: Bearer secret12345\n\
                   password=hunter2";
        let redacted = redact_sensitive_text(raw, Some(Path::new("/home/alice")), Some("alice"));
        assert!(!redacted.contains("/home/alice"));
        assert!(!redacted.contains("alice"));
        assert!(!redacted.contains("secret12345"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("alice@example.org"));
        assert!(redacted.contains("$HOME/games/app.apk"));
        assert!(redacted.contains("$USER"));
        assert!(redacted.contains("<redacted>"));
        assert!(redacted.contains("<redacted-email>"));
    }

    #[test]
    fn exports_redacted_diagnostic_tar_gz_bundle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("run"),
        );
        let id = InstanceId::new("default").expect("valid id");
        paths.ensure_dirs().expect("dirs");
        paths.ensure_instance_dirs(&id).expect("instance dirs");

        let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
        fs::write(
            paths.serial_log(&id),
            format!("booted disk at {home}/.local/share/qemuplay/userdata.ext4\n"),
        )
        .expect("write serial log");
        fs::write(paths.logs_dir().join("app.log"), "ok\n").expect("write app log");

        let archive_path =
            export_diagnostic_bundle(&paths, &id, tmp.path()).expect("export bundle");
        assert!(archive_path.is_file());

        let file = File::open(&archive_path).expect("open tar.gz");
        let mut archive = Archive::new(GzDecoder::new(file));
        let mut saw_serial = false;
        let mut saw_summary = false;
        for entry in archive.entries().expect("entries") {
            let mut entry = entry.expect("entry");
            let name = entry.path().expect("path").to_string_lossy().into_owned();
            let mut text = String::new();
            entry.read_to_string(&mut text).expect("read entry");
            if name == "serial.log" {
                saw_serial = true;
                assert!(!text.contains(&home));
                assert!(text.contains("$HOME"));
            }
            if name == "host-summary.txt" {
                saw_summary = true;
                assert!(text.contains("kvm_present="));
            }
        }
        assert!(saw_serial && saw_summary);
    }

    #[test]
    fn parses_wpctl_and_pactl_qemu_streams() {
        let wpctl = "\
Audio
 ├─ Sinks:
 │  *   42. Speakers [vol: 0.65]
 ├─ Streams:
        88. qemu-system-x86_64
             89. output_FL       > Speakers:playback_FL
";
        assert_eq!(parse_wpctl_stream_id(wpctl, None, Some("QemuPlay")), Some("88".to_string()));

        let pactl = "\
Sink Input #17
\tProperties:
\t\tapplication.name = \"Firefox\"
\t\tapplication.process.id = \"1001\"

Sink Input #29
\tProperties:
\t\tapplication.name = \"QEMU\"
\t\tapplication.process.id = \"4242\"
";
        assert_eq!(parse_pactl_sink_input_id(pactl, Some(4242), None), Some("29".to_string()));
    }

    #[test]
    fn shake_burst_returns_to_gravity_vector() {
        let samples = shake_accelerometer_samples(600, 20, 18.0, false);
        assert!(samples.len() > 20);
        let last = samples.last().expect("last sample");
        assert!((last.x - 0.0).abs() < 1e-6);
        assert!((last.y - 9.81).abs() < 1e-6);
    }

    #[test]
    fn parses_wm_size_and_density_preferring_override() {
        let size_out = "Physical size: 1600x900\nOverride size: 1280x720\n";
        assert_eq!(parse_wm_size(size_out), Some((1280, 720)));
        let dpi_out = "Physical density: 240\nOverride density: 320\n";
        assert_eq!(parse_wm_density(dpi_out), Some(320));
    }
}
