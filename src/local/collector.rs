//! Background collector. Runs as `JPerformance.exe --collector`, samples the whole
//! system every few seconds and rolls per-app usage up into one row per minute.

use super::{db, describe, leaks, procs, ramclean, tree};
use crate::paths;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use sysinfo::{Networks, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Apps below all of these in a minute are not stored, to keep the database small.
const MIN_CPU_PCT: f64 = 0.05;
const MIN_MEM_BYTES: u64 = 40 * 1024 * 1024;
const MIN_IO_BYTES: u64 = 1024 * 1024;
const MAX_APPS_PER_MINUTE: usize = 60;

#[derive(Default)]
struct Acc {
    cpu_sum: f64,
    cpu_max: f64,
    mem_sum: u64,
    mem_max: u64,
    io: u64,
    procs: i64,
}

#[derive(Default)]
struct Now {
    cpu: f64,
    mem: u64,
    private: u64,
    io: u64,
    /// Processes started per second.
    starts: f64,
    procs: i64,
}

pub fn log(msg: &str) {
    crate::log(msg);
}

/// Records this PC until `stop` is set or recording is turned off.
pub fn run(stop: &AtomicBool) -> Result<(), String> {
    let mut conn = db::open(&paths::local_db()).map_err(|e| e.to_string())?;
    let started = chrono::Utc::now().timestamp();
    db::mark_collector_started(&conn, std::process::id(), started).map_err(|e| e.to_string())?;
    super::recorder::spawn();

    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let mut sys = System::new();
    let mut nets = Networks::new_with_refreshed_list();
    let kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_disk_usage()
        .with_exe(UpdateKind::OnlyIfNotSet)
        // Read once per process, so automatic clean-up can tell a dev server from a leftover helper.
        .with_cmd(UpdateKind::OnlyIfNotSet);
    sys.refresh_cpu_usage();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    // Checks for new and ended processes 20 times a second, so short-lived processes count too.
    let cpu_use = super::cputimes::Sampler::start(Duration::from_millis(50));
    let mut sensors = super::sensors::Sensors::new();
    log(&format!("hardware sensors: {}", sensors.status()));
    let mut last = Instant::now();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_secs(1)));

    let mut described: HashSet<String> = HashSet::new();
    // Last window title saved per app, so the apps table is only written on change.
    let mut saved_titles: HashMap<String, String> = HashMap::new();
    let mut minute_acc: HashMap<String, Acc> = HashMap::new();
    let mut minute_samples: u32 = 0;
    let mut current_minute: Option<i64> = None;
    let mut last_prune = Instant::now() - Duration::from_secs(3600);
    let mut last_settings_check = Instant::now();
    let mut interval = db::setting_i64(&conn, db::KEY_INTERVAL, db::DEFAULT_INTERVAL).clamp(1, 60);
    // When each process last used the CPU, by (pid, start time), so idle sessions and left-over helpers can be found.
    let mut activity: HashMap<(u32, i64), (u64, i64)> = HashMap::new();
    let mut last_activity_write = Instant::now();
    let my_session = tree::my_session();
    // When the RAM cleaner last trimmed each process, so it is not trimmed again every minute.
    let mut trimmed: HashMap<(u32, i64), i64> = HashMap::new();
    // Leaks are looked for a few minutes apart, on the recorder's own samples.
    let mut last_leak_check = Instant::now();

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if last_settings_check.elapsed() >= Duration::from_secs(5) {
            last_settings_check = Instant::now();
            if !db::tracking_enabled(&conn) {
                log("tracking turned off, collector exiting");
                break;
            }
            interval = db::setting_i64(&conn, db::KEY_INTERVAL, db::DEFAULT_INTERVAL).clamp(1, 60);
        }

        sys.refresh_cpu_usage();
        sys.refresh_memory();
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        nets.refresh(true);
        let cpu_win = cpu_use.take();
        let elapsed_ms = last.elapsed().as_millis().max(1) as i64;
        last = Instant::now();
        let ts = chrono::Utc::now().timestamp();

        // Group processes by executable name (all chrome.exe processes count as one app).
        let mut apps: HashMap<String, Now> = HashMap::new();
        let mut io_read = 0u64;
        let mut io_write = 0u64;
        for (pid, p) in sys.processes() {
            if pid.as_u32() == 0 {
                continue; // System Idle Process
            }
            let name = p.name().to_string_lossy().to_string();
            let du = p.disk_usage();
            io_read += du.read_bytes;
            io_write += du.written_bytes;
            let e = apps.entry(name.clone()).or_default();
            if cpu_win.is_none() {
                e.cpu += p.cpu_usage() as f64 / cores;
            }
            e.mem += p.memory();
            // On Windows this is the process's private bytes (its share of the commit charge).
            e.private += p.virtual_memory();
            e.io += du.read_bytes + du.written_bytes;
            e.procs += 1;

            if !described.contains(&name) {
                described.insert(name.clone());
                let exe = p.exe().map(|e| e.to_path_buf());
                let desc = exe.as_deref().and_then(describe::file_description);
                let exe_s = exe.as_ref().map(|e| e.display().to_string());
                if let Err(e) = db::upsert_app(&conn, &name, exe_s.as_deref(), desc.as_deref(), ts) {
                    log(&format!("upsert_app failed: {e}"));
                }
            }
        }

        // CPU per program from the sampler, including processes that ended since the last sample,
        // plus the time no running process accounts for, so the list adds up to the total.
        if let Some(w) = &cpu_win {
            use super::cputimes::{ENDED, INTERRUPTS};
            for (name, cpu) in &w.by_name {
                if !name.is_empty() {
                    apps.entry(name.clone()).or_default().cpu += cpu;
                }
            }
            for (name, n) in &w.starts {
                if !name.is_empty() {
                    apps.entry(name.clone()).or_default().starts += *n as f64 / w.secs;
                }
            }
            apps.entry(INTERRUPTS.to_string()).or_default().cpu += w.interrupts;
            apps.entry(ENDED.to_string()).or_default().cpu += w.ended;
        }

        // A process counts as active when it used more than 0.5% of one core since the last sample.
        let busy_ms = (elapsed_ms as u64 / 200).max(5);
        let mut alive: HashSet<(u32, i64)> = HashSet::with_capacity(activity.len());
        for (pid, p) in sys.processes() {
            let key = (pid.as_u32(), p.start_time() as i64);
            let cpu_ms = p.accumulated_cpu_time();
            alive.insert(key);
            let e = activity.entry(key).or_insert((cpu_ms, ts));
            if cpu_ms.saturating_sub(e.0) > busy_ms {
                e.1 = ts;
            }
            e.0 = cpu_ms;
        }
        activity.retain(|k, _| alive.contains(k));
        if last_activity_write.elapsed() >= Duration::from_secs(60) {
            last_activity_write = Instant::now();
            let rows: Vec<(u32, i64, i64)> = activity.iter().map(|(&(pid, st), &(_, at))| (pid, st, at)).collect();
            if let Err(e) = db::write_activity(&mut conn, &rows) {
                log(&format!("write_activity failed: {e}"));
            }
            if db::setting_i64(&conn, db::KEY_AUTO_CLEANUP, 0) != 0 {
                let idle_for = db::setting_i64(&conn, db::KEY_AUTO_CLEANUP_MIN, db::DEFAULT_AUTO_CLEANUP_MIN).max(1) * 60;
                auto_cleanup(&conn, &sys, cores, &activity, ts, idle_for, my_session);
            }
            if db::setting_i64(&conn, db::KEY_RAM_CLEAN, 1) != 0 {
                let level = db::setting_i64(&conn, db::KEY_RAM_CLEAN_PCT, db::DEFAULT_RAM_CLEAN_PCT).clamp(50, 99) as f64;
                let before = sys.used_memory();
                let total = sys.total_memory().max(1);
                if before as f64 * 100.0 / total as f64 >= level {
                    let idle_for = db::setting_i64(&conn, db::KEY_AUTO_CLEANUP_MIN, db::DEFAULT_AUTO_CLEANUP_MIN).max(1) * 60;
                    let freed = ramclean::run(&sys, &activity, &mut trimmed, ts, idle_for, my_session);
                    if !freed.is_empty() {
                        // Memory in use is read again so the page can show what the pass moved out of RAM.
                        sys.refresh_memory();
                        let now_used = sys.used_memory();
                        let bytes: u64 = freed.iter().map(|f| f.bytes).sum();
                        let procs: usize = freed.iter().map(|f| f.procs).sum();
                        for f in &freed {
                            log(&format!("RAM cleaner freed {} MB from {} ({} processes)", f.bytes / 1_048_576, f.app, f.procs));
                        }
                        // The pass and the apps it emptied go in together, so the page never shows half a pass.
                        match conn.transaction() {
                            Ok(tx) => {
                                let saved = db::log_ram_run(&tx, ts, before, total, now_used, level as i64, freed.len(), procs, bytes, true)
                                    .and_then(|run| {
                                        for f in &freed {
                                            db::log_ram_item(&tx, run, ts, &f.app, f.procs, f.bytes, true)?;
                                        }
                                        Ok(())
                                    });
                                if let Err(e) = saved.and_then(|()| tx.commit()) {
                                    log(&format!("could not save the RAM pass: {e}"));
                                }
                            }
                            Err(e) => log(&format!("could not save the RAM pass: {e}")),
                        }
                    }
                }
            }
        }
        // A memory leak is a slow climb, so looking for one every few minutes is plenty.
        if last_leak_check.elapsed() >= Duration::from_secs(300) {
            last_leak_check = Instant::now();
            if let Err(e) = leaks::detect(&conn, ts) {
                log(&format!("leak check failed: {e}"));
            }
        }

        let (net_rx, net_tx) = nets
            .iter()
            .fold((0u64, 0u64), |(r, t), (_, n)| (r + n.received(), t + n.transmitted()));

        let hardware = sensors.read();
        let (commit_used, commit_total) = commit_charge();
        let sample = db::SystemSample {
            commit_used,
            commit_total,
            ts,
            cpu: cpu_win.as_ref().map_or(sys.global_cpu_usage() as f64, |w| w.busy),
            cpu_temp_c: hardware.cpu_temp_c,
            mem_used: sys.used_memory(),
            mem_total: sys.total_memory(),
            io_read,
            io_write,
            net_rx,
            net_tx,
            interval_ms: elapsed_ms,
            proc_count: apps.values().map(|n| n.procs).sum(),
            app_count: apps.values().filter(|n| n.procs > 0).count() as i64,
        };

        // Taskbar window titles per app.
        let mut titles: HashMap<String, Vec<String>> = HashMap::new();
        for (pid, list) in procs::window_titles() {
            if let Some(p) = sys.process(sysinfo::Pid::from_u32(pid)) {
                let entry = titles.entry(p.name().to_string_lossy().to_string()).or_default();
                for t in list {
                    if !entry.contains(&t) {
                        entry.push(t);
                    }
                }
            }
        }
        for (app, list) in &titles {
            let first = &list[0];
            if saved_titles.get(app) != Some(first) {
                if let Err(e) = db::set_window_title(&conn, app, first) {
                    log(&format!("set_window_title failed: {e}"));
                }
                saved_titles.insert(app.clone(), first.clone());
            }
        }

        // Every running app, for the live views and the Running apps page.
        let live: Vec<db::LiveApp> = apps
            .iter()
            .map(|(name, n)| db::LiveApp {
                app: name.clone(),
                cpu: n.cpu,
                mem: n.mem,
                io_rate: n.io as f64 * 1000.0 / elapsed_ms as f64,
                procs: n.procs,
                // Every open window, so the Running row shows all the windows Stop would close.
                titles: titles.get(name).map(|t| t.join(" | ")),
                private: n.private,
                starts: n.starts,
            })
            .collect();

        let gpu_rows: Vec<db::GpuSample> = hardware
            .gpus
            .iter()
            .map(|g| db::GpuSample {
                key: g.key.clone(),
                name: g.name.clone(),
                usage: g.usage,
                temp_c: g.temp_c,
                mem_used: g.mem_used,
                mem_total: g.mem_total,
            })
            .collect();
        if let Err(e) = db::write_sample(&mut conn, &sample, &live, &gpu_rows) {
            log(&format!("write_sample failed: {e}"));
        }

        // Per-minute rollup.
        let minute = ts - ts.rem_euclid(60);
        if current_minute.is_some_and(|m| m != minute) {
            flush_minute(&mut conn, current_minute.unwrap(), &minute_acc, minute_samples);
            minute_acc.clear();
            minute_samples = 0;
        }
        current_minute = Some(minute);
        minute_samples += 1;
        for (name, n) in apps {
            let a = minute_acc.entry(name).or_default();
            a.cpu_sum += n.cpu;
            a.cpu_max = a.cpu_max.max(n.cpu);
            a.mem_sum += n.mem;
            a.mem_max = a.mem_max.max(n.mem);
            a.io += n.io;
            a.procs = a.procs.max(n.procs);
        }

        if last_prune.elapsed() >= Duration::from_secs(3600) {
            last_prune = Instant::now();
            let days = db::setting_i64(&conn, db::KEY_RETENTION, db::DEFAULT_RETENTION).max(1);
            match db::prune(&conn, ts - days * 86_400) {
                Ok(n) if n > 0 => log(&format!("removed {n} rows older than {days} days")),
                Err(e) => log(&format!("prune failed: {e}")),
                _ => {}
            }
        }

        let target = Duration::from_secs(interval as u64);
        let end = Instant::now() + target.saturating_sub(last.elapsed());
        while Instant::now() < end && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    if let Some(m) = current_minute {
        flush_minute(&mut conn, m, &minute_acc, minute_samples);
    }
    Ok(())
}

