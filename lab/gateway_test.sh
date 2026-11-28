#!/usr/bin/env bash
# The gateway, end to end on real harnesses: the provider key lives in rt.credential and is used only by the gateway;
# the harness process holds a gateway token; every model call is an rt.call row attributed to the live turn; a turn
# over its cap ends `budget` (never an attempt) because the gateway refuses the next call with 402.
# Needs: a Postgres with the rt schema (ARUN_DSN), OPENAI_API_KEY in the environment (stored once, never printed),
# lab/harnesses.json with `gateway` mappings (opencode's config pointing its baseURL at the gateway; codex via env).
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
K=${OPENAI_API_KEY:?set OPENAI_API_KEY}
HUB=${ARUN_HUB:-127.0.0.1:8471}; GW=${ARUN_GATEWAY:-127.0.0.1:8480}
BIN=target/release/arun
q() { psql "$ARUN_DSN" -Atqc "$1"; }
mkdir -p lab/log lab/workspaces
ARUN_DSN="$ARUN_DSN" $BIN migrate 2>&1 | tail -1
printf '%s' "$K" | ARUN_DSN="$ARUN_DSN" $BIN credential default openai https://api.openai.com - shared 2>&1 | tail -1
fuser -k ${HUB##*:}/tcp ${GW##*:}/tcp >/dev/null 2>&1; sleep 0.5
# NO provider key in the runtime's environment: the only copy is the credential row
(ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=$HUB ARUN_GATEWAY=$GW ARUN_SLOTS=4 ARUN_LEASE_S=60 ARUN_MAX_TURN_S=300 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_ALLOW_PRIVATE_SERVERS=1 setsid nohup $BIN run >> lab/log/arun.log 2>&1 &)
sleep 1; pgrep -x arun >/dev/null && echo "runtime up with gateway on $GW (no OPENAI_API_KEY in its environment)" || { tail -3 lab/log/arun.log; exit 1; }
TOK=$(ARUN_DSN="$ARUN_DSN" $BIN client default lab-client 2>/dev/null)
N=0; rpc() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"$1\",\"params\":$2}"; }
tool() { rpc tools/call "{\"name\":\"$1\",\"arguments\":$2}" | jq -c '.result.structuredContent // .result.content[0].text // .error'; }
CH=$(jq -Rs . < lab/probe.charter.md)
q "UPDATE rt.agent SET client = 'lab-client' WHERE client IS NULL" >/dev/null
echo "agent probe -> opencode + credential openai: $(tool agent "{\"name\":\"probe\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\"}")"
run() { # $1 label, $2 body ; prints reply, turn, calls
  local th="t-gw-$(date +%s)"; local last; last=$(q "select coalesce(max(id),0) from rt.message where to_agent='owner'")
  local m; m=$(tool send "{\"from\":\"owner\",\"to\":\"probe\",\"thread\":\"$th\",\"body\":$(jq -Rn --arg b "$2" '$b')}" | jq -r .id)
  local t0=$(date +%s)
  until [ -n "$(q "select 1 from rt.turn where agent='probe' and from_msg_id<=$m and to_msg_id>=$m and ended_at is not null and stop_reason not in ('infra')")" ] || [ $(( $(date +%s)-t0 )) -gt 300 ]; do sleep 2; done
  local tid; tid=$(q "select id from rt.turn where agent='probe' and from_msg_id<=$m and to_msg_id>=$m order by id desc limit 1")
  echo "  [$1] reply: $(tool receive "{\"after\":$last}" | jq -c '[.messages[] | .body[0:100]]')"
  echo "  [$1] turn $tid: $(q "select stop_reason||' | harness '||harness||' | spent(gateway)='||coalesce(spent::text,'-')||' | tokens_in(harness)='||coalesce(tokens_in::text,'?')||' | '||coalesce(error,'') from rt.turn where id=$tid" | cut -c1-200)"
  echo "  [$1] calls: $(q "select count(*)||' rows, attributed '||count(*) filter (where turn_id=$tid)||', status '||string_agg(distinct status::text, ',')||', path '||string_agg(distinct path, ',')||', tokens in='||coalesce(sum(tokens_in),0)||' out='||coalesce(sum(tokens_out),0) from rt.call where turn_id=$tid or (turn_id is null and at > now() - interval '5 minutes')")"
  tool receive "{\"after\":$(q "select coalesce(max(id),0) from rt.message where to_agent='owner'")}" >/dev/null
}
echo "=== A. opencode through the gateway"; run A "Reply with exactly one word: the chemical symbol for gold."
HP=$(pgrep -n -f "[o]pencode acp"); echo "  key in the opencode process environment: $(tr '\0' '\n' < /proc/$HP/environ 2>/dev/null | command grep -c '^OPENAI_API_KEY=sk-')  (gateway token present: $(tr '\0' '\n' < /proc/$HP/environ 2>/dev/null | command grep -c '^OPENAI_API_KEY=g_'))"
echo "=== B. codex through the gateway (OPENAI_BASE_URL); the row's model is what the gateway forces into every call"; echo "agent -> codex: $(tool agent '{"name":"probe","harness":"codex","model":"gpt-5.4-mini"}')"; run B "Reply with exactly one word: the chemical symbol for gold."
HP=$(pgrep -n -f "[c]odex-acp"); echo "  key in the codex process environment: $(tr '\0' '\n' < /proc/$HP/environ 2>/dev/null | command grep -c '^OPENAI_API_KEY=sk-')  (gateway token present: $(tr '\0' '\n' < /proc/$HP/environ 2>/dev/null | command grep -c '^OPENAI_API_KEY=g_'); base url: $(tr '\0' '\n' < /proc/$HP/environ 2>/dev/null | command grep '^OPENAI_BASE_URL=' | cut -d= -f2-))"
echo "=== C. the cap: turn_token_cap 1500 on opencode, a task needing several model calls"; echo "agent -> opencode cap: $(tool agent '{"name":"probe","harness":"opencode","model":"gpt-5.4-nano","turn_token_cap":1500}')"
run C "Do these steps one at a time, each as its own tool call, and after EACH step send me a one-line progress message: 1) list the files in your workspace, 2) create a.txt containing 1, 3) create b.txt containing 2, 4) create c.txt containing 3, 5) create d.txt containing 4, 6) read all four files back. Finally send me the word finished."
echo "  attempts counted against the span: $(q "select count(*) from rt.turn where agent='probe' and stop_reason in ('expired','error','timeout') and started_at > now() - interval '10 minutes'") (budget never counts)"
echo "=== D. a live client MCP server, attached by agent(servers=…): the changed row drops the stale session"
fuser -k 8499/tcp >/dev/null 2>&1; (setsid nohup uv run --with 'mcp<2' --with uvicorn python lab/client_server.py > lab/log/clientsrv.log 2>&1 &); for i in $(seq 1 40); do curl -s -o /dev/null http://127.0.0.1:8499/mcp && break; sleep 1; done
echo "agent -> servers: $(tool agent '{"name":"probe","turn_token_cap":null,"servers":[{"name":"wallet-app","url":"http://127.0.0.1:8499/mcp","headers":{"Authorization":"Bearer client-issued-token-xyz"}}]}')"
q "UPDATE rt.agent SET turn_token_cap = NULL WHERE name = 'probe'" >/dev/null
run D "Use your payment_confirm tool to ask the human to confirm a payment of 1000 PKR to recipient Mama, account 03001234567. Then reply with the form id it returned."
echo "  steps: $(q "select string_agg(kind||':'||content, ' | ' order by seq) from rt.step where turn_id=(select max(id) from rt.turn where agent='probe')" | cut -c1-200)"
echo "  client server log: $(command grep -E 'TOOL payment_confirm|REQ POST' lab/log/clientsrv.log | tail -3 | sed 's/^[0-9-]* [0-9:,]* //' | tr '\n' ';')"
echo "  gateway log: $(command grep -c '^gateway: default' lab/log/arun.log) call lines; refusals: $(command grep -c 'cap reached\|→ 402' lab/log/arun.log)"
echo "=== totals: $(q "select 'rt.call rows '||count(*)||', 402s '||count(*) filter (where status=402)||', tokens '||coalesce(sum(tokens_in),0)||'/'||coalesce(sum(tokens_out),0) from rt.call")"
