//! Real progress vs technical activity (C2, docs/COGNITIVE.md). Per-session facts recorded by the kernel (new proven
//! results, report-only commits, plan fingerprint, model actually loaded), stagnation signals computed from them
//! (never from the agent's self-assessment), the progress report of mission agents (`hq progress`, WUI tab) and the
//! comparison of models (`hq bench`). Business criteria stay in the projects (acceptance checks), not here.
use crate::config::{Config, Policy};
use crate::db;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

fn fnv(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn claims(v: &Value) -> Vec<String> {
    v["results"].as_array().map(|a| a.iter().filter_map(|r| r["claim"].as_str()).map(|s| s.trim().to_lowercase()).collect()).unwrap_or_default()
}

fn is_report(path: &str) -> bool {
    let p = path.to_lowercase();
    [".md", ".txt", ".rst", ".html", ".log"].iter().any(|e| p.ends_with(e)) || p.contains("report") || p.contains("notes")
}

/// Facts of an ended core session, stored on the session row. Returns the number of new proven results.
pub fn record_facts(c: &Connection, cfg: &Config, sid: &str, project: &str, agent: &str) -> i64 {
    let last: Option<String> = c.query_row("SELECT json FROM checkpoints WHERE agent_id=? AND session_id=? ORDER BY id DESC LIMIT 1", params![agent, sid], |r| r.get(0)).optional().ok().flatten();
    let before: Option<String> = c
        .query_row("SELECT json FROM checkpoints WHERE agent_id=?1 AND id<(SELECT COALESCE(MIN(id),1e18) FROM checkpoints WHERE agent_id=?1 AND session_id=?2) ORDER BY id DESC LIMIT 1", params![agent, sid], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    let parse = |j: &Option<String>| j.as_deref().and_then(|x| serde_json::from_str::<Value>(x).ok()).unwrap_or_default();
    let (now_v, old_v) = (parse(&last), parse(&before));
    let old = claims(&old_v);
    let new = if last.is_some() { claims(&now_v).into_iter().filter(|x| !old.contains(x)).count() as i64 } else { 0 };
    let sig = last.as_ref().map(|_| fnv(&format!("{}|{}", now_v["focus"].as_str().unwrap_or(""), now_v["plan"])));
    let files: Vec<String> = std::process::Command::new("git")
        .arg("-C")
        .arg(cfg.project_dir(project).join("work"))
        .args(["log", "--name-only", "--format=", "--fixed-strings", &format!("--grep=session {sid}")])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| !l.trim().is_empty()).map(|l| l.to_string()).collect())
        .unwrap_or_default();
    // hidden files (.gitignore, counters, tool state) are bookkeeping: neither work nor report
    let files: Vec<&String> = files.iter().filter(|f| !f.rsplit('/').next().unwrap_or("").starts_with('.')).collect();
    let report_only = !files.is_empty() && new == 0 && files.iter().all(|f| is_report(f));
    let _ = c.execute("UPDATE sessions SET results_new=?, report_only=?, plan_sig=? WHERE id=?", params![new, report_only as i64, sig, sid]);
    new
}

fn guidance(kind: &str) -> &'static str {
    match kind {
        "no_progress" => "no commit and no new result for several sessions",
        "plan_repeat" => "the same focus and plan session after session, without new results: the plan is not working — change approach or ask",
        "reports" => "sessions that only write reports/notes: reports are not progress — produce or measure something",
        "coordination" => "much messaging/delegation and no result: do the work yourself or wait for results",
        "experiment_repeat" => "the same job command rerun with identical output: rerunning will not change it — change the experiment",
        "no_results" => "no new proven result for a long time: re-read the mission and the success criteria; consider asking the CEO",
        _ => "",
    }
}

