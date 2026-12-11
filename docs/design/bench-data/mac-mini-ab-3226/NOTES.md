# Mac mini の同一ホスト A/B の生データ（Issue #3226・#3301）

設計記録: [aggregate-loop-regression.md](../../aggregate-loop-regression.md)・[hybrid-rrf-latency-breakdown.md](../../hybrid-rrf-latency-breakdown.md)。生データ（`self_exact.json`・`stdout.log`）は書き換えない（下記のパス置換と行末空白の削除を除く）。計測規約は [benchmark-judgement-policy.md](../../benchmark-judgement-policy.md)。

## 収録内容

| パス | 内容 |
| ---- | ---- |
| `agg/` | セッション agg: 1e652179（集計の基準。0dfa1a9a の直前）対 7617fafaa（是正後の main）。5 ペア |
| `hybrid/` | セッション hybrid: 8429dc11（hybrid・mode_precision の基準。74eeed13 の直前）対 7617fafaa。5 ペア |
| `scan/` | セッション scan（#3301）: 3ef68d68（Phase 2 の前）・66838ad60（#3223 の後）対 7617fafaa。各 5 ペア |
| `<セッション>/<sha7>-run<N>/` | 候補 sha の N 巡目の `self_exact.json`・`stdout.log` |
| `<セッション>/7617faf-p<sha7>-run<N>/` | その候補と対にした 7617fafaa の N 巡目 |
| `<セッション>/order.log` | 実行順 |
| `<セッション>/loadavg.log` | セッション開始時と各 run の前後の `uptime`・`vm.loadavg`（UTC 時刻つき） |
| `manifest.tsv` | 各 sha の commit hash・`wire-server` と `seed_docs` の sha256・`Cargo.lock` の sha256・fixture（jsonl）の sha256 |
| `build_stash.sh` | 各 sha を 1 回ずつビルドし、バイナリ・fixture・その sha 自身のハーネスを退避する |
| `run_all.sh` | 退避物を使い、比較ごとに 1 セッションを交互に回す |
| `make_summary.sh` | `summarize-output.md` を再生成する |
| `summarize-output.md` | 集計結果（文書の数値の出典） |
| `prelim-20261121/` | 予備計測（下記）。判定には使わない |

## 環境

- 機種: Mac mini（Apple M4・10 コア〔4 P + 6 E〕・16 GB）
- 命令セット（`sysctl hw.optional`）: NEON・FEAT_DotProd・FEAT_FP16・FEAT_BF16・FEAT_I8MM・FEAT_SME あり
- OS: macOS 27.0.1（26A434・arm64）
- rustc 1.100.0（0ef1bc386 2026-11-09）・cargo 1.100.0（3acc79c0c 2026-11-05）
- Python 3.14.8・psycopg 3.3.5（ハーネスは各 sha 自身の `scripts/crossdb_bench/run.py`・`self_db.py`）
- 計測した sha（hash の全桁と各バイナリの sha256 は `manifest.tsv`）:
  - 1e65217915bd3e95873939639606f998a9e03824
  - 8429dc1180e17e100a9e638196fe24744625f989
  - 3ef68d68b48815fd1c2d2f3a7ed2cab859e9c781
  - 66838ad608609dbe684c906a60d69a42f7758bac
  - 7617fafaa039b107fc0a74ddc3586f3fe703357e
- fixture: 25,000 行（可視 23,000 行）・128 次元・queries 200。sha ごとにその sha 自身の `seed_docs` で 1 回作った。export した jsonl と queries は 5 sha でバイト一致（`manifest.tsv`）
- 計測日: 2026-11-22（13:41〜13:50 UTC）
- 同時実行: GUI のログインセッションが 1 つ残っている（操作なし）。Docker Desktop は常駐していたがコンテナは 0 個。他の利用者のログインなし。計測の前に自分の重いプロセス（ビルド等）が無いことを確かめた
- `BENCH_DEDICATED_ENV` は設定していない（規約 §5 の専有環境の自己申告はしていない）

## 手順

