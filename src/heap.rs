use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::protocol::{Packed7BitWriter, build_shared_data_change};

const UNKNOWN: u16 = 0x100;
const MAX_IN_FLIGHT_BYTES: usize = 200;
const MAX_PACKET_BYTES: usize = 194;
const COUNTER_MASK: u16 = 0x03ff;
const RETRANSMIT_AFTER: Duration = Duration::from_millis(250);

const FEW_MAX: usize = 15;
const MANY_MAX: usize = 255;
const COALESCE_THRESHOLD: usize = 32;
const MIN_RUN_LENGTH: usize = 3;

const END_OF_PACKET: u32 = 0;
const END_OF_CHANGES: u32 = 1;
const SKIP_BYTES_FEW: u32 = 2;
const SKIP_BYTES_MANY: u32 = 3;
const SET_SEQUENCE_OF_BYTES: u32 = 4;
const SET_FEW_BYTES_WITH_VALUE: u32 = 5;
const SET_FEW_BYTES_WITH_LAST_VALUE: u32 = 6;
const SET_MANY_BYTES_WITH_VALUE: u32 = 7;

const DATA_CHANGE_COMMAND_BITS: usize = 3;
const BYTE_COUNT_FEW_BITS: usize = 4;
const BYTE_COUNT_MANY_BITS: usize = 8;
const BYTE_VALUE_BITS: usize = 8;
const BYTE_SEQUENCE_CONTINUES_BITS: usize = 1;

const END_BITS: usize = DATA_CHANGE_COMMAND_BITS;
const SKIP_FEW_BITS: usize = DATA_CHANGE_COMMAND_BITS + BYTE_COUNT_FEW_BITS;
const SKIP_MANY_BITS: usize = DATA_CHANGE_COMMAND_BITS + BYTE_COUNT_MANY_BITS;
const SET_SEQUENCE_BASE_BITS: usize = DATA_CHANGE_COMMAND_BITS;
const SET_SEQUENCE_BYTE_BITS: usize = BYTE_VALUE_BITS + BYTE_SEQUENCE_CONTINUES_BITS;
const SET_FEW_BITS: usize = DATA_CHANGE_COMMAND_BITS + BYTE_COUNT_FEW_BITS + BYTE_VALUE_BITS;
const SET_FEW_LAST_BITS: usize = DATA_CHANGE_COMMAND_BITS + BYTE_COUNT_FEW_BITS;
const SET_MANY_BITS: usize = DATA_CHANGE_COMMAND_BITS + BYTE_COUNT_MANY_BITS + BYTE_VALUE_BITS;
const MIN_SET_BITS: usize = SET_FEW_LAST_BITS;

#[derive(Debug, Clone)]
struct InFlight {
    index: u16,
    packet: Vec<u8>,
    result: Vec<u8>,
    payload_size: usize,
    last_sent_at: Instant,
}

#[derive(Debug)]
pub struct RemoteHeap {
    device_state: Vec<u16>,
    target: Vec<u8>,
    in_flight: VecDeque<InFlight>,
    packet_index: u16,
    last_packet_index_received: u16,
    has_received_ack: bool,
}

impl RemoteHeap {
    pub fn new(size: usize) -> Self {
        Self {
            device_state: vec![UNKNOWN; size],
            target: vec![0; size],
            in_flight: VecDeque::new(),
            packet_index: 0,
            last_packet_index_received: 0,
            has_received_ack: false,
        }
    }

    pub fn set_bytes(&mut self, offset: usize, data: &[u8]) -> bool {
        let end = offset + data.len();
        if end > self.target.len() {
            return false;
        }
        self.target[offset..end].copy_from_slice(data);
        true
    }

    pub fn handle_ack(&mut self, index: u16) -> bool {
        let index = index & COUNTER_MASK;
        if self.has_received_ack && index == self.last_packet_index_received {
            return false;
        }

        self.last_packet_index_received = index;
        self.has_received_ack = true;

        let Some(pos) = self.in_flight.iter().position(|item| item.index == index) else {
            self.reset_device_state();
            return false;
        };

        for _ in 0..=pos {
            if let Some(done) = self.in_flight.pop_front() {
                for (device, value) in self.device_state.iter_mut().zip(done.result.iter()) {
                    *device = *value as u16;
                }
            }
        }

        self.packet_index = self
            .in_flight
            .back()
            .map(|item| (item.index + 1) & COUNTER_MASK)
            .unwrap_or_else(|| (self.last_packet_index_received + 1) & COUNTER_MASK);
        true
    }

