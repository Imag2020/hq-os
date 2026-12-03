//! Agent-owned async jobs and services (C1, docs/COGNITIVE.md). Started by the kernel outside any session
//! (`hq job start`), they survive the end of the session and kernel restarts (own process group; the exit code
//! is written to a file), and wake their owner with `job.done`. Limits come from policy `agent_jobs` (code, not
//! prompts). A paused agent keeps its jobs and services running; an archived or deleted project stops them.
use crate::app::App;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection};
use serde_json::json;
use std::path::PathBuf;

fn dir(cfg: &Config) -> PathBuf {
    cfg.var().join("jobs")
}
pub fn log_file(cfg: &Config, id: i64) -> PathBuf {
    dir(cfg).join(format!("{id}.log"))
}
fn exit_file(cfg: &Config, id: i64) -> PathBuf {
    dir(cfg).join(format!("{id}.exit"))
}

fn alive(pid: i64) -> bool {
    pid > 0 && unsafe { libc::kill(-(pid as i32), 0) } == 0
}

fn tail(cfg: &Config, id: i64) -> String {
    let t = std::fs::read_to_string(log_file(cfg, id)).unwrap_or_default();
    let lines: Vec<&str> = t.lines().collect();
    let s = lines[lines.len().saturating_sub(15)..].join("\n");
    s.chars().rev().take(1200).collect::<Vec<_>>().into_iter().rev().collect()
}

/// Spawn `cmd` in projects/<p>/work: clean env, `nice`, optional `ulimit -v`, own process group, log + exit file.
fn spawn(app: &App, project: &str, id: i64, cmd: &str) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;
    let cfg = app.cfg();
    let pol = Policy::load(&cfg, project);
    std::fs::create_dir_all(dir(&cfg)).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(exit_file(&cfg, id));
    let out = std::fs::OpenOptions::new().create(true).append(true).open(log_file(&cfg, id)).map_err(|e| e.to_string())?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let ulimit = if pol.agent_jobs.mem_mb > 0 { format!("ulimit -v {}\n", pol.agent_jobs.mem_mb * 1024) } else { String::new() };
    let script = format!("{ulimit}(\n{cmd}\n)\necho $? > '{}'\n", exit_file(&cfg, id).display());
    let mut c = std::process::Command::new("nice");
    c.args(["-n", "10", "bash", "-c", &script])
        .current_dir(cfg.project_dir(project).join("work"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("LANG", "C.UTF-8")
        .env("HQ_PROJECT", project)
        .env("HQ_JOB", id.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0);
    let child = c.spawn().map_err(|e| format!("spawn: {e}"))?;
    let pid = child.id();
    app.jobs.lock().unwrap().insert(id, child);
    Ok(pid)
}

pub fn start(app: &App, project: &str, agent: Option<&str>, sid: Option<&str>, name: &str, cmd: &str, service: bool, timeout_min: Option<i64>) -> Result<String, String> {
    let cfg = app.cfg();
    let pol = Policy::load(&cfg, project);
    if name.is_empty() || name.len() > 40 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("name: letters, digits, - _ (≤ 40)".into());
    }
    if cmd.trim().is_empty() || cmd.chars().count() > 2000 {
        return Err("command: 1..2000 chars".into());
    }
    let timeout = if service { None } else { Some(timeout_min.unwrap_or(60).clamp(1, pol.agent_jobs.max_timeout_min.max(1))) };
    let id = {
        let c = app.db.lock().unwrap();
        let n = |kind: &str| -> i64 { c.query_row("SELECT COUNT(*) FROM jobs WHERE project_id=? AND kind=? AND status='running'", params![project, kind], |r| r.get(0)).unwrap_or(0) };
        if service && n("service") >= pol.agent_jobs.max_services {
            return Err(format!("limit: {} running services for this project (policy agent_jobs.max_services); stop one first", pol.agent_jobs.max_services));
        }
        if !service && n("job") >= pol.agent_jobs.max_running {
            return Err(format!("limit: {} running jobs for this project (policy agent_jobs.max_running); wait or stop one", pol.agent_jobs.max_running));
        }
        if c.query_row("SELECT 1 FROM jobs WHERE project_id=? AND name=? AND status='running'", params![project, name], |_| Ok(())).is_ok() {
            return Err(format!("a job named {name} is already running in this project (hq job list)"));
        }
        c.execute(
            "INSERT INTO jobs(project_id,agent_id,name,cmd,kind,status,started_at,timeout_min,session_id) VALUES(?,?,?,?,?,'running',?,?,?)",
            params![project, agent, name, cmd, if service { "service" } else { "job" }, now(), timeout, sid],
        )
        .map_err(|e| e.to_string())?;
        c.last_insert_rowid()
    };
    let log = log_file(&cfg, id);
    match spawn(app, project, id, cmd) {
        Ok(pid) => {
            let c = app.db.lock().unwrap();
            let _ = c.execute("UPDATE jobs SET pid=?, log=? WHERE id=?", params![pid as i64, log.display().to_string(), id]);
            db::event(&c, "job.started", Some(project), agent, None, json!({"job": id, "name": name, "kind": if service { "service" } else { "job" }}));
            Ok(format!(
                "J{id} {name} started ({}) — log {}; you will be woken when it ends{}",
                if service { "service, restarted on failure" } else { "job" },
                log.display(),
                timeout.map(|t| format!(" (killed after {t} min)")).unwrap_or_default()
            ))
        }
        Err(e) => {
            let c = app.db.lock().unwrap();
            let _ = c.execute("UPDATE jobs SET status='failed', ended_at=?, tail=? WHERE id=?", params![now(), e, id]);
            Err(e)
        }
    }
}

