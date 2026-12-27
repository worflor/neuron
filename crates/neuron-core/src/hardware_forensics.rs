// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Motherboard, ACPI/WMI, SMBIOS, GPU I2C, Razer Blade EC-over-USB, Lid Display,
//! and Cross-Bus HID Forensics ("the neuron inside of neuron").
//!
//! Provides pure-Rust, zero-kernel-driver hardware introspection and verified
//! wire encoders across the 4-tier laptop, monitor, & chassis lighting architecture:
//! - **Tier 0**: Unified USB-HID + I2C-HID descriptor fingerprinting (including
//!   hidden I2C-HID controllers like Acer's `ENE K5130` `0CF2:5130`, global
//!   monitor/keyboard silicon like LG UltraGear `043E:9A8A`, ITE `8910`, Topre
//!   Realforce `0853:013A`, Sonix Alumix 68 `0C45:80A2`, Nuvoton `0416:C345`,
//!   Framework 16 `32AC:0020`, and DMI-gated `AYANEO 1C4F:0002`).
//! - **Tier 1**: Pure user-mode GPU onboard I2C codecs (`NvAPI_I2CWriteEx` /
//!   `ADL2_Display_WriteAndReadI2C`), live OS SMBIOS Type 0/1/2 board identity
//!   reading, Razer Blade EC-over-USB (`0x0D` fan/power + `0x07` BHO + `0x03/0x0B`
//!   Blade 16 2024 static workaround), and lid matrices (ASUS AniMe / Slash,
//!   Framework 16 `9x34`).
//! - **Tier 2**: ACPI `PNP0C14` `_WDG` binary parser, `BMOF` (`FOMB`/`DS-01`)
//!   detector, and HP `hpqBIntM` / Clevo `DCHU._DSM` / Acer `WMID_GUID4` / LG Gram codecs.
//! - **Tier 3**: Ironclad SMBus safety guardrails preventing SPD EEPROM
//!   (`0x50..=0x57`), Gigabyte Z390 (`0x68`), and general-call (`0x00`) hazards.

/// Physical HID transport bus reported by the OS (`hidraw` / Windows `Hidclass`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HidBus {
    /// USB HID (`0x0003` on Linux `hidraw`, `Hidusb.sys` on Windows).
    #[default]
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
    /// ASUS ROG AniMe Matrix / 2024 Slash lid display (`0x0B05:0x193B`).
    AsusRogAnimeMatrix,
    /// Lenovo Legion / LOQ / IdeaPad 4-zone (`33B` `0xCC 0x16`).
    LenovoIte4Zone,
    /// Lenovo Legion / LOQ 24-zone (`51B` `0x04 0x08`).
    LenovoIte24Zone,
    /// Lenovo Legion Gen 7/8/9/10 `IT8258` Spectrum (`960B` `0x07`).
    LenovoSpectrum,
    /// Tongfang / Mechrevo / TUXEDO / XMG / Eluktronics / Avell `IT8291E` rev 0.03.
    TongfangIte8291,
    /// 2023+ Clevo / Hansung BossMonster / Mouse G-Tune / iiyama LEVEL∞ / ARDOR `ITE 8910`.
    Ite8910Clevo,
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
    /// LG UltraGear Sphere Lighting 2.0 48-LED ambient monitor ring (`0x043E:0x9A8A`).
    LgUltraGearSphere2,
    /// Japan Topre Realforce RGB per-key + actuation height (`0x0853:0x013A`).
    TopreRealforceRgb,
    /// Russia Red Square Alumix 68 Yotei Sonix (`0x0C45:0x80A2`, `UsagePage 0xFF68`).
    SonixAlumix68,
    /// Russia/CIS Dark Project KD87a Nuvoton (`0x0416:0xC345`).
    NuvotonDarkProject,
    /// Framework Laptop 16 modular `9x34` monochrome LED matrix (`0x32AC:0x0020`).
    Framework16LedMatrix,
    /// ASUS ROG Swift / Strix OLED monitor Aura (`0x0B05`, `UsagePage 0xFF72`, `0xEC` 65B).
    AsusRogMonitor,
    /// Gigabyte AORUS FO-series OLED monitor (`0x048D:0x8295`, `UsagePage 0xFF89`, `0xCC` 64B).
    GigabyteAorusMonitor,
    /// Alienware / Dell monitor AlienFX (`0x187C:0x100B..=0x101D` or legacy `0x0424:0x274A/B`).
    AlienwareMonitor,
    /// MSI Mystic Light monitor (`0x1462:0x3FA4`).
    MsiMysticLightMonitor,
    /// Philips Evnia Ambiglow 44-LED ENE KB7730 monitor (`0x0CF2:0xB201`).
    PhilipsEvniaAmbiglow,
    /// Lian Li UNI FAN SL / SL-INF hub (`0x0CF2:0xA100..=0xA106`, `0x5254`, `0xFF72`, `0xE0`).
    LianLiUniFanHub,
    /// NZXT Hue 2 / RGB & Fan Controller / Kraken 2024 Elite (`0x1E71:0x2012`/`0x2021`/`0x3012`).
    NzxtHue2Hub,
    /// Corsair Commander Core / XT / ST / iCUE LINK Hub (`0x1B1C:0x0C1C`/`0x0C2A`/`0x0C32`/`0x0C3F`).
    CorsairCommanderHub,
    /// Aquacomputer Farbwerk 360 / Quadro / Octo (`0x0C70:0xF00D`/`0xF010`/`0xF011`).
    AquacomputerHub,
    /// DeepCool LQ240/LQ360 Digital Display (`0x3633:0x000D`, `64B` Output).
    DeepCoolDigitalDisplay,
    /// Canada ZSA Technology Labs (Voyager / Moonlander / ErgoDox EZ, `0x3297`, `0xFF60`/`0x61`).
    ZsaOryxRawHid,
    /// Wooting ARM Hall-Effect keyboard (`0x31E3`, `UsagePage 0xFF55`).
    WootingArmKeyboard,
    /// ASUS Aura USB Motherboard (`0x0B05:0x18F3`/`0x1939`/`0x19AF`/`0x1AA6`/`0x1BED`, `0xEC` 65B).
    AsusAuraMotherboard,
    /// Gigabyte RGB Fusion 2.0 USB Motherboard (`0x048D:0x8297`/`0x8950`/`0x5702`/`0x5711`, `0xCC` 64B).
    GigabyteRgbFusion2Motherboard,
    /// MSI Mystic Light USB Motherboard (`0x1462:0x7B00..=0x7EFF` or `0x0DB0:0x0076`, `0x52`/`0x51`).
    MsiMysticLightMotherboard,
    /// ASRock Polychrome USB Motherboard (`0x26CE:0x01A2`/`0x01A6`; caution: saves to flash per update).
    AsrockPolychromeMotherboard,
    /// Corsair HXi / RMi Digital PSU PMBus-over-HID (`0x1B1C:0x1C03..=0x1C27`).
    CorsairDigitalPsu,
    /// USB-IF HID Power Device / UPS (`UsagePage 0x84`/`0x85`; read-only telemetry only!).
    HidUpsPowerDevice,
    /// FNIRSI FNB58 USB-C PD power meter (`0x2E3C:0x5558`, HID Interface 3).
    FnirsiFnb58Meter,
    /// Razer Audio Mixer (`0x1532:0x053E`, 64B Report ID `0x07` + fader unlock `0x0F/0x15`).
    RazerAudioMixer,
    /// Creative Sound BlasterX G6 / Katana (`0x041E:0x3256`/`0x3247`, `CTSPP 0x5A`).
    CreativeSoundBlasterX,
}

/// Parsed SMBIOS Type 0/1/2 (BIOS, System, Baseboard) vendor/product identity.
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
        fn contains_ascii_ci(haystack: &str, needle: &[u8]) -> bool {
            haystack
                .as_bytes()
                .windows(needle.len())
                .any(|w| w.eq_ignore_ascii_case(needle))
        }
        contains_ascii_ci(&self.sys_manufacturer, b"AYANEO")
            || self.sys_manufacturer.eq_ignore_ascii_case("AYA")
            || contains_ascii_ci(&self.sys_product, b"AYANEO")
            || contains_ascii_ci(&self.board_manufacturer, b"AYANEO")
            || self.board_manufacturer.eq_ignore_ascii_case("AYA")
    }

    /// True if all parsed identity fields are empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sys_manufacturer.is_empty()
            && self.sys_product.is_empty()
            && self.board_manufacturer.is_empty()
            && self.board_product.is_empty()
            && self.bios_version.is_empty()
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
    // Tier 0c: Razer Audio Mixer (`0x053E`, 64B) vs Razer Blade/Chroma 90-byte control collection.
    if fp.vid == 0x1532 && fp.pid == 0x053E && fp.feature_report_len == 64 {
        return Some(HardwareRgbMatch::RazerAudioMixer);
    }
    if fp.vid == 0x1532 && (fp.feature_report_len == 90 || fp.feature_report_len == 91) {
        return Some(HardwareRgbMatch::RazerChroma);
    }
    // Tier 0d: ASUS ROG AniMe Matrix (`0x193B`), ROG Swift/Strix Monitors (`0xFF72`), & Aura N-Key (`0xFF31`).
    if fp.vid == 0x0B05 {
        if fp.pid == 0x193B {
            return Some(HardwareRgbMatch::AsusRogAnimeMatrix);
        }
        if fp.usage_page == 0xFF72
            && fp.usage == 0x00A1
            && matches!(
                fp.pid,
                0x1BA3 | 0x1BC9 | 0x1BB4 | 0x1B2B | 0x1C9B | 0x1BCA | 0x1AC8
            )
        {
            return Some(HardwareRgbMatch::AsusRogMonitor);
        }
        if matches!(fp.pid, 0x18F3 | 0x1939 | 0x19AF | 0x1AA6 | 0x1BED) {
            return Some(HardwareRgbMatch::AsusAuraMotherboard);
        }
        if fp.usage_page == 0xFF31 {
            return Some(HardwareRgbMatch::AsusAuraNKey);
        }
    }
    // Tier 0e: ITE Tech (`0x048D`) — AORUS Monitor vs Lenovo vs Tongfang vs Clevo ITE 8910.
    if fp.vid == 0x048D {
        if fp.pid == 0x8295 && fp.usage_page == 0xFF89 {
            return Some(HardwareRgbMatch::GigabyteAorusMonitor);
        }
        if matches!(fp.pid, 0x8297 | 0x8950 | 0x5702 | 0x5711) && fp.usage_page == 0xFF89 {
            return Some(HardwareRgbMatch::GigabyteRgbFusion2Motherboard);
        }
        if fp.pid == 0x8910 {
            return Some(HardwareRgbMatch::Ite8910Clevo);
        }
        if matches!(fp.pid, 0x6004 | 0x6006 | 0x600B | 0xCE00) {
            return Some(HardwareRgbMatch::TongfangIte8291);
        }
        if fp.usage_page == 0xFF89 {
            return match fp.feature_report_len {
                6 => Some(HardwareRgbMatch::Ite8910Clevo),
                33 => Some(HardwareRgbMatch::LenovoIte4Zone),
                51 => Some(HardwareRgbMatch::LenovoIte24Zone),
                960 => Some(HardwareRgbMatch::LenovoSpectrum),
                _ => None,
            };
        }
    }
    // Tier 0f: Dell AlienFX (`0x187C` / legacy `0x0424`) — monitors vs laptops/desktops.
    if (fp.vid == 0x187C && matches!(fp.pid, 0x100B..=0x101D))
        || (fp.vid == 0x0424 && matches!(fp.pid, 0x2741 | 0x2745 | 0x274A | 0x274B))
    {
        return Some(HardwareRgbMatch::AlienwareMonitor);
    }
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
    // Tier 0h: Global monitor, keyboard, and modular lid hardware.
    if fp.vid == 0x043E && fp.pid == 0x9A8A {
        return Some(HardwareRgbMatch::LgUltraGearSphere2);
    }
    if fp.vid == 0x0853 && fp.pid == 0x013A {
        return Some(HardwareRgbMatch::TopreRealforceRgb);
    }
    if fp.vid == 0x0C45 && fp.pid == 0x80A2 && fp.usage_page == 0xFF68 {
        return Some(HardwareRgbMatch::SonixAlumix68);
    }
    if fp.vid == 0x0416 && fp.pid == 0xC345 {
        return Some(HardwareRgbMatch::NuvotonDarkProject);
    }
    if fp.vid == 0x32AC && fp.pid == 0x0020 {
        return Some(HardwareRgbMatch::Framework16LedMatrix);
    }
    // Wave 4 monitors, PC chassis ARGB hubs, and Canada/EU boutique hardware.
    if fp.vid == 0x1462 && fp.pid == 0x3FA4 {
        return Some(HardwareRgbMatch::MsiMysticLightMonitor);
    }
    if fp.vid == 0x0CF2 && fp.pid == 0xB201 {
        return Some(HardwareRgbMatch::PhilipsEvniaAmbiglow);
    }
    if fp.vid == 0x0CF2
        && matches!(fp.pid, 0xA100..=0xA103 | 0xA106 | 0x5254)
        && fp.usage_page == 0xFF72
    {
        return Some(HardwareRgbMatch::LianLiUniFanHub);
    }
    if fp.vid == 0x1E71 && matches!(fp.pid, 0x2012 | 0x2021 | 0x3012) {
        return Some(HardwareRgbMatch::NzxtHue2Hub);
    }
    if fp.vid == 0x1B1C && matches!(fp.pid, 0x0C1C | 0x0C2A | 0x0C32 | 0x0C3F) {
        return Some(HardwareRgbMatch::CorsairCommanderHub);
    }
    if fp.vid == 0x0C70 && matches!(fp.pid, 0xF00D | 0xF010 | 0xF011) {
        return Some(HardwareRgbMatch::AquacomputerHub);
    }
    if fp.vid == 0x3633 && fp.pid == 0x000D {
        return Some(HardwareRgbMatch::DeepCoolDigitalDisplay);
    }
    if fp.vid == 0x3297 && fp.usage_page == 0xFF60 && fp.usage == 0x0061 {
        return Some(HardwareRgbMatch::ZsaOryxRawHid);
    }
    if fp.vid == 0x31E3 && fp.usage_page == 0xFF55 {
        return Some(HardwareRgbMatch::WootingArmKeyboard);
    }
    if (fp.vid == 0x1462 && matches!(fp.pid, 0x7B00..=0x7EFF))
        || (fp.vid == 0x0DB0 && fp.pid == 0x0076)
    {
        return Some(HardwareRgbMatch::MsiMysticLightMotherboard);
    }
    if fp.vid == 0x26CE && matches!(fp.pid, 0x01A2 | 0x01A6) {
        return Some(HardwareRgbMatch::AsrockPolychromeMotherboard);
    }
    // Wave 6 power, telemetry, and studio/audio hardware.
    if fp.vid == 0x1B1C
        && matches!(
            fp.pid,
            0x1C03..=0x1C0D | 0x1C1E | 0x1C1F | 0x1C23 | 0x1C27
        )
    {
        return Some(HardwareRgbMatch::CorsairDigitalPsu);
    }
    if fp.usage_page == 0x0084 || fp.usage_page == 0x0085 {
        return Some(HardwareRgbMatch::HidUpsPowerDevice);
    }
    if fp.vid == 0x2E3C && fp.pid == 0x5558 {
        return Some(HardwareRgbMatch::FnirsiFnb58Meter);
    }
    if fp.vid == 0x041E && matches!(fp.pid, 0x3247 | 0x3256) && fp.usage_page == 0xFF00 {
        return Some(HardwareRgbMatch::CreativeSoundBlasterX);
    }
    // Tier 0i: Gaming handhelds.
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
// 1. SMBIOS Type 0/1/2 Pure-Rust Parser & Live OS Reader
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

