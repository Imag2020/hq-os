//! Emergent organisation (C1, docs/COGNITIVE.md): a mission agent creates sub-agents (`hq agent spawn`) with a
//! delegation contract; the kernel bounds depth, number, daily sessions and duplicates, never grants more than the
//! parent has, and delivers the sub-agent's result to its requester. Shared capabilities (`hq cap`): reusable
//! artefacts published by agents with provenance, version and validation status.
use crate::app::App;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

/// Depth of an agent in its delegation tree (root = 0).
pub fn depth(c: &Connection, agent: &str) -> i64 {
    let mut d = 0;
    let mut cur = agent.to_string();
    while let Ok(Some(p)) = c.query_row("SELECT parent_id FROM agents WHERE id=?", [&cur], |r| r.get::<_, Option<String>>(0)) {
        d += 1;
        cur = p;
        if d > 20 {
            break;
        }
    }
    d
}

/// True if `agent` is a (transitive) sub-agent of `ancestor`.
pub fn is_descendant(c: &Connection, ancestor: &str, agent: &str) -> bool {
    let mut cur = agent.to_string();
    for _ in 0..20 {
        match c.query_row("SELECT parent_id FROM agents WHERE id=?", [&cur], |r| r.get::<_, Option<String>>(0)) {
            Ok(Some(p)) if p == ancestor => return true,
            Ok(Some(p)) => cur = p,
            _ => return false,
        }
    }
    false
}

fn norm(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).take(120).collect()
}

/// Daily session cap of an agent: the policy's, lowered by its own `max_sessions` (sub-agents).
pub fn max_sessions(c: &Connection, pol: &Policy, agent: &str) -> i64 {
    let own: Option<i64> = c.query_row("SELECT max_sessions FROM agents WHERE id=?", [agent], |r| r.get(0)).ok().flatten();
    own.map_or(pol.core.max_sessions_per_day, |m| m.min(pol.core.max_sessions_per_day))
}

pub struct Spawn<'a> {
    pub name: &'a str,
    pub mission: &'a str,
    pub context: &'a str,
    pub expected: &'a str,
    pub acceptance: &'a str,
    pub temporary: bool,
    pub max_sessions: Option<i64>,
}

pub fn spawn(app: &App, parent: &str, project: &str, a: &Spawn) -> Result<String, String> {
    let cfg = app.cfg();
    let pol = Policy::load(&cfg, project);
    if a.name.is_empty() || a.name.len() > 30 || !a.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') || crate::triggers::ROLES.contains(&a.name) {
        return Err("name: lowercase letters, digits, - _ (≤ 30, not a role name)".into());
    }
    for (k, v, max) in [("mission", a.mission, 1500), ("expected", a.expected, 600), ("acceptance", a.acceptance, 600), ("context", a.context, 1500)] {
        if (k != "context" && v.trim().is_empty()) || v.chars().count() > max {
            return Err(format!("--{k}: {}1..{max} chars", if k == "context" { "0.." } else { "" }));
        }
    }
    let c = app.db.lock().unwrap();
    let d = depth(&c, parent) + 1;
    if d > pol.delegation.max_depth {
        return Err(format!("delegation depth {d} > max {} (policy delegation.max_depth): do it yourself or ask your parent", pol.delegation.max_depth));
    }
    let active: i64 = c.query_row("SELECT COUNT(*) FROM agents WHERE project_id=? AND mode='mission' AND status IN('active','paused')", [project], |r| r.get(0)).unwrap_or(0);
    if active >= pol.delegation.max_agents {
        return Err(format!("{active} mission agents already in this project (policy delegation.max_agents {}): reuse one (hq msg send) or stop one", pol.delegation.max_agents));
    }
    let id = format!("{project}.{}", a.name);
    if c.query_row("SELECT 1 FROM agents WHERE id=?", [&id], |_| Ok(())).is_ok() {
        return Err(format!("agent {id} exists: message it (hq msg send --to {})", a.name));
    }
    // duplicate work / delegation loops: same objective as an active agent of the project (ancestors included)
    let dir = cfg.project_dir(project).join("agents");
    let key = norm(a.mission);
    let others: Vec<String> = c.prepare("SELECT name FROM agents WHERE project_id=? AND mode='mission' AND status!='stopped'").and_then(|mut st| Ok(st.query_map([project], |r| r.get(0))?.flatten().collect())).unwrap_or_default();
    for o in others {
        let spec = std::fs::read_to_string(dir.join(format!("{o}.md"))).unwrap_or_default();
        let obj = spec.lines().find_map(|l| l.strip_prefix("Objective: ")).unwrap_or("");
        if !obj.is_empty() && norm(obj) == key {
            return Err(format!("{project}.{o} already has this objective: message it instead of creating a duplicate"));
        }
    }
    let parent_cap = max_sessions(&c, &pol, parent);
    let cap = a.max_sessions.unwrap_or(parent_cap).clamp(1, parent_cap.max(1));
    let rt: String = c.query_row("SELECT runtime FROM agents WHERE id=?", [parent], |r| r.get(0)).map_err(|e| e.to_string())?;
    let spec = format!(
        "Delegated by {parent} on {} ({}).\nObjective: {}\nContext: {}\nExpected result: {}\nAcceptance criteria: {}\nReport: when the objective is met and verified, hand off with next_session.mode=done: your summary and checkpoint results are sent to {parent} automatically. Questions: hq msg send --to {parent} \"..\". Stay within this objective; the project mission above is the frame.\n",
        now(),
        if a.temporary { "temporary: stopped once done" } else { "persistent" },
        a.mission.trim(),
        if a.context.trim().is_empty() { "-" } else { a.context.trim() },
        a.expected.trim(),
        a.acceptance.trim()
    );
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(format!("{}.md", a.name)), spec).map_err(|e| e.to_string())?;
    c.execute(
        "INSERT INTO agents(id,project_id,name,runtime,status,created_at,mode,parent_id,max_sessions,temporary) VALUES(?,?,?,?,'active',?,'mission',?,?,?)",
        params![id, project, a.name, rt, now(), parent, cap, a.temporary as i64],
    )
    .map_err(|e| e.to_string())?;
    db::event(&c, "agent.spawned", Some(project), Some(&id), None, json!({"parent": parent, "depth": d, "temporary": a.temporary, "max_sessions": cap}));
    db::audit(&c, parent, "agent.spawn", &id);
    Ok(format!("{id} created (depth {d}, ≤ {cap} sessions/day{}); it starts now. Its result comes back to you as a message (you are woken). You stay responsible for integrating and verifying it.", if a.temporary { ", temporary" } else { "" }))
}

