//! Zero-allocation LIFX LAN protocol v2 binary codec.
//!
//! All multi-byte integers and floats on the wire use little-endian byte order.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{LightsError, Result};
use crate::types::{Hsbk, ZONE_COUNT, ZoneFrame};

/// LIFX LAN protocol number encoded in the 12-bit `protocol` header field.
pub const LIFX_PROTOCOL_NUMBER: u16 = 1024;

/// Fixed byte length of the LIFX LAN header (Frame + FrameAddress + ProtocolHeader).
pub const HEADER_LEN: usize = 36;

/// Maximum number of zones carried by `SetExtendedColorZones` / `StateExtendedColorZones`.
pub const MAX_EXTENDED_ZONES: usize = 82;

/// Payload length in bytes for `SetExtendedColorZones` (510).
pub const SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN: usize = 8 + MAX_EXTENDED_ZONES * 8;

/// Total UDP packet length in bytes for `SetExtendedColorZones` (510).
pub const SET_EXTENDED_COLOR_ZONES_PACKET_LEN: usize =
    HEADER_LEN + SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN;

/// Payload length in bytes for `StateExtendedColorZones` (512).
pub const STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN: usize = 5 + MAX_EXTENDED_ZONES * 8;

/// Total UDP packet length in bytes for `StateExtendedColorZones` (512).
pub const STATE_EXTENDED_COLOR_ZONES_PACKET_LEN: usize =
    HEADER_LEN + STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN;

/// Payload length in bytes for `StateService` (3).
pub const STATE_SERVICE_PAYLOAD_LEN: usize = 5;

/// Payload length in bytes for `SetPower` (21) and `StatePower` (22).
pub const POWER_PAYLOAD_LEN: usize = 2;

/// Payload length in bytes for `StateLabel` (25).
pub const STATE_LABEL_PAYLOAD_LEN: usize = 32;

/// Payload length in bytes for `StateVersion` (33).
pub const STATE_VERSION_PAYLOAD_LEN: usize = 12;

/// Payload length in bytes for `SetWaveform` (103).
pub const SET_WAVEFORM_PAYLOAD_LEN: usize = 21;

/// Payload length in bytes for `SetWaveformOptional` (119).
pub const SET_WAVEFORM_OPTIONAL_PAYLOAD_LEN: usize = 25;

/// Packet type IDs defined by the LIFX LAN protocol.
pub const PKT_GET_SERVICE: u16 = 2;
pub const PKT_STATE_SERVICE: u16 = 3;
pub const PKT_GET_POWER: u16 = 20;
pub const PKT_SET_POWER: u16 = 21;
pub const PKT_STATE_POWER: u16 = 22;
pub const PKT_GET_LABEL: u16 = 23;
pub const PKT_STATE_LABEL: u16 = 25;
pub const PKT_GET_VERSION: u16 = 32;
pub const PKT_STATE_VERSION: u16 = 33;
pub const PKT_ACKNOWLEDGEMENT: u16 = 45;
pub const PKT_SET_WAVEFORM: u16 = 103;
pub const PKT_SET_WAVEFORM_OPTIONAL: u16 = 119;
pub const PKT_SET_EXTENDED_COLOR_ZONES: u16 = 510;
pub const PKT_GET_EXTENDED_COLOR_ZONES: u16 = 511;
pub const PKT_STATE_EXTENDED_COLOR_ZONES: u16 = 512;

/// 6-byte LIFX device MAC address (encoded in the first 6 bytes of the 8-byte `target` field).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    /// All-zero target address used for tagged broadcast discovery packets.
    pub const BROADCAST: Self = Self([0; 6]);

    /// Returns `true` when all 6 MAC bytes are zero.
    #[must_use]
    pub const fn is_broadcast(self) -> bool {
        matches!(self.0, [0, 0, 0, 0, 0, 0])
    }

    /// Encodes the MAC address into the 8-byte LIFX `target` wire field (`[mac..., 0, 0]`).
    #[must_use]
    pub const fn to_target_bytes(self) -> [u8; 8] {
        [
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5], 0, 0,
        ]
    }

    /// Decodes a MAC address from the 8-byte LIFX `target` wire field.
    #[must_use]
    pub const fn from_target_bytes(bytes: [u8; 8]) -> Self {
        Self([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]])
    }
}

impl fmt::Debug for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacAddress({self})")
    }
}

impl fmt::Display for MacAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

impl FromStr for MacAddress {
    type Err = LightsError;

    fn from_str(s: &str) -> Result<Self> {
        let sep = if s.contains(':') { ':' } else { '-' };
        let parts: Vec<&str> = s.split(sep).collect();
        if parts.len() != 6 {
            return Err(LightsError::InvalidInput(format!(
                "invalid MAC address `{s}`: expected 6 octets"
            )));
        }
        let mut bytes = [0u8; 6];
        for (dst, part) in bytes.iter_mut().zip(parts) {
            if part.len() != 2 {
                return Err(LightsError::InvalidInput(format!(
                    "invalid MAC octet `{part}` in `{s}`"
                )));
            }
            *dst = u8::from_str_radix(part, 16).map_err(|_| {
                LightsError::InvalidInput(format!("invalid hex octet `{part}` in `{s}`"))
            })?;
        }
        Ok(Self(bytes))
    }
}

