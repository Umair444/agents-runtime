-- agents-runtime schema. Applied by `arun migrate`. Idempotent. The runtime owns every table here and reads nothing
-- else. SQL is the implementation; the contract a client uses is the MCP surface of the hub (ARCHITECTURE.md).
--
-- ADDITIVE ONLY FROM HERE: once a second client exists, no column is renamed or removed, and a new column is
-- nullable or defaulted. A client written against this file keeps working.
CREATE SCHEMA IF NOT EXISTS rt;

-- One agent: who it is (charter, memory) and which body it gets (harness, model, credential, pool). Moving an agent
-- to another harness is an UPDATE of this row; the charter stays. pool: harness processes are shared only within a
-- pool (a tier-private agent gets its own). token: the bearer its live harness session presents to the hub; rotated
-- whenever a session is created for it; session_id is the harness session that token belongs to (a send is fenced to
-- the pair). turn_token_cap: per-turn input+output cap from streamed usage; NULL = the ceiling alone.
-- servers: the client's own MCP servers for this agent, [{name, url, headers: {k: v}}], attached to the agent's
-- ACP session after the hub; the harness calls them directly.
CREATE TABLE IF NOT EXISTS rt.agent (
  tenant         text NOT NULL DEFAULT 'default',
  name           text NOT NULL,
  charter        text NOT NULL,
  memory         text,
  harness        text NOT NULL,
  model          text NOT NULL,
  credential     text NOT NULL DEFAULT '',
  pool           text NOT NULL DEFAULT 'shared',
  token          text,
  session_id     text,
  turn_token_cap bigint,
  servers        jsonb,
  client         text,                -- the client that created it; only that client may update or retire it. NULL = made by the
                                      -- operator: no client may touch it until the operator assigns one (UPDATE rt.agent SET client = …)
  created_at     timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, name)
);
CREATE UNIQUE INDEX IF NOT EXISTS rt_agent_token ON rt.agent (token) WHERE token IS NOT NULL;

-- A client of the runtime: whoever holds the token may, inside its tenant, register agents, send as any name that is
-- not an agent, receive mail addressed to such names, and read the record. Minted by `arun client <tenant> <name>`.
CREATE TABLE IF NOT EXISTS rt.client (
  tenant     text NOT NULL,
  name       text NOT NULL,
  token      text NOT NULL UNIQUE,
  created_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, name)
);

-- The names a client speaks for and receives as (review pass 13, AA1). Claimed on a client's first `send` from the name,
-- or by `agent(retire)`. `send` refuses a `from` owned by another client or by an agent; `receive` returns only rows
-- addressed to the caller's names; `agent()` refuses a name owned by another client (the owning client may turn its
-- own name into an agent, which moves the name here → rt.agent).
CREATE TABLE IF NOT EXISTS rt.client_name (
  tenant text NOT NULL,
  name   text NOT NULL,
  client text NOT NULL,
  PRIMARY KEY (tenant, name)
);

-- The wire. One table, both directions: a row is the recipient's inbox and the sender's record. `status` is the ONE
-- consumption marker: pending = unread by the recipient. The runtime is the reader for every name that has an
-- rt.agent row; a client receives the rows addressed to its own names. Meaning lives in the body; structure in
-- thread and reply_to (the message this one answers). key: a client's idempotency key, so a retried send lands once.
-- delivery: what the runtime notes about a row it consumed (quarantined → the rt.turn id).
CREATE TABLE IF NOT EXISTS rt.message (
  id           bigserial PRIMARY KEY,
  tenant       text NOT NULL DEFAULT 'default',
  from_agent   text NOT NULL,
  to_agent     text NOT NULL,
  thread       text,
  reply_to     bigint REFERENCES rt.message (id),
  body         text NOT NULL,
  key          text,
  status       text NOT NULL DEFAULT 'pending',   -- pending | delivered | withdrawn (taken back unread by its client, 1.5)
  created_at   timestamptz NOT NULL DEFAULT now(),
  delivered_at timestamptz,
  delivery     jsonb
);
CREATE INDEX IF NOT EXISTS rt_message_inbox ON rt.message (tenant, to_agent, id) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS rt_message_party ON rt.message (tenant, from_agent, id);
CREATE UNIQUE INDEX IF NOT EXISTS rt_message_key ON rt.message (tenant, from_agent, key) WHERE key IS NOT NULL;

