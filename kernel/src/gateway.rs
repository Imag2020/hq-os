//! LLM gateway (OpenAI-compatible). Sessions authenticate with their HQ_TOKEN; the gateway picks the real
//! model, holds the API keys, enforces budgets and context guards, serialises resources and meters usage.
use crate::app::{est_tokens, App, Who};
use crate::config::Policy;
use crate::db;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use rusqlite::params;
use serde_json::{json, Value};
use std::sync::Arc;

pub const HARD_WARNING: &str = "CONTEXT FULL. No more work: save your checkpoint (`hq checkpoint save`) and submit your handoff NOW, in as few calls as possible.";
/// calls allowed past the hard context limit to close the session properly
pub const CLOSING_CALLS: u32 = 6;
pub const SOFT_WARNING: &str = "CONTEXT WARNING: 80% used. Stop now, write handoff.json, run 'hq handoff submit'.";

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
        .with_state(app)
}

pub fn bearer(h: &HeaderMap) -> String {
    h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").trim_start_matches("Bearer ").trim().to_string()
}

fn err(code: StatusCode, typ: &str, msg: &str) -> Response {
    (code, Json(json!({"error": {"type": typ, "code": typ, "message": msg}}))).into_response()
}

async fn models(State(app): State<Arc<App>>) -> Json<Value> {
    let cfg = app.cfg();
    let data: Vec<Value> = cfg.models.keys().map(|k| json!({"id": k, "object": "model", "owned_by": "hq"})).collect();
    Json(json!({"object": "list", "data": data}))
}

struct Ctx {
    sid: Option<String>,
    project: Option<String>,
    agent: Option<String>,
    alias: String,
}

