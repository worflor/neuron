// SPDX-FileCopyrightText: 2026 Michael Bickford
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Motherboard, ACPI/WMI, SMBIOS, GPU I2C, and Cross-Bus HID Forensics
//! ("the neuron inside of neuron").
//!
//! Provides pure-Rust, zero-kernel-driver hardware introspection and verified
//! wire encoders across the 4-tier laptop & chassis lighting architecture:
//! - **Tier 0**: Unified USB-HID + I2C-HID descriptor fingerprinting (including
//!   hidden I2C-HID controllers like Acer's `ENE K5130` `0CF2:5130` and
//!   DMI-gated generic handhelds like `AYANEO 1C4F:0002`).
//! - **Tier 1**: Pure user-mode GPU onboard I2C codecs (`NvAPI_I2CWriteEx` /
//!   `ADL2_Display_WriteAndReadI2C`) and SMBIOS Type 1/2 board identity parsing.
//! - **Tier 2**: ACPI `PNP0C14` `_WDG` binary parser, `BMOF` (`FOMB`/`DS-01`)
//!   detector, and HP `hpqBIntM` / Clevo `DCHU._DSM` / Acer `WMID_GUID4` codecs.
//! - **Tier 3**: Ironclad SMBus safety guardrails preventing SPD EEPROM
//!   (`0x50..=0x57`), Gigabyte Z390 (`0x68`), and general-call (`0x00`) hazards.

/// Physical HID transport bus reported by the OS (`hidraw` / Windows `Hidclass`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HidBus {
    /// USB HID (`0x0003` on Linux `hidraw`, `Hidusb.sys` on Windows).
    Usb,
    /// I2C HID (`0x0018` on Linux `hidraw`, `Hidi2c.sys` / `ACPI\PNP0C50` on Windows).
    I2c,
    /// Bluetooth / BLE HID.
    Bluetooth,
    /// Any other HID transport (SPI, GPIO, virtual).
    Other(u16),
}

/// Normalized HID top-level collection fingerprint shared across USB-HID and I2C-HID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HidCollectionFingerprint {
    pub bus: HidBus,
    pub vid: u16,
    pub pid: u16,
    pub usage_page: u16,
    pub usage: u16,
    pub feature_report_len: usize,
    pub output_report_len: usize,
}

/// Result of descriptor-first cross-bus HID RGB classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareRgbMatch {
    /// USB-IF HUTRR 84 HID LampArray (`UsagePage 0x59`, `Usage 0x01`).
    LampArray,
    /// Razer Blade / Chroma 90-byte (`91` with Report ID) HID Feature protocol.
    RazerChroma,
    /// ASUS ROG / TUF / ROG Ally Aura N-Key (`VID 0x0B05`, `UsagePage 0xFF31`).
    AsusAuraNKey,
    /// Lenovo Legion / LOQ / IdeaPad 4-zone (`33B` `0xCC 0x16`).
    LenovoIte4Zone,
    /// Lenovo Legion / LOQ 24-zone (`51B` `0x04 0x08`).
    LenovoIte24Zone,
    /// Lenovo Legion Gen 7/8/9/10 `IT8258` Spectrum (`960B` `0x07`).
    LenovoSpectrum,
    /// Tongfang / Mechrevo / TUXEDO / XMG / Eluktronics / Avell `IT8291E` rev 0.03.
    TongfangIte8291,
    /// Acer Nitro 16S AI / V16S / Predator `ENE KB5130` (`0CF2:5130` over I2C-HID).
    AcerEneK5130I2c,
    /// Dell AlienFX USB-HID generation inferred from report length (`9B` / `12B` / `33B`).
    DellAlienFx { report_len: usize },
    /// MSI SteelSeries per-key (`0x1038`, volatile `0x0E` only — `0x0B` blocked).
    MsiSteelSeriesPerKey,
    /// MSI Claw handheld (`0x0DB0:0x1901..=0x1904`, RAM-only HID).
    MsiClawHandheld,
    /// Lenovo Legion Go / Go S handheld (`17EF:61EB` or `1A86:E310`).
    LenovoLegionGoHandheld,
    /// AYANEO 3 / NEXT 2 handheld (`1C4F:0002`, strictly DMI-gated on SMBIOS).
    AyaneoHandheld,
}

/// Parsed SMBIOS Type 1 (System) and Type 2 (Baseboard) vendor/product identity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmbiosIdentity {
    pub sys_manufacturer: String,
    pub sys_product: String,
    pub board_manufacturer: String,
    pub board_product: String,
    pub bios_version: String,
}

