// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Bluetooth HID / HOGP (HID over GATT) binary parsers, OS battery fallback, and multi-transport
//! physical unit resolution (`WiredUsb > ProprietaryDongle > Bluetooth`).
//!
//! A modern peripheral (e.g. Razer Naga V2 Pro, Logitech G PRO X, Keychron Q1 Pro) can appear
//! simultaneously or sequentially over USB wired, a 2.4 GHz proprietary receiver, and Bluetooth
//! Classic/BLE HOGP. This module provides:
//! 1. Exact little-endian parsers for BLE GATT Device Information PnP ID (`0x2A50`), HIDS Report
//!    Reference (`0x2908`), and Battery Level (`0x2A19`).
//! 2. [`PhysicalUnitResolver`]: collapses multiple active transport links for the same physical
//!    device onto one canonical identity (`serial → bt_mac → pnp_id → os_unit_key`) and elects
//!    the highest-priority control link (`WiredUsb > ProprietaryDongle > Bluetooth`) while keeping
//!    secondary links on standby for seamless cable-unplug handoff.
//! 3. Zero-GATT Linux `/sys/class/power_supply` battery fallback reader for Bluetooth HID devices.

use crate::facet::BatteryInfo;
use std::collections::BTreeMap;
use std::path::Path;

// Standard Bluetooth SIG 16-bit GATT UUIDs (HOGP 1.0/1.2, HIDS 1.0/1.1, BAS 1.0/1.1, DIS 1.2).
pub const UUID_HID_SERVICE: u16 = 0x1812;
pub const UUID_HID_INFORMATION: u16 = 0x2A4A;
pub const UUID_REPORT_MAP: u16 = 0x2A4B;
pub const UUID_HID_CONTROL_POINT: u16 = 0x2A4C;
pub const UUID_REPORT: u16 = 0x2A4D;
pub const UUID_PROTOCOL_MODE: u16 = 0x2A4E;
pub const UUID_BATTERY_SERVICE: u16 = 0x180F;
pub const UUID_BATTERY_LEVEL: u16 = 0x2A19;
pub const UUID_DEVICE_INFO_SERVICE: u16 = 0x180A;
pub const UUID_PNP_ID: u16 = 0x2A50;
pub const UUID_REPORT_REFERENCE: u16 = 0x2908;

/// Vendor ID registry namespace encoded in byte 0 of DIS PnP ID (`0x2A50`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VendorIdSource {
    BluetoothSig, // 0x01
    UsbIf,        // 0x02
    Unknown(u8),
}

/// Bluetooth DIS PnP ID characteristic (`0x2A50`), exact 7-byte little-endian layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PnpId {
    pub vendor_id_source: VendorIdSource,
    pub vendor_id: u16,
    pub product_id: u16,
    pub product_version: u16,
}

impl PnpId {
    pub const WIRE_LEN: usize = 7;

    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::WIRE_LEN {
            return None;
        }
        let vendor_id_source = match bytes[0] {
            0x01 => VendorIdSource::BluetoothSig,
            0x02 => VendorIdSource::UsbIf,
            other => VendorIdSource::Unknown(other),
        };
        Some(Self {
            vendor_id_source,
            vendor_id: u16::from_le_bytes([bytes[1], bytes[2]]),
            product_id: u16::from_le_bytes([bytes[3], bytes[4]]),
            product_version: u16::from_le_bytes([bytes[5], bytes[6]]),
        })
    }
}

/// Report direction encoded in byte 1 of HIDS Report Reference Descriptor (`0x2908`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GattReportType {
    Input,        // 0x01
    Output,       // 0x02
    Feature,      // 0x03
    Reserved(u8),
}

/// HIDS Report Reference Descriptor (`0x2908`), exact 2-byte layout `[report_id, report_type]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReportReference {
    pub report_id: u8,
    pub report_type: GattReportType,
}

impl ReportReference {
    pub const WIRE_LEN: usize = 2;

    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::WIRE_LEN {
            return None;
        }
        let report_type = match bytes[1] {
            0x01 => GattReportType::Input,
            0x02 => GattReportType::Output,
            0x03 => GattReportType::Feature,
            other => GattReportType::Reserved(other),
        };
        Some(Self {
            report_id: bytes[0],
            report_type,
        })
    }
}

