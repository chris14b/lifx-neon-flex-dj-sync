//! LIFX LAN protocol codec, device discovery, and frame pacing.
//!
//! Populated in T2 (LAN protocol & discovery) and T3 (phase-aligned UDP pacer).

pub mod discovery;
pub mod pacer;
pub mod protocol;

/// Standard LIFX LAN UDP port.
pub const LIFX_UDP_PORT: u16 = 56700;

pub use discovery::{
    DEFAULT_SOURCE_ID, DiscoveredDevice, DiscoveryConfig, discover_devices,
    discover_devices_with_socket, probe_device, select_primary_device,
};
pub use pacer::{
    ConnectedUdpTransport, DEFAULT_FPS_WINDOW, DEFAULT_MAX_FPS, DEFAULT_MIN_GUARD_INTERVAL,
    FramePacer, FramePriority, PacerConfig, PacerHandle, PacerTelemetry, PacketTransport,
    SwitchableTransportHandle, SwitchableUdpTransport,
};
pub use protocol::{
    ApplicationRequest, FrameHeader, HEADER_LEN, LIFX_PROTOCOL_NUMBER, LifxPayload, LifxTarget,
    MAX_EXTENDED_ZONES, MacAddress, PKT_ACKNOWLEDGEMENT, PKT_GET_EXTENDED_COLOR_ZONES,
    PKT_GET_LABEL, PKT_GET_POWER, PKT_GET_SERVICE, PKT_GET_VERSION, PKT_SET_EXTENDED_COLOR_ZONES,
    PKT_SET_POWER, PKT_SET_WAVEFORM, PKT_SET_WAVEFORM_OPTIONAL, PKT_STATE_EXTENDED_COLOR_ZONES,
    PKT_STATE_LABEL, PKT_STATE_POWER, PKT_STATE_SERVICE, PKT_STATE_VERSION,
    SET_EXTENDED_COLOR_ZONES_PACKET_LEN, SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
    STATE_EXTENDED_COLOR_ZONES_PACKET_LEN, STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
    SetExtendedColorZones, StateExtendedColorZones, Waveform, WaveformParams, decode_packet,
    encode_packet, encode_set_extended_color_zones_into, encode_zone_frame_into,
};
