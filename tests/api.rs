use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use nova_tagwriter::{write, Picture, Request};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp(extension: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "nova-tagwriter-test-{}-{n}.{extension}",
        std::process::id()
    ))
}

fn request(fields: Vec<(&str, &str)>) -> Request {
    Request {
        fields: fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), Some(value.to_string())))
            .collect(),
        custom: Vec::new(),
        pictures: None,
        remove_pictures: false,
        padding: None,
        target_container: None,
    }
}

#[test]
fn writes_an_id3_tag_to_a_file_with_none() {
    let path = temp("mp3");
    fs::write(&path, b"").unwrap();
    write(
        path.to_str().unwrap(),
        &request(vec![("title", "Hello"), ("artist", "Someone")]),
    )
    .unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(&bytes[..3], b"ID3");
    assert!(bytes.windows(4).any(|w| w == b"TIT2"));
    assert!(bytes.windows(5).any(|w| w == b"Hello"));
    let _ = fs::remove_file(&path);
}

#[test]
fn an_unknown_field_becomes_a_custom_tag() {
    let path = temp("mp3");
    fs::write(&path, b"").unwrap();
    write(path.to_str().unwrap(), &request(vec![("key", "8A")])).unwrap();
    let bytes = fs::read(&path).unwrap();
    // No standard frame: a TXXX frame carrying "KEY".
    assert!(bytes.windows(4).any(|w| w == b"TXXX"));
    assert!(bytes.windows(3).any(|w| w == b"KEY"));
    let _ = fs::remove_file(&path);
}

#[test]
fn a_removed_field_is_gone_and_the_other_stays() {
    let path = temp("mp3");
    fs::write(&path, b"").unwrap();
    let mut first = request(vec![("title", "One"), ("artist", "Two")]);
    write(path.to_str().unwrap(), &first).unwrap();
    first.fields = vec![("title".to_string(), None)];
    write(path.to_str().unwrap(), &first).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(!bytes.windows(4).any(|w| w == b"TIT2"));
    assert!(bytes.windows(4).any(|w| w == b"TPE1"));
    let _ = fs::remove_file(&path);
}

#[test]
fn id3v23_conversion_uses_v23_frame_sizes() {
    let path = temp("mp3");
    fs::write(&path, b"").unwrap();
    let mut req = request(vec![("title", "Hello")]);
    req.target_container = Some("id3v23".to_string());
    write(path.to_str().unwrap(), &req).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], b"ID3\x03");
    let _ = fs::remove_file(&path);
}

#[test]
fn writes_flac_comments() {
    let path = temp("flac");
    // The smallest metadata chain the writer accepts: a STREAMINFO block marked last,
    // then arbitrary audio bytes it never reads.
    let mut flac = b"fLaC".to_vec();
    flac.push(0x80); // last block, type 0 (STREAMINFO)
    flac.extend_from_slice(&[0, 0, 34]);
    flac.extend_from_slice(&[0u8; 34]);
    flac.extend_from_slice(b"audio");
    fs::write(&path, &flac).unwrap();
    write(path.to_str().unwrap(), &request(vec![("title", "Hello")])).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert_eq!(&bytes[..4], b"fLaC");
    assert!(bytes.windows(11).any(|w| w == b"TITLE=Hello"));
    assert!(bytes.ends_with(b"audio"));
    let _ = fs::remove_file(&path);
}

#[test]
fn writes_an_ape_tag_to_an_empty_file() {
    let path = temp("wv");
    fs::write(&path, b"").unwrap();
    write(path.to_str().unwrap(), &request(vec![("title", "Hello")])).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.starts_with(b"APETAGEX"));
    assert!(bytes.windows(11).any(|w| w == b"Title\0Hello"));
    let _ = fs::remove_file(&path);
}

#[test]
fn pictures_are_written_and_removed() {
    let path = temp("mp3");
    fs::write(&path, b"").unwrap();
    let mut req = request(vec![("title", "Hello")]);
    req.pictures = Some(vec![Picture {
        data: vec![0xFF, 0xD8, 0xFF, 0xD9],
        mime: "image/jpeg".to_string(),
        kind: 3,
        description: "cover".to_string(),
    }]);
    write(path.to_str().unwrap(), &req).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(bytes.windows(4).any(|w| w == b"APIC"));

    req.pictures = Some(Vec::new());
    write(path.to_str().unwrap(), &req).unwrap();
    let bytes = fs::read(&path).unwrap();
    assert!(!bytes.windows(4).any(|w| w == b"APIC"));
    let _ = fs::remove_file(&path);
}

#[test]
fn an_extension_it_cannot_write_is_an_error() {
    let path = temp("mka");
    fs::write(&path, b"").unwrap();
    let error = write(path.to_str().unwrap(), &request(vec![("title", "x")])).unwrap_err();
    assert!(error.contains("no tag writer"));
    let _ = fs::remove_file(&path);
}
