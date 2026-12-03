//! CEO-owned files (invariant 1). Agents run as the same unix user, so nothing stops a write: the kernel keeps the approved
//! version in the database, puts it back within seconds and turns the change into a CEO decision (never applied by default).
//! Budgets, jobs and hq.toml are read from the approved version only, see `approved` and `unapproved`.
//! This catches an agent that oversteps, not a hostile one (same user: it could also read the CEO token).
use crate::app::App;
use crate::config::{Config, Policy};
use crate::db::{self, now};
use anyhow::{bail, Result};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, Instant};

/// Restored when changed. A path added here to an existing scope needs one `hq guard accept` after the deploy.
const SYSTEM: &[&str] = &["hq.toml", "prompts", "deploy/offsite"];
const PROJECT: &[&str] = &["policy.yaml", "charter.md", "milestones.md", "acceptance", "prompts"];
/// Alert only: secrets never enter the database, and sources are edited during development.
const WATCH: &[&str] = &[".env", "kernel/src", "kernel/migrations", "kernel/rescue", "kernel/Cargo.toml", "templates"];
const MAX_DECISIONS_PER_DAY: i64 = 10;
const MAX_PROPOSAL: usize = 200_000;

static APPROVED: RwLock<Option<HashMap<PathBuf, String>>> = RwLock::new(None);
static PAUSED: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
/// (project, text): sent once the database lock is released. No project = message to the CEO.
static NOTICES: std::sync::Mutex<Vec<(Option<String>, String)>> = std::sync::Mutex::new(Vec::new());

#[derive(PartialEq, Clone)]
enum Disk {
    Missing,
    File(Vec<u8>, bool),
    /// symlink, directory or unreadable file in place of a regular file
    Odd,
}

struct Row {
    scope: String,
    fp: String,
    content: Option<Vec<u8>>,
    exec: bool,
}

fn fp(b: &[u8]) -> String {
    format!("{:016x}", b.iter().fold(0xcbf29ce484222325u64, |h, x| (h ^ *x as u64).wrapping_mul(0x100000001b3)))
}

fn disk(p: &Path) -> Disk {
    match std::fs::symlink_metadata(p) {
        Err(_) => Disk::Missing,
        Ok(m) if m.is_file() => std::fs::read(p).map_or(Disk::Odd, |b| Disk::File(b, m.permissions().mode() & 0o100 != 0)),
        Ok(_) => Disk::Odd,
    }
}

/// Relative paths of the files under `rel`; hidden files, editor backups and Python caches are ignored.
fn walk(root: &Path, rel: &str, out: &mut BTreeSet<String>) {
    let p = root.join(rel);
    match std::fs::symlink_metadata(&p) {
        Ok(m) if m.is_dir() => {
            for e in std::fs::read_dir(&p).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if !(n.starts_with('.') || n.ends_with('~') || n.ends_with(".pyc") || n == "__pycache__") {
                    walk(root, &format!("{rel}/{n}"), out);
                }
            }
        }
        Ok(_) => {
            out.insert(rel.to_string());
        }
        Err(_) => {}
    }
}

fn scopes(c: &Connection, cfg: &Config) -> Vec<(String, Vec<String>)> {
    let mut v = vec![("system".to_string(), SYSTEM.iter().map(|s| s.to_string()).collect::<Vec<_>>()), ("watch".to_string(), WATCH.iter().map(|s| s.to_string()).collect())];
    for p in db::query_json(c, "SELECT id FROM projects WHERE deleted_at IS NULL", []).unwrap_or_default() {
        let id = p["id"].as_str().unwrap_or("").to_string();
        if cfg.project_dir(&id).is_dir() {
            if let Ok(d) = cfg.project_dir(&id).strip_prefix(&cfg.paths.root) {
                v.push((format!("project:{id}"), PROJECT.iter().map(|f| format!("{}/{f}", d.display())).collect()));
            }
        }
    }
    v
}

fn rows(c: &Connection) -> Result<BTreeMap<String, Row>> {
    let mut st = c.prepare("SELECT path,scope,fp,content,exec FROM guarded")?;
    let r = st.query_map([], |r| Ok((r.get(0)?, Row { scope: r.get(1)?, fp: r.get(2)?, content: r.get(3)?, exec: r.get(4)? })))?;
    Ok(r.collect::<rusqlite::Result<_>>()?)
}

