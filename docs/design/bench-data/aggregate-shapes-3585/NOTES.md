# 集計の残りの形の #2888 の負担: Mac mini の同一ホスト A/B の生データ（Issue #3585）

設計記録: [aggregate-loop-regression.md](../../aggregate-loop-regression.md)「集計の残りの形の #2888 の負担（Issue #3585）」。生データ（`self_exact.json`・`stdout.log`）は書き換えない（行末空白の削除を除く）。計測規約は [benchmark-judgement-policy.md](../../benchmark-judgement-policy.md)。退避（`build_stash.sh`）は [../mac-mini-ab-3226/build_stash.sh](../mac-mini-ab-3226/build_stash.sh) をそのまま使った。

## 収録内容

| パス | 内容 |
| ---- | ---- |
| `ab/<sha7>-run<N>/` | P（0999781）・C（c364374）の N 巡目の `self_exact.json`・`stdout.log` |
| `ab/2bfe09e-p<sha7>-run<N>/` | M（2bfe09e）の N 巡目。P と対にした run と C と対にした run に分けて保存した |
| `ab/order.log`・`ab/loadavg.log` | 実行順・各 run の前後の 1 分平均の負荷（UTC 時刻つき） |
| `manifest.tsv` | 3 sha の commit hash・各バイナリと `Cargo.lock` の sha256・fixture の sha256 |
| `candidate.patch` | M に足した候補パッチ（C。`crates/` の差分） |
| `probe_shapes.py` | シナリオごとに新しいサーバーを起動して 1 つの形だけを測る（`common.measure` を流用） |
| `run_shapes.sh` | 輪番のドライバ（M P M C \| C M P M \| …） |
| `summarize_shapes.py`・`make_summary.sh`・`summarize-output.md` | 集計と、再生成した生成物（文書の数値の出典） |

## 環境

- 機種・OS・ツールチェーンは [../mac-mini-ab-3583/NOTES.md](../mac-mini-ab-3583/NOTES.md) と同じ Mac mini（Apple M4・10 コア・16 GB）。Python 3.15.0・psycopg 3.3.5（`psycopg-c` の C 実装）・numpy 2.5.2 を専用の venv に入れた（版は `scripts/crossdb_bench/requirements.txt` と同じ）
- 計測日: 2026-12-11。専有環境ではない（`BENCH_DEDICATED_ENV` は設定していない）。退避ビルド直後は Spotlight の索引作成で 1 分平均が 10 を超えたため、1 分平均が 2.0 未満に下がるまで待ってから始めた（`ab/loadavg.log` の 1 分平均は 1.20〜1.98。セッションは約 6 分）
- fixture: 25,000 行・128 次元。sha ごとにその sha 自身の `seed_docs` で作った

## 手順

1. `build_stash.sh <stash> 2bfe09e 0999781 c364374`: 各 sha を `git archive` で展開し、`cargo build --release --locked` でバイナリを作って退避した
2. smoke: `probe_shapes.py --smoke` を 3 arm で 1 回ずつ流し、全形の経路（`EXPLAIN` の `access_path`）と結果のハッシュが 3 arm で一致することを確かめた。P の `v_sum`（機能なし）と JOIN の `EXPLAIN`（P は未対応）は想定どおり失敗した。判定には使っていない
3. `run_shapes.sh <stash> <out> 0999781 2bfe09e c364374`（`BENCH_ROUNDS=7`）。ハーネスは M の退避ソースで全 arm を固定した。P は `v_sum` を測らない
4. 集計: `bash aggregate-shapes-3585/make_summary.sh`（`bench-data/` から）

## 計測の前に決めた判定規則

設計記録の「判定規則」節（R1〜R4）。主統計量は各 run の p50_us の min-of-N と median の併記。

## 観測した事実（計画との差）

- 索引は明示の `CREATE INDEX` が無くても初回の走査で構築される。このため `g_index_*`・`u_index` は索引の DDL なしで経路（`scalar_index_group_enumeration`・`scalar_index_candidates`）に入る
- `g_high_card` は GROUP BY のグループ数の上限（10,000）に当たるため、`WHERE id < 9000` で 9,000 グループにした
- `COUNT(*)` だけの GROUP BY は列挙形でもスロットループを通らない（件数だけで確定する）ため、`g_index_enum` は `SUM`/`MAX` を使った
- P（0999781）は JOIN の `EXPLAIN` が未対応で、`SUM`/`AVG(embedding)` が無い

## 規約からの逸脱

- 専有環境ではない
- P と M の間に参照区間が無く、R1 の実測帯に基づく判定は保留
- 計測した C（c364374）の候補パッチのうち、本体に入れたのは列挙形のスロットループだけ（残りは不採用）。計測値は C の全体の値で、採用した 1 か所の単独の値ではない。採用した形（`g_index_enum`）は列挙形だけを通り、他のループの変更の影響を受けない

## 注意

- `candidate.patch` と `stdout.log` は行末の空白を削除して保存した（editorconfig-checker のため）
- ローカルの絶対パス・ホスト名・ユーザー名は含めていない
- 秘密情報は含まない
