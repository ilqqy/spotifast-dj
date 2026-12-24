//! The conversation with Spotify's DJ: what was asked of it and what it said.

use std::time::{Duration, Instant};

use librespot_core::error::ErrorKind;

/// The longest request Spotify's own clients send, in characters.
pub const MAX_PROMPT_CHARS: usize = librespot_core::spclient::dj::MAX_PROMPT_CHARS;
/// Songs remembered as played by DJ.
const MAX_PLAYED: usize = 300;
/// Messages kept; older ones scroll away for good.
const MAX_MESSAGES: usize = 100;
/// How long a set DJ picks by itself may take to start.
const PICK_TIMEOUT: Duration = Duration::from_secs(40);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Asked(String),
    /// The choice was left to DJ.
    Picked,
    Said(String),
    /// The set plays, but DJ introduced it without a word.
    Playing,
    /// Something else was picked while DJ was thinking.
    Superseded,
    Failed(Failure),
}

impl Message {
    fn is_prompt(&self) -> bool {
        matches!(self, Self::Asked(_) | Self::Picked)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Playback on this computer isn't connected.
    NotConnected,
    /// Soloist plays, but the session DJ answers through isn't signed in.
    NoAccess,
    /// Spotify offers this account no DJ, or no requests.
    Unavailable,
    /// DJ had no songs for the request.
    NothingFound,
    TimedOut,
    Other,
}

impl From<ErrorKind> for Failure {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::Unavailable | ErrorKind::PermissionDenied => Self::Unavailable,
            ErrorKind::NotFound => Self::NothingFound,
            ErrorKind::DeadlineExceeded => Self::TimedOut,
            _ => Self::Other,
        }
    }
}

/// What DJ did about the last request, and how long it took.
#[derive(Clone, Copy, Debug)]
pub struct Thought {
    /// Words were sent, rather than the choice left to DJ.
    pub request: bool,
    /// The steps are unfolded.
    pub open: bool,
    pub failed: bool,
    since: Instant,
    ended: Option<Instant>,
}

impl Thought {
    fn new(request: bool) -> Self {
        Self {
            request,
            open: true,
            failed: false,
            since: Instant::now(),
            ended: None,
        }
    }

    pub fn working(&self) -> bool {
        self.ended.is_none()
    }

    pub fn elapsed(&self) -> Duration {
        self.ended
            .unwrap_or_else(Instant::now)
            .duration_since(self.since)
    }
}

#[derive(Clone, Copy, Debug)]
struct Waiting {
    request: u64,
    /// The app's play choice when the request was made.
    choice: u64,
}

#[derive(Default)]
pub struct Chat {
    /// The panel is open.
    pub open: bool,
    pub draft: String,
    pub messages: Vec<Message>,
    pub suggestions: Vec<String>,
    /// Suggestions were asked for since the panel last opened.
    pub suggestions_asked: bool,
    /// Which suggestion is on offer; the panel shows one at a time.
    pub suggestion: usize,
    pub thought: Option<Thought>,
    /// When the last request and the last answer appeared, to ease them in.
    pub asked_at: Option<Instant>,
    pub said_at: Option<Instant>,
    waiting: Option<Waiting>,
    last_request: u64,
    /// URI and title of what DJ played since the app started, oldest first.
    played: Vec<(String, String)>,
}

impl Chat {
    pub fn waiting(&self) -> bool {
        self.waiting.is_some()
    }

    /// DJ is busy with a request, or with a set of its own choosing.
    pub fn thinking(&self) -> bool {
        self.thought.is_some_and(|thought| thought.working())
    }

    /// The last thing asked of DJ.
    pub fn prompt(&self) -> Option<&Message> {
        self.messages.iter().rfind(|message| message.is_prompt())
    }

    /// What DJ said last, unless something was asked since.
    pub fn reply(&self) -> Option<&Message> {
        self.messages.last().filter(|message| !message.is_prompt())
    }