impl SmbiosIdentity {
    /// True when SMBIOS confirms an AYANEO chassis (`"AYA"` or `"AYANEO"`),
    /// required before touching generic SigmaMicro `1C4F:0002` HID endpoints.
    #[must_use]
    pub fn is_ayaneo(&self) -> bool {
        let sm = self.sys_manufacturer.to_ascii_uppercase();
        let sp = self.sys_product.to_ascii_uppercase();
        let bm = self.board_manufacturer.to_ascii_uppercase();
        sm.contains("AYANEO")
            || sm == "AYA"
            || sp.contains("AYANEO")
            || bm.contains("AYANEO")
            || bm == "AYA"
    }
}

/// Classify an arbitrary USB-HID or I2C-HID collection without requiring a hardcoded
/// per-model PID table. `smbios` is used to DMI-gate generic shared VID:PIDs like `1C4F:0002`.
#[must_use]
pub fn classify_hid_collection(
    fp: &HidCollectionFingerprint,
    smbios: Option<&SmbiosIdentity>,
) -> Option<HardwareRgbMatch> {
    // Tier 0a: Universal USB-IF HID LampArray (any vendor, USB or I2C).
    if fp.usage_page == 0x0059 && fp.usage == 0x0001 && fp.feature_report_len > 1 {
        return Some(HardwareRgbMatch::LampArray);
    }
    // Tier 0b: Hidden I2C-HID ENE KB5130 (Acer Nitro 16S AI / V16S / Predator).
    if fp.vid == 0x0CF2 && fp.pid == 0x5130 {
        return Some(HardwareRgbMatch::AcerEneK5130I2c);
    }
    // Tier 0c: Razer Blade & Chroma 90-byte control collection.
    if fp.vid == 0x1532 && (fp.feature_report_len == 90 || fp.feature_report_len == 91) {
        return Some(HardwareRgbMatch::RazerChroma);
    }
    // Tier 0d: ASUS ROG / TUF / ROG Ally Aura N-Key (`UsagePage 0xFF31`).
    if fp.vid == 0x0B05 && fp.usage_page == 0xFF31 {
        return Some(HardwareRgbMatch::AsusAuraNKey);
    }
    // Tier 0e: ITE Tech (`0x048D`) — Lenovo Legion/LOQ/IdeaPad vs Tongfang/Mechrevo/XMG.
    if fp.vid == 0x048D {
        if matches!(fp.pid, 0x6004 | 0x6006 | 0x600B | 0xCE00) {
            return Some(HardwareRgbMatch::TongfangIte8291);
        }
        if fp.usage_page == 0xFF89 {
            return match fp.feature_report_len {
                33 => Some(HardwareRgbMatch::LenovoIte4Zone),
                51 => Some(HardwareRgbMatch::LenovoIte24Zone),
                960 => Some(HardwareRgbMatch::LenovoSpectrum),
                _ => None,
            };
        }
    }
    // Tier 0f: Dell AlienFX (`0x187C`) — report length separates all 3 generations.
    if fp.vid == 0x187C && fp.usage_page >= 0xFF00 {
        let len = fp.output_report_len.max(fp.feature_report_len);
        if matches!(len, 9 | 12 | 33 | 34) {
            return Some(HardwareRgbMatch::DellAlienFx { report_len: len });
        }
    }
    // Tier 0g: MSI SteelSeries per-key laptops.
    if fp.vid == 0x1038 && matches!(fp.pid, 0x1122 | 0x113A | 0x113E) {
        return Some(HardwareRgbMatch::MsiSteelSeriesPerKey);
    }
    // Tier 0h: Gaming handhelds.
    if fp.vid == 0x0DB0 && matches!(fp.pid, 0x1901..=0x1904) {
        return Some(HardwareRgbMatch::MsiClawHandheld);
    }
    if (fp.vid == 0x17EF && fp.pid == 0x61EB) || (fp.vid == 0x1A86 && fp.pid == 0xE310) {
        return Some(HardwareRgbMatch::LenovoLegionGoHandheld);
    }
    // Generic SigmaMicro `1C4F:0002` — strictly DMI-gated to AYANEO chassis.
    if fp.vid == 0x1C4F
        && fp.pid == 0x0002
        && fp.usage_page == 0xFF00
        && smbios.is_some_and(SmbiosIdentity::is_ayaneo)
    {
        return Some(HardwareRgbMatch::AyaneoHandheld);
    }
    None
}

