//! ID3v2.3 / v2.4 tags in MP3 files.
//!
//! The existing tag is parsed frame by frame, the diff is applied to that frame list
//! (a frame is deleted and re-added, so it moves to the end exactly as the reference
//! writer's dictionary does), and the list is written back in the order the reference
//! tagger uses: `TIT2`, `TPE1`, `TRCK`, `TALB`, `TPOS`, `TDRC`, `TCON`, everything else
//! by body length, pictures last by their original position.

use super::{padding_for, rewrite_prefix, Request};
use super::genres::GENRES;

const DEFAULT_PADDING: usize = 4096;
const ARTWORK_PADDING: usize = 16384;

const ENC_LATIN1: u8 = 0;
const ENC_UTF16: u8 = 1;
const ENC_UTF16BE: u8 = 2;
const ENC_UTF8: u8 = 3;

struct Frame {
    id: String,
    body: Vec<u8>,
}

pub(crate) struct Tag {
    version: u8,
    frames: Vec<Frame>,
    /// Bytes after the last frame that were not padding and could not be parsed; written
    /// back unchanged when the major version did not change.
    unknown_tail: Vec<u8>,
    /// The size of the existing ID3v2 block (header included), 0 when there is none.
    old_size: u64,
}

// ---------------------------------------------------------------- text codecs

fn syncsafe(bytes: &[u8]) -> usize {
    ((bytes[0] as usize & 0x7f) << 21)
        | ((bytes[1] as usize & 0x7f) << 14)
        | ((bytes[2] as usize & 0x7f) << 7)
        | (bytes[3] as usize & 0x7f)
}

fn syncsafe_bytes(value: usize) -> [u8; 4] {
    [
        ((value >> 21) & 0x7f) as u8,
        ((value >> 14) & 0x7f) as u8,
        ((value >> 7) & 0x7f) as u8,
        (value & 0x7f) as u8,
    ]
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn to_latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u32 as u8).collect()
}

fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Encode one text value in the frame's encoding, without its terminator.
fn encode_text(text: &str, encoding: u8) -> Vec<u8> {
    match encoding {
        ENC_LATIN1 => to_latin1(text),
        ENC_UTF8 => text.as_bytes().to_vec(),
        ENC_UTF16 => {
            let mut out = vec![0xFF, 0xFE];
            for unit in utf16_units(text) {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out
        }
        _ => {
            let mut out = Vec::new();
            for unit in utf16_units(text) {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            out
        }
    }
}

fn terminator(encoding: u8) -> &'static [u8] {
    if encoding == ENC_UTF16 || encoding == ENC_UTF16BE {
        &[0, 0]
    } else {
        &[0]
    }
}

/// One text frame's body: the encoding byte, then every value with its terminator.
fn text_body(values: &[String], encoding: u8) -> Vec<u8> {
    let mut out = vec![encoding];
    for value in values {
        out.extend_from_slice(&encode_text(value, encoding));
        out.extend_from_slice(terminator(encoding));
    }
    out
}

fn decode_units(bytes: &[u8], big_endian: bool, has_bom: bool) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(if big_endian {
            u16::from_be_bytes([pair[0], pair[1]])
        } else {
            u16::from_le_bytes([pair[0], pair[1]])
        });
    }
    if has_bom && !units.is_empty() {
        units.remove(0);
    }
    String::from_utf16_lossy(&units).trim_end_matches('\0').to_string()
}

/// Find the next terminator for an encoding, as an offset into `bytes`.
fn find_terminator(bytes: &[u8], encoding: u8) -> Option<usize> {
    if encoding == ENC_UTF16 || encoding == ENC_UTF16BE {
        let mut at = 0;
        while at + 1 < bytes.len() {
            if bytes[at] == 0 && bytes[at + 1] == 0 {
                return Some(at);
            }
            at += 2;
        }
        None
    } else {
        bytes.iter().position(|&b| b == 0)
    }
}

fn decode_one(bytes: &[u8], encoding: u8) -> String {
    match encoding {
        ENC_LATIN1 => latin1(bytes).trim_end_matches('\0').to_string(),
        ENC_UTF8 => String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .to_string(),
        ENC_UTF16 => {
            let (big_endian, rest) = if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
                (false, &bytes[2..])
            } else if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
                (true, &bytes[2..])
            } else {
                (false, bytes)
            };
            decode_units(rest, big_endian, false)
        }
        ENC_UTF16BE => decode_units(bytes, true, false),
        _ => String::new(),
    }
}

