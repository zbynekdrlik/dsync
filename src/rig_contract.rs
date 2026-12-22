//! dsync#233 — the rig-service status contract (dcontroller's `docs/rig-service-contract.md`,
//! version 2) served on `GET /api/status`.
//!
//! dcontroller's Map reads every rig service through one floor contract: `app`, `version`,
//! `run_id`, `health` judged by the service itself, `problems`, `contract`, `machine
//! {name, addresses}`, `state` and `switchable`. dsync keeps its full `/status`: the envelope is
//! the SAME status JSON with the contract fields added, built on the HTTP thread at request time.
//! Nothing here runs on the sync loop or touches the PTP path (dstack: audio stability first).
//!
//! The pure parts (the health judgement, the machine identity, the address filter) are
//! functions of their inputs, unit-tested without a socket; `http_status.rs` only routes.

use crate::status::SyncStatus;
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The contract version dsync serves (`contract` in the envelope).
pub const CONTRACT_VERSION: u32 = 2;

/// The `app` name dcontroller lists the service by.
pub const APP_NAME: &str = "dsync";

/// The machine identity file a mediabox-built box carries (`{name, venue, addresses}`, written by
/// root). Every service on such a box takes its machine name from it, never from the hostname.
pub const MEDIABOX_MACHINE_FILE: &str = "/etc/mediabox/machine.json";

/// The body of a refused `PUT /api/state`: dsync is the clock and is never switched off.
pub const NEVER_SWITCHED_OFF: &str = "dsync is the clock: never switched off";

/// The sync loop counts as stopped once its last iteration is older than this: the status
/// snapshot is then the last one it wrote, not the clock now. The same bound as the 31900 time
/// server's (`crate::time_server::STATUS_STALE_AFTER`).
pub const LOOP_STALE_AFTER: Duration = crate::time_server::STATUS_STALE_AFTER;

/// A sync loop that has not run this long after the HTTP server started is `bad`, not
/// "starting": the clock is not disciplined. A cold boot runs the loop within seconds; past this
/// the start failed and returned, or it still waits (a pinned interface that is missing waits
/// without a bound, and the box keeps no PTP time meanwhile).
pub const NOT_STARTED_BAD_AFTER: Duration = Duration::from_secs(120);

/// The service's own judgement of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    Ok,
    Warn,
    Bad,
}

/// Where the sync loop stands, read from its heartbeat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopState {
    /// No iteration yet, `since` the HTTP server started: the daemon is still starting (waiting
    /// for its interface, the boot reading), or past [`NOT_STARTED_BAD_AFTER`] its start failed.
    NotStarted { since: Duration },
    /// Iterating: the last iteration is within [`LOOP_STALE_AFTER`].
    Running,
    /// It iterated, and the last iteration is older than [`LOOP_STALE_AFTER`].
    Stopped { ago: Duration },
}

impl LoopState {
    /// The state for a heartbeat that has beaten (`Some(age)`) or never has (`None`), `since`
    /// the HTTP server started.
    pub fn from_age(age: Option<Duration>, since: Duration) -> Self {
        match age {
            None => LoopState::NotStarted { since },
            Some(ago) if ago > LOOP_STALE_AFTER => LoopState::Stopped { ago },
            Some(_) => LoopState::Running,
        }
    }
}

