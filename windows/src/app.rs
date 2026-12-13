use crate::audio::{AudioHandle, AudioPlayer};
use crate::hid::ble_hogp::WindowsBleHid;
use crate::hid::keymap::{winit_keycode_to_hid, MappedKey};
use crate::hid::report_map::{
    CONSUMER_BACK, CONSUMER_HOME, CONSUMER_VOL_DOWN, CONSUMER_VOL_UP,
};
use crate::hid::HidBackend;
use crate::protocol::{ConfigUpdatePayload, HelloPayload, VideoCodec, DEFAULT_STREAM_PORT};
use crate::render::video_renderer::{save_nv12_screenshot, VideoRenderer};
use crate::settings::AppSettings;
use crate::source::{
    spawn_source, usbmux, ControlCommand, IosDevice, MediaEvent, SourceHandle, SourceType,
};
use crate::video::mf_decoder::MfVideoDecoder;
use crate::video::Nv12Frame;
use crossbeam_channel::Receiver;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorGrabMode, Fullscreen, Icon, Window, WindowId};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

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

#[derive(Default, Clone)]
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
    audio_packets_rx: u64,
    audio_peak: f32,
    audio_device: String,
    ios_diag: String,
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
        let aud = audio;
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
    let mut last_decoder_err: Option<(crate::protocol::VideoCodec, Instant)> = None;
    let mut decoded_frames_in_window: u32 = 0;
    let mut bytes_in_window: u64 = 0;
    let mut stat_window_start = Instant::now();
    let mut logged_first_audio = false;

    while !stop.load(Ordering::Relaxed) {
        let ev = match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => ev,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                let mut t = telemetry.lock();
                if let Some(ap) = audio.as_ref() {
                    let st = ap.stats();
                    t.audio_buffered_ms = st.buffered_ms;
                    t.audio_underruns = st.underruns;
                    t.audio_packets_rx = st.packets_received;
                    t.audio_peak = st.peak_level;
                    t.audio_device = st.device_name;
                }
                continue;
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };

        match ev {
            MediaEvent::Connected(peer) => {
                logged_first_audio = false;
                let mut t = telemetry.lock();
                t.connected_peer = Some(peer.clone());
                t.status_text = format!("已連線：{peer}");
                t.audio_packets_rx = 0;
                t.audio_peak = 0.0;
                t.ios_diag.clear();
                if let Some(d) = decoder.as_mut() {
                    let _ = d.reset();
                }
            }
            MediaEvent::Status(msg) => {
                let mut t = telemetry.lock();
                t.status_text = msg;
            }
            MediaEvent::Diagnostics(msg) => {
                info!(ios_diag = %msg, "iOS diagnostics");
                telemetry.lock().ios_diag = msg;
            }
            MediaEvent::Disconnected(msg) => {
                logged_first_audio = false;
                let mut t = telemetry.lock();
                t.connected_peer = None;
                t.status_text = msg;
                t.fps = 0.0;
                t.mbps = 0.0;
                t.audio_packets_rx = 0;
                t.audio_peak = 0.0;
                t.ios_diag.clear();
                decoder = None;
                last_decoder_err = None;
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
                if !logged_first_audio {
                    let peak = samples
                        .iter()
                        .map(|&s| (s as i32).abs())
                        .max()
                        .unwrap_or(0) as f32
                        / 32768.0;
                    info!(
                        sample_rate,
                        channels,
                        sample_count = samples.len(),
                        peak,
                        "received first AudioPcm packet"
                    );
                    logged_first_audio = true;
                }
                bytes_in_window += (samples.len() * 2) as u64;
                if let Some(ap) = audio.as_ref() {
                    ap.push_pcm_i16(&samples, sample_rate, channels);
                    let st = ap.stats();
                    let mut t = telemetry.lock();
                    t.audio_buffered_ms = st.buffered_ms;
                    t.audio_underruns = st.underruns;
                    t.audio_packets_rx = st.packets_received;
                    t.audio_peak = st.peak_level;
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
                    if let Some((err_codec, at)) = last_decoder_err {
                        if err_codec == pkt.codec && at.elapsed() < Duration::from_secs(1) {
                            continue;
                        }
                    }
                    match MfVideoDecoder::new(pkt.codec) {
                        Ok(d) => {
                            decoder = Some(d);
                            last_decoder_err = None;
                        }
                        Err(e) => {
                            last_decoder_err = Some((pkt.codec, Instant::now()));
                            error!("decoder init error: {e:#}");
                            telemetry.lock().status_text = format!("解碼器初始化失敗：{e}");
                            continue;
                        }
                    }
                }

                if let Some(dec) = decoder.as_mut() {
                    let normalized_rot = pkt.rotation.from_replaykit_wire();
                    match dec.decode(&pkt.data, pkt.pts_us, pkt.is_keyframe, normalized_rot) {
                        Ok(frames) => {
                            if let Some(last) = frames.into_iter().last() {
                                decoded_frames_in_window += 1;
                                {
                                    let mut t = telemetry.lock();
                                    if let Some(peer) = &t.connected_peer {
                                        t.status_text = format!("已連線：{peer}");
                                    }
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
    fn try_backend(
        window: &Arc<Window>,
        backends: wgpu::Backends,
    ) -> Option<(wgpu::Surface<'static>, wgpu::Adapter)> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let surface = instance.create_surface(Arc::clone(window)).ok()?;
        let adapter = pollster_block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))?;
        Some((surface, adapter))
    }

    fn new(window: Arc<Window>) -> Self {
        let size = window.inner_size();
        let (surface, adapter) = Self::try_backend(&window, wgpu::Backends::DX12)
            .or_else(|| Self::try_backend(&window, wgpu::Backends::VULKAN))
            .expect("find compatible DX12 or Vulkan GPU adapter");
        let adapter_info = adapter.get_info();
        info!(
            backend = ?adapter_info.backend,
            adapter = %adapter_info.name,
            "wgpu graphics adapter selected"
        );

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
        apply_modern_dark_theme(&egui_ctx);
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

fn apply_modern_dark_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 6.0);
    style.spacing.window_margin = egui::Margin::same(14);

    let mut v = egui::Visuals::dark();
    v.panel_fill = egui::Color32::from_rgb(15, 19, 28);
    v.window_fill = egui::Color32::from_rgb(21, 27, 39);
    v.extreme_bg_color = egui::Color32::from_rgb(10, 13, 20);
    v.faint_bg_color = egui::Color32::from_rgb(24, 31, 45);
    v.selection.bg_fill = egui::Color32::from_rgb(14, 116, 184);
    v.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(56, 189, 248));

    v.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(22, 28, 40);
    v.widgets.noninteractive.bg_stroke =
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(38, 48, 66));
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);

    v.widgets.inactive.bg_fill = egui::Color32::from_rgb(31, 40, 56);
    v.widgets.inactive.bg_stroke =
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(48, 61, 84));
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(7);

    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(43, 56, 78);
    v.widgets.hovered.bg_stroke =
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(56, 189, 248));
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(7);

    v.widgets.active.bg_fill = egui::Color32::from_rgb(14, 116, 184);
    v.widgets.active.bg_stroke =
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(125, 211, 252));
    v.widgets.active.corner_radius = egui::CornerRadius::same(7);

    v.window_corner_radius = egui::CornerRadius::same(10);
    style.visuals = v;
    ctx.set_style(style);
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

