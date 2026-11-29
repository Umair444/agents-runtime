#!/usr/bin/env bash
# Lifecycle arms (1.3), against a real harness (opencode through the gateway). Every agent has its own pool, so its
# process is its own and rt.proc (owner, pool) names it. Each arm waits on a condition with a deadline that names itself.
#   F1 forever warms with NO mail: a process and a session, warm_by = this runtime, zero gateway calls (zero tokens)
#   F2 the first turn runs in that warm process (same pgid, no cold start) and is answered
#   F3 kill -9 of the warm harness group: the runtime warms it again (a new pgid)
#   S1 stop mid-turn: the turn ends 'stopped', its mail stays pending, the process goes, nothing runs while stopped
#   S2 stop=false: the same mail is answered (end_turn); the stopped turn never counted (no quarantine)
#   T1 keep=turn: the process is gone shortly after the turn
#   I1 keep=20: alive 8 s after its turn, gone by 40 s
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"
HUB=127.0.0.1:8571; GW=127.0.0.1:8580; BIN=target/release/arun; LOG=lab/log/keep.log
q() { psql "$ARUN_DSN" -Atqc "$1"; }
fails=0; ok() { echo "  ok   $1"; }; bad() { echo "  FAIL $1"; fails=$((fails+1)); }
until_() { local t0=$(date +%s); until eval "$1"; do [ $(( $(date +%s)-t0 )) -ge "$2" ] && { echo "  (deadline $2 s passed waiting for: $3)"; return 1; }; sleep 0.5; done; }
q "UPDATE rt.message SET status='delivered', delivered_at=now() WHERE tenant='default' AND to_agent IN ('keeper','oneshot','idler') AND status='pending'" >/dev/null
for a in keeper oneshot idler; do q "UPDATE rt.agent SET stopped_at=now(), warm_by=NULL WHERE tenant='default' AND name='$a'" >/dev/null; done
mkdir -p lab/log; : > $LOG
(ARUN_DSN="$ARUN_DSN" ARUN_HOME=lab ARUN_HARNESSES=lab/harnesses.json ARUN_HUB=$HUB ARUN_GATEWAY=$GW ARUN_SLOTS=4 ARUN_POLL_MS=100 ARUN_ORPHAN_S=15 ARUN_KEEP_IDLE_S=900 setsid nohup $BIN run >> $LOG 2>&1 &)
until_ "grep -q 'dispatch: owner' $LOG" 10 "the runtime" || { tail -3 $LOG; exit 1; }
RT=$(grep -m1 -o 'owner [^,]*' $LOG | cut -d' ' -f2); RPID=$(echo "$RT" | rev | cut -d- -f2 | rev)
trap 'kill $RPID 2>/dev/null; for a in keeper oneshot idler; do pg=$(q "select pgid from rt.proc where owner='"'"'$RT'"'"' and pool='"'"'$a'"'"'"); [ -n "$pg" ] && kill -9 -- -$pg 2>/dev/null; done' EXIT
TOK=$(ARUN_DSN="$ARUN_DSN" $BIN client default lab-client 2>/dev/null)
N=0; tool() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}" | jq -c '.result.structuredContent // .result.content[0].text'; }
CH=$(jq -Rs . < lab/probe.charter.md)
pgid() { q "select pgid from rt.proc where owner='$RT' and pool='$1' order by started_at desc limit 1"; }
alive() { [ -n "$1" ] && kill -0 -- -"$1" 2>/dev/null; }
T0CALLS=$(q "select coalesce(max(id),0) from rt.call")

echo "=== forever"
echo "  agent: $(tool agent "{\"name\":\"keeper\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\",\"pool\":\"keeper\",\"keep\":\"forever\",\"stop\":false}")"
until_ 'alive "$(pgid keeper)"' 60 "the warm process"
P1=$(pgid keeper); CALLS_AT_WARM=$(q "select count(*) from rt.call where id > $T0CALLS")
# mail the instant the process exists, while the warm's session/new may still be in flight (the race a claim must skip)
M=$(tool send '{"from":"owner","to":"keeper","body":"Reply with one word: hello","thread":"t-keep"}' | jq -r .id)
until_ "[ -n \"\$(q \"select session_id from rt.agent where tenant='default' and name='keeper'\")\" ]" 60 "the warm session"
[ -n "$P1" ] && [ "$(q "select warm_by from rt.agent where tenant='default' and name='keeper'")" = "$RT" ] && [ "$CALLS_AT_WARM" = 0 ] \
  && ok "F1 warm with no mail: pgid $P1, warm_by this runtime, session open, 0 gateway calls" || bad "F1 warm (pgid $P1, calls $CALLS_AT_WARM)"
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M and stop_reason='end_turn'\")\" ]" 120 "keeper's turn"
TP=$(q "select harness_pgid from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M order by id desc limit 1")
until_ "[ -n \"\$(q \"select 1 from rt.message where from_agent='keeper' and thread='t-keep'\")\" ]" 20 "keeper's reply"
[ "$TP" = "$P1" ] && [ -n "$(q "select 1 from rt.message where from_agent='keeper' and thread='t-keep'")" ] && ok "F2 the turn ran in the warm process ($TP) and replied: $(q "select left(body,20) from rt.message where from_agent='keeper' and thread='t-keep' order by id desc limit 1")" || bad "F2 warm turn (turn pgid $TP, warm $P1)"
kill -9 -- -"$P1"
until_ 'P2=$(pgid keeper); [ -n "$P2" ] && [ "$P2" != "$P1" ] && alive "$P2"' 60 "a new warm process" && ok "F3 kill -9 → warmed again (pgid $P1 → $P2)" || bad "F3 resurrect"

