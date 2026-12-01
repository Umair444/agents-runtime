# arun's database server: Postgres 18 with pgvector, PostGIS and Apache AGE, so the runtime and the clients that share
# its server (each in a database of its own) get vectors, geodata and graphs from one engine.
#
# Built by install.sh when the image is missing:  docker build -t arun/pg:18 infra/pg
# Build rules:
#   * Never build onto a tag a container runs: build a candidate tag, prove it on a copy of the data, then retag and
#     recreate. The compose file has no `build:` for this reason (`compose up --build` would retag under a live server).
#   * Everything is pinned (base by digest, AGE by commit, apt packages by version). PGDG's main repo keeps only recent
#     versions, so each stage also reads PGDG's archive (apt-archive.postgresql.org, every version ever published):
#     a pin keeps building after main prunes it. Bump a pin only on purpose, together with its LABEL below.
#   * AGE is never in shared_preload_libraries (a broken .so would stop the server): `LOAD 'age'` per session, and
#     its extension in a database of its own, so a dump of any other database never depends on it.
# One recipe: a client that ran its own copy of this file (labelled with its own prefix) keeps its running
# server; `arun doctor` judges that image by what it serves (the ext lines: versions offered and installed) and says its
# provenance is not checked, since it carries no arun.pg.* labels. Its next rebuild is from this file.

FROM postgres:18-bookworm@sha256:afc7e2d441324c0388fa80c3d24f733b4194a4eb7f47dd8ee2b08eb1a24a647c AS agebuild
COPY pgdg-archive.sh /usr/local/bin/
# the server headers are pinned to the base image's own server: headers newer than the server build an age.so that
# fails to load ("undefined symbol: heap_datum_check", measured with 18.7 headers on an 18.6 server)
RUN set -eux; \
    /usr/local/bin/pgdg-archive.sh; \
    apt-get install -y --no-install-recommends \
        git build-essential \
        "postgresql-server-dev-18=$(dpkg-query -W -f='${Version}' postgresql-18)" \
        bison flex zlib1g-dev libreadline-dev; \
    rm -rf /var/lib/apt/lists/*
# the PG18 line's 1.8.0 tag (PG18/v1.8.0-rc0), resolved to its commit
ARG AGE_REF=e43dc1a12b78fba4acef9835b2b10379b8d243b4
RUN set -eux; \
    git clone https://github.com/apache/age /age; \
    cd /age; \
    git checkout --detach "$AGE_REF"; \
    make PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config -j"$(nproc)"; \
    make PG_CONFIG=/usr/lib/postgresql/18/bin/pg_config install

FROM postgres:18-bookworm@sha256:afc7e2d441324c0388fa80c3d24f733b4194a4eb7f47dd8ee2b08eb1a24a647c
COPY pgdg-archive.sh /usr/local/bin/
RUN set -eux; \
    /usr/local/bin/pgdg-archive.sh; \
    apt-get install -y --no-install-recommends \
        postgresql-18-pgvector=0.8.6-1.pgdg12+2 \
        postgresql-18-postgis-3=3.6.4+dfsg-2.pgdg12+1 \
        postgresql-18-postgis-3-scripts=3.6.4+dfsg-2.pgdg12+1; \
    rm -rf /var/lib/apt/lists/*
COPY --from=agebuild /usr/lib/postgresql/18/lib/age.so /usr/lib/postgresql/18/lib/
COPY --from=agebuild /usr/share/postgresql/18/extension/age* /usr/share/postgresql/18/extension/

# the extension versions this image declares (compare with pg_extension.extversion after a rebuild)
LABEL arun.pg.age_version="1.8.0" \
      arun.pg.vector_version="0.8.6" \
      arun.pg.postgis_version="3.6.4"
