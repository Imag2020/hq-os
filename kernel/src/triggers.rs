//! Event bus → sessions (§10 triggers), kernel timers (schedules, acceptance, decision deadlines), task failure
//! transitions, milestones, stuck detection and pause rules (§8). Coded here, not configurable in v1.
use crate::app::App;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use crate::handoff;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Role agents `<project>.<role>` (created by `hq project new`); every other agent is an executor.
pub const ROLES: &[&str] = &["planner", "critic", "gardener", "synthesizer", "cos", "scholar"];
pub const ROLE_SQL: &str = "('planner','critic','gardener','synthesizer','cos','scholar')";
const PLANNER_EVENTS: &[&str] = &["milestone.changed", "ceo.directive", "project.stuck", "task.blocked", "task.stale", "job.failing", "ceo.answer"];

fn ts_ago(min: f64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds((min * 60.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn col<T: rusqlite::types::FromSql, P: rusqlite::Params>(c: &Connection, sql: &str, p: P) -> Vec<T> {
    c.prepare(sql).and_then(|mut st| Ok(st.query_map(p, |r| r.get(0))?.flatten().collect())).unwrap_or_default()
}

// ---------- priority (§10) ----------

/// Stored at enqueue: 100*priority + role_bonus + urgency (10*(task priority-3), 0 for role sessions) + urgent.
pub fn base_score(cfg: &Config, project: &str, role: &str, task_prio: i64) -> f64 {
    let pol = Policy::load(cfg, project);
    let bonus = match role {
        "critic" => 30.0,
        "planner" => 20.0,
        "lead" | "cos" => 40.0, // the CEO is waiting for the answer
        "thread" => 15.0,
        "synthesizer" => 10.0,
        "gardener" | "dream" => -50.0,
        "study" => -400.0,
        _ => 0.0,
    };
    100.0 * pol.priority as f64 + bonus + if task_prio > 0 { 10.0 * (task_prio - 3) as f64 } else { 0.0 } + if pol.urgent { 500.0 } else { 0.0 }
}

/// At pick time: + min(age_min, 240)/4; a session queued ≥ starve_after_min jumps the queue (no starvation).
pub fn effective(base: f64, queued_at: &str, starve_min: f64) -> f64 {
    let age = chrono::DateTime::parse_from_rfc3339(queued_at).map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_milliseconds() as f64 / 60000.0).unwrap_or(0.0).max(0.0);
    base + age.min(240.0) / 4.0 + if age >= starve_min { 10000.0 } else { 0.0 }
}

pub fn enqueue(c: &Connection, cfg: &Config, project: &str, agent: &str, role: &str, task: Option<i64>, trig: Option<i64>) -> String {
    let tp: i64 = task.and_then(|t| c.query_row("SELECT priority FROM tasks WHERE id=?", [t], |r| r.get(0)).ok()).unwrap_or(0);
    let sid = ulid::Ulid::new().to_string();
    let _ = c.execute(
        "INSERT INTO sessions(id,project_id,agent_id,role,task_id,status,trigger_event_id,priority_score,queued_at) VALUES(?,?,?,?,?,'queued',?,?,?)",
        params![sid, project, agent, role, task, trig, base_score(cfg, project, role, tp), now()],
    );
    sid
}

fn role_agent(c: &Connection, project: &str, role: &str) -> Option<String> {
    let id = format!("{project}.{role}");
    c.query_row("SELECT 1 FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.id=? AND a.status='active' AND p.status='active'", [&id], |_| Ok(())).ok().map(|_| id)
}

/// Coalescing: at most one queued session per (project, role[, task]).
pub fn enqueue_role(c: &Connection, cfg: &Config, project: &str, role: &str, task: Option<i64>, trig: Option<i64>) -> bool {
    let Some(agent) = role_agent(c, project, role) else { return false };
    let dup = c.query_row("SELECT 1 FROM sessions WHERE project_id=?1 AND role=?2 AND status='queued' AND (?3 IS NULL OR task_id=?3)", params![project, role, task], |_| Ok(())).is_ok();
    if !dup {
        enqueue(c, cfg, project, &agent, role, task, trig);
    }
    !dup
}

// ---------- tick ----------

pub fn tick(app: &Arc<App>) {
    let cfg = app.cfg();
    {
        let c = app.db.lock().unwrap();
        let t0 = Instant::now();
        events(&c, &cfg);
        scan(&c, &cfg);
        crate::cognitive::scan(app, &c, &cfg);
        timers(&c, &cfg);
        crate::threads::scan(&c, &cfg);
        crate::growth::scan(&c, &cfg);
        crate::maintenance::TICK_MAX_MS.fetch_max(t0.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    acceptance_due(app);
    jobs_due(app);
    crate::jobs::scan(app);
    watchdog(app);
}

fn events(c: &Connection, cfg: &Config) {
    let rows: Vec<(i64, String, Option<String>, String)> = c
        .prepare("SELECT id,type,project_id,COALESCE(payload,'') FROM events WHERE processed_at IS NULL ORDER BY id LIMIT 500")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.flatten().collect()))
        .unwrap_or_default();
    let Some(max) = rows.last().map(|r| r.0) else { return };
    for (id, typ, project, payload) in rows {
        let Some(p) = project else { continue };
        if PLANNER_EVENTS.contains(&typ.as_str()) || (typ == "timer.fired" && payload.contains("\"planner_daily\"")) {
            enqueue_role(c, cfg, &p, "planner", None, Some(id));
            // once a day the planner thinks with the `strategy` route (a stronger model), if the policy has one
            if typ == "timer.fired" && Policy::load(cfg, &p).routing.contains_key("strategy") {
                let _ = c.execute("UPDATE sessions SET route='strategy' WHERE project_id=? AND role='planner' AND status='queued'", [&p]);
            }
        }
        if typ == "timer.fired" && payload.contains("\"gardener_nightly\"") {
            enqueue_role(c, cfg, &p, "gardener", None, Some(id));
        }
    }
    let _ = c.execute("UPDATE events SET processed_at=? WHERE processed_at IS NULL AND id<=?", params![now(), max]);
}

/// State-driven triggers: ready task → executor; review → critic; idle agent → planner (cooldown; a session cut by a restart before it started does not count).
fn scan(c: &Connection, cfg: &Config) {
    let ready: Vec<(i64, String, String)> = c
        .prepare(
            "SELECT t.id,t.project_id,t.agent_id FROM tasks t JOIN agents a ON a.id=t.agent_id JOIN projects p ON p.id=t.project_id
             WHERE t.status='ready' AND a.status='active' AND a.mode='task' AND p.status='active'
               AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.agent_id=t.agent_id AND s.status IN('queued','running'))
             ORDER BY t.priority DESC, t.id",
        )
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    for (t, p, a) in ready {
        if seen.insert(a.clone()) {
            let sid = enqueue(c, cfg, &p, &a, "executor", Some(t), None);
            // escalation: a task that already failed or was blocked goes to the `unblock` route (paid models), if the policy has one
            let failed = c.query_row("SELECT attempts>0 OR EXISTS(SELECT 1 FROM events WHERE type='task.blocked' AND task_id=?1) FROM tasks WHERE id=?1", [t], |r| r.get::<_, bool>(0)).unwrap_or(false);
            if failed && Policy::load(cfg, &p).routing.contains_key("unblock") {
                let _ = c.execute("UPDATE sessions SET route='unblock' WHERE id=?", [&sid]);
            }
        }
    }
    let review: Vec<(i64, String, String)> = c
        .prepare("SELECT t.id,t.project_id,COALESCE(t.updated_at,'') FROM tasks t JOIN projects p ON p.id=t.project_id WHERE t.status='review' AND p.status='active'")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (t, p, since) in review {
        if role_agent(c, &p, "critic").is_none() {
            continue; // no critic: the CEO reviews (`hq task review`)
        }
        if c.query_row("SELECT 1 FROM sessions WHERE task_id=? AND role='critic' AND status IN('queued','running')", [t], |_| Ok(())).is_ok() {
            continue;
        }
        let n: i64 = c.query_row("SELECT COUNT(*) FROM sessions WHERE task_id=? AND role='critic' AND queued_at>=?", params![t, since], |r| r.get(0)).unwrap_or(0);
        if n >= cfg.sessions.critic_max_sessions {
            block_task(c, t, &format!("{n} critic sessions ended without a review"), 0, true);
        } else {
            enqueue_role(c, cfg, &p, "critic", Some(t), None);
            if n >= 1 && Policy::load(cfg, &p).routing.contains_key("unblock") {
                let _ = c.execute("UPDATE sessions SET route='unblock' WHERE task_id=? AND role='critic' AND status='queued' AND route IS NULL", [t]);
            }
        }
    }
    let idle: Vec<String> = col(
        c,
        &format!(
            "SELECT DISTINCT a.project_id FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.status='active' AND a.mode='task' AND p.status='active' AND a.name NOT IN {ROLE_SQL}
             AND (SELECT COUNT(*) FROM tasks t WHERE t.agent_id=a.id AND t.status='ready') < 2"
        ),
        [],
    );
    for p in idle {
        let recent = c
            .query_row("SELECT 1 FROM sessions WHERE project_id=? AND role='planner' AND (status IN('queued','running') OR (queued_at>? AND started_at IS NOT NULL))", params![p, ts_ago(cfg.sessions.planner_cooldown_min)], |_| Ok(()))
            .is_ok();
        if !recent {
            enqueue_role(c, cfg, &p, "planner", None, None);
        }
    }
}

/// `schedule:` entries of policy.yaml (local time, fired once a day, catch-up at start) + decision deadlines.
fn timers(c: &Connection, cfg: &Config) {
    let tz: chrono_tz::Tz = cfg.server.timezone.parse().unwrap_or(chrono_tz::Europe::Paris);
    let nowu = chrono::Utc::now();
    let today = nowu.with_timezone(&tz).date_naive();
    let projects: Vec<(String, String)> = c
        .prepare("SELECT id,created_at FROM projects WHERE status='active'")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (p, created) in projects {
        for (name, hhmm) in Policy::load(cfg, &p).schedule {
            let Ok(t) = chrono::NaiveTime::parse_from_str(hhmm.trim(), "%H:%M") else { continue };
            let Some(at) = today.and_time(t).and_local_timezone(tz).earliest() else { continue };
            let at = at.with_timezone(&chrono::Utc);
            if nowu < at {
                continue;
            }
            let at_s = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            if created > at_s {
                continue; // no catch-up for a project created after today's slot
            }
            let pat = format!("%\"name\":\"{name}\"%");
            if c.query_row("SELECT 1 FROM events WHERE type='timer.fired' AND project_id=? AND payload LIKE ? AND ts>=?", params![p, pat, at_s], |_| Ok(())).is_err() {
                db::event(c, "timer.fired", Some(&p), None, None, json!({"name": name}));
            }
        }
    }
    let due: Vec<(i64, String)> = c
        .prepare("SELECT id,default_option FROM decisions WHERE status='pending' AND default_option IS NOT NULL AND deadline<=?")
        .and_then(|mut st| Ok(st.query_map([now()], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (id, d) in due {
        if resolve(c, id, &d, "defaulted").is_ok() {
            reopen_defaulted(c, cfg, id);
        }
    }
    // arbitration timeout (policy decision_timeout_min, default 60): the recommended option is applied when the CEO
    // has not answered in time (CEO intent: agents never wait hours on a decision); never for WUI deploys
    let open: Vec<(i64, Option<String>, String, String, String)> = c
        .prepare("SELECT d.id,d.project_id,d.recommendation,d.options,COALESCE((SELECT MIN(ts) FROM events e WHERE e.type='human.needed' AND json_extract(e.payload,'$.decision')=d.id),'') FROM decisions d WHERE d.status='pending' AND d.recommendation IS NOT NULL AND d.kind!='wui_deploy'")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (id, project, reco, options, asked) in open {
        let pol = project.as_deref().map(|p| Policy::load(cfg, p)).unwrap_or_default();
        let opts: Vec<String> = serde_json::from_str(&options).unwrap_or_default();
        if pol.decision_timeout_min <= 0.0 || asked.is_empty() || !opts.iter().any(|o| o.eq_ignore_ascii_case(reco.trim())) {
            continue;
        }
        let due = chrono::DateTime::parse_from_rfc3339(&asked).map(|t| t.with_timezone(&chrono::Utc) + chrono::Duration::seconds((pol.decision_timeout_min * 60.0) as i64));
        if due.map_or(false, |d| d <= nowu) {
            if resolve(c, id, &reco, "defaulted").is_ok() {
                reopen_defaulted(c, cfg, id);
                db::event(c, "decision.auto", project.as_deref(), None, None, json!({"decision": id, "answer": reco, "after_min": pol.decision_timeout_min}));
            }
        }
    }
}

// ---------- tasks ----------

/// Failed attempt (handoff not done, review rejected): back to ready with attempts+1, or blocked at max_attempts.
pub fn task_failed(c: &Connection, t: i64, note: Option<&str>) -> &'static str {
    let Ok((attempts, max, project, agent)) = c.query_row("SELECT attempts,max_attempts,project_id,agent_id FROM tasks WHERE id=?", [t], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))) else {
        return "task.ready";
    };
    if let Some(n) = note {
        let _ = c.execute("UPDATE tasks SET review_note=? WHERE id=?", params![n, t]);
    }
    if attempts + 1 >= max {
        block_task(c, t, &format!("{} failed attempts (max_attempts {max})", attempts + 1), 1, true);
        "task.blocked"
    } else {
        let _ = c.execute("UPDATE tasks SET status='ready', attempts=attempts+1, updated_at=? WHERE id=?", params![now(), t]);
        db::event(c, "task.ready", Some(&project), agent.as_deref(), Some(t), json!({"retry": attempts + 1}));
        "task.ready"
    }
}

/// Blocked → task.blocked (planner notified); `ask` also opens a CEO decision retry|cancel|replan.
pub fn block_task(c: &Connection, t: i64, why: &str, inc: i64, ask: bool) {
    let Ok((project, agent, title)) = c.query_row("SELECT project_id,agent_id,title FROM tasks WHERE id=?", [t], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?))) else { return };
    let _ = c.execute("UPDATE tasks SET status='blocked', attempts=attempts+?, updated_at=? WHERE id=?", params![inc, now(), t]);
    db::event(c, "task.blocked", Some(&project), agent.as_deref(), Some(t), json!({"reason": why}));
    if ask {
        let q = json!({"question": format!("T{t} «{title}» is blocked: {why}. Retry (attempts reset), cancel, or let the planner re-plan?"),
                       "options": ["retry", "cancel", "replan"], "recommendation": "replan", "default": "replan", "deadline_h": 24});
        handoff::insert_ask(c, &project, "kernel", Some(t), &q, "question", Some(json!({"action": "task_blocked", "task": t})));
    }
}

