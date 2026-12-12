use super::*;

const DAY: i64 = 86_400;

#[test]
fn a_use_counts_and_sets_first_last_and_the_day_228() {
    let mut b = UsageBook::default();
    b.record("restart_service", "click", 10 * DAY + 5).unwrap();
    b.record("restart_service", "click", 10 * DAY + 50).unwrap();
    b.record("restart_service", "click", 12 * DAY).unwrap();
    let c = &b.controls["restart_service"];
    assert_eq!(c.count, 3);
    assert_eq!(c.first_ts, 10 * DAY + 5);
    assert_eq!(c.last_ts, 12 * DAY);
    assert_eq!(c.days.len(), 2);
    assert_eq!(c.actions["click"], 3);
}

#[test]
fn days_older_than_the_keep_window_are_dropped_but_the_count_stays_228() {
    let mut b = UsageBook::default();
    b.record("quit", "click", 0).unwrap();
    b.record("quit", "click", KEEP_DAYS * DAY).unwrap();
    let c = &b.controls["quit"];
    assert_eq!(c.count, 2);
    assert_eq!(c.days.iter().copied().collect::<Vec<_>>(), vec![KEEP_DAYS]);
    assert_eq!(c.first_ts, 0);
}

#[test]
fn bad_ids_are_refused_and_record_nothing_228() {
    let mut b = UsageBook::default();
    for bad in ["", "Restart Service", "a-b", "ž", &"x".repeat(65)] {
        assert!(b.record(bad, "click", 0).is_err(), "{:?}", bad);
        assert!(b.record("quit", bad, 0).is_err(), "{:?}", bad);
    }
    assert!(b.controls.is_empty());
    assert!(valid_id("check_for_updates"));
    assert!(valid_id(&"x".repeat(64)));
}

#[test]
fn the_summary_names_each_control_with_its_counts_228() {
    let mut b = UsageBook::default();
    b.record("open_log_file", "click", 3 * DAY).unwrap();
    b.record("open_log_file", "click", 4 * DAY).unwrap();
    let s = b.summary();
    assert_eq!(s["keep_days"], KEEP_DAYS);
    let c = &s["controls"]["open_log_file"];
    assert_eq!(c["count"], 2);
    assert_eq!(c["distinct_days"], 2);
    assert_eq!(c["first_ts"], 3 * DAY);
    assert_eq!(c["last_ts"], 4 * DAY);
    assert_eq!(c["actions"]["click"], 2);
}

#[test]
fn routes_by_method_and_path_228() {
    assert_eq!(route(b"POST /ui-usage HTTP/1.1\r\n"), UsageRoute::Record);
    assert_eq!(
        route(b"POST /ui-usage/?x=1 HTTP/1.1\r\n"),
        UsageRoute::Record
    );
    assert_eq!(
        route(b"GET /ui-usage HTTP/1.1\r\n"),
        UsageRoute::WrongMethod
    );
    assert_eq!(
        route(b"GET /ui-usage/summary HTTP/1.1\r\n"),
        UsageRoute::Summary
    );
    assert_eq!(
        route(b"POST /ui-usage/summary HTTP/1.1\r\n"),
        UsageRoute::WrongMethod
    );
    assert_eq!(route(b"GET /status HTTP/1.1\r\n"), UsageRoute::None);
    assert_eq!(route(b"GET / HTTP/1.1\r\n"), UsageRoute::None);
    assert_eq!(route(b""), UsageRoute::None);
}

#[test]
fn the_post_body_gives_the_control_and_the_action_228() {
    let req = b"POST /ui-usage HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n{\"control\":\"quit\",\"action\":\"click\"}";
    assert_eq!(
        parse_post(req).unwrap(),
        ("quit".to_string(), "click".to_string())
    );
    let no_action = b"POST /ui-usage HTTP/1.1\r\n\r\n{\"control\":\"quit\"}";
    assert_eq!(parse_post(no_action).unwrap().1, "click");
    assert!(parse_post(b"POST /ui-usage HTTP/1.1\r\n\r\nnot json").is_err());
    assert!(parse_post(b"POST /ui-usage HTTP/1.1\r\n").is_err());
}

#[test]
fn the_store_saves_and_a_new_store_reads_it_back_228() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-usage.json");
    let s = UsageStore::load(Some(path.clone()));
    s.record("edit_configuration", "click", 7 * DAY).unwrap();
    assert!(s.record("Bad Id", "click", 7 * DAY).is_err());
    let again = UsageStore::load(Some(path));
    assert_eq!(
        again.summary()["controls"]["edit_configuration"]["count"],
        1
    );
    assert!(again.summary()["controls"].get("Bad Id").is_none());
}

#[test]
fn a_bad_file_starts_empty_and_is_kept_aside_228() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ui-usage.json");
    std::fs::write(&path, b"{ not a book").unwrap();
    let s = UsageStore::load(Some(path.clone()));
    assert_eq!(s.summary()["controls"], serde_json::json!({}));
    assert!(dir.path().join("ui-usage.json.bad").exists());
    s.record("quit", "click", 0).unwrap();
    assert!(path.exists());
}
