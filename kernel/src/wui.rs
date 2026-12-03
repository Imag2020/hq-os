//! WUI supervisor (§15): blue/green deploy from the `wui/` git repo, watchdog with automatic rollback,
//! reverse proxy `/` → live colour, embedded `/rescue` (never agent-modifiable), CEO cookie login.
use crate::app::App;
use crate::db::{self, now};
use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const RESCUE: &str = include_str!("../rescue/index.html");

#[derive(Default)]
pub struct Sup {
    procs: HashMap<String, Child>,
    retire: Vec<(String, Instant)>,
    fails: u32,
    last_check: Option<Instant>,
    pub notify_cursor: i64,
    pub last_ui: Option<Instant>,
    pub rollback_req: Option<String>,
    pub last_purge: String,
}

fn port(app: &App, color: &str) -> u16 {
    let w = app.cfg().wui;
    if color == "green" { w.green_port } else { w.blue_port }
}
fn other(color: &str) -> &'static str {
    if color == "blue" { "green" } else { "blue" }
}
fn repo(app: &App) -> PathBuf {
    let cfg = app.cfg();
    if cfg.wui.repo.is_empty() { cfg.paths.root.join("wui") } else { PathBuf::from(cfg.expand(&cfg.wui.repo)) }
}

/// (release id, sha, colour) of the live release.
pub fn live(c: &Connection) -> Option<(i64, String, String)> {
    c.query_row("SELECT id,git_sha,COALESCE(color,'blue') FROM wui_releases WHERE status='live' ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten()
}

/// Queue a deploy (the supervisor loop runs it). Returns the release id.
pub fn resolve_sha(app: &App, sha: &str) -> Result<String, String> {
    let out = Command::new("git").arg("-C").arg(repo(app)).args(["rev-parse", "--verify", "--end-of-options", &format!("{sha}^{{commit}}")]).output().map_err(|e| e.to_string())?;
    if !out.status.success() || sha.starts_with('-') {
        return Err(format!("unknown commit {sha} in {}", repo(app).display()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn request(app: &App, sha: &str, note: &str) -> Result<i64, String> {
    let full = resolve_sha(app, sha)?;
    let c = app.db.lock().unwrap();
    c.execute("INSERT INTO wui_releases(git_sha,status,ts,note) VALUES(?,'requested',?,?)", params![full, now(), note]).map_err(|e| e.to_string())?;
    Ok(c.last_insert_rowid())
}

fn pidfile(app: &App, color: &str) -> PathBuf {
    app.cfg().var().join(format!("wui-{color}.pid"))
}

pub fn pid(app: &App, color: &str) -> Option<i32> {
    std::fs::read_to_string(pidfile(app, color)).ok().and_then(|s| s.trim().parse().ok())
}

fn stop(app: &App, color: &str) {
    let mut sup = app.wui.lock().unwrap();
    if let Some(mut ch) = sup.procs.remove(color) {
        unsafe { libc::kill(-(ch.id() as i32), libc::SIGKILL) };
        let _ = ch.wait();
    } else if let Some(p) = pid(app, color) {
        unsafe { libc::kill(-p, libc::SIGKILL) };
    }
    let _ = std::fs::remove_file(pidfile(app, color));
}

fn start(app: &App, color: &str, dir: &Path) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let cfg = app.cfg();
    let cmd = cfg.expand(&cfg.wui.cmd).replace("{port}", &port(app, color).to_string());
    let _ = std::fs::create_dir_all(cfg.var().join("logs"));
    let log = std::fs::File::create(cfg.var().join("logs").join(format!("wui-{color}.log"))).map_err(|e| e.to_string())?;
    let ch = Command::new("sh")
        .arg("-c")
        .arg(format!("exec {cmd}"))
        .current_dir(dir)
        .env("HQ_API", format!("http://{}", cfg.server.bind))
        .env("HQ_TOKEN", &app.ceo_token)
        .env("HQ_ROOT", &cfg.paths.root)
        .env("HQ_WUI_COLOR", color)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let _ = std::fs::write(pidfile(app, color), ch.id().to_string());
    app.wui.lock().unwrap().procs.insert(color.to_string(), ch);
    Ok(())
}

fn get(url: &str) -> Option<(u16, String)> {
    let r = reqwest::blocking::Client::new().get(url).timeout(Duration::from_secs(3)).send().ok()?;
    let st = r.status().as_u16();
    Some((st, r.text().unwrap_or_default()))
}

fn healthy(port: u16) -> bool {
    get(&format!("http://127.0.0.1:{port}/healthz")).map_or(false, |r| r.0 == 200)
}

/// /healthz 200, `/` 200 with the `data-hq-wui` marker, then tests/smoke.sh — all within deploy_timeout_s.
fn verify(app: &App, port: u16, dir: &Path) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(app.cfg().wui.deploy_timeout_s);
    let mut last;
    loop {
        if healthy(port) {
            match get(&format!("http://127.0.0.1:{port}/")) {
                Some((200, b)) if b.contains("data-hq-wui") => break,
                Some((s, _)) => last = format!("GET / → {s} or no data-hq-wui marker"),
                None => last = "GET / failed".into(),
            }
        } else {
            last = "/healthz not 200".into();
        }
        if Instant::now() > deadline {
            return Err(last);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let smoke = dir.join("tests/smoke.sh");
    if smoke.exists() {
        let left = deadline.saturating_duration_since(Instant::now()).as_secs().max(5);
        let o = Command::new("timeout").arg(left.to_string()).arg("sh").arg(&smoke).current_dir(dir).env("HQ_WUI_URL", format!("http://127.0.0.1:{port}")).output().map_err(|e| e.to_string())?;
        if !o.status.success() {
            let tail: String = String::from_utf8_lossy(&o.stdout).lines().chain(String::from_utf8_lossy(&o.stderr).lines()).collect::<Vec<_>>().join("\n");
            return Err(format!("smoke.sh failed: {}", &tail[tail.len().saturating_sub(400)..]));
        }
    }
    Ok(())
}

/// Deploy release `id` into the inactive colour. On success the old colour stays up `old_grace_s`, its release
/// gets `old_status`; on failure the candidate is stopped and the live release is untouched.
fn deploy(app: &App, id: i64, old_status: &str) -> Result<String, String> {
    let (sha, cur) = {
        let c = app.db.lock().unwrap();
        let sha: String = c.query_row("SELECT git_sha FROM wui_releases WHERE id=?", [id], |r| r.get(0)).map_err(|e| e.to_string())?;
        (sha, live(&c))
    };
    let color = cur.as_ref().map(|l| other(&l.2)).unwrap_or("blue");
    { let _ = app.db.lock().unwrap().execute("UPDATE wui_releases SET status='deploying', color=? WHERE id=?", params![color, id]); }
    let res = (|| {
        stop(app, color);
        let dir = app.cfg().var().join(format!("wui-{color}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let st = Command::new("sh").arg("-c").arg("git -C \"$1\" archive \"$2\" | tar -x -C \"$3\"").arg("sh").arg(repo(app)).arg(&sha).arg(&dir).status().map_err(|e| e.to_string())?;
        if !st.success() {
            return Err("git archive failed".to_string());
        }
        start(app, color, &dir)?;
        verify(app, port(app, color), &dir)
    })();
    let c = app.db.lock().unwrap();
    match res {
        Ok(()) => {
            if let Some((old, _, oc)) = &cur {
                let _ = c.execute("UPDATE wui_releases SET status=? WHERE id=?", params![old_status, old]);
                let grace = Instant::now() + Duration::from_secs(app.cfg().wui.old_grace_s);
                app.wui.lock().unwrap().retire.push((oc.clone(), grace));
            }
            let _ = c.execute("UPDATE wui_releases SET status='live', color=?, ts=? WHERE id=?", params![color, now(), id]);
            app.wui.lock().unwrap().fails = 0;
            db::event(&c, "wui.deployed", None, None, None, json!({"release": id, "sha": sha, "color": color}));
            db::audit(&c, "kernel", "wui.deploy", &format!("#{id} {} → {color}", &sha[..12.min(sha.len())]));
            Ok(format!("release #{id} {} live on {color} (:{})", &sha[..12.min(sha.len())], port(app, color)))
        }
        Err(e) => {
            drop(c);
            stop(app, color);
            let c = app.db.lock().unwrap();
            let _ = c.execute("UPDATE wui_releases SET status='failed', color=?, note=COALESCE(note,'')||' · '||? WHERE id=?", params![color, e, id]);
            db::event(&c, "wui.deploy_failed", None, None, None, json!({"release": id, "sha": sha, "why": e}));
            drop(c);
            crate::ui::notify(app, "WUI : déploiement refusé", &format!("Release #{id} ({}) a échoué : {e}. La version live reste en place.", &sha[..12.min(sha.len())]));
            Err(format!("release #{id} failed: {e} (live unchanged)"))
        }
    }
}

/// Live colour is dead: redeploy the previous good release (or the same one if there is none).
pub fn rollback(app: &App, why: &str) -> Result<String, String> {
    let (cur, prev) = {
        let c = app.db.lock().unwrap();
        let cur = live(&c);
        let prev: Option<String> = c
            .query_row("SELECT git_sha FROM wui_releases WHERE status='retired' AND git_sha!=?1 ORDER BY id DESC LIMIT 1", [cur.as_ref().map(|x| x.1.clone()).unwrap_or_default()], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        (cur, prev)
    };
    let Some((cid, csha, _)) = cur else { return Err("no live release".into()) };
    let sha = prev.unwrap_or(csha);
    let id = request(app, &sha, &format!("rollback of #{cid}: {why}"))?;
    let r = deploy(app, id, "failed");
    {
        let c = app.db.lock().unwrap();
        db::event(&c, "wui.rollback", None, None, None, json!({"from": cid, "to": id, "ok": r.is_ok(), "why": why}));
        if r.is_err() {
            let _ = c.execute("UPDATE wui_releases SET status='failed', note=COALESCE(note,'')||' · rollback failed' WHERE id=?", [cid]);
        }
    }
    crate::ui::notify(app, "WUI : rollback", &format!("{why}. Rollback #{cid} → #{id} : {}", match &r { Ok(t) => t.clone(), Err(e) => format!("ÉCHEC ({e}) — / sert l'UI de secours") }));
    r
}

/// Supervisor loop: queued deploys, retirement of the old colour, watchdog. Also runs the CEO notifier.
pub async fn run(app: Arc<App>) {
    let a = app.clone();
    let _ = tokio::task::spawn_blocking(move || boot(&a)).await;
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let a = app.clone();
        let _ = tokio::task::spawn_blocking(move || {
            step(&a);
            crate::ui::tick(&a);
        })
        .await;
    }
}

fn boot(app: &App) {
    let cur = { live(&app.db.lock().unwrap()) };
    let Some((_, _, color)) = cur else { return };
    if !healthy(port(app, &color)) {
        stop(app, &color);
        let dir = app.cfg().var().join(format!("wui-{color}"));
        if dir.is_dir() {
            let _ = start(app, &color, &dir); // the watchdog rolls back if it does not come up
        }
    }
}

fn step(app: &App) {
    let cfg = app.cfg();
    let live_now = { live(&app.db.lock().unwrap()) };
    let due: Vec<String> = {
        let mut sup = app.wui.lock().unwrap();
        let now = Instant::now();
        let (d, keep): (Vec<_>, Vec<_>) = sup.retire.drain(..).partition(|x| x.1 <= now);
        sup.retire = keep;
        for ch in sup.procs.values_mut() {
            let _ = ch.try_wait(); // reap
        }
        d.into_iter().map(|x| x.0).collect()
    };
    for color in due {
        if live_now.as_ref().map(|l| l.2 != color).unwrap_or(true) {
            stop(app, &color);
        }
    }
    let req: Option<i64> = { app.db.lock().unwrap().query_row("SELECT id FROM wui_releases WHERE status='requested' ORDER BY id LIMIT 1", [], |r| r.get(0)).optional().ok().flatten() };
    if let Some(id) = req {
        let _ = deploy(app, id, "retired");
        return;
    }
    if let Some(why) = { app.wui.lock().unwrap().rollback_req.take() } {
        let _ = rollback(app, &why);
        return;
    }
    let Some((_, _, color)) = live_now else { return };
    {
        let mut sup = app.wui.lock().unwrap();
        if sup.last_check.map_or(false, |t| t.elapsed() < Duration::from_secs(cfg.wui.health_every_s)) {
            return;
        }
        sup.last_check = Some(Instant::now());
    }
    let ok = healthy(port(app, &color));
    let fails = {
        let mut sup = app.wui.lock().unwrap();
        sup.fails = if ok { 0 } else { sup.fails + 1 };
        sup.fails
    };
    if fails >= cfg.wui.fail_threshold {
        app.wui.lock().unwrap().fails = 0;
        let _ = rollback(app, &format!("watchdog: {fails} failed health checks on {color}"));
    }
}

pub fn status(app: &App) -> serde_json::Value {
    let c = app.db.lock().unwrap();
    let rel = db::query_json(&c, "SELECT id,substr(git_sha,1,12) sha,color,status,ts,note FROM wui_releases ORDER BY id DESC LIMIT 15", []).unwrap_or_default();
    let l = live(&c);
    drop(c);
    let mut t = match &l {
        Some((id, sha, col)) => format!("live: release #{id} {} on {col} (:{}) pid {:?} healthy={}\n", &sha[..12.min(sha.len())], port(app, col), pid(app, col), healthy(port(app, col))),
        None => "live: none — / serves the rescue UI\n".into(),
    };
    for r in &rel {
        t.push_str(&format!("  #{} {} {} {} {} {}\n", r["id"], r["sha"].as_str().unwrap_or(""), r["color"].as_str().unwrap_or("-"), r["status"].as_str().unwrap_or(""), r["ts"].as_str().unwrap_or(""), r["note"].as_str().unwrap_or("")));
    }
    json!({"text": t, "releases": rel, "live": l.map(|x| json!({"id": x.0, "sha": x.1, "color": x.2, "pid": pid(app, &x.2)}))})
}

// ---------- HTTP: auth, rescue, proxy ----------

fn cookie_token(h: &HeaderMap) -> String {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).filter_map(|kv| kv.trim().strip_prefix("hq=")).next().unwrap_or("").to_string()
}

/// Bearer token, else the `hq` cookie set by /login.
pub fn token(h: &HeaderMap) -> String {
    let b = crate::gateway::bearer(h);
    if b.is_empty() { cookie_token(h) } else { b }
}

fn ceo(app: &App, h: &HeaderMap) -> bool {
    token(h) == app.ceo_token
}

const LOGIN: &str = "<!doctype html><meta charset=utf-8><title>HQ login</title><body style=\"font:15px system-ui;margin:3em\"><h2>HQ-OS</h2><form method=get action=/login><p>CEO token (<code>cat ~/.config/hq/token</code>, or <code>hq wui url</code>)</p><input name=token size=52 autofocus> <button>Enter</button></form>";

pub async fn login(State(app): State<Arc<App>>, Query(q): Query<HashMap<String, String>>) -> Response {
    match q.get("token") {
        Some(t) if *t == app.ceo_token => {
            ([(header::SET_COOKIE, format!("hq={t}; Path=/; HttpOnly; SameSite=Strict; Max-Age=31536000"))], Redirect::to(q.get("next").map(|s| s.as_str()).filter(|s| s.starts_with('/')).unwrap_or("/"))).into_response()
        }
        Some(_) => (StatusCode::UNAUTHORIZED, Html(LOGIN)).into_response(),
        None => Html(LOGIN).into_response(),
    }
}

pub async fn rescue(State(app): State<Arc<App>>, h: HeaderMap) -> Response {
    if !ceo(&app, &h) {
        return Redirect::to("/login?next=/rescue").into_response();
    }
    Html(RESCUE).into_response()
}

/// Everything else → live WUI colour. No live / unreachable: `/` shows the rescue UI, other paths 502.
pub async fn proxy(State(app): State<Arc<App>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let pq = parts.uri.path_and_query().map(|x| x.as_str().to_string()).unwrap_or_else(|| "/".into());
    if !ceo(&app, &parts.headers) {
        return if parts.method == axum::http::Method::GET { Redirect::to("/login").into_response() } else { (StatusCode::UNAUTHORIZED, "login first: /login").into_response() };
    }
    let target = { live(&app.db.lock().unwrap()).map(|l| port(&app, &l.2)) };
    let fallback = |why: &str| -> Response {
        if parts.uri.path() == "/" {
            Html(RESCUE.replace("<!--BANNER-->", &format!("<p class=warn>WUI indisponible ({why}) — UI de secours.</p>"))).into_response()
        } else {
            (StatusCode::BAD_GATEWAY, Html(format!("WUI unavailable ({why}). <a href=/rescue>/rescue</a>"))).into_response()
        }
    };
    let Some(port) = target else { return fallback("aucune release live") };
    let Ok(bytes) = axum::body::to_bytes(body, 32 << 20).await else { return (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response() };
    let mut rb = app.http.request(parts.method.clone(), format!("http://127.0.0.1:{port}{pq}")).timeout(Duration::from_secs(120)).body(bytes);
    for (k, v) in parts.headers.iter() {
        if !matches!(k.as_str(), "host" | "connection" | "content-length" | "cookie" | "authorization" | "transfer-encoding") {
            rb = rb.header(k, v);
        }
    }
    match rb.send().await {
        Err(_) => fallback("couleur live injoignable"),
        Ok(r) => {
            let mut out = Response::builder().status(r.status().as_u16());
            for (k, v) in r.headers().iter() {
                if !matches!(k.as_str(), "connection" | "transfer-encoding" | "content-length") {
                    out = out.header(k, v);
                }
            }
            out.body(Body::from_stream(r.bytes_stream())).unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
    }
}
