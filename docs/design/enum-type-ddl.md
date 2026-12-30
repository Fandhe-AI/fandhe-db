# ENUM 型 DDL（CREATE TYPE ... AS ENUM／DROP TYPE）の SQL 表層公開

Issue #1194。ポインタ: TABLE-14・SQL-23・ERR-6・TASK-198（spec 本文は転記しない）。

## 背景

名前付き ENUM 型（Issue #890）は `Storage::create_enum_type`／`drop_enum_type` の
Rust API のみで、SQL から型を定義できず、`DROP TYPE` の依存列拒否（`2BP01`）も
SQL から発生しなかった。本 Issue で `sql::ddl` へ結線した。

## 受理する構文

- `CREATE TYPE <name> AS ENUM ('<label>'[, '<label>']*)`
- `DROP TYPE <name>`
- 上記以外（`CREATE TYPE` の `IF NOT EXISTS`・`CASCADE`／`RESTRICT`・複合型・空リスト・
  非文字列リテラルのラベル・`$n`・`ALTER TYPE`）は構造検証で `42601`。スキーマ修飾名は Issue #3288 から名前解決の対象
  （型名位置の `s.mood` は自テナントの SCHEMA 配下の型。[schema-tenant-namespace.md](schema-tenant-namespace.md) の「追記（Issue #3288）」）。
- 型名は識別子形状（`validate_identifier`。Issue #3288 から、解決器が作る内部キー `#<id>.<name>` も受理する `validate_relation_key`）のみ構文検証段で確認し、大文字小文字は区別して保持する。
- ラベル数は push 前に `MAX_ENUM_LABELS`（256）で打ち切り `54000`。ラベルの重複・空・
  長さ・組み込み型名との衝突はカタログ側 `create_enum_type` の検証に一本化し `42601`。

## 判定順序（fail-closed）

1. 構文検証（カタログ非参照）→ `42601`／`54000`
2. DDL 実行権限（`require_ddl_permission`、`--ddl-allowed-users`）→ 型の有無を問わず `42501`
3. 実行本体（単一 write txn 内で存在・依存を判定。TOCTOU なし）

ENUM 型のカタログ API は `PolicyContext` を取らない（public の型は全テナント共有。SCHEMA 配下の型は解決器が自テナントの内部 ID だけを渡す。Issue #3288）。RLS 判定は変更しない。

## エラー写像

| CatalogError | CREATE TYPE | DROP TYPE |
| ------------ | ----------- | --------- |
| `TypeAlreadyExists` | `42710` | - |
| `TypeNotFound` | - | `42704` |
| `DependentObjectsStillExist` | - | `2BP01` |
| `Invalid` | `42601` | `42601` |
| `ViewLimitExceeded`（型数の上限） | `54000` | - |
| `WriteLockTimeout` | `55P03` | `55P03` |
| その他 | `XX000`（固定文言） | `XX000`（固定文言） |

エラー文言は型名のみで、依存テーブル名・ラベル・テナント情報を含めない。

## wire・トランザクション

- `CommandComplete` タグは `CREATE TYPE`／`DROP TYPE`（件数なし）。
- Describe は結果列なし。拡張クエリの `$n` は `42601`。
- 明示・暗黙トランザクション内の `CREATE TYPE`／`DROP TYPE` は共有 write txn に積まれる（Issue #3315。`explicit-transaction.md`「#3315 の実装記録」）。同じ Tx で作った型は、同じ Tx の `CREATE TABLE` の列型（ENUM 配列の要素型を含む）に使える（Issue #3547・SQL-80）。列型の解決と型名エイリアスの衝突判定、および未修飾名の `DROP TYPE` の型名解決は、確定済みカタログではなく共有 write txn から行う（同じ名前を文ごとに別の型へ解決しない）。同じ Tx で `DROP TYPE` した型は、指定名から利用可能な型が解決されなければ `42704`（未修飾名は共有 write txn の状態で `search_path` を探索するため、後順位の SCHEMA に同名の型が残っていれば、そちらに解決されてスキーマ境界をまたぐ依存として `42501` になる）、依存列を作った後の `DROP TYPE` は `2BP01`、`ROLLBACK` では型も表も残らない。他セッションからは確定前の型が見えない（`42704`）。同じ Tx の型は `ALTER TABLE ... ADD COLUMN` の列型にも使える（Issue #3621。列型・型名エイリアスの衝突判定・未修飾名の読み取り源は `CREATE TABLE` と同じ。`ALTER COLUMN TYPE` の型名も Issue #3714 で同じ読み取り元にそろえた）。（Issue #3609 で、同じ Tx の SCHEMA 配下の `CREATE TYPE` と、その型を列型に使う SCHEMA 配下の表の `CREATE TABLE` を受理した。同じ Tx の型を使う ENUM 型つき `ALTER TABLE` は、public 表は依存規則の `42501`、SCHEMA 配下の表は受理または autocommit と同じ結果で、`0A000` は照合の根拠が無い経路だけ。詳細は `explicit-transaction.md`「#3609 の実装記録」。）

## 既知の制限・対象外

- 型名の重複は Issue #1405 で `42710`（`SqlSurfaceError::DuplicateType`）へ是正済み（当初は `42P07`）。
- 型数の上限（全体の `MAX_ENUM_TYPES` と、テナント／`public` ごとの起動時設定。[schema-limits-cli.md](schema-limits-cli.md)）の超過は、件数を含まない固定文言の `54000`（Issue #4551）。
- `ALTER TYPE ... ADD VALUE` の SQL 公開、NoSQL 表層での型 DDL は対象外
  （ENUM 列は `CREATE TABLE` の列定義、または `ALTER TABLE ... ADD COLUMN` で宣言する）。

## 破壊的変更

`SqlOutcome` に `CreateType`／`DropType` variant を追加（網羅 match の追随が必要）。

Issue #4551: 型数の上限の超過の SQLSTATE を `42601` から `54000` へ変更し、`CatalogError` は `Invalid`（件数を含む）から `ViewLimitExceeded` へ変わった。

Issue #1405: 型名重複の SQLSTATE を `42P07` から `42710` へ変更し、`SqlSurfaceError` に `DuplicateType` variant を追加（網羅 match の追随が必要）。
