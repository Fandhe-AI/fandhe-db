#!/usr/bin/env bash
# engine・wire-server の束ね先の結合テスト（`crates/<crate>/tests/<束ね先>/main.rs`。README「engine の結合テストの
# 束ね方と個別実行」・「wire-server の結合テストの束ね方と個別実行」）を、rust-ci の `cargo test` とは別のジョブで流す。
# 方針と条件は .claude/rules/github-actions.md「rust-ci の cargo test から外す結合テスト（束ね先）」。
#
# 対象の target は `cargo metadata --no-deps` から毎回作り、手書きの一覧を持たない（束ね先を足すと自動で入る）。
# `-p` で crate を選ばず、rust-ci の test と同じ `--workspace --all-features` のまま `--test <名前>` で名指しする
# （`-p` だと依存の feature の解決が変わり、rust-ci と別の構成を検査することになるため）。
#
# shard:
#   engine       fandhe-db-engine の束ね先を cargo test で流す
#   wire-server  fandhe-db-wire-server の束ね先を cargo test で流す
#   clippy       両方の束ね先を cargo clippy -D warnings で検査する
#   all          engine と wire-server の両方を cargo test で流す（手元用）
#
# 実行前に次を確かめ、満たさなければ何も流さずに失敗する（fail-closed）:
#   - engine・wire-server のどちらにも束ね先が 1 つ以上ある
#   - 束ね先が engine・wire-server 以外の package に無い（どの shard にも入らない target を作らない）
#   - 束ね先の `test` フラグが下の BUNDLES_TEST_FALSE（導入段階）と一致する。0 の間（`test-bundles` が ruleset の必須に
#     入るまでの重複期間）はどの束ね先にも `test = false` を付けない、1 にした後はすべての束ね先に付ける
#     （付け忘れると rust-ci にも流れて分割の効果が無くなり、先に付けると必須でないジョブだけが検査する期間ができる）
#   - 束ね先でない結合テストに `test = false` が付いていない（rust-ci からも本スクリプトからも漏れる target を作らない）
# `--list` は確かめた後に shard の target 名を出して終わる（cargo は流さない）。
#
# Makefile の test-bundles ターゲット（SHARD=engine|wire-server|clippy）、CI の test-bundles-shard ジョブ
# （必須チェックの集約は test-bundles）から呼ばれる。
#
# 使い方: scripts/test_bundles.sh <engine|wire-server|clippy|all> [--list]
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=lib.sh
source "${DIR}/lib.sh"
cd "${ROOT_DIR}"

usage() {
    echo "usage: scripts/test_bundles.sh <engine|wire-server|clippy|all> [--list]" >&2
    exit 2
}

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    usage
fi
shard="$1"
case "${shard}" in
    engine | wire-server | clippy | all) ;;
    *) usage ;;
esac
list_only=0
if [ "$#" -eq 2 ]; then
    [ "$2" = "--list" ] || usage
    list_only=1
fi

# 導入段階（.claude/rules/github-actions.md「rust-ci の cargo test から外す結合テスト（束ね先）」）。
# 0: 束ね先は rust-ci と本スクリプトの両方で流す（test = false を付けない）。1: 束ね先は test = false で rust-ci から外す。
# 1 にするのは、集約ジョブ test-bundles が ruleset の必須に入った後で、束ね先に test = false を付ける PR と同時に行う
BUNDLES_TEST_FALSE=1

ENGINE_PKG=fandhe-db-engine
WIRE_PKG=fandhe-db-wire-server

if ! metadata="$(cargo metadata --no-deps --format-version 1)"; then
    echo "error: cargo metadata failed" >&2
    exit 1
fi

