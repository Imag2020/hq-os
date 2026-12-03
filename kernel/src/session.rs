//! Session lifecycle (§8): prepare dir + brief, spawn runtime (pi | script), supervise guards, finish.
use crate::app::{App, Live};
use crate::compiler::{self, SessInfo};
use crate::config::Policy;
use crate::db::{self, now};
use crate::handoff;
use anyhow::{anyhow, Result};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

struct Prepared {
    info: SessInfo,
    runtime: String,
    dir: PathBuf,
    work: PathBuf,
    env: HashMap<String, String>,
    token: String,
}

fn prepare(app: &App, sid: &str, alias: &str) -> Result<Prepared> {
    let cfg = app.cfg();
    let c = app.db.lock().unwrap();
    let (project, agent_id, role, task): (String, String, String, Option<i64>) =
        c.query_row("SELECT project_id,agent_id,role,task_id FROM sessions WHERE id=?", [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    let (agent_name, runtime): (String, String) = c.query_row("SELECT name,runtime FROM agents WHERE id=?", [&agent_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let pol = Policy::load(&cfg, &project);
    let info = SessInfo { id: sid.into(), role: role.clone(), project: project.clone(), agent_id: agent_id.clone(), agent_name: agent_name.clone(), task, model: alias.into(), time_budget_s: pol.time_budget_s(&role) };
    let dir = cfg.var().join("sessions").join(sid);
    std::fs::create_dir_all(&dir)?;
    // RUN.md = constant loop prompt + role prompt (+ project override)
    let p = cfg.paths.root.join("prompts");
    // core sessions (mission agents): the universal Cognitive Core prompt only, identical for every project
    let core = role == crate::cognitive::ROLE;
    let mut run = std::fs::read_to_string(p.join(if core { "CORE.md" } else { "RUN.md" })).map_err(|e| anyhow!("prompts/{}: {e}", if core { "CORE.md" } else { "RUN.md" }))?;
    for f in [p.join("roles").join(format!("{role}.md")), cfg.project_dir(&project).join("prompts/roles").join(format!("{role}.md"))] {
        if core {
            break;
        }
        if let Ok(t) = std::fs::read_to_string(f) {
            run.push_str("\n\n");
            run.push_str(t.trim());
        }
    }
    std::fs::write(dir.join("RUN.md"), &run)?;
    crate::triggers::sync_milestones(&c, &cfg, &project);
    // BRIEF.md (tokenizer of the local model when available, heuristic otherwise)
    let blocks = compiler::build(&c, &cfg, &info);
    let tok_url = cfg.models.get(alias).and_then(|m| m.tokenize_url.clone());
    let measure = move |s: &str| -> u64 {
        if let Some(u) = &tok_url {
            if let Ok(r) = reqwest::blocking::Client::new().post(u).timeout(Duration::from_secs(3)).json(&json!({"content": s})).send() {
                if let Ok(v) = r.json::<Value>() {
                    if let Some(a) = v["tokens"].as_array() {
                        return a.len() as u64;
                    }
                }
            }
        }
        compiler::default_measure(s)
    };
    let max = if core { crate::cognitive::brief_max(&c, &cfg, &info) } else { cfg.context.brief_max_tokens };
    let (md, sizes, total) = compiler::assemble(blocks, max, &measure);
    std::fs::write(dir.join("BRIEF.md"), &md)?;
    std::fs::write(dir.join("handoff.template.json"), serde_json::to_string_pretty(&handoff::template_for(task, &role))?)?;
    let model_name = app.probed.lock().unwrap().get(alias).map(|p| p.2.clone()).filter(|n| !n.is_empty()).or_else(|| cfg.models.get(alias).map(|m| m.model.clone())).unwrap_or_default();
    crate::progress::stamp_model(&c, sid, &model_name);
    if core {
        let _ = c.execute("UPDATE sessions SET seen_msg=(SELECT COALESCE(MAX(id),0) FROM messages), seen_ev=(SELECT COALESCE(MAX(id),0) FROM events) WHERE id=?", [sid]);
        let (v, _) = crate::cognitive::mission(&c, &cfg, &project);
        c.execute("UPDATE sessions SET mission_version=? WHERE id=?", params![v, sid])?;
        std::fs::write(dir.join("checkpoint.json"), serde_json::to_string_pretty(&crate::cognitive::last_checkpoint(&c, &agent_id).map(|x| x.3).unwrap_or_else(crate::cognitive::checkpoint_template))?)?;
    }
    let token = crate::app::random_token();
    let work = cfg.project_dir(&project).join("work");
    let mut env: HashMap<String, String> = HashMap::new();
    let exe_dir = app.exe.parent().map(|p| p.display().to_string()).unwrap_or_default();
    env.insert("PATH".into(), format!("{exe_dir}:{}", std::env::var("PATH").unwrap_or_default()));
    for k in ["HOME", "LANG", "USER", "SHELL", "TERM", "TZ"] {
        if let Ok(v) = std::env::var(k) {
            env.insert(k.into(), v);
        }
    }
    env.insert("HQ_API".into(), format!("http://{}", cfg.server.bind));
    env.insert("HQ_SESSION".into(), sid.into());
    env.insert("HQ_TOKEN".into(), token.clone());
    env.insert("HQ_SESSION_DIR".into(), dir.display().to_string());
    env.insert("HQ_PROJECT".into(), project.clone());
    env.insert("HQ_AGENT".into(), agent_name.clone());
    env.insert("HQ_ROLE".into(), role.clone());
    if let Ok(Some(t)) = c.query_row("SELECT thread_id FROM sessions WHERE id=?", [sid], |r| r.get::<_, Option<i64>>(0)) {
        env.insert("HQ_THREAD".into(), t.to_string());
    }
    env.insert("HQ_MODEL".into(), alias.into());
    if let Some(t) = task {
        env.insert("HQ_TASK".into(), t.to_string());
    }
    env.insert("OPENAI_BASE_URL".into(), format!("http://{}/v1", cfg.server.gateway_bind));
    env.insert("OPENAI_API_KEY".into(), token.clone());
    for k in &pol.env_allow {
        if let Some(v) = app.env.get(k).cloned().or_else(|| std::env::var(k).ok()) {
            env.insert(k.clone(), v);
        }
    }
    c.execute(
        "UPDATE sessions SET status='running', model=?, runtime=?, started_at=?, brief_tokens=?, brief_blocks=?, dir=? WHERE id=?",
        params![alias, runtime, now(), total, sizes.to_string(), dir.display().to_string(), sid],
    )?;
    if let (Some(t), "executor") = (task, role.as_str()) {
        c.execute("UPDATE tasks SET status='running', updated_at=? WHERE id=?", params![now(), t])?;
    }
    Ok(Prepared { info, runtime, dir, work, env, token })
}

/// MCP servers of a mission session (policy `mcp`, servers of hq.toml): Pi `mcp.json` in the private agent dir and the
/// token variables it references. Returns None when the session has no MCP server (Pi then runs with --no-mcp).
pub fn mcp_config(cfg: &crate::config::Config, env: &HashMap<String, String>, role: &str, project: &str, vision: bool) -> Option<(Value, Vec<(String, String)>)> {
    if role != crate::cognitive::ROLE {
        return None;
    }
    let pol = Policy::load(cfg, project);
    let mut servers = serde_json::Map::new();
    let mut vars = vec![];
    for name in &pol.mcp {
        let Some(m) = cfg.mcp.get(name) else { continue };
        let mut e = json!({"url": m.url, "exposure": m.exposure, "timeout": m.timeout_s});
        if !m.description.is_empty() {
            e["description"] = json!(m.description);
        }
        if let Some(k) = &m.token_env {
            let var = format!("HQ_MCP_{}_TOKEN", name.to_uppercase().replace('-', "_"));
            if let Some(v) = env.get(k).cloned().or_else(|| std::env::var(k).ok()) {
                vars.push((var.clone(), v));
            }
            e["headers"] = json!({"Authorization": format!("Bearer ${{{var}}}")});
        }
        if !vision && !m.vision_tools.is_empty() {
            e["toolExposure"] = json!(m.vision_tools.iter().map(|t| (t.clone(), json!("hidden"))).collect::<serde_json::Map<_, _>>());
        }
        servers.insert(name.clone(), e);
    }
    if servers.is_empty() {
        return None;
    }
    Some((json!({"mcpServers": servers, "autoEnableCodemode": false}), vars))
}

/// Pi: private agent dir with a provider `hq` that points at the gateway (Pi never sees real keys).
fn pi_config(app: &App, p: &Prepared) -> Result<PathBuf> {
    let cfg = app.cfg();
    let pd = p.dir.join("pi");
    std::fs::create_dir_all(&pd)?;
    let m = cfg.models.get(&p.info.model).ok_or_else(|| anyhow!("unknown model {}", p.info.model))?;
    let mut compat = json!({"supportsDeveloperRole": false, "supportsStore": false, "supportsReasoningEffort": false, "maxTokensField": "max_tokens"});
    if m.reasoning {
        compat["requiresReasoningContentOnAssistantMessages"] = json!(true);
        compat["thinkingFormat"] = json!("deepseek");
    }
    let models = json!({"providers": {"hq": {
        "baseUrl": format!("http://{}/v1", cfg.server.gateway_bind), "api": "openai-completions", "apiKey": p.token, "compat": compat,
        "models": [{"id": p.info.model, "name": format!("hq {}", p.info.model), "reasoning": m.reasoning, "contextWindow": m.limit(), "input": if m.vision { json!(["text", "image"]) } else { json!(["text"]) },
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}}]}}});
    std::fs::write(pd.join("models.json"), serde_json::to_string_pretty(&models)?)?;
    std::fs::write(pd.join("settings.json"), r#"{"compaction":{"enabled":false}}"#)?;
    if let Some((mcp, _)) = mcp_config(&cfg, &app.env, &p.info.role, &p.info.project, m.vision) {
        std::fs::write(pd.join("mcp.json"), serde_json::to_string_pretty(&mcp)?)?;
    }
    Ok(pd)
}

fn kill_group(pid: Option<u32>, sig: i32) {
    if let Some(pid) = pid {
        unsafe {
            libc::kill(-(pid as i32), sig);
        }
    }
}

pub async fn run(app: Arc<App>, sid: String, alias: String) {
    let a2 = app.clone();
    let (s2, al2) = (sid.clone(), alias.clone());
    let prep = match tokio::task::spawn_blocking(move || prepare(&a2, &s2, &al2)).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return fail_start(&app, &sid, &format!("{e:#}")),
        Err(e) => return fail_start(&app, &sid, &format!("{e}")),
    };
    let cfg = app.cfg();
    let (steer_tx, mut steer_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    app.live.lock().unwrap().insert(
        sid.clone(),
        Live {
            token: prep.token.clone(),
            role: prep.info.role.clone(),
            project: prep.info.project.clone(),
            agent: prep.info.agent_id.clone(),
            task: prep.info.task,
            model: alias.clone(),
            dir: prep.dir.clone(),
            last_activity: Instant::now(),
            last_ctx: 0,
            kill: None,
            rejects: 0,
            accepted: false,
            closing: 0,
            steer: Some(steer_tx),
        },
    );
    let mut cmd;
    let pi = prep.runtime == "pi";
    if pi {
        let pd = match pi_config(&app, &prep) {
            Ok(p) => p,
            Err(e) => return finish(&app, &sid, "error", &format!("pi config: {e:#}"), &[]).await,
        };
        cmd = Command::new(&cfg.runtime.pi_bin);
        cmd.args(["--model", &format!("hq/{alias}"), "--mode", "rpc", "--no-session", "--offline", "-nc"]);
        let vision = cfg.models.get(&alias).map_or(false, |m| m.vision);
        match mcp_config(&cfg, &app.env, &prep.info.role, &prep.info.project, vision) {
            Some((_, vars)) => {
                cmd.env_clear().envs(&prep.env).envs(vars);
            }
            None => {
                cmd.arg("--no-mcp");
                cmd.env_clear().envs(&prep.env);
            }
        }
        cmd.env("PI_CODING_AGENT_DIR", pd).env("PI_OFFLINE", "1");
    } else {
        let script = cfg.project_dir(&prep.info.project).join("agents").join(format!("{}.sh", prep.info.agent_name));
        cmd = Command::new("bash");
        cmd.arg(script).env_clear().envs(&prep.env);
    }
    cmd.current_dir(&prep.work).process_group(0).kill_on_drop(true);
    cmd.stdin(if pi { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return finish(&app, &sid, "error", &format!("spawn {}: {e}", prep.runtime), &[]).await,
    };
    let pid = child.id();
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let log = Arc::new(Mutex::new(std::fs::File::create(prep.dir.join("output.log")).ok()));
    let tr = Arc::new(Mutex::new(if pi { std::fs::File::create(prep.dir.join("transcript.md")).ok() } else { None }));
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    for (stream, is_out) in [(child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), true), (child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), false)] {
        let Some(stream) = stream else { continue };
        let (tail, log, tr, app, sid, tx) = (tail.clone(), log.clone(), tr.clone(), app.clone(), sid.clone(), ev_tx.clone());
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                use std::io::Write;
                let parsed = if pi && is_out { serde_json::from_str::<Value>(&l).ok() } else { None };
                // streaming deltas are ~95% of pi's output: not logged (message_end carries the full message)
                let delta = parsed.as_ref().map_or(false, |v| matches!(v["type"].as_str(), Some("message_update" | "tool_execution_update")));
                if !delta {
                    if let Some(f) = log.lock().unwrap().as_mut() {
                        let _ = writeln!(f, "{l}");
                    }
                }
                if let (Some(v), Some(f)) = (&parsed, tr.lock().unwrap().as_mut()) {
                    if let Some(t) = transcript_line(v) {
                        let _ = writeln!(f, "{t}\n");
                    }
                }
                let shown = if pi && is_out {
                    match parsed {
                        Some(v) => {
                            let s = pi_line(&v);
                            let _ = tx.send(v);
                            s
                        }
                        None => Some(l.clone()),
                    }
                } else {
                    Some(l.clone())
                };
                if let Some(s) = shown {
                    let mut t = tail.lock().unwrap();
                    t.push_back(s.chars().take(400).collect());
                    if t.len() > 40 {
                        t.pop_front();
                    }
                }
                app.touch(&sid);
            }
        });
    }
    drop(ev_tx);
    let mut stdin = child.stdin.take();
    if let Some(si) = stdin.as_mut() {
        let _ = si.write_all(format!("{}\n", json!({"id": "config", "type": "set_auto_compaction", "enabled": false})).as_bytes()).await;
    }
    let prompt = format!(
        "{}\n\nSession dir ($HQ_SESSION_DIR): {}\nYour brief: {}/BRIEF.md — read it first.\n",
        std::fs::read_to_string(prep.dir.join("RUN.md")).unwrap_or_default(),
        prep.dir.display(),
        prep.dir.display()
    );
    let started = Instant::now();
    let budget = Duration::from_secs(prep.info.time_budget_s);
    let grace = Duration::from_secs(cfg.sessions.kill_grace_s);
    let inactivity = Duration::from_secs(cfg.sessions.inactivity_s);
    let mut soft_at: Option<Instant> = None;
    let mut nudges = 0u32;
    let mut human_until: Option<Instant> = None; // an MCP ask_human call is waiting for the CEO on the shared desktop
    let mut reason: Option<(String, String)> = None; // (status, exit_reason)
    let exit_ok: bool;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            st = child.wait() => {
                exit_ok = st.map(|s| s.success()).unwrap_or(false);
                break;
            }
            Some(m) = steer_rx.recv() => {
                if let Some(si) = stdin.as_mut() {
                    let _ = si.write_all(format!("{}\n", json!({"id": "steer", "type": "steer", "message": m})).as_bytes()).await;
                }
            }
            Some(ev) = ev_rx.recv() => {
                match ev["type"].as_str().unwrap_or("") {
                    "response" if ev["id"] == "config" => {
                        if ev["success"].as_bool() == Some(true) {
                            if let Some(si) = stdin.as_mut() {
                                let _ = si.write_all(format!("{}\n", json!({"id": "mission", "type": "prompt", "message": prompt})).as_bytes()).await;
                            }
                        } else {
                            reason = Some(("error".into(), format!("pi rejected config: {}", ev["error"])));
                            kill_group(pid, libc::SIGKILL);
                        }
                    }
                    "agent_settled" => {
                        // the model stopped without an accepted handoff (typical of small models at the context
                        // warning: they "think" about saving, then end the turn): ask it, at most twice, before closing
                        let (accepted, ctx) = app.live.lock().unwrap().get(&sid).map_or((true, 0), |l| (l.accepted, l.last_ctx));
                        // early stop with time and context left (typically a reasoning loop that hit the output limit, no
                        // tool call): ask a mission agent to keep working (first nudge only; the second one asks for the handoff)
                        let limit = cfg.models.get(&alias).map(|m| m.limit()).unwrap_or(0) as f64;
                        let early = nudges == 0 && prep.info.role == crate::cognitive::ROLE && (ctx as f64) < cfg.context.soft_ratio * limit * 0.8 && started.elapsed() < budget.mul_f64(0.6);
                        if !accepted && nudges < 2 && stdin.is_some() {
                            nudges += 1;
                            let msg = if early {
                                "HQ: your turn ended without any action (no tool call), but you have plenty of time and context left. Do not hand off yet: take ONE concrete step of your plan NOW with a tool call (write a file, run a command), checkpoint it, then continue. Keep your reasoning short."
                            } else if prep.info.role == crate::cognitive::ROLE {
                                "HQ: you stopped without an accepted handoff. Do it NOW with tool calls, nothing else: 1) write your continuation to $HQ_SESSION_DIR/checkpoint.json and run `hq checkpoint save --file $HQ_SESSION_DIR/checkpoint.json`; 2) `hq handoff template > $HQ_SESSION_DIR/handoff.json`, fill it, `hq handoff submit $HQ_SESSION_DIR/handoff.json` until ACCEPTED."
                            } else {
                                "HQ: you stopped without an accepted handoff. Do it NOW with tool calls: `hq handoff template > $HQ_SESSION_DIR/handoff.json`, fill it, `hq handoff submit $HQ_SESSION_DIR/handoff.json` until ACCEPTED."
                            };
                            if let Some(si) = stdin.as_mut() {
                                let _ = si.write_all(format!("{}\n", json!({"id": format!("nudge{nudges}"), "type": "prompt", "message": msg})).as_bytes()).await;
                            }
                            let c = app.db.lock().unwrap();
                            db::event(&c, "session.nudged", Some(&prep.info.project), Some(&prep.info.agent_id), prep.info.task, json!({"session": sid, "n": nudges, "kind": if early { "work" } else { "handoff" }}));
                        } else {
                            stdin = None;
                        }
                    }
                    "tool_execution_start" => {
                        if let Some(w) = human_wait(&ev) {
                            human_until = Some(Instant::now() + w);
                            let c = app.db.lock().unwrap();
                            db::event(&c, "human.desktop", Some(&prep.info.project), Some(&prep.info.agent_id), prep.info.task, json!({"session": sid, "reason": ev["args"]["reason"]}));
                            app.notify.notify_one();
                        }
                    }
                    "tool_execution_end" if human_wait(&ev).is_some() || ev["toolName"].as_str().map_or(false, |t| t.ends_with("ask_human")) => {
                        human_until = None;
                        let c = app.db.lock().unwrap();
                        db::event(&c, "human.desktop.done", Some(&prep.info.project), Some(&prep.info.agent_id), prep.info.task, json!({"session": sid, "error": ev["isError"]}));
                    }
                    "compaction_start" => { reason = Some(("error".into(), "unexpected pi compaction".into())); kill_group(pid, libc::SIGKILL); }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                let (kill, last) = {
                    let l = app.live.lock().unwrap();
                    l.get(&sid).map(|l| (l.kill.clone(), l.last_activity)).unwrap_or((None, Instant::now()))
                };
                if let Some(k) = kill {
                    reason = Some(("killed".into(), k));
                    kill_group(pid, libc::SIGKILL);
                } else if last.elapsed() >= inactivity && human_until.map_or(true, |t| Instant::now() >= t) {
                    reason = Some(("killed".into(), format!("inactivity {}s", inactivity.as_secs())));
                    kill_group(pid, libc::SIGKILL);
                } else if started.elapsed() >= budget && soft_at.is_none() {
                    soft_at = Some(Instant::now());
                    if let Some(si) = stdin.as_mut() {
                        let _ = si.write_all(format!("{}\n", json!({"id": "handoff", "type": "steer", "message": "HQ: TIME BUDGET REACHED. Stop now: fill $HQ_SESSION_DIR/handoff.json and run `hq handoff submit $HQ_SESSION_DIR/handoff.json`, then stop."})).as_bytes()).await;
                    } else {
                        kill_group(pid, libc::SIGINT);
                    }
                } else if soft_at.map_or(false, |t| t.elapsed() >= grace) {
                    reason = Some(("killed".into(), "time budget exceeded".into()));
                    kill_group(pid, libc::SIGKILL);
                }
            }
        }
    }
    kill_group(pid, libc::SIGKILL); // leftovers in the group
    let tail: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
    let accepted = app.live.lock().unwrap().get(&sid).map(|l| l.accepted).unwrap_or(false);
    let (status, why) = match reason {
        Some(r) => r,
        None if accepted => ("ok".into(), "handoff accepted".into()),
        None => ("interrupted".into(), if exit_ok { "exited without accepted handoff".into() } else { "runtime exited with error, no handoff".into() }),
    };
    finish(&app, &sid, &status, &why, &tail).await;
}

