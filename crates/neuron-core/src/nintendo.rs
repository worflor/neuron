// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Nintendo controller wire protocols and headless legacy Bluetooth PIN pairing.
//!
//! Covers two distinct zero-kernel-driver HID families over USB and Bluetooth:
//! - **Wii / Wii U generation (`VID 0x057E`)**: Wiimote (`RVL-CNT-01` `0x0306`,
//!   `RVL-CNT-01-TR` `0x0330`), Wii U Pro Controller (`RVL-CNT-01-UC` `0x0330`),
//!   and Wii Balance Board (`RVL-WBC-01` `0x0306`), including Nunchuk, Classic
//!   Controller, and 3-point temperature-compensated load-cell calibration, plus
//!   headless reversed-MAC binary PIN derivation and native Win32
//!   `BluetoothAPIs.dll` / `bthprops.cpl` pairing.
//! - **Switch generation (`VID 0x057E`)**: Joy-Con L (`0x2006`), Joy-Con R
//!   (`0x2007`), Switch Pro Controller (`0x2009`), and NSO classic controllers
//!   (SNES `0x2017`, N64 `0x2019`, Genesis/MD `0x201E`), including the USB `0x80`
//!   init handshake, `0x01`/`0x10` subcommand & rumble framing, SPI factory
//!   calibration reads, `0x30` full report + 3-sample 6-axis IMU decoding, and
//!   logarithmic HD Rumble encoding.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::facet::{BatteryInfo, CapabilityBackend, HardwareDescriptor};
use crate::transport::Transport;

/// Nintendo Co., Ltd. USB and Bluetooth vendor ID.
pub const VID_NINTENDO: u16 = 0x057E;

// ── Wii / Wii U Product IDs ───────────────────────────────────────────────────
pub const PID_WIIMOTE_GEN1: u16 = 0x0306;
pub const PID_WIIMOTE_TR_OR_WIIU_PRO: u16 = 0x0330;

// ── Switch / NSO Product IDs ──────────────────────────────────────────────────
pub const PID_JOYCON_L: u16 = 0x2006;
pub const PID_JOYCON_R: u16 = 0x2007;
pub const PID_SWITCH_PRO: u16 = 0x2009;
pub const PID_NSO_SNES: u16 = 0x2017;
pub const PID_NSO_N64: u16 = 0x2019;
pub const PID_NSO_GENESIS: u16 = 0x201E;

/// Bluetooth HID Service Class UUID (`00001124-0000-1000-8000-00805F9B34FB`).
pub const BT_HID_SERVICE_UUID_BYTES: [u8; 16] = [
    0x00, 0x00, 0x11, 0x24, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34,
    0xFB,
];

// ── Wiimote HID Report IDs & Register Addresses ───────────────────────────────
pub const WIIMOTE_OUT_RUMBLE: u8 = 0x10;
pub const WIIMOTE_OUT_LEDS: u8 = 0x11;
pub const WIIMOTE_OUT_DATA_MODE: u8 = 0x12;
pub const WIIMOTE_OUT_STATUS_REQ: u8 = 0x15;
pub const WIIMOTE_OUT_WRITE_MEM: u8 = 0x16;
pub const WIIMOTE_OUT_READ_MEM: u8 = 0x17;

pub const WIIMOTE_IN_STATUS: u8 = 0x20;
pub const WIIMOTE_IN_READ_DATA: u8 = 0x21;
pub const WIIMOTE_IN_ACK: u8 = 0x22;
pub const WIIMOTE_IN_CORE: u8 = 0x30;
pub const WIIMOTE_IN_CORE_ACCEL: u8 = 0x31;
pub const WIIMOTE_IN_CORE_EXT8: u8 = 0x32;
pub const WIIMOTE_IN_CORE_EXT19: u8 = 0x34;
pub const WIIMOTE_IN_CORE_ACCEL_EXT16: u8 = 0x35;
pub const WIIMOTE_IN_CORE_ACCEL_IR10_EXT6: u8 = 0x37;

/// Extension control register space bit (`MM` byte bit 2).
pub const WIIMOTE_MEM_REGISTERS: u8 = 0x04;
/// Extension init register 1 (write `0x55` for unencrypted mode).
pub const WIIMOTE_REG_EXT_INIT_1: u32 = 0x04A4_00F0;
/// Extension init register 2 (write `0x00` for unencrypted mode).
pub const WIIMOTE_REG_EXT_INIT_2: u32 = 0x04A4_00FB;
/// Extension 6-byte type identifier register.
pub const WIIMOTE_REG_EXT_ID: u32 = 0x04A4_00FA;
/// Balance Board 3-point calibration table (`0x04A40024..=0x04A4003F`).
pub const WIIMOTE_REG_BALANCE_CAL: u32 = 0x04A4_0024;
/// Balance Board reference temperature (`0x04A40060`).
pub const WIIMOTE_REG_BALANCE_REF_TEMP: u32 = 0x04A4_0060;

// ── Switch HID Report IDs, Subcommands & SPI Flash Addresses ──────────────────
pub const SWITCH_OUT_SUBCMD: u8 = 0x01;
pub const SWITCH_OUT_RUMBLE: u8 = 0x10;
pub const SWITCH_OUT_USB_CMD: u8 = 0x80;

pub const SWITCH_IN_SUBCMD_REPLY: u8 = 0x21;
pub const SWITCH_IN_STANDARD_FULL: u8 = 0x30;
pub const SWITCH_IN_USB_REPLY: u8 = 0x81;

pub const SWITCH_SUBCMD_REQ_DEV_INFO: u8 = 0x02;
pub const SWITCH_SUBCMD_SET_INPUT_MODE: u8 = 0x03;
pub const SWITCH_SUBCMD_SPI_READ: u8 = 0x10;
pub const SWITCH_SUBCMD_SET_PLAYER_LEDS: u8 = 0x30;
pub const SWITCH_SUBCMD_SET_HOME_LED: u8 = 0x38;
pub const SWITCH_SUBCMD_ENABLE_IMU: u8 = 0x40;
pub const SWITCH_SUBCMD_ENABLE_VIBRATION: u8 = 0x48;

pub const SWITCH_SPI_SERIAL: u32 = 0x6000;
pub const SWITCH_SPI_FACTORY_IMU_CAL: u32 = 0x6020;
pub const SWITCH_SPI_FACTORY_LEFT_STICK_CAL: u32 = 0x603D;
pub const SWITCH_SPI_FACTORY_RIGHT_STICK_CAL: u32 = 0x6046;
pub const SWITCH_SPI_COLORS: u32 = 0x6050;
pub const SWITCH_SPI_FACTORY_STICK_PARAMS_L: u32 = 0x6086;
pub const SWITCH_SPI_FACTORY_STICK_PARAMS_R: u32 = 0x6098;
pub const SWITCH_SPI_USER_LEFT_STICK_CAL: u32 = 0x8010;
pub const SWITCH_SPI_USER_RIGHT_STICK_CAL: u32 = 0x801B;
pub const SWITCH_SPI_USER_IMU_CAL: u32 = 0x8026;
/// Total size of the Macronix `MX25U4033E` SPI flash chip on Switch Pro / Joy-Con (512 KiB).
pub const SWITCH_SPI_FLASH_SIZE: usize = 512 * 1024;
/// 2-byte magic prefix indicating populated Switch user SPI calibration (`0xB2, 0xA1`).
pub const SWITCH_SPI_USER_MAGIC: [u8; 2] = [0xB2, 0xA1];
/// Maximum payload bytes returned by a single Switch `0x10` read-only SPI flash read.
pub const SWITCH_SPI_MAX_READ: u8 = 0x1D;
/// Official Switch Bluetooth HID subcommand output report length (`0x01` + 48 bytes).
pub const SWITCH_BT_SUBCMD_LEN: usize = 49;
/// Official Switch USB HID subcommand output report length (`0x01` + 63 bytes).
pub const SWITCH_USB_SUBCMD_LEN: usize = 64;
// Windows reads need room for the collection's largest report, including the
// 362-byte report declared by the Switch Pro Bluetooth collection.
fn switch_input_buf(transport: &dyn Transport, report_id: u8) -> Vec<u8> {
    let len = transport
        .input_report_len(report_id)
        .unwrap_or(0)
        .max(transport.input_report_max_len())
        .max(64);
    vec![0u8; len]
}

/// Neutral 8-byte HD Rumble frame (left 320/160 Hz @ 0.0 + right 320/160 Hz @ 0.0).
pub const SWITCH_NEUTRAL_RUMBLE: [u8; 8] = [0x00, 0x01, 0x40, 0x40, 0x00, 0x01, 0x40, 0x40];

/// Nintendo controller model classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NintendoModel {
    WiimoteGen1,
    WiimoteTr,
    WiiUPro,
    WiiBalanceBoard,
    JoyConLeft,
    JoyConRight,
    SwitchPro,
    NsoSnes,
    NsoN64,
    NsoGenesis,
}

impl NintendoModel {
    /// Identify a Nintendo controller from VID, PID, and optional HID product string.
    pub fn detect(vid: u16, pid: u16, product_name: Option<&str>) -> Option<Self> {
        if vid != VID_NINTENDO {
            return None;
        }
        let name = product_name.unwrap_or("");
        match pid {
            PID_WIIMOTE_GEN1 => {
                if name.contains("RVL-WBC-01") || name.contains("Balance") {
                    Some(Self::WiiBalanceBoard)
                } else {
                    Some(Self::WiimoteGen1)
                }
            }
            PID_WIIMOTE_TR_OR_WIIU_PRO => {
                if name.contains("RVL-CNT-01-UC") {
                    Some(Self::WiiUPro)
                } else {
                    Some(Self::WiimoteTr)
                }
            }
            PID_JOYCON_L => Some(Self::JoyConLeft),
            PID_JOYCON_R => Some(Self::JoyConRight),
            PID_SWITCH_PRO => Some(Self::SwitchPro),
            PID_NSO_SNES => Some(Self::NsoSnes),
            PID_NSO_N64 => Some(Self::NsoN64),
            PID_NSO_GENESIS => Some(Self::NsoGenesis),
            _ => None,
        }
    }

    pub const fn is_wiimote_family(self) -> bool {
        matches!(
            self,
            Self::WiimoteGen1 | Self::WiimoteTr | Self::WiiUPro | Self::WiiBalanceBoard
        )
    }

    pub const fn is_switch_family(self) -> bool {
        !self.is_wiimote_family()
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::WiimoteGen1 => "Nintendo Wii Remote (RVL-CNT-01)",
            Self::WiimoteTr => "Nintendo Wii Remote Plus (RVL-CNT-01-TR)",
            Self::WiiUPro => "Nintendo Wii U Pro Controller (RVL-CNT-01-UC)",
            Self::WiiBalanceBoard => "Nintendo Wii Balance Board (RVL-WBC-01)",
            Self::JoyConLeft => "Nintendo Switch Joy-Con (L)",
            Self::JoyConRight => "Nintendo Switch Joy-Con (R)",
            Self::SwitchPro => "Nintendo Switch Pro Controller",
            Self::NsoSnes => "Nintendo Switch Online SNES Controller",
            Self::NsoN64 => "Nintendo Switch Online N64 Controller",
            Self::NsoGenesis => "Nintendo Switch Online Genesis/MD Controller",
        }
    }
}

/// Returns true if `(vid, pid)` belongs to a supported Wii/Wii U controller.
pub fn is_known_wiimote_family(vid: u16, pid: u16) -> bool {
    vid == VID_NINTENDO && matches!(pid, PID_WIIMOTE_GEN1 | PID_WIIMOTE_TR_OR_WIIU_PRO)
}

/// Returns true if `(vid, pid)` belongs to a supported Switch / NSO controller.
pub fn is_known_switch_family(vid: u16, pid: u16) -> bool {
    vid == VID_NINTENDO
        && matches!(
            pid,
            PID_JOYCON_L
                | PID_JOYCON_R
                | PID_SWITCH_PRO
                | PID_NSO_SNES
                | PID_NSO_N64
                | PID_NSO_GENESIS
        )
}

// ============================================================================
// Headless Legacy Bluetooth PIN Pairing (Wiimote / Wii U Pro / Balance Board)
// ============================================================================

/// Pairing trigger mode for Wii / Wii U Bluetooth controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WiimotePairMode {
    /// Red Sync button pressed: permanent bonding using host Bluetooth MAC reversed.
    BondSync,
    /// `1+2` buttons held: temporary guest pairing using controller Bluetooth MAC reversed.
    /// Unsupported on Wii U Pro Controller (`RVL-CNT-01-UC`).
    GuestOneTwo,
}

/// Derive the 6-byte binary legacy Bluetooth PIN for a Wii/Wii U controller.
///
/// Both addresses are given in standard human/MSB-first order (`[aa, bb, cc, dd, ee, ff]`
/// for `AA:BB:CC:DD:EE:FF`). The returned PIN is the exact 6-byte reversed binary sequence
/// required by legacy HCI PIN Reply.
pub fn wiimote_binary_pin(
    model: NintendoModel,
    mode: WiimotePairMode,
    host_mac_msb: [u8; 6],
    device_mac_msb: [u8; 6],
) -> Result<[u8; 6]> {
    if !model.is_wiimote_family() {
        bail!("{} uses standard Bluetooth pairing, not legacy Wiimote binary PINs", model.name());
    }
    if model == NintendoModel::WiiUPro && mode == WiimotePairMode::GuestOneTwo {
        bail!("Wii U Pro Controller (RVL-CNT-01-UC) only supports red Sync button bonding");
    }
    let src = match mode {
        WiimotePairMode::BondSync => host_mac_msb,
        WiimotePairMode::GuestOneTwo => device_mac_msb,
    };
    Ok([src[5], src[4], src[3], src[2], src[1], src[0]])
}

/// Check whether a Bluetooth friendly device name belongs to a Nintendo Wii/Wii U HID device.
pub fn is_nintendo_legacy_bt_name(name: &str) -> bool {
    name.starts_with("Nintendo RVL-CNT-01")
        || name.starts_with("Nintendo RVL-WBC-01")
        || name.starts_with("RVL-CNT-01")
        || name.starts_with("RVL-WBC-01")
}

/// Convert a 6-byte raw binary Wii/Wii U Bluetooth PIN into the non-null-terminated
/// UTF-16 code unit array expected by Win32 `BluetoothAuthenticateDevice` ("Blind mode").
pub fn wiimote_legacy_wchar_pin(pin_bytes: [u8; 6]) -> [u16; 6] {
    pin_bytes.map(u16::from)
}

/// Outcome of a headless legacy Bluetooth pairing attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiimotePairOutcome {
    pub device_name: String,
    pub device_mac_msb: [u8; 6],
    pub bonded: bool,
    pub hid_service_enabled: bool,
    /// Raw Win32 error code from `BluetoothAuthenticateDevice` when bonding did not succeed.
    pub auth_error: Option<u32>,
    /// Raw Win32 error code from `BluetoothSetServiceState(HID)` when HID activation failed.
    pub service_error: Option<u32>,
}

/// Headless legacy Bluetooth pairing entry point for Wii/Wii U controllers.
///
/// On Windows, dynamically loads `BluetoothAPIs.dll` and `bthprops.cpl` to perform
/// binary-PIN authentication and enable the HID service class without external tools
/// or kernel drivers. On non-Windows platforms, returns an actionable error explaining
/// native BlueZ / OS pairing status.
#[cfg(not(windows))]
pub fn pair_wiimote_headless(_mode: WiimotePairMode) -> Result<Vec<WiimotePairOutcome>> {
    bail!(
        "native Win32 BluetoothAPIs binary-PIN pairing is Windows-only; on Linux BlueZ's \
         built-in wiimote plugin handles red Sync button pairing automatically via bluetoothctl"
    )
}

