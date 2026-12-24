//! Requests typed to Spotify's DJ ("play something calm for coding").
//!
//! DJ is a playlist that acts on signals. Reading it offers `list-next-page`;
//! its items then offer `prompt`, which takes the request. The page after that
//! holds the songs DJ picked, with what it says about them. Observed from the
//! official clients; none of it is documented.

use std::collections::{HashMap, HashSet};

use data_encoding::BASE64;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::{HeaderMap, Method};
use protobuf::{CodedInputStream, CodedOutputStream, Message, rt::WireType};

use super::{RequestOptions, SpClient};
use crate::{
    Error,
    protocol::{
        context::Context,
        context_page::ContextPage,
        context_track::ContextTrack,
        playlist4_external::{ListSignals, SelectedListContent},
        signal_model::Signal,
    },
};

/// The playlist every DJ session plays from.
pub const DJ_URI: &str = "spotify:playlist:37i9dQZF1EYkqdzj48dyYq";
const DJ_LIST: &str = "/playlist/v2/playlist/37i9dQZF1EYkqdzj48dyYq";
const SUGGESTIONS: &str = "/dj-interaction-manager/spotify.dj.interactionmanager.v0.DJInteractionManagerService/GetSuggestedPrompts";
/// Names, in the shell DJ's playlist resolves to, the session with its tracks.
const SESSION_URL: &str = "lexicon_context_url";
/// Marks the pages of a request, which only this session can continue.
pub(super) const PAGE_PREFIX: &str = "hm://dj-request/";
const NEXT_PAGE: &str = "list-next-page";
const PROMPT: &str = "prompt";
/// `PROMPT_INPUT_TYPE_TEXT`: typed rather than spoken.
const TYPED: i32 = 2;
/// The longest request, in characters.
pub const MAX_PROMPT_CHARS: usize = 500;

/// The set DJ put together for a request.
#[derive(Debug, Clone)]
pub struct DjSet {
    /// Ready to load. Its first page answers the request; the pages after it
    /// drift back to what DJ plays unasked.
    pub context: Context,
    /// What DJ says before the first song, when it says anything.
    pub line: Option<String>,
}

/// Where the last request stands, to continue it page by page.
pub(super) struct DjRequest {
    id: u64,
    page: usize,
    list: SelectedListContent,
    seen: HashSet<String>,
}

impl DjRequest {
    fn page_url(&self) -> String {
        format!("{PAGE_PREFIX}{}/{}", self.id, self.page)
    }
}

impl SpClient {
    /// Asks DJ for music in the listener's own words. Spotify answers a request
    /// made again with nearly the same songs in the same order, so those in
    /// `played` (URIs) come after the ones DJ has yet to play.
    pub async fn dj_request(&self, prompt: &str, played: &[String]) -> Result<DjSet, Error> {
        let prompt = prompt.trim();
        if prompt.is_empty() || prompt.chars().count() > MAX_PROMPT_CHARS {
            return Err(Error::invalid_argument(
                "a DJ request has 1 to 500 characters",
            ));
        }

        let mut list = self.dj_list(&Method::GET, DJ_LIST, None).await?;
        if item_signal(&list, PROMPT).is_none() {
            let next = list_signal(&list, NEXT_PAGE)
                .ok_or_else(|| Error::unavailable("Spotify DJ is not available here"))?;
            list = self.dj_signal(&list, next).await?;
        }
        let mut ask = item_signal(&list, PROMPT)
            .ok_or_else(|| Error::unavailable("DJ takes no requests on this account"))?;
        ask.client_payload = prompt_payload(prompt)?;
        // Whatever the list held before the request is not an answer to it.
        let seen = list_items(&list).map(|(uid, _)| uid).collect();
        let list = self.dj_signal(&list, ask).await?;

        let mut request = DjRequest {
            id: rand::random(),
            page: 0,
            list,
            seen,
        };
        let mut page = self.dj_next_page(&mut request).await?;
        play_last(&mut page.tracks, played);
        let line = page.tracks.first().and_then(spoken_line);
        self.lock(|inner| inner.dj_request = Some(request));

        Ok(DjSet {
            context: Context {
                uri: Some(DJ_URI.into()),
                url: Some(format!("context://{DJ_URI}")),
                metadata: HashMap::from([
                    ("lexicon_set_type".into(), "your_dj".into()),
                    // Playing DJ again from the top leaves the request for a new set.
                    (
                        "lexicon_context_url".into(),
                        format!(
                            "hm://lexicon-session-provider/context-resolve/v2/session?contextUri={DJ_URI}"
                        ),
                    ),
                ]),
                pages: vec![page],
                ..Default::default()
            },
            line,
        })
    }

