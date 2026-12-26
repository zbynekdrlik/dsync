---
paths:
  - "src/controller.rs"
  - "src/ntp.rs"
  - "src/ntp_server.rs"
  - "src/status.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/first_engagement.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/excursion.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/excursion/plain_mirror.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/local_ramp_tests.rs"
  - "crates/dsync-ptp/src/phase_window.rs"
  - "crates/dsync-ptp/src/delay_floor.rs"
  - "src/date_offset.rs"
  - "src/boot_ready.rs"
  - "src/controller/date_sync/restart.rs"
  - "src/controller/date_sync/boot.rs"
  - "src/time_server.rs"
  - "src/sync_loop.rs"
  - "src/ntp_burst.rs"
  - "src/controller/ntp_check.rs"
  - "src/controller/date_sync.rs"
  - "src/controller/date_sync/tests.rs"
  - "src/date_offset/tests.rs"
  - "src/time_server/tests.rs"
  - "tests/two_clock_bench.rs"
  - "tests/two_clock_bench/scenarios.rs"
  - "tests/two_clock_bench/glue.rs"
  - "tests/two_clock_bench/micro.rs"
  - "src/date_offset/micro.rs"
  - "src/date_offset/micro/tests.rs"
  - "src/controller/date_sync/micro_tests.rs"
  - "src/controller/date_sync/micro.rs"
  - "src/controller/date_sync/publish.rs"
  - "src/date_offset/wire.rs"
  - "tests/simulation_e2e.rs"
  - "src/date_offset/slew.rs"
  - "src/date_offset/slew/tests.rs"
  - "src/controller/date_sync/slew.rs"
  - "crates/dsync-ptp/src/lock_gate.rs"
  - "src/controller/date_sync/lock_report.rs"
  - "src/controller/date_sync/lock_sim.rs"
  - "src/controller/date_sync/lock_sim_tests.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/boot_fit.rs"
  - "src/controller/date_sync/slew/tests.rs"
  - "src/clock/step.rs"
  - "src/clock/mod.rs"
  - "src/clock/windows.rs"
  - "src/clock/linux.rs"
  - "tests/two_clock_bench/windows.rs"
  - "src/date_offset/daily.rs"
  - "src/date_offset/daily/tests.rs"
  - "src/date_offset/authority_daily.rs"
  - "src/date_offset/authority_daily_tests.rs"
  - "src/controller/date_sync/daily.rs"
  - "src/controller/date_sync/daily_tests.rs"
  - "tests/two_clock_bench/daily.rs"
  - "tests/two_clock_bench/measure.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/freq_step.rs"
  - "crates/dsync-ptp/src/ptp_phase_lock/freq_step/tests.rs"
  - "src/controller/date_sync/freq_step.rs"
  - "src/controller/date_sync/freq_step_tests.rs"
  - "tests/two_clock_bench/freq_step.rs"
  - "src/date_offset/persist.rs"
  - "src/date_offset/persist/tests.rs"
  - "src/date_offset/authority_restore.rs"
  - "src/date_offset/authority_restore_tests.rs"
  - "src/controller/date_sync/restart.rs"
  - "src/controller/date_sync/restart_file.rs"
  - "src/controller/date_sync/restart_tests.rs"
  - "src/controller/date_sync/hold.rs"
  - "src/controller/date_sync/trigger.rs"
  - "src/controller/date_sync/trigger_tests.rs"
  - "src/date_step_trigger.rs"
  - "src/http_status.rs"
  - "tests/two_clock_bench/restart.rs"
  - "src/controller/date_sync/boot.rs"
  - "src/controller/date_sync/boot_tests.rs"
  - "tests/two_clock_bench/boot.rs"
  - "src/drift_file.rs"
  - "src/drift_file/tests.rs"
  - "src/controller/freq_seed.rs"
  - "src/controller/freq_seed/tests.rs"
  - "src/controller/freq_seed/sim_tests.rs"
  - "src/controller/first_window_tests.rs"
---

# Disciplining a clock here — and how to test one without fooling yourself

Hard-won on #68 (the NTP master free-ran 1.04 s off UTC over two days). Read this before touching
the NTP discipline, the step thresholds, or any test that drives them.

The full text of this rule is in `.claude/rules-reference/clock-discipline-and-testing.md`, which is not loaded automatically: before you change this area, grep that file for the topic, or take the line number from the index, and read that section there.

## Index of the full text (line number: section)

