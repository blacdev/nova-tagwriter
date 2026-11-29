//! Ogg Vorbis / Opus comments: the comment packet is rebuilt and the header pages are
//! laid out again, then the audio pages are copied (renumbered when the page count
//! changed), exactly as the reference writer does.

use super::vorbis;
use super::{rewrite_span, Request};
use std::io::Read;

const VORBIS_MARKER: &[u8] = b"\x03vorbis";
const OPUS_MARKER: &[u8] = b"OpusTags";

struct Page {
    version: u8,
    flags: u8,
    position: i64,
    serial: u32,
    sequence: u32,
    packets: Vec<Vec<u8>>,
    complete: bool,
    offset: u64,
}

impl Page {
    fn new() -> Page {
        Page {
            version: 0,
            flags: 0,
            position: 0,
            serial: 0,
            sequence: 0,
            packets: Vec::new(),
            complete: true,
            offset: 0,
        }
    }

    fn continued(&self) -> bool {
        self.flags & 1 != 0
    }

    fn set_continued(&mut self, value: bool) {
        if value {
            self.flags |= 1;
        } else {
            self.flags &= !1;
        }
    }

    fn first(&self) -> bool {
        self.flags & 2 != 0
    }

    fn set_first(&mut self, value: bool) {
        if value {
            self.flags |= 2;
        } else {
            self.flags &= !2;
        }
    }

    fn last(&self) -> bool {
        self.flags & 4 != 0
    }

    fn set_last(&mut self, value: bool) {
        if value {
            self.flags |= 4;
        } else {
            self.flags &= !4;
        }
    }

    /// Total page size in bytes, as the reference tagger computes it.
    fn size(&self) -> u64 {
        let mut size = 27u64;
        for packet in &self.packets {
            size += (packet.len() / 255 + 1) as u64;
        }
        if !self.complete && self.packets.last().map(|p| p.len() % 255 == 0).unwrap_or(false) {
            size -= 1;
        }
        size += self.packets.iter().map(|p| p.len() as u64).sum::<u64>();
        size
    }

    fn write(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(self.version);
        out.push(self.flags);
        out.extend_from_slice(&self.position.to_le_bytes());
        out.extend_from_slice(&self.serial.to_le_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        let mut lacing = Vec::new();
        for packet in &self.packets {
            let (quot, rem) = (packet.len() / 255, packet.len() % 255);
            lacing.extend(std::iter::repeat_n(255u8, quot));
            lacing.push(rem as u8);
        }
        if !self.complete && lacing.last() == Some(&0) {
            lacing.pop();
        }
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        for packet in &self.packets {
            out.extend_from_slice(packet);
        }
        let crc = ogg_crc(&out);
        out[22..26].copy_from_slice(&crc.to_le_bytes());
        out
    }
}

/// The Ogg page CRC: polynomial 0x04C11DB7, no reflection, zero initial value.
fn ogg_crc(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (index, entry) in table.iter_mut().enumerate() {
        let mut value = (index as u32) << 24;
        for _ in 0..8 {
            value = if value & 0x8000_0000 != 0 {
                (value << 1) ^ 0x04C1_1DB7
            } else {
                value << 1
            };
        }
        *entry = value;
    }
    let mut crc = 0u32;
    for &byte in data {
        crc = (crc << 8) ^ table[(((crc >> 24) & 0xff) as u8 ^ byte) as usize];
    }
    crc
}

fn read_page(file: &mut std::fs::File, offset: u64) -> std::io::Result<Option<Page>> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(offset))?;
    let mut header = [0u8; 27];
    match file.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    if &header[..4] != b"OggS" {
        return Ok(None);
    }
    let mut page = Page::new();
    page.version = header[4];
    page.flags = header[5];
    page.position = i64::from_le_bytes(header[6..14].try_into().unwrap());
    page.serial = u32::from_le_bytes(header[14..18].try_into().unwrap());
    page.sequence = u32::from_le_bytes(header[18..22].try_into().unwrap());
    page.offset = offset;
    let segments = header[26] as usize;
    let mut lacing = vec![0u8; segments];
    file.read_exact(&mut lacing)?;
    let mut lengths = Vec::new();
    let mut total = 0usize;
    for &value in &lacing {
        total += value as usize;
        if value < 255 {
            lengths.push(total);
            total = 0;
        }
    }
    if total > 0 {
        lengths.push(total);
        page.complete = false;
    }
    for length in lengths {
        let mut packet = vec![0u8; length];
        file.read_exact(&mut packet)?;
        page.packets.push(packet);
    }
    Ok(Some(page))
}