#[cfg(windows)]
pub mod win_bt_pair {
    //! Native Windows userspace binary-PIN Bluetooth pairer via `BluetoothAPIs.dll`
    //! and `bthprops.cpl` (loaded dynamically via `LoadLibraryW` — zero extra crates).
    //!
    //! Uses legacy `BluetoothAuthenticateDevice` in "Blind mode" (non-null 6-`WCHAR`
    //! passkey, zero modal UI) instead of `BluetoothAuthenticateDeviceEx(..., NULL, ...)`,
    //! which launches Windows' interactive Bluetooth Connection Wizard and blocks
    //! indefinitely on CLI/headless invocations.

    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    use anyhow::{bail, Result};
    use windows_sys::Win32::Foundation::{
        CloseHandle, FreeLibrary, BOOL, ERROR_SUCCESS, HANDLE, HMODULE, HWND, SYSTEMTIME,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    use super::{
        is_nintendo_legacy_bt_name, wiimote_legacy_wchar_pin, WiimotePairMode, WiimotePairOutcome,
    };

    const BLUETOOTH_SERVICE_ENABLE: u32 = 1;
    const ERROR_NO_MORE_ITEMS: u32 = 259;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const HID_SERVICE_GUID: Guid = Guid {
        data1: 0x0000_1124,
        data2: 0x0000,
        data3: 0x1000,
        data4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB],
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    union BluetoothAddressInner {
        ull_long: u64,
        rg_bytes: [u8; 6],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BluetoothAddress {
        inner: BluetoothAddressInner,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BluetoothFindRadioParams {
        dw_size: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BluetoothRadioInfo {
        dw_size: u32,
        address: BluetoothAddress,
        sz_name: [u16; 248],
        ul_class_of_device: u32,
        lmp_subversion: u16,
        manufacturer: u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BluetoothDeviceSearchParams {
        dw_size: u32,
        f_return_authenticated: BOOL,
        f_return_remembered: BOOL,
        f_return_unknown: BOOL,
        f_return_connected: BOOL,
        f_issue_inquiry: BOOL,
        c_timeout_multiplier: u8,
        h_radio: HANDLE,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BluetoothDeviceInfo {
        dw_size: u32,
        address: BluetoothAddress,
        ul_class_of_device: u32,
        f_connected: BOOL,
        f_remembered: BOOL,
        f_authenticated: BOOL,
        st_last_seen: SYSTEMTIME,
        st_last_used: SYSTEMTIME,
        sz_name: [u16; 248],
    }

    type FnFindFirstRadio = unsafe extern "system" fn(*const BluetoothFindRadioParams, *mut HANDLE) -> isize;
    type FnFindNextRadio = unsafe extern "system" fn(isize, *mut HANDLE) -> BOOL;
    type FnFindRadioClose = unsafe extern "system" fn(isize) -> BOOL;
    type FnGetRadioInfo = unsafe extern "system" fn(HANDLE, *mut BluetoothRadioInfo) -> u32;
    type FnFindFirstDevice =
        unsafe extern "system" fn(*const BluetoothDeviceSearchParams, *mut BluetoothDeviceInfo) -> isize;
    type FnFindNextDevice = unsafe extern "system" fn(isize, *mut BluetoothDeviceInfo) -> BOOL;
    type FnFindDeviceClose = unsafe extern "system" fn(isize) -> BOOL;
    type FnEnumerateInstalledServices =
        unsafe extern "system" fn(HANDLE, *const BluetoothDeviceInfo, *mut u32, *mut Guid) -> u32;
    type FnSetServiceState =
        unsafe extern "system" fn(HANDLE, *const BluetoothDeviceInfo, *const Guid, u32) -> u32;
    type FnRemoveDevice = unsafe extern "system" fn(*const BluetoothAddress) -> u32;
    type FnAuthenticateDevice =
        unsafe extern "system" fn(HWND, HANDLE, *mut BluetoothDeviceInfo, *const u16, u32) -> u32;

    /// Process-wide serialization lock so concurrent pairing runs do not fight over
    /// the same Bluetooth radio inquiry/auth state.
    static PAIRING_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct LibGuard(HMODULE);
    impl Drop for LibGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { FreeLibrary(self.0) };
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct RadioFindGuard(isize, FnFindRadioClose);
    impl Drop for RadioFindGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { (self.1)(self.0) };
            }
        }
    }

    struct DeviceFindGuard(isize, FnFindDeviceClose);
    impl Drop for DeviceFindGuard {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe { (self.1)(self.0) };
            }
        }
    }

    fn utf16_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn decode_wide_name(buf: &[u16; 248]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    /// Discover nearby Nintendo Wii/Wii U controllers in Sync/1+2 mode across all local
    /// Bluetooth radios and pair them headlessly using reversed binary MAC PINs.
    pub fn pair_wiimote_headless(mode: WiimotePairMode) -> Result<Vec<WiimotePairOutcome>> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(super::VID_NINTENDO))?;
        let _pairing_guard = PAIRING_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("Bluetooth pairing lock poisoned"))?;
        let dll_bt = utf16_z("BluetoothAPIs.dll");
        let dll_bthprops = utf16_z("bthprops.cpl");
        let h_bt = LibGuard(unsafe { LoadLibraryW(dll_bt.as_ptr()) });
        if h_bt.0.is_null() {
            bail!("failed to load BluetoothAPIs.dll");
        }
        let h_bthprops = LibGuard(unsafe { LoadLibraryW(dll_bthprops.as_ptr()) });
        if h_bthprops.0.is_null() {
            bail!("failed to load bthprops.cpl");
        }

        macro_rules! load_fn {
            ($mod_h:expr, $name:literal, $ty:ty) => {{
                let sym = unsafe { GetProcAddress($mod_h, concat!($name, "\0").as_ptr()) };
                match sym {
                    Some(p) => unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(p) },
                    None => bail!("missing Bluetooth export {}", $name),
                }
            }};
        }

        let find_first_radio: FnFindFirstRadio = load_fn!(h_bt.0, "BluetoothFindFirstRadio", FnFindFirstRadio);
        let find_next_radio: FnFindNextRadio = load_fn!(h_bt.0, "BluetoothFindNextRadio", FnFindNextRadio);
        let find_radio_close: FnFindRadioClose = load_fn!(h_bt.0, "BluetoothFindRadioClose", FnFindRadioClose);
        let get_radio_info: FnGetRadioInfo = load_fn!(h_bt.0, "BluetoothGetRadioInfo", FnGetRadioInfo);
        let find_first_dev: FnFindFirstDevice = load_fn!(h_bt.0, "BluetoothFindFirstDevice", FnFindFirstDevice);
        let find_next_dev: FnFindNextDevice = load_fn!(h_bt.0, "BluetoothFindNextDevice", FnFindNextDevice);
        let find_dev_close: FnFindDeviceClose = load_fn!(h_bt.0, "BluetoothFindDeviceClose", FnFindDeviceClose);
        let enum_services: Option<FnEnumerateInstalledServices> = unsafe {
            GetProcAddress(h_bt.0, c"BluetoothEnumerateInstalledServices".as_ptr().cast::<u8>()).map(|p| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, FnEnumerateInstalledServices>(p)
            })
        };
        let set_service_state: FnSetServiceState =
            load_fn!(h_bt.0, "BluetoothSetServiceState", FnSetServiceState);
        let remove_device: Option<FnRemoveDevice> = unsafe {
            GetProcAddress(h_bt.0, c"BluetoothRemoveDevice".as_ptr().cast::<u8>()).map(|p| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, FnRemoveDevice>(p)
            })
        };
        let authenticate_dev: FnAuthenticateDevice =
            load_fn!(h_bthprops.0, "BluetoothAuthenticateDevice", FnAuthenticateDevice);

        let radio_params = BluetoothFindRadioParams {
            dw_size: size_of::<BluetoothFindRadioParams>() as u32,
        };
        let mut first_radio: HANDLE = null_mut();
        let h_find_radio = unsafe { find_first_radio(&radio_params, &mut first_radio) };
        if h_find_radio == 0 || first_radio.is_null() {
            if h_find_radio != 0 {
                unsafe { find_radio_close(h_find_radio) };
            }
            if !first_radio.is_null() {
                unsafe { CloseHandle(first_radio) };
            }
            bail!("no local Bluetooth radio found");
        }
        let _radio_find_guard = RadioFindGuard(h_find_radio, find_radio_close);

        let mut radios: Vec<HandleGuard> = vec![HandleGuard(first_radio)];
        loop {
            let mut next_radio: HANDLE = null_mut();
            if unsafe { find_next_radio(h_find_radio, &mut next_radio) } == 0 {
                break;
            }
            if !next_radio.is_null() {
                radios.push(HandleGuard(next_radio));
            }
        }

        let mut outcomes = Vec::new();
        let mut seen_macs: Vec<[u8; 6]> = Vec::new();

        for radio in &radios {
            let h_radio = radio.0;
            let mut radio_info: BluetoothRadioInfo = unsafe { zeroed() };
            radio_info.dw_size = size_of::<BluetoothRadioInfo>() as u32;
            if unsafe { get_radio_info(h_radio, &mut radio_info) } != ERROR_SUCCESS {
                continue;
            }
            // Win32 `rgBytes` is already stored LSB-first (reversed relative to AA:BB:CC:DD:EE:FF).
            let host_rg_bytes = unsafe { radio_info.address.inner.rg_bytes };

            let search_params = BluetoothDeviceSearchParams {
                dw_size: size_of::<BluetoothDeviceSearchParams>() as u32,
                f_return_authenticated: 0,
                f_return_remembered: 1,
                f_return_unknown: 1,
                f_return_connected: 0,
                f_issue_inquiry: 1,
                c_timeout_multiplier: 4, // ~5.12 seconds inquiry window
                h_radio,
            };

            let mut dev_info: BluetoothDeviceInfo = unsafe { zeroed() };
            dev_info.dw_size = size_of::<BluetoothDeviceInfo>() as u32;
            let h_find_dev = unsafe { find_first_dev(&search_params, &mut dev_info) };
            if h_find_dev == 0 {
                continue;
            }
            let _dev_find_guard = DeviceFindGuard(h_find_dev, find_dev_close);

            loop {
                let name = decode_wide_name(&dev_info.sz_name);
                let dev_rg_bytes = unsafe { dev_info.address.inner.rg_bytes };
                let device_mac_msb = [
                    dev_rg_bytes[5],
                    dev_rg_bytes[4],
                    dev_rg_bytes[3],
                    dev_rg_bytes[2],
                    dev_rg_bytes[1],
                    dev_rg_bytes[0],
                ];
                if !seen_macs.contains(&device_mac_msb)
                    && is_nintendo_legacy_bt_name(&name)
                    && !(mode == WiimotePairMode::GuestOneTwo && name.contains("RVL-CNT-01-UC"))
                {
                    seen_macs.push(device_mac_msb);
                    // Purge stale unauthenticated ghost records before re-bonding so Windows'
                    // cached failed link state does not reject a fresh Sync handshake.
                    if dev_info.f_remembered != 0 && dev_info.f_authenticated == 0 {
                        if let Some(rm) = remove_device {
                            let _ = unsafe { rm(&dev_info.address) };
                        }
                    }
                    let pin_bytes = match mode {
                        WiimotePairMode::BondSync => host_rg_bytes,
                        WiimotePairMode::GuestOneTwo => dev_rg_bytes,
                    };
                    let pass_wchars = wiimote_legacy_wchar_pin(pin_bytes);
                    // SAFETY: `pass_wchars` is a 6-element UTF-16 buffer matching `ulPasskeyLength = 6`.
                    // Blind mode (`pszPasskey != NULL`) never opens a modal dialog.
                    let auth_err = unsafe {
                        authenticate_dev(
                            null_mut(),
                            h_radio,
                            &mut dev_info,
                            pass_wchars.as_ptr(),
                            pass_wchars.len() as u32,
                        )
                    };
                    let bonded = auth_err == ERROR_SUCCESS
                        || auth_err == ERROR_NO_MORE_ITEMS
                        || dev_info.f_authenticated != 0;
                    let auth_error = (!bonded).then_some(auth_err);

                    let mut service_error = None;
                    let hid_ok = if bonded {
                        // Force SDP service enumeration before enabling HID_SERVICE_GUID, with
                        // brief retries while Windows BTHPORT settles the new link key.
                        let mut enabled = false;
                        let mut last_err = 0u32;
                        for attempt in 0..3 {
                            if attempt > 0 {
                                std::thread::sleep(std::time::Duration::from_millis(250));
                            }
                            if let Some(enum_svc) = enum_services {
                                let mut svc_count: u32 = 16;
                                let mut guids: [Guid; 16] = unsafe { zeroed() };
                                let _ = unsafe {
                                    enum_svc(h_radio, &dev_info, &mut svc_count, guids.as_mut_ptr())
                                };
                            }
                            last_err = unsafe {
                                set_service_state(
                                    h_radio,
                                    &dev_info,
                                    &HID_SERVICE_GUID,
                                    BLUETOOTH_SERVICE_ENABLE,
                                )
                            };
                            if last_err == ERROR_SUCCESS {
                                enabled = true;
                                break;
                            }
                        }
                        if !enabled {
                            service_error = Some(last_err);
                        }
                        enabled
                    } else {
                        false
                    };
                    outcomes.push(WiimotePairOutcome {
                        device_name: name,
                        device_mac_msb,
                        bonded,
                        hid_service_enabled: hid_ok,
                        auth_error,
                        service_error,
                    });
                }
                dev_info = unsafe { zeroed() };
                dev_info.dw_size = size_of::<BluetoothDeviceInfo>() as u32;
                if unsafe { find_next_dev(h_find_dev, &mut dev_info) } == 0 {
                    break;
                }
            }
        }

        Ok(outcomes)
    }
}

#[cfg(windows)]
pub use win_bt_pair::pair_wiimote_headless;

// ============================================================================
// Wiimote / Wii U Pro / Balance Board HID Codec & Backend
// ============================================================================

/// Identified Wii/Wii U extension controller (read from `0x04A400FA..=0x04A400FF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WiimoteExtension {
    Nunchuk,
    ClassicController,
    ClassicControllerPro,
    WiiUProController,
    BalanceBoard,
    MotionPlusInactive,
    MotionPlusActive,
    Unknown([u8; 6]),
}

impl WiimoteExtension {
    pub fn from_id_bytes(id: [u8; 6]) -> Self {
        match id {
            [0x00, 0x00, 0xA4, 0x20, 0x00, 0x00] => Self::Nunchuk,
            [0x00, 0x00, 0xA4, 0x20, 0x01, 0x01] => Self::ClassicController,
            [0x01, 0x00, 0xA4, 0x20, 0x01, 0x01] => Self::ClassicControllerPro,
            [_, _, 0xA4, 0x20, 0x01, 0x20] => Self::WiiUProController,
            [0x00, 0x00, 0xA4, 0x20, 0x04, 0x02] => Self::BalanceBoard,
            [0x00, 0x00, 0xA4, 0x20, 0x00, 0x05] => Self::MotionPlusInactive,
            [0x00, 0x00, 0xA4, 0x20, 0x04 | 0x05 | 0x07, 0x05] => Self::MotionPlusActive,
            other => Self::Unknown(other),
        }
    }
}

/// Build Wiimote LED + rumble output report (`0x11`).
/// `led_mask`: bit 0 = LED1 .. bit 3 = LED4.
pub fn wiimote_led_report(led_mask: u8, rumble: bool) -> [u8; 2] {
    [WIIMOTE_OUT_LEDS, ((led_mask & 0x0F) << 4) | u8::from(rumble)]
}

/// Build Wiimote data reporting mode output report (`0x12`).
pub fn wiimote_data_mode_report(continuous: bool, mode: u8, rumble: bool) -> [u8; 3] {
    let flags = (if continuous { 0x04 } else { 0x00 }) | u8::from(rumble);
    [WIIMOTE_OUT_DATA_MODE, flags, mode]
}

/// Build Wiimote status request output report (`0x15`).
pub fn wiimote_status_request(rumble: bool) -> [u8; 2] {
    [WIIMOTE_OUT_STATUS_REQ, u8::from(rumble)]
}

/// Build Wiimote register write output report (`0x16`, 22 bytes total).
///
/// Only writes to control register space (`0x04`); never touches `0x1700` EEPROM
/// (which disconnects Wii U Pro Controllers).
pub fn wiimote_register_write(addr: u32, payload: &[u8], rumble: bool) -> Result<[u8; 22]> {
    if payload.is_empty() || payload.len() > 16 {
        bail!("Wiimote register write payload must be 1..=16 bytes, got {}", payload.len());
    }
    let mut pkt = [0u8; 22];
    pkt[0] = WIIMOTE_OUT_WRITE_MEM;
    pkt[1] = WIIMOTE_MEM_REGISTERS | u8::from(rumble);
    pkt[2] = ((addr >> 16) & 0xFF) as u8;
    pkt[3] = ((addr >> 8) & 0xFF) as u8;
    pkt[4] = (addr & 0xFF) as u8;
    pkt[5] = payload.len() as u8;
    pkt[6..6 + payload.len()].copy_from_slice(payload);
    Ok(pkt)
}

/// Build Wiimote register read output report (`0x17`, 7 bytes total).
pub fn wiimote_register_read(addr: u32, len: u16, rumble: bool) -> [u8; 7] {
    [
        WIIMOTE_OUT_READ_MEM,
        WIIMOTE_MEM_REGISTERS | u8::from(rumble),
        ((addr >> 16) & 0xFF) as u8,
        ((addr >> 8) & 0xFF) as u8,
        (addr & 0xFF) as u8,
        (len >> 8) as u8,
        (len & 0xFF) as u8,
    ]
}

/// Decoded Wiimote core buttons (active high).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WiimoteCoreButtons {
    pub d_left: bool,
    pub d_right: bool,
    pub d_down: bool,
    pub d_up: bool,
    pub plus: bool,
    pub two: bool,
    pub one: bool,
    pub b: bool,
    pub a: bool,
    pub minus: bool,
    pub home: bool,
}

impl WiimoteCoreButtons {
    pub fn from_bytes(b0: u8, b1: u8) -> Self {
        Self {
            d_left: (b0 & 0x01) != 0,
            d_right: (b0 & 0x02) != 0,
            d_down: (b0 & 0x04) != 0,
            d_up: (b0 & 0x08) != 0,
            plus: (b0 & 0x10) != 0,
            two: (b1 & 0x01) != 0,
            one: (b1 & 0x02) != 0,
            b: (b1 & 0x04) != 0,
            a: (b1 & 0x08) != 0,
            minus: (b1 & 0x10) != 0,
            home: (b1 & 0x80) != 0,
        }
    }
}

/// Decoded Wiimote `0x21` memory/register read reply chunk (up to 16 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiimoteReadChunk {
    pub error: u8,
    pub addr_lo16: u16,
    pub data: Vec<u8>,
}

/// Parse a Wiimote `0x21` memory/register read reply (`[0x21, btn0, btn1, size_err, addr_hi, addr_lo, data..]`).
pub fn parse_wiimote_read_data(report: &[u8]) -> Option<WiimoteReadChunk> {
    if report.len() < 7 || report[0] != WIIMOTE_IN_READ_DATA {
        return None;
    }
    let size = usize::from((report[3] >> 4) & 0x0F) + 1;
    let error = report[3] & 0x0F;
    let addr_lo16 = u16::from_be_bytes([report[4], report[5]]);
    let avail = (report.len() - 6).min(size);
    Some(WiimoteReadChunk {
        error,
        addr_lo16,
        data: report[6..6 + avail].to_vec(),
    })
}

/// Decoded Wiimote `0x20` status report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WiimoteStatus {
    pub buttons: WiimoteCoreButtons,
    pub battery_low: bool,
    pub extension_connected: bool,
    pub speaker_enabled: bool,
    pub ir_enabled: bool,
    pub led_mask: u8,
    pub battery_raw: u8,
    pub battery_percent: u8,
}