// ============================================================================
// 1. SMBIOS Type 0/1/2 Pure-Rust Parser
// ============================================================================

/// Parse raw SMBIOS table bytes (the `SMBIOSTableData[]` slice from Windows
/// `GetSystemFirmwareTable('RSMB', 0)` after the 8-byte `RawSMBIOSData` header,
/// or Linux `/sys/firmware/dmi/tables/DMI`).
#[must_use]
pub fn parse_smbios_identity(table_data: &[u8]) -> SmbiosIdentity {
    let mut id = SmbiosIdentity::default();
    let mut off = 0usize;
    while off + 4 <= table_data.len() {
        let rec_type = table_data[off];
        let rec_len = usize::from(table_data[off + 1]);
        if rec_len < 4 || off + rec_len > table_data.len() {
            break;
        }
        let formatted = &table_data[off..off + rec_len];
        let str_start = off + rec_len;
        // Locate double-NUL terminator of the unformatted string-set.
        let mut cursor = str_start;
        while cursor + 1 < table_data.len() {
            if table_data[cursor] == 0 && table_data[cursor + 1] == 0 {
                break;
            }
            cursor += 1;
        }
        if cursor + 1 >= table_data.len() {
            break;
        }
        let strings = &table_data[str_start..cursor + 1];
        match rec_type {
            // Type 0: BIOS Information (offset 5 = BIOS Version string index).
            0 if rec_len > 5 && id.bios_version.is_empty() => {
                if let Some(s) = smbios_string(strings, formatted[5]) {
                    id.bios_version = s;
                }
            }
            // Type 1: System Information (offset 4 = Manufacturer, 5 = Product Name).
            1 if rec_len > 5 => {
                if id.sys_manufacturer.is_empty() {
                    if let Some(s) = smbios_string(strings, formatted[4]) {
                        id.sys_manufacturer = s;
                    }
                }
                if id.sys_product.is_empty() {
                    if let Some(s) = smbios_string(strings, formatted[5]) {
                        id.sys_product = s;
                    }
                }
            }
            // Type 2: Baseboard Information (offset 4 = Manufacturer, 5 = Product).
            2 if rec_len > 5 => {
                if id.board_manufacturer.is_empty() {
                    if let Some(s) = smbios_string(strings, formatted[4]) {
                        id.board_manufacturer = s;
                    }
                }
                if id.board_product.is_empty() {
                    if let Some(s) = smbios_string(strings, formatted[5]) {
                        id.board_product = s;
                    }
                }
            }
            // Type 127: End-of-Table.
            127 => break,
            _ => {}
        }
        off = cursor + 2;
    }
    id
}

fn smbios_string(string_area: &[u8], index_1based: u8) -> Option<String> {
    if index_1based == 0 {
        return None;
    }
    let mut cur = 1u8;
    for part in string_area.split(|&b| b == 0) {
        if part.is_empty() {
            break;
        }
        if cur == index_1based {
            let trimmed = String::from_utf8_lossy(part).trim().to_string();
            return (!trimmed.is_empty()).then_some(trimmed);
        }
        cur = cur.saturating_add(1);
    }
    None
}

// ============================================================================
// 2. ACPI `PNP0C14` `_WDG` Binary Parser & `BMOF` Detector
// ============================================================================

/// ACPI-WMI `_WDG` record flags (byte `0x13` of each 20-byte entry).
pub const WDG_FLAG_EXPENSIVE: u8 = 0x01;
pub const WDG_FLAG_METHOD: u8 = 0x02;
pub const WDG_FLAG_STRING: u8 = 0x04;
pub const WDG_FLAG_EVENT: u8 = 0x08;

/// Known motherboard ACPI-WMI GUIDs relevant to laptop RGB & BMOF introspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownWmiGuid {
    /// Embedded Binary MOF (`05901221-D566-11D1-B2F0-00A0C9062910`).
    BmofMetadata,
    /// Acer `AcerGamingFunction` / `WMID_GUID4` (`7A4DDFE7-5B5D-40B4-8595-4408E0CC7F56`).
    AcerGamingRgb,
    /// Acer `WMID_GUID3` / `APGeAction` (`61EF69EA-865C-4BC3-A502-A0DEBA0CB531`).
    AcerWmidGuid3,
    /// Clevo WMI method block `WMBB` (`ABBC0F6D-8EA1-11D1-00A0-C90629100000`).
    ClevoWmbb,
    /// Lenovo `LENOVO_GAMEZONE_DATA` (`887B54E3-DDDC-4B2C-8B88-68A26A8835D0`).
    LenovoGamezone,
}

