use super::{send_event_or_stop, ControlCommand, MediaEvent};
use crossbeam_channel::{Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Phase 2 placeholder for UVC + UAC USB capture card input (e.g., iPad mini 6 DP Alt Mode -> HDMI capture).
pub fn run_capture_stub(
    _video_name: &str,
    _audio_name: &str,
    stop: Arc<AtomicBool>,
    event_tx: Sender<MediaEvent>,
    cmd_rx: Receiver<ControlCommand>,
) {
    let _ = send_event_or_stop(
        &event_tx,
        &stop,
        MediaEvent::Status(
            "擷取卡模式（UVC + UAC）已預留介面，插入擷取卡後將於下一階段啟用".to_string(),
        ),
    );
    while !stop.load(Ordering::Relaxed) {
        while cmd_rx.try_recv().is_ok() {}
        thread::sleep(Duration::from_millis(100));
    }
}