/// MCP `ask_human` (shared desktop: login, captcha, consent): the session waits for the CEO, not stalled.
/// Returns how long the inactivity guard must wait (the tool's own timeout + 1 min).
pub fn human_wait(ev: &Value) -> Option<Duration> {
    let t = ev["toolName"].as_str()?;
    if !(t.starts_with("mcp__") && t.ends_with("ask_human")) || ev["type"] != "tool_execution_start" {
        return None;
    }
    Some(Duration::from_secs(ev["args"]["timeout_s"].as_u64().unwrap_or(900).min(3600) + 60))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ask_human_suspends_inactivity() {
        let ev = json!({"type": "tool_execution_start", "toolName": "mcp__desktop__ask_human", "args": {"reason": "captcha", "timeout_s": 600}});
        assert_eq!(human_wait(&ev), Some(Duration::from_secs(660)));
        assert_eq!(human_wait(&json!({"type": "tool_execution_start", "toolName": "mcp__desktop__ask_human", "args": {}})), Some(Duration::from_secs(960)));
        assert_eq!(human_wait(&json!({"type": "tool_execution_start", "toolName": "bash", "args": {}})), None);
        assert_eq!(human_wait(&json!({"type": "tool_execution_end", "toolName": "mcp__desktop__ask_human"})), None);
        let cfg: crate::config::Config = toml::from_str("[server]\nbind=\"127.0.0.1:1\"\ngateway_bind=\"127.0.0.1:2\"\n[paths]\nroot=\"/nonexistent\"\n[models.local]\nbase_url=\"http://x/v1\"\n[mcp.desktop]\nurl=\"http://127.0.0.1:8000/mcp\"\ntoken_env=\"MCP_DESKTOP_TOKEN\"\nvision_tools=[\"screenshot\"]\n").unwrap();
        assert!(cfg.mcp["desktop"].exclusive && cfg.mcp["desktop"].exposure == "direct" && cfg.mcp["desktop"].timeout_s == 960);
        assert_eq!(cfg.models["local"].ctx, 32768, "minimal model declaration: ctx defaulted, probed live");
    }
}