/// One decoded 20-byte ACPI `PNP0C14` `_WDG` mapping entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WdgRecord {
    /// Raw 16-byte little-endian mixed-endian Microsoft GUID bytes.
    pub guid: [u8; 16],
    /// Two ASCII object-ID characters (`WMxx`/`WQxx`/`WSxx`), or `[notify_id, 0]` for events.
    pub object_id: [u8; 2],
    pub instance_count: u8,
    pub flags: u8,
}

impl WdgRecord {
    /// Format `self.guid` in canonical dashed uppercase UUID notation.
    #[must_use]
    pub fn guid_string(&self) -> String {
        let d1 = u32::from_le_bytes([self.guid[0], self.guid[1], self.guid[2], self.guid[3]]);
        let d2 = u16::from_le_bytes([self.guid[4], self.guid[5]]);
        let d3 = u16::from_le_bytes([self.guid[6], self.guid[7]]);
        format!(
            "{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            self.guid[8],
            self.guid[9],
            self.guid[10],
            self.guid[11],
            self.guid[12],
            self.guid[13],
            self.guid[14],
            self.guid[15],
        )
    }

    /// Match against known motherboard lighting & BMOF WMI GUIDs.
    #[must_use]
    pub fn known_guid(&self) -> Option<KnownWmiGuid> {
        match self.guid_string().as_str() {
            "05901221-D566-11D1-B2F0-00A0C9062910" => Some(KnownWmiGuid::BmofMetadata),
            "7A4DDFE7-5B5D-40B4-8595-4408E0CC7F56" => Some(KnownWmiGuid::AcerGamingRgb),
            "61EF69EA-865C-4BC3-A502-A0DEBA0CB531" => Some(KnownWmiGuid::AcerWmidGuid3),
            "ABBC0F6D-8EA1-11D1-00A0-C90629100000" => Some(KnownWmiGuid::ClevoWmbb),
            "887B54E3-DDDC-4B2C-8B88-68A26A8835D0" => Some(KnownWmiGuid::LenovoGamezone),
            _ => None,
        }
    }

    /// True if this entry exposes executable WMI methods (`WMxx`).
    #[must_use]
    pub const fn is_method(&self) -> bool {
        (self.flags & WDG_FLAG_METHOD) != 0
    }

    /// True if this entry represents an ACPI-WMI event (`_WED`).
    #[must_use]
    pub const fn is_event(&self) -> bool {
        (self.flags & WDG_FLAG_EVENT) != 0
    }
}

/// Parse a raw ACPI `_WDG` buffer into 20-byte [`WdgRecord`] entries.
#[must_use]
pub fn parse_acpi_wdg_records(buf: &[u8]) -> Vec<WdgRecord> {
    let mut out = Vec::with_capacity(buf.len() / 20);
    for chunk in buf.chunks_exact(20) {
        let mut guid = [0u8; 16];
        guid.copy_from_slice(&chunk[0..16]);
        out.push(WdgRecord {
            guid,
            object_id: [chunk[16], chunk[17]],
            instance_count: chunk[18],
            flags: chunk[19],
        });
    }
    out
}

/// Check whether a raw `WQxx` buffer starts with the Microsoft Binary MOF header
/// (`"FOMB"` magic `0x424D4F46` LE, version `1`, or `"DS\x00\x01"` DS-01 stream).
#[must_use]
pub fn has_bmof_magic(buf: &[u8]) -> bool {
    (buf.len() >= 8 && &buf[0..4] == b"FOMB" && buf[4..8] == [0x01, 0x00, 0x00, 0x00])
        || (buf.len() >= 4 && &buf[0..4] == b"DS\x00\x01")
}

// ============================================================================
// 3. Ironclad SMBus Safety Guardrails (Tier 3)
// ============================================================================

/// Reason an SMBus 7-bit address is permanently blocked from blind probing/writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmbusSafetyHazard {
    /// `0x00` is the SMBus General Call broadcast address.
    GeneralCallAddress,
    /// `0x50..=0x57` are DDR4/DDR5 DIMM SPD EEPROMs — malformed writes corrupt XMP/EXPO CRCs.
    SpdEepromRange,
    /// `0x68` is known to brick Gigabyte Aorus Z390 motherboards when dumped/probed.
    GigabyteZ390BrickAddress,
    /// Addresses above `0x77` are reserved 10-bit / invalid 7-bit SMBus addresses.
    ReservedAddress,
}

