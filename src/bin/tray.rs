#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `dsync-tray`: the clock-state icon in the system tray (Windows and Linux).
//!
//! The icon, its lock and its loop are `wstack-tray`'s (dsync#249), the picture, the texts and the
//! notifications are `dsync::tray_view`'s. Here is what is left: the menu, where the status is read,
//! and what a line of the menu does. Built with the `tray` feature:
//! `cargo build --release --features tray --bin dsync-tray`.

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    println!("dsync-tray runs on Windows and Linux only.");
}

#[cfg(any(windows, target_os = "linux"))]
fn main() -> std::process::ExitCode {
    app::main()
}

#[cfg(any(windows, target_os = "linux"))]
mod app {
    #[cfg(target_os = "linux")]
    use super::linux as system;
    #[cfg(windows)]
    use super::windows as system;
    use dsync::tray_view::{self, Action, IconSpec, SteadyIcon, TrayStatus, TrayTexts};
    use std::ops::ControlFlow;
    use std::process::ExitCode;
    use std::time::Instant;
    use wstack_tray::{Ended, Line, Picture, Shown, Tray};

    const VERSION: &str = env!("CARGO_PKG_VERSION");
    /// One icon of this name runs in a session. On Linux it is also the name of the lock file, the
    /// one that the icon before 2.0 took.
    const NAME: &str = "dsync-tray";

    /// The three status lines, on Windows the service's actions, and Quit.
    fn menu(
        texts: &TrayTexts,
        is_running: bool,
        upgrade: Option<&str>,
        has_actions: bool,
    ) -> Vec<Line<Action>> {
        let does = |text: &str, action| Line::Does(text.to_string(), action);
        let mut menu = vec![
            Line::Text(texts.status_line.clone()),
            Line::Text(texts.mode_line.clone()),
            Line::Text(texts.gm_line.clone()),
            Line::Gap,
        ];
        if has_actions {
            menu.extend(if is_running {
                [
                    does("Restart Service", Action::RestartService),
                    does("Stop Service", Action::StopService),
                ]
            } else {
                [
                    Line::Text("Restart Service".to_string()),
                    does("Start Service", Action::StartService),
                ]
            });
            menu.extend([
                Line::Gap,
                does("Open Log File", Action::OpenLogFile),
                does("View Live Log", Action::ViewLiveLog),
                does("Edit Configuration", Action::EditConfiguration),
                Line::Gap,
                match upgrade {
                    Some(version) => does(&format!("Upgrade to {}", version), Action::Upgrade),
                    None => does("Check for Updates...", Action::Upgrade),
                },
                Line::Gap,
            ]);
        }
        menu.push(does("Quit", Action::Quit));
        menu
    }

    /// The ring in steps of a twentieth: so there are few pictures, and the system keeps those that
    /// it has. When it moves is `SteadyIcon`'s.
    fn picture(spec: &IconSpec) -> Picture {
        let spec = IconSpec {
            pulse: (spec.pulse * 20.0).round() / 20.0,
            ..*spec
        };
        Picture::rgba(tray_view::ICON_SIZE, tray_view::render_icon_rgba(&spec))
    }

    /// Until the first reading. The service is taken to run: that is what a tray finds.
    fn connecting() -> Shown<Action> {
        let texts = tray_view::connecting_texts(VERSION);
        Shown {
            picture: picture(&IconSpec::connecting()),
            menu: menu(&texts, true, None, cfg!(windows)),
            over: texts.tooltip,
        }
    }

    /// One reading (`None` = the daemon does not answer) and the newer version, if there is one.
    pub fn shown(
        status: Option<&TrayStatus>,
        upgrade: Option<&str>,
        steady: &mut SteadyIcon,
        now: Instant,
    ) -> Shown<Action> {
        let texts = match status {
            Some(status) => tray_view::status_texts(status, VERSION),
            None => tray_view::offline_texts(VERSION),
        };
        Shown {
            picture: picture(&steady.next(status, upgrade.is_some(), now)),
            menu: menu(&texts, status.is_some(), upgrade, cfg!(windows)),
            over: texts.tooltip,
        }
    }

