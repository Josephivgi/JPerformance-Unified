//! CPU use of every process, read the way Task Manager reads it, and then some.
//!
//! sysinfo asks each process for its CPU time through a process handle. Without
//! admin rights Windows refuses that handle for services (svchost), Defender,
//! System, dwm, csrss and the like, so sysinfo reports 0% for them. It also
//! reports 0% for a process on its first sample, so processes that live for a few
//! seconds (git, grep, node started by agents) never count.
//!
//! Here the numbers come from Windows itself, without sysinfo:
//! - `NtQuerySystemInformation` class 5 lists every process with its CPU time, no handle needed;
//! - class 8 gives each CPU's idle, kernel, user, DPC and interrupt time.
//!
//! The total, every process and the interrupt time are all divided by the same CPU
//! time, so they add up the way Task Manager's Processes tab does
//! (Δ CPU time ÷ (Δ elapsed × logical processors)).
//!
//! Task Manager never shows processes that live for less than a second, and agents
//! start dozens of them a second (git, conhost, bash). So between full reads a
//! background thread lists process ids 20 times a second (cheap: no CPU times, no
//! threads), opens each new process right away and keeps the handle, and reads its
//! final CPU time when it ends. A full read (about 20 ms of kernel time) only runs
//! once per sample. What is still left over is reported on its own row.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Row for CPU time spent handling hardware interrupts and DPCs (Task Manager's "System interrupts").
pub const INTERRUPTS: &str = "System interrupts";
/// Row for CPU used by processes that ended between two reads, too briefly to be caught.
pub const ENDED: &str = "Processes that already ended";

#[derive(Clone)]
struct Proc {
    /// Creation time (FILETIME), so a reused pid is not mistaken for the old process.
    created: i64,
    /// User + kernel time, in 100 ns units.
    total: u64,
    /// Shared, so carrying it from one read to the next costs no copy.
    name: Arc<str>,
}

#[derive(Clone, Copy, Default)]
struct Cpus {
    idle: u64,
    /// Kernel + user time; kernel time includes idle, DPC and interrupt time.
    all: u64,
    interrupts: u64,
}

/// CPU use over the time since the previous `take`, all as % of the whole machine (all cores = 100).
pub struct Window {
    /// Busy share of the machine, like Task Manager's CPU total.
    pub busy: f64,
    /// DPC + interrupt time, not charged to any process.
    pub interrupts: f64,
    /// CPU busy time no process or interrupt accounts for: processes that ended before they were ever read.
    pub ended: f64,
    /// Per program name, including processes that have since ended.
    pub by_name: HashMap<String, f64>,
    /// Per pid, for processes seen in this window.
    pub by_pid: HashMap<u32, f64>,
    /// How many processes of each program started in this window.
    pub starts: HashMap<String, u32>,
    /// Length of the window in seconds.
    pub secs: f64,
}

#[derive(Default)]
struct Acc {
    all: u64,
    idle: u64,
    interrupts: u64,
    by_name: HashMap<String, u64>,
    by_pid: HashMap<u32, u64>,
    starts: HashMap<String, u32>,
    from: i64,
}

impl Acc {
    fn add(&mut self, pid: u32, name: &str, d: u64) {
        if d > 0 {
            match self.by_name.get_mut(name) {
                Some(v) => *v += d,
                None => {
                    self.by_name.insert(name.to_string(), d);
                }
            }
            *self.by_pid.entry(pid).or_default() += d;
        }
    }
}

/// A process being followed between full reads.
struct Tracked {
    /// Creation time; -1 for a process seen in the quick list that could not be opened.
    created: i64,
    /// CPU time already counted, in 100 ns units.
    total: u64,
    name: Arc<str>,
    /// Kept open so the process's last CPU time can be read after it ends
    /// (a process object lives on while a handle to it is open).
    handle: Option<Handle>,
}

struct State {
    procs: HashMap<u32, Tracked>,
    /// When the last full read started (FILETIME).
    full_at: i64,
    prev_cpus: Option<Cpus>,
    acc: Acc,
    buf: Vec<u64>,
    pids: Vec<u32>,
    /// True when a background thread watches for new and ended processes between full reads.
    quick: bool,
}

