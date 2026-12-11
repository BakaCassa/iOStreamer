use super::report_map::{
    encode_consumer_report, encode_keyboard_report, encode_mouse_report, HID_REPORT_MAP,
    REPORT_ID_CONSUMER, REPORT_ID_KEYBOARD, REPORT_ID_MOUSE,
};
use super::{HidBackend, HidStatus};
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};
use windows::core::{IInspectable, GUID};
use windows::Devices::Bluetooth::BluetoothAdapter;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattLocalDescriptorParameters, GattProtectionLevel, GattReadRequestedEventArgs,
    GattServiceProvider, GattServiceProviderAdvertisingParameters, GattServiceProviderResult,
    GattWriteRequestedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataWriter, IBuffer};

const fn bt_uuid(short: u16) -> GUID {
    GUID::from_u128(0x0000_0000_0000_1000_8000_0080_5f9b_34fb | ((short as u128) << 96))
}

const UUID_SVC_BATTERY: GUID = bt_uuid(0x180F);
const UUID_SVC_HID: GUID = bt_uuid(0x1812);

const UUID_CHAR_BATTERY_LEVEL: GUID = bt_uuid(0x2A19);
const UUID_CHAR_HID_INFO: GUID = bt_uuid(0x2A4A);
const UUID_CHAR_REPORT_MAP: GUID = bt_uuid(0x2A4B);
const UUID_CHAR_HID_CONTROL_POINT: GUID = bt_uuid(0x2A4C);
const UUID_CHAR_REPORT: GUID = bt_uuid(0x2A4D);
const UUID_CHAR_PROTOCOL_MODE: GUID = bt_uuid(0x2A4E);
const UUID_DESC_REPORT_REF: GUID = bt_uuid(0x2908);

fn bytes_to_ibuffer(bytes: &[u8]) -> windows::core::Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(bytes)?;
    writer.DetachBuffer()
}

fn attach_static_read(
    charac: &GattLocalCharacteristic,
    value: Vec<u8>,
) -> windows::core::Result<()> {
    let data = Arc::new(value);
    charac.ReadRequested(&TypedEventHandler::<
        GattLocalCharacteristic,
        GattReadRequestedEventArgs,
    >::new(move |_sender, args| {
        if let Some(args) = args {
            let deferral = args.GetDeferral()?;
            let req = args.GetRequestAsync()?.get()?;
            let buf = bytes_to_ibuffer(&data)?;
            req.RespondWithValue(&buf)?;
            deferral.Complete()?;
        }
        Ok(())
    }))?;
    Ok(())
}

fn attach_dynamic_read(
    charac: &GattLocalCharacteristic,
    state: Arc<Mutex<Vec<u8>>>,
) -> windows::core::Result<()> {
    charac.ReadRequested(&TypedEventHandler::<
        GattLocalCharacteristic,
        GattReadRequestedEventArgs,
    >::new(move |_sender, args| {
        if let Some(args) = args {
            let deferral = args.GetDeferral()?;
            let req = args.GetRequestAsync()?.get()?;
            let snapshot = state.lock().clone();
            let buf = bytes_to_ibuffer(&snapshot)?;
            req.RespondWithValue(&buf)?;
            deferral.Complete()?;
        }
        Ok(())
    }))?;
    Ok(())
}

fn attach_report_ref_descriptor(
    charac: &GattLocalCharacteristic,
    report_id: u8,
    report_type: u8,
) -> Result<()> {
    let desc_params = GattLocalDescriptorParameters::new()?;
    desc_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let desc = charac
        .CreateDescriptorAsync(UUID_DESC_REPORT_REF, &desc_params)?
        .get()?;
    let descriptor = desc
        .Descriptor()
        .context("CreateDescriptorAsync returned no Descriptor")?;

    let payload = Arc::new([report_id, report_type]);
    descriptor.ReadRequested(&TypedEventHandler::<_, GattReadRequestedEventArgs>::new(
        move |_sender, args| {
            if let Some(args) = args {
                let deferral = args.GetDeferral()?;
                let req = args.GetRequestAsync()?.get()?;
                let buf = bytes_to_ibuffer(&payload[..])?;
                req.RespondWithValue(&buf)?;
                deferral.Complete()?;
            }
            Ok(())
        },
    ))?;
    Ok(())
}

