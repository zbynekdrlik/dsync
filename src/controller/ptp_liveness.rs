//! dsync#112 — the controller's PTP liveness: the re-join of the PTP multicast group while no
//! allowed PTP packet comes, and what `/status` says meanwhile.
//!
//! A node used to keep `mode=LOCK is_locked=true` for days with zero PTP frames on the wire: the
//! servo's lock state only changes when a sample window closes, so with no packet it never
//! changed, and the capture was opened once at startup. Now:
//!
//! - "stale" has ONE definition, `ptp_stale_at` (no allowed PTP packet for more than
//!   `PTP_TIMEOUT_SECS`), shared by the offline edge, the clock alarm, the re-join and
//!   `/status`. An allowed PTP packet is a Sync or a Follow_Up (the grandmaster's time) from a
//!   source the `gm_allowlist` allows; a runt or another follower's Delay_Req is not;
//! - while stale, `/status` reports `is_locked=false` and `mode="NTP-only"`, keeps the last
//!   offset, and says how old it is (`last_ptp_rx_age_s`);
//! - the loop re-joins on the pure schedule of `crate::ptp_rejoin` through
//!   `PtpNetwork::rejoin`, which re-opens ONLY the receive path: no clock, servo or date state is
//!   touched, so the fleet date offset survives a loss (a restart would re-derive it).
//!
//! A child module of `controller` so it reaches the controller's private state without growing
//! that file; its state is the one `ptp_liveness` field.

use super::*;
use crate::ptp_rejoin::{rejoin_delay, RejoinSchedule, RejoinStatus, RxWindow};
use std::net::Ipv4Addr;

/// `/status.mode` while PTP is stale (no allowed packet for `PTP_TIMEOUT_SECS`), whatever the servo
/// last reached: the name the offline edge always wrote, which the tray shows as its orange
/// "PTP offline" state and every camera-box gate reads as not locked.
pub(super) const PTP_STALE_MODE: &str = "NTP-only";

// The first PTP re-join comes at the same staleness the alarm and /status use.
const _: () = assert!(crate::ptp_rejoin::REJOIN_AFTER.as_secs() == PTP_TIMEOUT_SECS);

/// All PTP-liveness state of one controller.
#[derive(Default)]
pub(super) struct PtpLiveness {
    /// When the next re-join of the current silence is due.
    pub(super) schedule: RejoinSchedule,
    /// dsync#235: when the PTP group membership is re-sent while PTP flows.
    pub(super) membership: crate::ptp_rejoin::MembershipRefresh,
    /// Allowed PTP packets of the last 10 s (`ptp_rx_pps`, `last_ptp_rx_age_s`).
    pub(super) rx: RxWindow,
    /// `/status.rejoin`.
    pub(super) rejoin: RejoinStatus,
    /// dsync#131: the last re-join found the PINNED interface unusable (missing, or no IPv4):
    /// the clock alarm's reason naming the NIC, cleared by a successful re-join or an allowed
    /// packet. While it is set the re-join is retried every [`PINNED_WAIT_RETRY`].
    pub(super) interface_problem: Option<String>,
    /// dsync#131: the pinned interface (`main`'s `set_ptp_interface`); `None` = not pinned.
    /// Any re-join failure of a pinned node is a fault of THAT interface: named, retried fast.
    pub(super) pinned: Option<String>,
    /// dsync#191: the address PTP is joined on now (the startup join, then every re-join).
    pub(super) joined_ip: Option<Ipv4Addr>,
    /// dsync#212: the LISTED name PTP is joined on now (`RejoinOutcome::pinned_name`); the #191
    /// link-local look asks about this NIC, never about the whole list.
    pub(super) joined_name: Option<String>,
    /// dsync#191: the last look at a pinned NIC joined on a link-local address.
    pub(super) last_link_local_look: Option<Instant>,
    /// dsync#191: how the pinned NIC is looked at; `None` = the OS (`net::pinned_interface`).
    /// A test sets its own so it never depends on the host's NICs.
    pub(super) pinned_lookup: Option<fn(&str) -> crate::net::PinnedLookup>,
    /// dsync#206: the startup could not open the receive path (an unpinned box whose Npcap
    /// device list lagged the adapters at boot): the clock alarm's reason naming why, refreshed
    /// by every failed re-join, cleared by a successful one or an allowed packet. The schedule
    /// stays the unpinned #112 backoff.
    pub(super) not_open: Option<String>,
    /// dsync#226: the joined address and its prefix (looked up once per join); `None` until
    /// joined, or when the OS did not list the address.
    pub(super) joined_subnet: Option<crate::net::JoinedSubnet>,
    /// dsync#226: how the joined address's prefix is looked up; `None` = the OS
    /// (`net::ipv4_prefix_of`). A test sets its own.
    pub(super) prefix_lookup: Option<fn(Ipv4Addr) -> Option<u8>>,
    /// dsync#226: the WARN edge / minute repeat / INFO clear of an off-subnet grandmaster.
    pub(super) gm_subnet: crate::net::GmSubnetGuard,
    /// dsync#239: the last look for a NIC on the grandmaster's subnet (unpinned, off-subnet).
    pub(super) gm_follow_look: Option<Instant>,
    /// dsync#239: the address moved to and when, until a time message is heard there.
    pub(super) gm_follow_pending: Option<(Ipv4Addr, Instant)>,
    /// dsync#239: addresses a move heard nothing on (PTP went stale first), each with when it
    /// may be tried again and how often it failed: a deaf NIC would otherwise cost a 10 s outage
    /// every 30 s; a NIC that was only settling (boot, a grandmaster failover) is tried again.
    pub(super) gm_follow_refused: Vec<RefusedNic>,
    /// dsync#239: the grandmaster address the "no NIC on its subnet" WARN was given for.
    pub(super) gm_follow_none_warned: Option<Ipv4Addr>,
    /// dsync#239: how the local addresses are listed; `None` = the OS
    /// (`net::local_ipv4_nets`). A test sets its own.
    pub(super) nets_lookup: Option<NetsLookup>,
    /// dsync#243: the last look at which rig networks this PC has (an unpinned node), and the
    /// address joined then.
    pub(super) choice_look: Option<(Instant, Ipv4Addr)>,
    /// dsync#243: the listing that runs now, on its own thread.
    pub(super) choice_rx: Option<std::sync::mpsc::Receiver<Vec<(Ipv4Addr, u8)>>>,
    /// dsync#243: the WARN about a listing that does not end was given for this one.
    pub(super) choice_slow_warned: bool,
    /// dsync#243: the alternatives published last (`/status.ptp_interface_alternatives`).
    pub(super) alternatives: Vec<Ipv4Addr>,
    /// dsync#243: how the rig addresses are listed (no container, VPN or link-local one); `None`
    /// = the OS (`rig_contract::local_rig_nets`). A test sets its own.
    pub(super) rig_nets_lookup: Option<NetsLookup>,
    /// dsync#260: the last look for the card of an unpinned node that never heard PTP, and the
    /// address the start-up choice took then.
    pub(super) late_card_look: Option<(Instant, Option<Ipv4Addr>)>,
    /// dsync#260: the start-up choice now; `None` = the OS (`net::default_interface`). A test
    /// sets its own.
    pub(super) default_card_lookup: Option<fn() -> Option<Ipv4Addr>>,
}