    /// A new set of DJ's own choosing, for a player that can't resolve DJ's
    /// playlist by itself.
    pub async fn dj_pick(&self) -> Result<DjSet, Error> {
        let shell = self.get_context(DJ_URI).await?;
        let session = shell
            .metadata
            .get(SESSION_URL)
            .ok_or_else(|| Error::unavailable("Spotify DJ is not available here"))?;
        let mut context = self.get_context_url(session).await?;
        // The session holds every set since it began; the page after it is new.
        let next = context
            .pages
            .last()
            .and_then(|page| page.next_page_url.clone());
        if let Some(next) = next {
            match self.get_context_page(&next).await {
                Ok(page) => context.pages = vec![page],
                Err(e) => warn!("no new DJ set, taking up its session: {e}"),
            }
        }
        let tracks = || context.pages.iter().flat_map(|page| &page.tracks);
        if tracks().next().is_none() {
            return Err(Error::not_found("DJ picked nothing"));
        }
        let line = tracks().next().and_then(spoken_line);
        context.uri = Some(DJ_URI.into());
        context.url = Some(format!("context://{DJ_URI}"));
        Ok(DjSet { context, line })
    }

    /// Continues the request `url` belongs to. A page that fails ends it: the
    /// signal may have been applied, so it is never sent twice.
    pub(super) async fn next_dj_request_page(&self, url: &str) -> Result<ContextPage, Error> {
        let mut request = self
            .lock(|inner| {
                inner
                    .dj_request
                    .take_if(|request| request.page_url() == url)
            })
            .ok_or_else(|| Error::not_found("that DJ request is over"))?;
        let page = self.dj_next_page(&mut request).await?;
        self.lock(|inner| {
            // A newer request may have started meanwhile.
            inner.dj_request.get_or_insert(request);
        });
        Ok(page)
    }

    /// Requests Spotify suggests making of DJ, in its own words.
    pub async fn dj_suggestions(&self, current_track: Option<&str>) -> Result<Vec<String>, Error> {
        let mut body = Vec::new();
        {
            let mut out = CodedOutputStream::vec(&mut body);
            // The service refuses an empty message, so its unused flag is set.
            out.write_bool(1, true)?;
            if let Some(uri) = current_track {
                out.write_string(3, uri)?;
            }
            out.flush()?;
        }
        let headers = HeaderMap::from_iter([(CONTENT_TYPE, PROTOBUF)]);
        let answer = self
            .request_with_options(
                &Method::POST,
                SUGGESTIONS,
                Some(headers),
                Some(&body),
                &ONCE,
            )
            .await?;
        Ok(fields(&answer)?
            .into_iter()
            .filter(|(number, _)| *number == 1)
            .filter_map(|(_, text)| String::from_utf8(text).ok())
            .filter(|text| !text.trim().is_empty())
            .collect())
    }