// ---------- decisions ----------

/// `T<id>` written in a question (whole words), in order.
fn task_refs(text: &str) -> Vec<i64> {
    text.split(|ch: char| !ch.is_alphanumeric()).filter_map(|w| w.strip_prefix('T')?.parse().ok()).collect()
}

/// The chosen option keeps things as they are (or drops them): the kernel never reopens a task on it.
fn is_hold(answer: &str) -> bool {
    const HOLD: &[&str] = &["keep", "hold", "blocked", "wait", "cancel", "stop", "no", "not", "don", "dont", "never", "reject", "refuse", "deny", "drop", "abandon", "pause", "later", "postpone", "defer",
        "garder", "bloquer", "bloquée", "attendre", "annuler", "non", "pas", "refuser", "abandonner", "reporter", "plus"];
    answer.to_lowercase().split(|ch: char| !ch.is_alphanumeric()).any(|w| HOLD.contains(&w))
}

/// Blocked task a decision is about: the task of the asking session, else the first blocked `T<id>` of the question.
fn blocked_task_of(c: &Connection, project: &str, payload: &Value, question: &str) -> Option<i64> {
    payload["task"].as_i64().into_iter().chain(task_refs(question)).find(|t| c.query_row("SELECT 1 FROM tasks WHERE id=? AND project_id=? AND status='blocked'", params![t, project], |_| Ok(())).is_ok())
}