/// One readable line per Pi RPC event (for the tail shown in logs / auto handoff).
fn cut(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if t.len() < s.len() { format!("{t} […]") } else { t }
}

/// Readable transcript (transcript.md): what the model said and did, results truncated.
pub fn transcript_line(v: &Value) -> Option<String> {
    match v["type"].as_str()? {
        "message_end" if v["message"]["role"] == "assistant" => {
            let mut out = vec![];
            for c in v["message"]["content"].as_array()? {
                match c["type"].as_str() {
                    Some("thinking") => out.push(format!("> *réflexion* {}", cut(c["thinking"].as_str().unwrap_or("").trim(), 400).replace('\n', " "))),
                    Some("text") if !c["text"].as_str().unwrap_or("").trim().is_empty() => out.push(format!("**modèle** : {}", cut(c["text"].as_str().unwrap_or("").trim(), 3000))),
                    Some("toolCall") => {
                        let a = &c["arguments"];
                        let arg = a["command"].as_str().or(a["path"].as_str()).map(|x| x.to_string()).unwrap_or_else(|| a.to_string());
                        out.push(format!("**→ {}** `{}`", c["name"].as_str().unwrap_or("?"), cut(&arg, 600).replace('`', "'")));
                    }
                    _ => {}
                }
            }
            let u = &v["message"]["usage"];
            if u["input"].as_u64().is_some() {
                out.push(format!("<small>tokens in {} / out {}</small>", u["input"], u["output"]));
            }
            if out.is_empty() { None } else { Some(out.join("\n")) }
        }
        "tool_execution_end" => {
            let txt: String = v["result"]["content"].as_array().map(|a| a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
            Some(format!("**← {}{}**\n~~~\n{}\n~~~", v["toolName"].as_str().unwrap_or("?"), if v["isError"].as_bool() == Some(true) { " (erreur)" } else { "" }, cut(txt.trim(), 800).replace("~~~", "~ ~ ~")))
        }
        _ => None,
    }
}

fn pi_line(v: &Value) -> Option<String> {
    match v["type"].as_str()? {
        "tool_execution_start" => Some(format!("tool {} {}", v["toolName"].as_str().unwrap_or("?"), v["args"].to_string().chars().take(200).collect::<String>())),
        "tool_execution_end" => Some(format!("tool end {}{}", v["toolName"].as_str().unwrap_or("?"), if v["isError"].as_bool() == Some(true) { " (error)" } else { "" })),
        "message_end" => {
            let m = &v["message"];
            if m["role"] != "assistant" {
                return None;
            }
            let txt: String = m["content"].as_array().map(|a| a.iter().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
            if txt.trim().is_empty() { None } else { Some(format!("assistant: {}", txt.trim())) }
        }
        "agent_settled" => Some("agent settled".into()),
        "response" if v["success"] == false => Some(format!("rpc error: {}", v["error"])),
        _ => None,
    }
}

fn fail_start(app: &Arc<App>, sid: &str, why: &str) {
    let c = app.db.lock().unwrap();
    let _ = c.execute("UPDATE sessions SET status='error', ended_at=?, exit_reason=?, failure='harness', progress=0 WHERE id=?", params![now(), why, sid]);
    crate::cognitive::start_failed(&c, &app.cfg(), sid);
    db::event(&c, "session.ended", None, None, None, json!({"session": sid, "status": "error", "reason": why}));
    db::event(&c, "kernel.error", None, None, None, json!({"session": sid, "reason": why}));
    eprintln!("session {sid} failed to start: {why}");
}

/// End of session: auto handoff if none accepted, apply, commit work/, regenerate views, events.
async fn finish(app: &Arc<App>, sid: &str, status: &str, why: &str, tail: &[String]) {
    let live = app.live.lock().unwrap().remove(sid);
    let cfg = app.cfg();
    let app2 = app.clone();
    let accepted = live.as_ref().map(|l| l.accepted).unwrap_or(false) && status == "ok";
    // mission sessions: recover the agent's own last state (or ask the rescue model) instead of losing the session
    let salvaged = if accepted { None } else { crate::rescue::run(app, sid, why).await };
    let why = match &salvaged {
        Some((_, src)) => {
            db::event(&app.db.lock().unwrap(), "session.salvaged", None, None, None, json!({"session": sid, "source": src}));
            format!("{why} — salvaged ({src})")
        }
        None => why.to_string(),
    };
    let (sid, status, why, tail) = (sid.to_string(), status.to_string(), why, tail.to_vec());
    let _ = tokio::task::spawn_blocking(move || {
        let c = app2.db.lock().unwrap();
        let row: Option<(String, String, String, Option<i64>)> = c
            .query_row("SELECT s.project_id,s.agent_id,s.role,s.task_id FROM sessions s WHERE s.id=?", [&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .ok();
        let Some((project, agent_id, role, task)) = row else { return };
        let agent_name = agent_id.split_once('.').map(|x| x.1.to_string()).unwrap_or(agent_id.clone());
        let s = handoff::Sess { id: &sid, role: &role, project: &project, agent_id: &agent_id, agent_name: &agent_name, task };
        let h: Value = if accepted {
            c.query_row("SELECT json FROM handoffs WHERE session_id=?", [&sid], |r| r.get::<_, String>(0)).ok().and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
        } else if let Some((mut h, _)) = salvaged {
            if h["evidence"].as_array().map_or(true, |a| a.is_empty()) && !tail.is_empty() {
                h["evidence"] = json!([{"type": "command", "ref": "output tail", "note": tail.join("\n")}]);
            }
            handoff::store(&c, &sid, &h);
            h
        } else {
            let mut ev = tail.clone();
            if ev.is_empty() {
                ev.push("(no output)".into());
            }
            let auto = json!({"task_id": task, "outcome": "interrupted", "summary": format!("Session ended without accepted handoff: {why}"),
                "evidence": [{"type": "command", "ref": "output tail", "note": ev.join("\n")}], "next": [], "blockers": [why]});
            handoff::store(&c, &sid, &auto);
            auto
        };
        handoff::apply(&c, &cfg, &s, &h);
        let failure = crate::cognitive::classify(&c, &sid, &status, &why);
        let _ = c.execute("UPDATE sessions SET status=?, ended_at=?, exit_reason=?, failure=? WHERE id=?", params![status, now(), why, failure, sid]);
        db::event(&c, "session.ended", Some(&project), Some(&agent_id), task, json!({"session": sid, "status": status, "reason": why}));
        drop(c);
        let committed = commit_work(&cfg, &project, &format!("hq: session {sid} {role} task#{}", task.map(|t| t.to_string()).unwrap_or("-".into())));
        crate::triggers::after_session(&app2.db.lock().unwrap(), &cfg, &sid, &project, &agent_id, &role, &h, committed);
        crate::views::regenerate(&app2, &project);
    })
    .await;
    app.notify.notify_one();
}

/// `git add -A && git commit` in projects/<p>/work (its own repo). True if something was committed.
pub fn commit_work(cfg: &crate::config::Config, project: &str, msg: &str) -> bool {
    let work = cfg.project_dir(project).join("work");
    if !work.join(".git").exists() {
        return false;
    }
    let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&work).args(["-c", "user.name=hq", "-c", "user.email=hq@localhost"]).args(args).output();
    let _ = git(&["add", "-A"]);
    git(&["commit", "-q", "-m", msg]).map(|o| o.status.success()).unwrap_or(false)
}