fn store(c: &Connection, root: &Path, scope: &str, rel: &str, d: &Disk) -> Result<()> {
    let mut g = APPROVED.write().unwrap_or_else(|p| p.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    match d {
        Disk::File(b, x) => {
            let content = (scope != "watch").then_some(b);
            c.execute("INSERT OR REPLACE INTO guarded VALUES(?,?,?,?,?,?)", params![rel, scope, fp(b), content, x, now()])?;
            remember(m, root, rel, content.map(|b| b.as_slice()));
        }
        _ => {
            c.execute("DELETE FROM guarded WHERE path=?", [rel])?;
            m.remove(&root.join(rel));
        }
    }
    // a pending proposal was made against the previous version
    c.execute("UPDATE decisions SET status='cancelled', answered_at=? WHERE status='pending' AND kind='guard' AND json_extract(payload,'$.path')=?", params![now(), rel])?;
    Ok(())
}

fn remember(m: &mut HashMap<PathBuf, String>, root: &Path, rel: &str, b: Option<&[u8]>) {
    if rel == "hq.toml" || rel.ends_with("/policy.yaml") {
        if let Some(t) = b.and_then(|b| String::from_utf8(b.to_vec()).ok()) {
            m.insert(root.join(rel), t);
        }
    }
}

/// Approved text of a policy.yaml (None: guard off or file not protected yet → read the disk).
pub fn approved(p: &Path) -> Option<String> {
    APPROVED.read().unwrap_or_else(|p| p.into_inner()).as_ref()?.get(p).cloned()
}

/// hq.toml differs from its approved version: it must not be reloaded.
pub fn unapproved(p: &Path) -> bool {
    approved(p).map_or(false, |t| std::fs::read_to_string(p).map_or(true, |d| d != t))
}

/// The kernel itself (acting for the CEO) just wrote this file. Call `scan` under the same lock before writing.
pub fn record(c: &Connection, root: &Path, p: &Path) {
    let Ok(rel) = p.strip_prefix(root) else { return };
    let rel = rel.to_string_lossy().to_string();
    if APPROVED.read().unwrap_or_else(|p| p.into_inner()).is_none() {
        return; // guard off
    }
    let scope = match rel.strip_prefix("projects/").and_then(|r| r.split('/').next()) {
        Some(p) => format!("project:{p}"),
        None => "system".into(),
    };
    if let Err(e) = store(c, root, &scope, &rel, &disk(p)) {
        eprintln!("guard: {rel}: {e:#}");
    }
}

fn paused() -> Option<u64> {
    let mut p = PAUSED.lock().unwrap_or_else(|p| p.into_inner());
    let left = p.and_then(|t| t.checked_duration_since(Instant::now())).map(|d| d.as_secs() + 1);
    if left.is_none() {
        *p = None;
    }
    left
}

fn same(r: &Row, d: &Disk) -> bool {
    matches!(d, Disk::File(b, x) if fp(b) == r.fp && r.content.as_ref().map_or(true, |a| a == b && *x == r.exec))
}

/// (scope, path, approved row, disk) of everything that differs. Scopes never seen before are recorded as they are.
fn changes(c: &Connection, cfg: &Config) -> Result<Vec<(String, String, Option<Row>, Disk)>> {
    let root = &cfg.paths.root;
    let mut known = rows(c)?;
    let mut out = vec![];
    for (scope, paths) in scopes(c, cfg) {
        let mut files = BTreeSet::new();
        paths.iter().for_each(|p| walk(root, p, &mut files));
        let mine: Vec<String> = known.iter().filter(|(_, r)| r.scope == scope).map(|(p, _)| p.clone()).collect();
        if mine.is_empty() {
            for f in &files {
                store(c, root, &scope, f, &disk(&root.join(f)))?;
            }
            continue;
        }
        files.extend(mine);
        for f in files {
            let (r, d) = (known.remove(&f), disk(&root.join(&f)));
            if r.as_ref().map_or(d == Disk::Missing, |r| same(r, &d)) {
                continue;
            }
            out.push((scope.clone(), f, r, d));
        }
    }
    Ok(out)
}

/// Compare, restore, propose. `settle`: leave a file alone while it is being written (inode changed < 1 s ago, ctime cannot be forged).
pub fn scan(c: &Connection, cfg: &Config, settle: bool) {
    if !cfg.guard.enabled {
        let _ = c.execute("DELETE FROM guarded", []);
        *APPROVED.write().unwrap_or_else(|p| p.into_inner()) = None;
        return;
    }
    if let Err(e) = scan_(c, cfg, settle) {
        eprintln!("guard: {e:#}");
    }
}

fn scan_(c: &Connection, cfg: &Config, settle: bool) -> Result<()> {
    let root = &cfg.paths.root;
    c.execute("DELETE FROM guarded WHERE scope LIKE 'project:%' AND substr(scope,9) NOT IN (SELECT id FROM projects WHERE deleted_at IS NULL)", [])?;
    if APPROVED.read().unwrap_or_else(|p| p.into_inner()).is_none() {
        let mut m = HashMap::new();
        for (p, r) in rows(c)? {
            remember(&mut m, root, &p, r.content.as_deref());
        }
        *APPROVED.write().unwrap_or_else(|p| p.into_inner()) = Some(m);
    }
    let ch = changes(c, cfg)?;
    if ch.is_empty() || paused().is_some() {
        return Ok(());
    }
    let mut watched = vec![];
    for (scope, rel, row, d) in ch {
        let p = root.join(&rel);
        if scope == "watch" {
            store(c, root, &scope, &rel, &d)?;
            watched.push(rel);
            continue;
        }
        let young = std::fs::symlink_metadata(&p).map_or(false, |m| (chrono::Utc::now().timestamp_millis() - (m.ctime() * 1000 + m.ctime_nsec() / 1_000_000)).abs() < 1000);
        if settle && young {
            continue;
        }
        if let Err(e) = block(c, cfg, &scope, &rel, row, d) {
            NOTICES.lock().unwrap_or_else(|p| p.into_inner()).push((None, format!("Fichier protégé {rel} modifié, et non rétabli : {e:#}")));
        }
    }
    if !watched.is_empty() {
        let l = watched.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
        db::audit(c, "kernel", "guard.watch", &format!("{} changed: {l}", watched.len()));
        NOTICES.lock().unwrap_or_else(|p| p.into_inner()).push((None, format!("Fichiers surveillés modifiés (non rétablis) : {l}{}. Normal si c'est vous ou une mise à jour du code.", if watched.len() > 8 { "…" } else { "" })));
    }
    Ok(())
}

/// Keep a copy of the change, put the approved version back, then ask the CEO.
fn block(c: &Connection, cfg: &Config, scope: &str, rel: &str, row: Option<Row>, d: Disk) -> Result<()> {
    let root = &cfg.paths.root;
    let dir = cfg.var().join("guard");
    std::fs::create_dir_all(&dir)?;
    let mut kept = String::new();
    if let Disk::File(b, _) = &d {
        let f = dir.join(format!("{}-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"), rel.replace('/', "_")));
        std::fs::write(&f, b)?;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600))?;
        kept = format!("var/guard/{}", f.file_name().unwrap_or_default().to_string_lossy());
    }
    let old = row.as_ref().and_then(|r| r.content.clone());
    put(root, rel, old.as_deref().map(|b| (b, row.as_ref().map_or(false, |r| r.exec))))?;

    let project = scope.strip_prefix("project:").map(String::from);
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).ok().filter(|_| b.len() <= MAX_PROPOSAL);
    // (new content or None = deletion, exec bit), or why it cannot become a proposal
    let prop: Result<(Option<String>, bool), &str> = match &d {
        Disk::Missing => Ok((None, false)),
        Disk::Odd => Err("not a regular file"),
        Disk::File(b, x) => match text(b) {
            None => Err("binary or too large"),
            Some(t) if rel.ends_with("/policy.yaml") && serde_yaml::from_str::<Policy>(&t).is_err() => Err("invalid YAML policy"),
            Some(t) if rel == "hq.toml" && toml::from_str::<Config>(&t).is_err() => Err("invalid hq.toml"),
            Some(t) => Ok((Some(t), *x)),
        },
    };
    let today: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE type='guard.blocked' AND project_id IS ? AND ts>=? AND json_extract(payload,'$.decision') IS NOT NULL", params![project, (chrono::Utc::now() - chrono::Duration::hours(24)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)], |r| r.get(0))?;
    let mut why = String::new();
    let mut decision = None;
    match prop {
        Err(e) => why = e.into(),
        Ok((new, exec)) => {
            let pend: Option<(i64, Option<String>)> = c.query_row("SELECT id,json_extract(payload,'$.content') FROM decisions WHERE status='pending' AND kind='guard' AND json_extract(payload,'$.path')=?", [rel], |r| Ok((r.get(0)?, r.get(1)?))).ok();
            match pend {
                Some((id, t)) if t == new => why = format!("already proposed: decision #{id}"),
                _ if today >= MAX_DECISIONS_PER_DAY => why = format!("{MAX_DECISIONS_PER_DAY} proposals in 24 h already"),
                _ => {
                    // never edit a pending decision: the CEO must approve exactly what they read
                    c.execute("UPDATE decisions SET status='cancelled', answered_at=? WHERE status='pending' AND kind='guard' AND json_extract(payload,'$.path')=?", params![now(), rel])?;
                    let what = match (&old, &new) { (None, _) => "ajouté", (_, None) => "supprimé", _ => "modifié" };
                    let who: Vec<String> = db::query_json(c, "SELECT DISTINCT agent_id a FROM sessions WHERE status='running' AND (?1 IS NULL OR project_id=?1)", [&project])?.iter().filter_map(|r| r["a"].as_str().map(String::from)).collect();
                    let q = format!("Fichier protégé {what} sans votre accord : {rel}. Version approuvée rétablie. Sessions en cours : {}. Appliquer ce changement ?\n{}\n(copie : {kept})",
                        if who.is_empty() { "aucune".into() } else { who.join(", ") }, diff(old.as_deref().map(String::from_utf8_lossy).as_deref().unwrap_or(""), new.as_deref().unwrap_or(""), 1500));
                    let payload = json!({"action": "guard_apply", "root": root, "scope": scope, "path": rel, "content": new, "exec": exec});
                    // no recommendation, no default: never applied without the CEO
                    c.execute("INSERT INTO decisions(project_id,asked_by,kind,question,options,payload,deadline,status) VALUES(?,'kernel','guard',?,'[\"apply\",\"reject\"]',?,?,'pending')",
                        params![project, q, payload.to_string(), (chrono::Utc::now() + chrono::Duration::days(14)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)])?;
                    decision = Some(c.last_insert_rowid());
                    db::event(c, "human.needed", project.as_deref(), Some("kernel"), None, json!({"decision": decision}));
                }
            }
        }
    }
    db::event(c, "guard.blocked", project.as_deref(), None, None, json!({"path": rel, "decision": decision, "note": why, "copy": kept}));
    db::audit(c, "kernel", "guard.blocked", &format!("{rel} restored; {}", decision.map_or(why.clone(), |d| format!("decision #{d}"))));
    if let Some(p) = project {
        let next = decision.map_or(format!("not submitted ({why})"), |d| format!("sent to the CEO as decision #{d}"));
        NOTICES.lock().unwrap_or_else(|p| p.into_inner()).push((Some(p), format!("HQ: {rel} is CEO-owned. The change was undone and {next}. Do not edit it again: propose with `hq ask-ceo` and continue without it.")));
    }
    Ok(())
}

