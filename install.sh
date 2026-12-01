#!/usr/bin/env bash
# arun installer: everything a multi-agent runtime needs on one host, as the user who will run it.
#
#   curl -fsSL https://raw.githubusercontent.com/Umair444/agents-runtime/main/install.sh | bash -s -- --yes
#   ./install.sh            (from a checkout: builds that checkout)
#
# Steps, each skipped when already done (re-running is safe):
#   1. dependencies    git, curl, Docker (checked: it needs root to install), Rust and Node (installed per user)
#   2. source          this checkout, or a clone of $ARUN_REF into $ARUN_HOME/src
#   3. database server Postgres 18 (+ pgvector, PostGIS, AGE) in Docker, loopback only (infra/pg); skipped when you
#                      bring your own server: ARUN_DSN=postgres://user@host:port/db ./install.sh
#   4. arun            the binary (cargo install; a release download can take this step's place)
#   5. harness         Claude Code over ACP (npm, under $ARUN_HOME)
#   6. arun init       the runtime's database and schema, harnesses.json, arun.env, arun.service
#   7. arun doctor     every check green, or the line saying what is not
# It never runs sudo: a step that needs root is printed for you to run. It asks before downloading a toolchain
# (--yes answers yes). Settings, all optional: ARUN_HOME (~/.arun), ARUN_DSN (your own server), ARUN_PG_PORT (5432),
# ARUN_PG_CONTAINER (arun-pg), ARUN_PG_IMAGE (arun/pg:18), ARUN_PG_PROJECT (the existing container's compose project,
# else arun-pg), ARUN_PG_DATA (an existing data dir; unset: a named volume), ARUN_REF (the tag to build), ARUN_INSTALL_ROOT (~/.cargo),
# and any runtime setting `arun help run` lists (recorded in arun.env by `arun init`).
set -euo pipefail

ARUN_VERSION=1.7.0                      # kept equal to Cargo.toml's (tests/cli.rs checks)
ARUN_REPO=${ARUN_REPO:-https://github.com/Umair444/agents-runtime}
ARUN_REF=${ARUN_REF:-v$ARUN_VERSION}
ARUN_HOME=${ARUN_HOME:-$HOME/.arun}
ARUN_PG_PORT=${ARUN_PG_PORT:-5432}
ARUN_PG_CONTAINER=${ARUN_PG_CONTAINER:-arun-pg}
ARUN_PG_IMAGE=${ARUN_PG_IMAGE:-arun/pg:18}
ARUN_INSTALL_ROOT=${ARUN_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}
ACP_VERSION=0.113.0                     # @agentclientprotocol/claude-agent-acp
NODE_VERSION=22.12.0                    # used only when no node >= 20 is on PATH
YES=${ARUN_YES:-}
ORIG_PATH=$PATH

for a in "$@"; do
  case $a in
    -y|--yes) YES=1 ;;
    -h|--help) [ -f "$0" ] && sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) echo "install.sh: unknown argument $a (try --help)" >&2; exit 2 ;;
  esac
done

say()  { printf 'arun install: %s\n' "$*" >&2; }
fail() { printf 'arun install: FAILED: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
ask()  {   # ask "question": yes with --yes; no answer possible (no terminal) = no
  [ -n "$YES" ] && return 0
  [ -r /dev/tty ] || return 1
  local r; printf 'arun install: %s [y/N] ' "$1" >&2; read -r r </dev/tty; [[ $r == [yY]* ]]
}
export ARUN_HOME
mkdir -p "$ARUN_HOME"; chmod 700 "$ARUN_HOME"

# ── 1. dependencies ─────────────────────────────────────────────────────────────────────────────────────────────────
for t in git curl; do have $t || fail "$t is missing: install it with your package manager (e.g. sudo apt install $t), then run this again"; done
if [ -z "${ARUN_DSN:-}" ]; then
  have docker || fail "Docker is missing (it needs root to install): https://docs.docker.com/engine/install/ , then
    sudo usermod -aG docker \$USER   (log in again), and run this again. Or bring your own Postgres: ARUN_DSN=... ./install.sh"
  docker info >/dev/null 2>&1 || fail "Docker is installed but this user cannot reach it: sudo systemctl enable --now docker; sudo usermod -aG docker \$USER (log in again)"
  docker compose version >/dev/null 2>&1 || fail "the Docker Compose plugin is missing: install docker-compose-plugin with your package manager"
fi
[ -d "$ARUN_INSTALL_ROOT/bin" ] && PATH="$ARUN_INSTALL_ROOT/bin:$PATH"
[ -x "$HOME/.cargo/bin/cargo" ] && PATH="$HOME/.cargo/bin:$PATH"
if ! have cargo; then
  ask "Rust is missing. Install it for this user with rustup (https://rustup.rs, no root)?" \
    || fail "Rust is needed to build arun: curl --proto '=https' -sSf https://sh.rustup.rs | sh, then run this again"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal >&2
  PATH="$HOME/.cargo/bin:$PATH"
fi
[ -x "$ARUN_HOME/node/bin/node" ] && PATH="$ARUN_HOME/node/bin:$PATH"
node_ok() { have node && [ "$(node -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)" -ge 20 ]; }
if ! node_ok; then
  case $(uname -m) in x86_64) na=x64 ;; aarch64|arm64) na=arm64 ;; *) fail "no Node build for $(uname -m): install Node >= 20, then run this again" ;; esac
  ask "Node >= 20 is missing (the Claude harness runs on it). Download Node $NODE_VERSION into $ARUN_HOME/node (no root)?" \
    || fail "Node >= 20 is needed for the Claude harness: install it (https://nodejs.org), then run this again"
  rm -rf "$ARUN_HOME/node.tmp"; mkdir -p "$ARUN_HOME/node.tmp"
  curl -fsSL "https://nodejs.org/dist/v$NODE_VERSION/node-v$NODE_VERSION-linux-$na.tar.xz" | tar -xJ --strip-components=1 -C "$ARUN_HOME/node.tmp"
  rm -rf "$ARUN_HOME/node"; mv "$ARUN_HOME/node.tmp" "$ARUN_HOME/node"
  PATH="$ARUN_HOME/node/bin:$PATH"
