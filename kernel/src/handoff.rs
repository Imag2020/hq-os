//! Handoff contract (§9): template, validation (schema + size), application by the kernel.
use crate::app::est_tokens;
use crate::config::Config;
use crate::db::{self, now};
use crate::knowledge;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub fn template(task: Option<i64>) -> Value {
    json!({
        "task_id": task,
        "outcome": "done | partial | blocked | failed",
        "summary": "≤ 600 chars, factual: what was done, what is true now",
        "evidence": [{"type": "file|command|acceptance|url", "ref": "path or command", "note": "what it proves"}],
        "next": [],
        "blockers": [],
        "learned": [],
        "state_updates": {},
        "used_knowledge": [],
        "acked_directives": [],
        "messages": [],
        "ask_ceo": null
    })
}

const FIELDS: &[&str] = &["task_id", "outcome", "summary", "evidence", "next", "blockers", "learned", "state_updates", "used_knowledge", "acked_directives", "messages", "ask_ceo", "continuation", "next_session"];

/// Template for a role: core sessions (mission agents) also hand over their continuation and say when to run next.
pub fn template_for(task: Option<i64>, role: &str) -> Value {
    let mut t = template(task);
    if role == crate::cognitive::ROLE {
        t["outcome"] = json!("done (mission criteria met, proven) | partial (progress, more to do) | blocked | failed");
        t["continuation"] = crate::cognitive::checkpoint_template();
        t["next_session"] = json!({"mode": "continue | wait | done", "wait_min": null});
    }
    t
}

pub struct Sess<'a> {
    pub id: &'a str,
    pub role: &'a str,
    pub project: &'a str,
    pub agent_id: &'a str,
    pub agent_name: &'a str,
    pub task: Option<i64>,
}

fn strs(v: &Value, key: &str, max_items: usize, max_len: usize, errs: &mut Vec<String>) {
    match &v[key] {
        Value::Null => {}
        Value::Array(a) => {
            if a.len() > max_items {
                errs.push(format!("{key}: max {max_items} items (got {})", a.len()));
            }
            for (i, x) in a.iter().enumerate() {
                match x.as_str() {
                    Some(s) if s.chars().count() <= max_len => {}
                    Some(s) => errs.push(format!("{key}[{i}]: max {max_len} chars (got {})", s.chars().count())),
                    None => errs.push(format!("{key}[{i}]: must be a string")),
                }
            }
        }
        _ => errs.push(format!("{key}: must be an array of strings")),
    }
}

/// Returns the normalised handoff or the precise list of reasons for rejection.
/// Small models write ids as they read them in the brief ("D194", "K100", "194"): accept those for
/// `acked_directives` and `used_knowledge[].id` instead of rejecting a finished session's handoff.
fn normalize_ids(v: &mut Value) {
    if !v.is_object() {
        return; // rejected by validate; indexing it mutably would panic
    }
    fn num(x: &Value) -> Option<i64> {
        x.as_i64().or_else(|| x.as_str().and_then(|s| s.trim().trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '#').parse().ok()))
    }
    if let Some(a) = v["acked_directives"].as_array_mut() {
        for x in a.iter_mut() {
            if let Some(n) = num(x) {
                *x = Value::from(n);
            }
        }
    }
    if let Some(a) = v["used_knowledge"].as_array_mut() {
        for u in a.iter_mut() {
            if let Some(n) = num(&u["id"]) {
                u["id"] = Value::from(n);
            }
        }
    }
}

