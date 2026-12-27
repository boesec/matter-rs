//! The statistics of the service, `<name>/maintenance/stats` (specification section 7): one
//! retained JSON object at a fixed interval.
//!
//! The object has what the specification names and a service without a managed heap or an
//! event loop can tell (`rss`, `cpu`, `uptime`, `ts`), and next to it what the host counts
//! about itself ([`ServiceStatistics`]). Every field is a number. One that is not known is
//! left out, never zero: `rss` and `cpu` come from the `/proc` of Linux and are absent
//! elsewhere.

use std::path::Path;
use std::time::Duration;

use matter_rs_adapter_api::ServiceStatistics;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::instance::now_millis;

/// The topic below the instance name.
pub(crate) const TOPIC_SUFFIX: &str = "maintenance/stats";

/// Where Linux tells a process about itself.
const PROCESS_DIRECTORY: &str = "/proc/self";

/// One tick of the processor times in `/proc/self/stat`. The kernel gives them in units of
/// `USER_HZ`, which is 100 per second on every architecture this service is built for,
/// whatever the timer frequency of the kernel is (`man 5 proc_pid_stat`, `man 7 time`).
const TICK: Duration = Duration::from_millis(10);

/// The shortest time the processor use is computed over. The ticks are too coarse for less:
/// one tick more or less would be several percent.
const SHORTEST_CPU_WINDOW: Duration = Duration::from_secs(1);

/// What the operating system says about the process at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Process {
    /// The resident set size in bytes.
    rss: Option<u64>,
    /// The processor time all threads have used since the process started.
    cpu_time: Option<Duration>,
}

impl Process {
    /// Reads the files of `directory`; whatever is missing or not understood is `None`.
    fn read(directory: &Path) -> Self {
        let text = |name: &str| std::fs::read_to_string(directory.join(name)).ok();
        Self {
            rss: text("status").as_deref().and_then(parse_rss),
            cpu_time: text("stat").as_deref().and_then(parse_cpu_time),
        }
    }
}

/// The resident set size in bytes from the text of `/proc/<pid>/status`: the line
/// `VmRSS:     7340 kB`.
fn parse_rss(status: &str) -> Option<u64> {
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    let mut words = line.split_ascii_whitespace();
    let kib: u64 = words.next()?.parse().ok()?;
    if words.next()? != "kB" {
        return None;
    }
    kib.checked_mul(1024)
}

/// The processor time from the text of `/proc/<pid>/stat`: the fields `utime` and `stime`, the
/// 14th and the 15th. The second field is the name of the program in parentheses, which may
/// contain spaces and parentheses itself, so the fields are counted from the last one.
fn parse_cpu_time(stat: &str) -> Option<Duration> {
    let (_, fields) = stat.rsplit_once(')')?;
    // The first field here is the third of the file.
    let mut fields = fields.split_ascii_whitespace().skip(11);
    let user: u32 = fields.next()?.parse().ok()?;
    let system: u32 = fields.next()?.parse().ok()?;
    TICK.checked_mul(user)?
        .checked_add(TICK.checked_mul(system)?)
}

/// The processor use between two moments.
#[derive(Debug, Default)]
struct CpuMeter {
    /// The moment the next use is computed from, and the processor time used up to it.
    since: Option<(Instant, Duration)>,
}

impl CpuMeter {
    /// The use since the last one that was computed, in percent of one core with one decimal.
    /// `None` when the time is not known, for the first moment, and for one that follows too
    /// soon: that one is left out and the next one covers it.
    fn percent(&mut self, now: Instant, used: Option<Duration>) -> Option<f64> {
        let used = used?;
        let Some((since, before)) = self.since else {
            self.since = Some((now, used));
            return None;
        };
        let elapsed = now.saturating_duration_since(since);
        if elapsed < SHORTEST_CPU_WINDOW {
            return None;
        }
        self.since = Some((now, used));
        let spent = used.checked_sub(before)?;
        let percent = spent.as_secs_f64() / elapsed.as_secs_f64() * 100.0;
        Some((percent * 10.0).round() / 10.0)
    }
}

