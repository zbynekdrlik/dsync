use super::*;
use crate::clock_alarm::ClockAlarmStatus;

fn healthy() -> SyncStatus {
    SyncStatus {
        is_locked: true,
        mode: "LOCK".to_string(),
        ptp_phase_error_us: Some(3.0),
        version: "1.35.25".to_string(),
        schema: crate::status::STATUS_SCHEMA,
        ..Default::default()
    }
}

fn ip(s: &str) -> Ipv4Addr {
    s.parse().unwrap()
}

#[test]
fn a_locked_running_node_is_ok_with_no_problems_233() {
    assert_eq!(
        judge(&healthy(), LoopState::Running),
        (Health::Ok, Vec::<String>::new())
    );
}

#[test]
fn the_clock_alarm_is_bad_and_its_reason_is_the_problem_233() {
    let s = SyncStatus {
        is_locked: false,
        mode: "NTP-only".to_string(),
        clock_alarm: ClockAlarmStatus {
            active: true,
            since: Some(1),
            reason: "no PTP packet for 12 s".to_string(),
        },
        ..healthy()
    };
    let (h, p) = judge(&s, LoopState::Running);
    assert_eq!(h, Health::Bad);
    assert_eq!(p, vec!["no PTP clock: no PTP packet for 12 s".to_string()]);
}

#[test]
fn not_locked_without_an_alarm_is_warn_with_the_phase_error_233() {
    let s = SyncStatus {
        is_locked: false,
        mode: "PROD".to_string(),
        ptp_phase_error_us: Some(-212.4),
        ..healthy()
    };
    let (h, p) = judge(&s, LoopState::Running);
    assert_eq!(h, Health::Warn);
    assert_eq!(
        p,
        vec!["not locked: phase error -212 µs (mode PROD)".to_string()]
    );
}

#[test]
fn a_stopped_loop_is_bad_even_when_the_snapshot_reads_locked_233() {
    let (h, p) = judge(
        &healthy(),
        LoopState::Stopped {
            ago: Duration::from_secs(9),
        },
    );
    assert_eq!(h, Health::Bad);
    assert_eq!(
        p,
        vec!["the sync loop stopped: last iteration 9 s ago, this status is stale".to_string()]
    );
}

#[test]
fn a_loop_not_started_yet_is_warn_and_not_also_not_locked_233() {
    let s = SyncStatus {
        is_locked: false,
        ..SyncStatus::default()
    };
    let (h, p) = judge(&s, LoopState::NotStarted);
    assert_eq!(h, Health::Warn);
    assert_eq!(
        p,
        vec!["starting: the sync loop has not run yet".to_string()]
    );
}

#[test]
fn each_warn_condition_is_warn_and_named_233() {
    let cases: Vec<(SyncStatus, &str)> = vec![
        (
            SyncStatus {
                ntp_failed: true,
                ntp_age_s: Some(400),
                ..healthy()
            },
            "UTC alignment not maintained: last NTP reading 400 s ago",
        ),
        (
            SyncStatus {
                ntp_step_storm: true,
                ntp_steps_last_hour: Some(150),
                ..healthy()
            },
            "NTP step storm: 150 steps in the last hour (the frequency reference is degraded)",
        ),
        (
            SyncStatus {
                date_correction_falling_behind: true,
                ..healthy()
            },
            "the fleet date correction is falling behind",
        ),
        (
            SyncStatus {
                gm_allowlist_fail_open: true,
                gm_allowlist_unresolved: vec!["foh-gm.lan".to_string()],
                ..healthy()
            },
            "gm_allowlist fails open (no entry works, any grandmaster is accepted): foh-gm.lan",
        ),
        (
            SyncStatus {
                ntp_server_unsynchronized: true,
                ..healthy()
            },
            "the NTP master's wall is not placed yet (it answers unsynchronized)",
        ),
    ];
    for (s, text) in cases {
        assert_eq!(
            judge(&s, LoopState::Running),
            (Health::Warn, vec![text.to_string()]),
            "{}",
            text
        );
    }
}

