//! Slides of several files packed in one input, the layout of the fuzz target `bundle`: the
//! first byte picks the kind (MRXS, VMS, VMU, VSI + ETS, DICOM series); then each file of that
//! kind, in the order of [`BUNDLES`], is a 4-byte little-endian length and that many bytes (the
//! last file takes what is left).

/// Per kind: the path opened, then the files' paths.
pub const BUNDLES: &[(&str, &[&str])] = &[
    (
        "s.mrxs",
        &[
            "s.mrxs",
            "s/Slidedat.ini",
            "s/Index.dat",
            "s/Data0000.dat",
            "s/Data0001.dat",
        ],
    ),
    (
        "s.vms",
        &[
            "s.vms",
            "s.jpg",
            "s(1,0).jpg",
            "s_map.jpg",
            "s_macro.jpg",
            "s.opt",
        ],
    ),
    ("s.vmu", &["s.vmu", "i.ngr", "m.ngr", "macro.jpg"]),
    (
        "s.vsi",
        &[
            "s.vsi",
            "_s_/stack1/frame_t.ets",
            "_s_/stack10001/frame_t.ets",
        ],
    ),
    ("d", &["d/1.dcm", "d/2.dcm", "d/3.dcm"]),
];

/// Files of a slide: (path, bytes).
pub type Files = Vec<(String, Vec<u8>)>;

/// A `bundle` input as (path opened, files).
pub fn bundle_files(data: &[u8]) -> Option<(&'static str, Files)> {
    let (&kind, mut rest) = data.split_first()?;
    let (open, names) = BUNDLES[kind as usize % BUNDLES.len()];
    let mut files = Vec::new();
    for (k, n) in names.iter().enumerate() {
        let bytes = if k + 1 == names.len() || rest.len() < 4 {
            std::mem::take(&mut rest)
        } else {
            let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
            let len = len.min(rest.len() - 4);
            let (b, r) = rest[4..].split_at(len);
            rest = r;
            b
        };
        files.push((n.to_string(), bytes.to_vec()));
    }
    Some((open, files))
}

/// Encodes files as a `bundle` input of `kind` (seeds).
pub fn bundle_input(kind: u8, files: &[&[u8]]) -> Vec<u8> {
    let mut out = vec![kind];
    for (k, f) in files.iter().enumerate() {
        if k + 1 < files.len() {
            out.extend_from_slice(&(f.len() as u32).to_le_bytes());
        }
        out.extend_from_slice(f);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{BUNDLES, bundle_files, bundle_input};

    /// The files packed by `bundle_input` come back from `bundle_files`, in order, for every kind.
    #[test]
    fn packed_files_come_back() {
        for (kind, (open, names)) in BUNDLES.iter().enumerate() {
            let files: Vec<Vec<u8>> = (0..names.len())
                .map(|k| vec![u8::try_from(k).unwrap(); k * 3 + 1])
                .collect();
            let refs: Vec<&[u8]> = files.iter().map(Vec::as_slice).collect();
            let input = bundle_input(u8::try_from(kind).unwrap(), &refs);
            let (got_open, got) = bundle_files(&input).unwrap();
            assert_eq!(got_open, *open);
            let want: Vec<(String, Vec<u8>)> = names
                .iter()
                .zip(files)
                .map(|(n, b)| (n.to_string(), b))
                .collect();
            assert_eq!(got, want, "{open}");
        }
    }
}
