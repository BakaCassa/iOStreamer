use super::report_map::{
    encode_consumer_report, encode_keyboard_report, encode_mouse_report, HID_REPORT_MAP,
    REPORT_ID_CONSUMER, REPORT_ID_KEYBOARD, REPORT_ID_MOUSE,
};
use super::{HidBackend, HidStatus};
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{info, warn};
use windows::core::{IInspectable, GUID};
use windows::Devices::Bluetooth::BluetoothAdapter;
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicProperties, GattLocalCharacteristic, GattLocalCharacteristicParameters,
    GattLocalDescriptor, GattLocalDescriptorParameters, GattProtectionLevel,
    GattReadRequestedEventArgs, GattServiceProvider, GattServiceProviderAdvertisementStatus,
    GattServiceProviderAdvertisementStatusChangedEventArgs, GattServiceProviderAdvertisingParameters,
    GattServiceProviderResult, GattWriteOption, GattWriteRequestedEventArgs,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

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

fn read_ibuffer_bytes(buf: &IBuffer) -> Vec<u8> {
    let Ok(len) = buf.Length() else {
        return Vec::new();
    };
    if len == 0 {
        return Vec::new();
    }
    let Ok(reader) = DataReader::FromBuffer(buf) else {
        return Vec::new();
    };
    let mut out = vec![0u8; len as usize];
    if reader.ReadBytes(&mut out).is_ok() {
        out
    } else {
        Vec::new()
    }
}

fn attach_static_read(
    label: &'static str,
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
            info!(characteristic = label, bytes = data.len(), "BLE HID read requested");
            let buf = bytes_to_ibuffer(&data)?;
            req.RespondWithValue(&buf)?;
            deferral.Complete()?;
        }
        Ok(())
    }))?;
    Ok(())
}

fn attach_dynamic_read(
    label: &'static str,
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
            info!(
                characteristic = label,
                bytes = snapshot.len(),
                "BLE HID read requested"
            );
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
) -> Result<GattLocalDescriptor> {
    let desc_params = GattLocalDescriptorParameters::new()?;
    desc_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
    let static_buf = bytes_to_ibuffer(&[report_id, report_type])?;
    desc_params.SetStaticValue(&static_buf)?;
    let desc = charac
        .CreateDescriptorAsync(UUID_DESC_REPORT_REF, &desc_params)?
        .get()?;
    let descriptor = desc
        .Descriptor()
        .context("CreateDescriptorAsync returned no Descriptor")?;
    Ok(descriptor)
}

struct HogpInner {
    hid_provider: GattServiceProvider,
    _battery_provider: GattServiceProvider,
    kb_char: GattLocalCharacteristic,
    mouse_char: GattLocalCharacteristic,
    consumer_char: GattLocalCharacteristic,
    kb_state: Arc<Mutex<Vec<u8>>>,
    mouse_state: Arc<Mutex<Vec<u8>>>,
    consumer_state: Arc<Mutex<Vec<u8>>>,
    _keep_chars: Vec<GattLocalCharacteristic>,
    _keep_descs: Vec<GattLocalDescriptor>,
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
        let mut keep_chars = Vec::new();
        let mut keep_descs = Vec::new();

        // 1. HID Service (0x1812)
        // Note: Do NOT create 0x180A Device Info Service; Windows reserves it (DisabledByPolicy).
        let hid_res: GattServiceProviderResult =
            GattServiceProvider::CreateAsync(UUID_SVC_HID)?.get()?;
        let hid_provider = hid_res
            .ServiceProvider()
            .context("HID GattServiceProvider missing")?;
        let hid_svc = hid_provider.Service()?;

        hid_provider.AdvertisementStatusChanged(&TypedEventHandler::<
            GattServiceProvider,
            GattServiceProviderAdvertisementStatusChangedEventArgs,
        >::new(move |_sender, args| {
            if let Some(args) = args {
                let status = args.Status()?;
                let err = args.Error()?;
                if status == GattServiceProviderAdvertisementStatus::Aborted {
                    warn!(?status, ?err, "BLE HID advertisement status changed");
                } else {
                    info!(?status, ?err, "BLE HID advertisement status changed");
                }
            }
            Ok(())
        }))?;

