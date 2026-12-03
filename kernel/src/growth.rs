//! Always-on growth (docs/PHASE-15.md), agent `<p>.scholar`, never an executor:
//! - study: when nothing is queued and a local slot is free, one project reads up on its domain (sourced notes);
//! - dream: once a night, each project turns the failures and successes of the day into the KPDB (Known Problem DB);
//!   the dream of the system project `hq` then shares what helps several projects.
//! The kernel checks the cited sessions/tasks: an entry without a proven fix stays a draft and says so.
use crate::config::{Config, Growth};
use crate::db::{self, now};
use crate::knowledge;
use crate::triggers::enqueue;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const AGENT: &str = "scholar";
/// KPDB entries or study notes one session may add
const MAX_ADDS: i64 = 8;
/// observations of a problem that wake the planner
const RECUR: i64 = 3;

fn ago_min(m: f64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds((m * 60.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn strings<P: rusqlite::Params>(c: &Connection, sql: &str, p: P) -> Vec<String> {
    c.prepare(sql).and_then(|mut st| Ok(st.query_map(p, |r| r.get(0))?.flatten().collect())).unwrap_or_default()
}

fn count<P: rusqlite::Params>(c: &Connection, sql: &str, p: P) -> i64 {
    c.query_row(sql, p, |r| r.get(0)).unwrap_or(0)
}

fn clip(s: &str, n: usize) -> String {
    crate::cognitive::clip(&s.replace('\n', " "), n)
}

/// The scholar of the project, created on first use (same runtime as its colleagues). None when paused by the CEO.
fn scholar(c: &Connection, project: &str) -> Option<String> {
    let id = format!("{project}.{AGENT}");
    if let Ok(st) = c.query_row("SELECT status FROM agents WHERE id=?", [&id], |r| r.get::<_, String>(0)) {
        return (st == "active").then_some(id);
    }
    let rt: String = c.query_row("SELECT runtime FROM agents WHERE project_id=? ORDER BY created_at LIMIT 1", [project], |r| r.get(0)).ok()?;
    c.execute("INSERT INTO agents(id,project_id,name,runtime,status,created_at) VALUES(?,?,?,?,'active',?)", params![id, project, AGENT, rt, now()]).ok()?;
    Some(id)
}

/// Start (UTC) of the current dream day: today's `dream_at` local time if passed, else yesterday's.
fn dream_slot(g: &Growth, tz: &str) -> Option<String> {
    let tz: chrono_tz::Tz = tz.parse().unwrap_or(chrono_tz::Europe::Paris);
    let t = chrono::NaiveTime::parse_from_str(g.dream_at.trim(), "%H:%M").ok()?; // "off" → no dream
    let n = chrono::Utc::now();
    let day = n.with_timezone(&tz).date_naive();
    [day, day.pred_opt()?].into_iter().filter_map(|d| d.and_time(t).and_local_timezone(tz).earliest()).map(|x| x.with_timezone(&chrono::Utc)).find(|x| *x <= n).map(|x| x.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

pub fn scan(c: &Connection, cfg: &Config) {
    if cfg.var().join("PAUSED").exists() {
        return;
    }
    let g = &cfg.growth;
    if let Some(slot) = dream_slot(g, &cfg.server.timezone) {
        dreams(c, cfg, &slot);
    }
    if g.study {
        study(c, cfg);
    }
}

fn dreams(c: &Connection, cfg: &Config, slot: &str) {
    // a project dreams when it worked in the 24 h before the slot (or since) and has not dreamt since the slot
    let day = chrono::DateTime::parse_from_rfc3339(slot).map(|t| (t - chrono::Duration::hours(24)).with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default();
    let due = strings(
        c,
        "SELECT p.id FROM projects p WHERE p.status='active' AND p.id!='hq'
         AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.project_id=p.id AND s.role='dream' AND s.queued_at>=?1)
         AND EXISTS(SELECT 1 FROM sessions s WHERE s.project_id=p.id AND s.role NOT IN('dream','study') AND s.ended_at>=?2) ORDER BY p.id",
        params![slot, day],
    );
    for p in &due {
        if let Some(a) = scholar(c, p) {
            enqueue(c, cfg, p, &a, "dream", None, None);
        }
    }
    // the holding dreams last, and only if a project dreamt
    let left = count(c, "SELECT COUNT(*) FROM sessions WHERE role='dream' AND status IN('queued','running')", []);
    let done = count(c, "SELECT COUNT(*) FROM sessions WHERE role='dream' AND project_id!='hq' AND queued_at>=?", [slot]);
    let hq = count(c, "SELECT COUNT(*) FROM sessions WHERE role='dream' AND project_id='hq' AND queued_at>=?", [slot]);
    let shareable = count(c, "SELECT COUNT(*) FROM knowledge WHERE tags LIKE 'kpdb%' AND scope='project' AND status IN('verified','promoted')", []);
    if left == 0 && done > 0 && hq == 0 && shareable > 0 && count(c, "SELECT COUNT(*) FROM projects WHERE id='hq' AND status='active'", []) == 1 {
        if let Some(a) = scholar(c, "hq") {
            enqueue(c, cfg, "hq", &a, "dream", None, None);
        }
    }
}

fn study(c: &Connection, cfg: &Config) {
    let g = &cfg.growth;
    // real work arrived before the study started: drop it (it never ran), it comes back when the holding is idle
    if count(c, "SELECT COUNT(*) FROM sessions WHERE status='queued' AND role!='study'", []) > 0 {
        let _ = c.execute("DELETE FROM sessions WHERE role='study' AND status='queued' AND started_at IS NULL", []);
        return;
    }
    if count(c, "SELECT COUNT(*) FROM sessions WHERE status='queued' OR (status='running' AND role='study')", []) > 0 {
        return; // one study at a time
    }
    let running = strings(c, "SELECT COALESCE(model,'') FROM sessions WHERE status='running'", []);
    let free = cfg.models.values().filter(|m| !m.paid()).any(|m| (running.iter().filter(|a| cfg.models.get(*a).map_or(false, |x| x.resource == m.resource)).count() as u32) < cfg.resources.get(&m.resource).copied().unwrap_or(1));
    if !free || running.len() as u32 >= cfg.sessions.max_parallel {
        return;
    }
    let day = db::day_start_utc(&cfg.server.timezone);
    // least recently studied project first
    let next = strings(
        c,
        "SELECT p.id FROM projects p WHERE p.status='active' AND p.id!='hq'
         AND (SELECT COUNT(*) FROM sessions s WHERE s.project_id=p.id AND s.role='study' AND s.queued_at>=?1)<?2
         AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.project_id=p.id AND s.role='study' AND s.queued_at>?3)
         ORDER BY COALESCE((SELECT MAX(s.queued_at) FROM sessions s WHERE s.project_id=p.id AND s.role='study'),''), p.id",
        params![day, g.study_per_day, ago_min(g.study_every_min)],
    );
    for p in next {
        if let Some(a) = scholar(c, &p) {
            enqueue(c, cfg, &p, &a, "study", None, None);
            return;
        }
    }
}

// ---------- briefs ----------

fn kpdb_lines(c: &Connection, project: &str, limit: i64) -> Vec<String> {
    strings(
        c,
        "SELECT '[K'||k.id||'|'||k.status||'|seen '||(SELECT COUNT(*) FROM kpdb_hits h WHERE h.knowledge_id=k.id)||'] '||k.title||' — '||replace(k.body,char(10),' ')
         FROM knowledge k WHERE k.project_id=?1 AND k.tags LIKE 'kpdb%' AND k.status!='archived'
         ORDER BY (SELECT MAX(ts) FROM kpdb_hits h WHERE h.knowledge_id=k.id) DESC, k.id DESC LIMIT ?2",
        params![project, limit],
    )
}

fn section(title: &str, rows: Vec<String>) -> String {
    format!("### {title}\n{}\n", if rows.is_empty() { "(none)".into() } else { rows.join("\n") })
}

pub fn dream_inputs(c: &Connection, project: &str) -> String {
    if project == "hq" {
        let rows = strings(
            c,
            "SELECT '[K'||k.id||'|'||k.project_id||'|seen '||(SELECT COUNT(*) FROM kpdb_hits h WHERE h.knowledge_id=k.id)||'] '||k.title||' — '||replace(k.body,char(10),' ')
             FROM knowledge k WHERE k.tags LIKE 'kpdb%' AND k.scope='project' AND k.status IN('verified','promoted') ORDER BY k.updated_at DESC LIMIT 40",
            [],
        );
        return section("Proven entries of all projects → share the ones useful elsewhere: `hq kpdb share <id>`", rows);
    }
    let since = ago_min(26.0 * 60.0);
    let sess = |cond: &str, n: i64| -> Vec<String> {
        c.prepare(&format!(
            "SELECT s.id,s.role,s.task_id,s.status,COALESCE(s.exit_reason,''),COALESCE(h.json,'{{}}') FROM sessions s LEFT JOIN handoffs h ON h.session_id=s.id
             WHERE s.project_id=?1 AND s.ended_at>=?2 AND s.role NOT IN('dream','study') AND {cond} ORDER BY s.ended_at DESC LIMIT ?3"
        ))
        .and_then(|mut st| {
            Ok(st
                .query_map(params![project, since, n], |r| {
                    let h: Value = serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
                    let block = h["blockers"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default();
                    Ok(format!(
                        "- S{} {} T{} [{}/{}] {} | exit: {} | blockers: {}",
                        r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0), r.get::<_, String>(3)?, h["outcome"].as_str().unwrap_or("?"),
                        clip(h["summary"].as_str().unwrap_or(""), 220), clip(&r.get::<_, String>(4)?, 80), clip(&block, 160)
                    ))
                })?
                .flatten()
                .collect())
        })
        .unwrap_or_default()
    };
    const BAD: &str = "(s.status!='ok' OR json_extract(COALESCE(h.json,'{}'),'$.outcome')!='done')";
    let mut out = section("Sessions that failed, stopped or were blocked (last 26 h)", sess(BAD, 12));
    let tasks = strings(
        c,
        "SELECT '- T'||t.id||' ['||t.status||', attempts '||t.attempts||'] '||t.title||' | note: '||substr(replace(COALESCE(t.review_note,''),char(10),' '),1,240)
         FROM tasks t WHERE t.project_id=?1 AND t.updated_at>=?2 AND (t.status='blocked' OR t.attempts>0 OR EXISTS(SELECT 1 FROM events e WHERE e.task_id=t.id AND e.type IN('review.failed','task.blocked') AND e.ts>=?2)) ORDER BY t.updated_at DESC LIMIT 8",
        params![project, since],
    );
    out += &section("Tasks rejected, retried or blocked", tasks);
    out += &section("Sessions that succeeded", sess(&format!("NOT {BAD}"), 8));
    out += &section("KPDB of the project (do not duplicate: `hq kpdb seen`)", kpdb_lines(c, project, 20));
    out
}

pub fn study_inputs(c: &Connection, project: &str) -> String {
    let notes = strings(c, "SELECT '- K'||id||' '||title FROM knowledge WHERE project_id=? AND tags LIKE 'study%' AND status!='archived' ORDER BY id DESC LIMIT 15", [project]);
    section("Already studied (choose something else)", notes) + &section("Known problems of the project (a good subject)", kpdb_lines(c, project, 8)) + &section("Recent tasks", strings(c, "SELECT '- T'||id||' ['||status||'] '||title FROM tasks WHERE project_id=? ORDER BY updated_at DESC LIMIT 8", [project]))
}

/// Extra instruction of a planner session routed to `strategy` (stronger model when its budget allows).
pub fn strategy_rule(c: &Connection, sid: &str) -> &'static str {
    let on = c.query_row("SELECT route='strategy' AND role='planner' FROM sessions WHERE id=?", [sid], |r| r.get::<_, Option<bool>>(0)).ok().flatten().unwrap_or(false);
    if !on {
        return "";
    }
    "\n\nSTRATEGY SESSION (once a day). Before the plan, step back:\n\
     - is the current product the best use of the next weeks? Compare it with 2 better ideas at most: who pays, how much, proof of demand (dated, sourced), effort, first sale;\n\
     - keep the facts apart from the estimates; never invent a figure;\n\
     - write the verdict in work/STRATEGY.md (≤ 60 lines, replace the old one); if it changes the plan: `hq milestone propose`, then small tasks that a small local model can do alone (one file or one command each, exact DoD)."
}

// ---------- KPDB and study notes (written by the scholar, checked by the kernel) ----------

/// `S<session>` or `T<task>` of the project → (exists as a failure, exists as a success).
fn check_ref(c: &Connection, project: &str, r: &str) -> Result<(bool, bool), String> {
    let r = r.trim();
    if let Some(id) = r.strip_prefix('T').and_then(|x| x.parse::<i64>().ok()) {
        return c
            .query_row(
                "SELECT status='blocked' OR attempts>0 OR EXISTS(SELECT 1 FROM events e WHERE e.task_id=t.id AND e.type IN('review.failed','task.blocked')), status='done' FROM tasks t WHERE id=? AND project_id=?",
                params![id, project],
                |x| Ok((x.get(0)?, x.get(1)?)),
            )
            .map_err(|_| format!("{r}: no such task in {project}"));
    }
    let id = r.strip_prefix('S').unwrap_or(r);
    c.query_row(
        "SELECT s.status,COALESCE(json_extract(h.json,'$.outcome'),'') FROM sessions s LEFT JOIN handoffs h ON h.session_id=s.id WHERE s.id=? AND s.project_id=? AND s.ended_at IS NOT NULL AND s.role NOT IN('dream','study')",
        params![id, project],
        |x| Ok((x.get::<_, String>(0)?, x.get::<_, String>(1)?)),
    )
    .map(|(st, o)| (st != "ok" || o != "done", st == "ok" && o == "done"))
    .map_err(|_| format!("{r}: no such finished session in {project} (S<id> or T<id>, as in the brief)"))
}

fn text<'a>(a: &'a Value, k: &str, max: usize) -> Result<&'a str, String> {
    let t = a[k].as_str().unwrap_or("").trim();
    if t.is_empty() || t.chars().count() > max {
        return Err(format!("--{k}: 1..{max} chars"));
    }
    Ok(t)
}

fn insert(c: &Connection, project: &str, agent: &str, sid: Option<&str>, kind: &str, title: &str, body: &str, tags: &str, status: &str, evidence: &str) -> Result<i64, String> {
    if let Some(s) = sid {
        if count(c, "SELECT COUNT(*) FROM knowledge WHERE source_session=?", [s]) >= MAX_ADDS {
            return Err(format!("{MAX_ADDS} entries per session: keep the most useful ones"));
        }
    }
    c.execute(
        "INSERT INTO knowledge(scope,project_id,agent_id,kind,title,body,tags,status,confidence,source_session,evidence,created_at,updated_at) VALUES('project',?,?,?,?,?,?,?,?,?,?,?,?)",
        params![project, agent, kind, title, body, tags, status, if status == "verified" { 0.6 } else { 0.4 }, sid, evidence, now(), now()],
    )
    .map_err(|e| e.to_string())?;
    Ok(c.last_insert_rowid())
}

fn hit(c: &Connection, project: &str, id: i64, r: &str) {
    let new = c.execute("INSERT OR IGNORE INTO kpdb_hits(knowledge_id,ref,ts) VALUES(?,?,?)", params![id, r.trim(), now()]).unwrap_or(0) > 0;
    let _ = c.execute("UPDATE knowledge SET updated_at=?, last_used_at=? WHERE id=?", params![now(), now(), id]);
    let n = count(c, "SELECT COUNT(*) FROM kpdb_hits WHERE knowledge_id=?", [id]);
    if new && n >= RECUR && n % RECUR == 0 {
        let title: String = c.query_row("SELECT title FROM knowledge WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
        let _ = c.execute(
            "INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,'kernel','kpdb',?,?,'info',?)",
            params![now(), project, format!("{project}.planner"), format!("Known problem K{id} «{}» was observed {n} times: create one small task that removes its cause.", clip(&title, 160))],
        );
        db::event(c, "kpdb.recurring", Some(project), None, None, json!({"id": id, "seen": n}));
    }
}

pub fn api(c: &Connection, cfg: &Config, cmd: &str, project: &str, agent: &str, sid: Option<&str>, a: &Value) -> Result<String, String> {
    let entry = || -> Result<(i64, String), String> {
        let id = a["id"].as_i64().or_else(|| a["id"].as_str().and_then(|x| x.trim_start_matches('K').parse().ok())).ok_or("missing id")?;
        c.query_row("SELECT COALESCE(project_id,'') FROM knowledge WHERE id=? AND tags LIKE 'kpdb%' AND status!='archived'", [id], |r| Ok((id, r.get(0)?))).map_err(|_| format!("K{id} is not a live KPDB entry"))
    };
    match cmd {
        "kpdb.list" => Ok(section(&format!("KPDB {project}"), kpdb_lines(c, project, 40))),
        "kpdb.add" => {
            let (title, cause, fix) = (text(a, "problem", 160)?, text(a, "cause", 200)?, text(a, "fix", 230)?);
            let ev = text(a, "evidence", 60)?;
            if !check_ref(c, project, ev)?.0 {
                return Err(format!("{ev} did not fail: --evidence is the session or task that shows the problem"));
            }
            if let Ok(id) = c.query_row("SELECT id FROM knowledge WHERE project_id=? AND tags LIKE 'kpdb%' AND status!='archived' AND lower(trim(title))=lower(?)", params![project, title], |r| r.get::<_, i64>(0)) {
                hit(c, project, id, ev);
                return Ok(format!("already known: K{id}, observation recorded"));
            }
            let proof = a["proof"].as_str().map(str::trim).filter(|x| !x.is_empty());
            if let Some(p) = proof {
                if !check_ref(c, project, p)?.1 {
                    return Err(format!("{p} did not succeed: --proof is the session or task where the fix worked; leave it out if none"));
                }
            }
            let body = format!("Cause: {cause} | {}: {fix}", if proof.is_some() { "Fix" } else { "Fix to try (not proven)" });
            let st = if proof.is_some() { "verified" } else { "draft" };
            let id = insert(c, project, agent, sid, "error", title, &body, "kpdb", st, &format!("{ev}{}", proof.map(|p| format!(" → {p}")).unwrap_or_default()))?;
            hit(c, project, id, ev);
            Ok(format!("K{id} added ({st})"))
        }
        "kpdb.seen" => {
            let (id, p) = entry()?;
            let ev = text(a, "evidence", 60)?;
            if p != project || !check_ref(c, project, ev)?.0 {
                return Err("--evidence: a failed session or task of this project".into());
            }
            hit(c, project, id, ev);
            Ok(format!("K{id}: observation recorded"))
        }
        "kpdb.fix" => {
            let (id, p) = entry()?;
            let (fix, proof) = (text(a, "fix", 230)?, text(a, "proof", 60)?);
            if p != project || !check_ref(c, project, proof)?.1 {
                return Err("--proof: a successful session or task of this project".into());
            }
            let old: String = c.query_row("SELECT body FROM knowledge WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
            let cause = old.split(" | Fix").next().unwrap_or("").to_string();
            c.execute("UPDATE knowledge SET body=?, status=CASE status WHEN 'draft' THEN 'verified' ELSE status END, confidence=MAX(confidence,0.6), evidence=COALESCE(evidence,'')||' → '||?, updated_at=? WHERE id=?", params![format!("{cause} | Fix: {fix}"), proof, now(), id]).map_err(|e| e.to_string())?;
            Ok(format!("K{id}: proven fix recorded"))
        }
        "kpdb.win" => {
            let (title, body, proof) = (text(a, "title", 160)?, text(a, "body", 400)?, text(a, "proof", 60)?);
            if !check_ref(c, project, proof)?.1 {
                return Err(format!("{proof} did not succeed"));
            }
            let id = insert(c, project, agent, sid, "lesson", title, body, "kpdb,success", "verified", proof)?;
            Ok(format!("K{id} added (success)"))
        }
        "kpdb.share" => {
            if project != "hq" {
                return Err("only the dream of the holding shares entries".into());
            }
            let (id, p) = entry()?;
            knowledge::promote_scope(c, cfg, &p, id, "global").map_err(|e| e.to_string())
        }
        "study.add" => {
            let (title, body, url) = (text(a, "title", 160)?, text(a, "body", 400)?, text(a, "url", 300)?);
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err("--url: the page you read".into());
            }
            let id = insert(c, project, agent, sid, "fact", title, &format!("(web note, not verified) {body}"), "study", "draft", url)?;
            Ok(format!("K{id} added"))
        }
        _ => Err(format!("unknown command {cmd}")),
    }
}
