---
paths:
  - "crates/dsync-ptp/src/ptp_rejoin.rs"
  - "src/controller/ptp_liveness.rs"
  - "src/controller/ptp_liveness/tests.rs"
  - "src/controller/date_sync/rejoin_tests.rs"
  - "crates/dsync-ptp/src/net_linux.rs"
  - "crates/dsync-ptp/src/net/igmp_report.rs"
  - "src/net_pcap.rs"
  - "crates/dsync-ptp/src/net_pcap.rs"
  - "crates/dsync-ptp/src/recv_errors.rs"
  - "src/net_winsock.rs"
  - "src/traits.rs"
  - "src/startup_open.rs"
  - "src/main.rs"
  - "src/service/ptp_join.rs"
---

# PTP liveness: the re-join and the honest `/status` while PTP is stale (dsync#112)

## The failure it fixes

A running node kept `mode=LOCK is_locked=true` for hours or days with ZERO PTP frames on the wire
(dev1, imag; strih-lx on 29.9.2026 after a USB NIC re-plug). Two separate causes:

- **The lock state is only changed by a sample window.** `apply_self_tuning_servo` (the only
  writer of `is_locked`) runs when a PTP window closes, so with no packet nothing ever cleared it.
  The offline edge wrote `mode = "NTP-only"` once, and the next 10 s `tick_status` wrote LOCK back.
- **The receive path was opened once.** Linux joined 224.0.1.129 on the interface resolved at
  startup; a NIC that comes back under the SAME name and IP but as a new netdev (USB replug, new
  ifindex) has lost that membership, and the socket stays bound but deaf. Windows kept a dead
  pcap handle after a NIC swap (`ERROR_DEVICE_REMOVED`).

A service restart cured both, but on the fleet's NTP master a restart re-derives the fleet date
offset `D` from its own NTP-stepped wall: 29.9.2026, −19.8 ms, every box stepped.

## The contract

