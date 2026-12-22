//! Single-instance QEMU process lifecycle: exclusive lock, session isolation (`setsid`),
//! boot milestone monitoring, crash detection, and scoped graceful shutdown.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use fs2::FileExt;
use nix::sched::{sched_setaffinity, CpuSet};
use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;
use parking_lot::{Mutex, RwLock};
use qp_core::models::{BootMilestone, InstanceId, PlayerState};
use qp_guest::AdbClient;

use crate::command::{build_qemu_command, VmLaunchSpec};
use crate::dbus_display::{
    DbusDisplayClient, FrameMailbox, FrameMetrics, FrameStatsSnapshot, QemuInputSender,
};
use crate::qmp::QmpClient;
use crate::{QemuError, QemuResult};

const QMP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DBUS_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PRE_BOOT_STOP_TIMEOUT: Duration = Duration::from_millis(1500);
const POST_BOOT_STOP_TIMEOUT: Duration = Duration::from_secs(4);
const ESCALATION_WAIT: Duration = Duration::from_millis(1500);
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(200);
const NO_ADB_GRAPHICS_FALLBACK_TIMEOUT: Duration = Duration::from_secs(18);
const SERIAL_TAIL_LINES: usize = 200;
/// Counters CachyOS `ananicy-cpp` `Heavy_CPU` (`nice=+9`) demotion when `RLIMIT_NICE` permits.
const QEMU_THREAD_NICE_TARGET: i32 = -5;

/// Optional ADB readiness probe used only when the user explicitly enables ADB.
#[derive(Debug, Clone)]
pub struct AdbBootProbe {
    pub adb_path: PathBuf,
    pub host_port: u16,
}

/// Lifecycle updates streamed from `InstanceRunner` to the shell/UI.
#[derive(Debug, Clone)]
pub enum LifecycleEvent {
    StateChanged(PlayerState),
    Milestone(BootMilestone),
    ForegroundAppChanged {
        package: String,
        label: Option<String>,
    },
    AppIconReceived {
        package: String,
        data: Vec<u8>,
    },
    AppStopped(String),
    ImeStateChanged(bool),
    Crashed {
        exit_code: Option<i32>,
        signal: Option<i32>,
        serial_tail: String,
    },
    Stopped,
}

/// Cloneable handle for sending single-line `QP_CMD:*` control commands over `serial.sock`.
#[derive(Clone)]
pub struct GuestCommandSender {
    sock_path: PathBuf,
    stream: Arc<Mutex<Option<UnixStream>>>,
}

impl GuestCommandSender {
    /// Sends a single-line control command (`QP_CMD:...`) to the guest over `serial.sock`.
    pub fn send_command(&self, cmd: &str) -> QemuResult<()> {
        if cmd.contains('\n') || cmd.contains('\r') || cmd.trim().is_empty() {
            return Err(QemuError::InvalidConfig(
                "guest control command must be a non-empty single line".to_string(),
            ));
        }
        let payload = format!("{cmd}\n");
        let mut guard = self.stream.lock();
        if let Some(ref mut stream) = *guard {
            if stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok() {
                return Ok(());
            }
        }
        // Reconnect once if the previous socket handle closed unexpectedly.
        let mut stream = UnixStream::connect(&self.sock_path)
            .map_err(|err| QemuError::io_path(&self.sock_path, err))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|err| QemuError::io_path(&self.sock_path, err))?;
        stream
            .write_all(payload.as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|err| QemuError::io_path(&self.sock_path, err))?;
        *guard = Some(stream);
        Ok(())
    }
}

/// Owns a single running QEMU instance, its exclusive lock, P2P D-Bus display client, and
/// lifecycle monitor thread.
pub struct InstanceRunner {
    instance_id: InstanceId,
    _instance_lock: File,
    child: Arc<Mutex<Option<Child>>>,
    pid: u32,
    display: Option<DbusDisplayClient>,
    qmp_sock: PathBuf,
    serial_sock: PathBuf,
    serial_ctrl: Arc<Mutex<Option<UnixStream>>>,
    serial_drain_handle: Option<JoinHandle<()>>,
    serial_log: PathBuf,
    stderr_log: PathBuf,
    pid_file: PathBuf,
    state: Arc<RwLock<PlayerState>>,
    boot_completed: Arc<AtomicBool>,
    graphics_ready_at: Arc<Mutex<Option<Instant>>>,
    stop_requested: Arc<AtomicBool>,
    stop_complete: Arc<AtomicBool>,
    monitor_handle: Option<JoinHandle<()>>,
    event_tx: Sender<LifecycleEvent>,
}

impl InstanceRunner {
    /// Launches QEMU in its own session (`setsid`), connects QMP and P2P D-Bus Display1,
    /// and starts background boot-milestone / crash monitoring.
    pub fn start(
        spec: &VmLaunchSpec,
        frame_mailbox: FrameMailbox,
        event_tx: Sender<LifecycleEvent>,
        adb_probe: Option<AdbBootProbe>,
    ) -> QemuResult<Self> {
        let id = spec.settings.instance_id.clone();
        spec.paths
            .ensure_instance_dirs(&id)
            .map_err(|err| QemuError::InvalidConfig(err.to_string()))?;

        let lock_path = spec.paths.instance_lock(&id);
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| QemuError::io_path(&lock_path, err))?;
        lock_file
            .try_lock_exclusive()
            .map_err(|_| QemuError::InstanceAlreadyRunning {
                instance_id: id.to_string(),
            })?;

        let qmp_sock = spec.paths.qmp_sock(&id);
        let pid_file = spec.paths.instance_runtime_dir(&id).join("qemu.pid");
        reap_orphaned_instance_qemu(&id, &spec.userdata_path, &qmp_sock, &pid_file);

        if qmp_sock.exists() {
            if let Err(err) = fs::remove_file(&qmp_sock) {
                tracing::debug!(?err, path = %qmp_sock.display(), "failed to remove stale QMP socket");
            }
        }
        let serial_sock = spec.paths.serial_sock(&id);
        if serial_sock.exists() {
            if let Err(err) = fs::remove_file(&serial_sock) {
                tracing::debug!(?err, path = %serial_sock.display(), "failed to remove stale serial socket");
            }
        }
        let serial_log = spec.paths.serial_log(&id);
        let stderr_log = spec.paths.qemu_stderr_log(&id);