pub fn parse_wiimote_status(report: &[u8]) -> Option<WiimoteStatus> {
    if report.len() < 7 || report[0] != WIIMOTE_IN_STATUS {
        return None;
    }
    let flags = report[3];
    let battery_raw = report[6];
    // Wiimote battery raw typically peaks near 0xC8 (200) on fresh AA cells.
    let battery_percent = ((u16::from(battery_raw) * 100) / 200).min(100) as u8;
    Some(WiimoteStatus {
        buttons: WiimoteCoreButtons::from_bytes(report[1], report[2]),
        battery_low: (flags & 0x01) != 0,
        extension_connected: (flags & 0x02) != 0,
        speaker_enabled: (flags & 0x04) != 0,
        ir_enabled: (flags & 0x08) != 0,
        led_mask: (flags >> 4) & 0x0F,
        battery_raw,
        battery_percent,
    })
}

/// Decoded Wii U Pro Controller 11-byte extension report (`0x0120`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WiiUProState {
    pub lx: u16,
    pub ly: u16,
    pub rx: u16,
    pub ry: u16,
    pub d_up: bool,
    pub d_down: bool,
    pub d_left: bool,
    pub d_right: bool,
    pub a: bool,
    pub b: bool,
    pub x: bool,
    pub y: bool,
    pub l: bool,
    pub r: bool,
    pub zl: bool,
    pub zr: bool,
    pub minus: bool,
    pub plus: bool,
    pub home: bool,
    pub l_stick: bool,
    pub r_stick: bool,
    pub battery_bars: u8,
    pub wired: bool,
    pub charging: bool,
}

/// Parse 11-byte unencrypted Wii U Pro Controller extension payload (`ext[0..11]`).
pub fn parse_wiiu_pro_ext(ext: &[u8]) -> Option<WiiUProState> {
    if ext.len() < 11 {
        return None;
    }
    let lx = u16::from_le_bytes([ext[0], ext[1]]) & 0x0FFF;
    let rx = u16::from_le_bytes([ext[2], ext[3]]) & 0x0FFF;
    let ly = u16::from_le_bytes([ext[4], ext[5]]) & 0x0FFF;
    let ry = u16::from_le_bytes([ext[6], ext[7]]) & 0x0FFF;
    // Buttons, wired, and charging are active-low (0 = active).
    let b8 = !ext[8];
    let b9 = !ext[9];
    let b10 = ext[10];
    Some(WiiUProState {
        lx,
        ly,
        rx,
        ry,
        d_right: (b8 & 0x80) != 0,
        d_down: (b8 & 0x40) != 0,
        l: (b8 & 0x20) != 0,
        minus: (b8 & 0x10) != 0,
        home: (b8 & 0x08) != 0,
        plus: (b8 & 0x04) != 0,
        r: (b8 & 0x02) != 0,
        zl: (b9 & 0x80) != 0,
        b: (b9 & 0x40) != 0,
        y: (b9 & 0x20) != 0,
        a: (b9 & 0x10) != 0,
        x: (b9 & 0x08) != 0,
        zr: (b9 & 0x04) != 0,
        d_left: (b9 & 0x02) != 0,
        d_up: (b9 & 0x01) != 0,
        battery_bars: (b10 >> 4) & 0x07,
        wired: (b10 & 0x08) == 0,
        charging: (b10 & 0x04) == 0,
        l_stick: (b10 & 0x02) == 0,
        r_stick: (b10 & 0x01) == 0,
    })
}

/// Decoded Nunchuk 6-byte extension report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NunchukState {
    pub stick_x: u8,
    pub stick_y: u8,
    pub accel_x: u16,
    pub accel_y: u16,
    pub accel_z: u16,
    pub c: bool,
    pub z: bool,
}

pub fn parse_nunchuk_ext(ext: &[u8]) -> Option<NunchukState> {
    if ext.len() < 6 {
        return None;
    }
    Some(NunchukState {
        stick_x: ext[0],
        stick_y: ext[1],
        accel_x: (u16::from(ext[2]) << 2) | u16::from((ext[5] >> 2) & 0x03),
        accel_y: (u16::from(ext[3]) << 2) | u16::from((ext[5] >> 4) & 0x03),
        accel_z: (u16::from(ext[4]) << 2) | u16::from((ext[5] >> 6) & 0x03),
        c: (ext[5] & 0x02) == 0,
        z: (ext[5] & 0x01) == 0,
    })
}

/// Wii Balance Board 3-point calibration table (`0 kg`, `17 kg`, `34 kg` for TR, BR, TL, BL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceBoardCalibration {
    pub kg_0: [u16; 4],
    pub kg_17: [u16; 4],
    pub kg_34: [u16; 4],
    pub ref_temp: Option<u8>,
}

impl BalanceBoardCalibration {
    /// Parse the 24-byte calibration block from `0x04A40024..=0x04A4003B`.
    pub fn from_bytes(cal24: &[u8], ref_temp: Option<u8>) -> Option<Self> {
        if cal24.len() < 24 {
            return None;
        }
        let read4 = |off: usize| -> [u16; 4] {
            [
                u16::from_be_bytes([cal24[off], cal24[off + 1]]),
                u16::from_be_bytes([cal24[off + 2], cal24[off + 3]]),
                u16::from_be_bytes([cal24[off + 4], cal24[off + 5]]),
                u16::from_be_bytes([cal24[off + 6], cal24[off + 7]]),
            ]
        };
        let kg_0 = read4(0);
        let kg_17 = read4(8);
        let kg_34 = read4(16);
        for i in 0..4 {
            if !(kg_0[i] < kg_17[i] && kg_17[i] < kg_34[i]) {
                return None;
            }
        }
        Some(Self {
            kg_0,
            kg_17,
            kg_34,
            ref_temp,
        })
    }

    /// Parse a 28-byte calibration block (`24B` table + `4B` BE CRC-32) with checksum verification.
    pub fn from_bytes_verified(cal28: &[u8], ref_temp: Option<u8>) -> Option<Self> {
        if cal28.len() < 28 {
            return None;
        }
        let expected = u32::from_be_bytes([cal28[24], cal28[25], cal28[26], cal28[27]]);
        if crc32_ieee(&cal28[..24]) != expected {
            return None;
        }
        Self::from_bytes(&cal28[..24], ref_temp)
    }

    /// Interpolate a single load-cell corner in kilograms (returns `0.0` if `idx >= 4`).
    pub fn corner_kg(&self, idx: usize, raw: u16) -> f32 {
        let (Some(&raw0), Some(&raw17), Some(&raw34)) =
            (self.kg_0.get(idx), self.kg_17.get(idx), self.kg_34.get(idx))
        else {
            return 0.0;
        };
        if !(raw0 < raw17 && raw17 < raw34) {
            return 0.0;
        }
        let c0 = raw0 as f32;
        let c17 = raw17 as f32;
        let c34 = raw34 as f32;
        let r = raw as f32;
        if r <= c0 {
            0.0
        } else if r < c17 {
            let denom = (c17 - c0).max(1.0);
            17.0 * (r - c0) / denom
        } else {
            let denom = (c34 - c17).max(1.0);
            17.0 + 17.0 * (r - c17) / denom
        }
    }

    /// Compute total weight in kg (optionally temperature-compensated) from 4 raw corners
    /// `[top_right, bottom_right, top_left, bottom_left]`.
    pub fn total_kg(&self, raw: [u16; 4], board_temp: Option<u8>) -> f32 {
        let sum: f32 = (0..4).map(|i| self.corner_kg(i, raw[i])).sum();
        match (board_temp, self.ref_temp) {
            (Some(t), Some(rt)) => {
                0.999 * sum * (1.0 - 0.0007 * (f32::from(t) - f32::from(rt)))
            }
            _ => sum,
        }
    }
}

/// Decoded Wii Balance Board 11-byte extension report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BalanceBoardRaw {
    pub top_right: u16,
    pub bottom_right: u16,
    pub top_left: u16,
    pub bottom_left: u16,
    pub temperature: u8,
    pub battery_raw: u8,
}

pub fn parse_balance_board_ext(ext: &[u8]) -> Option<BalanceBoardRaw> {
    if ext.len() < 11 {
        return None;
    }
    Some(BalanceBoardRaw {
        top_right: u16::from_be_bytes([ext[0], ext[1]]),
        bottom_right: u16::from_be_bytes([ext[2], ext[3]]),
        top_left: u16::from_be_bytes([ext[4], ext[5]]),
        bottom_left: u16::from_be_bytes([ext[6], ext[7]]),
        temperature: ext[8],
        battery_raw: ext[10],
    })
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320`) used by the Balance Board calibration block.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    !crate::dualsense::crc32_update(0xFFFF_FFFFu32, data)
}

/// Protocol-agnostic `CapabilityBackend` for Wiimote, Wii U Pro, and Balance Board.
pub struct WiimoteBackend {
    transport: Arc<dyn Transport>,
    model: NintendoModel,
    rumble_active: AtomicBool,
}

impl WiimoteBackend {
    pub fn new(transport: Arc<dyn Transport>, model: NintendoModel) -> Self {
        Self {
            transport,
            model,
            rumble_active: AtomicBool::new(false),
        }
    }

    pub fn set_player_leds(&self, led_mask: u8) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let pkt = wiimote_led_report(led_mask, self.rumble_active.load(Ordering::Relaxed));
        self.transport.write_output(&pkt)
    }

    pub fn set_rumble(&self, on: bool) -> Result<()> {
        let class = if on {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        crate::safety::gate_write(class, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.transport.write_output(&[WIIMOTE_OUT_RUMBLE, u8::from(on)])?;
        self.rumble_active.store(on, Ordering::Relaxed);
        Ok(())
    }

    /// Read `1..=16` bytes read-only from Wiimote control register space (`0x04xxxxxx`) via `0x17`.
    /// Never reads or writes EEPROM (`0x1700`), keeping Wii U Pro connections stable.
    pub fn read_register(&self, addr: u32, len: u16) -> Result<Vec<u8>> {
        if len == 0 || len > 16 {
            bail!("Wiimote register read length must be 1..=16, got {len}");
        }
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let pkt = wiimote_register_read(addr, len, self.rumble_active.load(Ordering::Relaxed));
        self.transport.write_output(&pkt)?;
        let want_lo16 = (addr & 0xFFFF) as u16;
        let mut buf = [0u8; 32];
        for _ in 0..16 {
            let n = self.transport.read_input(&mut buf, 60)?.min(buf.len());
            if let Some(chunk) = parse_wiimote_read_data(&buf[..n]) {
                if chunk.addr_lo16 == want_lo16 {
                    if chunk.error != 0 {
                        bail!("Wiimote register read at {addr:#010x} failed with error {}", chunk.error);
                    }
                    return Ok(chunk.data);
                }
            }
        }
        bail!("timed out waiting for Wiimote register read at {addr:#010x} ({len}B)")
    }

    /// Probe the 6-byte extension ID at `0x04A400FA` (distinguishes Wii U Pro from Wii Remote Plus
    /// even when Windows `HidD_GetProductString` reports `"Nintendo RVL-CNT-01-TR"` for both).
    /// Performs unencrypted extension init (`0x55`/`0x00`) if the first read-only probe returns
    /// an uninitialized error or all `0xFF`.
    pub fn probe_extension(&self, allow_init: bool) -> Result<WiimoteExtension> {
        let try_read = || -> Result<[u8; 6]> {
            let bytes = self.read_register(WIIMOTE_REG_EXT_ID, 6)?;
            if bytes.len() < 6 {
                bail!("short Wiimote extension ID ({}B)", bytes.len());
            }
            let mut id = [0u8; 6];
            id.copy_from_slice(&bytes[..6]);
            Ok(id)
        };
        match try_read() {
            Ok(id) if id != [0xFF; 6] => Ok(WiimoteExtension::from_id_bytes(id)),
            Ok(_) | Err(_) if allow_init => {
                self.init_extension_unencrypted()?;
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(WiimoteExtension::from_id_bytes(try_read()?))
            }
            Ok(id) => Ok(WiimoteExtension::from_id_bytes(id)),
            Err(e) => Err(e),
        }
    }

    /// Query a single Wiimote `0x20` status report (`0x15`).
    pub fn read_status(&self) -> Result<WiimoteStatus> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let req = wiimote_status_request(self.rumble_active.load(Ordering::Relaxed));
        self.transport.write_output(&req)?;
        let mut buf = [0u8; 32];
        for _ in 0..8 {
            let n = self.transport.read_input(&mut buf, 60)?.min(buf.len());
            if let Some(status) = parse_wiimote_status(&buf[..n]) {
                return Ok(status);
            }
        }
        bail!("timed out waiting for Wiimote status reply (0x20)")
    }

    /// Initialize attached extension controller in unencrypted mode (`0x55` -> `0xF0`, `0x00` -> `0xFB`).
    pub fn init_extension_unencrypted(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let rumble = self.rumble_active.load(Ordering::Relaxed);
        let p1 = wiimote_register_write(WIIMOTE_REG_EXT_INIT_1, &[0x55], rumble)?;
        let p2 = wiimote_register_write(WIIMOTE_REG_EXT_INIT_2, &[0x00], rumble)?;
        self.transport.write_output(&p1)?;
        // Older RVL-CNT-01 Wiimotes over BlueZ/Windows BT HID can drop back-to-back 0x16 writes.
        std::thread::sleep(std::time::Duration::from_millis(15));
        self.transport.write_output(&p2)
    }

    pub fn set_data_reporting_mode(&self, continuous: bool, mode: u8) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let pkt = wiimote_data_mode_report(
            continuous,
            mode,
            self.rumble_active.load(Ordering::Relaxed),
        );
        self.transport.write_output(&pkt)
    }
}

impl CapabilityBackend for WiimoteBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut caps = vec!["hid-input", "nintendo-wii", "player-leds", "rumble"];
        match self.model {
            NintendoModel::WiiUPro => caps.push("dual-analog-sticks"),
            NintendoModel::WiiBalanceBoard => caps.push("load-cell-scale"),
            _ => {
                caps.push("accelerometer");
                caps.push("extension-port");
            }
        }
        HardwareDescriptor {
            dialect: "nintendo-wii",
            name: Some(self.model.name().to_string()),
            capabilities: caps,
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "nintendo-wii"
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let req = wiimote_status_request(self.rumble_active.load(Ordering::Relaxed));
        self.transport.write_output(&req).ok()?;
        let mut buf = [0u8; 32];
        for _ in 0..8 {
            let n = self.transport.read_input(&mut buf, 60).ok()?.min(buf.len());
            if let Some(status) = parse_wiimote_status(&buf[..n]) {
                return Some(BatteryInfo {
                    percent: status.battery_percent,
                    charging: false,
                    voltage_mv: None,
                    source: "nintendo-wii-status",
                });
            }
        }
        None
    }
}

// ============================================================================
// Nintendo Switch Pro / Joy-Con / NSO HID Codec & Backend
// ============================================================================

/// USB-only initialization handshake packets (`0x80` output report, matching SDL's
/// `HIDAPI_DriverSwitch_OpenJoystick`: MAC query, initial handshake, 3 Mbit baud switch,
/// post-baud handshake, and disable-Bluetooth-timeout / ForceUSB).
pub const SWITCH_USB_HANDSHAKE_SEQ: [[u8; 2]; 5] = [
    [SWITCH_OUT_USB_CMD, 0x01], // Request MAC
    [SWITCH_OUT_USB_CMD, 0x02], // Handshake (1 Mbit)
    [SWITCH_OUT_USB_CMD, 0x03], // 3 Mbit baud switch
    [SWITCH_OUT_USB_CMD, 0x02], // Handshake (3 Mbit)
    [SWITCH_OUT_USB_CMD, 0x04], // Disable USB timeout (ForceUSB)
];

/// Encode one side (4 bytes) of Nintendo Switch HD Rumble from `(freq_hz, amp)`.
///
/// Clamps `freq_hz` to `[40.88, 1252.57]` Hz and `amp` to `[0.0, 1.0]` (safe LRA ceiling).
pub fn encode_hd_rumble_side(freq_hz: f32, amp: f32) -> [u8; 4] {
    if !amp.is_finite() || amp <= 0.0 || !freq_hz.is_finite() {
        return [0x00, 0x01, 0x40, 0x40];
    }
    let freq = freq_hz.clamp(40.88, 1252.57);
    let amp = amp.clamp(0.0, 1.0);

    let enc_freq = ((freq / 10.0).log2() * 32.0).round() as i32;
    let hf: u16 = ((enc_freq - 0x60).clamp(0x01, 0x7F) as u16) * 4;
    let lf: u8 = (enc_freq - 0x40).clamp(0x01, 0x7F) as u8;

    let enc_amp: u8 = if amp > 0.23 {
        ((amp * 8.7).log2() * 32.0).round().clamp(0.0, 100.0) as u8
    } else if amp > 0.12 {
        ((amp * 17.0).log2() * 16.0).round().clamp(0.0, 100.0) as u8
    } else {
        // Low-amplitude range (0.008..=0.12) linear-to-step mapping into 0x01..=0x10.
        ((amp / 0.12) * 16.0).round().clamp(1.0, 16.0) as u8
    };

    let hf_amp: u8 = enc_amp.saturating_mul(2).min(0xC8);
    let lf_half = (enc_amp & 1) != 0;
    let lf_amp: u8 = (enc_amp / 2).saturating_add(0x40).min(0x72);

    [
        (hf & 0xFF) as u8,
        hf_amp | (((hf >> 8) & 0x01) as u8),
        lf | if lf_half { 0x80 } else { 0x00 },
        lf_amp,
    ]
}

/// Build a 64-byte Switch `0x01` subcommand + rumble output report.
pub fn build_switch_subcommand(
    packet_counter: u8,
    rumble: [u8; 8],
    subcmd: u8,
    args: &[u8],
) -> [u8; 64] {
    let mut pkt = [0u8; 64];
    pkt[0] = SWITCH_OUT_SUBCMD;
    pkt[1] = packet_counter & 0x0F;
    pkt[2..10].copy_from_slice(&rumble);
    pkt[10] = subcmd;
    let copy_len = args.len().min(64 - 11);
    pkt[11..11 + copy_len].copy_from_slice(&args[..copy_len]);
    pkt
}

/// Build a 10-byte Switch `0x10` rumble-only output report.
pub fn build_switch_rumble_only(packet_counter: u8, rumble: [u8; 8]) -> [u8; 10] {
    let mut pkt = [0u8; 10];
    pkt[0] = SWITCH_OUT_RUMBLE;
    pkt[1] = packet_counter & 0x0F;
    pkt[2..10].copy_from_slice(&rumble);
    pkt
}

/// Build SPI flash read subcommand arguments (`addr: u32le`, `len: u8`, max 29 bytes).
pub fn switch_spi_read_args(addr: u32, len: u8) -> [u8; 5] {
    let a = addr.to_le_bytes();
    [a[0], a[1], a[2], a[3], len.min(SWITCH_SPI_MAX_READ)]
}

/// Extract payload bytes from a Switch `0x21` reply to a read-only `0x10` SPI flash read.
pub fn parse_switch_spi_reply(
    report: &[u8],
    expected_addr: u32,
    expected_len: u8,
) -> Option<&[u8]> {
    let want_len = usize::from(expected_len);
    if want_len == 0 || want_len > usize::from(SWITCH_SPI_MAX_READ) {
        return None;
    }
    if report.len() < 20 + want_len
        || report[0] != SWITCH_IN_SUBCMD_REPLY
        || (report[13] & 0x80) == 0
        || report[14] != SWITCH_SUBCMD_SPI_READ
    {
        return None;
    }
    let addr = u32::from_le_bytes([report[15], report[16], report[17], report[18]]);
    if addr != expected_addr || usize::from(report[19]) < want_len {
        return None;
    }
    Some(&report[20..20 + want_len])
}

/// Per-unit 12-bit analog stick calibration read from Switch SPI flash (`0x603D`/`0x6046` or `0x8010`/`0x801B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchStickCalibration {
    pub x_center: u16,
    pub x_max_above: u16,
    pub x_min_below: u16,
    pub y_center: u16,
    pub y_max_above: u16,
    pub y_min_below: u16,
}

impl SwitchStickCalibration {
    fn unpack_6x12(b: &[u8]) -> Option<[u16; 6]> {
        if b.len() < 9 || b[..9].iter().all(|&v| v == 0xFF) {
            return None;
        }
        Some([
            u16::from(b[0]) | ((u16::from(b[1]) & 0x0F) << 8),
            (u16::from(b[1]) >> 4) | (u16::from(b[2]) << 4),
            u16::from(b[3]) | ((u16::from(b[4]) & 0x0F) << 8),
            (u16::from(b[4]) >> 4) | (u16::from(b[5]) << 4),
            u16::from(b[6]) | ((u16::from(b[7]) & 0x0F) << 8),
            (u16::from(b[7]) >> 4) | (u16::from(b[8]) << 4),
        ])
    }

    fn validated(self) -> Option<Self> {
        let valid_axis = |center: u16, max_above: u16, min_below: u16| {
            (1..=4094).contains(&center)
                && max_above > 0
                && max_above < 4095
                && min_below > 0
                && min_below < 4095
        };
        (valid_axis(self.x_center, self.x_max_above, self.x_min_below)
            && valid_axis(self.y_center, self.y_max_above, self.y_min_below))
        .then_some(self)
    }

    /// Parse 9-byte left stick calibration (`0x603D` or `0x8012`): `[x_max, y_max, x_ctr, y_ctr, x_min, y_min]`.
    pub fn from_left_bytes(cal9: &[u8]) -> Option<Self> {
        let [x_max_above, y_max_above, x_center, y_center, x_min_below, y_min_below] =
            Self::unpack_6x12(cal9)?;
        Self {
            x_center,
            x_max_above,
            x_min_below,
            y_center,
            y_max_above,
            y_min_below,
        }
        .validated()
    }

    /// Parse 9-byte right stick calibration (`0x6046` or `0x801D`): `[x_ctr, y_ctr, x_min, y_min, x_max, y_max]`.
    pub fn from_right_bytes(cal9: &[u8]) -> Option<Self> {
        let [x_center, y_center, x_min_below, y_min_below, x_max_above, y_max_above] =
            Self::unpack_6x12(cal9)?;
        Self {
            x_center,
            x_max_above,
            x_min_below,
            y_center,
            y_max_above,
            y_min_below,
        }
        .validated()
    }

    /// Parse 11-byte user left stick calibration (`0x8010`: `0xB2 0xA1` magic + 9B payload).
    pub fn from_user_left_bytes(cal11: &[u8]) -> Option<Self> {
        if cal11.len() < 11 || cal11[..2] != SWITCH_SPI_USER_MAGIC {
            return None;
        }
        Self::from_left_bytes(&cal11[2..11])
    }

    /// Parse 11-byte user right stick calibration (`0x801B`: `0xB2 0xA1` magic + 9B payload).
    pub fn from_user_right_bytes(cal11: &[u8]) -> Option<Self> {
        if cal11.len() < 11 || cal11[..2] != SWITCH_SPI_USER_MAGIC {
            return None;
        }
        Self::from_right_bytes(&cal11[2..11])
    }

    /// Normalize a raw 12-bit `(x, y)` reading to `[-1.0, 1.0]` using per-axis asymmetric throw bounds.
    pub fn normalize(self, raw_x: u16, raw_y: u16) -> (f32, f32) {
        let axis = |raw: u16, center: u16, max_above: u16, min_below: u16| -> f32 {
            let d = i32::from(raw) - i32::from(center);
            if d >= 0 {
                (d as f32 / f32::from(max_above.max(1))).clamp(0.0, 1.0)
            } else {
                (d as f32 / f32::from(min_below.max(1))).clamp(-1.0, 0.0)
            }
        };
        (
            axis(raw_x, self.x_center, self.x_max_above, self.x_min_below),
            axis(raw_y, self.y_center, self.y_max_above, self.y_min_below),
        )
    }
}

/// Per-unit 6-axis LSM6DS3 IMU calibration read from Switch SPI flash (`0x6020` or `0x8026`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchImuCalibration {
    pub accel_origin: [i16; 3],
    pub accel_sens: [i16; 3],
    pub gyro_origin: [i16; 3],
    pub gyro_sens: [i16; 3],
}