/// Memory promised to programs and the most Windows can promise (RAM plus page file).
/// When the two meet, programs fail to start or crash even if RAM looks free.
pub fn commit_charge() -> (u64, u64) {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 {
        return (0, 0);
    }
    (m.ullTotalPageFile.saturating_sub(m.ullAvailPageFile), m.ullTotalPageFile)
}

/// Ends idle shells that were left running after the program that
/// started them closed, once they have been idle for `idle_for` seconds. Only the user's own session.
fn auto_cleanup(conn: &rusqlite::Connection, sys: &System, cores: f64, activity: &HashMap<(u32, i64), (u64, i64)>, ts: i64, idle_for: i64, session: Option<u32>) {
    let act: HashMap<(u32, i64), i64> = activity.iter().map(|(k, v)| (*k, v.1)).collect();
    let t = tree::Tree::build(sys, cores, None, &act, ts);
    let targets: Vec<(u32, i64)> = t
        .suggestions(session)
        .into_iter()
        .filter(|s| s.kind == "orphan" && s.checked && s.sum.idle >= idle_for)
        .map(|s| (s.pid, s.started))
        .collect();
    if targets.is_empty() {
        return;
    }
    for r in tree::stop_trees(&t, &targets, true) {
        if let procs::StopResult::Ended(n) = r.result {
            log(&format!("auto clean-up ended {} ({n} processes)", r.name));
            let _ = db::log_cleanup(conn, ts, &r.name, n, r.mem, "Left running after the program that started it closed", true);
        }
    }
}

