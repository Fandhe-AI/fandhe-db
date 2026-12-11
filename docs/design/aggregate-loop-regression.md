# 集計の行ループ性能の退行の原因と是正前後（Issue #1491）

## ステータス

記録（production コード・Makefile・scripts・依存の変更なし）。計測は Issue #1491 で実施した。

## 対応する Issue・ポインタ

- 本 Issue: #1491。親 #1486。是正は兄弟 Issue #1487（PR #3145）・#1488（PR #3148）・#1489（PR #3149）、計測ベンチは #1490（PR #3147）
- 退行を入れたとされる変更: #1098（DISTINCT と COUNT(DISTINCT)。コミット ad07bfd）
- ポインタ: `docs/spec/04-behavior/sql-surface.md` SQL-25（集計表層）。spec 本文は転記しない
- 各 Issue の実装記録は [implementation-status.md](implementation-status.md) の Issue #1487〜#1491 の項、
  計測ベンチは [aggregate-loop-bench.md](aggregate-loop-bench.md)

## 結論（先に）

| 問い | 答え |
| ---- | ---- |
| 退行を入れたコミットは | 本機の bisect で first bad = ad07bfd（#1098）、last good = c94dc5d。#1486 の結論と一致した |
| 是正は退行幅を回収したか | 是正前後（f9f3e1dc8 対 2e94de153）の交互 N=5 で、agg_multi は 232.01 us（回収率 75.94%）、agg_count は 52.59 us（107.91%）、rls_isolation は 57.65 us（103.01%）回収した（参考値。後述の限界を参照） |
| crossdb の「集計系の退行」所見は解消したか | **未解消の水準**。最新の 2e94de153 は last good の c94dc5d に対し agg_multi が 4.6032 倍（min-of-N）。プラン規則の判定は「部分解消」だが、c94dc5d 比では解消していない |
| なぜか | 2026-10-09（cb73a8e）以降に、別の集計経路の増加が重なっている（8e68162 → dc9261e → ac4bbae で agg_multi が 611.79 → 843.69 → 1643.07 us）。#1486 の範囲外で、本 Issue では原因を調べていない |

数値はすべて、コミットした生 JSON を [summarize.py](bench-data/aggregate-regression-bisect/summarize.py) で集計した出力
（各 `summarize-output.md`）から写した。手で丸めた値や「約」の値は使っていない。

## 背景

2026-10-09 の crossdb 再計測で、self exact の集計系フェーズだけが 2026-09-18 より遅くなった（Apple M4 Max・共有機の参考値）。
既存の生データを `summarize.py` で再集計した値（min-of-N、n=5）は次のとおり。

| phase | 0ab63b3（2026-09-18） | cb73a8e（2026-10-09） |
| ----- | --------------------- | --------------------- |
| agg_multi | 248.96 us | 564.04 us |
| agg_count | 104.50 us | 146.08 us |
| rls_isolation | 110.29 us | 166.08 us |
| vector_knn | 573.33 us | 537.04 us |
| group_by_having | 70.58 us | 74.58 us |

生データ: `bench-data/crossdb-20260918T142251Z-ab/` と `bench-data/crossdb-20261009T140039Z-ab/`。
再集計の出力: [summarize-output.md](bench-data/aggregate-regression-bisect/summarize-output.md) の「背景」節。

crossdb のスコアボード（対照 DB との勝敗）は、退行の前も後も agg 系で self の勝ちである。
ここでいう「集計系の退行」所見は、勝敗ではなく self の前回比の悪化を指す。

## bisect

### 条件

- 範囲: good = 0ab63b3、bad = cb73a8e（316 コミット。`git rev-list --merges` は 0 件で履歴は線形）
- 環境: 本機（Linux x86_64・i7-13700K・10 論理 CPU）。#1486 の M4 Max とは別の環境のため、絶対値は比べず、同じ機械の中の比で判定した
  （[env.txt](bench-data/aggregate-regression-bisect/env.txt)）
- 方法: `git bisect` は HEAD を動かすため使わず、`git rev-list --bisect` で中点を選ぶ手動 bisect
- 計測: ステップごとに `self exact` を 3 回計測し、`agg_multi` の p50 の min-of-N で判定
- **判定規則（計測の前に決めた）**: 端点 3 回ずつの min-of-N の中点 T を求め、T 以上なら bad、未満なら good。
  T の ±15% 帯に入った場合は追加計測する規則だったが、全ステップを 3 回計測にしたため追加は発生していない
- ビルド: ステップごとに `git archive` で展開し `cargo build --release`。共有 `CARGO_TARGET_DIR` を使う

### fixture をステップごとに作り直した理由

redb の形式やカタログはコミットによって異なり、別コミットで作った fixture は開けない、または取り違えると誤計測になる。
そのためステップごとに、そのコミット自身の `seed_docs`（25,000 行・128 次元。可視 23,000 行）で fixture を作り直した。
ハーネス（`scripts/crossdb_bench/`）もそのコミットのものを使った。新しい phase を古いバイナリに流して
計測全体が止まるのを避けるためである。古いバイナリに別コミットの fixture を渡したときのエラーの内容は、確かめていない（未確認）。

### 計測の落とし穴: git archive の mtime

最初の試行では、共有 `CARGO_TARGET_DIR` に新しいコミットをビルドした後に古いコミットを展開すると、cargo が
「成果物より古いソース」を変更なしと見なして別コミットの成果物を再利用した。ed2effa で wire-server が
`ArrayValue` の網羅漏れでコンパイルできなくなって気づいた。この試行のデータはすべて破棄して取り直した。
ドライバは展開直後に全ファイルの mtime を現在時刻に更新する（`run_bisect_step.sh`）。

### 全ステップ

端点: good（0ab63b3）の agg_multi は min-of-N 288.90 us、bad（cb73a8e）は 684.88 us、T は 486.89 us。

| step | commit | 件名 | agg_multi p50 (us) の各回 | min-of-N | agg_count min-of-N | 判定 |
| ---- | ------ | ---- | ------------------------- | -------- | ------------------ | ---- |
| 00 | 0ab63b3 | test(bench): crossdb へ NoSQL 対照を追加（#852） | 291.57, 288.90, 292.13 | 288.90 | 74.85 | 端点（good） |
| 00 | cb73a8e | chore: エージェントスキルを最新に更新（#1484） | 684.88, 1186.41, 1218.35 | 684.88 | 150.13 | 端点（bad） |
| 01 | a2195a2 | feat(engine)!: ALTER TABLE DROP COLUMN／ALTER COLUMN TYPE（#1216） | 1085.29, 653.96, 676.84 | 653.96 | 157.47 | bad |
| 02 | a10e115 | feat(engine)!: CREATE VIEW / DROP VIEW（#1048） | 343.91, 344.69, 345.72 | 343.91 | 70.56 | good |
| 03 | 9dece10 | refactor(engine)!: DML 影響行数上限 API の統合（#1116） | 593.77, 621.57, 585.66 | 585.66 | 123.89 | bad |
| 04 | 2459b22 | feat(engine): OFFSET とページング（#1095） | 526.63, 350.39, 403.76 | 350.39 | 77.03 | good |
| 05 | f0d5a19 | feat(engine)!: UNION / UNION ALL / INTERSECT / EXCEPT（#1105） | 659.33, 607.67, 582.99 | 582.99 | 125.49 | bad |
| 06 | 72cb975 | feat(engine)!: EXPLAIN の対象文の拡大（#1102） | 1165.50, 636.57, 614.26 | 614.26 | 141.92 | bad |
| 07 | ad07bfd | feat(engine): DISTINCT と COUNT(DISTINCT)（#1098） | 677.43, 644.52, 668.68 | 644.52 | 123.86 | bad |
| 08 | c94dc5d | docs(wire): TLS 自作実装のセキュリティ監査と設計 ADR（#1097） | 345.34, 339.00, 346.42 | 339.00 | 75.13 | good |

