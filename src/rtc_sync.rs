//! dsync#237 — keep the board clock (RTC) in step with the disciplined system clock.
//!
//! dsync disciplines and steps the system clock, but on Linux the kernel writes the RTC (its
//! 11-minute sync, `CONFIG_RTC_SYSTOHC`) only while the clock is marked synchronized, i.e.
//! `STA_UNSYNC` is clear. dsync never cleared it (and every `clock_settime` sets it again), so the
//! RTC drifted for the whole uptime and every boot started 1-2 minutes off until dsync's first step.
//!
//! The decision is pure and lives here:
//! - [`RtcKeep`]: while the clock is good (the [41] phase lock on a confirmed date), mark it
//!   synchronized every [`REASSERT_EVERY`]. A dsync that stops un-marks it at once (`Drop` of the
//!   Linux clock); one that crashes or loses the lock leaves it to the kernel's own `maxerror`
//!   growth (500 µs/s up to 16 s), which un-marks it ~9 h later.
//! - [`foreign_keeper`]: a box where another time service runs is left alone, checked again
//!   before every mark.
//! - [`mark_request`] / [`unmark_request`]: the exact `adjtimex` fields.
//! - [`rtc_offset_s`]: RTC − system clock for `/api/status`.
//!
//! The OS glue (`adjtimex` in `clock/linux.rs`, `/proc` and `/sys/class/rtc` in [`linux`]) is
//! thin. Windows writes the RTC itself when the time is set: nothing to do there.

use std::time::{Duration, Instant};

/// How often the clock is marked synchronized while it is good. A dsync step sets `STA_UNSYNC`
/// again (the kernel's `ntp_clear`), so this also bounds how long after a step the kernel's RTC
/// sync is off.
pub const REASSERT_EVERY: Duration = Duration::from_secs(60);

/// After a failed mark, try again after this long (one WARN per failure streak).
pub const RETRY_AFTER: Duration = Duration::from_secs(10);

/// The `maxerror` dsync reports with the mark (µs). The kernel adds 500 µs/s and marks the clock
/// unsynchronized past 16 s, so a mark keeps the RTC sync on for ~9 h unless renewed.
pub const MARK_MAXERROR_US: i64 = 100_000;

/// The `esterror` dsync reports with the mark (µs): an honest bound on the wall's error while the
/// [41] phase lock holds (well under 1 ms against the fleet line).
pub const MARK_ESTERROR_US: i64 = 1_000;

/// The last NTP reading confirms the wall's date within this (µs). Far above what the fleet
/// date may legitimately be off UTC (a day's drift, ~1.5 s, corrected nightly; the daily
/// emergency cap is 5 s) and far below the RTC drift this guards against (a boot 1-2 min off).
pub const DATE_CONFIRM_BOUND_US: i64 = 5_000_000;

/// Whether the wall's date is confirmed: an NTP reading exists and found the wall within
/// [`DATE_CONFIRM_BOUND_US`]. A reading that found it further off (the boot reading on a wrong
/// RTC date) confirms nothing until a later reading finds it corrected.
pub fn date_confirmed(last_ntp_offset_us: Option<i64>) -> bool {
    last_ntp_offset_us.is_some_and(|o| o.unsigned_abs() <= DATE_CONFIRM_BOUND_US as u64)
}

/// The kernel's `adjtimex` mode and status bits (`include/uapi/linux/timex.h`), spelled out so
/// the request is built and tested on every platform; a Linux test pins them against `libc`.
pub const ADJ_FREQUENCY: u32 = 0x0002;
pub const ADJ_MAXERROR: u32 = 0x0004;
pub const ADJ_ESTERROR: u32 = 0x0008;
pub const ADJ_STATUS: u32 = 0x0010;
pub const STA_UNSYNC: i32 = 0x0040;

/// Process names (`/proc/<pid>/comm`) of time services that own the clock's sync status and the
/// RTC. Any running one wins: chrony sets `STA_UNSYNC` itself while it is unsynchronized and
/// tracks the RTC with `rtcfile` (the kernel's writes would break that), timesyncd and ntpd mark
/// the clock themselves, ptpd / linuxptp discipline it. ntpsec's daemon is `ntpd` too. The fleet's
/// installer disables chrony, ntpd and timesyncd.
const FOREIGN: [&str; 7] = [
    "chronyd",
    "ntpd",
    "systemd-timesyn",
    "ptpd",
    "ptpd2",
    "ptp4l",
    "phc2sys",
];

/// Who keeps the RTC on this box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keeper {
    /// dsync marks the clock synchronized; the kernel writes the RTC.
    Dsync,
    /// Another time service runs; dsync leaves the kernel status alone.
    Foreign(String),
}

