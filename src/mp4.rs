//! MP4 / iTunes metadata: the `moov/udta/meta/ilst` atom tree.
//!
//! The existing `ilst` is parsed into the items the reference tagger holds, the diff is
//! applied to that dictionary, and the items are written back in its "relevance" order
//! with a `free` atom for padding. Chunk offset tables (`stco`, `co64`, `tfhd`) are
//! fixed up when the tag moves before the audio.

use super::{rewrite_span, Picture, Request};
use std::io::{Read, Seek, SeekFrom, Write};

const FREEFORM_PREFIX: &str = "----:com.apple.iTunes:";
const TEXT_KEYS: [&str; 24] = [
    "\u{a9}nam", "\u{a9}alb", "\u{a9}ART", "aART", "\u{a9}wrt", "\u{a9}day", "\u{a9}cmt",
    "desc", "purd", "\u{a9}grp", "\u{a9}gen", "\u{a9}lyr", "catg", "keyw", "\u{a9}too",
    "cprt", "soal", "soaa", "soar", "sonm", "soco", "sosn", "tvsh", "purl",
];

#[derive(Clone)]
enum Value {
    Text(Vec<String>),
    Pair(Vec<(u16, u16)>),
    Int(Vec<i64>, usize),
    Bool(bool),
    Cover(Vec<(Vec<u8>, u32)>),
    Freeform(Vec<(Vec<u8>, u32, u32)>), // data, flags, version
}

struct Item {
    key: String,
    value: Option<Value>,
}

#[derive(Clone)]
struct AtomInfo {
    name: [u8; 4],
    offset: u64,
    length: u64,
    data_offset: u64,
    children: Vec<AtomInfo>,
}

fn name_of(data: &[u8]) -> String {
    data.iter().map(|&b| b as char).collect()
}

fn is_container(name: &[u8; 4]) -> bool {
    matches!(
        name,
        b"moov" | b"udta" | b"trak" | b"mdia" | b"meta" | b"ilst" | b"stbl" | b"minf"
            | b"moof" | b"traf"
    )
}

fn read_at(path: &str, offset: u64, length: u64) -> Result<Vec<u8>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    file.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    let mut data = vec![0u8; length as usize];
    file.read_exact(&mut data).map_err(|e| e.to_string())?;
    Ok(data)
}

/// Parse atoms out of a byte slice. Never called on `mdat`.
fn parse_atoms(data: &[u8], base: u64, depth: usize) -> Vec<AtomInfo> {
    let mut atoms = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let length = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as u64;
        let mut name = [0u8; 4];
        name.copy_from_slice(&data[at + 4..at + 8]);
        let mut header = 8u64;
        let length = if length == 1 {
            if at + 16 > data.len() {
                break;
            }
            header = 16;
            u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap())
        } else if length == 0 {
            (data.len() - at) as u64
        } else {
            length
        };
        if length < header || at as u64 + length > data.len() as u64 {
            break;
        }
        let data_offset = base + at as u64 + header;
        let mut children = Vec::new();
        if is_container(&name) && depth < 12 {
            let skip = if &name == b"meta" { 4 } else { 0 };
            let inner_start = at + header as usize + skip;
            let inner_end = at + length as usize;
            if inner_start <= inner_end {
                children = parse_atoms(&data[inner_start..inner_end], base + inner_start as u64, depth + 1);
            }
        }
        atoms.push(AtomInfo { name, offset: base + at as u64, length, data_offset, children });
        at += length as usize;
    }
    atoms
}

