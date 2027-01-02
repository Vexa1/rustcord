//! What the device does with the sound: two loops of samples, everything played and what is
//! to be streamed, and which programs that is. The sound thread never waits here: all of it
//! is atomics.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering::Relaxed};

/// How many frames the loops hold (a third of a second at 48 kHz).
pub const FRAMES: usize = 16_384;
/// More programs than this at once are streamed, or not, by the general rule.
const PROGRAMS: usize = 128;

/// Whoever played this many frames ago still counts as playing.
const LATELY: u64 = 96_000;

/// One loop of stereo sound. Each place knows the moment it was written for, so what is old
/// reads as silence and nothing ever has to be wiped.
struct Loop {
    /// The moment plus one (0: never).
    written: [AtomicU64; FRAMES],
    /// Two `f32`s.
    sound: [[AtomicU32; 2]; FRAMES],
}

impl Loop {
    const fn new() -> Self {
        Self { written: [const { AtomicU64::new(0) }; FRAMES], sound: [const { [AtomicU32::new(0), AtomicU32::new(0)] }; FRAMES] }
    }

    fn write(&self, start: u64, samples: &[f32], add: bool) {
        for (moment, frame) in (start..).zip(samples.chunks_exact(2)) {
            let at = moment as usize % FRAMES;
            let add = add && self.written[at].load(Relaxed) == moment + 1;
            for (slot, sample) in self.sound[at].iter().zip(frame) {
                let before = if add { f32::from_bits(slot.load(Relaxed)) } else { 0.0 };
                slot.store((before + sample).to_bits(), Relaxed);
            }
            self.written[at].store(moment + 1, Relaxed);
        }
    }

    fn frame(&self, moment: u64) -> [f32; 2] {
        let at = moment as usize % FRAMES;
        if self.written[at].load(Relaxed) != moment + 1 {
            return [0.0; 2];
        }
        [f32::from_bits(self.sound[at][0].load(Relaxed)), f32::from_bits(self.sound[at][1].load(Relaxed))]
    }
}

/// A program that has the device open.
struct Program {
    /// The sound server's number for it (0: nobody).
    client: AtomicU32,
    pid: AtomicI32,
    /// The moment after what it played last (0: nothing yet).
    played: AtomicU64,
    /// Its sound goes into the stream.
    streamed: AtomicBool,
}

/// Which programs are streamed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Without(Vec<i32>),
    Only(Vec<i32>),
}

impl Choice {
    /// `-1,2`: all but these processes. `+3,4`: these alone.
    pub fn parse(text: &str) -> Option<Self> {
        let list = |pids: &str| pids.split(',').filter(|pid| !pid.is_empty()).map(|pid| pid.parse().ok()).collect::<Option<Vec<i32>>>();
        match text.split_at_checked(1)? {
            ("-", pids) => list(pids).map(Self::Without),
            ("+", pids) => list(pids).map(Self::Only),
            _ => None,
        }
    }

    pub fn write(&self) -> String {
        let (sign, pids) = match self {
            Self::Without(pids) => ('-', pids),
            Self::Only(pids) => ('+', pids),
        };
        format!("{sign}{}", pids.iter().map(i32::to_string).collect::<Vec<_>>().join(","))
    }

    fn streams(&self, pid: i32) -> bool {
        match self {
            Self::Without(pids) => !pids.contains(&pid),
            Self::Only(pids) => pids.contains(&pid),
        }
    }
}

pub struct Mix {
    all: Loop,
    streamed: Loop,
    /// The moment everybody's sound came last.
    now: AtomicU64,
    programs: [Program; PROGRAMS],
    choice: Mutex<Choice>,
}

impl Mix {
    pub const fn new() -> Self {
        const NOBODY: Program = Program { client: AtomicU32::new(0), pid: AtomicI32::new(0), played: AtomicU64::new(0), streamed: AtomicBool::new(false) };
        Self { all: Loop::new(), streamed: Loop::new(), now: AtomicU64::new(0), programs: [const { NOBODY }; PROGRAMS], choice: Mutex::new(Choice::Without(Vec::new())) }
    }

    fn program(&self, client: u32) -> Option<&Program> {
        self.programs.iter().find(|program| client != 0 && program.client.load(Relaxed) == client)
    }

    pub fn opened(&self, client: u32, pid: i32) {
        // (Held meanwhile, so that no two take the same place.)
        let choice = self.choice.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(program) = self.programs.iter().find(|program| program.client.load(Relaxed) == 0) {
            program.pid.store(pid, Relaxed);
            program.played.store(0, Relaxed);
            program.streamed.store(choice.streams(pid), Relaxed);
            program.client.store(client, Relaxed);
        }
    }

