#!/usr/bin/env bash
# crash-test 系の release バイナリ（engine の crash_tool* と wire-server）をビルドし、1 つの tar にまとめる。
#
# 呼び出し元: Makefile の crash-test-prebuild（CI の crash-test-gin-index ジョブが作り、artifact で他の crash-test 系
# ジョブへ渡す）。受け取った側は tar を展開して FANDHE_DB_PREBUILT_BIN_DIR に指定し、各 crash_test*.sh は
# ビルドせずにそれを使う（scripts/crash_test_bin.sh）。手元の make crash-test* は従来どおり各スクリプトがビルドする。
#
# ビルドは各 crash_test*.sh と同じ profile（--release）・package・target・環境で行う。engine の example は
# 1 回の cargo build にまとめる（同じ package の example だけを選ぶので feature の解決は 1 本ずつのビルドと同じ。
# まとめてビルドした後に各スクリプトの cargo build を流すと再コンパイルが 0 件になることを確かめてある）。
# wire-server は package の選び方で feature の統合が変わるため、スクリプトと同じ別の cargo build にする。
# crash_test*.sh に example を足したら EXAMPLES にも足す（足し忘れは受け取った側の「binary not found」で失敗する）。
#
# tar の中身: examples/<example>・wire-server（target/release と同じ並び）と manifest.txt（commit=<HEAD>）。
#
# 使い方: scripts/crash_test_prebuild.sh <出力する tar のパス>

set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
source "${DIR}/lib.sh"

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
    echo "usage: scripts/crash_test_prebuild.sh <output.tar>" >&2
    exit 2
fi
OUT="$1"
# 呼び出し元のカレントディレクトリ基準で解釈する（下で ROOT_DIR へ cd するため絶対パスにしておく）
case "${OUT}" in
    /*) ;;
    *) OUT="${PWD}/${OUT}" ;;
esac

EXAMPLES=(
    crash_tool
    crash_tool_cross_table
    crash_tool_ddl
    crash_tool_txn_ddl
    crash_tool_unique_index
    crash_tool_partitioned_dml
    crash_tool_temp_table
    crash_tool_view_write
    crash_tool_sequence
    crash_tool_gin_index
)

cd "${ROOT_DIR}"

# manifest の commit が中身と一致するよう、追跡ファイルに HEAD との差分がある状態ではまとめない
git diff --quiet HEAD -- || die "tracked files differ from HEAD; commit or stash before prebuilding"
commit="$(git rev-parse HEAD)"

example_args=()
for example in "${EXAMPLES[@]}"; do
    example_args+=(--example "${example}")
done
echo "building crash tools (release): ${EXAMPLES[*]}"
cargo build --release -p fandhe-db-engine "${example_args[@]}"
echo "building wire-server (release)"
cargo build --release -p fandhe-db-wire-server --bin wire-server

stage="$(mktemp -d)"
trap 'rm -rf "${stage}"' EXIT
mkdir -p "${stage}/examples"
for example in "${EXAMPLES[@]}"; do
    bin="target/release/examples/${example}"
    [ -x "${bin}" ] || die "binary not found at ${bin}"
    cp -p "${bin}" "${stage}/examples/"
done
[ -x target/release/wire-server ] || die "binary not found at target/release/wire-server"
cp -p target/release/wire-server "${stage}/"
printf 'commit=%s\n' "${commit}" >"${stage}/manifest.txt"

mkdir -p "$(dirname "${OUT}")"
tar -cf "${OUT}" -C "${stage}" .
echo "wrote ${OUT} (commit ${commit})"
tar -tvf "${OUT}"