- 8: A mock that returns a CONSTANT cannot test a control loop
- 39: MAD-widened thresholds model JITTER — know whether your samples are jitter
- 59: In this architecture, "slew" can only mean small frequent steps
- 91: #117 — the old PTP servo was RATE-ONLY; the phase lock is the default now
  - 93: Finding (25.9.2026, the anchors of the #117 design question).
  - 105: What replaced it (`system.clock_discipline = "ptp_phase_lock"`, the default):
  - 120: The decoupling statement (this rule's standing requirement for any loop on this clock).
  - 134: Cross-box agreement = per-box receive-latency ASYMMETRY.
  - 141: Lessons from the #117 review (each is a test now):
    - 143: A published `D` must name its time base.
    - 147: The UUID is not enough: check the time base.
    - 151: Offsets that take effect "now" are backdated 1 s
    - 153: A follower must be able to STOP following.
    - 156: Take PTP "now" from the D IN EFFECT, never from the published D (round 2).
    - 161: One box's fault never moves the fleet D (round 2).
    - 173: The authority is fed the FLEET line's UTC error, not the master's own (round 3).
    - 178: A rebase shifts the fleet D by the observed BASE SHIFT
    - 188: A master's local step drops its own SCHEDULED step
    - 192: No PTP, no phase lock (rounds 3-4):
    - 198: Publish immediately what the 31900 server serves (round 4).
    - 203: A `"DSYX"` request is padded to 64 bytes; a shorter one is ignored (round 5).
    - 210: The authority poller backs off only for a host that NEVER answered (rounds 5-6).
    - 216: Whole-fleet PTP loss (accepted):
    - 219: "late" counts real misses only in normal operation.
    - 222: The follower still publishes its adaptive `ntp_step_threshold_us`.
  - 226: Consequences for code and tests here:
- 247: #119 — a BACKWARD date correction is a coordinated SLEW, never a step
  - 253: A backward step runs wall time back on every box at once; the camera-box stream OBS lost 43.7 ms of audio at a −51 ms fleet step, and…
  - 256: The direction decision is `date_offset::correction_kind`
  - 262: Every box holds the slew in `DateFollower`
  - 267: The decoupling statement for the slew
  - 276: **Bench:** the bit-identity pair is now two FORWARD-only runs (+8 / +20 ppm); a slew adds an NTP-derived rate term by design.
  - 283: Solve `D`(wall) to a FIXED POINT, never a fixed round count
  - 289: The master slews WITH the fleet it announced to.
  - 294: **Known limits (accepted):** a box that first hears a slew after its whole lead catches up with a counted LATE step, which can be backward…
  - 301: The slew cap (ROZHODNUTÉ issuecomment-5842590141):
  - 311: Only a BACKWARD slew is a slew
  - 314: The slew's term counts as applied only after a SUCCESSFUL write
  - 319: Rollout (v1.10.0): the NTP master LAST
- 322: #119 follow-up — the date is corrected in MICRO-corrections (v1.11)
  - 330: Decide on the loop, measure on the NTP cadence.
  - 336: The estimate is a robust LINE, not a plain median.
  - 343: Noise must make a correction less likely, never trigger one.
  - 351: No holdover, and a loud pause.
  - 356: The capacity must be the honest one, per direction.
  - 362: A rebase keeps an in-flight micro-correction micro
  - 363: `date_offset.step_bound_ms` is floored at 5
  - 365: Two leads for a micro announce.
  - 368: Keep micro steps out of the #91 step-storm count
  - 370: Bench lessons (`tests/two_clock_bench/`):
  - 383: **Known limits (accepted):** the standing direction never expires on its own — after a drift reversal smaller than the turn threshold (2…
- 393: #119 (1.11.1) — every clock step must land EXACTLY, or the phase lock pays it through the rate
- 454: #119 (1.12) — the fleet date is corrected ONCE A NIGHT (`correction = "daily"`, the default)
  - 461: **What it does:**
  - 490: The step is a whole number of a grid-preserving quantum (1.16, design 6028569753):
  - 514: **What changes by mode:**
  - 520: Keep `micro` byte-identical.
  - 525: The master's own PTP outage (found while building 1.12).
  - 549: Bench (`tests/two_clock_bench/daily.rs`, 48 h):
  - 567: **Status for consumers:**
  - 577: The 1.10 `"bound"` mode is gone
- 580: Seed every simulated noise source — a statistic under an unseeded RNG fails at random
- 595: `Instant` vs `SystemTime` — this daemon steps its own wall clock
- 617: `/status` is a cross-repo contract — additive only
- 642: An "agreement" gate designed for jitter is wrong for a ramp — check what the signal actually IS
  - 656: CORRECTED on issue 76 — the fix below shipped as v1.8.31/v1.8.32, was verified only against a noiseless simulation, and made a LIVE…
  - 672: The corrected fix shape: NO single-sample fast lane at any magnitude — ALWAYS require `NTP_STEP_AGREEMENT_N` same-sign agreeing samples…
  - 687: Any FIXED (non-scaling) tolerance needs its own escape valve, or it can freeze forever.
  - 714: A safety-net counter is only calibrated for as long as its PROXY stays coincident with the condition it actually measures — re-verify that…
  - 742: A hard clamp on a control-loop's OUTPUT needs a companion fix to its state-RESET logic, or a sustained adverse input makes the residual…
  - 769: Verify a safety CLAIM (not just a numeric estimate) by actually running the real code path it describes, never by hand-deriving from a…
- 792: Verify a hand-derived "expected number" by RUNNING it, never trust the arithmetic alone
- 826: When a live-hardware mystery doesn't add up, grep the EXISTING logs before adding new instrumentation
- 845: Working dsync from a camera-box Claude session
- 882: A master's NTP step RATE is a bounded health signal — a storm means the FREQUENCY reference is degraded (#91)
- 909: camera-box issue 1372 (v1.14) — a grandmaster FREQUENCY step is a detector + a re-seed, never faster gains
  - 916: Measure the OPEN-LOOP phase, never the slope of `e`.
  - 923: `|s| > 6σ` does not reject a level shift.
  - 929: …and the F test alone is not enough under heavy noise (review round 1).
  - 937: Two structures in one ring (review round 2).
  - 946: The limit that stays: a ring cannot tell a slow path change from a frequency change.
  - 961: The two-shift slope costs sensitivity near the minimum.
  - 963: Why the core does not (yet) remove a known `D` move from the open-loop phase.
  - 972: Keep the per-window cost to a sum pass.
  - 979: A residual floor (1 µs) in the fit
  - 981: The phase the step left is retired along a decaying reference, not by the PI.
  - 984: Say which frequency you mean.
  - 990: Without a confirmed step the word must be the plain PI's, bit for bit
  - 993: Size the parameters by a seeded simulation first.
  - 1000: A fleet-bench flip must stay forward-only for the bit-identity pair.
  - 1005: **Replica:** the pure module is a directory now; symlink `crates/dsync-ptp/src/ptp_phase_lock/` beside…
- 1008: dsync#126 (v1.15) — a master restart keeps the fleet date
  - 1015: Save the PUBLISHED state, not only D and seq.
  - 1020: The restore is judged at the first PTP window, AFTER the boot step would have run.
  - 1025: While a restore is pending the master takes NO NTP step
  - 1028: Never seed the phase-lock core with the saved D.
  - 1033: The follower hold is `forget()` postponed
  - 1036: The step on request goes through a channel
  - 1043: Review round 1 (fresh context, 0 🔴 7 🟡 9 🔵), each a test now:
  - 1063: Review round 2 (fresh context, 0 🔴 2 🟡 5 🔵; the seven round-1 fixes confirmed):
  - 1072: Review round 3 (fresh context, 0 🔴 1 🟡 5 🔵; round 2 confirmed):
  - 1082: Bench (`tests/two_clock_bench/restart.rs`):
- 1089: dsync#134 (v1.19) — the fleet date at the FIRST PTP window, one step, none at the lock
- 1145: dsync#136 — the time server and the NTP burst off the sync loop (v1.20)
  - 1152: The 31900 reply is built from whatever `/status` holds at that instant
  - 1164: The time server answers only while the loop runs
  - 1173: A burst result is applied by the check's unchanged rules
  - 1180: Without a runner the check still measures inline
  - 1182: Tests: `sync_loop/tests.rs` (a DSYX answered while an iteration is held 2 s — red on 1.19; the port freed on shutdown; a panicking…
- 1191: dsync#142 (v1.22) — a cold boot locks in seconds: no false first sample, a drift file
  - 1196: A window without a previous offset is not a measurement.
  - 1203: The learned frequency survives a restart
  - 1209: Judge the seed against the SEED, not against the applied word.
  - 1216: Judge on the SLOPE over the span, not a median of per-window rates.
  - 1221: A rejection puts the servo where a cold start would be
  - 1228: A systemd stop is SIGTERM
  - 1232: A save that fails (a read-only root answers EROFS) warns once per process
  - 1234: Simulation (`freq_seed/sim_tests.rs`, closed loop, 4 seeded-jitter samples per 0.5 s window, the median mid-window, the servo learns +35…
  - 1248: Keep closed-loop statistics short.
- 1256: dsync#146 (v1.23) — DSYX [41] is the PHASE lock, and the boot pull is never dropped
  - 1262: [41] is a pure gate on `e` (`crates/dsync-ptp/src/lock_gate.rs`), not the rate servo's lock.
  - 1270: The rate servo read the phase lock's own correction as a lock loss.
  - 1282: The pull only follows `e` when the integrator starts on the right frequency.
  - 1292: Holding the rate lock removed the old way back from a phase JUMP (re-review of #146).
  - 1306: The #134 trade-off stays:
  - 1309: Sim (`controller/date_sync/lock_sim*.rs`, the whole controller closed loop, 4 Syncs per 0.5 s window, seeded jitter):
  - 1318: dsync#170 (v1.31): the FIRST engagement is a grandmaster-time decision, not the rate lock.
  - 1377: A sim that feeds the rate servo a constant offset never sees this.
  - 1380: `tests/simulation_e2e.rs` runs its windows back to back in wall time
  - 1389: Coverage-timing (#142 lesson), round 2:
- 1398: dsync#158 (v1.28) — a grandmaster change in the same time base is a slew, and a fit learns its rate
- 1427: dsync#160 (v1.29) — the phase measurement is the delay FLOOR; the fits take a white sample
- 1465: dsync#164 (v1.30) — a stale saved date offset is refused at START; READY=1 = the wall is placed
- 1484: dsync#166 (v1.31) — after a grandmaster change the PI tracks the new rate, so it runs boosted
- 1543: dsync#182 (v1.35.2) — a rig incident: check the rig's BUILD before designing a mechanism
- 1563: dsync#204 (v1.35.12) — a local-oscillator ramp boosts the PI; the decision must not feed on itself
  - 1569: Any adaptive gain on noisy input must be CONTINUOUS.
  - 1575: "Continuous" is not "insensitive" when the gain feeds back into its own input.
  - 1580: …and `g²` multiplies the mean's noise.
  - 1582: A latch on a measured quantity needs an escape valve (the #76 lesson again).
  - 1585: Test at the Dante cadence (~1 s windows), not only 0.5 s.
  - 1587: A level shift is not a ramp.
  - 1591: Judge a sim tail by many seeds.
  - 1593: A ring or window full by SPAN never fills on 1.016 s Dante windows
  - 1595: Measuring before/after on one build: set the arm constant huge (`EXCURSION_ARM_US = 1e12`) temporarily.
  - 1598: v1.35.14 — decide on a mirror of the plain PI (`excursion/plain_mirror.rs`).

<!-- rules-split 828febf5 73e7f70d 2d8eec7e 9ce6bc9e 0d3535f9 cf3c5497 0487164c c24594d5 7aef3f80 150f293b 83d8cb35 c383fe26 9da1f24b 6340d590 d4beda39 2db7d5d6 35e3811d 75ada085 3bd69e76 -->

## Newest sections, in full

## dsync#204 (v1.35.12) — a local-oscillator ramp boosts the PI; the decision must not feed on itself

[… the earlier parts of this section are in the reference file]

- **…and `g²` multiplies the mean's noise.** A 10 s mean ×16 latched the boost on window noise
  (the two-clock bench's words left the truth by 0.63 ppm). The mean's τ is 10 s × g.
- **A latch on a measured quantity needs an escape valve (the #76 lesson again).** Under ×4 on a
  ±35-50 µs box `g²·mean` read noise past the bound for ever. A running boost holds only while it
  remembers a START (10 min, not counted while the rate still moves, #251). Widening the bound by the measured noise also slowed every start.
- **Test at the Dante cadence (~1 s windows), not only 0.5 s.** Fewer windows per τ means more
  lag and noise: 6 ppm / 2 min at ±20 µs held at 0.5 s and reached 67 µs at 1 s.
- **A level shift is not a ramp.** The PI retires a shift at `−K_P·e`, so the unlearned frequency
  `u = slope + K_P·value` (both from one LSQ line at the same instant; the lagging EMA mean read a
  retired shift as unlearned) is ~0. Judge u by a 25 % quantile over twice the rate ring, so a jump
  crossing the ring cannot start a boost. u only STARTS one.
- **Judge a sim tail by many seeds.** 3 seeds said 43 µs for 6 ppm / 2 min at ±20 µs. 200 runs said
  51.7 max (ramp-in 5 s), and 49.8 with 3 s.
- **A ring or window full by SPAN never fills on 1.016 s Dante windows** (the #136 lesson, hit
  again): judge by the time since its restart.
- Measuring before/after on one build: set the arm constant huge (`EXCURSION_ARM_US = 1e12`)
  temporarily. That gives the plain-PI numbers without a second checkout.

**v2.0.1 (#251): a Dante card that takes the clock over can move its rate ~25 ppm in 15 min.** The
#166 boost ends after 420 s and used to shut this one out until then: every box lost the lock at
~150 µs, 7 min after the change (SNV, 23.12.2026). Both may run now, the stronger is in force. No
excursion starts in the first 80 s (`GM_FITS_S`), and its mean starts anew then: the phase an
unknown rate leaves is in the pull, but the mirror still holds it (only the two-clock bench
noticed). A fixed time, because the fits end at thresholds two followers can take apart.

**v1.35.14 — decide on a mirror of the plain PI (`excursion/plain_mirror.rs`).** The PR #207
review's two limits on 1.016 s windows turned out to be one design fault and one detection limit:

- **`g²·mean` was not insensitive enough.** It is ρ / K_I only in a STEADY ramp. The gain moves
  at once and the error over the loop's τ, so a gain step moved its own input (≈ ln16·g²·mean per
  unit level, against a 0.1/µs taper: a loop gain ≫ 1). `u` with the `K_P` in force had the same
  lag. The hold `needed × min(level, memory)` added a fork: `level` is 1.4 × the charge in the
  return, so `needed > 0.71` re-raised a returning boost. Two cores took that fork ~60 s apart on
  the thermal tail: 7.25 µs at 1.016 s (the review read 2.0 at 1.0 s).
- **The fix is an input the gain cannot reach.** The mirror runs the plain PI on the open-loop
  phase (tracked error − real correction + its own). Its integrator follows every re-seed of the
  real one. Without that, a followed 25 ppm step read as unlearned and the bench's back-to-back
  steps were followed at −23 ppm. The hold is `needed × max(start, min(memory, charge))`: gain
  ≤ 1, and no revival from an old start once the charge is 0. Pairs are now 82 ns in the committed
  test (≤ 420 ns in a scratch sweep of 50 runs per shape; was 7.25 µs). Damping the old input (wider tapers, an EMA of `g²·e`)
  only got to 1.9-6.3 µs.
- **Read a worst run's per-window trace before tuning.** The 2 min tail was the STEP-RATE gate
  (`|u| ≤ 3 ± 1` ppm): the plain PI lags a 2 min ramp by 3-4 ppm exactly when it should arm. It
  now sits at the detector's own 6 ± 1 ppm. A second cause was the 25 % quantile of ~15 correlated
  slopes waiting out a noise dip; it is 0.35 now (0.4 let a 40 µs path shift start a boost).
- **What did NOT survive the pins** (each broke a level-shift test, the bench's 0.1 ppm/min wander
  or an existing unit test): a 20-25 s sustain window, a lag-compensated mean, τ 5-7 s, a 12-13 s
  ring, lower `u` bounds.
- **A mutation check found the untested wire.** Handing the mirror the word WITH the pull's
  feed-forward left all 308 crate tests green; only a release-mode bench case caught it. Pinned
  by `the_mirror_follows_the_tracked_error_through_a_pull_204` (zero-delay plant, plain gains:
  mirror = tracked to 1e-6 µs; 54.9 µs off with the mutation).
- **The honest limit:** 6 ppm / 2 min at ±20 µs on 1.016 s windows is 54.2 µs max over the
  committed 200 runs (v1.35.13: 64.1), and up to 57.5 on another seed set (a scratch sweep;
  v1.35.13: 78.4). A boost that is ALWAYS on reads 38.9 (scratch), so the gap is the detection, not the loop: a ramp must be
  told from a 25-150 µs path shift before its error crosses ~25 µs. It is pinned as an envelope
  (< 60 µs). Thermal and 5 min at ±20 µs are < 50 (40.6 / 45.0, were 46.0 / 50.1).
- **An env-var knob per constant made the sweep cheap.** `par("NAME", CONST)` in scratch, a
  release test binary and 200 runs per case: ~15 s per configuration. Run the crate tests and
  the two-clock bench under the SAME env before choosing: a knob that only the ramp numbers
  judge breaks a pin elsewhere. The env reads must never be committed.