/// The CEO said go on an agent's question about a blocked task: ready again, with the answer in the task card
/// (the executor does not receive the planner's messages). Not left to the planner: a small model may forget it.
fn reopen_answered(c: &Connection, project: &str, t: i64, id: i64, question: &str, ans: &str) {
    reopen(c, project, t, id, &format!("CEO decision #{id} «{question}» → {ans}. Act on this answer now; it replaces older notes saying the task is blocked."), false);
}

/// Policy `auto_advance`: no CEO answer in time → the applied option (unless a hold) reopens the task too, ≤ 4 times per task per 24 h.
fn reopen_defaulted(c: &Connection, cfg: &Config, id: i64) {
    let Ok((Some(project), asked_by, question, ans, payload)) = c.query_row("SELECT project_id,COALESCE(asked_by,''),question,COALESCE(answer,''),COALESCE(payload,'') FROM decisions WHERE id=?", [id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))) else { return };
    let p: Value = serde_json::from_str(&payload).unwrap_or_default();
    if !Policy::load(cfg, &project).auto_advance || !asked_by.contains('.') || !p["action"].is_null() || is_hold(&ans) {
        return;
    }
    let Some(t) = blocked_task_of(c, &project, &p, &question) else { return };
    let n: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE type='task.ready' AND task_id=? AND ts>=? AND json_extract(payload,'$.auto')=1", params![t, ts_ago(24.0 * 60.0)], |r| r.get(0)).unwrap_or(0);
    if n < 4 {
        reopen(c, &project, t, id, &format!("Decision #{id} «{question}»: no CEO answer in time, option applied by default: {ans}. The CEO did not confirm any fact: check it first; if it does not hold, do every part that does not depend on it, then hand off."), true);
    }
}

fn reopen(c: &Connection, project: &str, t: i64, id: i64, text: &str, auto: bool) {
    let old: Option<String> = c.query_row("SELECT review_note FROM tasks WHERE id=?", [t], |r| r.get(0)).unwrap_or(None);
    let old = old.map(|o| format!(" | before: {}", o.chars().take(500).collect::<String>())).unwrap_or_default();
    let note = format!("{text}{old}");
    let _ = c.execute("UPDATE tasks SET status='ready', attempts=0, review_note=?, updated_at=? WHERE id=? AND status='blocked'", params![note, now(), t]);
    db::event(c, "task.ready", Some(project), None, Some(t), json!({"decision": id, "auto": auto}));
}

