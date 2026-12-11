use crate::audio::{AudioHandle, AudioPlayer};
use crate::hid::ble_hogp::WindowsBleHid;
use crate::hid::keymap::{winit_keycode_to_hid, MappedKey};
use crate::hid::report_map::CONSUMER_HOME;
use crate::hid::HidBackend;
use crate::protocol::{ConfigUpdatePayload, HelloPayload, VideoCodec, DEFAULT_STREAM_PORT};
use crate::render::video_renderer::{save_nv12_screenshot, VideoRenderer};
use crate::source::{
    spawn_source, usbmux, ControlCommand, IosDevice, MediaEvent, SourceHandle, SourceType,
};
use crate::video::mf_decoder::MfVideoDecoder;
use crate::video::Nv12Frame;
use crossbeam_channel::Receiver;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Window, WindowId};

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub initial_source: SourceType,
    pub auto_start_ble: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            initial_source: SourceType::UsbmuxAuto {
                port: DEFAULT_STREAM_PORT,
            },
            auto_start_ble: false,
        }
    }
}

#[derive(Default)]
struct SharedTelemetry {
    status_text: String,
    connected_peer: Option<String>,
    stream_info: Option<HelloPayload>,
    video_width: u32,
    video_height: u32,
    fps: f32,
    mbps: f32,
    audio_buffered_ms: u32,
    audio_underruns: u64,
    audio_device: String,
}

struct PipelineState {
    latest_frame: Arc<Mutex<Option<Nv12Frame>>>,
    frame_seq: Arc<AtomicU64>,
    telemetry: Arc<Mutex<SharedTelemetry>>,
    source_handle: Option<SourceHandle>,
    worker_stop: Arc<AtomicBool>,
    worker_join: Option<thread::JoinHandle<()>>,
}

impl PipelineState {
    fn start(
        source_type: SourceType,
        config: ConfigUpdatePayload,
        audio: Option<AudioHandle>,
    ) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::bounded::<MediaEvent>(64);
        let source_handle = spawn_source(source_type, event_tx, config);
        let latest_frame = Arc::new(Mutex::new(None));
        let frame_seq = Arc::new(AtomicU64::new(0));
        let telemetry = Arc::new(Mutex::new(SharedTelemetry {
            status_text: "初始化串流管線…".to_string(),
            ..Default::default()
        }));
        let worker_stop = Arc::new(AtomicBool::new(false));

        let lf = Arc::clone(&latest_frame);
        let fs = Arc::clone(&frame_seq);
        let tel = Arc::clone(&telemetry);
        let aud = audio.clone();
        let ws = Arc::clone(&worker_stop);

        let worker_join = thread::Builder::new()
            .name("iost-decode-audio".to_string())
            .spawn(move || {
                run_decode_and_audio_worker(event_rx, lf, fs, tel, aud, ws);
            })
            .expect("failed to spawn decode/audio worker");

