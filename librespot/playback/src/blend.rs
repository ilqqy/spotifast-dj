//! Mixes the end of one track into the start of the next, on the beat where
//! both keep the same time, instead of playing one after the other.
//!
//! A track that ends in a blend is over, for everyone but the ear, when the
//! blend begins: the player reports its end there, and what is left of it
//! goes along with the next track's decoder. Queue and Connect see nothing but
//! a track that ended a little early.
//!
//! The idea and the shape of a transition follow Rustify
//! (github.com/Davidonchik/rustify, MIT).

use std::{
    f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, TAU},
    sync::atomic::{AtomicBool, Ordering},
};

use librespot_core::spclient::beats::Beat;

use crate::{
    SAMPLE_RATE,
    decoder::{
        AudioDecoder, AudioPacket, AudioPacketPosition, DecoderError, DecoderResult as Result,
    },
};

/// How long before a track's end the next one is made ready. The longest
/// transition has to fit, with time to load the track and DJ's line.
pub(crate) const PRELOAD_BEFORE_END_MS: u32 = 50_000;

/// Bars two tracks in time with each other take, the most that fit.
const BARS: [usize; 3] = [8, 4, 2];
const MIN_BEATS_MS: f64 = 3_000.0;
const MAX_BEATS_MS: f64 = 20_000.0;
/// How far the tempo of a track may be bent, a semitone at most.
const MAX_BEND: f64 = 0.06;
/// How far apart beats may fall in the middle of a transition and still
/// sound like one.
const MAX_BEAT_DRIFT_MS: f64 = 45.0;
/// The most of a track's end that is given up to leave on a beat, and the
/// most of a start to come in on one.
const MAX_CUT_END_MS: f64 = 15_000.0;
const MAX_CUT_START_MS: f64 = 5_000.0;
/// The plain fade of two tracks that don't share a tempo.
const FADE_MS: f64 = 6_000.0;
const MIN_FADE_MS: f64 = 2_500.0;
/// How long the next track takes back to its own tempo.
const GLIDE_MS: f64 = 8_000.0;
/// Below this the lows are, which only one track has at a time.
const LOWS_HZ: f64 = 200.0;
const CHUNK_FRAMES: usize = 1024;

pub(crate) const FRAMES_PER_MS: f64 = SAMPLE_RATE as f64 / 1000.0;

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether tracks go over into each other from now on.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub(crate) type Frame = [f64; 2];

/// Where and how one track goes over into the next. `leave_ms` and `enter_ms`
/// are positions in the tracks, `length_ms` is time that passes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Plan {
    pub leave_ms: f64,
    pub enter_ms: f64,
    pub length_ms: f64,
    /// How fast the next track plays while both sound.
    pub speed: f64,
    pub on_beat: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Song<'a> {
    pub duration_ms: f64,
    pub beats: &'a [Beat],
}

/// The transition from `a`, which has played up to `now_ms`, into `b`. `None`
/// when too little is left of `a`.
pub(crate) fn plan(a: Song, b: Song, now_ms: f64) -> Option<Plan> {
    BARS.into_iter()
        .find_map(|bars| on_beat(a, b, now_ms, bars))
        .or_else(|| fade(a, b, now_ms))
}

fn fade(a: Song, b: Song, now_ms: f64) -> Option<Plan> {
    let most = FADE_MS.min(a.duration_ms / 3.0).min(b.duration_ms / 3.0);
    let length_ms = most.min(a.duration_ms - now_ms);
    (length_ms >= MIN_FADE_MS).then_some(Plan {
        leave_ms: a.duration_ms - length_ms,
        enter_ms: 0.0,
        length_ms,
        speed: 1.0,
        on_beat: false,
    })
}

