//! Vorbis comments: the flat, case-insensitive key/value store FLAC and Ogg share.

pub struct Comment {
    pub key: String,
    pub value: String,
}

/// Parse a comment block starting at `offset`. Returns the vendor, the comments and the
/// offset just past them (the framing bit in Ogg Vorbis follows).
pub fn parse(body: &[u8], offset: usize) -> (String, Vec<Comment>, usize) {
    let mut at = offset;
    let number = |at: &mut usize| -> Option<Vec<u8>> {
        if *at + 4 > body.len() {
            return None;
        }
        let length =
            u32::from_le_bytes([body[*at], body[*at + 1], body[*at + 2], body[*at + 3]]) as usize;
        *at += 4;
        if *at + length > body.len() {
            return None;
        }
        let bytes = body[*at..*at + length].to_vec();
        *at += length;
        Some(bytes)
    };
    let vendor = number(&mut at)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let mut comments = Vec::new();
    if at + 4 <= body.len() {
        let count = u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        at += 4;
        for index in 0..count {
            let Some(bytes) = number(&mut at) else { break };
            let text = String::from_utf8_lossy(&bytes).into_owned();
            match text.split_once('=') {
                Some((key, value)) => comments.push(Comment {
                    key: key.to_string(),
                    value: value.to_string(),
                }),
                // The reference reader names a comment with no "=" this way and writes
                // it back with one.
                None => comments.push(Comment {
                    key: format!("unknown{index}"),
                    value: text,
                }),
            }
        }
    }
    (vendor, comments, at)
}

pub fn render(vendor: &str, comments: &[Comment]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor.as_bytes());
    out.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in comments {
        let text = format!("{}={}", comment.key, comment.value);
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }
    out
}

/// Set (or remove, for None/empty) a comment. A key already present is deleted and
/// re-added at the end; its on-disk spelling is the lower-case form the reference
/// tagger's key list reports, which is what a second edit of the same key writes.
pub fn set(comments: &mut Vec<Comment>, key: &str, value: Option<&str>) {
    let lower = key.to_lowercase();
    let existing = comments
        .iter()
        .find(|comment| comment.key.to_lowercase() == lower)
        .map(|comment| comment.key.to_lowercase());
    comments.retain(|comment| comment.key.to_lowercase() != lower);
    if let Some(value) = value.filter(|value| !value.is_empty()) {
        comments.push(Comment {
            key: existing.unwrap_or_else(|| key.to_string()),
            value: value.to_string(),
        });
    }
}

/// Nova's logical field as the Vorbis key every player reads.
pub fn field_key(field: &str) -> String {
    match field {
        "title" => "TITLE",
        "artist" => "ARTIST",
        "album" => "ALBUM",
        "album_artist" => "ALBUMARTIST",
        "track_number" => "TRACKNUMBER",
        "track_total" => "TRACKTOTAL",
        "disc_number" => "DISCNUMBER",
        "disc_total" => "DISCTOTAL",
        "date" | "year" => "DATE",
        "genre" => "GENRE",
        "composer" => "COMPOSER",
        "comment" => "COMMENT",
        "lyrics" => "LYRICS",
        "isrc" => "ISRC",
        "label" => "ORGANIZATION",
        "bpm" => "BPM",
        "language" => "LANGUAGE",
        "explicit" => "RATING",
        "compilation" => "COMPILATION",
        other => return other.to_uppercase(),
    }
    .to_string()
}
