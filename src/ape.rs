//! APEv2 tags (Monkey's Audio, WavPack, Musepack): a header, items and a footer at the
//! end of the file.

use super::{Request};
use std::io::{Read, Seek, SeekFrom, Write};

const HAS_HEADER: u32 = 1 << 31;
const IS_HEADER: u32 = 1 << 29;
const HEADER_LENGTH: u64 = 32;

struct Item {
    key: String,
    value: Vec<u8>,
    kind: u32,
}

fn fields_for(field: &str) -> Option<&'static str> {
    Some(match field {
        "title" => "Title",
        "artist" => "Artist",
        "album" => "Album",
        "album_artist" => "Album Artist",
        "date" | "year" => "Year",
        "genre" => "Genre",
        "composer" => "Composer",
        "comment" => "Comment",
        "lyrics" => "Lyrics",
        "isrc" => "ISRC",
        "label" => "Label",
        "bpm" => "BPM",
        "language" => "Language",
        "compilation" => "Compilation",
        _ => return None,
    })
}

fn title_case(text: &str) -> String {
    text.split('_')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("_")
}

fn find(items: &[Item], key: &str) -> Option<usize> {
    let lower = key.to_lowercase();
    items.iter().position(|item| item.key.to_lowercase() == lower)
}

fn set(items: &mut Vec<Item>, key: &str, value: Option<&str>) {
    match find(items, key) {
        Some(at) => {
            // The reference dictionary keeps the item's position but takes the case it
            // was set with.
            match value.filter(|value| !value.is_empty()) {
                Some(value) => {
                    items[at].key = key.to_string();
                    items[at].value = value.as_bytes().to_vec();
                }
                None => {
                    items.remove(at);
                }
            }
        }
        None => {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                items.push(Item { key: key.to_string(), value: value.as_bytes().to_vec(), kind: 0 });
            }
        }
    }
}

fn set_pair(items: &mut Vec<Item>, key: &str, edit_number: bool, value: Option<&str>) {
    let existing = find(items, key);
    let current = existing
        .map(|at| String::from_utf8_lossy(&items[at].value).into_owned())
        .unwrap_or_default();
    let mut parts = current.splitn(2, '/');
    let mut number = parts.next().unwrap_or("").to_string();
    let mut total = parts.next().unwrap_or("").to_string();
    if edit_number {
        number = value.unwrap_or("").to_string();
    } else {
        total = value.unwrap_or("").to_string();
    }
    let combined = if total.is_empty() { number } else { format!("{number}/{total}") };
    set(items, key, if combined.is_empty() { None } else { Some(&combined) });
}