/// Verify whether a 7-bit SMBus address is safe for allowlisted RGB controller probing.
/// Never bypass this check for DDR4/DDR5 or motherboard SMBus adapters.
pub const fn is_smbus_address_safe_to_probe(addr_7bit: u8) -> Result<(), SmbusSafetyHazard> {
    if addr_7bit == 0x00 {
        return Err(SmbusSafetyHazard::GeneralCallAddress);
    }
    if addr_7bit >= 0x50 && addr_7bit <= 0x57 {
        return Err(SmbusSafetyHazard::SpdEepromRange);
    }
    if addr_7bit == 0x68 {
        return Err(SmbusSafetyHazard::GigabyteZ390BrickAddress);
    }
    if addr_7bit > 0x77 {
        return Err(SmbusSafetyHazard::ReservedAddress);
    }
    Ok(())
}

// ============================================================================
// 4. Tier-2 ACPI-WMI Wire Codecs (HP `hpqBIntM`, Clevo `_DSM`, Acer `WMID_GUID4`)
// ============================================================================

/// HP OMEN / Victus keyboard backlight classification returned by `hpqBIntM` `0x20008 / 0x2B`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HpKeyboardType {
    StandardNonRgb,
    FourZoneWithNumpad,
    FourZoneNoNumpad,
    /// Per-key RGB — WMI `0x20009` color table is **inert**; use USB HID (`0D62:54BF` / `0461:4E9A`).
    PerKeyUsbHidOnly,
    OneZoneWithNumpad,
    OneZoneNoNumpad,
    Unknown(u8),
}

impl HpKeyboardType {
    #[must_use]
    pub const fn from_bios_byte(b: u8) -> Self {
        match b {
            0 => Self::StandardNonRgb,
            1 => Self::FourZoneWithNumpad,
            2 => Self::FourZoneNoNumpad,
            3 => Self::PerKeyUsbHidOnly,
            4 => Self::OneZoneWithNumpad,
            5 => Self::OneZoneNoNumpad,
            other => Self::Unknown(other),
        }
    }

    /// True when HP `hpqBIntM` `0x20009` WMI lighting writes actually control the LEDs.
    #[must_use]
    pub const fn supports_wmi_rgb(self) -> bool {
        matches!(
            self,
            Self::FourZoneWithNumpad
                | Self::FourZoneNoNumpad
                | Self::OneZoneWithNumpad
                | Self::OneZoneNoNumpad
        )
    }
}

/// Build an HP `hpqBIntM` `0x20009 / 0x03` 128-byte color table via read-modify-write,
/// preserving bytes `0..25` verbatim and writing 4 zone RGB triplets at `25 + 3*i`.
#[must_use]
pub fn encode_hp_wmi_color_table(existing_128: &[u8; 128], zones: [[u8; 3]; 4]) -> [u8; 128] {
    let mut out = *existing_128;
    for (i, [r, g, b]) in zones.into_iter().enumerate() {
        let off = 25 + i * 3;
        out[off] = r;
        out[off + 1] = g;
        out[off + 2] = b;
    }
    out
}

/// Encode HP `hpqBIntM` `0x20009 / 0x05` 4-byte backlight enable/disable payload
/// (`0xE4` = On, `0x64` = Off; always 4 bytes because `Size = 0` faults HP ACPI parsing).
#[must_use]
pub const fn encode_hp_wmi_backlight_toggle(on: bool) -> [u8; 4] {
    [if on { 0xE4 } else { 0x64 }, 0x00, 0x00, 0x00]
}

/// Encode a Clevo `\_SB.DCHU._DSM` / `WMBB` command `0x67` 32-bit zone RGB argument.
/// Clevo packs colors as **`0x00BBRRGG`** (NOT RGB!), with top byte `0xF0 + zone` (`0..=2`).
#[must_use]
pub const fn encode_clevo_zone_dword(zone: u8, rgb: [u8; 3]) -> Option<u32> {
    if zone > 2 {
        return None;
    }
    let tag = 0xF0u32 + (zone as u32);
    let bbrrgg = ((rgb[2] as u32) << 16) | ((rgb[0] as u32) << 8) | (rgb[1] as u32);
    Some((tag << 24) | bbrrgg)
}

