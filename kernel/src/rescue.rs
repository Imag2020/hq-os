//! A mission (core) session that ends without an accepted handoff is not lost: the kernel salvages the agent's own
//! last state (saved as its checkpoint when the handoff is applied) — its `handoff.json`, then the `checkpoint.json` it wrote in the session dir, then a checkpoint saved
//! during the session — repaired to the schema. Only if none exists, and only if the CEO set `core.rescue_model`,
//! a model is asked to write the continuation from the transcript (budget `core.rescue_usd_per_day`, enforced here).
use crate::app::{est_tokens, App};
use crate::cognitive::{self, clip};
use crate::config::{Config, Policy};
use crate::db::{self, now};
use crate::handoff::{self, Sess};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn from_checkpoint(s: &Sess, ck: &Value, why: &str, src: &str) -> Value {
    json!({"task_id": s.task, "outcome": "partial",
        "summary": clip(&format!("Kernel salvage ({src}): the session ended without an accepted handoff ({why}). Continuation = the agent's last saved state."), 600),
        "evidence": [], "continuation": ck, "next_session": {"mode": "continue", "wait_min": null}})
}

/// Deterministic salvage. Returns (handoff, source).
pub fn salvage(c: &Connection, cfg: &Config, s: &Sess, dir: &Path, why: &str) -> Option<(Value, String)> {
    let max = cognitive::checkpoint_max_tokens(cfg);
    // 1. the handoff the agent was writing
    if let Some(mut v) = std::fs::read_to_string(dir.join("handoff.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        if v["continuation"]["focus"].as_str().map_or(false, |f| !f.contains("≤ 300 chars")) {
            handoff::repair(&mut v, s.role, cfg);
            v["task_id"] = json!(s.task);
            if !["done", "partial", "blocked", "failed"].contains(&v["outcome"].as_str().unwrap_or("")) {
                v["outcome"] = json!("partial");
            }
            if v["summary"].as_str().map_or(true, |x| x.trim().is_empty() || x.contains("≤ 600 chars")) {
                v["summary"] = json!(format!("Kernel salvage: handoff.json written but not submitted ({})", clip(why, 200)));
            }
            if let Ok(h) = handoff::validate(c, cfg, s, &v.to_string()) {
                return Some((h, "handoff.json".into()));
            }
        }
    }
    let last = cognitive::last_checkpoint(c, s.agent_id);
    // 2. checkpoint.json written in the session dir, newer than the last saved checkpoint
    if let Some(mut ck) = std::fs::read_to_string(dir.join("checkpoint.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        cognitive::repair_checkpoint(&mut ck, max);
        if let Ok(ck) = cognitive::validate_checkpoint(&ck, max) {
            if last.as_ref().map(|l| &l.3) != Some(&ck) {
                return Some((from_checkpoint(s, &ck, why, "checkpoint.json"), "checkpoint.json".into()));
            }
        }
    }
    // 3. a checkpoint saved during this session (`hq checkpoint save`)
    match last {
        Some((_, _, Some(sess), ck)) if sess == s.id => Some((from_checkpoint(s, &ck, why, "saved checkpoint"), "saved checkpoint".into())),
        _ => None,
    }
}

/// Salvage, then rescue model. Called by session::finish for a session without accepted handoff.
pub async fn run(app: &Arc<App>, sid: &str, why: &str) -> Option<(Value, String)> {
    let cfg = app.cfg();
    let (project, agent, role, task, dir): (String, String, String, Option<i64>, String) = app
        .db
        .lock()
        .unwrap()
        .query_row("SELECT project_id,agent_id,role,task_id,COALESCE(dir,'') FROM sessions WHERE id=?", [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok()?;
    if role != cognitive::ROLE || dir.is_empty() {
        return None;
    }
    let name = agent.split_once('.').map(|x| x.1).unwrap_or(&agent).to_string();
    let s = Sess { id: sid, role: &role, project: &project, agent_id: &agent, agent_name: &name, task };
    let dir = Path::new(&dir);
    let found = salvage(&app.db.lock().unwrap(), &cfg, &s, dir, why);
    if found.is_some() {
        return found;
    }
    let ck = rescue(app, &cfg, &s, dir).await?;
    let alias = Policy::load(&cfg, &project).core.rescue_model.unwrap_or_default();
    Some((from_checkpoint(&s, &ck, why, &format!("rescue model {alias}")), format!("rescue model {alias}")))
}

/// Ask `core.rescue_model` for the continuation, from the last checkpoint + the end of the transcript + the session's commits.
async fn rescue(app: &Arc<App>, cfg: &Config, s: &Sess<'_>, dir: &Path) -> Option<Value> {
    let pol = Policy::load(cfg, s.project);
    let alias = pol.core.rescue_model.clone()?;
    let m = cfg.models.get(&alias)?.clone();
    let transcript = std::fs::read_to_string(dir.join("transcript.md")).unwrap_or_default();
    if transcript.trim().is_empty() {
        return None;
    }
    let tail: String = {
        let ch: Vec<char> = transcript.chars().collect();
        ch[ch.len().saturating_sub(24000)..].iter().collect()
    };
    let est_in = est_tokens(&tail) + 3000;
    let est_cost = (est_in as f64 * m.price_in + 1500.0 * m.price_out) / 1e6;
    {
        let c = app.db.lock().unwrap();
        let since = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let spent: f64 = c
            .query_row("SELECT COALESCE(SUM(cost_usd),0) FROM budget_ledger WHERE project_id=? AND model=? AND ts>=? AND agent_id='kernel:rescue'", params![s.project, alias, since], |r| r.get(0))
            .unwrap_or(0.0);
        let total = db::spent_today(&c, &cfg.server.timezone, None);
        if spent + est_cost > pol.core.rescue_usd_per_day || total + est_cost > cfg.budget.usd_per_day_total {
            db::event(&c, "budget.exceeded", Some(s.project), Some(s.agent_id), None, json!({"session": s.id, "model": alias, "scope": "rescue"}));
            return None;
        }
    }
    let last = cognitive::last_checkpoint(&app.db.lock().unwrap(), s.agent_id).map(|x| x.3.to_string()).unwrap_or("(none)".into());
    let commits = std::process::Command::new("git")
        .arg("-C")
        .arg(cfg.project_dir(s.project).join("work"))
        .args(["log", "-5", "--stat", "--format=%h %s", "--fixed-strings", &format!("--grep=session {}", s.id)])
        .output()
        .map(|o| clip(&String::from_utf8_lossy(&o.stdout), 3000))
        .unwrap_or_default();
    let sys = "You write the continuation checkpoint of an autonomous agent whose work session was cut off before it could save. \
Answer with ONE JSON object only, keys: focus (string ≤300 chars), plan (≤8 strings), active (≤8), results (≤10 objects {claim, evidence}), decisions (≤10), open (≤8), notes (string ≤1500). \
Start from the previous checkpoint and update it with what the transcript shows was actually done. A result needs evidence that appears in the transcript or commits (file path or command); otherwise put it in open. Be factual and short.";
    let user = format!("PREVIOUS CHECKPOINT:\n{last}\n\nCOMMITS OF THIS SESSION:\n{commits}\n\nEND OF THE SESSION TRANSCRIPT:\n{tail}");
    let mut rb = app
        .http
        .post(format!("{}/chat/completions", m.base_url.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(180))
        .json(&json!({"model": m.model, "messages": [{"role": "system", "content": sys}, {"role": "user", "content": user}], "max_tokens": 4000, "response_format": {"type": "json_object"}}));
    if let Some(k) = m.key_env.as_ref().and_then(|k| app.env.get(k).cloned().or_else(|| std::env::var(k).ok())) {
        rb = rb.bearer_auth(k);
    }
    let v: Value = rb.send().await.ok()?.json().await.ok()?;
    let u = &v["usage"];
    let (tin, tout) = (u["prompt_tokens"].as_u64().unwrap_or(0), u["completion_tokens"].as_u64().unwrap_or(0));
    let cost = (tin as f64 * m.price_in + tout as f64 * m.price_out) / 1e6;
    {
        let c = app.db.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO budget_ledger(ts,session_id,project_id,agent_id,model,tokens_in,tokens_cached,tokens_out,cost_usd) VALUES(?,?,?,'kernel:rescue',?,?,0,?,?)",
            params![now(), s.id, s.project, alias, tin, tout, cost],
        );
        let _ = c.execute("UPDATE sessions SET cost_usd=cost_usd+? WHERE id=?", params![cost, s.id]);
    }
    let txt = v["choices"][0]["message"]["content"].as_str()?;
    let (a, b) = (txt.find('{')?, txt.rfind('}')?);
    let mut ck: Value = serde_json::from_str(txt.get(a..=b)?).ok()?;
    let max = cognitive::checkpoint_max_tokens(cfg);
    cognitive::repair_checkpoint(&mut ck, max);
    cognitive::validate_checkpoint(&ck, max).ok()
}