async fn chat(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(who) = app.who(&bearer(&headers)) else { return err(StatusCode::UNAUTHORIZED, "unauthorized", "unknown HQ token") };
    let Ok(mut req) = serde_json::from_slice::<Value>(&body) else { return err(StatusCode::BAD_REQUEST, "bad_request", "invalid JSON") };
    if !req.is_object() || req["messages"].as_array().map_or(false, |a| a.iter().any(|m| !m.is_object())) {
        return err(StatusCode::BAD_REQUEST, "bad_request", "body and messages must be JSON objects");
    }
    let cfg = app.cfg();
    let cx = match &who {
        Who::Sess { id, project, agent, .. } => {
            let alias = app.live.lock().unwrap().get(id).map(|l| l.model.clone()).unwrap_or_default();
            Ctx { sid: Some(id.clone()), project: Some(project.clone()), agent: Some(agent.clone()), alias }
        }
        Who::Ceo => Ctx { sid: None, project: None, agent: None, alias: req["model"].as_str().unwrap_or("local").to_string() },
    };
    let Some(model) = cfg.models.get(&cx.alias).cloned() else { return err(StatusCode::BAD_REQUEST, "unknown_model", &cx.alias) };
    if let Some(sid) = &cx.sid {
        app.touch(sid);
    }

    // --- context guard (estimate from the request, or last measured usage, whichever is larger)
    let est = est_tokens(&req["messages"].to_string());
    let last = cx.sid.as_ref().and_then(|s| app.live.lock().unwrap().get(s).map(|l| l.last_ctx)).unwrap_or(0);
    let used = est.max(last);
    let limit = model.limit() as f64;
    // closing grace: past the hard limit, a session that has not handed off yet gets a few short calls (output
    // capped to what still fits in the slot) to save its checkpoint and submit its handoff, instead of dying mid-handoff
    let room = limit - used as f64 - 256.0;
    let grace = if used as f64 >= cfg.context.hard_ratio * limit && room >= 768.0 {
        cx.sid.as_ref().and_then(|sid| {
            let mut lv = app.live.lock().unwrap();
            let l = lv.get_mut(sid)?;
            (!l.accepted && l.closing < CLOSING_CALLS).then(|| {
                l.closing += 1;
                l.closing
            })
        })
    } else {
        None
    };
    if let Some(n) = grace {
        if n == 1 {
            let c = app.db.lock().unwrap();
            db::event(&c, "context.closing", cx.project.as_deref(), cx.agent.as_deref(), None, json!({"session": cx.sid, "used": used}));
        }
        let max = room as u64;
        req["max_tokens"] = json!(req["max_tokens"].as_u64().map_or(max, |m| m.min(max)));
        if let Some(o) = req.as_object_mut() {
            o.remove("max_completion_tokens");
        }
        if let Some(m) = req["messages"].as_array_mut().and_then(|a| a.last_mut()) {
            let w = format!("{HARD_WARNING} ({} call(s) left)", CLOSING_CALLS - n);
            match &mut m["content"] {
                Value::String(s) => s.push_str(&format!("\n\n{w}")),
                Value::Array(a) => a.push(json!({"type": "text", "text": w})),
                other => *other = json!(w),
            }
        }
    } else if used as f64 >= cfg.context.hard_ratio * limit {
        if let Some(sid) = &cx.sid {
            if let Some(l) = app.live.lock().unwrap().get_mut(sid) {
                l.kill = Some(format!("context_hard_limit ({used}/{limit})"));
            }
            let c = app.db.lock().unwrap();
            db::event(&c, "context.hard", cx.project.as_deref(), cx.agent.as_deref(), None, json!({"session": sid, "used": used}));
        }
        return err(StatusCode::BAD_REQUEST, "context_hard_limit", &format!("context {used} tokens >= hard limit; session is being stopped"));
    }
    if grace.is_none() && used as f64 >= cfg.context.soft_ratio * limit {
        if let Some(msgs) = req["messages"].as_array_mut() {
            if let Some(m) = msgs.last_mut() {
                match &mut m["content"] {
                    Value::String(s) => s.push_str(&format!("\n\n{SOFT_WARNING}")),
                    Value::Array(a) => a.push(json!({"type": "text", "text": SOFT_WARNING})),
                    other => *other = json!(SOFT_WARNING),
                }
            }
        }
    }

    // --- local_only projects never reach a paid model (defence in depth: the scheduler already routes them locally)
    if model.paid() && cx.project.as_deref().map_or(false, |p| !Policy::load(&cfg, p).paid_ok()) {
        return err(StatusCode::FORBIDDEN, "local_only", "this project is local_only: paid models are not allowed");
    }
    // --- budget (paid models only): project cap from policy.yaml, global cap from hq.toml; re-read live
    if model.paid() {
        let max_out = req["max_tokens"].as_u64().or(req["max_completion_tokens"].as_u64()).unwrap_or(1000);
        let est_cost = (est as f64 * model.price_in + max_out as f64 * model.price_out) / 1e6;
        let (proj_spent, total_spent) = {
            let c = app.db.lock().unwrap();
            (cx.project.as_deref().map(|p| db::spent_today(&c, &cfg.server.timezone, Some(p))), db::spent_today(&c, &cfg.server.timezone, None))
        };
        let proj_cap = cx.project.as_deref().map(|p| Policy::load(&cfg, p).budget_usd_per_day);
        let over_proj = matches!((proj_spent, proj_cap), (Some(s), Some(cap)) if s + est_cost > cap);
        let over_total = total_spent + est_cost > cfg.budget.usd_per_day_total;
        if over_proj || over_total {
            let c = app.db.lock().unwrap();
            db::event(&c, "budget.exceeded", cx.project.as_deref(), cx.agent.as_deref(), None,
                json!({"session": cx.sid, "model": cx.alias, "scope": if over_total {"total"} else {"project"}}));
            drop(c);
            app.notify.notify_one();
            return err(StatusCode::TOO_MANY_REQUESTS, "budget_exceeded", "daily budget exceeded; next sessions fall back to the local model");
        }
    }

    // --- forward
    req["model"] = json!(model.model);
    let stream = req["stream"].as_bool().unwrap_or(false);
    if stream {
        req["stream_options"] = json!({"include_usage": true});
    }
    let permit = app.sem(&model.resource).acquire_owned().await.expect("semaphore");
    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let mut rb = app.http.post(&url).json(&req);
    if let Some(k) = model.key_env.as_ref().and_then(|k| app.env.get(k).cloned().or_else(|| std::env::var(k).ok())) {
        rb = rb.bearer_auth(k);
    }
    let resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            app.health.lock().unwrap().insert(cx.alias.clone(), (std::time::Instant::now(), false));
            if let Some(sid) = &cx.sid {
                db::event(&app.db.lock().unwrap(), "llm.unavailable", cx.project.as_deref(), cx.agent.as_deref(), None, json!({"session": sid, "model": cx.alias}));
            }
            return err(StatusCode::SERVICE_UNAVAILABLE, "upstream_unavailable", &format!("{}: {e}", cx.alias));
        }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    if !stream {
        let bytes = resp.bytes().await.unwrap_or_default();
        drop(permit);
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            if v["usage"].is_object() {
                record(&app, &cx, &model, &v["usage"]);
            }
        }
        return Response::builder().status(status).header("content-type", "application/json").body(Body::from(bytes)).unwrap();
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
    let app2 = app.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let mut up = resp.bytes_stream();
        let mut buf = String::new();
        let mut usage = Value::Null;
        while let Some(chunk) = up.next().await {
            let Ok(chunk) = chunk else { break };
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(i) = buf.find('\n') {
                let line: String = buf.drain(..=i).collect();
                if let Some(d) = line.trim().strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(d.trim()) {
                        if v["usage"].is_object() {
                            usage = v["usage"].clone();
                        }
                    }
                }
            }
            if let Some(s) = &cx.sid {
                app2.touch(s);
            }
            if tx.send(chunk).await.is_err() {
                break;
            }
        }
        if usage.is_object() {
            record(&app2, &cx, &model, &usage);
        }
    });
    let body = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (Ok::<_, std::io::Error>(c), rx)) });
    Response::builder().status(status).header("content-type", "text/event-stream").body(Body::from_stream(body)).unwrap()
}

