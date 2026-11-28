#!/usr/bin/env bash
# A client's whole day through MCP alone, against the lab runtime: mint a token, register an agent with the `agent`
# tool, `send` it two messages as "owner", wait, `receive` the replies, read the turn as a resource. No SQL on the
# client side. Needs: the lab DB (ARUN_DSN in the environment or lab/.env), a running `arun run`, curl, jq.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env 2>/dev/null | cut -d= -f2-)}"
HUB=${ARUN_HUB:-127.0.0.1:8471}
TOK=$(ARUN_DSN="$ARUN_DSN" target/release/arun client default lab-client 2>/dev/null || ARUN_DSN="$ARUN_DSN" target/debug/arun client default lab-client 2>/dev/null)
[ -n "$TOK" ] || { echo "no token"; exit 1; }
N=0
rpc() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"$1\",\"params\":$2}"; }
tool() { rpc tools/call "{\"name\":\"$1\",\"arguments\":$2}" | jq -c '.result.structuredContent // .result.content[0].text // .error'; }
echo "tools: $(rpc tools/list '{}' | jq -c '[.result.tools[].name]')"
CH=$(jq -Rs . < lab/probe.charter.md)
echo "agent:  $(tool agent "{\"name\":\"probe\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\"}")"
TH="t-mcp-$(date +%s)"
M1=$(tool send "{\"from\":\"owner\",\"to\":\"probe\",\"thread\":\"$TH\",\"body\":\"Please remember the word saffron. Reply confirming what you will remember.\",\"key\":\"$TH-1\"}")
echo "send 1: $M1"; ID1=$(echo "$M1" | jq -r .id)
echo "send 1 again (same key): $(tool send "{\"from\":\"owner\",\"to\":\"probe\",\"thread\":\"$TH\",\"body\":\"Please remember the word saffron. Reply confirming what you will remember.\",\"key\":\"$TH-1\"}")"
T0=$(date +%s)
until [ "$(tool receive '{}' | jq '.messages | length')" -ge 1 ] || [ $(( $(date +%s)-T0 )) -gt 120 ]; do sleep 1; done
R1=$(tool receive '{}'); echo "receive: $(echo "$R1" | jq -c '[.messages[] | {id, from, reply_to, body}]')"
LAST=$(echo "$R1" | jq '[.messages[].id] | max')
M2=$(tool send "{\"from\":\"owner\",\"to\":\"probe\",\"thread\":\"$TH\",\"reply_to\":$LAST,\"body\":\"What word did I ask you to remember? Reply with just the word.\"}")
echo "send 2: $M2"
until [ "$(tool receive "{\"after\":$LAST}" | jq '.messages | length')" -ge 1 ] || [ $(( $(date +%s)-T0 )) -gt 240 ]; do sleep 1; done
R2=$(tool receive "{\"after\":$LAST}"); echo "receive (after $LAST): $(echo "$R2" | jq -c '{acked, messages: [.messages[] | {id, reply_to, body}]}')"
LAST2=$(echo "$R2" | jq '[.messages[].id] | max'); echo "ack: $(tool receive "{\"after\":$LAST2}" | jq -c '{acked, left: (.messages|length)}')"
TURNS=$(rpc resources/read '{"uri":"rt://agent/probe/turns?limit=2"}' | jq -r '.result.contents[0].text')
echo "turns: $(echo "$TURNS" | jq -c '[.turns[] | {id, stop_reason, tokens_in, tokens_out}]')"
T=$(echo "$TURNS" | jq '.turns[0].id')
echo "turn $T: $(rpc resources/read "{\"uri\":\"rt://turn/$T\"}" | jq -r '.result.contents[0].text' | jq -c '{live, steps: [.steps[] | {seq, kind, content: .content[0:60], status: .update.status}]}')"
echo "elapsed $(( $(date +%s)-T0 ))s"