/// dsync's health, and why it is not `ok`, from what dsync itself already decides.
///
/// - `bad`: the sync loop stopped (the snapshot is old), or the clock alarm is on — no PTP clock
///   from an allowed grandmaster, a config fallback, an unresolvable allowlist (the alarm's own
///   reason is the problem text).
/// - `warn`: still starting, not phase-locked without an alarm (acquiring, or the phase beyond
///   the lock bound), UTC alignment not maintained, an NTP step storm, the date correction
///   falling behind, an allowlist failing open, no PTP interface set on a PC with more than one
///   rig network, the NTP master's wall not placed yet.
/// - `ok` otherwise, with no problems.
pub fn judge(status: &SyncStatus, loop_state: LoopState) -> (Health, Vec<String>) {
    let mut bad = Vec::new();
    let mut warn = Vec::new();

    match loop_state {
        LoopState::Running => {}
        LoopState::NotStarted { since } if since > NOT_STARTED_BAD_AFTER => bad.push(format!(
            "the sync loop has not started {} s after the daemon (a failed start, or still \
             waiting, e.g. for the pinned interface)",
            since.as_secs()
        )),
        LoopState::NotStarted { .. } => {
            warn.push("starting: the sync loop has not run yet".to_string())
        }
        LoopState::Stopped { ago } => bad.push(format!(
            "the sync loop stopped: last iteration {} s ago, this status is stale",
            ago.as_secs()
        )),
    }

    if status.clock_alarm.active {
        let reason = status.clock_alarm.reason.trim();
        bad.push(if reason.is_empty() {
            "no PTP clock".to_string()
        } else {
            format!("no PTP clock: {}", reason)
        });
    } else if loop_state == LoopState::Running && !status.is_locked {
        warn.push(match status.ptp_phase_error_us {
            Some(e) => format!("not locked: phase error {:.0} µs (mode {})", e, status.mode),
            None => format!("not locked yet (mode {})", status.mode),
        });
    }

    if status.ntp_failed {
        warn.push(match status.ntp_age_s {
            Some(age) => format!(
                "UTC alignment not maintained: last NTP reading {} s ago",
                age
            ),
            None => "UTC alignment not maintained: no NTP reading yet".to_string(),
        });
    }
    if status.ntp_step_storm {
        warn.push(format!(
            "NTP step storm: {} steps in the last hour (the frequency reference is degraded)",
            status.ntp_steps_last_hour.unwrap_or(0)
        ));
    }
    if status.date_correction_falling_behind {
        warn.push("the fleet date correction is falling behind".to_string());
    }
    if status.gm_allowlist_fail_open {
        warn.push(format!(
            "gm_allowlist fails open (no entry works, any grandmaster is accepted): {}",
            status.gm_allowlist_unresolved.join(", ")
        ));
    }
    if let Some(others) = status.ptp_interface_alternatives.as_ref() {
        warn.push(format!(
            "no PTP interface is set: PTP is read on {}, this PC also has {} (set \
             system.interface to the Dante card)",
            status.ptp_interface_ip.as_deref().unwrap_or("no address"),
            others.join(", ")
        ));
    }
    if status.ntp_server_unsynchronized {
        warn.push(
            "the NTP master's wall is not placed yet (it answers unsynchronized)".to_string(),
        );
    }

    let health = if !bad.is_empty() {
        Health::Bad
    } else if !warn.is_empty() {
        Health::Warn
    } else {
        Health::Ok
    };
    bad.extend(warn);
    (health, bad)
}

/// `machine` in dsync's own `config.json`: the rig name of this PC (and, optionally, its rig
/// addresses) where no mediabox identity file exists. Never derived from the hostname.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addresses: Option<Vec<Ipv4Addr>>,
}

/// The `machine` object of the envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Machine {
    /// The rig name; `null` when neither the identity file nor the config names it.
    pub name: Option<String>,
    pub addresses: Vec<Ipv4Addr>,
}

/// The identity file's shape (`venue` and any other key are ignored here).
#[derive(Debug, Deserialize)]
struct MediaboxMachine {
    name: String,
    #[serde(default)]
    addresses: Option<Vec<Ipv4Addr>>,
}

/// An address on the rig's networks: not unspecified, loopback, link-local or the CGNAT range
/// tailscale uses (100.64.0.0/10, a remote-access overlay, never a rig network).
pub fn is_rig_address(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let cgnat = o[0] == 100 && (o[1] & 0xC0) == 64;
    !(ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() || cgnat)
}