impl Keeper {
    /// The name `/api/status` publishes.
    pub fn name(&self) -> &str {
        match self {
            Keeper::Dsync => "dsync",
            Keeper::Foreign(name) => name,
        }
    }
}

/// The time service that keeps the clock instead of dsync, if one runs. `comms` are the running
/// processes' names.
pub fn foreign_keeper<S: AsRef<str>>(comms: &[S]) -> Option<String> {
    comms
        .iter()
        .map(|c| c.as_ref().trim())
        .find(|c| FOREIGN.contains(c))
        .map(str::to_string)
}

/// The `adjtimex` fields of a mark: `modes`, `status`, `maxerror`, `esterror`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimexRequest {
    pub modes: u32,
    pub status: i32,
    pub maxerror: i64,
    pub esterror: i64,
}

/// Mark the clock synchronized: the current status with only `STA_UNSYNC` cleared (`ADJ_STATUS`
/// replaces the whole word: a bit like `STA_PLL` set by someone else must survive; the kernel
/// masks the read-only bits itself), a fresh `maxerror` / `esterror`, and never the frequency.
/// The read of `current` and this write are two calls: another writer between them would lose
/// its status change; dsync is the only writer on its boxes (a foreign service is never marked).
pub fn mark_request(current: i32) -> TimexRequest {
    TimexRequest {
        modes: ADJ_STATUS | ADJ_MAXERROR | ADJ_ESTERROR,
        status: current & !STA_UNSYNC,
        maxerror: MARK_MAXERROR_US,
        esterror: MARK_ESTERROR_US,
    }
}

/// Un-mark the clock when dsync stops: `STA_UNSYNC` set, every other bit kept, nothing else.
pub fn unmark_request(current: i32) -> TimexRequest {
    TimexRequest {
        modes: ADJ_STATUS,
        status: current | STA_UNSYNC,
        maxerror: 0,
        esterror: 0,
    }
}

/// RTC − system clock, in whole seconds (the RTC counts whole seconds; the system clock is
/// floored to its second, so 0 means "the same second", ±1 at a second's edge). Positive: the RTC
/// is ahead. An RTC kept in LOCAL time reads its zone's offset here (hours): the kernel's sync
/// writes UTC, so such a box should be switched to a UTC RTC (`timedatectl set-local-rtc 0`).
pub fn rtc_offset_s(rtc_epoch_s: i64, wall_ns: i64) -> i64 {
    rtc_epoch_s - wall_ns.div_euclid(1_000_000_000)
}

/// What the schedule says at a due moment, after the keeper probe ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeeperChange {
    /// No change since the last probe.
    Same,
    /// Another time service started (or was found at the first probe): dsync leaves the clock.
    LeftTo(String),
    /// The other service is gone: dsync keeps the clock again.
    Back,
}

/// The re-assert schedule. Disabled until [`RtcKeep::enable`]: a controller under test, a
/// Windows box and a box with no RTC never mark anything.
#[derive(Debug, Default)]
pub struct RtcKeep {
    enabled: bool,
    last_mark: Option<Instant>,
    /// When a failing streak started its wait (`None`: the last mark worked).
    failed_at: Option<Instant>,
    /// Whether the clock was marked at least once since it last became good (for the log).
    marking: bool,
    /// The other time service found at the last probe.
    foreign: Option<String>,
}