fi
say "dependencies ok (cargo $(cargo --version | cut -d' ' -f2), node $(node --version))"

# ── 2. source ───────────────────────────────────────────────────────────────────────────────────────────────────────
here=$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)
if [ -n "$here" ] && [ -f "$here/Cargo.toml" ] && grep -q '^name = "arun"' "$here/Cargo.toml"; then
  SRC=$here
else
  SRC=$ARUN_HOME/src
  if [ -d "$SRC/.git" ]; then git -C "$SRC" fetch -q --depth 1 origin "refs/tags/$ARUN_REF:refs/tags/$ARUN_REF" 2>/dev/null || git -C "$SRC" fetch -q --depth 1 origin "$ARUN_REF"
    git -C "$SRC" checkout -q --detach FETCH_HEAD 2>/dev/null || git -C "$SRC" checkout -q --detach "$ARUN_REF"
  else git clone -q --depth 1 --branch "$ARUN_REF" "$ARUN_REPO" "$SRC"; fi
fi
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -1)
say "source $SRC (arun $version)"

# ── 3. database server ──────────────────────────────────────────────────────────────────────────────────────────────
if [ -n "${ARUN_DSN:-}" ]; then
  say "database server: yours (ARUN_DSN); no container"
else
  pgenv=$ARUN_HOME/pg.env
  if [ ! -s "$pgenv" ]; then
    (umask 077; printf 'POSTGRES_PASSWORD=%s\n' "$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')" > "$pgenv")
  fi
  pw=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$pgenv")
  # the compose project is fixed, never derived: a container this file started before keeps the project it has (until
  # 1.7 the project followed the container's name), else arun-pg
  : "${ARUN_PG_PROJECT:=$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' "$ARUN_PG_CONTAINER" 2>/dev/null || true)}"
  ARUN_PG_PROJECT=${ARUN_PG_PROJECT:-arun-pg}
  export ARUN_PG_PORT ARUN_PG_CONTAINER ARUN_PG_IMAGE ARUN_PG_PROJECT
  [ -z "${ARUN_PG_DATA:-}" ] || export ARUN_PG_DATA
  compose() { docker compose -f "$SRC/infra/pg/docker-compose.yml" --env-file "$pgenv" "$@"; }
  if ! docker image inspect "$ARUN_PG_IMAGE" >/dev/null 2>&1; then
    say "building $ARUN_PG_IMAGE (Postgres 18 + pgvector + PostGIS + AGE; several minutes, once)"
    docker build -q -t "$ARUN_PG_IMAGE" "$SRC/infra/pg" >/dev/null
  fi
  if [ -z "$(docker ps -aq --filter "name=^${ARUN_PG_CONTAINER}\$")" ] && (exec 3<>"/dev/tcp/127.0.0.1/$ARUN_PG_PORT") 2>/dev/null; then
    fail "port $ARUN_PG_PORT is taken by another server: pick a free one (ARUN_PG_PORT=5433 ./install.sh) or use that server (ARUN_DSN=...)"
  fi
  compose up -d --quiet-pull >/dev/null 2>&1 || compose up -d
  deadline=$((SECONDS + 180))
  until [ "$(docker inspect -f '{{.State.Health.Status}}' "$ARUN_PG_CONTAINER" 2>/dev/null)" = healthy ]; do
    [ $SECONDS -lt $deadline ] || fail "the database server is not healthy after 180s: docker logs $ARUN_PG_CONTAINER"
    sleep 2
  done
  # the password lives in libpq's password file (PGPASSFILE, else ~/.pgpass), so no DSN carries it: not arun.env, not a
  # client's config. The file is rewritten under umask 077: never readable by others, not even for a moment.
  pgpass=${PGPASSFILE:-$HOME/.pgpass}
  line="127.0.0.1:$ARUN_PG_PORT:*:arun:$pw"
  if ! grep -qxF "$line" "$pgpass" 2>/dev/null; then
    rm -f "$pgpass.tmp"              # umask binds only a NEW file: a leftover .tmp would keep its old mode
    (umask 077; { grep -v "^127\.0\.0\.1:$ARUN_PG_PORT:\*:arun:" "$pgpass" 2>/dev/null || true; echo "$line"; } > "$pgpass.tmp")
    mv "$pgpass.tmp" "$pgpass"
  fi
  chmod 600 "$pgpass"
  export ARUN_DSN="postgres://arun@127.0.0.1:$ARUN_PG_PORT/arun"
  # the container is the runtime's own: arun.env names it (and its image), so `arun doctor` judges it and a client finds
  # it. `arun init` keeps these lines.
  envf=$ARUN_HOME/arun.env
  rm -f "$envf.tmp"
  (umask 077; { grep -v -e '^ARUN_PG_CONTAINER=' -e '^ARUN_PG_IMAGE=' -e '^ARUN_PG_PROJECT=' -e '^ARUN_PG_PORT=' "$envf" 2>/dev/null || true
               echo "ARUN_PG_CONTAINER=$ARUN_PG_CONTAINER"; echo "ARUN_PG_IMAGE=$ARUN_PG_IMAGE"
               echo "ARUN_PG_PROJECT=$ARUN_PG_PROJECT"; echo "ARUN_PG_PORT=$ARUN_PG_PORT"; } > "$envf.tmp")
  mv "$envf.tmp" "$envf"
  say "database server $ARUN_PG_CONTAINER healthy on 127.0.0.1:$ARUN_PG_PORT (password in $pgpass; container named in $envf)"
