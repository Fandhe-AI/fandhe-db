# Mac mini の同一ホスト A/B（ハーネス固定）の生データ（Issue #3583）

設計記録: [aggregate-loop-regression.md](../../aggregate-loop-regression.md)「66838ad60 から 7617fafaa の rls_isolation・vector_knn_where（Issue #3583）」。生データ（`self_exact.json`・`stdout.log`・probe の JSON）は書き換えない（下記のパス置換と行末空白の削除を除く）。計測規約は [benchmark-judgement-policy.md](../../benchmark-judgement-policy.md)。手順・スクリプトの作法は [../mac-mini-ab-3226/NOTES.md](../mac-mini-ab-3226/NOTES.md)（#3226・#3301）と同じ。

## 収録内容

| パス | 内容 |
| ---- | ---- |
| `ab-c/` | 主セッション: 7617fafaa のハーネスで固定し、66838ad60（G）・main（H。5c754f65）対 7617fafaa（B）。psycopg C 実装。各 5 ペア |
| `harness2x2-c/` | 補助セッション: 66838ad60 のハーネスで固定し、66838ad60 対 7617fafaa。psycopg C 実装。5 ペア |
| `ab/`・`harness2x2/` | 上の 2 セッションを psycopg の Python 実装で先に回した分（libpq を直接使う純 Python 実装）。結論は同じ |
| `ablation/` | 7617fafaa のバイナリで、元のハーネス（base）と `hybrid_rrf_depth{50,200}` を外した変種（nodepth）を交互に 5 回ずつ |
| `probe/` | 差分プローブ（`probe_rls.py`）。66838ad60・7617fafaa のバイナリを 5 回ずつ交互に |
| `<セッション>/<sha7>-run<N>/`・`<セッション>/7617faf-p<sha7>-run<N>/` | 候補 sha と、それと対にした 7617fafaa の N 巡目の `self_exact.json`・`stdout.log` |
| `<セッション>/order.log`・`loadavg.log` | 実行順・各 run の前後の `uptime`・`vm.loadavg`（UTC 時刻つき） |
| `manifest.tsv` | 3 sha の commit hash・各バイナリと `Cargo.lock` の sha256・fixture（jsonl・queries）の sha256 |
| `run_fixed_harness.sh` | 退避した sha のバイナリを、指定した 1 つの sha のハーネスで輪番計測する |
| `ablation_nodepth.sh`・`probe_rls.py` | ablation・差分プローブのドライバ |
| `make_summary.sh`・`summarize-output.md` | 集計を再生成するスクリプトと生成物（文書の数値の出典） |

退避（`build_stash.sh`）は [../mac-mini-ab-3226/build_stash.sh](../mac-mini-ab-3226/build_stash.sh) をそのまま使った。

## 環境

- 機種: Mac mini（Apple M4・10 コア・16 GB）。OS: macOS 27.0.1。rustc 1.100.0（0ef1bc386 2026-11-09）
- Python 3.15.0（Homebrew）・psycopg 3.3.5・numpy 2.5.2。#3542 の計測（Python 3.14.8・psycopg 3.3.5 の C 実装）とは Python の版が違う。psycopg の C 実装は `psycopg-c==3.3.5` を同じ Mac mini でソースからビルドして使った（3.15 用の `psycopg-binary` の wheel が無いため。`pip` の版はリポジトリの `requirements.txt` と同じ）。Python 実装の分（`ab/`・`harness2x2/`）は先に回した
- 計測した sha（hash の全桁と各バイナリの sha256 は `manifest.tsv`）:
  - 66838ad608609dbe684c906a60d69a42f7758bac（G。#3223 の後）
  - 7617fafaa039b107fc0a74ddc3586f3fe703357e（B。Issue が比べている main）
  - 5c754f65b39493c053671a03519f0786297abb60（H。実装開始時の origin/main）
- fixture: 25,000 行・128 次元・queries 200。sha ごとにその sha 自身の `seed_docs` で作った。jsonl と queries は 3 sha でバイト一致（`manifest.tsv`）
- 計測日: 2026-12-11。同時実行: GUI のログインセッションが 1 つ残っている（操作なし）。計測の前に自分の重いプロセスが無いことを確かめた（退避ビルド直後は Spotlight の索引作成で 1 分平均が 10 を超えたため、各セッションは 1 分平均が 2.0 未満に下がるのを待ってから始めた）
- `BENCH_DEDICATED_ENV` は設定していない（規約 §5 の専有環境の自己申告はしていない）