    pub fn say(&mut self, message: Message) {
        let now = Instant::now();
        if message.is_prompt() {
            self.asked_at = Some(now);
        } else {
            self.said_at = Some(now);
            match &mut self.thought {
                Some(thought) if thought.working() => {
                    thought.ended = Some(now);
                    thought.open = false;
                    thought.failed = matches!(message, Message::Failed(_) | Message::Superseded);
                }
                // The steps belong to one answer, not to the lines after it.
                thought => *thought = None,
            }
        }
        self.messages.push(message);
        let extra = self.messages.len().saturating_sub(MAX_MESSAGES);
        self.messages.drain(..extra);
    }

    /// Notes a request and returns its number and trimmed text, or nothing
    /// when there is nothing to ask or an answer is still awaited.
    pub fn ask(&mut self, text: &str, choice: u64) -> Option<(u64, String)> {
        let text: String = text.trim().chars().take(MAX_PROMPT_CHARS).collect();
        if text.is_empty() || self.waiting() {
            return None;
        }
        self.last_request += 1;
        self.waiting = Some(Waiting {
            request: self.last_request,
            choice,
        });
        self.say(Message::Asked(text.clone()));
        self.thought = Some(Thought::new(true));
        Some((self.last_request, text))
    }

    /// Notes that DJ picks the next set by itself.
    pub fn pick(&mut self) {
        self.say(Message::Picked);
        self.thought = Some(Thought::new(false));
    }

    /// Notes that DJ picks the next set and its answer is to be played from
    /// here. It takes the place of an answer still awaited.
    pub fn await_pick(&mut self, choice: u64) -> u64 {
        // The panel's button has said so already.
        if self.waiting() || !self.thinking() {
            self.pick();
        }
        self.last_request += 1;
        self.waiting = Some(Waiting {
            request: self.last_request,
            choice,
        });
        self.last_request
    }

    /// Gives up on a set DJ was to pick that never started.
    pub fn expire(&mut self) {
        if self.thought.is_some_and(|thought| {
            thought.working() && !thought.request && thought.elapsed() > PICK_TIMEOUT
        }) {
            self.say(Message::Failed(Failure::TimedOut));
        }
    }

    /// Notes the line DJ speaks between songs. The one that answers a request
    /// is known before it is heard, and appears once.
    pub fn hear(&mut self, line: &str) {
        if line.is_empty()
            || self.thinking()
            || matches!(self.messages.last(), Some(Message::Said(said)) if said == line)
        {
            return;
        }
        self.say(Message::Said(line.into()));
    }

    /// Takes in the answer to `request`: whether to play it, or `None` for an
    /// answer nobody waits for. `choice` is the app's play choice now.
    pub fn answered(&mut self, request: u64, choice: u64) -> Option<bool> {
        let waiting = self.waiting.take_if(|w| w.request == request)?;
        Some(waiting.choice == choice)
    }

    /// Notes that a song of DJ's started, on whichever device plays it.
    pub fn started(&mut self) {
        if self
            .thought
            .is_some_and(|thought| thought.working() && !thought.request)
        {
            self.say(Message::Playing);
        }
    }

    /// Notes a song DJ started.
    pub fn note_played(&mut self, uri: &str, title: &str) {
        self.played.retain(|(played, _)| played != uri);
        self.played.push((uri.into(), title.into()));
        let extra = self.played.len().saturating_sub(MAX_PLAYED);
        self.played.drain(..extra);
    }

    /// The songs the answer to `request` should not open with: all DJ played,
    /// except one the request names, which is wanted again.
    pub fn played_before(&self, request: &str) -> Vec<String> {
        let request = words(request);
        self.played
            .iter()
            .filter(|(_, title)| {
                let title = words(title);
                title.trim().is_empty() || !request.contains(&title)
            })
            .map(|(uri, _)| uri.clone())
            .collect()
    }

