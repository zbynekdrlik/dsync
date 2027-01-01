//! dsync#206 — the unpinned startup open.

use super::*;
use anyhow::anyhow;

#[derive(Debug, PartialEq)]
enum Net {
    Open(&'static str),
    Unopened,
}

#[test]
fn an_open_that_works_is_used_and_nothing_is_reported_206() {
    let got = open_unpinned(|| Ok(Net::Open("eth0")), || Net::Unopened).expect("a start");
    assert_eq!(got.network, Net::Open("eth0"));
    assert_eq!(got.not_open, None);
}

#[test]
fn a_device_missing_at_boot_starts_unopened_and_names_it_never_ends_the_loop_206() {
    // mbc-snv's boot (19.11.2026): Npcap listed only the loopback device.
    let got = open_unpinned(
        || -> Result<Net> {
            Err(anyhow!(
                "Interface '{{CC545DEA-6E37-4FF6-A98E-0297BB71B85A}}' not found. Available: \
                 [\"\\\\Device\\\\NPF_Loopback\"]"
            ))
        },
        || Net::Unopened,
    )
    .expect("a missing device must never end the startup");
    assert_eq!(got.network, Net::Unopened);
    let why = got.not_open.expect("the reason is kept for the alarm");
    assert!(
        why.contains("CC545DEA-6E37-4FF6-A98E-0297BB71B85A"),
        "{why}"
    );
}

/// dsync#260: with no network target before it, dsync can start long before any card has an
/// address (a pulled cable). Each look must reach systemd's bounded READY (#193), or the unit's
/// 120 s start limit ends dsync and holds everything ordered after it.
#[test]
fn a_start_without_any_address_reports_every_look_and_takes_the_first_card_260() {
    let (mut looks, mut pauses) = (0, 0);
    let mut reasons = Vec::new();
    let found = wait_for_default(
        || {
            looks += 1;
            if looks < 4 {
                Err(anyhow::anyhow!("No suitable IPv4 interface found"))
            } else {
                Ok("eth0")
            }
        },
        || true,
        |why| reasons.push(why.to_string()),
        || pauses += 1,
    );
    assert_eq!((found, pauses), (Some("eth0"), 3));
    assert_eq!(reasons.len(), 3, "{reasons:?}");
    assert!(reasons[0].contains("no network card has an IPv4 address yet"));
}

#[test]
fn a_stop_ends_the_wait_for_an_address_260() {
    let found: Option<()> = wait_for_default(
        || Err(anyhow::anyhow!("none")),
        || false,
        |_| {},
        || panic!("no pause after a stop"),
    );
    assert!(found.is_none());
}
