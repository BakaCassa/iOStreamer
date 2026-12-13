use anyhow::{bail, Context, Result};
use std::io::{Read, Write};

pub const MAGIC: [u8; 4] = *b"IOST";
pub const HEADER_SIZE: usize = 20;
pub const MAX_PAYLOAD_SIZE: usize = 16 * 1024 * 1024;
pub const DEFAULT_STREAM_PORT: u16 = 48260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MsgType {
    Hello = 1,
    VideoAccessUnit = 2,
    AudioPcm = 3,
    Ping = 4,
    ConfigUpdate = 5,
    RequestKeyframe = 6,
}

impl TryFrom<u8> for MsgType {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::Hello),
            2 => Ok(Self::VideoAccessUnit),
            3 => Ok(Self::AudioPcm),
            4 => Ok(Self::Ping),
            5 => Ok(Self::ConfigUpdate),
            6 => Ok(Self::RequestKeyframe),
            other => bail!("unknown IOST msg_type: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VideoCodec {
    H264 = 1,
    Hevc = 2,
}

impl TryFrom<u8> for VideoCodec {
    type Error = anyhow::Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            other => bail!("unknown video codec: {other}"),
        }
    }
}

impl VideoCodec {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Rotation {
    #[default]
    Deg0 = 0,
    Deg90 = 1,
    Deg180 = 2,
    Deg270 = 3,
}

impl Rotation {
    pub fn from_flags(flags: u8) -> Self {
        match (flags >> 1) & 0x03 {
            1 => Self::Deg90,
            2 => Self::Deg180,
            3 => Self::Deg270,
            _ => Self::Deg0,
        }
    }

