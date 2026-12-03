//! hq.toml (CEO-owned) and projects/<p>/policy.yaml. Both are re-read at runtime: budgets can change live.
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Clone, Debug)]
pub struct Config {
    pub server: Server,
    pub paths: Paths,
    #[serde(default)]
    pub sessions: Sessions,
    pub models: BTreeMap<String, Model>,
    /// MCP servers offered to mission sessions (Pi), opt-in per project with policy `mcp: [name]`
    #[serde(default)]
    pub mcp: BTreeMap<String, Mcp>,
    #[serde(default)]
    pub resources: BTreeMap<String, u32>,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub peak_windows: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub context: Ctx,
    #[serde(default)]
    pub runtime: Runtime,
    #[serde(default)]
    pub wui: Wui,
    #[serde(default)]
    pub notify: Notify,
    #[serde(default)]
    pub maintenance: Maintenance,
    #[serde(default)]
    pub growth: Growth,
    #[serde(default)]
    pub telegram: Telegram,
    #[serde(default)]
    pub guard: Guard,
}

/// CEO-owned files restored when changed outside the kernel (guard.rs).
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Guard {
    pub enabled: bool,
}
impl Default for Guard {
    fn default() -> Self {
        Guard { enabled: true }
    }
}

/// Nightly database maintenance (maintenance.rs). `at` = local time, "off" to disable.
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Maintenance {
    pub at: String,
    /// older technical rows move to var/archive/YYYY-MM.db (minimum 31)
    pub keep_online_days: i64,
    /// daily backups kept in var/backup
    pub backups: usize,
    /// alert thresholds
    pub db_max_mb: f64,
    pub disk_min_free_gb: f64,
}
impl Default for Maintenance {
    fn default() -> Self {
        Maintenance { at: "03:30".into(), keep_online_days: 60, backups: 7, db_max_mb: 1000.0, disk_min_free_gb: 10.0 }
    }
}

/// Always-on growth (growth.rs): study when idle, dream each night. Off unless hq.toml enables it.
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Growth {
    pub study: bool,
    /// study sessions per project per local day, and minutes between two of the same project
    pub study_per_day: i64,
    pub study_every_min: f64,
    /// local time "HH:MM", or "off"
    pub dream_at: String,
}
impl Default for Growth {
    fn default() -> Self {
        Growth { study: false, study_per_day: 4, study_every_min: 90.0, dream_at: "off".into() }
    }
}

/// Telegram channel (telegram.rs): on when TELEGRAM_BOT_TOKEN is in .env; these are technical defaults.
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Telegram {
    pub api: String,
    pub every_ms: u64,
}
impl Default for Telegram {
    fn default() -> Self {
        Telegram { api: "https://api.telegram.org".into(), every_ms: 3000 }
    }
}

/// WUI supervisor (§15). `cmd` placeholders: {port}, {python} (= root/var/py/bin/python).
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Wui {
    pub repo: String,
    pub cmd: String,
    pub blue_port: u16,
    pub green_port: u16,
    pub auto_deploy: bool,
    pub health_every_s: u64,
    pub fail_threshold: u32,
    pub old_grace_s: u64,
    pub deploy_timeout_s: u64,
}
impl Default for Wui {
    fn default() -> Self {
        Wui { repo: String::new(), cmd: "{python} -m uvicorn app:app --host 127.0.0.1 --port {port}".into(), blue_port: 9010, green_port: 9011, auto_deploy: false, health_every_s: 30, fail_threshold: 3, old_grace_s: 600, deploy_timeout_s: 60 }
    }
}

/// CEO notifications: message in the WUI + e-mail through `mailer` (subject as arg, body on stdin), max/day.
#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Notify {
    pub email_to_env: String,
    pub max_per_day: u32,
    pub digest_at: String,
    pub mailer: String,
}
impl Default for Notify {
    fn default() -> Self {
        Notify { email_to_env: "CEO_EMAIL".into(), max_per_day: 5, digest_at: "07:30".into(), mailer: "{python} {root}/tools/mailer.py".into() }
    }
}

#[derive(Deserialize, Clone, Debug)]
pub struct Server {
    pub bind: String,
    pub gateway_bind: String,
    #[serde(default = "d_tz")]
    pub timezone: String,
    pub ceo_token_file: Option<String>,
}
fn d_tz() -> String {
    "Europe/Paris".into()
}