-- One row per turn attempt; the row with ended_at IS NULL IS the lease. from/to_msg_id: the span of rt.message ids
-- (inclusive) this attempt works on. lease_until is extended only when the harness produced an event (or a send) since
-- the last beat, never past started_at + the ceiling; a lease is ended by its owner after the harness acknowledged the
-- cancel, or by any runtime when the owner's heartbeat is stale. A span that fails max_attempts times is quarantined.
CREATE TABLE IF NOT EXISTS rt.turn (
  id            bigserial PRIMARY KEY,
  tenant        text        NOT NULL,
  agent         text        NOT NULL,
  harness       text        NOT NULL,
  model         text        NOT NULL,
  session_id    text,
  from_msg_id   bigint      NOT NULL,
  to_msg_id     bigint      NOT NULL,
  started_at    timestamptz NOT NULL DEFAULT now(),
  heartbeat_at  timestamptz NOT NULL DEFAULT now(),
  lease_until   timestamptz NOT NULL,
  ended_at      timestamptz,
  stop_reason   text,                 -- end_turn | max_tokens | cancelled | expired | budget | held | error | timeout | infra | quarantined
  tokens_in     bigint,               -- NULL when the harness reported no usage (unknown ≠ 0)
  tokens_out    bigint,
  tokens_cached bigint,
  error         text,
  owner         text,                 -- the rt.runtime that holds this lease
  harness_pgid  int,                  -- the harness process group serving this attempt
  harness_start bigint                -- /proc/<pgid>/stat starttime, against pid reuse
);
CREATE UNIQUE INDEX IF NOT EXISTS rt_turn_live ON rt.turn (tenant, agent) WHERE ended_at IS NULL;   -- one live lease
CREATE INDEX IF NOT EXISTS rt_turn_span ON rt.turn (tenant, agent, from_msg_id);   -- attempts are keyed on the span's START

-- What a turn did, in order, written WHILE it runs (guarded by its live lease: a fenced turn writes nothing).
-- kind 'response' = assistant text (content grows as chunks arrive, debounced); kind 'tool' = one tool call (content =
-- its name; `update` = the ACP tool_call update merged with every later tool_call_update: status, input, output).
-- A resource read of rt://turn/{id} is these rows; a live turn shows its progress so far.
CREATE TABLE IF NOT EXISTS rt.step (
  id      bigserial PRIMARY KEY,
  turn_id bigint NOT NULL REFERENCES rt.turn (id),
  seq     int    NOT NULL,
  kind    text   NOT NULL,
  content text   NOT NULL,
  update  jsonb,
  at      timestamptz NOT NULL DEFAULT now(),
  UNIQUE (turn_id, seq)
);

-- What a turn attempt sent, in order. Not a dedup key: a re-run of the same span is SHOWN what earlier attempts already
-- sent, and the hub absorbs its first n repeat sends per (to, thread), so the model does not answer twice.
CREATE TABLE IF NOT EXISTS rt.sent (
  turn_id bigint NOT NULL REFERENCES rt.turn (id),
  seq     int    NOT NULL,
  msg_id  bigint NOT NULL REFERENCES rt.message (id),
  PRIMARY KEY (turn_id, seq)
);

-- Runtime instances. A lease whose owner has not beaten within the orphan window is ended by any live runtime.
CREATE TABLE IF NOT EXISTS rt.runtime (
  id           text PRIMARY KEY,
  started_at   timestamptz NOT NULL DEFAULT now(),
  heartbeat_at timestamptz NOT NULL DEFAULT now()
);

