//! FLAC metadata blocks: Vorbis comments and pictures, with the padding block the
//! reference writer always leaves last.

use super::vorbis;
use super::{rewrite_span, Picture, Request};
use std::io::{Read, Seek, SeekFrom};

const BLOCK_PADDING: u8 = 1;
const BLOCK_VORBIS_COMMENT: u8 = 4;
const BLOCK_PICTURE: u8 = 6;

const DEFAULT_PADDING: usize = 4096;

struct Block {
    code: u8,
    body: Vec<u8>,
}

pub(crate) fn picture_block(picture: &Picture) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(picture.kind as u32).to_be_bytes());
    let mime = picture.mime.as_bytes();
    out.extend_from_slice(&(mime.len() as u32).to_be_bytes());
    out.extend_from_slice(mime);
    let description = picture.description.as_bytes();
    out.extend_from_slice(&(description.len() as u32).to_be_bytes());
    out.extend_from_slice(description);
    out.extend_from_slice(&[0u8; 16]); // width, height, depth, colours
    out.extend_from_slice(&(picture.data.len() as u32).to_be_bytes());
    out.extend_from_slice(&picture.data);
    out
}

fn block_header(code: u8, length: usize, last: bool) -> [u8; 4] {
    let flags = if last { 0x80 } else { 0 };
    [
        code | flags,
        ((length >> 16) & 0xff) as u8,
        ((length >> 8) & 0xff) as u8,
        (length & 0xff) as u8,
    ]
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut head = [0u8; 10];
    let read = file.read(&mut head).map_err(|e| e.to_string())?;
    let mut prefix = 0u64;
    if read >= 10 && &head[..3] == b"ID3" {
        let id3 = 10 + super::id3_size(&head[6..10]);
        if id3 as u64 > size {
            return Err(format!("{path}: truncated ID3 prefix"));
        }
        prefix = id3 as u64;
        file.seek(SeekFrom::Start(prefix)).map_err(|e| e.to_string())?;
    } else {
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    }
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|_| format!("{path}: not a FLAC file"))?;
    if &magic != b"fLaC" {
        return Err(format!("{path}: not a FLAC file"));
    }
    let metadata_start = prefix + 4;

    let mut blocks: Vec<Block> = Vec::new();
    loop {
        let mut header = [0u8; 4];
        if file.read_exact(&mut header).is_err() {
            break;
        }
        let last = header[0] & 0x80 != 0;
        let code = header[0] & 0x7f;
        let length = ((header[1] as usize) << 16) | ((header[2] as usize) << 8) | header[3] as usize;
        let mut body = vec![0u8; length];
        if file.read_exact(&mut body).is_err() {
            return Err(format!("{path}: truncated FLAC metadata block"));
        }
        blocks.push(Block { code, body });
        if last {
            break;
        }
    }
    let audio_offset = file.stream_position().map_err(|e| e.to_string())?;
    let available = audio_offset - metadata_start;

    // Vorbis comments: edit the existing block in place, or add one at the end.
    let comment_at = blocks.iter().position(|b| b.code == BLOCK_VORBIS_COMMENT);
    let (mut vendor, mut comments) = match comment_at {
        Some(at) => {
            let (vendor, comments, _) = vorbis::parse(&blocks[at].body, 0);
            (vendor, comments)
        }
        None => ("Nova".to_string(), Vec::new()),
    };
    for (field, value) in &request.fields {
        vorbis::set(&mut comments, &vorbis::field_key(field), super::wanted(value));
    }
    for (name, value) in &request.custom {
        vorbis::set(&mut comments, &name.to_uppercase(), super::wanted(value));
    }
    let comment_body = vorbis::render(&vendor, &comments);
    match comment_at {
        Some(at) => blocks[at].body = comment_body,
        None => blocks.push(Block { code: BLOCK_VORBIS_COMMENT, body: comment_body }),
    }
    let _ = &mut vendor;

    if request.touches_pictures() {
        blocks.retain(|block| block.code != BLOCK_PICTURE);
        if let Some(pictures) = &request.pictures {
            for picture in pictures {
                blocks.push(Block { code: BLOCK_PICTURE, body: picture_block(picture) });
            }
        }
    }

    // Everything but padding is written in order, then one padding block last.
    let mut rendered = Vec::new();
    for block in blocks.iter().filter(|block| block.code != BLOCK_PADDING) {
        rendered.extend_from_slice(&block_header(block.code, block.body.len(), false));
        rendered.extend_from_slice(&block.body);
    }
    // FLAC's save takes a fixed padding, unlike ID3's "reuse what is there" rule.
    let padding = request.padding.unwrap_or(DEFAULT_PADDING).min(0xFF_FFFF);
    rendered.extend_from_slice(&block_header(BLOCK_PADDING, padding, true));
    rendered.resize(rendered.len() + padding, 0);

    rewrite_span(path, metadata_start, available, &rendered)
}
