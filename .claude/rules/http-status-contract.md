---
paths:
  - "src/http_status.rs"
  - "src/rig_contract.rs"
  - "src/rig_contract/**"
  - "src/sync_loop.rs"
---

# The :8898 HTTP server and dcontroller's rig-service contract (#233)

- **Two surfaces on one port.** `/status`, `/` and every non-`/api/` path answer the pipe's
  bytes (`SyncStatus::to_json_bytes`); camera-box's gate and the tray read them, so never change
  them. `/api/*` is dcontroller's contract (`src/rig_contract.rs`): `GET /api/status` = the same
  JSON + `app`, `run_id`, `health`, `problems`, `contract`, `machine`, `state`, `switchable`;
  `PUT /api/state` 400; every other `/api/` path 404 (dsync has no settings on the Map).
- **Nothing contract-related runs on the sync loop.** The envelope, the health judgement, the
  identity file read and the interface list run on the `http-status-conn` thread per request. The controller's own look
  at this PC's networks (#243) lists them on a short `rig-nets` thread.
  The status lock is held only for the snapshot clone.
- **`health` is dsync's own judgement**, from fields dsync already decides (`clock_alarm`,
  `is_locked`, `ntp_failed`, …) plus the loop heartbeat (`LoopHeartbeat::age_once_beaten`,
  shared through `sync_loop::run_with_heartbeat`). A frozen snapshot must never read `ok`: a
  stopped loop (> 3 s) or one not started 120 s after the daemon is `bad`.
- **A contract-only config key is kept RAW** (`Config.machine: Option<serde_json::Value>`) and
  parsed per request: a typed field would make a malformed block fail the whole config (the #116
  last-good path) for a field the clock does not need. A bad block is a `warn` problem instead.
- **Never derive the machine name from the hostname.** Precedence: `/etc/mediabox/machine.json`
  (an unreadable one is a problem, not "no file"), then `machine` in `config.json`, else `null`.
- **Read the request head with ONE deadline** (`read_request_head`, 2 s total): a per-read
  timeout let a client dripping bytes hold one of the 32 connection slots for ~30 min. A split
  request line must still route (a test sends it in two packets).
- **`/api/status.rtc` (#237) is read per request on the HTTP thread** (`rtc_sync::status_view`:
  one `/proc` scan for another time service + one sysfs read of
  `/sys/class/rtc/rtc0/since_epoch`). `ContractSource.rtc` only says the box has an RTC (decided
  at start); the loop never touches it. No RTC (no rtc0, Windows) = the field is absent. It never
  changes `health`. A test cannot assume the keeper: a CI runner may run chronyd.
