//! QemuPlay GTK4 desktop application entrypoint.

mod app;
mod assets;
mod controls_editor;
mod dialogs;
mod macro_window;
mod multi_instance_window;
mod player_window;
mod pointer_lock;
mod settings_window;
mod setup_wizard;
mod state;
mod sync_window;
mod viewport;

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use qp_core::models::InstanceId;
use qp_core::paths::AppPaths;
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::prelude::*;
use tracing_subscriber::EnvFilter;

use crate::app::LaunchOptions;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LOG_BACKUPS: u32 = 3;

struct RotatingLogWriter {
    path: PathBuf,
    file: Arc<Mutex<(File, u64)>>,
}

impl RotatingLogWriter {
    fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        rotate_if_needed(&path)?;
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file: Arc::new(Mutex::new((file, written))),
        })
    }
}

struct RotatingGuard<'a> {
    writer: &'a RotatingLogWriter,
}

impl Write for RotatingGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self.writer.file.lock();
        if guard.1.saturating_add(buf.len() as u64) > MAX_LOG_BYTES {
            let _ = guard.0.flush();
            if rotate_if_needed(&self.writer.path).is_ok() {
                if let Ok(next) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.writer.path)
                {
                    guard.0 = next;
                    guard.1 = 0;
                }
            }
        }
        let n = guard.0.write(buf)?;
        guard.1 = guard.1.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.file.lock().0.flush()
    }
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = RotatingGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingGuard { writer: self }
    }
}

fn rotate_if_needed(path: &Path) -> io::Result<()> {
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if len < MAX_LOG_BYTES {
        return Ok(());
    }
    for idx in (1..=MAX_LOG_BACKUPS).rev() {
        let src = if idx == 1 {
            path.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{}", path.display(), idx - 1))
        };
        let dst = PathBuf::from(format!("{}.{}", path.display(), idx));
        if src.exists() {
            fs::rename(&src, &dst)?;
        }
    }
    Ok(())
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_target(false);

    let log_path = AppPaths::from_xdg()
        .ok()
        .map(|p| p.logs_dir().join("qemuplay.log"));

    if let Some(path) = log_path {
        if let Ok(writer) = RotatingLogWriter::open(path) {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stderr_layer)
                .with(file_layer)
                .try_init();
            return;
        }
    }

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .try_init();
}

fn parse_cli(args: impl Iterator<Item = String>) -> Result<Option<LaunchOptions>, String> {
    let mut opts = LaunchOptions::default();
    let mut it = args;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                let _ = writeln!(io::stdout(), "{} {}", qp_core::APP_NAME, qp_core::APP_VERSION);
                return Ok(None);
            }
            "--help" | "-h" => {
                let _ = writeln!(
                    io::stdout(),
                    "{} {}\n\nUsage:\n  qemuplay [OPTIONS]\n\nOptions:\n  --instance <id>   Open a specific instance profile\n  --launch <pkg>    Start Android and launch an app package\n  --start           Start the active Android instance immediately (default)
  --no-start        Open the window without auto-starting Android\n  --fullscreen      Open the player window in fullscreen mode\n  --manager         Open Multi-Instance Manager on startup\n  --setup           Run the first-time setup wizard\n  --provision       Prepare Android runtime assets and exit\n  --panel <name>    Open a panel on startup (settings, manager, macros, sync, controls, guide, gps, media, gamepad)\n  --version         Print version and exit\n  --help            Print this help message",
                    qp_core::APP_NAME,
                    qp_core::APP_VERSION
                );
                return Ok(None);
            }
            "--manager" => opts.open_manager = true,
            "--setup" => opts.force_setup = true,
            "--start" => opts.auto_start = true,
            "--no-start" => opts.no_start = true,
            "--fullscreen" => opts.start_fullscreen = true,
            "--provision" => opts.provision_only = true,
            "--panel" => {
                let val = it
                    .next()
                    .ok_or_else(|| "--panel requires a panel name".to_string())?;
                opts.open_panel = Some(val);
            }
            "--instance" => {
                let val = it
                    .next()
                    .ok_or_else(|| "--instance requires an instance ID".to_string())?;
                let id = InstanceId::new(val).map_err(|e| e.to_string())?;
                opts.instance_id = Some(id);
            }
            "--launch" => {
                let pkg = it
                    .next()
                    .ok_or_else(|| "--launch requires a package name".to_string())?;
                if pkg.trim().is_empty() {
                    return Err("--launch package name cannot be empty".to_string());
                }
                opts.launch_pkg = Some(pkg);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }
    Ok(Some(opts))
}

fn main() {
    // GTK4's Vulkan renderer throttles high-refresh DMABUF presentation on Wayland;
    // the GL renderer ("gl", replacing deprecated alias "ngl") hits full 240 Hz cadence.
    if std::env::var_os("GSK_RENDERER").is_none() {
        std::env::set_var("GSK_RENDERER", "gl");
    }
    init_logging();
    let opts = match parse_cli(std::env::args().skip(1)) {
        Ok(Some(o)) => o,
        Ok(None) => return,
        Err(err) => {
            let _ = writeln!(io::stderr(), "error: {err}");
            std::process::exit(2);
        }
    };
    if opts.provision_only {
        let code = app::run_provision(opts.instance_id);
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    let code = app::run(opts);
    if code != 0 {
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_log_writer_tracks_written_bytes_and_rotates() {
        let dir = std::env::temp_dir().join(format!(
            "qp_rot_log_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("qemuplay.log");
        let writer = RotatingLogWriter::open(path.clone()).expect("open writer");
        let chunk = vec![b'a'; 1024];
        {
            let mut g = writer.make_writer();
            g.write_all(&chunk).expect("write initial");
            g.flush().expect("flush");
        }
        assert_eq!(writer.file.lock().1, 1024);

        // Simulate file approaching MAX_LOG_BYTES so next write crosses the threshold.
        writer.file.lock().1 = MAX_LOG_BYTES - 10;
        let _ = fs::write(&path, vec![b'b'; MAX_LOG_BYTES as usize]);
        {
            let mut g = writer.make_writer();
            g.write_all(b"0123456789abcdef").expect("write rotating");
            g.flush().expect("flush rotated");
        }
        assert!(path.with_extension("log.1").is_file());
        assert_eq!(writer.file.lock().1, 16);
        let _ = fs::remove_dir_all(&dir);
    }
}
