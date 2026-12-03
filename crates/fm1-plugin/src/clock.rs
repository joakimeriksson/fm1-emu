//! MIDI clock from the host's transport, for firmwares that follow it: 24 ticks a quarter note,
//! start and stop when the host starts and stops. A host that is already playing when first seen
//! gets ticks only (the tempo), no start: nothing began just then.

pub const TICK: u8 = 0xf8;
pub const START: u8 = 0xfa;
pub const STOP: u8 = 0xfc;
const PPQ: f64 = 24.0;
/// The most messages of one block (the rest of a block that long are dropped).
const MAX: usize = 256;

/// The messages of a block, each with its offset in host samples, in order.
pub struct Block {
    msgs: [(u32, u8); MAX],
    len: usize,
}

impl Default for Block {
    fn default() -> Self {
        Self { msgs: [(0, 0); MAX], len: 0 }
    }
}

impl Block {
    fn push(&mut self, at: u32, byte: u8) {
        if self.len < MAX {
            self.msgs[self.len] = (at, byte);
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[(u32, u8)] {
        &self.msgs[..self.len]
    }
}

#[derive(Default)]
pub struct Clock {
    /// whether the host played the last block (none: no block yet)
    was_playing: Option<bool>,
    /// the next tick, counted in ticks from the song's start
    next: Option<f64>,
}

impl Clock {
    /// A block of `frames` samples at `rate`: `beats` is the position of its first, in quarters.
    pub fn block(&mut self, playing: bool, tempo: Option<f64>, beats: Option<f64>, rate: f64, frames: usize) -> Block {
        let mut out = Block::default();
        let was = self.was_playing.replace(playing);
        if !playing {
            if was == Some(true) {
                out.push(0, STOP);
            }
            self.next = None;
            return out;
        }
        if was == Some(false) {
            out.push(0, START);
            self.next = None;
        }
        let Some(tempo) = tempo.filter(|t| t.is_finite() && *t > 0.0) else { return out };
        let per_sample = tempo * PPQ / (60.0 * rate);
        // the block's start in ticks, and the tick due next. With no position from the host,
        // `next` is how far off that tick is.
        let (pos, mut tick) = match beats {
            Some(b) => {
                let pos = b * PPQ;
                // the tick after the last one sent, unless the host jumped (a loop, a locate)
                let tick = self.next.filter(|n| (n - pos).abs() < 2.0);
                (pos, tick.unwrap_or_else(|| (pos - 1e-6).ceil()))
            }
            None => (0.0, self.next.unwrap_or(0.0)),
        };
        let end = pos + frames as f64 * per_sample;
        while tick < end - 1e-6 {
            let at = ((tick - pos) / per_sample).max(0.0) as usize;
            out.push(at.min(frames.saturating_sub(1)) as u32, TICK);
            tick += 1.0;
        }
        // without a position, keep the part of a tick still to go
        self.next = Some(if beats.is_some() { tick } else { tick - end });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ticks in `seconds` of blocks of 512 at 48 kHz.
    fn ticks(c: &mut Clock, tempo: f64, beats: &mut f64, seconds: usize, with_pos: bool) -> usize {
        (0..seconds * 48000 / 512)
            .map(|_| {
                let b = c.block(true, Some(tempo), with_pos.then_some(*beats), 48000.0, 512);
                *beats += 512.0 * tempo / (60.0 * 48000.0);
                b.as_slice().iter().filter(|m| m.1 == TICK).count()
            })
            .sum()
    }

    #[test]
    fn twenty_four_a_quarter_through_a_tempo_change() {
        for with_pos in [true, false] {
            let (mut c, mut beats) = (Clock::default(), 0.0);
            // 32 s: 3000 blocks exactly. 120 BPM is 48 ticks a second, 90 BPM 36
            assert!(ticks(&mut c, 120.0, &mut beats, 32, with_pos).abs_diff(32 * 48) <= 1);
            assert!(ticks(&mut c, 90.0, &mut beats, 32, with_pos).abs_diff(32 * 36) <= 1);
        }
    }

    #[test]
    fn start_and_stop_follow_changes_only() {
        let mut c = Clock::default();
        let first = c.block(true, Some(120.0), Some(8.0), 48000.0, 512);
        assert_eq!(first.as_slice(), [(0, TICK)], "already playing: no start");
        assert_eq!(c.block(false, Some(120.0), Some(8.0), 48000.0, 512).as_slice(), [(0, STOP)]);
        assert!(c.block(false, Some(120.0), Some(8.0), 48000.0, 512).as_slice().is_empty());
        assert_eq!(c.block(true, Some(120.0), Some(0.0), 48000.0, 512).as_slice(), [(0, START), (0, TICK)]);
    }

    #[test]
    fn a_jump_back_goes_on_from_there() {
        let mut c = Clock::default();
        c.block(true, Some(120.0), Some(100.0), 48000.0, 512);
        assert_eq!(c.block(true, Some(120.0), Some(0.0), 48000.0, 512).as_slice(), [(0, TICK)]);
    }

    #[test]
    fn no_tempo_no_ticks() {
        assert!(Clock::default().block(true, None, None, 48000.0, 512).as_slice().is_empty());
    }
}
