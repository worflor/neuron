// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! A minimal RFC 6455 WebSocket client — just enough to speak obs-websocket,
//! hand-rolled so [`neuron-host`](crate) stays zero-dep. Text frames only
//! (obs-websocket is all JSON text), plus the control frames a compliant
//! client must answer (ping→pong, close). Client→server frames are masked as
//! the RFC requires; server→client frames are not.
//!
//! The framing math (mask XOR, the 3-way length encoding) is pure and
//! unit-tested below. The socket handshake + read loop are thin I/O.
//!
//! Read discipline (why there's no partial-frame loss): [`WsStream::poll`]
//! applies the idle timeout to the FIRST header byte ONLY — once a byte of a
//! frame has arrived, the rest is read blocking. So a timeout can only ever
//! land at a frame boundary, and the caller can safely interleave sends
//! between polls on the one owning thread (no second thread, no write races).

use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

const MAX_FRAME: usize = 16 << 20; // 16 MiB — obs frames are tiny; this is a hostile-length guard.

/// What a poll surfaced.
#[derive(Debug)]
pub enum WsIn {
    /// A complete text message.
    Text(String),
    /// The idle timeout elapsed at a frame boundary — caller may send now.
    Idle,
    /// The peer closed, or the socket died. Reconnect.
    Closed,
}

pub struct WsStream {
    sock: TcpStream,
    mask_pool: [u8; 256],
    mask_pos: usize,
    /// Bytes of a message whose fragments are still arriving (see [`WsStream::poll`]). Empty
    /// between messages; a control frame may legally arrive mid-message and leaves it untouched.
    partial: Vec<u8>,
    msg_deadline: Option<Instant>,
    fragments_seen: usize,
    last_read_timeout: Option<Duration>,
}

impl WsStream {
    /// Connect and perform the RFC 6455 upgrade handshake to `host` at `path`
    /// (obs-websocket lives at `/`), verifying `HTTP/1.1 101`, `Upgrade: websocket`,
    /// and the RFC 6455 `Sec-WebSocket-Accept` hash derived from our OS-CSPRNG nonce.
    pub fn connect(addr: &str, host: &str, path: &str) -> io::Result<WsStream> {
        let never_stop = std::sync::atomic::AtomicBool::new(false);
        Self::connect_interruptible(addr, host, path, &never_stop)
    }

