// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency OS-native USB-MIDI 1.0 port enumeration and raw byte-stream I/O.
//!
//! - **Linux**: Enumerates `/dev/snd/midiC*D*` + `/sys/class/sound/cardN/id` (with testable
//!   `enumerate_midi_ports_in` over arbitrary mock roots) and opens non-blocking `O_NONBLOCK`
//!   rawmidi file descriptors for full MIDI 1.0 + SysEx read/write.
//! - **Windows**: Dynamically resolves `winmm.dll` (`midiInGetNumDevs`, `midiOutGetNumDevs`,
//!   `midiInGetDevCapsW`, `midiOutGetDevCapsW`) via `LoadLibraryW`/`GetProcAddress` with zero
//!   extra crate dependencies or static link requirements.

use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(target_os = "linux")]
use crate::midi::{MidiMessage, MidiStreamParser};

/// Recognized controller profile inferred from a MIDI port's OS display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiControllerProfile {
    LaunchpadX,
    MidiFighterTwister,
    XTouchMini,
    NanoKontrol2,
    Generic,
}

impl MidiControllerProfile {
    /// Infer a built-in controller profile from a MIDI port name (case-insensitive).
    #[must_use]
    pub fn from_port_name(name: &str) -> Self {
        let compact: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if compact.contains("launchpadx")
            || name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok.eq_ignore_ascii_case("lpx"))
        {
            Self::LaunchpadX
        } else if compact.contains("twister") || compact.contains("midifighter") {
            Self::MidiFighterTwister
        } else if compact.contains("xtouchmini") {
            Self::XTouchMini
        } else if compact.contains("nanokontrol2") {
            Self::NanoKontrol2
        } else {
            Self::Generic
        }
    }
}

/// Directionality of an enumerated OS MIDI endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiPortDirection {
    Input,
    Output,
    Duplex,
}

/// One discovered OS-native MIDI port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiPortInfo {
    pub id: String,
    pub name: String,
    pub direction: MidiPortDirection,
    pub profile: MidiControllerProfile,
    pub dev_path: Option<PathBuf>,
}

/// Enumerate connected OS-native MIDI ports on the current platform (read-only).
pub fn enumerate_midi_ports() -> Result<Vec<MidiPortInfo>> {
    #[cfg(target_os = "linux")]
    {
        enumerate_midi_ports_in(Path::new("/dev/snd"), Path::new("/sys/class/sound"))
    }
    #[cfg(windows)]
    {
        Ok(windows_enumerate_midi_ports())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(Vec::new())
    }
}

/// Parse an ALSA rawmidi device filename (`midiC<card>D<dev>`) into `(card, device)`.
#[must_use]
pub fn parse_alsa_rawmidi_name(filename: &str) -> Option<(u32, u32)> {
    let rest = filename.strip_prefix("midiC")?;
    let (card_s, dev_s) = rest.split_once('D')?;
    if card_s.is_empty()
        || dev_s.is_empty()
        || !card_s.bytes().all(|b| b.is_ascii_digit())
        || !dev_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let card = card_s.parse::<u32>().ok()?;
    let dev = dev_s.parse::<u32>().ok()?;
    Some((card, dev))
}

/// Testable ALSA rawmidi enumeration over arbitrary `dev_snd` and `sys_sound` roots.
pub fn enumerate_midi_ports_in(dev_snd: &Path, sys_sound: &Path) -> Result<Vec<MidiPortInfo>> {
    let Ok(entries) = std::fs::read_dir(dev_snd) else {
        return Ok(Vec::new());
    };
    let mut ports = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let fname_str = fname.to_string_lossy();
        let Some((card, dev)) = parse_alsa_rawmidi_name(&fname_str) else {
            continue;
        };
        let card_name = std::fs::read_to_string(sys_sound.join(format!("card{card}/id")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("ALSA Card {card}"));
        let display = format!("{card_name} (midiC{card}D{dev})");
        let profile = MidiControllerProfile::from_port_name(&display);
        ports.push(MidiPortInfo {
            id: format!("alsa:C{card}D{dev}"),
            name: display,
            direction: MidiPortDirection::Duplex,
            profile,
            dev_path: Some(entry.path()),
        });
    }
    ports.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(ports)
}

/// Non-blocking Linux ALSA rawmidi handle for reading MIDI messages and writing SysEx frames.
#[cfg(target_os = "linux")]
pub struct RawMidiPort {
    file: std::fs::File,
    parser: MidiStreamParser,
}