/// dsync#239 — a NIC a move heard nothing on: not tried again before `until`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RefusedNic {
    pub ip: Ipv4Addr,
    pub until: Instant,
    pub failures: u32,
}

/// dsync#239 — the first wait before a deaf NIC is tried again, doubled per failure up to
/// [`GM_FOLLOW_REFUSE_MAX`].
pub(super) const GM_FOLLOW_REFUSE_FIRST: Duration = Duration::from_secs(600);
pub(super) const GM_FOLLOW_REFUSE_MAX: Duration = Duration::from_secs(7200);

/// dsync#239 — the wait after the `failures`-th deaf move (1-based).
pub(super) fn refuse_for(failures: u32) -> Duration {
    let doubled = GM_FOLLOW_REFUSE_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(8));
    doubled.min(GM_FOLLOW_REFUSE_MAX)
}

/// dsync#239 — how the local IPv4 addresses and their prefixes are listed.
pub(super) type NetsLookup = fn() -> Vec<(Ipv4Addr, u8)>;

/// dsync#239 — while an unpinned node's grandmaster is off the joined NIC's subnet, look for a
/// NIC on its subnet at most this often (an OS interface listing, and a re-join when found).
pub(super) const GM_FOLLOW_LOOK_EVERY: Duration = Duration::from_secs(30);

/// dsync#260: the address of the card the start-up choice takes now. Not on Windows: its service
/// never waited for the network, and its choice also goes by the `gm_allowlist`.
fn default_card() -> Option<Ipv4Addr> {
    #[cfg(windows)]
    return None;
    #[cfg(not(windows))]
    crate::net::default_interface().map(|(_, ip)| ip)
}

/// dsync#206: the clock alarm's reason while the receive path has not opened since the start.
fn not_open_reason(why: &str) -> String {
    format!("the PTP receive path is not open (it could not be opened since the start): {why}")
}

/// dsync#131 — while the pinned interface stays unusable, a fast look's two lines are WARN on
/// a changed reason and every this many looks (5 min at [`PINNED_WAIT_RETRY`]), DEBUG between.
/// The first failure is a normal scheduled attempt (WARN). The clock alarm keeps its own cadence.
pub(super) const PINNED_WAIT_LOG_EVERY: u32 = 60;

/// dsync#131 — the level of a fast look's two lines (the announce and the failure) while a
/// pinned NIC stays unusable: WARN when the reason changed and on every
/// [`PINNED_WAIT_LOG_EVERY`]th attempt, DEBUG between.
pub(super) fn pinned_wait_log_level(attempt: u32, changed: bool) -> log::Level {
    if changed || attempt % PINNED_WAIT_LOG_EVERY == 0 {
        log::Level::Warn
    } else {
        log::Level::Debug
    }
}

/// dsync#131 — while the pinned interface is unusable, look again this often (a cheap
/// interface lookup, nothing is opened): a NIC that comes back is joined within seconds, not at
/// the 30..300 s backoff of a re-join that did open something.
pub(super) const PINNED_WAIT_RETRY: Duration = Duration::from_secs(5);