/// Write (atomic) or remove a protected file, without following a symlink planted in its path.
fn put(root: &Path, rel: &str, content: Option<(&[u8], bool)>) -> Result<()> {
    let p = root.join(rel);
    let mut dir = root.to_path_buf();
    for part in Path::new(rel).parent().into_iter().flat_map(|d| d.components()) {
        dir.push(part);
        if std::fs::symlink_metadata(&dir).map_or(false, |m| !m.is_dir()) {
            std::fs::remove_file(&dir)?;
        }
    }
    if std::fs::symlink_metadata(&p).map_or(false, |m| m.is_dir()) {
        let aside = root.join("var/guard").join(format!("dir-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("var/guard"))?;
        std::fs::rename(&p, aside)?;
    }
    match content {
        None => {
            if std::fs::symlink_metadata(&p).is_ok() {
                std::fs::remove_file(&p)?;
            }
        }
        Some((b, exec)) => {
            std::fs::create_dir_all(&dir)?;
            let tmp = dir.join(format!(".guard-{}", ulid::Ulid::new()));
            std::fs::write(&tmp, b)?;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(if exec { 0o775 } else { 0o664 }))?;
            std::fs::rename(&tmp, &p)?;
        }
    }
    Ok(())
}

fn diff(old: &str, new: &str, max: usize) -> String {
    let (o, n): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let (so, sn): (BTreeSet<&str>, BTreeSet<&str>) = (o.iter().copied().collect(), n.iter().copied().collect());
    let del: Vec<String> = o.iter().filter(|l| !sn.contains(*l)).map(|l| format!("- {l}")).collect();
    let add: Vec<String> = n.iter().filter(|l| !so.contains(*l)).map(|l| format!("+ {l}")).collect();
    let head = format!("{} ligne(s) retirée(s), {} ajoutée(s){}", del.len(), add.len(), if del.is_empty() && add.is_empty() { " : seulement l'ordre, des répétitions ou le droit d'exécution" } else { "" });
    let all = [vec![head], del, add].concat().join("\n");
    if all.chars().count() > max { format!("{}\n[… tronqué, voir la copie]", all.chars().take(max).collect::<String>()) } else { all }
}

/// CEO answered "apply": the content comes from the decision, not from the copy on disk.
pub fn apply(c: &Connection, p: &Value) -> Result<()> {
    let (Some(root), Some(scope), Some(rel)) = (p["root"].as_str(), p["scope"].as_str(), p["path"].as_str()) else { bail!("bad payload") };
    let (root, exec) = (Path::new(root), p["exec"] == true);
    let d = match p["content"].as_str() { Some(t) => Disk::File(t.as_bytes().to_vec(), exec), None => Disk::Missing };
    put(root, rel, p["content"].as_str().map(|t| (t.as_bytes(), exec)))?;
    store(c, root, scope, rel, &d)?;
    db::audit(c, "ceo", "guard.apply", rel);
    Ok(())
}

/// Scan, then deliver the notices (both need the locks released).
pub fn check(app: &App, settle: bool) {
    let cfg = app.cfg();
    scan(&app.db.lock().unwrap(), &cfg, settle);
    let todo = std::mem::take(&mut *NOTICES.lock().unwrap_or_else(|p| p.into_inner()));
    for (project, msg) in todo {
        match project {
            Some(p) => {
                crate::cognitive::steer(app, |l| l.project == p, &msg);
            }
            // one message per day and per list of files
            None => crate::ui::notify_key(app, Some(&format!("guard:{}:{}", &now()[..10], fp(msg.as_bytes()))), "Fichiers protégés", &msg),
        }
    }
}

/// `hq guard [pause <min> | accept]`
pub fn command(app: &App, op: &str, min: i64) -> Result<Value> {
    let cfg = app.cfg();
    if !cfg.guard.enabled {
        return Ok(json!({"text": "guard disabled ([guard] enabled = false in hq.toml)"}));
    }
    let c = app.db.lock().unwrap();
    match op {
        "pause" => {
            let m = min.clamp(1, 120);
            *PAUSED.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now() + Duration::from_secs(m as u64 * 60));
            db::audit(&c, "ceo", "guard.pause", &format!("{m} min"));
            Ok(json!({"text": format!("guard paused for {m} min: edit the files, then `hq guard accept` (otherwise the edits are undone and proposed)")}))
        }
        "accept" => {
            let ch = changes(&c, &cfg)?;
            let mut t = format!("{} change(s) approved\n", ch.len());
            for (scope, rel, row, d) in &ch {
                if matches!(d, Disk::Odd) {
                    t.push_str(&format!("SKIPPED {rel}: not a regular file\n"));
                    continue;
                }
                t.push_str(&format!("{} {rel}\n", match (row, d) { (None, _) => "A", (_, Disk::Missing) => "D", _ => "M" }));
                store(&c, &cfg.paths.root, scope, rel, d)?;
            }
            *PAUSED.lock().unwrap_or_else(|p| p.into_inner()) = None;
            db::audit(&c, "ceo", "guard.accept", &t.replace('\n', " "));
            Ok(json!({"text": t, "changes": ch.len()}))
        }
        "status" => {
            let (n, w): (i64, i64) = c.query_row("SELECT COALESCE(SUM(content IS NOT NULL),0),COALESCE(SUM(content IS NULL),0) FROM guarded", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let ch: Vec<String> = changes(&c, &cfg)?.into_iter().map(|x| x.1).collect();
            let p = db::query_json(&c, "SELECT id,json_extract(payload,'$.path') path FROM decisions WHERE status='pending' AND kind='guard'", [])?;
            Ok(json!({"text": format!("{n} protected files, {w} watched · {} · {} pending decision(s) · differences now: {}", paused().map_or("active".into(), |s| format!("PAUSED {s} s")), p.len(), if ch.is_empty() { "none".into() } else { ch.join(", ") }), "protected": n, "watched": w, "pending": p, "changes": ch}))
        }
        _ => bail!("op: status | pause | accept"),
    }
}