/// Stagnation signals of a mission agent, from the sessions since the last marker (stagnation or resume).
pub fn signals(c: &Connection, cfg: &Config, project: &str, agent: &str) -> Vec<(String, String)> {
    let pol = Policy::load(cfg, project);
    let n = pol.core.stagnation_sessions.max(2);
    let marker: String = c.query_row("SELECT COALESCE(MAX(ts),'') FROM events WHERE type IN('agent.stagnating','agent.resumed','agent.mode') AND agent_id=?", [agent], |r| r.get(0)).unwrap_or_default();
    let rows: Vec<(i64, Option<String>, i64, i64, String)> = c
        .prepare("SELECT COALESCE(progress,0),plan_sig,COALESCE(results_new,0),COALESCE(report_only,0),COALESCE(started_at,'') FROM sessions WHERE agent_id=? AND role='core' AND status='ok' AND ended_at>? ORDER BY ended_at DESC LIMIT ?")
        .and_then(|mut st| Ok(st.query_map(params![agent, marker, n], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.flatten().collect()))
        .unwrap_or_default();
    let mut out = vec![];
    if rows.len() as i64 >= n {
        let results: i64 = rows.iter().map(|r| r.2).sum();
        if rows.iter().all(|r| r.0 == 0) {
            out.push("no_progress".to_string());
        } else if results == 0 && rows.iter().all(|r| r.1.is_some() && r.1 == rows[0].1) {
            out.push("plan_repeat".to_string());
        } else if results == 0 && rows.iter().all(|r| r.3 == 1 || r.0 == 0) && rows.iter().any(|r| r.3 == 1) {
            out.push("reports".to_string());
        }
        let since = rows.last().map(|r| r.4.clone()).unwrap_or_default();
        let coord: i64 = c.query_row("SELECT COUNT(*) FROM messages WHERE from_id=? AND ts>=?", params![agent, since], |r| r.get(0)).unwrap_or(0)
            + c.query_row("SELECT COUNT(*) FROM events WHERE type='agent.spawned' AND payload LIKE ? AND ts>=?", params![format!("%\"parent\":\"{agent}\"%"), since], |r| r.get(0)).unwrap_or(0)
            + c.query_row("SELECT COUNT(*) FROM tasks WHERE created_by LIKE ? AND created_at>=?", params![format!("{agent}@%"), since], |r| r.get(0)).unwrap_or(0);
        if results == 0 && coord > 2 * n {
            out.push("coordination".to_string());
        }
    }
    let day = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let reruns: i64 = c
        .query_row("SELECT COALESCE(MAX(k),0) FROM (SELECT COUNT(*) k FROM jobs WHERE agent_id=? AND kind='job' AND status IN('done','failed') AND ended_at>=? AND ended_at>? GROUP BY cmd, status, COALESCE(tail,''))", params![agent, day, marker], |r| r.get(0))
        .unwrap_or(0);
    if reruns >= 3 {
        out.push("experiment_repeat".to_string());
    }
    let window = (chrono::Utc::now() - chrono::Duration::seconds((pol.core.no_results_hours * 3600.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let older: bool = c.query_row("SELECT MIN(started_at)<? FROM sessions WHERE agent_id=? AND role='core'", params![window, agent], |r| r.get::<_, Option<bool>>(0)).ok().flatten().unwrap_or(false);
    let (ok_n, res): (i64, i64) = c
        .query_row("SELECT COUNT(*),COALESCE(SUM(results_new),0) FROM sessions WHERE agent_id=? AND role='core' AND status='ok' AND ended_at>=? AND ended_at>?", params![agent, window, marker], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((0, 0));
    if older && ok_n >= n && res == 0 {
        out.push("no_results".to_string());
    }
    out.into_iter().map(|k| { let g = guidance(&k).to_string(); (k, g) }).collect()
}

/// Brief block: stagnation detected since the previous session started.
pub fn stagnation_block(c: &Connection, agent: &str, since: Option<&str>) -> Option<String> {
    let p: String = c.query_row("SELECT payload FROM events WHERE type='agent.stagnating' AND agent_id=? AND ts>=? ORDER BY id DESC LIMIT 1", params![agent, since.unwrap_or("")], |r| r.get(0)).optional().ok().flatten()?;
    let v: Value = serde_json::from_str(&p).unwrap_or_default();
    let lines: Vec<String> = v["signals"].as_array().map(|a| a.iter().map(|s| format!("- {}: {}", s["kind"].as_str().unwrap_or(""), s["why"].as_str().unwrap_or(""))).collect()).unwrap_or_default();
    Some(format!("The kernel measured that you are not progressing (facts, not opinions):\n{}\nThis session: change approach. Do not repeat what produced no result; if you are blocked, say so (outcome blocked, ask_ceo).", lines.join("\n")))
}

// ---------- report ----------

fn q1(c: &Connection, sql: &str, p: impl rusqlite::Params) -> i64 {
    c.query_row(sql, p, |r| r.get(0)).unwrap_or(0)
}

/// Progress of the mission agents of a project: results and criteria first, diagnostics last.
pub fn report(c: &Connection, cfg: &Config, project: &str) -> Value {
    let (mv, _) = crate::cognitive::mission(c, cfg, project);
    let mts: String = c.query_row("SELECT ts FROM missions WHERE project_id=? AND version=?", params![project, mv], |r| r.get(0)).unwrap_or_default();
    let day = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let week = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let ms: Option<(String, String, String)> = c.query_row("SELECT title,goal,exit_checks FROM milestones WHERE project_id=? AND status='active'", [project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().ok().flatten();
    let criteria: Vec<Value> = ms
        .as_ref()
        .map(|(_, _, ch)| {
            serde_json::from_str::<Vec<String>>(ch).unwrap_or_default().into_iter().map(|id| {
                let last: Option<(i64, String)> = c.query_row("SELECT passed,ts FROM acceptance_runs WHERE project_id=? AND check_id=? ORDER BY id DESC LIMIT 1", params![project, id], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten();
                json!({"check": id, "pass": last.as_ref().map(|l| l.0 == 1), "ts": last.map(|l| l.1)})
            }).collect()
        })
        .unwrap_or_default();
    let agents: Vec<(String, String, Option<String>, Option<String>, Option<String>, Option<String>)> = c
        .prepare("SELECT id,status,pause_reason,next_mode,wake_at,parent_id FROM agents WHERE project_id=? AND mode='mission' AND status!='stopped' ORDER BY parent_id IS NOT NULL, created_at")
        .and_then(|mut st| Ok(st.query_map([project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.flatten().collect()))
        .unwrap_or_default();
    let mut out = vec![];
    for (id, status, pr, nm, wake, parent) in agents {
        let ck = crate::cognitive::last_checkpoint(c, &id).map(|x| x.3).unwrap_or_default();
        let fails: Vec<Value> = db::query_json(c, "SELECT failure,COUNT(*) n FROM sessions WHERE agent_id=? AND role='core' AND failure IS NOT NULL AND ended_at>=? GROUP BY failure ORDER BY n DESC", params![id, day]).unwrap_or_default();
        let stag: Vec<Value> = db::query_json(c, "SELECT ts,json_extract(payload,'$.signals') signals FROM events WHERE type='agent.stagnating' AND agent_id=? AND ts>=? ORDER BY id DESC LIMIT 5", params![id, week]).unwrap_or_default();
        out.push(json!({
            "agent": id, "parent": parent, "status": status, "pause_reason": pr, "next": nm, "wake_at": wake,
            "focus": ck["focus"], "results": ck["results"], "active": ck["active"], "open": ck["open"], "plan": ck["plan"], "decisions": ck["decisions"],
            "results_new_24h": q1(c, "SELECT COALESCE(SUM(results_new),0) FROM sessions WHERE agent_id=? AND ended_at>=?", params![id, day]),
            "results_new_7d": q1(c, "SELECT COALESCE(SUM(results_new),0) FROM sessions WHERE agent_id=? AND ended_at>=?", params![id, week]),
            "jobs": db::query_json(c, "SELECT id,name,kind,status,started_at FROM jobs WHERE agent_id=? AND status='running'", [&id]).unwrap_or_default(),
            "human_desktop": c.query_row("SELECT e.ts,json_extract(e.payload,'$.reason') FROM events e JOIN sessions s ON s.id=json_extract(e.payload,'$.session') AND s.status='running' WHERE e.agent_id=? AND e.type IN('human.desktop','human.desktop.done') ORDER BY e.id DESC LIMIT 1", [&id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
                .ok().filter(|_| c.query_row("SELECT type FROM events WHERE agent_id=? AND type IN('human.desktop','human.desktop.done') ORDER BY id DESC LIMIT 1", [&id], |r| r.get::<_, String>(0)).map_or(false, |t| t == "human.desktop"))
                .map(|(ts, reason)| json!({"since": ts, "reason": reason, "url": Policy::load(cfg, project).mcp.iter().find_map(|n| cfg.mcp.get(n).and_then(|m| m.human_url.clone()))})),
            "consults_7d": db::query_json(c, "SELECT ts,json_extract(payload,'$.model') model,json_extract(payload,'$.question') question,json_extract(payload,'$.file') file,json_extract(payload,'$.cost') cost FROM events WHERE type='agent.consulted' AND agent_id=? AND ts>=? ORDER BY id DESC LIMIT 10", params![id, week]).unwrap_or_default(),
            "knowledge_7d": q1(c, "SELECT COUNT(*) FROM knowledge WHERE agent_id=? AND created_at>=?", params![id, week]),
            "health": {
                "failures_24h": fails,
                "nudges_24h": q1(c, "SELECT COUNT(*) FROM events WHERE type='session.nudged' AND agent_id=? AND ts>=?", params![id, day]),
                "last_ok": c.query_row("SELECT MAX(ended_at) FROM sessions WHERE agent_id=? AND role='core' AND status='ok'", [&id], |r| r.get::<_, Option<String>>(0)).ok().flatten(),
                "stagnation_7d": stag,
            },
            "diagnostic_24h": {
                "sessions": q1(c, "SELECT COUNT(*) FROM sessions WHERE agent_id=? AND queued_at>=?", params![id, day]),
                "tokens_in": q1(c, "SELECT COALESCE(SUM(tokens_in),0) FROM sessions WHERE agent_id=? AND queued_at>=?", params![id, day]),
                "cost_usd": c.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM sessions WHERE agent_id=? AND queued_at>=?", params![id, day], |r| r.get::<_, f64>(0)).unwrap_or(0.0),
            },
        }));
    }
    json!({
        "project": project, "mission_version": mv, "mission_since": mts,
        "milestone": ms.map(|m| json!({"title": m.0, "goal": m.1})), "criteria": criteria,
        "agents": out,
        "services": db::query_json(c, "SELECT id,name,agent_id,started_at,restarts FROM jobs WHERE project_id=? AND kind='service' AND status='running'", [project]).unwrap_or_default(),
        "human_needed": db::query_json(c, "SELECT id,question,deadline FROM decisions WHERE project_id=? AND status='pending' ORDER BY deadline", [project]).unwrap_or_default(),
        "standing_directives": db::query_json(c, "SELECT id,body FROM messages WHERE kind='directive' AND standing=1 AND revoked_at IS NULL AND to_project=? ORDER BY id", [project]).unwrap_or_default(),
    })
}

pub fn render(r: &Value) -> String {
    let mut s = format!("# {} — mission v{} (since {})\n", r["project"].as_str().unwrap_or(""), r["mission_version"], r["mission_since"].as_str().unwrap_or(""));
    if let Some(m) = r["milestone"].as_object() {
        s.push_str(&format!("Milestone: {} — {}\n", m["title"].as_str().unwrap_or(""), m["goal"].as_str().unwrap_or("")));
    }
    for c in r["criteria"].as_array().into_iter().flatten() {
        s.push_str(&format!("  [{}] {}\n", match c["pass"].as_bool() { Some(true) => "PASS", Some(false) => "FAIL", None => "never run" }, c["check"].as_str().unwrap_or("")));
    }
    for a in r["agents"].as_array().into_iter().flatten() {
        s.push_str(&format!("\n## {} [{}{}] next: {}\nFocus: {}\nNew proven results: {} (24 h), {} (7 d)\n", a["agent"].as_str().unwrap_or(""), a["status"].as_str().unwrap_or(""), a["pause_reason"].as_str().map(|x| format!(": {x}")).unwrap_or_default(), a["next"].as_str().unwrap_or("-"), a["focus"].as_str().unwrap_or("-"), a["results_new_24h"], a["results_new_7d"]));
        for x in a["results"].as_array().into_iter().flatten() {
            s.push_str(&format!("  ✓ {} — {}\n", x["claim"].as_str().unwrap_or(""), x["evidence"].as_str().unwrap_or("")));
        }
        for x in a["open"].as_array().into_iter().flatten() {
            s.push_str(&format!("  ? {}\n", x.as_str().unwrap_or("")));
        }
        for j in a["jobs"].as_array().into_iter().flatten() {
            s.push_str(&format!("  ⚙ J{} {} [{}]\n", j["id"], j["name"].as_str().unwrap_or(""), j["kind"].as_str().unwrap_or("")));
        }
        let h = &a["health"];
        s.push_str(&format!("Health: failures 24 h {}, nudges {}, last ok {}, stagnation 7 d: {}\n", h["failures_24h"], h["nudges_24h"], h["last_ok"].as_str().unwrap_or("never"), h["stagnation_7d"].as_array().map_or(0, |x| x.len())));
        let d = &a["diagnostic_24h"];
        s.push_str(&format!("Diagnostic 24 h (not progress): {} sessions, {} tokens in, ${:.2}\n", d["sessions"], d["tokens_in"], d["cost_usd"].as_f64().unwrap_or(0.0)));
    }
    if let Some(h) = r["human_needed"].as_array().filter(|a| !a.is_empty()) {
        s.push_str(&format!("\nNeeds you: {} decision(s): {}\n", h.len(), h.iter().map(|d| format!("#{}", d["id"])).collect::<Vec<_>>().join(" ")));
    }
    s
}

// ---------- model comparison ----------

/// Per model actually loaded (and role family): outcomes of sessions over `days`. Measures local-model autonomy.
pub fn bench(c: &Connection, days: i64) -> Value {
    let since = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let rows = db::query_json(
        c,
        "SELECT COALESCE(s.model_name, s.model, '?') model, CASE WHEN s.role='core' THEN 'mission' ELSE 'task' END family,
                COUNT(*) sessions, SUM(s.status='ok') ok, SUM(COALESCE(s.progress,0)) progress, COALESCE(SUM(s.results_new),0) results,
                SUM(s.failure='context') f_context, SUM(s.failure='no_handoff') f_no_handoff, SUM(s.failure='time') f_time,
                SUM(s.failure IN('harness','model','restart')) f_infra, SUM(s.failure IS NOT NULL) failures,
                CAST(AVG(s.max_ctx_seen) AS INTEGER) avg_ctx, CAST(AVG((julianday(s.ended_at)-julianday(s.started_at))*1440) AS INTEGER) avg_min,
                (SELECT COUNT(*) FROM events e WHERE e.type='session.nudged' AND e.ts>=?1 AND json_extract(e.payload,'$.session') IN (SELECT id FROM sessions x WHERE COALESCE(x.model_name,x.model,'?')=COALESCE(s.model_name,s.model,'?'))) nudges
         FROM sessions s WHERE s.started_at>=?1 AND s.ended_at IS NOT NULL AND s.role IN('core','executor') GROUP BY 1,2 ORDER BY 3 DESC",
        [since],
    )
    .unwrap_or_default();
    json!({"days": days, "rows": rows})
}

pub fn render_bench(b: &Value) -> String {
    let mut s = format!("Model autonomy, last {} days (core = mission agents, executor = task agents)\n{:<44} {:<8} {:>5} {:>5} {:>8} {:>7} {:>5} {:>7} {:>5} {:>6} {:>6} {:>6}\n", b["days"], "model", "family", "sess", "ok%", "progress", "results", "ctx✗", "nohand✗", "time✗", "infra✗", "nudges", "avgmin");
    for r in b["rows"].as_array().into_iter().flatten() {
        let n = r["sessions"].as_i64().unwrap_or(0).max(1);
        s.push_str(&format!(
            "{:<44} {:<8} {:>5} {:>4}% {:>7}% {:>7} {:>5} {:>7} {:>5} {:>6} {:>6} {:>6}\n",
            r["model"].as_str().unwrap_or("?").chars().take(44).collect::<String>(), r["family"].as_str().unwrap_or(""), n,
            r["ok"].as_i64().unwrap_or(0) * 100 / n, r["progress"].as_i64().unwrap_or(0) * 100 / n, r["results"],
            r["f_context"], r["f_no_handoff"], r["f_time"], r["f_infra"], r["nudges"], r["avg_min"]
        ));
    }
    s
}

pub fn stamp_model(c: &Connection, sid: &str, name: &str) {
    let _ = c.execute("UPDATE sessions SET model_name=? WHERE id=?", params![name, sid]);
}
