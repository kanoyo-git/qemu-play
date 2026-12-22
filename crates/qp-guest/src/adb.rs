//! Safe, timeout-bounded ADB wrapper with gamer stealth/isolation session management.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use qp_core::config::MIN_PORT;

use crate::installer::parse_install_error;
use crate::{shell_quote, validate_package_id, GuestError, GuestResult};

const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
/// Preinstalled KernelSU manager package cleaned up on first boot of non-root profiles.
pub const KERNELSU_PACKAGE_ID: &str = "me.weishu.kernelsu";

struct CommandOutput {
    status_code: Option<i32>,
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl CommandOutput {
    fn combined_lossy(&self) -> String {
        let out = String::from_utf8_lossy(&self.stdout);
        let err = String::from_utf8_lossy(&self.stderr);
        if err.trim().is_empty() {
            out.trim().to_string()
        } else if out.trim().is_empty() {
            err.trim().to_string()
        } else {
            format!("{}\n{}", out.trim(), err.trim())
        }
    }
}

/// Structured wrapper around the host `adb` CLI targeting a single loopback guest endpoint.
pub struct AdbClient {
    adb_path: PathBuf,
    port: u16,
    serial: String,
    enabled: AtomicBool,
}

impl AdbClient {
    /// Discovers `adb` on `PATH` and targets `127.0.0.1:<host_port>`.
    pub fn discover(host_port: u16) -> GuestResult<Self> {
        let adb_path = which::which("adb").map_err(|_| GuestError::AdbUnavailable)?;
        Self::with_binary(adb_path, host_port, true)
    }

    /// Creates a client using an explicit `adb` binary path.
    pub fn with_binary(adb_path: PathBuf, host_port: u16, enabled: bool) -> GuestResult<Self> {
        if host_port < MIN_PORT {
            return Err(GuestError::InvalidPort {
                port: host_port,
                min: MIN_PORT,
            });
        }
        Ok(Self {
            adb_path,
            port: host_port,
            serial: format!("127.0.0.1:{host_port}"),
            enabled: AtomicBool::new(enabled),
        })
    }

