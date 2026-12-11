use iostreamer::audio::AudioPlayer;
use iostreamer::protocol::{
    write_frame, ConfigUpdatePayload, HelloPayload, MsgType, Rotation, VideoCodec,
};
use iostreamer::source::{spawn_source, MediaEvent, SourceType};
use iostreamer::video::mf_decoder::MfVideoDecoder;
use std::io::BufWriter;
use std::net::{TcpListener, TcpStream};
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

#[test]
fn e2e_tcp_stream_decodes_video_and_audio() {
    // Pick an ephemeral free port so parallel test runs never collide
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let addr = format!("127.0.0.1:{port}");

    let (tx, rx) = crossbeam_channel::bounded::<MediaEvent>(64);
    let mut src = spawn_source(
        SourceType::TcpListen {
            bind_addr: addr.clone(),
        },
        tx,
        ConfigUpdatePayload::default(),
    );

    // Generate short H.264 clip with ffmpeg
    let ff = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=640x360:rate=30",
            "-t",
            "0.4",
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
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
            "pipe:1",
        ])
        .output()
        .expect("ffmpeg must run");
    assert!(ff.status.success());
    let aus = split_annex_b_aus(&ff.stdout);
    assert!(aus.len() >= 8);

    // Spawn sender thread
    let sender_addr = addr.clone();
    let sender_handle = thread::spawn(move || {
        let mut stream = None;
        for _ in 0..20 {
            if let Ok(s) = TcpStream::connect(&sender_addr) {
                stream = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let stream = stream.expect("connect to TcpListen");
        let mut writer = BufWriter::new(stream);
        let hello = HelloPayload {
            video_codec: VideoCodec::H264,
            audio_channels: 2,
            audio_bits: 16,
            video_width: 640,
            video_height: 360,
            audio_sample_rate: 48_000,
        };
        write_frame(&mut writer, MsgType::Hello, 0, 0, &hello.encode()).unwrap();

        let pcm_chunk = vec![0u8; 1600 * 4]; // 33.3ms stereo 48kHz PCM
        for (i, (au, is_kf)) in aus.into_iter().enumerate() {
            let pts = (i as u64) * 33_333;
            write_frame(
                &mut writer,
                MsgType::VideoAccessUnit,
                Rotation::Deg0.to_flags(is_kf),
                pts,
                &au,
            )
            .unwrap();
            write_frame(&mut writer, MsgType::AudioPcm, 0, pts, &pcm_chunk).unwrap();
        }
        std::io::Write::flush(&mut writer).unwrap();
        thread::sleep(Duration::from_millis(200));
    });

    let mut decoder = MfVideoDecoder::new(VideoCodec::H264).unwrap();
    let audio_player = AudioPlayer::new().ok();
    let audio_handle = audio_player.as_ref().map(|a| a.handle());
    if let Some(ap) = audio_handle.as_ref() {
        ap.set_muted(true);
    }

    let mut got_hello = false;
    let mut decoded_frames = 0usize;
    let mut audio_packets = 0usize;
    let deadline = Instant::now() + Duration::from_secs(6);

    while Instant::now() < deadline && (decoded_frames < 5 || audio_packets < 5) {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) {
            match ev {
                MediaEvent::StreamInfo(info) => {
                    assert_eq!(info.video_width, 640);
                    assert_eq!(info.video_height, 360);
                    assert_eq!(info.audio_sample_rate, 48_000);
                    got_hello = true;
                }
                MediaEvent::Video(pkt) => {
                    let frames = decoder
                        .decode(&pkt.data, pkt.pts_us, pkt.is_keyframe, pkt.rotation)
                        .unwrap();
                    decoded_frames += frames.len();
                }
                MediaEvent::AudioPcm {
                    samples,
                    sample_rate,
                    channels,
                    ..
                } => {
                    audio_packets += 1;
                    if let Some(ap) = audio_handle.as_ref() {
                        ap.push_pcm_i16(&samples, sample_rate, channels);
                    }
                }
                _ => {}
            }
        }
    }

    sender_handle.join().unwrap();
    src.stop();

    assert!(got_hello, "expected StreamInfo Hello event");
    assert!(
        decoded_frames >= 5,
        "expected >= 5 decoded frames, got {decoded_frames}"
    );
    assert!(
        audio_packets >= 5,
        "expected >= 5 audio PCM packets, got {audio_packets}"
    );
}
