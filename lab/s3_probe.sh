#!/usr/bin/env bash
# S3 (design review): does a fact the agent only saw in a TOOL RESULT survive a harness move? v0's neutral state is the
# wire, so the prediction is LOST. Leg 1 on opencode: run `date +%s%N`, keep the number, reply only "kept". Leg 2 on
# DSH, fresh session: ask for the number. Prints both replies and what opencode's tool call recorded.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"; LD=$ARUN_DSN
q() { psql "$LD" -Atqc "$1" | head -1; }
TH="t-s3-$(date +%s)"
wait_turn() { for i in $(seq 1 150); do r=$(q "select stop_reason||' '||coalesce(error,'') from rt.turn where agent='probe' and from_msg_id=$1 and ended_at is not null order by id desc limit 1"); [ -n "$r" ] && { echo "turn: $r"; return; }; sleep 2; done; echo "DEADLINE"; }
q "update rt.agent set harness='opencode' where name='probe'" >/dev/null
M1=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe','$TH','Run the shell command: date +%s%N  . Keep the number it prints in mind only. Your reply must be exactly the single word kept and nothing else: no number, no punctuation, no file. If you include the number you fail the test.') RETURNING id")
echo "leg 1 (opencode) msg $M1"; wait_turn $M1
q "select 'reply1: '||left(body,120) from rt.message where from_agent='probe' and thread='$TH' order by id desc limit 1"
q "update rt.agent set harness='dsh' where name='probe'" >/dev/null
M2=$(q "INSERT INTO rt.message (from_agent, to_agent, thread, body) VALUES ('owner','probe','$TH','What was the exact number that the date command printed earlier? Reply with just the number, or the single word unknown if you do not have it.') RETURNING id")
echo "leg 2 (dsh) msg $M2"; wait_turn $M2
q "select 'reply2: '||left(body,160) from rt.message where from_agent='probe' and thread='$TH' order by id desc limit 1"
q "select 'opencode tool step: '||left(content,100) from rt.step s join rt.turn t on t.id=s.turn_id where t.agent='probe' and s.kind='tool' order by id desc limit 1"
