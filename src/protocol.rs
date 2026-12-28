use anyhow::{Result, bail};

pub const ROLI_SYSEX_HEADER: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x77];
pub const SERIAL_DUMP_REQUEST: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x78, 0x3f, 0xf7];
pub const SERIAL_DUMP_RESPONSE_HEADER: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x78];

const PROTOCOL_VERSION: u32 = 1;
const MAX_BLOCKS_IN_TOPOLOGY_PACKET: u32 = 6;
const MAX_CONNECTIONS_IN_TOPOLOGY_PACKET: u32 = 24;

const TOPOLOGY_DEVICE_BITS: usize = 16 * 7 + 7 + 5 + 1;
const TOPOLOGY_CONNECTION_BITS: usize = 7 + 5 + 7 + 5;
const TOUCH_BODY_BITS: usize = 5 + 5 + 12 + 12 + 8;
const TOUCH_VELOCITY_BODY_BITS: usize = TOUCH_BODY_BITS + 8 + 8 + 8;
const BUTTON_TIMESTAMP_BITS: usize = 5;
const BUTTON_ID_BITS: usize = 12;
const FIRMWARE_UPDATE_ACK_BITS: usize = 7 + 32;

pub fn checksum(payload: &[u8]) -> u8 {
    let mut c = payload.len() as u8;
    for value in payload {
        c = c.wrapping_mul(3).wrapping_add(*value);
    }
    c & 0x7f
}

#[derive(Debug, Clone)]
pub struct Packed7BitWriter {
    data: Vec<u8>,
    bits_in_current_byte: usize,
}

impl Packed7BitWriter {
    pub fn new() -> Self {
        Self {
            data: vec![0],
            bits_in_current_byte: 0,
        }
    }

    pub fn write_bits(&mut self, mut value: u32, mut bits: usize) {
        while bits > 0 {
            let available = 7 - self.bits_in_current_byte;
            let take = available.min(bits);
            let mask = (1u32 << take) - 1;
            let last = self.data.len() - 1;
            self.data[last] |= ((value & mask) as u8) << self.bits_in_current_byte;
            value >>= take;
            bits -= take;
            self.bits_in_current_byte += take;
            if self.bits_in_current_byte == 7 {
                self.bits_in_current_byte = 0;
                self.data.push(0);
            }
        }
    }

    pub fn has_capacity(&self, capacity_bytes: usize, bits_needed: usize) -> bool {
        let bytes_written = self.data.len().saturating_sub(1);
        let total_bits = (bytes_written + 2) * 7 + self.bits_in_current_byte + bits_needed;
        total_bits <= capacity_bytes * 7
    }

    pub fn into_bytes(mut self) -> Vec<u8> {
        if self.bits_in_current_byte == 0 && self.data.len() > 1 {
            self.data.pop();
        }
        self.data
    }
}

#[derive(Debug, Clone)]
pub struct Packed7BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit_offset: usize,
}

