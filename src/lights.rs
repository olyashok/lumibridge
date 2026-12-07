use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub const BLUE: Rgb = Rgb(0, 120, 255);
pub const GREEN: Rgb = Rgb(0, 255, 80);
pub const PURPLE: Rgb = Rgb(216, 91, 235);
pub const ORANGE: Rgb = Rgb(245, 158, 11);
pub const RED: Rgb = Rgb(239, 68, 68);
pub const YELLOW: Rgb = Rgb(250, 204, 21);
pub const WHITE: Rgb = Rgb(255, 255, 255);
pub const DIM: Rgb = Rgb(22, 22, 22);

/// Convention: channel 0 = GREEN, channel 1 = BLUE, channel 2 = PURPLE,
/// channel 3 = ORANGE, channel 4 = RED, channel 5 = YELLOW, channel 6 = WHITE.
/// Companion Web MIDI apps may depend on this mapping.
/// Reordering existing channels is a wire-contract change.
const FINGER_CHANNEL_COLORS: [Rgb; 13] = [
    GREEN, BLUE, PURPLE, ORANGE, RED, YELLOW, WHITE, GREEN, GREEN, GREEN, GREEN, BLUE, GREEN,
];

const BLINK_DURATION: Duration = Duration::from_millis(50);
const RETRIGGER_BLINK_WINDOW: Duration = Duration::from_millis(90);

#[derive(Debug)]
pub struct LightState {
    key_count: u8,
    /// Active MIDI channels per note, ordered oldest to most recent (deduplicated per channel).
    active_notes: HashMap<u8, Vec<u8>>,
    local_notes: HashSet<u8>,
    blink_until: HashMap<u8, Instant>,
    recent_note_off: HashMap<u8, Instant>,
}

impl LightState {
    pub fn new(key_count: u8) -> Self {
        Self {
            key_count,
            active_notes: HashMap::new(),
            local_notes: HashSet::new(),
            blink_until: HashMap::new(),
            recent_note_off: HashMap::new(),
        }
    }

    pub fn note_on(&mut self, channel: u8, note: u8) {
        let now = Instant::now();
        let recently_released = self
            .recent_note_off
            .remove(&note)
            .is_some_and(|off_at| now.duration_since(off_at) <= RETRIGGER_BLINK_WINDOW);
        if self.active_notes.contains_key(&note) || self.local_notes.contains(&note) || recently_released {
            self.blink_until.insert(note, now + BLINK_DURATION);
        }
        let channels = self.active_notes.entry(note).or_default();
        channels.retain(|&existing| existing != channel);
        channels.push(channel);
    }

    pub fn note_off(&mut self, channel: u8, note: u8) {
        let mut became_empty = false;
        if let Some(channels) = self.active_notes.get_mut(&note) {
            channels.retain(|&existing| existing != channel);
            became_empty = channels.is_empty();
        }
        if became_empty {
            self.active_notes.remove(&note);
            self.recent_note_off.insert(note, Instant::now());
            if !self.local_notes.contains(&note) {
                self.blink_until.remove(&note);
            }
        }
    }

    pub fn local_note_on(&mut self, note: u8) {
        if self.local_notes.contains(&note) || self.active_notes.contains_key(&note) {
            self.blink_until
                .insert(note, Instant::now() + BLINK_DURATION);
        }
        self.local_notes.insert(note);
    }

    pub fn local_note_off(&mut self, note: u8) {
        self.local_notes.remove(&note);
        if !self.active_notes.contains_key(&note) {
            self.blink_until.remove(&note);
        }
    }

    pub fn clear_local(&mut self) {
        self.local_notes.clear();
        self.blink_until
            .retain(|note, _| self.active_notes.contains_key(note));
    }

    pub fn clear(&mut self) {
        self.active_notes.clear();
        self.local_notes.clear();
        self.blink_until.clear();
        self.recent_note_off.clear();
    }

    pub fn has_pending_blinks(&self) -> bool {
        !self.blink_until.is_empty()
    }

    pub fn has_active_notes(&self) -> bool {
        !self.active_notes.is_empty()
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
            } else if let Some(channel) = self
                .active_notes
                .get(&note)
                .and_then(|channels| channels.last())
            {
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
    fn immediate_note_off_then_note_on_creates_blink_frame() {
        let mut state = LightState::new(24);
        state.note_on(0, 64);
        state.note_off(0, 64);
        state.note_on(0, 64);
        assert_eq!(&state.frame_bytes(60)[8..10], &[0, 0]);
    }

    #[test]
    fn overlapping_channels_keep_remaining_note_lit() {
        let mut state = LightState::new(24);
        state.note_on(0, 36); // green
        state.note_on(1, 36); // blue (overlaps)
        // Clear blink window for color assertion
        state.blink_until.clear();
        let (b_lo, b_hi) = rgb565(BLUE);
        assert_eq!(&state.frame_bytes(36)[0..2], &[b_lo, b_hi]);

        // Releasing channel 0 leaves channel 1 (blue) lit.
        state.note_off(0, 36);
        assert_eq!(&state.frame_bytes(36)[0..2], &[b_lo, b_hi]);

        // Releasing channel 1 dims the key.
        state.note_off(1, 36);
        let (d_lo, d_hi) = rgb565(DIM);
        assert_eq!(&state.frame_bytes(36)[0..2], &[d_lo, d_hi]);
    }

    #[test]
    fn repeated_same_channel_note_on_turns_off_on_single_note_off() {
        let mut state = LightState::new(24);
        state.note_on(0, 36);
        state.note_on(0, 36);
        state.note_off(0, 36);
        let (d_lo, d_hi) = rgb565(DIM);
        assert_eq!(&state.frame_bytes(36)[0..2], &[d_lo, d_hi]);
    }

    #[test]
    fn color_channels_match_browser_contract() {
        let mut state = LightState::new(24);
        let base = 36u8;

        for (channel, color, name) in [
            (0, GREEN, "green"),
            (1, BLUE, "blue"),
            (2, PURPLE, "purple"),
            (3, ORANGE, "orange"),
            (4, RED, "red"),
            (5, YELLOW, "yellow"),
            (6, WHITE, "white"),
        ] {
            state.clear();
            state.note_on(channel, base);
            let bytes = state.frame_bytes(base);
            let (lo, hi) = rgb565(color);
            assert_eq!(
                &bytes[0..2],
                &[lo, hi],
                "channel {channel} must render as {name}"
            );
        }
    }
}
