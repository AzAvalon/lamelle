//! The bodies of the replies, received into blocks, and the checks that a reply is what was
//! asked.

use std::ops::Range;

use bytes::{Bytes, BytesMut};
use futures_util::stream::{Stream, TryStreamExt};
use object_store::{GetResult, GetResultPayload};

use super::errors::wrong;
use crate::{
    core::{
        cursor::{saturating_usize, wide},
        error::Result,
    },
    store::{backend::in_blocks, request::MAX_REQUEST_BYTES},
};

/// What a body reserves before it knows its length.
const BODY_RESERVE: u64 = MAX_REQUEST_BYTES;

/// The body of a GET, at most `max` bytes, in blocks of `block` bytes (the last one may be
/// shorter), each filled in place as the chunks arrive. A longer body fails as soon as its
/// chunks pass `max`.
pub(super) async fn body(r: GetResult, max: u64, block: usize) -> object_store::Result<Vec<Bytes>> {
    if !matches!(r.payload, GetResultPayload::Stream(_)) {
        // a local file (the file system store): read for its range only
        return Ok(in_blocks(&r.bytes().await?, block));
    }
    collect(r.into_stream(), max, block).await
}

/// The chunks of `s` in blocks of `block` bytes, an error past `max` bytes. A chunk that is
/// all of the body, and one block, is not copied.
pub(super) async fn collect(
    mut s: impl Stream<Item = object_store::Result<Bytes>> + Unpin,
    max: u64,
    block: usize,
) -> object_store::Result<Vec<Bytes>> {
    let block = block.max(1);
    let mut left = max;
    let mut blocks = Vec::new();
    let mut filling: Vec<u8> = Vec::new();
    while let Some(mut chunk) = s.try_next().await? {
        let len = chunk.len() as u64;
        if len > left {
            return Err(too_long(max));
        }
        if len == max && chunk.len() <= block && !chunk.is_empty() {
            blocks.push(chunk);
            left = 0;
            continue;
        }
        while !chunk.is_empty() {
            if filling.capacity() == 0 {
                // `left` counts from here on: what the body may still hold
                let rest = saturating_usize(left.min(BODY_RESERVE));
                filling.reserve_exact(rest.min(block));
            }
            let part = chunk.split_to(chunk.len().min(block - filling.len()));
            filling.extend_from_slice(&part);
            left -= part.len() as u64;
            if filling.len() == block {
                blocks.push(Bytes::from(std::mem::take(&mut filling)));
            }
        }
    }
    if !filling.is_empty() {
        blocks.push(filling.into());
    }
    Ok(blocks)
}

/// The chunks of `s`, at most `max` bytes, added to `room`, which has the capacity for them.
pub(super) async fn fill(
    mut s: impl Stream<Item = object_store::Result<Bytes>> + Unpin,
    max: u64,
    mut room: BytesMut,
) -> object_store::Result<BytesMut> {
    let mut left = max;
    while let Some(chunk) = s.try_next().await? {
        left = left
            .checked_sub(wide(chunk.len()))
            .ok_or_else(|| too_long(max))?;
        room.extend_from_slice(&chunk);
    }
    Ok(room)
}

fn too_long(max: u64) -> object_store::Error {
    object_store::Error::Generic {
        store: "lamelle",
        source: format!("a body longer than {max} bytes").into(),
    }
}

/// The range a server answered must be the one asked: another one is never cached nor
/// sliced (object_store's HTTP clients check it; a store of another kind may not).
pub(super) fn check_range(location: &str, asked: &Range<u64>, answered: &Range<u64>) -> Result<()> {
    if answered != asked {
        return Err(wrong(
            location,
            format!("bytes {answered:?} for a request of {asked:?}"),
        ));
    }
    Ok(())
}

/// A body must be exactly as long as its range.
pub(super) fn check_len(location: &str, got: usize, want: u64) -> Result<()> {
    if got as u64 != want {
        return Err(wrong(
            location,
            format!("{got} bytes for a range of {want}"),
        ));
    }
    Ok(())
}

/// The bytes of the first block to take from an answer: from byte 0, as many as asked or
/// as the object holds, never fewer.
pub(super) fn check_first(
    location: &str,
    answered: &Range<u64>,
    len: u64,
    first: u64,
) -> Result<u64> {
    if answered.start != 0 {
        return Err(wrong(
            location,
            format!("bytes {answered:?} for the first block"),
        ));
    }
    let want = (answered.end - answered.start).min(first);
    if want != first.min(len) {
        return Err(wrong(
            location,
            format!("bytes {answered:?} of {len} for the first {first}"),
        ));
    }
    Ok(want)
}
