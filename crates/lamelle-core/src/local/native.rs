//! Local files on native targets: positional reads on one shared descriptor (no lock, no
//! cursor), and the whole file mapped read-only so that tile bytes are slices of the map.

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code, reason = "the facade opens local slides with these")]
mod files {
    use std::{
        fs::File,
        ops::Range,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use memmap2::Mmap;

    use super::super::options::LocalOptions;
    use crate::core::{
        cursor::saturating_usize,
        error::{CorruptKind, Error, InvalidRequest, Result, StorageClass, StorageError, corrupt},
        io::{
            Access, Advice, Blob, BoxFut, Dir, Entry, Version,
            path::{jail, join},
        },
        sync::lock,
    };

    /// One local file.
    pub struct LocalBlob {
        file: File,
        len: u64,
        /// The whole mapped file: reads are slices of it (a reference count, no allocation).
        map: Option<Bytes>,
        /// The same map, for the advice given to the kernel about the pages of a range.
        mmap: Option<Arc<Mmap>>,
        /// The windows advised last (advice of one of them again is not sent), and the forward
        /// readers of the map ([`Streams`]).
        advised: Mutex<Advised>,
        /// Every window advised, in order, and whether it was read ahead of a reader.
        #[cfg(test)]
        sent: Mutex<Vec<(Range<usize>, Sent)>>,
        /// The version when it was opened; `None` when it could not be told.
        opened: Option<Version>,
        /// For errors, redacted where they are made.
        name: String,
    }

    impl LocalBlob {
        /// Opens the regular file at `path`. Through a symbolic link in its last component only
        /// when `follow`: a slide's own path may be a link, a file another file names may not.
        ///
        /// # Errors
        ///
        /// [`Error::NotFound`] when there is no such file; [`Error::Io`] when it cannot be opened
        /// or is not a regular file.
        pub fn open(path: &Path, follow: bool, opts: LocalOptions) -> Result<LocalBlob> {
            let file = open_local(path, follow).map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Error::not_found(&path.display().to_string()),
                _ => Error::Io(e),
            })?;
            let meta = file.metadata()?;
            let len = meta.len();
            let (map, mmap) = match (opts.mmap && len > 0).then(|| map_file(&file)).flatten() {
                Some((bytes, mmap)) => (Some(bytes), Some(mmap)),
                None => (None, None),
            };
            Ok(LocalBlob {
                opened: version_of(&meta),
                file,
                len,
                map,
                mmap,
                advised: Mutex::new(Advised::default()),
                #[cfg(test)]
                sent: Mutex::new(Vec::new()),
                name: path.display().to_string(),
            })
        }

        /// A view of `range` of the map, when the file is mapped and the range is inside it.
        /// Its pages may not be in memory: the kernel is asked to read them now
        /// (`MADV_WILLNEED`), so that the read that touches them later, a decode on the pool,
        /// finds them on their way. Copying the bytes on each reading thread
        /// which kept several reads of a cold file in flight at once; a view touched on one pool
        /// thread would read them one page fault at a time. A reader going forward through the
        /// file (a scan) is also read ahead ([`Streams`]).
        /// `read` numbers the read the view is for (`None`: a read of its own, numbered here).
        fn mapped(&self, range: &Range<u64>, read: &mut Option<u64>) -> Option<Bytes> {
            let map = self.map.as_ref()?;
            let start = usize::try_from(range.start).ok()?;
            let end = usize::try_from(range.end).ok()?;
            if start > end || end > map.len() {
                return None;
            }
            self.handed_out(start, end, read);
            Some(map.slice(start..end))
        }

        /// The view `start..end` is handed out for `read`: the kernel is asked for its window
        /// ([`Self::will_need`]) and, when it carries a forward reader on, for the window ahead
        /// of it ([`Streams`]), the windows of its next views ([`Strides`]) or, going backward,
        /// the window below it ([`Backs`]). All are decided under the lock and sent after it.
        fn handed_out(&self, start: usize, end: usize, read: &mut Option<u64>) {
            let Some(m) = &self.mmap else {
                return;
            };
            if start >= end {
                return;
            }
            let own = advice_window(start, end - start, m.len());
            let (own, ahead, strided, below) = {
                let mut a = lock(&self.advised);
                let ahead = a.streams.handed_out(start, end, read, m.len());
                // the read is numbered by now
                let strided = a.strides.handed_out(start, end, read.unwrap_or(0), m.len());
                let below = a.backs.handed_out(start, end, read.unwrap_or(0), m.len());
                let now = Instant::now();
                let own = a.not_advised(&own, now);
                let ahead = ahead.and_then(|w| a.not_advised(&w, now));
                let strided = strided.map(|w| w.and_then(|w| a.not_advised(&w, now)));
                let below = below.and_then(|w| a.not_advised(&w, now));
                (own, ahead, strided, below)
            };
            if let Some(w) = own {
                self.send(m, w, Sent::Own);
            }
            for w in ahead
                .into_iter()
                .chain(strided.into_iter().flatten())
                .chain(below)
            {
                self.send(m, w, Sent::Ahead);
            }
        }

        /// Asks the kernel to read `len` bytes of the map from `start`, widened to whole
        /// [`ADVICE_WINDOW`]s (advice only: a refusal changes nothing but speed).
        fn will_need(&self, start: usize, len: usize) {
            if let Some(m) = &self.mmap
                && len > 0
            {
                let w = advice_window(start, len, m.len());
                if let Some(w) = lock(&self.advised).not_advised(&w, Instant::now()) {
                    self.send(m, w, Sent::Own);
                }
            }
        }

        /// `MADV_WILLNEED` on the window `w` of the map `m`, one [`ADVICE_SEND`] at a time.
        fn send(&self, m: &Mmap, w: Range<usize>, why: Sent) {
            for piece in sends(w) {
                // madvise is Unix only: elsewhere the reads fault the pages in themselves
                #[cfg(unix)]
                let _ = m.advise_range(memmap2::Advice::WillNeed, piece.start, piece.len());
                #[cfg(not(unix))]
                let _ = (m, &piece);
                #[cfg(test)]
                lock(&self.sent).push((piece, why));
            }
            #[cfg(not(test))]
            let _ = why;
        }

