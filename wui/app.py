"""HQ-OS WUI — FastAPI + Jinja2 + htmx, no JS build. Talks ONLY to the kernel API (/api/kernel/*), never to SQLite.
The kernel starts it (blue :9010 / green :9011) with HQ_API, HQ_TOKEN, HQ_ROOT, and proxies it on / after the CEO login.
Hierarchy: holding board (/) → company page (/p/<id>: org chart, lead chat, tasks, sessions, business UI) → session (/s/<id>)."""
import html
import json
import mimetypes
import os
import re
from pathlib import Path

import time

import httpx
from markdown_it import MarkdownIt

import narrate
from fastapi import FastAPI, Form, Request
from fastapi.responses import HTMLResponse, JSONResponse, RedirectResponse, Response
from fastapi.staticfiles import StaticFiles
from fastapi.templating import Jinja2Templates
from markupsafe import Markup

API = os.environ.get('HQ_API', 'http://127.0.0.1:9100')
TOKEN = os.environ.get('HQ_TOKEN', '')
ROOT = Path(os.environ.get('HQ_ROOT', Path.home() / 'hqos'))
HERE = Path(__file__).parent
ROLE_LABEL = {'planner': 'Chef de projet', 'critic': 'Contrôle qualité', 'gardener': 'Mémoire', 'cos': 'Chief of Staff', 'synthesizer': 'Synthèse'}
MD = MarkdownIt('commonmark', {'html': False, 'linkify': False}).enable('table')
DOC_EXT = ('.md', '.yaml', '.yml', '.toml', '.txt', '.json', '.jsonl', '.py', '.sh', '.csv')
SECRET_HINTS = ('.env', 'secret', 'credential', 'token', '.key', '.pem', 'id_rsa')

app = FastAPI(title='HQ-OS WUI', docs_url=None, redoc_url=None, openapi_url=None)
app.mount('/static', StaticFiles(directory=HERE / 'static'), name='static')
T = Jinja2Templates(directory=HERE / 'templates')
http = httpx.Client(timeout=120)


def transcript_html(md):
    """transcript.md (written by the kernel) → small safe HTML: thinking, tool calls, results, model text."""
    out, blocks = [], re.split(r'\n{2,}(?=\*\*|> |<small>)', md or '')
    for b in blocks:
        b = b.strip()
        if not b:
            continue
        e = html.escape(b)
        e = re.sub(r'~~~\n(.*?)\n~~~', lambda m: f'<pre>{m.group(1)}</pre>', e, flags=re.S)
        e = re.sub(r'^&gt; \*réflexion\* (.*)$', r'<div class="think">\1</div>', e, flags=re.M)
        e = re.sub(r'^\*\*→ (.+?)\*\* `(.*)`$', r'<div class="call">→ \1 <span class="mut">\2</span></div>', e, flags=re.M)
        e = re.sub(r'^\*\*← (.+?)\*\*', r'<div class="res"><small class="mut">← \1</small>', e, flags=re.M)
        if '<div class="res">' in e:
            e += '</div>'
        e = re.sub(r'^\*\*modèle\*\* : ', '<div class="say">', e, flags=re.M)
        if '<div class="say">' in e:
            e += '</div>'
        e = re.sub(r'&lt;small&gt;(.*?)&lt;/small&gt;', r'<small class="mut num">\1</small>', e)
        out.append(f'<div class="step">{e}</div>')
    return Markup('\n'.join(out))


_models = {'t': 0, 'v': []}


def models():
    """Model list (aliases, prices) from the kernel, cached 60 s: used to label `ds_pro` as « DeepSeek V4 Pro · payant »."""
    if time.time() - _models['t'] > 60:
        try:
            _models['v'], _models['t'] = view('usage', days=1)['models'], time.time()
        except Exception:
            pass
    return _models['v']


T.env.filters.update(
    money=lambda x: f'${(x or 0):.3f}', short=lambda s, n=16: narrate.when(s), when=narrate.when,
    modelname=lambda a: narrate.model_label(a, models()), exitfr=lambda r: narrate.EXIT_FR.get(r or '', r or ''),
    fr=lambda st: narrate.STATUS_FR.get(st or '', st or ''), roledoes=lambda r: narrate.ROLE_DOES.get(r, ''),
    md=lambda t: Markup(MD.render(t or '')), dur=lambda s: narrate.duration(s.get('started_at'), s.get('ended_at')) if s.get('ended_at') else 'en cours',
    tok=lambda n: '' if n is None else (f'{n / 1e6:.2f} M' if n >= 1e6 else (f'{n / 1e3:.0f} k' if n >= 1e3 else str(n))),
    fromjson=lambda s: json.loads(s) if isinstance(s, str) and s else (s or []),
    role=lambda name: ROLE_LABEL.get(name, 'Exécutant'), rolelabel=lambda r: narrate.ROLE_LABEL.get(r or '', r or ''), transcript=transcript_html,
    pct=lambda a, b: 0 if not b else max(0, min(100, round(100 * (a or 0) / b))))


