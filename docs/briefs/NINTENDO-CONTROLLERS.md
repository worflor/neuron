# Nintendo Controllers — Hardware R&D & First-Party Architecture

**Status:** Switch Pro USB (`057E:2009`, including cold wake with Steam closed) and Wii U Pro Bluetooth (`057E:0330`) ran live on Windows 11 on 2026-12-30. Switch Pro Bluetooth reported live input and accepted padded rumble reports on 2027-01-01. Switch Pro Bluetooth reconnect, Joy-Con L/R, and Balance Board remain experimental. See [`docs/STATUS.md`](../STATUS.md) for what ships today.

## 1. Nintendo's Controller Philosophy (20 Years of One Lineage)

Every mainstream wireless Nintendo controller since 2006 shares the same engineering philosophy — **console-owned state machines built on Broadcom Bluetooth SoCs**, never designed to behave like generic plug-and-play USB/Bluetooth PC gamepads:

| Generation | Models (`VID 0x057E`) | Silicon Lineage | Transport Reality | Why Standard PC Stacks Break |
|---|---|---|---|---|
| **Wii (2006)** | Wiimote (`0x0306`), Wiimote+ TR (`0x0330`), Balance Board (`0x0306`) | Broadcom BCM2042 / BCM20730 (BT Classic HID) | Bluetooth-only | Uses a **6-byte reversed-MAC binary legacy PIN** (`BondSync` = host MAC reversed; `1+2` guest = controller MAC reversed). Windows Settings only accepts printable ASCII PINs. |
| **Wii U (2012)** | Wii U Pro (`RVL-CNT-01-UC`, `0x0330`) | Broadcom BCM20730 (BT Classic HID) | **Bluetooth-only** (Mini-USB has no data pins — power/charging only) | Same reversed-MAC binary PIN (`BondSync` only; no `1+2` guest mode). Acts as a Wiimote with a built-in extension at `0xA40000`, **not** a standard gamepad. Opening HID data before link auth finishes or probing legacy Wiimote `0x1700` EEPROM causes an immediate disconnect (`0x13`). |
| **Switch (2017)** | Joy-Con L (`0x2006`), Joy-Con R (`0x2007`), Switch Pro (`0x2009`), NSO Classic (`0x2017`, `0x2019`, `0x201E`) | Broadcom BCM20734 (BT 4.1 Classic HID + USB HID on Pro/NSO) | BT Classic + USB-C (Pro/NSO; some third-party clones are charge-only over USB-C) | Untruthful HID descriptor (declares `0x30` as 16-bit axes while streaming packed 12-bit sticks + 3×6-axis IMU). Over USB it stays **silent** (charging only) until greeted with proprietary `0x80` UART/baud/timeout commands + `0x01` subcommand `0x03 0x30`. Over BT it expects the console's pairing/auth flow (or USB subcommand `0x01` manual pairing) and sleeps if nothing claims it. |

Five recurring Nintendo firmware invariants show up across every generation:

1. **The console owns lifecycle, not the OS HID class driver.** Until the host speaks Nintendo's init sequence (LED assignment, report mode, extension unlock, or USB `0x80` handshake), the controller stays quiet, stays in a low-rate fallback mode, or disconnects to save battery.
2. **HID descriptors are boilerplate, not contracts.** On Switch Pro, the USB/BT HID descriptor contradicts the real `0x30` packed bit layout; on Wii/Wii U, everything lives behind register writes (`0x16`/`0x17`) and mode switches (`0x12`). That is why neuron separates generic `HidP_*` decoding from data-driven report layouts ([`layout.rs`](../../crates/neuron-core/src/layout.rs), [`layouts/nintendo-switch-pro.toml`](../../crates/neuron-core/layouts/nintendo-switch-pro.toml)) and typed protocol codecs ([`nintendo.rs`](../../crates/neuron-core/src/nintendo.rs)).
3. **Factory calibration lives in controller flash, not firmware-normalized axes.** Switch sticks and 6-axis IMUs store per-unit factory/user calibration in SPI flash (`0x6020`, `0x603D`, `0x6046`, `0x8010`, `0x801B`), and the Balance Board stores 3-point temperature-compensated load-cell tables (`0x04A40024` + `0x04A40060`). Raw 12-bit sticks without SPI calibration have off-center deadzones and asymmetric max throws.
4. **Haptics are synthesized waveforms, not 0–255 ERM rumble.** Switch HD Rumble (dual-band ALPS linear resonant actuators, 40.88–1252.57 Hz logarithmic encoding) is closer to neuron's wideband tactile gamut (`HapticGamutState` / `WidebandSink`) than XInput low/high ERM motors.
5. **Pairing is tuned for a console that controls both ends of the link.** Wii used reversed-MAC binary PINs so consoles could bond silently; Switch introduced USB/rail subcommand `0x01` (`0x01` MAC exchange → `0x02` LTK XOR `0xAA` → `0x03` commit to SPI `0x2000`) so docking a Joy-Con or plugging in a Pro Controller pairs in under a second without standard Bluetooth discovery.

