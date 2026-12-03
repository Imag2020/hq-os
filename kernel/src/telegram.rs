//! Telegram channel of the CEO (docs/PHASE-16.md): chat with the Chief of Staff or a project lead, answer decisions,
//! receive what the WUI shows as messages. Outgoing connections only (long polling). Enabled by the bot token in .env.
//! One private chat is paired with a one-time code (`hq telegram`); every other sender is ignored without an answer.
use crate::api::dispatch;
use crate::app::{App, Who};
use crate::cognitive::clip;
use crate::db;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "Écrivez un message : il part à l'interlocuteur choisi (le Chief of Staff au départ). Pour répondre à un agent précis, utilisez « Répondre » sur son message.\n\n\
/hq : parler au Chief of Staff\n/p <projet> : parler au chef d'un projet\n/projets : liste des projets\n/etat : brief (projets, budget, décisions)\n\
/decisions : décisions en attente, avec boutons\n/deep <message> : réponse par un modèle plus fort (payant, dans le budget)\n/pause : plus aucune nouvelle session\n/reprise : relancer les agents";

fn get(c: &Connection, k: &str) -> Option<String> {
    c.query_row("SELECT value FROM telegram WHERE key=?", [k], |r| r.get(0)).ok()
}
fn set(c: &Connection, k: &str, v: &str) {
    let _ = c.execute("INSERT OR REPLACE INTO telegram(key,value) VALUES(?,?)", params![k, v]);
}

fn token(app: &App) -> Option<String> {
    app.env.get("TELEGRAM_BOT_TOKEN").cloned().filter(|t| !t.is_empty())
}

/// Bot API call. The URL holds the token: errors are stripped of it before anything is logged.
async fn call(app: &App, tok: &str, method: &str, body: Value, timeout_s: u64) -> Result<Value, String> {
    let url = format!("{}/bot{tok}/{method}", app.cfg().telegram.api.trim_end_matches('/'));
    let r = app.http.post(url).json(&body).timeout(Duration::from_secs(timeout_s)).send().await.map_err(|e| e.without_url().to_string())?;
    let v: Value = r.json().await.map_err(|e| e.without_url().to_string())?;
    if v["ok"] == true { Ok(v["result"].clone()) } else { Err(format!("{method}: {}", v["description"].as_str().unwrap_or("refused"))) }
}

/// CEO: pairing link / state / unpair (`hq telegram [--reset]`).
pub async fn pair(app: &App, reset: bool) -> Result<String, String> {
    let tok = token(app).ok_or("TELEGRAM_BOT_TOKEN is not in .env (or the kernel was not restarted since)")?;
    let me = call(app, &tok, "getMe", json!({}), 10).await?;
    let bot = me["username"].as_str().unwrap_or("?").to_string();
    let c = app.db.lock().unwrap();
    if reset {
        let _ = c.execute("DELETE FROM telegram WHERE key IN('chat','code','code_at','project')", []);
        db::audit(&c, "ceo", "telegram.reset", "");
    }
    if get(&c, "chat").is_some() {
        return Ok(format!("@{bot}: paired. `hq telegram --reset` to unpair (lost phone, other account)."));
    }
    let code = crate::app::random_token()[..24].to_string();
    set(&c, "code", &code);
    set(&c, "code_at", &db::now());
    Ok(format!("Open this link on the phone or computer where you use Telegram, then press Start (one use, 24 h):\nhttps://t.me/{bot}?start={code}"))
}