/// Repair a submitted handoff (lengths, item counts, unknown fields, missing next_session) instead of rejecting it.
/// What cannot be repaired (no summary, invalid outcome, done without evidence, bad ids) is still rejected.
pub fn repair(v: &mut Value, role: &str, cfg: &Config) -> Vec<String> {
    use crate::cognitive::clip;
    let mut n = vec![];
    let Some(o) = v.as_object_mut() else { return n };
    o.retain(|k, _| {
        let keep = FIELDS.contains(&k.as_str());
        if !keep {
            n.push(format!("unknown field {k} dropped"));
        }
        keep
    });
    let cut = |x: &mut Value, max: usize, what: &str, n: &mut Vec<String>| {
        if let Some(s) = x.as_str().filter(|s| s.chars().count() > max) {
            *x = json!(clip(s, max));
            n.push(format!("{what} cut to {max} chars"));
        }
    };
    // `x["key"] = …` panics on anything but an object: drop the other items first
    let objects = |a: &mut Vec<Value>, what: &str, n: &mut Vec<String>| {
        let before = a.len();
        a.retain(|x| x.is_object());
        if a.len() < before {
            n.push(format!("{what}: {} malformed item(s) dropped", before - a.len()));
        }
    };
    if let Some(x) = o.get_mut("summary") {
        cut(x, 600, "summary", &mut n);
    }
    if let Some(Value::Array(a)) = o.get_mut("evidence") {
        a.retain(|x| x["ref"].as_str().map_or(false, |r| !r.trim().is_empty() && r != "path or command")); // template placeholders
        a.truncate(10);
        for x in a.iter_mut() {
            if !["file", "command", "acceptance", "url"].contains(&x["type"].as_str().unwrap_or("")) {
                let r = x["ref"].as_str().unwrap_or("");
                x["type"] = json!(if r.starts_with("http") { "url" } else if r.contains(' ') { "command" } else { "file" });
            }
            cut(&mut x["ref"], 300, "evidence ref", &mut n);
            cut(&mut x["note"], 300, "evidence note", &mut n);
        }
    }
    for (k, mi) in [("next", 3), ("blockers", 5)] {
        if let Some(Value::Array(a)) = o.get_mut(k) {
            a.truncate(mi);
            for x in a.iter_mut() {
                cut(x, 300, k, &mut n);
            }
        }
    }
    if let Some(Value::Array(a)) = o.get_mut("learned") {
        // small models write lessons as plain strings: keep them as lessons
        for l in a.iter_mut() {
            if let Some(s) = l.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                *l = json!({"kind": "lesson", "title": clip(s, 160), "body": clip(s, 500)});
                n.push("learned: plain text turned into a lesson".into());
            }
        }
        objects(a, "learned", &mut n);
        for l in a.iter_mut() {
            if !["lesson", "error", "fact", "expertise", "idea"].contains(&l["kind"].as_str().unwrap_or("")) {
                l["kind"] = json!("lesson");
            }
            cut(&mut l["title"], 160, "learned title", &mut n);
            cut(&mut l["body"], 500, "learned body", &mut n);
        }
    }
    if let Some(Value::Array(a)) = o.get_mut("used_knowledge") {
        objects(a, "used_knowledge", &mut n); // "K9" alone does not say whether it helped
    }
    if let Some(Value::Array(a)) = o.get_mut("messages") {
        objects(a, "messages", &mut n);
        a.truncate(5);
        for m in a.iter_mut() {
            cut(&mut m["body"], 400, "message body", &mut n);
        }
    }
    if role == crate::cognitive::ROLE {
        if let Some(ck) = o.get_mut("continuation") {
            n.extend(crate::cognitive::repair_checkpoint(ck, crate::cognitive::checkpoint_max_tokens(cfg)).into_iter().map(|x| format!("continuation: {x}")));
        }
        let ns = o.entry("next_session").or_insert(json!({"mode": "continue"}));
        if !ns.is_object() || !["continue", "wait", "done"].contains(&ns["mode"].as_str().unwrap_or("")) {
            *ns = json!({"mode": "continue", "wait_min": null});
            n.push("next_session set to continue".into());
        }
        if !ns["wait_min"].is_null() && !ns["wait_min"].as_f64().map_or(false, |w| (1.0..=10080.0).contains(&w)) {
            ns["wait_min"] = Value::Null;
        }
    }
    n.dedup();
    n
}