/// Builds the object of an instance and says when the next one is due.
#[derive(Debug)]
pub(crate) struct Statistics {
    interval: Duration,
    next: Instant,
    cpu: CpuMeter,
}

impl Statistics {
    /// The statistics of an instance that starts now, every `interval` seconds; `None` for 0,
    /// which switches them off. The first processor use counts from here.
    pub(crate) fn start(interval: u32) -> Option<Self> {
        if interval == 0 {
            return None;
        }
        let now = Instant::now();
        let mut cpu = CpuMeter::default();
        cpu.percent(now, Process::read(Path::new(PROCESS_DIRECTORY)).cpu_time);
        Some(Self {
            interval: Duration::from_secs(u64::from(interval)),
            next: now,
            cpu,
        })
    }

    /// When the next object is due.
    pub(crate) const fn next(&self) -> Instant {
        self.next
    }

    /// The object of this moment. The next one is due an interval from now, however long ago
    /// the last one was: what was due meanwhile is not made up for.
    pub(crate) fn take(&mut self, service: Option<&ServiceStatistics>) -> String {
        let now = Instant::now();
        self.next = now + self.interval;
        // The files of `/proc` are made by the kernel when they are read: nothing here waits
        // for a disk.
        let process = Process::read(Path::new(PROCESS_DIRECTORY));
        let cpu = self.cpu.percent(now, process.cpu_time);
        document(process.rss, cpu, service, now_millis())
    }
}