    pub fn adb_path(&self) -> &Path {
        &self.adb_path
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn endpoint(&self) -> &str {
        &self.serial
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Toggles external ADB connectivity. Disabling immediately marks the client closed and
    /// issues a best-effort disconnect so no lingering TCP session remains open during gameplay.
    pub fn set_adb_enabled(&self, enabled: bool) -> GuestResult<()> {
        if !enabled {
            self.enabled.store(false, Ordering::Release);
            if let Err(err) = self.disconnect() {
                tracing::debug!(?err, endpoint = %self.serial, "adb disconnect during disable skipped");
            }
            return Ok(());
        }
        self.enabled.store(true, Ordering::Release);
        self.connect()
    }

    /// Runs a maintenance closure with a temporary ADB connection and restores the prior
    /// disabled state unconditionally on exit (spec `05-host-guest-and-runtime.md` §1.4–1.5).
    pub fn with_temporary_session<T, F>(&self, action: F) -> GuestResult<T>
    where
        F: FnOnce(&Self) -> GuestResult<T>,
    {
        let was_enabled = self.is_enabled();
        if !was_enabled {
            self.set_adb_enabled(true)?;
        }
        let result = action(self);
        if !was_enabled {
            if let Err(err) = self.set_adb_enabled(false) {
                tracing::warn!(?err, endpoint = %self.serial, "failed to restore isolated adb state");
            }
        }
        result
    }

    pub fn connect(&self) -> GuestResult<()> {
        self.ensure_enabled()?;
        let args = [OsString::from("connect"), OsString::from(&self.serial)];
        let output = self.run_raw("connect", &args, CONNECT_TIMEOUT)?;
        let combined = output.combined_lossy();
        let lower = combined.to_ascii_lowercase();
        let failed = !output.success
            || lower.contains("cannot connect")
            || lower.contains("failed to connect")
            || lower.contains("unable to connect")
            || lower.contains("connection refused");
        if failed {
            return Err(GuestError::AdbCommandFailed {
                operation: "connect",
                code: output.status_code,
                detail: combined,
            });
        }
        tracing::debug!(endpoint = %self.serial, "adb connected");
        Ok(())
    }

    pub fn disconnect(&self) -> GuestResult<()> {
        let args = [OsString::from("disconnect"), OsString::from(&self.serial)];
        let output = self.run_raw("disconnect", &args, CONNECT_TIMEOUT)?;
        if !output.success {
            return Err(GuestError::AdbCommandFailed {
                operation: "disconnect",
                code: output.status_code,
                detail: output.combined_lossy(),
            });
        }
        tracing::debug!(endpoint = %self.serial, "adb disconnected");
        Ok(())
    }

    pub fn get_prop(&self, prop: &str) -> GuestResult<String> {
        validate_prop_name(prop)?;
        self.shell_timeout(&["getprop", prop], READY_PROBE_TIMEOUT)
    }

    /// Executes an Android shell command with each argument safely single-quoted.
    pub fn shell(&self, args: &[&str]) -> GuestResult<String> {
        self.shell_timeout(args, DEFAULT_COMMAND_TIMEOUT)
    }

    /// Executes an Android shell command with a bounded wall-clock timeout.
    pub fn shell_timeout(&self, args: &[&str], timeout: Duration) -> GuestResult<String> {
        self.ensure_enabled()?;
        let quoted = args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        self.shell_raw(&quoted, timeout)
    }

    /// Executes an already-escaped Android shell command string. Callers must validate and quote
    /// all dynamic values before calling this method.
    pub(crate) fn shell_raw(&self, command: &str, timeout: Duration) -> GuestResult<String> {
        self.ensure_enabled()?;
        let args = [
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("shell"),
            OsString::from(command),
        ];
        let output = self.run_raw("shell", &args, timeout)?;
        if !output.success {
            return Err(GuestError::AdbCommandFailed {
                operation: "shell",
                code: output.status_code,
                detail: output.combined_lossy(),
            });
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Returns `true` when Android reports `sys.boot_completed=1`.
    pub fn is_ready(&self) -> bool {
        if !self.is_enabled() {
            return false;
        }
        matches!(self.get_prop("sys.boot_completed"), Ok(val) if val.trim() == "1")
    }

    /// Polls `connect` and `sys.boot_completed` every second until ready or `timeout` elapses.
    pub fn wait_for_boot(&self, timeout: Duration) -> GuestResult<()> {
        self.ensure_enabled()?;
        let deadline = Instant::now() + timeout;
        loop {
            if self.is_ready() {
                return Ok(());
            }
            if let Err(err) = self.connect() {
                tracing::debug!(?err, endpoint = %self.serial, "waiting for guest adb endpoint");
            }
            if self.is_ready() {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(GuestError::GuestNotReady);
            }
            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(remaining.min(Duration::from_secs(1)));
        }
    }

    /// Returns the currently resumed/focused Android package name, if detected.
    pub fn foreground_package(&self) -> GuestResult<Option<String>> {
        let activities = self.shell_timeout(&["dumpsys", "activity", "activities"], READY_PROBE_TIMEOUT)?;
        if let Some(pkg) = parse_foreground_package(&activities) {
            return Ok(Some(pkg));
        }
        let windows = self.shell_timeout(&["dumpsys", "window", "windows"], READY_PROBE_TIMEOUT)?;
        Ok(parse_foreground_package(&windows))
    }

    pub fn install_apk(&self, apk_path: &Path, timeout: Duration) -> GuestResult<()> {
        self.ensure_enabled()?;
        let args = [
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("install"),
            OsString::from("-r"),
            OsString::from("-g"),
            apk_path.as_os_str().to_os_string(),
        ];
        let output = self.run_raw("install", &args, timeout)?;
        let combined = output.combined_lossy();
        if !output.success || combined.contains("Failure [") || !combined.contains("Success") {
            let kind = parse_install_error(&combined);
            return Err(GuestError::Install {
                kind,
                detail: combined,
            });
        }
        Ok(())
    }

    pub fn install_multiple(&self, apk_paths: &[PathBuf], timeout: Duration) -> GuestResult<()> {
        self.ensure_enabled()?;
        if apk_paths.is_empty() {
            return Err(GuestError::Install {
                kind: qp_core::models::InstallErrorKind::InvalidBundle,
                detail: "no APK files provided for split installation".to_string(),
            });
        }
        let mut args = vec![
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("install-multiple"),
            OsString::from("-r"),
            OsString::from("-g"),
        ];
        for path in apk_paths {
            args.push(path.as_os_str().to_os_string());
        }
        let output = self.run_raw("install-multiple", &args, timeout)?;
        let combined = output.combined_lossy();
        if !output.success || combined.contains("Failure [") || !combined.contains("Success") {
            let kind = parse_install_error(&combined);
            return Err(GuestError::Install {
                kind,
                detail: combined,
            });
        }
        Ok(())
    }

    pub fn push(&self, local: &Path, remote: &str, timeout: Duration) -> GuestResult<()> {
        self.ensure_enabled()?;
        validate_remote_path(remote)?;
        let args = [
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("push"),
            local.as_os_str().to_os_string(),
            OsString::from(remote),
        ];
        let output = self.run_raw("push", &args, timeout)?;
        if !output.success {
            return Err(GuestError::AdbCommandFailed {
                operation: "push",
                code: output.status_code,
                detail: output.combined_lossy(),
            });
        }
        Ok(())
    }

    pub fn pull(&self, remote: &str, local: &Path, timeout: Duration) -> GuestResult<()> {
        self.ensure_enabled()?;
        validate_remote_path(remote)?;
        let args = [
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("pull"),
            OsString::from(remote),
            local.as_os_str().to_os_string(),
        ];
        let output = self.run_raw("pull", &args, timeout)?;
        if !output.success {
            return Err(GuestError::AdbCommandFailed {
                operation: "pull",
                code: output.status_code,
                detail: output.combined_lossy(),
            });
        }
        Ok(())
    }

    /// Captures the guest framebuffer as PNG bytes via `adb exec-out screencap -p`.
    pub fn screencap_png(&self, timeout: Duration) -> GuestResult<Vec<u8>> {
        self.ensure_enabled()?;
        let args = [
            OsString::from("-s"),
            OsString::from(&self.serial),
            OsString::from("exec-out"),
            OsString::from("screencap"),
            OsString::from("-p"),
        ];
        let output = self.run_raw("screencap", &args, timeout)?;
        if !output.success {
            return Err(GuestError::AdbCommandFailed {
                operation: "screencap",
                code: output.status_code,
                detail: output.combined_lossy(),
            });
        }
        if output.stdout.len() < PNG_SIGNATURE.len() || output.stdout[..8] != PNG_SIGNATURE {
            return Err(GuestError::ImageEncodeFailed {
                detail: "guest screencap did not return a valid PNG stream".to_string(),
            });
        }
        Ok(output.stdout)
    }

    /// Uninstalls a package for a single Android user (e.g., removing `me.weishu.kernelsu` for
    /// user `0` on first boot). Treats "not installed for" as already absent.
    pub fn remove_package_for_user(&self, package_id: &str, user_id: u32) -> GuestResult<bool> {
        validate_package_id(package_id)?;
        let user_str = user_id.to_string();
        let output = self.shell_timeout(
            &["pm", "uninstall", "--user", &user_str, package_id],
            DEFAULT_COMMAND_TIMEOUT,
        );
        match output {
            Ok(stdout) => {
                let lower = stdout.to_ascii_lowercase();
                if lower.contains("not installed for") || lower.contains("unknown package") {
                    return Ok(false);
                }
                if lower.contains("success") {
                    return Ok(true);
                }
                Err(GuestError::AdbCommandFailed {
                    operation: "pm-uninstall-user",
                    code: Some(0),
                    detail: stdout,
                })
            }
            Err(GuestError::AdbCommandFailed { detail, .. })
                if detail.to_ascii_lowercase().contains("not installed for")
                    || detail.to_ascii_lowercase().contains("unknown package") =>
            {
                Ok(false)
            }
            Err(err) => Err(err),
        }
    }

    fn ensure_enabled(&self) -> GuestResult<()> {
        if !self.is_enabled() {
            return Err(GuestError::AdbDisabled);
        }
        Ok(())
    }

    fn run_raw(
        &self,
        operation: &'static str,
        args: &[OsString],
        timeout: Duration,
    ) -> GuestResult<CommandOutput> {
        let mut child = Command::new(&self.adb_path)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| GuestError::io_path(&self.adb_path, source))?;

        let mut stdout_pipe = child.stdout.take().ok_or_else(|| GuestError::AdbCommandFailed {
            operation,
            code: None,
            detail: "failed to capture adb stdout".to_string(),
        })?;
        let mut stderr_pipe = child.stderr.take().ok_or_else(|| GuestError::AdbCommandFailed {
            operation,
            code: None,
            detail: "failed to capture adb stderr".to_string(),
        })?;

        // Drain pipes concurrently so large outputs (such as screencap PNGs) never deadlock.
        let stdout_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            let res = stdout_pipe.read_to_end(&mut buf);
            res.map(|_| buf)
        });
        let stderr_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            let res = stderr_pipe.read_to_end(&mut buf);
            res.map(|_| buf)
        });

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        if let Err(err) = child.kill() {
                            tracing::debug!(?err, operation, "failed to kill timed-out adb process");
                        }
                        if let Err(err) = child.wait() {
                            tracing::debug!(?err, operation, "failed to reap timed-out adb process");
                        }
                        return Err(GuestError::AdbTimeout {
                            operation,
                            timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
                        });
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(source) => {
                    return Err(GuestError::io_path(&self.adb_path, source));
                }
            }
        };

        let stdout = stdout_handle
            .join()
            .map_err(|_| GuestError::AdbCommandFailed {
                operation,
                code: status.code(),
                detail: "stdout reader thread panicked".to_string(),
            })?
            .map_err(GuestError::io)?;
        let stderr = stderr_handle
            .join()
            .map_err(|_| GuestError::AdbCommandFailed {
                operation,
                code: status.code(),
                detail: "stderr reader thread panicked".to_string(),
            })?
            .map_err(GuestError::io)?;

        Ok(CommandOutput {
            status_code: status.code(),
            success: status.success(),
            stdout,
            stderr,
        })
    }
}