---

## 2. Live Windows Hardware Findings

### 2026-12-30 — Live Windows 11 Breakthroughs (USB Recovery, Switch Pro USB, Wii U Pro BT, PowerA)
Tested on the same ROG Strix G10CE desktop (`ASUSTeK G10CE`, BIOS `G10CE.335`) after uninstalling `USBPcap 1.5.4.0` (which `neuron universal doctor` flagged in USB class `UpperFilters` alongside `VBoxUSBMon`, deadlocking `USBHUB3` hotplug):

1. **Host USB recovery:** `neuron universal doctor` confirmed `0 ghost port(s)` and both wired controllers immediately enumerated cleanly (`24C6:543A` PowerA Xbox One wired controller + `057E:2009` Nintendo Switch Pro Controller over a USB-C data cable).
2. **Nintendo Switch Pro Controller (`057E:2009`, USB) — verified live:**
   - `0x02` Request Device Info: firmware `3.72`, Bluetooth MAC `DC:68:EB:F3:1A:8A`.
   - `0x10` Read-only SPI flash: shell colors `body=#323232 buttons=#FFFFFF` (`0x6050`), left stick `center=(2058,2116) x=[-1556,+1563] y=[-1553,+1639] deadzone=150 range_ratio=3891` (`0x603D`/`0x6086`), right stick `center=(1952,1987) x=[-1563,+1592] y=[-1544,+1555] deadzone=150 range_ratio=3891` (`0x6046`/`0x6098`), IMU `accel_origin=[327,-125,1100] accel_sens=[16384,16384,16384] gyro_origin=[-8,13,9] gyro_sens=[15335,15335,15335]` (`0x6020` — 14.7% off generic `13371`).
   - Applying SPI calibration through generic `layout::PadCalibration` eliminated the live `-0.1` right-stick resting drift (`R (0, 0)` at rest).
   - Caught real-hardware IMU-off edge case: when Steam holds `0x30` without `0x40 0x01`, IMU bytes `13..48` are all zero; `layout::decode_motion` now skips all-zero IMU payloads instead of emitting a fake `-gyro_origin` reading.
   - Live writes verified: `0x40 0x01` IMU enable (`|g|=0.855` on first settling sample, `<0.8 dps` rest gyro), `0x48 0x01` + `0x10` HD Rumble (`160 Hz @ 0.25` pulse + neutral stop), and `0x38` Home ring LED (`8/15` glow + off).
   - **Cold USB wake without Steam — verified live (`2026-12-30`):** Earlier `2026-09-30` misses came from un-drained replies (`80 03`, `80 02`, `01 ... 03 30`) and `pad_greet` probing `0x10` SPI before greeting. With `reply = [0x81, 0x03]`, `[0x81, 0x02]`, and `[0x21]` wired into `layouts/nintendo-switch-pro.toml` and calibration moved post-greeting, `pad_greet 4` woke a cold silent `057E:2009` directly into `0x30` streaming (`before greeting: silent` → `greeted: every step answered` → `cal=true` → `battery 100% (charging)` → `L (0,0) R (0,-0)` → **298 reports in 4s**, ~74.5 Hz). `NEURON_PAD_INIT` is lifted; `wake_silent_pads` and `reconcile_connected_controllers` now wake silent USB pads automatically under `safety::gate_write` + `INIT_LOCK` while skipping Bluetooth and already-streaming pads.