/// The JSON object; every value that is `None` is left out.
fn document(
    rss: Option<u64>,
    cpu: Option<f64>,
    service: Option<&ServiceStatistics>,
    ts: u64,
) -> String {
    let nodes = service.and_then(|service| service.nodes);
    let fields = [
        ("rss", rss.map(|rss| json!(rss))),
        ("cpu", cpu.map(|cpu| json!(cpu))),
        ("uptime", service.map(|s| json!(s.uptime.as_secs()))),
        ("ts", Some(json!(ts))),
        ("fabrics", service.and_then(|s| s.fabrics).map(Value::from)),
        ("endpoints", service.map(|s| json!(s.endpoints))),
        (
            "endpoints_max",
            service.and_then(|s| s.max_endpoints).map(Value::from),
        ),
        ("nodes", nodes.map(|nodes| json!(nodes.total))),
        ("nodes_reachable", nodes.map(|nodes| json!(nodes.reachable))),
        ("adapters", service.map(|s| json!(s.adapters.total))),
        (
            "adapters_healthy",
            service.map(|s| json!(s.adapters.healthy)),
        ),
    ];
    let object: Map<String, Value> = fields
        .into_iter()
        .filter_map(|(name, value)| Some((String::from(name), value?)))
        .collect();
    Value::Object(object).to_string()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use proptest::prelude::*;
    use tokio::time::Instant;

    use super::{CpuMeter, Process, Statistics, document, parse_cpu_time, parse_rss};

    const STATUS: &str = "Name:\tmatter-rs\nVmPeak:\t  300000 kB\nVmHWM:\t    9000 kB\n\
                          VmRSS:\t    7340 kB\nThreads:\t7\n";
    /// The program name has spaces and parentheses, as a name may.
    const STAT: &str = "4242 (a) b (c)) S 1 4242 4242 0 -1 4194560 900 0 12 0 150 50 7 8 20 0 7 \
                        0 100 300000000 1835 18446744073709551615 1 1 0 0 0 0 0";

    #[test]
    fn memory_and_processor_time_are_read_from_the_files_of_the_process() {
        assert_eq!(parse_rss(STATUS), Some(7340 * 1024));
        // 150 ticks of user time and 50 of system time; the children's 7 and 8 do not count.
        assert_eq!(parse_cpu_time(STAT), Some(Duration::from_secs(2)));
    }

    #[test]
    fn what_is_not_understood_is_unknown_and_not_zero() {
        for status in [
            "",
            "Name:\tx\n",
            "VmRSS:\n",
            "VmRSS:\tmany kB\n",
            "VmRSS:\t12\n",
            "VmRSS:\t12 MB\n",
            "VmRSS:\t-3 kB\n",
            "VmRSS:\t18446744073709551615 kB\n",
        ] {
            assert_eq!(parse_rss(status), None, "{status:?}");
        }
        for stat in [
            "",
            "1 (x) S",
            "1 x S 1 1 1 0 -1 0 0 0 0 0 150 50",
            "1 (x) S 1 1 1 0 -1 0 0 0 0 0 150",
            "1 (x) S 1 1 1 0 -1 0 0 0 0 0 150 much",
        ] {
            assert_eq!(parse_cpu_time(stat), None, "{stat:?}");
        }
        // A system without `/proc`.
        assert_eq!(
            Process::read(Path::new("/nowhere/at/all")),
            Process::default()
        );
    }

    proptest! {
        #[test]
        fn no_text_makes_the_readers_panic(text in "\\PC*", numbers in "[0-9 ()kB:\n-]{0,200}") {
            for text in [&text, &numbers] {
                let _ = parse_rss(text);
                let _ = parse_rss(&format!("VmRSS:{text}"));
                let _ = parse_cpu_time(text);
                let _ = parse_cpu_time(&format!("1 (x) {text}"));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tells_a_process_its_memory_and_processor_time() {
        let process = Process::read(Path::new(super::PROCESS_DIRECTORY));
        assert!(process.rss.is_some_and(|rss| rss > 0), "{process:?}");
        assert!(process.cpu_time.is_some(), "{process:?}");
    }

    #[test]
    fn processor_use_is_the_share_of_one_core_since_the_last_one() {
        let mut meter = CpuMeter::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let used = |millis| Some(Duration::from_millis(millis));
        // The first moment has nothing to compare with.
        assert_eq!(meter.percent(start, used(500)), None);
        assert_eq!(meter.percent(at(60), used(800)), Some(0.5));
        // Two cores for ten seconds.
        assert_eq!(meter.percent(at(70), used(20_800)), Some(200.0));
        // Idle is a known zero.
        assert_eq!(meter.percent(at(80), used(20_800)), Some(0.0));
        // Too soon after the last one: left out, and the next one covers the time.
        let soon = at(80) + Duration::from_millis(900);
        assert_eq!(meter.percent(soon, used(21_300)), None);
        assert_eq!(meter.percent(at(90), used(21_800)), Some(10.0));
        // Not readable in between: left out, and the next one covers the time.
        assert_eq!(meter.percent(at(100), None), None);
        assert_eq!(meter.percent(at(110), used(22_800)), Some(5.0));
    }

    #[test]
    fn unknown_values_are_left_out_of_the_object() {
        assert_eq!(document(None, None, None, 17), r#"{"ts":17}"#);
        let some = document(Some(1024), Some(0.4), None, 17);
        let some: serde_json::Value = serde_json::from_str(&some).unwrap();
        assert_eq!(
            some,
            serde_json::json!({ "rss": 1024, "cpu": 0.4, "ts": 17 })
        );
    }

    #[tokio::test(start_paused = true)]
    async fn what_was_due_during_a_pause_is_not_made_up_for() {
        assert!(Statistics::start(0).is_none());
        let mut statistics = Statistics::start(60).unwrap();
        statistics.take(None);
        assert_eq!(statistics.next(), Instant::now() + Duration::from_secs(60));
        tokio::time::advance(Duration::from_secs(600)).await;
        statistics.take(None);
        assert_eq!(statistics.next(), Instant::now() + Duration::from_secs(60));
    }
}