        Self {
            latest_frame,
            frame_seq,
            telemetry,
            source_handle: Some(source_handle),
            worker_stop,
            worker_join: Some(worker_join),
        }
    }

    fn send_command(&self, cmd: ControlCommand) {
        if let Some(h) = &self.source_handle {
            h.send_command(cmd);
        }
    }

    fn stop(&mut self) {
        self.worker_stop.store(true, Ordering::SeqCst);
        if let Some(mut h) = self.source_handle.take() {
            h.stop();
        }
        if let Some(j) = self.worker_join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for PipelineState {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_decode_and_audio_worker(
    event_rx: Receiver<MediaEvent>,
    latest_frame: Arc<Mutex<Option<Nv12Frame>>>,
    frame_seq: Arc<AtomicU64>,
    telemetry: Arc<Mutex<SharedTelemetry>>,
    audio: Option<AudioHandle>,
    stop: Arc<AtomicBool>,
) {
    let mut decoder: Option<MfVideoDecoder> = None;
    let mut decoded_frames_in_window: u32 = 0;
    let mut bytes_in_window: u64 = 0;
    let mut stat_window_start = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let ev = match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => ev,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                let mut t = telemetry.lock();
                if let Some(ap) = audio.as_ref() {
                    let st = ap.stats();
                    t.audio_buffered_ms = st.buffered_ms;
                    t.audio_underruns = st.underruns;
                    t.audio_device = st.device_name;
                }
                continue;
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        match ev {
            MediaEvent::Connected(peer) => {
                let mut t = telemetry.lock();
                t.connected_peer = Some(peer.clone());
                t.status_text = format!("已連線：{peer}");
                if let Some(d) = decoder.as_mut() {
                    let _ = d.reset();
                }
            }
            MediaEvent::Status(msg) => {
                let mut t = telemetry.lock();
                t.status_text = msg;
            }
            MediaEvent::Disconnected(msg) => {
                let mut t = telemetry.lock();
                t.connected_peer = None;
                t.status_text = msg;
                t.fps = 0.0;
                t.mbps = 0.0;
                decoder = None;
            }
            MediaEvent::StreamInfo(info) => {
                info!(?info, "received stream info");
                let mut t = telemetry.lock();
                t.stream_info = Some(info);
                t.video_width = info.video_width;
                t.video_height = info.video_height;
            }
            MediaEvent::AudioPcm {
                samples,
                sample_rate,
                channels,
                pts_us: _,
            } => {
                bytes_in_window += (samples.len() * 2) as u64;
                if let Some(ap) = audio.as_ref() {
                    ap.push_pcm_i16(&samples, sample_rate, channels);
                    let st = ap.stats();
                    let mut t = telemetry.lock();
                    t.audio_buffered_ms = st.buffered_ms;
                    t.audio_underruns = st.underruns;
                    t.audio_device = st.device_name;
                }
            }
            MediaEvent::Video(pkt) => {
                bytes_in_window += pkt.data.len() as u64;
                let need_new = decoder
                    .as_ref()
                    .map(|d| d.codec() != pkt.codec)
                    .unwrap_or(true);
                if need_new {
                    match MfVideoDecoder::new(pkt.codec) {
                        Ok(d) => decoder = Some(d),
                        Err(e) => {
                            error!("decoder init error: {e:#}");
                            telemetry.lock().status_text = format!("解碼器初始化失敗：{e}");
                            continue;
                        }
                    }
                }

                if let Some(dec) = decoder.as_mut() {
                    match dec.decode(&pkt.data, pkt.pts_us, pkt.is_keyframe, pkt.rotation) {
                        Ok(frames) => {
                            if let Some(last) = frames.into_iter().last() {
                                decoded_frames_in_window += 1;
                                {
                                    let mut t = telemetry.lock();
                                    if last.rotation.swaps_axes() {
                                        t.video_width = last.height;
                                        t.video_height = last.width;
                                    } else {
                                        t.video_width = last.width;
                                        t.video_height = last.height;
                                    }
                                }
                                *latest_frame.lock() = Some(last);
                                frame_seq.fetch_add(1, Ordering::Release);
                            }
                        }
                        Err(e) => {
                            warn!("video decode error: {e:#}");
                            let _ = dec.reset();
                        }
                    }
                }
            }
        }

        let elapsed = stat_window_start.elapsed().as_secs_f32();
        if elapsed >= 1.0 {
            let mut t = telemetry.lock();
            t.fps = decoded_frames_in_window as f32 / elapsed;
            t.mbps = (bytes_in_window as f32 * 8.0) / (elapsed * 1_000_000.0);
            decoded_frames_in_window = 0;
            bytes_in_window = 0;
            stat_window_start = Instant::now();
        }
    }
}

struct GpuState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    video_renderer: VideoRenderer,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
}

impl GpuState {
    fn new(window: Arc<Window>) -> Self {
        let size = window.inner_size();
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12 | wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let surface = instance
            .create_surface(window.clone())
            .expect("create wgpu surface");

        let adapter = pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .expect("find compatible GPU adapter");

        let (device, queue) = pollster_block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("iostreamer_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .expect("request wgpu device");

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .unwrap_or(caps.formats[0]);

        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let video_renderer = VideoRenderer::new(&device, &queue, format);

        let egui_ctx = egui::Context::default();
        configure_cjk_fonts(&egui_ctx);
        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);

        Self {
            surface,
            device,
            queue,
            config,
            video_renderer,
            egui_ctx,
            egui_state,
            egui_renderer,
        }
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }
}