echo "=== stop"
M=$(tool send '{"from":"owner","to":"keeper","body":"Write the numbers from 1 to 300, one per line, then reply with the word done.","thread":"t-stop"}' | jq -r .id)
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M and ended_at is null\")\" ]" 30 "the turn to start"
sleep 1; PS=$(pgid keeper)
echo "  stop: $(tool agent '{"name":"keeper","stop":true}')"
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M and ended_at is not null\")\" ]" 30 "the stopped turn to end"
R=$(q "select stop_reason from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M order by id desc limit 1")
ST=$(q "select status from rt.message where id=$M")
until_ '! alive "$PS"' 30 "the process to go"
[ "$R" = stopped ] && [ "$ST" = pending ] && ! alive "$PS" && ok "S1 stop mid-turn: turn 'stopped', mail pending, process $PS gone" || bad "S1 stop (turn $R, mail $ST, process $(alive "$PS" && echo alive || echo gone))"
sleep 5
[ "$(q "select count(*) from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M")" = 1 ] && [ -z "$(pgid keeper)" ] && ok "S1 nothing claimed or warmed while stopped" || bad "S1 quiet while stopped"
echo "  start: $(tool agent '{"name":"keeper","stop":false}')"
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='keeper' and from_msg_id<=$M and to_msg_id>=$M and stop_reason='end_turn'\")\" ]" 180 "the mail answered after the stop"
[ "$(q "select status from rt.message where id=$M")" = delivered ] && [ -n "$(q "select 1 from rt.message where from_agent='keeper' and thread='t-stop'")" ] && [ -z "$(q "select 1 from rt.turn where agent='keeper' and stop_reason='quarantined' and from_msg_id<=$M and to_msg_id>=$M")" ] \
  && ok "S2 stop=false: the same mail answered, never quarantined" || bad "S2 after stop"
tool agent '{"name":"keeper","stop":true}' >/dev/null

echo "=== keep=turn and keep=20"
tool agent "{\"name\":\"oneshot\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\",\"pool\":\"oneshot\",\"keep\":\"turn\",\"stop\":false}" >/dev/null
tool agent "{\"name\":\"idler\",\"charter\":$CH,\"harness\":\"opencode\",\"model\":\"gpt-5.4-nano\",\"credential\":\"openai\",\"pool\":\"idler\",\"keep\":\"20\",\"stop\":false}" >/dev/null
M1=$(tool send '{"from":"owner","to":"oneshot","body":"Reply with one word: one","thread":"t-turn"}' | jq -r .id)
M2=$(tool send '{"from":"owner","to":"idler","body":"Reply with one word: two","thread":"t-idle"}' | jq -r .id)
until_ "[ \"\$(q \"select count(*) from rt.turn where stop_reason='end_turn' and ((agent='oneshot' and from_msg_id<=$M1 and to_msg_id>=$M1) or (agent='idler' and from_msg_id<=$M2 and to_msg_id>=$M2))\")\" = 2 ]" 180 "both turns"
PO=$(q "select harness_pgid from rt.turn where agent='oneshot' order by id desc limit 1"); PI=$(q "select harness_pgid from rt.turn where agent='idler' order by id desc limit 1")
until_ '! alive "$PO"' 30 "oneshot's process to go" && ok "T1 keep=turn: process $PO gone after its turn" || bad "T1 keep=turn"
sleep 8; alive "$PI" && ok "I1 keep=20: process $PI still warm 8 s after its turn" || bad "I1 warm window"
until_ '! alive "$PI"' 40 "idler's process to go" && ok "I1 keep=20: gone after the window" || bad "I1 reap"
echo "log: $(grep -c 'lifecycle:' $LOG) lifecycle lines; $(grep 'lifecycle:' $LOG | cut -c1-110 | sort | uniq -c | sort -rn | head -6 | tr '\n' ';')"
echo "$([ $fails = 0 ] && echo PASS || echo FAIL): keep ($fails failing)"
exit $fails