impl Serialize for MacAddress {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for MacAddress {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// 36-byte LIFX LAN packet header (`Frame` + `FrameAddress` + `ProtocolHeader`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    /// Total message size in bytes (36-byte header + payload).
    pub size: u16,
    /// 2-bit message origin indicator (must be `0`).
    pub origin: u8,
    /// When `true`, devices ignore `target` and handle the packet as a broadcast.
    pub tagged: bool,
    /// Must be `true` for all LIFX LAN v2 packets.
    pub addressable: bool,
    /// 12-bit protocol number (`1024`).
    pub protocol: u16,
    /// Client-chosen non-zero identifier so devices unicast replies back to the sender.
    pub source: u32,
    /// Target device MAC address (`MacAddress::BROADCAST` when `tagged == true`).
    pub target: MacAddress,
    /// Request a corresponding `State*` reply from the device.
    pub res_required: bool,
    /// Request an `Acknowledgement` (packet `45`) reply from the device.
    pub ack_required: bool,
    /// Wrap-around message sequence number.
    pub sequence: u8,
    /// LIFX message type identifier.
    pub pkt_type: u16,
}

impl FrameHeader {
    /// Builds a fire-and-forget live-control header (`ack_required = false`, `res_required = false`).
    pub fn live(
        source: u32,
        target: MacAddress,
        sequence: u8,
        pkt_type: u16,
        payload_len: usize,
    ) -> Result<Self> {
        let total_len = HEADER_LEN + payload_len;
        let size = u16::try_from(total_len).map_err(|_| {
            LightsError::Protocol(format!("packet size {total_len} exceeds u16::MAX"))
        })?;
        Ok(Self {
            size,
            origin: 0,
            tagged: target.is_broadcast(),
            addressable: true,
            protocol: LIFX_PROTOCOL_NUMBER,
            source,
            target,
            res_required: false,
            ack_required: false,
            sequence,
            pkt_type,
        })
    }

    /// Builds a query header (`res_required = true`, `ack_required = false`).
    #[must_use]
    pub fn query(
        source: u32,
        target: MacAddress,
        tagged: bool,
        sequence: u8,
        pkt_type: u16,
    ) -> Self {
        Self {
            size: HEADER_LEN as u16,
            origin: 0,
            tagged,
            addressable: true,
            protocol: LIFX_PROTOCOL_NUMBER,
            source,
            target: if tagged {
                MacAddress::BROADCAST
            } else {
                target
            },
            res_required: true,
            ack_required: false,
            sequence,
            pkt_type,
        }
    }

    /// Encodes the 36-byte header into `out` without allocating.
    pub fn encode_into(&self, out: &mut [u8]) -> Result<()> {
        if out.len() < HEADER_LEN {
            return Err(LightsError::Protocol(format!(
                "buffer too small for LIFX header: got {} bytes, need {HEADER_LEN}",
                out.len()
            )));
        }
        if self.origin > 0b11 {
            return Err(LightsError::Protocol(format!(
                "invalid LIFX header origin {} (must fit in 2 bits)",
                self.origin
            )));
        }
        if self.protocol > 0x0FFF {
            return Err(LightsError::Protocol(format!(
                "invalid LIFX header protocol {} (must fit in 12 bits)",
                self.protocol
            )));
        }

        // Frame (8 bytes)
        out[0..2].copy_from_slice(&self.size.to_le_bytes());
        let frame_flags = (self.protocol & 0x0FFF)
            | (u16::from(self.addressable) << 12)
            | (u16::from(self.tagged) << 13)
            | (u16::from(self.origin & 0b11) << 14);
        out[2..4].copy_from_slice(&frame_flags.to_le_bytes());
        out[4..8].copy_from_slice(&self.source.to_le_bytes());

        // FrameAddress (16 bytes)
        out[8..16].copy_from_slice(&self.target.to_target_bytes());
        out[16..22].fill(0);
        out[22] = u8::from(self.res_required) | (u8::from(self.ack_required) << 1);
        out[23] = self.sequence;

        // ProtocolHeader (12 bytes)
        out[24..32].fill(0);
        out[32..34].copy_from_slice(&self.pkt_type.to_le_bytes());
        out[34..36].fill(0);

        Ok(())
    }

    /// Decodes a 36-byte LIFX header from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER_LEN {
            return Err(LightsError::Protocol(format!(
                "truncated LIFX header: got {} bytes, need {HEADER_LEN}",
                bytes.len()
            )));
        }

        let size = read_u16_le(bytes, 0)?;
        if usize::from(size) < HEADER_LEN {
            return Err(LightsError::Protocol(format!(
                "invalid LIFX header size {size} (must be at least {HEADER_LEN})"
            )));
        }

        let frame_flags = read_u16_le(bytes, 2)?;
        let protocol = frame_flags & 0x0FFF;
        let addressable = ((frame_flags >> 12) & 1) != 0;
        let tagged = ((frame_flags >> 13) & 1) != 0;
        let origin = ((frame_flags >> 14) & 0b11) as u8;

        if protocol != LIFX_PROTOCOL_NUMBER {
            return Err(LightsError::Protocol(format!(
                "unsupported LIFX protocol {protocol} (expected {LIFX_PROTOCOL_NUMBER})"
            )));
        }
        if !addressable {
            return Err(LightsError::Protocol(
                "invalid LIFX header: addressable bit is 0".to_owned(),
            ));
        }

        let source = read_u32_le(bytes, 4)?;
        let mut target_bytes = [0u8; 8];
        target_bytes.copy_from_slice(&bytes[8..16]);
        let target = MacAddress::from_target_bytes(target_bytes);

        let addr_flags = bytes[22];
        let res_required = (addr_flags & 0x01) != 0;
        let ack_required = (addr_flags & 0x02) != 0;
        let sequence = bytes[23];
        let pkt_type = read_u16_le(bytes, 32)?;

        Ok(Self {
            size,
            origin,
            tagged,
            addressable,
            protocol,
            source,
            target,
            res_required,
            ack_required,
            sequence,
            pkt_type,
        })
    }
}

/// Application timing behavior for `SetExtendedColorZones` (packet `510`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ApplicationRequest {
    /// Stage zone changes in device memory without rendering yet.
    NoApply = 0,
    /// Apply staged and current zone changes immediately.
    #[default]
    Apply = 1,
    /// Apply previously staged zone changes without modifying zone colors.
    ApplyOnly = 2,
}

impl TryFrom<u8> for ApplicationRequest {
    type Error = LightsError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::NoApply),
            1 => Ok(Self::Apply),
            2 => Ok(Self::ApplyOnly),
            _ => Err(LightsError::Protocol(format!(
                "invalid ApplicationRequest value {value}"
            ))),
        }
    }
}

