#!/usr/bin/env bash
# Issue #3583: ハーネスを 1 つの sha のもので固定し、build_stash.sh で退避した複数の sha のバイナリを
# 同じハーネスで輪番計測する（各 sha のバイナリ・fixture はその sha 自身のものを使う）。
# 使い方: run_fixed_harness.sh <harness_sha7> <stash_dir> <out_dir> <cand_sha7> [<cand_sha7>...]
#   - ハーネスは <stash_dir>/<harness_sha7>/src/scripts/crossdb_bench/run.py。基準（7617faf）も退避済みであること
#   - 輪番は run_all.sh の scan と同じ（B C1 B C2 | C2 B C1 B | ...。B は 7617faf。偶数巡は逆順）
#   - <out_dir> は新規に作る（mkdir で排他的に確保。既にあれば停止する）
#   - 環境変数: CROSSDB_PYTHON・BENCH_PORT（既定 15583）・BENCH_ROUNDS（既定 5。5 未満は拒否）・
#     BENCH_SETTLE_LOAD（既定 2.0。20 分待っても下がらなければ計測せず終了）
#   - 出力: <out_dir>/<cand7>-run<N>/ と <out_dir>/7617faf-p<cand7>-run<N>/（self_exact.json・stdout.log）・
#     loadavg.log・order.log
set -euo pipefail

