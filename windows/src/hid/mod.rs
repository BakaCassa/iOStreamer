pub mod ble_hogp;
pub mod keymap;
pub mod report_map;

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HidStatus {
    pub supported: bool,
    pub advertising: bool,
    pub connected_clients: usize,
}

/// Abstract HID output backend (implemented by native Windows BLE HOGP; extensible to ESP32-S3 serial HID).
pub trait HidBackend: Send + Sync {
    fn status(&self) -> HidStatus;
    fn start(&self) -> Result<()>;
    fn stop(&self);
    fn send_keyboard(&self, modifiers: u8, keys: &[u8]) -> Result<()>;
    fn send_mouse(&self, buttons: u8, dx: i32, dy: i32, wheel: i32) -> Result<()>;
    fn send_consumer(&self, usage: u16) -> Result<()>;
    fn release_all(&self);
}
