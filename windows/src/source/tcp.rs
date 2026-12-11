use super::{pump_stream, send_event_or_stop, ControlCommand, MediaEvent};
use crate::protocol::ConfigUpdatePayload;
use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

pub fn run_tcp_listen(
    bind_addr: &str,
    stop: Arc<AtomicBool>,
    active_stream: Arc<Mutex<Option<TcpStream>>>,
    event_tx: Sender<MediaEvent>,
    cmd_rx: Receiver<ControlCommand>,
    initial_config: ConfigUpdatePayload,
) {
    let listener = match TcpListener::bind(bind_addr) {
        Ok(l) => l,
        Err(e) => {
            send_event_or_stop(
                &event_tx,
                &stop,
                MediaEvent::Status(format!("TCP 監聽 {bind_addr} 失敗：{e}")),
            );
            return;
        }
    };
    let _ = listener.set_nonblocking(true);
    if !send_event_or_stop(
        &event_tx,
        &stop,
        MediaEvent::Status(format!("TCP 監聽 {bind_addr} 中，等待連入串流…")),
    ) {
        return;
    }

    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, addr)) => {
                pump_stream(
                    stream,
                    &format!("TCP:{addr}"),
                    &stop,
                    &active_stream,
                    &event_tx,
                    &cmd_rx,
                    initial_config,
                );
                if !stop.load(Ordering::Relaxed) {
                    send_event_or_stop(
                        &event_tx,
                        &stop,
                        MediaEvent::Status(format!("TCP 監聽 {bind_addr} 中，等待連入串流…")),
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                send_event_or_stop(
                    &event_tx,
                    &stop,
                    MediaEvent::Status(format!("TCP accept 錯誤：{e}")),
                );
                thread::sleep(Duration::from_millis(300));
            }
        }
    }
}

pub fn run_tcp_connect(
    addr: &str,
    stop: Arc<AtomicBool>,
    active_stream: Arc<Mutex<Option<TcpStream>>>,
    event_tx: Sender<MediaEvent>,
    cmd_rx: Receiver<ControlCommand>,
    initial_config: ConfigUpdatePayload,
) {
    let mut notified = false;
    while !stop.load(Ordering::Relaxed) {
        while cmd_rx.try_recv().is_ok() {}
        match addr.parse() {
            Ok(sock_addr) => match TcpStream::connect_timeout(&sock_addr, Duration::from_millis(800)) {
                Ok(stream) => {
                    notified = false;
                    pump_stream(
                        stream,
                        &format!("TCP:{addr}"),
                        &stop,
                        &active_stream,
                        &event_tx,
                        &cmd_rx,
                        initial_config,
                    );
                }
                Err(_) => {
                    if !notified {
                        notified = true;
                        send_event_or_stop(
                            &event_tx,
                            &stop,
                            MediaEvent::Status(format!("等待 TCP 目標 {addr} 上線…")),
                        );
                    }
                    thread::sleep(Duration::from_millis(300));
                }
            },
            Err(e) => {
                send_event_or_stop(
                    &event_tx,
                    &stop,
                    MediaEvent::Status(format!("無效的 TCP 位址 {addr}：{e}")),
                );
                break;
            }
        }
    }
}
