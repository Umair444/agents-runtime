#!/usr/bin/env bash
# Two arms from design review K1/K2.
#   K1: a credential over its DAILY cap must hold mail, not quarantine it: daily_token_cap=1, two agents on the shared
#       credential, max_attempts=2. Expect `held` turns, NO quarantined row, and both spans run once the cap is raised.
#   K2: a harness that reaches a model by another route (opencode pointed at its own free provider, no key) must be
#       seen: the turn ends with model output and ZERO rt.call rows, and the runtime marks it BYPASS.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
HUB=${ARUN_HUB:-127.0.0.1:8471}; GW=${ARUN_GATEWAY:-127.0.0.1:8480}; BIN=target/release/arun
q() { psql "$ARUN_DSN" -Atqc "$1"; }
start() { (ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=$HUB ARUN_GATEWAY=$GW ARUN_SLOTS=4 ARUN_LEASE_S=60 ARUN_MAX_TURN_S=300 ARUN_MAX_ATTEMPTS=2 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_ALLOW_PRIVATE_SERVERS=1 setsid nohup $BIN run >> lab/log/arun.log 2>&1 &); }
fuser -k ${HUB##*:}/tcp ${GW##*:}/tcp >/dev/null 2>&1; sleep 0.5; start; sleep 1
TOK=$(ARUN_DSN="$ARUN_DSN" $BIN client default lab-client 2>/dev/null)
N=0; rpc() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"$1\",\"params\":$2}"; }
tool() { rpc tools/call "{\"name\":\"$1\",\"arguments\":$2}" | jq -c '.result.structuredContent // .result.content[0].text // .error'; }
CH=$(jq -Rs . < lab/probe.charter.md); CH2=$(jq -Rs . < lab/probe2.charter.md)
q "UPDATE rt.message SET status='delivered', delivered_at=now(), delivery='{\"lab\":\"cleared\"}' WHERE to_agent IN ('probe','probe2') AND status='pending'" >/dev/null
echo "=== K1: daily cap 1 on the shared credential, two agents, max_attempts 2"
q "UPDATE rt.credential SET daily_token_cap = 1 WHERE tenant='default' AND name='openai'" >/dev/null
echo "agents: $(tool agent "{\"name\":\"probe\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\",\"servers\":[]}") $(tool agent "{\"name\":\"probe2\",\"charter\":$CH2,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\"}")"
q "UPDATE rt.agent SET turn_token_cap = NULL WHERE name IN ('probe','probe2')" >/dev/null
M1=$(tool send '{"from":"owner","to":"probe","body":"Reply with one word: one","thread":"t-k1"}' | jq -r .id); M2=$(tool send '{"from":"owner","to":"probe2","body":"Reply with one word: two","thread":"t-k1"}' | jq -r .id)
T0=$(date +%s); until [ "$(q "select count(*) from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='held'")" -ge 2 ] || [ -n "$(q "select 1 from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='quarantined'")" ] || [ $(( $(date +%s)-T0 )) -gt 120 ]; do sleep 2; done
echo "  turns on the two spans after $(( $(date +%s)-T0 ))s: $(q "select string_agg(agent||':'||stop_reason, ', ' order by id) from rt.turn where from_msg_id in ($M1,$M2)")"
echo "  quarantined rows: $(q "select count(*) from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='quarantined'")  (expected 0); refusals noted daily_cap: $(q "select count(*) from rt.call where status=402 and note='daily_cap' and at > now() - interval '3 minutes'")"
echo "  mail still pending (held, not lost): $(q "select count(*) from rt.message where id in ($M1,$M2) and status='pending'") of 2"
q "UPDATE rt.credential SET daily_token_cap = NULL WHERE tenant='default' AND name='openai'" >/dev/null
# the hold lasts ten minutes by design; the arm shortens it by ending the hold rows early
q "UPDATE rt.turn SET ended_at = ended_at - interval '11 minutes' WHERE from_msg_id in ($M1,$M2) and stop_reason='held'" >/dev/null
T0=$(date +%s); until [ "$(q "select count(*) from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='end_turn'")" -ge 2 ] || [ $(( $(date +%s)-T0 )) -gt 150 ]; do sleep 2; done
echo "  after the cap is raised: $(q "select string_agg(agent||':'||stop_reason, ', ' order by id) from rt.turn where from_msg_id in ($M1,$M2) and id > (select max(id) from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='held')")  → $([ "$(q "select count(*) from rt.turn where from_msg_id in ($M1,$M2) and stop_reason='end_turn'")" -ge 2 ] && echo GREEN || echo RED)"
echo "=== K2: a credentialed harness reaching a model by another route (opencode pointed at a local stub provider, not the gateway)"
fuser -k 8490/tcp >/dev/null 2>&1; (setsid nohup python3 lab/stub_provider.py 8490 >/dev/null 2>&1 &); sleep 0.5
echo "agent -> opencode-stub: $(tool agent '{"name":"probe","harness":"opencode-stub","model":"gpt-5.4-nano"}')"
M3=$(tool send '{"from":"owner","to":"probe","body":"Reply with one word: three","thread":"t-k2"}' | jq -r .id)
T0=$(date +%s); until [ -n "$(q "select 1 from rt.turn where from_msg_id<=$M3 and to_msg_id>=$M3 and agent='probe' and ended_at is not null")" ] || [ $(( $(date +%s)-T0 )) -gt 200 ]; do sleep 2; done
TID=$(q "select id from rt.turn where from_msg_id<=$M3 and to_msg_id>=$M3 and agent='probe' order by id desc limit 1")
echo "  turn $TID: $(q "select stop_reason||' | gateway calls '||(select count(*) from rt.call where turn_id=$TID)||' | '||coalesce(error,'(no error text)') from rt.turn where id=$TID")"
echo "  reply: $(q "select left(body,40) from rt.message where from_agent='probe' and thread='t-k2' order by id desc limit 1")"
echo "  alert on the wire to the sender: $(q "select left(body,110) from rt.message where from_agent='arun' and to_agent='owner' and thread='arun-bypass-probe' and reply_to=$M3 order by id desc limit 1")"
echo "  → $(q "select case when error like 'BYPASS%' and exists (select 1 from rt.message where from_agent='arun' and thread='arun-bypass-probe' and reply_to=$M3) then 'GREEN (detected and said on the wire)' else 'RED (silent)' end from rt.turn where id=$TID")"
q "UPDATE rt.agent SET harness='opencode' WHERE name='probe'" >/dev/null; fuser -k 8490/tcp >/dev/null 2>&1
