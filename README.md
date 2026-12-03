# HQ-OS

**A small operating system for autonomous AI agents, written in Rust.**
One kernel runs several long-lived projects. LLM agents do the work in short, bounded sessions, and a human stays in command.

> **Status: work in progress (development version).** It runs daily on two personal servers, but APIs, prompts and the
> database schema still change, there is no installer, and it has had no external security review. Not for production use.

## Why

Agent demos work for ten minutes. The hard part is the next three weeks: context fills up, the model forgets, a task loops,
the API bill grows, the process crashes, and the agent says "done" when it is not. HQ-OS handles these with
**deterministic code around the model**, not with a longer prompt. It is designed to stay useful with **small local models**.

| Problem | What the kernel does |
|---|---|
| Limited context | Compiles a short, budgeted brief for each session; warns at 80 %, closes cleanly at 93 % |
| Agents forget | Validated handoffs, checkpoints, and a searchable knowledge base |
| "It's done, trust me" | Evidence is required; work goes through a critic or executable acceptance checks |
| Cost | Per-project and global daily caps in the LLM gateway; falls back to the local model |
| Crashes | Salvages interrupted sessions; systemd watchdog, verified backups, always-on rescue page |
| Agents changing their own rules | CEO-owned files are fingerprinted, restored within seconds, and turned into a decision |
| Waiting for a human | Decisions carry a recommended option and a deadline |
| Same mistake twice | Nightly "dream" sessions feed a Known Problem Database; the kernel checks the cited sessions |

## Architecture

```
        Human: web UI · CLI · Telegram
                     │
┌────────────────────▼─────────────────────────────────┐
│ Kernel: one Rust binary (`hq`)                       │
│  API         server-side permissions per role        │
│  Scheduler   priorities, aging, live model slots     │
│  Compiler    deterministic, size-bounded briefs      │
│  Gateway     API keys, budgets, context guard, usage │
│  Growth      study when idle, dream at night         │
│  Guard       protected files, audit, maintenance     │
│  SQLite      the kernel is the only writer           │
└─────────┬──────────────────────────────┬─────────────┘
          │ starts                       │ OpenAI-compatible calls
   agent session (Pi or script)   llama.cpp and/or a paid API
   works in the project's own git repository
```

- **Two kinds of agents.** *Task* agents form a planner → executor → critic loop. *Mission* agents persist: they wake up,
  resume from their checkpoint, start async jobs and delegate to sub-agents.
- **Progress is measured** by acceptance checks (shell or Python, exit 0 = pass), not by what the agent says about itself.
- **Local first.** Slots and context size are read live from llama.cpp.

## What you can do with it

- Run several projects in parallel: research watch, data pipelines, software prototypes, content.
- Keep development and tests on a local model, and use a stronger paid model for strategy only, within a daily cap.
- Follow and steer it from a phone: chat with a project lead, answer decisions with buttons.
- Compare local models on real work instead of benchmarks.

## Code

| Path | Content |
|---|---|
| `kernel/src/` | The kernel, about 10,000 lines of Rust (tokio, axum, rusqlite) |
| `kernel/tests/e2e.rs` | 43 end-to-end tests, no GPU needed: fake LLM, scripted agents, fake Telegram API |
| `prompts/`, `templates/` | Role prompts and project templates |
| `wui/` | Web UI (FastAPI, Jinja2, htmx), a plain client of the kernel API |
| `deploy/` | Example configuration and systemd user unit |

```sh
cd kernel && cargo test             # needs git, python3 and pdftotext; ≥ 10 GB of free disk, or the disk alert changes one test
cargo build --release               # binary: target/release/hq
cp ../deploy/hq.toml.example ../hq.toml   # adapt it; secrets go in .env, never in hq.toml
./target/release/hq daemon --config ../hq.toml
```

Real agent sessions need the [Pi coding agent](https://www.npmjs.com/package/@earendil-works/pi-coding-agent) and an
OpenAI-compatible model server. Bind the API to localhost and put TLS in front of it. Agents run shell commands under the
daemon's Unix user, so **use a dedicated account or machine**.

Comments that mention `docs/…` refer to internal design notes that are not published. The e-mail script that
`notify.mailer` points to is not included either.

## What this project shows

Systems design for LLM agents: scheduling, resource and cost control, crash recovery, context engineering, permission
boundaries, human-in-the-loop decisions, and testing non-deterministic software with deterministic tests.

Designed and operated by [@Imag2020](https://github.com/Imag2020). The code was written with AI assistance (Claude Code).

## Français

HQ-OS est un petit système d'exploitation pour agents IA autonomes, écrit en Rust. Un noyau fait avancer plusieurs projets
en continu, avec des modèles locaux d'abord : budgets plafonnés, preuves exigées, reprise après panne, amélioration nocturne à partir
des échecs, et un humain qui garde la décision. **Version de développement, encore en évolution.**

## License

No license has been chosen yet: all rights reserved. Contact the author through GitHub for any use.