        let stderr_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&stderr_log)
            .map_err(|err| QemuError::io_path(&stderr_log, err))?;
        let stderr_dup = stderr_file
            .try_clone()
            .map_err(|err| QemuError::io_path(&stderr_log, err))?;

        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&serial_log)
            .map_err(|err| QemuError::io_path(&serial_log, err))?;

        let cmd_spec = build_qemu_command(spec)?;
        let parent_pid = nix::unistd::getpid().as_raw() as u32;
        let child_arc: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let state = Arc::new(RwLock::new(PlayerState::Starting));
        let boot_completed = Arc::new(AtomicBool::new(false));
        let graphics_ready_at = Arc::new(Mutex::new(None));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let stop_complete = Arc::new(AtomicBool::new(false));
        let vcpu_tids_arc: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));

        let (spawn_tx, spawn_rx) = crossbeam_channel::bounded::<QemuResult<u32>>(1);
        let monitor_child = Arc::clone(&child_arc);
        let monitor_state = Arc::clone(&state);
        let monitor_boot = Arc::clone(&boot_completed);
        let monitor_stop = Arc::clone(&stop_requested);
        let monitor_stop_done = Arc::clone(&stop_complete);
        let monitor_tx = event_tx.clone();
        let monitor_vcpu_tids = Arc::clone(&vcpu_tids_arc);
        let monitor_stats_probe = MonitorProbes {
            serial_log: serial_log.clone(),
            adb_probe,
            graphics_ready_at: Arc::clone(&graphics_ready_at),
            vcpu_tids: monitor_vcpu_tids,
        };

        // Spawn QEMU from the long-lived monitor thread so PR_SET_PDEATHSIG(SIGTERM) stays
        // armed across the entire instance lifetime and never fires when start() returns.
        let monitor_handle = std::thread::Builder::new()
            .name(format!("qp-monitor-{id}"))
            .spawn(move || {
                let mut cmd = Command::new(&cmd_spec.program);
                cmd.args(&cmd_spec.args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(stderr_file))
                    .stderr(Stdio::from(stderr_dup));
                for (key, val) in &cmd_spec.env {
                    cmd.env(key, val);
                }
                // Bind child lifetime to this thread and isolate its process group.
                unsafe {
                    cmd.pre_exec(move || {
                        let rc = nix::libc::prctl(
                            nix::libc::PR_SET_PDEATHSIG,
                            nix::libc::SIGTERM as nix::libc::c_ulong,
                            0,
                            0,
                            0,
                        );
                        if rc != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        if nix::unistd::getppid().as_raw() as u32 != parent_pid {
                            return Err(std::io::Error::from_raw_os_error(nix::libc::EPIPE));
                        }
                        nix::unistd::setsid()
                            .map_err(|err| std::io::Error::from_raw_os_error(err as i32))?;
                        Ok(())
                    });
                }
                let child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = spawn_tx.send(Err(QemuError::SpawnFailed(err.to_string())));
                        return;
                    }
                };
                let pid = child.id();
                *monitor_child.lock() = Some(child);
                let _ = spawn_tx.send(Ok(pid));

                monitor_loop(
                    monitor_child,
                    monitor_state,
                    monitor_boot,
                    monitor_stop,
                    monitor_stop_done,
                    monitor_tx,
                    monitor_stats_probe,
                    pid,
                );
            })
            .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

        let pid = match spawn_rx.recv() {
            Ok(Ok(pid)) => pid,
            Ok(Err(err)) => {
                let _ = monitor_handle.join();
                return Err(err);
            }
            Err(_) => {
                let _ = monitor_handle.join();
                return Err(QemuError::SpawnFailed(
                    "monitor thread exited before spawning QEMU".to_string(),
                ));
            }
        };
        let _ = fs::write(&pid_file, pid.to_string());

        let _ = event_tx.send(LifecycleEvent::StateChanged(PlayerState::Starting));
        let _ = event_tx.send(LifecycleEvent::Milestone(BootMilestone::ProcessStarted));
        let _ = event_tx.send(LifecycleEvent::Milestone(BootMilestone::DisksValidated));

        let startup_fail = |err: QemuError,
                            mut qmp_opt: Option<QmpClient>,
                            monitor_handle: JoinHandle<()>|
         -> QemuError {
            stop_requested.store(true, Ordering::SeqCst);
            if let Some(ref mut qmp) = qmp_opt {
                let _ = qmp.quit();
            }
            terminate_process_group_arc(pid, &child_arc);
            stop_complete.store(true, Ordering::SeqCst);
            let _ = monitor_handle.join();
            let _ = fs::remove_file(&pid_file);
            if let Some(excerpt) = read_stderr_excerpt(&stderr_log) {
                return QemuError::SpawnFailed(format!("QEMU exited during startup: {excerpt}"));
            }
            err
        };

        let mut qmp = match QmpClient::connect_with_retry(&qmp_sock, QMP_CONNECT_TIMEOUT) {
            Ok(client) => client,
            Err(err) => return Err(startup_fail(err, None, monitor_handle)),
        };

        let display =
            match DbusDisplayClient::connect(&mut qmp, frame_mailbox, DBUS_CONNECT_TIMEOUT) {
                Ok(client) => client,
                Err(err) => return Err(startup_fail(err, Some(qmp), monitor_handle)),
            };
        match qmp.query_vcpu_tids() {
            Ok(tids) => {
                pin_qemu_threads(pid, &tids);
                *vcpu_tids_arc.lock() = tids;
            }
            Err(err) => {
                tracing::debug!(?err, "query-cpus-fast failed; skipping vCPU pinning");
            }
        }
        drop(qmp);

        let (serial_ctrl, serial_drain_handle) =
            connect_serial_control_socket(&id, &serial_sock, Duration::from_secs(2));

        Ok(Self {
            instance_id: id,
            _instance_lock: lock_file,
            child: child_arc,
            pid,
            display: Some(display),
            qmp_sock,
            serial_sock,
            serial_ctrl,
            serial_drain_handle,
            serial_log,
            stderr_log,
            pid_file,
            state,
            boot_completed,
            graphics_ready_at,
            stop_requested,
            stop_complete,
            monitor_handle: Some(monitor_handle),
            event_tx,
        })
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.instance_id
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn state(&self) -> PlayerState {
        *self.state.read()
    }

    pub fn is_boot_completed(&self) -> bool {
        self.boot_completed.load(Ordering::Relaxed)
    }

    pub fn serial_log_path(&self) -> &Path {
        &self.serial_log
    }

    /// Returns a cloneable handle for sending `QP_CMD:*` control commands over `serial.sock`.
    pub fn guest_cmd_sender(&self) -> GuestCommandSender {
        GuestCommandSender {
            sock_path: self.serial_sock.clone(),
            stream: Arc::clone(&self.serial_ctrl),
        }
    }

    /// Sends a single-line control command (`QP_CMD:...`) to the guest over `serial.sock`.
    pub fn send_guest_command(&self, cmd: &str) -> QemuResult<()> {
        self.guest_cmd_sender().send_command(cmd)
    }

    pub fn stderr_log_path(&self) -> &Path {
        &self.stderr_log
    }

    pub fn input_sender(&self) -> Option<QemuInputSender> {
        self.display.as_ref().map(DbusDisplayClient::input_sender)
    }

    pub fn display_stats(&self) -> Option<FrameStatsSnapshot> {
        self.display.as_ref().map(DbusDisplayClient::stats)
    }

    pub fn display_metrics(&self) -> Option<Arc<FrameMetrics>> {
        self.display.as_ref().map(DbusDisplayClient::metrics)
    }

    pub fn display_event_counts(&self) -> Option<(u64, u64)> {
        self.display.as_ref().map(DbusDisplayClient::event_counts)
    }

    pub fn max_slots(&self) -> i32 {
        self.display
            .as_ref()
            .map(DbusDisplayClient::max_slots)
            .unwrap_or(10)
    }

    /// Marks the graphics pipeline ready once the UI receives its first valid frame.
    pub fn notify_graphics_ready(&self) {
        {
            let mut slot = self.graphics_ready_at.lock();
            if slot.is_none() {
                *slot = Some(Instant::now());
            }
        }
        let _ = self
            .event_tx
            .send(LifecycleEvent::Milestone(BootMilestone::GraphicsReady));
    }

    /// Gracefully stops the VM (`system_powerdown` -> wait 4 s post-boot / 1.5 s pre-boot ->
    /// QMP `quit` -> `SIGTERM` -> `SIGKILL` strictly on this runner's process group).
    pub fn stop(&mut self) {
        if self.stop_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.state.write() = PlayerState::ShuttingDown;
        let _ = self
            .event_tx
            .send(LifecycleEvent::StateChanged(PlayerState::ShuttingDown));

        let wait_budget = if self.boot_completed.load(Ordering::Relaxed) {
            POST_BOOT_STOP_TIMEOUT
        } else {
            PRE_BOOT_STOP_TIMEOUT
        };

        if let Some(ref mut disp) = self.display {
            disp.shutdown();
        }
        self.display = None;
        *self.serial_ctrl.lock() = None;

        if let Ok(mut qmp) = QmpClient::connect_with_retry(&self.qmp_sock, Duration::from_millis(500)) {
            if let Err(err) = qmp.system_powerdown() {
                tracing::debug!(?err, "QMP system_powerdown failed during stop");
            }
        }

        if !wait_for_exit(&self.child, wait_budget) {
            tracing::warn!(pid = self.pid, "graceful powerdown timed out; sending QMP quit");
            if let Ok(mut qmp) =
                QmpClient::connect_with_retry(&self.qmp_sock, Duration::from_millis(500))
            {
                let _ = qmp.quit();
            }
            if !wait_for_exit(&self.child, ESCALATION_WAIT) {
                tracing::warn!(pid = self.pid, "QMP quit timed out; sending SIGTERM to process group");
                let _ = killpg(Pid::from_raw(self.pid as i32), Signal::SIGTERM);
                if !wait_for_exit(&self.child, ESCALATION_WAIT) {
                    tracing::warn!(pid = self.pid, "SIGTERM timed out; sending SIGKILL to process group");
                    let _ = killpg(Pid::from_raw(self.pid as i32), Signal::SIGKILL);
                    if let Some(mut child) = self.child.lock().take() {
                        let _ = child.wait();
                    }
                }
            }
        }

        self.stop_complete.store(true, Ordering::SeqCst);
        if let Some(handle) = self.monitor_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.serial_drain_handle.take() {
            let _ = handle.join();
        }

        let _ = fs::remove_file(&self.qmp_sock);
        let _ = fs::remove_file(&self.serial_sock);
        let _ = fs::remove_file(&self.pid_file);
        *self.state.write() = PlayerState::Stopped;
        let _ = self
            .event_tx
            .send(LifecycleEvent::StateChanged(PlayerState::Stopped));
        let _ = self.event_tx.send(LifecycleEvent::Stopped);
    }
}