fn on_beat(a: Song, b: Song, now_ms: f64, bars: usize) -> Option<Plan> {
    let first = b.beats.iter().position(|beat| beat.bar)?;
    let enter_ms = b.beats[first].at_ms;
    if enter_ms > MAX_CUT_START_MS {
        return None;
    }
    let bar_starts: Vec<usize> = a
        .beats
        .iter()
        .enumerate()
        .filter(|(_, beat)| beat.bar && beat.at_ms <= a.duration_ms)
        .map(|(index, _)| index)
        .collect();
    // From the first beat of one bar to the first beat of another.
    let end = bar_starts.len().checked_sub(1)?;
    let (leave, end) = (bar_starts[end.checked_sub(bars)?], bar_starts[end]);
    let leave_ms = a.beats[leave].at_ms;
    let length_ms = a.beats[end].at_ms - leave_ms;
    if leave_ms < now_ms
        || !(MIN_BEATS_MS..=MAX_BEATS_MS).contains(&length_ms)
        || length_ms > (a.duration_ms / 3.0).min(b.duration_ms / 3.0)
        || a.duration_ms - a.beats[end].at_ms > MAX_CUT_END_MS
    {
        return None;
    }
    let count = end - leave;
    // Twice or half the tempo falls on the same beats too.
    [count, count * 2, count / 2]
        .into_iter()
        .find_map(|theirs| {
            let at = |index: usize| b.beats.get(first + index).map(|beat| beat.at_ms - enter_ms);
            let speed = at(theirs)? / length_ms;
            // The tempo is right on the whole; it has to be on the way as well.
            let in_time = [1, 2, 3].into_iter().all(|quarter| {
                let (Some(theirs), ours) = (
                    at(theirs * quarter / 4),
                    a.beats[leave + count * quarter / 4].at_ms - leave_ms,
                ) else {
                    return false;
                };
                (theirs / speed - ours).abs() <= MAX_BEAT_DRIFT_MS
            });
            (theirs > 0 && (speed - 1.0).abs() <= MAX_BEND && in_time).then_some(speed)
        })
        .map(|speed| Plan {
            leave_ms,
            enter_ms,
            length_ms,
            speed,
            on_beat: true,
        })
}

/// Hands out a decoder's packets frame by frame.
#[derive(Default)]
pub(crate) struct Feed {
    samples: Vec<f64>,
    at: usize,
    packet_ms: f64,
    /// Drop what comes before this position.
    from_ms: Option<f64>,
    /// Frames of silence before the first one.
    wait: usize,
    ended: bool,
}

impl Feed {
    /// Starts at `from_ms`, near which the decoder was sought to.
    pub(crate) fn starting_at(from_ms: f64) -> Self {
        Self {
            from_ms: Some(from_ms),
            packet_ms: from_ms,
            ..Self::default()
        }
    }

    pub(crate) fn next(&mut self, decoder: &mut dyn AudioDecoder) -> Result<Option<Frame>> {
        while self.at + 1 >= self.samples.len() {
            if self.ended {
                return Ok(None);
            }
            match decoder.next_packet()? {
                Some((position, AudioPacket::Samples(samples))) => {
                    self.packet_ms = f64::from(position.position_ms);
                    self.samples = samples;
                    self.at = 0;
                    if let (Some(from_ms), false) = (self.from_ms, self.samples.is_empty()) {
                        let ahead = ((from_ms - self.packet_ms) * FRAMES_PER_MS).round();
                        if ahead < 0.0 {
                            self.wait = -ahead as usize;
                            self.from_ms = None;
                        } else {
                            self.at = ahead as usize * 2;
                            if self.at < self.samples.len() {
                                self.from_ms = None;
                            }
                        }
                    }
                }
                // Never mixed: nothing to be heard in encoded packets.
                Some((_, AudioPacket::Raw(_))) => {}
                None => self.ended = true,
            }
        }
        if self.wait > 0 {
            self.wait -= 1;
            return Ok(Some([0.0; 2]));
        }
        let frame = [self.samples[self.at], self.samples[self.at + 1]];
        self.at += 2;
        Ok(Some(frame))
    }

    pub(crate) fn position_ms(&self) -> u32 {
        (self.packet_ms + (self.at / 2) as f64 / FRAMES_PER_MS) as u32
    }

    /// What was decoded and not handed out.
    pub(crate) fn rest(&mut self) -> Option<Vec<f64>> {
        let rest = self.samples.split_off(self.at.min(self.samples.len()));
        self.samples.clear();
        self.at = 0;
        (!rest.is_empty()).then_some(rest)
    }
}