    pub fn main() -> ExitCode {
        let filter = env_logger::Env::default().default_filter_or("info");
        env_logger::Builder::from_env(filter).init();
        // The daemon's own config names a non-default `http_status.port`.
        let config = std::fs::read_to_string(tray_view::config_path()).ok();
        let endpoint = tray_view::status_endpoint_from_config(config.as_deref());
        log::info!("v{}, the service's page is http://{}", VERSION, endpoint);

        let does = move |action: Action| {
            log::info!("chosen: {:?}", action);
            let sent = tray_view::report_click(action, endpoint);
            if action != Action::Quit {
                system::does(action);
                return ControlFlow::Continue(());
            }
            // The click is sent before the process ends (bounded by its timeouts).
            if let Some(sent) = sent {
                let _ = sent.join();
            }
            ControlFlow::Break(())
        };
        let tray = Tray::new(NAME, connecting()).title("dsync");
        match tray.run(system::look(endpoint), does) {
            Ok(Ended::ThereIsOne) => {
                log::info!("another instance is running");
                ExitCode::SUCCESS
            }
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                log::error!("no icon: {}", e);
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn words(menu: &[Line<Action>]) -> Vec<String> {
            let word = |line: &Line<Action>| match line {
                Line::Text(text) => format!("({text})"),
                Line::Gap => "-".to_string(),
                Line::Does(text, action) => format!("{text} = {action:?}"),
                other => panic!("not in dsync's menu: {other:?}"),
            };
            menu.iter().map(word).collect()
        }

        /// What a tray shows that has just started.
        fn first(status: Option<&TrayStatus>, upgrade: Option<&str>) -> Shown<Action> {
            shown(status, upgrade, &mut SteadyIcon::default(), Instant::now())
        }

        fn locked() -> TrayStatus {
            TrayStatus {
                mode: "NANO".to_string(),
                is_locked: true,
                gm_source_ip: Some([10, 0, 0, 7].into()),
                ..Default::default()
            }
        }

        #[test]
        fn a_running_service_can_be_restarted_and_stopped() {
            let texts = tray_view::status_texts(&locked(), VERSION);
            assert_eq!(
                words(&menu(&texts, true, None, true)),
                [
                    "(NANO | Drift: +0.0us/s)",
                    "(Mode: NANO | Adj: +0.0ppm)",
                    "(PTP Master: 10.0.0.7)",
                    "-",
                    "Restart Service = RestartService",
                    "Stop Service = StopService",
                    "-",
                    "Open Log File = OpenLogFile",
                    "View Live Log = ViewLiveLog",
                    "Edit Configuration = EditConfiguration",
                    "-",
                    "Check for Updates... = Upgrade",
                    "-",
                    "Quit = Quit",
                ]
            );
        }

        #[test]
        fn a_stopped_service_can_only_be_started_and_the_menu_keeps_its_shape() {
            let on = menu(&tray_view::status_texts(&locked(), "2"), true, None, true);
            let off = menu(&tray_view::offline_texts("2"), false, Some("v3.0.0"), true);
            let words = words(&off);
            assert_eq!(words[0], "(Service Offline)");
            assert_eq!(
                words[4..6],
                ["(Restart Service)", "Start Service = StartService"]
            );
            assert_eq!(words[11], "Upgrade to v3.0.0 = Upgrade");
            assert_eq!(on.len(), off.len());
        }

        #[test]
        fn a_menu_without_actions_has_the_status_and_quit() {
            let texts = tray_view::offline_texts("2");
            assert_eq!(
                words(&menu(&texts, false, None, false)),
                [
                    "(Service Offline)",
                    "(--)",
                    "(PTP Master: --)",
                    "-",
                    "Quit = Quit"
                ]
            );
        }

        #[test]
        fn a_drift_that_hardly_moves_keeps_the_picture() {
            let ring = |pulse| {
                picture(&IconSpec {
                    pulse,
                    ..IconSpec::plain(tray_view::RGB_NANO)
                })
            };
            assert_eq!(ring(0.21), ring(0.19));
            assert_ne!(ring(0.20), ring(0.30));
            assert_eq!(ring(0.02), ring(0.0));
        }

        #[test]
        fn a_wavering_drift_changes_the_words_and_not_the_picture() {
            let (mut steady, now) = (SteadyIcon::default(), Instant::now());
            let mut at = |rate| {
                let status = TrayStatus {
                    smoothed_rate_ppm: rate,
                    ..locked()
                };
                shown(Some(&status), None, &mut steady, now)
            };
            let (still, wavers) = (at(0.0), at(0.9));
            assert_eq!(still.picture, wavers.picture);
            assert_ne!(still.over, wavers.over);
        }

        #[test]
        fn a_daemon_that_does_not_answer_is_the_red_icon() {
            let offline = first(None, None);
            assert_eq!(
                offline.picture,
                picture(&IconSpec::plain(tray_view::RGB_OFFLINE))
            );
            assert_eq!(offline.over, format!("dsync v{VERSION}\nService Offline"));
            assert_ne!(first(Some(&locked()), None).picture, offline.picture);
            assert_ne!(first(None, Some("v3.0.0")).picture, offline.picture);
        }
    }
}

/// Linux: the status over HTTP and no actions. No notifications either: the Linux daemon
/// `notify-send`s the NO PTP CLOCK alarm itself (dsync#114).
#[cfg(target_os = "linux")]
mod linux {
    use dsync::tray_view::{self, Action, SteadyIcon};
    use std::net::SocketAddr;
    use std::time::{Duration, Instant};
    use wstack_tray::Shown;