    pub fn to_flags(self, is_keyframe: bool) -> u8 {
        let kf = if is_keyframe { 0x01 } else { 0x00 };
        kf | (((self as u8) & 0x03) << 1)
    }

    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Deg90 | Self::Deg270)
    }

    /// ReplayKit's `RPVideoSampleOrientationKey` uses `.left` for 90° CW and `.right` for 270° CW
    /// (the opposite of standard EXIF). Because `ios/BroadcastUpload/VideoEncoder.swift` maps
    /// `.right -> Deg90` and `.left -> Deg270`, landscape streams arrive inverted by 180° unless
    /// `Deg90` and `Deg270` are swapped here on the receiver.
    pub fn from_replaykit_wire(self) -> Self {
        match self {
            Self::Deg90 => Self::Deg270,
            Self::Deg270 => Self::Deg90,
            other => other,
        }
    }

    pub fn rotate_cw_steps(self, steps: u8) -> Self {
        match ((self as u8) + (steps & 0x03)) & 0x03 {
            1 => Self::Deg90,
            2 => Self::Deg180,
            3 => Self::Deg270,
            _ => Self::Deg0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub msg_type: MsgType,
    pub flags: u8,
    pub pts_us: u64,
    pub payload_len: u32,
}

impl FrameHeader {
    pub fn is_keyframe(&self) -> bool {
        (self.flags & 0x01) != 0
    }

    pub fn rotation(&self) -> Rotation {
        Rotation::from_flags(self.flags)
    }

    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4] = self.msg_type as u8;
        buf[5] = self.flags;
        // [6..8] reserved = 0
        buf[8..16].copy_from_slice(&self.pts_us.to_le_bytes());
        buf[16..20].copy_from_slice(&self.payload_len.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; HEADER_SIZE]) -> Result<Self> {
        if buf[0..4] != MAGIC {
            bail!(
                "invalid IOST magic: {:02x} {:02x} {:02x} {:02x}",
                buf[0],
                buf[1],
                buf[2],
                buf[3]
            );
        }
        let msg_type = MsgType::try_from(buf[4])?;
        let flags = buf[5];
        let pts_us = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        let payload_len = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        if payload_len as usize > MAX_PAYLOAD_SIZE {
            bail!("payload_len {payload_len} exceeds max {MAX_PAYLOAD_SIZE}");
        }
        Ok(Self {
            msg_type,
            flags,
            pts_us,
            payload_len,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloPayload {
    pub video_codec: VideoCodec,
    pub audio_channels: u8,
    pub audio_bits: u8,
    pub video_width: u32,
    pub video_height: u32,
    pub audio_sample_rate: u32,
}

impl HelloPayload {
    pub const SIZE: usize = 16;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0] = self.video_codec as u8;
        buf[1] = self.audio_channels;
        buf[2] = self.audio_bits;
        buf[3] = 0;
        buf[4..8].copy_from_slice(&self.video_width.to_le_bytes());
        buf[8..12].copy_from_slice(&self.video_height.to_le_bytes());
        buf[12..16].copy_from_slice(&self.audio_sample_rate.to_le_bytes());
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE {
            bail!("invalid Hello payload size: {}", bytes.len());
        }
        Ok(Self {
            video_codec: VideoCodec::try_from(bytes[0])?,
            audio_channels: bytes[1],
            audio_bits: bytes[2],
            video_width: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            video_height: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            audio_sample_rate: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigUpdatePayload {
    pub video_codec: VideoCodec,
    pub target_fps: u8,
    pub bitrate_bps: u32,
    pub max_long_edge: u32,
}

impl Default for ConfigUpdatePayload {
    fn default() -> Self {
        Self {
            video_codec: VideoCodec::H264,
            target_fps: 60,
            bitrate_bps: 25_000_000,
            max_long_edge: 0,
        }
    }
}

impl ConfigUpdatePayload {
    pub const SIZE: usize = 16;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0] = self.video_codec as u8;
        buf[1] = self.target_fps;
        // [2..4] reserved
        buf[4..8].copy_from_slice(&self.bitrate_bps.to_le_bytes());
        buf[8..12].copy_from_slice(&self.max_long_edge.to_le_bytes());
        // [12..16] reserved2
        buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::SIZE {
            bail!("invalid ConfigUpdate payload size: {}", bytes.len());
        }
        Ok(Self {
            video_codec: VideoCodec::try_from(bytes[0])?,
            target_fps: bytes[1],
            bitrate_bps: u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
            max_long_edge: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        })
    }
}

pub fn read_frame<R: Read>(reader: &mut R) -> Result<Frame> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    reader
        .read_exact(&mut hdr_buf)
        .context("failed to read IOST frame header")?;
    let header = FrameHeader::decode(&hdr_buf)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty() {
        reader
            .read_exact(&mut payload)
            .context("failed to read IOST frame payload")?;
    }
    Ok(Frame { header, payload })
}

fn read_exact_interruptible<R: Read>(
    reader: &mut R,
    mut buf: &mut [u8],
    stop: &std::sync::atomic::AtomicBool,
) -> std::io::Result<bool> {
    while !buf.is_empty() {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        match reader.read(buf) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "EOF while reading IOST frame",
                ));
            }
            Ok(n) => {
                let (_, rest) = buf.split_at_mut(n);
                buf = rest;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

pub fn read_frame_interruptible<R: Read>(
    reader: &mut R,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Option<Frame>> {
    let mut hdr_buf = [0u8; HEADER_SIZE];
    if !read_exact_interruptible(reader, &mut hdr_buf, stop)
        .context("failed to read IOST frame header")?
    {
        return Ok(None);
    }
    let header = FrameHeader::decode(&hdr_buf)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    if !payload.is_empty()
        && !read_exact_interruptible(reader, &mut payload, stop)
            .context("failed to read IOST frame payload")?
    {
        return Ok(None);
    }
    Ok(Some(Frame { header, payload }))
}

pub fn write_frame<W: Write>(
    writer: &mut W,
    msg_type: MsgType,
    flags: u8,
    pts_us: u64,
    payload: &[u8],
) -> Result<()> {
    if payload.len() > MAX_PAYLOAD_SIZE {
        bail!("payload exceeds MAX_PAYLOAD_SIZE");
    }
    let header = FrameHeader {
        msg_type,
        flags,
        pts_us,
        payload_len: payload.len() as u32,
    };
    writer.write_all(&header.encode())?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    Ok(())
}

/// Convert raw little-endian interleaved i16 PCM bytes into `Vec<i16>`.
pub fn pcm_le_bytes_to_i16(bytes: &[u8]) -> Vec<i16> {
    let count = bytes.len() / 2;
    let mut out = Vec::with_capacity(count);
    for chunk in bytes.chunks_exact(2) {
        out.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip_all_messages() {
        let mut wire = Vec::new();
        let hello = HelloPayload {
            video_codec: VideoCodec::Hevc,
            audio_channels: 2,
            audio_bits: 16,
            video_width: 1170,
            video_height: 2532,
            audio_sample_rate: 48_000,
        };
        write_frame(&mut wire, MsgType::Hello, 0, 0, &hello.encode()).unwrap();

        let video_flags = Rotation::Deg90.to_flags(true);
        write_frame(
            &mut wire,
            MsgType::VideoAccessUnit,
            video_flags,
            123_456,
            &[0, 0, 0, 1, 0x65, 0x88],
        )
        .unwrap();

        let pcm = [100i16, -200, 300, -400];
        let mut pcm_bytes = Vec::new();
        for s in pcm {
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        write_frame(&mut wire, MsgType::AudioPcm, 0, 125_000, &pcm_bytes).unwrap();

        let cfg = ConfigUpdatePayload {
            video_codec: VideoCodec::H264,
            target_fps: 60,
            bitrate_bps: 30_000_000,
            max_long_edge: 1920,
        };
        write_frame(&mut wire, MsgType::ConfigUpdate, 0, 0, &cfg.encode()).unwrap();
        write_frame(&mut wire, MsgType::RequestKeyframe, 0, 0, &[]).unwrap();

        let mut cursor = Cursor::new(wire);
        let f1 = read_frame(&mut cursor).unwrap();
        assert_eq!(f1.header.msg_type, MsgType::Hello);
        assert_eq!(HelloPayload::decode(&f1.payload).unwrap(), hello);

        let f2 = read_frame(&mut cursor).unwrap();
        assert_eq!(f2.header.msg_type, MsgType::VideoAccessUnit);
        assert!(f2.header.is_keyframe());
        assert_eq!(f2.header.rotation(), Rotation::Deg90);
        assert_eq!(f2.header.pts_us, 123_456);

        let f3 = read_frame(&mut cursor).unwrap();
        assert_eq!(f3.header.msg_type, MsgType::AudioPcm);
        assert_eq!(pcm_le_bytes_to_i16(&f3.payload), pcm);

        let f4 = read_frame(&mut cursor).unwrap();
        assert_eq!(f4.header.msg_type, MsgType::ConfigUpdate);
        assert_eq!(ConfigUpdatePayload::decode(&f4.payload).unwrap(), cfg);

        let f5 = read_frame(&mut cursor).unwrap();
        assert_eq!(f5.header.msg_type, MsgType::RequestKeyframe);
        assert!(f5.payload.is_empty());
    }

    #[test]
    fn rejects_bad_magic_and_oversized_payload() {
        let mut bad_magic = [0u8; HEADER_SIZE];
        bad_magic[0..4].copy_from_slice(b"NOPE");
        assert!(FrameHeader::decode(&bad_magic).is_err());

        let mut oversized = [0u8; HEADER_SIZE];
        oversized[0..4].copy_from_slice(&MAGIC);
        oversized[4] = MsgType::VideoAccessUnit as u8;
        let len = (MAX_PAYLOAD_SIZE as u32) + 1;
        oversized[16..20].copy_from_slice(&len.to_le_bytes());
        assert!(FrameHeader::decode(&oversized).is_err());
    }

    #[test]
    fn replaykit_rotation_mapping_and_cw_steps() {
        assert_eq!(Rotation::Deg0.from_replaykit_wire(), Rotation::Deg0);
        assert_eq!(Rotation::Deg180.from_replaykit_wire(), Rotation::Deg180);
        assert_eq!(Rotation::Deg90.from_replaykit_wire(), Rotation::Deg270);
        assert_eq!(Rotation::Deg270.from_replaykit_wire(), Rotation::Deg90);

        assert_eq!(Rotation::Deg0.rotate_cw_steps(1), Rotation::Deg90);
        assert_eq!(Rotation::Deg90.rotate_cw_steps(1), Rotation::Deg180);
        assert_eq!(Rotation::Deg270.rotate_cw_steps(2), Rotation::Deg90);
        assert_eq!(Rotation::Deg180.rotate_cw_steps(4), Rotation::Deg180);
    }
}