pub fn validate(c: &Connection, cfg: &Config, s: &Sess, text: &str) -> Result<Value, Vec<String>> {
    let mut e = vec![];
    let mut v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(x) => return Err(vec![format!("invalid JSON: {x}")]),
    };
    normalize_ids(&mut v);
    let Some(obj) = v.as_object() else { return Err(vec!["handoff must be a JSON object".into()]) };
    // the continuation of a mission agent is bounded on its own (checkpoint_max_tokens): not counted here
    let tokens = if s.role == crate::cognitive::ROLE { let mut w = v.clone(); w["continuation"] = Value::Null; est_tokens(&w.to_string()) } else { est_tokens(text) };
    if tokens > cfg.context.handoff_max_tokens {
        e.push(format!("handoff too large: {tokens} tokens > {} max — shorten summary/evidence/learned", cfg.context.handoff_max_tokens));
    }
    for k in obj.keys() {
        if !FIELDS.contains(&k.as_str()) {
            e.push(format!("unknown field '{k}'"));
        }
    }
    if v["task_id"].as_i64() != s.task {
        e.push(format!("task_id must be {}", s.task.map(|t| t.to_string()).unwrap_or("null".into())));
    }
    if s.role == crate::cognitive::ROLE {
        match crate::cognitive::validate_checkpoint(&v["continuation"], crate::cognitive::checkpoint_max_tokens(cfg)) {
            Ok(_) => {}
            Err(x) => e.extend(x.into_iter().map(|m| format!("continuation: {m}"))),
        }
        let ns = &v["next_session"];
        if !["continue", "wait", "done"].contains(&ns["mode"].as_str().unwrap_or("")) {
            e.push("next_session.mode: continue | wait | done".into());
        }
        if !ns["wait_min"].is_null() && !ns["wait_min"].as_f64().map_or(false, |w| (1.0..=10080.0).contains(&w)) {
            e.push("next_session.wait_min: null or minutes 1..10080".into());
        }
    } else if !v["continuation"].is_null() || !v["next_session"].is_null() {
        e.push("continuation/next_session: only for mission agents (role core)".into());
    }
    let outcome = v["outcome"].as_str().unwrap_or("");
    if !["done", "partial", "blocked", "failed"].contains(&outcome) {
        e.push("outcome must be one of: done, partial, blocked, failed".into());
    }
    match v["summary"].as_str() {
        Some(x) if x.trim().is_empty() => e.push("summary is empty".into()),
        Some(x) if x.chars().count() > 600 => e.push(format!("summary: max 600 chars (got {})", x.chars().count())),
        Some(x) if x.contains("≤ 600 chars") => e.push("summary still contains the template text".into()),
        Some(_) => {}
        None => e.push("summary: required string".into()),
    }
    let ev = v["evidence"].as_array().cloned().unwrap_or_default();
    if !v["evidence"].is_array() && !v["evidence"].is_null() {
        e.push("evidence: must be an array".into());
    }
    if ev.len() > 10 {
        e.push("evidence: max 10 items".into());
    }
    for (i, x) in ev.iter().enumerate() {
        if !["file", "command", "acceptance", "url"].contains(&x["type"].as_str().unwrap_or("")) {
            e.push(format!("evidence[{i}].type must be file|command|acceptance|url"));
        }
        let r = x["ref"].as_str().unwrap_or("");
        if r.is_empty() || r.chars().count() > 300 || r == "path or command" {
            e.push(format!("evidence[{i}].ref: required, ≤ 300 chars"));
        }
        if x["note"].as_str().map_or(0, |n| n.chars().count()) > 300 {
            e.push(format!("evidence[{i}].note: max 300 chars"));
        }
    }
    if outcome == "done" && ev.is_empty() {
        e.push("outcome=done requires at least one evidence item (prove, don't claim)".into());
    }
    strs(&v, "next", 3, 300, &mut e);
    strs(&v, "blockers", 5, 300, &mut e);
    if let Some(a) = v["learned"].as_array() {
        for (i, l) in a.iter().enumerate() {
            if !["lesson", "error", "fact", "expertise", "idea"].contains(&l["kind"].as_str().unwrap_or("")) {
                e.push(format!("learned[{i}].kind must be lesson|error|fact|expertise|idea"));
            }
            let t = l["title"].as_str().unwrap_or("");
            if t.is_empty() || t.chars().count() > 160 {
                e.push(format!("learned[{i}].title: required, ≤ 160 chars"));
            }
            let b = l["body"].as_str().unwrap_or("");
            if b.is_empty() || b.chars().count() > 500 {
                e.push(format!("learned[{i}].body: required, ≤ 500 chars"));
            }
        }
    } else if !v["learned"].is_null() {
        e.push("learned: must be an array".into());
    }
    if let Some(m) = v["state_updates"].as_object() {
        let prefix = format!("{}.", s.agent_name);
        for (k, val) in m {
            if !matches!(s.role, "planner" | "gardener") && !k.starts_with(&prefix) {
                e.push(format!("state_updates: role {} may only write keys prefixed '{prefix}' (got '{k}')", s.role));
            }
            if !val.is_string() && !val.is_number() && !val.is_boolean() {
                e.push(format!("state_updates.{k}: value must be a scalar"));
            }
        }
    } else if !v["state_updates"].is_null() {
        e.push("state_updates: must be an object".into());
    }
    if let Some(a) = v["used_knowledge"].as_array() {
        for (i, u) in a.iter().enumerate() {
            if u["id"].as_i64().is_none() || u["helpful"].as_bool().is_none() {
                e.push(format!("used_knowledge[{i}]: {{\"id\": int, \"helpful\": bool}}"));
            }
        }
    }
    if let Some(a) = v["acked_directives"].as_array() {
        for x in a {
            let ok = x.as_i64().map(|id| {
                c.query_row("SELECT 1 FROM messages WHERE id=? AND kind='directive' AND to_project=?", params![id, s.project], |_| Ok(())).is_ok()
            });
            if ok != Some(true) {
                e.push(format!("acked_directives: {x} is not a directive of this project (use the integer id, e.g. 194)"));
            }
        }
    }
    if let Some(a) = v["messages"].as_array() {
        if a.len() > 5 {
            e.push("messages: max 5".into());
        }
        for (i, m) in a.iter().enumerate() {
            if m["to"].as_str().unwrap_or("").is_empty() {
                e.push(format!("messages[{i}].to: required"));
            }
            let b = m["body"].as_str().unwrap_or("");
            if b.is_empty() || b.chars().count() > 400 {
                e.push(format!("messages[{i}].body: required, ≤ 400 chars"));
            }
        }
    }
    if v["ask_ceo"].is_object() {
        check_ask(c, s.project, &v["ask_ceo"], &mut e);
    } else if !v["ask_ceo"].is_null() {
        e.push("ask_ceo: must be an object or null".into());
    }
    if e.is_empty() { Ok(v) } else { Err(e) }
}