3. **Nintendo Wii U Pro Controller (`RVL-CNT-01-UC`, `40:D2:8A:E9:A1:29`, `057E:0330`, Bluetooth) — verified live:**
   - Root cause of earlier CLI hang (`BTHUSB Event 37`): Windows SDK `bluetoothapis.h` documents that `BluetoothAuthenticateDeviceEx(..., pbtOobData = NULL, ...)` invokes interactive **"Wizard mode"**, hanging headless CLI invocations. Switching `win_bt_pair::pair_wiimote_headless` to legacy **"Blind mode"** `BluetoothAuthenticateDevice(NULL, hRadio, &dev_info, pass_wchars, 6)` + `BluetoothEnumerateInstalledServices` before `BluetoothSetServiceState(HID_SERVICE_GUID, ENABLE)` bonded `40:D2:8A:E9:A1:29` immediately (`bonded=true hid_service=true`, host MAC `F4:7B:09:39:1E:FC` -> reversed PIN `[0xFC, 0x1E, 0x39, 0x09, 0x7B, 0xF4]`).
   - Real-hardware identity quirk: Windows `HidD_GetProductString` on a live Wii U Pro reports `"Nintendo RVL-CNT-01-TR"` (`0x057E:0x0330`), indistinguishable from a Wii Remote Plus by VID/PID/name alone. Reading extension register `0x04A400FA` via `0x17`/`0x21` reliably returns `WiiUProController` (`[.., 0xA4, 0x20, 0x01, 0x20]`).
   - Live BT I/O verified: `0x15` status (`battery=100%`, `ext_conn=true`), `0x11` Player LED 1, `0x10` rumble pulse+stop, and `0x12` mode `0x34` live capture `34 00 00 F9 07 04 08 BD 07 1D 08 FF FF 4F` (`L=(2041,1981)`, `R=(2052,2077)`, 4/4 battery bars, not charging, zero held buttons; 750 reports in 4s, ~187.5 Hz) — now shipped as data-driven [`layouts/nintendo-wiiu-pro.toml`](../../crates/neuron-core/layouts/nintendo-wiiu-pro.toml) with `requires_activation = true`, activated per device path only after `nintendo::reconcile_connected_controllers()` confirms `WiiUProController` via `0x04A400FA` (protecting Wii Remote Plus `0x30`/`0x31` reports on shared PID `057E:0330`). `live_nintendo_hardware_probe` also verified `0x15`/`0x04A400FA` round-trips succeed while `0x34` is streaming live (0.98s).
4. **PowerA / AmazonBasics Xbox One (`24C6:543A`) — verified live:** `neuron pads` (`GameInput`) and `neuron rumble --low 0.25 --ms 120` both worked cleanly.

### 2026-12-29 — Switch Pro Controller (`DC:68:EB:F3:1A:8A`) Bluetooth Investigation
Tested on Windows 11 (`ASUSTeK ROG STRIX G10CE`, Intel Wireless-AC 9560 `USB\VID_8087&PID_0AAA`, MAC `F4:7B:09:39:1E:FC`, Intel Bluetooth driver `22.220.0.3` dated 2023-03-29):

- **Confirmed genuine silicon from `HKLM\SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices\dc68ebf31a8a`:**
  - `VID = 0x057E` (`1406`), `PID = 0x2009` (`8201`), `COD = 0x002508` (Gamepad).
  - `ManufacturerId = 15` (Broadcom), `LmpVersion = 7` (BT 4.1), `LmpSubversion = 8453`, `HostSupportedFeaturesMap = 1` (SSP Host Support = 1, Secure Connections Host Support = 0).