/// The values of a text frame's body and its encoding byte, read the way the reference
/// tagger reads them (a v2.3 frame stops at trailing zeros; a v2.4 one does not).
fn parse_text(body: &[u8], v23: bool) -> (u8, Vec<String>) {
    let Some((&encoding, mut rest)) = body.split_first() else {
        return (ENC_LATIN1, Vec::new());
    };
    let mut values = Vec::new();
    loop {
        if rest.is_empty() {
            break;
        }
        if v23 && rest.iter().all(|&b| b == 0) {
            break;
        }
        match find_terminator(rest, encoding) {
            Some(at) => {
                values.push(decode_one(&rest[..at], encoding));
                rest = &rest[at + terminator(encoding).len()..];
            }
            None => {
                values.push(decode_one(rest, encoding));
                rest = &[];
            }
        }
    }
    (encoding, values)
}

// ------------------------------------------------------------------- TCON

/// The reference tagger rewrites `(17)Rock` and bare genre numbers into names when it
/// loads a tag; do the same so the bytes come out the same.
fn normalise_genres(values: &[String]) -> Vec<String> {
    let mut genres = Vec::new();
    for value in values {
        if !value.is_empty() && value.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(index) = value.parse::<usize>() {
                if index < 256 {
                    genres.push(GENRES.get(index).copied().unwrap_or("Unknown").to_string());
                    continue;
                }
            }
        }
        if value == "CR" {
            genres.push("Cover".to_string());
            continue;
        }
        if value == "RX" {
            genres.push("Remix".to_string());
            continue;
        }
        if value.is_empty() {
            continue;
        }
        let mut rest = value.as_str();
        let mut parsed: Vec<String> = Vec::new();
        while let Some(after) = rest.strip_prefix('(') {
            let Some(end) = after.find(')') else { break };
            let id = &after[..end];
            let is_genre = (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
                || id == "CR"
                || id == "RX";
            if !is_genre {
                break;
            }
            parsed.push(match id {
                "CR" => "Cover".to_string(),
                "RX" => "Remix".to_string(),
                _ => {
                    let index = id.parse::<usize>().unwrap_or(usize::MAX);
                    if index < GENRES.len() {
                        GENRES[index].to_string()
                    } else {
                        "Unknown".to_string()
                    }
                }
            });
            rest = &after[end + 1..];
        }
        let mut name = rest;
        if name.starts_with("((") {
            name = &name[1..];
        }
        if !name.is_empty() && !parsed.iter().any(|g| g == name) {
            parsed.push(name.to_string());
        }
        genres.extend(parsed);
    }
    genres
}

// ------------------------------------------------------------------- parse

fn looks_like_frame_id(bytes: &[u8]) -> bool {
    bytes.len() == 4
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// How many plausible frames a v2.4 frame-size interpretation finds.
fn walk_score(body: &[u8], syncsafe_sizes: bool) -> (usize, usize) {
    let mut at = 0usize;
    let mut count = 0usize;
    while at + 10 <= body.len() {
        if !looks_like_frame_id(&body[at..at + 4]) {
            break;
        }
        let size = if syncsafe_sizes {
            syncsafe(&body[at + 4..at + 8])
        } else {
            u32::from_be_bytes([body[at + 4], body[at + 5], body[at + 6], body[at + 7]]) as usize
        };
        if at + 10 + size > body.len() {
            break;
        }
        count += 1;
        at += 10 + size;
    }
    (count, at)
}

/// v2.4 frame sizes are syncsafe, but some taggers wrote plain integers; pick the
/// reading that walks the tag cleanly, as the reference reader does.
fn v24_frame_sizes_are_syncsafe(body: &[u8]) -> bool {
    let (sync_count, sync_end) = walk_score(body, true);
    let (plain_count, plain_end) = walk_score(body, false);
    if plain_count > sync_count {
        return false;
    }
    if sync_count > plain_count {
        return true;
    }
    let sync_overshoot = sync_end > body.len();
    let plain_overshoot = plain_end > body.len();
    plain_overshoot && !sync_overshoot
}

fn unsynch_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0;
    while at < data.len() {
        out.push(data[at]);
        if data[at] == 0xFF && at + 1 < data.len() && data[at + 1] == 0 {
            at += 2;
        } else {
            at += 1;
        }
    }
    out
}

