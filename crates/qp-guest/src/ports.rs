//! Dynamic conflict-free localhost TCP/UDP port allocator per guest instance.

use std::collections::{HashMap, HashSet};
use std::net::{TcpListener, UdpSocket};
use std::sync::Arc;

use parking_lot::Mutex;
use qp_core::config::MIN_PORT;
use qp_core::models::InstanceId;

use crate::{GuestError, GuestResult};

/// Default sequential scan window for host-local IPC services (`05-host-guest-and-runtime.md` §1.1).
pub const DEFAULT_SERVICE_SCAN_RANGE: u16 = 40;
/// Default sequential scan window for VM NAT forwards (`05-host-guest-and-runtime.md` §1.1).
pub const DEFAULT_FORWARD_SCAN_RANGE: u16 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PortProtocol {
    Tcp,
    Udp,
}

impl PortProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstancePorts {
    pub adb_port: u16,
    pub guest_rpc_port: u16,
    pub sensor_udp_port: u16,
}

#[derive(Default)]
struct AllocatorState {
    reserved: HashSet<(PortProtocol, u16)>,
    by_instance: HashMap<InstanceId, Vec<(PortProtocol, u16)>>,
}

/// Thread-safe tracker that reserves free `127.0.0.1` ports across concurrent instances
/// so two starting VMs cannot claim the same port before QEMU finishes binding.
#[derive(Clone, Default)]
pub struct PortAllocator {
    state: Arc<Mutex<AllocatorState>>,
}

impl PortAllocator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Probes and reserves a free localhost TCP port in `base_port..base_port + scan_range`.
    pub fn allocate_tcp(
        &self,
        instance_id: Option<&InstanceId>,
        base_port: u16,
        scan_range: u16,
    ) -> GuestResult<u16> {
        self.allocate(instance_id, PortProtocol::Tcp, base_port, scan_range)
    }

    /// Probes and reserves a free localhost UDP port in `base_port..base_port + scan_range`.
    pub fn allocate_udp(
        &self,
        instance_id: Option<&InstanceId>,
        base_port: u16,
        scan_range: u16,
    ) -> GuestResult<u16> {
        self.allocate(instance_id, PortProtocol::Udp, base_port, scan_range)
    }

    /// Probes and reserves a free localhost host-service TCP port using the default 40-port window.
    pub fn allocate_service_port(&self, base_port: u16) -> GuestResult<u16> {
        self.allocate_tcp(None, base_port, DEFAULT_SERVICE_SCAN_RANGE)
    }

    /// Allocates and records all standard forward ports for an instance atomically.
    /// If any allocation fails, earlier reservations from this call are rolled back.
    pub fn allocate_instance_ports(
        &self,
        instance_id: &InstanceId,
        base_adb_port: u16,
        base_rpc_port: u16,
        base_sensor_udp_port: u16,
    ) -> GuestResult<InstancePorts> {
        let adb_port =
            self.allocate_tcp(Some(instance_id), base_adb_port, DEFAULT_FORWARD_SCAN_RANGE)?;
        let guest_rpc_port = match self.allocate_tcp(
            Some(instance_id),
            base_rpc_port,
            DEFAULT_FORWARD_SCAN_RANGE,
        ) {
            Ok(port) => port,
            Err(err) => {
                self.release(PortProtocol::Tcp, adb_port);
                self.remove_instance_entry(instance_id, PortProtocol::Tcp, adb_port);
                return Err(err);
            }
        };
        let sensor_udp_port = match self.allocate_udp(
            Some(instance_id),
            base_sensor_udp_port,
            DEFAULT_FORWARD_SCAN_RANGE,
        ) {
            Ok(port) => port,
            Err(err) => {
                self.release(PortProtocol::Tcp, adb_port);
                self.release(PortProtocol::Tcp, guest_rpc_port);
                self.remove_instance_entry(instance_id, PortProtocol::Tcp, adb_port);
                self.remove_instance_entry(instance_id, PortProtocol::Tcp, guest_rpc_port);
                return Err(err);
            }
        };

        Ok(InstancePorts {
            adb_port,
            guest_rpc_port,
            sensor_udp_port,
        })
    }

    pub fn allocate(
        &self,
        instance_id: Option<&InstanceId>,
        protocol: PortProtocol,
        base_port: u16,
        scan_range: u16,
    ) -> GuestResult<u16> {
        if base_port < MIN_PORT {
            return Err(GuestError::InvalidPort {
                port: base_port,
                min: MIN_PORT,
            });
        }
        if scan_range == 0 {
            return Err(GuestError::PortExhausted {
                protocol: protocol.as_str(),
                base_port,
                range: 0,
            });
        }

        let mut guard = self.state.lock();
        for offset in 0..scan_range {
            let Some(candidate) = base_port.checked_add(offset) else {
                break;
            };
            if guard.reserved.contains(&(protocol, candidate)) {
                continue;
            }
            let available = match protocol {
                PortProtocol::Tcp => probe_tcp_available(candidate),
                PortProtocol::Udp => probe_udp_available(candidate),
            };
            if available {
                guard.reserved.insert((protocol, candidate));
                if let Some(id) = instance_id {
                    guard
                        .by_instance
                        .entry(id.clone())
                        .or_default()
                        .push((protocol, candidate));
                }
                tracing::debug!(
                    protocol = protocol.as_str(),
                    port = candidate,
                    instance = instance_id.map(InstanceId::as_str),
                    "reserved localhost port"
                );
                return Ok(candidate);
            }
        }

        Err(GuestError::PortExhausted {
            protocol: protocol.as_str(),
            base_port,
            range: scan_range,
        })
    }

    pub fn is_reserved(&self, protocol: PortProtocol, port: u16) -> bool {
        self.state.lock().reserved.contains(&(protocol, port))
    }

    pub fn release(&self, protocol: PortProtocol, port: u16) {
        let mut guard = self.state.lock();
        guard.reserved.remove(&(protocol, port));
        guard.by_instance.retain(|_, ports| {
            ports.retain(|entry| *entry != (protocol, port));
            !ports.is_empty()
        });
    }

    pub fn release_instance(&self, instance_id: &InstanceId) {
        let mut guard = self.state.lock();
        if let Some(ports) = guard.by_instance.remove(instance_id) {
            for entry in ports {
                guard.reserved.remove(&entry);
            }
            tracing::debug!(instance = instance_id.as_str(), "released instance ports");
        }
    }

    pub fn reserved_for_instance(&self, instance_id: &InstanceId) -> Vec<(PortProtocol, u16)> {
        self.state
            .lock()
            .by_instance
            .get(instance_id)
            .cloned()
            .unwrap_or_default()
    }

    fn remove_instance_entry(&self, instance_id: &InstanceId, protocol: PortProtocol, port: u16) {
        let mut guard = self.state.lock();
        if let Some(ports) = guard.by_instance.get_mut(instance_id) {
            ports.retain(|entry| *entry != (protocol, port));
            if ports.is_empty() {
                guard.by_instance.remove(instance_id);
            }
        }
    }
}

