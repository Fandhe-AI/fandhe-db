#!/usr/bin/env bash
# Issue #3069（RECOVER-14 のポインタ。設計は docs/design/change-log-pitr.md の D1 の層 3・D11）の
# 変更ログのオラクル試験を、engine の結合テスト全体で強制有効化して流す。
#
# feature `change-log-oracle` と環境変数 FANDHE_CHANGE_LOG_ORACLE で、永続 `Storage` の open 時に変更ログを
# 強制的に有効にする。2 段で流す:
#   1 段目: FANDHE_CHANGE_LOG_ORACLE=1（強制有効化 + 各 commit のレコードと実差分の突き合わせ）。
#           次のテストは有効化そのものが差になる、または突き合わせが O(DB サイズ) / commit のため
#           除外する（期待値は変えない。除外はテスト名で行う）:
#             - persist3_on_disk_row_entry_layout_via_raw_redb: redb の表一覧を「rows と世代表だけ」と固定している
#             - *_latency_is_independent_of_row_count（4 件）: 行数が増えても遅延が増えないことを測るため、
#               O(DB) の突き合わせでは落ちる（2 段目で突き合わせなしで流す）
#             - restore_generation::recover*（Issue #2448・RECOVER-17）: 復元の世代を進める API は変更ログを
#               有効にしない復元先の DB にだけ使うため、強制有効化の Storage では設計どおり拒否される
#             - recover17_restore_generation_show::（Issue #2449）: 同じ API で世代を進めてから `SHOW` で読むため、
#               上と同じ理由で強制有効化の Storage では前提の世代進行が拒否される
#             - oid_floor_replay::（Issue #4461）: 復元の世代進行・昇格・下限の設定は変更ログを有効にしない
#               復元先・レプリカの DB にだけ使う API で、強制有効化の Storage では設計どおり拒否される
#   2 段目: FANDHE_CHANGE_LOG_ORACLE=force（強制有効化のみ）で上記の遅延 4 件だけを流す。
#           有効時の実コストが DB サイズに依存しないことの確認になる。
#
# 分割実行（--shard 1|2）: CI は 1 段目を engine の結合テストの target 単位で 2 つのジョブに分けて並列に流す
# （テストの集合・除外・環境変数・feature は分けない場合と同じ）。shard 2 は SHARD2_TARGETS（実測で重い target）、
# shard 1 はそれ以外のすべての target と 2 段目。shard 1 は `cargo metadata` で列挙した全 target から shard 2 を
# 引いて作るため、target を足すと自動で shard 1 に入る。実行前に、2 つの shard の和が全 target とちょうど
# 一致し重なりが無いこと・shard 2 の名前が実在すること・2 段目の target が shard 1 にあることを確かめ、
# 満たさなければ何も流さずに失敗する（fail-closed）。`--list` は確かめた後に shard の target 名を出して終わる
# （cargo test は流さない）。引数なしは従来どおり全体を流す。
#
# Makefile の change-log-oracle（全体）・change-log-oracle-shard（SHARD=1|2）ターゲット、CI の
# change-log-oracle-shard ジョブ（必須チェックの集約は change-log-oracle）から呼ばれる。
#
# 使い方: scripts/change_log_oracle.sh [--shard 1|2 [--list]]

set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
source "${DIR}/lib.sh"
cd "${ROOT_DIR}"

usage() {
    echo "usage: scripts/change_log_oracle.sh [--shard 1|2 [--list]]" >&2
    exit 2
}

shard=""
list_only=0
if [ "$#" -ge 2 ] && [ "$#" -le 3 ] && [ "$1" = "--shard" ]; then
    case "$2" in
        1 | 2) shard="$2" ;;
        *) usage ;;
    esac
    if [ "$#" -eq 3 ]; then
        [ "$3" = "--list" ] || usage
        list_only=1
    fi
elif [ "$#" -ne 0 ]; then
    usage
fi

# 1 段目の除外（テスト名。分割しても同じものを使う）
STAGE1_SKIP=(
    --skip persist3_on_disk_row_entry_layout_via_raw_redb
    --skip restore_generation::recover
    --skip recover17_restore_generation_show::
    --skip oid_floor_replay::
    --skip latency_is_independent_of_row_count
)
# 2 段目の target（分割時は shard 1 に入っていることを確かめる）
STAGE2_TARGETS=(catalog catalog_latency index7_create_index_latency)
# shard 2 の target。PR の CI の実測（1 段目のテストの実行。ビルドを除く）で、全体約 690 秒のうち
# sql_t01_39 約 200〜245 秒・table_rls 約 90〜115 秒・core_misc 約 43 秒で、残りの target と概ね半分ずつになる
SHARD2_TARGETS=(core_misc sql_t01_39 table_rls)

