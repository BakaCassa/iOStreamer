use super::{pump_stream, send_event_or_stop, ControlCommand, IosDevice, MediaEvent};
use crate::protocol::ConfigUpdatePayload;
use anyhow::{anyhow, bail, Context, Result};
use crossbeam_channel::{Receiver, Sender};
use parking_lot::Mutex;
use plist::Value;
use std::io::{Cursor, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tracing::debug;

const USBMUXD_ADDR: &str = "127.0.0.1:27015";
const USBMUXD_PROTO_PLIST: u32 = 1;
const USBMUXD_MSG_PLIST: u32 = 8;

/// Convert a host-order TCP port to the network-byte-order integer expected by `usbmuxd`'s `PortNumber` field.
#[inline]
pub const fn port_to_usbmux_number(port: u16) -> u16 {
    port.swap_bytes()
}

fn send_plist_packet(stream: &mut TcpStream, tag: u32, dict: &plist::Dictionary) -> Result<()> {
    let mut xml = Vec::new();
    Value::Dictionary(dict.clone())
        .to_writer_xml(&mut xml)
        .context("failed to serialize usbmuxd plist")?;

    let total_len = (16 + xml.len()) as u32;
    let mut header = [0u8; 16];
    header[0..4].copy_from_slice(&total_len.to_le_bytes());
    header[4..8].copy_from_slice(&USBMUXD_PROTO_PLIST.to_le_bytes());
    header[8..12].copy_from_slice(&USBMUXD_MSG_PLIST.to_le_bytes());
    header[12..16].copy_from_slice(&tag.to_le_bytes());

    stream.write_all(&header)?;
    stream.write_all(&xml)?;
    stream.flush()?;
    Ok(())
}

fn recv_plist_packet(stream: &mut TcpStream) -> Result<(u32, plist::Dictionary)> {
    let mut header = [0u8; 16];
    stream
        .read_exact(&mut header)
        .context("failed to read usbmuxd header")?;

    let total_len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
    let tag = u32::from_le_bytes(header[12..16].try_into().unwrap());
    if total_len < 16 || total_len > 4 * 1024 * 1024 {
        bail!("invalid usbmuxd packet length: {total_len}");
    }

    let mut body = vec![0u8; total_len - 16];
    stream
        .read_exact(&mut body)
        .context("failed to read usbmuxd plist body")?;

    let val = Value::from_reader(Cursor::new(&body)).context("failed to parse usbmuxd plist")?;
    let dict = val
        .into_dictionary()
        .ok_or_else(|| anyhow!("usbmuxd response is not a plist dictionary"))?;
    Ok((tag, dict))
}

fn base_request(message_type: &str) -> plist::Dictionary {
    let mut d = plist::Dictionary::new();
    d.insert(
        "BundleID".to_string(),
        Value::String("com.iostreamer.host".to_string()),
    );
    d.insert(
        "ClientVersionString".to_string(),
        Value::String("1.0".to_string()),
    );
    d.insert(
        "MessageType".to_string(),
        Value::String(message_type.to_string()),
    );
    d.insert(
        "ProgName".to_string(),
        Value::String("iOStreamer".to_string()),
    );
    d.insert("kLibUSBMuxVersion".to_string(), Value::Integer(3.into()));
    d
}

pub fn list_usb_devices() -> Result<Vec<IosDevice>> {
    let mut stream = TcpStream::connect_timeout(
        &USBMUXD_ADDR.parse().unwrap(),
        Duration::from_millis(800),
    )
    .context("無法連線至 Apple Mobile Device Service (127.0.0.1:27015)")?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));

    let req = base_request("ListDevices");
    send_plist_packet(&mut stream, 1, &req)?;
    let (_tag, resp) = recv_plist_packet(&mut stream)?;

    let mut devices = Vec::new();
    if let Some(list) = resp.get("DeviceList").and_then(|v| v.as_array()) {
        for item in list {
            let Some(dict) = item.as_dictionary() else {
                continue;
            };
            let Some(props) = dict.get("Properties").and_then(|v| v.as_dictionary()) else {
                continue;
            };
            let conn_type = props
                .get("ConnectionType")
                .and_then(|v| v.as_string())
                .unwrap_or("");
            if conn_type != "USB" {
                continue;
            }
            let device_id = props
                .get("DeviceID")
                .and_then(|v| v.as_unsigned_integer())
                .or_else(|| dict.get("DeviceID").and_then(|v| v.as_unsigned_integer()))
                .unwrap_or(0) as u32;
            let serial = props
                .get("SerialNumber")
                .and_then(|v| v.as_string())
                .unwrap_or("unknown")
                .to_string();
            let product_id = props
                .get("ProductID")
                .and_then(|v| v.as_unsigned_integer())
                .unwrap_or(0) as u16;
            if device_id > 0 {
                devices.push(IosDevice {
                    device_id,
                    serial,
                    product_id,
                });
            }
        }
    }
    Ok(devices)
}

