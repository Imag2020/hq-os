//! Scripted OpenAI-compatible fake LLM for tests without GPU (`hq fake-llm`).
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Fake {
    reply: String,
    usage_prompt: u64,
    seen: Mutex<Vec<Value>>,
}

pub async fn serve(bind: String, reply: String, usage_prompt: u64) -> anyhow::Result<()> {
    let st = Arc::new(Fake { reply, usage_prompt, seen: Mutex::new(vec![]) });
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(|| async { Json(json!({"object": "list", "data": [{"id": "fake", "object": "model"}]})) }))
        .route("/requests", get(|State(s): State<Arc<Fake>>| async move { Json(json!(s.seen.lock().unwrap().clone())) }))
        .with_state(st);
    let l = tokio::net::TcpListener::bind(&bind).await?;
    axum::serve(l, app).await?;
    Ok(())
}

async fn chat(State(s): State<Arc<Fake>>, Json(body): Json<Value>) -> Response {
    s.seen.lock().unwrap().push(body.clone());
    let usage = json!({"prompt_tokens": s.usage_prompt, "completion_tokens": 5, "total_tokens": s.usage_prompt + 5});
    if body["stream"].as_bool() == Some(true) {
        let mut out = String::new();
        for w in s.reply.split_inclusive(' ') {
            out.push_str(&format!("data: {}\n\n", json!({"id": "f", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"content": w}}]})));
        }
        out.push_str(&format!("data: {}\n\n", json!({"id": "f", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})));
        out.push_str(&format!("data: {}\n\ndata: [DONE]\n\n", json!({"id": "f", "object": "chat.completion.chunk", "choices": [], "usage": usage})));
        return ([("content-type", "text/event-stream")], out).into_response();
    }
    Json(json!({"id": "f", "object": "chat.completion", "model": body["model"],
        "choices": [{"index": 0, "message": {"role": "assistant", "content": s.reply}, "finish_reason": "stop"}], "usage": usage}))
    .into_response()
}