#[test]
fn bad_beats_warn_and_bad_problems_come_first_233() {
    let s = SyncStatus {
        ntp_failed: true,
        clock_alarm: ClockAlarmStatus {
            active: true,
            since: Some(1),
            reason: String::new(),
        },
        ..healthy()
    };
    let (h, p) = judge(&s, LoopState::Running);
    assert_eq!(h, Health::Bad);
    assert_eq!(p[0], "no PTP clock");
    assert_eq!(p.len(), 2);
}

#[test]
fn loop_state_follows_the_heartbeat_age_233() {
    assert_eq!(LoopState::from_age(None), LoopState::NotStarted);
    assert_eq!(
        LoopState::from_age(Some(Duration::from_millis(500))),
        LoopState::Running
    );
    assert_eq!(
        LoopState::from_age(Some(LOOP_STALE_AFTER)),
        LoopState::Running
    );
    let ago = LOOP_STALE_AFTER + Duration::from_millis(1);
    assert_eq!(LoopState::from_age(Some(ago)), LoopState::Stopped { ago });
}

#[test]
fn rig_addresses_leave_out_loopback_link_local_and_tailscale_233() {
    assert!(is_rig_address(ip("10.77.7.109")));
    assert!(is_rig_address(ip("192.168.1.20")));
    assert!(is_rig_address(ip("100.63.255.255")));
    assert!(is_rig_address(ip("100.128.0.1")));
    assert!(!is_rig_address(ip("127.0.0.1")));
    assert!(!is_rig_address(ip("169.254.10.2")));
    assert!(!is_rig_address(ip("0.0.0.0")));
    assert!(!is_rig_address(ip("100.64.0.1")));
    assert!(!is_rig_address(ip("100.104.8.125")));
    assert!(!is_rig_address(ip("100.127.255.255")));
}

#[test]
fn the_mediabox_identity_file_wins_over_the_config_233() {
    let file = r#"{"name": "mediabox-besiedka-snv", "venue": "snv", "addresses": ["10.77.8.40", "127.0.0.1", "10.77.7.40"]}"#;
    let config = MachineConfig {
        name: Some("other".to_string()),
        addresses: None,
    };
    let (m, problem) = resolve_machine(Some(file), Some(&config), &[ip("10.0.0.9")]);
    assert_eq!(problem, None);
    assert_eq!(m.name.as_deref(), Some("mediabox-besiedka-snv"));
    assert_eq!(m.addresses, vec![ip("10.77.7.40"), ip("10.77.8.40")]);
}

#[test]
fn an_identity_file_without_addresses_takes_the_local_rig_addresses_233() {
    let file = r#"{"name": "cam2", "venue": "snv"}"#;
    let local = [
        ip("127.0.0.1"),
        ip("10.77.8.12"),
        ip("100.90.1.2"),
        ip("10.77.7.12"),
    ];
    let (m, _) = resolve_machine(Some(file), None, &local);
    assert_eq!(m.name.as_deref(), Some("cam2"));
    assert_eq!(m.addresses, vec![ip("10.77.7.12"), ip("10.77.8.12")]);
}

#[test]
fn without_an_identity_file_the_config_names_the_machine_233() {
    let config = MachineConfig {
        name: Some(" mbc-snv ".to_string()),
        addresses: Some(vec![ip("10.77.8.5"), ip("169.254.1.1")]),
    };
    let (m, problem) = resolve_machine(None, Some(&config), &[ip("10.0.0.9")]);
    assert_eq!(problem, None);
    assert_eq!(m.name.as_deref(), Some("mbc-snv"));
    assert_eq!(m.addresses, vec![ip("10.77.8.5")]);
}

#[test]
fn no_configured_name_is_null_never_the_hostname_233() {
    let (m, problem) = resolve_machine(None, None, &[ip("10.77.8.5")]);
    assert_eq!(problem, None);
    assert_eq!(m.name, None);
    assert_eq!(m.addresses, vec![ip("10.77.8.5")]);
    let blank = MachineConfig {
        name: Some("  ".to_string()),
        addresses: None,
    };
    assert_eq!(resolve_machine(None, Some(&blank), &[]).0.name, None);
}

