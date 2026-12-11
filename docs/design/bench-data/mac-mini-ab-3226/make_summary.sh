#!/usr/bin/env bash
# Issue #3226・#3301: mac-mini-ab-3226 の summarize-output.md を summarize.py から再生成する。
# 文書の数値は生成物の値をそのまま写す。再実行して git diff が出なければ数値は再計算できている。
# 使い方: bench-data/ から `bash mac-mini-ab-3226/make_summary.sh`
# 参照区間: 比較する sha の間に 120〜595 コミット（crates/ の変更 466〜1644 ファイル）があり、対象の変更が
# 影響しないと根拠を示せる phase が無いため、全比較で --ref-phases=none（実測帯に基づく判定は保留）とする。
# 7617fafaa の run は比較ごとに対にした run（<base7>-p<cand7>-run*）だけを使い、比較間で合算しない。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
S=aggregate-regression-bisect/summarize.py
M=mac-mini-ab-3226
X=--extra-phases=hybrid_rrf,bulk_hybrid_k200,mode_precision,scan_where_nosort_k500
R=--ref-phases=none

# 対にした 2 arm の巡番号が一致し、5 ペア以上そろっていることを集計の前に確かめる（規約 §3 の N ≥ 5。
# 片方の巡だけが欠けた状態を、正常な比較として集計しないため）
# 検証済みのペア数をグローバル変数 PAIRS へ返す（コマンド置換で呼ぶと exit が親を止めないため）
check_pairs() {
  local ses="$1" c7="$2" a b
  a="$(cd "${M}/${ses}" && for d in "${c7}"-run*/; do d="${d%/}"; echo "${d##*-run}"; done | sort -n)"
  b="$(cd "${M}/${ses}" && for d in 7617faf-p"${c7}"-run*/; do d="${d%/}"; echo "${d##*-run}"; done | sort -n)"
  if [[ "${a}" != "${b}" ]]; then
    echo "unpaired runs in ${ses} for ${c7}" >&2
    exit 1
  fi
  PAIRS="$(printf '%s\n' "${a}" | grep -c .)"
  if [[ "${PAIRS}" -lt 5 ]]; then
    echo "fewer than 5 pairs in ${ses} for ${c7}" >&2
    exit 1
  fi
  for d in "${M}/${ses}/${c7}"-run* "${M}/${ses}/7617faf-p${c7}"-run*; do
    [[ -f "${d}/self_exact.json" ]] || { echo "missing self_exact.json: ${d}" >&2; exit 1; }
  done
}

section() {
  # $1: 見出し $2: セッション $3: 基準 sha（表示名） $4: 基準 sha の 7 桁
  local title="$1" ses="$2" label="$3" c7="$4"
  echo "## ${title}"
  echo
  python3 -I "${S}" "${X}" "${R}" compare "${label}" 7617fafaa \
    "${label}=${M}/${ses}/${c7}-run*" "7617fafaa=${M}/${ses}/7617faf-p${c7}-run*"
  python3 -I "${S}" "${X}" "${R}" runs \
    "${label}=${M}/${ses}/${c7}-run*" "7617fafaa=${M}/${ses}/7617faf-p${c7}-run*"
}

check_pairs agg 1e65217; P_AGG="${PAIRS}"
check_pairs hybrid 8429dc1; P_HYBRID="${PAIRS}"
check_pairs scan 3ef68d6; P_SCAN1="${PAIRS}"
check_pairs scan 66838ad; P_SCAN2="${PAIRS}"
if [[ "${P_AGG}" == "${P_HYBRID}" && "${P_AGG}" == "${P_SCAN1}" && "${P_AGG}" == "${P_SCAN2}" ]]; then
  PAIRS_TEXT="比較ごとに ${P_AGG} ペア"
else
  PAIRS_TEXT="ペア数は比較ごとに異なる（agg ${P_AGG}・hybrid ${P_HYBRID}・scan 3ef68d68 ${P_SCAN1}・scan 66838ad60 ${P_SCAN2}）"
fi

# 途中で失敗したときに既存の集計記録を途中までの出力で置き換えないよう、一時ファイルへ書いてから置き換える
TMP_OUT="$(mktemp "${M}/.summarize-output.XXXXXX")"
trap 'rm -f "${TMP_OUT}"' EXIT
{
  echo "# summarize.py の出力（Mac mini の同一ホスト A/B。Issue #3226・#3301）"
  echo
  echo "生成: \`bash mac-mini-ab-3226/make_summary.sh\`（手編集しない）。統計量は各 run の p50_us（50 反復の中央値）の"
  echo "run 間集計（${PAIRS_TEXT}）。参照区間は全比較で「なし」（理由は NOTES.md）のため、判定列は「保留」になる。"
  echo
  section "集計の基準 1e652179 対 是正後 7617fafaa（セッション agg）" agg 1e652179 1e65217
  section "hybrid・mode_precision の基準 8429dc11 対 是正後 7617fafaa（セッション hybrid）" hybrid 8429dc11 8429dc1
  section "#3301 の 3ef68d68 対 7617fafaa（セッション scan）" scan 3ef68d68 3ef68d6
  section "#3301 の 66838ad60 対 7617fafaa（セッション scan）" scan 66838ad60 66838ad
} | sed -e 's/[[:space:]]*$//' | cat -s | sed -e '$ { /^$/d; }' >"${TMP_OUT}"
mv "${TMP_OUT}" "${M}/summarize-output.md"