/// Read the host machine's SMBIOS Type 0/1/2 identity without elevated privileges
/// or kernel drivers.
///
/// - On Linux: parses `/sys/firmware/dmi/tables/DMI` when readable, falling back
///   to world-readable `/sys/class/dmi/id/*` sysfs attributes.
/// - On Windows: calls `kernel32.dll!GetSystemFirmwareTable('RSMB', 0, ...)` in
///   pure user mode and parses the `SMBIOSTableData` payload after the 8-byte header.
#[must_use]
pub fn read_live_smbios_identity() -> Option<SmbiosIdentity> {
    read_live_smbios_identity_platform()
}

#[cfg(target_os = "linux")]
fn read_live_smbios_identity_platform() -> Option<SmbiosIdentity> {
    if let Ok(raw) = std::fs::read("/sys/firmware/dmi/tables/DMI") {
        let parsed = parse_smbios_identity(&raw);
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    let read_attr = |name: &str| -> String {
        std::fs::read_to_string(format!("/sys/class/dmi/id/{name}"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    };
    let id = SmbiosIdentity {
        sys_manufacturer: read_attr("sys_vendor"),
        sys_product: read_attr("product_name"),
        board_manufacturer: read_attr("board_vendor"),
        board_product: read_attr("board_name"),
        bios_version: read_attr("bios_version"),
    };
    (!id.is_empty()).then_some(id)
}

#[cfg(windows)]
fn read_live_smbios_identity_platform() -> Option<SmbiosIdentity> {
    const RSMB_SIGNATURE: u32 = 0x5253_4D42; // 'RSMB'
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemFirmwareTable(
            firmware_table_provider_signature: u32,
            firmware_table_id: u32,
            p_firmware_table_buffer: *mut core::ffi::c_void,
            buffer_size: u32,
        ) -> u32;
    }
    // SAFETY: Querying required buffer size with null pointer and 0 length is standard Win32 API.
    let needed = unsafe { GetSystemFirmwareTable(RSMB_SIGNATURE, 0, std::ptr::null_mut(), 0) };
    if needed <= 8 || needed > 4 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: `buf` has exact capacity `needed` bytes.
    let written = unsafe {
        GetSystemFirmwareTable(
            RSMB_SIGNATURE,
            0,
            buf.as_mut_ptr().cast::<core::ffi::c_void>(),
            needed,
        )
    } as usize;
    if written <= 8 || written > buf.len() {
        return None;
    }
    // Skip 8-byte `RawSMBIOSData` header (`Used20CallingMethod`, `Major`, `Minor`, `DmiRev`, `Length`).
    let id = parse_smbios_identity(&buf[8..written]);
    (!id.is_empty()).then_some(id)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_live_smbios_identity_platform() -> Option<SmbiosIdentity> {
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

    /// Match against known motherboard lighting & BMOF WMI GUIDs (zero heap allocation).
    #[must_use]
    pub const fn known_guid(&self) -> Option<KnownWmiGuid> {
        const GUID_BMOF: [u8; 16] = [
            0x21, 0x12, 0x90, 0x05, 0x66, 0xD5, 0xD1, 0x11, 0xB2, 0xF0, 0x00, 0xA0, 0xC9, 0x06,
            0x29, 0x10,
        ];
        const GUID_ACER_RGB: [u8; 16] = [
            0xE7, 0xDF, 0x4D, 0x7A, 0x5D, 0x5B, 0xB4, 0x40, 0x85, 0x95, 0x44, 0x08, 0xE0, 0xCC,
            0x7F, 0x56,
        ];
        const GUID_ACER_WMID3: [u8; 16] = [
            0xEA, 0x69, 0xEF, 0x61, 0x5C, 0x86, 0xC3, 0x4B, 0xA5, 0x02, 0xA0, 0xDE, 0xBA, 0x0C,
            0xB5, 0x31,
        ];
        const GUID_CLEVO_WMBB: [u8; 16] = [
            0x6D, 0x0F, 0xBC, 0xAB, 0xA1, 0x8E, 0xD1, 0x11, 0x00, 0xA0, 0xC9, 0x06, 0x29, 0x10,
            0x00, 0x00,
        ];
        const GUID_LENOVO_GZ: [u8; 16] = [
            0xE3, 0x54, 0x7B, 0x88, 0xDC, 0xDD, 0x2C, 0x4B, 0x8B, 0x88, 0x68, 0xA2, 0x6A, 0x88,
            0x35, 0xD0,
        ];
        match self.guid {
            GUID_BMOF => Some(KnownWmiGuid::BmofMetadata),
            GUID_ACER_RGB => Some(KnownWmiGuid::AcerGamingRgb),
            GUID_ACER_WMID3 => Some(KnownWmiGuid::AcerWmidGuid3),
            GUID_CLEVO_WMBB => Some(KnownWmiGuid::ClevoWmbb),
            GUID_LENOVO_GZ => Some(KnownWmiGuid::LenovoGamezone),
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
    /// `0x48..=0x4F` on host PCH SMBus are DDR5 DIMM PMICs (voltage regulators) — never probe on host SMBus!
    Ddr5PmicRange,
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

/// Stricter Host PCH SMBus guard: additionally blocks `0x48..=0x4F` (DDR5 DIMM PMIC voltage
/// regulators on host SMBus, which must never be probed; GPU onboard I2C may still use `0x49`).
pub const fn is_host_smbus_address_safe_to_probe(addr_7bit: u8) -> Result<(), SmbusSafetyHazard> {
    if addr_7bit >= 0x48 && addr_7bit <= 0x4F {
        return Err(SmbusSafetyHazard::Ddr5PmicRange);
    }
    is_smbus_address_safe_to_probe(addr_7bit)
}

// ============================================================================
// 4. Tier-2 ACPI-WMI Wire Codecs (HP, Clevo, Acer, LG Gram)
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

/// Encode LG Gram (`LGEX0820`, `WM_KEY_LIGHT 0x400`) packed 32-bit keyboard backlight argument
/// (`KBD_LED_MAGIC = 0x05`, `level = 0` off / `1` low / `2` high -> `0x00` / `0x22` / `0x24`).
#[must_use]
pub const fn encode_lg_gram_kbd_backlight(level_0_to_2: u8) -> u32 {
    let val: u32 = match level_0_to_2 {
        0 => 0x00,
        1 => 0x22,
        _ => 0x24,
    };
    (val << 8) | 0x05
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

// ============================================================================
// 6. Razer Blade Deep Protocol & EC-over-USB (`VID 0x1532`, 90-byte Feature)
// ============================================================================

/// Razer Blade EC power/thermal mode (`class = 0x0D`, `cmd = 0x02`/`0x82`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RazerBladePowerMode {
    Balanced = 0x00,
    Gaming = 0x01,
    Creator = 0x02,
    Silent = 0x03,
    Custom = 0x04,
}

/// Return `(rows, cols)` LED matrix dimensions for known Razer Blade generations.
/// - 2018–2024 Blades (incl. Blade 16 2024 `0x02B7`): `6 x 16`
/// - 2025–2026 Blade 16 (`0x02C6`, `0x02E0`): `6 x 17`
/// - 2025–2026 Blade 18 (`0x02C7`, `0x02E1`): `6 x 19`
#[must_use]
pub const fn razer_blade_matrix_dims(pid: u16) -> Option<(u8, u8)> {
    match pid {
        0x02C6 | 0x02E0 => Some((6, 17)),
        0x02C7 | 0x02E1 => Some((6, 19)),
        0x0233 | 0x023A | 0x0240 | 0x0246 | 0x0255 | 0x0259 | 0x026D | 0x026E | 0x0276
        | 0x0279 | 0x028A | 0x028B | 0x029E | 0x029F | 0x02A0 | 0x02B7 | 0x02B8 => Some((6, 16)),
        _ => None,
    }
}

/// Build a checksummed 90-byte Razer HID Feature packet (`buf[88] = xor(buf[2..88])`).
#[must_use]
pub fn build_razer_90b_packet(tx_id: u8, cmd_class: u8, cmd_id: u8, args: &[u8]) -> [u8; 90] {
    let mut pkt = [0u8; 90];
    let take = args.len().min(80);
    pkt[1] = tx_id;
    pkt[5] = take as u8;
    pkt[6] = cmd_class;
    pkt[7] = cmd_id;
    pkt[8..8 + take].copy_from_slice(&args[..take]);
    let mut crc = 0u8;
    for &b in &pkt[2..88] {
        crc ^= b;
    }
    pkt[88] = crc;
    pkt
}

/// Encode Razer Blade volatile custom-frame row write (`class = 0x03`, `cmd = 0x0B`).
/// Required on Blade 16 2024 (`0x02B7`) where `0x03/0x0A` static (`0x06`) is ignored by firmware.
/// Call for `row = 0..6` (retrying on `RAZER_CMD_BUSY = 0x01`), then follow with
/// [`encode_razer_blade_activate_custom_frame`].
#[must_use]
/// Wrap a 90-byte Razer report with explicit leading `0x00` Report ID (`[u8; 91]`) for
/// userspace `Transport::set_feature` (`HidD_SetFeature` / `HIDIOCSFEATURE`), matching
/// `razer-laptop-control-no-dkms` `struct RazerPacket` so byte 0 is never consumed from `status`.
pub fn frame_razer_90b_for_hid_feature(pkt90: &[u8; 90]) -> [u8; 91] {
    let mut out = [0u8; 91];
    out[1..91].copy_from_slice(pkt90);
    out
}

pub fn encode_razer_blade_custom_row(tx_id: u8, row: u8, cols: &[[u8; 3]]) -> Option<[u8; 90]> {
    if row >= 6 || cols.is_empty() {
        return None;
    }
    let take = cols.len().min(25);
    let end_col = (take - 1) as u8;
    let mut args = [0u8; 80];
    args[0] = 0xFF;
    args[1] = row;
    args[2] = 0x00;
    args[3] = end_col;
    for (i, &[r, g, b]) in cols.iter().take(take).enumerate() {
        let off = 4 + i * 3;
        args[off] = r;
        args[off + 1] = g;
        args[off + 2] = b;
    }
    Some(build_razer_90b_packet(tx_id, 0x03, 0x0B, &args[..4 + take * 3]))
}

/// Activate the volatile (`NOSTORE`) Razer Blade custom frame (`class = 0x03`, `cmd = 0x0A`, `[0x05, 0x00]`).
#[must_use]
pub fn encode_razer_blade_activate_custom_frame(tx_id: u8) -> [u8; 90] {
    build_razer_90b_packet(tx_id, 0x03, 0x0A, &[0x05, 0x00])
}

/// Set Razer Blade lid logo LED (`0x04`) effect (`static` = `0x00`, `breathing` = `0x02`).
/// Send before [`encode_razer_blade_logo_state`].
#[must_use]
pub fn encode_razer_blade_logo_effect(breathing: bool) -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x03, 0x02, &[0x01, 0x04, if breathing { 0x02 } else { 0x00 }])
}

/// Enable or disable Razer Blade lid logo LED (`0x04`).
#[must_use]
pub fn encode_razer_blade_logo_state(on: bool) -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x03, 0x00, &[0x01, 0x04, u8::from(on)])
}

/// Set Razer Blade EC power mode (`class = 0x0D`, `cmd = 0x02`, `zone = 1` Fan1 / `2` Fan2).
#[must_use]
pub fn encode_razer_blade_power_mode_set(
    zone: u8,
    mode: RazerBladePowerMode,
    manual_fan: bool,
) -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x0D, 0x02, &[0x00, zone, mode as u8, u8::from(manual_fan)])
}

