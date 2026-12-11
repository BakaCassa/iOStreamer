use anyhow::{Context, Result};
use iostreamer::protocol::{
    write_frame, HelloPayload, MsgType, Rotation, VideoCodec, DEFAULT_STREAM_PORT,
};
use std::io::BufWriter;
use std::net::TcpStream;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn split_annex_b_aus(bytes: &[u8]) -> Vec<(Vec<u8>, bool)> {
    let mut nal_offsets = Vec::new();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
            let start = if i > 0 && bytes[i - 1] == 0 { i - 1 } else { i };
            nal_offsets.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut aus = Vec::new();
    let mut headers = Vec::new();
    for idx in 0..nal_offsets.len() {
        let (start, hdr_off) = nal_offsets[idx];
        let end = if idx + 1 < nal_offsets.len() {
            nal_offsets[idx + 1].0
        } else {
            bytes.len()
        };
        let slice = &bytes[start..end];
        let nal_type = bytes[hdr_off] & 0x1F;
        match nal_type {
            7 | 8 | 6 | 9 => headers.extend_from_slice(slice),
            5 => {
                let mut au = std::mem::take(&mut headers);
                au.extend_from_slice(slice);
                aus.push((au, true));
            }
            1 => {
                let mut au = std::mem::take(&mut headers);
                au.extend_from_slice(slice);
                aus.push((au, false));
            }
            _ => {}
        }
    }
    aus
}

fn main() -> Result<()> {
    let target = std::env::args()
        .nth(1)
        .unwrap_or_else(|| format!("127.0.0.1:{DEFAULT_STREAM_PORT}"));
    let secs: f32 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10.0);

    println!("Generating {secs}s 1280x720@30fps H.264 test clip via ffmpeg...");
    let out = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=1280x720:rate=30",
            "-t",
            &format!("{secs}"),
            "-c:v",
            "libx264",
            "-profile:v",
            "high",
            "-tune",
            "zerolatency",
            "-slices",
            "1",
            "-x264-params",
            "sliced-threads=0",
            "-g",
            "30",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .context("failed to run ffmpeg")?;
    anyhow::ensure!(
        out.status.success(),
        "ffmpeg error: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let aus = split_annex_b_aus(&out.stdout);
    println!("Parsed {} video access units, connecting to {target}...", aus.len());

    let stream = TcpStream::connect(&target).with_context(|| {
        format!(
            "無法連線至 {target}。請先開啟另一個終端機啟動接收端視窗：\n  \
             cargo run --release -- --tcp-listen\n\
             （或在已開啟的 iOStreamer 視窗上方選單將輸入源切換為「TCP 監聽 (備援 / Demo)」）"
        )
    })?;
    let _ = stream.set_nodelay(true);
    let mut writer = BufWriter::new(stream);

    let hello = HelloPayload {
        video_codec: VideoCodec::H264,
        audio_channels: 2,
        audio_bits: 16,
        video_width: 1280,
        video_height: 720,
        audio_sample_rate: 48_000,
    };
    write_frame(&mut writer, MsgType::Hello, 0, 0, &hello.encode())?;
    std::io::Write::flush(&mut writer)?;

    let start = Instant::now();
    let mut phase_l = 0.0f32;
    let mut phase_r = 0.0f32;

    for (idx, (au, is_kf)) in aus.into_iter().enumerate() {
        let pts_us = (idx as u64) * 33_333;
        let flags = Rotation::Deg0.to_flags(is_kf);
        write_frame(&mut writer, MsgType::VideoAccessUnit, flags, pts_us, &au)?;

        // 1600 stereo samples = 33.33ms @ 48kHz (440Hz L / 554Hz R gentle chime)
        let mut pcm_bytes = Vec::with_capacity(1600 * 4);
        for _ in 0..1600 {
            phase_l += 2.0 * std::f32::consts::PI * 440.0 / 48_000.0;
            phase_r += 2.0 * std::f32::consts::PI * 554.37 / 48_000.0;
            let l = (phase_l.sin() * 3500.0) as i16;
            let r = (phase_r.sin() * 3500.0) as i16;
            pcm_bytes.extend_from_slice(&l.to_le_bytes());
            pcm_bytes.extend_from_slice(&r.to_le_bytes());
        }
        write_frame(&mut writer, MsgType::AudioPcm, 0, pts_us, &pcm_bytes)?;
        std::io::Write::flush(&mut writer)?;

        let target_t = Duration::from_micros(pts_us);
        if let Some(rem) = target_t.checked_sub(start.elapsed()) {
            thread::sleep(rem);
        }
    }

    println!("Demo stream finished.");
    Ok(())
}