- **Root cause of Windows Settings `"Couldn't connect"`:**
  - Windows kernel `BTHUSB` logged **Event ID 16** (raw binary status `0xC0050010` = `BTHPORT_ERROR_AUTHENTICATION_FAILURE`, `BTHPORT\Parameters\SecurityLevel = 1`) on every attempt: *"The mutual authentication between the local Bluetooth adapter and a device with Bluetooth adapter address (`dc:68:eb:f3:1a:8a`) failed."*
  - Reproduced identically both **plugged into a charge-only USB-C cable** and **completely unplugged** (ruling out USB-C VBUS state as the sole cause), across three distinct Windows pairing stacks:
    1. Windows Settings Bluetooth UI → `BTHUSB Event 16` (`0xC0050010`).
    2. Win32 `BluetoothAuthenticateDeviceEx` with `0` (`MITMProtectionNotRequired`), `2` (`MITMProtectionNotRequiredBonding`), and `4` (`MITMProtectionNotRequiredGeneralBonding`) → `1244` (`ERROR_NOT_AUTHENTICATED`) + `BTHUSB Event 16` (`0xFF` returns `87` `ERROR_INVALID_PARAMETER`). Even with a global `BluetoothRegisterForAuthenticationEx(NULL, ...)` callback, the user-mode auth callback was **never invoked** — consistent with SSP Just Works (`NoInputNoOutput`) failing inside HCI mutual authentication before user confirmation.
    3. WinRT `DeviceInformation.Pairing.Custom.PairAsync` (`ProtectionLevel.None` and `ProtectionLevel.Default`) → `AuthenticationFailure` + `BTHUSB Event 16`.
  - `BluetoothSetServiceState(hRadio, HID_SERVICE_GUID {00001124-...}, ENABLE)` returned `0` (`ERROR_SUCCESS`) and persisted `rem=True` + `SVC[0]=00001124-...`, but `BTHPORT` never spawned a `BTHENUM` HID devnode (`setupapi.dev.log` showed zero device install) while link authentication failed.
  - Note on Steam: Steam does **not** ship a custom Windows Bluetooth pairing stack; it uses `SDL_hidapi_switch` over Windows' existing HID handle once Windows pairs the controller over BT or enumerates it over USB.
- **Remaining root causes to isolate on this unit:**
  1. **Desktop RF / rear Wi-Fi+BT antenna:** on a desktop ROG Strix G10CE using Ethernet, the Intel `9560` Bluetooth radio shares the rear external antenna connectors. Weak RF can allow Inquiry/SDP while failing the longer SSP DHKey mutual-authentication exchange. Test holding the Pro Controller right next to the rear I/O panel (and verify the rear antennas are attached).
  2. **Intel `9560` driver age (`22.220.0.3`, March 2023) & radio link-key state:** `BTHUSB Event 18` also logged *"Windows cannot store Bluetooth authentication codes (link keys) on the local adapter."* Updating Intel Wireless Bluetooth to a current `23.x` driver + cold-power-cycling the tower (unplug AC 30s to reset Intel `9560` volatile state) tests the driver/firmware layer cleanly.
  3. **USB subcommand `0x01` caveat on Windows:** writing the PC's BT MAC via USB subcommand `0x01` only programs the *controller's* SPI flash (`0x2000`). Windows' `BTHPORT.SYS` does not expose a user-mode API to inject an arbitrary link key/LTK into the host radio without a kernel driver or privileged `BTHPORT\Parameters\Keys` mutation — so USB `0x01` alone cannot replace Windows-side Bluetooth bonding without violating neuron's zero-kernel-driver invariant.

### 2026-12-29 (Phase 2) — Live USB xHCI Root-Hub & Host Stack Forensics
Follow-up inspection on the same ROG Strix G10CE desktop (`PCI\VEN_8086&DEV_43ED` Intel USB 3.20 xHCI Root Hub, 22 ports) with both the Switch Pro Controller (charging on USB-C, orange LED lit) and an AmazonBasics / PowerA Xbox One wired controller (`1500527-01`, previously `24C6:543A`) plugged in:

- **Physical xHCI port state (`IOCTL_USB_GET_NODE_CONNECTION_INFORMATION_EX`):**
  - 7 ports carried normal enumerated PnP devices (`Port 05` Naga V2 Pro, `Port 06` Razer USB Sound Card, `Port 08` ASUS `0B05:1866`, `Port 09` BlackWidow Chroma V2, `Port 10` Seiren V3 Mini, `Port 14` Intel Bluetooth `8087:0AAA`, `Port 18` Toshiba USB 3.0 Drive `0480:0825`).
  - **`Port 03`** (external USB 2.0 port paired with SuperSpeed companion `Port 19`) reported `ConnectionStatus = 1 (DeviceConnected)` with `VID=0000 PID=0000`, `GET_DESCRIPTOR` failing with Win32 `err=433 (ERROR_NO_SUCH_DEVICE)`, and **zero PnP child node** under `USB\ROOT_HUB30` (neither in Device Manager nor `usbipd list`). All other 14 external ports reported `ConnectionStatus = 0 (NoDeviceConnected)`.
  - This separates the two plugged-in controllers electrically: one is invisible on `D+`/`D-` (charge-only cable or broken wire), while the other is asserting a USB connection on `Port 03` and failing descriptor enumeration before Windows creates a device node.