/// Bluetooth HIDS HID Information characteristic (`0x2A4A`), exact 4-byte little-endian layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HidInformation {
    pub bcd_hid: u16,
    pub country_code: u8,
    pub remote_wake: bool,
    pub normally_connectable: bool,
}

impl HidInformation {
    pub const WIRE_LEN: usize = 4;

    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::WIRE_LEN {
            return None;
        }
        let flags = bytes[3];
        Some(Self {
            bcd_hid: u16::from_le_bytes([bytes[0], bytes[1]]),
            country_code: bytes[2],
            remote_wake: (flags & 0x01) != 0,
            normally_connectable: (flags & 0x02) != 0,
        })
    }
}

/// Bluetooth HIDS Protocol Mode characteristic (`0x2A4E`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProtocolMode {
    Boot,   // 0x00
    Report, // 0x01
}

impl ProtocolMode {
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        match bytes {
            [0x00] => Some(Self::Boot),
            [0x01] => Some(Self::Report),
            _ => None,
        }
    }
}

/// Parse BLE Battery Level characteristic (`0x2A19`): 1 byte in `0..=100`.
#[must_use]
pub fn parse_battery_level(bytes: &[u8]) -> Option<u8> {
    match bytes {
        [pct] if *pct <= 100 => Some(*pct),
        _ => None,
    }
}

/// Link medium ranked by deterministic control-plane priority (lower = preferred).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TransportLinkKind {
    WiredUsb = 0,
    ProprietaryDongle = 1,
    Bluetooth = 2,
    Unknown = 3,
}

/// One active OS transport endpoint belonging to a physical peripheral.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportLink {
    pub kind: TransportLinkKind,
    pub os_unit_key: String,
    pub vid: u16,
    pub pid: u16,
    pub serial: Option<String>,
    pub bt_mac: Option<String>,
    pub pnp_id: Option<PnpId>,
    pub os_battery: Option<BatteryInfo>,
}

/// One resolved physical peripheral with its elected active link and standby links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUnit {
    pub canonical_key: String,
    pub active_link: TransportLink,
    pub standby_links: Vec<TransportLink>,
}

/// Multi-transport identity resolver: deduplicates Wired USB, 2.4 GHz Dongle, and Bluetooth links
/// onto one logical peripheral and elects `WiredUsb > ProprietaryDongle > Bluetooth`.
pub struct PhysicalUnitResolver;

impl PhysicalUnitResolver {
    /// Derive the strongest stable canonical key for `link`:
    /// 1. Non-placeholder normalized `serial` (`serial:<compact>`)
    /// 2. Normalized Bluetooth MAC (`bt:<aa:bb:cc:dd:ee:ff>`)
    /// 3. Fallback `os_unit_key` (`os:<key>`)
    #[must_use]
    pub fn canonical_key(link: &TransportLink) -> String {
        if let Some(serial) = link.serial.as_deref().and_then(normalize_serial) {
            return format!("serial:{serial}");
        }
        if let Some(mac) = link.bt_mac.as_deref().and_then(normalize_mac) {
            return format!("bt:{mac}");
        }
        // Do not collapse on bare `pnp_id` alone (identical models share the same PnP ID);
        // fall back to `os_unit_key` so two identical serial-less devices stay distinct.
        format!("os:{}", link.os_unit_key)
    }

