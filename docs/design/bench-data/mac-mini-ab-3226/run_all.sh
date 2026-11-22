#!/usr/bin/env bash
# Issue #3226・#3301: build_stash.sh で退避した sha を、比較ごとの 1 セッションとして交互に計測する。
# 使い方: run_all.sh <session> <stash_dir> <out_dir>
#   session（比較ごとに別セッション・別出力先にする）:
#     agg    1e652179 対 7617fafaa（2 arm。ペア内の順序を巡ごとに反転: B C | C B | B C ...）
#     hybrid 8429dc11 対 7617fafaa（同上）
#     scan   3ef68d68・66838ad60 対 7617fafaa（baseline/cand1/baseline/cand2 の輪番。巡ごとに逆順にして
#            7617fafaa が毎巡同じ位置にならないようにする: B C1 B C2 | C2 B C1 B | ...）
#   - <out_dir> は新規に作る（既にあれば停止する。新旧の run と loadavg.log が混ざらないようにするため。
#     親は mkdir -p で作り、最終ディレクトリは mkdir で排他的に確保するので、同じ出力先を指定した 2 つの実行が
#     同時に走っても後から作ろうとした側が停止する）
#   - 環境変数: CROSSDB_PYTHON（psycopg 入りの python。未設定なら PATH の python3）・BENCH_PORT（既定 15491）・
#     BENCH_ROUNDS（ペア数。既定 5。規約 §3 の下限 5 未満は拒否）・BENCH_SETTLE_LOAD（開始前に 1 分平均が
#     この値未満になるまで待つ。既定 2.0。非負の 10 進数のみ受け付ける。20 分待っても下がらなければ計測せずに
#     終了する）
#   - 出力: <out_dir>/<cand7>-run<N>/ と <out_dir>/<base7>-p<cand7>-run<N>/（各 self_exact.json・stdout.log）。
#     baseline の run は対にした候補の名前で分け、比較ごとに同数の run だけで集計できるようにする。
#     <out_dir>/loadavg.log（各 run の前後の uptime と vm.loadavg）・<out_dir>/order.log（実行順）
set -euo pipefail

SESSION="${1:?usage: run_all.sh <agg|hybrid|scan> <stash_dir> <out_dir>}"
STASH="${2:?stash_dir required}"
OUT="${3:?out_dir required}"
PY="${CROSSDB_PYTHON:-$(command -v python3)}"
PORT="${BENCH_PORT:-15491}"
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
case "${SESSION}" in
  agg) CANDS=(1e65217) ;;
  hybrid) CANDS=(8429dc1) ;;
  scan) CANDS=(3ef68d6 66838ad) ;;
  *) echo "unknown session: ${SESSION}" >&2; exit 2 ;;
esac
for s in "${BASE}" "${CANDS[@]}"; do
  [[ -x "${STASH}/${s}/wire-server" ]] || { echo "not stashed: ${s}" >&2; exit 2; }
done

mkdir -p "$(dirname "${OUT}")"
mkdir "${OUT}" 2>/dev/null || { echo "out dir already exists or cannot be created: ${OUT}" >&2; exit 2; }
OUT="$(cd "${OUT}" && pwd)"
LOG="${OUT}/loadavg.log"

stamp() { echo "$(date -u +%FT%TZ) $1: $(uptime) | vm.loadavg $(sysctl -n vm.loadavg)" >>"${LOG}"; }

# 1 run: 退避した sha のバイナリ・fixture・ハーネスで self exact を 1 回計測する
run_one() {
  local dest="$2" d="${STASH}/$1" tmp
  tmp="$(mktemp -d)"
  echo "${dest##*/}" >>"${OUT}/order.log"
  stamp "before ${dest##*/}"
  CROSSDB_SELF_BINARY="${d}/wire-server" CROSSDB_SELF_PORT="${PORT}" \
    "${PY}" "${d}/src/scripts/crossdb_bench/run.py" --db self --config exact \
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