-- ── gateway (1.1, additive) ─────────────────────────────────────────────────────────────────────────────────────────
-- A model credential a client brought. The secret never leaves this table except on the wire to its provider: the
-- harness process sees a gateway token, never the key. Plaintext at rest in 1.1 (encryption at rest is roadmap).
-- base_url: the provider's OpenAI-compatible root (https://api.openai.com). daily_token_cap: input+output per UTC day.
CREATE TABLE IF NOT EXISTS rt.credential (
  tenant          text NOT NULL,
  name            text NOT NULL,
  base_url        text NOT NULL,
  secret          text NOT NULL,
  daily_token_cap bigint,
  client          text,
  created_at      timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (tenant, name)
);

-- The token a harness PROCESS presents to the gateway as its "API key". Minted at spawn for one (tenant, pool,
-- harness, model, credential) process; pgid ties it to the live turns it serves.
CREATE TABLE IF NOT EXISTS rt.gateway_token (
  token      text PRIMARY KEY,
  tenant     text NOT NULL,
  pool       text NOT NULL,
  harness    text NOT NULL,
  model      text NOT NULL,
  credential text NOT NULL,
  pgid       int,
  created_at timestamptz NOT NULL DEFAULT now(),
  revoked_at timestamptz
);

-- One row per model call through the gateway. turn_id is set when exactly one live turn was running in the calling
-- process (attribution is exact per process always, per turn only then; `shared` says it was ambiguous).
CREATE TABLE IF NOT EXISTS rt.call (
  id         bigserial PRIMARY KEY,
  tenant     text NOT NULL,
  pool       text NOT NULL,
  harness    text NOT NULL,
  model      text NOT NULL,
  credential text NOT NULL,
  turn_id    bigint REFERENCES rt.turn (id),
  shared     boolean NOT NULL DEFAULT false,
  path       text NOT NULL,
  status     int,
  tokens_in  bigint,
  tokens_out bigint,
  at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS rt_call_day ON rt.call (tenant, credential, at);
CREATE INDEX IF NOT EXISTS rt_call_turn ON rt.call (turn_id);
-- running input+output tokens of a live turn as the GATEWAY saw them; the heartbeat's cap check reads it
ALTER TABLE rt.turn ADD COLUMN IF NOT EXISTS spent bigint;
ALTER TABLE rt.gateway_token ADD COLUMN IF NOT EXISTS owner text;        -- the runtime that minted it (attribution never crosses hosts)
ALTER TABLE rt.call ADD COLUMN IF NOT EXISTS estimated boolean NOT NULL DEFAULT false;   -- usage not reported by the provider: bytes/4
ALTER TABLE rt.credential ADD COLUMN IF NOT EXISTS shared boolean NOT NULL DEFAULT false;   -- an operator-stored key every client of the tenant may bind; NULL client without it = operator-only

-- Every harness process a runtime spawned (review J1): processes outlive turns, so a dead runtime's IDLE processes
-- have no lease to find them by. A successor kills each group here (by starttime, against pid reuse), revokes its
-- gateway token and deletes the row. Deleted by the owner itself when it drops the process.
CREATE TABLE IF NOT EXISTS rt.proc (
  owner      text   NOT NULL,
  pgid       int    NOT NULL,
  starttime  bigint,
  tenant     text   NOT NULL,
  pool       text   NOT NULL,
  harness    text   NOT NULL,
  model      text   NOT NULL,
  token      text,
  started_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (owner, pgid)
);
ALTER TABLE rt.call ADD COLUMN IF NOT EXISTS note text;   -- why a 402 was refused: turn_cap | daily_cap (review K1)
ALTER TABLE rt.call ADD COLUMN IF NOT EXISTS pgid int;   -- the calling process (review L1): shared calls are credited to a turn only from its own process

-- 1.3 lifecycle: how long an agent's harness session (and so its process) stays alive, and the operator's stop.
--   keep        NULL = the runtime's default idle window (ARUN_KEEP_IDLE_S) · 'turn' = torn down after every turn ·
--               '<seconds>' = kept warm that long after its last turn · 'forever' = started eagerly, never reaped,
--               restarted if it dies (run and forget) · 'auto' = the runtime decides from host pressure (lifecycle.rs)
--   stopped_at  set by agent(stop=true): its live turn is fenced (stop_reason 'stopped', its mail stays pending and
--               never counts as an attempt), its session is dropped, nothing is claimed or warmed until stop=false
--   warm_by     the runtime holding a forever agent's warm session: claims prefer it, so one host keeps one session
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS keep text;
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS stopped_at timestamptz;
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS warm_by text;
DO $$ BEGIN
  ALTER TABLE rt.agent ADD CONSTRAINT agent_keep_form CHECK (keep IS NULL OR keep IN ('turn', 'forever', 'auto') OR keep ~ '^[0-9]{1,9}$');
EXCEPTION WHEN duplicate_object THEN NULL; END $$;

-- 1.3: the agent's working directory on the runtime host (its session cwd), when not workspaces/<name>. Accepted only
-- when it lies under a root the OPERATOR declared (ARUN_WORKSPACE_ROOTS); checked again by the dispatcher before use.
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS workspace text;
-- 1.3: the agent's own turn ceiling in seconds (NULL = ARUN_MAX_TURN_S): a long-lived agent's real turns can run
-- for an hour, and a fenced turn counts as an attempt (review pass 17, R2)
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS max_turn_s integer;
DO $$ BEGIN
  ALTER TABLE rt.agent ADD CONSTRAINT agent_max_turn_range CHECK (max_turn_s IS NULL OR max_turn_s BETWEEN 30 AND 86400);
EXCEPTION WHEN duplicate_object THEN NULL; END $$;

-- 1.4: retain = what the runtime keeps of an agent's words once a turn is done with them. 'all' (NULL, the default)
-- keeps the record; 'none' keeps only a hash and the length: the body of every delivered message to or from it, and
-- the text and raw update of every step of its ended turns, are emptied within a minute (for a client whose own
-- record is elsewhere and whose mail may carry tier content: review pass 18, S3)
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS retain text;
DO $$ BEGIN
  ALTER TABLE rt.agent ADD CONSTRAINT agent_retain_form CHECK (retain IS NULL OR retain IN ('all', 'none'));
EXCEPTION WHEN duplicate_object THEN NULL; END $$;
ALTER TABLE rt.message ADD COLUMN IF NOT EXISTS body_sha text;
ALTER TABLE rt.message ADD COLUMN IF NOT EXISTS body_len integer;

-- ── 1.5: key chains (additive) ───────────────────────────────────────────────────────────────────────────────────────
-- kind: the provider's wire. 'openai' = OpenAI-compatible (Bearer; OpenAI, OpenRouter, any compatible host);
-- 'anthropic' = the Messages API (x-api-key). fallback: credentials of the SAME kind tried in order when this one's
-- provider refuses before answering (401/402/403/429/5xx); each attempt is its own rt.call row. model_map: the
-- provider's id for an agent's model where it differs ({"gpt-5.4-mini": "openai/gpt-5.4-mini"} on OpenRouter).
ALTER TABLE rt.credential ADD COLUMN IF NOT EXISTS kind text NOT NULL DEFAULT 'openai';
ALTER TABLE rt.credential ADD COLUMN IF NOT EXISTS fallback text[] NOT NULL DEFAULT '{}';
ALTER TABLE rt.credential ADD COLUMN IF NOT EXISTS model_map jsonb NOT NULL DEFAULT '{}';
DO $$ BEGIN
  ALTER TABLE rt.credential ADD CONSTRAINT credential_kind CHECK (kind IN ('openai', 'anthropic'));
EXCEPTION WHEN duplicate_object THEN NULL; END $$;

-- ── 1.6: the record rings its own doorbell ───────────────────────────────────────────────────────────────────────────
-- A turn is watched by subscribing to it (MCP resources/subscribe); what a watcher reads is the record itself. Every
-- write that changes what rt://turn/{id} returns (a turn begun or ended, a step written or grown) sends NOTIFY rt_turn
-- {tenant, agent, turn}, from whichever path or runtime wrote it. Postgres delivers it at commit and folds repeats
-- within one transaction. The payload names the turn and nothing of its content: a reader reads the record.
-- The trade (review pass 24, 4): the NOTIFY rides the record write's own transaction. An error queuing it is caught
-- below; but a full notify queue (8 GB, filled only by a LISTEN session left idle inside a transaction, which no hub
-- does) fails at COMMIT, where no trigger can catch it, and the write fails with it. Commits that notify also take
-- Postgres' global notify lock. Both are bounded by step writes (a few a second per live turn); a runtime that
-- outgrows that moves the NOTIFY out of the write.
CREATE OR REPLACE FUNCTION rt.turn_touched() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE t rt.turn;
BEGIN
  IF TG_TABLE_NAME = 'turn' THEN
    t := NEW;
  ELSE
    SELECT * INTO t FROM rt.turn WHERE id = NEW.turn_id;
  END IF;
  BEGIN
    PERFORM pg_notify('rt_turn', json_build_object('tenant', t.tenant, 'agent', t.agent, 'turn', t.id)::text);
  EXCEPTION WHEN OTHERS THEN NULL;   -- a doorbell that cannot ring never fails the record write it announces
  END;
  RETURN NULL;
END $$;
CREATE OR REPLACE TRIGGER turn_begun AFTER INSERT ON rt.turn FOR EACH ROW EXECUTE FUNCTION rt.turn_touched();
CREATE OR REPLACE TRIGGER turn_ended AFTER UPDATE OF ended_at ON rt.turn FOR EACH ROW
  WHEN (OLD.ended_at IS DISTINCT FROM NEW.ended_at) EXECUTE FUNCTION rt.turn_touched();
CREATE OR REPLACE TRIGGER step_written AFTER INSERT OR UPDATE ON rt.step FOR EACH ROW EXECUTE FUNCTION rt.turn_touched();

-- ── 1.7: conversations ───────────────────────────────────────────────────────────────────────────────────────────────
-- An agent with `threads` > 1 runs a turn per THREAD of its mail, up to that many at once, each in its own harness
-- session: two people asking one agent at the same time are two conversations, and every step belongs to exactly one
-- of them (step → turn → thread). NULL or 1 = one conversation for all its mail, as before 1.7. Its charter, memory and
-- workspace are shared by all its conversations; a conversation's history is its own thread's.
--   rt.turn.thread   the conversation a turn serves: NULL = all of the agent's mail (one conversation); '' = thread-less mail
--   rt.session       a conversation's session and the hub token it presents (the one-conversation session stays on rt.agent)
ALTER TABLE rt.agent ADD COLUMN IF NOT EXISTS threads integer;
DO $$ BEGIN
  ALTER TABLE rt.agent ADD CONSTRAINT agent_threads_range CHECK (threads IS NULL OR threads BETWEEN 1 AND 64);
EXCEPTION WHEN duplicate_object THEN NULL; END $$;
ALTER TABLE rt.turn ADD COLUMN IF NOT EXISTS thread text;
CREATE TABLE IF NOT EXISTS rt.session (
  tenant     text NOT NULL,
  agent      text NOT NULL,
  thread     text NOT NULL,
  token      text,
  session_id text,
  PRIMARY KEY (tenant, agent, thread)
);
CREATE UNIQUE INDEX IF NOT EXISTS rt_session_token ON rt.session (token) WHERE token IS NOT NULL;
-- one live turn per conversation (it was one per agent): created before the old index goes, so no window has neither
CREATE UNIQUE INDEX IF NOT EXISTS rt_turn_live_thread ON rt.turn (tenant, agent, coalesce(thread, '')) WHERE ended_at IS NULL;
DROP INDEX IF EXISTS rt.rt_turn_live;
-- a changed body (harness, model, credential, pool, servers, workspace) ends every conversation's session, as it ends
-- the agent's own (agent_put sets rt.agent.session_id NULL); a retired agent's conversations go with it
CREATE OR REPLACE FUNCTION rt.agent_sessions_reset() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    DELETE FROM rt.session WHERE tenant = OLD.tenant AND agent = OLD.name;
  ELSE
    UPDATE rt.session SET session_id = NULL WHERE tenant = NEW.tenant AND agent = NEW.name;
  END IF;
  RETURN NULL;
END $$;
CREATE OR REPLACE TRIGGER agent_body_changed AFTER UPDATE OF harness, model, credential, pool, servers, workspace ON rt.agent FOR EACH ROW
  WHEN ((OLD.harness, OLD.model, OLD.credential, OLD.pool, OLD.servers, OLD.workspace) IS DISTINCT FROM (NEW.harness, NEW.model, NEW.credential, NEW.pool, NEW.servers, NEW.workspace))
  EXECUTE FUNCTION rt.agent_sessions_reset();
CREATE OR REPLACE TRIGGER agent_retired AFTER DELETE ON rt.agent FOR EACH ROW EXECUTE FUNCTION rt.agent_sessions_reset();
-- The turn a pending message was GIVEN to: its inbox at the claim, or a follow-up put into it mid-turn. A turn delivers
-- exactly the messages given to it, never an id range (an id that commits after a higher one was handed out would fall
-- inside a range unseen); mail given to a live turn is no other turn's, and mail given to an ended turn is free again.
ALTER TABLE rt.message ADD COLUMN IF NOT EXISTS given_to bigint;
CREATE INDEX IF NOT EXISTS rt_message_given ON rt.message (given_to) WHERE status = 'pending';   -- a turn's inbox, and "given to a live turn?"

-- ── playground: a tenant's own harness login, per-tenant turn limits ─────────────────────────────────────────────────
-- kind 'login': the secret is a harness LOGIN (a Claude subscription token), not a provider key. It is handed to the
-- harness process in the env variable its spec names (`login_env`), never through the gateway; base_url is unused.
-- A process started on a login remembers updated_at, so a replaced or retired login retires the process at its next idle.
ALTER TABLE rt.credential ADD COLUMN IF NOT EXISTS updated_at timestamptz NOT NULL DEFAULT now();
ALTER TABLE rt.credential DROP CONSTRAINT IF EXISTS credential_kind;
ALTER TABLE rt.credential ADD CONSTRAINT credential_kind CHECK (kind IN ('openai', 'anthropic', 'login'));

-- How many turns one tenant may run at once (NULL or absent = the runtime's ARUN_TENANT_SLOTS; 0 there = no limit).
-- Over the limit its mail waits; other tenants carry on.
CREATE TABLE IF NOT EXISTS rt.tenant (
  tenant text PRIMARY KEY,
  slots  integer CHECK (slots IS NULL OR slots >= 0)
);

-- An agent that names no credential runs on its tenant's own login when the tenant has one named `login` (kind
-- 'login'): a client that never names credentials (astryx) gets each tenant's login without knowing the name.
CREATE OR REPLACE FUNCTION rt.agent_credential(t text, c text) RETURNS text LANGUAGE sql STABLE AS $$
  SELECT CASE WHEN c <> '' THEN c
              WHEN EXISTS (SELECT 1 FROM rt.credential x WHERE x.tenant = t AND x.name = 'login' AND x.kind = 'login') THEN 'login'
              ELSE '' END
$$;