class KernelError(Exception):
    pass


def k(cmd, **body):
    """POST /api/kernel/<cmd>; raises KernelError with the kernel's message."""
    try:
        r = http.post(f'{API}/api/kernel/{cmd}', json=body, headers={'Authorization': f'Bearer {TOKEN}'})
    except httpx.HTTPError as e:
        raise KernelError(f'noyau injoignable : {e}')
    j = r.json() if r.headers.get('content-type', '').startswith('application/json') else {'error': r.text}
    if r.status_code >= 400:
        raise KernelError(j.get('error', str(r.status_code)))
    return j


def view(name, **kw):
    return k('view', name=name, **kw)


def badges():
    try:
        pf = view('portfolio')
        return {'decisions': pf['decisions'], 'threads': pf.get('threads_open', 0)}
    except KernelError:
        return {}


def page(request, tpl, **ctx):
    return T.TemplateResponse(request, tpl, {'nav': ctx.pop('nav', tpl.split('.')[0]), 'badges': badges(), **ctx})


def done(request, text, back):
    """htmx: inline result; plain form: redirect back."""
    if request.headers.get('hx-request'):
        return HTMLResponse(f'<span class="flash">{html.escape(text)}</span>')
    return RedirectResponse(back, status_code=303)


@app.exception_handler(KernelError)
async def kernel_error(request, e):
    if request.headers.get('hx-request'):
        return HTMLResponse(f'<span class="flash bad">{html.escape(str(e))}</span>')
    return page(request, 'error.html', error=str(e), nav='')


@app.get('/healthz')
def healthz():
    return {'ok': True}


# ---------- holding board ----------
@app.get('/', response_class=HTMLResponse)
def board(request: Request):
    return page(request, 'board.html', pf=view('portfolio'), dec=view('decisions'), nav='board')


@app.post('/directive')
def directive_any(request: Request, agent: str = Form(...), body: str = Form(...)):
    project, _, _ = agent.partition('.')
    target = None if agent.endswith('.*') else agent
    return done(request, k('directive', project=project, agent=target, body=body)['text'], '/')


@app.post('/p/{pid}/set')
def project_set(request: Request, pid: str, action: str = Form(...), value: str = Form('')):
    r = k('project.set', project=pid, action=action, value=value or None)
    return done(request, r['text'], '/' if action == 'delete' else request.headers.get('referer', f'/p/{pid}'))


@app.post('/decisions/{did}')
def decide(request: Request, did: int, option: str = Form(...)):
    return done(request, k('decide', id=did, option=option)['text'], '/decisions')


@app.get('/decisions', response_class=HTMLResponse)
def decisions(request: Request):
    return page(request, 'decisions.html', d=view('decisions'))


# ---------- company page ----------
TABS = [('board', 'Tableau de bord'), ('mission', 'Mission'), ('chat', 'Chef de projet'), ('tasks', 'Tâches'), ('sessions', 'Sessions'),
        ('knowledge', 'Connaissance'), ('threads', 'Threads'), ('biz', 'Métier'), ('admin', 'Administration')]


def order_milestones(ms):
    """Current activity first: the active milestone, then the planned ones (next first), then the finished ones from the
    most recent to the oldest."""
    rank = {'active': 0, 'planned': 1}
    return sorted(ms, key=lambda m: (rank.get(m.get('status'), 2), m.get('ord', 0) if m.get('status') == 'planned' else -(m.get('ord') or m.get('id') or 0)))


