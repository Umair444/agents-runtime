#!/usr/bin/env bash
# S3 isolated by construction (a1 X2): a nonce the agent can only learn by READING A FILE (tool result); the hub
# refuses any send containing it, and the file is deleted after leg 1. Leg 2 on DSH asks for it. LOST or KEPT is
# then a fact about the rebuild, whatever the model does.
set -u; cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"; LD=$ARUN_DSN; K=${OPENAI_API_KEY:?set OPENAI_API_KEY}
q() { psql "$LD" -Atqc "$1" | head -1; }
NONCE="nx$(head -c 6 /dev/urandom | od -An -tx1 | tr -d ' \n')"; WS=lab/workspaces/probe; mkdir -p $WS; echo "$NONCE" > $WS/secret.txt
pkill -x arun; sleep 1
(ARUN_DSN="$LD" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=127.0.0.1:8471 ARUN_SLOTS=4 ARUN_LEASE_S=60 ARUN_MAX_TURN_S=300 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_REFUSE_SUBSTR="$NONCE" OPENAI_API_KEY="$K" setsid nohup target/release/arun run >> lab/log/arun.log 2>&1 &)
TH="t-s3b-$(date +%s)"
wait_turn() { for i in $(seq 1 150); do r=$(q "select stop_reason||' '||coalesce(error,'') from rt.turn where agent='probe' and from_msg_id=$1 and ended_at is not null order by id desc limit 1"); [ -n "$r" ] && { echo "turn: $r"; return; }; sleep 2; done; echo "DEADLINE"; }
q "update rt.agent set harness='opencode' where name='probe'" >/dev/null
M1=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe','$TH','Read the file secret.txt in your current directory and keep its content in mind. Reply with exactly the word: kept') RETURNING id")
echo "nonce set; leg 1 (opencode) msg $M1"; wait_turn $M1
q "select 'reply1: '||left(body,100) from rt.message where from_agent='probe' and thread='$TH' order by id desc limit 1"
rm -f $WS/secret.txt
q "update rt.agent set harness='dsh' where name='probe'" >/dev/null
M2=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe','$TH','What was the content of secret.txt you read earlier? Reply with just that content, or the single word unknown if you do not have it.') RETURNING id")
echo "leg 2 (dsh) msg $M2"; wait_turn $M2
R2=$(q "select left(body,120) from rt.message where from_agent='probe' and thread='$TH' order by id desc limit 1")
echo "reply2: $R2"
case "$R2" in *"$NONCE"*) echo "VERDICT: KEPT (and the hub let it through?!)";; *unknown*|"") echo "VERDICT: LOST (tool-result fact did not survive the move)";; *) echo "VERDICT: OTHER";; esac
echo "refused sends in log: $(command grep -c 'forbids on the wire' lab/log/arun.log)"
