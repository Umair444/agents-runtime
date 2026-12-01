#!/bin/sh
# apt for this image's build stages: PGDG's archive beside its main repo, so a pinned version that main has pruned
# still installs (apt-archive.postgresql.org keeps every version ever published, under the same signing key).
set -eu
apt-get update
apt-get install -y --no-install-recommends ca-certificates   # the archive is https-only
. /etc/os-release
echo "deb [signed-by=/usr/local/share/keyrings/postgres.gpg.asc] https://apt-archive.postgresql.org/pub/repos/apt $VERSION_CODENAME-pgdg-archive main" \
  > /etc/apt/sources.list.d/pgdg-archive.list
apt-get update
