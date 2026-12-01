#!/usr/bin/env bash
# 1.7 conversations, zero spend (the harness is lab/acp_stub.py). On its own port: never the operator's 8471.
#   P1 two threads to one agent (threads=4) run as two turns AT ONCE, each naming its thread, their steps disjoint
#   P2 mail for a thread whose turn is running is put INTO that turn (steering): delivered with it, exactly once
#   P3 an agent runs at most `threads` conversations at once (threads=2, three threads asking)
#   P4 an agent without `threads` is one conversation, as before 1.7: never two turns at once
#   P5 a session is told its conversation: session_meta's {thread} is the turn's thread (what a harness's hooks read)
#   P6 steering costs no connections: 20 live steering turns hold exactly as many as 20 live turns without steering
#   P7 raising `threads` while the one-conversation turn runs: no thread's turn starts until it ends; one body answers
#   P8 a lower id that commits after a higher one was put in a running turn is still put in: both delivered, once each
# Each arm waits on a condition with a deadline that names itself.
set -u
cd "$(dirname "$0")/.."
: "${ARUN_DSN:=$(command grep ^ARUN_DSN= lab/.env | cut -d= -f2-)}"; export ARUN_DSN
HUB=127.0.0.1:8671; BIN=${BIN:-target/release/arun}; LOG=lab/log/threads.log; mkdir -p lab/log; : > $LOG
q() { psql "$ARUN_DSN" -Atqc "$1"; }
fails=0; ok() { echo "  ok   $1"; }; bad() { echo "  FAIL $1"; fails=$((fails+1)); }
until_() { local t0=$(date +%s); until eval "$1"; do [ $(( $(date +%s)-t0 )) -ge "$2" ] && { echo "  (deadline $2 s passed waiting for: $3)"; return 1; }; sleep 0.2; done; }
$BIN migrate >/dev/null
printf '{"stub": {"argv": ["python3", "%s/lab/acp_stub.py"], "session_meta": {"conv": "{thread}"}},
        "stub-plain": {"argv": ["python3", "%s/lab/acp_stub.py"], "env": {"STUB_STEERING": "0"}}}\n' "$PWD" "$PWD" > lab/log/threads-harnesses.json
AGENTS="'pair','capped','solo','fan','fanplain','grow'"
R=$RANDOM$RANDOM   # this run's tags: a conversation's history replays earlier runs' messages on its thread
q "UPDATE rt.message SET status='delivered', delivered_at=now() WHERE tenant='default' AND to_agent IN ($AGENTS) AND status='pending'" >/dev/null
(ARUN_HOME=lab ARUN_HARNESSES=lab/log/threads-harnesses.json ARUN_HUB=$HUB ARUN_SLOTS=24 ARUN_POLL_MS=100 setsid nohup $BIN run >> $LOG 2>&1 &)
until_ "grep -q 'dispatch: owner' $LOG" 10 "the runtime" || { tail -3 $LOG; exit 1; }
RPID=$(grep -m1 -o 'owner [^,]*' $LOG | cut -d' ' -f2 | rev | cut -d- -f2 | rev); trap 'kill $RPID 2>/dev/null' EXIT
TOK=$($BIN client default lab-client 2>/dev/null)
N=0; tool() { N=$((N+1)); curl -s -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "http://$HUB/mcp" -d "{\"jsonrpc\":\"2.0\",\"id\":$N,\"method\":\"tools/call\",\"params\":{\"name\":\"$1\",\"arguments\":$2}}" | jq -c '.result.structuredContent // .result.content[0].text'; }
send() { tool send "{\"from\":\"owner\",\"to\":\"$1\",\"thread\":\"$2\",\"body\":\"$3\"}" | jq -r .id; }
turn_of() { q "select id from rt.turn where agent='$1' and from_msg_id<=$2 and to_msg_id>=$2 order by id desc limit 1"; }
said() { q "select coalesce(string_agg(content, ' | ' order by seq), '') from rt.step where turn_id=$1 and kind='response'"; }
for a in pair capped solo; do
  th=$([ $a = pair ] && echo 4 || { [ $a = capped ] && echo 2 || echo 1; })
  echo "  agent $a: $(tool agent "{\"name\":\"$a\",\"charter\":\"lab\",\"harness\":\"stub\",\"model\":\"stub\",\"threads\":$th,\"stop\":false}")"