/// The top-level atoms, with `moov` read and parsed (its whole payload is small) and
/// every other atom skipped over without being read.
fn read_atoms(path: &str, size: u64) -> Result<Vec<AtomInfo>, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut atoms = Vec::new();
    let mut at = 0u64;
    while at + 8 <= size {
        file.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8]).map_err(|e| e.to_string())?;
        let mut length = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let mut name = [0u8; 4];
        name.copy_from_slice(&header[4..8]);
        let mut header_len = 8u64;
        if length == 1 {
            file.read_exact(&mut header[8..]).map_err(|e| e.to_string())?;
            header_len = 16;
            length = u64::from_be_bytes(header[8..16].try_into().unwrap());
        } else if length == 0 {
            length = size - at;
        }
        if length < header_len || at + length > size {
            break;
        }
        let mut children = Vec::new();
        if &name == b"moov" || &name == b"moof" {
            let body = read_at(path, at + header_len, length - header_len)?;
            children = parse_atoms(&body, at + header_len, 1);
        }
        atoms.push(AtomInfo { name, offset: at, length, data_offset: at + header_len, children });
        at += length;
    }
    Ok(atoms)
}

fn chain<'a>(atoms: &'a [AtomInfo], names: &[&[u8; 4]]) -> Vec<AtomInfo> {
    let mut found = Vec::new();
    let mut level: &[AtomInfo] = atoms;
    for name in names {
        let Some(atom) = level.iter().find(|atom| &atom.name == *name) else {
            return Vec::new();
        };
        found.push(atom.clone());
        level = &atom.children;
    }
    found
}

fn find<'a>(atoms: &'a [AtomInfo], names: &[&[u8; 4]]) -> Option<&'a AtomInfo> {
    chain(atoms, names).last().map(|_| {
        let mut level = atoms;
        let mut current = None;
        for name in names {
            current = level.iter().find(|atom| &atom.name == *name);
            level = &current.unwrap().children;
        }
        current.unwrap()
    })
}

// ----------------------------------------------------------- value parsing

struct DataAtom {
    flags: u32,
    data: Vec<u8>,
}

fn data_atoms(body: &[u8]) -> Option<Vec<DataAtom>> {
    let mut atoms = Vec::new();
    let mut at = 0usize;
    while at + 8 <= body.len() {
        let length = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        if length < 16 || at + length > body.len() || &body[at + 4..at + 8] != b"data" {
            return None;
        }
        atoms.push(DataAtom {
            flags: u32::from_be_bytes([body[at + 8], body[at + 9], body[at + 10], body[at + 11]]),
            data: body[at + 16..at + length].to_vec(),
        });
        at += length;
    }
    Some(atoms)
}

fn parse_text(body: &[u8], implicit: bool) -> Option<Value> {
    let mut values = Vec::new();
    for atom in data_atoms(body)? {
        let kind = atom.flags & 0x00ff_ffff;
        if implicit {
            if kind != 0 && kind != 1 {
                return None;
            }
        } else if kind != 1 {
            return None;
        }
        values.push(String::from_utf8(atom.data).ok()?);
    }
    Some(Value::Text(values))
}

fn parse_integer(body: &[u8], min_bytes: usize) -> Option<Value> {
    let mut values = Vec::new();
    for atom in data_atoms(body)? {
        if atom.flags >> 24 != 0 || !matches!(atom.flags & 0x00ff_ffff, 0 | 21) {
            return None;
        }
        let data = &atom.data;
        let value = match data.len() {
            1 => data[0] as i8 as i64,
            2 => i16::from_be_bytes([data[0], data[1]]) as i64,
            3 => (u32::from_be_bytes([0, data[0], data[1], data[2]]) >> 8) as i32 as i64,
            4 => i32::from_be_bytes([data[0], data[1], data[2], data[3]]) as i64,
            8 => i64::from_be_bytes(data.clone().try_into().unwrap()),
            _ => return None,
        };
        values.push(value);
    }
    Some(Value::Int(values, min_bytes))
}

fn parse_pair(body: &[u8]) -> Option<Value> {
    let mut pairs = Vec::new();
    for atom in data_atoms(body)? {
        if atom.data.len() < 4 {
            return None;
        }
        let track = u16::from_be_bytes([atom.data[2], atom.data[3]]);
        let total = if atom.data.len() >= 6 {
            u16::from_be_bytes([atom.data[4], atom.data[5]])
        } else {
            0
        };
        pairs.push((track, total));
    }
    Some(Value::Pair(pairs))
}