#[cfg(target_os = "linux")]
impl RawMidiPort {
    /// Open a `/dev/snd/midiC*D*` node in non-blocking read/write mode.
    pub fn open(path: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::fs::FileTypeExt as _;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        if !file.metadata()?.file_type().is_char_device() {
            anyhow::bail!("rawmidi path '{}' is not a character device", path.display());
        }
        Ok(Self {
            file,
            parser: MidiStreamParser::new(),
        })
    }

    /// Zero-allocation steady-state variant of [`Self::poll_messages`] appending into `out`.
    pub fn poll_messages_into(&mut self, out: &mut Vec<MidiMessage>) -> Result<()> {
        use std::io::Read as _;
        let mut buf = [0u8; 512];
        let mut total_read = 0usize;
        while total_read < 16_384 {
            match self.file.read(&mut buf) {
                Ok(0) => {
                    if total_read == 0 {
                        return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "rawmidi port disconnected (EOF)").into());
                    }
                    break;
                }
                Ok(n) => {
                    total_read += n;
                    self.parser.push_bytes_into(&buf[..n], out);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Drain currently available raw MIDI bytes (up to 16 KiB per poll, retrying `EINTR`) and
    /// parse into complete [`MidiMessage`]s.
    pub fn poll_messages(&mut self) -> Result<Vec<MidiMessage>> {
        let mut out = Vec::new();
        self.poll_messages_into(&mut out)?;
        Ok(out)
    }

    /// Write raw MIDI / SysEx bytes reliably on a non-blocking fd using `poll(POLLOUT)` so
    /// multi-hundred-byte SysEx frames never abort mid-frame on `WouldBlock`.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;
        if bytes.is_empty() {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        let mut offset = 0usize;
        while offset < bytes.len() {
            match self.file.write(&bytes[offset..]) {
                Ok(0) => anyhow::bail!("rawmidi write returned 0 bytes at offset {offset}"),
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        anyhow::bail!("rawmidi write timed out after {offset}/{} bytes", bytes.len());
                    }
                    let rem_ms = deadline.saturating_duration_since(now).as_millis().clamp(1, 500) as libc::c_int;
                    let mut pfd = libc::pollfd {
                        fd: self.file.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: `pfd` is a valid single-element stack `pollfd`.
                    let rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
                    if rc < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(err.into());
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        anyhow::bail!("rawmidi port disconnected during write (revents={:#x})", pfd.revents);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn windows_enumerate_midi_ports() -> Vec<MidiPortInfo> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

    #[repr(C)]
    struct MidiInCapsW {
        w_mid: u16,
        w_pid: u16,
        v_driver_version: u32,
        sz_pname: [u16; 32],
        dw_support: u32,
    }
    #[repr(C)]
    struct MidiOutCapsW {
        w_mid: u16,
        w_pid: u16,
        v_driver_version: u32,
        sz_pname: [u16; 32],
        w_technology: u16,
        w_voices: u16,
        w_notes: u16,
        w_channel_mask: u16,
        dw_support: u32,
    }

    type FnGetNumDevs = unsafe extern "system" fn() -> u32;
    type FnInCapsW = unsafe extern "system" fn(usize, *mut MidiInCapsW, u32) -> u32;
    type FnOutCapsW = unsafe extern "system" fn(usize, *mut MidiOutCapsW, u32) -> u32;

    let dll_name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
    const _: () = assert!(std::mem::size_of::<MidiInCapsW>() == 76 && std::mem::align_of::<MidiInCapsW>() == 4 && std::mem::size_of::<MidiOutCapsW>() == 84 && std::mem::align_of::<MidiOutCapsW>() == 4);
    // SAFETY: `dll_name` is a valid NUL-terminated UTF-16 string; LoadLibraryExW uses
    // LOAD_LIBRARY_SEARCH_SYSTEM32 and the handle is checked for null and freed before return.
    let hmod = unsafe { LoadLibraryExW(dll_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if hmod.is_null() {
        return Vec::new();
    }

    let mut ports = Vec::new();
    // SAFETY: Function pointer signatures match Microsoft WinMM `mmsystem.h` ABI.
    unsafe {
        if let (Some(in_num_p), Some(in_caps_p)) = (
            GetProcAddress(hmod, b"midiInGetNumDevs\0".as_ptr()),
            GetProcAddress(hmod, b"midiInGetDevCapsW\0".as_ptr()),
        ) {
            let in_num: FnGetNumDevs = std::mem::transmute(in_num_p);
            let in_caps: FnInCapsW = std::mem::transmute(in_caps_p);
            let count = in_num();
            for i in 0..count {
                let mut caps: MidiInCapsW = std::mem::zeroed();
                if in_caps(i as usize, &raw mut caps, std::mem::size_of::<MidiInCapsW>() as u32) == 0 {
                    let pname = caps.sz_pname;
                    let len = pname.iter().position(|&c| c == 0).unwrap_or(pname.len());
                    let name = OsString::from_wide(&pname[..len]).to_string_lossy().into_owned();
                    let profile = MidiControllerProfile::from_port_name(&name);
                    ports.push(MidiPortInfo {
                        id: format!("winmm:in:{i}"),
                        name,
                        direction: MidiPortDirection::Input,
                        profile,
                        dev_path: None,
                    });
                }
            }
        }
        if let (Some(out_num_p), Some(out_caps_p)) = (
            GetProcAddress(hmod, b"midiOutGetNumDevs\0".as_ptr()),
            GetProcAddress(hmod, b"midiOutGetDevCapsW\0".as_ptr()),
        ) {
            let out_num: FnGetNumDevs = std::mem::transmute(out_num_p);
            let out_caps: FnOutCapsW = std::mem::transmute(out_caps_p);
            let count = out_num();
            for i in 0..count {
                let mut caps: MidiOutCapsW = std::mem::zeroed();
                if out_caps(i as usize, &raw mut caps, std::mem::size_of::<MidiOutCapsW>() as u32) == 0 {
                    let pname = caps.sz_pname;
                    let len = pname.iter().position(|&c| c == 0).unwrap_or(pname.len());
                    let name = OsString::from_wide(&pname[..len]).to_string_lossy().into_owned();
                    let profile = MidiControllerProfile::from_port_name(&name);
                    ports.push(MidiPortInfo {
                        id: format!("winmm:out:{i}"),
                        name,
                        direction: MidiPortDirection::Output,
                        profile,
                        dev_path: None,
                    });
                }
            }
        }
        FreeLibrary(hmod);
    }
    ports
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_alsa_rawmidi_names_and_profiles() {
        assert_eq!(parse_alsa_rawmidi_name("midiC2D0"), Some((2, 0)));
        assert_eq!(parse_alsa_rawmidi_name("midiC10D1"), Some((10, 1)));
        assert_eq!(parse_alsa_rawmidi_name("controlC0"), None);
        assert_eq!(parse_alsa_rawmidi_name("midiCD0"), None);

        assert_eq!(
            MidiControllerProfile::from_port_name("Launchpad X LPX MIDI Out"),
            MidiControllerProfile::LaunchpadX
        );
        assert_eq!(
            MidiControllerProfile::from_port_name("Midi Fighter Twister"),
            MidiControllerProfile::MidiFighterTwister
        );
        assert_eq!(
            MidiControllerProfile::from_port_name("X-TOUCH MINI"),
            MidiControllerProfile::XTouchMini
        );
        assert_eq!(
            MidiControllerProfile::from_port_name("nanoKONTROL2 SLIDER/KNOB"),
            MidiControllerProfile::NanoKontrol2
        );
    }

    #[test]
    fn enumerates_synthetic_alsa_rawmidi_tree() -> Result<()> {
        let base = std::env::temp_dir().join(format!("neuron_midi_enum_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dev_snd = base.join("dev_snd");
        let sys_sound = base.join("sys_sound");
        std::fs::create_dir_all(&dev_snd)?;
        std::fs::create_dir_all(sys_sound.join("card2"))?;
        std::fs::write(dev_snd.join("midiC2D0"), b"")?;
        std::fs::write(dev_snd.join("pcmC2D0p"), b"")?;
        std::fs::write(sys_sound.join("card2/id"), "LaunchpadX\n")?;

        let ports = enumerate_midi_ports_in(&dev_snd, &sys_sound)?;
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].id, "alsa:C2D0");
        assert!(ports[0].name.contains("LaunchpadX"));
        assert_eq!(ports[0].direction, MidiPortDirection::Duplex);
        assert_eq!(ports[0].profile, MidiControllerProfile::LaunchpadX);
        Ok(())
    }
}
