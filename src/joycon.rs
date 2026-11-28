//! The parts of the Switch controller protocol needed to read the battery, kept free of any
//! Windows code so they can be unit-tested anywhere.
//!
//! Every full input report (0x21 / 0x30 / 0x31 …) carries the controller's own battery level in
//! byte 2. That only has five steps, so we also ask for the battery voltage with subcommand 0x50
//! and turn it into an approximate percentage.
//!
//! Protocol notes: <https://github.com/dekuNukem/Nintendo_Switch_Reverse_Engineering>

/// Warn when a controller drops below this (approximate) percentage.
pub const LOW_PERCENT: u8 = 10;
/// After a warning, wait until the battery is back above this (or charging) before warning again.
const RESET_PERCENT: u8 = 15;

pub const VENDOR_NINTENDO: u16 = 0x057E;
/// Joy-Con (L), Joy-Con (R) (also used by the NES controllers), Pro Controller, SNES, N64, Mega Drive.
pub const SWITCH_PRODUCTS: [u16; 6] = [0x2006, 0x2007, 0x2009, 0x2017, 0x2019, 0x201E];

pub const SUBCMD_DEVICE_INFO: u8 = 0x02;
pub const SUBCMD_VOLTAGE: u8 = 0x50;

/// Rumble data meaning "no rumble", sent with every subcommand.
const NEUTRAL_RUMBLE: [u8; 8] = [0x00, 0x01, 0x40, 0x40, 0x00, 0x01, 0x40, 0x40];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Empty,
    Critical,
    Low,
    Medium,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// The controller's own coarse reading.
    pub level: Option<Level>,
    pub charging: bool,
    /// Approximate charge from the battery voltage (not shown while charging, when it reads high).
    pub percent: Option<u8>,
}

/// Byte 2 of a full input report: high nibble = battery (bit 0 = charging, bits 1–3 = level 0–4).
pub fn parse_battery_byte(b: u8) -> (Option<Level>, bool) {
    let nibble = b >> 4;
    let level = match nibble >> 1 {
        0 => Some(Level::Empty),
        1 => Some(Level::Critical),
        2 => Some(Level::Low),
        3 => Some(Level::Medium),
        4 => Some(Level::Full),
        _ => None,
    };
    (level, nibble & 1 == 1)
}

/// The battery byte of an input report, if this report type has one (simple-HID 0x3F reports don't).
pub fn battery_byte(report: &[u8]) -> Option<u8> {
    match report.first()? {
        0x21 | 0x30 | 0x31 | 0x32 | 0x33 if report.len() > 2 => Some(report[2]),
        _ => None,
    }
}

/// Output report 0x01: packet counter, neutral rumble, subcommand and its arguments,
/// zero-padded to the device's output report length.
pub fn subcommand_packet(counter: u8, subcmd: u8, args: &[u8], report_len: usize) -> Option<Vec<u8>> {
    if report_len < 11 + args.len() {
        return None;
    }
    let mut out = vec![0u8; report_len];
    out[0] = 0x01;
    out[1] = counter & 0x0F;
    out[2..10].copy_from_slice(&NEUTRAL_RUMBLE);
    out[10] = subcmd;
    out[11..11 + args.len()].copy_from_slice(args);
    Some(out)
}

/// The reply data of a 0x21 report that answers `subcmd`, if this is one.
pub fn subcommand_reply(report: &[u8], subcmd: u8) -> Option<&[u8]> {
    if report.len() >= 15 && report[0] == 0x21 && report[13] & 0x80 != 0 && report[14] == subcmd {
        Some(&report[15..])
    } else {
        None
    }
}

/// Subcommand 0x50 reply: little-endian raw voltage (multiply by 2.5 for millivolts).
pub fn voltage_raw(reply: &[u8]) -> Option<u16> {
    let raw = u16::from_le_bytes([*reply.first()?, *reply.get(1)?]);
    // The controller reports 1320 (3.3 V, it switches off) to 1680 (4.2 V, full). Anything far
    // outside that isn't a real reading (e.g. a third-party controller that ignores 0x50).
    (1200..=1800).contains(&raw).then_some(raw)
}

