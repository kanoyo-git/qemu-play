//! Bidirectional clipboard synchronization guard (SHA-256 echo-loop prevention + 1 MiB cap)
//! and safe guest text injection helpers.

use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::adb::AdbClient;
use crate::{GuestError, GuestResult};

/// Maximum UTF-8 clipboard payload accepted for sync (`05-host-guest-and-runtime.md` §4.1).
pub const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const DEFAULT_DEDUP_WINDOW: Duration = Duration::from_secs(5);
const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const INPUT_TEXT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOrigin {
    Host,
    Guest,
}

/// Guards clipboard synchronization against echo loops and oversized payloads without logging
/// clipboard contents.
pub struct ClipboardSyncGuard {
    last_hash: Option<[u8; 32]>,
    last_origin: Option<ClipboardOrigin>,
    last_synced_at: Option<Instant>,
    dedup_window: Duration,
}

impl Default for ClipboardSyncGuard {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUP_WINDOW)
    }
}

impl ClipboardSyncGuard {
    pub fn new(dedup_window: Duration) -> Self {
        Self {
            last_hash: None,
            last_origin: None,
            last_synced_at: None,
            dedup_window,
        }
    }

    /// Validates `text` and returns `Ok(true)` when it should be forwarded to the opposite side,
    /// `Ok(false)` when empty or suppressed as an echo/duplicate, or `Err(ClipboardTooLarge)`
    /// when exceeding [`MAX_CLIPBOARD_BYTES`].
    pub fn should_sync(&mut self, text: &str, origin: ClipboardOrigin) -> GuestResult<bool> {
        self.should_sync_at(text, origin, Instant::now())
    }

    pub fn should_sync_at(
        &mut self,
        text: &str,
        origin: ClipboardOrigin,
        now: Instant,
    ) -> GuestResult<bool> {
        let should = self.check_should_sync_at(text, origin, now)?;
        if should {
            self.record_synced_at(text, origin, now);
        }
        Ok(should)
    }

    fn check_should_sync_at(
        &self,
        text: &str,
        origin: ClipboardOrigin,
        now: Instant,
    ) -> GuestResult<bool> {
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(GuestError::ClipboardTooLarge {
                size_bytes: text.len(),
                max_bytes: MAX_CLIPBOARD_BYTES,
            });
        }
        if text.is_empty() {
            return Ok(false);
        }