    /// How long one reading may take.
    const PATIENCE: Duration = Duration::from_secs(1);

    pub fn look(endpoint: SocketAddr) -> impl FnMut() -> Shown<Action> + Send + 'static {
        let (mut before, mut steady) = (None, SteadyIcon::default());
        move || {
            let status = tray_view::fetch_status(endpoint, PATIENCE);
            let state = tray_view::tray_state(status.as_ref());
            if before.replace(state) != Some(state) {
                log::info!("the clock is {}", state.label());
            }
            super::app::shown(status.as_ref(), None, &mut steady, Instant::now())
        }
    }

    pub fn does(action: Action) {
        log::warn!("{:?} is not in the menu of Linux", action);
    }
}

/// Windows: the status over the named pipe, notifications, the look for a new version, and the
/// actions of the service.
#[cfg(windows)]
mod windows {
    use dsync::tray_view::{self, Action, Notices, SteadyIcon, TrayStatus};
    use serde::Deserialize;
    use std::fs::File;
    use std::io::{self, Read};
    use std::net::SocketAddr;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant};
    use tauri_winrt_notification::{Sound, Toast};
    use wstack_tray::Shown;

    const RELEASE: &str = "https://api.github.com/repos/zbynekdrlik/dsync/releases/latest";
    const FIRST_CHECK: Duration = Duration::from_secs(10);
    const NEXT_CHECK: Duration = Duration::from_secs(6 * 60 * 60);

    /// The daemon writes one status to whoever opens the pipe, closes it and opens the next one: a
    /// tray that comes in between, such as one of another session, tries again.
    const TRIES: u32 = 5;
    const NEXT_TRY: Duration = Duration::from_millis(30);
    /// `SECURITY_IDENTIFICATION`: whoever has the pipe may ask who reads it, not act as the user.
    const IDENTIFICATION: u32 = 0x0001_0000;

    fn read_status() -> io::Result<TrayStatus> {
        let mut tried = 1;
        loop {
            match read_once() {
                Err(_) if tried < TRIES => std::thread::sleep(NEXT_TRY),
                read => return read,
            }
            tried += 1;
        }
    }

    fn read_once() -> io::Result<TrayStatus> {
        let mut pipe = File::options()
            .read(true)
            .security_qos_flags(IDENTIFICATION)
            .open(r"\\.\pipe\dsync")?;
        let mut length = [0; 4];
        pipe.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > tray_view::MAX_RESPONSE_BYTES {
            return Err(io::Error::other(format!("a status of {} bytes", length)));
        }
        let mut json = vec![0; length];
        pipe.read_exact(&mut json)?;
        Ok(serde_json::from_slice(&json)?)
    }

    fn notify(title: &str, text: &str) {
        let toast = Toast::new(Toast::POWERSHELL_APP_ID);
        let toast = toast.title(title).text1(text).sound(Some(Sound::Default));
        if let Err(e) = toast.show() {
            log::warn!("not shown: {} ({})", text, e);
        }
    }

    pub fn look(_: SocketAddr) -> impl FnMut() -> Shown<Action> + Send + 'static {
        let newer = Arc::new(OnceLock::new());
        let found = Arc::clone(&newer);
        std::thread::spawn(move || {
            std::thread::sleep(FIRST_CHECK);
            loop {
                match latest_version() {
                    Ok(latest) if is_newer(env!("CARGO_PKG_VERSION"), &latest) => {
                        notify("dsync", &format!("New version {} available", latest));
                        let _ = found.set(latest);
                        return;
                    }
                    Ok(_) => {}
                    Err(e) => log::warn!("the newest version is not known: {}", e),
                }
                std::thread::sleep(NEXT_CHECK);
            }
        });
        let (mut notices, mut is_answering) = (Notices::default(), true);
        let mut steady = SteadyIcon::default();
        move || {
            let read = read_status();
            if is_answering != read.is_ok() {
                is_answering = read.is_ok();
                match &read {
                    Ok(_) => log::info!("the service answers"),
                    Err(e) => log::warn!("the service does not answer: {}", e),
                }
            }
            let status = read.ok();
            let now = Instant::now();
            for notice in notices.read(status.as_ref(), now) {
                notify(notice.title, &notice.text);
            }
            super::app::shown(
                status.as_ref(),
                newer.get().map(String::as_str),
                &mut steady,
                now,
            )
        }
    }

    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
    }

    fn latest_version() -> Result<String, Box<dyn std::error::Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let release = runtime.block_on(async {
            let client = reqwest::Client::builder()
                .user_agent("dsync-tray")
                .timeout(Duration::from_secs(10))
                .build()?;
            client.get(RELEASE).send().await?.json::<Release>().await
        })?;
        Ok(release.tag_name)
    }

    /// `v1.2.3` or `1.2.3` as numbers.
    fn parts(version: &str) -> Option<[u32; 3]> {
        let mut parts = version.trim_start_matches('v').split('.');
        let mut next = || parts.next()?.parse().ok();
        Some([next()?, next()?, next()?])
    }

    fn is_newer(own: &str, other: &str) -> bool {
        matches!((parts(own), parts(other)), (Some(own), Some(other)) if other > own)
    }

    pub fn does(action: Action) {
        let mut command = match action {
            Action::RestartService => elevated("'-Command','Restart-Service dsync -Force'"),
            Action::StopService => elevated("'-Command','Stop-Service dsync -Force'"),
            Action::StartService => elevated("'-Command','Start-Service dsync'"),
            Action::OpenLogFile => notepad(tray_view::log_path()),
            Action::EditConfiguration => notepad(tray_view::config_path()),
            Action::ViewLiveLog => {
                let log = tray_view::log_path();
                let mut command = Command::new("powershell.exe");
                command.args(["-NoExit", "-Command"]);
                command.arg(format!("Get-Content '{}' -Tail 20 -Wait", log.display()));
                command
            }
            // Downloads and runs the installer of the newest release.
            Action::Upgrade => elevated(
                "'-NoExit','-Command','irm https://raw.githubusercontent.com/zbynekdrlik/dsync/master/install.ps1 | iex'",
            ),
            Action::Quit => return,
        };
        if let Err(e) = command.spawn() {
            log::error!("{:?} did not start: {}", action, e);
        }
    }

    /// A PowerShell that Windows asks the user about first.
    fn elevated(arguments: &str) -> Command {
        let mut command = Command::new("powershell.exe");
        command.arg("-Command").arg(format!(
            "Start-Process powershell -Verb RunAs -ArgumentList {}",
            arguments
        ));
        command
    }

    fn notepad(file: std::path::PathBuf) -> Command {
        let mut command = Command::new("notepad.exe");
        command.arg(file);
        command
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_newer_version_is_one_by_number() {
            assert!(is_newer("1.35.31", "v2.0.0"));
            assert!(is_newer("2.0.9", "2.0.10"));
            assert!(!is_newer("2.0.0", "v2.0.0"));
            assert!(!is_newer("2.0.0", "v1.35.31"));
            assert!(!is_newer("2.0.0", "nightly"));
        }

        #[test]
        fn a_daemon_that_is_not_there_is_an_error() {
            assert!(read_status().is_err(), "no dsync runs where this is tested");
        }
    }
}
