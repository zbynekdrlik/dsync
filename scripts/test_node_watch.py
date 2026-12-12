"""dsync #179: the node watch's pure grade, dedup bucket and roster."""

import os
import subprocess
import tempfile
import unittest

import node_watch as w

GOOD = {"is_locked": True, "mode": "NANO", "ptp_phase_error_us": -3.2,
        "ntp_step_storm": False, "version": "1.35.0"}


def with_(**kw):
    s = dict(GOOD)
    s.update(kw)
    return s


class Grade(unittest.TestCase):
    def test_a_locked_current_node_is_ok(self):
        self.assertEqual(w.grade(GOOD, "1.35.0", False, True), ("OK", []))
        self.assertEqual(w.grade(with_(mode="LOCK"), "1.35.0", False, True)[0], "OK")

    def test_each_fault_alarms_with_its_reason(self):
        cases = [
            (with_(is_locked=False), "not locked"),
            (with_(mode="ACQ"), "mode ACQ"),
            (with_(ptp_phase_error_us=50.0), "|e| 50.0 us >= 50"),
            (with_(ptp_phase_error_us=-61.5), "|e| 61.5 us >= 50"),
            (with_(ptp_phase_error_us=None), "no phase error"),
            (with_(ntp_step_storm=True), "ntp step storm"),
            (with_(version="1.34.0"), "version 1.34.0 < latest 1.35.0"),
        ]
        for status, reason in cases:
            with self.subTest(reason=reason):
                self.assertEqual(w.grade(status, "1.35.0", False, True), ("ALARM", [reason]))

    def test_a_newer_candidate_is_not_upgrade_debt(self):
        """#179: the stability gate installs the dev candidate (newer than the latest release) on
        companion for an hour; that is not debt, only an older version is."""
        self.assertEqual(w.grade(with_(version="1.35.1"), "1.35.0", False, True), ("OK", []))
        self.assertEqual(w.grade(with_(version="1.36.0"), "1.35.10", False, True), ("OK", []))
        self.assertEqual(w.grade(with_(version="1.35.9"), "1.35.10", False, True),
                         ("ALARM", ["version 1.35.9 < latest 1.35.10"]))

    def test_just_inside_the_bound_is_ok(self):
        self.assertEqual(w.grade(with_(ptp_phase_error_us=49.99), "1.35.0", False, True)[0], "OK")

    def test_a_pre_135_node_without_a_version_field_is_upgrade_debt(self):
        s = dict(GOOD)
        del s["version"]
        self.assertEqual(w.grade(s, "1.35.0", False, True),
                         ("ALARM", ["version <1.35 < latest 1.35.0"]))

    def test_unreadable_fixed_node_alarms(self):
        self.assertEqual(w.grade(None, "1.35.0", False, True),
                         ("ALARM", ["/status unreadable on :8898"]))

    def test_a_traveling_node_away_is_skipped_never_alarmed(self):
        self.assertEqual(w.grade(None, "1.35.0", True, False), ("SKIP", ["away (:22 silent)"]))

    def test_a_traveling_node_present_but_dsync_down_alarms(self):
        self.assertEqual(w.grade(None, "1.35.0", True, True)[0], "ALARM")

    def test_several_faults_are_all_named(self):
        verdict, reasons = w.grade(with_(is_locked=False, mode="ACQ"), "1.35.0", False, True)
        self.assertEqual(verdict, "ALARM")
        self.assertEqual(reasons, ["not locked", "mode ACQ"])


TOML_OLD = '[package]\nname = "dsync"\nversion = "1.35.2"\n\n[dependencies]\nanyhow = "1.0"\n'
TOML_NEW = TOML_OLD.replace('version = "1.35.2"', 'version = "1.35.3"')
LOCK_OLD = ('[[package]]\nname = "anyhow"\nversion = "1.0.90"\n\n'
            '[[package]]\nname = "dsync"\nversion = "1.35.2"\n\n'
            '[[package]]\nname = "dsync-ptp"\nversion = "1.35.2"\n')