結論: **first bad = ad07bfd（#1098）、last good = c94dc5d（#1097）**。隣り合う 2 コミットで 339.00 us から 644.52 us に跳ねた。
M4 Max の #1486 の結論と同じコミットに収束した。

所見:

- 外れ値が出る。同じコミットでも step 00 の bad（684.88 / 1186.41 / 1218.35）や step 01、step 06 のように 1 回だけ大きく外れる値があり、
  単発の計測では判定を誤りうる。このため全ステップを 3 回計測し min-of-N で判定した
- 0ab63b3 の 288.90 us から a10e115 の 343.91 us、c94dc5d の 339.00 us へは、退行前に小さな段差がある。
  ad07bfd の跳ねとは別の変化で、原因は調べていない
- 集計を通らない group_by_having は c94dc5d の 38.43 us と ad07bfd の 39.96 us でほぼ変わらない
  （値は [summarize-output.md](bench-data/aggregate-regression-bisect/summarize-output.md) の last-good-c94dc5d と first-bad-ad07bfd のグループ集計）。
  vector_knn は外れ値の幅が大きく（幅は同ファイル参照）、前後の差は読み取れない

## 原因の構造分析

cb73a8e 時点のコード（`crates/engine/src/sql/aggregate.rs`。行番号は cb73a8e のもの）を読んだ結果。

1. **集計セルごとの予算判定**: 全走査・Fast 経路・索引経路の 3 箇所は `observe_with_budgets`（158 行付近）を通る。
   この関数は 1 セルごとに `text_len()` と `distinct_footprint()` を観測の前後で読み、2 種類の予算（TEXT の累計と COUNT(DISTINCT) の累計）を判定する。
   COUNT(DISTINCT) を含まない通常の集計（COUNT・SUM・AVG・MIN・MAX）でも、この呼び出しが行ごと・集計ごとに走る
2. **`Accumulator::observe` の先頭分岐**: 828 行付近の先頭で `CountDistinct` かどうかを判定し、該当すれば `observe_distinct`（1080 行付近）へ分岐する。
   通常の集計もこの判定を毎回通る
3. **enum サイズ**: `CountDistinct` の追加で `size_of::<Accumulator>()` が 48 から 64 バイトになった（#1489 の記録による。
   [implementation-status.md](implementation-status.md) の Issue #1489 の項）。集計状態のコピーと配置が大きくなる
4. **別経路への影響なし**: `group_by_having` は `group_by.rs` の別経路で、`where_compound_count` は集計を通らない。
   group_by_having の c94dc5d と ad07bfd の値（上記）から、退行は集計の行ループに閉じていると見ている（`GROUP BY` 経路そのものの計測ではない）

1 セルあたりのコスト（`agg_multi` は 5 集計 × 可視 23,000 行、`agg_count` は 1 集計 × 23,000 行で割った値。本機）:

| 地点 | agg_multi | agg_count |
| ---- | --------- | --------- |
| last good（c94dc5d） | 2.948 ns | 3.266 ns |
| first bad（ad07bfd） | 5.605 ns | 5.385 ns |
| cb73a8e | 5.955 ns | 6.527 ns |

ad07bfd で 1 セルあたり 2〜3 ns 程度が加わっており、#1486 が M4 Max で見た増分と同じ桁である。
ただし、内訳（予算判定・分岐・enum サイズのどれがどれだけか）は本 Issue では分離していない（個別の是正の効果は #1487〜#1489 の記録を参照）。

## 是正内容

意味論は変えていない（NULL の除外、新しいキーだけを計上、予算超過は `54000`、`observe` に来た `CountDistinct` を `XX000` で拒否する fail-closed のガード）。

- **#1487（PR #3145）**: `observe_with_budgets` に `#[inline(always)]` を付けた
- **#1488（PR #3148）**: COUNT(DISTINCT) の予算計上を通常集計の行ループから分離した。`Accumulator::observe` 先頭の分岐を外し、
  DISTINCT 系を含まない集計は `distinct_footprint` を呼ばない軽量経路（`observe_light`）で処理する
- **#1489（PR #3149）**: `CountDistinct` の状態を `Box` で包み、`size_of::<Accumulator>()` を 64 から 48 バイトに戻した

詳細は [implementation-status.md](implementation-status.md) の各 Issue の項。

## 是正前後の A/B（交互 N=5）

- before = f9f3e1dc8（#1487 の直前）、after = 2e94de153（#1489 の直後。本ブランチの base）
- 5 ペアを before → after の順で交互に実行（ペア内の順番は固定）。各計測でそのコミット自身のソース・fixture・ハーネスを使う
- ペア開始時の loadavg: [loadavg.log](bench-data/aggregate-regression-ab/loadavg.log)

| 区間 | before min | before median | after min | after median | ratio (min-of-N) | 自区間の幅 | 判定クラス |
| ---- | ---------- | ------------- | --------- | ------------ | ---------------- | ---------- | ---------- |
| agg_multi | 1808.98 | 1855.24 | 1576.97 | 1589.24 | 0.8717 | 2.72% | 帯内 |
| agg_count | 438.53 | 439.60 | 385.93 | 396.90 | 0.8801 | 6.05% | 帯内 |
| rls_isolation | 471.51 | 474.75 | 413.85 | 416.23 | 0.8777 | 8.97% | 帯内 |
| vector_knn | 645.63 | 660.60 | 638.98 | 674.60 | 0.9897 | 9.71% | 帯内 |
| vector_knn_where | 273.23 | 289.24 | 269.21 | 313.86 | 0.9853 | 27.03% | 帯内 |
| where_compound_count | 109.35 | 111.52 | 121.17 | 125.15 | 1.1080 | 69.77% | 帯内 |
| group_by_having | 50.92 | 52.35 | 50.66 | 51.03 | 0.9949 | 31.84% | 帯内 |

単位は us。「判定クラス」は benchmark-judgement-policy §4 の方式（固定 ±5% と、参照区間の実測 run-to-run 幅の両方を超えた差だけを有効とする）。
参照区間の最大幅が 69.77%（where_compound_count の外れ値）と大きいため、この方式ではどの区間も「帯内」になる。
一方、集計 3 区間の自区間の幅は 2.72%〜8.97% と小さく、before と after の min-of-N も median も分離している（agg_multi の after の最大は before の最小より小さい）。
そのため、集計 3 区間の ratio（min-of-N）は 0.8717〜0.8801 で、共有機の参考値としては改善と読めるが、ポリシー上の有効な差とは言い切れない。

