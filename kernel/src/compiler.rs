//! Context compiler: deterministic, fixed-budget BRIEF.md (§7).
use crate::app::{est_tokens, truncate_tokens};
use crate::config::Config;
use crate::knowledge;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub struct SessInfo {
    pub id: String,
    pub role: String,
    pub project: String,
    pub agent_id: String,
    pub agent_name: String,
    pub task: Option<i64>,
    pub model: String,
    pub time_budget_s: u64,
}

pub struct Block {
    pub name: &'static str,
    pub text: String,
    pub budget: u64,
    pub pointer: String,
}

fn mission(cfg: &Config, s: &SessInfo) -> String {
    let dir = cfg.project_dir(&s.project);
    let charter = std::fs::read_to_string(dir.join("charter.md")).unwrap_or_default();
    let mut out = String::new();
    let mut on = false;
    for l in charter.lines() {
        if l.starts_with("## ") {
            on = l.trim_start_matches("## ").trim().eq_ignore_ascii_case("mission");
            continue;
        }
        if on {
            out.push_str(l);
            out.push('\n');
        }
    }
    if out.trim().is_empty() {
        out = "(charter.md has no `## Mission` section)\n".into();
    }
    if let Ok(spec) = std::fs::read_to_string(dir.join("agents").join(format!("{}.md", s.agent_name))) {
        out.push_str(&format!("\nYour specialty ({}):\n{}", s.agent_name, spec.trim()));
    }
    out
}

/// Policy `auto_advance`: the planner keeps the project moving without the CEO (a blocked task or a finished plan is not a stop).
fn auto_advance_rule(cfg: &Config, s: &SessInfo) -> &'static str {
    if !matches!(s.role.as_str(), "planner" | "lead") || !crate::config::Policy::load(cfg, &s.project).auto_advance {
        return "";
    }
    "\n\nThis project advances without waiting for the CEO. Never end with nothing ready because a task is blocked or the milestones are done:\n\
     - blocked task: create another small task of the mission that does not depend on the blocker;\n\
     - no active milestone: `hq milestone propose` with the done milestones unchanged plus the next one, aimed at the mission's success criteria (revenue first if it is a business);\n\
     - small tasks only: one file or one command each, so they fit in one session of this model."
}