/// Parse a tag block (the ID3 header and everything the header says follows it).
/// `old_size` is the block's length; a block with no header is an empty tag.
pub(crate) fn parse_block(data: &[u8]) -> Result<Tag, String> {
    let mut tag = Tag {
        version: 4,
        frames: Vec::new(),
        unknown_tail: Vec::new(),
        old_size: 0,
    };
    if data.len() < 10 || &data[..3] != b"ID3" {
        return Ok(tag);
    }
    let major = data[3];
    if major != 3 && major != 4 {
        return Err(format!("ID3v2.{major} tags are not written by Nova"));
    }
    tag.version = major;
    let flags = data[5];
    let size = syncsafe(&data[6..10]);
    tag.old_size = 10 + size as u64;
    let end = (10 + size).min(data.len());
    let mut body = data[10..end].to_vec();
    if flags & 0x80 != 0 {
        body = unsynch_decode(&body);
    }
    let mut at = 0usize;
    if flags & 0x40 != 0 && body.len() >= 4 {
        // Extended header: v2.3 counts its size without the four size bytes; v2.4
        // syncsafe and includes them.
        at = if major == 3 {
            4 + u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize
        } else {
            syncsafe(&body[0..4])
        };
        at = at.min(body.len());
    }
    let syncsafe_sizes = major == 4 && v24_frame_sizes_are_syncsafe(&body[at..]);
    while at + 10 <= body.len() {
        if !looks_like_frame_id(&body[at..at + 4]) {
            break;
        }
        let id = String::from_utf8_lossy(&body[at..at + 4]).to_string();
        let length = if major == 3 || !syncsafe_sizes {
            u32::from_be_bytes([body[at + 4], body[at + 5], body[at + 6], body[at + 7]]) as usize
        } else {
            syncsafe(&body[at + 4..at + 8])
        };
        if at + 10 + length > body.len() {
            break;
        }
        let format_flags = body[at + 9];
        let raw = body[at + 10..at + 10 + length].to_vec();
        // Format flags the reference tagger decodes (compression, encryption,
        // grouping) are refused rather than guessed at.
        if major == 3 {
            if body[at + 8] & 0xE0 != 0 {
                return Err(format!("frame {id} uses v2.3 compression/encryption/grouping"));
            }
        } else {
            let mut value = raw;
            if format_flags & 0x01 != 0 {
                if value.len() < 4 {
                    return Err(format!("frame {id} has an invalid data length"));
                }
                value.drain(..4);
            }
            if format_flags & 0x02 != 0 {
                value = unsynch_decode(&value);
            }
            if format_flags & 0x4C != 0 {
                return Err(format!("frame {id} uses compression/encryption/grouping"));
            }
            tag.frames.push(Frame { id, body: value });
            at += 10 + length;
            continue;
        }
        tag.frames.push(Frame { id, body: raw });
        at += 10 + length;
    }
    let tail = &body[at.min(body.len())..];
    if !tail.iter().all(|&b| b == 0) {
        tag.unknown_tail = tail.to_vec();
    }
    Ok(tag)
}

/// How a save decides its padding.
pub(crate) enum PadMode {
    /// The engine's rule: reuse what is there, at least the reserve.
    Engine,
    /// The reference writer's own rule, used when a tag lives inside a chunk (WAV,
    /// AIFF): `available` is the old chunk size and `trailing` the bytes after it.
    Default { available: i64, trailing: usize },
}

/// The new tag bytes for a parsed block, after the diff is applied.
pub(crate) fn build(tag: &mut Tag, v1: Option<&V1>, request: &Request) -> (Vec<u8>, u8) {
    build_with(tag, v1, request, PadMode::Engine)
}

pub(crate) fn build_with(
    tag: &mut Tag,
    v1: Option<&V1>,
    request: &Request,
    mode: PadMode,
) -> (Vec<u8>, u8) {
    let source_version = tag.version;
    // The reference tagger folds an ID3v1 tag in first, then translates the whole tag
    // to v2.4 as it loads (so a v1 genre number becomes a genre name).
    if let Some(v1) = v1 {
        merge_v1(tag, v1);
    }
    translate_to_v24(tag);
    let target = match request.target_container.as_deref() {
        Some("id3v23") => 3,
        Some("id3v24") => 4,
        _ => source_version,
    };
    apply(tag, request, target);
    let has_art = tag.frames.iter().any(|f| f.id == "APIC");
    let reserve = request
        .padding
        .unwrap_or(if has_art { ARTWORK_PADDING } else { DEFAULT_PADDING });
    let rendered = render_tag(tag, target, tag.old_size, reserve, mode);
    (rendered, target)
}

/// The block's bytes from a file, and the ID3v1 tag at the end of it (MP3 only).
fn read_block(path: &str) -> Result<(Vec<u8>, Option<V1>), String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut head = [0u8; 10];
    if file.read(&mut head).unwrap_or(0) < 10 || &head[..3] != b"ID3" {
        return Ok((Vec::new(), read_v1(path).map_err(|e| e.to_string())?));
    }
    let size = 10 + syncsafe(&head[6..10]);
    let mut block = vec![0u8; size];
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let read = file.read(&mut block).map_err(|e| e.to_string())?;
    block.truncate(read);
    Ok((block, read_v1(path).map_err(|e| e.to_string())?))
}