1 セルあたり: agg_multi は before 15.730 ns・after 13.713 ns、agg_count は before 19.066 ns・after 16.780 ns。
この 1 セルあたりの値は、ad07bfd 時点（5.605 ns / 5.385 ns）より大きい。後述の 10-09 以降の増加による。

## last good との比較とスコアボード所見の判定

### 判定基準（計測の前に決めた）

同じ機械の上で、after の agg_multi・agg_count の min-of-N を c94dc5d と比べる。

- (a) 両方のノイズ帯（固定 ±5% と参照区間の実測幅）の内側なら「解消」
- (b) 外側だが、退行幅（ad07bfd − c94dc5d。bisect の生 JSON から算出）の半分以上を回収していれば「部分解消」
- (c) それ未満なら「未解消」

rls_isolation も同じ基準で併記する。いずれも共有機の参考値（`BENCH_DEDICATED_ENV` 未設定）で、専有環境での再測定ではない。

### 結果

c94dc5d（ref）と 2e94de153（after）の交互 N=5（ペア内は ref → after 固定）:

| 区間 | ref min | after min | ratio (min-of-N) | 自区間の幅 | 判定クラス |
| ---- | ------- | --------- | ---------------- | ---------- | ---------- |
| agg_multi | 340.00 | 1565.09 | 4.6032 | 6.72% | 悪化 |
| agg_count | 75.78 | 386.72 | 5.1031 | 31.04% | 悪化 |
| rls_isolation | 78.28 | 408.65 | 5.2205 | 6.78% | 悪化 |
| vector_knn | 602.87 | 656.17 | 1.0884 | 58.19% | 帯内 |
| group_by_having | 39.12 | 52.21 | 1.3346 | 区間の幅は summarize-output.md を参照 | 帯内 |

退行幅に対する回収（上の A/B と bisect の生 JSON から。単位 us）:

| phase | 退行幅（ad07bfd − c94dc5d） | 是正の回収量（before − after） | 回収率 | after − c94dc5d |
| ----- | ---------------------------- | ------------------------------ | ------ | --------------- |
| agg_multi | 305.52 | 232.01 | 75.94% | 1237.97 |
| agg_count | 48.74 | 52.59 | 107.91% | 310.81 |
| rls_isolation | 55.97 | 57.65 | 103.01% | 335.46 |

### 判定

- 基準 (a) は満たさない（c94dc5d の 4 倍超）
- 基準 (b) は、退行幅に対する回収量で見ると 3 区間とも満たす。プラン規則どおりなら **部分解消**
- ただし (b) は、10-09 以降の別の増加を含んだ絶対値（us）の差同士を比べており、参考にとどめる。
  **「集計系が c94dc5d の水準に戻った」とは言えず、crossdb の「集計系の退行」所見は 2e94de153 でも未解消の水準**と記録する
- 10-09 以降の増加は ad07bfd とは別のもので、本機の追加計測（各 n=3、min-of-N の agg_multi）は次のとおり。
  cb73a8e は 684.88 us、8e68162（#2529）は 611.79 us、dc9261e（#2724）は 843.69 us、ac4bbae（#2921）は 1643.07 us、
  f9f3e1dc8（A/B の before）は 1808.98 us。dc9261e と ac4bbae の間に大きな段差がある
  （[summarize-output.md](bench-data/aggregate-regression-bisect/summarize-output.md) の later-* グループ）

## 再現手順

パスはプレースホルダ。`<tgt>` は共有の `CARGO_TARGET_DIR` 用の一時ディレクトリ。

```bash
# 1 コミット分の計測（ビルド・fixture 作り直し・self exact）
BENCH_TARGET=<tgt> bench-data/aggregate-regression-bisect/run_bisect_step.sh <sha> <out_dir> <port>

# 是正前後（ペア内は A -> B 固定）
BENCH_TARGET=<tgt> bench-data/aggregate-regression-ab/run_pairs.sh \
  f9f3e1dc8 before 2e94de153 after <out_dir> 5

# last good との比較
BENCH_TARGET=<tgt> bench-data/aggregate-regression-ab/run_pairs.sh \
  c94dc5d ref 2e94de153 after <out_dir> 5

# 集計（summarize-output.md の再生成）
bash bench-data/aggregate-regression-bisect/make_summaries.sh
```

bisect 本体は `git rev-list --bisect <bad> ^<good>` で中点を選び、`run_bisect_step.sh` を 3 回呼んで判定する手作業の繰り返しである。

## 生データ

- [bench-data/aggregate-regression-bisect/](bench-data/aggregate-regression-bisect/NOTES.md): bisect の全ステップ、端点、以降のコミットの `self_exact.json`
- [bench-data/aggregate-regression-ab/](bench-data/aggregate-regression-ab/NOTES.md): 是正前後の交互 N=5
- [bench-data/aggregate-regression-ref-ab/](bench-data/aggregate-regression-ref-ab/NOTES.md): c94dc5d と 2e94de153 の交互 N=5

## 限界

- 環境が #1486 と違う（本機は x86_64 の Linux、#1486 は Apple M4 Max）。絶対値は比べず、同じ機械の中の比で判定した
- 共有機。他のエージェントのビルド等が並走しており、loadavg は 3〜9 の帯だった。外れ値が出るため min-of-N を主統計量にした
- ハーネスと fixture がコミットごとに違う。クエリの形（`agg_multi` は `COUNT(*), SUM(id), AVG(id), MIN(id), MAX(id)`）は c94dc5d と 2e94de153 の間で変わっていないが、
  fixture の生成物はコミットごとに作り直している
- 2e94de153 は c94dc5d より DISTINCT 系を含む多くの機能を持つため、同じ計測でも経路が同一ではない
- 回収率は絶対値（us）の差の比で、10-09 以降の増加が混ざる
- 規則上の追加計測（T の ±15% 帯に min-of-N が入った場合）は、全ステップを 3 回計測にしたため発動していない。帯に入ったステップも無かった
- 内訳（予算判定・分岐・enum サイズ）は分離していない

## スコープ外

- 10-09 以降の追加の増加（dc9261e → ac4bbae の段差を含む）の原因調査と是正
- `GROUP BY`・索引経路・NoSQL の同等計測
- CI ゲート化（`aggregate_loop_bench` の週次計測は #1490 が担当）

## #2888 の是正（Issue #3208）

