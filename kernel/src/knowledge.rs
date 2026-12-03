//! Knowledge store: FTS5 retrieval with lifecycle-aware scoring (§11). Writes always land as agent/draft.
use crate::app::est_tokens;
use crate::db::{self, now};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const KINDS: &[&str] = &["fact", "lesson", "error", "skill", "expertise", "decision", "idea"];

const STOP: &[&str] = &["the", "and", "for", "with", "that", "this", "from", "into", "les", "des", "une", "pour", "dans", "avec", "est", "sur", "qui", "que", "par", "pas", "file", "task"];

/// FTS5 OR-query from free text (deterministic: first-seen order, max 16 terms).
pub fn fts_query(text: &str) -> Option<String> {
    let mut seen: Vec<String> = vec![];
    for w in text.split(|c: char| !c.is_alphanumeric()) {
        let w = w.to_lowercase();
        if w.chars().count() >= 3 && !STOP.contains(&w.as_str()) && !seen.contains(&w) {
            seen.push(w);
        }
        if seen.len() >= 16 {
            break;
        }
    }
    if seen.is_empty() {
        None
    } else {
        Some(seen.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" OR "))
    }
}

pub fn add(c: &Connection, project: &str, agent: &str, session: Option<&str>, kind: &str, title: &str, body: &str, tags: &str) -> Result<i64> {
    anyhow::ensure!(KINDS.contains(&kind), "kind must be one of {KINDS:?}");
    anyhow::ensure!(!title.trim().is_empty() && title.chars().count() <= 160, "title: 1..160 chars");
    anyhow::ensure!(body.chars().count() <= 500, "body: max 500 chars");
    let t = now();
    c.execute(
        "INSERT INTO knowledge(scope,project_id,agent_id,kind,title,body,tags,status,source_session,created_at,updated_at) VALUES('agent',?,?,?,?,?,?,'draft',?,?,?)",
        params![project, agent, kind, title.trim(), body.trim(), tags, session, t, t],
    )?;
    Ok(c.last_insert_rowid())
}

pub struct Hit {
    pub id: i64,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub confidence: f64,
    pub score: f64,
}

/// Candidates visible to (project, agent): verified/promoted in reachable scopes + the agent's own drafts.
pub fn search(c: &Connection, project: &str, agent: &str, text: &str, kind: Option<&str>, limit: usize) -> Result<Vec<Hit>> {
    let Some(q) = fts_query(text) else { return Ok(vec![]) };
    let mut st = c.prepare(
        "SELECT k.id,k.kind,k.title,k.body,k.confidence,COALESCE(k.last_used_at,k.updated_at,k.created_at),bm25(knowledge_fts)
         FROM knowledge_fts JOIN knowledge k ON k.id=knowledge_fts.rowid
         WHERE knowledge_fts MATCH ?1 AND (?4 IS NULL OR k.kind=?4) AND (
           (k.status IN('verified','promoted') AND (k.scope='global' OR (k.scope='project' AND k.project_id=?2) OR (k.scope='agent' AND k.agent_id=?3)))
           OR (k.status='draft' AND k.scope='project' AND k.project_id=?2 AND (k.tags LIKE 'kpdb%' OR k.tags LIKE 'study%'))
           OR (k.status='draft' AND (k.agent_id=?3 OR (?3='' AND k.project_id=?2))))
         ORDER BY bm25(knowledge_fts) LIMIT 100",
    )?;
    let nowt = chrono::Utc::now();
    let mut hits: Vec<Hit> = st
        .query_map(params![q, project, agent, kind], |r| {
            let ts: Option<String> = r.get(5)?;
            let bm: f64 = r.get(6)?;
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, f64>(4)?, ts, bm))
        })?
        .filter_map(|x| x.ok())
        .map(|(id, kind, title, body, conf, ts, bm)| {
            let rel = (-bm).max(0.0);
            let bm_norm = rel / (1.0 + rel);
            let age_d = ts
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| (nowt - t.with_timezone(&chrono::Utc)).num_seconds() as f64 / 86400.0)
                .unwrap_or(0.0)
                .max(0.0);
            let recency = 0.5f64.powf(age_d / 30.0);
            let bonus = match kind.as_str() {
                "error" => 0.5,
                "skill" => 0.3,
                _ => 0.0,
            };
            let score = bm_norm * (0.5 + conf) * recency * (1.0 + bonus);
            Hit { id, kind, title, body, confidence: conf, score }
        })
        .collect();
    hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal).then(a.id.cmp(&b.id)));
    hits.truncate(limit);
    Ok(hits)
}