/// Encode a Clevo `0x67` brightness dword (`0xF40000LL`, `level = 0..=255`).
#[must_use]
pub const fn encode_clevo_brightness_dword(level: u8) -> u32 {
    0xF400_0000 | (level as u32)
}

/// Encode a Clevo `0x67` keyboard backlight power dword (`0xE007F001` on, `0xE0003001` off).
#[must_use]
pub const fn encode_clevo_power_dword(on: bool) -> u32 {
    if on { 0xE007_F001 } else { 0xE000_3001 }
}

/// Encode an Acer `AcerGamingFunction` (`WMID_GUID4`) `SetGamingRgbKb` (Method ID `6`)
/// 64-bit input value: `zone_mask | (R << 8) | (G << 16) | (B << 24)`.
/// `zone_mask` is a 4-bit mask (`1` = far left, `2` = center-left, `4` = center-right, `8` = far right).
#[must_use]
pub const fn encode_acer_gaming_rgb_zone(zone_mask: u8, rgb: [u8; 3]) -> u64 {
    ((zone_mask & 0x0F) as u64)
        | ((rgb[0] as u64) << 8)
        | ((rgb[1] as u64) << 16)
        | ((rgb[2] as u64) << 24)
}

// ============================================================================
// 5. Tier-1 GPU Onboard User-Mode I2C Codecs (NVAPI / AMD ADL)
// ============================================================================

/// One register write `(reg, val)` for user-mode GPU I2C (`NvAPI_I2CWriteEx` / `ADL2_Display_WriteAndReadI2C`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuI2cRegWrite {
    pub reg: u8,
    pub val: u8,
}

/// ASUS Aura Legacy GPU (`0x29`/`0x2A`, magic `0x1589` at regs `0x20..=0x21`) volatile direct
/// static RGB register writes. Intentionally omits `0x0E = 0x01` (flash save) to prevent NVM wear.
#[must_use]
pub const fn encode_asus_aura_gpu_legacy_volatile(rgb: [u8; 3]) -> [GpuI2cRegWrite; 4] {
    [
        GpuI2cRegWrite { reg: 0x04, val: rgb[0] },
        GpuI2cRegWrite { reg: 0x05, val: rgb[1] },
        GpuI2cRegWrite { reg: 0x06, val: rgb[2] },
        GpuI2cRegWrite { reg: 0x07, val: 0x01 }, // Static (volatile until 0x0E save)
    ]
}

/// Sapphire Nitro Glow V3 (`0x28`) volatile custom RGB register writes (safe for streaming).
/// Do NOT stream to Sapphire V1 (`0x55`) — V1 commits every write directly to flash!
#[must_use]
pub const fn encode_sapphire_nitro_v3_volatile(rgb: [u8; 3], brightness: u8) -> [GpuI2cRegWrite; 5] {
    [
        GpuI2cRegWrite { reg: 0x10, val: 0x06 }, // Custom / Static
        GpuI2cRegWrite { reg: 0x1A, val: rgb[0] },
        GpuI2cRegWrite { reg: 0x1B, val: rgb[1] },
        GpuI2cRegWrite { reg: 0x1C, val: rgb[2] },
        GpuI2cRegWrite { reg: 0x3E, val: brightness },
    ]
}

/// EVGA Turing GPU V2 (`0x49`) volatile RAM update sequence (write-enable handshake ->
/// static mode + Color A RGB + brightness `1..=100` -> volatile commit, no `0x23=0xE5` flash save).
#[must_use]
pub const fn encode_evga_turing_volatile(rgb: [u8; 3], brightness_pct: u8) -> [GpuI2cRegWrite; 12] {
    let bri = if brightness_pct == 0 {
        1
    } else if brightness_pct > 100 {
        100
    } else {
        brightness_pct
    };
    [
        // Write-enable handshake
        GpuI2cRegWrite { reg: 0x0E, val: 0xE5 },
        GpuI2cRegWrite { reg: 0x0E, val: 0xE9 },
        GpuI2cRegWrite { reg: 0x0E, val: 0xF5 },
        GpuI2cRegWrite { reg: 0x0E, val: 0xF9 },
        // Static mode + Color A RGB + brightness
        GpuI2cRegWrite { reg: 0x60, val: 0x01 },
        GpuI2cRegWrite { reg: 0x6C, val: rgb[0] },
        GpuI2cRegWrite { reg: 0x6D, val: rgb[1] },
        GpuI2cRegWrite { reg: 0x6E, val: rgb[2] },
        GpuI2cRegWrite { reg: 0x6F, val: bri },
        // Volatile commit / end
        GpuI2cRegWrite { reg: 0x08, val: 0x01 },
        GpuI2cRegWrite { reg: 0x0E, val: 0xF0 },
        GpuI2cRegWrite { reg: 0x0E, val: 0xE0 },
    ]
}

