---
paths:
  - "src/net_pcap.rs"
  - "crates/dsync-ptp/src/net_pcap.rs"
  - "crates/dsync-ptp/src/wpcap.rs"
  - "src/net_winsock.rs"
  - "src/clock/windows.rs"
  - "src/bin/tray.rs"
---

# Windows-only (`#[cfg(windows)]`) code — what CI actually verifies, and how to check more locally

> **Since 1.27 (dsync#136) the #58 story below is history.** `crates/dsync-ptp/src/wpcap.rs` loads
> `wpcap.dll` at RUN time (`LoadLibraryExW` + `GetProcAddress`); the `pcap` crate, both `build.rs`
> delay-load files and CI's Npcap SDK step are gone. Nothing imports `wpcap.dll`, so every test
> binary starts on a runner without Npcap and every pcap entry point returns a typed
> `NpcapMissing`. A new libpcap call goes through `wpcap::Api` (resolved at load), never a
> link-time import. The GNU-target `cargo check` below now needs no SDK for any target.

`net_pcap.rs`, `net_winsock.rs`, `clock/windows.rs`, and the tray binary are gated behind
`#[cfg(windows)]` (module-level in `lib.rs`, or `[target.'cfg(windows)'.dependencies]` in
`Cargo.toml`). This means a plain `cargo check`/`cargo test`/`cargo clippy` on this Linux dev box
**skips this code entirely** — it isn't even parsed, let alone compiled or tested.

## What PR CI actually does with this code (dsync#53 → #56 → #58)

- `ci.yml`'s `test` job runs `cargo test --lib`/`--test '*'` **on `ubuntu-latest` only** — this job
  still never touches `#[cfg(windows)]` code at all.
- `ci.yml`'s `build` job compile-checks this code for real on `windows-latest` via
  `cargo build --release --features tray --bin dsync --bin dsync-tray` (with the Npcap SDK
  installed; the tray bin has `required-features = ["tray"]` since dsync#132) — a
  genuine type/borrow/API error in `#[cfg(windows)]` **production** code fails a PR here.
- **#56 (superseded by #58 below):** added `cargo test --no-run --verbose` to compile+link every
  Windows test binary without executing it, closing the specific compile/link-break class that
  shipped v1.8.22 (dsync#53/PR #55's `pcap_ts_to_systemtime` regression, invisible to a
  `cargo build`-only check). At the time, the team believed a bare `cargo test` crashed
  (`STATUS_DLL_NOT_FOUND`) only in `ci.yml`'s own cache-restored environment, and that
  `release.yml`'s own `cargo test --verbose` "kept working reliably" — **that belief was wrong**
  (see #58 below), so `--no-run` only ever papered over a crash that was about to hit `release.yml`
  too.
- **#58 — root cause + real fix:** `pcap`'s `#[link(name = "wpcap")]` puts a hard PE import for
  `wpcap.dll` in every binary/test that transitively links `net_pcap.rs`
  (`PcapNtpTransport`/`NpcapPtpNetwork`, added by dsync#53/PR #55). Every `windows-latest`
  runner only ever has the Npcap **SDK** (link-time `.lib` stubs) installed, never the Npcap
  **runtime** (`wpcap.dll`/`Packet.dll`) — GitHub-hosted runners don't ship it, and the free Npcap
  installer has no silent-install switch at all (only Npcap OEM, a paid subscription, supports
  silent CI install — confirmed via nmap/npcap's own docs/issues and rust-pcap/pcap's own official
  CI, which uses `NPCAP_OEM_USERNAME`/`PASSWORD` secrets for exactly this). So the OS loader refuses
  to even START the test process (`0xc0000135`/`STATUS_DLL_NOT_FOUND`) — this hit `release.yml`
  for real in run 30336428951 (tag v1.8.23), proving the old #56 comment's "cache-specific, release
  keeps working" theory false. **Fix, part 1:** `build.rs` now delay-loads `wpcap.dll` on Windows
  (`-C link-arg=/DELAYLOAD:wpcap.dll` + `delayimp.lib`), deferring DLL resolution to the first
  actual `pcap::` call — this alone let the process START, but is NOT sufficient by itself: MSVC's
  default delay-load failure hook raises an UNRECOVERABLE structured exception the moment a
  delay-loaded symbol is first called and the DLL can't be found, so `ntp.rs`'s pre-existing
  `test_ntp_client_new` (which legitimately reaches `Device::list()` via
  `NtpClient::new() → PcapNtpTransport::new() → find_device()`) still crashed the whole test
  binary with `0xc06d007e` (run 30337735289 — proof that "grep for which tests touch pcap" is not
  a substitute for actually running it, since this call chain crosses module boundaries and was
  missed on first pass). **Fix, part 2:** `net_pcap.rs`'s `find_device()` — the shared choke point
  for both `NpcapPtpNetwork::new()` and `PcapNtpTransport::new()` — now calls
  `wpcap_runtime_available()` (probes via statically-linked `kernel32`
  `LoadLibraryW`/`FreeLibrary`, never delay-loaded, so the probe itself can't crash) BEFORE the
  first real `pcap::` call, returning a normal `Err` when the runtime is missing instead of letting
  the delay-load failure hook abort the process. `NtpClient::new()` already treats that `Err`
  exactly like any other pcap failure (log + fall back to userspace `rsntp`), so this is a genuine
  graceful degradation, not a new special case. **Together**, `ci.yml`'s Windows leg is now back
  to a REAL `cargo test --verbose` — genuinely executing, not just compiling — and `release.yml`'s
  own `cargo test --verbose` step no longer crashes either. **Any NEW `pcap::` call site MUST go
  through `find_device()` (or call `wpcap_runtime_available()` itself)** — delay-load alone does
  not make a missing runtime survivable.
- `release.yml` itself is **all-or-nothing** (#56): both platform legs upload their binaries as
  workflow artifacts instead of publishing directly; a single `publish` job (`needs: build`, which
  only runs once *every* matrix leg succeeds) creates the GitHub Release exactly once with the
  complete asset set. A Windows (or Linux) failure at release time now means NO release is created
  at all, rather than a half-published one.

**Consequence:** both compile/link breaks AND runtime/logic breaks in Windows-only `mod tests` are
now caught at PR time — `ci.yml`'s Windows leg genuinely executes every test (#58), not just
compiles it (#56's interim state). It is still worth pulling interesting *logic* into a plain
(non-`cfg`-gated) module wherever possible (see `src/ntp_packet.rs`, added in #53) so it gets real
Linux-CI execution too, with zero dependency on the Windows leg at all.

## Getting a REAL local compile-check without the Npcap SDK

`rustup target list --installed` on this box already includes `x86_64-pc-windows-gnu` (distinct
from the MSVC target CI actually builds/links against, `x86_64-pc-windows-msvc`). `cargo check`
against the GNU target does **not** need the Npcap SDK / `LIB` env var (that's only needed to
**link**, i.e. `cargo build`, against the real `.lib` files — `cargo check` never links) and will
catch real type/borrow/API errors in `#[cfg(windows)]` code that a Linux-only check silently skips:

```bash
cargo check --target x86_64-pc-windows-gnu --features tray --bin dsync --bin dsync-tray
cargo check --target x86_64-pc-windows-gnu --tests --lib   # ALSO check mod tests, not just bins
cargo clippy --target x86_64-pc-windows-gnu --features tray --bin dsync --bin dsync-tray -- -A dead_code
```

**The `--tests --lib` line matters on its own** — the original recipe here only checked `--bin`
targets, which would NOT have caught #56's `pcap_ts_to_systemtime` break (that error lived entirely
inside a `#[cfg(test)] mod tests` block, invisible to a bins-only check). Always run BOTH lines when
touching a file this rule is scoped to: bins-only would have shipped v1.8.22's regression again even
with this exact local-check habit already in place.

It is NOT a substitute for the real MSVC build (different
target triple, and `pcap`/`windows-service`/`tray-icon`'s actual linking is still unverified) — but
it is free, fast, and catches the large majority of mistakes (wrong types, missing `?`, borrow
errors, wrong trait bounds) that would otherwise only surface after pushing and waiting for the
`build (windows-latest)` CI job.

## The tray (dsync#249)

The icon, its lock and its loop are `wstack-tray`'s (https://github.com/zbynekdrlik/wstack): a fault
of the icon itself is mended there, and here only the tag in `Cargo.toml` moves. CI runs the tray's
own tests in the Lint job (Linux) and in the Windows build job; a plain `cargo test --workspace`
leaves them out, because the bin needs `--features tray`.

A crash at the first wait of any thread (`0xc0000005`, `vertdll!WaitOnAddress` in `cdb`) is an import
library, not our code: `windows_x86_64_msvc` 0.24 binds `WaitOnAddress` to `vertdll.dll`, and which
library wins depends on the order of linking. CI refuses a program that imports it.

## Windows warnings vs Windows clippy (dsync#210, v1.35.15)

- `cargo check --target x86_64-pc-windows-gnu --all-targets` is warning-free since 1.35.15. Keep
  it so: an import used only by `#[cfg(unix)]` code gets the same `#[cfg(unix)]` (`main.rs`'s
  `std::fs::File`), never an `#[allow]`.
- CI's Lint job runs clippy on Linux only. `cargo clippy --target x86_64-pc-windows-gnu -- -D
  warnings -A dead_code` still reports 10 pre-existing lints in `src/net_winsock.rs` (e.g.
  `type_complexity`). They are not gated today; do not read them as a regression of your change.
