// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! USB-IF HID Point-of-Sale (POS) Barcode / QR Scanner protocol (`Usage Page 0x8C`, `Usage 0x02`).
//!
//! Replaces keyboard-wedge hijack setups on enterprise Zebra/Symbol (`0x05E0`), Honeywell (`0x0C2E`),
//! Youjie (`0x23D0`), and Datalogic (`0x05F9`) scanners so asset tags, badges, and QR codes route
//! directly into Neuron's `Trigger -> Action` spine without typing into the focused text box.
//!
//! **Security hardening:**
//! - Hard caps on reassembly buffer (`MAX_SCAN_BYTES = 4096`), packet count (`128`), and incomplete-scan
//!   idle timeout (`DEFAULT_SCAN_TIMEOUT_MS = 1500` ms) prevent OOM DoS and stale-fragment concatenation.
//! - `aim_id` & `symbology_byte` latch strictly on the first packet (blocks mid-scan AIM spoofing).
//! - Decoded payloads are wrapped in [`UntrustedScanPayload`] and reject invalid UTF-8, embedded
//!   ASCII control/ESC/ANSI sequences, and Unicode bidirectional override characters.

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

/// Hard memory cap on reassembled barcode/QR scan bytes (prevents stuck-continuation OOM DoS).
pub const MAX_SCAN_BYTES: usize = 4096;

/// Hard cap on multi-packet continuation frames per scan.
pub const MAX_SCAN_PACKETS: usize = 128;

/// Default incomplete-scan timeout in milliseconds (drops stalled partial scans before next scan).
pub const DEFAULT_SCAN_TIMEOUT_MS: u64 = 1500;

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

/// Sanitized, explicitly untrusted barcode/QR scan payload.
/// Never pass directly into a shell interpreter; use argv-only APIs or structured lookup tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UntrustedScanPayload(String);

