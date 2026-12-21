// SPDX-FileCopyrightText: 2026 Woflo Labs
// SPDX-License-Identifier: GPL-3.0-or-later
// Additional permission: Neuron-Woflo exception; see repository-root LICENSE.md.

//! Zero-dependency OASIS MQTT 3.1.1 binary packet codec, synchronous local TCP client,
//! and Home Assistant MQTT Auto-Discovery topic helpers.
//!
//! Lets Neuron act as a native zero-cloud smart-home bridge (driving smart plugs, room lights,
//! fans, or publishing desk button/knob/presence triggers to Home Assistant) with zero async
//! runtimes and zero external crates.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{bail, Result};

/// Standard unencrypted local LAN MQTT broker port.
pub const MQTT_DEFAULT_PORT: u16 = 1883;

/// Hard cap on decoded inbound packet size (64 KiB) to bound memory on untrusted LAN brokers.
pub const MAX_MQTT_PACKET_BYTES: usize = 64 * 1024;

/// Fixed 2-byte zero-alloc MQTT control frames.
pub const MQTT_PINGREQ_PACKET: [u8; 2] = [0xC0, 0x00];
pub const MQTT_PINGRESP_PACKET: [u8; 2] = [0xD0, 0x00];
pub const MQTT_DISCONNECT_PACKET: [u8; 2] = [0xE0, 0x00];

/// MQTT 3.1.1 Quality of Service levels supported by Neuron's local bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttQos {
    AtMostOnce = 0,
    AtLeastOnce = 1,
}

/// MQTT 3.1.1 `CONNACK` return codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnAckCode {
    Accepted = 0,
    UnacceptableProtocol = 1,
    IdentifierRejected = 2,
    ServerUnavailable = 3,
    BadCredentials = 4,
    NotAuthorized = 5,
}

impl ConnAckCode {
    #[must_use]
    pub const fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Accepted),
            1 => Some(Self::UnacceptableProtocol),
            2 => Some(Self::IdentifierRejected),
            3 => Some(Self::ServerUnavailable),
            4 => Some(Self::BadCredentials),
            5 => Some(Self::NotAuthorized),
            _ => None,
        }
    }
}

/// Decoded MQTT 3.1.1 control packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MqttPacket {
    ConnAck { session_present: bool, code: ConnAckCode },
    Publish {
        dup: bool,
        qos: MqttQos,
        retain: bool,
        topic: String,
        packet_id: Option<u16>,
        payload: Vec<u8>,
    },
    PubAck { packet_id: u16 },
    SubAck { packet_id: u16, return_codes: Vec<u8> },
    PingReq,
    PingResp,
    Disconnect,
}

/// Encode an MQTT 3.1.1 Variable Byte Integer (`0..=268_435_455`) into `out` (1..=4 bytes).
pub fn encode_varint(mut len: usize, out: &mut Vec<u8>) -> Result<()> {
    if len > 268_435_455 {
        bail!("mqtt remaining length exceeds 268,435,455 bytes");
    }
    loop {
        let mut byte = (len % 128) as u8;
        len /= 128;
        if len > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if len == 0 {
            return Ok(());
        }
    }
}

/// Decode an MQTT 3.1.1 Variable Byte Integer from `buf`, returning `(value, bytes_consumed)`.
pub fn decode_varint(buf: &[u8]) -> Result<(usize, usize)> {
    let mut multiplier: usize = 1;
    let mut value: usize = 0;
    for (i, &b) in buf.iter().enumerate() {
        if i >= 4 {
            bail!("malformed mqtt variable length integer (>4 bytes)");
        }
        if i > 0 && b == 0 {
            bail!("overlong non-canonical mqtt variable length integer");
        }
        value += ((b & 0x7F) as usize) * multiplier;
        if (b & 0x80) == 0 {
            return Ok((value, i + 1));
        }
        multiplier *= 128;
    }
    bail!("truncated mqtt variable length integer")
}