/// Query Razer Blade EC power mode (`class = 0x0D`, `cmd = 0x82`).
#[must_use]
pub fn encode_razer_blade_power_mode_get(zone: u8) -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x0D, 0x82, &[0x00, zone, 0x00, 0x00])
}

/// Set Razer Blade EC fan RPM setpoint (`class = 0x0D`, `cmd = 0x01`, encoded as `rpm / 100`).
#[must_use]
pub fn encode_razer_blade_fan_rpm_set(zone: u8, rpm: u16) -> [u8; 90] {
    let encoded = (rpm / 100).min(u16::from(u8::MAX)) as u8;
    build_razer_90b_packet(0x1F, 0x0D, 0x01, &[0x00, zone, encoded])
}

/// Query Razer Blade EC fan RPM (`class = 0x0D`, `cmd = 0x81`).
#[must_use]
pub fn encode_razer_blade_fan_rpm_get(zone: u8) -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x0D, 0x81, &[0x00, zone, 0x00])
}

/// Set Razer Blade CPU (`target = 0x01`) or GPU (`target = 0x02`) boost level (`0..=3`) in Custom mode.
#[must_use]
pub fn encode_razer_blade_boost_set(target_cpu_1_gpu_2: u8, level_0_to_3: u8) -> [u8; 90] {
    let lvl = level_0_to_3.min(3);
    build_razer_90b_packet(0x1F, 0x0D, 0x07, &[0x00, target_cpu_1_gpu_2, lvl])
}

/// Set Razer Blade Battery Health Optimizer (`class = 0x07`, `cmd = 0x12`), clamping `limit_pct`
/// to the safe firmware range `50..=80` (e.g., `enabled = true, limit_pct = 80` -> `0xD0`).
#[must_use]
pub fn encode_razer_blade_bho_set(enabled: bool, limit_pct: u8) -> [u8; 90] {
    let pct = limit_pct.clamp(50, 80);
    let val = (u8::from(enabled) << 7) | (pct & 0x7F);
    build_razer_90b_packet(0x1F, 0x07, 0x12, &[val])
}

/// Query Razer Blade Battery Health Optimizer (`class = 0x07`, `cmd = 0x92`).
#[must_use]
pub fn encode_razer_blade_bho_get() -> [u8; 90] {
    build_razer_90b_packet(0x1F, 0x07, 0x92, &[0x00])
}

// ============================================================================
// 7. Global Lid Displays & Regional Hardware Codecs (ASUS, Framework 16, Topre)
// ============================================================================

/// Encode ASUS ROG AniMe Matrix (`0x0B05:0x193B`, Report ID `0x5E`, `640B`) init sequence.
#[must_use]
pub fn encode_asus_anime_init() -> ([u8; 640], [u8; 640]) {
    let mut p0 = [0u8; 640];
    p0[0] = 0x5E;
    let magic = b"ASUS Tech.Inc.";
    p0[1..1 + magic.len()].copy_from_slice(magic);
    let mut p1 = [0u8; 640];
    p1[0] = 0x5E;
    p1[1] = 0xC2;
    (p0, p1)
}

/// Encode ASUS ROG AniMe Matrix flush (`[0x5E, 0xC0, 0x03]`).
#[must_use]
pub const fn encode_asus_anime_flush() -> [u8; 640] {
    let mut pkt = [0u8; 640];
    pkt[0] = 0x5E;
    pkt[1] = 0xC0;
    pkt[2] = 0x03;
    pkt
}

/// Encode ASUS ROG AniMe Matrix brightness (`[0x5E, 0xC0, 0x04, level 0..=3]`).
#[must_use]
pub const fn encode_asus_anime_brightness(level_0_to_3: u8) -> [u8; 640] {
    let mut pkt = [0u8; 640];
    pkt[0] = 0x5E;
    pkt[1] = 0xC0;
    pkt[2] = 0x04;
    pkt[3] = if level_0_to_3 > 3 { 3 } else { level_0_to_3 };
    pkt
}

/// Encode ASUS ROG AniMe Matrix enable/disable (`[0x5E, 0xC3, 0x01, 0x00 on | 0x80 off]`).
#[must_use]
pub const fn encode_asus_anime_enable(on: bool) -> [u8; 640] {
    let mut pkt = [0u8; 640];
    pkt[0] = 0x5E;
    pkt[1] = 0xC3;
    pkt[2] = 0x01;
    pkt[3] = if on { 0x00 } else { 0x80 };
    pkt
}

/// Encode ASUS ROG Slash Lighting (`rid = 0x5E` on 2024 `0x193B`; `rid = 0x5D` on 2025 `0x19B6`)
/// 32-byte init pair (`0xD7` + `0xD2`, matching `asusctl/rog-slash/src/usb.rs` `PACKET_SIZE = 32`).
#[must_use]
pub const fn encode_asus_slash_init(report_id: u8) -> ([u8; 32], [u8; 32]) {
    let mut p0 = [0u8; 32];
    p0[0] = report_id;
    p0[1] = 0xD7;
    p0[4] = 0x01;
    p0[5] = 0xAC;
    let mut p1 = [0u8; 32];
    p1[0] = report_id;
    p1[1] = 0xD2;
    p1[2] = 0x02;
    p1[3] = 0x01;
    p1[4] = 0x08;
    p1[5] = 0xAB;
    (p0, p1)
}

/// Encode ASUS ROG Slash Lighting 32-byte enable/disable (`[rid, 0xD8, 0x02, 0x00, 0x01, 0x00|0x80]`).
#[must_use]
pub const fn encode_asus_slash_enable(report_id: u8, on: bool) -> [u8; 32] {
    let mut pkt = [0u8; 32];
    pkt[0] = report_id;
    pkt[1] = 0xD8;
    pkt[2] = 0x02;
    pkt[4] = 0x01;
    pkt[5] = if on { 0x00 } else { 0x80 };
    pkt
}

/// Encode ASUS ROG Slash Lighting 13-byte options (`[rid, 0xD3, 3, 1, 8, 0xAB, 0xFF, 1, en, 6, bri, 0xFF, interval]`).
#[must_use]
pub const fn encode_asus_slash_options(
    report_id: u8,
    enabled: bool,
    brightness: u8,
    interval: u8,
) -> [u8; 13] {
    [
        report_id,
        0xD3,
        0x03,
        0x01,
        0x08,
        0xAB,
        0xFF,
        0x01,
        if enabled { 0x01 } else { 0x00 },
        0x06,
        brightness,
        0xFF,
        interval,
    ]
}

/// Encode Framework Laptop 16 LED Matrix (`0x32AC:0x0020`, USB CDC 64B) brightness (`cmd = 0x00`).
#[must_use]
pub const fn encode_framework16_brightness(brightness: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x32;
    pkt[1] = 0xAC;
    pkt[2] = 0x00;
    pkt[3] = brightness;
    pkt
}

/// Encode one column (`col_x = 0..=8`) of the Framework Laptop 16 `9x34` monochrome LED matrix
/// (`cmd = 0x07` `SendCol`), converting RGB triplets to Rec.601 luma (`(77R + 150G + 29B) >> 8`).
#[must_use]
pub fn encode_framework16_col_from_rgb(col_x: u8, rgb_rows: &[[u8; 3]]) -> Option<[u8; 64]> {
    if col_x > 8 {
        return None;
    }
    let mut pkt = [0u8; 64];
    pkt[0] = 0x32;
    pkt[1] = 0xAC;
    pkt[2] = 0x07;
    pkt[3] = col_x;
    for (y, &[r, g, b]) in rgb_rows.iter().take(34).enumerate() {
        let luma = ((u16::from(r) * 77 + u16::from(g) * 150 + u16::from(b) * 29) >> 8) as u8;
        pkt[4 + y] = luma;
    }
    Some(pkt)
}

/// Encode Framework Laptop 16 LED Matrix commit (`cmd = 0x08` `CommitCols`).
#[must_use]
pub const fn encode_framework16_commit() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x32;
    pkt[1] = 0xAC;
    pkt[2] = 0x08;
    pkt
}

/// Japan Topre Realforce RGB (`0x0853:0x013A`) capacitive APC actuation height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TopreActuationHeight {
    Mm1_5 = 0x00,
    Mm2_2 = 0x01,
    Mm3_0 = 0x02,
}

/// Encode Topre Realforce RGB (`0x0853:0x013A`) global APC actuation height command.
#[must_use]
pub const fn encode_topre_actuation_height(height: TopreActuationHeight) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xAA;
    pkt[1] = 0xAA;
    pkt[2] = 0x21;
    pkt[3] = 0x41;
    pkt[4] = 0x3B;
    pkt[5] = 0x00;
    pkt[6] = height as u8;
    pkt
}

/// Encode Topre Realforce RGB (`0x0853:0x013A`) per-key RGB commit (`0xAA 0xAA 0x44 0x00 0x0D`).
#[must_use]
pub const fn encode_topre_commit() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xAA;
    pkt[1] = 0xAA;
    pkt[2] = 0x44;
    pkt[3] = 0x00;
    pkt[4] = 0x0D;
    pkt
}

// ============================================================================
// 8. Wave 4 Codecs: Monitors, Chassis ARGB Hubs, Handhelds, Canada ZSA & EU Dygma
// ============================================================================

/// Samsung Odyssey Neo G9 (`SAM747B`) undocumented DDC/CI VCP codes for Core Lighting.
pub const SAMSUNG_ODYSSEY_VCP_SOURCE: u8 = 0xF8;
pub const SAMSUNG_ODYSSEY_VCP_EFFECT: u8 = 0xF9;
pub const SAMSUNG_ODYSSEY_VCP_PALETTE: u8 = 0xFA;
/// Sentinel returned by `0xF9`/`0xFA` when Core Lighting is off or in read-only CoreSync (`0xF8=0x03`).
pub const SAMSUNG_ODYSSEY_VCP_INVALID_SENTINEL: u8 = 0xFD;

/// Encode a Samsung Odyssey DDC/CI palette index (`row = 0..=3`, `col = 0..=12`, max `51`).
#[must_use]
pub const fn encode_samsung_odyssey_vcp_palette(row_0_to_3: u8, col_0_to_12: u8) -> Option<u8> {
    if row_0_to_3 > 3 || col_0_to_12 > 12 {
        return None;
    }
    Some(row_0_to_3 * 13 + col_0_to_12)
}

/// Encode an Alienware Microchip monitor (`AW3423DW` `0x100B`, `AW3225QF` `0x1013`, `AW2725DF` `0x1014`)
/// 65-byte DDC-over-HID color frame (`0x92 0x37`, padded `0xFF`, XOR checksum seeded with `0x6E`).
#[must_use]
pub fn encode_alienware_monitor_microchip_color(zone_mask: u8, rgb: [u8; 3]) -> [u8; 65] {
    let mut body = [0x51, 0x87, 0xD0, 0x04, zone_mask, rgb[0], rgb[1], rgb[2], 0x64, 0x00];
    let mut chk = 0x6Eu8;
    for &b in &body[0..9] {
        chk ^= b;
    }
    body[9] = chk;
    let mut pkt = [0xFFu8; 65];
    pkt[0] = 0x00;
    pkt[1] = 0x92;
    pkt[2] = 0x37;
    pkt[3] = body.len() as u8;
    pkt[4] = 0x00;
    pkt[5..15].copy_from_slice(&body);
    pkt
}

/// Encode a legacy Alienware monitor (`AW3418DW/HW` `0x0424:0x274A/B`) 65-byte color packet.
#[must_use]
pub const fn encode_alienware_monitor_legacy_color(zone_mask: u8, rgb: [u8; 3]) -> [u8; 65] {
    let mut pkt = [0xFFu8; 65];
    pkt[0] = 0x00;
    pkt[1] = 0x92;
    pkt[2] = 0x48;
    pkt[3] = 0x05;
    pkt[4] = 0x00;
    pkt[5] = 0x04;
    pkt[6] = zone_mask;
    pkt[7] = rgb[0];
    pkt[8] = rgb[1];
    pkt[9] = rgb[2];
    pkt
}

/// Encode Gigabyte AORUS FO-series OLED monitor (`0x048D:0x8295`, `UsagePage 0xFF89`)
/// 64-byte `0xCC 0x21` static color Feature report + `0xCC 0x28 0x03` apply report.
#[must_use]
pub fn encode_aorus_monitor_static(rgb: [u8; 3], brightness_pct: u8) -> ([u8; 64], [u8; 64]) {
    let mut effect = [0u8; 64];
    effect[0] = 0xCC;
    effect[1] = 0x21;
    // Zone select 0 = 0xFFFFFFFE LE, zone select 1 = 0x000001FF LE
    effect[2..6].copy_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
    effect[6..10].copy_from_slice(&0x0000_01FFu32.to_le_bytes());
    effect[11] = 0x01; // Mode 1 = Static
    let bri = brightness_pct.min(100);
    effect[12] = bri;
    effect[13] = 0x00;
    let color_u32 = (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]);
    effect[14..18].copy_from_slice(&color_u32.to_le_bytes());

    let mut apply = [0u8; 64];
    apply[0] = 0xCC;
    apply[1] = 0x28;
    apply[2] = 0x03;
    (effect, apply)
}