/// Waveform generator shape for `SetWaveform` (103) and `SetWaveformOptional` (119).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Waveform {
    Saw = 0,
    Sine = 1,
    HalfSine = 2,
    Triangle = 3,
    Pulse = 4,
}

impl TryFrom<u8> for Waveform {
    type Error = LightsError;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Saw),
            1 => Ok(Self::Sine),
            2 => Ok(Self::HalfSine),
            3 => Ok(Self::Triangle),
            4 => Ok(Self::Pulse),
            _ => Err(LightsError::Protocol(format!(
                "invalid Waveform value {value}"
            ))),
        }
    }
}

/// Parameters shared by `SetWaveform` (103) and `SetWaveformOptional` (119).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WaveformParams {
    /// If `true`, device reverts to its previous color once cycles complete.
    pub transient: bool,
    /// Target HSBK color.
    pub color: Hsbk,
    /// Duration of one cycle in milliseconds.
    pub period_ms: u32,
    /// Number of cycles to run.
    pub cycles: f32,
    /// Waveform skew (`-32768..=32767`, duty-cycle bias for `Pulse`).
    pub skew_ratio: i16,
    /// Waveform shape.
    pub waveform: Waveform,
}

/// Payload for `SetExtendedColorZones` (510).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetExtendedColorZones {
    /// Transition duration in milliseconds.
    pub duration_ms: u32,
    /// Whether to apply immediately or buffer for later `ApplyOnly`.
    pub apply: ApplicationRequest,
    /// Starting 0-based zone index.
    pub zone_index: u16,
    /// Number of valid colors in `colors` (`0..=82`).
    pub colors_count: u8,
    /// Fixed 82-slot HSBK color array.
    pub colors: [Hsbk; MAX_EXTENDED_ZONES],
}

impl SetExtendedColorZones {
    /// Builds a `SetExtendedColorZones` payload from a full 60-zone [`ZoneFrame`].
    #[must_use]
    pub fn from_zone_frame(duration_ms: u32, apply: ApplicationRequest, frame: &ZoneFrame) -> Self {
        let mut colors = [Hsbk::OFF; MAX_EXTENDED_ZONES];
        colors[..ZONE_COUNT].copy_from_slice(frame.zones());
        Self {
            duration_ms,
            apply,
            zone_index: 0,
            colors_count: ZONE_COUNT as u8,
            colors,
        }
    }

    /// Builds a `SetExtendedColorZones` payload from an arbitrary slice of up to 82 zones.
    pub fn from_slice(
        duration_ms: u32,
        apply: ApplicationRequest,
        zone_index: u16,
        slice: &[Hsbk],
    ) -> Result<Self> {
        if slice.len() > MAX_EXTENDED_ZONES {
            return Err(LightsError::Protocol(format!(
                "SetExtendedColorZones supports at most {MAX_EXTENDED_ZONES} zones, got {}",
                slice.len()
            )));
        }
        let mut colors = [Hsbk::OFF; MAX_EXTENDED_ZONES];
        colors[..slice.len()].copy_from_slice(slice);
        Ok(Self {
            duration_ms,
            apply,
            zone_index,
            colors_count: slice.len() as u8,
            colors,
        })
    }
}

/// Payload for `StateExtendedColorZones` (512).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateExtendedColorZones {
    /// Total number of physical zones on the device (e.g. `60` for 5m Neon Flex).
    pub zones_count: u16,
    /// Starting 0-based zone index represented in this packet.
    pub zone_index: u16,
    /// Number of active entries in `colors` (`0..=82`).
    pub colors_count: u8,
    /// Fixed 82-slot HSBK color array.
    pub colors: [Hsbk; MAX_EXTENDED_ZONES],
}

/// Decoded or outgoing LIFX LAN message payload.
#[derive(Debug, Clone, PartialEq)]
pub enum LifxPayload {
    /// `GetService` (2) — discovery broadcast query.
    GetService,
    /// `StateService` (3) — service/port advertisement.
    StateService { service: u8, port: u32 },
    /// `GetPower` (20) — query current power level.
    GetPower,
    /// `SetPower` (21) — set power (`0` = off, `65535` = on).
    SetPower { level: u16 },
    /// `StatePower` (22) — current power level.
    StatePower { level: u16 },
    /// `GetLabel` (23) — query device label.
    GetLabel,
    /// `StateLabel` (25) — 32-byte UTF-8 device label.
    StateLabel { label: String },
    /// `GetVersion` (32) — query hardware vendor/product/version.
    GetVersion,
    /// `StateVersion` (33) — hardware vendor/product/version.
    StateVersion {
        vendor: u32,
        product: u32,
        version: u32,
    },
    /// `Acknowledgement` (45) — confirmation when `ack_required == true`.
    Acknowledgement,
    /// `SetWaveform` (103) — apply waveform across device.
    SetWaveform(WaveformParams),
    /// `SetWaveformOptional` (119) — apply waveform with per-channel preservation flags.
    SetWaveformOptional {
        params: WaveformParams,
        set_hue: bool,
        set_saturation: bool,
        set_brightness: bool,
        set_kelvin: bool,
    },
    /// `SetExtendedColorZones` (510) — update up to 82 addressable zones in one packet.
    SetExtendedColorZones(SetExtendedColorZones),
    /// `GetExtendedColorZones` (511) — query extended multi-zone state.
    GetExtendedColorZones,
    /// `StateExtendedColorZones` (512) — reported extended multi-zone state.
    StateExtendedColorZones(StateExtendedColorZones),
    /// Unhandled packet type decoded cleanly so unrelated LAN traffic can be ignored.
    Unknown { pkt_type: u16, payload_len: usize },
}

