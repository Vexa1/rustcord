//! Sound played faster or slower at its own pitch (for the video player's
//! speeds): short pieces of it are left out or repeated, each joined to the
//! one before where the two waves match best.

/// Seconds: a piece, the blend between two, and how far a match is looked for.
const PIECE: f64 = 0.060;
const BLEND: f64 = 0.010;
const SEARCH: f64 = 0.012;

pub struct Stretch {
    channels: usize,
    /// In frames (a sample of each channel).
    piece: usize,
    blend: usize,
    search: usize,
    /// Sound not used yet, interleaved.
    input: Vec<f32>,
    /// The end of the last piece, to blend into the next.
    tail: Vec<f32>,
    /// What is left of a frame when pieces don't start on whole ones.
    part: f64,
    /// Frames still to skip, of sound that hasn't come yet.
    ahead: usize,
}

impl Stretch {
    pub fn new(channels: usize, rate: u32) -> Self {
        let frames = |secs: f64| (secs * f64::from(rate)) as usize;
        Self { channels: channels.max(1), piece: frames(PIECE).max(4), blend: frames(BLEND).max(1), search: frames(SEARCH), input: Vec::new(), tail: Vec::new(), part: 0.0, ahead: 0 }
    }

    /// Forgets what came before (a seek).
    pub fn clear(&mut self) {
        self.input.clear();
        self.tail.clear();
        (self.part, self.ahead) = (0.0, 0);
    }

    /// `block` at `speed` times its own, as much of it as is ready.
    pub fn feed(&mut self, block: &[f32], speed: f32) -> Vec<f32> {
        let c = self.channels;
        self.input.extend_from_slice(block);
        let (step, mut from, mut out) = (self.piece - self.blend, self.ahead, Vec::new());
        while self.input.len() / c >= from + self.search + self.piece {
            let at = from + if self.tail.is_empty() { 0 } else { self.best(from) };
            let piece = &self.input[at * c..(at + self.piece) * c];
            for (i, &new) in piece[..self.blend * c].iter().enumerate() {
                let old = self.tail.get(i).copied().unwrap_or(new);
                let share = (i / c) as f32 / self.blend as f32;
                out.push(old + (new - old) * share);
            }
            out.extend_from_slice(&piece[self.blend * c..step * c]);
            self.tail.clear();
            self.tail.extend_from_slice(&piece[step * c..]);
            let skip = step as f64 * f64::from(speed) + self.part;
            self.part = skip.fract();
            from += skip as usize;
        }
        let have = self.input.len() / c;
        self.ahead = from.saturating_sub(have);
        from = from.min(have);
        self.input.drain(..from * c);
        out
    }

    /// Where from `from` on the wave goes on from the tail best.
    fn best(&self, from: usize) -> usize {
        let c = self.channels;
        let mut best = (f32::MIN, 0);
        for shift in 0..self.search {
            let candidate = &self.input[(from + shift) * c..][..self.blend * c];
            // (Every other frame's first channel tells them apart as well.)
            let (mut alike, mut loud) = (0.0f32, 1e-6f32);
            for (new, old) in candidate.iter().step_by(c * 2).zip(self.tail.iter().step_by(c * 2)) {
                alike += new * old;
                loud += new * new;
            }
            let score = alike / loud.sqrt();
            if score > best.0 {
                best = (score, shift);
            }
        }
        best.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone's length and pitch (upward zero crossings a second) at `speed`.
    fn tone(speed: f32) -> (f64, f64) {
        let rate = 48_000u32;
        let input: Vec<f32> = (0..rate * 2).flat_map(|i| [(i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5; 2]).collect();
        let mut stretch = Stretch::new(2, rate);
        let out: Vec<f32> = input.chunks(2 * 1024).flat_map(|b| stretch.feed(b, speed)).collect();
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        // Never a click: the steepest step of the tone itself is 0.029.
        assert!(left.windows(2).all(|w| (w[1] - w[0]).abs() < 0.06), "a click at {speed}");
        let secs = left.len() as f64 / f64::from(rate);
        let ups = left.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        (secs, ups as f64 / secs)
    }

    #[test]
    fn the_speed_changes_and_the_pitch_stays() {
        for speed in [0.25f32, 0.5, 0.75, 1.25, 1.5, 2.0, 3.0] {
            let (secs, pitch) = tone(speed);
            let wanted = 2.0 / f64::from(speed);
            assert!((secs - wanted).abs() < 0.1 / f64::from(speed) + 0.06, "{speed}: {secs} s for {wanted}");
            assert!((pitch - 440.0).abs() < 12.0, "{speed}: {pitch} Hz");
        }
    }
}