/// What is left of a track when the next one takes over.
pub struct Outgoing {
    decoder: Box<dyn AudioDecoder + Send>,
    feed: Feed,
    /// Brings it to the level it had, as the next track's applies from now on.
    gain: f64,
    last: Frame,
}

impl Outgoing {
    pub(crate) fn new(decoder: Box<dyn AudioDecoder + Send>, gain: f64) -> Self {
        Self {
            decoder,
            feed: Feed::default(),
            gain,
            last: [0.0; 2],
        }
    }

    /// The next frame. Past the end it dies away, as a jump would click.
    pub(crate) fn next(&mut self) -> Frame {
        self.last = match self.feed.next(self.decoder.as_mut()) {
            Ok(Some(frame)) => frame.map(|sample| sample * self.gain),
            Ok(None) => self.last.map(|sample| sample * 0.995),
            Err(error) => {
                warn!("The last track ends early: {error}");
                self.feed.ended = true;
                self.last
            }
        };
        self.last
    }
}

/// A track that comes in over the one before it.
pub(crate) struct Blended {
    plan: Plan,
    outgoing: Option<Outgoing>,
    track: Box<dyn AudioDecoder + Send>,
    feed: Feed,
    /// Four frames to find the ones between them in, the second being where
    /// the track is, and how far past it that is.
    window: [Frame; 4],
    phase: f64,
    /// Frames until the blend begins, of the last track alone.
    lead: usize,
    /// Frames since then.
    at: usize,
    lows: [HighPass; 2],
    mixing: bool,
}

impl Blended {
    /// `track` has to be sought to `plan.enter_ms`; `outgoing` is `lead_ms`
    /// short of `plan.leave_ms`.
    pub(crate) fn new(
        plan: Plan,
        outgoing: Outgoing,
        lead_ms: f64,
        mut track: Box<dyn AudioDecoder + Send>,
    ) -> Self {
        let mut feed = Feed::starting_at(plan.enter_ms);
        let mut window = [[0.0; 2]; 4];
        for frame in &mut window[1..] {
            // A track that can't be read says so again when it plays.
            *frame = feed.next(track.as_mut()).ok().flatten().unwrap_or_default();
        }
        Self {
            plan,
            outgoing: Some(outgoing),
            track,
            feed,
            window,
            phase: 0.0,
            lead: (lead_ms.max(0.0) * FRAMES_PER_MS).round() as usize,
            at: 0,
            lows: [HighPass::new(LOWS_HZ); 2],
            mixing: true,
        }
    }

    fn length(&self) -> usize {
        (self.plan.length_ms * FRAMES_PER_MS) as usize
    }

    fn glide(&self) -> usize {
        if self.plan.speed == 1.0 {
            0
        } else {
            (GLIDE_MS * FRAMES_PER_MS) as usize
        }
    }

    fn speed(&self) -> f64 {
        let after = self.at.saturating_sub(self.length()) as f64;
        let back = (after / self.glide().max(1) as f64).min(1.0);
        // Eased at both ends, so that no change of pitch stands out.
        let back = back * back * (3.0 - 2.0 * back);
        self.plan.speed + (1.0 - self.plan.speed) * back
    }

    /// The incoming track's next frame at the speed it has now.
    fn incoming(&mut self) -> Result<Frame> {
        let [a, b, c, d] = self.window;
        let t = self.phase;
        let frame = std::array::from_fn(|side| {
            let (a, b, c, d) = (a[side], b[side], c[side], d[side]);
            // Catmull-Rom through the four; the second one itself at 0.
            let square = a - 2.5 * b + 2.0 * c - 0.5 * d;
            let cube = 0.5 * (d - a) + 1.5 * (b - c);
            b + t * (0.5 * (c - a) + t * (square + t * cube))
        });
        self.phase += self.speed();
        while self.phase >= 1.0 {
            self.phase -= 1.0;
            self.step()?;
        }
        Ok(frame)
    }

