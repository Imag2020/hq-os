//! Nightly database maintenance (no LLM): integrity check, backup, archive of old technical rows, statistics, alerts.
//! Order matters: nothing is deleted without a sound database, a fresh backup and a verified copy in `var/archive/YYYY-MM.db`.
//! Long work runs on separate read connections; the kernel lock is only taken for small batches (the kernel stays the only writer).
use crate::app::App;
use crate::config::Config;
use crate::db::{self, now};
use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

static RUNNING: AtomicBool = AtomicBool::new(false);
/// Longest DB section of a scheduler tick since the last heartbeat (ms), and number of slow minutes since the last hourly check.
pub static TICK_MAX_MS: AtomicU64 = AtomicU64::new(0);
pub static SLOW_MINUTES: AtomicU64 = AtomicU64::new(0);
pub const SLOW_TICK_MS: u64 = 2000;

/// Archivable event types: bulky, and never read by a kernel rule beyond a few days. Every other type stays online
/// (pauses, decisions, stagnation, acceptance flips… are looked up without date limit).
const EVENTS: &str = "('session.started','session.ended','context.hard','context.closing','msg.to','task.ready','task.done','task.reviewed','timer.fired','notify','budget.exceeded','job.ran','job.started','model.capacity','llm.unavailable')";

/// (table, key, query giving key + timestamp of the rows to archive; ?1 = cutoff). What briefs and rules still read stays online.
fn plans() -> [(&'static str, &'static str, String); 4] {
    [
        // kept: unprocessed events, the newest event (ids are not reused), the last run and last success of each job
        ("events", "id", format!(
            "SELECT id,ts FROM events WHERE ts<?1 AND type IN {EVENTS} AND processed_at IS NOT NULL AND id<(SELECT MAX(id) FROM events)
             AND id NOT IN (SELECT MAX(id) FROM events WHERE type='job.ran' GROUP BY project_id, json_extract(payload,'$.name'), json_extract(payload,'$.ok'))")),
        // kept: the last run of each check before the cutoff
        ("acceptance_runs", "id", "SELECT id,ts FROM acceptance_runs WHERE ts<?1 AND id NOT IN (SELECT MAX(id) FROM acceptance_runs WHERE ts<?1 GROUP BY project_id,check_id)".into()),
        // kept: the last 15 handoffs of each agent and those of open tasks
        ("handoffs", "session_id",
            "SELECT session_id,accepted_at FROM (SELECT h.session_id,h.accepted_at,s.task_id,ROW_NUMBER() OVER (PARTITION BY s.agent_id ORDER BY h.accepted_at DESC) n FROM handoffs h LEFT JOIN sessions s ON s.id=h.session_id)
             WHERE accepted_at<?1 AND n>15 AND COALESCE(task_id,0) NOT IN (SELECT id FROM tasks WHERE status NOT IN('done','cancelled'))".into()),
        ("budget_ledger", "id", "SELECT id,ts FROM budget_ledger WHERE ts<?1 AND id<(SELECT MAX(id) FROM budget_ledger)".into()),
    ]
}

fn state_path(cfg: &Config) -> PathBuf {
    cfg.var().join("maintenance.json")
}

/// Report of the last run.
pub fn last(cfg: &Config) -> Value {
    std::fs::read_to_string(state_path(cfg)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null)
}

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1048576.0 * 10.0).round() / 10.0
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| match e.file_type() { Ok(t) if t.is_dir() => dir_size(&e.path()), Ok(t) if t.is_file() => size(&e.path()), _ => 0 }).sum()).unwrap_or(0)
}

/// (free bytes, used %) of the filesystem holding `p`.
pub fn disk(p: &Path) -> Option<(u64, f64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 || s.f_blocks == 0 {
        return None;
    }
    let free = s.f_bavail as u64 * s.f_frsize as u64;
    let used = (s.f_blocks - s.f_bfree) as f64;
    Some((free, (used / (used + s.f_bavail as f64) * 1000.0).round() / 10.0))
}

