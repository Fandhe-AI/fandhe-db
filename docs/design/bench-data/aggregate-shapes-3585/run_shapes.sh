#!/usr/bin/env bash
# Issue #3585: 退避した 3 つの sha のバイナリを、M の固定ハーネスと probe_shapes.py で輪番計測する。
# 使い方: run_shapes.sh <stash_dir> <out_dir> <P_sha7> <M_sha7> <C_sha7>
#   - P は #2888 の直前、M は実装開始時の main、C は M に候補パッチを足したもの。各 sha は build_stash.sh で退避済みであること
#   - 輪番は M P M C | C M P M | ...（偶数巡は逆順）。M は P と対にした run（<M>-pP-run<N>）と C と対にした run
#     （<M>-pC-run<N>）に分けて保存する
#   - ハーネスは M の退避ソース（<stash_dir>/<M>/src/scripts/crossdb_bench）で全 arm を固定する
#   - P には VectorColumn の集計が無いため、v_sum は P で測らない
#   - <out_dir> は新規に作る（mkdir で排他的に確保。既にあれば停止する）
#   - 環境変数: CROSSDB_PYTHON・BENCH_ROUNDS（既定 5。5 未満は拒否）・BENCH_SETTLE_LOAD（既定 2.0。20 分待っても
#     下がらなければ計測せず終了）・BENCH_PORT（既定 15585）
#   - 出力: <out_dir>/<arm>-run<N>/self_exact.json と order.log・loadavg.log
set -euo pipefail

STASH="${1:?usage: run_shapes.sh <stash_dir> <out_dir> <P_sha7> <M_sha7> <C_sha7>}"
OUT="${2:?out_dir required}"
P="${3:?P sha7 required}"
M="${4:?M sha7 required}"
C="${5:?C sha7 required}"
PY="${CROSSDB_PYTHON:-$(command -v python3)}"
PORT="${BENCH_PORT:-15585}"
ROUNDS="${BENCH_ROUNDS:-5}"
SETTLE="${BENCH_SETTLE_LOAD:-2.0}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

