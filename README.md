# nova-tagwriter

Write tags in place, for the containers a music library actually holds:

| Container | Extensions | What is written |
|---|---|---|
| ID3v2.3 / ID3v2.4 | `.mp3` | frames, encodings, version rules, existing ID3v1 update, padding |
| Vorbis comments | `.flac`, `.ogg`, `.oga`, `.opus` | FLAC metadata blocks and pictures; Ogg comment packet, header re-paging and page renumbering |
| MP4 / iTunes | `.m4a`, `.mp4`, `.m4b`, `.aac`, `.alac` | `moov/udta/meta/ilst` rebuild, `free` padding, `stco`/`co64`/`tfhd` offset fixups |
| RIFF / AIFF | `.wav`, `.wave`, `.aiff`, `.aif` | WAV ID3 chunk plus the RIFF `INFO` chunk; AIFF's `ID3 ` chunk inside the FORM |
| APEv2 | `.ape`, `.wv`, `.mpc` | header, items and footer at the end of the file |

It is a library, not a tag editor: it applies a diff to the file's existing tag and
leaves everything else (unknown frames, other chunks, the audio payload) untouched.
Audio is moved in place where the format allows it, so a later edit does not cost a
whole-file rewrite.

```rust
use nova_tagwriter::{write, Request};

write(
    "song.mp3",
    &Request {
        fields: vec![
            ("title".into(), Some("Log Drum Season".into())),
            ("artist".into(), Some("Kabza De Small".into())),
            ("track_number".into(), Some("3".into())),
            ("track_total".into(), Some("12".into())),
        ],
        custom: vec![("NOVA_SUBGENRE".into(), Some("Amapiano".into()))],
        pictures: None,          // None: leave artwork alone; Some(vec![]): remove it
        remove_pictures: false,
        padding: None,           // None: the format's default reserve
        target_container: None,  // Some("id3v23") / Some("id3v24") to convert
    },
)
```

`fields` are the logical names below; `None` or an empty string removes a field.
Pictures are `Picture { data, mime, kind, description }` (ID3 picture type 3 is a front
cover). A file no writer handles, or a frame whose format flags this library does not
decode (compression, encryption), returns an error rather than being guessed at.

Logical fields: `title`, `artist`, `album`, `album_artist`, `track_number`,
`track_total`, `disc_number`, `disc_total`, `date`, `year`, `genre`, `composer`,
`comment`, `lyrics`, `isrc`, `label`, `bpm`, `language`, `explicit`, `compilation`.
Anything else becomes the container's custom slot (an ID3 TXXX frame, a Vorbis key, an
MP4 freeform atom, an APEv2 item).

## What this library does not do

- It does not hash or verify the audio payload. A verifier belongs to the caller: hash
  the decoded stream before and after, and restore a snapshot if it moved.
- It does not write APEv2 pictures (the format has no picture store in this writer).
- It does not repair a malformed file beyond what the container's own structure says;
  a frame format it cannot decode is an error.

## Provenance and licence

The writers were written from the format specifications — ID3v2.3/2.4, the Vorbis
comment header, ISO/IEC 14496-12, RIFF/WAVE, AIFF's FORM chunks and APEv2. The byte
layout was checked against an independent tagger's output as a black-box oracle; no
third-party source is included in this crate. See `PROVENANCE.md`.

MIT. Use it in anything, disclose nothing.