1. `bash docs/design/bench-data/mac-mini-ab-3226/build_stash.sh <stash> 7617fafaa 1e652179 8429dc11 3ef68d68 66838ad60`（リポジトリのルートから。以下同じ）: 各 sha を `git archive` で展開し、同じプロファイル（`cargo build --release`）で `wire-server` と `seed_docs` をビルドして退避した。fixture もここで作った
2. `bash docs/design/bench-data/mac-mini-ab-3226/run_all.sh agg|hybrid|scan <stash> <out>` を順に実行した。各セッションは、1 分平均の loadavg が 2.0 未満に下がるのを待ってから始めた（3 セッションとも開始時 1.66〜1.81。下がらなければ計測せずに終了する）。計測中はビルドを走らせていない
3. 1 run は、退避した `wire-server`・fixture・その sha 自身の `run.py` で `--db self --config exact` を 1 回流す（約 10 秒）。ハーネスは fixture を作業コピーへ写してから書き込む（`self_db.py` の copyfile）ため、原本は各 run で同じ
4. 順番（`order.log`）:
   - agg・hybrid（2 arm）: ペア内の順序を巡ごとに反転した（B C → C B → B C → …。B は 7617fafaa）
   - scan（候補 2 つ）: `baseline/cand1/baseline/cand2` の輪番を、偶数巡で逆順にした（B C1 B C2 → C2 B C1 B → …）。7617fafaa が毎巡同じ位置にならない
5. 集計: `bash mac-mini-ab-3226/make_summary.sh`。7617fafaa の run は、比較ごとに対にした 5 run（`7617faf-p<sha7>-run*`）だけを使い、比較間で合算しない（N をそろえるため）
6. 判定: 同一ホストの min-of-N（N=5）の p50 の比を主統計量とし、median の比を併記した。Issue 本文の絶対値（別ホストで測った値）とは比べない

計測の後（2026-11-22・PR #3542 のレビュー対応）に、スクリプトを次のとおり厳しくした。計測に使ったのは変更前のスクリプトで、上の手順はその時点の記述のまま残す。

- `build_stash.sh`: 両方の `cargo build` に `--locked` を付けた。今回の退避物は `--locked` なしでビルドしたが、`manifest.tsv` の `cargo_lock_sha256` は 5 sha とも各コミットの `Cargo.lock`（`git show <sha>:Cargo.lock`）の sha256 と一致し、ロックの更新は起きていない
- `build_stash.sh`・`run_all.sh`: 出力先（退避先）の最終ディレクトリを `mkdir`（`-p` なし）で排他的に作り、既にあれば停止する。`build_stash.sh` は sha ごとのディレクトリも同様にする
- `run_all.sh`: `BENCH_SETTLE_LOAD` と `sysctl -n vm.loadavg`（`{ 1.23 1.45 1.67 }` の形）の値が数値でなければ計測を中止する

Issue #3584 でさらに次を直した（計測済みのデータは変えない。計測は上の修正前のスクリプトで行った）。

- `run_all.sh`: 負荷の取得を `read_loadavg`（グローバル変数へ値を返し、終了状態で失敗を伝える）にし、待機ループは親のシェルで終了状態を見て止める。`stamp` は `date`・`uptime`・`vm.loadavg` を個別に取って書式を確かめ、記録できない run は結果ディレクトリを作らず終了コード 7 で止める
- `run_all.sh`: `BENCH_ROUNDS` は 10 進として扱う（`08` は 8）
- `build_stash.sh`: 同じ `BENCH_TARGET` を使う実行どうしは `<BENCH_TARGET>/.build_stash.lock` で排他する（ビルドの開始からバイナリのコピー完了まで）。計測時の退避は単一の実行だったため共有は起きていない
- `make_summary.sh`: 生成文書の冒頭のペア数は、検証済みの値から作る

## 参照区間とノイズ帯（規約 §4）

- 規約の判定は、固定 ±5% と実測帯（対象の変更が影響しない参照区間の run 間の幅）の両方を超えた場合に限る
- 今回の比較は、どれも基準 sha と 7617fafaa の間に多くの変更を含む: 1e652179 から 595 コミット、8429dc11 から 359、3ef68d68 から 174、66838ad60 から 120（`crates/` の変更ファイルは 466〜1644）
- このため、対象の変更が影響しないと根拠を示せる phase は無い。前回の予備計測で参照に使った `vector_knn`・`where_compound_count` 等も、これらの区間で min-of-N が動いている
- 結果を見てから「動かなかった phase」を参照に選ぶことはしていない。参照区間は計測の前に全比較で「なし」と決めた
- そのため `summarize-output.md` は、各比較の比・固定帯のクラス・自区間の幅（両 arm の最大）だけを示し、実測帯に基づく判定は「保留」とした（`summarize.py --ref-phases=none`）