    fn step(&mut self) -> Result<()> {
        self.window.rotate_left(1);
        self.window[3] = self.feed.next(self.track.as_mut())?.unwrap_or_default();
        Ok(())
    }

    fn mixed(&mut self) -> Result<Frame> {
        if self.lead > 0 {
            self.lead -= 1;
            return Ok(self
                .outgoing
                .as_mut()
                .map(Outgoing::next)
                .unwrap_or_default());
        }
        let length = self.length();
        let mut incoming = self.incoming()?;
        let Some(outgoing) = &mut self.outgoing else {
            self.at += 1;
            return Ok(incoming);
        };
        let mut leaving = outgoing.next();
        let progress = self.at as f64 / length as f64;
        if self.plan.on_beat {
            // The lows change over in the middle: two bass lines at once are mud.
            let swap = ((progress - 0.5) / 0.1).clamp(0.0, 1.0);
            let thin = self.lows[0].run(leaving);
            let thin_incoming = self.lows[1].run(incoming);
            for side in 0..2 {
                leaving[side] += (thin[side] - leaving[side]) * swap;
                incoming[side] += (thin_incoming[side] - incoming[side]) * (1.0 - swap);
            }
        }
        // Equal power, so the level holds all the way.
        let (enters, leaves) = (progress * FRAC_PI_2).sin_cos();
        self.at += 1;
        if self.at >= length {
            self.outgoing = None;
        }
        Ok(std::array::from_fn(|side| {
            leaving[side] * leaves + incoming[side] * enters
        }))
    }

    fn position(&self) -> AudioPacketPosition {
        // The window holds the three frames read ahead.
        let position_ms = self.feed.position_ms();
        AudioPacketPosition {
            position_ms: position_ms.max(self.plan.enter_ms as u32),
            skipped: false,
        }
    }
}

impl AudioDecoder for Blended {
    fn speaks_after(&self) -> bool {
        self.track.speaks_after()
    }

    /// Whoever seeks wants this track, and at its own tempo.
    fn seek(&mut self, position_ms: u32) -> std::result::Result<u32, DecoderError> {
        self.outgoing = None;
        self.mixing = false;
        self.feed = Feed::default();
        self.track.seek(position_ms)
    }

    fn next_packet(&mut self) -> Result<Option<(AudioPacketPosition, AudioPacket)>> {
        if !self.mixing {
            let position = self.position();
            return match self.feed.rest() {
                Some(rest) => Ok(Some((position, AudioPacket::Samples(rest)))),
                None => self.track.next_packet(),
            };
        }
        let position = self.position();
        let mut samples = Vec::with_capacity(CHUNK_FRAMES * 2 + 8);
        for _ in 0..CHUNK_FRAMES {
            if self.outgoing.is_none() && self.at >= self.length() + self.glide() {
                // At its own speed again: the frames read ahead, and from then
                // on the packets as they come.
                self.mixing = false;
                samples.extend(self.window[1..].iter().flatten());
                break;
            }
            samples.extend(self.mixed()?);
        }
        Ok(Some((position, AudioPacket::Samples(samples))))
    }
}

/// Lets everything above a frequency through.
#[derive(Clone, Copy)]
struct HighPass {
    b: [f64; 3],
    a: [f64; 2],
    state: [[f64; 2]; 2],
}

impl HighPass {
    fn new(hz: f64) -> Self {
        let (sin, cos) = (TAU * hz / f64::from(SAMPLE_RATE)).sin_cos();
        let alpha = sin / (2.0 * FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        Self {
            b: [
                (1.0 + cos) / 2.0 / a0,
                -(1.0 + cos) / a0,
                (1.0 + cos) / 2.0 / a0,
            ],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            state: [[0.0; 2]; 2],
        }
    }

    fn run(&mut self, frame: Frame) -> Frame {
        std::array::from_fn(|side| {
            let (x, state) = (frame[side], &mut self.state[side]);
            let y = self.b[0] * x + state[0];
            state[0] = self.b[1] * x - self.a[0] * y + state[1];
            state[1] = self.b[2] * x - self.a[1] * y;
            y
        })
    }
}

/// A level that moves to where it is wanted instead of jumping.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Fader {
    level: f64,
    goal: f64,
    step: f64,
}