impl LifxPayload {
    /// Returns the LIFX packet type ID for this payload.
    #[must_use]
    pub const fn pkt_type(&self) -> u16 {
        match self {
            Self::GetService => PKT_GET_SERVICE,
            Self::StateService { .. } => PKT_STATE_SERVICE,
            Self::GetPower => PKT_GET_POWER,
            Self::SetPower { .. } => PKT_SET_POWER,
            Self::StatePower { .. } => PKT_STATE_POWER,
            Self::GetLabel => PKT_GET_LABEL,
            Self::StateLabel { .. } => PKT_STATE_LABEL,
            Self::GetVersion => PKT_GET_VERSION,
            Self::StateVersion { .. } => PKT_STATE_VERSION,
            Self::Acknowledgement => PKT_ACKNOWLEDGEMENT,
            Self::SetWaveform(_) => PKT_SET_WAVEFORM,
            Self::SetWaveformOptional { .. } => PKT_SET_WAVEFORM_OPTIONAL,
            Self::SetExtendedColorZones(_) => PKT_SET_EXTENDED_COLOR_ZONES,
            Self::GetExtendedColorZones => PKT_GET_EXTENDED_COLOR_ZONES,
            Self::StateExtendedColorZones(_) => PKT_STATE_EXTENDED_COLOR_ZONES,
            Self::Unknown { pkt_type, .. } => *pkt_type,
        }
    }

    /// Returns the wire payload size in bytes.
    #[must_use]
    pub const fn wire_len(&self) -> usize {
        match self {
            Self::GetService
            | Self::GetPower
            | Self::GetLabel
            | Self::GetVersion
            | Self::Acknowledgement
            | Self::GetExtendedColorZones => 0,
            Self::StateService { .. } => STATE_SERVICE_PAYLOAD_LEN,
            Self::SetPower { .. } | Self::StatePower { .. } => POWER_PAYLOAD_LEN,
            Self::StateLabel { .. } => STATE_LABEL_PAYLOAD_LEN,
            Self::StateVersion { .. } => STATE_VERSION_PAYLOAD_LEN,
            Self::SetWaveform(_) => SET_WAVEFORM_PAYLOAD_LEN,
            Self::SetWaveformOptional { .. } => SET_WAVEFORM_OPTIONAL_PAYLOAD_LEN,
            Self::SetExtendedColorZones(_) => SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
            Self::StateExtendedColorZones(_) => STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
            Self::Unknown { payload_len, .. } => *payload_len,
        }
    }

    /// Encodes the payload bytes into `out`, returning the number of bytes written.
    pub fn encode_into(&self, out: &mut [u8]) -> Result<usize> {
        let needed = self.wire_len();
        if out.len() < needed {
            return Err(LightsError::Protocol(format!(
                "buffer too small for packet {} payload: got {} bytes, need {needed}",
                self.pkt_type(),
                out.len()
            )));
        }

        match self {
            Self::GetService
            | Self::GetPower
            | Self::GetLabel
            | Self::GetVersion
            | Self::Acknowledgement
            | Self::GetExtendedColorZones => Ok(0),
            Self::StateService { service, port } => {
                out[0] = *service;
                out[1..5].copy_from_slice(&port.to_le_bytes());
                Ok(STATE_SERVICE_PAYLOAD_LEN)
            }
            Self::SetPower { level } | Self::StatePower { level } => {
                out[0..2].copy_from_slice(&level.to_le_bytes());
                Ok(POWER_PAYLOAD_LEN)
            }
            Self::StateLabel { label } => {
                out[..STATE_LABEL_PAYLOAD_LEN].fill(0);
                let bytes = label.as_bytes();
                let copy_len = bytes.len().min(STATE_LABEL_PAYLOAD_LEN);
                out[..copy_len].copy_from_slice(&bytes[..copy_len]);
                Ok(STATE_LABEL_PAYLOAD_LEN)
            }
            Self::StateVersion {
                vendor,
                product,
                version,
            } => {
                out[0..4].copy_from_slice(&vendor.to_le_bytes());
                out[4..8].copy_from_slice(&product.to_le_bytes());
                out[8..12].copy_from_slice(&version.to_le_bytes());
                Ok(STATE_VERSION_PAYLOAD_LEN)
            }
            Self::SetWaveform(params) => {
                encode_waveform_params(params, &mut out[..SET_WAVEFORM_PAYLOAD_LEN]);
                Ok(SET_WAVEFORM_PAYLOAD_LEN)
            }
            Self::SetWaveformOptional {
                params,
                set_hue,
                set_saturation,
                set_brightness,
                set_kelvin,
            } => {
                encode_waveform_params(params, &mut out[..SET_WAVEFORM_PAYLOAD_LEN]);
                out[21] = u8::from(*set_hue);
                out[22] = u8::from(*set_saturation);
                out[23] = u8::from(*set_brightness);
                out[24] = u8::from(*set_kelvin);
                Ok(SET_WAVEFORM_OPTIONAL_PAYLOAD_LEN)
            }
            Self::SetExtendedColorZones(cmd) => {
                if usize::from(cmd.colors_count) > MAX_EXTENDED_ZONES {
                    return Err(LightsError::Protocol(format!(
                        "SetExtendedColorZones colors_count {} exceeds {MAX_EXTENDED_ZONES}",
                        cmd.colors_count
                    )));
                }
                out[0..4].copy_from_slice(&cmd.duration_ms.to_le_bytes());
                out[4] = cmd.apply as u8;
                out[5..7].copy_from_slice(&cmd.zone_index.to_le_bytes());
                out[7] = cmd.colors_count;
                for (idx, color) in cmd.colors.iter().enumerate() {
                    encode_hsbk(*color, &mut out[8 + idx * 8..8 + (idx + 1) * 8]);
                }
                Ok(SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN)
            }
            Self::StateExtendedColorZones(state) => {
                if usize::from(state.colors_count) > MAX_EXTENDED_ZONES {
                    return Err(LightsError::Protocol(format!(
                        "StateExtendedColorZones colors_count {} exceeds {MAX_EXTENDED_ZONES}",
                        state.colors_count
                    )));
                }
                out[0..2].copy_from_slice(&state.zones_count.to_le_bytes());
                out[2..4].copy_from_slice(&state.zone_index.to_le_bytes());
                out[4] = state.colors_count;
                for (idx, color) in state.colors.iter().enumerate() {
                    encode_hsbk(*color, &mut out[5 + idx * 8..5 + (idx + 1) * 8]);
                }
                Ok(STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN)
            }
            Self::Unknown { pkt_type, .. } => Err(LightsError::Protocol(format!(
                "cannot encode unknown LIFX packet type {pkt_type}"
            ))),
        }
    }
}

