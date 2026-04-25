use anyhow::{Result, bail};

pub const ROLI_SYSEX_HEADER: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x77];
pub const SERIAL_DUMP_REQUEST: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x78, 0x3f, 0xf7];
pub const SERIAL_DUMP_RESPONSE_HEADER: &[u8] = &[0xf0, 0x00, 0x21, 0x10, 0x78];
pub const MAC_PREFIX: &[u8] = b"48:B6:20:";

const PROTOCOL_VERSION: u32 = 1;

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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceMessage {
    TopologyBegin,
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
    ApiActivity {
        device_index: u8,
    },
}

pub fn parse_serial_response(data: &[u8]) -> Option<String> {
    if !data.starts_with(SERIAL_DUMP_RESPONSE_HEADER) {
        return None;
    }
    let start = data
        .windows(MAC_PREFIX.len())
        .position(|window| window == MAC_PREFIX)?
        + 17;
    let end = start + 16;
    let serial = data.get(start..end)?;
    std::str::from_utf8(serial).ok().map(str::to_string)
}

pub fn decode_packet(data: &[u8]) -> Result<Vec<DeviceMessage>> {
    if data.len() < ROLI_SYSEX_HEADER.len() + 3
        || !data.starts_with(ROLI_SYSEX_HEADER)
        || data.last().copied() != Some(0xf7)
    {
        return Ok(Vec::new());
    }

    let device_index = data[ROLI_SYSEX_HEADER.len()] & 0x3f;
    let payload = &data[ROLI_SYSEX_HEADER.len() + 1..data.len() - 2];
    if checksum(payload) != data[data.len() - 2] {
        return Ok(Vec::new());
    }

    let mut reader = Packed7BitReader::new(payload);
    let Some(_timestamp) = reader.read_bits(32) else {
        return Ok(Vec::new());
    };

    let mut messages = Vec::new();
    while reader.remaining_bits() >= 7 {
        let Some(kind) = reader.read_bits(7) else {
            break;
        };
        if kind == 0 {
            break;
        }

        match kind {
            0x01 | 0x04 => decode_topology(&mut reader, &mut messages)?,
            0x05 => {
                let _ = reader.read_bits(8);
                messages.push(DeviceMessage::TopologyEnd);
            }
            0x02 => {
                if let Some(counter) = reader.read_bits(10) {
                    messages.push(DeviceMessage::PacketAck {
                        device_index,
                        counter: counter as u16,
                    });
                }
            }
            0x03 => messages.push(DeviceMessage::ApiActivity { device_index }),
            0x28 => {
                let (Some(a), Some(b), Some(c)) = (
                    reader.read_bits(32),
                    reader.read_bits(32),
                    reader.read_bits(32),
                ) else {
                    break;
                };
                messages.push(DeviceMessage::ProgramEvent {
                    device_index,
                    data: [a, b, c],
                });
            }
            0x10..=0x15 | 0x18 | 0x20 | 0x21 | 0x30 => {
                messages.push(DeviceMessage::ApiActivity { device_index });
                break;
            }
            _ => break,
        }
    }

    Ok(messages)
}

fn decode_topology(
    reader: &mut Packed7BitReader<'_>,
    messages: &mut Vec<DeviceMessage>,
) -> Result<()> {
    let Some(version) = reader.read_bits(8) else {
        return Ok(());
    };
    if version > PROTOCOL_VERSION {
        bail!("unsupported BLOCKS protocol version {version}");
    }
    let Some(device_count) = reader.read_bits(7) else {
        return Ok(());
    };
    let Some(connection_count) = reader.read_bits(8) else {
        return Ok(());
    };

    messages.push(DeviceMessage::TopologyBegin);
    for _ in 0..device_count {
        let mut chars = Vec::with_capacity(16);
        for _ in 0..16 {
            chars.push(reader.read_bits(7).unwrap_or(0) as u8);
        }
        let serial = String::from_utf8_lossy(&chars)
            .trim_matches(char::from(0))
            .to_string();
        let index = reader.read_bits(7).unwrap_or(0) as u8;
        let battery_level = reader.read_bits(5).unwrap_or(0) as u8;
        let battery_charging = reader.read_bits(1).unwrap_or(0) != 0;
        messages.push(DeviceMessage::TopologyDevice {
            index,
            serial,
            battery_level,
            battery_charging,
        });
    }

    for _ in 0..connection_count {
        let _ = reader.read_bits(7);
        let _ = reader.read_bits(5);
        let _ = reader.read_bits(7);
        let _ = reader.read_bits(5);
    }
    messages.push(DeviceMessage::TopologyEnd);
    Ok(())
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
}