    /// Group all active `links` into transitive physical-device equivalence classes (joining links
    /// that share a normalized `serial` or `bt_mac`, or identical `os_unit_key` when neither is
    /// present) and elect the highest-priority active control link per device
    /// (`WiredUsb > ProprietaryDongle > Bluetooth`).
    #[must_use]
    pub fn resolve(links: &[TransportLink]) -> Vec<ResolvedUnit> {
        if links.is_empty() {
            return Vec::new();
        }
        // Union-find over `0..links.len()` so A~C and C~B always yields A~B regardless of order.
        let mut parent: Vec<usize> = (0..links.len()).collect();
        fn find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        fn union(parent: &mut [usize], a: usize, b: usize) {
            let ra = find(parent, a);
            let rb = find(parent, b);
            if ra != rb {
                parent[rb] = ra;
            }
        }

        // Normalize each link's serial and Bluetooth MAC once, then borrow `&str` across
        // union-find maps and component election to eliminate redundant per-link allocations.
        let normalized: Vec<(Option<String>, Option<String>)> = links
            .iter()
            .map(|link| {
                (
                    link.serial.as_deref().and_then(normalize_serial),
                    link.bt_mac.as_deref().and_then(normalize_mac),
                )
            })
            .collect();

        let mut by_serial: BTreeMap<(u16, &str), usize> = BTreeMap::new();
        let mut by_mac: BTreeMap<&str, usize> = BTreeMap::new();
        let mut by_os: BTreeMap<(u16, &str), usize> = BTreeMap::new();

        for (i, (link, (serial, mac))) in links.iter().zip(&normalized).enumerate() {
            let mut has_strong = false;
            if let Some(s) = serial.as_deref() {
                has_strong = true;
                let key = (link.vid, s);
                if let Some(&prev) = by_serial.get(&key) {
                    union(&mut parent, prev, i);
                } else {
                    by_serial.insert(key, i);
                }
            }
            if let Some(m) = mac.as_deref() {
                has_strong = true;
                if let Some(&prev) = by_mac.get(m) {
                    union(&mut parent, prev, i);
                } else {
                    by_mac.insert(m, i);
                }
            }
            if !has_strong {
                let os_key = (link.vid, link.os_unit_key.as_str());
                if let Some(&prev) = by_os.get(&os_key) {
                    union(&mut parent, prev, i);
                } else {
                    by_os.insert(os_key, i);
                }
            }
        }

        let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for i in 0..links.len() {
            let root = find(&mut parent, i);
            components.entry(root).or_default().push(i);
        }

        // Elect one deterministic canonical key per component: strongest tier (`serial:` < `bt:` < `os:`),
        // then lexicographic order. When two distinct vendors share the same serial string, disambiguate
        // with the component's minimum VID (`serial:<vid:04x>:<serial>`) so they never re-merge.
        let comp_list: Vec<Vec<usize>> = components.into_values().collect();
        let mut serial_counts: BTreeMap<&str, usize> = BTreeMap::new();
        let comp_meta: Vec<(Option<&str>, Option<&str>, u16)> = comp_list
            .iter()
            .map(|idxs| {
                let best_serial = idxs
                    .iter()
                    .filter_map(|&i| normalized[i].0.as_deref())
                    .min();
                let best_mac = idxs
                    .iter()
                    .filter_map(|&i| normalized[i].1.as_deref())
                    .min();
                let min_vid = idxs.iter().map(|&i| links[i].vid).min().unwrap_or(0);
                if let Some(s) = best_serial {
                    *serial_counts.entry(s).or_insert(0) += 1;
                }
                (best_serial, best_mac, min_vid)
            })
            .collect();

        let mut groups: BTreeMap<String, Vec<TransportLink>> = BTreeMap::new();
        for (idxs, (best_serial, best_mac, min_vid)) in comp_list.into_iter().zip(comp_meta) {
            let canonical_key = if let Some(s) = best_serial {
                if serial_counts.get(s).copied().unwrap_or(0) > 1 {
                    format!("serial:{min_vid:04x}:{s}")
                } else {
                    format!("serial:{s}")
                }
            } else if let Some(m) = best_mac {
                format!("bt:{m}")
            } else {
                let best_os = idxs
                    .iter()
                    .map(|&i| links[i].os_unit_key.as_str())
                    .min()
                    .unwrap_or("");
                format!("os:{best_os}")
            };
            let members = groups.entry(canonical_key).or_default();
            for i in idxs {
                members.push(links[i].clone());
            }
        }

        let mut out = Vec::with_capacity(groups.len());
        for (canonical_key, mut members) in groups {
            members.sort_by(|a, b| {
                a.kind
                    .cmp(&b.kind)
                    .then_with(|| a.os_unit_key.cmp(&b.os_unit_key))
            });
            let active_link = members.remove(0);
            out.push(ResolvedUnit {
                canonical_key,
                active_link,
                standby_links: members,
            });
        }
        out
    }
}

