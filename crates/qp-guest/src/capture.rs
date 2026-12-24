//! Pure-Rust PNG screenshot encoding, optional FFmpeg JPEG/WebP encoding, and FFmpeg-backed
//! screen recording with free-space monitoring and graceful container finalization.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::Local;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Crc};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use qp_core::models::ScreenshotFormat;
use qp_core::paths::sanitize_filename;
use tempfile::NamedTempFile;

use crate::media::resolve_unique_path;
use crate::{GuestError, GuestResult};

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
/// Minimum free disk space required to start or continue recording (100 MiB).
pub const MIN_RECORDING_FREE_BYTES: u64 = 100 * 1024 * 1024;
const SPACE_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const STOP_EOF_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_SIGINT_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_SIGTERM_TIMEOUT: Duration = Duration::from_secs(3);
const SCREENSHOT_ENCODE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecordingContainer {
    #[default]
    Mp4,
    Mkv,
}

impl RecordingContainer {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecordingConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub output_dir: PathBuf,
    pub app_name: String,
    pub container: RecordingContainer,
    pub bitrate_kbps: u32,
    pub capture_audio: bool,
    pub audio_source: Option<String>,
}

/// Encodes an 8-bit straight RGBA pixel buffer as a valid PNG image using only `flate2`.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> GuestResult<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(GuestError::ImageEncodeFailed {
            detail: "image dimensions must be non-zero".to_string(),
        });
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| GuestError::ImageEncodeFailed {
            detail: "image width overflows buffer size".to_string(),
        })?;
    let expected_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| GuestError::ImageEncodeFailed {
            detail: "image dimensions overflow buffer size".to_string(),
        })?;
    if rgba.len() != expected_len {
        return Err(GuestError::ImageEncodeFailed {
            detail: format!("expected {expected_len} RGBA bytes, got {}", rgba.len()),
        });
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    for row in rgba.chunks_exact(row_bytes) {
        encoder
            .write_all(&[0u8])
            .map_err(|e| GuestError::ImageEncodeFailed {
                detail: e.to_string(),
            })?;
        encoder
            .write_all(row)
            .map_err(|e| GuestError::ImageEncodeFailed {
                detail: e.to_string(),
            })?;
    }
    let compressed = encoder
        .finish()
        .map_err(|e| GuestError::ImageEncodeFailed {
            detail: e.to_string(),
        })?;

    let mut png = Vec::with_capacity(8 + 25 + 12 + compressed.len() + 12);
    png.extend_from_slice(&PNG_SIGNATURE);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // color type RGBA
    ihdr[10] = 0; // deflate compression
    ihdr[11] = 0; // adaptive filter
    ihdr[12] = 0; // no interlacing
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &compressed);
    write_png_chunk(&mut png, b"IEND", &[]);

    Ok(png)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);

    let mut crc = Crc::new();
    crc.update(chunk_type);
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

/// Saves an RGBA framebuffer screenshot as PNG (pure Rust) or JPEG (via `ffmpeg`).
pub fn save_screenshot_rgba(
    width: u32,
    height: u32,
    rgba_bytes: &[u8],
    output_dir: &Path,
    format_jpg: bool,
) -> GuestResult<PathBuf> {
    let format = if format_jpg {
        ScreenshotFormat::Jpeg
    } else {
        ScreenshotFormat::Png
    };
    save_screenshot_rgba_named(width, height, rgba_bytes, output_dir, "QemuPlay", format, 90)
}

