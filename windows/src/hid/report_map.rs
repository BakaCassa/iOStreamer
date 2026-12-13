pub const REPORT_ID_KEYBOARD: u8 = 1;
pub const REPORT_ID_MOUSE: u8 = 2;
pub const REPORT_ID_CONSUMER: u8 = 3;

pub const CONSUMER_HOME: u16 = 0x0223;
pub const CONSUMER_BACK: u16 = 0x0224;
pub const CONSUMER_VOL_UP: u16 = 0x00E9;
pub const CONSUMER_VOL_DOWN: u16 = 0x00EA;
pub const CONSUMER_PLAY_PAUSE: u16 = 0x00CD;

/// Standard composite USB HID Report Descriptor for iOS / iPadOS (HOGP):
/// - Report ID 1: Boot-compatible 6-KRO Keyboard (8B input + 1B LED output)
/// - Report ID 2: 3-button Relative Mouse + 16-bit X/Y + 8-bit Wheel (6B input)
/// - Report ID 3: Consumer Control 16-bit usage (2B input: Home, Back, Volume, Media)
#[rustfmt::skip]
pub const HID_REPORT_MAP: &[u8] = &[
    // --- Report ID 1: Keyboard ---
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x06,       // Usage (Keyboard)
    0xA1, 0x01,       // Collection (Application)
    0x85, REPORT_ID_KEYBOARD,
    0x05, 0x07,       //   Usage Page (Key Codes)
    0x19, 0xE0,       //   Usage Minimum (224)
    0x29, 0xE7,       //   Usage Maximum (231)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x75, 0x01,       //   Report Size (1)
    0x95, 0x08,       //   Report Count (8)
    0x81, 0x02,       //   Input (Data, Variable, Absolute) - Modifiers
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x08,       //   Report Size (8)
    0x81, 0x01,       //   Input (Constant) - Reserved byte
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x01,       //   Logical Maximum (1)
    0x95, 0x05,       //   Report Count (5)
    0x75, 0x01,       //   Report Size (1)
    0x05, 0x08,       //   Usage Page (LEDs)
    0x19, 0x01,       //   Usage Minimum (1)
    0x29, 0x05,       //   Usage Maximum (5)
    0x91, 0x02,       //   Output (Data, Variable, Absolute) - LEDs
    0x95, 0x01,       //   Report Count (1)
    0x75, 0x03,       //   Report Size (3)
    0x91, 0x01,       //   Output (Constant) - LED padding
    0x95, 0x06,       //   Report Count (6)
    0x75, 0x08,       //   Report Size (8)
    0x15, 0x00,       //   Logical Minimum (0)
    0x25, 0x65,       //   Logical Maximum (101)
    0x05, 0x07,       //   Usage Page (Key Codes)
    0x19, 0x00,       //   Usage Minimum (0)
    0x29, 0x65,       //   Usage Maximum (101)
    0x81, 0x00,       //   Input (Data, Array) - 6 Keycodes
    0xC0,             // End Collection

    // --- Report ID 2: Mouse ---
    0x05, 0x01,       // Usage Page (Generic Desktop)
    0x09, 0x02,       // Usage (Mouse)
    0xA1, 0x01,       // Collection (Application)
    0x85, REPORT_ID_MOUSE,
    0x09, 0x01,       //   Usage (Pointer)
    0xA1, 0x00,       //   Collection (Physical)
    0x05, 0x09,       //     Usage Page (Buttons)
    0x19, 0x01,       //     Usage Minimum (Button 1)
    0x29, 0x03,       //     Usage Maximum (Button 3)
    0x15, 0x00,       //     Logical Minimum (0)
    0x25, 0x01,       //     Logical Maximum (1)
    0x95, 0x03,       //     Report Count (3)
    0x75, 0x01,       //     Report Size (1)
    0x81, 0x02,       //     Input (Data, Variable, Absolute)
    0x95, 0x01,       //     Report Count (1)
    0x75, 0x05,       //     Report Size (5)
    0x81, 0x01,       //     Input (Constant) - Padding
    0x05, 0x01,       //     Usage Page (Generic Desktop)
    0x09, 0x30,       //     Usage (X)
    0x09, 0x31,       //     Usage (Y)
    0x16, 0x01, 0x80, //     Logical Minimum (-32767)
    0x26, 0xFF, 0x7F, //     Logical Maximum (32767)
    0x75, 0x10,       //     Report Size (16)
    0x95, 0x02,       //     Report Count (2)
    0x81, 0x06,       //     Input (Data, Variable, Relative) - dx, dy
    0x09, 0x38,       //     Usage (Wheel)
    0x15, 0x81,       //     Logical Minimum (-127)
    0x25, 0x7F,       //     Logical Maximum (127)
    0x75, 0x08,       //     Report Size (8)
    0x95, 0x01,       //     Report Count (1)
    0x81, 0x06,       //     Input (Data, Variable, Relative) - wheel
    0xC0,             //   End Collection (Physical)
    0xC0,             // End Collection (Application)

    // --- Report ID 3: Consumer Control ---
    0x05, 0x0C,       // Usage Page (Consumer Devices)
    0x09, 0x01,       // Usage (Consumer Control)
    0xA1, 0x01,       // Collection (Application)
    0x85, REPORT_ID_CONSUMER,
    0x15, 0x00,       //   Logical Minimum (0)
    0x26, 0xFF, 0x03, //   Logical Maximum (1023)
    0x19, 0x00,       //   Usage Minimum (0)
    0x2A, 0xFF, 0x03, //   Usage Maximum (1023)
    0x75, 0x10,       //   Report Size (16)
    0x95, 0x01,       //   Report Count (1)
    0x81, 0x00,       //   Input (Data, Array)
    0xC0,             // End Collection
];

pub fn encode_keyboard_report(modifiers: u8, keys: &[u8]) -> [u8; 8] {
    let mut report = [0u8; 8];
    report[0] = modifiers;
    report[1] = 0;
    for (i, &k) in keys.iter().take(6).enumerate() {
        report[2 + i] = k;
    }
    report
}

pub fn encode_mouse_report(buttons: u8, dx: i16, dy: i16, wheel: i8) -> [u8; 6] {
    let x = dx.clamp(-32767, 32767).to_le_bytes();
    let y = dy.clamp(-32767, 32767).to_le_bytes();
    [buttons & 0x07, x[0], x[1], y[0], y[1], wheel as u8]
}

pub fn encode_consumer_report(usage: u16) -> [u8; 2] {
    usage.to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_map_has_balanced_collections() {
        let opens = HID_REPORT_MAP.windows(2).filter(|w| w[0] == 0xA1).count();
        let closes = HID_REPORT_MAP.iter().filter(|&&b| b == 0xC0).count();
        assert_eq!(opens, 4);
        assert_eq!(closes, 4);
    }

    #[test]
    fn encodes_keyboard_mouse_consumer_reports() {
        let kb = encode_keyboard_report(0x02, &[0x04, 0x05]);
        assert_eq!(kb, [0x02, 0x00, 0x04, 0x05, 0, 0, 0, 0]);

        let ms = encode_mouse_report(0x01, -10, 300, -1);
        assert_eq!(ms, [0x01, 0xF6, 0xFF, 0x2C, 0x01, 0xFF]);

        let cc = encode_consumer_report(CONSUMER_HOME);
        assert_eq!(cc, [0x23, 0x02]);
    }
}