    pub fn connect_interruptible(
        addr: &str,
        host: &str,
        path: &str,
        stop: &std::sync::atomic::AtomicBool,
    ) -> io::Result<WsStream> {
        if !path.starts_with('/')
            || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
            || host.is_empty()
            || host.bytes().any(|b| b < 0x21 || b == 0x7f)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid websocket host or path",
            ));
        }
        // Bound the CONNECT itself, not just the post-connect I/O. Address resolution uses the
        // interruptible DNS helper so slow hostnames never wedge ObsConnection::drop.
        let sockaddr = crate::net::resolve_addrs_interruptible(addr, stop)
            .map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?
            .into_iter()
            .next()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "obs address resolved to nothing"))?;
        let mut sock = TcpStream::connect_timeout(&sockaddr, Duration::from_millis(750))?;
        sock.set_nodelay(true).ok();
        // Bound both directions before doing any I/O: the owning thread (`obs_run`) only
        // rechecks its stop flag BETWEEN top-level calls, so a handshake that stalls — the peer
        // accepted the TCP connection but never sends a byte, or the write below meets a full
        // send buffer with nobody reading — must not block this call forever. 750ms per read/
        // write call is generous for a local obs-websocket peer; the write timeout persists for
        // the whole connection (later frame sends reuse it), while the read timeout is
        // overwritten per-call by `poll` below.
        let mut last_read_timeout = sock
            .set_read_timeout(Some(Duration::from_millis(750)))
            .ok()
            .map(|()| Duration::from_millis(750));
        sock.set_write_timeout(Some(Duration::from_millis(750))).ok();
        // RFC 6455 Section 4.1 requires a 16-byte unpredictable nonce from OS CSPRNG.
        let nonce = os_random_16()?;
        let key = crate::crypto::base64(&nonce);
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        sock.write_all(req.as_bytes())?;

        // Read response headers up to the blank line.
        let hs_start = Instant::now();
        let hs_deadline = hs_start + Duration::from_millis(750);
        if last_read_timeout != Some(Duration::from_millis(750)) {
            last_read_timeout = sock
                .set_read_timeout(Some(Duration::from_millis(750)))
                .ok()
                .map(|()| Duration::from_millis(750));
        }
        let mut last_timeout_update = hs_start;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            let now = Instant::now();
            let Some(rem) = hs_deadline.checked_duration_since(now) else {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "websocket handshake exceeded total wall-clock deadline",
                ));
            };
            if now.saturating_duration_since(last_timeout_update) >= Duration::from_millis(15) {
                let want = rem.max(Duration::from_millis(1));
                last_read_timeout = sock.set_read_timeout(Some(want)).ok().map(|()| want);
                last_timeout_update = now;
            }
            let n = match sock.read(&mut b) {
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Err(io::Error::new(ErrorKind::UnexpectedEof, "eof during handshake"));
            }
            head.push(b[0]);
            if head.len() > 8192 {
                return Err(io::Error::new(ErrorKind::InvalidData, "handshake headers too long"));
            }
        }
        let head = String::from_utf8_lossy(&head);
        let lower = head.to_ascii_lowercase();
        let expected_accept = crate::crypto::ws_accept_key(&key);
        let accept_ok = head.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("sec-websocket-accept")
                    && v.trim() == expected_accept
            })
        });
        let upgrade_ok = head.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("upgrade")
                    && v.trim().eq_ignore_ascii_case("websocket")
            })
        });
        let connection_ok = head.lines().any(|l| {
            l.split_once(':').is_some_and(|(k, v)| {
                k.trim().eq_ignore_ascii_case("connection")
                    && v.split(',').any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            })
        });
        let status_line = lower.lines().next().unwrap_or("");
        let status_ok = status_line == "http/1.1 101" || status_line.starts_with("http/1.1 101 ");
        let ok = status_ok && upgrade_ok && connection_ok && accept_ok;
        if !ok {
            return Err(io::Error::new(
                ErrorKind::ConnectionRefused,
                "not a websocket upgrade (is this obs-websocket?)",
            ));
        }
        let mut mask_pool = [0u8; 256];
        os_random_fill(&mut mask_pool)?;
        Ok(WsStream {
            sock,
            mask_pool,
            mask_pos: 0,
            partial: Vec::new(),
            msg_deadline: None,
            fragments_seen: 0,
            last_read_timeout,
        })
    }

    /// Send one text message as a single masked frame.
    /// Draw 4 cryptographically unpredictable RFC 6455 masking bytes from a 256-byte
    /// OS CSPRNG buffer (refilled from `/dev/urandom` or `BCryptGenRandom` once every 64 frames).
    fn next_mask(&mut self) -> io::Result<u32> {
        if self.mask_pos + 4 > self.mask_pool.len() {
            os_random_fill(&mut self.mask_pool)?;
            self.mask_pos = 0;
        }
        let i = self.mask_pos;
        self.mask_pos += 4;
        Ok(u32::from_le_bytes([
            self.mask_pool[i],
            self.mask_pool[i + 1],
            self.mask_pool[i + 2],
            self.mask_pool[i + 3],
        ]))
    }

    pub fn send_text(&mut self, text: &str) -> io::Result<()> {
        let mask = self.next_mask()?;
        let frame = encode_text_frame(text.as_bytes(), mask);
        self.sock.write_all(&frame)
    }

    /// Read the next text message, waiting at most `idle` for the FIRST byte and bounding
    /// partial-frame completion so a stalled peer cannot hold the owning thread indefinitely.
    /// Answers ping frames internally (pong) and keeps reading; returns [`WsIn::Idle`] only at a
    /// clean frame boundary so sends can be interleaved.
    pub fn poll(&mut self, idle: Duration) -> io::Result<WsIn> {
        // Each frame must complete within `frame_budget` of its first byte; a fragmented message
        // gets a longer whole-message budget. Control frames at a boundary arm neither.
        const MAX_FRAGMENTS_PER_MSG: usize = 256;
        const MAX_CONTROL_FRAMES_PER_POLL: usize = 16;
        let frame_budget = idle.max(Duration::from_millis(50));
        let mut control_frames_seen: usize = 0;
        loop {
            let wait = match self.msg_deadline {
                Some(deadline) => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                        return Err(io::Error::new(ErrorKind::TimedOut, "incomplete websocket message"));
                    }
                    rem
                }
                None => idle,
            };
            if self.should_update_read_timeout(wait) {
                self.sock.set_read_timeout(Some(wait))?;
                self.last_read_timeout = Some(wait);
            }
            let mut b0 = [0u8; 1];
            match self.sock.read(&mut b0) {
                Ok(0) => {
                    self.reset_partial();
                    return Ok(WsIn::Closed);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::BrokenPipe
                    ) =>
                {
                    self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                    return Ok(WsIn::Closed);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.msg_deadline.is_some() {
                        self.partial.clear();
                        self.fragments_seen = 0;
                        self.msg_deadline = None;
                        return Err(io::Error::new(ErrorKind::TimedOut, "incomplete websocket message"));
                    }
                    return Ok(WsIn::Idle);
                }
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            // A frame has started — bound completion so a stalled or trickling peer fails with
            // TimedOut instead of hanging poll() indefinitely.
            let frame_deadline = Instant::now() + frame_budget;
            let fin_op = b0[0];
            if fin_op & 0x70 != 0 {
                self.reset_partial();
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "RFC 6455 §5.2 forbids non-zero RSV bits without negotiated extensions",
                ));
            }
            let fin = fin_op & 0x80 != 0;
            let opcode = fin_op & 0x0f;
            let is_control = (opcode & 0x08) != 0;
            let mut b1 = [0u8; 1];
            self.read_exact_until(&mut b1, frame_deadline)?;
            let masked = b1[0] & 0x80 != 0;
            if masked {
                self.reset_partial();
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "RFC 6455 §5.1 forbids masked server-to-client frames",
                ));
            }
            let len = self.read_len((b1[0] & 0x7f) as usize, frame_deadline)?;
            if is_control {
                if !fin || len > 125 {
                    self.reset_partial();
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "RFC 6455 §5.5 requires control frames to have FIN=1 and len <= 125",
                    ));
                }
                control_frames_seen += 1;
                if control_frames_seen > MAX_CONTROL_FRAMES_PER_POLL {
                    self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "too many WebSocket control frames in a single poll",
                    ));
                }
            } else if opcode == 0x0 || (opcode == 0x1 && !fin) {
                self.fragments_seen += 1;
                if self.fragments_seen > MAX_FRAGMENTS_PER_MSG {
                    self.reset_partial();
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "too many WebSocket fragments in a single message",
                    ));
                }
            }
            if len > MAX_FRAME {
                self.partial.clear(); self.fragments_seen = 0; self.msg_deadline = None; return Err(io::Error::new(ErrorKind::InvalidData, "frame too large"));
            }
            // Incremental chunked allocation prevents a stalled peer from pinning MAX_FRAME upfront.
            let mut payload = Vec::with_capacity(len.min(64 * 1024));
            let mut remaining = len;
            let mut scratch = [0u8; 8192];
            while remaining > 0 {
                let want = remaining.min(scratch.len());
                self.read_exact_until(&mut scratch[..want], frame_deadline)?;
                payload.extend_from_slice(&scratch[..want]);
                remaining -= want;
            }
            match opcode {
                0x1 | 0x0 => {
                    if opcode == 0x1 && self.msg_deadline.is_some() {
                        // a new data frame while a message is still open: the peer broke framing.
                        self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "interleaved data frame inside a fragmented message",
                        ));
                    }
                    if opcode == 0x0 && self.msg_deadline.is_none() {
                        // A continuation frame with nothing to continue is a framing violation
                        // (RFC 6455 §5.4) whether or not FIN is set — a lone FIN+continuation
                        // would otherwise be returned as a complete message assembled out of
                        // thin air, which is precisely what this guard exists to prevent.
                        self.reset_partial();
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "continuation frame with no message to continue",
                        ));
                    }
                    self.partial.extend_from_slice(&payload);
                    if self.partial.len() > MAX_FRAME {
                        self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "fragmented message too large",
                        ));
                    }
                    if fin {
                        let msg = std::str::from_utf8(&self.partial)
                            .map(str::to_owned)
                            .map_err(|_| {
                                io::Error::new(
                                    ErrorKind::InvalidData,
                                    "RFC 6455 §5.6 requires valid UTF-8 in text frames",
                                )
                            });
                        self.reset_partial();
                        return Ok(WsIn::Text(msg?));
                    }
                    // more fragments to come — keep reading, within the message budget.
                    self.msg_deadline.get_or_insert_with(|| Instant::now() + frame_budget.saturating_mul(10));
                }
                0x2 => {
                    // A BINARY data frame is a data frame: opening one while a text message is
                    // still being assembled breaks framing exactly like an interleaved text frame
                    // (RFC 6455 §5.4), so it gets the same refusal rather than being skipped —
                    // skipping it would leave `partial` open and splice the next continuation
                    // onto a message the peer considers finished. Outside a fragmented message a
                    // binary frame is simply not text: obs sends none, and guessing at an
                    // encoding would be worse than ignoring it.
                    if self.msg_deadline.is_some() {
                        self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "binary frame inside a fragmented text message",
                        ));
                    }
                }
                0x8 => {
                    // close: drop any half-assembled message with it. The caller reconnects with a
                    // fresh WsStream, so this can't leak across sessions today — but leaving bytes
                    // in `partial` would make a future reuse of the struct splice a dead session's
                    // fragment onto the next message.
                    self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                    return Ok(WsIn::Closed);
                }
                0x9 => {
                    // ping → pong (echo payload). Then loop for the next frame. Deliberately does
                    // NOT touch `partial`: a control frame between fragments is legal.
                    let mask = self.next_mask()?;
                    let pong = encode_frame(0xA, &payload, mask);
                    self.sock.write_all(&pong)?;
                }
                // pong (0xA): legal unsolicited control frame; keep reading.
                0xA => {}
                // RFC 6455 §5.2 forbids reserved data/control opcodes (0x3..=0x7, 0xB..=0xF).
                _ => {
                    self.reset_partial();
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("reserved WebSocket opcode 0x{opcode:x}"),
                    ));
                }
            }
        }
    }

    fn should_update_read_timeout(&self, want: Duration) -> bool {
        const GRANULARITY: Duration = Duration::from_millis(15);
        match self.last_read_timeout {
            None => true,
            Some(prev) => {
                let diff = prev.abs_diff(want);
                diff >= GRANULARITY || (want <= GRANULARITY && prev > GRANULARITY)
            }
        }
    }

    fn reset_partial(&mut self) {
        self.partial.clear();
        self.fragments_seen = 0;
        self.msg_deadline = None;
    }

    fn read_exact_until(&mut self, mut buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        while !buf.is_empty() {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                return Err(io::Error::new(ErrorKind::TimedOut, "incomplete websocket frame"));
            }
            if self.should_update_read_timeout(rem) {
                self.sock.set_read_timeout(Some(rem))?;
                self.last_read_timeout = Some(rem);
            }
            match self.sock.read(buf) {
                Ok(0) => {
                    self.reset_partial();
                    return Err(io::Error::new(ErrorKind::UnexpectedEof, "eof mid-frame"));
                }
                Ok(n) => buf = &mut buf[n..],
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    self.partial.clear();
                    self.fragments_seen = 0;
                    self.msg_deadline = None;
                    return Err(io::Error::new(ErrorKind::TimedOut, "incomplete websocket frame"));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_len(&mut self, first: usize, deadline: Instant) -> io::Result<usize> {
        match first {
            126 => {
                let mut b = [0u8; 2];
                self.read_exact_until(&mut b, deadline)?;
                let v = u16::from_be_bytes(b) as usize;
                if v < 126 {
                    return Err(io::Error::new(ErrorKind::InvalidData, "non-minimal ws 16-bit length"));
                }
                Ok(v)
            }
            127 => {
                let mut b = [0u8; 8];
                self.read_exact_until(&mut b, deadline)?;
                let raw = u64::from_be_bytes(b);
                let len = decode_len64(raw)?;
                if u16::try_from(raw).is_ok() {
                    return Err(io::Error::new(ErrorKind::InvalidData, "non-minimal ws 64-bit length"));
                }
                Ok(len)
            }
            n => Ok(n),
        }
    }
}

fn decode_len64(raw: u64) -> io::Result<usize> {
    if raw > i64::MAX as u64 {
        return Err(io::Error::new(ErrorKind::InvalidData, "frame length MSB set"));
    }
    usize::try_from(raw).map_err(|_| io::Error::new(ErrorKind::InvalidData, "frame too large"))
}

/// Fill `out` with cryptographically secure random bytes from the OS CSPRNG
/// (`/dev/urandom` on Unix, `BCryptGenRandom` on Windows). Fails closed on OS RNG error.
fn os_random_fill(out: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut f = std::fs::File::open("/dev/urandom")?;
        f.read_exact(out)
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut core::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        for chunk in out.chunks_mut(u32::MAX as usize) {
            // SAFETY: `chunk` is a valid mutable byte slice of length `<= u32::MAX`.
            let status = unsafe {
                BCryptGenRandom(
                    core::ptr::null_mut(),
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status != 0 {
                return Err(io::Error::other(format!(
                    "BCryptGenRandom failed with NTSTATUS {status:#x}"
                )));
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = out;
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "no OS CSPRNG available on this target",
        ))
    }
}

fn os_random_16() -> io::Result<[u8; 16]> {
    let mut out = [0u8; 16];
    os_random_fill(&mut out)?;
    Ok(out)
}

fn encode_text_frame(payload: &[u8], mask: u32) -> Vec<u8> {
    encode_frame(0x1, payload, mask)
}

/// A single FIN client frame with opcode `op`, masked (the RFC requires all
/// client→server frames be masked).
fn encode_frame(op: u8, payload: &[u8], mask: u32) -> Vec<u8> {
    let m = mask.to_be_bytes();
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | op); // FIN + opcode
    let n = payload.len();
    if n < 126 {
        out.push(0x80 | n as u8);
    } else if u16::try_from(n).is_ok() {
        out.push(0x80 | 0x7e);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        out.push(0x80 | 0x7f);
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.extend_from_slice(&m);
    let start = out.len();
    out.extend_from_slice(payload);
    let mask64 = u64::from_ne_bytes([m[0], m[1], m[2], m[3], m[0], m[1], m[2], m[3]]);
    let body = &mut out[start..];
    let mut chunks = body.chunks_exact_mut(8);
    for chunk in &mut chunks {
        let word = u64::from_ne_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        chunk.copy_from_slice(&(word ^ mask64).to_ne_bytes());
    }
    for (i, b) in chunks.into_remainder().iter_mut().enumerate() {
        *b ^= m[i & 3];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unmask a client frame the way a server would, to prove our masking is
    /// correct and reversible across every length-encoding boundary.
    fn decode_client_frame(frame: &[u8]) -> (u8, Vec<u8>) {
        let op = frame[0] & 0x0f;
        let masked = frame[1] & 0x80 != 0;
        assert!(masked, "client frames MUST be masked (RFC 6455)");
        let len7 = (frame[1] & 0x7f) as usize;
        let (len, mut i) = match len7 {
            126 => (u16::from_be_bytes([frame[2], frame[3]]) as usize, 4),
            127 => (
                u64::from_be_bytes(frame[2..10].try_into().unwrap()) as usize,
                10,
            ),
            n => (n, 2),
        };
        let mask = [frame[i], frame[i + 1], frame[i + 2], frame[i + 3]];
        i += 4;
        let payload: Vec<u8> =
            frame[i..i + len].iter().enumerate().map(|(j, b)| b ^ mask[j & 3]).collect();
        (op, payload)
    }

    #[test]
    fn text_frame_round_trips_short() {
        let msg = br#"{"op":6}"#;
        let (op, payload) = decode_client_frame(&encode_text_frame(msg, 0xdeadbeef));
        assert_eq!(op, 0x1);
        assert_eq!(payload, msg);
    }

    #[test]
    fn length_encoding_crosses_both_boundaries() {
        // <126 (1-byte), ==126..=65535 (2-byte), >65535 (8-byte) all decode back.
        for &n in &[0usize, 1, 125, 126, 127, 65535, 65536, 200_000] {
            let msg = vec![b'x'; n];
            let frame = encode_text_frame(&msg, 0x11223344);
            // header size matches the chosen encoding
            let expect_hdr = if n < 126 {
                2
            } else if n <= 65535 {
                4
            } else {
                10
            } + 4; // + 4 mask bytes
            assert_eq!(frame.len(), expect_hdr + n, "n={n}");
            let (op, payload) = decode_client_frame(&frame);
            assert_eq!(op, 0x1);
            assert_eq!(payload.len(), n, "n={n}");
            assert!(payload.iter().all(|b| *b == b'x'), "n={n}");
        }
    }

    #[test]
    fn decode_len64_matches_usize_bounds() {
        assert_eq!(decode_len64(0).ok(), Some(0));
        assert_eq!(decode_len64(65536).ok(), Some(65536));
        let msb_err = decode_len64((i64::MAX as u64) + 1)
            .expect_err("RFC 6455 forbids MSB set in 64-bit length");
        assert_eq!(msb_err.kind(), ErrorKind::InvalidData);
        let max_err = decode_len64(u64::MAX).expect_err("u64::MAX must fail");
        assert_eq!(max_err.kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn masking_actually_masks() {
        // the on-wire bytes must NOT equal the plaintext (a zero mask would be
        // a silent bug — the RFC forbids it in spirit and OBS would reject it)
        let msg = b"aaaaaaaa";
        let frame = encode_text_frame(msg, 0x01020304);
        let body = &frame[6..]; // after 2 header + 4 mask
        assert_ne!(body, msg, "payload must be masked on the wire");
    }

    // ── THE DECODER (`poll`) ────────────────────────────────────────────────────────────────
    // Everything above tests the ENCODER. `poll` — the half that reads OBS's frames — had no
    // coverage at all, which is how ignoring the FIN bit survived: a fragmented message (OBS
    // fragments large scene lists) returned its FIRST FRAGMENT as a complete message, handing the
    // JSON parser truncated input, and every continuation frame was silently discarded.
    //
    // These drive the real `poll` over a real loopback socket pair, feeding SERVER frames (which
    // are unmasked, per the RFC — masking is the client's obligation).

    use std::net::{TcpListener, TcpStream as StdTcpStream};

    /// A server frame: `fin` + opcode + unmasked payload.
    fn server_frame(fin: bool, op: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len() + 10);
        out.push(if fin { 0x80 | op } else { op });
        let n = payload.len();
        if n < 126 {
            out.push(n as u8);
        } else if u16::try_from(n).is_ok() {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    /// A connected `WsStream` (handshake bypassed — this exercises the frame layer) plus the
    /// server end to write frames into.
    fn ws_pair() -> (WsStream, StdTcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let client = StdTcpStream::connect(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        (
            WsStream {
                sock: client,
                mask_pool: [0x5A; 256],
                mask_pos: 0,
                partial: Vec::new(),
                msg_deadline: None,
                fragments_seen: 0,
                last_read_timeout: None,
            },
            server,
        )
    }

    const IDLE: Duration = Duration::from_millis(500);

    #[test]
    fn a_single_fin_text_frame_decodes_whole() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(true, 0x1, br#"{"op":5}"#)).unwrap();
        match ws.poll(IDLE).unwrap() {
            WsIn::Text(t) => assert_eq!(t, r#"{"op":5}"#),
            other => panic!("expected the text message, got {other:?}"),
        }
    }

    /// THE FRAGMENTATION PROPERTY: a message split across three frames must arrive as ONE
    /// complete message. Before the FIN bit was honoured this returned `{"op":` — valid-looking,
    /// truncated, and impossible to distinguish downstream from a malformed OBS payload.
    #[test]
    fn a_fragmented_message_reassembles_into_one_whole_message() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, br#"{"op":"#)).unwrap(); // first, FIN=0
        srv.write_all(&server_frame(false, 0x0, b"5,\"d\":")).unwrap(); // continuation
        srv.write_all(&server_frame(true, 0x0, b"{}}")).unwrap(); // last, FIN=1
        match ws.poll(IDLE).unwrap() {
            WsIn::Text(t) => assert_eq!(t, r#"{"op":5,"d":{}}"#, "all three fragments, in order"),
            other => panic!("expected the reassembled message, got {other:?}"),
        }
    }

    /// A ping arriving BETWEEN fragments is legal (RFC 6455 §5.4): it must be ponged without
    /// disturbing the partial message.
    #[test]
    fn a_control_frame_between_fragments_does_not_corrupt_the_message() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, b"half-")).unwrap();
        srv.write_all(&server_frame(true, 0x9, b"ping")).unwrap(); // interleaved control frame
        srv.write_all(&server_frame(true, 0x0, b"whole")).unwrap();
        match ws.poll(IDLE).unwrap() {
            WsIn::Text(t) => assert_eq!(t, "half-whole"),
            other => panic!("expected the reassembled message, got {other:?}"),
        }
        // and the pong actually went back on the wire
        srv.set_read_timeout(Some(IDLE)).unwrap();
        let mut back = [0u8; 2];
        srv.read_exact(&mut back).expect("a pong was sent");
        assert_eq!(back[0] & 0x0f, 0xA, "pong opcode");
    }

    /// Two messages back-to-back, the second fragmented: the first must not absorb the second's
    /// bytes (the `partial` buffer has to reset between messages).
    #[test]
    fn consecutive_messages_do_not_bleed_into_each_other() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(true, 0x1, b"first")).unwrap();
        srv.write_all(&server_frame(false, 0x1, b"sec")).unwrap();
        srv.write_all(&server_frame(true, 0x0, b"ond")).unwrap();
        assert!(matches!(ws.poll(IDLE).unwrap(), WsIn::Text(t) if t == "first"));
        assert!(matches!(ws.poll(IDLE).unwrap(), WsIn::Text(t) if t == "second"));
    }

    /// A close frame mid-fragmentation ends the stream — never a half message reported as whole.
    #[test]
    fn a_close_mid_fragmentation_reports_closed_not_a_partial_message() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, b"never-finished")).unwrap();
        srv.write_all(&server_frame(true, 0x8, b"")).unwrap();
        assert!(matches!(ws.poll(IDLE).unwrap(), WsIn::Closed));
    }

    /// A peer that opens a NEW data frame while a message is still fragmented has broken framing;
    /// the stream must error rather than silently splice two messages together.
    #[test]
    fn an_interleaved_data_frame_is_a_protocol_error() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, b"open")).unwrap();
        srv.write_all(&server_frame(true, 0x1, b"other")).unwrap();
        assert!(ws.poll(IDLE).is_err(), "interleaved data frames must not splice");
    }

    /// A continuation frame with no message open is a framing violation whichever way FIN is set.
    /// The FIN=1 form is the dangerous one: without this guard its payload would be returned as a
    /// complete text message conjured from nothing.
    #[test]
    fn a_lone_continuation_frame_is_a_protocol_error_fin_or_not() {
        for fin in [true, false] {
            let (mut ws, mut srv) = ws_pair();
            srv.write_all(&server_frame(fin, 0x0, b"from-nowhere")).unwrap();
            assert!(
                ws.poll(IDLE).is_err(),
                "a continuation with nothing to continue must error (fin={fin})"
            );
        }
    }

    /// Nothing to read: `poll` returns Idle at a frame boundary (so callers can interleave sends),
    /// and a binary frame is skipped rather than lossily decoded as text.
    #[test]
    fn idle_and_binary_frames_are_handled_without_inventing_text() {
        let (mut ws, mut srv) = ws_pair();
        assert!(matches!(ws.poll(Duration::from_millis(50)).unwrap(), WsIn::Idle));
        srv.write_all(&server_frame(true, 0x2, &[0xff, 0x00, 0xfe])).unwrap();
        srv.write_all(&server_frame(true, 0x1, b"after-binary")).unwrap();
        match ws.poll(IDLE).unwrap() {
            WsIn::Text(t) => assert_eq!(t, "after-binary", "the binary frame contributed nothing"),
            other => panic!("expected the text message, got {other:?}"),
        }
    }

    /// A binary frame is a DATA frame: opening one mid-fragmentation breaks framing just like an
    /// interleaved text frame. Skipping it (the earlier behaviour) would leave the partial message
    /// open and splice the next continuation onto a message the peer already abandoned.
    #[test]
    fn a_binary_frame_inside_a_fragmented_message_is_a_protocol_error() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, b"text-so-far")).unwrap();
        srv.write_all(&server_frame(true, 0x2, &[0x00, 0x01])).unwrap();
        assert!(
            ws.poll(IDLE).is_err(),
            "a binary frame may not interrupt a fragmented text message"
        );
    }

    /// A ping at a frame boundary followed by silence is an idle link, not a broken one.
    #[test]
    fn a_ping_then_silence_is_idle_not_an_error() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(true, 0x9, b"hb")).unwrap();
        assert!(matches!(ws.poll(Duration::from_millis(50)).unwrap(), WsIn::Idle));
        srv.write_all(&server_frame(true, 0x1, b"still-here")).unwrap();
        assert!(matches!(ws.poll(IDLE).unwrap(), WsIn::Text(t) if t == "still-here"));
    }

    #[test]
    fn a_stalled_partial_frame_honors_the_poll_deadline() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&[0x81]).unwrap();
        let start = Instant::now();
        let err = ws.poll(Duration::from_millis(50)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_millis(500), "stalled frame hung poll: {:?}", start.elapsed());
        drop(srv);
    }

    #[test]
    fn empty_first_fragment_tracks_fragmentation_state() {
        // Valid: empty FIN=0 text fragment followed by FIN=1 continuation.
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&server_frame(false, 0x1, b"")).unwrap();
        srv.write_all(&server_frame(true, 0x0, b"hello")).unwrap();
        assert!(matches!(ws.poll(IDLE).unwrap(), WsIn::Text(t) if t == "hello"));

        // Invalid: empty FIN=0 text fragment followed by interleaved text or binary frame.
        for bad_op in [0x1u8, 0x2u8] {
            let (mut ws, mut srv) = ws_pair();
            srv.write_all(&server_frame(false, 0x1, b"")).unwrap();
            srv.write_all(&server_frame(true, bad_op, b"oops")).unwrap();
            assert!(
                ws.poll(IDLE).is_err(),
                "interleaved opcode {bad_op:#x} after empty first fragment must error"
            );
        }
    }

    #[test]
    fn non_zero_rsv_bits_are_rejected() {
        let (mut ws, mut srv) = ws_pair();
        srv.write_all(&[0xC1, 0x02, b'o', b'k']).unwrap();
        assert_eq!(ws.poll(IDLE).unwrap_err().kind(), ErrorKind::InvalidData);
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use std::net::Shutdown;

        proptest! {
            #![proptest_config(ProptestConfig { cases: std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(32), failure_persistence: None, ..ProptestConfig::default() })]

            /// Any valid UTF-8 message (including 2-, 3-, and 4-byte codepoints split mid-character
            /// across RFC 6455 fragments and TCP chunks, with optional interleaved Ping frames)
            /// reassembles into the exact original text.
            #[test]
            fn fragmented_and_chopped_text_frames_reassemble_exactly(
                msg in "[a-zA-Z0-9_{}:, é中🚀]{1,96}",
                frag_count in 1usize..=6,
                chunk_size in 1usize..=13,
                interleave_ping in any::<bool>(),
            ) {
                let (mut ws, mut srv) = ws_pair();
                let bytes = msg.as_bytes();
                let mut wire = Vec::new();
                let step = (bytes.len() / frag_count).max(1);
                let chunks: Vec<&[u8]> = bytes.chunks(step).collect();
                for (i, part) in chunks.iter().enumerate() {
                    let fin = i + 1 == chunks.len();
                    let opcode = u8::from(i == 0);
                    wire.extend_from_slice(&server_frame(fin, opcode, part));
                    if interleave_ping && !fin {
                        wire.extend_from_slice(&server_frame(true, 0x9, b"hb"));
                    }
                }
                let writer = std::thread::spawn(move || {
                    for piece in wire.chunks(chunk_size) {
                        let _ = srv.write_all(piece);
                    }
                    let _ = srv.shutdown(Shutdown::Write);
                    // Keep the peer socket open and drain echoed Pong frames until client drops.
                    let mut drain = [0u8; 64];
                    while let Ok(n) = std::io::Read::read(&mut srv, &mut drain) {
                        if n == 0 {
                            break;
                        }
                    }
                });
                let got = ws.poll(IDLE);
                drop(ws);
                let _ = writer.join();
                match got {
                    Ok(WsIn::Text(t)) => prop_assert_eq!(t, msg),
                    other => prop_assert!(false, "expected exact Text, got {other:?}"),
                }
            }

            /// Valid-header-corrupted-payload frames (RSV=0, MASK=0, valid/invalid opcodes,
            /// truncated 126/127 extended lengths, invalid UTF-8) never panic WsStream::poll.
            #[test]
            fn hostile_ws_bytes_never_panic(
                fin in any::<bool>(),
                opcode in prop_oneof![Just(0x0u8), Just(0x1), Just(0x2), Just(0x8), Just(0x9), Just(0xA), Just(0x3)],
                len_byte in prop_oneof![0u8..=125, Just(126), Just(127)],
                tail in prop::collection::vec(any::<u8>(), 0..96),
            ) {
                let mut raw = Vec::with_capacity(2 + tail.len());
                raw.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0F));
                raw.push(len_byte);
                raw.extend_from_slice(&tail);
                let (mut ws, mut srv) = ws_pair();
                let _ = srv.write_all(&raw);
                let _ = srv.shutdown(Shutdown::Write);
                for _ in 0..8 {
                    match ws.poll(Duration::from_millis(50)) {
                        Ok(WsIn::Closed | WsIn::Idle) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }
        }

        #[test]
        fn reserved_opcodes_are_rejected_with_invalid_data() {
            for opcode in [0x3u8, 0x4, 0x7, 0xB, 0xF] {
                let (mut ws, mut srv) = ws_pair();
                srv.write_all(&[0x80 | opcode, 0x00]).unwrap();
                srv.shutdown(Shutdown::Write).unwrap();
                let err = ws
                    .poll(Duration::from_millis(200))
                    .expect_err("reserved opcode must return InvalidData");
                assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "opcode {opcode:#x}");
            }
        }
    }
}