/// Parses `dumpsys activity activities` or `dumpsys window windows` output to extract the
/// active foreground Android package name.
pub fn parse_foreground_package(dumpsys: &str) -> Option<String> {
    const MARKERS: [&str; 4] = [
        "topResumedActivity=",
        "mResumedActivity:",
        "mFocusedActivity:",
        "mCurrentFocus=Window{",
    ];
    for line in dumpsys.lines() {
        let trimmed = line.trim();
        for marker in MARKERS {
            if let Some(pos) = trimmed.find(marker) {
                let tail = &trimmed[pos + marker.len()..];
                if let Some(pkg) = extract_component_package(tail) {
                    return Some(pkg);
                }
            }
        }
    }
    None
}

fn extract_component_package(tail: &str) -> Option<String> {
    for token in tail.split([' ', '}']) {
        if let Some((pkg, activity)) = token.split_once('/') {
            if !activity.is_empty() && validate_package_id(pkg).is_ok() {
                return Some(pkg.to_string());
            }
        }
    }
    None
}

fn validate_prop_name(prop: &str) -> GuestResult<()> {
    if prop.is_empty()
        || !prop
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(GuestError::AdbCommandFailed {
            operation: "getprop",
            code: None,
            detail: format!("invalid property name '{prop}'"),
        });
    }
    Ok(())
}

