//! CPU use of every process, read the way Task Manager reads it.
//!
//! sysinfo asks each process for its CPU time through a process handle. Without
//! admin rights Windows refuses that handle for services (svchost), Defender,
//! System, dwm, csrss and the like, so sysinfo reports 0% for them. It also
//! reports 0% for a process on its first sample, so processes that live for a few
//! seconds (git, grep, node started by agents) never count. Together that left
//! most of the CPU out of the apps list.
//!
//! `NtQuerySystemInformation(SystemProcessInformation)` lists the CPU time of
//! every process in one call and needs no handle, so nothing is left out.

use std::collections::HashMap;

#[derive(Clone, Copy)]
struct Proc {
    /// Creation time (FILETIME), so a reused pid is not mistaken for the old process.
    created: i64,
    /// User + kernel time, in 100 ns units.
    total: u64,
}

pub struct Usage {
    prev: HashMap<u32, Proc>,
    prev_at: i64,
    cores: f64,
}

impl Usage {
    pub fn new(cores: f64) -> Usage {
        Usage { prev: read(), prev_at: now_filetime(), cores: cores.max(1.0) }
    }

    /// CPU use per pid since the last call, as % of the whole machine (all cores = 100).
    /// Empty when the list could not be read; callers then fall back to sysinfo.
    pub fn sample(&mut self) -> HashMap<u32, f64> {
        let cur = read();
        let now = now_filetime();
        let mut out = HashMap::with_capacity(cur.len());
        if cur.is_empty() {
            return out;
        }
        let span = (now - self.prev_at).max(1) as f64 * self.cores;
        for (&pid, p) in &cur {
            let base = match self.prev.get(&pid) {
                Some(old) if old.created == p.created => old.total,
                // Started since the last sample: all of its CPU time falls in this window.
                _ if p.created >= self.prev_at => 0,
                _ => continue,
            };
            out.insert(pid, p.total.saturating_sub(base) as f64 * 100.0 / span);
        }
        self.prev = cur;
        self.prev_at = now;
        out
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

#[cfg(windows)]
fn read() -> HashMap<u32, Proc> {
    use windows_sys::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    // SYSTEM_PROCESS_INFORMATION field offsets (64-bit Windows).
    const CREATE_TIME: usize = 32;
    const USER_TIME: usize = 40;
    const KERNEL_TIME: usize = 48;
    const PID: usize = 80;

    let mut out = HashMap::new();
    // u64 elements keep the buffer 8-byte aligned, as the API expects.
    let mut buf: Vec<u64> = vec![0; 256 * 1024];
    let mut tries = 0;
    loop {
        let mut needed = 0u32;
        let len = (buf.len() * 8).min(u32::MAX as usize) as u32;
        let status = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr().cast(), len, &mut needed) };
        if status == STATUS_INFO_LENGTH_MISMATCH && tries < 5 {
            tries += 1;
            // Processes can start between calls, so leave some room.
            buf = vec![0; (needed as usize).max(len as usize * 2) / 8 + 64 * 1024];
            continue;
        }
        if status < 0 {
            return out;
        }
        break;
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
    let rd32 = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let rd64 = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    let mut at = 0usize;
    while at + PID + 8 <= bytes.len() {
        let next = rd32(at) as usize;
        let pid = rd64(at + PID) as u32;
        // Pid 0 is the System Idle Process: its "CPU time" is idle time.
        if pid != 0 {
            out.insert(pid, Proc { created: rd64(at + CREATE_TIME) as i64, total: rd64(at + USER_TIME).saturating_add(rd64(at + KERNEL_TIME)) });
        }
        if next == 0 {
            break;
        }
        at += next;
    }
    out
}

#[cfg(not(windows))]
fn read() -> HashMap<u32, Proc> {
    HashMap::new()
}