    /// Forgets the conversation, but not the numbering, so that a late answer
    /// can't be taken for a new one, nor what DJ played.
    pub fn clear(&mut self) {
        *self = Self {
            last_request: self.last_request,
            played: std::mem::take(&mut self.played),
            ..Self::default()
        };
    }
}

/// Lowercase words between single spaces, so that titles match whole words.
fn words(text: &str) -> String {
    let mut words = String::from(" ");
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        words.extend(word.chars().flat_map(char::to_lowercase));
        words.push(' ');
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_dj_played_may_open_only_a_request_that_names_it() {
        let mut chat = Chat::default();
        for (uri, title) in [
            ("lu", "Лю"),
            ("hurt", "Hurt"),
            ("marks", "!!!"),
            ("lu", "Лю"),
        ] {
            chat.note_played(uri, title);
        }
        assert_eq!(chat.played_before("something new"), ["hurt", "marks", "lu"]);
        assert_eq!(chat.played_before("что я люблю").len(), 3, "whole words");
        assert_eq!(chat.played_before("включи «лю»"), ["hurt", "marks"]);
        chat.clear();
        assert_eq!(chat.played.len(), 3, "clearing the chat keeps them");
        for n in 0..MAX_PLAYED {
            chat.note_played(&n.to_string(), "");
        }
        assert_eq!(chat.played.len(), MAX_PLAYED);
        assert_eq!(chat.played[0].0, "0", "the oldest go first");
    }

    #[test]
    fn one_request_is_answered_at_a_time() {
        let mut chat = Chat::default();
        assert!(chat.ask("  ", 0).is_none());
        let (first, text) = chat.ask(" jazz ", 3).unwrap();
        assert_eq!(text, "jazz");
        assert!(chat.ask("rock", 3).is_none());
        assert_eq!(chat.answered(first, 3), Some(true));
        assert_eq!(chat.answered(first, 3), None);
        let (second, _) = chat.ask("rock", 3).unwrap();
        assert_eq!(
            chat.answered(second, 4),
            Some(false),
            "something else plays"
        );
    }

    #[test]
    fn a_thought_lasts_until_its_answer_and_folds() {
        let mut chat = Chat::default();
        let (request, _) = chat.ask("jazz", 0).unwrap();
        assert!(chat.thinking() && chat.reply().is_none());
        chat.hear("Still on the old set");
        assert!(chat.thinking(), "a line of the old set answers nothing");
        chat.answered(request, 0);
        chat.say(Message::Said("Here is jazz".into()));
        let thought = chat.thought.unwrap();
        assert!(!thought.working() && !thought.open && !thought.failed);
        chat.hear("Here is jazz");
        assert!(chat.thought.is_some(), "spoken, the answer isn't new");
        assert_eq!(chat.messages.len(), 2);
        chat.hear("Next up, something slower");
        assert!(chat.thought.is_none());
        assert_eq!(chat.prompt(), Some(&Message::Asked("jazz".into())));
        assert_eq!(
            chat.reply(),
            Some(&Message::Said("Next up, something slower".into()))
        );
    }

    #[test]
    fn a_set_dj_picks_is_ready_when_its_first_song_plays() {
        let mut chat = Chat::default();
        chat.started();
        assert!(chat.messages.is_empty());
        chat.pick();
        assert!(chat.thinking() && !chat.waiting());
        chat.expire();
        assert!(chat.thinking());
        chat.started();
        assert_eq!(chat.messages, [Message::Picked, Message::Playing]);
        assert!(!chat.thinking());
    }

    #[test]
    fn an_answer_from_before_clearing_is_ignored() {
        let mut chat = Chat::default();
        let (old, _) = chat.ask("jazz", 0).unwrap();
        chat.clear();
        assert!(chat.messages.is_empty());
        let (new, _) = chat.ask("rock", 0).unwrap();
        assert_ne!(old, new);
        assert_eq!(chat.answered(old, 0), None);
        assert!(chat.waiting());
    }
}
