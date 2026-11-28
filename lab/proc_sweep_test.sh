#!/usr/bin/env bash
# A dead runtime's IDLE harness processes (no live lease) must still be killed by its successor, and their gateway
# tokens revoked (design review J1). Flow: a turn runs and ends; the harness process stays warm; the runtime is
# SIGKILLed; a successor starts; after the orphan window no process of that group is alive and the token is revoked.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
HUB=${ARUN_HUB:-127.0.0.1:8471}; GW=${ARUN_GATEWAY:-127.0.0.1:8480}; BIN=target/release/arun
q() { psql "$ARUN_DSN" -Atqc "$1"; }
start() { (ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=$HUB ARUN_GATEWAY=$GW ARUN_SLOTS=4 ARUN_LEASE_S=60 ARUN_MAX_TURN_S=300 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_ALLOW_PRIVATE_SERVERS=1 setsid nohup $BIN run >> lab/log/arun.log 2>&1 &); }
fuser -k ${HUB##*:}/tcp ${GW##*:}/tcp >/dev/null 2>&1; sleep 0.5; start; sleep 1
TOK=$(ARUN_DSN="$ARUN_DSN" $BIN client default lab-client 2>/dev/null)
N=0; rpc() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"$1\",\"params\":$2}"; }
tool() { rpc tools/call "{\"name\":\"$1\",\"arguments\":$2}" | jq -c '.result.structuredContent // .result.content[0].text // .error'; }
echo "agent: $(tool agent '{"name":"probe","harness":"codex","model":"gpt-5.4-mini","credential":"openai","servers":[]}')  (codex: a wrapper and a binary, so a group with a grandchild)"
M=$(tool send '{"from":"owner","to":"probe","body":"Reply with one word: ok","thread":"t-sweep"}' | jq -r .id)
T0=$(date +%s); until [ -n "$(q "select 1 from rt.turn where agent='probe' and from_msg_id<=$M and to_msg_id>=$M and ended_at is not null")" ] || [ $(( $(date +%s)-T0 )) -gt 150 ]; do sleep 1; done
echo "turn: $(q "select stop_reason from rt.turn where agent='probe' and from_msg_id=$M order by id desc limit 1") (the harness process is now idle, warm)"
RT=$(pgrep -x arun); PG=$(q "select pgid from rt.proc where owner is not null order by started_at desc limit 1"); TK=$(q "select left(token,8) from rt.gateway_token where pgid=$PG and revoked_at is null")
echo "runtime $RT; harness pgid $PG; its group now: $(pgrep -g $PG | tr '\n' ' '); token ${TK:-none} live"
kill -9 $RT; sleep 1
echo "after SIGKILL of the runtime, group $PG alive: $(pgrep -g $PG | tr '\n' ' ' | sed 's/ *$//')  (PDEATHSIG reaches the direct child only)"
start; T0=$(date +%s); until [ -z "$(pgrep -g $PG)" ] || [ $(( $(date +%s)-T0 )) -gt 60 ]; do sleep 1; done
echo "successor up; group $PG alive after $(( $(date +%s)-T0 ))s: '$(pgrep -g $PG | tr '\n' ' ' | sed 's/ *$//')'  → $([ -z "$(pgrep -g $PG)" ] && echo SWEPT || echo STILL ALIVE)"
echo "token revoked: $(q "select revoked_at is not null from rt.gateway_token where pgid=$PG order by created_at desc limit 1")  rt.proc rows for the dead owner: $(q "select count(*) from rt.proc p where not exists (select 1 from rt.runtime r where r.id=p.owner and r.heartbeat_at > now() - interval '15 seconds')")"
echo "log: $(command grep -E 'dead runtime|orphan' lab/log/arun.log | tail -2 | cut -c1-160 | tr '\n' ';')"
