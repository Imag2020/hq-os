//! Scheduler (§10): triggers → queue; best effective score whose model has a free resource, budget, off-peak, healthy.
use crate::app::App;
use crate::config::{in_peak, Config, Policy};
use crate::db::{self, now};
use crate::handoff;
use rusqlite::{params, Connection};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

pub async fn run(app: Arc<App>) {
    loop {
        crate::guard::check(&app, true);
        app.reload_if_changed();
        crate::triggers::tick(&app);
        start_ready(&app).await;
        let tick = app.cfg().sessions.tick_ms;
        tokio::select! {
            _ = app.notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(tick)) => {}
        }
    }
}

async fn start_ready(app: &Arc<App>) {
    // keep the live capacity of local servers fresh (cached 60 s): slots and ctx follow the model loaded on the GPU box
    for (alias, m) in app.cfg().models.iter() {
        if !m.paid() {
            crate::gateway::healthy(app, alias).await;
        }
    }
    let cfg = app.cfg();
    if cfg.var().join("PAUSED").exists() {
        return; // hq pause-all
    }
    let (queued, running): (Vec<(String, String, String, String)>, Vec<String>) = {
        let c = app.db.lock().unwrap();
        let mut q: Vec<(f64, String, String, String, String)> = c
            .prepare("SELECT s.id,s.project_id,s.role,COALESCE(s.priority_score,0),COALESCE(s.queued_at,''),COALESCE(s.route,s.role) FROM sessions s JOIN agents a ON a.id=s.agent_id JOIN projects p ON p.id=s.project_id WHERE s.status='queued' AND a.status='active' AND p.status='active'")
            .and_then(|mut st| {
                Ok(st.query_map([], |r| Ok((crate::triggers::effective(r.get(3)?, &r.get::<_, String>(4)?, cfg.sessions.starve_after_min), r.get(0)?, r.get(1)?, r.get(2)?, r.get(5)?)))?.flatten().collect())
            })
            .unwrap_or_default();
        q.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(a.1.cmp(&b.1)));
        let q: Vec<(String, String, String, String)> = q.into_iter().map(|x| (x.1, x.2, x.3, x.4)).collect();
        let r = c
            .prepare("SELECT COALESCE(model,'') FROM sessions WHERE status='running'")
            .and_then(|mut st| Ok(st.query_map([], |r| r.get(0))?.flatten().collect()))
            .unwrap_or_default();
        (q, r)
    };
    let mut running = running;
    // exclusive MCP servers (a shared desktop/browser) held by running mission sessions: one session at a time
    let exclusive = |project: &str, role: &str| -> Vec<String> {
        if role != crate::cognitive::ROLE {
            return vec![];
        }
        Policy::load(&cfg, project).mcp.into_iter().filter(|n| cfg.mcp.get(n).map_or(false, |m| m.exclusive)).collect()
    };
    let mut held: Vec<String> = {
        let c = app.db.lock().unwrap();
        let rows: Vec<(String, String)> = c
            .prepare("SELECT project_id,role FROM sessions WHERE status='running'")
            .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
            .unwrap_or_default();
        rows.iter().flat_map(|(p, r)| exclusive(p, r)).collect()
    };
    for (sid, project, role, route) in queued {
        if running.len() as u32 >= cfg.sessions.max_parallel {
            return;
        }
        let needs = exclusive(&project, &role);
        if needs.iter().any(|n| held.contains(n)) {
            continue; // the shared desktop is in use by another session
        }
        let pol = Policy::load(&cfg, &project);
        let mut chosen = None;
        for alias in cfg.expand_route(&pol.route(&route)) {
            let Some(m) = cfg.models.get(&alias) else { continue };
            let used = running.iter().filter(|a| cfg.models.get(*a).map(|x| x.resource == m.resource).unwrap_or(false)).count() as u32;
            if used >= cfg.resources.get(&m.resource).copied().unwrap_or(1) {
                continue;
            }
            if m.paid() && !pol.paid_ok() {
                continue; // local_only project: never a paid model
            }
            if m.paid() {
                let (ps, ts) = {
                    let c = app.db.lock().unwrap();
                    (db::spent_today(&c, &cfg.server.timezone, Some(&project)), db::spent_today(&c, &cfg.server.timezone, None))
                };
                // also skip once the gateway refused this project (or the holding) today: a paid session would die on its first call
                let refused = crate::db::budget_refused(&app.db.lock().unwrap(), &cfg.server.timezone, &project);
                if ps >= pol.budget_usd_per_day || ts >= cfg.budget.usd_per_day_total || refused {
                    continue;
                }
                if !pol.urgent && in_peak(cfg.peak_windows.get(&m.resource).map(|v| v.as_slice()).unwrap_or(&[]), pol.time_budget_s(&role) as i64) {
                    continue;
                }
            }
            if !crate::gateway::healthy(app, &alias).await {
                continue;
            }
            chosen = Some(alias);
            break;
        }
        let Some(alias) = chosen else { continue };
        {
            let c = app.db.lock().unwrap();
            let n = c.execute("UPDATE sessions SET status='running', model=? WHERE id=? AND status='queued'", params![alias, sid]).unwrap_or(0);
            if n == 0 {
                continue;
            }
            db::event(&c, "session.started", Some(&project), None, None, json!({"session": sid, "model": alias}));
        }
        running.push(alias.clone());
        held.extend(needs);
        tokio::spawn(crate::session::run(app.clone(), sid, alias));
    }
}

