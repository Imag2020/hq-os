//! Cognitive Core (docs/COGNITIVE.md): persistent mission agents (`agents.mode='mission'`, session role `core`).
//! The kernel keeps the intention (mission versions, standing directives), the cognitive state (checkpoints),
//! schedules sessions from the agent's own request (continue | wait | done) and recovers from failures by cause.
//! Cognition (what to do next) stays with the agent.
use crate::app::{est_tokens, App};
use crate::compiler::{self, Block, SessInfo};
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub const ROLE: &str = "core";
/// Events that wake a waiting agent and appear in its "new since" block.
const NEWS_EVENTS: &str = "('job.done','mission.changed','acceptance.changed','job.failing','ceo.answer','agent.resumed','milestone.changed','budget.exceeded','agent.stagnating')";

fn ts_in(min: f64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds((min * 60.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn is_mission(c: &Connection, agent: &str) -> bool {
    c.query_row("SELECT 1 FROM agents WHERE id=? AND mode='mission'", [agent], |_| Ok(())).is_ok()
}

// ---------- A. intention: mission versions ----------

/// Current mission (= charter.md, CEO-owned) and its version; a changed charter is recorded as a new version
/// and emits `mission.changed` (wakes the agents, steered into running sessions by `scan`).
pub fn mission(c: &Connection, cfg: &Config, project: &str) -> (i64, String) {
    let text = std::fs::read_to_string(cfg.project_dir(project).join("charter.md")).unwrap_or_default();
    let last: Option<(i64, String)> = c.query_row("SELECT version,text FROM missions WHERE project_id=? ORDER BY version DESC LIMIT 1", [project], |r| Ok((r.get(0)?, r.get(1)?))).optional().ok().flatten();
    match last {
        Some((v, t)) if t == text => (v, text),
        last => {
            let v = last.as_ref().map_or(1, |l| l.0 + 1);
            let _ = c.execute("INSERT INTO missions(project_id,version,text,ts) VALUES(?,?,?,?)", params![project, v, text, now()]);
            if v > 1 {
                db::event(c, "mission.changed", Some(project), None, None, json!({"version": v}));
            }
            (v, text)
        }
    }
}

// ---------- B. cognitive state: checkpoints ----------

const CK_FIELDS: &[&str] = &["focus", "plan", "active", "results", "decisions", "open", "notes"];

pub fn checkpoint_template() -> Value {
    json!({
        "focus": "≤ 300 chars: the sub-goal you are working on now",
        "plan": ["next concrete steps (≤ 8)"],
        "active": ["work in progress: files, background processes, experiments, with paths (≤ 8)"],
        "results": [{"claim": "what is now true", "evidence": "file path or command that proves it"}],
        "decisions": ["decision — why (≤ 10)"],
        "open": ["open problems, hypotheses, questions (≤ 8)"],
        "notes": "≤ 1500 chars, anything else the next session needs"
    })
}

fn str_list(v: &Value, k: &str, max_items: usize, max_len: usize, e: &mut Vec<String>) {
    match &v[k] {
        Value::Null => {}
        Value::Array(a) => {
            if a.len() > max_items {
                e.push(format!("{k}: max {max_items} items (got {}) — merge or drop the stale ones", a.len()));
            }
            for (i, x) in a.iter().enumerate() {
                match x.as_str() {
                    Some(s) if !s.trim().is_empty() && s.chars().count() <= max_len => {}
                    Some(_) => e.push(format!("{k}[{i}]: non-empty, ≤ {max_len} chars")),
                    None => e.push(format!("{k}[{i}]: must be a string")),
                }
            }
        }
        _ => e.push(format!("{k}: must be an array of strings")),
    }
}

/// Cut a string to `max` chars (… marks the cut).
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

/// Repair what a small model typically gets wrong in a checkpoint (too long, too many items, unknown fields,
/// results without evidence) instead of rejecting it: a rejection at the end of a full context is a lost session.
/// Returns what was changed. Claims without evidence are dropped, never kept (prove, don't claim).
pub fn repair_checkpoint(v: &mut Value, max_tokens: u64) -> Vec<String> {
    let mut n = vec![];
    let Some(o) = v.as_object_mut() else { return n };
    o.retain(|k, _| {
        let keep = CK_FIELDS.contains(&k.as_str());
        if !keep {
            n.push(format!("unknown field {k} dropped"));
        }
        keep
    });
    if let Some(Value::String(f)) = o.get_mut("focus") {
        if f.chars().count() > 300 {
            *f = clip(f, 300);
            n.push("focus cut to 300 chars".into());
        }
    }
    o.entry("plan").or_insert(json!([]));
    for (k, mi, ml) in [("plan", 8, 300), ("active", 8, 300), ("decisions", 10, 300), ("open", 8, 300)] {
        if let Some(Value::Array(a)) = o.get_mut(k) {
            let before = a.len();
            a.retain(|x| x.as_str().map_or(false, |s| !s.trim().is_empty()));
            a.truncate(mi);
            let mut cut = 0;
            for x in a.iter_mut() {
                let s = x.as_str().unwrap_or("");
                if s.chars().count() > ml {
                    *x = json!(clip(s, ml));
                    cut += 1;
                }
            }
            if a.len() < before || cut > 0 {
                n.push(format!("{k}: {} item(s) dropped, {cut} cut to {ml} chars", before - a.len()));
            }
        }
    }
    if let Some(Value::Array(a)) = o.get_mut("results") {
        let before = a.len();
        let ok = |r: &Value, k: &str| r[k].as_str().map_or(false, |s| !s.trim().is_empty());
        a.retain(|r| ok(r, "claim") && ok(r, "evidence") && !r["evidence"].as_str().unwrap_or("").contains("file path or command"));
        if a.len() < before {
            n.push(format!("results: {} without evidence dropped", before - a.len()));
        }
        a.truncate(10);
        for r in a.iter_mut() {
            let (cl, ev) = (clip(r["claim"].as_str().unwrap_or(""), 300), clip(r["evidence"].as_str().unwrap_or(""), 300));
            *r = json!({"claim": cl, "evidence": ev});
        }
    }
    if let Some(Value::String(t)) = o.get_mut("notes") {
        if t.chars().count() > 1500 {
            *t = clip(t, 1500);
            n.push("notes cut to 1500 chars".into());
        }
    }
    // still too large: shorten the notes, then the oldest decisions
    while est_tokens(&v.to_string()) > max_tokens {
        let o = v.as_object_mut().unwrap();
        if let Some(Value::String(t)) = o.get_mut("notes").filter(|t| t.as_str().map_or(false, |t| t.chars().count() > 40)) {
            *t = clip(t, t.chars().count() / 2);
            n.push("notes shortened (size)".into());
        } else if let Some(Value::Array(a)) = o.get_mut("decisions").filter(|a| a.as_array().map_or(false, |a| !a.is_empty())) {
            a.remove(0);
            n.push("oldest decision dropped (size)".into());
        } else {
            break;
        }
    }
    n.dedup();
    n
}

/// Bounded schema: the continuation is read at every session, it must not grow (invariant 8).
pub fn validate_checkpoint(v: &Value, max_tokens: u64) -> Result<Value, Vec<String>> {
    let Some(o) = v.as_object() else { return Err(vec!["checkpoint must be a JSON object".into()]) };
    let mut e = vec![];
    for k in o.keys() {
        if !CK_FIELDS.contains(&k.as_str()) {
            e.push(format!("checkpoint: unknown field '{k}' (allowed: {})", CK_FIELDS.join(", ")));
        }
    }
    match v["focus"].as_str() {
        Some(f) if f.contains("≤ 300 chars") => e.push("focus still contains the template text".into()),
        Some(f) if !f.trim().is_empty() && f.chars().count() <= 300 => {}
        _ => e.push("focus: required string, ≤ 300 chars".into()),
    }
    if !v["plan"].is_array() {
        e.push("plan: required array of strings (may be empty when the mission is done)".into());
    }
    str_list(v, "plan", 8, 300, &mut e);
    str_list(v, "active", 8, 300, &mut e);
    str_list(v, "decisions", 10, 300, &mut e);
    str_list(v, "open", 8, 300, &mut e);
    match &v["results"] {
        Value::Null => {}
        Value::Array(a) => {
            if a.len() > 10 {
                e.push(format!("results: max 10 (got {}) — keep the most important, older ones belong in `hq kb add`", a.len()));
            }
            for (i, r) in a.iter().enumerate() {
                let ok = |k: &str| r[k].as_str().map_or(false, |s| !s.trim().is_empty() && s.chars().count() <= 300);
                if !ok("claim") || !ok("evidence") || r["evidence"].as_str().map_or(false, |s| s.contains("file path or command")) {
                    e.push(format!("results[{i}]: {{\"claim\": ≤300 chars, \"evidence\": path or command ≤300 chars}} — no result without evidence"));
                }
            }
        }
        _ => e.push("results: must be an array".into()),
    }
    if v["notes"].as_str().map_or(!v["notes"].is_null(), |n| n.chars().count() > 1500) {
        e.push("notes: string ≤ 1500 chars".into());
    }
    let t = est_tokens(&v.to_string());
    if t > max_tokens {
        e.push(format!("checkpoint too large: {t} tokens > {max_tokens} — shorten"));
    }
    if e.is_empty() { Ok(v.clone()) } else { Err(e) }
}

pub fn checkpoint_max_tokens(cfg: &Config) -> u64 {
    (cfg.context.handoff_max_tokens * 2).max(1500)
}

pub fn save_checkpoint(c: &Connection, agent: &str, sid: Option<&str>, v: &Value, fin: bool) -> i64 {
    let t = v.to_string();
    let _ = c.execute("INSERT INTO checkpoints(agent_id,session_id,ts,json,tokens,final) VALUES(?,?,?,?,?,?)", params![agent, sid, now(), t, est_tokens(&t) as i64, fin as i64]);
    c.last_insert_rowid()
}

/// (id, ts, session, json) of the latest checkpoint of an agent.
pub fn last_checkpoint(c: &Connection, agent: &str) -> Option<(i64, String, Option<String>, Value)> {
    c.query_row("SELECT id,ts,session_id,json FROM checkpoints WHERE agent_id=? ORDER BY id DESC LIMIT 1", [agent], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default()))
    })
    .optional()
    .ok()
    .flatten()
}