/// Cheap figures (no table scan): heartbeat and hourly check.
pub fn sizes(cfg: &Config) -> Value {
    let v = cfg.var();
    let d = disk(&v);
    json!({"db_mb": mb(size(&v.join("hq.db"))), "wal_mb": mb(size(&v.join("hq.db-wal"))), "disk_free_gb": d.map(|d| (d.0 as f64 / 1e8).round() / 10.0), "disk_used_pct": d.map(|d| d.1)})
}

/// Started from the 30 s loop: hourly threshold check, and one nightly run per local day (after `maintenance.at`; caught up after a stop).
pub fn tick(app: &Arc<App>, hourly: bool) {
    let cfg = app.cfg();
    if hourly {
        let slow = SLOW_MINUTES.swap(0, Ordering::Relaxed);
        for (k, m) in thresholds(&cfg, &sizes(&cfg), slow) {
            alert(app, &k, &m);
        }
    }
    let Ok(at) = chrono::NaiveTime::parse_from_str(cfg.maintenance.at.trim(), "%H:%M") else { return }; // "off"
    let local = local(&cfg);
    if local.time() < at || last(&cfg)["day"] == local.format("%Y-%m-%d").to_string() || RUNNING.load(Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || run(&app));
}

fn local(cfg: &Config) -> chrono::DateTime<chrono_tz::Tz> {
    chrono::Utc::now().with_timezone(&cfg.server.timezone.parse().unwrap_or(chrono_tz::Europe::Paris))
}

fn thresholds(cfg: &Config, s: &Value, slow_minutes: u64) -> Vec<(String, String)> {
    let m = &cfg.maintenance;
    let mut a = vec![];
    if s["disk_free_gb"].as_f64().map_or(false, |f| f < m.disk_min_free_gb) {
        a.push(("disk".into(), format!("Disque : {} Go libres (seuil {} Go, occupé à {} %).", s["disk_free_gb"], m.disk_min_free_gb, s["disk_used_pct"])));
    }
    if s["db_mb"].as_f64().map_or(false, |x| x > m.db_max_mb) {
        a.push(("db".into(), format!("Base : {} Mo (seuil {} Mo).", s["db_mb"], m.db_max_mb)));
    }
    if slow_minutes >= 5 {
        a.push(("slow".into(), format!("Base lente : {slow_minutes} minutes de la dernière heure avec un tour de boucle > {SLOW_TICK_MS} ms.")));
    }
    a
}

/// One message per kind and per day.
fn alert(app: &App, kind: &str, msg: &str) {
    crate::ui::notify_key(app, Some(&format!("maint:{kind}:{}", local(&app.cfg()).format("%Y-%m-%d"))), "Maintenance", msg);
}

/// Full run; the report is kept in var/maintenance.json. None: already running.
pub fn run(app: &App) -> Option<Value> {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return None;
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| report(app)));
    RUNNING.store(false, Ordering::SeqCst);
    let cfg = app.cfg();
    let rep = r.unwrap_or_else(|_| json!({"day": local(&cfg).format("%Y-%m-%d").to_string(), "ts": now(), "ok": false, "error": "panic (see daemon.log)"}));
    let tmp = cfg.var().join("maintenance.json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(&rep).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, state_path(&cfg));
    }
    if let Some(e) = rep["error"].as_str() {
        alert(app, "failed", &format!("La maintenance de la base a échoué : {e}. Rien n'a été supprimé sans copie vérifiée."));
    }
    db::audit(&app.db.lock().unwrap(), "kernel", "maintenance", &format!("ok={} archived={} backup={}", rep["ok"], rep["archived"], rep["backup"]["file"]));
    Some(rep)
}