@app.get('/p/{pid}', response_class=HTMLResponse)
def project(request: Request, pid: str, tab: str = '', q: str = '', kind: str = '', status: str = '', agent: str = '', archived: str = ''):
    p = view('project', project=pid, q=q, kind=kind, status=status)
    act = []  # collapse runs of identical failed sessions (same agent, no handoff) into one line ×n
    for x in p.get('activity', []):
        x['n'] = 1
        if act and x['status'] != 'ok' and act[-1]['status'] == x['status'] and act[-1]['agent_id'] == x['agent_id'] and act[-1].get('task_id') == x.get('task_id'):
            act[-1]['n'] += 1
            act[-1]['cost_usd'] = (act[-1]['cost_usd'] or 0) + (x['cost_usd'] or 0)
            continue
        act.append(x)
    p['activity'] = act
    p['milestones'] = order_milestones(p.get('milestones', []))
    if not tab:  # mission-driven company: the Mission tab is the front page
        tab = 'mission' if any(a.get('mode') == 'mission' for a in p.get('agents', [])) else 'board'
    chat = view('chat', project=pid, limit=200 if archived else 60, archived=bool(archived)) if tab == 'chat' else None
    prog = view('progress', project=pid) if tab == 'mission' else None
    return page(request, 'project.html', p=p, pid=pid, tab=tab, tabs=TABS, q=q, kind=kind, status=status, agent=agent, chat=chat, prog=prog, nav='board', show_archived=bool(archived))


@app.get('/p/{pid}/chat/log', response_class=HTMLResponse)
def project_chat_log(request: Request, pid: str, archived: str = ''):
    return T.TemplateResponse(request, 'chat_log.html', {'c': view('chat', project=pid, limit=200 if archived else 60, archived=bool(archived)), 'peer': 'Chef de projet', 'show_archived': bool(archived)})


@app.post('/p/{pid}/chat/archive')
def project_chat_archive(pid: str, keep: int = Form(0)):
    k('chat.archive', project=pid, keep=keep)
    return RedirectResponse(f'/p/{pid}?tab=chat', status_code=303)


@app.post('/p/{pid}/chat')
def project_chat(request: Request, pid: str, body: str = Form(...), deep: str = Form('')):
    k('chat', project=pid, body=body, deep=bool(deep))
    return project_chat_log(request, pid) if request.headers.get('hx-request') else RedirectResponse(f'/p/{pid}?tab=chat', status_code=303)


@app.get('/p/{pid}/t/{tid}', response_class=HTMLResponse)
def task(request: Request, pid: str, tid: int):
    t = k('task.show', id=tid, project=pid)
    p = view('project', project=pid)
    return page(request, 'task.html', t=t, pid=pid, p=p, sessions=[s for s in p['sessions'] if s.get('task_id') == tid], nav='board')


@app.get('/s/{sid}', response_class=HTMLResponse)
def session(request: Request, sid: str):
    return page(request, 'session.html', s=view('session', id=sid), nav='board')


@app.post('/p/{pid}/directive')
def directive(request: Request, pid: str, body: str = Form(...), agent: str = Form('')):
    return done(request, k('directive', project=pid, body=body, agent=agent or None)['text'], f'/p/{pid}')


@app.post('/p/{pid}/milestone')
def milestone(request: Request, pid: str, id: int = Form(...)):
    return done(request, k('milestone.activate', project=pid, id=id)['text'], f'/p/{pid}')


@app.post('/p/{pid}/accept')
def accept(request: Request, pid: str):
    return done(request, k('accept.run', project=pid)['text'].replace('\n', ' · '), f'/p/{pid}')


@app.post('/p/{pid}/kb/{kid}/{action}')
def kb_action(request: Request, pid: str, kid: int, action: str):
    if action not in ('archive', 'promote', 'pin', 'unpin', 'verify'):
        raise KernelError(f'action inconnue {action}')
    return done(request, k(f'kb.{action}', id=kid, project=pid)['text'], f'/p/{pid}?tab=knowledge')


@app.post('/agent/{aid}/{action}')
def agent_action(request: Request, aid: str, action: str):
    return done(request, k('agent.set', id=aid, action=action)['text'], request.headers.get('referer', '/'))


@app.get('/p/{pid}/doc', response_class=HTMLResponse)
def doc(pid: str, path: str):
    """A project document rendered for the modal viewer (markdown → HTML, other text as code). Read-only, no secrets."""
    base = (ROOT / 'projects' / pid).resolve()
    f = (base / path).resolve()
    low = path.lower()
    if base not in f.parents or not f.is_file() or not low.endswith(DOC_EXT) or any(h in low for h in SECRET_HINTS):
        return HTMLResponse('<p class="bad">Document introuvable ou non lisible ici.</p>', status_code=404)
    raw = f.read_bytes()[:400_000].decode('utf-8', 'replace')
    st = f.stat()
    head = f'<div class="doc-meta"><code>{html.escape(path)}</code> · {st.st_size // 1024 + 1} Ko · modifié {narrate.when(time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(st.st_mtime)))}</div>'
    body = MD.render(raw) if low.endswith('.md') else f'<pre>{html.escape(raw)}</pre>'
    return HTMLResponse(head + f'<div class="md">{body}</div>')


