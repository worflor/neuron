// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! USB-IF HID Point-of-Sale (POS) Barcode / QR Scanner protocol (`Usage Page 0x8C`, `Usage 0x02`).
//!
//! Replaces keyboard-wedge hijack setups on enterprise Zebra/Symbol (`0x05E0`), Honeywell (`0x0C2E`),
//! Youjie (`0x23D0`), and Datalogic (`0x05F9`) scanners so asset tags, badges, and QR codes route
//! directly into Neuron's `Trigger -> Action` spine without typing into the focused text box.

pub const PAGE_POS_SCANNER: u16 = 0x008C;
pub const USAGE_POS_BARCODE_SCANNER: u16 = 0x0002;
pub const USAGE_POS_SCANNED_DATA_REPORT: u16 = 0x0012;
pub const USAGE_POS_TRIGGER_REPORT: u16 = 0x0014;
pub const USAGE_POS_STATUS_REPORT: u16 = 0x0015;
pub const USAGE_POS_GOOD_READ_LED: u16 = 0x007D;
pub const USAGE_POS_SYMBOLOGY_ID_1: u16 = 0x00FB;
pub const USAGE_POS_SYMBOLOGY_ID_2: u16 = 0x00FC;
pub const USAGE_POS_SYMBOLOGY_ID_3: u16 = 0x00FD;
pub const USAGE_POS_DECODED_DATA: u16 = 0x00FE;
pub const USAGE_POS_DECODE_CONTINUED: u16 = 0x00FF;

pub const VID_ZEBRA_SYMBOL: u16 = 0x05E0;
pub const VID_HONEYWELL: u16 = 0x0C2E;
pub const VID_YOUJIE: u16 = 0x23D0;
pub const VID_DATALOGIC: u16 = 0x05F9;

/// Honeywell / Youjie Feature Report `0xFE` payload to enable HID POS barcode streaming.
pub const HONEYWELL_ENABLE_STREAM_FEATURE: [u8; 2] = [0xFE, 0x01];

/// Trigger Report (`Report ID 0x04`) bit flags per USB-IF `pos1_03.pdf`.
pub const TRIGGER_POWER_ON_RESET: u8 = 1 << 0;
pub const TRIGGER_PREVENT_READ: u8 = 1 << 1;
pub const TRIGGER_INITIATE_READ: u8 = 1 << 2;
pub const TRIGGER_COMMIT_NVM: u8 = 1 << 3;
pub const TRIGGER_SET_DEFAULTS: u8 = 1 << 4;
pub const TRIGGER_BEEP_ERROR: u8 = 1 << 5;
pub const TRIGGER_BEEP_GOOD_READ: u8 = 1 << 6;
pub const TRIGGER_BEEP_NOT_ON_FILE: u8 = 1 << 7;

/// Encode a canonical 2-byte USB-IF POS Trigger Output Report (`Report ID = 0x04`).
#[must_use]
pub const fn encode_pos_trigger_report(flags: u8) -> [u8; 2] {
    [0x04, flags]
}

/// Decoded single barcode / QR scan event emitted once continuation finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarcodeScanEvent {
    pub aim_id: [u8; 3],
    pub symbology_byte: Option<u8>,
    pub text: String,
}

/// Reassembles single- or multi-packet HID POS Input reports (`Report ID 0x02`).
///
/// Supports both:
/// - **Canonical USB-IF `pos1_03.pdf` 55-byte layout** (3B AIM ID, 50B data, 1B continued flag)
/// - **Honeywell / Youjie 64-byte vendor HID POS layout** (`data[0]`=len, optional `]` AIM ID,
///   `data[60]`=symbology byte, `data[62]`=continuation flag)
#[derive(Debug, Default)]
pub struct PosScanAssembler {
    buf: Vec<u8>,
    aim_id: [u8; 3],
    symbology_byte: Option<u8>,
}

