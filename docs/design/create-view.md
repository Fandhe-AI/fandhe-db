# `CREATE VIEW` / `DROP VIEW`（非マテリアライズド）の設計判断

Issue #909・対象ビヘイビア: TABLE-18・SQL-23（TASK-205）。関連ポインタ:
RLS-10 (b)（複数のテーブル参照を持つ読み取り経路での暗黙適用）・ERR-6
（`42P07`／`2BP01`／`42809` の新設）。

spec 本文は転記しない（`.claude/rules/spec-confidentiality.md` 準拠）。本ドキュメントは
本リポ側の実装判断・設計記録のみを扱う。

`MATERIALIZED VIEW`（TABLE-42）は本ファイル末尾の「Issue #1668 追記」にまとめる。以降の節は
非マテリアライズドビューの記録である。更新可能ビュー（TABLE-43。関連ポインタ SQL-49・
RLS-10 (b)・ERR-6 の `55000`）は末尾の「Issue #1675 追記」にまとめる。
本文 `WHERE` の受理方針（式述語・`OR`・`IS NULL` 等への拡大。Issue #3237）は末尾の
「Issue #3237 追記」にまとめる。

## 概要

保存したクエリをビューとして登録し、`FROM` に書いて読めるようにする。
**非マテリアライズド**とし、参照のたびに定義を展開する。ビュー定義は既存の
許可リストパーサーをそのまま通したもの（許可リストの部分集合）に限って保存し、
参照時は保存済みの定義を**同じパーサーで再検証**する。第 2 の SQL パーサー・
実行器は作らない。

## 受理する構文（Phase 1）

```
CREATE VIEW <name> [(<列別名> [, ...])] AS SELECT <* | 列名リスト> FROM <table | view> [WHERE <単純述語> [AND ...]]
DROP VIEW <name>
```

列別名リスト（Issue #1659）は末尾の「Issue #1659 追記」節を参照。

- body の `LIMIT`・`ORDER BY ... <=>`・`HYBRID`・`USING PLAN`・集計形・式項目
  （`Projection::Items`）・UDF 呼び出し述語（`WherePredicate::PredicateCall`／
  `Expression`）・`EXPLAIN`・`CREATE OR REPLACE` の `VIEW` 以外への適用・`IF NOT EXISTS`・`TEMP`／
  `MATERIALIZED`（`CREATE VIEW` の中では受理しない。`CREATE MATERIALIZED VIEW` は別の文として
  Issue #1664 で受理済み。「Issue #1668 追記」参照）・`WITH CHECK OPTION`（#1673 で対応予定）・末尾の余剰トークンは
  いずれも構造的に受理しない（`42601`）。使える単純述語は
  `Equality`／`Prefix`／`BoolEquality`／`BoolColumn`／`Compare`（列 対
  リテラル）のみ。
  （受理範囲は Issue #3237 の方針に従い Issue #3238 で拡大済み。上の「使える単純述語」は Phase 1 時点の
  記述で、現行は末尾「Issue #3238 追記」を参照。）
- `DROP VIEW` は単一ビュー名（`IF EXISTS` 付きも可。Issue #1614、[drop-table.md](drop-table.md) の「Issue #1614 追記」）の指定のみを受理し、
  `CASCADE`／`RESTRICT` は Issue #1641 で受理に変わった（[drop-table.md](drop-table.md) の「Issue #1641 追記」）。複数名指定は `42601`。
- 拡張クエリプロトコルの `$n` を含む `CREATE VIEW`／`DROP VIEW` は Parse 時点で
  拒否する（DDL はバインドパラメータを受け付けない PostgreSQL の慣習に揃える）。

## ビューを参照するクエリ（Phase 1 のスコープ）

広域取得（SQL-15。`Statement::Scan`）のみをビュー展開の対象とする。
**集計（`Statement::Aggregate`）・ベクトル検索（`Statement::Select`）・
`EXPLAIN` はビュー展開の対象外**とし、意図的にスコープを縮小した
（実装時間の制約による判断。集計はいずれ同じ `resolve_from` を再利用できる
設計だが、追加の列スコープ検査コードが必要なため Phase 1 では見送った）。
ベクトル検索・`EXPLAIN` の対象はそもそも spec 上も対象外（ビューは
ランキング段を持てない）。これらの経路は `lookup.table_exists(view_name)` が
そのまま `false` を返すため `42601` ではなく `42P01`（未定義テーブル）に
fail-closed で落ちる——ビューの存在の有無に関わらず同一の応答になるため
情報漏えいにはならないが、PostgreSQL 的な「操作対象が違う」区別
（`42809` 相当）ではない点は既知の簡略化として記録する。

## Phase 2（Issue #1192）: 本文の受理形の拡大と集計からの参照

対象ビヘイビア: TABLE-18（主対象）・SQL-13／SQL-14（集計・`GROUP BY`）・
SQL-15（広域取得）・SQL-25（`ORDER BY`／`OFFSET`／`DISTINCT`）・SQL-28（JOIN）・
RLS-10 (b)・ERR-6。spec 本文は転記しない。

### 本文の 2 系統

| 系統 | 本文 | 参照時の処理 |
| ---- | ---- | ------------ |
| 単純形（Phase 1。変更なし） | 単一 relation への射影＋単純述語（`LIMIT` なし） | 既存のインライン展開（`Resolved::View`） |
| 評価後射影形（Buffered。新設） | 広域取得に `LIMIT`／`OFFSET`／スカラー `ORDER BY` が付いたもの、集計（`GROUP BY`／`HAVING`／`ORDER BY`／`LIMIT`／`SELECT DISTINCT`）、2 テーブル JOIN（`LIMIT` 必須） | 本文を 1 文として、**参照したセッション自身**の `PolicyContext`・同一スナップショットで既存の実行経路に通し、結果へ外側の列射影と `LIMIT`／`OFFSET` の切り出しだけを行う |

- 判定は `sql::allowlist::classify_view_body`: まず単純形（`parse_view_body`）を
  試し、失敗した場合のみ評価後射影形として、通常の SELECT と同じ
  `validate_sql_tokens` を通して文の種別を確定させ、`check_buffered_body_shape`
  で許可形状（`Scan`／`Aggregate`／`Join`）に絞る。第 2 のパーサー・実行器は
  作らない。`CREATE VIEW` 時はカタログを照会しない構文専用 lookup
  （`StructuralOnlyLookup`）を渡し、判定順序（構文 `42601` → DDL 権限 `42501` →
  カタログ判定）を保つ。参照時は実カタログのラッパー（再帰ガード付き）を渡す。
- 永続化する本文は、検証済みトークン列の正規化描画（`sql::lexer::render_tokens`）。
  旧形式（Phase 1）で保存された単純形本文は無変更で再パースでき、カタログの
  フォーマット変更・移行は不要。`ParsedViewBody`／`parse_view_body`／
  `render_view_body` のシグネチャは変更していない（CTE と共有）。
- 本文に書けないもの（`42601`）: ベクトル順位付け・`HYBRID`・`USING PLAN`・
  `EXPLAIN`・ウィンドウ項目・式項目・式述語・UDF 述語・集計引数の式（本文が
  参照セッションの UDF レジストリに依存しないようにする。連鎖本文の組み込み関数だけの
  式述語は Issue #1436 で例外的に受理する。下記「連鎖」節）。CTE・集合演算・
  サブクエリは Phase 3（Issue #1360）で受理側へ移った。

### 評価後射影形ビューを参照するクエリ

外側クエリは `SELECT <* | 列名リスト> FROM <view> [WHERE ...] [ORDER BY <列>, ...]
LIMIT n [OFFSET m]`（`Statement::BufferedView`。破壊的変更: 公開 enum への variant
追加）。外側の `WHERE`／`ORDER BY` は Phase 3（Issue #1360）で、集計・`DISTINCT`・
ウィンドウ関数・式 `ORDER BY` は Phase 4（Issue #1411）で受理側へ移った（下記）。
式項目・投影位置のスカラーサブクエリは `42601`。列指定が本文の結果列に
無ければ `22000`、本文に同名の結果列が複数あって一意に決まらなければ `42702`
（PostgreSQL は作成時に拒否するが、本実装は参照時に拒否する差異）。`EXPLAIN`・
cursor の `DECLARE`・サブクエリの内側・CTE・集合演算の枝・JOIN の辺・
`validate_statement` からの参照は `42601`。明示トランザクション内では他の読み取り文と
同じく、未 commit の変更を読む経路で本文を評価する。拡張クエリの Describe は
本文の列メタデータを導出して外側の後処理を束縛する（本文は実行しない）。

### 外側の `WHERE`・`ORDER BY`（評価済みセルに対する後処理）

本文を参照者の `ctx` で実行して得た結果行（評価済みセル）に対し、
`sql::view_buffered::plan_outer`（Execute・Describe 共通）が束縛し、`apply_outer` が
`WHERE` → `ORDER BY` → `OFFSET`／`LIMIT` → 射影の順に適用する（PostgreSQL と同じ。
**本文の `LIMIT` の後で絞り込む**）。第 2 の評価器は作らず、既存部品を再利用する。

- `WHERE`: 本文の結果列から合成した `TableSchema` に既存の `bind_scan` で束縛する。
  受理するのは宣言的な葉（`=`・`LIKE`・BOOLEAN・比較・`IN`・`BETWEEN`・`IS [NOT] NULL`）・
  式述語（整数・浮動小数の比較は式として解析される）・`NOT`／`OR`。UDF 述語・サブクエリ
  は `42601`。評価は `sql::join::values` の `cell_scalar`（評価済みセル→`ScalarRef`）と
  既存の宣言的フィルタ・式プログラムを使う。集計本文の `COUNT` 等が持つ
  `Cell::Integer(u64)` は、列の宣言型に合わせて符号付き整数・十進数・浮動小数へ正規化する
  （範囲外は `22003`。黙って NULL にしない）。
- `ORDER BY`: 本文の結果列名で解決する列キーのみ（式キーは `42601`）。比較は
  `sql::join::values` の比較部品（NULL は昇順で末尾・降順で先頭）。`sort_by`（安定）で
  並べ、同値の行は本文の順序を保つ（`sort_unstable*` は使わない）。
- 列の解決: 参照できるのは本文の**結果列**だけ。未知の列は `22000`、同名の結果列が複数あれば
  `42702`、並べ替え・比較できない型（`VECTOR`・`ARRAY` 等）は `22000`。疑似列 `id` は本文が
  `id` を結果列として公開しているときだけ参照でき（式述語の `id` はその結果列の値）、
  公開していない本文では `22000`（ビューが公開しない物理キーでの絞り込みを許さない）。
- 資源: 後処理の対象は本文の結果行（既存の予算で上限済み）で、並べ替えキーは
  「行数 × キー数」の比較値だけ。

### 連鎖・依存関係

- ~~評価後射影形は連鎖の最外段の 1 段に限る~~ は Phase 4（Issue #1411）で緩和した
  （下記「連鎖」節）。
- 本文が読む**すべての** relation の存在を作成時に確認する（`42P01`。JOIN の右辺を
  含む）。JOIN 本文の両辺はテーブルに限る（`42601`）。
- `DROP TABLE`／`DROP VIEW` の依存検査は `base_relation` だけでなく本文が読む全
  relation で判定する（JOIN 右辺の `DROP TABLE` は `2BP01`）。本文を再検証できない
  ビューは fail-closed で「依存あり」とする。`ALTER TABLE DROP COLUMN` は、評価後射影形
  ビューが対象テーブルを読んでいれば保守的に拒否し、無関係なテーブルのみを読む
  ビューは妨げない。

### 集計・`SELECT DISTINCT` からの単純形ビュー参照

`validate_select_statement` の集計・DISTINCT 分岐は `lookup.table_exists` の代わりに
`resolve_from` を使い、単純形ビューは基底テーブルへ書き換えてビュー由来の述語を
先頭にマージする（`build_aggregate_from_resolved`。非破壊）。列スコープは
`sql::view::check_aggregate_columns_within_view` で検査する（グループキー・集計
引数の式木・`GROUP BY` 列・`ORDER BY` 対象・`WHERE` の `OR`／`NOT` を再帰。ビューが
公開しない列を集計に使う filter oracle を塞ぐ）。評価後射影形ビューへの集計は
`42601`。`EXPLAIN` の集計も同じ経路を通るため、単純形ビューへの
`EXPLAIN SELECT COUNT(*) ...` を受け付けるようになった（広域取得の `EXPLAIN` が
既にビュー展開を受け付けているのと整合）。

### RLS-10 (b) の維持

`ViewDef` は Phase 2 でも `tenant_id`／`PolicyContext`／作成者の情報を持たない。
評価後射影形の本文は参照セッションの `ctx` で既存の実行経路が評価するため
（JOIN は両辺に独立して適用）、作成者の可視性は構造的に引き継がれない。外側の
後処理（`sql::view_buffered`）は `PolicyContext` を受け取らず、可視性判定に関与
しない。3 テナント対照の結合テスト（`tests/table18_view.rs`）で固定した。

## Phase 3（Issue #1360）: 本文の受理形のさらなる拡大

対象ビヘイビア: TABLE-18（主対象）・SQL-28・SQL-29・RLS-10 (b)・ERR-6。spec 本文は
転記しない。

