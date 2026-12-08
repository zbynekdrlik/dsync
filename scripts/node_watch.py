#!/usr/bin/env python3
"""dsync #179: the dev1 watch over every node whose dsync this project owns.

One pass (a `systemd --user` timer runs it every 60 s, `scripts/systemd/dsync-node-watch.*`):
read each node's `http://<addr>:8898/status`, grade it, write the verdicts to
`~/.local/state/dsync-watch/last.json`, and send every ALARM through `airuleset.py notify`.

The grade (`grade()`, pure, unit-tested in `test_node_watch.py`):
  ALARM  `is_locked` false; `mode` not NANO/LOCK; |`ptp_phase_error_us`| >= 50; `ntp_step_storm`;
         `version` older than the latest release whose CODE changed (upgrade debt, #169, #186);
         `/status` unreadable;
         `gm_source_ip` not the node's expected audio grandmaster for >= GM_HOLD_S (#188; the
         expected GMs live in the private `~/.config/dsync/watch.json`, never in the repo, and an
         unreadable config alarms on every node).
  SKIP   a traveling node (alex-nb, resolume-pp) while its :22 does not answer: it is away, and
         that is never an alarm (camera-box's rule for the same nodes, dstack 12.11.2026).
  OK     otherwise.

An ALARM re-pings while it lasts: the notify `--dedup-key` carries a 10-minute bucket, so within a
bucket an identical alarm is not repeated and every new bucket pings again.

Usage:
  scripts/node_watch.py            one pass: fetch, grade, record, alert
  scripts/node_watch.py --dry-run  fetch, grade, record and print; never alert

Exit codes: 0 the pass ran (alarms included), 1 an alert could not be sent or the state not written.
"""

from __future__ import annotations

import json
import os
import re
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, replace

REPO = "zbynekdrlik/dsync"
STATUS_PORT = 8898
PHASE_LIMIT_US = 50.0
LOCKED_MODES = ("NANO", "LOCK")
REPING_INTERVAL_S = 600
HTTP_TIMEOUT_S = 4.0
SSH_PROBE_TIMEOUT_S = 2.0
STATE_PATH = os.path.expanduser("~/.local/state/dsync-watch/last.json")
AIRULESET = os.path.expanduser("~/devel/airuleset/airuleset.py")
WATCH_CONFIG = os.path.expanduser("~/.config/dsync/watch.json")
GM_HOLD_S = 60.0
# A PTP clock id: 6 hex bytes, colon-separated.
_CLOCK_ID = re.compile(r"[0-9a-fA-F]{2}(:[0-9a-fA-F]{2}){5}")
# dcontroller's device read older than this cannot name the leader.
DEVICES_MAX_AGE_S = 300.0


@dataclass(frozen=True)
class Node:
    name: str
    addr: str
    travel: bool = False


# Every dsync node this project owns (#169, #179). Rig and video boxes are camera-box's.
ROSTER = (
    Node("mbc", "mbc.lan"),
    Node("fohabl", "fohabl.lan"),
    Node("companion-snv", "companion-snv.lan"),
    Node("iemmixer", "iem-gen3.lan"),  # #183: the FOH rack's gen3 box (dstack #260)
    Node("dsg", "dsg.lan"),  # dasio's PC, at PP since 18.11 (SoundGrid<->Dante bridge): dsg.lan -> 10.76.8.118 (#198, #202)
    Node("alex-nb", "10.77.7.109", travel=True),
    Node("resolume-pp", "resolume-pp.lan", travel=True),
    Node("linux-pp", "linux-pp.lan"),  # #202: PP's presenter (companion-snv's twin), dsync since 18.11
)