impl Fader {
    pub(crate) fn at(level: f64) -> Self {
        Self {
            level,
            goal: level,
            step: 0.0,
        }
    }

    /// Moves to `goal` over `ms`. Asked for the same again, it goes on.
    pub(crate) fn go(&mut self, goal: f64, ms: f64) {
        if self.goal != goal {
            self.goal = goal;
            self.step = (goal - self.level) / (ms * FRAMES_PER_MS);
        }
    }

    pub(crate) fn next(&mut self) -> f64 {
        let left = self.goal - self.level;
        if left.abs() <= self.step.abs() {
            self.level = self.goal;
        } else {
            self.level += self.step;
        }
        self.level
    }

    pub(crate) fn rests_at(&self, level: f64) -> bool {
        self.level == level && self.goal == level
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Plays `sound`, a function of the frame, in packets like a real decoder's.
    pub(crate) struct Sound<F> {
        pub sound: F,
        pub frames: usize,
        pub at: usize,
    }

    impl<F: Fn(usize) -> f64> AudioDecoder for Sound<F> {
        fn seek(&mut self, position_ms: u32) -> std::result::Result<u32, DecoderError> {
            // Like Ogg, to the packet the position is in.
            self.at = (f64::from(position_ms) * FRAMES_PER_MS) as usize / 1000 * 1000;
            Ok((self.at as f64 / FRAMES_PER_MS) as u32)
        }

        fn next_packet(&mut self) -> Result<Option<(AudioPacketPosition, AudioPacket)>> {
            if self.at >= self.frames {
                return Ok(None);
            }
            let end = (self.at + 1000).min(self.frames);
            let samples = (self.at..end)
                .flat_map(|frame| [(self.sound)(frame); 2])
                .collect();
            let position = AudioPacketPosition {
                position_ms: (self.at as f64 / FRAMES_PER_MS) as u32,
                skipped: false,
            };
            self.at = end;
            Ok(Some((position, AudioPacket::Samples(samples))))
        }
    }

    pub(crate) fn sound(
        ms: usize,
        sound: impl Fn(usize) -> f64 + Send + 'static,
    ) -> Box<dyn AudioDecoder + Send> {
        Box::new(Sound {
            sound,
            frames: (ms as f64 * FRAMES_PER_MS) as usize,
            at: 0,
        })
    }

    /// The left side of everything a decoder has to say, and where it said to be.
    pub(crate) fn hear(decoder: &mut dyn AudioDecoder) -> (Vec<f64>, Vec<(usize, u32)>) {
        let (mut heard, mut positions) = (Vec::new(), Vec::new());
        while let Some((position, packet)) = decoder.next_packet().unwrap() {
            positions.push((heard.len(), position.position_ms));
            heard.extend(packet.samples().unwrap().iter().step_by(2));
        }
        (heard, positions)
    }

    fn beats(bpm: f64, from_ms: f64, count: usize) -> Vec<Beat> {
        (0..count)
            .map(|n| Beat {
                at_ms: from_ms + n as f64 * 60_000.0 / bpm,
                bar: n % 4 == 0,
            })
            .collect()
    }

    fn song(beats: &[Beat]) -> Song<'_> {
        Song {
            duration_ms: 180_000.0,
            beats,
        }
    }

    #[test]
    fn tracks_in_time_meet_on_a_bar() {
        let (a, b) = (beats(120.0, 250.0, 356), beats(124.0, 700.0, 300));
        let plan = plan(song(&a), song(&b), 0.0).unwrap();
        assert!(plan.on_beat);
        assert_eq!((plan.length_ms, plan.enter_ms), (16_000.0, 700.0));
        assert!(a.iter().any(|beat| beat.bar && beat.at_ms == plan.leave_ms));
        assert!((plan.speed - 120.0 / 124.0).abs() < 1e-9);
    }