- 原因: #2888 で集計の行ループに行ごとの `interrupt::check()` が入った。`check()` は呼ぶたびに thread-local を 3 つ触る（抑止カウンタ・デッドラインのスロット・poll スタック）ため、間引きカウンタ自体が thread-local 側にあっても行ごとに数 ns かかる
- 変更: `interrupt::RowCheck`（ループ局所のカウンタ）を新設し、集計の 3 つの行ループ（Fast 経路の可視 id・全走査・索引候補スロット）の `check()?` を `row_check.tick()?` に置き換えた。行ごとのコストは局所カウンタの減算と分岐 1 つだけになる
- 二重の間引きを避ける: `check()` は内部で既に `CHECK_STRIDE` 回に 1 回しか評価しない。そのまま N 行に 1 回呼ぶと実効間隔が N × `CHECK_STRIDE` 行になる。そこで `RowCheck` は内部の間引きを飛ばす即時評価（`check_reason_inner(force = true)`）を呼ぶ。抑止（`suppressed`）・ラッチ・`fire_after` プローブ・再入無視の意味は `check()` と同一
- 間隔 `ROW_CHECK_INTERVAL` は `CHECK_STRIDE` と同じ 1024。最初の `tick` は必ず評価する（先頭行での確認に依存する既存契約の維持）。置き場所は従来どおりループ先頭で、全走査では RLS の `continue` より前（物理行ごとに進めるので、不可視行だけの走査でも中断できる）
- 間隔の根拠: 評価 1 回（数十 ns）を 1024 行で割ると 1 行あたり 0.1 ns 未満で、4096 にしても差は計測誤差に埋もれる。増分の本体は行ごとの thread-local アクセスで、N の大小ではない。一方で 4096 にすると遅延の上限が 4 倍になり、`statement-interrupt.md` の契約の改訂が要る
- 中断までの最大遅延: 期限到達または切断の検出から、最大 `ROW_CHECK_INTERVAL` 行分の処理（最も重い 1 反復 × 1024）＋確認点を持たない区間＋`Err` の巻き戻し。従来の `check()` と同じ上限で、変わらない。liveness の probe は wire 側の `PROBE_INTERVAL`（250ms）で抑えているため、評価の回数が変わっても probe の頻度は変わらない
- 固定した検査: 確認回数が行数ではなく ⌈行数/1024⌉ の水準になること、後方の確認点・2 回目の poll でも `57014` になること、結果が（NULL・空集合を含め）スコープの有無で一致すること、RLS で他テナントの行が続いても自テナント分だけになること（`sql3208_aggregate_row_check.rs`）
- A/B（同一ホストの壁時計）: 未検証。本変更の作成環境では実施していない。受け入れ条件のうち「#2888 の増分が消える」は、決定的な根拠（行ごとの thread-local アクセスの除去）までで、実測の回収率は後続の計測で確認する

## #2684 の是正（Issue #3211）

- 原因（コード差分からの推論）: #2684 で `Accumulator::observe` が「`eval_aggregate_input` が行ごとに `AggregateRowValue` を作る → `observe_value` が読んで振り分ける」の 2 段になった。式を含まない入力（`COUNT(*)`・id・列参照）でも行ごとに中間値の生成と 2 回目の `match` が入る。前後を分けた実験は未実施（下記）
- 変更: `Accumulator::observe` の先頭ガード（`CountDistinct`・`Grouping`・`StringAgg`・`ArrayAgg`）の後に、式を含まない入力を中間値なしで直接観測する分岐を足した。対象は `AllVisible`・`GroupingKeys`・`VectorColumnPresence`・`IdU64` と各列参照（TEXT・整数系・REAL・DOUBLE・NUMERIC・日付時刻系・BOOLEAN・BYTEA・ENUM・UUID・ARRAY・JSON）
- 従来経路へ戻る条件: 式（`ScalarExpr`・`BoolExpr`・`TypedExpr`・`VectorExpr`）・`VectorColumn`・今後足される variant は `_` の腕で従来の 2 段経路へ戻る（fail-closed）。`StringAgg`／`ArrayAgg` の入力は先頭ガードのまま
- 意味の基準: 現行の「`eval_aggregate_input` → `observe_value`」の合成。NULL は種別確認より前に `Ok(())`、型不一致は同じ `accumulator_bug`（XX000）の文言。列の取り出しと型検査は `aggregate_input.rs` の `cell_*` に集約し、2 経路で共有する
- 変えないもの: `observe_value`・`observe_distinct`・`window.rs` の直接呼び出し・`observe_with_budgets`・FILTER・RLS／TABLE-12 の検査位置。実行時の切替は入れていない
- 固定した検査: 単体の差分テスト `direct_observe_matches_two_stage_path`（入力 × 関数 × 値で、`Ok`／`Err` の文言・`finish`・`text_len` が 2 経路で一致）、結合テスト `sql3211_aggregate_direct_observe.rs`（結果型・値・NULL・空集合・GROUP BY・FILTER・window・テナント境界）
- A/B（同一ホストの壁時計）: 未検証。本変更の作成環境では実施していない。受け入れ条件のうち「#2684 の増分が消える」は、中間値の生成と 2 回目の `match` の除去までが根拠で、実測の回収率は後続の計測で確認する。因果を前後で分ける実験（#2684 以前の直接 match の手移植との比較）も未実施
- スコープ外: `observe_value` のインライン化の復元（#3209）、agg_multi の残差（#3210）、`VectorColumn` の 1 段化

## #2761 の是正（Issue #3209）

- 原因（コード差分からの推論）: #2761 で `Accumulator::observe_value` が `pub(crate)` になり `sql/window.rs` が 2 つ目の呼び出し元になった。以降、集計の行ループへインライン化されなくなったと見られる。`#[inline(always)]` を付けた実験で元の水準へ戻ったという報告があるが、アセンブリでの確認は未実施
- 変更: 本体を非公開の `observe_value_inline`（`#[inline(always)]`）へ移し、`observe_value` はそれを呼ぶだけの薄い入口にした。`Accumulator::observe` の `_` 腕は inline 版を直接呼ぶ。`window.rs` は従来どおり入口を呼ぶ。match の分岐・エラー文言は不変
- 採らなかった案: `observe_value` 自体に `#[inline(always)]` を付ける案。`window.rs` 側にも本体が展開されコードが膨らむため。分離で回復しない場合のフォールバックとする
- 注記: #3211 により式を含まない入力は `observe_value` を通らない。本変更の対象は式・`VectorColumn` などの `_` 腕に限る
- 固定した検査: `sql3209_observe_value_inline.rs`（式入力の集計・ウィンドウ集計・整数オーバーフロー・テナント境界）と既存の `direct_observe_matches_two_stage_path`
- A/B（同一ホストの壁時計）: 未検証。本変更の作成環境では実施していない。受け入れ条件のうち性能回復は充足を主張しない。アセンブリでのインライン確認も未確認

## #2761 後の agg_multi の残差（Issue #3210）

- 目的: #2761 の直前（99fb6d690）に届かない残差があるかを、#3208・#3209・#3211 が入った後の main で測り直す
- 計測: `run_bisect_step.sh` で 99fb6d690 と main（5a24e8f2c）を交互に 5 回ずつ。そのコミット自身のソース・fixture（25,000 行・128 次元）・ハーネスを使い、同一ホスト・同一セッションの比で判定した
- 結果（`agg_multi` の p50、単位 us。出典: [bench-data/aggregate-residual-3210/](bench-data/aggregate-residual-3210/NOTES.md)）

| コミット | 各 run | min | median | max | 幅 |
| -------- | ------ | --- | ------ | --- | -- |
| 99fb6d690 | 876.7 / 877.6 / 954.8 / 884.6 / 1069.7 | 876.7 | 884.6 | 1069.7 | 22.0% |
| 5a24e8f2c | 793.2 / 814.3 / 803.7 / 802.1 / 792.5 | 792.5 | 802.1 | 814.3 | 2.8% |