struct HogpInner {
    hid_provider: GattServiceProvider,
    battery_provider: GattServiceProvider,
    kb_char: GattLocalCharacteristic,
    mouse_char: GattLocalCharacteristic,
    consumer_char: GattLocalCharacteristic,
    kb_state: Arc<Mutex<Vec<u8>>>,
    mouse_state: Arc<Mutex<Vec<u8>>>,
    consumer_state: Arc<Mutex<Vec<u8>>>,
    _kb_out_char: GattLocalCharacteristic,
}

pub struct WindowsBleHid {
    supported: bool,
    advertising: Arc<AtomicBool>,
    inner: Mutex<Option<HogpInner>>,
}

impl WindowsBleHid {
    pub fn new() -> Result<Self> {
        let supported = Self::check_adapter_support();
        Ok(Self {
            supported,
            advertising: Arc::new(AtomicBool::new(false)),
            inner: Mutex::new(None),
        })
    }

    pub fn check_adapter_support() -> bool {
        let Ok(op) = BluetoothAdapter::GetDefaultAsync() else {
            return false;
        };
        let Ok(adapter) = op.get() else {
            return false;
        };
        let le = adapter.IsLowEnergySupported().unwrap_or(false);
        let periph = adapter.IsPeripheralRoleSupported().unwrap_or(false);
        info!(le, periph, "Bluetooth adapter BLE peripheral capability");
        le && periph
    }

    fn build_hogp_inner() -> Result<HogpInner> {
        // 1. Battery Service (0x180F) — required/expected by iOS HOGP
        // Note: Do NOT create 0x180A Device Info Service; Windows reserves it (DisabledByPolicy).
        let bat_res: GattServiceProviderResult =
            GattServiceProvider::CreateAsync(UUID_SVC_BATTERY)?.get()?;
        let battery_provider = bat_res
            .ServiceProvider()
            .context("Battery GattServiceProvider missing")?;
        let bat_svc = battery_provider.Service()?;
        let bat_params = GattLocalCharacteristicParameters::new()?;
        bat_params.SetCharacteristicProperties(GattCharacteristicProperties::Read)?;
        bat_params.SetReadProtectionLevel(GattProtectionLevel::Plain)?;
        let bat_char = bat_svc
            .CreateCharacteristicAsync(UUID_CHAR_BATTERY_LEVEL, &bat_params)?
            .get()?
            .Characteristic()?;
        attach_static_read(&bat_char, vec![100u8])?;

        // 2. HID Service (0x1812)
        let hid_res: GattServiceProviderResult =
            GattServiceProvider::CreateAsync(UUID_SVC_HID)?.get()?;
        let hid_provider = hid_res
            .ServiceProvider()
            .context("HID GattServiceProvider missing")?;
        let hid_svc = hid_provider.Service()?;

        // 0x2A4A HID Information: bcdHID=0x0111, bCountryCode=0x00, Flags=0x02 (NormallyConnectable)
        let info_params = GattLocalCharacteristicParameters::new()?;
        info_params.SetCharacteristicProperties(GattCharacteristicProperties::Read)?;
        info_params.SetReadProtectionLevel(GattProtectionLevel::Plain)?;
        let info_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_HID_INFO, &info_params)?
            .get()?
            .Characteristic()?;
        attach_static_read(&info_char, vec![0x11, 0x01, 0x00, 0x02])?;

