//! RIFF/WAVE and AIFF: an ID3v2 chunk plus, for WAV, the RIFF INFO chunk broadcast
//! tools read.

use super::id3;
use super::{rewrite_span, Request};
use std::io::{Read, Seek, SeekFrom, Write};

const INFO_KEYS: [(&str, &[u8; 4]); 11] = [
    ("title", b"INAM"),
    ("artist", b"IART"),
    ("album", b"IPRD"),
    ("comment", b"ICMT"),
    ("date", b"ICRD"),
    ("genre", b"IGNR"),
    ("track_number", b"ITRK"),
    ("composer", b"IMUS"),
    ("label", b"ICOP"),
    ("isrc", b"ISRC"),
    ("language", b"ILNG"),
];

#[derive(Clone)]
struct Chunk {
    id: [u8; 4],
    size: u64,
    data_offset: u64,
    /// The bytes a chunk occupies in the file, padding included.
    span: u64,
}

fn parse_chunks(path: &str) -> Result<(Vec<u8>, Vec<Chunk>), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(|_| format!("{path}: truncated RIFF header"))?;
    if (&header[..4] != b"RIFF" && &header[..4] != b"FORM") || size < 12 {
        return Err(format!("{path}: not a RIFF/AIFF file"));
    }
    let mut chunks = Vec::new();
    let mut at = 12u64;
    while at + 8 <= size {
        file.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        let mut head = [0u8; 8];
        if file.read_exact(&mut head).is_err() {
            break;
        }
        let length = if &header[..4] == b"RIFF" {
            u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64
        } else {
            u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as u64
        };
        let mut id = [0u8; 4];
        id.copy_from_slice(&head[..4]);
        let available = size.saturating_sub(at + 8);
        let payload = length.min(available);
        let span = 8 + payload + (payload & 1);
        chunks.push(Chunk { id, size: payload, data_offset: at + 8, span: span.min(size - at) });
        at += span.min(size - at);
        if span == 0 {
            break;
        }
    }
    Ok((header.to_vec(), chunks))
}

fn id3_chunk(chunks: &[Chunk]) -> Option<&Chunk> {
    chunks.iter().find(|chunk| {
        let mut id = chunk.id;
        for byte in id.iter_mut() {
            *byte = byte.to_ascii_uppercase();
            if *byte == b' ' {
                *byte = 0;
            }
        }
        &id[..3] == b"ID3"
    })
}

fn write_id3_chunk(path: &str, chunk: Option<&Chunk>, request: &Request, big_endian: bool) -> Result<(), String> {
    // The WAV/AIFF adapters always write ID3v2.4 and ignore a requested conversion.
    let plain = Request {
        fields: request.fields.clone(),
        custom: request.custom.clone(),
        pictures: request.pictures.clone(),
        remove_pictures: request.remove_pictures,
        padding: request.padding,
        target_container: None,
    };
    let existing = match chunk {
        Some(chunk) => {
            let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
            file.seek(SeekFrom::Start(chunk.data_offset)).map_err(|e| e.to_string())?;
            let mut data = vec![0u8; chunk.size as usize];
            file.read_exact(&mut data).map_err(|e| e.to_string())?;
            data
        }
        None => Vec::new(),
    };
    let mut tag = id3::parse_block(&existing)?;
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let (available, trailing) = match chunk {
        Some(chunk) => (chunk.size as i64, size.saturating_sub(chunk.data_offset) as usize),
        None => (0, 0),
    };
    let (rendered, _) = id3::build_with(
        &mut tag,
        None,
        &plain,
        id3::PadMode::Default { available, trailing },
    );
    let padding = rendered.len() & 1;
    let payload_len = rendered.len() as u32;
    let mut data = rendered;
    data.resize(data.len() + padding, 0);

    let (at, old_span) = match chunk {
        // The whole chunk (header included) is replaced, so the span starts at its id.
        Some(chunk) => (chunk.data_offset - 8, chunk.span),
        None => (std::fs::metadata(path).map_err(|e| e.to_string())?.len(), 0),
    };
    let mut chunk_bytes = Vec::new();
    let id: &[u8] = if big_endian { b"ID3 " } else { b"id3 " };
    chunk_bytes.extend_from_slice(id);
    if big_endian {
        chunk_bytes.extend_from_slice(&payload_len.to_be_bytes());
    } else {
        chunk_bytes.extend_from_slice(&payload_len.to_le_bytes());
    }
    chunk_bytes.extend_from_slice(&data);
    rewrite_span(path, at, old_span, &chunk_bytes)?;
    let total = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let mut file = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(4)).map_err(|e| e.to_string())?;
    if big_endian {
        file.write_all(&((total - 8) as u32).to_be_bytes()).map_err(|e| e.to_string())?;
    } else {
        file.write_all(&((total - 8) as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ------------------------------------------------------------------- WAV INFO

fn read_info(path: &str) -> Result<Vec<(Vec<u8>, String)>, String> {
    let (header, chunks) = parse_chunks(path)?;
    let mut out: Vec<(Vec<u8>, String)> = Vec::new();
    if &header[..4] != b"RIFF" {
        return Ok(out);
    }
    for chunk in chunks {
        if &chunk.id != b"LIST" || chunk.size < 4 {
            continue;
        }
        let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(chunk.data_offset)).map_err(|e| e.to_string())?;
        let mut data = vec![0u8; chunk.size as usize];
        file.read_exact(&mut data).map_err(|e| e.to_string())?;
        if &data[..4] != b"INFO" {
            continue;
        }
        let mut at = 4usize;
        while at + 8 <= data.len() {
            let code = data[at..at + 4].to_vec();
            let length = u32::from_le_bytes([data[at + 4], data[at + 5], data[at + 6], data[at + 7]]) as usize;
            if at + 8 + length > data.len() {
                break;
            }
            let raw = &data[at + 8..at + 8 + length];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            let text = String::from_utf8_lossy(&raw[..end]).into_owned();
            match out.iter_mut().find(|(existing, _)| *existing == code) {
                Some((_, value)) => *value = text,
                None => out.push((code, text)),
            }
            at += 8 + length + (length & 1);
        }
    }
    Ok(out)
}

fn info_code(field: &str) -> Option<&'static [u8; 4]> {
    let field = if field == "year" { "date" } else { field };
    INFO_KEYS.iter().find(|(name, _)| *name == field).map(|(_, code)| *code)
}

fn build_info(entries: &[(Vec<u8>, String)]) -> Vec<u8> {
    let mut payload = b"INFO".to_vec();
    for (code, value) in entries {
        let mut raw = value.as_bytes().to_vec();
        raw.push(0);
        payload.extend_from_slice(code);
        payload.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        payload.extend_from_slice(&raw);
        if raw.len() & 1 != 0 {
            payload.push(0);
        }
    }
    let mut chunk = b"LIST".to_vec();
    chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&payload);
    if payload.len() & 1 != 0 {
        chunk.push(0);
    }
    chunk
}

