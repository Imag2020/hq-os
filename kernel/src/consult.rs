//! `hq consult`: a mission agent (usually on the local model) asks a stronger model ONE precise question — a method
//! review, a design choice, an unexplained failure. Rare by construction: policy `consult` (model, calls and USD per
//! day, input/output caps), project and holding budgets, `local_only` — all enforced here, never by a prompt.
//! Every consultation is metered (budget_ledger), traced (event `agent.consulted`) and kept in work/consults/.
use crate::app::{est_tokens, truncate_tokens, App};
use crate::cognitive::clip;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

/// Consultations of `agent` today: (count, USD).
pub fn today(c: &Connection, cfg: &Config, agent: &str) -> (i64, f64) {
    c.query_row(
        "SELECT COUNT(*),COALESCE(SUM(json_extract(payload,'$.cost')),0) FROM events WHERE type='agent.consulted' AND agent_id=? AND ts>=?",
        params![agent, db::day_start_utc(&cfg.server.timezone)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap_or((0, 0.0))
}

/// One line for the brief header, or None when consultation is disabled for the project.
pub fn header(c: &Connection, cfg: &Config, project: &str, agent: &str) -> Option<String> {
    let pol = Policy::load(cfg, project);
    let alias = pol.consult.model.clone()?;
    let (n, usd) = today(c, cfg, agent);
    Some(format!("consult ({alias}, `hq consult`): {n}/{} today, ${usd:.2} of ${:.2}", pol.consult.max_per_day, pol.consult.usd_per_day))
}

pub fn run(app: &App, sid: &str, project: &str, agent: &str, question: &str, files: &[String], images: &[String]) -> Result<String, String> {
    let cfg = app.cfg();
    let pol = Policy::load(&cfg, project);
    let k = &pol.consult;
    let alias = k.model.clone().ok_or("consult is disabled for this project (policy `consult.model`)")?;
    let m = cfg.models.get(&alias).cloned().ok_or(format!("consult model {alias} is not in hq.toml"))?;
    if m.paid() && !pol.paid_ok() {
        return Err("this project is local_only: no paid consultation".into());
    }
    let q = question.trim();
    if q.is_empty() || q.chars().count() > 4000 {
        return Err("question: required, ≤ 4000 chars — make it precise and self-contained".into());
    }
    // context files: inside work/ only, truncated to the input cap
    let work = cfg.project_dir(project).join("work").canonicalize().map_err(|e| e.to_string())?;
    let mut ctx = String::new();
    for f in files {
        let p = work.join(f).canonicalize().map_err(|_| format!("{f}: not found in work/"))?;
        if !p.starts_with(&work) || !p.is_file() {
            return Err(format!("{f}: must be a file inside work/"));
        }
        let t = std::fs::read_to_string(&p).map_err(|_| format!("{f}: not a text file"))?;
        ctx.push_str(&format!("\n\n### FILE {f}\n```\n{t}\n```"));
    }
    // images (plots, screenshots saved in work/): only for a consult model with vision
    let mut parts: Vec<Value> = vec![];
    if !images.is_empty() {
        if !m.vision {
            return Err(format!("consult model {alias} has no vision (hq.toml `vision = true` on a model that reads images)"));
        }
        if images.len() > 3 {
            return Err("at most 3 images".into());
        }
        for f in images {
            let p = work.join(f).canonicalize().map_err(|_| format!("{f}: not found in work/"))?;
            let mime = match p.extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref() {
                Some("png") => "image/png",
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("webp") => "image/webp",
                _ => return Err(format!("{f}: png, jpg or webp only")),
            };
            if !p.starts_with(&work) || std::fs::metadata(&p).map_or(true, |x| x.len() > 4_000_000) {
                return Err(format!("{f}: must be an image ≤ 4 MB inside work/"));
            }
            let b = b64(&std::fs::read(&p).map_err(|e| e.to_string())?);
            parts.push(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{b}")}}));
        }
    }
    let room = k.max_input_tokens.saturating_sub(est_tokens(q) + 400 + 800 * parts.len() as u64);
    let ctx = truncate_tokens(&ctx, room, "the agent's file");
    let mission = crate::cognitive::mission(&app.db.lock().unwrap(), &cfg, project).1;
    let sys = format!(
        "You are a senior expert consulted by an autonomous agent that runs on a small local model. Its mission:\n{}\n\n\
Answer its question precisely and concretely: what to do, how, the pitfalls, references when relevant. \
Be concise (≤ 600 words). If information is missing to answer well, say exactly what is missing.",
        clip(mission.trim(), 1500)
    );
    let user = format!("{q}{ctx}");
    let tin_est = est_tokens(&sys) + est_tokens(&user);
    let est_cost = (tin_est as f64 * m.price_in + k.max_output_tokens as f64 * m.price_out) / 1e6;
    {
        let c = app.db.lock().unwrap();
        let (n, usd) = today(&c, &cfg, agent);
        if n >= k.max_per_day {
            return Err(format!("consult quota reached: {n}/{} today — decide with what you have, or ask the CEO", k.max_per_day));
        }
        if usd + est_cost > k.usd_per_day {
            return Err(format!("consult budget reached: ${usd:.2} of ${:.2} today", k.usd_per_day));
        }
        if m.paid() {
            let tz = &cfg.server.timezone;
            if db::spent_today(&c, tz, Some(project)) + est_cost > pol.budget_usd_per_day || db::spent_today(&c, tz, None) + est_cost > cfg.budget.usd_per_day_total {
                db::event(&c, "budget.exceeded", Some(project), Some(agent), None, json!({"session": sid, "model": alias, "scope": "consult"}));
                return Err("daily paid budget reached (project or holding): no consultation today".into());
            }
        }
    }
    let mut rb = reqwest::blocking::Client::new()
        .post(format!("{}/chat/completions", m.base_url.trim_end_matches('/')))
        .timeout(std::time::Duration::from_secs(150))
        .json(&json!({"model": m.model, "messages": [{"role": "system", "content": sys}, {"role": "user", "content": if parts.is_empty() { json!(user) } else {
            let mut c = vec![json!({"type": "text", "text": user})];
            c.extend(parts.iter().cloned());
            json!(c)
        }}], "max_tokens": k.max_output_tokens}));
    if let Some(key) = m.key_env.as_ref().and_then(|k| app.env.get(k).cloned().or_else(|| std::env::var(k).ok())) {
        rb = rb.bearer_auth(key);
    }
    let v: Value = rb.send().and_then(|r| r.json()).map_err(|e| format!("consult model {alias} unavailable: {e}"))?;
    let answer = v["choices"][0]["message"]["content"].as_str().filter(|s| !s.trim().is_empty()).ok_or(format!("consult model {alias}: empty answer"))?.trim().to_string();
    let u = &v["usage"];
    let (tin, tout) = (u["prompt_tokens"].as_u64().unwrap_or(tin_est), u["completion_tokens"].as_u64().unwrap_or(0));
    let cached = u["prompt_tokens_details"]["cached_tokens"].as_u64().or(u["prompt_cache_hit_tokens"].as_u64()).unwrap_or(0).min(tin);
    let cost = ((tin - cached) as f64 * m.price_in + cached as f64 * m.price_cached + tout as f64 * m.price_out) / 1e6;
    // keep it in work/ (committed with the next checkpoint): the CEO can audit every consultation
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string();
    let rel = format!("consults/{stamp}.md");
    let _ = std::fs::create_dir_all(work.join("consults"));
    let _ = std::fs::write(
        work.join(&rel),
        format!("# Consultation {stamp}\nagent: {agent} · session: {sid} · model: {alias} · tokens in {tin} / out {tout} · ${cost:.4}\nfiles: {}{}\n\n## Question\n{q}\n\n## Answer\n{answer}\n", if files.is_empty() { "-".into() } else { files.join(", ") }, if images.is_empty() { String::new() } else { format!("\nimages: {}", images.join(", ")) }),
    );
    let (n, _) = {
        let c = app.db.lock().unwrap();
        let _ = c.execute(
            "INSERT INTO budget_ledger(ts,session_id,project_id,agent_id,model,tokens_in,tokens_cached,tokens_out,cost_usd) VALUES(?,?,?,?,?,?,?,?,?)",
            params![now(), sid, project, agent, alias, tin, cached, tout, cost],
        );
        let _ = c.execute("UPDATE sessions SET cost_usd=cost_usd+? WHERE id=?", params![cost, sid]);
        db::event(&c, "agent.consulted", Some(project), Some(agent), None, json!({"session": sid, "model": alias, "cost": cost, "tokens_in": tin, "tokens_out": tout, "question": clip(q, 300), "file": rel}));
        today(&c, &cfg, agent)
    };
    Ok(format!("{}\n\n(consultation saved: {rel} · {n}/{} today · ${cost:.4})", clip(&answer, 8000), k.max_per_day))
}

/// Standard base64 (no extra dependency for one use).
fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= ch.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn b64_matches_rfc4648() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(super::b64(i.as_bytes()), o);
        }
    }
}
