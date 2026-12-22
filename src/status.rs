use crate::clock_alarm::ClockAlarmStatus;
use crate::config::file::ConfigState;
use crate::ptp_rejoin::RejoinStatus;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// Sync status shared via IPC between service and tray app
///
/// This struct contains all the information needed for the tray app to:
/// - Display sync state (locked, acquiring, offline)
/// - Animate the icon based on drift rate
/// - Show detailed status in tooltips and menus
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SyncStatus {
    // ========================================================================
    // Core PTP Status (existing fields)
    // ========================================================================
    /// The raw offset between this box's clock and the grandmaster's PTPv1 time (ns).
    /// NOT an error: under PTPv1 the grandmaster's time is its device UPTIME, so the absolute
    /// value is arbitrary. It reads the same on every box behind one grandmaster port, e.g.
    /// −151.7 ms on the SNV rig while locked (dsync#182). The lock quality is
    /// `ptp_phase_error_us` (~0 when locked, the [41] gate at 50 µs).
    pub offset_ns: i64,

    /// Current frequency adjustment being applied (PPM)
    pub drift_ppm: f64,

    /// Grandmaster clock UUID (from PTP Sync messages). dsync#129: the real
    /// `grandmasterClockUuid` since 1.17; earlier versions report `[0,0,0,0,1,0]` on every node
    /// (a misread of the Sync body).
    pub gm_uuid: Option<[u8; 6]>,

    /// IP address of the device sending PTP Sync messages
    /// This is the actual network address of the PTP grandmaster/boundary clock
    pub gm_source_ip: Option<Ipv4Addr>,

    /// True once sync is established (receiving valid packets)
    pub settled: bool,

    /// Unix timestamp of last status update
    pub updated_ts: u64,

    // ========================================================================
    // Extended Status (new fields for tray app)
    // ========================================================================
    /// The published lock (DSYX byte [41], dsync#146): under the default `ptp_phase_lock`
    /// discipline the phase lock's gate (`lock_gate`: |e| ≤ 50 µs for 3 windows in, > 150 µs for
    /// 4 out); under `"legacy"` the rate servo's lock (rate stable < 5 µs/s). False while PTP is
    /// stale (dsync#112). Used for icon badge color (green = locked)
    pub is_locked: bool,

    /// Smoothed rate of offset change (us/s)
    /// Used for icon animation speed - higher rate = faster pulse
    pub smoothed_rate_ppm: f64,

    /// Last NTP offset measurement (microseconds)
    /// Used for NTP status display in tray menu
    pub ntp_offset_us: i64,

    /// Current operating mode: "ACQ" (acquiring), "PROD" (production), "LOCK" (locked), "NANO",
    /// "NTP-only" (dsync#112: no allowed PTP packet for 10 s, whatever the servo last reached;
    /// `is_locked` is then false), "FALLBACK" (dsync#129: this node is the fallback time source,
    /// or follows one with its phase lock within the bound — a fallback lock never reads LOCK or
    /// NANO). Used for status display and icon state
    pub mode: String,

    /// True when this node's UTC alignment is NOT being maintained.
    ///
    /// dsync#68 widened this: it used to mean only "a query returned an
    /// error", which meant a node that had simply STOPPED querying (the NTP
    /// master, by design) reported `false` for 18 hours while drifting a second
    /// off UTC. It now covers BOTH causes:
    ///
    /// - repeated query failures (upstream unreachable — the original meaning), and
    /// - no successful measurement within `system.ntp_stale_secs`, whether or
    ///   not anything was even attempted.
    ///
    /// Read `ntp_age_s` alongside it to tell the two apart, and never read
    /// `ntp_offset_us` without checking one of them first.
    pub ntp_failed: bool,

    /// Accumulated phase error since last NTP step (microseconds)
    /// Tracks estimated UTC drift between NTP corrections
    /// Reset to 0 after each NTP step
    pub accumulated_phase_us: f64,

    /// dsync#53: spread (max - min, microseconds) across the accepted
    /// (lowest-RTT) burst samples that produced `ntp_offset_us`. Large even
    /// when `ntp_offset_us` looks reasonable ⇒ this node's NTP measurement is
    /// NOT trustworthy despite the filtered value — never read `ntp_offset_us`
    /// alone as "this node is fine".
    #[serde(default)]
    pub ntp_spread_us: u64,

    /// dsync#53: how many burst samples fed the published `ntp_offset_us`
    /// (<= the configured accept count; lower after a partial burst failure —
    /// also a reason to trust the value less).
    #[serde(default)]
    pub ntp_sample_count: usize,

    /// dsync#53 continuation: whether the kernel-timestamped Npcap NTP
    /// transport was used for EVERY sample of the last burst (Windows only —
    /// always `false` on platforms with no such transport). `false` here
    /// means every sample fell back to userspace `rsntp`, which is exactly
    /// the silent-degradation failure mode confirmed live on the stream box
    /// (the transport failed at construction — dual-homed host, NTP server
    /// unreachable from the PTP capture NIC — and nothing after the startup
    /// log line ever showed it again). Monitoring/gates should treat a
    /// persistent `false` on a Windows node as worth investigating.
    #[serde(default)]
    pub pcap_ntp_active: bool,

    /// dsync#68: unix epoch second of the last SUCCESSFUL NTP measurement
    /// (`0` = never measured). This is the field `updated_ts` is NOT: that one
    /// is written by the PTP loop on every status refresh, so it kept advancing
    /// beside an `ntp_offset_us` frozen 18 hours earlier, and a consumer had no
    /// way to tell. Read this (or `ntp_age_s`) before trusting `ntp_offset_us`.
    #[serde(default)]
    pub ntp_updated_ts: u64,

    /// dsync#68: seconds since that measurement, computed at status-write
    /// time; `null` when nothing has EVER been measured — deliberately not `0`,
    /// which would read as "measured just now". This is the number a monitoring
    /// gate should grade before grading `ntp_offset_us` at all: live on strih
    /// the offset field read a perfect `0` because no measurement had ever been
    /// published, not because the node was on time.
    #[serde(default)]
    pub ntp_age_s: Option<u64>,

    /// dsync#83: the threshold (microseconds) this node would CURRENTLY apply to a step
    /// decision if server mode is configured -- `None` on a client node (server mode only).
    /// `Some(..)` as soon as `configure_ntp_server_mode()` has run, reflecting whichever
    /// threshold applies given the node's CURRENT `is_locked`/`ptp_offline` state -- it does
    /// NOT require a successful NTP check to have happened yet (review finding, #83: an
    /// earlier draft of this doc claimed `None` "before the first server-mode check", which
    /// was never actually true -- `update_shared_status()` computes this purely from
    /// `server_step_threshold_us(is_locked, ptp_offline)`, independent of `ntp_offset_us`'s
    /// own freshness). A residual in `ntp_offset_us` up to roughly this value is EXPECTED,
    /// healthy behavior, not drift or instability: while genuinely PTP-locked, this node
    /// deliberately uses a large deadband (the grandmaster's own real, unfixable rate
    /// error vs UTC is operationally irrelevant to the fleet's internal consistency, so UTC
    /// phase is corrected only every few minutes instead of every ~20-40s) rather than the
    /// tight tracking used while not yet locked. Any consumer grading `ntp_offset_us` for
    /// stability (e.g. camera-box's own E2E dsync gate) should read this field FIRST and
    /// grade against it, not against a fixed assumed bound.
    #[serde(default)]
    pub ntp_deadband_us: Option<i64>,

    /// dsync#91: how many NTP clock STEPS this node applied in the trailing
    /// hour — the honest "steps/h" health metric #67 asked for. `None` on a
    /// client node (or a node that has never served in server mode). A healthy,
    /// genuinely-PTP-locked master tops out near ~84/h (the 2500us deadband at
    /// the worst-ever 66ppm GM rate error, #83); a sustained value above
    /// `NTP_STEP_STORM_THRESHOLD_PER_HOUR` means this master's PTP FREQUENCY
    /// reference is degraded (a GM outage drops it to the tight 200us threshold,
    /// which then step-storms at every check) and the whole NTP fleet is chasing
    /// the storm. A dev1 watchdog can grade this directly.
    #[serde(default)]
    pub ntp_steps_last_hour: Option<u32>,

    /// dsync#91: true while this server-mode node's `ntp_steps_last_hour`
    /// exceeds `NTP_STEP_STORM_THRESHOLD_PER_HOUR` — the step-storm alarm surface
    /// (the loud, grep-able `[NTP][STEP-STORM]` log line is the log-side
    /// equivalent). Always false on a client node. The storm itself can only be
    /// cleared by restoring the PTP grandmaster / frequency reference — this flag
    /// exists so the 19h-silent degradation that motivated #91 pages instead.
    #[serde(default)]
    pub ntp_step_storm: bool,

    /// dsync#101: this node's OWN currently-active NTP step threshold (microseconds) — the
    /// size of UTC offset it tolerates before it steps its own clock. On a SERVER-mode node this
    /// equals `server_step_threshold_us(is_locked, ptp_offline)` (the same value `ntp_deadband_us`
    /// already reports); on a CLIENT node it is `calculate_ntp_adaptive_threshold()` — the MAD-based
    /// adaptive threshold, the SAME quantity the journal logs as `[NTP] offset:+Nus (threshold:Mus,
    /// adaptive)`. `ntp_deadband_us` (#83) deliberately reports this ONLY in server mode (`None` on
    /// a client); this field fills that gap so a CLIENT's threshold is machine-readable too. Why it
    /// matters: camera-box's dsync E2E gate makes a client's median AND stability (spread)
    /// bounds step-aware from this threshold — a Linux cam reads it from journald, but a Windows
    /// client is HTTP-only, so without this field the gate fell back to a fixed 700us term and a
    /// healthy step-straddle spread false-UNSTABLE'd the run (camera-box #1129). `None` only on a
    /// pre-#101 payload (deserialized via `#[serde(default)]`); a live node always reports `Some(..)`.
    #[serde(default)]
    pub ntp_step_threshold_us: Option<i64>,

    // ========================================================================
    // Phase-slew telemetry (dsync#97) — all additive, all default to the
    // pre-#97 "feature off" reading so an old JSON blob still deserializes and
    // camera-box's dsync gate is unaffected until a box opts in.
    // ========================================================================
    /// dsync#97: true when the bounded PI phase-slew servo is enabled on this node (the
    /// `system.phase_slew.enabled` flag). `false` (default) = the classic step-only UTC path.
    #[serde(default)]
    pub phase_slew_enabled: bool,

    /// dsync#97: the total commanded phase slew currently composed into the frequency word
    /// (ppm), `P + I` capped to ±200. `0.0` when the servo is disabled or idle.
    #[serde(default)]
    pub f_phase_ppm: f64,

    /// dsync#97: the proportional part of `f_phase` (ppm) — the fast responder to the current
    /// phase error `e` (which is published as `ntp_offset_us`).
    #[serde(default)]
    pub f_phase_p_ppm: f64,

    /// dsync#97: the integral part of `f_phase` (ppm) — on a master it converges toward the
    /// node's constant PTP-vs-UTC rate error (≈23 ppm), so the phase error trims to ~0.
    #[serde(default)]
    pub f_phase_i_ppm: f64,

    /// dsync#97: the PTP frequency-servo correction (ppm) AFTER feed-forward decoupling — the
    /// same value as `drift_ppm`, surfaced explicitly beside `f_phase_*` so the two composed
    /// frequency terms (`f_total = f_ptp + f_phase`) are both readable. `0.0` on a fresh node.
    #[serde(default)]
    pub f_ptp_ppm: f64,

    /// dsync#97: true while the phase slew is capped at ±200 ppm — a sustained `true` with a
    /// large `ntp_offset_us` is the "slew saturated" condition the `[PHASE-SLEW][SATURATED]` alarm
    /// keys on (the servo cannot keep up; the step path should probably have taken the correction).
    /// dsync#103: this reflects the servo DEMAND (`P + I` at the cap), NOT the rate-limited slew
    /// actually applied — during the output ramp `f_phase_ppm` can still be small while this is
    /// `true`. That is deliberate (the alarm must arm on the demand, not wait out the ramp); read it
    /// as "the servo is asking for max slew", not "±200 ppm is on the clock right now".
    #[serde(default)]
    pub phase_slew_saturated: bool,

    // ========================================================================
    // Clock alarm (dsync#114) — all additive, all default to the pre-#114
    // "no alarm / 60 s cadence" reading so an old JSON blob still deserializes
    // and camera-box's dsync gate is unaffected.
    // ========================================================================
    /// dsync#114: the loud "NO PTP CLOCK" alarm snapshot — `{active, since,
    /// reason}`. `active` is true while this node is NOT PTP-locked to an allowed
    /// grandmaster; `since` is the unix epoch second the current episode began
    /// (`null` when inactive); `reason` is a human string (empty when inactive).
    /// External gates/watchdogs read this to detect a silent fall to NTP-only.
    #[serde(default)]
    pub clock_alarm: ClockAlarmStatus,

    /// dsync#114: the EFFECTIVE (floored) cadence in seconds at which the
    /// alarm re-notifies while active — so every surface (the daemon WARN log,
    /// the Linux notify-send, the Windows tray balloon) shares one configured
    /// cadence. Default 60.
    #[serde(default = "default_clock_alarm_interval_s")]
    pub clock_alarm_interval_s: u64,

    // ========================================================================
    // Hostname allowlist (dsync#113) — additive; both default to empty so an
    // old JSON blob still deserializes.
    // ========================================================================
    /// dsync#113: the CURRENTLY-resolved IPv4 set of every `gm_allowlist`
    /// hostname entry, so an external gate can compare `gm_source_ip` against the
    /// live resolution (empty on a literal-only or not-yet-resolved allowlist).
    #[serde(default)]
    pub gm_allowlist_resolved: Vec<Ipv4Addr>,

    /// dsync#113: `gm_allowlist` hostname entries that currently FAIL to
    /// resolve (empty when all resolve or there are no hostnames). A non-empty
    /// list is the loud, machine-readable "grandmaster name unresolvable" signal.
    #[serde(default)]
    pub gm_allowlist_unresolved: Vec<String>,
    /// dsync#217: no `gm_allowlist` entry works (every hostname failed to resolve and no
    /// literal entry is set), so the list fails open and ANY grandmaster is accepted, with a
    /// loud warning, until an entry resolves. `false` for a working or an empty list.
    #[serde(default)]
    pub gm_allowlist_fail_open: bool,

    // ========================================================================
    // Fleet date offset (dsync#88) — additive; all default to the "no date
    // authority known" reading so an old JSON blob still deserializes.
    // ========================================================================
    /// dsync#88: this node's role for the fleet date offset `D` (wall = PTP time + D):
    /// `"master"` = the NTP master, the single authority that announces `D`; `"follower"` =
    /// aligned with the master's announced `D` (steps only at the announced instants);
    /// `"local"` = PTP phase-locked but no authority heard yet (an older master, a grandmaster
    /// mismatch, the master unreachable) — the date then follows this node's own NTP step path;
    /// `"holding"` (dsync#126) = a follower whose master went silent: it keeps the adopted `D`
    /// and seq, takes no NTP step, and re-joins the master with no step when it is heard again —
    /// for up to `system.date_offset.authority_hold_s` (900 s), then `"local"`;
    /// `""` = the legacy discipline, or not PTP-phase-locked yet.
    #[serde(default)]
    pub date_authority: String,

    /// dsync#88: `D` in effect on this node (ns), `null` until anchored.
    #[serde(default)]
    pub date_offset_ns: Option<i64>,

    /// dsync#88: the announce this node publishes (the master) or last aligned with (a
    /// follower): its `seq` and its effective PTP instant. `null` until known.
    #[serde(default)]
    pub date_offset_seq: Option<u32>,
    /// dsync#88: the grandmaster whose PTP time base `date_offset_ns` belongs to (the anchor's
    /// grandmaster — during a grandmaster change it can differ from `gm_uuid` for one window, and
    /// is `null` then). `null` until anchored.
    #[serde(default)]
    pub date_offset_gm_uuid: Option<[u8; 6]>,
    #[serde(default)]
    pub date_offset_effective_ptp_ns: Option<i64>,

    /// dsync#88: a coordinated date step scheduled on this node: its size (ns) and the time
    /// left until it applies (ms, negative = overdue). `null` when none is scheduled. On the
    /// MASTER this is "the announced fleet D minus my own D": the pending step, or — while the
    /// master's own wall is off the fleet line (its own PTP outage, a failed step) — the way back
    /// to it, with a negative (overdue) due time until it re-aligns. `date_offset_ns +
    /// date_step_pending_ns` is therefore always the D the 31900 extension publishes.
    #[serde(default)]
    pub date_step_pending_ns: Option<i64>,
    #[serde(default)]
    pub date_step_due_in_ms: Option<i64>,

    /// dsync#88: the FLEET line's UTC error (ms) as the master feeds its authority — its own
    /// reading plus how far its own wall is off the fleet line (equal to its reading while on the
    /// line) — and the bound (ms) past which it announces a step. `null` on a non-master.
    #[serde(default)]
    pub date_offset_error_ms: Option<f64>,
    #[serde(default)]
    pub date_step_bound_ms: Option<f64>,

    /// dsync#88: the last date step this node applied — size (ns), wall epoch second, and
    /// kind (`"coordinated"`, `"join"`, `"late"`, `"local"`). `null`/empty until one happened.
    #[serde(default)]
    pub last_date_step_ns: Option<i64>,
    #[serde(default)]
    pub last_date_step_ts: Option<u64>,
    #[serde(default)]
    pub last_date_step_kind: String,

    /// dsync#88: announces this node heard only after their instant and applied late. In a
    /// healthy fleet this stays 0 — every step lands at the announced instant on every box.
    #[serde(default)]
    pub date_steps_late: u32,
    /// dsync#119: this node is SLEWING the fleet date now (a backward correction: `D` moves at
    /// `date_slew_ppm`, the wall never steps back).
    #[serde(default)]
    pub date_slew_active: bool,
    /// dsync#119: what this node's slew still has to move `D` (ms); `null` without a slew
    /// scheduled or running.
    #[serde(default)]
    pub date_slew_remaining_ms: Option<f64>,
    /// dsync#119: the rate (ppm) of the fleet's current slew announce; `null` when the
    /// published date change is not a slew.
    #[serde(default)]
    pub date_slew_ppm: Option<u32>,
    /// dsync#119: the published slew's start and end `D` (its start instant is
    /// `date_offset_effective_ptp_ns`) — what the 31900 extension carries.
    #[serde(default)]
    pub date_slew_from_ns: Option<i64>,
    #[serde(default)]
    pub date_slew_to_ns: Option<i64>,
    /// dsync#119 follow-up: the published date change (`date_offset_seq`) is a
    /// MICRO-correction — what the 31900 extension's MICRO flag carries.
    #[serde(default)]
    pub date_offset_micro: bool,
    /// dsync#119 follow-up: a date micro-correction is in flight on this node now (its step is
    /// scheduled, or its slew scheduled or running).
    #[serde(default)]
    pub date_micro_active: bool,
    /// dsync#119 follow-up: the last micro-correction this node APPLIED (µs, signed: a forward
    /// step or a backward slew); `null` before the first.
    #[serde(default)]
    pub date_micro_last_us: Option<i64>,
    /// dsync#119 follow-up (the NTP master only): the fleet date correction actually made per
    /// minute over the last 10 minutes (ms/min, signed) — in steady state the grandmaster-vs-UTC
    /// drift. The capacity is `micro_step_us / micro_interval_s` (1.5 ms/min by default).
    #[serde(default)]
    pub date_correction_rate_ms_per_min: Option<f64>,
    /// dsync#119 follow-up (the NTP master only): the micro-corrections cannot hold the fleet
    /// date (the drift outruns their capacity, or the error is beyond 10 ms) — journal line
    /// `date correction falling behind`. Never a large step: that exists only beyond 2 × the step
    /// bound.
    #[serde(default)]
    pub date_correction_falling_behind: bool,
    /// dsync#119 follow-up (the NTP master only): the micro-corrections are paused — no UTC
    /// reading for over a minute (journal line `micro-corrections paused`); the fleet date runs
    /// free at the grandmaster's rate until UTC is back.
    #[serde(default)]
    pub date_micro_paused: bool,
    /// dsync#119 (1.11.1): how far the PTP phase-lock error moved across the last clock step
    /// this node could MEASURE (µs: the first phase-lock window after the step minus the last one
    /// before it; not measured when `D` moved again in between or across a PTP outage, so it may
    /// belong to an earlier step than `last_date_step_ts`). An exact step reads a few µs (the
    /// samples' noise); a step that landed short reads minus its shortfall — which the phase lock
    /// would have paid back through the rate. `null` before the first step measured.
    #[serde(default)]
    pub date_step_phase_jump_us: Option<f64>,
    /// dsync#119 (1.12, the NTP master only): how it corrects the fleet date — `"daily"` (one
    /// coordinated step per night, the default) or `"micro"` (the 1.11 micro-corrections). Empty
    /// on a follower (it applies whatever the master announces) and in a pre-1.12 blob.
    #[serde(default)]
    pub date_correction_mode: String,
    /// dsync#119 (1.12, daily mode on the master only): where the next nightly window opens,
    /// as an RFC 3339 UTC second on the fleet wall (`"2026-09-27T02:00:00Z"`) — the window open
    /// NOW while it has not stepped yet. `null` otherwise.
    #[serde(default)]
    pub date_daily_next_utc: Option<String>,
    /// dsync#119 (1.12, daily mode on the master only): the last nightly step announced — the
    /// fleet-wall epoch second it lands on, and its size (ms, signed: + = the fleet stepped
    /// forward). `null` before the first nightly step since the master started. An emergency step
    /// is not a nightly step: see `last_date_step_*`.
    #[serde(default)]
    pub date_daily_last_step_ts: Option<u64>,
    #[serde(default)]
    pub date_daily_last_step_ms: Option<f64>,
    /// dsync#126 (the NTP master): true when its authority was RESTORED from the state it
    /// saved before a restart (the same `D`, seq and change in flight) — the fleet date did not
    /// change with the restart. `false` on a follower, on a master that started a new session
    /// (no valid saved state: the boot step ran), and in a pre-1.15 blob.
    #[serde(default)]
    pub date_offset_restored: bool,
    /// dsync#134 (the NTP master): its wall is not placed yet — the boot reading is pending, a
    /// saved fleet date offset waits for the first PTP windows, or a boot step is due. Its NTP
    /// server then answers with LI = 3 (unsynchronized), so no client steps to the raw wall it
    /// will leave in seconds. `false` on every other node and in a pre-1.19 blob.
    #[serde(default)]
    pub ntp_server_unsynchronized: bool,
    /// dsync#126 (a follower): whole seconds this node has HELD the fleet date offset since
    /// its master went silent (`date_authority` = `"holding"`); `null` otherwise.
    #[serde(default)]
    pub date_authority_hold_age_s: Option<u64>,
    /// dsync#126 (the NTP master): the last coordinated step on request (`POST /date/step`
    /// on this server, loopback only) — when (UTC, fleet wall), and the step it announced or why
    /// it was refused. Empty when none since the process started.
    #[serde(default)]
    pub date_step_trigger_last: String,

    // ========================================================================
    // PTP phase lock (dsync#117) — additive.
    // ========================================================================
    /// dsync#117: `"ptp_phase_lock"` (rate AND phase from the grandmaster, NTP only
    /// moves the date) or `"legacy"` (the pre-#117 rate-only servo + NTP steps / phase_slew).
    /// Empty in a pre-#117 blob.
    #[serde(default)]
    pub clock_discipline: String,

    /// dsync#117: what steers the frequency word. `"ptp"` whenever NTP has no term in it (the
    /// phase lock, or legacy with phase_slew off); `"ptp+ntp"` for legacy with phase_slew on (the
    /// contract violation #117 removes). Empty in a pre-#117 blob.
    #[serde(default)]
    pub rate_source: String,

    /// dsync#117: true while the PTP phase lock owns the frequency word (engaged after PTP
    /// lock; the rate servo holds it during acquisition).
    #[serde(default)]
    pub ptp_phase_locked: bool,

    /// dsync#117: the phase-lock error `e = (t2 − t1) − D` (µs) of the last PTP window;
    /// `null` until anchored. This — not `ntp_offset_us` — is the node's lock quality against the
    /// fleet time line.
    #[serde(default)]
    pub ptp_phase_error_us: Option<f64>,

    // ========================================================================
    // PTP liveness (dsync#112) — additive.
    // ========================================================================
    /// dsync#112: whole seconds since the last ALLOWED PTP packet (a Sync or a Follow_Up from
    /// a source the `gm_allowlist` allows); `null` when none has come since the process started.
    /// Above 10 the node is PTP-stale: `is_locked` is false and `mode` is `"NTP-only"`, while
    /// `offset_ns` still holds the last measured value. Read this before trusting any PTP-derived
    /// field.
    #[serde(default)]
    pub last_ptp_rx_age_s: Option<u64>,

    /// dsync#112: allowed PTP packets per second over the last 10 s (a grandmaster sends
    /// about 16: 8 Sync + 8 Follow_Up). 0 while stale.
    #[serde(default)]
    pub ptp_rx_pps: f64,

    /// dsync#112: the PTP multicast re-joins this process made (attempts, the last one's
    /// time, the interface/IP it joined on, its error).
    #[serde(default)]
    pub rejoin: RejoinStatus,

    // ========================================================================
    // Grandmaster frequency-step follow (camera-box issue 1372) — additive.
    // ========================================================================
    /// Grandmaster FREQUENCY steps the phase lock detected and followed since the process started
    /// (a PTP leader re-election can move the grandmaster's frequency by ~25 ppm at once). 0 in
    /// a pre-1.14 blob.
    #[serde(default)]
    pub freq_steps: u32,

    /// The last such step (ppm): how far the frequency word was re-seeded — the grandmaster's
    /// frequency relative to this node moved by this (positive = the grandmaster sped up).
    /// Bounded to ±100 per event; `null` until one happens.
    #[serde(default)]
    pub last_freq_step_ppm: Option<f64>,

    /// Unix time (s) of the last frequency step followed; `null` until one happens.
    #[serde(default)]
    pub last_freq_step_ts: Option<u64>,

    /// dsync#204: phase excursions (a local-oscillator ramp the plain PI lags, e.g. a load warming
    /// the crystal) that armed the phase lock's gain boost since the process started. 0 in a
    /// pre-1.35.12 blob.
    #[serde(default)]
    pub ptp_phase_excursion_boosts: u32,

    /// dsync#220: arrival-latency steps since the process started: the window error `e` shifted
    /// by more than 300 µs and held 3 windows while engaged (a NIC's delivery delay changing with
    /// the inbound load, e.g. a USB RTL8153), as the in-process follower's #218 report.
    /// Report-only. 0 in a pre-1.35.19 blob.
    #[serde(default)]
    pub arrival_latency_steps: u32,

    /// dsync#204: the phase lock's gain factor in force (1.0 = the normal ~100 s PI, 4.0 = the
    /// boosted ~25 s one after a grandmaster change or an excursion); `null` when not engaged and
    /// in a pre-1.35.12 blob.
    #[serde(default)]
    pub ptp_phase_gain: Option<f64>,

    // ========================================================================
    // Nightly date-step quantum (dsync#119, 1.16) — additive.
    // ========================================================================
    /// Daily mode on the NTP master only: the nightly date step is the UTC error rounded to a
    /// whole multiple of this (ms, ties away from zero; `system.date_offset.daily_step_quantum_ms`,
    /// 200 by default), so from the first 1.16 night on `date_daily_last_step_ms` is a multiple
    /// of it (a 1.15 master upgraded to 1.16 restores its last, unrounded step and reports it
    /// until then) and the fleet date sits within half of it of UTC right after the step. `null`
    /// on a follower, in micro mode and in a pre-1.16 blob.
    #[serde(default)]
    pub date_daily_step_quantum_ms: Option<u64>,

    // ========================================================================
    // The PTP sender's identity (dsync#129, 1.17) — additive, report-only.
    // ========================================================================
    /// From the header of the last Sync this node followed: `versionPTP` (the audio network: 1), the subdomain
    /// (the audio network: `"_DFLT"`, up to the first NUL) and the sender's `sourceUuid` (a grandmaster's own
    /// port, or a boundary clock relaying it; `gm_uuid` is the grandmaster). Reported only: no
    /// packet is filtered on them yet. `null` until a Sync arrives, and in a pre-1.17 blob.
    #[serde(default)]
    pub ptp_version: Option<u16>,
    #[serde(default)]
    pub ptp_subdomain: Option<String>,
    #[serde(default)]
    pub ptp_source_uuid: Option<[u8; 6]>,

    // ========================================================================
    // The PTP interface (dsync#131) and the config source (#116) — additive.
    // ========================================================================
    /// dsync#131: the pinned PTP interface (`system.interface` / `--interface`); `null` when
    /// the node is not pinned (it then joins the first IPv4 NIC, as before 1.21) and in a
    /// pre-1.21 blob.
    #[serde(default)]
    pub ptp_interface_configured: Option<String>,

    /// dsync#131: the interface of the last successful PTP join (the startup join, then each
    /// re-join): the interface name on Linux, the Npcap device on Windows. `null` until joined,
    /// and in a pre-1.21 blob. With a pin it can only be the pinned NIC.
    #[serde(default)]
    pub ptp_interface: Option<String>,

    /// dsync#131: the IPv4 of that join (dotted quad); `null` like `ptp_interface`.
    #[serde(default)]
    pub ptp_interface_ip: Option<String>,

    /// dsync#212: the pinned interfaces as a list (`system.interface` / `--interface` may name
    /// several, e.g. both onboard ports of a cambox; one name = a list of one). `null` when the
    /// node is not pinned and in a pre-1.35.16 blob. `ptp_interface_configured` keeps the same
    /// pin as one string (`"enp1s0,enp3s0"`).
    #[serde(default)]
    pub interfaces_configured: Option<Vec<String>>,

    /// dsync#212: the listed name the PTP receive path joined (as the operator wrote it: a
    /// Linux NIC name, a Windows friendly name or GUID); `ptp_interface` is the OS's name for
    /// it (on Windows the Npcap device). `null` when not pinned, until joined, and in a
    /// pre-1.35.16 blob.
    #[serde(default)]
    pub ptp_interface_name: Option<String>,

    /// dsync#226: is the grandmaster (`gm_source_ip`) inside the subnet of the pinned NIC PTP
    /// is joined on (`ptp_interface_ip` and its prefix)? `false` = the NIC is the wrong leg
    /// (strih-pp 28.11.2026: pinned to the LAN leg, PTP only by flooding, a re-join every
    /// ~271 s). `null` when not pinned, before a grandmaster is heard, and in a pre-1.35.22 blob.
    #[serde(default)]
    pub gm_on_pinned_subnet: Option<bool>,

    /// dsync#243: no interface is set (`system.interface` / `--interface`) although this PC has
    /// more than one network, so the OS's listing order chose where PTP is read: the IPv4
    /// addresses it could be read on instead of `ptp_interface_ip`. `null` when an interface is
    /// set, when `gm_allowlist` names exactly the joined network, when there is no other one,
    /// until joined, and in a pre-1.35.30 blob.
    #[serde(default)]
    pub ptp_interface_alternatives: Option<Vec<String>>,

    /// dsync#116: where the running configuration came from — `loaded_from` = `"file"`
    /// (`config.json`), `"last-good"` (it did not load; the copy of the last good load runs) or
    /// `"defaults"` (neither loaded) — and why `config.json` was not used. Anything but `"file"`
    /// also raises the clock alarm. `null` in a pre-1.21 blob.
    #[serde(default)]
    pub config_state: Option<ConfigState>,

    /// dsync#147: the state directory the daemon resolved at start (`config.json`,
    /// `date-offset.json`, `drift.json`): `/etc/dsync` / `C:\ProgramData\dsync`, or the legacy
    /// pre-1.25 directory used in place when only it exists. `null` in a pre-1.25 blob.
    #[serde(default)]
    pub state_dir: Option<String>,

    // ========================================================================
    // The learned-frequency seed (dsync#142) — additive.
    // ========================================================================
    /// dsync#142: the learned frequency (ppm) read from the drift file at start; kept after
    /// the seed was rejected (`freq_seed_source` says so). `null` when no usable file was read,
    /// and in a pre-1.22 blob.
    #[serde(default)]
    pub freq_seed_ppm: Option<f64>,

    /// dsync#142: `"file"` (seeded from the drift file), `"none: <why>"` (the servo learned
    /// from 0: no file, unreadable, malformed, too old, out of range) or `"rejected: <why>"` (the
    /// first measured windows disagreed with the seed; learned from 0). `null` in a pre-1.22 blob.
    #[serde(default)]
    pub freq_seed_source: Option<String>,

    // ========================================================================
    // The first engagement's frequency (dsync#146) — additive.
    // ========================================================================
    /// dsync#146: the frequency (ppm) the phase lock's FIRST engagement started on when the
    /// acquisition measured it (the open-loop phase over 20 s, up to 60 s
    /// while the fit is refused, dsync#235; standard error ≤ 1 ppm);
    /// `null` when it started on the rate servo's word, and in a pre-1.23 blob.
    #[serde(default)]
    pub ptp_phase_engaged_on_ppm: Option<f64>,

    /// dsync#146: the frequency (ppm) the first engagement was re-seeded on once its fit had
    /// 20 s (it started on a shorter ring and was off by ≥ 0.5 ppm and 3 σ); `null` when not
    /// needed, and in a pre-1.23 blob.
    #[serde(default)]
    pub ptp_phase_boot_reseed_ppm: Option<f64>,

    /// dsync#158: grandmaster changes taken in the SAME time base (within 1 ms of D: `D` kept,
    /// the residual slewed out, no step) since start; 0 in a pre-1.28 blob.
    #[serde(default)]
    pub ptp_phase_gm_continued: u32,

    /// dsync#158: the frequency (ppm) the integrator was last re-seeded on by the open-loop fit
    /// after a grandmaster change; `null` when none, and in a pre-1.28 blob.
    #[serde(default)]
    pub ptp_phase_gm_refit_ppm: Option<f64>,

    /// dsync#158: the phase (µs) the phase lock is still retiring along its pull reference
    /// (after a grandmaster change, a frequency step, the boot hold); 0 when none.
    #[serde(default)]
    pub ptp_phase_pull_us: f64,

    // ========================================================================
    // The fallback time source (dsync#129 slice 2, 1.33) — additive.
    // ========================================================================
    /// dsync#129: the class of the time this node runs on: `"ptp"` (a PTP grandmaster),
    /// `"dsync-fallback"` (this node IS the fallback source, or follows one) or `"none"` (no time
    /// source: NTP only). `null` in a pre-1.33 blob. On `"dsync-fallback"` the clock alarm
    /// (`clock_alarm`) stays active by design: there is no PTP grandmaster.
    #[serde(default)]
    pub gm_class: Option<String>,

    /// dsync#129: `"off"` (the feature is not enabled), `"candidate"`, `"follower"` or
    /// `"source"`. `null` in a pre-1.33 blob.
    #[serde(default)]
    pub fallback_role: Option<String>,

    /// dsync#129: the IPv4 of the fallback source this node follows (its own on the source);
    /// `null` otherwise, and in a pre-1.33 blob.
    #[serde(default)]
    pub fallback_source_ip: Option<String>,

    /// dsync#129: that source's epoch (a new one each time a node becomes the source); `null`
    /// like `fallback_source_ip`.
    #[serde(default)]
    pub fallback_epoch: Option<u32>,

    /// dsync#179: the running build's version (`CARGO_PKG_VERSION` of the process that publishes
    /// this status), so a watcher grades upgrade debt from `/status` alone. Additive; `""` in a
    /// pre-1.35 blob.
    #[serde(default)]
    pub version: String,

    /// dsync#205: the version of this `/status` CONTRACT (not the release: that is `version`).
    /// [`STATUS_SCHEMA`] on every live node; `0` in a pre-1.35.15 blob, which has no field. The
    /// contract is additive only, so new fields do not move it; it moves only if a field ever
    /// changes its meaning. A monitor reads `schema >= 1` as "the README's monitor fields hold".
    #[serde(default)]
    pub schema: u32,
}

