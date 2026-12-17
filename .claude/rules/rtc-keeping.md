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
  the RTC's own wrong date (on the master too: it builds its authority from that wall). Vouch only
  while the LAST NTP reading found the wall within 5 s (`rtc_sync::date_confirmed`,
  `last_ntp_offset_us` recorded in `record_ntp_success` BEFORE its correction): a state such as
  "on the fleet line" or "a reading exists" is not a measurement of the date. The reading must
  also be fresh (`ntp_measurement_is_stale`). A follower's reading is against the master, so it
  vouches for the FLEET date: a master on a wrong date is refused by the master's own reading.
- **Any running chronyd / ntpd / timesyncd / ptpd owns the status**, not only chrony with `rtcsync`:
  chrony sets `STA_UNSYNC` itself while unsynchronized (the two would fight every minute) and
  `rtcfile` tracking breaks under the kernel's writes. Probed every 60 s on the `rtc-keeper`
  thread (`spawn_keeper_watch`): a `/proc` scan takes ms and never runs on the sync loop, where a
  coordinated date step must land within one iteration.
- **Un-mark at stop** (`LinuxClock::drop`): a stopped dsync must not leave the kernel writing a
  free-running clock into the RTC for ~9 h; but not while another time service runs (its status).
- **Has an RTC = the device exists** (`/sys/class/rtc/rtc0`), not "its time reads": a new board or
  a replaced battery answers EINVAL, and that RTC needs writing most.
- **Live check needs root**: `timedatectl` (`System clock synchronized: yes`) and
  `/api/status.rtc.offset_s` 0 (±1) about 11 min after the first mark. CI cannot call `adjtimex`
  with modes; the request is a pure function so its fields are tested.