impl SwitchImuCalibration {
    /// Parse 24-byte factory/user IMU calibration (`accel_origin[3], accel_sens[3], gyro_origin[3], gyro_sens[3]`).
    pub fn from_bytes(cal24: &[u8]) -> Option<Self> {
        if cal24.len() < 24 || cal24[..24].iter().all(|&v| v == 0xFF) {
            return None;
        }
        let read3 = |off: usize| -> [i16; 3] {
            [
                i16::from_le_bytes([cal24[off], cal24[off + 1]]),
                i16::from_le_bytes([cal24[off + 2], cal24[off + 3]]),
                i16::from_le_bytes([cal24[off + 4], cal24[off + 5]]),
            ]
        };
        let accel_origin = read3(0);
        let accel_sens = read3(6);
        let gyro_origin = read3(12);
        let gyro_sens = read3(18);
        for i in 0..3 {
            let a_den = i32::from(accel_sens[i]) - i32::from(accel_origin[i]);
            let g_den = i32::from(gyro_sens[i]) - i32::from(gyro_origin[i]);
            if a_den.abs() < 100 || g_den.abs() < 100 {
                return None;
            }
        }
        Some(Self {
            accel_origin,
            accel_sens,
            gyro_origin,
            gyro_sens,
        })
    }

    /// Parse 26-byte user IMU calibration (`0x8026`: `0xB2 0xA1` magic + 24B payload).
    pub fn from_user_bytes(cal26: &[u8]) -> Option<Self> {
        if cal26.len() < 26 || cal26[..2] != SWITCH_SPI_USER_MAGIC {
            return None;
        }
        Self::from_bytes(&cal26[2..26])
    }

    /// Convert raw accel to G using per-unit calibration (`4.0 G / (sens - origin)` per LSM6DS3 ±8G scale).
    pub fn accel_g(self, raw: SwitchImuRaw) -> [f32; 3] {
        let vals = [raw.accel_x, raw.accel_y, raw.accel_z];
        let mut out = [0.0f32; 3];
        for i in 0..3 {
            let denom = f32::from(self.accel_sens[i]) - f32::from(self.accel_origin[i]);
            out[i] = f32::from(vals[i]) * (4.0 / denom);
        }
        out
    }

    /// Convert raw gyro to deg/sec using per-unit zero-rate bias and LSM6DS3 `936.0 dps` calibration scale.
    pub fn gyro_dps(self, raw: SwitchImuRaw) -> [f32; 3] {
        let vals = [raw.gyro_x, raw.gyro_y, raw.gyro_z];
        let mut out = [0.0f32; 3];
        for i in 0..3 {
            let denom = f32::from(self.gyro_sens[i]) - f32::from(self.gyro_origin[i]);
            out[i] = (f32::from(vals[i]) - f32::from(self.gyro_origin[i])) * (936.0 / denom);
        }
        out
    }
}

/// Combined per-unit calibration snapshot loaded read-only from Switch SPI flash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchCalibration {
    pub left_stick: Option<SwitchStickCalibration>,
    pub right_stick: Option<SwitchStickCalibration>,
    pub imu: Option<SwitchImuCalibration>,
}

impl SwitchCalibration {
    /// Convert Switch SPI stick + IMU calibration into the generic [`crate::layout::PadCalibration`]
    /// consumed by `layout.rs` and `controls.rs`.
    #[must_use]
    pub fn to_pad_calibration(&self) -> crate::layout::PadCalibration {
        let mut out = crate::layout::PadCalibration::default();
        if let Some(l) = self.left_stick {
            out.axes.insert(
                "left_x".into(),
                crate::layout::AxisCalibration {
                    center: f32::from(l.x_center),
                    min_below: f32::from(l.x_min_below),
                    max_above: f32::from(l.x_max_above),
                },
            );
            out.axes.insert(
                "left_y".into(),
                crate::layout::AxisCalibration {
                    center: f32::from(l.y_center),
                    min_below: f32::from(l.y_min_below),
                    max_above: f32::from(l.y_max_above),
                },
            );
        }
        if let Some(r) = self.right_stick {
            out.axes.insert(
                "right_x".into(),
                crate::layout::AxisCalibration {
                    center: f32::from(r.x_center),
                    min_below: f32::from(r.x_min_below),
                    max_above: f32::from(r.x_max_above),
                },
            );
            out.axes.insert(
                "right_y".into(),
                crate::layout::AxisCalibration {
                    center: f32::from(r.y_center),
                    min_below: f32::from(r.y_min_below),
                    max_above: f32::from(r.y_max_above),
                },
            );
        }
        if let Some(im) = self.imu {
            let mut accel_scale = [0.000_244f32; 3];
            let mut gyro_scale = [0.001_065_17f32; 3];
            for i in 0..3 {
                let a_den = f32::from(im.accel_sens[i]) - f32::from(im.accel_origin[i]);
                let g_den = f32::from(im.gyro_sens[i]) - f32::from(im.gyro_origin[i]);
                if a_den.abs() >= 100.0 {
                    accel_scale[i] = 4.0 / a_den;
                }
                if g_den.abs() >= 100.0 {
                    gyro_scale[i] = (936.0 / g_den).to_radians();
                }
            }
            out.imu = Some(crate::layout::ImuCalibration {
                accel_origin: im.accel_origin.map(f32::from),
                accel_scale,
                gyro_origin: im.gyro_origin.map(f32::from),
                gyro_scale,
            });
        }
        out
    }
}

/// Read-only firmware and Bluetooth MAC metadata returned by Switch subcommand `0x02`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchDeviceInfo {
    pub fw_major: u8,
    pub fw_minor: u8,
    /// `1` = Joy-Con (L), `2` = Joy-Con (R), `3` = Pro Controller.
    pub controller_type: u8,
    pub bt_mac: [u8; 6],
    pub use_spi_colors: u8,
}

/// Parse a Switch `0x21` reply to read-only subcommand `0x02` (Request Device Info).
pub fn parse_switch_device_info(report: &[u8]) -> Option<SwitchDeviceInfo> {
    if report.len() < 27
        || report[0] != SWITCH_IN_SUBCMD_REPLY
        || (report[13] & 0x80) == 0
        || report[14] != SWITCH_SUBCMD_REQ_DEV_INFO
    {
        return None;
    }
    Some(SwitchDeviceInfo {
        fw_major: report[15],
        fw_minor: report[16],
        controller_type: report[17],
        bt_mac: [
            report[19],
            report[20],
            report[21],
            report[22],
            report[23],
            report[24],
        ],
        use_spi_colors: report[26],
    })
}

/// Factory stick deadzone and range ratio stored at Switch SPI `0x6086` (left) / `0x6098` (right).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchStickFactoryParams {
    pub deadzone: u16,
    pub range_ratio: u16,
}

impl SwitchStickFactoryParams {
    /// Parse the 18-byte SPI block (`deadzone` and `range_ratio` sit as 12-bit LE fields at bytes `3..6`).
    pub fn from_bytes(raw18: &[u8]) -> Option<Self> {
        if raw18.len() < 6 || raw18[..6].iter().all(|&b| b == 0xFF) {
            return None;
        }
        let deadzone = u16::from(raw18[3]) | ((u16::from(raw18[4]) & 0x0F) << 8);
        let range_ratio = (u16::from(raw18[4]) >> 4) | (u16::from(raw18[5]) << 4);
        Some(Self { deadzone, range_ratio })
    }
}

/// Physical controller shell colors stored at Switch SPI `0x6050..=0x605B`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchShellColors {
    pub body: [u8; 3],
    pub buttons: [u8; 3],
    pub left_grip: Option<[u8; 3]>,
    pub right_grip: Option<[u8; 3]>,
}

impl SwitchShellColors {
    /// Parse 12-byte SPI color table (`body`, `buttons`, `left_grip`, `right_grip`).
    /// Returns `None` on erased (`0xFF`) flash; omits `[0xFF, 0xFF, 0xFF]` grip colors
    /// (absent on Joy-Cons and pre-5.0.0 Pro Controller firmware).
    pub fn from_bytes(raw12: &[u8]) -> Option<Self> {
        if raw12.len() < 12 || raw12[..6].iter().all(|&b| b == 0xFF) {
            return None;
        }
        let body = [raw12[0], raw12[1], raw12[2]];
        let buttons = [raw12[3], raw12[4], raw12[5]];
        let opt_rgb = |s: &[u8]| -> Option<[u8; 3]> {
            let rgb = [s[0], s[1], s[2]];
            (rgb != [0xFF, 0xFF, 0xFF]).then_some(rgb)
        };
        Some(Self {
            body,
            buttons,
            left_grip: opt_rgb(&raw12[6..9]),
            right_grip: opt_rgb(&raw12[9..12]),
        })
    }
}

/// Parse the 16-byte ASCII serial number stored at Switch SPI `0x6000..=0x600F`.
pub fn parse_switch_serial(raw16: &[u8]) -> Option<String> {
    if raw16.is_empty() || raw16[0] == 0x00 || raw16[0] == 0xFF {
        return None;
    }
    let end = raw16
        .iter()
        .position(|&b| b == 0x00 || b == 0xFF)
        .unwrap_or(raw16.len().min(16));
    if end == 0 {
        return None;
    }
    let slice = &raw16[..end];
    if !slice.iter().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    std::str::from_utf8(slice).ok().map(str::to_string)
}

/// Read-only device identity (serial + physical shell colors) from Switch SPI flash.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SwitchDeviceIdentity {
    pub serial: Option<String>,
    pub colors: Option<SwitchShellColors>,
}

/// Build the 4-byte Switch Home ring LED subcommand (`0x38`) payload for solid brightness (`0..=15`).
/// `0` turns the Home LED off; `1..=15` latches steady illumination at that intensity.
pub const fn build_switch_home_led_solid(intensity_0_to_15: u8) -> [u8; 4] {
    let level = if intensity_0_to_15 > 15 { 15 } else { intensity_0_to_15 };
    if level == 0 {
        [0x00, 0x00, 0x00, 0x00]
    } else {
        let hi = level << 4;
        [0x01, hi, hi, 0x00]
    }
}

/// Single 6-axis IMU sample from a Switch `0x30` report (raw signed 16-bit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SwitchImuRaw {
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,
    pub gyro_x: i16,
    pub gyro_y: i16,
    pub gyro_z: i16,
}

impl SwitchImuRaw {
    /// Convert raw accel to G using default ±8G scale (`0.000244 G/LSB`).
    pub fn accel_g(self) -> [f32; 3] {
        const SCALE: f32 = 0.000_244;
        [
            f32::from(self.accel_x) * SCALE,
            f32::from(self.accel_y) * SCALE,
            f32::from(self.accel_z) * SCALE,
        ]
    }

    /// Convert raw gyro to deg/sec using default ±2000 dps scale (`0.06103 dps/LSB`).
    pub fn gyro_dps(self) -> [f32; 3] {
        const SCALE: f32 = 0.061_03;
        [
            f32::from(self.gyro_x) * SCALE,
            f32::from(self.gyro_y) * SCALE,
            f32::from(self.gyro_z) * SCALE,
        ]
    }
}

/// Decoded Switch `0x30` Standard Full input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchStandardReport {
    pub timer: u8,
    pub battery_percent: u8,
    pub charging: bool,
    pub usb_powered: bool,
    pub buttons_right: u8,
    pub buttons_shared: u8,
    pub buttons_left: u8,
    pub left_stick: (u16, u16),
    pub right_stick: (u16, u16),
    pub imu_samples: [SwitchImuRaw; 3],
}