fn load_window_icon() -> Option<Icon> {
    let png_bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(png_bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).ok()
}

fn screenshots_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("screenshots");
        }
    }
    PathBuf::from("screenshots")
}

fn find_demo_sender_exe() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("demo_sender.exe"));
        }
    }
    candidates.push(PathBuf::from(r"target\release\demo_sender.exe"));
    candidates.push(PathBuf::from(r"target\debug\demo_sender.exe"));
    candidates.push(PathBuf::from(r"windows\target\release\demo_sender.exe"));
    candidates.push(PathBuf::from(r"windows\target\debug\demo_sender.exe"));
    candidates.into_iter().find(|p| p.is_file())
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
    settings: AppSettings,
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    pipeline: Option<PipelineState>,
    audio_player: Option<AudioPlayer>,
    audio_handle: Option<AudioHandle>,
    audio_devices: Vec<String>,
    hid: Arc<WindowsBleHid>,
    usb_devices: Arc<Mutex<Vec<IosDevice>>>,
    usb_poll_stop: Arc<AtomicBool>,
    demo_child: Option<Child>,

    active_source: SourceType,
    stream_cfg: ConfigUpdatePayload,
    tcp_addr_input: String,
    last_uploaded_seq: u64,
    fullscreen: bool,
    compact_1x1: bool,
    saved_normal_inner_size: Option<PhysicalSize<u32>>,
    last_compact_size: Option<(u32, u32)>,
    alt_held: bool,
    top_bar_height_px: f32,
    left_panel_width_px: f32,
    toast_msg: Option<(String, Instant)>,

    // Input capture -> BLE HID state
    captured: bool,
    mouse_sensitivity: f32,
    story_space_click: bool,
    mouse_buttons: u8,
    mouse_accum_x: f32,
    mouse_accum_y: f32,
    mouse_last_sent: Instant,
    hid_modifiers: u8,
    pressed_hid_keys: BTreeSet<u8>,
}