## 手順

1. `build_stash.sh <stash> 7617fafaa 66838ad60 5c754f65b39493c053671a03519f0786297abb60`: 各 sha を `git archive` で展開し、`cargo build --release --locked` でバイナリを作って退避した
2. smoke: 7617fafaa のハーネスを 66838ad60 と main のバイナリで 1 回ずつ流し、拒否・接続断が無いこと（全 phase が計測できること）を確かめた。判定には使っていない
3. `run_fixed_harness.sh 7617faf <stash> <out>/ab-c 66838ad 5c754f6`（主セッション）と `run_fixed_harness.sh 66838ad <stash> <out>/harness2x2-c 66838ad`（補助セッション）。輪番は B G B H | H B G B | …（偶数巡は逆順）。各セッションは 1 分平均の loadavg が 2.0 未満に下がるのを待ってから始めた。計測中はビルドを走らせていない
4. `probe_rls.py`（シナリオは同ファイルの冒頭）を 66838ad60・7617fafaa のバイナリで 5 回ずつ交互に流した（奇数巡は 66838ad60 が先）
5. `ablation_nodepth.sh`: 7617fafaa のバイナリを、元のハーネスと `hybrid_rrf_depth{50,200}` を外した変種で交互に 5 回ずつ
6. 集計: `bash mac-mini-ab-3583/make_summary.sh`（`bench-data/` から）。7617fafaa の run は比較ごとに対にした 5 run だけを使い、比較間で合算しない

## 計測の前に決めた判定規則

- 主統計量は各 run の p50_us の min-of-N（N=5）。median を必ず併記する
- 「差が残る」: ハーネス固定の G 対 B で、min-of-N と median のどちらかの比が固定帯 ±5% を超え、かつ超過分が両 arm の run 間の幅も超える phase
- 参照区間: `rls_isolation` は同じ SQL を流す `agg_count`、`vector_knn_where` は WHERE だけが違う `vector_knn`。参照も動いたセッションは実測帯に基づく判定を保留として扱う
- 差が消えたら engine は変えず、原因をハーネス側に記録する。差が残れば bisect する（今回は差が残らなかったため bisect はしていない）

## ハーネスの固定

- 全 arm で 7617fafaa の `scripts/crossdb_bench`（`run.py`・`self_db.py` ほか）を使った。66838ad60 と main のバイナリでも拒否・接続断なく全 phase が計測できた（smoke と主セッション）。もう一方のハーネス（66838ad60）で 7617fafaa のバイナリを動かすのが補助セッション
- 補助セッションと主セッションを合わせた 2×2（バイナリ × ハーネス）で、差がバイナリとハーネスのどちらに付くかを分けた

## 観測した事実（計画との差）

- `tenant_b_count` は全 run で 25,000（`agg_count` の `result` は 23,000）。tenant-b のセッションは Public（23,000 行）に加えて自テナントの Private（2,000 行）を読む（RLS-11 の契約。`simple_query.rs` 冒頭）ため、現行の挙動と一致する。`self_db.py` の「どのテナントも 23,000」というコメントと `seed_docs.rs` の説明は古い。#3226 の既存の run（66838ad60・7617fafaa を含む）でも同じ値で、バイナリ間の差ではない。`rls_isolation` と `agg_count` は同じ SQL でも読む行の集合が違う
- `scan_where_nosort_k500` は同じ run の生データとして残るだけ（#3541 の参考データ。判定・受け入れ条件には使っていない）

## 規約からの逸脱

- 専有環境ではない（上記の同時実行）
- 7617fafaa の `Cargo.lock` は他の 2 sha と異なる（別コミットどうしの比較のため。sha256 は `manifest.tsv`）
- Python の版と psycopg の実装が #3542 と違う（上記）。絶対値は #3542 と比べない。同一ホスト・同一セッションの比だけを使う

## loadavg

- `loadavg.log` の 1 分平均は、各 run の前後で 1.24〜2.73（4 セッション）。ablation の run は `loadavg.log` を採っていない
- 各セッションの開始時の 15 分平均は、直前の退避ビルド・Spotlight の影響で 3〜5 だった（計測中のプロセスの内訳は採っていない）

## 注意

- `stdout.log` は行末の空白を削除して保存した（editorconfig-checker のため）
- ローカルの絶対パスはプレースホルダに置き換えた: 作業ディレクトリは `<BENCH_ROOT>`、ハーネスの一時領域は `<TMPDIR>`
- 秘密情報は含まない
