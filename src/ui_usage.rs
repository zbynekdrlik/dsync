//! dsync#228 — per-control usage of the tray menu (the fleet rule "UI usage data drives UI
//! layout", airuleset#1450).
//!
//! The tray reports every menu click as `POST /ui-usage` `{"control":"…","action":"click"}` to the
//! daemon on loopback ([`crate::tray_view::usage_request`] builds it). The daemon keeps one record per
//! control in `ui-usage.json` beside `config.json`: the count, the distinct days it was used (the
//! last [`KEEP_DAYS`] days), and the first and last use. `GET /ui-usage/summary` serves the
//! summary, readable on the LAN like `/status`.
//!
//! The POST is guarded like `POST /date/step`: loopback peer, loopback `Host`, and the
//! [`USAGE_HEADER`] header (no web page can send it cross-origin).

use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;

/// `POST` here records one use.
pub const USAGE_PATH: &str = "/ui-usage";
/// `GET` here reads the summary.
pub const SUMMARY_PATH: &str = "/ui-usage/summary";
/// The header a usage POST must carry (lowercase, as matched).
pub const USAGE_HEADER: &str = "x-dsync-usage";
/// How many days of distinct-day history a control keeps (the songplayer reference: 400).
pub const KEEP_DAYS: i64 = 400;
const DAY_S: i64 = 86_400;

/// One control's record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlUsage {
    pub count: u64,
    /// Epoch seconds of the first and the last use.
    pub first_ts: i64,
    pub last_ts: i64,
    /// Count per action (`click`, …).
    #[serde(default)]
    pub actions: BTreeMap<String, u64>,
    /// The UTC day numbers (epoch s / 86400) it was used on, the last [`KEEP_DAYS`].
    #[serde(default)]
    pub days: BTreeSet<i64>,
}

/// Every control's record: the content of `ui-usage.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageBook {
    #[serde(default)]
    pub controls: BTreeMap<String, ControlUsage>,
}

/// A control or action id: 1-64 of `[a-z0-9_]` (stable ids, never a label).
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl UsageBook {
    /// Record one use at epoch second `now`. A bad id is refused (`Err` with the reason).
    pub fn record(&mut self, control: &str, action: &str, now: i64) -> Result<(), String> {
        if !valid_id(control) {
            return Err(format!("bad control id {:?}", control));
        }
        if !valid_id(action) {
            return Err(format!("bad action id {:?}", action));
        }
        let c = self.controls.entry(control.to_string()).or_default();
        if c.count == 0 {
            c.first_ts = now;
        }
        c.count += 1;
        c.last_ts = now;
        *c.actions.entry(action.to_string()).or_default() += 1;
        let today = now.div_euclid(DAY_S);
        c.days.insert(today);
        c.days.retain(|&d| d > today - KEEP_DAYS);
        Ok(())
    }

    /// The summary JSON: per control `count`, `distinct_days`, `first_ts`, `last_ts`, `actions`.
    pub fn summary(&self) -> serde_json::Value {
        let controls: serde_json::Map<String, serde_json::Value> = self
            .controls
            .iter()
            .map(|(name, c)| {
                (
                    name.clone(),
                    serde_json::json!({
                        "count": c.count,
                        "distinct_days": c.days.len(),
                        "first_ts": c.first_ts,
                        "last_ts": c.last_ts,
                        "actions": c.actions,
                    }),
                )
            })
            .collect();
        serde_json::json!({ "keep_days": KEEP_DAYS, "controls": controls })
    }
}

/// The JSON body of a usage POST.
#[derive(Debug, Deserialize)]
struct UsagePost {
    control: String,
    #[serde(default = "default_action")]
    action: String,
}

fn default_action() -> String {
    "click".to_string()
}

/// The `(control, action)` of a raw POST request (its body after the blank line).
pub fn parse_post(request: &[u8]) -> Result<(String, String), String> {
    let text = String::from_utf8_lossy(request);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .ok_or("no request body")?;
    let post: UsagePost =
        serde_json::from_str(body.trim()).map_err(|e| format!("bad JSON body: {}", e))?;
    Ok((post.control, post.action))
}