/// Encode Philips Evnia 49 Ambiglow (`0x0CF2:0xB201`, ENE KB7730, reg `0xE100`) 132-byte
/// 44-LED RGB framebuffer.
#[must_use]
pub fn encode_philips_evnia_framebuffer(leds: &[[u8; 3]]) -> [u8; 132] {
    let mut fb = [0u8; 132];
    for (i, &[r, g, b]) in leds.iter().take(44).enumerate() {
        let off = i * 3;
        fb[off] = r;
        fb[off + 1] = g;
        fb[off + 2] = b;
    }
    fb
}

/// Encode DeepCool LQ240/LQ360 Digital Display (`0x3633:0x000D`, 64B Output) live telemetry frame.
#[must_use]
pub fn encode_deepcool_lq_display(
    watts: u16,
    temp: f32,
    fahrenheit: bool,
    cpu_load_pct: u8,
    mhz: u16,
) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x10;
    pkt[1..7].copy_from_slice(&[0x68, 0x01, 0x08, 0x0C, 0x01, 0x02]);
    pkt[7..9].copy_from_slice(&watts.to_be_bytes());
    pkt[9] = u8::from(fahrenheit);
    let safe_temp = if temp.is_finite() { temp } else { 0.0 };
    pkt[10..14].copy_from_slice(&safe_temp.to_be_bytes());
    pkt[14] = cpu_load_pct.min(100);
    pkt[15..17].copy_from_slice(&mhz.to_be_bytes());
    let mut sum = 0u8;
    for &b in &pkt[1..17] {
        sum = sum.wrapping_add(b);
    }
    pkt[17] = sum;
    pkt[18] = 0x16;
    pkt
}

/// Encode MSI Claw / Claw 8 AI+ (`0x0DB0:0x1901..=0x1904`) wake (`DisableDevice = 0`) or sleep
/// (`DisableDevice = 1`) 64-byte HID report (`0x0F 00 00 3C 2D <0|1>`), recovering units stuck
/// in offline PID `0x1902` after Windows/MSI Center M resume.
#[must_use]
pub const fn encode_msi_claw_wake_sleep(wake: bool) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x0F;
    pkt[3] = 0x3C;
    pkt[4] = 0x2D;
    pkt[5] = if wake { 0x00 } else { 0x01 };
    pkt
}

/// Encode ASUS ROG Ally / Ally X (`0x0B05:0x1ABE`/`0x1B4C`, `UsagePage 0xFF31`, `Usage 0x0079`)
/// 17-byte `0x5D 0xB3` static color stage + `0x5D 0xB4` commit Feature reports.
#[must_use]
pub const fn encode_rog_ally_static(rgb: [u8; 3]) -> ([u8; 17], [u8; 17]) {
    let mut stage = [0u8; 17];
    stage[0] = 0x5D;
    stage[1] = 0xB3;
    stage[2] = 0x00;
    stage[3] = 0x00; // Static
    stage[4] = rgb[0];
    stage[5] = rgb[1];
    stage[6] = rgb[2];
    stage[7] = 0xE1; // Low speed
    stage[8] = 0x00; // Right dir
    stage[10] = rgb[0];
    stage[11] = rgb[1];
    stage[12] = rgb[2];
    let mut commit = [0u8; 17];
    commit[0] = 0x5D;
    commit[1] = 0xB4;
    (stage, commit)
}

/// Encode a Canada ZSA Technology Labs (Voyager / Moonlander / ErgoDox EZ, `VID 0x3297`)
/// 32-byte Oryx WebHID Raw HID packet (`UsagePage 0xFF60`, `Usage 0x61`), padded with `0xFE`.
#[must_use]
pub fn encode_zsa_oryx_packet(cmd_id: u8, payload: &[u8]) -> [u8; 32] {
    let mut pkt = [0xFEu8; 32];
    pkt[0] = cmd_id;
    let take = payload.len().min(31);
    pkt[1..1 + take].copy_from_slice(&payload[..take]);
    pkt
}

/// Encode ZSA Oryx `GET_PROTOCOL_VERSION` probe (32 bytes of `0xFE`; protocol v`0x04`).
#[must_use]
pub const fn encode_zsa_oryx_get_protocol_version() -> [u8; 32] {
    [0xFEu8; 32]
}

/// Encode a Spain/EU Dygma Raise / Defy Focus USB-CDC ASCII serial command for single-LED RGB
/// (`led.at <idx> <r> <g> <b>\n`). Volatile RAM update; do not loop EEPROM commands (`palette`).
#[must_use]
pub fn encode_dygma_focus_led_at(led_idx: u16, rgb: [u8; 3]) -> String {
    format!("led.at {} {} {} {}\n", led_idx, rgb[0], rgb[1], rgb[2])
}

/// Encode a Dygma Focus USB-CDC command setting all LEDs (`led.setAll <r> <g> <b>\n`).
#[must_use]
pub fn encode_dygma_focus_led_all(rgb: [u8; 3]) -> String {
    format!("led.setAll {} {} {}\n", rgb[0], rgb[1], rgb[2])
}

/// Encode a Dygma Focus RAM-only layer activation (`layer.activate <n>\n`, zero flash wear).
#[must_use]
pub fn encode_dygma_focus_layer_activate(layer: u8) -> String {
    format!("layer.activate {layer}\n")
}

// ============================================================================
// 9. Emergent Universal Wire Algebra & Desktop Motherboard USB-HID Codecs
// ============================================================================

/// Hardware wire color-channel permutation shared across 35+ silicon families.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorOrder {
    /// Standard `R, G, B` (ASUS `0x5D`/`0xEC`, Lenovo, Alienware, Razer, LG UltraGear).
    Rgb,
    /// `G, R, B` (WS2812B native, NZXT Hue 2 / Kraken, ASRock Polychrome default).
    Grb,
    /// `R, B, G` (Lian Li SL-Infinity `0xE0`, legacy ASUS `0xFFA0` monitors).
    Rbg,
    /// `B, G, R` (Gigabyte `0x00RRGGBB` LE, planar `IT8291E` rows).
    Bgr,
}

impl ColorOrder {
    /// Permute canonical `[R, G, B]` into hardware wire byte order without heap allocation.
    #[must_use]
    pub const fn pack(self, rgb: [u8; 3]) -> [u8; 3] {
        match self {
            Self::Rgb => [rgb[0], rgb[1], rgb[2]],
            Self::Grb => [rgb[1], rgb[0], rgb[2]],
            Self::Rbg => [rgb[0], rgb[2], rgb[1]],
            Self::Bgr => [rgb[2], rgb[1], rgb[0]],
        }
    }
}

/// Zero-allocation wire checksum primitives unifying Razer, Alienware, DeepCool, and EVision.
pub mod wire_checksum {
    /// XOR over `bytes` starting from `seed` (`0x00` for Razer 90B; `0x6E` for Alienware DDC-over-HID).
    #[must_use]
    pub fn xor_seeded(seed: u8, bytes: &[u8]) -> u8 {
        bytes.iter().fold(seed, |acc, &b| acc ^ b)
    }

    /// Wrapping `u8` additive sum (`mod 256`, used by DeepCool LQ display frames).
    #[must_use]
    pub fn sum_u8(bytes: &[u8]) -> u8 {
        bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b))
    }

    /// Wrapping `u16` additive sum (stored LE, used by EVision/Redragon/ATK `0x04` frames).
    #[must_use]
    pub fn sum_u16_le(bytes: &[u8]) -> [u8; 2] {
        let sum = bytes
            .iter()
            .fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
        sum.to_le_bytes()
    }
}

/// Encode ASUS Aura USB Motherboard (`0x0B05:0x18F3`/`0x1939`/`0x19AF`/`0x1AA6`/`0x1BED`)
/// 65-byte `0xEC 0x40` direct RGB frame (exact same `0xEC` silicon lineage as ASUS ROG Swift OLED!).
/// Supports >255 LEDs via the `0x10` 8-bit overflow flag and latches on `apply = true` (`0x80`).
#[must_use]
pub fn encode_asus_aura_mobo_direct_frame(
    direct_channel: u8,
    led_offset: u16,
    leds: &[[u8; 3]],
    apply: bool,
) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    let count = leds.len().min(20);
    let mut cmd = direct_channel & 0x0F;
    if apply {
        cmd |= 0x80;
    }
    if led_offset > 255 {
        cmd |= 0x10;
    }
    pkt[0] = 0xEC;
    pkt[1] = 0x40;
    pkt[2] = cmd;
    pkt[3] = (led_offset & 0xFF) as u8;
    pkt[4] = count as u8;
    for (i, &[r, g, b]) in leds.iter().take(count).enumerate() {
        let off = 5 + i * 3;
        pkt[off] = r;
        pkt[off + 1] = g;
        pkt[off + 2] = b;
    }
    pkt
}

/// Encode Gigabyte RGB Fusion 2.0 USB Motherboard (`0x048D:0x8297`/`0x8950`/`0x5702`/`0x5711`)
/// 64-byte `0xCC 0x32` ARGB header built-in-effect disable / streaming enable Feature report.
#[must_use]
pub const fn encode_gigabyte_fusion2_stream_enable(header_bitmask: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xCC;
    pkt[1] = 0x32;
    pkt[2] = header_bitmask;
    pkt
}

/// Encode Gigabyte RGB Fusion 2.0 USB Motherboard 64-byte `0xCC <header>` volatile per-LED
/// streaming Feature report (`header`: `0x58` D_LED1, `0x59` D_LED2, `0x62..=0x65` D_LED3/4/ONBOARD;
/// up to 19 LEDs per packet, byte-offset `led_start * 3`, configurable [`ColorOrder`]).
#[must_use]
pub fn encode_gigabyte_fusion2_direct_frame(
    header: u8,
    led_start: u16,
    leds: &[[u8; 3]],
    order: ColorOrder,
) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    let count = leds.len().min(19);
    let byte_off = led_start.saturating_mul(3);
    pkt[0] = 0xCC;
    pkt[1] = header;
    pkt[2..4].copy_from_slice(&byte_off.to_le_bytes());
    pkt[4] = (count * 3) as u8;
    for (i, &rgb) in leds.iter().take(count).enumerate() {
        let packed = order.pack(rgb);
        let off = 5 + i * 3;
        pkt[off] = packed[0];
        pkt[off + 1] = packed[1];
        pkt[off + 2] = packed[2];
    }
    pkt
}

// ============================================================================
// 10. Wave 6: PMBus-over-HID PSUs, UPS Safety, Ambient LAN, Standing Desks & Studio
// ============================================================================

/// Decode PMBus / SMBus 16-bit LINEAR11 floating-point (`exp` = 5-bit signed `[15:11]`,
/// `mant` = 11-bit signed `[10:0]`), computing `mant * scale * 2^exp` with exact sign extension
/// (matching the Dec 2026 Linux `corsair-psu.c` UB-free fix).
#[must_use]
pub const fn decode_pmbus_linear11(raw: u16, scale: i64) -> i64 {
    let exp = ((raw as i16) >> 11) as i32;
    let mant = (((raw & 0x07FF) << 5) as i16 >> 5) as i128;
    let scaled = mant.saturating_mul(scale as i128);
    let val = if exp >= 0 {
        scaled.saturating_mul(1i128 << (exp as u32))
    } else {
        scaled / (1i128 << ((-exp) as u32))
    };
    if val > i64::MAX as i128 {
        i64::MAX
    } else if val < i64::MIN as i128 {
        i64::MIN
    } else {
        val as i64
    }
}

/// Encode Corsair HXi / RMi Digital PSU (`0x1B1C:0x1C03..=0x1C27`) 64-byte `PSU_CMD_INIT` (`0xFE`).
/// Note swapped byte order `[0xFE, 0x03, 0x00, ...]` required on probe and post-resume.
#[must_use]
pub const fn encode_corsair_psu_init() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0xFE;
    pkt[1] = 0x03;
    pkt
}

/// Encode Corsair PSU `PSU_CMD_SELECT_RAIL` (`0x00`: `0` = +12V, `1` = +5V, `2` = +3.3V).
#[must_use]
pub const fn encode_corsair_psu_select_rail(rail_0_to_2: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x02;
    pkt[1] = 0x00;
    pkt[2] = if rail_0_to_2 > 2 { 2 } else { rail_0_to_2 };
    pkt
}

/// Encode a read-only Corsair PSU PMBus query (`0x8B` rail V, `0x8C` rail A, `0x96` rail W,
/// `0xEE` total W, `0x8D`/`0x8E` VRM/case temp, `0x90` fan RPM).
#[must_use]
pub const fn encode_corsair_psu_read(cmd: u8) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x03;
    pkt[1] = cmd;
    pkt
}

/// Verify whether a 32-bit USB-IF HID Power Device / UPS usage is safe for read-only telemetry
/// (blocks power-cut / shutdown / reboot trigger usages: `0x00840056` DelayBeforeStartup,
/// `0x00840057` DelayBeforeShutdown, `0xFF86007C` APCDelayBeforeReboot, `0xFF86007D` APCDelayBeforeShutdown).
#[must_use]
pub const fn is_ups_hid_usage_read_only_safe(full_usage: u32) -> bool {
    !matches!(
        full_usage,
        0x0084_0056 | 0x0084_0057 | 0xFF86_007C | 0xFF86_007D
    )
}

/// Decoded live USB-C PD power meter sample (ChargerLAB POWER-Z KM003C `0x5FC9:0x0063`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerMeterSample {
    pub vbus_mv: u32,
    pub ibus_ma: i32,
    pub temp_mc: i32,
}