#[derive(Deserialize, Clone, Debug)]
pub struct Paths {
    pub root: PathBuf,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Sessions {
    pub run_as: String,
    pub max_parallel: u32,
    pub inactivity_s: u64,
    pub kill_grace_s: u64,
    pub max_handoff_rejects: u32,
    pub tick_ms: u64,
    /// Queued longer than this → picked first (anti-starvation; the §10 age term alone is capped at +60).
    pub starve_after_min: f64,
    pub planner_cooldown_min: f64,
    pub acceptance_every_min: f64,
    pub acceptance_timeout_s: u64,
    pub critic_max_sessions: i64,
    /// output.log + pi/ of ended sessions are purged after keep_raw_days (transcript.md, brief, handoff stay);
    /// whole session dirs after keep_dirs_days (the DB keeps handoffs and metrics).
    pub keep_raw_days: u64,
    pub keep_dirs_days: u64,
}
impl Default for Sessions {
    fn default() -> Self {
        Sessions { run_as: String::new(), max_parallel: 3, inactivity_s: 600, kill_grace_s: 60, max_handoff_rejects: 5, tick_ms: 2000, starve_after_min: 120.0, planner_cooldown_min: 30.0, acceptance_every_min: 30.0, acceptance_timeout_s: 300, critic_max_sessions: 3, keep_raw_days: 3, keep_dirs_days: 30 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[allow(dead_code)]
pub struct Model {
    #[serde(default = "d_kind")]
    pub kind: String,
    pub base_url: String,
    /// model name sent upstream (llama.cpp ignores it: the loaded model is read from /props)
    #[serde(default)]
    pub model: String,
    /// context per session; local servers: overridden live by /props (per-slot n_ctx)
    #[serde(default = "d_ctx")]
    pub ctx: u64,
    /// Context actually allowed (soft/hard ratios apply to min(ctx, ctx_cap)). Keeps 1M-ctx paid models affordable.
    pub ctx_cap: Option<u64>,
    /// slot pool shared by the models of the same server (default: the alias); size probed live for local servers
    #[serde(default)]
    pub resource: String,
    /// routing group: a policy route naming the group (e.g. `local`) also tries every model of the group
    pub group: Option<String>,
    pub tokenize_url: Option<String>,
    pub key_env: Option<String>,
    #[serde(default)]
    pub price_in: f64,
    #[serde(default)]
    pub price_cached: f64,
    #[serde(default)]
    pub price_out: f64,
    #[serde(default)]
    pub reasoning: bool,
    /// image input; local servers: read live from /props (modalities.vision)
    #[serde(default)]
    pub vision: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Mcp {
    /// streamable HTTP endpoint, e.g. http://127.0.0.1:8000/mcp
    pub url: String,
    /// variable of .env holding the Bearer token (never written in hq.toml)
    pub token_env: Option<String>,
    #[serde(default)]
    pub description: String,
    /// Pi exposure of the tools: direct (declared like built-in tools) | deferred | codemode
    #[serde(default = "d_direct")]
    pub exposure: String,
    /// one session at a time (a shared desktop/browser): the scheduler serialises the projects using it
    #[serde(default = "d_true")]
    pub exclusive: bool,
    /// per-call timeout (s): must cover a human answering through ask_human
    #[serde(default = "d_mcp_timeout")]
    pub timeout_s: u64,
    /// where the CEO acts when asked (e.g. the noVNC page), shown in the WUI
    pub human_url: Option<String>,
    /// tools that return images: hidden when the session model has no vision
    #[serde(default)]
    pub vision_tools: Vec<String>,
}
fn d_direct() -> String {
    "direct".into()
}
fn d_true() -> bool {
    true
}
fn d_mcp_timeout() -> u64 {
    960
}
fn d_ctx() -> u64 {
    32768
}
fn d_kind() -> String {
    "openai".into()
}
impl Model {
    pub fn paid(&self) -> bool {
        self.price_in > 0.0 || self.price_out > 0.0
    }
    pub fn limit(&self) -> u64 {
        self.ctx_cap.map_or(self.ctx, |c| c.min(self.ctx))
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Budget {
    pub usd_per_day_total: f64,
}
impl Default for Budget {
    fn default() -> Self {
        Budget { usd_per_day_total: 1.0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Ctx {
    pub soft_ratio: f64,
    pub hard_ratio: f64,
    pub brief_max_tokens: u64,
    pub handoff_max_tokens: u64,
}
impl Default for Ctx {
    fn default() -> Self {
        Ctx { soft_ratio: 0.80, hard_ratio: 0.93, brief_max_tokens: 8000, handoff_max_tokens: 1200 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Runtime {
    pub pi_bin: String,
}
impl Default for Runtime {
    fn default() -> Self {
        Runtime { pi_bin: "pi".into() }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let txt = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut c: Config = toml::from_str(&txt).with_context(|| format!("parse {}", path.display()))?;
        for (alias, m) in c.models.iter_mut() {
            if m.resource.is_empty() {
                m.resource = alias.clone();
            }
        }
        Ok(c)
    }
    /// Route entries → model aliases: each entry itself (if it is a model), then the models of the group it names
    /// (other llama.cpp servers declared with `group = "local"` serve the `local` route too).
    pub fn expand_route(&self, route: &[String]) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for e in route {
            let members = self.models.iter().filter(|(k, m)| *k == e || m.group.as_deref() == Some(e.as_str())).map(|(k, _)| k.clone());
            let mut members: Vec<String> = members.collect();
            members.sort_by_key(|k| (k != e, k.clone())); // the alias itself first
            for k in members {
                if !out.contains(&k) {
                    out.push(k);
                }
            }
        }
        out
    }
    pub fn project_dir(&self, p: &str) -> PathBuf {
        self.paths.root.join("projects").join(p)
    }
    /// `{python}`/`{root}` placeholders of wui.cmd and notify.mailer.
    pub fn expand(&self, s: &str) -> String {
        s.replace("{python}", &self.paths.root.join("var/py/bin/python").display().to_string()).replace("{root}", &self.paths.root.display().to_string())
    }
    pub fn var(&self) -> PathBuf {
        self.paths.root.join("var")
    }
    pub fn ceo_token_path(&self) -> PathBuf {
        match &self.server.ceo_token_file {
            Some(p) => PathBuf::from(p),
            None => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config/hq/token"),
        }
    }
}

/// `.env` parser (KEY=VALUE, `# comments`, inline ` # comment`, optional quotes). Values never logged.
pub fn load_env(path: &Path) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let Ok(txt) = std::fs::read_to_string(path) else { return m };
    for line in txt.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else { continue };
        let mut v = v.trim();
        if let Some(i) = v.find(" #") {
            if !v.starts_with('"') && !v.starts_with('\'') {
                v = v[..i].trim();
            }
        }
        let v = v.trim_matches('"').trim_matches('\'');
        m.insert(k.trim().to_string(), v.to_string());
    }
    m
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Policy {
    pub priority: i64,
    pub wip_limit: u32,
    pub budget_usd_per_day: f64,
    pub routing: BTreeMap<String, Vec<String>>,
    pub time_budget_min: BTreeMap<String, u64>,
    pub resources: Vec<String>,
    pub env_allow: Vec<String>,
    pub stuck_sessions: u32,
    pub pause_after_failures: u32,
    pub urgent: bool,
    pub schedule: BTreeMap<String, String>,
    pub auto_advance: bool,
    /// Deterministic commands run by the kernel itself (no LLM, no session, no budget): `name: {cmd, every_min, offset_min, timeout_min}`.
    pub jobs: BTreeMap<String, Job>,
    /// Watchdog: an agent auto-paused by the failure rules, with ready tasks, is resumed after this many minutes (0 = never; max 3/24 h).
    pub auto_resume_after_min: f64,
    /// Watchdog: a ready task with no session for this long emits `task.stale` (wakes the planner), once per task state.
    pub stale_ready_min: f64,
    /// Watchdog: a task blocked for this long with no pending decision about it opens one (0 = never; needs a planner).
    pub blocked_ask_min: f64,
    /// No paid model at all for this project (scheduler + gateway): local-autonomy experiments.
    pub local_only: bool,
    /// `project new` creates this agent in `mission` mode (Cognitive Core) and no role agents by default.
    pub root_agent: Option<String>,
    /// agent that answers the CEO chat of the project (default: its root mission agent, else the planner)
    pub chat_agent: Option<String>,
    /// Scheduling and recovery of mission agents (role `core`).
    pub core: CoreCfg,
    /// a pending decision with a recommended option is answered with it after this many minutes (0 = never);
    /// WUI deploys are excluded (always the CEO)
    pub decision_timeout_min: f64,
    /// `hq consult`: a mission agent asks a stronger model one precise question (disabled without `model`)
    pub consult: ConsultCfg,
    /// MCP servers of hq.toml this project's mission agents may use (e.g. [desktop])
    pub mcp: Vec<String>,
    /// Async jobs and services started by agents (`hq job start`), enforced by the kernel.
    pub agent_jobs: JobLimits,
    /// Sub-agents created by mission agents (`hq agent spawn`), enforced by the kernel.
    pub delegation: Delegation,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct JobLimits {
    pub max_running: i64,
    pub max_services: i64,
    pub max_timeout_min: i64,
    /// virtual memory limit per job (MB, `ulimit -v`; 0 = none)
    pub mem_mb: i64,
}
impl Default for JobLimits {
    fn default() -> Self {
        JobLimits { max_running: 3, max_services: 2, max_timeout_min: 720, mem_mb: 0 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ConsultCfg {
    pub model: Option<String>,
    pub max_per_day: i64,
    pub usd_per_day: f64,
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}
impl Default for ConsultCfg {
    fn default() -> Self {
        ConsultCfg { model: None, max_per_day: 5, usd_per_day: 0.30, max_input_tokens: 8000, max_output_tokens: 3000 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Delegation {
    /// root = depth 0; its sub-agents 1; theirs 2 …
    pub max_depth: i64,
    /// active mission agents in the project (root included)
    pub max_agents: i64,
}
impl Default for Delegation {
    fn default() -> Self {
        Delegation { max_depth: 2, max_agents: 5 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(default)]
pub struct CoreCfg {
    /// minutes between two sessions when the agent asked to continue
    pub cooldown_min: f64,
    pub max_sessions_per_day: i64,
    /// consecutive failed sessions before the agent is paused (CEO decision); backoff in between
    pub max_failures: i64,
    /// consecutive sessions without observable progress before a forced pause of 30 min (agent.stagnating)
    pub stagnation_sessions: i64,
    /// share of the model context given to the brief (capped by context.brief_max_tokens)
    pub brief_ratio: f64,
    /// wait before the next session after the 1st, 2nd, … consecutive failure (minutes; last value repeats)
    pub backoff_min: Vec<f64>,
    /// stagnation signal `no_results`: no new proven result for this many hours (with enough sessions)
    pub no_results_hours: f64,
    /// wait imposed when stagnation is detected (minutes)
    pub stagnation_pause_min: f64,
    /// model alias that writes the continuation of a session cut without any saved state (CEO choice; may be paid,
    /// even for a local_only project: the kernel makes this one call, never the agent)
    pub rescue_model: Option<String>,
    /// cap of rescue spending per project per rolling 24 h (USD)
    pub rescue_usd_per_day: f64,
}
impl Default for CoreCfg {
    fn default() -> Self {
        CoreCfg { cooldown_min: 1.0, max_sessions_per_day: 48, max_failures: 5, stagnation_sessions: 4, brief_ratio: 0.15, backoff_min: vec![0.0, 2.0, 10.0, 30.0, 60.0], no_results_hours: 24.0, stagnation_pause_min: 30.0, rescue_model: None, rescue_usd_per_day: 0.20 }
    }
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Job {
    pub cmd: String,
    pub every_min: u64,
    pub offset_min: u64,
    pub timeout_min: u64,
}
impl Default for Policy {
    fn default() -> Self {
        Policy {
            priority: 3,
            wip_limit: 6,
            budget_usd_per_day: 1.5,
            routing: BTreeMap::new(),
            time_budget_min: BTreeMap::new(),
            resources: vec![],
            env_allow: vec![],
            stuck_sessions: 8,
            pause_after_failures: 3,
            urgent: false,
            schedule: BTreeMap::new(),
            auto_advance: false,
            jobs: BTreeMap::new(),
            auto_resume_after_min: 0.0,
            stale_ready_min: 120.0,
            blocked_ask_min: 120.0,
            local_only: false,
            root_agent: None,
            chat_agent: None,
            mcp: vec![],
            consult: ConsultCfg::default(),
            decision_timeout_min: 60.0,
            core: CoreCfg::default(),
            agent_jobs: JobLimits::default(),
            delegation: Delegation::default(),
        }
    }
}
impl Policy {
    pub fn load(cfg: &Config, project: &str) -> Policy {
        let p = cfg.project_dir(project).join("policy.yaml");
        crate::guard::approved(&p).or_else(|| std::fs::read_to_string(p).ok()).and_then(|t| serde_yaml::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn route(&self, role: &str) -> Vec<String> {
        self.routing.get(role).cloned().unwrap_or_else(|| vec!["local".into()])
    }
    /// Paid models are allowed for this project (false under `local_only`).
    pub fn paid_ok(&self) -> bool {
        !self.local_only
    }
    pub fn time_budget_s(&self, role: &str) -> u64 {
        let d = match role {
            "executor" | "core" => 40,
            "gardener" | "dream" => 30,
            "study" => 15,
            "lead" => 20, // the lead acts (tasks, agents, milestones), not only answers
            "cos" | "thread" => 10,
            _ => 15,
        };
        self.time_budget_min.get(role).copied().unwrap_or(d) * 60
    }
}

/// True if `now` (or now + duration) falls in one of the `HH:MM-HH:MM@Zone` windows on a weekday.
pub fn in_peak(windows: &[String], dur_s: i64) -> bool {
    use chrono::{Datelike, Timelike};
    let now = chrono::Utc::now();
    windows.iter().any(|w| {
        let (span, zone) = w.split_once('@').unwrap_or((w.as_str(), "UTC"));
        let Ok(tz) = zone.parse::<chrono_tz::Tz>() else { return false };
        let Some((a, b)) = span.split_once('-') else { return false };
        let mins = |s: &str| -> Option<u32> {
            let (h, m) = s.split_once(':')?;
            Some(h.parse::<u32>().ok()? * 60 + m.parse::<u32>().ok()?)
        };
        let (Some(a), Some(b)) = (mins(a), mins(b)) else { return false };
        [now, now + chrono::Duration::seconds(dur_s)].iter().any(|t| {
            let l = t.with_timezone(&tz);
            if l.weekday().number_from_monday() > 5 {
                return false;
            }
            let x = l.hour() * 60 + l.minute();
            if a < b { a <= x && x < b } else { x >= a || x < b }
        })
    })
}

/// Set `key: val` (or `parent.key` → indented `  key: val` under `parent:`) in a policy.yaml, keeping the rest.
pub fn set_policy_key(path: &Path, key: &str, val: &str) -> std::io::Result<()> {
    let t = std::fs::read_to_string(path).unwrap_or_default();
    let (parent, k) = match key.split_once('.') {
        Some((p, k)) => (Some(p), k),
        None => (None, key),
    };
    let pat = if parent.is_some() { format!("  {k}:") } else { format!("{k}:") };
    let (mut out, mut found, mut inside) = (vec![], false, parent.is_none());
    for l in t.lines() {
        if let Some(p) = parent {
            if !l.starts_with(' ') && !l.starts_with('#') && !l.trim().is_empty() {
                inside = l.starts_with(&format!("{p}:"));
            }
        }
        if inside && !found && l.starts_with(&pat) {
            out.push(format!("{pat} {val}"));
            found = true;
        } else {
            out.push(l.to_string());
        }
    }
    if !found {
        match parent {
            None => out.push(format!("{k}: {val}")),
            Some(p) => match out.iter().position(|l| l.starts_with(&format!("{p}:"))) {
                Some(i) => out.insert(i + 1, format!("  {k}: {val}")),
                None => {
                    out.push(format!("{p}:"));
                    out.push(format!("  {k}: {val}"));
                }
            },
        }
    }
    std::fs::write(path, out.join("\n") + "\n")
}

/// Set `key = val` (val is a TOML literal) inside `[section]` of hq.toml, keeping comments and the rest (CEO edits from the WUI).
pub fn set_toml_key(path: &Path, section: &str, key: &str, val: &str) -> std::io::Result<()> {
    let t = std::fs::read_to_string(path)?;
    let head = format!("[{section}]");
    let (mut out, mut inside, mut done) = (vec![], false, false);
    for l in t.lines() {
        let tl = l.trim_start();
        if tl.starts_with('[') {
            if inside && !done {
                out.push(format!("{key} = {val}"));
                done = true;
            }
            inside = tl.starts_with(&head);
        }
        if inside && !done && tl.split(['=', ' ']).next() == Some(key) {
            let comment = l.find(" #").map(|i| format!("   {}", l[i..].trim_start())).unwrap_or_default();
            out.push(format!("{key} = {val}{comment}"));
            done = true;
            continue;
        }
        out.push(l.to_string());
    }
    if !done {
        if !inside {
            out.push(String::new());
            out.push(head);
        }
        out.push(format!("{key} = {val}"));
    }
    let _ = toml::from_str::<toml::Value>(&(out.join("\n") + "\n")).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    std::fs::write(path, out.join("\n") + "\n")
}