fn validate_remote_path(remote: &str) -> GuestResult<()> {
    if remote.is_empty() || !remote.starts_with('/') || remote.contains('\0') {
        return Err(GuestError::InvalidPath {
            path: PathBuf::from(remote),
            reason: "remote guest path must be absolute and contain no NUL bytes".to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_foreground_package_from_activity_and_window_dumps() {
        let activity_dump = r#"
  ResumedActivity: ActivityRecord{abc123 u0 com.axlebolt.standoff2/com.unity3d.player.UnityPlayerActivity t42}
    topResumedActivity=ActivityRecord{abc123 u0 com.axlebolt.standoff2/com.unity3d.player.UnityPlayerActivity t42}
"#;
        assert_eq!(
            parse_foreground_package(activity_dump).as_deref(),
            Some("com.axlebolt.standoff2")
        );

        let window_dump = "  mCurrentFocus=Window{12345 u0 org.supertuxkart.stk/org.libsdl.app.SDLActivity}";
        assert_eq!(
            parse_foreground_package(window_dump).as_deref(),
            Some("org.supertuxkart.stk")
        );

        assert_eq!(parse_foreground_package("mCurrentFocus=null"), None);
    }

    #[test]
    fn disabled_adb_blocks_commands_and_maps_friendly_key() {
        let client = AdbClient::with_binary(PathBuf::from("/usr/bin/adb"), 5555, false)
            .expect("create disabled client");
        assert!(!client.is_enabled());
        assert!(!client.is_ready());
        let err = client.shell(&["echo", "hi"]).unwrap_err();
        assert!(matches!(err, GuestError::AdbDisabled));
        assert_eq!(err.i18n_key(), "install.err_runtime_unreachable");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("it's $(id)"), "'it'\\''s $(id)'");
    }
}