        let hash = sha256_digest(text);
        if self.last_hash == Some(hash) {
            let from_opposite = self.last_origin.is_some_and(|prev| prev != origin);
            let within_window = self
                .last_synced_at
                .is_some_and(|ts| now.saturating_duration_since(ts) < self.dedup_window);
            if from_opposite || within_window {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn record_synced_at(&mut self, text: &str, origin: ClipboardOrigin, now: Instant) {
        self.last_hash = Some(sha256_digest(text));
        self.last_origin = Some(origin);
        self.last_synced_at = Some(now);
    }

    pub fn reset(&mut self) {
        self.last_hash = None;
        self.last_origin = None;
        self.last_synced_at = None;
    }

    pub fn last_hash_hex(&self) -> Option<String> {
        self.last_hash.map(hex::encode)
    }
}

pub fn sha256_digest(text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

pub fn sha256_hex(text: &str) -> String {
    hex::encode(sha256_digest(text))
}

/// Writes `text` to the guest clipboard when allowed by the echo-loop guard.
/// Returns `Ok(true)` if pushed, `Ok(false)` if suppressed.
pub fn write_guest_clipboard(
    adb: &AdbClient,
    guard: &mut ClipboardSyncGuard,
    text: &str,
) -> GuestResult<bool> {
    let now = Instant::now();
    if !guard.check_should_sync_at(text, ClipboardOrigin::Host, now)? {
        return Ok(false);
    }
    let result = adb.shell_timeout(&["cmd", "clipboard", "set-text", text], CLIPBOARD_CMD_TIMEOUT);
    match result {
        Ok(out) => {
            let lower = out.to_ascii_lowercase();
            if lower.contains("unknown command") || lower.contains("can't find service") {
                return Err(GuestError::ClipboardUnsupported { detail: out });
            }
            guard.record_synced_at(text, ClipboardOrigin::Host, now);
            Ok(true)
        }
        Err(GuestError::AdbCommandFailed { detail, .. })
            if detail.to_ascii_lowercase().contains("unknown command")
                || detail.to_ascii_lowercase().contains("can't find service") =>
        {
            Err(GuestError::ClipboardUnsupported { detail })
        }
        Err(err) => Err(err),
    }
}

/// Reads plain text from the guest clipboard via `cmd clipboard get-text` when supported.
pub fn read_guest_clipboard(
    adb: &AdbClient,
    guard: &mut ClipboardSyncGuard,
) -> GuestResult<Option<String>> {
    let output = adb
        .shell_timeout(&["cmd", "clipboard", "get-text"], CLIPBOARD_CMD_TIMEOUT)
        .map_err(|err| match err {
            GuestError::AdbCommandFailed { detail, .. }
                if detail.to_ascii_lowercase().contains("unknown command")
                    || detail.to_ascii_lowercase().contains("can't find service") =>
            {
                GuestError::ClipboardUnsupported { detail }
            }
            other => other,
        })?;
    let lower = output.to_ascii_lowercase();
    if lower.contains("unknown command") || lower.contains("can't find service") {
        return Err(GuestError::ClipboardUnsupported { detail: output });
    }
    if guard.should_sync(&output, ClipboardOrigin::Guest)? {
        Ok(Some(output))
    } else {
        Ok(None)
    }
}

/// Types arbitrary text directly into the focused guest input field using `input text` and
/// keyevents for newlines/tabs. Rejects disallowed control characters.
pub fn type_unicode_text(adb: &AdbClient, text: &str) -> GuestResult<()> {
    let commands = encode_input_text_commands(text)?;
    for cmd in commands {
        let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
        adb.shell_timeout(&refs, INPUT_TEXT_TIMEOUT)?;
    }
    Ok(())
}

/// Encodes `text` into Android `input text` / `input keyevent` argv sequences.
/// Every argument is later single-quoted by `AdbClient::shell_timeout`.
pub fn encode_input_text_commands(text: &str) -> GuestResult<Vec<Vec<String>>> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err(GuestError::ClipboardTooLarge {
            size_bytes: text.len(),
            max_bytes: MAX_CLIPBOARD_BYTES,
        });
    }

    let mut commands = Vec::new();
    let mut segment = String::new();

    let flush_segment = |seg: &mut String, out: &mut Vec<Vec<String>>| {
        if !seg.is_empty() {
            out.push(vec!["input".to_string(), "text".to_string(), std::mem::take(seg)]);
        }
    };

    for ch in text.chars() {
        match ch {
            '\n' => {
                flush_segment(&mut segment, &mut commands);
                commands.push(vec![
                    "input".to_string(),
                    "keyevent".to_string(),
                    "66".to_string(),
                ]);
            }
            '\r' => {}
            '\t' => {
                flush_segment(&mut segment, &mut commands);
                commands.push(vec![
                    "input".to_string(),
                    "keyevent".to_string(),
                    "61".to_string(),
                ]);
            }
            ' ' => segment.push_str("%s"),
            c if c.is_control() => {
                return Err(GuestError::InvalidTextInput {
                    reason: format!("disallowed control character U+{:04X}", c as u32),
                });
            }
            c => segment.push(c),
        }
    }
    flush_segment(&mut segment, &mut commands);
    Ok(commands)
}

pub fn send_paste_keyevent(adb: &AdbClient) -> GuestResult<()> {
    adb.shell_timeout(&["input", "keyevent", "279"], CLIPBOARD_CMD_TIMEOUT)?;
    Ok(())
}

pub fn send_copy_keyevent(adb: &AdbClient) -> GuestResult<()> {
    adb.shell_timeout(&["input", "keyevent", "278"], CLIPBOARD_CMD_TIMEOUT)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_loop_guard_suppresses_identical_hash_and_allows_updates() {
        let start = Instant::now();
        let mut guard = ClipboardSyncGuard::new(Duration::from_secs(5));

        assert!(guard
            .should_sync_at("hello world", ClipboardOrigin::Host, start)
            .expect("initial sync"));
        assert!(!guard
            .should_sync_at("hello world", ClipboardOrigin::Guest, start + Duration::from_millis(50))
            .expect("echo suppressed"));
        assert!(!guard
            .should_sync_at("hello world", ClipboardOrigin::Host, start + Duration::from_secs(1))
            .expect("duplicate within window suppressed"));
        assert!(guard
            .should_sync_at("hello world", ClipboardOrigin::Host, start + Duration::from_secs(6))
            .expect("same origin allowed after window"));
        assert!(guard
            .should_sync_at("different", ClipboardOrigin::Guest, start + Duration::from_secs(6))
            .expect("new text synced"));
        assert!(!guard
            .should_sync_at("", ClipboardOrigin::Host, start + Duration::from_secs(7))
            .expect("empty ignored"));
    }

    #[test]
    fn enforces_one_mib_payload_cap() {
        let mut guard = ClipboardSyncGuard::default();
        let oversized = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
        let err = guard
            .should_sync(&oversized, ClipboardOrigin::Host)
            .unwrap_err();
        assert!(matches!(err, GuestError::ClipboardTooLarge { .. }));
    }

    #[test]
    fn encodes_input_text_and_rejects_control_chars() {
        let cmds = encode_input_text_commands("Привет world\n\t$(rm -rf)").expect("encode");
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[0], vec!["input", "text", "Привет%sworld"]);
        assert_eq!(cmds[1], vec!["input", "keyevent", "66"]);
        assert_eq!(cmds[2], vec!["input", "keyevent", "61"]);
        assert_eq!(cmds[3], vec!["input", "text", "$(rm%s-rf)"]);

        assert!(matches!(
            encode_input_text_commands("bad\x00byte"),
            Err(GuestError::InvalidTextInput { .. })
        ));
    }
}