fn parse_bool(body: &[u8]) -> Option<Value> {
    let mut value = None;
    for atom in data_atoms(body)? {
        if atom.data.len() != 1 {
            return None;
        }
        value = Some(atom.data[0] != 0);
    }
    value.map(Value::Bool)
}

fn parse_cover(body: &[u8]) -> Option<Value> {
    let mut covers = Vec::new();
    let mut at = 0usize;
    while at + 8 <= body.len() {
        let length = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        if length < 16 || at + length > body.len() {
            return None;
        }
        match &body[at + 4..at + 8] {
            b"name" => {}
            b"data" => {
                let flags = u32::from_be_bytes([body[at + 8], body[at + 9], body[at + 10], body[at + 11]]);
                let format = if flags == 14 { 14 } else { 13 };
                covers.push((body[at + 16..at + length].to_vec(), format));
            }
            _ => return None,
        }
        at += length;
    }
    Some(Value::Cover(covers))
}

fn parse_freeform(body: &[u8]) -> Option<(Vec<u8>, Vec<u8>, Value)> {
    let mut at = 0usize;
    let mut mean = Vec::new();
    let mut name = Vec::new();
    let mut values = Vec::new();
    while at + 8 <= body.len() {
        let length = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        if length < 12 || at + length > body.len() {
            return None;
        }
        match &body[at + 4..at + 8] {
            b"mean" => mean = body[at + 12..at + length].to_vec(),
            b"name" => name = body[at + 12..at + length].to_vec(),
            b"data" => {
                let flags = u32::from_be_bytes([body[at + 8], body[at + 9], body[at + 10], body[at + 11]]);
                values.push((body[at + 16..at + length].to_vec(), flags & 0x00ff_ffff, flags >> 24));
            }
            _ => return None,
        }
        at += length;
    }
    Some((mean, name, Value::Freeform(values)))
}

fn parse_ilst(data: &[u8]) -> (Vec<Item>, Vec<Vec<u8>>) {
    let mut items: Vec<Item> = Vec::new();
    let mut failed: Vec<Vec<u8>> = Vec::new();
    let mut at = 0usize;
    while at + 8 <= data.len() {
        let length = u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) as usize;
        if length < 8 || at + length > data.len() {
            break;
        }
        let raw = data[at..at + length].to_vec();
        let name = name_of(&data[at + 4..at + 8]);
        let body = &data[at + 8..at + length];
        at += length;

        let parsed: Option<(String, Value)> = match name.as_str() {
            "----" => parse_freeform(body).map(|(mean, free_name, value)| {
                (format!("----:{}:{}", name_of(&mean), name_of(&free_name)), value)
            }),
            "gnre" => None, // the reference tagger cannot re-render it; kept raw
            "trkn" | "disk" => parse_pair(body).map(|value| (name.clone(), value)),
            "tmpo" | "plID" | "cnID" | "geID" | "atID" | "sfID" | "cmID" | "akID" | "tvsn"
            | "tves" | "\u{a9}mvi" | "\u{a9}mvc" | "shwm" | "stik" | "hdvd" | "rtng" => {
                let min_bytes = match name.as_str() {
                    "plID" => 8,
                    "akID" | "shwm" | "stik" | "hdvd" | "rtng" => 1,
                    "tmpo" | "\u{a9}mvi" | "\u{a9}mvc" => 2,
                    _ => 4,
                };
                parse_integer(body, min_bytes).map(|value| (name.clone(), value))
            }
            "cpil" | "pgap" | "pcst" => parse_bool(body).map(|value| (name.clone(), value)),
            "covr" => parse_cover(body).map(|value| (name.clone(), value)),
            _ => parse_text(body, TEXT_KEYS.contains(&name.as_str()))
                .map(|value| (name.clone(), value)),
        };
        let Some((key, value)) = parsed else {
            failed.push(raw);
            continue;
        };
        if let Some(existing) = items.iter_mut().find(|item| item.key == key) {
            if let (Some(Value::Text(a)), Value::Text(b)) = (existing.value.as_mut(), value.clone()) {
                a.extend(b);
                continue;
            }
            if let (Some(Value::Pair(a)), Value::Pair(b)) = (existing.value.as_mut(), value.clone()) {
                a.extend(b);
                continue;
            }
            if let (Some(Value::Int(a, _)), Value::Int(b, _)) = (existing.value.as_mut(), value.clone()) {
                a.extend(b);
                continue;
            }
            if let (Some(Value::Cover(a)), Value::Cover(b)) = (existing.value.as_mut(), value.clone()) {
                a.extend(b);
                continue;
            }
            if let (Some(Value::Freeform(a)), Value::Freeform(b)) = (existing.value.as_mut(), value.clone()) {
                a.extend(b);
                continue;
            }
        }
        items.push(Item { key, value: Some(value) });
    }
    (items, failed)
}

