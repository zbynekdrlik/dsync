//! dsync#241: dstack's filter lets only programs in `dleg.slice` send on the Dante leg, so every
//! Linux installer writes the dsync unit into that slice.

/// The `key = value` lines of `section` in the systemd unit the script writes as a heredoc.
fn unit_section<'a>(script: &'a str, section: &str) -> Vec<&'a str> {
    let unit = script
        .split_once("<<EOF")
        .and_then(|(_, rest)| rest.split_once("\nEOF\n"))
        .expect("the unit heredoc")
        .0;
    unit.lines()
        .skip_while(|l| *l != section)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .collect()
}

#[test]
fn both_linux_installers_put_dsync_in_the_dante_leg_slice_241() {
    for (name, script) in [
        ("install.sh", include_str!("../install.sh")),
        ("setup.sh", include_str!("../setup.sh")),
    ] {
        // A Windows checkout has CRLF line ends.
        let script = script.replace("\r\n", "\n");
        let service = unit_section(&script, "[Service]");
        assert!(
            service.iter().any(|l| l.starts_with("ExecStart=")),
            "{name}: not the dsync unit: {service:?}"
        );
        let slices: Vec<_> = service.iter().filter(|l| l.starts_with("Slice=")).collect();
        assert_eq!(slices, [&"Slice=dleg.slice"], "{name}");
    }
}
