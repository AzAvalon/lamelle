//! A slide's files as the store's back-end: URLs (one, with the files of its folder, or a manifest
//! of a slide's files), the user's `File`s and `Blob`s. Their requests, and the seed: what one worker's open
//! fetched, handed to the other workers so that their opens of the same slide send no request.

use std::{borrow::Cow, cell::RefCell, collections::BTreeMap, ops::Range, rc::Rc, sync::Arc};

use bytes::Bytes;
use futures_util::future::{join_all, try_join_all};
use lamelle::{Backend, BoxFut, Entry, Error, ObjectMeta, Opened, StorageClass, Version};
use web_sys::Blob;

use super::{
    disk::{Disk, Kept},
    fetch::{self, Requests},
    http::blob_slice,
    page_bytes,
    paths::Folder,
    rules::failure,
};

/// Where one file's bytes come from.
#[derive(Clone)]
pub(crate) enum Origin {
    /// A file on an HTTP server answering ranges.
    Url(String),
    /// A `File` the user picked or a `Blob` of the page.
    Blob(Blob),
}

/// Bytes of one file another worker's open fetched (or this one's, kept for the others).
#[derive(Clone)]
pub(crate) struct Piece {
    pub(crate) path: String,
    pub(crate) start: u64,
    pub(crate) bytes: Bytes,
}

/// What one open fetched: the files' sizes and versions, and their bytes.
#[derive(Clone, Default)]
pub(crate) struct Fetched {
    pub(crate) metas: BTreeMap<String, ObjectMeta>,
    pub(crate) pieces: Vec<Piece>,
}

/// The seed of an open: planted pieces answer requests; recorded ones are what this open
/// fetched, their bytes within `recorded_most`.
#[derive(Default)]
struct Seed {
    planted: Fetched,
    recorded: Option<Fetched>,
    recorded_bytes: u64,
    recorded_most: u64,
}

/// The files of one slide, by path.
pub(crate) struct Sources {
    files: BTreeMap<String, Origin>,
    /// The folder of a slide given by one URL: its other files are asked for by name.
    folder: Option<Folder>,
    seed: RefCell<Seed>,
    /// Ranges of URLs asked of the page's other workers first (a pool of several).
    share: bool,
    /// Ranges of URLs kept across visits (the engine's).
    disk: Option<Rc<Disk>>,
    /// How requests are sent.
    how: Requests,
}

impl Sources {
    /// The files of one slide, and those of `folder`; `share`: ranges of URLs are shared with the page's other
    /// workers (`page_bytes.rs`); `disk`: ranges of URLs with a strong entity tag are read from
    /// and kept in the browser's disk cache; `how`: the deadline and tries of a request.
    pub(crate) fn new(
        files: impl IntoIterator<Item = (String, Origin)>,
        folder: Option<Folder>,
        share: bool,
        disk: Option<Rc<Disk>>,
        how: Requests,
    ) -> Sources {
        Sources {
            files: files.into_iter().collect(),
            folder,
            seed: RefCell::default(),
            share,
            disk,
            how,
        }
    }

    /// `missing` of the file at `url` fetched (from the network, or from the page when shared),
    /// each kept in the disk cache when `kept` names the file there.
    async fn url_ranges(
        &self,
        url: &str,
        version: Option<&Version>,
        missing: &[Range<u64>],
        kept: Option<&Kept<'_>>,
    ) -> Result<Vec<Bytes>, Error> {
        match version {
            Some(Version::Object { etag, .. }) if self.share => {
                self.shared_ranges(url, etag, version, missing, kept).await
            }
            _ => {
                let got = fetch::ranges(url, version, missing, &self.how).await?;
                self.keep_on_disk(kept, missing, &got);
                Ok(got)
            }
        }
    }

    /// `got`, the ranges `asked` fetched from the network, kept in the disk cache.
    fn keep_on_disk(&self, kept: Option<&Kept<'_>>, asked: &[Range<u64>], got: &[Bytes]) {
        if let (Some(d), Some(k)) = (&self.disk, kept) {
            for (r, b) in asked.iter().zip(got) {
                d.put(k, r, b);
            }
        }
    }