/// Gigabyte RGB Fusion v1 (`0x47`/`0x62`/`0x71`) volatile static color + mode packets.
/// Returns `(packet, effective_len)`: automatically pads to 8 bytes on address `0x62` (4 bytes otherwise).
#[must_use]
pub const fn encode_gigabyte_gpu_v1_volatile(
    i2c_addr: u8,
    rgb: [u8; 3],
    brightness_0_99: u8,
) -> ([[u8; 8]; 2], usize) {
    let bri = if brightness_0_99 > 99 { 99 } else { brightness_0_99 };
    let color = [0x40, rgb[0], rgb[1], rgb[2], 0, 0, 0, 0];
    let mode = [0x88, 0x01, 0x00, bri, 0, 0, 0, 0];
    let len = if i2c_addr == 0x62 { 8 } else { 4 };
    ([color, mode], len)
}

/// Gigabyte RGB Fusion 2 (`0x62`/`0x71`) 8-byte volatile color packet for a single zone.
#[must_use]
pub const fn encode_gigabyte_gpu_v2_color(zone: u8, rgb: [u8; 3]) -> [u8; 8] {
    [0x40, rgb[0], rgb[1], rgb[2], zone.saturating_add(1), 0, 0, 0]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smbus_safety_blocks_spd_eeprom_general_call_and_z390_brick_addr() {
        assert_eq!(
            is_smbus_address_safe_to_probe(0x00),
            Err(SmbusSafetyHazard::GeneralCallAddress)
        );
        for spd in 0x50..=0x57 {
            assert_eq!(
                is_smbus_address_safe_to_probe(spd),
                Err(SmbusSafetyHazard::SpdEepromRange)
            );
        }
        assert_eq!(
            is_smbus_address_safe_to_probe(0x68),
            Err(SmbusSafetyHazard::GigabyteZ390BrickAddress)
        );
        assert_eq!(
            is_smbus_address_safe_to_probe(0x78),
            Err(SmbusSafetyHazard::ReservedAddress)
        );
        // Known safe RAM/GPU RGB addresses pass.
        assert!(is_smbus_address_safe_to_probe(0x28).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x29).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x49).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x67).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x71).is_ok());
    }

    #[test]
    fn wdg_parser_decodes_known_bmof_acer_clevo_and_lenovo_guids() {
        // 05901221-D566-11D1-B2F0-00A0C9062910 (BMOF)
        let mut buf = Vec::new();
        buf.extend_from_slice(&[
            0x21, 0x12, 0x90, 0x05, 0x66, 0xD5, 0xD1, 0x11, 0xB2, 0xF0, 0x00, 0xA0, 0xC9, 0x06,
            0x29, 0x10, b'A', b'A', 1, 0x00,
        ]);
        // 7A4DDFE7-5B5D-40B4-8595-4408E0CC7F56 (AcerGamingFunction)
        buf.extend_from_slice(&[
            0xE7, 0xDF, 0x4D, 0x7A, 0x5D, 0x5B, 0xB4, 0x40, 0x85, 0x95, 0x44, 0x08, 0xE0, 0xCC,
            0x7F, 0x56, b'B', b'H', 1, WDG_FLAG_METHOD,
        ]);
        let recs = parse_acpi_wdg_records(&buf);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].known_guid(), Some(KnownWmiGuid::BmofMetadata));
        assert!(!recs[0].is_method());
        assert_eq!(recs[1].known_guid(), Some(KnownWmiGuid::AcerGamingRgb));
        assert!(recs[1].is_method());
        assert!(has_bmof_magic(b"FOMB\x01\x00\x00\x00payload"));
        assert!(has_bmof_magic(b"DS\x00\x01compressed"));
        assert!(!has_bmof_magic(b"NOPE"));
    }

    #[test]
    fn smbios_parser_extracts_vendor_board_and_gates_ayaneo_sigmamicro() {
        let mut raw = Vec::new();
        // Type 1: System Information (len 8, man=1, prod=2)
        raw.extend_from_slice(&[1, 8, 0, 0, 1, 2, 0, 0]);
        raw.extend_from_slice(b"AYANEO\0AYANEO 3\0\0");
        // Type 2: Baseboard (len 8, man=1, prod=2)
        raw.extend_from_slice(&[2, 8, 1, 0, 1, 2, 0, 0]);
        raw.extend_from_slice(b"AYA\0AB09\0\0");
        // Type 127: End-of-table
        raw.extend_from_slice(&[127, 4, 2, 0, 0, 0]);

        let id = parse_smbios_identity(&raw);
        assert_eq!(id.sys_manufacturer, "AYANEO");
        assert_eq!(id.sys_product, "AYANEO 3");
        assert_eq!(id.board_product, "AB09");
        assert!(id.is_ayaneo());

        let fp = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x1C4F,
            pid: 0x0002,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_report_len: 0,
            output_report_len: 65,
        };
        assert_eq!(classify_hid_collection(&fp, None), None);
        assert_eq!(
            classify_hid_collection(&fp, Some(&id)),
            Some(HardwareRgbMatch::AyaneoHandheld)
        );
    }

    #[test]
    fn hid_fingerprint_classifies_usb_and_i2c_apex_silicon_without_pid_tables() {
        let ene_i2c = HidCollectionFingerprint {
            bus: HidBus::I2c,
            vid: 0x0CF2,
            pid: 0x5130,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_report_len: 11,
            output_report_len: 0,
        };
        assert_eq!(
            classify_hid_collection(&ene_i2c, None),
            Some(HardwareRgbMatch::AcerEneK5130I2c)
        );

        let unknown_asus_2027 = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x0B05,
            pid: 0x9999,
            usage_page: 0xFF31,
            usage: 0x0076,
            feature_report_len: 64,
            output_report_len: 64,
        };
        assert_eq!(
            classify_hid_collection(&unknown_asus_2027, None),
            Some(HardwareRgbMatch::AsusAuraNKey)
        );

        let unknown_lenovo_24z = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x048D,
            pid: 0xC999,
            usage_page: 0xFF89,
            usage: 0x00CC,
            feature_report_len: 51,
            output_report_len: 0,
        };
        assert_eq!(
            classify_hid_collection(&unknown_lenovo_24z, None),
            Some(HardwareRgbMatch::LenovoIte24Zone)
        );
    }

    #[test]
    fn clevo_hp_acer_and_gpu_i2c_codecs_match_verified_wire_layouts() {
        // Clevo packs 0x00BBRRGG with zone tag 0xF0..=0xF2.
        assert_eq!(encode_clevo_zone_dword(0, [0x11, 0x22, 0x33]), Some(0xF033_1122));
        assert_eq!(encode_clevo_zone_dword(2, [0xAA, 0xBB, 0xCC]), Some(0xF2CC_AABB));
        assert_eq!(encode_clevo_zone_dword(3, [1, 2, 3]), None);
        assert_eq!(encode_clevo_power_dword(true), 0xE007_F001);
        assert_eq!(encode_clevo_power_dword(false), 0xE000_3001);

        // HP preserves 0..25 and writes 4 zones at 25 + 3*i.
        let mut base = [0x5Au8; 128];
        base[0] = 0x77;
        let tbl = encode_hp_wmi_color_table(&base, [[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]]);
        assert_eq!(tbl[0], 0x77);
        assert_eq!(&tbl[25..37], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert!(!HpKeyboardType::PerKeyUsbHidOnly.supports_wmi_rgb());
        assert!(HpKeyboardType::FourZoneWithNumpad.supports_wmi_rgb());
        assert_eq!(encode_hp_wmi_backlight_toggle(true), [0xE4, 0, 0, 0]);

        // Acer SetGamingRgbKb packs zone_mask | R<<8 | G<<16 | B<<24.
        assert_eq!(encode_acer_gaming_rgb_zone(0x04, [0x12, 0x34, 0x56]), 0x0056_3412_04);

        // Gigabyte v1 auto-pads 0x62 to 8 bytes and leaves 0x47 at 4 bytes.
        assert_eq!(encode_gigabyte_gpu_v1_volatile(0x62, [10, 20, 30], 99).1, 8);
        assert_eq!(encode_gigabyte_gpu_v1_volatile(0x47, [10, 20, 30], 99).1, 4);

        // EVGA Turing sequence never writes flash-commit reg 0x23.
        let evga = encode_evga_turing_volatile([255, 0, 128], 80);
        assert!(!evga.iter().any(|w| w.reg == 0x23));
    }
}