impl State {
    fn new(quick: bool) -> State {
        let mut s = State { procs: HashMap::new(), full_at: 0, prev_cpus: None, acc: Acc::default(), buf: Vec::new(), pids: Vec::new(), quick };
        s.full_at = now_filetime();
        for (pid, p) in read_procs(&mut s.buf, |_, _| None) {
            let handle = if quick { Handle::open(pid, p.created) } else { None };
            s.procs.insert(pid, Tracked { created: p.created, total: p.total, name: p.name, handle });
        }
        s.prev_cpus = read_cpus();
        s.acc.from = s.full_at;
        s
    }

    /// Counts what an ended process used since it was last counted.
    fn ended(acc: &mut Acc, pid: u32, t: &Tracked) {
        if let Some(h) = &t.handle {
            if let Some((created, total)) = h.times() {
                if created == t.created {
                    acc.add(pid, &t.name, total.saturating_sub(t.total));
                }
            }
        }
    }

    /// Quick check (a list of process ids only): opens every new process right away and
    /// counts the last CPU time of every process that ended.
    fn quick_step(&mut self) {
        if !list_pids(&mut self.pids) {
            return;
        }
        let now: std::collections::HashSet<u32> = self.pids.iter().copied().collect();
        let gone: Vec<u32> = self.procs.keys().filter(|p| !now.contains(p)).copied().collect();
        for pid in gone {
            if let Some(t) = self.procs.remove(&pid) {
                Self::ended(&mut self.acc, pid, &t);
            }
        }
        for &pid in &self.pids {
            if pid == 0 || self.procs.contains_key(&pid) {
                continue;
            }
            let t = match Handle::open_new(pid) {
                Some((h, created, total, name)) => {
                    // A new process: everything it used so far falls in this window.
                    *self.acc.starts.entry(name.to_string()).or_default() += 1;
                    self.acc.add(pid, &name, total);
                    Tracked { created, total, name, handle: Some(h) }
                }
                // Not ours to open (a service, for example). The next full read counts it.
                None => Tracked { created: -1, total: 0, name: Arc::from(""), handle: None },
            };
            self.procs.insert(pid, t);
        }
    }

    /// Full read of every process's CPU time and the CPUs' totals.
    fn full_step(&mut self) {
        let at = now_filetime();
        let procs = &self.procs;
        let cur = read_procs(&mut self.buf, |pid, created| procs.get(&pid).filter(|t| t.created == created).map(|t| t.name.clone()));
        let (Some(cpus), Some(old)) = (read_cpus(), self.prev_cpus) else { return };
        if cur.is_empty() {
            return;
        }
        self.acc.all += cpus.all.saturating_sub(old.all);
        self.acc.idle += cpus.idle.saturating_sub(old.idle);
        self.acc.interrupts += cpus.interrupts.saturating_sub(old.interrupts);

        let gone: Vec<u32> = self.procs.keys().filter(|p| !cur.contains_key(p)).copied().collect();
        for pid in gone {
            if let Some(t) = self.procs.remove(&pid) {
                Self::ended(&mut self.acc, pid, &t);
            }
        }
        for (pid, p) in cur {
            if let Some(t) = self.procs.get_mut(&pid) {
                if t.created == p.created {
                    self.acc.add(pid, &t.name, p.total.saturating_sub(t.total));
                    t.total = p.total;
                    continue;
                }
                if t.created != -1 {
                    // The pid now belongs to a newer process; the old one ended.
                    let old = self.procs.remove(&pid).unwrap();
                    Self::ended(&mut self.acc, pid, &old);
                }
            }
            if p.created >= self.full_at {
                // Started since the last full read and not caught by the quick check.
                *self.acc.starts.entry(p.name.to_string()).or_default() += 1;
                self.acc.add(pid, &p.name, p.total);
            }
            let handle = if self.quick { Handle::open(pid, p.created) } else { None };
            self.procs.insert(pid, Tracked { created: p.created, total: p.total, name: p.name, handle });
        }
        self.full_at = at;
        self.prev_cpus = Some(cpus);
    }

