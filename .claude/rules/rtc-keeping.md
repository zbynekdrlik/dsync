---
paths:
  - "src/rtc_sync.rs"
  - "src/rtc_sync/**"
  - "src/controller/rtc_keep.rs"
  - "src/controller/rtc_keep/**"
  - "src/clock/linux.rs"
---

# Keeping the board clock (RTC) in step (#237, v1.35.27)

- **The kernel writes the RTC only while `STA_UNSYNC` is clear** (`CONFIG_RTC_SYSTOHC`, the
  11-minute `sync_hw_clock`). `clock_settime` (every dsync step) sets it again through
  `ntp_clear`, and `maxerror` grows 500 µs/s until the kernel sets it past 16 s. So the mark is
  RENEWED every 60 s, never set once.
- **`ADJ_STATUS` replaces the whole status word**: read it, clear only `STA_UNSYNC`
  (`rtc_sync::mark_request`), never `ADJ_FREQUENCY` in the same call. The kernel masks the
  read-only bits itself.
- **[41] is not a date.** It measures `e` against `D`, and a failed boot NTP reading anchors `D` on
  the RTC's own wrong date. Vouch for the clock only on a confirmed date
  (`PtpController::date_confirmed`: the fleet line, the boot reading, or an NTP reading since).
- **Any running chronyd / ntpd / timesyncd owns the status**, not only chrony with `rtcsync`:
  chrony sets `STA_UNSYNC` itself while unsynchronized (the two would fight every minute) and
  `rtcfile` tracking breaks under the kernel's writes. Probed before every mark, not once at start.
- **Un-mark at stop** (`LinuxClock::drop`): a stopped dsync must not leave the kernel writing a
  free-running clock into the RTC for ~9 h.
- **Live check needs root**: `timedatectl` (`System clock synchronized: yes`) and
  `/api/status.rtc.offset_s` 0 (±1) about 11 min after the first mark. CI cannot call `adjtimex`
  with modes; the request is a pure function so its fields are tested.