/// On daemon start: sessions left running by a previous daemon are closed as interrupted; a queued one that never started
/// stays queued (its trigger event is already processed: cancelling it would lose the wake-up).
pub fn recover(app: &App) {
    let c = app.db.lock().unwrap();
    let ids: Vec<(String, Option<i64>)> = c
        .prepare("SELECT id,task_id FROM sessions WHERE status='running' OR (status='queued' AND started_at IS NOT NULL)")
        .and_then(|mut st| Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect()))
        .unwrap_or_default();
    let cfg = app.cfg();
    for (sid, task) in ids {
        // a panic here would prevent the kernel from starting: the salvage is best effort
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| salvage(&c, &cfg, &sid))).is_err() {
            eprintln!("recover: salvage of session {sid} panicked (skipped)");
        }
        let _ = c.execute("UPDATE sessions SET status='interrupted', ended_at=?, exit_reason='kernel restart', failure='restart', progress=COALESCE(progress,0) WHERE id=?", params![now(), sid]);
        // mission agents resume at once from their checkpoint (an infrastructure failure, not theirs)
        let _ = c.execute("UPDATE agents SET next_mode='continue', wake_at=NULL WHERE id=(SELECT agent_id FROM sessions WHERE id=? AND role='core')", [&sid]);
        if let Some(t) = task {
            let _ = c.execute("UPDATE tasks SET status='ready', updated_at=? WHERE id=? AND status='running'", params![now(), t]);
        }
    }
}

/// Mission session cut by a kernel stop: apply its accepted handoff, else the handoff/checkpoint it left on disk (no model).
fn salvage(c: &Connection, cfg: &Config, sid: &str) {
    let row: Option<(String, String, String, Option<i64>, String)> = c
        .query_row("SELECT project_id,agent_id,role,task_id,dir FROM sessions WHERE id=? AND status='running' AND role='core' AND dir IS NOT NULL", [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .ok();
    let Some((project, agent, role, task, dir)) = row else { return };
    let name = agent.split_once('.').map(|x| x.1).unwrap_or(&agent);
    let s = handoff::Sess { id: sid, role: &role, project: &project, agent_id: &agent, agent_name: name, task };
    let accepted = c.query_row("SELECT json FROM handoffs WHERE session_id=?", [sid], |r| r.get::<_, String>(0)).ok().and_then(|j| serde_json::from_str(&j).ok());
    let found = match accepted {
        Some(h) => Some((h, "accepted handoff".to_string())),
        None => crate::rescue::salvage(c, cfg, &s, std::path::Path::new(&dir), "kernel restart"),
    };
    if let Some((h, src)) = found {
        handoff::store(c, sid, &h);
        handoff::apply(c, cfg, &s, &h);
        db::event(c, "session.salvaged", Some(&project), Some(&agent), task, json!({"session": sid, "source": src}));
    }
}