done

echo "=== P1 two threads at once"
A=$(send pair tp-a "tag=A$R sleep=4"); B=$(send pair tp-b "tag=B$R sleep=4")
until_ "[ \"\$(q \"select count(*) from rt.turn where agent='pair' and ended_at is null\")\" = 2 ]" 15 "two live turns of pair" \
  && ok "P1 two live turns of one agent at once" || bad "P1 parallel"
until_ "[ \"\$(q \"select count(*) from rt.turn where agent='pair' and stop_reason='end_turn' and ((from_msg_id<=$A and to_msg_id>=$A) or (from_msg_id<=$B and to_msg_id>=$B))\")\" = 2 ]" 20 "both turns to end"
TA=$(turn_of pair $A); TB=$(turn_of pair $B); SA=$(said $TA); SB=$(said $TB)
echo "  turn $TA ($(q "select thread from rt.turn where id=$TA")): $SA;  turn $TB ($(q "select thread from rt.turn where id=$TB")): $SB"
[ "$TA" != "$TB" ] && [ "$(q "select thread from rt.turn where id=$TA")" = tp-a ] && [ "$(q "select thread from rt.turn where id=$TB")" = tp-b ] \
  && [[ "$SA" == *"A$R"* && "$SA" != *"B$R"* && "$SB" == *"B$R"* && "$SB" != *"A$R"* ]] && ok "P1 each turn names its thread and holds only its own words" || bad "P1 attribution"
[ "$TA" != "$TB" ] && [ "$(q "select (a.started_at < b.ended_at and b.started_at < a.ended_at)::int from rt.turn a, rt.turn b where a.id=$TA and b.id=$TB")" = 1 ] \
  && ok "P1 the two turns overlapped in time ($(q "select round(extract(epoch from least(a.ended_at,b.ended_at)-greatest(a.started_at,b.started_at))::numeric,1) from rt.turn a, rt.turn b where a.id=$TA and b.id=$TB")s)" || bad "P1 overlap"
[ "$(q "select count(*) from rt.message where id in ($A,$B) and status='delivered'")" = 2 ] && ok "P1 both messages delivered" || bad "P1 delivery"
[[ "$SA" == *"conv=tp-a"* && "$SB" == *"conv=tp-b"* ]] && ok "P5 each session was told its own conversation ({thread} in session_meta)" || bad "P5 session_meta {thread}"

echo "=== P2 mid-turn mail on the same thread"
C=$(send pair tp-c "tag=C$R sleep=5")
until_ "[ -n \"\$(q \"select 1 from rt.turn t where agent='pair' and from_msg_id<=$C and to_msg_id>=$C and ended_at is null and exists (select 1 from rt.step s where s.turn_id=t.id and s.kind='tool')\")\" ]" 15 "C's turn to be working"
C2=$(send pair tp-c "tag=D$R")
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='pair' and from_msg_id<=$C and to_msg_id>=$C and ended_at is not null\")\" ]" 20 "C's turn to end"
sleep 1   # anything still pending would be claimed by now (poll 100 ms)
TC=$(turn_of pair $C); SC=$(said $TC)
echo "  turn $TC span $(q "select from_msg_id||'..'||to_msg_id from rt.turn where id=$TC") (C=$C, C2=$C2): $SC"
[ "$(q "select (to_msg_id >= $C2)::int from rt.turn where id=$TC")" = 1 ] && [ "$(q "select status from rt.message where id=$C2")" = delivered ] \
  && [[ "$SC" == *"steered: D$R"* ]] && ok "P2 the running turn took C2: its span covers it, it said so, C2 delivered" || bad "P2 steering"
