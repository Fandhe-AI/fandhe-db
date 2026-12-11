#!/usr/bin/env python3
"""Issue #3585: 集計の残りの形（GROUP BY・FILTER・DISTINCT・COUNT(col)・索引経路・JOIN 集約・ベクトル集計）の
1 文あたりの所要時間を測る。

使い方: probe_shapes.py <harness_src_dir> <binary> <fixture_redb> <out_json> [--smoke] [<scenario>...]
  - <harness_src_dir> は scripts/crossdb_bench を含む退避ソースの根（固定したハーネス）
  - シナリオごとにサーバーと作業コピーを新しく作り、1 つだけ測る（前段の状態を持ち込まない）。計測の定義
    （WARMUP・ITERS・measure）はハーネスの common.measure をそのまま使う
  - 出力は self_exact.json と同じ形（phases.<name>.p50_us）。summarize.py をそのまま使える
  - SQL はすべて定数。結果は件数・先頭 2 行・全行のハッシュだけを残す（値の全文は残さない）
  - --smoke は EXPLAIN の出力（定数文）も記録する。計測値は判定に使わない
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import sys
import tempfile

# 25,000 行・lang 2 値・topic 数値の docs 表（seed_docs の既定 fixture）に対する定数 SQL。
SCENARIOS: dict[str, str] = {
    "g_full": "SELECT lang, topic, COUNT(*), SUM(id), MIN(id), MAX(id) FROM docs GROUP BY lang, topic",
    "g_filter": (
        "SELECT lang, topic, COUNT(*) FILTER (WHERE id > 1000), SUM(id) FILTER (WHERE id > 5000) "
        "FROM docs GROUP BY lang, topic"
    ),
    "g_count_col": "SELECT lang, topic, COUNT(body), COUNT(lang) FROM docs GROUP BY lang, topic",
    "g_distinct": "SELECT lang, topic, COUNT(DISTINCT id) FROM docs GROUP BY lang, topic",
    "g_select_distinct": "SELECT DISTINCT lang, topic FROM docs",
    "g_index_enum": "SELECT lang, SUM(id), MAX(id) FROM docs GROUP BY lang",
    "g_index_cand": "SELECT lang, SUM(id), MAX(id) FROM docs WHERE topic = 'vector-search' GROUP BY lang",
    "j_group": (
        "SELECT l.label, COUNT(*), SUM(d.id) FROM docs d JOIN langs l ON d.lang = l.lang GROUP BY l.label"
    ),
    "g_high_card": "SELECT id FROM docs WHERE id < 9000 GROUP BY id HAVING COUNT(*) > 1",
    "u_filter": "SELECT COUNT(*) FILTER (WHERE lang = 'ja'), SUM(id) FILTER (WHERE id > 100) FROM docs",
    "u_count_col": "SELECT COUNT(lang), COUNT(body) FROM docs",
    "u_count_distinct": "SELECT COUNT(DISTINCT topic) FROM docs",
    "u_index": "SELECT COUNT(*), SUM(id) FROM docs WHERE lang = 'ja'",
    "v_sum": "SELECT SUM(embedding), AVG(embedding) FROM docs",
}
# 準備に要る DDL・INSERT（j_group だけ）。JOIN の相手は lang ごとに 1 行の小表。
SETUP: dict[str, list[str]] = {
    "j_group": [
        "CREATE TABLE langs (id BIGINT PRIMARY KEY, lang TEXT, label TEXT)",
        "INSERT INTO langs (id, lang, label) VALUES (1, 'ja', 'japanese'), (2, 'en', 'english')",
    ],
}


def digest(rows: list) -> dict:
    """結果の検算用。件数・先頭 2 行・全行のハッシュ（値の全文は残さない）。"""
    h = hashlib.sha256()
    for r in rows:
        h.update(repr(r).encode("utf-8"))
    head = [repr(r)[:120] for r in rows[:2]]
    return {"nrows": len(rows), "head": head, "sha256": h.hexdigest()[:16]}


def main() -> int:
    args = sys.argv[1:]
    smoke = "--smoke" in args
    args = [a for a in args if a != "--smoke"]
    if len(args) < 4:
        print(__doc__, file=sys.stderr)
        return 2
    harness, binary, fixture, out = args[:4]
    names = args[4:] or list(SCENARIOS)
    for n in names:
        if n not in SCENARIOS:
            print(f"unknown scenario: {n}", file=sys.stderr)
            return 2
    sys.path.insert(0, os.path.join(harness, "scripts", "crossdb_bench"))
    import self_db  # noqa: PLC0415 - sys.path 設定後に import する
    from common import measure  # noqa: PLC0415

    phases: dict = {}
    for name in names:
        work = tempfile.mkdtemp(prefix="shapes3585_")
        server = None
        try:
            db = os.path.join(work, "w.redb")
            shutil.copyfile(fixture, db)
            server = self_db.SelfServer(
                db_path=db, workdir=work, binary=binary, extra_args=["--ddl-allowed-users", self_db.USER_A]
            )
            server.start()
            conn = server.connect(self_db.USER_A)
            for stmt in SETUP.get(name, []):
                with conn.cursor() as cur:
                    cur.execute(stmt)
            sql = SCENARIOS[name]
            info: dict = {}
            if smoke:
                try:
                    with conn.cursor() as cur:
                        cur.execute("EXPLAIN " + sql)
                        info["explain"] = [repr(r)[:300] for r in cur.fetchall()]
                except Exception as e:  # noqa: BLE001 - 記録だけ。判定には使わない
                    info["explain_error"] = type(e).__name__ + ": " + str(e)[:200]

            def run(_):
                with conn.cursor() as cur:
                    cur.execute(sql)
                    return cur.fetchall()

            try:
                stats, last = measure(run, [None])
            except Exception as e:  # noqa: BLE001
                if not smoke:
                    raise
                phases[name] = {"error": type(e).__name__ + ": " + str(e)[:200], **info}
                continue
            phases[name] = {**stats, "result": digest(last), **info}
        finally:
            if server is not None:
                server.stop()
            shutil.rmtree(work, ignore_errors=True)
    with open(out, "w", encoding="utf-8") as f:
        json.dump({"phases": phases}, f, indent=1, sort_keys=True)
        f.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
