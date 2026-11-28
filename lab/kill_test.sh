#!/usr/bin/env bash
# Kill the runtime (SIGKILL) while a turn is live; read what the lease rules do. Prints a verdict per claim:
#   PDEATHSIG  the harness processes died with the runtime
#   ORPHAN     the dead owner's lease was ended by the next runtime's SQL expiry (not before orphan_s)
#   RETRY      the span was re-run by the new runtime and ended
#   ONCE       the recipient got exactly one reply for that span
set -u; T0S=$(date +%s)
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"; LD=$ARUN_DSN
K=${OPENAI_API_KEY:?set OPENAI_API_KEY}
q() { psql "$LD" -Atqc "$1" | head -1; }
start() {
  (ARUN_DSN="$LD" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=127.0.0.1:8471 ARUN_GATEWAY=${ARUN_GATEWAY:-127.0.0.1:8480} ARUN_ALLOW_PRIVATE_SERVERS=1 ARUN_SLOTS=4 \
   ARUN_LEASE_S=60 ARUN_MAX_TURN_S=300 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 OPENAI_API_KEY="$K" \
   setsid nohup target/release/arun run >> lab/log/arun.log 2>&1 &)
}
rm -f lab/workspaces/probe2/kill.txt
pgrep -x arun >/dev/null || start
MID=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe2','t-kill-$T0S','Kill test: first send me a one-line receipt saying you are on it; then write a file named kill.txt containing the word survived; then send me a second message saying you wrote it.') RETURNING id")
echo "msg $MID"
for i in $(seq 1 100); do T=$(q "select id from rt.turn where agent='probe2' and from_msg_id=$MID and ended_at is null"); [ -n "$T" ] && break; sleep 0.2; done
[ -n "$T" ] || { echo "FAIL: no live turn within 20s"; exit 1; }
for i in $(seq 1 100); do [ "$(q "select count(*) from rt.sent where turn_id=$T")" -ge 1 ] && break; sleep 0.2; done; echo "receipt sent by attempt $T: $(q "select count(*) from rt.sent where turn_id=$T") row(s)"; sleep 0.3
RT=$(pgrep -x arun); H=$(pgrep -f "opencode acp|dsh --profile acp|claude-agent-acp" | tr '\n' ' ')
echo "live turn $T; runtime pid $RT; harness pids: $H"
T0=$(date +%s)
kill -9 $RT
sleep 1.5
ALIVE=$(for p in $H; do kill -0 $p 2>/dev/null && echo $p; done | tr '\n' ' ')
[ -z "$ALIVE" ] && echo "PDEATHSIG ok: harnesses gone" || echo "PDEATHSIG FAIL: still alive: $ALIVE"
start
for i in $(seq 1 150); do E=$(q "select stop_reason||' '||coalesce(error,'')||' at +'||round(extract(epoch from ended_at)-$T0) from rt.turn where id=$T and ended_at is not null"); [ -n "$E" ] && break; sleep 1; done
echo "ORPHAN: turn $T ended: ${E:-NEVER within 150s}"
for i in $(seq 1 150); do R=$(q "select id||' '||stop_reason||' '||coalesce(error,'') from rt.turn where agent='probe2' and from_msg_id=$MID and id<>$T and ended_at is not null order by id desc limit 1"); [ -n "$R" ] && break; sleep 1; done
echo "RETRY: ${R:-NONE within 150s}"
N=$(q "select count(*) from rt.message where from_agent='probe2' and thread='t-kill-$T0S'")
echo "ONCE: $N reply row(s) on t-kill-1"; q "select id, left(body,160) from rt.message where from_agent='probe2' and thread='t-kill-$T0S'"
echo "FILE: $(cat lab/workspaces/probe2/kill.txt 2>&1)"