fn report(app: &App) -> Value {
    let cfg = app.cfg();
    let t0 = Instant::now();
    let mut rep = json!({"day": local(&cfg).format("%Y-%m-%d").to_string(), "ts": now(), "before": sizes(&cfg), "keep_online_days": keep_days(&cfg)});
    let res = (|| -> Result<()> {
        let path = cfg.var().join("hq.db");
        let ro = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        ro.busy_timeout(std::time::Duration::from_secs(10))?;
        let chk: String = ro.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        rep["integrity"] = json!(chk);
        if chk != "ok" {
            bail!("integrity check: {chk}");
        }
        rep["backup"] = backup(&cfg, &ro)?;
        rep["tables"] = json!(db::query_json(&ro, "SELECT COALESCE(m.tbl_name,s.name) name, ROUND(SUM(s.pgsize)/1048576.0,2) mb FROM dbstat s LEFT JOIN sqlite_master m ON m.name=s.name WHERE s.aggregate=TRUE GROUP BY 1 ORDER BY SUM(s.pgsize) DESC LIMIT 8", [])?);
        drop(ro);
        rep["archived"] = archive(app, &cfg)?;
        let c = app.db.lock().unwrap();
        c.execute_batch("PRAGMA optimize;")?;
        let _ = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(())
    })();
    rep["ok"] = json!(res.is_ok());
    if let Err(e) = res {
        rep["error"] = json!(format!("{e:#}"));
    }
    rep["after"] = sizes(&cfg);
    rep["dirs_mb"] = json!({"sessions": mb(dir_size(&cfg.var().join("sessions"))), "archive": mb(dir_size(&cfg.var().join("archive"))), "backup": mb(dir_size(&cfg.var().join("backup")))});
    rep["secs"] = json!((t0.elapsed().as_secs_f64() * 10.0).round() / 10.0);
    rep
}

/// `var/backup/hq-YYYYMMDD.db`: consistent compact copy, the last `backups` are kept (other files of the directory are never touched).
fn backup(cfg: &Config, ro: &Connection) -> Result<Value> {
    let dir = cfg.var().join("backup");
    std::fs::create_dir_all(&dir)?;
    let need = size(&cfg.var().join("hq.db")) * 2;
    if disk(&dir).map_or(false, |d| d.0 < need) {
        bail!("not enough disk space for a backup ({} MB needed)", mb(need));
    }
    let f = dir.join(format!("hq-{}.db", local(cfg).format("%Y%m%d")));
    let tmp = dir.join("hq.db.tmp");
    let _ = std::fs::remove_file(&tmp);
    ro.execute("VACUUM INTO ?", [tmp.to_string_lossy()])?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    let b = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let chk: String = b.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    drop(b);
    if chk != "ok" {
        bail!("backup unreadable: {chk}");
    }
    std::fs::rename(&tmp, &f)?;
    let dated = |n: &str| n.strip_prefix("hq-").and_then(|n| n.strip_suffix(".db")).map_or(false, |d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()));
    let mut all: Vec<PathBuf> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).filter(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, dated)).collect();
    all.sort();
    let n = all.len().saturating_sub(cfg.maintenance.backups.max(1));
    for p in &all[..n] {
        let _ = std::fs::remove_file(p);
    }
    Ok(json!({"file": f.file_name().and_then(|n| n.to_str()), "mb": mb(size(&f)), "kept": all.len() - n}))
}

/// Never less than 31 days: briefs, benchmarks and caps look back up to a month.
fn keep_days(cfg: &Config) -> i64 {
    cfg.maintenance.keep_online_days.max(31)
}

