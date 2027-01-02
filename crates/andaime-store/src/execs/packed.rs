//! The long JSON of calls, kept packed.
//!
//! The merge gate sends the same 20 KB of commands thousands of times a day. Packed text is a BLOB and plain text
//! stays TEXT, so a reader sees which one it has, and rows from before stay as they are. SQL cannot look into packed
//! text. So what a query reads a field of stays plain, however long: the output of `look`, and the input of every
//! tool but `shell`.

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use rusqlite::Row;
use rusqlite::types::{Type, ValueRef};
use serde::de::DeserializeOwned;
use std::io::{Read as _, Write as _};

/// Shorter text stays plain: packing it saves next to nothing.
const SHORTEST: usize = 4096;

/// Longer text stays plain, and no more is read out of a packed row: a damaged one must not fill the memory.
const LONGEST: usize = 64 << 20;

/// `json` packed, or `None` when it is to stay plain.
pub(super) fn pack(json: &str) -> Option<Vec<u8>> {
    if !(SHORTEST..=LONGEST).contains(&json.len()) {
        return None;
    }
    let mut packed = DeflateEncoder::new(Vec::new(), Compression::default());
    packed.write_all(json.as_bytes()).ok()?;
    packed.finish().ok()
}

/// What the JSON of a column says, packed or plain; `None` for NULL.
pub(super) fn json<T: DeserializeOwned>(r: &Row<'_>, i: usize) -> rusqlite::Result<Option<T>> {
    let damaged = |kind, e: serde_json::Error| rusqlite::Error::FromSqlConversionFailure(i, kind, Box::new(e));
    match r.get_ref(i)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(packed) => {
            let mut text = Vec::new();
            DeflateDecoder::new(packed)
                .take(LONGEST as u64)
                .read_to_end(&mut text)
                .map_err(|e| damaged(Type::Blob, serde_json::Error::io(e)))?;
            serde_json::from_slice(&text).map(Some).map_err(|e| damaged(Type::Blob, e))
        }
        plain => serde_json::from_slice(plain.as_bytes()?).map(Some).map_err(|e| damaged(Type::Text, e)),
    }
}