/// Saves an RGBA screenshot using `<app_name>_Screenshot_%Y.%m.%d_%H.%M.%S.<ext>` atomically.
/// Returns `FfmpegUnavailable` if JPEG/WebP is requested without `ffmpeg` on `PATH` instead of
/// writing mismatched PNG bytes.
pub fn save_screenshot_rgba_named(
    width: u32,
    height: u32,
    rgba_bytes: &[u8],
    output_dir: &Path,
    app_name: &str,
    format: ScreenshotFormat,
    jpeg_quality: u8,
) -> GuestResult<PathBuf> {
    fs::create_dir_all(output_dir).map_err(|source| GuestError::io_path(output_dir, source))?;

    let ext = match format {
        ScreenshotFormat::Png => "png",
        ScreenshotFormat::Jpeg => "jpg",
        ScreenshotFormat::Webp => "webp",
    };
    let safe_app = sanitize_filename(if app_name.trim().is_empty() {
        "QemuPlay"
    } else {
        app_name.trim()
    });
    let stamp = Local::now().format("%Y.%m.%d_%H.%M.%S");
    let filename = format!("{safe_app}_Screenshot_{stamp}.{ext}");
    let dest = resolve_unique_path(output_dir, &filename);

    match format {
        ScreenshotFormat::Png => {
            let encoded = encode_png_rgba(width, height, rgba_bytes)?;
            write_file_atomically(output_dir, &dest, &encoded)?;
        }
        ScreenshotFormat::Jpeg | ScreenshotFormat::Webp => {
            let ffmpeg = detect_ffmpeg().ok_or(GuestError::FfmpegUnavailable)?;
            let encoded_tmp = NamedTempFile::new_in(output_dir)
                .map_err(|source| GuestError::io_path(output_dir, source))?;
            let tmp_path = encoded_tmp.path().to_path_buf();
            let mut cmd = Command::new(ffmpeg);
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &format!("{width}x{height}"),
                "-i",
                "pipe:0",
                "-frames:v",
                "1",
            ]);
            if matches!(format, ScreenshotFormat::Jpeg) {
                let q = jpeg_quality.clamp(70, 100);
                let qscale = ((100u16 - q as u16) / 3 + 2).clamp(2, 31);
                cmd.args(["-f", "image2", "-c:v", "mjpeg", "-q:v", &qscale.to_string()]);
            } else {
                let q = jpeg_quality.clamp(1, 100);
                cmd.args(["-f", "webp", "-c:v", "libwebp", "-quality", &q.to_string()]);
            }
            cmd.arg(&tmp_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            let mut child = cmd
                .spawn()
                .map_err(|source| GuestError::io_path(&tmp_path, source))?;
            let stderr_handle = child.stderr.take().map(spawn_bounded_stderr_drain);
            let stdin_owned = rgba_bytes.to_vec();
            let stdin_handle = child.stdin.take().map(|mut stdin| {
                thread::Builder::new()
                    .name("qp-ffmpeg-stdin".to_string())
                    .spawn(move || stdin.write_all(&stdin_owned))
                    .ok()
            });

            let status = match wait_with_timeout(&mut child, SCREENSHOT_ENCODE_TIMEOUT)? {
                Some(st) => st,
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(Some(jh)) = stdin_handle {
                        let _ = jh.join();
                    }
                    if let Some(sh) = stderr_handle {
                        let _ = sh.join();
                    }
                    return Err(GuestError::ImageEncodeFailed {
                        detail: "ffmpeg screenshot encoding timed out after 15 s".to_string(),
                    });
                }
            };
            let stdin_err = stdin_handle
                .flatten()
                .and_then(|jh| jh.join().ok())
                .and_then(Result::err);
            let stderr_text = stderr_handle
                .and_then(|jh| jh.join().ok())
                .unwrap_or_default();
            if !status.success() {
                return Err(GuestError::ImageEncodeFailed {
                    detail: if stderr_text.is_empty() {
                        stdin_err
                            .map(|e| format!("failed to send RGBA pixels to ffmpeg: {e}"))
                            .unwrap_or_else(|| format!("ffmpeg exited with {status}"))
                    } else {
                        stderr_text
                    },
                });
            }
            if let Some(source) = stdin_err {
                return Err(GuestError::ImageEncodeFailed {
                    detail: format!("failed to send RGBA pixels to ffmpeg: {source}"),
                });
            }
            encoded_tmp
                .persist(&dest)
                .map_err(|err| GuestError::io_path(&dest, err.error))?;
        }
    }

    Ok(dest)
}

fn write_file_atomically(dir: &Path, dest: &Path, bytes: &[u8]) -> GuestResult<()> {
    let mut tmp = NamedTempFile::new_in(dir).map_err(|source| GuestError::io_path(dir, source))?;
    tmp.write_all(bytes)
        .map_err(|source| GuestError::io_path(tmp.path(), source))?;
    tmp.as_file()
        .sync_all()
        .map_err(|source| GuestError::io_path(tmp.path(), source))?;
    tmp.persist(dest)
        .map_err(|err| GuestError::io_path(dest, err.error))?;
    Ok(())
}

/// Locates `ffmpeg` on `PATH` if installed.
pub fn detect_ffmpeg() -> Option<PathBuf> {
    which::which("ffmpeg").ok()
}