stage1() {
    echo "== stage 1: forced change log + oracle (FANDHE_CHANGE_LOG_ORACLE=1)"
    FANDHE_CHANGE_LOG_ORACLE=1 cargo test -p fandhe-db-engine --all-features --no-fail-fast "$@" -- \
        "${STAGE1_SKIP[@]}"
}

stage2() {
    echo "== stage 2: forced change log without the oracle (FANDHE_CHANGE_LOG_ORACLE=force), latency tests"
    local args=()
    local t
    for t in "${STAGE2_TARGETS[@]}"; do
        args+=(--test "$t")
    done
    FANDHE_CHANGE_LOG_ORACLE=force cargo test -p fandhe-db-engine --all-features --no-fail-fast \
        "${args[@]}" -- latency_is_independent_of_row_count
}

if [ -z "$shard" ]; then
    stage1 --test '*'
    stage2
    exit 0
fi

# engine の結合テストの target を列挙する（--no-deps は依存の解決・取得をしない）
if ! metadata="$(cargo metadata --no-deps --format-version 1)"; then
    echo "error: cargo metadata failed" >&2
    exit 1
fi
if ! all="$(printf '%s' "$metadata" \
    | jq -r '.packages[] | select(.name == "fandhe-db-engine") | .targets[]
        | select(.kind | index("test")) | .name' \
    | LC_ALL=C sort)"; then
    echo "error: failed to list the test targets of fandhe-db-engine" >&2
    exit 1
fi
if [ -z "$all" ]; then
    echo "error: no test targets found for fandhe-db-engine" >&2
    exit 1
fi
if [ -n "$(printf '%s\n' "$all" | LC_ALL=C uniq -d)" ]; then
    echo "error: duplicate test target names in fandhe-db-engine" >&2
    exit 1
fi

s2="$(printf '%s\n' "${SHARD2_TARGETS[@]}" | LC_ALL=C sort -u)"
missing="$(LC_ALL=C comm -13 <(printf '%s\n' "$all") <(printf '%s\n' "$s2"))"
if [ -n "$missing" ]; then
    echo "error: shard 2 lists test targets that do not exist: ${missing//$'\n'/ }" >&2
    exit 1
fi
s1="$(LC_ALL=C comm -23 <(printf '%s\n' "$all") <(printf '%s\n' "$s2"))"

# 2 つの shard の和が全 target とちょうど一致し、重なりが無く、どちらも空でないこと
if [ -z "$s1" ] || [ -z "$s2" ]; then
    echo "error: an oracle shard is empty" >&2
    exit 1
fi
if [ -n "$(LC_ALL=C comm -12 <(printf '%s\n' "$s1") <(printf '%s\n' "$s2"))" ]; then
    echo "error: oracle shards overlap" >&2
    exit 1
fi
if [ "$(printf '%s\n%s\n' "$s1" "$s2" | LC_ALL=C sort)" != "$all" ]; then
    echo "error: oracle shards do not cover every test target exactly once" >&2
    exit 1
fi
for t in "${STAGE2_TARGETS[@]}"; do
    if ! printf '%s\n' "$s1" | grep -qxF -- "$t"; then
        echo "error: stage 2 target ${t} is not in shard 1" >&2
        exit 1
    fi
done

if [ "$shard" = 1 ]; then
    mine="$s1"
else
    mine="$s2"
fi
total="$(printf '%s\n' "$all" | wc -l | tr -d ' ')"
count="$(printf '%s\n' "$mine" | wc -l | tr -d ' ')"
echo "== shard ${shard}: ${count} of ${total} test targets of fandhe-db-engine" >&2
if [ "$list_only" = 1 ]; then
    printf '%s\n' "$mine"
    exit 0
fi

args=()
while IFS= read -r t; do
    args+=(--test "$t")
done <<<"$mine"

stage1 "${args[@]}"
if [ "$shard" = 1 ]; then
    stage2
fi
