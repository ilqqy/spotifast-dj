use std::collections::{HashMap, HashSet};

use anyhow::ensure;
use protobuf::CodedInputStream;

#[derive(Default)]
pub struct Pages {
    next: String,
    tokens: HashSet<String>,
    /// Every record in arrival order: URI, pin time, and whether it is a
    /// removal.
    items: Vec<(String, i32, bool)>,
    count: usize,
}

impl Pages {
    pub fn request(&self, username: &str) -> anyhow::Result<Vec<u8>> {
        ensure!(!username.is_empty(), "pin import needs a verified account");
        ensure!(self.count < 16, "too many pin pages");
        let mut bytes = Vec::new();
        let mut writer = protobuf::CodedOutputStream::vec(&mut bytes);
        writer.write_string(1, username)?;
        writer.write_string(2, "ylpin")?;
        writer.write_string(3, &self.next)?;
        writer.write_int32(4, 300)?;
        writer.flush()?;
        drop(writer);
        Ok(bytes)
    }

    pub fn absorb(&mut self, bytes: &[u8]) -> anyhow::Result<bool> {
        ensure!(self.count < 16, "too many pin pages");
        let mut input = CodedInputStream::from_bytes(bytes);
        let mut next = String::new();
        let mut sync = String::new();
        let mut items = Vec::new();
        while let Some(tag) = input.read_raw_tag_or_eof()? {
            match tag {
                10 => {
                    if let Some(item) = pin_item(&input.read_bytes()?)? {
                        items.push(item);
                    }
                }
                18 => next = input.read_string()?,
                26 => sync = input.read_string()?,
                _ => protobuf::rt::skip_field_for_tag(tag, &mut input)?,
            }
        }
        ensure!(
            !sync.is_empty(),
            "Spotify did not confirm the pin collection"
        );
        ensure!(self.items.len() + items.len() <= 4096, "too many pins");
        ensure!(
            next.is_empty() || self.tokens.insert(next.clone()),
            "repeated pin page"
        );
        self.items.extend(items);
        self.next = next;
        self.count += 1;
        Ok(self.next.is_empty())
    }

    /// The pins in the order they were made. The pages read like a log, so
    /// an item's last record is its state: a removal after a pin unpins it,
    /// and a pin after a removal pins it again.
    pub fn finish(self) -> Vec<String> {
        let mut latest: HashMap<String, (i32, usize, bool)> = HashMap::new();
        for (order, (uri, added, removed)) in self.items.into_iter().enumerate() {
            latest.insert(uri, (added, order, removed));
        }
        let mut pins: Vec<_> = latest
            .into_iter()
            .filter(|(_, (_, _, removed))| !removed)
            .map(|(uri, (added, order, _))| (added, order, uri))
            .collect();
        pins.sort();
        pins.into_iter().map(|(_, _, uri)| uri).collect()
    }
}

fn pin_item(bytes: &[u8]) -> anyhow::Result<Option<(String, i32, bool)>> {
    let mut input = CodedInputStream::from_bytes(bytes);
    let mut uri = String::new();
    let mut added = 0;
    let mut removed = false;
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        match tag {
            10 => uri = input.read_string()?,
            16 => added = input.read_int32()?,
            24 => removed = input.read_bool()?,
            _ => protobuf::rt::skip_field_for_tag(tag, &mut input)?,
        }
    }
    // Removals are kept, not skipped: a removal on a later page has to undo
    // a pin read from an earlier one.
    if uri == "spotify:collection"
        || (uri.starts_with("spotify:user:") && uri.ends_with(":collection"))
    {
        return Ok(Some((
            crate::settings::LIKED_SONGS_KEY.into(),
            added,
            removed,
        )));
    }
    let Some(uri) = crate::link::parse(&uri) else {
        return Ok(None);
    };
    Ok(matches!(
        crate::model::Page::from_uri(&uri),
        Some(
            crate::model::Page::Playlist(_)
                | crate::model::Page::Album(_)
                | crate::model::Page::Artist(_)
        )
    )
    .then_some((uri, added, removed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(uri: &str, added: i32, removed: bool) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = protobuf::CodedOutputStream::vec(&mut bytes);
        writer.write_string(1, uri).unwrap();
        writer.write_int32(2, added).unwrap();
        writer.write_bool(3, removed).unwrap();
        writer.write_string(4, "unused context").unwrap();
        writer.flush().unwrap();
        drop(writer);
        bytes
    }

    fn page(items: &[Vec<u8>], next: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = protobuf::CodedOutputStream::vec(&mut bytes);
        for item in items {
            writer.write_bytes(1, item).unwrap();
        }
        writer.write_string(2, next).unwrap();
        writer.write_string(3, "sync").unwrap();
        writer.write_bool(99, true).unwrap();
        writer.flush().unwrap();
        drop(writer);
        bytes
    }

    #[test]
    fn request_uses_the_existing_spotify_pin_collection() {
        assert_eq!(
            Pages::default().request("me").unwrap(),
            b"\x0a\x02me\x12\x05ylpin\x1a\x00\x20\xac\x02"
        );
        assert!(Pages::default().request("").is_err());
    }

    #[test]
    fn multiple_pages_import_music_pins_in_order_without_removed_or_duplicate_items() {
        let album = "spotify:album:0000000000000000000001";
        let playlist = "spotify:playlist:0000000000000000000002";
        let artist = "spotify:artist:0000000000000000000003";
        let mut pages = Pages::default();
        assert!(
            !pages
                .absorb(&page(
                    &[
                        item(album, 20, false),
                        item(playlist, 10, false),
                        item(artist, 15, true)
                    ],
                    "more"
                ))
                .unwrap()
        );
        assert!(
            pages
                .request("me")
                .unwrap()
                .windows(4)
                .any(|window| window == b"more")
        );
        assert!(
            pages
                .absorb(&page(
                    &[
                        item(album, 20, false),
                        item(artist, 30, false),
                        item("spotify:user:me:collection", 1, false),
                        item("spotify:track:0000000000000000000004", 40, false)
                    ],
                    ""
                ))
                .unwrap()
        );
        assert_eq!(
            pages.finish(),
            [crate::settings::LIKED_SONGS_KEY, playlist, album, artist]
        );
    }

    #[test]
    fn failed_or_unknown_responses_and_repeated_pages_do_not_become_successful_imports() {
        assert!(Pages::default().absorb(&[]).is_err());
        assert!(Pages::default().absorb(b"\x0a\xff").is_err());
        let mut pages = Pages::default();
        assert!(!pages.absorb(&page(&[], "same")).unwrap());
        assert!(pages.absorb(&page(&[], "same")).is_err());
        let mut pages = Pages::default();
        for i in 0..16 {
            assert!(!pages.absorb(&page(&[], &format!("page-{i}"))).unwrap());
        }
        assert!(pages.request("me").is_err());
    }

    #[test]
    fn a_removal_on_a_later_page_unpins_an_earlier_pin() {
        let album = "spotify:album:0000000000000000000001";
        let playlist = "spotify:playlist:0000000000000000000002";
        let mut pages = Pages::default();
        assert!(
            !pages
                .absorb(&page(
                    &[item(album, 10, false), item(playlist, 20, false)],
                    "more"
                ))
                .unwrap()
        );
        assert!(pages.absorb(&page(&[item(album, 30, true)], "")).unwrap());
        assert_eq!(pages.finish(), [playlist]);
    }

    #[test]
    fn a_confirmed_empty_collection_can_be_imported() {
        let mut pages = Pages::default();
        assert!(pages.absorb(&page(&[], "")).unwrap());
        assert!(pages.finish().is_empty());
    }
}
