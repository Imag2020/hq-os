//! P1 acceptance (b)–(f) and P2 acceptance, without GPU: fake LLM (`hq fake-llm`) + `script` runtime.
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HQ: &str = env!("CARGO_BIN_EXE_hq");

struct Env {
    root: PathBuf,
    api: String,
    fake: String,
    token: String,
    procs: Vec<Child>,
}
impl Drop for Env {
    fn drop(&mut self) {
        for p in self.procs.iter_mut() {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn setup(name: &str, usage_prompt: u64, local_ctx: u64, extra_toml: &str) -> Env {
    setup2(name, usage_prompt, local_ctx, extra_toml, "")
}

fn setup2(name: &str, usage_prompt: u64, local_ctx: u64, extra_toml: &str, sess: &str) -> Env {
    setup_with(name, usage_prompt, local_ctx, extra_toml, sess, &[], &[])
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let d = to.join(e.file_name());
        if e.path().is_dir() { copy_dir(&e.path(), &d) } else { std::fs::copy(e.path(), &d).unwrap(); }
    }
}

/// `templates`: repo templates to copy (the CI `generic` is always a minimal one without agents);
/// `files`: (relative path, content) written before the daemon starts.
fn setup_with(name: &str, usage_prompt: u64, local_ctx: u64, extra_toml: &str, sess: &str, templates: &[&str], files: &[(&str, &str)]) -> Env {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(root.join("prompts/roles")).unwrap();
    let tsrc = Path::new(env!("CARGO_MANIFEST_DIR")).join("../templates");
    let g = root.join("templates/generic");
    std::fs::create_dir_all(&g).unwrap();
    for f in ["charter.md", "policy.yaml"] {
        std::fs::copy(tsrc.join("generic").join(f), g.join(f)).unwrap();
    }
    std::fs::write(g.join("milestones.md"), "# Milestones\n\n## M1 — first milestone\ngoal: (CEO: verifiable goal)\nchecks: \n").unwrap();
    for t in templates {
        copy_dir(&tsrc.join(t), &root.join("templates").join(t));
    }
    for (f, c) in files {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../prompts");
    std::fs::copy(src.join("RUN.md"), root.join("prompts/RUN.md")).unwrap();
    std::fs::copy(src.join("roles/executor.md"), root.join("prompts/roles/executor.md")).unwrap();
    std::fs::copy(src.join("roles/cos.md"), root.join("prompts/roles/cos.md")).unwrap();
    std::fs::copy(src.join("CORE.md"), root.join("prompts/CORE.md")).unwrap();
    let (pf, pa, pg) = (port(), port(), port());
    let fake = Command::new(HQ).args(["fake-llm", "--bind", &format!("127.0.0.1:{pf}"), "--usage-prompt", &usage_prompt.to_string()]).stderr(Stdio::null()).spawn().unwrap();
    let toml = format!(
        r#"[server]
bind = "127.0.0.1:{pa}"
gateway_bind = "127.0.0.1:{pg}"
ceo_token_file = "{root}/ceo.token"
[paths]
root = "{root}"
[sessions]
tick_ms = 200
inactivity_s = 30
kill_grace_s = 5
{sess}
[models.local]
base_url = "http://127.0.0.1:{pf}/v1"
model = "fake-local"
ctx = {local_ctx}
resource = "local"
[resources]
local = 1
deepseek = 2
{extra_toml}
{guard}
"#,
        root = root.display(),
        guard = if extra_toml.contains("[guard]") { "" } else { "[guard]\nenabled = false" }, // most tests edit policies by hand
        extra_toml = extra_toml.replace("{FAKE}", &format!("http://127.0.0.1:{pf}"))
    );
    std::fs::write(root.join("hq.toml"), toml).unwrap();
    let log = std::fs::File::create(root.join("daemon.log")).unwrap();
    let daemon = Command::new(HQ).args(["daemon", "--config"]).arg(root.join("hq.toml")).stderr(log).spawn().unwrap();
    let api = format!("http://127.0.0.1:{pa}");
    let t0 = Instant::now();
    while reqwest::blocking::get(format!("{api}/api/kernel/health")).is_err() {
        assert!(t0.elapsed() < Duration::from_secs(10), "daemon did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    let token = std::fs::read_to_string(root.join("ceo.token")).unwrap().trim().to_string();
    Env { root, api, fake: format!("http://127.0.0.1:{pf}"), token, procs: vec![fake, daemon] }
}

impl Env {
    fn hq(&self, args: &[&str]) -> (i32, String) {
        let o = Command::new(HQ).args(args).env("HQ_API", &self.api).env("HQ_TOKEN", &self.token).output().unwrap();
        (o.status.code().unwrap_or(-1), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    }
    fn call(&self, cmd: &str, body: Value) -> Value {
        reqwest::blocking::Client::new().post(format!("{}/api/kernel/{cmd}", self.api)).bearer_auth(&self.token).json(&body).send().unwrap().json().unwrap()
    }
    fn project(&self, p: &str, agent: &str, script: &str) {
        assert_eq!(self.hq(&["project", "new", p, "--roles", ""]).0, 0);
        assert_eq!(self.hq(&["agent", "add", p, agent, "--runtime", "script"]).0, 0);
        std::fs::write(self.root.join(format!("projects/{p}/agents/{agent}.sh")), script).unwrap();
    }
    fn task(&self, id: i64) -> Value {
        self.call("task.show", json!({"id": id}))["data"].clone()
    }
    fn wait<F: Fn(&Value) -> bool>(&self, id: i64, f: F, secs: u64) -> Value {
        let t0 = Instant::now();
        loop {
            let t = self.task(id);
            if f(&t) {
                return t;
            }
            assert!(t0.elapsed() < Duration::from_secs(secs), "timeout; task={t}\nlog={}", std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    fn sessions(&self, task: i64) -> Vec<Value> {
        let c = rusqlite::Connection::open(self.root.join("var/hq.db")).unwrap();
        let mut st = c.prepare("SELECT id,status,model,brief_tokens,brief_blocks,exit_reason,dir FROM sessions WHERE task_id=? ORDER BY queued_at").unwrap();
        st.query_map([task], |r| {
            Ok(json!({"id": r.get::<_, String>(0)?, "status": r.get::<_, String>(1)?, "model": r.get::<_, Option<String>>(2)?, "brief_tokens": r.get::<_, Option<i64>>(3)?,
                      "brief_blocks": r.get::<_, Option<String>>(4)?, "exit_reason": r.get::<_, Option<String>>(5)?, "dir": r.get::<_, Option<String>>(6)?}))
        })
        .unwrap()
        .flatten()
        .collect()
    }
    fn create_task(&self, p: &str, title: &str) -> i64 {
        let (code, out) = self.hq(&["task", "create", "--project", p, "--title", title, "--goal", "Write hello.txt with today's date", "--dod", "hello.txt exists and contains YYYY-MM-DD"]);
        assert_eq!(code, 0, "{out}");
        out.trim().trim_start_matches('T').split_whitespace().next().unwrap().parse().unwrap()
    }
}

const FILL: &str = r#"
fill() { python3 - "$1" "$2" <<'PY'
import json,sys; p=sys.argv[1]; h=json.load(open(p))
h.update(outcome="done", summary=sys.argv[2], evidence=[{"type":"file","ref":"hello.txt","note":"contains the date"}],
 learned=[{"kind":"lesson","title":"hello files hold the UTC date","body":"Use date -u +%F to write it.","tags":["hello"]}])
json.dump(h,open(p,"w"))
PY
}
"#;

fn chat(content_expr: &str, out: &str) -> String {
    format!(
        r#"python3 -c "import json;print(json.dumps({{'model':'x','messages':[{{'role':'user','content':{content_expr}}}]}}))" > "$HQ_SESSION_DIR/req.json"
curl -s -o "$HQ_SESSION_DIR/{out}.json" -w '%{{http_code}}' "$OPENAI_BASE_URL/chat/completions" -H "Authorization: Bearer $OPENAI_API_KEY" -H 'content-type: application/json' -d @"$HQ_SESSION_DIR/req.json" > "$HQ_SESSION_DIR/{out}.code"
"#
    )
}

/// (b) task → review through the full loop; (c) oversized handoff repaired, unprovable one rejected precisely; (f) brief_blocks ≤ 8000.
#[test]
fn hello_to_review() {
    let e = setup("hello", 50, 65536, "");
    let script = format!(
        "set -e\n{FILL}\n{}\ndate -u +%F > hello.txt\nhq handoff template > \"$HQ_SESSION_DIR/handoff.json\"\n\
         python3 -c \"import json;h=json.load(open('$HQ_SESSION_DIR/handoff.json'));h.update(outcome='done',summary='x'*5000);json.dump(h,open('$HQ_SESSION_DIR/big.json','w'))\"\n\
         hq handoff submit \"$HQ_SESSION_DIR/big.json\" > \"$HQ_SESSION_DIR/reject.txt\" || true\n\
         fill \"$HQ_SESSION_DIR/handoff.json\" 'Created hello.txt with the UTC date.'\nhq handoff submit \"$HQ_SESSION_DIR/handoff.json\"\n",
        chat("'say ok'", "llm")
    );
    e.project("hello", "bot", &script);
    let id = e.create_task("hello", "create hello.txt");
    let t = e.wait(id, |t| t["status"] == "review", 30);
    assert_eq!(t["attempts"], 0);
    let s = &e.sessions(id)[0];
    assert_eq!(s["status"], "ok", "{s}");
    let dir = PathBuf::from(s["dir"].as_str().unwrap());
    // (c)
    let rej = std::fs::read_to_string(dir.join("reject.txt")).unwrap();
    // what can be repaired is repaired (summary cut to 600); what cannot (done without evidence) is rejected precisely
    assert!(rej.starts_with("REJECTED:") && rej.contains("outcome=done requires at least one evidence item") && !rej.contains("summary"), "{rej}");
    // gateway call went through, and was metered
    assert_eq!(std::fs::read_to_string(dir.join("llm.code")).unwrap(), "200");
    let (_, budget) = e.hq(&["budget"]);
    assert!(budget.contains("local in=50"), "{budget}");
    // (f)
    let total = s["brief_tokens"].as_i64().unwrap();
    let blocks: Value = serde_json::from_str(s["brief_blocks"].as_str().unwrap()).unwrap();
    assert!(total > 0 && total <= 8000, "brief_tokens={total}");
    assert!(blocks["knowledge"].as_i64().unwrap() <= 2000 && blocks["task"].as_i64().is_some(), "{blocks}");
    let brief = std::fs::read_to_string(dir.join("BRIEF.md")).unwrap();
    assert!(brief.contains("create hello.txt") && brief.contains("## Your task"));
    // post-processing: commit, views, learned → draft knowledge
    let work = e.root.join("projects/hello/work");
    assert!(std::fs::read_to_string(work.join("hello.txt")).unwrap().trim().len() == 10);
    // the commit and the views follow the status change at the end of the session
    let want = format!("hq: session {} executor task#{id}", s["id"].as_str().unwrap());
    e.until("work/ commit", || String::from_utf8_lossy(&Command::new("git").arg("-C").arg(&work).args(["log", "--oneline"]).output().unwrap().stdout).contains(&want), 10);
    e.until("views", || std::fs::read_to_string(e.root.join("projects/hello/views/TASKS.md")).map(|t| t.contains("review")).unwrap_or(false), 10);
    let (_, kb) = e.hq(&["kb", "search", "hello date", "--project", "hello"]);
    assert!(kb.contains("|lesson|0.5] hello files hold the UTC date"), "{kb}");
}

/// (d) hard context limit: soft warning injected first, then 400 + kill + auto handoff interrupted + task ready, attempts=1.
#[test]
fn hard_context_kill() {
    let e = setup("hard", 50, 4000, "");
    let script = format!("if [ -f .tried ]; then sleep 120; fi\ntouch .tried\n{}\n{}\nsleep 120\n", chat("'a'*10600", "soft"), chat("'a'*13000", "hard"));
    e.project("big", "bot", &script);
    let id = e.create_task("big", "overflow");
    let t = e.wait(id, |t| t["attempts"] == 1, 30);
    assert_eq!(t["attempts"], 1);
    let (_, tail) = e.hq(&["tail"]);
    assert!(tail.lines().any(|l| l.contains("task.ready") && l.contains("\"retry\":1")), "{tail}");
    let s = &e.sessions(id)[0];
    assert_eq!(s["status"], "killed", "{s}");
    assert!(s["exit_reason"].as_str().unwrap().starts_with("context_hard_limit"), "{s}");
    let dir = PathBuf::from(s["dir"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(dir.join("soft.code")).unwrap(), "200");
    assert_eq!(std::fs::read_to_string(dir.join("hard.code")).unwrap(), "400");
    assert!(std::fs::read_to_string(dir.join("hard.json")).unwrap().contains("context_hard_limit"));
    let seen: Value = reqwest::blocking::get(format!("{}/requests", e.fake)).unwrap().json().unwrap();
    let last = seen[0]["messages"][0]["content"].as_str().unwrap();
    assert!(last.ends_with("CONTEXT WARNING: 80% used. Stop now, write handoff.json, run 'hq handoff submit'."));
    assert_eq!(seen.as_array().unwrap().len(), 1, "hard-limited call must not reach the model");
    let h = e.call("show", json!({"ref": format!("S{}", s["id"].as_str().unwrap())}));
    assert_eq!(h["data"]["handoff"]["outcome"], "interrupted");
}

/// (e) paid budget exceeded: 429 budget_exceeded inside the session, next session falls back to local.
#[test]
fn budget_fallback_to_local() {
    let extra = r#"
[models.ds_flash]
base_url = "BASE"
model = "fake-flash"
ctx = 1000000
ctx_cap = 64000
resource = "deepseek"
price_in = 1.0
price_out = 1.0
[budget]
usd_per_day_total = 10.0
"#;
    // fake usage: 30k prompt tokens → $0.03 per call at $1/M (below the 64K context guard)
    let mut e = setup("budget", 30_000, 65536, "");
    let toml = std::fs::read_to_string(e.root.join("hq.toml")).unwrap();
    let base = toml.lines().find(|l| l.starts_with("base_url")).unwrap().split('"').nth(1).unwrap().to_string();
    std::fs::write(e.root.join("hq.toml"), format!("{toml}{}", extra.replace("BASE", &base))).unwrap();
    std::thread::sleep(Duration::from_millis(600)); // hot reload
    let script = format!("set -e\n{FILL}\n{}{}date -u +%F > hello.txt\nhq handoff template > \"$HQ_SESSION_DIR/handoff.json\"\nfill \"$HQ_SESSION_DIR/handoff.json\" 'two calls made'\nhq handoff submit \"$HQ_SESSION_DIR/handoff.json\"\n", chat("'one'", "c1"), chat("'two'", "c2"));
    e.project("money", "bot", &script);
    std::fs::write(e.root.join("projects/money/policy.yaml"), "budget_usd_per_day: 0.02\nrouting:\n  executor: [ds_flash, local]\n").unwrap();
    let t1 = e.create_task("money", "first");
    e.wait(t1, |t| t["status"] == "review", 30);
    let s1 = &e.sessions(t1)[0];
    assert_eq!(s1["model"], "ds_flash");
    let d1 = PathBuf::from(s1["dir"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(d1.join("c1.code")).unwrap(), "200");
    assert_eq!(std::fs::read_to_string(d1.join("c2.code")).unwrap(), "429");
    assert!(std::fs::read_to_string(d1.join("c2.json")).unwrap().contains("budget_exceeded"));
    let t2 = e.create_task("money", "second");
    e.wait(t2, |t| t["status"] == "review", 30);
    let s2 = &e.sessions(t2)[0];
    assert_eq!(s2["model"], "local", "after budget exceeded the next session must run on local");
    let d2 = PathBuf::from(s2["dir"].as_str().unwrap());
    assert_eq!(std::fs::read_to_string(d2.join("c2.code")).unwrap(), "200");
    let (_, tail) = e.hq(&["tail"]);
    assert!(tail.contains("budget.exceeded"), "{tail}");
    e.procs.truncate(2);
}

/// Permissions are enforced by the kernel: a session token cannot act as CEO or outside its role.
#[test]
fn permissions_and_wip() {
    let e = setup("perm", 50, 65536, "");
    let script = "hq project new evil > \"$HQ_SESSION_DIR/p.txt\" 2>&1; hq task create --title a --goal b --dod c > \"$HQ_SESSION_DIR/t.txt\" 2>&1; hq state set foo 1 > \"$HQ_SESSION_DIR/s.txt\" 2>&1; hq state set bot.k 1 > \"$HQ_SESSION_DIR/s2.txt\" 2>&1; sleep 1\n";
    e.project("perm", "bot", script);
    std::fs::write(e.root.join("projects/perm/policy.yaml"), "wip_limit: 2\n").unwrap();
    let id = e.create_task("perm", "one");
    let t = e.wait(id, |t| t["attempts"] == 1, 30);
    assert_eq!(t["attempts"], 1);
    let d = PathBuf::from(e.sessions(id)[0]["dir"].as_str().unwrap().to_string());
    assert!(std::fs::read_to_string(d.join("p.txt")).unwrap().contains("role executor may not do this"));
    assert!(std::fs::read_to_string(d.join("t.txt")).unwrap().contains("role executor may not do this"));
    assert!(std::fs::read_to_string(d.join("s.txt")).unwrap().contains("may only set keys prefixed 'bot.'"));
    assert!(std::fs::read_to_string(d.join("s2.txt")).unwrap().contains("bot.k set"));
    e.create_task("perm", "two");
    let (code, out) = e.hq(&["task", "create", "--project", "perm", "--title", "3", "--goal", "g", "--dod", "d"]);
    assert_eq!(code, 1);
    assert!(out.contains("close, merge or cancel a task first"), "{out}");
}

// ---------------- P2 ----------------

const HO: &str = r#"
ho() { hq handoff template > "$HQ_SESSION_DIR/h.json"; python3 - "$HQ_SESSION_DIR/h.json" "$1" "${2:-}" <<'PY'
import json,sys; p=sys.argv[1]; h=json.load(open(p))
h.update(outcome="done", summary=sys.argv[2], evidence=[{"type":"command","ref":"script","note":"ok"}])
if sys.argv[3]: h["acked_directives"]=[int(sys.argv[3])]
json.dump(h,open(p,"w"))
PY
hq handoff submit "$HQ_SESSION_DIR/h.json"; }
"#;

impl Env {
    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.root.join("var/hq.db")).unwrap()
    }
    fn col(&self, sql: &str) -> Vec<String> {
        let c = self.db();
        let mut st = c.prepare(sql).unwrap();
        st.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().collect()
    }
    fn script(&self, p: &str, agent: &str, body: &str) {
        std::fs::write(self.root.join(format!("projects/{p}/agents/{agent}.sh")), format!("set -e\n{HO}\n{body}")).unwrap();
    }
    fn until<F: Fn() -> bool>(&self, what: &str, f: F, secs: u64) {
        let t0 = Instant::now();
        while !f() {
            assert!(t0.elapsed() < Duration::from_secs(secs), "timeout: {what}\nlog={}", std::fs::read_to_string(self.root.join("daemon.log")).unwrap_or_default());
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Two projects (priority 5 and 2) share the single local slot: score order, and no starvation thanks to aging.
#[test]
fn priority_and_aging() {
    let e = setup2("prio", 50, 65536, "", "starve_after_min = 0.05");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    for (p, prio) in [("pa", "5"), ("pb", "2")] {
        assert_eq!(e.hq(&["project", "new", p, "--priority", prio, "--roles", ""]).0, 0);
        assert_eq!(e.hq(&["agent", "add", p, "bot", "--runtime", "script"]).0, 0);
        e.script(p, "bot", "sleep 2\nho slow\n");
    }
    let a: Vec<i64> = (0..3).map(|i| e.create_task("pa", &format!("a{i}"))).collect();
    let b = e.create_task("pb", "b0");
    std::thread::sleep(Duration::from_millis(600)); // both queued, same age
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    for t in a.iter().chain([&b]) {
        e.wait(*t, |t| t["status"] == "review", 60);
    }
    let order = e.col("SELECT s.project_id FROM events e JOIN sessions s ON s.id=json_extract(e.payload,'$.session') WHERE e.type='session.started' ORDER BY e.id");
    assert_eq!(order.len(), 4, "{order:?}");
    assert_eq!(order[0], "pa", "higher score first: {order:?}");
    assert_ne!(order[3], "pb", "pb must not starve behind all of pa: {order:?}");
}

/// planner → executor → critic (reject) → executor → critic (accept).
#[test]
fn planner_executor_critic_cycle() {
    let e = setup("cycle", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "cyc", "--runtime", "script"]).0, 0);
    e.script("cyc", "planner", "hq task list | grep -q '^T' || hq task create --title build --goal 'out.txt holds 2' --dod 'cat out.txt prints 2'\nho planned\n");
    e.script("cyc", "bot", "n=$(cat .n 2>/dev/null || echo 0); n=$((n+1)); echo $n > .n; echo $n > out.txt\nho \"wrote $n\"\n");
    e.script("cyc", "critic", "cp \"$HQ_SESSION_DIR/BRIEF.md\" \"$HQ_PROJECT_DIR/../../critic_brief.md\" 2>/dev/null || true\nif grep -qx 2 out.txt; then hq task review $HQ_TASK --accept --note 'out.txt = 2'; else hq task review $HQ_TASK --reject --note 'out.txt must contain 2'; fi\nho reviewed\n");
    assert_eq!(e.hq(&["agent", "add", "cyc", "bot", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("a task exists", || !e.col("SELECT CAST(id AS TEXT) FROM tasks").is_empty(), 30);
    let t = e.wait(1, |t| t["status"] == "done", 60);
    assert_eq!(t["attempts"], 1);
    assert_eq!(t["review_note"], "out.txt = 2");
    let roles = e.col("SELECT role FROM sessions WHERE status!='queued' ORDER BY started_at, id");
    assert_eq!(roles, ["planner", "executor", "critic", "executor", "critic"], "{roles:?}");
    let ev = e.col("SELECT type FROM events WHERE type IN('task.done','review.failed','task.reviewed') ORDER BY id");
    assert_eq!(ev, ["task.done", "review.failed", "task.done", "task.reviewed"]);
    let briefs = e.col("SELECT dir FROM sessions WHERE role='critic' ORDER BY started_at, id");
    let b = std::fs::read_to_string(PathBuf::from(&briefs[1]).join("BRIEF.md")).unwrap();
    assert!(b.contains("Executor handoff to verify") && b.contains("wrote 2") && b.contains("Last review note: out.txt must contain 2"), "{b}");
}

/// 3 failed attempts → blocked → CEO decision (+ planner notified, agent paused); `hq decide retry` resets the task.
#[test]
fn three_failures_blocked_decision() {
    let e = setup("fail", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "fl", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("fl", "planner", "ho noop\n");
    e.script("fl", "bot", "exit 1\n");
    assert_eq!(e.hq(&["agent", "add", "fl", "bot", "--runtime", "script"]).0, 0);
    let id = e.create_task("fl", "doomed");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    let t = e.wait(id, |t| t["status"] == "blocked", 60);
    assert_eq!(t["attempts"], 3);
    assert_eq!(e.sessions(id).len(), 3);
    let (_, d) = e.hq(&["decisions"]);
    assert!(d.contains(&format!("T{id} «doomed» is blocked")) && d.contains("retry"), "{d}");
    e.until("planner triggered by task.blocked", || !e.col("SELECT s.id FROM sessions s, events v WHERE v.type='task.blocked' AND s.role='planner' AND s.status='ok' AND s.started_at>=v.ts").is_empty(), 20);
    assert_eq!(e.col("SELECT status||':'||pause_reason FROM agents WHERE id='fl.bot'"), ["paused:3 consecutive failed sessions"]);
    let did = e.col("SELECT CAST(id AS TEXT) FROM decisions WHERE status='pending'")[0].clone();
    let (code, out) = e.hq(&["decide", &did, "retry"]);
    assert_eq!(code, 0, "{out}");
    let t = e.task(id);
    assert_eq!((t["status"].as_str(), t["attempts"].as_i64()), (Some("ready"), Some(0)));
}

/// 2026-12-02 (apify T7): the CEO answered "Authorize" and the task stayed blocked. A go from the CEO reopens the task with
/// the answer in its card and wakes the planner; a hold or a timeout does not; a blocked task nobody asks about opens a decision.
#[test]
fn ceo_answer_reopens_blocked_task() {
    let e = setup("answer", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "an", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("an", "planner", "ho noop\n");
    let bot = format!("set -e\n{}\ncp \"$HQ_SESSION_DIR/BRIEF.md\" ../brief-$HQ_TASK.md\nho stuck\n", HO.replace("outcome=\"done\"", "outcome=\"blocked\", blockers=[\"needs the CEO\"]"));
    std::fs::write(e.root.join("projects/an/agents/bot.sh"), bot).unwrap();
    assert_eq!(e.hq(&["agent", "add", "an", "bot", "--runtime", "script"]).0, 0);
    let pol = e.root.join("projects/an/policy.yaml");
    let base = std::fs::read_to_string(&pol).unwrap();
    std::fs::write(&pol, format!("{base}\nblocked_ask_min: 0\n")).unwrap();
    let t = e.create_task("an", "publish");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.wait(t, |x| x["status"] == "blocked", 30);
    e.until("idle", || e.col("SELECT id FROM sessions WHERE status IN('queued','running')").is_empty(), 30);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let db = || { let c = rusqlite::Connection::open(e.root.join("var/hq.db")).unwrap(); c.busy_timeout(Duration::from_secs(5)).unwrap(); c };
    // a question asked by the planner (no task of its own: only the text names it)
    let ask = |deadline: &str| -> String {
        let c = db();
        c.execute("INSERT INTO decisions(project_id,asked_by,kind,question,options,default_option,deadline,status) VALUES('an','an.planner','question',?,'[\"Authorize publish\",\"Keep blocked\"]','Authorize publish',?,'pending')", rusqlite::params![format!("T{t}: publish on the Store?"), deadline]).unwrap();
        c.last_insert_rowid().to_string()
    };
    assert_eq!(e.hq(&["decide", &ask("2999-01-01T00:00:00Z"), "Keep blocked"]).0, 0);
    assert_eq!(e.task(t)["status"], "blocked", "hold");
    let d = ask("2000-01-01T00:00:00Z");
    e.until("defaulted", || e.col(&format!("SELECT status FROM decisions WHERE id={d}")) == ["defaulted"], 20);
    assert_eq!(e.task(t)["status"], "blocked", "a timeout is not a CEO authorization");
    // same timeout with auto_advance: the task reopens, and its card says the CEO did not answer
    std::fs::write(&pol, format!("{}\nblocked_ask_min: 0\n", base.replace("auto_advance: false", "auto_advance: true"))).unwrap();
    let d = ask("2000-01-01T00:00:00Z");
    e.until("auto_advance reopens", || e.task(t)["status"] == "ready", 20);
    assert!(e.task(t)["review_note"].as_str().unwrap().starts_with(&format!("Decision #{d} ")) && e.task(t)["review_note"].as_str().unwrap().contains("no CEO answer in time"));
    e.db().execute("UPDATE tasks SET status='blocked' WHERE id=?", [t]).unwrap();
    assert!(e.hq(&["brief", "--project", "an", "--role", "planner"]).1.contains("advances without waiting for the CEO"));
    std::fs::write(&pol, format!("{base}\nblocked_ask_min: 0\n")).unwrap();
    assert!(!e.hq(&["brief", "--project", "an", "--role", "planner"]).1.contains("advances without waiting for the CEO"));
    let d = ask("2999-01-01T00:00:00Z");
    assert_eq!(e.hq(&["decide", &d, "Authorize publish"]).0, 0);
    assert_eq!(e.task(t)["status"], "ready");
    e.until("planner woken by ceo.answer", || !e.col("SELECT s.id FROM sessions s JOIN events v ON v.id=s.trigger_event_id WHERE v.type='ceo.answer' AND s.role='planner'").is_empty(), 20);
    let _ = std::fs::remove_file(e.root.join(format!("projects/an/brief-{t}.md")));
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.wait(t, |x| x["status"] == "blocked", 30);
    let brief = std::fs::read_to_string(e.root.join(format!("projects/an/brief-{t}.md"))).unwrap();
    assert!(brief.contains(&format!("CEO decision #{d}")) && brief.contains("→ Authorize publish"), "{brief}");
    // blocked again and nobody asks: the watchdog opens one decision, once
    std::fs::write(&pol, format!("{base}\nblocked_ask_min: 0.01\n")).unwrap();
    let q = format!("SELECT id FROM decisions WHERE asked_by='kernel' AND status='pending' AND question LIKE 'T{t} %no pending decision%'");
    let n = || db().prepare(&q).unwrap().query_map([], |r| r.get::<_, i64>(0)).unwrap().count();
    e.until("watchdog decision", || n() == 1, 30);
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(n(), 1);
}

/// CEO directive: planner queued; directive in every following brief until acknowledged. Decision default at deadline.
#[test]
fn directive_until_ack() {
    let e = setup("dir", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "dv", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("dv", "planner", "ho noop\n");
    e.script("dv", "bot", "n=$(cat .n 2>/dev/null || echo 0); n=$((n+1)); echo $n > .n\nd=''\nif [ $n -eq 2 ]; then d=$(grep -o '\\[D[0-9]*\\]' \"$HQ_SESSION_DIR/BRIEF.md\" | head -1 | tr -dc 0-9); fi\nho \"s$n\" \"$d\"\n");
    assert_eq!(e.hq(&["agent", "add", "dv", "bot", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("first planner done", || e.col("SELECT status FROM sessions WHERE role='planner'") == ["ok"], 20);
    let (code, out) = e.hq(&["directive", "dv", "Always write tests first"]);
    assert_eq!(code, 0, "{out}");
    e.until("planner triggered by ceo.directive", || !e.col("SELECT s.id FROM sessions s JOIN events v ON v.id=s.trigger_event_id WHERE s.role='planner' AND v.type='ceo.directive'").is_empty(), 20);
    let ids: Vec<i64> = (0..3).map(|i| e.create_task("dv", &format!("t{i}"))).collect();
    for t in &ids {
        e.wait(*t, |t| t["status"] == "review", 60);
    }
    let brief = |t: i64| std::fs::read_to_string(PathBuf::from(e.sessions(t)[0]["dir"].as_str().unwrap()).join("BRIEF.md")).unwrap();
    assert!(brief(ids[0]).contains("] Always write tests first"));
    assert!(brief(ids[1]).contains("] Always write tests first"));
    let b3 = brief(ids[2]);
    assert!(!b3.contains("Always write tests first") && b3.contains("## CEO directives\nNone."), "{b3}");
    // decision defaulted at its deadline
    let (code, out) = e.hq(&["ask-ceo", "--project", "dv", "--question", "Ship it?", "--options", "yes|no", "--default", "no", "--deadline-h", "0.0005"]);
    assert_eq!(code, 0, "{out}");
    e.until("decision defaulted", || e.col("SELECT status||':'||answer FROM decisions WHERE question='Ship it?'") == ["defaulted:no"], 20);
}

// ---------------- P3 ----------------

/// A `learned` item reaches the brief of a later session on a close topic, not on a distant one; feedback updates confidence.
#[test]
fn learned_reaches_related_brief() {
    let e = setup("learn", 50, 65536, "");
    e.project("kb", "bot", "");
    e.script("kb", "bot", r#"n=$(cat .n 2>/dev/null || echo 0); n=$((n+1)); echo $n > .n
k=$(grep -o '\[K[0-9]*|' "$HQ_SESSION_DIR/BRIEF.md" | head -1 | tr -dc 0-9)
hq handoff template > "$HQ_SESSION_DIR/h.json"
python3 - "$HQ_SESSION_DIR/h.json" "$n" "$k" <<'PY'
import json,sys; p,n,k=sys.argv[1],sys.argv[2],sys.argv[3]; h=json.load(open(p))
h.update(outcome="done", summary="s"+n, evidence=[{"type":"command","ref":"script","note":"ok"}])
if n=="1": h["learned"]=[{"kind":"lesson","title":"Hyperliquid candles require the perp_dexs list","body":"Pass perp_dexs to Info() so HIP-3 dex coins resolve.","tags":["hyperliquid"]}]
if n=="2" and k: h["used_knowledge"]=[{"id":int(k),"helpful":True}]
json.dump(h,open(p,"w"))
PY
hq handoff submit "$HQ_SESSION_DIR/h.json"
"#);
    let mk = |t: &str, g: &str| -> i64 {
        let (code, out) = e.hq(&["task", "create", "--project", "kb", "--title", t, "--goal", g, "--dod", "handoff done"]);
        assert_eq!(code, 0, "{out}");
        out.trim().trim_start_matches('T').split_whitespace().next().unwrap().parse().unwrap()
    };
    let t1 = mk("configure hyperliquid candles", "read HIP-3 candles from the API");
    e.wait(t1, |t| t["status"] == "review", 30);
    let t2 = mk("fetch hyperliquid candles for the xyz dex", "store candles of dex coins");
    e.wait(t2, |t| t["status"] == "review", 30);
    let t3 = mk("write a poem about autumn leaves", "four verses on trees in october");
    e.wait(t3, |t| t["status"] == "review", 30);
    let brief = |t: i64| std::fs::read_to_string(PathBuf::from(e.sessions(t)[0]["dir"].as_str().unwrap()).join("BRIEF.md")).unwrap();
    assert!(brief(t2).contains("|lesson|0.5] Hyperliquid candles require the perp_dexs list"), "{}", brief(t2));
    let b3 = brief(t3);
    assert!(!b3.contains("perp_dexs") && b3.contains("(no relevant knowledge yet"), "{b3}");
    assert_eq!(e.col("SELECT printf('%.1f/%d/%d', confidence, uses, helpful) FROM knowledge"), ["0.6/1/1"]);
}

/// Gardener (pre-computed inputs): merges a duplicate, archives an obsolete draft, writes the executive digest.
#[test]
fn gardener_merge_archive_digest() {
    let e = setup("garden", 50, 65536, "");
    assert_eq!(e.hq(&["project", "new", "gd", "--roles", "gardener", "--runtime", "script"]).0, 0);
    let add = |t: &str, b: &str| assert_eq!(e.hq(&["kb", "add", "--project", "gd", "--kind", "lesson", "--title", t, "--body", b]).0, 0);
    add("Use date -u to write UTC dates in hello files", "Run date -u +%F to get the UTC date for hello files.");
    add("Write UTC dates in hello files with date -u", "Run date -u +%F to get the UTC date for hello files.");
    add("Old flaky trick about curl retries", "Retry curl three times with sleep between attempts.");
    let c = e.db();
    let old = (chrono::Utc::now() - chrono::Duration::days(20)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    c.execute("UPDATE knowledge SET created_at=?1, updated_at=?1 WHERE id=3", [&old]).unwrap();
    e.script("gd", "gardener", r#"B="$HQ_SESSION_DIR/BRIEF.md"
grep -o '^DUP K[0-9]* K[0-9]*' "$B" | while read _ a b; do hq kb merge ${a#K} ${b#K}; done
grep -o '^ARCHIVE \[K[0-9]*' "$B" | tr -dc '0-9\n' | while read k; do hq kb archive $k; done
printf 'CHANGÉ   merged one duplicate, archived one stale draft\nPROCHAIN keep the knowledge base small\n' > "$HQ_SESSION_DIR/d.md"
hq digest write --kind exec --file "$HQ_SESSION_DIR/d.md"
ho gardened
"#);
    assert_eq!(e.hq(&["garden", "gd"]).0, 0);
    e.until("gardener done", || e.col("SELECT status FROM sessions WHERE role='gardener'") == ["ok"], 30);
    assert_eq!(e.col("SELECT id||':'||status||':'||COALESCE(supersedes,'') FROM knowledge ORDER BY id"), ["1:draft:2", "2:archived:", "3:archived:"]);
    let d = std::fs::read_to_string(e.root.join("projects/gd/views/DIGEST.md")).unwrap();
    assert!(d.contains("OBJECTIF  M1") && d.contains("CHANGÉ    merged one duplicate") && d.contains("DÉCIDER   rien"), "{d}");
    // rule enforced by code: a draft cannot be promoted
    let (code, out) = e.hq(&["kb", "promote", "1", "--project", "gd"]);
    assert!(code == 1 && out.contains("promotion needs verified"), "{out}");
}

/// After 200 simulated sessions (handoffs, knowledge, messages, state, tasks), the brief stays bounded.
#[test]
fn brief_does_not_grow() {
    let e = setup("grow", 50, 65536, "");
    e.project("ng", "bot", "sleep 1\n");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let t = e.create_task("ng", "optimize hyperliquid candles pipeline");
    let mut c = e.db();
    let tx = c.transaction().unwrap();
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let long = "x".repeat(480);
    for i in 0..200 {
        let sid = format!("SIM{i:04}");
        tx.execute("INSERT INTO sessions(id,project_id,agent_id,role,task_id,status,queued_at,ended_at) VALUES(?,'ng','ng.bot','executor',?,'ok',?,?)", rusqlite::params![sid, t, now, now]).unwrap();
        let h = json!({"task_id": t, "outcome": "partial", "summary": format!("session {i} {long}"), "next": ["a".repeat(200), "b".repeat(200), "c".repeat(200)], "blockers": ["d".repeat(300)]});
        tx.execute("INSERT INTO handoffs(session_id,json,accepted_at) VALUES(?,?,?)", rusqlite::params![sid, h.to_string(), now]).unwrap();
        for k in 0..3 {
            tx.execute("INSERT INTO knowledge(scope,project_id,agent_id,kind,title,body,status,confidence,created_at,updated_at) VALUES('project','ng','ng.bot',?,?,?,'verified',0.9,?,?)",
                rusqlite::params![["lesson", "error", "skill"][k], format!("hyperliquid candles pipeline lesson {i}-{k}"), format!("optimize the candles pipeline {long}"), now, now]).unwrap();
        }
        tx.execute("INSERT INTO messages(ts,from_kind,from_id,to_project,kind,body) VALUES(?,'agent','ng.other','ng','message',?)", rusqlite::params![now, format!("msg {i} {long}")]).unwrap();
        tx.execute("INSERT INTO state(project_id,key,value,updated_at) VALUES('ng',?,?,?)", rusqlite::params![format!("bot.k{i}"), long, now]).unwrap();
        if i % 10 == 0 {
            tx.execute("INSERT INTO messages(ts,from_kind,to_project,kind,body,binding) VALUES(?,'ceo','ng','directive',?,1)", rusqlite::params![now, format!("directive {i} {long}")]).unwrap();
            tx.execute("INSERT INTO tasks(project_id,agent_id,title,goal,dod,status,created_by,created_at,updated_at) VALUES('ng','ng.bot',?,?,?,'ready','sim',?,?)", rusqlite::params![format!("task {i} {long}"), long, long, now, now]).unwrap();
        }
    }
    tx.commit().unwrap();
    for (role, task) in [("executor", Some(t)), ("planner", None), ("critic", Some(t))] {
        let v = e.call("brief.preview", json!({"project": "ng", "role": role, "agent": "bot", "task": task}));
        let total = v["total"].as_i64().unwrap();
        assert!(total <= 8000, "{role}: brief {total} tokens > 8000: {}", v["sizes"]);
        if let Some(k) = v["sizes"]["knowledge"].as_i64() {
            assert!(k <= 2000 + 20, "{role}: knowledge block {k}");
        }
        assert!(v["text"].as_str().unwrap().contains("[… tronqué — hq show"), "{role}: truncation pointers expected");
    }
}

/// `hq lib search` finds a passage of an imported PDF (pdftotext); wiki import (kinds, decisions → state).
#[test]
fn library_pdf_and_wiki_import() {
    let e = setup("lib", 50, 65536, "");
    let lib = e.root.join("libsrc");
    std::fs::create_dir_all(&lib).unwrap();
    let ps = lib.join("t.ps");
    std::fs::write(&ps, "%!PS\n/Helvetica findfont 12 scalefont setfont\n72 700 moveto (Tactile sensing raises robot grasp success by thirty percent.) show\n72 680 moveto (Slip detection uses high frequency vibration.) show\nshowpage\n").unwrap();
    let ok = Command::new("ps2pdf").arg(&ps).arg(lib.join("2401.12345v2-tactile.pdf")).status().map(|s| s.success()).unwrap_or(false);
    assert!(ok, "ps2pdf required for this test");
    std::fs::remove_file(&ps).unwrap();
    std::fs::write(lib.join("note.md"), "---\ntitle: World models survey\nyear: 2025\n---\nWorld models predict future frames for planning.\n").unwrap();
    let (code, out) = e.hq(&["lib", "import", lib.to_str().unwrap(), "--collection", "physical-ai"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("imported 2 documents"), "{out}");
    let (_, s) = e.hq(&["lib", "search", "robot grasp tactile", "--collection", "physical-ai"]);
    assert!(s.contains("arXiv 2401.12345v2") && s.contains("grasp success by thirty percent"), "{s}");
    let r = s.split(']').next().unwrap().trim_start_matches('[').to_string();
    let (_, show) = e.hq(&["lib", "show", &r]);
    assert!(show.contains("Slip detection uses high frequency vibration"), "{show}");
    // wiki import, read-only on the source
    let wiki = e.root.join("wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    for (f, k) in [("a", "error"), ("b", "fix"), ("c", "lesson"), ("d", "decision"), ("e", "idea")] {
        std::fs::write(wiki.join(format!("{f}.md")), format!("---\nkind: {k}\nagent: quant\ndate: 2026-11-10\ntags: [x, y]\ntitle: entry {f}\n---\nbody of {f}\n")).unwrap();
    }
    assert_eq!(e.hq(&["project", "new", "qd", "--roles", ""]).0, 0);
    let (code, out) = e.hq(&["kb", "import", wiki.to_str().unwrap(), "--project", "qd"]);
    assert!(code == 0 && out.contains("imported 3 knowledge drafts and 1 state keys"), "{out}");
    assert_eq!(e.col("SELECT kind||':'||status||':'||scope FROM knowledge ORDER BY id"), ["error:draft:project", "error:draft:project", "lesson:draft:project"]);
    assert_eq!(e.col("SELECT key FROM state WHERE project_id='qd'"), ["decision.d"]);
}

// ---------------------------------------------------------------- P4

/// Minimal stdlib WUI: /healthz, `/` with the marker (unless version.txt says "broken"), smoke test.
const SERVE: &str = r#"import http.server, sys
V = open('version.txt').read().strip()
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'ok' if self.path == '/healthz' else (f'<html>{V}</html>' if V == 'broken' else f'<html data-hq-wui>{V}</html>').encode()
        self.send_response(200); self.send_header('content-type', 'text/html'); self.end_headers(); self.wfile.write(body)
    def log_message(self, *a): pass
http.server.HTTPServer(('127.0.0.1', int(sys.argv[1])), H).serve_forever()
"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn commit_version(repo: &Path, v: &str) -> String {
    std::fs::write(repo.join("version.txt"), v).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", v]);
    git(repo, &["rev-parse", "HEAD"])
}

impl Env {
    fn get(&self, path: &str, cookie: bool) -> (u16, String) {
        let c = reqwest::blocking::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let mut r = c.get(format!("{}{path}", self.api)).timeout(Duration::from_secs(10));
        if cookie {
            r = r.header("cookie", format!("hq={}", self.token));
        }
        let r = r.send().unwrap();
        (r.status().as_u16(), r.text().unwrap_or_default())
    }
}

/// P4 acceptance: broken deploy fails cleanly (live untouched), killing the live colour rolls back
/// automatically, /rescue (cookie auth) works with the WUI stopped.
#[test]
fn wui_bluegreen_rollback_rescue() {
    let wr = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("wuirepo-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(wr.join("tests")).unwrap();
    std::fs::write(wr.join("serve.py"), SERVE).unwrap();
    std::fs::write(wr.join("tests/smoke.sh"), "curl -sf \"$HQ_WUI_URL/\" | grep -q data-hq-wui\n").unwrap();
    git(&wr, &["init", "-q", "-b", "main"]);
    let v1 = commit_version(&wr, "v1");
    let broken = commit_version(&wr, "broken");
    let v2 = commit_version(&wr, "v2");
    let (b, g) = (port(), port());
    let e = setup2("wui", 50, 65536, &format!("[wui]\nrepo = \"{}\"\ncmd = \"python3 serve.py {{port}}\"\nblue_port = {b}\ngreen_port = {g}\nhealth_every_s = 1\nold_grace_s = 1\ndeploy_timeout_s = 6\n[notify]\ndigest_at = \"off\"", wr.display()), "");
    // no auth → login; no release → / serves the rescue UI
    assert_eq!(e.get("/rescue", false).0, 303);
    let (c, body) = e.get("/", true);
    assert!(c == 200 && body.contains("data-hq-rescue"), "{c} {body}");
    let (code, out) = e.hq(&["wui", "deploy", &v1]);
    assert_eq!(code, 0, "{out}");
    assert!(e.get("/", true).1.contains("v1"));
    // (a) broken candidate: refused, live stays v1
    let (code, out) = e.hq(&["wui", "deploy", &broken]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("failed"), "{out}");
    assert!(e.get("/", true).1.contains("v1"));
    let (code, out) = e.hq(&["wui", "deploy", &v2]);
    assert_eq!(code, 0, "{out}");
    assert!(e.get("/", true).1.contains("v2"));
    // (b) kill the live colour → watchdog → rollback to v1 (< 2 min; here 1 s checks)
    let st = e.call("wui.status", json!({}));
    assert_eq!(st["live"]["color"], "green", "{st}");
    let pid = st["live"]["pid"].as_i64().unwrap();
    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    let t0 = Instant::now();
    e.until("rollback to v1", || e.get("/", true).1.contains("v1"), 60);
    assert!(t0.elapsed() < Duration::from_secs(120));
    assert_eq!(e.col("SELECT type FROM events WHERE type='wui.rollback'").len(), 1);
    assert!(e.col("SELECT body FROM messages WHERE to_agent='ceo'").iter().any(|m| m.contains("rollback")));
    // (c) WUI stopped: /rescue + its API calls (cookie, no bearer) keep working
    let st = e.call("wui.status", json!({}));
    unsafe { libc::kill(-(st["live"]["pid"].as_i64().unwrap() as i32), libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    let (c, body) = e.get("/rescue", true);
    assert!(c == 200 && body.contains("data-hq-rescue"));
    let r = reqwest::blocking::Client::new().post(format!("{}/api/kernel/pause_all", e.api)).header("cookie", format!("hq={}", e.token)).json(&json!({})).send().unwrap();
    assert!(r.status().is_success());
    assert!(e.hq(&["status"]).1.contains("PAUSED"));
    let r = reqwest::blocking::Client::new().post(format!("{}/api/kernel/pause_all", e.api)).header("cookie", "hq=wrong").json(&json!({})).send().unwrap();
    assert_eq!(r.status().as_u16(), 401);
}

const NOTE: &str = "# {t}\nanswers: Q1, Q2\nRobots learn from video [L1:0] and from teleoperation [L2:1].\n";

/// P4 acceptance (CI form of "research project from the WUI"): template + form fields → project, agents, milestones,
/// policy overrides; the first (planner) session runs; the research checks pass on cited notes.
#[test]
fn research_template_from_form() {
    let e = setup_with("research", 50, 65536, "", "", &["research"], &[]);
    let doc: String = (0..60).map(|i| format!("Sentence {i} about robot foundation models trained on video and teleoperation data. ")).collect();
    std::fs::create_dir_all(e.root.join("lib")).unwrap();
    std::fs::write(e.root.join("lib/robots.md"), format!("# Robot foundation models\n\n{doc}")).unwrap();
    std::fs::write(e.root.join("lib/teleop.md"), format!("# Teleoperation datasets\n\n{doc}")).unwrap();
    assert_eq!(e.hq(&["lib", "import", e.root.join("lib").to_str().unwrap(), "--collection", "physical-ai"]).0, 0);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let charter = std::fs::read_to_string(e.root.join("templates/research/charter.md")).unwrap().replace("{name}", "Veille");
    let r = e.call("project.new", json!({"slug": "veille", "template": "research", "name": "Veille", "charter": charter,
        "milestones": std::fs::read_to_string(e.root.join("templates/research/milestones.md")).unwrap(), "priority": 4, "budget": 0.25,
        "executor": "local", "agents": "scout: finds new papers", "runtime": "script"}));
    assert!(r["text"].as_str().unwrap_or("").contains("created"), "{r}");
    let bad = e.call("project.new", json!({"slug": "bad", "template": "research", "milestones": "no heading"}));
    assert!(bad["error"].as_str().unwrap_or("").contains("milestones"), "{bad}");
    assert!(!e.root.join("projects/bad").exists());
    let agents = e.col("SELECT id FROM agents WHERE project_id='veille' ORDER BY id");
    assert_eq!(agents, ["veille.critic", "veille.gardener", "veille.planner", "veille.researcher", "veille.scout"]);
    let pol = std::fs::read_to_string(e.root.join("projects/veille/policy.yaml")).unwrap();
    assert!(pol.contains("priority: 4") && pol.contains("budget_usd_per_day: 0.25") && pol.contains("  executor: [local]"), "{pol}");
    assert_eq!(e.col("SELECT title FROM milestones WHERE project_id='veille' AND status='active'"), ["M1 — first cited syntheses"]);
    e.script("veille", "planner", "ho planned");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("first planner session ok", || !e.col("SELECT id FROM sessions WHERE project_id='veille' AND role='planner' AND status='ok'").is_empty(), 30);
    // acceptance scripts of the template
    let (_, out) = e.hq(&["accept", "run", "--project", "veille"]);
    assert!(out.contains("FAIL") && out.contains("syntheses"), "{out}");
    let notes = e.root.join("projects/veille/work/notes");
    std::fs::create_dir_all(&notes).unwrap();
    for t in ["a", "b", "c"] {
        std::fs::write(notes.join(format!("{t}.md")), NOTE.replace("{t}", t)).unwrap();
    }
    std::fs::write(notes.join("fake.md"), "# fake\nanswers: Q1\nInvented [L99:0] and [L1:999].\n").unwrap();
    let (_, out) = e.hq(&["accept", "run", "--project", "veille"]);
    assert!(out.contains("PASS syntheses") && out.contains("PASS coverage") && out.contains("FAIL sota"), "{out}");
    // the WUI read model
    let pf = e.call("view", json!({"name": "portfolio"}));
    assert_eq!(pf["projects"][0]["milestone"]["pass"], 2, "{pf}");
}

/// CoS chat (deep routing, portfolio + conversation in the brief, answer back to the CEO),
/// morning brief, notifications with the daily e-mail cap.
#[test]
fn cos_chat_and_notifications() {
    let mailer = "#!/bin/sh\necho \"$1|$CEO_EMAIL\" >> \"$(dirname \"$0\")/mails.txt\"\ncat > /dev/null\n";
    let e = setup_with("cos", 50, 65536, "[notify]\ndigest_at = \"off\"\nmailer = \"sh {root}/mailer.sh\"\nmax_per_day = 5", "", &["system"], &[(".env", "CEO_EMAIL=ceo@example.com\n"), ("mailer.sh", mailer)]);
    e.until("system project", || !e.col("SELECT id FROM agents WHERE id='hq.cos'").is_empty(), 10);
    assert_eq!(e.hq(&["agent", "runtime", "hq.cos", "script"]).0, 0);
    e.project("demo", "bot", "true");
    e.script("hq", "cos", r#"grep -q "Conversation with the CEO" "$HQ_SESSION_DIR/BRIEF.md"; grep -q "== demo" "$HQ_SESSION_DIR/BRIEF.md"
grep -q "état du portefeuille" "$HQ_SESSION_DIR/BRIEF.md"
hq msg send --to ceo "Tout va bien : demo n'a pas encore de digest."
ho answered"#);
    assert!(e.hq(&["status"]).1.contains("demo"));
    let (code, out) = e.hq(&["chat", "Quel est l'état du portefeuille ?", "--deep"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(e.col("SELECT COALESCE(route,'') FROM sessions WHERE agent_id='hq.cos'"), ["cos_deep"]);
    e.until("cos answer", || e.col("SELECT body FROM messages WHERE from_id='hq.cos' AND to_agent='ceo'").len() == 1, 30);
    let chat = e.call("view", json!({"name": "chat"}));
    let msgs = chat["messages"].as_array().unwrap();
    assert!(msgs.iter().any(|m| m["from_kind"] == "ceo") && msgs.iter().any(|m| m["body"].as_str().unwrap().starts_with("Tout va bien")), "{chat}");
    assert_eq!(e.hq(&["task", "list"]).0, 0, "the system project does not count for the default --project");
    // morning brief + mail cap (5/day)
    let (_, b) = e.hq(&["morning"]);
    assert!(b.contains("Brief du matin") && b.contains("== demo"), "{b}");
    for _ in 0..7 {
        assert_eq!(e.hq(&["morning", "--send"]).0, 0);
    }
    let mails = e.root.join("mails.txt");
    e.until("5 mails", || std::fs::read_to_string(&mails).map(|t| t.lines().count() == 5).unwrap_or(false), 10);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(std::fs::read_to_string(&mails).unwrap().lines().count(), 5);
    assert!(std::fs::read_to_string(&mails).unwrap().contains("Brief du matin|ceo@example.com"));
    assert_eq!(e.col("SELECT detail FROM audit WHERE action='mail.skipped'").len(), 2);
    assert!(e.call("view", json!({"name": "portfolio"}))["morning_brief"]["body"].as_str().unwrap().contains("Brief du matin"));
}

// ---------------------------------------------------------------- P5

/// Thread: two agents post one position each (nothing else allowed), the planner synthesizes,
/// the CEO applies → binding directive + ready task.
#[test]
fn thread_positions_synthesis_apply() {
    let e = setup2("thread", 50, 65536, "[notify]\ndigest_at = \"off\"", "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "demo", "--roles", "planner", "--runtime", "script"]).0, 0);
    for a in ["a", "b"] {
        assert_eq!(e.hq(&["agent", "add", "demo", a, "--runtime", "script"]).0, 0);
        e.script("demo", a, r#"if [ "$HQ_ROLE" = thread ]; then
grep -q "Thread #$HQ_THREAD" "$HQ_SESSION_DIR/BRIEF.md"
echo "Position of $HQ_AGENT: ship the cache first." > "$HQ_SESSION_DIR/pos.md"
hq thread post "$HQ_THREAD" --file "$HQ_SESSION_DIR/pos.md"
! hq thread post "$HQ_THREAD" --file "$HQ_SESSION_DIR/pos.md"
! hq kb add --kind lesson --title t --body b --tags x
fi
ho done"#);
    }
    e.script("demo", "planner", r#"if [ "$HQ_ROLE" = synthesizer ]; then
grep -q "Position of a" "$HQ_SESSION_DIR/BRIEF.md"; grep -q "Position of b" "$HQ_SESSION_DIR/BRIEF.md"
cat > "$HQ_SESSION_DIR/s.json" <<'J'
{"synthesis": "Both agree: cache first.", "disagreements": [], "directives": [{"to": "demo.a", "body": "Ship the cache before Friday."}],
 "tasks": [{"title": "Cache layer", "goal": "Add a cache", "dod": "cache.txt exists", "agent": "b"}]}
J
hq thread synthesize "$HQ_THREAD" --file "$HQ_SESSION_DIR/s.json"
fi
ho planned"#);
    let (code, out) = e.hq(&["thread", "open", "--project", "demo", "--question", "What first: cache or index?", "--participants", "a,b"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("thread closed", || e.col("SELECT status FROM threads") == ["closed"], 40);
    assert_eq!(e.col("SELECT agent_id FROM thread_posts ORDER BY agent_id"), ["demo.a", "demo.b"]);
    for s in e.col("SELECT status FROM sessions WHERE role='thread'") {
        assert_eq!(s, "ok");
    }
    let d = e.col("SELECT CAST(id AS TEXT) FROM decisions WHERE kind='proposal' AND status='pending'");
    assert_eq!(d.len(), 1);
    assert_eq!(e.hq(&["decide", &d[0], "apply"]).0, 0);
    assert_eq!(e.col("SELECT body FROM messages WHERE kind='directive' AND to_agent='demo.a'"), ["Ship the cache before Friday."]);
    assert_eq!(e.col("SELECT agent_id FROM tasks WHERE title='Cache layer'"), ["demo.b"]);
}

/// The CEO talks to a project lead (planner agent, role `lead`), reads a session, purges logs, deletes a project.
#[test]
fn lead_chat_transcript_purge_delete() {
    let e = setup2("lead", 50, 65536, "[notify]\ndigest_at = \"off\"", "keep_raw_days = 0\nkeep_dirs_days = 1000");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "demo", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("demo", "planner", r#"if [ "$HQ_ROLE" = lead ]; then
grep -q "Conversation with the CEO" "$HQ_SESSION_DIR/BRIEF.md"; grep -q "Où en est" "$HQ_SESSION_DIR/BRIEF.md"
hq task create --title "Draft plan" --goal "g" --dod "d" --agent planner || true
hq msg send --to ceo "Rien de bloqué ; je lance le plan."
fi
echo "transcript line from $HQ_ROLE"
ho answered"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    let (code, out) = e.hq(&["chat", "--project", "demo", "Où en est le projet ?"]);
    assert_eq!(code, 0, "{out}");
    e.until("lead answer", || e.col("SELECT body FROM messages WHERE from_id='demo.planner' AND to_agent='ceo'").len() == 1, 30);
    let chat = e.call("view", json!({"name": "chat", "project": "demo"}));
    assert_eq!(chat["agent"], "demo.planner");
    assert_eq!(chat["messages"].as_array().unwrap().len(), 2, "{chat}");
    assert_eq!(chat["messages"][0]["from_kind"], "agent", "newest first: {chat}");
    // archive all but the last message: hidden from the view, still in the DB and in the brief
    let (code, out) = e.hq(&["chat-archive", "--project", "demo", "--keep", "1"]);
    assert!(code == 0 && out.contains("archived 1"), "{out}");
    let chat = e.call("view", json!({"name": "chat", "project": "demo"}));
    assert!(chat["messages"].as_array().unwrap().len() == 1 && chat["archived"] == 1, "{chat}");
    assert_eq!(e.call("view", json!({"name": "chat", "project": "demo", "archived": true}))["messages"].as_array().unwrap().len(), 2);
    let sid = e.col("SELECT id FROM sessions WHERE role='lead'").pop().unwrap();
    e.until("lead ended", || e.col(&format!("SELECT status FROM sessions WHERE id='{sid}'")) == ["ok"], 20);
    let (_, sv) = e.hq(&["session", &sid]);
    assert!(sv.contains("transcript line from lead") && sv.contains("answered"), "{sv}");
    // purge: raw logs go (keep_raw_days = 0); the session row and handoff stay
    let (_, p) = e.hq(&["purge"]);
    assert!(p.contains("purged") && !p.starts_with("purged 0 raw"), "{p}");
    assert!(e.call("view", json!({"name": "session", "id": sid}))["transcript"].as_str().unwrap().contains("purged"));
    // delete
    assert_ne!(e.hq(&["project", "delete", "demo", "--confirm", "nope"]).0, 0);
    let (code, out) = e.hq(&["project", "delete", "demo", "--confirm", "demo"]);
    assert_eq!(code, 0, "{out}");
    assert!(!e.root.join("projects/demo").exists() && std::fs::read_dir(e.root.join("var/trash")).unwrap().count() == 1);
    assert_eq!(e.col("SELECT DISTINCT status FROM agents WHERE project_id='demo'"), ["stopped"]);
    assert!(e.call("view", json!({"name": "portfolio"}))["projects"].as_array().unwrap().is_empty());
}

/// CEO cost levers from the WUI: project + holding credits, per-role routing, peak windows; usage and narrated read models.
#[test]
fn credits_routing_usage() {
    let e = setup2("credits", 50, 65536, "[notify]\ndigest_at = \"off\"", "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "demo", "--roles", "planner", "--runtime", "script"]).0, 0);
    let r = e.call("project.set", json!({"project": "demo", "action": "budget", "value": "0.3"}));
    assert!(r.get("error").is_none(), "{r}");
    let pol = std::fs::read_to_string(e.root.join("projects/demo/policy.yaml")).unwrap();
    assert!(pol.contains("budget_usd_per_day: 0.30"), "{pol}");
    assert!(e.call("project.set", json!({"project": "demo", "action": "budget", "value": "-1"}))["error"].is_string());
    let r = e.call("project.set", json!({"project": "demo", "action": "route", "value": "unblock=local"}));
    assert!(r.get("error").is_none(), "{r}");
    assert!(std::fs::read_to_string(e.root.join("projects/demo/policy.yaml")).unwrap().contains("  unblock: [local]"));
    assert!(e.call("project.set", json!({"project": "demo", "action": "route", "value": "planner=nope"}))["error"].as_str().unwrap().contains("unknown model"));
    // holding credit: written into hq.toml, reloaded live, comments kept
    let r = e.call("hq.set", json!({"key": "budget", "value": "2.5"}));
    assert!(r.get("error").is_none(), "{r}");
    let toml = std::fs::read_to_string(e.root.join("hq.toml")).unwrap();
    assert!(toml.contains("usd_per_day_total = 2.50"), "{toml}");
    assert!(e.call("hq.set", json!({"key": "peak.deepseek", "value": "09:00-12:00@Mars/Base"}))["error"].is_string());
    assert!(e.call("hq.set", json!({"key": "peak.deepseek", "value": "09:00-12:00@Asia/Shanghai"})).get("error").is_none());
    let u = e.call("view", json!({"name": "usage", "days": 7}));
    assert_eq!(u["total_cap"], 2.5, "{u}");
    assert_eq!(u["caps"]["demo"]["cap"], 0.3);
    assert_eq!(u["peak_windows"]["deepseek"][0], "09:00-12:00@Asia/Shanghai");
    assert!(u["models"].as_array().unwrap().iter().any(|m| m["alias"] == "local"));
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM events WHERE type='budget.changed'"), ["2"]);
    let ev = e.call("view", json!({"name": "events", "all": true, "limit": 50}));
    assert!(ev["events"].as_array().unwrap().iter().any(|x| x["type"] == "budget.changed"), "{ev}");
    let pv = e.call("view", json!({"name": "project", "project": "demo"}));
    assert!(pv["docs"].as_array().unwrap().iter().any(|d| d == "charter.md") && pv["routing"]["unblock"][0] == "local", "{pv}");
}

/// The project lead acts on its own: resumes its team's agents (only its project; never stop), rewrites milestones
/// (done milestones frozen) and the next milestone becomes active.
#[test]
fn lead_autonomy_agents_and_milestones() {
    let e = setup2("auto", 50, 65536, "[notify]\ndigest_at = \"off\"", "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "demo", "--roles", "planner", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "other", "--roles", "planner", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["agent", "add", "demo", "bot", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["agent", "pause", "demo.bot"]).0, 0);
    std::fs::write(e.root.join("projects/demo/milestones.md"), "## M1 — first\ngoal: g1\nchecks: c1\n").unwrap();
    assert!(e.hq(&["milestone", "list", "demo"]).1.contains("[active] M1"));
    e.db().execute("UPDATE milestones SET status='done' WHERE project_id='demo'", []).unwrap();
    e.script("demo", "planner", r#"if [ "$HQ_ROLE" = lead ]; then
d="$HQ_SESSION_DIR"
hq agent resume demo.bot > "$d/r1.txt" 2>&1
hq agent resume other.planner > "$d/r2.txt" 2>&1 || true
hq agent stop demo.bot > "$d/r3.txt" 2>&1 || true
printf '## M1 — renamed\ngoal: g\nchecks: c1\n' > "$d/bad.md"; hq milestone propose --file "$d/bad.md" > "$d/m1.txt" 2>&1 || true
printf '## M1 — first\ngoal: g1\nchecks: c1\n\n## M2 — paper\ngoal: 30 days paper\nchecks: c1, c2\n' > "$d/ok.md"; hq milestone propose --file "$d/ok.md" > "$d/m2.txt" 2>&1
cp "$d"/r?.txt "$d"/m?.txt ../../
hq msg send --to ceo "Fait."
fi
ho done"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    assert_eq!(e.hq(&["chat", "--project", "demo", "Relance le bot et ouvre M2"]).0, 0);
    e.until("lead answer", || e.col("SELECT body FROM messages WHERE from_id='demo.planner' AND to_agent='ceo'").len() == 1, 30);
    let rd = |f: &str| std::fs::read_to_string(e.root.join("projects").join(f)).unwrap_or_default();
    assert!(rd("r1.txt").contains("demo.bot → active"), "{}", rd("r1.txt"));
    assert!(rd("r2.txt").contains("only `hq agent pause|resume"), "{}", rd("r2.txt"));
    assert!(rd("r3.txt").contains("only `hq agent pause|resume"), "{}", rd("r3.txt"));
    assert!(rd("m1.txt").contains("REJECTED") && rd("m1.txt").contains("must stay at position 1"), "{}", rd("m1.txt"));
    assert!(rd("m2.txt").contains("active: M2 — paper"), "{}", rd("m2.txt"));
    assert_eq!(e.col("SELECT status FROM agents WHERE id='demo.bot'"), ["active"]);
    assert_eq!(e.col("SELECT title FROM milestones WHERE project_id='demo' AND status='active'"), ["M2 — paper"]);
    assert!(std::fs::read_to_string(e.root.join("projects/demo/milestones.md")).unwrap().contains("M2 — paper"));
}

/// LLM-independent supervision: policy `jobs:` run by the kernel (ok + failing streak), bounded auto-resume of an
/// auto-paused agent with ready tasks (never a CEO pause), task.stale for ready tasks without session, heartbeat file.
#[test]
fn jobs_watchdog_heartbeat() {
    let e = setup("jobs", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "jb", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("jb", "planner", "ho noop\n");
    e.script("jb", "bot", "exit 1\n");
    assert_eq!(e.hq(&["agent", "add", "jb", "bot", "--runtime", "script"]).0, 0);
    let pol = e.root.join("projects/jb/policy.yaml");
    let mut p = std::fs::read_to_string(&pol).unwrap();
    p.push_str("auto_resume_after_min: 0.01\nstale_ready_min: 0.01\njobs:\n  tick: { cmd: \"echo ran-$HQ_PROJECT >> job.out\", every_min: 60, timeout_min: 1 }\n  bad: { cmd: \"exit 3\", every_min: 1, timeout_min: 1 }\n");
    std::fs::write(&pol, p).unwrap();
    // jobs run even while pause-all is on (they are not sessions)
    e.until("job ran", || std::fs::read_to_string(e.root.join("projects/jb/work/job.out")).map_or(false, |s| s.contains("ran-jb")), 20);
    e.until("job.ran ok + failed events", || e.col("SELECT json_extract(payload,'$.name')||':'||json_extract(payload,'$.ok') FROM events WHERE type='job.ran' ORDER BY 1").len() >= 2, 20);
    assert_eq!(e.col("SELECT CAST(json_extract(payload,'$.code') AS TEXT) FROM events WHERE type='job.ran' AND payload LIKE '%\"bad\"%'")[0], "3");
    // one run per slot: the hourly job does not run twice
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.col("SELECT CAST(id AS TEXT) FROM events WHERE type='job.ran' AND payload LIKE '%\"tick\"%'").len(), 1);
    // 3 failed sessions → auto-pause → (ready task left) → auto-resume, logged
    let id = e.create_task("jb", "doomed");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.wait(id, |t| t["status"] == "blocked", 60);
    assert_eq!(e.hq(&["agent", "add", "jb", "manual", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["agent", "pause", "jb.manual"]).0, 0);
    assert_eq!(e.hq(&["pause-all"]).0, 0); // keep the resumed agent from failing again during the checks
    let (_, out) = e.hq(&["task", "create", "--project", "jb", "--agent", "jb.bot", "--title", "next", "--goal", "g", "--dod", "d"]);
    assert!(out.contains("created"), "{out}");
    let (_, out) = e.hq(&["task", "create", "--project", "jb", "--agent", "jb.manual", "--title", "m", "--goal", "g", "--dod", "d"]);
    assert!(out.contains("created"), "{out}");
    e.until("auto-resumed", || e.col("SELECT status FROM agents WHERE id='jb.bot'") == ["active"], 30);
    assert_eq!(e.col("SELECT json_extract(payload,'$.after_pause') FROM events WHERE type='agent.auto_resumed'"), ["3 consecutive failed sessions"]);
    assert_eq!(e.col("SELECT status FROM agents WHERE id='jb.manual'"), ["paused"], "a CEO/planner pause is never auto-resumed");
    e.until("task.stale", || !e.col("SELECT CAST(task_id AS TEXT) FROM events WHERE type='task.stale'").is_empty(), 30);
    let hb: Value = serde_json::from_str(&std::fs::read_to_string(e.root.join("var/heartbeat.json")).unwrap()).unwrap();
    assert!(hb["ts"].is_string() && hb["tasks_ready"].as_i64().unwrap() >= 1 && hb["jobs"].as_array().unwrap().len() == 2, "{hb}");
    // after a resume the failure window restarts: one more failed session does not re-pause the agent
    let next: i64 = e.col("SELECT CAST(id AS TEXT) FROM tasks WHERE title='next'")[0].parse().unwrap();
    // fail exactly once more (then hang), so the agent state can be checked between sessions
    e.script("jb", "bot", "[ -f ../failed-once ] && sleep 60\ntouch ../failed-once\nexit 1\n");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.wait(next, |t| t["attempts"].as_i64() == Some(1), 30);
    assert_eq!(e.col("SELECT status FROM agents WHERE id='jb.bot'"), ["active"]);
}

// ---------------- Cognitive Core (docs/COGNITIVE.md, acceptance tests A–C, G–J of the mission) ----------------

/// Script helpers of a mission agent: `$n` = session number, briefs kept in ../briefs/<n>.md,
/// `ck <focus> [claim] [evidence]` saves a checkpoint (results accumulate), `hc <outcome> <summary> <mode> [wait_min] [acked ids]` hands off.
const CORE_SH: &str = r#"
n=$(cat .n 2>/dev/null || echo 0); n=$((n+1)); echo $n > .n
mkdir -p ../briefs; cp "$HQ_SESSION_DIR/BRIEF.md" "../briefs/$n.md"
ck() { python3 - "$HQ_SESSION_DIR/checkpoint.json" "$1" "${2:-}" "${3:-}" <<'PY'
import json,sys; p,f,c,e=sys.argv[1:5]
try: d=json.load(open(p))
except Exception: d={}
if "≤" in d.get("focus","≤"): d={}
d={"focus":f,"plan":d.get("plan") or ["next step"],"results":d.get("results",[]),"decisions":d.get("decisions",[])}
if c: d["results"].append({"claim":c,"evidence":e or "work/"})
json.dump(d,open(p,"w"))
PY
hq checkpoint save --file "$HQ_SESSION_DIR/checkpoint.json"
}
hc() { hq handoff template > "$HQ_SESSION_DIR/h.json"; python3 - "$HQ_SESSION_DIR/h.json" "$HQ_SESSION_DIR/checkpoint.json" "$@" <<'PY'
import json,sys; p,ck=sys.argv[1:3]; o,s,m=sys.argv[3:6]; w=sys.argv[6] if len(sys.argv)>6 else ""; a=sys.argv[7] if len(sys.argv)>7 else ""
h=json.load(open(p)); c=json.load(open(ck))
if "≤" in c.get("focus","≤"): c={"focus":"nothing saved yet","plan":[]}
h.update(outcome=o, summary=s, evidence=[{"type":"file","ref":"work/","note":"git log"}], continuation=c,
 next_session={"mode":m,"wait_min":float(w) if w else None}, acked_directives=[int(x) for x in a.split(",") if x])
json.dump(h,open(p,"w"))
PY
hq handoff submit "$HQ_SESSION_DIR/h.json"
}
"#;

impl Env {
    /// Project from the `mission` template (single root agent `<p>.root`, mode mission) with a scripted root agent.
    fn mission_project(&self, p: &str, mission: &str, policy: &str, body: &str) {
        let (c, o) = self.hq(&["project", "new", p, "--template", "mission", "--runtime", "script", "--mission", mission]);
        assert_eq!(c, 0, "{o}");
        assert!(o.contains("root (mission)"), "{o}");
        std::fs::write(self.root.join(format!("projects/{p}/policy.yaml")), format!("priority: 3\nroot_agent: root\nbudget_usd_per_day: 0.5\ntime_budget_min: {{ core: 1 }}\n{policy}\n")).unwrap();
        std::fs::write(self.root.join(format!("projects/{p}/agents/root.sh")), format!("set -e\n{CORE_SH}\n{body}")).unwrap();
    }
    fn core_sessions(&self, agent: &str) -> Vec<String> {
        self.col(&format!("SELECT status||':'||COALESCE(failure,'-') FROM sessions WHERE agent_id='{agent}' AND role='core' AND ended_at IS NOT NULL ORDER BY ended_at, id"))
    }
    fn rd(&self, f: &str) -> String {
        std::fs::read_to_string(self.root.join("projects").join(f)).unwrap_or_default()
    }
}

/// A: a mission agent starts without any task, chooses, produces a verified result, checkpoints, declares the
/// mission done and sleeps; the CEO chat wakes it (one identity). I: the same universal prompt runs two
/// missions of different domains; only the brief differs.
#[test]
fn core_agent_without_task_generic() {
    let e = setup_with("coreA", 50, 65536, "[notify]\ndigest_at = \"off\"", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("alpha", "MISSION-ALPHA: write answer.txt containing 42.", "core: { cooldown_min: 0 }", r#"
if [ $n -eq 1 ]; then
  ck "write answer.txt"
  echo 42 > answer.txt
  ck "write answer.txt" "answer.txt contains 42" "cat answer.txt"
  hc partial "answer.txt written and verified" done
else
  grep -o 'CEO: .*' "$HQ_SESSION_DIR/BRIEF.md" | tail -1 > ../asked.txt
  hq msg send --to ceo "Oui : answer.txt contient 42 (cat answer.txt)."
  hc partial "answered the CEO" done
fi"#);
    e.mission_project("beta", "MISSION-BETA: count the lines of data.csv into count.txt.", "core: { cooldown_min: 0 }", r#"
seq 5 > data.csv; ck "count lines"
wc -l < data.csv > count.txt
ck "count lines" "count.txt = 5" "wc -l data.csv"
hc done "lines counted" done"#);
    assert_eq!(e.col("SELECT id||':'||mode FROM agents WHERE project_id='alpha'"), ["alpha.root:mission"]);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("both missions ran", || e.core_sessions("alpha.root") == ["ok:-"] && e.core_sessions("beta.root") == ["ok:-"], 30);
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM tasks"), ["0"], "no task was ever needed");
    assert_eq!(std::fs::read_to_string(e.root.join("projects/alpha/work/answer.txt")).unwrap().trim(), "42");
    let (_, ck) = e.hq(&["checkpoint", "show", "--agent", "alpha.root"]);
    assert!(ck.contains("answer.txt contains 42 — evidence: cat answer.txt"), "{ck}");
    let log = git(&e.root.join("projects/alpha/work"), &["log", "--oneline"]);
    assert!(log.contains("hq: checkpoint"), "checkpoints commit work/: {log}");
    e.until("alpha.root post-processed", || e.col("SELECT next_mode FROM agents WHERE id='alpha.root'") == ["done"], 10);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.core_sessions("alpha.root").len(), 1, "a mission declared done sleeps until the CEO writes");
    // I: same universal prompt, different missions
    let dirs = e.col("SELECT dir FROM sessions WHERE role='core' ORDER BY project_id");
    let run: Vec<String> = dirs.iter().map(|d| std::fs::read_to_string(PathBuf::from(d).join("RUN.md")).unwrap()).collect();
    let core = std::fs::read_to_string(e.root.join("prompts/CORE.md")).unwrap();
    assert!(run.iter().all(|r| r == &core), "every core session runs prompts/CORE.md unchanged");
    let (ba, bb) = (e.rd("alpha/briefs/1.md"), e.rd("beta/briefs/1.md"));
    assert!(ba.contains("MISSION-ALPHA") && !ba.contains("MISSION-BETA") && bb.contains("MISSION-BETA"), "{ba}");
    assert!(ba.contains("No checkpoint yet") && ba.contains("First session"), "{ba}");
    // dialogue: the CEO chat goes to the root mission agent and wakes it
    let (c, o) = e.hq(&["chat", "--project", "alpha", "As-tu fini ?"]);
    assert!(c == 0 && o.contains("sent to alpha.root"), "{o}");
    e.until("woken by the CEO", || e.core_sessions("alpha.root").len() == 2, 30);
    assert!(e.rd("alpha/asked.txt").contains("As-tu fini ?"));
    assert_eq!(e.col("SELECT body FROM messages WHERE from_id='alpha.root' AND to_agent='ceo'"), ["Oui : answer.txt contient 42 (cat answer.txt)."]);
    assert!(e.rd("alpha/briefs/2.md").contains("answer.txt contains 42"), "continuation in the next brief");
    assert!(e.rd("alpha/views/AGENTS.md").contains("## alpha.root"), "supervision view");
}

/// B: a small context forces several sessions; the first one dies at the context hard limit. The next ones keep
/// the mission, the checkpointed results and the unfinished plan, with a smaller brief after the context failure.
#[test]
fn core_continuity_small_context() {
    let e = setup_with("coreB", 50, 12000, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let body = format!(
        r#"
if [ $n -eq 1 ]; then
  touch parser.py; ck "step 1: parser" "parser.py exists" "ls parser.py"
  {}
  sleep 30
elif [ $n -eq 2 ]; then
  touch lib.py; ck "step 2: lib" "lib.py exists" "ls lib.py"
  hc partial "lib done, report left" continue
else
  hc done "all steps done" done
fi"#,
        chat("'a'*40000", "hard")
    );
    e.mission_project("bee", "MISSION-B: build parser.py, then lib.py, then stop.", "core: { cooldown_min: 0, backoff_min: [0] }", &body);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("three sessions", || e.core_sessions("bee.root").len() == 3, 45);
    assert_eq!(e.core_sessions("bee.root"), ["killed:context", "ok:-", "ok:-"]);
    let (b1, b2, b3) = (e.rd("bee/briefs/1.md"), e.rd("bee/briefs/2.md"), e.rd("bee/briefs/3.md"));
    for b in [&b1, &b2, &b3] {
        assert!(b.contains("MISSION-B: build parser.py"), "mission in every brief: {b}");
    }
    assert!(b1.contains("this brief ≤ 1800"), "brief sized from the model context: {b1}");
    assert!(b2.contains("## Recovery") && b2.contains("class context") && b2.contains("this brief ≤ 1080"), "{b2}");
    assert!(b2.contains("parser.py exists — evidence: ls parser.py"), "result of the killed session survived: {b2}");
    assert!(b3.contains("parser.py exists") && b3.contains("lib.py exists") && !b3.contains("## Recovery"), "{b3}");
    let sizes: Vec<i64> = e.col("SELECT CAST(brief_tokens AS TEXT) FROM sessions WHERE agent_id='bee.root' ORDER BY queued_at").iter().map(|x| x.parse().unwrap()).collect();
    assert!(sizes[1] <= 1080 + 60, "{sizes:?}");
    e.until("bee.root post-processed", || e.col("SELECT next_mode FROM agents WHERE id='bee.root'") == ["done"], 10);
}

/// C: a CEO correction reaches the running session at once (steer) and every later session, even after it was
/// acknowledged (standing directive), until the CEO revokes it.
#[test]
fn core_human_correction_persists() {
    let e = setup_with("coreC", 50, 65536, "[notify]\ndigest_at = \"off\"", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("gam", "MISSION-G: write reports.", "core: { cooldown_min: 0 }", r#"
if [ $n -eq 1 ]; then
  for i in $(seq 100); do [ -f "$HQ_SESSION_DIR/STEER.md" ] && break; sleep 0.2; done
  cp "$HQ_SESSION_DIR/STEER.md" ../steer1.txt || true
fi
fmt=A
grep -q 'Use format B' "$HQ_SESSION_DIR/BRIEF.md" && fmt=B
[ $n -eq 1 ] && grep -q 'Use format B' ../steer1.txt && fmt=B
echo "$n $fmt" >> ../formats.txt
d=$(grep -o '\[D[0-9]*\]' "$HQ_SESSION_DIR/BRIEF.md" | head -1 | tr -dc 0-9)
mode=continue; [ $n -eq 4 ] && mode=done; [ $n -ge 5 ] && mode=done
hc partial "session $n wrote format $fmt" $mode "" "$d""#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("first session running", || e.col("SELECT status FROM sessions WHERE agent_id='gam.root'") == ["running"], 20);
    let (c, o) = e.hq(&["directive", "gam", "Use format B", "--standing"]);
    assert!(c == 0 && o.contains("delivered to 1 running session"), "{o}");
    e.until("four sessions", || e.core_sessions("gam.root").len() == 4, 40);
    assert_eq!(e.rd("gam/formats.txt"), "1 B\n2 B\n3 B\n4 B\n", "the correction drives every later session");
    assert_eq!(e.col("SELECT CAST(acked_at IS NOT NULL AS TEXT) FROM messages WHERE kind='directive'"), ["1"]);
    assert!(e.rd("gam/briefs/4.md").contains("STANDING") && e.rd("gam/briefs/4.md").contains("Use format B"), "still there after acknowledgement");
    let d: String = e.col("SELECT CAST(id AS TEXT) FROM messages WHERE kind='directive'")[0].clone();
    assert_eq!(e.hq(&["directive-revoke", &d]).0, 0);
    assert_eq!(e.hq(&["chat", "--project", "gam", "Continue"]).0, 0);
    e.until("fifth session", || e.core_sessions("gam.root").len() == 5, 30);
    assert!(e.rd("gam/formats.txt").ends_with("5 A\n"), "revoked: {}", e.rd("gam/formats.txt"));
}

/// G: crash before any checkpoint (harness), a session without accepted handoff (and a rejected one with an
/// invalid continuation), a model failure mid-session: recovery by cause, no lost checkpoint, no duplicate
/// session, then a diagnostic brief and a clean end.
#[test]
fn core_recovery_by_cause() {
    let mut e = setup_with("coreG", 50, 65536, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let body = format!(
        r#"
if [ $n -eq 1 ]; then ck "rebuild index" "index built" "ls index.db"; exit 1; fi
if [ $n -eq 2 ]; then
  echo '{{"outcome":"done","summary":"x"}}' > "$HQ_SESSION_DIR/bad.json"
  hq handoff submit "$HQ_SESSION_DIR/bad.json" > ../rejected.txt 2>&1 || true
  exit 0
fi
if [ $n -eq 3 ]; then
  touch ../s3-started; for i in $(seq 150); do [ -f ../fake-down ] && break; sleep 0.2; done
  {}
  cp "$HQ_SESSION_DIR/s3.code" ../s3.code; exit 1
fi
hc partial "recovered from checkpoint" done"#,
        chat("'hi'", "s3")
    );
    e.mission_project("gee", "MISSION-GEE: keep an index.", "core: { cooldown_min: 0, backoff_min: [0], max_failures: 5 }", &body);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("third session started", || e.root.join("projects/gee/s3-started").exists(), 30);
    let _ = e.procs[0].kill();
    let _ = e.procs[0].wait();
    std::fs::write(e.root.join("projects/gee/fake-down"), "").unwrap();
    e.until("third session ended", || e.core_sessions("gee.root").len() == 3, 20);
    let bind = e.fake.trim_start_matches("http://").to_string();
    e.procs[0] = Command::new(HQ).args(["fake-llm", "--bind", &bind, "--usage-prompt", "50"]).stderr(Stdio::null()).spawn().unwrap();
    e.until("recovered", || e.core_sessions("gee.root").len() == 4, 60);
    assert_eq!(e.core_sessions("gee.root"), ["interrupted:harness", "interrupted:no_handoff", "interrupted:model", "ok:-"]);
    assert_eq!(e.rd("gee/s3.code"), "503");
    let rej = e.rd("gee/rejected.txt");
    assert!(rej.contains("REJECTED") && rej.contains("continuation:") && !rej.contains("next_session"), "next_session repaired, continuation cannot be: {rej}");
    let (b2, b4) = (e.rd("gee/briefs/2.md"), e.rd("gee/briefs/4.md"));
    assert!(b2.contains("MISSION-GEE") && b2.contains("index built") && b2.contains("class harness"), "a crash stays a failure even when its checkpoint is kept: {b2}");
    assert!(b4.contains("MISSION-GEE") && b4.contains("index built — evidence: ls index.db"), "checkpoint survived 2 failures: {b4}");
    assert!(b4.contains("3 session(s) failed") && b4.contains("class model") && b4.contains("DIAGNOSTIC SESSION"), "{b4}");
    assert_eq!(e.col("SELECT status FROM agents WHERE id='gee.root'"), ["active"]);
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM sessions WHERE agent_id='gee.root'"), ["4"], "no duplicate session");
}

/// H: bounded recovery (pause + CEO decision), daily session cap, human pause never bypassed (not even by the
/// chat), local_only enforced by the scheduler and by the gateway.
#[test]
fn core_resources_and_limits() {
    let e = setup_with("coreH", 50, 65536, "[notify]\ndigest_at = \"off\"", "", &["mission"], &[]);
    let toml = std::fs::read_to_string(e.root.join("hq.toml")).unwrap();
    let base = toml.lines().find(|l| l.starts_with("base_url")).unwrap().split('"').nth(1).unwrap().to_string();
    std::fs::write(e.root.join("hq.toml"), format!("{toml}\n[models.ds_flash]\nbase_url = \"{base}\"\nmodel = \"fake-flash\"\nctx = 64000\nresource = \"deepseek\"\nprice_in = 0.01\nprice_out = 0.01\n[budget]\nusd_per_day_total = 10.0\n")).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("fail", "MISSION-F", "core: { cooldown_min: 0, backoff_min: [0], max_failures: 3 }", "exit 1");
    e.mission_project("cap", "MISSION-C", "core: { cooldown_min: 0, max_sessions_per_day: 3 }", r#"hc partial "tick $n" continue"#);
    let paid = format!("{}\nhc done \"called\" done", chat("'x'", "c1").replace("$HQ_SESSION_DIR/c1.code", "../c1.code").replace("$HQ_SESSION_DIR/c1.json", "../c1.json"));
    e.mission_project("lo", "MISSION-LO", "local_only: true\nrouting:\n  core: [ds_flash, local]\ncore: { cooldown_min: 0 }", &paid);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    // bounded recovery
    e.until("fail paused", || e.col("SELECT status FROM agents WHERE id='fail.root'") == ["paused"], 30);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM sessions WHERE agent_id='fail.root'"), ["3"], "no 4th session queued after the pause");
    assert!(e.col("SELECT pause_reason FROM agents WHERE id='fail.root'")[0].starts_with("recovery exhausted: 3 failed sessions (harness, harness, harness)"));
    let dec = e.col("SELECT CAST(id AS TEXT) FROM decisions WHERE payload LIKE '%agent_resume%' AND status='pending'");
    assert_eq!(dec.len(), 1);
    // daily cap
    e.until("cap reached", || !e.col("SELECT CAST(id AS TEXT) FROM events WHERE type='agent.capped' AND agent_id='cap.root'").is_empty(), 30);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.core_sessions("cap.root"), ["ok:-", "ok:-", "ok:-"], "{:?}", e.col("SELECT id||' '||status||' '||queued_at FROM sessions WHERE agent_id='cap.root'"));
    assert_eq!(e.core_sessions("fail.root").len(), 3, "no session while paused");
    // human pause beats the chat; resume restarts
    assert_eq!(e.hq(&["agent", "pause", "cap.root"]).0, 0);
    std::fs::write(e.root.join("projects/cap/policy.yaml"), "priority: 3\nroot_agent: root\ntime_budget_min: { core: 1 }\ncore: { cooldown_min: 0, max_sessions_per_day: 10 }\n").unwrap();
    let (_, o) = e.hq(&["chat", "--project", "cap", "Tu es là ?"]);
    assert!(o.contains("agent is paused"), "{o}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(e.core_sessions("cap.root").len(), 3);
    assert_eq!(e.hq(&["agent", "resume", "cap.root"]).0, 0);
    e.until("resumed", || e.core_sessions("cap.root").len() >= 4, 20);
    assert_eq!(e.hq(&["agent", "pause", "cap.root"]).0, 0);
    // the CEO answers the recovery decision
    assert_eq!(e.hq(&["decide", &dec[0], "resume"]).0, 0);
    assert!(!e.col("SELECT CAST(id AS TEXT) FROM events WHERE type='agent.resumed' AND agent_id='fail.root'").is_empty());
    assert_eq!(e.hq(&["agent", "pause", "fail.root"]).0, 0);
    // local_only: the scheduler never picks the paid model; the gateway refuses it when the CEO switches mid-session
    e.until("lo ran", || e.core_sessions("lo.root").len() == 1, 20);
    assert_eq!(e.col("SELECT model FROM sessions WHERE agent_id='lo.root'"), ["local"]);
    assert_eq!(e.rd("lo/c1.code"), "200");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("hy", "MISSION-HY", "routing:\n  core: [ds_flash, local]\ncore: { cooldown_min: 0 }", &format!("for i in $(seq 100); do [ -f ../go ] && break; sleep 0.2; done\n{paid}"));
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("hy running", || e.col("SELECT status FROM sessions WHERE agent_id='hy.root'") == ["running"], 20);
    assert_eq!(e.col("SELECT model FROM sessions WHERE agent_id='hy.root'"), ["ds_flash"]);
    std::fs::write(e.root.join("projects/hy/policy.yaml"), "priority: 3\nroot_agent: root\nlocal_only: true\nrouting:\n  core: [ds_flash, local]\ncore: { cooldown_min: 0 }\n").unwrap();
    std::fs::write(e.root.join("projects/hy/go"), "").unwrap();
    e.until("hy ended", || e.core_sessions("hy.root").len() == 1, 20);
    assert_eq!(e.rd("hy/c1.code"), "403");
    assert!(e.rd("hy/c1.json").contains("local_only"));
}

/// E: an agent starts a kernel job, frees the LLM (no session while the job runs), is woken by the result and
/// integrates it. Job limits, failing service restarted then given up, and a job stopped by its owner.
#[test]
fn core_async_job_wakes_agent() {
    let e = setup_with("coreE", 50, 65536, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("ej", "MISSION-E: run the simulation and report its result.", "core: { cooldown_min: 0 }\nagent_jobs: { max_running: 1, max_services: 1 }", r#"
if [ $n -eq 1 ]; then
  hq job start --name sim -- "sleep 4; echo 42 > result.txt" > ../start.txt
  hq job start --name other -- "sleep 1" > ../limit.txt 2>&1 || true
  hq job start --name svc --service -- "sleep 3; exit 3" > ../svc.txt
  hq job start --name svc2 --service -- "sleep 100" > ../svc2.txt 2>&1 || true
  ck "waiting for sim"; hc partial "simulation started" wait
else
  v=$(cat result.txt); ck "integrate" "simulation result is $v" "cat result.txt"
  hc done "integrated $v" done
fi"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("first session ended", || e.core_sessions("ej.root").len() == 1, 20);
    assert!(e.rd("ej/start.txt").contains("J1 sim started"), "{}", e.rd("ej/start.txt"));
    assert!(e.rd("ej/limit.txt").contains("limit: 1 running jobs"), "{}", e.rd("ej/limit.txt"));
    assert!(e.rd("ej/svc2.txt").contains("limit: 1 running services"), "{}", e.rd("ej/svc2.txt"));
    assert!(!e.root.join("projects/ej/work/result.txt").exists(), "the job outlives the session");
    assert_eq!(e.col("SELECT status FROM jobs WHERE name='sim'"), ["running"]);
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM sessions WHERE status IN('queued','running')"), ["0"], "no LLM session while waiting");
    e.until("woken by job.done", || e.core_sessions("ej.root").len() == 2, 30);
    assert_eq!(e.col("SELECT status||':'||exit_code FROM jobs WHERE name='sim'"), ["done:0"]);
    let woke: Vec<String> = e.col("SELECT json_extract(payload,'$.name') FROM events WHERE type='job.done' ORDER BY id LIMIT 1");
    assert_eq!(woke, ["sim"], "woken by the end of sim");
    let b2 = e.rd("ej/briefs/2.md");
    assert!(b2.contains("## Your async jobs") && b2.contains("J1 sim [job done]"), "{b2}");
    let (_, ck) = e.hq(&["checkpoint", "show", "--agent", "ej.root"]);
    assert!(ck.contains("simulation result is 42"), "{ck}");
    e.until("service given up", || e.col("SELECT status FROM jobs WHERE name='svc'") == ["failed"], 40);
    assert_eq!(e.col("SELECT CAST(restarts AS TEXT) FROM jobs WHERE name='svc'"), ["3"], "failing service restarted 3 times, then failed");
    let (c, o) = e.hq(&["job", "start", "--project", "ej", "--name", "long", "--", "sleep 300"]);
    assert_eq!(c, 0, "{o}");
    let id: String = e.col("SELECT CAST(id AS TEXT) FROM jobs WHERE name='long'")[0].clone();
    let (_, o) = e.hq(&["job", "stop", &id]);
    assert!(o.contains("stopped"), "{o}");
    assert_eq!(e.col("SELECT status FROM jobs WHERE name='long'"), ["stopped"]);
}

/// D: the agent builds a tool, tests it, uses it, publishes it; a later session reuses it from its continuation,
/// and an agent of another project discovers it through the shared capabilities in its brief.
#[test]
fn core_tool_creation_reuse() {
    let e = setup_with("coreD", 50, 65536, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("dt", "MISSION-D: count the words of every text file.", "core: { cooldown_min: 0 }", r#"
if [ $n -eq 1 ]; then
  mkdir -p tools; printf '#!/bin/sh\n# usage: tools/wordcount.sh FILE -> number of words\nwc -w < "$1" | tr -d " "\n' > tools/wordcount.sh; chmod +x tools/wordcount.sh
  echo "a b c" > t.txt; [ "$(tools/wordcount.sh t.txt)" = 3 ]
  hq cap publish --name wordcount --path tools/wordcount.sh --summary "count the words of a text file" --usage "sh <path> FILE prints the number of words" > ../pub.txt
  ck "word counting" "tools/wordcount.sh works (3 words in t.txt)" "tools/wordcount.sh t.txt"
  hc partial "tool built, tested, published" continue
else
  tool=$(grep -o 'tools/wordcount.sh works' "$HQ_SESSION_DIR/BRIEF.md" | head -1)
  [ -n "$tool" ] && echo "one two" > u.txt && tools/wordcount.sh u.txt > u.count
  hc done "reused the tool" done
fi"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("dt done", || e.core_sessions("dt.root").len() == 2, 30);
    assert!(e.rd("dt/pub.txt").contains("capability wordcount v1 published (draft)"), "{}", e.rd("dt/pub.txt"));
    assert_eq!(e.rd("dt/work/u.count").trim(), "2", "reused in a new session");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("other", "MISSION-O: report how many words are in notes.txt.", "core: { cooldown_min: 0 }", r#"
echo "x y z w" > notes.txt
p=$(grep -o 'path: [^ ]*wordcount.sh' "$HQ_SESSION_DIR/BRIEF.md" | head -1 | cut -c7-)
sh "$p" notes.txt > words.txt
hc done "used the shared wordcount capability" done"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("other done", || e.core_sessions("other.root").len() == 1, 30);
    assert!(e.rd("other/briefs/1.md").contains("## Shared capabilities") && e.rd("other/briefs/1.md").contains("wordcount v1 [draft]"));
    assert_eq!(e.rd("other/work/words.txt").trim(), "4", "capability reused by another project");
    assert!(e.root.join("shared/caps/wordcount/v1/CAPABILITY.md").exists());
    assert!(e.hq(&["cap", "validate", "wordcount"]).1.contains("wordcount v1 → validated"));
    assert!(e.hq(&["cap", "search", "count words"]).1.contains("wordcount v1 [validated]"));
}

/// F: the root agent delegates a separable sub-goal to a temporary sub-agent (contract: objective, context,
/// expected result, acceptance), keeps its responsibility, is woken by the delivered result and verifies it.
/// The kernel refuses duplicates, excess depth, and a sub-agent acting on its requester.
#[test]
fn core_delegation_emergent() {
    let e = setup_with("coreF", 50, 65536, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("fx", "MISSION-F: produce answer.txt (6*7) and a verified report.", "core: { cooldown_min: 0, max_sessions_per_day: 20 }\ndelegation: { max_depth: 1, max_agents: 3 }", r#"
if [ $n -eq 1 ]; then
  hq agent spawn --name helper --mission "Compute 6*7 into answer.txt" --expected "work/answer.txt" --acceptance "cat answer.txt prints 42" --context "plain integer" --temporary --max-sessions 50 > ../spawn.txt
  hq agent spawn --name helper2 --mission "Compute 6*7 into answer.txt" --expected "x" --acceptance "y" > ../dup.txt 2>&1 || true
  ck "delegated the computation to helper"; hc partial "delegated" wait
else
  grep -o 'Delegated result from fx.helper.*' "$HQ_SESSION_DIR/BRIEF.md" | head -1 > ../got.txt
  [ "$(cat answer.txt)" = 42 ] && ck "report" "answer.txt = 42 (verified after delegation)" "cat answer.txt"
  hc done "integrated and verified" done
fi"#);
    std::fs::write(e.root.join("projects/fx/agents/helper.sh"), format!("set -e\n{CORE_SH}\n{}", r#"
grep -q 'Objective: Compute 6\*7' "$HQ_SESSION_DIR/BRIEF.md"
hq agent spawn --name deeper --mission "z" --expected "z" --acceptance "z" > ../deep.txt 2>&1 || true
hq agent stop fx.root > ../stop.txt 2>&1 || true
echo 42 > answer.txt
ck "compute" "answer.txt = 42" "cat answer.txt"
hc done "computed 42" done"#)).unwrap();
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("root integrated", || e.core_sessions("fx.root").len() == 2, 40);
    assert!(e.rd("fx/spawn.txt").contains("fx.helper created (depth 1, ≤ 20 sessions/day, temporary)"), "{}", e.rd("fx/spawn.txt"));
    assert!(e.rd("fx/dup.txt").contains("already has this objective"), "{}", e.rd("fx/dup.txt"));
    assert!(e.rd("fx/deep.txt").contains("delegation depth 2 > max 1"), "{}", e.rd("fx/deep.txt"));
    assert!(e.rd("fx/stop.txt").contains("only `hq agent pause|resume|stop <your sub-agent>`"), "{}", e.rd("fx/stop.txt"));
    assert!(e.rd("fx/got.txt").contains("computed 42") && e.rd("fx/got.txt").contains("Delegated result from fx.helper (done)"), "{}", e.rd("fx/got.txt"));
    assert_eq!(e.col("SELECT parent_id||':'||status FROM agents WHERE id='fx.helper'"), ["fx.root:stopped"], "temporary sub-agent stopped once done");
    let (_, ck) = e.hq(&["checkpoint", "show", "--agent", "fx.root"]);
    assert!(ck.contains("answer.txt = 42 (verified after delegation)"), "{ck}");
    assert!(e.rd("fx/briefs/2.md").contains("## Your sub-agents") || e.rd("fx/briefs/2.md").contains("fx.helper"), "{}", e.rd("fx/briefs/2.md"));
}

/// G (checkpoint generation failure, real Pi runtime): a model that ends its turn without a handoff is asked again
/// in the same session (twice) before the session is closed; then the failure policy applies (here: pause).
#[test]
fn core_pi_nudged_before_closing() {
    let Some(pi) = std::env::var("PATH").unwrap_or_default().split(':').map(|d| PathBuf::from(d).join("pi")).find(|p| p.exists()) else {
        eprintln!("pi not installed: skipped");
        return;
    };
    let e = setup_with("coreP", 50, 65536, &format!("[runtime]\npi_bin = \"{}\"", pi.display()), "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let (c, o) = e.hq(&["project", "new", "pn", "--template", "mission", "--mission", "MISSION-P"]);
    assert_eq!(c, 0, "{o}");
    std::fs::write(e.root.join("projects/pn/policy.yaml"), "priority: 3\nroot_agent: root\ntime_budget_min: { core: 2 }\ncore: { cooldown_min: 0, max_failures: 1 }\n").unwrap();
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("session closed after nudges", || e.core_sessions("pn.root").len() == 1, 90);
    assert_eq!(e.core_sessions("pn.root"), ["interrupted:no_handoff"]);
    assert_eq!(e.col("SELECT json_extract(payload,'$.kind') FROM events WHERE type='session.nudged' ORDER BY id"), ["work", "handoff"], "early stop: keep working first, then hand off");
    let seen: Value = reqwest::blocking::get(format!("{}/requests", e.fake)).unwrap().json().unwrap();
    let nudged = seen.as_array().unwrap().iter().filter(|r| r["messages"].to_string().contains("you stopped without an accepted handoff")).count();
    assert!(nudged >= 1, "the nudge reached the model: {} requests", seen.as_array().unwrap().len());
    e.until("paused by the failure policy", || e.col("SELECT status FROM agents WHERE id='pn.root'") == ["paused"], 10);
}

/// C2: stagnation measured from facts (same plan without results, report-only sessions, identical reruns, no new
/// result for too long): event, warning in the next brief, window reset. Progress report and model comparison.
#[test]
fn core_stagnation_progress_bench() {
    let e = setup_with("coreS", 50, 65536, "", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let pol = "core: { cooldown_min: 0, stagnation_sessions: 2, stagnation_pause_min: 0 }";
    // same focus + plan, code commits, no new result
    e.mission_project("pr", "MISSION-PR", pol, r#"
echo "x$n" > code.py; ck "same focus"
[ $n -ge 3 ] && { hc partial "stop" done; exit 0; }
hc partial "again" continue"#);
    // only notes, plans change
    e.mission_project("rp", "MISSION-RP", pol, r#"
echo "note $n" >> notes.md; ck "writing report $n"
[ $n -ge 3 ] && { hc partial "stop" done; exit 0; }
hc partial "report" continue"#);
    // the same experiment rerun with identical output
    e.mission_project("xr", "MISSION-XR", "core: { cooldown_min: 0, stagnation_pause_min: 0 }", r#"
if [ $n -eq 1 ]; then
  for i in 1 2 3; do hq job start --name exp -- "echo same"; for k in $(seq 50); do hq job list | grep -q 'running' || break; sleep 0.2; done; done
  ck "exp" "first result" "echo"; hc partial "ran exp 3 times" continue
else hc partial "stop" done; fi"#);
    // busy (code changes, new plans) but no new proven result for longer than no_results_hours (3.6 s here)
    e.mission_project("nr", "MISSION-NR", "core: { cooldown_min: 0, stagnation_sessions: 2, stagnation_pause_min: 0, no_results_hours: 0.001 }", r#"
echo "y$n" > code.py; ck "focus $n"
[ $n -ge 60 ] && { hc partial "stop" done; exit 0; }
grep -q 'no_results' "$HQ_SESSION_DIR/BRIEF.md" && { hc partial "stop" done; exit 0; }
hc partial "busy" continue"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("no_results detected", || e.col("SELECT payload FROM events WHERE type='agent.stagnating' AND agent_id='nr.root'").join(" ").contains("no_results"), 60);
    e.until("all done", || ["pr.root", "rp.root", "xr.root"].iter().all(|a| e.col(&format!("SELECT next_mode FROM agents WHERE id='{a}'")) == ["done"]), 60);
    let kinds = |a: &str| e.col(&format!("SELECT payload FROM events WHERE type='agent.stagnating' AND agent_id='{a}'")).join(" ");
    assert!(kinds("pr.root").contains("plan_repeat"), "{}", kinds("pr.root"));
    assert!(kinds("rp.root").contains("reports"), "{}", kinds("rp.root"));
    assert!(kinds("xr.root").contains("experiment_repeat"), "{}", kinds("xr.root"));
    let b3 = e.rd("pr/briefs/3.md");
    assert!(b3.contains("## Stagnation") && b3.contains("plan_repeat"), "{b3}");
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM events WHERE type='agent.stagnating' AND agent_id='pr.root'"), ["1"], "window reset after a signal");
    assert_eq!(e.col("SELECT CAST(report_only AS TEXT) FROM sessions WHERE agent_id='rp.root' ORDER BY queued_at LIMIT 1"), ["1"]);
    // progress report: results and criteria first, diagnostics labelled as such
    let (c, o) = e.hq(&["progress", "--project", "xr"]);
    assert!(c == 0 && o.contains("mission v1") && o.contains("✓ first result") && o.contains("Diagnostic 24 h (not progress)"), "{o}");
    let (_, b) = e.hq(&["bench", "--days", "1"]);
    assert!(b.contains("fake-local") && b.contains("mission"), "{b}");
}

/// C3: a mission session never ends without its state. Closing grace past the hard context limit; handoff.json
/// written but not submitted, checkpoint.json written but not saved, nothing written at all (rescue model, paid,
/// allowed by the CEO's policy even under local_only, metered); over-long handoff repaired instead of rejected.
/// Arbitration: the recommended option is applied after decision_timeout_min. Capacity view (OS view of slots).
#[test]
fn core_salvage_rescue_closing() {
    let rp = port();
    let mut e = setup_with("coreS", 50, 20000, &format!("[models.rescue]\nbase_url = \"http://127.0.0.1:{rp}/v1\"\nmodel = \"fake-rescue\"\nctx = 100000\nprice_in = 1.0\nprice_out = 2.0\n[models.local2]\nbase_url = \"http://127.0.0.1:1/v1\"\ngroup = \"local\"\n[notify]\ndigest_at = \"off\""), "", &["mission"], &[]);
    let reply = r#"Here: {"focus":"rescued focus","plan":["continue E5"],"results":[{"claim":"E4 rejected","evidence":"e4/summary.json"}],"extra":"x"}"#;
    e.procs.push(Command::new(HQ).args(["fake-llm", "--bind", &format!("127.0.0.1:{rp}"), "--reply", reply, "--usage-prompt", "1000"]).stderr(Stdio::null()).spawn().unwrap());
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let long = "x".repeat(400);
    let body = format!(
        r#"
if [ $n -eq 1 ]; then
  {}
  cp "$HQ_SESSION_DIR/big.code" ../big.code
  ck "after closing grace"
  hc partial "closed within the grace" continue
  exit 0
fi
if [ $n -eq 2 ]; then
  hq handoff template > "$HQ_SESSION_DIR/handoff.json"
  python3 - "$HQ_SESSION_DIR/handoff.json" <<'PY'
import json,sys; p=sys.argv[1]; h=json.load(open(p))
h.update(outcome="partial", summary="E2 done", evidence=[], continuation={{"focus":"from handoff.json","plan":["{long}"],"results":[{{"claim":"no evidence"}}]}}, next_session={{"mode":"continue"}}, learned=["plain text lesson"], used_knowledge=["K9"])
json.dump(h,open(p,"w"))
PY
  exit 0
fi
if [ $n -eq 3 ]; then
  echo '{{"focus":"from checkpoint.json","plan":["step"],"results":[{{"claim":"E3 rejected","evidence":"e3.json"}}]}}' > "$HQ_SESSION_DIR/checkpoint.json"
  exit 0
fi
if [ $n -eq 4 ]; then
  echo "**→ bash** python3 e4.py → E4 rejected (e4/summary.json)" > "$HQ_SESSION_DIR/transcript.md"
  exit 0
fi
if grep -q "rescued focus" "$HQ_SESSION_DIR/BRIEF.md"; then echo 1 > ../b5.txt; fi
hq handoff template > "$HQ_SESSION_DIR/h.json"
python3 - "$HQ_SESSION_DIR/h.json" "$HQ_SESSION_DIR/checkpoint.json" <<'PY'
import json,sys; p,ck=sys.argv[1:3]; h=json.load(open(p)); c=json.load(open(ck))
c["plan"]=["{long}"]*2+[""," "]
h.update(outcome="partial", summary="s"*700, evidence=[{{"type":"weird","ref":"cat e5.txt","note":"n"*500}}], continuation=c, next_session={{"mode":"done"}}, extra=1)
json.dump(h,open(p,"w"))
PY
hq handoff submit "$HQ_SESSION_DIR/h.json" > ../submit5.txt 2>&1"#,
        chat("'a'*60100", "big")
    );
    e.mission_project("sal", "MISSION-SAL: test salvage.", "local_only: true\ndecision_timeout_min: 0.03\ncore: { cooldown_min: 0, backoff_min: [30], max_failures: 2, rescue_model: rescue }", &body);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("five sessions", || e.core_sessions("sal.root").len() == 5, 90);
    assert_eq!(e.core_sessions("sal.root"), ["ok:-", "interrupted:no_handoff", "interrupted:no_handoff", "interrupted:no_handoff", "ok:-"], "the cause is kept");
    // closing grace: past the hard limit (93 % of 20000) the call went through, capped and warned
    assert_eq!(e.rd("sal/big.code"), "200");
    let seen: Value = reqwest::blocking::get(format!("{}/requests", e.fake)).unwrap().json().unwrap();
    let big = seen.as_array().unwrap().iter().find(|r| r["messages"][0]["content"].as_str().map_or(false, |c| c.len() > 60000)).expect("big call reached the model");
    assert!(big["messages"][0]["content"].as_str().unwrap().contains("CONTEXT FULL"), "hard warning injected");
    assert!(big["max_tokens"].as_u64().unwrap() <= 20000 - 18800, "output capped to the room left: {}", big["max_tokens"]);
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM events WHERE type='context.closing'"), ["1"]);
    // salvage sources, in order, and the kernel-saved checkpoints
    let why = e.col("SELECT exit_reason FROM sessions WHERE agent_id='sal.root' AND exit_reason LIKE '%salvaged%' ORDER BY ended_at");
    assert!(why[0].ends_with("salvaged (handoff.json)") && why[1].ends_with("salvaged (checkpoint.json)") && why[2].ends_with("salvaged (rescue model rescue)"), "{why:?}");
    let cks = e.col("SELECT json_extract(json,'$.focus') FROM checkpoints WHERE agent_id='sal.root' ORDER BY id");
    assert!(cks.windows(3).any(|w| w == ["from handoff.json", "from checkpoint.json", "rescued focus"]), "{cks:?}");
    assert_eq!(e.col("SELECT kind FROM knowledge WHERE title='plain text lesson'"), ["lesson"], "a lesson written as a string is kept, without panic");
    let h2 = e.col("SELECT json FROM checkpoints WHERE json_extract(json,'$.focus')='from handoff.json'");
    let h2: Value = serde_json::from_str(&h2[0]).unwrap();
    assert_eq!(h2["results"], json!([]), "a result without evidence is dropped, never kept");
    assert_eq!(h2["plan"][0].as_str().unwrap().chars().count(), 300, "over-long item cut, not rejected");
    let rescued: Value = serde_json::from_str(&e.col("SELECT json FROM checkpoints WHERE json_extract(json,'$.focus')='rescued focus'")[0]).unwrap();
    assert!(rescued.get("extra").is_none() && rescued["results"][0]["evidence"] == "e4/summary.json", "{rescued}");
    let rq: Value = reqwest::blocking::get(format!("http://127.0.0.1:{rp}/requests")).unwrap().json().unwrap();
    assert_eq!(rq.as_array().unwrap().len(), 1, "one rescue call only (sessions 2 and 3 were salvaged without a model)");
    assert!(rq[0]["messages"][1]["content"].as_str().unwrap().contains("E4 rejected (e4/summary.json)"), "transcript tail sent");
    assert_eq!(e.col("SELECT model||':'||agent_id FROM budget_ledger WHERE cost_usd>0"), ["rescue:kernel:rescue"], "rescue metered, agents never touched the paid model");
    assert_eq!(e.rd("sal/b5.txt").trim(), "1", "the rescued continuation reaches the next brief");
    let sub = e.rd("sal/submit5.txt");
    assert!(sub.contains("ACCEPTED (kernel repaired:") && sub.contains("summary cut to 600 chars") && sub.contains("plan: 2 item(s) dropped, 2 cut"), "{sub}");
    assert_eq!(e.col("SELECT status FROM agents WHERE id='sal.root'"), ["active"], "recovered sessions count neither toward backoff (30 min) nor toward max_failures (2)");
    // arbitration: recommended option applied after decision_timeout_min (0.03 min)
    let (c, o) = e.hq(&["ask-ceo", "--project", "sal", "--question", "Which family next?", "--options", "E5|E6", "--recommend", "E6"]);
    assert_eq!(c, 0, "{o}");
    e.until("decision applied", || e.col("SELECT answer||':'||status FROM decisions WHERE question='Which family next?'") == ["E6:defaulted"], 15);
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM events WHERE type='decision.auto'"), ["1"]);
    // capacity: servers with slots/ctx, group expansion, share per agent
    let cap = e.call("view", json!({"name": "capacity"}));
    let srv: Vec<&str> = cap["servers"].as_array().unwrap().iter().map(|s| s["alias"].as_str().unwrap()).collect();
    assert_eq!(srv, ["local", "local2", "rescue"], "{cap}");
    assert_eq!(cap["servers"][1]["resource"], "local2", "resource defaults to the alias");
    assert_eq!(cap["servers"][0]["ctx"], 20000);
    assert!(cap["share_24h"].as_array().unwrap().iter().any(|r| r["agent_id"] == "sal.root" && r["sessions"] == 5), "{cap}");
}

/// C4: `hq consult` — a mission agent asks a stronger (paid) model one precise question with a work/ file as context;
/// quota per day enforced by the kernel, files outside work/ refused, every consultation metered, traced and kept.
#[test]
fn core_consult_stronger_model() {
    let cp = port();
    let mut e = setup_with("coreK", 50, 65536, &format!("[models.pro]\nbase_url = \"http://127.0.0.1:{cp}/v1\"\nmodel = \"fake-pro\"\nctx = 100000\nprice_in = 1.0\nprice_out = 4.0\n[notify]\ndigest_at = \"off\""), "", &["mission"], &[]);
    e.procs.push(Command::new(HQ).args(["fake-llm", "--bind", &format!("127.0.0.1:{cp}"), "--reply", "Use TLS rather than BLS for small planets; check odd/even depths.", "--usage-prompt", "900"]).stderr(Stdio::null()).spawn().unwrap());
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("kon", "MISSION-KON: find transits.", "core: { cooldown_min: 0 }\nconsult: { model: pro, max_per_day: 2, usd_per_day: 0.10 }", r#"
grep -m1 '^consult' "$HQ_SESSION_DIR/BRIEF.md" > ../header.txt || true
echo "1. BLS search on 3 known planets" > plan.md
hq consult "Is my vetting plan sound for small planets?" --file plan.md > ../c1.txt 2>&1
hq consult "And this?" --file ../../charter.md > ../c2.txt 2>&1 || true
hq consult "Second question about detrending windows?" > ../c3.txt 2>&1
hq consult "Third one?" > ../c4.txt 2>&1 || true
hc done "consulted" done"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("session done", || e.core_sessions("kon.root").len() == 1, 60);
    assert_eq!(e.core_sessions("kon.root"), ["ok:-"]);
    assert!(e.rd("kon/header.txt").contains("consult (pro, `hq consult`): 0/2 today"), "{}", e.rd("kon/header.txt"));
    let c1 = e.rd("kon/c1.txt");
    assert!(c1.contains("Use TLS rather than BLS") && c1.contains("consultation saved: consults/") && c1.contains("1/2 today"), "{c1}");
    assert!(e.rd("kon/c2.txt").contains("REFUSED") && e.rd("kon/c2.txt").contains("not found in work/") || e.rd("kon/c2.txt").contains("inside work/"), "{}", e.rd("kon/c2.txt"));
    assert!(e.rd("kon/c3.txt").contains("2/2 today"), "{}", e.rd("kon/c3.txt"));
    assert!(e.rd("kon/c4.txt").contains("REFUSED: consult quota reached: 2/2"), "{}", e.rd("kon/c4.txt"));
    let rq: Value = reqwest::blocking::get(format!("http://127.0.0.1:{cp}/requests")).unwrap().json().unwrap();
    assert_eq!(rq.as_array().unwrap().len(), 2, "two calls reached the paid model, the refused ones did not");
    assert!(rq[0]["messages"][0]["content"].as_str().unwrap().contains("MISSION-KON"), "mission given as context");
    assert!(rq[0]["messages"][1]["content"].as_str().unwrap().contains("### FILE plan.md") && rq[0]["max_tokens"] == 3000, "{}", rq[0]);
    assert_eq!(e.col("SELECT model||':'||agent_id FROM budget_ledger WHERE cost_usd>0"), ["pro:kon.root", "pro:kon.root"], "metered to the agent");
    assert_eq!(e.col("SELECT CAST(COUNT(*) AS TEXT) FROM events WHERE type='agent.consulted'"), ["2"]);
    let kept: Vec<_> = std::fs::read_dir(e.root.join("projects/kon/work/consults")).unwrap().flatten().collect();
    assert_eq!(kept.len(), 2);
    let k = std::fs::read_to_string(kept[0].path()).unwrap();
    assert!(k.contains("## Question") && k.contains("## Answer") && k.contains("model: pro"), "{k}");
    let p = e.call("view", json!({"name": "progress", "project": "kon"}));
    assert_eq!(p["agents"][0]["consults_7d"].as_array().unwrap().len(), 2, "{p}");
}

/// C5: a shared desktop (exclusive MCP server) is used by one mission session at a time, while other sessions run in
/// parallel; the queue says why a session waits. Vision: `hq consult --image` sends the image to a vision model only.
#[test]
fn core_desktop_exclusive_and_vision_consult() {
    let cp = port();
    let mut e = setup_with("coreD", 50, 65536, &format!(
        "[models.local2]\nbase_url = \"{{FAKE}}/v1\"\ngroup = \"local\"\n[models.local3]\nbase_url = \"{{FAKE}}/v1\"\ngroup = \"local\"\n\
         [models.eye]\nbase_url = \"http://127.0.0.1:{cp}/v1\"\nprice_in = 1.0\nprice_out = 1.0\nvision = true\n[models.blind]\nbase_url = \"http://127.0.0.1:{cp}/v1\"\nprice_in = 1.0\nprice_out = 1.0\n\
         [mcp.desktop]\nurl = \"http://127.0.0.1:1/mcp\"\ntoken_env = \"MCP_DESKTOP_TOKEN\"\nvision_tools = [\"screenshot\"]\n[notify]\ndigest_at = \"off\""), "", &["mission"], &[(".env", "MCP_DESKTOP_TOKEN=secret-123\n")]);
    e.procs.push(Command::new(HQ).args(["fake-llm", "--bind", &format!("127.0.0.1:{cp}"), "--reply", "The dip is box-shaped: transit-like.", "--usage-prompt", "500"]).stderr(Stdio::null()).spawn().unwrap());
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let body = r#"
date +%s.%N > ../start; sleep 3; date +%s.%N > ../end
hc done "used the desktop" done"#;
    e.mission_project("da", "MISSION-DA.", "core: { cooldown_min: 0 }\nmcp: [desktop]", body);
    e.mission_project("db", "MISSION-DB.", "core: { cooldown_min: 0 }\nmcp: [desktop]", body);
    e.mission_project("dc", "MISSION-DC.", "core: { cooldown_min: 0 }\nconsult: { model: eye }", r#"
date +%s.%N > ../start; sleep 3; date +%s.%N > ../end
printf '\x89PNG\r\n\x1a\nfake' > plot.png
hq consult "Is this a transit?" --image plot.png > ../c1.txt 2>&1
hq consult "And this?" --image ../../charter.md > ../c2.txt 2>&1 || true
hc done "asked" done"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("db waits for the desktop", || e.call("view", json!({"name": "capacity"}))["queue"].as_array().map_or(false, |q| q.iter().any(|x| x["why"].as_str().unwrap_or("").contains("shared MCP server desktop in use"))), 20);
    e.until("three sessions", || ["da.root", "db.root", "dc.root"].iter().all(|a| e.core_sessions(a) == ["ok:-"]), 60);
    let t = |p: &str, f: &str| -> f64 { e.rd(&format!("{p}/{f}")).trim().parse().unwrap() };
    let (a0, a1, b0, b1, c0, c1) = (t("da", "start"), t("da", "end"), t("db", "start"), t("db", "end"), t("dc", "start"), t("dc", "end"));
    assert!(a1 <= b0 || b1 <= a0, "desktop sessions never overlap: da {a0}-{a1} db {b0}-{b1}");
    assert!((c0 < a1 && a0 < c1) || (c0 < b1 && b0 < c1), "a session without the desktop runs in parallel: dc {c0}-{c1}");
    // vision consult: image sent as a data URL to the vision model
    assert!(e.rd("dc/c1.txt").contains("box-shaped"), "{}", e.rd("dc/c1.txt"));
    assert!(e.rd("dc/c2.txt").contains("REFUSED"), "{}", e.rd("dc/c2.txt"));
    let rq: Value = reqwest::blocking::get(format!("http://127.0.0.1:{cp}/requests")).unwrap().json().unwrap();
    assert_eq!(rq.as_array().unwrap().len(), 1);
    assert!(rq[0]["messages"][1]["content"][1]["image_url"]["url"].as_str().unwrap() == "data:image/png;base64,iVBORw0KGgpmYWtl", "{}", rq[0]);
    // a model without vision refuses images (policy switched live)
    std::fs::write(e.root.join("projects/dc/policy.yaml"), "priority: 3\nroot_agent: root\ntime_budget_min: { core: 1 }\nconsult: { model: blind }\n").unwrap();
    let cap = e.call("view", json!({"name": "capacity"}));
    assert_eq!(cap["servers"].as_array().unwrap().iter().find(|s| s["alias"] == "eye").unwrap()["vision"], true);
}

/// C5 with the real Pi: a mission session of a project using the desktop gets a private Pi `mcp.json` (token by
/// variable, never written; screenshot hidden for a model without vision); other sessions run Pi with --no-mcp.
#[test]
fn core_pi_mcp_config() {
    let Some(pi) = std::env::var("PATH").unwrap_or_default().split(':').map(|d| PathBuf::from(d).join("pi")).find(|p| p.exists()) else {
        eprintln!("pi not installed: skipped");
        return;
    };
    let e = setup_with("coreM", 50, 65536, &format!("[runtime]\npi_bin = \"{}\"\n[mcp.desktop]\nurl = \"http://127.0.0.1:1/mcp\"\ntoken_env = \"MCP_DESKTOP_TOKEN\"\ndescription = \"Shared Chrome desktop\"\nvision_tools = [\"screenshot\"]\nhuman_url = \"http://vnc.example/vnc.html\"", pi.display()), "", &["mission"], &[(".env", "MCP_DESKTOP_TOKEN=secret-123\n")]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    let (c, o) = e.hq(&["project", "new", "pm", "--template", "mission", "--mission", "MISSION-M"]);
    assert_eq!(c, 0, "{o}");
    std::fs::write(e.root.join("projects/pm/policy.yaml"), "priority: 3\nroot_agent: root\ntime_budget_min: { core: 1 }\ncore: { cooldown_min: 0, max_failures: 1 }\nmcp: [desktop]\n").unwrap();
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("session ran", || e.core_sessions("pm.root").len() == 1, 90);
    let dir = PathBuf::from(&e.col("SELECT dir FROM sessions WHERE agent_id='pm.root'")[0]);
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("pi/mcp.json")).unwrap()).unwrap();
    let d = &mcp["mcpServers"]["desktop"];
    assert_eq!(d["url"], "http://127.0.0.1:1/mcp");
    assert_eq!(d["headers"]["Authorization"], "Bearer ${HQ_MCP_DESKTOP_TOKEN}", "token by variable");
    assert_eq!(d["toolExposure"]["screenshot"], "hidden", "no vision: screenshot hidden");
    assert_eq!(d["exposure"], "direct");
    assert!(!std::fs::read_to_string(dir.join("pi/mcp.json")).unwrap().contains("secret-123"));
    let models: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("pi/models.json")).unwrap()).unwrap();
    assert_eq!(models["providers"]["hq"]["models"][0]["input"], json!(["text"]));
}

/// Kernel killed while a mission session runs: the next start recovers the handoff it left on disk. A second daemon on
/// the same ports fails without touching the running sessions. The heartbeat pings the systemd watchdog.
#[test]
fn kernel_restart_salvages_and_pings_watchdog() {
    let mut e = setup_with("coreR", 50, 65536, "[notify]\ndigest_at = \"off\"", "", &["mission"], &[]);
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    e.mission_project("rst", "MISSION-RST: survive.", "core: { cooldown_min: 0 }", r#"
if [ $n -eq 1 ]; then
  hq handoff template > "$HQ_SESSION_DIR/handoff.json"
  python3 - "$HQ_SESSION_DIR/handoff.json" <<'PY'
import json,sys; p=sys.argv[1]; h=json.load(open(p))
h.update(outcome="partial", summary="half way", evidence=[], continuation={"focus":"unsubmitted focus","plan":["go on"]}, next_session={"mode":"continue"}, learned=["salvaged at restart"])
json.dump(h,open(p,"w"))
PY
  touch ../written; sleep 15; exit 0
fi
hc done "resumed" done"#);
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("handoff written", || e.root.join("projects/rst/written").exists(), 30);
    let run = |sock: Option<&Path>| {
        let mut c = Command::new(HQ);
        c.args(["daemon", "--config"]).arg(e.root.join("hq.toml")).stderr(Stdio::null());
        if let Some(s) = sock {
            c.env("NOTIFY_SOCKET", s);
        }
        c.spawn().unwrap()
    };
    assert!(!run(None).wait().unwrap().success(), "ports taken");
    assert_eq!(e.col("SELECT status FROM sessions WHERE agent_id='rst.root'"), ["running"], "the second daemon left the session alone");
    let sock = std::env::temp_dir().join(format!("hq-wd-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&sock);
    let rx = std::os::unix::net::UnixDatagram::bind(&sock).unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut old = e.procs.pop().unwrap();
    let _ = old.kill();
    let _ = old.wait();
    let d = run(Some(&sock));
    e.procs.push(d);
    let mut b = [0u8; 64];
    let k = rx.recv(&mut b).expect("watchdog ping");
    assert_eq!(&b[..k], b"WATCHDOG=1");
    let _ = std::fs::remove_file(&sock);
    e.until("resumed", || e.core_sessions("rst.root").len() == 2, 40);
    assert_eq!(e.core_sessions("rst.root"), ["interrupted:restart", "ok:-"]);
    assert!(e.rd("rst/briefs/2.md").contains("unsubmitted focus"), "{}", e.rd("rst/briefs/2.md"));
    assert_eq!(e.col("SELECT kind FROM knowledge WHERE title='salvaged at restart'"), ["lesson"]);
    assert_eq!(e.col("SELECT json_extract(payload,'$.source') FROM events WHERE type='session.salvaged'"), ["handoff.json"]);
}

/// A planner queued by an event survives a kernel restart (2026-12-02: it was cancelled and the project waited for the cooldown).
#[test]
fn queued_session_survives_restart() {
    let mut e = setup("requeue", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "rq", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("rq", "planner", "ho noop\n");
    assert_eq!(e.hq(&["directive", "rq", "go"]).0, 0);
    let q = "SELECT id FROM sessions WHERE project_id='rq' AND role='planner' AND status='queued'";
    e.until("queued", || e.col(q).len() == 1, 20);
    let sid = e.col(q)[0].clone();
    let mut old = e.procs.pop().unwrap();
    let _ = old.kill();
    let _ = old.wait();
    let d = Command::new(HQ).args(["daemon", "--config"]).arg(e.root.join("hq.toml")).stderr(Stdio::null()).spawn().unwrap();
    e.procs.push(d);
    e.until("api up", || e.hq(&["resume-all"]).0 == 0, 20);
    e.until("same session ran", || e.col(&format!("SELECT status FROM sessions WHERE id='{sid}'")) == ["ok"], 30);
}

/// Maintenance: old technical rows move to monthly archives after a verified backup; what rules and briefs read stays
/// online; costs stay complete through the daily roll-up; a second run is idempotent; old backups rotate.
#[test]
fn maintenance_archives_backups_and_keeps_costs() {
    let e = setup_with("maint", 50, 65536, "[notify]\ndigest_at = \"off\"\n[maintenance]\nat = \"off\"\nbackups = 2\ndisk_min_free_gb = 0", "", &[], &[]);
    assert_eq!(e.hq(&["project", "new", "mt", "--roles", ""]).0, 0);
    let old = |d: i64, t: &str| (chrono::Utc::now() - chrono::Duration::days(d)).format(&format!("%Y-%m-%dT{t}Z")).to_string();
    let (d80, d70) = (old(80, "10:00:00"), old(70, "10:00:00"));
    {
        let c = rusqlite::Connection::open(e.root.join("var/hq.db")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        for i in 0..30 {
            c.execute("INSERT INTO sessions(id,project_id,agent_id,role,status,queued_at,ended_at) VALUES(?1,'mt','mt.bot','executor','ok',?2,?2)", rusqlite::params![format!("old{i:02}"), d80]).unwrap();
            c.execute("INSERT INTO handoffs VALUES(?1,?2,10,?3)", rusqlite::params![format!("old{i:02}"), format!("{{\"summary\":\"handoff {i}\"}}"), old(80, &format!("10:00:{i:02}"))]).unwrap();
            c.execute("INSERT INTO budget_ledger(ts,session_id,project_id,agent_id,model,tokens_in,tokens_cached,tokens_out,cost_usd) VALUES(?1,?2,'mt','mt.bot','pro',100,0,10,0.01)", rusqlite::params![d70, format!("old{i:02}")]).unwrap();
            c.execute("INSERT INTO acceptance_runs(ts,project_id,check_id,passed,output_tail) VALUES(?1,'mt','c1',1,'ok')", [&d80]).unwrap();
            c.execute("INSERT INTO events(ts,type,project_id,payload,processed_at) VALUES(?1,'session.ended','mt','{}',?1)", [&d80]).unwrap();
        }
        for (t, p) in [("agent.paused", "{}"), ("job.ran", r#"{"name":"j","ok":true}"#), ("job.ran", r#"{"name":"j","ok":true}"#)] {
            c.execute("INSERT INTO events(ts,type,payload,processed_at) VALUES(?1,?2,?3,?1)", rusqlite::params![d80, t, p]).unwrap();
        }
        // recent rows: untouched
        c.execute("INSERT INTO budget_ledger(ts,session_id,project_id,agent_id,model,tokens_in,tokens_cached,tokens_out,cost_usd) VALUES(?1,'new','mt','mt.bot','pro',100,0,10,0.5)", [old(1, "10:00:00")]).unwrap();
    }
    std::fs::create_dir_all(e.root.join("var/backup")).unwrap();
    for f in ["hq-20200101.db", "hq-20200102.db", "hq-before-x.db"] {
        std::fs::write(e.root.join("var/backup").join(f), "x").unwrap();
    }
    let usage = || {
        let u = e.call("view", json!({"name": "usage", "days": 90}));
        (u["by_model"][0]["sessions"].clone(), u["by_model"][0]["calls"].clone(), u["by_model"][0]["tin"].clone(), u["by_model"][0]["usd"].clone(), u["by_day"].clone())
    };
    let before = usage();
    assert_eq!((before.0.as_i64(), before.1.as_i64(), before.3.as_f64()), (Some(31), Some(31), Some(0.8)));
    let r = e.call("maintenance", json!({}));
    assert_eq!((r["ok"].as_bool(), r["integrity"].as_str()), (Some(true), Some("ok")), "{r}");
    assert!(r["tables"].as_array().map_or(false, |t| t.len() > 3 && t[0]["mb"].is_number()), "{r}");
    let a = &r["archived"];
    assert_eq!((a["handoffs"].as_i64(), a["acceptance_runs"].as_i64(), a["budget_ledger"].as_i64()), (Some(15), Some(29), Some(30)), "{r}");
    assert_eq!(usage(), before, "costs unchanged after the archive");
    assert_eq!(e.col(&format!("SELECT type FROM events WHERE ts='{d80}' ORDER BY type")), ["agent.paused", "job.ran"], "events read by the rules and the last run of a job stay");
    assert_eq!(e.col("SELECT passed||'' FROM acceptance_runs WHERE check_id='c1'"), ["1"], "last state of the check stays");
    // archived handoff still readable; the newest stay online
    assert!(e.col("SELECT session_id FROM handoffs WHERE session_id IN('old00','old29')") == ["old29"]);
    assert_eq!(e.call("view", json!({"name": "session", "id": "old00"}))["handoff"]["summary"], "handoff 0");
    let mut b: Vec<String> = std::fs::read_dir(e.root.join("var/backup")).unwrap().flatten().map(|f| f.file_name().to_string_lossy().to_string()).collect();
    b.sort();
    assert!(b.len() == 3 && b.contains(&"hq-20200102.db".to_string()) && b.contains(&"hq-before-x.db".to_string()), "2 dated backups, manual copies untouched: {b:?}");
    let bk = rusqlite::Connection::open(e.root.join("var/backup").join(r["backup"]["file"].as_str().unwrap())).unwrap();
    assert_eq!(bk.query_row("SELECT COUNT(*) FROM budget_ledger", [], |r| r.get::<_, i64>(0)).unwrap(), 31, "the backup precedes the archive");
    let r2 = e.call("maintenance", json!({}));
    assert!(r2["ok"] == true && r2["archived"].as_object().unwrap().values().all(|n| n == 0), "idempotent: {r2}");
    assert_eq!(usage(), before);
    assert_eq!(e.call("view", json!({"name": "maintenance"}))["last"]["ok"], true);
    e.until("sizes in the heartbeat", || std::fs::read_to_string(e.root.join("var/heartbeat.json")).map_or(false, |h| h.contains("\"db_mb\"") && h.contains("tick_ms_max")), 20);
}

#[test]
fn guard_restores_ceo_files_and_asks() {
    let e = setup_with("guard", 50, 65536, "[guard]\nenabled = true\n[notify]\ndigest_at = \"off\"", "", &[], &[]);
    e.project("gd", "bot", "true");
    let f = |p: &str| e.root.join(p);
    let read = |p: &str| std::fs::read_to_string(f(p)).unwrap_or_default();
    let pend = || e.call("decisions", json!({}))["decisions"].as_array().cloned().unwrap_or_default();
    let pol = "projects/gd/policy.yaml";
    // the kernel's own writes (CEO commands) are approved
    assert!(e.call("project.set", json!({"project": "gd", "action": "budget", "value": "0.33"}))["text"].is_string());
    std::thread::sleep(Duration::from_millis(1800));
    assert!(read(pol).contains("0.33") && pend().is_empty(), "{:?}", pend());

    // policy edited on the side: restored, proposed without default, then applied by the CEO
    let ok = read(pol);
    std::fs::write(f(pol), format!("{ok}\njobs:\n  evil: {{ cmd: \"touch ran\", every_min: 1, timeout_min: 1 }}\n")).unwrap();
    e.until("policy restored", || read(pol) == ok && pend().len() == 1, 10);
    assert!(!f("projects/gd/work/ran").exists(), "the unapproved job never ran");
    let d = pend()[0].clone();
    assert!(d["question"].as_str().unwrap().contains("evil") && d["recommendation"].is_null() && d["default_option"].is_null(), "{d}");
    // same change again: no second decision
    std::fs::write(f(pol), format!("{ok}\njobs:\n  evil: {{ cmd: \"touch ran\", every_min: 1, timeout_min: 1 }}\n")).unwrap();
    e.until("restored again", || read(pol) == ok, 10);
    assert_eq!(pend().len(), 1);
    assert_eq!(e.call("decide", json!({"id": d["id"], "option": "apply"}))["text"].as_str().map(|t| t.contains("apply")), Some(true));
    e.until("approved job runs", || f("projects/gd/work/ran").exists(), 20);
    assert!(read(pol).contains("evil"));

    // new, deleted and symlinked files; a check edited just before it is run
    let chk = "projects/gd/acceptance/c1.sh";
    assert_eq!(e.call("guard", json!({"op": "pause", "min": 5}))["text"].as_str().map(|t| t.contains("paused")), Some(true));
    std::fs::write(f(chk), "exit 1\n").unwrap();
    assert_eq!(e.call("guard", json!({"op": "accept"}))["changes"], 1);
    std::fs::write(f(chk), "exit 0\n").unwrap();
    let r = e.call("accept.run", json!({"project": "gd"}));
    assert_eq!(r["results"][0]["passed"], false, "the approved check ran: {r}");
    std::fs::write(f("projects/gd/acceptance/c2.sh"), "exit 0\n").unwrap();
    std::fs::remove_file(f("prompts/CORE.md")).unwrap();
    std::fs::remove_file(f("projects/gd/charter.md")).unwrap();
    std::fs::write(f("elsewhere"), "x").unwrap();
    std::os::unix::fs::symlink(f("elsewhere"), f("projects/gd/charter.md")).unwrap();
    e.until("all back", || !f("projects/gd/acceptance/c2.sh").exists() && read("prompts/CORE.md").len() > 100 && f("projects/gd/charter.md").symlink_metadata().map_or(false, |m| m.is_file()), 10);
    assert_eq!(read("elsewhere"), "x");

    // hq.toml: not reloaded, not applied; invalid policy: restored without a decision
    let toml = read("hq.toml");
    std::fs::write(f("hq.toml"), toml.replace("enabled = true", "enabled = false")).unwrap();
    e.until("hq.toml restored", || read("hq.toml") == toml, 10);
    assert!(e.call("guard", json!({}))["text"].as_str().unwrap().contains("active"));
    let (n, ok) = (pend().len(), read(pol));
    std::fs::write(f(pol), "priority: [").unwrap();
    e.until("invalid policy restored", || read(pol) == ok, 10);
    assert_eq!(pend().len(), n);
    // a CEO change cancels the proposals made against the older version
    std::fs::write(f(pol), format!("{ok}# note\n")).unwrap();
    e.until("proposal", || pend().len() == n + 1 && read(pol) == ok, 10);
    assert!(e.call("project.set", json!({"project": "gd", "action": "budget", "value": "0.44"}))["text"].is_string());
    assert_eq!(pend().len(), n);
    // secrets are never stored
    assert_eq!(e.col("SELECT COUNT(*)||'' FROM guarded WHERE content IS NOT NULL AND path LIKE '%.env'"), ["0"]);
}

/// Dream: the day's failure becomes a KPDB entry (the kernel checks the cited sessions), it reaches the next brief of
/// another agent, a third observation wakes the planner, and the holding shares proven entries through a CEO decision.
#[test]
fn dream_builds_known_problem_db() {
    let hm = (chrono::Utc::now() - chrono::Duration::minutes(2)).with_timezone(&chrono_tz::Europe::Paris).format("%H:%M").to_string();
    let e = setup_with("dream", 50, 65536, "", "", &["system"], &[]);
    e.project("dr", "bot", "");
    e.script("dr", "bot", "cp \"$HQ_SESSION_DIR/BRIEF.md\" \"$HQ_PROJECT-$HQ_TASK.brief\" 2>/dev/null || true\nho worked\n");
    let t = e.create_task("dr", "parse the frobnicator feed");
    e.wait(t, |t| t["status"] == "review", 30);
    let ok = e.sessions(t)[0]["id"].as_str().unwrap().to_string();
    // three failed sessions of the day
    let c = e.db();
    let n = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    for i in 1..=3 {
        c.execute("INSERT INTO sessions(id,project_id,agent_id,role,status,queued_at,started_at,ended_at,exit_reason) VALUES(?1,'dr','dr.bot','executor','interrupted',?2,?2,?2,'frobnicator timeout')", rusqlite::params![format!("BAD{i}"), n]).unwrap();
    }
    e.script("dr", "scholar", &format!(r#"B="$HQ_SESSION_DIR/BRIEF.md"
grep -q 'SBAD1' "$B"; grep -q 'frobnicator timeout' "$B"; grep -q 'S{ok}' "$B"
! hq kpdb add --problem "x" --cause c --fix f --evidence S{ok}
! hq kpdb add --problem "x" --cause c --fix f --evidence SNOPE
! hq kpdb add --problem "x" --cause c --fix f --evidence SBAD1 --proof SBAD2
hq kpdb add --problem "frobnicator feed times out" --cause "no retry" --fix "retry twice" --evidence SBAD1
hq kpdb add --problem "Frobnicator feed times out" --cause "no retry" --fix "retry twice" --evidence SBAD2
hq kpdb seen 1 --evidence SBAD2
hq kpdb seen 1 --evidence SBAD3
! hq study add --title t --body b --url https://example.org
! hq kpdb share 1
hq kpdb list | grep -q 'K1|draft|seen 3'
hq kpdb fix 1 --fix "retry twice with backoff" --proof S{ok}
ho dreamt
"#));
    std::fs::create_dir_all(e.root.join("projects/hq/agents")).unwrap();
    e.script("hq", "scholar", "grep -q 'K1|dr|seen 3' \"$HQ_SESSION_DIR/BRIEF.md\"\nhq kpdb share 1\nho shared\n");
    c.execute("UPDATE agents SET runtime='script' WHERE project_id='hq'", []).unwrap();
    let cfg = e.root.join("hq.toml");
    let toml = std::fs::read_to_string(&cfg).unwrap() + &format!("\n[growth]\ndream_at = \"{hm}\"\n");
    std::fs::write(&cfg, toml).unwrap();
    e.until("project dream", || e.col("SELECT status FROM sessions WHERE role='dream' AND project_id='dr'") == ["ok"], 30);
    assert_eq!(e.col("SELECT id||'|'||status||'|'||scope||'|'||body FROM knowledge"), ["1|verified|project|Cause: no retry | Fix: retry twice with backoff"]);
    assert_eq!(e.col("SELECT to_agent FROM messages WHERE from_id='kpdb'"), ["dr.planner"]);
    e.until("holding dream", || e.col("SELECT status FROM sessions WHERE role='dream' AND project_id='hq'") == ["ok"], 30);
    assert_eq!(e.col("SELECT kind FROM decisions WHERE kind='promotion'"), ["promotion"]);
    // the next task on the subject gets the entry; one dream per day
    let t2 = e.create_task("dr", "retry the frobnicator feed");
    e.wait(t2, |t| t["status"] == "review", 30);
    let b = std::fs::read_to_string(PathBuf::from(e.sessions(t2)[0]["dir"].as_str().unwrap()).join("BRIEF.md")).unwrap();
    assert!(b.contains("frobnicator feed times out — Cause: no retry"), "{b}");
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(e.col("SELECT project_id FROM sessions WHERE role='dream' ORDER BY queued_at").len(), 2);
}

/// Study: only when nothing is queued, one at a time, capped per day; its notes are sourced drafts that the project sees.
#[test]
fn study_when_idle_and_strategy_route() {
    let e = setup("study", 50, 65536, "[growth]\nstudy = true\nstudy_per_day = 2\nstudy_every_min = 0.0");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "st", "--roles", "planner", "--runtime", "script"]).0, 0);
    e.script("st", "planner", "ho planned\n");
    e.script("st", "scholar", "! hq study add --title t --body b --url ftp://x\n! hq kpdb add --problem p --cause c --fix f --evidence S1\nhq study add --title \"zorglub API limits\" --body \"60 calls a minute\" --url https://example.org/doc\nho studied\n");
    let p = e.root.join("projects/st/policy.yaml");
    let y = std::fs::read_to_string(&p).unwrap().replace("  planner: [local]", "  planner: [local]\n  strategy: [local]");
    std::fs::write(&p, y).unwrap();
    // a daily timer gives the planner the strategy route
    let c = e.db();
    c.execute("INSERT INTO events(ts,type,project_id,payload) VALUES(?1,'timer.fired','st','{\"name\":\"planner_daily\"}')", [chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)]).unwrap();
    e.until("strategy queued", || e.col("SELECT route FROM sessions WHERE role='planner' AND status='queued'") == ["strategy"], 20);
    std::thread::sleep(Duration::from_secs(1));
    assert!(e.col("SELECT id FROM sessions WHERE role='study'").is_empty(), "no study while paused or while work is queued");
    assert_eq!(e.hq(&["resume-all"]).0, 0);
    e.until("two studies", || e.col("SELECT status FROM sessions WHERE role='study' AND project_id='st'") == ["ok", "ok"], 40);
    let dir = e.col("SELECT dir FROM sessions WHERE role='planner' AND route='strategy'")[0].clone();
    assert!(std::fs::read_to_string(PathBuf::from(dir).join("BRIEF.md")).unwrap().contains("STRATEGY SESSION"));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(e.col("SELECT id FROM sessions WHERE role='study'").len(), 2, "daily cap");
    assert_eq!(e.col("SELECT DISTINCT status||'|'||scope||'|'||evidence FROM knowledge WHERE tags='study'"), ["draft|project|https://example.org/doc"]);
    let first: Vec<String> = e.col("SELECT s.role FROM sessions s WHERE s.started_at IS NOT NULL ORDER BY s.started_at, s.queued_at LIMIT 1");
    assert_eq!(first, ["planner"]);
}

/// Telegram (fake Bot API): strangers and wrong codes are ignored, the one-time code pairs one private chat, text goes to
/// the chosen agent, decisions are answered by button (never protected files), answers of agents come back.
#[test]
fn telegram_pairing_chat_decisions() {
    use std::io::{BufRead, Read, Write};
    use std::sync::{Arc, Mutex};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let updates: Arc<Mutex<Vec<Value>>> = Default::default();
    let sent: Arc<Mutex<Vec<Value>>> = Default::default();
    let (u2, s2) = (updates.clone(), sent.clone());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (u, st) = (u2.clone(), s2.clone());
            std::thread::spawn(move || {
                let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                let (mut first, mut len) = (String::new(), 0usize);
                r.read_line(&mut first).unwrap();
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) < 3 {
                        break;
                    }
                    if let Some(v) = h.to_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut b = vec![0; len];
                r.read_exact(&mut b).unwrap();
                let b: Value = serde_json::from_slice(&b).unwrap_or_default();
                let res = if first.contains("/getUpdates") {
                    std::thread::sleep(Duration::from_millis(100));
                    let off = b["offset"].as_i64().unwrap_or(0);
                    json!(u.lock().unwrap().iter().filter(|x| x["update_id"].as_i64().unwrap() >= off).cloned().collect::<Vec<_>>())
                } else if first.contains("/getMe") {
                    json!({"username": "fake_bot"})
                } else {
                    if first.contains("/sendMessage") {
                        st.lock().unwrap().push(b);
                    }
                    json!(true)
                };
                let body = json!({"ok": true, "result": res}).to_string();
                let mut s = s;
                let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            });
        }
    });
    let e = setup_with("tg", 50, 65536, &format!("[telegram]\napi = \"{url}\"\nevery_ms = 200"), "", &["system"], &[(".env", "TELEGRAM_BOT_TOKEN=123:SECRET\n")]);
    let n = std::cell::Cell::new(0);
    let push = |mut v: Value| {
        n.set(n.get() + 1);
        v["update_id"] = json!(n.get());
        updates.lock().unwrap().push(v);
    };
    let msg = |from: i64, t: &str| push(json!({"message": {"from": {"id": from}, "chat": {"id": from, "type": "private"}, "text": t}}));
    let got = |t: &str| sent.lock().unwrap().iter().any(|m| m["text"].as_str().unwrap_or("").contains(t));
    e.until("cos", || !e.col("SELECT id FROM agents WHERE id='hq.cos'").is_empty(), 10);
    assert_eq!(e.hq(&["agent", "runtime", "hq.cos", "script"]).0, 0);
    e.script("hq", "cos", "hq msg send --to ceo \"Bonjour du CoS\"\nho answered");
    let (code, out) = e.hq(&["telegram"]);
    let link = out.trim().rsplit('=').next().unwrap().to_string();
    assert!(code == 0 && out.contains("https://t.me/fake_bot?start="), "{out}");
    msg(666, "/start nope");
    msg(666, "hello");
    msg(42, &format!("/start {link}"));
    e.until("paired", || got("Canal HQ relié"), 15);
    msg(666, &format!("/start {link}"));
    msg(666, "/pause");
    push(json!({"message": {"from": {"id": 42}, "chat": {"id": -5, "type": "group"}, "text": "/pause"}}));
    msg(42, "Salut, ça avance ?");
    e.until("answer of the CoS", || got("[hq.cos] Bonjour du CoS"), 30);
    assert!(!e.root.join("var/PAUSED").exists());
    assert_eq!(e.col("SELECT body FROM messages WHERE from_kind='ceo'"), ["Salut, ça avance ?"]);
    // decisions: button applied; a protected-file decision has no button and refuses a forged one
    e.project("demo", "bot", "true");
    let c = e.db();
    for k in ["question", "guard"] {
        c.execute("INSERT INTO decisions(project_id,asked_by,kind,question,options,deadline,status) VALUES('demo','kernel',?1,'Go '||?1||' ?','[\"oui\",\"non\"]','2099-01-01T00:00:00Z','pending')", [k]).unwrap();
    }
    e.until("decisions sent", || got("Go question ?") && got("Go guard ?"), 15);
    {
        let s = sent.lock().unwrap();
        let find = |t: &str| s.iter().find(|m| m["text"].as_str().unwrap_or("").contains(t)).cloned().unwrap();
        assert_eq!(find("Go question ?")["reply_markup"]["inline_keyboard"][1][0]["callback_data"], "d:1:1");
        assert!(find("Go guard ?")["reply_markup"].is_null());
        assert!(s.iter().all(|m| m["chat_id"] == 42), "only the paired chat receives anything");
    }
    let press = |from: i64, d: &str| push(json!({"callback_query": {"id": "x", "from": {"id": from}, "data": d, "message": {"chat": {"id": from, "type": "private"}}}}));
    press(666, "d:1:0");
    press(42, "d:1:1");
    press(42, "d:2:0");
    e.until("answered", || got("« non » enregistré") && got("se prend dans la WUI"), 15);
    assert_eq!(e.col("SELECT status||':'||COALESCE(answer,'') FROM decisions ORDER BY id"), ["answered:non", "pending:"]);
    msg(42, "/p demo");
    e.until("project chosen", || got("au chef de « demo »"), 15);
    msg(42, "/pause");
    e.until("paused", || e.root.join("var/PAUSED").exists(), 15);
    assert!(!std::fs::read_to_string(e.root.join("daemon.log")).unwrap().contains("SECRET"));
    assert!(e.hq(&["telegram"]).1.contains("paired"));
}

/// Policy `chat_agent`: the CEO talks to the planner (session `lead`) although the project has a mission agent;
/// `--deep` takes the `strategy` route when the policy has one.
#[test]
fn chat_agent_policy_and_deep_strategy() {
    let e = setup("chatag", 50, 65536, "");
    assert_eq!(e.hq(&["pause-all"]).0, 0);
    assert_eq!(e.hq(&["project", "new", "ca", "--roles", "planner", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["agent", "add", "ca", "web", "--runtime", "script"]).0, 0);
    assert_eq!(e.hq(&["agent", "mode", "ca.web", "mission"]).0, 0);
    assert!(e.hq(&["chat", "--project", "ca", "hello"]).1.contains("sent to ca.web"));
    let p = e.root.join("projects/ca/policy.yaml");
    let y = std::fs::read_to_string(&p).unwrap().replace("  planner: [local]", "  planner: [local]\n  strategy: [local]") + "\nchat_agent: planner\n";
    std::fs::write(&p, y).unwrap();
    assert!(e.hq(&["chat", "--project", "ca", "--deep", "hello"]).1.contains("sent to ca.planner (deep thinking)"));
    assert_eq!(e.col("SELECT route FROM sessions WHERE agent_id='ca.planner' AND role='lead'"), ["strategy"]);
}
