#!/usr/bin/env bash
# Issue #3585: aggregate-shapes-3585 の summarize-output.md を summarize_shapes.py から再生成する。
# 文書の数値は生成物の値をそのまま写す。再実行して git diff が出なければ数値は再計算できている。
# 使い方: bench-data/ から `bash aggregate-shapes-3585/make_summary.sh`
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
P=0999781
M=2bfe09e
C=c364374

# 3 つの arm の巡番号がそろい、5 巡以上あることを集計の前に確かめる
runs_of() { (cd ab && for d in $1-run*/; do d="${d%/}"; echo "${d##*-run}"; done | sort -n); }
for pair in "${M}-p${P}" "${M}-p${C}" "${P}" "${C}"; do
  [[ "$(runs_of "${pair}" | grep -c .)" -ge 5 ]] || { echo "fewer than 5 runs: ${pair}" >&2; exit 1; }
done
[[ "$(runs_of "${P}")" == "$(runs_of "${M}-p${P}")" && "$(runs_of "${C}")" == "$(runs_of "${M}-p${C}")" ]] \
  || { echo "unpaired runs" >&2; exit 1; }

TMP_OUT="$(mktemp ./.summarize-output.XXXXXX)"
trap 'rm -f "${TMP_OUT}"' EXIT
{
  echo "# summarize_shapes.py の出力（Mac mini の同一ホスト A/B・ハーネス固定。Issue #3585）"
  echo
  echo "生成: \`bash aggregate-shapes-3585/make_summary.sh\`（手編集しない）。統計量は各 run の p50_us（50 反復の中央値）の"
  echo "run 間集計。P は 0999781（#2888 の直前）、M は 2bfe09e（実装開始時の main）、C は M に候補パッチ（\`candidate.patch\`）を足したもの。"
  echo
  python3 -I summarize_shapes.py ab "${P}" "${M}" "${C}"
} | sed -e 's/[[:space:]]*$//' | cat -s | sed -e '$ { /^$/d; }' >"${TMP_OUT}"
chmod 644 "${TMP_OUT}"
mv "${TMP_OUT}" summarize-output.md