pub fn render(h: &Hit) -> String {
    format!("[K{}|{}|{:.1}] {} — {}", h.id, h.kind, h.confidence, h.title, h.body.replace('\n', " "))
}

/// Block 7: errors first, then by score, until the token budget is used.
pub fn brief_block(c: &Connection, project: &str, agent: &str, text: &str, budget: u64) -> String {
    let mut hits = search(c, project, agent, text, None, 60).unwrap_or_default();
    hits.sort_by_key(|h| if h.kind == "error" { 0 } else { 1 });
    // CEO-pinned entries first, whatever the query
    let pinned: Vec<Hit> = c
        .prepare("SELECT id,kind,title,body,confidence FROM knowledge WHERE pinned=1 AND status!='archived' AND (scope='global' OR project_id=?) ORDER BY id LIMIT 8")
        .and_then(|mut st| Ok(st.query_map([project], |r| Ok(Hit { id: r.get(0)?, kind: r.get(1)?, title: r.get(2)?, body: r.get(3)?, confidence: r.get(4)?, score: 0.0 }))?.flatten().collect()))
        .unwrap_or_default();
    hits.retain(|h| !pinned.iter().any(|p| p.id == h.id));
    let mut hits: Vec<Hit> = pinned.into_iter().chain(hits).collect();
    hits.truncate(60);
    let mut out = String::new();
    for h in hits.iter().filter(|h| matches!(h.kind.as_str(), "error" | "skill" | "lesson" | "expertise" | "fact" | "decision" | "idea")) {
        let line = render(h);
        if est_tokens(&out) + est_tokens(&line) + 1 > budget {
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    if out.is_empty() {
        "(no relevant knowledge yet — `hq kb search` to look further)".into()
    } else {
        out
    }
}

pub fn feedback(c: &Connection, id: i64, helpful: bool) {
    let (dh, du, dc) = if helpful { (1, 0, 0.1) } else { (0, 1, -0.2) };
    let _ = c.execute(
        "UPDATE knowledge SET uses=uses+1, helpful=helpful+?, unhelpful=unhelpful+?, confidence=MIN(1.0,MAX(0.0,confidence+?)), last_used_at=? WHERE id=?",
        params![dh, du, dc, now(), id],
    );
}

pub fn show(c: &Connection, id: i64) -> Result<Value> {
    db::one_json(c, "SELECT * FROM knowledge WHERE id=?", [id])?.ok_or_else(|| anyhow::anyhow!("K{id} not found"))
}

pub fn hits_json(h: &[Hit]) -> Value {
    json!(h.iter().map(|h| json!({"id": h.id, "kind": h.kind, "title": h.title, "confidence": h.confidence, "score": (h.score * 1000.0).round() / 1000.0})).collect::<Vec<_>>())
}

// ---------- lifecycle (§11): verify → promote → archive; merge, edit; SKILL.md export ----------

fn tokens(s: &str) -> std::collections::HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric()).map(|w| w.to_lowercase()).filter(|w| w.chars().count() >= 3 && !STOP.contains(&w.as_str())).collect()
}

pub fn jaccard(a: &str, b: &str) -> f64 {
    let (x, y) = (tokens(a), tokens(b));
    let u = x.union(&y).count();
    if u == 0 { 0.0 } else { x.intersection(&y).count() as f64 / u as f64 }
}

