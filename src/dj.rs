//! The conversation with Spotify's DJ: what was asked of it and what it said.

use librespot_core::error::ErrorKind;

/// The longest request Spotify's own clients send, in characters.
pub const MAX_PROMPT_CHARS: usize = librespot_core::spclient::dj::MAX_PROMPT_CHARS;
/// Songs remembered as played by DJ.
const MAX_PLAYED: usize = 300;
/// Messages kept; older ones scroll away for good.
const MAX_MESSAGES: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Asked(String),
    Said(String),
    /// The set plays, but DJ introduced it without a word.
    Playing,
    /// Something else was picked while DJ was thinking.
    Superseded,
    Failed(Failure),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Playback on this computer isn't connected.
    NotConnected,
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

#[derive(Clone, Copy, Debug)]
struct Waiting {
    request: u64,
    /// The app's play choice when the request was made.
    choice: u64,
}

#[derive(Default)]
pub struct Chat {
    pub draft: String,
    pub messages: Vec<Message>,
    pub suggestions: Vec<String>,
    /// Suggestions were asked for since the panel last opened.
    pub suggestions_asked: bool,
    waiting: Option<Waiting>,
    last_request: u64,
    /// URI and title of what DJ played since the app started, oldest first.
    played: Vec<(String, String)>,
}

impl Chat {
    pub fn waiting(&self) -> bool {
        self.waiting.is_some()
    }

    pub fn say(&mut self, message: Message) {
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
        Some((self.last_request, text))
    }

    /// Takes in the answer to `request`: whether to play it, or `None` for an
    /// answer nobody waits for. `choice` is the app's play choice now.
    pub fn answered(&mut self, request: u64, choice: u64) -> Option<bool> {
        let waiting = self.waiting.take_if(|w| w.request == request)?;
        Some(waiting.choice == choice)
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
