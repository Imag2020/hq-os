//! HTTP API /api/kernel/<cmd> (JSON body). Permissions are checked HERE, from the token (role, project).
use crate::app::{App, Who};
use crate::config::Policy;
use crate::db::{self, now};
use crate::{compiler, handoff, knowledge};
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

type R = Result<Value, (StatusCode, String)>;

fn bad(m: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, m.into())
}
fn forbid(m: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::FORBIDDEN, m.into())
}
fn text(t: impl Into<String>) -> Value {
    json!({"text": t.into()})
}
fn e500(e: impl std::fmt::Display) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/kernel/health", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/kernel/:cmd", any(call))
        .route("/login", get(crate::wui::login))
        .route("/rescue", get(crate::wui::rescue))
        .fallback(crate::wui::proxy)
        .with_state(app)
}

async fn call(State(app): State<Arc<App>>, Path(cmd): Path<String>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(who) = app.who(&crate::wui::token(&headers)) else {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unknown or expired token"}))).into_response();
    };
    let mut args: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(&body).unwrap_or(json!({})) };
    if !args.is_object() {
        args = json!({});
    }
    for (k, v) in q {
        args[k] = json!(v);
    }
    if let Who::Sess { id, .. } = &who {
        app.touch(id);
    }
    if cmd == "telegram" {
        if !matches!(who, Who::Ceo) {
            return (StatusCode::FORBIDDEN, Json(json!({"error": "CEO only"}))).into_response();
        }
        return match crate::telegram::pair(&app, args["reset"].as_bool().unwrap_or(false)).await {
            Ok(t) => Json(json!({"text": t})).into_response(),
            Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
        };
    }
    let a2 = app.clone();
    let res = tokio::task::spawn_blocking(move || dispatch(&a2, &who, &cmd, &args)).await.unwrap_or_else(|e| Err(e500(e)));
    app.notify.notify_one();
    match res {
        Ok(v) => Json(v).into_response(),
        Err((code, m)) => (code, Json(json!({"error": m}))).into_response(),
    }
}

fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a[k].as_str().filter(|x| !x.is_empty())
}
fn req<'a>(a: &'a Value, k: &str) -> Result<&'a str, (StatusCode, String)> {
    s(a, k).ok_or_else(|| bad(format!("missing --{k}")))
}
fn int(a: &Value, k: &str) -> Option<i64> {
    a[k].as_i64().or_else(|| a[k].as_str().and_then(|x| x.trim_start_matches(['T', 'K']).parse().ok()))
}

/// Project in scope: a session is pinned to its project; the CEO must name one (or there is only one).
fn project_of(app: &App, who: &Who, a: &Value) -> Result<String, (StatusCode, String)> {
    match who {
        Who::Sess { project, .. } => Ok(project.clone()),
        Who::Ceo => {
            if let Some(p) = s(a, "project") {
                return Ok(p.to_string());
            }
            let c = app.db.lock().unwrap();
            let all: Vec<String> = c.prepare("SELECT id FROM projects WHERE status!='archived' AND id!='hq'").and_then(|mut st| Ok(st.query_map([], |r| r.get(0))?.flatten().collect())).map_err(e500)?;
            if all.len() == 1 { Ok(all[0].clone()) } else { Err(bad("missing --project")) }
        }
    }
}

fn need(who: &Who, roles: &[&str]) -> Result<(), (StatusCode, String)> {
    if matches!(who, Who::Ceo) || roles.contains(&who.role()) {
        Ok(())
    } else {
        Err(forbid(format!("role {} may not do this (allowed: ceo, {})", who.role(), roles.join(", "))))
    }
}