fn row(c: &Connection, id: i64, project: &str) -> Result<(String, String, String, i64, i64)> {
    c.query_row("SELECT status,scope,kind,helpful,unhelpful FROM knowledge WHERE id=? AND (project_id=? OR scope='global')", params![id, project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .map_err(|_| anyhow::anyhow!("K{id} not found in {project}"))
}

pub fn set_status(c: &Connection, cfg: &crate::config::Config, project: &str, id: i64, to: &str, evidence: Option<&str>) -> Result<String> {
    let (st, scope, kind, helpful, unhelpful) = row(c, id, project)?;
    match to {
        "verified" | "rejected" => anyhow::ensure!(st == "draft", "K{id} is {st}, not draft"),
        "promoted" => anyhow::ensure!(st == "promoted" || (st == "verified" && helpful >= 2 && unhelpful == 0), "K{id}: promotion needs verified, helpful ≥ 2, unhelpful = 0 (is {st}, {helpful}/{unhelpful})"),
        _ => anyhow::ensure!(st != "archived", "K{id} already archived"),
    }
    let status = if to == "rejected" { "archived" } else { to };
    c.execute("UPDATE knowledge SET status=?, evidence=COALESCE(?,evidence), updated_at=? WHERE id=?", params![status, evidence, now(), id])?;
    if status == "promoted" && kind == "skill" {
        export_skill(c, cfg, id);
    }
    Ok(format!("K{id} {to} ({scope})"))
}

/// Scope promotion agent → project (gardener). project → global goes through a weekly grouped CEO decision.
pub fn promote_scope(c: &Connection, cfg: &crate::config::Config, project: &str, id: i64, scope: &str) -> Result<String> {
    let (st, cur, ..) = row(c, id, project)?;
    anyhow::ensure!(st == "verified" || st == "promoted", "K{id}: only verified/promoted items change scope");
    match (cur.as_str(), scope) {
        ("agent", "project") => {
            c.execute("UPDATE knowledge SET scope='project', updated_at=? WHERE id=?", params![now(), id])?;
            export_skill(c, cfg, id);
            Ok(format!("K{id} → project scope"))
        }
        (_, "global") => {
            let week_ago = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let pending: Option<(i64, String)> = c
                .query_row("SELECT id,payload FROM decisions WHERE project_id=? AND kind='promotion' AND status='pending' AND deadline>?", params![project, week_ago], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok();
            match pending {
                Some((did, p)) => {
                    let mut v: Value = serde_json::from_str(&p).unwrap_or_default();
                    let mut ids: Vec<i64> = v["ids"].as_array().map(|a| a.iter().filter_map(|x| x.as_i64()).collect()).unwrap_or_default();
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                    v["ids"] = json!(ids);
                    let q = format!("Promote {} knowledge items of {project} to GLOBAL scope: {}?", ids.len(), ids.iter().map(|i| format!("K{i}")).collect::<Vec<_>>().join(", "));
                    c.execute("UPDATE decisions SET payload=?, question=? WHERE id=?", params![v.to_string(), q, did])?;
                    Ok(format!("K{id} added to promotion decision #{did}"))
                }
                None => {
                    let q = json!({"question": format!("Promote 1 knowledge item of {project} to GLOBAL scope: K{id}?"), "options": ["accept", "reject"], "recommendation": "accept", "default": "accept", "deadline_h": 24});
                    let did = crate::handoff::insert_ask(c, project, "kernel", None, &q, "promotion", Some(json!({"action": "promote_global", "ids": [id]})));
                    Ok(format!("K{id}: promotion decision #{did} (accepted by default in 24 h)"))
                }
            }
        }
        _ => anyhow::bail!("K{id}: scope {cur} → {scope} not allowed (agent→project, project→global)"),
    }
}

/// keep absorbs drop: counters summed, tags merged, drop archived and superseded by keep.
pub fn merge(c: &Connection, project: &str, keep: i64, drop: i64, body: Option<&str>) -> Result<String> {
    anyhow::ensure!(keep != drop, "merge: two different ids");
    let (a, ..) = row(c, keep, project)?;
    let (b, ..) = row(c, drop, project)?;
    anyhow::ensure!(a != "archived" && b != "archived", "merge: both items must be live");
    if let Some(b) = body {
        anyhow::ensure!(b.chars().count() <= 500, "body: max 500 chars");
    }
    let (tk, td): (String, String) = (c.query_row("SELECT COALESCE(tags,'') FROM knowledge WHERE id=?", [keep], |r| r.get(0))?, c.query_row("SELECT COALESCE(tags,'') FROM knowledge WHERE id=?", [drop], |r| r.get(0))?);
    let mut tags: Vec<&str> = tk.split(',').chain(td.split(',')).map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    tags.dedup();
    let tags = tags.into_iter().fold(Vec::<&str>::new(), |mut v, t| { if !v.contains(&t) { v.push(t) } v }).join(",");
    c.execute(
        "UPDATE knowledge SET uses=uses+(SELECT uses FROM knowledge WHERE id=?2), helpful=helpful+(SELECT helpful FROM knowledge WHERE id=?2), unhelpful=unhelpful+(SELECT unhelpful FROM knowledge WHERE id=?2),
         tags=?3, body=COALESCE(?4,body), supersedes=?2, updated_at=?5 WHERE id=?1",
        params![keep, drop, tags, body, now()],
    )?;
    c.execute("UPDATE knowledge SET status='archived', updated_at=? WHERE id=?", params![now(), drop])?;
    Ok(format!("K{drop} merged into K{keep}"))
}

pub fn edit(c: &Connection, project: &str, id: i64, title: Option<&str>, body: Option<&str>, tags: Option<&str>) -> Result<String> {
    let (st, ..) = row(c, id, project)?;
    anyhow::ensure!(st != "archived", "K{id} is archived");
    anyhow::ensure!(title.map_or(true, |t| !t.trim().is_empty() && t.chars().count() <= 160) && body.map_or(true, |b| b.chars().count() <= 500), "title 1..160, body ≤ 500 chars");
    c.execute("UPDATE knowledge SET title=COALESCE(?,title), body=COALESCE(?,body), tags=COALESCE(?,tags), updated_at=? WHERE id=?", params![title, body, tags, now(), id])?;
    Ok(format!("K{id} edited"))
}

/// skills/<scope>/<slug>/SKILL.md for every promoted skill (Hermes / agentskills compatible front matter).
pub fn export_skill(c: &Connection, cfg: &crate::config::Config, id: i64) {
    let Ok((kind, status, scope, project, agent, title, body, tags, evidence)) = c.query_row(
        "SELECT kind,status,scope,COALESCE(project_id,''),COALESCE(agent_id,''),title,body,COALESCE(tags,''),COALESCE(evidence,'') FROM knowledge WHERE id=?",
        [id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?)),
    ) else { return };
    if kind != "skill" || status != "promoted" {
        return;
    }
    let dir_scope = match scope.as_str() { "global" => "global".to_string(), "project" => project, _ => agent };
    let slug: String = title.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect::<String>().split('-').filter(|x| !x.is_empty()).take(8).collect::<Vec<_>>().join("-");
    let dir = cfg.paths.root.join("skills").join(dir_scope).join(&slug);
    let _ = std::fs::create_dir_all(&dir);
    let tags = tags.split(',').map(|t| t.trim()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join(", ");
    let md = format!(
        "---\nname: {slug}\ndescription: {}\ntags: [{tags}]\n---\n# {title}\n\n## When to use\n{title}\n\n## Steps\n{body}\n\n## Pitfalls\nSee the steps; report new ones with `hq kb add --kind error`.\n\n## Verification\n{}\n\n<!-- hq K{id} -->\n",
        title.replace('\n', " "),
        if evidence.is_empty() { "(evidence: see K".to_string() + &id.to_string() + ")" } else { evidence }
    );
    let _ = std::fs::write(dir.join("SKILL.md"), md);
}

// ---------- gardener inputs (pre-computed by the kernel, ≤ 40 items) ----------

fn ago(days: f64) -> String {
    (chrono::Utc::now() - chrono::Duration::seconds((days * 86400.0) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Returns (brief block, number of actionable items not shown → another gardener session is queued).
pub fn garden_inputs(c: &Connection, project: &str) -> (String, usize) {
    let item = |r: &rusqlite::Row| -> rusqlite::Result<(i64, String)> {
        Ok((r.get(0)?, format!("[K{}|{}|{}|{:.1}|uses {}] {} — {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, f64>(3)?, r.get::<_, i64>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?.replace('\n', " "))))
    };
    let q = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> Vec<(i64, String)> { c.prepare(sql).and_then(|mut st| Ok(st.query_map(p, |r| item(r))?.flatten().collect())).unwrap_or_default() };
    const COLS: &str = "SELECT id,kind,scope,confidence,uses,title,body FROM knowledge";
    // duplicates: FTS candidates + Jaccard ≥ 0.5 on title+body
    let live = q(&format!("{COLS} WHERE project_id=? AND status!='archived' ORDER BY id LIMIT 500"), &[&project]);
    let mut dups: Vec<String> = vec![];
    let mut in_dup = std::collections::HashSet::new();
    for (id, line) in &live {
        if dups.len() >= 20 || in_dup.contains(id) {
            continue;
        }
        let text: String = c.query_row("SELECT title||' '||body FROM knowledge WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
        let Some(fq) = fts_query(&text) else { continue };
        let cands: Vec<(i64, String)> = c
            .prepare("SELECT k.id,k.title||' '||k.body FROM knowledge_fts JOIN knowledge k ON k.id=knowledge_fts.rowid WHERE knowledge_fts MATCH ? AND k.project_id=? AND k.status!='archived' AND k.id>? ORDER BY bm25(knowledge_fts) LIMIT 5")
            .and_then(|mut st| Ok(st.query_map(params![fq, project, id], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
            .unwrap_or_default();
        if let Some((other, ot)) = cands.into_iter().filter(|(o, _)| !in_dup.contains(o)).map(|(o, t)| (o, t)).find(|(_, t)| jaccard(&text, t) >= 0.5) {
            let sim = jaccard(&text, &ot);
            let oline = live.iter().find(|x| x.0 == other).map(|x| x.1.clone()).unwrap_or_default();
            dups.push(format!("DUP K{id} K{other} (sim {sim:.2})\n  {line}\n  {oline}"));
            in_dup.insert(*id);
            in_dup.insert(other);
        }
    }
    let drafts = q(&format!("{COLS} WHERE project_id=? AND status='draft' AND created_at<? ORDER BY created_at LIMIT 41"), &[&project, &ago(2.0)]);
    let promote = q(&format!("{COLS} WHERE project_id=? AND ((status='verified' AND helpful>=2 AND unhelpful=0) OR (status='promoted' AND scope='agent')) ORDER BY id LIMIT 41"), &[&project]);
    let archive = q(
        &format!(
            "{COLS} WHERE project_id=?1 AND status!='archived' AND (
               (status='draft' AND COALESCE(last_used_at,created_at)<?2)
            OR (status IN('verified','promoted') AND COALESCE(last_used_at,updated_at)<?3 AND confidence<0.5)
            OR id IN (SELECT supersedes FROM knowledge WHERE supersedes IS NOT NULL AND status!='archived')) ORDER BY id LIMIT 41"
        ),
        &[&project, &ago(14.0), &ago(30.0)],
    );
    let mut budget = 40usize;
    let mut hidden = 0usize;
    let mut out = String::new();
    let mut section = |title: &str, items: Vec<String>, out: &mut String| {
        out.push_str(&format!("### {title}\n"));
        if items.is_empty() {
            out.push_str("(none)\n");
        }
        for i in items {
            if budget == 0 {
                hidden += 1;
                continue;
            }
            budget -= 1;
            out.push_str(&i);
            out.push('\n');
        }
    };
    section("Probable duplicates → `hq kb merge <keep> <drop> [--body ..]`", dups, &mut out);
    section("Archive candidates (draft unused 14 d · unused 30 d with confidence < 0.5 · superseded) → `hq kb archive <id>`", archive.into_iter().map(|x| format!("ARCHIVE {}", x.1)).collect(), &mut out);
    section("Promotion candidates → `hq kb promote <id>` (status) or `--scope project|global`", promote.into_iter().map(|x| format!("PROMOTE {}", x.1)).collect(), &mut out);
    section("Drafts older than 48 h → `hq kb verify|edit|archive <id>`", drafts.into_iter().map(|x| format!("DRAFT {}", x.1)).collect(), &mut out);
    let stale: Vec<String> = c
        .prepare("SELECT id,status,title FROM tasks WHERE project_id=? AND status IN('ready','running','review','blocked') AND updated_at<? ORDER BY updated_at LIMIT 10")
        .and_then(|mut st| Ok(st.query_map(params![project, ago(7.0)], |r| Ok(format!("- T{} [{}] {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?.flatten().collect()))
        .unwrap_or_default();
    out.push_str(&format!("### Tasks without progress for 7 d (tell the planner via `hq msg send --to planner`)\n{}\n", if stale.is_empty() { "(none)".into() } else { stale.join("\n") }));
    let day = ago(1.0);
    let hs: Vec<String> = c
        .prepare("SELECT s.role,COALESCE(s.task_id,0),h.json FROM handoffs h JOIN sessions s ON s.id=h.session_id WHERE s.project_id=? AND h.accepted_at>? ORDER BY h.accepted_at DESC, h.session_id DESC LIMIT 15")
        .and_then(|mut st| {
            Ok(st
                .query_map(params![project, day], |r| {
                    let h: Value = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
                    Ok(format!("- {} T{}: [{}] {}", r.get::<_, String>(0)?, r.get::<_, i64>(1)?, h["outcome"].as_str().unwrap_or("?"), h["summary"].as_str().unwrap_or("")))
                })?
                .flatten()
                .collect())
        })
        .unwrap_or_default();
    let acc: Vec<String> = c
        .prepare("SELECT ts,payload FROM events WHERE project_id=? AND type='acceptance.changed' AND ts>? ORDER BY id DESC LIMIT 5")
        .and_then(|mut st| Ok(st.query_map(params![project, day], |r| Ok(format!("- {} {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    let spent: f64 = c.query_row("SELECT COALESCE(SUM(cost_usd),0) FROM budget_ledger WHERE project_id=? AND ts>?", params![project, day], |r| r.get(0)).unwrap_or(0.0);
    out.push_str(&format!("### Last 24 h\nHandoffs:\n{}\nAcceptance changes:\n{}\nSpend: ${spent:.4}\n", if hs.is_empty() { "(none)".into() } else { hs.join("\n") }, if acc.is_empty() { "(none)".into() } else { acc.join("\n") }));
    (out, hidden)
}

/// Kernel rule: an `error` verified in ≥ 2 projects (same normalised title) becomes global automatically.
pub fn auto_global_errors(c: &Connection) {
    let groups: Vec<String> = c
        .prepare("SELECT lower(trim(title)) t FROM knowledge WHERE kind='error' AND status IN('verified','promoted') AND scope!='global' GROUP BY t HAVING COUNT(DISTINCT project_id)>=2")
        .and_then(|mut st| Ok(st.query_map([], |r| r.get(0))?.flatten().collect()))
        .unwrap_or_default();
    for t in groups {
        let ids: Vec<i64> = c.prepare("SELECT id FROM knowledge WHERE kind='error' AND status IN('verified','promoted') AND scope!='global' AND lower(trim(title))=? ORDER BY confidence DESC, id").and_then(|mut st| Ok(st.query_map([&t], |r| r.get(0))?.flatten().collect())).unwrap_or_default();
        if let Some((first, rest)) = ids.split_first() {
            let _ = c.execute("UPDATE knowledge SET scope='global', status='promoted', updated_at=? WHERE id=?", params![now(), first]);
            for r in rest {
                let _ = c.execute("UPDATE knowledge SET status='archived', updated_at=? WHERE id=?", params![now(), r]);
            }
            let _ = c.execute("UPDATE knowledge SET supersedes=? WHERE id=?", params![rest.first(), first]);
        }
    }
}

// ---------- import (wiki format: front matter kind/agent/date/tags/title) ----------

pub fn import_wiki(c: &Connection, project: &str, dir: &std::path::Path) -> Result<String> {
    let (mut k, mut s, mut skipped) = (0, 0, 0);
    let mut files: Vec<_> = std::fs::read_dir(dir)?.flatten().map(|e| e.path()).filter(|p| p.extension().map_or(false, |e| e == "md")).collect();
    files.sort();
    for f in files {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        let (fm, body) = crate::library::front_matter(&text);
        let kind = match fm.get("kind").map(|x| x.as_str()) {
            Some("fix") | Some("error") => "error",
            Some("lesson") => "lesson",
            Some("expertise") => "expertise",
            Some("decision") => "decision",
            _ => {
                skipped += 1;
                continue;
            }
        };
        let title: String = fm.get("title").cloned().unwrap_or_else(|| f.file_stem().unwrap_or_default().to_string_lossy().to_string()).chars().take(160).collect();
        let body = body.trim();
        let short: String = if body.chars().count() > 500 { body.chars().take(497).collect::<String>() + "…" } else { body.to_string() };
        let src = format!("file:{}", f.display());
        if kind == "decision" {
            let key = format!("decision.{}", f.file_stem().unwrap_or_default().to_string_lossy().chars().take(60).collect::<String>());
            c.execute("INSERT OR REPLACE INTO state(project_id,key,value,updated_by,updated_at) VALUES(?,?,?,'import',?)", params![project, key, format!("{title} — {short}"), now()])?;
            s += 1;
            continue;
        }
        let tags = fm.get("tags").cloned().unwrap_or_default().trim_matches(|c| c == '[' || c == ']').to_string();
        let dup = c.query_row("SELECT 1 FROM knowledge WHERE project_id=? AND evidence=?", params![project, src], |_| Ok(())).is_ok();
        if dup {
            skipped += 1;
            continue;
        }
        c.execute(
            "INSERT INTO knowledge(scope,project_id,kind,title,body,tags,status,evidence,created_at,updated_at) VALUES('project',?,?,?,?,?,'draft',?,?,?)",
            params![project, kind, title, short, tags, src, now(), now()],
        )?;
        k += 1;
    }
    Ok(format!("imported {k} knowledge drafts and {s} state keys into {project} ({skipped} skipped)"))
}