### 受理する本文（評価後射影形）

先頭トークンは `SELECT`・`WITH`（非再帰 CTE）・`(`（括弧で始まる集合演算）。
`classify_view_body` は通常の読み取り SELECT と同じ
`validate_sql_tokens_with_subquery_ctx`（深さ 0）で構造を確定し、
`check_buffered_body_shape` で形状を絞る。`EXPLAIN`／`SET`／`CREATE` で始まる本文は
`42601`。

| 本文の形 | 検査 |
| -------- | ---- |
| CTE（`WITH`） | 畳み込み後の `Scan`／`Aggregate` に従来の検査。主クエリは従来どおり `subquery_ctx: None`（CTE の主クエリにサブクエリは書けない） |
| 集合演算 | `SetTree` の全枝（`Branch`／`LimitedBranch`／`AggregateBranch`）へ式項目・式述語・UDF 述語の拒否を適用。全体 `LIMIT` は任意（枝は各 `MAX_SEARCH_K` で頭打ち） |
| サブクエリ（`IN`／`EXISTS`／スカラー比較。`NOT`・`OR` の中も） | 内側のトークン列を作成時・参照時の双方で `validate_sql_tokens_with_subquery_ctx` により構造検証し、同じ形状検査を再帰的に適用。形の規則は `sql::subquery::execute_inner_query` と同じ（IN／EXISTS は `Scan`、スカラーは `Scan` か `Aggregate`）。実行は従来どおり参照者の `ctx` で `sql::subquery` が行う |
| 3 テーブル以上の JOIN | 既存の JOIN 経路でそのまま受理される（テストで固定。依存検査は全辺に効く） |

`LIMIT` の無い広域取得本文は、サブクエリ付きであっても従来どおり受理しない
（インライン展開すると他の経路へサブクエリ述語が漏れるため）。

### relation 一覧（SSOT）

`ViewBodyKind::Buffered { stmt, relations }` の `relations` を `classify_view_body` が
1 回だけ計算し、`validate_create_view_tokens`（`base_relation` ＝先頭）・
`catalog::view_body_shape`（存在確認・連鎖拒否・`DROP TABLE` の `2BP01`・
`DROP COLUMN` の保守的拒否の唯一の根拠）・`sql::view::reparse_buffered_body` が共有する。
先頭は主クエリの最初の FROM。CTE は各定義の FROM のうち「その位置から見える CTE 名
でないもの」（参照されない CTE の分も含む。`sql::cte::resolve_relation` の可視範囲と
同一）、サブクエリは内側の relation、集合演算は全枝、JOIN は全辺を重複なく含む。

### 変えないもの

本文の CTE・サブクエリ・集合演算の枝・JOIN の辺から評価後射影形ビューを参照することは
`42601`（Phase 4 でも不変。主 FROM に評価後射影形ビューを取る連鎖だけが受理側へ移った）。
JOIN 本文の辺はテーブルに限る。本文の大きさの上限（64 KiB・`54000`）、`$n` を含む DDL の Parse 拒否、
判定順序（構文 `42601` → `42501` → カタログ）は不変。

## Phase 4（Issue #1411）: 外側の集計・DISTINCT・ウィンドウ・式 ORDER BY と連鎖

対象ビヘイビア: TABLE-18（主対象）・RLS-10 (b)・ERR-1／ERR-2／ERR-4／ERR-6。spec 本文は
転記しない。

### 外側の形（`Statement::BufferedView` の中身の拡張）

`Statement` の variant は増やさず、`ValidatedBufferedView` を `view_name`・`body`・
`outer`（`BufferedOuter`）へ再構成した（フィールドは `pub(crate)`）。`outer` は 2 系統。

| 外側 | 受理する形 | 実行 |
| ---- | ---------- | ---- |
| 行形（`Rows`） | 列射影・宣言的／式 `WHERE`・`ORDER BY`（列キーまたは式キー）・ウィンドウ項目・`LIMIT`／`OFFSET` | `WHERE` → ウィンドウ計算（`WHERE` 通過後の行が母集合）→ `ORDER BY`（安定ソート）→ `OFFSET`／`LIMIT` → 射影 |
| 集計形（`Aggregate`） | `COUNT`／`SUM`／`AVG`／`MIN`／`MAX`（引数は裸の列参照か `*`）・`GROUP BY`・`HAVING`・`ORDER BY`・`SELECT DISTINCT`（脱糖後の集計形）・`LIMIT`／`OFFSET` | `WHERE` → `sql::group_by::GroupedRowAccumulator`（グループ表・予算・`HAVING`・`ORDER BY`・結果列の終端処理はストレージ走査経路と共有） |

第 2 の実行器は作らない。本文の結果列から合成した `TableSchema`（列位置は本文の結果列と
一致。評価できない列は到達不能なプレースホルダ名）に既存の `bind_scan`／`bind_aggregate`
で束縛し、評価済みセルは `cell_scalar` で `ScalarRef` へ写して既存の述語・式・
アキュムレータ・ウィンドウ評価へ流す。`group_by.rs` は終端処理を `finish_groups` へ切り出し
（挙動不変）、`window.rs` はキー抽出を `collect_window_row_values` へ切り出して
`CellWindowEvaluator` と共有する。

- 式 `ORDER BY`: 広域取得と同じ比較器（`compare_order_key`。NULL は昇順で末尾・降順で先頭）。
  キー値は行ごとに評価して所有値へ展開し、`sort_by`（安定）で並べる。式キーとウィンドウ項目の
  併用は構文段で `42601`（広域取得と同じ）。
- 集計の `GROUP BY` なしは 0 行でも 1 行（`COUNT` は 0、他は NULL）、`GROUP BY` ありで 0 行なら
  0 行。グループ数・キー・TEXT 集計状態・`COUNT(DISTINCT)` の予算は広域の集計と同じ
  （超過は `54000`）。ウィンドウの行数・パーティション数・状態予算も既存の定数を共有する。
- 列の公開範囲（P0）: 外側が参照する識別子（`WHERE`・集計引数・`GROUP BY`・`HAVING`／`ORDER BY` の
  式・ウィンドウの `PARTITION BY`／`ORDER BY`／引数・式キー）はすべて `sql::view` の列スコープ検査
  （`check_*_within_view`）を本文の結果列名に対して通す。ビューが公開していない物理キー `id`
  は集計・グループ化・並べ替え・分割のいずれにも使えず `22000`。同名の結果列が複数ある識別子は
  `42702`。`VECTOR`／`ARRAY`／型なし列を集計・並べ替え・分割に使うと `22000`。参照列だけを
  `normalize_cell`（`COUNT` の `u64` を宣言型へ。範囲外は `22003`）の対象にする。ウィンドウ別名を
  `WHERE`／`ORDER BY` で参照する形は広域取得と同じく `42601`。
- RLS-10 (b): 外側の後処理は `PolicyContext` を受け取らず、母集合は参照セッションの `ctx` で
  評価した本文の結果だけ。他テナントの行はグループ・件数・順位・パーティションに現れない
  （他テナントの `Private` 行を増減させても閲覧テナントの応答が変わらないことを結合テストで固定）。

### 連鎖

- 評価後射影形 → 評価後射影形: 本文の FROM が評価後射影形ビューなら、参照時の再検証で本文が
  `Statement::BufferedView` になる（`check_buffered_body_shape` に受理アームを追加。本文として
  持てるのは列射影・宣言的 `WHERE`・`LIMIT`／`OFFSET`、または裸の列引数の集計だけで、式キー・
  ウィンドウ・UDF 述語・サブクエリは `42601`。式述語は Issue #1436 で、組み込み関数だけを
  呼ぶものに限り受理側へ移った）。
- 連鎖本文の式述語（Issue #1436）: 組み込み関数はレジストリより先に解決され同名 UDF は登録できない
  （`42723`）ため、組み込み関数だけの式は参照セッションの UDF レジストリに依存せず意味が一定になる。
  非組み込みの呼び出し（セッション UDF・WASM UDF・未知の名前）は `42601`。判定は
  `udf_call::first_non_builtin_call`（`CHECK` 制約と共有）。構造検証（`StructuralOnlyLookup`）は
  FROM のビューをテーブル扱いにするため連鎖本文を判別できず、トップレベルの `Scan`／`Aggregate` の
  組み込み関数だけの式述語を**保留**して通し（`ViewBodyCheck::Structural`）、
  `catalog::Storage::create_view` が実カタログ（`ViewBodyCheck::Resolved`）で必ず再検証する。
  テーブル（または単純形ビュー経由でテーブル）直下の本文の式述語はこの再検証で `42601`
  （何も永続化されない。拒否の段が構造検証からカタログ段へ移るため、DDL 権限なしは `42501`、
  不在テーブルは `42P01` が先に返る）。サブクエリ内側・集合演算の枝は従来どおり厳格。
  依存検査（`2BP01`）・RLS（本文は参照セッションの `PolicyContext` で評価）は不変。
  単純形の段（`LIMIT` なしの列射影）は式述語を持てず、式述語つきの連鎖本文は `LIMIT` 付きの行形か
  集計形で書く。
  （この制約は Issue #3238 で解除済み。末尾「Issue #3238 追記」参照。）
- 単純形 → 評価後射影形: `resolve_from` が連鎖の各段（単純形）を、下位の本文の上に重ねた行形の
  `BufferedView`（`LIMIT` なし）として内側から畳み込む。各段の列スコープは下位の結果列に対する
  外側の検査（`22000`／`42702`）で担保する。式項目・UDF 述語を持つ段は作成時に `42601`。
- 深さ: `catalog::resolve_reference_depth_in_txn` を DAG の最大深さ（反復・メモ付き。再帰しない）へ
  一般化した。評価後射影形ビューは本文が読む全 relation の最大深さ + 1、単純形は `base_relation`。
  新規ビューの深さが `MAX_VIEW_NESTING_DEPTH`（4）を超える作成は `54000`。参照時の再検証は
  `TableLookup::buffered_depth`（`BufferedBodyLookup` が 1 段ずつ加算）で打ち切り、カタログ破損で
  循環していても無限再帰にならず `54000`。
- 作成時の検証: 本文がいずれかの relation 経由で評価後射影形ビューへ到達する場合、参照時と同じ
  実カタログ照会（`TxnViewLookup`。write txn 内）で `classify_view_body` を通す。CTE・サブクエリ・
  集合演算の枝・JOIN の辺から評価後射影形ビューを参照する本文は従来どおり `42601`
  （作成できても参照時に必ず失敗する定義を作らない）。
- 依存検査は不変: `DROP TABLE`／`DROP VIEW` は `base_relation`・本文の全 relation で判定し
  `2BP01`、`DROP COLUMN` は最下段の評価後射影形ビューが対象テーブルを読む限り保守的に拒否する
  （無関係なテーブルは妨げない）。

### 対象外（Phase 4 時点）

外側の式項目（`SELECT lower(lang) FROM v`）・投影位置のスカラーサブクエリ・外側の UDF 述語／
サブクエリ述語・集計の式引数、CTE・サブクエリ・集合演算の枝・JOIN の辺からの評価後射影形ビュー
参照、JOIN の辺をビューにすること、本文でのウィンドウ関数・式項目・UDF 述語、評価後射影形ビューへの
`EXPLAIN`・cursor `DECLARE`、NoSQL 表層でのビュー指定（`42P01` のまま）。

## 展開方式（検証段階での書き換え）

`sql::allowlist::validate_sql_tokens` の `Statement::Scan` 分岐にある
`lookup.table_exists(&shape.table_name)` を `sql::view::resolve_from` へ
置き換えた。

- `TableLookup` トレイトへ既定実装付きの `view_definition` メソッドを追加した
  （既定 `Ok(None)`）。既存の `TableLookup` 実装（テスト用モック等）は無変更の
  ままコンパイルできる。`catalog::Storage` のみが実データを返す。
- `resolve_from` は連鎖（ビューがビューを参照する）を実テーブルへ到達する
  まで辿ったのち、最も内側から外側へ向けて各段の投影・`WHERE` がその段の
  FROM が指す関係の公開列集合に収まっているかを検証しながら畳み込む。
  `WHERE` 述語は `内側のビュー ++ 外側のビュー ++ クエリ自身` の順で合成し、
  クエリへ最終的に公開される列集合は連鎖全体を積み上げた結果（`SELECT *`
  を挟んでも内側の列制限は失われない。外側ビューが内側ビューの非公開列を
  投影・`WHERE` のいずれで参照しても連鎖のどの段でも一様に拒否する）。
- 畳み込み後の文は通常のテーブル参照に対する `ValidatedScan` と完全に同じ形に
  なり、束縛（`sql::parser`）・実行（`sql::scan`）・RLS 適用（既存の暗黙適用
  経路）はすべて無変更のまま通る。

## RLS-10 (b) の不変条件

保存するビュー定義（`catalog::ViewDef`）は `tenant_id`／`PolicyContext`／
作成者の情報を一切含めない。展開後の文は、参照したセッションの `ctx` を使う
既存の実行経路でしか評価されないため、作成者の可視性が参照者へ引き継がれる
ことは構造的に起こらない（`table18_view.rs::
view_read_applies_referencing_session_rls_not_creator_visibility` で
3 テナント対照検証済み）。