- **USB & Bluetooth host-stack hazards observed on this machine:**
  - `USBPcap.sys 1.5.4.0` (2020-05-22) is installed as `LowerFilters = {USBPcap}` on `{36fc9e60-c465-11cf-8056-444553540000}` alongside `usbipd-win`'s `VBoxUSBMon.sys` (`usbipd list` flags `USBPcap` as incompatible on Windows 11).
  - `Intel(R) Wireless Bluetooth(R)` (`8087:0AAA`, driver `22.220.0.3`, 2023-03-29) had `DeviceSelectiveSuspended = 1`, `CurrentPowerState = D2`, and the co-located `Intel Wireless-AC 9560` Wi-Fi radio saw zero networks (`Disconnected 0 bps`) — strongly pointing to a missing/loose rear external 2.4 GHz antenna + stale CNVi Bluetooth driver/firmware state behind `BTHUSB Event 18` + `Event 16`.
- **Hardening applied to `nintendo.rs`, `host_diag.rs`, & `universal` CLI:**
  - `win_bt_pair::pair_wiimote_headless` now purges stale unauthenticated ghost records via `BluetoothRemoveDevice` before bonding, retries `BluetoothSetServiceState(HID_SERVICE_GUID)` up to 3 times across post-bond SDP lag, and surfaces exact Win32 `auth_error` / `service_error` codes.
  - `SwitchControllerBackend::usb_handshake` now sends the complete 5-step SDL sequence including the post-`0x03` 3 Mbit second `[0x80, 0x02]` handshake with `0x81` reply draining, and `send_hd_rumble` / `WiimoteBackend` extension init now enforce `safety::gate_write`.
  - `SwitchControllerBackend` now honors per-transport `0x01` output report sizing (`49B` over Bluetooth vs `64B` over USB so Windows/Linux BT HID handles never reject oversized 64-byte subcommands), adds read-only `0x10` SPI flash calibration/identity/archival helpers (`read_spi_flash`, `read_spi_range`, `read_calibration`, `read_device_identity` for `0x6000` serial + `0x6050` physical shell colors), adds `0x38` Home ring LED control, and bridges dual ALPS LRAs onto Neuron's perceptual tactile spine via `SwitchHdRumbleSink` (`WidebandSink` + `Sink`) + `TactileProfile::SWITCH_HD_RUMBLE`.
  - Added read-only host bus & Bluetooth doctor (`crates/neuron-core/src/host_diag.rs` + `neuron universal doctor`, verified live on Windows 11 ROG Strix G10CE) plus read-only `neuron universal nintendo-inspect [--dump-spi PATH]`.

