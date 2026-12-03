#!/bin/sh
# WUI smoke test: main pages answer 200 and carry the data-hq-wui marker. HQ_WUI_URL = base URL of the candidate.
set -e
T=$(mktemp)
trap 'rm -f "$T"' EXIT
U=${HQ_WUI_URL:-http://127.0.0.1:9010}
for p in / /decisions /chat /threads /new /library /system /healthz; do
  code=$(curl -s -o $T -w '%{http_code}' "$U$p")
  [ "$code" = 200 ] || { echo "FAIL $p → $code"; head -c 300 $T; exit 1; }
  [ "$p" = /healthz ] || grep -q data-hq-wui $T || { echo "FAIL $p: no data-hq-wui marker"; exit 1; }
done
P=$(curl -s "$U/api/portfolio" | python3 -c 'import json,sys; p=json.load(sys.stdin)["projects"]; print(p[0]["project"]["id"] if p else "")')
if [ -n "$P" ]; then
  for t in board mission chat tasks sessions knowledge threads biz admin; do
    code=$(curl -s -o /dev/null -w '%{http_code}' "$U/p/$P?tab=$t"); [ "$code" = 200 ] || { echo "FAIL /p/$P?tab=$t → $code"; exit 1; }
  done
fi
echo "PASS smoke"