impl Drop for InstanceRunner {
    fn drop(&mut self) {
        self.stop();
    }
}

struct MonitorProbes {
    serial_log: PathBuf,
    adb_probe: Option<AdbBootProbe>,
    graphics_ready_at: Arc<Mutex<Option<Instant>>>,
    vcpu_tids: Arc<Mutex<Vec<u32>>>,
}

fn serial_indicates_boot_completed(serial_buf: &str) -> bool {
    serial_buf.contains("QP_BOOT_COMPLETED")
        || serial_buf.contains("sys.boot_completed=1")
        || serial_buf.contains("Boot is finished")
}

fn should_complete_via_graphics_fallback(
    adb_enabled: bool,
    saw_daemon: bool,
    graphics_ready_at: Option<Instant>,
    now: Instant,
) -> bool {
    !adb_enabled
        && saw_daemon
        && graphics_ready_at
            .is_some_and(|t| now.saturating_duration_since(t) >= NO_ADB_GRAPHICS_FALLBACK_TIMEOUT)
}

#[allow(clippy::too_many_arguments)]
fn monitor_loop(
    child_arc: Arc<Mutex<Option<Child>>>,
    state: Arc<RwLock<PlayerState>>,
    boot_completed: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    stop_complete: Arc<AtomicBool>,
    event_tx: Sender<LifecycleEvent>,
    probes: MonitorProbes,
    qemu_pid: u32,
) {
    let mut serial_file: Option<File> = None;
    let mut serial_offset = 0u64;
    let mut serial_buf = String::new();
    let mut serial_watch_pending = String::new();
    let mut icon_reassembly = IconReassemblyState::default();
    let mut saw_kernel = false;
    let mut saw_daemon = false;
    let mut last_adb_check = Instant::now() - Duration::from_secs(5);

    let adb_client = probes.adb_probe.and_then(|cfg| {
        AdbClient::with_binary(cfg.adb_path, cfg.host_port, true).ok()
    });

    loop {
        if stop_requested.load(Ordering::Relaxed) {
            if stop_complete.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        if let Some(exit_status) = try_wait_child(&child_arc) {
            let serial_tail = read_tail_lines(&probes.serial_log, SERIAL_TAIL_LINES);
            if stop_requested.load(Ordering::Relaxed) {
                continue;
            }
            *state.write() = PlayerState::Error;
            let _ = event_tx.send(LifecycleEvent::StateChanged(PlayerState::Error));
            let _ = event_tx.send(LifecycleEvent::Crashed {
                exit_code: exit_status.code(),
                signal: exit_status.signal(),
                serial_tail,
            });
            return;
        }

        let prev_len = serial_buf.len();
        read_new_serial_chunk(
            &probes.serial_log,
            &mut serial_file,
            &mut serial_offset,
            &mut serial_buf,
        );
        if serial_buf.len() > prev_len {
            let delta = &serial_buf[prev_len..];
            for watch_ev in extract_serial_watch_events(
                delta,
                &mut serial_watch_pending,
                &mut icon_reassembly,
            ) {
                let _ = event_tx.send(watch_ev);
            }
        }
        if !saw_kernel
            && (serial_buf.contains("Linux version") || serial_buf.contains("Command line:"))
        {
            saw_kernel = true;
            let _ = event_tx.send(LifecycleEvent::Milestone(BootMilestone::KernelBooting));
        }
        if !saw_daemon
            && (serial_buf.contains("init: starting service")
                || serial_buf.contains("Detecting Android-x86")
                || serial_buf.contains("switch_root"))
        {
            saw_daemon = true;
            let _ = event_tx.send(LifecycleEvent::Milestone(BootMilestone::GuestDaemonReady));
        }
        if !boot_completed.load(Ordering::Relaxed) && serial_indicates_boot_completed(&serial_buf) {
            let tids = probes.vcpu_tids.lock().clone();
            mark_boot_completed(&state, &boot_completed, &event_tx, qemu_pid, &tids);
        }

        if !boot_completed.load(Ordering::Relaxed) && last_adb_check.elapsed() >= Duration::from_secs(2) {
            last_adb_check = Instant::now();
            if let Some(ref adb) = adb_client {
                if adb.is_ready() {
                    if let Ok(val) = adb.get_prop("sys.boot_completed") {
                        if val.trim() == "1" {
                            let tids = probes.vcpu_tids.lock().clone();
                            mark_boot_completed(&state, &boot_completed, &event_tx, qemu_pid, &tids);
                        }
                    }
                }
            }
        }

        if !boot_completed.load(Ordering::Relaxed)
            && should_complete_via_graphics_fallback(
                adb_client.is_some(),
                saw_daemon,
                *probes.graphics_ready_at.lock(),
                Instant::now(),
            )
        {
            tracing::info!("boot completed via graphics-ready fallback (ADB disabled)");
            let tids = probes.vcpu_tids.lock().clone();
            mark_boot_completed(&state, &boot_completed, &event_tx, qemu_pid, &tids);
        }

        // Prevent unbounded buffer growth during very long sessions.
        if serial_buf.len() > 64 * 1024 {
            let keep_from = serial_buf.len() - 16 * 1024;
            let aligned = serial_buf
                .char_indices()
                .find(|(idx, _)| *idx >= keep_from)
                .map(|(idx, _)| idx)
                .unwrap_or(keep_from);
            serial_buf.drain(..aligned);
        }

        std::thread::sleep(MONITOR_POLL_INTERVAL);
    }
}

fn mark_boot_completed(
    state: &RwLock<PlayerState>,
    boot_completed: &AtomicBool,
    event_tx: &Sender<LifecycleEvent>,
    qemu_pid: u32,
    vcpu_tids: &[u32],
) {
    if !boot_completed.swap(true, Ordering::SeqCst) {
        // Re-apply after boot so late-spawned worker/audio threads are pinned and any
        // post-spawn nice demotion (e.g. ananicy-cpp) is countered.
        pin_qemu_threads(qemu_pid, vcpu_tids);
        *state.write() = PlayerState::Running;
        let _ = event_tx.send(LifecycleEvent::Milestone(BootMilestone::BootCompleted));
        let _ = event_tx.send(LifecycleEvent::StateChanged(PlayerState::Running));
    }
}

fn try_wait_child(child_arc: &Mutex<Option<Child>>) -> Option<std::process::ExitStatus> {
    let mut guard = child_arc.lock();
    let child = guard.as_mut()?;
    match child.try_wait() {
        Ok(Some(status)) => {
            *guard = None;
            Some(status)
        }
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(?err, "child.try_wait failed");
            None
        }
    }
}