// ------------------------------------------------------------- repr / sort

fn py_str_repr(text: &str) -> String {
    let needs_double = text.contains('\'') && !text.contains('"');
    let quote = if needs_double { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn py_bytes_repr(data: &[u8]) -> String {
    let mut out = String::from("b'");
    for &b in data {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\'' => out.push_str("\\'"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push('\'');
    out
}

fn data_type_name(flags: u32) -> &'static str {
    match flags {
        0 => "IMPLICIT",
        1 => "UTF8",
        2 => "UTF16",
        13 => "JPEG",
        14 => "PNG",
        21 => "INTEGER",
        _ => "IMPLICIT",
    }
}

fn value_repr(value: &Value) -> String {
    let join = |items: Vec<String>| format!("[{}]", items.join(", "));
    match value {
        Value::Text(values) => join(values.iter().map(|v| py_str_repr(v)).collect()),
        Value::Pair(pairs) => join(pairs.iter().map(|(a, b)| format!("({a}, {b})")).collect()),
        Value::Int(values, _) => join(values.iter().map(|v| v.to_string()).collect()),
        Value::Bool(value) => (if *value { "True" } else { "False" }).to_string(),
        Value::Cover(covers) => join(
            covers
                .iter()
                .map(|(data, format)| {
                    format!(
                        "MP4Cover({}, <AtomDataType.{}: {}>)",
                        py_bytes_repr(data),
                        data_type_name(*format),
                        format
                    )
                })
                .collect(),
        ),
        Value::Freeform(values) => join(
            values
                .iter()
                .map(|(data, flags, _)| {
                    format!(
                        "MP4FreeForm({}, <AtomDataType.{}: {}>)",
                        py_bytes_repr(data),
                        data_type_name(*flags),
                        flags
                    )
                })
                .collect(),
        ),
    }
}

fn sort_key(key: &str, value: &Value) -> (usize, usize, String) {
    let order = [
        "\u{a9}nam", "\u{a9}ART", "\u{a9}wrt", "\u{a9}alb", "\u{a9}gen", "gnre", "trkn",
        "disk", "\u{a9}day", "cpil", "pgap", "pcst", "tmpo", "\u{a9}too", "----", "covr",
        "\u{a9}lyr",
    ];
    let name: String = key.chars().take(4).collect();
    let priority = order
        .iter()
        .position(|candidate| *candidate == name)
        .unwrap_or(order.len());
    let repr = value_repr(value);
    (priority, repr.chars().count(), repr)
}

// --------------------------------------------------------------- rendering

fn atom(name: &[u8], data: &[u8]) -> Vec<u8> {
    let size = data.len() + 8;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(data);
    out
}

fn render_data_atom(flags: u32, version: u32, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&((version << 24) | flags).to_be_bytes());
    body.extend_from_slice(&[0, 0, 0, 0]);
    body.extend_from_slice(data);
    atom(b"data", &body)
}

fn render_value(key: &str, value: &Value) -> Option<Vec<u8>> {
    let name: String = key.chars().take(4).collect();
    let body = match value {
        Value::Text(values) => values
            .iter()
            .map(|text| render_data_atom(1, 0, text.as_bytes()))
            .collect::<Vec<_>>()
            .concat(),
        Value::Pair(pairs) => {
            let mut data = Vec::new();
            for (track, total) in pairs {
                data.extend_from_slice(&[0u8, 0, 0, 0][..2]);
                data.extend_from_slice(&track.to_be_bytes());
                data.extend_from_slice(&total.to_be_bytes());
                if name != "disk" {
                    data.extend_from_slice(&[0u8, 0]);
                }
            }
            render_data_atom(0, 0, &data)
        }
        Value::Int(values, min_bytes) => {
            let mut data = Vec::new();
            for value in values {
                if *min_bytes <= 1 && (-128..=127).contains(value) {
                    data.push(*value as i8 as u8);
                } else if *min_bytes <= 2 && (-32768..=32767).contains(value) {
                    data.extend_from_slice(&(*value as i16).to_be_bytes());
                } else if *min_bytes <= 4 && (-(1i64 << 31)..(1i64 << 31)).contains(value) {
                    data.extend_from_slice(&(*value as i32).to_be_bytes());
                } else {
                    data.extend_from_slice(&value.to_be_bytes());
                }
            }
            render_data_atom(21, 0, &data)
        }
        Value::Bool(value) => render_data_atom(21, 0, &[u8::from(*value)]),
        Value::Cover(covers) => covers
            .iter()
            .map(|(data, format)| render_data_atom(*format, 0, data))
            .collect::<Vec<_>>()
            .concat(),
        Value::Freeform(values) => {
            let mut body = Vec::new();
            if !values.is_empty() {
                let rest = key.strip_prefix("----:")?;
                let (mean, free_name) = rest.split_once(':')?;
                let mean: Vec<u8> = mean.chars().map(|c| c as u32 as u8).collect();
                let free_name: Vec<u8> = free_name.chars().map(|c| c as u32 as u8).collect();
                let mut mean_data = vec![0u8; 4];
                mean_data.extend_from_slice(&mean);
                let mut name_data = vec![0u8; 4];
                name_data.extend_from_slice(&free_name);
                body.extend_from_slice(&atom(b"mean", &mean_data));
                body.extend_from_slice(&atom(b"name", &name_data));
            }
            for (data, flags, version) in values {
                body.extend_from_slice(&render_data_atom(*flags, *version, data));
            }
            body
        }
    };
    let name_bytes: Vec<u8> = name.chars().map(|c| c as u32 as u8).collect();
    if name_bytes.len() != 4 {
        return None;
    }
    Some(atom(&name_bytes, &body))
}

// ------------------------------------------------------------------ apply

fn text_atom_for(field: &str) -> Option<&'static str> {
    Some(match field {
        "title" => "\u{a9}nam",
        "artist" => "\u{a9}ART",
        "album" => "\u{a9}alb",
        "album_artist" => "aART",
        "date" | "year" => "\u{a9}day",
        "genre" => "\u{a9}gen",
        "composer" => "\u{a9}wrt",
        "comment" => "\u{a9}cmt",
        "lyrics" => "\u{a9}lyr",
        "label" => "\u{a9}pub",
        _ => return None,
    })
}

fn as_int(value: &str) -> Option<i64> {
    let parsed: f64 = value.parse().ok()?;
    if !parsed.is_finite() {
        return None;
    }
    // Python's round(): halves to the nearest even.
    let floor = parsed.floor();
    let diff = parsed - floor;
    if (diff - 0.5).abs() < 1e-9 {
        let n = floor as i64;
        Some(if n % 2 == 0 { n } else { n + 1 })
    } else {
        Some(parsed.round() as i64)
    }
}

fn first_pair(items: &[Item], key: &str) -> (String, String) {
    let pair = items.iter().find(|item| item.key == key).and_then(|item| {
        if let Some(Value::Pair(pairs)) = &item.value {
            pairs.first().copied()
        } else {
            None
        }
    });
    match pair {
        Some((number, total)) => (
            if number != 0 { number.to_string() } else { String::new() },
            if total != 0 { total.to_string() } else { String::new() },
        ),
        None => (String::new(), String::new()),
    }
}

fn set_item(items: &mut Vec<Item>, key: &str, value: Option<Value>) {
    items.retain(|item| item.key != key);
    if let Some(value) = value {
        items.push(Item { key: key.to_string(), value: Some(value) });
    }
}

fn apply_pair(items: &mut Vec<Item>, key: &str, edit_number: bool, value: Option<&str>) {
    let (mut number, mut total) = first_pair(items, key);
    if edit_number {
        number = value.unwrap_or("").to_string();
    } else {
        total = value.unwrap_or("").to_string();
    }
    if number.is_empty() && total.is_empty() {
        items.retain(|item| item.key != key);
        return;
    }
    let number = number.parse::<u16>().unwrap_or(0);
    let total = total.parse::<u16>().unwrap_or(0);
    set_item(items, key, Some(Value::Pair(vec![(number, total)])));
}

fn apply(items: &mut Vec<Item>, request: &Request) {
    for (field, value) in &request.fields {
        let value = super::wanted(value);
        if field == "track_number" || field == "track_total" {
            apply_pair(items, "trkn", field == "track_number", value);
            continue;
        }
        if field == "disc_number" || field == "disc_total" {
            apply_pair(items, "disk", field == "disc_number", value);
            continue;
        }
        if field == "bpm" {
            match value.and_then(as_int) {
                Some(bpm) => set_item(items, "tmpo", Some(Value::Int(vec![bpm], 2))),
                None => items.retain(|item| item.key != "tmpo"),
            }
            continue;
        }
        if field == "compilation" {
            match value {
                Some(text) if !matches!(text, "0" | "false" | "False") => {
                    set_item(items, "cpil", Some(Value::Bool(true)))
                }
                Some(_) => set_item(items, "cpil", Some(Value::Bool(false))),
                None => items.retain(|item| item.key != "cpil"),
            }
            continue;
        }
        if let Some(atom) = text_atom_for(field) {
            set_item(items, atom, value.map(|text| Value::Text(vec![text.to_string()])));
            continue;
        }
        let key = format!("{FREEFORM_PREFIX}{}", field.to_uppercase());
        set_item(
            items,
            &key,
            value.map(|text| Value::Freeform(vec![(text.as_bytes().to_vec(), 1, 0)])),
        );
    }
    for (name, value) in &request.custom {
        let key = format!("{FREEFORM_PREFIX}{name}");
        set_item(
            items,
            &key,
            super::wanted(value).map(|text| Value::Freeform(vec![(text.as_bytes().to_vec(), 1, 0)])),
        );
    }
    if request.touches_pictures() {
        items.retain(|item| item.key != "covr");
        if let Some(pictures) = &request.pictures {
            if !pictures.is_empty() {
                let covers = pictures
                    .iter()
                    .map(|picture: &Picture| {
                        let format = if picture.mime.eq_ignore_ascii_case("image/png") {
                            14
                        } else {
                            13
                        };
                        (picture.data.clone(), format)
                    })
                    .collect();
                items.push(Item { key: "covr".to_string(), value: Some(Value::Cover(covers)) });
            }
        }
    }
}

// -------------------------------------------------------------- save mechanics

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

fn update_parents(path: &str, atoms: &[AtomInfo], delta: i64) -> Result<(), String> {
    if delta == 0 {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    for atom in atoms {
        let mut size = [0u8; 8];
        file.seek(SeekFrom::Start(atom.offset)).map_err(|e| e.to_string())?;
        file.read_exact(&mut size[..4]).map_err(|e| e.to_string())?;
        let size32 = u32::from_be_bytes([size[0], size[1], size[2], size[3]]);
        if size32 == 1 {
            file.read_exact(&mut size[4..]).map_err(|e| e.to_string())?;
            let full = u64::from_be_bytes(size) as i64 + delta;
            file.seek(SeekFrom::Start(atom.offset + 8)).map_err(|e| e.to_string())?;
            file.write_all(&(full as u64).to_be_bytes()).map_err(|e| e.to_string())?;
        } else {
            let full = size32 as i64 + delta;
            file.seek(SeekFrom::Start(atom.offset)).map_err(|e| e.to_string())?;
            file.write_all(&(full as u32).to_be_bytes()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn contains<'a>(atoms: &'a [AtomInfo], name: &[u8; 4]) -> Vec<&'a AtomInfo> {
    let mut found = Vec::new();
    for atom in atoms {
        if &atom.name == name {
            found.push(atom);
        }
        found.extend(contains(&atom.children, name));
    }
    found
}

fn update_offsets(path: &str, atoms: &[AtomInfo], delta: i64, offset: u64) -> Result<(), String> {
    if delta == 0 {
        return Ok(());
    }
    let moov: Vec<AtomInfo> = atoms.iter().filter(|atom| &atom.name == b"moov").cloned().collect();
    for name in [b"stco", b"co64"] {
        for atom in contains(&moov, name) {
            let mut atom_offset = atom.offset;
            if atom_offset > offset {
                atom_offset = (atom_offset as i64 + delta) as u64;
            }
            let data = read_at(path, atom_offset + 12, atom.length - 12)?;
            if data.len() < 4 {
                continue;
            }
            let count = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
            let width = if name == b"stco" { 4 } else { 8 };
            let mut out = Vec::new();
            out.extend_from_slice(&data[..4]);
            for index in 0..count {
                let start = 4 + index * width;
                if start + width > data.len() {
                    break;
                }
                let value = if width == 4 {
                    u32::from_be_bytes([data[start], data[start + 1], data[start + 2], data[start + 3]]) as u64
                } else {
                    u64::from_be_bytes(data[start..start + 8].try_into().unwrap())
                };
                let value = if value > offset { (value as i64 + delta) as u64 } else { value };
                if width == 4 {
                    out.extend_from_slice(&(value as u32).to_be_bytes());
                } else {
                    out.extend_from_slice(&value.to_be_bytes());
                }
            }
            let mut file = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| e.to_string())?;
            file.seek(SeekFrom::Start(atom_offset + 16)).map_err(|e| e.to_string())?;
            file.write_all(&out[4..]).map_err(|e| e.to_string())?;
        }
    }
    let moof: Vec<AtomInfo> = atoms.iter().filter(|atom| &atom.name == b"moof").cloned().collect();
    for atom in contains(&moof, b"tfhd") {
        let mut atom_offset = atom.offset;
        if atom_offset > offset {
            atom_offset = (atom_offset as i64 + delta) as u64;
        }
        let data = read_at(path, atom_offset + 8, atom.length - 8)?;
        if data.len() < 16 {
            continue;
        }
        let flags = (data[1] as u32) << 16 | (data[2] as u32) << 8 | data[3] as u32;
        if flags & 1 == 0 {
            continue;
        }
        let value = u64::from_be_bytes(data[8..16].try_into().unwrap());
        let value = if value > offset { (value as i64 + delta) as u64 } else { value };
        let mut file = std::fs::OpenOptions::new().write(true).open(path).map_err(|e| e.to_string())?;
        file.seek(SeekFrom::Start(atom_offset + 16)).map_err(|e| e.to_string())?;
        file.write_all(&value.to_be_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn write(path: &str, request: &Request) -> Result<(), String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let atoms = read_atoms(path, size)?;

    let ilst_path: [&[u8; 4]; 4] = [b"moov", b"udta", b"meta", b"ilst"];
    let ilst = find(&atoms, &ilst_path).cloned();
    let mut items: Vec<Item> = Vec::new();
    let mut failed: Vec<Vec<u8>> = Vec::new();
    if let Some(ilst) = &ilst {
        let data = read_at(path, ilst.data_offset, ilst.length - (ilst.data_offset - ilst.offset))?;
        (items, failed) = parse_ilst(&data);
    }
    apply(&mut items, request);

    let mut rendered: Vec<(usize, Vec<u8>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(value) = &item.value {
            if let Some(bytes) = render_value(&item.key, value) {
                rendered.push((index, bytes));
            }
        }
    }
    let keys: Vec<(usize, String, Value)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| item.value.clone().map(|value| (index, item.key.clone(), value)))
        .collect();
    let sort_of = |index: usize| -> (usize, usize, String) {
        let (_, key, value) = keys.iter().find(|(i, _, _)| *i == index).unwrap();
        sort_key(key, value)
    };
    rendered.sort_by(|a, b| sort_of(a.0).cmp(&sort_of(b.0)));
    for raw in &failed {
        let mut name = [0u8; 4];
        if raw.len() >= 8 {
            name.copy_from_slice(&raw[4..8]);
        }
        if !items.iter().any(|item| item.key == name_of(&name)) {
            rendered.push((usize::MAX, raw.clone()));
        }
    }
    let mut ilst_body = Vec::new();
    for (_, bytes) in &rendered {
        ilst_body.extend_from_slice(bytes);
    }
    let ilst_atom = atom(b"ilst", &ilst_body);

    if let Some(ilst) = &ilst {
        save_existing(path, &atoms, ilst, &ilst_atom, size)?;
    } else {
        save_new(path, &atoms, &ilst_atom, size)?;
    }
    Ok(())
}

fn save_existing(
    path: &str,
    atoms: &[AtomInfo],
    ilst: &AtomInfo,
    ilst_atom: &[u8],
    size: u64,
) -> Result<(), String> {
    let meta = find(atoms, &[b"moov", b"udta", b"meta"]).ok_or("no meta atom")?;
    let index = meta
        .children
        .iter()
        .position(|child| child.offset == ilst.offset)
        .ok_or("no ilst atom")?;
    let (mut offset, mut length) = (ilst.offset, ilst.length);
    if index > 0 && &meta.children[index - 1].name == b"free" {
        let free = &meta.children[index - 1];
        offset = free.offset;
        length += free.length;
    } else if index + 1 < meta.children.len() && &meta.children[index + 1].name == b"free" {
        length += meta.children[index + 1].length;
    }
    let content_size = size.saturating_sub(offset + length) as usize;
    let padding_size = length as i64 - (ilst_atom.len() as i64 + 8);
    let padding = default_padding(padding_size, content_size);
    let mut data = ilst_atom.to_vec();
    data.extend_from_slice(&atom(b"free", &vec![0u8; padding]));
    let delta = data.len() as i64 - length as i64;
    rewrite_span(path, offset, length, &data)?;
    let parents = chain(atoms, &[b"moov", b"udta", b"meta"]);
    update_parents(path, &parents, delta)?;
    update_offsets(path, atoms, delta, offset)?;
    Ok(())
}

fn save_new(path: &str, atoms: &[AtomInfo], ilst_atom: &[u8], size: u64) -> Result<(), String> {
    let mut hdlr_payload = vec![0u8; 8];
    hdlr_payload.extend_from_slice(b"mdirappl");
    hdlr_payload.extend_from_slice(&[0u8; 9]);
    let hdlr = atom(b"hdlr", &hdlr_payload);
    let mut meta_data = vec![0u8; 4];
    meta_data.extend_from_slice(&hdlr);
    meta_data.extend_from_slice(ilst_atom);

    let udta = find(atoms, &[b"moov", b"udta"]).cloned();
    let (parents, offset) = match &udta {
        Some(udta) => (chain(atoms, &[b"moov", b"udta"]), udta.data_offset),
        None => (chain(atoms, &[b"moov"]), find(atoms, &[b"moov"]).ok_or("no moov atom")?.data_offset),
    };
    let content_size = size.saturating_sub(offset) as usize;
    let padding_size = -(meta_data.len() as i64);
    let padding = default_padding(padding_size, content_size);
    let mut meta_body = meta_data;
    meta_body.extend_from_slice(&atom(b"free", &vec![0u8; padding]));
    let meta_atom = atom(b"meta", &meta_body);
    let data = if udta.is_some() {
        meta_atom
    } else {
        atom(b"udta", &meta_atom)
    };
    rewrite_span(path, offset, 0, &data)?;
    update_parents(path, &parents, data.len() as i64)?;
    update_offsets(path, atoms, data.len() as i64, offset)?;
    Ok(())
}