impl RtcKeep {
    /// Turn the keeping on (the box has an RTC to keep).
    pub fn enable(&mut self) {
        self.enabled = true;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Whether to probe for another keeper and mark the clock now. `clock_good`: the [41] lock
    /// holds on a confirmed date with PTP live. The clock turning bad forgets the schedule, so
    /// the next good moment marks at once.
    pub fn due(&mut self, now: Instant, clock_good: bool) -> bool {
        if !self.enabled {
            return false;
        }
        if !clock_good {
            self.last_mark = None;
            self.marking = false;
            return false;
        }
        if let Some(at) = self.failed_at {
            return now.saturating_duration_since(at) >= RETRY_AFTER;
        }
        match self.last_mark {
            None => true,
            Some(at) => now.saturating_duration_since(at) >= REASSERT_EVERY,
        }
    }

    /// Record the keeper probe at a due moment. With another keeper running the moment counts as
    /// handled (probed again after [`REASSERT_EVERY`]) and nothing is marked.
    pub fn probed(&mut self, now: Instant, foreign: Option<String>) -> KeeperChange {
        let change = match (&self.foreign, &foreign) {
            (None, Some(name)) => KeeperChange::LeftTo(name.clone()),
            (Some(old), Some(name)) if old != name => KeeperChange::LeftTo(name.clone()),
            (Some(_), None) => KeeperChange::Back,
            _ => KeeperChange::Same,
        };
        self.foreign = foreign;
        if self.foreign.is_some() {
            self.last_mark = Some(now);
            self.failed_at = None;
            self.marking = false;
        }
        change
    }

    /// Whether another keeper ran at the last probe (mark nothing).
    pub fn left_to_another(&self) -> bool {
        self.foreign.is_some()
    }

    /// A mark succeeded. Returns `true` for the first mark since the clock became good (log it).
    pub fn marked(&mut self, now: Instant) -> bool {
        self.last_mark = Some(now);
        self.failed_at = None;
        let first = !self.marking;
        self.marking = true;
        first
    }

    /// A mark failed. Returns `true` for the first failure of a streak (WARN once).
    pub fn failed(&mut self, now: Instant) -> bool {
        let first = self.failed_at.is_none();
        self.failed_at = Some(now);
        first
    }
}

/// Who keeps this box's RTC, read now: `None` on a box with no RTC (and off Linux, where the OS
/// writes the RTC itself), another time service if one runs, else dsync.
pub fn detect_keeper() -> Option<Keeper> {
    #[cfg(target_os = "linux")]
    {
        if !linux::has_rtc() {
            return None;
        }
        Some(match foreign_keeper(&linux::process_names()) {
            Some(name) => Keeper::Foreign(name),
            None => Keeper::Dsync,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The other time service running now, if any (the controller's probe before a mark).
pub fn probe_foreign() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        foreign_keeper(&linux::process_names())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The other time service, looked for every [`REASSERT_EVERY`] on a `rtc-keeper` thread of its
/// own (a `/proc` scan of ~1000 processes takes ms: never on the sync loop, where a coordinated
/// date step lands within one iteration). The loop reads the last answer.
pub fn spawn_keeper_watch() -> std::sync::Arc<std::sync::Mutex<Option<String>>> {
    let shared = std::sync::Arc::new(std::sync::Mutex::new(probe_foreign()));
    let writer = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("rtc-keeper".into())
        .spawn(move || loop {
            std::thread::sleep(REASSERT_EVERY);
            let found = probe_foreign();
            match writer.lock() {
                Ok(mut slot) => *slot = found,
                Err(_) => return,
            }
        });
    if let Err(e) = spawned {
        log::warn!("[RTC] the rtc-keeper thread did not start ({e}): the other-service check stays at its start value");
    }
    shared
}

/// `/api/status.rtc`, read at the request: who keeps the RTC and its offset now (`None`: no RTC
/// to keep, the field is absent).
pub fn status_view() -> Option<serde_json::Value> {
    let keeper = detect_keeper()?;
    #[cfg(target_os = "linux")]
    let offset = linux::rtc_offset_now();
    #[cfg(not(target_os = "linux"))]
    let offset: Option<i64> = None;
    Some(serde_json::json!({ "keeper": keeper.name(), "offset_s": offset }))
}

/// The OS reads the decision needs (Linux only).
#[cfg(target_os = "linux")]
pub mod linux {
    use std::path::Path;

    /// The running processes' names, from `/proc/<pid>/comm`.
    pub fn process_names() -> Vec<String> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
            .map(|s| s.trim().to_string())
            .collect()
    }

    const RTC_DIR: &str = "/sys/class/rtc/rtc0";
    const RTC_EPOCH: &str = "/sys/class/rtc/rtc0/since_epoch";

    /// The box has an RTC. Its time may be unreadable (a new board, a replaced battery: EINVAL):
    /// exactly the RTC that needs writing, so this asks for the device, not its time.
    pub fn has_rtc() -> bool {
        Path::new(RTC_DIR).is_dir()
    }

    /// The RTC's time in seconds since the epoch, `None` when the box has no RTC or it is
    /// unreadable.
    pub fn rtc_epoch_s() -> Option<i64> {
        read_epoch(Path::new(RTC_EPOCH))
    }

    /// RTC − system clock now. The wall is read AFTER the RTC: a read can wait for the RTC's
    /// update cycle (ms) and returns the time at its end.
    pub fn rtc_offset_now() -> Option<i64> {
        let rtc = rtc_epoch_s()?;
        let wall = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos() as i64;
        Some(super::rtc_offset_s(rtc, wall))
    }

    fn read_epoch(path: &Path) -> Option<i64> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_rtc_epoch_is_read_and_a_missing_one_is_none_237() {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("since_epoch");
            std::fs::write(&p, "1797494818\n").unwrap();
            assert_eq!(read_epoch(&p), Some(1_797_494_818));
            std::fs::write(&p, "garbage").unwrap();
            assert_eq!(read_epoch(&p), None);
            assert_eq!(read_epoch(&dir.path().join("absent")), None);
        }

        #[test]
        fn this_process_is_in_the_process_list_237() {
            let names = process_names();
            let me = std::fs::read_to_string("/proc/self/comm").unwrap();
            assert!(names.iter().any(|n| n == me.trim()));
        }
    }
}

#[cfg(test)]
mod tests;
