//! Reads the battery of connected Switch controllers through their HID interface.
//!
//! Every few seconds the list of HID devices is checked for Nintendo controllers. About once a
//! minute each one is opened briefly and sent subcommand 0x50 ("read battery voltage"). The reply,
//! together with the battery byte every full input report carries, becomes an `Event::Battery`
//! keyed by the controller's Bluetooth address, so the UI can match it to the row in the list.
//! The query doesn't change the controller's input mode, so games and Steam keep working as before.

use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{GUID, HSTRING, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW, CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
    CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FlushQueue, HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetHidGuid, HidD_GetPreparsedData,
    HidD_GetSerialNumberString, HidP_GetCaps, HIDD_ATTRIBUTES, HIDP_CAPS, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};

use crate::bt::{Event, Tx};
use crate::joycon::{self, Battery, Smoother};

/// How often to look for newly connected controllers.
const SCAN_EVERY: Duration = Duration::from_secs(5);
/// How often to re-read each controller's battery.
const POLL_EVERY: Duration = Duration::from_secs(60);
/// After this many failed reads in a row, stop showing the old value.
const MAX_FAILURES: u32 = 3;

pub fn spawn(tx: Tx) {
    let _ = thread::Builder::new().name("battery".into()).spawn(move || run(tx));
}

struct Controller {
    mac: Option<String>,
    next_poll: Instant,
    smoother: Smoother,
    last: Option<Battery>,
    failures: u32,
}

fn run(tx: Tx) {
    let guid = unsafe { HidD_GetHidGuid() };
    let mut controllers: HashMap<String, Controller> = HashMap::new();
    let mut not_switch: HashSet<String> = HashSet::new();
    let mut counter = 0u8;
    loop {
        let paths = hid_paths(&guid);
        controllers.retain(|path, c| {
            let still_there = paths.contains(path);
            if !still_there {
                if let Some(mac) = c.mac.take() {
                    tx.send(Event::Battery { mac, battery: None });
                }
            }
            still_there
        });
        not_switch.retain(|p| paths.contains(p));

        for path in &paths {
            if not_switch.contains(path) {
                continue;
            }
            if !controllers.contains_key(path) {
                match is_switch_controller(path) {
                    Some(true) => {
                        let c = Controller {
                            mac: None,
                            next_poll: Instant::now(),
                            smoother: Smoother::default(),
                            last: None,
                            failures: 0,
                        };
                        controllers.insert(path.clone(), c);
                    }
                    Some(false) => {
                        not_switch.insert(path.clone());
                        continue;
                    }
                    None => continue, // couldn't open it right now; try again next scan
                }
            }
            if let Some(c) = controllers.get_mut(path) {
                if Instant::now() >= c.next_poll {
                    poll(path, c, &mut counter, &tx);
                }
            }
        }
        thread::sleep(SCAN_EVERY);
    }
}

fn poll(path: &str, c: &mut Controller, counter: &mut u8, tx: &Tx) {
    let reading = Device::open(path).and_then(|dev| {
        if c.mac.is_none() {
            c.mac = dev.serial_mac().or_else(|| {
                dev.query(counter, joycon::SUBCMD_DEVICE_INFO).1.and_then(|d| joycon::mac_from_device_info(&d))
            });
        }
        // Two tries: Bluetooth occasionally drops a report.
        let mut byte = None;
        for _ in 0..2 {
            let (b, reply) = dev.query(counter, joycon::SUBCMD_VOLTAGE);
            byte = b.or(byte);
            if let (Some(b), Some(raw)) = (byte, reply.as_deref().and_then(joycon::voltage_raw)) {
                return Some((b, Some(raw)));
            }
        }
        byte.map(|b| (b, None))
    });

    let update = match (&c.mac, reading) {
        (Some(mac), Some((byte, raw))) => {
            let charging = joycon::parse_battery_byte(byte).1;
            let smoothed = raw.map(|r| c.smoother.push(r, charging));
            c.failures = 0;
            Battery::new(byte, smoothed).map(|b| (mac.clone(), Some(b)))
        }
        (mac, _) => {
            c.failures += 1;
            match mac {
                Some(mac) if c.failures >= MAX_FAILURES && c.last.is_some() => Some((mac.clone(), None)),
                _ => None,
            }
        }
    };
    if let Some((mac, battery)) = update {
        if battery != c.last {
            c.last = battery;
            tx.send(Event::Battery { mac, battery });
        }
    }
    // Until the first reading succeeds, retry soon (the controller may still be starting up).
    let wait = if c.last.is_none() && c.failures < MAX_FAILURES { SCAN_EVERY } else { POLL_EVERY };
    c.next_poll = Instant::now() + wait;
}

// ---------------------------------------------------------------------------------------------
// Win32 HID plumbing
// ---------------------------------------------------------------------------------------------

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(path: &str, access: u32) -> Option<Owned> {
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .ok()?;
    Some(Owned(h))
}