/// Decode a 44+ byte ChargerLAB POWER-Z KM003C USB Bulk ADC response (`powerz.c` layout).
#[must_use]
pub fn decode_km003c_adc_packet(pkt: &[u8]) -> Option<PowerMeterSample> {
    if pkt.len() < 44 {
        return None;
    }
    let v_raw = u32::from_le_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
    let i_raw = i32::from_le_bytes([pkt[12], pkt[13], pkt[14], pkt[15]]);
    let temp_mc = i32::from(pkt[33]) * 2000 + (i32::from(pkt[32]) * 1000) / 128;
    Some(PowerMeterSample {
        vbus_mv: v_raw / 1000,
        ibus_ma: i_raw / 1000,
        temp_mc,
    })
}

/// Encode a zero-cloud Nanoleaf External Control v2 UDP packet (port `60222`, Big-Endian):
/// `u16be nPanels` + repeated `(panelId u16be, R, G, B, W=0, transition_100ms u16be)`.
#[must_use]
pub fn encode_nanoleaf_v2_udp(panels: &[(u16, [u8; 3], u16)]) -> Vec<u8> {
    let count = panels.len().min(u16::MAX as usize);
    let mut out = Vec::with_capacity(2 + count * 8);
    out.extend_from_slice(&(count as u16).to_be_bytes());
    for &(panel_id, [r, g, b], transition_100ms) in panels.iter().take(count) {
        out.extend_from_slice(&panel_id.to_be_bytes());
        out.push(r);
        out.push(g);
        out.push(b);
        out.push(0); // W ignored by firmware
        out.extend_from_slice(&transition_100ms.to_be_bytes());
    }
    out
}

/// Encode a 52-byte Philips Hue Entertainment API v2 (`HueStream` v2.0, DTLS port `2100`) header.
#[must_use]
pub fn encode_hue_stream_v2_header(area_uuid_36: &[u8; 36], seq: u8, xy_mode: bool) -> [u8; 52] {
    let mut hdr = [0u8; 52];
    hdr[0..9].copy_from_slice(b"HueStream");
    hdr[9] = 0x02;
    hdr[10] = 0x00;
    hdr[11] = seq;
    hdr[14] = u8::from(xy_mode);
    hdr[16..52].copy_from_slice(area_uuid_36);
    hdr
}

/// Encode one 7-byte Philips Hue Entertainment v2 channel entry (`id u8` + `R, G, B` expanded to `u16be`).
#[must_use]
pub const fn encode_hue_stream_v2_channel(channel_id: u8, rgb: [u8; 3]) -> [u8; 7] {
    let r = ((rgb[0] as u16) << 8) | (rgb[0] as u16);
    let g = ((rgb[1] as u16) << 8) | (rgb[1] as u16);
    let b = ((rgb[2] as u16) << 8) | (rgb[2] as u16);
    [
        channel_id,
        (r >> 8) as u8,
        (r & 0xFF) as u8,
        (g >> 8) as u8,
        (g & 0xFF) as u8,
        (b >> 8) as u8,
        (b & 0xFF) as u8,
    ]
}

/// Encode one Twinkly Local UDP Real-Time v3 fragment (port `7777`, max 300 RGB LEDs = 900B payload).
#[must_use]
pub fn encode_twinkly_v3_fragment(token_8: &[u8; 8], frag_idx: u8, leds: &[[u8; 3]]) -> Vec<u8> {
    let take = leds.len().min(300);
    let mut out = Vec::with_capacity(12 + take * 3);
    out.push(0x03);
    out.extend_from_slice(token_8);
    out.push(0x00);
    out.push(0x00);
    out.push(frag_idx);
    for &[r, g, b] in leds.iter().take(take) {
        out.push(r);
        out.push(g);
        out.push(b);
    }
    out
}

/// Decode a Jiecang / UPLIFT / Jarvis standing-desk height report frame
/// (`0xF2 0xF2 0x01 0x03 <height u16be> <flags> <sum mod 256> 0x7E`), verifying checksum & framing.
#[must_use]
pub fn decode_jiecang_desk_height(frame: &[u8]) -> Option<u16> {
    if frame.len() < 9 || frame[0] != 0xF2 || frame[1] != 0xF2 || frame[2] != 0x01 || frame[3] != 0x03 || frame[8] != 0x7E {
        return None;
    }
    let expected = wire_checksum::sum_u8(&frame[2..7]);
    if frame[7] != expected {
        return None;
    }
    Some(u16::from_be_bytes([frame[4], frame[5]]))
}

/// Encode Razer Audio Mixer (`0x1532:0x053E`) mandatory 64-byte fader-reporting unlock packet
/// (`07 00 1F 00 00 00 02 0F 15 00 01`, byte `62 = 0x00` per hardware protocol).
#[must_use]
pub const fn encode_razer_mixer_fader_unlock() -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x07;
    pkt[2] = 0x1F;
    pkt[6] = 0x02;
    pkt[7] = 0x0F;
    pkt[8] = 0x15;
    pkt[10] = 0x01;
    pkt
}

/// Encode Loupedeck Live / CT / Razer Stream Controller pseudo-WS `SET_COLOR` (`0x02`) frame.
/// Rejects `tx_id == 0` (device firmware silently ignores transaction ID 0).
#[must_use]
pub const fn encode_loupedeck_set_color(tx_id: u8, btn_id: u8, rgb: [u8; 3]) -> Option<[u8; 13]> {
    if tx_id == 0 {
        return None;
    }
    // Outer 6B WS frame (`0x82, 0x80+7, 0,0,0,0`) + inner 3B (`7, 0x02, tx_id`) + 4B (`btn, R, G, B`)
    Some([0x82, 0x87, 0, 0, 0, 0, 0x07, 0x02, tx_id, btn_id, rgb[0], rgb[1], rgb[2]])
}

/// Encode Creative Sound BlasterX G6 (`0x041E:0x3256`) `CTSPP 0x5A 0x3A` static RGB report
/// with explicit leading `0x00` Report ID (`65B`, wire order **`A, B, G, R`**).
#[must_use]
pub const fn encode_creative_g6_static_rgb(rgb: [u8; 3], alpha: u8) -> [u8; 65] {
    let mut pkt = [0u8; 65];
    pkt[0] = 0x00; // Unnumbered Report ID for hidapi/hidraw
    pkt[1] = 0x5A;
    pkt[2] = 0x3A;
    pkt[3] = 0x09;
    pkt[4] = 0x0A;
    pkt[6] = 0x03;
    pkt[7] = 0x01;
    pkt[8] = 0x01;
    pkt[9] = alpha;
    pkt[10] = rgb[2]; // B
    pkt[11] = rgb[1]; // G
    pkt[12] = rgb[0]; // R
    pkt
}

/// One parsed device record from a Linux `hid-recorder(1)` (`hid-tools` / `udev-hid-bpf`) capture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HidRecorderDevice {
    pub name: String,
    pub bus: HidBus,
    pub vid: u16,
    pub pid: u16,
    pub report_descriptor: Vec<u8>,
}

/// Parse plaintext `hid-recorder(1)` captures (`N:`, `I: <bus> <vid> <pid>`, `R: <len> <hex bytes>`)
/// so real-world `.hid` bug-report dumps and `udev-hid-bpf` fixtures can be ingested directly into
/// Neuron's HID descriptor parser and classifier without external dependencies.
#[must_use]
pub fn parse_hid_recorder_text(text: &str) -> Vec<HidRecorderDevice> {
    let mut devices = Vec::new();
    let mut cur: Option<HidRecorderDevice> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("D:") {
            let _ = rest;
            if let Some(done) = cur.take() {
                if !done.report_descriptor.is_empty() {
                    devices.push(done);
                }
            }
            cur = Some(HidRecorderDevice::default());
            continue;
        }
        let dev = cur.get_or_insert_with(HidRecorderDevice::default);
        if let Some(rest) = line.strip_prefix("N:") {
            dev.name = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("I:") {
            let mut parts = rest.split_whitespace();
            if let (Some(b), Some(v), Some(p)) = (parts.next(), parts.next(), parts.next()) {
                if let (Ok(bus_id), Ok(vid), Ok(pid)) = (
                    u16::from_str_radix(b, 16),
                    u16::from_str_radix(v, 16),
                    u16::from_str_radix(p, 16),
                ) {
                    dev.bus = match bus_id {
                        0x0003 => HidBus::Usb,
                        0x0018 => HidBus::I2c,
                        0x0005 => HidBus::Bluetooth,
                        other => HidBus::Other(other),
                    };
                    dev.vid = vid;
                    dev.pid = pid;
                }
            }
        } else if let Some(rest) = line.strip_prefix("R:") {
            let mut parts = rest.split_whitespace();
            // First token is decimal byte length; remaining tokens are hex bytes.
            if parts.next().is_some() {
                for tok in parts {
                    if let Ok(byte) = u8::from_str_radix(tok, 16) {
                        dev.report_descriptor.push(byte);
                    }
                }
            }
        }
    }
    if let Some(done) = cur {
        if !done.report_descriptor.is_empty() {
            devices.push(done);
        }
    }
    devices
}


// ─────────────────────────────────────────────────────────────────────────────
// Wave 9: Reverse-Engineered Cooling, Fan & Zero-Driver USB-HID Sensor Codecs
// ─────────────────────────────────────────────────────────────────────────────

/// Razer Laptop Cooling Pad (`1532:0F43`, RC21-0230) fan RPM setter (`0x0D/0x01`, `tx 0x02`).
/// Clamps to hardware range `500..=3200 RPM` in 50 RPM steps (`raw = 10..=64`).
/// Matches Benson5650 / ehog / hbmartin wire captures (`data_size = 0x03`, `CRC = raw ^ 0x0B`).
#[must_use]
pub fn encode_razer_cooling_pad_fan_rpm_set(rpm: u16) -> [u8; 90] {
    let raw = rpm.clamp(500, 3200) / 50;
    let [lo, hi] = raw.to_le_bytes();
    let mut pkt = build_razer_90b_packet(0x02, 0x0D, 0x01, &[0x01, 0x05, lo, hi]);
    // Wire captures send `data_size = 0x03` on 0x0D/0x01; preserve exact wire byte and recompute CRC.
    pkt[5] = 0x03;
    pkt[88] = wire_checksum::xor_seeded(0, &pkt[2..88]);
    pkt
}

/// Razer Laptop Cooling Pad (`1532:0F43`) fan off / release (`0x0D/0x10`, `tx 0x02`).
/// Stops the fan while leaving the 18-LED Chroma underglow active (`CRC = 0x18`).
#[must_use]
pub fn encode_razer_cooling_pad_fan_off() -> [u8; 90] {
    let mut pkt = build_razer_90b_packet(0x02, 0x0D, 0x10, &[0x00, 0x06, 0x00, 0x00]);
    pkt[5] = 0x03;
    pkt[88] = wire_checksum::xor_seeded(0, &pkt[2..88]);
    pkt
}

/// Decode echoed commanded fan RPM from a 91-byte `GET_FEATURE` reply on `1532:0F43`
/// (the Cooling Pad has no physical tachometer; `buf[11..13]` LE16 * 50 echoes the last setpoint).
#[must_use]
pub fn decode_razer_cooling_pad_echo_rpm(report91: &[u8]) -> Option<u16> {
    if report91.len() < 13 || report91[1] != 0x02 || report91[7] != 0x0D || report91[8] != 0x01 {
        return None;
    }
    let raw = u16::from_le_bytes([report91[11], report91[12]]);
    raw.checked_mul(50)
}

/// Razer Laptop Cooling Pad (`1532:0F43`) hardware-verified static RGB (`0x0F/0x02`, `VARSTORE=1`, `ZERO_LED`).
#[must_use]
pub fn encode_razer_cooling_pad_static_rgb(rgb: [u8; 3]) -> [u8; 90] {
    build_razer_90b_packet(
        0x02,
        0x0F,
        0x02,
        &[0x01, 0x00, 0x01, 0x00, 0x00, 0x01, rgb[0], rgb[1], rgb[2]],
    )
}

/// Razer Laptop Cooling Pad (`1532:0F43`) hardware-verified brightness (`0x0F/0x04`).
#[must_use]
pub fn encode_razer_cooling_pad_brightness(brightness: u8) -> [u8; 90] {
    build_razer_90b_packet(0x02, 0x0F, 0x04, &[0x01, 0x00, brightness])
}

/// Operating modes for the 8-channel Razer PWM PC Fan Controller (`1532:0F3C`, mainline Linux `hwmon` v6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RazerPwmFanMode {
    Manual = 0x04,
    Quiet = 0x05,
    Normal = 0x06,
    Performance = 0x07,
}

/// Razer PWM PC Fan Controller (`1532:0F3C`) fan presence & 3/4-wire type query (`0x00/0xB5`).
#[must_use]
pub fn encode_razer_pwm_fan_info_get(seq: u8) -> [u8; 90] {
    let tx = (seq % 31).saturating_add(1);
    let mut pkt = build_razer_90b_packet(tx, 0x00, 0xB5, &[]);
    pkt[5] = 80;
    pkt[88] = wire_checksum::xor_seeded(0, &pkt[2..88]);
    pkt
}

/// Razer PWM PC Fan Controller (`1532:0F3C`) channel mode setter (`0x0D/0x02`, `channel 0..8`).
#[must_use]
pub fn encode_razer_pwm_fan_mode_set(seq: u8, channel: u8, mode: RazerPwmFanMode) -> Option<[u8; 90]> {
    if channel >= 8 {
        return None;
    }
    let tx = (seq % 31).saturating_add(1);
    Some(build_razer_90b_packet(tx, 0x0D, 0x02, &[0x01, channel + 5, mode as u8, 0x00]))
}

