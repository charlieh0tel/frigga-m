use std::borrow::Cow;
use std::mem;
use std::ops::RangeInclusive;

use clap::ValueEnum;
use encoding_rs::GBK;
use thiserror::Error;

/// GB2312 double-byte codes: lead byte range.
const GB2312_LEAD: RangeInclusive<u8> = 0xA1..=0xF7;
/// GB2312 double-byte codes: trail byte range.
const GB2312_TRAIL: RangeInclusive<u8> = 0xA1..=0xFE;
/// Text the vendor app removes from shipment fields before sending.
const FORBIDDEN_SUBSTRINGS: [&str; 2] = ["AT+GET", "AT+SET"];
/// ASCII parentheses and the full-width forms the vendor app sends instead.
const PARENTHESES: [(char, char); 2] = [('(', '\u{ff08}'), (')', '\u{ff09}')];
/// Shortest value the vendor app ever sends for a text field.
const MIN_TEXT_CHARS: usize = 2;

/// Character set of a command and its reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Encoding {
    Ascii,
    Gb2312,
}

/// A character the chosen encoding cannot represent.
#[derive(Debug, Error)]
#[error("character {character:?} cannot be sent to the logger (not in {encoding:?})")]
pub(crate) struct Unencodable {
    pub(crate) character: char,
    encoding: Encoding,
}

impl Encoding {
    pub(crate) fn encode(self, text: &str) -> Result<Vec<u8>, Unencodable> {
        let mut bytes = Vec::with_capacity(text.len());
        for character in text.chars() {
            let unencodable = Unencodable {
                character,
                encoding: self,
            };
            if character.is_ascii() {
                bytes.push(character as u8);
                continue;
            }
            if self == Self::Ascii {
                return Err(unencodable);
            }
            let mut buffer = [0; 4];
            let (encoded, _, had_errors) = GBK.encode(character.encode_utf8(&mut buffer));
            match *encoded {
                [lead, trail]
                    if !had_errors
                        && GB2312_LEAD.contains(&lead)
                        && GB2312_TRAIL.contains(&trail) =>
                {
                    bytes.extend_from_slice(&[lead, trail]);
                }
                _ => return Err(unencodable),
            }
        }
        Ok(bytes)
    }

    /// Lossy: bytes that do not decode become U+FFFD.
    pub(crate) fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Ascii => String::from_utf8_lossy(bytes).into_owned(),
            Self::Gb2312 => GBK.decode_without_bom_handling(bytes).0.into_owned(),
        }
    }
}

/// Bytes `text` takes in GB2312.
pub(crate) fn gb2312_len(text: &str) -> Result<usize, Unencodable> {
    Encoding::Gb2312.encode(text).map(|bytes| bytes.len())
}

/// Applies the vendor app's cleanup to shipment text: no newlines,
/// full-width parentheses, no command prefixes.
pub(crate) fn clean_shipment_text(text: &str) -> String {
    let text = PARENTHESES
        .iter()
        .fold(text.replace('\n', ""), |text, (ascii, wide)| {
            text.replace(*ascii, &wide.to_string())
        });
    FORBIDDEN_SUBSTRINGS
        .iter()
        .fold(text, |text, forbidden| text.replace(forbidden, ""))
}

/// Space-pads to the shortest value the vendor app sends.
pub(crate) fn pad_text(text: &str) -> Cow<'_, str> {
    if text.chars().count() >= MIN_TEXT_CHARS {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("{text:<MIN_TEXT_CHARS$}"))
    }
}

/// Splits `text` into chunks of at most `limit` GB2312 bytes, never
/// splitting a character.
pub(crate) fn split_gb2312(text: &str, limit: usize) -> Result<Vec<String>, Unencodable> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0;
    for character in text.chars() {
        let len = gb2312_len(character.encode_utf8(&mut [0; 4]))?;
        if current_len + len > limit {
            chunks.push(mem::take(&mut current));
            current_len = 0;
        }
        current.push(character);
        current_len += len;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::Encoding;
    use super::clean_shipment_text;
    use super::pad_text;
    use super::split_gb2312;

    #[test]
    fn gb2312_round_trip() {
        let text = "Box 1 \u{51b7}\u{94fe}";
        let bytes = Encoding::Gb2312.encode(text).unwrap();
        assert_eq!(bytes.len(), 10);
        assert_eq!(Encoding::Gb2312.decode(&bytes), text);
    }

    #[test]
    fn rejects_outside_gb2312() {
        // Euro sign (GBK single byte 0x80), an emoji, a GBK-only ideograph.
        assert!(Encoding::Gb2312.encode("\u{20ac}").is_err());
        assert!(Encoding::Gb2312.encode("\u{1f600}").is_err());
        assert!(Encoding::Gb2312.encode("\u{4e02}").is_err());
        assert!(Encoding::Ascii.encode("\u{51b7}").is_err());
    }

    #[test]
    fn cleanup() {
        assert_eq!(clean_shipment_text("a(b)\nAT+GETc"), "a\u{ff08}b\u{ff09}c");
        assert_eq!(pad_text(""), "  ");
        assert_eq!(pad_text("x"), "x ");
        assert_eq!(pad_text("xyz"), "xyz");
    }

    #[test]
    fn splitting() {
        let text = "a".repeat(38) + "\u{51b7}" + "b";
        let chunks = split_gb2312(&text, 39).unwrap();
        assert_eq!(chunks, vec!["a".repeat(38), "\u{51b7}b".to_owned()]);
    }
}
