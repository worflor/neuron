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
    if s.as_bytes().contains(&0) {
        bail!("mqtt string must not contain embedded NUL (MQTT 3.1.1 §1.5.3)");
    }
    *pos += len;
    Ok(s)
}

/// MQTT 3.1.1 Last Will and Testament (LWT) parameters published by the broker on abrupt disconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MqttWill<'a> {
    pub topic: &'a str,
    pub payload: &'a [u8],
    pub qos: MqttQos,
    pub retain: bool,
}

/// Encode an MQTT 3.1.1 `CONNECT` packet (`clean_session = true`) with optional LWT.
pub fn encode_connect_with_will(
    client_id: &str,
    keep_alive_secs: u16,
    username: Option<&str>,
    password: Option<&str>,
    will: Option<MqttWill<'_>>,
) -> Result<Vec<u8>> {
    if username.is_none() && password.is_some() {
        bail!("mqtt password requires username (MQTT 3.1.1 §3.1.2.9)");
    }
    if let Some(w) = will {
        if w.topic.is_empty() || w.topic.contains(['+', '#']) {
            bail!("invalid mqtt will topic '{}'", w.topic);
        }
        if w.payload.len() > u16::MAX as usize {
            bail!("mqtt will payload exceeds 65535 bytes");
        }
    }
    let mut body = Vec::with_capacity(32 + client_id.len());
    push_mqtt_str(&mut body, "MQTT")?;
    body.push(0x04); // Protocol Level 4 (MQTT 3.1.1)
    let mut flags: u8 = 0x02; // Clean Session
    if let Some(w) = will {
        flags |= 0x04 | ((w.qos as u8) << 3);
        if w.retain {
            flags |= 0x20;
        }
    }
    if username.is_some() {
        flags |= 0x80;
    }
    if password.is_some() {
        flags |= 0x40;
    }
    body.push(flags);
    body.extend_from_slice(&keep_alive_secs.to_be_bytes());
    push_mqtt_str(&mut body, client_id)?;
    if let Some(w) = will {
        push_mqtt_str(&mut body, w.topic)?;
        body.extend_from_slice(&(w.payload.len() as u16).to_be_bytes());
        body.extend_from_slice(w.payload);
    }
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

/// Encode an MQTT 3.1.1 `CONNECT` packet (`clean_session = true`).
pub fn encode_connect(
    client_id: &str,
    keep_alive_secs: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<Vec<u8>> {
    encode_connect_with_will(client_id, keep_alive_secs, username, password, None)
}

/// Non-zero MQTT 3.1.1 Packet Identifier (`§2.3.1`), making `0` unrepresentable at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PacketId(std::num::NonZeroU16);

impl PacketId {
    #[must_use]
    pub const fn new(raw: u16) -> Option<Self> {
        match std::num::NonZeroU16::new(raw) {
            Some(v) => Some(Self(v)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0.get()
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match std::num::NonZeroU16::new(self.0.get().wrapping_add(1)) {
            Some(v) => Self(v),
            None => match std::num::NonZeroU16::new(1) {
                Some(one) => Self(one),
                None => self,
            },
        }
    }
}

/// Validated MQTT 3.1.1 authentication state (`§3.1.2.9`), making password-without-username unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MqttAuth<'a> {
    Anonymous,
    UsernameOnly(&'a str),
    UsernamePassword { username: &'a str, password: &'a str },
}

/// Validated Home Assistant MQTT Discovery path segment (`[a-zA-Z0-9_-]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HaSegment(String);

impl HaSegment {
    pub fn new(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if !is_valid_ha_segment(&s) {
            bail!("invalid Home Assistant discovery segment '{s}' (allowed: non-empty [a-zA-Z0-9_-])");
        }
        Ok(Self(s))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validate an MQTT 3.1.1 subscription topic filter (`§4.7.1`) with zero heap allocations.
pub fn validate_topic_filter(filter: &str) -> Result<()> {
    if filter.is_empty() || filter.as_bytes().contains(&0) {
        bail!("invalid empty or NUL mqtt subscribe topic filter");
    }
    let mut it = filter.split('/').peekable();
    while let Some(lvl) = it.next() {
        if lvl.contains('#') && (lvl != "#" || it.peek().is_some()) {
            bail!("invalid '#' wildcard placement in mqtt filter '{filter}' (§4.7.1.2)");
        }
        if lvl.contains('+') && lvl != "+" {
            bail!("invalid '+' wildcard placement in mqtt filter '{filter}' (§4.7.1.3)");
        }
    }
    Ok(())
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
    if qos == MqttQos::AtLeastOnce {
        match packet_id {
            Some(0) | None => bail!("mqtt QoS 1 publish requires a non-zero packet_id (§2.3.1)"),
            Some(_) => {}
        }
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
    if packet_id == 0 {
        bail!("mqtt SUBSCRIBE packet_id must be non-zero (§2.3.1)");
    }
    validate_topic_filter(topic_filter)?;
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
            if flags != 0 || body.len() != 2 || (body[0] & 0xFE) != 0 {
                bail!("invalid mqtt CONNACK header/flags/length");
            }
            let code = ConnAckCode::from_byte(body[1])
                .ok_or_else(|| anyhow::anyhow!("unknown CONNACK code {}", body[1]))?;
            let session_present = (body[0] & 0x01) != 0;
            if code != ConnAckCode::Accepted && session_present {
                bail!("mqtt CONNACK session_present must be 0 when return code is non-zero (§3.2.2.2)");
            }
            MqttPacket::ConnAck {
                session_present,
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
            if qos == MqttQos::AtMostOnce && dup {
                bail!("mqtt QoS 0 PUBLISH must have DUP=0 (§3.3.1.2)");
            }
            let retain = (flags & 0x01) != 0;
            let mut pos = 0usize;
            let topic = read_mqtt_str(body, &mut pos)?.to_string();
            if topic.is_empty() || topic.contains(['+', '#']) {
                bail!("invalid inbound mqtt publish topic '{topic}'");
            }
            let packet_id = if qos == MqttQos::AtLeastOnce {
                if pos + 2 > body.len() {
                    bail!("truncated mqtt QoS 1 packet_id");
                }
                let pid = u16::from_be_bytes([body[pos], body[pos + 1]]);
                if pid == 0 {
                    bail!("inbound mqtt QoS 1 PUBLISH packet_id must be non-zero (§2.3.1)");
                }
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
            if flags != 0 || body.len() != 2 {
                bail!("invalid mqtt PUBACK header/length");
            }
            let packet_id = u16::from_be_bytes([body[0], body[1]]);
            if packet_id == 0 {
                bail!("mqtt PUBACK packet_id must be non-zero (§2.3.1)");
            }
            MqttPacket::PubAck { packet_id }
        }
        9 => {
            if flags != 0 || body.len() < 3 {
                bail!("invalid mqtt SUBACK header/length");
            }
            let packet_id = u16::from_be_bytes([body[0], body[1]]);
            if packet_id == 0 {
                bail!("mqtt SUBACK packet_id must be non-zero (§2.3.1)");
            }
            let return_codes = body[2..].to_vec();
            if !return_codes.iter().all(|&c| matches!(c, 0x00 | 0x01 | 0x02 | 0x80)) {
                bail!("invalid mqtt SUBACK return code (§3.9.3)");
            }
            MqttPacket::SubAck {
                packet_id,
                return_codes,
            }
        }
        12 => {
            if flags != 0 || !body.is_empty() {
                bail!("invalid mqtt PINGREQ header/length");
            }
            MqttPacket::PingReq
        }
        13 => {
            if flags != 0 || !body.is_empty() {
                bail!("invalid mqtt PINGRESP header/length");
            }
            MqttPacket::PingResp
        }
        14 => {
            if flags != 0 || !body.is_empty() {
                bail!("invalid mqtt DISCONNECT header/length");
            }
            MqttPacket::Disconnect
        }
        other => bail!("unsupported mqtt packet type {other}"),
    };
    Ok((pkt, total))
}

fn is_valid_ha_segment(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Build a validated Home Assistant MQTT Auto-Discovery config topic:
/// `homeassistant/<component>/<node_id>/<object_id>/config`.
pub fn ha_discovery_topic_checked(
    component: &str,
    node_id: &str,
    object_id: &str,
) -> Result<String> {
    if !is_valid_ha_segment(component)
        || !is_valid_ha_segment(node_id)
        || !is_valid_ha_segment(object_id)
    {
        bail!("invalid Home Assistant discovery segment (allowed: non-empty [a-zA-Z0-9_-])");
    }
    Ok(format!("homeassistant/{component}/{node_id}/{object_id}/config"))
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
    poisoned: bool,
}

impl MqttClient {
    /// Connect to a local MQTT broker with optional LWT and verify `CONNACK == Accepted`.
    pub fn connect_with_will(
        addr: SocketAddr,
        client_id: &str,
        keep_alive_secs: u16,
        username: Option<&str>,
        password: Option<&str>,
        will: Option<MqttWill<'_>>,
        timeout: Duration,
    ) -> Result<Self> {
        crate::ambient_workplace::validate_lan_socket_addr(addr)?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;

        let pkt = encode_connect_with_will(client_id, keep_alive_secs, username, password, will)?;
        stream.write_all(&pkt)?;

        let mut client = Self {
            stream,
            io_timeout: timeout,
            next_packet_id: 1,
            pending_publishes: std::collections::VecDeque::new(),
            poisoned: false,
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

    /// Connect to a local MQTT broker and verify `CONNACK == Accepted`.
    pub fn connect(
        addr: SocketAddr,
        client_id: &str,
        keep_alive_secs: u16,
        username: Option<&str>,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        Self::connect_with_will(addr, client_id, keep_alive_secs, username, password, None, timeout)
    }

    fn alloc_packet_id(&mut self) -> u16 {
        let id = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.wrapping_add(1).max(1);
        id
    }

    pub fn publish_qos0(&mut self, topic: &str, payload: &[u8], retain: bool) -> Result<()> {
        self.ensure_healthy()?;
        let pkt = encode_publish(topic, payload, MqttQos::AtMostOnce, retain, None)?;
        if let Err(err) = self.stream.write_all(&pkt) {
            self.poison();
            return Err(err.into());
        }
        Ok(())
    }

    /// Acknowledge an inbound QoS 1 `PUBLISH` packet (`§3.4`).
    pub fn puback(&mut self, packet_id: u16) -> Result<()> {
        self.ensure_healthy()?;
        if packet_id == 0 {
            bail!("mqtt PUBACK packet_id must be non-zero (§2.3.1)");
        }
        if let Err(err) = self.stream.write_all(&encode_puback(packet_id)) {
            self.poison();
            return Err(err.into());
        }
        Ok(())
    }

    fn read_until_control(&mut self) -> Result<MqttPacket> {
        let budget = self.io_timeout.max(std::time::Duration::from_millis(50));
        let deadline = std::time::Instant::now()
            .checked_add(budget)
            .ok_or_else(|| anyhow::anyhow!("mqtt io timeout overflows Instant"))?;
        for _ in 0..64 {
            let pkt = self.read_packet_raw_until(deadline)?;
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

    fn poison(&mut self) {
        self.poisoned = true;
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    fn ensure_healthy(&self) -> Result<()> {
        anyhow::ensure!(
            !self.poisoned,
            "mqtt connection was closed after a prior timeout or framing error; reconnect required"
        );
        Ok(())
    }

    pub fn publish_qos1(&mut self, topic: &str, payload: &[u8], retain: bool) -> Result<u16> {
        self.ensure_healthy()?;
        let pid = self.alloc_packet_id();
        let pkt = encode_publish(topic, payload, MqttQos::AtLeastOnce, retain, Some(pid))?;
        if let Err(e) = self.stream.write_all(&pkt) {
            self.poison();
            return Err(e.into());
        }
        match self.read_until_control() {
            Ok(MqttPacket::PubAck { packet_id }) if packet_id == pid => Ok(pid),
            Ok(other) => {
                self.poison();
                bail!("expected mqtt PUBACK({pid}), got {other:?}")
            }
            Err(e) => {
                self.poison();
                Err(e)
            }
        }
    }

    pub fn subscribe(&mut self, topic_filter: &str, qos: MqttQos) -> Result<Vec<u8>> {
        self.ensure_healthy()?;
        let pid = self.alloc_packet_id();
        let pkt = encode_subscribe(pid, topic_filter, qos)?;
        if let Err(e) = self.stream.write_all(&pkt) {
            self.poison();
            return Err(e.into());
        }
        match self.read_until_control() {
            Ok(MqttPacket::SubAck {
                packet_id,
                return_codes,
            }) if packet_id == pid => Ok(return_codes),
            Ok(other) => {
                self.poison();
                bail!("expected mqtt SUBACK({pid}), got {other:?}")
            }
            Err(e) => {
                self.poison();
                Err(e)
            }
        }
    }

    pub fn ping(&mut self) -> Result<()> {
        self.ensure_healthy()?;
        if let Err(e) = self.stream.write_all(&MQTT_PINGREQ_PACKET) {
            self.poison();
            return Err(e.into());
        }
        match self.read_until_control() {
            Ok(MqttPacket::PingResp) => Ok(()),
            Ok(other) => {
                self.poison();
                bail!("expected mqtt PINGRESP, got {other:?}")
            }
            Err(e) => {
                self.poison();
                Err(e)
            }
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
        let budget = self.io_timeout.max(std::time::Duration::from_millis(50));
        let deadline = std::time::Instant::now()
            .checked_add(budget)
            .ok_or_else(|| anyhow::anyhow!("mqtt io timeout overflows Instant"))?;
        self.read_packet_raw_until(deadline)
    }

    fn read_packet_raw_until(&mut self, deadline: std::time::Instant) -> Result<MqttPacket> {
        let start = std::time::Instant::now();
        let Some(budget) = deadline.checked_duration_since(start) else {
            bail!("mqtt packet read exceeded wall-clock deadline");
        };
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

// ============================================================================
// Home Assistant MQTT Auto-Discovery & Physical-World Bridge
// ============================================================================

pub const HA_PAYLOAD_AVAILABLE: &str = "online";
pub const HA_PAYLOAD_NOT_AVAILABLE: &str = "offline";
pub const HA_PAYLOAD_ON: &str = "ON";
pub const HA_PAYLOAD_OFF: &str = "OFF";

/// Strict RFC 8259 JSON string escaping (zero-dependency).
pub fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Home Assistant entity component type exposed by Neuron's physical-world bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaComponent {
    Sensor,
    BinarySensor,
}

impl HaComponent {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sensor => "sensor",
            Self::BinarySensor => "binary_sensor",
        }
    }
}

/// Home Assistant MQTT Discovery `device` registry block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaDeviceInfo {
    pub identifier: String,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
}

/// Typed Home Assistant MQTT Auto-Discovery configuration for a Neuron sensor or threshold trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HaEntityConfig {
    pub component: HaComponent,
    pub node_id: String,
    pub object_id: String,
    pub unique_id: String,
    pub name: String,
    pub state_topic: String,
    pub availability_topic: String,
    pub bridge_availability_topic: Option<String>,
    pub device_class: Option<String>,
    pub unit_of_measurement: Option<String>,
    pub state_class: Option<String>,
    pub device: HaDeviceInfo,
}

impl HaEntityConfig {
    /// Build `(discovery_topic, json_payload)` ready for retained QoS 1 publication.
    /// Uses `availability_mode: "all"` when both entity and bridge LWT topics are configured so
    /// either a stale sensor OR a disconnected Neuron bridge marks the entity unavailable in HA.
    pub fn build_discovery(&self) -> Result<(String, String)> {
        let topic = ha_discovery_topic_checked(
            self.component.as_str(),
            &self.node_id,
            &self.object_id,
        )?;
        let mut j = String::with_capacity(384);
        j.push('{');
        j.push_str("\"name\":");
        json_escape(&self.name, &mut j);
        j.push_str(",\"unique_id\":");
        json_escape(&self.unique_id, &mut j);
        j.push_str(",\"state_topic\":");
        json_escape(&self.state_topic, &mut j);

        j.push_str(",\"availability_mode\":\"all\",\"availability\":[{\"topic\":");
        json_escape(&self.availability_topic, &mut j);
        j.push_str(",\"payload_available\":\"online\",\"payload_not_available\":\"offline\"}");
        if let Some(ref bridge_avail) = self.bridge_availability_topic {
            j.push_str(",{\"topic\":");
            json_escape(bridge_avail, &mut j);
            j.push_str(",\"payload_available\":\"online\",\"payload_not_available\":\"offline\"}");
        }
        j.push(']');

        if self.component == HaComponent::BinarySensor {
            j.push_str(",\"payload_on\":\"ON\",\"payload_off\":\"OFF\"");
        }
        if let Some(ref dc) = self.device_class {
            j.push_str(",\"device_class\":");
            json_escape(dc, &mut j);
        }
        if let Some(ref unit) = self.unit_of_measurement {
            j.push_str(",\"unit_of_measurement\":");
            json_escape(unit, &mut j);
        }
        if let Some(ref sc) = self.state_class {
            j.push_str(",\"state_class\":");
            json_escape(sc, &mut j);
        }
        j.push_str(",\"device\":{\"identifiers\":[");
        json_escape(&self.device.identifier, &mut j);
        j.push_str("],\"name\":");
        json_escape(&self.device.name, &mut j);
        j.push_str(",\"manufacturer\":");
        json_escape(&self.device.manufacturer, &mut j);
        j.push_str(",\"model\":");
        json_escape(&self.device.model, &mut j);
        j.push_str("}}");
        Ok((topic, j))
    }
}

/// Thin Home Assistant MQTT bridge wrapping [`MqttClient`] with LWT bridge availability and
/// explicit `Unknown`/`Stale -> offline` semantics (never publishing `0` or `"OFF"` for missing data).
pub struct HomeAssistantBridge {
    client: MqttClient,
    bridge_availability_topic: String,
}

impl HomeAssistantBridge {
    pub fn connect(
        addr: SocketAddr,
        node_id: &str,
        keep_alive_secs: u16,
        username: Option<&str>,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        let client_id = format!("neuron-{node_id}-{}", std::process::id());
        Self::connect_with_client_id(
            addr,
            node_id,
            &client_id,
            keep_alive_secs,
            username,
            password,
            timeout,
        )
    }

    /// Connect using an explicit MQTT `client_id` (preventing broker eviction when multiple
    /// processes share a logical `node_id`).
    pub fn connect_with_client_id(
        addr: SocketAddr,
        node_id: &str,
        client_id: &str,
        keep_alive_secs: u16,
        username: Option<&str>,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self> {
        if !is_valid_ha_segment(node_id) {
            bail!("invalid Home Assistant node_id '{node_id}'");
        }
        let bridge_availability_topic = format!("neuron/{node_id}/status");
        let will = MqttWill {
            topic: &bridge_availability_topic,
            payload: HA_PAYLOAD_NOT_AVAILABLE.as_bytes(),
            qos: MqttQos::AtLeastOnce,
            retain: true,
        };
        let mut client = MqttClient::connect_with_will(
            addr,
            client_id,
            keep_alive_secs,
            username,
            password,
            Some(will),
            timeout,
        )?;
        client.publish_qos1(
            &bridge_availability_topic,
            HA_PAYLOAD_AVAILABLE.as_bytes(),
            true,
        )?;
        Ok(Self {
            client,
            bridge_availability_topic,
        })
    }

    #[must_use]
    pub fn bridge_availability_topic(&self) -> &str {
        &self.bridge_availability_topic
    }

    pub fn register_entity(&mut self, cfg: &HaEntityConfig) -> Result<()> {
        let (topic, payload) = cfg.build_discovery()?;
        self.client.publish_qos1(&topic, payload.as_bytes(), true)?;
        Ok(())
    }

    /// Publish a `ThresholdEvent` to Home Assistant:
    /// - `Active` / `Inactive` -> entity availability `"online"` + state `"ON"` / `"OFF"`
    /// - `Stale` / `Unknown` -> entity availability `"offline"` ONLY (never lies with `"OFF"`/`0`)
    pub fn publish_threshold_event(
        &mut self,
        entity: &HaEntityConfig,
        ev: &crate::physical_world::ThresholdEvent,
    ) -> Result<()> {
        match ev.state {
            crate::physical_world::ThresholdState::Active => {
                self.client.publish_qos1(
                    &entity.availability_topic,
                    HA_PAYLOAD_AVAILABLE.as_bytes(),
                    true,
                )?;
                self.client
                    .publish_qos1(&entity.state_topic, HA_PAYLOAD_ON.as_bytes(), true)?;
            }
            crate::physical_world::ThresholdState::Inactive => {
                self.client.publish_qos1(
                    &entity.availability_topic,
                    HA_PAYLOAD_AVAILABLE.as_bytes(),
                    true,
                )?;
                self.client
                    .publish_qos1(&entity.state_topic, HA_PAYLOAD_OFF.as_bytes(), true)?;
            }
            crate::physical_world::ThresholdState::Stale
            | crate::physical_world::ThresholdState::Unknown => {
                self.client.publish_qos1(
                    &entity.availability_topic,
                    HA_PAYLOAD_NOT_AVAILABLE.as_bytes(),
                    true,
                )?;
            }
        }
        Ok(())
    }

    /// Publish a physical numeric reading (e.g. Decent Scale grams, BTHome °C, Victron W).
    /// `None` or non-finite values mark the entity `"offline"` without overwriting `state_topic` with `0`.
    pub fn publish_sensor_reading(
        &mut self,
        entity: &HaEntityConfig,
        value: Option<f64>,
    ) -> Result<()> {
        match value {
            Some(v) if v.is_finite() => {
                self.client.publish_qos1(
                    &entity.availability_topic,
                    HA_PAYLOAD_AVAILABLE.as_bytes(),
                    true,
                )?;
                struct StackFmt<const N: usize> {
                    buf: [u8; N],
                    len: usize,
                }
                impl<const N: usize> std::fmt::Write for StackFmt<N> {
                    fn write_str(&mut self, s: &str) -> std::fmt::Result {
                        let b = s.as_bytes();
                        if self.len + b.len() > N {
                            return Err(std::fmt::Error);
                        }
                        self.buf[self.len..self.len + b.len()].copy_from_slice(b);
                        self.len += b.len();
                        Ok(())
                    }
                }
                let mut fmt_buf = StackFmt::<48> { buf: [0u8; 48], len: 0 };
                use std::fmt::Write as _;
                if write!(&mut fmt_buf, "{v:.3}").is_ok() {
                    self.client.publish_qos1(
                        &entity.state_topic,
                        &fmt_buf.buf[..fmt_buf.len],
                        true,
                    )?;
                } else {
                    let formatted = format!("{v:.3}");
                    self.client
                        .publish_qos1(&entity.state_topic, formatted.as_bytes(), true)?;
                }
            }
            _ => {
                self.client.publish_qos1(
                    &entity.availability_topic,
                    HA_PAYLOAD_NOT_AVAILABLE.as_bytes(),
                    true,
                )?;
            }
        }
        Ok(())
    }

    /// Gracefully mark the Neuron bridge `"offline"` (since clean `DISCONNECT` suppresses LWT)
    /// and close the MQTT session.
    pub fn disconnect(mut self) -> Result<()> {
        let _ = self.client.publish_qos1(
            &self.bridge_availability_topic,
            HA_PAYLOAD_NOT_AVAILABLE.as_bytes(),
            true,
        );
        self.client.disconnect()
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

    #[test]
    fn mqtt_311_protocol_invariants_and_ha_discovery_escaping() {
        // Password without username rejected (§3.1.2.9)
        assert!(encode_connect("cid", 60, None, Some("secret")).is_err());
        // Zero packet ID rejected on encode & decode (§2.3.1)
        assert!(encode_publish("a/b", b"1", MqttQos::AtLeastOnce, false, Some(0)).is_err());
        assert!(encode_subscribe(0, "a/+", MqttQos::AtMostOnce).is_err());
        assert!(decode_packet(&[0x40, 0x02, 0x00, 0x00]).is_err());
        // Wildcard validation (§4.7.1)
        assert!(validate_topic_filter("neuron/+/state").is_ok());
        assert!(validate_topic_filter("neuron/#").is_ok());
        assert!(validate_topic_filter("neuron/#/state").is_err());
        assert!(validate_topic_filter("neuron/a+b/state").is_err());
        // Embedded NUL in inbound string rejected (§1.5.3)
        assert!(decode_packet(&[0x30, 0x05, 0x00, 0x03, b'a', 0x00, b'b']).is_err());
        // QoS 0 with DUP=1 rejected (§3.3.1.2)
        assert!(decode_packet(&[0x38, 0x03, 0x00, 0x01, b'a']).is_err());
        // Non-zero flags on PINGRESP rejected (§2.2.2)
        assert!(decode_packet(&[0xD1, 0x00]).is_err());
        // HA discovery segment injection blocked
        assert!(ha_discovery_topic_checked("sensor", "bad/node", "scale").is_err());

        // HA discovery JSON escapes quotes/control chars and emits availability_mode=all
        let cfg = HaEntityConfig {
            component: HaComponent::Sensor,
            node_id: "kitchen_station".into(),
            object_id: "decent_scale_g".into(),
            unique_id: "neuron_kitchen_decent_scale_g".into(),
            name: "Kitchen \"Espresso\" Scale".into(),
            state_topic: "neuron/kitchen_station/decent_scale_g/state".into(),
            availability_topic: "neuron/kitchen_station/decent_scale_g/availability".into(),
            bridge_availability_topic: Some("neuron/kitchen_station/status".into()),
            device_class: Some("weight".into()),
            unit_of_measurement: Some("g".into()),
            state_class: Some("measurement".into()),
            device: HaDeviceInfo {
                identifier: "neuron_kitchen_station".into(),
                name: "Neuron Kitchen Station".into(),
                manufacturer: "Woflo Labs".into(),
                model: "Neuron Universal Spine".into(),
            },
        };
        let (topic, json) = cfg.build_discovery().unwrap();
        assert_eq!(topic, "homeassistant/sensor/kitchen_station/decent_scale_g/config");
        assert!(json.contains(r#"\"Espresso\""#));
        assert!(json.contains(r#""availability_mode":"all""#));
        assert!(json.contains(r#""unit_of_measurement":"g""#));
    }

    #[test]
    fn ha_bridge_live_loopback_lwt_discovery_stale_and_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let read_next = |s: &mut TcpStream| -> MqttPacket {
                let mut hdr = [0u8; 1];
                s.read_exact(&mut hdr).unwrap();
                let mut var = [0u8; 4];
                let mut vlen = 0usize;
                loop {
                    let mut b = [0u8; 1];
                    s.read_exact(&mut b).unwrap();
                    var[vlen] = b[0];
                    vlen += 1;
                    if (b[0] & 0x80) == 0 {
                        break;
                    }
                }
                let (rem, _) = decode_varint(&var[..vlen]).unwrap();
                let mut full = Vec::with_capacity(1 + vlen + rem);
                full.push(hdr[0]);
                full.extend_from_slice(&var[..vlen]);
                let start = full.len();
                full.resize(start + rem, 0);
                s.read_exact(&mut full[start..]).unwrap();
                decode_packet(&full).unwrap().0
            };

            // 1. CONNECT with LWT flags (clean_session=0x02 | will_flag=0x04 | will_qos1=0x08 | will_retain=0x20 = 0x2E)
            let n = sock.read(&mut buf).unwrap();
            assert_eq!(buf[0], 0x10);
            assert!(n > 20);
            assert!(buf[..n].windows(b"neuron/kitchen/status".len()).any(|w| w == b"neuron/kitchen/status"));
            assert!(buf[..n].windows(b"offline".len()).any(|w| w == b"offline"));
            sock.write_all(&[0x20, 0x02, 0x00, 0x00]).unwrap();

            // Helper: expect PUBLISH QoS 1 retained, reply PUBACK, return (topic, payload)
            let expect_pub = |s: &mut TcpStream| -> (String, String) {
                match read_next(s) {
                    MqttPacket::Publish { topic, payload, packet_id: Some(pid), retain, .. } => {
                        assert!(retain, "HA bridge publishes should be retained for {topic}");
                        s.write_all(&encode_puback(pid)).unwrap();
                        (topic, String::from_utf8(payload).unwrap())
                    }
                    other => panic!("expected retained QoS 1 PUBLISH, got {other:?}"),
                }
            };

            // 2. Bridge online announcement
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/status".into(), "online".into()));
            // 3. Entity discovery config
            let (disc_topic, disc_json) = expect_pub(&mut sock);
            assert_eq!(disc_topic, "homeassistant/binary_sensor/kitchen/target_weight/config");
            assert!(disc_json.contains(r#""availability_mode":"all""#));
            // 4. Threshold Active -> online + ON
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/target_weight/availability".into(), "online".into()));
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/target_weight/state".into(), "ON".into()));
            // 5. Threshold Stale -> offline ONLY (must NOT publish OFF or 0 to state_topic!)
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/target_weight/availability".into(), "offline".into()));
            // 6. Sensor finite -> online + formatted value
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/scale_g/availability".into(), "online".into()));
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/scale_g/state".into(), "250.500".into()));
            // 7. Sensor NaN -> offline ONLY
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/scale_g/availability".into(), "offline".into()));
            // 8. Graceful disconnect -> bridge offline + DISCONNECT
            assert_eq!(expect_pub(&mut sock), ("neuron/kitchen/status".into(), "offline".into()));
            assert_eq!(read_next(&mut sock), MqttPacket::Disconnect);
        });

        let mut bridge = HomeAssistantBridge::connect(
            addr,
            "kitchen",
            60,
            None,
            None,
            Duration::from_secs(2),
        )
        .unwrap();
        let dev = HaDeviceInfo {
            identifier: "neuron_kitchen".into(),
            name: "Neuron Kitchen".into(),
            manufacturer: "Woflo Labs".into(),
            model: "Neuron Universal Spine".into(),
        };
        let bin_cfg = HaEntityConfig {
            component: HaComponent::BinarySensor,
            node_id: "kitchen".into(),
            object_id: "target_weight".into(),
            unique_id: "neuron_kitchen_target_weight".into(),
            name: "Target Weight Reached".into(),
            state_topic: "neuron/kitchen/target_weight/state".into(),
            availability_topic: "neuron/kitchen/target_weight/availability".into(),
            bridge_availability_topic: Some(bridge.bridge_availability_topic().to_string()),
            device_class: None,
            unit_of_measurement: None,
            state_class: None,
            device: dev.clone(),
        };
        let sens_cfg = HaEntityConfig {
            component: HaComponent::Sensor,
            node_id: "kitchen".into(),
            object_id: "scale_g".into(),
            unique_id: "neuron_kitchen_scale_g".into(),
            name: "Scale Grams".into(),
            state_topic: "neuron/kitchen/scale_g/state".into(),
            availability_topic: "neuron/kitchen/scale_g/availability".into(),
            bridge_availability_topic: Some(bridge.bridge_availability_topic().to_string()),
            device_class: Some("weight".into()),
            unit_of_measurement: Some("g".into()),
            state_class: Some("measurement".into()),
            device: dev,
        };
        bridge.register_entity(&bin_cfg).unwrap();
        bridge
            .publish_threshold_event(
                &bin_cfg,
                &crate::physical_world::ThresholdEvent {
                    rule_id: "target_weight".into(),
                    metric: "scale.grams".into(),
                    value: Some(250.0),
                    active: true,
                    state: crate::physical_world::ThresholdState::Active,
                },
            )
            .unwrap();
        bridge
            .publish_threshold_event(
                &bin_cfg,
                &crate::physical_world::ThresholdEvent {
                    rule_id: "target_weight".into(),
                    metric: "scale.grams".into(),
                    value: None,
                    active: false,
                    state: crate::physical_world::ThresholdState::Stale,
                },
            )
            .unwrap();
        bridge.publish_sensor_reading(&sens_cfg, Some(250.5)).unwrap();
        bridge.publish_sensor_reading(&sens_cfg, Some(f64::NAN)).unwrap();
        bridge.disconnect().unwrap();
        server.join().unwrap();
    }
}