    fn take(&mut self) -> Option<Window> {
        self.full_step();
        let from = self.acc.from;
        let acc = std::mem::replace(&mut self.acc, Acc { from: self.full_at, ..Acc::default() });
        if acc.all == 0 {
            return None;
        }
        let pct = |v: u64| v as f64 * 100.0 / acc.all as f64;
        let busy = pct(acc.all.saturating_sub(acc.idle));
        let interrupts = pct(acc.interrupts);
        let by_name: HashMap<String, f64> = acc.by_name.into_iter().map(|(k, v)| (k, pct(v))).collect();
        let by_pid = acc.by_pid.into_iter().map(|(k, v)| (k, pct(v))).collect();
        let procs: f64 = by_name.values().sum();
        let secs = ((self.full_at - from) as f64 / 1e7).max(0.001);
        Some(Window { busy, interrupts, ended: (busy - interrupts - procs).max(0.0), by_name, by_pid, starts: acc.starts, secs })
    }
}

/// Reads CPU use continuously; `take` returns what was used since the last call.
#[derive(Clone)]
pub struct Sampler {
    state: Arc<Mutex<State>>,
}

impl Sampler {
    /// Starts a background thread that checks for new and ended processes every `every`,
    /// using a cheap list of process ids. It stops when every clone of the sampler is dropped.
    pub fn start(every: Duration) -> Sampler {
        let state = Arc::new(Mutex::new(State::new(true)));
        let weak = Arc::downgrade(&state);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(every);
                let Some(s) = weak.upgrade() else { break };
                s.lock().unwrap().quick_step();
            }
        });
        Sampler { state }
    }

    /// A reader with no thread, for one-off measurements: `take` covers the time since the last call.
    pub fn manual() -> Sampler {
        Sampler { state: Arc::new(Mutex::new(State::new(false))) }
    }

    pub fn take(&self) -> Option<Window> {
        self.state.lock().unwrap().take()
    }
}

/// A process handle opened with the least access that can read CPU times. Closed on drop.
struct Handle(isize);

impl Handle {
    #[cfg(windows)]
    fn open(pid: u32, created: i64) -> Option<Handle> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return None;
        }
        let h = Handle(h as isize);
        // The pid may already belong to a newer process.
        (h.times().map(|t| t.0) == Some(created)).then_some(h)
    }

    #[cfg(not(windows))]
    fn open(_pid: u32, _created: i64) -> Option<Handle> {
        None
    }

    /// Opens a process seen for the first time: (handle, creation time, CPU time, program file name).
    #[cfg(windows)]
    fn open_new(pid: u32) -> Option<(Handle, i64, u64, Arc<str>)> {
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
        let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if h.is_null() {
            return None;
        }
        let h = Handle(h as isize);
        let (created, total) = h.times()?;
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(h.0 as _, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len) };
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&path[..len as usize]);
        let name = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        Some((h, created, total, Arc::from(name)))
    }

    #[cfg(not(windows))]
    fn open_new(_pid: u32) -> Option<(Handle, i64, u64, Arc<str>)> {
        None
    }

    /// (creation time, user + kernel time).
    #[cfg(windows)]
    fn times(&self) -> Option<(i64, u64)> {
        use windows_sys::Win32::Foundation::FILETIME;
        let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
        let ok = unsafe { windows_sys::Win32::System::Threading::GetProcessTimes(self.0 as _, &mut c, &mut e, &mut k, &mut u) };
        let v = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        (ok != 0).then(|| (v(c) as i64, v(k) + v(u)))
    }

    #[cfg(not(windows))]
    fn times(&self) -> Option<(i64, u64)> {
        None
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0 as _);
        }
    }
}

#[cfg(windows)]
fn now_filetime() -> i64 {
    let mut ft = windows_sys::Win32::Foundation::FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    unsafe { windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime(&mut ft) };
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

#[cfg(not(windows))]
fn now_filetime() -> i64 {
    0
}

/// Calls NtQuerySystemInformation, growing `buf` until the answer fits. Returns the bytes written.
#[cfg(windows)]
fn query(class: i32, buf: &mut Vec<u64>, start_len: usize) -> Option<usize> {
    use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    if buf.len() < start_len {
        buf.resize(start_len, 0);
    }
    for _ in 0..6 {
        let mut needed = 0u32;
        let len = (buf.len() * 8).min(u32::MAX as usize) as u32;
        // u64 elements keep the buffer 8-byte aligned, as the API expects.
        let status = unsafe { NtQuerySystemInformation(class, buf.as_mut_ptr().cast(), len, &mut needed) };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // Processes can start between calls, so leave some room.
            let want = (needed as usize).max(len as usize * 2) / 8 + 64 * 1024;
            buf.resize(want, 0);
            continue;
        }
        return (status >= 0).then_some((needed as usize).min(buf.len() * 8));
    }
    None
}