fn archive(app: &App, cfg: &Config) -> Result<Value> {
    let dir = cfg.var().join("archive");
    std::fs::create_dir_all(&dir)?;
    // UTC midnight: a day of the ledger is archived (and rolled up) whole
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(keep_days(cfg))).format("%Y-%m-%dT00:00:00Z").to_string();
    let mut out = serde_json::Map::new();
    for (table, key, sql) in plans() {
        let mut months: BTreeMap<String, Vec<rusqlite::types::Value>> = BTreeMap::new();
        {
            let ro = Connection::open_with_flags(cfg.var().join("hq.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let mut st = ro.prepare(&sql)?;
            let mut rows = st.query([&cutoff])?;
            while let Some(r) = rows.next()? {
                let t: String = r.get(1)?;
                let m = t.get(..7).filter(|m| m.bytes().all(|b| b.is_ascii_digit() || b == b'-')).ok_or_else(|| anyhow!("{table}: bad timestamp {t}"))?;
                months.entry(m.to_string()).or_default().push(r.get(0)?);
            }
        }
        let mut n = 0;
        for (m, keys) in &months {
            copy(cfg, &dir.join(format!("{m}.db")), table, key, keys)?;
            n += keys.len();
        }
        if table == "budget_ledger" && n > 0 {
            // one transaction: the daily totals appear exactly when the detail disappears
            let mut c = app.db.lock().unwrap();
            let tx = c.transaction()?;
            tx.execute("CREATE TEMP TABLE IF NOT EXISTS roll(k INTEGER PRIMARY KEY)", [])?;
            tx.execute("DELETE FROM temp.roll", [])?;
            {
                let mut st = tx.prepare("INSERT INTO temp.roll VALUES(?)")?;
                for k in months.values().flatten() {
                    st.execute([k])?;
                }
            }
            tx.execute("INSERT INTO ledger_daily SELECT substr(ts,1,10),project_id,agent_id,model,COUNT(DISTINCT session_id),COUNT(*),SUM(tokens_in),SUM(tokens_cached),SUM(tokens_out),SUM(cost_usd) FROM budget_ledger WHERE id IN (SELECT k FROM temp.roll) GROUP BY 1,2,3,4", [])?;
            tx.execute("DELETE FROM budget_ledger WHERE id IN (SELECT k FROM temp.roll)", [])?;
            tx.execute("DELETE FROM temp.roll", [])?;
            tx.commit()?;
        } else {
            let all: Vec<&rusqlite::types::Value> = months.values().flatten().collect();
            for b in all.chunks(500) {
                let q = format!("DELETE FROM {table} WHERE {key} IN ({})", vec!["?"; b.len()].join(","));
                app.db.lock().unwrap().execute(&q, rusqlite::params_from_iter(b.iter()))?;
                std::thread::sleep(std::time::Duration::from_millis(5)); // let the kernel work between batches
            }
        }
        out.insert(table.into(), json!(n));
    }
    Ok(Value::Object(out))
}

/// Copy rows into a monthly archive (idempotent), then check that every key is there.
fn copy(cfg: &Config, file: &Path, table: &str, key: &str, keys: &[rusqlite::types::Value]) -> Result<()> {
    let mut a = Connection::open(file)?;
    a.execute("ATTACH ? AS live", [format!("file:{}?mode=ro", cfg.var().join("hq.db").display())])?;
    a.execute_batch(&format!("CREATE TABLE IF NOT EXISTS main.{table} AS SELECT * FROM live.{table} WHERE 0; CREATE UNIQUE INDEX IF NOT EXISTS main.{table}_key ON {table}({key}); CREATE TEMP TABLE pick(k PRIMARY KEY);"))?;
    let cols = |a: &Connection, db: &str| -> Result<Vec<String>> { Ok(a.prepare(&format!("PRAGMA {db}.table_info({table})"))?.query_map([], |r| r.get(1))?.collect::<rusqlite::Result<_>>()?) };
    let (have, want) = (cols(&a, "main")?, cols(&a, "live")?);
    for c in want.iter().filter(|c| !have.contains(c)) {
        a.execute(&format!("ALTER TABLE main.{table} ADD COLUMN {c}"), [])?; // column added by a later migration
    }
    let tx = a.transaction()?;
    {
        let mut st = tx.prepare("INSERT INTO temp.pick VALUES(?)")?;
        for k in keys {
            st.execute([k])?;
        }
    }
    let l = want.join(",");
    tx.execute(&format!("INSERT OR IGNORE INTO main.{table}({l}) SELECT {l} FROM live.{table} WHERE {key} IN (SELECT k FROM temp.pick)"), [])?;
    tx.commit()?;
    let n: i64 = a.query_row(&format!("SELECT COUNT(*) FROM main.{table} WHERE {key} IN (SELECT k FROM temp.pick)"), [], |r| r.get(0))?;
    if n as usize != keys.len() {
        bail!("archive {}: {table} has {n} of {} rows", file.display(), keys.len());
    }
    Ok(())
}

/// Handoff of a session: online, else in the monthly archives.
pub fn handoff(c: &Connection, cfg: &Config, sid: &str) -> Option<String> {
    let get = |c: &Connection| c.query_row("SELECT json FROM handoffs WHERE session_id=?", params![sid], |r| r.get::<_, String>(0)).ok();
    get(c).or_else(|| {
        let mut f: Vec<PathBuf> = std::fs::read_dir(cfg.var().join("archive")).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |x| x == "db")).collect();
        f.sort();
        f.iter().rev().find_map(|p| get(&Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?))
    })
}
