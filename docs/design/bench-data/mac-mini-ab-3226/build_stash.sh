#!/usr/bin/env bash
# Issue #3226・#3301: 計測する各 sha を同じプロファイル（release）で 1 回ずつビルドし、バイナリ・fixture・
# その sha 自身の計測ハーネスを退避する。計測（run_all.sh）は退避物だけを使い、計測中にビルドを走らせない。
# 使い方: build_stash.sh <stash_dir> <sha> [<sha>...]
#   - <stash_dir> は新規に作る（既にあれば停止する。前回の退避物と混ざらないようにするため。親は mkdir -p で作り、
#     最終ディレクトリは mkdir で排他的に確保するので、同じ退避先を指定した 2 つの実行が同時に走っても後の側が停止する）
#   - 各 sha はそのコミットの Cargo.lock のまま（cargo build --locked）でビルドする。ロックの更新が要るなら停止する
#   - チェックアウトは本スクリプトの位置から解決する。git archive するので作業ツリーの状態は使わない
#   - BENCH_TARGET（共有 CARGO_TARGET_DIR）は呼び出し元の値を使い、未設定なら <stash_dir>/target
#   - 出力: <stash_dir>/<sha7>/{wire-server,seed_docs,fx/,src/} と <stash_dir>/manifest.tsv
#     （sha・バイナリと Cargo.lock の sha256・fixture の sha256。パスは含めない）
set -euo pipefail

STASH="${1:?usage: build_stash.sh <stash_dir> <sha> [<sha>...]}"
shift
[[ $# -ge 1 ]] || { echo "at least one sha required" >&2; exit 2; }
for s in "$@"; do
  [[ "${s}" =~ ^[0-9a-f]{7,40}$ ]] || { echo "invalid sha: ${s}" >&2; exit 2; }
done
# 早期の案内のみ。排他の保証は下の mkdir（-p なし）が担う
[[ -e "${STASH}" ]] && { echo "stash dir already exists: ${STASH}" >&2; exit 2; }

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && git rev-parse --show-toplevel)"
mkdir -p "$(dirname "${STASH}")"
mkdir "${STASH}" 2>/dev/null || { echo "stash dir already exists or cannot be created: ${STASH}" >&2; exit 2; }
STASH="$(cd "${STASH}" && pwd)"
BENCH_TARGET="${BENCH_TARGET:-${STASH}/target}"
mkdir -p "${BENCH_TARGET}"
BENCH_TARGET="$(cd "${BENCH_TARGET}" && pwd)"
export CARGO_TARGET_DIR="${BENCH_TARGET}"

sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }

printf 'sha\twire_server_sha256\tseed_docs_sha256\tcargo_lock_sha256\tdocs25k_jsonl_sha256\tqueries200_sha256\n' \
  >"${STASH}/manifest.tsv"
for s in "$@"; do
  full="$(git -C "${REPO_ROOT}" rev-parse --verify "${s}^{commit}")"
  d="${STASH}/${full:0:7}"
  # 同じ sha を 2 回渡した場合に展開先・バイナリを上書きしないよう、sha ごとのディレクトリも排他的に作る
  mkdir "${d}" 2>/dev/null || { echo "duplicate or uncreatable sha dir: ${full:0:7}" >&2; exit 2; }
  mkdir "${d}/src" "${d}/fx"
  git -C "${REPO_ROOT}" archive "${full}" | tar -x -C "${d}/src"
  # 共有 CARGO_TARGET_DIR で古いコミットの成果物を取り違えないよう、mtime を現在時刻へ揃えて再ビルドさせる
  # （run_bisect_step.sh と同じ理由）
  find "${d}/src" -type f -exec touch {} +
  (
    cd "${d}/src"
    cargo build --release --locked --manifest-path crates/wire-server/Cargo.toml >"${d}/build.log" 2>&1
    cargo build --release --locked --manifest-path crates/engine/Cargo.toml --example seed_docs \
      >>"${d}/build.log" 2>&1
  ) || { tail -30 "${d}/build.log" >&2; exit 3; }
  cp "${BENCH_TARGET}/release/wire-server" "${d}/wire-server"
  cp "${BENCH_TARGET}/release/examples/seed_docs" "${d}/seed_docs"
  # fixture はその sha 自身の seed_docs で作る（redb の形式はコミットごとに異なる）。計測は作業コピーへ
  # 書き込むため（self_db.py の copyfile）、原本は sha ごとに 1 回作れば各 run で使い回せる
  "${d}/seed_docs" seed "${d}/fx/docs25k.redb" 25000 128 >"${d}/seed.log" 2>&1 \
    || { tail -30 "${d}/seed.log" >&2; exit 4; }
  "${d}/seed_docs" export "${d}/fx/docs25k.redb" "${d}/fx/docs25k.jsonl" >/dev/null
  "${d}/seed_docs" queries 128 200 "${d}/fx/queries200.jsonl" >/dev/null
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "${full}" "$(sha256 "${d}/wire-server")" "$(sha256 "${d}/seed_docs")" \
    "$(sha256 "${d}/src/Cargo.lock")" "$(sha256 "${d}/fx/docs25k.jsonl")" "$(sha256 "${d}/fx/queries200.jsonl")" \
    >>"${STASH}/manifest.tsv"
  echo "stashed ${full:0:7}"
done
echo STASH_DONE