## loadavg

- `loadavg.log`（各 run の前後）の 1 分平均: agg 1.58〜1.97・hybrid 1.81〜2.61・scan 1.47〜2.05
- JSON の `meta.loadavg` は、計測の終了時点（`self_db.py` が全 phase の後に呼ぶ `build_meta` の採取時点）の値。1 分平均は agg 1.58〜1.97・hybrid 1.92〜2.61・scan 1.47〜2.05
- セッション開始時の 15 分平均（4.4〜5.3）は、直前の退避ビルドの残り。計測中のプロセスの内訳は採っていない

## run 間の幅

`summarize-output.md` の「自区間の幅（両 arm の最大）」列は、判定に使った基準 sha と、それと対にした 7617fafaa の組の値。判定対象の phase の幅は次のとおり。

| 比較 | phase | 幅 |
| ---- | ----- | -- |
| 1e652179 対 7617fafaa | agg_multi・agg_count・rls_isolation | 3.89%・9.80%・14.74% |
| 8429dc11 対 7617fafaa | hybrid_rrf・bulk_hybrid_k200・mode_precision | 6.86%・5.65%・14.85% |
| 3ef68d68 対 7617fafaa | scan_where_nosort_k500 | 2.17% |
| 66838ad60 対 7617fafaa | scan_where_nosort_k500 | 6.19% |

- 1e652179 の `rls_isolation` は run1 だけ低い（155.21 µs、他は 176.58〜178.08 µs）。7617fafaa の `rls_isolation` にも 50 µs 台の run が 2 本ある（hybrid・scan の各 1 本）（他は 61.79〜63.33 µs）
- 8429dc11 の `mode_precision` は run4 だけ低い（444.29 µs、他は 493.71〜510.25 µs）

## ハーネスの差

- 各 sha は自身の `scripts/crossdb_bench/run.py`・`self_db.py` で計測した。判定対象の phase と `scan_where_nosort_k500` の SQL は 5 sha で同じ。40 run すべてで `agg_count`・`agg_multi` の `result`、`rls_isolation` の `tenant_b_count`、`bulk_hybrid_k200`・`scan_where_nosort_k500` の `rows_returned` が一致する
- 3ef68d68・66838ad60 は kNN の phase（`vector_knn` 等）の演算子が `<#>`（#2952〜#3224 の間）。他の 3 sha は `<=>`
- 7617fafaa は `hybrid_rrf_depth{50,200}`（#3225）の phase が増え、`mode_*`・`bulk_*`・`scan_*` の前に流れる

## 規約からの逸脱

- `Cargo.lock` は sha ごとに異なる（別コミットどうしの比較のため。3ef68d68 と 66838ad60 だけ同じ）。sha256 は `manifest.tsv`
- 専有環境ではない（上記の同時実行）。規約 §5 の採否の根拠にはならない

## 予備計測（`prelim-20261121/`）

- 2026-11-21 に 5 sha × 3 回（巡の中の順番は固定で、7617fafaa は毎巡の最後）で回した計測。各 run の直前にドライバ自身の release ビルドが走り、各回の前後の 1 分平均は 2.98〜10.87 だった
- 規約 §3（5 ペア以上・輪番・バイナリの退避）を満たさないため、判定には使わない。予備計測として生データ（`self_exact.json`・`stdout.log`・`loadavg.log`）だけを残し、集計（旧 `summarize-output.md`）は削除した
- 当時のドライバは `aggregate-regression-bisect/run_bisect_step.sh`。`loadavg.log` の書式は今回と異なる（`uptime` のみ）

## 注意

- `stdout.log` は行末の空白を削除して保存した（editorconfig-checker のため）
- ローカルの絶対パスはプレースホルダに置き換えた: 作業ディレクトリ（`meta.version` のバイナリパスを含む）は `<BENCH_ROOT>`、ハーネスの一時領域は `<TMPDIR>`。`meta.version` の sha256 の先頭はそのまま残す
- 秘密情報は含まない
