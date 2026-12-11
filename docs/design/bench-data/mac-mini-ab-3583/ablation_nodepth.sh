#!/usr/bin/env bash
# Issue #3583: 7617fafaa のハーネスから hybrid_rrf_depth{50,200}（Issue #3225 で足した phase）だけを外した
# 変種を作り、同じバイナリ（7617fafaa）で元のハーネスと交互に 5 回ずつ計測する（rls_isolation への寄与の切り分け）。
# 使い方: ablation_nodepth.sh <stash_dir> <work_dir> <out_dir>   （<work_dir>・<out_dir> は新規）
# 環境変数: CROSSDB_PYTHON・BENCH_PORT（既定 15583）。変種は退避ソースの複製（hybrid_depth.py の末尾で
# DEPTH_ARMS を空にするだけ。run.py は DEPTH_ARMS の要素ごとに処理するため空でも動く）。
set -euo pipefail
STASH="$(cd "${1:?usage: ablation_nodepth.sh <stash_dir> <work_dir> <out_dir>}" && pwd)"
WORK="${2:?work_dir required}"
OUT="${3:?out_dir required}"
PY="${CROSSDB_PYTHON:-$(command -v python3)}"
PORT="${BENCH_PORT:-15583}"
[[ "${PORT}" =~ ^[0-9]+$ ]] || { echo "invalid port: ${PORT}" >&2; exit 2; }
d="${STASH}/7617faf"
[[ -x "${d}/wire-server" ]] || { echo "not stashed: 7617faf" >&2; exit 2; }
mkdir "${WORK}" "${OUT}"
cp -R "${d}/src/scripts" "${WORK}/scripts"
printf '\nDEPTH_ARMS = {}\n' >>"${WORK}/scripts/crossdb_bench/hybrid_depth.py"

run_one() {
  local run_py="$1" dest="$2" tmp
  tmp="$(mktemp -d)"
  CROSSDB_SELF_BINARY="${d}/wire-server" CROSSDB_SELF_PORT="${PORT}" \
    "${PY}" "${run_py}" --db self --config exact \
      --rows-file "${d}/fx/docs25k.redb" --queries-file "${d}/fx/queries200.jsonl" \
      --docs-file "${d}/fx/docs25k.jsonl" --out-dir "${tmp}/res" >"${tmp}/stdout.log" 2>&1 \
    || { tail -30 "${tmp}/stdout.log" >&2; rm -rf "${tmp}"; exit 5; }
  mkdir -p "${dest}"
  cp "${tmp}/res/self_exact.json" "${dest}/self_exact.json"
  sed -e 's/[[:space:]]*$//' "${tmp}/stdout.log" >"${dest}/stdout.log"
  rm -rf "${tmp}"
  echo "${dest##*/}" >>"${OUT}/order.log"
}
for n in 1 2 3 4 5; do
  if (( n % 2 == 1 )); then arms=(base nodepth); else arms=(nodepth base); fi
  for a in "${arms[@]}"; do
    if [[ "${a}" == base ]]; then
      run_one "${d}/src/scripts/crossdb_bench/run.py" "${OUT}/base-run${n}"
    else
      run_one "${WORK}/scripts/crossdb_bench/run.py" "${OUT}/nodepth-run${n}"
    fi
  done
done
echo ALL_DONE ablation
