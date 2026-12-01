#!/usr/bin/env bash
# install.sh's database step against a fake `docker` that records every call (no daemon, no network, no root). Each arm
# runs install.sh in a fresh sandbox HOME with fakes for docker, cargo, node, npm and an installed arun, and judges the
# docker calls it made:
#   A  arun.env names ARUN_DSN                         -> not one docker call (the server is the operator's)
# The fake answers `compose ... config --hash pg` with a hash of what compose would render (port, image, project,
# container, data, the env file's content) and `inspect` with the container's own config-hash label (FAKE_CHASH, the
# hash of the config it was started with), so compose's recreate rule is modelled: equal = `up` is a no-op.
#   B1 a container exists, bind-mounted, ARUN_PG_DATA unset   -> refused, no up, no build
#   B2 the same, ARUN_PG_DATA a different path                -> refused, no up, no build
#   B3 the same, everything as it runs (data = mount Source)  -> up (a no-op), no build
#   B4 the same, data matching but the project not recorded   -> refused
#   E1 as B3 but ARUN_PG_PORT another port                    -> refused (config-hash differs), no up, no build
#   E2 as B3 but ARUN_PG_IMAGE another image                  -> refused, no up, no build
#   E3 as B3 but ARUN_PG_ENV_FILE another (non-empty) file    -> refused, no up, no build
#   C  a fresh host                                    -> build + up; pg.env is 0600; arun.env records the server
#   D  a container on its own named volume, as it runs -> up (a plain re-run is not refused), no build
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
  "compose "*)
    if [[ " $* " == *" config --hash pg "* ]]; then
      ef=; prev=; for a in "$@"; do [ "$prev" = --env-file ] && ef=$a; prev=$a; done
      echo "pg $(printf '%s|' "$ARUN_PG_PORT" "$ARUN_PG_IMAGE" "$ARUN_PG_PROJECT" "$ARUN_PG_CONTAINER" "${ARUN_PG_DATA:-}" "$(cat "$ef" 2>/dev/null)" | md5sum | cut -d' ' -f1)"
    fi
    exit 0 ;;
  "inspect -f")
    case "$3" in
      *compose.project*) [ -n "${FAKE_EXISTS:-}" ] && echo "${FAKE_PROJECT:-}" ;;
      *config-hash*) echo "${FAKE_CHASH:-}" ;;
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
compose_calls() { grep -c '^docker compose -f.* up -d' "$log"; }
builds() { grep -c '^docker build' "$log"; }
show() { sed 's/^/       | /' "$out" | tail -4; }

# truth <VAR=value ...>: the config-hash of a container started with these settings (and pg.env POSTGRES_PASSWORD=x)
truth() {
  local d=$SB/truth; fakes "$d"; echo POSTGRES_PASSWORD=x > "$d/pg.env"
  env -i PATH=/usr/bin:/bin FAKE_LOG=/dev/null "$@" "$d/docker" compose -f x --env-file "$d/pg.env" config --hash pg | cut -d' ' -f2
}
echo "install.sh with a fake docker (sandboxes under $SB)"
REC="ARUN_PG_CONTAINER=srv-pg
ARUN_PG_IMAGE=x/pg:18
ARUN_PG_PROJECT=srv
ARUN_PG_PORT=59991"
SRV=$(truth ARUN_PG_CONTAINER=srv-pg ARUN_PG_IMAGE=x/pg:18 ARUN_PG_PROJECT=srv ARUN_PG_PORT=59991 ARUN_PG_DATA=/srv/pgdata)
EXIST=(FAKE_EXISTS=1 FAKE_PROJECT=srv FAKE_MOUNT="bind||/srv/pgdata" FAKE_CHASH=$SRV)

arm A "ARUN_DSN=postgres://u@127.0.0.1:59991/arun" 0
if [ $rc = 0 ] && [ ! -s "$log" ] && grep -q 'yours (ARUN_DSN, from .*arun.env)' "$out"; then ok "A  ARUN_DSN in arun.env: no docker call at all (rc 0)"; else bad "A  rc=$rc, docker calls: $(wc -l < "$log")"; show; fi

arm B1 "$REC" 1 "${EXIST[@]}"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ] && grep -q 'ARUN_PG_DATA is unset' "$out" && grep -q 'ARUN_PG_DATA=/srv/pgdata' "$out"; then
  ok "B1 existing bind, ARUN_PG_DATA unset: refused (rc $rc), no compose, no build, the fix line names the bind"; else bad "B1 rc=$rc compose=$(compose_calls) build=$(builds)"; show; fi

arm B2 "$REC
ARUN_PG_DATA=/srv/elsewhere" 1 "${EXIST[@]}"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ]; then ok "B2 existing bind, ARUN_PG_DATA another path: refused (rc $rc), no compose"; else bad "B2 rc=$rc compose=$(compose_calls)"; show; fi

arm B3 "$REC
ARUN_PG_DATA=/srv/pgdata" 1 "${EXIST[@]}"
if [ $rc = 0 ] && [ "$(compose_calls)" -ge 1 ] && [ "$(builds)" = 0 ] && grep -q '^ARUN_PG_DATA=/srv/pgdata$' "$H/home/.arun/arun.env"; then
  ok "B3 existing bind, everything as it runs: up (a no-op, rc 0), no build, ARUN_PG_DATA kept in arun.env"; else bad "B3 rc=$rc up=$(compose_calls) build=$(builds)"; show; fi

for e in "E1 ARUN_PG_PORT=5433 port" "E2 ARUN_PG_IMAGE=x/pg:19 image"; do
  set -- $e
  arm "$1" "$REC
ARUN_PG_DATA=/srv/pgdata" 1 "${EXIST[@]}" "$2"
  if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ] && grep -q "(compose config-hash [0-9a-f]\{32\}) is not the one it runs ($SRV)" "$out"; then
    ok "$1 data matches, another $3 ($2): refused (rc $rc), both hashes printed, no up, no build"; else bad "$1 rc=$rc up=$(compose_calls) build=$(builds)"; show; fi
done

mkdir -p "$SB/E3env"; (umask 077; echo POSTGRES_PASSWORD=y > "$SB/E3env/other.env")
arm E3 "$REC
ARUN_PG_DATA=/srv/pgdata
ARUN_PG_ENV_FILE=$SB/E3env/other.env" 1 "${EXIST[@]}"
if [ $rc != 0 ] && [ "$(compose_calls)" = 0 ] && [ "$(builds)" = 0 ] && grep -q 'compose would RECREATE' "$out"; then
  ok "E3 data matches, another non-empty env file: refused (rc $rc), no up, no build"; else bad "E3 rc=$rc up=$(compose_calls) build=$(builds)"; show; fi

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
ARUN_PG_PORT=59993" 1 FAKE_EXISTS=1 FAKE_PROJECT=arun-pg FAKE_MOUNT="volume|arun-pg-data|/var/lib/docker/volumes/arun-pg-data/_data" \
  FAKE_CHASH="$(truth ARUN_PG_CONTAINER=arun-pg ARUN_PG_IMAGE=arun/pg:18 ARUN_PG_PROJECT=arun-pg ARUN_PG_PORT=59993)"
if [ $rc = 0 ] && [ "$(compose_calls)" -ge 1 ] && [ "$(builds)" = 0 ]; then ok "D  existing container on its named volume, as it runs: up (rc 0), no build"; else bad "D  rc=$rc up=$(compose_calls) build=$(builds)"; show; fi

echo "install_test: $fails failed"
exit $((fails > 0))