/// Encodes a complete LIFX packet into `out` without heap allocation, returning total byte length.
pub fn encode_packet(
    mut header: FrameHeader,
    payload: &LifxPayload,
    out: &mut [u8],
) -> Result<usize> {
    let payload_len = payload.wire_len();
    let total_len = HEADER_LEN + payload_len;
    if out.len() < total_len {
        return Err(LightsError::Protocol(format!(
            "buffer too small for packet {}: got {} bytes, need {total_len}",
            payload.pkt_type(),
            out.len()
        )));
    }
    header.size = u16::try_from(total_len).map_err(|_| {
        LightsError::Protocol(format!("packet size {total_len} exceeds u16::MAX"))
    })?;
    header.pkt_type = payload.pkt_type();
    header.encode_into(&mut out[..HEADER_LEN])?;
    let written = payload.encode_into(&mut out[HEADER_LEN..total_len])?;
    debug_assert_eq!(written, payload_len);
    Ok(total_len)
}

/// Addressing pair (`source` client ID + target device MAC) for live encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifxTarget {
    /// Client-chosen non-zero source ID.
    pub source: u32,
    /// Target device MAC address.
    pub mac: MacAddress,
}

impl LifxTarget {
    /// Creates a new addressing pair.
    #[must_use]
    pub const fn new(source: u32, mac: MacAddress) -> Self {
        Self { source, mac }
    }
}

/// Encodes a live-frame `SetExtendedColorZones` (510) packet directly from a zone slice
/// into a fixed 700-byte buffer with zero heap allocation and `ack_required = false`,
/// `res_required = false`.
pub fn encode_set_extended_color_zones_into(
    out: &mut [u8; SET_EXTENDED_COLOR_ZONES_PACKET_LEN],
    target: LifxTarget,
    sequence: u8,
    duration_ms: u32,
    apply: ApplicationRequest,
    zone_index: u16,
    colors: &[Hsbk],
) -> Result<usize> {
    if colors.len() > MAX_EXTENDED_ZONES {
        return Err(LightsError::Protocol(format!(
            "SetExtendedColorZones supports at most {MAX_EXTENDED_ZONES} zones, got {}",
            colors.len()
        )));
    }

    let header = FrameHeader::live(
        target.source,
        target.mac,
        sequence,
        PKT_SET_EXTENDED_COLOR_ZONES,
        SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
    )?;
    header.encode_into(&mut out[..HEADER_LEN])?;

    let payload = &mut out[HEADER_LEN..SET_EXTENDED_COLOR_ZONES_PACKET_LEN];
    payload[0..4].copy_from_slice(&duration_ms.to_le_bytes());
    payload[4] = apply as u8;
    payload[5..7].copy_from_slice(&zone_index.to_le_bytes());
    payload[7] = colors.len() as u8;

    let active_bytes = colors.len() * 8;
    for (idx, &color) in colors.iter().enumerate() {
        encode_hsbk(color, &mut payload[8 + idx * 8..8 + (idx + 1) * 8]);
    }
    payload[8 + active_bytes..].fill(0);

    Ok(SET_EXTENDED_COLOR_ZONES_PACKET_LEN)
}

/// Convenience helper for encoding a full 60-zone [`ZoneFrame`] into a 700-byte UDP buffer.
pub fn encode_zone_frame_into(
    out: &mut [u8; SET_EXTENDED_COLOR_ZONES_PACKET_LEN],
    target: LifxTarget,
    sequence: u8,
    duration_ms: u32,
    frame: &ZoneFrame,
) -> Result<usize> {
    encode_set_extended_color_zones_into(
        out,
        target,
        sequence,
        duration_ms,
        ApplicationRequest::Apply,
        0,
        frame.zones(),
    )
}