fn wait_for_exit(child_arc: &Mutex<Option<Child>>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if child_arc.lock().is_none() || try_wait_child(child_arc).is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    child_arc.lock().is_none() || try_wait_child(child_arc).is_some()
}

fn terminate_process_group_arc(pid: u32, child_arc: &Mutex<Option<Child>>) {
    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGTERM);
    if wait_for_exit(child_arc, ESCALATION_WAIT) {
        return;
    }
    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
    if let Some(mut child) = child_arc.lock().take() {
        let _ = child.wait();
    }
}

fn read_stderr_excerpt(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lines: Vec<&str> = trimmed.lines().take(6).collect();
    Some(lines.join(" | "))
}

fn cmdline_matches_instance_userdata(
    exe_basename: &str,
    cmdline_args: &[&str],
    instance_id: &str,
    userdata_path: &Path,
) -> bool {
    if !matches!(exe_basename, "qemuplay-qemu" | "qemu-system-x86_64") {
        return false;
    }
    let expected_name = format!("QemuPlay-{instance_id}");
    let has_name = cmdline_args
        .windows(2)
        .any(|w| w[0] == "-name" && w[1] == expected_name);
    let expected_file = format!("file={},", userdata_path.to_string_lossy());
    let has_disk = cmdline_args.iter().any(|arg| arg.contains(&expected_file));
    has_name && has_disk
}

fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !pid_alive(pid)
}

fn proc_matches_instance(
    pid: u32,
    self_uid: u32,
    instance_id: &str,
    userdata_path: &Path,
) -> bool {
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let Ok(meta) = fs::metadata(&proc_dir) else {
        return false;
    };
    if meta.uid() != self_uid {
        return false;
    }
    let Ok(exe) = fs::read_link(proc_dir.join("exe")) else {
        return false;
    };
    let Some(exe_base) = exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Ok(raw_cmdline) = fs::read(proc_dir.join("cmdline")) else {
        return false;
    };
    let owned: Vec<String> = raw_cmdline
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    cmdline_matches_instance_userdata(exe_base, &refs, instance_id, userdata_path)
}

fn reap_orphaned_instance_qemu(
    id: &InstanceId,
    userdata_path: &Path,
    qmp_sock: &Path,
    pid_file: &Path,
) {
    let self_uid = match fs::metadata("/proc/self") {
        Ok(m) => m.uid(),
        Err(_) => return,
    };
    let id_str = id.to_string();
    let mut orphans = Vec::new();

    if let Ok(text) = fs::read_to_string(pid_file) {
        if let Ok(pid) = text.trim().parse::<u32>() {
            if proc_matches_instance(pid, self_uid, &id_str, userdata_path) {
                orphans.push(pid);
            }
        }
    }

    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if orphans.contains(&pid) {
                continue;
            }
            if proc_matches_instance(pid, self_uid, &id_str, userdata_path) {
                orphans.push(pid);
            }
        }
    }

    for orphan_pid in orphans {
        tracing::warn!(
            orphan_pid,
            instance = %id,
            "found orphaned QEMU process holding instance disk; stopping before relaunch"
        );
        if qmp_sock.exists() {
            if let Ok(mut qmp) =
                QmpClient::connect_with_retry(qmp_sock, Duration::from_millis(300))
            {
                let _ = qmp.system_powerdown();
            }
            if !wait_for_pid_exit(orphan_pid, Duration::from_secs(2)) {
                if let Ok(mut qmp) =
                    QmpClient::connect_with_retry(qmp_sock, Duration::from_millis(300))
                {
                    let _ = qmp.quit();
                }
                let _ = wait_for_pid_exit(orphan_pid, Duration::from_secs(1));
            }
        }
        if pid_alive(orphan_pid) {
            let pg = Pid::from_raw(orphan_pid as i32);
            if killpg(pg, Signal::SIGTERM).is_err() {
                let _ = kill(pg, Signal::SIGTERM);
            }
            if !wait_for_pid_exit(orphan_pid, Duration::from_secs(2)) {
                if killpg(pg, Signal::SIGKILL).is_err() {
                    let _ = kill(pg, Signal::SIGKILL);
                }
                let _ = wait_for_pid_exit(orphan_pid, Duration::from_secs(1));
            }
        }
    }

    if pid_file.exists() {
        let _ = fs::remove_file(pid_file);
    }
}

fn read_new_serial_chunk(
    path: &Path,
    cached_file: &mut Option<File>,
    offset: &mut u64,
    out: &mut String,
) {
    if cached_file.is_none() {
        let Ok(file) = File::open(path) else {
            return;
        };
        *cached_file = Some(file);
    }
    let Some(file) = cached_file.as_mut() else {
        return;
    };
    let Ok(meta) = file.metadata() else {
        *cached_file = None;
        return;
    };
    if meta.len() < *offset {
        *offset = 0;
    }
    if meta.len() == *offset {
        return;
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        *cached_file = None;
        return;
    }
    let mut bytes = Vec::new();
    if std::io::Read::read_to_end(file, &mut bytes).is_ok() {
        *offset += bytes.len() as u64;
        out.push_str(&String::from_utf8_lossy(&bytes));
    }
}

const MAX_ICON_B64_CHARS: usize = 360 * 1024;
const MAX_ICON_INFLIGHT: usize = 8;

#[derive(Default)]
struct IconReassemblyState {
    in_flight: HashMap<String, String>,
}

fn is_valid_package_token(pkg: &str) -> bool {
    !pkg.is_empty()
        && pkg.contains('.')
        && pkg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn is_valid_icon_bytes(data: &[u8]) -> bool {
    const PNG_MAGIC: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
    if data.len() >= 24 && data.starts_with(&PNG_MAGIC) {
        return true;
    }
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return true;
    }
    false
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
    }
    Some(out)
}

fn connect_serial_control_socket(
    id: &InstanceId,
    sock_path: &Path,
    timeout: Duration,
) -> (Arc<Mutex<Option<UnixStream>>>, Option<JoinHandle<()>>) {
    let deadline = Instant::now() + timeout;
    let stream = loop {
        match UnixStream::connect(sock_path) {
            Ok(s) => break Some(s),
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                tracing::debug!(?err, path = %sock_path.display(), "serial control socket unavailable");
                break None;
            }
        }
    };
    let Some(writer) = stream else {
        return (Arc::new(Mutex::new(None)), None);
    };
    let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
    let reader = writer.try_clone().ok();
    let drain_handle = reader.and_then(|mut rx| {
        std::thread::Builder::new()
            .name(format!("qp-serial-drain-{id}"))
            .spawn(move || {
                // Drain guest output from the Unix socket so QEMU's chardev buffer never stalls;
                // guest text continues to be written to serial.log by QEMU's logfile= option.
                let mut sink = [0u8; 4096];
                while let Ok(n) = rx.read(&mut sink) {
                    if n == 0 {
                        break;
                    }
                }
            })
            .ok()
    });
    (Arc::new(Mutex::new(Some(writer))), drain_handle)
}