fn configure_cjk_fonts(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\msjh.ttc",
        r"C:\Windows\Fonts\msjhbd.ttc",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\mingliu.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk_ui".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk_ui".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk_ui".to_owned());
            ctx.set_fonts(fonts);
            info!(font = path, "loaded Traditional Chinese UI font");
            return;
        }
    }
}

fn pollster_block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
    unsafe fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn wake(_: *const ()) {}
    unsafe fn wake_by_ref(_: *const ()) {}
    unsafe fn drop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake_by_ref, drop);

    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

pub struct IoStreamerApp {
    _launch_opts: LaunchOptions,
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    pipeline: Option<PipelineState>,
    _audio_player: Option<AudioPlayer>,
    audio_handle: Option<AudioHandle>,
    hid: Arc<WindowsBleHid>,
    usb_devices: Arc<Mutex<Vec<IosDevice>>>,
    usb_poll_stop: Arc<AtomicBool>,

    active_source: SourceType,
    stream_cfg: ConfigUpdatePayload,
    tcp_addr_input: String,
    last_uploaded_seq: u64,
    fullscreen: bool,
    top_bar_height_px: f32,
    toast_msg: Option<(String, Instant)>,

    // Input capture -> BLE HID state
    captured: bool,
    mouse_sensitivity: f32,
    story_space_click: bool,
    mouse_buttons: u8,
    mouse_accum_x: f32,
    mouse_accum_y: f32,
    hid_modifiers: u8,
    pressed_hid_keys: BTreeSet<u8>,
}

impl IoStreamerApp {
    pub fn new(launch_opts: LaunchOptions) -> Self {
        let audio_player = match AudioPlayer::new() {
            Ok(a) => Some(a),
            Err(e) => {
                warn!("WASAPI audio init failed: {e:#}");
                None
            }
        };
        let audio_handle = audio_player.as_ref().map(|p| p.handle());

        let hid = Arc::new(WindowsBleHid::new().expect("WindowsBleHid init"));
        if launch_opts.auto_start_ble {
            if let Err(e) = hid.start() {
                warn!("auto-start BLE HID failed: {e:#}");
            }
        }

        let usb_devices = Arc::new(Mutex::new(Vec::new()));
        let usb_poll_stop = Arc::new(AtomicBool::new(false));
        let devs_clone = Arc::clone(&usb_devices);
        let stop_clone = Arc::clone(&usb_poll_stop);
        thread::Builder::new()
            .name("iost-usb-poll".to_string())
            .spawn(move || {
                while !stop_clone.load(Ordering::Relaxed) {
                    if let Ok(list) = usbmux::list_usb_devices() {
                        *devs_clone.lock() = list;
                    }
                    thread::sleep(Duration::from_millis(1200));
                }
            })
            .ok();

        let active_source = launch_opts.initial_source.clone();
        let stream_cfg = ConfigUpdatePayload::default();
        let pipeline = Some(PipelineState::start(
            active_source.clone(),
            stream_cfg,
            audio_handle.clone(),
        ));

        Self {
            _launch_opts: launch_opts,
            window: None,
            gpu: None,
            pipeline,
            _audio_player: audio_player,
            audio_handle,
            hid,
            usb_devices,
            usb_poll_stop,
            active_source,
            stream_cfg,
            tcp_addr_input: format!("0.0.0.0:{DEFAULT_STREAM_PORT}"),
            last_uploaded_seq: 0,
            fullscreen: false,
            top_bar_height_px: 64.0,
            toast_msg: None,
            captured: false,
            mouse_sensitivity: 1.0,
            story_space_click: true,
            mouse_buttons: 0,
            mouse_accum_x: 0.0,
            mouse_accum_y: 0.0,
            hid_modifiers: 0,
            pressed_hid_keys: BTreeSet::new(),
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast_msg = Some((msg.into(), Instant::now()));
    }

    fn switch_source(&mut self, new_source: SourceType) {
        if new_source == self.active_source {
            return;
        }
        self.active_source = new_source.clone();
        if let Some(mut old) = self.pipeline.take() {
            old.stop();
        }
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.video_renderer.clear_frame();
        }
        self.last_uploaded_seq = 0;
        self.pipeline = Some(PipelineState::start(
            new_source,
            self.stream_cfg,
            self.audio_handle.clone(),
        ));
    }