/// Decodes a complete LIFX LAN packet from `bytes`.
pub fn decode_packet(bytes: &[u8]) -> Result<(FrameHeader, LifxPayload)> {
    let header = FrameHeader::decode(bytes)?;
    let total_len = usize::from(header.size);
    if bytes.len() < total_len {
        return Err(LightsError::Protocol(format!(
            "truncated LIFX packet {}: header declares {total_len} bytes, got {}",
            header.pkt_type,
            bytes.len()
        )));
    }

    let payload = &bytes[HEADER_LEN..total_len];
    let decoded = match header.pkt_type {
        PKT_GET_SERVICE => LifxPayload::GetService,
        PKT_STATE_SERVICE => {
            require_len(header.pkt_type, payload, STATE_SERVICE_PAYLOAD_LEN)?;
            LifxPayload::StateService {
                service: payload[0],
                port: read_u32_le(payload, 1)?,
            }
        }
        PKT_GET_POWER => LifxPayload::GetPower,
        PKT_SET_POWER => {
            require_len(header.pkt_type, payload, POWER_PAYLOAD_LEN)?;
            LifxPayload::SetPower {
                level: read_u16_le(payload, 0)?,
            }
        }
        PKT_STATE_POWER => {
            require_len(header.pkt_type, payload, POWER_PAYLOAD_LEN)?;
            LifxPayload::StatePower {
                level: read_u16_le(payload, 0)?,
            }
        }
        PKT_GET_LABEL => LifxPayload::GetLabel,
        PKT_STATE_LABEL => {
            require_len(header.pkt_type, payload, STATE_LABEL_PAYLOAD_LEN)?;
            let raw = payload[..STATE_LABEL_PAYLOAD_LEN]
                .split(|&b| b == 0)
                .next()
                .unwrap_or(&[]);
            LifxPayload::StateLabel {
                label: String::from_utf8_lossy(raw).into_owned(),
            }
        }
        PKT_GET_VERSION => LifxPayload::GetVersion,
        PKT_STATE_VERSION => {
            require_len(header.pkt_type, payload, STATE_VERSION_PAYLOAD_LEN)?;
            LifxPayload::StateVersion {
                vendor: read_u32_le(payload, 0)?,
                product: read_u32_le(payload, 4)?,
                version: read_u32_le(payload, 8)?,
            }
        }
        PKT_ACKNOWLEDGEMENT => LifxPayload::Acknowledgement,
        PKT_SET_WAVEFORM => {
            require_len(header.pkt_type, payload, SET_WAVEFORM_PAYLOAD_LEN)?;
            LifxPayload::SetWaveform(decode_waveform_params(payload)?)
        }
        PKT_SET_WAVEFORM_OPTIONAL => {
            require_len(header.pkt_type, payload, SET_WAVEFORM_OPTIONAL_PAYLOAD_LEN)?;
            LifxPayload::SetWaveformOptional {
                params: decode_waveform_params(&payload[..SET_WAVEFORM_PAYLOAD_LEN])?,
                set_hue: payload[21] != 0,
                set_saturation: payload[22] != 0,
                set_brightness: payload[23] != 0,
                set_kelvin: payload[24] != 0,
            }
        }
        PKT_SET_EXTENDED_COLOR_ZONES => {
            require_len(
                header.pkt_type,
                payload,
                SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
            )?;
            let duration_ms = read_u32_le(payload, 0)?;
            let apply = ApplicationRequest::try_from(payload[4])?;
            let zone_index = read_u16_le(payload, 5)?;
            let colors_count = payload[7];
            if usize::from(colors_count) > MAX_EXTENDED_ZONES {
                return Err(LightsError::Protocol(format!(
                    "SetExtendedColorZones colors_count {colors_count} exceeds {MAX_EXTENDED_ZONES}"
                )));
            }
            let mut colors = [Hsbk::OFF; MAX_EXTENDED_ZONES];
            for (idx, color) in colors.iter_mut().enumerate() {
                *color = decode_hsbk(&payload[8 + idx * 8..8 + (idx + 1) * 8])?;
            }
            LifxPayload::SetExtendedColorZones(SetExtendedColorZones {
                duration_ms,
                apply,
                zone_index,
                colors_count,
                colors,
            })
        }
        PKT_GET_EXTENDED_COLOR_ZONES => LifxPayload::GetExtendedColorZones,
        PKT_STATE_EXTENDED_COLOR_ZONES => {
            require_len(
                header.pkt_type,
                payload,
                STATE_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
            )?;
            let zones_count = read_u16_le(payload, 0)?;
            let zone_index = read_u16_le(payload, 2)?;
            let colors_count = payload[4];
            if usize::from(colors_count) > MAX_EXTENDED_ZONES {
                return Err(LightsError::Protocol(format!(
                    "StateExtendedColorZones colors_count {colors_count} exceeds {MAX_EXTENDED_ZONES}"
                )));
            }
            let mut colors = [Hsbk::OFF; MAX_EXTENDED_ZONES];
            for (idx, color) in colors.iter_mut().enumerate() {
                *color = decode_hsbk(&payload[5 + idx * 8..5 + (idx + 1) * 8])?;
            }
            LifxPayload::StateExtendedColorZones(StateExtendedColorZones {
                zones_count,
                zone_index,
                colors_count,
                colors,
            })
        }
        other => LifxPayload::Unknown {
            pkt_type: other,
            payload_len: payload.len(),
        },
    };

    Ok((header, decoded))
}

#[inline]
fn encode_hsbk(color: Hsbk, out: &mut [u8]) {
    out[0..2].copy_from_slice(&color.hue.to_le_bytes());
    out[2..4].copy_from_slice(&color.saturation.to_le_bytes());
    out[4..6].copy_from_slice(&color.brightness.to_le_bytes());
    out[6..8].copy_from_slice(&color.kelvin.to_le_bytes());
}

#[inline]
fn decode_hsbk(bytes: &[u8]) -> Result<Hsbk> {
    Ok(Hsbk {
        hue: read_u16_le(bytes, 0)?,
        saturation: read_u16_le(bytes, 2)?,
        brightness: read_u16_le(bytes, 4)?,
        kelvin: read_u16_le(bytes, 6)?,
    })
}

fn encode_waveform_params(params: &WaveformParams, out: &mut [u8]) {
    out[0] = 0; // reserved
    out[1] = u8::from(params.transient);
    encode_hsbk(params.color, &mut out[2..10]);
    out[10..14].copy_from_slice(&params.period_ms.to_le_bytes());
    out[14..18].copy_from_slice(&params.cycles.to_le_bytes());
    out[18..20].copy_from_slice(&params.skew_ratio.to_le_bytes());
    out[20] = params.waveform as u8;
}

fn decode_waveform_params(bytes: &[u8]) -> Result<WaveformParams> {
    Ok(WaveformParams {
        transient: bytes[1] != 0,
        color: decode_hsbk(&bytes[2..10])?,
        period_ms: read_u32_le(bytes, 10)?,
        cycles: read_f32_le(bytes, 14)?,
        skew_ratio: read_i16_le(bytes, 18)?,
        waveform: Waveform::try_from(bytes[20])?,
    })
}

#[inline]
fn require_len(pkt_type: u16, payload: &[u8], expected: usize) -> Result<()> {
    if payload.len() < expected {
        return Err(LightsError::Protocol(format!(
            "packet {pkt_type} payload too short: got {} bytes, expected at least {expected}",
            payload.len()
        )));
    }
    Ok(())
}

#[inline]
fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| LightsError::Protocol("unexpected EOF reading u16".to_owned()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_i16_le(bytes: &[u8], offset: usize) -> Result<i16> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| LightsError::Protocol("unexpected EOF reading i16".to_owned()))?;
    Ok(i16::from_le_bytes([slice[0], slice[1]]))
}

