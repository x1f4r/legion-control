//! CPU usage without a wait, when a node is asked again and again.
//!
//! Usage is a rate between two readings. A node that answered a moment ago still holds a first
//! one, so only a call after a quiet time has to take it and wait for a second. An open Overview
//! asks every five seconds and gets the usage since it last asked.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::available_parallelism;
use std::time::{Duration, Instant};

use legion_core::proto::ErrorBody;
use sysinfo::{CpuRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

use super::{blocking, failed};

/// How old a reading may be and still count as "just now". The Overview asks every 5 seconds.
const KEPT: Duration = Duration::from_secs(10);

/// The processor as a whole.
pub(super) struct CpuReading {
    pub(super) model: String,
    pub(super) cores: usize,
    /// In percent of all cores.
    pub(super) usage_pct: f64,
}

struct CpuMeter {
    system: System,
    read_at: Instant,
    /// Whether two readings were taken, so that there is a usage to tell.
    measured: bool,
    /// `sysinfo` ignores a core that appears later, so a change starts a new meter.
    cores: usize,
}

static CPU: Mutex<Option<CpuMeter>> = Mutex::new(None);

/// The usage since the last call, or over `interval` when that was long ago.
pub(super) async fn cpu(interval: Duration) -> Result<CpuReading, ErrorBody> {
    loop {
        match blocking(move || read_cpu(&mut lock(&CPU), interval)).await? {
            Ok(reading) => return Ok(reading),
            Err(wait) => tokio::time::sleep(wait).await,
        }
    }
}

/// A reading, or how long to wait before asking again.
fn read_cpu(
    slot: &mut Option<CpuMeter>,
    interval: Duration,
) -> Result<Result<CpuReading, Duration>, ErrorBody> {
    let cores = available_parallelism().map_or(0, usize::from);
    let kept = KEPT.max(interval * 2);
    let meter = match slot {
        Some(meter) if meter.read_at.elapsed() <= kept && meter.cores == cores => meter,
        slot => {
            let kind = RefreshKind::nothing().with_cpu(CpuRefreshKind::nothing().with_usage());
            let mut system = System::new_with_specifics(kind)
                .map_err(|error| failed("read the processor figures", &error))?;
            system.refresh_cpu_usage();
            *slot = Some(CpuMeter {
                system,
                read_at: Instant::now(),
                measured: false,
                cores,
            });
            return Ok(Err(interval));
        }
    };
    let age = meter.read_at.elapsed();
    if age >= interval {
        meter.system.refresh_cpu_usage();
        meter.read_at = Instant::now();
        meter.measured = true;
    } else if !meter.measured {
        return Ok(Err(interval - age));
    }
    let cpus = meter.system.cpus();
    Ok(Ok(CpuReading {
        model: cpus
            .first()
            .map(|cpu| cpu.brand().trim().to_owned())
            .unwrap_or_default(),
        cores: cpus.len(),
        usage_pct: f64::from(meter.system.global_cpu_usage()),
    }))
}

/// How much processor time every process had used at one moment.
pub(super) struct ProcTimes {
    at: Instant,
    used: HashMap<u32, ProcTime>,
}

#[derive(Clone, Copy)]
struct ProcTime {
    /// When it started, as a clock that may be set tells it.
    started_s: u64,
    /// How long it has been running.
    age_s: u64,
    used_ms: u64,
}

impl ProcTimes {
    /// Reads `kind`, which includes the CPU, into `system`, and notes the times.
    pub(super) fn read(system: &mut System, kind: ProcessRefreshKind) -> ProcTimes {
        let started = Instant::now();
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        ProcTimes {
            // Reading them all takes a while, and the middle is closest to when each was read.
            at: started + started.elapsed() / 2,
            used: system
                .processes()
                .iter()
                .map(|(pid, process)| {
                    let time = ProcTime {
                        started_s: process.start_time(),
                        age_s: process.run_time(),
                        used_ms: process.accumulated_cpu_time(),
                    };
                    (pid.as_u32(), time)
                })
                .collect(),
        }
    }

    /// What a process used since `earlier`, in percent of one core. One that started in between
    /// used all of its time in between.
    pub(super) fn usage_since(&self, earlier: &ProcTimes, pid: u32) -> f64 {
        let Some(now) = self.used.get(&pid) else {
            return 0.0;
        };
        let window = self.at.saturating_duration_since(earlier.at);
        if window.is_zero() {
            return 0.0;
        }
        let before = earlier.used.get(&pid);
        // Ages and start times are whole seconds, and setting the clock moves a start time.
        let before_ms = if now.age_s > window.as_secs() + 2 {
            before.map_or(now.used_ms, |before| before.used_ms)
        } else {
            before
                .filter(|before| before.started_s.abs_diff(now.started_s) <= 1)
                .map_or(0, |before| before.used_ms)
        };
        #[allow(clippy::cast_precision_loss)]
        let spent = now.used_ms.saturating_sub(before_ms) as f64 / 1000.0;
        spent / window.as_secs_f64() * 100.0
    }
}

/// The last two readings of the processes, at least an interval apart. The older one answers a call
/// that comes too soon after the newer one.
#[derive(Default)]
struct ProcHistory {
    newest: Option<Arc<ProcTimes>>,
    before: Option<Arc<ProcTimes>>,
}

impl ProcHistory {
    /// The newest reading that is at least `interval` old, or else the one that will be first, with
    /// how long that takes.
    fn earlier(&self, now: Instant, interval: Duration) -> Option<(Arc<ProcTimes>, Duration)> {
        let age = |times: &ProcTimes| now.saturating_duration_since(times.at);
        let kept = KEPT.max(interval * 2);
        let fresh = |times: &&Arc<ProcTimes>| age(times) <= kept;
        let newest = self.newest.as_ref().filter(fresh)?;
        if age(newest) >= interval {
            return Some((Arc::clone(newest), Duration::ZERO));
        }
        if let Some(before) = self.before.as_ref().filter(fresh) {
            return Some((Arc::clone(before), Duration::ZERO));
        }
        Some((Arc::clone(newest), interval - age(newest)))
    }

    fn add(&mut self, times: Arc<ProcTimes>, interval: Duration) {
        if let Some(newest) = &self.newest
            && times.at.saturating_duration_since(newest.at) < interval
        {
            return;
        }
        self.before = self.newest.replace(times);
    }
}

static PROCS: Mutex<Option<ProcHistory>> = Mutex::new(None);

/// A reading of the processes to measure from, at least `interval` old: one kept from a call a
/// moment ago, or a new one that had to wait.
pub(super) async fn earlier_proc_times(interval: Duration) -> Result<Arc<ProcTimes>, ErrorBody> {
    let kept = lock(&PROCS)
        .get_or_insert_default()
        .earlier(Instant::now(), interval);
    let (times, wait) = match kept {
        Some(kept) => kept,
        None => {
            let times = blocking(move || {
                let mut system =
                    System::new().map_err(|error| failed("list the processes", &error))?;
                let kind = ProcessRefreshKind::nothing().with_cpu().without_tasks();
                Ok(Arc::new(ProcTimes::read(&mut system, kind)))
            })
            .await?;
            keep_proc_times(&times, interval);
            (times, interval)
        }
    };
    tokio::time::sleep(wait).await;
    Ok(times)
}

/// Keeps a reading for the calls after this one.
pub(super) fn keep_proc_times(times: &Arc<ProcTimes>, interval: Duration) {
    lock(&PROCS)
        .get_or_insert_default()
        .add(Arc::clone(times), interval);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_millis(250);

    /// A reading from `(pid, started_s, age_s, used_ms)` rows.
    fn times(at: Instant, rows: &[(u32, u64, u64, u64)]) -> Arc<ProcTimes> {
        let used = rows
            .iter()
            .map(|&(pid, started_s, age_s, used_ms)| {
                let time = ProcTime {
                    started_s,
                    age_s,
                    used_ms,
                };
                (pid, time)
            })
            .collect();
        Arc::new(ProcTimes { at, used })
    }

    #[test]
    fn a_process_is_measured_between_two_readings() {
        let start = Instant::now();
        let earlier = times(
            start,
            &[
                (1, 10, 90, 5_000),
                (2, 10, 90, 5_000),
                (3, 99, 1, 500),
                (5, 10, 90, 5_000),
            ],
        );
        let later = times(
            start + Duration::from_secs(5),
            &[
                (1, 10, 95, 7_500),
                (2, 103, 2, 1_000),
                (3, 100, 5, 1_500),
                (4, 103, 2, 10_000),
                (5, 3_610, 95, 7_500),
                (6, 10, 95, 60_000),
            ],
        );
        let usage = |pid| later.usage_since(&earlier, pid);
        assert_eq!(usage(1), 50.0);
        assert_eq!(usage(2), 20.0, "the id of an ended process, used again");
        assert_eq!(usage(3), 20.0, "a young process, its start rounded up");
        assert_eq!(usage(4), 200.0, "started in between, on several cores");
        assert_eq!(usage(5), 50.0, "the clock was set in between");
        assert_eq!(usage(6), 0.0, "ran before, but could not be read then");
        assert_eq!(usage(7), 0.0, "gone");
        assert_eq!(later.usage_since(&later, 1), 0.0);
    }

    #[test]
    fn only_a_call_after_a_quiet_time_waits() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut history = ProcHistory::default();
        assert!(history.earlier(start, INTERVAL).is_none());

        history.add(times(start, &[]), INTERVAL);
        let (from, wait) = history.earlier(at(100), INTERVAL).unwrap();
        assert_eq!((from.at, wait), (start, Duration::from_millis(150)));
        let (from, wait) = history.earlier(at(5_000), INTERVAL).unwrap();
        assert_eq!((from.at, wait), (start, Duration::ZERO));

        // One call right after another measures from the reading before.
        history.add(times(at(5_000), &[]), INTERVAL);
        history.add(times(at(5_100), &[]), INTERVAL);
        let (from, wait) = history.earlier(at(5_200), INTERVAL).unwrap();
        assert_eq!((from.at, wait), (start, Duration::ZERO));
        let (from, _) = history.earlier(at(5_250), INTERVAL).unwrap();
        assert_eq!(from.at, at(5_000));

        assert!(history.earlier(at(15_001), INTERVAL).is_none());
    }

    #[test]
    fn the_processor_needs_two_readings_once() {
        let mut slot = None;
        let mut read = |interval| read_cpu(&mut slot, interval).unwrap();
        assert_eq!(read(INTERVAL).err(), Some(INTERVAL));
        assert!(read(INTERVAL).is_err());
        std::thread::sleep(INTERVAL);
        let reading = read(INTERVAL).ok().unwrap();
        assert!(reading.cores > 0);
        assert!((0.0..=100.0).contains(&reading.usage_pct));
        // The next call, however soon, has an answer.
        assert!(read(INTERVAL).is_ok());
    }
}