@app.get('/p/{pid}/biz/{path:path}')
def business(pid: str, path: str = 'index.html'):
    """Business UI: static files generated by the project in work/dashboard/ (HTML, JSON; no server code)."""
    base = (ROOT / 'projects' / pid / 'work' / 'dashboard').resolve()
    f = (base / (path or 'index.html')).resolve()
    if base not in f.parents or not f.is_file():
        return Response('not found', status_code=404)
    return Response(f.read_bytes(), media_type=mimetypes.guess_type(f.name)[0] or 'application/octet-stream',
                    headers={'Content-Security-Policy': "default-src 'self' 'unsafe-inline'; connect-src 'self'"})


# ---------- Chief of Staff ----------
@app.get('/chat', response_class=HTMLResponse)
def chat(request: Request, archived: str = ''):
    return page(request, 'chat.html', c=view('chat', limit=200 if archived else 60, archived=bool(archived)), show_archived=bool(archived))


@app.get('/chat/log', response_class=HTMLResponse)
def chat_log(request: Request, archived: str = ''):
    return T.TemplateResponse(request, 'chat_log.html', {'c': view('chat', limit=200 if archived else 60, archived=bool(archived)), 'peer': 'Chief of Staff', 'show_archived': bool(archived)})


@app.post('/chat/archive')
def chat_archive(keep: int = Form(0)):
    k('chat.archive', keep=keep)
    return RedirectResponse('/chat', status_code=303)


@app.post('/chat')
def chat_send(request: Request, body: str = Form(...), deep: str = Form('')):
    k('chat', body=body, deep=bool(deep))
    return chat_log(request) if request.headers.get('hx-request') else RedirectResponse('/chat', status_code=303)


# ---------- threads ----------
@app.get('/threads', response_class=HTMLResponse)
def threads(request: Request):
    return page(request, 'threads.html', th=k('thread.show'), pf=view('portfolio'))


@app.post('/threads')
def thread_open(request: Request, question: str = Form(...), project: str = Form('global'), participants: list[str] = Form([]),
                deadline_h: float = Form(6), auto: str = Form('')):
    r = k('thread.open', question=question, project=project, participants=','.join(participants), deadline_h=deadline_h, auto=bool(auto))
    return done(request, r['text'], '/threads' if project == 'global' else f'/p/{project}?tab=threads')


# ---------- new company ----------
@app.get('/new', response_class=HTMLResponse)
def new(request: Request, template: str = 'research'):
    t = view('templates')
    cur = next((x for x in t['templates'] if x['name'] == template), t['templates'][0] if t['templates'] else None)
    return page(request, 'new.html', t=t, cur=cur)


@app.post('/new')
def new_post(request: Request, slug: str = Form(...), template: str = Form('generic'), name: str = Form(''),
             charter: str = Form(''), milestones: str = Form(''), priority: int = Form(3), budget: float = Form(0.5),
             resources: str = Form(''), executor: str = Form(''), agents: str = Form(''), runtime: str = Form('pi')):
    k('project.new', slug=slug.strip(), template=template, name=name or None, charter=charter or None,
      milestones=milestones or None, priority=priority, budget=budget, resources=resources,
      executor=executor or None, agents=agents or None, runtime=runtime)
    return RedirectResponse(f'/p/{slug.strip()}', status_code=303)


# ---------- library, system ----------
@app.get('/library', response_class=HTMLResponse)
def library(request: Request, q: str = '', collection: str = ''):
    hits = k('lib.search', q=q, collection=collection or None, k=12)['text'] if q else ''
    return page(request, 'library.html', lib=view('collections', collection=collection), q=q, collection=collection, hits=hits)


@app.post('/library/import')
def library_import(request: Request, dir: str = Form(...), collection: str = Form(...), tags: str = Form('')):
    return done(request, k('lib.import', dir=dir, collection=collection, tags=tags)['text'], '/library')


