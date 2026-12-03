//! CEO-facing read models (WUI and /rescue), notifications (message + rate-limited e-mail), morning brief, CoS chat.
use crate::app::App;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SYSTEM: &str = "hq"; // system project holding the Chief of Staff agent `hq.cos`

fn ago(h: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::hours(h)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// (passing checks now, 24 h ago, total) for the active milestone.
pub fn checks(c: &Connection, project: &str) -> Option<(String, i64, i64, usize)> {
    let (title, ex): (String, String) = c.query_row("SELECT title,exit_checks FROM milestones WHERE project_id=? AND status='active'", [project], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
    let ids: Vec<String> = serde_json::from_str(&ex).unwrap_or_default();
    let day = ago(24);
    let pass = |before: Option<&str>| {
        ids.iter()
            .filter(|id| c.query_row("SELECT passed FROM acceptance_runs WHERE project_id=?1 AND check_id=?2 AND (?3 IS NULL OR ts<?3) ORDER BY id DESC LIMIT 1", params![project, id, before], |r| r.get::<_, i64>(0)).unwrap_or(0) == 1)
            .count() as i64
    };
    Some((title, pass(None), pass(Some(&day)), ids.len()))
}

fn q(c: &Connection, sql: &str, p: impl rusqlite::Params) -> Value {
    json!(db::query_json(c, sql, p).unwrap_or_default())
}

pub fn portfolio(c: &Connection, cfg: &Config) -> Value {
    let ids: Vec<String> = c.prepare("SELECT id FROM projects WHERE deleted_at IS NULL AND id!=?1 ORDER BY status='archived', priority DESC, id").and_then(|mut s| Ok(s.query_map([SYSTEM], |r| r.get(0))?.flatten().collect())).unwrap_or_default();
    let mut rows = vec![];
    for p in ids {
        let pol = Policy::load(cfg, &p);
        let pr = db::one_json(c, "SELECT id,name,template,priority,status FROM projects WHERE id=?", [&p]).ok().flatten().unwrap_or_default();
        let ms = checks(c, &p);
        rows.push(json!({
            "project": pr, "urgent": pol.urgent,
            "milestone": ms.as_ref().map(|m| json!({"title": m.0, "pass": m.1, "pass_24h": m.2, "total": m.3})),
            "agents": q(c, "SELECT id,name,status,pause_reason,(SELECT role FROM sessions s WHERE s.agent_id=agents.id AND s.status='running' LIMIT 1) busy FROM agents WHERE project_id=? ORDER BY id", [&p]),
            "spent": db::spent_today(c, &cfg.server.timezone, Some(&p)), "cap": pol.budget_usd_per_day,
            "decisions": c.query_row("SELECT COUNT(*) FROM decisions WHERE project_id=? AND status='pending'", [&p], |r| r.get::<_, i64>(0)).unwrap_or(0),
            "running": c.query_row("SELECT COUNT(*) FROM sessions WHERE project_id=? AND status IN('queued','running')", [&p], |r| r.get::<_, i64>(0)).unwrap_or(0),
            "last_activity": c.query_row("SELECT MAX(COALESCE(ended_at,started_at,queued_at)) FROM sessions WHERE project_id=?", [&p], |r| r.get::<_, Option<String>>(0)).ok().flatten(),
            "digest": c.query_row("SELECT body FROM digests WHERE project_id=? AND kind='exec' ORDER BY ts DESC LIMIT 1", [&p], |r| r.get::<_, String>(0)).ok(),
        }));
    }
    // local slot occupancy, 24 hourly buckets (fraction busy)
    let now_t = chrono::Utc::now();
    let since = now_t - chrono::Duration::hours(24);
    let mut buckets = [0f64; 24];
    let spans: Vec<(String, Option<String>)> = c
        .prepare("SELECT started_at,ended_at FROM sessions WHERE model='local' AND started_at IS NOT NULL AND (ended_at IS NULL OR ended_at>?)")
        .and_then(|mut s| Ok(s.query_map([since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    let parse = |t: &str| chrono::DateTime::parse_from_rfc3339(t).ok().map(|d| d.with_timezone(&chrono::Utc));
    for (s, e) in spans {
        let (Some(s), e) = (parse(&s), e.as_deref().and_then(parse).unwrap_or(now_t)) else { continue };
        for (i, b) in buckets.iter_mut().enumerate() {
            let (bs, be) = (since + chrono::Duration::hours(i as i64), since + chrono::Duration::hours(i as i64 + 1));
            let ov = (e.min(be) - s.max(bs)).num_seconds().max(0) as f64;
            *b = (*b + ov / 3600.0).min(1.0);
        }
    }
    let brief = c.query_row("SELECT body,ts FROM messages WHERE from_id='brief' ORDER BY id DESC LIMIT 1", [], |r| Ok(json!({"body": r.get::<_, String>(0)?, "ts": r.get::<_, String>(1)?}))).ok();
    json!({"projects": rows, "local_slot_24h": buckets.to_vec(), "spent": db::spent_today(c, &cfg.server.timezone, None), "cap": cfg.budget.usd_per_day_total,
           "decisions": c.query_row("SELECT COUNT(*) FROM decisions WHERE status='pending'", [], |r| r.get::<_, i64>(0)).unwrap_or(0),
           "paused": cfg.var().join("PAUSED").exists(), "morning_brief": brief,
           "days": q(c, "SELECT substr(ts,1,10) day, ROUND(SUM(cost_usd),4) usd FROM budget_ledger WHERE ts>? GROUP BY day ORDER BY day", [ago(24 * 7)]),
           "running": q(c, "SELECT s.id,s.project_id,s.agent_id,s.role,s.model,s.status,s.started_at FROM sessions s WHERE s.status IN('queued','running') ORDER BY s.status DESC, s.queued_at LIMIT 30", []),
           "all_agents": q(c, "SELECT a.id,a.project_id,a.name,a.status FROM agents a JOIN projects p ON p.id=a.project_id WHERE p.deleted_at IS NULL AND p.status!='archived' AND a.status!='stopped' ORDER BY a.project_id,a.name", []),
           "threads_open": c.query_row("SELECT COUNT(*) FROM threads WHERE status!='closed'", [], |r| r.get::<_, i64>(0)).unwrap_or(0)})
}

fn project(c: &Connection, cfg: &Config, p: &str, a: &Value) -> Result<Value, String> {
    let pr = db::one_json(c, "SELECT * FROM projects WHERE id=?", [p]).map_err(|e| e.to_string())?.ok_or(format!("unknown project {p}"))?;
    let dir = cfg.project_dir(p);
    let kq = a["q"].as_str().filter(|x| !x.is_empty()).and_then(crate::knowledge::fts_query);
    let (kind, status) = (a["kind"].as_str().filter(|x| !x.is_empty()), a["status"].as_str().filter(|x| !x.is_empty()));
    let knowledge = match &kq {
        Some(fq) => q(c, "SELECT k.id,k.scope,k.kind,k.status,k.confidence,k.pinned,k.uses,k.title,k.body,k.tags FROM knowledge_fts JOIN knowledge k ON k.id=knowledge_fts.rowid WHERE knowledge_fts MATCH ?1 AND (k.project_id=?2 OR k.scope='global') AND (?3 IS NULL OR k.kind=?3) AND (?4 IS NULL OR k.status=?4) ORDER BY bm25(knowledge_fts) LIMIT 60", params![fq, p, kind, status]),
        None => q(c, "SELECT id,scope,kind,status,confidence,pinned,uses,title,body,tags FROM knowledge WHERE (project_id=?1 OR scope='global') AND (?2 IS NULL OR kind=?2) AND (CASE WHEN ?3 IS NULL THEN status!='archived' ELSE status=?3 END) ORDER BY pinned DESC,confidence DESC,id DESC LIMIT 60", params![p, kind, status]),
    };
    let mut milestones = db::query_json(c, "SELECT id,ord,title,goal,status,exit_checks FROM milestones WHERE project_id=? ORDER BY ord", [p]).unwrap_or_default();
    for m in milestones.iter_mut() {
        let ids: Vec<String> = serde_json::from_str(m["exit_checks"].as_str().unwrap_or("[]")).unwrap_or_default();
        m["checks"] = json!(ids
            .iter()
            .map(|id| {
                let last = db::one_json(c, "SELECT passed,ts,output_tail FROM acceptance_runs WHERE project_id=? AND check_id=? ORDER BY id DESC LIMIT 1", params![p, id]).ok().flatten();
                json!({"id": id, "last": last, "desc": check_desc(&dir, id)})
            })
            .collect::<Vec<_>>());
    }
    let mut dash = vec![];
    if let Ok(rd) = std::fs::read_dir(dir.join("work/dashboard")) {
        for e in rd.flatten() {
            dash.push(e.file_name().to_string_lossy().to_string());
        }
    }
    dash.sort();
    let tz = &cfg.server.timezone;
    let pol = Policy::load(cfg, p);
    // documents the CEO can open: charter/milestones, then the work/ tree's own docs and configs (not data, not the legacy snapshot)
    let mut docs: Vec<String> = ["charter.md", "milestones.md"].iter().filter(|f| dir.join(f).is_file()).map(|f| f.to_string()).collect();
    let mut found = vec![];
    walk_docs(&dir.join("work"), "work", 0, &mut found);
    found.sort_by_key(|f| (!f.ends_with("README.md"), f.matches('/').count(), f.clone()));
    docs.extend(found.into_iter().take(60));
    Ok(json!({
        "project": pr, "policy": std::fs::read_to_string(dir.join("policy.yaml")).unwrap_or_default(),
        "charter": std::fs::read_to_string(dir.join("charter.md")).unwrap_or_default(),
        "digest_exec": c.query_row("SELECT body FROM digests WHERE project_id=? AND kind='exec' ORDER BY ts DESC LIMIT 1", [p], |r| r.get::<_, String>(0)).ok(),
        "digest_state": c.query_row("SELECT body FROM digests WHERE project_id=? AND kind='state' ORDER BY ts DESC LIMIT 1", [p], |r| r.get::<_, String>(0)).ok(),
        "milestones": milestones,
        "tasks": q(c, "SELECT id,status,agent_id,priority,attempts,title,updated_at FROM tasks WHERE project_id=? AND (status IN('draft','ready','running','review','blocked') OR updated_at>?) ORDER BY priority DESC,id DESC LIMIT 120", params![p, ago(24 * 7)]),
        "sessions": q(c, "SELECT id,agent_id,role,task_id,model,status,queued_at,started_at,ended_at,tokens_in,tokens_out,cost_usd,brief_tokens,exit_reason FROM sessions WHERE project_id=? ORDER BY COALESCE(started_at,queued_at) DESC LIMIT 40", [p]),
        "knowledge": knowledge, "state": q(c, "SELECT key,value,updated_by,updated_at FROM state WHERE project_id=? ORDER BY key LIMIT 200", [p]),
        "agents": q(c, "SELECT a.id,a.name,a.runtime,a.status,a.pause_reason,a.mode,(SELECT id FROM sessions s WHERE s.agent_id=a.id AND s.status='running' LIMIT 1) running,(SELECT role FROM sessions s WHERE s.agent_id=a.id AND s.status='running' LIMIT 1) running_role,(SELECT COUNT(*) FROM sessions s WHERE s.agent_id=a.id) n_sessions,(SELECT ROUND(SUM(cost_usd),4) FROM sessions s WHERE s.agent_id=a.id) cost,(SELECT MAX(ended_at) FROM sessions s WHERE s.agent_id=a.id) last FROM agents a WHERE a.project_id=? ORDER BY a.id", [p]),
        "threads": crate::threads::list(c, Some(p), None)["threads"].clone(),
        "decisions": q(c, "SELECT * FROM decisions WHERE project_id=? AND status='pending' ORDER BY deadline", [p]),
        "budget": {"today": db::spent_today(c, tz, Some(p)), "cap": Policy::load(cfg, p).budget_usd_per_day,
                   "days": q(c, "SELECT substr(ts,1,10) day, ROUND(SUM(cost_usd),4) usd, SUM(tokens_in) tin, SUM(tokens_out) tout FROM budget_ledger WHERE project_id=? AND ts>? GROUP BY day ORDER BY day", params![p, ago(24 * 7)])},
        "dashboard": dash, "docs": docs,
        "routing": pol.routing, "schedule": pol.schedule, "time_budget_min": pol.time_budget_min, "urgent": pol.urgent,
        "activity": q(c, "SELECT s.id,s.agent_id,s.role,s.task_id,s.model,s.status,s.started_at,s.ended_at,s.cost_usd,s.tokens_in,s.tokens_out,t.title task_title,json_extract(h.json,'$.summary') summary,json_extract(h.json,'$.outcome') outcome,json_extract(h.json,'$.next') next FROM sessions s LEFT JOIN handoffs h ON h.session_id=s.id LEFT JOIN tasks t ON t.id=s.task_id WHERE s.project_id=? AND s.started_at IS NOT NULL ORDER BY s.started_at DESC LIMIT 12", [p]),
    }))
}

/// First line of an acceptance check's docstring / comment: what it verifies, in the author's words.
fn check_desc(dir: &std::path::Path, id: &str) -> String {
    let Ok(rd) = std::fs::read_dir(dir.join("acceptance")) else { return String::new() };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.split('.').next() != Some(id) || n.ends_with(".md") || n.ends_with(".txt") {
            continue;
        }
        let t = std::fs::read_to_string(e.path()).unwrap_or_default();
        for l in t.lines().skip(1).take(6) {
            let l = l.trim().trim_start_matches("\"\"\"").trim_start_matches('#').trim();
            if !l.is_empty() {
                return l.trim_end_matches("\"\"\"").to_string();
            }
        }
    }
    String::new()
}

fn walk_docs(d: &std::path::Path, rel: &str, depth: usize, out: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if n.starts_with('.') || ["data", "legacy", "node_modules", "venv", ".venv", "__pycache__", "dashboard"].contains(&n.as_str()) {
            continue;
        }
        let r = format!("{rel}/{n}");
        if e.path().is_dir() {
            if depth < 2 {
                walk_docs(&e.path(), &r, depth + 1, out);
            }
        } else if [".md", ".yaml", ".yml", ".toml", ".txt"].iter().any(|x| n.ends_with(x)) {
            out.push(r);
        }
    }
}

/// `hq view <name>` / POST /api/kernel/view — CEO read models for the WUI and /rescue.
pub fn view(app: &App, a: &Value) -> Result<Value, String> {
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    let p = a["project"].as_str().filter(|x| !x.is_empty());
    let lim = a["limit"].as_i64().unwrap_or(50).clamp(1, 500);
    Ok(match a["name"].as_str().unwrap_or("") {
        "portfolio" => portfolio(&c, &cfg),
        "project" => project(&c, &cfg, p.ok_or("missing project")?, a)?,
        "progress" => crate::progress::report(&c, &cfg, p.ok_or("missing project")?),
        "bench" => crate::progress::bench(&c, a["days"].as_i64().unwrap_or(30).clamp(1, 365)),
        // events/audit joined with the session (role, agent, task title) so the WUI can say what happened in words
        "events" => json!({"events": q(&c, "SELECT e.id,e.ts,e.type,e.project_id,COALESCE(e.agent_id,s.agent_id) agent_id,COALESCE(e.task_id,s.task_id) task_id,e.payload,s.id session_id,s.role s_role,s.model s_model,t.title task_title
            FROM events e LEFT JOIN sessions s ON s.id=json_extract(e.payload,'$.session') LEFT JOIN tasks t ON t.id=COALESCE(e.task_id,s.task_id)
            WHERE (?1 IS NULL OR e.project_id=?1) AND (?3 OR e.type NOT IN('session.started','notify','timer.fired','acceptance.changed')) ORDER BY e.id DESC LIMIT ?2", params![p, lim, a["all"].as_bool().unwrap_or(false)])}),
        "audit" => json!({"audit": q(&c, "SELECT a.*,s.role s_role,s.task_id s_task,s.project_id s_project FROM audit a LEFT JOIN sessions s ON s.id=substr(a.actor,instr(a.actor,'@')+1) ORDER BY a.id DESC LIMIT ?", [lim])}),
        "usage" => usage(&c, &cfg, a["days"].as_i64().unwrap_or(7).clamp(1, 90)),
        "capacity" => capacity(app, &c, &cfg),
        "maintenance" => json!({"last": crate::maintenance::last(&cfg), "now": crate::maintenance::sizes(&cfg), "config": {"at": cfg.maintenance.at, "keep_online_days": cfg.maintenance.keep_online_days, "backups": cfg.maintenance.backups, "db_max_mb": cfg.maintenance.db_max_mb, "disk_min_free_gb": cfg.maintenance.disk_min_free_gb}}),
        "decisions" => json!({"pending": auto_at(&c, &cfg, q(&c, "SELECT d.*,(SELECT MIN(ts) FROM events e WHERE e.type='human.needed' AND json_extract(e.payload,'$.decision')=d.id) asked_at FROM decisions d WHERE status='pending' ORDER BY deadline", [])), "recent": q(&c, "SELECT * FROM decisions WHERE status!='pending' ORDER BY answered_at DESC LIMIT 20", [])}),
        "chat" => {
            let agent = chat_agent(&c, &cfg, p);
            // newest first; archived messages hidden unless `archived: true`
            let m = q(&c, &format!("SELECT id,ts,from_kind,from_id,to_agent,kind,body,archived_at FROM messages WHERE ({}) AND (?2 OR archived_at IS NULL) ORDER BY id DESC LIMIT ?3", chat_where(&agent)), params![agent, a["archived"].as_bool().unwrap_or(false), lim]);
            let archived: i64 = c.query_row(&format!("SELECT COUNT(*) FROM messages WHERE ({}) AND archived_at IS NOT NULL", chat_where(&agent)), [&agent], |r| r.get(0)).unwrap_or(0);
            json!({"agent": agent, "messages": m, "archived": archived, "busy": q(&c, "SELECT id,role,status,route,model,queued_at,started_at FROM sessions WHERE agent_id=? AND role IN('cos','lead','core') AND status IN('queued','running')", [&agent])})
        }
        "session" => session_view(&c, &cfg, a["id"].as_str().ok_or("missing id")?)?,
        "threads" => crate::threads::list(&c, p, a["id"].as_i64()),
        "collections" => json!({"collections": q(&c, "SELECT collection, COUNT(*) docs, (SELECT COUNT(*) FROM library_chunks ch JOIN library_docs d2 ON d2.id=ch.doc_id WHERE d2.collection=d.collection) chunks, MAX(added_at) last FROM library_docs d GROUP BY collection", []),
                                "docs": q(&c, "SELECT id,collection,title,year,arxiv_id,added_at FROM library_docs WHERE (?1 IS NULL OR collection=?1) ORDER BY id DESC LIMIT ?2", params![a["collection"].as_str().filter(|x| !x.is_empty()), lim])}),
        "system" => {
            let health = app.health.lock().unwrap().iter().map(|(k, v)| (k.clone(), json!(v.1))).collect::<serde_json::Map<_, _>>();
            let probed = app.probed.lock().unwrap().clone();
            let models: Vec<Value> = cfg.models.iter().map(|(k, m)| json!({"alias": k, "model": probed.get(k).map_or(m.model.clone(), |p| p.2.clone()), "slots": probed.get(k).map(|p| p.0), "resource": m.resource, "ctx": m.limit(), "paid": m.paid(), "price_in": m.price_in, "price_out": m.price_out, "healthy": health.get(k)})).collect();
            json!({"models": models, "resources": cfg.resources, "budget": {"spent": db::spent_today(&c, &cfg.server.timezone, None), "cap": cfg.budget.usd_per_day_total},
                   "peak_windows": cfg.peak_windows, "wui_auto_deploy": cfg.wui.auto_deploy,
                   "by_project": q(&c, "SELECT project_id, ROUND(SUM(cost_usd),4) usd FROM budget_ledger WHERE ts>=? GROUP BY project_id", [db::day_start_utc(&cfg.server.timezone)])})
        }
        "templates" => {
            let mut t = vec![];
            if let Ok(rd) = std::fs::read_dir(cfg.paths.root.join("templates")) {
                for e in rd.flatten().filter(|e| e.path().is_dir()) {
                    let n = e.file_name().to_string_lossy().to_string();
                    if n != "system" {
                        let read = |f: &str| std::fs::read_to_string(e.path().join(f)).unwrap_or_default();
                        t.push(json!({"name": n, "about": read("README.md").lines().next().unwrap_or("").trim_start_matches('#').trim(), "charter": read("charter.md"), "milestones": read("milestones.md"),
                                      "agents": std::fs::read_dir(e.path().join("agents")).map(|r| r.flatten().map(|x| x.file_name().to_string_lossy().trim_end_matches(".md").to_string()).collect::<Vec<_>>()).unwrap_or_default()}));
                    }
                }
            }
            t.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            json!({"templates": t, "models": cfg.models.keys().collect::<Vec<_>>(), "resources": cfg.resources.keys().collect::<Vec<_>>()})
        }
        n => return Err(format!("unknown view {n:?} (portfolio, project, events, audit, decisions, chat, collections, system, templates)")),
    })
}

// ---------- notifications ----------

/// Message to the CEO (WUI) + e-mail through notify.mailer, at most notify.max_per_day mails per local day.
/// `key` deduplicates (same key never notified twice).
pub fn notify_key(app: &App, key: Option<&str>, subject: &str, body: &str) {
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    if let Some(k) = key {
        if c.query_row("SELECT 1 FROM events WHERE type='notify' AND json_extract(payload,'$.key')=?", [k], |_| Ok(())).is_ok() {
            return;
        }
    }
    let from = if key.map_or(false, |k| k.starts_with("brief:")) { "brief" } else { "kernel" };
    let _ = c.execute("INSERT INTO messages(ts,from_kind,from_id,to_agent,kind,body) VALUES(?,'kernel',?,'ceo','info',?)", params![now(), from, format!("{subject}\n{body}")]);
    db::event(&c, "notify", None, None, None, json!({"key": key, "subject": subject}));
    let Some(_) = app.env.get(&cfg.notify.email_to_env).filter(|x| !x.is_empty()) else { return };
    let sent: i64 = c.query_row("SELECT COUNT(*) FROM audit WHERE action='mail' AND ts>=?", [db::day_start_utc(&cfg.server.timezone)], |r| r.get(0)).unwrap_or(0);
    if sent >= cfg.notify.max_per_day as i64 {
        db::audit(&c, "kernel", "mail.skipped", &format!("daily limit {} — {subject}", cfg.notify.max_per_day));
        return;
    }
    db::audit(&c, "kernel", "mail", subject);
    drop(c);
    let (cmd, env, log, subject, body) = (cfg.expand(&cfg.notify.mailer), app.env.clone(), cfg.var().join("logs/mail.log"), subject.to_string(), body.to_string());
    std::thread::spawn(move || {
        use std::io::Write;
        let _ = std::fs::create_dir_all(log.parent().unwrap());
        let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) else { return };
        let child = std::process::Command::new("sh").arg("-c").arg(format!("exec {cmd} \"$1\"")).arg("sh").arg(&subject).envs(env).stdin(std::process::Stdio::piped()).stdout(f.try_clone().unwrap()).stderr(f).spawn();
        if let Ok(mut ch) = child {
            if let Some(mut i) = ch.stdin.take() {
                let _ = i.write_all(body.as_bytes());
            }
            let _ = ch.wait();
        }
    });
}

pub fn notify(app: &App, subject: &str, body: &str) {
    notify_key(app, None, subject, body)
}

/// Deterministic aggregation of the project digests (no LLM call: the prose is the gardeners').
pub fn morning_brief(c: &Connection, cfg: &Config) -> String {
    let tz: chrono_tz::Tz = cfg.server.timezone.parse().unwrap_or(chrono_tz::Europe::Paris);
    let today = chrono::Utc::now().with_timezone(&tz);
    let yday_start = db::day_start_utc(&cfg.server.timezone);
    let y0 = (chrono::DateTime::parse_from_rfc3339(&yday_start).map(|d| d.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now()) - chrono::Duration::days(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let yspent: f64 = c.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM budget_ledger WHERE ts>=? AND ts<?", params![y0, yday_start], |r| r.get(0)).unwrap_or(0.0);
    let mut t = format!("Brief du matin — {}\nBudget : hier ${yspent:.2} · aujourd'hui ${:.2} / ${:.2}\n", today.format("%Y-%m-%d"), db::spent_today(c, &cfg.server.timezone, None), cfg.budget.usd_per_day_total);
    let dec = db::query_json(c, "SELECT id,project_id,question,default_option,deadline FROM decisions WHERE status='pending' ORDER BY deadline LIMIT 6", []).unwrap_or_default();
    t.push_str(&format!("Décisions en attente : {}\n", if dec.is_empty() { "rien".to_string() } else { dec.len().to_string() }));
    for d in &dec {
        t.push_str(&format!("  #{} [{}] {} — défaut {} à {}\n", d["id"], d["project_id"].as_str().unwrap_or("-"), d["question"].as_str().unwrap_or(""), d["default_option"].as_str().unwrap_or("-"), d["deadline"].as_str().unwrap_or("-")));
    }
    for p in portfolio(c, cfg)["projects"].as_array().cloned().unwrap_or_default() {
        let id = p["project"]["id"].as_str().unwrap_or("");
        t.push_str(&format!("\n== {id} (prio {}, {}) ==\n", p["project"]["priority"], p["project"]["status"].as_str().unwrap_or("")));
        match p["digest"].as_str() {
            Some(d) => t.push_str(d.trim_end()),
            None => t.push_str(&match checks(c, id) {
                Some((m, a, b, n)) => format!("OBJECTIF  {m} — checks {a}/{n} ({:+} en 24 h)\n(pas encore de digest exécutif)", a - b),
                None => "(aucun jalon actif, pas de digest)".into(),
            }),
        }
        t.push('\n');
    }
    t
}

/// Every 30 s: kernel events worth a notification, decisions expiring < 2 h, global budget, morning brief.
pub fn tick(app: &Arc<App>) {
    {
        let mut sup = app.wui.lock().unwrap();
        if sup.last_ui.map_or(false, |t| t.elapsed() < Duration::from_secs(app.cfg().wui.health_every_s.clamp(1, 30))) {
            return;
        }
        sup.last_ui = Some(Instant::now());
    }
    let cfg = app.cfg();
    let hour = chrono::Utc::now().format("%Y%m%d%H").to_string();
    let do_purge = {
        let mut sup = app.wui.lock().unwrap();
        let d = sup.last_purge != hour;
        sup.last_purge = hour;
        d
    };
    if do_purge {
        let r = purge(app);
        if !r.starts_with("purged 0 raw logs, 0 ") {
            db::audit(&app.db.lock().unwrap(), "kernel", "purge", &r);
        }
    }
    crate::maintenance::tick(app, do_purge);
    let mut todo: Vec<(String, String, String)> = vec![];
    {
        let c = app.db.lock().unwrap();
        let mut sup = app.wui.lock().unwrap();
        if sup.notify_cursor == 0 {
            sup.notify_cursor = c.query_row("SELECT COALESCE(MAX(id),0) FROM events", [], |r| r.get(0)).unwrap_or(0).max(1);
        }
        let rows: Vec<(i64, String, Option<String>, String)> = c
            .prepare("SELECT id,type,project_id,COALESCE(payload,'') FROM events WHERE id>? AND type IN('human.needed','kernel.error') ORDER BY id LIMIT 50")
            .and_then(|mut s| Ok(s.query_map([sup.notify_cursor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.flatten().collect()))
            .unwrap_or_default();
        sup.notify_cursor = c.query_row("SELECT COALESCE(MAX(id),0) FROM events", [], |r| r.get(0)).unwrap_or(sup.notify_cursor);
        drop(sup);
        for (id, typ, p, payload) in rows {
            let pl: Value = serde_json::from_str(&payload).unwrap_or_default();
            if typ == "human.needed" {
                let qn: String = pl["decision"].as_i64().and_then(|d| c.query_row("SELECT question FROM decisions WHERE id=?", [d], |r| r.get(0)).ok()).unwrap_or_default();
                todo.push((format!("ev:{id}"), format!("Décision demandée [{}]", p.unwrap_or_default()), format!("{qn}\n(hq decisions, ou la WUI /decisions)")));
            } else {
                todo.push((format!("kerr:{}:{}", &now()[..13], pl["reason"].as_str().unwrap_or("").chars().take(60).collect::<String>()), "Erreur noyau".into(), payload));
            }
        }
        let soon = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        for d in db::query_json(&c, "SELECT id,project_id,question,default_option,deadline FROM decisions WHERE status='pending' AND deadline>? AND deadline<=?", params![now(), soon]).unwrap_or_default() {
            todo.push((format!("expiring:{}", d["id"]), format!("Décision #{} expire bientôt", d["id"]), format!("{} — défaut « {} » à {}", d["question"].as_str().unwrap_or(""), d["default_option"].as_str().unwrap_or("-"), d["deadline"].as_str().unwrap_or(""))));
        }
        let tz: chrono_tz::Tz = cfg.server.timezone.parse().unwrap_or(chrono_tz::Europe::Paris);
        let local = chrono::Utc::now().with_timezone(&tz);
        let day = local.format("%Y-%m-%d").to_string();
        let spent = db::spent_today(&c, &cfg.server.timezone, None);
        if spent >= cfg.budget.usd_per_day_total {
            todo.push((format!("budget:{day}"), "Budget global atteint".into(), format!("${spent:.2} / ${:.2} — repli sur le modèle local jusqu'à minuit.", cfg.budget.usd_per_day_total)));
        }
        if let Ok(at) = chrono::NaiveTime::parse_from_str(cfg.notify.digest_at.trim(), "%H:%M") {
            let mins = (local.time() - at).num_minutes();
            if (0..180).contains(&mins) {
                todo.push((format!("brief:{day}"), format!("Brief du matin {day}"), morning_brief(&c, &cfg)));
            }
        }
    }
    for (k, s, b) in todo {
        notify_key(app, Some(&k), &s, &b);
    }
}

// ---------- chat: CEO ↔ Chief of Staff (holding) or ↔ project lead (`<p>.planner`, session role `lead`) ----------

/// Agent the CEO talks to: hq.cos (holding), the project's root mission agent (Cognitive Core), or its planner (lead).
pub fn chat_agent(c: &Connection, cfg: &Config, project: Option<&str>) -> String {
    match project {
        None => "hq.cos".into(),
        Some(p) if p == SYSTEM => "hq.cos".into(),
        Some(p) => Policy::load(cfg, p)
            .chat_agent
            .map(|n| format!("{p}.{n}"))
            .filter(|id| c.query_row("SELECT 1 FROM agents WHERE id=? AND status!='stopped'", [id], |_| Ok(())).is_ok())
            .map_or_else(|| c.query_row("SELECT id FROM agents WHERE project_id=? AND mode='mission' AND parent_id IS NULL AND status!='stopped' ORDER BY created_at, id LIMIT 1", [p], |r| r.get(0)).unwrap_or_else(|_| format!("{p}.planner")), |id| id),
    }
}

/// CEO message; queues one answering session (coalesced). `deep` = stronger model (cos_deep / planner routing).
pub fn chat(app: &App, project: Option<&str>, body: &str, deep: bool) -> Result<String, String> {
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    let agent = chat_agent(&c, &cfg, project);
    if crate::cognitive::is_mission(&c, &agent) {
        drop(c);
        return chat_mission(app, project.unwrap_or(""), &agent, body, deep);
    }
    let (p, role) = if agent == "hq.cos" { (SYSTEM.to_string(), "cos") } else { (project.unwrap_or("").to_string(), "lead") };
    if c.query_row("SELECT 1 FROM agents WHERE id=? AND status='active'", [&agent], |_| Ok(())).is_err() {
        return Err(format!("no active agent {agent} to answer (role agents are created by `project new`; the CoS at daemon start)"));
    }
    if body.trim().is_empty() || body.chars().count() > 4000 {
        return Err("message: 1..4000 chars".into());
    }
    c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'ceo','ceo',?,?,'message',?)", params![now(), p, agent, body]).map_err(|e| e.to_string())?;
    let deep_route = if role == "cos" { "cos_deep" } else if Policy::load(&cfg, &p).routing.contains_key("strategy") { "strategy" } else { "planner" };
    let queued: Option<String> = c.query_row("SELECT id FROM sessions WHERE agent_id=? AND role=? AND status='queued'", params![agent, role], |r| r.get(0)).ok();
    let running = c.query_row("SELECT 1 FROM sessions WHERE agent_id=? AND role=? AND status='running'", params![agent, role], |_| Ok(())).is_ok();
    match queued {
        Some(sid) if deep => {
            let _ = c.execute("UPDATE sessions SET route=? WHERE id=?", params![deep_route, sid]);
        }
        Some(_) => {}
        None => {
            let sid = crate::triggers::enqueue(&c, &cfg, &p, &agent, role, None, None);
            let _ = c.execute("UPDATE sessions SET route=? WHERE id=?", params![if deep { Some(deep_route) } else { None }, sid]);
        }
    }
    db::audit(&c, "ceo", "chat", &format!("{agent}: {}", body.chars().take(80).collect::<String>()));
    Ok(format!("sent to {agent}{}{}", if deep { " (deep thinking)" } else { "" }, if running { " — a session is running; the next one answers" } else { "" }))
}

/// Chat with a mission agent: one identity, no parallel `lead` session. A running session gets the message now
/// (steer); otherwise the agent wakes at once (backoff and wait cancelled; human pauses are kept).
fn chat_mission(app: &App, p: &str, agent: &str, body: &str, deep: bool) -> Result<String, String> {
    let cfg = app.cfg();
    if body.trim().is_empty() || body.chars().count() > 4000 {
        return Err("message: 1..4000 chars".into());
    }
    let c = app.db.lock().unwrap();
    let status: String = c.query_row("SELECT status FROM agents WHERE id=?", [agent], |r| r.get(0)).map_err(|e| e.to_string())?;
    c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'ceo','ceo',?,?,'message',?)", params![now(), p, agent, body]).map_err(|e| e.to_string())?;
    let mid = c.last_insert_rowid();
    let _ = c.execute("UPDATE agents SET wake_at=NULL WHERE id=?", [agent]);
    db::audit(&c, "ceo", "chat", &format!("{agent}: {}", body.chars().take(80).collect::<String>()));
    let busy = c.query_row("SELECT 1 FROM sessions WHERE agent_id=? AND status IN('queued','running')", [agent], |_| Ok(())).is_ok();
    if !busy && status == "active" {
        let sid = crate::triggers::enqueue(&c, &cfg, p, agent, crate::cognitive::ROLE, None, None);
        let _ = c.execute("UPDATE sessions SET priority_score=priority_score+40, route=? WHERE id=?", params![if deep { Some("unblock") } else { None }, sid]);
    }
    drop(c);
    let n = crate::cognitive::steer(app, |l| l.agent == agent, &format!("HQ: message M{mid} from the CEO: {body}\nAnswer it now with `hq msg send --to ceo \"...\"` (French, concise); if it corrects your work, apply it, then continue."));
    Ok(format!("sent to {agent}{}", if status != "active" { format!(" — agent is {status}: it will read it when resumed") } else if n > 0 { " — delivered to the running session".into() } else { String::new() }))
}

/// SQL condition selecting the CEO ↔ `?1` conversation (the CoS also sees every agent→CEO message).
fn chat_where(agent: &str) -> &'static str {
    if agent == "hq.cos" {
        "(from_kind='ceo' AND to_agent=?1 AND kind='message') OR to_agent='ceo'"
    } else {
        "(from_kind='ceo' AND to_agent=?1 AND kind='message') OR (to_agent='ceo' AND from_id=?1)"
    }
}

fn chat_rows(c: &Connection, agent: &str, n: i64) -> Vec<Value> {
    db::query_json(c, "SELECT * FROM (SELECT id,ts,from_kind,from_id,to_agent,kind,body FROM messages WHERE (from_kind='ceo' AND to_agent=?1 AND kind='message') OR (to_agent='ceo' AND from_id=?1) ORDER BY id DESC LIMIT ?2) ORDER BY id", params![agent, n]).unwrap_or_default()
}

/// CEO: hide old messages of a conversation from the WUI (kept in the DB; the agent's brief is unchanged).
/// `keep` = number of most recent messages left visible.
pub fn chat_archive(app: &App, project: Option<&str>, keep: i64) -> Result<String, String> {
    let c = app.db.lock().unwrap();
    let agent = chat_agent(&c, &app.cfg(), project);
    let sql = format!("UPDATE messages SET archived_at=?2 WHERE archived_at IS NULL AND ({w}) AND id NOT IN (SELECT id FROM messages WHERE ({w}) ORDER BY id DESC LIMIT ?3)", w = chat_where(&agent));
    let n = c.execute(&sql, params![agent, now(), keep.max(0)]).map_err(|e| e.to_string())?;
    db::audit(&c, "ceo", "chat.archive", &format!("{agent}: {n} message(s), kept {keep}"));
    Ok(format!("archived {n} message(s) of the conversation with {agent}"))
}

/// Brief block: the conversation of the CEO with `agent` (last 12 messages).
pub fn chat_block(c: &Connection, agent: &str) -> String {
    let rows = chat_rows(c, agent, 12);
    if rows.is_empty() {
        return "(no message)".into();
    }
    rows.iter().map(|r| format!("[M{}] {} {}: {}", r["id"], r["ts"].as_str().unwrap_or(""), if r["from_kind"] == "ceo" { "CEO" } else { "you" }, r["body"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n")
}

// ---------- project deletion, session view, log purge ----------

/// Soft delete: agents stopped, queued sessions cancelled, running ones killed, files moved to var/trash/.
/// The DB keeps the history (budget ledger, handoffs); the slug cannot be reused.
pub fn delete_project(app: &App, p: &str) -> Result<String, String> {
    if p == SYSTEM {
        return Err("the system project cannot be deleted".into());
    }
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    let n = c.execute("UPDATE projects SET status='archived', deleted_at=? WHERE id=? AND deleted_at IS NULL", params![now(), p]).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err(format!("unknown project {p}"));
    }
    let _ = c.execute("UPDATE agents SET status='stopped', pause_reason='project deleted' WHERE project_id=?", [p]);
    let _ = c.execute("UPDATE sessions SET status='killed', exit_reason='project deleted', ended_at=? WHERE project_id=? AND status='queued'", params![now(), p]);
    let _ = c.execute("UPDATE decisions SET status='cancelled' WHERE project_id=? AND status='pending'", [p]);
    for l in app.live.lock().unwrap().values_mut().filter(|l| l.project == p) {
        l.kill = Some("project deleted".into());
    }
    let trash = cfg.var().join("trash");
    let _ = std::fs::create_dir_all(&trash);
    let dst = trash.join(format!("{p}-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S")));
    let moved = std::fs::rename(cfg.project_dir(p), &dst).is_ok();
    db::event(&c, "project.deleted", Some(p), None, None, json!({"trash": dst.display().to_string()}));
    db::audit(&c, "ceo", "project.delete", p);
    Ok(format!("project {p} deleted{}", if moved { format!(" — files in {}", dst.display()) } else { String::new() }))
}

/// One session for the CEO: metadata, readable transcript, handoff, brief.
pub fn session_view(c: &Connection, cfg: &Config, sid: &str) -> Result<Value, String> {
    let s = db::one_json(c, "SELECT * FROM sessions WHERE id=?", [sid]).map_err(|e| e.to_string())?.ok_or(format!("session {sid} not found"))?;
    let dir = std::path::PathBuf::from(s["dir"].as_str().unwrap_or("")).canonicalize().ok().filter(|d| d.starts_with(cfg.var().join("sessions").canonicalize().unwrap_or_default()));
    let read = |f: &str| dir.as_ref().and_then(|d| std::fs::read_to_string(d.join(f)).ok());
    // transcript.md (pi, since P5) · else rebuilt from a pi JSON log · else the plain log tail (script runtime)
    let transcript = read("transcript.md").or_else(|| {
        read("output.log").map(|t| {
            let pi: Vec<String> = t.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter_map(|v| crate::session::transcript_line(&v)).collect();
            if !pi.is_empty() { pi.join("\n\n") } else { t.lines().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n") }
        })
    });
    let h = crate::maintenance::handoff(c, cfg, sid).and_then(|j| serde_json::from_str::<Value>(&j).ok());
    Ok(json!({"session": s, "transcript": transcript.unwrap_or_else(|| "(transcript purged or not available)".into()), "handoff": h, "brief": read("BRIEF.md")}))
}

/// Hourly: drop raw logs (output.log, pi/) after keep_raw_days and whole session dirs after keep_dirs_days;
/// cap kernel-side logs (var/logs/*.log) at 5 MB.
pub fn purge(app: &App) -> String {
    let cfg = app.cfg();
    let ago_d = |d: u64| (chrono::Utc::now() - chrono::Duration::days(d as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let ended = |before: String| -> Vec<String> {
        let c = app.db.lock().unwrap();
        c.prepare("SELECT dir FROM sessions WHERE ended_at IS NOT NULL AND ended_at<=? AND dir IS NOT NULL").and_then(|mut s| Ok(s.query_map([before], |r| r.get(0))?.flatten().collect())).unwrap_or_default()
    };
    let base = cfg.var().join("sessions");
    let (mut raw, mut dirs) = (0, 0);
    for d in ended(ago_d(cfg.sessions.keep_raw_days)) {
        let d = std::path::PathBuf::from(d);
        if d.starts_with(&base) {
            raw += std::fs::remove_file(d.join("output.log")).is_ok() as u32;
            let _ = std::fs::remove_dir_all(d.join("pi"));
        }
    }
    for d in ended(ago_d(cfg.sessions.keep_dirs_days)) {
        let d = std::path::PathBuf::from(d);
        if d.starts_with(&base) && d.exists() {
            dirs += std::fs::remove_dir_all(&d).is_ok() as u32;
        }
    }
    if let Ok(rd) = std::fs::read_dir(cfg.var().join("logs")) {
        for e in rd.flatten() {
            if e.metadata().map(|m| m.len() > 5 << 20).unwrap_or(false) {
                if let Ok(t) = std::fs::read(e.path()) {
                    let _ = std::fs::write(e.path(), &t[t.len() - (1 << 20)..]);
                }
            }
        }
    }
    format!("purged {raw} raw logs, {dirs} session dirs")
}

/// Brief block for the CoS: portfolio, digests, pending decisions (all computed, no prose of ours).
pub fn portfolio_block(c: &Connection, cfg: &Config) -> String {
    morning_brief(c, cfg).splitn(2, '\n').nth(1).unwrap_or("").to_string()
}

/// Consumption by project × model (tokens, cost, compute time) and by day, plus caps: the board's resources panel.
fn usage(c: &Connection, cfg: &Config, days: i64) -> Value {
    let since = ago(24 * days);
    let tz = &cfg.server.timezone;
    let mut caps = serde_json::Map::new();
    let ids: Vec<String> = c.prepare("SELECT id FROM projects WHERE deleted_at IS NULL AND status!='archived'").and_then(|mut s| Ok(s.query_map([], |r| r.get(0))?.flatten().collect())).unwrap_or_default();
    for p in &ids {
        let pol = Policy::load(cfg, p);
        caps.insert(p.clone(), json!({"cap": pol.budget_usd_per_day, "today": db::spent_today(c, tz, Some(p)), "refused": db::budget_refused(c, tz, p), "routing": pol.routing, "urgent": pol.urgent}));
    }
    json!({
        "days": days, "total_cap": cfg.budget.usd_per_day_total, "today": db::spent_today(c, tz, None), "caps": caps, "peak_windows": cfg.peak_windows,
        "models": cfg.models.iter().map(|(k, m)| json!({"alias": k, "model": m.model, "resource": m.resource, "paid": m.paid(), "price_in": m.price_in, "price_cached": m.price_cached, "price_out": m.price_out, "base_url": m.base_url})).collect::<Vec<_>>(),
        "by_model": q(c, "SELECT l.project_id,l.model,COUNT(DISTINCT l.session_id)+SUM(l.sessions) sessions,SUM(l.calls) calls,SUM(l.tokens_in) tin,SUM(l.tokens_cached) tcached,SUM(l.tokens_out) tout,ROUND(SUM(l.cost_usd),4) usd FROM ledger_all l WHERE l.ts>=? GROUP BY 1,2 ORDER BY 1,2", [&since]),
        "compute": q(c, "SELECT project_id,model,ROUND(SUM((julianday(COALESCE(ended_at,strftime('%Y-%m-%dT%H:%M:%SZ','now')))-julianday(started_at))*24),2) hours FROM sessions WHERE started_at>=? AND model IS NOT NULL GROUP BY 1,2", [&since]),
        "by_day": q(c, "SELECT substr(ts,1,10) day,project_id,ROUND(SUM(cost_usd),4) usd,SUM(tokens_in+tokens_out) tokens FROM ledger_all WHERE ts>=? GROUP BY 1,2 ORDER BY 1", [&since]),
    })
}

/// Inference capacity as an OS view: servers (slots and context probed live), who holds each slot now, the queue with
/// the reason it waits, and how slot time was shared between agents over 24 h.
fn capacity(app: &App, c: &Connection, cfg: &Config) -> Value {
    let probed = app.probed.lock().unwrap().clone();
    let health = app.health.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.1)).collect::<std::collections::HashMap<_, _>>();
    let live: std::collections::HashMap<String, (u64, u32)> = app.live.lock().unwrap().iter().map(|(k, l)| (k.clone(), (l.last_ctx, l.closing))).collect();
    let running = q(c, "SELECT s.id,s.project_id,s.agent_id,s.role,s.model,s.started_at,s.max_ctx_seen,s.task_id,a.mode FROM sessions s LEFT JOIN agents a ON a.id=s.agent_id WHERE s.status='running' ORDER BY s.started_at", []);
    let since = ago(24);
    let mut servers = vec![];
    let mut seen_res = std::collections::HashSet::new();
    for (alias, m) in &cfg.models {
        let slots = cfg.resources.get(&m.resource).copied().unwrap_or(1);
        let sess: Vec<Value> = running
            .as_array()
            .map(|a| a.iter().filter(|r| cfg.models.get(r["model"].as_str().unwrap_or("")).map_or(false, |x| x.resource == m.resource) && r["model"] == json!(alias)).cloned().collect())
            .unwrap_or_default();
        let sess: Vec<Value> = sess
            .into_iter()
            .map(|mut r| {
                let (ctx, closing) = live.get(r["id"].as_str().unwrap_or("")).copied().unwrap_or((0, 0));
                r["ctx_now"] = json!(ctx.max(r["max_ctx_seen"].as_u64().unwrap_or(0)));
                r["ctx_limit"] = json!(m.limit());
                r["closing"] = json!(closing);
                r
            })
            .collect();
        let hours: f64 = c
            .query_row("SELECT COALESCE(SUM((julianday(COALESCE(ended_at,strftime('%Y-%m-%dT%H:%M:%SZ','now')))-julianday(MAX(started_at,?1)))*24),0) FROM sessions WHERE model=?2 AND started_at IS NOT NULL AND COALESCE(ended_at,'9')>=?1", params![since, alias], |r| r.get(0))
            .unwrap_or(0.0);
        let first_of_res = seen_res.insert(m.resource.clone());
        servers.push(json!({"alias": alias, "paid": m.paid(), "resource": m.resource, "group": m.group, "base_url": m.base_url,
            "healthy": health.get(alias).copied(), "loaded": probed.get(alias).map(|p| p.2.clone()), "probed": probed.contains_key(alias), "vision": m.vision,
            "slots": slots, "ctx": m.limit(), "sessions": sess, "slot_hours_24h": (hours * 100.0).round() / 100.0,
            "use_pct_24h": if m.paid() || !first_of_res { Value::Null } else { json!(((hours / (slots.max(1) as f64 * 24.0)) * 1000.0).round() / 10.0) }}));
    }
    // queue, in the order the scheduler will consider it, with the reason each session waits
    let mut queue: Vec<Value> = vec![];
    if let Some(a) = q(c, "SELECT s.id,s.project_id,s.agent_id,s.role,COALESCE(s.route,s.role) route,s.queued_at,COALESCE(s.priority_score,0) score,a.status agent_status,p.status project_status FROM sessions s JOIN agents a ON a.id=s.agent_id JOIN projects p ON p.id=s.project_id WHERE s.status='queued'", []).as_array() {
        let n_running = running.as_array().map_or(0, |a| a.len()) as u32;
        for r in a {
            let mut r = r.clone();
            let eff = crate::triggers::effective(r["score"].as_f64().unwrap_or(0.0), r["queued_at"].as_str().unwrap_or(""), cfg.sessions.starve_after_min);
            let pol = Policy::load(cfg, r["project_id"].as_str().unwrap_or(""));
            let route = cfg.expand_route(&pol.route(r["route"].as_str().unwrap_or("")));
            let desk: Vec<String> = if r["role"] == crate::cognitive::ROLE { pol.mcp.iter().filter(|n| cfg.mcp.get(*n).map_or(false, |m| m.exclusive)).cloned().collect() } else { vec![] };
            let busy = desk.iter().find(|n| running.as_array().map_or(false, |a| a.iter().any(|x| x["role"] == crate::cognitive::ROLE && Policy::load(cfg, x["project_id"].as_str().unwrap_or("")).mcp.contains(n))));
            let why = if let Some(n) = busy {
                format!("shared MCP server {n} in use by another session (exclusive)")
            } else if r["agent_status"] != "active" {
                format!("agent {}", r["agent_status"].as_str().unwrap_or("?"))
            } else if r["project_status"] != "active" {
                "project not active".into()
            } else if n_running >= cfg.sessions.max_parallel {
                format!("max_parallel {} reached", cfg.sessions.max_parallel)
            } else {
                let full: Vec<String> = route
                    .iter()
                    .filter_map(|al| cfg.models.get(al).map(|m| (al, m)))
                    .filter(|(_, m)| !m.paid() || pol.paid_ok())
                    .map(|(al, m)| {
                        let used = running.as_array().map_or(0, |a| a.iter().filter(|x| cfg.models.get(x["model"].as_str().unwrap_or("")).map_or(false, |y| y.resource == m.resource)).count());
                        format!("{al} {used}/{}", cfg.resources.get(&m.resource).copied().unwrap_or(1))
                    })
                    .collect();
                if full.is_empty() { "no allowed model on its route".into() } else { format!("slots: {}", full.join(", ")) }
            };
            r["effective"] = json!((eff * 10.0).round() / 10.0);
            r["route_models"] = json!(route);
            r["why"] = json!(why);
            queue.push(r);
        }
    }
    queue.sort_by(|a, b| b["effective"].as_f64().partial_cmp(&a["effective"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    let share = q(c, "SELECT agent_id,project_id,COUNT(*) sessions,SUM(status='ok') ok,ROUND(SUM((julianday(COALESCE(ended_at,strftime('%Y-%m-%dT%H:%M:%SZ','now')))-julianday(started_at))*24),2) slot_hours,ROUND(AVG(max_ctx_seen)) avg_ctx,MAX(max_ctx_seen) max_ctx,SUM(tokens_in) tin,ROUND(SUM(cost_usd),4) usd FROM sessions WHERE started_at>=? GROUP BY agent_id ORDER BY slot_hours DESC", [&since]);
    json!({"servers": servers, "queue": queue, "share_24h": share, "max_parallel": cfg.sessions.max_parallel,
        "running": running.as_array().map_or(0, |a| a.len()), "context": {"soft": cfg.context.soft_ratio, "hard": cfg.context.hard_ratio, "closing_calls": crate::gateway::CLOSING_CALLS}})
}

/// When the recommended option will be applied without an answer (policy decision_timeout_min; see triggers::timers).
fn auto_at(_c: &Connection, cfg: &Config, mut v: Value) -> Value {
    if let Some(a) = v.as_array_mut() {
        for d in a.iter_mut() {
            let pol = d["project_id"].as_str().map(|p| Policy::load(cfg, p)).unwrap_or_default();
            let ok = pol.decision_timeout_min > 0.0 && d["kind"] != "wui_deploy" && d["recommendation"].is_string();
            let at = d["asked_at"].as_str().filter(|_| ok).and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()).map(|t| {
                (t.with_timezone(&chrono::Utc) + chrono::Duration::seconds((pol.decision_timeout_min * 60.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            });
            d["auto_at"] = json!(at);
        }
    }
    v
}
