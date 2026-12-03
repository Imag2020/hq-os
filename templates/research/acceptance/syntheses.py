#!/usr/bin/env python3
"""PASS: ≥ 3 notes in work/notes/, each citing ≥ 2 distinct documents of the library."""
import sys; sys.path.insert(0, __import__('os').path.dirname(__file__))
from _lib import notes, valid
good = [n.name for n in notes() if len(valid(n.read_text())) >= 2]
print(('PASS' if len(good) >= 3 else 'FAIL') + f' syntheses: {len(good)} cited notes ({", ".join(good[:5])})')
sys.exit(0 if len(good) >= 3 else 1)