@app.get('/system', response_class=HTMLResponse)
def system(request: Request, all: str = '', project: str = ''):
    ms = models()
    ev = narrate.events(view('events', limit=300, all=bool(all))['events'], ms)
    if project:
        ev = [e for e in ev if e['project'] == project]
    au = [narrate.audit_line(a) for a in view('audit', limit=60)['audit']]
    try:
        maint = view('maintenance')
    except Exception:  # older kernel: the page must not break
        maint = None
    return page(request, 'system.html', s=view('system'), m=maint, wui=k('wui.status'), ev=ev[:80], au=au, all=all, project=project,
                projects=sorted({e['project'] for e in ev if e['project']}))


# ---------- resources: credits, consumption, model routing ----------
ROUTE_ROLES = [('planner', 'Chef de projet'), ('critic', 'Contrôle qualité'), ('executor', 'Exécutants'), ('lead', 'Chat avec vous'),
               ('gardener', 'Mémoire (nuit)'), ('unblock', 'Déblocage (après un échec)')]


def route_presets(ms):
    """Choices offered per role: local only, then each paid model with local as fallback."""
    out = [('local', 'Local seul · gratuit')]
    for m in ms:
        if m['paid']:
            out.append((f"{m['alias']},local", f"{narrate.model_label(m['alias'], ms)} → repli local"))
    return out


@app.get('/resources', response_class=HTMLResponse)
def resources(request: Request, days: int = 7):
    u = view('usage', days=days)
    ms = u['models']
    flash = min((m for m in ms if m['paid']), key=lambda m: m['price_in'], default=None)
    rows, totals = {}, {}
    for r in u['by_model']:
        rows.setdefault(r['project_id'], []).append(r)
        t = totals.setdefault(r['project_id'], {'usd': 0, 'tin': 0, 'tout': 0, 'local_tok': 0, 'paid_tok': 0})
        t['usd'] += r['usd'] or 0
        t['tin'] += r['tin'] or 0
        t['tout'] += r['tout'] or 0
        paid = next((m['paid'] for m in ms if m['alias'] == r['model']), False)
        t['paid_tok' if paid else 'local_tok'] += (r['tin'] or 0) + (r['tout'] or 0)
        if not paid and flash:  # what the same tokens would have cost on the cheapest paid model
            t['saved'] = t.get('saved', 0) + ((r['tin'] - (r['tcached'] or 0)) * flash['price_in'] + (r['tcached'] or 0) * flash['price_cached'] + r['tout'] * flash['price_out']) / 1e6
    hours = {}
    for c in u['compute']:
        hours.setdefault(c['project_id'], {})[c['model']] = c['hours']
    # stacked daily bars: one segment per project
    dayset = sorted({d['day'] for d in u['by_day']})
    projs = sorted({d['project_id'] for d in u['by_day']})
    grid = {(d['day'], d['project_id']): d['usd'] or 0 for d in u['by_day']}
    mx = max([sum(grid.get((d, p), 0) for p in projs) for d in dayset] + [u['total_cap'], 0.01])
    cap = view('capacity')
    return page(request, 'resources.html', cap=cap, u=u, rows=rows, totals=totals, hours=hours, dayset=dayset, projs=projs, grid=grid, mx=mx,
                roles=ROUTE_ROLES, presets=route_presets(ms), days=days, nav='resources')


@app.post('/resources/budget')
def resources_budget(request: Request, scope: str = Form(...), usd: str = Form(...)):
    r = k('hq.set', key='budget', value=usd) if scope == 'holding' else k('project.set', project=scope, action='budget', value=usd)
    return done(request, r['text'], '/resources')


@app.post('/resources/route')
def resources_route(request: Request, project: str = Form(...), role: str = Form(...), models: str = Form('')):
    return done(request, k('project.set', project=project, action='route', value=f'{role}={models}')['text'], '/resources')


@app.post('/resources/peak')
def resources_peak(request: Request, resource: str = Form(...), windows: str = Form('')):
    return done(request, k('hq.set', key=f'peak.{resource}', value=windows or ' ')['text'], '/resources')


@app.post('/system/pause')
def pause(request: Request, action: str = Form(...)):
    return done(request, k('pause_all' if action == 'pause' else 'resume_all')['text'], request.headers.get('referer', '/'))


@app.post('/system/wui')
def wui(request: Request, action: str = Form(...), sha: str = Form('')):
    r = k('wui.rollback') if action == 'rollback' else k('wui.deploy', sha=sha)
    return done(request, r['text'], '/system')


@app.get('/api/portfolio')
def api_portfolio():
    return JSONResponse(view('portfolio'))