pub fn connect_device_port(device_id: u32, port: u16) -> Result<TcpStream> {
    let mut stream = TcpStream::connect_timeout(
        &USBMUXD_ADDR.parse().unwrap(),
        Duration::from_millis(1000),
    )
    .context("無法連線至 Apple Mobile Device Service")?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(2000)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(2000)));

    let mut req = base_request("Connect");
    req.insert("DeviceID".to_string(), Value::Integer((device_id as i64).into()));
    req.insert(
        "PortNumber".to_string(),
        Value::Integer((port_to_usbmux_number(port) as i64).into()),
    );

    send_plist_packet(&mut stream, 2, &req)?;
    let (_tag, resp) = recv_plist_packet(&mut stream)?;

    let number = resp
        .get("Number")
        .and_then(|v| v.as_signed_integer())
        .unwrap_or(-1);
    if number != 0 {
        bail!("usbmuxd Connect 拒絕連線 (Number={number})");
    }

    Ok(stream)
}

fn emit_status_if_changed(
    last_status: &mut String,
    event_tx: &Sender<MediaEvent>,
    stop: &AtomicBool,
    msg: String,
) {
    if msg != *last_status {
        *last_status = msg.clone();
        let _ = send_event_or_stop(event_tx, stop, MediaEvent::Status(msg));
    }
}

pub fn run_usbmux_loop(
    target_device_id: Option<u32>,
    port: u16,
    stop: Arc<AtomicBool>,
    active_stream: Arc<Mutex<Option<TcpStream>>>,
    event_tx: Sender<MediaEvent>,
    cmd_rx: Receiver<ControlCommand>,
    initial_config: ConfigUpdatePayload,
) {
    let mut last_status = String::new();

    while !stop.load(Ordering::Relaxed) {
        // Drain any stale commands while disconnected
        while cmd_rx.try_recv().is_ok() {}

        let devices = match list_usb_devices() {
            Ok(d) => d,
            Err(e) => {
                emit_status_if_changed(
                    &mut last_status,
                    &event_tx,
                    &stop,
                    format!(
                        "找不到 Apple Mobile Device Service (usbmuxd)：{e}（請確認已安裝 iTunes / Apple Devices）"
                    ),
                );
                thread::sleep(Duration::from_millis(800));
                continue;
            }
        };

        let chosen = if let Some(id) = target_device_id {
            devices.into_iter().find(|d| d.device_id == id)
        } else {
            devices.into_iter().next()
        };

        let Some(dev) = chosen else {
            emit_status_if_changed(
                &mut last_status,
                &event_tx,
                &stop,
                "等待 iPhone / iPad 透過 USB 接上並「信任此電腦」…".to_string(),
            );
            thread::sleep(Duration::from_millis(500));
            continue;
        };

        match connect_device_port(dev.device_id, port) {
            Ok(stream) => {
                last_status.clear();
                let label = format!("{} (USB:{port})", dev.friendly_label());
                pump_stream(
                    stream,
                    &label,
                    &stop,
                    &active_stream,
                    &event_tx,
                    &cmd_rx,
                    initial_config,
                );
            }
            Err(e) => {
                debug!("usbmux connect port {port} pending: {e}");
                emit_status_if_changed(
                    &mut last_status,
                    &event_tx,
                    &stop,
                    format!(
                        "已偵測到 {}，請在手機開啟 iOStreamer 並按下「開始螢幕廣播」…",
                        dev.friendly_label()
                    ),
                );
                thread::sleep(Duration::from_millis(400));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_endian_swap_matches_usbmux_htons() {
        assert_eq!(port_to_usbmux_number(48260), 33980);
        assert_eq!(port_to_usbmux_number(62078), 32498);
    }

    #[test]
    fn live_usbmuxd_list_devices_succeeds() {
        let res = list_usb_devices();
        assert!(
            res.is_ok(),
            "expected local Apple Mobile Device Service on 127.0.0.1:27015 to respond, got: {res:?}"
        );
    }
}