        // 0x2A4E Protocol Mode: Report Mode (0x01)
        let proto_params = GattLocalCharacteristicParameters::new()?;
        proto_params.SetCharacteristicProperties(
            GattCharacteristicProperties::Read
                | GattCharacteristicProperties::WriteWithoutResponse,
        )?;
        proto_params.SetReadProtectionLevel(GattProtectionLevel::Plain)?;
        let proto_mode = Arc::new(Mutex::new(vec![0x01u8]));
        let proto_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_PROTOCOL_MODE, &proto_params)?
            .get()?
            .Characteristic()?;
        attach_dynamic_read(&proto_char, Arc::clone(&proto_mode))?;
        proto_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let _ = req.Value()?;
                    let _ = req.Respond();
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;

        // 0x2A4C HID Control Point
        let cp_params = GattLocalCharacteristicParameters::new()?;
        cp_params
            .SetCharacteristicProperties(GattCharacteristicProperties::WriteWithoutResponse)?;
        let cp_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_HID_CONTROL_POINT, &cp_params)?
            .get()?
            .Characteristic()?;
        cp_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let _ = req.Respond();
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;

        // 0x2A4B Report Map (served via ReadRequested for EncryptionRequired compatibility)
        let map_params = GattLocalCharacteristicParameters::new()?;
        map_params.SetCharacteristicProperties(GattCharacteristicProperties::Read)?;
        map_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let map_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_REPORT_MAP, &map_params)?
            .get()?
            .Characteristic()?;
        attach_static_read(&map_char, HID_REPORT_MAP.to_vec())?;

        // Helper for Input Report characteristics (0x2A4D) + 0x2908 descriptor
        let create_input_report = |report_id: u8, init_len: usize| -> Result<(GattLocalCharacteristic, Arc<Mutex<Vec<u8>>>)> {
            let rp = GattLocalCharacteristicParameters::new()?;
            rp.SetCharacteristicProperties(
                GattCharacteristicProperties::Read | GattCharacteristicProperties::Notify,
            )?;
            rp.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
            let ch = hid_svc
                .CreateCharacteristicAsync(UUID_CHAR_REPORT, &rp)?
                .get()?
                .Characteristic()?;
            let state = Arc::new(Mutex::new(vec![0u8; init_len]));
            attach_dynamic_read(&ch, Arc::clone(&state))?;
            attach_report_ref_descriptor(&ch, report_id, 0x01)?;
            ch.SubscribedClientsChanged(&TypedEventHandler::<
                GattLocalCharacteristic,
                IInspectable,
            >::new(move |sender, _| {
                if let Some(c) = sender {
                    let count = c.SubscribedClients().map(|v| v.Size().unwrap_or(0)).unwrap_or(0);
                    debug!(report_id, count, "BLE HID subscribed clients changed");
                }
                Ok(())
            }))?;
            Ok((ch, state))
        };

        let (kb_char, kb_state) = create_input_report(REPORT_ID_KEYBOARD, 8)?;
        let (mouse_char, mouse_state) = create_input_report(REPORT_ID_MOUSE, 4)?;
        let (consumer_char, consumer_state) = create_input_report(REPORT_ID_CONSUMER, 2)?;

        // Keyboard Output Report (LEDs, Report ID 1, Type 2) so iOS/iPadOS writes succeed cleanly
        let out_params = GattLocalCharacteristicParameters::new()?;
        out_params.SetCharacteristicProperties(
            GattCharacteristicProperties::Read
                | GattCharacteristicProperties::Write
                | GattCharacteristicProperties::WriteWithoutResponse,
        )?;
        out_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        out_params.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let kb_out_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_REPORT, &out_params)?
            .get()?
            .Characteristic()?;
        attach_static_read(&kb_out_char, vec![0u8])?;
        attach_report_ref_descriptor(&kb_out_char, REPORT_ID_KEYBOARD, 0x02)?;
        kb_out_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let _ = req.Respond();
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;

        Ok(HogpInner {
            hid_provider,
            battery_provider,
            kb_char,
            mouse_char,
            consumer_char,
            kb_state,
            mouse_state,
            consumer_state,
            _kb_out_char: kb_out_char,
        })
    }

    fn notify_char(
        charac: &GattLocalCharacteristic,
        state: &Arc<Mutex<Vec<u8>>>,
        bytes: &[u8],
    ) -> Result<()> {
        *state.lock() = bytes.to_vec();
        let clients = charac.SubscribedClients()?;
        if clients.Size()? == 0 {
            return Ok(());
        }
        let buf = bytes_to_ibuffer(bytes)?;
        let _ = charac.NotifyValueAsync(&buf);
        Ok(())
    }
}

impl Drop for WindowsBleHid {
    fn drop(&mut self) {
        self.stop();
    }
}