fn record(app: &App, cx: &Ctx, model: &crate::config::Model, u: &Value) {
    let tin = u["prompt_tokens"].as_u64().unwrap_or(0);
    let tout = u["completion_tokens"].as_u64().unwrap_or(0);
    let cached = u["prompt_tokens_details"]["cached_tokens"].as_u64().or(u["prompt_cache_hit_tokens"].as_u64()).unwrap_or(0).min(tin);
    let cost = ((tin - cached) as f64 * model.price_in + cached as f64 * model.price_cached + tout as f64 * model.price_out) / 1e6;
    if let Some(sid) = &cx.sid {
        if let Some(l) = app.live.lock().unwrap().get_mut(sid) {
            l.last_ctx = tin + tout;
            l.last_activity = std::time::Instant::now();
        }
    }
    let c = app.db.lock().unwrap();
    let _ = c.execute(
        "INSERT INTO budget_ledger(ts,session_id,project_id,agent_id,model,tokens_in,tokens_cached,tokens_out,cost_usd) VALUES(?,?,?,?,?,?,?,?,?)",
        params![db::now(), cx.sid, cx.project, cx.agent, cx.alias, tin, cached, tout, cost],
    );
    if let Some(sid) = &cx.sid {
        let _ = c.execute(
            "UPDATE sessions SET tokens_in=tokens_in+?, tokens_out=tokens_out+?, cost_usd=cost_usd+?, max_ctx_seen=MAX(max_ctx_seen,?) WHERE id=?",
            params![tin, tout, cost, tin + tout, sid],
        );
    }
}

/// Cached reachability probe (local model behind an autossh tunnel may drop): GET <base>/models.
pub async fn healthy(app: &App, alias: &str) -> bool {
    let cfg = app.cfg();
    let Some(m) = cfg.models.get(alias) else { return false };
    if let Some((t, ok)) = app.health.lock().unwrap().get(alias) {
        if t.elapsed().as_secs() < if *ok { 60 } else { 15 } {
            return *ok;
        }
    }
    let mut rb = app.http.get(format!("{}/models", m.base_url.trim_end_matches('/'))).timeout(std::time::Duration::from_secs(4));
    if let Some(k) = m.key_env.as_ref().and_then(|k| app.env.get(k).cloned().or_else(|| std::env::var(k).ok())) {
        rb = rb.bearer_auth(k);
    }
    let ok = matches!(rb.send().await, Ok(r) if r.status().is_success());
    app.health.lock().unwrap().insert(alias.to_string(), (std::time::Instant::now(), ok));
    if ok && !m.paid() {
        probe(app, alias, &m.base_url).await;
    }
    ok
}

/// llama.cpp `/props`: total_slots and per-slot n_ctx of the model currently loaded (both change when the GPU box
/// reloads another model). Applied over hq.toml by `App::cfg`. Servers without /props keep the hq.toml values.
async fn probe(app: &App, alias: &str, base_url: &str) {
    let root = base_url.trim_end_matches('/').trim_end_matches("/v1");
    let Ok(r) = app.http.get(format!("{root}/props")).timeout(std::time::Duration::from_secs(4)).send().await else { return };
    let Ok(v) = r.json::<serde_json::Value>().await else { return };
    let (Some(slots), Some(ctx)) = (v["total_slots"].as_u64(), v["default_generation_settings"]["n_ctx"].as_u64()) else { return };
    let name = v["model_path"].as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
    let new = (slots.clamp(1, 64) as u32, ctx, name, v["modalities"]["vision"].as_bool().unwrap_or(false));
    let old = app.probed.lock().unwrap().insert(alias.to_string(), new.clone());
    if old.as_ref() != Some(&new) {
        crate::db::event(&app.db.lock().unwrap(), "model.capacity", None, None, None, serde_json::json!({"alias": alias, "slots": new.0, "ctx": new.1, "model": new.2, "vision": new.3}));
        app.notify.notify_one();
    }
}