    /// The first `first` bytes of the file at `url`, its size and version. With the disk cache,
    /// and no version asked about by the store: the version the file had when last opened is
    /// asked about (`If-None-Match`), and an unchanged file's first bytes come from the disk.
    /// What is fetched is kept there.
    async fn url_first(
        &self,
        url: &str,
        first: u64,
        unless: Option<&Version>,
    ) -> Result<Opened, Error> {
        let Some(d) = &self.disk else {
            return fetch::first(url, first, unless, &self.how).await;
        };
        let at = place(url);
        if unless.is_none()
            && let Some((len, etag)) = d.version(at).await
        {
            let known = Version::Object {
                etag: Arc::from(etag.as_str()),
                len,
            };
            match fetch::first(url, first, Some(&known), &self.how).await? {
                Opened::Unchanged => {
                    let kept = Kept {
                        place: at,
                        len,
                        etag: &etag,
                    };
                    if let Some(bytes) = d.get(&kept, &(0..first.min(len))).await {
                        return Ok(Opened::Fresh {
                            meta: ObjectMeta {
                                len,
                                version: Some(known),
                            },
                            first: bytes,
                        });
                    }
                }
                fresh => {
                    self.keep_first(at, &fresh);
                    return Ok(fresh);
                }
            }
        }
        let opened = fetch::first(url, first, unless, &self.how).await?;
        self.keep_first(at, &opened);
        Ok(opened)
    }

    /// The first bytes of the file at `at` and its version, kept in the disk cache.
    fn keep_first(&self, at: &str, opened: &Opened) {
        if let (
            Some(d),
            Opened::Fresh {
                meta:
                    ObjectMeta {
                        len,
                        version: Some(Version::Object { etag, .. }),
                    },
                first,
            },
        ) = (&self.disk, opened)
        {
            let kept = Kept {
                place: at,
                len: *len,
                etag,
            };
            d.put(&kept, &(0..first.len() as u64), first);
            d.remember(at, *len, etag);
        }
    }

    /// The ranges of `missing` the disk cache holds, by position (`None`: not kept).
    async fn on_disk(&self, kept: &Kept<'_>, missing: &[Range<u64>]) -> Vec<Option<Bytes>> {
        match &self.disk {
            Some(d) => join_all(missing.iter().map(|r| d.get(kept, r))).await,
            None => vec![None; missing.len()],
        }
    }

    /// `missing` of the file at `url`: those another worker fetched from the page, the others
    /// fetched here and given to the page.
    async fn shared_ranges(
        &self,
        url: &str,
        etag: &str,
        version: Option<&Version>,
        missing: &[Range<u64>],
        kept: Option<&Kept<'_>>,
    ) -> Result<Vec<Bytes>, Error> {
        let answers = join_all(
            missing
                .iter()
                .map(|r| page_bytes::ask(page_bytes::file_key(place(url), etag), r.clone())),
        )
        .await;
        let mut out: Vec<Option<Bytes>> = Vec::with_capacity(missing.len());
        let mut owned = Vec::new();
        let mut fetch = Vec::new();
        for (a, r) in answers.into_iter().zip(missing) {
            match a {
                page_bytes::Answer::Bytes(b) => out.push(Some(b)),
                page_bytes::Answer::Fetch(o) => {
                    out.push(None);
                    owned.push(o);
                    fetch.push(r.clone());
                }
            }
        }
        if !fetch.is_empty() {
            let got = fetch::ranges(url, version, &fetch, &self.how).await?;
            self.keep_on_disk(kept, &fetch, &got);
            let mut got = got.into_iter().zip(owned);
            for slot in &mut out {
                if slot.is_none()
                    && let Some((b, o)) = got.next()
                {
                    o.give(&b);
                    *slot = Some(b);
                }
            }
        }
        Ok(out.into_iter().flatten().collect())
    }

    /// Answers requests from `pieces` until [`Sources::unplant`].
    pub(crate) fn plant(&self, seed: Fetched) {
        self.seed.borrow_mut().planted = seed;
    }

    pub(crate) fn unplant(&self) {
        self.seed.borrow_mut().planted = Fetched::default();
    }

    /// Keeps what is fetched from now on, `most` bytes of it at most, for [`Sources::recorded`]: an
    /// open reads its headers, a few MiB, but an iSyntax open reads tens.
    pub(crate) fn record(&self, most: u64) {
        let mut s = self.seed.borrow_mut();
        s.recorded = Some(Fetched::default());
        s.recorded_bytes = 0;
        s.recorded_most = most;
    }

    /// What was fetched since [`Sources::record`]; recording stops.
    pub(crate) fn recorded(&self) -> Fetched {
        self.seed.borrow_mut().recorded.take().unwrap_or_default()
    }