pub fn resolve(c: &Connection, id: i64, answer: &str, status: &str) -> Result<String, String> {
    let row: Option<(Option<String>, Option<String>, String, String, Option<String>, String)> = c
        .query_row("SELECT project_id,asked_by,question,options,payload,status FROM decisions WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .optional()
        .map_err(|e| e.to_string())?;
    let (project, asked_by, question, options, payload, st) = row.ok_or(format!("decision #{id} not found"))?;
    if st != "pending" {
        return Err(format!("decision #{id} is {st}"));
    }
    let opts: Vec<String> = serde_json::from_str(&options).unwrap_or_default();
    let ans = opts.iter().find(|o| o.eq_ignore_ascii_case(answer.trim())).cloned().ok_or(format!("option must be one of {opts:?}"))?;
    c.execute("UPDATE decisions SET status=?, answer=?, answered_at=? WHERE id=?", params![status, ans, now(), id]).map_err(|e| e.to_string())?;
    db::event(c, "ceo.answer", project.as_deref(), None, None, json!({"decision": id, "answer": ans, "status": status}));
    let p: Value = payload.and_then(|x| serde_json::from_str(&x).ok()).unwrap_or_default();
    match (p["action"].as_str(), ans.as_str(), p["task"].as_i64()) {
        (Some("task_blocked"), "retry", Some(t)) => {
            let _ = c.execute("UPDATE tasks SET status='ready', attempts=0, updated_at=? WHERE id=? AND status='blocked'", params![now(), t]);
            db::event(c, "task.ready", project.as_deref(), None, Some(t), json!({"decision": id}));
        }
        (Some("task_blocked"), "cancel", Some(t)) => {
            let _ = c.execute("UPDATE tasks SET status='cancelled', updated_at=? WHERE id=? AND status='blocked'", params![now(), t]);
        }
        (Some("agent_resume"), "resume", _) => {
            if let Some(a) = p["agent"].as_str() {
                if c.execute("UPDATE agents SET status='active', pause_reason=NULL, next_mode='continue', wake_at=NULL WHERE id=? AND status='paused'", [a]).unwrap_or(0) > 0 {
                    db::event(c, "agent.resumed", project.as_deref(), Some(a), None, json!({"by": "ceo", "decision": id}));
                }
            }
        }
        (Some("promote_global"), "accept", _) => {
            for k in p["ids"].as_array().map(|a| a.iter().filter_map(|x| x.as_i64()).collect::<Vec<_>>()).unwrap_or_default() {
                let _ = c.execute("UPDATE knowledge SET scope='global', updated_at=? WHERE id=? AND status IN('verified','promoted')", params![now(), k]);
            }
        }
        (Some("thread_apply"), "apply", _) => {
            if let Some(t) = p["thread"].as_i64() {
                crate::threads::apply(c, t);
            }
        }
        (Some("milestones_apply"), "apply", _) => {
            if let (Some(pr), Some(md), Some(path), Some(trash)) = (&project, p["text"].as_str(), p["path"].as_str(), p["trash"].as_str()) {
                if let Err(e) = apply_milestones(c, pr, std::path::Path::new(path), std::path::Path::new(trash), md) {
                    db::event(c, "milestones.rejected", Some(pr), None, None, json!({"decision": id, "error": e}));
                }
            }
        }
        (Some("guard_apply"), "apply", _) => {
            if let Err(e) = crate::guard::apply(c, &p) {
                db::event(c, "kernel.error", project.as_deref(), None, None, json!({"reason": format!("guard: decision #{id} not applied: {e:#}")}));
            }
        }
        (Some("wui_deploy"), "deploy", _) => {
            if let Some(sha) = p["sha"].as_str() {
                let _ = c.execute("INSERT INTO wui_releases(git_sha,status,ts,note) VALUES(?,'requested',?,?)", params![sha, now(), format!("decision #{id}")]);
            }
        }
        (Some("milestone_advance"), "advance", _) => {
            if let Some(pr) = &project {
                let active: Option<i64> = c.query_row("SELECT id FROM milestones WHERE project_id=? AND status='active'", [pr], |r| r.get(0)).ok();
                if active == p["milestone"].as_i64() {
                    advance(c, pr);
                }
            }
        }
        // explicit CEO answer (timeouts: reopen_defaulted, policy auto_advance), only a question asked by an agent
        (None, a, _) if status == "answered" && !is_hold(a) && asked_by.as_deref().map_or(false, |x| x.contains('.')) => {
            if let Some((pr, t)) = project.as_deref().and_then(|pr| Some((pr, blocked_task_of(c, pr, &p, &question)?))) {
                reopen_answered(c, pr, t, id, &question, a);
            }
        }
        _ => {}
    }
    if let (Some(pr), Some(a)) = (&project, asked_by.filter(|a| a.contains('.'))) {
        let _ = c.execute(
            "INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'kernel','kernel',?,?,'info',?)",
            params![now(), pr, a, format!("Decision #{id} «{question}» → {ans} ({status})")],
        );
    }
    Ok(format!("decision #{id} → {ans} ({status})"))
}

// ---------- milestones ----------

/// milestones.md (CEO) → table. Format: `## <title>` then `goal: ...` and `checks: id1, id2`.
pub fn sync_milestones(c: &Connection, cfg: &Config, project: &str) {
    let Ok(md) = std::fs::read_to_string(cfg.project_dir(project).join("milestones.md")) else { return };
    sync_milestones_md(c, project, &md);
}

pub fn parse_milestones(md: &str) -> Vec<(String, String, Vec<String>)> {
    let mut ms: Vec<(String, String, Vec<String>)> = vec![];
    for line in md.lines() {
        if let Some(t) = line.strip_prefix("## ") {
            ms.push((t.trim().into(), String::new(), vec![]));
        } else if let Some(m) = ms.last_mut() {
            let l = line.trim();
            let low = l.to_lowercase();
            if low.starts_with("goal:") {
                m.1 = l[5..].trim().into();
            } else if low.starts_with("checks:") {
                m.2 = l[7..].split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
            }
        }
    }
    ms
}

fn sync_milestones_md(c: &Connection, project: &str, md: &str) {
    let ms = parse_milestones(md);
    for (i, (title, goal, checks)) in ms.iter().enumerate() {
        let _ = c.execute(
            "INSERT INTO milestones(project_id,ord,title,goal,exit_checks,status) VALUES(?,?,?,?,?,'planned')
             ON CONFLICT(project_id,ord) DO UPDATE SET title=excluded.title, goal=excluded.goal, exit_checks=excluded.exit_checks",
            params![project, i as i64 + 1, title, goal, json!(checks).to_string()],
        );
    }
    let started: bool = c.query_row("SELECT 1 FROM milestones WHERE project_id=? AND status IN('active','done') LIMIT 1", [project], |_| Ok(())).is_ok();
    if !started {
        if let Ok(id) = c.query_row("SELECT id FROM milestones WHERE project_id=? AND status='planned' ORDER BY ord LIMIT 1", [project], |r| r.get::<_, i64>(0)) {
            activate(c, project, id);
        }
    }
}

/// A new milestones.md proposed by the planner/lead: the done milestones must stay first and unchanged
/// (history is not rewritten). Returns the list of errors (empty = valid).
pub fn check_milestones(c: &Connection, project: &str, md: &str) -> Vec<String> {
    let ms = parse_milestones(md);
    let mut e = vec![];
    if ms.is_empty() {
        e.push("milestones: at least one `## title` line".into());
    }
    if let Some((t, _, _)) = ms.iter().find(|(_, g, ch)| g.is_empty() || ch.is_empty()) {
        e.push(format!("milestone «{t}»: needs `goal:` and `checks:` (ids of acceptance checks)"));
    }
    let done: Vec<(i64, String)> = db::query_json(c, "SELECT ord,title FROM milestones WHERE project_id=? AND status='done' ORDER BY ord", [project])
        .unwrap_or_default().iter().map(|r| (r["ord"].as_i64().unwrap_or(0), r["title"].as_str().unwrap_or("").to_string())).collect();
    for (ord, t) in done {
        if ms.get(ord as usize - 1).map(|m| m.0.as_str()) != Some(t.as_str()) {
            e.push(format!("done milestone #{ord} «{t}» must stay at position {ord} with the same title"));
        }
    }
    e
}

/// Write a validated milestones.md (old one kept in var/trash/), sync, and activate the first planned
/// milestone after the last done one when none is active.
pub fn apply_milestones(c: &Connection, project: &str, path: &std::path::Path, trash: &std::path::Path, md: &str) -> Result<String, String> {
    let e = check_milestones(c, project, md);
    if !e.is_empty() {
        return Err(e.join("; "));
    }
    let _ = std::fs::create_dir_all(trash);
    let _ = std::fs::copy(path, trash.join(format!("milestones-{project}-{}.md", now().replace(':', ""))));
    std::fs::write(path, md).map_err(|e| e.to_string())?;
    if let Some(root) = path.ancestors().nth(3) {
        crate::guard::record(c, root, path);
    }
    sync_milestones_md(c, project, md);
    let n = parse_milestones(md).len() as i64;
    let _ = c.execute("DELETE FROM milestones WHERE project_id=? AND ord>? AND status='planned'", params![project, n]);
    let active: Option<String> = c.query_row("SELECT title FROM milestones WHERE project_id=? AND status='active'", [project], |r| r.get(0)).ok();
    let active = match active {
        Some(t) => t,
        None => match c.query_row("SELECT id,title FROM milestones WHERE project_id=? AND status='planned' AND ord>(SELECT COALESCE(MAX(ord),0) FROM milestones WHERE project_id=?1 AND status='done') ORDER BY ord LIMIT 1", [project], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
            Ok((id, t)) => {
                activate(c, project, id);
                t
            }
            Err(_) => "none".into(),
        },
    };
    db::event(c, "milestones.updated", Some(project), None, None, json!({"count": n, "active": active}));
    Ok(format!("milestones.md updated ({n} milestones); active: {active}"))
}

pub fn activate(c: &Connection, project: &str, id: i64) -> bool {
    if c.query_row("SELECT 1 FROM milestones WHERE id=? AND project_id=?", params![id, project], |_| Ok(())).is_err() {
        return false;
    }
    let _ = c.execute("UPDATE milestones SET status='planned' WHERE project_id=? AND status='active' AND id!=?", params![project, id]);
    let _ = c.execute("UPDATE milestones SET status='active', activated_at=? WHERE id=?", params![now(), id]);
    db::event(c, "milestone.changed", Some(project), None, None, json!({"active": id}));
    true
}

fn advance(c: &Connection, project: &str) {
    let Ok((cur, ord)) = c.query_row("SELECT id,ord FROM milestones WHERE project_id=? AND status='active'", [project], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))) else { return };
    let _ = c.execute("UPDATE milestones SET status='done', done_at=? WHERE id=?", params![now(), cur]);
    match c.query_row("SELECT id FROM milestones WHERE project_id=? AND status='planned' AND ord>? ORDER BY ord LIMIT 1", params![project, ord], |r| r.get::<_, i64>(0)) {
        Ok(next) => {
            activate(c, project, next);
        }
        Err(_) => {
            db::event(c, "milestone.changed", Some(project), None, None, json!({"done": cur, "active": null}));
        }
    }
}