fn parse(path: &str) -> Result<(Vec<Item>, u64), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut tag_start = size; // where to truncate before writing
    if size < 32 {
        return Ok((Vec::new(), size));
    }
    file.seek(SeekFrom::Start(size - 32)).map_err(|e| e.to_string())?;
    let mut footer = [0u8; 32];
    file.read_exact(&mut footer).map_err(|e| e.to_string())?;
    let mut footer_at = size - 32;
    if &footer[..8] != b"APETAGEX" {
        // An APEv2 tag followed by an ID3v1 tag.
        if size >= 160 {
            file.seek(SeekFrom::Start(size - 128)).map_err(|e| e.to_string())?;
            let mut id3v1 = [0u8; 3];
            file.read_exact(&mut id3v1).map_err(|e| e.to_string())?;
            if &id3v1 == b"TAG" {
                file.seek(SeekFrom::Start(size - 32 - 128)).map_err(|e| e.to_string())?;
                file.read_exact(&mut footer).map_err(|e| e.to_string())?;
                footer_at = size - 32 - 128;
            }
        }
        if &footer[..8] != b"APETAGEX" {
            // A tag at the start of the file instead.
            file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            file.read_exact(&mut footer).map_err(|e| e.to_string())?;
            if &footer[..8] != b"APETAGEX" {
                return Ok((Vec::new(), size));
            }
            footer_at = 0;
        }
    }
    let version = u32::from_le_bytes([footer[8], footer[9], footer[10], footer[11]]);
    if version != 2000 {
        return Err(format!("APEv2 version {version} is not written by Nova"));
    }
    let tag_size = u32::from_le_bytes([footer[12], footer[13], footer[14], footer[15]]) as u64;
    let count = u32::from_le_bytes([footer[16], footer[17], footer[18], footer[19]]) as usize;
    let flags = u32::from_le_bytes([footer[20], footer[21], footer[22], footer[23]]);
    let has_header = flags & HAS_HEADER != 0;
    let at_start = footer_at == 0 && (flags & IS_HEADER != 0 || flags & HAS_HEADER != 0);
    let (data_start, start) = if at_start {
        (HEADER_LENGTH, 0)
    } else {
        let data_start = (footer_at + 32).saturating_sub(tag_size);
        let start = if has_header && data_start >= HEADER_LENGTH {
            data_start - HEADER_LENGTH
        } else {
            data_start
        };
        (data_start, start)
    };
    if !at_start {
        tag_start = start;
    }
    let items_size = tag_size.saturating_sub(32) as usize;
    file.seek(SeekFrom::Start(data_start)).map_err(|e| e.to_string())?;
    let mut data = vec![0u8; items_size];
    file.read_exact(&mut data).map_err(|e| e.to_string())?;

    let mut items: Vec<Item> = Vec::new();
    let mut at = 0usize;
    for _ in 0..count {
        if at + 8 > data.len() {
            break;
        }
        let length = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
        let flags = u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]]);
        let kind = (flags & 6) >> 1;
        at += 8;
        let Some(end) = data[at..].iter().position(|&b| b == 0) else { break };
        let key = String::from_utf8_lossy(&data[at..at + end]).into_owned();
        at += end + 1;
        if at + length > data.len() {
            break;
        }
        let value = data[at..at + length].to_vec();
        at += length;
        match items.iter().position(|item| item.key.to_lowercase() == key.to_lowercase()) {
            Some(existing) => {
                items[existing].key = key;
                items[existing].value = value;
                items[existing].kind = kind;
            }
            None => items.push(Item { key, value, kind }),
        }
    }
    if at_start {
        tag_start = 0;
    }
    Ok((items, tag_start))
}

fn render(items: &[Item]) -> Vec<u8> {
    let mut packed: Vec<Vec<u8>> = items
        .iter()
        .map(|item| {
            let mut out = Vec::new();
            out.extend_from_slice(&(item.value.len() as u32).to_le_bytes());
            out.extend_from_slice(&(item.kind << 1).to_le_bytes());
            out.extend_from_slice(item.key.as_bytes());
            out.push(0);
            out.extend_from_slice(&item.value);
            out
        })
        .collect();
    packed.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
    let count = packed.len() as u32;
    let body: Vec<u8> = packed.concat();
    let size = body.len() as u32 + 32;
    let mut out = Vec::new();
    out.extend_from_slice(b"APETAGEX");
    out.extend_from_slice(&2000u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&(HAS_HEADER | IS_HEADER).to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out.extend_from_slice(&body);
    out.extend_from_slice(b"APETAGEX");
    out.extend_from_slice(&2000u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&HAS_HEADER.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    out
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let (mut items, start) = parse(path)?;
    for (field, value) in &request.fields {
        let value = super::wanted(value);
        if field == "track_number" || field == "track_total" {
            set_pair(&mut items, "Track", field == "track_number", value);
            continue;
        }
        if field == "disc_number" || field == "disc_total" {
            set_pair(&mut items, "Disc", field == "disc_number", value);
            continue;
        }
        match fields_for(field) {
            Some(key) => set(&mut items, key, value),
            None => set(&mut items, &title_case(field), value),
        }
    }
    for (name, value) in &request.custom {
        set(&mut items, name, super::wanted(value));
    }
    // Pictures are not stored by the reference APEv2 adapter; leave them alone.

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("cannot write {path}: {e}"))?;
    file.set_len(start).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    file.write_all(&render(&items)).map_err(|e| e.to_string())?;
    Ok(())
}
