#!/usr/bin/env bash
# install.sh's database step against a fake `docker` that records every call (no daemon, no network, no root). Each arm
# runs install.sh in a fresh sandbox HOME with fakes for docker, cargo, node, npm and an installed arun, and judges the
# docker calls it made:
#   A  arun.env names ARUN_DSN                         -> not one docker call (the server is the operator's)
#   B1 a container exists, bind-mounted, ARUN_PG_DATA unset   -> refused, no compose, no build
#   B2 the same, ARUN_PG_DATA a different path                -> refused, no compose, no build
#   B3 the same, ARUN_PG_DATA = the mount's Source            -> compose up (the only existing-container arm that runs)
#   B4 the same, ARUN_PG_DATA matching but the project not recorded -> refused
#   C  a fresh host                                    -> build + compose up; pg.env is 0600; arun.env records the server
#   D  a container on its own named volume, recorded   -> compose up (a plain re-run is not refused)
set -u
cd "$(dirname "$0")/.."
ROOT=$PWD
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
fails=0; ok() { echo "  ok   $1"; }; bad() { echo "  FAIL $1"; fails=$((fails+1)); }
SB=$(mktemp -d); trap 'rm -rf "$SB"' EXIT

fakes() {   # fakes <bin dir>
  local b=$1; mkdir -p "$b"
  cat > "$b/docker" <<'EOF'
#!/usr/bin/env bash
echo "docker $*" >> "$FAKE_LOG"
case "$1 ${2:-}" in
  "info "*|"compose version") exit 0 ;;
  "ps "*) [ -n "${FAKE_EXISTS:-}" ] && echo 0123456789ab; exit 0 ;;
  "image inspect") [ -n "${FAKE_IMAGE:-}" ] && exit 0 || exit 1 ;;
  "build "*) exit 0 ;;
  "compose "*) exit 0 ;;
  "inspect -f")
    case "$3" in
      *compose.project*) [ -n "${FAKE_EXISTS:-}" ] && echo "${FAKE_PROJECT:-}" ;;
      *Config.Image*) echo "${FAKE_CIMAGE:-x/pg:18}" ;;
      *Mounts*) echo "${FAKE_MOUNT:-}" ;;
      *Health*) echo healthy ;;
    esac; exit 0 ;;
esac
exit 0
EOF
  cat > "$b/cargo" <<'EOF'
#!/usr/bin/env bash
[ "${1:-}" = --version ] && echo "cargo 1.80.0" && exit 0
echo "fake cargo: $*" >&2; exit 1
EOF
  cat > "$b/node" <<EOF
#!/usr/bin/env bash
case "\$*" in --version) echo v22.12.0 ;; *process.versions*) echo 22 ;; *claude-agent-acp*) echo 0.113.0 ;; esac
EOF
  printf '#!/usr/bin/env bash\nexit 0\n' > "$b/npm"
  cat > "$b/arun" <<EOF