fn to_packets(pages: &[Page]) -> Vec<Vec<u8>> {
    let mut packets: Vec<Vec<u8>> = Vec::new();
    for (index, page) in pages.iter().enumerate() {
        if page.packets.is_empty() {
            continue;
        }
        if page.continued() {
            if index == 0 {
                packets.push(Vec::new());
            }
            if let Some(last) = packets.last_mut() {
                last.extend_from_slice(&page.packets[0]);
            }
        } else {
            packets.push(page.packets[0].clone());
        }
        for packet in &page.packets[1..] {
            packets.push(packet.clone());
        }
    }
    packets
}

fn from_packets(packets: &[Vec<u8>], sequence: u32) -> Vec<Page> {
    const DEFAULT_SIZE: usize = 4096;
    const WIGGLE: usize = 2048;
    let chunk = (DEFAULT_SIZE / 255) * 255;
    let mut pages: Vec<Page> = Vec::new();
    let mut page = Page::new();
    page.sequence = sequence;
    for packet in packets {
        let mut packet = packet.clone();
        page.packets.push(Vec::new());
        while !packet.is_empty() {
            let take = packet.len().min(chunk);
            let data: Vec<u8> = packet.drain(..take).collect();
            if page.size() < DEFAULT_SIZE as u64 && page.packets.len() < 255 {
                page.packets.last_mut().unwrap().extend_from_slice(&data);
            } else {
                if !page.packets.last().unwrap().is_empty() {
                    page.complete = false;
                    if page.packets.len() == 1 {
                        page.position = -1;
                    }
                } else {
                    page.packets.pop();
                }
                pages.push(page);
                page = Page::new();
                page.set_continued(!pages.last().unwrap().complete);
                page.sequence = pages.last().unwrap().sequence + 1;
                page.packets.push(data);
            }
            if packet.len() < WIGGLE {
                page.packets.last_mut().unwrap().extend_from_slice(&packet);
                packet.clear();
            }
        }
    }
    if !page.packets.is_empty() {
        pages.push(page);
    }
    pages
}

fn try_preserve(packets: &[Vec<u8>], old_pages: &[Page]) -> Vec<Page> {
    let old_packets = to_packets(old_pages);
    if packets.iter().map(|p| p.len()).ne(old_packets.iter().map(|p| p.len())) {
        return from_packets(packets, old_pages[0].sequence);
    }
    let mut data: Vec<u8> = packets.concat();
    let mut pages = Vec::new();
    for old in old_pages {
        let mut page = Page::new();
        page.sequence = old.sequence;
        page.complete = old.complete;
        page.set_continued(old.continued());
        page.position = old.position;
        for packet in &old.packets {
            let take = packet.len().min(data.len());
            page.packets.push(data[..take].to_vec());
            data.drain(..take);
        }
        pages.push(page);
    }
    pages
}