- **One join before PTP is stale (#260, v2.0.4):** an unpinned Linux node that has heard no allowed
  PTP since its start looks every 5 s whether the default card changed and joins that address
  (`maybe_take_late_card`, `rejoin_at`). The schedule below runs beside it unchanged.

- **One definition of stale:** `PtpController::ptp_stale_at` = no ALLOWED PTP packet for more
  than `PTP_TIMEOUT_SECS` (10 s). An allowed PTP packet is a **time message** — `ptp::is_time_message`,
  a whole PTPv1 header whose control is Sync or Follow_Up (the grandmaster's time) — from a source
  `gm_allowlist` allows. That ONE predicate gates, in one block of `process_loop_iteration`, PTP
  liveness (`note_allowed_ptp_packet`), the grandmaster's source IP (`gm_source_ip`) and the
  dropped-foreign-GM count reset; and it gates every backend's home-address write. A runt, another
  follower's Delay_Req (with the default empty allowlist every source is allowed; every PTPv1
  follower multicasts Delay_Req to 319) or any stray datagram never counts, never poses as the
  grandmaster and never moves the home. The offline edge, the clock alarm (`sample_clock_health`),
  the re-join and `/status` all use this staleness. Do not add a second threshold;
  `ptp_rejoin::REJOIN_AFTER` is pinned to it by a `const _: () = assert!(..)`.
- **While stale `/status` says so:** `is_locked=false`, `mode="NTP-only"` (the offline edge's own
  name; the tray's orange "PTP offline"; the 31900 reply's mode 5; every camera-box gate reads a
  non-LOCK/NANO mode as degraded), `settled=false`. `offset_ns` keeps the last value, flagged by
  `last_ptp_rx_age_s`. The INTERNAL servo lock (`self.is_locked`, the rate servo's lock with its
  gradual unlock; the learned frequency is held) is deliberately NOT cleared: when the packets
  return the node publishes that lock again at once, as the decided design says ("LOCK returns
  with the packets"), and the phase lock re-engages on its next window. **Amended by #146 (v1.23)
  under the phase lock:** the published LOCK is DSYX [41]'s phase gate (`crates/dsync-ptp/src/lock_gate.rs`), and the
  offline edge clears it, so after the outage it returns once the re-engaged phase lock has |e| ≤
  50 µs for 3 windows (a Realigned re-engagement starts at e = 0: ~1.5 s). Under `"legacy"` the
  published LOCK is still the servo's lock and returns with the packets.
- **The re-join (`PtpNetwork::rejoin`) re-opens ONLY the receive path.** No clock call, no servo or
  measurement reset (`reset_ptp_measurement_after_step` is for clock steps), no date-offset change.
  `controller/date_sync/rejoin_tests.rs` pins it on a master in daily AND micro mode: loss → re-join
  → re-acquire keeps `D` and `date_offset_seq`; the only step is the master's own Join back onto
  the fleet line (`realign_master_to_fleet`).
- **The schedule is pure** (`ptp_rejoin::RejoinSchedule`): the first attempt when the silence
  reaches 10 s, then 30 / 60 / 120 / 300 s from the previous attempt (the last repeats), from
  scratch after the next allowed packet (`note_allowed_ptp_packet` resets it). It runs at the top
  of `process_loop_iteration`, BEFORE `recv_packet`: a dead Npcap handle errors every receive, and
  the `?` would otherwise return before the re-join.
- **Every backend implements `rejoin`** (the trait method has no default on purpose): select the
  interface NOW (a selection failure keeps the old path), close the old sockets / capture FIRST
  (the old membership may belong to a dead netdev, and two pairs are never open at once; the old
  one was deaf anyway, a re-join only runs while stale), then open again through the SAME code as
  startup (`open_pair` on Linux, `open_ptp_capture` on Npcap — never a second, diverging copy). An
  open failure leaves no path (`recv_packet` → `Ok(None)`) until the next attempt. `changed`
  compares with the LAST SUCCESSFUL join, kept through a failed attempt.
- **Which interface: the home address first (review round 1).** `net::get_default_interface`
  returns the first bindable IPv4 in the kernel's listing order (≈ ifindex). A re-plugged USB NIC
  comes back as a new netdev with a new, HIGHER ifindex and often a new name (strih-lx:
  `enx6c1ff766154b` → `enx002427159965`, same 10.77.9.202), so on a box that also has tailscale0,
  wg0, docker0 or bridges (dev1) the resolver answers one of those and every re-join "succeeds"
  there. So each backend keeps a **home address** — the address of a join that received a TIME MESSAGE
  (never the startup address by itself, #230: alex-nb started on the Wi-Fi before the Dante NIC's
  lease and every re-join went back there; no home yet = the resolver / name fallback) (`ptp::is_time_message`, updated in `recv_packet`) — and a
  re-join first joins the interface
  that carries it now (`net::interface_with_ip` on Linux/Winsock; on Npcap `device_with_ip`, after
  the issue-1073 trusted-subnet rule and before the name fallback — the pure order is
  `net::choose_capture_device`, one `select_ptp_device(hint, allowlist, home)` serves startup
  (`home = None`) and re-join). Only when no interface carries it (a DHCP move) does it fall back
  to the startup resolver. Only a TIME MESSAGE moves the home (review round 2): the Linux/Winsock
  sockets bind INADDR_ANY:319/320, so a runt or a Delay_Req can reach a fallback join (tailscale0
  while the NIC is unplugged), and making that the home would pin every later re-join there. On
  Npcap the device is selected BEFORE the old capture is dropped.
- **A pinned interface (#131) replaces the whole choice above.** With `system.interface` set, a
  re-join joins only that NIC (its CURRENT IPv4, so a DHCP move on it is followed) and returns
  `net::PinnedInterfaceUnavailable` before closing anything when it is missing / has no IPv4;
  the controller names it in the alarm and retries every 5 s. The limits below apply only to an
  UNPINNED node — pinning is their fix (see `multi-homed-interface-selection.md`).
  A pinned LIST (#212) stays on the joined port only while the TRUSTED grandmaster flows there
  (#215, v1.35.17): `rejoin(trusted: TrustedPtp)` — the CALLER judges, since it owns the
  `gm_allowlist` and the staleness. `maybe_rejoin_ptp` (runs only while stale = no ALLOWED time
  message for 10 s) passes `Silent` → `MoveOn`; the #191 link-local leave (runs only while not
  stale) passes `Flowing` → `Stay`; the follower's stale re-join passes `Silent`. The backends
  keep no time-message clock of their own any more (the 1.35.16 `last_time_message` counted a
  foreign grandmaster too, so a listed port carrying one held every stale re-join there). With an
  EMPTY allowlist every source is trusted, so this is the 1.35.16 behaviour, except in the first
  10 s after start (not stale yet, nothing heard: a link-local leave then stays, 1.35.16 moved
  on) and for a time message the controller drops for another reason (it no longer holds the
  port). A new caller of
  `rejoin` must say which of the two it is; a mock test asserts the argument
  (`counting_network` / `dhcp_network` in `controller/ptp_liveness/tests.rs`).
- **A failing Npcap read is reported and retried by `recv_errors::RecvErrorGate` (#161,
  v1.28.1).** A vanished adapter (iem-snv NIC driver swap) fails every read at once, and both
  receive loops poll every 1 ms: 2881 WARN lines a minute before. Now one WARN on the transition,
  a count every 10 s, an INFO on recovery; reads back off 10 ms doubling to 1 s (a returned
  adapter is read within 1 s); a re-join installs a fresh gate. `recv_packet` returns `Ok(None)`
  for a failed read, so the callers (`[FOLLOWER] receive failed`, the service's `Error in loop:`)
  never repeat it. Any new capture backend reads through the same gate.
- **Known limits on Linux (unpinned only), one root: the Linux backend does not know the
  trusted grandmaster.**
  - A DHCP move to a new address on a multi-interface box still falls back to the listing-ordered
    resolver, like a restart does.
  - The backend moves the home on a time message BEFORE the controller's `gm_allowlist` check. On
    a dual-homed box with a restricting allowlist whose OTHER NIC carries a foreign PTPv1
    grandmaster, a re-join that falls back to that NIC (the home NIC unplugged at that moment)
    makes it the home, and later re-joins stay there (the controller drops its packets: stale;
    a restart recovers). Npcap is not affected: its trusted-subnet rule always wins.
  - Both go away once the Linux backend chooses by the trusted grandmaster (the Windows
    issue-1073 rule), which needs the allowlist-filtered grandmaster in the backend. #215 took
    the CALLER-judges route for the list's Stay/MoveOn (`TrustedPtp`); the unpinned home address
    still moves on any time message.

## The membership refresh while PTP flows (#235, v1.35.26)

- A host sends an unsolicited IGMP report only at the join. Without a querier on the path, a
  snooping switch ages the membership in 260 s and the flow stops: a loss every ~4 min 11-21 s
  (mediabox-besiedka-snv VLAN 70; strih-pp in #226 was the same shape on the wrong leg).
- `PtpNetwork::refresh_membership` (no default, every backend): drop the group on EVERY socket
  of the join, then add it on each (`net::refresh_group`). Dropping one of two sockets leaves the
  kernel's per-interface count above 0 and no report goes out. Npcap: its one IGMP socket.
  Winsock: `IP_DROP_MEMBERSHIP` / `IP_ADD_MEMBERSHIP`.
- `ptp_rejoin::MembershipRefresh`: every `MEMBERSHIP_REFRESH_EVERY` (60 s, a const assert
  keeps it ≤ a quarter of 260 s) while NOT stale. A re-join counts as one (`note_join`). The
  controller (`maybe_refresh_membership`, every loop iteration after the re-join) and the
  follower thread both run it. A failure is a WARN and is tried again after
  `MEMBERSHIP_RETRY_AFTER` (5 s): its drop may have worked and its join not, so the group may be
  dropped. The follower's look is the seam `follower::maintain_membership`.
- **The cost:** each refresh is a LEAVE then a JOIN. A snooping switch with fast-leave may prune
  the port between the two, so a Sync can be lost about once a minute (not measured on a real
  switch). That is far cheaper than the 10 s outage every 260 s.
- **Limit:** another socket on the same host and interface holding the group keeps it joined
  through the drop, so the kernel sends no report (since v1.35.29 we send it: last section). The service on `eno1` and dlisten on `eno1.70` are
  separate interfaces. The real fix is a querier on the switch path.
- Test: `net::tests::a_refresh_leaves_every_socket_joined_and_receiving_235` on real multicast
  sockets on `lo` (a second plain join fails = still a member; a datagram to the group arrives).

## Is `D` re-derived at re-lock? (the finding, 29.9.2026)

No, not in-process. `PhaseLockCore::on_window` anchors `D` only while the anchor is `None`
(`AnchorEvent::Anchored`, the first lock). An outage disengages the core and keeps the anchor; a
re-engagement more than 1 ms off is `Realigned` (only the node's own anchor moves, the fleet `D`
and `seq` are untouched, the master steps its own wall back). Only a time-base change — a new GM
UUID or sync source, or a > 1 s jump (`DISCONTINUITY_NS`, a GM reboot) — rebases the fleet `D` by
the observed base shift, with no wall step. The fleet date moves on a RESTART, which is why the
re-join exists.

## Testing the re-join

- The Linux backend's tests use REAL non-blocking UDP sockets through a scripted
  `PtpSocketFactory`. 319/320 need root, so each fake socket binds an ephemeral port on its OWN
  loopback address, taken from ONE process-wide counter (`127.0.x.y`; tests run in parallel
  threads): with one shared `127.0.0.1` the kernel may hand a new socket the port an old one just
  released, and a "the old address is free" probe flakes. "Closed first" is checked at the moment
  each new socket opens (`free_at_open`), not afterwards.
- Controller tests cannot move an `Instant` forward, so a "went quiet N s ago" state is made by
  re-writing the receive history IN TIME ORDER (a fresh `RxWindow`, then one packet N s ago —
  `went_quiet`), never by recording a backdated packet after a current one: the window would count
  the current one and report a rate while stale.
- The controller glue and the Windows backends compile only on CI: the RED push is the first
  compile. Check the RED run fails exactly the expected tests before writing GREEN.

## dsync#206 (v1.35.12) — a failed FIRST open starts the loop without a path

At boot mbc-snv's Npcap listed only `NPF_Loopback`. The unpinned startup's `?` ended
`run_sync_loop` for good, while the process (HTTP, IPC) stayed up and served a stale `/status`.
- `startup_open::open_unpinned` hands back the backend UNOPENED (`UdpPtpNetwork::unopened` /
  `NpcapPtpNetwork::unopened`: the state a failed re-join leaves) and the reason. The loop runs:
  NTP-only once stale, and the 31900 server answers. The #112 re-join opens the path on its
  unpinned schedule through the same selection code.
- `PtpController::note_ptp_not_open` puts the reason in `ClockHealth.interface_problem` (after a
  pinned reason) via `ptp_liveness.not_open`, and sets `/status.ptp_interface` to null until a join.
  It never switches to the pinned 5 s cadence.
- A pinned startup still waits in `pinned_wait` (its open failures were already retried).
- Any NEW startup `?` between the logger and the sync loop is the same class of bug. Ask: can it
  fail for a boot race? If so, degrade and let a running loop retry.

## A second program in the group holds the kernel's IGMP report back (#235, v1.35.29)

The kernel keeps one membership per interface and group with a user COUNT, and reports only when
it goes 0 to 1. With another holder on the interface (an app's in-process follower beside the
service) our leave + join, in the 60 s refresh AND in the re-join, sends nothing: without a querier
the switch ages the port out after 260 s and no re-join brings PTP back (besiedka 22.12.2026:
8 min 40 s without PTP). So `net::report_membership` (`net/igmp_report.rs`) sends the IGMPv3 report
itself after every join, refresh and re-join, on all three receive paths.

- It needs a raw socket (root / administrator). The service has it; an unprivileged app goes on
  without (one INFO line). Any other failure (a firewall that drops the send answers EPERM, the
  same kind as the missing right) is one WARN per streak and never fails the refresh: its 5 s retry
  would leave and join 12 times as often. One privileged reporter per interface serves every program on it. Two
  unprivileged followers with no service there still defeat each other.
- Always IGMPv3, the kernel's default without a querier. With a v2 querier the queries refresh the
  port anyway; a v2-only snooping switch without a querier is not covered.
- A third socket's source filter cannot force a report: the interface filter is the union of all
  holders, so nothing changes.
- Proof without a switch: `sudo unshare -n`, a veth pair, `AF_PACKET` on the far end, a second
  socket holding the group. dev1 has no right to a namespace; companion has.