fn flush_minute(conn: &mut rusqlite::Connection, minute: i64, acc: &HashMap<String, Acc>, samples: u32) {
    if samples == 0 {
        return;
    }
    let n = samples as f64;
    let mut rows: Vec<db::AppMinute> = acc
        .iter()
        .map(|(app, a)| db::AppMinute {
            app: app.clone(),
            cpu_avg: a.cpu_sum / n,
            cpu_max: a.cpu_max,
            mem_avg: (a.mem_sum as f64 / n) as u64,
            mem_max: a.mem_max,
            io_bytes: a.io,
            procs: a.procs,
        })
        .filter(|r| r.cpu_avg >= MIN_CPU_PCT || r.mem_avg >= MIN_MEM_BYTES || r.io_bytes >= MIN_IO_BYTES)
        .collect();
    // Keep the heaviest apps by CPU, then fill with the heaviest by memory.
    if rows.len() > MAX_APPS_PER_MINUTE {
        rows.sort_by(|a, b| b.cpu_avg.total_cmp(&a.cpu_avg));
        let mut keep: Vec<db::AppMinute> = rows.drain(..MAX_APPS_PER_MINUTE / 2).collect();
        rows.sort_by(|a, b| b.mem_avg.cmp(&a.mem_avg));
        keep.extend(rows.into_iter().take(MAX_APPS_PER_MINUTE / 2));
        rows = keep;
    }
    if let Err(e) = db::write_minute(conn, minute, &rows) {
        log(&format!("write_minute failed: {e}"));
    }
}
