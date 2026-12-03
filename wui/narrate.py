"""Plain-French narration of kernel data for the CEO: model aliases, session outcomes, events and audit lines.
Pure functions over the kernel's JSON (no I/O), so they are testable without the kernel."""
import json
from datetime import datetime
from zoneinfo import ZoneInfo

TZ = ZoneInfo('Europe/Paris')
ROLE_LABEL = {'planner': 'Chef de projet', 'critic': 'Contrôle qualité', 'gardener': 'Mémoire', 'cos': 'Chief of Staff',
              'synthesizer': 'Synthèse', 'lead': 'Chef de projet (chat)', 'thread': 'Concertation', 'executor': 'Exécutant', 'core': 'Agent à mission'}
ROLE_DOES = {'planner': 'découpe le jalon en tâches et les assigne', 'critic': 'relit chaque livraison et l’accepte ou la renvoie',
             'gardener': 'trie la mémoire et écrit le digest de la nuit', 'executor': 'réalise les tâches qui lui sont assignées',
             'lead': 'répond à vos messages', 'thread': 'donne sa position dans une concertation', 'synthesizer': 'synthétise une concertation'}
EXIT_FR = {'handoff accepted': 'terminée · compte-rendu accepté', 'exited without accepted handoff': 'arrêtée sans compte-rendu valide',
           'kernel restart': 'interrompue par un redémarrage', 'runtime exited with error, no handoff': 'erreur du moteur, pas de compte-rendu', 'inactivity': 'arrêtée : inactive trop longtemps',
           'time budget': 'arrêtée : temps maximum atteint', 'context hard limit': 'arrêtée : contexte saturé'}
STATUS_FR = {'ok': 'terminée', 'interrupted': 'interrompue', 'failed': 'échec', 'killed': 'tuée', 'running': 'en cours', 'queued': 'en file',
             'done': 'terminé', 'active': 'en cours', 'planned': 'prévu', 'ready': 'prête', 'review': 'en revue', 'blocked': 'bloquée',
             'draft': 'brouillon', 'cancelled': 'annulée', 'paused': 'en pause', 'stopped': 'arrêté'}


def when(ts, fmt='%d/%m %H:%M'):
    """UTC ISO → Paris local time."""
    if not ts:
        return ''
    try:
        return datetime.fromisoformat(ts.replace('Z', '+00:00')).astimezone(TZ).strftime(fmt)
    except ValueError:
        return ts[:16].replace('T', ' ')


def duration(a, b):
    try:
        s = (datetime.fromisoformat(b.replace('Z', '+00:00')) - datetime.fromisoformat(a.replace('Z', '+00:00'))).total_seconds()
    except (AttributeError, ValueError):
        return ''
    return f'{int(s)} s' if s < 90 else f'{round(s / 60)} min'


def model_label(alias, models):
    """`ds_pro` → `DeepSeek V4 Pro · payant`; `local` → `Local · gratuit`."""
    m = next((x for x in models if x['alias'] == alias), None)
    if not alias:
        return '—'
    if not m:
        return alias
    if not m.get('paid'):
        return 'Local · gratuit' if alias == 'local' else f'{alias} · local gratuit'
    name = m['model'].replace('deepseek', 'DeepSeek').replace('-v', ' V').replace('-', ' ').title().replace('Deepseek', 'DeepSeek')
    return f'{name} · payant'


def short(agent):
    return (agent or '').split('.', 1)[-1]


def _p(e):
    try:
        return json.loads(e.get('payload') or '{}')
    except ValueError:
        return {}


