# dsync

dsync keeps the clocks of all computers in a live audio and video network in step. A daemon on each Linux or Windows box follows the PTPv1 grandmaster of the audio network, and `crates/dsync-ptp` gives other programs the same follower as a library. A Windows and Linux tray icon shows the state. It was called DanteSync until 2026; old names survive only on boxes installed before 1.25.

It is a critical part of `dstack`: when the clock fails, sound and picture of a live production fail. Audio stability outranks video.

## Limits that hold for every change

- **Precision under 50 µs on Linux and on Windows.** Audio and video alignment is built on it, so an approach that gives worse is failing, not a compromise. Look at how other projects (PTPSync, Meinberg, ptpd) reach it on Windows, and ask the owner before switching to a different approach.
- **Software timestamps only.** No target computer has a network card with hardware timestamping, so approaches that need it (`SIO_TIMESTAMPING`, PTP hardware clocks) are a dead end. Linux uses the kernel's `SO_TIMESTAMPNS`, Windows captures through Npcap.
- **PTP gives the rate and phase, NTP gives only the date.** The grandmaster's PTP time is its uptime, not UTC. Each box holds `wall = PTP time + D`, and one NTP master announces changes of `D` to the whole fleet, normally once a night. A follower never steps its clock on its own NTP reading, because boxes stepping separately would tear audio and video apart. Only without an announcing master does a box fall back to its own NTP step.
- **`/status` only gains fields and the DSYX lock bytes keep their meaning** (`docs/dsyx-contract.md`). Other programs read them.
- This is one focused tool. Remove code for unused cases instead of keeping it.
- The repository is public. Addresses, hosts and credentials are in `~/.config/dsync/TARGETS.md` on dev1; never print or commit that file. Never approve a fork's workflow run that touches `.github/`, because the gate runner is our own machine.

## Who may touch which machine

- The camera rig (cambox, strih, stream and resolume boxes, and dev1) belongs to camera-box. dsync never upgrades, restarts or configures anything there; camera-box pins a release and deploys it. Requests in both directions go through dstack.
- The other boxes (companion-snv, mbc, the FOH Ableton PC, alex-nb) are updated by dsync, one at a time, only when the daemon's code changed, after dstack's OK, and only while the rig lease is free. Each restart costs the box's audio devices a holdover. Steps: `docs/release-rollout.md`; who owns what: `docs/HANDOVER.md`.

## Branches and versions

Production is `master`, not `main`. Every merge to `master` is a release, so every change, also one that touches only documents, needs a new version in `Cargo.toml`; CI refuses a version that already has a tag.

## Build & CI

```bash
cargo fmt --check
cargo clippy --workspace -- -D warnings -A dead_code
cargo clippy --features tray --bin dsync-tray -- -D warnings -A dead_code
cargo test --workspace --lib
cargo test --workspace --test '*'
python3 -m unittest discover -s scripts -p 'test_*.py'
```

- `ci.yml` runs these on every pull request, plus the Windows tests and builds, `cargo audit --deny warnings` and coverage (at least 60 % overall, at most 1 % down, 80 % of new code). An ignored advisory needs a written reason beside the `--ignore`.
- `gate.yml` runs on every push to `dev`: it installs the candidate on the box `companion` and measures the clock for an hour. A release is tagged only when this gate passed on exactly the merged tree, so wait for it before merging to `master`. Details: `docs/stability-gate.md`.
- After the merge `ci.yml` creates the tag and `release.yml` publishes `dsync-linux-amd64`, `dsync-windows-amd64.exe`, `dsync-tray-linux-amd64` and `dsync-tray-windows-amd64.exe`, all of them or none.
- A box is well when `http://<box>:8898/status` shows `is_locked: true` and the same after ten minutes. It has no version field.
- Building for Windows needs no Npcap SDK; the program loads `wpcap.dll` when it starts.
- `scripts/purge-target.sh`, installed as a pre-push hook by `scripts/install-git-hooks.sh`, empties `target/` when it grows too big. Cargo never does.
- Control-loop changes are proven by the simulations in `tests/simulation_e2e.rs` and `tests/two_clock_bench.rs`; real clock behaviour needs hardware, so ask dstack for a test there.

State and configuration are in `/etc/dsync` or `C:\ProgramData\dsync`. A box installed before 1.25 keeps its old directory; `/status` names it in `state_dir`.

## Playbook router

- Clock control: phase lock, date offset, lock gate, drift file, how to test a control loop → `.claude/rules/clock-discipline-and-testing.md`
- Older phase-slew servo → `.claude/rules/phase-slew-servo.md`
- The library and in-process follower → `.claude/rules/ptp-library.md`
- PTP lost and re-joined → `.claude/rules/ptp-liveness-rejoin.md`
- Choosing the network card → `.claude/rules/multi-homed-interface-selection.md`
- PTPv1 packets, grandmaster identity → `.claude/rules/ptpv1-wire-format.md`
- Time source when no grandmaster exists → `.claude/rules/fallback-time-source.md`
- Configuration keys and state directory → `.claude/rules/config-migration.md`
- HTTP server and rig contract → `.claude/rules/http-status-contract.md`
- Hardware clock on Linux → `.claude/rules/rtc-keeping.md`
- DSCP marking → `.claude/rules/dscp-marking.md`
- Windows-only code → `.claude/rules/windows-only-code.md`
- Workflows → `.claude/rules/github-workflows.md`
- Shell scripts → `.claude/rules/shell-script-testing.md`
- Checking the fleet's sync → `/sync-status`
- Older CLAUDE.md text → `.claude/rules-reference/claude-md-2026-12.md`