// --------------------------------------------------------------- ID3v1

pub(crate) struct V1 {
    title: String,
    artist: String,
    album: String,
    year: String,
    comment: String,
    track: u8,
    genre: u8,
}

fn read_v1(path: &str) -> std::io::Result<Option<V1>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let size = file.metadata()?.len();
    if size < 128 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(size - 128))?;
    let mut tag = [0u8; 128];
    file.read_exact(&mut tag)?;
    if &tag[..3] != b"TAG" {
        return Ok(None);
    }
    let text = |slice: &[u8]| -> String {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        latin1(&slice[..end]).trim().to_string()
    };
    let (comment, track) = if tag[125] == 0 {
        (text(&tag[97..125]), tag[126])
    } else {
        (text(&tag[97..127]), 0)
    };
    Ok(Some(V1 {
        title: text(&tag[3..33]),
        artist: text(&tag[33..63]),
        album: text(&tag[63..93]),
        year: text(&tag[93..97]),
        comment,
        track,
        genre: tag[127],
    }))
}

/// Fold an ID3v1 tag into the frame list the way the reference tagger does: a frame is
/// added only when no frame with that key exists yet, and the v1 comment arrives under
/// its own description, so it sits beside a v2 comment rather than replacing it.
fn merge_v1(tag: &mut Tag, v1: &V1) {
    let latin = ENC_LATIN1;
    let entries = [
        ("TIT2", v1.title.as_str()),
        ("TPE1", v1.artist.as_str()),
        ("TALB", v1.album.as_str()),
        ("TDRC", v1.year.as_str()),
    ];
    for (id, text) in entries {
        if text.is_empty() || tag.frames.iter().any(|f| hashkey(f) == id) {
            continue;
        }
        let values = vec![text.to_string()];
        tag.frames.push(Frame { id: id.to_string(), body: text_body(&values, latin) });
    }
    if !v1.comment.is_empty()
        && !tag.frames.iter().any(|f| hashkey(f) == "COMM:ID3v1 Comment:eng")
    {
        let body = comm_body(ENC_LATIN1, "eng", "ID3v1 Comment", &v1.comment);
        tag.frames.push(Frame { id: "COMM".into(), body });
    }
    if v1.track != 0 && !tag.frames.iter().any(|f| hashkey(f) == "TRCK") {
        let values = vec![v1.track.to_string()];
        tag.frames.push(Frame { id: "TRCK".into(), body: text_body(&values, latin) });
    }
    if v1.genre != 255 && !tag.frames.iter().any(|f| hashkey(f) == "TCON") {
        let values = vec![v1.genre.to_string()];
        tag.frames.push(Frame { id: "TCON".into(), body: text_body(&values, latin) });
    }
}

/// The new ID3v1 tag, written with the reference tagger's rules (its comment lookup is
/// by bare key, so a v2 comment never reaches v1; the title, artist, album, year, track
/// and genre do).
fn render_v1(tag: &Tag) -> Vec<u8> {
    let text_of = |id: &str| -> Option<String> {
        let frame = tag.frames.iter().find(|f| f.id == id)?;
        let (_, values) = parse_text(&frame.body, false);
        values.into_iter().next()
    };
    let field = |text: Option<String>| -> Vec<u8> {
        let mut bytes = to_latin1(&text.unwrap_or_default());
        bytes.truncate(30);
        bytes.resize(30, 0);
        bytes
    };
    let mut out = b"TAG".to_vec();
    out.extend(field(text_of("TIT2")));
    out.extend(field(text_of("TPE1")));
    out.extend(field(text_of("TALB")));
    let mut year = text_of("TDRC").or_else(|| text_of("TYER")).unwrap_or_default();
    year.truncate(4);
    let mut year_bytes = to_latin1(&year);
    year_bytes.resize(4, 0);
    out.extend(year_bytes);
    let mut comment = vec![0u8; 30];
    let track = text_of("TRCK").and_then(|t| t.parse::<u8>().ok());
    if let Some(track) = track {
        comment[28] = 0;
        comment[29] = track;
    }
    out.extend(comment);
    let genre = text_of("TCON")
        .and_then(|g| normalise_genres(&vec![g]).into_iter().next())
        .and_then(|g| GENRES.iter().position(|&name| name == g))
        .map(|index| index as u8)
        .unwrap_or(255);
    out.push(genre);
    out
}

// --------------------------------------------------------- frame plumbing

fn frame_values(frame: &Frame, v23: bool) -> (u8, Vec<String>) {
    parse_text(&frame.body, v23)
}

