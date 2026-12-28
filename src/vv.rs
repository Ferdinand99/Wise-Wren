//! Vigilant Vole (design §6 steps 2, 6 and 8; §8): Wren talks to VV's REST
//! API v1 with one API token, sealed like registry credentials.
//!
//! - **Step 2** ([`before_stop`]): when the agent's preflight is through,
//!   Wren opens a maintenance window for the target's linked monitors (or
//!   makes the run's planned window start now). If VV can't be reached the
//!   run goes on without one (logged on the run and notified), unless the
//!   target requires VV: then it is cancelled before anything stops.
//! - **Step 6** ([`monitors_route`]): after its container checks the agent
//!   asks Wren, and Wren answers from the monitors' *real* results during
//!   maintenance (`raw_status`, VV 0.9.0 and later; an older VV leaves the
//!   container checks alone in charge).
//! - **Step 8** and planned windows ([`sync`]): a reconciler closes the
//!   window of every run that ended (however it ended), creates and moves
//!   planned windows for scheduled runs and deletes those no run needs.
//!
//! The agent never talks to VV and never sees the token.

use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Path};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use vole_kit::db::settings;
use vole_kit::http::ApiError;
use vole_kit::state::Core;

use crate::Wren;
use crate::schedule::{db_time, parse_db_time};

pub const URL_KEY: &str = "vv_url";
pub const TOKEN_KEY: &str = "vv_token";
const AAD: &[u8] = b"vv-token";
/// Fresh checks Wren asks VV for at the same time during the health check.
const CHECK_PARALLEL: usize = 8;
/// One such check, and all of them together: the agent gives its monitors
/// request 45 s in all.
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_BUDGET: Duration = Duration::from_secs(15);
/// Each request to VV.
pub const TIMEOUT: Duration = Duration::from_secs(10);
/// What an older VV can't do (shown in the run log; the UI translates it).
pub const TOO_OLD: &str = "Vigilant Vole is too old to report results during maintenance; update to 0.9.0 or later. The health check uses the container checks only.";
/// How often the reconciler looks.
pub const SYNC_SECONDS: u64 = 30;

// ---------------------------------------------------------------------------
// The connection
// ---------------------------------------------------------------------------

/// Where VV is and the token Wren uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conn {
    pub url: String,
    pub token: String,
}

/// The saved URL (`''` when not connected) and whether a token is saved.
pub fn saved(c: &Connection) -> rusqlite::Result<(String, bool)> {
    Ok((
        settings::get(c, URL_KEY)?.unwrap_or_default(),
        settings::get(c, TOKEN_KEY)?.is_some_and(|t| !t.is_empty()),
    ))
}

/// The connection, opened, or `None` when there is none (or the token can't
/// be opened with this instance's key).
pub async fn connection(core: &Core) -> Option<Conn> {
    let (url, sealed) = core
        .with_conn(|c| Ok((settings::get(c, URL_KEY)?, settings::get(c, TOKEN_KEY)?)))
        .await
        .ok()?;
    let (url, sealed) = (url.filter(|u| !u.is_empty())?, sealed?);
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(sealed)
        .ok()?;
    let token = crate::registries::open_for(core, AAD, &bytes);
    if token.is_none() {
        tracing::warn!("the Vigilant Vole token can't be opened (another instance key?)");
    }
    Some(Conn { url, token: token? })
}

/// Whether saving `url` needs the token typed again: none is saved, or the
/// URL is another one. The token is only ever sent to the URL it was given
/// for (the same rule as a notification channel's destination), so changing
/// the URL can't point a saved token at a listener.
pub async fn token_needed(core: &Core, url: &str) -> Result<bool, ApiError> {
    let url = url.trim().trim_end_matches('/').to_string();
    let (saved_url, has_token) = core.with_conn(|c| saved(c)).await?;
    Ok(!has_token || !saved_url.eq_ignore_ascii_case(&url))
}

/// Saves the URL and, when given, a new token (`None` keeps the saved one,
/// and only for the saved URL: see [`token_needed`]).
pub async fn save(core: &Core, url: &str, token: Option<&str>) -> Result<(), ApiError> {
    if token.is_none() && token_needed(core, url).await? {
        return Err(ApiError::bad_request(vole_kit::i18n::t("vv.err_no_token")));
    }
    let url = url.trim().trim_end_matches('/').to_string();
    let sealed = token.map(|t| {
        base64::engine::general_purpose::STANDARD.encode(crate::registries::seal_for(
            core,
            AAD,
            t.trim(),
        ))
    });
    core.with_conn(move |c| {
        settings::set(c, URL_KEY, &url)?;
        if let Some(s) = sealed {
            settings::set(c, TOKEN_KEY, &s)?;
        }
        Ok(())
    })
    .await
}

/// Forgets the connection.
pub async fn remove(core: &Core) -> Result<(), ApiError> {
    core.with_conn(|c| {
        settings::set(c, URL_KEY, "")?;
        settings::set(c, TOKEN_KEY, "")
    })
    .await
}

/// An `http(s)://` URL, or `None`. No user name or password in it: the
/// token goes in its own field, and the URL shows up in logs and pages.
pub fn normal_url(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return None;
    }
    Some(u.as_str().trim_end_matches('/').to_string())
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VvError {
    /// No answer (down, wrong address, timeout).
    Unreachable(String),
    /// An answer that isn't a success.
    Answer(u16, String),
}

impl std::fmt::Display for VvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VvError::Unreachable(e) => write!(f, "Vigilant Vole can't be reached: {e}"),
            VvError::Answer(s, m) => write!(f, "Vigilant Vole answered {s}: {m}"),
        }
    }
}

impl VvError {
    /// What goes to a person who is testing a URL: the status, never what
    /// the other end wrote (it could be anything it was pointed at).
    pub fn status_only(&self) -> String {
        match self {
            VvError::Answer(s, _) => format!("Vigilant Vole answered {s}"),
            other => other.to_string(),
        }
    }
}

/// A monitor as Wren needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub id: i64,
    pub name: String,
    pub tags: Vec<String>,
    pub active: bool,
    /// The monitor JSON has `raw_status` (VV 0.9.0 and later).
    pub has_raw: bool,
    /// VV's `monitor_type` (`http`, `group`, `push`, …).
    pub kind: String,
    /// The group this monitor belongs to.
    pub parent_id: Option<i64>,
    /// One remote agent checks it (`check_from_agent_id`): VV records no
    /// local results and can't check it on demand.
    pub agent_checked: bool,
}

impl Monitor {
    pub fn is_group(&self) -> bool {
        self.kind == "group"
    }

    /// Wren can ask VV to check it on demand. A push monitor reports when
    /// its sender does, and an agent-checked monitor has no local results,
    /// so for those only what VV has recorded can be read.
    pub fn checkable(&self) -> bool {
        self.kind != "push" && !self.agent_checked
    }
}