        /// The bytes of `range` for `read` (as [`Self::mapped`]), from the map or with a
        /// positional read.
        fn read(&self, range: &Range<u64>, read: &mut Option<u64>) -> Result<Bytes> {
            if range.start > range.end || range.end > self.len {
                return Err(Error::Storage(
                    StorageError::of(StorageClass::Other, &self.name).with_source(format!(
                        "range {}..{} outside a file of {} bytes",
                        range.start, range.end, self.len
                    )),
                ));
            }
            if let Some(b) = self.mapped(range, read) {
                return Ok(b);
            }
            // the range is inside the file, whose length fits the address space once mapped or
            // read: a range of a file larger than memory fails the allocation, as a read would
            let mut buf = vec![0u8; saturating_usize(range.end - range.start)];
            read_exact_at(&self.file, &mut buf, range.start)?;
            Ok(Bytes::from(buf))
        }
    }

    impl Blob for LocalBlob {
        fn len(&self) -> u64 {
            self.len
        }

        /// From the open descriptor, not the path, which may name another file by now; `None`
        /// when the file is no longer what it was when opened.
        fn version(&self) -> Option<Version> {
            let now = version_of(&self.file.metadata().ok()?)?;
            (self.opened.as_ref() == Some(&now)).then_some(now)
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.mapped(&range, &mut None)
        }

        /// The views of one read: its reader is carried on once, however many chunks it takes
        /// ([`Streams`]).
        fn try_get_batch(&self, ranges: &[Range<u64>], _why: Access) -> Vec<Option<Bytes>> {
            let mut read = None;
            ranges.iter().map(|r| self.mapped(r, &mut read)).collect()
        }

        /// Positional reads on this thread, then a ready future: a `Caller` read pays them on
        /// its own thread, and a `Pool` producer of a local slide runs on the engine's local-I/O
        /// threads.
        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            _: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            let mut read = None;
            let got = ranges.iter().map(|r| self.read(r, &mut read)).collect();
            Box::pin(std::future::ready(got))
        }

        /// Ranges a parser will read soon: their pages are asked of the kernel now (a mapped
        /// file only; other advice changes nothing for a local file).
        fn advise(&self, advice: Advice) {
            if let Advice::WillNeed(ranges) = advice {
                for r in ranges {
                    if let (Ok(start), Ok(end)) = (usize::try_from(r.start), usize::try_from(r.end))
                        && start <= end
                        && end <= self.map.as_ref().map_or(0, Bytes::len)
                    {
                        self.will_need(start, end - start);
                    }
                }
            }
        }
    }

    /// The files of a slide in one local directory.
    pub struct LocalDir {
        base: PathBuf,
        opts: LocalOptions,
        /// The slide's own path, opened through a symbolic link (as a file system open does); every
        /// other file is a companion and is not.
        own: Option<String>,
        /// Run on each file a listing is about to look at, for the tests.
        #[cfg(test)]
        before_stat: Option<fn(&Path)>,
    }

    impl LocalDir {
        /// The directory at `base`. Paths given to it stay inside it ([`jail`]).
        pub fn new(base: impl Into<PathBuf>, opts: LocalOptions) -> LocalDir {
            LocalDir {
                base: base.into(),
                opts,
                own: None,
                #[cfg(test)]
                before_stat: None,
            }
        }

        /// The directory of the slide at `path`, and the slide's name in it. The slide's own
        /// file may be a symbolic link, its companions may not. A path without a file name
        /// (`/`, `..`) or whose name is not UTF-8 is refused.
        ///
        /// # Errors
        ///
        /// [`InvalidRequest::Location`] for such a path.
        pub fn for_slide(path: &Path, opts: LocalOptions) -> Result<(LocalDir, String)> {
            let shown = path.display().to_string();
            let name = path
                .file_name()
                .ok_or_else(|| InvalidRequest::location(&shown, "no file name"))?
                .to_str()
                .ok_or_else(|| InvalidRequest::location(&shown, "a file name not in UTF-8"))?
                .to_string();
            let base = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            };
            let dir = LocalDir {
                base,
                opts,
                own: Some(name.clone()),
                #[cfg(test)]
                before_stat: None,
            };
            Ok((dir, name))
        }

        fn path(&self, rel: &str) -> Result<PathBuf> {
            let rel = jail(rel)?;
            // on Windows `D:x` is a file of another drive, and `x:y` another stream of `x`
            if cfg!(windows) && rel.contains(':') {
                return Err(corrupt(
                    CorruptKind::PathOutside,
                    format!("path {rel:?} leaves its directory"),
                ));
            }
            Ok(if rel.is_empty() {
                self.base.clone()
            } else {
                self.base.join(rel)
            })
        }
    }

    impl LocalDir {
        /// Regular files and directories directly in `path`, sorted. Links are not listed (they
        /// could lead out of the directory), nor FIFOs or devices. A directory that does not
        /// exist lists nothing, as a store answers for a prefix without objects; a file removed
        /// while it is listed is left out.
        fn entries(&self, path: &str, max: usize) -> Result<Vec<Entry>> {
            let full = self.path(path)?;
            let entries = match std::fs::read_dir(&full) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(Error::Io(e)),
            };
            let mut out = Vec::new();
            for e in entries {
                let e = e?;
                let kind = match e.file_type() {
                    Ok(kind) => kind,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(Error::Io(e)),
                };
                if kind.is_symlink() || !(kind.is_file() || kind.is_dir()) {
                    continue;
                }
                if out.len() >= max {
                    return Err(corrupt(
                        CorruptKind::OutOfRange,
                        format!("{path:?}: more than {max} entries"),
                    ));
                }
                #[cfg(test)]
                if let Some(hook) = self.before_stat {
                    hook(&e.path());
                }
                let len = if kind.is_file() {
                    match e.metadata() {
                        Ok(meta) => meta.len(),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => return Err(Error::Io(e)),
                    }
                } else {
                    0
                };
                out.push(Entry {
                    path: join(path, &e.file_name().to_string_lossy()),
                    len,
                    is_dir: kind.is_dir(),
                });
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(out)
        }
    }

    impl Dir for LocalDir {
        /// Not through a symbolic link in the last component: a link planted beside a slide
        /// would make it read a file outside its directory.
        fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
            Box::pin(async move {
                let full = self.path(path)?;
                let follow = self.own.as_deref() == Some(path);
                let blob: Arc<dyn Blob> = Arc::new(LocalBlob::open(&full, follow, self.opts)?);
                Ok(blob)
            })
        }

        fn open_whole<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
            Box::pin(async move {
                let full = self.path(path)?;
                let follow = self.own.as_deref() == Some(path);
                let opts = self.opts.mmap(false);
                let blob = LocalBlob::open(&full, follow, opts)?;
                read_soon(&blob.file, blob.len);
                let blob: Arc<dyn Blob> = Arc::new(blob);
                Ok(blob)
            })
        }

        fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
            Box::pin(async move { self.entries(path, max) })
        }

        /// A directory, not through a link.
        fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
            Box::pin(async move {
                let full = self.path(path)?;
                // the slide's own path may be a link (a DICOM series opened through one), as
                // `open` follows it; any other path is not followed
                let meta = if self.own.as_deref() == Some(path) {
                    std::fs::metadata(full)
                } else {
                    std::fs::symlink_metadata(full)
                };
                Ok(meta.is_ok_and(|m| m.is_dir()))
            })
        }
    }

    /// The directory of the local slide at `path`, and the slide's name in it
    /// ([`LocalDir::for_slide`]).
    ///
    /// # Errors
    ///
    /// The path has no file name, or one not in UTF-8.
    pub(crate) fn slide_dir(path: &Path, opts: LocalOptions) -> Result<(Arc<dyn Dir>, String)> {
        let (dir, name) = LocalDir::for_slide(path, opts)?;
        Ok((Arc::new(dir), name))
    }

    /// `FILE_FLAG_OPEN_REPARSE_POINT`: Windows opens a link itself, not what it points to.
    #[cfg(windows)]
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    /// A local regular file, opened through a symbolic link only when `follow` (its last
    /// component: the directories above may be links either way). FIFOs and devices are
    /// refused: the open does not wait for a writer (`O_NONBLOCK`, which reads of regular files
    /// ignore), and the file type is checked on the descriptor opened. On Windows a link not
    /// followed is opened as itself and refused by that check.
    fn open_local(path: &Path, follow: bool) -> std::io::Result<File> {
        let mut o = std::fs::OpenOptions::new();
        o.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut o,
            libc::O_NONBLOCK | if follow { 0 } else { libc::O_NOFOLLOW },
        );
        #[cfg(windows)]
        if !follow {
            std::os::windows::fs::OpenOptionsExt::custom_flags(
                &mut o,
                FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        #[cfg(not(any(unix, windows)))]
        let _ = follow;
        let f = match o.open(path) {
            // a link that is not followed: another try finds it again
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e));
            }
            opened => opened?,
        };
        if !f.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{}: not a regular file", path.display()),
            ));
        }
        Ok(f)
    }

    /// Asks the system to read the `len` bytes of `file`, 8 MiB at most, without waiting for them:
    /// several files asked for one after another are read at once.
    #[cfg(target_os = "linux")]
    #[allow(unsafe_code)]
    fn read_soon(file: &File, len: u64) {
        use std::os::fd::AsRawFd;
        const MOST: usize = 8 << 20;
        // a call reads no more than the device takes at once
        for piece in sends(0..usize::try_from(len).unwrap_or(MOST).min(MOST)) {
            let (at, n) = (piece.start, piece.len());
            // within MOST, which every `off_t` holds
            let (at, n) = (at as libc::off_t, n as libc::off_t);
            let (fd, advice) = (file.as_raw_fd(), libc::POSIX_FADV_WILLNEED);
            // SAFETY: a call on a descriptor that is open for as long as `file` is borrowed; it
            // takes no pointer, and a refusal changes nothing but speed
            let _ = unsafe { libc::posix_fadvise(fd, at, n, advice) };
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn read_soon(_: &File, _: u64) {}

    /// The whole file mapped read-only (its bytes, and the map itself for advice), or `None`
    /// when it cannot be (reads fall back to positional reads).
    ///
    /// The one `unsafe` operation outside FFI (invariant I12): a map is a view of the file that
    /// another process could change or truncate under it, which memmap2 cannot rule out. Slide
    /// files are not modified while open; positional reads instead would copy every tile out of
    /// the page cache.
    #[allow(unsafe_code)]
    fn map_file(file: &File) -> Option<(Bytes, Arc<Mmap>)> {
        // SAFETY: a read-only map of a file that is not modified while it is open (above)
        let m = Arc::new(unsafe { Mmap::map(file) }.ok()?);
        Some((Bytes::from_owner(MapView(Arc::clone(&m))), m))
    }

    /// The unit of the advice a mapped file gives the kernel. Advice of each range exactly made
    /// one small disk read per codeblock of an iSyntax tile (18 KiB on average, 2.7 times the
    /// reads through page faults, which the kernel read ahead about 110 KiB at a
    /// time): a cold read on a volume capped in operations per second ran at that cap. Whole
    /// 128 KiB windows read a little more and far fewer times.
    const ADVICE_WINDOW: usize = 128 << 10;

    /// `len` bytes from `start`, widened to whole [`ADVICE_WINDOW`]s inside a map of `map_len`
    /// bytes.
    fn advice_window(start: usize, len: usize, map_len: usize) -> Range<usize> {
        let end = start.saturating_add(len).min(map_len);
        let from = start - start % ADVICE_WINDOW;
        let to = end
            .checked_next_multiple_of(ADVICE_WINDOW)
            .unwrap_or(map_len)
            .min(map_len);
        from.min(to)..to
    }

    /// The most one `MADV_WILLNEED` asks for. The kernel reads at most its read-ahead size, or
    /// the device's largest request if larger (`force_page_cache_ra`: 256 KiB on the laptop's
    /// NVMe disk), of the range advised and drops the rest without a word: a 192 KiB
    /// uncompressed tile across three windows had its last 128 KiB read one page fault at a
    /// time. Two windows, as many as a window ahead ([`READ_AHEAD_MAX`]): the views of one
    /// or two windows keep one call each (each call costs about a microsecond when the pages
    /// are in memory already).
    const ADVICE_SEND: usize = 2 * ADVICE_WINDOW;

    /// `w` in pieces of at most [`ADVICE_SEND`] bytes.
    fn sends(w: Range<usize>) -> impl Iterator<Item = Range<usize>> {
        let mut at = w.start;
        std::iter::from_fn(move || {
            if at >= w.end {
                return None;
            }
            let next = at.saturating_add(ADVICE_SEND).min(w.end);
            let piece = at..next;
            at = next;
            Some(piece)
        })
    }

    /// How long [`Advised`] remembers the windows it advised.
    const ADVICE_MEMORY: Duration = Duration::from_secs(1);

    /// [`ADVICE_WINDOW`]s [`Advised`] remembers, from the start of the map: 1 TiB of a file
    /// (a bitmap of 1 MiB). Windows past it are advised every time.
    const ADVISED_UNITS: usize = 1 << 23;

    /// The windows a mapped file advised in the last [`ADVICE_MEMORY`]. A parser reads many
    /// small ranges of a few windows, and each advice was a system call: 57 of them in the warm
    /// open of a tiled TIFF, 19 consecutive repeats of 7 windows, which doubled the open's time.
    /// A scan or random reads over a resident file advised again at every read while only the
    /// last eight windows were remembered (1.6 calls a read). A window advised again
    /// within that time is skipped; one advised before (its pages may have been dropped) is not.
    #[derive(Default)]
    struct Advised {
        /// One bit per [`ADVICE_WINDOW`] of the map, set when advised since `since`; grown to
        /// the furthest window advised.
        units: Vec<u64>,
        /// When `units` was last cleared.
        since: Option<Instant>,
        /// The forward readers of the map.
        streams: Streams,
        /// The readers going forward at a stride.
        strides: Strides,
        /// The readers going backward.
        backs: Backs,
    }

    impl Advised {
        /// The part of `w` to advise at `now`: from its first window not advised in the last
        /// [`ADVICE_MEMORY`] to its last one (`None`: all were); remembers all of `w`. The
        /// windows advised already are not sent again: a view's own window and the window
        /// ahead of its reader overlap by one, which was advised twice (1041 calls a
        /// 50-tile VMU run, half of them repeats).
        fn not_advised(&mut self, w: &Range<usize>, now: Instant) -> Option<Range<usize>> {
            if w.is_empty() {
                return None;
            }
            match self.since {
                Some(t) if now.saturating_duration_since(t) < ADVICE_MEMORY => {}
                _ => {
                    self.units.iter_mut().for_each(|u| *u = 0);
                    self.since = Some(now);
                }
            }
            let first = w.start / ADVICE_WINDOW;
            let last = (w.end - 1) / ADVICE_WINDOW;
            if last >= ADVISED_UNITS {
                return Some(w.clone());
            }
            let words = last / 64 + 1;
            if self.units.len() < words {
                self.units.resize(words, 0);
            }
            // the first and last windows not advised yet
            let mut new: Option<(usize, usize)> = None;
            for unit in first..=last {
                let (word, bit) = (unit / 64, 1u64 << (unit % 64));
                if let Some(u) = self.units.get_mut(word)
                    && *u & bit == 0
                {
                    *u |= bit;
                    new = Some((new.map_or(unit, |n| n.0), unit));
                }
            }
            let (a, z) = new?;
            let start = (a * ADVICE_WINDOW).max(w.start);
            let end = (z + 1).saturating_mul(ADVICE_WINDOW).min(w.end);
            Some(start..end)
        }
    }

    /// Why a window was advised.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[cfg_attr(not(test), allow(dead_code, reason = "told apart by the tests only"))]
    enum Sent {
        /// The window of a view handed out, or of `advise(WillNeed)`.
        Own,
        /// Ahead of a reader ([`Streams`], [`Strides`], [`Backs`]).
        Ahead,
    }

    /// Forward readers followed by a mapped file at once (a scan over two columns of tiles is
    /// two of them).
    const READ_AHEAD_STREAMS: usize = 4;

    /// Forward readers a mapped file remembers after they lost their slot to other readers: a
    /// scan down a column of tiles of a level stored row by row (Leica, Trestle) carries each
    /// row's reader on once a column, after one read of each other row. The kernel kept them
    /// for page faults (a read-ahead mark in the page cache for each row); four slots lost
    /// each row before the scan came back to it (Leica-1, 15 rows a column), so nothing was
    /// read ahead and every read waited for its own window.
    const PARKED_READERS: usize = 16;

    /// Reads that carry one reader on without a gap before it is read ahead. One read alone
    /// (a large region, a run of strips) is never a reader going on, however many chunks it
    /// takes; random reads of a small level continue one another without a gap only by chance
    /// (the gate's svs and isyntax-v2 reads, replayed).
    const READ_AHEAD_AFTER: u32 = 6;

    /// A view continues a reader when it starts within this many of the reader's recent view
    /// lengths of its furthest end (and within one [`ADVICE_WINDOW`] at least): eight reads in
    /// flight finish out of order over eight views.
    const NEAR_VIEWS: usize = 8;

    /// Views of reads in flight a reader keeps past the part it has read without a gap, until
    /// the views before them come.
    const PENDING_VIEWS: usize = 8;

    /// A view that starts inside the page where a reader's part without a gap ends carries it
    /// on: TIFF writers start each chunk on a word (a byte of padding after an odd one), and the
    /// kernel reads that page anyway.
    const GAP_PAGE: usize = 4096;

    /// The largest window read ahead of a reader at once; the advice ahead of it stays between
    /// one and two of them. The first window ahead is one [`ADVICE_WINDOW`], then they double
    /// up to this, as the kernel's read-ahead grows.
    const READ_AHEAD_MAX: usize = 2 * ADVICE_WINDOW;

    /// The forward readers of a mapped file, to read ahead of them.
    ///
    /// The kernel reads ahead of a reader of a map by itself: a page fault reads the 128 KiB
    /// around it and marks a page near the end, and a touch of the marked page starts the read
    /// of the next window without waiting. `MADV_WILLNEED` marks no page, so the windows
    /// [`LocalBlob`] advises are read and nothing after them: a scan's next tiles were read
    /// only when their own window was advised, as they were needed. These streams play the
    /// kernel's part. A view near a reader moves it: it starts within [`NEAR_VIEWS`] of the
    /// reader's recent view lengths (one [`ADVICE_WINDOW`] at least) of its furthest end, or
    /// inside the advice ahead of it, since reads in flight finish out of order. A reader counts
    /// the reads that carry on the part it has read without a gap (a gap inside the page where
    /// that part ends, [`GAP_PAGE`], is none): a view past a gap waits among
    /// its [`PENDING_VIEWS`] until the views before it come, and the views of one read count once
    /// (one read is one batch, [`Blob::try_get_batch`]; a `try_get` alone is a read of its own).
    /// After [`READ_AHEAD_AFTER`] reads, the windows after the reader are advised before it gets
    /// there; from then on a gap keeps it going. So one read alone, however large, advises
    /// nothing past its own windows. A view near no reader (a jump, a random read) takes a free
    /// slot, else the one least recently used, and advises nothing more than its own window.
    /// The reader in the slot taken is parked ([`PARKED_READERS`]); a view near no reader in a
    /// slot that carries a parked one on past its end (not a view inside what it has read)
    /// takes it back, with its count, into the slot least recently used.
    #[derive(Default)]
    struct Streams {
        slots: [Stream; READ_AHEAD_STREAMS],
        /// Readers that lost their slot, the least recently used replaced first.
        parked: [Stream; PARKED_READERS],
        /// Views handed out, to tell the slot least recently used.
        clock: u64,
        /// Reads handed out, to number them.
        reads: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct Stream {
        /// The furthest end of a view handed out.
        end: usize,
        /// Until the reader is read ahead: the end of the part it has read without a gap.
        done: usize,
        /// Views past `done` (start, end, read), each waiting for the gap before it to close;
        /// `start == end`: none.
        pending: [(usize, usize, u64); PENDING_VIEWS],
        /// Reads that carried `done` on, the last one `read`.
        reads: u32,
        read: u64,
        /// The length of its recent views: the longest, shrinking by an eighth a view.
        view: usize,
        /// Advice reaches this offset (a window boundary or the end of the map).
        ahead: usize,
        /// The last window advised ahead; 0 before the first.
        size: usize,
        /// The view that last moved or matched it; 0: a free slot.
        used: u64,
    }

    impl Stream {
        /// Whether the view of `len` bytes at `start` continues this reader.
        fn near(&self, start: usize, len: usize) -> bool {
            let slack = NEAR_VIEWS
                .saturating_mul(self.view.max(len))
                .max(ADVICE_WINDOW);
            let reach = self.end.saturating_add(slack);
            let reach = if self.size > 0 {
                reach.max(self.ahead)
            } else {
                reach
            };
            self.used > 0 && start.saturating_add(slack) >= self.end && start <= reach
        }

        /// `read` carried the reader on: counted once.
        fn carried(&mut self, read: u64) {
            if read != self.read {
                self.reads = self.reads.saturating_add(1);
                self.read = read;
            }
        }

        /// Where a view must start to carry on the part read without a gap: the end of the page
        /// it ends in ([`GAP_PAGE`]).
        fn reach(&self) -> usize {
            self.done
                .checked_next_multiple_of(GAP_PAGE)
                .unwrap_or(usize::MAX)
        }

        /// The view `start..end` of `read`, before the reader is read ahead: the part read
        /// without a gap grows, or the view waits past it.
        fn count(&mut self, start: usize, end: usize, read: u64) {
            if start <= self.reach() && end > self.done {
                self.done = end;
                self.carried(read);
                // the views that waited for this one
                loop {
                    let reach = self.reach();
                    let Some(p) = self.pending.iter_mut().find(|p| p.0 < p.1 && p.0 <= reach)
                    else {
                        break;
                    };
                    let (_, p_end, p_read) = std::mem::take(p);
                    if p_end > self.done {
                        self.done = p_end;
                        self.carried(p_read);
                    }
                }
            } else if start > self.reach() {
                if let Some(free) = self.pending.iter_mut().find(|p| p.0 >= p.1) {
                    *free = (start, end, read);
                } else {
                    // a gap that does not close: the count starts again from this view
                    self.done = end;
                    self.pending = Default::default();
                    self.reads = 1;
                    self.read = read;
                }
            }
        }
    }

    impl Streams {
        /// The view `start..end` of a map of `map_len` bytes is handed out for `read` (`None`:
        /// a new read, numbered here): the window to advise ahead of its reader, if one is due.
        fn handed_out(
            &mut self,
            start: usize,
            end: usize,
            read: &mut Option<u64>,
            map_len: usize,
        ) -> Option<Range<usize>> {
            if start >= end || end > map_len {
                return None;
            }
            let read = *read.get_or_insert_with(|| {
                self.reads = self.reads.wrapping_add(1);
                self.reads
            });
            self.clock = self.clock.saturating_add(1);
            let len = end - start;
            // the view's own window is advised anyway: the reader is ahead to its end
            let own_end = advice_window(start, len, map_len).end;
            let at = match self.slots.iter().position(|s| s.near(start, len)) {
                Some(at) => at,
                None => {
                    // a free slot has `used == 0`
                    let lru = (0..READ_AHEAD_STREAMS)
                        .min_by_key(|&i| self.slots[i].used)
                        .unwrap_or(0);
                    let back = self
                        .parked
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| {
                            p.near(start, len)
                                && start.saturating_add(GAP_PAGE) >= p.end
                                && end > p.end
                        })
                        .max_by_key(|(_, p)| p.used)
                        .map(|(i, _)| i);
                    match back {
                        // the parked reader goes on in the slot, which goes on below
                        Some(i) => {
                            let taken = std::mem::take(&mut self.parked[i]);
                            let out = std::mem::replace(&mut self.slots[lru], taken);
                            self.park(out);
                            lru
                        }
                        // a new reader, which advises nothing yet
                        None => {
                            let new = Stream {
                                end,
                                done: end,
                                pending: Default::default(),
                                reads: 1,
                                read,
                                view: len,
                                ahead: own_end,
                                size: 0,
                                used: self.clock,
                            };
                            let out = std::mem::replace(&mut self.slots[lru], new);
                            self.park(out);
                            return None;
                        }
                    }
                }
            };
            let s = &mut self.slots[at];
            s.used = self.clock;
            s.view = len.max(s.view - s.view / 8);
            let going = s.size > 0;
            if !going {
                s.count(start, end, read);
            }
            // a repeat, or a concurrent reader a little behind: nothing new
            if end <= s.end {
                return None;
            }
            s.end = end;
            s.ahead = s.ahead.max(own_end);
            let lead = s.ahead.saturating_sub(s.end);
            if (!going && s.reads < READ_AHEAD_AFTER)
                || s.ahead >= map_len
                || lead >= s.size.max(ADVICE_WINDOW)
            {
                return None;
            }
            let size = if s.size == 0 {
                ADVICE_WINDOW
            } else {
                s.size.saturating_mul(2).min(READ_AHEAD_MAX)
            };
            let w = s.ahead..s.ahead.saturating_add(size).min(map_len);
            s.ahead = w.end;
            s.size = size;
            Some(w)
        }

        /// Keeps `out`, a reader that lost its slot, in a free place of [`Self::parked`], else in
        /// the place of the parked reader least recently used. A free slot is no reader.
        fn park(&mut self, out: Stream) {
            if out.used == 0 {
                return;
            }
            if let Some(p) = self.parked.iter_mut().min_by_key(|p| p.used) {
                *p = out;
            }
        }
    }

    /// Readers going forward at a stride followed by a mapped file at once.
    const STRIDE_READERS: usize = 4;

    /// Views at one stride before the views after them are advised: random reads fall at one
    /// stride six times in a row only by chance (none in the gate's random and viewer reads,
    /// replayed).
    const STRIDE_AFTER: u32 = 6;

    /// The views after a strided reader's view advised at once.
    const STRIDE_LEAD: usize = 2;

    /// The shortest stride: views closer than a window share their windows, and a reader
    /// without gaps is one of [`Streams`].
    const STRIDE_MIN: usize = ADVICE_WINDOW;

    /// The longest stride (a row of a level 64K pixels wide of 256 KiB tiles).
    const STRIDE_MAX: usize = 16 << 20;

    /// A view is at the reader's stride within this fraction of it, a page at least: rows of
    /// a level differ in size (Huron rows 130 to 155 KB apart). The stride followed is the
    /// mean of the last one and the distance seen.
    const STRIDE_SLACK: usize = 6;

    /// The most a view may be off its reader's stride: tiles differ in size by tens of KB, and
    /// random reads of a level fall within a sixth of a stride of several MB by chance (the
    /// gate's huron random and svs viewer reads, replayed).
    const STRIDE_SLACK_MAX: usize = 32 << 10;

    /// Reads in flight finish out of order: a reader that has taken three views at its stride
    /// goes on with a view up to this many strides after it, and a view up to this many
    /// strides behind it changes nothing.
    const STRIDE_IN_FLIGHT: usize = 4;

    /// Readers going forward at a stride: a column of tiles of a level stored row by row (a
    /// Huron band, an ARGOS level), read column by column by a scan. Each view is a tile of
    /// the next row, one row of the level after the last, so [`Streams`] sees no reader going
    /// on; the kernel followed each row's pages by itself (a page fault reads around and marks
    /// a page ahead, `MADV_WILLNEED` marks none). A reader's stride is the distance from its
    /// first view to the view right after it (at least [`STRIDE_MIN`], with a gap between
    /// them); views of other reads, each one stride after the last (within [`STRIDE_SLACK`]),
    /// carry it on; after [`STRIDE_AFTER`] views the windows of the next [`STRIDE_LEAD`] views
    /// are advised, each once. A view near no reader takes a free slot, else the one least
    /// recently used, and advises nothing.
    #[derive(Default)]
    struct Strides {
        slots: [Strided; STRIDE_READERS],
        /// Views handed out, to tell the slot least recently used.
        clock: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct Strided {
        /// Start and length of the reader's last view, and the read it was for.
        at: usize,
        len: usize,
        read: u64,
        /// The distance between its views; 0 after one view.
        stride: usize,
        /// Views at the stride.
        views: u32,
        /// Advice ahead of it reaches this offset.
        ahead: usize,
        /// The largest distance seen between a view and where its stride put it.
        dev: usize,
        /// The view that last moved or matched it; 0: a free slot.
        used: u64,
    }

    impl Strided {
        /// Whether `d` bytes after the reader's last view, a view is at `k` of its strides
        /// (`k` from 1 to `max`).
        fn at_stride(&self, d: usize, max: usize) -> bool {
            let st = self.stride;
            let slack = (st / STRIDE_SLACK).clamp(GAP_PAGE, STRIDE_SLACK_MAX);
            let k = (d.saturating_add(st / 2) / st).clamp(1, max);
            d >= self.len.saturating_add(GAP_PAGE) && d.abs_diff(st.saturating_mul(k)) <= slack
        }
    }

    impl Strides {
        /// The view `start..end` of `read` in a map of `map_len` bytes is handed out: the
        /// windows to advise ahead of its reader, if due.
        fn handed_out(
            &mut self,
            start: usize,
            end: usize,
            read: u64,
            map_len: usize,
        ) -> [Option<Range<usize>>; STRIDE_LEAD] {
            let mut out = [const { None }; STRIDE_LEAD];
            if start >= end || end > map_len {
                return out;
            }
            self.clock = self.clock.saturating_add(1);
            let clock = self.clock;
            // another view of a read a reader has taken (a region across two tiles)
            if self.slots.iter().any(|s| s.used > 0 && s.read == read) {
                return out;
            }
            let len = end - start;
            let going = |s: &Strided| s.used > 0 && s.stride > 0;
            let found = self.slots.iter().position(|s| {
                going(s) && start > s.at && {
                    let max = if s.views >= 3 { STRIDE_IN_FLIGHT } else { 1 };
                    s.at_stride(start - s.at, max)
                }
            });
            let i = if let Some(i) = found {
                let s = &mut self.slots[i];
                let max = if s.views >= 3 { STRIDE_IN_FLIGHT } else { 1 };
                let d = start - s.at;
                let k = (d.saturating_add(s.stride / 2) / s.stride).clamp(1, max);
                s.dev = s.dev.max((d / k).abs_diff(s.stride));
                s.stride = s.stride.saturating_add(d / k) / 2;
                s.views = s.views.saturating_add(1);
                i
            } else {
                // a read in flight finishing late
                if let Some(s) = self.slots.iter_mut().find(|s| {
                    going(s)
                        && s.views >= 3
                        && start < s.at
                        && s.at - start <= s.stride.saturating_mul(STRIDE_IN_FLIGHT)
                }) {
                    s.used = clock;
                    return out;
                }
                // the second view of a reader, right after its first: its stride
                let second = self.slots.iter().position(|s| {
                    s.used > 0 && s.used == clock - 1 && s.stride == 0 && start > s.at && {
                        let d = start - s.at;
                        d >= s.len.saturating_add(GAP_PAGE).max(STRIDE_MIN) && d <= STRIDE_MAX
                    }
                });
                match second {
                    Some(i) => {
                        let s = &mut self.slots[i];
                        s.stride = start - s.at;
                        s.views = 2;
                        i
                    }
                    None => {
                        // a free slot has `used == 0`
                        if let Some(slot) = self.slots.iter_mut().min_by_key(|s| s.used) {
                            *slot = Strided {
                                at: start,
                                len,
                                read,
                                used: clock,
                                ..Strided::default()
                            };
                        }
                        return out;
                    }
                }
            };
            let s = &mut self.slots[i];
            s.at = start;
            s.len = len;
            s.read = read;
            s.used = clock;
            if s.views < STRIDE_AFTER {
                return out;
            }
            for (k, slot) in (1..=STRIDE_LEAD).zip(out.iter_mut()) {
                let Some(next) = s
                    .stride
                    .checked_mul(k)
                    .and_then(|d| start.checked_add(d))
                    .filter(|&n| n < map_len)
                else {
                    break;
                };
                // the next tiles are a stride away, give or take what the rows differed so far
                let slack = s.dev.max(GAP_PAGE);
                let w = advice_window(
                    next.saturating_sub(slack),
                    len.saturating_add(slack.saturating_mul(2)),
                    map_len,
                );
                if w.end <= s.ahead {
                    continue;
                }
                let w = w.start.max(s.ahead)..w.end;
                s.ahead = w.end;
                *slot = Some(w);
            }
            out
        }
    }

    /// Readers going backward followed by a mapped file at once.
    const BACK_READERS: usize = 4;

    /// Reads that carry a backward reader on before the window below it is advised: a viewer's
    /// reads went backward without a gap six and seven times in a row (the gate's philips
    /// viewer reads, replayed), eight times in none of the gate's random and viewer reads.
    const BACK_AFTER: u32 = 8;

    /// The window below a backward reader is advised once its views start within this of the
    /// advice: a quarter window, about seven Philips tiles of 4.6 KB before the reader needs
    /// it. Half a window (as far below a page fault as the kernel reads around it) waited as
    /// little in the gate's philips scan replayed, but advised twice the windows, two thirds of
    /// them never read: a column often ends less than half a window above a boundary.
    const BACK_LEAD: usize = ADVICE_WINDOW / 4;

    /// Readers going backward without a gap: a column of tiles stored bottom-up (Philips stores
    /// every other column of a level so) read top-down by a scan. Each view ends where the
    /// reader's last one starts (within the page it starts in, [`GAP_PAGE`]), so [`Streams`]
    /// sees no reader going on. The kernel reads around a page fault, half a window below it,
    /// and page faults read such a column ahead; the window [`LocalBlob`] advises
    /// for a view ends where the view's window starts, and a column crossing a window boundary
    /// downward waited for the window below. After [`BACK_AFTER`] reads, the window below the
    /// reader's advice is advised once its views come within [`BACK_LEAD`] of it. A view inside
    /// what a reader has read (a read in flight finishing late) changes nothing; a view near no
    /// reader takes a free slot, else the one least recently used, and advises nothing.
    #[derive(Default)]
    struct Backs {
        slots: [Back; BACK_READERS],
        /// Views handed out, to tell the slot least recently used.
        clock: u64,
    }

    #[derive(Clone, Copy, Default)]
    struct Back {
        /// The start of its lowest view and the end of its first: what it has read.
        low: usize,
        high: usize,
        /// Reads that carried it on, the last one `read`.
        reads: u32,
        read: u64,
        /// Advice below it reaches down to this offset (a window boundary).
        ahead: usize,
        /// The view that last moved or matched it; 0: a free slot.
        used: u64,
    }

    impl Backs {
        /// The view `start..end` of `read` in a map of `map_len` bytes is handed out: the window
        /// to advise below its reader, if one is due.
        fn handed_out(
            &mut self,
            start: usize,
            end: usize,
            read: u64,
            map_len: usize,
        ) -> Option<Range<usize>> {
            if start >= end || end > map_len {
                return None;
            }
            self.clock = self.clock.saturating_add(1);
            let clock = self.clock;
            // the view's own window is advised anyway: the advice below the reader starts there
            let own = start - start % ADVICE_WINDOW;
            if let Some(b) = self
                .slots
                .iter_mut()
                .find(|b| b.used > 0 && b.low <= start && end <= b.high)
            {
                b.used = clock;
                return None;
            }
            let Some(b) = self.slots.iter_mut().find(|b| {
                b.used > 0
                    && start < b.low
                    && end >= b.low - b.low % GAP_PAGE
                    && end <= b.low.saturating_add(GAP_PAGE)
            }) else {
                // a free slot has `used == 0`
                if let Some(slot) = self.slots.iter_mut().min_by_key(|b| b.used) {
                    *slot = Back {
                        low: start,
                        high: end,
                        reads: 1,
                        read,
                        ahead: own,
                        used: clock,
                    };
                }
                return None;
            };
            b.used = clock;
            b.low = start;
            if read != b.read {
                b.reads = b.reads.saturating_add(1);
                b.read = read;
            }
            b.ahead = b.ahead.min(own);
            if b.reads < BACK_AFTER || b.ahead == 0 || start - b.ahead >= BACK_LEAD {
                return None;
            }
            // `ahead` is a window boundary: the window below it is whole
            let w = b.ahead.saturating_sub(ADVICE_WINDOW)..b.ahead;
            b.ahead = w.start;
            Some(w)
        }
    }

    /// The owner of the bytes of a map.
    struct MapView(Arc<Mmap>);

    impl AsRef<[u8]> for MapView {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    /// The version of a local file from its metadata: device, inode, size, modification and
    /// status-change times. On Windows: size, last-write and creation times (100 ns ticks as
    /// ns), no device or file index (the slide is then named by its canonical path). `None`
    /// elsewhere, where versions cannot be told apart.
    fn version_of(m: &std::fs::Metadata) -> Option<Version> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
            Some(Version::Local {
                dev: m.dev(),
                ino: m.ino(),
                len: m.len(),
                mtime: ns(m.mtime(), m.mtime_nsec()),
                ctime: ns(m.ctime(), m.ctime_nsec()),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let ns = |ticks: u64| i128::from(ticks) * 100;
            Some(Version::Local {
                dev: 0,
                ino: 0,
                len: m.file_size(),
                mtime: ns(m.last_write_time()),
                ctime: ns(m.creation_time()),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = m;
            None
        }
    }

    #[cfg(unix)]
    fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }

    #[cfg(windows)]
    fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            match file.seek_read(buf, offset) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    buf = &mut buf[n..];
                    offset = offset
                        .checked_add(n as u64)
                        .ok_or(std::io::ErrorKind::InvalidInput)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::{io::Write, sync::Arc};

        use lamelle_testkit::slides::TempDir;

        use super::*;
        use crate::core::{
            io::{read, read_many},
            task::block_on,
        };

        fn write(path: &Path, bytes: &[u8]) {
            File::create(path).unwrap().write_all(bytes).unwrap();
        }

        fn pattern(n: usize) -> Vec<u8> {
            (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
        }

        /// The slide's own path may be a link to a directory (a DICOM series opened through
        /// one); another path is not followed.
        #[cfg(unix)]
        #[test]
        fn a_slide_directory_through_a_link() {
            let dir = TempDir::new("dirlink");
            std::fs::create_dir_all(dir.join("series")).unwrap();
            std::os::unix::fs::symlink(dir.join("series"), dir.join("link")).unwrap();
            let (own, name) =
                LocalDir::for_slide(&dir.join("link"), LocalOptions::default()).unwrap();
            assert!(block_on(own.is_dir(&name)).unwrap());
            let other = LocalDir::new(&*dir, LocalOptions::default());
            assert!(!block_on(other.is_dir("link")).unwrap());
            assert!(block_on(other.is_dir("series")).unwrap());
        }

        /// A file removed between the reading of its directory and the look at its size is left
        /// out: the files beside it are still listed.
        #[test]
        fn a_file_removed_while_listed_is_left_out() {
            let dir = TempDir::new("vanishing");
            for name in ["a.dcm", "gone.tmp", "z.dcm"] {
                write(&dir.join(name), b"123");
            }
            let mut local = LocalDir::new(&*dir, LocalOptions::default());
            local.before_stat = Some(|path| {
                if path.ends_with("gone.tmp") {
                    std::fs::remove_file(path).unwrap();
                }
            });
            let names: Vec<String> = block_on(local.list("", 10))
                .unwrap()
                .into_iter()
                .map(|e| e.path)
                .collect();
            assert_eq!(names, ["a.dcm", "z.dcm"]);
        }

        /// A window advised within [`ADVICE_MEMORY`] is not advised again, however many
        /// others were (a scan advised again at every read); a wider one, one advised
        /// before that time, an empty one and one past the bitmap are handled as such.
        #[test]
        fn recent_advice_is_not_repeated() {
            let mut a = Advised::default();
            let t0 = Instant::now();
            let w = |i: usize| i * ADVICE_WINDOW..(i + 1) * ADVICE_WINDOW;
            assert_eq!(a.not_advised(&w(0), t0), Some(w(0)));
            assert_eq!(a.not_advised(&w(0), t0), None, "the same window again");
            assert_eq!(
                a.not_advised(&(0..3 * ADVICE_WINDOW), t0),
                Some(ADVICE_WINDOW..3 * ADVICE_WINDOW),
                "wider than any remembered: its windows not advised yet only"
            );
            assert_eq!(a.not_advised(&w(1), t0), None, "inside a remembered window");
            assert_eq!(a.not_advised(&(5..5), t0), None, "nothing to advise");
            for i in 3..1000 {
                assert_eq!(a.not_advised(&w(i), t0), Some(w(i)));
            }
            assert_eq!(
                a.not_advised(&w(0), t0),
                None,
                "remembered after many others"
            );
            let later = t0 + ADVICE_MEMORY;
            assert_eq!(
                a.not_advised(&w(0), later),
                Some(w(0)),
                "forgotten once the time passed"
            );
            assert_eq!(a.not_advised(&w(0), later), None);
            // a 32-bit target has no window past the bitmap: it covers the address space
            if cfg!(target_pointer_width = "64") {
                let far = w(ADVISED_UNITS);
                assert_eq!(
                    a.not_advised(&far, later),
                    Some(far.clone()),
                    "past the bitmap: always"
                );
                assert_eq!(a.not_advised(&far, later), Some(far.clone()));
            }
            assert!(
                a.units.len() <= ADVISED_UNITS / 64,
                "the bitmap stays bounded"
            );
        }

        /// The part of a range sent is from its first window not advised to its last one: cut
        /// at the end, kept whole over a hole (the advised window inside is sent again), kept
        /// inside a range that does not start or end on a window, and the whole range when it
        /// reaches past the bitmap (nothing of it remembered).
        #[test]
        fn advice_is_cut_to_the_windows_not_advised() {
            let t0 = Instant::now();
            let w = |i: usize| i * ADVICE_WINDOW..(i + 1) * ADVICE_WINDOW;
            let mut a = Advised::default();
            assert_eq!(a.not_advised(&w(2), t0), Some(w(2)));
            assert_eq!(
                a.not_advised(&(0..3 * ADVICE_WINDOW), t0),
                Some(0..2 * ADVICE_WINDOW),
                "its last window advised: cut at the end"
            );
            let mut a = Advised::default();
            assert_eq!(a.not_advised(&w(1), t0), Some(w(1)));
            assert_eq!(
                a.not_advised(&(0..3 * ADVICE_WINDOW), t0),
                Some(0..3 * ADVICE_WINDOW),
                "a hole in the middle: one range, the hole sent again"
            );
            assert_eq!(a.not_advised(&(0..3 * ADVICE_WINDOW), t0), None);
            let mut a = Advised::default();
            let odd = 100..ADVICE_WINDOW + 50;
            assert_eq!(
                a.not_advised(&odd, t0),
                Some(odd.clone()),
                "within the range"
            );
            assert_eq!(
                a.not_advised(&(ADVICE_WINDOW + 10..2 * ADVICE_WINDOW + 5), t0),
                Some(2 * ADVICE_WINDOW..2 * ADVICE_WINDOW + 5),
                "from its first new window to its end"
            );
            assert_eq!(a.not_advised(&(50..2 * ADVICE_WINDOW + 1), t0), None);
            // past the bitmap's end; a 32-bit map cannot reach it
            if let Some(edge) = ADVISED_UNITS.checked_mul(ADVICE_WINDOW) {
                let mut a = Advised::default();
                let across = edge - ADVICE_WINDOW..edge + ADVICE_WINDOW;
                assert_eq!(a.not_advised(&across, t0), Some(across.clone()), "whole");
                assert_eq!(a.not_advised(&across, t0), Some(across.clone()), "again");
                assert_eq!(
                    a.not_advised(&w(ADVISED_UNITS - 1), t0),
                    Some(w(ADVISED_UNITS - 1)),
                    "a range across the end remembers nothing"
                );
                assert_eq!(a.not_advised(&w(ADVISED_UNITS - 1), t0), None);
                assert!(a.units.len() <= ADVISED_UNITS / 64);
            }
        }

        /// [`READ_AHEAD_MAX`], written out so that a change of the constant fails here.
        const CAP: usize = 256 << 10;

        /// `n` views of `len` bytes from `from`, one after the other.
        fn forward(from: usize, len: usize, n: usize) -> Vec<Range<usize>> {
            (0..n)
                .map(|i| from + i * len..from + (i + 1) * len)
                .collect()
        }

        /// The windows [`Streams`] advises ahead for `views` of a map of `map_len` bytes, each
        /// view a read of its own, with the index of the view that made it due.
        fn ahead_of(views: &[Range<usize>], map_len: usize) -> Vec<(usize, Range<usize>)> {
            let reads: Vec<_> = views.iter().cloned().enumerate().collect();
            ahead_of_reads(&reads, map_len).0
        }

        /// As [`ahead_of`], each view with the read it is for (views of one read share its
        /// label), and the streams after the last view.
        fn ahead_of_reads(
            views: &[(usize, Range<usize>)],
            map_len: usize,
        ) -> (Vec<(usize, Range<usize>)>, Streams) {
            let mut s = Streams::default();
            let mut reads = std::collections::HashMap::new();
            let got = views
                .iter()
                .enumerate()
                .filter_map(|(i, (label, v))| {
                    let read = reads.entry(*label).or_insert(None);
                    s.handed_out(v.start, v.end, read, map_len).map(|w| (i, w))
                })
                .collect();
            (got, s)
        }

        /// The next number of a xorshift sequence.
        fn xorshift(x: &mut u64) -> u64 {
            *x ^= *x << 13;
            *x ^= *x >> 7;
            *x ^= *x << 17;
            *x
        }

        /// Each window ahead starts where the one before ended, on a window boundary.
        fn assert_contiguous(got: &[(usize, Range<usize>)], map_len: usize) {
            for pair in got.windows(2) {
                assert_eq!(pair[0].1.end, pair[1].1.start, "{got:?}");
            }
            assert_windows(got, map_len);
        }

        /// Windows ahead go forward without overlapping, each whole windows of at most
        /// [`READ_AHEAD_MAX`], inside the file.
        fn assert_windows(got: &[(usize, Range<usize>)], map_len: usize) {
            for pair in got.windows(2) {
                assert!(pair[0].1.end <= pair[1].1.start, "{got:?}");
            }
            for (_, w) in got {
                assert_eq!(w.start % ADVICE_WINDOW, 0, "{w:?}");
                assert!(w.end % ADVICE_WINDOW == 0 || w.end == map_len, "{w:?}");
                assert!(w.len() <= CAP && !w.is_empty(), "{w:?}");
                assert!(w.end <= map_len, "{w:?}");
            }
        }

        /// A reader going forward through the file is read ahead from its sixth view: one
        /// window first, then windows of [`READ_AHEAD_MAX`], each before the reader needs it,
        /// never more than two of them ahead, and nothing past the end of the file.
        #[test]
        fn a_forward_reader_is_read_ahead() {
            let map_len = 3 * 1024 * 1024 + 5000;
            let views = forward(0, 10_000, map_len / 10_000);
            let got = ahead_of(&views, map_len);
            assert_eq!(got[0], (5, ADVICE_WINDOW..2 * ADVICE_WINDOW));
            assert_eq!(
                got[1].1,
                2 * ADVICE_WINDOW..2 * ADVICE_WINDOW + READ_AHEAD_MAX
            );
            assert_contiguous(&got, map_len);
            assert!(
                got[2..]
                    .iter()
                    .all(|(_, w)| w.len() == READ_AHEAD_MAX || w.end == map_len)
            );
            assert_eq!(got.last().unwrap().1.end, map_len, "read ahead to the end");
            // every view past the first window was advised before it was handed out, and the
            // advice never ran more than two windows ahead of the reader
            let mut advised = ADVICE_WINDOW;
            let mut due = got.iter().peekable();
            for (i, v) in views.iter().enumerate() {
                if v.start >= ADVICE_WINDOW {
                    assert!(
                        v.end <= advised,
                        "view {i} {v:?} not advised ahead ({advised})"
                    );
                }
                while let Some((_, w)) = due.next_if(|(at, _)| *at == i) {
                    advised = w.end;
                }
                assert!(advised - v.end <= 2 * READ_AHEAD_MAX, "view {i}: {advised}");
            }
        }

        /// A jump forgets the reader's pace: the views after it are a new reader, read ahead
        /// from its sixth view and from one window again.
        #[test]
        fn a_jump_starts_over() {
            let map_len = 8 << 20;
            let mut views = forward(0, 10_000, 40);
            views.extend(forward(5 << 20, 10_000, 40));
            let got = ahead_of(&views, map_len);
            let (before, after): (Vec<_>, Vec<_>) = got.into_iter().partition(|(i, _)| *i < 40);
            assert!(!before.is_empty());
            assert_eq!(
                after[0],
                (45, (5 << 20) + ADVICE_WINDOW..(5 << 20) + 2 * ADVICE_WINDOW),
                "not before the sixth view after the jump, one window first"
            );
            assert_contiguous(&after, map_len);
        }

        /// Views with gaps between them (iSyntax codeblocks of one tile), or runs of five
        /// views between gaps, are not read ahead; once a reader is read ahead, a gap (reads in
        /// flight finishing out of order) does not stop it.
        #[test]
        fn a_reader_with_gaps_is_read_ahead_only_once_it_is_going() {
            let map_len = 4 << 20;
            let gapped: Vec<_> = (0..300).map(|i| i * 14_096..i * 14_096 + 10_000).collect();
            assert_eq!(ahead_of(&gapped, map_len), []);
            let runs: Vec<_> = (0..60)
                .flat_map(|r| forward(r * 60_000, 10_000, 5))
                .collect();
            assert_eq!(ahead_of(&runs, map_len), []);
            let mut going = forward(0, 10_000, 6);
            going.extend((0..200).map(|i| 64_096 + i * 14_096..64_096 + i * 14_096 + 10_000));
            let got = ahead_of(&going, map_len);
            assert_eq!(got[0].0, 5);
            assert_contiguous(&got, map_len);
            assert!(got.last().unwrap().1.end >= going.last().unwrap().end);
        }

        /// A reader going backward, or reading one range again, is never read ahead, and a
        /// view behind a reader neither advises nor changes what the reader advises next.
        #[test]
        fn a_backward_reader_is_not_read_ahead() {
            let map_len = 4 << 20;
            let mut back = forward(0, 10_000, 300);
            back.reverse();
            assert_eq!(ahead_of(&back, map_len), []);
            // a range read again and again (a table) does not move a reader either
            assert_eq!(ahead_of(&vec![0..10_000; 20], map_len), []);
            let ahead = forward(0, 10_000, 60);
            let mut with_one_behind = ahead.clone();
            with_one_behind.insert(30, 200_000..210_000);
            let want: Vec<_> = ahead_of(&ahead, map_len)
                .into_iter()
                .map(|(i, w)| (if i >= 30 { i + 1 } else { i }, w))
                .collect();
            assert_eq!(ahead_of(&with_one_behind, map_len), want);
        }

        /// Random reads, and reads across the rows of a file stored column by column (a viewer
        /// on an Aperio slide), are never read ahead: they advise their own windows.
        #[test]
        fn random_reads_are_not_read_ahead() {
            let map_len = 1 << 30;
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let mut random = Vec::new();
            for _ in 0..20_000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let start = (x % (map_len as u64 - 50_000)) as usize;
                random.push(start..start + 2_000 + (x >> 40) as usize % 40_000);
            }
            assert_eq!(ahead_of(&random, map_len), []);
            // 300 columns of 119 tiles of 9,400 bytes, read row by row
            let across: Vec<_> = (0..119)
                .flat_map(|row| (0..300).map(move |col| (col * 119 + row) * 9_400))
                .map(|s| s..s + 9_400)
                .collect();
            assert_eq!(ahead_of(&across, map_len), []);
        }

        /// No window ahead is larger than [`READ_AHEAD_MAX`], with views larger than a window
        /// too, and the advice stops at the end of the file.
        #[rstest::rstest]
        #[case::small_views(3_000)]
        #[case::views_of_a_window(ADVICE_WINDOW)]
        #[case::views_larger_than_the_cap(300_000)]
        fn read_ahead_is_capped(#[case] view: usize) {
            let map_len = 5 * 1024 * 1024 + 777;
            let views = forward(0, view, map_len / view);
            let got = ahead_of(&views, map_len);
            assert!(!got.is_empty());
            // a view larger than the windows ahead outruns them: its own window covers the gap
            if view <= ADVICE_WINDOW {
                assert_contiguous(&got, map_len);
            } else {
                assert_windows(&got, map_len);
            }
            assert!(got.iter().all(|(_, w)| w.len() <= CAP));
            assert!(got.iter().all(|(_, w)| w.end <= map_len));
        }

        /// Two readers taking turns (a scan over two columns of tiles) are both read ahead,
        /// each in its own part of the file.
        #[test]
        fn interleaved_readers_are_both_read_ahead() {
            let map_len = 8 << 20;
            let a = forward(0, 10_000, 100);
            let b = forward(3 << 20, 10_000, 100);
            let views: Vec<_> = a.into_iter().zip(b).flat_map(|(x, y)| [x, y]).collect();
            let got = ahead_of(&views, map_len);
            let (in_a, in_b): (Vec<_>, Vec<_>) =
                got.into_iter().partition(|(_, w)| w.start < 3 << 20);
            assert!(in_a.len() >= 3 && in_b.len() >= 3, "{in_a:?} {in_b:?}");
            assert_contiguous(&in_a, map_len);
            assert_contiguous(&in_b, map_len);
        }

        /// A scan down the columns of a level stored row by row (Leica-1: 15 rows a column, two
        /// tiles a read) carries each row's reader on once a column, after a read of every other
        /// row: each row is read ahead from its sixth read, in its own part of the file. Rows of
        /// unequal lengths, as compressed rows are. Four slots alone lost every row (nothing
        /// read ahead); more rows than readers are kept are not read ahead.
        #[test]
        fn rows_read_once_a_column_are_each_read_ahead() {
            let tile = 90_000;
            let rows = |n: usize| -> Vec<usize> {
                (0..n)
                    .scan(0, |at, r| {
                        let row = *at;
                        *at += 40 * tile + r * 37_000;
                        Some(row)
                    })
                    .collect()
            };
            let column_pass = |starts: &[usize]| -> Vec<Range<usize>> {
                (0..30)
                    .flat_map(|col| starts.iter().map(move |row| row + col * tile))
                    .map(|s| s..s + tile)
                    .collect()
            };
            let starts = rows(15);
            let map_len = starts[14] + 50 * tile;
            let got = ahead_of(&column_pass(&starts), map_len);
            for (r, &row) in starts.iter().enumerate() {
                let mine: Vec<_> = got
                    .iter()
                    .filter(|(_, w)| w.start >= row && w.start < row + 40 * tile)
                    .cloned()
                    .collect();
                // the view of column 5 of row `r` is view 5 x 15 + r
                assert_eq!(
                    mine.first().map(|(i, _)| *i),
                    Some(5 * 15 + r),
                    "row {r}: {got:?}"
                );
                assert_contiguous(&mine, map_len);
                assert!(
                    mine.last().unwrap().1.end >= row + 30 * tile,
                    "row {r}: {mine:?}"
                );
            }
            // more rows than the readers kept: none comes back in time
            let starts = rows(READ_AHEAD_STREAMS + PARKED_READERS + 1);
            let map_len = starts.last().unwrap() + 50 * tile;
            assert_eq!(ahead_of(&column_pass(&starts), map_len), []);
        }

        /// A reader read ahead from 0 (eight views of 50,000 bytes), then parked by four
        /// readers far away: the streams, and where it ends.
        fn a_parked_reader(map_len: usize) -> (Streams, usize) {
            let mut s = Streams::default();
            let mut ahead = Vec::new();
            for v in forward(0, 50_000, 8) {
                ahead.extend(s.handed_out(v.start, v.end, &mut None, map_len));
            }
            assert!(!ahead.is_empty(), "read ahead");
            for i in 1..=READ_AHEAD_STREAMS {
                let at = i * (64 << 20);
                assert_eq!(s.handed_out(at, at + 50_000, &mut None, map_len), None);
            }
            let end = 8 * 50_000;
            assert!(s.slots.iter().all(|p| p.end != end), "parked");
            (s, end)
        }

        /// A parked reader is taken back only by a view that starts
        /// at most a page before its end and ends past it. A view inside the page where it
        /// ends, or one from further behind, is a new reader: the parked one stays parked as
        /// it was, and nothing is advised. The view that carries it on takes it back.
        #[rstest::rstest]
        #[case::inside_its_last_page(-1000, -10)]
        #[case::ending_at_its_end(-1000, 0)]
        #[case::from_more_than_a_page_behind(-20_000, 10_000)]
        fn a_view_behind_a_parked_reader_leaves_it_parked(#[case] from: isize, #[case] to: isize) {
            let map_len = 1 << 30;
            let (mut s, end) = a_parked_reader(map_len);
            let kept = |s: &Streams| {
                s.parked
                    .iter()
                    .find(|p| p.used > 0 && p.end == end)
                    .map(|p| (p.reads, p.size, p.ahead))
            };
            let before = kept(&s).expect("parked");
            let view = end.checked_add_signed(from).unwrap()..end.checked_add_signed(to).unwrap();
            assert_eq!(s.handed_out(view.start, view.end, &mut None, map_len), None);
            assert_eq!(kept(&s), Some(before), "{view:?}");
            // a new reader (not yet read ahead) may end where it did; the parked one is not in a slot
            assert!(
                s.slots.iter().all(|p| p.end != end || p.size == 0),
                "{view:?}"
            );
            // instead, the view that carries it on takes it back
            let (mut s, _) = a_parked_reader(map_len);
            s.handed_out(end, end + 50_000, &mut None, map_len);
            assert_eq!(kept(&s), None);
            assert!(s.slots.iter().any(|p| p.end == end + 50_000));
        }

        /// One read alone is never a reader going on, however many chunks it takes in a row: a
        /// region of 8 x 8 tiles of a level stored row by row, a region over 32 strips. Their
        /// own windows are all they advise. The same strips read one by one are a reader, read
        /// ahead from the sixth read; a scan whose reads take four chunks each is read ahead
        /// from its sixth read, not from its sixth chunk.
        #[test]
        fn one_read_alone_is_not_read_ahead() {
            let tile = 10_000;
            let region: Vec<_> = (50..58)
                .flat_map(|row| (100..108).map(move |col| (row * 300 + col) * tile))
                .map(|s| (0, s..s + tile))
                .collect();
            assert_eq!(ahead_of_reads(&region, 1 << 30).0, []);
            let strips = forward(100 * 40_000, 40_000, 32);
            let one: Vec<_> = strips.iter().cloned().map(|v| (0, v)).collect();
            assert_eq!(ahead_of_reads(&one, 256 << 20).0, []);
            let got = ahead_of(&strips, 256 << 20);
            assert_eq!(got.first().map(|(i, _)| *i), Some(5), "{got:?}");
            let scan: Vec<_> = forward(0, 10_000, 200)
                .into_iter()
                .enumerate()
                .map(|(i, v)| (i / 4, v))
                .collect();
            let (got, _) = ahead_of_reads(&scan, 64 << 20);
            assert_eq!(got.first().map(|(i, _)| *i), Some(20), "{got:?}");
            assert_contiguous(&got, 64 << 20);
        }

        /// Chunks each starting on a word, a byte of padding after the odd ones (as TIFF writers
        /// store them), carry their reader on as if they touched: read ahead from the sixth read,
        /// by one thread or by eight out of order. A gap past the page where the reader ended
        /// is a gap.
        #[test]
        fn word_aligned_chunks_carry_their_reader_on() {
            let mut at = 0usize;
            let views: Vec<_> = (0..400)
                .map(|i| {
                    let len = 9_000 + 2 * (i % 7) + i % 2;
                    let v = at..at + len;
                    at = (at + len).next_multiple_of(2);
                    v
                })
                .collect();
            let map_len = at + (1 << 20);
            let got = ahead_of(&views, map_len);
            assert_eq!(got.first().map(|(i, _)| *i), Some(5), "{got:?}");
            assert_contiguous(&got, map_len);
            let mut shuffled = views.clone();
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            for round in shuffled.chunks_mut(8) {
                for i in (1..round.len()).rev() {
                    round.swap(i, (xorshift(&mut x) % (i as u64 + 1)) as usize);
                }
            }
            let got = ahead_of(&shuffled, map_len);
            assert!(got.last().unwrap().1.end >= at, "{got:?}");
            // one page and one byte between views: never carried on
            let gapped: Vec<_> = (0..400)
                .map(|i| i * (9_000 + GAP_PAGE + 1)..i * (9_000 + GAP_PAGE + 1) + 9_000)
                .collect();
            assert_eq!(ahead_of(&gapped, 64 << 20), []);
        }

        /// The chunks of one read reach the file in one batch ([`read_many`]): its reader is
        /// carried on once. The same ranges read one by one are read ahead.
        #[test]
        fn the_chunks_of_one_read_are_one_read() {
            let dir = TempDir::new("one-read");
            let f = dir.join("f.bin");
            File::create(&f).unwrap().set_len(4 << 20).unwrap();
            let ranges: Vec<_> = (0..32u64).map(|i| i * 40_000..(i + 1) * 40_000).collect();
            let ahead = |b: &LocalBlob| {
                lock(&b.sent)
                    .iter()
                    .filter(|(_, why)| *why == Sent::Ahead)
                    .count()
            };
            let b = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            let got = block_on(read_many(&b, &ranges, Access::Tiles)).unwrap();
            assert_eq!(got.len(), 32);
            assert_eq!(ahead(&b), 0, "{:?}", lock(&b.sent));
            let b = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            for r in &ranges {
                block_on(read(&b, r.clone(), Access::Tiles)).unwrap();
            }
            assert!(ahead(&b) > 0, "{:?}", lock(&b.sent));
        }

        /// A reader that is going keeps its slot while other readers jump around the file
        /// (a viewer beside a scan of one slide): one to three jumps after each of its views.
        /// Slots taken in turn lost it every fourth jump.
        #[test]
        fn a_going_reader_survives_other_readers_jumps() {
            let map_len = 64 << 20;
            let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut views = Vec::new();
            let reader = forward(0, 10_000, 600);
            for (i, v) in reader.iter().enumerate() {
                views.push(v.clone());
                if i >= 10 {
                    for _ in 0..=xorshift(&mut x) % 3 {
                        let s = (32 << 20) + (xorshift(&mut x) % (30 << 20)) as usize;
                        views.push(s..s + 10_000);
                    }
                }
            }
            let got: Vec<_> = ahead_of(&views, map_len)
                .into_iter()
                .filter(|(_, w)| w.start < 32 << 20)
                .collect();
            assert_contiguous(&got, map_len);
            assert_eq!(got.first().map(|(_, w)| w.start), Some(ADVICE_WINDOW));
            let last = reader.last().unwrap().end;
            assert!(got.last().unwrap().1.end >= last, "{got:?}");
        }

        /// A reader that is read ahead and skips forward inside the advice ahead of it (a scan
        /// past tiles the file does not store) goes on being read ahead: its next window follows
        /// the last one.
        #[test]
        fn a_going_reader_skips_ahead_inside_its_advice() {
            let map_len = 8 << 20;
            let mut views = forward(0, 10_000, 40);
            views.extend(forward(400_000 + 200_000, 10_000, 100));
            let got = ahead_of(&views, map_len);
            assert_contiguous(&got, map_len);
            // due at the skip itself, a full window: not a new reader counting from one
            let next = got.iter().find(|(i, _)| *i >= 40).unwrap();
            assert_eq!((next.0, next.1.len()), (40, READ_AHEAD_MAX), "{got:?}");
            assert!(got.last().unwrap().1.end >= views.last().unwrap().end);
        }

        /// Eight reads in flight of tiles of two sizes (tissue and background), shuffled in each
        /// round: one reader. Its recent view length is the longest, shrinking slowly: the last
        /// view's length alone let small views lose the reader and take other slots.
        #[rstest::rstest]
        #[case::forty_and_four(40_000, 4_000)]
        #[case::hundred_and_three(100_000, 3_000)]
        fn eight_reads_of_two_sizes_stay_one_reader(#[case] big: usize, #[case] small: usize) {
            const THREADS: usize = 8;
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let mut views = Vec::new();
            let mut at = 0;
            for _ in 0..150 {
                let mut round: Vec<_> = (0..THREADS)
                    .map(|t| {
                        let len = if t % 2 == 0 { big } else { small };
                        at += len;
                        at - len..at
                    })
                    .collect();
                for i in (1..THREADS).rev() {
                    round.swap(i, (xorshift(&mut x) % (i as u64 + 1)) as usize);
                }
                views.extend(round);
            }
            let map_len = at + (1 << 20);
            let reads: Vec<_> = views.iter().cloned().enumerate().collect();
            let (got, streams) = ahead_of_reads(&reads, map_len);
            let held = streams.slots.iter().filter(|s| s.used > 0).count();
            assert_eq!(held, 1, "one reader");
            assert!(got.iter().map(|(_, w)| w.end).max().unwrap_or(0) >= at);
        }

        /// Eight reads in flight over a forward run finish out of order in each round (shuffled
        /// or reversed), from the first view (`cold`) or after eight in order: they stay one
        /// reader, read ahead, for views of 4 KiB to 1 MiB (the stream of a slide whose tiles
        /// are 20 to 256 KiB was lost when one window of slack was the rule). Advice reaches
        /// the end of the run while views fit a window ahead; larger views outrun the windows
        /// ahead and their own windows cover them.
        #[rstest::rstest]
        fn eight_reads_in_flight_stay_one_reader(
            #[values(
                4_096, 10_000, 20_000, 40_000, 65_536, 131_072, 262_144, 524_288, 1_048_576
            )]
            view: usize,
            #[values(false, true)] reverse: bool,
            #[values(false, true)] cold: bool,
        ) {
            const THREADS: usize = 8;
            let rounds = ((48 << 20) / (THREADS * view)).clamp(4, 200);
            let mut views = if cold {
                Vec::new()
            } else {
                forward(0, view, THREADS)
            };
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            for r in usize::from(!cold)..rounds {
                let mut round: Vec<_> = (0..THREADS).map(|t| (r * THREADS + t) * view).collect();
                if reverse {
                    round.reverse();
                } else {
                    for i in (1..THREADS).rev() {
                        round.swap(i, (xorshift(&mut x) % (i as u64 + 1)) as usize);
                    }
                }
                views.extend(round.into_iter().map(|s| s..s + view));
            }
            let last = rounds * THREADS * view;
            let map_len = last + (1 << 20);
            let reads: Vec<_> = views.iter().cloned().enumerate().collect();
            let (got, streams) = ahead_of_reads(&reads, map_len);
            let held: Vec<_> = streams.slots.iter().filter(|s| s.used > 0).collect();
            assert_eq!(held.len(), 1, "one reader");
            assert!(held[0].size > 0, "read ahead");
            assert_windows(&got, map_len);
            if view <= READ_AHEAD_MAX {
                let reach = got.iter().map(|(_, w)| w.end).max().unwrap_or(0);
                assert!(reach >= last, "read ahead to {reach} of {last}: {got:?}");
            }
        }

        /// Eight threads reading one file forward together, each the next view in turn (a
        /// scan with eight reads in flight, finishing in any order), are one reader once it is
        /// going: every window after the first is read ahead once, none twice, up to the end
        /// of the file. A file not mapped advises
        /// nothing.
        #[test]
        fn concurrent_readers_of_one_blob_are_one_reader() {
            const THREADS: usize = 8;
            const VIEW: u64 = 10_000;
            let dir = TempDir::new("read-ahead");
            let f = dir.join("f.bin");
            let len: u64 = 4 << 20;
            File::create(&f).unwrap().set_len(len).unwrap();
            for map in [true, false] {
                let b = Arc::new(LocalBlob::open(&f, true, LocalOptions { mmap: map }).unwrap());
                // the reader starts on one thread (in order, as one read's batch is fetched),
                // then eight threads finish their views in any order within a round
                for i in 0..THREADS as u64 {
                    let got = block_on(read(&*b, i * VIEW..(i + 1) * VIEW, Access::Tiles));
                    assert_eq!(got.unwrap().len() as u64, VIEW);
                }
                let rounds = len / VIEW / THREADS as u64;
                let barrier = Arc::new(std::sync::Barrier::new(THREADS));
                let handles: Vec<_> = (0..THREADS as u64)
                    .map(|t| {
                        let (b, barrier) = (Arc::clone(&b), Arc::clone(&barrier));
                        std::thread::spawn(move || {
                            for r in 1..rounds {
                                barrier.wait();
                                let at = (r * THREADS as u64 + t) * VIEW;
                                let got = block_on(read(&*b, at..at + VIEW, Access::Tiles));
                                assert_eq!(got.unwrap().len() as u64, VIEW);
                            }
                        })
                    })
                    .collect();
                for h in handles {
                    h.join().unwrap();
                }
                let sent = lock(&b.sent).clone();
                if !map {
                    assert!(sent.is_empty(), "{sent:?}");
                    continue;
                }
                let mut ahead: Vec<_> = sent
                    .iter()
                    .filter(|(_, why)| *why == Sent::Ahead)
                    .map(|(w, _)| w.clone())
                    .collect();
                ahead.sort_by_key(|w| w.start);
                let as_got: Vec<_> = ahead.iter().cloned().map(|w| (0, w)).collect();
                assert_contiguous(&as_got, len as usize);
                assert_eq!(ahead.first().map(|w| w.start), Some(ADVICE_WINDOW));
                assert_eq!(ahead.last().map(|w| w.end), Some(len as usize));
            }
        }

        /// The windows [`Strides`] advises for `views`, each with the read it is for, with the
        /// index of the view that made them due.
        fn strided_of(views: &[(u64, Range<usize>)], map_len: usize) -> Vec<(usize, Range<usize>)> {
            let mut s = Strides::default();
            views
                .iter()
                .enumerate()
                .flat_map(|(i, (read, v))| {
                    s.handed_out(v.start, v.end, *read, map_len)
                        .into_iter()
                        .flatten()
                        .map(move |w| (i, w))
                })
                .collect()
        }

        /// A level stored row by row in `rows` rows of `cols` tiles of 30 to 42 KB (a band of a
        /// Huron slide), from `from`: the range of each tile, `[row][col]`.
        fn row_major(from: usize, cols: usize, rows: usize, tile: usize) -> Vec<Vec<Range<usize>>> {
            let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut at = from;
            (0..rows)
                .map(|_| {
                    (0..cols)
                        .map(|_| {
                            let len = tile + (xorshift(&mut x) % (tile as u64 * 2 / 5)) as usize;
                            at += len;
                            at - len..at
                        })
                        .collect()
                })
                .collect()
        }

        /// Whether `v` lies inside the union of `windows`.
        fn covered(v: &Range<usize>, windows: &[Range<usize>]) -> bool {
            let mut pages = (v.start / 4096..v.end.div_ceil(4096)).collect::<Vec<_>>();
            pages.retain(|p| {
                !windows
                    .iter()
                    .any(|w| w.start <= p * 4096 && (p + 1) * 4096 <= w.end.next_multiple_of(4096))
            });
            pages.is_empty()
        }

        /// A scan reading a level stored row by row column by column (a Huron band, 6 tiles of
        /// about 36 KB a row): from the seventh tile of each column on, every tile was advised
        /// before it was read, by the windows of the views before it. The kernel's own
        /// read-ahead does that for page faults; `MADV_WILLNEED` marks no page, and the rows
        /// are 210 KB apart, too far for [`Streams`] to see a reader going on.
        #[test]
        fn a_column_of_a_level_stored_row_by_row_is_read_ahead() {
            let dir = TempDir::new("strided");
            let f = dir.join("f.bin");
            let level = row_major(1 << 20, 6, 40, 30_000);
            let len = level.last().unwrap().last().unwrap().end + (1 << 20);
            File::create(&f).unwrap().set_len(len as u64).unwrap();
            let b = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            let mut late = Vec::new();
            for col in 0..6 {
                for (row, tiles) in level.iter().enumerate() {
                    let v = tiles[col].clone();
                    let before: Vec<_> = lock(&b.sent).iter().map(|(w, _)| w.clone()).collect();
                    assert!(b.try_get(v.start as u64..v.end as u64).is_some());
                    if row >= STRIDE_AFTER as usize && !covered(&v, &before) {
                        late.push((col, row));
                    }
                }
            }
            assert_eq!(late, [], "tiles read before they were advised");
        }

        /// The advice of a range larger than the kernel reads at once is sent in windows it
        /// reads whole: a 192 KiB uncompressed tile across three windows is two sends, none
        /// larger than 256 KiB.
        #[test]
        fn advice_is_sent_in_pieces_the_kernel_reads_whole() {
            let dir = TempDir::new("pieces");
            let f = dir.join("f.bin");
            File::create(&f).unwrap().set_len(2 << 20).unwrap();
            let b = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            let tile = 100_000..100_000 + 196_608;
            assert!(b.try_get(tile.start as u64..tile.end as u64).is_some());
            let sent: Vec<_> = lock(&b.sent).iter().map(|(w, _)| w.clone()).collect();
            assert_eq!(sent, [0..262_144, 262_144..393_216]);
            assert!(covered(&tile, &sent));
        }

        /// Pieces of a window: [`ADVICE_SEND`]s from its start, the ends kept (as start, end).
        #[rstest::rstest]
        #[case::one(0..100, &[(0, 100)])]
        #[case::two_windows(131_072..393_216, &[(131_072, 393_216)])]
        #[case::three_windows(0..393_216, &[(0, 262_144), (262_144, 393_216)])]
        #[case::unaligned_end(0..300_000, &[(0, 262_144), (262_144, 300_000)])]
        #[case::unaligned_start(100..262_245, &[(100, 262_244), (262_244, 262_245)])]
        #[case::empty(5..5, &[])]
        #[case::near_the_top(usize::MAX - 10..usize::MAX, &[(usize::MAX - 10, usize::MAX)])]
        fn sends_are_whole_windows(#[case] w: Range<usize>, #[case] want: &[(usize, usize)]) {
            let got: Vec<_> = sends(w).map(|p| (p.start, p.end)).collect();
            assert_eq!(got, want);
        }

        /// A column of a level stored row by row, read with two reads in flight finishing in
        /// either order, is still read ahead.
        #[test]
        fn a_strided_reader_with_reads_in_flight_is_read_ahead() {
            let level = row_major(0, 6, 64, 30_000);
            let map_len = level.last().unwrap().last().unwrap().end;
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let mut views = Vec::new();
            for col in 0..6 {
                for round in level.chunks(2) {
                    let mut r: Vec<_> = round.iter().map(|t| t[col].clone()).collect();
                    for i in (1..r.len()).rev() {
                        r.swap(i, (xorshift(&mut x) % (i as u64 + 1)) as usize);
                    }
                    views.extend(r);
                }
            }
            let reads: Vec<_> = views
                .iter()
                .cloned()
                .enumerate()
                .map(|(i, v)| (i as u64, v))
                .collect();
            let got = strided_of(&reads, map_len);
            let windows: Vec<_> = got.iter().map(|(_, w)| w.clone()).collect();
            // each column: a reader after its first rounds, its views advised before they come
            for (col, chunk) in views.chunks(64).enumerate() {
                let advised = chunk[16..]
                    .iter()
                    .enumerate()
                    .filter(|(j, v)| {
                        let at = col * 64 + 16 + j;
                        let before: Vec<_> = got
                            .iter()
                            .filter(|(i, _)| *i < at)
                            .map(|(_, w)| w.clone())
                            .collect();
                        covered(v, &before)
                    })
                    .count();
                assert!(
                    advised * 10 >= (64 - 16) * 9,
                    "column {col}: {advised} of 48 advised"
                );
            }
            assert!(
                windows.windows(2).all(|p| p[0] != p[1]),
                "a window advised twice"
            );
        }

        /// A strided reader whose reads finish in pairs in reverse order, each view followed
        /// by views of three readers elsewhere, keeps its slot: a view finishing late marks it
        /// used, and the views of the other readers take their own slots. Every view from the
        /// eighth row on was advised before it came.
        #[test]
        fn a_strided_reader_keeps_its_slot_through_late_views() {
            let row = |r: usize| r * 216_000..r * 216_000 + 36_000;
            let mut col: Vec<_> = (0..4).map(row).collect();
            col.extend((4..64).step_by(2).flat_map(|r| [row(r + 1), row(r)]));
            let mut views = Vec::new();
            let mut read = 0u64;
            for (i, v) in col.iter().enumerate() {
                read += 1;
                views.push((read, v.clone()));
                if i == 0 {
                    continue;
                }
                for j in 0..3 {
                    read += 1;
                    let start = (200 << 20) + j * (100 << 20) + i * 7_919;
                    views.push((read, start..start + 3_000));
                }
            }
            let got = strided_of(&views, 1 << 30);
            let late: Vec<_> = views
                .iter()
                .enumerate()
                .filter(|(i, (_, v))| {
                    v.start >= 8 * 216_000 && v.start < 64 * 216_000 && {
                        let before: Vec<_> = got
                            .iter()
                            .filter(|(j, _)| j < i)
                            .map(|(_, w)| w.clone())
                            .collect();
                        !covered(v, &before)
                    }
                })
                .map(|(i, _)| i)
                .collect();
            assert_eq!(late, [0usize; 0], "views not advised before they came");
        }

        /// Random reads, a viewer's rows of five tiles at one stride, views closer than a
        /// window, a reader going backward, the views of one read across rows (a region read
        /// at once), and views at a stride of several MB off it by more than 32 KiB advise
        /// nothing ahead.
        #[test]
        fn strides_advise_nothing_but_columns() {
            let map_len = 1 << 30;
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let random: Vec<_> = (0..20_000u64)
                .map(|i| {
                    let start = (xorshift(&mut x) % (map_len as u64 - 50_000)) as usize;
                    (i, start..start + 2_000 + (x >> 40) as usize % 40_000)
                })
                .collect();
            assert_eq!(strided_of(&random, map_len), []);
            // a viewer: rows of five tiles of a level stored column by column, then a jump
            let rows: Vec<_> = (0..200u64)
                .flat_map(|r| {
                    (0..5u64).map(move |c| {
                        (
                            r * 5 + c,
                            ((r * 7919 % 500) as usize * 5 + c as usize) * 1_100_000
                                + (r as usize % 100) * 9_400,
                        )
                    })
                })
                .map(|(i, s)| (i, s..s + 9_400))
                .collect();
            assert_eq!(strided_of(&rows, map_len), []);
            // views 64 KB apart: a run of a reader of Streams, not of these
            let close: Vec<_> = (0..300u64)
                .map(|i| (i, i as usize * 64_000..i as usize * 64_000 + 30_000))
                .collect();
            assert_eq!(strided_of(&close, map_len), []);
            // backward at a stride
            let back: Vec<_> = (0..300u64)
                .map(|i| {
                    (
                        i,
                        (300 - i as usize) * 200_000..(300 - i as usize) * 200_000 + 30_000,
                    )
                })
                .collect();
            assert_eq!(strided_of(&back, map_len), []);
            // one read across 40 rows of a column
            let one: Vec<_> = (0..40usize)
                .map(|r| (7, r * 200_000..r * 200_000 + 30_000))
                .collect();
            assert_eq!(strided_of(&one, map_len), []);
            // views 3 MB apart, give or take 60 to 100 KB: within a sixth of the stride, not
            // within 32 KiB of it (random reads of a level of rows several MB long)
            let far: Vec<_> = (0..300u64)
                .map(|i| {
                    let off = 60_000 + (xorshift(&mut x) % 40_000) as usize;
                    let at = (i as usize + 1) * 3_000_000;
                    let start = if i % 2 == 0 { at + off } else { at - off };
                    (i, start..start + 30_000)
                })
                .collect();
            assert_eq!(strided_of(&far, map_len), []);
        }

        /// A strided reader advises the windows of its next two views only (give or take how
        /// far its views were from its stride, a page at least), once each, inside the file, from its sixth view; a slot taken
        /// by another reader in the meantime (four other readers) starts it over.
        #[test]
        fn a_strided_reader_advises_its_next_views() {
            let map_len = 50 * 300_000;
            let next = |at: usize| advice_window(at - 4_096, 40_000 + 8_192, map_len);
            let col: Vec<_> = (0..50u64)
                .map(|i| (i, i as usize * 300_000..i as usize * 300_000 + 40_000))
                .collect();
            let got = strided_of(&col, map_len);
            assert_eq!(got[0].0, STRIDE_AFTER as usize - 1);
            assert_eq!(got[0].1, next(6 * 300_000));
            assert_eq!(got[1].1, next(7 * 300_000));
            for (i, w) in &got[2..] {
                assert_eq!(*w, next((i + 2) * 300_000), "view {i}");
            }
            assert!(got.iter().all(|(_, w)| w.end <= map_len));
            assert_eq!(got.last().unwrap().1, next(49 * 300_000));
            // four readers elsewhere between its sixth and seventh views take every slot
            let mut views = col[..6].to_vec();
            views.extend((0..4u64).map(|j| {
                (
                    100 + j,
                    (100 << 20) + j as usize * (20 << 20)
                        ..(100 << 20) + j as usize * (20 << 20) + 1_000,
                )
            }));
            views.extend(col[6..12].iter().cloned());
            let got = strided_of(&views, 1 << 30);
            assert!(got.iter().all(|(i, _)| *i == 5 || *i >= 10 + 5), "{got:?}");
        }

        /// The windows [`Backs`] advises for `views`, with the index of the view that made each
        /// due.
        fn below_of(views: &[(u64, Range<usize>)], map_len: usize) -> Vec<(usize, Range<usize>)> {
            let mut b = Backs::default();
            views
                .iter()
                .enumerate()
                .filter_map(|(i, (read, v))| {
                    b.handed_out(v.start, v.end, *read, map_len).map(|w| (i, w))
                })
                .collect()
        }

        /// A column of `n` tiles of 4 to 6 KB stored bottom-up from `from`, in the order a
        /// scan reads it (top-down: each tile ends where the one read before it starts).
        fn bottom_up(from: usize, n: usize) -> Vec<Range<usize>> {
            let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
            let mut at = from;
            let mut tiles: Vec<_> = (0..n)
                .map(|_| {
                    let len = 4_000 + (xorshift(&mut x) % 2_000) as usize;
                    at += len;
                    at - len..at
                })
                .collect();
            tiles.reverse();
            tiles
        }

        /// A scan reading a column stored bottom-up (a Philips level's every other column):
        /// from its ninth tile on, every tile was advised before it was read, across three
        /// window boundaries going down. Page faults read half a window
        /// below them; the window of a view does not reach below the view's window.
        #[test]
        fn a_column_stored_bottom_up_is_read_ahead() {
            let dir = TempDir::new("bottom-up");
            let f = dir.join("f.bin");
            File::create(&f).unwrap().set_len(2 << 20).unwrap();
            let b = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            let col = bottom_up(1_000_000, 70);
            assert!(col[0].end > 1_310_720 && col.last().unwrap().start < 1_048_576);
            let mut late = Vec::new();
            for (i, v) in col.iter().enumerate() {
                let before: Vec<_> = lock(&b.sent).iter().map(|(w, _)| w.clone()).collect();
                assert!(b.try_get(v.start as u64..v.end as u64).is_some());
                if i >= BACK_AFTER as usize && !covered(v, &before) {
                    late.push((i, v.start));
                }
            }
            assert_eq!(late, [], "tiles read before they were advised");
            let below: Vec<_> = lock(&b.sent)
                .iter()
                .filter(|(_, why)| *why == Sent::Ahead)
                .map(|(w, _)| w.clone())
                .collect();
            // the window below the last tile's at most: one window too many
            assert!(below.iter().all(|w| w.start >= 917_504), "{below:?}");
        }

        /// A backward reader advises each window below it once, whole, in order, from its
        /// eighth read on, when its views come within a quarter window of the advice, and
        /// nothing below the start of the map.
        #[test]
        fn a_backward_reader_advises_each_window_below_once() {
            let col: Vec<_> = (0..120u64)
                .map(|i| {
                    let start = 600_000 - (i as usize + 1) * 5_000;
                    (i, start..start + 5_000)
                })
                .collect();
            let got = below_of(&col, 1 << 20);
            let windows: Vec<_> = got.iter().map(|(_, w)| w.clone()).collect();
            // views from 595 000 down to 0: own windows from 524 288, below them 393 216 to 0
            assert_eq!(
                windows,
                [
                    393_216..524_288,
                    262_144..393_216,
                    131_072..262_144,
                    0..131_072
                ]
            );
            for (i, w) in &got {
                let v = &col[*i].1;
                assert!(*i >= BACK_AFTER as usize - 1, "view {i}");
                // with the first view (5 000 bytes apart) within a quarter window of it
                assert!(v.start - w.end < ADVICE_WINDOW / 4, "view {i}: {v:?} {w:?}");
                assert!(
                    v.start - w.end + 5_000 >= ADVICE_WINDOW / 4,
                    "view {i}: {v:?} {w:?}"
                );
                assert!(v.start >= w.end, "view {i} inside {w:?}");
            }
        }

        /// Random reads, a forward reader, views going backward with gaps, a viewer's rows of
        /// five tiles of a level stored column by column, the views of one read going backward,
        /// seven backward reads then a jump (four times), and a backward reader whose views
        /// stay within a window of the start of the map advise nothing below.
        #[test]
        fn backs_advise_nothing_but_columns_going_down() {
            let map_len = 1 << 30;
            let mut x: u64 = 0x2545_f491_4f6c_dd1d;
            let random: Vec<_> = (0..20_000u64)
                .map(|i| {
                    let start = (xorshift(&mut x) % (map_len as u64 - 50_000)) as usize;
                    (i, start..start + 2_000 + (x >> 40) as usize % 40_000)
                })
                .collect();
            assert_eq!(below_of(&random, map_len), []);
            let forward: Vec<_> = (0..300u64)
                .map(|i| (i, i as usize * 5_000..(i as usize + 1) * 5_000))
                .collect();
            assert_eq!(below_of(&forward, map_len), []);
            let gaps: Vec<_> = (0..300u64)
                .map(|i| {
                    let start = (300 - i as usize) * 10_000;
                    (i, start..start + 5_000)
                })
                .collect();
            assert_eq!(below_of(&gaps, map_len), []);
            let rows: Vec<_> = (0..200u64)
                .flat_map(|r| {
                    (0..5u64).map(move |c| {
                        (
                            r * 5 + c,
                            ((r * 7919 % 500) as usize * 5 + c as usize) * 1_100_000
                                + (r as usize % 100) * 9_400,
                        )
                    })
                })
                .map(|(i, s)| (i, s..s + 9_400))
                .collect();
            assert_eq!(below_of(&rows, map_len), []);
            let one: Vec<_> = (0..40usize)
                .map(|j| (7, (40 - j) * 5_000..(41 - j) * 5_000))
                .collect();
            assert_eq!(below_of(&one, map_len), []);
            // seven reads each, ending a window boundary or less below where they began
            let short: Vec<_> = (0..4u64)
                .flat_map(|run| {
                    let top = (run as usize + 1) * (8 << 20) + 40_000;
                    (0..7u64).map(move |j| {
                        let start = top - (j as usize + 1) * 5_000;
                        (run * 100 + j, start..start + 5_000)
                    })
                })
                .collect();
            assert_eq!(below_of(&short, map_len), []);
            let low: Vec<_> = (0..20u64)
                .map(|i| {
                    let start = 120_000 - (i as usize + 1) * 5_000;
                    (i, start..start + 5_000)
                })
                .collect();
            assert_eq!(below_of(&low, map_len), []);
        }

        /// Advice covers whole 128 KiB windows around a range, inside the file.
        #[rstest::rstest]
        #[case::inside(300_000, 10, 1 << 20, 262_144..393_216)]
        #[case::across(131_000, 2_000, 1 << 20, 0..262_144)]
        #[case::aligned(131_072, 131_072, 1 << 20, 131_072..262_144)]
        #[case::at_the_end(1_000_000, 48_576, 1 << 20, 917_504..1_048_576)]
        #[case::short_file(10, 20, 100, 0..100)]
        #[case::past_the_end(90, 50, 100, 0..100)]
        #[case::near_the_top(usize::MAX - 5, 3, usize::MAX, usize::MAX - usize::MAX % ADVICE_WINDOW..usize::MAX)]
        fn advice_is_widened_to_whole_windows(
            #[case] start: usize,
            #[case] len: usize,
            #[case] map_len: usize,
            #[case] want: Range<usize>,
        ) {
            assert_eq!(advice_window(start, len, map_len), want);
        }

        /// Advice about ranges changes no byte and refuses nothing: past the end, empty,
        /// reversed, on a file mapped or not.
        #[test]
        #[allow(clippy::reversed_empty_ranges, reason = "a hostile range, on purpose")]
        fn advice_changes_no_byte() {
            let dir = TempDir::new("advice");
            let data = pattern(70_000);
            let f = dir.join("f.bin");
            write(&f, &data);
            for map in [true, false] {
                let b = LocalBlob::open(&f, true, LocalOptions { mmap: map }).unwrap();
                b.advise(Advice::WillNeed(vec![
                    0..10,
                    5..5,
                    9..3,
                    69_990..70_010,
                    u64::MAX - 1..u64::MAX,
                ]));
                b.advise(Advice::Sequential);
                let got = block_on(read(&b, 100..60_000, Access::Tiles)).unwrap();
                assert_eq!(&got[..], &data[100..60_000]);
            }
        }

        /// The map and positional reads give the same bytes, the mapped file answers `try_get`,
        /// the other one does not.
        #[test]
        fn mapped_and_positional_reads_agree() {
            let dir = TempDir::new("agree");
            let data = pattern(100_003);
            let f = dir.join("f.bin");
            write(&f, &data);
            let mapped = LocalBlob::open(&f, true, LocalOptions { mmap: true }).unwrap();
            let plain = LocalBlob::open(&f, true, LocalOptions { mmap: false }).unwrap();
            assert_eq!(mapped.len(), 100_003);
            for r in [0..0, 0..1, 12_345..52_345, 100_000..100_003] {
                let want = &data[r.start as usize..r.end as usize];
                assert_eq!(&mapped.try_get(r.clone()).unwrap()[..], want);
                assert!(plain.try_get(r.clone()).is_none());
                let got = block_on(plain.get(std::slice::from_ref(&r), Access::Tiles)).unwrap();
                assert_eq!(&got[0][..], want);
                assert_eq!(
                    &block_on(read(&mapped, r, Access::Tiles)).unwrap()[..],
                    want
                );
            }
        }

        /// A range past the end is an error from both paths, never a short answer.
        #[test]
        fn a_range_past_the_end_is_refused() {
            let dir = TempDir::new("past");
            let f = dir.join("f.bin");
            write(&f, &pattern(1000));
            for map in [true, false] {
                let b = LocalBlob::open(&f, true, LocalOptions { mmap: map }).unwrap();
                assert!(b.try_get(990..1001).is_none());
                #[allow(clippy::reversed_empty_ranges)]
                for r in [990..1001, u64::MAX - 1..u64::MAX, 20..10] {
                    let got = block_on(b.get(std::slice::from_ref(&r), Access::Tiles));
                    assert!(
                        matches!(got, Err(Error::Storage(_))),
                        "{map} {r:?}: {got:?}"
                    );
                }
            }
        }

        /// A version stays while the file is unchanged, and goes when it is written.
        #[cfg(unix)]
        #[test]
        fn a_written_file_loses_its_version() {
            let dir = TempDir::new("version");
            let f = dir.join("f.bin");
            write(&f, &pattern(64));
            let b = LocalBlob::open(&f, true, LocalOptions::default()).unwrap();
            let v = b.version();
            assert!(v.is_some());
            assert_eq!(b.version(), v);
            std::fs::OpenOptions::new()
                .append(true)
                .open(&f)
                .unwrap()
                .write_all(b"more")
                .unwrap();
            assert_eq!(b.version(), None);
        }

        /// A directory opens files inside it only, not through a link in the last component,
        /// and lists files and directories but no links.
        #[cfg(unix)]
        #[test]
        fn a_directory_stays_inside_itself() {
            let root = TempDir::new("jail");
            let slide = root.join("slide");
            std::fs::create_dir_all(slide.join("sub")).unwrap();
            write(&root.join("secret"), b"secret");
            write(&slide.join("a.dat"), b"abc");
            write(&slide.join("sub/b.dat"), b"b");
            std::os::unix::fs::symlink(root.join("secret"), slide.join("link.dat")).unwrap();
            let dir = LocalDir::new(&slide, LocalOptions::default());
            let a = block_on(dir.open("a.dat")).unwrap();
            assert_eq!(
                &block_on(read(&*a, 0..3, Access::Metadata)).unwrap()[..],
                b"abc"
            );
            assert!(
                block_on(dir.open("link.dat")).is_err(),
                "a link is not followed"
            );
            for bad in ["../secret", "/secret", "sub/../../secret", "a//b"] {
                assert!(
                    matches!(block_on(dir.open(bad)), Err(Error::Corrupt(_))),
                    "{bad}"
                );
            }
            assert!(matches!(
                block_on(dir.open("missing.dat")),
                Err(Error::NotFound { .. })
            ));
            let listed: Vec<(String, u64, bool)> = block_on(dir.list("", 10))
                .unwrap()
                .into_iter()
                .map(|e| (e.path, e.len, e.is_dir))
                .collect();
            assert_eq!(
                listed,
                [
                    ("a.dat".to_string(), 3, false),
                    ("sub".to_string(), 0, true)
                ]
            );
            assert_eq!(block_on(dir.list("sub", 10)).unwrap()[0].path, "sub/b.dat");
            assert!(block_on(dir.list("missing", 10)).unwrap().is_empty());
            assert!(
                block_on(dir.list("", 1)).is_err(),
                "two entries past a max of 1"
            );
            assert!(block_on(dir.is_dir("sub")).unwrap());
            assert!(!block_on(dir.is_dir("a.dat")).unwrap());
            let _ = Arc::clone(&a);
        }

        /// A FIFO is refused without waiting for a writer.
        #[cfg(unix)]
        #[test]
        fn a_fifo_is_refused_at_once() {
            let dir = TempDir::new("fifo");
            let p = dir.join("pipe");
            let status = std::process::Command::new("mkfifo").arg(&p).status();
            if !status.is_ok_and(|s| s.success()) {
                return;
            }
            assert!(LocalBlob::open(&p, true, LocalOptions::default()).is_err());
        }

        /// A link to a directory beside a slide is not a directory of the slide: `is_dir` does
        /// not follow it (a link planted there would lead out of the slide's directory).
        #[cfg(unix)]
        #[test]
        fn a_link_to_a_directory_is_not_a_directory() {
            let root = TempDir::new("dir-link");
            let slide = root.join("slide");
            std::fs::create_dir_all(slide.join("sub")).unwrap();
            std::fs::create_dir_all(root.join("outside")).unwrap();
            write(&root.join("outside/x.dcm"), b"x");
            std::os::unix::fs::symlink(root.join("outside"), slide.join("link")).unwrap();
            let dir = LocalDir::new(&slide, LocalOptions::default());
            assert!(block_on(dir.is_dir("sub")).unwrap());
            assert!(
                !block_on(dir.is_dir("link")).unwrap(),
                "a link is not followed"
            );
            assert!(!block_on(dir.is_dir("missing")).unwrap());
            // nor when the slide is another file of the directory
            write(&slide.join("slide.dcm"), b"s");
            let (dir, name) =
                LocalDir::for_slide(&slide.join("slide.dcm"), LocalOptions::default()).unwrap();
            assert_eq!(name, "slide.dcm");
            assert!(!block_on(dir.is_dir("link")).unwrap());
        }

        /// The slide's own path may be a link (as `open` follows it): a DICOM series directory
        /// opened through a link is a directory.
        #[cfg(unix)]
        #[test]
        fn the_slides_own_link_to_a_directory_is_a_directory() {
            let root = TempDir::new("own-dir-link");
            std::fs::create_dir_all(root.join("mnt/case1")).unwrap();
            write(&root.join("mnt/case1/x.dcm"), b"x");
            std::os::unix::fs::symlink(root.join("mnt/case1"), root.join("case1")).unwrap();
            let (dir, name) =
                LocalDir::for_slide(&root.join("case1"), LocalOptions::default()).unwrap();
            assert!(block_on(dir.is_dir(&name)).unwrap());
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(unused_imports, reason = "the facade opens local slides with these")]
pub use files::*;