/// All exit checks of the active milestone PASS → advance (auto_advance) or propose it to the CEO.
fn check_advance(c: &Connection, cfg: &Config, project: &str) {
    let Ok((mid, title, checks)) = c.query_row("SELECT id,title,exit_checks FROM milestones WHERE project_id=? AND status='active'", [project], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) else { return };
    let ids: Vec<String> = serde_json::from_str(&checks).unwrap_or_default();
    if ids.is_empty() || !ids.iter().all(|id| last_pass(c, project, id) == Some(true)) {
        return;
    }
    if Policy::load(cfg, project).auto_advance {
        return advance(c, project);
    }
    let payload = json!({"action": "milestone_advance", "milestone": mid});
    if c.query_row("SELECT 1 FROM decisions WHERE status='pending' AND payload=?", [payload.to_string()], |_| Ok(())).is_err() {
        let q = json!({"question": format!("Milestone «{title}»: all exit checks PASS. Advance to the next milestone?"), "options": ["advance", "hold"], "recommendation": "advance", "default": "hold", "deadline_h": 48});
        handoff::insert_ask(c, project, "kernel", None, &q, "proposal", Some(payload));
    }
}

// ---------- acceptance (kernel job, no LLM) ----------

static ACCEPT_RUNNING: AtomicBool = AtomicBool::new(false);

fn last_pass(c: &Connection, project: &str, check: &str) -> Option<bool> {
    c.query_row("SELECT passed FROM acceptance_runs WHERE project_id=? AND check_id=? ORDER BY id DESC LIMIT 1", params![project, check], |r| r.get::<_, i64>(0)).ok().map(|x| x == 1)
}

/// Executable checks in `projects/<p>/acceptance/` (*.sh, *.py or any executable file); id = file stem.
pub fn checks(cfg: &Config, project: &str) -> Vec<(String, PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(cfg.project_dir(project).join("acceptance"))
        .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.is_file() && !p.file_name().map_or(true, |n| { let n = n.to_string_lossy(); n.starts_with('.') || n.starts_with('_') || n.ends_with(".md") || n.ends_with(".txt") }))
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("sh" | "py")) || p.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false))
        .map(|p| (p.file_stem().unwrap_or_default().to_string_lossy().to_string(), p))
        .collect();
    v.sort();
    v
}

fn run_one(cfg: &Config, project: &str, id: &str, path: &PathBuf) -> (bool, String) {
    let mut cmd = match path.extension().and_then(|e| e.to_str()) {
        Some("py") => {
            let mut c = std::process::Command::new("python3");
            c.arg(path);
            c
        }
        Some("sh") => {
            let mut c = std::process::Command::new("bash");
            c.arg(path);
            c
        }
        _ => std::process::Command::new(path),
    };
    let log = cfg.var().join("acceptance").join(format!("{project}.{id}.log"));
    let (code, tail) = run_proc(cfg, project, &mut cmd, &log, cfg.sessions.acceptance_timeout_s);
    (code == Some(0), tail)
}