impl<C, N, S> PtpController<C, N, S>
where
    C: SystemClock,
    N: PtpNetwork,
    S: NtpSource,
{
    /// No allowed PTP packet for more than `PTP_TIMEOUT_SECS` at `now`: PTP is stale. Before the
    /// first packet the silence counts from the start.
    pub(super) fn ptp_stale_at(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_ptp_packet) > Duration::from_secs(PTP_TIMEOUT_SECS)
    }

    /// Check PTP status and handle offline mode: the offline edge (PTP stale) and the online edge
    /// (the next allowed packet), every loop iteration.
    pub(super) fn check_ptp_status(&mut self) {
        // dsync#129: a followed fallback source is a time source too (with the feature off this
        // is exactly `ptp_stale_at`).
        if self.time_source_stale_at(Instant::now()) {
            if !self.ptp_offline {
                self.ptp_offline = true;
                // #112: the servo keeps its lock state through the outage (the learned frequency
                // is held), but nothing PTP-derived is live any more: /status says so.
                if self.rate.is_locked || self.rate.in_nano_mode {
                    info!(
                        "[PTP] === UNLOCKED === (no PTP packets for {}s) -- /status reports {} \
                         until they return",
                        PTP_TIMEOUT_SECS, PTP_STALE_MODE
                    );
                }
                if !self.ptp_offline_logged {
                    // camera-box issue 1073: if packets ARE arriving but are being
                    // dropped by the allowlist, the grandmaster is not offline —
                    // it is present and blocked by (a likely mis-set) config. Say
                    // so, instead of the misleading "masters may be offline".
                    if self.gm_dropped_since_accepted > 0 {
                        warn!(
                            "[PTP] No ALLOWED packets for {}s, but {} packet(s) from \
                             non-allowlisted source(s) were dropped — the grandmaster may be \
                             present but blocked by config.gm_allowlist; verify the allowlist",
                            PTP_TIMEOUT_SECS, self.gm_dropped_since_accepted
                        );
                    } else {
                        warn!(
                            "[PTP] No packets received for {}s - PTP masters may be offline",
                            PTP_TIMEOUT_SECS
                        );
                    }
                    info!("[PTP] Continuing with NTP-only time sync");
                    self.ptp_offline_logged = true;
                }
                // #117: drop every pre-outage measurement and hold the phase lock's learned
                // frequency through the free-run (a no-op under the legacy discipline).
                self.on_ptp_offline_edge();
                // Update status to reflect offline state
                if let Ok(mut status) = self.status_shared.write() {
                    status.settled = false;
                    status.is_locked = false;
                    status.mode = PTP_STALE_MODE.to_string();
                }
            }
        } else if self.ptp_offline {
            // PTP came back online
            self.ptp_offline = false;
            self.ptp_offline_logged = false;
            if self.fallback_following_live(Instant::now()) {
                // dsync#129: not a PTP return; the `[PTP]` lines stay PTP's own.
                info!("[FALLBACK] time from the fallback source -- sync resumed (no PTP leader)");
            } else {
                info!("[PTP] Packets received - PTP sync resumed");
                if self.rate.is_locked || self.rate.in_nano_mode {
                    info!("[PTP] === LOCKED === (PTP packets back; the servo held its lock through the outage)");
                }
            }
        }
    }

    /// An allowed PTP packet (a Sync or a Follow_Up from a source the `gm_allowlist` allows)
    /// arrived at `now`: PTP is live, the packet is counted, and the next silence is re-joined
    /// from scratch.
    pub(super) fn note_allowed_ptp_packet(&mut self, now: Instant) {
        self.last_ptp_packet = now;
        self.ptp_liveness.rx.record(now);
        self.ptp_liveness.interface_problem = None;
        self.ptp_liveness.not_open = None;
        let attempts = self.ptp_liveness.schedule.reset();
        if attempts > 0 {
            info!(
                "[NET] PTP packets are back after {} re-join attempt(s)",
                attempts
            );
        }
    }

    /// dsync#235 — every loop iteration: re-send the PTP group membership on its period while PTP
    /// is live (no IGMP querier on the path = the switch forgets it after 260 s). A failure is a
    /// WARN and is tried again after [`crate::ptp_rejoin::MEMBERSHIP_RETRY_AFTER`] (a failed
    /// join may have left the group dropped); it never touches the clock.
    pub(super) fn maybe_refresh_membership(&mut self, now: Instant) {
        let stale = self.ptp_stale_at(now);
        if !self.ptp_liveness.membership.due(now, stale) {
            return;
        }
        match self.network.refresh_membership() {
            Ok(()) => {
                if self.ptp_liveness.membership.succeeded() {
                    info!("[NET] PTP group membership re-sent again");
                } else {
                    debug!("[NET] PTP group membership re-sent");
                }
            }
            Err(e) => {
                let retry = crate::ptp_rejoin::MEMBERSHIP_RETRY_AFTER.as_secs();
                if self.ptp_liveness.membership.failed(now) {
                    warn!("[NET] re-sending the PTP group membership failed: {e:#} (tried again every {retry}s)");
                } else {
                    debug!("[NET] re-sending the PTP group membership failed again: {e:#}");
                }
            }
        }
    }

    /// Every loop iteration: re-join the PTP multicast group when PTP is stale and the schedule
    /// says so. An error is logged, published and retried on the schedule; it is never fatal.
    pub(super) fn maybe_rejoin_ptp(&mut self, now: Instant) {
        if !self.ptp_stale_at(now) {
            return;
        }
        // #131: a pinned interface that was unusable is looked at again every 5 s.
        let waiting_for_pin = self.ptp_liveness.interface_problem.is_some()
            && self
                .ptp_liveness
                .schedule
                .since_last_attempt(now)
                .is_some_and(|d| d >= PINNED_WAIT_RETRY);
        if !waiting_for_pin && !self.ptp_liveness.schedule.due(self.last_ptp_packet, now) {
            return;
        }
        let attempt = self.ptp_liveness.schedule.record_attempt(now);
        let announce = format!(
            "[NET] no PTP announce for {}s -- re-joining PTP multicast (attempt {})",
            now.saturating_duration_since(self.last_ptp_packet)
                .as_secs(),
            attempt
        );
        // #131: a pinned NIC that stays unusable is looked at every 5 s; its lines are logged
        // after the result, at `pinned_wait_log_level`. Every other attempt: as before 1.21.
        if !waiting_for_pin {
            warn!("{}", announce);
        }
        // Only the receive path is re-opened. The clock, the servos and the date offset are not
        // touched: a re-join must never do what a restart does to the fleet date.
        // dsync#215: stale = no ALLOWED time message for 10 s, so the trusted grandmaster is
        // silent on this join, whatever a foreign one still sends there.
        let result = self.network.rejoin(crate::traits::TrustedPtp::Silent);
        let epoch_s = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        match &result {
            Ok(outcome) => {
                if waiting_for_pin {
                    warn!("{}", announce);
                }
                self.note_rejoined(outcome, epoch_s);
                if let Some(problem) = self.ptp_liveness.interface_problem.take() {
                    info!("[NET] {} -- resolved, PTP joined on it again", problem);
                }
                // dsync#206: the path that did not open at start is open now.
                if let Some(problem) = self.ptp_liveness.not_open.take() {
                    info!("[NET] {} -- resolved, PTP joined", problem);
                }
            }
            Err(e) => {
                let text = format!("{e:#}");
                // #131: the pinned NIC is missing / has no IPv4 / does not open: the alarm names
                // it and it is looked at again in 5 s.
                let problem = match (
                    e.downcast_ref::<crate::net::PinnedInterfaceUnavailable>(),
                    &self.ptp_liveness.pinned,
                ) {
                    (Some(unavailable), _) => Some(unavailable.alarm_reason()),
                    (None, Some(name)) => {
                        Some(format!("PTP interface {name} could not be joined: {text}"))
                    }
                    (None, None) => None,
                };
                // dsync#206: still not open since the start: the alarm names the newest error.
                if self.ptp_liveness.not_open.is_some() {
                    self.ptp_liveness.not_open = Some(not_open_reason(&text));
                }
                let changed = problem != self.ptp_liveness.interface_problem;
                self.ptp_liveness.interface_problem = problem;
                let next_s = if self.ptp_liveness.interface_problem.is_some() {
                    PINNED_WAIT_RETRY.as_secs()
                } else {
                    rejoin_delay(attempt + 1).as_secs()
                };
                let level = if waiting_for_pin {
                    pinned_wait_log_level(attempt, changed)
                } else {
                    log::Level::Warn
                };
                if waiting_for_pin {
                    log::log!(level, "{}", announce);
                }
                log::log!(
                    level,
                    "[NET] PTP re-join attempt {} failed: {} -- next attempt in {}s",
                    attempt,
                    text,
                    next_s
                );
                self.ptp_liveness.rejoin.record(epoch_s, Err(text.as_str()));
            }
        }
        // Publish the attempt at once (a watchdog sees it without waiting for the 10 s tick).
        if let Ok(mut status) = self.status_shared.write() {
            status.rejoin = self.ptp_liveness.rejoin.clone();
        }
    }

    /// dsync#260 — every loop iteration, on an UNPINNED node that has heard no PTP since its
    /// start: look every [`PINNED_WAIT_RETRY`] which card the start-up choice would take now, and
    /// join that address when it is another one than at the last look (`rejoin_at`: a plain
    /// `rejoin` goes home, to the card where any grandmaster was heard, also a dropped one). dsync starts without waiting for
    /// the network, so a bridge can have its address before the Dante card. The first look only
    /// notes the choice. The #112 schedule counts it as an attempt; a node that heard PTP once has
    /// only that schedule.
    pub(super) fn maybe_take_late_card(&mut self, now: Instant) {
        let live = &mut self.ptp_liveness;
        if live.pinned.is_some() || live.rx.age_s(now).is_some() {
            return;
        }
        let last = live.late_card_look;
        if last.is_some_and(|(at, _)| now.saturating_duration_since(at) < PINNED_WAIT_RETRY) {
            return;
        }
        let look = live.default_card_lookup.unwrap_or(default_card);
        let card = look();
        live.late_card_look = Some((now, card));
        let Some((_, seen)) = last else {
            return;
        };
        let Some(ip) = card.filter(|_| card != seen) else {
            return;
        };
        info!("[NET] another network card has an address now ({ip}), and no PTP was heard yet -- re-joining");
        let epoch_s = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // One attempt of this silence: the #112 schedule does not open it again at once.
        self.ptp_liveness.schedule.record_attempt(now);
        match self.network.rejoin_at(ip) {
            Ok(outcome) => {
                self.ptp_liveness.not_open = None;
                self.note_rejoined(&outcome, epoch_s);
            }
            Err(e) => {
                let text = format!("{e:#}");
                warn!(
                    "[NET] joining PTP on {ip} failed: {text} -- next look in {}s",
                    PINNED_WAIT_RETRY.as_secs()
                );
                // Not taken: the next look finds it again.
                self.ptp_liveness.late_card_look = Some((now, seen));
                if self.ptp_liveness.not_open.is_some() {
                    self.ptp_liveness.not_open = Some(not_open_reason(&text));
                }
                self.ptp_liveness.rejoin.record(epoch_s, Err(text.as_str()));
                if let Ok(mut status) = self.status_shared.write() {
                    status.rejoin = self.ptp_liveness.rejoin.clone();
                }
            }
        }
    }

    /// A successful re-join (#112, #191): logged, recorded in `/status.rejoin`, the joined
    /// interface published, and the fallback socket joined again on it (#129).
    fn note_rejoined(&mut self, outcome: &crate::traits::RejoinOutcome, epoch_s: u64) {
        // dsync#235: the join just sent its own report.
        self.ptp_liveness.membership.note_join(Instant::now());
        info!(
            "[NET] PTP multicast re-joined on {} ({}){}",
            outcome.iface,
            outcome.ip,
            if outcome.changed {
                " -- another interface than before"
            } else {
                ""
            }
        );
        self.ptp_liveness.rejoin.record(epoch_s, Ok(outcome));
        self.ptp_liveness.joined_ip = Some(outcome.ip);
        self.ptp_liveness.joined_name = outcome.pinned_name.clone();
        self.note_joined_subnet(outcome.ip);
        if let Ok(mut status) = self.status_shared.write() {
            status.ptp_interface = Some(outcome.iface.clone());
            status.ptp_interface_ip = Some(outcome.ip.to_string());
            // dsync#212: the listed NIC it joined (the cable may have moved to another one).
            status.ptp_interface_name = outcome.pinned_name.clone();
            status.rejoin = self.ptp_liveness.rejoin.clone();
        }
        self.fallback_rejoin(outcome.ip);
    }

    /// dsync#191 — every loop iteration: a PINNED NIC joined on a link-local address (startup
    /// takes one after `PINNED_STARTUP_GRACE`, #131) is looked at every [`PINNED_WAIT_RETRY`]
    /// while PTP flows; once it carries a routable IPv4 (DHCP answered after the grace), PTP is
    /// re-joined on it through `PtpNetwork::rejoin` (the receive path only, #112). A segment
    /// without DHCP keeps its link-local address and is never re-joined. A stale PTP is
    /// `maybe_rejoin_ptp`'s.
    pub(super) fn maybe_leave_link_local(&mut self, now: Instant) {
        let (Some(spec), Some(ip)) = (
            self.ptp_liveness.pinned.clone(),
            self.ptp_liveness.joined_ip,
        ) else {
            return;
        };
        // dsync#212: of a pinned list, only the listed NIC PTP is joined on is looked at: a
        // routable address on ANOTHER listed port (a static one without carrier) is no reason to
        // leave the link-local NIC PTP flows on. The re-join stays on it (`net::rejoin_order`).
        let name = self.ptp_liveness.joined_name.clone().unwrap_or(spec);
        if !ip.is_link_local() || self.ptp_stale_at(now) {
            return;
        }
        if self
            .ptp_liveness
            .last_link_local_look
            .is_some_and(|t| now.saturating_duration_since(t) < PINNED_WAIT_RETRY)
        {
            return;
        }
        self.ptp_liveness.last_link_local_look = Some(now);
        let lookup = self
            .ptp_liveness
            .pinned_lookup
            .unwrap_or(crate::net::pinned_interface);
        let crate::net::PinnedLookup::Ready(routable) = lookup(&name) else {
            return;
        };
        info!(
            "[NET] pinned PTP interface {} now has {} (PTP is joined on the link-local {}) -- \
             re-joining on it",
            name, routable, ip
        );
        let epoch_s = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // dsync#215: not stale, so the trusted grandmaster still flows on this join.
        match self.network.rejoin(crate::traits::TrustedPtp::Flowing) {
            Ok(outcome) => self.note_rejoined(&outcome, epoch_s),
            Err(e) => {
                let text = format!("{e:#}");
                warn!(
                    "[NET] re-join on {} ({}) failed: {} -- PTP stays on {}, next look in {}s",
                    name,
                    routable,
                    text,
                    ip,
                    PINNED_WAIT_RETRY.as_secs()
                );
                self.ptp_liveness.rejoin.record(epoch_s, Err(text.as_str()));
            }
        }
    }

    /// dsync#226: look up the prefix of the address PTP just joined on.
    fn note_joined_subnet(&mut self, ip: Ipv4Addr) {
        let lookup = self
            .ptp_liveness
            .prefix_lookup
            .unwrap_or(crate::net::ipv4_prefix_of);
        self.ptp_liveness.joined_subnet =
            lookup(ip).map(|prefix| crate::net::JoinedSubnet { ip, prefix });
    }

    /// dsync#239 — every loop iteration: an UNPINNED node whose (allowed) grandmaster is not on
    /// the joined NIC's subnet re-joins PTP on the local NIC that is (layout A: the Dante VLAN
    /// adapter, not the untagged LAN the OS lists first). Never while PTP is stale (the #112
    /// re-join owns that), never on a pinned node (the pin decides, #131).
    pub(super) fn maybe_follow_gm_subnet(&mut self, now: Instant) {
        // A move is judged first: heard there = done; stale before = that NIC is deaf (the #112
        // re-join takes the old home back) and is never chosen again in this process.
        if let Some((target, at)) = self.ptp_liveness.gm_follow_pending {
            if self.last_ptp_packet > at {
                info!("[NET] PTP flows on {target} (the grandmaster's subnet)");
                self.ptp_liveness.gm_follow_pending = None;
                // A working NIC starts its next deaf episode at the first backoff again.
                self.ptp_liveness
                    .gm_follow_refused
                    .retain(|r| r.ip != target);
            } else if self.ptp_stale_at(now) {
                let refused = &mut self.ptp_liveness.gm_follow_refused;
                let failures = refused
                    .iter()
                    .find(|r| r.ip == target)
                    .map_or(1, |r| r.failures + 1);
                let wait = refuse_for(failures);
                refused.retain(|r| r.ip != target);
                refused.push(RefusedNic {
                    ip: target,
                    until: now + wait,
                    failures,
                });
                warn!(
                    "[NET] no PTP on {target} after moving there for the grandmaster's subnet \
                     (failure {failures}): not tried again for {} min (pin the NIC with \
                     system.interface if this repeats)",
                    wait.as_secs() / 60
                );
                self.ptp_liveness.gm_follow_pending = None;
                // The "no usable NIC" WARN may name this refusal next.
                self.ptp_liveness.gm_follow_none_warned = None;
            }
        }
        if self.ptp_liveness.pinned.is_some()
            || self.ptp_stale_at(now)
            || self.ptp_liveness.gm_follow_pending.is_some()
        {
            return;
        }
        let (Some(gm), Some(joined)) = (self.followed_gm_ip, self.ptp_liveness.joined_ip) else {
            return;
        };
        // Pure, no OS call: the joined NIC's own subnet (looked up once per join) holds the
        // grandmaster, the normal case on every iteration.
        if let Some(sub) = self.ptp_liveness.joined_subnet {
            if sub.prefix > 0 && crate::net::on_subnet(sub.ip, sub.prefix, gm) {
                return;
            }
        }
        if self
            .ptp_liveness
            .gm_follow_look
            .is_some_and(|at| now.saturating_duration_since(at) < GM_FOLLOW_LOOK_EVERY)
        {
            return;
        }
        self.ptp_liveness.gm_follow_look = Some(now);
        let refused: Vec<Ipv4Addr> = self
            .ptp_liveness
            .gm_follow_refused
            .iter()
            .filter(|r| now < r.until)
            .map(|r| r.ip)
            .collect();
        let nets: Vec<(Ipv4Addr, u8)> = self
            .ptp_liveness
            .nets_lookup
            .unwrap_or(crate::net::local_ipv4_nets)()
        .into_iter()
        .filter(|(ip, _)| !refused.contains(ip))
        .collect();
        // The listing knows a prefix the join did not: the joined NIC is on the grandmaster's
        // subnet, so there is nothing to move and nothing to warn about (dsync#243).
        if let Some(&(ip, prefix)) = nets.iter().find(|(ip, _)| *ip == joined) {
            if prefix > 0 && crate::net::on_subnet(ip, prefix, gm) {
                self.ptp_liveness.joined_subnet = Some(crate::net::JoinedSubnet { ip, prefix });
                return;
            }
        }
        let Some(target) = crate::net::nic_for_gm(gm, joined, &nets) else {
            // Once per grandmaster address: a node with no NIC on its subnet hears it by routing
            // or flooding only, which a pin cannot fix either.
            if self.ptp_liveness.gm_follow_none_warned != Some(gm) {
                warn!("[NET] the PTP grandmaster {gm} is not on the joined {joined}'s subnet, and no usable local NIC is (refused for now: {refused:?}): PTP reaches this node only by flooding");
                self.ptp_liveness.gm_follow_none_warned = Some(gm);
            }
            return;
        };
        info!(
            "[NET] the PTP grandmaster {gm} is on the subnet of {target}, not on the joined {joined}: \
             re-joining PTP there (no pinned interface; dsync#239)"
        );
        match self.network.rejoin_at(target) {
            Ok(outcome) => {
                let epoch_s = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                self.note_rejoined(&outcome, epoch_s);
                self.ptp_liveness.gm_follow_pending = Some((target, now));
                self.after_receive_path_moved();
            }
            Err(e) => warn!(
                "[NET] re-joining PTP on {target} (the grandmaster {gm}'s subnet) failed: {e:#} \
                 -- staying on {joined}, next look in {}s",
                GM_FOLLOW_LOOK_EVERY.as_secs()
            ),
        }
    }

    /// dsync#243 — every loop iteration: an UNPINNED node on a PC with more than one network
    /// reads PTP where the OS's listing order put it (songs-snv: the LAN, where the grandmaster
    /// also sends, not the Dante VLAN). It keeps running, but says so:
    /// `/status.ptp_interface_alternatives`, a contract warning, and a WARN per change. Looked at
    /// every [`GM_FOLLOW_LOOK_EVERY`] (a card may come up later), at once after a join. The OS
    /// listing runs on its own short thread, never on this loop; its answer is taken here.
    pub(super) fn note_interface_choice(&mut self, now: Instant) {
        let joined = match self.ptp_liveness.joined_ip {
            Some(ip) if self.ptp_liveness.pinned.is_none() => ip,
            _ => {
                self.ptp_liveness.choice_look = None;
                self.ptp_liveness.choice_rx = None;
                self.publish_alternatives(None, Vec::new());
                return;
            }
        };
        if let Some(rx) = self.ptp_liveness.choice_rx.as_ref() {
            match rx.try_recv() {
                Ok(nets) => {
                    self.ptp_liveness.choice_rx = None;
                    let others = self.interface_alternatives(joined, &nets);
                    self.publish_alternatives(Some(joined), others);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // A listing that hangs never leaves an answer about another card standing.
                    if let Some((at, ip)) = self.ptp_liveness.choice_look {
                        if ip != joined {
                            self.publish_alternatives(None, Vec::new());
                        }
                        if !self.ptp_liveness.choice_slow_warned
                            && now.saturating_duration_since(at) >= GM_FOLLOW_LOOK_EVERY
                        {
                            self.ptp_liveness.choice_slow_warned = true;
                            warn!(
                                "[NET] listing this PC's networks takes longer than {}s",
                                GM_FOLLOW_LOOK_EVERY.as_secs()
                            );
                        }
                    }
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.ptp_liveness.choice_rx = None;
                }
            }
        }
        if self.ptp_liveness.choice_look.is_some_and(|(at, ip)| {
            ip == joined && now.saturating_duration_since(at) < GM_FOLLOW_LOOK_EVERY
        }) {
            return;
        }
        self.ptp_liveness.choice_look = Some((now, joined));
        let list = self
            .ptp_liveness
            .rig_nets_lookup
            .unwrap_or(crate::rig_contract::local_rig_nets);
        let (tx, rx) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("rig-nets".into())
            .spawn(move || {
                // The receiver is gone when the interface was set meanwhile: nobody asks.
                let _ = tx.send(list());
            }) {
            Ok(_) => {
                self.ptp_liveness.choice_rx = Some(rx);
                self.ptp_liveness.choice_slow_warned = false;
            }
            Err(e) => warn!(
                "[NET] cannot list this PC's networks: {e} -- next look in {}s",
                GM_FOLLOW_LOOK_EVERY.as_secs()
            ),
        }
    }

    /// dsync#243 — what else than `joined` PTP could be read on (pure over `nets`). Nothing when
    /// every best match of the `gm_allowlist` is on the joined network: the operator chose it.
    fn interface_alternatives(&self, joined: Ipv4Addr, nets: &[(Ipv4Addr, u8)]) -> Vec<Ipv4Addr> {
        let home = nets
            .iter()
            .find(|(ip, _)| *ip == joined)
            .map(|&(ip, prefix)| crate::net::JoinedSubnet { ip, prefix })
            .or(self.ptp_liveness.joined_subnet)
            .unwrap_or(crate::net::JoinedSubnet {
                ip: joined,
                prefix: 32,
            });
        let others = crate::net::other_networks(home, nets);
        if others.is_empty() || self.gm_allowlist.is_unrestricted() {
            return others;
        }
        let candidates: Vec<(Ipv4Addr, Option<Ipv4Addr>)> = nets
            .iter()
            .map(|&(ip, prefix)| (ip, Some(crate::net::netmask_of(prefix))))
            .collect();
        let best = self.gm_allowlist.best_interface_matches(&candidates);
        let chosen = !best.is_empty()
            && best
                .iter()
                .all(|&i| crate::net::on_subnet(home.ip, home.prefix, nets[i].0));
        if chosen {
            Vec::new()
        } else {
            others
        }
    }

    /// Publish what [`Self::note_interface_choice`] found, with one WARN per change.
    fn publish_alternatives(&mut self, joined: Option<Ipv4Addr>, others: Vec<Ipv4Addr>) {
        if self.ptp_liveness.alternatives == others {
            return;
        }
        let names: Vec<String> = others.iter().map(Ipv4Addr::to_string).collect();
        if let (Some(joined), false) = (joined, names.is_empty()) {
            warn!(
                "[NET] no PTP interface is set and this PC has more than one network: PTP is \
                 read on {joined}, not on {} -- set system.interface to the Dante card (dsync#243)",
                names.join(", ")
            );
        }
        self.ptp_liveness.alternatives = others;
        if let Ok(mut status) = self.status_shared.write() {
            status.ptp_interface_alternatives = (!names.is_empty()).then_some(names);
        }
    }

    /// dsync#239 — the receive path moved while PTP flows: what is pending was stamped on the
    /// old path (another NIC, another latency), so a Sync from there is never paired with a
    /// Follow_Up from here and the open window holds only one path. `D`, the servo and the
    /// learned frequency are kept (the clock did not move).
    fn after_receive_path_moved(&mut self) {
        self.pending_syncs.clear();
        self.sample_window.clear();
        // The open window, the delay floor and the latency level (`drop_window`).
        self.date_sync.drop_window();
        self.date_sync.pending_median_ns = None;
        self.date_sync.pending_provisional = false;
        self.date_sync.pending_fit = None;
        self.date_sync.fresh_window = false;
        // A step's phase probe would read the path's latency change as the step's jump.
        self.date_sync.step_phase_ref = None;
        // The rate servo differentiates the offset: never across two paths.
        self.rate.reset_measurement();
        self.prev_t1_ns = 0;
        self.prev_t2_ns = 0;
    }

    /// dsync#226 — every loop iteration: is the grandmaster on the pinned NIC's subnet?
    /// Published as `/status.gm_on_pinned_subnet`; a WARN on the edge to "no" and every
    /// minute while it holds, an INFO when it ends.
    pub(super) fn check_gm_subnet(&mut self, now: Instant) {
        let value = crate::net::gm_on_pinned_subnet(
            self.ptp_liveness.pinned.is_some(),
            self.ptp_liveness.joined_subnet,
            self.current_sync_source_ip,
        );
        match self.ptp_liveness.gm_subnet.observe(now, value) {
            Some(crate::net::GmSubnetEvent::Off { repeat }) => {
                if let (Some(joined), Some(gm)) =
                    (self.ptp_liveness.joined_subnet, self.current_sync_source_ip)
                {
                    let iface = self
                        .ptp_liveness
                        .joined_name
                        .clone()
                        .or_else(|| self.ptp_liveness.pinned.clone())
                        .unwrap_or_default();
                    let text = crate::net::describe_gm_off_subnet(&iface, joined, gm);
                    if repeat == 0 {
                        warn!("{}", text);
                    } else {
                        warn!("{} (still, {} min)", text, repeat);
                    }
                }
            }
            Some(crate::net::GmSubnetEvent::Cleared) => {
                info!("[NET] the PTP grandmaster is on the pinned interface's subnet again (or the check no longer applies)");
            }
            None => {}
        }
        if let Ok(mut status) = self.status_shared.write() {
            status.gm_on_pinned_subnet = value;
        }
    }

    /// dsync#131 — the startup join (`main`): the pin (or `None`) and where PTP joined.
    /// Published at once in `/status`; each successful re-join updates the joined interface.
    /// dsync#212: the pin may be a canonical list (`a,b`), published as `interfaces_configured`.
    pub fn set_ptp_interface(&mut self, configured: Option<String>, iface: &str, ip: Ipv4Addr) {
        self.ptp_liveness.pinned = configured.clone();
        self.ptp_liveness.joined_ip = Some(ip);
        self.note_joined_subnet(ip);
        if let Ok(mut status) = self.status_shared.write() {
            status.interfaces_configured = configured.as_deref().map(|spec| {
                crate::net::interface_names(spec)
                    .map(str::to_string)
                    .collect()
            });
            status.ptp_interface_configured = configured;
            status.ptp_interface = Some(iface.to_string());
            status.ptp_interface_ip = Some(ip.to_string());
        }
    }

    /// dsync#212 — the listed name the startup joined (`None` when not pinned):
    /// `/status.ptp_interface_name`. Each successful re-join updates it.
    pub fn set_ptp_interface_name(&mut self, name: Option<String>) {
        self.ptp_liveness.joined_name = name.clone();
        if let Ok(mut status) = self.status_shared.write() {
            status.ptp_interface_name = name;
        }
    }

    /// dsync#206: the startup could not open the PTP receive path (`why`): the loop runs with
    /// none, NTP-only once stale, and the #112 re-join opens it on its schedule.
    pub fn note_ptp_not_open(&mut self, why: &str) {
        self.ptp_liveness.not_open = Some(not_open_reason(why));
        self.ptp_liveness.joined_ip = None;
        self.ptp_liveness.joined_subnet = None;
        self.ptp_liveness.joined_name = None;
        if let Ok(mut status) = self.status_shared.write() {
            status.ptp_interface = None;
            status.ptp_interface_ip = None;
            status.ptp_interface_name = None;
        }
    }

    /// `/status`'s liveness fields at `now`: the packet age, the receive rate, the re-joins.
    pub(super) fn publish_ptp_liveness(&self, status: &mut SyncStatus, now: Instant) {
        status.last_ptp_rx_age_s = self.ptp_liveness.rx.age_s(now);
        status.ptp_rx_pps = self.ptp_liveness.rx.pps(now);
        status.rejoin = self.ptp_liveness.rejoin.clone();
    }
}

#[cfg(test)]
mod tests;