/// Active screen recording session streaming raw RGBA frames into `ffmpeg`.
pub struct ScreenRecorder {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr_handle: Option<JoinHandle<String>>,
    output_dir: PathBuf,
    output_path: PathBuf,
    expected_frame_bytes: usize,
    started_at: Instant,
    last_space_check: Instant,
    frame_count: u64,
    stopped: bool,
}

impl ScreenRecorder {
    /// Validates disk space and `ffmpeg` availability, then starts recording to MP4/MKV.
    pub fn start(config: RecordingConfig) -> GuestResult<Self> {
        let ffmpeg = detect_ffmpeg().ok_or(GuestError::FfmpegUnavailable)?;
        if config.width == 0 || config.height == 0 || config.fps == 0 {
            return Err(GuestError::RecorderFailed {
                detail: "recording width, height, and fps must be greater than zero".to_string(),
            });
        }
        let expected_frame_bytes = (config.width as usize)
            .checked_mul(config.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| GuestError::RecorderFailed {
                detail: "recording frame dimensions overflow memory size".to_string(),
            })?;

        fs::create_dir_all(&config.output_dir)
            .map_err(|source| GuestError::io_path(&config.output_dir, source))?;
        let available = fs2::available_space(&config.output_dir)
            .map_err(|source| GuestError::io_path(&config.output_dir, source))?;
        if available < MIN_RECORDING_FREE_BYTES {
            return Err(GuestError::InsufficientSpace {
                required_bytes: MIN_RECORDING_FREE_BYTES,
                available_bytes: available,
            });
        }

        let safe_app = sanitize_filename(if config.app_name.trim().is_empty() {
            "QemuPlay"
        } else {
            config.app_name.trim()
        });
        let stamp = Local::now().format("%Y.%m.%d_%H.%M.%S");
        let filename = format!("{safe_app}_Recording_{stamp}.{}", config.container.extension());
        let output_path = resolve_unique_path(&config.output_dir, &filename);

        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s",
            &format!("{}x{}", config.width, config.height),
            "-r",
            &config.fps.to_string(),
            "-i",
            "pipe:0",
        ]);

        if config.capture_audio {
            let source = config.audio_source.as_deref().unwrap_or("default");
            cmd.args(["-f", "pulse", "-i", source]);
        }

        cmd.args([
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            &format!("{}k", config.bitrate_kbps.max(500)),
        ]);

        if config.capture_audio {
            cmd.args(["-c:a", "aac", "-b:a", "128k"]);
        }
        if matches!(config.container, RecordingContainer::Mp4) {
            cmd.args(["-movflags", "+faststart"]);
        }

        cmd.arg(&output_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|source| GuestError::RecorderFailed {
            detail: format!("failed to launch ffmpeg: {source}"),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            GuestError::RecorderFailed {
                detail: "failed to open ffmpeg stdin pipe".to_string(),
            }
        })?;
        // Continuously drain ffmpeg stderr on a side thread so >64 KiB warnings never block the pipe.
        let stderr_handle = child.stderr.take().map(spawn_bounded_stderr_drain);

        let now = Instant::now();
        tracing::info!(
            path = %output_path.display(),
            width = config.width,
            height = config.height,
            fps = config.fps,
            audio = config.capture_audio,
            "screen recording started"
        );

        Ok(Self {
            child,
            stdin: Some(stdin),
            stderr_handle,
            output_dir: config.output_dir,
            output_path,
            expected_frame_bytes,
            started_at: now,
            last_space_check: now,
            frame_count: 0,
            stopped: false,
        })
    }

    /// Writes a single RGBA frame into the encoder pipe and checks disk headroom periodically.
    pub fn push_frame_rgba(&mut self, rgba: &[u8]) -> GuestResult<()> {
        if rgba.len() != self.expected_frame_bytes {
            return Err(GuestError::RecorderFailed {
                detail: format!(
                    "frame size mismatch: expected {} bytes, got {}",
                    self.expected_frame_bytes,
                    rgba.len()
                ),
            });
        }
        if self.last_space_check.elapsed() >= SPACE_CHECK_INTERVAL {
            self.last_space_check = Instant::now();
            let available = fs2::available_space(&self.output_dir)
                .map_err(|source| GuestError::io_path(&self.output_dir, source))?;
            if available < MIN_RECORDING_FREE_BYTES {
                if let Err(err) = self.finalize_process() {
                    tracing::warn!(?err, "failed to finalize recording after low disk space");
                }
                return Err(GuestError::InsufficientSpace {
                    required_bytes: MIN_RECORDING_FREE_BYTES,
                    available_bytes: available,
                });
            }
        }
        let stdin = self.stdin.as_mut().ok_or_else(|| GuestError::RecorderFailed {
            detail: "recorder pipe is already closed".to_string(),
        })?;
        stdin.write_all(rgba).map_err(|source| {
            let detail = match source.kind() {
                io::ErrorKind::BrokenPipe => "ffmpeg closed input pipe unexpectedly".to_string(),
                _ => format!("failed to write video frame: {source}"),
            };
            GuestError::RecorderFailed { detail }
        })?;
        self.frame_count += 1;
        Ok(())
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }

    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    pub fn is_running(&mut self) -> bool {
        !self.stopped && matches!(self.child.try_wait(), Ok(None))
    }

    /// Finalizes the recording cleanly: stdin EOF -> wait -> SIGINT -> SIGTERM -> SIGKILL.
    pub fn stop(mut self) -> GuestResult<PathBuf> {
        let status = self.finalize_process()?;
        let stderr = self.take_stderr_tail();
        if !status.success() {
            return Err(GuestError::RecorderFailed {
                detail: format!("ffmpeg exited with {status}: {stderr}"),
            });
        }
        let meta = fs::metadata(&self.output_path)
            .map_err(|source| GuestError::io_path(&self.output_path, source))?;
        if meta.len() == 0 {
            return Err(GuestError::RecorderFailed {
                detail: "recording file is empty".to_string(),
            });
        }
        tracing::info!(
            path = %self.output_path.display(),
            frames = self.frame_count,
            bytes = meta.len(),
            "screen recording finalized"
        );
        Ok(self.output_path.clone())
    }

    fn finalize_process(&mut self) -> GuestResult<std::process::ExitStatus> {
        self.stopped = true;
        drop(self.stdin.take());

        if let Some(status) = wait_with_timeout(&mut self.child, STOP_EOF_TIMEOUT)? {
            return Ok(status);
        }

        let pid = Pid::from_raw(self.child.id() as i32);
        if let Err(err) = kill(pid, Signal::SIGINT) {
            tracing::debug!(?err, "SIGINT to ffmpeg failed");
        }
        if let Some(status) = wait_with_timeout(&mut self.child, STOP_SIGINT_TIMEOUT)? {
            return Ok(status);
        }

        if let Err(err) = kill(pid, Signal::SIGTERM) {
            tracing::debug!(?err, "SIGTERM to ffmpeg failed");
        }
        if let Some(status) = wait_with_timeout(&mut self.child, STOP_SIGTERM_TIMEOUT)? {
            return Ok(status);
        }

        if let Err(err) = self.child.kill() {
            tracing::debug!(?err, "SIGKILL to ffmpeg failed");
        }
        self.child.wait().map_err(GuestError::io)
    }

    fn take_stderr_tail(&mut self) -> String {
        self.stderr_handle
            .take()
            .and_then(|jh| jh.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        if !self.stopped {
            if let Err(err) = self.finalize_process() {
                tracing::debug!(?err, "failed to stop screen recorder on drop");
            }
        }
        let _ = self.take_stderr_tail();
    }
}