/// Parse a Switch `0x30` Standard Full input report (at least 49 bytes with IMU, or 13 bytes without).
pub fn parse_switch_standard_report(report: &[u8]) -> Option<SwitchStandardReport> {
    if report.len() < 13 || report[0] != SWITCH_IN_STANDARD_FULL {
        return None;
    }
    let batt_conn = report[2];
    let batt_nibble = batt_conn >> 4;
    let charging = (batt_nibble & 0x01) != 0;
    let battery_percent = match batt_nibble & 0x0E {
        8 => 100,
        6 => 75,
        4 => 50,
        2 => 25,
        _ => 0,
    };
    let usb_powered = (batt_conn & 0x01) != 0;

    let lx = u16::from(report[6]) | ((u16::from(report[7]) & 0x0F) << 8);
    let ly = (u16::from(report[7]) >> 4) | (u16::from(report[8]) << 4);
    let rx = u16::from(report[9]) | ((u16::from(report[10]) & 0x0F) << 8);
    let ry = (u16::from(report[10]) >> 4) | (u16::from(report[11]) << 4);

    let mut imu_samples = [SwitchImuRaw::default(); 3];
    if report.len() >= 49 {
        for (i, slot) in imu_samples.iter_mut().enumerate() {
            let base = 13 + i * 12;
            *slot = SwitchImuRaw {
                accel_x: i16::from_le_bytes([report[base], report[base + 1]]),
                accel_y: i16::from_le_bytes([report[base + 2], report[base + 3]]),
                accel_z: i16::from_le_bytes([report[base + 4], report[base + 5]]),
                gyro_x: i16::from_le_bytes([report[base + 6], report[base + 7]]),
                gyro_y: i16::from_le_bytes([report[base + 8], report[base + 9]]),
                gyro_z: i16::from_le_bytes([report[base + 10], report[base + 11]]),
            };
        }
    }

    Some(SwitchStandardReport {
        timer: report[1],
        battery_percent,
        charging,
        usb_powered,
        buttons_right: report[3],
        buttons_shared: report[4],
        buttons_left: report[5],
        left_stick: (lx, ly),
        right_stick: (rx, ry),
        imu_samples,
    })
}

/// Protocol-agnostic `CapabilityBackend` for Nintendo Switch Pro / Joy-Con / NSO controllers.
pub struct SwitchControllerBackend {
    transport: Arc<dyn Transport>,
    model: NintendoModel,
    pkt_counter: AtomicU8,
}

impl SwitchControllerBackend {
    pub fn new(transport: Arc<dyn Transport>, model: NintendoModel) -> Self {
        Self {
            transport,
            model,
            pkt_counter: AtomicU8::new(0),
        }
    }

    fn next_counter(&self) -> u8 {
        self.pkt_counter.fetch_add(1, Ordering::Relaxed) & 0x0F
    }

    /// Match the collection's declared `0x01` output report length (49B over Bluetooth, 64B over USB)
    /// so Bluetooth HID handles never reject oversized 64-byte packets.
    fn subcommand_wire_len(&self, arg_len: usize) -> usize {
        let min_len = (11 + arg_len.min(38)).min(SWITCH_BT_SUBCMD_LEN);
        match self.transport.output_report_len(SWITCH_OUT_SUBCMD) {
            Some(n) if n >= min_len => n.min(SWITCH_USB_SUBCMD_LEN),
            _ => SWITCH_BT_SUBCMD_LEN,
        }
    }

    fn write_subcommand_unlocked(&self, subcmd: u8, args: &[u8]) -> Result<()> {
        let pkt = build_switch_subcommand(self.next_counter(), SWITCH_NEUTRAL_RUMBLE, subcmd, args);
        let wire_len = self.subcommand_wire_len(args.len());
        self.transport.write_output(&pkt[..wire_len])
    }

    /// Read `1..=29` bytes read-only from Switch controller SPI flash via subcommand `0x10`.
    /// Never issues SPI write (`0x11`) or erase (`0x12`) opcodes.
    pub fn read_spi_flash(&self, addr: u32, len: u8) -> Result<Vec<u8>> {
        if len == 0 || len > SWITCH_SPI_MAX_READ {
            bail!(
                "Switch SPI read length must be 1..={SWITCH_SPI_MAX_READ}, got {len}"
            );
        }
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let args = switch_spi_read_args(addr, len);
        self.write_subcommand_unlocked(SWITCH_SUBCMD_SPI_READ, &args)?;
        let mut buf = switch_input_buf(self.transport.as_ref(), SWITCH_IN_SUBCMD_REPLY);
        for _ in 0..12 {
            let n = self.transport.read_input(&mut buf, 40)?.min(buf.len());
            if let Some(payload) = parse_switch_spi_reply(&buf[..n], addr, len) {
                return Ok(payload.to_vec());
            }
        }
        bail!("timed out waiting for Switch SPI read reply at {addr:#06x} ({len}B)")
    }

    /// Load per-unit stick and 6-axis IMU calibration read-only from SPI flash, preferring
    /// populated user calibration (`0x8010`/`0x801B`/`0x8026`) over factory blocks (`0x603D`/`0x6046`/`0x6020`).
    pub fn read_calibration(&self) -> SwitchCalibration {
        let mut left_stick = None;
        let mut right_stick = None;
        if let Ok(user_sticks) = self.read_spi_flash(SWITCH_SPI_USER_LEFT_STICK_CAL, 22) {
            left_stick = SwitchStickCalibration::from_user_left_bytes(&user_sticks[..11]);
            right_stick = SwitchStickCalibration::from_user_right_bytes(&user_sticks[11..22]);
        }
        if left_stick.is_none() || right_stick.is_none() {
            if let Ok(fct_sticks) = self.read_spi_flash(SWITCH_SPI_FACTORY_LEFT_STICK_CAL, 18) {
                if left_stick.is_none() {
                    left_stick = SwitchStickCalibration::from_left_bytes(&fct_sticks[..9]);
                }
                if right_stick.is_none() {
                    right_stick = SwitchStickCalibration::from_right_bytes(&fct_sticks[9..18]);
                }
            }
        }
        let imu = self
            .read_spi_flash(SWITCH_SPI_USER_IMU_CAL, 26)
            .ok()
            .and_then(|b| SwitchImuCalibration::from_user_bytes(&b))
            .or_else(|| {
                self.read_spi_flash(SWITCH_SPI_FACTORY_IMU_CAL, 24)
                    .ok()
                    .and_then(|b| SwitchImuCalibration::from_bytes(&b))
            });
        SwitchCalibration {
            left_stick,
            right_stick,
            imu,
        }
    }

    /// Read an arbitrary bounded byte range read-only from Switch SPI flash (`0x00000..0x80000`)
    /// in 29-byte `0x10` chunks for right-to-repair archival backups.
    pub fn read_spi_range(&self, start_addr: u32, total_len: usize) -> Result<Vec<u8>> {
        let end = (start_addr as usize)
            .checked_add(total_len)
            .ok_or_else(|| anyhow::anyhow!("Switch SPI read range overflow"))?;
        if total_len == 0 || end > SWITCH_SPI_FLASH_SIZE {
            bail!(
                "Switch SPI range {start_addr:#06x}..+{total_len} exceeds 512 KiB flash boundary ({SWITCH_SPI_FLASH_SIZE})"
            );
        }
        let mut out = Vec::with_capacity(total_len);
        let mut offset = 0usize;
        while offset < total_len {
            let chunk = (total_len - offset).min(usize::from(SWITCH_SPI_MAX_READ)) as u8;
            let addr = start_addr + offset as u32;
            let bytes = self.read_spi_flash(addr, chunk)?;
            out.extend_from_slice(&bytes);
            offset += usize::from(chunk);
        }
        Ok(out)
    }

    /// Read firmware version, controller type, and Bluetooth MAC via read-only subcommand `0x02`.
    pub fn read_device_info(&self) -> Result<SwitchDeviceInfo> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.write_subcommand_unlocked(SWITCH_SUBCMD_REQ_DEV_INFO, &[])?;
        let mut buf = switch_input_buf(self.transport.as_ref(), SWITCH_IN_SUBCMD_REPLY);
        for _ in 0..12 {
            let n = self.transport.read_input(&mut buf, 40)?.min(buf.len());
            if let Some(info) = parse_switch_device_info(&buf[..n]) {
                return Ok(info);
            }
        }
        bail!("timed out waiting for Switch device info reply (0x02)")
    }

    /// Read factory stick deadzone and range ratio from Switch SPI `0x6086` (left) / `0x6098` (right).
    pub fn read_stick_factory_params(&self) -> (Option<SwitchStickFactoryParams>, Option<SwitchStickFactoryParams>) {
        let left = self
            .read_spi_flash(SWITCH_SPI_FACTORY_STICK_PARAMS_L, 18)
            .ok()
            .and_then(|b| SwitchStickFactoryParams::from_bytes(&b));
        let right = self
            .read_spi_flash(SWITCH_SPI_FACTORY_STICK_PARAMS_R, 18)
            .ok()
            .and_then(|b| SwitchStickFactoryParams::from_bytes(&b));
        (left, right)
    }

    /// Load read-only serial (`0x6000`) and physical shell colors (`0x6050`) from SPI flash.
    pub fn read_device_identity(&self) -> SwitchDeviceIdentity {
        let serial = self
            .read_spi_flash(SWITCH_SPI_SERIAL, 16)
            .ok()
            .and_then(|b| parse_switch_serial(&b));
        let colors = self
            .read_spi_flash(SWITCH_SPI_COLORS, 12)
            .ok()
            .and_then(|b| SwitchShellColors::from_bytes(&b));
        SwitchDeviceIdentity { serial, colors }
    }

    /// Run the 5-step USB `0x80` init handshake (for USB-connected Switch Pro / NSO controllers),
    /// draining each `[0x81, subcmd]` reply before advancing across the `0x03` 3 Mbit baud switch.
    pub fn usb_handshake(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut reply = switch_input_buf(self.transport.as_ref(), SWITCH_IN_USB_REPLY);
        for pkt in SWITCH_USB_HANDSHAKE_SEQ {
            self.transport.write_output(&pkt)?;
            // `0x80 0x04` (ForceUSB) starts streaming and does not emit an `0x81` ACK.
            if pkt[1] == 0x04 {
                continue;
            }
            for _ in 0..4 {
                match self.transport.read_input(&mut reply, 25) {
                    Ok(n) if n >= 2 && reply[0] == SWITCH_IN_USB_REPLY && reply[1] == pkt[1] => {
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        }
        Ok(())
    }

    pub fn set_input_mode_full(&self) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::HardwareConfig, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.write_subcommand_unlocked(SWITCH_SUBCMD_SET_INPUT_MODE, &[SWITCH_IN_STANDARD_FULL])
    }

    pub fn set_imu_enabled(&self, enabled: bool) -> Result<()> {
        let class = if enabled {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        crate::safety::gate_write(class, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.write_subcommand_unlocked(SWITCH_SUBCMD_ENABLE_IMU, &[u8::from(enabled)])
    }

    pub fn set_vibration_enabled(&self, enabled: bool) -> Result<()> {
        let class = if enabled {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        crate::safety::gate_write(class, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        self.write_subcommand_unlocked(SWITCH_SUBCMD_ENABLE_VIBRATION, &[u8::from(enabled)])
    }

    pub fn set_player_leds(&self, solid_mask: u8, flash_mask: u8) -> Result<()> {
        crate::safety::gate_write(crate::safety::WriteClass::Lighting, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let byte = (solid_mask & 0x0F) | ((flash_mask & 0x0F) << 4);
        self.write_subcommand_unlocked(SWITCH_SUBCMD_SET_PLAYER_LEDS, &[byte])
    }

    /// Set the Switch Pro / Joy-Con (R) Home ring LED brightness (`0` = off, `1..=15` = steady glow).
    pub fn set_home_led(&self, intensity_0_to_15: u8) -> Result<()> {
        let class = if intensity_0_to_15 == 0 {
            crate::safety::WriteClass::BlackoutOrRelease
        } else {
            crate::safety::WriteClass::Lighting
        };
        crate::safety::gate_write(class, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let args = build_switch_home_led_solid(intensity_0_to_15);
        self.write_subcommand_unlocked(SWITCH_SUBCMD_SET_HOME_LED, &args)
    }

    pub fn send_hd_rumble(&self, left_hz: f32, left_amp: f32, right_hz: f32, right_amp: f32) -> Result<()> {
        let active = (left_amp.is_finite() && left_amp > 0.0)
            || (right_amp.is_finite() && right_amp > 0.0);
        let class = if active {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        crate::safety::gate_write(class, Some(VID_NINTENDO))?;
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let l = encode_hd_rumble_side(left_hz, left_amp);
        let r = encode_hd_rumble_side(right_hz, right_amp);
        let rumble = [l[0], l[1], l[2], l[3], r[0], r[1], r[2], r[3]];
        let pkt = build_switch_rumble_only(self.next_counter(), rumble);
        write_switch_rumble(self.transport.as_ref(), &pkt)
    }
}

// Switch Pro Bluetooth rejects a short 0x10 report and accepts it padded to 49 bytes.
fn write_switch_rumble(transport: &dyn Transport, pkt: &[u8; 10]) -> Result<()> {
    let len = transport.output_report_len(SWITCH_OUT_RUMBLE).unwrap_or(pkt.len());
    anyhow::ensure!((pkt.len()..=SWITCH_USB_SUBCMD_LEN).contains(&len),
        "invalid Switch rumble report length {len}");
    let mut buf = [0u8; SWITCH_USB_SUBCMD_LEN];
    buf[..pkt.len()].copy_from_slice(pkt);
    transport.write_output(&buf[..len])
}

type SwitchRumbleWriter = Box<dyn Fn(&[u8; 10]) -> bool + Send + Sync>;

/// Bridges Nintendo Switch Pro / Joy-Con dual ALPS linear resonant actuators onto Neuron's
/// unified [`crate::haptics::WidebandSink`] and [`crate::haptics::Sink`] pipelines.
///
/// Deduplicates repeated neutral/identical rumble frames and enforces [`crate::safety::gate_write`]
/// (`BlackoutOrRelease` when stopped, `HardwareConfig` when active) before calling `writer`.
pub struct SwitchHdRumbleSink {
    device_id: String,
    pkt_counter: AtomicU8,
    last_rumble: std::sync::Mutex<Option<[u8; 8]>>,
    writer: SwitchRumbleWriter,
}

impl SwitchHdRumbleSink {
    /// Construct a sink backed by a thread-safe 10-byte `0x10` rumble-packet writer.
    pub fn from_writer(
        device_id: impl Into<String>,
        writer: impl Fn(&[u8; 10]) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            pkt_counter: AtomicU8::new(0),
            last_rumble: std::sync::Mutex::new(None),
            writer: Box::new(writer),
        }
    }

    /// Construct a live sink targeting a specific OS HID [`crate::transport::DevicePath`].
    pub fn for_device_path(
        device_id: impl Into<String>,
        path: crate::transport::DevicePath,
    ) -> Self {
        Self::from_writer(device_id, move |pkt| {
            let Ok(tx) = crate::transport::open_path(&path) else {
                return false;
            };
            let wire = tx.wire_lock();
            let _wire = wire.as_ref().map(|w| w.acquire());
            write_switch_rumble(tx.as_ref(), pkt).is_ok()
        })
    }

    fn emit_rumble(&self, left_hz: f32, left_amp: f32, right_hz: f32, right_amp: f32) -> bool {
        let active = (left_amp.is_finite() && left_amp > 0.0)
            || (right_amp.is_finite() && right_amp > 0.0);
        let class = if active {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        if crate::safety::gate_write(class, Some(VID_NINTENDO)).is_err() {
            return false;
        }
        let l = encode_hd_rumble_side(left_hz, left_amp);
        let r = encode_hd_rumble_side(right_hz, right_amp);
        let rumble = [l[0], l[1], l[2], l[3], r[0], r[1], r[2], r[3]];
        if let Ok(last) = self.last_rumble.lock() {
            if *last == Some(rumble) {
                return true;
            }
        }
        let counter = self.pkt_counter.fetch_add(1, Ordering::Relaxed) & 0x0F;
        let pkt = build_switch_rumble_only(counter, rumble);
        let ok = (self.writer)(&pkt);
        if let Ok(mut last) = self.last_rumble.lock() {
            *last = if ok { Some(rumble) } else { None };
        }
        ok
    }
}

impl crate::haptics::WidebandSink for SwitchHdRumbleSink {
    fn owns_wideband(&self, device: &str) -> bool {
        device.eq_ignore_ascii_case(&self.device_id)
    }

    fn set_wideband(&self, device: &str, sample: crate::haptics::WidebandHaptic) -> bool {
        if !device.eq_ignore_ascii_case(&self.device_id) {
            return false;
        }
        let amp = if sample.amplitude.is_finite() { sample.amplitude.max(0.0) } else { 0.0 };
        let tr = if sample.transient.is_finite() { sample.transient.max(0.0) } else { 0.0 };
        let eff_amp = (amp + 0.5 * tr).clamp(0.0, 1.0);
        let freq = if sample.frequency_hz.is_finite() && sample.frequency_hz > 0.0 {
            sample.frequency_hz
        } else {
            160.0
        };
        self.emit_rumble(freq, eff_amp, freq, eff_amp)
    }

    fn wideband_devices(&self) -> Vec<String> {
        vec![self.device_id.clone()]
    }
}

impl crate::haptics::Sink for SwitchHdRumbleSink {
    fn owns(&self, device: &str) -> bool {
        device.eq_ignore_ascii_case(&self.device_id)
    }

    fn set(&self, device: &str, rumble: crate::haptics::Rumble) -> bool {
        if !device.eq_ignore_ascii_case(&self.device_id) {
            return false;
        }
        // Map heavy low-band onto 85 Hz (left LRA) and light high-band onto 220 Hz (right LRA).
        let low = if rumble.low.is_finite() { rumble.low.clamp(0.0, 1.0) } else { 0.0 };
        let high = if rumble.high.is_finite() { rumble.high.clamp(0.0, 1.0) } else { 0.0 };
        self.emit_rumble(85.0, low, 220.0, high)
    }
}

impl CapabilityBackend for SwitchControllerBackend {
    fn describe(&self) -> HardwareDescriptor {
        let mut caps = vec!["hid-input", "nintendo-switch", "player-leds", "hd-rumble"];
        if matches!(
            self.model,
            NintendoModel::SwitchPro | NintendoModel::JoyConLeft | NintendoModel::JoyConRight
        ) {
            caps.push("imu-6dof");
        }
        HardwareDescriptor {
            dialect: "nintendo-switch",
            name: Some(self.model.name().to_string()),
            capabilities: caps,
            zones: Vec::new(),
        }
    }

    fn dialect(&self) -> &'static str {
        "nintendo-switch"
    }

    fn read_battery(&self) -> Option<BatteryInfo> {
        let wire = self.transport.wire_lock();
        let _wire = wire.as_ref().map(|w| w.acquire());
        let mut buf = switch_input_buf(self.transport.as_ref(), SWITCH_IN_STANDARD_FULL);
        for _ in 0..4 {
            let n = self.transport.read_input(&mut buf, 50).ok()?.min(buf.len());
            if let Some(rep) = parse_switch_standard_report(&buf[..n]) {
                return Some(BatteryInfo {
                    percent: rep.battery_percent,
                    charging: rep.charging,
                    voltage_mv: None,
                    source: "nintendo-switch-0x30",
                });
            }
        }
        None
    }
}

/// Dynamic Switch-family HD Rumble registry backend plugged into [`crate::haptics`].
/// Discovers connected Switch Pro / Joy-Con / NSO HID paths on demand without hardcoding any unit.
struct SwitchHapticsRegistry {
    sinks: std::sync::Mutex<std::collections::HashMap<String, Arc<SwitchHdRumbleSink>>>,
}

impl SwitchHapticsRegistry {
    fn new() -> Self {
        Self {
            sinks: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn connected_paths() -> Vec<(String, crate::transport::DevicePath)> {
        let Ok(devices) = crate::transport::enumerate() else {
            return Vec::new();
        };
        devices
            .into_iter()
            .filter(|d| is_known_switch_family(d.vid, d.pid) && d.output_len > 0)
            .map(|d| (d.path.as_os_str().to_string_lossy().into_owned(), d.path))
            .collect()
    }

    fn sink_for(&self, device: &str) -> Option<Arc<SwitchHdRumbleSink>> {
        let norm = device.to_ascii_lowercase();
        {
            let guard = self
                .sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&norm).cloned() {
                return Some(existing);
            }
        }
        let paths = Self::connected_paths();
        let mut guard = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|k, _| paths.iter().any(|(p, _)| p.eq_ignore_ascii_case(k)));
        if let Some(existing) = guard.get(&norm).cloned() {
            return Some(existing);
        }
        let (key, path) = paths
            .into_iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(device))?;
        let sink = Arc::new(SwitchHdRumbleSink::for_device_path(key, path));
        guard.insert(norm, Arc::clone(&sink));
        Some(sink)
    }

    fn evict(&self, device: &str) {
        let norm = device.to_ascii_lowercase();
        let mut guard = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&norm);
    }
}

type WiimoteRumbleWriter = Box<dyn Fn(bool) -> bool + Send + Sync>;

/// Bridges verified Wii U Pro Controller (`057E:0330`, `layout::is_active`) single-bit rumble
/// (`0x10`) onto Neuron's unified [`crate::haptics::Sink`] spine.
pub struct WiimoteHapticsSink {
    device_id: String,
    last_on: std::sync::Mutex<Option<bool>>,
    writer: WiimoteRumbleWriter,
}

impl WiimoteHapticsSink {
    /// Construct a sink backed by a thread-safe 1-bit `0x10` rumble writer.
    pub fn from_writer(
        device_id: impl Into<String>,
        writer: impl Fn(bool) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            device_id: device_id.into(),
            last_on: std::sync::Mutex::new(None),
            writer: Box::new(writer),
        }
    }

    /// Construct a live sink targeting a specific OS HID [`crate::transport::DevicePath`].
    pub fn for_device_path(
        device_id: impl Into<String>,
        path: crate::transport::DevicePath,
    ) -> Self {
        Self::from_writer(device_id, move |on| {
            let Ok(tx) = crate::transport::open_path(&path) else {
                return false;
            };
            let wire = tx.wire_lock();
            let _wire = wire.as_ref().map(|w| w.acquire());
            tx.write_output(&[WIIMOTE_OUT_RUMBLE, u8::from(on)]).is_ok()
        })
    }

    fn emit_rumble(&self, on: bool) -> bool {
        let class = if on {
            crate::safety::WriteClass::HardwareConfig
        } else {
            crate::safety::WriteClass::BlackoutOrRelease
        };
        if crate::safety::gate_write(class, Some(VID_NINTENDO)).is_err() {
            return false;
        }
        if let Ok(last) = self.last_on.lock() {
            if *last == Some(on) {
                return true;
            }
        }
        let ok = (self.writer)(on);
        if let Ok(mut last) = self.last_on.lock() {
            *last = if ok { Some(on) } else { None };
        }
        ok
    }
}

impl crate::haptics::Sink for WiimoteHapticsSink {
    fn owns(&self, device: &str) -> bool {
        device.eq_ignore_ascii_case(&self.device_id)
    }

    fn set(&self, device: &str, rumble: crate::haptics::Rumble) -> bool {
        if !device.eq_ignore_ascii_case(&self.device_id) {
            return false;
        }
        let on = (rumble.low.is_finite() && rumble.low >= 0.15)
            || (rumble.high.is_finite() && rumble.high >= 0.15)
            || (rumble.left_trigger.is_finite() && rumble.left_trigger >= 0.2)
            || (rumble.right_trigger.is_finite() && rumble.right_trigger >= 0.2);
        self.emit_rumble(on)
    }
}

struct WiimoteHapticsRegistry {
    sinks: std::sync::Mutex<std::collections::HashMap<String, Arc<WiimoteHapticsSink>>>,
}

impl WiimoteHapticsRegistry {
    fn new() -> Self {
        Self {
            sinks: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Only extension-verified Wii U Pro paths (`layout::is_active`) expose rumble here so
    /// unverified Wii Remote Plus units sharing `057E:0330` are never touched.
    fn connected_paths() -> Vec<(String, crate::transport::DevicePath)> {
        let Ok(devices) = crate::transport::enumerate() else {
            return Vec::new();
        };
        devices
            .into_iter()
            .filter_map(|d| {
                if d.vid != VID_NINTENDO || d.pid != PID_WIIMOTE_TR_OR_WIIU_PRO || d.output_len == 0 {
                    return None;
                }
                let key = d.path.as_os_str().to_string_lossy().into_owned();
                crate::layout::is_active(&key).then_some((key, d.path))
            })
            .collect()
    }

    fn sink_for(&self, device: &str) -> Option<Arc<WiimoteHapticsSink>> {
        let norm = device.to_ascii_lowercase();
        {
            let guard = self
                .sinks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&norm).cloned() {
                return Some(existing);
            }
        }
        let paths = Self::connected_paths();
        let mut guard = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|k, _| paths.iter().any(|(p, _)| p.eq_ignore_ascii_case(k)));
        if let Some(existing) = guard.get(&norm).cloned() {
            return Some(existing);
        }
        let (key, path) = paths
            .into_iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(device))?;
        let sink = Arc::new(WiimoteHapticsSink::for_device_path(key, path));
        guard.insert(norm, Arc::clone(&sink));
        Some(sink)
    }

    fn evict(&self, device: &str) {
        let norm = device.to_ascii_lowercase();
        let mut guard = self
            .sinks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&norm);
    }
}

impl crate::haptics::Sink for WiimoteHapticsRegistry {
    fn owns(&self, device: &str) -> bool {
        Self::connected_paths()
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(device))
    }

    fn set(&self, device: &str, rumble: crate::haptics::Rumble) -> bool {
        let Some(sink) = self.sink_for(device) else {
            return false;
        };
        let ok = sink.set(device, rumble);
        if !ok {
            self.evict(device);
        }
        ok
    }
}

struct SharedSwitchHaptics(Arc<SwitchHapticsRegistry>);

impl crate::haptics::WidebandSink for SharedSwitchHaptics {
    fn owns_wideband(&self, device: &str) -> bool {
        SwitchHapticsRegistry::connected_paths()
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(device))
    }

    fn set_wideband(&self, device: &str, sample: crate::haptics::WidebandHaptic) -> bool {
        let Some(sink) = self.0.sink_for(device) else {
            return false;
        };
        let ok = sink.set_wideband(device, sample);
        if !ok {
            self.0.evict(device);
        }
        ok
    }

    fn wideband_devices(&self) -> Vec<String> {
        SwitchHapticsRegistry::connected_paths()
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    }
}