    async fn dj_next_page(&self, request: &mut DjRequest) -> Result<ContextPage, Error> {
        if let Some(next) = list_signal(&request.list, NEXT_PAGE) {
            request.list = self.dj_signal(&request.list, next).await?;
        }
        let tracks = new_tracks(&request.list, &mut request.seen);
        if tracks.is_empty() {
            return Err(Error::not_found("DJ found nothing for that"));
        }
        request.page += 1;
        Ok(ContextPage {
            tracks,
            next_page_url: list_signal(&request.list, NEXT_PAGE).map(|_| request.page_url()),
            ..Default::default()
        })
    }

    async fn dj_signal(
        &self,
        list: &SelectedListContent,
        signal: Signal,
    ) -> Result<SelectedListContent, Error> {
        let body = ListSignals {
            base_revision: list.revision.clone(),
            emitted_signals: vec![signal],
            ..Default::default()
        }
        .write_to_bytes()?;
        self.dj_list(&Method::POST, &format!("{DJ_LIST}/signals"), Some(&body))
            .await
    }

    async fn dj_list(
        &self,
        method: &Method,
        endpoint: &str,
        body: Option<&[u8]>,
    ) -> Result<SelectedListContent, Error> {
        let mut headers = HeaderMap::from_iter([
            (
                HeaderName::from_static("spotify-list-player-enabled"),
                HeaderValue::from_static("true"),
            ),
            (
                HeaderName::from_static("x-accept-list-items"),
                HeaderValue::from_static("audio-track, audio-episode, video-episode, audiobook"),
            ),
        ]);
        if body.is_some() {
            headers.insert(CONTENT_TYPE, PROTOBUF);
        }
        let answer = self
            .request_with_options(method, endpoint, Some(headers), body, &ONCE)
            .await?;
        Ok(SelectedListContent::parse_from_bytes(&answer)?)
    }
}

#[allow(clippy::declare_interior_mutable_const)]
const PROTOBUF: HeaderValue = HeaderValue::from_static("application/x-protobuf");

/// A signal changes the session, so it is sent once whatever becomes of it.
const ONCE: RequestOptions = RequestOptions {
    metrics: true,
    salt: false,
    base_url: None,
    once: true,
};

fn list_signal(list: &SelectedListContent, name: &str) -> Option<Signal> {
    let signals = &list.contents.as_ref()?.available_signals;
    signals.iter().find(|s| s.identifier == name).cloned()
}

fn item_signal(list: &SelectedListContent, name: &str) -> Option<Signal> {
    let items = &list.contents.as_ref()?.items;
    items
        .iter()
        .filter_map(|item| item.attributes.as_ref())
        .flat_map(|attributes| &attributes.available_signals)
        .find(|signal| signal.identifier == name)
        .cloned()
}

/// `PromptSignalPayload`, which travels as base64 text.
fn prompt_payload(prompt: &str) -> Result<Vec<u8>, Error> {
    let mut payload = Vec::new();
    {
        let mut out = CodedOutputStream::vec(&mut payload);
        out.write_string(1, prompt)?;
        out.write_enum(2, TYPED)?;
        out.flush()?;
    }
    Ok(BASE64.encode(&payload).into_bytes())
}

/// The songs of a list with an id that tells repeats of one song apart.
fn list_items(list: &SelectedListContent) -> impl Iterator<Item = (String, ContextTrack)> + '_ {
    let contents = list.contents.as_ref();
    let start = contents.map_or(0, |contents| i64::from(contents.pos()));
    contents
        .into_iter()
        .flat_map(|contents| &contents.items)
        .zip(start..)
        .filter(|(item, _)| item.uri().starts_with("spotify:track:"))
        .map(|(item, position)| {
            let attributes = item.attributes.as_ref();
            let uid = attributes
                .and_then(|attributes| attributes.item_id.as_ref())
                .filter(|id| !id.is_empty())
                .map(|id| BASE64.encode(id))
                .unwrap_or_else(|| format!("{position}:{}", item.uri()));
            let mut metadata: HashMap<String, String> = attributes
                .into_iter()
                .flat_map(|attributes| &attributes.format_attributes)
                .map(|attribute| (attribute.key().to_owned(), attribute.value().to_owned()))
                .collect();
            // Speech is a nicety: one that can't be read costs only the line.
            if let Some(speech) = metadata.remove("auxiliary_media") {
                metadata.extend(narration(&speech).unwrap_or_default());
            }
            let track = ContextTrack {
                uri: Some(item.uri().to_owned()),
                uid: Some(uid.clone()),
                metadata,
                ..Default::default()
            };
            (uid, track)
        })
}

