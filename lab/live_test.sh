#!/usr/bin/env bash
# 1.5/1.6 arms, zero spend (the model is lab/stub_provider.py). On its own ports: never the operator's 8471/8480.
#   L1 watching (1.6): a client subscribed to an agent's turns is told as the record changes and reads it
#      (lab/watch.py, a plain MCP client); a client of another tenant is told nothing.
#   L2 a key chain: a credential whose provider refuses (429) falls back to the next of its kind; both attempts are
#      rt.call rows on the credential that made them, and the agent's turn ends normally.
#   L3 a chain is refused at put when it names itself, a missing credential, or another kind.
#   L4 rt://harnesses lists every harness with the kind its gateway speaks.
#   L5 a provider that breaks its stream mid-answer: the call is noted `midstream`, the turn is never an attempt.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
HUB=127.0.0.1:8571; GW=127.0.0.1:8580; BIN=target/release/arun; OUT=lab/log/live; mkdir -p $OUT
q() { psql "$ARUN_DSN" -Atqc "$1"; }
stop() { fuser -k 8571/tcp 8580/tcp 8490/tcp 8491/tcp 8492/tcp >/dev/null 2>&1; }
stop; sleep 0.5
$BIN migrate >/dev/null 2>&1 || ARUN_DSN="$ARUN_DSN" $BIN migrate
(setsid nohup python3 lab/stub_provider.py 8490 >/dev/null 2>&1 &); (setsid nohup python3 lab/stub_provider.py 8491 429 >/dev/null 2>&1 &); (setsid nohup python3 lab/stub_provider.py 8492 drop >/dev/null 2>&1 &)
(ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=$HUB ARUN_GATEWAY=$GW ARUN_SLOTS=2 ARUN_LEASE_S=60 ARUN_MAX_TURN_S=120 ARUN_POLL_MS=100 ARUN_ALLOW_PRIVATE_SERVERS=1 setsid nohup $BIN run >> lab/log/arun.log 2>&1 &)
T0=$(date +%s); until curl -s -o /dev/null "http://$HUB/mcp" || [ $(( $(date +%s)-T0 )) -gt 10 ]; do sleep 0.2; done
TOK=$(ARUN_DSN="$ARUN_DSN" $BIN client default lab-client 2>/dev/null); OTHER=$(ARUN_DSN="$ARUN_DSN" $BIN client lab-other lab-other 2>/dev/null)
N=0; rpc() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"$1\",\"params\":$2}"; }
tool() { rpc tools/call "{\"name\":\"$1\",\"arguments\":$2}" | jq -c '.result.structuredContent // .result.content[0].text // .error'; }
verdict() { if [ "$1" = 1 ]; then echo "  $2: GREEN"; else echo "  $2: RED"; FAIL=1; fi; }
FAIL=0
q "UPDATE rt.message SET status='delivered', delivered_at=now(), delivery='{\"lab\":\"cleared\"}' WHERE to_agent='probe' AND status='pending'" >/dev/null
echo "=== L3: chains refused at put"
tool credential '{"name":"stub-b","base_url":"http://127.0.0.1:8490","secret":"lab"}' >/dev/null
tool credential '{"name":"stub-x","base_url":"http://127.0.0.1:8490","secret":"lab","kind":"anthropic"}' >/dev/null
SELF=$(tool credential '{"name":"stub-a","base_url":"http://127.0.0.1:8491","secret":"lab","fallback":["stub-a"]}')
MISS=$(tool credential '{"name":"stub-a","base_url":"http://127.0.0.1:8491","secret":"lab","fallback":["no-such"]}')
KIND=$(tool credential '{"name":"stub-a","base_url":"http://127.0.0.1:8491","secret":"lab","fallback":["stub-x"]}')
echo "  self: $SELF"; echo "  missing: $MISS"; echo "  kind: $KIND"
verdict "$(echo "$SELF$MISS$KIND" | command grep -c 'itself\|no such credential\|is kind anthropic' | awk '{print ($1>=1)}')" "itself"
for x in "$SELF" "$MISS" "$KIND"; do case "$x" in *stored*) FAIL=1; echo "  RED: a bad chain was stored: $x";; esac; done
echo "=== L2 + L1: probe on stub-a (refuses 429) -> stub-b; one client watches, another must see nothing"
echo "  put: $(tool credential '{"name":"stub-a","base_url":"http://127.0.0.1:8491","secret":"lab","fallback":["stub-b"]}')"
CH=$(jq -Rs . < lab/probe.charter.md)
echo "  agent: $(tool agent "{\"name\":\"probe\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"stub-a\",\"keep\":\"turn\"}")"
echo "  GET /mcp without a session: $(curl -s -o /dev/null -w '%{http_code}' "http://$HUB/mcp"); with one but no token: $(curl -s -o /dev/null -w '%{http_code}' -H 'Mcp-Session-Id: s_x' "http://$HUB/mcp")"
python3 lab/watch.py $HUB "$TOK" probe --once > $OUT/mine.jsonl 2>&1 & P1=$!
python3 lab/watch.py $HUB "$OTHER" probe > $OUT/other.jsonl 2>&1 & P2=$!
T0=$(date +%s); until [ -s $OUT/mine.jsonl ] && [ -s $OUT/other.jsonl ] || [ $(( $(date +%s)-T0 )) -gt 10 ]; do sleep 0.2; done
echo "  mine: $(head -1 $OUT/mine.jsonl)  other: $(head -1 $OUT/other.jsonl)"
M=$(tool send '{"from":"owner","to":"probe","body":"Reply with one word.","thread":"t-live"}' | jq -r .id)
T0=$(date +%s); until [ -n "$(q "select 1 from rt.turn where agent='probe' and from_msg_id<=$M and to_msg_id>=$M and ended_at is not null")" ] || [ $(( $(date +%s)-T0 )) -gt 120 ]; do sleep 1; done
TID=$(q "select id from rt.turn where agent='probe' and from_msg_id<=$M and to_msg_id>=$M order by id desc limit 1")
T0=$(date +%s); until ! kill -0 $P1 2>/dev/null || [ $(( $(date +%s)-T0 )) -gt 10 ]; do sleep 0.2; done
echo "  turn $TID: $(q "select stop_reason from rt.turn where id=$TID")"
echo "  calls: $(q "select string_agg(credential||':'||status||':'||coalesce(note,'-'), ', ' order by id) from rt.call where turn_id=$TID")"
verdict "$(q "select (count(*) filter (where credential='stub-a' and status=429 and note='fallback') >= 1 and count(*) filter (where credential='stub-b' and status=200) >= 1 and bool_and(credential<>'stub-a' or status=429))::int from rt.call where turn_id=$TID")" "L2 the chain fell back, each attempt on its own credential"
verdict "$(q "select (stop_reason='end_turn')::int from rt.turn where id=$TID")" "L2 the turn ended normally"
READS=$(jq -c "select(.turn==$TID) | [.live, [.steps[] | .kind]]" $OUT/mine.jsonl 2>/dev/null | tr '\n' ' ')
echo "  my reads of turn $TID: $READS"
verdict "$(jq -s "[.[] | select(.turn==$TID)] | (length >= 2) and (last.live == false)" $OUT/mine.jsonl | command grep -c true)" "L1 told as the turn ran and when it ended"
verdict "$(jq -r "select(.turn==$TID) | .steps[] | select(.kind==\"response\") | .content" $OUT/mine.jsonl | tr -d '\n' | command grep -c stub)" "L1 the reads carry the words"
verdict "$(jq -s "[.[] | select(.turn==$TID) | .thread] | any(. == \"t-live\")" $OUT/mine.jsonl | command grep -c true)" "L1 a turn names its thread"
verdict "$(head -1 $OUT/other.jsonl | jq '.subscribed == false' | command grep -c true)" "L1 another tenant cannot subscribe to it"
echo "=== L4: rt://harnesses"
H=$(rpc resources/read '{"uri":"rt://harnesses"}' | jq -c '.result.contents[0].text | fromjson | map({(.name): .credential_kind}) | add')
echo "  $H"
verdict "$(echo "$H" | jq '.opencode == "openai" and (has("dsh"))' | command grep -c true)" "L4 harnesses and their kinds"
echo "=== L5: a stream broken mid-answer"
echo "  put: $(tool credential '{"name":"stub-drop","base_url":"http://127.0.0.1:8492","secret":"lab"}')"
echo "  agent: $(tool agent '{"name":"probe","credential":"stub-drop"}')"
M=$(tool send '{"from":"owner","to":"probe","body":"Reply with one word.","thread":"t-drop"}' | jq -r .id)
T0=$(date +%s); until [ -n "$(q "select 1 from rt.turn where agent='probe' and from_msg_id<=$M and to_msg_id>=$M and ended_at is not null")" ] || [ $(( $(date +%s)-T0 )) -gt 150 ]; do sleep 1; done
TID=$(q "select id from rt.turn where agent='probe' and from_msg_id<=$M and to_msg_id>=$M order by id desc limit 1")
echo "  turn $TID: $(q "select stop_reason||' | '||left(coalesce(error,'-'),140) from rt.turn where id=$TID")"
echo "  calls: $(q "select string_agg(n||' '||k, ', ') from (select coalesce(note,'-') k, count(*) n from rt.call where turn_id=$TID group by 1 order by 1) x")"
verdict "$(q "select (count(*) between 1 and 3)::int from rt.call where turn_id=$TID and note='midstream'")" "L5 the broken stream is noted midstream, and forwarded at most 3 times"
verdict "$(q "select (stop_reason not in ('expired','error','timeout','budget'))::int from rt.turn where id=$TID")" "L5 the turn is not an attempt"
q "UPDATE rt.message SET status='delivered', delivered_at=now(), delivery='{\"lab\":\"cleared\"}' WHERE to_agent='probe' AND status='pending'" >/dev/null
kill $P1 $P2 2>/dev/null; stop
[ $FAIL = 0 ] && echo "LIVE: PASS" || echo "LIVE: FAIL"