## カタログ（redb）

- 新規テーブル `VIEWS_TABLE`（キー: ビュー名、値: `直接の参照先名 + 正規化
  body SQL` の 2 フィールド blob）。
- **body は検証済み AST を正規化して描画した SQL で保存する**
  （`sql::allowlist::render_view_body`）。「描画 → 再トークン化 →
  `parse_view_body`」が元と等価な AST を復元することを round-trip テスト
  （`sql/view.rs` 内）で固定した。
- 名前空間はテーブルと共有する: `Storage::create_view` は同一 write
  トランザクションで `CATALOG_TABLE`／`VIEWS_TABLE` の両方を確認し、衝突は
  `42P07`。`Storage::create_table` にも `VIEWS_TABLE` の確認を追加した。
- 上限（実装既定値）: ビュー総数 10,000（`MAX_LIST_TABLES` と同じ）、body
  64 KiB、ネスト深さ 4（テーブル自身を深さ 0 とする）。超過は `54000`。
- すべての検査（名前衝突・参照先の存在・ネスト深さ・依存オブジェクト）は
  それぞれの操作の write トランザクション内で行う（TOCTOU 回避）。

## ネスト深さと循環

- 循環は正常な経路からは構造的に作れない: `CREATE VIEW` は参照先の存在を
  作成前に要求するため自己参照は `42P01` になり、何も永続化されない。
  他から参照されているビュー・テーブルの `DROP` は `2BP01` になるため、
  「削除して作り直す」ことで循環を組めない。`ALTER VIEW` は `42601`。
  `CREATE OR REPLACE VIEW` は Issue #1660 で受理し、自己参照・循環は置換時に `42P17` で拒否する
  （末尾の「Issue #1660 追記」参照）。
- それでもカタログ破損に備え、`resolve_from`・深さ計算のいずれも visited
  集合と上限付き反復（ループ。再帰なし）を使う。循環を検出した場合は
  `XX000`（固定文言）、上限超過は `54000`。

## 判定順序（fail-closed）

`DROP TABLE`（Issue #902）と同じ判定順序に揃えた: 構文検証（カタログ非照会）
→ `require_ddl_permission`（`42501`。テーブル・ビューの存在有無を問わず
一律拒否）→ write トランザクション内でのカタログ判定（名前衝突・参照先存在・
深さ・件数上限）→ 保存。

- `CREATE VIEW`: 名前衝突 `42P07` → 参照先不存在 `42P01` → ネスト深さ・
  件数上限 `54000` → 保存。
- `DROP VIEW`: 名前がテーブルなら `42809`、存在しなければ `42P01` →
  依存するビューがあれば `2BP01` → 削除。
- `DROP TABLE <ビュー名>`: `42809`。参照しているビューがあれば `2BP01`。
- **ビューへの書き込み**（`INSERT`／UPSERT／`UPDATE`／`DELETE`／`TRUNCATE`）は、
  Issue #1670〜#1672 で次の 3 分岐に改訂した（TABLE-43。詳細は末尾の
  「Issue #1675 追記」）。
  - 自動更新可能なビューへの `INSERT`（UPSERT・`RETURNING` を含む）／`UPDATE`／`DELETE`
    は基表への同じ文に書き換えて実行する（`INSERT` は #1671、`UPDATE`／`DELETE` は #1672）。
  - 自動更新不可のビューへの `INSERT`／`UPDATE`／`DELETE` は `55000`（#1670。
    `SqlSurfaceError::ViewNotAutoUpdatable`、文種別ごとの固定文言）。
  - `TRUNCATE`・`EXPLAIN` 系・matview・索引名、および Parse 後の並行 DDL でビューが
    現れた競合は、従来どおり `42809`。`EngineCore::parse_tokens` の書き込み分岐が
    `UndefinedTable` を返し、かつその名前がビューとして存在する場合に限り
    `WrongObjectType` へ読み替える（`EngineCore::reclassify_write_to_view_error_for`）。
  - `55000` と `42809` の拒否経路では、副作用（台帳・世代・行）が一切発生しない
    ことをテストで固定した。

## 情報漏えいの抑止

保存済み body の再検証・展開が失敗した場合（カタログ破損・非互換の将来
フォーマット変更）は `XX000` の固定文言（`invalid view definition`）にまとめ、
body のリテラル値・破損理由の詳細をクライアントへ運ばない
（`sql::view::corrupt_view_error`）。列名（`22000 unknown column`）は既存の
束縛エラーと同じ扱い（カタログ情報であり秘匿情報ではない）。

## 対象外・申し送り

- ~~集計形の body、LIMIT／`ORDER BY` 付きの body~~・~~ビューを対象にした集計~~
  は Phase 2（Issue #1192）で対応済み（上記節参照）。ビューを対象にした
  ベクトル検索（`Statement::Select`）は仕様上も対象外。
- Phase 2 の申し送りのうち、外側の `WHERE`／`ORDER BY`、本文での CTE・集合演算・
  サブクエリ、3 テーブル以上の JOIN 本文は Phase 3（Issue #1360）で対応済み。残り:
  外側の集計・`DISTINCT`・ウィンドウ関数・式による `ORDER BY`・評価後射影形の連鎖は
  Phase 4（Issue #1411）で対応済み。残り: 外側の UDF 述語・サブクエリ・式項目・集計の式引数、
  本文でのウィンドウ関数・式項目・UDF 述語、JOIN の辺のビュー、評価後射影形ビューへの
  cursor `DECLARE`／`EXPLAIN`、サブクエリ付き本文を参照するクエリの Describe（サブクエリ付き
  SELECT 自体が Describe 未対応のため `42601`）。
- 許可名の述語呼び出し（`WherePredicate::PredicateCall`。空引数の呼び出し形
  で列参照を持たない）のビュー越し列スコープ検査。なお式項目
  （`SelectItem::Expr`）・式述語（`WherePredicate::Expression`）は
  `sql::view::check_columns_within_view` が式木を再帰的に走査して全列参照を
  検査する（PR #1048 レビュー対応で実装済み）ため対象外ではない。いずれも
  RLS 境界には影響しない——書き換え後の述語は基底テーブルへ委譲される既存の
  束縛・実行経路でそのまま評価されるため、この検査はビューが宣言した列
  スコープ契約のためのものであり安全性の境界ではない。
- ~~更新可能ビュー。~~ Issue #1670〜#1672 で対応済み（末尾「Issue #1675 追記」）。残りの
  `WITH CHECK OPTION` は #1673、RLS・台帳・crash の総合テストは #1674 で扱う。
- `MATERIALIZED VIEW`（TABLE-42）は Issue #1663〜#1667 で実装済み。設計は「Issue #1668 追記」、
  未対応事項も同節の「対象外」に集約した。
- NoSQL 表層の `scan`／`aggregate` op でビューを対象にすると従来どおり
  `42P01`（fail-closed のまま）。NOSQL-13 の DDL op はスコープ外。
- FOREIGN KEY 由来の `2BP01`（#907）。
- `SELECT *` の展開は参照時点で動的に行う（作成時点の列集合で固定する
  PostgreSQL 互換の方式は採らない）。
- 参照時の展開は Parse 時点で確定する（拡張クエリで Parse から Execute までの
  間にビューが削除されても、Parse 時点の定義で実行される。ビュー自体は権限を
  運ばないため権限昇格にはならない）。
- PR #1041（明示トランザクション。SQL-31）とのトランザクション内 DDL 拒否
  ガードの統合はマージ順に依存する申し送り事項。

## Issue #1659 追記: 列別名リスト `CREATE VIEW v (a, b) AS ...`

TABLE-41 (1) のポインタ。TABLE-18 の RLS 契約（参照したセッションの文脈で評価する）は変えない。
兄弟の `OR REPLACE`（互換性検査）は #1660、依存ビューの再検証は #1661 が扱う。

### 構文と構造検証（`sql::allowlist`、カタログは照会しない）

- `CREATE VIEW <name> [(<alias> [, <alias>]*)] AS <body>`。`IF NOT EXISTS` の `42601` が先に判定される
- 空のリスト・末尾カンマ・識別子でない要素は `42601`、件数が `catalog::MAX_COLUMN_COUNT`（256）を
  超えれば `54000`、リスト内の同名は `42701`
- 本文が列名を明示する単純形のとき、別名が列数より多ければ構造段で `42601`
- 判定順序は「構文 → 本文サイズ → DDL 権限（`42501`）→ カタログ判定」を保つ。`*` の本文・評価後射影形の
  本文との長さ突合と最終名の重複検査（`42701`）は権限ゲートの後（`EngineCore::check_create_view_column_aliases`）。
  権限のない主体へ列構成を返さない
- 別名リストが無くても、`CASE` の列名を `ELSE` の式から決めた文は同じ重複検査を通す（Issue #4608。
  [case-coalesce-nullif.md](case-coalesce-nullif.md)「既定の列名」）

### 出力列の規則

- 別名は出力列に先頭から順に名前を付け、短いリストの残りは本文から導いた名前を保つ。長いリストは `42601`
- 単純形の `SELECT *` の出力列は `id` が先頭で、利用者列がスキーマ順に続く（`tenant_id`・`visibility`
  は出さない）。したがって `v (x) AS SELECT * FROM t` の `x` は `id` に当たる。このリポの `*` の意味に
  揃えた規則で、作成時の導出（`sql::view::body_output`）と参照時の適用が同じ関数（`star_columns_of_table`）を
  共有する
- 別名を付けた後の最終的な名前が重複すれば `42701`（別名のないビューの既存挙動は変えない）

### 格納形式（`catalog::ViewDef`）

- `ViewDef` に `column_aliases: Vec<String>` を追加（公開型へのフィールド追加。破壊的変更）。
  別名が空なら従来の v1 と同一のバイト列、非空なら v2（v1 の 2 部分の後に `u32` LE の件数と、
  各別名の `u32` LE 長 + UTF-8）。件数（256）・長さ（63）は構文段・`Storage::create_view_with_column_aliases`・
  decode の 3 か所で bound し、上限検査の前に確保しない。破損は `CorruptSchema`（参照時は固定文言の `XX000`）
- `Storage::create_view` は空の別名で `create_view_with_column_aliases` に委譲する

### 参照時の 2 経路（本文の形で分ける）

- 単純形本文: インライン展開を保つ。`sql::view::resolve_from` の第 2 パスが連鎖の各段の公開名と
  基底表の物理名の対応（`Resolved::View::column_map`）を積み、`sql::view_alias` が列スコープ検査
  **の後に**外側の投影・`WHERE`・`ORDER BY`・集計を物理名へ書き換える。出力名は SQL-42 の
  「別名付き列参照」で公開名に保つ。段の `WHERE` も親の対応で物理名へ書き換えてから合成する。
  書き換えは `check_constraint` の列改名と同じ走査器（`map_predicate_columns`・`map_expr_idents`）を共有し、
  一括適用なので別名の入れ替え（`(lang, body) AS SELECT body, lang`）でも連鎖置換しない
- 評価後射影形本文（集計・`LIMIT` 等）と、評価後射影形ビューの上に重なる別名付きの段: 素通しの
  `Statement::BufferedView` 層（`column_aliases` 付き）を重ね、`sql::view_buffered::plan_outer` が
  外側の束縛より前に本文の結果列を先頭から改名する。Describe と Execute は同じ入口を通るため一致する
- 単純形本文を評価後射影形へ回さない理由: 単純形本文には `LIMIT` がなく、評価後射影形に回すと本文の
  行数上限（`ResultLimits` の既定 10,000 行）で選択的な外側 `WHERE` の対象行が黙って欠ける。
  「別名を付けても返る行は変わらない」ことを回帰テストで固定している

### 公開範囲と fail-closed

- 外側の列は別名（公開名）だけが見え、物理名・`tenant_id`・`visibility` での参照は `42703`。
  別名を `tenant_id` 等にしても、外側は別名の利用者列として束縛される
- 公開名の重複は `42702`、別名が出力列より長くなった（`*` の基底表の列が変わった）場合は `42601`。
  作成時の検査と書き込みの間の TOCTOU は、この参照時の再検査が塞ぐ
- 未対応の位置は `0A000` で拒否する（状態は変えない）: 集合演算の枝（括弧なし）、CTE の本文、ウィンドウ項目、
  投影位置のスカラーサブクエリ、サブクエリ述語、集計式項目・式の `HAVING`・項目名でない列を指す
  集計の `ORDER BY`、疑似列 `id` へ別名で写る列の投影以外での参照（`IdCompare` の意味の取り違え防止）。
  JOIN の辺のビューは従来どおり拒否
- 別名はテナントの可視性に関与しない名前の写像であり、RLS-10 (b) は展開後または本文の実行経路で
  参照したセッションの `PolicyContext` により判定される

### DDL 依存ゲート（保守側）

別名付きビューは `catalog::view_def_shape` で評価後射影形と同じ保守側（`buffered = true`）に分類する。
結果、別名付きビューが読む表への `RENAME COLUMN` は `0A000`、`DROP COLUMN`／`ALTER TYPE` は依存ありとして
拒否される（PostgreSQL は受理するため、精密な追随は後続課題）。連鎖の深さ・到達判定は本文の形のまま。
`RENAME COLUMN` で別のビューの定義を書き換える際は `column_aliases` を保つ。