impl<'a> Packed7BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit_offset: 0,
        }
    }

    pub fn remaining_bits(&self) -> usize {
        self.data.len().saturating_sub(self.pos) * 7usize - self.bit_offset
    }

    pub fn read_bits(&mut self, mut bits: usize) -> Option<u32> {
        if self.remaining_bits() < bits {
            return None;
        }

        let mut value = 0u32;
        let mut read = 0usize;
        while bits > 0 {
            let available = 7 - self.bit_offset;
            let take = available.min(bits);
            let mask = (1u8 << take) - 1;
            value |= (((self.data[self.pos] >> self.bit_offset) & mask) as u32) << read;
            read += take;
            bits -= take;
            self.bit_offset += take;
            if self.bit_offset == 7 {
                self.bit_offset = 0;
                self.pos += 1;
            }
        }
        Some(value)
    }

    pub fn skip_bits(&mut self, mut bits: usize) -> bool {
        if self.remaining_bits() < bits {
            return false;
        }
        while bits > 0 {
            let take = bits.min(32);
            self.read_bits(take);
            bits -= take;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceMessage {
    TopologyBegin,
    TopologyExtend,
    TopologyDevice {
        index: u8,
        serial: String,
        battery_level: u8,
        battery_charging: bool,
    },
    TopologyEnd,
    PacketAck {
        device_index: u8,
        counter: u16,
    },
    ProgramEvent {
        device_index: u8,
        data: [u32; 3],
    },
    Button {
        device_index: u8,
        id: u16,
        pressed: bool,
    },
    ApiActivity {
        device_index: u8,
    },
}

fn is_mac_address(bytes: &[u8]) -> bool {
    if bytes.len() != 17 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        if index % 3 == 2 {
            if *byte != b':' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

pub fn parse_serial_response(data: &[u8]) -> Option<String> {
    if !data.starts_with(SERIAL_DUMP_RESPONSE_HEADER) || data.last().copied() != Some(0xf7) {
        return None;
    }

    let body = &data[SERIAL_DUMP_RESPONSE_HEADER.len()..data.len() - 1];
    let mac_offset = body.windows(17).position(is_mac_address)?;
    let start = mac_offset + 17;
    let end = start + 16;
    let serial_bytes = body.get(start..end)?;
    if !serial_bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
    {
        return None;
    }
    std::str::from_utf8(serial_bytes).ok().map(str::to_string)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketDecodeIssue {
    NotRoliSysex,
    ChecksumMismatch { expected: u8, actual: u8 },
    TruncatedTimestamp,
    UnknownMessageKind { kind: u32, remaining_bits: usize },
    TruncatedMessage { kind: u32, remaining_bits: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPacket {
    pub device_index: Option<u8>,
    pub timestamp: Option<u32>,
    pub messages: Vec<DeviceMessage>,
    pub issue: Option<PacketDecodeIssue>,
}

#[allow(dead_code)]
pub fn decode_packet(data: &[u8]) -> Result<Vec<DeviceMessage>> {
    Ok(decode_packet_detailed(data)?.messages)
}

pub fn decode_packet_detailed(data: &[u8]) -> Result<DecodedPacket> {
    if data.len() < ROLI_SYSEX_HEADER.len() + 3
        || !data.starts_with(ROLI_SYSEX_HEADER)
        || data.last().copied() != Some(0xf7)
    {
        return Ok(DecodedPacket {
            device_index: None,
            timestamp: None,
            messages: Vec::new(),
            issue: Some(PacketDecodeIssue::NotRoliSysex),
        });
    }

    let device_index = data[ROLI_SYSEX_HEADER.len()] & 0x3f;
    let payload = &data[ROLI_SYSEX_HEADER.len() + 1..data.len() - 2];
    let expected = checksum(payload);
    let actual = data[data.len() - 2];
    if expected != actual {
        return Ok(DecodedPacket {
            device_index: Some(device_index),
            timestamp: None,
            messages: Vec::new(),
            issue: Some(PacketDecodeIssue::ChecksumMismatch { expected, actual }),
        });
    }

    let mut reader = Packed7BitReader::new(payload);
    let Some(timestamp) = reader.read_bits(32) else {
        return Ok(DecodedPacket {
            device_index: Some(device_index),
            timestamp: None,
            messages: Vec::new(),
            issue: Some(PacketDecodeIssue::TruncatedTimestamp),
        });
    };

    let mut messages = Vec::new();
    let mut issue = None;
    while reader.remaining_bits() >= 7 {
        let Some(kind) = reader.read_bits(7) else {
            break;
        };
        if kind == 0 {
            break;
        }

        match kind {
            0x01 => {
                if !decode_topology(&mut reader, &mut messages, true)? {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
            }
            0x04 => {
                if !decode_topology(&mut reader, &mut messages, false)? {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
            }
            0x05 => {
                let Some(version) = reader.read_bits(8) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                if version > PROTOCOL_VERSION {
                    bail!("unsupported BLOCKS protocol version {version}");
                }
                messages.push(DeviceMessage::TopologyEnd);
            }
            0x06 | 0x07 => {
                // DEVICE_VERSION / DEVICE_NAME: 7-bit topology index + 7-bit length + length * 7-bit chars
                let (Some(_index), Some(len)) = (reader.read_bits(7), reader.read_bits(7)) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                if !reader.skip_bits(len as usize * 7) {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
            }
            0x02 => {
                let Some(counter) = reader.read_bits(10) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                messages.push(DeviceMessage::PacketAck {
                    device_index,
                    counter: counter as u16,
                });
            }
            0x03 => {
                if !reader.skip_bits(FIRMWARE_UPDATE_ACK_BITS) {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
                messages.push(DeviceMessage::ApiActivity { device_index });
            }
            0x10..=0x12 => {
                if !reader.skip_bits(TOUCH_BODY_BITS) {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
                messages.push(DeviceMessage::ApiActivity { device_index });
            }
            0x13..=0x15 => {
                if !reader.skip_bits(TOUCH_VELOCITY_BODY_BITS) {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
                messages.push(DeviceMessage::ApiActivity { device_index });
            }
            0x18 => {
                let Some(cmd) = reader.read_bits(4) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                let ok = match cmd {
                    0x00 => reader.skip_bits(8 + 32),           // SET_CONFIG
                    0x04 => reader.skip_bits(8 + 32 + 32 + 32), // UPDATE_CONFIG
                    0x07 | 0x09 => true,                        // FACTORY_SYNC_END / RESET
                    _ => false,
                };
                if !ok {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                }
                messages.push(DeviceMessage::ApiActivity { device_index });
            }
            0x20 | 0x21 => {
                let (Some(_timestamp), Some(id)) = (
                    reader.read_bits(BUTTON_TIMESTAMP_BITS),
                    reader.read_bits(BUTTON_ID_BITS),
                ) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                messages.push(DeviceMessage::Button {
                    device_index,
                    id: id as u16,
                    pressed: kind == 0x20,
                });
            }
            0x28 => {
                let (Some(a), Some(b), Some(c)) = (
                    reader.read_bits(32),
                    reader.read_bits(32),
                    reader.read_bits(32),
                ) else {
                    issue = Some(PacketDecodeIssue::TruncatedMessage {
                        kind,
                        remaining_bits: reader.remaining_bits(),
                    });
                    break;
                };
                messages.push(DeviceMessage::ProgramEvent {
                    device_index,
                    data: [a, b, c],
                });
            }
            0x30 => {
                // LOG_MESSAGE consumes the rest of the packet in 7-bit ASCII characters.
                while reader.remaining_bits() >= 7 {
                    let _ = reader.read_bits(7);
                }
                messages.push(DeviceMessage::ApiActivity { device_index });
            }
            _ => {
                issue = Some(PacketDecodeIssue::UnknownMessageKind {
                    kind,
                    remaining_bits: reader.remaining_bits(),
                });
                break;
            }
        }
    }

    Ok(DecodedPacket {
        device_index: Some(device_index),
        timestamp: Some(timestamp),
        messages,
        issue,
    })
}

fn decode_topology(
    reader: &mut Packed7BitReader<'_>,
    messages: &mut Vec<DeviceMessage>,
    is_new_topology: bool,
) -> Result<bool> {
    if reader.remaining_bits() < 8 + 7 + 8 {
        return Ok(false);
    }

    let version = reader.read_bits(8).expect("checked remaining_bits");
    if version > PROTOCOL_VERSION {
        bail!("unsupported BLOCKS protocol version {version}");
    }
    let device_count = reader.read_bits(7).expect("checked remaining_bits");
    let connection_count = reader.read_bits(8).expect("checked remaining_bits");

    let body_bits = device_count as usize * TOPOLOGY_DEVICE_BITS
        + connection_count as usize * TOPOLOGY_CONNECTION_BITS;
    if reader.remaining_bits() < body_bits {
        return Ok(false);
    }

    if is_new_topology {
        messages.push(DeviceMessage::TopologyBegin);
    } else {
        messages.push(DeviceMessage::TopologyExtend);
    }

    for _ in 0..device_count {
        let mut chars = Vec::with_capacity(16);
        for _ in 0..16 {
            chars.push(reader.read_bits(7).expect("checked body_bits") as u8);
        }
        let serial = String::from_utf8_lossy(&chars)
            .trim_matches(char::from(0))
            .to_string();
        let index = reader.read_bits(7).expect("checked body_bits") as u8;
        let battery_level = reader.read_bits(5).expect("checked body_bits") as u8;
        let battery_charging = reader.read_bits(1).expect("checked body_bits") != 0;
        messages.push(DeviceMessage::TopologyDevice {
            index,
            serial,
            battery_level,
            battery_charging,
        });
    }

    for _ in 0..connection_count {
        let _ = reader.skip_bits(TOPOLOGY_CONNECTION_BITS);
    }

    if device_count < MAX_BLOCKS_IN_TOPOLOGY_PACKET
        && connection_count < MAX_CONNECTIONS_IN_TOPOLOGY_PACKET
    {
        messages.push(DeviceMessage::TopologyEnd);
    }
    Ok(true)
}

fn build_with_payload(device_index: u8, writer: Packed7BitWriter) -> Vec<u8> {
    let payload = writer.into_bytes();
    let mut packet = Vec::with_capacity(ROLI_SYSEX_HEADER.len() + payload.len() + 3);
    packet.extend_from_slice(ROLI_SYSEX_HEADER);
    packet.push(device_index & 0x3f);
    packet.extend_from_slice(&payload);
    packet.push(checksum(&payload));
    packet.push(0xf7);
    packet
}

pub fn build_device_command(device_index: u8, command: u32) -> Vec<u8> {
    let mut writer = Packed7BitWriter::new();
    writer.write_bits(0x01, 7);
    writer.write_bits(command, 9);
    build_with_payload(device_index, writer)
}

pub fn build_request_topology(device_index: u8) -> Vec<u8> {
    build_device_command(device_index, 0x01)
}

pub fn build_begin_api_mode(device_index: u8) -> Vec<u8> {
    build_device_command(device_index, 0x00)
}

pub fn build_end_api_mode(device_index: u8) -> Vec<u8> {
    build_device_command(device_index, 0x02)
}

pub fn build_ping(device_index: u8) -> Vec<u8> {
    build_device_command(device_index, 0x03)
}

pub fn build_shared_data_change(
    device_index: u8,
    packet_index: u16,
    body: impl FnOnce(&mut Packed7BitWriter),
) -> Vec<u8> {
    let mut writer = Packed7BitWriter::new();
    writer.write_bits(0x02, 7);
    writer.write_bits(packet_index as u32, 16);
    body(&mut writer);
    build_with_payload(device_index, writer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrap_device_packet(device_index: u8, writer: Packed7BitWriter) -> Vec<u8> {
        let payload = writer.into_bytes();
        let mut packet = Vec::new();
        packet.extend_from_slice(ROLI_SYSEX_HEADER);
        packet.push(device_index & 0x3f);
        packet.extend_from_slice(&payload);
        packet.push(checksum(&payload));
        packet.push(0xf7);
        packet
    }

    #[test]
    fn writer_round_trips_across_7_bit_boundary() {
        let mut writer = Packed7BitWriter::new();
        writer.write_bits(0x7f, 7);
        writer.write_bits(0xab, 8);
        let data = writer.into_bytes();
        let mut reader = Packed7BitReader::new(&data);
        assert_eq!(reader.read_bits(7), Some(0x7f));
        assert_eq!(reader.read_bits(8), Some(0xab));
    }

    #[test]
    fn serial_parser_accepts_any_mac_oui() {
        let mut standard = SERIAL_DUMP_RESPONSE_HEADER.to_vec();
        standard.extend_from_slice(b"48:B6:20:AA:BB:CCLKB1234567890123");
        standard.push(0xf7);
        assert_eq!(
            parse_serial_response(&standard).as_deref(),
            Some("LKB1234567890123")
        );

        let mut other_oui = SERIAL_DUMP_RESPONSE_HEADER.to_vec();
        other_oui.extend_from_slice(b"xx00:11:22:33:44:55LKB9999888877776zz");
        other_oui.push(0xf7);
        assert_eq!(
            parse_serial_response(&other_oui).as_deref(),
            Some("LKB9999888877776")
        );
    }

    #[test]
    fn decode_packet_preserves_ack_and_program_event_after_button_and_touch() {
        let mut writer = Packed7BitWriter::new();
        writer.write_bits(12345, 32); // timestamp
        // Button down (0x20): 5-bit offset + 12-bit button id
        writer.write_bits(0x20, 7);
        writer.write_bits(1, 5);
        writer.write_bits(7, 12);
        // Touch start (0x10): 5 + 5 + 12 + 12 + 8 bits
        writer.write_bits(0x10, 7);
        writer.write_bits(0, 5);
        writer.write_bits(0, 5);
        writer.write_bits(100, 12);
        writer.write_bits(200, 12);
        writer.write_bits(50, 8);
        // PacketAck (0x02): 10-bit counter = 42
        writer.write_bits(0x02, 7);
        writer.write_bits(42, 10);
        // ProgramEvent (0x28): three 32-bit ints
        writer.write_bits(0x28, 7);
        writer.write_bits(1, 32);
        writer.write_bits(12, 32);
        writer.write_bits(100, 32);

        let packet = wrap_device_packet(3, writer);
        let messages = decode_packet(&packet).unwrap();
        assert_eq!(
            messages,
            vec![
                DeviceMessage::Button {
                    device_index: 3,
                    id: 7,
                    pressed: true
                },
                DeviceMessage::ApiActivity { device_index: 3 },
                DeviceMessage::PacketAck {
                    device_index: 3,
                    counter: 42
                },
                DeviceMessage::ProgramEvent {
                    device_index: 3,
                    data: [1, 12, 100]
                },
            ]
        );
    }

    #[test]
    fn decode_topology_distinguishes_begin_and_extend_and_rejects_truncation() {
        // Truncated topology packet declaring 2 devices but containing no device bytes.
        let mut truncated = Packed7BitWriter::new();
        truncated.write_bits(0, 32);
        truncated.write_bits(0x01, 7);
        truncated.write_bits(1, 8); // protocol version
        truncated.write_bits(2, 7); // device count
        truncated.write_bits(0, 8); // connection count
        let packet = wrap_device_packet(0, truncated);
        assert!(decode_packet(&packet).unwrap().is_empty());

        // Topology extend (0x04) with 1 device
        let mut extend = Packed7BitWriter::new();
        extend.write_bits(0, 32);
        extend.write_bits(0x04, 7);
        extend.write_bits(1, 8);
        extend.write_bits(1, 7);
        extend.write_bits(0, 8);
        for byte in b"LKB0000000000002" {
            extend.write_bits(*byte as u32, 7);
        }
        extend.write_bits(2, 7); // index
        extend.write_bits(20, 5); // battery
        extend.write_bits(1, 1); // charging
        let packet = wrap_device_packet(0, extend);
        let messages = decode_packet(&packet).unwrap();
        assert_eq!(
            messages,
            vec![
                DeviceMessage::TopologyExtend,
                DeviceMessage::TopologyDevice {
                    index: 2,
                    serial: "LKB0000000000002".to_string(),
                    battery_level: 20,
                    battery_charging: true,
                },
                DeviceMessage::TopologyEnd,
            ]
        );
    }
}
