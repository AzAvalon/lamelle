//! The keys of the browser disk cache (`disk.rs`): what names a range of a file across visits.

use std::ops::Range;

/// The key of the bytes `r` of the file at `place` (its URL without its fragment), `len` bytes
/// long, at version `etag` (a strong entity tag): one line each, so no two files, versions or
/// ranges share a key.
pub(crate) fn key(place: &str, len: u64, etag: &str, r: &Range<u64>) -> String {
    format!(
        "{}\n{len}\n{etag}\n{}-{}",
        without_query(place),
        r.start,
        r.end
    )
}

/// The key of the record of the file at `place`: its size and entity tag when last opened.
pub(crate) fn record_key(place: &str) -> String {
    format!("{}\nversion", without_query(place))
}

/// `place` with a hash of its query in place of the query. The keys are written in the files of
/// the cache, and a query may hold a signature or a token; the hash still tells two files apart
/// that only their query does.
fn without_query(place: &str) -> String {
    match place.split_once('?') {
        Some((path, query)) => format!("{path}?{}", name(query)),
        None => place.to_string(),
    }
}

/// A record's text: the size, a line break, the entity tag.
pub(crate) fn record(len: u64, etag: &str) -> String {
    format!("{len}\n{etag}")
}

/// The size and entity tag of a record's text; `None` when it is not one.
pub(crate) fn parse_record(text: &str) -> Option<(u64, &str)> {
    let (len, etag) = text.split_once('\n')?;
    let etag = etag.trim_end();
    (!etag.is_empty() && !etag.contains('\n')).then_some(())?;
    Some((len.parse().ok()?, etag))
}

/// The file name of `key`: two 64-bit FNV-1a hashes of it, 32 hexadecimal digits. Two keys of
/// one name are told apart by the key the file holds.
pub(crate) fn name(key: &str) -> String {
    let fnv = |basis: u64| {
        key.bytes().fold(basis, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    format!(
        "{:016x}{:016x}",
        fnv(0xcbf2_9ce4_8422_2325),
        fnv(0x8422_2325_cbf2_9ce4)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_tell_files_versions_and_ranges_apart() {
        let a = key("https://h/s.tif?f=a", 9, "\"e\"", &(0..4));
        for other in [
            key("https://h/s.tif?f=b", 9, "\"e\"", &(0..4)),
            key("https://h/s.tif?f=a", 10, "\"e\"", &(0..4)),
            key("https://h/s.tif?f=a", 9, "\"f\"", &(0..4)),
            key("https://h/s.tif?f=a", 9, "\"e\"", &(0..5)),
            key("https://h/s.tif?f=a", 9, "\"e\"", &(1..4)),
        ] {
            assert_ne!(a, other);
            assert_ne!(name(&a), name(&other));
        }
        assert_eq!(name(&a), name(&a.clone()));
        assert_eq!(name(&a).len(), 32);
        assert!(name(&a).bytes().all(|b| b.is_ascii_hexdigit()));
        // a record is no range of any file
        assert_ne!(name(&record_key("https://h/s.tif?f=a")), name(&a));
    }

    /// The keys, written in the files of the cache, hold nothing of the query of a presigned
    /// URL.
    #[test]
    fn keys_hold_no_signature() {
        let place = "https://h/a/s.tif?X-Amz-Credential=AKIA&X-Amz-Signature=deadbeef";
        for k in [key(place, 9, "\"e\"", &(0..4)), record_key(place)] {
            assert!(k.starts_with("https://h/a/s.tif?"), "{k}");
            for secret in ["Signature", "deadbeef", "AKIA"] {
                assert!(!k.contains(secret), "{k}");
            }
        }
        assert!(record_key("https://h/s.tif").starts_with("https://h/s.tif\n"));
    }

    #[test]
    fn records_round_trip_and_refuse_other_text() {
        assert_eq!(
            parse_record(&record(853_336, "\"abc\"")),
            Some((853_336, "\"abc\""))
        );
        for bad in ["", "12", "x\n\"e\"", "12\n", "-1\n\"e\""] {
            assert_eq!(parse_record(bad), None, "{bad:?}");
        }
    }
}