/// What a request on the usage paths is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageRoute {
    /// Not a usage path.
    None,
    /// `POST /ui-usage`.
    Record,
    /// `GET /ui-usage/summary`.
    Summary,
    /// Another method on a usage path (405).
    WrongMethod,
}

/// Route a raw request by its request line; a query string is ignored.
pub fn route(request: &[u8]) -> UsageRoute {
    let text = String::from_utf8_lossy(request);
    let line = text.lines().next().unwrap_or("");
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return UsageRoute::None;
    };
    let path = target.split('?').next().unwrap_or(target);
    match path.trim_end_matches('/') {
        p if p == USAGE_PATH => {
            if method.eq_ignore_ascii_case("POST") {
                UsageRoute::Record
            } else {
                UsageRoute::WrongMethod
            }
        }
        p if p == SUMMARY_PATH => {
            if method.eq_ignore_ascii_case("GET") {
                UsageRoute::Summary
            } else {
                UsageRoute::WrongMethod
            }
        }
        _ => UsageRoute::None,
    }
}

/// The book, kept in a file (`None`: memory only, e.g. no state dir).
pub struct UsageStore {
    path: Option<PathBuf>,
    book: Mutex<UsageBook>,
}

impl UsageStore {
    /// Load the book from `path`. A missing file is an empty book; an unreadable or bad one is an
    /// empty book with a warning, and the bad file is kept aside as `<path>.bad` before the first
    /// save replaces it.
    pub fn load(path: Option<PathBuf>) -> Self {
        let book = match &path {
            None => UsageBook::default(),
            Some(p) => match std::fs::read(p) {
                Ok(bytes) => match serde_json::from_slice::<UsageBook>(&bytes) {
                    Ok(b) => {
                        info!(
                            "[UI-Usage] loaded {} control(s) from {}",
                            b.controls.len(),
                            p.display()
                        );
                        b
                    }
                    Err(e) => {
                        let mut bad = p.as_os_str().to_owned();
                        bad.push(".bad");
                        let kept = std::fs::rename(p, &bad).is_ok();
                        warn!(
                            "[UI-Usage] {} is not a usage book ({}): starting empty{}",
                            p.display(),
                            e,
                            if kept {
                                ", the old file kept as .bad"
                            } else {
                                ""
                            }
                        );
                        UsageBook::default()
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => UsageBook::default(),
                Err(e) => {
                    warn!(
                        "[UI-Usage] cannot read {}: {}: starting empty",
                        p.display(),
                        e
                    );
                    UsageBook::default()
                }
            },
        };
        UsageStore {
            path,
            book: Mutex::new(book),
        }
    }

    /// Record one use and save the book. `Err` = refused (a bad id); a failed save is logged and
    /// the use stays counted in memory.
    pub fn record(&self, control: &str, action: &str, now: i64) -> Result<(), String> {
        let mut book = self.book.lock().unwrap_or_else(|p| p.into_inner());
        book.record(control, action, now)?;
        info!(
            "[UI-Usage] {} {} (count {})",
            control, action, book.controls[control].count
        );
        if let Some(path) = &self.path {
            match serde_json::to_vec_pretty(&*book) {
                Ok(bytes) => match crate::atomic_file::write(path, &bytes) {
                    Ok(None) => {}
                    Ok(Some(e)) => warn!(
                        "[UI-Usage] {} saved, its directory sync failed: {}",
                        path.display(),
                        e
                    ),
                    Err(e) => warn!("[UI-Usage] cannot save {}: {}", path.display(), e),
                },
                Err(e) => warn!("[UI-Usage] cannot serialize the book: {}", e),
            }
        }
        Ok(())
    }

    /// The summary JSON (see [`UsageBook::summary`]).
    pub fn summary(&self) -> serde_json::Value {
        self.book
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .summary()
    }
}

#[cfg(test)]
mod tests;