pub fn check_ask(c: &Connection, project: &str, q: &Value, e: &mut Vec<String>) {
    let text = q["question"].as_str().unwrap_or("");
    let opts = q["options"].as_array().map(|a| a.iter().filter(|x| x.is_string()).count()).unwrap_or(0);
    if text.is_empty() || text.chars().count() > 500 || opts < 2 {
        e.push("ask_ceo: question (≤ 500 chars) and ≥ 2 string options required".into());
    }
    let pending: i64 = c.query_row("SELECT COUNT(*) FROM decisions WHERE project_id=? AND status='pending' AND asked_by!='kernel'", [project], |r| r.get(0)).unwrap_or(0);
    if pending >= 2 {
        e.push("ask_ceo: already 2 pending decisions for this project — continue without asking".into());
    }
    let norm = |x: &str| x.to_lowercase().chars().filter(|c| c.is_alphanumeric()).take(60).collect::<String>();
    let dup = c
        .prepare("SELECT question FROM decisions WHERE project_id=? AND status='pending'")
        .and_then(|mut st| Ok(st.query_map([project], |r| r.get::<_, String>(0))?.flatten().any(|x| norm(&x) == norm(text))))
        .unwrap_or(false);
    if dup {
        e.push("ask_ceo: a near-identical question is already pending".into());
    }
}