    pub fn closed(&self, client: u32) {
        if let Some(program) = self.program(client) {
            program.client.store(0, Relaxed);
        }
    }

    /// The clock starts again from zero.
    pub fn began(&self) {
        self.now.store(0, Relaxed);
        for program in &self.programs {
            program.played.store(0, Relaxed);
        }
    }

    /// The processes that have the device open, each once, and whether they play now. (Those
    /// that don't yet count too: the choice has to be made before their first sound.)
    pub fn who(&self) -> Vec<(i32, bool)> {
        let now = self.now.load(Relaxed);
        let plays = |program: &Program| {
            let played = program.played.load(Relaxed);
            played != 0 && now.saturating_sub(played) < LATELY
        };
        let mut pids: Vec<(i32, bool)> = self.programs.iter().filter(|p| p.client.load(Relaxed) != 0).map(|p| (p.pid.load(Relaxed), plays(p))).collect();
        // (One that plays comes before its other places.)
        pids.sort_unstable_by_key(|(pid, plays)| (*pid, !plays));
        pids.dedup_by_key(|(pid, _)| *pid);
        pids
    }

    pub fn choice(&self) -> Choice {
        self.choice.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn choose(&self, choice: Choice) {
        let mut held = self.choice.lock().unwrap_or_else(|e| e.into_inner());
        for program in &self.programs {
            program.streamed.store(choice.streams(program.pid.load(Relaxed)), Relaxed);
        }
        *held = choice;
    }

    /// One program's sound, for the moment it will be heard.
    pub fn played(&self, client: u32, start: u64, samples: &[f32]) {
        let Some(program) = self.program(client) else { return };
        program.played.store(start + (samples.len() / 2) as u64, Relaxed);
        if program.streamed.load(Relaxed) {
            self.streamed.write(start, samples, true);
        }
    }

    /// Everybody's sound together.
    pub fn mixed(&self, start: u64, samples: &[f32]) {
        self.all.write(start, samples, false);
        self.now.store(start, Relaxed);
    }

    /// Four channels a frame: everything, then what is streamed.
    pub fn read(&self, start: u64, out: &mut [f32]) {
        for (moment, frame) in (start..).zip(out.chunks_exact_mut(4)) {
            frame[..2].copy_from_slice(&self.all.frame(moment));
            frame[2..].copy_from_slice(&self.streamed.frame(moment));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(mix: &Mix, start: u64) -> [f32; 4] {
        let mut frame = [9.0; 4];
        mix.read(start, &mut frame);
        frame
    }

    static ONE: Mix = Mix::new();
    static TWO: Mix = Mix::new();

    #[test]
    fn programs_are_streamed_as_chosen() {
        let mix = &ONE;
        mix.opened(1, 100);
        mix.opened(2, 200);
        mix.choose(Choice::parse("-100").unwrap());
        mix.opened(3, 300);
        // (RustCord's own copy of the sound, 100, isn't streamed; the others add up.)
        for (client, level) in [(1, 0.5), (2, 0.25), (3, 0.125)] {
            mix.played(client, 1000, &[level, -level]);
        }
        mix.mixed(1000, &[0.875, -0.875]);
        assert_eq!(read(mix, 1000), [0.875, -0.875, 0.375, -0.375]);
        // A moment nothing was played for is silent, also a lap later.
        assert_eq!(read(mix, 1001), [0.0; 4]);
        assert_eq!(read(mix, 1000 + FRAMES as u64), [0.0; 4]);
        mix.choose(Choice::parse("+300").unwrap());
        for client in [1, 2, 3] {
            mix.played(client, 1000 + FRAMES as u64, &[1.0, 1.0]);
        }
        assert_eq!(read(mix, 1000 + FRAMES as u64), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn who_plays_is_known() {
        let mix = &TWO;
        mix.opened(7, 70);
        mix.opened(8, 70);
        mix.opened(9, 90);
        assert_eq!(mix.who(), [(70, false), (90, false)]);
        mix.played(8, 0, &[0.0; 4]);
        mix.mixed(0, &[0.0; 4]);
        assert_eq!(mix.who(), [(70, true), (90, false)]);
        mix.mixed(LATELY * 2, &[0.0; 4]);
        assert_eq!(mix.who(), [(70, false), (90, false)]);
        mix.closed(9);
        assert_eq!(mix.who(), [(70, false)]);
        // A place left is taken again.
        mix.opened(9, 91);
        assert_eq!(mix.who(), [(70, false), (91, false)]);
    }

    #[test]
    fn choices_are_read_back() {
        for text in ["-", "+", "-1,2", "+30"] {
            assert_eq!(Choice::parse(text).unwrap().write(), text);
        }
        for text in ["", "1", "-a", "é"] {
            assert_eq!(Choice::parse(text), None, "{text}");
        }
    }
}