#[inline]
fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| LightsError::Protocol("unexpected EOF reading u32".to_owned()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[inline]
fn read_f32_le(bytes: &[u8], offset: usize) -> Result<f32> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| LightsError::Protocol("unexpected EOF reading f32".to_owned()))?;
    Ok(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_byte_layout_matches_lifx_spec() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x12, 0x34, 0x56]);
        let header = FrameHeader {
            size: 49,
            origin: 0,
            tagged: true,
            addressable: true,
            protocol: 1024,
            source: 0x1234_5678,
            target: mac,
            res_required: true,
            ack_required: false,
            sequence: 42,
            pkt_type: PKT_SET_POWER,
        };

        let mut buf = [0u8; HEADER_LEN];
        header.encode_into(&mut buf).expect("encode header");

        // size = 49 (0x0031 LE)
        assert_eq!(&buf[0..2], &[0x31, 0x00]);
        // tagged(1) << 13 | addressable(1) << 12 | protocol(0x0400) = 0x3400 LE -> [0x00, 0x34]
        assert_eq!(&buf[2..4], &[0x00, 0x34]);
        // source = 0x12345678 LE
        assert_eq!(&buf[4..8], &[0x78, 0x56, 0x34, 0x12]);
        // target MAC + 2 zero padding bytes
        assert_eq!(
            &buf[8..16],
            &[0xd0, 0x73, 0xd5, 0x12, 0x34, 0x56, 0x00, 0x00]
        );
        // reserved1
        assert_eq!(&buf[16..22], &[0; 6]);
        // flags: res_required = 1 (bit 0), ack_required = 0 (bit 1)
        assert_eq!(buf[22], 0x01);
        // sequence
        assert_eq!(buf[23], 42);
        // reserved2
        assert_eq!(&buf[24..32], &[0; 8]);
        // pkt_type = 21 (0x0015 LE)
        assert_eq!(&buf[32..34], &[0x15, 0x00]);
        // reserved3
        assert_eq!(&buf[34..36], &[0x00, 0x00]);

        let decoded = FrameHeader::decode(&buf).expect("decode header");
        assert_eq!(decoded, header);
    }

    #[test]
    fn live_header_defaults_ack_and_res_false() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0xaa, 0xbb, 0xcc]);
        let header = FrameHeader::live(
            0x4C49_4658,
            mac,
            7,
            PKT_SET_EXTENDED_COLOR_ZONES,
            SET_EXTENDED_COLOR_ZONES_PAYLOAD_LEN,
        )
        .expect("build live header");
        assert!(!header.tagged);
        assert!(header.addressable);
        assert_eq!(header.protocol, 1024);
        assert!(!header.ack_required);
        assert!(!header.res_required);
        assert_eq!(header.size, SET_EXTENDED_COLOR_ZONES_PACKET_LEN as u16);

        let mut buf = [0u8; HEADER_LEN];
        header.encode_into(&mut buf).expect("encode live header");
        // addressable(1) << 12 | protocol(0x0400) = 0x1400 LE -> [0x00, 0x14]
        assert_eq!(&buf[2..4], &[0x00, 0x14]);
        assert_eq!(buf[22], 0x00);
    }

    #[test]
    fn get_service_and_state_service_roundtrip() {
        let mut buf = [0u8; 64];
        let query = FrameHeader::query(0xCAFE_BABE, MacAddress::BROADCAST, true, 1, PKT_GET_SERVICE);
        let len = encode_packet(query, &LifxPayload::GetService, &mut buf).expect("encode GetService");
        assert_eq!(len, HEADER_LEN);

        let (hdr, payload) = decode_packet(&buf[..len]).expect("decode GetService");
        assert!(hdr.tagged);
        assert_eq!(hdr.source, 0xCAFE_BABE);
        assert_eq!(payload, LifxPayload::GetService);

        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x01, 0x02, 0x03]);
        let reply_hdr = FrameHeader::live(0xCAFE_BABE, mac, 1, PKT_STATE_SERVICE, 5).expect("hdr");
        let reply = LifxPayload::StateService {
            service: 1,
            port: 56700,
        };
        let len = encode_packet(reply_hdr, &reply, &mut buf).expect("encode StateService");
        assert_eq!(len, 41);
        assert_eq!(buf[36], 1);
        assert_eq!(&buf[37..41], &56700u32.to_le_bytes());

        let (dec_hdr, dec_payload) = decode_packet(&buf[..len]).expect("decode StateService");
        assert_eq!(dec_hdr.target, mac);
        assert_eq!(dec_payload, reply);
    }

    #[test]
    fn version_power_and_label_roundtrip() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x10, 0x20, 0x30]);
        let mut buf = [0u8; 128];

        let packets = vec![
            LifxPayload::GetVersion,
            LifxPayload::StateVersion {
                vendor: 1,
                product: 162,
                version: 0,
            },
            LifxPayload::GetPower,
            LifxPayload::SetPower { level: 65535 },
            LifxPayload::StatePower { level: 0 },
            LifxPayload::GetLabel,
            LifxPayload::StateLabel {
                label: "Neon Flex".to_owned(),
            },
            LifxPayload::Acknowledgement,
            LifxPayload::GetExtendedColorZones,
        ];

        for pkt in packets {
            let hdr = FrameHeader::live(1, mac, 9, pkt.pkt_type(), pkt.wire_len()).expect("hdr");
            let len = encode_packet(hdr, &pkt, &mut buf).expect("encode");
            let (dec_hdr, dec_pkt) = decode_packet(&buf[..len]).expect("decode");
            assert_eq!(dec_hdr.pkt_type, pkt.pkt_type());
            assert_eq!(dec_pkt, pkt);
        }
    }

    #[test]
    fn set_extended_color_zones_byte_exact_and_60_zone_frame() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x44, 0x55, 0x66]);
        let frame = ZoneFrame::from_fn(|idx, _| {
            Hsbk::new(
                (idx as u16) * 1000,
                65535,
                32768,
                3500 + (idx as u16) * 10,
            )
        });

        let mut buf = [0u8; SET_EXTENDED_COLOR_ZONES_PACKET_LEN];
        let len = encode_zone_frame_into(&mut buf, LifxTarget::new(0x1122_3344, mac), 3, 0, &frame)
            .expect("encode zone frame");
        assert_eq!(len, 700);

        // Verify byte offsets inside payload
        // duration = 0
        assert_eq!(&buf[36..40], &[0, 0, 0, 0]);
        // apply = 1 (Apply)
        assert_eq!(buf[40], 1);
        // zone_index = 0
        assert_eq!(&buf[41..43], &[0, 0]);
        // colors_count = 60
        assert_eq!(buf[43], 60);
        // zone 0 HSBK
        assert_eq!(&buf[44..46], &0u16.to_le_bytes());
        assert_eq!(&buf[46..48], &65535u16.to_le_bytes());
        assert_eq!(&buf[48..50], &32768u16.to_le_bytes());
        assert_eq!(&buf[50..52], &3500u16.to_le_bytes());
        // zone 59 HSBK starts at 44 + 59 * 8 = 516
        assert_eq!(&buf[516..518], &(59u16 * 1000).to_le_bytes());
        assert_eq!(&buf[522..524], &(3500u16 + 59 * 10).to_le_bytes());
        // trailing zone 60..82 padded with zeros
        assert!(buf[524..700].iter().all(|&b| b == 0));

        let (hdr, decoded) = decode_packet(&buf).expect("decode SetExtendedColorZones");
        assert!(!hdr.ack_required);
        assert!(!hdr.res_required);
        assert_eq!(hdr.pkt_type, PKT_SET_EXTENDED_COLOR_ZONES);
        match decoded {
            LifxPayload::SetExtendedColorZones(cmd) => {
                assert_eq!(cmd.duration_ms, 0);
                assert_eq!(cmd.apply, ApplicationRequest::Apply);
                assert_eq!(cmd.zone_index, 0);
                assert_eq!(cmd.colors_count, 60);
                assert_eq!(&cmd.colors[..60], frame.zones());
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn state_extended_color_zones_roundtrip() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x77, 0x88, 0x99]);
        let mut colors = [Hsbk::OFF; MAX_EXTENDED_ZONES];
        colors[0] = Hsbk::new(100, 200, 300, 4000);
        colors[59] = Hsbk::new(60000, 65535, 65535, 2700);

        let state = StateExtendedColorZones {
            zones_count: 60,
            zone_index: 0,
            colors_count: 60,
            colors,
        };
        let payload = LifxPayload::StateExtendedColorZones(state);
        let hdr = FrameHeader::live(99, mac, 5, PKT_STATE_EXTENDED_COLOR_ZONES, payload.wire_len())
            .expect("hdr");
        let mut buf = [0u8; STATE_EXTENDED_COLOR_ZONES_PACKET_LEN];
        let len = encode_packet(hdr, &payload, &mut buf).expect("encode StateExtendedColorZones");
        assert_eq!(len, 697);

        let (_, decoded) = decode_packet(&buf[..len]).expect("decode StateExtendedColorZones");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn waveform_and_waveform_optional_roundtrip() {
        let mac = MacAddress([0xd0, 0x73, 0xd5, 0x11, 0x22, 0x33]);
        let params = WaveformParams {
            transient: true,
            color: Hsbk::new(21845, 65535, 65535, 3500),
            period_ms: 250,
            cycles: 2.5,
            skew_ratio: -16384,
            waveform: Waveform::Pulse,
        };

        let mut buf = [0u8; 128];

        let wf = LifxPayload::SetWaveform(params);
        let hdr = FrameHeader::live(7, mac, 1, PKT_SET_WAVEFORM, wf.wire_len()).expect("hdr");
        let len = encode_packet(hdr, &wf, &mut buf).expect("encode SetWaveform");
        assert_eq!(len, HEADER_LEN + 21);
        assert_eq!(buf[36], 0); // reserved
        assert_eq!(buf[37], 1); // transient
        assert_eq!(buf[56], Waveform::Pulse as u8);
        let (_, dec_wf) = decode_packet(&buf[..len]).expect("decode SetWaveform");
        assert_eq!(dec_wf, wf);

        let wf_opt = LifxPayload::SetWaveformOptional {
            params,
            set_hue: true,
            set_saturation: false,
            set_brightness: true,
            set_kelvin: false,
        };
        let hdr_opt =
            FrameHeader::live(7, mac, 2, PKT_SET_WAVEFORM_OPTIONAL, wf_opt.wire_len()).expect("hdr");
        let len_opt =
            encode_packet(hdr_opt, &wf_opt, &mut buf).expect("encode SetWaveformOptional");
        assert_eq!(len_opt, HEADER_LEN + 25);
        assert_eq!(&buf[57..61], &[1, 0, 1, 0]);
        let (_, dec_opt) = decode_packet(&buf[..len_opt]).expect("decode SetWaveformOptional");
        assert_eq!(dec_opt, wf_opt);
    }

    #[test]
    fn mac_address_parse_and_display() {
        let mac: MacAddress = "d0:73:d5:ab:cd:ef".parse().expect("parse mac");
        assert_eq!(mac.to_string(), "d0:73:d5:ab:cd:ef");
        let dashed: MacAddress = "D0-73-D5-AB-CD-EF".parse().expect("parse dashed mac");
        assert_eq!(dashed, mac);
        assert!("d0:73:d5:ab:cd".parse::<MacAddress>().is_err());
    }

    #[test]
    fn rejects_invalid_or_truncated_packets() {
        assert!(decode_packet(&[0u8; 10]).is_err());

        let mut bad_proto = [0u8; HEADER_LEN];
        FrameHeader::query(1, MacAddress::BROADCAST, true, 0, PKT_GET_SERVICE)
            .encode_into(&mut bad_proto)
            .expect("encode");
        bad_proto[2] = 0x01; // corrupt protocol from 1024 to 1025
        assert!(decode_packet(&bad_proto).is_err());
    }
}