pub async fn run(app: Arc<App>) {
    let Some(tok) = token(&app) else { return };
    let (a2, t2) = (app.clone(), tok.clone());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(a2.cfg().telegram.every_ms)).await;
            outbound(&a2, &t2).await;
        }
    });
    let mut last_err = String::new();
    loop {
        let off: i64 = get(&app.db.lock().unwrap(), "offset").and_then(|x| x.parse().ok()).unwrap_or(0);
        match call(&app, &tok, "getUpdates", json!({"offset": off, "timeout": 25, "allowed_updates": ["message", "callback_query"]}), 40).await {
            Ok(v) => {
                last_err.clear();
                for u in v.as_array().cloned().unwrap_or_default() {
                    // saved before the work: an update is never replayed
                    set(&app.db.lock().unwrap(), "offset", &(u["update_id"].as_i64().unwrap_or(0) + 1).to_string());
                    inbound(&app, &tok, &u).await;
                }
            }
            Err(e) => {
                if e != last_err {
                    eprintln!("telegram: {e}");
                    last_err = e;
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }
}

async fn say(app: &App, tok: &str, chat: &str, text: &str, kb: Option<Value>) -> Result<Value, String> {
    let mut b = json!({"chat_id": chat.parse::<i64>().unwrap_or(0), "text": clip(text, 3900), "link_preview_options": {"is_disabled": true}});
    if let Some(k) = kb {
        b["reply_markup"] = json!({"inline_keyboard": k});
    }
    call(app, tok, "sendMessage", b, 20).await
}

async fn inbound(app: &Arc<App>, tok: &str, u: &Value) {
    let cb = &u["callback_query"];
    let (from, chat) = if cb.is_object() { (&cb["from"]["id"], &cb["message"]["chat"]) } else { (&u["message"]["from"]["id"], &u["message"]["chat"]) };
    let (Some(from), Some(id)) = (from.as_i64(), chat["id"].as_i64()) else { return };
    if chat["type"] != "private" || from != id {
        return; // never in a group
    }
    let id = id.to_string();
    let text = u["message"]["text"].as_str().unwrap_or("").trim().to_string();
    let paired = get(&app.db.lock().unwrap(), "chat");
    match paired {
        None => {
            let ok = {
                let c = app.db.lock().unwrap();
                let fresh = get(&c, "code_at").and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok()).map_or(false, |t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_hours() < 24);
                let ok = fresh && get(&c, "code").map_or(false, |k| text == format!("/start {k}"));
                if ok {
                    set(&c, "chat", &id);
                    let _ = c.execute("DELETE FROM telegram WHERE key IN('code','code_at')", []);
                    // start from now: the history stays in the WUI; pending decisions are sent
                    set(&c, "msg", &c.query_row("SELECT COALESCE(MAX(id),0) FROM messages", [], |r| r.get::<_, i64>(0)).unwrap_or(0).to_string());
                    set(&c, "decision", "0");
                    db::audit(&c, "ceo", "telegram.paired", "");
                }
                ok
            };
            if ok {
                let _ = say(app, tok, &id, &format!("Canal HQ relié à ce compte.\n\n{HELP}"), None).await;
            }
            return;
        }
        Some(p) if p != id => return,
        _ => {}
    }
    if cb.is_object() {
        let (a2, data) = (app.clone(), cb["data"].as_str().unwrap_or("").to_string());
        let r = tokio::task::spawn_blocking(move || decide(&a2, &data)).await.unwrap_or_else(|_| "Erreur interne.".into());
        app.notify.notify_one();
        let _ = call(app, tok, "answerCallbackQuery", json!({"callback_query_id": cb["id"]}), 10).await;
        let _ = say(app, tok, &id, &r, None).await;
        return;
    }
    if text.is_empty() {
        let _ = say(app, tok, &id, "Je ne lis que le texte pour l'instant.", None).await;
        return;
    }
    let (cmd, arg) = text.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((text.as_str(), ""));
    let r = match cmd {
        "/start" | "/help" | "/aide" => HELP.to_string(),
        "/hq" => {
            set(&app.db.lock().unwrap(), "project", "");
            "Vous parlez au Chief of Staff.".into()
        }
        "/projets" => {
            let c = app.db.lock().unwrap();
            let l: Vec<String> = c.prepare("SELECT id||' ('||status||')' FROM projects WHERE id!='hq' AND status!='archived' ORDER BY priority DESC,id").and_then(|mut s| Ok(s.query_map([], |r| r.get(0))?.flatten().collect())).unwrap_or_default();
            format!("{}\n\n/p <projet> pour parler à son chef", l.join("\n"))
        }
        "/p" => {
            let c = app.db.lock().unwrap();
            if c.query_row("SELECT 1 FROM projects WHERE id=? AND status!='archived'", [arg], |_| Ok(())).is_ok() {
                set(&c, "project", arg);
                format!("Vous parlez au chef de « {arg} ». /hq pour revenir au Chief of Staff.")
            } else {
                "Projet inconnu. /projets pour la liste.".into()
            }
        }
        "/etat" => {
            let cfg = app.cfg();
            let c = app.db.lock().unwrap();
            crate::ui::morning_brief(&c, &cfg)
        }
        "/decisions" => {
            set(&app.db.lock().unwrap(), "decision", "0");
            let n: i64 = app.db.lock().unwrap().query_row("SELECT COUNT(*) FROM decisions WHERE status='pending'", [], |r| r.get(0)).unwrap_or(0);
            if n == 0 { "Aucune décision en attente.".into() } else { format!("{n} décision(s) en attente :") }
        }
        "/pause" => ceo(app, "pause_all", json!({})).await + "\nPause demandée : les sessions en cours se terminent. /reprise pour relancer.",
        "/reprise" => ceo(app, "resume_all", json!({})).await,
        _ if cmd.starts_with('/') && cmd != "/deep" => HELP.to_string(),
        _ => {
            let deep = cmd == "/deep";
            let body = if deep { arg } else { text.as_str() };
            // « Répondre » to a message of an agent → its project, else the current one
            let quoted = u["message"]["reply_to_message"]["text"].as_str().and_then(|t| t.strip_prefix('[')).and_then(|t| t.split_once(']')).map(|x| x.0.split('.').next().unwrap_or("").to_string());
            let project = quoted.or_else(|| get(&app.db.lock().unwrap(), "project")).filter(|p| !p.is_empty() && p != "hq");
            ceo(app, "chat", json!({"project": project, "body": body, "deep": deep})).await
        }
    };
    let _ = say(app, tok, &id, &r, None).await;
}

/// Kernel command with the rights of the CEO (same checks and audit as the WUI).
async fn ceo(app: &Arc<App>, cmd: &'static str, a: Value) -> String {
    let a2 = app.clone();
    let r = tokio::task::spawn_blocking(move || dispatch(&a2, &Who::Ceo, cmd, &a)).await;
    app.notify.notify_one();
    match r {
        Ok(Ok(v)) => v["text"].as_str().unwrap_or("ok").to_string(),
        Ok(Err(e)) => format!("Refusé : {}", e.1),
        Err(_) => "Erreur interne.".into(),
    }
}

/// Button `d:<decision>:<option index>`.
fn decide(app: &Arc<App>, data: &str) -> String {
    let p: Vec<&str> = data.split(':').collect();
    let (Some("d"), Some(id), Some(i)) = (p.first().copied(), p.get(1).and_then(|x| x.parse::<i64>().ok()), p.get(2).and_then(|x| x.parse::<usize>().ok())) else { return "Bouton inconnu.".into() };
    let row = app.db.lock().unwrap().query_row("SELECT options,kind FROM decisions WHERE id=?", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())));
    let Ok((opts, kind)) = row else { return "Décision introuvable.".into() };
    if wui_only(&kind) {
        return "Cette décision se prend dans la WUI.".into();
    }
    let Some(o) = serde_json::from_str::<Vec<String>>(&opts).unwrap_or_default().get(i).cloned() else { return "Option inconnue.".into() };
    match dispatch(app, &Who::Ceo, "decide", &json!({"id": id, "option": o})) {
        Ok(_) => format!("Décision #{id} : « {o} » enregistré."),
        Err(e) => format!("Décision #{id} : {}", e.1),
    }
}

