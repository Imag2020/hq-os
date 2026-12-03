#!/usr/bin/env python3
"""PASS: work/STATE_OF_THE_ART.md cites ≥ 10 distinct valid documents."""
import pathlib, sys; sys.path.insert(0, __import__('os').path.dirname(__file__))
from _lib import valid
p = pathlib.Path('STATE_OF_THE_ART.md')
n = len(valid(p.read_text())) if p.exists() else 0
print(('PASS' if n >= 10 else 'FAIL') + f' sota: {n} distinct cited documents')
sys.exit(0 if n >= 10 else 1)
