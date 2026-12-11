#!/usr/bin/env bash
# Issue #3583: mac-mini-ab-3583 の summarize-output.md を summarize.py から再生成する。
# 文書の数値は生成物の値をそのまま写す。再実行して git diff が出なければ数値は再計算できている。
# 使い方: bench-data/ から `bash mac-mini-ab-3583/make_summary.sh`
# 参照区間（計測の前に決めた。NOTES.md 参照）: rls_isolation は同じ SQL を流す agg_count、
# vector_knn_where は同じ形の kNN の vector_knn。参照も動いた場合は実測帯の判定が「保留」になる。
# 7617fafaa の run は比較ごとに対にした run（<base7>-p<cand7>-run*）だけを使い、比較間で合算しない。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
S=aggregate-regression-bisect/summarize.py
M=mac-mini-ab-3583
X=--extra-phases=scan_where_nosort_k500
R=--ref-phases=agg_count,vector_knn

# 対にした 2 arm の巡番号が一致し、5 ペア以上そろっていることを集計の前に確かめる
check_pairs() {
  local ses="$1" c7="$2" a b d
  a="$(cd "${M}/${ses}" && for d in "${c7}"-run*/; do d="${d%/}"; echo "${d##*-run}"; done | sort -n)"
  b="$(cd "${M}/${ses}" && for d in 7617faf-p"${c7}"-run*/; do d="${d%/}"; echo "${d##*-run}"; done | sort -n)"
  if [[ "${a}" != "${b}" ]]; then
    echo "unpaired runs in ${ses} for ${c7}" >&2
    exit 1
  fi
  if [[ "$(printf '%s\n' "${a}" | grep -c .)" -lt 5 ]]; then
    echo "fewer than 5 pairs in ${ses} for ${c7}" >&2
    exit 1
  fi
  for d in "${M}/${ses}/${c7}"-run* "${M}/${ses}/7617faf-p${c7}"-run*; do
    [[ -f "${d}/self_exact.json" ]] || { echo "missing self_exact.json: ${d}" >&2; exit 1; }
  done
}

section() {
  # $1: 見出し $2: セッション $3: 候補の表示名 $4: 候補 sha の 7 桁
  local title="$1" ses="$2" label="$3" c7="$4"
  echo "## ${title}"
  echo
  python3 -I "${S}" "${X}" "${R}" compare "${label}" 7617fafaa \
    "${label}=${M}/${ses}/${c7}-run*" "7617fafaa=${M}/${ses}/7617faf-p${c7}-run*"
  python3 -I "${S}" "${X}" "${R}" runs \
    "${label}=${M}/${ses}/${c7}-run*" "7617fafaa=${M}/${ses}/7617faf-p${c7}-run*"
}

check_pairs ab-c 66838ad
check_pairs ab-c 5c754f6
check_pairs harness2x2-c 66838ad
check_pairs ab 66838ad
check_pairs ab 5c754f6
check_pairs harness2x2 66838ad

# ablation（7617fafaa のバイナリ。元のハーネス対 hybrid_rrf_depth を外した変種）の巡番号がそろい 5 回あることを確かめる
for n in 1 2 3 4 5; do
  for a in base nodepth; do
    [[ -f "${M}/ablation/${a}-run${n}/self_exact.json" ]] || { echo "missing ablation run: ${a}-run${n}" >&2; exit 1; }
  done
done
for sha in 66838ad 7617faf; do
  [[ "$(find "${M}/probe" -name "${sha}-run*.json" | wc -l | tr -d ' ')" == 5 ]] \
    || { echo "probe runs for ${sha} must be 5" >&2; exit 1; }
done

TMP_OUT="$(mktemp "${M}/.summarize-output.XXXXXX")"
trap 'rm -f "${TMP_OUT}"' EXIT
{
  echo "# summarize.py の出力（Mac mini の同一ホスト A/B・ハーネス固定。Issue #3583）"
  echo
  echo "生成: \`bash mac-mini-ab-3583/make_summary.sh\`（手編集しない）。統計量は各 run の p50_us（50 反復の中央値）の"
  echo "run 間集計（比較ごとに 5 ペア）。参照区間は rls_isolation が agg_count、vector_knn_where が vector_knn。"
  echo
  section "66838ad60 対 7617fafaa（セッション ab-c・7617fafaa のハーネスで固定・psycopg C 実装）" ab-c 66838ad60 66838ad
  section "main（5c754f65）対 7617fafaa（セッション ab-c・同上）" ab-c 5c754f65 5c754f6
  section "66838ad60 対 7617fafaa（セッション harness2x2-c・66838ad60 のハーネスで固定・psycopg C 実装）" harness2x2-c 66838ad60 66838ad
  section "66838ad60 対 7617fafaa（セッション ab・7617fafaa のハーネスで固定・psycopg Python 実装）" ab 66838ad60 66838ad
  section "main（5c754f65）対 7617fafaa（セッション ab・同上）" ab 5c754f65 5c754f6
  section "66838ad60 対 7617fafaa（セッション harness2x2・66838ad60 のハーネスで固定・psycopg Python 実装）" harness2x2 66838ad60 66838ad
  echo "## ablation: 7617fafaa のバイナリで hybrid_rrf_depth{50,200} を外した変種のハーネス対 元のハーネス（psycopg C 実装）"
  echo
  echo "nodepth は 7617fafaa のハーネスから hybrid_rrf_depth{50,200} だけを外した変種（ablation_nodepth.sh）。base は元のハーネス。"
  echo
  python3 -I "${S}" "--extra-phases=scan_where_nosort_k500" "--ref-phases=agg_count,vector_knn" compare nodepth base \
    "nodepth=${M}/ablation/nodepth-run*" "base=${M}/ablation/base-run*"
  python3 -I "${S}" "--extra-phases=scan_where_nosort_k500" "--ref-phases=agg_count,vector_knn" runs \
    "nodepth=${M}/ablation/nodepth-run*" "base=${M}/ablation/base-run*"
  echo "## 差分プローブ（probe_rls.py。1 回 = 50 反復の p50_us。単位 µs、5 回の min・median）"
  echo
  python3 -I - "${M}/probe" <<'PY'
import glob, json, statistics, sys

d = sys.argv[1]
runs = {}
for sha in ("66838ad", "7617faf"):
    runs[sha] = [json.load(open(f, encoding="utf-8")) for f in sorted(glob.glob(f"{d}/{sha}-run*.json"))]
keys = sorted({k for rs in runs.values() for r in rs for k in r if k != "b_connect"})
print("| シナリオ | 66838ad60 min | 66838ad60 median | 7617fafaa min | 7617fafaa median | ratio (median) |")
print("| -------- | ---- | ---- | ---- | ---- | ---- |")
for k in keys:
    v = {s: [r[k]["p50_us"] for r in rs if k in r] for s, rs in runs.items()}
    g, b = v["66838ad"], v["7617faf"]
    print(f"| {k} | {min(g):.2f} | {statistics.median(g):.2f} | {min(b):.2f} | {statistics.median(b):.2f} | {statistics.median(b) / statistics.median(g):.4f} |")
print()
print("b_connect（tenant-b の接続を開いて 1 回目の COUNT(*) を流す時間。20 回の p50。5 回の median）:")
print()
print("| 指標 | 66838ad60 | 7617fafaa |")
print("| ---- | ---- | ---- |")
for m in ("connect_p50_us", "first_query_p50_us"):
    g = statistics.median(r["b_connect"][m] for r in runs["66838ad"])
    b = statistics.median(r["b_connect"][m] for r in runs["7617faf"])
    print(f"| {m} | {g:.2f} | {b:.2f} |")
PY
} | sed -e 's/[[:space:]]*$//' | cat -s | sed -e '$ { /^$/d; }' >"${TMP_OUT}"
mv "${TMP_OUT}" "${M}/summarize-output.md"
