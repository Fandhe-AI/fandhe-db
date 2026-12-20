# ALTER TABLE の ADD COLUMN IF NOT EXISTS と複数アクション

対象ビヘイビア（ポインタのみ）: TABLE-36（`ADD COLUMN IF NOT EXISTS`）、TABLE-39 (5)（複数アクションの原子性）。
関連: TABLE-38 (6)（RENAME との混在）。いずれも `docs/spec/04-behavior/data-model.md`。実装 Issue は #1633。

## 決定事項

| 項目 | 決定 |
| ---- | ---- |
| `IF NOT EXISTS` の位置 | `ADD COLUMN` の直後（`ADD COLUMN IF NOT EXISTS <列> <型>`）。`COLUMN` 省略形は未対応のまま |
| skip 判定 | 実行段で、書き込み前のスキーマに同名の生存列があれば成功扱い。型解決（ENUM 未登録 `42601`・VECTOR `0A000`）と DEFAULT の束縛より前に判定する。墓標（DROP 済み列）は名前空間に入らないので追加へ進む |
| skip 時の副作用 | なし（commit しない。カタログ・行・台帳・表の世代とも不変）。NoticeResponse は送らない（wire-server に Notice の送出基盤が無い。#1613・#1614 と同じ） |
| 不変にする拒否 | 予約列名（`42601`。`id` は #3800 以降、従来方式・移行済みの表に対し実行段）・表の不在（`42P01`／`42809`）・DDL 権限（`42501`）は `IF NOT EXISTS` でも緩めない。構造検証はカタログを参照しないため存在オラクルにならない |
| 複数アクションの構文 | `ALTER TABLE <表> <アクション>, <アクション>, ...`。1 個なら従来の単一 variant、2 個以上なら `ValidatedAlterTable::Multiple` |
| 複数に含められる種別 | 列単位のカタログ操作のみ: ADD COLUMN（`IF NOT EXISTS` 可）・DROP COLUMN・DROP EXPRESSION・SET／DROP DEFAULT・SET／DROP NOT NULL・ALTER COLUMN TYPE（Issue #4370。下記） |
| 含められない種別 | RENAME は `42601`。ADD UNIQUE／CHECK／FOREIGN KEY／PRIMARY KEY・DROP CONSTRAINT は `0A000`（固定文言）。いずれも構文段で判定 |
| アクション数上限 | `MAX_ALTER_TABLE_ACTIONS`（= `MAX_COLUMN_COUNT`）。超過は確保前に `54000` |
| 原子性 | `Storage::alter_table_in_single_txn` の単一 write txn。途中の失敗は txn を破棄し何も適用しない。世代 bump は commit 直前に 1 回だけ。全アクションが no-op なら commit しない |
| 適用順 | PostgreSQL の `AlterTablePass` に倣う pass 順（DROP COLUMN・DROP EXPRESSION → ALTER COLUMN TYPE → ADD COLUMN → 列属性変更）。列属性変更（SET/DROP NOT NULL・SET/DROP DEFAULT）は同一 pass で記述順に適用する。応答の `actions` は記述順 |
| エラー写像 | 各アクションは単一アクション経路と同じ `map_*` で SQLSTATE を写す |

## 実装上の要点

- `Storage::alter_table_*` は各自でゲート付き write txn を開く。同一スレッドがゲートを再取得すると `55P03` になるため、
  対象 5 操作の本体を `*_in_txn`（begin・世代 bump・commit を含まない）へ切り出し、単独 wrapper と複数アクション経路が共有する。
  wrapper の挙動（検査順序・エラー・冪等 no-op は commit しない）は変えない。
- `*_in_txn` が返す `AlterApply::{Applied, Unchanged}` で「カタログを変えたか」を伝える。
- 前のアクションの結果を見る必要があるため、スキーマ参照は `get_table_schema_in_txn`（write txn 内）で行う。
- 同じ列への複数アクション: 重複 ADD は 2 個目で `42701`、重複 DROP は `42703`、DROP と ADD の同名は DROP が先に適用され新しい列で置き換わる（旧値は復活しない）。
  `ADD COLUMN x, SET NOT NULL x`（DEFAULT なし）で既存行がある場合の `23502` は 2 文に分けた場合と同じ挙動で、新たな存在オラクルではない。

## スコープ外

- 複数アクションへの ADD／DROP CONSTRAINT・ADD PRIMARY KEY の参加（`0A000` のまま。対応しない: #3534・#3533 の範囲外）
- `ADD` の `COLUMN` 省略形、`ALTER TABLE IF EXISTS`、`DROP COLUMN IF EXISTS`、`DROP CONSTRAINT IF EXISTS`
- NoSQL 表層 `alter_table` の if_not_exists・複数アクション
- TABLE-36 (2) の NoticeResponse

## ALTER COLUMN TYPE を含む複数アクション（Issue #4370）

対象ビヘイビア（ポインタ）: TABLE-39 (5)・TABLE-40・TABLE-19・SQL-80。autocommit と明示 Tx の両方で、1 つの write txn により原子的に適用する。
実装の本体は単独形と同じ `*_in_txn`（第 2 の実装は作らない）。照合は `scripts/pg17_compare/alter_table_multi_type/forms.scn`（`postgres:17.11`）。

PostgreSQL 17 は準備（列の存在確認・USING の束縛）を元の表に対して行い、行の書き換えを 1 回にまとめる。本実装は pass 順の逐次適用なので、
値と SQLSTATE が一致する形だけを受理し、残りは固定文言の `0A000` にする。

| 形 | PG17 | 本実装 |
| -- | ---- | ------ |
| TYPE と ADD／DROP COLUMN・別列への TYPE の複数・自列だけを読む USING・ADD する生成列が新しい型の列を読む・COLLATE・キー列の TYPE | 受理 | 受理（値・列型が一致） |
| 同じ列への TYPE の重複 | `0A000` | `0A000`（構文段。intentional） |
| USING が同じ文の別の TYPE 対象列・DROP 対象列を読む | 受理（元の表で評価） | `0A000`（構文段。DROP の連鎖削除の分は実行段。tracked: #3534） |
| 2 本以上の TYPE 対象列を同時に参照する CHECK を持つ表 | 受理（最終状態を検証） | `0A000`（実行段・txn 破棄。型変更が列ごとに再検証するため途中状態で `23514` になるのを避ける。tracked: #3534） |
| ADD した列への TYPE・USING が ADD した列を読む・DROP した列への TYPE（記述順は問わない） | `42703` | `42703` |
| `DROP DEFAULT`・`DROP NOT NULL` と同じ列の TYPE | DROP が先に効く | 対象列への両者を DROP pass へ前倒し（TYPE を含まない文の順は不変） |
| `SET DEFAULT`・`SET NOT NULL` と同じ列の TYPE | TYPE の後に効く | 属性 pass のまま（`SET NOT NULL` と `USING NULL` は `23502`） |
| DROP COLUMN／DROP EXPRESSION と生成列の元の列の TYPE | 受理 | 受理 |
| 途中の TYPE の失敗（`22001`） | 何も残らない（SEQUENCE・列も） | 同じ |

pass 順は DROP COLUMN・DROP EXPRESSION（と前倒しの DROP DEFAULT・DROP NOT NULL）→ TYPE → ADD COLUMN → 属性。
SCHEMA 配下の表への Tx 内の複数アクションへは TYPE を広げない（`0A000`。受け皿 #3533）。autocommit は受理する。