pub(crate) fn normalize_serial(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 4 {
        return None;
    }
    let mut compact = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if c != '-' && c != '_' && c != ':' && !c.is_whitespace() {
            compact.push(c.to_ascii_lowercase());
        }
    }
    if compact.len() < 4 {
        return None;
    }
    let first = compact.as_bytes()[0];
    if compact.bytes().all(|b| b == first)
        || matches!(
            compact.as_str(),
            "none"
                | "null"
                | "n/a"
                | "na"
                | "default"
                | "defaultstring"
                | "unknown"
                | "invalid"
                | "placeholder"
                | "notspecified"
                | "notapplicable"
                | "tobefilledbyo.e.m."
                | "tobefilledbyoem"
                | "tobefilled"
                | "12345678"
                | "123456789"
                | "0123456789"
                | "1234567890"
                | "9876543210"
                | "2020"
                | "sn0001"
                | "v100"
                | "keychron"
                | "20240101"
                | "11223344"
                | "abcdefgh"
                | "a020190903"
        )
    {
        return None;
    }
    Some(compact)
}

/// Returns `true` when `(vid, pid)` is a known 2.4 GHz wireless USB receiver dongle (Logitech
/// Bolt/Unifying/Lightspeed, Razer HyperSpeed/HyperPolling, Corsair Slipstream, Keychron Link),
/// ensuring wired USB links strictly outrank 2.4 GHz dongles during identity deduplication.
#[must_use]
pub fn is_known_wireless_dongle(vid: u16, pid: u16) -> bool {
    if vid == crate::hidpp::HIDPP_VID && crate::hidpp::is_receiver_pid(pid) {
        return true;
    }
    match vid {
        // Razer HyperSpeed / HyperPolling / DualLink / Mouse Dock Pro wireless receivers
        0x1532 => matches!(pid, 0x008A | 0x00AA | 0x00B3 | 0x00A4 | 0x00B8 | 0x00C0),
        // Corsair Slipstream wireless dongles
        0x1B1C => matches!(pid, 0x1B7A | 0x1B94 | 0x1BA6 | 0x1BB3 | 0x1BC0),
        // Keychron / Lemokey 2.4 GHz Link dongles
        0x3434 => matches!(pid, 0xD030 | 0xD031),
        _ => false,
    }
}

fn normalize_mac(raw: &str) -> Option<String> {
    let mut hex = [0u8; 12];
    let mut len = 0usize;
    for b in raw.bytes() {
        if b.is_ascii_hexdigit() {
            if len == 12 {
                return None;
            }
            hex[len] = b.to_ascii_lowercase();
            len += 1;
        }
    }
    if len != 12 || hex.iter().all(|&b| b == b'0') || hex.iter().all(|&b| b == b'f') {
        return None;
    }
    let formatted = [
        hex[0], hex[1], b':', hex[2], hex[3], b':', hex[4], hex[5], b':', hex[6], hex[7], b':',
        hex[8], hex[9], b':', hex[10], hex[11],
    ];
    std::str::from_utf8(&formatted).ok().map(str::to_owned)
}

/// Read a Linux kernel `power_supply` directory (e.g. `/sys/class/power_supply/hid-*-battery`)
/// as a zero-GATT battery fallback for Bluetooth HID peripherals.
#[must_use]
pub fn read_power_supply_battery(dir: &Path) -> Option<BatteryInfo> {
    let cap_str = std::fs::read_to_string(dir.join("capacity")).ok()?;
    let pct: u8 = cap_str.trim().parse().ok()?;
    if pct > 100 {
        return None;
    }
    let charging = std::fs::read_to_string(dir.join("status"))
        .ok()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("charging"));
    let voltage_mv = std::fs::read_to_string(dir.join("voltage_now"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(|uv| uv / 1000)
        .filter(|&mv| (500..=6000).contains(&mv))
        .map(|mv| mv as u16);
    Some(BatteryInfo {
        percent: pct,
        charging,
        voltage_mv,
        source: "linux-power-supply",
    })
}


// ── OS HID Bus / Uevent / Power-Supply / Windows BTHLE Correlation ──────────────────────────

/// Linux `include/uapi/linux/input.h` bus type constants as exposed in `/sys/bus/hid/devices/*/uevent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HidBusType {
    Usb,
    Bluetooth,
    Virtual,
    I2c,
    Other(u16),
}