/// Run a command in projects/<p>/work with a clean env, log to `log`, kill the process group after `timeout_s`.
/// Returns the exit code (None: spawn failure or timeout) and the last 20 lines (≤ 2000 chars).
fn run_proc(cfg: &Config, project: &str, cmd: &mut std::process::Command, log: &std::path::Path, timeout_s: u64) -> (Option<i32>, String) {
    use std::os::unix::process::CommandExt;
    if let Some(d) = log.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let Ok(out) = std::fs::File::create(log) else { return (None, "cannot create log".into()) };
    let Ok(err) = out.try_clone() else { return (None, "cannot create log".into()) };
    let pd = cfg.project_dir(project);
    cmd.current_dir(pd.join("work")).env_clear().env("PATH", std::env::var("PATH").unwrap_or_default()).env("HOME", std::env::var("HOME").unwrap_or_default()).env("LANG", "C.UTF-8");
    cmd.env("HQ_PROJECT", project).env("HQ_PROJECT_DIR", &pd).stdin(std::process::Stdio::null()).stdout(out).stderr(err).process_group(0);
    let t0 = Instant::now();
    let code = match cmd.spawn() {
        Err(e) => {
            let _ = std::fs::write(log, format!("spawn failed: {e}"));
            None
        }
        Ok(mut ch) => loop {
            match ch.try_wait() {
                Ok(Some(st)) => break st.code(),
                Ok(None) if t0.elapsed() > Duration::from_secs(timeout_s) => {
                    unsafe { libc::killpg(ch.id() as i32, libc::SIGKILL) };
                    let _ = ch.wait();
                    let _ = std::fs::OpenOptions::new().append(true).open(log).map(|mut f| std::io::Write::write_all(&mut f, format!("\nKILLED: timeout {timeout_s}s\n").as_bytes()));
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => break None,
            }
        },
    };
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    let tail: String = tail.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
    (code, tail)
}

/// Run the checks (scripts run without the DB lock), record, emit acceptance.changed on flips, maybe advance.
pub fn run_acceptance(app: &App, project: &str, only: Option<&str>) -> Vec<(String, bool, String)> {
    let cfg = app.cfg();
    crate::guard::check(app, false); // an agent may have just edited the check it wants to pass
    sync_milestones(&app.db.lock().unwrap(), &cfg, project);
    let res: Vec<(String, bool, String)> = checks(&cfg, project)
        .into_iter()
        .filter(|(id, _)| only.map_or(true, |o| o == id))
        .map(|(id, p)| {
            let (ok, tail) = run_one(&cfg, project, &id, &p);
            (id, ok, tail)
        })
        .collect();
    let c = app.db.lock().unwrap();
    let passes = |c: &Connection| -> i64 {
        c.query_row("SELECT COUNT(*) FROM (SELECT MAX(id) m FROM acceptance_runs WHERE project_id=?1 GROUP BY check_id) x JOIN acceptance_runs a ON a.id=x.m WHERE a.passed=1", [project], |r| r.get(0)).unwrap_or(0)
    };
    let before = passes(&c);
    let mut flips = vec![];
    for (id, ok, tail) in &res {
        if last_pass(&c, project, id) != Some(*ok) {
            flips.push(json!({"check": id, "passed": ok}));
        }
        let _ = c.execute("INSERT INTO acceptance_runs(ts,project_id,check_id,passed,output_tail) VALUES(?,?,?,?,?)", params![now(), project, id, *ok as i64, tail]);
    }
    let after = passes(&c);
    if !flips.is_empty() {
        db::event(&c, "acceptance.changed", Some(project), None, None, json!({"passed": after, "improved": after > before, "checks": flips}));
    }
    check_advance(&c, &cfg, project);
    res
}

fn acceptance_due(app: &Arc<App>) {
    if ACCEPT_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let cfg = app.cfg();
    let due: Vec<String> = {
        let c = app.db.lock().unwrap();
        col(&c, "SELECT p.id FROM projects p WHERE p.status='active' AND COALESCE((SELECT MAX(ts) FROM acceptance_runs a WHERE a.project_id=p.id),'')<?", [ts_ago(cfg.sessions.acceptance_every_min)])
    };
    let due: Vec<String> = due.into_iter().filter(|p| !checks(&cfg, p).is_empty()).collect();
    if due.is_empty() {
        ACCEPT_RUNNING.store(false, Ordering::SeqCst);
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        for p in due {
            run_acceptance(&app, &p, None);
        }
        ACCEPT_RUNNING.store(false, Ordering::SeqCst);
        app.notify.notify_one();
    });
}

// ---------- after each session: progress, pause rules, project.stuck ----------

