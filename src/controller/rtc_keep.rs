//! dsync#237 — the controller wiring of the RTC keeping. The schedule and the decisions are
//! proven in `crate::rtc_sync`; the `adjtimex` call is `clock/linux.rs`'s `mark_synchronized`.

use super::*;
use crate::rtc_sync::KeeperChange;

/// What looks for another time service before each mark (`crate::rtc_sync::probe_foreign` in
/// `main`; a fixed answer in the tests).
pub type RtcProbe = Box<dyn FnMut() -> Option<String>>;

impl<C, N, S> PtpController<C, N, S>
where
    C: SystemClock,
    N: PtpNetwork,
    S: NtpSource,
{
    /// `main` on a Linux box with an RTC: from now on, while no other time service runs (`probe`,
    /// asked before every mark), the clock is marked synchronized while it is good, and the
    /// kernel writes the RTC every 11 minutes.
    pub fn enable_rtc_keeping(&mut self, probe: RtcProbe) {
        self.rtc.enable();
        self.rtc_probe = Some(probe);
        info!(
            "[RTC] dsync keeps the board clock: the clock is marked synchronized every {}s while \
             [41] holds on a confirmed date, the kernel writes the RTC every 11 min",
            crate::rtc_sync::REASSERT_EVERY.as_secs()
        );
    }

    /// The clock is good enough to vouch for: the [41] lock this node reports, PTP live, and the
    /// DATE confirmed by the last NTP reading ([41] measures the phase against `D`, which a
    /// failed boot reading leaves on the RTC's own date; on a follower the reading is against
    /// the master, i.e. the fleet date the RTC should carry).
    ///
    /// The reading must be fresh too (the node's own NTP staleness window): a box whose upstream
    /// died stops vouching. A follower vouches for the FLEET date (its reading is against the
    /// master): a master on a wrong date is the master's own check, which refuses it.
    fn rtc_clock_good(&self, now: Instant) -> bool {
        self.reported_lock()
            && !self.ptp_stale_at(now)
            && crate::rtc_sync::date_confirmed(self.last_ntp_offset_us)
            && !self.ntp_measurement_is_stale()
    }

    /// Every loop iteration: on the schedule, ask whether another time service runs, and if
    /// none, mark the clock synchronized. A failure is a WARN (once per streak) and is tried
    /// again after [`crate::rtc_sync::RETRY_AFTER`]; it never touches the frequency word.
    pub(super) fn maybe_keep_rtc(&mut self, now: Instant) {
        let good = self.rtc_clock_good(now);
        if !self.rtc.due(now, good) {
            return;
        }
        let foreign = self.rtc_probe.as_mut().and_then(|probe| probe());
        match self.rtc.probed(now, foreign) {
            KeeperChange::LeftTo(name) => {
                info!("[RTC] {name} runs: the board clock is left to it, dsync does not mark the clock");
            }
            KeeperChange::Back => info!(
                "[RTC] no other time service runs any more: dsync keeps the board clock again"
            ),
            KeeperChange::Same => {}
        }
        if self.rtc.left_to_another() {
            return;
        }
        match self.clock.mark_synchronized() {
            Ok(()) => {
                if self.rtc.marked(now) {
                    info!("[RTC] clock marked synchronized: the kernel's 11-minute sync writes the RTC");
                } else {
                    debug!("[RTC] clock marked synchronized again");
                }
            }
            Err(e) => {
                let retry = crate::rtc_sync::RETRY_AFTER.as_secs();
                if self.rtc.failed(now) {
                    warn!("[RTC] marking the clock synchronized failed: {e:#} (tried again every {retry}s; the RTC is not written meanwhile)");
                } else {
                    debug!("[RTC] marking the clock synchronized failed again: {e:#}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
