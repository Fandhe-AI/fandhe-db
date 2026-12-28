#!/usr/bin/env bash
# Issue #4529（SQL-43 のポインタ）の libpq `target_session_attrs` 実接続照合。
#
# PostgreSQL 17 のプライマリ・スタンバイ・読み取り専用プライマリと、本サーバーのプライマリ・読み取り
# レプリカへ、`postgres:17.11` イメージ内の psql（libpq 17）で 4 値を指定して接続し、受理・拒否を
# 並べる。docker を要する手動専用ツールで、Make ターゲット・CI には載せない
# （scripts/pg17_compare.sh と同じ位置づけ）。結果は
# docs/design/system-catalog-tenant-boundary.md「P5・P8 の実装（#4529）」に記録する。
#
# 使い方: scripts/target_session_attrs_compare.sh
# 環境変数: PG17_IMAGE（既定 postgres:17.11）
# 終了コード: 0 一致、1 差あり、2 実行失敗・使用法の誤り。
#
# 前提: Linux（コンテナは `--network host`）。待ち受けはループバックだけで、パスワードは実行ごとの
# 乱数を環境変数で渡す。作ったコンテナ・プロセス・作業領域だけを trap で片付ける。

set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
source "${DIR}/lib.sh"

PG17_IMAGE="${PG17_IMAGE:-postgres:17.11}"
BIN="${ROOT_DIR}/target/release/wire-server"
USER_NAME="alice"
ROLE="replica-1"
ATTRS=(read-write read-only primary standby)

fail() {
    echo "ERROR: $*" >&2
    exit 2
}

[ "$#" -eq 0 ] || fail "usage: scripts/target_session_attrs_compare.sh"
command -v docker >/dev/null 2>&1 || fail "docker is required (install Docker and pull ${PG17_IMAGE})"
command -v python3 >/dev/null 2>&1 || fail "python3 is required"
docker image inspect "${PG17_IMAGE}" >/dev/null 2>&1 \
    || fail "image ${PG17_IMAGE} not found locally (run: docker pull ${PG17_IMAGE})"

echo "building wire-server (release)" >&2
(cd "${ROOT_DIR}" && cargo build --release -p fandhe-db-wire-server --bin wire-server) \
    || fail "failed to build wire-server"

WORKDIR="$(mktemp -d)"
chmod 700 "${WORKDIR}"
PREFIX="fandhe-tsa-$$-${RANDOM}"
containers=()
server_pids=()

