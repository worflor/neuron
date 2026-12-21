// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Specialized Professional & Corporate Input Peripherals (Zero Kernel Drivers).
//!
//! Covers nonclinical administrative, legal, broadcast, and creative-desk USB HID controllers:
//! 1. **Contour ShuttlePRO v2 (`0x0B33:0x0030`) & ShuttleXpress (`0x0020`)** — jog/shuttle rings.
//! 2. **Olympus / OM System RS-27H / RS-28H (`0x07B4:0x0218`)** — 3-pedal transcription switches.
//! 3. **Philips SpeechMike & Foot Controls (`0x0911:*`)** — legal/admin dictation controllers.
//! 4. **Loupedeck Live / Live S / CT (`0x2EC2:*`) & Razer Stream Controller (`0x1532:0x0D06`/`0x0D09`)**.
//! 5. **Kensington Trackballs (`0x047D:*`)** — cross-platform replacement for KensingtonWorks.

pub const VID_CONTOUR: u16 = 0x0B33;
pub const PID_SHUTTLE_XPRESS: u16 = 0x0020;
pub const PID_SHUTTLE_PRO_V2: u16 = 0x0030;

pub const VID_OLYMPUS: u16 = 0x07B4;
pub const PID_OLYMPUS_RS27H: u16 = 0x0218;

pub const VID_PHILIPS_SPEECH: u16 = 0x0911;
pub const PID_PHILIPS_ACC2330: u16 = 0x091A;
pub const PID_PHILIPS_ACC2310: u16 = 0x1844;
pub const PID_PHILIPS_SPEECHMIKE_3: u16 = 0x0C1C;
pub const PID_PHILIPS_SPEECHMIKE_2P: u16 = 0x149A;

pub const VID_LOUPEDECK: u16 = 0x2EC2;
pub const PID_LOUPEDECK_CT_A: u16 = 0x0003;
pub const PID_LOUPEDECK_LIVE: u16 = 0x0004;
pub const PID_LOUPEDECK_LIVE_S: u16 = 0x0006;
pub const PID_LOUPEDECK_CT_B: u16 = 0x0007;

pub const VID_RAZER: u16 = 0x1532;
pub const PID_RAZER_STREAM_CTRL: u16 = 0x0D06;
pub const PID_RAZER_STREAM_CTRL_X: u16 = 0x0D09;

pub const VID_KENSINGTON: u16 = 0x047D;

/// Identified specialized corporate/broadcast/admin USB HID input device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FringeCorpDevice {
    ContourShuttleProV2,
    ContourShuttleXpress,
    OlympusFootPedal,
    PhilipsDictation,
    LoupedeckFamily,
    KensingtonTrackball,
}

impl FringeCorpDevice {
    #[must_use]
    pub const fn from_vid_pid(vid: u16, pid: u16) -> Option<Self> {
        match (vid, pid) {
            (VID_CONTOUR, PID_SHUTTLE_PRO_V2) => Some(Self::ContourShuttleProV2),
            (VID_CONTOUR, PID_SHUTTLE_XPRESS) => Some(Self::ContourShuttleXpress),
            (VID_OLYMPUS, PID_OLYMPUS_RS27H) => Some(Self::OlympusFootPedal),
            (
                VID_PHILIPS_SPEECH,
                PID_PHILIPS_ACC2330
                | PID_PHILIPS_ACC2310
                | PID_PHILIPS_SPEECHMIKE_3
                | PID_PHILIPS_SPEECHMIKE_2P,
            ) => Some(Self::PhilipsDictation),
            (
                VID_LOUPEDECK,
                PID_LOUPEDECK_CT_A | PID_LOUPEDECK_LIVE | PID_LOUPEDECK_LIVE_S | PID_LOUPEDECK_CT_B,
            )
            | (VID_RAZER, PID_RAZER_STREAM_CTRL | PID_RAZER_STREAM_CTRL_X) => {
                Some(Self::LoupedeckFamily)
            }
            (VID_KENSINGTON, 0x1002 | 0x1003 | 0x1005 | 0x1006 | 0x1009 | 0x1020 | 0x2041) => {
                Some(Self::KensingtonTrackball)
            }
            _ => None,
        }
    }
}

/// Decoded Contour ShuttlePRO v2 / ShuttleXpress 5-byte HID input report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContourShuttleReport {
    /// Spring-loaded shuttle ring (`-7..=+7`, `0` = center detent).
    pub shuttle_ring: i8,
    /// Raw 8-bit wrapping jog wheel counter (compute signed delta against prior report).
    pub jog_counter: u8,
    /// 16-bit button bitmask (5 buttons on Xpress, 15 on Pro v2).
    pub buttons: u16,
}

impl ContourShuttleReport {
    #[must_use]
    pub const fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 5 {
            return None;
        }
        let r = raw[0] as i8;
        let ring = if r < -7 { -7 } else if r > 7 { 7 } else { r };
        let jog = raw[1];
        let buttons = u16::from_le_bytes([raw[3], raw[4]]);
        Some(Self {
            shuttle_ring: ring,
            jog_counter: jog,
            buttons,
        })
    }

    /// Compute signed wrapping jog ticks between `prev_counter` and `self.jog_counter`.
    #[must_use]
    pub const fn jog_delta(self, prev_counter: u8) -> i8 {
        self.jog_counter.wrapping_sub(prev_counter) as i8
    }
}

/// Decoded Olympus RS-27H / RS-28H 3-pedal transcription switch report (Consumer HID, bits 17..=19).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OlympusPedalState {
    pub left: bool,
    pub center: bool,
    pub right: bool,
}

impl OlympusPedalState {
    #[must_use]
    pub const fn decode(raw: &[u8]) -> Option<Self> {
        if raw.len() < 4 {
            return None;
        }
        let bits = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        Some(Self {
            left: (bits & (1 << 17)) != 0,
            center: (bits & (1 << 18)) != 0,
            right: (bits & (1 << 19)) != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contour_shuttle_and_olympus_pedal_decode() {
        assert_eq!(
            FringeCorpDevice::from_vid_pid(VID_CONTOUR, PID_SHUTTLE_PRO_V2),
            Some(FringeCorpDevice::ContourShuttleProV2)
        );
        assert_eq!(
            FringeCorpDevice::from_vid_pid(VID_RAZER, PID_RAZER_STREAM_CTRL_X),
            Some(FringeCorpDevice::LoupedeckFamily)
        );
        assert_eq!(
            FringeCorpDevice::from_vid_pid(VID_PHILIPS_SPEECH, PID_PHILIPS_SPEECHMIKE_3),
            Some(FringeCorpDevice::PhilipsDictation)
        );

        let r1 = ContourShuttleReport::decode(&[0xFE, 255, 0x00, 0x05, 0x00]).unwrap();
        assert_eq!(r1.shuttle_ring, -2);
        assert_eq!(r1.buttons, 0x0005);
        let r2 = ContourShuttleReport::decode(&[0x03, 1, 0x00, 0x00, 0x00]).unwrap();
        assert_eq!(r2.jog_delta(r1.jog_counter), 2);

        let word = (1u32 << 17) | (1u32 << 19);
        let ped = OlympusPedalState::decode(&word.to_le_bytes()).unwrap();
        assert!(ped.left && !ped.center && ped.right);
    }
}
