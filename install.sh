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
# ARUN_PG_CONTAINER (arun-pg), ARUN_PG_IMAGE (arun/pg:18), ARUN_PG_PROJECT (arun-pg), ARUN_PG_DATA (an existing data
# dir; unset: a named volume), ARUN_PG_ENV_FILE ($ARUN_HOME/pg.env: the server's password, a secret), ARUN_REF (the
# tag to build), ARUN_INSTALL_ROOT (~/.cargo), and any runtime setting `arun config` lists.
# Every ARUN_* setting is read as the binary reads it: the environment first, then $ARUN_HOME/arun.env (except
# ARUN_HOME itself, and ARUN_REF / ARUN_REPO, which name what to install, not the host). So a re-run (a version bump)
# sees the host's recorded config, never only the defaults:
#   - ARUN_DSN set (either place): the server is yours. No container is built, started or recreated.
#   - a container named ARUN_PG_CONTAINER exists: compose runs only when what it would render is what the container
#     runs (compose's config hash equals the container's), so `up` changes nothing; and the data must be the data it
#     runs on (ARUN_PG_DATA equal to its bind, or unset for its named volume). Anything else is refused with the line
#     that fixes it: never a recreate. A re-run never builds or upgrades an existing server's image.
set -euo pipefail

ARUN_VERSION=1.7.3                      # kept equal to Cargo.toml's (tests/cli.rs checks)
ARUN_REPO=${ARUN_REPO:-https://github.com/Umair444/agents-runtime}
ARUN_REF=${ARUN_REF:-v$ARUN_VERSION}
ARUN_HOME=${ARUN_HOME:-$HOME/.arun}
case $ARUN_HOME in /*) ;; *) ARUN_HOME=$PWD/$ARUN_HOME ;; esac   # as the binary: relative to the current directory
# arun's own config: what the environment leaves unset comes from arun.env (a key's first line, as the binary reads it)
RECORDED=" " FROM_FILE=" "              # the settings the host gave (environment or arun.env), not defaults
for k in ARUN_DSN ARUN_PG_PORT ARUN_PG_CONTAINER ARUN_PG_IMAGE ARUN_PG_PROJECT ARUN_PG_DATA ARUN_PG_ENV_FILE ARUN_GATEWAY ARUN_INSTALL_ROOT; do
  if [ -z "${!k:-}" ] && [ -f "$ARUN_HOME/arun.env" ]; then
    v=$(sed -n "s/^[[:space:]]*$k=//p" "$ARUN_HOME/arun.env" | head -1 | sed 's/[[:space:]]*$//')
    [ -z "$v" ] || { printf -v "$k" '%s' "$v"; FROM_FILE="$FROM_FILE$k "; }
  fi
  [ -z "${!k:-}" ] || RECORDED="$RECORDED$k "
done
recorded() { [[ $RECORDED == *" $1 "* ]]; }
ARUN_PG_PORT=${ARUN_PG_PORT:-5432}
ARUN_PG_CONTAINER=${ARUN_PG_CONTAINER:-arun-pg}
ARUN_PG_IMAGE=${ARUN_PG_IMAGE:-arun/pg:18}
ARUN_PG_ENV_FILE=${ARUN_PG_ENV_FILE:-$ARUN_HOME/pg.env}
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
# What needs root is checked first and said at once: every missing piece, and the lines that install it.
need=() fix=()
for t in git curl; do have $t || need+=("$t"); done
# a build (no arun $ARUN_VERSION installed yet) links with the system C toolchain; rustup does not bring one
[ "$("$ARUN_INSTALL_ROOT/bin/arun" --version 2>/dev/null)" = "arun $ARUN_VERSION" ] || have cc || need+=("a C compiler (cc)")
if [ ${#need[@]} -gt 0 ]; then
  if have apt-get; then fix+=("sudo apt-get update && sudo apt-get install -y git curl build-essential")
  else fix+=("install git, curl and a C toolchain (gcc or clang) with your package manager"); fi
fi
if [ -z "${ARUN_DSN:-}" ]; then
  if ! have docker; then
    need+=("Docker")
    fix+=("curl -fsSL https://get.docker.com | sudo sh     # or https://docs.docker.com/engine/install/"
          "sudo usermod -aG docker \$USER, then log out and in again")
  elif ! docker info >/dev/null 2>&1; then
    need+=("Docker access for $(id -un)")
    fix+=("sudo systemctl enable --now docker && sudo usermod -aG docker \$USER, then log out and in again")
  elif ! docker compose version >/dev/null 2>&1; then
    need+=("the Docker Compose plugin"); fix+=("install docker-compose-plugin with your package manager")
  fi
fi
if [ ${#need[@]} -gt 0 ]; then
  say "missing: $(IFS=,; echo "${need[*]}" | sed 's/,/, /g'). Each needs root; run:"
  for l in "${fix[@]}"; do printf '    %s\n' "$l" >&2; done
  fail "then run this again. (Bringing your own Postgres instead of Docker: ARUN_DSN=postgres://user@host:port/db before bash)"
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
  [[ $FROM_FILE == *" ARUN_DSN "* ]] && from="$ARUN_HOME/arun.env" || from="the environment"
  say "database server: yours (ARUN_DSN, from $from); no container is built, started or recreated"
else
  pgenv=$ARUN_PG_ENV_FILE
  export ARUN_PG_PORT ARUN_PG_CONTAINER ARUN_PG_IMAGE
  compose() { docker compose -f "$SRC/infra/pg/docker-compose.yml" --env-file "$pgenv" "$@"; }
  existing=
  [ -z "${ARUN_PG_DATA:-}" ] || export ARUN_PG_DATA
  if [ -n "$(docker ps -aq --filter "name=^${ARUN_PG_CONTAINER}\$")" ]; then
    # an EXISTING container: compose may touch it only when what it would render is exactly what the container runs
    # (compose's config hash equals the container's), so `up` is a no-op. Any rendered difference (port, image, env
    # file, data, ...) would RECREATE it: refused. The input checks below come first, each with its own fix line;
    # the data check is the belt the hash check backs. An existing container's image is never built.
    c=$ARUN_PG_CONTAINER
    refuse() { fail "container $c exists, and $1. Nothing was changed. Fix: $2 (in $ARUN_HOME/arun.env), then run this again; or, if it is your server, ARUN_DSN=postgres://<user>@127.0.0.1:<port>/<db>"; }
    label=$(docker inspect -f '{{index .Config.Labels "com.docker.compose.project"}}' "$c" 2>/dev/null || true)
    image=$(docker inspect -f '{{.Config.Image}}' "$c" 2>/dev/null || true)
    mount=$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/var/lib/postgresql"}}{{.Type}}|{{.Name}}|{{.Source}}{{end}}{{end}}' "$c" 2>/dev/null || true)
    IFS='|' read -r mtype mname msource <<<"$mount" || true
    recorded ARUN_PG_CONTAINER || refuse "ARUN_PG_CONTAINER is not recorded (a default named it)" "ARUN_PG_CONTAINER=$c"
    recorded ARUN_PG_PROJECT   || refuse "ARUN_PG_PROJECT is not recorded" "ARUN_PG_PROJECT=${label:-<its compose project>}"
    recorded ARUN_PG_IMAGE     || refuse "ARUN_PG_IMAGE is not recorded" "ARUN_PG_IMAGE=${image:-<its image>}"
    [ "$label" = "$ARUN_PG_PROJECT" ] || refuse "it belongs to compose project ${label:-(none)}, not ARUN_PG_PROJECT=$ARUN_PG_PROJECT" "ARUN_PG_PROJECT=${label:-<its project>}, if it is this server"
    [ -s "$pgenv" ] || refuse "its env file $pgenv is missing (a fresh one would hold another password)" "ARUN_PG_ENV_FILE=<the env file it was started with>"
    want=${ARUN_PG_DATA:-}; want=${want%/}; have=${msource%/}
    if [ -z "$mount" ]; then
      refuse "it mounts nothing at /var/lib/postgresql (not infra/pg's layout)" "ARUN_DSN=<its DSN> to use it as your own server"
    elif [ -n "$want" ]; then
      [ "$mtype" = bind ] && [ "$want" = "$have" ] || refuse "ARUN_PG_DATA=$ARUN_PG_DATA but it runs on $mtype ${msource:-$mname}" "ARUN_PG_DATA=$msource"
    else
      [ "$mtype" = volume ] && [ "$mname" = "$c-data" ] || refuse "it runs on $mtype ${msource:-$mname} but ARUN_PG_DATA is unset (compose would start it on an EMPTY volume)" "ARUN_PG_DATA=$msource"
    fi
    export ARUN_PG_PROJECT
    want_hash=$(compose config --hash pg 2>/dev/null | awk '$1 == "pg" { print $2 }' || true)
    have_hash=$(docker inspect -f '{{index .Config.Labels "com.docker.compose.config-hash"}}' "$c" 2>/dev/null || true)
    if [ -z "$want_hash" ] || [ "$want_hash" != "$have_hash" ]; then
      fail "container $c exists, and the config this would apply (compose config-hash ${want_hash:-unrendered}) is not the one it runs (${have_hash:-no config-hash label}): compose would RECREATE it. Nothing was changed. Fix: record in $ARUN_HOME/arun.env the settings it was started with (ARUN_PG_PORT, ARUN_PG_IMAGE, ARUN_PG_ENV_FILE, ARUN_PG_DATA); see what this would render with: docker compose -f $SRC/infra/pg/docker-compose.yml --env-file $pgenv config pg. Or, if it is your server, ARUN_DSN=postgres://<user>@127.0.0.1:<port>/<db>"
    fi
    existing=1
    say "database server: $c exists and runs exactly the recorded config (config-hash ${want_hash:0:12}; data ${ARUN_PG_DATA:-volume $c-data}): nothing to recreate"
  else
    ARUN_PG_PROJECT=${ARUN_PG_PROJECT:-arun-pg}
    if (exec 3<>"/dev/tcp/127.0.0.1/$ARUN_PG_PORT") 2>/dev/null; then
      fail "port $ARUN_PG_PORT is taken by another server: pick a free one (ARUN_PG_PORT=5433 ./install.sh) or use that server (ARUN_DSN=...)"
    fi
  fi
  export ARUN_PG_PROJECT
  if [ ! -s "$pgenv" ]; then        # a secret: created 0600 (umask binds only a new file, so any leftover goes first)
    rm -f "$pgenv"
    (umask 077; printf 'POSTGRES_PASSWORD=%s\n' "$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')" > "$pgenv")
  fi
  chmod 600 "$pgenv"
  pw=$(sed -n 's/^POSTGRES_PASSWORD=//p' "$pgenv")
  if [ -z "$existing" ] && ! docker image inspect "$ARUN_PG_IMAGE" >/dev/null 2>&1; then
    say "building $ARUN_PG_IMAGE (Postgres 18 + pgvector + PostGIS + AGE; several minutes, once)"
    docker build -q -t "$ARUN_PG_IMAGE" "$SRC/infra/pg" >/dev/null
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
  (umask 077; { grep -v -e '^ARUN_PG_CONTAINER=' -e '^ARUN_PG_IMAGE=' -e '^ARUN_PG_PROJECT=' -e '^ARUN_PG_PORT=' -e '^ARUN_PG_DATA=' \
                 -e '^ARUN_PG_ENV_FILE=' "$envf" 2>/dev/null || true
               echo "ARUN_PG_CONTAINER=$ARUN_PG_CONTAINER"; echo "ARUN_PG_IMAGE=$ARUN_PG_IMAGE"
               echo "ARUN_PG_PROJECT=$ARUN_PG_PROJECT"; echo "ARUN_PG_PORT=$ARUN_PG_PORT"
               [ -z "${ARUN_PG_DATA:-}" ] || echo "ARUN_PG_DATA=$ARUN_PG_DATA"
               [ "$ARUN_PG_ENV_FILE" = "$ARUN_HOME/pg.env" ] || echo "ARUN_PG_ENV_FILE=$ARUN_PG_ENV_FILE"; } > "$envf.tmp")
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
if have claude || [ -x "$HOME/.local/bin/claude" ]; then login="run \`claude\` once and log in (or give agents a credential)."
else login="install Claude Code (curl -fsSL https://claude.ai/install.sh | bash), run \`claude\` once and log in
    (or give agents a credential)."; fi
cat >&2 <<EOF

arun $version is installed and its checks are green.
next:
  run it as a service (root):
    sudo install -m 644 $ARUN_HOME/arun.service /etc/systemd/system/arun.service
    sudo systemctl daemon-reload && sudo systemctl enable --now arun
  or in the foreground:  $BIN run
  the Claude harness runs on this user's Claude login: $login
  a client registers itself:
    arun --version                          # the runtime is here (exit 0)
    arun database <client>                  # its own database on the runtime's server: prints its DSN
    arun client <tenant> <client>           # its token for the hub: prints it once
    hub: http://${hub:-127.0.0.1:8470}/mcp
EOF
case ":$ORIG_PATH:" in *":$ARUN_INSTALL_ROOT/bin:"*) ;; *)
  say "arun is not on your PATH yet; add it (then open a new shell):"
  printf '    echo '"'"'export PATH="%s/bin:$PATH"'"'"' >> ~/.bashrc\n' "$ARUN_INSTALL_ROOT" >&2 ;; esac
