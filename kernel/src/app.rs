//! Shared daemon state, identities, token estimation.
use crate::config::{load_env, Config};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LockResult, MutexGuard, RwLock};
use std::time::{Instant, SystemTime};
use tokio::sync::{Notify, Semaphore};

/// Mutex that survives a panic of its holder: one panicking request must not take the API, /rescue and the scheduler
/// down with it (invariant 7). The panic itself is still reported; SQLite statements are atomic on their own.
pub struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    pub fn new(v: T) -> Self {
        Mutex(std::sync::Mutex::new(v))
    }
    /// Always `Ok`: a poisoned lock is cleared and reused.
    pub fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        Ok(self.0.lock().unwrap_or_else(|p| {
            self.0.clear_poison();
            p.into_inner()
        }))
    }
}

#[allow(dead_code)]
pub struct Live {
    pub token: String,
    pub role: String,
    pub project: String,
    pub agent: String,
    pub task: Option<i64>,
    pub model: String,
    pub dir: PathBuf,
    pub last_activity: Instant,
    pub last_ctx: u64,
    pub kill: Option<String>,
    pub rejects: u32,
    pub accepted: bool,
    /// calls granted past the hard context limit so the agent can save and hand off (gateway closing grace)
    pub closing: u32,
    /// messages injected into the running session (Pi RPC `steer`), see cognitive::steer
    pub steer: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

pub struct App {
    pub cfg_path: PathBuf,
    pub cfg: RwLock<(Config, Option<SystemTime>)>,
    pub env: HashMap<String, String>,
    pub db: Mutex<Connection>,
    pub live: Mutex<HashMap<String, Live>>,
    pub http: reqwest::Client,
    pub sems: Mutex<HashMap<String, (usize, Arc<Semaphore>)>>,
    pub notify: Notify,
    pub ceo_token: String,
    pub exe: PathBuf,
    pub health: Mutex<HashMap<String, (Instant, bool)>>,
    /// Live capacity of local servers (llama.cpp /props): alias → (slots, per-slot ctx, loaded model). Overrides hq.toml.
    pub probed: Mutex<HashMap<String, (u32, u64, String, bool)>>,
    pub wui: Mutex<crate::wui::Sup>,
    /// children of agent jobs started by this kernel (reaped by jobs::scan)
    pub jobs: Mutex<HashMap<i64, std::process::Child>>,
}

#[derive(Clone, Debug)]
pub enum Who {
    Ceo,
    Sess { id: String, role: String, project: String, agent: String, task: Option<i64> },
}
impl Who {
    pub fn name(&self) -> String {
        match self {
            Who::Ceo => "ceo".into(),
            Who::Sess { agent, id, .. } => format!("{agent}@{id}"),
        }
    }
    pub fn role(&self) -> &str {
        match self {
            Who::Ceo => "ceo",
            Who::Sess { role, .. } => role,
        }
    }
}

pub fn random_token() -> String {
    use rand::Rng;
    let b: [u8; 24] = rand::thread_rng().gen();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Heuristic token count: ceil(chars / 3.2).
pub fn est_tokens(s: &str) -> u64 {
    ((s.chars().count() as f64) / 3.2).ceil() as u64
}

/// Truncate to roughly `budget` tokens, keeping a pointer to the full content.
pub fn truncate_tokens(s: &str, budget: u64, pointer: &str) -> String {
    if est_tokens(s) <= budget {
        return s.to_string();
    }
    let note = format!("\n[… tronqué — hq show {pointer}]");
    let keep = ((budget as f64 * 3.2) as usize).saturating_sub(note.chars().count() + 1);
    let cut: String = s.chars().take(keep).collect();
    format!("{cut}{note}")
}

impl App {
    pub fn new(cfg_path: PathBuf) -> anyhow::Result<Arc<App>> {
        let cfg = Config::load(&cfg_path)?;
        let mtime = std::fs::metadata(&cfg_path).and_then(|m| m.modified()).ok();
        let env = load_env(&cfg.paths.root.join(".env"));
        let db = crate::db::open(&cfg.var().join("hq.db"))?;
        let tok_path = cfg.ceo_token_path();
        let ceo_token = match std::fs::read_to_string(&tok_path) {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                let t = random_token();
                if let Some(d) = tok_path.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&tok_path, &t)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600))?;
                }
                t
            }
        };
        Ok(Arc::new(App {
            cfg_path,
            cfg: RwLock::new((cfg, mtime)),
            env,
            db: Mutex::new(db),
            live: Mutex::new(HashMap::new()),
            http: reqwest::Client::builder().pool_idle_timeout(std::time::Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none()).build()?,
            sems: Mutex::new(HashMap::new()),
            notify: Notify::new(),
            ceo_token,
            exe: std::env::current_exe()?,
            health: Mutex::new(HashMap::new()),
            probed: Mutex::new(HashMap::new()),
            wui: Mutex::new(Default::default()),
            jobs: Mutex::new(HashMap::new()),
        }))
    }

    /// hq.toml, with the live capacity of local servers applied (slots → resource size, ctx → model ctx).
    pub fn cfg(&self) -> Config {
        let mut c = self.cfg.read().unwrap().0.clone();
        for (alias, (slots, ctx, _, vision)) in self.probed.lock().unwrap().iter() {
            if let Some(m) = c.models.get_mut(alias) {
                m.ctx = *ctx;
                m.vision = m.vision || *vision;
                c.resources.insert(m.resource.clone(), *slots);
            }
        }
        c
    }

    /// Hot reload of hq.toml (budgets, models) when its mtime changes. Ports are not rebound.
    pub fn reload_if_changed(&self) {
        let m = std::fs::metadata(&self.cfg_path).and_then(|m| m.modified()).ok();
        let cur = self.cfg.read().unwrap().1;
        if m != cur && !crate::guard::unapproved(&self.cfg_path) {
            match Config::load(&self.cfg_path) {
                Ok(c) => *self.cfg.write().unwrap() = (c, m),
                Err(e) => eprintln!("hq.toml reload failed (keeping previous): {e:#}"),
            }
        }
    }

    /// One semaphore per resource; rebuilt when its capacity changes (permits held on the old one drain naturally).
    pub fn sem(&self, resource: &str) -> Arc<Semaphore> {
        let cap = self.cfg().resources.get(resource).copied().unwrap_or(1).max(1) as usize;
        let mut m = self.sems.lock().unwrap();
        match m.get(resource) {
            Some((c, s)) if *c == cap => s.clone(),
            _ => {
                let s = Arc::new(Semaphore::new(cap));
                m.insert(resource.to_string(), (cap, s.clone()));
                s
            }
        }
    }

    pub fn who(&self, token: &str) -> Option<Who> {
        if token.is_empty() {
            return None;
        }
        if token == self.ceo_token {
            return Some(Who::Ceo);
        }
        let live = self.live.lock().unwrap();
        live.iter().find(|(_, l)| l.token == token).map(|(id, l)| Who::Sess {
            id: id.clone(),
            role: l.role.clone(),
            project: l.project.clone(),
            agent: l.agent.clone(),
            task: l.task,
        })
    }

    pub fn touch(&self, sid: &str) {
        if let Some(l) = self.live.lock().unwrap().get_mut(sid) {
            l.last_activity = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lock_survives_a_panicking_holder() {
        let m = std::sync::Arc::new(super::Mutex::new(1));
        let m2 = m.clone();
        let r = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("expected by the test");
        });
        assert!(r.join().is_err());
        *m.lock().unwrap() += 1;
        assert_eq!(*m.lock().unwrap(), 2);
    }
}