## Issue #1660 追記: `CREATE OR REPLACE VIEW` の互換性検査

TABLE-41 (2) のポインタ（TABLE-18 の RLS 契約は変えない）。兄弟: 列別名リストは #1659、依存ビューの
再検証と原子的置換・途中失敗時の復旧は #1661。

### 構文と判定順序

- `CREATE OR REPLACE VIEW <name> [(<alias>, ...)] AS <body>`。`OR REPLACE` は VIEW 専用で、`OR` 単独・
  `OR REPLACE TABLE`／`INDEX`／`TYPE` 等と `IF NOT EXISTS` 併用は `42601`（`Parser::parse_create_view`）
- 順序: 構文 → 本文サイズ → DDL 権限（`42501`。互換性の情報を権限のない主体へ返さない）→ 別名の突合
  （`42601`／`42701`）→ 同名が表・索引なら `42809` → 新本文の検証（参照先不存在 `42P01` 等）→
  自己参照・循環 `42P17` → 互換性 `42P16` → 依存ビューあり `0A000` → ネスト深さ `54000` → 置換。
  不在なら通常の `CREATE VIEW` と同じ。明示トランザクション内の `CREATE VIEW`・`DROP VIEW` は Issue #3315 で受理に変わった（`OR REPLACE` は Issue #3554 で、DDL を積む前の Tx に限って受理する。互換性検査〔旧・新の出力列の Describe〕が確定済みカタログしか読めず、DDL を積んだ後は write txn と食い違いうるため、積んだ後は `0A000`〔受け皿 #3533〕。判定順は autocommit と同じ〔循環 `42P17` → 列の互換 `42P16`〕。詳細は [explicit-transaction.md](explicit-transaction.md) の「#3554 の実装記録」）

### 互換性規則（`sql::view_replace::check_replace_compatible`）

- 新定義の出力列が、既存の出力列を同じ名前・同じ型・同じ順で保ち、末尾に列を足すだけのときに限り置換できる
- 列数の減少・位置ごとの名前不一致（改名・順序変更）・型不一致（`VARCHAR(n)` の n 等の typmod も完全一致）は
  `42P16`。静的な型を持たない列（ベクトル式等）は同一性を検証できないため `0A000`（fail-closed）
- 旧定義・新定義の出力列は同一関数 `EngineCore::view_output_columns`（`body_output` ＋ 本文を実行しない
  Describe。別名適用込み）で導出する。`SELECT *` は参照時に動的展開する方針のため、旧ビューの列は
  置換時点の展開結果で比較する（作成時に列を固定する PostgreSQL とは異なる）
- 照合順序（collation）は現行の列メタデータが保持しないため比較対象外

### 原子性と競合

- 置換は単一 write txn の 1 回の insert（`Storage::create_or_replace_view`）。互換性検査に使った旧定義を
  txn 内で現在の定義と突き合わせる compare-and-swap で、不一致は `ViewDefinitionChanged`。SQL 表層は
  検査からやり直し（最大 3 回。超過は `55P03`）、旧定義は変えない
- 新本文の検証は `validate_new_view_body_in_txn` を `create_view` と共有する（第 2 の検証実装を作らない）。
  自己参照・循環の探索は訪問済み集合と `MAX_VIEW_CHAIN_WALK` で打ち切る再帰なしの反復で、読めない場合は
  到達ありとみなす（fail-closed）
- ビューは行ストア・世代を持たないため `bump_table_generation_in_txn` は呼ばない

### 暫定制限（Issue #1661 で解除済み。以下は #1660 時点の記録）

- 置換対象に依存するビューがある場合は `0A000` で拒否し、状態を変えない（依存ビューの再検証と
  途中失敗時の復旧は #1661）
- 検査と commit の間の基底表 DDL による残余 TOCTOU は、依存ビュー不在の制限下では置換対象自身の出力に
  限られる（#1661 で txn 内検査化を検討）
- 公開型の変更: `CatalogError::{ViewDefinitionChanged, ViewReferenceCycle}`・
  `SqlSurfaceError::InvalidViewReplacement`・`ValidatedCreateView::or_replace` を追加（破壊的変更）

## Issue #1661 追記: `OR REPLACE` 時の依存ビュー再検証と原子的置換

TABLE-41 (2)(3) のポインタ（TABLE-18 の RLS 契約は変えない）。#1660 の「暫定制限」（依存ビューがあれば
`0A000`）を解除した。

### 原子性

- 置換は単一 write txn。新定義を未 commit のまま insert し、同じ txn で依存ビュー（推移閉包）を
  再検証してから commit する（redb は同一 txn 内の自身の書き込みを読める）。再検証が失敗すれば txn は
  commit されず破棄され、旧定義がバイト列ごと残る。クラッシュ時は redb の commit 原子性に依存し、追加の
  復旧機構は持たない（`table41_view_or_replace_crash_atomicity.rs` が SIGKILL で確認）
- 閉包は `dependent_views_closure_in_txn`（全定義を `MAX_VIEWS` 上限付きで 1 回走査し、
  `view_def_dependence_on` の逆辺を再帰なしの BFS で辿る。本文を読めないビューは依存ありとみなして拒否）

### 再検証の 2 段（`revalidate_dependent_views_in_txn`）

1. 作成時と同じ `validate_new_view_body_in_txn`（参照先の存在・評価後射影形／別名付きビューへの到達時の
   再検証・ネスト深さ `54000`）
2. 参照時と同じ `sql::view::resolve_from`（単純形の連鎖の列スコープ・別名の公開名重複）

形・列の破綻は `0A000`（`CatalogError::DependentViewsExist`。公開 enum は変えず、文言は固定英文で
置換対象名以外を含めない）。深さ超過は `54000`。カタログ破損・ストレージエラーはそのまま伝播する。

### `SELECT *` と列追加ゲート

- ビューの `*` は参照時に動的展開されるため、`v2 AS SELECT * FROM v1` は v1 に末尾列を足すと v2 の
  出力も末尾が増える（既存列の名前・型・順序は不変のため受理）
- ただし集合演算の枝・部分クエリ・CTE の中で `*` が置換対象へ届くと、列数が変わって参照時に壊れる。
  この壊れ方は上の 2 段では検出できないため、新定義が列を追加する置換（`appends_columns`。
  `EngineCore` が互換検査通過後に算出して渡す）では、閉包内に本文の `SELECT` が 2 個以上のビュー、または
  列別名付きの評価後射影形ビューがあれば保守的に `0A000` で拒否する
- 公開 API `Storage::create_or_replace_view` は互換性検査を行わないため、fail-closed として常に
  `appends_columns = true` で扱う
- 既知の過剰拒否: 明示列だけの集合演算でも、列追加の置換は拒否される

### 判定順序の追加分

… 互換性 `42P16` → txn 内の CAS・指紋照合 → 新本文の検証 → 未 commit の insert → 依存ビューの再検証
（`54000`／`0A000`）→ 列追加ゲート（`0A000`）→ commit。

### TOCTOU

互換性検査（Describe）は core に残す。検査が読んだ relation は #1660 の CAS と指紋が txn 内で照合済みで、
依存ビュー側は本 Issue で txn 内検査になる。検査後に作られた依存ビューも commit 時の閉包に入るため、
新たな窓は生じない。

### 対象外

- 新状態に対して依存ビューを Describe する完全な再検証（列追加ゲートの過剰拒否の解消）
- 照合順序の比較、静的な型を持たない列、ALTER VIEW、TABLE-42（#1663〜#1667 で実装済み。「Issue #1668 追記」参照）／43（#1670〜#1672 で一部実装済み。「Issue #1675 追記」参照。`WITH CHECK OPTION` は #1673）
- prepared statement の列メタデータ（`*` 依存ビューの列増加）

## Issue #1668 追記: MATERIALIZED VIEW（TABLE-42）

親 #1662。実装は #1663（カタログと実体ストア）・#1664（`CREATE`・読み取り）・
Issue #1665（`REFRESH`）・#1666（`REFRESH ... CONCURRENTLY`）・#1667（索引・`DROP`・CASCADE）で
完了している。
本節はそれらの設計判断をまとめた記録で、コードは変更しない。Issue 単位の経緯は
[implementation-status.md](implementation-status.md) の各エントリを参照する。

### 概要と非マテリアライズドビューとの境界（#1663）

- 定義は `VIEWS_TABLE` と分けた専用カタログ表 `materialized_views`
  （`catalog::materialized::MATERIALIZED_VIEWS_TABLE`）に置く。既存のビュー展開が matview を
  「展開できるビュー」と誤認しないため。名前空間は表・ビュー・索引と共有する
  （重複は `42P07`、種別不一致は `42809`）。
- 参照のたびに定義を展開する通常ビューと違い、matview は保存済みの実体を読む。
  `FROM <matview>` は `Resolved::Buffered` の葉（`Statement::MaterializedView`）として、
  評価後射影形ビューの外側処理（WHERE・ORDER BY・射影・集計・LIMIT）に乗る。
- 本文は `CREATE VIEW` と同じ許可形。`OR REPLACE`・`TEMP`・保存パラメータ・ベクトル順位付けは
  `42601`。

### 文脈単位の実体とテナント境界の不変条件（#1663・#1664）

- 実体は `PolicyContext` ごとに redb へ確保する。キー（`ContextKey`）はテナント ID と許可可視性の
  集合の完全一致で、`Public` のみの文脈が `Private` 込みの実体を読む経路を作らない。
- 「全文脈を読む」API は作らない。読み取りは読み手の文脈に完全一致する実体だけを返す。
- 実体が無い文脈（`WITH NO DATA`・実体化対象外）は `55000`。他文脈の有無・件数は観測できない。
- 件数不一致や行ヘッダのテナント不一致は `CorruptSchema` で拒否し、行を 1 件も返さない。
- RLS-10 (b) の暗黙適用は評価時（CREATE／REFRESH の文脈別評価）に既存経路を通る。
  読み取りで再評価はしない。実体は評価済みの行である。

### 実体化対象の文脈（#1664）

- wire-server が起動時に認証構成のテナント集合から `session_policy_context` で導出し、
  `EngineCore::with_materialization_contexts` で 1 回だけ注入する。導出に失敗したら起動エラー。
- Rust API で未設定なら、作成セッションの文脈だけが対象になる。

### 構文と判定順序（fail-closed）

- `CREATE MATERIALIZED VIEW [IF NOT EXISTS] <名前> [(<別名>, ...)] AS <本文> [WITH [NO] DATA]`
  （#1664）: 構文 `42601` → DDL 権限 `42501`（名前解決より先）→ （明示・暗黙トランザクション内は
  Issue #3555 で受理。Tx 内の判定順は、先行する DDL を積んだ Tx では `check_post_ddl_statement` が実行入口より先に `0A000`（同じ Tx で DDL を積んだ後の CREATE）→ 作成先の検査 → 本文の依存検査〔SCHEMA 配下への依存は `42501`〕→
  SCHEMA 配下の名前は `0A000` → 同じ Tx で DDL を積んだ後は `0A000` → 注入された全文脈を実行者が包含しない
  構成は固定の `42501`〔`WITH NO DATA`・`IF NOT EXISTS` を含み、名前の存在判定より前。明示 Tx では writer の取得より前、暗黙 Tx は開始時に writer を取る既存の契約のため競合時は `55P03` が先。#3629〕
  → writer の取得（明示 Tx）→ 作成先の再判定 → 名前の存在確認（writer 取得後の確定済みスナップショットの点引き。既存名は `42P07`、`IF NOT EXISTS` は何も変えずに成功して skip し DDL の印を立てない）。autocommit は分離した実行境界のまま。実行境界の設計記録の 3.1・3.7）→ 列型の確定（型なし・ENUM・ICU 照合の列を読む本文は `0A000`、不正な列名 `42601`、重複 `42701`）
  → 文脈ごとの評価（行数が `--max-result-rows` 超過で `54000`）。
- `REFRESH MATERIALIZED VIEW [CONCURRENTLY] <名前> [WITH [NO] DATA]`（#1665）: 構文 → 明示
  トランザクション内 `0A000`（Issue #3555 の後も `REFRESH` は Tx 内で未受理。受け皿 #3555）→ 未束縛・DDL 権限なしは `42501` → 書き込みゲートの前の認可（下と同じ判定。Issue #4665）→ 書き込みゲート（待機超過 `55P03`）→ 定義のロード
  （無ければ `42P01`、表・ビュー・索引の名前なら `42809`）→ 所有者・`MAINTAIN` の判定（`42501`。DDL 権限の無い主体には
  不在・種別違いも `42501`。Issue #4665）→ `CONCURRENTLY` の前提検査 → 列形状の再検証（`0A000`）→
  照合順序 → 評価の主体（所有者）の決定と所有者の `SELECT` の検査（`42501`）→ 版の更新 → 実行者の文脈の評価と入れ替え → 他文脈の印の打ち直し → commit（1 回）→ commit 後に他文脈の
  実体化ジョブを積む（#3943。`WITH NO DATA` は世代を進めて旧世代の掃除要求を書くだけで commit。#3948）。
