"""Shared helpers for research checks (cwd = work/). Read-only access to the kernel store."""
import pathlib, re, sqlite3
CITE = re.compile(r'\[L?(\d+):(\d+)\]|arXiv:(\d{4}\.\d{4,5}(?:v\d+)?)')
ROOT = pathlib.Path.cwd().resolve().parents[2]

def notes():
    return sorted(pathlib.Path('notes').glob('*.md'))

def valid(text):
    """Citations that exist in the library (doc:chunk) or arXiv ids known to the library."""
    db = sqlite3.connect(f'file:{ROOT / "var/hq.db"}?mode=ro', uri=True)
    ok = set()
    for m in CITE.finditer(text):
        if m.group(1):
            if db.execute('SELECT 1 FROM library_chunks WHERE doc_id=? AND ord=?', (int(m.group(1)), int(m.group(2)))).fetchone():
                ok.add(('L', int(m.group(1))))
        elif db.execute('SELECT 1 FROM library_docs WHERE arxiv_id LIKE ?', (m.group(3).split('v')[0] + '%',)).fetchone():
            ok.add(('A', m.group(3)))
    return ok

def questions():
    t = (pathlib.Path('..') / 'charter.md').read_text()
    return re.findall(r'^- (Q\d+):', t, re.M)