#[test]
fn an_unusable_identity_file_is_a_problem_and_the_config_is_used_233() {
    let config = MachineConfig {
        name: Some("fohabl".to_string()),
        addresses: None,
    };
    let (m, problem) = resolve_machine(Some("{not json"), Some(&config), &[]);
    assert_eq!(m.name.as_deref(), Some("fohabl"));
    assert!(problem
        .as_deref()
        .is_some_and(|p| p.starts_with("/etc/mediabox/machine.json is not valid")));
    let (_, empty) = resolve_machine(Some(r#"{"name": ""}"#), Some(&config), &[]);
    assert_eq!(
        empty.as_deref(),
        Some("/etc/mediabox/machine.json has an empty name")
    );
}

fn ctx(loop_state: LoopState, machine_problem: Option<String>) -> ContractContext {
    ContractContext {
        run_id: "abc-1".to_string(),
        loop_state,
        machine: Machine {
            name: Some("companion-snv".to_string()),
            addresses: vec![ip("10.77.8.30")],
        },
        machine_problem,
    }
}

#[test]
fn the_envelope_keeps_every_status_field_and_adds_the_contract_233() {
    let s = healthy();
    let plain: serde_json::Value = serde_json::from_slice(&s.to_json_bytes().unwrap()).unwrap();
    let env: serde_json::Value =
        serde_json::from_slice(&envelope(&s, &ctx(LoopState::Running, None)).unwrap()).unwrap();
    for (k, v) in plain.as_object().unwrap() {
        assert_eq!(env.get(k), Some(v), "field {} kept as /status serves it", k);
    }
    assert_eq!(env["app"], "dsync");
    assert_eq!(env["version"], "1.35.25");
    assert_eq!(env["run_id"], "abc-1");
    assert_eq!(env["health"], "ok");
    assert_eq!(env["problems"], serde_json::json!([]));
    assert_eq!(env["contract"], 2);
    assert_eq!(
        env["machine"],
        serde_json::json!({"name": "companion-snv", "addresses": ["10.77.8.30"]})
    );
    assert_eq!(env["state"], "on");
    assert_eq!(env["switchable"], false);
}

#[test]
fn a_machine_problem_makes_an_ok_node_warn_and_is_listed_233() {
    let env: serde_json::Value = serde_json::from_slice(
        &envelope(
            &healthy(),
            &ctx(LoopState::Running, Some("machine.json bad".to_string())),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(env["health"], "warn");
    assert_eq!(env["problems"], serde_json::json!(["machine.json bad"]));
}

#[test]
fn a_run_id_differs_between_two_starts_233() {
    let a = new_run_id();
    std::thread::sleep(Duration::from_millis(2));
    let b = new_run_id();
    assert_ne!(a, b);
    assert!(a.ends_with(&format!("-{:x}", std::process::id())));
}

#[test]
fn the_api_paths_route_by_the_contract_233() {
    let r = |line: &str| api_route(format!("{}\r\nHost: x\r\n\r\n", line).as_bytes());
    assert_eq!(r("GET /api/status HTTP/1.1"), ApiRoute::Status);
    assert_eq!(r("GET /api/status/?x=1 HTTP/1.1"), ApiRoute::Status);
    assert_eq!(r("POST /api/status HTTP/1.1"), ApiRoute::WrongMethod);
    assert_eq!(r("PUT /api/state HTTP/1.1"), ApiRoute::StateRefused);
    assert_eq!(r("GET /api/state HTTP/1.1"), ApiRoute::WrongMethod);
    for path in [
        "/api/config",
        "/api/schema",
        "/api/sources",
        "/api/ws",
        "/api",
    ] {
        assert_eq!(
            r(&format!("GET {} HTTP/1.1", path)),
            ApiRoute::NotFound,
            "{}",
            path
        );
    }
    assert_eq!(r("PUT /api/config HTTP/1.1"), ApiRoute::NotFound);
    for path in ["/status", "/", "/apistatus", "/ui-usage/summary"] {
        assert_eq!(
            r(&format!("GET {} HTTP/1.1", path)),
            ApiRoute::NotApi,
            "{}",
            path
        );
    }
    assert_eq!(api_route(b""), ApiRoute::NotApi);
}