/// Returns `true` when `127.0.0.1:<port>` can be bound for TCP immediately.
pub fn probe_tcp_available(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Returns `true` when `127.0.0.1:<port>` can be bound for UDP immediately.
pub fn probe_udp_available(port: u16) -> bool {
    UdpSocket::bind(("127.0.0.1", port)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find_ephemeral_base() -> u16 {
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
        probe.local_addr().expect("local_addr").port()
    }

    #[test]
    fn skips_occupied_tcp_port_and_prevents_double_allocation() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
        let base = occupied.local_addr().expect("local_addr").port();

        let allocator = PortAllocator::new();
        let inst_a = InstanceId::new("inst-a").expect("valid id");
        let inst_b = InstanceId::new("inst-b").expect("valid id");

        let port_a = allocator
            .allocate_tcp(Some(&inst_a), base, 20)
            .expect("allocate first free port");
        assert_ne!(port_a, base);

        let port_b = allocator
            .allocate_tcp(Some(&inst_b), base, 20)
            .expect("allocate second free port");
        assert_ne!(port_b, base);
        assert_ne!(port_b, port_a);

        assert!(allocator.is_reserved(PortProtocol::Tcp, port_a));
        assert!(allocator.is_reserved(PortProtocol::Tcp, port_b));

        allocator.release_instance(&inst_a);
        assert!(!allocator.is_reserved(PortProtocol::Tcp, port_a));
        assert!(allocator.is_reserved(PortProtocol::Tcp, port_b));
    }

    #[test]
    fn rejects_privileged_ports_and_exhausted_range() {
        let allocator = PortAllocator::new();
        let err = allocator.allocate_tcp(None, 80, 10).unwrap_err();
        assert!(matches!(err, GuestError::InvalidPort { port: 80, .. }));

        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied port");
        let port = occupied.local_addr().expect("local_addr").port();
        let exhausted = allocator.allocate_tcp(None, port, 1).unwrap_err();
        assert!(matches!(exhausted, GuestError::PortExhausted { .. }));
    }

    #[test]
    fn instance_ports_allocates_disjoint_ports_and_releases_cleanly() {
        let base = find_ephemeral_base();
        let allocator = PortAllocator::new();
        let id1 = InstanceId::new("alpha").expect("valid id");
        let id2 = InstanceId::new("beta").expect("valid id");

        let p1 = allocator
            .allocate_instance_ports(&id1, base, base, base)
            .expect("alpha ports");
        let p2 = allocator
            .allocate_instance_ports(&id2, base, base, base)
            .expect("beta ports");

        assert_ne!(p1.adb_port, p1.guest_rpc_port);
        assert_ne!(p1.adb_port, p2.adb_port);
        assert_ne!(p1.guest_rpc_port, p2.guest_rpc_port);
        assert_ne!(p1.sensor_udp_port, p2.sensor_udp_port);

        allocator.release_instance(&id1);
        assert!(allocator.reserved_for_instance(&id1).is_empty());
        assert_eq!(allocator.reserved_for_instance(&id2).len(), 3);
    }

    #[test]
    fn skips_occupied_udp_port() {
        let occupied = UdpSocket::bind(("127.0.0.1", 0)).expect("bind udp");
        let base = occupied.local_addr().expect("local_addr").port();
        let allocator = PortAllocator::new();
        let allocated = allocator.allocate_udp(None, base, 10).expect("allocate udp");
        assert_ne!(allocated, base);
    }
}