        // 0x2A4A HID Information: bcdHID=0x0111, bCountryCode=0x00, Flags=0x03 (RemoteWake | NormallyConnectable)
        let info_params = GattLocalCharacteristicParameters::new()?;
        info_params.SetCharacteristicProperties(GattCharacteristicProperties::Read)?;
        info_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let info_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_HID_INFO, &info_params)?
            .get()?
            .Characteristic()?;
        attach_static_read("HID Info (0x2A4A)", &info_char, vec![0x11, 0x01, 0x00, 0x03])?;
        keep_chars.push(info_char);

        // 0x2A4B Report Map
        let map_params = GattLocalCharacteristicParameters::new()?;
        map_params.SetCharacteristicProperties(GattCharacteristicProperties::Read)?;
        map_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let map_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_REPORT_MAP, &map_params)?
            .get()?
            .Characteristic()?;
        attach_static_read("Report Map (0x2A4B)", &map_char, HID_REPORT_MAP.to_vec())?;
        keep_chars.push(map_char);

        // 0x2A4C HID Control Point
        let cp_params = GattLocalCharacteristicParameters::new()?;
        cp_params
            .SetCharacteristicProperties(GattCharacteristicProperties::WriteWithoutResponse)?;
        cp_params.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let cp_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_HID_CONTROL_POINT, &cp_params)?
            .get()?
            .Characteristic()?;
        cp_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let val = req.Value().ok().map(|b| read_ibuffer_bytes(&b)).unwrap_or_default();
                    info!(?val, "BLE HID Control Point write");
                    if req.Option()? == GattWriteOption::WriteWithResponse {
                        let _ = req.Respond();
                    }
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;
        keep_chars.push(cp_char);

        // 0x2A4E Protocol Mode: Report Mode (0x01)
        let proto_params = GattLocalCharacteristicParameters::new()?;
        proto_params.SetCharacteristicProperties(
            GattCharacteristicProperties::Read
                | GattCharacteristicProperties::WriteWithoutResponse,
        )?;
        proto_params.SetReadProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        proto_params.SetWriteProtectionLevel(GattProtectionLevel::EncryptionRequired)?;
        let proto_mode = Arc::new(Mutex::new(vec![0x01u8]));
        let proto_char = hid_svc
            .CreateCharacteristicAsync(UUID_CHAR_PROTOCOL_MODE, &proto_params)?
            .get()?
            .Characteristic()?;
        attach_dynamic_read(
            "Protocol Mode (0x2A4E)",
            &proto_char,
            Arc::clone(&proto_mode),
        )?;
        let proto_mode_w = Arc::clone(&proto_mode);
        proto_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let val = req.Value().ok().map(|b| read_ibuffer_bytes(&b)).unwrap_or_default();
                    if let Some(&mode) = val.first() {
                        *proto_mode_w.lock() = vec![mode];
                        info!(mode, "BLE HID Protocol Mode updated");
                    }
                    if req.Option()? == GattWriteOption::WriteWithResponse {
                        let _ = req.Respond();
                    }
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;
        keep_chars.push(proto_char);

        // Helper for Input Report characteristics (0x2A4D) + 0x2908 descriptor
        let mut create_input_report = |label: &'static str,
                                       report_id: u8,
                                       init_len: usize|
         -> Result<(GattLocalCharacteristic, Arc<Mutex<Vec<u8>>>)> {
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
            attach_dynamic_read(label, &ch, Arc::clone(&state))?;
            let desc = attach_report_ref_descriptor(&ch, report_id, 0x01)?;
            keep_descs.push(desc);
            ch.SubscribedClientsChanged(&TypedEventHandler::<
                GattLocalCharacteristic,
                IInspectable,
            >::new(move |sender, _| {
                if let Some(c) = sender {
                    if let Ok(clients) = c.SubscribedClients() {
                        let count = clients.Size().unwrap_or(0);
                        let mut peer_ids = Vec::new();
                        for idx in 0..count {
                            if let Ok(client) = clients.GetAt(idx) {
                                if let Ok(sess) = client.Session() {
                                    if let Ok(dev) = sess.DeviceId() {
                                        if let Ok(id) = dev.Id() {
                                            peer_ids.push(id.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        info!(
                            report = label,
                            report_id,
                            count,
                            ?peer_ids,
                            "BLE HID subscribed clients changed"
                        );
                    }
                }
                Ok(())
            }))?;
            Ok((ch, state))
        };

        let (kb_char, kb_state) = create_input_report("Keyboard Input", REPORT_ID_KEYBOARD, 8)?;
        let (mouse_char, mouse_state) = create_input_report("Mouse Input", REPORT_ID_MOUSE, 6)?;
        let (consumer_char, consumer_state) =
            create_input_report("Consumer Input", REPORT_ID_CONSUMER, 2)?;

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
        attach_static_read("Keyboard LED Output", &kb_out_char, vec![0u8])?;
        let out_desc = attach_report_ref_descriptor(&kb_out_char, REPORT_ID_KEYBOARD, 0x02)?;
        keep_descs.push(out_desc);
        kb_out_char.WriteRequested(&TypedEventHandler::<_, GattWriteRequestedEventArgs>::new(
            move |_sender, args| {
                if let Some(args) = args {
                    let deferral = args.GetDeferral()?;
                    let req = args.GetRequestAsync()?.get()?;
                    let val = req.Value().ok().map(|b| read_ibuffer_bytes(&b)).unwrap_or_default();
                    info!(?val, "BLE HID Keyboard LED output write");
                    if req.Option()? == GattWriteOption::WriteWithResponse {
                        let _ = req.Respond();
                    }
                    deferral.Complete()?;
                }
                Ok(())
            },
        ))?;
        keep_chars.push(kb_out_char);

        // 2. Battery Service (0x180F) — present in local GATT DB without competing advertisement
        let bat_res: GattServiceProviderResult =
            GattServiceProvider::CreateAsync(UUID_SVC_BATTERY)?.get()?;
        let battery_provider = bat_res
            .ServiceProvider()
            .context("Battery GattServiceProvider missing")?;
        let bat_svc = battery_provider.Service()?;
        let bat_params = GattLocalCharacteristicParameters::new()?;
        bat_params.SetCharacteristicProperties(
            GattCharacteristicProperties::Read | GattCharacteristicProperties::Notify,
        )?;
        bat_params.SetReadProtectionLevel(GattProtectionLevel::Plain)?;
        let bat_char = bat_svc
            .CreateCharacteristicAsync(UUID_CHAR_BATTERY_LEVEL, &bat_params)?
            .get()?
            .Characteristic()?;
        attach_static_read("Battery Level (0x2A19)", &bat_char, vec![100u8])?;
        keep_chars.push(bat_char);

        Ok(HogpInner {
            hid_provider,
            _battery_provider: battery_provider,
            kb_char,
            mouse_char,
            consumer_char,
            kb_state,
            mouse_state,
            consumer_state,
            _keep_chars: keep_chars,
            _keep_descs: keep_descs,
        })
    }

    fn notify_char(
        label: &'static str,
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
        match charac.NotifyValueAsync(&buf) {
            Ok(_op) => Ok(()),
            Err(e) => {
                warn!(report = label, "BLE HID NotifyValueAsync failed: {e}");
                Err(e.into())
            }
        }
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
                let cc = inner
                    .consumer_char
                    .SubscribedClients()
                    .and_then(|c| c.Size())
                    .unwrap_or(0) as usize;
                kb.max(ms).max(cc)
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
        Self::notify_char("Keyboard", &inner.kb_char, &inner.kb_state, &report)
    }

    fn send_mouse(&self, buttons: u8, dx: i32, dy: i32, wheel: i32) -> Result<()> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Ok(());
        };

        let step_x = dx.clamp(-32767, 32767) as i16;
        let step_y = dy.clamp(-32767, 32767) as i16;
        let step_w = wheel.clamp(-127, 127) as i8;
        let report = encode_mouse_report(buttons, step_x, step_y, step_w);
        Self::notify_char("Mouse", &inner.mouse_char, &inner.mouse_state, &report)
    }

    fn send_consumer(&self, usage: u16) -> Result<()> {
        let guard = self.inner.lock();
        let Some(inner) = guard.as_ref() else {
            return Ok(());
        };
        let press = encode_consumer_report(usage);
        Self::notify_char("Consumer", &inner.consumer_char, &inner.consumer_state, &press)?;
        let release = encode_consumer_report(0);
        Self::notify_char(
            "Consumer",
            &inner.consumer_char,
            &inner.consumer_state,
            &release,
        )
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