fn spawn_bounded_stderr_drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<String> {
    thread::Builder::new()
        .name("qp-ffmpeg-stderr".to_string())
        .spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        tail.extend_from_slice(&buf[..n]);
                        if tail.len() > MAX_STDERR_TAIL_BYTES {
                            let drop_n = tail.len() - MAX_STDERR_TAIL_BYTES;
                            tail.drain(..drop_n);
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&tail).trim().to_string()
        })
        .unwrap_or_else(|_| thread::spawn(String::new))
}

fn wait_with_timeout(
    child: &mut Child,
    timeout: Duration,
) -> GuestResult<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait().map_err(GuestError::io)? {
            Some(status) => return Ok(Some(status)),
            None if Instant::now() >= deadline => return Ok(None),
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    #[test]
    fn encodes_valid_png_with_verified_crc_and_pixel_roundtrip() {
        let width = 3u32;
        let height = 2u32;
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255,
            10, 20, 30, 128, 200, 210, 220, 255, 0, 0, 0, 0,
        ];

        let png = encode_png_rgba(width, height, &rgba).expect("encode png");
        assert_eq!(&png[..8], &PNG_SIGNATURE);

        let mut offset = 8usize;
        let mut saw_ihdr = false;
        let mut saw_iend = false;
        let mut idat = Vec::new();
        let mut decoded_dims = None;

        while offset < png.len() {
            let len = u32::from_be_bytes(png[offset..offset + 4].try_into().unwrap()) as usize;
            let chunk_type: &[u8; 4] = png[offset + 4..offset + 8].try_into().unwrap();
            let data = &png[offset + 8..offset + 8 + len];
            let stored_crc =
                u32::from_be_bytes(png[offset + 8 + len..offset + 12 + len].try_into().unwrap());

            let mut crc = Crc::new();
            crc.update(chunk_type);
            crc.update(data);
            assert_eq!(crc.sum(), stored_crc, "CRC mismatch in {:?}", chunk_type);

            match chunk_type {
                b"IHDR" => {
                    saw_ihdr = true;
                    let w = u32::from_be_bytes(data[0..4].try_into().unwrap());
                    let h = u32::from_be_bytes(data[4..8].try_into().unwrap());
                    assert_eq!(data[8], 8);
                    assert_eq!(data[9], 6);
                    decoded_dims = Some((w, h));
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => {
                    saw_iend = true;
                    assert_eq!(len, 0);
                }
                _ => {}
            }
            offset += 12 + len;
        }

        assert!(saw_ihdr && saw_iend);
        assert_eq!(decoded_dims, Some((width, height)));

        let mut decoder = ZlibDecoder::new(&idat[..]);
        let mut raw_scanlines = Vec::new();
        decoder
            .read_to_end(&mut raw_scanlines)
            .expect("inflate IDAT");
        let row_stride = width as usize * 4;
        assert_eq!(raw_scanlines.len(), height as usize * (1 + row_stride));
        for y in 0..height as usize {
            let line = &raw_scanlines[y * (1 + row_stride)..(y + 1) * (1 + row_stride)];
            assert_eq!(line[0], 0);
            assert_eq!(&line[1..], &rgba[y * row_stride..(y + 1) * row_stride]);
        }
    }

    #[test]
    fn saves_png_screenshot_atomically() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rgba = vec![42u8; 4 * 4 * 4];
        let saved = save_screenshot_rgba(4, 4, &rgba, tmp.path(), false).expect("save png");
        assert!(saved.is_file());
        assert_eq!(saved.extension().and_then(|e| e.to_str()), Some("png"));
        let bytes = fs::read(&saved).expect("read png");
        assert_eq!(&bytes[..8], &PNG_SIGNATURE);
    }

    #[test]
    fn rejects_mismatched_buffer_size() {
        let err = encode_png_rgba(4, 4, &[0u8; 10]).unwrap_err();
        assert!(matches!(err, GuestError::ImageEncodeFailed { .. }));
    }

    #[test]
    fn rejects_zero_dimensions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(save_screenshot_rgba(0, 4, &[], tmp.path(), false).is_err());
    }

    #[test]
    fn bounded_stderr_drain_handles_large_output_without_deadlock() {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "head -c 163840 /dev/zero | tr '\\0' 'e' >&2",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let jh = spawn_bounded_stderr_drain(child.stderr.take().expect("stderr"));
        assert!(child.wait().expect("wait").success());
        let tail = jh.join().expect("join");
        assert_eq!(tail.len(), MAX_STDERR_TAIL_BYTES);
        assert!(tail.bytes().all(|b| b == b'e'));
    }

    #[test]
    fn saves_real_jpeg_and_mp4_when_ffmpeg_available() {
        if detect_ffmpeg().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let rgba = vec![120u8; 64 * 64 * 4];
        let jpg_path = save_screenshot_rgba(64, 64, &rgba, tmp.path(), true).expect("save jpg");
        assert_eq!(jpg_path.extension().and_then(|e| e.to_str()), Some("jpg"));
        let jpg_bytes = fs::read(&jpg_path).expect("read jpg");
        assert_eq!(&jpg_bytes[..3], &[0xFF, 0xD8, 0xFF]);

        let mut recorder = ScreenRecorder::start(RecordingConfig {
            width: 64,
            height: 64,
            fps: 30,
            output_dir: tmp.path().to_path_buf(),
            app_name: "TestGame".to_string(),
            container: RecordingContainer::Mp4,
            bitrate_kbps: 500,
            capture_audio: false,
            audio_source: None,
        })
        .expect("start recorder");
        for _ in 0..3 {
            recorder.push_frame_rgba(&rgba).expect("push frame");
        }
        let mp4_path = recorder.stop().expect("stop recorder");
        assert!(mp4_path.is_file());
        assert!(fs::metadata(&mp4_path).expect("mp4 meta").len() > 0);
    }
}