impl UntrustedScanPayload {
    /// Validate strict UTF-8 and reject embedded ASCII control chars (`0x00..=0x1F`, `0x7F`,
    /// including `ESC`/ANSI escapes) and Unicode bidi override spoofing characters.
    #[must_use]
    pub fn try_from_bytes(raw: &[u8]) -> Option<Self> {
        let s = std::str::from_utf8(raw).ok()?;
        for ch in s.chars() {
            let code = ch as u32;
            if code <= 0x1F || code == 0x7F {
                return None;
            }
            if matches!(code, 0x202A..=0x202E | 0x2066..=0x2069) {
                return None;
            }
        }
        Some(Self(s.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Decoded single barcode / QR scan event emitted once continuation finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BarcodeScanEvent {
    pub aim_id: [u8; 3],
    pub symbology_byte: Option<u8>,
    pub payload: UntrustedScanPayload,
}

/// Reassembles single- or multi-packet HID POS Input reports (`Report ID 0x02`).
#[derive(Debug)]
pub struct PosScanAssembler {
    buf: Vec<u8>,
    packets: usize,
    last_packet_ms: Option<u64>,
    timeout_ms: u64,
    aim_id: [u8; 3],
    symbology_byte: Option<u8>,
}

impl Default for PosScanAssembler {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            packets: 0,
            last_packet_ms: None,
            timeout_ms: DEFAULT_SCAN_TIMEOUT_MS,
            aim_id: [0; 3],
            symbology_byte: None,
        }
    }
}

impl PosScanAssembler {
    fn reset(&mut self) {
        self.buf.clear();
        self.packets = 0;
        self.last_packet_ms = None;
        self.aim_id = [0; 3];
        self.symbology_byte = None;
    }

    /// Feed a raw HID Input report with a monotonic timestamp (`now_ms`).
    /// Drops any incomplete prior scan that stalled longer than `timeout_ms`.
    pub fn push_report_at(&mut self, raw: &[u8], now_ms: u64) -> Option<BarcodeScanEvent> {
        if let Some(prev) = self.last_packet_ms {
            if now_ms < prev || now_ms - prev > self.timeout_ms {
                self.reset();
            }
        }
        let data = if raw.first().copied() == Some(0x02) && (raw.len() == 55 || raw.len() == 65) {
            &raw[1..]
        } else {
            raw
        };
        if data.len() != 54 && data.len() < 63 {
            return None;
        }
        self.last_packet_ms = Some(now_ms);
        self.push_report(raw)
    }

    /// Feed a raw HID Input report (`Report ID 0x02` optional or already stripped).
    /// Returns `Some(BarcodeScanEvent)` when the final packet arrives and passes sanitization.
    pub fn push_report(&mut self, raw: &[u8]) -> Option<BarcodeScanEvent> {
        // Only strip leading Report ID 0x02 on exact 55B (canonical) or 65B (Honeywell+ID) wire frames;
        // never strip on 64B payloads where data[0] == 2 is a valid 2-byte barcode length!
        let data = if raw.first().copied() == Some(0x02) && (raw.len() == 55 || raw.len() == 65) {
            &raw[1..]
        } else {
            raw
        };
        if data.len() != 54 && data.len() < 63 {
            return None;
        }

        self.packets += 1;
        if self.packets > MAX_SCAN_PACKETS {
            self.reset();
            return None;
        }

        if data.len() >= 63 {
            // Honeywell / Youjie 64-byte vendor HID POS layout
            let n = data[0] as usize;
            let first_packet = self.buf.is_empty();
            let aim_off: usize = if first_packet && data.get(1) == Some(&b']') {
                self.aim_id = [
                    data[1],
                    data.get(2).copied().unwrap_or(0),
                    data.get(3).copied().unwrap_or(0),
                ];
                4
            } else {
                1
            };
            let max_end = data.len().saturating_sub(4).min(57);
            // Honeywell/Youjie 64B HID POS reports include the 3-byte AIM prefix (`]C1`, etc.)
            // in byte 0's length `n` when `aim_off == 4` and the remaining bytes after `4 + (n - 3)`
            // are zero-padded. Distinguish inclusive vs exclusive `n` so we never copy 3 trailing
            // zero/padding bytes into the decoded barcode.
            let payload_len = if aim_off == 4 && n >= 3 {
                let excl_end = aim_off.saturating_add(n);
                let incl_end = aim_off + (n - 3);
                if excl_end > max_end
                    || data
                        .get(incl_end..excl_end.min(max_end))
                        .is_some_and(|tail| !tail.is_empty() && tail.iter().all(|&b| b == 0))
                {
                    n - 3
                } else {
                    n
                }
            } else {
                n
            };
            let Some(end) = aim_off.checked_add(payload_len) else {
                self.reset();
                return None;
            };
            if end > max_end || self.buf.len().saturating_add(payload_len) > MAX_SCAN_BYTES {
                self.reset();
                return None;
            }
            self.buf.extend_from_slice(&data[aim_off..end]);
            if first_packet {
                self.symbology_byte = data.get(60).copied();
            }
            let continued = data.get(62).copied().unwrap_or(0) != 0;
            if continued {
                return None;
            }
            return self.finish();
        }

        if data.len() == 54 {
            // Canonical USB-IF pos1_03.pdf 55-byte report (minus Report ID)
            if self.buf.is_empty() {
                self.aim_id = [data[0], data[1], data[2]];
            }
            let chunk = &data[3..53];
            let trimmed_len = chunk.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            if self.buf.len().saturating_add(trimmed_len) > MAX_SCAN_BYTES {
                self.reset();
                return None;
            }
            self.buf.extend_from_slice(&chunk[..trimmed_len]);
            let continued = (data[53] & 0x01) != 0;
            if continued {
                return None;
            }
            return self.finish();
        }

        None
    }

    fn finish(&mut self) -> Option<BarcodeScanEvent> {
        while matches!(self.buf.last(), Some(b'\r' | b'\n' | 0)) {
            self.buf.pop();
        }
        let payload = UntrustedScanPayload::try_from_bytes(&self.buf);
        let event = payload.map(|p| BarcodeScanEvent {
            aim_id: self.aim_id,
            symbology_byte: self.symbology_byte,
            payload: p,
        });
        self.reset();
        event
    }
}


/// Live [`CapabilityBackend`] for USB-IF HID POS Barcode / QR scanners (`Page 0x8C / 0x02`).
pub struct PosScannerBackend {
    pub name: Option<String>,
    transport: Box<dyn crate::transport::Transport>,
    reassembler: std::cell::RefCell<PosScanAssembler>,
}

impl PosScannerBackend {
    #[must_use]
    pub fn new(name: Option<String>, transport: Box<dyn crate::transport::Transport>) -> Self {
        Self {
            name,
            transport,
            reassembler: std::cell::RefCell::new(PosScanAssembler::default()),
        }
    }

    /// Poll one HID POS packet from the scanner and return a completed [`BarcodeScanEvent`] when
    /// the final packet of a scan arrives.
    pub fn poll_scan(&self, timeout_ms: u32) -> anyhow::Result<Option<BarcodeScanEvent>> {
        let mut buf = [0u8; 65];
        let n = self.transport.read_input(&mut buf, timeout_ms)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(self.reassembler.borrow_mut().push_report(&buf[..n]))
    }
}

impl crate::facet::CapabilityBackend for PosScannerBackend {
    fn describe(&self) -> crate::facet::HardwareDescriptor {
        crate::facet::HardwareDescriptor {
            dialect: "hid-pos-scanner",
            name: self.name.clone(),
            capabilities: vec!["pos-barcode-scan"],
            zones: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pos_scanner_decodes_canonical_55b_and_honeywell_64b_multipart() {
        let mut r = [0u8; 55];
        r[0] = 0x02;
        r[1..4].copy_from_slice(b"]Q1");
        r[4..13].copy_from_slice(b"NEURON-42");
        let mut asm = PosScanAssembler::default();
        let ev = asm.push_report(&r).unwrap();
        assert_eq!(&ev.aim_id, b"]Q1");
        assert_eq!(ev.payload.as_str(), "NEURON-42");

        let mut h1 = [0u8; 65];
        h1[0] = 0x02;
        h1[1] = 4;
        h1[2..5].copy_from_slice(b"]C0");
        h1[5..9].copy_from_slice(b"ABC-");
        h1[61] = 0x6A;
        h1[63] = 1;
        assert!(asm.push_report_at(&h1, 1000).is_none());

        let mut h2 = [0u8; 65];
        h2[0] = 0x02;
        h2[1] = 4;
        h2[2..6].copy_from_slice(b"123\r");
        h2[61] = 0x99;
        h2[63] = 0;
        let ev2 = asm.push_report_at(&h2, 1100).unwrap();
        assert_eq!(ev2.payload.as_str(), "ABC-123");
        assert_eq!(ev2.symbology_byte, Some(0x6A));
        assert_eq!(encode_pos_trigger_report(TRIGGER_BEEP_GOOD_READ), [0x04, 0x40]);
    }

    #[test]
    fn pos_scanner_drops_stalled_partial_scan_on_timeout_and_rejects_injection() {
        let mut asm = PosScanAssembler::default();
        let mut stale = [0u8; 55];
        stale[0] = 0x02;
        stale[1..4].copy_from_slice(b"]Q1");
        stale[4..9].copy_from_slice(b"STALE");
        stale[54] = 1; // continued
        assert!(asm.push_report_at(&stale, 1000).is_none());

        // 5 seconds later (> 1500ms timeout), a fresh scan arrives -> STALE must be discarded!
        let mut fresh = [0u8; 55];
        fresh[0] = 0x02;
        fresh[1..4].copy_from_slice(b"]Q1");
        fresh[4..9].copy_from_slice(b"FRESH");
        let ev = asm.push_report_at(&fresh, 6000).unwrap();
        assert_eq!(ev.payload.as_str(), "FRESH");

        // ANSI escape & RLO bidi spoofing rejected
        let mut bad = [0u8; 55];
        bad[0] = 0x02;
        bad[1..4].copy_from_slice(b"]Q1");
        bad[4..13].copy_from_slice(b"\x1b]52;c;ab");
        assert!(asm.push_report(&bad).is_none());
        assert!(UntrustedScanPayload::try_from_bytes("safe\u{202E}exe".as_bytes()).is_none());
    }
}
