#!/usr/bin/env python3
"""PASS: every `- Qn:` of the charter is answered by a cited note (`answers: Q1, Q2`)."""
import re, sys; sys.path.insert(0, __import__('os').path.dirname(__file__))
from _lib import notes, valid, questions
qs = questions(); covered = set()
for n in notes():
    t = n.read_text()
    if valid(t):
        for line in re.findall(r'^answers:\s*(.+)$', t, re.M | re.I):
            covered |= {x.strip().upper() for x in line.split(',')}
miss = [q for q in qs if q.upper() not in covered]
print(('PASS' if qs and not miss else 'FAIL') + f' coverage: {len(qs) - len(miss)}/{len(qs)} questions' + (f' (missing {", ".join(miss)})' if miss else ''))
sys.exit(0 if qs and not miss else 1)