pub(crate) fn milestone(c: &Connection, s: &SessInfo) -> String {
    let m: Option<(String, String, String)> = c
        .query_row("SELECT title,goal,exit_checks FROM milestones WHERE project_id=? AND status='active'", [&s.project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .ok()
        .flatten();
    let Some((title, goal, checks)) = m else { return "No active milestone.".into() };
    let ids: Vec<String> = serde_json::from_str(&checks).unwrap_or_default();
    let mut out = format!("{title}\nGoal: {goal}\nExit checks:\n");
    let since = (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    for id in ids {
        let last: Option<i64> = c.query_row("SELECT passed FROM acceptance_runs WHERE project_id=? AND check_id=? ORDER BY id DESC LIMIT 1", params![s.project, id], |r| r.get(0)).optional().ok().flatten();
        let before: Option<i64> = c.query_row("SELECT passed FROM acceptance_runs WHERE project_id=? AND check_id=? AND ts<? ORDER BY id DESC LIMIT 1", params![s.project, id, since], |r| r.get(0)).optional().ok().flatten();
        let st = match last { Some(1) => "PASS", Some(_) => "FAIL", None => "never run" };
        let trend = match (before, last) { (Some(0), Some(1)) => " (↑ 24h)", (Some(1), Some(0)) => " (↓ 24h)", _ => "" };
        out.push_str(&format!("- {id}: {st}{trend}\n"));
    }
    out
}

/// Standing directives (until the CEO revokes them: never forgotten by later sessions), then new one-off
/// directives (until acknowledged). Capped (invariant 8): the 15 most recent standing ones.
pub(crate) fn directives(c: &Connection, s: &SessInfo) -> String {
    let rows = |sql: &str| -> Vec<String> {
        c.prepare(sql)
            .and_then(|mut st| Ok(st.query_map(params![crate::db::now(), s.project, s.agent_id], |r| Ok(format!("[D{}] {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?.flatten().collect()))
            .unwrap_or_default()
    };
    let scope = "kind='directive' AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?1) AND to_project=?2 AND (to_agent IS NULL OR to_agent=?3)";
    let mut standing = rows(&format!("SELECT id,body FROM messages WHERE {scope} AND standing=1 ORDER BY id DESC LIMIT 15"));
    standing.reverse();
    let new = rows(&format!("SELECT id,body FROM messages WHERE {scope} AND standing=0 AND binding=1 AND acked_at IS NULL ORDER BY id"));
    let mut out = vec![];
    if !standing.is_empty() {
        out.push(format!("STANDING — always apply, in every session; they override your own notes and plans:\n{}", standing.join("\n")));
    }
    if !new.is_empty() {
        out.push(format!("BINDING — acknowledge each id in `acked_directives`:\n{}", new.join("\n")));
    }
    if out.is_empty() { "None.".into() } else { out.join("\n\n") }
}

fn task_card(c: &Connection, id: i64) -> String {
    c.query_row("SELECT title,goal,dod,refs,attempts,max_attempts,review_note,priority FROM tasks WHERE id=?", [id], |r| {
        let refs: Option<String> = r.get(3)?;
        let note: Option<String> = r.get(6)?;
        Ok(format!(
            "T{id} — {}\nGoal: {}\nDefinition of done: {}\nRefs: {}\nAttempt: {} of {} · priority {}{}",
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            refs.unwrap_or_else(|| "-".into()),
            r.get::<_, i64>(4)? + 1,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(7)?,
            note.map(|n| format!("\nLast review note: {n}")).unwrap_or_default()
        ))
    })
    .unwrap_or_else(|_| format!("T{id} not found"))
}

fn open_tasks(c: &Connection, s: &SessInfo) -> String {
    let mut out = String::new();
    if let Ok(d) = c.query_row("SELECT body FROM digests WHERE project_id=? AND kind='exec' ORDER BY ts DESC LIMIT 1", [&s.project], |r| r.get::<_, String>(0)) {
        out.push_str(&format!("Executive digest:\n{d}\n\n"));
    }
    out.push_str("Open tasks:\n");
    let mut st = c.prepare("SELECT id,status,agent_id,title,attempts FROM tasks WHERE project_id=? AND status IN('draft','ready','running','review','blocked') ORDER BY priority DESC,id").unwrap();
    for r in st.query_map([&s.project], |r| Ok(format!("- T{} [{}] {} — {} (attempts {})\n", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default(), r.get::<_, String>(3)?, r.get::<_, i64>(4)?))).unwrap().flatten() {
        out.push_str(&r);
    }
    out.push_str("\nLast handoffs:\n");
    let mut st = c.prepare("SELECT s.id,s.role,s.task_id,h.json FROM handoffs h JOIN sessions s ON s.id=h.session_id WHERE s.project_id=? ORDER BY h.accepted_at DESC, h.session_id DESC LIMIT 10").unwrap();
    for r in st.query_map([&s.project], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, String>(3)?))).unwrap().flatten() {
        let h: Value = serde_json::from_str(&r.3).unwrap_or_default();
        out.push_str(&format!("- {} {} T{}: [{}] {}\n", &r.0[r.0.len().saturating_sub(6)..], r.1, r.2.unwrap_or(0), h["outcome"].as_str().unwrap_or("?"), h["summary"].as_str().unwrap_or("")));
    }
    out
}

fn render_handoff(label: &str, sid: &str, h: &Value) -> String {
    let list = |k: &str| h[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default();
    format!("{label} (H{sid}): outcome={} — {}\n  next: {}\n  blockers: {}\n", h["outcome"].as_str().unwrap_or("?"), h["summary"].as_str().unwrap_or(""), list("next"), list("blockers"))
}

fn handoffs(c: &Connection, s: &SessInfo) -> String {
    let mut out = String::new();
    let mut seen = String::new();
    if let Some(t) = s.task {
        let attempts: i64 = c.query_row("SELECT attempts FROM tasks WHERE id=?", [t], |r| r.get(0)).unwrap_or(0);
        if attempts > 0 || s.role == "critic" {
            if let Ok(Some((sid, j))) = c.query_row("SELECT h.session_id,h.json FROM handoffs h JOIN sessions s ON s.id=h.session_id WHERE s.task_id=? AND s.role='executor' ORDER BY h.accepted_at DESC, h.session_id DESC LIMIT 1", [t], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional() {
                out.push_str(&render_handoff(if s.role == "critic" { "Executor handoff to verify" } else { "Previous attempt on this task" }, &sid, &serde_json::from_str(&j).unwrap_or_default()));
                seen = sid;
            }
        }
    }
    if let Ok(Some((sid, j))) = c.query_row("SELECT h.session_id,h.json FROM handoffs h JOIN sessions s ON s.id=h.session_id WHERE s.agent_id=? ORDER BY h.accepted_at DESC, h.session_id DESC LIMIT 1", [&s.agent_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).optional() {
        if sid != seen {
            out.push_str(&render_handoff("Your last session", &sid, &serde_json::from_str(&j).unwrap_or_default()));
        }
    }
    if out.is_empty() { "None.".into() } else { out }
}

pub(crate) fn state(c: &Connection, s: &SessInfo) -> String {
    let mut st = c.prepare("SELECT key,value FROM state WHERE project_id=? ORDER BY key").unwrap();
    let rows: Vec<String> = st.query_map([&s.project], |r| Ok(format!("{} = {}", r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten().collect();
    if rows.is_empty() { "(empty)".into() } else { rows.join("\n") }
}

fn messages(c: &Connection, s: &SessInfo) -> String {
    let mut st = c.prepare("SELECT id,ts,from_kind,from_id,body FROM messages WHERE kind!='directive' AND to_project=? AND (to_agent IS NULL OR to_agent=?) ORDER BY id DESC LIMIT 5").unwrap();
    let rows: Vec<String> = st
        .query_map(params![s.project, s.agent_id], |r| Ok(format!("[M{}] {} from {}:{} — {}", r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?.unwrap_or_default(), r.get::<_, String>(4)?)))
        .unwrap()
        .flatten()
        .collect();
    if rows.is_empty() { "None.".into() } else { rows.join("\n") }
}

pub fn cheatsheet(role: &str) -> String {
    let common = "hq brief | hq show <T12|K17|S<id>|state|charter>\nhq kb search \"<q>\" [--kind k] | hq kb show <id> | hq kb add --kind lesson --title .. --body .. --tags a,b\nhq state get [key] | hq msg send --to <agent|cos|ceo> \"..\" | hq accept run [check]\nhq ask-ceo --question .. --options \"A|B\" --recommend A --default A [--deadline-h 24]\nhq handoff template > $HQ_SESSION_DIR/handoff.json ; hq handoff submit $HQ_SESSION_DIR/handoff.json";
    let extra = match role {
        "planner" => "\nhq task list [--status s] | hq task create --title .. --goal .. --dod .. [--priority n] [--agent a]\nhq task update <id> [--priority n] [--status cancelled|ready] [--merge-into id] | hq state set k v\nhq agent resume <project>.<agent> | hq agent pause <project>.<agent>   (your team: resume an agent auto-paused after failures once you fixed the cause)\nhq milestone list | hq milestone propose --file $HQ_SESSION_DIR/milestones.md   (full new milestones.md: `## title` / `goal:` / `checks: id1, id2`; done milestones unchanged at the top) → CEO decision, applied by default after 12 h",
        "critic" => "\nhq task show <id> | hq task review <id> --accept|--reject --note \"..\" | hq kb verify <id> | hq kb reject <id>",
        "gardener" => "\nhq kb merge <keep> <drop> [--body ..] | hq kb archive <id> | hq kb promote <id> [--scope project|global]\nhq kb verify <id> | hq kb edit <id> [--title ..] [--body ..] [--tags ..] | hq state set k v\nhq digest write --kind exec --file f.md   (lines: CHANGÉ .. / BLOQUÉ .. / PROCHAIN ..; ≤ 120 words; OBJECTIF and DÉCIDER are computed)\nhq digest write --kind state --file f.md  (≤ 400 words: what is true now)",
        "dream" => "\nhq kpdb list | hq kpdb add --problem .. --cause .. --fix .. --evidence S<id>|T<id> [--proof S<id>|T<id>]\nhq kpdb seen <id> --evidence S<id> | hq kpdb fix <id> --fix .. --proof S<id> | hq kpdb win --title .. --body .. --proof S<id> | hq kpdb share <id> (project hq)",
        "study" => "\nhq study add --title .. --body .. --url https://..",
        "lead" => "\nYou lead this project for the CEO and act autonomously on the CEO's instructions: do it yourself (create/update tasks, resume agents, change milestones), never ask the CEO for what you can do. Then answer the CEO's last message: hq msg send --to ceo \"..\" (≤ 2000 chars, French: what you did, with task ids)\nhq agent resume <project>.<agent> | hq agent pause <project>.<agent>   (your team: resume an agent auto-paused after failures once you fixed the cause)\nhq milestone list | hq milestone propose --file $HQ_SESSION_DIR/milestones.md   (full new milestones.md: `## title` / `goal:` / `checks: id1, id2`; done milestones unchanged at the top) → applied at once\nhq task list [--status s] | hq task create --title .. --goal .. --dod .. [--priority n] [--agent a] | hq task update <id> ..\nhq thread open --question .. --participants a,b [--deadline-h 6]   (ask your agents, async)",
        "thread" => "\nhq thread post <id> --file $HQ_SESSION_DIR/pos.md   (ONCE, ≤ 500 tokens; the only action allowed) | hq kb search \"<q>\" | hq lib search \"<q>\" | hq state get",
        "synthesizer" => "\nhq thread synthesize <id> --file $HQ_SESSION_DIR/s.json   JSON: {\"synthesis\": \"≤ 400 tokens\", \"disagreements\": [..], \"directives\": [{\"to\": \"<agent id|project>\", \"body\": \"..\"}], \"tasks\": [{\"title\",\"goal\",\"dod\",\"project\"?,\"agent\"?}]}\nProposals go to the CEO (applied by default after 12 h). Max 5 directives, 5 tasks.",
        "core" => "\nhq checkpoint save --file $HQ_SESSION_DIR/checkpoint.json   (pre-filled with your last one; save after every real step: survives crashes and context limits; also commits work/)\nhq show mission | hq checkpoint show | hq msg send --to ceo \"..\" (≤ 2000 chars, French) | hq msg send --to <agent> \"..\"\nhq job start --name n [--timeout-min 60] [--service] -- \"cmd\"   (runs in work/ outside your session, survives it; you are woken when it ends) | hq job list | hq job log <id> | hq job stop <id>\nhq agent spawn --name n --mission \"..\" --expected \"..\" --acceptance \"..\" [--context \"..\"] [--temporary]   (sub-agent; only if it really helps; its result is sent to you)\nhq consult \"precise question\" [--file path]... [--image plot.png]...   (RARE: asks a stronger model; quota in the header; answer saved in work/consults/)\nhq cap search \"<q>\" | hq cap publish --name n --path tools/x.py --summary \"..\" --usage \"..\"   (share a tested tool with every project)\nhandoff: + \"continuation\" (same shape as the checkpoint) + \"next_session\": {\"mode\": \"continue|wait|done\", \"wait_min\": n}; state keys prefixed '<your name>.'",
        "cos" => "\nhq thread open [--project p] --question .. --participants p.a,q.b (global thread) | hq msg send --to ceo \"..\"   (your answer, ≤ 2000 chars) | hq msg send --to <project>.<agent> \"..\"\nhq status | hq decisions | hq show <ref> | hq lib search \"<q>\"\nhq wui status | hq wui deploy <sha>   (creates a CEO decision)",
        _ => "\nhq task show <id> | hq state set <agent>.<key> v",
    };
    format!("{common}{extra}")
}

pub fn build(c: &Connection, cfg: &Config, s: &SessInfo) -> Vec<Block> {
    if s.role == crate::cognitive::ROLE {
        return crate::cognitive::brief(c, cfg, s);
    }
    let model = cfg.models.get(&s.model);
    let limit = model.map(|m| m.limit()).unwrap_or(0);
    let header = format!(
        "# BRIEF — session {}\nproject: {} | agent: {} | role: {} | model: {}\ntime budget: {} min | context: {} tokens (warning at {}, stop at {})\nUTC now: {}",
        s.id, s.project, s.agent_name, s.role, s.model, s.time_budget_s / 60, limit,
        (cfg.context.soft_ratio * limit as f64) as u64, (cfg.context.hard_ratio * limit as f64) as u64, crate::db::now()
    );
    let planner = s.role == "planner";
    let mut q = String::new();
    if let Some(t) = s.task {
        if let Ok((a, b)) = c.query_row("SELECT title,goal FROM tasks WHERE id=?", [t], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            q = format!("{a} {b}");
        }
    }
    if let Ok(g) = c.query_row("SELECT title||' '||goal FROM milestones WHERE project_id=? AND status='active'", [&s.project], |r| r.get::<_, String>(0)) {
        q.push(' ');
        q.push_str(&g);
    }
    let mut v = vec![
        Block { name: "header", text: header, budget: 150, pointer: format!("S{}", s.id) },
        Block { name: "mission", text: mission(cfg, s), budget: 700, pointer: "charter".into() },
        Block { name: "milestone", text: milestone(c, s) + auto_advance_rule(cfg, s) + crate::growth::strategy_rule(c, &s.id), budget: 900, pointer: "milestone".into() },
        Block { name: "directives", text: directives(c, s), budget: 800, pointer: "directives".into() },
    ];
    let thread: Option<i64> = c.query_row("SELECT thread_id FROM sessions WHERE id=?", [&s.id], |r| r.get(0)).ok().flatten();
    if let (Some(t), "thread" | "synthesizer") = (thread, s.role.as_str()) {
        v.push(Block { name: "thread", text: crate::threads::brief_block(c, t, s.role == "synthesizer"), budget: if s.role == "synthesizer" { 5000 } else { 1000 }, pointer: format!("thread {t}") });
        if s.role == "thread" {
            let q: String = c.query_row("SELECT question FROM threads WHERE id=?", [t], |r| r.get(0)).unwrap_or_default();
            v.push(Block { name: "knowledge", text: knowledge::brief_block(c, &s.project, &s.agent_id, &q, 1500), budget: 1500, pointer: "kb".into() });
            v.push(Block { name: "state", text: state(c, s), budget: 600, pointer: "state".into() });
        }
        v.push(Block { name: "cli", text: cheatsheet(&s.role).replace("<id>", &t.to_string()), budget: 400, pointer: "help".into() });
        return v;
    }
    if s.role == "lead" {
        v.push(Block { name: "tasks", text: open_tasks(c, s), budget: 2000, pointer: "tasks".into() });
        v.push(Block { name: "chat", text: crate::ui::chat_block(c, &s.agent_id), budget: 2000, pointer: "messages".into() });
        v.push(Block { name: "state", text: state(c, s), budget: 600, pointer: "state".into() });
        v.push(Block { name: "cli", text: cheatsheet(&s.role), budget: 500, pointer: "help".into() });
        return v;
    }
    if s.role == "cos" {
        v.push(Block { name: "portfolio", text: crate::ui::portfolio_block(c, cfg), budget: 3000, pointer: "status".into() });
        v.push(Block { name: "chat", text: crate::ui::chat_block(c, &s.agent_id), budget: 2500, pointer: "messages".into() });
        v.push(Block { name: "cli", text: cheatsheet(&s.role), budget: 400, pointer: "help".into() });
        return v;
    }
    if matches!(s.role.as_str(), "dream" | "study") {
        let t = if s.role == "dream" { crate::growth::dream_inputs(c, &s.project) } else { crate::growth::study_inputs(c, &s.project) };
        v.push(Block { name: "growth", text: t, budget: 5000, pointer: "kb".into() });
        v.push(Block { name: "cli", text: cheatsheet(&s.role), budget: 500, pointer: "help".into() });
        return v;
    }
    if s.role == "gardener" {
        knowledge::auto_global_errors(c);
        v.push(Block { name: "garden", text: knowledge::garden_inputs(c, &s.project).0, budget: 4000, pointer: "kb".into() });
        v.push(Block { name: "state", text: state(c, s), budget: 600, pointer: "state".into() });
        v.push(Block { name: "cli", text: cheatsheet(&s.role), budget: 400, pointer: "help".into() });
        return v;
    }
    if planner {
        v.push(Block { name: "tasks", text: open_tasks(c, s), budget: 2500, pointer: "tasks".into() });
    } else {
        let t = s.task.map(|t| task_card(c, t)).unwrap_or_else(|| "No task card for this session.".into());
        v.push(Block { name: "task", text: t, budget: 800, pointer: format!("T{}", s.task.unwrap_or(0)) });
        v.push(Block { name: "handoffs", text: handoffs(c, s), budget: 800, pointer: format!("S{}", s.id) });
    }
    v.push(Block { name: "knowledge", text: knowledge::brief_block(c, &s.project, &s.agent_id, &q, 2000), budget: 2000, pointer: "kb".into() });
    v.push(Block { name: "state", text: state(c, s), budget: 600, pointer: "state".into() });
    v.push(Block { name: "messages", text: messages(c, s), budget: 600, pointer: "messages".into() });
    v.push(Block { name: "cli", text: cheatsheet(&s.role), budget: 400, pointer: "help".into() });
    v
}

/// Truncate each block to its budget, then shrink knowledge/task list if the sum exceeds `max`.
/// `measure` counts tokens (tokenizer or heuristic). Returns (markdown, sizes JSON, total).
pub fn assemble(mut blocks: Vec<Block>, max: u64, measure: &dyn Fn(&str) -> u64) -> (String, Value, u64) {
    for b in blocks.iter_mut() {
        b.text = truncate_tokens(&b.text, b.budget, &b.pointer);
        let m = measure(&b.text);
        if m > b.budget {
            let scaled = (b.budget as f64 * b.budget as f64 / m as f64 * 0.95) as u64;
            b.text = truncate_tokens(&b.text, scaled, &b.pointer);
        }
    }
    let title = |n: &str| match n {
        "header" => "",
        "mission" => "## Mission\n",
        "milestone" => "## Active milestone\n",
        "directives" => "## CEO directives\n",
        "task" => "## Your task\n",
        "tasks" => "## Plan\n",
        "garden" => "## Garden inputs (pre-computed by the kernel; max 40 items this session)\n",
        "growth" => "## Inputs (computed by the kernel)\n",
        "handoffs" => "## Previous handoffs\n",
        "knowledge" => "## Knowledge (cite ids in used_knowledge)\n",
        "state" => "## Project state\n",
        "messages" => "## Messages\n",
        "portfolio" => "## Portfolio (computed by the kernel)\n",
        "chat" => "## Conversation with the CEO (newest last; answer the last CEO message)\n",
        "thread" => "## Thread\n",
        "criteria" => "## Success criteria (acceptance checks run by the kernel)\n",
        "continuation" => "## Your continuation (your own notes from previous sessions — the mission and directives above win)\n",
        "recovery" => "## Recovery (computed by the kernel)\n",
        "stagnation" => "## Stagnation (measured by the kernel)\n",
        "news" => "## New since your last session\n",
        "mytasks" => "## Tasks assigned to you (optional coordination)\n",
        "jobs" => "## Your async jobs and services (run by the kernel; read their logs)\n",
        "team" => "## Your sub-agents (you remain responsible for integrating and verifying their results)\n",
        "caps" => "## Shared capabilities that may fit (reuse before building: hq cap search)\n",
        _ => "## hq CLI\n",
    };
    let total = |bs: &Vec<Block>| bs.iter().map(|b| measure(&format!("{}{}\n\n", title(b.name), b.text))).sum::<u64>();
    for shrink in ["knowledge", "garden", "growth", "tasks", "handoffs", "portfolio", "chat", "thread", "news", "mytasks", "caps", "team", "jobs", "state", "continuation"] {
        let t = total(&blocks);
        if t <= max {
            break;
        }
        if let Some(b) = blocks.iter_mut().find(|b| b.name == shrink) {
            let cur = measure(&b.text);
            let target = cur.saturating_sub(t - max + 20);
            b.text = truncate_tokens(&b.text, target, &b.pointer);
        }
    }
    let mut md = String::new();
    let mut sizes = serde_json::Map::new();
    for b in &blocks {
        let s = format!("{}{}\n\n", title(b.name), b.text.trim_end());
        sizes.insert(b.name.into(), json!(measure(&s)));
        md.push_str(&s);
    }
    let t = measure(&md);
    (md, Value::Object(sizes), t)
}

pub fn default_measure(s: &str) -> u64 {
    est_tokens(s)
}