    pub fn get_retransmit(&mut self, now: Instant) -> Option<Vec<u8>> {
        let oldest = self.in_flight.front_mut()?;
        if now.duration_since(oldest.last_sent_at) < RETRANSMIT_AFTER {
            return None;
        }
        oldest.last_sent_at = now;
        Some(oldest.packet.clone())
    }

    pub fn is_idle(&self) -> bool {
        self.in_flight.is_empty() && self.expected_state() == self.target
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn send_changes(&mut self, device_index: u8, now: Instant) -> Option<Vec<u8>> {
        if self.in_flight_bytes() >= MAX_IN_FLIGHT_BYTES || !self.target.iter().any(|v| *v != 0) {
            return None;
        }

        let expected = self.expected_state();
        let regions = compute_diff(&expected, &self.target);
        if regions.is_empty() {
            return None;
        }

        let packet_index = if !self.in_flight.is_empty() {
            self.packet_index
        } else if self.has_received_ack {
            (self.last_packet_index_received + 1) & COUNTER_MASK
        } else {
            self.packet_index
        };

        let mut result = expected.clone();
        let target = self.target.clone();
        let mut is_complete = false;

        let packet = build_shared_data_change(device_index, packet_index, |writer| {
            let mut encoder = DataChangeEncoder::new(writer);
            is_complete = encode_regions_limited(&mut encoder, &regions, &target, &mut result);
            encoder.end(is_complete);
        });

        if result == expected {
            return None;
        }

        self.in_flight.push_back(InFlight {
            index: packet_index,
            payload_size: packet.len().saturating_sub(8),
            packet: packet.clone(),
            result,
            last_sent_at: now,
        });
        self.packet_index = (packet_index + 1) & COUNTER_MASK;
        Some(packet)
    }

    fn reset_device_state(&mut self) {
        self.device_state.fill(UNKNOWN);
        self.in_flight.clear();
        self.packet_index = if self.has_received_ack {
            (self.last_packet_index_received + 1) & COUNTER_MASK
        } else {
            0
        };
    }

    fn expected_state(&self) -> Vec<u8> {
        if let Some(item) = self.in_flight.back() {
            return item.result.clone();
        }

        self.device_state
            .iter()
            .enumerate()
            .map(|(index, value)| {
                if *value == UNKNOWN {
                    self.target[index] ^ 0xff
                } else {
                    *value as u8
                }
            })
            .collect()
    }

    fn in_flight_bytes(&self) -> usize {
        self.in_flight.iter().map(|item| item.payload_size).sum()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiffRegion {
    is_skip: bool,
    offset: usize,
    count: usize,
}

fn compute_diff(current: &[u8], target: &[u8]) -> Vec<DiffRegion> {
    debug_assert_eq!(current.len(), target.len());

    let mut regions = Vec::new();
    let mut index = 0;
    while index < target.len() {
        let start = index;
        let is_skip = current[index] == target[index];
        while index < target.len() && (current[index] == target[index]) == is_skip {
            index += 1;
        }
        regions.push(DiffRegion {
            is_skip,
            offset: start,
            count: index - start,
        });
    }

    coalesce_sequences(&mut regions);
    if regions.last().is_some_and(|region| region.is_skip) {
        regions.pop();
    }
    regions
}

fn coalesce_sequences(regions: &mut Vec<DiffRegion>) {
    if regions.len() < 3 {
        return;
    }

    let mut index = regions.len() - 1;
    while index > 1 {
        let right = regions[index];
        let skip = regions[index - 1];
        let left = regions[index - 2];
        if !right.is_skip && skip.is_skip && !left.is_skip {
            let total = left.count + skip.count + right.count;
            if total < COALESCE_THRESHOLD {
                regions[index - 2].count = total;
                regions.drain(index - 1..=index);
                index = index.saturating_sub(2);
                continue;
            }
        }
        index -= 1;
    }
}

struct DataChangeEncoder<'a> {
    writer: &'a mut Packed7BitWriter,
    last_value: Option<u8>,
}

impl<'a> DataChangeEncoder<'a> {
    fn new(writer: &'a mut Packed7BitWriter) -> Self {
        Self {
            writer,
            last_value: None,
        }
    }

    fn skip_bytes(&mut self, mut count: usize) {
        while count > 0 {
            if count > FEW_MAX {
                let chunk = count.min(MANY_MAX);
                self.cmd(SKIP_BYTES_MANY);
                self.writer.write_bits(chunk as u32, BYTE_COUNT_MANY_BITS);
                count -= chunk;
            } else {
                self.cmd(SKIP_BYTES_FEW);
                self.writer.write_bits(count as u32, BYTE_COUNT_FEW_BITS);
                count = 0;
            }
        }
    }

    fn set_sequence(&mut self, values: &[u8]) {
        if values.is_empty() {
            return;
        }

        self.cmd(SET_SEQUENCE_OF_BYTES);
        for (index, value) in values.iter().enumerate() {
            self.writer.write_bits(*value as u32, BYTE_VALUE_BITS);
            self.writer.write_bits(
                (index + 1 < values.len()) as u32,
                BYTE_SEQUENCE_CONTINUES_BITS,
            );
            self.last_value = Some(*value);
        }
    }

    fn set_repeated(&mut self, value: u8, mut count: usize) {
        while count > 0 {
            if count > FEW_MAX {
                let chunk = count.min(MANY_MAX);
                self.cmd(SET_MANY_BYTES_WITH_VALUE);
                self.writer.write_bits(chunk as u32, BYTE_COUNT_MANY_BITS);
                self.writer.write_bits(value as u32, BYTE_VALUE_BITS);
                count -= chunk;
            } else if self.last_value == Some(value) {
                self.cmd(SET_FEW_BYTES_WITH_LAST_VALUE);
                self.writer.write_bits(count as u32, BYTE_COUNT_FEW_BITS);
                count = 0;
            } else {
                self.cmd(SET_FEW_BYTES_WITH_VALUE);
                self.writer.write_bits(count as u32, BYTE_COUNT_FEW_BITS);
                self.writer.write_bits(value as u32, BYTE_VALUE_BITS);
                count = 0;
            }
        }
        self.last_value = Some(value);
    }

    fn end(&mut self, is_last: bool) {
        self.cmd(if is_last {
            END_OF_CHANGES
        } else {
            END_OF_PACKET
        });
    }

    fn has_capacity(&self, bits_needed: usize) -> bool {
        self.writer.has_capacity(MAX_PACKET_BYTES, bits_needed)
    }

    fn cmd(&mut self, command: u32) {
        self.writer.write_bits(command, DATA_CHANGE_COMMAND_BITS);
    }
}

fn encode_regions_limited(
    encoder: &mut DataChangeEncoder<'_>,
    regions: &[DiffRegion],
    target: &[u8],
    result_state: &mut [u8],
) -> bool {
    for region in regions {
        if region.is_skip {
            if !encoder.has_capacity(skip_bits_needed(region.count) + MIN_SET_BITS + END_BITS) {
                return false;
            }
            encoder.skip_bytes(region.count);
            continue;
        }

        let encoded =
            encode_set_region_limited(encoder, target, result_state, region.offset, region.count);
        if encoded < region.count {
            return false;
        }
    }
    true
}

fn skip_bits_needed(mut count: usize) -> usize {
    let mut bits = 0;
    while count > 0 {
        if count > FEW_MAX {
            let chunk = count.min(MANY_MAX);
            bits += SKIP_MANY_BITS;
            count -= chunk;
        } else {
            bits += SKIP_FEW_BITS;
            count = 0;
        }
    }
    bits
}

fn encode_set_region_limited(
    encoder: &mut DataChangeEncoder<'_>,
    target: &[u8],
    result_state: &mut [u8],
    offset: usize,
    count: usize,
) -> usize {
    let data = &target[offset..offset + count];
    let mut index = 0;

    while index < data.len() {
        let run_len = same_byte_run(&data[index..]);
        let remaining = data.len() - index;
        if run_len >= MIN_RUN_LENGTH || remaining <= MIN_RUN_LENGTH {
            let chunk_len = max_repeated_chunk(encoder, data[index], run_len);
            if chunk_len == 0 {
                break;
            }

            encoder.set_repeated(data[index], chunk_len);
            result_state[offset + index..offset + index + chunk_len]
                .copy_from_slice(&data[index..index + chunk_len]);
            index += chunk_len;
            continue;
        }

        let sequence_len = sequence_until_run(&data[index..]);
        let chunk_len = max_sequence_chunk(encoder, sequence_len);
        if chunk_len == 0 {
            break;
        }

        encoder.set_sequence(&data[index..index + chunk_len]);
        result_state[offset + index..offset + index + chunk_len]
            .copy_from_slice(&data[index..index + chunk_len]);
        index += chunk_len;
    }

    index
}

fn max_repeated_chunk(encoder: &DataChangeEncoder<'_>, value: u8, count: usize) -> usize {
    if count > FEW_MAX && encoder.has_capacity(SET_MANY_BITS + END_BITS) {
        return count.min(MANY_MAX);
    }
    if encoder.last_value == Some(value) && encoder.has_capacity(SET_FEW_LAST_BITS + END_BITS) {
        return count.min(FEW_MAX);
    }
    if encoder.has_capacity(SET_FEW_BITS + END_BITS) {
        return count.min(FEW_MAX);
    }
    0
}

fn max_sequence_chunk(encoder: &DataChangeEncoder<'_>, count: usize) -> usize {
    let mut low = 0;
    let mut high = count;
    while low < high {
        let mid = (low + high + 1) / 2;
        let bits = SET_SEQUENCE_BASE_BITS + (mid * SET_SEQUENCE_BYTE_BITS) + END_BITS;
        if encoder.has_capacity(bits) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

fn same_byte_run(data: &[u8]) -> usize {
    let Some(first) = data.first().copied() else {
        return 0;
    };
    data.iter().take_while(|value| **value == first).count()
}

fn sequence_until_run(data: &[u8]) -> usize {
    let mut len = 1;
    while len < data.len() {
        if len + 2 < data.len() && data[len] == data[len + 1] && data[len] == data[len + 2] {
            break;
        }
        len += 1;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_generates_packets_after_program_write() {
        let mut heap = RemoteHeap::new(7200);
        heap.set_bytes(0, &[1, 2, 3, 4]);
        assert!(heap.send_changes(0, Instant::now()).is_some());
    }

    #[test]
    fn lumi_program_packets_match_python_bridge() {
        let program = include_bytes!("../assets/lumi_lights.bin");
        let frame = crate::lights::LightState::new(24).frame_bytes(60);
        let mut heap = RemoteHeap::new(7200);
        heap.set_bytes(0, program);
        heap.set_bytes(program.len(), &frame);

        let mut packets = Vec::new();
        let mut now = Instant::now();
        while let Some(packet) = heap.send_changes(0, now) {
            let mut reader = crate::protocol::Packed7BitReader::new(&packet[6..packet.len() - 2]);
            let _ = reader.read_bits(7);
            let packet_index = reader.read_bits(16).unwrap() as u16;
            heap.handle_ack(packet_index);
            packets.push(packet);
            now += Duration::from_millis(10);
        }

        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 200);
        assert_eq!(packets[1].len(), 142);
        assert_eq!(
            hex(&packets[0]),
            "f00021107700020000707a522e0c20033a00104c00324c3411016c785b2802482c465b05304e7b4a0b60757757174050673a30001b645344201a182005055c5046004258210c49347340690208620621145246012e1862060b2431430b02096806076c324306565861024104344302365961022d043443033669617f013c70603f1e382161216410481a02186016014c50400502482014012c1040134a48610325773c41034a286206053c50744e17386009255c7041523b5e600145065168100a0d225121002cf7"
        );
        assert_eq!(
            hex(&packets[1]),
            "f000211077000201006c240a0d225121141a44224328340845065168100a0d225121141a44224328340845065168100a0d225121141a4422432834084506617f03787f007e1f407f07707f017c3f007f0f607f03787f007e1f407f07707f017c3f007f0f607f03787f007e1f407f07707f017c3f007f0f607f03787f007e1f407f07707f017c3f000708200006f7"
        );
    }

    #[test]
    fn fragmented_skips_stay_within_packet_limit() {
        let mut heap = RemoteHeap::new(7200);
        // Confirm an all-zero baseline first.
        let baseline = vec![1u8; 7200];
        heap.set_bytes(0, &baseline);
        let mut now = Instant::now();
        while let Some(packet) = heap.send_changes(0, now) {
            assert!(packet.len() <= 200, "packet exceeded 200 bytes: {}", packet.len());
            let mut reader = crate::protocol::Packed7BitReader::new(&packet[6..packet.len() - 2]);
            let _ = reader.read_bits(7);
            let packet_index = reader.read_bits(16).unwrap() as u16;
            heap.handle_ack(packet_index);
            now += Duration::from_millis(10);
        }

        // Now flip scattered bytes separated by large skips so skips hit near packet boundary.
        let mut scattered = baseline;
        for offset in (0..7200).step_by(64) {
            scattered[offset] = ((offset / 64) % 250 + 2) as u8;
        }
        heap.set_bytes(0, &scattered);

        let mut packets = 0;
        while let Some(packet) = heap.send_changes(0, now) {
            assert!(packet.len() <= 200, "packet exceeded 200 bytes: {}", packet.len());
            let mut reader = crate::protocol::Packed7BitReader::new(&packet[6..packet.len() - 2]);
            let _ = reader.read_bits(7);
            let packet_index = reader.read_bits(16).unwrap() as u16;
            heap.handle_ack(packet_index);
            now += Duration::from_millis(10);
            packets += 1;
            assert!(packets < 100, "failed to converge");
        }
        assert!(heap.is_idle());
    }

    fn hex(data: &[u8]) -> String {
        data.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}
