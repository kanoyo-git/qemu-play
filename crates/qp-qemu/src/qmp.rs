//! Pure-Rust Unix socket QMP client with `SCM_RIGHTS` file-descriptor passing (`getfd`).

use std::io::{BufRead, BufReader, IoSlice, Write};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use nix::sys::socket::{sendmsg, ControlMessage, MsgFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{QemuError, QemuResult};

const QMP_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const QMP_DBUS_FD_NAME: &str = "dbus-display";

/// Guest execution status returned by `query-status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmStatus {
    pub running: bool,
    pub singlestep: bool,
    pub status: String,
}

/// Mouse handler descriptor returned by `query-mice`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QmpMouseInfo {
    pub name: String,
    pub index: u32,
    pub current: bool,
    pub absolute: bool,
}

/// Synchronous Unix-socket client for QEMU Machine Protocol (QMP).
pub struct QmpClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    read_timeout: Duration,
}

impl QmpClient {
    /// Connects to `sock_path` (retrying while QEMU starts up) and negotiates `qmp_capabilities`.
    pub fn connect_with_retry(sock_path: &Path, timeout: Duration) -> QemuResult<Self> {
        Self::connect_with_retry_checked(sock_path, timeout, || true)
    }

    /// Connects to `sock_path`, aborting immediately if `is_alive()` returns `false`.
    pub fn connect_with_retry_checked<F: FnMut() -> bool>(
        sock_path: &Path,
        timeout: Duration,
        mut is_alive: F,
    ) -> QemuResult<Self> {
        let deadline = Instant::now() + timeout;
        let stream = loop {
            if !is_alive() {
                return Err(QemuError::QmpConnect {
                    path: sock_path.to_path_buf(),
                    detail: "QEMU exited before opening QMP socket".to_string(),
                });
            }
            match UnixStream::connect(sock_path) {
                Ok(stream) => break stream,
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(QemuError::QmpConnect {
                            path: sock_path.to_path_buf(),
                            detail: err.to_string(),
                        });
                    }
                    std::thread::sleep(QMP_RETRY_INTERVAL);
                }
            }
        };

        let read_timeout = timeout.min(Duration::from_secs(10));
        stream
            .set_read_timeout(Some(read_timeout))
            .map_err(|err| QemuError::io_path(sock_path, err))?;
        stream
            .set_write_timeout(Some(read_timeout))
            .map_err(|err| QemuError::io_path(sock_path, err))?;

        let reader_stream = stream
            .try_clone()
            .map_err(|err| QemuError::io_path(sock_path, err))?;
        let mut client = Self {
            reader: BufReader::new(reader_stream),
            writer: stream,
            read_timeout,
        };

        let greeting = read_json_line(&mut client.reader, read_timeout)?;
        if greeting.get("QMP").is_none() {
            return Err(QemuError::QmpProtocol(format!(
                "expected QMP greeting, got: {greeting}"
            )));
        }
        client.execute("qmp_capabilities", None)?;
        Ok(client)
    }

    /// Passes an open file descriptor to QEMU via `SCM_RIGHTS` under `fdname`.
    pub fn getfd(&mut self, fdname: &str, fd: BorrowedFd<'_>) -> QemuResult<()> {
        let payload = format!(
            "{}\r\n",
            serde_json::to_string(&json!({
                "execute": "getfd",
                "arguments": { "fdname": fdname }
            }))?
        );
        let raw_fds = [fd.as_raw_fd()];
        let cmsgs = [ControlMessage::ScmRights(&raw_fds)];
        let iov = [IoSlice::new(payload.as_bytes())];

        let sent = loop {
            match sendmsg::<nix::sys::socket::UnixAddr>(
                self.writer.as_raw_fd(),
                &iov,
                &cmsgs,
                MsgFlags::empty(),
                None,
            ) {
                Ok(n) => break n,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(err) => return Err(err.into()),
            }
        };
        if sent != payload.len() {
            return Err(QemuError::QmpProtocol(format!(
                "short SCM_RIGHTS sendmsg: sent {sent}/{} bytes",
                payload.len()
            )));
        }

        read_command_response(&mut self.reader, "getfd", self.read_timeout)?;
        Ok(())
    }

    /// Attaches one end of a Unix socketpair to QEMU's daemonless P2P `@dbus-display` server.
    pub fn add_dbus_display_client(&mut self, fd: BorrowedFd<'_>) -> QemuResult<()> {
        self.getfd(QMP_DBUS_FD_NAME, fd)?;
        self.execute(
            "add_client",
            Some(json!({
                "protocol": "@dbus-display",
                "fdname": QMP_DBUS_FD_NAME
            })),
        )?;
        Ok(())
    }

    /// Requests a clean ACPI power button press so Android flushes state before exit.
    pub fn system_powerdown(&mut self) -> QemuResult<()> {
        self.execute("system_powerdown", None)?;
        Ok(())
    }

    /// Terminates the QEMU VM immediately via QMP.
    pub fn quit(&mut self) -> QemuResult<()> {
        self.execute("quit", None)?;
        Ok(())
    }

    /// Queries the current VM run state.
    pub fn query_status(&mut self) -> QemuResult<VmStatus> {
        let ret = self.execute("query-status", None)?;
        Ok(serde_json::from_value(ret)?)
    }

    /// Queries attached pointer/mouse handlers (useful to verify no conflicting tablet is present).
    pub fn query_mice(&mut self) -> QemuResult<Vec<QmpMouseInfo>> {
        let ret = self.execute("query-mice", None)?;
        Ok(serde_json::from_value(ret)?)
    }

    /// Queries vCPU host thread IDs via `query-cpus-fast` for physical-core pinning.
    pub fn query_vcpu_tids(&mut self) -> QemuResult<Vec<u32>> {
        let ret = self.execute("query-cpus-fast", None)?;
        parse_vcpu_tids(&ret)
    }

    /// Queries QEMU IOThread host thread IDs via `query-iothreads` for core-split pinning.
    pub fn query_iothread_tids(&mut self) -> QemuResult<Vec<(String, u32)>> {
        let ret = self.execute("query-iothreads", None)?;
        parse_iothread_tids(&ret)
    }

    /// Pauses guest vCPU execution via QMP `stop`.
    pub fn stop_vm(&mut self) -> QemuResult<()> {
        self.execute("stop", None)?;
        Ok(())
    }

    /// Resumes guest vCPU execution via QMP `cont`.
    pub fn cont_vm(&mut self) -> QemuResult<()> {
        self.execute("cont", None)?;
        Ok(())
    }

    /// Sends a raw QMP command and returns its `"return"` JSON object.
    pub fn execute(&mut self, command: &str, arguments: Option<Value>) -> QemuResult<Value> {
        let mut msg = json!({ "execute": command });
        if let Some(args) = arguments {
            msg["arguments"] = args;
        }
        let line = format!("{}\r\n", serde_json::to_string(&msg)?);
        self.writer.write_all(line.as_bytes()).map_err(QemuError::io)?;
        self.writer.flush().map_err(QemuError::io)?;
        read_command_response(&mut self.reader, command, self.read_timeout)
    }
}