    fn push_config_update(&self) {
        if let Some(p) = &self.pipeline {
            p.send_command(ControlCommand::UpdateConfig(self.stream_cfg));
        }
    }

    fn enter_capture(&mut self) {
        if self.captured {
            return;
        }
        let Some(win) = self.window.as_ref() else {
            return;
        };
        let grab_ok = win
            .set_cursor_grab(CursorGrabMode::Locked)
            .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined))
            .is_ok();
        if grab_ok {
            win.set_cursor_visible(false);
            self.captured = true;
            self.mouse_accum_x = 0.0;
            self.mouse_accum_y = 0.0;
        } else {
            self.set_toast("無法鎖定滑鼠游標");
        }
    }

    fn exit_capture(&mut self) {
        if !self.captured {
            return;
        }
        self.captured = false;
        self.mouse_buttons = 0;
        self.hid_modifiers = 0;
        self.pressed_hid_keys.clear();
        self.hid.release_all();
        if let Some(win) = self.window.as_ref() {
            let _ = win.set_cursor_grab(CursorGrabMode::None);
            win.set_cursor_visible(true);
        }
    }

    fn toggle_fullscreen(&mut self) {
        let Some(win) = self.window.as_ref() else {
            return;
        };
        self.fullscreen = !self.fullscreen;
        if self.fullscreen {
            win.set_fullscreen(Some(Fullscreen::Borderless(None)));
        } else {
            win.set_fullscreen(None);
        }
    }

    fn take_screenshot(&mut self) {
        let Some(p) = &self.pipeline else {
            return;
        };
        let frame_opt = p.latest_frame.lock().clone();
        let Some(frame) = frame_opt else {
            self.set_toast("目前沒有可擷取的畫面");
            return;
        };
        match save_nv12_screenshot(&frame, &PathBuf::from("screenshots")) {
            Ok(path) => self.set_toast(format!("已儲存截圖：{}", path.display())),
            Err(e) => self.set_toast(format!("截圖失敗：{e}")),
        }
    }

    fn sync_keyboard_report(&self) {
        let keys: Vec<u8> = self.pressed_hid_keys.iter().copied().take(6).collect();
        let _ = self.hid.send_keyboard(self.hid_modifiers, &keys);
    }

    fn render_frame(&mut self) {
        let Some(win) = self.window.clone() else {
            return;
        };
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        // Upload newest decoded NV12 frame if available
        if let Some(p) = &self.pipeline {
            let seq = p.frame_seq.load(Ordering::Acquire);
            if seq != self.last_uploaded_seq {
                if let Some(frame) = p.latest_frame.lock().as_ref() {
                    gpu.video_renderer
                        .upload_frame(&gpu.device, &gpu.queue, frame);
                }
                self.last_uploaded_seq = seq;
            }
        }

        let output = match gpu.surface.get_current_texture() {
            Ok(o) => o,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                let s = win.inner_size();
                gpu.resize(s.width, s.height);
                return;
            }
            Err(e) => {
                warn!("surface get_current_texture: {e}");
                return;
            }
        };
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());

        // Snapshot telemetry and USB devices for UI
        let tel_snapshot = self.pipeline.as_ref().map(|p| {
            let t = p.telemetry.lock();
            (
                t.status_text.clone(),
                t.connected_peer.is_some(),
                t.video_width,
                t.video_height,
                t.fps,
                t.mbps,
                t.audio_buffered_ms,
                t.audio_underruns,
            )
        });
        let usb_list = self.usb_devices.lock().clone();
        let hid_status = self.hid.status();

        let mut want_switch_source: Option<SourceType> = None;
        let mut want_cfg_update = false;
        let mut want_keyframe = false;
        let mut want_toggle_ble = false;
        let mut want_home_btn = false;
        let mut want_toggle_fs = false;
        let mut want_screenshot = false;
        let mut want_capture = false;

        let raw_input = gpu.egui_state.take_egui_input(&win);
        let scale_factor = win.scale_factor() as f32;
        let mut top_bar_logical_h = 0.0f32;
        let has_video = gpu.video_renderer.has_frame();

        let full_output = gpu.egui_ctx.run(raw_input, |ctx| {
            let show_hud = !self.fullscreen;
            if show_hud {
                let panel_resp = egui::TopBottomPanel::top("top_hud").show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("iOStreamer");
                        ui.separator();

                        // Source dropdown
                        let current_label = self.active_source.label();
                        egui::ComboBox::from_id_salt("source_combo")
                            .selected_text(current_label)
                            .show_ui(ui, |ui| {
                                let auto_src = SourceType::UsbmuxAuto {
                                    port: DEFAULT_STREAM_PORT,
                                };
                                if ui
                                    .selectable_label(
                                        self.active_source == auto_src,
                                        "USB 自動連線 (usbmuxd)",
                                    )
                                    .clicked()
                                {
                                    want_switch_source = Some(auto_src);
                                }
                                for dev in &usb_list {
                                    let s = SourceType::UsbmuxDevice {
                                        device_id: dev.device_id,
                                        serial: dev.serial.clone(),
                                        port: DEFAULT_STREAM_PORT,
                                    };
                                    if ui
                                        .selectable_label(
                                            self.active_source == s,
                                            dev.friendly_label(),
                                        )
                                        .clicked()
                                    {
                                        want_switch_source = Some(s);
                                    }
                                }
                                let tcp_src = SourceType::TcpListen {
                                    bind_addr: self.tcp_addr_input.clone(),
                                };
                                if ui
                                    .selectable_label(
                                        matches!(self.active_source, SourceType::TcpListen { .. }),
                                        "TCP 監聽 (備援 / Demo)",
                                    )
                                    .clicked()
                                {
                                    want_switch_source = Some(tcp_src);
                                }
                                let cap_src = SourceType::CaptureCard {
                                    video_name: String::new(),
                                    audio_name: String::new(),
                                };
                                if ui
                                    .selectable_label(
                                        matches!(self.active_source, SourceType::CaptureCard { .. }),
                                        "擷取卡 (UVC/UAC 預留)",
                                    )
                                    .clicked()
                                {
                                    want_switch_source = Some(cap_src);
                                }
                            });

                        // Telemetry pill
                        if let Some((_, connected, w, h, fps, mbps, aud_ms, _)) = &tel_snapshot {
                            let badge = if *connected {
                                format!("● {w}x{h} | {fps:.0}fps | {mbps:.1}Mbps | 音訊 {aud_ms}ms")
                            } else {
                                "○ 等待連線".to_string()
                            };
                            ui.label(badge);
                        }

                        ui.separator();

                        // Stream quality controls
                        egui::ComboBox::from_id_salt("codec_combo")
                            .width(68.0)
                            .selected_text(self.stream_cfg.video_codec.display_name())
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_value(
                                        &mut self.stream_cfg.video_codec,
                                        VideoCodec::H264,
                                        "H.264",
                                    )
                                    .clicked()
                                {
                                    want_cfg_update = true;
                                }
                                if ui
                                    .selectable_value(
                                        &mut self.stream_cfg.video_codec,
                                        VideoCodec::Hevc,
                                        "HEVC",
                                    )
                                    .clicked()
                                {
                                    want_cfg_update = true;
                                }
                            });

                        let br_mbps = self.stream_cfg.bitrate_bps / 1_000_000;
                        egui::ComboBox::from_id_salt("bitrate_combo")
                            .width(78.0)
                            .selected_text(format!("{br_mbps} Mbps"))
                            .show_ui(ui, |ui| {
                                for mb in [10u32, 20, 25, 35, 45] {
                                    if ui
                                        .selectable_value(
                                            &mut self.stream_cfg.bitrate_bps,
                                            mb * 1_000_000,
                                            format!("{mb} Mbps"),
                                        )
                                        .clicked()
                                    {
                                        want_cfg_update = true;
                                    }
                                }
                            });

                        egui::ComboBox::from_id_salt("fps_combo")
                            .width(62.0)
                            .selected_text(format!("{}fps", self.stream_cfg.target_fps))
                            .show_ui(ui, |ui| {
                                for fps_opt in [30u8, 60] {
                                    if ui
                                        .selectable_value(
                                            &mut self.stream_cfg.target_fps,
                                            fps_opt,
                                            format!("{fps_opt}fps"),
                                        )
                                        .clicked()
                                    {
                                        want_cfg_update = true;
                                    }
                                }
                            });

                        if ui.button("IDR").on_hover_text("強制要求關鍵影格").clicked() {
                            want_keyframe = true;
                        }

                        ui.separator();

                        // Audio volume / mute
                        if let Some(ap) = self.audio_handle.as_ref() {
                            let mut muted = ap.is_muted();
                            if ui
                                .button(if muted { "🔇" } else { "🔊" })
                                .on_hover_text("靜音切換")
                                .clicked()
                            {
                                muted = !muted;
                                ap.set_muted(muted);
                            }
                            let mut vol = ap.volume();
                            if ui
                                .add(egui::Slider::new(&mut vol, 0.0..=1.2).show_value(false))
                                .changed()
                            {
                                ap.set_volume(vol);
                            }
                        }

                        ui.separator();

                        // BLE HID controls
                        let ble_label = if !hid_status.supported {
                            "藍牙不支援BLE".to_string()
                        } else if hid_status.advertising {
                            format!("鍵鼠HID開 ({})", hid_status.connected_clients)
                        } else {
                            "啟動鍵鼠HID".to_string()
                        };
                        if ui
                            .add_enabled(hid_status.supported, egui::Button::new(ble_label))
                            .on_hover_text("開啟後於 iPhone/iPad 藍牙配對此電腦（純鍵鼠無音訊）")
                            .clicked()
                        {
                            want_toggle_ble = true;
                        }
                        if hid_status.advertising {
                            if ui
                                .button("回控")
                                .on_hover_text("鎖定滑鼠鍵盤控制 iOS (Right Alt / Esc 釋放)")
                                .clicked()
                            {
                                want_capture = true;
                            }
                            if ui.button("Home").on_hover_text("送出 iOS 主畫面鍵").clicked() {
                                want_home_btn = true;
                            }
                        }

                        ui.checkbox(&mut self.story_space_click, "空白鍵=點擊")
                            .on_hover_text("手遊看劇情模式：回控時按空白鍵等於滑鼠左鍵點擊");
                        ui.add(
                            egui::Slider::new(&mut self.mouse_sensitivity, 0.3..=2.5)
                                .prefix("靈敏")
                                .max_decimals(1),
                        );

                        ui.separator();
                        if ui.button("全螢幕(F11)").clicked() {
                            want_toggle_fs = true;
                        }
                        if ui.button("截圖(F12)").clicked() {
                            want_screenshot = true;
                        }
                    });
                });
                top_bar_logical_h = panel_resp.response.rect.height();
            }

            // Capture banner or waiting instructions overlay
            if self.captured {
                egui::Area::new(egui::Id::new("capture_pill"))
                    .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top_bar_logical_h + 8.0))
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.label("🖱 鍵鼠回控中 — 按 Right Alt 或 Esc 釋放滑鼠");
                        });
                    });
            } else if !has_video {
                egui::Area::new(egui::Id::new("onboarding_overlay"))
                    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, top_bar_logical_h * 0.5))
                    .show(ctx, |ui| {
                        egui::Frame::window(ui.style()).show(ui, |ui| {
                            ui.set_max_width(520.0);
                            ui.heading("iOStreamer 有線無損影音串流");
                            ui.add_space(6.0);
                            if let Some((status, ..)) = &tel_snapshot {
                                ui.colored_label(egui::Color32::LIGHT_BLUE, status);
                            }
                            ui.add_space(8.0);
                            ui.label("1. 用 USB 線連接 iPhone 14 或 iPad mini 6，並在手機上點選「信任此電腦」。");
                            ui.label("2. 在手機開啟自製 iOStreamer App，按下「開始螢幕廣播」（視訊與 48kHz 無損音訊皆走 USB）。");
                            ui.label("3. 如需滑鼠鍵盤回控：點上方「啟動鍵鼠HID」，再到手機藍牙配對此電腦（點擊畫面即可開始回控）。");
                            ui.add_space(6.0);
                            if !usb_list.is_empty() {
                                ui.label(format!("已偵測 USB 裝置數：{}", usb_list.len()));
                            }
                        });
                    });
            }

            if let Some((msg, at)) = &self.toast_msg {
                if at.elapsed() < Duration::from_secs(4) {
                    egui::Area::new(egui::Id::new("toast_overlay"))
                        .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -18.0))
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.label(msg);
                            });
                        });
                }
            }
        });

        self.top_bar_height_px = top_bar_logical_h * scale_factor;

        gpu.egui_state
            .handle_platform_output(&win, full_output.platform_output);

        let tris = gpu
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);

        let screen_desc = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [gpu.config.width, gpu.config.height],
            pixels_per_point: full_output.pixels_per_point,
        };

        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("main_encoder"),
            });

        for (id, delta) in &full_output.textures_delta.set {
            gpu.egui_renderer
                .update_texture(&gpu.device, &gpu.queue, *id, delta);
        }
        gpu.egui_renderer.update_buffers(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &tris,
            &screen_desc,
        );

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("main_rpass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });

            gpu.video_renderer.render(
                &gpu.queue,
                &mut rpass,
                gpu.config.width,
                gpu.config.height,
                self.top_bar_height_px,
            );
            // Reset viewport to full window for egui overlay
            rpass.set_viewport(
                0.0,
                0.0,
                gpu.config.width as f32,
                gpu.config.height as f32,
                0.0,
                1.0,
            );
            gpu.egui_renderer
                .render(&mut rpass.forget_lifetime(), &tris, &screen_desc);
        }

        for id in &full_output.textures_delta.free {
            gpu.egui_renderer.free_texture(id);
        }

        gpu.queue.submit(Some(encoder.finish()));
        output.present();

        // Execute deferred UI actions outside egui borrow
        if let Some(src) = want_switch_source {
            self.switch_source(src);
        }
        if want_cfg_update {
            self.push_config_update();
        }
        if want_keyframe {
            if let Some(p) = &self.pipeline {
                p.send_command(ControlCommand::RequestKeyframe);
            }
        }
        if want_toggle_ble {
            if self.hid.status().advertising {
                self.exit_capture();
                self.hid.stop();
            } else if let Err(e) = self.hid.start() {
                self.set_toast(format!("啟動 BLE HID 失敗：{e}"));
            } else {
                self.set_toast("已啟動藍牙鍵鼠廣播，請於 iOS 藍牙設定配對此電腦");
            }
        }
        if want_home_btn {
            let _ = self.hid.send_consumer(CONSUMER_HOME);
        }
        if want_toggle_fs {
            self.toggle_fullscreen();
        }
        if want_screenshot {
            self.take_screenshot();
        }
        if want_capture {
            self.enter_capture();
        }
    }
}