[ "$(q "select count(*) from rt.turn where agent='pair' and from_msg_id<=$C2 and to_msg_id>=$C2")" = 1 ] \
  && [ "$(q "select count(*) from rt.step s join rt.turn t on t.id=s.turn_id where t.agent='pair' and s.content like '%D$R%'")" = 1 ] \
  && ok "P2 exactly once: one turn covers C2, one step names it" || bad "P2 once ($(q "select count(*) from rt.turn where agent='pair' and from_msg_id<=$C2 and to_msg_id>=$C2") turns)"

echo "=== P3 the cap: threads=2, three threads asking"
M1=$(send capped tc-1 'tag=1 sleep=3'); M2=$(send capped tc-2 'tag=2 sleep=3'); M3=$(send capped tc-3 'tag=3 sleep=3')
MAX=0; T0=$(date +%s)
while [ "$(q "select count(*) from rt.turn where agent='capped' and stop_reason='end_turn' and to_msg_id >= $M1")" -lt 3 ] && [ $(( $(date +%s)-T0 )) -lt 30 ]; do
  L=$(q "select count(*) from rt.turn where agent='capped' and ended_at is null"); [ "$L" -gt "$MAX" ] && MAX=$L; sleep 0.1
done
DONE=$(q "select count(*) from rt.turn where agent='capped' and stop_reason='end_turn' and to_msg_id >= $M1")
[ "$MAX" = 2 ] && [ "$DONE" = 3 ] && ok "P3 at most 2 at once (measured max $MAX), all 3 answered" || bad "P3 cap (max $MAX, done $DONE)"

echo "=== P4 one conversation (no threads), as before 1.7"
S1=$(send solo ts-1 'tag=S1 sleep=2'); S2=$(send solo ts-2 'tag=S2 sleep=2')
MAX=0; T0=$(date +%s)
while [ "$(q "select count(*) from rt.message where id in ($S1,$S2) and status='delivered'")" -lt 2 ] && [ $(( $(date +%s)-T0 )) -lt 30 ]; do
  L=$(q "select count(*) from rt.turn where agent='solo' and ended_at is null"); [ "$L" -gt "$MAX" ] && MAX=$L; sleep 0.1
done
[ "$MAX" -le 1 ] && [ "$(q "select count(*) from rt.message where id in ($S1,$S2) and status='delivered'")" = 2 ] \
  && [ -z "$(q "select 1 from rt.turn where agent='solo' and thread is not null and to_msg_id >= $S1")" ] \
  && ok "P4 never two at once (max $MAX), both delivered, its turns name no thread" || bad "P4 one conversation (max $MAX)"
once() { q "select count(*) from rt.step s join rt.turn t on t.id=s.turn_id where t.agent='$1' and s.content like '%$2%'"; }
echo "=== P7 threads raised while the one conversation runs"
tool agent '{"name":"grow","charter":"lab","harness":"stub","model":"stub","threads":1,"stop":false}' >/dev/null
G1=$(send grow gx-a "tag=Ga$R sleep=6")
until_ "[ -n \"\$(q \"select 1 from rt.turn where agent='grow' and from_msg_id<=$G1 and to_msg_id>=$G1 and thread is null and ended_at is null\")\" ]" 15 "grow's one-conversation turn"
tool agent '{"name":"grow","threads":3}' >/dev/null
G2=$(send grow gx-x "tag=Gx$R")
TG=$(turn_of grow $G1)
until_ "[ -n \"\$(q \"select 1 from rt.turn where id=$TG and ended_at is not null\")\" ]" 20 "the one-conversation turn to end"
until_ "[ \"\$(q \"select status from rt.message where id=$G2\")\" = delivered ]" 15 "the x mail delivered"
sleep 1
EARLY=$(q "select count(*) from rt.turn x, rt.turn n where n.id=$TG and x.agent='grow' and x.thread='gx-x' and x.to_msg_id >= $G1 and x.started_at < n.ended_at")   # this run's turns only
[ "$EARLY" = 0 ] && [ "$(once grow "Gx$R")" = 1 ] && [ "$(q "select status from rt.message where id=$G2")" = delivered ] \
  && ok "P7 no thread's turn while the one conversation ran; the x mail answered by one body ($(once grow "Gx$R") step)" || bad "P7 (x turns started early: $EARLY, steps naming it: $(once grow "Gx$R"))"