fn read_json_line<R: BufRead>(reader: &mut R, timeout: Duration) -> QemuResult<Value> {
    let mut buf = String::new();
    let bytes = reader.read_line(&mut buf).map_err(|err| match err.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => QemuError::QmpTimeout {
            timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
        },
        _ => QemuError::io(err),
    })?;
    if bytes == 0 {
        return Err(QemuError::QmpProtocol("unexpected EOF on QMP socket".to_string()));
    }
    serde_json::from_str(buf.trim()).map_err(|err| {
        QemuError::QmpProtocol(format!("malformed QMP JSON '{}': {err}", buf.trim()))
    })
}

pub(crate) fn parse_vcpu_tids(ret: &Value) -> QemuResult<Vec<u32>> {
    let arr = ret.as_array().ok_or_else(|| {
        QemuError::QmpProtocol("query-cpus-fast returned non-array value".to_string())
    })?;
    let mut indexed = Vec::with_capacity(arr.len());
    for entry in arr {
        if let Some(tid) = entry.get("thread-id").and_then(Value::as_u64) {
            if let Ok(tid_u32) = u32::try_from(tid) {
                let cpu_index = entry
                    .get("cpu-index")
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX);
                indexed.push((cpu_index, tid_u32));
            }
        }
    }
    indexed.sort_by_key(|(cpu_index, _)| *cpu_index);
    Ok(indexed.into_iter().map(|(_, tid)| tid).collect())
}

