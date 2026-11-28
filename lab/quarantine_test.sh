#!/usr/bin/env bash
# Poison span: restart the runtime with a short lease and ceiling, give probe2 a tool call that outlives them, and read
# what the lease rules do: three `expired` attempts, then `quarantined`, the row marked, the SENDER told. Restores the
# normal runtime at the end.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
K=${OPENAI_API_KEY:?set OPENAI_API_KEY}
q() { psql "$ARUN_DSN" -Atqc "$1"; }
start() { (ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=127.0.0.1:8471 ARUN_GATEWAY=${ARUN_GATEWAY:-127.0.0.1:8480} ARUN_ALLOW_PRIVATE_SERVERS=1 ARUN_SLOTS=4 ARUN_LEASE_S=${1:-60} ARUN_MAX_TURN_S=${2:-300} ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_CANCEL_GRACE_S=${3:-20} OPENAI_API_KEY="$K" setsid nohup target/release/arun run >> lab/log/arun.log 2>&1 &); }
pkill -x arun; until ! pgrep -x arun >/dev/null; do sleep 0.2; done
start 8 12 5; sleep 1
M=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe2','t-quar-$(date +%s)','Run the shell command: sleep 40 ; then reply with the word done.') RETURNING id")
echo "msg $M"; T0=$(date +%s)
until [ -n "$(q "select 1 from rt.turn where agent='probe2' and from_msg_id=$M and stop_reason='quarantined'")" ] || [ $(( $(date +%s)-T0 )) -gt 300 ]; do sleep 2; done; echo "waited $(( $(date +%s)-T0 ))s"
q "select 'turn '||id||': '||stop_reason||' '||coalesce(error,'')||' '||round(extract(epoch from ended_at-started_at),1)||'s' from rt.turn where agent='probe2' and from_msg_id=$M order by id"
q "select 'msg #'||id||' ['||status||'] delivery='||coalesce(delivery::text,'-') from rt.message where id=$M"
q "select 'alert #'||id||' '||from_agent||'->'||to_agent||' reply_to='||coalesce(reply_to::text,'-')||' '||left(body,120) from rt.message where from_agent='arun' order by id desc limit 1"
pkill -x arun; until ! pgrep -x arun >/dev/null; do sleep 0.2; done; start; sleep 1; pgrep -x arun >/dev/null && echo "runtime back on normal lease"