[[ "${PORT}" =~ ^[0-9]+$ ]] || { echo "invalid port: ${PORT}" >&2; exit 2; }
# 先頭ゼロの 8 進解釈を避けるため 10 進で読む
[[ "${ROUNDS}" =~ ^[0-9]{1,4}$ ]] || { echo "BENCH_ROUNDS must be a decimal number: ${ROUNDS}" >&2; exit 2; }
ROUNDS=$((10#${ROUNDS}))
[[ "${ROUNDS}" -ge 5 ]] || { echo "BENCH_ROUNDS must be >= 5" >&2; exit 2; }
# 非数値だと awk が文字列比較になり、負荷が高いまま待機を抜けてしまうため、出力先を作る前に拒否する
[[ "${SETTLE}" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "BENCH_SETTLE_LOAD must be a non-negative decimal: ${SETTLE}" >&2; exit 2; }
for s in "${P}" "${M}" "${C}"; do
  [[ "${s}" =~ ^[0-9a-f]{7}$ ]] || { echo "invalid sha7: ${s}" >&2; exit 2; }
done
[[ -e "${OUT}" ]] && { echo "out dir already exists: ${OUT}" >&2; exit 2; }
STASH="$(cd "${STASH}" && pwd)"
for s in "${P}" "${M}" "${C}"; do
  [[ -x "${STASH}/${s}/wire-server" && -f "${STASH}/${s}/fx/docs25k.redb" ]] || { echo "not stashed: ${s}" >&2; exit 2; }
done
HARNESS="${STASH}/${M}/src"
[[ -f "${HARNESS}/scripts/crossdb_bench/self_db.py" ]] || { echo "harness not stashed: ${M}" >&2; exit 2; }

mkdir -p "$(dirname "${OUT}")"
mkdir "${OUT}" 2>/dev/null || { echo "out dir already exists or cannot be created: ${OUT}" >&2; exit 2; }
OUT="$(cd "${OUT}" && pwd)"
LOG="${OUT}/loadavg.log"

# 1 分平均を返す。macOS の `sysctl -n vm.loadavg`（`{ 1.23 1.45 1.67 }`）と Linux の /proc/loadavg の両方を読む。
# 形や値が想定外なら、待機を通過させずに中止する
load1() {
  local raw f1 a b c f5 rest num='^[0-9]+(\.[0-9]+)?$'
  if [[ -r /proc/loadavg ]]; then
    read -r a b c rest </proc/loadavg || { echo "cannot read /proc/loadavg" >&2; exit 6; }
    [[ "${a}" =~ ${num} ]] || { echo "unexpected /proc/loadavg: ${a}" >&2; exit 6; }
    printf '%s\n' "${a}"
    return
  fi
  raw="$(LC_ALL=C sysctl -n vm.loadavg)" || { echo "sysctl vm.loadavg failed" >&2; exit 6; }
  read -r f1 a b c f5 rest <<<"${raw}" || true
  if [[ "${f1}" != "{" || "${f5}" != "}" || -n "${rest}" || ! "${a}" =~ ${num} || ! "${b}" =~ ${num} \
    || ! "${c}" =~ ${num} ]]; then
    echo "unexpected vm.loadavg output: ${raw}" >&2
    exit 6
  fi
  printf '%s\n' "${a}"
}

# 記録できない run は止める（負荷の取得に失敗したまま計測しない）
stamp() {
  local l1
  l1="$(load1)" || exit 6
  echo "$(date -u +%FT%TZ) $1: 1-min loadavg ${l1} | $(uptime)" >>"${LOG}"
}

# 1 run: 退避した sha のバイナリ・fixture と M のハーネスで、全シナリオを 1 回ずつ計測する（P は v_sum を除く）
run_one() {
  local sha="$1" dest="$2" tmp scen=()
  if [[ "${sha}" == "${P}" ]]; then
    scen=(g_full g_filter g_count_col g_distinct g_select_distinct g_index_enum g_index_cand j_group g_high_card
      u_filter u_count_col u_count_distinct u_index)
  fi
  tmp="$(mktemp -d)"
  echo "${dest##*/}" >>"${OUT}/order.log"
  stamp "before ${dest##*/}"
  CROSSDB_SELF_PORT="${PORT}" "${PY}" -I "${HERE}/probe_shapes.py" "${HARNESS}" "${STASH}/${sha}/wire-server" \
    "${STASH}/${sha}/fx/docs25k.redb" "${tmp}/self_exact.json" ${scen[@]+"${scen[@]}"} >"${tmp}/stdout.log" 2>&1 \
    || { tail -30 "${tmp}/stdout.log" >&2; rm -rf "${tmp}"; exit 5; }
  stamp "after  ${dest##*/}"
  mkdir -p "${dest}"
  cp "${tmp}/self_exact.json" "${dest}/self_exact.json"
  sed -e 's/[[:space:]]*$//' "${tmp}/stdout.log" >"${dest}/stdout.log"
  rm -rf "${tmp}"
}

# ビルド直後の負荷が残っていると計測が汚れるため、1 分平均が SETTLE 未満になるまで待つ（最大 20 分）。
# 下がらないまま計測した結果を残さないよう、時間切れなら計測せずに終了する
settled=0
l1=""
for _ in $(seq 1 40); do
  l1="$(load1)"
  if awk -v a="${l1}" -v b="${SETTLE}" 'BEGIN { exit !(a + 0 < b + 0) }'; then settled=1; break; fi
  sleep 30
done
if [[ "${settled}" -ne 1 ]]; then
  echo "loadavg did not settle below ${SETTLE} (last 1-min: ${l1}); not measuring" >&2
  exit 6
fi
stamp "session start"

for n in $(seq 1 "${ROUNDS}"); do
  steps=("M:${P}" "P:${P}" "M:${C}" "C:${C}")
  if (( n % 2 == 0 )); then
    rev=()
    for (( i=${#steps[@]}-1; i>=0; i-- )); do rev+=("${steps[i]}"); done
    steps=("${rev[@]}")
  fi
  for st in "${steps[@]}"; do
    kind="${st%%:*}"; pair="${st#*:}"
    case "${kind}" in
      M) run_one "${M}" "${OUT}/${M}-p${pair}-run${n}" ;;
      P) run_one "${P}" "${OUT}/${P}-run${n}" ;;
      C) run_one "${C}" "${OUT}/${C}-run${n}" ;;
    esac
  done
done
stamp "session end"
echo "ALL_DONE"