pub fn render_checkpoint(v: &Value) -> String {
    let mut out = format!("Focus: {}\n", v["focus"].as_str().unwrap_or("-"));
    let list = |out: &mut String, k: &str, title: &str| {
        if let Some(a) = v[k].as_array().filter(|a| !a.is_empty()) {
            out.push_str(&format!("{title}:\n"));
            for x in a {
                out.push_str(&format!("- {}\n", x.as_str().unwrap_or("")));
            }
        }
    };
    list(&mut out, "plan", "Plan (next steps)");
    list(&mut out, "active", "Active work");
    if let Some(a) = v["results"].as_array().filter(|a| !a.is_empty()) {
        out.push_str("Results (with evidence):\n");
        for r in a {
            out.push_str(&format!("- {} — evidence: {}\n", r["claim"].as_str().unwrap_or(""), r["evidence"].as_str().unwrap_or("")));
        }
    }
    list(&mut out, "decisions", "Decisions");
    list(&mut out, "open", "Open problems");
    if let Some(n) = v["notes"].as_str().filter(|n| !n.trim().is_empty()) {
        out.push_str(&format!("Notes: {n}\n"));
    }
    out
}

/// A session made observable progress if a checkpoint saved during it adds or changes results.
fn results_changed(c: &Connection, agent: &str, sid: &str) -> bool {
    let cur: Option<String> = c.query_row("SELECT json FROM checkpoints WHERE agent_id=? AND session_id=? ORDER BY id DESC LIMIT 1", params![agent, sid], |r| r.get(0)).optional().ok().flatten();
    let Some(cur) = cur else { return false };
    let before: Option<String> = c.query_row("SELECT json FROM checkpoints WHERE agent_id=? AND (session_id IS NULL OR session_id!=?) AND id<(SELECT MIN(id) FROM checkpoints WHERE agent_id=?1 AND session_id=?2) ORDER BY id DESC LIMIT 1", params![agent, sid], |r| r.get(0)).optional().ok().flatten();
    let res = |j: &str| serde_json::from_str::<Value>(j).unwrap_or_default()["results"].clone();
    before.map_or(!res(&cur).as_array().map_or(true, |a| a.is_empty()), |b| res(&b) != res(&cur))
}