fi

# ── 4. arun ─────────────────────────────────────────────────────────────────────────────────────────────────────────
BIN=$ARUN_INSTALL_ROOT/bin/arun
install_binary() {   # the one place the binary comes from: a release download can replace this build
  say "building arun $version (cargo install; a few minutes, once per version)"
  cargo install --quiet --locked --force --path "$SRC" --root "$ARUN_INSTALL_ROOT"
}
[ "$("$BIN" --version 2>/dev/null)" = "arun $version" ] || install_binary
[ "$("$BIN" --version 2>/dev/null)" = "arun $version" ] || fail "$BIN does not report arun $version"
say "arun $version at $BIN"

# ── 5. harness: Claude Code over ACP ────────────────────────────────────────────────────────────────────────────────
acp=$ARUN_HOME/acp
if [ "$(node -p "require('$acp/node_modules/@agentclientprotocol/claude-agent-acp/package.json').version" 2>/dev/null)" != "$ACP_VERSION" ]; then
  say "installing claude-agent-acp $ACP_VERSION"
  mkdir -p "$acp"
  npm install --silent --no-fund --no-audit --prefix "$acp" "@agentclientprotocol/claude-agent-acp@$ACP_VERSION" >/dev/null
fi
PATH="$acp/node_modules/.bin:$PATH"   # `arun init` writes the resolved path and this PATH into harnesses.json
say "harness claude-agent-acp $ACP_VERSION"

# ── 6 and 7. init, doctor ───────────────────────────────────────────────────────────────────────────────────────────
# the standard install runs the gateway (agents with a credential reach their model through it)
"$BIN" init --gateway "${ARUN_GATEWAY:-127.0.0.1:8480}" 2>&1 | sed '/^$/,$d' >&2   # its own "next:" is the one below
echo >&2
"$BIN" doctor >&2 || fail "doctor found a problem (above); fix it and run this again"

hub=$(sed -n 's/^ARUN_HUB=//p' "$ARUN_HOME/arun.env")
cat >&2 <<EOF

arun $version is installed and its checks are green.
next:
  run it as a service (root):
    sudo install -m 644 $ARUN_HOME/arun.service /etc/systemd/system/arun.service
    sudo systemctl daemon-reload && sudo systemctl enable --now arun
  or in the foreground:  $BIN run
  the Claude harness runs on this user's Claude login: run \`claude\` once and log in (or give agents a credential).
  a client registers itself:
    arun --version                          # the runtime is here (exit 0)
    arun database <client>                  # its own database on the runtime's server: prints its DSN
    arun client <tenant> <client>           # its token for the hub: prints it once
    hub: http://${hub:-127.0.0.1:8470}/mcp
EOF
case ":$ORIG_PATH:" in *":$ARUN_INSTALL_ROOT/bin:"*) ;; *) say "note: add $ARUN_INSTALL_ROOT/bin to your PATH" ;; esac
