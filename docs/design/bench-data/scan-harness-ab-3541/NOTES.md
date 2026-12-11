# ハーネスを揃えた scan_where_nosort_k500 の 2x2 A/B の生データ（Issue #3541）

設計記録: [hybrid-rrf-latency-breakdown.md](../../hybrid-rrf-latency-breakdown.md)「Issue #3541」節。計測規約は [benchmark-judgement-policy.md](../../benchmark-judgement-policy.md)。生データは書き換えない（下記のパス置換と行末空白の削除を除く）。

## 収録内容

| パス | 内容 |
| ---- | ---- |
| `2x2/<arm>-run<N>/` | arm の N 巡目の `self_exact.json`・`stdout.log` |
| `2x2/order.log`・`2x2/loadavg.log` | 実行順・各 run の前後の `uptime` と 1 分平均 |
| `arms-2x2.tsv` | arm 定義（`label`・バイナリの sha7・ハーネスの sha7） |
| `run_round.sh` | 1 巡を計測するドライバ（Linux・macOS 両対応） |
| `make_summary.sh`・`summarize-output.md` | 集計の再生成・数値の出典 |
| `manifest.tsv`・`env.txt` | バイナリ・Cargo.lock・fixture の sha256、計測環境 |

arm: `b66-h66`（66838ad60 のバイナリ・ハーネス）・`b76-h76`（7617fafaa の同）・`b66-h76`（66838ad60 のバイナリ・7617fafaa のハーネス）・`b76-h66`（逆）。

## 環境

- Intel Core i5-12400・8 コア・10 GB・Linux 7.0・rustc 1.100.0（`env.txt`）。Mac mini ではない。絶対値は Mac mini の値と比べない
- 共有機（並走エージェントあり。計測中に自分のビルドは走らせていない）。`BENCH_DEDICATED_ENV` は未設定で、規約 §5 により参考値
- fixture は 25,000 行・128 次元・queries 200。jsonl・queries は 2 sha でバイト一致（`manifest.tsv`）
- 開始時の 1 分平均は 1.96（閾値 2.0 未満。ビルド直後の余韻）。以降の run 前後は `loadavg.log`

## 手順

1. 使い捨ての venv に `scripts/crossdb_bench/requirements.txt` の固定版を入れる
2. `BENCH_TARGET=<work>/target bash mac-mini-ab-3226/build_stash.sh <work>/stashA 66838ad60`、同 `stashB 7617fafaa`（10 分の制限のため sha ごとに分け、`<work>/stash` へシンボリックリンクで並べた）
3. 4 通りの組み合わせを 1 回ずつ流して完走を確かめた（判定には使っていない）
4. `bash run_round.sh arms-2x2.tsv <work>/stash 2x2 <n>` を n=1..5 で実行。奇数巡は arms の順、偶数巡は逆順
5. `bash make_summary.sh`（`bench-data/` から）

## 事前登録した判定規則

- 比（min-of-N）r について |r−1| が 5% と参照幅の両方を超え、median も同じ向きのときだけ差とする。参照幅は 4 arm の自区間の幅の最大（同じ binary・同じハーネスの run 間の幅）
- 元の条件の再現が帯内なら「本機では再現せず」とし、binary 起因・harness 起因の結論は出さない（bisect しない）

## 規約からの逸脱

- 4 arm を 1 巡で回し偶数巡で逆順にした（§3 の 2 arm 輪番の例外）
- 非専有の共有機
- 2 sha の `Cargo.lock` は異なる（各コミットのまま `--locked` でビルド）

## 置換

`self_exact.json` の `meta.version` のバイナリのパスの作業ディレクトリを `<BENCH_ROOT>`、`stdout.log` のハーネスの一時領域を `<TMPDIR>` に置き換え、行末の空白を削除した。