fn finish(c: &Connection, id: i64, project: &str, agent: Option<&str>, name: &str, status: &str, code: Option<i64>, tail: &str) {
    let _ = c.execute("UPDATE jobs SET status=?, exit_code=?, ended_at=?, tail=? WHERE id=?", params![status, code, now(), tail, id]);
    db::event(c, "job.done", Some(project), agent, None, json!({"job": id, "name": name, "status": status, "ok": status == "done", "code": code, "tail": tail}));
}

/// Every tick: reap, detect ends (exit file), timeouts, lost processes; restart failed services (≤ 3 per hour);
/// stop the jobs of archived/deleted projects.
pub fn scan(app: &App) {
    {
        let mut m = app.jobs.lock().unwrap();
        m.retain(|_, ch| !matches!(ch.try_wait(), Ok(Some(_))));
    }
    let cfg = app.cfg();
    let rows: Vec<(i64, String, Option<String>, String, String, i64, String, Option<i64>, i64, String, String)> = {
        let c = app.db.lock().unwrap();
        c.prepare("SELECT j.id,j.project_id,j.agent_id,j.name,j.kind,COALESCE(j.pid,0),j.started_at,j.timeout_min,j.restarts,j.cmd,COALESCE(p.status,'archived') FROM jobs j LEFT JOIN projects p ON p.id=j.project_id WHERE j.status='running'")
            .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?)))?.flatten().collect()))
            .unwrap_or_default()
    };
    for (id, project, agent, name, kind, pid, started, timeout, restarts, cmd, pstatus) in rows {
        let deleted = pstatus == "archived" || crate::db::one_json(&app.db.lock().unwrap(), "SELECT 1 AS x FROM projects WHERE id=? AND deleted_at IS NOT NULL", [&project]).ok().flatten().is_some();
        if deleted {
            if alive(pid) {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            }
            finish(&app.db.lock().unwrap(), id, &project, agent.as_deref(), &name, "stopped", None, "project archived or deleted");
            continue;
        }
        let young = chrono::DateTime::parse_from_rfc3339(&started).map_or(false, |s| (chrono::Utc::now() - s.with_timezone(&chrono::Utc)).num_seconds() < 60);
        if pid == 0 && young {
            continue; // being spawned by job.start (row inserted before the process exists)
        }
        let code: Option<i64> = std::fs::read_to_string(exit_file(&cfg, id)).ok().and_then(|s| s.trim().parse().ok());
        let ended = code.is_some() || !alive(pid);
        if !ended {
            let over = timeout.map_or(false, |t| chrono::DateTime::parse_from_rfc3339(&started).map_or(false, |s| (chrono::Utc::now() - s.with_timezone(&chrono::Utc)).num_seconds() > t * 60));
            if over {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                finish(&app.db.lock().unwrap(), id, &project, agent.as_deref(), &name, "killed", None, &format!("{}\nKILLED: timeout {} min", tail(&cfg, id), timeout.unwrap_or(0)));
            }
            continue;
        }
        let status = match code { Some(0) => "done", Some(_) => "failed", None => "lost" };
        if kind == "service" && status != "done" {
            let c = app.db.lock().unwrap();
            let recent: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE type='job.restarted' AND payload LIKE ? AND ts>=?", params![format!("%\"job\":{id},%"), (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)], |r| r.get(0)).unwrap_or(0);
            drop(c);
            if recent < 3 {
                if let Ok(p) = spawn(app, &project, id, &cmd) {
                    let c = app.db.lock().unwrap();
                    let _ = c.execute("UPDATE jobs SET pid=?, restarts=? WHERE id=?", params![p as i64, restarts + 1, id]);
                    db::event(&c, "job.restarted", Some(&project), None, None, json!({"job": id, "name": name, "after": status}));
                    continue;
                }
            }
        }
        finish(&app.db.lock().unwrap(), id, &project, agent.as_deref(), &name, status, code, &tail(&cfg, id));
    }
}

pub fn stop(app: &App, id: i64) -> Result<String, String> {
    let c = app.db.lock().unwrap();
    let (project, agent, name, pid): (String, Option<String>, String, i64) = c
        .query_row("SELECT project_id,agent_id,name,COALESCE(pid,0) FROM jobs WHERE id=? AND status='running'", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|_| format!("J{id}: no running job"))?;
    if alive(pid) {
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    }
    finish(&c, id, &project, agent.as_deref(), &name, "stopped", None, &tail(&app.cfg(), id));
    Ok(format!("J{id} {name} stopped"))
}

/// Brief block: the agent's running jobs and those that ended since `since`.
pub fn brief_block(c: &Connection, agent: &str, since: Option<&str>) -> String {
    let rows = db::query_json(
        c,
        "SELECT id,name,kind,status,started_at,ended_at,exit_code,log,tail FROM jobs WHERE agent_id=?1 AND (status='running' OR ended_at>=?2) ORDER BY id DESC LIMIT 8",
        params![agent, since.unwrap_or("")],
    )
    .unwrap_or_default();
    rows.iter()
        .map(|r| {
            let head = format!("J{} {} [{} {}] started {} log {}", r["id"], r["name"].as_str().unwrap_or(""), r["kind"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""), r["started_at"].as_str().unwrap_or(""), r["log"].as_str().unwrap_or(""));
            if r["status"] == "running" {
                head
            } else {
                format!("{head}\n  ended {} code {} — last lines:\n{}", r["ended_at"].as_str().unwrap_or(""), r["exit_code"], r["tail"].as_str().unwrap_or("").lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n"))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