    #[test]
    fn a_late_plan_takes_fewer_bars() {
        let (a, b) = (beats(120.0, 0.0, 361), beats(120.0, 0.0, 360));
        let at = |now| plan(song(&a), song(&b), now).unwrap();
        assert_eq!(at(0.0).length_ms, 16_000.0);
        assert_eq!(at(170_000.0).length_ms, 8_000.0);
        assert_eq!(at(174_000.0).length_ms, 4_000.0);
        let late = at(177_000.0);
        assert_eq!((late.length_ms, late.on_beat), (3_000.0, false));
        assert_eq!(plan(song(&a), song(&b), 178_000.0), None);
    }

    #[test]
    fn half_the_tempo_is_in_time_and_another_one_fades() {
        let a = beats(140.0, 0.0, 420);
        let to = |b: &[Beat]| plan(song(&a), song(b), 0.0).unwrap();
        let half = to(&beats(70.0, 0.0, 200));
        assert!(half.on_beat && (half.speed - 1.0).abs() < 1e-9);
        let double = plan(song(&beats(70.0, 0.0, 210)), song(&a), 0.0).unwrap();
        assert!(double.on_beat && (double.speed - 1.0).abs() < 1e-9);
        for other in [beats(100.0, 0.0, 300), Vec::new()] {
            let fade = to(&other);
            assert_eq!((fade.on_beat, fade.speed), (false, 1.0));
            assert_eq!(fade.leave_ms + fade.length_ms, 180_000.0);
        }
    }

    #[test]
    fn music_is_not_thrown_away_for_a_beat() {
        let steady = beats(120.0, 0.0, 360);
        // A minute without a beat at the end, and half of one at the start.
        let fades = [
            plan(song(&beats(120.0, 0.0, 240)), song(&steady), 0.0),
            plan(song(&steady), song(&beats(120.0, 30_000.0, 300)), 0.0),
        ];
        for fade in fades {
            let fade = fade.unwrap();
            assert_eq!((fade.on_beat, fade.enter_ms), (false, 0.0));
        }
        // Out of time on the way, though the tempo is right on the whole.
        let mut drifting = steady.clone();
        for beat in &mut drifting[1..30] {
            beat.at_ms += 120.0;
        }
        assert!(!plan(song(&steady), song(&drifting), 0.0).unwrap().on_beat);
        let short = Song {
            duration_ms: 6_000.0,
            beats: &[],
        };
        assert_eq!(plan(short, song(&steady), 0.0), None);
    }

    fn click(bpm: f64, from_ms: f64) -> impl Fn(usize) -> f64 {
        move |frame| {
            let beat = 60.0 / bpm * f64::from(SAMPLE_RATE);
            let at = (frame as f64 - from_ms * FRAMES_PER_MS).rem_euclid(beat);
            // One smooth bump, two milliseconds wide.
            if at < 88.0 {
                (at / 88.0 * std::f64::consts::PI).sin()
            } else {
                0.0
            }
        }
    }

    #[test]
    fn the_beats_of_both_fall_together_and_the_tempo_comes_back() {
        let plan = Plan {
            leave_ms: 0.0,
            enter_ms: 700.0,
            length_ms: 16_000.0,
            speed: 120.0 / 124.0,
            on_beat: true,
        };
        // The last track is 50 ms short of the beat that is left on.
        let last = Outgoing::new(sound(40_000, click(120.0, 50.0)), 1.0);
        let mut track = sound(60_000, click(124.0, 700.0));
        track.seek(700).unwrap();
        let mut blended = Blended::new(plan, last, 50.0, track);
        let (heard, positions) = hear(&mut blended);

        let peaks: Vec<f64> = (1..heard.len() - 1)
            .filter(|&n| heard[n] > 0.3 && heard[n] >= heard[n - 1] && heard[n] > heard[n + 1])
            .map(|n| n as f64 / FRAMES_PER_MS)
            .collect();
        let while_both = peaks.iter().filter(|at| **at < 16_000.0);
        for at in while_both {
            // Both make one bump: a beat every 500 ms, a millisecond in.
            let off = (at - 51.0).rem_euclid(500.0);
            assert!(off < 2.0 || off > 498.0, "a beat at {at} ms");
        }
        let gaps: Vec<f64> = peaks.windows(2).map(|pair| pair[1] - pair[0]).collect();
        let last_gap = gaps[gaps.len() - 1];
        assert!((last_gap - 60_000.0 / 124.0).abs() < 0.1, "{last_gap}");
        assert!(gaps.iter().all(|gap| (480.0..502.0).contains(gap)));

        // It ends when the track does, and always tells where it is.
        for pair in positions.windows(2) {
            assert!(pair[0].1 <= pair[1].1);
        }
        let (frame, position) = positions[positions.len() - 1];
        let left = (heard.len() - frame) as f64 / FRAMES_PER_MS;
        assert!((f64::from(position) + left - 60_000.0).abs() < 2.0);
    }

