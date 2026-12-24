//! Where the beats of a song are, as Spotify's own mixing knows them.
//!
//! The kind of metadata and its fields follow Rustify
//! (github.com/Davidonchik/rustify, MIT); neither is documented.

use protobuf::{CodedInputStream, EnumOrUnknown, rt::WireType};

use super::{SpClient, SpClientError};
use crate::{
    Error, SpotifyUri,
    protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery},
};

/// The `ExtensionKind` of beats, which the schema at hand does not name.
const BEATS: i32 = 217;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Beat {
    pub at_ms: f64,
    /// A bar begins with it.
    pub bar: bool,
}

impl SpClient {
    /// The beats of a track in order, or none when Spotify has not analysed it.
    pub async fn get_beats(&self, track: &SpotifyUri) -> Result<Vec<Beat>, Error> {
        let request = BatchedEntityRequest {
            entity_request: vec![EntityRequest {
                entity_uri: track.to_uri(),
                query: vec![ExtensionQuery {
                    extension_kind: EnumOrUnknown::from_i32(BEATS),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut response = self.get_extended_metadata(request).await?;
        let data = response
            .extended_metadata
            .pop()
            .and_then(|mut array| array.extension_data.pop())
            .ok_or(SpClientError::ExpectedEntry("extension_data"))?;
        match data.extension_data.into_option() {
            Some(any) => parse_beats(&any.value),
            None => Ok(Vec::new()),
        }
    }
}

fn parse_beats(message: &[u8]) -> Result<Vec<Beat>, Error> {
    let mut input = CodedInputStream::from_bytes(message);
    let mut per_bar = 4;
    let mut beats = Vec::new();
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        match (tag >> 3, WireType::new(tag & 7)) {
            (1, Some(WireType::Varint)) => per_bar = input.read_uint64()? as usize,
            (2, Some(WireType::LengthDelimited)) => beats.push(parse_beat(&input.read_bytes()?)?),
            (_, Some(other)) => input.skip_field(other)?,
            (_, None) => return Err(Error::invalid_argument("malformed beats")),
        }
    }
    beats.retain(|beat: &Beat| beat.at_ms.is_finite() && beat.at_ms >= 0.0);
    beats.sort_by(|a, b| a.at_ms.total_cmp(&b.at_ms));
    if !beats.iter().any(|beat| beat.bar) {
        for beat in beats.iter_mut().step_by(per_bar.clamp(2, 12)) {
            beat.bar = true;
        }
    }
    Ok(beats)
}

fn parse_beat(message: &[u8]) -> Result<Beat, Error> {
    let mut input = CodedInputStream::from_bytes(message);
    // Zeros are left out, so a song that begins on a beat has no time there.
    let mut beat = Beat {
        at_ms: 0.0,
        bar: false,
    };
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        match (tag >> 3, WireType::new(tag & 7)) {
            (1, Some(WireType::Fixed32)) => beat.at_ms = f64::from(input.read_float()?) * 1000.0,
            (3, Some(WireType::Varint)) => beat.bar = input.read_uint64()? == 1,
            (_, Some(other)) => input.skip_field(other)?,
            (_, None) => return Err(Error::invalid_argument("malformed beat")),
        }
    }
    Ok(beat)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(beats: &[(f32, u8)]) -> Vec<u8> {
        let mut raw = vec![1 << 3, 3];
        for (at, place) in beats {
            let mut beat = Vec::new();
            if *at > 0.0 {
                beat.push(1 << 3 | 5);
                beat.extend(at.to_le_bytes());
            }
            // An unknown field in between is skipped.
            beat.extend([2 << 3, 9, 3 << 3, *place]);
            raw.extend([2 << 3 | 2, beat.len() as u8]);
            raw.extend(beat);
        }
        raw
    }

    #[test]
    fn beats_are_read_with_their_bars() {
        let beats = parse_beats(&message(&[(0.5, 2), (0.0, 1), (1.0, 3), (1.5, 1)])).unwrap();
        let read: Vec<_> = beats.iter().map(|beat| (beat.at_ms, beat.bar)).collect();
        assert_eq!(
            read,
            [(0.0, true), (500.0, false), (1000.0, false), (1500.0, true)]
        );
    }

    #[test]
    fn bars_are_counted_where_none_is_marked() {
        let beats = parse_beats(&message(&[(0.0, 0), (0.5, 0), (1.0, 0), (1.5, 0)])).unwrap();
        let bars: Vec<_> = beats.iter().map(|beat| beat.bar).collect();
        assert_eq!(bars, [true, false, false, true], "three to the bar");
        assert!(parse_beats(&[]).unwrap().is_empty());
        assert!(parse_beats(&[2 << 3 | 2, 40, 1]).is_err());
    }
}