LOCK_NEW = LOCK_OLD.replace('"1.35.2"', '"1.35.3"')


class CodeDebt(unittest.TestCase):
    """#186 (dstack 13.11): version debt is a node older than the latest CODE release; a
    docs-only release (v1.35.3: rules + the version bump) is no debt."""

    def test_our_own_version_lines_are_not_code(self):
        self.assertFalse(w.code_changed([("Cargo.toml", TOML_OLD, TOML_NEW),
                                         ("crates/dsync-ptp/Cargo.toml", TOML_OLD, TOML_NEW),
                                         ("Cargo.lock", LOCK_OLD, LOCK_NEW),
                                         (".claude/rules/clock-discipline-and-testing.md", "a", "b"),
                                         ("scripts/node_watch.py", "a", "b"),
                                         ("README.md", "a", "b")]))

    def test_source_and_dependency_changes_are_code(self):
        self.assertTrue(w.code_changed([("src/status.rs", "a", "b")]))
        self.assertTrue(w.code_changed([("crates/dsync-ptp/src/ptp_phase_lock.rs", "a", "b")]))
        self.assertTrue(w.code_changed([("Cargo.lock", LOCK_OLD,
                                         LOCK_NEW.replace('"1.0.90"', '"1.0.91"'))]))
        self.assertTrue(w.code_changed([("Cargo.toml", TOML_OLD,
                                         TOML_NEW.replace('anyhow = "1.0"', 'anyhow = "1.1"'))]))

    def test_the_grade_asks_the_code_debt_only_for_an_older_version(self):
        asked = []

        def debt(have, latest):
            asked.append((have, latest))
            return False

        self.assertEqual(w.grade(with_(version="1.35.2"), "1.35.3", False, True, debt), ("OK", []))
        self.assertEqual(asked, [("1.35.2", "1.35.3")])
        self.assertEqual(w.grade(with_(version="1.35.3"), "1.35.3", False, True, debt), ("OK", []))
        self.assertEqual(len(asked), 1, "a current node needs no diff")
        self.assertEqual(w.grade(with_(version="1.35.1"), "1.35.3", False, True,
                                 lambda h, l: True),
                         ("ALARM", ["version 1.35.1 < latest code 1.35.3"]))

    def test_code_debt_reads_the_tags_of_a_real_repo(self):
        with tempfile.TemporaryDirectory() as repo:
            def git(*args):
                subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@t",
                                *args], check=True, capture_output=True)

            def release(ver, files):
                for path, text in files.items():
                    full = os.path.join(repo, path)
                    os.makedirs(os.path.dirname(full), exist_ok=True)
                    with open(full, "w") as f:
                        f.write(text)
                git("add", "-A")
                git("commit", "-qm", ver)
                git("tag", "v" + ver)

            git("init", "-q")
            release("1.0.0", {"Cargo.toml": TOML_OLD, "src/a.rs": "fn a() {}\n"})
            release("1.0.1", {"Cargo.toml": TOML_NEW, "docs/x.md": "docs\n"})
            release("1.0.2", {"Cargo.toml": TOML_NEW.replace("1.35.3", "1.35.4"),
                              "src/a.rs": "fn a() { b() }\n"})
            self.assertFalse(w.code_debt(repo, "1.0.0", "1.0.1"))
            self.assertTrue(w.code_debt(repo, "1.0.1", "1.0.2"))
            self.assertTrue(w.code_debt(repo, "1.0.0", "1.0.2"))
            self.assertTrue(w.code_debt(repo, "0.9.0", "1.0.1"), "an unknown tag is debt")


FOH_ID = "00:1d:c1:08:02:14"
FOH_UUID = [0, 29, 193, 8, 2, 20]


