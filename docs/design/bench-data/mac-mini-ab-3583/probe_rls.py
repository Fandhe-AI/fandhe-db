#!/usr/bin/env python3
"""Issue #3583: rls_isolation の差がどの条件に付くかを絞る差分プローブ。

使い方: probe_rls.py <harness_src_dir> <binary> <fixture_redb> <out_json> [<scenario>...]
  - <harness_src_dir> は scripts/crossdb_bench を含む退避ソースの根（固定したハーネス）
  - 各シナリオはサーバーを新しく起動して 1 つだけ測る（前段の状態を持ち込まない）。計測の定義
    （WARMUP・ITERS・measure）はハーネスの common.measure をそのまま使う
  - 計測対象の COUNT(*) は固定文字列。after_* の前段クエリだけ、フィクスチャ入力（PROBE_QUERIES）から vec_literal・sql_escape_literal で組み立てる
シナリオ:
  a_first    tenant-a 接続の COUNT(*)（先頭位置）
  b_first    tenant-b の新しい接続の COUNT(*)（先頭位置。rls_isolation と同じ形）
  a_then_b   tenant-a 接続で COUNT(*) を測ったあと、新しい tenant-b 接続で測る
  b_warm200  tenant-b の新しい接続で warmup を 200 回にして測る
  b_connect  tenant-b 接続の開閉と 1 回目の問い合わせの時間（µs。20 回）
  after_knn / after_hybrid50 / after_hybrid200
             tenant-a 接続で kNN（または window 付き hybrid_rrf）を 100 回流したあと、tenant-a 接続と
             新しい tenant-b 接続で COUNT(*) を測る。クエリは環境変数 PROBE_QUERIES（queries200.jsonl）から読む
"""

from __future__ import annotations

import json
import os
import shutil
import sys
import tempfile
import time

SQL = "SELECT COUNT(*) FROM docs"
# tenant-b セッションの COUNT(*)（全 sha の self_exact.json の tenant_b_count と同じ値）
B_COUNT = 25000
ALL = ["a_first", "b_first", "a_then_b", "b_warm200", "b_connect", "after_knn", "after_hybrid50", "after_hybrid200"]
PRELUDE_RUNS = 100


def main() -> int:
    if len(sys.argv) < 5:
        print(__doc__, file=sys.stderr)
        return 2
    harness, binary, fixture, out = sys.argv[1:5]
    scenarios = sys.argv[5:] or ALL
    for s in scenarios:
        if s not in ALL:
            print(f"unknown scenario: {s}", file=sys.stderr)
            return 2
    sys.path.insert(0, os.path.join(harness, "scripts", "crossdb_bench"))
    import self_db  # noqa: PLC0415 - sys.path 設定後に import する
    from common import measure, sql_escape_literal, vec_literal  # noqa: PLC0415

    def count(conn):
        def f(_):
            with conn.cursor() as cur:
                cur.execute(SQL)
                return cur.fetchone()[0]

        return f

    result: dict = {}
    for sc in scenarios:
        work = tempfile.mkdtemp(prefix="probe3583_")
        server = None
        try:
            db = os.path.join(work, "w.redb")
            shutil.copyfile(fixture, db)
            server = self_db.SelfServer(
                db_path=db, workdir=work, binary=binary, extra_args=["--ddl-allowed-users", self_db.USER_A]
            )
            server.start()
            if sc == "a_first":
                c = server.connect(self_db.USER_A)
                st, last = measure(count(c), [None])
                result[sc] = {**st, "count": last}
            elif sc == "b_first":
                c = server.connect(self_db.USER_B)
                st, last = measure(count(c), [None])
                result[sc] = {**st, "count": last}
            elif sc == "a_then_b":
                a = server.connect(self_db.USER_A)
                sa, la = measure(count(a), [None])
                b = server.connect(self_db.USER_B)
                sb, lb = measure(count(b), [None])
                result["a_then_b.a"] = {**sa, "count": la}
                result["a_then_b.b"] = {**sb, "count": lb}
            elif sc == "b_warm200":
                c = server.connect(self_db.USER_B)
                st, last = measure(count(c), [None], warmup=200)
                result[sc] = {**st, "count": last}
            elif sc.startswith("after_"):
                qpath = os.environ.get("PROBE_QUERIES", "")
                with open(qpath, encoding="utf-8") as qf:
                    qs = [json.loads(line) for line in qf if line.strip()]
                a = server.connect(self_db.USER_A)
                for i in range(PRELUDE_RUNS):
                    q = qs[i % len(qs)]
                    qv = vec_literal(q["embedding"])
                    if sc == "after_knn":
                        sql = f"SELECT id FROM docs ORDER BY embedding <=> '{qv}' LIMIT 10"
                    else:
                        w = {"after_hybrid50": 50, "after_hybrid200": 200}[sc]
                        qt = sql_escape_literal(q.get("text", ""))
                        sql = (
                            f"SELECT id FROM docs ORDER BY hybrid_rrf(embedding, '{qv}', "
                            f"body, '{qt}', window => {w}) LIMIT 10"
                        )
                    with a.cursor() as cur:
                        cur.execute(sql)
                        cur.fetchall()
                sa, la = measure(count(a), [None])
                b = server.connect(self_db.USER_B)
                sb, lb = measure(count(b), [None])
                result[sc + ".a"] = {**sa, "count": la}
                result[sc + ".b"] = {**sb, "count": lb}
            elif sc == "b_connect":
                conn_us, first_us = [], []
                for _ in range(20):
                    t0 = time.perf_counter()
                    c = server.connect(self_db.USER_B)
                    t1 = time.perf_counter()
                    n = count(c)(None)
                    t2 = time.perf_counter()
                    c.close()
                    if n != B_COUNT:
                        raise RuntimeError(f"unexpected count: {n}")
                    conn_us.append((t1 - t0) * 1e6)
                    first_us.append((t2 - t1) * 1e6)
                conn_us.sort()
                first_us.sort()
                result[sc] = {
                    "connect_p50_us": conn_us[len(conn_us) // 2],
                    "first_query_p50_us": first_us[len(first_us) // 2],
                    "first_query_min_us": first_us[0],
                }
        finally:
            if server is not None:
                server.stop()
            shutil.rmtree(work, ignore_errors=True)
    with open(out, "w", encoding="utf-8") as f:
        json.dump(result, f, indent=1, sort_keys=True)
        f.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