    fn origin(&self, key: &str) -> Result<Cow<'_, Origin>, Error> {
        if let Some(o) = self.files.get(key) {
            return Ok(Cow::Borrowed(o));
        }
        let url = self.folder.as_ref().and_then(|f| f.url(key));
        url.map(|url| Cow::Owned(Origin::Url(url)))
            .ok_or_else(|| Error::not_found(key))
    }

    /// Whether `key` is a folder by what another worker's open fetched: the document of an OME-Zarr
    /// image in it.
    fn is_planted_folder(&self, key: &str) -> bool {
        self.folder.is_some() && self.planted_meta(&format!("{key}/zarr.json")).is_some()
    }

    /// The planted size and version of `key`.
    fn planted_meta(&self, key: &str) -> Option<ObjectMeta> {
        self.seed.borrow().planted.metas.get(key).cloned()
    }

    /// A planted piece of `key` holding `r`, as its slice.
    fn planted(&self, key: &str, r: &Range<u64>) -> Option<Bytes> {
        let s = self.seed.borrow();
        s.planted.pieces.iter().find_map(|p| {
            let end = p.start.checked_add(p.bytes.len() as u64)?;
            if p.path != key || r.start < p.start || r.end > end {
                return None;
            }
            let a = usize::try_from(r.start - p.start).ok()?;
            let b = usize::try_from(r.end - p.start).ok()?;
            Some(p.bytes.slice(a..b))
        })
    }

    fn keep_meta(&self, key: &str, meta: &ObjectMeta) {
        if let Some(r) = self.seed.borrow_mut().recorded.as_mut() {
            r.metas.insert(key.to_string(), meta.clone());
        }
    }

    fn keep(&self, key: &str, start: u64, bytes: &Bytes) {
        let mut s = self.seed.borrow_mut();
        let n = bytes.len() as u64;
        if n == 0 || s.recorded.is_none() || s.recorded_bytes.saturating_add(n) > s.recorded_most {
            return;
        }
        s.recorded_bytes += n;
        if let Some(r) = s.recorded.as_mut() {
            r.pieces.push(Piece {
                path: key.to_string(),
                start,
                bytes: bytes.clone(),
            });
        }
    }

    /// The size of a file that is not at a URL.
    fn local_meta(o: &Origin) -> ObjectMeta {
        let len = match o {
            // a size is an exact integer below 2^53 in JavaScript
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            Origin::Blob(b) => b.size() as u64,
            Origin::Url(_) => 0,
        };
        ObjectMeta { len, version: None }
    }

    /// The bytes of `r` of a file that is not at a URL.
    async fn local_bytes(key: &str, o: &Origin, r: Range<u64>) -> Result<Bytes, Error> {
        match o {
            Origin::Blob(b) => blob_slice(b, r)
                .await
                .map_err(|f| failure(key, StorageClass::Other, f.message)),
            Origin::Url(_) => Err(failure(key, StorageClass::Other, "a URL")),
        }
    }
}

impl Backend for Sources {
    fn head<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<ObjectMeta, Error>> {
        Box::pin(async move {
            if let Some(meta) = self.planted_meta(key) {
                return Ok(meta);
            }
            let meta = match self.origin(key)?.as_ref() {
                Origin::Url(url) => fetch::head(url, &self.how).await?,
                o => Sources::local_meta(o),
            };
            self.keep_meta(key, &meta);
            Ok(meta)
        })
    }