class GmCheck(unittest.TestCase):
    """#188 + owner 8.12.2026: a node whose GM clock id is not its site leader's alarms once the
    mismatch has held for GM_HOLD_S. PTP compares clock identity, never an address."""

    def test_the_leaders_clock_id_needs_no_alarm_and_clears_the_timer(self):
        # resolume-pp false-alarmed ~3 h on a fixed 10.77.7.200 while .104 was the real leader.
        s = with_(gm_source_ip="10.77.7.104", gm_uuid=FOH_UUID)
        self.assertEqual(w.gm_hold(s, FOH_ID, 100.0, 500.0), (None, None))
        self.assertEqual(w.gm_hold(s, FOH_ID.upper(), None, 500.0), (None, None))

    def test_another_clock_alarms_only_after_it_held_a_minute_naming_the_leader(self):
        s = with_(gm_source_ip="10.77.7.200", gm_uuid=[0, 29, 193, 8, 9, 9])
        self.assertEqual(w.gm_hold(s, FOH_ID, None, 1000.0), (1000.0, None))
        self.assertEqual(w.gm_hold(s, FOH_ID, 1000.0, 1059.0), (1000.0, None))
        self.assertEqual(
            w.gm_hold(s, FOH_ID, 1000.0, 1061.0, "foh-abl-yamaha-accelerator"),
            (1000.0, "GM 00:1d:c1:08:09:09 (10.77.7.200) != expected "
                     "foh-abl-yamaha-accelerator 00:1d:c1:08:02:14 for 61 s"))

    def test_no_gm_at_all_is_a_mismatch(self):
        self.assertEqual(w.gm_hold(with_(gm_source_ip=None, gm_uuid=None), FOH_ID, 0.0, 120.0),
                         (0.0, "GM none (none) != expected 00:1d:c1:08:02:14 for 120 s"))

    def test_a_node_without_an_expected_gm_or_status_is_not_checked(self):
        self.assertEqual(w.gm_hold(with_(gm_uuid=[1, 2, 3, 4, 5, 6]), None, 5.0, 500.0),
                         (None, None))
        self.assertEqual(w.gm_hold(None, FOH_ID, 5.0, 500.0), (None, None))

    def test_the_gm_alarm_joins_the_grade(self):
        self.assertEqual(w.with_gm_reason(("OK", []), "GM x != expected y for 61 s"),
                         ("ALARM", ["GM x != expected y for 61 s"]))
        self.assertEqual(w.with_gm_reason(("ALARM", ["not locked"]), "GM x"),
                         ("ALARM", ["not locked", "GM x"]))
        self.assertEqual(w.with_gm_reason(("SKIP", ["away"]), None), ("SKIP", ["away"]))


GOOD_CONFIG = ('{"sites": {"snv-rig": {"leader": "foh-abl-yamaha-accelerator",'
               ' "devices_url": "http://dc.example:1/api/devices"},'
               ' "pp": {"leader": "dante-ptp", "devices_url": null}},'
               ' "node_site": {"resolume-pp": "snv-rig", "linux-pp": "pp"}}')