- 比（main / 99fb6d690）: min-of-N 0.904、median 0.907。main の最悪値（814.3）も 99fb6d690 の最良値（876.7）より速い
- 参照区間の `agg_count`・`rls_isolation` は両者で同水準（比 0.97〜1.00）で、機械・時間帯の差ではない
- 結論: 残差は解消済み。main の `agg_multi` は #2761 の直前より約 9.6% 速く、劣っていない。直接観測（#3211）・`observe_value` の分離（#3209）・行ごとの確認の局所化（#3208）の合算の結果と見られる。どの変更がどれだけ寄与したかの分離は未実施
- コードは変更しない。最適化の候補（`needs_text_budget` による軽量経路・先頭ガードの 1 判定化・overflow 生成部の `#[cold]` 化）は、残差が無いため採用しない。このため追加テストも無い
- 制約: 環境が #1486 と違う（x86_64 の Linux・共有機）。絶対値は Issue 作成時の計測機と比べない。アセンブリ・`perf` での確認は、残差が無いため実施していない（未検証）。個別の寄与と `agg_multi` 以外の集計・GROUP BY・索引経路の同等計測は未実施
- 再実行: `BENCH_TARGET=<dir> bash docs/design/bench-data/aggregate-regression-bisect/run_bisect_step.sh <sha> <out>` を交互に N≥5 回走らせ、`python3 -I docs/design/bench-data/aggregate-regression-bisect/summarize.py compare` で集計する

## COUNT(*) の可視 id 集計の O(1) 化（Issue #3213）

- 原因: 可視 id キャッシュ命中時の Fast 経路は、`COUNT(*)` だけでも可視 id を 1 件ずつ回し、行ごとに中断確認と `observe_light` を呼んでいた（約 10 ns/行の見込み）。件数は id スライスの長さで確定する
- 変更: `execute_aggregate_with_cache` の Fast 経路のキャッシュ命中分岐に、純粋な `COUNT(*)` 専用の分岐を足した。非空のとき中断確認を先頭 1 回だけ行い、スライス長を `Accumulator::observe_present_n` で一括加算し、`finish_aggregate_result` へ合流する（HAVING・射影・結果予算は従来と同じ）
- 適用条件: 全項目が `COUNT(*)`（`DISTINCT`・`FILTER` なし）で、全アキュムレータが `Count`。`GROUPING()` 混在は対象外（`is_pure_count_star`）。WHERE つき・ポリシー適用表（RLS-13）・書き込み Tx は従来どおりキャッシュ経路に入らない
- 不変条件: 可視 id スライスは RLS 検査済みの可視行の正確な集合で、キャッシュは同一テーブル世代・同一 ctx でのみ命中する。件数加算は `checked_add`（超過は `22003`）、`usize` から `u64` への変換失敗は `XX000` で拒否する。中断確認（#3208）は非空のとき 1 回維持する（空スライスは従来どおり確認なし）
- 固定した検査: `sql3213_count_star_visible_len.rs`（初回と命中の一致・`COUNT(id)`／`FILTER`／`DISTINCT` とのオラクル・複数 `COUNT(*)`・NULL・空集合・テナント境界・書き込み後の無効化・対象外の形・命中時の中断）。既存の `sql3208_*`・`sql_visible_cache`・`visible_cache_oracle` は無変更で通る
- A/B（同一ホストの壁時計）: 未検証。本変更の作成環境では実施していない。受け入れ条件のうち性能の回復は充足を主張しない
- スコープ外: `observe_value` のインライン化の復元（#3209）、agg_multi の残差（#3210）

## SUM／AVG／MIN／MAX(id) の畳み込み（Issue #3214）

- 原因: 可視 id キャッシュ命中時の Fast 経路は、`COUNT(*)` 以外の id 集計では可視 id を 1 件ずつ回し、行 × 項目ごとに `observe_light` を呼んでいた（#3213 は純粋な `COUNT(*)` だけを O(1) にした）
- 変更: 同じ分岐に、`is_visible_id_fold` を満たす形の畳み込み分岐を足した。可視 id スライスを `ROW_CHECK_INTERVAL` 件のチャンクで 1 パスに畳み込み（件数・総和 `u128`・最小・最大。必要な統計だけ計算）、結果を `Accumulator::absorb_id_stats` で項目順に各アキュムレータへ反映し、`finish_aggregate_result` へ合流する
- 適用条件: 全項目が `DISTINCT`・`FILTER` なしで、`COUNT(*)`／`COUNT(id)`／`SUM`／`AVG`／`MIN`／`MAX(id)` のいずれか。`GROUPING()`・分散系・式・列・文字列集計が 1 つでもあれば従来の行ループ。`SUM(id)` 等が `IdU64` に束縛されるのは疑似列 `id` を持つ従来方式の表だけで、`id` を宣言した採番方式の表は列集計の経路のまま
- 等価性: id は非負なので、逐次 `checked_add` の失敗は総和が u64 を超えることと同値（`22003`・文言も同じ）。SUM と AVG が併存するときの文言は項目順で先のものが出る。結果型・AVG の丸めは `finish` を共有するため不変
- 不変条件: 可視 id スライスは RLS・TABLE-12 検査済みの正確な集合で、キャッシュは同一テーブル世代・同一 ctx でのみ命中する（#3213 と同じ。ポリシー適用表・書き込み Tx は上流でキャッシュ無効）。中断確認（#3208）はチャンク先頭ごとに即時評価し、非空なら必ず 1 回通る
- 固定した検査: `fold_visible_ids`＋`absorb_id_stats` と逐次 `observe_id` の差分テスト（空・1 行・u64 上限付近・チャンク境界の前後・項目順の文言。`aggregate.rs` の単体テスト）と、`sql3214_id_fold.rs`（初回と命中の一致・`WHERE`／`FILTER` とのオラクル・id 0・テナント境界・書き込み後の無効化・`22003`・対象外の形・命中時の中断）
- 計測（参考・本変更後のみ）: `make bench-aggregate-loop` 相当（rounds=5・25,000 行・x86_64 共有機・loadavg 8 前後）で `agg_multi` の min-of-N 0.022 ms（0.175 ns/セル）。crossdb 側のハーネス・A/B（受け入れ条件の 637 us 比較）は未検証

## 退行前の基準コミットとの同一ホスト比較（Issue #3226。規約上の判定は保留）

- 計測: Mac mini（Apple M4・16 GB・macOS 27.0.1・rustc 1.100.0）。各 sha を同じプロファイル（release）で 1 回ずつビルドしてバイナリを退避し、1e652179 対 7617fafaa を 5 ペア、ペア内の順序を巡ごとに反転して回した（2026-11-22・各 run の前後の 1 分平均 1.58〜1.97）。統計量は同一ホストの min-of-N（N=5）の p50 で、median を併記する。Issue 本文の基準値（別ホストで測った値）とは比べない
- 出典: [bench-data/mac-mini-ab-3226/](bench-data/mac-mini-ab-3226/NOTES.md) の `summarize-output.md`（セッション agg）
- 比べたのは 1e652179（退行コミット 0dfa1a9a の直前）と 7617fafaa の 2 コミットだけ。本文書の bisect の last good（c94dc5d）は今回の同一ホスト計測に含めていない
- 結果（単位 µs。括弧内は median）

| phase | 1e652179（集計の基準） | 7617fafaa（是正後） | 比（min-of-N） | 比（median） | 自区間の幅 | 固定帯 ±5% | 実測帯 | 判定 |
| ----- | ---------------------- | ------------------- | -------------- | ------------ | ---------- | ---------- | ------ | ---- |
| agg_count | 160.54（164.29） | 34.00（34.58） | 0.2118 | 0.2105 | 9.80% | 改善 | — | 保留 |
| agg_multi | 604.21（614.42） | 51.42（52.17） | 0.0851 | 0.0849 | 3.89% | 改善 | — | 保留 |
| rls_isolation | 155.21（177.17） | 62.08（62.42） | 0.4000 | 0.3523 | 14.74% | 改善 | — | 保留 |

