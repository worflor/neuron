# Nintendo Controllers — Hardware R&D & First-Party Architecture

**Status:** investigation / live hardware R&D in progress (2026-12-29). Design working memory; not all findings are built or hardware-verified yet. See [`docs/STATUS.md`](../STATUS.md) for what ships today.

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

### 2026-09-30 — Switch Pro Controller USB Handshake Observation
Recorded in [`layouts/nintendo-switch-pro.toml`](../../crates/neuron-core/layouts/nintendo-switch-pro.toml#L116-L137):
- Running the 6-step SDL USB sequence (`0x80 0x02`, `0x80 0x03`, `0x80 0x02`, `0x80 0x04`, `0x01 ... 0x03 0x30`, `0x80 0x04`) answered on every step, yet the `0x30` input stream was not observed through neuron.
- Consequently `layout::wake_silent_pads()` stays gated behind `NEURON_PAD_INIT` (and now skips Bluetooth HID paths via `transport::is_bluetooth_path` so BT pads never receive USB `0x80` handshakes).
- Next wired check: plug a known-good USB-C data cable into a Switch Pro and run `cargo run -p neuron --example pad_greet -- --trace` (with Steam closed) to capture exact wire replies (`0x81`, `0x21`, `0x30`) and fix report sizing / ACK draining (`0x80 0x01` MAC request, `0x21` reply wait on `0x03 0x30`, `0x40 0x01` IMU / `0x48 0x01` rumble enable).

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
