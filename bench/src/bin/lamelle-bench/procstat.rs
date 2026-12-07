//! What the process costs, from the kernel: CPU time, memory, storage reads; and the two things a
//! benchmark does to the machine: pin itself to CPUs, drop slide files from the page cache.

use std::{
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

const MIB: f64 = (1 << 20) as f64;

/// User + system CPU time of the whole process (every thread), in seconds.
pub fn cpu_s() -> f64 {
    // SAFETY: getrusage fills the struct it is given.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: as above
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut u) };
    let s = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 * 1e-6;
    s(u.ru_utime) + s(u.ru_stime)
}

/// A `kB` field of `/proc/self/status` (`VmHWM`, `VmRSS`, `RssAnon`), in MiB.
pub fn status_mib(field: &str) -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix(field)?.strip_prefix(':'))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<f64>().ok())
        .map_or(0.0, |kb| kb / 1024.0)
}

/// Anonymous resident memory (MiB): the library's own memory, without the pages of memory-mapped
/// slide files (they count in RSS but are page cache).
pub fn anon_mib() -> f64 {
    status_mib("RssAnon")
}

/// Peak resident memory (MiB) since the last [`reset_peak`].
pub fn peak_rss_mib() -> f64 {
    status_mib("VmHWM")
}

/// Starts a new peak for [`peak_rss_mib`].
pub fn reset_peak() {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

/// Bytes the process read from storage (`/proc/self/io` `read_bytes`: what reached the disk,
/// page faults of mapped files included; page cache hits are not counted).
pub fn storage_read_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("read_bytes:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Read operations completed by the machine's whole disks (`/proc/diskstats`, field 4, over
/// the devices of `/sys/block` but loop and RAM disks): machine-wide, so meaningful only when
/// nothing else reads beside the run (a bench pod, a quiet laptop). Counts how a cold read
/// reached the disk: many small reads cost more than few large ones on a volume with an IOPS
/// cap.
pub fn disk_read_ops() -> u64 {
    std::fs::read_to_string("/proc/diskstats")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let name = *f.get(2)?;
            let whole = !name.starts_with("loop")
                && !name.starts_with("ram")
                && Path::new("/sys/block").join(name).exists();
            whole.then(|| f.get(3)?.parse::<u64>().ok()).flatten()
        })
        .sum()
}

/// Samples [`anon_mib`] every 10 ms until dropped, for the peak of anonymous memory (`VmHWM`
/// counts mapped file pages too).
pub struct AnonSampler {
    done: Arc<AtomicBool>,
    peak_kib: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AnonSampler {
    pub fn start() -> AnonSampler {
        let done = Arc::new(AtomicBool::new(false));
        let peak_kib = Arc::new(AtomicU64::new(0));
        let thread = {
            let (done, peak) = (done.clone(), peak_kib.clone());
            std::thread::Builder::new()
                .name("rss-sampler".into())
                .spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        peak.fetch_max((anon_mib() * 1024.0) as u64, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(10));
                    }
                })
                .expect("sampler thread")
        };
        AnonSampler {
            done,
            peak_kib,
            thread: Some(thread),
        }
    }

    /// Stops sampling; the peak in MiB.
    pub fn stop(mut self) -> f64 {
        self.done.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let last = anon_mib();
        (self.peak_kib.load(Ordering::Relaxed) as f64 / 1024.0).max(last)
    }
}

/// CPUs of a list such as `12-19` or `2,4,6`.
pub fn parse_cpus(list: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (usize, usize) = (a.parse().expect("CPU"), b.parse().expect("CPU"));
                out.extend(a..=b);
            }
            None => out.push(part.parse().expect("CPU")),
        }
    }
    out
}

/// Pins the calling thread to `cpus`; threads started afterwards inherit it (call it first in
/// `main`, before any library starts its threads).
pub fn pin(cpus: &[usize]) -> std::io::Result<()> {
    // SAFETY: a zeroed cpu_set_t is the empty set
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    for &c in cpus {
        // SAFETY: CPU_SET writes inside the set (a CPU past CPU_SETSIZE is ignored)
        unsafe { libc::CPU_SET(c, &mut set) };
    }
    // SAFETY: reads the set it is given, of that size
    if unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &raw const set) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// CPUs this process may run on.
pub fn allowed_cpus() -> Vec<usize> {
    // SAFETY: a zeroed cpu_set_t is the empty set
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: sched_getaffinity fills the set it is given, of that size
    if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &raw mut set) } != 0 {
        return Vec::new();
    }
    (0..libc::CPU_SETSIZE as usize)
        // SAFETY: reads inside the set, `c` below CPU_SETSIZE
        .filter(|&c| unsafe { libc::CPU_ISSET(c, &set) })
        .collect()
}

/// Evicts the pages of `files` from the page cache (`posix_fadvise(DONTNEED)`; pages another
/// process maps stay), then returns the fraction of their pages still resident (`mincore`).
pub fn drop_page_cache(files: &[PathBuf]) -> f64 {
    use std::os::fd::AsRawFd;
    for f in files {
        if let Ok(file) = std::fs::File::open(f) {
            // SAFETY: a valid descriptor; advice only.
            unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        }
    }
    let (mut resident, mut total) = (0u64, 0u64);
    for f in files {
        let (r, t) = resident_pages(f);
        resident += r;
        total += t;
    }
    if total == 0 {
        0.0
    } else {
        resident as f64 / total as f64
    }
}

/// A read-only shared mapping of a whole file, unmapped when dropped.
///
/// Invariant: `addr` is a live mapping of `len` bytes made by `mmap`, unmapped only by `Drop`.
/// [`Mapping::new`] is the only constructor.
struct Mapping {
    addr: NonNull<libc::c_void>,
    len: usize,
}

impl Mapping {
    /// `len` (> 0) bytes of `file` mapped read-only, `None` when it cannot be.
    fn new(file: &std::fs::File, len: usize) -> Option<Mapping> {
        use std::os::fd::AsRawFd;
        // SAFETY: a new read-only shared mapping chosen by the kernel: no memory of this
        // process is touched
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return None;
        }
        NonNull::new(addr).map(|addr| Mapping { addr, len })
    }

    /// One byte per page, bit 0 set when the page is resident (`mincore`).
    fn residency(&self, page: usize) -> Option<Vec<u8>> {
        let mut vec = vec![0u8; self.len.div_ceil(page)];
        // SAFETY: a live mapping of `len` bytes (invariant); mincore writes one byte per page
        // into a vector of that many bytes
        let r = unsafe { libc::mincore(self.addr.as_ptr(), self.len, vec.as_mut_ptr()) };
        (r == 0).then_some(vec)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: a live mapping (invariant), unmapped once (here)
        unsafe { libc::munmap(self.addr.as_ptr(), self.len) };
    }
}

/// (resident, total) pages of a file in the page cache.
fn resident_pages(path: &Path) -> (u64, u64) {
    let Ok(file) = std::fs::File::open(path) else {
        return (0, 0);
    };
    let len = file.metadata().map_or(0, |m| m.len()) as usize;
    if len == 0 {
        return (0, 0);
    }
    // SAFETY: no argument, no memory touched
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let Some(vec) = Mapping::new(&file, len).and_then(|m| m.residency(page)) else {
        return (0, 0);
    };
    (
        vec.iter().filter(|&&b| b & 1 == 1).count() as u64,
        vec.len() as u64,
    )
}

/// MiB of a byte count.
pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / MIB
}