/// A sub-agent declared its objective done: its result goes to the requester (message → wakes it, steered if
/// running); a temporary sub-agent is then stopped.
pub fn deliver_done(c: &Connection, agent: &str, h: &Value) -> Option<String> {
    let (parent, project, temporary): (Option<String>, String, i64) = c.query_row("SELECT parent_id,project_id,temporary FROM agents WHERE id=?", [agent], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()?;
    let parent = parent?;
    let mut body = format!("Delegated result from {agent} ({}): {}", h["outcome"].as_str().unwrap_or("?"), h["summary"].as_str().unwrap_or(""));
    if let Some(rs) = h["continuation"]["results"].as_array() {
        for r in rs.iter().take(6) {
            body.push_str(&format!("\n- {} — evidence: {}", r["claim"].as_str().unwrap_or(""), r["evidence"].as_str().unwrap_or("")));
        }
    }
    let body: String = body.chars().take(2000).collect();
    let _ = c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'agent',?,?,?,'message',?)", params![now(), agent, project, parent, body]);
    db::event(c, "msg.to", Some(&project), Some(&parent), None, json!({"message": c.last_insert_rowid(), "from": agent, "delegated_result": true}));
    if temporary == 1 {
        let _ = c.execute("UPDATE agents SET status='stopped', pause_reason='temporary sub-agent: objective done' WHERE id=?", [agent]);
    }
    Some(parent)
}

/// Brief block of a requester: its sub-agents and their state.
pub fn team_block(c: &Connection, agent: &str) -> String {
    db::query_json(
        c,
        "SELECT a.id,a.status,COALESCE(a.next_mode,'-') nm,(SELECT json_extract(h.json,'$.summary') FROM sessions s JOIN handoffs h ON h.session_id=s.id WHERE s.agent_id=a.id ORDER BY s.ended_at DESC LIMIT 1) last FROM agents a WHERE a.parent_id=? ORDER BY a.created_at LIMIT 8",
        [agent],
    )
    .unwrap_or_default()
    .iter()
    .map(|r| format!("- {} [{}, next: {}] last: {}", r["id"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""), r["nm"].as_str().unwrap_or(""), r["last"].as_str().unwrap_or("(no session yet)")))
    .collect::<Vec<_>>()
    .join("\n")
}

// ---------- shared capabilities ----------

fn shared(cfg: &Config) -> std::path::PathBuf {
    cfg.paths.root.join("shared/caps")
}

fn copy_rec(from: &std::path::Path, to: &std::path::Path, budget: &mut u64) -> std::io::Result<()> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)?.flatten() {
            let n = e.file_name();
            if n == ".git" || n == "__pycache__" || n == "node_modules" {
                continue;
            }
            copy_rec(&e.path(), &to.join(n), budget)?;
        }
        Ok(())
    } else {
        let len = from.metadata()?.len();
        if len > *budget {
            return Err(std::io::Error::other("capability larger than 5 MB: publish code, not data"));
        }
        *budget -= len;
        std::fs::copy(from, to).map(|_| ())
    }
}

