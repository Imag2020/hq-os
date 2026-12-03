#!/bin/sh
# PASS when work/ has at least one commit besides the initial one (example check; replace it).
n=$(git rev-list --count HEAD 2>/dev/null || echo 0)
[ "$n" -ge 2 ] && { echo "PASS work_committed ($n commits)"; exit 0; }
echo "FAIL work_committed: no deliverable committed yet"; exit 1