impl HidBusType {
    #[must_use]
    pub fn from_u16(raw: u16) -> Self {
        match raw {
            0x0003 => Self::Usb,
            0x0005 => Self::Bluetooth,
            0x0006 => Self::Virtual,
            0x0018 => Self::I2c,
            other => Self::Other(other),
        }
    }

    #[must_use]
    pub fn to_transport_kind(self) -> TransportLinkKind {
        match self {
            Self::Usb => TransportLinkKind::WiredUsb,
            Self::Bluetooth => TransportLinkKind::Bluetooth,
            Self::Virtual | Self::I2c | Self::Other(_) => TransportLinkKind::Unknown,
        }
    }
}

/// Parsed `/sys/bus/hid/devices/<bus>:<vid>:<pid>.<id>/uevent` record (`drivers/hid/hid-core.c`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxHidUevent {
    pub bus: HidBusType,
    pub vid: u16,
    pub pid: u16,
    pub name: String,
    pub phys: String,
    pub uniq: String,
}

/// Parse Linux `hid_uevent()` text (`HID_ID=%04X:%08X:%08X`, `HID_NAME`, `HID_PHYS`, `HID_UNIQ`).
#[must_use]
pub fn parse_hid_uevent(text: &str) -> Option<LinuxHidUevent> {
    let mut hid_id: Option<(HidBusType, u16, u16)> = None;
    let mut name = String::new();
    let mut phys = String::new();
    let mut uniq = String::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "HID_ID" => {
                let mut parts = v.trim().split(':');
                let bus = u16::from_str_radix(parts.next()?, 16).ok()?;
                let vid = u32::from_str_radix(parts.next()?, 16).ok()?;
                let pid = u32::from_str_radix(parts.next()?, 16).ok()?;
                hid_id = Some((HidBusType::from_u16(bus), vid as u16, pid as u16));
            }
            "HID_NAME" => name = v.trim().to_string(),
            "HID_PHYS" => phys = v.trim().to_string(),
            "HID_UNIQ" => uniq = v.trim().to_string(),
            _ => {}
        }
    }
    let (bus, vid, pid) = hid_id?;
    Some(LinuxHidUevent {
        bus,
        vid,
        pid,
        name,
        phys,
        uniq,
    })
}

/// Locate a matching Linux `/sys/class/power_supply/hid-<uniq>-battery*` directory for a
/// normalized `HID_UNIQ` (Bluetooth MAC or serial) and read its [`BatteryInfo`].
#[must_use]
pub fn find_power_supply_battery_for_uniq(
    power_supply_root: &std::path::Path,
    uniq: &str,
) -> Option<BatteryInfo> {
    let needle = uniq.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let needle_nocolon = needle.replace([':', '-'], "");
    let mut entries: Vec<_> = std::fs::read_dir(power_supply_root).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("hid-") && lower.contains("-battery") {
            let mid = lower
                .strip_prefix("hid-")
                .and_then(|s| s.split("-battery").next())
                .unwrap_or("");
            if mid == needle || mid.replace([':', '-'], "") == needle_nocolon {
                if let Some(info) = read_power_supply_battery(&entry.path()) {
                    return Some(info);
                }
            }
        } else if lower.starts_with("hidpp_battery_") {
            if let Ok(sn) = std::fs::read_to_string(entry.path().join("serial_number")) {
                let sn_norm = sn.trim().to_ascii_lowercase();
                if !sn_norm.is_empty()
                    && (sn_norm == needle || sn_norm.replace([':', '-'], "") == needle_nocolon)
                {
                    if let Some(info) = read_power_supply_battery(&entry.path()) {
                        return Some(info);
                    }
                }
            }
        }
    }
    None
}