fn new_tracks(list: &SelectedListContent, seen: &mut HashSet<String>) -> Vec<ContextTrack> {
    list_items(list)
        .filter(|(uid, _)| seen.insert(uid.clone()))
        .map(|(_, track)| track)
        .collect()
}

/// Moves the songs in `played` behind the others. What DJ says introduces the
/// set in its old order, so a song that moves loses its line.
fn play_last(tracks: &mut Vec<ContextTrack>, played: &[String]) {
    let (mut again, fresh): (Vec<_>, Vec<_>) = std::mem::take(tracks)
        .into_iter()
        .partition(|track| played.iter().any(|uri| uri == track.uri()));
    if !fresh.is_empty() {
        for track in &mut again {
            track
                .metadata
                .retain(|key, _| !key.starts_with("narration."));
        }
    }
    *tracks = fresh;
    tracks.append(&mut again);
}

/// The line DJ speaks before a song, as the `narration.intro.*` entries a DJ
/// context carries. The list has it as a base64 message instead:
/// entry (1) > media (1) > audio (2) > speech (1).
fn narration(encoded: &str) -> Option<HashMap<String, String>> {
    let mut message = BASE64.decode(encoded.as_bytes()).ok()?;
    for number in [1, 1, 2, 1] {
        message = fields(&message)
            .ok()?
            .into_iter()
            .find_map(|(n, value)| (n == number).then_some(value))?;
    }
    let speech: HashMap<_, _> = fields(&message)
        .ok()?
        .into_iter()
        .filter_map(|(number, value)| {
            let name = match number {
                2 => "ssml",
                3 => "voice",
                4 => "tts_provider",
                _ => return None,
            };
            Some((
                format!("narration.intro.{name}"),
                String::from_utf8(value).ok()?,
            ))
        })
        .collect();
    speech
        .contains_key("narration.intro.ssml")
        .then_some(speech)
}

/// The length-delimited fields of a message whose schema is not known.
fn fields(message: &[u8]) -> Result<Vec<(u32, Vec<u8>)>, Error> {
    let mut input = CodedInputStream::from_bytes(message);
    let mut found = Vec::new();
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        match WireType::new(tag & 7) {
            Some(WireType::LengthDelimited) => found.push((tag >> 3, input.read_bytes()?)),
            Some(other) => input.skip_field(other)?,
            None => return Err(Error::invalid_argument("malformed DJ message")),
        }
    }
    Ok(found)
}

/// What DJ says before a track.
fn spoken_line(track: &ContextTrack) -> Option<String> {
    spoken_text(track.metadata.get("narration.intro.ssml")?)
}

