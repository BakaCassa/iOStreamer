pub mod capture;
pub mod tcp;
pub mod usbmux;

use crate::protocol::{
    pcm_le_bytes_to_i16, read_frame_interruptible, write_frame, ConfigUpdatePayload, HelloPayload,
    MsgType, Rotation, VideoCodec,
};
use crossbeam_channel::{Receiver, Sender, SendTimeoutError, TrySendError};
use parking_lot::Mutex;
use std::io::{BufReader, BufWriter};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosDevice {
    pub device_id: u32,
    pub serial: String,
    pub product_id: u16,
}

impl IosDevice {
    pub fn friendly_label(&self) -> String {
        let short = if self.serial.len() > 8 {
            &self.serial[..8]
        } else {
            &self.serial
        };
        format!("iOS USB #{} ({}…)", self.device_id, short)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceType {
    UsbmuxAuto { port: u16 },
    UsbmuxDevice { device_id: u32, serial: String, port: u16 },
    TcpListen { bind_addr: String },
    TcpConnect { addr: String },
    CaptureCard { video_name: String, audio_name: String },
}

impl SourceType {
    pub fn label(&self) -> String {
        match self {
            Self::UsbmuxAuto { .. } => "USB 自動連線 (usbmuxd)".to_string(),
            Self::UsbmuxDevice { device_id, serial, .. } => {
                let short = &serial[..serial.len().min(8)];
                format!("USB 裝置 #{device_id} ({short}…)")
            }
            Self::TcpListen { bind_addr } => format!("TCP 監聽 ({bind_addr})"),
            Self::TcpConnect { addr } => format!("TCP 直連 ({addr})"),
            Self::CaptureCard { .. } => "擷取卡 (UVC/UAC 預留)".to_string(),
        }
    }
}

#[derive(Debug)]
pub struct VideoPacket {
    pub codec: VideoCodec,
    pub data: Vec<u8>,
    pub pts_us: u64,
    pub is_keyframe: bool,
    pub rotation: Rotation,
}

#[derive(Debug)]
pub enum MediaEvent {
    StreamInfo(HelloPayload),
    Video(VideoPacket),
    AudioPcm {
        samples: Vec<i16>,
        sample_rate: u32,
        channels: u16,
        pts_us: u64,
    },
    Connected(String),
    Status(String),
    Diagnostics(String),
    Disconnected(String),
}

#[derive(Debug, Clone)]
pub enum ControlCommand {
    UpdateConfig(ConfigUpdatePayload),
    RequestKeyframe,
}

pub struct SourceHandle {
    stop_flag: Arc<AtomicBool>,
    active_stream: Arc<Mutex<Option<TcpStream>>>,
    cmd_tx: Sender<ControlCommand>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl SourceHandle {
    pub fn send_command(&self, cmd: ControlCommand) {
        let _ = self.cmd_tx.try_send(cmd);
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(stream) = self.active_stream.lock().take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) fn send_event_or_stop(
    tx: &Sender<MediaEvent>,
    stop: &AtomicBool,
    mut ev: MediaEvent,
) -> bool {
    while !stop.load(Ordering::Relaxed) {
        match tx.send_timeout(ev, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(returned)) => ev = returned,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
    false
}

pub fn spawn_source(
    source: SourceType,
    event_tx: Sender<MediaEvent>,
    initial_config: ConfigUpdatePayload,
) -> SourceHandle {
    let stop_flag = Arc::new(AtomicBool::new(false));
    let active_stream = Arc::new(Mutex::new(None));
    let (cmd_tx, cmd_rx) = crossbeam_channel::bounded::<ControlCommand>(16);

    let stop_clone = Arc::clone(&stop_flag);
    let active_clone = Arc::clone(&active_stream);
    let join_handle = thread::Builder::new()
        .name("iost-source".to_string())
        .spawn(move || match source {
            SourceType::UsbmuxAuto { port } => {
                usbmux::run_usbmux_loop(
                    None,
                    port,
                    stop_clone,
                    active_clone,
                    event_tx,
                    cmd_rx,
                    initial_config,
                );
            }
            SourceType::UsbmuxDevice { device_id, port, .. } => {
                usbmux::run_usbmux_loop(
                    Some(device_id),
                    port,
                    stop_clone,
                    active_clone,
                    event_tx,
                    cmd_rx,
                    initial_config,
                );
            }
            SourceType::TcpListen { bind_addr } => {
                tcp::run_tcp_listen(
                    &bind_addr,
                    stop_clone,
                    active_clone,
                    event_tx,
                    cmd_rx,
                    initial_config,
                );
            }
            SourceType::TcpConnect { addr } => {
                tcp::run_tcp_connect(
                    &addr,
                    stop_clone,
                    active_clone,
                    event_tx,
                    cmd_rx,
                    initial_config,
                );
            }
            SourceType::CaptureCard {
                video_name,
                audio_name,
            } => {
                capture::run_capture_stub(
                    &video_name,
                    &audio_name,
                    stop_clone,
                    event_tx,
                    cmd_rx,
                );
            }
        })
        .expect("failed to spawn source thread");

    SourceHandle {
        stop_flag,
        active_stream,
        cmd_tx,
        join_handle: Some(join_handle),
    }
}

/// Shared IOST TCP stream pump once a connection (via usbmuxd or TCP) is established.
pub(crate) fn pump_stream(
    stream: TcpStream,
    peer_label: &str,
    stop: &Arc<AtomicBool>,
    active_stream: &Arc<Mutex<Option<TcpStream>>>,
    event_tx: &Sender<MediaEvent>,
    cmd_rx: &Receiver<ControlCommand>,
    initial_config: ConfigUpdatePayload,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));

    let write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            send_event_or_stop(
                event_tx,
                stop,
                MediaEvent::Disconnected(format!("{peer_label} socket clone failed: {e}")),
            );
            return;
        }
    };

    *active_stream.lock() = stream.try_clone().ok();

    if !send_event_or_stop(event_tx, stop, MediaEvent::Connected(peer_label.to_string())) {
        *active_stream.lock() = None;
        return;
    }
    info!(peer = peer_label, "IOST stream connected");

    // Send initial encoder preferences right away
    let mut writer = BufWriter::new(write_stream);
    if let Err(e) = write_frame(
        &mut writer,
        MsgType::ConfigUpdate,
        0,
        0,
        &initial_config.encode(),
    ) {
        debug!("initial ConfigUpdate write failed: {e}");
    } else {
        let _ = std::io::Write::flush(&mut writer);
    }

    // Spawn writer thread for ConfigUpdate & RequestKeyframe commands
    let writer_stop = Arc::new(AtomicBool::new(false));
    let writer_stop_clone = Arc::clone(&writer_stop);
    let global_stop = Arc::clone(stop);
    let cmd_rx_clone = cmd_rx.clone();
    let writer_thread = thread::Builder::new()
        .name("iost-ctrl-tx".to_string())
        .spawn(move || {
            while !global_stop.load(Ordering::Relaxed)
                && !writer_stop_clone.load(Ordering::Relaxed)
            {
                match cmd_rx_clone.recv_timeout(Duration::from_millis(100)) {
                    Ok(ControlCommand::UpdateConfig(cfg)) => {
                        if write_frame(&mut writer, MsgType::ConfigUpdate, 0, 0, &cfg.encode())
                            .is_err()
                            || std::io::Write::flush(&mut writer).is_err()
                        {
                            break;
                        }
                    }
                    Ok(ControlCommand::RequestKeyframe) => {
                        if write_frame(&mut writer, MsgType::RequestKeyframe, 0, 0, &[]).is_err()
                            || std::io::Write::flush(&mut writer).is_err()
                        {
                            break;
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .ok();

    let mut reader = BufReader::with_capacity(256 * 1024, stream);
    let mut active_codec = initial_config.video_codec;
    let mut audio_rate: u32 = 48_000;
    let mut audio_channels: u16 = 2;

    while !stop.load(Ordering::Relaxed) {
        match read_frame_interruptible(&mut reader, stop) {
            Ok(None) => break,
            Ok(Some(frame)) => match frame.header.msg_type {
                MsgType::Hello => match HelloPayload::decode(&frame.payload) {
                    Ok(hello) => {
                        active_codec = hello.video_codec;
                        audio_rate = hello.audio_sample_rate.max(8_000);
                        audio_channels = (hello.audio_channels as u16).max(1);
                        if !send_event_or_stop(event_tx, stop, MediaEvent::StreamInfo(hello)) {
                            break;
                        }
                    }
                    Err(e) => warn!("bad Hello payload: {e}"),
                },
                MsgType::VideoAccessUnit => {
                    let pkt = VideoPacket {
                        codec: active_codec,
                        data: frame.payload,
                        pts_us: frame.header.pts_us,
                        is_keyframe: frame.header.is_keyframe(),
                        rotation: frame.header.rotation(),
                    };
                    match event_tx.try_send(MediaEvent::Video(pkt)) {
                        Ok(()) => {}
                        Err(TrySendError::Full(MediaEvent::Video(pkt))) => {
                            if pkt.is_keyframe {
                                if !send_event_or_stop(event_tx, stop, MediaEvent::Video(pkt)) {
                                    break;
                                }
                            } else {
                                debug!("dropped non-IDR video frame due to backpressure");
                            }
                        }
                        Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
                MsgType::AudioPcm => {
                    let samples = pcm_le_bytes_to_i16(&frame.payload);
                    if !samples.is_empty() {
                        if let Err(TrySendError::Disconnected(_)) =
                            event_tx.try_send(MediaEvent::AudioPcm {
                                samples,
                                sample_rate: audio_rate,
                                channels: audio_channels,
                                pts_us: frame.header.pts_us,
                            })
                        {
                            break;
                        }
                    }
                }
                MsgType::Ping => {
                    if !frame.payload.is_empty() {
                        let text = String::from_utf8_lossy(&frame.payload).into_owned();
                        let _ = event_tx.try_send(MediaEvent::Diagnostics(text));
                    }
                }
                MsgType::ConfigUpdate | MsgType::RequestKeyframe => {}
            },
            Err(err) => {
                if !stop.load(Ordering::Relaxed) {
                    send_event_or_stop(
                        event_tx,
                        stop,
                        MediaEvent::Disconnected(format!("{peer_label} 串流中斷: {err}")),
                    );
                }
                break;
            }
        }
    }

    *active_stream.lock() = None;
    writer_stop.store(true, Ordering::SeqCst);
    if let Some(wt) = writer_thread {
        let _ = wt.join();
    }
}