#!/usr/bin/env bash
[ "\${1:-}" = --version ] && echo "arun $VERSION"
exit 0
EOF
  chmod +x "$b"/*
}

# arm <name> <arun.env text> <pg.env? 1/0> [VAR=value ...]: runs install.sh; leaves rc, log, out
arm() {
  local name=$1 envtext=$2 pgenv=$3; shift 3
  local h=$SB/$name; mkdir -p "$h/home/.arun" "$h/root/bin"
  fakes "$h/fake"; cp "$h/fake/arun" "$h/root/bin/arun"
  [ -z "$envtext" ] || printf '%s\n' "$envtext" > "$h/home/.arun/arun.env"
  [ "$pgenv" = 1 ] && (umask 077; echo POSTGRES_PASSWORD=x > "$h/home/.arun/pg.env")
  : > "$h/docker.log"
  env -i HOME="$h/home" PATH="$h/fake:/usr/bin:/bin" FAKE_LOG="$h/docker.log" ARUN_INSTALL_ROOT="$h/root" \
      PGPASSFILE="$h/home/.pgpass" "$@" bash "$ROOT/install.sh" --yes > "$h/out" 2>&1
  rc=$?; log=$h/docker.log; out=$h/out; H=$h
}
compose_calls() { grep -c '^docker compose -f' "$log"; }
builds() { grep -c '^docker build' "$log"; }
show() { sed 's/^/       | /' "$out" | tail -4; }

echo "install.sh with a fake docker (sandboxes under $SB)"
REC="ARUN_PG_CONTAINER=srv-pg
ARUN_PG_IMAGE=x/pg:18
ARUN_PG_PROJECT=srv
ARUN_PG_PORT=59991"

arm A "ARUN_DSN=postgres://u@127.0.0.1:59991/arun" 0
if [ $rc = 0 ] && [ ! -s "$log" ] && grep -q 'yours (ARUN_DSN, from .*arun.env)' "$out"; then ok "A  ARUN_DSN in arun.env: no docker call at all (rc 0)"; else bad "A  rc=$rc, docker calls: $(wc -l < "$log")"; show; fi

arm B1 "$REC" 1 FAKE_EXISTS=1 FAKE_PROJECT=srv FAKE_MOUNT="bind||/srv/pgdata"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ] && grep -q 'ARUN_PG_DATA is unset' "$out" && grep -q 'ARUN_PG_DATA=/srv/pgdata' "$out"; then
  ok "B1 existing bind, ARUN_PG_DATA unset: refused (rc $rc), no compose, no build, the fix line names the bind"; else bad "B1 rc=$rc compose=$(compose_calls) build=$(builds)"; show; fi

arm B2 "$REC
ARUN_PG_DATA=/srv/elsewhere" 1 FAKE_EXISTS=1 FAKE_PROJECT=srv FAKE_MOUNT="bind||/srv/pgdata"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ]; then ok "B2 existing bind, ARUN_PG_DATA another path: refused (rc $rc), no compose"; else bad "B2 rc=$rc compose=$(compose_calls)"; show; fi

arm B3 "$REC
ARUN_PG_DATA=/srv/pgdata/" 1 FAKE_EXISTS=1 FAKE_PROJECT=srv FAKE_MOUNT="bind||/srv/pgdata" FAKE_IMAGE=1
if [ $rc = 0 ] && [ "$(compose_calls)" -ge 1 ] && grep -q 'up -d' "$log" && grep -q '^ARUN_PG_DATA=/srv/pgdata/$' "$H/home/.arun/arun.env"; then
  ok "B3 existing bind, ARUN_PG_DATA = its Source: compose up (rc 0), ARUN_PG_DATA kept in arun.env"; else bad "B3 rc=$rc compose=$(compose_calls)"; show; fi

arm B4 "ARUN_PG_CONTAINER=srv-pg
ARUN_PG_IMAGE=x/pg:18
ARUN_PG_DATA=/srv/pgdata" 1 FAKE_EXISTS=1 FAKE_PROJECT=srv FAKE_MOUNT="bind||/srv/pgdata"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && grep -q 'ARUN_PG_PROJECT=srv' "$out"; then ok "B4 data matches but the project is not recorded: refused, the fix names it"; else bad "B4 rc=$rc compose=$(compose_calls)"; show; fi

arm C "" 0 ARUN_PG_PORT=59992
mode=$(stat -c %a "$H/home/.arun/pg.env" 2>/dev/null)
if [ $rc = 0 ] && [ "$(builds)" = 1 ] && [ "$(compose_calls)" -ge 1 ] && [ "$mode" = 600 ] && grep -q '^ARUN_PG_CONTAINER=arun-pg$' "$H/home/.arun/arun.env"; then
  ok "C  fresh host: build + compose up (rc 0), pg.env 0600, arun.env names the container"; else bad "C  rc=$rc build=$(builds) compose=$(compose_calls) pg.env=$mode"; show; fi

arm D "ARUN_PG_CONTAINER=arun-pg
ARUN_PG_IMAGE=arun/pg:18
ARUN_PG_PROJECT=arun-pg
ARUN_PG_PORT=59993" 1 FAKE_EXISTS=1 FAKE_PROJECT=arun-pg FAKE_MOUNT="volume|arun-pg-data|/var/lib/docker/volumes/arun-pg-data/_data" FAKE_IMAGE=1
if [ $rc = 0 ] && [ "$(compose_calls)" -ge 1 ]; then ok "D  existing container on its named volume, recorded: compose up (rc 0)"; else bad "D  rc=$rc compose=$(compose_calls)"; show; fi

echo "install_test: $fails failed"
exit $((fails > 0))