/// dsync#205: the `/status` contract version published in [`SyncStatus::schema`].
pub const STATUS_SCHEMA: u32 = 1;

fn default_clock_alarm_interval_s() -> u64 {
    60
}

impl SyncStatus {
    /// Serialize this status to the SAME JSON bytes used by every consumer of the
    /// status — the named pipe (Windows tray IPC, length-prefixed) and the HTTP
    /// status endpoint (dsync#47, plain body). One implementation, shared by
    /// both transports, so they can never silently drift apart.
    pub fn to_json_bytes(&self) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(self)
    }
}

impl Default for SyncStatus {
    fn default() -> Self {
        SyncStatus {
            // Core fields
            offset_ns: 0,
            drift_ppm: 0.0,
            gm_uuid: None,
            gm_source_ip: None,
            settled: false,
            updated_ts: 0,

            // Extended fields for tray app
            is_locked: false,
            smoothed_rate_ppm: 0.0,
            ntp_offset_us: 0,
            mode: "ACQ".to_string(),
            ntp_failed: false,
            accumulated_phase_us: 0.0,
            ntp_spread_us: 0,
            ntp_sample_count: 0,
            pcap_ntp_active: false,
            // #68: nothing measured yet — say so, never imply "just now"
            ntp_updated_ts: 0,
            ntp_age_s: None,
            // #83: unknown until a server-mode check has actually run
            ntp_deadband_us: None,
            // #91: no steps counted / not storming until a server-mode step lands
            ntp_steps_last_hour: None,
            ntp_step_storm: false,
            // #101: unknown until update_shared_status has computed it
            ntp_step_threshold_us: None,
            // #97: phase slew off / idle by default
            phase_slew_enabled: false,
            f_phase_ppm: 0.0,
            f_phase_p_ppm: 0.0,
            f_phase_i_ppm: 0.0,
            f_ptp_ppm: 0.0,
            phase_slew_saturated: false,
            // #114: no alarm, 60 s cadence by default
            clock_alarm: ClockAlarmStatus::default(),
            clock_alarm_interval_s: default_clock_alarm_interval_s(),
            // #113: no resolved / unresolved hostnames by default
            gm_allowlist_resolved: Vec::new(),
            gm_allowlist_unresolved: Vec::new(),
            gm_allowlist_fail_open: false,
            // #88: no date authority known until the phase lock anchors
            date_authority: String::new(),
            date_offset_ns: None,
            date_offset_seq: None,
            date_offset_gm_uuid: None,
            date_offset_effective_ptp_ns: None,
            date_step_pending_ns: None,
            date_step_due_in_ms: None,
            date_offset_error_ms: None,
            date_step_bound_ms: None,
            last_date_step_ns: None,
            last_date_step_ts: None,
            last_date_step_kind: String::new(),
            date_steps_late: 0,
            date_slew_active: false,
            date_slew_remaining_ms: None,
            date_slew_ppm: None,
            date_slew_from_ns: None,
            date_slew_to_ns: None,
            date_offset_micro: false,
            date_micro_active: false,
            date_micro_last_us: None,
            date_correction_rate_ms_per_min: None,
            date_correction_falling_behind: false,
            date_micro_paused: false,
            date_step_phase_jump_us: None,
            date_correction_mode: String::new(),
            date_daily_next_utc: None,
            date_daily_last_step_ts: None,
            date_daily_last_step_ms: None,
            // #126: not restored, not holding, no step requested
            date_offset_restored: false,
            ntp_server_unsynchronized: false,
            date_authority_hold_age_s: None,
            date_step_trigger_last: String::new(),
            // #117: unknown until the controller publishes
            clock_discipline: String::new(),
            rate_source: String::new(),
            ptp_phase_locked: false,
            ptp_phase_error_us: None,
            // #112: no packet yet, no re-join yet
            last_ptp_rx_age_s: None,
            ptp_rx_pps: 0.0,
            rejoin: RejoinStatus::default(),
            // camera-box issue 1372: no frequency step followed yet
            freq_steps: 0,
            last_freq_step_ppm: None,
            last_freq_step_ts: None,
            // dsync#204: no excursion boost yet, not engaged
            ptp_phase_excursion_boosts: 0,
            arrival_latency_steps: 0,
            ptp_phase_gain: None,
            // #119 (1.16): no nightly step quantum until the daily master publishes
            date_daily_step_quantum_ms: None,
            // #129 (1.17): no Sync heard yet
            ptp_version: None,
            ptp_subdomain: None,
            ptp_source_uuid: None,
            // #131 / #116: published by the controller
            ptp_interface_configured: None,
            interfaces_configured: None,
            ptp_interface_name: None,
            gm_on_pinned_subnet: None,
            ptp_interface_alternatives: None,
            ptp_interface: None,
            ptp_interface_ip: None,
            config_state: None,
            // #147: set by main at start
            state_dir: None,
            // #142: no drift file read yet
            freq_seed_ppm: None,
            freq_seed_source: None,
            // #146: no engagement yet
            ptp_phase_engaged_on_ppm: None,
            ptp_phase_boot_reseed_ppm: None,
            ptp_phase_gm_continued: 0,
            ptp_phase_gm_refit_ppm: None,
            ptp_phase_pull_us: 0.0,
            // #129 slice 2: published by the controller
            gm_class: None,
            fallback_role: None,
            fallback_source_ip: None,
            fallback_epoch: None,
            // #179: the publishing process's own version
            version: env!("CARGO_PKG_VERSION").to_string(),
            // #205: the contract version
            schema: STATUS_SCHEMA,
        }
    }
}

#[cfg(test)]
mod tests;