- 実測帯: 1e652179 と 7617fafaa の間には 595 コミット（`crates/` の変更 1644 ファイル）があり、対象の変更が影響しないと根拠を示せる参照 phase が無い。このため実測帯は求めず、規約（[benchmark-judgement-policy.md](benchmark-judgement-policy.md) §4）の判定は保留とした
- 観測: 3 phase とも、7617fafaa の min-of-N は 1e652179 の 0.09〜0.40 倍。比と 1 との差（60〜91%）は、固定帯 ±5% と両 arm の run 間の幅（3.89〜14.74%）のどちらよりも大きい。寄与の内訳（#3213・#3214 ほか Phase 2 の各是正）は分離していない
- 66838ad60（#3223 の後）と 7617fafaa の比較（セッション scan）では、`rls_isolation` が 36.04 µs から 50.75 µs（median 37.29 → 61.96 µs）に増えている。`agg_count`・`agg_multi` の比は 1.0012・1.0474 で固定帯の内側。どちらも、別のセッション（agg）で測った基準（1e652179）の値より十分に低い（対にした比較ではないため参考値）。原因の切り分けはしていない
- ハーネスは各コミット自身の `run.py`・`self_db.py`。3 phase の SQL と結果（`result`・`tenant_b_count`）は 5 sha の 40 run で同じ
- 予備計測（2026-11-21・5 sha × 3 回・順番固定）は規約 §3 を満たさないため判定に使わない。生データだけを `bench-data/mac-mini-ab-3226/prelim-20261121/` に残した

## 66838ad60 から 7617fafaa の rls_isolation・vector_knn_where（Issue #3583。engine の退行ではなくハーネスの差）

- 疑い: PR #3542 の同一ホスト A/B（各 sha が自分のハーネスを使用）で、`rls_isolation` が 66838ad60 の 36.04 µs から 7617fafaa の 50.75 µs（median 37.29 → 61.96 µs。比 1.4081・1.6615）、`vector_knn_where` が 1.05〜1.10 倍だった。原因の候補は (a) engine・wire-server の変更、(b) 各 sha 自身のハーネスの差（kNN の演算子 `<#>` と `<=>`、`hybrid_rrf_depth{50,200}` の追加）
- 結論: ハーネスを揃えると、66838ad60・main（5c754f65）・7617fafaa の間に固定帯 ±5% を超える差は無い。差の出どころは (b)。engine は変えない。bisect は不要だった
- 計測: Mac mini（Apple M4・macOS 27.0.1・rustc 1.100.0）。3 sha を release で 1 回ずつビルドして退避し、同じ 7617fafaa のハーネスで 66838ad60・main 対 7617fafaa を 5 ペア回した（輪番 B G B H | H B G B …。2026-12-11・各 run の前後の 1 分平均 1.24〜2.73）。補助として 66838ad60 のハーネスでも 66838ad60 対 7617fafaa を 5 ペア。Python 3.15・psycopg 3.3.5（C 実装を同じ Mac mini でビルド）で、#3542（Python 3.14.8）とは環境が違うため絶対値は比べない。出典: [bench-data/mac-mini-ab-3583/](bench-data/mac-mini-ab-3583/NOTES.md) の `summarize-output.md`

### ハーネス固定の A/B（7617fafaa のハーネス。単位 µs、括弧内は median）

| phase | 比べた sha | sha の値 | 7617fafaa | 比（min-of-N） | 比（median） | 自区間の幅 | 判定 |
| ----- | ---------- | -------- | --------- | -------------- | ------------ | ---------- | ---- |
| rls_isolation | 66838ad60 | 63.96（64.54） | 64.54（64.87） | 1.0091 | 1.0052 | 1.69% | 帯内 |
| rls_isolation | main | 52.08（64.67） | 50.83（64.54） | 0.9760 | 0.9981 | 29.04% | 帯内 |
| vector_knn_where | 66838ad60 | 231.46（234.08） | 233.92（237.88） | 1.0106 | 1.0162 | 4.27% | 帯内 |
| vector_knn_where | main | 229.33（232.00） | 232.58（236.79） | 1.0142 | 1.0207 | 3.30% | 帯内 |
| agg_count（参照） | 66838ad60 | 33.87（35.25） | 34.38（35.33） | 1.0148 | 1.0024 | 12.00% | 帯内 |

- `rls_isolation` の絶対値は 3 sha とも 64 µs 前後で、#3542 の 66838ad60 の 36 µs には戻らない。差は sha ではなくハーネスに付く（次節）
- `rls_isolation` は main 側に 2 本、対にした 7617fafaa 側に 1 本、50 µs 台の run がある（他は 64〜67 µs の 2 峰）。min-of-N の比は帯内でも、自区間の幅が 29.04% と広いので、min-of-N だけでは判定しない（median の比は 0.9981）
- 参照区間（`agg_count`・`vector_knn`）の run 間の幅は 12.00〜16.67% と広く、実測帯に基づく判定は帯内どうしでも強い根拠にはならない。固定帯のクラスはすべて「帯内」
- 同じ比較を psycopg の Python 実装でも回した（セッション ab・5 ペア）。`rls_isolation` の median の比は 66838ad60 で 0.9974、main で 0.9994、`vector_knn_where` は 0.9822・1.0318 で、結論は同じ

### 2×2（バイナリ × ハーネス）と切り分け

| バイナリ | ハーネス | rls_isolation の min-of-N（median） | vector_knn_where の min-of-N（median） |
| -------- | -------- | ----------------------------------- | -------------------------------------- |
| 66838ad60 | 7617fafaa | 63.96（64.54） | 231.46（234.08） |
| 7617fafaa | 7617fafaa | 64.54（64.87） | 233.92（237.88） |
| 66838ad60 | 66838ad60 | 37.67（38.17） | 209.42（216.00） |
| 7617fafaa | 66838ad60 | 30.21（37.04） | 203.37（208.88） |

