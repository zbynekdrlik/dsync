//! dsync#237 — the controller wiring of the RTC keeping. The schedule and the decisions are
//! proven in `crate::rtc_sync`; the `adjtimex` call is `clock/linux.rs`'s `mark_synchronized`.

use super::*;

impl<C, N, S> PtpController<C, N, S>
where
    C: SystemClock,
    N: PtpNetwork,
    S: NtpSource,
{
    /// `main` on a Linux box whose RTC no other time service keeps: from now on the clock is
    /// marked synchronized while it is good, and the kernel writes the RTC every 11 minutes.
    pub fn enable_rtc_keeping(&mut self) {
        self.rtc.enable();
        info!(
            "[RTC] dsync keeps the board clock: the clock is marked synchronized every {}s while \
             [41] holds, the kernel writes the RTC every 11 min",
            crate::rtc_sync::REASSERT_EVERY.as_secs()
        );
    }

    /// Every loop iteration: mark the clock synchronized on the schedule while it is good — the
    /// [41] lock this node reports, with PTP live. A failure is a WARN (once per streak) and is
    /// tried again after [`crate::rtc_sync::RETRY_AFTER`]; it never touches the frequency word.
    pub(super) fn maybe_keep_rtc(&mut self, now: Instant) {
        let good = self.reported_lock() && !self.ptp_stale_at(now);
        if !self.rtc.due(now, good) {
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