/// The full change must be read first: protected files and WUI releases are never approved from a phone button.
fn wui_only(kind: &str) -> bool {
    matches!(kind, "guard" | "wui_deploy")
}

async fn outbound(app: &App, tok: &str) {
    // (cursor key, id, text, buttons)
    let todo: Vec<(&str, i64, String, Option<Value>)> = {
        let c = app.db.lock().unwrap();
        let Some(_) = get(&c, "chat") else { return };
        let cur = |k: &str| get(&c, k).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
        let mut v = vec![];
        // "Décision demandée" notices are skipped: the decision itself follows, with its buttons
        for m in db::query_json(&c, "SELECT id,from_kind,from_id,body FROM messages WHERE to_agent='ceo' AND id>? AND NOT (from_kind='kernel' AND body LIKE 'Décision demandée%') ORDER BY id LIMIT 5", [cur("msg")]).unwrap_or_default() {
            let body = m["body"].as_str().unwrap_or("");
            let t = if m["from_kind"] == "kernel" { body.to_string() } else { format!("[{}] {body}", m["from_id"].as_str().unwrap_or("?")) };
            v.push(("msg", m["id"].as_i64().unwrap_or(0), t, None));
        }
        for d in db::query_json(&c, "SELECT id,project_id,kind,question,options,recommendation,default_option,deadline FROM decisions WHERE status='pending' AND id>? ORDER BY id LIMIT 5", [cur("decision")]).unwrap_or_default() {
            let s = |k: &str| d[k].as_str().unwrap_or("-").to_string();
            let (id, opts) = (d["id"].as_i64().unwrap_or(0), serde_json::from_str::<Vec<String>>(&s("options")).unwrap_or_default());
            let web = wui_only(&s("kind"));
            let kb = (!web).then(|| json!(opts.iter().enumerate().map(|(i, o)| json!([{"text": clip(o, 60), "callback_data": format!("d:{id}:{i}")}])).collect::<Vec<_>>()));
            let t = format!("Décision #{id} [{}]\n{}\n\nConseillé : {} · défaut : {} · échéance {}{}", s("project_id"), clip(&s("question"), 2500), s("recommendation"), s("default_option"), s("deadline"), if web { "\nÀ traiter dans la WUI." } else { "" });
            v.push(("decision", id, t, kb));
        }
        v
    };
    let Some(chat) = get(&app.db.lock().unwrap(), "chat") else { return };
    for (k, id, t, kb) in todo {
        match say(app, tok, &chat, &t, kb).await {
            Ok(_) => {}
            Err(e) if e.starts_with("sendMessage:") && !e.contains("Too Many") => eprintln!("telegram: {e} ({k} {id} skipped)"), // refused by Telegram: never block the queue
            Err(_) => return, // network or rate limit: retried at the next pass
        }
        set(&app.db.lock().unwrap(), k, &id.to_string());
    }
}