/// Razer PWM PC Fan Controller (`1532:0F3C`) manual duty cycle setter (`0x0D/0x0D`, `0..=100%`).
/// Note: firmware rounds any non-zero duty `< 33%` up to `33%`; `0%` disables the fan.
#[must_use]
pub fn encode_razer_pwm_fan_duty_set(seq: u8, channel: u8, percent: u8) -> Option<[u8; 90]> {
    if channel >= 8 {
        return None;
    }
    let tx = (seq % 31).saturating_add(1);
    Some(build_razer_90b_packet(tx, 0x0D, 0x0D, &[0x01, channel + 5, percent.min(100)]))
}

/// Razer PWM PC Fan Controller (`1532:0F3C`) tachometer RPM query (`0x0D/0x81`, `channel 0..8`).
#[must_use]
pub fn encode_razer_pwm_fan_rpm_get(seq: u8, channel: u8) -> Option<[u8; 90]> {
    if channel >= 8 {
        return None;
    }
    let tx = (seq % 31).saturating_add(1);
    let mut pkt = build_razer_90b_packet(tx, 0x0D, 0x81, &[0x01, channel + 5]);
    pkt[5] = 6;
    pkt[88] = wire_checksum::xor_seeded(0, &pkt[2..88]);
    Some(pkt)
}

/// Decode real tachometer RPM (`be32` at `pkt90[10..14]`) from a `0x0D/0x81` reply on `1532:0F3C`.
#[must_use]
pub fn decode_razer_pwm_fan_rpm_reply(pkt90: &[u8; 90]) -> Option<u32> {
    if pkt90[0] != 0x02 || pkt90[6] != 0x0D || pkt90[7] != 0x81 {
        return None;
    }
    Some(u32::from_be_bytes([pkt90[10], pkt90[11], pkt90[12], pkt90[13]]))
}

/// Supported Aquacomputer USB-HID sensor controllers (`VID 0x0C70`, `aquacomputer_d5next.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AquacomputerKind {
    Quadro,       // 0xF00D
    D5Next,       // 0xF00E
    Farbwerk360,  // 0xF010
    Octo,         // 0xF011
    HighFlowNext, // 0xF012
}

/// Decoded single Aquacomputer fan/pump telemetry channel (10-byte stride, big-endian).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AquacomputerFanTelemetry {
    pub voltage_mv: u32,
    pub current_ma: u16,
    pub power_cw: u16,
    pub rpm: u16,
}

/// Decoded passive HID Input Report `0x01` telemetry from an Aquacomputer controller (`VID 0x0C70`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AquacomputerTelemetry {
    pub coolant_temp_cdeg: Option<i16>,
    pub external_temp_cdeg: Option<i16>,
    pub flow_dl_per_hour: Option<u16>,
    pub water_quality_pct: Option<u16>,
    pub dissipated_power_w: Option<u16>,
    pub conductivity_ns_cm: Option<u16>,
    pub v12_mv: Option<u32>,
    pub v5_mv: Option<u32>,
    pub fans: Vec<AquacomputerFanTelemetry>,
}

fn read_be16(buf: &[u8], off: usize) -> Option<u16> {
    let slice = buf.get(off..off + 2)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_aqc_temp_cdeg(buf: &[u8], off: usize) -> Option<i16> {
    let raw = read_be16(buf, off)?;
    if raw == 0x7FFF {
        None
    } else {
        Some(raw as i16)
    }
}

fn read_aqc_fan(buf: &[u8], base: usize) -> Option<AquacomputerFanTelemetry> {
    Some(AquacomputerFanTelemetry {
        voltage_mv: u32::from(read_be16(buf, base + 0x02)?) * 10,
        current_ma: read_be16(buf, base + 0x04)?,
        power_cw: read_be16(buf, base + 0x06)?,
        rpm: read_be16(buf, base + 0x08)?,
    })
}

/// Decode passive HID Input Report `0x01` from Aquacomputer controllers (`drivers/hwmon/aquacomputer_d5next.c`).
#[must_use]
pub fn decode_aquacomputer_report(kind: AquacomputerKind, report: &[u8]) -> Option<AquacomputerTelemetry> {
    if report.first().copied() != Some(0x01) {
        return None;
    }
    let mut out = AquacomputerTelemetry::default();
    match kind {
        AquacomputerKind::D5Next => {
            if report.len() < 0x76 {
                return None;
            }
            out.v12_mv = read_be16(report, 0x37).map(|v| u32::from(v) * 10);
            out.v5_mv = read_be16(report, 0x39).map(|v| u32::from(v) * 10);
            out.coolant_temp_cdeg = read_aqc_temp_cdeg(report, 0x57);
            if let Some(pump) = read_aqc_fan(report, 0x6C) {
                out.fans.push(pump);
            }
            if let Some(fan) = read_aqc_fan(report, 0x5F) {
                out.fans.push(fan);
            }
        }
        AquacomputerKind::Quadro => {
            if report.len() < 0xA1 {
                return None;
            }
            out.coolant_temp_cdeg = read_aqc_temp_cdeg(report, 0x34);
            out.flow_dl_per_hour = read_be16(report, 0x6E);
            for off in [0x70, 0x7D, 0x8A, 0x97] {
                if let Some(f) = read_aqc_fan(report, off) {
                    out.fans.push(f);
                }
            }
        }
        AquacomputerKind::Octo => {
            if report.len() < 0xE2 {
                return None;
            }
            out.coolant_temp_cdeg = read_aqc_temp_cdeg(report, 0x3D);
            out.flow_dl_per_hour = read_be16(report, 0x7B);
            for off in [0x7D, 0x8A, 0x97, 0xA4, 0xB1, 0xBE, 0xCB, 0xD8] {
                if let Some(f) = read_aqc_fan(report, off) {
                    out.fans.push(f);
                }
            }
        }
        AquacomputerKind::Farbwerk360 => {
            if report.len() < 0x5A {
                return None;
            }
            out.coolant_temp_cdeg = read_aqc_temp_cdeg(report, 0x32);
        }
        AquacomputerKind::HighFlowNext => {
            if report.len() < 101 {
                return None;
            }
            out.flow_dl_per_hour = read_be16(report, 81);
            out.coolant_temp_cdeg = read_aqc_temp_cdeg(report, 85);
            out.external_temp_cdeg = read_aqc_temp_cdeg(report, 87);
            out.water_quality_pct = read_be16(report, 89);
            out.dissipated_power_w = if out.external_temp_cdeg.is_some() {
                read_be16(report, 91)
            } else {
                None
            };
            out.conductivity_ns_cm = read_be16(report, 95);
            out.v5_mv = read_be16(report, 97).map(|v| u32::from(v) * 10);
        }
    }
    Some(out)
}

/// Decoded NZXT Kraken X3 / Z3 / 2023 / Elite HID Input Report `0x75` (`drivers/hwmon/nzxt-kraken3.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NzxtKrakenTelemetry {
    /// Liquid temperature in tenths of °C (e.g. `324` = `32.4 °C`).
    pub liquid_temp_ddeg: u16,
    pub pump_rpm: u16,
    pub pump_duty_pct: u8,
    pub fan_rpm: Option<u16>,
    pub fan_duty_pct: Option<u8>,
}

/// Decode NZXT Kraken `0x75` status report. Returns `None` on wrong ID, short packet, or `0xFF/0xFF` fault sentinel.
#[must_use]
pub fn decode_nzxt_kraken_status(report: &[u8], has_fan_channel: bool) -> Option<NzxtKrakenTelemetry> {
    if report.len() < 20 || report[0] != 0x75 {
        return None;
    }
    if report[15] == 0xFF && report[16] == 0xFF {
        return None;
    }
    let liquid_temp_ddeg = u16::from(report[15]) * 10 + u16::from(report[16]);
    let pump_rpm = u16::from_le_bytes([report[17], report[18]]);
    let pump_duty_pct = report[19];
    let (fan_rpm, fan_duty_pct) = if has_fan_channel && report.len() >= 26 {
        (Some(u16::from_le_bytes([report[23], report[24]])), Some(report[25]))
    } else {
        (None, None)
    };
    Some(NzxtKrakenTelemetry {
        liquid_temp_ddeg,
        pump_rpm,
        pump_duty_pct,
        fan_rpm,
        fan_duty_pct,
    })
}

/// Decoded NZXT Smart Device V2 / RGB & Fan Controller `0x67` speed report (`drivers/hwmon/nzxt-smart2.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NzxtSmart2SpeedTelemetry {
    pub fan_rpm: [u16; 8],
    pub duty_pct: [u8; 8],
    pub noise_db: u8,
}

/// Decode NZXT Smart Device V2 / RGB & Fan Controller `0x67` (type `0x02` speed) report.
#[must_use]
pub fn decode_nzxt_smart2_speed_status(report: &[u8]) -> Option<NzxtSmart2SpeedTelemetry> {
    if report.len() < 57 || report[0] != 0x67 || report[1] != 0x02 {
        return None;
    }
    let mut fan_rpm = [0u16; 8];
    let mut duty_pct = [0u8; 8];
    for i in 0..8 {
        let base = 24 + i * 2;
        fan_rpm[i] = u16::from_le_bytes([report[base], report[base + 1]]);
        duty_pct[i] = report[40 + i];
    }
    Some(NzxtSmart2SpeedTelemetry {
        fan_rpm,
        duty_pct,
        noise_db: report[56],
    })
}

/// Build a 63-byte Corsair Commander Pro (`0x1B1C:0x0C10`) read-only telemetry request (`corsair-cpro.c`).
#[must_use]
pub fn encode_corsair_cpro_read(cmd: u8, channel: u8) -> [u8; 63] {
    let mut pkt = [0u8; 63];
    pkt[0] = cmd;
    pkt[1] = channel;
    pkt
}

/// Decode Corsair Commander Pro (`0x1B1C:0x0C10`) `0x11` temperature reply (`be16 s16`, centi-°C).
/// Returns `None` on non-zero status byte (e.g. `0x11` sensor disconnected).
#[must_use]
pub fn decode_corsair_cpro_temp_cdeg(resp: &[u8]) -> Option<i16> {
    if resp.len() < 3 || resp[0] != 0x00 {
        return None;
    }
    Some(i16::from_be_bytes([resp[1], resp[2]]))
}

/// Decode Corsair Commander Pro (`0x1B1C:0x0C10`) `0x12` (mV) or `0x21` (RPM) big-endian `u16` reply.
#[must_use]
pub fn decode_corsair_cpro_u16_be(resp: &[u8]) -> Option<u16> {
    if resp.len() < 3 || resp[0] != 0x00 {
        return None;
    }
    Some(u16::from_be_bytes([resp[1], resp[2]]))
}

/// Zero-PID-table USB-IF HID Sensor Page (`UsagePage 0x0020`, HUTRR 39b / `hid-sensor-ids.h`) categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidSensorKind {
    AmbientLight,      // 0x0041 (Lux data: 0x04D1)
    HingeAngle,        // 0x020B (Linux HID_USAGE_SENSOR_HINGE)
    DeviceOrientation, // 0x008A (Tilt X/Y/Z: 0x047F..=0x0481)
    Accelerometer3d,   // 0x0073 (Accel X/Y/Z: 0x0453..=0x0455)
    HumanPresence,     // 0x0011 (Presence: 0x04B1, Proximity: 0x04B2)
    Temperature,       // 0x0033 (Env Temp: 0x0434)
    Humidity,          // 0x0032 (Atmospheric Humidity: 0x0433)
    Pressure,          // 0x0031 (Atmospheric Pressure: 0x0431)
}

/// Standard USB-IF HID Sensor Page (`0x0020`) data-field usage IDs for `CompiledReportMap` lookup.
pub mod hid_sensor_usages {
    pub const USAGE_PAGE_SENSORS: u16 = 0x0020;
    pub const ILLUMINANCE_LUX: u16 = 0x04D1;
    pub const HINGE_COLLECTION: u16 = 0x020B;
    pub const ORIENT_TILT_X: u16 = 0x047F;
    pub const ORIENT_TILT_Y: u16 = 0x0480;
    pub const ORIENT_TILT_Z: u16 = 0x0481;
    pub const HUMAN_PRESENCE: u16 = 0x04B1;
    pub const HUMAN_PROXIMITY: u16 = 0x04B2;
    pub const ENVIRONMENTAL_TEMPERATURE: u16 = 0x0434;
    pub const ATMOSPHERIC_HUMIDITY: u16 = 0x0433;
    pub const ATMOSPHERIC_PRESSURE: u16 = 0x0431;
}