- `DROP MATERIALIZED VIEW [IF EXISTS] n1[, n2 ...] [CASCADE|RESTRICT]`（#1667）: `42501` →
  種別不一致 `42809`（`IF EXISTS` でも）／不在 `42P01` → 依存があれば `2BP01`。
- matview への INSERT／UPDATE／DELETE／TRUNCATE／COPY FROM／ALTER は `42809`。
- 成功タグ: `CREATE` は `SELECT <n>` で、`n` は作成者自身の文脈の行数だけ（他文脈の件数は
  合算しない）。`REFRESH`・`DROP` は件数を持たない固定タグ
  （`REFRESH MATERIALIZED VIEW`・`DROP MATERIALIZED VIEW`）。

### 原子性と失敗方針（#1664・#1665）

- CREATE と REFRESH は、書き込みゲートを取った 1 つの write txn を読み取り源と書き込みに兼用する。
  autocommit の CREATE ... WITH DATA は、実行者の文脈の評価・書き込みと定義、他文脈の印だけを同じ txn で行い
  （#3944。他文脈はジョブが評価する。Tx 内の CREATE も #3945 から同じ境界で、他文脈の印は COMMIT の成功後にだけジョブへ積む）、commit は 1 回。
  REFRESH ... WITH DATA は実行者の文脈の評価と入れ替え、版の更新、他文脈の印の打ち直しだけを同じ txn で行う
  （#3943。設計記録 [matview-materialization-boundary.md](matview-materialization-boundary.md) の 3.5）。
- 実行者自身の文脈の評価失敗は返して txn を破棄し、版・旧実体・印と定義を残す。
- 他の文脈の評価は commit 後のジョブが行う。ジョブが失敗した文脈は旧実体を返し続け（旧実体が無い文脈の
  初回は `55000`）、実行者へは一切現れない。成否の差から他テナントの件数を探れないようにするため。
- 「失敗した文脈だけ旧実体を残す」案は、REFRESH では旧実体を消さずにジョブが 1 文脈ずつ入れ替える形で実現した
  （読み手は入れ替え前か後のどちらかだけを見る）。
- 読み手は MVCC スナップショットで旧実体を読み続け、REFRESH にブロックされない。
- `WITH NO DATA` は新しい世代へ進めて `populated=false` にし、旧世代の掃除要求を書く（#3948）。旧実体は掃除ジョブが後から消し、commit の後は全文脈が `55000`。

### 索引（#1667）

- 表と同じ `INDEX_CATALOG_TABLE` に `IndexDef { table: <matview 名> }` として宣言だけを置く。
  `MaterializedViewDef` は不変で `DEF_FORMAT_VERSION` は上げない。物理構造は持たない
  （matview の読み取りは実体全体を外側処理に渡すので、索引の有無で結果は変わらない）。
- 対象はスカラー列のみ。`USING hnsw` は `0A000`、暗黙の `id` 列は無く `42703`、COLLATE 不可型は
  `42804`。索引カタログの読み手は `def.table` で絞り込むため、他表の索引解決には影響しない。
- UNIQUE は文脈ごとに判定する（NULL は distinct、文脈をまたぐ同値は重複にしない）。強制箇所は
  `CREATE UNIQUE INDEX` 時の実行者の文脈の既存実体の走査（#3865。他文脈の行は読まない）と、実体の書き込みプリミティブ
  （`write_entities_in_txn`・`write_context_entity_in_txn`）の 2 つ。
  違反は `23505`（固定文言でテナント・値・件数を含めない）で、書き込みでは txn ごと破棄して
  旧実体を残す。REFRESH は共通プリミティブを通るため索引との整合が自動で満たされる。
- 有効性の記録（#3862。状態の保持は下の #3858）。検査した結果を、同じ write txn の中で文脈ごとに記録する。
  - 記録箇所は 3 つ。(1) `write_context_entity_in_txn`（実体化・REFRESH）で、行・メタを書いた直後に自文脈の状態を置き換える。
    (2) `write_entities_in_txn`（全置換）で、全文脈の書き込み後に各文脈へ記録する。
    (3) `create_matview_index_in_txn` で、実行者の文脈（`ContextKey`）の走査が成功して宣言を保存した後に、実行者の文脈だけで当該索引を有効にする
    （#3865。実行者の実体メタが無ければ何も書かず成功。既存の値が壊れていれば空とみなし、現在の宣言に無い・列が一致しないエントリは捨てる）。
    他文脈の状態には読みも書きもせず、欠落を「無効」と読んで次の実体化・REFRESH が判定する。実行者の文脈が無い呼び出し
    （公開 API の `Storage::create_index`）は走査も記録もせず宣言だけを保存する（全文脈が無効のまま。fail-closed）。
    実行者の文脈は SQL・NoSQL の `CREATE INDEX` の文（autocommit・明示 Tx・一時表経路）から渡す。
    Tx 内の 2 経路（確定済みの matview・同じ Tx で作った matview）は受理のままで、どちらも実行者の文脈だけを走査する（設計記録 6.1 は決定 (a)）。
  - 検査した集合と記録する集合は、同じ 1 回の索引カタログ走査（`matview_unique_index_defs_in_txn`）から導く。
    記録するのは適格な宣言（UNIQUE・スカラー・述語なし・式なし）だけで、強制対象の部分集合なので、有効にする索引はすべて実際に検査済み。
  - 判定できない場合（符号化・decode の失敗、行数・文脈数の上限超過、中断）は記録しない（無効）。有効へ倒す経路は無い。
    実行者以外の文脈の違反・上限超過は実行者の文に現れない（autocommit の CREATE は #3944 から、ジョブ側で判定し、
    失敗した文脈は初回失敗の `55000` で状態も無い）。実行者の文脈の違反は `23505`
    （固定文言）で txn を破棄するので、旧実体と旧状態が残る。
  - 書き込み後に失敗しうるのはストレージエラーだけにする（記録する値は書き込み前に符号化する）。文脈ローカルの失敗に分類される
    論理エラーを書き込み後に返すと、隠した文脈に行が残るため。
  - 行が 0 件・1 件の文脈は重複しようがないので有効にする。宣言は行数によらず 1 回読むため、索引カタログが破損していると
    0 件・1 件の文脈でも `CorruptSchema` になる（従来は 2 件以上の文脈があるときだけ）。カタログはテナントのデータに依存しない
    全体状態なので、成否が他テナントの行数に左右されなくなる。
  - 明示 Tx（`CREATE MATERIALIZED VIEW` と同じ Tx の `CREATE UNIQUE INDEX`）も共有 write txn で記録するので、ROLLBACK・`ROLLBACK TO` で残らない。

### 一意性の有効性の状態（#3858）

- 索引宣言は全文脈で共有し、実体は文脈ごとに持つ。このため「文脈 × UNIQUE 索引」ごとに、一意性を確かめ済みか
  （有効／無効）を永続状態として持つ（#3730 案 A。実行境界との整合は [matview-materialization-boundary.md](matview-materialization-boundary.md) の 8 節）。
  本 Issue は状態の保持・読み書き・消去の部品まで。本番で「有効」を書く経路は #3862 が結線済み（上の「有効性の記録」）で、読む経路は #3864 が結線済み（`REFRESH ... CONCURRENTLY` の適格判定。「REFRESH CONCURRENTLY の方式」）。
- 保存方式: 別表 `matview_unique_validity`（`catalog/materialized/unique_validity.rs`）。キーは実体メタ表と同じ
  （matview 名, 文脈キー）、値は v2 の `[版][世代 u64][件数][索引名・列リスト]*`（#4315）。載せるのは有効なエントリだけで、欠落が無効。
  - 別表を選んだ理由: (1) 実体メタの形式（長さ 9・v1 固定）と、その読み手・既存テストを変えずに済む。
    (2) 印の破損が実体の読み取りを `CorruptSchema` にせず、印だけを無効として隔離できる。
    (3) 型の組が実体メタ表と同じなので、変更ログ・savepoint の差分・バックアップ・レプリカ・整合検査の型の組の一覧がそのまま通る。
    (4) 文脈ごとに 1 キーなので、ある文脈の読み書きは自分のキーへの点 `get`・`insert`・`remove` だけで済む。
  - 不採用: メタ値の拡張。上の 1・2 が崩れ、DROP INDEX が全文脈のメタを書き換えることになる。
  - 代償: メタの消去・索引宣言の削除の各点に、状態の消去を明示的に結線する（下記）。
- 読み取り（`read_unique_validity`。`ReadSource` を取るので write txn からも読める）は二値で fail-closed。有効と読むのは、
  宣言が適格（UNIQUE・スカラー・述語なし・式なし）で、同じ文脈の現行の世代の実体メタがあり、状態が完全に decode でき（件数・長さを確保前に検査）、
  値の世代が現行の世代と一致し、同名エントリの列リストが宣言と完全一致するときだけ（世代 0〔未帰属〕の定義・v1 の値は無効）。表なし・印なし・既存 DB・decode 不能・不一致はすべて無効。`Err` は redb の I/O エラーだけ。
- 書き込みと消去はすべて呼び出し元の write txn の中で行う（commit と世代の bump は呼び出し元）。ROLLBACK・失敗した txn には残らない。
  - 書き込み（`mark_unique_valid_in_txn`）: 索引宣言・UNIQUE・同じ matview・同じ文脈の実体メタの前提を検査し、満たさなければ何も書かない。
  - 消去の結線: `delete_all_meta_with`（CREATE〔populated〕・REFRESH・`WITH NO DATA`・全置換・DROP・連鎖削除・`DROP SCHEMA ... CASCADE`）、
    `write_context_entity_in_txn`（書き換えた文脈の多重防御）、`drop_index_body`（SQL・NoSQL の DROP INDEX が共有。全文脈から当該索引を外す）。
    名前の範囲削除なので、実体メタの無い孤児も消える。整合検査での孤児検出は設けない（孤児は読み取りで無効になり、DROP 系の範囲削除で消える）。
  - 作り直しで古い有効を引き継がない（DROP で消去し、読み取りで列リストを照合する）。
- 各経路の確認: 稼働中バックアップ・変更ログ（PITR）・レプリケーション・savepoint の `ROLLBACK TO`・整合検査は、既存の型の組の一覧で
  通る（変更ログ有効の Storage での commit と整合検査をテストで固定）。論理ダンプは状態を書き出さない（`NOT_SCHEMA_TABLES`。
  他文脈の情報を出さない）。ダンプから復元した DB は状態なしで全文脈が無効になり fail-closed。ダンプ末尾の REFRESH が状態を作り直す（#3862）。
- 世代との結び付き（#4315）: 状態の値に世代を含める。関門（現行の世代のメタの存在）と値の世代の照合の二重で、旧世代の「有効」は新しい世代の
  `ON CONFLICT`・`REFRESH ... CONCURRENTLY` の適格に使われない。世代の更新と同じ txn で消す方式は、`WITH NO DATA` の実行者の txn が
  文脈数に比例するため採らない。キーに世代を含める方式は、同じ表で形式を判別できず世代ごとにキーが溜まるため採らない（理由は実行境界の設計記録 8 節）。
  旧世代の状態は物理的に残ってよく、次に実体を書く経路が上書きする。REFRESH ... WITH DATA（#3943）は他文脈の旧実体と状態を消さず、他文脈の状態は
  ジョブの入れ替えの txn で新しい実体とともに新しい世代で置き換わる（`WITH NO DATA`〔#3948〕も状態を消さず、世代を進める）。
  既存形式（v1）の値は世代を確かめられないので無効と読み、`REFRESH ... CONCURRENTLY` は plain の `REFRESH` が v2 で書き直すまで `55000`（回復手順）。
  テストは `core/matview_unique_validity_generation_tests.rs`（`WITH NO DATA` の後の `WITH DATA`・同名の再作成・掃除の未完了・v1 の値）と
  `catalog/materialized/unique_validity/tests.rs`・`catalog/materialized/tests.rs`。
  更新待ち・更新失敗の文脈（旧実体あり）は旧実体の有効性のまま適格に使い、印は読まない（#4316。実行境界の設計記録 8 節）。
- 残る観測経路: DROP INDEX の掃除は状態を持つ文脈の数（認証構成で決まり、実体の量には依存しない）に比例する。確認点は持たず、走査は文脈数の上限で頭打ちにする。
  実行境界の設計記録 4 節の「索引宣言の削除」と同じ扱いで受容する。
- 観測経路の解消（#3865）: `CREATE UNIQUE INDEX` の走査と記録は実行者の文脈のキー範囲・点アクセスだけで、他テナントの実体の内容・量・破損・文脈数は
  実行者の成否・SQLSTATE・文言・確認点の数に出ない。他文脈は触らず無効（欠落）のままで、その文脈の `SELECT` の結果は変わらない。
  `DROP INDEX` は全文脈から当該索引を外すので、作り直しで他文脈の古い「有効」を引き継がない。