// ---------- failures: classification and recovery ----------

/// Failure class of an ended session (None = success). Deterministic, from the exit reason and session events.
pub fn classify(c: &Connection, sid: &str, status: &str, why: &str) -> Option<&'static str> {
    if status == "ok" {
        return None;
    }
    let ev = |t: &str| c.query_row("SELECT 1 FROM events WHERE type=? AND payload LIKE ?", params![t, format!("%\"session\":\"{sid}\"%")], |_| Ok(())).is_ok();
    Some(if why.starts_with("context_hard_limit") {
        "context"
    } else if why.starts_with("time budget") {
        "time"
    } else if why.starts_with("inactivity") {
        "inactivity"
    } else if why.starts_with("handoff loop") {
        "handoff"
    } else if why == "kernel restart" {
        "restart"
    } else if why.contains("by ceo") || why.contains("project deleted") || why.contains("killed by") {
        "human"
    } else if ev("budget.exceeded") {
        "budget"
    } else if ev("llm.unavailable") {
        "model"
    } else if why.starts_with("exited without accepted handoff") {
        "no_handoff"
    } else {
        "harness"
    })
}

/// The agent did not close its session (context, time, no or bad handoff) but the kernel recovered its state
/// (rescue.rs): the cause is kept (guidance, smaller brief) but it does not count toward backoff and pause.
/// Crashes, model and budget failures count even when the state was recovered.
pub fn recovered(class: &str, why: &str) -> bool {
    why.contains("— salvaged") && matches!(class, "no_handoff" | "context" | "time" | "inactivity" | "handoff")
}