impl IoStreamerApp {
    pub fn new(launch_opts: LaunchOptions) -> Self {
        let settings = AppSettings::load();
        let stream_cfg = settings.to_stream_config();

        let audio_player = match AudioPlayer::new_with_device(settings.audio_output_device.as_deref()) {
            Ok(a) => Some(a),
            Err(e) => {
                warn!("WASAPI audio init failed: {e:#}");
                None
            }
        };
        let audio_devices = AudioPlayer::list_output_devices();
        let audio_handle = audio_player.as_ref().map(|p| p.handle());
        if let Some(ah) = audio_handle.as_ref() {
            ah.set_volume(settings.volume);
            ah.set_muted(settings.muted);
        }

        let hid = Arc::new(WindowsBleHid::new().unwrap_or_else(|e| {
            warn!("WindowsBleHid init failed: {e:#}");
            panic!("WindowsBleHid init failed: {e}");
        }));
        if launch_opts.auto_start_ble || settings.auto_start_ble {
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
        let pipeline = Some(PipelineState::start(
            active_source.clone(),
            stream_cfg,
            audio_handle.clone(),
        ));

        Self {
            _launch_opts: launch_opts,
            mouse_sensitivity: settings.mouse_sensitivity.clamp(0.3, 2.5),
            story_space_click: settings.story_space_click,
            settings,
            window: None,
            gpu: None,
            pipeline,
            audio_player,
            audio_handle,
            audio_devices,
            hid,
            usb_devices,
            usb_poll_stop,
            demo_child: None,
            active_source,
            stream_cfg,
            tcp_addr_input: format!("0.0.0.0:{DEFAULT_STREAM_PORT}"),
            last_uploaded_seq: 0,
            fullscreen: false,
            compact_1x1: false,
            saved_normal_inner_size: None,
            last_compact_size: None,
            alt_held: false,
            top_bar_height_px: 44.0,
            left_panel_width_px: 290.0,
            toast_msg: None,
            captured: false,
            mouse_buttons: 0,
            mouse_accum_x: 0.0,
            mouse_accum_y: 0.0,
            mouse_last_sent: Instant::now(),
            hid_modifiers: 0,
            pressed_hid_keys: BTreeSet::new(),
        }
    }

    fn persist_settings(&mut self) {
        self.settings.apply_stream_config(&self.stream_cfg);
        self.settings.mouse_sensitivity = self.mouse_sensitivity;
        self.settings.story_space_click = self.story_space_click;
        if let Some(ap) = self.audio_handle.as_ref() {
            self.settings.volume = ap.volume();
            self.settings.muted = ap.is_muted();
        }
        self.settings.save();
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast_msg = Some((msg.into(), Instant::now()));
    }

    fn restart_source(&mut self, new_source: SourceType) {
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

    fn switch_source(&mut self, new_source: SourceType) {
        if new_source == self.active_source {
            return;
        }
        self.restart_source(new_source);
    }

    fn launch_local_demo(&mut self) {
        if let Some(mut child) = self.demo_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let listen_addr = self.tcp_addr_input.clone();
        self.restart_source(SourceType::TcpListen {
            bind_addr: listen_addr.clone(),
        });

        let Some(exe) = find_demo_sender_exe() else {
            self.set_toast("找不到 demo_sender.exe，請先執行 build-release.ps1 打包");
            return;
        };

        let port = listen_addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(DEFAULT_STREAM_PORT);
        let connect_target = format!("127.0.0.1:{port}");

        match Command::new(&exe)
            .args([&connect_target, "12"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(child) => {
                self.demo_child = Some(child);
                self.set_toast("已啟動本機測試畫面（720p H.264 + 48kHz 立體聲）");
            }
            Err(e) => {
                self.set_toast(format!("啟動 Demo 失敗：{e}"));
            }
        }
    }

    fn open_screenshots_folder(&mut self) {
        let dir = screenshots_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_toast(format!("無法建立截圖資料夾：{e}"));
            return;
        }
        if let Err(e) = Command::new("explorer.exe").arg(&dir).spawn() {
            self.set_toast(format!("無法開啟資料夾：{e}"));
        }
    }

    fn push_config_update(&mut self) {
        if let Some(p) = &self.pipeline {
            p.send_command(ControlCommand::UpdateConfig(self.stream_cfg));
        }
        self.persist_settings();
    }

    fn enter_capture(&mut self) {
        if self.captured {
            return;
        }
        if self.hid.status().connected_clients == 0 {
            self.set_toast("尚未有手機連線至藍牙鍵鼠（已連 0 台）。若曾配對過請先在手機與 Windows 藍牙取消配對再重連！");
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
            self.mouse_last_sent = Instant::now();
        } else {
            self.set_toast("無法鎖定滑鼠游標");
        }
    }

    fn flush_pending_mouse(&mut self, force: bool) {
        if !self.captured {
            return;
        }
        if !force && self.mouse_last_sent.elapsed() < Duration::from_millis(15) {
            return;
        }
        let ix = self.mouse_accum_x.trunc() as i32;
        let iy = self.mouse_accum_y.trunc() as i32;
        if ix != 0 || iy != 0 {
            self.mouse_accum_x -= ix as f32;
            self.mouse_accum_y -= iy as f32;
            self.mouse_last_sent = Instant::now();
            let _ = self.hid.send_mouse(self.mouse_buttons, ix, iy, 0);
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
        if self.compact_1x1 {
            self.exit_compact_1x1();
        }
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

    fn sync_compact_window_size(&mut self) {
        if !self.compact_1x1 {
            return;
        }
        let Some(disp_dims) = self.gpu.as_ref().and_then(|g| g.video_renderer.display_dimensions()) else {
            return;
        };
        if self.last_compact_size == Some(disp_dims) {
            return;
        }
        self.last_compact_size = Some(disp_dims);
        let (w, h) = disp_dims;
        if let Some(win) = self.window.as_ref() {
            win.set_title(&format!("iOStreamer [精簡 1:1 · {w}x{h} · F10 / Esc 返回]"));
            if let Some(actual) = win.request_inner_size(PhysicalSize::new(w, h)) {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(actual.width, actual.height);
                }
            }
        }
    }

    fn enter_compact_1x1(&mut self) {
        if self.compact_1x1 {
            return;
        }
        if self.fullscreen {
            self.fullscreen = false;
            if let Some(win) = self.window.as_ref() {
                win.set_fullscreen(None);
            }
        }
        if let Some(win) = self.window.as_ref() {
            self.saved_normal_inner_size = Some(win.inner_size());
            win.set_resizable(false);
            win.set_decorations(false);
            win.set_title("iOStreamer [精簡 1:1 · 等待畫面 · F10 / Esc 返回]");
        }
        self.compact_1x1 = true;
        self.last_compact_size = None;
        self.sync_compact_window_size();
    }

    fn exit_compact_1x1(&mut self) {
        if !self.compact_1x1 {
            return;
        }
        self.compact_1x1 = false;
        self.last_compact_size = None;
        let restore_sz = self.saved_normal_inner_size.take();
        if let Some(win) = self.window.as_ref() {
            win.set_decorations(true);
            win.set_resizable(true);
            win.set_title("iOStreamer — iOS 有線無損串流 & 鍵鼠回控");
            let req = match restore_sz {
                Some(sz) => win.request_inner_size(sz),
                None => win.request_inner_size(LogicalSize::new(1320.0, 800.0)),
            };
            if let Some(actual) = req {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(actual.width, actual.height);
                }
            }
        }
    }

    fn toggle_compact_1x1(&mut self) {
        if self.compact_1x1 {
            self.exit_compact_1x1();
        } else {
            self.enter_compact_1x1();
        }
    }

    fn take_screenshot(&mut self) {
        let Some(p) = &self.pipeline else {
            return;
        };
        let frame_opt = p.latest_frame.lock().clone();
        let Some(mut frame) = frame_opt else {
            self.set_toast("目前沒有可擷取的畫面");
            return;
        };
        frame.rotation = frame
            .rotation
            .rotate_cw_steps(self.settings.manual_rotation_steps);
        match save_nv12_screenshot(&frame, &screenshots_dir()) {
            Ok(path) => self.set_toast(format!("已儲存截圖：{}", path.display())),
            Err(e) => self.set_toast(format!("截圖失敗：{e}")),
        }
    }

    fn sync_keyboard_report(&self) {
        let keys: Vec<u8> = self.pressed_hid_keys.iter().copied().take(6).collect();
        let _ = self.hid.send_keyboard(self.hid_modifiers, &keys);
    }

    fn render_frame(&mut self) {
        self.flush_pending_mouse(false);

        // Reap finished demo_sender child silently
        if let Some(child) = self.demo_child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                self.demo_child = None;
            }
        }

        if let (Some(p), Some(gpu)) = (&self.pipeline, self.gpu.as_mut()) {
            let seq = p.frame_seq.load(Ordering::Acquire);
            if seq != self.last_uploaded_seq {
                if let Some(frame) = p.latest_frame.lock().as_ref() {
                    gpu.video_renderer
                        .upload_frame(&gpu.device, &gpu.queue, frame);
                }
                self.last_uploaded_seq = seq;
            }
            gpu.video_renderer
                .set_rotation_offset(self.settings.manual_rotation_steps);
        }
        self.sync_compact_window_size();

        let Some(win) = self.window.clone() else {
            return;
        };
        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        let output = match gpu.surface.get_current_texture() {
            Ok(o) => {
                if o.suboptimal {
                    drop(o);
                    let s = win.inner_size();
                    gpu.resize(s.width, s.height);
                    return;
                }
                o
            }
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

        let tel_snapshot = self.pipeline.as_ref().map(|p| p.telemetry.lock().clone());
        let usb_list = self.usb_devices.lock().clone();
        let hid_status = self.hid.status();

        let mut want_switch_source: Option<SourceType> = None;
        let mut want_reconnect = false;
        let mut want_demo = false;
        let mut want_cfg_update = false;
        let mut want_keyframe = false;
        let mut want_toggle_ble = false;
        let mut want_consumer: Option<u16> = None;
        let mut want_toggle_fs = false;
        let mut want_toggle_compact = false;
        let mut want_screenshot = false;
        let mut want_rotate = false;
        let mut want_open_shots = false;
        let mut want_capture = false;
        let mut want_persist = false;
        let mut want_test_tone = false;
        let mut want_switch_audio: Option<Option<String>> = None;

        let raw_input = gpu.egui_state.take_egui_input(&win);
        let scale_factor = win.scale_factor() as f32;
        let mut top_bar_logical_h = 0.0f32;
        let mut left_panel_logical_w = 0.0f32;
        let has_video = gpu.video_renderer.has_frame();

        let full_output = gpu.egui_ctx.run(raw_input, |ctx| {
            let show_chrome = !self.fullscreen && !self.compact_1x1;

            if show_chrome {
                let top_resp = egui::TopBottomPanel::top("top_status_bar")
                    .frame(
                        egui::Frame::side_top_panel(&ctx.style())
                            .fill(egui::Color32::from_rgb(13, 17, 25))
                            .inner_margin(egui::Margin::symmetric(12, 8)),
                    )
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            let toggle_label = if self.settings.sidebar_open {
                                "☰ 收合側欄"
                            } else {
                                "☰ 開啟設定"
                            };
                            if ui.button(toggle_label).clicked() {
                                self.settings.sidebar_open = !self.settings.sidebar_open;
                                want_persist = true;
                            }

                            ui.separator();
                            ui.label(
                                egui::RichText::new("iOStreamer")
                                    .strong()
                                    .size(16.0)
                                    .color(egui::Color32::from_rgb(125, 211, 252)),
                            );

                            if let Some(tel) = &tel_snapshot {
                                let connected = tel.connected_peer.is_some();
                                let w = tel.video_width;
                                let h = tel.video_height;
                                let fps = tel.fps;
                                let mbps = tel.mbps;
                                let aud_ms = tel.audio_buffered_ms;
                                let (dot_color, state_label) = if connected {
                                    (
                                        egui::Color32::from_rgb(74, 222, 128),
                                        format!(
                                            "● 串流中  {w}x{h}  ·  {fps:.0} fps  ·  {mbps:.1} Mbps  ·  音訊緩衝 {aud_ms} ms"
                                        ),
                                    )
                                } else {
                                    (
                                        egui::Color32::from_rgb(251, 191, 36),
                                        "◌ 等待裝置或廣播連線".to_string(),
                                    )
                                };
                                ui.colored_label(dot_color, state_label);
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("📷 截圖 (F12)").clicked() {
                                    want_screenshot = true;
                                }
                                if ui.button("⛶ 全螢幕 (F11)").clicked() {
                                    want_toggle_fs = true;
                                }
                                if ui
                                    .button("⊡ 精簡 1:1 (F10)")
                                    .on_hover_text("無邊框 1:1 原生解析度純畫面（不縮放、無 UI 疊層），專為 Magpie / MagpieEX 放大設計。按 F10 或 Esc 返回，Alt+左鍵可拖曳視窗")
                                    .clicked()
                                {
                                    want_toggle_compact = true;
                                }
                                let rot_label = match self.settings.manual_rotation_steps & 0x03 {
                                    1 => "⟳ 旋轉 (+90°)",
                                    2 => "⟳ 旋轉 (+180°)",
                                    3 => "⟳ 旋轉 (+270°)",
                                    _ => "⟳ 旋轉",
                                };
                                if ui
                                    .button(rot_label)
                                    .on_hover_text("手動順時針旋轉 90°（自動 / +90° / +180° / +270°）")
                                    .clicked()
                                {
                                    want_rotate = true;
                                }
                                if hid_status.advertising {
                                    let btn = egui::Button::new(format!(
                                        "🖱 回控 (已連 {} 台)",
                                        hid_status.connected_clients
                                    ))
                                    .fill(egui::Color32::from_rgb(14, 116, 184));
                                    if ui.add(btn).clicked() {
                                        want_capture = true;
                                    }
                                }
                            });
                        });
                    });
                top_bar_logical_h = top_resp.response.rect.height();