pub(crate) fn parse_iothread_tids(ret: &Value) -> QemuResult<Vec<(String, u32)>> {
    let arr = ret.as_array().ok_or_else(|| {
        QemuError::QmpProtocol("query-iothreads returned non-array value".to_string())
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(tid) = entry.get("thread-id").and_then(Value::as_u64) {
            if let Ok(tid_u32) = u32::try_from(tid) {
                out.push((id.to_string(), tid_u32));
            }
        }
    }
    Ok(out)
}

/// Reads QMP JSON lines until a `"return"` or `"error"` reply arrives, skipping async `"event"` frames.
pub(crate) fn read_command_response<R: BufRead>(
    reader: &mut R,
    command: &str,
    timeout: Duration,
) -> QemuResult<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(QemuError::QmpTimeout {
                timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
            });
        }
        let msg = read_json_line(reader, timeout)?;
        if let Some(event) = msg.get("event").and_then(Value::as_str) {
            tracing::debug!(event, payload = %msg, "skipping async QMP event");
            continue;
        }
        if let Some(ret) = msg.get("return") {
            return Ok(ret.clone());
        }
        if let Some(err) = msg.get("error") {
            let class = err
                .get("class")
                .and_then(Value::as_str)
                .unwrap_or("GenericError")
                .to_string();
            let desc = err
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("unknown QMP error")
                .to_string();
            return Err(QemuError::QmpCommand {
                command: command.to_string(),
                class,
                desc,
            });
        }
        tracing::debug!(payload = %msg, "ignoring unrecognized QMP message");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_command_response_skips_async_events() {
        let stream = concat!(
            "{\"event\":\"RESET\",\"timestamp\":{\"seconds\":1,\"microseconds\":0}}\r\n",
            "{\"event\":\"RESUME\",\"timestamp\":{\"seconds\":2,\"microseconds\":0}}\r\n",
            "{\"return\":{\"running\":true,\"singlestep\":false,\"status\":\"running\"}}\r\n"
        );
        let mut reader = Cursor::new(stream.as_bytes());
        let ret = read_command_response(&mut reader, "query-status", Duration::from_secs(5))
            .expect("response");
        let status: VmStatus = serde_json::from_value(ret).expect("decode VmStatus");
        assert!(status.running);
        assert_eq!(status.status, "running");
    }

    #[test]
    fn read_command_response_surfaces_structured_error() {
        let stream = concat!(
            "{\"event\":\"STOP\"}\r\n",
            "{\"error\":{\"class\":\"CommandNotFound\",\"desc\":\"bad command\"}}\r\n"
        );
        let mut reader = Cursor::new(stream.as_bytes());
        let err = read_command_response(&mut reader, "nope", Duration::from_secs(5))
            .expect_err("should fail");
        match err {
            QemuError::QmpCommand {
                command,
                class,
                desc,
            } => {
                assert_eq!(command, "nope");
                assert_eq!(class, "CommandNotFound");
                assert_eq!(desc, "bad command");
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn parse_vcpu_tids_extracts_thread_ids_in_order() {
        let payload = json!([
            {"cpu-index": 2, "thread-id": 1003, "target": "x86_64"},
            {"cpu-index": 0, "thread-id": 1001, "target": "x86_64"},
            {"cpu-index": 1, "thread-id": 1002, "target": "x86_64"}
        ]);
        let tids = parse_vcpu_tids(&payload).expect("parse tids");
        assert_eq!(tids, vec![1001, 1002, 1003]);
    }

    #[test]
    fn parse_iothread_tids_extracts_id_and_tid() {
        let payload = json!([
            {"id": "io_data", "thread-id": 2001},
            {"id": "io_ro", "thread-id": 2002}
        ]);
        let tids = parse_iothread_tids(&payload).expect("parse iothreads");
        assert_eq!(
            tids,
            vec![("io_data".to_string(), 2001), ("io_ro".to_string(), 2002)]
        );
    }

    #[test]
    fn qmp_retry_interval_uses_fast_10ms_startup_poll() {
        assert_eq!(QMP_RETRY_INTERVAL, Duration::from_millis(10));
    }
}
