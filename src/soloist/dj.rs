//! Spotify's DJ over Soloist's music. Soloist plays the songs DJ picked as a
//! plain list and knows nothing of what DJ says about them, so the lines are
//! fetched through the librespot session and mixed into our audio route.

use std::{
    collections::VecDeque,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use librespot_core::Session;
use librespot_playback::{
    SAMPLE_RATE,
    narration::{self, Narration, Spoken, VOICE, Voice},
};
use librespot_protocol::context_track::ContextTrack;

/// How loud the music is under DJ's voice.
const UNDER_VOICE: f64 = 0.2;
/// How long the music takes to make room for the voice, and to come back.
const DUCK: Duration = Duration::from_millis(250);
const RISE: Duration = Duration::from_millis(1200);
/// How long a line that is cut short takes to fall silent.
const HUSH: Duration = Duration::from_millis(60);
/// How far into its song a line may still begin.
const LATEST: Duration = Duration::from_secs(8);
/// A jump forward within a song further than this is the listener's.
const SEEK: Duration = Duration::from_secs(3);
/// Lines held ready. Each is a few megabytes, and most songs have none.
const READY: usize = 2;
/// How long a set waits for its first line before it plays without.
const FIRST_LINE: Duration = Duration::from_secs(8);

/// One for the process: there is one Soloist, and one route it is heard by.
pub static BOOTH: Booth = Booth::new(&VOICE);

/// The lines of the set Soloist plays, and the one being heard.
pub struct Booth {
    voice: &'static Voice,
    desk: Mutex<Desk>,
    /// What the audio thread mixes in. It only ever tries for this lock, and
    /// everyone else holds it for a swap alone.
    air: Mutex<Option<OnAir>>,
    /// The audio thread is through with `air`.
    done: AtomicBool,
    /// Wakes the task that fetches lines.
    room: tokio::sync::Notify,
}

struct Desk {
    /// Tells the task of an earlier set that it is over.
    set: u64,
    open: bool,
    normalised: bool,
    fetching: bool,
    coming: VecDeque<(String, Narration)>,
    ready: VecDeque<(String, Spoken)>,
    /// The song Soloist plays, and when it would have begun.
    song: Option<(String, Instant)>,
}

struct OnAir {
    samples: Vec<f32>,
    /// The next frame, between two of the line's own.
    at: f64,
    voice: f64,
    music: f64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Booth {
    const fn new(voice: &'static Voice) -> Self {
        Self {
            voice,
            desk: Mutex::new(Desk {
                set: 0,
                open: false,
                normalised: true,
                fetching: false,
                coming: VecDeque::new(),
                ready: VecDeque::new(),
                song: None,
            }),
            air: Mutex::new(None),
            done: AtomicBool::new(false),
            room: tokio::sync::Notify::const_new(),
        }
    }

    /// Takes up a new set in place of the last, and waits a moment for the
    /// line its first song starts with.
    pub async fn open(&'static self, session: &Session, tracks: &[ContextTrack], normalised: bool) {
        self.close();
        let set = {
            let mut desk = lock(&self.desk);
            desk.open = true;
            desk.normalised = normalised;
            desk.set
        };
        self.extend(session, tracks);
        let first = tracks
            .first()
            .is_some_and(|track| narration::introduces(&track.metadata));
        if !first || self.voice.muted() {
            return;
        }
        let deadline = Instant::now() + FIRST_LINE;
        while Instant::now() < deadline {
            {
                let desk = lock(&self.desk);
                if desk.set != set || !desk.ready.is_empty() || !desk.fetching {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Adds the songs that follow the ones known so far.
    pub fn extend(&'static self, session: &Session, tracks: &[ContextTrack]) {
        let mut desk = lock(&self.desk);
        if !desk.open {
            return;
        }
        desk.coming.extend(
            tracks
                .iter()
                .filter(|track| narration::introduces(&track.metadata))
                .map(|track| (track.uri().to_owned(), track.metadata.clone())),
        );
        if !desk.fetching && !desk.coming.is_empty() {
            desk.fetching = true;
            tokio::spawn(self.fetch(session.clone(), desk.set));
        }
    }

    async fn fetch(&'static self, session: Session, set: u64) {
        loop {
            let next = {
                let mut desk = lock(&self.desk);
                if desk.set != set {
                    return;
                }
                if desk.ready.len() >= READY {
                    None
                } else if let Some((uri, narration)) = desk.coming.pop_front() {
                    Some((uri, narration, desk.normalised))
                } else {
                    desk.fetching = false;
                    return;
                }
            };
            let Some((uri, narration, normalised)) = next else {
                self.room.notified().await;
                continue;
            };
            // Nobody wants to hear it: the song plays without.
            if self.voice.muted() {
                continue;
            }
            if let Some(spoken) = narration::speak(&session, &narration, normalised).await {
                self.arrived(set, uri, spoken);
            }
        }
    }

    fn arrived(&self, set: u64, uri: String, spoken: Spoken) {
        let mut desk = lock(&self.desk);
        if desk.set == set {
            desk.ready.push_back((uri, spoken));
            self.cue(&mut desk);
        }
    }

    /// Something else plays: DJ has nothing more to say.
    pub fn close(&self) {
        {
            let mut desk = lock(&self.desk);
            desk.set += 1;
            desk.open = false;
            desk.fetching = false;
            desk.coming.clear();
            desk.ready.clear();
            desk.song = None;
        }
        self.room.notify_waiters();
        // A task between its look at the desk and its wait gets this one.
        self.room.notify_one();
        self.hush();
    }

    pub fn is_open(&self) -> bool {
        lock(&self.desk).open
    }

    /// Cuts the line being heard.
    pub fn hush(&self) {
        let last = lock(&self.air).take();
        self.done.store(false, Ordering::Release);
        if last.is_some() {
            self.voice.end();
        }
    }

    /// Clears away a line that is over. The audio thread can't free it.
    pub fn settle(&self) {
        if self.done.load(Ordering::Acquire) {
            self.hush();
        }
    }

    /// Follows what Soloist reports of its playback.
    pub fn follow(&self, message: &serde_json::Value) {
        self.settle();
        if message["is_active"] == false || message["status"] == "idle" {
            self.hush();
            return;
        }
        let Some(uri) = message["item"]["uri"].as_str() else {
            return;
        };
        let position =
            Duration::from_millis(message["position"]["position_ms"].as_u64().unwrap_or(0));
        let now = Instant::now();
        let mut desk = lock(&self.desk);
        if !desk.open {
            return;
        }
        // The same song again, with its line still unsaid, is a new start.
        let again = position < LATEST && desk.ready.iter().any(|(ready, _)| ready == uri);
        if let Some((song, began)) = &desk.song
            && song == uri
            && !again
        {
            if position > now.duration_since(*began) + SEEK {
                desk.song = Some((uri.to_owned(), now.checked_sub(position).unwrap_or(now)));
                drop(desk);
                self.hush();
            }
            return;
        }
        self.hush();
        desk.song = Some((uri.to_owned(), now.checked_sub(position).unwrap_or(now)));
        // Whatever comes before this song was skipped.
        if let Some(at) = desk.coming.iter().position(|(coming, _)| coming == uri) {
            desk.coming.drain(..at);
            desk.ready.retain(|(ready, _)| ready == uri);
        }
        self.cue(&mut desk);
    }

    /// Puts the playing song's line on the air, if it is there in time.
    fn cue(&self, desk: &mut Desk) {
        let Some((song, began)) = &desk.song else {
            return;
        };
        let Some(at) = desk.ready.iter().position(|(uri, _)| uri == song) else {
            return;
        };
        let late = began.elapsed() > LATEST;
        let line = desk.ready.drain(..=at).next_back();
        self.room.notify_one();
        let Some((_, spoken)) = line else {
            return;
        };
        if late || self.voice.muted() || spoken.samples.len() < 2 {
            return;
        }
        self.voice.begin(&spoken.text);
        let next = OnAir {
            samples: spoken.samples,
            at: 0.0,
            voice: 1.0,
            music: 1.0,
        };
        let last = lock(&self.air).replace(next);
        self.done.store(false, Ordering::Release);
        drop(last);
    }

    /// Lays the line over a block of interleaved stereo at `rate`. This is for
    /// the audio thread: it never waits, allocates or frees.
    pub fn mix(&self, block: &mut [f64], rate: u32) {
        let Ok(mut air) = self.air.try_lock() else {
            return;
        };
        let Some(line) = air.as_mut() else {
            return;
        };
        if self.done.load(Ordering::Relaxed) {
            return;
        }
        let per_frame = |time: Duration| 1.0 / (time.as_secs_f64() * f64::from(rate.max(1)));
        let (duck, rise, fall) = (per_frame(DUCK), per_frame(RISE), per_frame(HUSH));
        let step = f64::from(SAMPLE_RATE) / f64::from(rate.max(1));
        let cut = self.voice.interrupted();
        let mut energy = 0.0;
        for frame in block.as_chunks_mut::<2>().0 {
            if cut {
                line.voice = (line.voice - fall).max(0.0);
            }
            let said = line.next(step);
            if said.is_some() {
                line.music = (line.music - duck).max(UNDER_VOICE);
            } else {
                line.music = (line.music + rise).min(1.0);
            }
            let said = said.unwrap_or_default();
            for (sample, said) in frame.iter_mut().zip(said) {
                *sample = *sample * line.music + said;
                energy += said * said;
            }
        }
        self.voice.set_energy(energy / block.len().max(1) as f64);
        if line.over() && line.music >= 1.0 {
            self.done.store(true, Ordering::Release);
        }
    }
}

impl OnAir {
    fn over(&self) -> bool {
        self.voice <= 0.0 || self.at as usize + 1 >= self.samples.len() / 2
    }

    /// The line's next frame, or None once it is over.
    fn next(&mut self, step: f64) -> Option<[f64; 2]> {
        if self.over() {
            return None;
        }
        let frame = self.at as usize;
        let share = self.at.fract();
        self.at += step;
        Some([0, 1].map(|channel| {
            let here = f64::from(self.samples[frame * 2 + channel]);
            let next = f64::from(self.samples[frame * 2 + 2 + channel]);
            (here + (next - here) * share) * self.voice
        }))
    }
}

/// A booth of its own with a line on the air, for the audio path's tests.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn speaking() -> &'static Booth {
    let booth = tests::booth();
    booth.arrived(0, "a".into(), tests::spoken(1_000));
    booth.follow(&tests::playing("a", 0));
    booth
}

/// Readies a line of `ms` in the process's own booth, for the route's tests.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn ready(uri: &str, ms: usize) {
    lock(&BOOTH.desk).open = true;
    BOOTH.arrived(0, uri.into(), tests::spoken(ms));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Tests run side by side, so each has a booth and a voice of its own.
    pub(super) fn booth() -> &'static Booth {
        let voice = Box::leak(Box::new(Voice::new()));
        let booth = Box::leak(Box::new(Booth::new(voice)));
        lock(&booth.desk).open = true;
        booth
    }

    pub(super) fn spoken(ms: usize) -> Spoken {
        Spoken {
            samples: vec![0.1; ms * SAMPLE_RATE as usize / 1000 * 2],
            text: "Hello".into(),
        }
    }

    pub(super) fn playing(uri: &str, position_ms: u64) -> serde_json::Value {
        json!({"status":"playing", "is_active":true, "item":{"uri":uri},
            "position":{"position_ms":position_ms}})
    }

    /// `ms` of steady music through the booth, one channel of it.
    fn hear(booth: &Booth, rate: u32, ms: usize) -> Vec<f64> {
        let mut music = vec![0.5; ms * rate as usize / 1000 * 2];
        for block in music.chunks_mut(1024) {
            booth.mix(block, rate);
        }
        music.iter().step_by(2).copied().collect()
    }

    #[test]
    fn a_line_is_heard_over_its_own_song_alone() {
        for rate in [44_100, 48_000, 96_000] {
            let booth = booth();
            booth.arrived(0, "b".into(), spoken(2_000));
            booth.follow(&playing("a", 0));
            assert_eq!(booth.voice.line(), None);
            assert!(hear(booth, rate, 100).iter().all(|x| *x == 0.5));

            booth.follow(&playing("b", 40));
            assert_eq!(booth.voice.line().as_deref(), Some("Hello"));
            let heard = hear(booth, rate, 4_000);
            let at = |ms: usize| heard[ms * rate as usize / 1000];
            assert!((at(1_000) - 0.2).abs() < 1e-6, "music under the voice");
            assert!((at(1_990) - 0.2).abs() < 1e-6, "for as long as it lasts");
            assert!((at(3_900) - 0.5).abs() < 1e-9, "and back after it");
            // The voice itself starts and ends as recorded.
            let steps = heard.windows(2).filter(|w| (w[1] - w[0]).abs() > 0.01);
            assert!(steps.count() <= 1);
            booth.settle();
            assert_eq!(booth.voice.line(), None);
            assert!(lock(&booth.air).is_none());
        }
    }

    #[test]
    fn a_skipped_line_fades_and_the_music_returns() {
        let booth = booth();
        booth.arrived(0, "a".into(), spoken(5_000));
        booth.follow(&playing("a", 0));
        hear(booth, 48_000, 500);
        assert!(booth.voice.level() > 0.0);
        booth.voice.skip();
        let heard = hear(booth, 48_000, 2_000);
        assert!(heard.windows(2).all(|w| (w[1] - w[0]).abs() < 0.01));
        assert_eq!(heard.last(), Some(&0.5));
        booth.settle();
        assert_eq!(booth.voice.line(), None);
    }

    #[test]
    fn another_song_a_seek_or_the_end_cuts_the_line() {
        let cuts = [
            playing("b", 0),
            playing("a", 60_000),
            json!({"status":"idle"}),
            json!({"is_active":false}),
        ];
        for cut in cuts {
            let booth = booth();
            booth.arrived(0, "a".into(), spoken(5_000));
            booth.follow(&playing("a", 0));
            // Later reports of the same song change nothing.
            booth.follow(&playing("a", 900));
            booth.follow(&json!({"type":"volume_changed", "volume":40}));
            assert!(booth.voice.line().is_some());
            booth.follow(&cut);
            assert_eq!(booth.voice.line(), None, "{cut}");
        }
    }

    #[test]
    fn a_line_that_comes_late_is_said_only_near_the_start() {
        let late = booth();
        late.follow(&playing("a", 2_000));
        late.arrived(0, "a".into(), spoken(1_000));
        assert!(late.voice.line().is_some());

        let too_late = booth();
        too_late.follow(&playing("a", 30_000));
        too_late.arrived(0, "a".into(), spoken(1_000));
        assert_eq!(too_late.voice.line(), None);
        assert!(lock(&too_late.desk).ready.is_empty(), "nor kept");
    }

    #[test]
    fn a_muted_or_closed_booth_stays_silent() {
        let muted = booth();
        muted.voice.set_muted(true);
        muted.arrived(0, "a".into(), spoken(1_000));
        muted.follow(&playing("a", 0));
        assert_eq!(muted.voice.line(), None);
        assert!(hear(muted, 48_000, 100).iter().all(|x| *x == 0.5));

        let closed = booth();
        closed.arrived(0, "a".into(), spoken(1_000));
        closed.close();
        // From a set that is over.
        closed.arrived(0, "a".into(), spoken(1_000));
        closed.follow(&playing("a", 0));
        assert_eq!(closed.voice.line(), None);
    }

    #[test]
    fn skipping_ahead_drops_the_lines_in_between() {
        let booth = booth();
        {
            let mut desk = lock(&booth.desk);
            for uri in ["b", "c", "d"] {
                desk.coming.push_back((uri.into(), Narration::new()));
            }
        }
        booth.arrived(0, "a".into(), spoken(1_000));
        booth.follow(&playing("c", 0));
        let desk = lock(&booth.desk);
        assert!(desk.ready.is_empty());
        assert_eq!(desk.coming[0].0, "c", "its own may still come in time");
    }
}