/// Parse Windows BLE HOGP PnP instance ID:
/// `BTHLEDEVICE\{00001812-0000-1000-8000-00805F9B34FB}_DEV_VID&<2hex-src><4hex-vid>_PID&<4hex-pid>...`
/// Returns `(vendor_id_source, vid, pid)`.
/// Returns `true` if a Windows HID device path or PnP instance ID belongs to a Bluetooth
/// Classic (`BTHENUM`) or Bluetooth LE HOGP (`BTHLEDEVICE` / HIDS UUID `00001812-...`) device.
#[must_use]
pub fn is_windows_bluetooth_hid_path(path_or_instance: &str) -> bool {
    let upper = path_or_instance.to_ascii_uppercase();
    upper.contains("BTHLEDEVICE")
        || upper.contains("BTHENUM")
        || upper.contains("00001812-0000-1000-8000-00805F9B34FB")
        || upper.contains("00001124-0000-1000-8000-00805F9B34FB")
}

/// Extract a normalized `xx:xx:xx:xx:xx:xx` Bluetooth MAC address from a Windows HOGP or
/// classic `BTHENUM` HID device path or PnP instance ID.
///
/// Strips `{...}` GUID blocks first so the Bluetooth Base UUID suffix `00805f9b34fb` (12 hex
/// digits) is never misidentified as a device MAC.
#[must_use]
pub fn extract_windows_bt_mac(path_or_instance: &str) -> Option<String> {
    if !is_windows_bluetooth_hid_path(path_or_instance) {
        return None;
    }
    let mut stripped = String::with_capacity(path_or_instance.len());
    let mut in_braces = false;
    for ch in path_or_instance.chars() {
        match ch {
            '{' => in_braces = true,
            '}' => in_braces = false,
            _ if !in_braces => stripped.push(ch),
            _ => {}
        }
    }
    for segment in stripped.split(['#', '\\', '&']) {
        for token in segment.split('_') {
            if token.len() == 12 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                if let Some(mac) = normalize_mac(token) {
                    return Some(mac);
                }
            }
        }
    }
    None
}

