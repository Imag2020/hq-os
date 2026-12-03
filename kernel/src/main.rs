//! `hq` — HQ-OS kernel daemon and CLI (agents and CEO). Every CLI command goes through the HTTP API.
mod api;
mod app;
mod cognitive;
mod compiler;
mod config;
mod consult;
mod db;
mod delegation;
mod fakellm;
mod gateway;
mod growth;
mod handoff;
mod jobs;
mod knowledge;
mod progress;
mod rescue;
mod library;
mod guard;
mod maintenance;
mod scheduler;
mod session;
mod telegram;
mod threads;
mod triggers;
mod ui;
mod views;
mod wui;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "hq", about = "HQ-OS kernel and CLI", disable_help_subcommand = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum ThreadCmd {
    Open {
        #[arg(long)]
        question: String,
        /// agent ids or names, comma-separated
        #[arg(long)]
        participants: String,
        /// project (CEO/CoS; omit or "global" for a cross-project thread)
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 6.0)]
        deadline_h: f64,
        /// CEO: apply the proposals without a decision
        #[arg(long)]
        auto: bool,
    },
    Post { id: i64, #[arg(long)] file: PathBuf },
    Synthesize { id: i64, #[arg(long)] file: PathBuf },
    Show { id: Option<i64>, #[arg(long)] project: Option<String> },
}

#[derive(Subcommand)]
enum JobCmd {
    /// hq job start --name n [--timeout-min 60] [--service] -- "command"
    Start {
        #[arg(long)]
        name: String,
        #[arg(long)]
        timeout_min: Option<i64>,
        /// long-running service, restarted on failure (≤ 3/h), no timeout
        #[arg(long)]
        service: bool,
        #[arg(long)]
        project: Option<String>,
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    List { #[arg(long)] project: Option<String> },
    Log { id: String, #[arg(long, default_value_t = 40)] lines: i64, #[arg(long)] project: Option<String> },
    Stop { id: String },
}

#[derive(Subcommand)]
enum CapCmd {
    Publish {
        #[arg(long)]
        name: String,
        /// file or directory inside work/
        #[arg(long)]
        path: String,
        #[arg(long)]
        summary: String,
        #[arg(long)]
        usage: String,
        #[arg(long)]
        project: Option<String>,
    },
    Search { q: String, #[arg(long, default_value_t = 8)] k: i64 },
    Show { name: String },
    /// CEO: --status validated | deprecated | draft
    Validate { name: String, #[arg(long)] version: Option<i64>, #[arg(long, default_value = "validated")] status: String },
}

#[derive(Subcommand)]
enum CheckpointCmd {
    /// Validate and save (session of a mission agent); also commits work/
    Save { #[arg(long)] file: PathBuf },
    /// Latest checkpoint (CEO: --agent <project>.<name>)
    Show { #[arg(long)] agent: Option<String> },
}

#[derive(Subcommand)]
enum WuiCmd {
    Status,
    Deploy { sha: String },
    Rollback,
    /// Login URL for the browser (sets the CEO cookie)
    Url,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the kernel (API, gateway, scheduler)
    Daemon {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Scripted OpenAI-compatible fake LLM (tests)
    FakeLlm {
        #[arg(long)]
        bind: String,
        #[arg(long, default_value = "ok")]
        reply: String,
        #[arg(long, default_value_t = 50)]
        usage_prompt: u64,
    },
    /// Role cheat sheet
    Help,
    /// Session: your brief. CEO: preview with --project [--role] [--agent] [--task]
    Brief {
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        role: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        task: Option<i64>,
    },
    Status,
    /// CEO: WUI releases (status | deploy <sha> | rollback | url)
    Wui {
        #[command(subcommand)]
        a: WuiCmd,
    },
    /// CEO: message to the Chief of Staff, or with --project to the project lead (--deep = stronger model)
    Chat {
        body: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        deep: bool,
    },
    /// CEO: archive (hide from the WUI) a chat history, keeping the --keep most recent messages
    ChatArchive {
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value_t = 0)]
        keep: i64,
    },
    /// Async concertation: open | post | synthesize | show
    Thread {
        #[command(subcommand)]
        a: ThreadCmd,
    },
    /// CEO: one session (transcript, handoff)
    Session { id: String },
    /// CEO: purge old raw logs and session dirs now (also runs hourly)
    Purge,
    /// CEO: run the database maintenance now (integrity, backup, archive; also runs nightly)
    Maintenance,
    /// CEO: protected files. `status` (default) | `pause [min]` then edit, then `accept` (approves everything on disk)
    Guard {
        #[arg(default_value = "status")]
        op: String,
        #[arg(default_value_t = 30)]
        min: i64,
    },
    /// CEO: read model as JSON (portfolio, project, events, audit, decisions, chat, collections, system, templates)
    View {
        name: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// CEO: morning brief now (--send: also notify/e-mail)
    Morning {
        #[arg(long)]
        send: bool,
    },
    Tail,
    Show { r#ref: String },
    Logs { session: String },
    Budget {
        #[arg(long, default_value_t = 1)]
        days: i64,
    },
    Directive {
        project: String,
        body: String,
        #[arg(long)]
        agent: Option<String>,
        /// keep it in every brief until revoked (durable correction / orientation)
        #[arg(long)]
        standing: bool,
    },
    /// CEO: revoke a directive (standing or not)
    DirectiveRevoke { id: String },
    /// Directives of a project (standing, acked, revoked)
    Directives {
        #[arg(long)]
        project: Option<String>,
    },
    /// Progress of the mission agents (results, criteria, health; diagnostics last)
    Progress {
        #[arg(long)]
        project: Option<String>,
    },
    /// Model comparison (autonomy of local models): outcomes per model actually loaded
    Bench {
        #[arg(long, default_value_t = 30)]
        days: i64,
    },
    /// Async jobs and services run by the kernel (mission agents, CEO)
    Job {
        #[command(subcommand)]
        a: JobCmd,
    },
    /// Shared capabilities: publish | search | show | validate (CEO)
    Cap {
        #[command(subcommand)]
        a: CapCmd,
    },
    /// Mission agents: save | show the continuation checkpoint
    Checkpoint {
        #[command(subcommand)]
        a: CheckpointCmd,
    },
    Task {
        #[command(subcommand)]
        a: TaskCmd,
    },
    Kb {
        #[command(subcommand)]
        a: KbCmd,
    },
    /// CEO: pair the Telegram bot (prints a one-time link) or show its state
    Telegram {
        /// forget the paired account
        #[arg(long)]
        reset: bool,
    },
    /// Known Problem Database: list | add | seen | fix | win | share (written by the dream sessions)
    Kpdb {
        #[command(subcommand)]
        a: KpdbCmd,
    },
    /// Study session: add a sourced note
    Study {
        #[command(subcommand)]
        a: StudyCmd,
    },
    State {
        #[command(subcommand)]
        a: StateCmd,
    },
    Msg {
        #[command(subcommand)]
        a: MsgCmd,
    },
    Handoff {
        #[command(subcommand)]
        a: HandoffCmd,
    },
    Project {
        #[command(subcommand)]
        a: ProjectCmd,
    },
    Agent {
        #[command(subcommand)]
        a: AgentCmd,
    },
    Milestone {
        #[command(subcommand)]
        a: MilestoneCmd,
    },
    Accept {
        #[command(subcommand)]
        a: AcceptCmd,
    },
    /// Mission agent: ask a stronger model one precise question (rare; policy `consult`)
    Consult {
        question: String,
        /// file of work/ given as context (repeatable)
        #[arg(long = "file")]
        files: Vec<String>,
        /// image of work/ (png/jpg/webp, ≤ 3; consult model with vision only)
        #[arg(long = "image")]
        images: Vec<String>,
    },
    /// Ask the CEO (≤ 2 pending per project)
    AskCeo {
        #[arg(long)]
        question: String,
        /// "A|B|C"
        #[arg(long)]
        options: String,
        #[arg(long)]
        recommend: Option<String>,
        #[arg(long)]
        default: Option<String>,
        #[arg(long)]
        deadline_h: Option<f64>,
        #[arg(long)]
        project: Option<String>,
    },
    Lib {
        #[command(subcommand)]
        a: LibCmd,
    },
    Digest {
        #[command(subcommand)]
        a: DigestCmd,
    },
    /// Queue a gardener session now (CEO)
    Garden { project: String },
    Decisions,
    Decide { id: i64, option: String },
    PauseAll,
    ResumeAll,
    Urgent { project: String, on_off: String },
}

#[derive(Subcommand)]
enum LibCmd {
    Import {
        dir: PathBuf,
        #[arg(long)]
        collection: String,
        #[arg(long, default_value = "")]
        tags: String,
    },
    Search {
        q: String,
        #[arg(long)]
        collection: Option<String>,
        #[arg(short, long)]
        k: Option<i64>,
    },
    Show { r#ref: String },
}

#[derive(Subcommand)]
enum DigestCmd {
    Write {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum MilestoneCmd {
    List { project: Option<String> },
    /// planner/lead: replace milestones.md (done milestones unchanged). Lead: applied now; planner: CEO decision (default apply, 12 h)
    Propose {
        #[arg(long)]
        file: String,
        #[arg(long)]
        project: Option<String>,
    },
    Activate { project: String, id: i64 },
}

#[derive(Subcommand)]
enum AcceptCmd {
    Run {
        check: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Show { id: String },
    Create {
        #[arg(long)]
        title: String,
        #[arg(long)]
        goal: String,
        #[arg(long)]
        dod: String,
        #[arg(long)]
        priority: Option<i64>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        refs: Option<String>,
        #[arg(long)]
        max_attempts: Option<i64>,
    },
    Update {
        id: String,
        #[arg(long)]
        priority: Option<i64>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        merge_into: Option<i64>,
        #[arg(long)]
        project: Option<String>,
    },
    Review {
        id: String,
        #[arg(long)]
        accept: bool,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        note: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum KpdbCmd {
    List {
        #[arg(long)]
        project: Option<String>,
    },
    Add {
        #[arg(long)]
        problem: String,
        #[arg(long)]
        cause: String,
        #[arg(long)]
        fix: String,
        /// failed session S<id> or task T<id>
        #[arg(long)]
        evidence: String,
        /// session or task where the fix worked
        #[arg(long)]
        proof: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Seen {
        id: String,
        #[arg(long)]
        evidence: String,
        #[arg(long)]
        project: Option<String>,
    },
    Fix {
        id: String,
        #[arg(long)]
        fix: String,
        #[arg(long)]
        proof: String,
        #[arg(long)]
        project: Option<String>,
    },
    Win {
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        proof: String,
        #[arg(long)]
        project: Option<String>,
    },
    Share {
        id: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum StudyCmd {
    Add {
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum KbCmd {
    /// CEO: always include in briefs
    Pin { id: String },
    Unpin { id: String },
    Search {
        q: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(short, long)]
        k: Option<i64>,
        #[arg(long)]
        project: Option<String>,
    },
    Show { id: String },
    Verify {
        id: String,
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Reject {
        id: String,
        #[arg(long)]
        project: Option<String>,
    },
    Archive {
        id: String,
        #[arg(long)]
        project: Option<String>,
    },
    Promote {
        id: String,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Merge {
        keep: String,
        drop: String,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Edit {
        id: String,
        #[arg(long)]
        project: Option<String>,

        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        tags: Option<String>,
    },
    /// Import a wiki dir (front matter kind/title/tags) as project drafts (CEO)
    Import {
        dir: PathBuf,
        #[arg(long)]
        project: String,
    },
    Add {
        #[arg(long)]
        kind: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long, default_value = "")]
        tags: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum StateCmd {
    Get {
        key: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    Set {
        key: String,
        value: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum MsgCmd {
    Send {
        #[arg(long)]
        to: String,
        body: String,
        #[arg(long)]
        project: Option<String>,
    },
}

#[derive(Subcommand)]
enum HandoffCmd {
    Template,
    Submit { file: PathBuf },
}

#[derive(Subcommand)]
enum ProjectCmd {
    New {
        slug: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        template: Option<String>,
        #[arg(long)]
        priority: Option<i64>,
        /// role agents to create (default "planner,critic"; "" = none)
        #[arg(long)]
        roles: Option<String>,
        /// runtime of the agents (default pi)
        #[arg(long)]
        runtime: Option<String>,
        /// daily budget USD
        #[arg(long)]
        budget: Option<f64>,
        /// charter `## Mission` text
        #[arg(long)]
        mission: Option<String>,
        /// extra agents "name: specialty; name2: specialty"
        #[arg(long)]
        agents: Option<String>,
    },
    Pause { slug: String },
    Resume { slug: String },
    Archive { slug: String },
    Priority { slug: String, value: i64 },
    /// soft delete (files → var/trash/); --confirm <slug>
    Delete { slug: String, #[arg(long)] confirm: String },
}

#[derive(Subcommand)]
enum AgentCmd {
    Add {
        project: String,
        name: String,
        #[arg(long, default_value = "pi")]
        runtime: String,
        /// task (driven by tasks) | mission (persistent Cognitive Core agent)
        #[arg(long, default_value = "task")]
        mode: String,
    },
    /// CEO: task | mission (convert an existing agent; reversible)
    Mode { id: String, mode: String },
    /// Mission agent: create a sub-agent with a delegation contract
    Spawn {
        #[arg(long)]
        name: String,
        #[arg(long)]
        mission: String,
        #[arg(long)]
        expected: String,
        #[arg(long)]
        acceptance: String,
        #[arg(long)]
        context: Option<String>,
        #[arg(long)]
        temporary: bool,
        #[arg(long)]
        max_sessions: Option<i64>,
    },
    Pause { id: String },
    Resume { id: String },
    Stop { id: String },
    /// pi | script | hermes
    Runtime { id: String, runtime: String },
}

fn config_path() -> PathBuf {
    std::env::var("HQ_CONFIG").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap_or_default()).join("hqos/hq.toml"))
}

fn abs(p: PathBuf) -> String {
    std::fs::canonicalize(&p).unwrap_or(p).display().to_string()
}

fn client_call(cmd: &str, body: Value) -> i32 {
    let (api, token) = match (std::env::var("HQ_API"), std::env::var("HQ_TOKEN")) {
        (Ok(a), Ok(t)) => (a, t),
        (api, tok) => match config::Config::load(&config_path()) {
            Ok(c) => (
                api.unwrap_or_else(|_| format!("http://{}", c.server.bind)),
                tok.unwrap_or_else(|_| std::fs::read_to_string(c.ceo_token_path()).unwrap_or_default().trim().to_string()),
            ),
            Err(e) => {
                eprintln!("ERROR: no HQ_API/HQ_TOKEN and cannot read {}: {e:#}", config_path().display());
                return 2;
            }
        },
    };
    let res = reqwest::blocking::Client::new().post(format!("{api}/api/kernel/{cmd}")).bearer_auth(token).timeout(std::time::Duration::from_secs(180)).json(&body).send();
    match res {
        Err(e) => {
            eprintln!("ERROR: kernel unreachable at {api}: {e}");
            3
        }
        Ok(r) => {
            let ok = r.status().is_success();
            let v: Value = r.json().unwrap_or(json!({"error": "invalid response"}));
            if !ok {
                eprintln!("ERROR: {}", v["error"].as_str().unwrap_or("request failed"));
                return 1;
            }
            match v["text"].as_str() {
                Some(t) => println!("{}", t.trim_end()),
                None => println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default()),
            }
            if v["rejected"].as_bool() == Some(true) { 1 } else { 0 }
        }
    }
}

async fn daemon(cfg_path: PathBuf) -> anyhow::Result<()> {
    let app = app::App::new(cfg_path)?;
    let cfg = app.cfg();
    let api_l = tokio::net::TcpListener::bind(&cfg.server.bind).await?;
    let gw_l = tokio::net::TcpListener::bind(&cfg.server.gateway_bind).await?;
    guard::check(&app, false); // also after the bind; undoes edits made while the kernel was down
    app.reload_if_changed();
    scheduler::recover(&app); // after the bind: a second daemon fails above without touching the sessions of the first
    eprintln!("hq daemon: api http://{} · gateway http://{}/v1 · root {}", cfg.server.bind, cfg.server.gateway_bind, cfg.paths.root.display());
    let (a1, a2, a3) = (app.clone(), app.clone(), app.clone());
    tokio::spawn(async move { axum::serve(gw_l, gateway::router(a2)).await });
    tokio::spawn(scheduler::run(a3));
    tokio::spawn(wui::run(app.clone()));
    tokio::spawn(telegram::run(app.clone()));
    if cfg.paths.root.join("templates/system/policy.yaml").exists() && app.db.lock().unwrap().query_row("SELECT 1 FROM projects WHERE id=?", [ui::SYSTEM], |_| Ok(())).is_err() {
        let r = api::dispatch(&app, &app::Who::Ceo, "project.new", &json!({"slug": ui::SYSTEM, "name": "HQ — Chief of Staff", "template": "system", "roles": "cos", "priority": 5}));
        eprintln!("system project: {}", r.map(|v| v["text"].as_str().unwrap_or("").to_string()).unwrap_or_else(|e| e.1));
    }
    axum::serve(api_l, api::router(a1)).await?;
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::Daemon { .. } | Cmd::FakeLlm { .. }) {
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) }; // `hq ... | head` must not panic
    }
    let o = |x: Option<String>| x.map(Value::String).unwrap_or(Value::Null);
    let code = match cli.cmd {
        Cmd::Daemon { config } => {
            let rt = tokio::runtime::Runtime::new().expect("tokio");
            match rt.block_on(daemon(config.unwrap_or_else(config_path))) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("hq daemon: {e:#}");
                    1
                }
            }
        }
        Cmd::FakeLlm { bind, reply, usage_prompt } => {
            let rt = tokio::runtime::Runtime::new().expect("tokio");
            rt.block_on(fakellm::serve(bind, reply, usage_prompt)).map(|_| 0).unwrap_or(1)
        }
        Cmd::Help => client_call("help", json!({})),
        Cmd::Brief { project: None, .. } => client_call("brief", json!({})),
        Cmd::Brief { project: Some(p), role, agent, task } => client_call("brief.preview", json!({"project": p, "role": o(role), "agent": o(agent), "task": task})),
        Cmd::Lib { a } => match a {
            LibCmd::Import { dir, collection, tags } => client_call("lib.import", json!({"dir": abs(dir), "collection": collection, "tags": tags})),
            LibCmd::Search { q, collection, k } => client_call("lib.search", json!({"q": q, "collection": o(collection), "k": k})),
            LibCmd::Show { r#ref } => client_call("lib.show", json!({"ref": r#ref})),
        },
        Cmd::Digest { a: DigestCmd::Write { kind, file } } => match std::fs::read_to_string(&file) {
            Ok(c) => client_call("digest.write", json!({"kind": kind, "content": c})),
            Err(e) => {
                eprintln!("REJECTED: cannot read {}: {e}", file.display());
                1
            }
        },
        Cmd::Garden { project } => client_call("garden", json!({"project": project})),
        Cmd::Status => client_call("status", json!({})),
        Cmd::Wui { a } => match a {
            WuiCmd::Status => client_call("wui.status", json!({})),
            WuiCmd::Deploy { sha } => client_call("wui.deploy", json!({"sha": sha})),
            WuiCmd::Rollback => client_call("wui.rollback", json!({})),
            WuiCmd::Url => client_call("wui.url", json!({})),
        },
        Cmd::Chat { body, project, deep } => client_call("chat", json!({"body": body, "project": o(project), "deep": deep})),
        Cmd::ChatArchive { project, keep } => client_call("chat.archive", json!({"project": o(project), "keep": keep})),
        Cmd::Purge => client_call("purge", json!({})),
        Cmd::Maintenance => client_call("maintenance", json!({})),
        Cmd::Guard { op, min } => client_call("guard", json!({"op": op, "min": min})),
        Cmd::Session { id } => client_call("view", json!({"name": "session", "id": id})),
        Cmd::Thread { a } => match a {
            ThreadCmd::Open { question, participants, project, deadline_h, auto } => client_call("thread.open", json!({"question": question, "participants": participants, "project": o(project), "deadline_h": deadline_h, "auto": auto})),
            ThreadCmd::Show { id, project } => client_call("thread.show", json!({"id": id, "project": o(project)})),
            ThreadCmd::Post { id, file } | ThreadCmd::Synthesize { id, file } if !file.exists() => {
                eprintln!("REJECTED: cannot read {} (thread {id})", file.display());
                1
            }
            ThreadCmd::Post { id, file } => client_call("thread.post", json!({"id": id, "content": std::fs::read_to_string(file).unwrap_or_default()})),
            ThreadCmd::Synthesize { id, file } => client_call("thread.synthesize", json!({"id": id, "content": std::fs::read_to_string(file).unwrap_or_default()})),
        },
        Cmd::View { name, project } => client_call("view", json!({"name": name, "project": o(project)})),
        Cmd::Morning { send } => client_call("brief.morning", json!({"send": send})),
        Cmd::Tail => client_call("tail", json!({})),
        Cmd::Show { r#ref } => client_call("show", json!({"ref": r#ref})),
        Cmd::Logs { session } => client_call("logs", json!({"session": session})),
        Cmd::Budget { days } => client_call("budget", json!({"days": days})),
        Cmd::Directive { project, body, agent, standing } => client_call("directive", json!({"project": project, "body": body, "agent": o(agent), "standing": standing})),
        Cmd::DirectiveRevoke { id } => client_call("directive.revoke", json!({"id": id})),
        Cmd::Directives { project } => client_call("directive.list", json!({"project": o(project)})),
        Cmd::Progress { project } => client_call("progress", json!({"project": o(project)})),
        Cmd::Bench { days } => client_call("bench", json!({"days": days})),
        Cmd::Job { a } => match a {
            JobCmd::Start { name, timeout_min, service, project, cmd } => client_call("job.start", json!({"name": name, "timeout_min": timeout_min, "service": service, "project": o(project), "cmd": cmd.join(" ")})),
            JobCmd::List { project } => client_call("job.list", json!({"project": o(project)})),
            JobCmd::Log { id, lines, project } => client_call("job.log", json!({"id": id, "lines": lines, "project": o(project)})),
            JobCmd::Stop { id } => client_call("job.stop", json!({"id": id})),
        },
        Cmd::Cap { a } => match a {
            CapCmd::Publish { name, path, summary, usage, project } => client_call("cap.publish", json!({"name": name, "path": path, "summary": summary, "usage": usage, "project": o(project)})),
            CapCmd::Search { q, k } => client_call("cap.search", json!({"q": q, "k": k})),
            CapCmd::Show { name } => client_call("cap.show", json!({"name": name})),
            CapCmd::Validate { name, version, status } => client_call("cap.validate", json!({"name": name, "version": version, "status": status})),
        },
        Cmd::Checkpoint { a } => match a {
            CheckpointCmd::Save { file } => match std::fs::read_to_string(&file) {
                Ok(c) => client_call("checkpoint.save", json!({"content": c})),
                Err(e) => {
                    eprintln!("{}: {e}", file.display());
                    2
                }
            },
            CheckpointCmd::Show { agent } => client_call("checkpoint.show", json!({"agent": o(agent)})),
        },
        Cmd::Task { a } => match a {
            TaskCmd::List { status, project } => client_call("task.list", json!({"status": o(status), "project": o(project)})),
            TaskCmd::Show { id } => client_call("task.show", json!({"id": id})),
            TaskCmd::Create { title, goal, dod, priority, agent, project, refs, max_attempts } => client_call(
                "task.create",
                json!({"title": title, "goal": goal, "dod": dod, "priority": priority, "agent": o(agent), "project": o(project), "refs": o(refs), "max_attempts": max_attempts}),
            ),
            TaskCmd::Update { id, priority, status, merge_into, project } => {
                client_call("task.update", json!({"id": id, "priority": priority, "status": o(status), "merge_into": merge_into, "project": o(project)}))
            }
            TaskCmd::Review { id, accept, reject, note, project } => client_call("task.review", json!({"id": id, "accept": accept, "reject": reject, "note": note, "project": o(project)})),
        },
        Cmd::Kb { a } => match a {
            KbCmd::Search { q, kind, k, project } => client_call("kb.search", json!({"q": q, "kind": o(kind), "k": k, "project": o(project)})),
            KbCmd::Show { id } => client_call("kb.show", json!({"id": id})),
            KbCmd::Verify { id, evidence, project } => client_call("kb.verify", json!({"id": id, "evidence": o(evidence), "project": o(project)})),
            KbCmd::Reject { id, project } => client_call("kb.reject", json!({"id": id, "project": o(project)})),
            KbCmd::Archive { id, project } => client_call("kb.archive", json!({"id": id, "project": o(project)})),
            KbCmd::Promote { id, scope, project } => client_call("kb.promote", json!({"id": id, "scope": o(scope), "project": o(project)})),
            KbCmd::Merge { keep, drop, body, project } => client_call("kb.merge", json!({"id": keep, "drop": drop, "body": o(body), "project": o(project)})),
            KbCmd::Edit { id, title, body, tags, project } => client_call("kb.edit", json!({"id": id, "title": o(title), "body": o(body), "tags": o(tags), "project": o(project)})),
            KbCmd::Import { dir, project } => client_call("kb.import", json!({"dir": abs(dir), "project": project})),
            KbCmd::Pin { id } => client_call("kb.pin", json!({"id": id})),
            KbCmd::Unpin { id } => client_call("kb.unpin", json!({"id": id})),
            KbCmd::Add { kind, title, body, tags, project } => client_call("kb.add", json!({"kind": kind, "title": title, "body": body, "tags": tags, "project": o(project)})),
        },
        Cmd::Telegram { reset } => client_call("telegram", json!({"reset": reset})),
        Cmd::Kpdb { a } => match a {
            KpdbCmd::List { project } => client_call("kpdb.list", json!({"project": o(project)})),
            KpdbCmd::Add { problem, cause, fix, evidence, proof, project } => client_call("kpdb.add", json!({"problem": problem, "cause": cause, "fix": fix, "evidence": evidence, "proof": o(proof), "project": o(project)})),
            KpdbCmd::Seen { id, evidence, project } => client_call("kpdb.seen", json!({"id": id, "evidence": evidence, "project": o(project)})),
            KpdbCmd::Fix { id, fix, proof, project } => client_call("kpdb.fix", json!({"id": id, "fix": fix, "proof": proof, "project": o(project)})),
            KpdbCmd::Win { title, body, proof, project } => client_call("kpdb.win", json!({"title": title, "body": body, "proof": proof, "project": o(project)})),
            KpdbCmd::Share { id, project } => client_call("kpdb.share", json!({"id": id, "project": o(project)})),
        },
        Cmd::Study { a } => match a {
            StudyCmd::Add { title, body, url, project } => client_call("study.add", json!({"title": title, "body": body, "url": url, "project": o(project)})),
        },
        Cmd::State { a } => match a {
            StateCmd::Get { key, project } => client_call("state.get", json!({"key": o(key), "project": o(project)})),
            StateCmd::Set { key, value, project } => client_call("state.set", json!({"key": key, "value": value, "project": o(project)})),
        },
        Cmd::Msg { a } => match a {
            MsgCmd::Send { to, body, project } => client_call("msg.send", json!({"to": to, "body": body, "project": o(project)})),
        },
        Cmd::Handoff { a } => match a {
            HandoffCmd::Template => client_call("handoff.template", json!({})),
            HandoffCmd::Submit { file } => match std::fs::read_to_string(&file) {
                Ok(c) => client_call("handoff.submit", json!({"content": c})),
                Err(e) => {
                    eprintln!("REJECTED: cannot read {}: {e}", file.display());
                    1
                }
            },
        },
        Cmd::Project { a } => match a {
            ProjectCmd::New { slug, name, template, priority, roles, runtime, budget, mission, agents } => {
                client_call("project.new", json!({"slug": slug, "name": o(name), "template": o(template), "priority": priority, "roles": o(roles), "runtime": o(runtime), "budget": budget, "mission": o(mission), "agents": o(agents.map(|x| x.replace(';', "\n")))}))
            }
            ProjectCmd::Pause { slug } => client_call("project.set", json!({"project": slug, "action": "pause"})),
            ProjectCmd::Resume { slug } => client_call("project.set", json!({"project": slug, "action": "resume"})),
            ProjectCmd::Archive { slug } => client_call("project.set", json!({"project": slug, "action": "archive"})),
            ProjectCmd::Priority { slug, value } => client_call("project.set", json!({"project": slug, "action": "priority", "value": value})),
            ProjectCmd::Delete { slug, confirm } => client_call("project.set", json!({"project": slug, "action": "delete", "value": confirm})),
        },
        Cmd::Agent { a } => match a {
            AgentCmd::Add { project, name, runtime, mode } => client_call("agent.add", json!({"project": project, "name": name, "runtime": runtime, "mode": mode})),
            AgentCmd::Mode { id, mode } => client_call("agent.mode", json!({"id": id, "mode": mode})),
            AgentCmd::Spawn { name, mission, expected, acceptance, context, temporary, max_sessions } => client_call("agent.spawn", json!({"name": name, "mission": mission, "expected": expected, "acceptance": acceptance, "context": o(context), "temporary": temporary, "max_sessions": max_sessions})),
            AgentCmd::Pause { id } => client_call("agent.set", json!({"id": id, "action": "pause"})),
            AgentCmd::Resume { id } => client_call("agent.set", json!({"id": id, "action": "resume"})),
            AgentCmd::Stop { id } => client_call("agent.set", json!({"id": id, "action": "stop"})),
            AgentCmd::Runtime { id, runtime } => client_call("agent.set", json!({"id": id, "action": "runtime", "value": runtime})),
        },
        Cmd::Milestone { a } => match a {
            MilestoneCmd::List { project } => client_call("milestone.list", json!({"project": o(project)})),
            MilestoneCmd::Propose { file, project } => match std::fs::read_to_string(&file) {
                Ok(t) => client_call("milestone.propose", json!({"text": t, "project": o(project)})),
                Err(e) => {
                    eprintln!("{file}: {e}");
                    2
                }
            },
            MilestoneCmd::Activate { project, id } => client_call("milestone.activate", json!({"project": project, "id": id})),
        },
        Cmd::Accept { a: AcceptCmd::Run { check, project } } => client_call("accept.run", json!({"check": o(check), "project": o(project)})),
        Cmd::Consult { question, files, images } => client_call("consult", json!({"question": question, "files": files, "images": images})),
        Cmd::AskCeo { question, options, recommend, default, deadline_h, project } => client_call(
            "ask_ceo",
            json!({"question": question, "options": options, "recommend": o(recommend), "default": o(default), "deadline_h": deadline_h, "project": o(project)}),
        ),
        Cmd::Decisions => client_call("decisions", json!({})),
        Cmd::Decide { id, option } => client_call("decide", json!({"id": id, "option": option})),
        Cmd::PauseAll => client_call("pause_all", json!({})),
        Cmd::ResumeAll => client_call("resume_all", json!({})),
        Cmd::Urgent { project, on_off } => client_call("project.set", json!({"project": project, "action": "urgent", "value": on_off})),
    };
    std::process::exit(code);
}