                if self.settings.sidebar_open {
                    let side_resp = egui::SidePanel::left("control_sidebar")
                        .resizable(false)
                        .exact_width(292.0)
                        .frame(
                            egui::Frame::side_top_panel(&ctx.style())
                                .fill(egui::Color32::from_rgb(15, 19, 28))
                                .inner_margin(egui::Margin::symmetric(10, 10)),
                        )
                        .show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                // === Card 1: Connection Source ===
                                card_frame(ui, "連線來源", |ui| {
                                    let is_usb = matches!(
                                        self.active_source,
                                        SourceType::UsbmuxAuto { .. } | SourceType::UsbmuxDevice { .. }
                                    );
                                    let is_tcp = matches!(
                                        self.active_source,
                                        SourceType::TcpListen { .. } | SourceType::TcpConnect { .. }
                                    );
                                    let is_cap =
                                        matches!(self.active_source, SourceType::CaptureCard { .. });

                                    ui.horizontal(|ui| {
                                        if ui.selectable_label(is_usb, "USB 單線").clicked() && !is_usb
                                        {
                                            want_switch_source = Some(SourceType::UsbmuxAuto {
                                                port: DEFAULT_STREAM_PORT,
                                            });
                                        }
                                        if ui.selectable_label(is_tcp, "TCP / Demo").clicked()
                                            && !is_tcp
                                        {
                                            want_switch_source = Some(SourceType::TcpListen {
                                                bind_addr: self.tcp_addr_input.clone(),
                                            });
                                        }
                                        if ui.selectable_label(is_cap, "擷取卡").clicked() && !is_cap
                                        {
                                            want_switch_source = Some(SourceType::CaptureCard {
                                                video_name: String::new(),
                                                audio_name: String::new(),
                                            });
                                        }
                                    });

                                    ui.add_space(4.0);
                                    if is_usb {
                                        let auto_src = SourceType::UsbmuxAuto {
                                            port: DEFAULT_STREAM_PORT,
                                        };
                                        if ui
                                            .selectable_label(
                                                self.active_source == auto_src,
                                                "🔄 自動偵測第一台 USB 裝置",
                                            )
                                            .clicked()
                                        {
                                            want_switch_source = Some(auto_src);
                                        }
                                        if usb_list.is_empty() {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(148, 163, 184),
                                                "尚未偵測到 USB 裝置，請接上線並信任電腦",
                                            );
                                        } else {
                                            for dev in &usb_list {
                                                let s = SourceType::UsbmuxDevice {
                                                    device_id: dev.device_id,
                                                    serial: dev.serial.clone(),
                                                    port: DEFAULT_STREAM_PORT,
                                                };
                                                if ui
                                                    .selectable_label(
                                                        self.active_source == s,
                                                        format!("📱 {}", dev.friendly_label()),
                                                    )
                                                    .clicked()
                                                {
                                                    want_switch_source = Some(s);
                                                }
                                            }
                                        }
                                        ui.horizontal(|ui| {
                                            if ui.button("重新連線").clicked() {
                                                want_reconnect = true;
                                            }
                                            if ui.button("刷新畫面 (IDR)").clicked() {
                                                want_keyframe = true;
                                            }
                                        });
                                    } else if is_tcp {
                                        ui.horizontal(|ui| {
                                            ui.label("監聽位址:");
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.tcp_addr_input)
                                                    .desired_width(155.0),
                                            );
                                        });
                                        let demo_btn = egui::Button::new("▶ 啟動本機測試畫面 (Demo)")
                                            .fill(egui::Color32::from_rgb(14, 116, 184));
                                        if ui
                                            .add_sized([ui.available_width(), 30.0], demo_btn)
                                            .clicked()
                                        {
                                            want_demo = true;
                                        }
                                    } else {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(148, 163, 184),
                                            "預留給 iPad mini 6 UVC/UAC 擷取棒使用（下一階段開放）。",
                                        );
                                    }
                                });

                                ui.add_space(8.0);

                                // === Card 2: Video & Lossless Audio ===
                                card_frame(ui, "畫質與無損音訊", |ui| {
                                    ui.label("快速預設：");
                                    ui.horizontal(|ui| {
                                        if ui.button("劇情極致").clicked() {
                                            self.stream_cfg.video_codec = VideoCodec::Hevc;
                                            self.stream_cfg.bitrate_bps = 35_000_000;
                                            self.stream_cfg.target_fps = 60;
                                            self.stream_cfg.max_long_edge = 0;
                                            want_cfg_update = true;
                                        }
                                        if ui.button("標準流暢").clicked() {
                                            self.stream_cfg.video_codec = VideoCodec::H264;
                                            self.stream_cfg.bitrate_bps = 25_000_000;
                                            self.stream_cfg.target_fps = 60;
                                            self.stream_cfg.max_long_edge = 0;
                                            want_cfg_update = true;
                                        }
                                        if ui.button("省電相容").clicked() {
                                            self.stream_cfg.video_codec = VideoCodec::H264;
                                            self.stream_cfg.bitrate_bps = 15_000_000;
                                            self.stream_cfg.target_fps = 30;
                                            self.stream_cfg.max_long_edge = 1920;
                                            want_cfg_update = true;
                                        }
                                    });

                                    egui::Grid::new("quality_grid")
                                        .num_columns(2)
                                        .spacing([10.0, 6.0])
                                        .show(ui, |ui| {
                                            ui.label("視訊編碼");
                                            ui.horizontal(|ui| {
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
                                            ui.end_row();

                                            ui.label("串流碼率");
                                            egui::ComboBox::from_id_salt("side_bitrate")
                                                .selected_text(format!(
                                                    "{} Mbps",
                                                    self.stream_cfg.bitrate_bps / 1_000_000
                                                ))
                                                .show_ui(ui, |ui| {
                                                    for mb in [10u32, 15, 20, 25, 35, 45] {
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
                                            ui.end_row();

                                            ui.label("目標幀率");
                                            ui.horizontal(|ui| {
                                                for f in [30u8, 60] {
                                                    if ui
                                                        .selectable_value(
                                                            &mut self.stream_cfg.target_fps,
                                                            f,
                                                            format!("{f} fps"),
                                                        )
                                                        .clicked()
                                                    {
                                                        want_cfg_update = true;
                                                    }
                                                }
                                            });
                                            ui.end_row();

                                            ui.label("解析度上限");
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .selectable_value(
                                                        &mut self.stream_cfg.max_long_edge,
                                                        0,
                                                        "原機",
                                                    )
                                                    .clicked()
                                                {
                                                    want_cfg_update = true;
                                                }
                                                if ui
                                                    .selectable_value(
                                                        &mut self.stream_cfg.max_long_edge,
                                                        1920,
                                                        "1080p",
                                                    )
                                                    .clicked()
                                                {
                                                    want_cfg_update = true;
                                                }
                                            });
                                            ui.end_row();
                                        });

                                    ui.separator();
                                    if let Some(ap) = self.audio_handle.as_ref() {
                                        let mut muted = ap.is_muted();
                                        let mut vol = ap.volume();
                                        ui.horizontal(|ui| {
                                            if ui
                                                .button(if muted { "🔇 靜音中" } else { "🔊 音量" })
                                                .clicked()
                                            {
                                                muted = !muted;
                                                ap.set_muted(muted);
                                                want_persist = true;
                                            }
                                            let resp = ui.add(
                                                egui::Slider::new(&mut vol, 0.0..=1.2)
                                                    .custom_formatter(|v, _| {
                                                        format!("{:.0}%", v * 100.0)
                                                    }),
                                            );
                                            if resp.changed() {
                                                ap.set_volume(vol);
                                            }
                                            if resp.drag_stopped() {
                                                want_persist = true;
                                            }
                                        });

                                        let st_now = ap.stats();
                                        let (pkts_rx, aud_ms, peak, is_streaming, ios_diag_str) =
                                            if let Some(tel) = &tel_snapshot {
                                                (
                                                    tel.audio_packets_rx.max(st_now.packets_received),
                                                    tel.audio_buffered_ms.max(st_now.buffered_ms),
                                                    tel.audio_peak.max(st_now.peak_level),
                                                    tel.connected_peer.is_some(),
                                                    tel.ios_diag.as_str(),
                                                )
                                            } else {
                                                (
                                                    st_now.packets_received,
                                                    st_now.buffered_ms,
                                                    st_now.peak_level,
                                                    false,
                                                    "",
                                                )
                                            };

                                        ui.add(
                                            egui::ProgressBar::new(peak.clamp(0.0, 1.0))
                                                .desired_height(6.0),
                                        );
                                        ui.horizontal(|ui| {
                                            ui.small(format!(
                                                "已收 {pkts_rx} 封包 · 緩衝 {aud_ms} ms"
                                            ));
                                            if ui.small_button("🔊 測試音效").clicked() {
                                                want_test_tone = true;
                                            }
                                        });

                                        let selected_dev = self
                                            .settings
                                            .audio_output_device
                                            .as_deref()
                                            .unwrap_or("系統預設");
                                        egui::ComboBox::from_id_salt("wasapi_out_dev")
                                            .selected_text(selected_dev)
                                            .width(ui.available_width() - 8.0)
                                            .show_ui(ui, |ui| {
                                                if ui
                                                    .selectable_label(
                                                        self.settings.audio_output_device.is_none(),
                                                        "系統預設",
                                                    )
                                                    .clicked()
                                                {
                                                    want_switch_audio = Some(None);
                                                }
                                                for dev_name in &self.audio_devices {
                                                    let active = self
                                                        .settings
                                                        .audio_output_device
                                                        .as_deref()
                                                        == Some(dev_name.as_str());
                                                    if ui.selectable_label(active, dev_name).clicked() {
                                                        want_switch_audio =
                                                            Some(Some(dev_name.clone()));
                                                    }
                                                }
                                            });
                                        if let Some(tel) = &tel_snapshot {
                                            if !tel.audio_device.is_empty() {
                                                ui.small(format!("WASAPI：{}", tel.audio_device));
                                            }
                                        }

                                        if is_streaming
                                            && (pkts_rx == 0
                                                || ios_diag_str.contains("audio_cb=0")
                                                || ios_diag_str.contains("peak=0.00"))
                                        {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(251, 191, 36),
                                                "⚠ 目前未偵測到手機遊戲音訊：請確認手機側邊未切靜音、遊戲音效已開啟，且非受版權保護 (DRM) 影音。",
                                            );
                                        }
                                        if !ios_diag_str.is_empty() {
                                            ui.small(
                                                egui::RichText::new(ios_diag_str)
                                                    .color(egui::Color32::from_rgb(148, 163, 184)),
                                            );
                                        }
                                    } else {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(248, 113, 113),
                                            "找不到 Windows 音訊輸出裝置",
                                        );
                                    }
                                });

                                ui.add_space(8.0);

                                // === Card 3: BLE HID Control ===
                                card_frame(ui, "藍牙鍵鼠回控（純 HID）", |ui| {
                                    let (btn_text, btn_fill) = if !hid_status.supported {
                                        (
                                            "此電腦不支援藍牙 BLE 周邊",
                                            egui::Color32::from_rgb(71, 85, 105),
                                        )
                                    } else if hid_status.advertising {
                                        (
                                            if hid_status.connected_clients > 0 {
                                                "● 鍵鼠 HID 運作中（點擊停止）"
                                            } else {
                                                "◌ 等待手機藍牙配對（點擊停止）"
                                            },
                                            egui::Color32::from_rgb(21, 128, 61),
                                        )
                                    } else {
                                        (
                                            "啟動藍牙鍵鼠廣播",
                                            egui::Color32::from_rgb(14, 116, 184),
                                        )
                                    };

                                    if ui
                                        .add_enabled(
                                            hid_status.supported,
                                            egui::Button::new(btn_text).fill(btn_fill),
                                        )
                                        .on_hover_text("開啟後於 iPhone / iPad 設定 > 藍牙配對此電腦")
                                        .clicked()
                                    {
                                        want_toggle_ble = true;
                                    }

                                    if ui
                                        .checkbox(
                                            &mut self.settings.auto_start_ble,
                                            "啟動程式時自動開啟藍牙鍵鼠",
                                        )
                                        .changed()
                                    {
                                        want_persist = true;
                                    }

                                    if hid_status.advertising {
                                        let cap_btn = egui::Button::new("🖱 開始滑鼠鍵盤回控")
                                            .fill(egui::Color32::from_rgb(37, 99, 235));
                                        if ui
                                            .add_sized([ui.available_width(), 28.0], cap_btn)
                                            .on_hover_text(
                                                "也可直接點擊右側串流畫面進入，按 Right Alt 或 Esc 退出",
                                            )
                                            .clicked()
                                        {
                                            want_capture = true;
                                        }

                                        if hid_status.connected_clients == 0 {
                                            ui.colored_label(
                                                egui::Color32::from_rgb(251, 191, 36),
                                                "1. 若曾配對過電腦（如 Wormhole），請先在手機「忘記此裝置」並於 Windows 藍牙移除手機，再重新配對\n2. 配對完成後會顯示「已連 1 台」\n3. iPhone 滑鼠游標需開啟：設定 → 輔助使用 → 觸控 → 輔助觸控",
                                            );
                                        }
                                    }

                                    if ui
                                        .checkbox(
                                            &mut self.story_space_click,
                                            "劇情模式：空白鍵 = 點擊左鍵",
                                        )
                                        .changed()
                                    {
                                        want_persist = true;
                                    }

                                    let sens_resp = ui.add(
                                        egui::Slider::new(&mut self.mouse_sensitivity, 0.3..=2.5)
                                            .text("滑鼠靈敏度")
                                            .max_decimals(1),
                                    );
                                    if sens_resp.drag_stopped() {
                                        want_persist = true;
                                    }

                                    if hid_status.advertising {
                                        ui.horizontal(|ui| {
                                            if ui.button("🏠 主畫面").clicked() {
                                                want_consumer = Some(CONSUMER_HOME);
                                            }
                                            if ui.button("◀ 返回").clicked() {
                                                want_consumer = Some(CONSUMER_BACK);
                                            }
                                            if ui.button("🔉").on_hover_text("音量 -").clicked() {
                                                want_consumer = Some(CONSUMER_VOL_DOWN);
                                            }
                                            if ui.button("🔊").on_hover_text("音量 +").clicked() {
                                                want_consumer = Some(CONSUMER_VOL_UP);
                                            }
                                        });
                                    }
                                });

                                ui.add_space(8.0);

                                // === Card 4: Tools & Hotkeys ===
                                card_frame(ui, "工具與快捷鍵", |ui| {
                                    if ui
                                        .add_sized(
                                            [ui.available_width(), 26.0],
                                            egui::Button::new("📂 開啟截圖資料夾"),
                                        )
                                        .clicked()
                                    {
                                        want_open_shots = true;
                                    }
                                    ui.small("F10：精簡 1:1 無縮放 (Magpie) · Alt+左鍵拖曳");
                                    ui.small("F11：全螢幕劇院   ·   F12：無損截圖");
                                    ui.small("Right Alt / Esc：釋放滑鼠回 Windows");
                                });
                            });
                        });
                    left_panel_logical_w = side_resp.response.rect.width();
                }
            }

            if self.captured && !self.compact_1x1 {
                egui::Area::new(egui::Id::new("capture_pill"))
                    .anchor(
                        egui::Align2::CENTER_TOP,
                        egui::vec2(left_panel_logical_w * 0.5, top_bar_logical_h + 10.0),
                    )
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.label("🖱 鍵鼠回控中 — 按 Right Alt 或 Esc 釋放滑鼠");
                        });
                    });
            } else if !has_video {
                if self.compact_1x1 {
                    egui::Area::new(egui::Id::new("compact_wait_overlay"))
                        .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
                        .show(ctx, |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.label("精簡 1:1 模式（等待串流畫面 · 按 F10 或 Esc 返回完整介面）");
                            });
                        });
                } else {
                egui::Area::new(egui::Id::new("onboarding_overlay"))
                    .anchor(
                        egui::Align2::CENTER_CENTER,
                        egui::vec2(left_panel_logical_w * 0.5, top_bar_logical_h * 0.5),
                    )
                    .show(ctx, |ui| {
                        egui::Frame::window(ui.style()).show(ui, |ui| {
                            ui.set_max_width(470.0);
                            ui.heading("歡迎使用 iOStreamer");
                            ui.label(
                                egui::RichText::new("有線無損視訊＋48kHz 數位音訊，徹底告別藍牙雜音")
                                    .color(egui::Color32::from_rgb(148, 163, 184)),
                            );
                            ui.add_space(8.0);
                            if let Some(tel) = &tel_snapshot {
                                ui.colored_label(
                                    egui::Color32::from_rgb(125, 211, 252),
                                    format!("目前狀態：{}", tel.status_text),
                                );
                            }
                            ui.separator();

                            let usb_step = if usb_list.is_empty() {
                                "⏳ 步驟 1｜接上 iPhone / iPad USB 線並點選「信任此電腦」"
                                    .to_string()
                            } else {
                                format!(
                                    "✅ 步驟 1｜已偵測到 {} 台 USB iOS 裝置",
                                    usb_list.len()
                                )
                            };
                            ui.label(usb_step);
                            ui.label("📱 步驟 2｜在手機開啟「iOStreamer」App 並按下「開始直播」");

                            let ble_step = if hid_status.connected_clients > 0 {
                                format!(
                                    "✅ 步驟 3｜藍牙鍵鼠已連線（{} 台），有畫面後點擊即可操作",
                                    hid_status.connected_clients
                                )
                            } else if hid_status.advertising {
                                "◌ 步驟 3｜藍牙鍵鼠廣播中，請在手機藍牙設定配對此電腦".to_string()
                            } else {
                                "🖱 步驟 3｜（選用）在左側開啟「啟動藍牙鍵鼠廣播」配對回控"
                                    .to_string()
                            };
                            ui.label(ble_step);

                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new("▶ 沒有手機？點此跑本機測試畫面")
                                            .fill(egui::Color32::from_rgb(14, 116, 184)),
                                    )
                                    .clicked()
                                {
                                    want_demo = true;
                                }
                                if hid_status.supported && !hid_status.advertising {
                                    if ui.button("啟動藍牙鍵鼠").clicked() {
                                        want_toggle_ble = true;
                                    }
                                }
                            });
                        });
                    });
                }
            }

            if !self.compact_1x1 {
                if let Some((msg, at)) = &self.toast_msg {
                    if at.elapsed() < Duration::from_secs(4) {
                        egui::Area::new(egui::Id::new("toast_overlay"))
                            .anchor(
                                egui::Align2::CENTER_BOTTOM,
                                egui::vec2(left_panel_logical_w * 0.5, -18.0),
                            )
                            .show(ctx, |ui| {
                                egui::Frame::popup(ui.style()).show(ui, |ui| {
                                    ui.label(msg);
                                });
                            });
                    }
                }
            }
        });

        self.top_bar_height_px = top_bar_logical_h * scale_factor;
        self.left_panel_width_px = left_panel_logical_w * scale_factor;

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
                        load: wgpu::LoadOp::Clear(wgpu::Color::from_rgb_f64(0.035, 0.047, 0.075)),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });

            let (left_inset, top_inset) = if self.compact_1x1 {
                (0.0, 0.0)
            } else {
                (self.left_panel_width_px, self.top_bar_height_px)
            };
            gpu.video_renderer.render(
                &gpu.queue,
                &mut rpass,
                gpu.config.width,
                gpu.config.height,
                left_inset,
                top_inset,
                self.compact_1x1,
            );
            if !tris.is_empty() {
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
        if want_reconnect {
            let cur = self.active_source.clone();
            self.restart_source(cur);
            self.set_toast("正在重新連線…");
        }
        if want_demo {
            self.launch_local_demo();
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
        if let Some(usage) = want_consumer {
            let _ = self.hid.send_consumer(usage);
        }
        if want_toggle_fs {
            self.toggle_fullscreen();
        }
        if want_toggle_compact {
            self.toggle_compact_1x1();
        }
        if want_rotate {
            self.settings.manual_rotation_steps = (self.settings.manual_rotation_steps + 1) & 0x03;
            let label = match self.settings.manual_rotation_steps {
                1 => "手動旋轉：+90°",
                2 => "手動旋轉：+180°",
                3 => "手動旋轉：+270°",
                _ => "畫面方向：自動偵測",
            };
            self.set_toast(label);
            self.persist_settings();
        }
        if want_screenshot {
            self.take_screenshot();
        }
        if want_open_shots {
            self.open_screenshots_folder();
        }
        if want_capture {
            self.enter_capture();
        }
        if want_test_tone {
            if let Some(ap) = self.audio_handle.as_ref() {
                ap.play_test_tone();
                self.set_toast("已送出 WASAPI 測試音效");
            }
        }
        if let Some(dev_opt) = want_switch_audio {
            if let Some(player) = self.audio_player.as_mut() {
                match player.switch_device(dev_opt.as_deref()) {
                    Ok(actual) => {
                        self.settings.audio_output_device = dev_opt;
                        self.audio_devices = AudioPlayer::list_output_devices();
                        self.persist_settings();
                        self.set_toast(format!("已切換音訊輸出：{actual}"));
                    }
                    Err(e) => {
                        self.set_toast(format!("切換音訊裝置失敗：{e}"));
                    }
                }
            }
        }
        if want_persist {
            self.persist_settings();
        }
    }
}