/// The coarse level the controller itself would report for a raw voltage.
fn level_for_raw(raw: u16) -> Level {
    match raw {
        0..=1319 => Level::Empty,
        1320..=1439 => Level::Critical,
        1440..=1503 => Level::Low,
        1504..=1559 => Level::Medium,
        _ => Level::Full,
    }
}

/// Typical single-cell Li-ion resting voltage (mV) → charge (%).
const CURVE: [(u32, u32); 21] = [
    (3300, 0),
    (3610, 5),
    (3690, 10),
    (3710, 15),
    (3730, 20),
    (3750, 25),
    (3770, 30),
    (3790, 35),
    (3800, 40),
    (3820, 45),
    (3840, 50),
    (3850, 55),
    (3870, 60),
    (3910, 65),
    (3950, 70),
    (3980, 75),
    (4020, 80),
    (4080, 85),
    (4110, 90),
    (4150, 95),
    (4200, 100),
];

/// Approximate charge percentage for a raw 0x50 voltage reading.
pub fn percent_from_raw(raw: u16) -> u8 {
    let mv = raw as u32 * 5 / 2;
    if mv <= CURVE[0].0 {
        return 0;
    }
    for w in CURVE.windows(2) {
        let ((v0, p0), (v1, p1)) = (w[0], w[1]);
        if mv < v1 {
            return (p0 + (mv - v0) * (p1 - p0) / (v1 - v0)) as u8;
        }
    }
    100
}

impl Battery {
    /// Combine the battery byte with an (already smoothed) voltage reading.
    pub fn new(battery_byte: u8, raw_voltage: Option<u16>) -> Option<Battery> {
        let (level, charging) = parse_battery_byte(battery_byte);
        let level = level?;
        // Only trust the voltage if it roughly agrees with the controller's own level.
        let percent = raw_voltage
            .filter(|_| !charging)
            .filter(|&raw| (level_for_raw(raw) as i32 - level as i32).abs() <= 1)
            .map(percent_from_raw);
        Some(Battery { level: Some(level), charging, percent })
    }

    pub fn is_low(&self) -> bool {
        if self.charging {
            return false;
        }
        match (self.percent, self.level) {
            (Some(p), _) => p < LOW_PERCENT,
            (None, Some(l)) => l <= Level::Critical,
            (None, None) => false,
        }
    }

    fn is_recovered(&self) -> bool {
        self.charging
            || match (self.percent, self.level) {
                (Some(p), _) => p >= RESET_PERCENT,
                (None, Some(l)) => l >= Level::Medium,
                (None, None) => false,
            }
    }

    /// Short text such as "~47%", "charging" or "low".
    pub fn short(&self) -> String {
        if self.charging {
            return "charging".into();
        }
        if let Some(p) = self.percent {
            return format!("~{p}%");
        }
        match self.level {
            Some(Level::Full) => "full",
            Some(Level::Medium) => "medium",
            Some(Level::Low) => "low",
            Some(Level::Critical) => "very low",
            Some(Level::Empty) => "empty",
            None => "unknown",
        }
        .into()
    }
}

/// Median of the last three voltage readings, so a brief dip (e.g. during rumble) doesn't count.
/// Restarts when the charging state changes, because the voltage jumps then.
#[derive(Default)]
pub struct Smoother {
    recent: Vec<u16>,
    charging: Option<bool>,
}

impl Smoother {
    pub fn push(&mut self, raw: u16, charging: bool) -> u16 {
        if self.charging != Some(charging) {
            self.recent.clear();
            self.charging = Some(charging);
        }
        self.recent.push(raw);
        if self.recent.len() > 3 {
            self.recent.remove(0);
        }
        let mut sorted = self.recent.clone();
        sorted.sort_unstable();
        // 1 reading: itself; 2: the higher one (no alarm on a single low reading); 3: the median.
        sorted[sorted.len() / 2]
    }
}

/// Decides when to show the low-battery notification: once per discharge, re-armed after the
/// controller has been charged (or reads comfortably above the threshold again).
#[derive(Default)]
pub struct LowAlert {
    warned: bool,
}

