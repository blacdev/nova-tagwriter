//! Write tags in place for ID3v2.3/2.4, Vorbis comments, MP4, WAV/AIFF and APEv2.
//!
//! Each writer loads the file's existing tag structure, applies the diff it is given,
//! and writes the result back, leaving unknown frames and the audio payload untouched.
//! Nothing here hashes or verifies the audio: a caller that wants that promise should
//! hash the decoded stream before and after and keep a snapshot to restore.
//!
//! The byte layout follows the format specifications; where a reference tagger's
//! behaviour is quirky (a v2.3 tag keeping a `TDRC` frame, an ID3v1 comment left
//! empty), the quirk is reproduced deliberately because the differential tests demand
//! byte equality. See `PROVENANCE.md`.

mod ape;
mod flac;
mod genres;
mod id3;
mod mp4;
mod ogg;
mod riff;
mod vorbis;

use std::io::{Read, Seek, SeekFrom, Write};

/// The name of an ID3v1 genre by number (`0` is "Blues"), as ID3v1 and ID3v2 tags
/// store it. `None` past the end of the table.
pub fn genre_name(index: usize) -> Option<&'static str> {
    genres::GENRES.get(index).copied()
}

/// One embedded picture.
#[derive(Clone)]
pub struct Picture {
    pub data: Vec<u8>,
    pub mime: String,
    /// The ID3 picture type; 3 is a front cover.
    pub kind: u8,
    pub description: String,
}

/// What to change. `None` for a value removes that field; an empty string does too.
/// Fields not mentioned are untouched.
#[derive(Clone)]
pub struct Request {
    pub fields: Vec<(String, Option<String>)>,
    pub custom: Vec<(String, Option<String>)>,
    /// `Some` replaces every picture with this list (possibly empty); `None` leaves
    /// them alone.
    pub pictures: Option<Vec<Picture>>,
    pub remove_pictures: bool,
    pub padding: Option<usize>,
    pub target_container: Option<String>,
}

impl Request {
    /// Whether picture blocks are to be rewritten at all.
    pub fn touches_pictures(&self) -> bool {
        self.remove_pictures || self.pictures.is_some()
    }
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let extension = std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "mp3" => id3::write(path, request),
        "aiff" | "aif" => riff::write_aiff(path, request),
        "wav" | "wave" => riff::write_wav(path, request),
        "flac" => flac::write(path, request),
        "ogg" | "oga" | "opus" => ogg::write(path, request),
        "m4a" | "mp4" | "m4b" | "aac" | "alac" => mp4::write(path, request),
        "ape" | "wv" | "mpc" => ape::write(path, request),
        _ => Err(format!(
            "no tag writer for {}: Nova reads these files' tags but cannot write them",
            if extension.is_empty() { path } else { &extension }
        )),
    }
}

/// The padding a save should leave, exactly as `mutagen.PaddingInfo` plus the engine's
/// callback computes it: enough for a later text edit, never more than four times the
/// reserve, and never negative.
pub fn padding_for(existing: i64, reserve: usize) -> usize {
    let cap = (reserve as i64).saturating_mul(4);
    let chosen = (reserve as i64).max(existing.min(cap));
    chosen.max(0) as usize
}

/// Insert `delta` bytes at `at`, moving the rest of the file back in chunks (never
/// holding the audio in memory).
pub(crate) fn insert_at(path: &str, at: u64, delta: u64) -> std::io::Result<()> {
    if delta == 0 {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    file.set_len(len + delta)?;
    let mut source_end = len;
    let mut remaining = len - at;
    let mut buffer = vec![0u8; 1 << 20];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64);
        let start = source_end - take;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer[..take as usize])?;
        file.seek(SeekFrom::Start(start + delta))?;
        file.write_all(&buffer[..take as usize])?;
        source_end = start;
        remaining -= take;
    }
    Ok(())
}

/// Remove `delta` bytes at `at`, moving the rest of the file forward in chunks.
pub(crate) fn delete_at(path: &str, at: u64, delta: u64) -> std::io::Result<()> {
    if delta == 0 {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let mut position = at;
    let mut remaining = len - at - delta;
    let mut buffer = vec![0u8; 1 << 20];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64);
        file.seek(SeekFrom::Start(position + delta))?;
        file.read_exact(&mut buffer[..take as usize])?;
        file.seek(SeekFrom::Start(position))?;
        file.write_all(&buffer[..take as usize])?;
        position += take;
        remaining -= take;
    }
    file.set_len(len - delta)?;
    Ok(())
}

/// Replace the `old_len` bytes at `at` with `new_bytes`, shifting the rest in place.
pub(crate) fn rewrite_span(path: &str, at: u64, old_len: u64, new_bytes: &[u8]) -> Result<(), String> {
    let new_len = new_bytes.len() as u64;
    let shifted = if new_len > old_len {
        insert_at(path, at + old_len, new_len - old_len)
    } else if new_len < old_len {
        delete_at(path, at + new_len, old_len - new_len)
    } else {
        Ok(())
    };
    shifted.map_err(|e| format!("cannot resize {path}: {e}"))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("cannot open {path}: {e}"))?;
    file.seek(SeekFrom::Start(at))
        .and_then(|_| file.write_all(new_bytes))
        .map_err(|e| format!("cannot write {path}: {e}"))
}

/// Replace the leading `old_len` bytes of a file with `new_bytes`, shifting the rest in
/// place. This is mutagen's insert/delete/write sequence, which keeps the audio payload
/// at the same disk blocks wherever the tag still fits.
pub(crate) fn rewrite_prefix(path: &str, old_len: u64, new_bytes: &[u8]) -> Result<(), String> {
    rewrite_span(path, 0, old_len, new_bytes)
}

/// An ID3v2 tag's syncsafe size field, as a plain number.
pub(crate) fn id3_size(bytes: &[u8]) -> usize {
    ((bytes[0] as usize & 0x7f) << 21)
        | ((bytes[1] as usize & 0x7f) << 14)
        | ((bytes[2] as usize & 0x7f) << 7)
        | (bytes[3] as usize & 0x7f)
}

/// A non-empty value, the only kind that creates a tag entry.
pub(crate) fn wanted(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.is_empty())
}