fn card_frame(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(egui::Color32::from_rgb(21, 27, 39))
        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(38, 48, 66)))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new(title)
                    .strong()
                    .color(egui::Color32::from_rgb(226, 232, 240)),
            );
            ui.add_space(4.0);
            add_contents(ui);
        });
}

trait ColorExt {
    fn from_rgb_f64(r: f64, g: f64, b: f64) -> Self;
}

impl ColorExt for wgpu::Color {
    fn from_rgb_f64(r: f64, g: f64, b: f64) -> Self {
        Self { r, g, b, a: 1.0 }
    }
}

impl Drop for IoStreamerApp {
    fn drop(&mut self) {
        self.persist_settings();
        self.usb_poll_stop.store(true, Ordering::SeqCst);
        self.exit_capture();
        self.hid.stop();
        if let Some(mut child) = self.demo_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(mut p) = self.pipeline.take() {
            p.stop();
        }
    }
}

impl ApplicationHandler for IoStreamerApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let mut attrs = Window::default_attributes()
                .with_title("iOStreamer — iOS 有線無損串流 & 鍵鼠回控")
                .with_inner_size(LogicalSize::new(1320.0, 800.0));
            if let Some(icon) = load_window_icon() {
                attrs = attrs.with_window_icon(Some(icon));
            }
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
                self.alt_held = false;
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
                    if !self.captured && matches!(code, KeyCode::AltLeft | KeyCode::AltRight) {
                        self.alt_held = event.state == ElementState::Pressed;
                    }
                    if self.captured
                        && matches!(code, KeyCode::AltRight | KeyCode::Escape)
                        && event.state == ElementState::Pressed
                    {
                        self.exit_capture();
                        return;
                    }
                    if !self.captured && event.state == ElementState::Pressed {
                        match code {
                            KeyCode::F10 => {
                                self.toggle_compact_1x1();
                                return;
                            }
                            KeyCode::Escape if self.compact_1x1 => {
                                self.exit_compact_1x1();
                                return;
                            }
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
                            self.flush_pending_mouse(true);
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
                    self.flush_pending_mouse(true);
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
                } else if state == ElementState::Pressed && button == MouseButton::Left {
                    if self.compact_1x1 && (self.alt_held || !self.hid.status().advertising) {
                        if let Some(win) = &self.window {
                            let _ = win.drag_window();
                        }
                    } else if self.hid.status().advertising {
                        if let Some(gpu) = &self.gpu {
                            if gpu.video_renderer.has_frame()
                                && !gpu.egui_ctx.is_pointer_over_area()
                            {
                                self.enter_capture();
                            }
                        }
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if self.captured {
                    self.flush_pending_mouse(true);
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
        }
    }

    fn about_to_wait(&mut self, _event_loop: &ActiveEventLoop) {
        self.flush_pending_mouse(false);
        if let Some(win) = &self.window {
            win.request_redraw();
        }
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
