//! Asynchronous concertations (§12): each participant posts ONE position (≤ 500 tokens) in a `thread` session;
//! when all have posted or the deadline passed, a synthesizer session proposes directives and tasks
//! → CEO decision "apply" (applied by default after 12 h), or applied at once when the thread is `auto`.
use crate::config::{Config, Policy};
use crate::db::{self, now};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const POST_MAX: usize = 1600; // ≈ 500 tokens
const SYNTH_MAX: usize = 1300; // ≈ 400 tokens

fn deadline(h: f64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds((h.clamp(0.0003, 24.0 * 7.0) * 3600.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// `project` None = global thread (held by the system project).
pub fn open(c: &Connection, cfg: &Config, by: &str, project: Option<&str>, question: &str, participants: &[String], deadline_h: f64, auto: bool) -> Result<i64, String> {
    let q = question.trim();
    if q.is_empty() || q.chars().count() > 1000 {
        return Err("question: 1..1000 chars".into());
    }
    if participants.is_empty() || participants.len() > 6 {
        return Err("participants: 1..6 agents".into());
    }
    let mut parts = vec![];
    for a in participants {
        let id = if a.contains('.') { a.clone() } else { format!("{}.{a}", project.unwrap_or(crate::ui::SYSTEM)) };
        let p: String = c.query_row("SELECT project_id FROM agents WHERE id=? AND status='active'", [&id], |r| r.get(0)).map_err(|_| format!("unknown or inactive agent {id}"))?;
        if let Some(pr) = project {
            if p != pr {
                return Err(format!("{id} is not in project {pr} (open a global thread for cross-project questions)"));
            }
        }
        parts.push((id, p));
    }
    let home = project.unwrap_or(crate::ui::SYSTEM);
    c.execute(
        "INSERT INTO threads(project_id,question,participants,deadline,status,created_by,auto,created_at) VALUES(?,?,?,?,'open',?,?,?)",
        params![home, q, json!(parts.iter().map(|x| &x.0).collect::<Vec<_>>()).to_string(), deadline(deadline_h), by, auto as i64, now()],
    )
    .map_err(|e| e.to_string())?;
    let id = c.last_insert_rowid();
    for (a, p) in &parts {
        let sid = crate::triggers::enqueue(c, cfg, p, a, "thread", None, None);
        let _ = c.execute("UPDATE sessions SET thread_id=?, route='executor' WHERE id=?", params![id, sid]);
    }
    db::event(c, "thread.opened", Some(home), None, None, json!({"thread": id, "participants": parts.len()}));
    Ok(id)
}

pub fn post(c: &Connection, thread: i64, agent: &str, session: &str, body: &str) -> Result<String, String> {
    let (st, parts): (String, String) = c.query_row("SELECT status,participants FROM threads WHERE id=?", [thread], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| format!("thread #{thread} not found"))?;
    if st != "open" {
        return Err(format!("thread #{thread} is {st}"));
    }
    let tid: Option<i64> = c.query_row("SELECT thread_id FROM sessions WHERE id=?", [session], |r| r.get(0)).ok().flatten();
    if tid != Some(thread) || !serde_json::from_str::<Vec<String>>(&parts).unwrap_or_default().iter().any(|p| p == agent) {
        return Err(format!("this session is not a participant of thread #{thread}"));
    }
    if c.query_row("SELECT 1 FROM thread_posts WHERE thread_id=? AND agent_id=?", params![thread, agent], |_| Ok(())).is_ok() {
        return Err("you already posted your position in this thread (one post per participant)".into());
    }
    let n = body.trim().chars().count();
    if n == 0 || n > POST_MAX {
        return Err(format!("position: 1..{POST_MAX} chars (≈ 500 tokens), got {n}"));
    }
    c.execute("INSERT INTO thread_posts(thread_id,agent_id,session_id,body,ts) VALUES(?,?,?,?,?)", params![thread, agent, session, body.trim(), now()]).map_err(|e| e.to_string())?;
    Ok(format!("position posted to thread #{thread}"))
}

/// Kernel tick: close the posting phase and drive the synthesizer (2 attempts max).
pub fn scan(c: &Connection, cfg: &Config) {
    let rows: Vec<(i64, String, String, String, String)> = c
        .prepare("SELECT id,project_id,participants,COALESCE(deadline,''),status FROM threads WHERE status IN('open','synthesizing')")
        .and_then(|mut s| Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.flatten().collect()))
        .unwrap_or_default();
    for (id, p, parts, dl, st) in rows {
        let n: usize = serde_json::from_str::<Vec<String>>(&parts).map(|v| v.len()).unwrap_or(0);
        let posted: i64 = c.query_row("SELECT COUNT(*) FROM thread_posts WHERE thread_id=?", [id], |r| r.get(0)).unwrap_or(0);
        let busy = |role: &str| c.query_row("SELECT 1 FROM sessions WHERE thread_id=? AND role=? AND status IN('queued','running')", params![id, role], |_| Ok(())).is_ok();
        if st == "open" {
            let late = !dl.is_empty() && dl <= now();
            if posted as usize >= n || (late && !busy("thread")) {
                let _ = c.execute("UPDATE threads SET status='synthesizing' WHERE id=?", [id]);
                synth(c, cfg, id, &p);
            }
        } else if !busy("synthesizer") {
            let tries: i64 = c.query_row("SELECT COUNT(*) FROM sessions WHERE thread_id=? AND role='synthesizer'", [id], |r| r.get(0)).unwrap_or(0);
            if tries >= 2 {
                let _ = c.execute("UPDATE threads SET status='closed', synthesis=? WHERE id=?", params![json!({"synthesis": "(échec : aucune synthèse valide après 2 sessions)"}).to_string(), id]);
            } else {
                synth(c, cfg, id, &p);
            }
        }
    }
}

fn synth(c: &Connection, cfg: &Config, id: i64, p: &str) {
    let agent = if p == crate::ui::SYSTEM { "hq.cos".to_string() } else { format!("{p}.planner") };
    if c.query_row("SELECT 1 FROM agents WHERE id=?", [&agent], |_| Ok(())).is_err() {
        let _ = c.execute("UPDATE threads SET status='closed', synthesis=? WHERE id=?", params![json!({"synthesis": format!("(pas d'agent {agent} pour synthétiser)")}).to_string(), id]);
        return;
    }
    let route = if Policy::load(cfg, p).routing.contains_key("synthesizer") { "synthesizer" } else { "planner" };
    let sid = crate::triggers::enqueue(c, cfg, p, &agent, "synthesizer", None, None);
    let _ = c.execute("UPDATE sessions SET thread_id=?, route=? WHERE id=?", params![id, route, sid]);
}

fn strs(v: &Value, max: usize, each: usize, what: &str) -> Result<Vec<String>, String> {
    let a: Vec<String> = v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
    if a.len() > max || a.iter().any(|s| s.chars().count() > each) {
        return Err(format!("{what}: max {max} items of ≤ {each} chars"));
    }
    Ok(a)
}

/// Synthesizer output: {"synthesis": "..", "disagreements": [..], "directives": [{"to": "<agent|project>", "body": ".."}],
/// "tasks": [{"title","goal","dod","project"?,"agent"?}]}.
pub fn synthesize(c: &Connection, thread: i64, session: &str, agent: &str, v: &Value) -> Result<String, String> {
    let (st, p, auto, q): (String, String, i64, String) = c.query_row("SELECT status,project_id,auto,question FROM threads WHERE id=?", [thread], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(|_| format!("thread #{thread} not found"))?;
    let tid: Option<i64> = c.query_row("SELECT thread_id FROM sessions WHERE id=?", [session], |r| r.get(0)).ok().flatten();
    if st != "synthesizing" || tid != Some(thread) {
        return Err(format!("thread #{thread} is {st} / not this session's thread"));
    }
    let syn = v["synthesis"].as_str().unwrap_or("").trim().to_string();
    if syn.is_empty() || syn.chars().count() > SYNTH_MAX {
        return Err(format!("synthesis: 1..{SYNTH_MAX} chars (≈ 400 tokens)"));
    }
    let dis = strs(&v["disagreements"], 5, 300, "disagreements")?;
    let mut dirs = vec![];
    for d in v["directives"].as_array().cloned().unwrap_or_default().iter().take(6) {
        let (to, body) = (d["to"].as_str().unwrap_or("").trim().to_string(), d["body"].as_str().unwrap_or("").trim().to_string());
        let ok_to = c.query_row("SELECT 1 FROM agents WHERE id=?1 UNION SELECT 1 FROM projects WHERE id=?1", [&to], |_| Ok(())).is_ok();
        if !ok_to || body.is_empty() || body.chars().count() > 400 {
            return Err(format!("directive to {to:?}: `to` = existing agent id or project, body 1..400 chars"));
        }
        dirs.push(json!({"to": to, "body": body}));
    }
    let mut tasks = vec![];
    for t in v["tasks"].as_array().cloned().unwrap_or_default().iter().take(6) {
        let tp = t["project"].as_str().unwrap_or(&p).to_string();
        let f = |k: &str| t[k].as_str().unwrap_or("").trim().to_string();
        if f("title").is_empty() || f("goal").is_empty() || f("dod").is_empty() || c.query_row("SELECT 1 FROM projects WHERE id=?", [&tp], |_| Ok(())).is_err() {
            return Err("task: title, goal, dod required; project must exist".into());
        }
        tasks.push(json!({"project": tp, "title": f("title"), "goal": f("goal"), "dod": f("dod"), "agent": t["agent"]}));
    }
    if dirs.len() > 5 || tasks.len() > 5 {
        return Err("max 5 directives and 5 tasks".into());
    }
    let s = json!({"synthesis": syn, "disagreements": dis, "directives": dirs, "tasks": tasks, "by": agent});
    c.execute("UPDATE threads SET status='closed', synthesis=? WHERE id=?", params![s.to_string(), thread]).map_err(|e| e.to_string())?;
    db::event(c, "thread.synthesized", Some(&p), Some(agent), None, json!({"thread": thread}));
    if dirs.is_empty() && tasks.is_empty() {
        return Ok(format!("thread #{thread} closed (no proposal)"));
    }
    if auto == 1 {
        return Ok(format!("thread #{thread} closed; auto: {}", apply(c, thread)));
    }
    let ask = json!({"question": format!("Thread #{thread} « {} » : appliquer {} directive(s) et {} tâche(s) proposées ?", q.chars().take(120).collect::<String>(), dirs.len(), tasks.len()),
                     "options": ["apply", "reject"], "recommendation": "apply", "default": "apply", "deadline_h": 12});
    let d = crate::handoff::insert_ask(c, &p, agent, None, &ask, "proposal", Some(json!({"action": "thread_apply", "thread": thread})));
    Ok(format!("thread #{thread} closed; CEO decision #{d} (apply by default in 12 h)"))
}

/// Apply the proposals of a synthesized thread: binding directives + tasks (ready for the project's first executor).
pub fn apply(c: &Connection, thread: i64) -> String {
    let s: Value = c.query_row("SELECT synthesis FROM threads WHERE id=?", [thread], |r| r.get::<_, Option<String>>(0)).ok().flatten().and_then(|x| serde_json::from_str(&x).ok()).unwrap_or_default();
    let (mut nd, mut nt) = (0, 0);
    for d in s["directives"].as_array().cloned().unwrap_or_default() {
        let to = d["to"].as_str().unwrap_or("");
        let (proj, agent) = match to.split_once('.') { Some((p, _)) => (p.to_string(), Some(to.to_string())), None => (to.to_string(), None) };
        if c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body,binding) VALUES(?,'ceo',?,?,?,'directive',?,1)", params![now(), format!("thread#{thread}"), proj, agent, d["body"].as_str()]).is_ok() {
            nd += 1;
        }
    }
    for t in s["tasks"].as_array().cloned().unwrap_or_default() {
        let p = t["project"].as_str().unwrap_or("");
        let agent: Option<String> = t["agent"].as_str().map(|a| if a.contains('.') { a.to_string() } else { format!("{p}.{a}") }).or_else(|| {
            c.query_row(&format!("SELECT id FROM agents WHERE project_id=? AND status='active' AND name NOT IN {} ORDER BY id LIMIT 1", crate::triggers::ROLE_SQL), [p], |r| r.get(0)).optional().ok().flatten()
        });
        let status = if agent.is_some() { "ready" } else { "draft" };
        if c.execute("INSERT INTO tasks(project_id,agent_id,title,goal,dod,priority,status,created_by,created_at,updated_at) VALUES(?,?,?,?,?,3,?,?,?,?)", params![p, agent, t["title"].as_str(), t["goal"].as_str(), t["dod"].as_str(), status, format!("thread#{thread}"), now(), now()]).is_ok() {
            nt += 1;
            db::event(c, "task.ready", Some(p), agent.as_deref(), Some(c.last_insert_rowid()), json!({"thread": thread}));
        }
    }
    format!("{nd} directive(s), {nt} task(s) applied")
}

/// Brief block: the question (participants) or the question + all positions (synthesizer).
pub fn brief_block(c: &Connection, thread: i64, synth: bool) -> String {
    let Ok((q, dl, parts)) = c.query_row("SELECT question,COALESCE(deadline,''),participants FROM threads WHERE id=?", [thread], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) else { return "(thread not found)".into() };
    let mut t = format!("Thread #{thread} — question:\n{q}\nParticipants: {} · deadline {dl}\n", serde_json::from_str::<Vec<String>>(&parts).unwrap_or_default().join(", "));
    if synth {
        t.push_str("\nPositions:\n");
        for p in db::query_json(c, "SELECT agent_id,body FROM thread_posts WHERE thread_id=? ORDER BY id", [thread]).unwrap_or_default() {
            t.push_str(&format!("--- {}\n{}\n", p["agent_id"].as_str().unwrap_or(""), p["body"].as_str().unwrap_or("")));
        }
    } else {
        t.push_str("\nPost ONE position (≤ 500 tokens): your view from your specialty, evidence, risks, and what you propose. No other action.\n");
    }
    t
}

pub fn list(c: &Connection, project: Option<&str>, id: Option<i64>) -> Value {
    let rows = db::query_json(c, "SELECT * FROM threads WHERE (?1 IS NULL OR project_id=?1) AND (?2 IS NULL OR id=?2) ORDER BY id DESC LIMIT 30", params![project, id]).unwrap_or_default();
    let mut out = vec![];
    for mut r in rows {
        r["posts"] = json!(db::query_json(c, "SELECT agent_id,body,ts FROM thread_posts WHERE thread_id=? ORDER BY id", [r["id"].as_i64()]).unwrap_or_default());
        r["synthesis"] = r["synthesis"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null);
        out.push(r);
    }
    let text = out.iter().map(|r| format!("#{} [{}] {} — {} ({} posts){}\n", r["id"], r["project_id"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""), r["question"].as_str().unwrap_or(""), r["posts"].as_array().map_or(0, |a| a.len()), r["synthesis"]["synthesis"].as_str().map(|s| format!("\n   synthèse: {s}")).unwrap_or_default())).collect::<String>();
    json!({"text": if text.is_empty() { "(no thread)".into() } else { text }, "threads": out})
}