/// All HID device interface paths currently present.
fn hid_paths(guid: &GUID) -> HashSet<String> {
    for _ in 0..3 {
        let mut len = 0u32;
        let r = unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, guid, PCWSTR::null(), CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
        if r != CR_SUCCESS {
            break;
        }
        let mut buf = vec![0u16; len.max(1) as usize];
        let r = unsafe { CM_Get_Device_Interface_ListW(guid, PCWSTR::null(), &mut buf, CM_GET_DEVICE_INTERFACE_LIST_PRESENT) };
        if r == CR_SUCCESS {
            return buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect();
        }
        if r != CR_BUFFER_SMALL {
            break;
        }
    }
    HashSet::new()
}

/// Opens the device without read/write access, which works for any HID device, to read its ids.
fn is_switch_controller(path: &str) -> Option<bool> {
    let f = open(path, 0)?;
    let mut a = HIDD_ATTRIBUTES { Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32, ..Default::default() };
    if !unsafe { HidD_GetAttributes(f.0, &mut a) } {
        return None;
    }
    Some(a.VendorID == joycon::VENDOR_NINTENDO && joycon::SWITCH_PRODUCTS.contains(&a.ProductID))
}

struct Device {
    file: Owned,
    event: Owned,
    input_len: usize,
    output_len: usize,
}

impl Device {
    fn open(path: &str) -> Option<Device> {
        let file = open(path, GENERIC_READ.0 | GENERIC_WRITE.0)?;
        let mut pp = PHIDP_PREPARSED_DATA::default();
        if !unsafe { HidD_GetPreparsedData(file.0, &mut pp) } {
            return None;
        }
        let mut caps = HIDP_CAPS::default();
        let ok = unsafe { HidP_GetCaps(pp, &mut caps) }.is_ok();
        unsafe {
            let _ = HidD_FreePreparsedData(pp);
        }
        if !ok {
            return None;
        }
        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;
        Some(Device {
            file,
            event: Owned(event),
            input_len: caps.InputReportByteLength as usize,
            output_len: caps.OutputReportByteLength as usize,
        })
    }

    /// Windows reports a Bluetooth HID device's address as its serial number.
    fn serial_mac(&self) -> Option<String> {
        let mut buf = [0u16; 128];
        let ok = unsafe { HidD_GetSerialNumberString(self.file.0, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32) };
        if !ok {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        joycon::mac_from_serial(&String::from_utf16_lossy(&buf[..end]))
    }

    /// Sends a subcommand and waits briefly for its reply.
    /// Returns the battery byte seen in any full report, and the reply data if it came.
    fn query(&self, counter: &mut u8, subcmd: u8) -> (Option<u8>, Option<Vec<u8>>) {
        let Some(mut out) = joycon::subcommand_packet(*counter, subcmd, &[], self.output_len) else {
            return (None, None);
        };
        *counter = counter.wrapping_add(1);
        unsafe {
            let _ = HidD_FlushQueue(self.file.0);
        }
        if self.io(false, &mut out, 500).is_none() {
            return (None, None);
        }
        let mut byte = None;
        let mut buf = vec![0u8; self.input_len.max(64)];
        let deadline = Instant::now() + Duration::from_millis(700);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let Some(n) = self.io(true, &mut buf, left.as_millis().max(1) as u32) else { break };
            let report = &buf[..n.min(buf.len())];
            if let Some(b) = joycon::battery_byte(report) {
                byte = Some(b);
            }
            if let Some(data) = joycon::subcommand_reply(report, subcmd) {
                return (byte, Some(data.to_vec()));
            }
        }
        (byte, None)
    }

    /// One overlapped read or write with a timeout. Returns the number of bytes transferred.
    fn io(&self, read: bool, buf: &mut [u8], timeout_ms: u32) -> Option<usize> {
        let mut ov = OVERLAPPED { hEvent: self.event.0, ..Default::default() };
        let started = unsafe {
            if read {
                ReadFile(self.file.0, Some(buf), None, Some(&mut ov))
            } else {
                WriteFile(self.file.0, Some(buf), None, Some(&mut ov))
            }
        };
        if let Err(e) = started {
            if e.code() != ERROR_IO_PENDING.to_hresult() {
                return None;
            }
        }
        let mut n = 0u32;
        if unsafe { GetOverlappedResultEx(self.file.0, &ov, &mut n, timeout_ms, false) }.is_ok() {
            return Some(n as usize);
        }
        // Timed out (or failed): cancel, and wait for the cancel so `buf` and `ov` are free again.
        unsafe {
            let _ = CancelIoEx(self.file.0, Some(&ov));
            let _ = GetOverlappedResult(self.file.0, &ov, &mut n, true);
        }
        None
    }
}