fn push_mqtt_str(out: &mut Vec<u8>, s: &str) -> Result<()> {
    if s.as_bytes().contains(&0) {
        bail!("mqtt string must not contain embedded NUL (MQTT 3.1.1 §1.5.3)");
    }
    if s.len() > u16::MAX as usize {
        bail!("mqtt string exceeds 65535 bytes");
    }
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn read_mqtt_str<'a>(buf: &'a [u8], pos: &mut usize) -> Result<&'a str> {
    if *pos + 2 > buf.len() {
        bail!("truncated mqtt string length");
    }
    let len = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2;
    if *pos + len > buf.len() {
        bail!("truncated mqtt string body");
    }
    let s = std::str::from_utf8(&buf[*pos..*pos + len])?;
    *pos += len;
    Ok(s)
}

/// Encode an MQTT 3.1.1 `CONNECT` packet (`clean_session = true`).
pub fn encode_connect(
    client_id: &str,
    keep_alive_secs: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    let mut body = Vec::with_capacity(32 + client_id.len());
    push_mqtt_str(&mut body, "MQTT")?;
    body.push(0x04); // Protocol Level 4 (MQTT 3.1.1)
    let mut flags: u8 = 0x02; // Clean Session
    if username.is_some() {
        flags |= 0x80;
    }
    if password.is_some() {
        flags |= 0x40;
    }
    body.push(flags);
    body.extend_from_slice(&keep_alive_secs.to_be_bytes());
    push_mqtt_str(&mut body, client_id)?;
    if let Some(u) = username {
        push_mqtt_str(&mut body, u)?;
    }
    if let Some(p) = password {
        push_mqtt_str(&mut body, p)?;
    }

    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(0x10); // CONNECT
    encode_varint(body.len(), &mut pkt)?;
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

/// Encode an MQTT 3.1.1 `PUBLISH` packet (QoS 0 or QoS 1).
pub fn encode_publish(
    topic: &str,
    payload: &[u8],
    qos: MqttQos,
    retain: bool,
    packet_id: Option<u16>,
) -> Result<Vec<u8>> {
    if topic.is_empty() || topic.contains(['+', '#']) {
        bail!("invalid mqtt publish topic '{topic}'");
    }
    if qos == MqttQos::AtLeastOnce && packet_id.is_none() {
        bail!("mqtt QoS 1 publish requires a packet_id");
    }
    let mut body = Vec::with_capacity(topic.len() + payload.len() + 4);
    push_mqtt_str(&mut body, topic)?;
    if let Some(pid) = packet_id {
        if qos == MqttQos::AtLeastOnce {
            body.extend_from_slice(&pid.to_be_bytes());
        }
    }
    body.extend_from_slice(payload);

    let mut header: u8 = 0x30 | ((qos as u8) << 1);
    if retain {
        header |= 0x01;
    }
    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(header);
    encode_varint(body.len(), &mut pkt)?;
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

/// Encode an MQTT 3.1.1 `PUBACK` packet (4 bytes, stack-allocated).
#[must_use]
pub const fn encode_puback(packet_id: u16) -> [u8; 4] {
    let [hi, lo] = packet_id.to_be_bytes();
    [0x40, 0x02, hi, lo]
}

/// Encode an MQTT 3.1.1 `SUBSCRIBE` packet for one topic filter.
pub fn encode_subscribe(packet_id: u16, topic_filter: &str, qos: MqttQos) -> Result<Vec<u8>> {
    if topic_filter.is_empty() {
        bail!("empty mqtt subscribe topic filter");
    }
    let mut body = Vec::with_capacity(topic_filter.len() + 5);
    body.extend_from_slice(&packet_id.to_be_bytes());
    push_mqtt_str(&mut body, topic_filter)?;
    body.push(qos as u8);

    let mut pkt = Vec::with_capacity(5 + body.len());
    pkt.push(0x82); // SUBSCRIBE with required flags 0010
    encode_varint(body.len(), &mut pkt)?;
    pkt.extend_from_slice(&body);
    Ok(pkt)
}

/// Decode a single complete MQTT 3.1.1 packet from `buf`.
pub fn decode_packet(buf: &[u8]) -> Result<(MqttPacket, usize)> {
    if buf.len() < 2 {
        bail!("truncated mqtt packet header");
    }
    let header = buf[0];
    let ptype = header >> 4;
    let flags = header & 0x0F;
    let (rem_len, hdr_var_len) = decode_varint(&buf[1..])?;
    if rem_len > MAX_MQTT_PACKET_BYTES {
        bail!("mqtt packet length {rem_len} exceeds cap");
    }
    let total = 1 + hdr_var_len + rem_len;
    if buf.len() < total {
        bail!("truncated mqtt packet body");
    }
    let body = &buf[1 + hdr_var_len..total];

    let pkt = match ptype {
        2 => {
            if body.len() != 2 {
                bail!("invalid mqtt CONNACK length");
            }
            let code = ConnAckCode::from_byte(body[1])
                .ok_or_else(|| anyhow::anyhow!("unknown CONNACK code {}", body[1]))?;
            MqttPacket::ConnAck {
                session_present: (body[0] & 0x01) != 0,
                code,
            }
        }
        3 => {
            let dup = (flags & 0x08) != 0;
            let qos_bits = (flags >> 1) & 0x03;
            let qos = match qos_bits {
                0 => MqttQos::AtMostOnce,
                1 => MqttQos::AtLeastOnce,
                _ => bail!("unsupported mqtt PUBLISH QoS {qos_bits}"),
            };
            let retain = (flags & 0x01) != 0;
            let mut pos = 0usize;
            let topic = read_mqtt_str(body, &mut pos)?.to_string();
            let packet_id = if qos == MqttQos::AtLeastOnce {
                if pos + 2 > body.len() {
                    bail!("truncated mqtt QoS 1 packet_id");
                }
                let pid = u16::from_be_bytes([body[pos], body[pos + 1]]);
                pos += 2;
                Some(pid)
            } else {
                None
            };
            MqttPacket::Publish {
                dup,
                qos,
                retain,
                topic,
                packet_id,
                payload: body[pos..].to_vec(),
            }
        }
        4 => {
            if body.len() != 2 {
                bail!("invalid mqtt PUBACK length");
            }
            MqttPacket::PubAck {
                packet_id: u16::from_be_bytes([body[0], body[1]]),
            }
        }
        9 => {
            if body.len() < 3 {
                bail!("invalid mqtt SUBACK length");
            }
            MqttPacket::SubAck {
                packet_id: u16::from_be_bytes([body[0], body[1]]),
                return_codes: body[2..].to_vec(),
            }
        }
        12 => MqttPacket::PingReq,
        13 => MqttPacket::PingResp,
        14 => MqttPacket::Disconnect,
        other => bail!("unsupported mqtt packet type {other}"),
    };
    Ok((pkt, total))
}

/// Build a standard Home Assistant MQTT Auto-Discovery config topic:
/// `homeassistant/<component>/<node_id>/<object_id>/config`.
#[must_use]
pub fn ha_discovery_topic(component: &str, node_id: &str, object_id: &str) -> String {
    format!("homeassistant/{component}/{node_id}/{object_id}/config")
}

/// Lightweight synchronous MQTT 3.1.1 client over `std::net::TcpStream` (no async runtime).
pub struct MqttClient {
    stream: TcpStream,
    io_timeout: Duration,
    next_packet_id: u16,
    pending_publishes: std::collections::VecDeque<MqttPacket>,
}

impl MqttClient {
    /// Connect to a local MQTT broker and verify `CONNACK == Accepted`.
    pub fn connect(
        addr: SocketAddr,
        client_id: &str,
        keep_alive_secs: u16,
        username: Option<&str>,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;

        let pkt = encode_connect(client_id, keep_alive_secs, username, password)?;
        stream.write_all(&pkt)?;

        let mut client = Self {
            stream,
            io_timeout: timeout,
            next_packet_id: 1,
            pending_publishes: std::collections::VecDeque::new(),
        };
        match client.read_packet()? {
            MqttPacket::ConnAck {
                code: ConnAckCode::Accepted,
                ..
            } => Ok(client),
            MqttPacket::ConnAck { code, .. } => bail!("mqtt broker rejected connect: {code:?}"),
            other => bail!("expected mqtt CONNACK, got {other:?}"),
        }
    }

    fn alloc_packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        id
    }

    pub fn publish_qos0(&mut self, topic: &str, payload: &[u8], retain: bool) -> Result<()> {
        let pkt = encode_publish(topic, payload, MqttQos::AtMostOnce, retain, None)?;
        self.stream.write_all(&pkt)?;
        Ok(())
    }

    fn read_until_control(&mut self) -> Result<MqttPacket> {
        for _ in 0..64 {
            let pkt = self.read_packet_raw()?;
            if matches!(pkt, MqttPacket::Publish { .. }) {
                if self.pending_publishes.len() >= 64 {
                    bail!("mqtt pending_publishes queue full (64); refusing to silently drop PUBLISH");
                }
                self.pending_publishes.push_back(pkt);
                continue;
            }
            return Ok(pkt);
        }
        bail!("mqtt broker flooded 64 inbound PUBLISH frames before ack")
    }

    /// Pop any inbound `PUBLISH` packet queued while awaiting a control ack.
    pub fn pop_pending_publish(&mut self) -> Option<MqttPacket> {
        self.pending_publishes.pop_front()
    }

    pub fn publish_qos1(&mut self, topic: &str, payload: &[u8], retain: bool) -> Result<u16> {
        let pid = self.alloc_packet_id();
        let pkt = encode_publish(topic, payload, MqttQos::AtLeastOnce, retain, Some(pid))?;
        self.stream.write_all(&pkt)?;
        match self.read_until_control()? {
            MqttPacket::PubAck { packet_id } if packet_id == pid => Ok(pid),
            other => bail!("expected mqtt PUBACK({pid}), got {other:?}"),
        }
    }

    pub fn subscribe(&mut self, topic_filter: &str, qos: MqttQos) -> Result<Vec<u8>> {
        let pid = self.alloc_packet_id();
        let pkt = encode_subscribe(pid, topic_filter, qos)?;
        self.stream.write_all(&pkt)?;
        match self.read_until_control()? {
            MqttPacket::SubAck {
                packet_id,
                return_codes,
            } if packet_id == pid => Ok(return_codes),
            other => bail!("expected mqtt SUBACK({pid}), got {other:?}"),
        }
    }

    pub fn ping(&mut self) -> Result<()> {
        self.stream.write_all(&MQTT_PINGREQ_PACKET)?;
        match self.read_until_control()? {
            MqttPacket::PingResp => Ok(()),
            other => bail!("expected mqtt PINGRESP, got {other:?}"),
        }
    }

    pub fn disconnect(mut self) -> Result<()> {
        self.stream.write_all(&MQTT_DISCONNECT_PACKET)?;
        Ok(())
    }

    /// Read and decode the next complete MQTT 3.1.1 packet from the TCP stream.
    pub fn read_packet(&mut self) -> Result<MqttPacket> {
        if let Some(pkt) = self.pending_publishes.pop_front() {
            return Ok(pkt);
        }
        self.read_packet_raw()
    }

    fn read_packet_raw(&mut self) -> Result<MqttPacket> {
        let start = std::time::Instant::now();
        let budget = self.io_timeout.max(std::time::Duration::from_millis(50));
        let deadline = start + budget;
        self.stream.set_read_timeout(Some(budget))?;
        let mut last_timeout_update = start;
        let mut apply_deadline = |stream: &TcpStream| -> Result<()> {
            let now = std::time::Instant::now();
            let Some(rem) = deadline.checked_duration_since(now) else {
                bail!("mqtt packet read exceeded wall-clock deadline");
            };
            if now.saturating_duration_since(last_timeout_update) >= std::time::Duration::from_millis(15) {
                stream.set_read_timeout(Some(rem.max(std::time::Duration::from_millis(1))))?;
                last_timeout_update = now;
            }
            Ok(())
        };
        let mut fixed = [0u8; 1];
        self.stream.read_exact(&mut fixed)?;

        let mut var_buf = [0u8; 4];
        let mut var_len = 0usize;
        loop {
            apply_deadline(&self.stream)?;
            let mut b = [0u8; 1];
            self.stream.read_exact(&mut b)?;
            var_buf[var_len] = b[0];
            var_len += 1;
            if (b[0] & 0x80) == 0 {
                break;
            }
            if var_len >= 4 {
                bail!("malformed mqtt remaining length (>4 bytes)");
            }
        }
        let var_bytes = &var_buf[..var_len];
        let (rem_len, _) = decode_varint(var_bytes)?;
        if rem_len > MAX_MQTT_PACKET_BYTES {
            bail!("mqtt packet length {rem_len} exceeds cap");
        }
        let mut full = Vec::with_capacity(1 + var_len + rem_len);
        full.push(fixed[0]);
        full.extend_from_slice(var_bytes);
        let body_start = full.len();
        full.resize(body_start + rem_len, 0);
        let mut read_pos = 0usize;
        while read_pos < rem_len {
            apply_deadline(&self.stream)?;
            match self.stream.read(&mut full[body_start + read_pos..]) {
                Ok(0) => bail!("unexpected EOF while reading mqtt packet body"),
                Ok(n) => read_pos += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let (pkt, _) = decode_packet(&full)?;
        Ok(pkt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn mqtt_varint_edge_cases_and_malformed_rejection() {
        for &n in &[0usize, 1, 127, 128, 16_383, 16_384, 2_097_151, 268_435_455] {
            let mut buf = Vec::new();
            encode_varint(n, &mut buf).unwrap();
            let (decoded, consumed) = decode_varint(&buf).unwrap();
            assert_eq!(decoded, n);
            assert_eq!(consumed, buf.len());
        }
        assert!(decode_varint(&[0x80, 0x80, 0x80, 0x80, 0x01]).is_err());
        assert_eq!(
            ha_discovery_topic("device_automation", "neuron_desk", "knob_click"),
            "homeassistant/device_automation/neuron_desk/knob_click/config"
        );
    }

    #[test]
    fn mqtt_live_loopback_connect_publish_qos1_ping_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            // 1. Read CONNECT -> reply CONNACK Accepted
            let n = sock.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x10);
            assert!(n > 10);
            sock.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap();

            // 2. Read PUBLISH QoS 1 -> verify topic & payload, reply PUBACK
            let n = sock.read(&mut buf).unwrap();
            let (pkt, _) = decode_packet(&buf[..n]).unwrap();
            match pkt {
                MqttPacket::Publish { topic, payload, packet_id: Some(pid), .. } => {
                    assert_eq!(topic, "neuron/desk/light");
                    assert_eq!(payload, b"ON");
                    sock.write_all(&encode_puback(pid)).unwrap();
                }
                other => panic!("unexpected packet: {other:?}"),
            }

            // 3. Read PINGREQ -> reply PINGRESP
            let mut ping = [0u8; 2];
            sock.read_exact(&mut ping).unwrap();
            assert_eq!(ping, MQTT_PINGREQ_PACKET);
            sock.write_all(&MQTT_PINGRESP_PACKET).unwrap();

            // 4. Read DISCONNECT
            let mut disc = [0u8; 2];
            sock.read_exact(&mut disc).unwrap();
            assert_eq!(disc, MQTT_DISCONNECT_PACKET);
        });

        let mut client = MqttClient::connect(
            addr,
            "neuron-test",
            60,
            Some("user"),
            Some("pass"),
            Duration::from_secs(2),
        )
        .unwrap();
        let pid = client.publish_qos1("neuron/desk/light", b"ON", false).unwrap();
        assert_eq!(pid, 1);
        client.ping().unwrap();
        client.disconnect().unwrap();
        server.join().unwrap();
    }
}