def grade(status: dict | None, latest: str, travel: bool, ssh_up: bool,
          code_debt=None) -> tuple[str, list[str]]:
    """Grade one node. `status` is the parsed `/status` or None when unreadable.

    `code_debt(have, latest)` (#186) is asked only for a version older than `latest`: True when
    the code differs between the two releases. Without it every older version is debt."""
    if status is None:
        if travel and not ssh_up:
            return "SKIP", ["away (:22 silent)"]
        return "ALARM", [f"/status unreadable on :{STATUS_PORT}"]
    reasons = []
    if not status.get("is_locked", False):
        reasons.append("not locked")
    mode = status.get("mode", "")
    if mode not in LOCKED_MODES:
        reasons.append(f"mode {mode or '?'}")
    err = status.get("ptp_phase_error_us")
    if err is None:
        reasons.append("no phase error")
    elif abs(err) >= PHASE_LIMIT_US:
        reasons.append(f"|e| {abs(err):.1f} us >= {PHASE_LIMIT_US:.0f}")
    if status.get("ntp_step_storm", False):
        reasons.append("ntp step storm")
    version = status.get("version", "")
    if not _at_least(version, latest):
        if code_debt is None:
            reasons.append(f"version {version or '<1.35'} < latest {latest}")
        elif not version or code_debt(version, latest):
            reasons.append(f"version {version or '<1.35'} < latest code {latest}")
    return ("ALARM" if reasons else "OK"), reasons


@dataclass(frozen=True)
class Site:
    """One site's leader by Dante device name, and that site's dcontroller /api/devices URL
    (None until it is reachable from dev1; each site runs its own dcontroller)."""
    leader: str
    devices_url: str | None


@dataclass(frozen=True)
class GmConfig:
    """The GM watch config (owner 8.12.2026: no IPs, no fixed ids). `sites` names each site's
    leader and its dcontroller; `nodes` maps a node to the site it sits in today (resolume-pp and
    dsg move between sites). URLs live only in the local config."""
    sites: dict
    nodes: dict
    addrs: dict = None


def with_addrs(roster: list, addrs: dict | None) -> list:
    """The roster with each node's address replaced by the local config's `node_addr` entry
    (a moved box, a name dev1 cannot resolve), the rest unchanged."""
    addrs = addrs or {}
    return [replace(n, addr=addrs[n.name]) if n.name in addrs else n for n in roster]


def load_gm_config(path: str) -> GmConfig:
    """`{"sites": {"<site>": {"leader": "<dante name>", "devices_url": "http://..." | null}},
    "node_site": {"<node>": "<site>"}, "node_addr": {"<node>": "<host>"} (optional)}`. Raises OSError when the file cannot be read and
    ValueError when it is not that shape or a node names an unknown site."""
    with open(path) as f:
        data = json.load(f)
    if not isinstance(data, dict):
        raise ValueError(f"{path}: not an object")
    raw, nodes = data.get("sites"), data.get("node_site")
    if not isinstance(raw, dict) or not raw:
        raise ValueError(f"{path}: sites must be a non-empty object")
    sites = {}
    for name, site in raw.items():
        leader = site.get("leader") if isinstance(site, dict) else None
        url = site.get("devices_url") if isinstance(site, dict) else None
        if not isinstance(leader, str) or not leader:
            raise ValueError(f"{path}: site {name} needs a leader name")
        if url is not None and not (isinstance(url, str) and url.startswith("http")):
            raise ValueError(f"{path}: site {name} devices_url must be an http URL or null")
        sites[name] = Site(leader, url)
    if not isinstance(nodes, dict) or not all(
            isinstance(k, str) and isinstance(v, str) for k, v in nodes.items()):
        raise ValueError(f"{path}: node_site must be an object of strings")
    unknown = sorted(n for n, site in nodes.items() if site not in sites)
    if unknown:
        raise ValueError(f"{path}: node_site names an unknown site for {', '.join(unknown)}")
    addrs = data.get("node_addr", {})
    if not isinstance(addrs, dict) or not all(
            isinstance(k, str) and isinstance(v, str) and v for k, v in addrs.items()):
        raise ValueError(f"{path}: node_addr must be an object of non-empty strings")
    return GmConfig(sites, nodes, addrs)


def resolve_sites(cfg: GmConfig, fetch, now: float) -> tuple[dict[str, str], dict[str, str]]:
    """(leader name -> clock id, leader name -> why unresolved) over every site, each read from
    its own dcontroller through `fetch(url)`."""
    ids: dict[str, str] = {}
    problems: dict[str, str] = {}
    for name, site in cfg.sites.items():
        if site.devices_url is None:
            problems[site.leader] = f"no dcontroller URL for site {name} yet"
            continue
        try:
            found, missing = resolve_leaders(fetch(site.devices_url), {site.leader}, now)
        except (OSError, ValueError) as exc:
            found, missing = {}, {site.leader: f"dcontroller of site {name} unreadable: {exc}"}
        ids.update(found)
        problems.update(missing)
    return ids, problems