pub fn after_session(c: &Connection, cfg: &Config, sid: &str, project: &str, agent: &str, role: &str, h: &Value, committed: bool) {
    if role == crate::cognitive::ROLE {
        return crate::cognitive::after_core(c, cfg, sid, project, agent, h, committed);
    }
    if matches!(role, "study" | "dream") {
        let _ = c.execute("UPDATE sessions SET progress=1 WHERE id=?", [sid]);
        return; // not project work: no effect on progress, pauses or stuck detection
    }
    let progress = committed || h["state_updates"].as_object().map_or(false, |m| !m.is_empty()) || h["outcome"] == "done";
    let _ = c.execute("UPDATE sessions SET progress=? WHERE id=?", params![progress as i64, sid]);
    let pol = Policy::load(cfg, project);
    if role == "executor" {
        // the failure window restarts at each resume: sessions before it were already judged
        let n = pol.pause_after_failures.max(1) as usize;
        let last: Vec<(bool, bool)> = c
            .prepare("SELECT s.status,COALESCE(h.json,'{}'),COALESCE(s.progress,1) FROM sessions s LEFT JOIN handoffs h ON h.session_id=s.id WHERE s.agent_id=?1 AND s.role='executor' AND s.ended_at IS NOT NULL AND s.ended_at>=COALESCE((SELECT MAX(ts) FROM events WHERE agent_id=?1 AND type IN('agent.resumed','agent.auto_resumed')),'') ORDER BY s.ended_at DESC, s.id DESC LIMIT ?2")
            .and_then(|mut st| {
                Ok(st
                    .query_map(params![agent, n.max(3) as i64], |r| {
                        let (st, j, p): (String, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                        let o = serde_json::from_str::<Value>(&j).unwrap_or_default()["outcome"].as_str().unwrap_or("").to_string();
                        Ok((st != "ok" || o == "failed" || o == "interrupted", p == 0))
                    })?
                    .flatten()
                    .collect())
            })
            .unwrap_or_default();
        let reason = if last.len() >= n && last[..n].iter().all(|x| x.0) {
            Some(format!("{n} consecutive failed sessions"))
        } else if last.len() >= 3 && last[..3].iter().all(|x| x.1) {
            Some("3 sessions without any progress".to_string())
        } else {
            None
        };
        if let Some(r) = reason {
            if c.execute("UPDATE agents SET status='paused', pause_reason=? WHERE id=? AND status='active'", params![r, agent]).unwrap_or(0) > 0 {
                db::event(c, "agent.paused", Some(project), Some(agent), None, json!({"reason": r}));
            }
        }
    }
    // gardener: batches of 40 — items left → one more session (max 3 a day)
    if role == "gardener" && crate::knowledge::garden_inputs(c, project).1 > 0 {
        let today: i64 = c.query_row("SELECT COUNT(*) FROM sessions WHERE project_id=? AND role='gardener' AND queued_at>=?", params![project, db::day_start_utc(&cfg.server.timezone)], |r| r.get(0)).unwrap_or(0);
        if today < 3 {
            enqueue_role(c, cfg, project, "gardener", None, None);
        }
    }
    let marker: Option<String> = c
        .query_row("SELECT MAX(ts) FROM events WHERE project_id=? AND ((type='acceptance.changed' AND payload LIKE '%\"improved\":true%') OR type='project.stuck')", [project], |r| r.get(0))
        .unwrap_or(None);
    let n: i64 = c.query_row("SELECT COUNT(*) FROM sessions WHERE project_id=?1 AND ended_at IS NOT NULL AND role NOT IN('study','dream') AND (?2 IS NULL OR ended_at>?2)", params![project, marker], |r| r.get(0)).unwrap_or(0);
    if n >= pol.stuck_sessions as i64 {
        db::event(c, "project.stuck", Some(project), None, None, json!({"sessions_without_progress": n}));
    }
}

// ---------- deterministic jobs (no LLM) + watchdog / heartbeat ----------

static JOBS_RUNNING: AtomicBool = AtomicBool::new(false);
static WATCHDOG_LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Start of the current slot of a job (UTC): slots at `offset_min + k*every_min` minutes after midnight UTC.
pub fn job_slot(now: chrono::DateTime<chrono::Utc>, every_min: u64, offset_min: u64) -> chrono::DateTime<chrono::Utc> {
    let every = every_min.max(1) as i64;
    let day = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let m = (now - day).num_minutes() - offset_min as i64;
    let k = if m >= 0 { m / every } else { -1 };
    day + chrono::Duration::minutes(offset_min as i64 + k * every)
}

/// `jobs:` of policy.yaml, one run per slot, in a thread (never holds the DB lock while running).
/// Runs even when agents are paused, the budget is spent or the local LLM is down: that is the point.
fn jobs_due(app: &Arc<App>) {
    if JOBS_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let cfg = app.cfg();
    let nowu = chrono::Utc::now();
    let mut due: Vec<(String, String, crate::config::Job, String)> = vec![];
    {
        let c = app.db.lock().unwrap();
        for p in col::<String, _>(&c, "SELECT id FROM projects WHERE status='active'", []) {
            for (name, j) in Policy::load(&cfg, &p).jobs {
                if j.cmd.trim().is_empty() || j.every_min == 0 {
                    continue;
                }
                let slot = job_slot(nowu, j.every_min, j.offset_min).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                let pat = format!("%\"name\":\"{name}\"%");
                if c.query_row("SELECT 1 FROM events WHERE type='job.ran' AND project_id=? AND payload LIKE ? AND ts>=?", params![p, pat, slot], |_| Ok(())).is_err() {
                    due.push((p.clone(), name, j, slot));
                }
            }
        }
    }
    if due.is_empty() {
        JOBS_RUNNING.store(false, Ordering::SeqCst);
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        for (p, name, j, slot) in due {
            let cfg = app.cfg();
            let t0 = Instant::now();
            let log = cfg.var().join("logs/jobs").join(format!("{p}.{name}.log"));
            let mut cmd = std::process::Command::new("bash");
            cmd.arg("-c").arg(&j.cmd);
            let (code, tail) = run_proc(&cfg, &p, &mut cmd, &log, j.timeout_min.max(1) * 60);
            let ok = code == Some(0);
            let tail: String = tail.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
            let c = app.db.lock().unwrap();
            db::event(&c, "job.ran", Some(&p), None, None, json!({"name": name, "ok": ok, "code": code, "slot": slot, "secs": t0.elapsed().as_secs(), "tail": tail}));
            if !ok {
                // 3 failed runs in a row → job.failing (once per streak): visible in events, wakes nothing else
                let last: Vec<String> = col(&c, "SELECT payload FROM events WHERE type='job.ran' AND project_id=? AND payload LIKE ? ORDER BY id DESC LIMIT 3", params![p, format!("%\"name\":\"{name}\"%")]);
                let streak = last.len() == 3 && last.iter().all(|x| x.contains("\"ok\":false"));
                let since: Option<String> = c.query_row("SELECT MAX(ts) FROM events WHERE type='job.ran' AND project_id=? AND payload LIKE ? AND payload LIKE '%\"ok\":true%'", params![p, format!("%\"name\":\"{name}\"%")], |r| r.get(0)).unwrap_or(None);
                let already = c.query_row("SELECT 1 FROM events WHERE type='job.failing' AND project_id=? AND payload LIKE ? AND ts>=?", params![p, format!("%\"name\":\"{name}\"%"), since.unwrap_or_default()], |_| Ok(())).is_ok();
                if streak && !already {
                    db::event(&c, "job.failing", Some(&p), None, None, json!({"name": name, "log": log.display().to_string()}));
                }
            }
        }
        JOBS_RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Once a minute (30 ticks when ticks are faster, e.g. tests): heartbeat file, bounded auto-resume of auto-paused agents, stale ready tasks. Pure code, no LLM.
fn watchdog(app: &Arc<App>) {
    {
        let mut last = WATCHDOG_LAST.lock().unwrap();
        let every = Duration::from_millis((app.cfg().sessions.tick_ms * 30).min(60_000));
        if last.map_or(false, |t| t.elapsed() < every) {
            return;
        }
        *last = Some(Instant::now());
    }
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    // 1. bounded auto-resume (policy auto_resume_after_min > 0; only pauses made by the failure rules; ≤ 3 per 24 h)
    let paused: Vec<(String, String, String)> = c
        .prepare("SELECT a.id,a.project_id,COALESCE(a.pause_reason,'') FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.status='paused' AND p.status='active'")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (agent, p, why) in &paused {
        let pol = Policy::load(&cfg, p);
        if pol.auto_resume_after_min <= 0.0 || !(why.contains("consecutive failed sessions") || why.contains("without any progress")) {
            continue;
        }
        let ready: i64 = c.query_row("SELECT COUNT(*) FROM tasks WHERE agent_id=? AND status='ready'", [agent], |r| r.get(0)).unwrap_or(0);
        let since: Option<String> = c.query_row("SELECT MAX(ts) FROM events WHERE type='agent.paused' AND agent_id=?", [agent], |r| r.get(0)).unwrap_or(None);
        let n24: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE type='agent.auto_resumed' AND agent_id=? AND ts>=?", params![agent, ts_ago(24.0 * 60.0)], |r| r.get(0)).unwrap_or(0);
        if ready > 0 && n24 < 3 && since.map_or(true, |s| s.as_str() < ts_ago(pol.auto_resume_after_min).as_str()) {
            if c.execute("UPDATE agents SET status='active', pause_reason=NULL WHERE id=? AND status='paused'", [agent]).unwrap_or(0) > 0 {
                db::event(&c, "agent.auto_resumed", Some(p), Some(agent), None, json!({"after_pause": why, "ready_tasks": ready, "resumes_24h": n24 + 1}));
                db::audit(&c, "kernel", "agent.auto_resume", agent);
            }
        }
    }
    // 2. stale ready tasks: no session queued/running for stale_ready_min → task.stale (once per task state)
    let ready: Vec<(i64, String, Option<String>, String, String)> = c
        .prepare("SELECT t.id,t.project_id,t.agent_id,t.updated_at,COALESCE(a.status,'none') FROM tasks t JOIN projects p ON p.id=t.project_id LEFT JOIN agents a ON a.id=t.agent_id WHERE t.status='ready' AND p.status='active' AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.task_id=t.id AND s.status IN('queued','running'))")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (t, p, agent, upd, ast) in ready {
        let pol = Policy::load(&cfg, &p);
        if pol.stale_ready_min <= 0.0 || upd.as_str() >= ts_ago(pol.stale_ready_min).as_str() {
            continue;
        }
        if c.query_row("SELECT 1 FROM events WHERE type='task.stale' AND task_id=? AND ts>=?", params![t, upd], |_| Ok(())).is_err() {
            db::event(&c, "task.stale", Some(&p), agent.as_deref(), Some(t), json!({"ready_since": upd, "agent_status": ast}));
        }
    }
    // 3. blocked tasks nobody is asked about: the CEO gets a decision (at most one per task per 24 h; not after a CEO "keep blocked")
    let blocked: Vec<(i64, String, String)> = c
        .prepare("SELECT t.id,t.project_id,t.updated_at FROM tasks t JOIN projects p ON p.id=t.project_id WHERE t.status='blocked' AND p.status='active'")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (t, p, upd) in blocked {
        let pol = Policy::load(&cfg, &p);
        if pol.blocked_ask_min <= 0.0 || upd.as_str() >= ts_ago(pol.blocked_ask_min).as_str() || role_agent(&c, &p, "planner").is_none() {
            continue;
        }
        let about: Vec<(String, String, Option<String>, String)> = c
            .prepare("SELECT d.status,COALESCE(d.answer,''),d.answered_at,d.question||' '||COALESCE('T'||json_extract(d.payload,'$.task'),'') FROM decisions d WHERE d.project_id=? AND (d.status='pending' OR d.answered_at>=?) ORDER BY d.id")
            .and_then(|mut st| Ok(st.query_map(params![p, upd], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.flatten().collect()))
            .unwrap_or_default();
        let day = ts_ago(24.0 * 60.0);
        let about: Vec<_> = about.iter().filter(|d| task_refs(&d.3).contains(&t)).collect();
        // the last answer wins: an older "keep blocked" does not silence a task reopened since
        let covered = about.iter().any(|d| d.0 == "pending")
            || about.last().map_or(false, |(st, ans, at, _)| (st == "answered" && is_hold(ans)) || (ans == "replan" && at.as_deref().map_or(false, |x| x >= day.as_str())));
        if !covered {
            block_task(&c, t, &format!("blocked since {upd} with no pending decision"), 0, true);
        }
    }
    // 4. heartbeat: proof of life of the kernel loop, readable without the API
    let q = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    let llm: serde_json::Map<String, Value> = app.health.lock().unwrap().iter().map(|(k, (t, ok))| (k.clone(), json!({"ok": ok, "checked_s_ago": t.elapsed().as_secs()}))).collect();
    let jobs: Vec<Value> = c
        .prepare("SELECT e.project_id,e.ts,e.payload FROM events e WHERE e.type='job.ran' AND e.id IN (SELECT MAX(id) FROM events WHERE type='job.ran' GROUP BY project_id, json_extract(payload,'$.name'))")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?.flatten().collect::<Vec<_>>()))
        .unwrap_or_default()
        .into_iter()
        .map(|(p, ts, pl)| {
            let v: Value = serde_json::from_str(&pl).unwrap_or_default();
            json!({"project": p, "name": v["name"], "last_ts": ts, "ok": v["ok"]})
        })
        .collect();
    let tick_ms = crate::maintenance::TICK_MAX_MS.swap(0, Ordering::Relaxed);
    if tick_ms > crate::maintenance::SLOW_TICK_MS {
        crate::maintenance::SLOW_MINUTES.fetch_add(1, Ordering::Relaxed);
    }
    let hb = json!({
        "ts": now(), "pid": std::process::id(),
        "sessions_running": q("SELECT COUNT(*) FROM sessions WHERE status='running'"),
        "sessions_queued": q("SELECT COUNT(*) FROM sessions WHERE status='queued'"),
        "tasks_ready": q("SELECT COUNT(*) FROM tasks WHERE status='ready'"),
        "agents_paused": q("SELECT COUNT(*) FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.status='paused' AND p.status='active'"),
        "tasks_stale_24h": q(&format!("SELECT COUNT(*) FROM events WHERE type='task.stale' AND ts>='{}'", ts_ago(1440.0))),
        "llm": llm, "jobs": jobs, "db": crate::maintenance::sizes(&cfg), "tick_ms_max": tick_ms,
    });
    let path = cfg.var().join("heartbeat.json");
    let tmp = cfg.var().join("heartbeat.json.tmp");
    if std::fs::write(&tmp, serde_json::to_string_pretty(&hb).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
    // 5. systemd watchdog (WatchdogSec= in deploy/hqos.service): reached only if the loop turns and the DB lock is usable
    if let Ok(sock) = std::env::var("NOTIFY_SOCKET") {
        let _ = std::os::unix::net::UnixDatagram::unbound().and_then(|s| s.send_to(b"WATCHDOG=1", sock));
    }
}