fn extract_serial_watch_events(
    delta: &str,
    pending_line: &mut String,
    icons: &mut IconReassemblyState,
) -> Vec<LifecycleEvent> {
    let mut events = Vec::new();
    pending_line.push_str(delta);
    while let Some(nl) = pending_line.find('\n') {
        let line: String = pending_line.drain(..=nl).collect();
        let trimmed = line.trim();
        let fg_payload = trimmed
            .strip_prefix("QP_FG_APP=")
            .or_else(|| trimmed.split_once("QP_FG_APP=").map(|(_, rest)| rest));
        if let Some(raw_fg) = fg_payload {
            let (pkg_part, label_part) = match raw_fg.split_once('|') {
                Some((p, l)) => (p.trim(), Some(l.trim())),
                None => (raw_fg.trim(), None),
            };
            if is_valid_package_token(pkg_part) {
                let label = label_part.and_then(|l| {
                    let clean: String = l.chars().filter(|c| !c.is_control()).take(64).collect();
                    let t = clean.trim();
                    (!t.is_empty()).then(|| t.to_string())
                });
                events.push(LifecycleEvent::ForegroundAppChanged {
                    package: pkg_part.to_string(),
                    label,
                });
            }
        } else if let Some(pkg) = trimmed
            .strip_prefix("QP_APP_ICON_BEGIN=")
            .or_else(|| trimmed.split_once("QP_APP_ICON_BEGIN=").map(|(_, r)| r))
        {
            let p = pkg.trim();
            if is_valid_package_token(p) && (icons.in_flight.contains_key(p) || icons.in_flight.len() < MAX_ICON_INFLIGHT) {
                icons.in_flight.insert(p.to_string(), String::new());
            }
        } else if let Some(raw_data) = trimmed
            .strip_prefix("QP_APP_ICON_DATA=")
            .or_else(|| trimmed.split_once("QP_APP_ICON_DATA=").map(|(_, r)| r))
        {
            if let Some((pkg, chunk)) = raw_data.split_once('|') {
                let p = pkg.trim();
                if let Some(buf) = icons.in_flight.get_mut(p) {
                    let c = chunk.trim();
                    if buf.len().saturating_add(c.len()) <= MAX_ICON_B64_CHARS {
                        buf.push_str(c);
                    } else {
                        icons.in_flight.remove(p);
                    }
                }
            }
        } else if let Some(pkg) = trimmed
            .strip_prefix("QP_APP_ICON_END=")
            .or_else(|| trimmed.split_once("QP_APP_ICON_END=").map(|(_, r)| r))
        {
            let p = pkg.trim();
            if let Some(b64) = icons.in_flight.remove(p) {
                if let Some(bytes) = decode_base64(&b64) {
                    if is_valid_icon_bytes(&bytes) {
                        events.push(LifecycleEvent::AppIconReceived {
                            package: p.to_string(),
                            data: bytes,
                        });
                    }
                }
            }
        } else if let Some(pkg) = trimmed
            .strip_prefix("QP_APP_STOPPED=")
            .or_else(|| trimmed.split_once("QP_APP_STOPPED=").map(|(_, r)| r))
        {
            let p = pkg.trim();
            if is_valid_package_token(p) {
                events.push(LifecycleEvent::AppStopped(p.to_string()));
            }
        } else if let Some(flag) = trimmed.strip_prefix("QP_IME=") {
            match flag.trim() {
                "1" | "true" => events.push(LifecycleEvent::ImeStateChanged(true)),
                "0" | "false" => events.push(LifecycleEvent::ImeStateChanged(false)),
                _ => {}
            }
        }
    }
    if pending_line.len() > 4096 {
        pending_line.clear();
    }
    events
}

