#!/usr/bin/env bash
# Issue #3541: scan-harness-ab-3541 の summarize-output.md を summarize.py から再生成する。
# 文書の数値は生成物の値をそのまま写す。再実行して git diff が出なければ数値は再計算できている。
# 使い方: bench-data/ から `bash scan-harness-ab-3541/make_summary.sh`
# 参照区間は設けない（--ref-phases=none）。判定は NOTES.md の事前登録の規則（参照幅 = 4 arm の自区間の幅の最大）で行う。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
S=aggregate-regression-bisect/summarize.py
M=scan-harness-ab-3541/2x2
X=--extra-phases=scan_where_nosort_k500
R=--ref-phases=none
ARMS=(b66-h66 b76-h76 b66-h76 b76-h66)

# 各 arm の巡番号が 1〜5 でそろっていることを集計の前に確かめる
for a in "${ARMS[@]}"; do
    for n in 1 2 3 4 5; do
        [[ -f "${M}/${a}-run${n}/self_exact.json" ]] || { echo "missing run: ${a}-run${n}" >&2; exit 1; }
    done
    [[ "$(find "${M}" -maxdepth 1 -type d -name "${a}-run*" | wc -l)" -eq 5 ]] || { echo "unexpected run count: ${a}" >&2; exit 1; }
done

spec() { printf '%s=%s/%s-run*' "$1" "${M}" "$1"; }
cmp() {
    echo "## $3"
    echo
    python3 -I "${S}" "${X}" "${R}" compare "$1" "$2" "$(spec "$1")" "$(spec "$2")"
}

TMP_OUT="$(mktemp scan-harness-ab-3541/.summarize-output.XXXXXX)"
trap 'rm -f "${TMP_OUT}"' EXIT
{
    echo "# summarize.py の出力（x86_64 本機の同一ホスト 2x2 A/B。Issue #3541）"
    echo
    echo "生成: \`bash scan-harness-ab-3541/make_summary.sh\`（手編集しない）。統計量は各 run の p50_us の run 間集計（N=5）。"
    echo
    echo "## 各 arm の集計"
    echo
    python3 -I "${S}" "${X}" "${R}" group "$(spec b66-h66)" "$(spec b76-h76)" "$(spec b66-h76)" "$(spec b76-h66)"
    echo
    echo "## 各 run の値"
    echo
    for a in "${ARMS[@]}"; do
        python3 -I "${S}" "${X}" "${R}" runs "$(spec "${a}")"
        echo
    done
    echo
    cmp b66-h76 b76-h76 "揃えたハーネス（7617fafaa）での binary 効果"
    cmp b66-h66 b76-h66 "揃えたハーネス（66838ad60）での binary 効果"
    cmp b76-h66 b76-h76 "harness 効果（binary は 7617fafaa）"
    cmp b66-h66 b66-h76 "harness 効果（binary は 66838ad60）"
    cmp b66-h66 b76-h76 "元の条件の再現（各 sha 自身のハーネス）"
} | sed -e 's/[[:space:]]*$//' | cat -s | sed -e '$ { /^$/d; }' >"${TMP_OUT}"
mv "${TMP_OUT}" scan-harness-ab-3541/summarize-output.md