- 3 テナントの越境の固定（#3866）: `table_rls/table42_matview_unique_cross_tenant.rs` が、bob の文脈の重複・量（bob が一意・重複・多数行・注入されない世界）によらず、
  alice の `CREATE UNIQUE INDEX` の成否・SQLSTATE・文言・応答・確認点の数が「bob の実体が無い世界」と一致することを、autocommit と明示 Tx で固定する。
  alice の文脈の重複は固定文言の `23505`（値・テナント名・件数を含まない）。期限と切断は全位置を掃引し、`57014` の出方が実行者の文脈だけで決まることを固定する。
  Tx 内の形は「確定済み matview への `CREATE UNIQUE INDEX`」だけが他テナントの実体と共存する（3 テナント構成の Tx 内の `CREATE MATERIALIZED VIEW` は `42501`。#3629）。
- テスト（#3862）: `catalog/materialized/unique_validity/tests.rs`（0・1 件の文脈・適格な宣言だけの記録・壊れた値と古いエントリの剪定・宣言なしで表を作らない）と
  `core/matview_unique_validity_tests.rs`（alice 有効・bob 無効・carol 無効、`CONCURRENTLY`、実行者の違反 `23505`、`WITH NO DATA`、Tx の COMMIT・ROLLBACK・`ROLLBACK TO`）。
- テスト: `catalog/materialized/unique_validity/tests.rs`（既存 DB 相当・3 文脈の独立・不正な印・txn 破棄・前提違反・DROP INDEX・DROP・CASCADE・実体の書き換え・変更ログ・整合検査）。

### REFRESH CONCURRENTLY の方式（#1666・#3864）

- 判定順: 定義のロード（`42P01`・`42809`）→ 実行者の文脈が未実体化なら `0A000`（`populated` かつ現行世代の実行者のメタが読めること。他文脈は読まない。#4314）→ 適格な UNIQUE 索引なし `55000`（固定文言）
  → 旧実体の消去 → 以降は非 CONCURRENTLY と同一経路。
- 適格の規則（#3864。#3730 案 A）: 素の列だけの UNIQUE 宣言のうち、**実行者の文脈**で一意性の有効性
  （上の「一意性の有効性の状態（#3858）」）が有効なものが 1 件以上あること。判定は
  `concurrent_refresh_eligible_in_txn`（`catalog/materialized.rs`）の 1 関数に集約する。宣言は全文脈で共有されるが
  実体は文脈ごとなので、宣言の有無だけでは実行者の実体が一意とは言えない。
- 読むのは実行者の文脈の状態（キーへの点 `get`）と索引カタログの走査（全体状態でテナントのデータに依存しない）だけ。
  他の文脈の状態・有無・実体量は読まない（読むと成否や所要時間が別の観測経路になる）。無効・印なし・判定不能
  （既存 DB・ダンプ復元後・状態の破損・実体メタなしを含む）は「一意でない」とみなし `55000`（fail-closed）。
  索引カタログの破損は従来どおり `Err`。
- 回復: plain の `REFRESH` を 1 回実行して実行者の文脈が有効になれば `CONCURRENTLY` は通る。失敗は txn ごと破棄し、旧実体・旧状態は残る。
- 前提検査は旧実体の消去より前に行う（消去は全文脈の状態も消すため、後ろだと常に無効を読む）。副次効果として、
  `55000`・`0A000` の経路は文脈数に比例する消去を通らず、他文脈の量が所要時間に出ない。
- 制約: 実行者の文脈が実体化対象に含まれない構成（engine 組み込みで注入集合に実行者の文脈キーが無い場合）では
  実行者の実体が作られないため、`CONCURRENTLY` は常に `0A000`（未実体化。#4314）で plain REFRESH でも回復しない（fail-closed）。
  wire-server はセッションの文脈と実体化対象を同じ導出点から作るので該当しない。
- matview の UNIQUE 宣言を `ON CONFLICT` の裁定など他の一意性判断に読む経路は無い（matview への書き込みは `42809`。
  `ON CONFLICT` の 4 形を `table42_create_materialized_view.rs` で固定）。将来読むなら同じ関数を通す。
- 3 テナントでの固定（#3866。実行者が実体化済みの場合）: carol の `CONCURRENTLY` は alice の索引の直後に `55000`（文言・確認点の数が bob の状態によらず一致）、carol の plain REFRESH の後に通る。
  bob が一意でない世界では、他者の plain REFRESH の後も bob 自身の plain REFRESH（`23505`）の後も、bob の `CONCURRENTLY` は `55000` のまま。
  認証構成から外した文脈の旧実体が残っても、実行者の成否・応答・確認点の数に現れない。他文脈だけが行数の上限を超えても実行者へ現れず、その文脈は旧実体を返し続ける（#3943）。
  文脈数の上限は認証構成だけで決まる（`54000`・固定文言）。`ON CONFLICT` は有効・無効が混在しても 3 テナントとも `42809`。
- 観測経路の解消（#3943）: 適格判定を通った後の REFRESH 本体は実行者の文脈だけを同期で評価し、他文脈の評価と旧実体の削除は実行者の文の中で走らない。
  `refresh_body_does_not_evaluate_other_contexts_in_the_executors_statement` が、注入された他文脈の有無で確認点の通過回数が変わらないことを固定する。
  認証構成から外した文脈の旧実体は REFRESH で消えず、起動時の掃除（#3950。結線済み）が回収する。
- 差分適用は採らず全置換のままにした。理由: (a) MVCC により読み手は CONCURRENTLY の有無に
  よらず元からブロックされない、(b) 行キーが文脈キーと連番の組で、差分適用でも振り直しが要り
  利点が無い、(c) 書き込みプリミティブを二重化するとテナント境界のリスクだけが増える。
- テスト（#3864）: `catalog/materialized/unique_validity/tests.rs`（集約関数の判定）と
  `core/matview_unique_validity_tests.rs`（印なしの `55000` と plain REFRESH での回復、3 文脈で他文脈の状態が違っても実行者の応答が同一）。

### CASCADE と依存（#1667・#1663・#1664）

- `dependency.rs` の `DropTarget::MaterializedView`／`DependentObject::MaterializedView` により、
  表・ビュー・matview の `DROP ... CASCADE` が依存 matview を依存する側から推移的に削除する。
  RESTRICT は `2BP01`。`CascadedObject::MaterializedView` は共有カタログの名前だけを運ぶ。
- DROP は定義・全文脈のメタ・行表・索引宣言の削除と世代 bump を同一 txn で行い、同名の
  再作成で旧実体・旧索引宣言が復活しない。
- #1663 の暫定ガードのうち、参照元の表・ビューの DROP に関する 3 箇所（直接ガード 2 箇所と
  閉包ガード）は #1667 で撤去した（RESTRICT 側の直接検査は残置）。
- 残した暫定ガード（表単位の保守的な判定）: 参照元の表の改名は `2BP01`、`DROP COLUMN` は
  `2BP01`、`ALTER COLUMN TYPE`・`RENAME COLUMN` は `0A000`。

### 上限値

- 定義数・文脈数の列挙は `MAX_LIST_TABLES`（10,000）。
- `MAX_MATVIEW_BASE_RELATIONS` = 64、本文は `MAX_VIEW_BODY_BYTES`（64 KiB）、
  スキーマ blob は 2 MiB、`DEF_FORMAT_VERSION` = 1。
- 文脈ごとの行数上限は `--max-result-rows`。設定がハード上限のときは超過検出のため
  1 つ手前（99,999 行）に丸める。

### PostgreSQL との差異

- 単純形本文の `*` は作成時に展開せず保存する。基表への `ADD COLUMN` で出力列がずれたら
  REFRESH は `0A000` で拒否し旧実体を残す（PostgreSQL は成功する）。
- 明示トランザクション内の CREATE は Issue #3555 で受理する（同じ Tx で DDL を積んだ後と SCHEMA 配下は `0A000`。受け皿は #3533）。REFRESH・DROP は Tx 内では `0A000` のまま（PostgreSQL は許す。受け皿は #3555。詳細は [explicit-transaction.md](explicit-transaction.md) の「#3555 の実装記録」）。
- `CONCURRENTLY` と `WITH NO DATA` の併用は構文段で `42601`。
- 宣言があっても、実行者の文脈で一意性が確かめられていなければ `CONCURRENTLY` は `55000`（PostgreSQL は索引の有無だけで判定する）。
- CONCURRENTLY の重複行は `21000` ではなく `23505`（非 CONCURRENTLY と同結果にする方針）。
- 単一ライタのため、REFRESH 中は基表への書き込みが待たされる。
- NOTICE は送出しない（`IF NOT EXISTS`・`IF EXISTS`）。

### テスト

- `crates/engine/tests/table42_create_materialized_view.rs`・
  `table42_refresh_materialized_view.rs`・`table42_refresh_concurrently_reads.rs`
  （`test-sync-points`）・`table42_matview_index_drop.rs`・`table42_matview_unique_cross_tenant.rs`（3 テナントの越境の通し。#3866）
- `crates/wire-server/tests/wire_create_materialized_view.rs`
- `catalog::materialized::tests`・`sql::matview`・`sql::allowlist` の単体テスト

### 対象外

- ENUM／ENUM 配列列の matview 化。
- JOIN・CTE・部分クエリ・集合演算の枝・EXPLAIN・カーソルからの matview 参照（`42601` のまま）。
- ビューから matview を参照すること。
- NoSQL 表層からの matview 参照・REFRESH（fail-closed のまま）。
- `IF NOT EXISTS`・`DROP` の NoticeResponse。
- 表改名・列 DDL への列単位の追随と、matview→ビュー→表の推移依存。
- matview 索引による読み取りの高速化、`DROP INDEX ... CASCADE`。
- DROP CASCADE のクラッシュ原子性テスト。
- 式索引の取り込み時に、適格判定 `concurrent_refresh_eligible_in_txn` から式を含む宣言を
  除く追随。

## Issue #1675 追記: 更新可能ビュー（TABLE-43）

親 #1669。実装は #1670（判定規則）・#1671（`INSERT`）・#1672（`UPDATE`／`DELETE`）。関連ポインタは
SQL-49・RLS-10 (b)・ERR-6 の `55000`。本節は設計判断の記録でコードは変更しない。Issue ごとの
経緯は [implementation-status.md](implementation-status.md) を参照。`WITH CHECK OPTION`（#1673）は
実装済みで、RLS・台帳・crash の総合テスト（#1674）は「テスト」節にまとめた。

### 自動更新可能性の判定（#1670）

- `sql::view_updatable::view_updatability` は第 2 の分類器を作らず、読み取り経路と同じ
  `sql::view::resolve_from` の結果に乗る。`Resolved::View`（連鎖の全段が単純形）なら更新可能、
  `Resolved::Buffered`（評価後射影形）なら不可。
- 不可の理由（`ViewNotUpdatableReason`）は DISTINCT・GROUP BY・HAVING・集合演算・WITH・
  LIMIT／OFFSET・集計・ウィンドウ・単一の表ではない・下位が不可、を固定の優先順位で決定的に
  分類する。wire 文言には出さない（ビュー名・理由を含めない固定文言）。
- fail-closed: 判定の失敗（破損 `XX000`・深さ超過 `54000`）を「ビューではない」「更新可能」の
  どちらにも倒さず伝播する。

### `INSERT` の書き換え（#1671）

- Parse は構造検証と判定だけを行い（`ParsedSql::ViewInsert`）、書き換え（`sql::view_insert`）は
  Execute／Describe 時に現在のカタログで行う。Parse と Execute の間の `CREATE OR REPLACE VIEW`／
  `DROP VIEW` を取り込むため。
- 公開名に対して列スコープ検査を先に行い（非公開列は `42703`）、その後で物理名へ写す。写す対象は
  列リスト・`ON CONFLICT` の対象列・`DO UPDATE SET` の左辺・`EXCLUDED.<col>`・`RETURNING`。
- 別名で疑似列 `id` へ写る公開名は `0A000`。ビューに現れない基表の列は基表の `DEFAULT`
  （無ければ NULL）。`RETURNING` の列名と Describe はビューの公開名で返す。
- ビューの `WHERE` 述語は `INSERT` に適用しない（検査は #1673）。
- 書き換え後は既存の基表 `INSERT` 経路を通るため、制約・上限・テナント所有・台帳は基表の単位で働く。

### `UPDATE`／`DELETE` の書き換え（#1672）

- `sql::view_dml`（写像器と `RETURNING` の書き換えは `sql::view_insert` と共用）。
- 述語はビュー連鎖の述語（内側の段が先）、利用者の述語の順に AND で合成する。読み取り経路と
  同じ順序で、ビューの外の行は更新も削除もされない。
- 単一行形 `WHERE id = <n>`: ビューが `id` を公開しなければ `42703`、利用者列を公開名 `id` で
  公開していれば `0A000`、ビュー述語が空なら単一行形のまま基表へ、空でなければ述語形へ変換する。
- `PARTITIONED` 修飾は `0A000`。分割実行はチャンクごとに commit するため、指紋照合と再試行の
  意味が定まらないことが理由。
- 影響行数の上限（`--max-dml-affected-rows`）・RLS・`RETURNING` は基表への書き込みと同じに働く。
  Parse 時のパラメータ型推論は、公開列から基表の列型を引く。

### 並行 DDL と TOCTOU（#1671・#1672 共通）

- 書き換えの前に `Storage::view_write_fingerprint` で「ビュー連鎖の定義と終端の基表スキーマ」の
  指紋を取る（`CREATE OR REPLACE VIEW` と同じ `replace_fingerprint`）。`sql::view_write_scope` 経由で
  書き込み txn の冒頭にその指紋を照合する。