impl crate::haptics::Sink for SharedSwitchHaptics {
    fn owns(&self, device: &str) -> bool {
        SwitchHapticsRegistry::connected_paths()
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(device))
    }

    fn set(&self, device: &str, rumble: crate::haptics::Rumble) -> bool {
        let Some(sink) = self.0.sink_for(device) else {
            return false;
        };
        let ok = sink.set(device, rumble);
        if !ok {
            self.0.evict(device);
        }
        ok
    }
}

/// Register the dynamic Nintendo haptic backends (Switch HD Rumble on both
/// [`crate::haptics::Sink`] and [`crate::haptics::WidebandSink`], plus verified Wii U Pro
/// single-bit rumble on [`crate::haptics::Sink`]; idempotent).
pub fn register_switch_haptics() {
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    REGISTERED.get_or_init(|| {
        let reg = Arc::new(SwitchHapticsRegistry::new());
        crate::haptics::register(Box::new(SharedSwitchHaptics(Arc::clone(&reg))));
        crate::haptics::register_wideband(Box::new(SharedSwitchHaptics(reg)));
        crate::haptics::register(Box::new(WiimoteHapticsRegistry::new()));
    });
}

static RECONCILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static RECONCILE_PENDING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WiiUProSessionOutcome {
    Streaming,
    NeedsRetry,
    OtherExtension,
}

/// Probe a `057E:0330` endpoint, activate the Wii U Pro layout only on `0x04A400FA` match,
/// set Player 1 LED solid (`0x11`) so the flashing indicator stops, and verify continuous `0x34`
/// reporting (`0x12`) with one bounded retry.
fn configure_wiiu_pro_session(w: &WiimoteBackend, key: &str) -> WiiUProSessionOutcome {
    match w.probe_extension(true) {
        Ok(WiimoteExtension::WiiUProController) => {
            crate::layout::activate(key);
            // Stop the default 4-LED reconnect blink once the controller is claimed.
            let _ = w.set_player_leds(0x01);
            let mut buf = [0u8; 32];
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                if w.set_data_reporting_mode(true, WIIMOTE_IN_CORE_EXT19).is_ok() {
                    for _ in 0..4 {
                        if w.transport
                            .read_input(&mut buf, 60)
                            .is_ok_and(|n| n >= 14 && buf[0] == WIIMOTE_IN_CORE_EXT19)
                        {
                            return WiiUProSessionOutcome::Streaming;
                        }
                    }
                }
            }
            WiiUProSessionOutcome::NeedsRetry
        }
        Ok(_) => {
            crate::layout::deactivate(key);
            WiiUProSessionOutcome::OtherExtension
        }
        Err(_) => WiiUProSessionOutcome::NeedsRetry,
    }
}

/// Reconcile connected Nintendo controllers (serialized across startup and hotplug arrivals):
/// - Switch-family controllers: wake a silent USB unit automatically (under `safety::gate_write`),
///   then load read-only SPI stick/IMU calibration into [`crate::layout`].
/// - Shared-PID `057E:0330` units: verify `0x04A400FA` before activating the Wii U Pro `0x34`
///   layout (leaving Wii Remote Plus `0x30`/`0x31` reports untouched), set Player 1 LED solid
///   (`0x11`), and verify continuous `0x34` reporting (`0x12`) with a bounded settle retry.
pub fn reconcile_connected_controllers() {
    let Ok(_guard) = RECONCILE_LOCK.lock() else {
        return;
    };
    let Ok(devices) = crate::transport::enumerate() else {
        return;
    };
    for d in devices {
        if d.vid != VID_NINTENDO || d.output_len == 0 {
            continue;
        }
        let key = d.path.as_os_str().to_string_lossy().into_owned();
        if is_known_switch_family(d.vid, d.pid) {
            if crate::layout::calibration_for(&key).is_some() {
                continue;
            }
            let prod = (!d.product.trim().is_empty()).then_some(d.product.trim());
            let Some(model) = NintendoModel::detect(d.vid, d.pid, prod) else {
                continue;
            };
            let Ok(tx) = crate::transport::open_path(&d.path) else {
                continue;
            };
            let tx: Arc<dyn Transport> = tx.into();
            let is_bt = crate::transport::is_bluetooth_path(&d.path);
            let mut buf = switch_input_buf(tx.as_ref(), SWITCH_IN_STANDARD_FULL);
            let mut streaming = tx
                .read_input(&mut buf, 120)
                .is_ok_and(|n| n > 0 && buf[0] == SWITCH_IN_STANDARD_FULL);
            if !streaming && !is_bt {
                if let Some(layout) = crate::layout::find(d.vid, d.pid) {
                    if !layout.init.is_empty()
                        && crate::layout::run_init(tx.as_ref(), layout, usize::from(d.output_len)).is_ok()
                    {
                        streaming = true;
                    }
                }
            }
            if !streaming && !is_bt {
                continue;
            }
            let backend = SwitchControllerBackend::new(tx, model);
            let cal = backend.read_calibration().to_pad_calibration();
            if !cal.axes.is_empty() || cal.imu.is_some() {
                crate::layout::register_calibration(&key, cal);
            }
        } else if d.pid == PID_WIIMOTE_TR_OR_WIIU_PRO {
            let Ok(tx) = crate::transport::open_path(&d.path) else {
                continue;
            };
            let tx: Arc<dyn Transport> = tx.into();
            let mut buf = [0u8; 32];
            let streaming_ext19 = tx
                .read_input(&mut buf, 120)
                .is_ok_and(|n| n >= 14 && buf[0] == WIIMOTE_IN_CORE_EXT19);
            if streaming_ext19 && crate::layout::is_active(&key) {
                continue;
            }
            let w = WiimoteBackend::new(tx, NintendoModel::WiimoteTr);
            if configure_wiiu_pro_session(&w, &key) == WiiUProSessionOutcome::NeedsRetry {
                // Bluetooth HID pipes can take an extra beat after GIDC_ARRIVAL.
                std::thread::sleep(std::time::Duration::from_millis(250));
                if let Ok(retry_tx) = crate::transport::open_path(&d.path) {
                    let retry_w = WiimoteBackend::new(retry_tx.into(), NintendoModel::WiimoteTr);
                    let _ = configure_wiiu_pro_session(&retry_w, &key);
                }
            }
        }
    }
}

