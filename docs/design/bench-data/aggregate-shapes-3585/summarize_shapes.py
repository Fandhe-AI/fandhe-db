#!/usr/bin/env python3
"""Issue #3585: probe_shapes.py の出力（run_shapes.sh の <out_dir>）の集計。標準ライブラリのみ（`python3 -I` で実行する）。

使い方: summarize_shapes.py <out_dir> <P_sha7> <M_sha7> <C_sha7>
統計量は各 run の p50_us（1 計測 = 50 反復の中央値）の run 間集計。`幅` は (max-min)/min。判定規則（計測の前に決めた。
docs/design/aggregate-loop-regression.md の「集計の残りの形」節）:
  R1（P 対 M）: min-of-N と median の両方で比が 1.05 を超え、かつ超過分が両 arm の幅を超える形を「退行が残る」とする。
                P と M の間に参照区間が無いため、実測帯に基づく判定は保留
  R2（M 対 C）: 比が min-of-N と median の両方で 0.95 以下、かつ |比 - 1| が参照区間（u_* の 4 形）の実測帯を超えるとき採用
"""

from __future__ import annotations

import glob
import json
import os
import statistics
import sys

FIXED = 0.05
SCEN_ALL = [
    "g_full", "g_filter", "g_count_col", "g_distinct", "g_select_distinct", "g_index_enum", "g_index_cand",
    "j_group", "g_high_card", "u_filter", "u_count_col", "u_count_distinct", "u_index", "v_sum",
]
REFS = ["u_filter", "u_count_col", "u_count_distinct", "u_index"]


def runs(out: str, pattern: str) -> list[dict]:
    paths = sorted(glob.glob(os.path.join(out, pattern)), key=lambda p: int(p.rsplit("-run", 1)[1]))
    if not paths:
        raise SystemExit(f"no runs: {pattern}")
    return [json.load(open(os.path.join(p, "self_exact.json"), encoding="utf-8"))["phases"] for p in paths]


def vals(rs: list[dict], sc: str) -> list[float]:
    return [float(r[sc]["p50_us"]) for r in rs]


def stat(v: list[float]) -> dict:
    mn, mx = min(v), max(v)
    return {"n": len(v), "min": mn, "med": statistics.median(v), "max": mx, "spread": (mx - mn) / mn}


def check_results(arms: dict[str, list[dict]]) -> None:
    """全 arm・全 run で、同じシナリオの結果ハッシュが一致することを確かめる（一致しなければ停止）。"""
    ref: dict[str, tuple] = {}
    for label, rs in arms.items():
        for r in rs:
            for sc, v in r.items():
                key = (v["result"]["nrows"], v["result"]["sha256"])
                if ref.setdefault(sc, key) != key:
                    raise SystemExit(f"result mismatch: {label} {sc}")


def f2(x: float) -> str:
    return f"{x:.2f}"


def pct(x: float) -> str:
    return f"{x * 100:.2f}%"


def main() -> None:
    if len(sys.argv) != 5:
        raise SystemExit(__doc__)
    out, p7, m7, c7 = sys.argv[1:]
    P = runs(out, f"{p7}-run*")
    MP = runs(out, f"{m7}-p{p7}-run*")
    MC = runs(out, f"{m7}-p{c7}-run*")
    C = runs(out, f"{c7}-run*")
    check_results({"P": P, "M(P)": MP, "M(C)": MC, "C": C})
    print(f"n: P={len(P)} M(P と対)={len(MP)} M(C と対)={len(MC)} C={len(C)}。全 arm・全 run の結果ハッシュは一致\n")

    print("## R1: P（#2888 の直前）対 M（main）\n")
    print("| 形 | P min | P median | M min | M median | M/P (min-of-N) | M/P (median) | 自区間の幅（両 arm の最大） | 固定帯のクラス | 退行が残る（R1） |")
    print("| -- | ---- | ---- | ---- | ---- | ---- | ---- | ---- | ---- | ---- |")
    for sc in SCEN_ALL:
        if sc == "v_sum":
            continue
        b, a = stat(vals(P, sc)), stat(vals(MP, sc))
        rmin, rmed = a["min"] / b["min"], a["med"] / b["med"]
        spread = max(a["spread"], b["spread"])
        cls = "悪化" if min(rmin, rmed) >= 1 + FIXED else ("改善" if max(rmin, rmed) <= 1 - FIXED else "帯内")
        remain = "はい" if rmin > 1 + FIXED and rmed > 1 + FIXED and min(rmin, rmed) - 1 > spread else "いいえ"
        print(
            f"| {sc} | {f2(b['min'])} | {f2(b['med'])} | {f2(a['min'])} | {f2(a['med'])} | {rmin:.4f} | {rmed:.4f} "
            f"| {pct(spread)} | {cls} | {remain} |"
        )
    print()

    ref_spread = max(max(stat(vals(MC, r))["spread"], stat(vals(C, r))["spread"]) for r in REFS)
    print("## R2: M（main）対 C（候補パッチ）\n")
    print(f"参照区間: {', '.join(REFS)}（候補パッチの影響を受けない形）。実測 run-to-run 幅（最大）: {pct(ref_spread)}、固定帯: {pct(FIXED)}\n")
    print("| 形 | M min | M median | C min | C median | C/M (min-of-N) | C/M (median) | 自区間の幅（両 arm の最大） | 採用条件（R2） |")
    print("| -- | ---- | ---- | ---- | ---- | ---- | ---- | ---- | ---- |")
    for sc in SCEN_ALL:
        b, a = stat(vals(MC, sc)), stat(vals(C, sc))
        rmin, rmed = a["min"] / b["min"], a["med"] / b["med"]
        ok = rmin <= 1 - FIXED and rmed <= 1 - FIXED and abs(rmin - 1) > ref_spread and abs(rmed - 1) > ref_spread
        print(
            f"| {sc} | {f2(b['min'])} | {f2(b['med'])} | {f2(a['min'])} | {f2(a['med'])} | {rmin:.4f} | {rmed:.4f} "
            f"| {pct(max(a['spread'], b['spread']))} | {'満たす' if ok else '満たさない'} |"
        )
    print()

    print("## 各 run の p50_us\n")
    for label, rs in (("P", P), ("M（P と対）", MP), ("M（C と対）", MC), ("C", C)):
        print(f"### {label}\n")
        print("| 形 | " + " | ".join(f"run{i + 1}" for i in range(len(rs))) + " |")
        print("| -- | " + " | ".join("----" for _ in rs) + " |")
        for sc in SCEN_ALL:
            if sc not in rs[0]:
                continue
            print(f"| {sc} | " + " | ".join(f2(float(r[sc]["p50_us"])) for r in rs) + " |")
        print()


if __name__ == "__main__":
    main()