- 不一致なら書き込み前に中断し、`EngineCore::run_view_write` が上限つき（8 回）で再試行する。
  上限到達は `55P03`。

### 台帳と冪等再送

- 台帳のキーは基表名のまま。内容ハッシュには、ビュー経由のときだけ `content_hash::for_view_write` で
  ビュー名のドメインを被せる。
- 同じ `operation_id` をビュー経由で再送すると `23505`、同じ値を基表へ直接送ると `22023`。
  ビュー経由でない既存のハッシュは変わらない。
- 台帳エントリはビュー経由の行と同じトランザクションで永続する。再オープン後と SIGKILL 後も
  再送の判定（`23505`／`22023`）が変わらず、失敗した文・ROLLBACK した文は台帳に残らないことを
  #1674 のテストと crash 検査で固定した。

### RLS-10 (b) の不変条件と判定順序

- 書き換えは名前の写像と述語の AND 追加だけで、可視性を緩めない。書き込み対象行の所有テナントは
  書き込みセッションの `PolicyContext` が決め、ビュー作成者の可視性は引き継がない。
- 順序: 構文 → 更新可能性（不可なら `55000`）→ 解決 → `PARTITIONED` の拒否 → 公開名での列スコープ検査
  （`42703`）→ 物理名への写像（`id` 写像は `0A000`）→ 指紋照合と基表 DML 経路。

### PostgreSQL との差異

- ビュー経由の `PARTITIONED` は `0A000`。
- 並行 DDL との競合が上限を超えると `55P03` になりうる。
- `WITH CHECK OPTION`（`LOCAL`／`CASCADED`）は #1673 で対応済み（違反は `44000`）。
- `TRUNCATE <view>` は `42809`。
- 非セッション API（`execute_insert_sql`／`execute_update_sql`／`execute_delete_sql`）と
  NoSQL 表層からのビューへの書き込みは `42P01`。

### テスト

- engine: `tests/table43_view_updatability.rs`・`table43_view_insert.rs`・`table43_view_update_delete.rs`
- wire-server: `tests/wire_view_insert.rs`・`wire_view_update_delete.rs`
- RLS・台帳・crash の総合（#1674）:
  - engine: `tests/table43_view_write_rls_ledger.rs`（単一行形・RETURNING・UPSERT の衝突先・可視性・
    CHECK OPTION 違反応答の同一性・再オープン後の再送・失敗文と ROLLBACK の台帳・`LedgerMode`・
    テナント間の `operation_id`。基表の挙動を推測しない箇所は基表直送との差分オラクル）
  - wire-server: `tests/wire_view_write_tenant.rs`（2 ユーザー・2 テナントの `CommandComplete`・
    ErrorResponse のバイト同一性・再送・NoSQL 表層からの拒否が存在しない表名と同じ応答）
  - crash: `examples/crash_tool_view_write.rs`・`scripts/crash_test_view_write.sh`・
    `make crash-test-view-write`（ci.yml の独立ジョブ。台帳の適用済み接頭辞とモデル再生した行集合の
    一致、明示トランザクションの原子性、テナント B の不変、再起動時の再送。負の対照 `self-check` 付き）
- 単体: `sql::view_updatable`・`sql::view_insert`・`sql::view_dml`・`sql::view_write_scope`、
  `catalog` の `view_write_fingerprint_tracks_chain_definitions`

### 対象外（後続）

- ビュー経由の `PARTITIONED` 分割実行 DML。
- 非セッション API と NoSQL 表層からのビューへの書き込み。
- `TRUNCATE` のビュー対応（`42809` を維持する）。

> Issue #2199 注記: 基表が採番方式の表（暗黙の `id` を持たない）のときの単一行形 `WHERE id = <n>` は、基表の通常の列への述語形へ
> 書き換える（宣言の無い `id` は `42703`）。詳細は [rowid-primary-key-separation.md](rowid-primary-key-separation.md) の §11。

## Issue #3193 追記（INSTEAD OF トリガとの優先順位）

ビューに書き込みテナント自身の `INSTEAD OF` トリガ（該当イベント）があれば、更新可能性の判定より先にトリガへ
振り分ける（自動書き換えより優先。更新可能ビューでも同じ）。自動更新不可（`55000`）の判定は、テナントを
持てる実行段・Describe へ移した。詳細は [trigger-instead-of.md](trigger-instead-of.md)。

## Issue #3237 追記: VIEW 本文 WHERE の受理方針

関連ポインタ: TABLE-18・TABLE-41・TABLE-43・SQL-24・RLS-10 (b)。本節は方針の決定記録であり、
コードは変更しない。実装は #3238（受理の拡張）・#3239（参照時の再検証と `RENAME` 追随）・#3240（エラー文言と
越境試験）が直列で担う。

### 背景

- 単純形（`sql::allowlist::parse_view_body` → `check_view_body_predicates`）が受理する述語は
  `Equality`／`BoolEquality`／`BoolColumn`／`Compare`（列と文字列リテラル）／裸の列の `LIKE`／恒偽に限られる
- 整数・浮動小数との比較（`n > 3`）は `WherePredicate::Expression` として解析されるため拒否される
- `LIMIT` なしの本文は評価後射影形（Buffered）へも落ちない。`check_buffered_body_shape` が
  `limit_implicit` を構文段で拒否する（#1796）
- `LIMIT` 付きでも、最上位の Scan／Aggregate は `ViewBodyCheck::Resolved` で `BodyExprPolicy::Reject` になる

### LIMIT なし本文の扱い

**決定: 単純形（インライン展開）のまま保持し、単純形の許可リストを広げる。Buffered へは回さない。**

1. Buffered は `LIMIT` の省略を構文段で拒否する（#1796）
2. Buffered にすると `ResultLimits` の既定上限で本文が打ち切られ、選択的な外側 `WHERE` の対象行が
   黙って欠ける（「Issue #1659 追記」に記録済み）
3. 更新可能ビュー（TABLE-43）と `WITH CHECK OPTION` は、単純形のインライン展開
   （`Resolved::View` の `view_predicates`／`check_predicates`）が前提で、Buffered 側は自動更新できない

### 受理形・拒否形

| 位置 | 受理 | 拒否（SQLSTATE） | 備考 |
| ---- | ---- | ---------------- | ---- |
| (A) 単純形本文（`LIMIT` なし。`FROM` はテーブルか単純形ビュー）の `WHERE` | 従来: `Equality`／`BoolEquality`／`BoolColumn`／`Compare`／裸の列の `LIKE`・`ILIKE`／恒偽。新規: `InList`／`Between`／`IsNull`／`Not`（構文段で葉まで押し下げた後の形）／非空の `Or`（各分岐を同じ規則で再帰判定）／`Expression` のうち `udf_call::first_non_builtin_call` が `None`（組み込み関数のみ） | 非組み込み呼び出しを含む `Expression`（セッション UDF・WASM UDF・未知の名前）、`PredicateCall`（`visible()` 等）、サブクエリ系（`InSubquery`／`Exists`／`ScalarSubqueryCompare`／`QuantifiedSubqueryCompare`）、`IdCompare`、`CorrelatedExists`、式左辺の `LIKE`／`ILIKE`（`42601`） | 投影の式項目（`Projection::Items`）は従来どおり `42601`。本件の範囲は `WHERE` だけ |
| (B) 単純形の段が Buffered ビューの上に重なる連鎖 | (A) で受理した形は `check_buffered_outer_pred` でも受理される。ただし `ILIKE`（裸の列を含む）は例外で、`check_buffered_outer_pred` が `case_insensitive: true` を `0A000` で拒否する既存契約を維持する（合成スキーマが元列の照合を保持せず、ICU 照合を黙って ASCII 比較へ変えないため。受理には照合伝搬が要るので本件の範囲外） | (A) と同じ。加えて `ILIKE` は `0A000` | 「単純形の段は式述語を持てない」（Issue #1436）を解除する。`check_simple_layer_over_buffered` が作成時に同じ規則で検査し、作れても参照時に必ず失敗する定義を作らない |
| (C) Buffered 本文（`LIMIT`・集計等）の最上位 Scan／Aggregate | `ViewBodyCheck::Resolved` の最上位を `BodyExprPolicy::Reject` から `BuiltinOnly` へ変え、`LIMIT` の有無で受理形が食い違わないようにする | 非組み込み呼び出し等（`42601`） | |
| (D) Buffered 本文の集合演算の枝・サブクエリの内側 | 受理形は拡大しない | 従来どおり `Reject` を維持（`42601`） | fail-closed。Resolved を一律に変えず、サブクエリ内側（`check_body_subquery`）を明示的に `Reject` で検査する、と #3238 へ指示する |
| (E) CTE 本文（#1862） | 現状の判定表のまま | 現状のまま | `check_view_body_predicates` は CTE 本文の解析と共有されるため、判定表を「ビュー本文用」と「CTE 本文用」に分けるか方針を引数で渡す。CTE 側の拡大は対象外 |

### UDF の判定位置

- 定義時: 単純形は `parse_view_body` の述語検査で `first_non_builtin_call` を判定し、Buffered は
  `check_body_pred` の `BuiltinOnly` で判定する。どちらも `42601`
- 参照時: 単純形は `reparse_stored_body` が同じ `parse_view_body` を、Buffered は `reparse_buffered_body` が
  `classify_view_body`（`Resolved`）を通る。どちらも束縛より前に同じ判定が働き、参照セッションの
  UDF レジストリで束縛されることはない
- 参照時の失敗は既存の格納本文再検証の契約に揃え、**本文を含まない固定文言の `XX000`**（`corrupt_view_error`）とする。
  通常の定義経路では到達せず、カタログ破損・公開 API 経由の不正な格納・版の食い違いのときだけ到達する。
  利用者の文の構文誤り（`42601`）と区別する

### Structural の保留の扱い

`ViewBodyCheck::Structural` の保留（#1436）と `catalog::Storage::create_view` の `Resolved` 再検証は維持する。
最上位の扱いは両段とも `BuiltinOnly` で揃うが、連鎖の判別・relation 一覧・深さ検査に実カタログでの再検証が
要るため、再検証は残す。冗長になる部分の整理は対象外とする。

### テナント境界と互換性

- 本文の述語は外側の述語・RLS と AND で合成される。RLS は参照セッションの `PolicyContext` で実行段が独立に
  適用するため、本文の `OR` が可視性を広げることはない（RLS-10 (b)）。`PredicateCall` は拒否のまま
- `WITH CHECK OPTION` の束縛は空の UDF レジストリで行い、`visible()` とサブクエリは `0A000` のまま
- 格納済み本文の分類（Simple／Buffered）は変わらない。`LIMIT` 付き・集計・`JOIN`・CTE・集合演算・サブクエリを含む本文は
  `parse_view_body` の構造段で必ず失敗するため、述語の許可リストを広げても Buffered 格納済みの本文が Simple へ移らない
- 保存形式は `render_view_body` の出力だけで、AST から正規化描画する（未検証文字列を連結しない）。
  `render_where_predicate` は現状 `Expression`／`InList`／`Between`／`IsNull`／`Not` を空文字列で描画するため、
  新しい形を空文字列のまま格納することを禁じ、「描画 → 再トークン化 → `parse_view_body`」の往復を #3238 の受入に含める

### 実装の割り振り

| Issue | 内容 |
| ----- | ---- |
| #3238 | 判定表の拡張と CTE との分離／`Resolved` 最上位の `BuiltinOnly` 化（サブクエリ内側は `Reject` 維持）／`render_where_predicate` の網羅と往復の固定／`check_simple_layer_over_buffered` との整合 |
| #3239 | `reparse_buffered_body`・`rename_column_in_view_body`・`view_alias::rewrite_where` を新しい形に網羅させる／`DROP COLUMN`・`ALTER COLUMN TYPE` の依存検査（式木内の列参照を含む）／再起動後の参照 |
| #3240 | `CatalogError::Invalid` の文言を原因ごとに分ける／他テナント越境の試験 |

### 対象外

- 式左辺の `LIKE`／`ILIKE`: 今回は受理しない。`check_buffered_outer_pred` が拒否するため、連鎖の有無で挙動が分かれることを避ける。対応しない
- 投影の式項目・集計引数の式: 本件は `WHERE` のみ。対応しない
- 集合演算の枝とサブクエリ内側の式述語: fail-closed のため `Reject` を維持。対応しない
- CTE 本文の判定表の拡大: 対応しない（本件の範囲外）
- `JOIN` 本文の `LIMIT` 必須と両辺テーブル限定: #3236 で対象外と明記済み
- `ALTER VIEW`: 従来から対象外
- `Structural`／`Resolved` の冗長な再検証の整理: 対応しない（挙動に影響しない整理のため）

## Issue #3238 追記: VIEW 本文 WHERE の式述語の受理（実装記録）

「Issue #3237 追記」の表 (A)〜(E) を実装した。TABLE-18・TABLE-42・TABLE-43・RLS-10 (b) のポインタ。

- **判定表の分離**: `allowlist.rs` の `BodyPredicateTable { View, CteStrict }`。`parse_view_body` は `View`、
  `parse_cte_select_body`（CTE 本文・FROM の派生表本文）と CTE の集計・tail 経路は `CteStrict`（従来の狭い表を据え置き）。