- バイナリを替えても `rls_isolation` は動かない（同じハーネスの上下で 1.01 倍以内、66838ad60 のハーネスでは median の比 0.9705）。ハーネスを替えると、同じバイナリで 64 → 37 µs と動く
- `vector_knn_where` も同じで、7617fafaa のバイナリは 66838ad60 のハーネス（`<#>`）で median 208.88 µs、7617fafaa のハーネス（`<=>`）で 237.88 µs（1.14 倍）。66838ad60 のバイナリも 216.00 → 234.08 µs（1.08 倍）。#3542 の 1.05〜1.10 倍は、kNN の演算子の差がハーネスに入っていたもの
- ablation: 7617fafaa のバイナリで、元のハーネスから `hybrid_rrf_depth{50,200}` だけを外すと、`rls_isolation` の median は 64.92 µs から 37.63 µs（比 1.7253。5 ペア。他の phase の median の比は帯内。`agg_count`・`agg_multi` の min-of-N は run 間の幅が 34.64%・38.53% と広く、判定に使わない）。#3225 で足した phase が `rls_isolation` の前に流れることが、ハーネス側の直接の原因
- 差分プローブ（5 回の median、新しいサーバーで 1 つのシナリオだけを測る）: tenant-a の先頭位置の COUNT(*) は 68.00 µs（66838ad60）・68.37 µs（7617fafaa）、`window` つき `hybrid_rrf` を 100 回流した後は tenant-a・新しい tenant-b とも 64〜65 µs、kNN を 100 回流した後は 41〜52 µs。どのシナリオでも 2 つのバイナリの差は 1.00 倍前後（`after_knn` は 0.83〜1.09 倍で run 間のばらつきの範囲）。COUNT(*) の所要時間は、サーバーがその前に処理した問い合わせの種類に依存し、テナントにもバイナリにも依存しない
- なぜ `window` つき hybrid の後に COUNT(*) が遅くなるか（サーバー側のキャッシュ・メモリの状態か、CPU の割り当てか）は特定していない。別の問題として扱う余地があり、本 Issue の対象外とした

### 是正または許容

- engine・wire-server の変更は不要（66838ad60・main・7617fafaa に差が無い）。是正のコードは入れていない
- 判断: #3223 の後から main までの間に、`rls_isolation`・`vector_knn_where` を悪化させた engine の変更は無い。観測した増加は、ハーネスの演算子（`<#>` と `<=>`）と `hybrid_rrf_depth{50,200}` の追加で説明できる。許容する
- 今後の比較: `rls_isolation` は他の phase の並びに依存するため、別 sha を比べるときは同じハーネスで揃える（本節の `run_fixed_harness.sh`）

### 限界

- 1 台の Mac mini・専有環境ではない・5 ペア。固定帯 ±5% 未満の差は判定できない
- 実測帯の参照区間（`agg_count`・`vector_knn`）の幅が広く（最大 16.67%）、実測帯に基づく判定は弱い
- Python の版・psycopg の実装が #3542 と違う。#3542 の 36 µs の絶対値は再現しなかったが、66838ad60 のハーネスでの 37〜38 µs と一致する
- `rls_isolation` が前段の phase に依存する仕組み（上記）は未特定
- tenant-b の COUNT(*) は 25,000 行を返す（Public 23,000 行 + 自テナントの Private 2,000 行。RLS-11）。`agg_count`（tenant-a）は 23,000 行で、同じ SQL でも読む行の集合が違う

## 集計の残りの形の #2888 の負担（Issue #3585）

Issue #3208 は `aggregate.rs` の 3 つの行ループだけを `interrupt::RowCheck` にした。残る形（GROUP BY・FILTER・DISTINCT・`COUNT(col)`・索引経路・JOIN 集約・ベクトル集計）を、#2888 の直前と main の同一ホスト A/B で測り、`check()` の負担が残る形に限って `RowCheck` を広げた（SQL-71・SQL-25 のポインタ）。前節までの「スコープ外」にあった「`GROUP BY`・索引経路の同等計測」は本節で実施した。

### 環境と手順

- 機種・OS・ツールチェーン・Python・psycopg（C 実装）は [bench-data/mac-mini-ab-3583/NOTES.md](bench-data/mac-mini-ab-3583/NOTES.md) と同じ Mac mini。専有環境ではない（自己申告していない）
- arm（hash の全桁と各バイナリ・fixture の sha256 は `bench-data/aggregate-shapes-3585/manifest.tsv`）: P は 0999781e（#2888 の直前）、M は実装開始時の main（2bfe09e9）、C は M に候補パッチ（`candidate.patch`）を足したもの。3 つとも同じ release プロファイル・各 sha の `Cargo.lock`・`--locked`。fixture は各 sha 自身の `seed_docs`（25,000 行・128 次元）
- ハーネスは M の `scripts/crossdb_bench` で固定した。`probe_shapes.py` が、シナリオごとに新しいサーバーと作業コピーで 1 つの形だけを測る（`common.measure`。warmup 5・50 反復）。輪番は M P M C | C M P M | …（偶数巡は逆順）で 7 巡。各セッションは 1 分平均の loadavg が 2.0 未満に下がるのを待ってから始め、計測中はビルドを走らせていない（`loadavg.log` の 1 分平均は 1.20〜1.98）
- 各形の経路は `EXPLAIN` の `access_path` で P・M・C とも確かめ、結果（行数・全行のハッシュ）が全 arm・全 run で一致することを集計の前に検査している。P には `SUM`/`AVG(embedding)` が無いため、`v_sum` は M と C だけで測った

### シナリオとループの対応

| 形 | SQL の形 | 通るループ |
| -- | -------- | ---------- |
| g_full・g_filter・g_count_col・g_distinct・g_select_distinct・g_high_card | 複数キーまたは非 TEXT キーの GROUP BY（全走査。FILTER・`COUNT(col)`・`COUNT(DISTINCT)`・`SELECT DISTINCT`・多グループ） | `group_by` の全走査の行ループ |
| g_index_enum | 単一 TEXT キー・WHERE なし・`SUM`/`MAX`（`COUNT(*)` だけの形は列挙のスロットループを通らないため避けた） | `group_by` の列挙形のスロットループ |
| g_index_cand | 索引対応述語つきの単一 TEXT キー | `group_by` の候補走査形のスロットループ |
| j_group | 小表との JOIN ＋ GROUP BY | `join::aggregate` の入力タプルのループ |
| u_filter・u_count_col・u_count_distinct・u_index | GROUP BY なしの FILTER・`COUNT(col)`・`COUNT(DISTINCT)`・索引経路 | `aggregate` の行ループ（#3208 で `RowCheck` 済み。候補パッチの影響を受けない参照区間） |
| v_sum | `SUM`/`AVG(embedding)` | `AggregateInput::VectorColumn` の観測（候補パッチは 1 段化の試作） |

候補パッチ: `group_by` の全走査・列挙形・候補走査形と `join::aggregate` の行ごとの `check()` を `RowCheck` にし、`VectorColumn` を 2 段経路の中間値なしで観測する。グループごと・1 回だけの確認点（グループ値ごと・確定・ソート直後・出力射影）は置き換えない。

### 判定規則（計測の前に決めた）

- R1（P 対 M）: min-of-N と median の両方で比が 1.05 を超え、かつ超過分が両 arm の run 間の幅を超える形を「退行が残る」とする。P と M の間には 779 コミットがあり、対象の変更が影響しないと言える参照区間が無いため、実測帯に基づく判定は保留（#3226 と同じ扱い）
- R2（M 対 C）: ループ L を `RowCheck` にして採用する条件は、L を通る形のどれかで C/M の比が min-of-N と median の両方で 0.95 以下、かつ |比 − 1| が参照区間 `u_*` の実測帯（`(max − min) / min` の最大）を超えること
- R3: `v_sum` の C/M が R2 と同じ基準で改善した場合だけ `VectorColumn` の 1 段化を採用する
- R4: グループごとのループ（反復数がグループ数で、行数ではない）は置き換えない

### 結果

P 対 M（単位 µs。min-of-N と、括弧内は median）:

| 形 | P | M | M/P (min-of-N / median) |
| -- | -- | -- | ----------------------- |
| g_full | 6468.08 (6516.79) | 6158.87 (6333.33) | 0.9522 / 0.9718 |
| g_filter | 7581.50 (7761.12) | 7265.96 (7407.54) | 0.9584 / 0.9544 |
| g_count_col | 6059.13 (6186.38) | 5978.87 (6068.96) | 0.9868 / 0.9810 |
| g_distinct | 7637.58 (7692.96) | 7274.33 (7453.17) | 0.9524 / 0.9688 |
| g_select_distinct | 5770.50 (5842.96) | 5773.04 (5808.58) | 1.0004 / 0.9941 |
| g_index_enum | 1772.17 (1790.33) | 1809.71 (1823.54) | 1.0212 / 1.0185 |
| g_index_cand | 284.37 (287.92) | 270.79 (285.58) | 0.9522 / 0.9919 |
| j_group | 7240.04 (7272.17) | 7498.04 (7525.25) | 1.0356 / 1.0348 |
| g_high_card | 7955.58 (8093.21) | 7953.83 (8062.25) | 0.9998 / 0.9962 |
| u_filter | 4154.25 (4287.79) | 3907.13 (3983.87) | 0.9405 / 0.9291 |
| u_count_col | 3421.63 (3451.04) | 3218.54 (3260.04) | 0.9406 / 0.9447 |
| u_count_distinct | 4143.46 (4222.25) | 3954.87 (4013.92) | 0.9545 / 0.9507 |
| u_index | 914.29 (917.79) | 891.04 (903.00) | 0.9746 / 0.9839 |

- どの形も M は P を超えず、固定帯 ±5% の中（+5% 超の比は無い。最大は `j_group` の 1.0356 / 1.0348）。R1 の「退行が残る」形は無い。#2888 の行ごとの確認の負担は、#3208 以降の main では残っていない

M 対 C（C/M は min-of-N / median。参照区間 `u_*` の実測帯は 5.09%、固定帯は 5%）:

| 形 | M | C | C/M | 採用条件（R2） |
| -- | -- | -- | --- | -------------- |
| g_full | 6271.83 (6352.92) | 6173.67 (6260.50) | 0.9843 / 0.9855 | 満たさない |
| g_filter | 7346.92 (7432.17) | 7268.04 (7362.79) | 0.9893 / 0.9907 | 満たさない |
| g_count_col | 6030.25 (6085.67) | 5898.08 (5972.21) | 0.9781 / 0.9814 | 満たさない |
| g_distinct | 7362.71 (7513.50) | 7258.33 (7310.92) | 0.9858 / 0.9730 | 満たさない |
| g_select_distinct | 5772.58 (5818.71) | 5643.00 (5724.58) | 0.9776 / 0.9838 | 満たさない |
| g_index_enum | 1795.87 (1833.33) | 1677.29 (1713.58) | 0.9340 / 0.9347 | 満たす |
| g_index_cand | 282.58 (287.46) | 267.33 (274.92) | 0.9460 / 0.9564 | 満たさない（median が 0.95 超） |
| j_group | 7401.37 (7513.42) | 7417.92 (7492.92) | 1.0022 / 0.9973 | 満たさない |
| g_high_card | 8086.25 (8143.04) | 8025.79 (8092.83) | 0.9925 / 0.9938 | 満たさない |
| u_filter（参照） | 3922.79 (3965.12) | 3936.96 (3965.29) | 1.0036 / 1.0000 | — |
| u_count_col（参照） | 3253.17 (3287.17) | 3270.63 (3279.00) | 1.0054 / 0.9975 | — |
| u_count_distinct（参照） | 4015.46 (4053.00) | 3970.00 (4005.25) | 0.9887 / 0.9882 | — |
| u_index（参照） | 883.50 (891.71) | 885.96 (889.96) | 1.0028 / 0.9980 | — |
| v_sum | 6453.29 (6527.79) | 6311.67 (6345.75) | 0.9781 / 0.9721 | 満たさない |

各 run の値・自区間の幅は `bench-data/aggregate-shapes-3585/summarize-output.md`（`make_summary.sh` で再生成）。

### 判定

- 採用: 列挙形のスロットループ（`observe_group_slots`）だけを `RowCheck` にした。`g_index_enum` が R2 を満たす。`RowCheck` は `observe_group_enumeration` で 1 つ作り、全グループで共有する（グループごとに作ると最初の `tick` の即時評価が増える）。グループ値ごとの確認は `check()` のまま
- 不採用（`check()` のまま）と理由:
  - 全走査の行ループ: 全形で C/M は 0.97〜1.00 で、参照区間の実測帯の中。1 行あたりの確認は 4.8 ns 程度と全走査の 1 行あたりのコスト（約 250 ns 以上）に比べて小さい。#2888 の直前に対する負担も残っていない（R1）
  - 候補走査形: C/M は 0.9460 / 0.9564 で、median が固定帯の外に出ない。候補が約 2,000 件（topic 12 値のうち 1 値）と少なく、所要時間の全体が 0.3 ms 弱で確認の総量が小さい
  - JOIN 集約の入力タプルのループ: C/M は 1.0022 / 0.9973。JOIN の他の行ループ（`join::exec` のプローブ・一致ペア）の確認が行ごとに残るため、このループだけを置き換えても支配的でない
  - グループごとのループ（R4）: 反復数がグループ数で行数ではない。`g_high_card`（9,000 グループ）の M/P は 0.9998 / 0.9962 で負担が見えない
- `VectorColumn` の 1 段化（R3）: `v_sum` の C/M は 0.9781 / 0.9721 で、参照区間の実測帯（5.09%）の中。採用しない。2 段経路の中間値は `Cow::Borrowed` で、128 次元の加算に比べて負担が帯内。試作は外した（`candidate.patch` に残る）
- 本文の「残差は check() の負担ではない」: R1 で退行が残る形は無く、該当なし

### 固定した検査

- `tests/sql_t40_up/sql3585_group_by_row_check.rs`: 経路（全走査・列挙形・候補走査形）の固定、列挙形の確認回数が行数ではなく ⌈行数/1024⌉ の水準であること、全走査が行ごとの確認のままであること、グループごとの確認の下限、全確認点での `57014`、`InterruptScope` の 2 回目の poll での `57014`、3 条件（スコープ無し・遠い期限・発火しない poll）での結果一致、RLS（他テナントの行が 2 区間以上続いても自テナント分だけ。期限切れなら `57014`）、明示 Tx の `25P02` と `ROLLBACK` での復帰
- 置き換えをやめて `check()` に戻すと、確認回数のテストが `seen=2515` で失敗する（手元で確認）。`sql1952_deadline_loops.rs` の `MIN_CHECKS` は小さな表で索引経路を通らないため変更していない

### 限界

- 1 台の Mac mini・専有環境ではない・7 ペア。固定帯 ±5% 未満の差は判定できない。`g_index_cand` の C/M は median が 0.9564 で、判定規則（固定帯と実測帯の両方）に従い不採用とした
- P と M の間に参照区間が無い（779 コミット）。R1 は固定帯のクラスと自区間の幅だけで、実測帯に基づく判定は保留
- `v_sum` は P に機能が無く、#2888 の直前とは比べていない
- fixture は 25,000 行・lang 2 値・topic 12 値。グループ数が多い形（`g_high_card` は 9,000）以外は、グループごとのループの負担を測っていない
