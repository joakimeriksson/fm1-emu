//! MIDI clock from the host's transport, for firmwares that follow it: 24 ticks a quarter note,
//! stop when the host stops. Start waits for the first beat after the host begins to play (its
//! position within a bar, and resuming, are not followed). A host that is already playing when
//! first seen gets ticks only (the tempo), no start: nothing began just then.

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
    /// a reset cut off a playing host: its stop is still to be sent
    stop_due: bool,
    /// the host began to play: start is sent at the next beat
    start_due: bool,
    /// the tick that follows a start, so many samples into the next block
    held: Option<usize>,
}

impl Clock {
    /// The host starts processing afresh. What was playing is stopped by the next block (nothing
    /// can be sent from here), which starts again if the host still plays.
    pub fn reset(&mut self) {
        if self.was_playing == Some(true) {
            self.stop_due = true;
            self.was_playing = Some(false);
        }
        self.next = None;
        self.held = None;
    }

    /// A block of `frames` samples at `rate`: `beats` is the position of its first, in quarters.
    /// `on` is Host sync: turned off it stops what was playing, and turned on again it starts as
    /// with a new host.
    pub fn block(&mut self, on: bool, playing: bool, tempo: Option<f64>, beats: Option<f64>, rate: f64, frames: usize) -> Block {
        let mut out = Block::default();
        if std::mem::take(&mut self.stop_due) {
            out.push(0, STOP);
        }
        if !on {
            if self.was_playing == Some(true) {
                out.push(0, STOP);
            }
            *self = Self::default();
            return out;
        }
        let was = self.was_playing.replace(playing);
        if !playing {
            if was == Some(true) {
                out.push(0, STOP);
            }
            self.next = None;
            self.held = None;
            return out;
        }
        if was == Some(false) {
            self.start_due = true;
            self.next = None;
        }
        if let Some(at) = self.held.take() {
            if at < frames {
                out.push(at as u32, TICK);
            } else {
                self.held = Some(at - frames);
            }
        }
        let Some(tempo) = tempo.filter(|t| t.is_finite() && *t > 0.0) else { return out };
        if !(rate.is_finite() && rate > 0.0) {
            return out;
        }
        let per_sample = tempo * PPQ / (60.0 * rate);
        // the block's start in ticks, and the tick due next. With no position from the host,
        // `next` is how far off that tick is.
        let (pos, mut tick) = match beats {
            Some(b) => {
                let pos = b * PPQ;
                // the tick after the last one sent, unless the host jumped (a loop, a locate)
                let tick = self.next.filter(|n| (n - pos).abs() < 2.0);
                // (after a jump, a tick less than a sample back is still due)
                (pos, tick.unwrap_or_else(|| (pos - per_sample + 1e-6).ceil()))
            }
            None => (0.0, self.next.unwrap_or(0.0)),
        };
        let end = pos + frames as f64 * per_sample;
        // from a start to its first tick: about a millisecond
        let gap = (rate / 1000.0).round() as usize;
        // a tick in the last sample waits for the next block: a loop that ends there is not
        // given the tick of its end as well as that of its start
        while tick < end - per_sample - 1e-6 && out.len < MAX {
            let at = (((tick - pos) / per_sample).max(0.0).round() as usize).min(frames.saturating_sub(1));
            // with no position the count starts where the playing does: on a beat
            if self.start_due && (beats.is_none() || tick.rem_euclid(PPQ) == 0.0) {
                self.start_due = false;
                out.push(at as u32, START);
                if at + gap < frames {
                    out.push((at + gap) as u32, TICK);
                } else {
                    self.held = Some(at + gap - frames);
                }
            } else {
                out.push(at as u32, TICK);
            }
            tick += 1.0;
        }
        // without a position, keep the part of a tick still to go; after a full block, which
        // drops the rest, start afresh
        self.next = (out.len < MAX).then(|| if beats.is_some() { tick } else { tick - end });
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
                let b = c.block(true, true, Some(tempo), with_pos.then_some(*beats), 48000.0, 512);
                *beats += 512.0 * tempo / (60.0 * 48000.0);
                b.as_slice().iter().filter(|m| m.1 == TICK).count()
            })
            .sum()
    }

    #[test]
    fn twenty_four_a_quarter_through_a_tempo_change() {
        for with_pos in [true, false] {
            let (mut c, mut beats) = (Clock::default(), 0.0);
            // 32 s: 3000 blocks exactly. 120 BPM is 48 ticks a second, 90 BPM 36: every one of
            // them, none twice
            assert_eq!(ticks(&mut c, 120.0, &mut beats, 32, with_pos), 32 * 48, "with a position: {with_pos}");
            assert_eq!(ticks(&mut c, 90.0, &mut beats, 32, with_pos), 32 * 36, "with a position: {with_pos}");
        }
    }

    /// Through changes of tempo each tick is at its sample: none lost or sent twice where the
    /// tempo changes, in blocks of any size, the change falling on a block's start (a host
    /// gives one tempo a block).
    #[test]
    fn ticks_keep_their_samples_through_tempo_changes() {
        for with_pos in [true, false] {
            let rate = 48000.0;
            let (mut c, mut start, mut beats, mut at, mut due) = (Clock::default(), 0usize, 0.0f64, Vec::new(), Vec::new());
            let mut sizes = [1usize, 7, 512, 64, 4096, 333].into_iter().cycle();
            // (the sample each tick is due at: where the position passes a 24th of a quarter)
            let mut next_tick = 0.0f64;
            for tempo in [120.0, 90.0, 174.0, 33.5, 240.0, 120.0] {
                for _ in 0..400 {
                    let n = sizes.next().unwrap();
                    let out = c.block(true, true, Some(tempo), with_pos.then_some(beats), rate, n);
                    at.extend(out.as_slice().iter().filter(|m| m.1 == TICK).map(|m| start + m.0 as usize));
                    let per_sample = tempo * PPQ / (60.0 * rate);
                    let end = beats * PPQ + n as f64 * per_sample;
                    while next_tick < end - 1e-9 {
                        due.push(start as f64 + (next_tick - beats * PPQ) / per_sample);
                        next_tick += 1.0;
                    }
                    start += n;
                    beats += n as f64 * tempo / (60.0 * rate);
                }
            }
            assert!(due.len() > 2000);
            // (the last one due may be the next block's to send: a tick in a block's last sample waits)
            assert!(at.len() == due.len() || at.len() + 1 == due.len(), "{} ticks sent, {} due (with a position: {with_pos})", at.len(), due.len());
            for (k, (at, due)) in at.iter().zip(&due).enumerate() {
                assert!((*at as f64 - due).abs() <= 1.5, "tick {k} at {at}, due {due:.2} (with a position: {with_pos})");
            }
        }
    }

    #[test]
    fn start_and_stop_follow_changes_only() {
        let mut c = Clock::default();
        let first = c.block(true, true, Some(120.0), Some(8.0), 48000.0, 512);
        assert_eq!(first.as_slice(), [(0, TICK)], "already playing: no start");
        assert_eq!(c.block(true, false, Some(120.0), Some(8.0), 48000.0, 512).as_slice(), [(0, STOP)]);
        assert!(c.block(true, false, Some(120.0), Some(8.0), 48000.0, 512).as_slice().is_empty());
        assert_eq!(c.block(true, true, Some(120.0), Some(0.0), 48000.0, 512).as_slice(), [(0, START), (48, TICK)]);
    }

    #[test]
    fn a_jump_back_goes_on_from_there() {
        let mut c = Clock::default();
        c.block(true, true, Some(120.0), Some(100.0), 48000.0, 512);
        assert_eq!(c.block(true, true, Some(120.0), Some(0.0), 48000.0, 512).as_slice(), [(0, TICK)]);
    }

    #[test]
    fn nonsense_from_the_host_does_not_hang_or_linger() {
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (tempo, rate) in [(120.0, 0.0), (1e300, 48000.0)] {
                for beats in [Some(0.0), None] {
                    let mut c = Clock::default();
                    let n = c.block(true, true, Some(tempo), beats, rate, 512).as_slice().len();
                    // then a sane block: 120 BPM at 48 kHz is one tick in 512 samples
                    let after = c.block(true, true, Some(120.0), beats, 48000.0, 512).as_slice().to_vec();
                    done.send((n, after)).unwrap();
                }
            }
        });
        for _ in 0..4 {
            let (n, after) = result.recv_timeout(std::time::Duration::from_secs(2)).expect("a block never ended");
            assert!(n <= MAX);
            assert_eq!(after, [(0, TICK)]);
        }
    }

    #[test]
    fn turning_host_sync_off_while_playing_stops_once() {
        let mut c = Clock::default();
        c.block(true, true, Some(120.0), Some(0.0), 48000.0, 512);
        assert_eq!(c.block(false, true, Some(120.0), Some(1.0), 48000.0, 512).as_slice(), [(0, STOP)]);
        assert!(c.block(false, true, Some(120.0), Some(2.0), 48000.0, 512).as_slice().is_empty());
    }

    #[test]
    fn a_reset_while_playing_stops_before_going_on() {
        // the host is back stopped, or still playing
        for playing in [false, true] {
            let mut c = Clock::default();
            c.block(true, true, Some(120.0), Some(0.0), 48000.0, 512);
            c.reset();
            c.reset();
            let out = c.block(true, playing, Some(120.0), Some(8.0), 48000.0, 512);
            assert_eq!(out.as_slice()[0], (0, STOP));
            assert_eq!(out.as_slice().iter().any(|m| m.1 == START), playing);
        }
    }

    /// The messages of `blocks` blocks of 512 at 48 kHz and 120 BPM (24000 samples a quarter)
    /// from `beats`, after a stopped one, at their samples from the first.
    fn started_at(mut beats: f64, blocks: usize) -> Vec<(usize, u8)> {
        let mut c = Clock::default();
        c.block(true, false, Some(120.0), Some(beats), 48000.0, 512);
        let mut all = Vec::new();
        for i in 0..blocks {
            let out = c.block(true, true, Some(120.0), Some(beats), 48000.0, 512);
            all.extend(out.as_slice().iter().map(|m| (i * 512 + m.0 as usize, m.1)));
            beats += 512.0 / 24000.0;
        }
        all
    }

    #[test]
    fn start_waits_for_a_beat() {
        let out = started_at(8.5, 30);
        let at = out.iter().position(|m| m.1 == START).expect("no start");
        // half a quarter on, with the ticks going meanwhile; its first tick a millisecond later
        assert_eq!(out[at].0, 12000);
        assert_eq!(out[at + 1], (12048, TICK));
        assert_eq!(out[..at].iter().filter(|m| m.1 == TICK).count(), 12);
    }

    #[test]
    fn the_tick_after_start_can_fall_in_the_next_block() {
        // the beat is 10 samples before the first block's end
        let out = started_at(1.0 - 502.0 / 24000.0, 2);
        let at = out.iter().position(|m| m.1 == START).expect("no start");
        assert_eq!(out[at..], [(502, START), (550, TICK)]);
    }

    #[test]
    fn a_loop_that_ends_between_samples_keeps_24_a_quarter() {
        // four quarters at 130 BPM and 44.1 kHz: 81415.4 samples
        let per_beat = 60.0 * 44100.0 / 130.0;
        let len: f64 = 4.0 * per_beat;
        // the host cuts the last block at the sample after the end or before it, and goes on from
        // the loop's start exactly or a fraction of a sample past it
        for (up, past) in [(true, false), (true, true), (false, false), (false, true)] {
            let (mut c, mut pos) = (Clock::default(), 0.0_f64);
            for pass in 0..20 {
                let to_end = len - pos;
                let mut left = if up { to_end.ceil() } else { to_end.floor() } as usize;
                let over = pos + left as f64 - len;
                let mut count = 0;
                while left > 0 {
                    let n = left.min(512);
                    let out = c.block(true, true, Some(130.0), Some(pos / per_beat), 44100.0, n);
                    count += out.as_slice().iter().filter(|m| m.1 == TICK).count();
                    pos += n as f64;
                    left -= n;
                }
                assert_eq!(count, 96, "pass {pass}: cut up {up}, past the start {past}");
                // cut before the end, the rest of that sample is past the start
                pos = if past { over.rem_euclid(1.0) } else { 0.0 };
            }
        }
    }

    #[test]
    fn ticks_keep_their_samples_whatever_the_blocks_and_rate() {
        for rate in [44100.0, 48000.0, 96000.0, 192000.0] {
            for with_pos in [true, false] {
                // 120 BPM: a tick every rate / 48 samples
                let (mut c, mut start, mut at) = (Clock::default(), 0, Vec::new());
                for n in [1, 7, 512, 64, 4096, 333].into_iter().cycle().take(600) {
                    let beats = with_pos.then_some(start as f64 * 2.0 / rate);
                    let out = c.block(true, true, Some(120.0), beats, rate, n);
                    assert!(out.as_slice().iter().all(|m| (m.0 as usize) < n));
                    at.extend(out.as_slice().iter().map(|m| start + m.0 as usize));
                    start += n;
                }
                assert!(at.len() > 100);
                for (k, at) in at.iter().enumerate() {
                    let due = k as f64 * rate / 48.0;
                    assert!((*at as f64 - due).abs() <= 1.0, "tick {k} at {at}, due {due} ({rate} Hz)");
                }
            }
        }
    }

    #[test]
    fn a_block_holds_256_messages() {
        // 1000 ticks' worth of samples at 120 BPM and 48 kHz
        let out = Clock::default().block(true, true, Some(120.0), Some(0.0), 48000.0, 1_000_000);
        assert_eq!(out.as_slice().len(), 256);
        assert_eq!(out.as_slice()[255], (255_000, TICK));
    }

    #[test]
    fn no_tempo_no_ticks() {
        assert!(Clock::default().block(true, true, None, None, 48000.0, 512).as_slice().is_empty());
    }
}