- **View 表の受理**: `IN`／`BETWEEN`／`IS [NOT] NULL`、`first_non_builtin_call` が空の式述語（数値比較・算術・組み込み関数）、
  `NOT`・非空の `OR`（全分岐の全葉を再帰判定）。`visible()`・式左辺の `LIKE`・サブクエリ系は `OR`／`NOT` の内側でも `42601`。
  `now()`・現在時刻の値関数・`json_*` は非組み込み扱いのまま `42601`。
- **Buffered 本文**: トップレベルの `Scan`／`Aggregate` は `Structural`／`Resolved` とも `BuiltinOnly`。サブクエリ内側
  （`check_body_subquery`）と集合演算の枝は `Reject` を維持。
- **描画と往復ガード**: `render_where_predicate` が `Expression`／`InList`／`Between`／`IsNull`／`Not` を描画する。
  `render_stored_simple_view_body` は保存形を `tokenize_stored_view_body` → `parse_view_body` で再解析し、元 AST
  （ゾーンなし `TIMESTAMPTZ` は UTC 確定形へ正規化）と一致しなければ `42601`（固定文言）で拒否する。
  `CREATE VIEW` と `RENAME COLUMN`・`RENAME TABLE` の再描画が共有する。
- **MATERIALIZED VIEW**: 本文の許可形は `CREATE VIEW` と同じ（Issue #1668 追記）ため、受理範囲も同じく広がる。
- **連鎖**: 単純形の段が Buffered ビューの上に重なる場合は既存の `check_buffered_outer_pred` を使う（変更なし。ILIKE は従来どおり `0A000`）。
- **据え置き**: 作成時の `CatalogError::Invalid` の文言分離・越境試験の網羅は #3240。式述語つきビューの `RENAME COLUMN` 追随・
  参照時の再検証の網羅は #3239 で対応済み（下の「Issue #3239 追記」）。

## Issue #3239 追記: 式述語つきビューの参照時再検証と列改名の追随（実装記録）

TABLE-18・TABLE-38・TABLE-41・TABLE-43・SQL-24・RLS-10 (b) のポインタ。

- **列改名の追随**: `rename_column_in_view_body` は `WHERE` を共有の走査器 `check_constraint::map_predicate_columns`
  （CHECK の列改名・ビュー列別名と同じ。第 2 の走査器は作らない）で書き換える。式述語・`IN`・`BETWEEN`・`IS NULL`・`NOT`・
  `OR` を 1 回の走査で一括写像するため連鎖置換は起きず、関数名は写像されない。事前に網羅的な `match`（`_` なし）で
  View 表の受理形か確かめ、`Projection::Items` と受理外の形は `Err`（fail-closed）。保存時は従来どおり
  `render_stored_simple_view_body` の往復ガードを通し、意味が化ける本文（予約名への改名等）は保存しない。
- **拒否の SQLSTATE**: 追随できない形（評価後射影形・列別名つき・往復不一致・再検証不能）は `0A000`、追随後の本文が
  サイズ上限を超えれば `54000`、参照時の本文の破損は従来どおり固定文言の `XX000`。拒否時は計画確定前のためビュー定義・
  スキーマとも変わらない。表の `RENAME` は表名の写像だけで、式述語つき本文でも追随する。
- **参照時の再検証**: `reparse_stored_body`／`reparse_buffered_body`・`view_alias::rewrite_where` は作成時と同じ経路を通り、
  述語形ごとの分岐を持たない。再オープン後・連鎖・`LIMIT` 付き本文・列別名つきビューの外側からの式述語を結合テストで固定した。
- **依存検査**: `DROP COLUMN` は式・`OR` の枝・`NOT` の内側・`IN`／`BETWEEN`／`IS NULL` だけで参照される列も依存として
  拒否する（`2BP01`）。`ALTER COLUMN TYPE` は `USING` を伴う一般変換だけビュー依存を `0A000` で拒否し、拡大・整数の
  再タグ付けは従来どおり検査しない（ビューは参照時に現スキーマで束縛し直す）。
- **`Not` 再帰の堅牢化**: `check_predicate_columns_within` は `Not(inner)` の内側を常に再帰検査する。構文段は否定を葉まで
  押し下げるため `Not(Expression)`／`Not(Or)` は通常生成されないが、現れても否定越しに非公開列を素通りさせない。
- **対象外**: 評価後射影形・列別名つきビューの `RENAME` 追随（従来どおり `0A000`。#1659 の後続課題）、MATERIALIZED VIEW が
  参照する表の列 `RENAME`（暫定ガードの `0A000`）、`CatalogError::Invalid` の文言分離と越境試験の網羅（#3240）。

## Issue #3240 追記: ビュー定義エラー文言の分離と越境試験

親 #3236。TABLE-18・TABLE-41・TABLE-27・RLS-10 (b)・ERR-6 のポインタ。

- **文言の分離**: catalog の `validate_new_view_body_in_txn` などが返す `CatalogError::Invalid` は、拒否原因ごとの
  `pub(crate) const VIEW_*_MESSAGE`（固定の英語文言）を使う。`sql::ddl::map_create_view_error`（`CREATE OR REPLACE VIEW` も
  委譲）は定数との完全一致で写像し、未知の detail は汎用の固定文言（`42601`）へ丸める。detail・内側エラーの文言・識別子は
  応答へ連結しない。`CatalogError` に variant は足さない（公開 enum の破壊的変更を避ける）。
- **SQLSTATE**: 内側の検査が `0A000`（未対応機能。例: `LIMIT` 付きビューの上の `ILIKE`）を返した場合だけ `0A000`
  （`VIEW_UNSUPPORTED_FEATURE_MESSAGE`）を保つ。深さ超過は従来どおり `54000`。それ以外の定義エラーは `42601`。
  白リスト方式のため、未知の内側エラーは `42601` のままで fail-closed。
- **存在秘匿**: 判定順序は変えない。参照先の存在確認（`TableNotFound`）が形状の判定より先に行われ、他テナントの SCHEMA 配下の
  名前は SQL 層の名前解決で `3F000`／`42P01` になるため、原因別の文言は存在オラクルにならない。
- **試験**: `table27_tenant_boundary.rs` の双子 DB に、他テナント SCHEMA を本文で読むビュー定義（単純形・式述語・`LIMIT`・
  集計・JOIN の辺・`IN (サブクエリ)`・CTE・`UNION` の枝・列別名・`WITH CHECK OPTION`・`CREATE OR REPLACE VIEW`）を追加し、
  SQLSTATE と文言のバイト一致・拒否後の `42P01` を固定した。原因別の文言は `table18_view_body_where_expr.rs`、
  `wire_create_view.rs`（末尾 `;` の単独送信）で固定した。
- **対象外**: 受理範囲の拡大は #3237 の決定どおり行わない。`CREATE TABLE`・`DROP VIEW`・MATERIALIZED VIEW の
  `Invalid` 写像は本件の対象外（MATERIALIZED VIEW の原因別分離は未起票）。

## Issue #3324 追記: LATERAL を含む JOIN 本文（SQL-62 (7)・TABLE-18 のポインタ）

- 受理: 左側を持つ LATERAL 派生表を含む JOIN 本文（CTE 入力はすべて派生表で、利用者 CTE を含まない）。非集計なら `LIMIT` 必須（既存の JOIN 本文の規則）。単一 FROM の派生表／LATERAL・LATERAL を含まない派生表・具体化ビュー・CTAS は従来どおり拒否
- 構造検証（`CREATE VIEW` の構文段）は列を引けず左側の列を解決できないため、固定文言の `0A000`（`lateral_bind::UNRESOLVABLE_LEFT_COLUMNS`）を合図に受理を保留する（`ViewBodyKind::LateralDeferred`。relation 一覧はトークン列から読み取る上位集合。スキーマ修飾の relation 名は固定 `0A000`）。`create_view` が write txn 内の実カタログ（`Resolved`）で再検証して確定する（保留形は `ViewBodyShape` で `buffered`・`join`・`deferred_expr` を立てる保守側）
- 依存: 本文の relation 一覧に、JOIN の実表に加えて LATERAL の内側（CTE 入力の slot）が読む実表・ビューを含める。`DROP TABLE` は内側だけが読む表でも `2BP01`、`OR REPLACE` は再検証（存在しない内側の表は `42P01`、失敗した置換は元のビューを変えない）
- 参照時は同じ分類を再実行し、参照者の `ctx`・同じ `read_txn` で CTE 入力つき JOIN の実行器が評価する（作成者の可視性は引き継がない。RLS-10 (b)）。ビュー経由の `EXPLAIN` は集計・LIMIT・JOIN 本文のビューと同じ `42601`。照合の検査（`check_buffered_view_collations`）は内側の表も含める
- 試験: `sql62_lateral_view.rs`・`rls10_lateral_paths.rs`。設計は [lateral-derived-table.md](lateral-derived-table.md)

## Issue #3799 追記（式つき列のビュー）

- `CREATE VIEW v AS SELECT id + 300 AS id, v FROM src` を評価後射影形として受理する。単純形（インライン展開）は式の列を外側のあらゆる位置へ置換する必要があり、CTE・派生表と共有するため広げない。
- 本文の条件: 組み込み関数だけの式（UDF・サブクエリ・`COLLATE` は `42601`）、ウィンドウなし、`LIMIT` 省略時は `ORDER BY`／`OFFSET` なし（明示 `LIMIT` つきは `ORDER BY`・`OFFSET` を本文で適用して受理）、`SELECT *` との併用なし。`CREATE MATERIALIZED VIEW`・CTAS は従来どおり `42601`。
- `LIMIT` のない本文は参照のたびに結果行数上限で評価し、超えたら `54000`（黙って切り詰めない）。表が上限より大きいと外側の WHERE・LIMIT によらず `54000`。
- 対象外（`intentional:` 注記済み）: 式つき列のビュー経由の書き込み（`55000`）。ビュー経由の更新は #3691。

## Issue #3645 追記: 集計の FILTER 内の表を依存に含める（TABLE-18 のポインタ）

- 原因: 構造検証の `check_body_aggregate` が主表と外側の `WHERE` だけを辿り、集計項目の `FILTER (WHERE ...)` 内の副問い合わせ（`IN`／`EXISTS`／スカラー比較／量化比較）が読む表を relation 一覧（SSOT）に入れていなかった。`DROP TABLE` が `2BP01` で止まらなかった
- 修正: `check_body_aggregate` が `aggregate_filter_relations` で内側の表を一覧の末尾へ足す（先頭は主表のまま）。最上位の集計・集合演算の集計枝・評価後射影形ビュー上の外側集計・スカラー副問い合わせ内の集計のすべてに効く。`FILTER` の副問い合わせの集計がさらに持つ `FILTER` の内側は、依存先に記録しない（記録を増やすと、以前の版の論理ダンプを復元できない形がある）。`WITH HOLD` カーソルの閉包と `LOCK TABLE`（`stored_view_body_relations`）は、記録とは別に本文の全部をたどり、列挙できない形も検出する
- 挙動の変化: `DROP TABLE`／`DROP VIEW` は `FILTER` 内だけで読む表・ビューでも `2BP01`（CASCADE は連鎖削除）。`RENAME`・`DROP COLUMN`・`ALTER TYPE` は評価後射影形ビューが読む表と同じ保守的な拒否。作成時に `FILTER` 内の表が無ければ `42P01`。`OR REPLACE` の循環検査・エクスポートの並び・`DROP SCHEMA` の依存検査にも入る
- 列挙できない `FILTER` 副問い合わせ（派生表・JOIN など）: 作成を拒否せず、集められた分だけを依存とする。実行は常に `42601` で失敗し、表を DROP してもビューがさらに壊れることはない。保存済み本文の導出を `Err`（`Unverifiable`）にすると無関係な DDL や自身の DROP が止まるため避けた。`WITH HOLD` 宣言の `0A000` 拒否は `sql-cursor-with-hold.md` のとおり不変
- 既存ビュー: 依存は保存せず DDL ごとに本文から導出するため、移行なしで効く。修正前に `FILTER` 内の表が DROP 済みの宙づりビューは、`DROP VIEW` と無関係な表の DROP は通り、その基底ビューへの `OR REPLACE` は依存ビューの再検証で `0A000`（fail-closed）になる。作り直すか DROP する
- 試験: `sql3645_view_filter_dependency.rs`

### Issue #3642 追記（ADD COLUMN と依存ビューの束縛）

- 依存ビューの列束縛を壊す、または LATERAL の外側参照の束縛結果を変える `ALTER TABLE ... ADD COLUMN` は、固定文言の `0A000` で拒否する（PostgreSQL は作成時の解決を保持して受理する。未照合）。
- 参照時の LATERAL 本文の曖昧・未知の列は `XX000` ではなく `42702`／`42703`。判定規則と方式の比較は `lateral-derived-table.md`「Issue #3642 追記」。

## Issue #4365 追記: 行値の比較

- VIEW 本文の `WHERE` に行値の比較（`(a, b) < (3, 5)`・行値の `[NOT] IN`）を書ける。`WITH CHECK OPTION` の違反は `44000`。詳細は `docs/design/row-compare-definition-contexts.md`。