impl PosScanAssembler {
    /// Feed a raw HID Input report (`Report ID 0x02` optional or already stripped).
    /// Returns `Some(BarcodeScanEvent)` when the final packet of a scan arrives.
    pub fn push_report(&mut self, raw: &[u8]) -> Option<BarcodeScanEvent> {
        let data = if raw.first().copied() == Some(0x02) && (raw.len() == 55 || raw.len() == 64 || raw.len() == 65) {
            &raw[1..]
        } else {
            raw
        };

        if data.len() >= 63 {
            // Honeywell / Youjie 64-byte vendor HID POS layout
            let n = data[0] as usize;
            let aim_off: usize = if data.get(1) == Some(&b']') {
                self.aim_id = [data[1], data.get(2).copied().unwrap_or(0), data.get(3).copied().unwrap_or(0)];
                4
            } else if data.get(2) == Some(&b']') {
                self.aim_id = [data[2], data.get(3).copied().unwrap_or(0), data.get(4).copied().unwrap_or(0)];
                5
            } else {
                1
            };
            let end = aim_off.saturating_add(n).min(data.len().saturating_sub(4));
            if let Some(chunk) = data.get(aim_off..end) {
                self.buf.extend_from_slice(chunk);
            }
            self.symbology_byte = data.get(60).copied();
            let continued = data.get(62).copied().unwrap_or(0) != 0;
            if continued {
                return None;
            }
            return Some(self.finish());
        }

        if data.len() == 54 {
            // Canonical USB-IF pos1_03.pdf 55-byte report (minus Report ID)
            if self.buf.is_empty() {
                self.aim_id = [data[0], data[1], data[2]];
            }
            let chunk = &data[3..53];
            let trimmed_len = chunk.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            self.buf.extend_from_slice(&chunk[..trimmed_len]);
            let continued = (data[53] & 0x01) != 0;
            if continued {
                return None;
            }
            return Some(self.finish());
        }

        None
    }

    fn finish(&mut self) -> BarcodeScanEvent {
        while matches!(self.buf.last(), Some(b'\r' | b'\n' | 0)) {
            self.buf.pop();
        }
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        let event = BarcodeScanEvent {
            aim_id: self.aim_id,
            symbology_byte: self.symbology_byte,
            text,
        };
        self.buf.clear();
        self.aim_id = [0; 3];
        self.symbology_byte = None;
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_scanner_decodes_canonical_55b_and_honeywell_64b_multipart() {
        // 1. Canonical 55-byte USB-IF pos1_03.pdf report
        let mut r = [0u8; 55];
        r[0] = 0x02;
        r[1..4].copy_from_slice(b"]Q1");
        r[4..13].copy_from_slice(b"NEURON-42");
        let mut asm = PosScanAssembler::default();
        let ev = asm.push_report(&r).unwrap();
        assert_eq!(&ev.aim_id, b"]Q1");
        assert_eq!(ev.text, "NEURON-42");

        // 2. Honeywell 64-byte vendor multi-part report (Report ID 0x02 + 64B payload = 65B)
        let mut h1 = [0u8; 65];
        h1[0] = 0x02;
        h1[1] = 4; // data[0] = 4 bytes
        h1[2..5].copy_from_slice(b"]C0");
        h1[5..9].copy_from_slice(b"ABC-");
        h1[61] = 0x6A; // Code 128
        h1[63] = 1; // continued
        assert!(asm.push_report(&h1).is_none());

        let mut h2 = [0u8; 65];
        h2[0] = 0x02;
        h2[1] = 4;
        h2[2..6].copy_from_slice(b"123\r");
        h2[61] = 0x6A;
        h2[63] = 0; // final
        let ev2 = asm.push_report(&h2).unwrap();
        assert_eq!(ev2.text, "ABC-123");
        assert_eq!(ev2.symbology_byte, Some(0x6A));
        assert_eq!(encode_pos_trigger_report(TRIGGER_BEEP_GOOD_READ), [0x04, 0x40]);
    }
}