fn read_tail_lines(path: &Path, max_lines: usize) -> String {
    let Ok(content) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Parses Linux `thread_siblings_list` entries into unique physical core CPU groups.
fn parse_physical_core_groups(raw_lists: &[&str]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for raw in raw_lists {
        let mut cpus = Vec::new();
        for part in raw.trim().split(',') {
            let token = part.trim();
            if let Some((start_s, end_s)) = token.split_once('-') {
                if let (Ok(start), Ok(end)) = (start_s.parse::<usize>(), end_s.parse::<usize>()) {
                    let (lo, hi) = if start <= end { (start, end) } else { (end, start) };
                    for c in lo..=hi {
                        cpus.push(c);
                    }
                }
            } else if let Ok(c) = token.parse::<usize>() {
                cpus.push(c);
            }
        }
        if cpus.is_empty() {
            continue;
        }
        cpus.sort_unstable();
        cpus.dedup();
        if !groups.contains(&cpus) {
            groups.push(cpus);
        }
    }
    groups.sort_by_key(|g| g[0]);
    groups
}

fn should_pin_to_host_pool(tid: u32, vcpu_tids: &[u32]) -> bool {
    !vcpu_tids.contains(&tid)
}

/// Computes exclusive primary CPUs for vCPUs and the disjoint pool of remaining cores
/// (including their SMT siblings) for all non-vCPU QEMU threads.
fn plan_affinity_cpus(cores: &[Vec<usize>], vcpu_count: usize) -> Option<(Vec<usize>, Vec<usize>)> {
    if vcpu_count == 0 || cores.len() < vcpu_count + 1 {
        return None;
    }
    let vcpu_cpus: Vec<usize> = cores.iter().take(vcpu_count).map(|c| c[0]).collect();
    let host_cpus: Vec<usize> = cores[vcpu_count..]
        .iter()
        .flat_map(|c| c.iter().copied())
        .collect();
    if host_cpus.is_empty() {
        return None;
    }
    Some((vcpu_cpus, host_cpus))
}

/// Lowers thread nice value to `target_nice` when currently higher and permitted by `RLIMIT_NICE`.
fn boost_thread_priority(tid: u32, target_nice: i32) -> bool {
    nix::errno::Errno::clear();
    // SAFETY: getpriority/setpriority take plain integers and return errno on error.
    let current = unsafe { nix::libc::getpriority(nix::libc::PRIO_PROCESS, tid) };
    if nix::errno::Errno::last_raw() == 0 && current <= target_nice {
        return false;
    }
    // SAFETY: PRIO_PROCESS with a Linux TID adjusts only that thread's nice value.
    let rc = unsafe { nix::libc::setpriority(nix::libc::PRIO_PROCESS, tid, target_nice) };
    if rc == 0 {
        return true;
    }
    let err = nix::errno::Errno::last_raw();
    if err != nix::libc::EPERM && err != nix::libc::EACCES && err != nix::libc::ESRCH {
        tracing::debug!(tid, target_nice, err, "setpriority failed for QEMU thread");
    }
    false
}

/// Best-effort pinning and priority boost: each vCPU gets its own physical core primary CPU,
/// while every non-vCPU QEMU thread (VirGL `vrend`, I/O, `iou-wrk`, PipeWire, D-Bus, RCU)
/// shares the remaining physical cores so SMT siblings of vCPUs stay idle.
fn pin_qemu_threads(pid: u32, vcpu_tids: &[u32]) {
    let mut boosted = 0usize;
    let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
    let tids: Vec<u32> = fs::read_dir(&task_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|t| t.file_name().to_str()?.parse::<u32>().ok())
        .collect();
    for &tid in &tids {
        if boost_thread_priority(tid, QEMU_THREAD_NICE_TARGET) {
            boosted += 1;
        }
    }

    if vcpu_tids.is_empty() {
        return;
    }
    let Ok(entries) = fs::read_dir("/sys/devices/system/cpu") else {
        return;
    };
    let mut sibling_lists = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_s) = name.to_str() else {
            continue;
        };
        if !name_s.starts_with("cpu") || !name_s[3..].bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = entry.path().join("topology/thread_siblings_list");
        if let Ok(content) = fs::read_to_string(path) {
            sibling_lists.push(content);
        }
    }
    let refs: Vec<&str> = sibling_lists.iter().map(String::as_str).collect();
    let cores = parse_physical_core_groups(&refs);
    let Some((vcpu_cpus, host_cpus)) = plan_affinity_cpus(&cores, vcpu_tids.len()) else {
        tracing::debug!(
            physical_cores = cores.len(),
            vcpus = vcpu_tids.len(),
            boosted,
            "skipping vCPU pinning: insufficient spare physical cores for host threads"
        );
        return;
    };

    let mut pinned_vcpus = Vec::with_capacity(vcpu_tids.len());
    for (&tid, target_cpu) in vcpu_tids.iter().zip(vcpu_cpus.iter().copied()) {
        let mut set = CpuSet::new();
        if set.set(target_cpu).is_ok() {
            if let Err(err) = sched_setaffinity(Pid::from_raw(tid as i32), &set) {
                tracing::debug!(tid, target_cpu, ?err, "failed to pin vCPU thread");
            } else {
                pinned_vcpus.push((tid, target_cpu));
            }
        }
    }

    let mut host_set = CpuSet::new();
    for &cpu in &host_cpus {
        let _ = host_set.set(cpu);
    }

    let mut pinned_host = 0usize;
    for &tid in &tids {
        if should_pin_to_host_pool(tid, vcpu_tids)
            && sched_setaffinity(Pid::from_raw(tid as i32), &host_set).is_ok()
        {
            pinned_host += 1;
        }
    }

    tracing::info!(
        pid,
        ?pinned_vcpus,
        host_pool = ?host_cpus,
        pinned_host,
        boosted,
        "applied QEMU vCPU and host thread CPU affinity"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_boot_completion_matches_expected_markers() {
        assert!(serial_indicates_boot_completed("QP_BOOT_COMPLETED sys.boot_completed=1\n"));
        assert!(serial_indicates_boot_completed("prefix QP_BOOT_COMPLETED suffix"));
        assert!(serial_indicates_boot_completed("sys.boot_completed=1"));
        assert!(serial_indicates_boot_completed("Boot is finished"));
        assert!(!serial_indicates_boot_completed("Detecting Android-x86..."));
    }

    #[test]
    fn graphics_fallback_respects_adb_daemon_and_timeout() {
        let start = Instant::now();
        let before = start + NO_ADB_GRAPHICS_FALLBACK_TIMEOUT - Duration::from_secs(1);
        let at = start + NO_ADB_GRAPHICS_FALLBACK_TIMEOUT;

        assert!(!should_complete_via_graphics_fallback(true, true, Some(start), at));
        assert!(!should_complete_via_graphics_fallback(false, false, Some(start), at));
        assert!(!should_complete_via_graphics_fallback(false, true, None, at));
        assert!(!should_complete_via_graphics_fallback(false, true, Some(start), before));
        assert!(should_complete_via_graphics_fallback(false, true, Some(start), at));
    }

    #[test]
    fn serial_watch_parser_handles_split_chunks() {
        let mut pending = String::new();
        let mut icons = IconReassemblyState::default();
        assert!(extract_serial_watch_events("boot log\nQP_FG_APP=com.axle", &mut pending, &mut icons).is_empty());
        let evs = extract_serial_watch_events(
            "bolt.standoff2|Standoff 2\r\nQP_IME=1\nQP_IME=0\nQP_BOOT_COMPLETED sys.boot_completed=1\\nQP_FG_APP=com.fingersoft.hcr2|Hill Climb Racing 2\nQP_FG_APP=com.example.nolabel\nQP_APP_STOPPED=com.axlebolt.standoff2\n",
            &mut pending,
            &mut icons,
        );
        assert_eq!(evs.len(), 6);
        assert!(matches!(
            &evs[0],
            LifecycleEvent::ForegroundAppChanged { package, label }
                if package == "com.axlebolt.standoff2" && label.as_deref() == Some("Standoff 2")
        ));
        assert!(matches!(evs[1], LifecycleEvent::ImeStateChanged(true)));
        assert!(matches!(evs[2], LifecycleEvent::ImeStateChanged(false)));
        assert!(matches!(
            &evs[3],
            LifecycleEvent::ForegroundAppChanged { package, label }
                if package == "com.fingersoft.hcr2" && label.as_deref() == Some("Hill Climb Racing 2")
        ));
        assert!(matches!(
            &evs[4],
            LifecycleEvent::ForegroundAppChanged { package, label }
                if package == "com.example.nolabel" && label.is_none()
        ));
        assert!(matches!(
            &evs[5],
            LifecycleEvent::AppStopped(pkg) if pkg == "com.axlebolt.standoff2"
        ));
        // Invalid package strings are ignored.
        assert!(extract_serial_watch_events("QP_FG_APP=bad pkg!\n", &mut pending, &mut icons).is_empty());
        assert!(extract_serial_watch_events("QP_FG_APP=nodot\n", &mut pending, &mut icons).is_empty());
    }

    #[test]
    fn serial_watch_reassembles_chunked_icon_with_interleaved_events() {
        let mut pending = String::new();
        let mut icons = IconReassemblyState::default();
        // Valid 24+ byte PNG prefix encoded as base64 (split across two chunks with QP_IME interleaved).
        let stream = "\
QP_APP_ICON_BEGIN=com.axlebolt.standoff2\n\
QP_APP_ICON_DATA=com.axlebolt.standoff2|iVBORw0KGgoAAAANSUhEUgAA\n\
QP_IME=1\n\
QP_APP_ICON_DATA=com.axlebolt.standoff2|AAEAAAABCAYAAAAfFcSJ\n\
QP_APP_ICON_END=com.axlebolt.standoff2\n";
        let evs = extract_serial_watch_events(stream, &mut pending, &mut icons);
        assert_eq!(evs.len(), 2);
        assert!(matches!(evs[0], LifecycleEvent::ImeStateChanged(true)));
        assert!(matches!(
            &evs[1],
            LifecycleEvent::AppIconReceived { package, data }
                if package == "com.axlebolt.standoff2" && is_valid_icon_bytes(data)
        ));

        // Invalid magic bytes are rejected cleanly.
        let bad = "\
QP_APP_ICON_BEGIN=com.bad.app\n\
QP_APP_ICON_DATA=com.bad.app|bm90LWEtcG5n\n\
QP_APP_ICON_END=com.bad.app\n";
        assert!(extract_serial_watch_events(bad, &mut pending, &mut icons).is_empty());
    }

    #[test]
    fn parse_physical_core_groups_deduplicates_smt_siblings() {
        let raw = [
            "0,8", "8,0", "1,9", "9,1", "2,10", "3,11", "4,12", "5,13", "6,14", "7,15",
            "10-10", "14,6",
        ];
        let groups = parse_physical_core_groups(&raw);
        assert_eq!(groups.len(), 9);
        assert_eq!(groups[0], vec![0, 8]);
        assert_eq!(groups[1], vec![1, 9]);
        assert!(groups.contains(&vec![6, 14]));
        assert!(groups.contains(&vec![7, 15]));
        let ryzen = [
            "0,8", "1,9", "2,10", "3,11", "4,12", "5,13", "6,14", "7,15",
            "0,8", "1,9", "2,10", "3,11", "4,12", "5,13", "6,14", "7,15",
        ];
        assert_eq!(parse_physical_core_groups(&ryzen).len(), 8);
    }

    #[test]
    fn host_pool_covers_all_non_vcpu_tids_and_is_disjoint_from_vcpu_cores() {
        let vcpus = [101, 102, 103, 104, 105, 106];
        assert!(!should_pin_to_host_pool(101, &vcpus));
        assert!(should_pin_to_host_pool(100, &vcpus));
        assert!(should_pin_to_host_pool(205, &vcpus));

        let cores = parse_physical_core_groups(&[
            "0,8", "1,9", "2,10", "3,11", "4,12", "5,13", "6,14", "7,15",
        ]);
        let (vcpu_cpus, host_cpus) = plan_affinity_cpus(&cores, 6).expect("affinity plan");
        assert_eq!(vcpu_cpus, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(host_cpus, vec![6, 14, 7, 15]);
        for core in &cores[..6] {
            for sibling in core {
                assert!(!host_cpus.contains(sibling));
            }
        }
        assert!(plan_affinity_cpus(&cores, 8).is_none());
        assert!(plan_affinity_cpus(&cores, 0).is_none());
    }

    #[test]
    fn cmdline_matcher_targets_only_matching_instance_and_disk() {
        let ud = Path::new("/home/test/.local/share/qemuplay/instances/default/userdata.ext4");
        let args = [
            "/home/test/.cache/qemuplay/qemu/bin/qemuplay-qemu",
            "-name",
            "QemuPlay-default",
            "-drive",
            "id=qp_data,if=none,file=/home/test/.local/share/qemuplay/instances/default/userdata.ext4,format=raw",
        ];
        assert!(cmdline_matches_instance_userdata("qemuplay-qemu", &args, "default", ud));
        assert!(cmdline_matches_instance_userdata("qemu-system-x86_64", &args, "default", ud));
        assert!(!cmdline_matches_instance_userdata("python3", &args, "default", ud));
        assert!(!cmdline_matches_instance_userdata("qemuplay-qemu", &args, "other", ud));
        assert!(!cmdline_matches_instance_userdata(
            "qemuplay-qemu",
            &args,
            "default",
            Path::new("/tmp/other/userdata.ext4")
        ));
    }

    #[test]
    fn read_stderr_excerpt_summarizes_non_empty_log() {
        let tmp = tempfile::NamedTempFile::new().expect("temp");
        assert!(read_stderr_excerpt(tmp.path()).is_none());
        fs::write(
            tmp.path(),
            "line1: Failed to get \"write\" lock\nline2: Is another process using the image?\n",
        )
        .expect("write");
        let excerpt = read_stderr_excerpt(tmp.path()).expect("excerpt");
        assert!(excerpt.contains("Failed to get \"write\" lock"));
        assert!(excerpt.contains(" | "));
    }
}
