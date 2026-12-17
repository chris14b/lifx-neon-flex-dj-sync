//! Single-device and LAN discovery for LIFX devices over UDP.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use if_addrs::{IfAddr, get_if_addrs};

use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::time::{Instant, sleep};
use tracing::{debug, warn};

use crate::error::Result;
use crate::lifx::LIFX_UDP_PORT;
use crate::lifx::protocol::{
    FrameHeader, HEADER_LEN, LifxPayload, MacAddress, PKT_GET_EXTENDED_COLOR_ZONES, PKT_GET_LABEL,
    PKT_GET_POWER, PKT_GET_SERVICE, PKT_GET_VERSION, decode_packet, encode_packet,
};
use crate::types::ZONE_COUNT;

/// Default client `source` ID embedded in LIFX discovery queries (`"LFX1"` in ASCII).
pub const DEFAULT_SOURCE_ID: u32 = 0x4C46_5831;

/// Configuration for LIFX LAN discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryConfig {
    /// Port LIFX devices listen on (default `56700`).
    pub lifx_port: u16,
    /// Optional known device IP to probe directly via unicast alongside broadcast.
    pub target_ip: Option<IpAddr>,
    /// Total time to listen for `StateService` responses.
    pub timeout: Duration,
    /// Interval between repeated `GetService` probes within `timeout`.
    pub retry_interval: Duration,
    /// Time to wait for per-device metadata (`StateVersion`, `StateLabel`, `StatePower`, `StateExtendedColorZones`).
    pub metadata_timeout: Duration,
    /// Non-zero LIFX `source` identifier for unicast replies.
    pub source: u32,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            lifx_port: LIFX_UDP_PORT,
            target_ip: None,
            timeout: Duration::from_millis(3000),
            retry_interval: Duration::from_millis(400),
            metadata_timeout: Duration::from_millis(1000),
            source: DEFAULT_SOURCE_ID,
        }
    }
}

/// Metadata collected for a discovered LIFX LAN device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    /// Device 6-byte MAC address.
    pub mac: MacAddress,
    /// Device IP address.
    pub ip: IpAddr,
    /// UDP port reported by `StateService` (typically `56700`).
    pub port: u16,
    /// Hardware vendor ID from `StateVersion` (`1` = LIFX).
    pub vendor: Option<u32>,
    /// Hardware product ID from `StateVersion`.
    pub product: Option<u32>,
    /// Hardware version from `StateVersion`.
    pub hardware_version: Option<u32>,
    /// Human-readable device label from `StateLabel`.
    pub label: Option<String>,
    /// Current power level (`0` = off, `65535` = on) from `StatePower`.
    pub power_level: Option<u16>,
    /// Total addressable zone count from `StateExtendedColorZones` (e.g. `60` for 5m Neon Flex).
    pub zones_count: Option<u16>,
    /// `true` if the device responded to `GetExtendedColorZones`.
    pub supports_extended_zones: bool,
}

impl DiscoveredDevice {
    /// Socket address to target for unicast UDP control packets.
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }

    /// Returns `true` if this device matches the 60-zone LIFX Neon Flex profile.
    #[must_use]
    pub const fn is_neon_flex_60(&self) -> bool {
        self.supports_extended_zones && matches!(self.zones_count, Some(z) if z as usize == ZONE_COUNT)
    }
}

/// Discovers LIFX devices on the local network using an ephemeral UDP socket.
///
/// Broadcasts `GetService` to each non-loopback IPv4 interface's subnet broadcast
/// address as well as `255.255.255.255` (plus `config.target_ip` if configured).
pub async fn discover_devices(config: &DiscoveryConfig) -> Result<Vec<DiscoveredDevice>> {
    let socket = UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))).await?;
    socket.set_broadcast(true)?;
    let broadcast_addrs = collect_broadcast_addrs(config.lifx_port);
    discover_devices_on_targets(&socket, &broadcast_addrs, config).await
}

/// Discovers LIFX devices using an already-bound UDP socket and a single broadcast destination.
///
/// Exposed for deterministic tests against a mock localhost responder as well as custom sockets.
pub async fn discover_devices_with_socket(
    socket: &UdpSocket,
    broadcast_addr: SocketAddr,
    config: &DiscoveryConfig,
) -> Result<Vec<DiscoveredDevice>> {
    discover_devices_on_targets(socket, &[broadcast_addr], config).await
}

