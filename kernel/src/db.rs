//! SQLite store. The kernel is its only writer (invariant 3).
use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;

const MIGRATIONS: &[&str] = &[include_str!("../migrations/001_init.sql"), include_str!("../migrations/002_p2.sql"), include_str!("../migrations/003_p4.sql"), include_str!("../migrations/004_p5.sql"), include_str!("../migrations/005_chat_archive.sql"), include_str!("../migrations/006_cognitive.sql"), include_str!("../migrations/007_c1.sql"), include_str!("../migrations/008_c2.sql"), include_str!("../migrations/009_maintenance.sql"), include_str!("../migrations/010_guard.sql"), include_str!("../migrations/011_growth.sql"), include_str!("../migrations/012_telegram.sql")];

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let c = Connection::open(path)?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "foreign_keys", "ON")?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    let v: usize = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, m) in MIGRATIONS.iter().enumerate().skip(v) {
        c.execute_batch(&format!("BEGIN;{m};PRAGMA user_version={};COMMIT;", i + 1))?;
    }
    Ok(c)
}

pub fn event(c: &Connection, typ: &str, project: Option<&str>, agent: Option<&str>, task: Option<i64>, payload: Value) -> i64 {
    let _ = c.execute(
        "INSERT INTO events(ts,type,project_id,agent_id,task_id,payload) VALUES(?,?,?,?,?,?)",
        params![now(), typ, project, agent, task, payload.to_string()],
    );
    c.last_insert_rowid()
}

pub fn audit(c: &Connection, actor: &str, action: &str, detail: &str) {
    let _ = c.execute("INSERT INTO audit(ts,actor,action,detail) VALUES(?,?,?,?)", params![now(), actor, action, detail]);
}

/// Row -> JSON object (all columns).
pub fn row_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let mut m = serde_json::Map::new();
    let stmt = r.as_ref();
    for i in 0..stmt.column_count() {
        let name = stmt.column_name(i)?.to_string();
        let v = match r.get_ref(i)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(x) => json!(x),
            rusqlite::types::ValueRef::Real(x) => json!(x),
            rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
            rusqlite::types::ValueRef::Blob(_) => Value::Null,
        };
        m.insert(name, v);
    }
    Ok(Value::Object(m))
}

pub fn query_json(c: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Value>> {
    let mut s = c.prepare(sql)?;
    let rows = s.query_map(p, row_json)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn one_json(c: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<Option<Value>> {
    Ok(c.query_row(sql, p, row_json).optional()?)
}

/// Start of the current local day (config timezone) as UTC ISO string.
pub fn day_start_utc(tz: &str) -> String {
    let tz: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::Europe::Paris);
    let local = chrono::Utc::now().with_timezone(&tz);
    let midnight = local.date_naive().and_hms_opt(0, 0, 0).unwrap();
    let start = midnight.and_local_timezone(tz).earliest().map(|d| d.with_timezone(&chrono::Utc)).unwrap_or_else(chrono::Utc::now);
    start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn spent_today(c: &Connection, tz: &str, project: Option<&str>) -> f64 {
    let start = day_start_utc(tz);
    let r = match project {
        Some(p) => c.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM budget_ledger WHERE ts>=? AND project_id=?", params![start, p], |r| r.get(0)),
        None => c.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM budget_ledger WHERE ts>=?", params![start], |r| r.get(0)),
    };
    r.unwrap_or(0.0)
}

/// True when the gateway refused a paid call today for `project` (or the holding cap) since the CEO last changed a budget.
pub fn budget_refused(c: &Connection, tz: &str, project: &str) -> bool {
    c.query_row(
        "SELECT 1 FROM events WHERE type='budget.exceeded' AND ts>=?1 AND ts>COALESCE((SELECT MAX(ts) FROM events WHERE type='budget.changed'),'')
         AND (project_id=?2 OR json_extract(payload,'$.scope')='total') LIMIT 1",
        rusqlite::params![day_start_utc(tz), project],
        |_| Ok(()),
    )
    .is_ok()
}