/// Schedule a coalesced background pass of [`reconcile_connected_controllers`] after a brief
/// settle window (safe to call from the `WM_INPUT` loop on `GIDC_ARRIVAL`).
pub fn schedule_reconcile() {
    if RECONCILE_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::worker::spawn_detached("neuron-nintendo-reconcile", || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        RECONCILE_PENDING.store(false, Ordering::Release);
        reconcile_connected_controllers();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SWITCH_BT_INPUT_REPORT_LEN: usize = 362;

    #[test]
    fn wiimote_pin_reverses_host_or_device_mac_and_blocks_wiiu_guest_mode() {
        let host = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let dev = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        assert_eq!(
            wiimote_binary_pin(NintendoModel::WiimoteTr, WiimotePairMode::BondSync, host, dev).unwrap(),
            [0x66, 0x55, 0x44, 0x33, 0x22, 0x11]
        );
        assert_eq!(
            wiimote_binary_pin(NintendoModel::WiimoteGen1, WiimotePairMode::GuestOneTwo, host, dev).unwrap(),
            [0xFF, 0xEE, 0xDD, 0xCC, 0xBB, 0xAA]
        );
        assert!(
            wiimote_binary_pin(NintendoModel::WiiUPro, WiimotePairMode::GuestOneTwo, host, dev).is_err()
        );
    }

    #[test]
    fn wiiu_pro_and_balance_board_decoders_match_wire_layout() {
        let mut ext = [0xFFu8; 11];
        ext[0..2].copy_from_slice(&2048u16.to_le_bytes());
        ext[2..4].copy_from_slice(&2050u16.to_le_bytes());
        ext[4..6].copy_from_slice(&2040u16.to_le_bytes());
        ext[6..8].copy_from_slice(&2060u16.to_le_bytes());
        ext[8] = !0x24; // L + Plus pressed
        ext[9] = !0x10; // A pressed
        ext[10] = 0b1011_0001; // 3 bars, wired=true, charging=true, L3=pressed, R3=released
        let pro = parse_wiiu_pro_ext(&ext).unwrap();
        assert_eq!((pro.lx, pro.rx, pro.ly, pro.ry), (2048, 2050, 2040, 2060));
        assert!(pro.l && pro.plus && pro.a && pro.wired && pro.charging && pro.l_stick && !pro.r_stick);
        assert_eq!(pro.battery_bars, 3);

        let cal = BalanceBoardCalibration {
            kg_0: [1000, 1000, 1000, 1000],
            kg_17: [2700, 2700, 2700, 2700],
            kg_34: [4400, 4400, 4400, 4400],
            ref_temp: Some(25),
        };
        let kg = cal.total_kg([2700, 2700, 2700, 2700], Some(25));
        assert!((kg - 67.932).abs() < 0.05, "expected ~67.932 kg, got {kg}");
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn switch_0x30_and_hd_rumble_encode_and_decode_cleanly() {
        assert_eq!(encode_hd_rumble_side(320.0, 0.0), [0x00, 0x01, 0x40, 0x40]);
        let active = encode_hd_rumble_side(320.0, 0.5);
        assert_ne!(active, [0x00, 0x01, 0x40, 0x40]);

        let mut rep = [0u8; 49];
        rep[0] = SWITCH_IN_STANDARD_FULL;
        rep[1] = 0x42;
        rep[2] = 0x91; // full (8) + charging (1) | usb_powered (1)
        rep[3] = 0x08; // A
        rep[6] = 0x00;
        rep[7] = 0x08; // lx = 0x800 (2048), ly low nibble = 0
        rep[8] = 0x80; // ly = 0x800 (2048)
        rep[13..15].copy_from_slice(&4096i16.to_le_bytes()); // ~1.0 G
        let parsed = parse_switch_standard_report(&rep).unwrap();
        assert_eq!(parsed.battery_percent, 100);
        assert!(parsed.charging && parsed.usb_powered);
        assert_eq!(parsed.left_stick, (2048, 2048));
        assert!((parsed.imu_samples[0].accel_g()[0] - 1.0).abs() < 0.01);
    }

    #[test]
    fn wiimote_rumble_does_not_desync_on_io_error_and_balance_crc_verifies() {
        struct FailTransport;
        impl Transport for FailTransport {
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { bail!("io fail") }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { bail!("io fail") }
            fn write_output(&self, _buf: &[u8]) -> Result<()> { bail!("io fail") }
            fn read_input(&self, _buf: &mut [u8], _timeout_ms: u32) -> Result<usize> { bail!("io fail") }
        }
        let w = WiimoteBackend::new(Arc::new(FailTransport), NintendoModel::WiimoteTr);
        assert!(w.set_rumble(true).is_err());
        assert!(!w.rumble_active.load(Ordering::Relaxed));

        let mut cal28 = [0u8; 28];
        for i in 0..4 {
            cal28[i * 2..i * 2 + 2].copy_from_slice(&1000u16.to_be_bytes());
            cal28[8 + i * 2..10 + i * 2].copy_from_slice(&2700u16.to_be_bytes());
            cal28[16 + i * 2..18 + i * 2].copy_from_slice(&4400u16.to_be_bytes());
        }
        let crc = crc32_ieee(&cal28[..24]);
        cal28[24..28].copy_from_slice(&crc.to_be_bytes());
        let parsed = BalanceBoardCalibration::from_bytes_verified(&cal28, None).unwrap();
        assert_eq!(parsed.corner_kg(99, 2000), 0.0);
        cal28[27] ^= 0x01;
        assert!(BalanceBoardCalibration::from_bytes_verified(&cal28, None).is_none());
    }

    #[test]
    fn balance_board_rejects_non_monotonic_calibration() {
        let mut bad = [0u8; 24];
        // kg_0 = 2000, kg_17 = 1000 (non-monotonic!)
        bad[0..2].copy_from_slice(&2000u16.to_be_bytes());
        bad[8..10].copy_from_slice(&1000u16.to_be_bytes());
        bad[16..18].copy_from_slice(&3000u16.to_be_bytes());
        assert!(BalanceBoardCalibration::from_bytes(&bad, None).is_none());
    }

    #[test]
    fn switch_usb_handshake_sends_post_baud_handshake_and_hd_rumble_honors_write_gate() {
        use std::sync::Mutex;
        struct RecordingTransport {
            writes: Mutex<Vec<Vec<u8>>>,
        }
        impl Transport for RecordingTransport {
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                self.writes.lock().unwrap().push(buf.to_vec());
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let last = self.writes.lock().unwrap().last().cloned();
                if let Some(w) = last {
                    if w.len() >= 2 && w[0] == SWITCH_OUT_USB_CMD && buf.len() >= 2 {
                        buf[0] = SWITCH_IN_USB_REPLY;
                        buf[1] = w[1];
                        return Ok(2);
                    }
                }
                bail!("no reply")
            }
        }
        let rec = Arc::new(RecordingTransport {
            writes: Mutex::new(Vec::new()),
        });
        let sw = SwitchControllerBackend::new(rec.clone(), NintendoModel::SwitchPro);
        sw.usb_handshake().unwrap();
        let sent: Vec<Vec<u8>> = rec.writes.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![
                vec![0x80, 0x01],
                vec![0x80, 0x02],
                vec![0x80, 0x03],
                vec![0x80, 0x02],
                vec![0x80, 0x04],
            ]
        );
        // Zero-amplitude HD rumble is classified as BlackoutOrRelease and succeeds cleanly.
        sw.send_hd_rumble(320.0, 0.0, 160.0, 0.0).unwrap();
        let last = rec.writes.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last[0], SWITCH_OUT_RUMBLE);
        assert_eq!(&last[2..10], &SWITCH_NEUTRAL_RUMBLE);
    }

    fn pack_6x12(v: [u16; 6]) -> [u8; 9] {
        [
            (v[0] & 0xFF) as u8,
            (((v[0] >> 8) & 0x0F) | ((v[1] & 0x0F) << 4)) as u8,
            ((v[1] >> 4) & 0xFF) as u8,
            (v[2] & 0xFF) as u8,
            (((v[2] >> 8) & 0x0F) | ((v[3] & 0x0F) << 4)) as u8,
            ((v[3] >> 4) & 0xFF) as u8,
            (v[4] & 0xFF) as u8,
            (((v[4] >> 8) & 0x0F) | ((v[5] & 0x0F) << 4)) as u8,
            ((v[5] >> 4) & 0xFF) as u8,
        ]
    }

    #[test]
    fn switch_spi_stick_and_imu_calibration_parse_normalize_and_reject_erased_flash() {
        // Left stick order: [x_max, y_max, x_center, y_center, x_min, y_min].
        let left_raw = pack_6x12([1700, 1650, 2094, 2039, 1750, 1600]);
        let left = SwitchStickCalibration::from_left_bytes(&left_raw).unwrap();
        assert_eq!((left.x_center, left.y_center), (2094, 2039));
        let (nx, ny) = left.normalize(2094, 2039);
        assert!(nx.abs() < 1e-6 && ny.abs() < 1e-6);
        let (nx_hi, ny_lo) = left.normalize(2094 + 850, 2039 - 800);
        assert!((nx_hi - 0.5).abs() < 0.01 && (ny_lo + 0.5).abs() < 0.01);

        // Right stick order: [x_center, y_center, x_min, y_min, x_max, y_max].
        let right_raw = pack_6x12([1977, 1983, 1620, 1640, 1710, 1690]);
        let right = SwitchStickCalibration::from_right_bytes(&right_raw).unwrap();
        assert_eq!((right.x_center, right.y_center), (1977, 1983));
        assert_eq!((right.x_min_below, right.x_max_above), (1620, 1710));
        assert!(SwitchStickCalibration::from_left_bytes(&[0xFF; 9]).is_none());
        assert!(SwitchStickCalibration::from_user_left_bytes(&[0xFF; 11]).is_none());

        let mut imu_bytes = [0u8; 24];
        let vals: [i16; 12] = [0, 0, 0, 16384, 16384, 16384, 50, -30, 10, 13421, 13341, 13381];
        for (i, v) in vals.into_iter().enumerate() {
            imu_bytes[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        }
        let imu = SwitchImuCalibration::from_bytes(&imu_bytes).unwrap();
        let raw = SwitchImuRaw {
            accel_x: 4096,
            accel_y: 0,
            accel_z: -4096,
            gyro_x: 50,
            gyro_y: -30,
            gyro_z: 13381,
        };
        let g = imu.accel_g(raw);
        assert!((g[0] - 1.0).abs() < 0.001 && (g[2] + 1.0).abs() < 0.001);
        let dps = imu.gyro_dps(raw);
        assert!(dps[0].abs() < 0.001 && dps[1].abs() < 0.001 && (dps[2] - 936.0).abs() < 0.01);
        assert!(SwitchImuCalibration::from_bytes(&[0xFF; 24]).is_none());
    }

    #[test]
    fn switch_backend_reads_spi_calibration_and_respects_bluetooth_49_byte_subcommand_limit() {
        use std::sync::Mutex;
        struct BtSwitchTransport {
            pending_reply: Mutex<Option<Vec<u8>>>,
            max_write_seen: Mutex<usize>,
            fct_sticks: [u8; 18],
            user_imu: [u8; 26],
        }
        impl Transport for BtSwitchTransport {
            fn output_report_len(&self, report_id: u8) -> Option<usize> {
                (report_id == SWITCH_OUT_SUBCMD).then_some(SWITCH_BT_SUBCMD_LEN)
            }
            fn input_report_len(&self, _report_id: u8) -> Option<usize> {
                Some(SWITCH_BT_INPUT_REPORT_LEN)
            }
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                if buf.len() > SWITCH_BT_SUBCMD_LEN {
                    bail!("oversized BT write: {} > {SWITCH_BT_SUBCMD_LEN}", buf.len());
                }
                let mut m = self.max_write_seen.lock().unwrap();
                *m = (*m).max(buf.len());
                if buf.len() >= 16 && buf[0] == SWITCH_OUT_SUBCMD && buf[10] == SWITCH_SUBCMD_SPI_READ {
                    let addr = u32::from_le_bytes([buf[11], buf[12], buf[13], buf[14]]);
                    let len = buf[15];
                    let mut rep = vec![0u8; 20 + usize::from(len)];
                    rep[0] = SWITCH_IN_SUBCMD_REPLY;
                    rep[13] = 0x90;
                    rep[14] = SWITCH_SUBCMD_SPI_READ;
                    rep[15..19].copy_from_slice(&addr.to_le_bytes());
                    rep[19] = len;
                    match addr {
                        SWITCH_SPI_USER_LEFT_STICK_CAL => {
                            rep[20..].fill(0xFF); // Uncalibrated user sticks -> fall back to factory.
                        }
                        SWITCH_SPI_FACTORY_LEFT_STICK_CAL => {
                            rep[20..20 + 18].copy_from_slice(&self.fct_sticks);
                        }
                        SWITCH_SPI_USER_IMU_CAL => {
                            rep[20..20 + 26].copy_from_slice(&self.user_imu);
                        }
                        _ => rep[20..].fill(0xFF),
                    }
                    *self.pending_reply.lock().unwrap() = Some(rep);
                }
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                // Windows fails a HID read whose buffer is smaller than the declared report.
                if buf.len() < SWITCH_BT_INPUT_REPORT_LEN {
                    bail!("ERROR_INVALID_PARAMETER: buffer {} < declared {SWITCH_BT_INPUT_REPORT_LEN}", buf.len());
                }
                if let Some(rep) = self.pending_reply.lock().unwrap().take() {
                    let n = rep.len().min(buf.len());
                    buf[..n].copy_from_slice(&rep[..n]);
                    return Ok(n);
                }
                bail!("no reply")
            }
        }

        let mut fct_sticks = [0u8; 18];
        fct_sticks[..9].copy_from_slice(&pack_6x12([1700, 1650, 2094, 2039, 1750, 1600]));
        fct_sticks[9..18].copy_from_slice(&pack_6x12([1977, 1983, 1620, 1640, 1710, 1690]));
        let mut user_imu = [0u8; 26];
        user_imu[..2].copy_from_slice(&SWITCH_SPI_USER_MAGIC);
        let vals: [i16; 12] = [0, 0, 0, 16384, 16384, 16384, 10, 20, 30, 13381, 13391, 13401];
        for (i, v) in vals.into_iter().enumerate() {
            user_imu[2 + i * 2..4 + i * 2].copy_from_slice(&v.to_le_bytes());
        }

        let tx = Arc::new(BtSwitchTransport {
            pending_reply: Mutex::new(None),
            max_write_seen: Mutex::new(0),
            fct_sticks,
            user_imu,
        });
        let sw = SwitchControllerBackend::new(tx.clone(), NintendoModel::SwitchPro);
        let cal = sw.read_calibration();
        assert_eq!(cal.left_stick.unwrap().x_center, 2094);
        assert_eq!(cal.right_stick.unwrap().x_center, 1977);
        assert_eq!(cal.imu.unwrap().gyro_origin, [10, 20, 30]);
        assert_eq!(*tx.max_write_seen.lock().unwrap(), SWITCH_BT_SUBCMD_LEN);
    }

    #[test]
    fn switch_bt_hid_rumble_and_reads_match_declared_collection_lengths() {
        use std::sync::Mutex;
        struct BtLengthTransport {
            writes: Mutex<Vec<Vec<u8>>>,
            reply: Mutex<Option<Vec<u8>>>,
        }
        impl Transport for BtLengthTransport {
            fn input_report_max_len(&self) -> usize {
                SWITCH_BT_INPUT_REPORT_LEN
            }
            fn input_report_len(&self, _report_id: u8) -> Option<usize> {
                Some(SWITCH_BT_INPUT_REPORT_LEN)
            }
            fn output_report_len(&self, report_id: u8) -> Option<usize> {
                (report_id == SWITCH_OUT_SUBCMD || report_id == SWITCH_OUT_RUMBLE)
                    .then_some(SWITCH_BT_SUBCMD_LEN)
            }
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                if buf.len() > SWITCH_BT_SUBCMD_LEN {
                    bail!("oversized BT write: {}", buf.len());
                }
                if buf.first() == Some(&SWITCH_OUT_RUMBLE) && buf.len() < SWITCH_BT_SUBCMD_LEN {
                    bail!("ERROR_INVALID_PARAMETER: 0x10 packet {} < 49", buf.len());
                }
                self.writes.lock().unwrap().push(buf.to_vec());
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                if buf.len() < SWITCH_BT_INPUT_REPORT_LEN {
                    bail!("ERROR_INVALID_PARAMETER: buffer {} < declared", buf.len());
                }
                if let Some(rep) = self.reply.lock().unwrap().take() {
                    let n = rep.len().min(buf.len());
                    buf[..n].copy_from_slice(&rep[..n]);
                    return Ok(n);
                }
                bail!("no reply")
            }
        }

        let tx = Arc::new(BtLengthTransport {
            writes: Mutex::new(Vec::new()),
            reply: Mutex::new(None),
        });
        let backend = SwitchControllerBackend::new(tx.clone(), NintendoModel::SwitchPro);

        backend.send_hd_rumble(160.0, 0.5, 160.0, 0.5).unwrap();
        {
            let writes = tx.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0][0], SWITCH_OUT_RUMBLE);
            assert_eq!(writes[0].len(), SWITCH_BT_SUBCMD_LEN);
        }

        // A Bluetooth `0x21` device-info reply must be read into a declared-size buffer.
        let mut info_rep = vec![0u8; SWITCH_BT_INPUT_REPORT_LEN];
        info_rep[0] = SWITCH_IN_SUBCMD_REPLY;
        info_rep[13] = 0x82;
        info_rep[14] = SWITCH_SUBCMD_REQ_DEV_INFO;
        info_rep[19..25].copy_from_slice(&[0x98, 0xB6, 0xE9, 0x11, 0x22, 0x33]);
        *tx.reply.lock().unwrap() = Some(info_rep);
        let info = backend.read_device_info().unwrap();
        assert_eq!(info.bt_mac, [0x98, 0xB6, 0xE9, 0x11, 0x22, 0x33]);
    }

    #[test]
    fn switch_shell_colors_serial_home_led_spi_range_and_hd_rumble_sink_work() {
        use crate::haptics::{Rumble, Sink, WidebandHaptic, WidebandSink};
        use std::sync::Mutex;

        // Pro Controller colors with grips + Joy-Con colors with 0xFF absent grips.
        let pro_c = SwitchShellColors::from_bytes(&[
            0x2D, 0x2D, 0x2D, 0xE6, 0xE6, 0xE6, 0x1E, 0x1E, 0x1E, 0x1E, 0x1E, 0x1E,
        ])
        .unwrap();
        assert_eq!(pro_c.body, [0x2D, 0x2D, 0x2D]);
        assert_eq!(pro_c.left_grip, Some([0x1E, 0x1E, 0x1E]));

        let jc_c = SwitchShellColors::from_bytes(&[
            0x0A, 0xB9, 0xE6, 0x00, 0x1E, 0x1E, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        ])
        .unwrap();
        assert_eq!(jc_c.left_grip, None);
        assert_eq!(jc_c.right_grip, None);
        assert!(SwitchShellColors::from_bytes(&[0xFF; 12]).is_none());

        assert_eq!(
            parse_switch_serial(b"XAW100123456\0\xFF\xFF\xFF").as_deref(),
            Some("XAW100123456")
        );
        assert!(parse_switch_serial(&[0xFF; 16]).is_none());

        assert_eq!(build_switch_home_led_solid(0), [0x00, 0x00, 0x00, 0x00]);
        assert_eq!(build_switch_home_led_solid(15), [0x01, 0xF0, 0xF0, 0x00]);

        struct SinkTransport {
            writes: Mutex<Vec<Vec<u8>>>,
            reply: Mutex<Option<Vec<u8>>>,
        }
        impl Transport for SinkTransport {
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                self.writes.lock().unwrap().push(buf.to_vec());
                if buf.len() >= 16 && buf[0] == SWITCH_OUT_SUBCMD && buf[10] == SWITCH_SUBCMD_SPI_READ {
                    let addr = u32::from_le_bytes([buf[11], buf[12], buf[13], buf[14]]);
                    let len = buf[15];
                    let mut rep = vec![0u8; 20 + usize::from(len)];
                    rep[0] = SWITCH_IN_SUBCMD_REPLY;
                    rep[13] = 0x90;
                    rep[14] = SWITCH_SUBCMD_SPI_READ;
                    rep[15..19].copy_from_slice(&addr.to_le_bytes());
                    rep[19] = len;
                    for i in 0..usize::from(len) {
                        rep[20 + i] = ((addr as usize + i) & 0xFF) as u8;
                    }
                    *self.reply.lock().unwrap() = Some(rep);
                }
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                if let Some(r) = self.reply.lock().unwrap().take() {
                    let n = r.len().min(buf.len());
                    buf[..n].copy_from_slice(&r[..n]);
                    return Ok(n);
                }
                bail!("no reply")
            }
        }

        let tx = Arc::new(SinkTransport {
            writes: Mutex::new(Vec::new()),
            reply: Mutex::new(None),
        });
        let backend = SwitchControllerBackend::new(tx.clone(), NintendoModel::SwitchPro);
        // Chunked read-only SPI range spans two 29-byte reads (40 bytes total) + enforces 512 KiB bound.
        let chunked = backend.read_spi_range(0x6000, 40).unwrap();
        assert_eq!(chunked.len(), 40);
        assert_eq!(chunked[0], 0x00);
        assert_eq!(chunked[39], 39);
        assert!(backend.read_spi_range(SWITCH_SPI_FLASH_SIZE as u32, 1).is_err());

        backend.set_home_led(8).unwrap();
        let sink_log: Arc<Mutex<Vec<[u8; 10]>>> = Arc::new(Mutex::new(Vec::new()));
        let log_c = Arc::clone(&sink_log);
        let sink = SwitchHdRumbleSink::from_writer("switch-pro-0", move |pkt| {
            log_c.lock().unwrap().push(*pkt);
            true
        });
        assert!(sink.owns_wideband("switch-pro-0"));
        assert!(!sink.owns_wideband("other"));
        assert!(sink.set_wideband(
            "switch-pro-0",
            WidebandHaptic { amplitude: 0.4, frequency_hz: 180.0, transient: 0.2 }
        ));
        assert!(sink.set("switch-pro-0", Rumble { low: 0.5, high: 0.25, ..Rumble::OFF }));
        // Silence sends one neutral packet and deduplicates repeated stops cleanly.
        assert!(sink.set_wideband("switch-pro-0", WidebandHaptic::OFF));
        let count_after_stop = sink_log.lock().unwrap().len();
        assert_eq!(count_after_stop, 3);
        assert!(sink.set_wideband("switch-pro-0", WidebandHaptic::OFF));
        assert_eq!(sink_log.lock().unwrap().len(), count_after_stop);
        // Identical active frames also deduplicate cleanly (prevents spamming USB/BT).
        let active_sample = WidebandHaptic { amplitude: 0.4, frequency_hz: 180.0, transient: 0.2 };
        assert!(sink.set_wideband("switch-pro-0", active_sample));
        assert!(sink.set_wideband("switch-pro-0", active_sample));
        assert_eq!(sink_log.lock().unwrap().len(), count_after_stop + 1);
        let pkts = sink_log.lock().unwrap();
        assert_eq!(pkts[0][0], SWITCH_OUT_RUMBLE);
        assert_eq!(&pkts[2][2..10], &SWITCH_NEUTRAL_RUMBLE);
    }

    #[test]
    fn wiimote_haptics_sink_deduplicates_thresholds_and_resets_on_io_error() {
        use crate::haptics::{Rumble, Sink};
        use std::sync::{atomic::AtomicBool, Mutex};

        let fail = Arc::new(AtomicBool::new(false));
        let fail_c = Arc::clone(&fail);
        let writes: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let writes_c = Arc::clone(&writes);
        let sink = WiimoteHapticsSink::from_writer("wiiu-pro-0", move |on| {
            if fail_c.load(Ordering::Relaxed) {
                return false;
            }
            writes_c.lock().unwrap().push(on);
            true
        });

        assert!(sink.owns("WIIU-PRO-0"));
        assert!(!sink.owns("other"));
        // Gentle sub-threshold knob ridge stays silent on a 1-bit motor.
        assert!(sink.set("wiiu-pro-0", Rumble { low: 0.08, high: 0.08, ..Rumble::OFF }));
        assert!(sink.set("wiiu-pro-0", Rumble::OFF));
        assert_eq!(*writes.lock().unwrap(), vec![false]);
        // Active threshold turns motor on once; repeated active deduplicates.
        assert!(sink.set("wiiu-pro-0", Rumble { low: 0.5, ..Rumble::OFF }));
        assert!(sink.set("wiiu-pro-0", Rumble { high: 0.8, ..Rumble::OFF }));
        assert_eq!(*writes.lock().unwrap(), vec![false, true]);
        // Failed stop must clear cache so the next stop retries.
        fail.store(true, Ordering::Relaxed);
        assert!(!sink.set("wiiu-pro-0", Rumble::OFF));
        fail.store(false, Ordering::Relaxed);
        assert!(sink.set("wiiu-pro-0", Rumble::OFF));
        assert_eq!(*writes.lock().unwrap(), vec![false, true, false]);
    }

    #[test]
    fn wiimote_legacy_name_and_wchar_pin_mapping() {
        assert!(is_nintendo_legacy_bt_name("Nintendo RVL-CNT-01-UC"));
        assert!(is_nintendo_legacy_bt_name("RVL-CNT-01-UC"));
        assert!(is_nintendo_legacy_bt_name("Nintendo RVL-CNT-01-TR"));
        assert!(is_nintendo_legacy_bt_name("RVL-WBC-01"));
        assert!(!is_nintendo_legacy_bt_name("Pro Controller"));

        let pin = wiimote_binary_pin(
            NintendoModel::WiiUPro,
            WiimotePairMode::BondSync,
            [0xF4, 0x7B, 0x09, 0x39, 0x1E, 0xFC],
            [0x40, 0xD2, 0x8A, 0xE9, 0xA1, 0x29],
        )
        .unwrap();
        assert_eq!(pin, [0xFC, 0x1E, 0x39, 0x09, 0x7B, 0xF4]);
        assert_eq!(
            wiimote_legacy_wchar_pin(pin),
            [0x00FC, 0x001E, 0x0039, 0x0009, 0x007B, 0x00F4]
        );
    }

    #[test]
    fn switch_device_info_factory_params_pad_cal_and_wiimote_register_probe_work() {
        use std::sync::Mutex;

        let mut info_rep = [0u8; 49];
        info_rep[0] = SWITCH_IN_SUBCMD_REPLY;
        info_rep[13] = 0x82;
        info_rep[14] = SWITCH_SUBCMD_REQ_DEV_INFO;
        info_rep[15] = 3;
        info_rep[16] = 48;
        info_rep[17] = 3;
        info_rep[19..25].copy_from_slice(&[0x98, 0xB6, 0xE9, 0x11, 0x22, 0x33]);
        info_rep[26] = 2;
        let info = parse_switch_device_info(&info_rep).unwrap();
        assert_eq!((info.fw_major, info.fw_minor, info.controller_type), (3, 48, 3));
        assert_eq!(info.bt_mac, [0x98, 0xB6, 0xE9, 0x11, 0x22, 0x33]);
        assert_eq!(info.use_spi_colors, 2);

        // Factory deadzone = 0x0A8 (168), range_ratio = 0xF32 (3890).
        let params = SwitchStickFactoryParams::from_bytes(&[0, 0, 0, 0xA8, 0x20, 0xF3]).unwrap();
        assert_eq!(params.deadzone, 0x0A8);
        assert_eq!(params.range_ratio, 0xF32);

        let cal = SwitchCalibration {
            left_stick: Some(SwitchStickCalibration {
                x_center: 2058,
                x_max_above: 1563,
                x_min_below: 1556,
                y_center: 2116,
                y_max_above: 1639,
                y_min_below: 1553,
            }),
            right_stick: None,
            imu: Some(SwitchImuCalibration {
                accel_origin: [0, 0, 0],
                accel_sens: [16384, 16384, 16384],
                gyro_origin: [-8, 13, 9],
                gyro_sens: [15335, 15335, 15335],
            }),
        };
        let pad_cal = cal.to_pad_calibration();
        assert_eq!(pad_cal.axes["left_x"].center, 2058.0);
        assert!(pad_cal.imu.is_some());

        // Wiimote 0x21 read reply for 0x04A400FA -> Wii U Pro extension ID.
        struct WiiMockTransport {
            reply: Mutex<Option<Vec<u8>>>,
        }
        impl Transport for WiiMockTransport {
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                if buf.len() >= 7 && buf[0] == WIIMOTE_OUT_READ_MEM {
                    let mut rep = vec![0u8; 22];
                    rep[0] = WIIMOTE_IN_READ_DATA;
                    rep[3] = 5 << 4; // 6 bytes, err=0
                    rep[4] = buf[3];
                    rep[5] = buf[4];
                    rep[6..12].copy_from_slice(&[0x00, 0x00, 0xA4, 0x20, 0x01, 0x20]);
                    *self.reply.lock().unwrap() = Some(rep);
                }
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                if let Some(r) = self.reply.lock().unwrap().take() {
                    let n = r.len().min(buf.len());
                    buf[..n].copy_from_slice(&r[..n]);
                    return Ok(n);
                }
                bail!("no reply")
            }
        }
        let w = WiimoteBackend::new(
            Arc::new(WiiMockTransport { reply: Mutex::new(None) }),
            NintendoModel::WiimoteTr,
        );
        assert_eq!(w.probe_extension(false).unwrap(), WiimoteExtension::WiiUProController);
    }

    #[test]
    fn configure_wiiu_pro_session_lights_led1_and_retries_continuous_ext19() {
        use std::sync::Mutex;
        struct SessionMock {
            writes: Mutex<Vec<Vec<u8>>>,
            replies: Mutex<Vec<Vec<u8>>>,
            mode_attempts: Mutex<u32>,
        }
        impl Transport for SessionMock {
            fn set_feature(&self, _buf: &[u8]) -> Result<()> { Ok(()) }
            fn get_feature(&self, _buf: &mut [u8]) -> Result<usize> { Ok(0) }
            fn write_output(&self, buf: &[u8]) -> Result<()> {
                self.writes.lock().unwrap().push(buf.to_vec());
                if buf.len() >= 7 && buf[0] == WIIMOTE_OUT_READ_MEM {
                    let mut rep = vec![0u8; 22];
                    rep[0] = WIIMOTE_IN_READ_DATA;
                    rep[3] = 5 << 4;
                    rep[4] = buf[3];
                    rep[5] = buf[4];
                    rep[6..12].copy_from_slice(&[0x00, 0x00, 0xA4, 0x20, 0x01, 0x20]);
                    self.replies.lock().unwrap().push(rep);
                } else if buf.len() >= 3 && buf[0] == WIIMOTE_OUT_DATA_MODE {
                    let mut a = self.mode_attempts.lock().unwrap();
                    *a += 1;
                    // Drop the first 0x34 reply to prove retry verifies actual streaming.
                    if *a >= 2 {
                        let mut rep = vec![0u8; 22];
                        rep[0] = WIIMOTE_IN_CORE_EXT19;
                        self.replies.lock().unwrap().push(rep);
                    }
                }
                Ok(())
            }
            fn read_input(&self, buf: &mut [u8], _timeout_ms: u32) -> Result<usize> {
                let mut q = self.replies.lock().unwrap();
                if !q.is_empty() {
                    let r = q.remove(0);
                    let n = r.len().min(buf.len());
                    buf[..n].copy_from_slice(&r[..n]);
                    return Ok(n);
                }
                bail!("no reply")
            }
        }
        let key = "mock:wiiu-session-led1-retry";
        crate::layout::deactivate(key);
        let tx = Arc::new(SessionMock {
            writes: Mutex::new(Vec::new()),
            replies: Mutex::new(Vec::new()),
            mode_attempts: Mutex::new(0),
        });
        let w = WiimoteBackend::new(tx.clone(), NintendoModel::WiimoteTr);
        assert_eq!(configure_wiiu_pro_session(&w, key), WiiUProSessionOutcome::Streaming);
        assert!(crate::layout::is_active(key));
        let writes = tx.writes.lock().unwrap();
        assert!(writes.iter().any(|p| p.as_slice() == [WIIMOTE_OUT_LEDS, 0x10]));
        assert_eq!(
            writes
                .iter()
                .filter(|p| p.as_slice() == [WIIMOTE_OUT_DATA_MODE, 0x04, WIIMOTE_IN_CORE_EXT19])
                .count(),
            2
        );
        crate::layout::deactivate(key);
    }

    #[test]
    #[ignore = "live Nintendo hardware verification (Switch Pro USB / Wii U Pro Bluetooth)"]
    fn live_nintendo_hardware_probe() {
        let _wire = crate::transport::allow_real_hardware();
        let devices = crate::transport::enumerate().expect("HID enumerate");
        let mut saw_any = false;
        for d in devices {
            if d.vid != VID_NINTENDO || d.output_len == 0 {
                continue;
            }
            let prod = (!d.product.trim().is_empty()).then_some(d.product.trim());
            let Some(model) = NintendoModel::detect(d.vid, d.pid, prod) else {
                continue;
            };
            saw_any = true;
            if model.is_switch_family() {
                let tx = crate::transport::open_path(&d.path).expect("open Switch HID");
                let sw = SwitchControllerBackend::new(tx.into(), model);
                let info = sw.read_device_info().expect("0x02 device info");
                let cal = sw.read_calibration();
                println!(
                    "[SWITCH LIVE] {} fw={}.{:02} mac={:02X?} cal_l={:?} cal_r={:?}",
                    model.name(),
                    info.fw_major,
                    info.fw_minor,
                    info.bt_mac,
                    cal.left_stick.is_some(),
                    cal.right_stick.is_some()
                );
                // Enable IMU (0x40 0x01) and verify live ~1.0G gravity + calibrated gyro.
                sw.set_imu_enabled(true).expect("0x40 enable IMU");
                std::thread::sleep(std::time::Duration::from_millis(60));
                let mut buf = switch_input_buf(sw.transport.as_ref(), SWITCH_IN_STANDARD_FULL);
                let mut got_imu = false;
                for _ in 0..16 {
                    if let Ok(n) = sw.transport.read_input(&mut buf, 40) {
                        if let Some(rep) = parse_switch_standard_report(&buf[..n.min(buf.len())]) {
                            let s0 = rep.imu_samples[0];
                            if s0.accel_x != 0 || s0.accel_y != 0 || s0.accel_z != 0 {
                                let (ag, gd) = if let Some(im) = cal.imu {
                                    (im.accel_g(s0), im.gyro_dps(s0))
                                } else {
                                    (s0.accel_g(), s0.gyro_dps())
                                };
                                let g_mag = (ag[0] * ag[0] + ag[1] * ag[1] + ag[2] * ag[2]).sqrt();
                                println!(
                                    "[SWITCH LIVE] IMU accel=({:.3},{:.3},{:.3})g |g|={:.3} gyro=({:.2},{:.2},{:.2})dps",
                                    ag[0], ag[1], ag[2], g_mag, gd[0], gd[1], gd[2]
                                );
                                assert!((0.75..=1.25).contains(&g_mag), "unexpected |g|={g_mag}");
                                got_imu = true;
                                break;
                            }
                        }
                    }
                }
                assert!(got_imu, "expected live non-zero IMU sample after 0x40 0x01");
                // Gentle volatile HD Rumble pulse (120ms @ 160 Hz / 0.25 amp) -> immediate neutral stop.
                sw.set_vibration_enabled(true).expect("0x48 enable vibration");
                sw.send_hd_rumble(160.0, 0.25, 160.0, 0.25).expect("0x10 HD rumble pulse");
                std::thread::sleep(std::time::Duration::from_millis(120));
                sw.send_hd_rumble(160.0, 0.0, 160.0, 0.0).expect("0x10 HD rumble stop");
                println!("[SWITCH LIVE] HD Rumble 160Hz/0.25 pulse + stop OK");
                // Brief Home ring LED glow (8/15 for 350ms) -> off (0).
                sw.set_home_led(8).expect("0x38 Home LED on");
                std::thread::sleep(std::time::Duration::from_millis(350));
                sw.set_home_led(0).expect("0x38 Home LED off");
                println!("[SWITCH LIVE] Home LED 0x38 pulse + off OK");
            } else if model.is_wiimote_family() {
                let tx = crate::transport::open_path(&d.path).expect("open Wii HID");
                let w = WiimoteBackend::new(tx.into(), model);
                let st = w.read_status().expect("0x15 status");
                let ext = w.probe_extension(true).expect("0x04A400FA extension");
                println!(
                    "[WII LIVE] prod={:?} battery={}% ext_conn={} ext={ext:?}",
                    prod, st.battery_percent, st.extension_connected
                );
                // Lock Player 1 LED solid (stops the 4 flashing pairing LEDs).
                w.set_player_leds(0x01).expect("0x11 LED1");
                // Brief 120ms rumble check -> off.
                w.set_rumble(true).expect("0x10 rumble on");
                std::thread::sleep(std::time::Duration::from_millis(120));
                w.set_rumble(false).expect("0x10 rumble off");
                // Switch to 0x34 (19B extension) continuous briefly and decode real resting Wii U Pro state.
                if ext == WiimoteExtension::WiiUProController {
                    w.set_data_reporting_mode(true, WIIMOTE_IN_CORE_EXT19)
                        .expect("0x12 mode 0x34");
                    let mut buf = [0u8; 32];
                    let mut got_ext = false;
                    for _ in 0..20 {
                        if let Ok(n) = w.transport.read_input(&mut buf, 80) {
                            if n >= 14 && buf[0] == WIIMOTE_IN_CORE_EXT19 {
                                let state = parse_wiiu_pro_ext(&buf[3..14]).expect("parse_wiiu_pro_ext");
                                println!(
                                    "[WII U PRO LIVE] 0x34 raw={:02X?} L=({},{}) R=({},{}) bars={} wired={} chg={} a={} b={} x={} y={}",
                                    &buf[..14],
                                    state.lx,
                                    state.ly,
                                    state.rx,
                                    state.ry,
                                    state.battery_bars,
                                    state.wired,
                                    state.charging,
                                    state.a,
                                    state.b,
                                    state.x,
                                    state.y
                                );
                                got_ext = true;
                                break;
                            }
                        }
                    }
                    // Drop back to non-continuous 0x34 so idle battery isn't burned.
                    let _ = w.set_data_reporting_mode(false, WIIMOTE_IN_CORE_EXT19);
                    assert!(got_ext, "expected live 0x34 Wii U Pro extension report");
                }
            }
        }
        assert!(saw_any, "no live Nintendo HID device connected");
    }
}