fn comm_parts(body: &[u8]) -> (u8, String, String, String) {
    let Some((&encoding, rest)) = body.split_first() else {
        return (ENC_LATIN1, String::new(), String::new(), String::new());
    };
    if rest.len() < 3 {
        return (encoding, String::new(), String::new(), String::new());
    }
    let lang = latin1(&rest[..3]);
    let rest = &rest[3..];
    let (desc, text) = match find_terminator(rest, encoding) {
        Some(at) => (
            decode_one(&rest[..at], encoding),
            decode_one(&rest[at + terminator(encoding).len()..], encoding),
        ),
        None => (decode_one(rest, encoding), String::new()),
    };
    (encoding, lang, desc, text)
}

fn comm_body(encoding: u8, lang: &str, desc: &str, text: &str) -> Vec<u8> {
    let mut out = vec![encoding];
    let mut language = lang.as_bytes().to_vec();
    language.resize(3, b' ');
    out.extend_from_slice(&language);
    out.extend_from_slice(&encode_text(desc, encoding));
    out.extend_from_slice(terminator(encoding));
    out.extend_from_slice(&encode_text(text, encoding));
    out.extend_from_slice(terminator(encoding));
    out
}

fn txxx_parts(body: &[u8]) -> (u8, String, Vec<String>) {
    let Some((&encoding, rest)) = body.split_first() else {
        return (ENC_LATIN1, String::new(), Vec::new());
    };
    match find_terminator(rest, encoding) {
        Some(at) => {
            let desc = decode_one(&rest[..at], encoding);
            let mut values_body = vec![encoding];
            values_body.extend_from_slice(&rest[at + terminator(encoding).len()..]);
            let (_, values) = parse_text(&values_body, false);
            (encoding, desc, values)
        }
        None => (encoding, decode_one(rest, encoding), Vec::new()),
    }
}

fn apic_parts(body: &[u8]) -> Option<(u8, String, u8, String, Vec<u8>)> {
    let (&encoding, rest) = body.split_first()?;
    let mime_end = rest.iter().position(|&b| b == 0)?;
    let mime = latin1(&rest[..mime_end]);
    let mut at = mime_end + 1;
    if at >= rest.len() {
        return None;
    }
    let kind = rest[at];
    at += 1;
    let (desc, data_start) = match find_terminator(&rest[at..], encoding) {
        Some(end) => (
            decode_one(&rest[at..at + end], encoding),
            at + end + terminator(encoding).len(),
        ),
        None => (String::new(), at),
    };
    Some((encoding, mime, kind, desc, rest[data_start.min(rest.len())..].to_vec()))
}

fn apic_body(encoding: u8, mime: &str, kind: u8, desc: &str, data: &[u8]) -> Vec<u8> {
    let mut out = vec![encoding];
    out.extend_from_slice(mime.as_bytes());
    out.push(0);
    out.push(kind);
    out.extend_from_slice(&encode_text(desc, encoding));
    out.extend_from_slice(terminator(encoding));
    out.extend_from_slice(data);
    out
}

