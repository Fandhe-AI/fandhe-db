#!/usr/bin/env bash
# Issue #3698（SQL-80・TASK-349 のポインタ。親 #3533）の Tx 内 DDL の PostgreSQL 17 実機照合ハーネス。
#
# 使い捨ての `postgres:17` コンテナと、使い捨ての DB で起動した wire-server の両方へ、同じシナリオ
# ファイル（scripts/pg17_compare/**/*.scn）を scripts/pg17_compare.py で流し、正規化した記録を
# `diff` する。docker とイメージを要する手動専用ツールで、Make ターゲット・CI には載せない
# （scripts/check_issue_closeout.sh と同じ位置づけ）。手順と結果は docs/design/explicit-transaction.md
# の「PG17 との差」節に記録する（拡張クエリの Sync 区間は
# docs/design/wire-extended-query-bind-execute-sync.md）。
#
# 使い方: scripts/pg17_compare.sh <シナリオファイルまたはディレクトリ>...
# 環境変数: PG17_IMAGE（既定 postgres:17.11）、PG17_KEEP_OUT（記録の保存先ディレクトリ。任意）
# 終了コード: 0 全件一致、1 差あり（調査結果であって失敗ではない）、2 実行失敗・使用法の誤り。
#
# 後始末: 作ったコンテナ・wire-server・作業領域だけを trap で必ず片付ける。資格情報は実行ごとの
# 乱数で、作業領域（0700）の外へは何も書かない。

set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
source "${DIR}/lib.sh"

PG17_IMAGE="${PG17_IMAGE:-postgres:17.11}"
DRIVER="${DIR}/pg17_compare.py"
BIN="${ROOT_DIR}/target/release/wire-server"
USER_NAME="alice"

usage() {
    echo "usage: scripts/pg17_compare.sh <scenario-file-or-dir>..." >&2
    exit 2
}

fail() {
    echo "ERROR: $*" >&2
    exit 2
}

[ "$#" -ge 1 ] || usage
for a in "$@"; do
    case "${a}" in
        -*) usage ;;
    esac
    [ -e "${a}" ] || fail "scenario not found: ${a}"
done

command -v docker >/dev/null 2>&1 || fail "docker is required (install Docker and pull ${PG17_IMAGE})"
command -v python3 >/dev/null 2>&1 || fail "python3 is required"
docker image inspect "${PG17_IMAGE}" >/dev/null 2>&1 \
    || fail "image ${PG17_IMAGE} not found locally (run: docker pull ${PG17_IMAGE})"

echo "building wire-server (release)" >&2
(cd "${ROOT_DIR}" && cargo build --release -p fandhe-db-wire-server --bin wire-server) \
    || fail "failed to build wire-server"
[ -x "${BIN}" ] || fail "wire-server binary not found at ${BIN}"

WORKDIR="$(mktemp -d)"
chmod 700 "${WORKDIR}"
CONTAINER="fandhe-pg17cmp-$$-${RANDOM}"
server_pid=""

