// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency OS-native USB-MIDI 1.0 port enumeration and raw byte-stream I/O.
//!
//! - **Linux**: Enumerates `/dev/snd/midiC*D*` + `/sys/class/sound/cardN/id` (with testable
//!   `enumerate_midi_ports_in` over arbitrary mock roots) and opens non-blocking `O_NONBLOCK`
//!   rawmidi file descriptors for full MIDI 1.0 + SysEx read/write.
//! - **Windows**: Dynamically resolves `winmm.dll` (`midiInGetNumDevs`, `midiOutGetNumDevs`,
//!   `midiInGetDevCapsW`, `midiOutGetDevCapsW`, `midiInOpen`/`Start`/`Stop`/`Reset`/`Close`) via
//!   `LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)`/`GetProcAddress` with zero extra crate
//!   dependencies or static link requirements.

use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(any(target_os = "linux", windows))]
use crate::midi::{MidiMessage, MidiStreamParser};

/// Byte length of a WinMM `MIM_DATA` short MIDI 1.0 message given its status byte (`0` if not a
/// valid short-message status).
#[must_use]
pub const fn mim_data_len(status: u8) -> usize {
    if status < 0x80 {
        return 0;
    }
    match status & 0xF0 {
        0xC0 | 0xD0 => 2,
        0x80 | 0x90 | 0xA0 | 0xB0 | 0xE0 => 3,
        0xF0 => match status {
            0xF2 => 3,
            0xF1 | 0xF3 => 2,
            0xF6..=0xFF => 1,
            _ => 0,
        },
        _ => 0,
    }
}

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
fn load_winmm() -> windows_sys::Win32::Foundation::HMODULE {
    use windows_sys::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    let dll_name: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
    // SAFETY: `dll_name` is a valid NUL-terminated UTF-16 string and uses
    // LOAD_LIBRARY_SEARCH_SYSTEM32; callers check for null and release via FreeLibrary.
    unsafe { LoadLibraryExW(dll_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

#[cfg(windows)]
fn windows_enumerate_midi_ports() -> Vec<MidiPortInfo> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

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

    const _: () = assert!(std::mem::size_of::<MidiInCapsW>() == 76 && std::mem::align_of::<MidiInCapsW>() == 4 && std::mem::size_of::<MidiOutCapsW>() == 84 && std::mem::align_of::<MidiOutCapsW>() == 4);
    let hmod = load_winmm();
    if hmod.is_null() {
        return Vec::new();
    }

    let mut ports = Vec::new();
    // SAFETY: Function pointer signatures match Microsoft WinMM `mmsystem.h` ABI.
    unsafe {
        if let (Some(in_num_p), Some(in_caps_p)) = (
            GetProcAddress(hmod, c"midiInGetNumDevs".as_ptr().cast::<u8>()),
            GetProcAddress(hmod, c"midiInGetDevCapsW".as_ptr().cast::<u8>()),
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
            GetProcAddress(hmod, c"midiOutGetNumDevs".as_ptr().cast::<u8>()),
            GetProcAddress(hmod, c"midiOutGetDevCapsW".as_ptr().cast::<u8>()),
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

/// Non-blocking Windows WinMM MIDI input handle backed by `CALLBACK_FUNCTION` and a bounded
/// `sync_channel`, keeping zero allocation, parsing, or blocking inside the OS driver callback.
///
/// Scope: decodes short MIDI 1.0 messages delivered via `MIM_DATA` only. Incoming SysEx requires
/// `MIDIHDR` buffers (`midiInPrepareHeader`/`midiInAddBuffer`/`MIM_LONGDATA`), not yet implemented.
#[cfg(windows)]
struct WinMidiCallbackCtx {
    tx: std::sync::mpsc::SyncSender<u32>,
    dropped: std::sync::atomic::AtomicU64,
}

#[cfg(windows)]
impl WinMidiCallbackCtx {
    fn push_short(&self, word: u32) {
        if let Err(std::sync::mpsc::TrySendError::Full(_)) = self.tx.try_send(word) {
            self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

#[cfg(windows)]
pub struct WinMidiInPort {
    handle: *mut std::ffi::c_void,
    hmod: windows_sys::Win32::Foundation::HMODULE,
    fn_stop: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    fn_reset: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    fn_close: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
    ctx: *mut WinMidiCallbackCtx,
    rx: std::sync::mpsc::Receiver<u32>,
    parser: MidiStreamParser,
}

#[cfg(windows)]
impl WinMidiInPort {
    const CALLBACK_FUNCTION: u32 = 0x0003_0000;
    const MIM_DATA: u32 = 0x03C3;
    const CHANNEL_CAP: usize = 1024;

    unsafe extern "system" fn midi_in_proc(
        _hmi: *mut std::ffi::c_void,
        w_msg: u32,
        dw_instance: usize,
        dw_param1: usize,
        _dw_param2: usize,
    ) {
        if w_msg != Self::MIM_DATA || dw_instance == 0 {
            return;
        }
        // SAFETY: `dw_instance` points to a heap-boxed `WinMidiCallbackCtx` owned by
        // `WinMidiInPort`, which is only freed after `midiInClose` succeeds (`MMRESULT == 0`).
        let ctx = unsafe { &*(dw_instance as *const WinMidiCallbackCtx) };
        ctx.push_short(dw_param1 as u32);
    }

    /// Close a WinMM input handle safely. Only frees `ctx` and unloads `winmm.dll` when
    /// `midiInClose` returns `0` (`MMSYSERR_NOERROR`); if close fails (for example
    /// `MIDIERR_STILLPLAYING`), `ctx` and `hmod` remain pinned to avoid callback UAF.
    unsafe fn close_handle(
        handle: *mut std::ffi::c_void,
        hmod: windows_sys::Win32::Foundation::HMODULE,
        fn_stop: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        fn_reset: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        fn_close: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32,
        ctx: *mut WinMidiCallbackCtx,
        started: bool,
    ) -> u32 {
        if started {
            let _ = fn_stop(handle);
            let _ = fn_reset(handle);
        }
        let close_rc = fn_close(handle);
        if close_rc == 0 {
            drop(Box::from_raw(ctx));
            windows_sys::Win32::Foundation::FreeLibrary(hmod);
        } else {
            eprintln!("warning: midiInClose failed (MMRESULT={close_rc}); keeping callback context and winmm.dll pinned");
        }
        close_rc
    }

    /// Return and reset the number of `MIM_DATA` messages dropped because the bounded queue filled.
    #[must_use]
    pub fn take_dropped_count(&self) -> u64 {
        // SAFETY: `self.ctx` remains allocated for at least as long as `self` is alive.
        unsafe { &*self.ctx }
            .dropped
            .swap(0, std::sync::atomic::Ordering::Relaxed)
    }

    /// Open a WinMM MIDI input port from an enumerated port id (`"winmm:in:<index>"`).
    pub fn open_by_id(id: &str) -> Result<Self> {
        let idx = id
            .strip_prefix("winmm:in:")
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid WinMM MIDI input port id: {id}"))?;
        Self::open(idx)
    }

    /// Open a WinMM MIDI input device by numeric index and begin streaming short messages.
    pub fn open(device_id: u32) -> Result<Self> {
        use std::ffi::c_void;
        use std::sync::atomic::AtomicU64;
        use std::sync::mpsc::sync_channel;
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

        type FarProc = unsafe extern "system" fn() -> isize;
        type FnInOpen = unsafe extern "system" fn(*mut *mut c_void, u32, usize, usize, u32) -> u32;
        type FnInCtl = unsafe extern "system" fn(*mut c_void) -> u32;

        let hmod = load_winmm();
        if hmod.is_null() {
            anyhow::bail!("failed to load winmm.dll");
        }

        // SAFETY: Function pointer signatures match Microsoft WinMM `mmsystem.h` ABI;
        // `hmod` stays loaded until `midiInClose` succeeds (or on load/export failure).
        let (fn_open, fn_start, fn_stop, fn_reset, fn_close): (FnInOpen, FnInCtl, FnInCtl, FnInCtl, FnInCtl) = unsafe {
            let (Some(p_open), Some(p_start), Some(p_stop), Some(p_reset), Some(p_close)) = (
                GetProcAddress(hmod, c"midiInOpen".as_ptr().cast::<u8>()),
                GetProcAddress(hmod, c"midiInStart".as_ptr().cast::<u8>()),
                GetProcAddress(hmod, c"midiInStop".as_ptr().cast::<u8>()),
                GetProcAddress(hmod, c"midiInReset".as_ptr().cast::<u8>()),
                GetProcAddress(hmod, c"midiInClose".as_ptr().cast::<u8>()),
            ) else {
                FreeLibrary(hmod);
                anyhow::bail!("winmm.dll is missing required MIDI input exports");
            };
            (
                std::mem::transmute::<FarProc, FnInOpen>(p_open),
                std::mem::transmute::<FarProc, FnInCtl>(p_start),
                std::mem::transmute::<FarProc, FnInCtl>(p_stop),
                std::mem::transmute::<FarProc, FnInCtl>(p_reset),
                std::mem::transmute::<FarProc, FnInCtl>(p_close),
            )
        };

        let (tx, rx) = sync_channel::<u32>(Self::CHANNEL_CAP);
        let ctx = Box::into_raw(Box::new(WinMidiCallbackCtx {
            tx,
            dropped: AtomicU64::new(0),
        }));
        let mut handle: *mut c_void = std::ptr::null_mut();

        // SAFETY: `handle` is valid stack storage, `midi_in_proc` matches `CALLBACK_FUNCTION`
        // ABI, and `ctx` remains alive until `midiInClose` succeeds on error or Drop.
        let open_rc = unsafe {
            fn_open(
                &raw mut handle,
                device_id,
                Self::midi_in_proc as *const () as usize,
                ctx as usize,
                Self::CALLBACK_FUNCTION,
            )
        };
        if open_rc != 0 || handle.is_null() {
            // SAFETY: Open failed, so WinMM will not invoke `midi_in_proc` with `ctx`.
            unsafe {
                drop(Box::from_raw(ctx));
                FreeLibrary(hmod);
            }
            anyhow::bail!("midiInOpen({device_id}) failed (MMRESULT={open_rc})");
        }

        // SAFETY: `handle` was successfully opened by `midiInOpen`.
        let start_rc = unsafe { fn_start(handle) };
        if start_rc != 0 {
            // SAFETY: Only reclaim `ctx` and unload `winmm.dll` if `midiInClose` succeeds.
            let close_rc = unsafe {
                Self::close_handle(handle, hmod, fn_stop, fn_reset, fn_close, ctx, false)
            };
            anyhow::bail!("midiInStart({device_id}) failed (MMRESULT={start_rc}, close={close_rc})");
        }

        Ok(Self {
            handle,
            hmod,
            fn_stop,
            fn_reset,
            fn_close,
            ctx,
            rx,
            parser: MidiStreamParser::new(),
        })
    }

    /// Drain queued `MIM_DATA` words (up to [`Self::CHANNEL_CAP`] per poll) and decode into
    /// complete [`MidiMessage`]s.
    pub fn poll_messages_into(&mut self, out: &mut Vec<MidiMessage>) -> Result<()> {
        for _ in 0..Self::CHANNEL_CAP {
            match self.rx.try_recv() {
                Ok(word) => {
                    let bytes = word.to_le_bytes();
                    let len = mim_data_len(bytes[0]);
                    if len > 0 {
                        self.parser.push_bytes_into(&bytes[..len], out);
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "WinMM MIDI input channel disconnected",
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// Drain queued WinMM short MIDI messages and return them in arrival order.
    pub fn poll_messages(&mut self) -> Result<Vec<MidiMessage>> {
        let mut out = Vec::new();
        self.poll_messages_into(&mut out)?;
        Ok(out)
    }
}

#[cfg(windows)]
impl Drop for WinMidiInPort {
    fn drop(&mut self) {
        // SAFETY: Stop -> Reset -> Close guarantees WinMM will no longer invoke `midi_in_proc`
        // before `ctx` is freed and `winmm.dll` is released; if close fails, both stay pinned.
        unsafe {
            let _ = Self::close_handle(
                self.handle,
                self.hmod,
                self.fn_stop,
                self.fn_reset,
                self.fn_close,
                self.ctx,
                true,
            );
        }
    }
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

    #[test]
    fn mim_data_lengths_match_midi_1_0_spec() {
        assert_eq!(mim_data_len(0x00), 0);
        assert_eq!(mim_data_len(0x7F), 0);
        assert_eq!(mim_data_len(0x80), 3);
        assert_eq!(mim_data_len(0x90), 3);
        assert_eq!(mim_data_len(0xA0), 3);
        assert_eq!(mim_data_len(0xB0), 3);
        assert_eq!(mim_data_len(0xC0), 2);
        assert_eq!(mim_data_len(0xD0), 2);
        assert_eq!(mim_data_len(0xE0), 3);
        assert_eq!(mim_data_len(0xF0), 0);
        assert_eq!(mim_data_len(0xF1), 2);
        assert_eq!(mim_data_len(0xF2), 3);
        assert_eq!(mim_data_len(0xF3), 2);
        assert_eq!(mim_data_len(0xF4), 0);
        assert_eq!(mim_data_len(0xF5), 0);
        assert_eq!(mim_data_len(0xF6), 1);
        assert_eq!(mim_data_len(0xF8), 1);
        assert_eq!(mim_data_len(0xFF), 1);
    }

    #[cfg(windows)]
    #[test]
    fn win_midi_overflow_counter_tracks_full_queue() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(2);
        let ctx = WinMidiCallbackCtx {
            tx,
            dropped: std::sync::atomic::AtomicU64::new(0),
        };
        ctx.push_short(0x007F_3C90);
        ctx.push_short(0x0040_3D90);
        ctx.push_short(0x0020_3E90);
        assert_eq!(ctx.dropped.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(rx.try_recv().ok(), Some(0x007F_3C90));
        assert_eq!(rx.try_recv().ok(), Some(0x0040_3D90));
        assert!(rx.try_recv().is_err());
    }
}