fn rewrite_info(path: &str, request: &Request) -> Result<(), String> {
    let mut entries = read_info(path)?;
    let mut touched = false;
    for (field, value) in &request.fields {
        let Some(code) = info_code(field) else { continue };
        touched = true;
        match super::wanted(value) {
            Some(text) => match entries.iter_mut().find(|(existing, _)| existing == code) {
                Some((_, current)) => *current = text.to_string(),
                None => entries.push((code.to_vec(), text.to_string())),
            },
            None => entries.retain(|(existing, _)| existing != code),
        }
    }
    if !touched {
        // The reference adapter only rewrites the INFO chunk when a field it carries
        // changed; a picture edit leaves its position alone.
        return Ok(());
    }
    let (header, chunks) = parse_chunks(path)?;
    if &header[..4] != b"RIFF" {
        return Err(format!("{path}: not a RIFF/WAVE file"));
    }
    // Rebuild the chunk list, copying every non-INFO chunk byte for byte.
    let temp = format!("{path}.nova-tmp");
    {
        let mut source = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut out = std::fs::File::create(&temp).map_err(|e| e.to_string())?;
        out.write_all(b"RIFF").map_err(|e| e.to_string())?;
        out.write_all(&[0, 0, 0, 0]).map_err(|e| e.to_string())?;
        out.write_all(b"WAVE").map_err(|e| e.to_string())?;
        let mut buffer = vec![0u8; 1 << 20];
        for chunk in &chunks {
            if &chunk.id == b"LIST" {
                let mut probe = std::fs::File::open(path).map_err(|e| e.to_string())?;
                probe.seek(SeekFrom::Start(chunk.data_offset)).map_err(|e| e.to_string())?;
                let mut kind = [0u8; 4];
                if chunk.size >= 4 && probe.read_exact(&mut kind).is_ok() && &kind == b"INFO" {
                    continue;
                }
            }
            let mut remaining = chunk.span;
            source.seek(SeekFrom::Start(chunk.data_offset - 8)).map_err(|e| e.to_string())?;
            while remaining > 0 {
                let take = remaining.min(buffer.len() as u64);
                source.read_exact(&mut buffer[..take as usize]).map_err(|e| e.to_string())?;
                out.write_all(&buffer[..take as usize]).map_err(|e| e.to_string())?;
                remaining -= take;
            }
        }
        if !entries.is_empty() {
            out.write_all(&build_info(&entries)).map_err(|e| e.to_string())?;
        }
        out.flush().map_err(|e| e.to_string())?;
        let total = out.metadata().map_err(|e| e.to_string())?.len();
        out.seek(SeekFrom::Start(4)).map_err(|e| e.to_string())?;
        out.write_all(&((total - 8) as u32).to_le_bytes()).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&temp, path).map_err(|e| format!("cannot replace {path}: {e}"))?;
    Ok(())
}

pub fn write_wav(path: &str, request: &Request) -> Result<(), String> {
    let (_, chunks) = parse_chunks(path)?;
    let existing = id3_chunk(&chunks).cloned();
    write_id3_chunk(path, existing.as_ref(), request, false)?;
    rewrite_info(path, request)
}

pub fn write_aiff(path: &str, request: &Request) -> Result<(), String> {
    let (header, chunks) = parse_chunks(path)?;
    if &header[..4] != b"FORM" {
        return Err(format!("{path}: not an AIFF file"));
    }
    let existing = id3_chunk(&chunks).cloned();
    write_id3_chunk(path, existing.as_ref(), request, true)
}