# shellcheck disable=SC2329 # trap 経由で呼ばれる
cleanup() {
    if [ -n "${server_pid}" ]; then
        kill "${server_pid}" 2>/dev/null || true
        wait "${server_pid}" 2>/dev/null || true
    fi
    docker rm -fv "${CONTAINER}" >/dev/null 2>&1 || true
    rm -rf "${WORKDIR}"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# 実行ごとの乱数パスワード（環境変数経由でだけドライバへ渡す。ファイル・出力へは出さない）
PW_PG="$(python3 -c 'import secrets; print(secrets.token_hex(12))')"
PW_FD="$(python3 -c 'import secrets; print(secrets.token_hex(12))')"
export PW_PG PW_FD

phc="$(printf '%s\n' "${PW_FD}" | "${BIN}" hash-password)" || fail "hash-password failed"
USERS_FILE="${WORKDIR}/users.txt"
printf '%s:tenant-a:%s\n' "${USER_NAME}" "${phc}" >"${USERS_FILE}"
chmod 600 "${USERS_FILE}"

echo "starting ${PG17_IMAGE} as ${CONTAINER}" >&2
docker run --rm -d --name "${CONTAINER}" -p 127.0.0.1::5432 \
    -e "POSTGRES_PASSWORD=${PW_PG}" -e POSTGRES_HOST_AUTH_METHOD=password \
    "${PG17_IMAGE}" >/dev/null || fail "failed to start postgres container"

ready=0
for _ in $(seq 1 120); do
    if docker exec "${CONTAINER}" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then
        # 初期化用の一時サーバーが落ちる前の誤検知を避けるため、本番側の応答を 2 回確かめる
        sleep 1
        if docker exec "${CONTAINER}" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then
            ready=1
            break
        fi
    fi
    sleep 0.5
done
[ "${ready}" -eq 1 ] || fail "postgres did not become ready in time"
PG_PORT="$(docker port "${CONTAINER}" 5432/tcp | head -1 | sed 's/.*://')"
[[ "${PG_PORT}" =~ ^[0-9]+$ ]] || fail "could not determine published postgres port"

echo "image:   ${PG17_IMAGE}"
echo "digest:  $(docker image inspect --format '{{.Id}}' "${PG17_IMAGE}")"
echo "version: $(docker exec "${CONTAINER}" psql -U postgres -At -c 'select version()')"
echo "commit:  $(git -C "${ROOT_DIR}" rev-parse HEAD)"

# 管理用接続でシナリオ用 DB を作る（コンテナ内の Unix ソケット経由。公式イメージは 127.0.0.1 に認証規則があるため TCP は使わない）（名前は [a-z0-9_] のみ）
pg_admin() {
    docker exec "${CONTAINER}" psql -U postgres -v ON_ERROR_STOP=1 -qAt -c "$1" >/dev/null
}

# 失敗したケースの調査材料を残す。wire-server ログの末尾を標準エラーへ出し、PG17_KEEP_OUT 指定時は
# 途中までの記録とサーバーログをコピーする。パスワードは環境変数経由でのみ渡しログ・記録に出ないため、そのまま扱える
keep_failure() {
    local name="$1"
    local log="${WORKDIR}/server-${name}.log"
    if [ -s "${log}" ]; then
        echo "--- wire-server log (tail) for ${name}" >&2
        tail -n 40 "${log}" >&2 || true
    fi
    if [ -n "${PG17_KEEP_OUT:-}" ]; then
        mkdir -p "${PG17_KEEP_OUT}" || return 0
        local f
        for f in "${WORKDIR}/${name}.pg.txt" "${WORKDIR}/${name}.fd.txt" "${log}"; do
            [ -e "${f}" ] && cp "${f}" "${PG17_KEEP_OUT}/$(basename "${f}").failed" 2>/dev/null
        done
    fi
    return 0
}

# 1 件を PG・wire-server の順に流して diff する。戻り値 0 一致、1 差あり、2 実行失敗
run_case() {
    local scn="$1" name="$2"
    local out_pg="${WORKDIR}/${name}.pg.txt" out_fd="${WORKDIR}/${name}.fd.txt"
    local dbname="cmp_${name//[^a-z0-9_]/_}_${RANDOM}"
    pg_admin "CREATE DATABASE ${dbname} TEMPLATE template0" || return 2
    PW_PG="${PW_PG}" python3 -I "${DRIVER}" --port "${PG_PORT}" --user postgres --dbname "${dbname}" \
        --scenario "${scn}" --target pg --password-env PW_PG >"${out_pg}" \
        || { keep_failure "${name}"; return 2; }

    local dbdir="${WORKDIR}/db-${name}" log="${WORKDIR}/server-${name}.log"
    mkdir -p "${dbdir}" || return 2
    "${BIN}" --users "${USERS_FILE}" --db "${dbdir}/data" --bind 127.0.0.1:0 \
        --ddl-allowed-users "${USER_NAME}" >"${log}" 2>&1 &
    server_pid=$!
    local port=""
    for _ in $(seq 1 100); do
        port="$(sed -n 's/.*listening on 127\.0\.0\.1:\([0-9][0-9]*\).*/\1/p' "${log}" | head -1)"
        [ -n "${port}" ] && break
        kill -0 "${server_pid}" 2>/dev/null || break
        sleep 0.1
    done
    local rc=0
    if [ -z "${port}" ]; then
        rc=2
    else
        PW_FD="${PW_FD}" python3 -I "${DRIVER}" --port "${port}" --user "${USER_NAME}" --dbname db \
            --scenario "${scn}" --target fandhe --password-env PW_FD >"${out_fd}" || rc=2
    fi
    kill "${server_pid}" 2>/dev/null || true
    wait "${server_pid}" 2>/dev/null || true
    server_pid=""
    [ "${rc}" -eq 0 ] || { keep_failure "${name}"; return 2; }

    if [ -n "${PG17_KEEP_OUT:-}" ]; then
        # run_case は '|| rc=$?' の左辺で呼ばれ errexit が効かないため、失敗を明示的に 2 へ伝播する
        mkdir -p "${PG17_KEEP_OUT}" || return 2
        cp "${out_pg}" "${PG17_KEEP_OUT}/${name}.pg.txt" || return 2
        cp "${out_fd}" "${PG17_KEEP_OUT}/${name}.fandhe.txt" || return 2
    fi
    # diff は 0 一致・1 差あり・2 以上は実行失敗（読み取り失敗等）。実行失敗を DIFF として数えない
    local drc=0
    diff -u "${out_pg}" "${out_fd}" >"${WORKDIR}/${name}.diff" || drc=$?
    case "${drc}" in
        0) return 0 ;;
        1) return 1 ;;
        *) return 2 ;;
    esac
}

mapfile -t FILES < <(
    for a in "$@"; do
        if [ -d "${a}" ]; then find "${a}" -type f -name '*.scn' | LC_ALL=C sort; else echo "${a}"; fi
    done
)
[ "${#FILES[@]}" -gt 0 ] || fail "no scenario files found"

same=0
diffs=0
errs=0
idx=0
for f in "${FILES[@]}"; do
    # 同名の .scn や同一ファイルの重複指定でも DB ディレクトリ・ログ・記録名が衝突しないよう、連番を付ける
    idx=$((idx + 1))
    name="$(printf '%03d' "${idx}")_$(basename "${f}" .scn)"
    rc=0
    run_case "${f}" "${name}" || rc=$?
    case "${rc}" in
        0) echo "SAME  ${name}"; same=$((same + 1)) ;;
        1)
            echo "DIFF  ${name}"
            sed 's/^/    /' "${WORKDIR}/${name}.diff"
            diffs=$((diffs + 1))
            ;;
        *) echo "ERROR ${name}"; errs=$((errs + 1)) ;;
    esac
done

echo "summary: same=${same} diff=${diffs} error=${errs}"
if [ "${errs}" -gt 0 ]; then exit 2; fi
if [ "${diffs}" -gt 0 ]; then exit 1; fi
exit 0