/// Discovers LIFX devices using an already-bound UDP socket and one or more broadcast targets.
async fn discover_devices_on_targets(
    socket: &UdpSocket,
    broadcast_addrs: &[SocketAddr],
    config: &DiscoveryConfig,
) -> Result<Vec<DiscoveredDevice>> {
    let source = if config.source == 0 {
        DEFAULT_SOURCE_ID
    } else {
        config.source
    };

    let mut found: BTreeMap<MacAddress, DiscoveredDevice> = BTreeMap::new();
    let mut seq: u8 = 1;
    let mut send_buf = [0u8; HEADER_LEN];
    let mut recv_buf = [0u8; 1024];

    let mut probe_targets: Vec<SocketAddr> = Vec::with_capacity(broadcast_addrs.len() + 1);
    if let Some(ip) = config.target_ip {
        probe_targets.push(SocketAddr::new(ip, config.lifx_port));
    }
    for &addr in broadcast_addrs {
        if !probe_targets.contains(&addr) {
            probe_targets.push(addr);
        }
    }

    let deadline = Instant::now() + config.timeout;
    let mut next_probe = Instant::now();

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }

        if now >= next_probe {
            let hdr = FrameHeader::query(source, MacAddress::BROADCAST, true, seq, PKT_GET_SERVICE);
            seq = seq.wrapping_add(1);
            let len = encode_packet(hdr, &LifxPayload::GetService, &mut send_buf)?;
            for &dest in &probe_targets {
                if let Err(err) = socket.send_to(&send_buf[..len], dest).await {
                    debug!(%dest, error = %err, "Failed to send GetService probe");
                }
            }
            next_probe = now + config.retry_interval;
        }

        let wait_until = deadline.min(next_probe);
        let remaining = wait_until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }

        tokio::select! {
            _ = sleep(remaining) => {}
            recv = socket.recv_from(&mut recv_buf) => {
                match recv {
                    Ok((n, src_addr)) => {
                        match decode_packet(&recv_buf[..n]) {
                            Ok((hdr, LifxPayload::StateService { service, port })) => {
                                if service == 1 && !hdr.target.is_broadcast() {
                                    let resolved_port = if port == 0 { config.lifx_port } else { u16::try_from(port).unwrap_or(config.lifx_port) };
                                    found.entry(hdr.target).or_insert_with(|| DiscoveredDevice {
                                        mac: hdr.target,
                                        ip: src_addr.ip(),
                                        port: resolved_port,
                                        vendor: None,
                                        product: None,
                                        hardware_version: None,
                                        label: None,
                                        power_level: None,
                                        zones_count: None,
                                        supports_extended_zones: false,
                                    });
                                    if config.target_ip.is_some_and(|ip| ip == src_addr.ip()) {
                                        break;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                debug!(%src_addr, error = %err, "Ignoring non-LIFX or malformed UDP packet");
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "UDP recv error during discovery");
                    }
                }
            }
        }
    }

    let mut devices: Vec<DiscoveredDevice> = found.into_values().collect();
    for device in &mut devices {
        if let Err(err) = query_device_metadata(socket, source, &mut seq, device, config.metadata_timeout).await {
            debug!(mac = %device.mac, error = %err, "Partial metadata query failure");
        }
    }

    Ok(devices)
}

/// Probes a single known LIFX device by IP/port and queries its metadata.
pub async fn probe_device(
    addr: SocketAddr,
    source: u32,
    timeout: Duration,
) -> Result<Option<DiscoveredDevice>> {
    let config = DiscoveryConfig {
        lifx_port: addr.port(),
        target_ip: Some(addr.ip()),
        timeout,
        retry_interval: timeout.min(Duration::from_millis(250)),
        metadata_timeout: timeout,
        source,
    };
    let devices = discover_devices(&config).await?;
    Ok(devices
        .into_iter()
        .find(|d| d.ip == addr.ip())
        .or(None))
}

/// Picks the best candidate device from a discovery scan, preferring a 60-zone Neon Flex.
#[must_use]
pub fn select_primary_device(devices: &[DiscoveredDevice]) -> Option<&DiscoveredDevice> {
    devices
        .iter()
        .find(|d| d.is_neon_flex_60())
        .or_else(|| devices.iter().find(|d| d.supports_extended_zones))
        .or_else(|| devices.first())
}

fn collect_broadcast_addrs(port: u16) -> Vec<SocketAddr> {
    let mut addrs = BTreeSet::new();
    if let Ok(ifaces) = get_if_addrs() {
        for iface in ifaces {
            if iface.is_loopback() {
                continue;
            }
            if let IfAddr::V4(v4) = iface.addr {
                // Skip link-local and point-to-point (/32) interfaces that don't carry LAN broadcasts.
                if v4.ip.is_link_local() {
                    continue;
                }
                let bcast = match v4.broadcast {
                    Some(addr) => addr,
                    None if v4.netmask != Ipv4Addr::BROADCAST => {
                        Ipv4Addr::from(u32::from(v4.ip) | !u32::from(v4.netmask))
                    }
                    None => continue,
                };
                if !bcast.is_unspecified() && !bcast.is_loopback() {
                    addrs.insert(bcast);
                }
            }
        }
    }
    addrs.insert(Ipv4Addr::BROADCAST);
    addrs
        .into_iter()
        .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, port)))
        .collect()
}