    fn tone(hz: f64) -> impl Fn(usize) -> f64 {
        move |frame| (frame as f64 * TAU * hz / f64::from(SAMPLE_RATE)).sin() * 0.4
    }

    fn level(heard: &[f64]) -> f64 {
        (heard.iter().map(|x| x * x).sum::<f64>() / heard.len() as f64).sqrt()
            / (0.4 * FRAC_1_SQRT_2)
    }

    #[test]
    fn nothing_clicks_and_the_level_holds() {
        for on_beat in [false, true] {
            let plan = Plan {
                leave_ms: 0.0,
                enter_ms: 0.0,
                length_ms: 4_000.0,
                speed: if on_beat { 1.04 } else { 1.0 },
                on_beat,
            };
            // The last track ends early, in the middle of a wave.
            let last = Outgoing::new(sound(3_900, tone(700.0)), 1.0);
            let mut blended = Blended::new(plan, last, 0.0, sound(20_000, tone(1000.0)));
            let (heard, _) = hear(&mut blended);
            let jump = heard
                .windows(2)
                .map(|pair| (pair[1] - pair[0]).abs())
                .fold(0.0, f64::max);
            // The steps a tone of 1040 Hz makes by itself are 0.06.
            assert!(jump < 0.09, "a jump of {jump}");
            for (at, part) in heard.chunks(8_820).take(18).enumerate() {
                let level = level(part);
                assert!((level - 1.0).abs() < 0.06, "{level} at {at}/20");
            }
        }
    }

    #[test]
    fn only_one_track_has_the_lows() {
        let plan = Plan {
            leave_ms: 0.0,
            enter_ms: 0.0,
            length_ms: 4_000.0,
            speed: 1.0,
            on_beat: true,
        };
        let heard = |last: f64, track: f64| {
            let last = Outgoing::new(sound(9_000, tone(last)), 1.0);
            hear(&mut Blended::new(
                plan,
                last,
                0.0,
                sound(20_000, tone(track)),
            ))
            .0
        };
        let around = |heard: &[f64], ms: f64| {
            let at = (ms * FRAMES_PER_MS) as usize;
            level(&heard[at - 4_410..at + 4_410])
        };
        let (leaves, enters) = (heard(50.0, 0.0), heard(0.0, 50.0));
        assert!(around(&leaves, 1_600.0) > 0.7 && around(&leaves, 2_700.0) < 0.1);
        assert!(around(&enters, 1_600.0) < 0.1 && around(&enters, 2_700.0) > 0.7);
    }

    #[test]
    fn seeking_leaves_the_last_track_behind() {
        let plan = Plan {
            leave_ms: 0.0,
            enter_ms: 0.0,
            length_ms: 4_000.0,
            speed: 1.0,
            on_beat: false,
        };
        let last = Outgoing::new(sound(9_000, |_| 0.5), 2.0);
        let mut blended = Blended::new(plan, last, 0.0, sound(20_000, |_| 0.25));
        let (_, packet) = blended.next_packet().unwrap().unwrap();
        assert!(packet.samples().unwrap()[0] > 0.99, "at the level it had");
        blended.seek(10_000).unwrap();
        let (position, packet) = blended.next_packet().unwrap().unwrap();
        assert!((9_900..=10_000).contains(&position.position_ms));
        assert!(packet.samples().unwrap().iter().all(|x| *x == 0.25));
    }
}