/// Seconds VV's clock may differ from Wren's before it counts: the `Date`
/// header has whole-second resolution, and the request takes a moment.
const SKEW_NOISE: i64 = 5;
const NO_SKEW: i64 = i64::MIN;

/// An HTTP `Date` header as Unix seconds.
fn http_date(raw: &str) -> Option<i64> {
    jiff::fmt::rfc2822::parse(raw)
        .ok()
        .map(|z| z.timestamp().as_second())
}

pub struct Client<'a> {
    http: &'a reqwest::Client,
    conn: Conn,
    /// VV's clock minus Wren's, from the latest answer's `Date` header.
    skew: std::sync::atomic::AtomicI64,
}

impl<'a> Client<'a> {
    pub fn new(http: &'a reqwest::Client, conn: Conn) -> Client<'a> {
        Client {
            http,
            conn,
            skew: std::sync::atomic::AtomicI64::new(NO_SKEW),
        }
    }

    /// VV's clock minus Wren's clock in seconds (0 when unknown or within
    /// the noise). Results carry VV's time, so the health step's start and
    /// "now" are moved into it before they are compared.
    pub fn skew(&self) -> i64 {
        match self.skew.load(std::sync::atomic::Ordering::Relaxed) {
            NO_SKEW => 0,
            s if s.abs() <= SKEW_NOISE => 0,
            s => s,
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, VvError> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.conn.url))
            .bearer_auth(&self.conn.token)
            .timeout(TIMEOUT);
        if let Some(b) = body {
            req = req.json(b);
        }
        let res = req
            .send()
            .await
            .map_err(|e| VvError::Unreachable(e.without_url().to_string()))?;
        let status = res.status();
        if let Some(vv_now) = res
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|d| d.to_str().ok())
            .and_then(http_date)
        {
            self.skew.store(
                vv_now - Timestamp::now().as_second(),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        let text = res.text().await.unwrap_or_default();
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| text.chars().take(200).collect());
            return Err(VvError::Answer(status.as_u16(), msg));
        }
        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    pub async fn get(&self, path: &str) -> Result<Value, VvError> {
        self.call(reqwest::Method::GET, path, None).await
    }