# 結合テストの target を「package<TAB>名前<TAB>束ね先か<TAB>test フラグ」で列挙する。束ね先は、src_path が
# その package の `tests/<target 名>/main.rs` に一致するもの（自動検出の束ね先と同じ形）
if ! targets="$(printf '%s' "${metadata}" | jq -r '
    .packages[]
    | (.manifest_path | sub("/Cargo\\.toml$"; "")) as $dir
    | .name as $pkg
    | .targets[]
    | select(.kind == ["test"])
    | [$pkg, .name,
        (if .src_path == ($dir + "/tests/" + .name + "/main.rs") then "bundle" else "single" end),
        (.test | tostring)]
    | @tsv')"; then
    echo "error: failed to list the integration test targets" >&2
    exit 1
fi

# 束ね先の test フラグが導入段階と一致する（BUNDLES_TEST_FALSE=1 なら test = false、0 なら test = true）
if [ "${BUNDLES_TEST_FALSE}" = 1 ]; then
    want=false
else
    want=true
fi
mismatch="$(printf '%s\n' "${targets}" | awk -F'\t' -v w="${want}" '$3 == "bundle" && $4 != w { print $1 "/" $2 }')"
if [ -n "${mismatch}" ]; then
    echo "error: bundled integration tests must have test = ${want} in this phase (BUNDLES_TEST_FALSE=${BUNDLES_TEST_FALSE}):" \
        "${mismatch//$'\n'/ }" >&2
    exit 1
fi

# 束ね先でない結合テストに test = false が付いていない（付いていると rust-ci の既定の選択からも本スクリプトからも漏れる）
stray="$(printf '%s\n' "${targets}" | awk -F'\t' '$3 == "single" && $4 != "true" { print $1 "/" $2 }')"
if [ -n "${stray}" ]; then
    echo "error: integration tests that are not bundles must not set test = false: ${stray//$'\n'/ }" >&2
    exit 1
fi

# 束ね先が engine・wire-server 以外の package に無い
other="$(printf '%s\n' "${targets}" \
    | awk -F'\t' -v e="${ENGINE_PKG}" -v w="${WIRE_PKG}" '$3 == "bundle" && $1 != e && $1 != w { print $1 "/" $2 }')"
if [ -n "${other}" ]; then
    echo "error: bundled integration tests outside ${ENGINE_PKG} and ${WIRE_PKG}: ${other//$'\n'/ }" >&2
    exit 1
fi

bundles_of() {
    printf '%s\n' "${targets}" | awk -F'\t' -v p="$1" '$3 == "bundle" && $1 == p { print $2 }' | LC_ALL=C sort
}
engine_bundles="$(bundles_of "${ENGINE_PKG}")"
wire_bundles="$(bundles_of "${WIRE_PKG}")"
if [ -z "${engine_bundles}" ] || [ -z "${wire_bundles}" ]; then
    echo "error: no bundled integration tests found for ${ENGINE_PKG} or ${WIRE_PKG}" >&2
    exit 1
fi
# --test <名前> はワークスペース全体から名前で選ぶため、2 つの package で名前が重なると両方が選ばれる
dup="$(printf '%s\n%s\n' "${engine_bundles}" "${wire_bundles}" | LC_ALL=C sort | uniq -d)"
if [ -n "${dup}" ]; then
    echo "error: bundle names overlap between ${ENGINE_PKG} and ${WIRE_PKG}" >&2
    exit 1
fi

case "${shard}" in
    engine) mine="${engine_bundles}" ;;
    wire-server) mine="${wire_bundles}" ;;
    clippy | all) mine="$(printf '%s\n%s\n' "${engine_bundles}" "${wire_bundles}")" ;;
esac
count="$(printf '%s\n' "${mine}" | wc -l | tr -d ' ')"
echo "== ${shard}: ${count} bundled integration test targets" >&2
if [ "${list_only}" = 1 ]; then
    printf '%s\n' "${mine}"
    exit 0
fi

args=()
while IFS= read -r t; do
    args+=(--test "${t}")
done <<<"${mine}"

if [ "${shard}" = clippy ]; then
    cargo clippy --workspace --all-features "${args[@]}" -- -D warnings
else
    cargo test --workspace --all-features "${args[@]}"
fi