impl LowAlert {
    /// Returns true when a notification should be shown now.
    pub fn update(&mut self, b: &Battery) -> bool {
        if b.is_recovered() {
            self.warned = false;
        } else if b.is_low() && !self.warned {
            self.warned = true;
            return true;
        }
        false
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn plausible_mac(mac: &str) -> bool {
    mac.len() == 12 && mac.chars().any(|c| c != '0') && mac.chars().any(|c| c != 'F')
}

/// Subcommand 0x02 reply: bytes 4–9 are the controller's Bluetooth address, most significant first.
pub fn mac_from_device_info(reply: &[u8]) -> Option<String> {
    let mac = hex(reply.get(4..10)?);
    plausible_mac(&mac).then_some(mac)
}

/// Windows reports a Bluetooth HID device's address as its serial number (e.g. "98b6e9123456").
pub fn mac_from_serial(serial: &str) -> Option<String> {
    let s = serial.trim();
    if !s.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '-') {
        return None;
    }
    let mac = address_key(s);
    plausible_mac(&mac).then_some(mac)
}

/// "98:B6:E9:12:34:56" → "98B6E9123456", so addresses from different sources compare equal.
pub fn address_key(address: &str) -> String {
    address.chars().filter(|c| c.is_ascii_hexdigit()).map(|c| c.to_ascii_uppercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_byte_levels() {
        assert_eq!(parse_battery_byte(0x8E), (Some(Level::Full), false));
        assert_eq!(parse_battery_byte(0x90), (Some(Level::Full), true));
        assert_eq!(parse_battery_byte(0x60), (Some(Level::Medium), false));
        assert_eq!(parse_battery_byte(0x41), (Some(Level::Low), false));
        assert_eq!(parse_battery_byte(0x20), (Some(Level::Critical), false));
        assert_eq!(parse_battery_byte(0x00), (Some(Level::Empty), false));
        assert_eq!(parse_battery_byte(0xA0).0, None);
    }

    #[test]
    fn battery_byte_only_from_full_reports() {
        assert_eq!(battery_byte(&[0x30, 0x12, 0x8E, 0, 0]), Some(0x8E));
        assert_eq!(battery_byte(&[0x21, 0x12, 0x40]), Some(0x40));
        assert_eq!(battery_byte(&[0x3F, 0x00, 0x00, 0x08]), None);
        assert_eq!(battery_byte(&[0x30, 0x12]), None);
        assert_eq!(battery_byte(&[]), None);
    }

    #[test]
    fn packet_layout() {
        let p = subcommand_packet(0x13, SUBCMD_VOLTAGE, &[], 49).unwrap();
        assert_eq!(p.len(), 49);
        assert_eq!(&p[..11], &[0x01, 0x03, 0x00, 0x01, 0x40, 0x40, 0x00, 0x01, 0x40, 0x40, 0x50]);
        assert!(p[11..].iter().all(|&b| b == 0));
        let p = subcommand_packet(0, 0x03, &[0x30], 12).unwrap();
        assert_eq!(p[11], 0x30);
        assert!(subcommand_packet(0, 0x03, &[0x30], 11).is_none());
    }

    fn reply(ack: u8, id: u8, data: &[u8]) -> Vec<u8> {
        let mut r = vec![0x21, 0x55, 0x8E, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, ack, id];
        r.extend_from_slice(data);
        r.resize(49, 0);
        r
    }

    #[test]
    fn subcommand_replies() {
        let r = reply(0xD0, 0x50, &[0x00, 0x06]);
        let data = subcommand_reply(&r, 0x50).unwrap();
        assert_eq!(voltage_raw(data), Some(0x0600));
        assert!(subcommand_reply(&r, 0x02).is_none());
        // NACK
        assert!(subcommand_reply(&reply(0x00, 0x50, &[0, 6]), 0x50).is_none());
        // Standard report, not a reply
        let mut r30 = r.clone();
        r30[0] = 0x30;
        assert!(subcommand_reply(&r30, 0x50).is_none());
    }

    #[test]
    fn voltage_sanity() {
        assert_eq!(voltage_raw(&[0x28, 0x05]), Some(1320));
        assert_eq!(voltage_raw(&[0x90, 0x06]), Some(1680));
        assert_eq!(voltage_raw(&[0x00, 0x00]), None);
        assert_eq!(voltage_raw(&[0xFF, 0xFF]), None);
        assert_eq!(voltage_raw(&[0x10]), None);
    }

    #[test]
    fn percent_curve() {
        assert_eq!(percent_from_raw(1320), 0); // 3.30 V – controller switches off
        assert_eq!(percent_from_raw(1680), 100); // 4.20 V – full
        assert_eq!(percent_from_raw(1700), 100);
        assert_eq!(percent_from_raw(1250), 0);
        assert_eq!(percent_from_raw(1476), 10); // 3.69 V
        assert_eq!(percent_from_raw(1475), 9);
        assert_eq!(percent_from_raw(1536), 50); // 3.84 V
        // Monotonic over the whole range.
        let mut last = 0;
        for raw in 1300..=1700 {
            let p = percent_from_raw(raw);
            assert!(p >= last, "not monotonic at {raw}");
            last = p;
        }
    }

    #[test]
    fn battery_combines_level_and_voltage() {
        let b = Battery::new(0x60, Some(1536)).unwrap();
        assert_eq!(b, Battery { level: Some(Level::Medium), charging: false, percent: Some(50) });
        assert_eq!(b.short(), "~50%");
        assert!(!b.is_low());

        let low = Battery::new(0x40, Some(1460)).unwrap();
        assert_eq!(low.percent, Some(7));
        assert!(low.is_low());

        // Charging: the voltage reads high, so no percentage.
        let c = Battery::new(0x71, Some(1600)).unwrap();
        assert!(c.charging);
        assert_eq!(c.percent, None);
        assert_eq!(c.short(), "charging");
        assert!(!c.is_low());

        // Voltage that contradicts the controller's own level is ignored.
        let odd = Battery::new(0x80, Some(1330)).unwrap();
        assert_eq!(odd.percent, None);
        assert_eq!(odd.short(), "full");

        // Level only.
        let crit = Battery::new(0x20, None).unwrap();
        assert!(crit.is_low());
        assert_eq!(crit.short(), "very low");
        assert!(!Battery::new(0x40, None).unwrap().is_low());

        assert!(Battery::new(0xA0, Some(1500)).is_none());
    }

    #[test]
    fn smoother_ignores_single_dips() {
        let mut s = Smoother::default();
        assert_eq!(s.push(1500, false), 1500);
        assert_eq!(s.push(1440, false), 1500); // one low reading: keep the higher
        assert_eq!(s.push(1498, false), 1498); // median of three
        assert_eq!(s.push(1470, false), 1470);
        assert_eq!(s.push(1468, false), 1470);
        // Plugging in restarts the history.
        assert_eq!(s.push(1600, true), 1600);
    }

    #[test]
    fn alert_once_per_discharge() {
        let at = |p: u8| Battery { level: Some(Level::Low), charging: false, percent: Some(p) };
        let mut a = LowAlert::default();
        assert!(!a.update(&at(40)));
        assert!(!a.update(&at(10)));
        assert!(a.update(&at(9)));
        assert!(!a.update(&at(8)));
        assert!(!a.update(&at(12))); // wobble above the line doesn't re-arm it
        assert!(!a.update(&at(7)));
        // Charged → warns again next time it runs low.
        assert!(!a.update(&Battery { level: Some(Level::Medium), charging: true, percent: None }));
        assert!(a.update(&at(5)));
        assert!(!a.update(&at(16)));
        assert!(a.update(&at(9)));
    }

    #[test]
    fn mac_addresses() {
        let r = reply(0x82, 0x02, &[0x03, 0x48, 0x03, 0x02, 0x98, 0xB6, 0xE9, 0x12, 0x34, 0x56, 0x01, 0x01]);
        let data = subcommand_reply(&r, SUBCMD_DEVICE_INFO).unwrap();
        assert_eq!(mac_from_device_info(data).as_deref(), Some("98B6E9123456"));
        assert_eq!(mac_from_device_info(&[0; 10]), None);
        assert_eq!(mac_from_device_info(&[1, 2, 3]), None);

        assert_eq!(mac_from_serial("98b6e9123456").as_deref(), Some("98B6E9123456"));
        assert_eq!(mac_from_serial("98:b6:e9:12:34:56").as_deref(), Some("98B6E9123456"));
        assert_eq!(mac_from_serial("000000000001"), Some("000000000001".into()));
        assert_eq!(mac_from_serial("000000000000"), None);
        assert_eq!(mac_from_serial("Pro Controller"), None);
        assert_eq!(mac_from_serial(""), None);

        assert_eq!(address_key("98:B6:e9:12:34:56"), "98B6E9123456");
    }
}