### 2026-09-30 — Switch Pro Controller USB Handshake Observation
Recorded in [`layouts/nintendo-switch-pro.toml`](../../crates/neuron-core/layouts/nintendo-switch-pro.toml#L116-L137):
- Running the 6-step SDL USB sequence (`0x80 0x02`, `0x80 0x03`, `0x80 0x02`, `0x80 0x04`, `0x01 ... 0x03 0x30`, `0x80 0x04`) answered on every step, yet the `0x30` input stream was not observed through neuron.
- **Resolved 2026-12-30:** draining `[0x81, 0x03]`, `[0x81, 0x02]`, and `[0x21]` replies in `layouts/nintendo-switch-pro.toml` woke a cold silent `057E:2009` over USB with Steam closed (298 `0x30` reports in 4s with SPI calibration loaded). `NEURON_PAD_INIT` has been lifted; automatic wake runs only on silent USB pads under `safety::gate_write` and `INIT_LOCK` (skipping Bluetooth paths and `requires_activation` layouts).

### Wii U Pro (`RVL-CNT-01-UC`) — Known Hazards to Enforce in Code
- **Never probe legacy `0x1700` EEPROM** on `NintendoModel::WiiUPro` (causes immediate disconnect). Read extension ID at `0x04A400FA` (`00 00 A4 20 01 20`) only after unencrypted init (`0x04A400F0 = 0x55`, `0x04A400FB = 0x00`).
- **Bond before opening HID I/O:** wait for `BluetoothAPIs` authentication + `HID_SERVICE_GUID` install to finish before opening the HID path.
- **No `1+2` guest mode:** only red Sync button bonding (`WiimotePairMode::BondSync`) works; `nintendo::wiimote_binary_pin` already enforces this.

---

## 3. Making Neuron Feel First-Party (Without a Kernel Driver)

Neuron's advantage over BetterJoy / DS4Windows / Steam Input is that **neuron does not need a virtual Xbox kernel driver (ViGEmBus) or HidHide** for its own core loop (`Trigger -> Action`, radials, glyphs, macros, gyro-as-trigger/pointer, and tactile feedback):

1. **Zero-friction pairing diagnostics in user space (`BluetoothAPIs.dll`):**
   - For Wii / Wii U (`RVL-CNT-01*`, `RVL-WBC-01`), `neuron universal pair-wiimote` already handles reversed-MAC binary PINs and `HID_SERVICE_GUID` enablement without external tools.
   - For Switch / Joy-Con (`Pro Controller`, `Joy-Con (L/R)`), a user-space diagnostic / pair helper can detect `BTHUSB Event 16` / `ERROR_NOT_AUTHENTICATED (1244)`, warn when USB-C charging or an old BT driver is blocking HCI auth, and clean stale unauthenticated `rem=True` entries cleanly via `BluetoothRemoveDevice`.
2. **Automatic USB wake without env gates (once trace-verified on hardware):**
   - Replace the static blind-sleep `layouts/nintendo-switch-pro.toml` init with ACK-verified `SwitchControllerBackend` init (`0x80 0x01` → `0x80 0x02` → `0x80 0x03` → `0x80 0x02` → `0x80 0x04` → `0x01` subcommand `0x03 0x30` verified against `0x21` reply → player LED `0x30` → optional Home LED `0x38`), skipping Bluetooth paths automatically.
3. **True per-unit stick & gyro calibration from SPI flash:**
   - Read user calibration (`0x8010` / `0x801B`) falling back to factory calibration (`0x603D` / `0x6046` and IMU `0x6020`) once at attach, turning raw 12-bit sticks into centered, full-throw `StandardPad` axes with zero manual deadzone tuning.
4. **HD Rumble as a native wideband haptic target:**
   - `SwitchControllerBackend::send_hd_rumble` (`0x10`, 40.88–1252.57 Hz logarithmic encoding) maps directly onto neuron's `WidebandSink` / `HapticGamutState` pipeline — meaning Switch Pro and Joy-Cons can play radial detent ticks, WYVRN tactile cues, and dual-band textures natively, not crude binary buzz.
5. **Home LED & Player LEDs as lightweight status feedback:**
   - Player LEDs (`0x30`) show active layer/slot or battery level at a glance; the Switch Pro Home ring (`0x38`, 4-bit mini-cycle PWM) gives a subtle notification/listening indicator matching neuron's "show, don't tell" language.
6. **6-axis IMU on the single `Trigger -> Action` spine:**
   - Feed calibrated `0x30` 3-sample accel/gyro into neuron's existing analog/motion trigger pipeline (gyro aim/tilt gestures, shake-to-clear, radial fine-tune) without introducing a second dispatch path.
7. **Graceful coexistence with Steam:**
   - If another app (e.g. Steam Input) is already streaming `0x30` reports from a Switch Pro, `layout::note_report` sees live frames and skips re-running USB init so neuron never fights Steam over the pipe.

---

## 4. Hardware "Jailbreaks", Custom Firmware & Right-to-Repair — Silicon Reality Check

A recurring question when fighting locked-down vendor protocols is: *could we "jailbreak" controllers or $200 gaming mice the way iOS jailbreaks or Wii Homebrew work — flashing custom firmware so they behave like normal open Bluetooth/USB HID devices forever?*

The answer splits sharply by silicon era:

| Hardware Family | MCU / Radio Silicon | Flash / Signature Security | Custom Firmware Feasibility | Real Brick / Maintenance Tradeoff |
|---|---|---|---|---|
| **Switch Pro / Joy-Con (2017+)** | Broadcom `BCM20734` / `CYW20734` | **800 KB unmodifiable mask ROM** + external **512 KB Macronix SPI flash (`MX25U4033E`)**. Dual OTA Dynamic Sections (`0x10000` / `0x28000`) use header magic (`0x1FF4`) + CRC rather than Apple Secure Enclave–style asymmetric signing. | **Technically possible via Broadcom PatchRAM.** The Switch homebrew community (`dekuNukem`, `CTCaer`'s `jc_toolkit`) has dumped the ROM + SPI flash and proven PatchRAM hooks can execute from SPI flash. | **High brick risk.** Base BT/HID stack stays in mask ROM (so CFW is hooking ROM symbols via PatchRAM, not running clean QMK/Zephyr). Corrupting `0x0000` (BD_ADDR), `0x1000` (failsafe magic), or dropping power mid-OTA requires opening the shell and clipping an external SOIC-8 SPI programmer directly to `MX25U4033E` to recover. |
| **Wii Remote (2006) & Wii U Pro (2012)** | Broadcom `BCM2042` / `BCM20730` | Banked 8051 core + internal mask ROM + tiny external **16 KB I²C EEPROM** (`ST M24128`, with hardware `WC#` write-protect on calibration regions). | **Research-grade only.** A 2009 exploit (*Beeloot*) dumped the `BCM2042` mask ROM via EEPROM tricks, and WiiBrew mapped the EEPROM/bus, but 16 KB leaves almost no space for a replacement Bluetooth/HID stack. | Unnecessary on PC: host-side reversed-MAC binary PIN bonding (`BluetoothAPIs` on Windows, BlueZ `wiimote` plugin on Linux) already unlocks 100% of stock hardware with zero flash writes. |
| **Modern High-End Mice (Razer Naga V2 Pro, Logitech Lightspeed, etc.)** | Nordic `nRF52`/`nRF53`, NXP `LPC55`, or STM32 + proprietary 2.4 GHz RF stack | **Signed bootloaders** (vendor cryptographic signature check before flashing/booting) + hardware flash readout lock (`APPROTECT` / CRP). Official updaters work only because the vendor signs the image with a private key. | **Practically blocked without hardware glitching** (e.g., voltage fault injection on older `nRF52` silicon revisions) — and even after unlocking, you would have to re-implement proprietary 2.4 GHz dongles, optical sensor SROM calibration, and magnetic scroll actuators from scratch. | Flashing custom mouse firmware would discard the exact sensor/RF/actuator engineering users paid $200 for, whereas stock firmware already exposes rich HID control pipes once reverse-engineered. |

### Switch SPI Flash Map (`0x10` Read-Only vs `0x11`/`0x12` Dangerous)
On `BCM20734` controllers, HID subcommand `0x10` performs **read-only** SPI flash reads (up to 29 bytes per packet) with zero write risk:
- `0x0000` — static metadata & Bluetooth MAC (`BD_ADDR`)
- `0x1000` — OTA / failsafe header (`0x1FF4` magic)
- `0x2000` — Bluetooth pairing records (host MAC + LTK)
- `0x6000` — factory configuration (serial, body/button/grip RGB colors, 6-axis IMU calibration at `0x6020`, left/right stick calibration at `0x603D` / `0x6046`)
- `0x8000` — user stick & IMU calibration (`0x8010` / `0x801B` guarded by `0xB2A1` magic)
- `0x10000` / `0x28000` — dual OTA Dynamic Sections (DS1 / DS2) containing Broadcom PatchRAM

### Neuron's Architectural Stance: Zero-Risk "Host-Side Virtual Jailbreak" + Read-Only Archival
What people actually want from a peripheral jailbreak is **freedom from vendor software lock-in, forced accounts, telemetry, and premature obsolescence** — not risking a bricked $200 mouse or soldering an SOIC-8 clip onto a Pro Controller:

1. **Speak native wire protocols directly in open, local code:** Keep stock factory firmware untouched (preserving calibrated optical sensors, 2.4 GHz RF tuning, ALPS HD Rumble safety limits, and battery management), while neuron replaces the proprietary host software completely on a single `Trigger -> Action` spine.
2. **Read-only calibration & hardware archival first:** Use Switch subcommand `0x10` strictly read-only to load per-unit stick/IMU calibration (`0x6020`, `0x603D`, `0x6046`, `0x8010`, `0x801B`) — and optionally support a non-destructive 512 KB SPI backup dump for preservation — without ever exposing SPI write (`0x11`) or erase (`0x12`) in neuron.
3. **Never silently flash hardware:** Custom firmware / PatchRAM experimentation stays strictly out-of-band as documented hardware research, never an automated write path inside neuron.
