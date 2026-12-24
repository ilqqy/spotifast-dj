//! Spotify's DJ talks around the tracks it plays. A DJ context carries the
//! script of each line in its tracks' metadata (`narration.intro.ssml` and
//! friends); Spotify synthesizes it on request, and the line plays before or
//! after its track, never over it.

use std::{
    collections::{HashMap, VecDeque},
    io::Cursor,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use librespot_core::{Session, spclient::dj::spoken_text};
use symphonia::core::probe::Hint;

use crate::{
    blend::{self, Fader, Feed, Outgoing},
    config::PlayerConfig,
    decoder::{AudioDecoder, AudioPacket, AudioPacketPosition, DecoderResult, SymphoniaDecoder},
    player::db_to_ratio,
};

/// A track's `narration.*` metadata, as its context entry carries it.
pub type Narration = HashMap<String, String>;

/// What DJ is saying, for an interface to show and to cut short.
pub struct Voice {
    muted: AtomicBool,
    skip: AtomicBool,
    /// Loudness of the line's latest packet, 0 to 1, as the bits of an `f32`.
    level: AtomicU32,
    /// The words of the line being spoken.
    line: Mutex<Option<String>>,
}

/// One for the process: a line is spoken by a decoder deep inside the player,
/// and only one of them is heard at a time.
pub static VOICE: Voice = Voice::new();

impl Voice {
    pub const fn new() -> Self {
        Self {
            muted: AtomicBool::new(false),
            skip: AtomicBool::new(false),
            level: AtomicU32::new(0),
            line: Mutex::new(None),
        }
    }

    /// Leaves out every line from now on, the one being spoken included.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Goes on to the music, if a line is being spoken.
    pub fn skip(&self) {
        self.skip.store(true, Ordering::Relaxed);
    }

    /// The line being spoken, if one is.
    pub fn line(&self) -> Option<String> {
        self.line
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How loud the line is right now, 0 to 1.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// A line begins, spoken by a decoder or by whoever took it from [`speak`].
    pub fn begin(&self, text: &str) {
        // A skip asked for before this line was meant for another one.
        self.skip.store(false, Ordering::Relaxed);
        *self.line.lock().unwrap_or_else(PoisonError::into_inner) = Some(text.into());
    }

    fn hear(&self, samples: &[f64]) {
        self.set_energy(samples.iter().map(|s| s * s).sum::<f64>() / samples.len().max(1) as f64);
    }

    /// Takes the mean square of the samples being heard. Never waits.
    pub fn set_energy(&self, energy: f64) {
        let level = (energy.sqrt() * 5.0).min(1.0) as f32;
        self.level.store(level.to_bits(), Ordering::Relaxed);
    }

    /// The line is over, or cut short.
    pub fn end(&self) {
        self.level.store(0, Ordering::Relaxed);
        *self.line.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The line being spoken is not wanted any more.
    pub fn interrupted(&self) -> bool {
        self.muted() || self.skip.load(Ordering::Relaxed)
    }
}

/// Bounds synthesis plus download. The line is a nicety; the track must not
/// wait on it indefinitely.
const TIMEOUT: Duration = Duration::from_secs(8);

/// Spotify's loudness target, and the levels DJ declares for its own lines,
/// used when a line arrives without them.
const TARGET_LUFS: f64 = -14.0;
const DEFAULT_LOUDNESS: (f64, f64) = (-16.0, -3.0);

/// How loud music is under DJ's voice.
const UNDER_VOICE: f64 = 0.2;
/// How long before DJ is done the track it announces comes in.
const COME_IN_MS: f64 = 5_000.0;
/// How long music takes to make room for the voice, to come in under it, to
/// come up after it, and to leave.
const DUCK_MS: f64 = 800.0;
const RISE_UNDER_MS: f64 = 1_500.0;
const RISE_AFTER_MS: f64 = 1_200.0;
const LEAVE_MS: f64 = 3_000.0;
const SILENT_FRAMES: usize = 1024;

/// Wraps a track's decoder with its DJ lines, or returns it unchanged when it
/// has none. A line that fails to arrive is dropped: losing it is much smaller
/// than losing the music.
///
/// `track_factor` is the normalisation the player will apply to every packet,
/// lines included, so the lines are pre-scaled to land at their own level.
pub(crate) async fn narrate(
    session: &Session,
    config: &PlayerConfig,
    narration: &Narration,
    position_ms: u32,
    track_factor: f64,
    track: Box<dyn AudioDecoder + Send>,
) -> Box<dyn AudioDecoder + Send> {
    // Nothing to fetch, or to wait for, when nobody wants to hear it.
    if VOICE.muted() {
        return track;
    }
    // Resuming mid-track skips the introduction; it belongs to the start.
    // Otherwise the in-sequence intro, or the `jump` line when that is all there is.
    // Telling a skip to this track apart would need spirc to say how it got here.
    let intro_kind = match position_ms {
        0 if has_script(narration, "intro") => Some("intro"),
        0 => Some("jump"),
        _ => None,
    };
    let intro = async {
        match intro_kind {
            Some(kind) => line(session, config, narration, kind, track_factor).await,
            None => None,
        }
    };
    // Both at once, so a slow service delays the track by one timeout at most.
    let (intro, outro) = tokio::join!(
        intro,
        line(session, config, narration, "outro", track_factor)
    );

    if intro.is_none() && outro.is_none() {
        return track;
    }
    Box::new(Narrated {
        bed: (blend::enabled() && intro.is_some()).then(Bed::default),
        intro,
        track,
        track_done: false,
        outro,
        end_ms: position_ms,
        voice: &VOICE,
        speaking: false,
    })
}

/// A line on its own, for music this crate doesn't play: 44.1 kHz stereo.
pub struct Spoken {
    pub samples: Vec<f32>,
    pub text: String,
}

/// Whether DJ has something to say as this track starts.
pub fn introduces(narration: &Narration) -> bool {
    has_script(narration, "intro") || has_script(narration, "jump")
}

/// The line that introduces a track, or None when it has none or the line
/// can't be had. `normalised` says whether the music is levelled to Spotify's
/// loudness target, which the line then sits at too.
pub async fn speak(session: &Session, narration: &Narration, normalised: bool) -> Option<Spoken> {
    let config = PlayerConfig {
        normalisation: normalised,
        normalisation_pregain_db: 0.0,
        ..PlayerConfig::default()
    };
    let kind = if has_script(narration, "intro") {
        "intro"
    } else {
        "jump"
    };
    let line = line(session, &config, narration, kind, 1.0).await?;
    Some(Spoken {
        samples: line.packets.iter().flatten().map(|s| *s as f32).collect(),
        text: line.text,
    })
}

fn has_script(narration: &Narration, kind: &str) -> bool {
    narration
        .get(&format!("narration.{kind}.ssml"))
        .is_some_and(|ssml| !ssml.is_empty())
}

async fn line(
    session: &Session,
    config: &PlayerConfig,
    narration: &Narration,
    kind: &str,
    track_factor: f64,
) -> Option<Line> {
    if !has_script(narration, kind) {
        return None;
    }
    let field = |key: &str| {
        narration
            .get(&format!("narration.{kind}.{key}"))
            .map(String::as_str)
            .unwrap_or_default()
    };

    let spclient = session.spclient();
    let fetch = spclient.get_narration(field("ssml"), field("voice"), field("tts_provider"));
    let mp3 = match tokio::time::timeout(TIMEOUT, fetch).await {
        Ok(Ok(mp3)) => mp3,
        Ok(Err(e)) => {
            warn!("DJ {kind} line unavailable, skipping it: {e}");
            return None;
        }
        Err(_) => {
            warn!(
                "DJ {kind} line took over {}s, skipping it",
                TIMEOUT.as_secs()
            );
            return None;
        }
    };

    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let mut decoder = match SymphoniaDecoder::new(Cursor::new(mp3.to_vec()), hint) {
        Ok(decoder) => decoder,
        Err(e) => {
            warn!("DJ {kind} line undecodable, skipping it: {e}");
            return None;
        }
    };

    let loudness = field("loudness").parse::<f64>().ok();
    let true_peak = field("true_peak").parse::<f64>().ok();
    let (loudness, true_peak) = loudness.zip(true_peak).unwrap_or(DEFAULT_LOUDNESS);
    let gain = line_factor(config, loudness, true_peak) / track_factor;
    info!("DJ {kind} line ready, {} bytes, gain {gain:.2}", mp3.len());

    let text = spoken_text(field("ssml")).unwrap_or_default();
    Some(Line::new(&mut decoder, gain, text))
}

/// What a line needs to sit at the level normalised music plays at: Spotify's
/// target plus the listener's pregain, held below full scale at its peak.
/// Without normalisation the music plays as mastered and the line as rendered.
fn line_factor(config: &PlayerConfig, loudness: f64, true_peak: f64) -> f64 {
    if !config.normalisation {
        return 1.0;
    }
    let factor = db_to_ratio(TARGET_LUFS - loudness + config.normalisation_pregain_db);
    factor.min(db_to_ratio(-true_peak))
}

/// A line, decoded ahead: a few seconds of speech, whose end has to be known
/// before it comes.
struct Line {
    packets: VecDeque<Vec<f64>>,
    /// Samples in `packets`.
    left: usize,
    text: String,
}

impl Line {
    fn new(decoder: &mut dyn AudioDecoder, gain: f64, text: String) -> Self {
        let mut packets = VecDeque::new();
        loop {
            match decoder.next_packet() {
                Ok(Some((_, AudioPacket::Samples(mut samples)))) => {
                    samples.iter_mut().for_each(|s| *s *= gain);
                    packets.push_back(samples);
                }
                Ok(Some((_, AudioPacket::Raw(_)))) => {}
                Ok(None) => break,
                Err(e) => {
                    warn!("DJ line is cut short, dropping the rest: {e}");
                    break;
                }
            }
        }
        Self {
            left: packets.iter().map(Vec::len).sum(),
            packets,
            text,
        }
    }

    /// The next packet of the line, or None once it ends.
    fn next(&mut self) -> Option<AudioPacket> {
        let samples = self.packets.pop_front()?;
        self.left -= samples.len();
        Some(AudioPacket::Samples(samples))
    }

    fn left_ms(&self) -> f64 {
        (self.left / 2) as f64 / blend::FRAMES_PER_MS
    }
}

/// Plays the introduction, then the track, then the closing remark. Position
/// stays the track's throughout: 0 while it is introduced, its end while the
/// DJ signs off.
struct Narrated {
    /// The introduction is spoken over music, rather than before it.
    bed: Option<Bed>,
    intro: Option<Line>,
    track: Box<dyn AudioDecoder + Send>,
    track_done: bool,
    outro: Option<Line>,
    end_ms: u32,
    voice: &'static Voice,
    /// `voice` tells of a line of this track.
    speaking: bool,
}

/// The music under an introduction: the end of the last track, if that led
/// here, and then the start of the one announced.
struct Bed {
    last: Option<Outgoing>,
    last_level: Fader,
    feed: Feed,
    level: Fader,
    /// The announced track is playing.
    started: bool,
    /// The length of the introduction, once it has begun.
    intro_ms: Option<f64>,
}

impl Default for Bed {
    fn default() -> Self {
        Self {
            last: None,
            last_level: Fader::at(1.0),
            feed: Feed::default(),
            level: Fader::at(0.0),
            started: false,
            intro_ms: None,
        }
    }
}

impl Narrated {
    /// The next packet of an introduction and the music under it. Goes on
    /// after the last word, until the track is as loud as it should be.
    fn speak_over(&mut self, mut bed: Bed) -> DecoderResult<(AudioPacketPosition, AudioPacket)> {
        let intro_ms = *bed
            .intro_ms
            .get_or_insert_with(|| self.intro.as_ref().map_or(0.0, Line::left_ms));
        let spoken = self.intro.take().and_then(|intro| self.speak(intro));
        let mut samples = match spoken {
            Some((intro, AudioPacket::Samples(samples))) => {
                self.intro = Some(intro);
                samples
            }
            _ => vec![0.0; SILENT_FRAMES * 2],
        };
        match &self.intro {
            Some(intro) if intro.left_ms() > COME_IN_MS.min(intro_ms / 2.0) => {
                bed.last_level.go(UNDER_VOICE, DUCK_MS);
            }
            Some(_) => {
                bed.started = true;
                bed.last_level.go(0.0, LEAVE_MS);
                bed.level.go(UNDER_VOICE, RISE_UNDER_MS);
            }
            None => {
                bed.started = true;
                bed.last_level.go(0.0, LEAVE_MS);
                bed.level.go(1.0, RISE_AFTER_MS);
            }
        }
        if bed.started {
            self.end_ms = bed.feed.position_ms();
        }
        let position = AudioPacketPosition {
            position_ms: self.end_ms,
            skipped: false,
        };
        for frame in samples.chunks_exact_mut(2) {
            if let Some(last) = &mut bed.last {
                let level = bed.last_level.next();
                let music = last.next();
                frame[0] += music[0] * level;
                frame[1] += music[1] * level;
            }
            if bed.started
                && let Some(music) = bed.feed.next(self.track.as_mut())?
            {
                let level = bed.level.next();
                frame[0] += music[0] * level;
                frame[1] += music[1] * level;
            }
        }
        if bed.last_level.rests_at(0.0) {
            bed.last = None;
        }
        if self.intro.is_none() && bed.last.is_none() && bed.level.rests_at(1.0) {
            // From here on the track's own packets, after what is left of one.
            samples.extend(bed.feed.rest().into_iter().flatten());
        } else {
            self.bed = Some(bed);
        }
        Ok((position, AudioPacket::Samples(samples)))
    }

    /// The next packet of a line, which is over once it has none.
    fn speak(&mut self, mut line: Line) -> Option<(Line, AudioPacket)> {
        if !self.speaking {
            self.voice.begin(&line.text);
            self.speaking = true;
        }
        let packet = if self.voice.interrupted() {
            None
        } else {
            line.next()
        };
        match packet {
            Some(packet) => {
                if let AudioPacket::Samples(samples) = &packet {
                    self.voice.hear(samples);
                }
                Some((line, packet))
            }
            None => {
                self.hush();
                None
            }
        }
    }

    fn hush(&mut self) {
        if std::mem::take(&mut self.speaking) {
            self.voice.end();
        }
    }
}

/// Another track chosen mid-line leaves the line unfinished.
impl Drop for Narrated {
    fn drop(&mut self) {
        self.hush();
    }
}

impl AudioDecoder for Narrated {
    fn intro_ms(&self) -> Option<f64> {
        self.intro.as_ref().map(Line::left_ms)
    }

    fn talk_over(&mut self, last: Outgoing) -> Option<Outgoing> {
        if self.intro.is_none() {
            return Some(last);
        }
        self.bed.get_or_insert_default().last = Some(last);
        None
    }

    fn speaks_after(&self) -> bool {
        self.outro.is_some() && !self.voice.muted()
    }

    /// Seeking means the listener wants the music, so an introduction still
    /// playing is abandoned. The closing remark stays: it follows the end.
    fn seek(&mut self, position_ms: u32) -> Result<u32, crate::decoder::DecoderError> {
        self.hush();
        self.bed = None;
        self.intro = None;
        self.track_done = false;
        self.track.seek(position_ms)
    }

    fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
        let at = |position_ms| AudioPacketPosition {
            position_ms,
            skipped: false,
        };

        if let Some(bed) = self.bed.take() {
            return self.speak_over(bed).map(Some);
        }
        if let Some(intro) = self.intro.take()
            && let Some((intro, packet)) = self.speak(intro)
        {
            self.intro = Some(intro);
            return Ok(Some((at(self.end_ms), packet)));
        }
        if !self.track_done {
            match self.track.next_packet()? {
                Some((position, packet)) => {
                    self.end_ms = position.position_ms;
                    return Ok(Some((position, packet)));
                }
                None => self.track_done = true,
            }
        }
        if let Some(outro) = self.outro.take()
            && let Some((outro, packet)) = self.speak(outro)
        {
            self.outro = Some(outro);
            return Ok(Some((at(self.end_ms), packet)));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::DecoderError;

    /// A track of `n` one-sample packets, 10 ms apart.
    struct Fake {
        next: u32,
        n: u32,
    }

    impl AudioDecoder for Fake {
        fn seek(&mut self, position_ms: u32) -> Result<u32, DecoderError> {
            self.next = position_ms / 10;
            Ok(position_ms)
        }

        fn next_packet(&mut self) -> DecoderResult<Option<(AudioPacketPosition, AudioPacket)>> {
            if self.next >= self.n {
                return Ok(None);
            }
            self.next += 1;
            let position = AudioPacketPosition {
                position_ms: (self.next - 1) * 10,
                skipped: false,
            };
            Ok(Some((position, AudioPacket::Samples(vec![1.0]))))
        }
    }

    fn drain(decoder: &mut dyn AudioDecoder) -> Vec<u32> {
        std::iter::from_fn(|| decoder.next_packet().unwrap())
            .map(|(position, _)| position.position_ms)
            .collect()
    }

    #[test]
    fn plays_the_track_through_without_lines() {
        let mut narrated = Narrated {
            bed: None,
            intro: None,
            track: Box::new(Fake { next: 0, n: 3 }),
            track_done: false,
            outro: None,
            end_ms: 0,
            voice: voice(),
            speaking: false,
        };
        assert_eq!(drain(&mut narrated), [0, 10, 20]);
    }

    fn line(n: u32) -> Option<Line> {
        Some(Line::new(&mut Fake { next: 0, n }, 0.5, "Hello".into()))
    }

    /// Tests run side by side, so each has a voice of its own.
    fn voice() -> &'static Voice {
        Box::leak(Box::new(Voice::new()))
    }

    #[test]
    fn a_skipped_line_gives_way_to_the_music() {
        let voice = voice();
        let mut narrated = Narrated {
            bed: None,
            intro: line(5),
            track: Box::new(Fake { next: 0, n: 2 }),
            track_done: false,
            outro: line(1),
            end_ms: 0,
            voice,
            speaking: false,
        };
        // Pressed before anything is said, it skips nothing.
        voice.skip();
        narrated.next_packet().unwrap();
        assert_eq!(voice.line().as_deref(), Some("Hello"));
        assert!(voice.level() > 0.0);
        voice.skip();
        assert_eq!(drain(&mut narrated), [0, 10, 10], "the outro is still said");
        assert_eq!(voice.line(), None);
        assert_eq!(voice.level(), 0.0);
    }

    #[test]
    fn a_muted_dj_and_a_dropped_track_leave_no_line_behind() {
        let voice = voice();
        let narrated = || Narrated {
            bed: None,
            intro: line(5),
            track: Box::new(Fake { next: 0, n: 2 }),
            track_done: false,
            outro: line(1),
            end_ms: 0,
            voice,
            speaking: false,
        };
        let mut dropped = narrated();
        dropped.next_packet().unwrap();
        // A track loaded ahead says nothing yet, so it silences nobody.
        drop(narrated());
        assert!(voice.line().is_some());
        drop(dropped);
        assert_eq!(voice.line(), None);
        voice.set_muted(true);
        assert_eq!(drain(&mut narrated()), [0, 10]);
        assert_eq!(voice.line(), None);
    }

    #[test]
    fn the_dj_speaks_before_and_after_at_the_tracks_edges() {
        let mut narrated = Narrated {
            bed: None,
            intro: line(2),
            track: Box::new(Fake { next: 0, n: 3 }),
            track_done: false,
            outro: line(2),
            end_ms: 0,
            voice: voice(),
            speaking: false,
        };
        let packets: Vec<_> = std::iter::from_fn(|| narrated.next_packet().unwrap())
            .map(|(position, packet)| (position.position_ms, packet.samples().unwrap()[0]))
            .collect();
        assert_eq!(
            packets,
            [
                (0, 0.5),
                (0, 0.5),
                (0, 1.0),
                (10, 1.0),
                (20, 1.0),
                (20, 0.5),
                (20, 0.5)
            ]
        );
    }

    #[test]
    fn seeking_skips_the_intro_but_keeps_the_outro() {
        let mut narrated = Narrated {
            bed: None,
            intro: line(5),
            track: Box::new(Fake { next: 0, n: 5 }),
            track_done: false,
            outro: line(1),
            end_ms: 0,
            voice: voice(),
            speaking: false,
        };
        narrated.next_packet().unwrap();
        narrated.seek(30).unwrap();
        assert_eq!(drain(&mut narrated), [30, 40, 40]);
    }

    #[test]
    fn seeking_resumes_the_track() {
        let mut narrated = Narrated {
            bed: None,
            intro: None,
            track: Box::new(Fake { next: 0, n: 5 }),
            track_done: false,
            outro: None,
            end_ms: 0,
            voice: voice(),
            speaking: false,
        };
        assert_eq!(drain(&mut narrated), [0, 10, 20, 30, 40]);
        narrated.seek(20).unwrap();
        assert_eq!(drain(&mut narrated), [20, 30, 40]);
    }

    #[test]
    fn a_line_sits_at_the_target_below_full_scale() {
        let config = PlayerConfig {
            normalisation: true,
            normalisation_pregain_db: 0.0,
            ..PlayerConfig::default()
        };
        // -16 LUFS needs +2 dB to reach -14.
        assert!((line_factor(&config, -16.0, -3.0) - db_to_ratio(2.0)).abs() < 1e-9);
        // A peak at -1 dBTP caps the gain at +1 dB.
        assert!((line_factor(&config, -20.0, -1.0) - db_to_ratio(1.0)).abs() < 1e-9);
        let off = PlayerConfig {
            normalisation: false,
            ..PlayerConfig::default()
        };
        assert_eq!(line_factor(&off, -16.0, -3.0), 1.0);
    }

    #[test]
    fn dj_talks_over_the_end_of_one_track_and_the_start_of_the_next() {
        use crate::blend::tests::{hear, sound};
        let introduced = |voice| Narrated {
            bed: None,
            // Silence, so that only the music is heard.
            intro: Some(Line::new(sound(12_000, |_| 0.0).as_mut(), 1.0, "Hi".into())),
            track: sound(30_000, |_| 0.5),
            track_done: false,
            outro: None,
            end_ms: 0,
            voice,
            speaking: false,
        };
        let mut narrated = introduced(voice());
        assert_eq!(narrated.intro_ms().map(f64::round), Some(12_000.0));
        let last = Outgoing::new(sound(6_000, |_| 0.25), 4.0);
        assert!(narrated.talk_over(last).is_none());
        let (heard, positions) = hear(&mut narrated);
        let at = |ms: f64| heard[(ms * blend::FRAMES_PER_MS) as usize];
        assert!(at(0.0) > 0.99, "the last track, as loud as it was");
        assert!((at(3_000.0) - 0.2).abs() < 1e-9, "and then under the voice");
        assert!(at(6_500.0) < 0.01, "until it ends");
        assert!((at(9_500.0) - 0.1).abs() < 1e-9, "the next one comes in");
        assert!((at(14_000.0) - 0.5).abs() < 1e-9, "and is on its own");
        assert!(
            heard
                .windows(2)
                .all(|pair| (pair[1] - pair[0]).abs() < 0.01)
        );
        let length = heard.len() as f64 / blend::FRAMES_PER_MS;
        assert!((length - 37_000.0).abs() < 50.0, "{length}");
        assert!(positions.windows(2).all(|pair| pair[0].1 <= pair[1].1));

        // Skipped, DJ stops and the music doesn't.
        let voice = voice();
        let mut narrated = introduced(voice);
        let last = Outgoing::new(sound(20_000, |_| 0.25), 4.0);
        assert!(narrated.talk_over(last).is_none());
        for _ in 0..100 {
            narrated.next_packet().unwrap();
        }
        voice.skip();
        let (heard, _) = hear(&mut narrated);
        assert_eq!(voice.line(), None);
        assert!(heard.iter().all(|x| *x > 0.1), "never silent");
        assert_eq!(heard[heard.len() - 1], 0.5);
        let length = heard.len() as f64 / blend::FRAMES_PER_MS;
        assert!((length - 30_000.0).abs() < 50.0, "{length}");
    }

    #[test]
    fn without_a_line_the_last_track_is_given_back() {
        use crate::blend::tests::sound;
        let mut narrated = Narrated {
            bed: None,
            intro: None,
            track: sound(1_000, |_| 0.5),
            track_done: false,
            outro: line(1),
            end_ms: 0,
            voice: voice(),
            speaking: false,
        };
        assert!(narrated.speaks_after() && narrated.intro_ms().is_none());
        let last = Outgoing::new(sound(1_000, |_| 0.5), 1.0);
        assert!(narrated.talk_over(last).is_some());
    }
}