def resolve_leaders(devices: object, names: set[str], now: float,
                    max_age_s: float = DEVICES_MAX_AGE_S) -> tuple[dict[str, str], dict[str, str]]:
    """(name -> clock id, name -> why it is unresolved) from dcontroller's /api/devices body
    (`.devices[]`, `.name`, `.clock.id`, freshness by `.read_at`). Pure."""
    found: dict[str, str] = {}
    problems: dict[str, str] = {}
    rows = devices.get("devices") if isinstance(devices, dict) else None
    if not isinstance(rows, list):
        return {}, {n: "dcontroller answered without .devices[]" for n in names}
    by_name = {d.get("name"): d for d in rows if isinstance(d, dict)}
    for name in names:
        d = by_name.get(name)
        clock = d.get("clock") if isinstance(d, dict) else None
        cid = clock.get("id") if isinstance(clock, dict) else None
        read_at = d.get("read_at") if isinstance(d, dict) else None
        if d is None:
            problems[name] = "not in dcontroller's device list"
        elif not isinstance(cid, str) or not _CLOCK_ID.fullmatch(cid):
            problems[name] = f"no clock id in dcontroller ({cid!r})"
        elif not isinstance(read_at, (int, float)) or now - read_at > max_age_s:
            problems[name] = f"dcontroller read is stale (read_at {read_at})"
        else:
            found[name] = cid.lower()
    return found, problems


def expected_for(node: str, cfg: GmConfig, ids: dict[str, str],
                 problems: dict[str, str]) -> tuple[str | None, str | None, str | None]:
    """(expected clock id, leader name, unresolved reason) for one node; a node outside
    node_site is not checked."""
    site = cfg.nodes.get(node)
    if site is None:
        return None, None, None
    name = cfg.sites[site].leader
    if name in ids:
        return ids[name], name, None
    return None, name, f"GM leader {name} ({site}) unresolved: {problems.get(name, 'unknown')}"


def gm_hold(status: dict | None, expected: str | None, since: float | None,
            now: float, leader: str | None = None) -> tuple[float | None, str | None]:
    """#188: (the new mismatch-start time, the alarm reason or None). `expected` is the leader's
    clock id, compared with `/status.gm_uuid` (PTP compares clock identity, owner 8.12.2026). A
    node without an expected GM or without a readable `/status` is not checked and its timer
    clears."""
    if expected is None or status is None:
        return None, None
    expected = expected.lower()
    uuid = status.get("gm_uuid")
    actual_id = (":".join(f"{b:02x}" for b in uuid)
                 if isinstance(uuid, list) and len(uuid) == 6 else None)
    if actual_id == expected:
        return None, None
    since = now if since is None else since
    held = now - since
    if held < GM_HOLD_S:
        return since, None
    want = f"{leader} {expected}" if leader else expected
    return since, (f"GM {actual_id or 'none'} ({status.get('gm_source_ip') or 'none'}) "
                   f"!= expected {want} for {held:.0f} s")


def with_gm_reason(graded: tuple[str, list[str]], reason: str | None) -> tuple[str, list[str]]:
    """Add the #188 GM reason to a grade: any reason makes it an ALARM."""
    _, reasons = graded
    if reason is None:
        return graded
    return "ALARM", [*reasons, reason]


def _previous_gm_since(path: str) -> dict[str, float]:
    """The mismatch start per node from the last pass's state file (none on a first pass)."""
    try:
        with open(path) as f:
            nodes = json.load(f).get("nodes", [])
    except FileNotFoundError:
        return {}
    except (OSError, ValueError) as exc:
        print(f"{path}: previous state unreadable, GM timers restart: {exc}", file=sys.stderr)
        return {}
    return {n["node"]: n["gm_mismatch_since"] for n in nodes
            if isinstance(n, dict) and n.get("gm_mismatch_since") is not None}


def _version_tuple(version: str) -> tuple[int, ...] | None:
    try:
        return tuple(int(p) for p in version.split("."))
    except ValueError:
        return None