/// A line's script without its markup.
pub fn spoken_text(ssml: &str) -> Option<String> {
    let mut text = String::with_capacity(ssml.len());
    let mut tag = false;
    for c in ssml.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => tag = false,
            _ if !tag => text.push(c),
            _ => {}
        }
    }
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::playlist4_external::{
        FormatListAttribute, Item, ItemAttributes, ListItems,
    };

    fn message(parts: &[(u32, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut out = CodedOutputStream::vec(&mut bytes);
            for (number, value) in parts {
                out.write_bytes(*number, value).unwrap();
            }
            out.flush().unwrap();
        }
        bytes
    }

    fn item(id: u8, speech: Option<String>) -> Item {
        Item {
            uri: Some("spotify:track:0123456789abcdefghijkl".into()),
            attributes: Some(ItemAttributes {
                item_id: Some(vec![id]),
                format_attributes: speech
                    .into_iter()
                    .map(|value| FormatListAttribute {
                        key: Some("auxiliary_media".into()),
                        value: Some(value),
                        ..Default::default()
                    })
                    .collect(),
                available_signals: vec![Signal {
                    identifier: PROMPT.into(),
                    data: vec![id],
                    ..Default::default()
                }],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    fn list(items: Vec<Item>) -> SelectedListContent {
        SelectedListContent {
            contents: Some(ListItems {
                pos: Some(0),
                truncated: Some(false),
                items,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_request_is_encoded_as_the_official_client_does() {
        let payload = prompt_payload("jazz").unwrap();
        assert_eq!(BASE64.decode(&payload).unwrap(), b"\x0a\x04jazz\x10\x02");
        let russian = BASE64.decode(&prompt_payload("джаз").unwrap()).unwrap();
        assert_eq!(russian[1], 8, "lengths count bytes, not characters");
    }

    #[test]
    fn the_prompt_signal_keeps_what_the_server_put_in_it() {
        let signal = item_signal(&list(vec![item(7, None)]), PROMPT).unwrap();
        assert_eq!(signal.data, [7]);
        assert!(list_signal(&list(vec![item(7, None)]), NEXT_PAGE).is_none());
    }

    #[test]
    fn songs_from_before_the_request_are_left_out() {
        let mut seen: HashSet<_> = list_items(&list(vec![item(1, None)]))
            .map(|i| i.0)
            .collect();
        let answer = list(vec![item(1, None), item(2, None)]);
        assert_eq!(new_tracks(&answer, &mut seen).len(), 1);
        assert!(new_tracks(&answer, &mut seen).is_empty());
    }

    #[test]
    fn songs_dj_played_come_last_and_none_is_dropped() {
        let song = |id: &str| ContextTrack {
            uri: Some(format!("spotify:track:{id}")),
            metadata: HashMap::from([("narration.intro.ssml".into(), id.into())]),
            ..Default::default()
        };
        let uris = |tracks: &[ContextTrack]| {
            let uris = tracks.iter().map(|track| track.uri().to_owned());
            uris.collect::<Vec<_>>()
        };
        let mut tracks = vec![song("a"), song("b"), song("c")];
        play_last(&mut tracks, &["spotify:track:a".into()]);
        assert_eq!(
            uris(&tracks),
            ["spotify:track:b", "spotify:track:c", "spotify:track:a"]
        );
        assert!(!tracks[0].metadata.is_empty());
        assert!(tracks[2].metadata.is_empty(), "it no longer opens the set");

        let all = uris(&tracks);
        play_last(&mut tracks, &all);
        assert_eq!(uris(&tracks), all, "nothing new leaves the order alone");
        assert!(!tracks[0].metadata.is_empty());
    }

    #[test]
    fn dj_speech_becomes_narration_and_readable_text() {
        let ssml = r#"<speak xml:lang="en-US">Rock &amp; roll by <entity type="artist">Queen</entity></speak>"#;
        let speech = message(&[
            (2, ssml.as_bytes()),
            (3, b"VOICE81"),
            (4, b"SONANTIC_LARGE"),
        ]);
        let audio = message(&[(1, &speech)]);
        let media = message(&[(2, &audio)]);
        let entry = message(&[(1, &media)]);
        let encoded = BASE64.encode(&message(&[(1, &entry)]));

        let answer = list(vec![item(1, Some(encoded)), item(2, Some("broken".into()))]);
        let tracks = new_tracks(&answer, &mut HashSet::new());
        assert_eq!(tracks[0].metadata["narration.intro.voice"], "VOICE81");
        assert_eq!(spoken_line(&tracks[0]).unwrap(), "Rock & roll by Queen");
        assert_eq!(tracks.len(), 2, "unreadable speech keeps its song");
        assert!(spoken_line(&tracks[1]).is_none());
    }
}