fn default_padding(padding: i64, size: usize) -> usize {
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

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let file_size = file.metadata().map_err(|e| e.to_string())?.len();
    let is_opus = matches!(
        std::path::Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .as_deref(),
        Some("opus")
    );
    let marker = if is_opus { OPUS_MARKER } else { VORBIS_MARKER };

    let mut offset = 0u64;
    let mut old_pages: Vec<Page> = Vec::new();
    loop {
        let page = read_page(&mut file, offset).map_err(|e| e.to_string())?;
        let Some(page) = page else {
            return Err(format!("{path}: no {marker:?} comment packet found"));
        };
        offset += page.size();
        if page.packets.first().map(|p| p.starts_with(marker)).unwrap_or(false) {
            old_pages.push(page);
            break;
        }
    }
    while old_pages
        .last()
        .map(|page| !(page.complete || page.packets.len() > 1))
        .unwrap_or(false)
    {
        let page = read_page(&mut file, offset).map_err(|e| e.to_string())?;
        let Some(page) = page else {
            return Err(format!("{path}: truncated Ogg comment packet"));
        };
        offset += page.size();
        if page.serial == old_pages[0].serial {
            old_pages.push(page);
        }
    }
    let packets = to_packets(&old_pages);
    if packets.is_empty() {
        return Err(format!("{path}: empty Ogg comment packet"));
    }

    let body = &packets[0];
    let (vendor, mut comments, used) = vorbis::parse(body, marker.len());
    let pad_data = if is_opus {
        let flag = body.get(used).copied().unwrap_or(0);
        if flag & 1 != 0 {
            body[used..].to_vec()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    for (field, value) in &request.fields {
        vorbis::set(&mut comments, &vorbis::field_key(field), super::wanted(value));
    }
    for (name, value) in &request.custom {
        vorbis::set(&mut comments, &name.to_uppercase(), super::wanted(value));
    }
    // Ogg keeps artwork as base64 in a comment; FLAC has picture blocks.
    if request.touches_pictures() {
        comments.retain(|comment| !comment.key.eq_ignore_ascii_case("metadata_block_picture"));
        if let Some(pictures) = &request.pictures {
            for picture in pictures {
                comments.push(vorbis::Comment {
                    key: "metadata_block_picture".to_string(),
                    value: base64(&super::flac::picture_block(picture)),
                });
            }
        }
    }
    let mut data = Vec::new();
    data.extend_from_slice(marker);
    data.extend_from_slice(&vorbis::render(&vendor, &comments));
    if !is_opus {
        data.push(1); // the Vorbis framing bit
    }

    let new_packet = if !pad_data.is_empty() {
        let mut packet = data;
        packet.extend_from_slice(&pad_data);
        packet
    } else {
        let content_size = file_size.saturating_sub(packets[0].len() as u64) as usize;
        let padding = default_padding(packets[0].len() as i64 - data.len() as i64, content_size);
        data.resize(data.len() + padding, 0);
        data
    };

    let mut new_packets = packets.clone();
    new_packets[0] = new_packet;
    let mut new_pages = try_preserve(&new_packets, &old_pages);
    let first_sequence = old_pages[0].sequence;
    for (index, page) in new_pages.iter_mut().enumerate() {
        page.sequence = first_sequence + index as u32;
        page.serial = old_pages[0].serial;
    }
    if let (Some(first), Some(old_first)) = (new_pages.first_mut(), old_pages.first()) {
        first.set_first(old_first.first());
        first.set_last(old_first.last());
        first.set_continued(old_first.continued());
    }
    if let (Some(last), Some(old_last)) = (new_pages.last_mut(), old_pages.last()) {
        last.set_first(old_last.first());
        last.set_last(old_last.last());
        last.complete = old_last.complete;
        if !last.complete && last.packets.len() == 1 {
            last.position = -1;
        }
    }
    let old_span_start = old_pages[0].offset;
    let old_span: u64 = old_pages.iter().map(|page| page.size()).sum();
    let mut new_bytes = Vec::new();
    for page in &new_pages {
        new_bytes.extend_from_slice(&page.write());
    }
    let new_end = old_span_start + new_bytes.len() as u64;
    rewrite_span(path, old_span_start, old_span, &new_bytes)?;

    if new_pages.len() != old_pages.len() {
        let serial = old_pages[0].serial;
        let mut sequence = new_pages.last().unwrap().sequence + 1;
        let mut at = new_end;
        let total = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
        let mut writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        while at < total {
            let Some(page) = read_page(&mut writer, at).map_err(|e| e.to_string())? else {
                break;
            };
            let size = page.size();
            if page.serial == serial {
                let mut page = page;
                page.sequence = sequence;
                sequence += 1;
                let bytes = page.write();
                use std::io::{Seek, SeekFrom, Write};
                writer.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
                writer.write_all(&bytes).map_err(|e| e.to_string())?;
            }
            at += size;
        }
    }
    Ok(())
}