pub fn dispatch(app: &App, who: &Who, cmd: &str, a: &Value) -> R {
    let cfg = app.cfg();
    // thread participants may only read and post; the synthesizer only reads and synthesizes (§12)
    const READ: &[&str] = &["help", "brief", "show", "kb.search", "kb.show", "lib.search", "lib.show", "state.get", "thread.show", "handoff.template", "handoff.submit"];
    match who.role() {
        "thread" if !READ.contains(&cmd) && cmd != "thread.post" => return Err(forbid("thread session: only `hq thread post` (+ read commands) is allowed")),
        "synthesizer" if !READ.contains(&cmd) && cmd != "thread.synthesize" => return Err(forbid("synthesizer session: only `hq thread synthesize` (+ read commands) is allowed")),
        _ => {}
    }
    match cmd {
        "help" => Ok(text(compiler::cheatsheet(who.role()))),
        "status" => {
            let c = app.db.lock().unwrap();
            let projects = db::query_json(&c, "SELECT p.id,p.priority,p.status,(SELECT COUNT(*) FROM tasks t WHERE t.project_id=p.id AND t.status IN('ready','running','review','blocked')) open_tasks FROM projects p ORDER BY p.priority DESC,p.id", []).map_err(e500)?;
            let agents = db::query_json(&c, "SELECT id,runtime,status,pause_reason FROM agents ORDER BY id", []).map_err(e500)?;
            let sessions = db::query_json(&c, "SELECT id,project_id,agent_id,role,task_id,model,status,queued_at,started_at FROM sessions WHERE status IN('queued','running') ORDER BY queued_at", []).map_err(e500)?;
            let spent = db::spent_today(&c, &cfg.server.timezone, None);
            let decisions: i64 = c.query_row("SELECT COUNT(*) FROM decisions WHERE status='pending'", [], |r| r.get(0)).unwrap_or(0);
            let paused = if cfg.var().join("PAUSED").exists() { " · PAUSED (hq resume-all)" } else { "" };
            let mut t = format!("budget today: ${spent:.4} / ${:.2} · pending decisions: {decisions} (hq decisions){paused}\n\nPROJECTS\n", cfg.budget.usd_per_day_total);
            for p in &projects {
                t.push_str(&format!("  {} prio={} {} open={}\n", p["id"].as_str().unwrap_or(""), p["priority"], p["status"].as_str().unwrap_or(""), p["open_tasks"]));
            }
            t.push_str("AGENTS\n");
            for x in &agents {
                t.push_str(&format!("  {} [{}] {}{}\n", x["id"].as_str().unwrap_or(""), x["runtime"].as_str().unwrap_or(""), x["status"].as_str().unwrap_or(""), x["pause_reason"].as_str().map(|r| format!(" ({r})")).unwrap_or_default()));
            }
            t.push_str("SESSIONS\n");
            for x in &sessions {
                t.push_str(&format!("  {} {} {} T{} {} {}\n", x["id"].as_str().unwrap_or(""), x["agent_id"].as_str().unwrap_or(""), x["role"].as_str().unwrap_or(""), x["task_id"], x["model"].as_str().unwrap_or("-"), x["status"].as_str().unwrap_or("")));
            }
            Ok(json!({"text": t, "projects": projects, "agents": agents, "sessions": sessions, "spent_today": spent}))
        }
        "tail" => {
            need(who, &[])?;
            let c = app.db.lock().unwrap();
            let mut ev = db::query_json(&c, "SELECT id,ts,type,project_id,agent_id,task_id,payload FROM events ORDER BY id DESC LIMIT 50", []).map_err(e500)?;
            ev.reverse();
            let t: String = ev.iter().map(|e| format!("{} {} {} {} T{} {}\n", e["id"], e["ts"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""), e["agent_id"].as_str().or(e["project_id"].as_str()).unwrap_or("-"), e["task_id"], e["payload"].as_str().unwrap_or(""))).collect();
            Ok(json!({"text": t, "events": ev}))
        }
        "budget" => {
            need(who, &[])?;
            let days = int(a, "days").unwrap_or(1).clamp(1, 90);
            let since = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT substr(ts,1,10) day, COALESCE(project_id,'-') project, model, SUM(tokens_in) tin, SUM(tokens_cached) tcached, SUM(tokens_out) tout, ROUND(SUM(cost_usd),6) usd FROM ledger_all WHERE ts>=? GROUP BY 1,2,3 ORDER BY 1,2,3", [since]).map_err(e500)?;
            let mut t = format!("today: ${:.4} / ${:.2}\n", db::spent_today(&c, &cfg.server.timezone, None), cfg.budget.usd_per_day_total);
            for r in &rows {
                t.push_str(&format!("{} {} {} in={} cached={} out={} ${}\n", r["day"].as_str().unwrap_or(""), r["project"].as_str().unwrap_or(""), r["model"].as_str().unwrap_or(""), r["tin"], r["tcached"], r["tout"], r["usd"]));
            }
            Ok(json!({"text": t, "rows": rows}))
        }
        "logs" => {
            need(who, &[])?;
            let sid = req(a, "session")?;
            let c = app.db.lock().unwrap();
            let row = db::one_json(&c, "SELECT * FROM sessions WHERE id=?", [sid]).map_err(e500)?.ok_or_else(|| bad("unknown session"))?;
            let h = crate::maintenance::handoff(&c, &cfg, sid);
            let dir = row["dir"].as_str().map(std::path::PathBuf::from).unwrap_or_else(|| cfg.var().join("sessions").join(sid));
            let out = std::fs::read_to_string(dir.join("output.log")).unwrap_or_default();
            let lines: Vec<&str> = out.lines().collect();
            let tail = lines[lines.len().saturating_sub(80)..].join("\n");
            Ok(json!({"text": format!("{}\n--- output (last 80 lines)\n{tail}\n--- handoff\n{}", serde_json::to_string_pretty(&row).unwrap_or_default(), h.unwrap_or_default()), "session": row}))
        }
        "show" => show(app, who, req(a, "ref")?),
        "brief" => {
            let Who::Sess { id, .. } = who else { return Err(bad("hq brief is for sessions; CEO: hq show S<id>")) };
            let dir = cfg.var().join("sessions").join(id);
            Ok(text(std::fs::read_to_string(dir.join("BRIEF.md")).map_err(e500)?))
        }
        "project.new" => {
            need(who, &[])?;
            let slug = req(a, "slug")?;
            if !slug.chars().next().map_or(false, |c| c.is_ascii_lowercase()) || slug.len() > 31 || !slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
                return Err(bad("slug: lowercase letters, digits, '-' (max 31), starting with a letter"));
            }
            let tpl = s(a, "template").unwrap_or("generic");
            let tdir = cfg.paths.root.join("templates").join(tpl);
            if tpl.contains('/') || !tdir.join("policy.yaml").exists() {
                return Err(bad(format!("unknown template {tpl} (templates/<name>/policy.yaml)")));
            }
            let dir = cfg.project_dir(slug);
            {
                let c = app.db.lock().unwrap();
                if c.query_row("SELECT 1 FROM projects WHERE id=?", [slug], |_| Ok(())).is_ok() || dir.join("policy.yaml").exists() {
                    return Err(bad(format!("project {slug} exists")));
                }
            }
            let name = s(a, "name").unwrap_or(slug);
            let prio = int(a, "priority").unwrap_or(3).clamp(1, 5);
            if let Some(m) = s(a, "milestones") {
                if !m.lines().any(|l| l.starts_with("## ")) {
                    return Err(bad("milestones: at least one `## title` line"));
                }
            }
            let extra: Vec<(String, String)> = s(a, "agents").unwrap_or("").lines().filter_map(|l| l.split_once(':').or(Some((l, ""))).map(|(n, sp)| (n.trim().to_string(), sp.trim().to_string()))).filter(|x| !x.0.is_empty()).collect();
            for (n, _) in &extra {
                if !n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') || crate::triggers::ROLES.contains(&n.as_str()) {
                    return Err(bad(format!("agent name {n:?}: lowercase letters, digits, - _ (not a role name)")));
                }
            }
            let budget = a["budget"].as_f64().or_else(|| s(a, "budget").and_then(|x| x.parse().ok()));
            let made = (|| -> std::io::Result<()> {
                copy_template(&tdir, &dir, &[("{name}", name), ("{slug}", slug), ("{priority}", &prio.to_string())])?;
                for d in ["acceptance", "agents", "work", "views"] {
                    std::fs::create_dir_all(dir.join(d))?;
                }
                if let Some(ch) = s(a, "charter") {
                    std::fs::write(dir.join("charter.md"), ch)?;
                } else if let Some(mi) = s(a, "mission") {
                    let t = std::fs::read_to_string(dir.join("charter.md")).unwrap_or_else(|_| format!("# {name}\n\n## Mission\n"));
                    std::fs::write(dir.join("charter.md"), set_section(&t, "Mission", mi))?;
                }
                if let Some(m) = s(a, "milestones") {
                    std::fs::write(dir.join("milestones.md"), m)?;
                }
                let pp = dir.join("policy.yaml");
                crate::config::set_policy_key(&pp, "priority", &prio.to_string())?;
                if let Some(b) = budget {
                    crate::config::set_policy_key(&pp, "budget_usd_per_day", &format!("{:.2}", b.clamp(0.0, 100.0)))?;
                }
                if let Some(r) = a["resources"].as_str() {
                    crate::config::set_policy_key(&pp, "resources", &format!("[{}]", r.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ")))?;
                }
                if let Some(r) = s(a, "executor") {
                    crate::config::set_policy_key(&pp, "routing.executor", &format!("[{}]", r.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ")))?;
                }
                for (n, sp) in &extra {
                    std::fs::write(dir.join("agents").join(format!("{n}.md")), if sp.is_empty() { format!("{n}: generalist agent of project {slug}.\n") } else { format!("{n}: {sp}\n") })?;
                }
                Ok(())
            })();
            let policy_ok = std::fs::read_to_string(dir.join("policy.yaml")).map_err(|e| e.to_string()).and_then(|t| serde_yaml::from_str::<Policy>(&t).map(|_| ()).map_err(|e| e.to_string()));
            if let Err(e) = made.map_err(|e| e.to_string()).and(policy_ok) {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(bad(format!("project not created: {e}")));
            }
            let work = dir.join("work");
            if !work.join(".git").exists() {
                let g = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&work).args(["-c", "user.name=hq", "-c", "user.email=hq@localhost"]).args(args).output();
                let _ = g(&["init", "-q", "-b", "main"]);
                if !work.join(".gitignore").exists() {
                    let _ = std::fs::write(work.join(".gitignore"), "");
                }
                let _ = g(&["add", "-A"]);
                let _ = g(&["commit", "-q", "-m", "hq: init"]);
            }
            let c = app.db.lock().unwrap();
            c.execute("INSERT INTO projects(id,name,template,priority,status,created_at) VALUES(?,?,?,?,'active',?)", params![slug, name, tpl, prio, now()]).map_err(e500)?;
            c.execute("DELETE FROM guarded WHERE scope=?", [format!("project:{slug}")]).map_err(e500)?;
            crate::guard::scan(&c, &cfg, false); // the files just created are the approved version
            // role agents (default planner + critic + gardener; `--roles ""` for none) + the agents/*.md of the template/form
            // a template with `root_agent:` (Cognitive Core) starts with that single mission agent and no role agent
            let root = Policy::load(&cfg, slug).root_agent.filter(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'));
            let roles: Vec<&str> = a["roles"].as_str().unwrap_or(if root.is_some() { "" } else { "planner,critic,gardener" }).split(',').map(|x| x.trim()).filter(|x| crate::triggers::ROLES.contains(x)).collect();
            let rt = s(a, "runtime").unwrap_or("pi");
            let mut names: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
            if let Some(r) = &root {
                c.execute("INSERT OR IGNORE INTO agents(id,project_id,name,runtime,status,created_at,mode) VALUES(?,?,?,?,'active',?,'mission')", params![format!("{slug}.{r}"), slug, r, rt, now()]).map_err(e500)?;
                crate::cognitive::mission(&c, &cfg, slug);
            }
            if let Ok(rd) = std::fs::read_dir(dir.join("agents")) {
                let mut v: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str().and_then(|f| f.strip_suffix(".md")).map(|x| x.to_string())).filter(|n| !crate::triggers::ROLES.contains(&n.as_str())).collect();
                v.sort();
                names.extend(v);
            }
            for n in &names {
                c.execute("INSERT OR IGNORE INTO agents(id,project_id,name,runtime,status,created_at) VALUES(?,?,?,?,'active',?)", params![format!("{slug}.{n}"), slug, n, rt, now()]).map_err(e500)?;
            }
            crate::triggers::sync_milestones(&c, &cfg, slug);
            db::event(&c, "project.created", Some(slug), None, None, json!({"template": tpl}));
            db::audit(&c, &who.name(), "project.new", &format!("{slug} ({tpl})"));
            if let Some(r) = &root {
                names.insert(0, format!("{r} (mission)"));
            }
            Ok(text(format!("project {slug} created from template {tpl} in {} (agents: {})", dir.display(), names.join(", "))))
        }
        "agent.add" => {
            need(who, &[])?;
            let project = req(a, "project")?;
            let name = req(a, "name")?;
            let runtime = s(a, "runtime").unwrap_or("pi");
            if !["pi", "script", "hermes"].contains(&runtime) {
                return Err(bad("runtime: pi | script | hermes"));
            }
            if !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_') || name.is_empty() {
                return Err(bad("agent name: lowercase letters, digits, - _"));
            }
            let spec = cfg.project_dir(project).join("agents").join(format!("{name}.md"));
            if !spec.exists() {
                std::fs::write(&spec, format!("{name}: generalist agent of project {project}.\n")).map_err(e500)?;
            }
            let id = format!("{project}.{name}");
            let c = app.db.lock().unwrap();
            let mode = s(a, "mode").unwrap_or("task");
            if !["task", "mission"].contains(&mode) {
                return Err(bad("mode: task | mission"));
            }
            c.execute("INSERT INTO agents(id,project_id,name,runtime,status,created_at,mode) VALUES(?,?,?,?,'active',?,?)", params![id, project, name, runtime, now(), mode]).map_err(|e| bad(format!("agent add: {e}")))?;
            db::audit(&c, &who.name(), "agent.add", &id);
            Ok(text(format!("agent {id} added (runtime {runtime}, mode {mode})")))
        }
        "directive" => {
            need(who, &[])?;
            let project = req(a, "project")?;
            let body = req(a, "body")?;
            let to_agent = s(a, "agent").map(|x| if x.contains('.') { x.to_string() } else { format!("{project}.{x}") });
            let standing = a["standing"].as_bool().unwrap_or(false);
            let c = app.db.lock().unwrap();
            c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body,binding,standing) VALUES(?,'ceo','ceo',?,?,'directive',?,1,?)", params![now(), project, to_agent, body, standing as i64]).map_err(e500)?;
            let id = c.last_insert_rowid();
            db::event(&c, "ceo.directive", Some(project), to_agent.as_deref(), None, json!({"message": id, "standing": standing}));
            db::audit(&c, "ceo", "directive", &format!("D{id} {project}{}", if standing { " standing" } else { "" }));
            // mission agents: a human directive cancels any backoff/wait, and reaches running sessions now
            let _ = c.execute("UPDATE agents SET wake_at=NULL WHERE project_id=?1 AND mode='mission' AND (?2 IS NULL OR id=?2)", params![project, to_agent]);
            drop(c);
            let n = crate::cognitive::steer(app, |l| l.project == project && to_agent.as_ref().map_or(true, |t| *t == l.agent), &format!("HQ: new {}CEO directive D{id}: {body}\nApply it now (it overrides your plan); acknowledge D{id} in acked_directives.", if standing { "STANDING " } else { "" }));
            Ok(text(format!("directive D{id} recorded{}{}", if standing { " (standing: in every brief until revoked)" } else { "" }, if n > 0 { format!("; delivered to {n} running session(s)") } else { String::new() })))
        }
        "directive.revoke" => {
            need(who, &[])?;
            let id = int(a, "id").or_else(|| s(a, "id").and_then(|x| x.trim_start_matches('D').parse().ok())).ok_or_else(|| bad("missing id"))?;
            let c = app.db.lock().unwrap();
            if c.execute("UPDATE messages SET revoked_at=? WHERE id=? AND kind='directive' AND revoked_at IS NULL", params![now(), id]).map_err(e500)? == 0 {
                return Err(bad(format!("D{id}: no active directive")));
            }
            db::audit(&c, "ceo", "directive.revoke", &format!("D{id}"));
            Ok(text(format!("D{id} revoked")))
        }
        "directive.list" => {
            let project = project_of(app, who, a)?;
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT id,ts,to_agent,standing,acked_at,revoked_at,body FROM messages WHERE kind='directive' AND to_project=? ORDER BY id DESC LIMIT 50", [&project]).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("D{} {} {}{}{} → {} — {}\n", r["id"], r["ts"].as_str().unwrap_or(""), if r["standing"] == 1 { "STANDING" } else { "once" }, if r["revoked_at"].is_null() { "" } else { " (revoked)" }, if r["acked_at"].is_null() { "" } else { " (acked)" }, r["to_agent"].as_str().unwrap_or("all"), r["body"].as_str().unwrap_or(""))).collect();
            Ok(json!({"text": if t.is_empty() { "(no directive)".into() } else { t }, "directives": rows}))
        }
        "checkpoint.save" => {
            let Who::Sess { id, role, project, agent, .. } = who else { return Err(bad("sessions only (mission agents)")) };
            if role != crate::cognitive::ROLE {
                return Err(forbid("checkpoints are for mission agents (role core)"));
            }
            let mut v: Value = serde_json::from_str(req(a, "content")?).map_err(|e| bad(format!("REJECTED: invalid JSON: {e}")))?;
            let fixed = crate::cognitive::repair_checkpoint(&mut v, crate::cognitive::checkpoint_max_tokens(&cfg));
            let ck = match crate::cognitive::validate_checkpoint(&v, crate::cognitive::checkpoint_max_tokens(&cfg)) {
                Ok(v) => v,
                Err(errs) => return Ok(json!({"text": format!("REJECTED: {}", errs.join("; ")), "rejected": true, "reasons": errs})),
            };
            let n = crate::cognitive::save_checkpoint(&app.db.lock().unwrap(), agent, Some(id), &ck, false);
            let committed = crate::session::commit_work(&cfg, project, &format!("hq: checkpoint #{n} session {id}"));
            let note = if fixed.is_empty() { String::new() } else { format!(" (kernel repaired: {})", fixed.join("; ")) };
            Ok(json!({"text": format!("SAVED checkpoint #{n}{}{note} — continue working", if committed { " (work/ committed)" } else { "" }), "id": n}))
        }
        "checkpoint.show" => {
            let agent = match who {
                Who::Sess { agent, .. } => agent.clone(),
                Who::Ceo => req(a, "agent")?.to_string(),
            };
            let c = app.db.lock().unwrap();
            let Some((id, ts, sid, v)) = crate::cognitive::last_checkpoint(&c, &agent) else { return Ok(text(format!("{agent}: no checkpoint yet"))) };
            Ok(json!({"text": format!("Checkpoint #{id} of {agent}, {ts}{}\n{}", sid.map(|x| format!(" (S{x})")).unwrap_or_default(), crate::cognitive::render_checkpoint(&v)), "data": v}))
        }
        "progress" => {
            let project = project_of(app, who, a)?;
            let r = crate::progress::report(&app.db.lock().unwrap(), &cfg, &project);
            Ok(json!({"text": crate::progress::render(&r), "data": r}))
        }
        "bench" => {
            need(who, &[])?;
            let b = crate::progress::bench(&app.db.lock().unwrap(), int(a, "days").unwrap_or(30).clamp(1, 365));
            Ok(json!({"text": crate::progress::render_bench(&b), "data": b}))
        }
        "job.start" => {
            let (project, agent, sid) = match who {
                Who::Sess { role, project, agent, id, .. } if role == crate::cognitive::ROLE => (project.clone(), Some(agent.clone()), Some(id.clone())),
                Who::Sess { .. } => return Err(forbid("jobs are for mission agents (role core) and the CEO")),
                Who::Ceo => (project_of(app, who, a)?, s(a, "agent").map(|x| x.to_string()), None),
            };
            let service = a["service"].as_bool().unwrap_or(false);
            crate::jobs::start(app, &project, agent.as_deref(), sid.as_deref(), req(a, "name")?, req(a, "cmd")?, service, int(a, "timeout_min")).map(text).map_err(bad)
        }
        "job.list" => {
            let project = project_of(app, who, a)?;
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT id,name,kind,status,agent_id,started_at,ended_at,exit_code,restarts,log FROM jobs WHERE project_id=? ORDER BY CASE status WHEN 'running' THEN 0 ELSE 1 END, id DESC LIMIT 30", [&project]).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("J{} {} [{} {}] by {} started {}{}\n", r["id"], r["name"].as_str().unwrap_or(""), r["kind"].as_str().unwrap_or(""), r["status"].as_str().unwrap_or(""), r["agent_id"].as_str().unwrap_or("ceo"), r["started_at"].as_str().unwrap_or(""), if r["exit_code"].is_null() { String::new() } else { format!(" code {}", r["exit_code"]) })).collect();
            Ok(json!({"text": if t.is_empty() { "(no job)".into() } else { t }, "jobs": rows}))
        }
        "job.log" => {
            let project = project_of(app, who, a)?;
            let id = int(a, "id").or_else(|| s(a, "id").and_then(|x| x.trim_start_matches('J').parse().ok())).ok_or_else(|| bad("missing id"))?;
            app.db.lock().unwrap().query_row("SELECT 1 FROM jobs WHERE id=? AND project_id=?", params![id, project], |_| Ok(())).map_err(|_| bad(format!("J{id} not in {project}")))?;
            let t = std::fs::read_to_string(crate::jobs::log_file(&cfg, id)).unwrap_or_default();
            let n = int(a, "lines").unwrap_or(40).clamp(1, 400) as usize;
            let lines: Vec<&str> = t.lines().collect();
            Ok(text(lines[lines.len().saturating_sub(n)..].join("\n")))
        }
        "job.stop" => {
            let id = int(a, "id").or_else(|| s(a, "id").and_then(|x| x.trim_start_matches('J').parse().ok())).ok_or_else(|| bad("missing id"))?;
            if let Who::Sess { agent, project, .. } = who {
                let c = app.db.lock().unwrap();
                let (p, owner): (String, Option<String>) = c.query_row("SELECT project_id,agent_id FROM jobs WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|_| bad(format!("unknown J{id}")))?;
                let ok = p == *project && owner.as_deref().map_or(false, |o| o == agent || crate::delegation::is_descendant(&c, agent, o));
                if !ok {
                    return Err(forbid("only the owner of a job (or its requester) may stop it"));
                }
            }
            crate::jobs::stop(app, id).map(text).map_err(bad)
        }
        "agent.spawn" => {
            let Who::Sess { role, project, agent, .. } = who else { return Err(bad("agent spawn is for mission agents; CEO: hq agent add --mode mission")) };
            if role != crate::cognitive::ROLE {
                return Err(forbid("only mission agents (role core) create sub-agents"));
            }
            let sp = crate::delegation::Spawn {
                name: req(a, "name")?,
                mission: req(a, "mission")?,
                context: s(a, "context").unwrap_or(""),
                expected: req(a, "expected")?,
                acceptance: req(a, "acceptance")?,
                temporary: a["temporary"].as_bool().unwrap_or(false),
                max_sessions: int(a, "max_sessions"),
            };
            crate::delegation::spawn(app, agent, project, &sp).map(text).map_err(bad)
        }
        "cap.publish" => {
            let (project, agent, sid) = match who {
                Who::Sess { role, project, agent, id, .. } if role == crate::cognitive::ROLE => (project.clone(), agent.clone(), Some(id.clone())),
                Who::Sess { .. } => return Err(forbid("capabilities are published by mission agents (role core) and the CEO")),
                Who::Ceo => (project_of(app, who, a)?, "ceo".to_string(), None),
            };
            crate::delegation::publish(app, &project, &agent, sid.as_deref(), req(a, "name")?, req(a, "path")?, req(a, "summary")?, req(a, "usage")?).map(text).map_err(bad)
        }
        "consult" => {
            let Who::Sess { id, role, project, agent, .. } = who else { return Err(bad("sessions only (the CEO uses the chat)")) };
            if role != crate::cognitive::ROLE {
                return Err(forbid("consult is for mission agents (role core)"));
            }
            let files: Vec<String> = a["files"].as_array().map(|x| x.iter().filter_map(|f| f.as_str().map(String::from)).collect()).unwrap_or_default();
            let images: Vec<String> = a["images"].as_array().map(|x| x.iter().filter_map(|f| f.as_str().map(String::from)).collect()).unwrap_or_default();
            match crate::consult::run(app, id, project, agent, req(a, "question")?, &files, &images) {
                Ok(t) => Ok(text(t)),
                Err(e) => Ok(json!({"text": format!("REFUSED: {e}"), "refused": true})),
            }
        }
        "cap.search" | "cap.show" => {
            let c = app.db.lock().unwrap();
            let rows = if cmd == "cap.show" {
                db::query_json(&c, "SELECT * FROM capabilities WHERE name=? ORDER BY version DESC LIMIT 5", [req(a, "name")?]).map_err(e500)?
            } else {
                crate::delegation::search(&c, s(a, "q").unwrap_or(""), int(a, "k").unwrap_or(8).clamp(1, 30) as usize)
            };
            let t: String = rows.iter().map(|r| format!("{}\n", crate::delegation::render(r))).collect();
            Ok(json!({"text": if t.is_empty() { "(no capability)".into() } else { t }, "capabilities": rows}))
        }
        "cap.validate" => {
            need(who, &[])?;
            let st = s(a, "status").unwrap_or("validated");
            if !["validated", "deprecated", "draft"].contains(&st) {
                return Err(bad("status: validated | deprecated | draft"));
            }
            crate::delegation::validate(&app.db.lock().unwrap(), req(a, "name")?, int(a, "version"), st).map(text).map_err(bad)
        }
        "agent.mode" => {
            need(who, &[])?;
            let id = req(a, "id")?;
            let mode = req(a, "mode")?;
            if !["task", "mission"].contains(&mode) {
                return Err(bad("mode: task | mission"));
            }
            let c = app.db.lock().unwrap();
            if c.execute("UPDATE agents SET mode=?, next_mode=NULL, wake_at=NULL WHERE id=? AND status!='stopped'", params![mode, id]).map_err(e500)? == 0 {
                return Err(bad(format!("unknown or stopped agent {id}")));
            }
            // queued sessions of the other mode are dropped (running ones finish)
            let other = if mode == "mission" { "role!='core'" } else { "role='core'" };
            let _ = c.execute(&format!("UPDATE sessions SET status='interrupted', ended_at=?, exit_reason='agent mode changed' WHERE agent_id=? AND status='queued' AND {other} AND role NOT IN('lead','cos','thread')"), params![now(), id]);
            db::event(&c, "agent.mode", id.split('.').next(), Some(id), None, json!({"mode": mode}));
            db::audit(&c, "ceo", "agent.mode", &format!("{id} {mode}"));
            Ok(text(format!("{id} → mode {mode}{}", if mode == "mission" { " (persistent agent: runs on its mission without tasks; chat goes to it if it is the project root)" } else { "" })))
        }
        "task.list" => {
            let project = project_of(app, who, a)?;
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT id,status,agent_id,priority,attempts,title FROM tasks WHERE project_id=?1 AND (?2 IS NULL OR status=?2) ORDER BY CASE WHEN status IN('done','cancelled','rejected') THEN 1 ELSE 0 END, priority DESC, id LIMIT 100", params![project, s(a, "status")]).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("T{} [{}] p{} a{} {} — {}\n", r["id"], r["status"].as_str().unwrap_or(""), r["priority"], r["attempts"], r["agent_id"].as_str().unwrap_or("-"), r["title"].as_str().unwrap_or(""))).collect();
            Ok(json!({"text": if t.is_empty() { "(no tasks)".into() } else { t }, "tasks": rows}))
        }
        "task.show" => show(app, who, &format!("T{}", int(a, "id").ok_or_else(|| bad("missing id"))?)),
        "task.create" => {
            need(who, &["planner", "lead"])?;
            let project = project_of(app, who, a)?;
            let (title, goal, dod) = (req(a, "title")?, req(a, "goal")?, req(a, "dod")?);
            let pol = Policy::load(&cfg, &project);
            let c = app.db.lock().unwrap();
            let agent: String = match s(a, "agent") {
                Some(x) => if x.contains('.') { x.to_string() } else { format!("{project}.{x}") },
                None => {
                    let all: Vec<String> = c.prepare(&format!("SELECT id FROM agents WHERE project_id=? AND status!='stopped' AND name NOT IN ({})", crate::triggers::ROLES.iter().map(|r| format!("'{r}'")).collect::<Vec<_>>().join(","))).and_then(|mut st| Ok(st.query_map([&project], |r| r.get(0))?.flatten().collect())).map_err(e500)?;
                    if all.len() != 1 {
                        return Err(bad("missing --agent (project has several or no agents)"));
                    }
                    all[0].clone()
                }
            };
            let aname: String = c.query_row("SELECT name FROM agents WHERE id=? AND project_id=?", params![agent, project], |r| r.get(0)).map_err(|_| bad(format!("unknown agent {agent}")))?;
            if crate::triggers::ROLES.contains(&aname.as_str()) {
                return Err(bad(format!("{agent} is a role agent; assign tasks to an executor agent")));
            }
            let open: i64 = c.query_row("SELECT COUNT(*) FROM tasks WHERE agent_id=? AND status IN('ready','running','review','blocked')", [&agent], |r| r.get(0)).unwrap_or(0);
            if open >= pol.wip_limit as i64 {
                return Err(bad(format!("WIP limit reached for {agent} ({open}/{}): close, merge or cancel a task first", pol.wip_limit)));
            }
            let status = s(a, "status").unwrap_or("ready");
            if !["draft", "ready"].contains(&status) {
                return Err(bad("status at creation: draft | ready"));
            }
            c.execute(
                "INSERT INTO tasks(project_id,agent_id,title,goal,dod,refs,priority,status,max_attempts,created_by,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
                params![project, agent, title, goal, dod, s(a, "refs"), int(a, "priority").unwrap_or(3).clamp(1, 5), status, int(a, "max_attempts").unwrap_or(3).clamp(1, 10), who.name(), now(), now()],
            ).map_err(e500)?;
            let id = c.last_insert_rowid();
            db::event(&c, "task.ready", Some(&project), Some(&agent), Some(id), json!({}));
            db::audit(&c, &who.name(), "task.create", &format!("T{id}"));
            Ok(json!({"text": format!("T{id} created for {agent}"), "id": id}))
        }
        "task.update" => {
            need(who, &["planner", "lead"])?;
            let project = project_of(app, who, a)?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let c = app.db.lock().unwrap();
            c.query_row("SELECT 1 FROM tasks WHERE id=? AND project_id=?", params![id, project], |_| Ok(())).map_err(|_| bad(format!("T{id} not in {project}")))?;
            if let Some(p) = int(a, "priority") {
                c.execute("UPDATE tasks SET priority=?, updated_at=? WHERE id=?", params![p.clamp(1, 5), now(), id]).map_err(e500)?;
            }
            if let Some(st) = s(a, "status") {
                if !["cancelled", "ready"].contains(&st) {
                    return Err(bad("--status: cancelled | ready"));
                }
                c.execute("UPDATE tasks SET status=?, updated_at=? WHERE id=? AND status NOT IN('running','done')", params![st, now(), id]).map_err(e500)?;
            }
            if let Some(into) = int(a, "merge_into") {
                c.execute("UPDATE tasks SET status='cancelled', review_note=?, updated_at=? WHERE id=?", params![format!("merged into T{into}"), now(), id]).map_err(e500)?;
            }
            db::audit(&c, &who.name(), "task.update", &format!("T{id} {a}"));
            Ok(text(format!("T{id} updated")))
        }
        "task.review" => {
            need(who, &["critic"])?;
            let project = project_of(app, who, a)?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let accept = a["accept"].as_bool().unwrap_or(false);
            let reject = a["reject"].as_bool().unwrap_or(false);
            if accept == reject {
                return Err(bad("exactly one of --accept / --reject"));
            }
            let note = req(a, "note")?;
            if let Who::Sess { task, .. } = who {
                if *task != Some(id) {
                    return Err(forbid(format!("this critic session reviews T{} only", task.unwrap_or(0))));
                }
            }
            let c = app.db.lock().unwrap();
            let st: String = c.query_row("SELECT status FROM tasks WHERE id=? AND project_id=?", params![id, project], |r| r.get(0)).map_err(|_| bad(format!("T{id} not in {project}")))?;
            if st != "review" {
                return Err(bad(format!("T{id} is {st}, not review")));
            }
            let new = if accept {
                c.execute("UPDATE tasks SET status='done', review_note=?, updated_at=? WHERE id=?", params![note, now(), id]).map_err(e500)?;
                db::event(&c, "task.reviewed", Some(&project), None, Some(id), json!({"note": note}));
                "done"
            } else {
                db::event(&c, "review.failed", Some(&project), None, Some(id), json!({"note": note}));
                if crate::triggers::task_failed(&c, id, Some(note)) == "task.blocked" { "blocked" } else { "ready" }
            };
            db::audit(&c, &who.name(), "task.review", &format!("T{id} {new}"));
            Ok(text(format!("T{id} → {new}")))
        }
        "kb.verify" | "kb.reject" | "kb.promote" | "kb.archive" | "kb.merge" | "kb.edit" => {
            need(who, if matches!(cmd, "kb.verify" | "kb.reject") { &["critic", "gardener"] } else { &["gardener"] })?;
            let project = project_of(app, who, a)?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let ev = match who { Who::Sess { id, .. } => Some(format!("session {id}")), Who::Ceo => Some("ceo".into()) };
            let c = app.db.lock().unwrap();
            let r = match cmd {
                "kb.verify" => knowledge::set_status(&c, &cfg, &project, id, "verified", s(a, "evidence").map(|x| x.to_string()).or(ev).as_deref()),
                "kb.reject" => knowledge::set_status(&c, &cfg, &project, id, "rejected", None),
                "kb.archive" => knowledge::set_status(&c, &cfg, &project, id, "archived", None),
                "kb.promote" => match s(a, "scope") {
                    Some(sc) => knowledge::promote_scope(&c, &cfg, &project, id, sc),
                    None => knowledge::set_status(&c, &cfg, &project, id, "promoted", None),
                },
                "kb.merge" => knowledge::merge(&c, &project, id, int(a, "drop").ok_or_else(|| bad("missing <drop> id"))?, s(a, "body")),
                _ => knowledge::edit(&c, &project, id, s(a, "title"), s(a, "body"), s(a, "tags")),
            }
            .map_err(|e| bad(e.to_string()))?;
            db::audit(&c, &who.name(), cmd, &r);
            Ok(text(r))
        }
        "kpdb.list" | "kpdb.add" | "kpdb.seen" | "kpdb.fix" | "kpdb.win" | "kpdb.share" | "study.add" => {
            match cmd {
                "kpdb.list" => {}
                "study.add" => need(who, &["study"])?,
                _ => need(who, &["dream"])?,
            }
            let project = project_of(app, who, a)?;
            let (agent, sid) = match who { Who::Sess { agent, id, .. } => (agent.clone(), Some(id.as_str())), Who::Ceo => ("ceo".into(), None) };
            let c = app.db.lock().unwrap();
            let r = crate::growth::api(&c, &cfg, cmd, &project, &agent, sid, a).map_err(bad)?;
            if cmd != "kpdb.list" {
                db::audit(&c, &who.name(), cmd, &r);
            }
            Ok(text(r))
        }
        "kb.import" => {
            need(who, &[])?;
            let project = req(a, "project")?;
            let dir = std::path::PathBuf::from(req(a, "dir")?);
            let c = app.db.lock().unwrap();
            c.query_row("SELECT 1 FROM projects WHERE id=?", [project], |_| Ok(())).map_err(|_| bad(format!("unknown project {project}")))?;
            let r = knowledge::import_wiki(&c, project, &dir).map_err(|e| bad(e.to_string()))?;
            db::audit(&c, "ceo", "kb.import", &r);
            Ok(text(r))
        }
        "lib.import" => {
            need(who, &[])?;
            let dir = std::path::PathBuf::from(req(a, "dir")?);
            let c = app.db.lock().unwrap();
            let r = crate::library::import(&c, &dir, req(a, "collection")?, s(a, "tags").unwrap_or("")).map_err(|e| bad(e.to_string()))?;
            db::audit(&c, "ceo", "lib.import", &r);
            Ok(text(r))
        }
        "lib.search" => {
            use crate::library::Retriever;
            let c = app.db.lock().unwrap();
            let hits = crate::library::Fts5.search(&c, req(a, "q")?, s(a, "collection"), int(a, "k").unwrap_or(8).clamp(1, 30) as usize).map_err(e500)?;
            let t: String = hits.iter().map(|h| format!("{}\n", crate::library::render(h))).collect();
            Ok(json!({"text": if t.is_empty() { "(no match)".into() } else { t + "(cite: evidence type=file|url with the doc ref, or arxiv_id)" }, "hits": hits.iter().map(|h| json!({"doc": h.doc, "chunk": h.chunk, "title": h.title})).collect::<Vec<_>>()}))
        }
        "lib.show" => {
            let c = app.db.lock().unwrap();
            crate::library::show(&c, req(a, "ref")?).map_err(|e| bad(e.to_string()))
        }
        "digest.write" => {
            need(who, &["gardener", "cos"])?;
            let project = project_of(app, who, a)?;
            let body = req(a, "content")?;
            let kind = req(a, "kind")?;
            let c = app.db.lock().unwrap();
            let body = match kind {
                "exec" => match crate::views::digest_exec(&c, &project, body) {
                    Ok(b) => b,
                    Err(e) => return Ok(json!({"text": e, "rejected": true})),
                },
                "state" if body.split_whitespace().count() <= 400 => body.trim().to_string(),
                "state" => return Ok(json!({"text": "REJECTED: state digest ≤ 400 words", "rejected": true})),
                _ => return Err(bad("--kind exec | state")),
            };
            let sid = match who { Who::Sess { id, .. } => Some(id.clone()), _ => None };
            c.execute("INSERT INTO digests(project_id,kind,body,session_id,ts) VALUES(?,?,?,?,?)", params![project, kind, body, sid, now()]).map_err(e500)?;
            drop(c);
            crate::views::regenerate(app, &project);
            Ok(text(format!("ACCEPTED {kind} digest:\n{body}")))
        }
        "garden" => {
            need(who, &[])?;
            let project = req(a, "project")?;
            let c = app.db.lock().unwrap();
            if !crate::triggers::enqueue_role(&c, &cfg, project, "gardener", None, None) {
                return Err(bad(format!("no active {project}.gardener agent, or a gardener session is already queued")));
            }
            Ok(text(format!("gardener session queued for {project}")))
        }
        "brief.preview" => {
            need(who, &[])?;
            let project = req(a, "project")?.to_string();
            let role = s(a, "role").unwrap_or("executor").to_string();
            let agent = s(a, "agent").unwrap_or(&role).to_string();
            let c = app.db.lock().unwrap();
            let info = compiler::SessInfo { id: "preview".into(), role: role.clone(), project: project.clone(), agent_id: format!("{project}.{agent}"), agent_name: agent, task: int(a, "task"), model: s(a, "model").unwrap_or("local").into(), time_budget_s: Policy::load(&cfg, &project).time_budget_s(&role) };
            let (md, sizes, total) = compiler::assemble(compiler::build(&c, &cfg, &info), cfg.context.brief_max_tokens, &compiler::default_measure);
            Ok(json!({"text": md, "sizes": sizes, "total": total}))
        }
        "accept.run" => {
            let project = project_of(app, who, a)?;
            let res = crate::triggers::run_acceptance(app, &project, s(a, "check"));
            if res.is_empty() {
                return Ok(text(format!("no acceptance checks in projects/{project}/acceptance/")));
            }
            let t: String = res.iter().map(|(id, ok, tail)| format!("{} {id}{}\n", if *ok { "PASS" } else { "FAIL" }, if *ok { String::new() } else { format!("\n  {}", tail.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n  ")) })).collect();
            Ok(json!({"text": t, "results": res.iter().map(|(id, ok, _)| json!({"check": id, "passed": ok})).collect::<Vec<_>>()}))
        }
        "ask_ceo" => {
            let project = project_of(app, who, a)?;
            let opts: Vec<Value> = req(a, "options")?.split('|').map(|x| json!(x.trim())).filter(|x| x != "").collect();
            let q = json!({"question": req(a, "question")?, "options": opts, "recommendation": s(a, "recommend"), "default": s(a, "default"), "deadline_h": a["deadline_h"].as_f64().or_else(|| s(a, "deadline_h").and_then(|x| x.parse().ok()))});
            let c = app.db.lock().unwrap();
            let mut e = vec![];
            handoff::check_ask(&c, &project, &q, &mut e);
            if let Some(d) = s(a, "default") {
                if !opts.contains(&json!(d)) {
                    e.push("ask_ceo: --default must be one of the options".into());
                }
            }
            if !e.is_empty() {
                return Ok(json!({"text": format!("REJECTED: {}", e.join("; ")), "rejected": true}));
            }
            let (asker, task) = match who { Who::Sess { agent, task, .. } => (agent.clone(), *task), Who::Ceo => ("ceo".into(), None) };
            let id = handoff::insert_ask(&c, &project, &asker, task, &q, "question", task.map(|t| json!({"task": t})));
            Ok(text(format!("decision #{id} pending (CEO)")))
        }
        "decisions" => {
            need(who, &["cos"])?;
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT id,project_id,asked_by,kind,question,options,recommendation,default_option,deadline FROM decisions WHERE status='pending' ORDER BY deadline", []).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("#{} [{}] {} — {}\n   options {} · rec {} · default {} at {}\n", r["id"], r["project_id"].as_str().unwrap_or("-"), r["asked_by"].as_str().unwrap_or(""), r["question"].as_str().unwrap_or(""), r["options"].as_str().unwrap_or(""), r["recommendation"].as_str().unwrap_or("-"), r["default_option"].as_str().unwrap_or("-"), r["deadline"].as_str().unwrap_or("-"))).collect();
            Ok(json!({"text": if t.is_empty() { "(no pending decision)".into() } else { t }, "decisions": rows}))
        }
        "decide" => {
            need(who, &[])?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let c = app.db.lock().unwrap();
            let r = crate::triggers::resolve(&c, id, req(a, "option")?, "answered").map_err(bad)?;
            db::audit(&c, "ceo", "decide", &r);
            Ok(text(r))
        }
        "view" => {
            need(who, &[])?;
            crate::ui::view(app, a).map_err(bad)
        }
        "chat" => {
            need(who, &[])?;
            crate::ui::chat(app, s(a, "project"), req(a, "body")?, a["deep"].as_bool().unwrap_or(false) || s(a, "deep") == Some("true")).map(text).map_err(bad)
        }
        "chat.archive" => {
            need(who, &[])?;
            crate::ui::chat_archive(app, s(a, "project"), a["keep"].as_i64().unwrap_or(0)).map(text).map_err(bad)
        }
        "thread.open" => {
            need(who, &["cos", "planner", "lead"])?;
            let project = match who {
                Who::Sess { project, role, .. } if role != "cos" => Some(project.clone()),
                _ => s(a, "project").filter(|p| *p != "global").map(|x| x.to_string()),
            };
            let parts: Vec<String> = req(a, "participants")?.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
            let c = app.db.lock().unwrap();
            let id = crate::threads::open(&c, &cfg, &who.name(), project.as_deref(), req(a, "question")?, &parts, a["deadline_h"].as_f64().unwrap_or(6.0), a["auto"].as_bool().unwrap_or(false) && matches!(who, Who::Ceo)).map_err(bad)?;
            db::audit(&c, &who.name(), "thread.open", &format!("#{id}"));
            Ok(text(format!("thread #{id} opened: {} participant session(s) queued", parts.len())))
        }
        "thread.post" | "thread.synthesize" => {
            let Who::Sess { id, agent, .. } = who else { return Err(bad("sessions only")) };
            let t = int(a, "id").ok_or_else(|| bad("missing thread id"))?;
            let body = req(a, "content")?;
            let c = app.db.lock().unwrap();
            if cmd == "thread.post" {
                crate::threads::post(&c, t, agent, id, body).map(text).map_err(bad)
            } else {
                let v: Value = serde_json::from_str(body).map_err(|e| bad(format!("REJECTED: invalid JSON: {e}")))?;
                crate::threads::synthesize(&c, t, id, agent, &v).map(text).map_err(|e| bad(format!("REJECTED: {e}")))
            }
        }
        "thread.show" => {
            let c = app.db.lock().unwrap();
            let p = match who { Who::Sess { project, role, .. } if role != "cos" => Some(project.clone()), _ => s(a, "project").map(|x| x.to_string()) };
            Ok(crate::threads::list(&c, p.as_deref(), int(a, "id")))
        }
        "brief.morning" => {
            need(who, &[])?;
            let t = { crate::ui::morning_brief(&app.db.lock().unwrap(), &cfg) };
            if a["send"].as_bool().unwrap_or(false) {
                crate::ui::notify_key(app, Some(&format!("brief:manual:{}", ulid::Ulid::new())), "Brief du matin", &t);
            }
            Ok(text(t))
        }
        "kb.pin" | "kb.unpin" => {
            need(who, &[])?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let c = app.db.lock().unwrap();
            let n = c.execute("UPDATE knowledge SET pinned=?, updated_at=? WHERE id=?", params![(cmd == "kb.pin") as i64, now(), id]).map_err(e500)?;
            if n == 0 {
                return Err(bad(format!("K{id} not found")));
            }
            db::audit(&c, "ceo", cmd, &format!("K{id}"));
            Ok(text(format!("K{id} {}", if cmd == "kb.pin" { "pinned (always in briefs)" } else { "unpinned" })))
        }
        "purge" => {
            need(who, &[])?;
            Ok(text(crate::ui::purge(app)))
        }
        "maintenance" => {
            need(who, &[])?;
            crate::maintenance::run(app).ok_or_else(|| bad("maintenance already running"))
        }
        "guard" => {
            need(who, &[])?;
            let r = crate::guard::command(app, s(a, "op").unwrap_or("status"), int(a, "min").unwrap_or(30)).map_err(|e| bad(e.to_string()))?;
            app.reload_if_changed(); // an accepted hq.toml applies now
            Ok(r)
        }
        "wui.status" => {
            need(who, &["cos"])?;
            Ok(crate::wui::status(app))
        }
        "wui.url" => {
            need(who, &[])?;
            Ok(text(format!("http://{}/login?token={}", cfg.server.bind, app.ceo_token)))
        }
        "wui.rollback" => {
            need(who, &[])?;
            app.wui.lock().unwrap().rollback_req = Some("manual rollback (CEO)".into());
            Ok(text("rollback requested (hq wui status)"))
        }
        "wui.deploy" => {
            need(who, &["cos"])?;
            let sha = crate::wui::resolve_sha(app, req(a, "sha")?).map_err(bad)?;
            if let Who::Sess { project, agent, .. } = who {
                if !cfg.wui.auto_deploy {
                    let c = app.db.lock().unwrap();
                    let q = json!({"question": format!("Déployer la WUI {} ? ({})", &sha[..12], s(a, "note").unwrap_or("CoS")), "options": ["deploy", "reject"], "recommendation": "deploy", "default": "reject", "deadline_h": 24});
                    let id = handoff::insert_ask(&c, project, agent, None, &q, "wui_deploy", Some(json!({"action": "wui_deploy", "sha": sha})));
                    return Ok(text(format!("decision #{id} created: the CEO approves WUI deploys (wui.auto_deploy = false)")));
                }
            }
            let id = crate::wui::request(app, &sha, &format!("by {}", who.name())).map_err(bad)?;
            let until = std::time::Instant::now() + std::time::Duration::from_secs(cfg.wui.deploy_timeout_s + 30);
            loop {
                std::thread::sleep(std::time::Duration::from_millis(300));
                let st: String = app.db.lock().unwrap().query_row("SELECT status||' '||COALESCE(note,'') FROM wui_releases WHERE id=?", [id], |r| r.get(0)).unwrap_or_default();
                if !st.starts_with("requested") && !st.starts_with("deploying") {
                    let ok = st.starts_with("live");
                    return Ok(json!({"text": format!("release #{id}: {st}"), "ok": ok, "rejected": !ok}));
                }
                if std::time::Instant::now() > until {
                    return Ok(text(format!("release #{id} still deploying (hq wui status)")));
                }
            }
        }
        "milestone.list" => {
            let project = project_of(app, who, a)?;
            let c = app.db.lock().unwrap();
            crate::triggers::sync_milestones(&c, &cfg, &project);
            let rows = db::query_json(&c, "SELECT id,ord,status,title,goal,exit_checks FROM milestones WHERE project_id=? ORDER BY ord", [&project]).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("#{} [{}] {} — {} · checks {}\n", r["id"], r["status"].as_str().unwrap_or(""), r["title"].as_str().unwrap_or(""), r["goal"].as_str().unwrap_or(""), r["exit_checks"].as_str().unwrap_or(""))).collect();
            Ok(json!({"text": if t.is_empty() { "(no milestone in milestones.md)".into() } else { t }, "milestones": rows}))
        }
        "milestone.activate" => {
            need(who, &[])?;
            let project = project_of(app, who, a)?;
            let id = int(a, "id").ok_or_else(|| bad("missing id"))?;
            let c = app.db.lock().unwrap();
            crate::triggers::sync_milestones(&c, &cfg, &project);
            if !crate::triggers::activate(&c, &project, id) {
                return Err(bad(format!("milestone #{id} not in {project}")));
            }
            db::audit(&c, "ceo", "milestone.activate", &format!("{project} #{id}"));
            Ok(text(format!("milestone #{id} active")))
        }
        "milestone.propose" => {
            // planner: CEO decision "apply" (applied by default after 12 h); lead (acting on the CEO's chat): applied now
            need(who, &["planner", "lead"])?;
            let project = project_of(app, who, a)?;
            let md = req(a, "text")?;
            let c = app.db.lock().unwrap();
            let e = crate::triggers::check_milestones(&c, &project, md);
            if !e.is_empty() {
                return Ok(json!({"text": format!("REJECTED: {}", e.join("; ")), "rejected": true}));
            }
            let path = cfg.project_dir(&project).join("milestones.md");
            let trash = cfg.var().join("trash");
            if who.role() == "lead" || matches!(who, Who::Ceo) {
                let r = crate::triggers::apply_milestones(&c, &project, &path, &trash, md).map_err(bad)?;
                db::audit(&c, &who.name(), "milestone.propose", &format!("{project}: applied"));
                return Ok(text(r));
            }
            let (asker, task) = match who { Who::Sess { agent, task, .. } => (agent.clone(), *task), Who::Ceo => ("ceo".into(), None) };
            let q = json!({"question": format!("Nouveaux jalons proposés pour {project} ({} jalons) : appliquer ?", crate::triggers::parse_milestones(md).len()), "options": ["apply", "reject"], "recommendation": "apply", "default": "apply", "deadline_h": 12});
            let id = handoff::insert_ask(&c, &project, &asker, task, &q, "milestones", Some(json!({"action": "milestones_apply", "text": md, "path": path, "trash": trash})));
            Ok(text(format!("decision #{id}: milestones proposal pending (applied by default in 12 h)")))
        }
        "project.set" => {
            need(who, &[])?;
            let project = req(a, "project")?;
            let act = req(a, "action")?;
            let c = app.db.lock().unwrap();
            c.query_row("SELECT 1 FROM projects WHERE id=?", [project], |_| Ok(())).map_err(|_| bad(format!("unknown project {project}")))?;
            let policy = |key: &str, val: &str| -> Result<(), (StatusCode, String)> { 
                let f = cfg.project_dir(project).join("policy.yaml");
                crate::guard::scan(&c, &cfg, false);
                crate::config::set_policy_key(&f, key, val).map_err(e500)?;
                crate::guard::record(&c, &cfg.paths.root, &f);
                Ok(())
            };
            if act == "delete" {
                if s(a, "value") != Some(project) {
                    return Err(bad(format!("to delete, confirm with the slug: hq project delete {project} --confirm {project}")));
                }
                drop(c);
                return crate::ui::delete_project(app, project).map(text).map_err(bad);
            }
            match act {
                "pause" | "resume" | "archive" => {
                    let st = match act { "pause" => "paused", "resume" => "active", _ => "archived" };
                    c.execute("UPDATE projects SET status=? WHERE id=?", params![st, project]).map_err(e500)?;
                }
                "priority" => {
                    let v = int(a, "value").filter(|v| (1..=5).contains(v)).ok_or_else(|| bad("priority: 1..5"))?;
                    c.execute("UPDATE projects SET priority=? WHERE id=?", params![v, project]).map_err(e500)?;
                    policy("priority", &v.to_string())?;
                }
                "urgent" => {
                    let on = matches!(req(a, "value")?, "on" | "true" | "1");
                    policy("urgent", if on { "true" } else { "false" })?;
                }
                "budget" => {
                    let v = s(a, "value").and_then(|v| v.parse::<f64>().ok()).filter(|v| (0.0..=100.0).contains(v)).ok_or_else(|| bad("budget: USD/day, 0..100"))?;
                    policy("budget_usd_per_day", &format!("{v:.2}"))?;
                    db::event(&c, "budget.changed", Some(project), None, None, json!({"usd": v}));
                }
                "route" => {
                    // value "role=alias1,alias2" — the models a role tries, in order (the CEO's cost/quality lever)
                    let v = req(a, "value")?;
                    let (role, list) = v.split_once('=').ok_or_else(|| bad("route: role=model1,model2"))?;
                    let role = role.trim();
                    if !["planner", "critic", "executor", "gardener", "lead", "thread", "synthesizer", "unblock", "strategy", "study", "dream"].contains(&role) {
                        return Err(bad(format!("route: unknown role {role}")));
                    }
                    let models: Vec<&str> = list.split(',').map(str::trim).filter(|x| !x.is_empty()).collect();
                    if let Some(m) = models.iter().find(|m| !cfg.models.contains_key(**m)) {
                        return Err(bad(format!("route: unknown model {m}")));
                    }
                    if models.is_empty() && role != "unblock" {
                        return Err(bad("route: at least one model"));
                    }
                    policy(&format!("routing.{role}"), &format!("[{}]", models.join(", ")))?;
                }
                _ => return Err(bad("action: pause | resume | archive | priority | urgent | budget | route")),
            }
            db::audit(&c, "ceo", "project.set", &format!("{project} {act} {}", a["value"]));
            Ok(text(format!("{project}: {act} {}", a["value"].as_str().map(|x| x.to_string()).unwrap_or_else(|| a["value"].to_string()).replace("null", ""))))
        }
        "hq.set" => {
            // the few hq.toml keys the CEO tunes from the WUI: holding budget, peak windows of a paid resource
            need(who, &[])?;
            let key = req(a, "key")?;
            let val = req(a, "value")?;
            let (sec, k, lit) = match key {
                "budget" => {
                    let v = val.parse::<f64>().ok().filter(|v| (0.0..=500.0).contains(v)).ok_or_else(|| bad("budget: USD/day, 0..500"))?;
                    ("budget", "usd_per_day_total".to_string(), format!("{v:.2}"))
                }
                k if k.starts_with("peak.") => {
                    let res = &k[5..];
                    let ws: Vec<String> = val.split([',', ';', '\n']).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect();
                    for w in &ws {
                        let (span, zone) = w.split_once('@').unwrap_or((w, "UTC"));
                        if zone.parse::<chrono_tz::Tz>().is_err() || !span.contains('-') {
                            return Err(bad(format!("window «{w}»: HH:MM-HH:MM@Zone/City")));
                        }
                    }
                    ("peak_windows", res.to_string(), json!(ws).to_string())
                }
                _ => return Err(bad("key: budget | peak.<resource>")),
            };
            {
                let c = app.db.lock().unwrap();
                crate::guard::scan(&c, &cfg, false);
                crate::config::set_toml_key(&app.cfg_path, sec, &k, &lit).map_err(|e| bad(e.to_string()))?;
                crate::guard::record(&c, &cfg.paths.root, &app.cfg_path);
            }
            app.reload_if_changed();
            let c = app.db.lock().unwrap();
            if sec == "budget" {
                db::event(&c, "budget.changed", None, None, None, json!({"usd": lit}));
            }
            db::audit(&c, "ceo", "hq.set", &format!("{key} = {lit}"));
            Ok(text(format!("{key} = {lit}")))
        }
        "agent.set" => {
            let id = req(a, "id")?;
            if let Who::Sess { project, role, agent, .. } = who {
                // a mission agent runs its own sub-agents (pause/resume/stop), never anyone else
                if role == crate::cognitive::ROLE {
                    let id = if id.contains('.') { id.to_string() } else { format!("{project}.{id}") };
                    if !["pause", "resume", "stop"].contains(&req(a, "action")?) || !crate::delegation::is_descendant(&app.db.lock().unwrap(), agent, &id) {
                        return Err(forbid("mission agent: only `hq agent pause|resume|stop <your sub-agent>`"));
                    }
                } else
                // a project lead runs its team: pause/resume its own agents (pause_after_failures re-pauses a hopeless one)
                if !["planner", "lead"].contains(&role.as_str()) || !id.starts_with(&format!("{project}.")) || !["pause", "resume"].contains(&req(a, "action")?) {
                    return Err(forbid("planner/lead: only `hq agent pause|resume <project>.<agent>` of its own project"));
                }
            }
            let full;
            let id = if !id.contains('.') && matches!(who, Who::Sess { .. }) {
                full = format!("{}.{id}", project_of(app, who, a)?);
                full.as_str()
            } else {
                id
            };
            if req(a, "action")? == "runtime" {
                let rt = s(a, "value").filter(|v| ["pi", "script", "hermes"].contains(v)).ok_or_else(|| bad("runtime: pi | script | hermes"))?;
                let c = app.db.lock().unwrap();
                if c.execute("UPDATE agents SET runtime=? WHERE id=?", params![rt, id]).map_err(e500)? == 0 {
                    return Err(bad(format!("unknown agent {id}")));
                }
                db::audit(&c, "ceo", "agent.runtime", &format!("{id} {rt}"));
                return Ok(text(format!("{id} runtime → {rt}")));
            }
            let st = match req(a, "action")? { "pause" => "paused", "resume" => "active", "stop" => "stopped", _ => return Err(bad("action: pause | resume | stop | runtime")) };
            let c = app.db.lock().unwrap();
            let by = if matches!(who, Who::Ceo) { "CEO".to_string() } else { who.name() };
            let n = c.execute("UPDATE agents SET status=?1, pause_reason=CASE WHEN ?1='paused' THEN ?3 ELSE NULL END WHERE id=?2 AND status!='stopped'", params![st, id, by]).map_err(e500)?;
            if n == 0 {
                return Err(bad(format!("unknown or stopped agent {id}")));
            }
            db::audit(&c, &who.name(), "agent.set", &format!("{id} {st}"));
            if st == "active" {
                let project: Option<String> = c.query_row("SELECT project_id FROM agents WHERE id=?", [&id], |r| r.get(0)).ok();
                db::event(&c, "agent.resumed", project.as_deref(), Some(&id), None, json!({"by": by}));
            }
            Ok(text(format!("{id} → {st}")))
        }
        "pause_all" | "resume_all" => {
            need(who, &[])?;
            let f = cfg.var().join("PAUSED");
            if cmd == "pause_all" { std::fs::write(&f, now()).map_err(e500)? } else { let _ = std::fs::remove_file(&f); }
            db::audit(&app.db.lock().unwrap(), "ceo", cmd, "");
            Ok(text(if cmd == "pause_all" { "paused: no new session starts (running ones finish)" } else { "resumed" }))
        }
        "kb.add" => {
            let project = project_of(app, who, a)?;
            let agent = match who { Who::Sess { agent, .. } => agent.clone(), Who::Ceo => s(a, "agent").map(|x| x.to_string()).unwrap_or_else(|| format!("{project}.ceo")) };
            let sid = match who { Who::Sess { id, .. } => Some(id.as_str()), _ => None };
            let c = app.db.lock().unwrap();
            let id = knowledge::add(&c, &project, &agent, sid, req(a, "kind")?, req(a, "title")?, s(a, "body").unwrap_or(""), s(a, "tags").unwrap_or("")).map_err(|e| bad(e.to_string()))?;
            Ok(json!({"text": format!("K{id} added (draft)"), "id": id}))
        }
        "kb.search" => {
            let project = project_of(app, who, a)?;
            let agent = match who { Who::Sess { agent, .. } => agent.clone(), Who::Ceo => String::new() };
            let c = app.db.lock().unwrap();
            let hits = knowledge::search(&c, &project, &agent, req(a, "q")?, s(a, "kind"), int(a, "k").unwrap_or(10) as usize).map_err(e500)?;
            let t: String = hits.iter().map(|h| format!("{}\n", knowledge::render(h))).collect();
            Ok(json!({"text": if t.is_empty() { "(no match)".into() } else { t }, "hits": knowledge::hits_json(&hits)}))
        }
        "kb.show" => show(app, who, &format!("K{}", int(a, "id").ok_or_else(|| bad("missing id"))?)),
        "state.get" => {
            let project = project_of(app, who, a)?;
            let c = app.db.lock().unwrap();
            let rows = db::query_json(&c, "SELECT key,value,updated_by,updated_at FROM state WHERE project_id=?1 AND (?2 IS NULL OR key=?2) ORDER BY key", params![project, s(a, "key")]).map_err(e500)?;
            let t: String = rows.iter().map(|r| format!("{} = {}\n", r["key"].as_str().unwrap_or(""), r["value"].as_str().unwrap_or(""))).collect();
            Ok(json!({"text": if t.is_empty() { "(empty)".into() } else { t }, "state": rows}))
        }
        "state.set" => {
            let project = project_of(app, who, a)?;
            let (k, v) = (req(a, "key")?, a["value"].as_str().unwrap_or(""));
            if let Who::Sess { role, agent, .. } = who {
                let name = agent.split_once('.').map(|x| x.1).unwrap_or(agent);
                if !matches!(role.as_str(), "planner" | "gardener") && !k.starts_with(&format!("{name}.")) {
                    return Err(forbid(format!("role {role} may only set keys prefixed '{name}.'")));
                }
            }
            let c = app.db.lock().unwrap();
            c.execute("INSERT OR REPLACE INTO state(project_id,key,value,updated_by,updated_at) VALUES(?,?,?,?,?)", params![project, k, v, who.name(), now()]).map_err(e500)?;
            Ok(text(format!("{k} set")))
        }
        "msg.send" => {
            let project = project_of(app, who, a)?;
            let to = req(a, "to")?;
            let body = req(a, "body")?;
            let max = if matches!(who.role(), "cos" | "lead" | "core") { 2000 } else { 400 };
            if body.chars().count() > max {
                return Err(bad(format!("message: max {max} chars")));
            }
            let (kind, from) = match who { Who::Ceo => ("ceo", "ceo".to_string()), Who::Sess { agent, .. } => ("agent", agent.clone()) };
            let to_agent = if to == "ceo" || to == "cos" { to.to_string() } else if to.contains('.') { to.to_string() } else { format!("{project}.{to}") };
            let c = app.db.lock().unwrap();
            if to != "ceo" && to != "cos" && c.query_row("SELECT 1 FROM agents WHERE id=?", [&to_agent], |_| Ok(())).is_err() {
                return Err(bad(format!("unknown recipient {to}")));
            }
            let to_project = if to_agent.contains('.') { to_agent.split('.').next().unwrap_or(&project).to_string() } else { project.clone() };
            c.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,to_agent,kind,body) VALUES(?,?,?,?,?,'message',?)", params![now(), kind, from, to_project, to_agent, body]).map_err(e500)?;
            let mid = c.last_insert_rowid();
            db::event(&c, "msg.to", Some(&project), Some(&to_agent), None, json!({"message": mid, "from": from}));
            drop(c);
            crate::cognitive::steer(app, |l| l.agent == to_agent, &format!("HQ: message M{mid} from {from}: {body}"));
            Ok(text(format!("sent to {to_agent}")))
        }
        "handoff.template" => {
            let Who::Sess { task, .. } = who else { return Err(bad("sessions only")) };
            Ok(json!({"text": serde_json::to_string_pretty(&handoff::template_for(*task, who.role())).unwrap_or_default()}))
        }
        "handoff.submit" => {
            let Who::Sess { id, role, project, agent, task } = who else { return Err(bad("sessions only")) };
            let content = req(a, "content")?;
            let name = agent.split_once('.').map(|x| x.1).unwrap_or(agent);
            let sess = handoff::Sess { id, role, project, agent_id: agent, agent_name: name, task: *task };
            // repair what can be repaired (lengths, counts) rather than reject: rejections at a full context lose sessions
            let (content, fixed) = match serde_json::from_str::<Value>(content) {
                Ok(mut v) => {
                    let n = handoff::repair(&mut v, role, &cfg);
                    (v.to_string(), n)
                }
                Err(_) => (content.to_string(), vec![]),
            };
            let c = app.db.lock().unwrap();
            match handoff::validate(&c, &cfg, &sess, &content) {
                Ok(v) => {
                    handoff::store(&c, id, &v);
                    drop(c);
                    if let Some(l) = app.live.lock().unwrap().get_mut(id) {
                        l.accepted = true;
                    }
                    let note = if fixed.is_empty() { String::new() } else { format!(" (kernel repaired: {})", fixed.join("; ")) };
                    Ok(json!({"text": format!("ACCEPTED{note} — stop now."), "accepted": true}))
                }
                Err(errs) => {
                    drop(c);
                    let mut live = app.live.lock().unwrap();
                    if let Some(l) = live.get_mut(id) {
                        l.rejects += 1;
                        if l.rejects >= cfg.sessions.max_handoff_rejects {
                            l.kill = Some(format!("handoff loop ({} rejected submissions)", l.rejects));
                        }
                    }
                    Ok(json!({"text": format!("REJECTED: {}", errs.join("; ")), "rejected": true, "reasons": errs}))
                }
            }
        }
        _ => Err((StatusCode::NOT_FOUND, format!("unknown command {cmd}"))),
    }
}

fn show(app: &App, who: &Who, r: &str) -> R {
    let cfg = app.cfg();
    let scope = match who { Who::Sess { project, .. } => Some(project.clone()), Who::Ceo => None };
    let c = app.db.lock().unwrap();
    let in_scope = |p: Option<&str>| scope.as_deref().map_or(true, |s| p == Some(s));
    let (kind, rest) = r.split_at(1.min(r.len()));
    let v = match (kind, rest) {
        ("T", id) if id.parse::<i64>().is_ok() => {
            let v = db::one_json(&c, "SELECT * FROM tasks WHERE id=?", [id]).map_err(e500)?.ok_or_else(|| bad("not found"))?;
            if !in_scope(v["project_id"].as_str()) {
                return Err(forbid("other project"));
            }
            v
        }
        ("K", id) if id.parse::<i64>().is_ok() => knowledge::show(&c, id.parse().unwrap()).map_err(|e| bad(e.to_string()))?,
        ("S", id) | ("H", id) => {
            let mut v = db::one_json(&c, "SELECT * FROM sessions WHERE id=?", [id]).map_err(e500)?.ok_or_else(|| bad("not found"))?;
            if !in_scope(v["project_id"].as_str()) {
                return Err(forbid("other project"));
            }
            let h = crate::maintenance::handoff(&c, &app.cfg(), id);
            v["handoff"] = h.and_then(|h| serde_json::from_str(&h).ok()).unwrap_or(Value::Null);
            v
        }
        _ => {
            let project = scope.clone().ok_or_else(|| bad("ref: T<id> | K<id> | S<session> (state/charter need a session)"))?;
            drop(c);
            return match r {
                "state" => dispatch(app, who, "state.get", &json!({})),
                "charter" => Ok(text(std::fs::read_to_string(cfg.project_dir(&project).join("charter.md")).unwrap_or_default())),
                "mission" => {
                    let (v, t) = crate::cognitive::mission(&app.db.lock().unwrap(), &cfg, &project);
                    Ok(text(format!("Mission version {v} (charter.md, CEO-owned)\n\n{t}")))
                }
                "checkpoint" => dispatch(app, who, "checkpoint.show", &json!({})),
                "directives" => dispatch(app, who, "directive.list", &json!({})),
                "help" => Ok(text(compiler::cheatsheet(who.role()))),
                _ => Err(bad("ref: T<id> | K<id> | S<session> | state | charter | mission | checkpoint | directives | help")),
            };
        }
    };
    Ok(json!({"text": serde_json::to_string_pretty(&v).unwrap_or_default(), "data": v}))
}

/// Copy templates/<t>/ into a new project dir (README.md of the template excluded), with placeholder substitution.
fn copy_template(from: &std::path::Path, to: &std::path::Path, subs: &[(&str, &str)]) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)?.flatten() {
        let (src, name) = (e.path(), e.file_name());
        let dst = to.join(&name);
        if src.is_dir() {
            copy_template(&src, &dst, subs)?;
        } else if !(name == "README.md" && from.join("policy.yaml").exists()) {
            match std::fs::read_to_string(&src) {
                Ok(mut t) => {
                    for (k, v) in subs {
                        t = t.replace(k, v);
                    }
                    std::fs::write(&dst, t)?;
                }
                Err(_) => {
                    std::fs::copy(&src, &dst)?;
                }
            }
            std::fs::set_permissions(&dst, std::fs::metadata(&src)?.permissions())?;
        }
    }
    Ok(())
}

/// Replace the body of `## <title>` in a markdown text (appended if absent).
fn set_section(t: &str, title: &str, body: &str) -> String {
    let mut out = String::new();
    let (mut skip, mut done) = (false, false);
    for l in t.lines() {
        if l.starts_with("## ") {
            if skip {
                skip = false;
            }
            if l[3..].trim().eq_ignore_ascii_case(title) {
                out.push_str(&format!("{l}\n{}\n\n", body.trim_end()));
                skip = true;
                done = true;
                continue;
            }
        }
        if !skip {
            out.push_str(l);
            out.push('\n');
        }
    }
    if !done {
        out.push_str(&format!("\n## {title}\n{}\n", body.trim_end()));
    }
    out
}