/// Classify any USB-IF HID Sensor Page (`0x0020`) collection with zero hardcoded VID/PID tables.
#[must_use]
pub fn classify_hid_sensor_collection(usage_page: u16, usage: u16) -> Option<HidSensorKind> {
    if usage_page != hid_sensor_usages::USAGE_PAGE_SENSORS {
        return None;
    }
    match usage {
        0x0041 => Some(HidSensorKind::AmbientLight),
        0x020B => Some(HidSensorKind::HingeAngle),
        0x008A => Some(HidSensorKind::DeviceOrientation),
        0x0073 => Some(HidSensorKind::Accelerometer3d),
        0x0011 => Some(HidSensorKind::HumanPresence),
        0x0033 => Some(HidSensorKind::Temperature),
        0x0032 => Some(HidSensorKind::Humidity),
        0x0031 => Some(HidSensorKind::Pressure),
        _ => None,
    }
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
        assert!(is_smbus_address_safe_to_probe(0x28).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x29).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x49).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x67).is_ok());
        assert!(is_smbus_address_safe_to_probe(0x71).is_ok());
    }

    #[test]
    fn wdg_parser_decodes_known_bmof_acer_clevo_and_lenovo_guids() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[
            0x21, 0x12, 0x90, 0x05, 0x66, 0xD5, 0xD1, 0x11, 0xB2, 0xF0, 0x00, 0xA0, 0xC9, 0x06,
            0x29, 0x10, b'A', b'A', 1, 0x00,
        ]);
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
        raw.extend_from_slice(&[1, 8, 0, 0, 1, 2, 0, 0]);
        raw.extend_from_slice(b"AYANEO\0AYANEO 3\0\0");
        raw.extend_from_slice(&[2, 8, 1, 0, 1, 2, 0, 0]);
        raw.extend_from_slice(b"AYA\0AB09\0\0");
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
    fn hid_fingerprint_classifies_usb_i2c_and_global_wave3_silicon() {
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

        let lg_monitor = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x043E,
            pid: 0x9A8A,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_report_len: 0,
            output_report_len: 64,
        };
        assert_eq!(
            classify_hid_collection(&lg_monitor, None),
            Some(HardwareRgbMatch::LgUltraGearSphere2)
        );

        let ite8910 = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x048D,
            pid: 0x8910,
            usage_page: 0xFF89,
            usage: 0x00CC,
            feature_report_len: 6,
            output_report_len: 0,
        };
        assert_eq!(
            classify_hid_collection(&ite8910, None),
            Some(HardwareRgbMatch::Ite8910Clevo)
        );

        let alumix68 = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x0C45,
            pid: 0x80A2,
            usage_page: 0xFF68,
            usage: 0x0001,
            feature_report_len: 64,
            output_report_len: 64,
        };
        assert_eq!(
            classify_hid_collection(&alumix68, None),
            Some(HardwareRgbMatch::SonixAlumix68)
        );

        let topre = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x0853,
            pid: 0x013A,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_report_len: 64,
            output_report_len: 64,
        };
        assert_eq!(
            classify_hid_collection(&topre, None),
            Some(HardwareRgbMatch::TopreRealforceRgb)
        );
    }

    #[test]
    fn razer_blade_ec_over_usb_and_blade16_static_codecs_are_checksum_valid() {
        assert_eq!(razer_blade_matrix_dims(0x02B7), Some((6, 16)));
        assert_eq!(razer_blade_matrix_dims(0x02C6), Some((6, 17)));
        assert_eq!(razer_blade_matrix_dims(0x02E1), Some((6, 19)));

        // Blade 16 2024 custom row (16 RGB keys => 4 + 48 = 52 = 0x34 bytes)
        assert!(encode_razer_blade_custom_row(0xFF, 2, &[]).is_none());
        assert!(encode_razer_blade_custom_row(0xFF, 6, &[[1, 2, 3]]).is_none());
        let row = encode_razer_blade_custom_row(0xFF, 2, &[[255, 0, 128]; 16]).unwrap();
        assert_eq!(row[1], 0xFF);
        assert_eq!(row[5], 52);
        assert_eq!(row[6], 0x03);
        assert_eq!(row[7], 0x0B);
        assert_eq!(&row[8..12], &[0xFF, 2, 0, 15]);
        assert_eq!(&row[12..15], &[255, 0, 128]);
        let expected_crc = row[2..88].iter().fold(0u8, |a, &b| a ^ b);
        assert_eq!(row[88], expected_crc);
        let row91 = frame_razer_90b_for_hid_feature(&row);
        assert_eq!(row91[0], 0x00);
        assert_eq!(row91[89], expected_crc);

        let act = encode_razer_blade_activate_custom_frame(0xFF);
        assert_eq!(&act[5..10], &[2, 0x03, 0x0A, 0x05, 0x00]);

        // Battery Health Optimizer: 80% enabled -> 0xD0; >80% clamped to 80%
        let bho = encode_razer_blade_bho_set(true, 95);
        assert_eq!(&bho[5..9], &[1, 0x07, 0x12, 0xD0]);

        // EC Fan RPM: 4200 RPM -> 42 (0x2A)
        let fan = encode_razer_blade_fan_rpm_set(1, 4200);
        assert_eq!(&fan[5..11], &[3, 0x0D, 0x01, 0x00, 0x01, 42]);

        // EC Power Mode Custom + manual fan
        let pm = encode_razer_blade_power_mode_set(1, RazerBladePowerMode::Custom, true);
        assert_eq!(&pm[5..12], &[4, 0x0D, 0x02, 0x00, 0x01, 0x04, 0x01]);

        // Lid Logo breathing + on
        let logo_eff = encode_razer_blade_logo_effect(true);
        assert_eq!(&logo_eff[6..11], &[0x03, 0x02, 0x01, 0x04, 0x02]);
        let logo_on = encode_razer_blade_logo_state(true);
        assert_eq!(&logo_on[6..11], &[0x03, 0x00, 0x01, 0x04, 0x01]);
    }

    #[test]
    fn anime_matrix_slash_framework16_topre_and_lg_gram_codecs_match_specs() {
        let (a0, a1) = encode_asus_anime_init();
        assert_eq!(a0[0], 0x5E);
        assert_eq!(&a0[1..15], b"ASUS Tech.Inc.");
        assert_eq!(&a1[0..2], &[0x5E, 0xC2]);
        assert_eq!(&encode_asus_anime_flush()[0..3], &[0x5E, 0xC0, 0x03]);
        assert_eq!(&encode_asus_anime_enable(false)[0..4], &[0x5E, 0xC3, 0x01, 0x80]);

        let (s0, s1) = encode_asus_slash_init(0x5D);
        assert_eq!(&s0[0..6], &[0x5D, 0xD7, 0, 0, 1, 0xAC]);
        assert_eq!(&s1[0..6], &[0x5D, 0xD2, 2, 1, 8, 0xAB]);

        assert!(encode_framework16_col_from_rgb(9, &[[255, 255, 255]]).is_none());
        let fw = encode_framework16_col_from_rgb(3, &[[255, 255, 255], [0, 0, 0]]).unwrap();
        assert_eq!(&fw[0..4], &[0x32, 0xAC, 0x07, 3]);
        assert_eq!(fw[4], 255);
        assert_eq!(fw[5], 0);
        assert_eq!(&encode_framework16_commit()[0..3], &[0x32, 0xAC, 0x08]);

        let topre = encode_topre_actuation_height(TopreActuationHeight::Mm1_5);
        assert_eq!(&topre[0..7], &[0xAA, 0xAA, 0x21, 0x41, 0x3B, 0x00, 0x00]);
        assert_eq!(&encode_topre_commit()[0..5], &[0xAA, 0xAA, 0x44, 0x00, 0x0D]);

        assert_eq!(encode_lg_gram_kbd_backlight(0), 0x0005);
        assert_eq!(encode_lg_gram_kbd_backlight(2), 0x2405);
    }

    #[test]
    fn clevo_hp_acer_and_gpu_i2c_codecs_match_verified_wire_layouts() {
        assert_eq!(encode_clevo_zone_dword(0, [0x11, 0x22, 0x33]), Some(0xF033_1122));
        assert_eq!(encode_clevo_zone_dword(2, [0xAA, 0xBB, 0xCC]), Some(0xF2CC_AABB));
        assert_eq!(encode_clevo_zone_dword(3, [1, 2, 3]), None);
        assert_eq!(encode_clevo_power_dword(true), 0xE007_F001);
        assert_eq!(encode_clevo_power_dword(false), 0xE000_3001);

        let mut base = [0x5Au8; 128];
        base[0] = 0x77;
        let tbl = encode_hp_wmi_color_table(&base, [[1, 2, 3], [4, 5, 6], [7, 8, 9], [10, 11, 12]]);
        assert_eq!(tbl[0], 0x77);
        assert_eq!(&tbl[25..37], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        assert!(!HpKeyboardType::PerKeyUsbHidOnly.supports_wmi_rgb());
        assert!(HpKeyboardType::FourZoneWithNumpad.supports_wmi_rgb());
        assert_eq!(encode_hp_wmi_backlight_toggle(true), [0xE4, 0, 0, 0]);

        assert_eq!(encode_acer_gaming_rgb_zone(0x04, [0x12, 0x34, 0x56]), 0x0056_3412_04);

        assert_eq!(encode_gigabyte_gpu_v1_volatile(0x62, [10, 20, 30], 99).1, 8);
        assert_eq!(encode_gigabyte_gpu_v1_volatile(0x47, [10, 20, 30], 99).1, 4);

        let evga = encode_evga_turing_volatile([255, 0, 128], 80);
        assert!(!evga.iter().any(|w| w.reg == 0x23));
    }

    #[test]
    fn wave4_monitors_hubs_handhelds_zsa_and_dygma_codecs_match_specs() {
        // Samsung Odyssey DDC/CI palette index (4x13)
        assert_eq!(encode_samsung_odyssey_vcp_palette(0, 8), Some(0x08));
        assert_eq!(encode_samsung_odyssey_vcp_palette(1, 2), Some(0x0F));
        assert_eq!(encode_samsung_odyssey_vcp_palette(3, 12), Some(0x33));
        assert_eq!(encode_samsung_odyssey_vcp_palette(4, 0), None);

        // Alienware Microchip monitor DDC-over-HID checksum
        let aw = encode_alienware_monitor_microchip_color(0x01, [255, 0, 128]);
        assert_eq!(&aw[0..5], &[0x00, 0x92, 0x37, 10, 0x00]);
        assert_eq!(&aw[5..14], &[0x51, 0x87, 0xD0, 0x04, 0x01, 255, 0, 128, 0x64]);
        let expected_chk = aw[5..14].iter().fold(0x6Eu8, |acc, &b| acc ^ b);
        assert_eq!(aw[14], expected_chk);
        assert_eq!(aw[64], 0xFF);

        // Gigabyte AORUS FO-series OLED monitor
        let (eff, apply) = encode_aorus_monitor_static([0x12, 0x34, 0x56], 80);
        assert_eq!(&eff[0..2], &[0xCC, 0x21]);
        assert_eq!(&eff[14..18], &[0x56, 0x34, 0x12, 0x00]);
        assert_eq!(&apply[0..3], &[0xCC, 0x28, 0x03]);

        // DeepCool LQ360 display checksum
        let dc = encode_deepcool_lq_display(65, 42.5, false, 30, 4800);
        assert_eq!(dc[0], 0x10);
        assert_eq!(dc[18], 0x16);
        let dc_sum = dc[1..17].iter().fold(0u8, |a, &b| a.wrapping_add(b));
        assert_eq!(dc[17], dc_sum);

        // MSI Claw wake/sleep + ROG Ally 17B static
        assert_eq!(&encode_msi_claw_wake_sleep(true)[0..6], &[0x0F, 0, 0, 0x3C, 0x2D, 0x00]);
        assert_eq!(&encode_msi_claw_wake_sleep(false)[0..6], &[0x0F, 0, 0, 0x3C, 0x2D, 0x01]);
        let (ally_s, ally_c) = encode_rog_ally_static([10, 20, 30]);
        assert_eq!(&ally_s[0..8], &[0x5D, 0xB3, 0x00, 0x00, 10, 20, 30, 0xE1]);
        assert_eq!(&ally_c[0..2], &[0x5D, 0xB4]);

        // Canada ZSA Oryx 0xFE-padded Raw HID & Spain Dygma Focus serial
        assert_eq!(encode_zsa_oryx_get_protocol_version(), [0xFE; 32]);
        let zsa = encode_zsa_oryx_packet(0x07, &[12, 255, 0, 128]);
        assert_eq!(&zsa[0..5], &[0x07, 12, 255, 0, 128]);
        assert_eq!(zsa[5], 0xFE);
        assert_eq!(encode_dygma_focus_led_at(5, [80, 227, 194]), "led.at 5 80 227 194\n");
        assert_eq!(encode_dygma_focus_layer_activate(2), "layer.activate 2\n");

        // Wave 4 HID collection classifiers
        let zsa_fp = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x3297,
            pid: 0x1977,
            usage_page: 0xFF60,
            usage: 0x0061,
            feature_report_len: 0,
            output_report_len: 32,
        };
        assert_eq!(classify_hid_collection(&zsa_fp, None), Some(HardwareRgbMatch::ZsaOryxRawHid));

        let nzxt_fp = HidCollectionFingerprint {
            bus: HidBus::Usb,
            vid: 0x1E71,
            pid: 0x3012,
            usage_page: 0xFF00,
            usage: 0x0001,
            feature_report_len: 0,
            output_report_len: 64,
        };
        assert_eq!(classify_hid_collection(&nzxt_fp, None), Some(HardwareRgbMatch::NzxtHue2Hub));
    }

    #[test]
    fn wave5_wire_algebra_ddr5_pmic_guard_and_desktop_mobo_codecs() {
        // Host PCH SMBus blocks DDR5 PMIC 0x48..=0x4F while GPU I2C still allows EVGA 0x49
        assert_eq!(
            is_host_smbus_address_safe_to_probe(0x49),
            Err(SmbusSafetyHazard::Ddr5PmicRange)
        );
        assert!(is_smbus_address_safe_to_probe(0x49).is_ok());

        // ColorOrder + wire_checksum algebra
        assert_eq!(ColorOrder::Grb.pack([1, 2, 3]), [2, 1, 3]);
        assert_eq!(ColorOrder::Rbg.pack([1, 2, 3]), [1, 3, 2]);
        assert_eq!(wire_checksum::xor_seeded(0x6E, &[0x51, 0x87]), 0x6E ^ 0x51 ^ 0x87);
        assert_eq!(wire_checksum::sum_u8(&[200, 100]), 44);
        assert_eq!(wire_checksum::sum_u16_le(&[0xFF, 0x02]), [0x01, 0x01]);

        // DeepCool NaN sanitization
        let dc_nan = encode_deepcool_lq_display(50, f32::NAN, false, 10, 3000);
        assert_eq!(&dc_nan[10..14], &0.0f32.to_be_bytes());

        // ASUS Aura USB motherboard 65B 0xEC 0x40 (>255 overflow bit 0x10 + apply bit 0x80)
        let asus_mb = encode_asus_aura_mobo_direct_frame(0x04, 260, &[[10, 20, 30]], true);
        assert_eq!(&asus_mb[0..8], &[0xEC, 0x40, 0x94, 4, 1, 10, 20, 30]);

        // Gigabyte RGB Fusion 2.0 64B 0xCC 0x58 direct streaming (19 LEDs/pkt)
        let gb_en = encode_gigabyte_fusion2_stream_enable(0x03);
        assert_eq!(&gb_en[0..3], &[0xCC, 0x32, 0x03]);
        let gb_mb = encode_gigabyte_fusion2_direct_frame(0x58, 19, &[[10, 20, 30]], ColorOrder::Grb);
        assert_eq!(&gb_mb[0..8], &[0xCC, 0x58, 57, 0, 3, 20, 10, 30]);
    }

    #[test]
    fn wave6_pmbus_linear11_ups_guard_ambient_desk_and_studio_codecs() {
        // PMBus LINEAR11: exp = -2 (0b11110 = 0x1E -> 0xF000), mant = 48 (12.0V * 1000 = 12000 mV)
        let raw_12v = (0x1Eu16 << 11) | 48u16;
        assert_eq!(decode_pmbus_linear11(raw_12v, 1000), 12_000);
        // Negative mantissa (-1 with exp = 0 -> 0x07FF) must sign-extend to -1000, NOT +2047000
        assert_eq!(decode_pmbus_linear11(0x07FF, 1000), -1000);
        // Extreme exp = -16 (0x10 << 11), mant = -1024 (0x0400) -> (-1024 * 65536) / 65536 = -1024
        assert_eq!(decode_pmbus_linear11((0x10u16 << 11) | 0x0400, 65_536), -1024);
        // Extreme exp = +15 (0x0F << 11), mant = 1 -> 32768
        assert_eq!(decode_pmbus_linear11((0x0Fu16 << 11) | 1, 1), 32_768);
        assert_eq!(&encode_corsair_psu_init()[0..2], &[0xFE, 0x03]);
        assert_eq!(&encode_corsair_psu_select_rail(0)[0..3], &[0x02, 0x00, 0x00]);

        // UPS power-cut register safety guard
        assert!(is_ups_hid_usage_read_only_safe(0x0085_0066)); // RemainingCapacity
        assert!(!is_ups_hid_usage_read_only_safe(0x0084_0056)); // DelayBeforeStartup
        assert!(!is_ups_hid_usage_read_only_safe(0x0084_0057)); // DelayBeforeShutdown
        assert!(!is_ups_hid_usage_read_only_safe(0xFF86_007C)); // APCDelayBeforeReboot

        // KM003C ADC decode (20.0V = 20_000_000 uV, 3.25A = 3_250_000 uA)
        let mut km = [0u8; 48];
        km[8..12].copy_from_slice(&20_000_000u32.to_le_bytes());
        km[12..16].copy_from_slice(&3_250_000i32.to_le_bytes());
        km[32] = 64; // 0.5 C
        km[33] = 15; // 30.0 C -> 30500 mC
        let sample = decode_km003c_adc_packet(&km).unwrap();
        assert_eq!(sample.vbus_mv, 20_000);
        assert_eq!(sample.ibus_ma, 3_250);
        assert_eq!(sample.temp_mc, 30_500);

        // Nanoleaf v2 UDP + HueStream v2 + Twinkly v3 + Jiecang desk height
        let nl = encode_nanoleaf_v2_udp(&[(42, [255, 128, 0], 1)]);
        assert_eq!(nl, vec![0, 1, 0, 42, 255, 128, 0, 0, 0, 1]);
        let hue_hdr = encode_hue_stream_v2_header(b"6eaf3b98-418d-48f3-89e4-a374cf9ef290", 7, false);
        assert_eq!(&hue_hdr[0..12], b"HueStream\x02\x00\x07");
        assert_eq!(encode_hue_stream_v2_channel(3, [0xFF, 0x00, 0x80]), [3, 0xFF, 0xFF, 0, 0, 0x80, 0x80]);
        let tw = encode_twinkly_v3_fragment(&[1, 2, 3, 4, 5, 6, 7, 8], 0, &[[10, 20, 30]]);
        assert_eq!(tw, vec![0x03, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 10, 20, 30]);

        // Jiecang standing desk height 1120 mm (0x0460), flags 0x07
        let chk = wire_checksum::sum_u8(&[0x01, 0x03, 0x04, 0x60, 0x07]);
        assert_eq!(decode_jiecang_desk_height(&[0xF2, 0xF2, 0x01, 0x03, 0x04, 0x60, 0x07, chk, 0x7E]), Some(1120));
        assert_eq!(decode_jiecang_desk_height(&[0xF2, 0xF2, 0x01, 0x03, 0x04, 0x60, 0x07, chk ^ 1, 0x7E]), None);

        // Razer Audio Mixer fader unlock + Loupedeck tx_id!=0 + Creative G6 ABGR
        let rm = encode_razer_mixer_fader_unlock();
        assert_eq!(&rm[0..11], &[0x07, 0, 0x1F, 0, 0, 0, 0x02, 0x0F, 0x15, 0, 0x01]);
        assert_eq!(rm[62], 0x00);
        assert!(encode_loupedeck_set_color(0, 0x07, [1, 2, 3]).is_none());
        assert_eq!(encode_loupedeck_set_color(1, 0x07, [1, 2, 3]).unwrap()[9..13], [0x07, 1, 2, 3]);
        let g6 = encode_creative_g6_static_rgb([10, 20, 30], 0xFF);
        assert_eq!(&g6[0..13], &[0x00, 0x5A, 0x3A, 0x09, 0x0A, 0, 0x03, 0x01, 0x01, 0xFF, 30, 20, 10]);
    }

    #[test]
    fn wave9_razer_cooling_pad_pwm_fan_aquacomputer_nzxt_cpro_and_hid_sensors() {
        // Razer Laptop Cooling Pad (1532:0F43): 1500 RPM -> raw 30 (0x1E), CRC = 0x1E ^ 0x0B = 0x15
        let pad_rpm = encode_razer_cooling_pad_fan_rpm_set(1500);
        assert_eq!(pad_rpm[1], 0x02);
        assert_eq!(pad_rpm[5], 0x03);
        assert_eq!(pad_rpm[6], 0x0D);
        assert_eq!(pad_rpm[7], 0x01);
        assert_eq!(&pad_rpm[8..12], &[0x01, 0x05, 30, 0]);
        assert_eq!(pad_rpm[88], 30 ^ 0x0B);

        // Fan off (0x0D/0x10): CRC = 0x18
        let pad_off = encode_razer_cooling_pad_fan_off();
        assert_eq!(&pad_off[5..12], &[0x03, 0x0D, 0x10, 0x00, 0x06, 0x00, 0x00]);
        assert_eq!(pad_off[88], 0x18);

        // Echoed RPM reply (91-byte HID Feature report)
        let mut echo91 = frame_razer_90b_for_hid_feature(&pad_rpm);
        echo91[1] = 0x02; // status = success
        assert_eq!(decode_razer_cooling_pad_echo_rpm(&echo91), Some(1500));

        // Hardware-verified static RGB (0x0F/0x02, VARSTORE=1, ZERO_LED) & brightness (0x0F/0x04)
        let pad_rgb = encode_razer_cooling_pad_static_rgb([0x10, 0x20, 0x30]);
        assert_eq!(&pad_rgb[6..17], &[0x0F, 0x02, 0x01, 0x00, 0x01, 0x00, 0x00, 0x01, 0x10, 0x20, 0x30]);
        let pad_bri = encode_razer_cooling_pad_brightness(200);
        assert_eq!(&pad_bri[6..11], &[0x0F, 0x04, 0x01, 0x00, 200]);

        // Razer PWM PC Fan Controller (1532:0F3C, mainline Linux hwmon v6)
        assert!(encode_razer_pwm_fan_mode_set(1, 8, RazerPwmFanMode::Manual).is_none());
        let pwm_mode = encode_razer_pwm_fan_mode_set(0, 2, RazerPwmFanMode::Manual).unwrap();
        assert_eq!(pwm_mode[1], 1); // rolling tx 1..31
        assert_eq!(&pwm_mode[6..12], &[0x0D, 0x02, 0x01, 7, 0x04, 0x00]);
        let pwm_duty = encode_razer_pwm_fan_duty_set(3, 0, 75).unwrap();
        assert_eq!(&pwm_duty[6..11], &[0x0D, 0x0D, 0x01, 5, 75]);
        let mut rpm_reply = encode_razer_pwm_fan_rpm_get(4, 0).unwrap();
        rpm_reply[0] = 0x02;
        rpm_reply[10..14].copy_from_slice(&1850u32.to_be_bytes());
        assert_eq!(decode_razer_pwm_fan_rpm_reply(&rpm_reply), Some(1850));

        // Aquacomputer High Flow Next (0x0C70:0xF012)
        let mut hfn = [0u8; 101];
        hfn[0] = 0x01;
        hfn[81..83].copy_from_slice(&1450u16.to_be_bytes()); // 145.0 L/h (1450 dL/h)
        hfn[85..87].copy_from_slice(&3125u16.to_be_bytes()); // 31.25 C
        hfn[87..89].copy_from_slice(&0x7FFFu16.to_be_bytes()); // external N/A
        hfn[89..91].copy_from_slice(&98u16.to_be_bytes()); // 98% quality
        hfn[91..93].copy_from_slice(&250u16.to_be_bytes()); // ignored because external is N/A
        hfn[95..97].copy_from_slice(&42u16.to_be_bytes()); // 42 nS/cm
        hfn[97..99].copy_from_slice(&502u16.to_be_bytes()); // 5.02 V = 5020 mV
        let aqc = decode_aquacomputer_report(AquacomputerKind::HighFlowNext, &hfn).unwrap();
        assert_eq!(aqc.flow_dl_per_hour, Some(1450));
        assert_eq!(aqc.coolant_temp_cdeg, Some(3125));
        assert_eq!(aqc.external_temp_cdeg, None);
        assert_eq!(aqc.dissipated_power_w, None);
        assert_eq!(aqc.conductivity_ns_cm, Some(42));
        assert_eq!(aqc.v5_mv, Some(5020));

        // NZXT Kraken Z3 (0x1E71:0x3008) status report 0x75 + SATA fault sentinel
        let mut kraken = [0u8; 64];
        kraken[0] = 0x75;
        kraken[15] = 32;
        kraken[16] = 4; // 32.4 C
        kraken[17..19].copy_from_slice(&2650u16.to_le_bytes());
        kraken[19] = 80;
        kraken[23..25].copy_from_slice(&1100u16.to_le_bytes());
        kraken[25] = 45;
        let kt = decode_nzxt_kraken_status(&kraken, true).unwrap();
        assert_eq!(kt.liquid_temp_ddeg, 324);
        assert_eq!(kt.pump_rpm, 2650);
        assert_eq!(kt.fan_rpm, Some(1100));
        kraken[15] = 0xFF;
        kraken[16] = 0xFF;
        assert!(decode_nzxt_kraken_status(&kraken, true).is_none());

        // NZXT Smart Device V2 (0x67, type 0x02)
        let mut s2 = [0u8; 64];
        s2[0] = 0x67;
        s2[1] = 0x02;
        s2[24..26].copy_from_slice(&1320u16.to_le_bytes());
        s2[40] = 55;
        s2[56] = 38;
        let s2t = decode_nzxt_smart2_speed_status(&s2).unwrap();
        assert_eq!(s2t.fan_rpm[0], 1320);
        assert_eq!(s2t.duty_pct[0], 55);
        assert_eq!(s2t.noise_db, 38);

        // Corsair Commander Pro (0x1B1C:0x0C10)
        assert_eq!(&encode_corsair_cpro_read(0x11, 0)[0..2], &[0x11, 0]);
        assert_eq!(decode_corsair_cpro_temp_cdeg(&[0x00, 0x0B, 0xB8]), Some(3000)); // 30.00 C
        assert_eq!(decode_corsair_cpro_temp_cdeg(&[0x11, 0x00, 0x00]), None); // disconnected
        assert_eq!(decode_corsair_cpro_u16_be(&[0x00, 0x04, 0xB0]), Some(1200)); // 1200 RPM

        // USB-IF HID Sensor Page (0x0020) zero-PID-table classification
        assert_eq!(classify_hid_sensor_collection(0x0020, 0x0041), Some(HidSensorKind::AmbientLight));
        assert_eq!(classify_hid_sensor_collection(0x0020, 0x020B), Some(HidSensorKind::HingeAngle));
        assert_eq!(classify_hid_sensor_collection(0x0020, 0x0011), Some(HidSensorKind::HumanPresence));
        assert_eq!(classify_hid_sensor_collection(0x0020, 0x0033), Some(HidSensorKind::Temperature));
        assert_eq!(classify_hid_sensor_collection(0x0001, 0x0041), None);
    }
}