    /// Every page of a list (`{"data": [...], "next_cursor": …}`).
    async fn list(&self, path: &str) -> Result<Vec<Value>, VvError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        let sep = if path.contains('?') { '&' } else { '?' };
        for _ in 0..50 {
            let p = match &cursor {
                Some(c) => format!("{path}{sep}limit=500&cursor={c}"),
                None => format!("{path}{sep}limit=500"),
            };
            let v = self.get(&p).await?;
            out.extend(v["data"].as_array().cloned().unwrap_or_default());
            cursor = match &v["next_cursor"] {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn monitors(&self) -> Result<Vec<Monitor>, VvError> {
        Ok(self
            .list("/api/v1/monitors")
            .await?
            .iter()
            .filter_map(|m| {
                Some(Monitor {
                    id: m["id"].as_i64()?,
                    name: m["name"].as_str().unwrap_or_default().to_string(),
                    tags: m["tags"]
                        .as_array()
                        .map(|t| {
                            t.iter()
                                .filter_map(|x| x["name"].as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    active: m["active"].as_bool().unwrap_or(true),
                    has_raw: m.as_object().is_some_and(|o| o.contains_key("raw_status")),
                    kind: m["monitor_type"].as_str().unwrap_or_default().to_string(),
                    parent_id: m["parent_id"].as_i64(),
                    agent_checked: m["check_from_agent_id"].as_i64().is_some(),
                })
            })
            .collect())
    }

    /// `(checked_at, raw_status)` of a monitor's results since `since`.
    pub async fn results(&self, id: i64, since: &str) -> Result<Vec<(String, Value)>, VvError> {
        let since = since.replace(' ', "%20");
        let v = self
            .get(&format!(
                "/api/v1/monitors/{id}/heartbeats?since={since}&limit=500"
            ))
            .await?;
        Ok(v["data"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|h| {
                        (
                            h["checked_at"].as_str().unwrap_or_default().to_string(),
                            h.get("raw_status").cloned().unwrap_or(Value::Null),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Asks VV to run a check now (`POST /monitors/{id}/check`); the result
    /// is recorded like a scheduled one. VV refuses it for paused, push,
    /// group and agent-checked monitors, which is fine: the caller ignores
    /// the answer and reads the results afterwards.
    pub async fn check_now(&self, id: i64) -> Result<(), VvError> {
        self.call(
            reqwest::Method::POST,
            &format!("/api/v1/monitors/{id}/check"),
            None,
        )
        .await
        .map(|_| ())
    }

    /// The status pages that show any of `ids` (the list leaves the
    /// sections out; each page is read on its own).
    pub async fn pages_showing(&self, ids: &[i64]) -> Result<Vec<i64>, VvError> {
        let mut pages = Vec::new();
        for p in self.list("/api/v1/status-pages").await? {
            if p.get("sections").is_some() {
                pages.push(p);
            } else if let Some(id) = p["id"].as_i64() {
                pages.push(self.get(&format!("/api/v1/status-pages/{id}")).await?);
            }
        }
        Ok(pages
            .iter()
            .filter(|p| {
                p["sections"].as_array().is_some_and(|s| {
                    s.iter().any(|sec| {
                        sec["monitors"].as_array().is_some_and(|m| {
                            m.iter()
                                .any(|x| x["id"].as_i64().is_some_and(|i| ids.contains(&i)))
                        })
                    })
                })
            })
            .filter_map(|p| p["id"].as_i64())
            .collect())
    }

    pub async fn create_window(&self, body: &Value) -> Result<i64, VvError> {
        let v = self
            .call(reqwest::Method::POST, "/api/v1/maintenance", Some(body))
            .await?;
        v["id"]
            .as_i64()
            .ok_or_else(|| VvError::Answer(200, "no window id in the answer".into()))
    }

    pub async fn patch_window(&self, id: i64, body: &Value) -> Result<(), VvError> {
        self.call(
            reqwest::Method::PATCH,
            &format!("/api/v1/maintenance/{id}"),
            Some(body),
        )
        .await
        .map(|_| ())
    }

    pub async fn delete_window(&self, id: i64) -> Result<(), VvError> {
        match self
            .call(
                reqwest::Method::DELETE,
                &format!("/api/v1/maintenance/{id}"),
                None,
            )
            .await
        {
            Ok(_) | Err(VvError::Answer(404, _)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// What "Test connection" found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tested {
    pub ok: bool,
    pub message: String,
    pub too_old: bool,
}

/// Checks the connection: the token works and may write maintenance, the
/// version, the monitors, and whether VV reports results during
/// maintenance.
pub async fn test(core: &Core, conn: Conn) -> Tested {
    use vole_kit::i18n;
    let client = Client::new(&core.http, conn);
    let fail = |message: String| Tested {
        ok: false,
        message,
        too_old: false,
    };
    let me = match client.get("/api/v1/me").await {
        Ok(me) => me,
        Err(VvError::Answer(401 | 403, _)) => return fail(i18n::t("vv.err_token").to_string()),
        Err(e) => {
            return fail(i18n::tf(
                "vv.err_unreachable",
                &[("error", &e.status_only())],
            ));
        }
    };
    if me["can_edit"].as_bool() != Some(true) {
        return fail(i18n::t("vv.err_write").to_string());
    }
    let version = client
        .get("/api/v1/health")
        .await
        .ok()
        .and_then(|h| h["version"].as_str().map(str::to_string))
        .unwrap_or_default();
    let monitors = match client.monitors().await {
        Ok(m) => m,
        Err(e) => {
            return fail(i18n::tf(
                "vv.err_unreachable",
                &[("error", &e.status_only())],
            ));
        }
    };
    let too_old = match monitors.first() {
        Some(_) => monitors.iter().any(|m| !m.has_raw),
        None => semver::Version::parse(&version).is_ok_and(|v| v < semver::Version::new(0, 9, 0)),
    };
    let message = i18n::tf(
        "vv.test_ok",
        &[
            ("version", &version),
            ("user", me["username"].as_str().unwrap_or_default()),
            ("n", &monitors.len().to_string()),
        ],
    );
    Tested {
        ok: true,
        message,
        too_old,
    }
}

// ---------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------

pub const LINK_MONITOR: &str = "monitor";
pub const LINK_TAG: &str = "tag";

/// A monitor or tag linked to a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub id: i64,
    pub kind: String,
    pub r#ref: String,
    pub label: String,
}

pub fn links(c: &Connection, target_id: i64) -> rusqlite::Result<Vec<Link>> {
    c.prepare(
        "SELECT id, kind, ref, label FROM target_monitors WHERE target_id = ?1 ORDER BY kind, label, ref",
    )?
    .query_map([target_id], |r| {
        Ok(Link {
            id: r.get(0)?,
            kind: r.get(1)?,
            r#ref: r.get(2)?,
            label: r.get(3)?,
        })
    })?
    .collect()
}

/// Links a monitor (`ref` = its id) or a tag (`ref` = its name).
pub fn add_link(
    c: &Connection,
    target_id: i64,
    kind: &str,
    r#ref: &str,
    label: &str,
    user: &str,
) -> rusqlite::Result<bool> {
    let n = c.execute(
        "INSERT OR IGNORE INTO target_monitors (target_id, kind, ref, label)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM targets WHERE id = ?1)",
        params![target_id, kind, r#ref, label],
    )?;
    if n > 0 {
        crate::runs::log_action(
            c,
            user,
            "link_monitor",
            Some(target_id),
            None,
            &format!("{kind} {ref}"),
        )?;
    }
    Ok(n > 0)
}

pub fn remove_link(
    c: &Connection,
    target_id: i64,
    link_id: i64,
    user: &str,
) -> rusqlite::Result<bool> {
    let n = c.execute(
        "DELETE FROM target_monitors WHERE id = ?1 AND target_id = ?2",
        params![link_id, target_id],
    )?;
    if n > 0 {
        crate::runs::log_action(
            c,
            user,
            "unlink_monitor",
            Some(target_id),
            None,
            &link_id.to_string(),
        )?;
    }
    Ok(n > 0)
}

/// The monitors the links name (a tag: every monitor with it), by id.
pub fn resolve<'m>(links: &[Link], all: &'m [Monitor]) -> Vec<&'m Monitor> {
    let mut out: Vec<&Monitor> = all
        .iter()
        .filter(|m| {
            links.iter().any(|l| match l.kind.as_str() {
                LINK_MONITOR => l.r#ref == m.id.to_string(),
                _ => m.tags.iter().any(|t| t.eq_ignore_ascii_case(&l.r#ref)),
            })
        })
        .collect();
    out.sort_by_key(|m| m.id);
    out
}

/// A monitor the health check judges, and whether it came in through a
/// linked group rather than a link of its own.
#[derive(Debug, Clone, Copy)]
pub struct Judged<'m> {
    pub monitor: &'m Monitor,
    pub via_group: bool,
}

/// What the health check judges: the linked monitors with every group
/// replaced by its child monitors (nested groups too), each monitor once, by
/// id. A monitor that is linked itself counts as linked, also when a group
/// has it as a child. A paused group is left out with its children.
///
/// A group's own result says nothing during maintenance: VV has reported a
/// group whose children are all in maintenance as `down`. The children's
/// real results are the evidence, so a group is never judged by its own.
pub fn judged<'m>(found: &[&'m Monitor], all: &'m [Monitor]) -> Vec<Judged<'m>> {
    let mut out: Vec<Judged> = found
        .iter()
        .filter(|m| !m.is_group())
        .map(|m| Judged {
            monitor: m,
            via_group: false,
        })
        .collect();
    let mut have: std::collections::HashSet<i64> = out.iter().map(|j| j.monitor.id).collect();
    let mut seen = std::collections::HashSet::new();
    let mut todo: Vec<&Monitor> = found.iter().copied().filter(|m| m.is_group()).collect();
    while let Some(g) = todo.pop() {
        if !g.active || !seen.insert(g.id) {
            continue;
        }
        for c in all.iter().filter(|c| c.parent_id == Some(g.id)) {
            if c.is_group() {
                todo.push(c);
            } else if have.insert(c.id) {
                out.push(Judged {
                    monitor: c,
                    via_group: true,
                });
            }
        }
    }
    out.sort_by_key(|j| j.monitor.id);
    out
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

/// How long a window is expected to take: twice the health period and 15
/// minutes for the rest (minutes).
pub fn expected_minutes(health_seconds: i64) -> i64 {
    (2 * health_seconds + 59) / 60 + 15
}

/// An open window lasts at least this long; it closes when the run ends.
pub const OPEN_MINUTES: i64 = 120;

fn window_body(
    title: &str,
    description: &str,
    start: Timestamp,
    minutes: i64,
    ids: &[i64],
    pages: &[i64],
) -> Value {
    let end = start + jiff::SignedDuration::from_mins(minutes);
    json!({
        "title": title,
        "description": description,
        "strategy": "once",
        "active": true,
        "timezone": "UTC",
        "start_at": db_time(start),
        "end_at": db_time(end),
        "monitor_ids": ids,
        "status_page_ids": pages,
    })
}

/// What a run's windows need from the database.
#[derive(Debug, Clone)]
struct RunInfo {
    run: crate::runs::Run,
    links: Vec<Link>,
    require_vv: bool,
    health: i64,
}

fn run_info(c: &Connection, run_id: i64) -> rusqlite::Result<Option<RunInfo>> {
    let Some(run) = crate::runs::get(c, run_id)? else {
        return Ok(None);
    };
    // The agent's own update has no target to put in maintenance.
    if run.kind == crate::agent_update::KIND {
        return Ok(None);
    }
    let tid = run.target_id.unwrap_or_default();
    let (require_vv, health): (bool, Option<i64>) = c
        .query_row(
            "SELECT require_vv, health_seconds FROM targets WHERE id = ?1",
            [tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .unwrap_or((false, None));
    Ok(Some(RunInfo {
        links: links(c, tid)?,
        require_vv,
        health: health
            .unwrap_or(crate::runs::HEALTH_SECONDS)
            .clamp(crate::runs::MIN_HEALTH, crate::runs::MAX_HEALTH),
        run,
    }))
}

/// Records one of Wren's own steps of a run (`maintenance`, `monitors`,
/// `close`) next to the agent's.
pub fn server_step(
    c: &Connection,
    run_id: i64,
    step: &str,
    status: &str,
    log: &str,
) -> rusqlite::Result<()> {
    let log: String = log.chars().take(crate::runs::MAX_LOG).collect();
    c.execute(
        "INSERT INTO run_steps (run_id, step, status, log) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (run_id, step) DO UPDATE SET status = excluded.status, log = excluded.log,
             duration_ms = CAST((julianday('now') - julianday(started_at)) * 86400000 AS INTEGER)",
        params![run_id, step, status, log],
    )?;
    Ok(())
}

/// The window's title and description in the site's language.
async fn texts(core: &Core, run: &crate::runs::Run) -> (String, String) {
    use vole_kit::i18n;
    let lang = i18n::site_language(core).await.unwrap_or_default();
    i18n::sync_scope(lang, || {
        let args = [
            ("name", run.target_name.as_str()),
            ("server", run.server_name.as_str()),
        ];
        (
            i18n::tf("vv.window_title", &args),
            i18n::tf("vv.window_text", &args),
        )
    })
}

/// Marks a run as "its window is being opened" until dropped.
struct Opening {
    set: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
    run_id: i64,
}

impl Opening {
    fn take(
        set: &std::sync::Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
        run_id: i64,
    ) -> Option<Opening> {
        let first = set.lock().ok()?.insert(run_id);
        first.then(|| Opening {
            set: set.clone(),
            run_id,
        })
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        if let Ok(mut set) = self.set.lock() {
            set.remove(&self.run_id);
        }
    }
}

/// Step 2: opens the run's maintenance window (or makes its planned window
/// start now). `Err`: the run must stop before anything stops (the target
/// requires VV and it couldn't be done).
///
/// At most once per run: the agent reports its preflight once, but a
/// repeated report (or several at the same time) must not open more windows,
/// which stay open until their end because only the latest is closed.
pub async fn before_stop(wren: &Wren, run_id: i64) -> Result<(), String> {
    let core = &wren.core;
    let Some(_opening) = Opening::take(&wren.vv_opening, run_id) else {
        return Ok(());
    };
    let Ok(Some(info)) = core.with_conn(move |c| run_info(c, run_id)).await else {
        return Ok(());
    };
    let tried: Option<String> = core
        .with_conn(move |c| {
            c.query_row(
                "SELECT status FROM run_steps WHERE run_id = ?1 AND step = 'maintenance'",
                [run_id],
                |r| r.get(0),
            )
            .optional()
        })
        .await
        .unwrap_or(None);
    if tried.is_some() || matches!(info.run.vv_state.as_str(), "open" | "none") {
        // Done before: a window is open, none is wanted, or it failed.
        return match tried.as_deref() {
            Some("failed") if info.require_vv => {
                Err("the maintenance window couldn't be opened earlier in this run".into())
            }
            _ => Ok(()),
        };
    }
    if info.links.is_empty() {
        let _ = core
            .with_conn(move |c| {
                server_step(
                    c,
                    run_id,
                    "maintenance",
                    "skipped",
                    "No Vigilant Vole monitors are linked to this target: no maintenance window.",
                )?;
                c.execute(
                    "UPDATE runs SET vv_state = CASE WHEN vv_state IN ('planned', 'replan') THEN vv_state ELSE 'none' END WHERE id = ?1",
                    [run_id],
                )
            })
            .await;
        return Ok(());
    }
    let Some(conn) = connection(core).await else {
        return not_opened(
            wren,
            &info,
            "Vigilant Vole isn't connected (Settings → Vigilant Vole)".into(),
        )
        .await;
    };
    let client = Client::new(&core.http, conn);
    let (title, text) = texts(core, &info.run).await;
    let opened: Result<(i64, Vec<String>), VvError> = async {
        let all = client.monitors().await?;
        let found = resolve(&info.links, &all);
        if found.is_empty() {
            return Err(VvError::Answer(
                404,
                "none of the linked monitors exist in Vigilant Vole".into(),
            ));
        }
        let ids: Vec<i64> = found.iter().map(|m| m.id).collect();
        let names: Vec<String> = found.iter().map(|m| m.name.clone()).collect();
        let pages = client.pages_showing(&ids).await.unwrap_or_default();
        let minutes = expected_minutes(info.health).max(OPEN_MINUTES);
        let body = window_body(&title, &text, Timestamp::now(), minutes, &ids, &pages);
        let planned = matches!(info.run.vv_state.as_str(), "planned" | "replan");
        let id = match info.run.vv_window_id {
            Some(id) if planned => match client.patch_window(id, &body).await {
                Ok(()) => id,
                Err(VvError::Answer(404, _)) => client.create_window(&body).await?,
                Err(e) => return Err(e),
            },
            _ => client.create_window(&body).await?,
        };
        Ok((id, names))
    }
    .await;
    match opened {
        Ok((window, names)) => {
            let log = format!(
                "Maintenance window #{window} is open in Vigilant Vole for: {}.",
                names.join(", ")
            );
            let _ = core
                .with_conn(move |c| {
                    server_step(c, run_id, "maintenance", "ok", &log)?;
                    c.execute(
                        "UPDATE runs SET vv_window_id = ?2, vv_state = 'open' WHERE id = ?1",
                        params![run_id, window],
                    )
                })
                .await;
            tracing::info!(run_id, window, "maintenance window open");
            Ok(())
        }
        Err(e) => not_opened(wren, &info, e.to_string()).await,
    }
}

async fn not_opened(wren: &Wren, info: &RunInfo, why: String) -> Result<(), String> {
    let run_id = info.run.id;
    if info.require_vv {
        let msg = format!(
            "{why}. This target requires Vigilant Vole, so the run stopped before anything was touched."
        );
        let m = msg.clone();
        let _ = wren
            .core
            .with_conn(move |c| {
                server_step(c, run_id, "maintenance", "failed", &m)?;
                c.execute(
                    "UPDATE runs SET detail = ?2 WHERE id = ?1",
                    params![run_id, m],
                )
            })
            .await;
        return Err(msg);
    }
    let msg = format!("{why}. The run goes on without a maintenance window.");
    let m = msg.clone();
    let _ = wren
        .core
        .with_conn(move |c| {
            server_step(c, run_id, "maintenance", "failed", &m)?;
            c.execute(
                "UPDATE runs SET vv_state = CASE WHEN vv_state IN ('planned', 'replan') THEN vv_state ELSE 'none' END WHERE id = ?1",
                [run_id],
            )
        })
        .await;
    tracing::warn!(run_id, "{msg}");
    let (w, run) = (wren.clone(), info.run.clone());
    tokio::spawn(async move { crate::run_notify::send_no_window(&w, &run, &msg).await });
    Ok(())
}

/// One pass of the reconciler: closes the window of every run that ended,
/// deletes planned windows no run needs, and creates or moves the planned
/// windows of scheduled runs. Failures are retried on the next pass.
/// Whether there was anything to do.
pub async fn sync(wren: &Wren) -> bool {
    let core = &wren.core;
    let Ok(ids) = core
        .with_conn(|c| {
            c.prepare(&format!(
                "SELECT id FROM runs WHERE
                    (vv_state IN ('open', 'planned', 'replan') AND status NOT IN ('queued', 'running'))
                 OR (status = 'queued' AND scheduled_for IS NOT NULL AND kind != '{}'
                     AND vv_state IN ('', 'replan'))
                 ORDER BY id",
                crate::agent_update::KIND
            ))?
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    else {
        return false;
    };
    if ids.is_empty() {
        return false;
    }
    let conn = connection(core).await;
    for id in ids {
        if let Err(e) = sync_one(wren, conn.as_ref(), id).await {
            tracing::warn!(run_id = id, "maintenance window not updated: {e}");
        }
    }
    true
}

async fn sync_one(wren: &Wren, conn: Option<&Conn>, run_id: i64) -> Result<(), VvError> {
    let core = &wren.core;
    let Ok(Some(info)) = core.with_conn(move |c| run_info(c, run_id)).await else {
        return Ok(());
    };
    let run = &info.run;
    let ended = run.status != crate::runs::QUEUED && run.status != crate::runs::RUNNING;
    let set = |state: &'static str, window: Option<i64>, step: Option<(&'static str, String)>| {
        core.with_conn(move |c| {
            c.execute(
                "UPDATE runs SET vv_state = ?2, vv_window_id = COALESCE(?3, vv_window_id) WHERE id = ?1",
                params![run_id, state, window],
            )?;
            if let Some((status, log)) = step {
                server_step(c, run_id, "close", status, &log)?;
            }
            Ok(())
        })
    };
    // Planned for a run that needs no window now.
    if !ended && info.links.is_empty() {
        let _ = set("none", None, None).await;
        if let (Some(w), Some(conn)) = (run.vv_window_id, conn) {
            Client::new(&core.http, conn.clone())
                .delete_window(w)
                .await?;
        }
        return Ok(());
    }
    let Some(conn) = conn else {
        return Err(VvError::Unreachable("not connected".into()));
    };
    let client = Client::new(&core.http, conn.clone());
    match (ended, run.vv_state.as_str(), run.vv_window_id) {
        (true, "open", Some(w)) => {
            // Ends a minute from now: the monitors have a moment after the
            // last restart before they count publicly again.
            let end = Timestamp::now() + jiff::SignedDuration::from_mins(1);
            match client
                .patch_window(w, &json!({ "end_at": db_time(end) }))
                .await
            {
                Ok(()) | Err(VvError::Answer(404, _)) => {}
                Err(e) => return Err(e),
            }
            let log = format!(
                "Maintenance window #{w} in Vigilant Vole ends at {} UTC.",
                db_time(end)
            );
            let _ = set("closed", None, Some(("ok", log))).await;
            tracing::info!(run_id, window = w, "maintenance window closed");
        }
        (true, _, Some(w)) => {
            client.delete_window(w).await?;
            let log = format!("The planned maintenance window #{w} in Vigilant Vole is deleted.");
            let _ = set("closed", None, Some(("ok", log))).await;
        }
        (true, _, None) => {
            let _ = set("closed", None, None).await;
        }
        (false, state, window) => {
            let Some(at) = run.scheduled_for.as_deref().and_then(parse_db_time) else {
                return Ok(());
            };
            let all = client.monitors().await?;
            let found = resolve(&info.links, &all);
            if found.is_empty() {
                let _ = set("none", None, None).await;
                return Ok(());
            }
            let ids: Vec<i64> = found.iter().map(|m| m.id).collect();
            let pages = client.pages_showing(&ids).await.unwrap_or_default();
            let (title, text) = texts(core, run).await;
            let body = window_body(
                &title,
                &text,
                at,
                expected_minutes(info.health),
                &ids,
                &pages,
            );
            let id = match (state, window) {
                ("replan", Some(w)) => match client.patch_window(w, &body).await {
                    Ok(()) => w,
                    Err(VvError::Answer(404, _)) => client.create_window(&body).await?,
                    Err(e) => return Err(e),
                },
                _ => client.create_window(&body).await?,
            };
            // Only while the run still waits; else the window goes again.
            let old = state.to_string();
            let kept = core
                .with_conn(move |c| {
                    c.execute(
                        "UPDATE runs SET vv_state = 'planned', vv_window_id = ?2
                         WHERE id = ?1 AND vv_state = ?3 AND status = 'queued'",
                        params![run_id, id, old],
                    )
                })
                .await
                .unwrap_or(0);
            if kept == 0 && window != Some(id) {
                client.delete_window(id).await?;
            } else {
                tracing::info!(run_id, window = id, at = %db_time(at), "planned maintenance window");
            }
        }
    }
    Ok(())
}

/// Runs the reconciler every [`SYNC_SECONDS`] and when nudged
/// ([`Wren::vv_sync`]).
pub fn spawn_sync(wren: Wren) {
    tokio::spawn(async move {
        loop {
            if sync(&wren).await {
                let _ = wren.changes.send(());
            }
            tokio::select! {
                () = wren.vv_sync.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(SYNC_SECONDS)) => {}
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Monitor health (step 6)
// ---------------------------------------------------------------------------

/// What Wren tells the agent about the monitors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Ok(String),
    Wait(String),
    Failed(String),
    /// Not counted: the container checks decide.
    Skipped(String),
}

impl Verdict {
    pub fn word(&self) -> &'static str {
        match self {
            Verdict::Ok(_) => "ok",
            Verdict::Wait(_) => "wait",
            Verdict::Failed(_) => "failed",
            Verdict::Skipped(_) => "skipped",
        }
    }

    pub fn log(&self) -> &str {
        match self {
            Verdict::Ok(l) | Verdict::Wait(l) | Verdict::Failed(l) | Verdict::Skipped(l) => l,
        }
    }
}

/// One real result of a monitor: when (Unix seconds) and whether it was up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub at: i64,
    pub up: bool,
    pub down: bool,
}

/// A monitor's results for [`verdict`].
#[derive(Debug, Clone)]
pub struct Watched {
    pub name: String,
    pub samples: Vec<Sample>,
    /// It is judged only because a linked group has it as a child.
    pub via_group: bool,
    /// Wren can ask VV for a fresh check ([`Monitor::checkable`]).
    pub checkable: bool,
}

/// The rules: from `t0` (the start of the health step) every monitor needs
/// results, the latest `up`, and `up` without a break for `need` seconds: at
/// least two results that far apart, the first after `t0` or after the last
/// result that wasn't `up`. One result alone proves nothing about a period.
/// A `down` after `t0 + need` fails at once; past `t0 + 2·need + 300 s`
/// anything that isn't confirmed fails too. Anything else waits.
///
/// A monitor that Wren can't have checked on demand (push, agent-checked)
/// reports when it reports: one `up` since `t0` is enough, as long as it
/// isn't followed by anything else for the period. If such a monitor is only
/// a child of a linked group and has no result at all, it doesn't hold the
/// verdict back while other monitors have results: it is named in the log as
/// not judged. A monitor that can be checked on demand never gets that
/// leniency: with no fresh result after the check Wren asked for, the verdict
/// stays open (and fails at the deadline). When no monitor has any result,
/// nothing is confirmed and the verdict is not `Ok`.
pub fn verdict(now: i64, t0: i64, need: i64, monitors: &[Watched]) -> Verdict {
    let deadline = t0 + 2 * need + 300;
    let mut waiting = Vec::new();
    let mut good = Vec::new();
    let mut unjudged = Vec::new();
    let mut evidence = false;
    for w in monitors {
        let name = &w.name;
        let mut s: Vec<Sample> = w.samples.iter().copied().filter(|x| x.at >= t0).collect();
        s.sort_by_key(|x| x.at);
        let Some(last) = s.last() else {
            if w.via_group && !w.checkable {
                unjudged.push(name.clone());
            } else {
                waiting.push(format!("{name}: no result yet"));
            }
            continue;
        };
        evidence = true;
        if last.down && last.at >= t0 + need {
            return Verdict::Failed(format!(
                "{name} is down in Vigilant Vole {} s after the update",
                last.at - t0
            ));
        }
        if !last.up {
            waiting.push(format!(
                "{name}: {}",
                if last.down { "down" } else { "pending" }
            ));
            continue;
        }
        let (first, end) = if w.checkable {
            // Two results a period apart (the first after the last result
            // that wasn't up), not one.
            let first = s
                .iter()
                .rposition(|x| !x.up)
                .map_or(s.first(), |i| s.get(i + 1))
                .map_or(last.at, |x| x.at);
            (first, last.at)
        } else {
            // Up since `t0`, or since the first up after the last break.
            let first = s
                .iter()
                .rposition(|x| !x.up)
                .map_or(t0, |i| s.get(i + 1).map_or(now, |x| x.at));
            (first, now)
        };
        let span = end - first;
        if span >= need {
            good.push(name.clone());
        } else {
            waiting.push(format!("{name}: up for {span} of {need} s"));
        }
    }
    if !evidence && waiting.is_empty() {
        // Only monitors without a result: nothing is confirmed.
        waiting.push(format!("no result yet: {}", unjudged.join(", ")));
    }
    if waiting.is_empty() {
        let mut log = format!("Up in Vigilant Vole for {need} s: {}.", good.join(", "));
        if !unjudged.is_empty() {
            log.push_str(&format!(" No result, not judged: {}.", unjudged.join(", ")));
        }
        return Verdict::Ok(log);
    }
    if now >= deadline {
        return Verdict::Failed(format!(
            "The monitors weren't up for {need} s within {} s: {}",
            deadline - t0,
            waiting.join("; ")
        ));
    }
    Verdict::Wait(waiting.join("; "))
}

/// A result as evidence: `up`, `down` or `pending` is a real result. Anything
/// else (`maintenance`, no `raw_status`) is not evidence either way and is
/// left out, so it neither fails nor confirms the update.
fn sample(at: &str, raw: &Value) -> Option<Sample> {
    let raw = raw.as_str()?;
    if !matches!(raw, "up" | "down" | "pending") {
        return None;
    }
    Some(Sample {
        at: unix(at)?,
        up: raw == "up",
        down: raw == "down",
    })
}

fn unix(raw: &str) -> Option<i64> {
    parse_db_time(raw).map(|t| t.as_second())
}

/// The verdict for a running run of this server (`None`: not its run).
pub async fn check_monitors(wren: &Wren, server_id: i64, run_id: i64) -> Option<Verdict> {
    let core = &wren.core;
    let (info, t0, job_health) = core
        .with_conn(move |c| {
            let running: bool = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM runs WHERE id = ?1 AND server_id = ?2 AND status = 'running')",
                params![run_id, server_id],
                |r| r.get(0),
            )?;
            if !running {
                return Ok(None);
            }
            let t0: Option<String> = c
                .query_row(
                    "SELECT started_at FROM run_steps WHERE run_id = ?1 AND step = 'health'",
                    [run_id],
                    |r| r.get(0),
                )
                .optional()?;
            let job: String =
                c.query_row("SELECT job FROM runs WHERE id = ?1", [run_id], |r| r.get(0))?;
            let health = serde_json::from_str::<Value>(&job)
                .ok()
                .and_then(|j| j["health_seconds"].as_i64());
            Ok(run_info(c, run_id)?.map(|i| (i, t0, health)))
        })
        .await
        .ok()
        .flatten()?;
    let now = Timestamp::now().as_second();
    let t0s = t0.as_deref().and_then(unix).unwrap_or(now);
    let need = job_health.unwrap_or(info.health);
    let v = monitor_verdict(wren, &info, t0s, need, now).await;
    let (status, log) = (
        match &v {
            Verdict::Wait(_) => "running",
            Verdict::Ok(_) => "ok",
            Verdict::Failed(_) => "failed",
            Verdict::Skipped(_) => "skipped",
        },
        v.log().to_string(),
    );
    let _ = core
        .with_conn(move |c| server_step(c, run_id, "monitors", status, &log))
        .await;
    let _ = wren.changes.send(());
    Some(v)
}

async fn monitor_verdict(wren: &Wren, info: &RunInfo, t0: i64, need: i64, now: i64) -> Verdict {
    if info.links.is_empty() {
        return Verdict::Skipped(
            "No Vigilant Vole monitors are linked to this target: the container checks decide."
                .into(),
        );
    }
    let deadline = t0 + 2 * need + 300;
    let unreachable = |e: String| {
        if now < deadline {
            Verdict::Wait(format!("{e}; trying again"))
        } else if info.require_vv {
            Verdict::Failed(format!(
                "{e}; this target requires Vigilant Vole, so its health can't be confirmed"
            ))
        } else {
            Verdict::Skipped(format!("{e}; the container checks decide"))
        }
    };
    let Some(conn) = connection(&wren.core).await else {
        return unreachable("Vigilant Vole isn't connected".into());
    };
    let client = Client::new(&wren.core.http, conn);
    let all = match client.monitors().await {
        Ok(m) => m,
        Err(e) => return unreachable(e.to_string()),
    };
    let found = resolve(&info.links, &all);
    if found.iter().any(|m| !m.has_raw) {
        return Verdict::Skipped(TOO_OLD.into());
    }
    // Groups are judged by their children, and only the active ones count.
    let active: Vec<Judged> = judged(&found, &all)
        .into_iter()
        .filter(|j| j.monitor.active)
        .collect();
    if active.is_empty() {
        let why =
            "None of the linked monitors, or their child monitors, is active in Vigilant Vole";
        return if info.require_vv {
            Verdict::Failed(format!(
                "{why}; this target requires Vigilant Vole, so its health can't be confirmed"
            ))
        } else {
            Verdict::Skipped(format!("{why}: the container checks decide."))
        };
    }
    // Results carry VV's clock: move the health step's start into it.
    let t0 = t0 + client.skew();
    let since = db_time(Timestamp::from_second(t0).unwrap_or_else(|_| Timestamp::now()));
    let mut fetched = Vec::new();
    for j in &active {
        match client.results(j.monitor.id, &since).await {
            Ok(r) => fetched.push(samples(&r)),
            Err(e) => return unreachable(e.to_string()),
        }
    }
    // Ask for a fresh check where the newest result is missing or older than
    // half the period, instead of waiting for the monitor's interval: a
    // period needs two results that far apart. Push monitors, monitors an
    // agent checks and monitors VV refuses to check (paused, 409) are read
    // as they are. The checks run together under one budget, so the agent's
    // request stays well inside its own timeout however large a group is.
    let mut now = Timestamp::now().as_second() + client.skew();
    let stale = |s: &[Sample]| {
        s.iter()
            .filter(|x| x.at >= t0)
            .map(|x| x.at)
            .max()
            .is_none_or(|latest| now - latest > need / 2)
    };
    let ask: Vec<usize> = (0..active.len())
        .filter(|&i| {
            let m = active[i].monitor;
            m.checkable() && stale(&fetched[i])
        })
        .collect();
    if !ask.is_empty() {
        use futures_util::StreamExt as _;
        let c = &client;
        let all_checks = futures_util::stream::iter(ask.iter().map(|&i| active[i].monitor.id))
            .for_each_concurrent(CHECK_PARALLEL, |id| async move {
                let _ = tokio::time::timeout(CHECK_TIMEOUT, c.check_now(id)).await;
            });
        let _ = tokio::time::timeout(CHECK_BUDGET, all_checks).await;
        for &i in &ask {
            match client.results(active[i].monitor.id, &since).await {
                Ok(r) => fetched[i] = samples(&r),
                Err(e) => return unreachable(e.to_string()),
            }
        }
        now = Timestamp::now().as_second() + client.skew();
    }
    let monitors: Vec<Watched> = active
        .iter()
        .zip(fetched)
        .map(|(j, samples)| Watched {
            name: j.monitor.name.clone(),
            samples,
            via_group: j.via_group,
            checkable: j.monitor.checkable(),
        })
        .collect();
    verdict(now, t0, need, &monitors)
}

/// The results of a monitor that count as evidence.
fn samples(results: &[(String, Value)]) -> Vec<Sample> {
    results
        .iter()
        .filter_map(|(at, raw)| sample(at, raw))
        .collect()
}

/// `POST /api/agent/v1/runs/{id}/monitors` → `{"verdict", "log"}`.
pub async fn monitors_route(
    Extension(wren): Extension<Wren>,
    headers: HeaderMap,
    Path(run_id): Path<i64>,
) -> Response {
    let server_id = match crate::runs::agent(&wren, &headers).await {
        Ok(id) => id,
        Err(res) => return *res,
    };
    match check_monitors(&wren, server_id, run_id).await {
        Some(v) => Json(json!({ "verdict": v.word(), "log": v.log() })).into_response(),
        None => ApiError::NotFound.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(at: i64) -> Sample {
        Sample {
            at,
            up: true,
            down: false,
        }
    }
    fn down(at: i64) -> Sample {
        Sample {
            at,
            up: false,
            down: true,
        }
    }

    fn watch(name: &str, via_group: bool, samples: Vec<Sample>) -> Watched {
        Watched {
            name: name.into(),
            samples,
            via_group,
            checkable: true,
        }
    }
    /// A push or agent-checked monitor.
    fn silent(name: &str, via_group: bool, samples: Vec<Sample>) -> Watched {
        Watched {
            checkable: false,
            ..watch(name, via_group, samples)
        }
    }

    #[test]
    fn monitor_verdict_rules() {
        let m = |s: Vec<Sample>| vec![watch("web", false, s)];
        // Two results a period apart, up all along: ok.
        assert!(matches!(
            verdict(1210, 1000, 180, &m(vec![up(1020), up(1100), up(1200)])),
            Verdict::Ok(_)
        ));
        // Results closer together than the period: wait.
        assert!(matches!(
            verdict(1180, 1000, 180, &m(vec![up(1020), up(1080)])),
            Verdict::Wait(_)
        ));
        // One result alone proves no period, however late it comes.
        assert!(matches!(
            verdict(1180, 1000, 180, &m(vec![up(1175)])),
            Verdict::Wait(_)
        ));
        // ... and it is not enough at the deadline either.
        assert!(matches!(
            verdict(1660, 1000, 180, &m(vec![up(1655)])),
            Verdict::Failed(_)
        ));
        // Results from before the update don't count.
        assert!(matches!(
            verdict(1180, 1000, 180, &m(vec![up(900)])),
            Verdict::Wait(_)
        ));
        // Down while starting, then up: the period counts from the first up.
        assert!(matches!(
            verdict(1180, 1000, 180, &m(vec![down(1005), up(1065)])),
            Verdict::Wait(_)
        ));
        assert!(matches!(
            verdict(1250, 1000, 180, &m(vec![down(1005), up(1065), up(1245)])),
            Verdict::Ok(_)
        ));
        // A down in the window starts it over.
        assert!(matches!(
            verdict(
                1250,
                1000,
                180,
                &m(vec![up(1010), down(1100), up(1105), up(1245)])
            ),
            Verdict::Wait(_)
        ));
        // Down after the period: fails at once.
        assert!(matches!(
            verdict(1200, 1000, 180, &m(vec![up(1020), down(1190)])),
            Verdict::Failed(_)
        ));
        // Never up: fails at the deadline (t0 + 2·need + 300).
        assert!(matches!(
            verdict(1659, 1000, 180, &m(vec![])),
            Verdict::Wait(_)
        ));
        assert!(matches!(
            verdict(1660, 1000, 180, &m(vec![])),
            Verdict::Failed(_)
        ));
        // Every monitor with a link of its own counts.
        let two = vec![
            watch("a", false, vec![up(1010), up(1200)]),
            watch("b", false, vec![]),
        ];
        assert!(matches!(verdict(1210, 1000, 180, &two), Verdict::Wait(_)));
    }

    #[test]
    fn a_group_child_without_results_does_not_hold_the_verdict() {
        let confirmed = watch("web", true, vec![up(1010), up(1200)]);
        let cron = silent("cron", true, vec![]);
        // Another monitor has results: the silent one is named, not judged.
        let v = verdict(1210, 1000, 180, &[confirmed.clone(), cron.clone()]);
        assert!(
            matches!(&v, Verdict::Ok(l) if l.contains("not judged: cron")),
            "{v:?}"
        );
        // A directly linked monitor without results still holds it back.
        let direct = silent("cron", false, vec![]);
        assert!(matches!(
            verdict(1210, 1000, 180, &[confirmed.clone(), direct]),
            Verdict::Wait(_)
        ));
        // So does a child that can be checked on demand: it had its check
        // and has no fresh result, so it is not "not judged" ...
        let slow = watch("api", true, vec![]);
        assert!(matches!(
            verdict(1210, 1000, 180, &[confirmed.clone(), slow.clone()]),
            Verdict::Wait(_)
        ));
        // ... and at the deadline it fails the run.
        assert!(matches!(
            verdict(1660, 1000, 180, &[confirmed.clone(), slow]),
            Verdict::Failed(_)
        ));
        // A push child with a single up since the update is enough, however
        // long its interval; it needs no second result.
        let beat = silent("cron", true, vec![up(1100)]);
        assert!(matches!(
            verdict(1210, 1000, 180, &[confirmed.clone(), beat]),
            Verdict::Ok(_)
        ));
        // ... unless it was down afterwards.
        let bad_beat = silent("cron", true, vec![up(1100), down(1150)]);
        assert!(matches!(
            verdict(1210, 1000, 180, &[confirmed.clone(), bad_beat]),
            Verdict::Wait(_)
        ));
        // A group child that is down fails like any other.
        let bad = watch("api", true, vec![up(1010), down(1190)]);
        assert!(matches!(
            verdict(1200, 1000, 180, &[confirmed, cron.clone(), bad]),
            Verdict::Failed(_)
        ));
        // No monitor with any result: never ok, and failed at the deadline.
        assert!(matches!(
            verdict(1210, 1000, 180, std::slice::from_ref(&cron)),
            Verdict::Wait(_)
        ));
        assert!(matches!(
            verdict(1660, 1000, 180, std::slice::from_ref(&cron)),
            Verdict::Failed(_)
        ));
    }

    #[test]
    fn links_resolve_by_id_and_tag() {
        let m = |id, tag: &str| Monitor {
            id,
            name: format!("m{id}"),
            tags: vec![tag.into()],
            active: true,
            has_raw: true,
            kind: "http".into(),
            parent_id: None,
            agent_checked: false,
        };
        let all = vec![m(1, "web"), m(2, "Wren"), m(3, "wren")];
        let l = |kind: &str, r: &str| Link {
            id: 0,
            kind: kind.into(),
            r#ref: r.into(),
            label: String::new(),
        };
        let ids: Vec<i64> = resolve(&[l("monitor", "1"), l("tag", "WREN")], &all)
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(expected_minutes(180), 21);
        assert_eq!(
            normal_url(" http://192.168.1.20:3001/ ").as_deref(),
            Some("http://192.168.1.20:3001")
        );
        assert_eq!(normal_url("ftp://x"), None);
        assert_eq!(normal_url("http://owner:secret@192.168.1.20:3001"), None);
    }

    #[test]
    fn groups_are_judged_by_their_children() {
        let m = |id, kind: &str, parent_id, active| Monitor {
            id,
            name: format!("m{id}"),
            tags: vec![],
            active,
            has_raw: true,
            kind: kind.into(),
            parent_id,
            agent_checked: false,
        };
        let all = vec![
            m(1, "group", None, true),
            m(2, "http", Some(1), true),
            m(3, "group", Some(1), true),
            m(4, "tcp", Some(3), true),
            m(5, "http", None, true),
            m(6, "group", None, true),
            // A group inside itself and two groups inside each other.
            m(7, "group", Some(7), true),
            m(8, "group", Some(9), true),
            m(9, "group", Some(8), true),
            m(10, "http", Some(9), true),
            // A paused group with an active child, and a child of it.
            m(11, "group", None, false),
            m(12, "http", Some(11), true),
        ];
        let by = |ids: &[usize]| -> Vec<&Monitor> { ids.iter().map(|i| &all[*i]).collect() };
        let ids = |v: Vec<Judged>| v.iter().map(|j| j.monitor.id).collect::<Vec<_>>();
        // The group stands for its children, nested groups included.
        let j = judged(&by(&[0]), &all);
        assert_eq!(ids(j), vec![2, 4]);
        assert!(judged(&by(&[0]), &all).iter().all(|j| j.via_group));
        // Each monitor once, also when linked both ways; a link of its own
        // wins over the group.
        let j = judged(&by(&[0, 1, 4]), &all);
        assert_eq!(ids(j.clone()), vec![2, 4, 5]);
        assert_eq!(
            j.iter().map(|j| j.via_group).collect::<Vec<_>>(),
            vec![false, true, false]
        );
        // A group without children has nothing to judge.
        assert!(judged(&by(&[5]), &all).is_empty());
        // Cycles end: a group in itself, and two groups in each other.
        assert!(judged(&by(&[6]), &all).is_empty());
        assert_eq!(ids(judged(&by(&[7]), &all)), vec![10]);
        assert_eq!(ids(judged(&by(&[7, 8]), &all)), vec![10]);
        // A paused group is not expanded.
        assert!(judged(&by(&[10]), &all).is_empty());
    }

    #[test]
    fn vv_time_is_read_from_the_date_header() {
        assert_eq!(
            http_date("Thu, 19 Nov 2026 16:56:22 GMT"),
            Some(1_795_107_382)
        );
        assert_eq!(http_date("yesterday"), None);
    }

    #[test]
    fn only_real_results_are_evidence() {
        let at = "2026-11-19 10:00:00";
        assert_eq!(sample(at, &json!("up")).map(|s| s.up), Some(true));
        assert_eq!(sample(at, &json!("down")).map(|s| s.down), Some(true));
        let pending = sample(at, &json!("pending")).unwrap();
        assert!(!pending.up && !pending.down);
        assert_eq!(sample(at, &json!("maintenance")), None);
        assert_eq!(sample(at, &Value::Null), None);
    }
}