#[cfg(windows)]
/// `known` gives the name of a process already followed, so each name is decoded once.
fn read_procs(buf: &mut Vec<u64>, known: impl Fn(u32, i64) -> Option<Arc<str>>) -> HashMap<u32, Proc> {
    use windows_sys::Wdk::System::SystemInformation::SystemProcessInformation;
    // SYSTEM_PROCESS_INFORMATION field offsets (64-bit Windows).
    const CREATE_TIME: usize = 32;
    const USER_TIME: usize = 40;
    const KERNEL_TIME: usize = 48;
    const NAME_LEN: usize = 56;
    const NAME_PTR: usize = 64;
    const PID: usize = 80;

    let mut out = HashMap::with_capacity(1024);
    let Some(n) = query(SystemProcessInformation, buf, 256 * 1024) else { return out };
    let base = buf.as_ptr() as usize;
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
    let rd16 = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
    let rd32 = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let rd64 = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let mut at = 0usize;
    while at + PID + 8 <= bytes.len() {
        let next = rd32(at) as usize;
        let pid = rd64(at + PID) as u32;
        // Pid 0 is the System Idle Process: its "CPU time" is idle time.
        if pid != 0 {
            let created = rd64(at + CREATE_TIME) as i64;
            let total = rd64(at + USER_TIME).saturating_add(rd64(at + KERNEL_TIME));
            if let Some(name) = known(pid, created) {
                out.insert(pid, Proc { created, total, name });
                if next == 0 {
                    break;
                }
                at += next;
                continue;
            }
            // The name points into this same buffer.
            let len = rd16(at + NAME_LEN) as usize;
            let ptr = rd64(at + NAME_PTR) as usize;
            let name = if len > 0 && ptr >= base && ptr + len <= base + bytes.len() {
                let off = ptr - base;
                let units: Vec<u16> = bytes[off..off + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                Arc::from(String::from_utf16_lossy(&units))
            } else if pid == 4 {
                Arc::from("System")
            } else {
                Arc::from("")
            };
            out.insert(pid, Proc { created, total, name });
        }
        if next == 0 {
            break;
        }
        at += next;
    }
    out
}

/// Ids of all running processes; a cheap call, unlike the full list with CPU times.
#[cfg(windows)]
fn list_pids(out: &mut Vec<u32>) -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
    let mut cap = out.capacity().max(4096);
    loop {
        out.clear();
        out.resize(cap, 0);
        let cb = (cap * 4) as u32;
        let mut needed = 0u32;
        if unsafe { K32EnumProcesses(out.as_mut_ptr(), cb, &mut needed) } == 0 {
            return false;
        }
        if needed < cb {
            out.truncate(needed as usize / 4);
            return true;
        }
        // The list filled the buffer, so there may be more.
        cap *= 2;
    }
}

#[cfg(not(windows))]
fn list_pids(_out: &mut Vec<u32>) -> bool {
    false
}

#[cfg(windows)]
fn read_cpus() -> Option<Cpus> {
    // SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: idle, kernel, user, dpc, interrupt (i64 each), then a u32 count.
    const STRIDE: usize = 48;
    const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: i32 = 8;
    let n_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(64);
    let mut buf: Vec<u64> = Vec::new();
    let n = query(SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION, &mut buf, n_cpus * STRIDE / 8)?;
    let mut c = Cpus::default();
    for cpu in buf[..n / 8].chunks_exact(STRIDE / 8) {
        c.idle += cpu[0];
        c.all += cpu[1] + cpu[2];
        c.interrupts += cpu[3] + cpu[4];
    }
    (c.all > 0).then_some(c)
}

#[cfg(not(windows))]
fn read_procs(_buf: &mut Vec<u64>, _known: impl Fn(u32, i64) -> Option<Arc<str>>) -> HashMap<u32, Proc> {
    HashMap::new()
}

#[cfg(not(windows))]
fn read_cpus() -> Option<Cpus> {
    None
}
