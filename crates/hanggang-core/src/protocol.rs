use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use iroh::EndpointAddr;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::domain::PeerId;

const TICKET_PREFIX: &str = "HGV1-";
pub const MAX_CONTROL_SIZE: usize = 64 * 1024;
pub const MAX_VIDEO_PAYLOAD: usize = 2 * 1024 * 1024;
pub const MAX_AUDIO_DATAGRAM: usize = 1150;
pub const VIDEO_HEADER_SIZE: usize = 24;
pub const AUDIO_HEADER_SIZE: usize = 12;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomTicket {
    pub host: EndpointAddr,
    pub room_secret: [u8; 16],
    pub host_name: String,
    #[serde(default)]
    pub squad_name: String,
}

impl RoomTicket {
    pub fn encode(&self) -> Result<String> {
        let json = serde_json::to_vec(self)?;
        ensure!(json.len() <= MAX_CONTROL_SIZE, "room ticket too large");
        Ok(format!("{TICKET_PREFIX}{}", URL_SAFE_NO_PAD.encode(json)))
    }

    pub fn decode(s: &str) -> Result<Self> {
        let data = s.trim().strip_prefix(TICKET_PREFIX).context("invalid ticket prefix")?;
        ensure!(data.len() <= MAX_CONTROL_SIZE.div_ceil(3) * 4, "room ticket too large");
        let json = URL_SAFE_NO_PAD.decode(data)?;
        ensure!(json.len() <= MAX_CONTROL_SIZE, "room ticket too large");
        Ok(serde_json::from_slice(&json)?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerDirectoryEntry {
    pub id: PeerId,
    pub name: String,
    pub addr: EndpointAddr,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ControlMessage {
    Hello {
        room_secret: [u8; 16],
        peer_name: String,
        addr: EndpointAddr,
        #[serde(default)]
        audio_subscriptions: bool,
    },
    Welcome {
        peers: Vec<PeerDirectoryEntry>,
        #[serde(default)]
        host_name: String,
        #[serde(default)]
        squad_name: String,
        #[serde(default)]
        audio_subscriptions: bool,
    },
    Reject { reason: String },
    PeerJoined(PeerDirectoryEntry),
    PeerLeft { peer_id: PeerId },
    StreamMeta {
        video_live: bool,
        audio_live: bool,
        width: u32,
        height: u32,
        fps: u32,
    },
    RequestKeyframe,
    SetVideoPaused { paused: bool },
    SetAudioPaused { paused: bool },
    Ping { nonce: u64, sent_ms: u64 },
    Pong { nonce: u64, sent_ms: u64 },
    /// Wire compatibility with older hanggangview/1 clients; ignored on receipt.
    #[serde(rename = "TacticalPing")]
    LegacyIgnored {
        #[serde(default = "empty_peer_id", alias = "target_peer")]
        peer_id: PeerId,
        #[serde(default)]
        nx: f32,
        #[serde(default)]
        ny: f32,
    },
}

fn empty_peer_id() -> PeerId {
    PeerId(String::new())
}

fn decode_control(json: &[u8]) -> serde_json::Result<ControlMessage> {
    // Keep normal externally tagged messages on the direct decode path.
    serde_json::from_slice(json).or_else(|error| {
        let value: serde_json::Value = serde_json::from_slice(json)?;
        if value.get("type").and_then(|v| v.as_str()) != Some("TacticalPing") {
            return Err(error);
        }
        serde_json::from_value(serde_json::json!({ "TacticalPing": value }))
    })
}

pub async fn write_control<W: AsyncWrite + Unpin>(writer: &mut W, msg: &ControlMessage) -> Result<()> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, msg)?;
    let size = frame.len() - 4;
    ensure!(size <= MAX_CONTROL_SIZE, "control message too large");
    frame[..4].copy_from_slice(&(size as u32).to_be_bytes());
    writer.write_all(&frame).await?;
    Ok(())
}

pub async fn read_control<R: AsyncRead + Unpin>(reader: &mut R) -> Result<ControlMessage> {
    let size = reader.read_u32().await? as usize;
    ensure!((1..=MAX_CONTROL_SIZE).contains(&size), "invalid control length");
    let mut json = vec![0; size];
    reader.read_exact(&mut json).await?;
    Ok(decode_control(&json)?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFramePacket {
    pub flags: u8,
    pub width: u16,
    pub height: u16,
    pub seq: u32,
    pub timestamp_us: u64,
    pub payload: Bytes,
}

impl VideoFramePacket {
    pub const KEYFRAME: u8 = 1;
    pub const SPS_PPS: u8 = 2;

    pub fn is_keyframe(&self) -> bool {
        self.flags & Self::KEYFRAME != 0
    }

    /// An oversized access unit has no wire representation and returns empty bytes.
    pub fn encode_to_bytes(&self) -> Bytes {
        if self.payload.len() > MAX_VIDEO_PAYLOAD {
            return Bytes::new();
        }
        let mut out = BytesMut::with_capacity(VIDEO_HEADER_SIZE + self.payload.len());
        out.put_u8(b'V');
        out.put_u8(self.flags);
        out.put_u16(self.width);
        out.put_u16(self.height);
        out.put_u32(self.seq);
        out.put_u64(self.timestamp_us);
        out.put_u32(self.payload.len() as u32);
        out.put_u16(0);
        out.extend_from_slice(&self.payload);
        out.freeze()
    }

    pub fn decode_from_slice(buf: &[u8]) -> Result<Self> {
        ensure!(buf.len() <= VIDEO_HEADER_SIZE + MAX_VIDEO_PAYLOAD, "video frame too large");
        Self::decode_bytes(Bytes::copy_from_slice(buf))
    }

    fn decode_bytes(buf: Bytes) -> Result<Self> {
        ensure!(buf.len() >= VIDEO_HEADER_SIZE, "truncated video header");
        Self::decode_parts(&buf[..VIDEO_HEADER_SIZE], buf.slice(VIDEO_HEADER_SIZE..))
    }

    pub(crate) fn decode_parts(mut buf: &[u8], payload: Bytes) -> Result<Self> {
        ensure!(buf.len() == VIDEO_HEADER_SIZE, "invalid video header");
        ensure!(buf.get_u8() == b'V', "invalid video magic");
        let flags = buf.get_u8();
        let width = buf.get_u16();
        let height = buf.get_u16();
        let seq = buf.get_u32();
        let timestamp_us = buf.get_u64();
        let size = buf.get_u32() as usize;
        ensure!(size <= MAX_VIDEO_PAYLOAD && payload.len() == size, "invalid video payload length");
        Ok(Self { flags, width, height, seq, timestamp_us, payload })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioFramePacket {
    pub channels: u8,
    pub sample_rate_khz: u8,
    pub seq: u32,
    pub samples_per_channel: u16,
    pub payload: Bytes,
}

impl AudioFramePacket {
    /// An oversized datagram is dropped before copying its payload.
    pub fn encode_to_bytes(&self) -> Bytes {
        if self.payload.len() > MAX_AUDIO_DATAGRAM - AUDIO_HEADER_SIZE {
            return Bytes::new();
        }
        let mut out = BytesMut::with_capacity(AUDIO_HEADER_SIZE + self.payload.len());
        out.put_u8(b'A');
        out.put_u8(self.channels);
        out.put_u8(self.sample_rate_khz);
        out.put_u8(0);
        out.put_u32(self.seq);
        out.put_u16(self.samples_per_channel);
        out.put_u16(self.payload.len() as u16);
        out.extend_from_slice(&self.payload);
        out.freeze()
    }

    pub fn decode_from_slice(mut buf: &[u8]) -> Result<Self> {
        ensure!((AUDIO_HEADER_SIZE..=MAX_AUDIO_DATAGRAM).contains(&buf.len()), "invalid audio size");
        ensure!(buf.get_u8() == b'A', "invalid audio magic");
        let channels = buf.get_u8();
        let sample_rate_khz = buf.get_u8();
        ensure!(channels == 2 && sample_rate_khz == 48, "unsupported audio format");
        buf.advance(1);
        let seq = buf.get_u32();
        let samples_per_channel = buf.get_u16();
        let size = buf.get_u16() as usize;
        ensure!(buf.len() == size, "invalid audio payload length");
        Ok(Self {
            channels,
            sample_rate_khz,
            seq,
            samples_per_channel,
            payload: Bytes::copy_from_slice(buf),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ping_is_ignored() {
        let json = br#"{"type":"TacticalPing","peer_id":"p1","nx":0.5,"ny":0.5}"#;
        assert!(matches!(decode_control(json), Ok(ControlMessage::LegacyIgnored { .. })));
    }

    #[test]
    fn legacy_external_ping_is_ignored_without_accepting_unknown_controls() {
        let json = br#"{"TacticalPing":{"target_peer":"p1","nx":0.5,"ny":0.5}}"#;
        assert!(matches!(decode_control(json), Ok(ControlMessage::LegacyIgnored { .. })));
        assert!(decode_control(br#"{"type":"Unknown"}"#).is_err());
    }

    #[test]
    fn legacy_welcome_uses_ticket_metadata() {
        let msg: ControlMessage = serde_json::from_str(r#"{"Welcome":{"peers":[]}}"#).unwrap();
        assert!(matches!(msg, ControlMessage::Welcome { host_name, squad_name, audio_subscriptions: false, .. }
            if host_name.is_empty() && squad_name.is_empty()));
    }

    #[tokio::test]
    async fn audio_pause_control_round_trips_independently_of_video() {
        for paused in [true, false] {
            let mut wire = Vec::new();
            write_control(&mut wire, &ControlMessage::SetAudioPaused { paused }).await.unwrap();
            assert!(matches!(read_control(&mut wire.as_slice()).await,
                Ok(ControlMessage::SetAudioPaused { paused: value }) if value == paused));
        }
        assert!(decode_control(br#"{"SetAudioPaused":{}}"#).is_err());
    }

    #[test]
    fn ticket_round_trip() {
        let host = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let ticket = RoomTicket {
            host: EndpointAddr::new(host),
            room_secret: [42; 16],
            host_name: "방장".into(),
            squad_name: "타르코프 고정팟".into(),
        };
        let code = ticket.encode().unwrap();
        assert!(code.starts_with("HGV1-"));
        assert!(!code.contains(['+', '/', '=']));
        let decoded = RoomTicket::decode(&format!("  {code}\n")).unwrap();
        assert_eq!(decoded.host, ticket.host);
        assert_eq!(decoded.room_secret, ticket.room_secret);
        assert_eq!(decoded.host_name, ticket.host_name);
        assert_eq!(decoded.squad_name, ticket.squad_name);
        assert!(RoomTicket::decode(&code[5..]).is_err());
        assert!(RoomTicket::decode("HGV1-?").is_err());
        assert!(RoomTicket::decode("HGV1-e30").is_err());
    }

    #[test]
    fn video_wire_format() {
        let packet = VideoFramePacket {
            flags: VideoFramePacket::KEYFRAME | VideoFramePacket::SPS_PPS,
            width: 1280,
            height: 720,
            seq: 0x01020304,
            timestamp_us: 987_654_321,
            payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
        };
        let mut bytes = packet.encode_to_bytes().to_vec();
        assert_eq!(&bytes[..10], &[0x56, 3, 5, 0, 2, 208, 1, 2, 3, 4]);
        assert_eq!(&bytes[18..24], &[0, 0, 0, 5, 0, 0]);
        assert_eq!(VideoFramePacket::decode_from_slice(&bytes).unwrap(), packet);
        for n in 0..bytes.len() {
            assert!(VideoFramePacket::decode_from_slice(&bytes[..n]).is_err());
        }
        bytes[0] = b'A';
        assert!(VideoFramePacket::decode_from_slice(&bytes).is_err());
        bytes[0] = b'V';
        bytes[18..22].copy_from_slice(&(MAX_VIDEO_PAYLOAD as u32 + 1).to_be_bytes());
        assert!(VideoFramePacket::decode_from_slice(&bytes).is_err());
        bytes.resize(VIDEO_HEADER_SIZE + MAX_VIDEO_PAYLOAD + 1, 0);
        assert!(VideoFramePacket::decode_from_slice(&bytes).is_err());
    }

    #[test]
    fn audio_wire_format() {
        let packet = AudioFramePacket {
            channels: 2,
            sample_rate_khz: 48,
            seq: 7,
            samples_per_channel: 480,
            payload: Bytes::from(vec![0; 487]),
        };
        let mut bytes = packet.encode_to_bytes().to_vec();
        assert_eq!(&bytes[..12], &[0x41, 2, 48, 0, 0, 0, 0, 7, 1, 224, 1, 231]);
        assert_eq!(AudioFramePacket::decode_from_slice(&bytes).unwrap(), packet);
        for n in 0..bytes.len() {
            assert!(AudioFramePacket::decode_from_slice(&bytes[..n]).is_err());
        }
        bytes[0] = b'V';
        assert!(AudioFramePacket::decode_from_slice(&bytes).is_err());
        bytes[0] = b'A';
        bytes[10..12].copy_from_slice(&1139_u16.to_be_bytes());
        assert!(AudioFramePacket::decode_from_slice(&bytes).is_err());
        bytes.resize(MAX_AUDIO_DATAGRAM + 1, 0);
        assert!(AudioFramePacket::decode_from_slice(&bytes).is_err());
    }

    #[tokio::test]
    async fn control_framing() {
        let msg = ControlMessage::PeerLeft { peer_id: PeerId("팀원".into()) };
        let mut wire = Vec::new();
        write_control(&mut wire, &msg).await.unwrap();
        assert_eq!(&wire[..4], &((wire.len() - 4) as u32).to_be_bytes());
        assert_eq!(&wire[4..], serde_json::to_vec(&msg).unwrap());
        let decoded = read_control(&mut wire.as_slice()).await.unwrap();
        assert!(matches!(decoded, ControlMessage::PeerLeft { peer_id } if peer_id.0 == "팀원"));
        let oversized = (MAX_CONTROL_SIZE as u32 + 1).to_be_bytes();
        assert!(read_control(&mut oversized.as_slice()).await.is_err());
        assert!(write_control(
            &mut Vec::new(),
            &ControlMessage::Reject { reason: "x".repeat(MAX_CONTROL_SIZE) }
        ).await.is_err());
    }
}
