# Provenance

This crate is an independent implementation. It contains no code copied or adapted from
another tag library.

- **Specifications used:** ID3v2.3 and ID3v2.4 (frames, text encodings, version rules,
  ID3v1); the Vorbis comment header and the Ogg encapsulation (pages, lacing, CRC);
  ISO/IEC 14496-12 (MP4 atoms, `udta/meta/ilst`, `stco`/`co64`/`tfhd`); RIFF/WAVE
  chunks and the `INFO` list; AIFF's `FORM` chunk layout; APEv2 headers, items and
  footer.
- **Oracle:** during development the writer was compared byte for byte with the output
  of a different tagger (mutagen) on every container. That comparison was black-box —
  the other tagger was run and its output observed; its source is not part of this
  crate and its licence does not reach this code.
- **Data:** the ID3v1 genre names in `src/genres.rs` are a factual, standardized list.

The crate is MIT licensed (see `LICENSE`).
