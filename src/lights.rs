use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub const BLUE: Rgb = Rgb(0, 120, 255);
pub const GREEN: Rgb = Rgb(0, 255, 80);
pub const DIM: Rgb = Rgb(22, 22, 22);

/// Convention (locked 2026-04-25): channel 0 = right hand (GREEN), channel 1 = left hand (BLUE).
/// Browser app at /Users/alex/src/lumi/keyrain/ (separate public repo) depends on this mapping
/// via the Web MIDI key-lights protocol — it sends `note-on` on MIDI channel 0 for right-hand
/// notes and channel 1 for left-hand notes. Reordering this array, renaming GREEN/BLUE, or
/// changing the channel→color mapping is a wire-contract change and requires coordinated PRs
/// in both repositories within the same release window. See keyrain/CONTRIBUTING.md
/// §"Wire contract changes" and the test `channel_zero_is_green_channel_one_is_blue` below.
const FINGER_CHANNEL_COLORS: [Rgb; 13] = [
    GREEN, BLUE, BLUE, BLUE, BLUE, BLUE, GREEN, GREEN, GREEN, GREEN, GREEN, BLUE, GREEN,
];

#[derive(Debug)]
pub struct LightState {
    key_count: u8,
    active_notes: HashMap<u8, u8>,
    local_notes: HashSet<u8>,
    blink_until: HashMap<u8, Instant>,
}

impl LightState {
    pub fn new(key_count: u8) -> Self {
        Self {
            key_count,
            active_notes: HashMap::new(),
            local_notes: HashSet::new(),
            blink_until: HashMap::new(),
        }
    }

    pub fn note_on(&mut self, channel: u8, note: u8) {
        if self.active_notes.contains_key(&note) || self.local_notes.contains(&note) {
            self.blink_until
                .insert(note, Instant::now() + Duration::from_millis(35));
        }
        self.active_notes.insert(note, channel);
    }

    pub fn note_off(&mut self, note: u8) {
        self.active_notes.remove(&note);
        if !self.local_notes.contains(&note) {
            self.blink_until.remove(&note);
        }
    }

    pub fn local_note_on(&mut self, note: u8) {
        if self.local_notes.contains(&note) || self.active_notes.contains_key(&note) {
            self.blink_until
                .insert(note, Instant::now() + Duration::from_millis(35));
        }
        self.local_notes.insert(note);
    }

    pub fn local_note_off(&mut self, note: u8) {
        self.local_notes.remove(&note);
        if !self.active_notes.contains_key(&note) {
            self.blink_until.remove(&note);
        }
    }

    pub fn clear(&mut self) {
        self.active_notes.clear();
        self.local_notes.clear();
        self.blink_until.clear();
    }

    pub fn expire_blinks(&mut self) -> bool {
        let now = Instant::now();
        let before = self.blink_until.len();
        self.blink_until.retain(|_, until| *until > now);
        before != self.blink_until.len()
    }

    pub fn frame_bytes(&self, base_note: u8) -> Vec<u8> {
        let now = Instant::now();
        let mut data = Vec::with_capacity(self.key_count as usize * 2);

        for index in 0..self.key_count {
            let note = base_note.saturating_add(index);
            let color = if self
                .blink_until
                .get(&note)
                .is_some_and(|until| *until > now)
            {
                Rgb(0, 0, 0)
            } else if let Some(channel) = self.active_notes.get(&note) {
                FINGER_CHANNEL_COLORS
                    .get(*channel as usize)
                    .copied()
                    .unwrap_or(BLUE)
            } else if self.local_notes.contains(&note) {
                Rgb(255, 255, 255)
            } else {
                DIM
            };

            let (lo, hi) = rgb565(color);
            data.push(lo);
            data.push(hi);
        }

        data
    }
}

pub fn frame_from_colors(key_count: u8, mut color_at: impl FnMut(u8) -> Rgb) -> Vec<u8> {
    let mut data = Vec::with_capacity(key_count as usize * 2);

    for index in 0..key_count {
        let (lo, hi) = rgb565(color_at(index));
        data.push(lo);
        data.push(hi);
    }

    data
}

pub fn rgb565(Rgb(r, g, b): Rgb) -> (u8, u8) {
    let r5 = (r >> 3) & 0x1f;
    let g6 = (g >> 2) & 0x3f;
    let b5 = (b >> 3) & 0x1f;
    (r5 | ((g6 & 0x07) << 5), (g6 >> 3) | (b5 << 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_uses_two_bytes_per_key() {
        let state = LightState::new(24);
        assert_eq!(state.frame_bytes(36).len(), 48);
    }

    #[test]
    fn repeated_note_creates_blink_frame() {
        let mut state = LightState::new(24);
        state.note_on(0, 36);
        state.note_on(0, 36);
        assert_eq!(&state.frame_bytes(36)[0..2], &[0, 0]);
    }

    #[test]
    fn channel_zero_is_green_channel_one_is_blue() {
        // Wire-contract regression test (locked 2026-04-25).
        // The Keyrain browser app sends note-on on channel 0 for right-hand notes
        // (expected: GREEN) and channel 1 for left-hand notes (expected: BLUE).
        // If this test breaks, the bridge has unilaterally changed the wire contract;
        // either fix the change or coordinate with the keyrain repo.
        let mut state = LightState::new(24);
        let base = 36u8;

        // Right hand on channel 0 → GREEN
        state.note_on(0, base);
        let bytes = state.frame_bytes(base);
        let (lo_g, hi_g) = rgb565(GREEN);
        assert_eq!(
            &bytes[0..2],
            &[lo_g, hi_g],
            "channel 0 (right hand) must render as GREEN"
        );

        // Left hand on channel 1 → BLUE
        state.clear();
        state.note_on(1, base);
        let bytes = state.frame_bytes(base);
        let (lo_b, hi_b) = rgb565(BLUE);
        assert_eq!(
            &bytes[0..2],
            &[lo_b, hi_b],
            "channel 1 (left hand) must render as BLUE"
        );
    }
}