pub fn parse_windows_bthle_instance_id(instance_id: &str) -> Option<(u8, u16, u16)> {
    let upper = instance_id.to_ascii_uppercase();
    if !is_windows_bluetooth_hid_path(&upper) {
        return None;
    }
    let vid_pos = upper.find("DEV_VID&")?;
    let vid_hex = upper.get(vid_pos + 8..vid_pos + 14)?;
    if !vid_hex.is_ascii() {
        return None;
    }
    if let Some(&b) = upper.as_bytes().get(vid_pos + 14) {
        if !matches!(b, b'_' | b'&' | b'\\' | b'#') {
            return None;
        }
    }
    let source = u8::from_str_radix(&vid_hex[0..2], 16).ok()?;
    let vid = u16::from_str_radix(&vid_hex[2..6], 16).ok()?;
    let rest = upper.get(vid_pos + 14..)?;
    let pid_pos = rest.find("_PID&")?;
    let pid_hex = rest.get(pid_pos + 5..pid_pos + 9)?;
    if !pid_hex.is_ascii() {
        return None;
    }
    if let Some(&b) = rest.as_bytes().get(pid_pos + 9) {
        if !matches!(b, b'_' | b'&' | b'\\' | b'#') {
            return None;
        }
    }
    let pid = u16::from_str_radix(pid_hex, 16).ok()?;
    Some((source, vid, pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pnp_id_report_reference_and_battery_level() {
        let pnp = PnpId::parse(&[0x02, 0x32, 0x15, 0xA7, 0x00, 0x01, 0x02]).unwrap();
        assert_eq!(pnp.vendor_id_source, VendorIdSource::UsbIf);
        assert_eq!(pnp.vendor_id, 0x1532);
        assert_eq!(pnp.product_id, 0x00A7);
        assert_eq!(pnp.product_version, 0x0201);
        assert!(PnpId::parse(&[0x02, 0x32]).is_none());

        let rref = ReportReference::parse(&[0x11, 0x01]).unwrap();
        assert_eq!(rref.report_id, 0x11);
        assert_eq!(rref.report_type, GattReportType::Input);
        assert!(ReportReference::parse(&[0x11]).is_none());

        assert_eq!(parse_battery_level(&[78]), Some(78));
        assert_eq!(parse_battery_level(&[101]), None);
    }

    #[test]
    fn resolver_elects_wired_over_dongle_over_bluetooth_and_separates_identical_bt_models() {
        let wired = TransportLink {
            kind: TransportLinkKind::WiredUsb,
            os_unit_key: "usb:1-2".into(),
            vid: 0x1532,
            pid: 0x00A7,
            serial: Some("RZ-2026-ALPHA".into()),
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        };
        let dongle = TransportLink {
            kind: TransportLinkKind::ProprietaryDongle,
            os_unit_key: "usb:1-4".into(),
            vid: 0x1532,
            pid: 0x00A8,
            serial: Some("rz-2026-alpha".into()),
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        };
        let bt = TransportLink {
            kind: TransportLinkKind::Bluetooth,
            os_unit_key: "uhid/0005:1532:00a7".into(),
            vid: 0x1532,
            pid: 0x00A7,
            serial: Some("RZ-2026-ALPHA".into()),
            bt_mac: Some("AA-BB-CC-DD-EE-01".into()),
            pnp_id: None,
            os_battery: Some(BatteryInfo {
                percent: 73,
                charging: false,
                voltage_mv: None,
                source: "bluez-battery1",
            }),
        };
        // Second identical BT mouse on the same adapter (distinct MAC, no serial) -> must NOT collide!
        let bt_second = TransportLink {
            kind: TransportLinkKind::Bluetooth,
            os_unit_key: "uhid/0005:1532:00a7".into(),
            vid: 0x1532,
            pid: 0x00A7,
            serial: Some("00000000".into()), // placeholder serial ignored
            bt_mac: Some("AA:BB:CC:DD:EE:02".into()),
            pnp_id: None,
            os_battery: None,
        };

        let units = PhysicalUnitResolver::resolve(&[bt.clone(), dongle.clone(), wired.clone(), bt_second]);
        assert_eq!(units.len(), 2);
        let alpha = units.iter().find(|u| u.canonical_key == "serial:rz2026alpha").unwrap();
        assert_eq!(alpha.active_link.kind, TransportLinkKind::WiredUsb);
        assert_eq!(alpha.standby_links.len(), 2);
        assert_eq!(alpha.standby_links[0].kind, TransportLinkKind::ProprietaryDongle);
        assert_eq!(alpha.standby_links[1].kind, TransportLinkKind::Bluetooth);

        // Unplug Wired -> Dongle seamlessly becomes active!
        let unplugged = PhysicalUnitResolver::resolve(&[bt, dongle]);
        assert_eq!(unplugged[0].active_link.kind, TransportLinkKind::ProprietaryDongle);
    }

    #[test]
    fn resolver_is_transitive_and_canonicalizes_serial_separators() {
        let a = TransportLink {
            kind: TransportLinkKind::WiredUsb,
            vid: 0x1532,
            pid: 0x00B3,
            os_unit_key: "usb:1".into(),
            serial: Some("RZ-2026-ALPHA".into()),
            bt_mac: None,
            pnp_id: None,
            os_battery: None,
        };
        let b = TransportLink {
            kind: TransportLinkKind::Bluetooth,
            vid: 0x1532,
            pid: 0x00B3,
            os_unit_key: "bt:2".into(),
            serial: None,
            bt_mac: Some("AA:BB:CC:DD:EE:FF".into()),
            pnp_id: None,
            os_battery: Some(BatteryInfo {
                percent: 82,
                charging: false,
                voltage_mv: None,
                source: "bluez",
            }),
        };
        let c = TransportLink {
            kind: TransportLinkKind::ProprietaryDongle,
            vid: 0x1532,
            pid: 0x00B3,
            os_unit_key: "dongle:3".into(),
            serial: Some("rz2026alpha".into()),
            bt_mac: Some("aabbccddeeff".into()),
            pnp_id: None,
            os_battery: None,
        };
        let units = PhysicalUnitResolver::resolve(&[a, b, c]);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].canonical_key, "serial:rz2026alpha");
        assert_eq!(units[0].active_link.kind, TransportLinkKind::WiredUsb);
        assert_eq!(units[0].standby_links.len(), 2);
        // Placeholder serial with separators must be rejected.
        assert_eq!(normalize_serial("1234-5678"), None);
    }
}