async fn query_device_metadata(
    socket: &UdpSocket,
    source: u32,
    seq: &mut u8,
    device: &mut DiscoveredDevice,
    timeout: Duration,
) -> Result<()> {
    let queries = [
        (PKT_GET_VERSION, LifxPayload::GetVersion),
        (PKT_GET_LABEL, LifxPayload::GetLabel),
        (PKT_GET_POWER, LifxPayload::GetPower),
        (PKT_GET_EXTENDED_COLOR_ZONES, LifxPayload::GetExtendedColorZones),
    ];

    let dest = device.socket_addr();
    let mut send_buf = [0u8; HEADER_LEN];
    let mut recv_buf = [0u8; 1024];
    let deadline = Instant::now() + timeout;
    let retry_at = Instant::now() + timeout / 2;
    let mut retried = false;

    let mut got_version = false;
    let mut got_label = false;
    let mut got_power = false;
    let mut got_zones = false;

    for (pkt_type, payload) in &queries {
        let hdr = FrameHeader::query(source, device.mac, false, *seq, *pkt_type);
        *seq = seq.wrapping_add(1);
        let len = encode_packet(hdr, payload, &mut send_buf)?;
        socket.send_to(&send_buf[..len], dest).await?;
    }

    while !(got_version && got_label && got_power && got_zones) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }

        if !retried && now >= retry_at {
            retried = true;
            for (idx, (pkt_type, payload)) in queries.iter().enumerate() {
                let already_received = match idx {
                    0 => got_version,
                    1 => got_label,
                    2 => got_power,
                    3 => got_zones,
                    _ => true,
                };
                if !already_received {
                    let hdr = FrameHeader::query(source, device.mac, false, *seq, *pkt_type);
                    *seq = seq.wrapping_add(1);
                    let len = encode_packet(hdr, payload, &mut send_buf)?;
                    let _ = socket.send_to(&send_buf[..len], dest).await;
                }
            }
        }

        let wait_until = if !retried {
            deadline.min(retry_at)
        } else {
            deadline
        };
        let remaining = wait_until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }

        tokio::select! {
            _ = sleep(remaining) => {}
            recv = socket.recv_from(&mut recv_buf) => {
                let Ok((n, _src_addr)) = recv else {
                    break;
                };
                let Ok((hdr, payload)) = decode_packet(&recv_buf[..n]) else {
                    continue;
                };
                if hdr.target != device.mac {
                    continue;
                }
                match payload {
                    LifxPayload::StateVersion { vendor, product, version } => {
                        device.vendor = Some(vendor);
                        device.product = Some(product);
                        device.hardware_version = Some(version);
                        got_version = true;
                    }
                    LifxPayload::StateLabel { label } => {
                        device.label = Some(label);
                        got_label = true;
                    }
                    LifxPayload::StatePower { level } => {
                        device.power_level = Some(level);
                        got_power = true;
                    }
                    LifxPayload::StateExtendedColorZones(state) => {
                        device.zones_count = Some(state.zones_count);
                        device.supports_extended_zones = true;
                        got_zones = true;
                    }
                    _ => {}
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifx::protocol::{
        MAX_EXTENDED_ZONES, PKT_STATE_EXTENDED_COLOR_ZONES, PKT_STATE_LABEL, PKT_STATE_POWER,
        PKT_STATE_SERVICE, PKT_STATE_VERSION, STATE_EXTENDED_COLOR_ZONES_PACKET_LEN,
        StateExtendedColorZones,
    };
    use crate::types::Hsbk;

    #[tokio::test]
    async fn discover_devices_detects_mock_60_zone_neon_flex() {
        let device_mac = MacAddress([0xd0, 0x73, 0xd5, 0x60, 0x60, 0x60]);
        let device_sock =
            UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind mock device socket");
        let device_addr = device_sock.local_addr().expect("mock device addr");

        // Spawn a mock LIFX 60-zone Neon Flex responder on localhost.
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let mut out = [0u8; STATE_EXTENDED_COLOR_ZONES_PACKET_LEN];
            loop {
                let Ok((n, peer)) = device_sock.recv_from(&mut buf).await else {
                    break;
                };
                let Ok((req_hdr, req_payload)) = decode_packet(&buf[..n]) else {
                    continue;
                };
                let reply = match req_payload {
                    LifxPayload::GetService => LifxPayload::StateService {
                        service: 1,
                        port: u32::from(device_addr.port()),
                    },
                    LifxPayload::GetVersion => LifxPayload::StateVersion {
                        vendor: 1,
                        product: 162,
                        version: 0,
                    },
                    LifxPayload::GetLabel => LifxPayload::StateLabel {
                        label: "DJ Neon Flex".to_owned(),
                    },
                    LifxPayload::GetPower => LifxPayload::StatePower { level: 65535 },
                    LifxPayload::GetExtendedColorZones => {
                        LifxPayload::StateExtendedColorZones(StateExtendedColorZones {
                            zones_count: 60,
                            zone_index: 0,
                            colors_count: 60,
                            colors: [Hsbk::OFF; MAX_EXTENDED_ZONES],
                        })
                    }
                    _ => continue,
                };
                let pkt_type = match reply {
                    LifxPayload::StateService { .. } => PKT_STATE_SERVICE,
                    LifxPayload::StateVersion { .. } => PKT_STATE_VERSION,
                    LifxPayload::StateLabel { .. } => PKT_STATE_LABEL,
                    LifxPayload::StatePower { .. } => PKT_STATE_POWER,
                    LifxPayload::StateExtendedColorZones(_) => PKT_STATE_EXTENDED_COLOR_ZONES,
                    _ => 0,
                };
                let reply_hdr = FrameHeader::live(
                    req_hdr.source,
                    device_mac,
                    req_hdr.sequence,
                    pkt_type,
                    reply.wire_len(),
                )
                .expect("reply header");
                let len = encode_packet(reply_hdr, &reply, &mut out).expect("encode reply");
                let _ = device_sock.send_to(&out[..len], peer).await;
            }
        });

        let client_sock =
            UdpSocket::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind client socket");
        let cfg = DiscoveryConfig {
            lifx_port: device_addr.port(),
            target_ip: Some(device_addr.ip()),
            timeout: Duration::from_millis(250),
            retry_interval: Duration::from_millis(100),
            metadata_timeout: Duration::from_millis(250),
            source: DEFAULT_SOURCE_ID,
        };

        let devices = discover_devices_with_socket(&client_sock, device_addr, &cfg)
            .await
            .expect("discover mock device");
        server.abort();

        assert_eq!(devices.len(), 1);
        let dev = &devices[0];
        assert_eq!(dev.mac, device_mac);
        assert_eq!(dev.ip, device_addr.ip());
        assert_eq!(dev.port, device_addr.port());
        assert_eq!(dev.vendor, Some(1));
        assert_eq!(dev.product, Some(162));
        assert_eq!(dev.label.as_deref(), Some("DJ Neon Flex"));
        assert_eq!(dev.power_level, Some(65535));
        assert_eq!(dev.zones_count, Some(60));
        assert!(dev.supports_extended_zones);
        assert!(dev.is_neon_flex_60());
        assert_eq!(select_primary_device(&devices), Some(dev));
    }
}
