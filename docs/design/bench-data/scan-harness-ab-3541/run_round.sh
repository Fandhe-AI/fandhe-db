#!/usr/bin/env bash
# Issue #3541: バイナリとハーネスを独立に選べる A/B を 1 巡ずつ計測する。
# 使い方: run_round.sh <arms.tsv> <stash_dir> <out_dir> <round>
#   - arms.tsv の各行は `label<TAB>bin_sha7<TAB>harness_sha7`（stash 内のディレクトリ名）
#   - 奇数巡は arms.tsv の順、偶数巡は逆順。round=1 は out_dir を排他的に作り、round>=2 は既存の out_dir に
#     当該巡の run が無いことを確かめる（新旧の run の混在を防ぐ）
#   - 環境変数: CROSSDB_PYTHON・BENCH_PORT（既定 15491）・BENCH_SETTLE_LOAD（既定 2.0）・
#     BENCH_SETTLE_MAX_SEC（既定 300。下がらなければ計測せず非 0 で終了）
set -euo pipefail

ARMS="${1:?usage: run_round.sh <arms.tsv> <stash_dir> <out_dir> <round>}"
STASH="${2:?stash_dir required}"
OUT="${3:?out_dir required}"
ROUND="${4:?round required}"
PY="${CROSSDB_PYTHON:-$(command -v python3)}"
PORT="${BENCH_PORT:-15491}"
SETTLE="${BENCH_SETTLE_LOAD:-2.0}"
MAXSEC="${BENCH_SETTLE_MAX_SEC:-300}"
[[ "${PORT}" =~ ^[0-9]+$ ]] || { echo "invalid port: ${PORT}" >&2; exit 2; }
[[ "${ROUND}" =~ ^[1-9][0-9]*$ ]] || { echo "invalid round: ${ROUND}" >&2; exit 2; }
[[ "${SETTLE}" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "BENCH_SETTLE_LOAD must be a non-negative decimal" >&2; exit 2; }
[[ "${MAXSEC}" =~ ^[0-9]+$ ]] || { echo "BENCH_SETTLE_MAX_SEC must be an integer" >&2; exit 2; }
[[ -f "${ARMS}" ]] || { echo "arms file not found: ${ARMS}" >&2; exit 2; }
STASH="$(cd "${STASH}" && pwd)"

labels=(); bins=(); harns=()
while IFS=$'\t' read -r l b h rest; do
    [[ -z "${l}" ]] && continue
    [[ "${l}" =~ ^[a-z0-9_-]+$ ]] || { echo "invalid label: ${l}" >&2; exit 2; }
    [[ "${b}" =~ ^[0-9a-f]{7}$ && "${h}" =~ ^[0-9a-f]{7}$ && -z "${rest}" ]] || { echo "invalid arm line: ${l}" >&2; exit 2; }
    for x in "${labels[@]:-}"; do [[ "${x}" == "${l}" ]] && { echo "duplicate label: ${l}" >&2; exit 2; }; done
    [[ -x "${STASH}/${b}/wire-server" && -f "${STASH}/${h}/src/scripts/crossdb_bench/run.py" ]] \
        || { echo "not stashed: ${l}" >&2; exit 2; }
    labels+=("${l}"); bins+=("${b}"); harns+=("${h}")
done <"${ARMS}"
[[ ${#labels[@]} -ge 2 ]] || { echo "at least 2 arms required" >&2; exit 2; }

if [[ "${ROUND}" -eq 1 ]]; then
    mkdir -p "$(dirname "${OUT}")"
    mkdir "${OUT}" 2>/dev/null || { echo "out dir already exists or cannot be created: ${OUT}" >&2; exit 2; }
else
    [[ -d "${OUT}" ]] || { echo "out dir missing for round ${ROUND}: ${OUT}" >&2; exit 2; }
    for l in "${labels[@]}"; do
        [[ ! -e "${OUT}/${l}-run${ROUND}" ]] || { echo "round ${ROUND} already measured: ${l}" >&2; exit 2; }
    done
fi
OUT="$(cd "${OUT}" && pwd)"
LOG="${OUT}/loadavg.log"

# 1 分平均。Linux は /proc/loadavg、macOS は `{ a b c }` の形を検証して取り出す
load1() {
    local raw f1 a f5 rest num='^[0-9]+(\.[0-9]+)?$'
    if [[ -r /proc/loadavg ]]; then
        read -r a rest </proc/loadavg
    else
        raw="$(LC_ALL=C sysctl -n vm.loadavg)" || { echo "sysctl vm.loadavg failed" >&2; exit 6; }
        read -r f1 a _ _ f5 rest <<<"${raw}" || true
        [[ "${f1}" == "{" && "${f5}" == "}" && -z "${rest}" ]] || { echo "unexpected vm.loadavg: ${raw}" >&2; exit 6; }
    fi
    [[ "${a}" =~ ${num} ]] || { echo "unexpected loadavg: ${a}" >&2; exit 6; }
    printf '%s\n' "${a}"
}
stamp() { echo "$(date -u +%FT%TZ) $1: $(uptime) | load1 $(load1)" >>"${LOG}"; }

settled=0; waited=0
while :; do
    l1="$(load1)"
    if awk -v a="${l1}" -v b="${SETTLE}" 'BEGIN { exit !(a + 0 < b + 0) }'; then settled=1; break; fi
    [[ "${waited}" -ge "${MAXSEC}" ]] && break
    sleep 15; waited=$((waited + 15))
done
if [[ "${settled}" -ne 1 ]]; then
    stamp "round ${ROUND} aborted: load1 ${l1} did not drop below ${SETTLE}"
    echo "loadavg did not settle below ${SETTLE} (last: ${l1}); not measuring" >&2
    exit 6
fi
stamp "round ${ROUND} start"

order=("${!labels[@]}")
if (( ROUND % 2 == 0 )); then
    order=(); for (( i=${#labels[@]}-1; i>=0; i-- )); do order+=("${i}"); done
fi
for i in "${order[@]}"; do
    l="${labels[i]}"; b="${STASH}/${bins[i]}"; h="${STASH}/${harns[i]}"
    tmp="$(mktemp -d)"
    trap 'rm -rf "${tmp}"' EXIT
    echo "${l}-run${ROUND}" >>"${OUT}/order.log"
    stamp "before ${l}-run${ROUND}"
    CROSSDB_SELF_BINARY="${b}/wire-server" CROSSDB_SELF_PORT="${PORT}" \
        "${PY}" "${h}/src/scripts/crossdb_bench/run.py" --db self --config exact \
            --rows-file "${b}/fx/docs25k.redb" --queries-file "${b}/fx/queries200.jsonl" \
            --docs-file "${b}/fx/docs25k.jsonl" --out-dir "${tmp}/res" >"${tmp}/stdout.log" 2>&1 \
        || { tail -30 "${tmp}/stdout.log" >&2; exit 5; }
    stamp "after  ${l}-run${ROUND}"
    mkdir "${OUT}/${l}-run${ROUND}"
    cp "${tmp}/res/self_exact.json" "${OUT}/${l}-run${ROUND}/self_exact.json"
    sed -e 's/[[:space:]]*$//' "${tmp}/stdout.log" >"${OUT}/${l}-run${ROUND}/stdout.log"
    rm -rf "${tmp}"
done
stamp "round ${ROUND} end"
echo "ROUND_DONE ${ROUND}"