HARNESS="${1:?usage: run_fixed_harness.sh <harness_sha7> <stash_dir> <out_dir> <cand_sha7>...}"
STASH="${2:?stash_dir required}"
OUT="${3:?out_dir required}"
shift 3
[[ $# -ge 1 ]] || { echo "at least one candidate sha required" >&2; exit 2; }
CANDS=("$@")
SESSION="fixed-${HARNESS}"
PY="${CROSSDB_PYTHON:-$(command -v python3)}"
PORT="${BENCH_PORT:-15583}"
ROUNDS="${BENCH_ROUNDS:-5}"
SETTLE="${BENCH_SETTLE_LOAD:-2.0}"
[[ "${PORT}" =~ ^[0-9]+$ ]] || { echo "invalid port: ${PORT}" >&2; exit 2; }
[[ "${ROUNDS}" =~ ^[0-9]+$ && "${ROUNDS}" -ge 5 ]] || { echo "BENCH_ROUNDS must be >= 5" >&2; exit 2; }
# 非数値だと awk が文字列比較になり、負荷が高いまま待機を抜けてしまうため、出力先を作る前に拒否する
[[ "${SETTLE}" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "BENCH_SETTLE_LOAD must be a non-negative decimal: ${SETTLE}" >&2; exit 2; }
# 早期の案内のみ。排他の保証は下の mkdir（-p なし）が担う
[[ -e "${OUT}" ]] && { echo "out dir already exists: ${OUT}" >&2; exit 2; }
STASH="$(cd "${STASH}" && pwd)"

BASE=7617faf
# sha は 7 桁の 16 進だけを受け付ける（パスへ連結するため）
for s in "${HARNESS}" "${CANDS[@]}"; do
  [[ "${s}" =~ ^[0-9a-f]{7}$ ]] || { echo "invalid sha7: ${s}" >&2; exit 2; }
done
for s in "${BASE}" "${CANDS[@]}"; do
  [[ -x "${STASH}/${s}/wire-server" ]] || { echo "not stashed: ${s}" >&2; exit 2; }
done
RUNPY="${STASH}/${HARNESS}/src/scripts/crossdb_bench/run.py"
[[ -f "${RUNPY}" ]] || { echo "harness not stashed: ${HARNESS}" >&2; exit 2; }

mkdir -p "$(dirname "${OUT}")"
mkdir "${OUT}" 2>/dev/null || { echo "out dir already exists or cannot be created: ${OUT}" >&2; exit 2; }
OUT="$(cd "${OUT}" && pwd)"
LOG="${OUT}/loadavg.log"

stamp() { echo "$(date -u +%FT%TZ) $1: $(uptime) | vm.loadavg $(sysctl -n vm.loadavg)" >>"${LOG}"; }

# 1 run: 退避した sha のバイナリ・fixture と固定したハーネスで self exact を 1 回計測する
run_one() {
  local dest="$2" d="${STASH}/$1" tmp
  tmp="$(mktemp -d)"
  echo "${dest##*/}" >>"${OUT}/order.log"
  stamp "before ${dest##*/}"
  CROSSDB_SELF_BINARY="${d}/wire-server" CROSSDB_SELF_PORT="${PORT}" \
    "${PY}" "${RUNPY}" --db self --config exact \
      --rows-file "${d}/fx/docs25k.redb" --queries-file "${d}/fx/queries200.jsonl" \
      --docs-file "${d}/fx/docs25k.jsonl" --out-dir "${tmp}/res" >"${tmp}/stdout.log" 2>&1 \
    || { tail -30 "${tmp}/stdout.log" >&2; rm -rf "${tmp}"; exit 5; }
  stamp "after  ${dest##*/}"
  mkdir -p "${dest}"
  cp "${tmp}/res/self_exact.json" "${dest}/self_exact.json"
  sed -e 's/[[:space:]]*$//' "${tmp}/stdout.log" >"${dest}/stdout.log"
  rm -rf "${tmp}"
}

# 1 分平均を返す。macOS の `sysctl -n vm.loadavg` は `{ 1.23 1.45 1.67 }` の形なので、波括弧と 3 つの値の
# 並びを確かめてから 2 番目のフィールドを取り出す。形や値が想定外なら、待機を通過させずに計測を中止する
load1() {
  local raw f1 a b c f5 rest num='^[0-9]+(\.[0-9]+)?$'
  raw="$(LC_ALL=C sysctl -n vm.loadavg)" || { echo "sysctl vm.loadavg failed" >&2; exit 6; }
  read -r f1 a b c f5 rest <<<"${raw}" || true
  if [[ "${f1}" != "{" || "${f5}" != "}" || -n "${rest}" || ! "${a}" =~ ${num} || ! "${b}" =~ ${num} \
    || ! "${c}" =~ ${num} ]]; then
    echo "unexpected vm.loadavg output: ${raw}" >&2
    exit 6
  fi
  printf '%s\n' "${a}"
}

# ビルド直後の負荷が残っていると計測が汚れるため、1 分平均が SETTLE 未満になるまで待つ（最大 20 分）。
# 下がらないまま計測した結果を通常のセッションと同じ形で残さないよう、時間切れなら計測せずに終了する
settled=0
for _ in $(seq 1 40); do
  l1="$(load1)"
  # 両方とも上で数値と確かめた値。+0 で数値比較を強制する
  if awk -v a="${l1}" -v b="${SETTLE}" 'BEGIN { exit !(a + 0 < b + 0) }'; then settled=1; break; fi
  sleep 30
done
if [[ "${settled}" -ne 1 ]]; then
  stamp "session ${SESSION} aborted: 1-min loadavg ${l1} did not drop below ${SETTLE}"
  echo "loadavg did not settle below ${SETTLE} (last 1-min: ${l1}); not measuring" >&2
  exit 6
fi
stamp "session ${SESSION} start"

for n in $(seq 1 "${ROUNDS}"); do
  steps=()
  for c in "${CANDS[@]}"; do steps+=("B:${c}" "C:${c}"); done
  if (( n % 2 == 0 )); then
    # 偶数巡は奇数巡の逆順（B C1 B C2 → C2 B C1 B）
    rev=()
    for (( i=${#steps[@]}-1; i>=0; i-- )); do rev+=("${steps[i]}"); done
    steps=("${rev[@]}")
  fi
  for st in "${steps[@]}"; do
    kind="${st%%:*}"; c="${st#*:}"
    if [[ "${kind}" == B ]]; then
      run_one "${BASE}" "${OUT}/${BASE}-p${c}-run${n}"
    else
      run_one "${c}" "${OUT}/${c}-run${n}"
    fi
  done
done
stamp "session ${SESSION} end"
echo "ALL_DONE ${SESSION}"