echo "=== P8 a lower id committing after a higher one, mid-turn"
P=$(send pair tp-g "tag=P$R sleep=10")
until_ "[ -n \"\$(q \"select 1 from rt.turn t where agent='pair' and from_msg_id<=$P and to_msg_id>=$P and ended_at is null and exists (select 1 from rt.step s where s.turn_id=t.id and s.kind='tool')\")\" ]" 15 "P's turn to be working"
psql "$ARUN_DSN" -Atqc "BEGIN; INSERT INTO rt.message (tenant, from_agent, to_agent, thread, body) VALUES ('default','owner','pair','tp-g','tag=L$R'); SELECT pg_sleep(3); COMMIT;" >/dev/null &
LP=$!
until_ "[ \"\$(q \"select count(*) from pg_stat_activity where query like '%tag=L$R%' and state <> 'idle' and pid <> pg_backend_pid()\")\" != 0 ]" 5 "the slow insert to hold its id"
H=$(send pair tp-g "tag=H$R")
wait $LP
L=$(q "select id from rt.message where body='tag=L$R'")
TP=$(turn_of pair $P)
until_ "[ -n \"\$(q \"select 1 from rt.turn where id=$TP and ended_at is not null\")\" ]" 25 "P's turn to end"
sleep 1
echo "  L=$L (committed second) H=$H: L $(q "select status from rt.message where id=$L"), H $(q "select status from rt.message where id=$H"); steps naming L $(once pair "L$R"), H $(once pair "H$R")"
[ "$L" -lt "$H" ] && [ "$(q "select count(*) from rt.message where id in ($L,$H) and status='delivered'")" = 2 ] && [ "$(once pair "L$R")" = 1 ] && [ "$(once pair "H$R")" = 1 ] \
  && ok "P8 both delivered and each put in exactly once (the late lower id was not skipped)" || bad "P8 late commit"

echo "=== P6 connections: 20 live turns with steering vs 20 without"
conns() { q "select count(*) from pg_stat_activity where datname = current_database() and application_name = 'arun'"; }   # the runtime's own only
fan() {   # $1 agent, $2 harness: 20 threads at once; prints the connections held while all 20 are live
  tool agent "{\"name\":\"$1\",\"charter\":\"lab\",\"harness\":\"$2\",\"model\":\"stub\",\"threads\":20,\"stop\":false}" >/dev/null
  local first=""; for i in $(seq 1 20); do m=$(send $1 "tf-$i" "tag=F$i$R sleep=8"); first=${first:-$m}; done
  until_ "[ \"\$(q \"select count(*) from rt.turn t where agent='$1' and ended_at is null and exists (select 1 from rt.step s where s.turn_id=t.id and s.kind='tool')\")\" = 20 ]" 30 "20 live turns of $1" >&2
  sleep 1; local c=$(conns)
  until_ "[ \"\$(q \"select count(*) from rt.turn where agent='$1' and ended_at is not null and to_msg_id >= $first\")\" = 20 ]" 40 "$1's 20 turns to end" >&2
  echo "$c"
}
BASE=$(conns); WITH=$(fan fan stub); PLAIN=$(fan fanplain stub-plain)
echo "  connections: idle $BASE, 20 steering turns $WITH, 20 turns without steering $PLAIN"
[ -n "$WITH" ] && [ "$WITH" = "$PLAIN" ] && ok "P6 steering holds no connection of its own ($WITH = $PLAIN arun connections)" || bad "P6 connections (steering $WITH, plain $PLAIN)"
echo "$([ $fails = 0 ] && echo PASS || echo FAIL): threads ($fails failing)"
exit $fails