/// Agents never choose `kind`/`payload` (kernel-only: they drive automatic actions on answer).
pub fn insert_ask(c: &Connection, project: &str, asked_by: &str, task: Option<i64>, q: &Value, kind: &str, payload: Option<Value>) -> i64 {
    let hours = q["deadline_h"].as_f64().unwrap_or(24.0).clamp(0.0003, 24.0 * 14.0);
    let deadline = (chrono::Utc::now() + chrono::Duration::seconds((hours * 3600.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let _ = c.execute(
        "INSERT INTO decisions(project_id,asked_by,kind,question,options,recommendation,default_option,payload,deadline,status) VALUES(?,?,?,?,?,?,?,?,?,'pending')",
        params![project, asked_by, kind, q["question"].as_str(), q["options"].to_string(), q["recommendation"].as_str(), q["default"].as_str(), payload.map(|p| p.to_string()), deadline],
    );
    let id = c.last_insert_rowid();
    db::event(c, "human.needed", Some(project), Some(asked_by), task, json!({"decision": id}));
    id
}

pub fn store(c: &Connection, sid: &str, v: &Value) {
    let t = v.to_string();
    let _ = c.execute("INSERT OR REPLACE INTO handoffs(session_id,json,tokens,accepted_at) VALUES(?,?,?,?)", params![sid, t, est_tokens(&t), now()]);
}

fn resolve_agent(c: &Connection, project: &str, to: &str) -> Option<String> {
    if to == "ceo" || to == "cos" {
        return Some(to.into());
    }
    let id = if to.contains('.') { to.to_string() } else { format!("{project}.{to}") };
    c.query_row("SELECT id FROM agents WHERE id=?", [&id], |r| r.get(0)).optional().ok().flatten()
}

/// Apply an accepted (or automatic) handoff. Returns emitted event types.
pub fn apply(c: &Connection, _cfg: &Config, s: &Sess, v: &Value) -> Vec<String> {
    let mut evs = vec![];
    let outcome = v["outcome"].as_str().unwrap_or("failed");
    if let (Some(t), "executor") = (s.task, s.role) {
        let ev = match outcome {
            "done" => {
                // a task cancelled while its session ran stays cancelled
                if c.execute("UPDATE tasks SET status='review', updated_at=? WHERE id=? AND status NOT IN('cancelled','done')", params![now(), t]).unwrap_or(0) > 0 {
                    db::event(c, "task.done", Some(s.project), Some(s.agent_id), Some(t), json!({"session": s.id}));
                }
                "task.done"
            }
            "blocked" => {
                crate::triggers::block_task(c, t, &format!("agent reported blocked (session {})", s.id), 0, false);
                "task.blocked"
            }
            _ => crate::triggers::task_failed(c, t, None),
        };
        evs.push(ev.to_string());
    }
    if s.role == crate::cognitive::ROLE && v["continuation"].is_object() {
        crate::cognitive::save_checkpoint(c, s.agent_id, Some(s.id), &v["continuation"], true);
    }
    if let Some(a) = v["learned"].as_array() {
        for l in a.iter().take(3) {
            let tags = l["tags"].as_array().map(|t| t.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(",")).unwrap_or_default();
            let _ = knowledge::add(c, s.project, s.agent_id, Some(s.id), l["kind"].as_str().unwrap_or("lesson"), l["title"].as_str().unwrap_or(""), l["body"].as_str().unwrap_or(""), &tags);
        }
    }
    if let Some(m) = v["state_updates"].as_object() {
        for (k, val) in m {
            let val = val.as_str().map(|x| x.to_string()).unwrap_or_else(|| val.to_string());
            let _ = c.execute("INSERT OR REPLACE INTO state(project_id,key,value,updated_by,updated_at) VALUES(?,?,?,?,?)", params![s.project, k, val, s.agent_id, now()]);
        }
    }
    if let Some(a) = v["used_knowledge"].as_array() {
        for u in a {
            if let (Some(id), Some(h)) = (u["id"].as_i64(), u["helpful"].as_bool()) {
                knowledge::feedback(c, id, h);
            }
        }
    }
    if let Some(a) = v["acked_directives"].as_array() {
        for id in a.iter().filter_map(|x| x.as_i64()) {
            let _ = c.execute("UPDATE messages SET acked_by_session=?, acked_at=? WHERE id=? AND acked_at IS NULL", params![s.id, now(), id]);
        }
    }
    if let Some(a) = v["messages"].as_array() {
        for m in a {
            let to = m["to"].as_str().unwrap_or("");
            let Some(to_agent) = resolve_agent(c, s.project, to) else { continue };
            let _ = c.execute(
                "INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'agent',?,?,?,'message',?)",
                params![now(), s.agent_id, s.project, to_agent, m["body"].as_str().unwrap_or("")],
            );
            db::event(c, "msg.to", Some(s.project), Some(&to_agent), None, json!({"from": s.agent_id, "message": c.last_insert_rowid()}));
            evs.push("msg.to".into());
        }
    }
    if v["ask_ceo"].is_object() {
        insert_ask(c, s.project, s.agent_id, s.task, &v["ask_ceo"], "question", s.task.map(|t| json!({"task": t})));
    }
    evs
}

#[cfg(test)]
mod tests {
    #[test]
    fn ids_written_like_the_brief_are_accepted() {
        let mut v = serde_json::json!({"acked_directives": ["D194", "195", 196, "x"], "used_knowledge": [{"id": "K100", "helpful": true}, {"id": 7, "helpful": false}]});
        super::normalize_ids(&mut v);
        assert_eq!(v["acked_directives"], serde_json::json!([194, 195, 196, "x"]));
        assert_eq!(v["used_knowledge"][0]["id"], 100);
        assert_eq!(v["used_knowledge"][1]["id"], 7);
    }

    /// 2026-12-01: `learned: ["text"]` panicked under the DB lock and took the whole API down.
    #[test]
    fn repair_survives_items_of_the_wrong_type() {
        let cfg: crate::config::Config = toml::from_str(include_str!("../../deploy/hq.toml.example")).unwrap();
        let mut v = serde_json::json!({"learned": ["use RA/Dec", 3, "", {"kind": "x", "title": "t", "body": "b"}], "messages": ["hi"],
            "used_knowledge": ["K9", {"id": "K7", "helpful": true}], "evidence": ["file.txt"], "next": [1], "next_session": "continue", "continuation": "x"});
        super::repair(&mut v, crate::cognitive::ROLE, &cfg);
        assert_eq!(v["learned"], serde_json::json!([{"kind": "lesson", "title": "use RA/Dec", "body": "use RA/Dec"}, {"kind": "lesson", "title": "t", "body": "b"}]));
        assert_eq!((v["messages"].clone(), v["evidence"].clone()), (serde_json::json!([]), serde_json::json!([])));
        assert_eq!(v["used_knowledge"].as_array().unwrap().len(), 1);
        let mut l = serde_json::json!(["not an object"]);
        super::repair(&mut l, crate::cognitive::ROLE, &cfg);
        super::normalize_ids(&mut l);
    }
}