# shellcheck disable=SC2329 # trap 経由で呼ばれる
cleanup() {
    local p c
    for p in "${server_pids[@]}"; do
        kill "${p}" 2>/dev/null || true
        wait "${p}" 2>/dev/null || true
    done
    for c in "${containers[@]}"; do
        docker rm -fv "${c}" >/dev/null 2>&1 || true
    done
    rm -rf "${WORKDIR}"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

random_secret() {
    python3 -c 'import secrets; print(secrets.token_hex(12))'
}

free_port() {
    python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

PW_PG="$(random_secret)"
PW_FD="$(random_secret)"
PW_REPL="$(random_secret)"

wait_pg() {
    local name="$1" port="$2" ready=0
    for _ in $(seq 1 120); do
        if docker exec "${name}" pg_isready -h 127.0.0.1 -p "${port}" >/dev/null 2>&1; then
            # 初期化用の一時サーバーが落ちる前の誤検知を避けるため 2 回確かめる
            sleep 1
            if docker exec "${name}" pg_isready -h 127.0.0.1 -p "${port}" >/dev/null 2>&1; then
                ready=1
                break
            fi
        fi
        sleep 0.5
    done
    [ "${ready}" -eq 1 ] || fail "postgres (${name}) did not become ready in time"
}

# start_pg <name> <port> [postgres の追加引数...]
start_pg() {
    local name="$1" port="$2"
    shift 2
    containers+=("${name}")
    PGPASSWORD="${PW_PG}" POSTGRES_PASSWORD="${PW_PG}" docker run -d --name "${name}" --network host \
        -e POSTGRES_PASSWORD -e PGPASSWORD \
        -e "POSTGRES_INITDB_ARGS=--auth-host=scram-sha-256" \
        "${PG17_IMAGE}" postgres -p "${port}" -c listen_addresses=127.0.0.1 "$@" >/dev/null \
        || fail "failed to start ${name}"
    wait_pg "${name}" "${port}"
}

PG_PRIMARY_PORT="$(free_port)"
start_pg "${PREFIX}-pg-primary" "${PG_PRIMARY_PORT}"
PG_RO_PORT="$(free_port)"
start_pg "${PREFIX}-pg-readonly" "${PG_RO_PORT}" -c default_transaction_read_only=on

PG_STANDBY_PORT="$(free_port)"
containers+=("${PREFIX}-pg-standby")
# shellcheck disable=SC2016 # 変数はコンテナ内のシェルで展開する
PGPASSWORD="${PW_PG}" docker run -d --name "${PREFIX}-pg-standby" --network host --user postgres \
    -e PGPASSWORD -e "UPSTREAM=${PG_PRIMARY_PORT}" -e "PORT=${PG_STANDBY_PORT}" \
    "${PG17_IMAGE}" bash -c 'pg_basebackup -h 127.0.0.1 -p "$UPSTREAM" -U postgres -D /tmp/standby -R \
        && chmod 700 /tmp/standby && exec postgres -D /tmp/standby -p "$PORT" -c listen_addresses=127.0.0.1' \
    >/dev/null || fail "failed to start standby"
wait_pg "${PREFIX}-pg-standby" "${PG_STANDBY_PORT}"

# --- 本サーバー ---
hash_of() {
    printf '%s\n' "$1" | "${BIN}" hash-password
}

# start_server <log> [wire-server の引数...]。待ち受けポートを SERVER_PORT に入れる
start_server() {
    local log="$1"
    shift
    "${BIN}" "$@" >"${log}" 2>&1 &
    local pid=$!
    server_pids+=("${pid}")
    SERVER_PORT=""
    for _ in $(seq 1 150); do
        SERVER_PORT="$(sed -n 's/.*listening on 127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' "${log}" | head -1)"
        [ -n "${SERVER_PORT}" ] && return 0
        kill -0 "${pid}" 2>/dev/null || break
        sleep 0.1
    done
    tail -n 20 "${log}" >&2 || true
    fail "wire-server did not start"
}

USERS_FILE="${WORKDIR}/users.txt"
ROLES_FILE="${WORKDIR}/roles.txt"
CRED_FILE="${WORKDIR}/credentials"
printf '%s:tenant-a:%s\n' "${USER_NAME}" "$(hash_of "${PW_FD}")" >"${USERS_FILE}"
printf '%s:%s\n' "${ROLE}" "$(hash_of "${PW_REPL}")" >"${ROLES_FILE}"
(umask 077 && printf '%s:%s\n' "${ROLE}" "${PW_REPL}" >"${CRED_FILE}")
mkdir -m 700 "${WORKDIR}/sock" "${WORKDIR}/primary" "${WORKDIR}/replica"

start_server "${WORKDIR}/primary.log" \
    --users "${USERS_FILE}" --db "${WORKDIR}/primary/data" --bind 127.0.0.1:0 \
    --change-log --backup-socket "${WORKDIR}/sock/b.sock" \
    --replication-bind 127.0.0.1:0 --replication-roles "${ROLES_FILE}" --replication-allow 127.0.0.1
FD_PRIMARY_PORT="${SERVER_PORT}"
REPL_ADDR="$(sed -n 's/.*replication endpoint bound to \(127\.0\.0\.1:[0-9][0-9]*\).*/\1/p' "${WORKDIR}/primary.log" | head -1)"
[ -n "${REPL_ADDR}" ] || fail "no replication address"

"${BIN}" backup --socket "${WORKDIR}/sock/b.sock" --out "${WORKDIR}/replica/data" >/dev/null \
    || fail "backup failed"
start_server "${WORKDIR}/replica.log" \
    --users "${USERS_FILE}" --db "${WORKDIR}/replica/data" --bind 127.0.0.1:0 \
    --replica-primary "${REPL_ADDR}" --replica-credentials "${CRED_FILE}"
FD_REPLICA_PORT="${SERVER_PORT}"

# --- 照合 ---
# attempt <port> <user> <password> <dbname> <attr> → accept / reject
attempt() {
    local out rc=0
    out="$(PGPASSWORD="$3" docker run --rm --network host -e PGPASSWORD "${PG17_IMAGE}" \
        psql -X -At -c 'select 1' \
        "host=127.0.0.1 port=$1 user=$2 dbname=$4 sslmode=disable connect_timeout=10 target_session_attrs=$5" \
        2>&1)" || rc=$?
    if [ "${rc}" -eq 0 ] && [ "${out}" = "1" ]; then
        echo accept
        return 0
    fi
    # 接続先の判定による拒否だけを reject とし、それ以外の失敗は実行失敗にする
    case "${out}" in
        *"server is not in hot standby mode"* | *"server is in hot standby mode"* | \
            *"session is read-only"* | *"session is not read-only"*) echo reject ;;
        *)
            echo "${out}" >&2
            return 1
            ;;
    esac
}

# row <label> <port> <user> <password> <dbname>
row() {
    local label="$1" attr result line=""
    for attr in "${ATTRS[@]}"; do
        result="$(attempt "$2" "$3" "$4" "$5" "${attr}")" || fail "connection attempt failed: ${label} ${attr}"
        line="${line} ${result}"
    done
    printf '%s:%s\n' "${label}" "${line}"
}

echo "image:  ${PG17_IMAGE}"
echo "commit: $(git -C "${ROOT_DIR}" rev-parse HEAD)"
echo "order:  ${ATTRS[*]}"
pg_primary="$(row "pg17 primary" "${PG_PRIMARY_PORT}" postgres "${PW_PG}" postgres)"
pg_readonly="$(row "pg17 read-only primary" "${PG_RO_PORT}" postgres "${PW_PG}" postgres)"
pg_standby="$(row "pg17 standby" "${PG_STANDBY_PORT}" postgres "${PW_PG}" postgres)"
fd_primary="$(row "fandhe primary" "${FD_PRIMARY_PORT}" "${USER_NAME}" "${PW_FD}" db)"
fd_replica="$(row "fandhe read replica" "${FD_REPLICA_PORT}" "${USER_NAME}" "${PW_FD}" db)"
printf '%s\n' "${pg_primary}" "${fd_primary}" "${pg_standby}" "${fd_replica}" "${pg_readonly}"
echo "fandhe read-only primary: unverified (no way to configure it)"

if [ "${pg_primary#*:}" = "${fd_primary#*:}" ] && [ "${pg_standby#*:}" = "${fd_replica#*:}" ]; then
    echo "summary: same"
    exit 0
fi
echo "summary: diff"
exit 1