    fn open<'a>(
        &'a self,
        key: &'a str,
        first: u64,
        unless: Option<&'a Version>,
    ) -> BoxFut<'a, Result<Opened, Error>> {
        Box::pin(async move {
            // planted: the whole first block (or the whole of a shorter file)
            if let Some(meta) = self.planted_meta(key)
                && let Some(bytes) = self.planted(key, &(0..first.min(meta.len)))
            {
                if unless.is_some() && unless == meta.version.as_ref() {
                    return Ok(Opened::Unchanged);
                }
                return Ok(Opened::Fresh { meta, first: bytes });
            }
            // the open that fetched the seed asked for the folder itself, which is no file
            if self.is_planted_folder(key) {
                return Err(Error::not_found(key));
            }
            let opened = match self.origin(key)?.as_ref() {
                Origin::Url(url) => self.url_first(url, first, unless).await?,
                o => {
                    let meta = Sources::local_meta(o);
                    let bytes = Sources::local_bytes(key, o, 0..first.min(meta.len)).await?;
                    Opened::Fresh { meta, first: bytes }
                }
            };
            if let Opened::Fresh { meta, first } = &opened {
                self.keep_meta(key, meta);
                self.keep(key, 0, first);
            }
            Ok(opened)
        })
    }

    fn get_ranges<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        ranges: &'a [Range<u64>],
    ) -> BoxFut<'a, Result<Vec<Bytes>, Error>> {
        Box::pin(async move {
            let o = self.origin(key)?;
            let mut out: Vec<Option<Bytes>> = ranges.iter().map(|r| self.planted(key, r)).collect();
            let missing: Vec<Range<u64>> = ranges
                .iter()
                .zip(&out)
                .filter(|(_, got)| got.is_none())
                .map(|(r, _)| r.clone())
                .collect();
            if missing.is_empty() {
                return Ok(out.into_iter().flatten().collect());
            }
            let fetched = match (o.as_ref(), version) {
                (Origin::Url(url), Some(Version::Object { etag, len })) if self.disk.is_some() => {
                    let kept = Kept {
                        place: place(url),
                        len: *len,
                        etag,
                    };
                    let mut on_disk = self.on_disk(&kept, &missing).await;
                    let rest: Vec<Range<u64>> = missing
                        .iter()
                        .zip(&on_disk)
                        .filter(|(_, got)| got.is_none())
                        .map(|(r, _)| r.clone())
                        .collect();
                    let mut got = if rest.is_empty() {
                        Vec::new()
                    } else {
                        self.url_ranges(url, version, &rest, Some(&kept)).await?
                    }
                    .into_iter();
                    for slot in &mut on_disk {
                        if slot.is_none() {
                            *slot = got.next();
                        }
                    }
                    on_disk.into_iter().flatten().collect()
                }
                (Origin::Url(url), _) => self.url_ranges(url, version, &missing, None).await?,
                (o, _) => {
                    try_join_all(
                        missing
                            .iter()
                            .map(|r| Sources::local_bytes(key, o, r.clone())),
                    )
                    .await?
                }
            };
            let mut fetched = fetched.into_iter().zip(&missing);
            for slot in &mut out {
                if slot.is_none()
                    && let Some((b, r)) = fetched.next()
                {
                    self.keep(key, r.start, &b);
                    *slot = Some(b);
                }
            }
            Ok(out.into_iter().flatten().collect())
        })
    }

    /// A file's URL as the page gave it, without its fragment: the place its parsed tables are
    /// shared under. The page's files and blobs have none: they have no version either.
    fn place(&self, key: &str) -> Option<String> {
        match self.origin(key).ok()?.as_ref() {
            Origin::Url(url) => Some(place(url).to_string()),
            Origin::Blob(_) => None,
        }
    }

    /// The files and directories directly under `prefix`, from the paths the page gave. A server is
    /// not asked what a folder holds: that listing is refused.
    fn list<'a>(&'a self, prefix: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>, Error>> {
        Box::pin(async move {
            let listed = listing(self.files.keys(), prefix, max);
            if listed.is_empty() && self.folder.is_some() {
                let why = "a folder on a server is not listed";
                return Err(failure(prefix, StorageClass::Client, why));
            }
            Ok(listed)
        })
    }
}

/// Where the file at `url` is, for the bytes and tables the page's workers share: the URL as
/// given, without its fragment (never sent to a server). Its query stays: servers that name files
/// by it (`/download?file=a`) give two files one path, and often one entity tag.
fn place(url: &str) -> &str {
    url.split_once('#').map_or(url, |(u, _)| u)
}

/// The entries directly under `prefix` ("" for the top) among `paths`: files with a size of 0
/// (not known before a file is opened; nothing reads it), and one entry per directory.
fn listing<'a>(paths: impl Iterator<Item = &'a String>, prefix: &str, max: usize) -> Vec<Entry> {
    let dir = prefix.trim_end_matches('/');
    let mut out: Vec<Entry> = Vec::new();
    for p in paths {
        let rest = if dir.is_empty() {
            p.as_str()
        } else {
            match p.strip_prefix(dir).and_then(|r| r.strip_prefix('/')) {
                Some(r) => r,
                None => continue,
            }
        };
        let (name, is_dir) = match rest.split_once('/') {
            Some((d, _)) => (d, true),
            None => (rest, false),
        };
        if name.is_empty() {
            continue;
        }
        let path = if dir.is_empty() {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        };
        if out.last().is_some_and(|e| e.path == path) {
            continue;
        }
        if out.len() >= max {
            break;
        }
        out.push(Entry {
            path,
            len: 0,
            is_dir,
        });
    }
    out
}