def event_line(e, models):
    """→ (level, text) with level in ok/info/warn/bad/mut."""
    t, p = e['type'], _p(e)
    who = short(e.get('agent_id')) or 'kernel'
    role = ROLE_LABEL.get(e.get('s_role') or '', '')
    task = f"T{e['task_id']} « {e.get('task_title') or ''} »" if e.get('task_id') else ''
    m = model_label(p.get('model') or e.get('s_model'), models)
    if t == 'session.started':
        return 'mut', f'{who} ({role}) démarre une session{" sur " + task if task else ""} — {m}'
    if t == 'session.ended':
        r = EXIT_FR.get(p.get('reason', ''), p.get('reason', ''))
        return ('ok' if p.get('status') == 'ok' else 'warn'), f'{who} ({role}) : session {r}{" — " + task if task else ""}'
    if t == 'task.ready':
        return 'info', f'{task} prête pour {who}' + (f' (nouvel essai n°{p["retry"]})' if p.get('retry') else '')
    if t == 'task.done':
        return 'ok', f'{who} a livré {task} → contrôle qualité'
    if t == 'task.reviewed':
        return 'ok', f'Contrôle qualité de {task} : {(p.get("note") or "")[:220]}'
    if t == 'review.failed':
        return 'warn', f'Livraison {task} renvoyée : {(p.get("note") or p.get("reason") or "")[:220]}'
    if t == 'task.blocked':
        return 'bad', f'{task} bloquée : {p.get("reason", "")}'
    if t == 'budget.exceeded':
        sc = 'la holding' if p.get('scope') == 'total' else 'la société'
        return 'warn', f'Crédit du jour de {sc} épuisé : appel {m} de {who} refusé'
    if t == 'budget.changed':
        return 'info', f'Crédit modifié : ${p.get("usd")}/jour'
    if t == 'human.needed':
        return 'warn', f'Arbitrage demandé (décision n°{p.get("decision")})'
    if t == 'ceo.answer':
        return 'info', f'Vous avez tranché la décision n°{p.get("decision")} : « {p.get("answer")} »'
    if t == 'ceo.directive':
        return 'info', f'Directive envoyée à {who}'
    if t == 'milestone.changed':
        return 'ok', f'Jalon n°{p.get("active")} activé'
    if t == 'acceptance.changed':
        cs = ', '.join(f'{c["check"]} {"✔" if c["passed"] else "✘"}' for c in p.get('checks', []))
        return ('ok' if p.get('improved') else 'warn'), f'Checks : {cs}'
    if t == 'project.created':
        return 'ok', f'Société créée (modèle {p.get("template")})'
    if t == 'project.deleted':
        return 'bad', 'Société supprimée'
    if t == 'project.stuck':
        return 'bad', f'Aucun progrès après {p.get("sessions_without_progress")} sessions'
    if t == 'agent.paused':
        return 'warn', f'{who} mis en pause : {p.get("reason", "")}'
    if t == 'context.hard':
        return 'warn', f'{who} : contexte saturé, session clôturée'
    if t == 'msg.to':
        return 'mut', f'Message de {short(p.get("from"))}'
    if t == 'notify':
        return 'mut', f'Notification : {p.get("subject", "")}'
    if t == 'timer.fired':
        return 'mut', f'Routine déclenchée : {p.get("name") or p.get("timer") or ""}'
    if t.startswith('thread.'):
        return 'info', ('Concertation ouverte' if t == 'thread.opened' else 'Concertation synthétisée') + (f' : {p.get("question", "")[:120]}' if p.get('question') else '')
    if t.startswith('wui.'):
        return ('bad' if 'failed' in t else 'info'), {'wui.deployed': 'Interface déployée', 'wui.rollback': 'Interface : retour à la version précédente',
                                                      'wui.deploy_failed': 'Déploiement de l’interface refusé'}.get(t, t) + (f' ({p.get("sha", "")[:7]})' if p.get('sha') else '')
    if t == 'kernel.error':
        return 'bad', f'Erreur noyau : {p.get("error", "")[:200]}'
    return 'mut', f'{t} {json.dumps(p, ensure_ascii=False)[:160]}'


def events(rows, models):
    """Narrate, then collapse consecutive repeats (same text) into one line ×n."""
    out = []
    for e in rows:
        lvl, txt = event_line(e, models)
        if out and out[-1]['text'] == txt and out[-1]['project'] == e.get('project_id'):
            out[-1]['n'] += 1
            out[-1]['first'] = e['ts']
            continue
        out.append({'ts': e['ts'], 'first': e['ts'], 'n': 1, 'level': lvl, 'text': txt, 'project': e.get('project_id'),
                    'session': e.get('session_id'), 'task': e.get('task_id'), 'type': e['type']})
    return out


AUDIT_FR = {'task.create': 'a créé la tâche', 'task.update': 'a modifié la tâche', 'task.review': 'a relu', 'agent.add': 'a ajouté l’agent',
            'agent.set': 'a changé l’état de l’agent', 'agent.runtime': 'a changé le moteur de l’agent', 'project.new': 'a créé la société',
            'project.set': 'a réglé la société', 'decide': 'a tranché', 'chat': 'a écrit à', 'pause_all': 'a tout mis en pause',
            'resume_all': 'a tout relancé', 'wui.deploy': 'a déployé l’interface', 'hq.set': 'a modifié la configuration',
            'directive': 'a envoyé une directive', 'kb.add': 'a ajouté une connaissance', 'state.set': 'a écrit l’état',
            'milestone.activate': 'a activé le jalon', 'thread.open': 'a ouvert une concertation', 'thread.post': 'a pris position'}


def audit_line(a):
    actor, _, sid = (a.get('actor') or '').partition('@')
    who = 'Vous' if actor == 'ceo' else ('Le noyau' if actor == 'kernel' else f'{short(actor)} ({ROLE_LABEL.get(a.get("s_role") or "", "agent")})')
    detail = a.get('detail') or ''
    if a.get('action') == 'task.update' and '{' in detail:
        head, _, js = detail.partition(' ')
        try:
            d = json.loads(js)
            detail = head + ' : ' + ', '.join(f'{k} → {v}' for k, v in d.items() if v not in (None, '') and k not in ('id', 'project'))
        except ValueError:
            pass
    return {'ts': a.get('ts'), 'who': who, 'what': AUDIT_FR.get(a.get('action'), a.get('action')), 'detail': detail,
            'project': a.get('s_project') or (actor.split('.')[0] if '.' in actor else ''), 'session': sid or None}