/// Consecutive failed core sessions (most recent first) since the last successful one or the last resume.
pub fn failures(c: &Connection, agent: &str) -> Vec<(String, String, String)> {
    let rows: Vec<(String, Option<String>, String)> = c
        .prepare("SELECT id,failure,COALESCE(exit_reason,'') FROM sessions WHERE agent_id=?1 AND role='core' AND ended_at IS NOT NULL AND ended_at>=COALESCE((SELECT MAX(ts) FROM events WHERE agent_id=?1 AND type IN('agent.resumed','agent.auto_resumed')),'') ORDER BY ended_at DESC, id DESC LIMIT 20")
        .and_then(|mut st| Ok(st.query_map([agent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    rows.into_iter().map_while(|(id, f, why)| f.map(|f| (id, f, why))).collect()
}

fn guidance(class: &str) -> &'static str {
    match class {
        "context" => "It ran out of context. This brief is smaller. Work in small steps, never print large files or outputs (use head, tail, grep, wc), checkpoint after each step.",
        "time" => "It hit the time budget. Checkpoint after each step and hand off before the budget (see header).",
        "inactivity" => "It stalled (no output for 10 min). Split long computations into shorter steps with a timeout (timeout 300 cmd > log 2>&1) and progress output.",
        "no_handoff" | "handoff" => "It ended without an accepted handoff. Submit it early enough and fix exactly the reasons given after REJECTED.",
        "budget" => "A paid model budget was exhausted; you now run on the local model.",
        "human" => "The CEO stopped it. Read the directives and the conversation.",
        _ => "Technical failure outside your control (runtime, model or kernel). Resume from your checkpoint.",
    }
}

fn recovery(c: &Connection, agent: &str) -> Option<String> {
    let f = failures(c, agent);
    let (sid, class, why) = f.first()?;
    let mut out = if recovered(class, why) {
        format!("Your last session S{sid} did not close properly (class {class}: {why}); the kernel recovered your state (Continuation above). Close earlier next time.\n{}\n", guidance(class))
    } else {
        format!("Your last {} session(s) failed. Last one: S{sid}, class {class} ({why}).\n{}\n", f.len(), guidance(class))
    };
    if let Ok(Some(j)) = c.query_row("SELECT json FROM handoffs WHERE session_id=?", [sid], |r| r.get::<_, String>(0)).optional() {
        let h: Value = serde_json::from_str(&j).unwrap_or_default();
        if let Some(tail) = h["evidence"][0]["note"].as_str() {
            let lines: Vec<&str> = tail.lines().collect();
            out.push_str(&format!("Its last output lines:\n{}\n", lines[lines.len().saturating_sub(12)..].join("\n")));
        }
    }
    if f.iter().filter(|x| !recovered(&x.1, &x.2)).count() >= 3 {
        out.push_str(&format!("DIAGNOSTIC SESSION: before anything else find out why (read var/sessions/{sid}/transcript.md), record the cause with `hq kb add --kind error`, then change approach. Repeating what failed is forbidden.\n"));
    }
    Some(out)
}

// ---------- brief of a core session ----------

/// Brief size for this session: share of the model context, capped, smaller after context failures.
pub fn brief_max(c: &Connection, cfg: &Config, s: &SessInfo) -> u64 {
    let pol = Policy::load(cfg, &s.project);
    let limit = cfg.models.get(&s.model).map(|m| m.limit()).unwrap_or(0);
    let mut max = cfg.context.brief_max_tokens;
    if limit > 0 {
        max = max.min((limit as f64 * pol.core.brief_ratio) as u64);
    }
    let ctx_fails = failures(c, &s.agent_id).iter().filter(|f| f.1 == "context").count().min(2) as i32;
    ((max as f64 * 0.6f64.powi(ctx_fails)) as u64).max(800)
}

fn since_last(c: &Connection, agent: &str, current: &str, col: &str) -> Option<String> {
    c.query_row(&format!("SELECT MAX({col}) FROM sessions WHERE agent_id=? AND role='core' AND id!=? AND {col} IS NOT NULL"), params![agent, current], |r| r.get(0)).ok().flatten()
}

/// Messages (other than the CEO conversation) and kernel events since the previous core session started.
fn news(c: &Connection, s: &SessInfo) -> String {
    let Some(since) = since_last(c, &s.agent_id, &s.id, "started_at") else { return "First session of this agent.".into() };
    let mut out = vec![];
    let msgs = db::query_json(
        c,
        "SELECT id,ts,from_kind,COALESCE(from_id,'') AS f,body FROM messages WHERE ts>=?1 AND kind!='directive' AND COALESCE(from_id,'')!=?2 AND (to_agent=?2 OR (to_agent IS NULL AND to_project=?3)) AND NOT (from_kind='ceo' AND to_agent=?2) ORDER BY id DESC LIMIT 6",
        params![since, s.agent_id, s.project],
    )
    .unwrap_or_default();
    for m in msgs {
        out.push(format!("[M{}] {} from {}: {}", m["id"], m["ts"].as_str().unwrap_or(""), m["f"].as_str().unwrap_or(""), m["body"].as_str().unwrap_or("")));
    }
    let evs = db::query_json(c, &format!("SELECT ts,type,payload FROM events WHERE ts>=?1 AND project_id=?2 AND (agent_id IS NULL OR agent_id=?3) AND type IN {NEWS_EVENTS} ORDER BY id DESC LIMIT 8"), params![since, s.project, s.agent_id]).unwrap_or_default();
    for e in evs {
        out.push(format!("{} {} {}", e["ts"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""), e["payload"].as_str().unwrap_or("")));
    }
    if out.is_empty() { format!("Nothing new since {since}.") } else { out.join("\n") }
}

fn last_session(c: &Connection, s: &SessInfo) -> String {
    let row: Option<(String, String, Option<String>, Option<String>)> = c
        .query_row("SELECT s.id,s.status,s.failure,h.json FROM sessions s LEFT JOIN handoffs h ON h.session_id=s.id WHERE s.agent_id=? AND s.role='core' AND s.id!=? AND s.ended_at IS NOT NULL ORDER BY s.ended_at DESC LIMIT 1", params![s.agent_id, s.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()
        .ok()
        .flatten();
    let Some((sid, st, f, h)) = row else { return String::new() };
    let h: Value = h.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default();
    format!(
        "Last session S{sid}: {st}{} — outcome {}: {}\n",
        f.map(|f| format!(" (failure: {f})")).unwrap_or_default(),
        h["outcome"].as_str().unwrap_or("?"),
        h["summary"].as_str().unwrap_or("")
    )
}

/// Agent converted from task mode: its last handoffs seed the continuation until its first checkpoint.
fn history(c: &Connection, agent: &str) -> String {
    let rows = db::query_json(c, "SELECT s.id,s.role,s.task_id,h.json FROM sessions s JOIN handoffs h ON h.session_id=s.id WHERE s.agent_id=? AND s.role!='core' ORDER BY s.ended_at DESC LIMIT 3", [agent]).unwrap_or_default();
    if rows.is_empty() {
        return String::new();
    }
    let mut out = "\nYour last sessions before you became a mission agent (newest first):".to_string();
    for r in rows {
        let h: Value = serde_json::from_str(r["json"].as_str().unwrap_or("{}")).unwrap_or_default();
        let next = h["next"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default();
        out.push_str(&format!("\n- {} {} T{}: [{}] {}{}", r["id"].as_str().unwrap_or(""), r["role"].as_str().unwrap_or(""), r["task_id"].as_i64().unwrap_or(0), h["outcome"].as_str().unwrap_or("?"), h["summary"].as_str().unwrap_or(""), if next.is_empty() { String::new() } else { format!(" — next: {next}") }));
    }
    out
}

fn my_tasks(c: &Connection, agent: &str) -> String {
    let rows = db::query_json(c, "SELECT id,status,title,dod FROM tasks WHERE agent_id=? AND status IN('ready','running','review','blocked') ORDER BY priority DESC,id LIMIT 8", [agent]).unwrap_or_default();
    rows.iter().map(|r| format!("- T{} [{}] {} — DoD: {}", r["id"], r["status"].as_str().unwrap_or(""), r["title"].as_str().unwrap_or(""), r["dod"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("\n")
}

pub fn brief(c: &Connection, cfg: &Config, s: &SessInfo) -> Vec<Block> {
    let pol = Policy::load(cfg, &s.project);
    let limit = cfg.models.get(&s.model).map(|m| m.limit()).unwrap_or(0);
    let max = brief_max(c, cfg, s);
    let (mv, mtext) = mission(c, cfg, &s.project);
    let prev_v: Option<i64> = c.query_row("SELECT mission_version FROM sessions WHERE agent_id=? AND role='core' AND id!=? AND mission_version IS NOT NULL ORDER BY started_at DESC LIMIT 1", params![s.agent_id, s.id], |r| r.get(0)).optional().ok().flatten();
    let changed = matches!(prev_v, Some(p) if p < mv);
    let spent = db::spent_today(c, &cfg.server.timezone, Some(&s.project));
    let header = format!(
        "# BRIEF — session {} (persistent agent {}, project {})\nmodel: {} | context: {} tokens (warning at {}, stop at {}) | this brief ≤ {} | time budget: {} min\npaid models: {} | paid spent today: ${:.2} of ${:.2} | sessions today: {} of {}\nUTC now: {}",
        s.id, s.agent_id, s.project, s.model, limit,
        (cfg.context.soft_ratio * limit as f64) as u64, (cfg.context.hard_ratio * limit as f64) as u64, max, s.time_budget_s / 60,
        if pol.local_only { "forbidden (local_only)" } else { "on escalation only" }, spent, pol.budget_usd_per_day,
        c.query_row("SELECT COUNT(*) FROM sessions WHERE agent_id=? AND role='core' AND queued_at>=?", params![s.agent_id, db::day_start_utc(&cfg.server.timezone)], |r| r.get::<_, i64>(0)).unwrap_or(0),
        pol.core.max_sessions_per_day, now()
    );
    let mcp: Vec<String> = pol.mcp.iter().filter_map(|n| cfg.mcp.get(n).map(|m| format!("{n}{}", if m.description.is_empty() { String::new() } else { format!(" ({})", m.description) }))).collect();
    let header = if mcp.is_empty() { header } else {
        header.replacen("\nUTC now:", &format!("\nMCP tools: {} — tools mcp__<server>__*; a login, captcha or consent needs the CEO: call ask_human, never type passwords\nUTC now:", mcp.join(", ")), 1)
    };
    let header = match crate::consult::header(c, cfg, &s.project, &s.agent_id) {
        Some(h) => header.replacen("\nUTC now:", &format!("\n{h}\nUTC now:"), 1),
        None => header,
    };
    let mut m = format!("Version {mv}{} — charter.md, written by the CEO. Authoritative: never reinterpret or replace it.\n\n{}", if changed { " (CHANGED since your last session: re-read it, adapt your plan)" } else { "" }, mtext.trim());
    if let Ok(spec) = std::fs::read_to_string(cfg.project_dir(&s.project).join("agents").join(format!("{}.md", s.agent_name))) {
        m.push_str(&format!("\n\nYour own assignment ({}):\n{}", s.agent_name, spec.trim()));
    }
    let cont = match last_checkpoint(c, &s.agent_id) {
        Some((id, ts, sid, v)) => format!("{}Checkpoint #{id} saved {ts}{}:\n{}", last_session(c, s), sid.map(|x| format!(" by S{x}")).unwrap_or_default(), render_checkpoint(&v)),
        None => format!("{}No checkpoint yet. Start by understanding the mission and the current state of work/ (ls, README, git log), then act.{}", last_session(c, s), history(c, &s.agent_id)),
    };
    let q = format!("{} {}", last_checkpoint(c, &s.agent_id).map(|x| x.3["focus"].as_str().unwrap_or("").to_string()).unwrap_or_default(), mtext.lines().find(|l| !l.trim().is_empty() && !l.starts_with('#')).unwrap_or(""));
    let mut v = vec![
        Block { name: "header", text: header, budget: 420, pointer: format!("S{}", s.id) },
        Block { name: "mission", text: m, budget: 1500, pointer: "mission".into() },
        Block { name: "directives", text: compiler::directives(c, s), budget: 1000, pointer: "directives".into() },
        Block { name: "criteria", text: compiler::milestone(c, s), budget: 500, pointer: "milestone".into() },
        Block { name: "continuation", text: cont, budget: 1500, pointer: "checkpoint".into() },
    ];
    if let Some(r) = recovery(c, &s.agent_id) {
        v.push(Block { name: "recovery", text: r, budget: 500, pointer: "checkpoint".into() });
    }
    if let Some(st) = crate::progress::stagnation_block(c, &s.agent_id, since_last(c, &s.agent_id, &s.id, "started_at").as_deref()) {
        v.push(Block { name: "stagnation", text: st, budget: 300, pointer: "progress".into() });
    }
    v.push(Block { name: "news", text: news(c, s), budget: 700, pointer: "messages".into() });
    let jobs = crate::jobs::brief_block(c, &s.agent_id, since_last(c, &s.agent_id, &s.id, "started_at").as_deref());
    if !jobs.is_empty() {
        v.push(Block { name: "jobs", text: jobs, budget: 600, pointer: "jobs".into() });
    }
    let team = crate::delegation::team_block(c, &s.agent_id);
    if !team.is_empty() {
        v.push(Block { name: "team", text: team, budget: 400, pointer: "team".into() });
    }
    let t = my_tasks(c, &s.agent_id);
    if !t.is_empty() {
        v.push(Block { name: "mytasks", text: t, budget: 400, pointer: "tasks".into() });
    }
    v.push(Block { name: "chat", text: crate::ui::chat_block(c, &s.agent_id), budget: 900, pointer: "messages".into() });
    v.push(Block { name: "knowledge", text: crate::knowledge::brief_block(c, &s.project, &s.agent_id, &q, 1200), budget: 1200, pointer: "kb".into() });
    let caps = crate::delegation::search(c, &q, 4);
    if !caps.is_empty() {
        v.push(Block { name: "caps", text: caps.iter().map(crate::delegation::render).collect::<Vec<_>>().join("\n"), budget: 350, pointer: "caps".into() });
    }
    v.push(Block { name: "state", text: compiler::state(c, s), budget: 300, pointer: "state".into() });
    v.push(Block { name: "cli", text: compiler::cheatsheet(ROLE), budget: 600, pointer: "help".into() });
    // small context: the intent (header, mission ≤ 1/3 of the brief, directives) keeps its real size; the other
    // blocks share the rest proportionally (truncated with a pointer, e.g. `hq show mission`, `hq checkpoint show`)
    // each block first asks only for what its text needs: the heuristic (chars / 3.2) undercounts the real tokenizer
    // (numbers, punctuation: ~2.4 chars/token), hence the 1.6 margin. Otherwise a brief far below its limit would
    // still be cut (seen in production: header and continuation truncated in a 4k-token brief with an 8k limit).
    for b in v.iter_mut() {
        b.budget = b.budget.min(est_tokens(&b.text) * 8 / 5 + 20);
    }
    let sum: u64 = v.iter().map(|b| b.budget).sum();
    if sum > max {
        let protected = |n: &str| matches!(n, "header" | "mission" | "directives");
        for b in v.iter_mut().filter(|b| protected(b.name)) {
            b.budget = b.budget.min(if b.name == "mission" { (max / 3).max(300) } else { u64::MAX });
        }
        // the rest is given by priority, not proportionally: the agent's own continuation and the facts about its
        // last failure come before the reference material (knowledge, state, CLI cheat-sheet: `hq help` restores it)
        let reserved: u64 = v.iter().filter(|b| protected(b.name)).map(|b| b.budget + 10).sum();
        const ORDER: &[&str] = &["continuation", "recovery", "stagnation", "criteria", "chat", "news", "jobs", "team", "mytasks", "caps", "knowledge", "state", "cli"];
        let rank = |n: &str| ORDER.iter().position(|x| *x == n).unwrap_or(ORDER.len());
        let mut idx: Vec<usize> = (0..v.len()).filter(|i| !protected(v[*i].name)).collect();
        idx.sort_by_key(|i| rank(v[*i].name));
        let mut left = max.saturating_sub(reserved);
        for (k, i) in idx.iter().enumerate() {
            let floor = 50 * (idx.len() - k - 1) as u64; // every later block keeps at least a pointer line
            let give = v[*i].budget.min(left.saturating_sub(floor).saturating_sub(10)).max(40);
            v[*i].budget = give;
            left = left.saturating_sub(give + 10);
        }
    }
    v
}

// ---------- scheduling ----------

/// New input for `agent` after what its last brief contained (ids, not timestamps: no same-second ambiguity): messages to it (CEO chat, directives, agents), and kernel news events.
/// `human_only`: only the CEO (chat, directives) and mission changes count (agent declared its mission done).
fn has_news(c: &Connection, agent: &str, project: &str, human_only: bool) -> bool {
    let (seen_msg, seen_ev): (i64, i64) = c
        .query_row("SELECT COALESCE(seen_msg,0),COALESCE(seen_ev,0) FROM sessions WHERE agent_id=? AND role='core' AND ended_at IS NOT NULL ORDER BY ended_at DESC, id DESC LIMIT 1", [agent], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((0, 0));
    let msg = c
        .query_row(
            "SELECT 1 FROM messages WHERE id>?1 AND COALESCE(from_id,'')!=?2 AND (to_agent=?2 OR (to_agent IS NULL AND to_project=?3)) AND revoked_at IS NULL AND (?4=0 OR from_kind='ceo') LIMIT 1",
            params![seen_msg, agent, project, human_only as i64],
            |_| Ok(()),
        )
        .is_ok();
    let evs = if human_only { "('mission.changed')".to_string() } else { NEWS_EVENTS.to_string() };
    msg || c.query_row(&format!("SELECT 1 FROM events WHERE id>?1 AND project_id=?2 AND (agent_id IS NULL OR agent_id=?3) AND type IN {evs} LIMIT 1"), params![seen_ev, project, agent], |_| Ok(())).is_ok()
}

/// Called every tick: record mission changes (steered into running sessions) and queue a core session for each
/// active mission agent that asked to continue, whose wait is over, or that received news. Human pauses,
/// pause-all and project pauses are never bypassed (only active agents of active projects are considered).
pub fn scan(app: &App, c: &Connection, cfg: &Config) {
    let projects: Vec<String> = c
        .prepare("SELECT DISTINCT a.project_id FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.mode='mission' AND a.status!='stopped' AND p.status='active'")
        .and_then(|mut st| Ok(st.query_map([], |r| r.get(0))?.flatten().collect()))
        .unwrap_or_default();
    for p in &projects {
        let before: i64 = c.query_row("SELECT COALESCE(MAX(version),0) FROM missions WHERE project_id=?", [p], |r| r.get(0)).unwrap_or(0);
        let (v, _) = mission(c, cfg, p);
        if before > 0 && v > before {
            steer(app, |l| l.project == *p, &format!("HQ: the CEO changed the mission (now version {v}). Read it now with `hq show mission` and adapt; it overrides your current plan."));
        }
    }
    let agents: Vec<(String, String, Option<String>, Option<String>)> = c
        .prepare("SELECT a.id,a.project_id,a.next_mode,a.wake_at FROM agents a JOIN projects p ON p.id=a.project_id WHERE a.mode='mission' AND a.status='active' AND p.status='active' AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.agent_id=a.id AND (s.status IN('queued','running') OR (s.role='core' AND s.ended_at IS NOT NULL AND s.progress IS NULL AND s.ended_at>?1)))")
        // a session ended but not yet post-processed (after_core sets `progress`) must not trigger a premature one
        .and_then(|mut st| Ok(st.query_map([ts_in(-5.0)], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.flatten().collect()))
        .unwrap_or_default();
    let nows = now();
    for (agent, p, mode, wake) in agents {
        let pol = Policy::load(cfg, &p);
        let woke = wake.as_deref().map_or(true, |w| w <= nows.as_str());
        let go = match mode.as_deref() {
            None | Some("continue") => woke,
            Some("wait") => has_news(c, &agent, &p, false) || (wake.is_some() && woke),
            _ => has_news(c, &agent, &p, true), // done: only the CEO wakes it
        };
        if !go {
            continue;
        }
        let today: i64 = c.query_row("SELECT COUNT(*) FROM sessions WHERE agent_id=? AND role='core' AND queued_at>=?", params![agent, db::day_start_utc(&cfg.server.timezone)], |r| r.get(0)).unwrap_or(0);
        let cap = crate::delegation::max_sessions(c, &pol, &agent);
        if today >= cap {
            if c.query_row("SELECT 1 FROM events WHERE type='agent.capped' AND agent_id=? AND ts>=?", params![agent, db::day_start_utc(&cfg.server.timezone)], |_| Ok(())).is_err() {
                db::event(c, "agent.capped", Some(&p), Some(&agent), None, json!({"sessions_today": today, "max": cap}));
            }
            continue;
        }
        let sid = crate::triggers::enqueue(c, cfg, &p, &agent, ROLE, None, None);
        // escalation after repeated failures of the agent itself (not of the infrastructure), if allowed
        let f = failures(c, &agent);
        if f.len() >= 2 && f.iter().take(2).all(|x| matches!(x.1.as_str(), "context" | "time" | "no_handoff" | "handoff" | "inactivity")) && pol.paid_ok() && pol.routing.contains_key("unblock") {
            let _ = c.execute("UPDATE sessions SET route='unblock' WHERE id=?", [&sid]);
        }
    }
}

/// After a core session: progress, next wake-up from the agent's own request, or recovery by failure class.
pub fn after_core(c: &Connection, cfg: &Config, sid: &str, project: &str, agent: &str, h: &Value, committed: bool) {
    let pol = Policy::load(cfg, project);
    // work committed at one of the session's checkpoints (`hq: checkpoint #n session <sid>`)
    let mid = std::process::Command::new("git").arg("-C").arg(cfg.project_dir(project).join("work")).args(["log", "-1", "--format=%h", "--fixed-strings", &format!("--grep=session {sid}")]).output().map_or(false, |o| !o.stdout.is_empty());
    let progress = committed || mid || results_changed(c, agent, sid);
    let _ = c.execute("UPDATE sessions SET progress=? WHERE id=?", params![progress as i64, sid]);
    crate::progress::record_facts(c, cfg, sid, project, agent);
    if failures(c, agent).first().map_or(false, |x| x.0 == sid && !recovered(&x.1, &x.2)) {
        return on_failure(c, cfg, project, agent);
    }
    let ns = &h["next_session"];
    let mode = ns["mode"].as_str().filter(|m| ["continue", "wait", "done"].contains(m)).unwrap_or("continue");
    let mut wake = match mode {
        "continue" => Some(ts_in(pol.core.cooldown_min)),
        "wait" => ns["wait_min"].as_f64().map(ts_in),
        _ => None,
    };
    // stagnation (facts measured by the kernel, C2): warn in the next brief and slow down (30 min)
    let sig = crate::progress::signals(c, cfg, project, agent);
    if mode == "continue" && !sig.is_empty() {
        db::event(c, "agent.stagnating", Some(project), Some(agent), None, json!({"signals": sig.iter().map(|(k, w)| json!({"kind": k, "why": w})).collect::<Vec<_>>()}));
        wake = Some(ts_in(pol.core.stagnation_pause_min));
    }
    let _ = c.execute("UPDATE agents SET next_mode=?, wake_at=? WHERE id=?", params![mode, wake, agent]);
    if mode == "done" {
        crate::delegation::deliver_done(c, agent, h);
    }
}

/// After a failed session: backoff (policy `core.backoff_min`), or pause + CEO decision after `core.max_failures`.
fn on_failure(c: &Connection, cfg: &Config, project: &str, agent: &str) {
    let pol = Policy::load(cfg, project);
    let f: Vec<_> = failures(c, agent).into_iter().filter(|x| !recovered(&x.1, &x.2)).collect();
    let n = f.len().max(1);
    if n as i64 >= pol.core.max_failures {
        let classes: Vec<&str> = f.iter().map(|x| x.1.as_str()).collect();
        let why = format!("recovery exhausted: {n} failed sessions ({})", classes.join(", "));
        if c.execute("UPDATE agents SET status='paused', pause_reason=? WHERE id=? AND status='active'", params![why, agent]).unwrap_or(0) > 0 {
            db::event(c, "agent.paused", Some(project), Some(agent), None, json!({"reason": why}));
            let q = json!({"question": format!("{agent}: {why}. Last checkpoint and transcripts are kept. Resume it (from its checkpoint) or keep it paused?"),
                           "options": ["resume", "keep_paused"], "recommendation": "keep_paused", "default": "keep_paused", "deadline_h": 72});
            crate::handoff::insert_ask(c, project, "kernel", None, &q, "question", Some(json!({"action": "agent_resume", "agent": agent})));
        }
        return;
    }
    let b = &pol.core.backoff_min;
    let backoff = b.get(n - 1).or(b.last()).copied().unwrap_or(0.0);
    let _ = c.execute("UPDATE agents SET next_mode='continue', wake_at=? WHERE id=?", params![ts_in(backoff), agent]);
}

/// Session that could not even start (brief, runtime spawn): counted as a harness failure (same backoff and cap).
pub fn start_failed(c: &Connection, cfg: &Config, sid: &str) {
    if let Ok((agent, project)) = c.query_row("SELECT agent_id,project_id FROM sessions WHERE id=? AND role='core'", [sid], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
        on_failure(c, cfg, &project, &agent);
    }
}

// ---------- E. communications: steering running sessions ----------

/// Deliver a message to the running core sessions matching `f` (Pi: RPC `steer`; every runtime: appended to
/// `$HQ_SESSION_DIR/STEER.md`). Returns the number of sessions reached. The message also stays in the next brief.
pub fn steer(app: &App, f: impl Fn(&crate::app::Live) -> bool, msg: &str) -> usize {
    use std::io::Write;
    let live = app.live.lock().unwrap();
    let mut n = 0;
    for l in live.values().filter(|l| l.role == ROLE && f(l)) {
        if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(l.dir.join("STEER.md")) {
            let _ = writeln!(fh, "[{}] {msg}\n", now());
        }
        if let Some(tx) = &l.steer {
            let _ = tx.send(msg.to_string());
        }
        n += 1;
    }
    n
}