class GmConfigFile(unittest.TestCase):
    """The config names leaders by Dante device name and maps each node to a site (owner
    8.12.2026: no IPs, no fixed clock ids; resolume-pp and dsg move between sites)."""

    def _load(self, text):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "watch.json")
            with open(path, "w") as f:
                f.write(text)
            return w.load_gm_config(path)

    def test_a_good_config_loads(self):
        cfg = self._load(GOOD_CONFIG)
        self.assertEqual(cfg.sites["snv-rig"],
                         w.Site("foh-abl-yamaha-accelerator", "http://dc.example:1/api/devices"))
        self.assertEqual(cfg.sites["pp"], w.Site("dante-ptp", None))
        self.assertEqual(cfg.nodes, {"resolume-pp": "snv-rig", "linux-pp": "pp"})

    def test_node_addr_overrides_the_roster_address(self):
        # linux-pp.lan does not resolve on dev1; dsg moved sites (8.12.2026).
        cfg = self._load(GOOD_CONFIG[:-1] + ', "node_addr": {"linux-pp": "100.64.0.9"}}')
        roster = w.with_addrs([w.Node("linux-pp", "linux-pp.lan"), w.Node("mbc", "mbc.lan")],
                              cfg.addrs)
        self.assertEqual([(n.name, n.addr) for n in roster],
                         [("linux-pp", "100.64.0.9"), ("mbc", "mbc.lan")])
        self.assertEqual(self._load(GOOD_CONFIG).addrs, {})
        self.assertEqual(w.with_addrs([w.Node("a", "b")], None), [w.Node("a", "b")])
        with self.assertRaises(ValueError):
            self._load(GOOD_CONFIG[:-1] + ', "node_addr": {"linux-pp": ""}}')

    def test_a_missing_file_fails_loud(self):
        with tempfile.TemporaryDirectory() as d:
            with self.assertRaises(OSError):
                w.load_gm_config(os.path.join(d, "watch.json"))

    def test_a_malformed_config_fails_loud(self):
        bad = [
            "{", "[]", "{}",
            '{"sites": {}, "node_site": {}}',
            '{"sites": {"a": {"leader": "n", "devices_url": "ftp://x"}}, "node_site": {}}',
            '{"sites": {"a": {"leader": 7, "devices_url": null}}, "node_site": {}}',
            '{"sites": {"a": {"leader": "n", "devices_url": null}}, "node_site": {"m": "b"}}',
            '{"devices_url": "http://x", "site_leader": {"a": "n"}, "node_site": {}}',
            '{"expected_gm": {"mbc": "10.77.7.104"}}',
        ]
        for text in bad:
            with self.subTest(text=text):
                with self.assertRaises(ValueError):
                    self._load(text)


def device(name, cid=FOH_ID, read_at=1000.0):
    return {"name": name, "clock": {"id": cid, "leader": True}, "read_at": read_at}


class ResolveLeaders(unittest.TestCase):
    """dcontroller /api/devices: name -> .clock.id, fresh by .read_at (dstack 8.12.2026)."""

    def test_a_fresh_named_device_resolves_to_its_clock_id(self):
        body = {"devices": [device("foh-abl-yamaha-accelerator", FOH_ID.upper()), device("x")]}
        self.assertEqual(w.resolve_leaders(body, {"foh-abl-yamaha-accelerator"}, 1100.0),
                         ({"foh-abl-yamaha-accelerator": FOH_ID}, {}))

    def test_missing_stale_or_idless_devices_are_named_problems(self):
        body = {"devices": [device("old", read_at=0.0), device("noid", cid=None)]}
        ids, problems = w.resolve_leaders(body, {"old", "noid", "gone"}, 1000.0)
        self.assertEqual(ids, {})
        self.assertIn("stale", problems["old"])
        self.assertIn("no clock id", problems["noid"])
        self.assertIn("not in dcontroller", problems["gone"])

    def test_a_body_without_devices_names_every_leader(self):
        self.assertEqual(w.resolve_leaders({"error": "x"}, {"a"}, 0.0),
                         ({}, {"a": "dcontroller answered without .devices[]"}))

    def test_each_node_gets_its_sites_leader_or_an_unresolved_reason(self):
        cfg = w.GmConfig({"snv-rig": w.Site("foh", "http://x"), "pp": w.Site("dante-ptp", None)},
                         {"resolume-pp": "snv-rig", "linux-pp": "pp"})
        ids, problems = {"foh": FOH_ID}, {"dante-ptp": "not in dcontroller's device list"}
        self.assertEqual(w.expected_for("resolume-pp", cfg, ids, problems), (FOH_ID, "foh", None))
        self.assertEqual(w.expected_for("linux-pp", cfg, ids, problems),
                         (None, "dante-ptp",
                          "GM leader dante-ptp (pp) unresolved: not in dcontroller's device list"))
        self.assertEqual(w.expected_for("alex-nb", cfg, ids, problems), (None, None, None))

    def test_each_site_is_read_from_its_own_dcontroller(self):
        # dstack 8.12.2026: PP runs its own dcontroller, not reachable from dev1 yet.
        cfg = w.GmConfig({"snv-rig": w.Site("foh", "http://snv"),
                          "pp": w.Site("dante-ptp", None),
                          "down": w.Site("other", "http://down")}, {})
        seen = []

        def fetch(url):
            seen.append(url)
            if url == "http://down":
                raise OSError("refused")
            return {"devices": [device("foh", read_at=1000.0)]}

        ids, problems = w.resolve_sites(cfg, fetch, 1010.0)
        self.assertEqual(ids, {"foh": FOH_ID})
        self.assertEqual(problems["dante-ptp"], "no dcontroller URL for site pp yet")
        self.assertEqual(problems["other"], "dcontroller of site down unreadable: refused")
        self.assertEqual(sorted(seen), ["http://down", "http://snv"])