def _at_least(version: str, latest: str) -> bool:
    """True when `version` is the latest release or newer (the gate's dev candidate on companion
    is newer, not debt). An empty or unparseable version is debt."""
    have, want = _version_tuple(version), _version_tuple(latest)
    return have is not None and want is not None and have >= want


# #186: what ships in the binary. Everything else (scripts/, docs/, .claude/, README, .github/)
# can change in a release without changing what a node runs.
CODE_PREFIXES = ("src/", "crates/")
CODE_FILES = ("build.rs", "Cargo.toml", "Cargo.lock")
_OWN_PACKAGES = ("dsync", "dsync-ptp")


def _is_code_path(path: str) -> bool:
    return path.startswith(CODE_PREFIXES) or path in CODE_FILES


def normalize_cargo(path: str, text: str) -> str:
    """A Cargo file without our own version lines (#186): the release bump is not code.

    `Cargo.toml` / `crates/*/Cargo.toml`: the `[package]` `version = "…"` line (a dependency's
    version is inline, never a bare `version =` line). `Cargo.lock`: the `version` that follows
    `name = "dsync"` / `name = "dsync-ptp"`; every other package's version stays (a dependency
    bump IS code)."""
    out, own = [], False
    for line in text.splitlines():
        if path.endswith("Cargo.lock"):
            if line.startswith("name = "):
                own = line.split("=", 1)[1].strip().strip('"') in _OWN_PACKAGES
            elif own and line.startswith("version = "):
                own = False
                continue
        elif line.startswith("version = "):
            continue
        out.append(line)
    return "\n".join(out)


def code_changed(changes) -> bool:
    """True when any (path, old, new) change touches what ships in the binary (#186)."""
    for path, old, new in changes:
        if not _is_code_path(path):
            continue
        if path.endswith(("Cargo.toml", "Cargo.lock")):
            if normalize_cargo(path, old or "") != normalize_cargo(path, new or ""):
                return True
        elif old != new:
            return True
    return False