/// The reference tagger's frame key: what makes two frames of the same type distinct.
fn hashkey(frame: &Frame) -> String {
    match frame.id.as_str() {
        "TXXX" => {
            let (_, desc, _) = txxx_parts(&frame.body);
            format!("TXXX:{desc}")
        }
        "COMM" | "USLT" => {
            let (_, lang, desc, _) = comm_parts(&frame.body);
            format!("{}:{desc}:{lang}", frame.id)
        }
        "APIC" => {
            if let Some((_, mime, kind, desc, _)) = apic_parts(&frame.body) {
                format!("APIC:{mime}:{kind}:{desc}")
            } else {
                "APIC".to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Serialise one frame's body for the target version, or None when the reference
/// tagger would drop it (an empty text frame).
fn serialise_body(frame: &Frame, version: u8, v23_source: bool) -> Option<Vec<u8>> {
    let target23 = version == 3;
    let text_like = frame.id.starts_with('T')
        && frame.id != "TXXX"
        && frame.id != "TIPL"
        && frame.id != "TMCL";
    if text_like {
        let (encoding, values) = frame_values(frame, v23_source);
        if values.first().map(|v| v.is_empty()).unwrap_or(true) {
            return None;
        }
        let (encoding, values) = for_v23(encoding, values, target23);
        return Some(text_body(&values, encoding));
    }
    match frame.id.as_str() {
        "TXXX" => {
            let (encoding, desc, values) = txxx_parts(&frame.body);
            if values.first().map(|v| v.is_empty()).unwrap_or(true) {
                return None;
            }
            let (encoding, values) = for_v23(encoding, values, target23);
            let mut out = vec![encoding];
            out.extend_from_slice(&encode_text(&desc, encoding));
            out.extend_from_slice(terminator(encoding));
            for value in &values {
                out.extend_from_slice(&encode_text(value, encoding));
                out.extend_from_slice(terminator(encoding));
            }
            Some(out)
        }
        "COMM" | "USLT" => {
            let (encoding, lang, desc, text) = comm_parts(&frame.body);
            if text.is_empty() {
                return None;
            }
            let encoding = if target23 && encoding == ENC_UTF8 { ENC_UTF16 } else { encoding };
            Some(comm_body(encoding, &lang, &desc, &text))
        }
        "APIC" => {
            let (encoding, mime, kind, desc, data) = apic_parts(&frame.body)?;
            let encoding = if target23 && encoding == ENC_UTF8 { ENC_UTF16 } else { encoding };
            Some(apic_body(encoding, &mime, kind, &desc, &data))
        }
        _ => Some(frame.body.clone()),
    }
}

/// v2.3 has no UTF-8 and joins several values with "/" (the reference writer's default
/// separator when converting a frame for a v2.3 tag).
fn for_v23(encoding: u8, values: Vec<String>, target23: bool) -> (u8, Vec<String>) {
    if !target23 {
        return (encoding, values);
    }
    let encoding = if encoding == ENC_UTF8 { ENC_UTF16 } else { encoding };
    if values.len() > 1 {
        (encoding, vec![values.join("/")])
    } else {
        (encoding, values)
    }
}

fn encoding_for(text: &str, version: u8) -> u8 {
    if text.chars().all(|c| (c as u32) <= 0xFF) {
        ENC_LATIN1
    } else if version >= 4 {
        ENC_UTF8
    } else {
        ENC_UTF16
    }
}

fn delete_id(frames: &mut Vec<Frame>, id: &str) {
    frames.retain(|frame| frame.id != id);
}

fn set_text(frames: &mut Vec<Frame>, id: &str, value: Option<&str>, version: u8) {
    delete_id(frames, id);
    if let Some(text) = value.filter(|text| !text.is_empty()) {
        let encoding = encoding_for(text, version);
        frames.push(Frame { id: id.to_string(), body: text_body(&[text.to_string()], encoding) });
    }
}

fn first_text(frame: &Frame) -> String {
    let (_, values) = frame_values(frame, false);
    values.into_iter().next().unwrap_or_default()
}

#[derive(Clone, Copy)]
enum Half {
    Number,
    Total,
}

fn apply_paired(frames: &mut Vec<Frame>, id: &str, half: Half, value: Option<&str>) {
    let existing = frames.iter().find(|f| f.id == id).map(first_text).unwrap_or_default();
    let mut parts = existing.splitn(2, '/');
    let mut num = parts.next().unwrap_or("").to_string();
    let mut total = parts.next().unwrap_or("").to_string();
    match half {
        Half::Number => num = value.unwrap_or("").to_string(),
        Half::Total => total = value.unwrap_or("").to_string(),
    }
    delete_id(frames, id);
    let combined = if total.is_empty() { num } else { format!("{num}/{total}") };
    if !combined.is_empty() && combined != "/" {
        frames.push(Frame {
            id: id.to_string(),
            body: text_body(&[combined], ENC_LATIN1),
        });
    }
}

fn text_id_for(field: &str) -> Option<&'static str> {
    Some(match field {
        "title" => "TIT2",
        "artist" => "TPE1",
        "album" => "TALB",
        "album_artist" => "TPE2",
        "composer" => "TCOM",
        "genre" => "TCON",
        "label" => "TPUB",
        "isrc" => "TSRC",
        "bpm" => "TBPM",
        "language" => "TLAN",
        _ => return None,
    })
}

fn apply(tag: &mut Tag, request: &Request, target: u8) {
    let fields = request.fields.clone();
    for (field, value) in &fields {
        let value = super::wanted(value);
        if let Some(id) = text_id_for(field) {
            set_text(&mut tag.frames, id, value, target);
            continue;
        }
        match field.as_str() {
            "date" | "year" => {
                delete_id(&mut tag.frames, "TDRC");
                delete_id(&mut tag.frames, "TYER");
                if let Some(text) = value {
                    if target >= 4 {
                        let encoding = encoding_for(text, target);
                        tag.frames.push(Frame {
                            id: "TDRC".into(),
                            body: text_body(&[text.to_string()], encoding),
                        });
                    } else {
                        let year: String = text.chars().take(4).collect();
                        if !year.is_empty() {
                            tag.frames.push(Frame {
                                id: "TYER".into(),
                                body: text_body(&[year], ENC_LATIN1),
                            });
                        }
                    }
                }
            }
            "comment" => {
                delete_id(&mut tag.frames, "COMM");
                if let Some(text) = value {
                    let encoding = encoding_for(text, target);
                    tag.frames.push(Frame {
                        id: "COMM".into(),
                        body: comm_body(encoding, "eng", "", text),
                    });
                }
            }
            "lyrics" => {
                delete_id(&mut tag.frames, "USLT");
                if let Some(text) = value {
                    let encoding = encoding_for(text, target);
                    tag.frames.push(Frame {
                        id: "USLT".into(),
                        body: comm_body(encoding, "eng", "", text),
                    });
                }
            }
            "track_number" => apply_paired(&mut tag.frames, "TRCK", Half::Number, value),
            "track_total" => apply_paired(&mut tag.frames, "TRCK", Half::Total, value),
            "disc_number" => apply_paired(&mut tag.frames, "TPOS", Half::Number, value),
            "disc_total" => apply_paired(&mut tag.frames, "TPOS", Half::Total, value),
            other => {
                // No standard frame: a namespaced TXXX, as the reference writer does.
                set_txxx(&mut tag.frames, &other.to_uppercase(), value, target);
            }
        }
    }
    let custom = request.custom.clone();
    for (desc, value) in &custom {
        set_txxx(&mut tag.frames, desc, super::wanted(value), target);
    }
    if request.touches_pictures() {
        delete_id(&mut tag.frames, "APIC");
        if let Some(pictures) = &request.pictures {
            for picture in pictures {
                let encoding = if target >= 4 { ENC_UTF8 } else { ENC_UTF16 };
                tag.frames.push(Frame {
                    id: "APIC".into(),
                    body: apic_body(encoding, &picture.mime, picture.kind, &picture.description, &picture.data),
                });
            }
        }
    }
}

fn set_txxx(frames: &mut Vec<Frame>, desc: &str, value: Option<&str>, version: u8) {
    frames.retain(|frame| {
        if frame.id != "TXXX" {
            return true;
        }
        let (_, existing, _) = txxx_parts(&frame.body);
        existing != desc
    });
    if let Some(text) = value.filter(|text| !text.is_empty()) {
        let encoding = encoding_for(text, version);
        let mut body = vec![encoding];
        body.extend_from_slice(&encode_text(desc, encoding));
        body.extend_from_slice(terminator(encoding));
        body.extend_from_slice(&encode_text(text, encoding));
        body.extend_from_slice(terminator(encoding));
        frames.push(Frame { id: "TXXX".into(), body });
    }
}

// ------------------------------------------------------------ v2.4 load

fn translate_to_v24(tag: &mut Tag) {
    // TCON's "(17)Rock" form becomes "Rock".
    for frame in tag.frames.iter_mut() {
        if frame.id == "TCON" {
            let (encoding, values) = parse_text(&frame.body, false);
            if !values.is_empty() {
                let genres = normalise_genres(&values);
                if !genres.is_empty() {
                    frame.body = text_body(&genres, encoding);
                }
            }
        }
    }
    // APIC's short mime names.
    for frame in tag.frames.iter_mut() {
        if frame.id == "APIC" {
            if let Some((encoding, mime, kind, desc, data)) = apic_parts(&frame.body) {
                let fixed = match mime.as_str() {
                    "PNG" => "image/png",
                    "JPG" => "image/jpeg",
                    other => other,
                };
                if fixed != mime {
                    frame.body = apic_body(encoding, fixed, kind, &desc, &data);
                }
            }
        }
    }
    // TYER/TDAT/TIME -> TDRC (regardless of whether a TDRC already exists, the old
    // frames go; the new one is only added when none was there).
    let tyer = take_text(tag, "TYER");
    let tdat = take_text(tag, "TDAT");
    let time = take_text(tag, "TIME");
    if let Some(tyer) = tyer {
        if !tag.frames.iter().any(|f| f.id == "TDRC") {
            let mut stamp = String::new();
            if tyer.len() == 4 && tyer.chars().all(|c| c.is_ascii_digit()) {
                stamp.push_str(&tyer);
                if let Some(tdat) = tdat.as_deref().filter(|t| t.len() == 4) {
                    let (day, month) = tdat.split_at(2);
                    stamp.push_str(&format!("-{month}-{day}"));
                    if let Some(time) = time.as_deref().filter(|t| t.len() == 4) {
                        let (hour, minute) = time.split_at(2);
                        stamp.push_str(&format!("T{hour}:{minute}:00"));
                    }
                }
                tag.frames.push(Frame {
                    id: "TDRC".into(),
                    body: text_body(&[stamp], ENC_LATIN1),
                });
            }
        }
    }
    // TORY -> TDOR, IPLS -> TIPL. The legacy frames that only v2.4 removes.
    if let Some(tory) = take_text(tag, "TORY") {
        if !tag.frames.iter().any(|f| f.id == "TDOR") {
            tag.frames.push(Frame { id: "TDOR".into(), body: text_body(&[tory], ENC_LATIN1) });
        }
    }
    if let Some(ipls) = take_frame(tag, "IPLS") {
        if !tag.frames.iter().any(|f| f.id == "TIPL") {
            let mut body = ipls.body;
            body.splice(0..0, std::iter::empty::<u8>());
            tag.frames.push(Frame { id: "TIPL".into(), body });
        }
    }
    for id in ["RVAD", "EQUA", "TRDA", "TSIZ", "TDAT", "TIME"] {
        delete_id(&mut tag.frames, id);
    }
}

fn take_text(tag: &mut Tag, id: &str) -> Option<String> {
    let at = tag.frames.iter().position(|f| f.id == id)?;
    let frame = tag.frames.remove(at);
    let (_, values) = parse_text(&frame.body, false);
    values.into_iter().next()
}

fn take_frame(tag: &mut Tag, id: &str) -> Option<Frame> {
    let at = tag.frames.iter().position(|f| f.id == id)?;
    Some(tag.frames.remove(at))
}

// ------------------------------------------------------------------ write

fn priority(id: &str) -> usize {
    match id {
        "TIT2" => 0,
        "TPE1" => 1,
        "TRCK" => 2,
        "TALB" => 3,
        "TPOS" => 4,
        "TDRC" => 5,
        "TCON" => 6,
        "APIC" => 8,
        _ => 7,
    }
}

/// The reference writer's default padding: enough that a later text edit stays in the
/// same block, and smaller when the existing block is far too large.
pub(crate) fn default_padding(padding: i64, size: usize) -> usize {
    let high = 10240 + size / 100;
    let low = 1024 + size / 1000;
    if padding >= 0 {
        if padding as usize > high {
            low
        } else {
            padding as usize
        }
    } else {
        low
    }
}

fn render_tag(tag: &Tag, version: u8, old_size: u64, reserve: usize, mode: PadMode) -> Vec<u8> {
    let source23 = tag.version == 3;
    let mut items: Vec<(usize, Frame, Vec<u8>, String)> = Vec::new();
    for (index, frame) in tag.frames.iter().enumerate() {
        let Some(body) = serialise_body(frame, version, source23) else { continue };
        items.push((index, Frame { id: frame.id.clone(), body: frame.body.clone() }, body, hashkey(frame)));
    }
    items.sort_by(|a, b| {
        let pa = priority(&a.1.id);
        let pb = priority(&b.1.id);
        let sa = if a.1.id == "APIC" { a.0 } else { a.2.len() };
        let sb = if b.1.id == "APIC" { b.0 } else { b.2.len() };
        (pa, sa, &a.3).cmp(&(pb, sb, &b.3))
    });
    let mut frames: Vec<u8> = Vec::new();
    for (_, frame, body, _) in &items {
        frames.extend_from_slice(frame.id.as_bytes());
        if version >= 4 {
            frames.extend_from_slice(&syncsafe_bytes(body.len()));
        } else {
            frames.extend_from_slice(&(body.len() as u32).to_be_bytes());
        }
        frames.extend_from_slice(&[0, 0]);
        frames.extend_from_slice(body);
    }
    if tag.unknown_tail.is_empty() || tag.version != version {
        // Only a tail from the same major version is safe to write back.
    } else {
        frames.extend_from_slice(&tag.unknown_tail);
    }
    let needed = 10 + frames.len();
    let padding = match mode {
        PadMode::Engine => padding_for(old_size as i64 - needed as i64, reserve),
        PadMode::Default { available, trailing } => default_padding(available - needed as i64, trailing),
    };
    let total = needed + padding;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"ID3");
    out.push(version);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(&syncsafe_bytes(total - 10));
    out.extend_from_slice(&frames);
    out.resize(total, 0);
    out
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let (block, v1) = read_block(path)?;
    let mut tag = parse_block(&block)?;
    let old_size = tag.old_size;
    let (rendered, _) = build(&mut tag, v1.as_ref(), request);
    rewrite_prefix(path, old_size, &rendered)?;

    // An ID3v1 tag that was there is updated, never added.
    if v1.is_some() {
        let new_len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
        let v1_bytes = render_v1(&tag);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        use std::io::{Seek, SeekFrom, Write};
        file.seek(SeekFrom::Start(new_len - 128)).map_err(|e| e.to_string())?;
        file.write_all(&v1_bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}