/// Copy work/<path> into shared/caps/<name>/v<k>/ (immutable version) and register it (draft until the CEO validates).
pub fn publish(app: &App, project: &str, agent: &str, sid: Option<&str>, name: &str, path: &str, summary: &str, usage: &str) -> Result<String, String> {
    let cfg = app.cfg();
    if name.is_empty() || name.len() > 40 || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') {
        return Err("name: lowercase letters, digits, - _ (≤ 40)".into());
    }
    if summary.trim().is_empty() || summary.chars().count() > 300 || usage.trim().is_empty() || usage.chars().count() > 600 {
        return Err("--summary (≤ 300 chars) and --usage (≤ 600 chars: how to call it) are required".into());
    }
    let work = cfg.project_dir(project).join("work");
    let src = std::fs::canonicalize(work.join(path)).map_err(|e| format!("{path}: {e}"))?;
    if !src.starts_with(std::fs::canonicalize(&work).map_err(|e| e.to_string())?) {
        return Err("path must be inside work/".into());
    }
    let c = app.db.lock().unwrap();
    let v: i64 = c.query_row("SELECT COALESCE(MAX(version),0)+1 FROM capabilities WHERE name=?", [name], |r| r.get(0)).unwrap_or(1);
    let dst = shared(&cfg).join(name).join(format!("v{v}"));
    let target = dst.join(src.file_name().unwrap_or_default());
    let mut budget = 5 * 1024 * 1024;
    std::fs::create_dir_all(&dst).and_then(|_| copy_rec(&src, &target, &mut budget)).map_err(|e| {
        let _ = std::fs::remove_dir_all(&dst);
        e.to_string()
    })?;
    std::fs::write(dst.join("CAPABILITY.md"), format!("# {name} v{v}\n{summary}\n\nUsage: {usage}\n\nProvenance: {agent} (project {project}, session {}) from work/{path}, {}\n", sid.unwrap_or("-"), now())).map_err(|e| e.to_string())?;
    c.execute(
        "INSERT INTO capabilities(name,version,project_id,agent_id,session_id,path,summary,usage,status,created_at) VALUES(?,?,?,?,?,?,?,?,'draft',?)",
        params![name, v, project, agent, sid, target.display().to_string(), summary, usage, now()],
    )
    .map_err(|e| e.to_string())?;
    db::event(&c, "cap.published", Some(project), Some(agent), None, json!({"name": name, "version": v}));
    Ok(format!("capability {name} v{v} published (draft) at {}", target.display()))
}

pub fn render(r: &Value) -> String {
    format!(
        "{} v{} [{}] — {}\n  path: {}\n  usage: {}\n  from: {} ({})",
        r["name"].as_str().unwrap_or(""), r["version"], r["status"].as_str().unwrap_or(""), r["summary"].as_str().unwrap_or(""),
        r["path"].as_str().unwrap_or(""), r["usage"].as_str().unwrap_or(""), r["agent_id"].as_str().unwrap_or(""), r["created_at"].as_str().unwrap_or("")
    )
}

/// Latest version of each capability matching any word of `q` (name, summary, usage); validated ones first.
pub fn search(c: &Connection, q: &str, k: usize) -> Vec<Value> {
    let words: Vec<String> = q.split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() >= 3).map(|w| w.to_lowercase()).take(12).collect();
    let all = db::query_json(c, "SELECT * FROM capabilities c WHERE status!='deprecated' AND version=(SELECT MAX(version) FROM capabilities d WHERE d.name=c.name) ORDER BY CASE status WHEN 'validated' THEN 0 ELSE 1 END, id DESC LIMIT 500", []).unwrap_or_default();
    let mut scored: Vec<(usize, Value)> = all
        .into_iter()
        .map(|r| {
            let hay = format!("{} {} {}", r["name"].as_str().unwrap_or(""), r["summary"].as_str().unwrap_or(""), r["usage"].as_str().unwrap_or("")).to_lowercase();
            (words.iter().filter(|w| hay.contains(w.as_str())).count(), r)
        })
        .filter(|(s, _)| *s > 0 || words.is_empty())
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().take(k).map(|x| x.1).collect()
}

pub fn validate(c: &Connection, name: &str, version: Option<i64>, status: &str) -> Result<String, String> {
    let v = match version {
        Some(v) => v,
        None => c.query_row("SELECT MAX(version) FROM capabilities WHERE name=?", [name], |r| r.get::<_, Option<i64>>(0)).optional().ok().flatten().flatten().ok_or(format!("unknown capability {name}"))?,
    };
    if c.execute("UPDATE capabilities SET status=? WHERE name=? AND version=?", params![status, name, v]).map_err(|e| e.to_string())? == 0 {
        return Err(format!("unknown capability {name} v{v}"));
    }
    db::audit(c, "ceo", "cap.status", &format!("{name} v{v} {status}"));
    Ok(format!("{name} v{v} → {status}"))
}