def _git(repo: str, *args: str, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(["git", "-C", repo, *args], capture_output=True, text=True,
                          check=check, timeout=60)


def _show(repo: str, tag: str, path: str) -> str | None:
    r = _git(repo, "show", f"{tag}:{path}", check=False)
    return r.stdout if r.returncode == 0 else None


def code_debt(repo: str, have: str, latest: str) -> bool:
    """#186: does the code differ between release `have` and release `latest`? Read from the
    repo's own tags (fetched when `v<latest>` is missing). An unknown `have` tag is debt.
    Raises on a git failure; the caller falls back to the plain version compare."""
    old, new = f"v{have}", f"v{latest}"
    if _git(repo, "rev-parse", "-q", "--verify", f"refs/tags/{new}", check=False).returncode:
        _git(repo, "fetch", "-q", "--tags", "origin")
    if _git(repo, "rev-parse", "-q", "--verify", f"refs/tags/{old}", check=False).returncode:
        return True
    names = _git(repo, "diff", "--name-only", old, new).stdout.split()
    return code_changed((p, _show(repo, old, p), _show(repo, new, p))
                        for p in names if _is_code_path(p))


def dedup_key(node: str, now: float) -> str:
    return f"dsync-watch-{node}-{int(now // REPING_INTERVAL_S)}"


def alert_text(node: Node, reasons: list[str]) -> str:
    return f"dsync watch: {node.name} ({node.addr}) ALARM: " + "; ".join(reasons)


def fetch_status(addr: str) -> dict | None:
    url = f"http://{addr}:{STATUS_PORT}/status"
    try:
        with urllib.request.urlopen(url, timeout=HTTP_TIMEOUT_S) as resp:
            return json.loads(resp.read())
    except (OSError, ValueError) as exc:
        print(f"{addr}: /status read failed: {exc}", file=sys.stderr)
        return None


def fetch_devices(url: str) -> object:
    """dcontroller's /api/devices body (GET, no auth). Raises OSError / ValueError."""
    with urllib.request.urlopen(url, timeout=HTTP_TIMEOUT_S) as resp:
        return json.loads(resp.read())


def ssh_answers(addr: str) -> bool:
    try:
        with socket.create_connection((addr, 22), timeout=SSH_PROBE_TIMEOUT_S):
            return True
    except OSError:
        return False


LATEST_URL = f"https://github.com/{REPO}/releases/latest"
TAG_PREFIX = f"https://github.com/{REPO}/releases/tag/v"


def version_from_latest_location(location: str | None) -> str:
    """The version named by the `releases/latest` redirect's Location. Raises on anything else."""
    if not location or not location.startswith(TAG_PREFIX):
        raise RuntimeError(f"releases/latest redirected to {location!r}, not a release tag")
    version = location[len(TAG_PREFIX):]
    if not version or not version[0].isdigit():
        raise RuntimeError(f"releases/latest redirected to {location!r}, not a release tag")
    return version


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def latest_release() -> str:
    """The latest published release's version, from the public `releases/latest` redirect: no API,
    no token (the systemd --user unit has no GH_TOKEN; `gh api` exits 4 there). Raises on failure."""
    opener = urllib.request.build_opener(_NoRedirect)
    try:
        opener.open(urllib.request.Request(LATEST_URL, method="HEAD"), timeout=15)
    except urllib.error.HTTPError as exc:
        if exc.code in (301, 302, 303, 307, 308):
            return version_from_latest_location(exc.headers.get("Location"))
        raise
    raise RuntimeError(f"{LATEST_URL} did not redirect")


def send_alert(text: str, key: str) -> None:
    subprocess.run(
        [sys.executable, AIRULESET, "notify", "--body", text, "--dedup-key", key],
        check=True, timeout=60,
    )


REPO_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def _code_debt_or_plain(have: str, latest: str) -> bool:
    """`code_debt` on this checkout; a git failure is logged and counts as debt (the plain
    version compare: an alarm, never a silent OK)."""
    try:
        return code_debt(REPO_DIR, have, latest)
    except (OSError, subprocess.SubprocessError) as exc:
        print(f"code diff v{have}..v{latest} failed, grading the plain version: {exc}",
              file=sys.stderr)
        return True


def run(dry_run: bool) -> int:
    now = time.time()
    latest = latest_release()
    debt = _code_debt_or_plain
    cfg, ids, problems, config_error = None, {}, {}, None
    try:
        cfg = load_gm_config(WATCH_CONFIG)
    except (OSError, ValueError) as exc:
        config_error = f"GM watch config unreadable: {exc}"
        print(config_error, file=sys.stderr)
    if cfg is not None:
        ids, problems = resolve_sites(cfg, fetch_devices, now)
        print(f"GM leaders resolved: {ids or '{}'}; unresolved: {problems or '{}'}",
              file=sys.stderr)
    previous = _previous_gm_since(STATE_PATH)
    results = []
    roster = with_addrs(ROSTER, cfg.addrs if cfg is not None else None)
    for node in roster:
        status = fetch_status(node.addr)
        ssh_up = ssh_answers(node.addr) if (node.travel and status is None) else True
        graded = grade(status, latest, node.travel, ssh_up, debt)
        want, leader, unresolved = (expected_for(node.name, cfg, ids, problems)
                                    if cfg is not None else (None, None, None))
        since, gm_reason = gm_hold(status, want, previous.get(node.name), now, leader)
        verdict, reasons = with_gm_reason(graded, gm_reason or unresolved or config_error)
        e = status.get("ptp_phase_error_us") if status else None
        print(f"{node.name}: {verdict} e={e} " + "; ".join(reasons))
        results.append({"node": node.name, "addr": node.addr, "verdict": verdict, "reasons": reasons,
                        "mode": status.get("mode") if status else None, "e_us": e,
                        "version": status.get("version") if status else None,
                        "gm": status.get("gm_source_ip") if status else None,
                        "gm_mismatch_since": since})
        if verdict == "ALARM" and not dry_run:
            send_alert(alert_text(node, reasons), dedup_key(node.name, now))
    os.makedirs(os.path.dirname(STATE_PATH), exist_ok=True)
    with open(STATE_PATH, "w") as f:
        json.dump({"ts": int(now), "latest": latest, "nodes": results}, f, indent=1)
    return 0


def main(argv: list[str]) -> int:
    if argv not in ([], ["--dry-run"]):
        print(__doc__, file=sys.stderr)
        return 2
    return run(dry_run=argv == ["--dry-run"])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