impl Drop for IoStreamerApp {
    fn drop(&mut self) {
        self.usb_poll_stop.store(true, Ordering::SeqCst);
        self.exit_capture();
        self.hid.stop();
        if let Some(mut p) = self.pipeline.take() {
            p.stop();
        }
    }
}

impl ApplicationHandler for IoStreamerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let attrs = Window::default_attributes()
                .with_title("iOStreamer — iOS 有線無損串流 & 鍵鼠回控")
                .with_inner_size(LogicalSize::new(1280.0, 760.0));
            let win = Arc::new(event_loop.create_window(attrs).expect("create window"));
            let gpu = GpuState::new(Arc::clone(&win));
            self.window = Some(win);
            self.gpu = Some(gpu);
        }
        event_loop.set_control_flow(ControlFlow::Poll);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        if let Some(gpu) = self.gpu.as_mut() {
            if let Some(win) = self.window.as_ref() {
                if !self.captured {
                    let resp = gpu.egui_state.on_window_event(win, &event);
                    if resp.consumed {
                        win.request_redraw();
                        return;
                    }
                }
            }
        }

        match event {
            WindowEvent::CloseRequested => {
                self.exit_capture();
                event_loop.exit();
            }
            WindowEvent::Focused(false) => {
                self.exit_capture();
            }
            WindowEvent::Resized(new_size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(new_size.width, new_size.height);
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    // Global release/window hotkeys
                    if self.captured
                        && matches!(code, KeyCode::AltRight | KeyCode::Escape)
                        && event.state == ElementState::Pressed
                    {
                        self.exit_capture();
                        return;
                    }
                    if !self.captured && event.state == ElementState::Pressed {
                        match code {
                            KeyCode::F11 => {
                                self.toggle_fullscreen();
                                return;
                            }
                            KeyCode::F12 => {
                                self.take_screenshot();
                                return;
                            }
                            _ => {}
                        }
                    }

                    if self.captured {
                        if self.story_space_click && code == KeyCode::Space {
                            if event.state == ElementState::Pressed {
                                self.mouse_buttons |= 0x01;
                            } else {
                                self.mouse_buttons &= !0x01;
                            }
                            let _ = self.hid.send_mouse(self.mouse_buttons, 0, 0, 0);
                            return;
                        }

                        if let Some(mapped) = winit_keycode_to_hid(code) {
                            match mapped {
                                MappedKey::Modifier(bit) => {
                                    if event.state == ElementState::Pressed {
                                        self.hid_modifiers |= bit;
                                    } else {
                                        self.hid_modifiers &= !bit;
                                    }
                                }
                                MappedKey::Usage(usage) => {
                                    if event.state == ElementState::Pressed {
                                        self.pressed_hid_keys.insert(usage);
                                    } else {
                                        self.pressed_hid_keys.remove(&usage);
                                    }
                                }
                            }
                            self.sync_keyboard_report();
                        }
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if self.captured {
                    let bit = match button {
                        MouseButton::Left => 0x01,
                        MouseButton::Right => 0x02,
                        MouseButton::Middle => 0x04,
                        _ => 0,
                    };
                    if bit != 0 {
                        if state == ElementState::Pressed {
                            self.mouse_buttons |= bit;
                        } else {
                            self.mouse_buttons &= !bit;
                        }
                        let _ = self.hid.send_mouse(self.mouse_buttons, 0, 0, 0);
                    }
                } else if state == ElementState::Pressed
                    && button == MouseButton::Left
                    && self.hid.status().advertising
                {
                    if let Some(gpu) = &self.gpu {
                        if gpu.video_renderer.has_frame() && !gpu.egui_ctx.is_pointer_over_area() {
                            self.enter_capture();
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.captured {
                    let wheel = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y.round() as i32,
                        MouseScrollDelta::PixelDelta(p) => (p.y / 24.0).round() as i32,
                    };
                    if wheel != 0 {
                        let _ = self.hid.send_mouse(self.mouse_buttons, 0, 0, wheel);
                    }
                }
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: DeviceId,
        event: DeviceEvent,
    ) {
        if !self.captured {
            return;
        }
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.mouse_accum_x += (dx as f32) * self.mouse_sensitivity;
            self.mouse_accum_y += (dy as f32) * self.mouse_sensitivity;
            let ix = self.mouse_accum_x.trunc() as i32;
            let iy = self.mouse_accum_y.trunc() as i32;
            if ix != 0 || iy != 0 {
                self.mouse_accum_x -= ix as f32;
                self.mouse_accum_y -= iy as f32;
                let _ = self.hid.send_mouse(self.mouse_buttons, ix, iy, 0);
            }
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(win) = &self.window {
            win.request_redraw();
        }
        // Cap idle UI polling lightly when no video frames are arriving
        if self
            .gpu
            .as_ref()
            .map(|g| !g.video_renderer.has_frame())
            .unwrap_or(true)
        {
            thread::sleep(Duration::from_millis(12));
        }
    }
}