class Dedup(unittest.TestCase):
    def test_the_key_holds_within_a_bucket_and_changes_on_the_next(self):
        t = 1_000_000 * 600.0
        self.assertEqual(w.dedup_key("mbc", t), w.dedup_key("mbc", t + 599))
        self.assertNotEqual(w.dedup_key("mbc", t), w.dedup_key("mbc", t + 600))
        self.assertNotEqual(w.dedup_key("mbc", t), w.dedup_key("fohabl", t))


class Roster(unittest.TestCase):
    def test_the_roster_is_the_eight_dsync_nodes_and_only_two_travel(self):
        """#183: the iemmixer box (iem-gen3.lan, FOH rack, fixed) is dsync's too; dstack 15.11:
        so is dsg (dasio's test PC), fixed; #198: its DHCP lease moved it off 10.77.7.108, so
        it now has a static lease and the name dsg.lan (network#10). #195: iem-snv was sold (17.11.2026) and is no longer watched.
        #202: linux-pp (PP's presenter, the twin of companion-snv) runs dsync since 18.11.2026;
        it stays at PP, read by its name linux-pp.lan (mikrotik, flips with pp-dns-switch)."""
        self.assertEqual([n.name for n in w.ROSTER],
                         ["mbc", "fohabl", "companion-snv", "iemmixer", "dsg",
                          "alex-nb", "resolume-pp", "linux-pp"])
        self.assertEqual(w.ROSTER[3].addr, "iem-gen3.lan")
        self.assertEqual(w.ROSTER[4].addr, "dsg.lan")
        self.assertEqual(w.ROSTER[7].addr, "linux-pp.lan")
        self.assertEqual({n.name for n in w.ROSTER if n.travel}, {"alex-nb", "resolume-pp"})

    def test_the_alert_names_node_address_and_reasons(self):
        self.assertEqual(w.alert_text(w.ROSTER[0], ["not locked", "mode ACQ"]),
                         "dsync watch: mbc (mbc.lan) ALARM: not locked; mode ACQ")


class LatestRelease(unittest.TestCase):
    """#179: under systemd the watch has no gh token (gh exits 4), so the latest release comes
    from the public `releases/latest` redirect, which needs no API and no token."""

    def test_the_redirect_location_names_the_latest_version(self):
        self.assertEqual(w.version_from_latest_location(
            "https://github.com/zbynekdrlik/dsync/releases/tag/v1.35.0"), "1.35.0")

    def test_a_location_that_is_not_a_release_tag_fails_loud(self):
        for loc in (None, "", "https://github.com/zbynekdrlik/dsync/releases",
                    "https://github.com/zbynekdrlik/dsync/releases/tag/latest"):
            with self.subTest(loc=loc), self.assertRaises(RuntimeError):
                w.version_from_latest_location(loc)


class Cli(unittest.TestCase):
    def test_unknown_arguments_are_a_usage_error(self):
        self.assertEqual(w.main(["--bogus"]), 2)


if __name__ == "__main__":
    unittest.main()