fn rig_addresses(list: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = list
        .iter()
        .copied()
        .filter(|ip| is_rig_address(*ip))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Parse `machine` from `config.json` (kept raw by the loader: a malformed block must never fail
/// the whole config). A bad block is a problem and counts as absent.
pub fn config_machine(raw: Option<&serde_json::Value>) -> (Option<MachineConfig>, Option<String>) {
    match raw {
        None | Some(serde_json::Value::Null) => (None, None),
        Some(v) => match MachineConfig::deserialize(v) {
            Ok(m) => (Some(m), None),
            Err(e) => (
                None,
                Some(format!("machine in config.json is not valid: {}", e)),
            ),
        },
    }
}

/// A virtual interface that is never a rig network: containers, bridges, VMs, VPN overlays (the
/// Linux names; on Windows also the internal switches of WSL, Hyper-V and Docker, never an external switch,
/// which carries the PC's real address).
pub fn is_virtual_interface(name: &str) -> bool {
    const PREFIXES: [&str; 21] = [
        "vmware network adapter",
        "virtualbox",
        "zerotier",
        "openvpn",
        "wireguard",
        "docker",
        "br-",
        "veth",
        "virbr",
        "vmnet",
        "vboxnet",
        "tailscale",
        "zt",
        "wg",
        "tun",
        "tap",
        "lxc",
        "lxd",
        "cni",
        "flannel",
        "podman",
    ];
    let n = name.to_ascii_lowercase();
    if let Some(switch) = n.strip_prefix("vethernet (") {
        return ["wsl", "default switch", "nat)"]
            .iter()
            .any(|p| switch.starts_with(p));
    }
    PREFIXES.iter().any(|p| n.starts_with(p))
}

/// The machine identity, by precedence: the mediabox identity file (`identity_file`, its text
/// when it exists), then `config`. A source without addresses takes this PC's own (`local`),
/// filtered to the rig's networks. A present but unusable identity file adds a problem and falls
/// back to the config.
pub fn resolve_machine(
    identity_file: Option<&str>,
    config: Option<&MachineConfig>,
    local: &[Ipv4Addr],
) -> (Machine, Option<String>) {
    let mut problem = None;
    if let Some(text) = identity_file {
        match serde_json::from_str::<MediaboxMachine>(text) {
            Ok(m) if !m.name.trim().is_empty() => {
                let addresses = rig_addresses(m.addresses.as_deref().unwrap_or(local));
                return (
                    Machine {
                        name: Some(m.name.trim().to_string()),
                        addresses,
                    },
                    None,
                );
            }
            Ok(_) => problem = Some(format!("{} has an empty name", MEDIABOX_MACHINE_FILE)),
            Err(e) => problem = Some(format!("{} is not valid: {}", MEDIABOX_MACHINE_FILE, e)),
        }
    }
    let name = config
        .and_then(|c| c.name.as_deref())
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let addresses = rig_addresses(config.and_then(|c| c.addresses.as_deref()).unwrap_or(local));
    (Machine { name, addresses }, problem)
}

/// This PC's IPv4 addresses on non-virtual interfaces ([`is_virtual_interface`]); empty when
/// the list cannot be read.
pub fn local_ipv4() -> Vec<Ipv4Addr> {
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => ifaces
            .into_iter()
            .filter(|i| !is_virtual_interface(&i.name))
            .filter_map(|i| match i.ip() {
                std::net::IpAddr::V4(v4) => Some(v4),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// dsync#243 — this PC's rig addresses with their prefixes: [`local_ipv4`]'s interfaces,
/// filtered by [`is_rig_address`]; empty when the list cannot be read.
pub fn local_rig_nets() -> Vec<(Ipv4Addr, u8)> {
    match if_addrs::get_if_addrs() {
        Ok(ifaces) => ifaces
            .into_iter()
            .filter(|i| i.is_oper_up() && !is_virtual_interface(&i.name))
            .filter_map(|i| match i.addr {
                if_addrs::IfAddr::V4(v4) if is_rig_address(v4.ip) => Some((v4.ip, v4.prefixlen)),
                _ => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The identity file's text, `Ok(None)` when it does not exist (the normal case on every
/// non-mediabox PC). Any other read error is a problem: on a mediabox box the file is the
/// authority, so an unreadable one must never pass silently as "no file".
pub fn read_identity_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {}", path.display(), e)),
    }
}

/// A run id new at every process start: the start's unix ns and the pid, in hex.
pub fn new_run_id() -> String {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{:x}", ns, std::process::id())
}

/// What the envelope needs beyond the status snapshot.
#[derive(Debug, Clone)]
pub struct ContractContext {
    pub run_id: String,
    pub loop_state: LoopState,
    pub machine: Machine,
    /// Problems found while resolving the machine (an unreadable or unusable identity file, a
    /// malformed `machine` in `config.json`).
    pub machine_problems: Vec<String>,
    /// dsync#237: `{keeper, offset_s}` of the board clock, `None` with no RTC to keep (the field
    /// is then absent).
    pub rtc: Option<serde_json::Value>,
}

/// The `/api/status` body: every field of `status` as `/status` serves it, plus the contract
/// fields. A machine problem makes the health at least `warn`.
pub fn envelope(status: &SyncStatus, ctx: &ContractContext) -> serde_json::Result<Vec<u8>> {
    let mut value = serde_json::to_value(status)?;
    let (mut health, mut problems) = judge(status, ctx.loop_state);
    if !ctx.machine_problems.is_empty() {
        problems.extend(ctx.machine_problems.iter().cloned());
        if health == Health::Ok {
            health = Health::Warn;
        }
    }
    if let Some(obj) = value.as_object_mut() {
        obj.insert("app".into(), APP_NAME.into());
        obj.insert("run_id".into(), ctx.run_id.clone().into());
        obj.insert("health".into(), serde_json::to_value(health)?);
        obj.insert("problems".into(), problems.into());
        obj.insert("contract".into(), CONTRACT_VERSION.into());
        obj.insert("machine".into(), serde_json::to_value(&ctx.machine)?);
        obj.insert("state".into(), "on".into());
        obj.insert("switchable".into(), false.into());
        if let Some(rtc) = &ctx.rtc {
            obj.insert("rtc".into(), rtc.clone());
        }
    }
    serde_json::to_vec(&value)
}

/// A request's place in the contract's `/api/` paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiRoute {
    /// Not an `/api/` path: the server answers as before 1.35.25.
    NotApi,
    /// `GET /api/status`: the envelope.
    Status,
    /// `PUT /api/state`: refused, dsync is never switched off (400).
    StateRefused,
    /// Another method on `/api/status` or `/api/state` (405).
    WrongMethod,
    /// Any other `/api/` path, `/api/config`, `/api/schema` and `/api/sources` among them: dsync
    /// has no settings on the Map (404, so dcontroller shows no settings form).
    NotFound,
}

/// Route a raw request by its request line (`METHOD PATH HTTP/x`); a query string is ignored.
pub fn api_route(request: &[u8]) -> ApiRoute {
    let text = String::from_utf8_lossy(request);
    let line = text.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return ApiRoute::NotApi;
    };
    let path = target.split('?').next().unwrap_or(target);
    let path = path.trim_end_matches('/');
    if path != "/api" && !path.starts_with("/api/") {
        return ApiRoute::NotApi;
    }
    match path {
        "/api/status" if method.eq_ignore_ascii_case("GET") => ApiRoute::Status,
        "/api/state" if method.eq_ignore_ascii_case("PUT") => ApiRoute::StateRefused,
        "/api/status" | "/api/state" => ApiRoute::WrongMethod,
        _ => ApiRoute::NotFound,
    }
}

#[cfg(test)]
mod tests;