impl HidBackend for WindowsBleHid {
    fn status(&self) -> HidStatus {
        let guard = self.inner.lock();
        let connected_clients = guard
            .as_ref()
            .map(|inner| {
                let kb = inner
                    .kb_char
                    .SubscribedClients()
                    .and_then(|c| c.Size())
                    .unwrap_or(0) as usize;
                let ms = inner
                    .mouse_char
                    .SubscribedClients()
                    .and_then(|c| c.Size())
                    .unwrap_or(0) as usize;
                kb.max(ms)
            })
            .unwrap_or(0);
        HidStatus {
            supported: self.supported,
            advertising: self.advertising.load(Ordering::Relaxed),
            connected_clients,
        }
    }

    fn start(&self) -> Result<()> {
        if !self.supported {
            return Err(anyhow!("此電腦的藍牙介面卡不支援 BLE Peripheral 模式"));
        }
        if self.advertising.load(Ordering::Relaxed) {
            return Ok(());
        }

        let inner = Self::build_hogp_inner()?;

        let bat_adv = GattServiceProviderAdvertisingParameters::new()?;
        bat_adv.SetIsDiscoverable(false)?;
        bat_adv.SetIsConnectable(true)?;
        inner.battery_provider.StartAdvertisingWithParameters(&bat_adv)?;

        let hid_adv = GattServiceProviderAdvertisingParameters::new()?;
        hid_adv.SetIsDiscoverable(true)?;
        hid_adv.SetIsConnectable(true)?;
        inner.hid_provider.StartAdvertisingWithParameters(&hid_adv)?;

        *self.inner.lock() = Some(inner);
        self.advertising.store(true, Ordering::SeqCst);
        info!("Windows BLE HID (HOGP 0x1812) advertising started");
        Ok(())
    }

    fn stop(&self) {
        self.release_all();
        if let Some(inner) = self.inner.lock().take() {
            let _ = inner.hid_provider.StopAdvertising();
            let _ = inner.battery_provider.StopAdvertising();
            info!("Windows BLE HID advertising stopped");
        }
        self.advertising.store(false, Ordering::SeqCst);
    }

    fn send_keyboard(&self, modifiers: u8, keys: &[u8]) -> Result<()> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Ok(());
        };
        let report = encode_keyboard_report(modifiers, keys);
        Self::notify_char(&inner.kb_char, &inner.kb_state, &report)
    }

    fn send_mouse(&self, buttons: u8, mut dx: i32, mut dy: i32, wheel: i32) -> Result<()> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Ok(());
        };

        // Split large deltas across consecutive -127..127 reports so fast mouse flicks never clip
        let mut first = true;
        while first || dx != 0 || dy != 0 {
            first = false;
            let step_x = dx.clamp(-127, 127) as i8;
            let step_y = dy.clamp(-127, 127) as i8;
            let step_w = wheel.clamp(-127, 127) as i8;
            dx -= step_x as i32;
            dy -= step_y as i32;

            let report = encode_mouse_report(buttons, step_x, step_y, step_w);
            if let Err(e) = Self::notify_char(&inner.mouse_char, &inner.mouse_state, &report) {
                warn!("BLE mouse notify failed: {e}");
                break;
            }
            if dx == 0 && dy == 0 {
                break;
            }
        }
        Ok(())
    }

    fn send_consumer(&self, usage: u16) -> Result<()> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Ok(());
        };
        let press = encode_consumer_report(usage);
        Self::notify_char(&inner.consumer_char, &inner.consumer_state, &press)?;
        let release = encode_consumer_report(0);
        Self::notify_char(&inner.consumer_char, &inner.consumer_state, &release)
    }

    fn release_all(&self) {
        let _ = self.send_keyboard(0, &[]);
        let _ = self.send_mouse(0, 0, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ble_hid_initializes_and_advertises_on_this_host() {
        let hid = WindowsBleHid::new().expect("WindowsBleHid::new");
        assert!(
            hid.status().supported,
            "expected BLE Peripheral role to be supported on this Windows host"
        );
        hid.start()
            .expect("BLE HID HOGP StartAdvertisingWithParameters should succeed");
        assert!(hid.status().advertising);
        hid.stop();
        assert!(!hid.status().advertising);
    }
}
