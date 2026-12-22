# RowDescription 型 OID 写像の拡張（WIRE-13・TASK-200）の設計判断

- ステータス: **Accepted（実装済み）**
- 対応: Issue #895（`feat(wire): RowDescription 型 OID 写像の拡張`。ポインタ:
  `docs/spec/05-tasks.md` TASK-200・`docs/spec/04-behavior/wire-protocol.md`
  WIRE-13）
- 実装: `crates/wire-server/src/result_encoder.rs`（`WireType`・
  `column_wire_type`）
- テスト: `crates/wire-server/src/result_encoder.rs`（単体。`wire_type_*`・
  `column_wire_type_matrix`・`row_description_encodes_new_scalar_types_with_
  builtin_oids`）・`crates/wire-server/src/http/query/response.rs`（単体）・
  `crates/wire-server/tests/wire13_type_oid.rs`（結合。実 wire 経路）

## 背景

`RowDescription`（pg wire）と NoSQL 表層の JSON 応答 `columns[].type`
（NOSQL-11）は `result_encoder::WireType` を単一情報源として型名を共有する。
Phase 2（親 #879）で engine の `ColumnType` に `BOOLEAN`／`REAL`／
`DOUBLE PRECISION`／`DATE`／`TIMESTAMP`／`BYTEA`／`UUID`／`JSON`／`JSONB`／
`NUMERIC`／`ARRAY`／`ENUM` が追加されたが、wire 側は `INTEGER`/`BIGINT`
（`int4`/`int8`）と `NUMERIC`（`numeric`）以外の新型を一律 `text`（OID 25）
で公告していた。このため psql・psycopg・node pg 等のドライバが bool／
float／日付／バイナリ／UUID／JSON 列をネイティブ型へ復元できなかった。

## 型写像表（PostgreSQL 組み込み値）

| `ColumnType` / `ColumnMeta` | `WireType` variant | OID | typlen | 型名 |
| --- | --- | --- | --- | --- |
| `Id` | `Numeric` | 1700 | -1 | `numeric` |
| `Text` | `Text` | 25 | -1 | `text` |
| `Vector(_)`／`Enum(_)`／`Array(<ENUM>)`／`Computed{ty: None}`（ベクトル式など型なしの式列） | `Text` | 25 | -1 | `text` |
| `Array(<要素型>)`（次元数は無関係。Issue #1606・TABLE-35） | `TextArray`／`BoolArray`／`Int4Array`／`Int8Array`／`Float4Array`／`Float8Array`／`DateArray`／`TimestampArray`／`UuidArray`／`NumericArray`／`ByteaArray`／`JsonArray`／`JsonbArray`／`VarcharArray`／`BpcharArray`／`BitArray`／`TimestampTzArray`（Issue #3233）／`IntervalArray`（Issue #3234） | 1009／1000／1007／1016／1021／1022／1182／1115／2951／1231／1001／199／3807／1015／1014／1561／1185／1187 | -1（`VARCHAR(n)[]`・`CHAR(n)[]` は `n + 4`。Issue #3231。`BIT(n)[]` は `n`。Issue #3235。`INTERVAL[]` は -1。Issue #3234） | `_text`／`_bool`／`_int4`／`_int8`／`_float4`／`_float8`／`_date`／`_timestamp`／`_uuid`／`_numeric`／`_bytea`／`_json`／`_jsonb`／`_varchar`／`_bpchar`／`_bit`／`_timestamptz`／`_interval` |
| `Computed{ty: Some(t)}` | `t` の写像と同じ（Issue #1173。下記「集計・式列の型」参照） | — | — | — |
| `SmallInt` | `Int2` | 21 | 2 | `int2`（Issue #1561・TABLE-30） |
| `Integer` | `Int4` | 23 | 4 | `int4` |
| `BigInt` | `Int8` | 20 | 8 | `int8` |
| `Numeric{..}` | `Numeric` | 1700 | -1 | `numeric` |
| `Boolean` | `Bool` | 16 | 1 | `bool` |
| `Real` | `Float4` | 700 | 4 | `float4` |
| `Double` | `Float8` | 701 | 8 | `float8` |
| `Date` | `Date` | 1082 | 4 | `date` |
| `Timestamp` | `Timestamp` | 1114 | 8 | `timestamp` |
| `Time` | `Time` | 1083 | 8 | `time` |
| `TimestampTz` | `TimestampTz` | 1184 | 8 | `timestamptz` |
| `Interval` | `Interval` | 1186 | 16 | `interval` |
| `Oid`（式・結果列専用。Issue #4385） | `Oid` | 26 | 4 | `oid` |
| `Bytea` | `Bytea` | 17 | -1 | `bytea` |
| `Uuid` | `Uuid` | 2950 | 16 | `uuid` |
| `Json` | `Json` | 114 | -1 | `json` |
| `Jsonb` | `Jsonb` | 3802 | -1 | `jsonb` |

variant 名・型名は既存 `Int4`/`Int8` に倣い PostgreSQL の `typname` に揃えた。

## 単一情報源の設計

`WireType::ALL`（全 variant を列挙する固定長配列）を単一の起点とし、
`from_oid`（逆引き。単体テスト専用）は `ALL` を線形走査するだけで、逆引き
専用の第 2 の写像表を持たない。`ALL` は手動保守の配列ではなく、
`wire_type_enum!` マクロ（`result_encoder.rs`）が `WireType` の enum 定義と
同一の variant トークン列から自動生成する。配列サイズ注釈だけで
「`WireType` へ variant を追加すれば `ALL` への追加漏れがコンパイルエラーに
なる」と保証できるわけではない（variant 追加と配列長リテラルの据え置きは
両立してしまうため。PR #1037 codex-review 指摘）ことを踏まえ、マクロによる
単一トークン列からの同時生成でこの構造的な抜け道自体を無くしている。正引き（`oid()`／`typlen()`／`pg_type_name()`）はいずれも
`#[deny(clippy::wildcard_enum_match_arm)]` を付けた網羅 `match` のままとし、
`WireType`／`ColumnMeta` に variant が増えたときの決定漏れをコンパイル
エラーで検出する契約（`docs/design/wire-binary-format.md` から踏襲）を維持
した。

## 据え置き判断（本 Issue の受入基準外）

| 項目 | 判断 | 理由 |
| ---- | ---- | ---- |
| `id` 列 | `numeric`（OID 1700, typlen -1）のまま | engine の行 ID は `u64` 全域（`u64::MAX` を含む）を有効値とし、符号付き 64bit の `int8`（OID 20）ではこれを表現できない（PR #210 レビュー指摘）。受入基準 3（既存の `id` 公告不変）とも整合する |
| `VECTOR(N)`／`ENUM` | `text`（OID 25, typlen -1）のまま（ENUM は Issue #3797 で再確認。受け皿 #3562 の U7）（`ARRAY` は Issue #1606 で配列型 OID へ更新済み。下記「Issue #1606 追記」） | 専用 OID を持たない実装既定値。値そのものはテキスト表現（`[v1,v2,...]`・`{a,b}`・ラベル文字列）のまま変わらない |
| `ColumnMeta::Computed`（式・集計結果） | 本 Issue 時点では `text`（OID 25）のまま。**Issue #1173 で型付き OID へ更新済み**（下記「集計・式列の型」） | 静的な型情報を持たなかったため（当時） |
| バイナリ形式（WIRE-14） | `INTEGER`／`BIGINT`／`REAL`／`DOUBLE PRECISION`／`BOOLEAN`／`BYTEA`／`UUID` は Issue #1172、`TIME` は Issue #1571（0 時起点マイクロ秒の 8 バイト BE）でバイナリ対応（`docs/design/wire-binary-format.md`「Issue #1172 追記」「Issue #1571 追記」参照）。`NUMERIC`／`id` は Issue #2442（結果）・#2443（パラメータ）でバイナリ対応（WIRE-26。実クライアントでの値一致は Issue #2445）。`DATE`／`TIMESTAMP`／`JSON`／`JSONB`／配列／`ENUM`／`VECTOR`／`Computed{ty: None}` は引き続き `supports_binary` / `column_binary_support` が `false`（fail-closed・`0A000`） | 対応拡大は WIRE-14・TASK-218・Issue #1172 で実施済み。float4 の縮小は無損失検査つき |
| typmod | `VARCHAR(n)`／`CHAR(n)` は `n + 4`、他は `-1` | Issue #1565（TABLE-31）。`NUMERIC(p,s)` の typmod 符号化は未採用。長さの異なる TEXT 系を合成する集合演算は左の長さを外して `-1`（過小公告の防止）。`CHAR(n)` は bpchar（OID 1042）で、text／varchar スロットへの宣言 OID 1042 のバイナリ入力は末尾空白の意味差があるため `0A000` のまま |
| REAL のテキスト表現 | 本 Issue 時点では変更しない。**Issue #1173 で PostgreSQL の float4 出力形式へ更新済み**（`0.1` → `0.1`・`1e6` → `1e+06`） | 当時は `Cell::Float(f64::from(f32))` の `to_string()` により `0.1f32` が `0.10000000149011612` になっていた |

## 値表現は不変

本 Issue で変わるのは `RowDescription` の OID・typlen と NoSQL `columns[].type`
の型名のみで、`DataRow` の値・行集合はいずれも一切変更しない（`Cell` から
テキストへの変換関数 `cell_to_text`／`http::query::response::write_cell` は
無変更）。`crates/wire-server/tests/wire13_type_oid.rs` の
`data_row_text_values_are_unchanged_by_new_oid_announcements` がこの契約を
実 wire 経路で固定する。

## psql での観測手段の制約

psql は通常出力に列の型 OID・型名を表示せず、`\gdesc` は `pg_catalog.
format_type` 呼び出しをサーバーへ要求するため本サーバー（`pg_catalog` 非実装）
では使えない。psql から観測できる差分は aligned 出力での数値列の右寄せ
（`bool`／`int4`／`int8`／`float4`／`float8`／`numeric` 等の数値系型として
扱われることに由来）に限られる。ドライバレベルの型 OID 観測（psycopg
`cursor.description[i].type_code`・node pg `result.fields[i].dataTypeID`）
は層 B（3 クライアント統合検証）の対象だが、本 Issue の時点では実装しない
（下記「申し送り」参照）。

## 申し送り

- 新型のバイナリ形式対応拡大 → WIRE-14・TASK-218 の後続として別途追跡
- `id`（`numeric`）・`NUMERIC` のバイナリ対応拡大 → Issue #2442（結果）・#2443（パラメータ）で対応済み（WIRE-26 のポインタ）
- `Computed`（集計・式列）への型情報付与とそれに伴う OID 公告 → Issue #1173 で
  対応済み（下記「集計・式列の型」）
- 層 B（3 クライアントでの型復元）→ **Issue #1176 で実施済み**
  （`three_client_extended_e2e.rs`。ドライバ側のネイティブ型で値を受け取れる
  ことを確認。型 OID の網羅的観測は引き続き層 A の担当）。以下は本 Issue 時点の記録:
  psycopg・node pg の opt-in 型 OID 観測スクリプト拡張・
  `three_client_e2e.rs` への `#[ignore]` テスト追加は未実施。`crates/wire-server/tests/wire13_type_oid.rs`（層 A・実 wire 経路）
  が RowDescription バイト列・値の不変・RLS 境界を機械検証しており、
  `DataRow` のテキスト表現自体が不変（ドライバのパース経路には影響しない）
  ことから、層 B 追加は独立の後続タスクとして扱う

## 集計・式列の型（Issue #1173・WIRE-13／TABLE-13 ポインタ）

engine の `ColumnMeta::Computed` に静的な結果型 `ty: Option<ColumnType>` を追加し
（破壊的変更）、`RowDescription` は `Some(t)` を `Scalar{ty: t}` と同じ OID で公告する。
`None`（ベクトル式など静的型を持たない列）は `text`（OID 25）にフォールバックする。
結果型の対応表は `engine::sql::aggregate::aggregate_result_type` が唯一の情報源。

| 式 | 結果型（OID） |
| -- | ------------- |
| `COUNT(...)` | `BigInt`（20） |
| `SUM(INTEGER／BIGINT)` | `BigInt`（20） |
| `AVG(INTEGER／BIGINT)`・`AVG(id)`・`AVG(REAL)`・`SUM／AVG／MIN／MAX(DOUBLE)`・スカラー式の集計 | `Double`（701） |
| `MIN／MAX(INTEGER)` | `Integer`（23）。`BIGINT` は `BigInt`（20） |
| `SUM／MIN／MAX(REAL)` | `Real`（700）。`SUM(REAL)` は `f64` で累積して `f32` へ丸め、範囲超過は `22003` |
| `SUM／AVG／MIN／MAX(NUMERIC)` | `Numeric`（1700） |
| `SUM／MIN／MAX(id)` | `Numeric`（1700。`ColumnMeta::Id` と同じく u64 全域を表現） |
| `MIN／MAX(DATE／TIMESTAMP／TEXT)` | `Date`（1082）／`Timestamp`（1114）／`Text`（25） |
| `GROUP BY` キー | キー列の型の写像（Issue #1407。`TEXT` は `Text`〔25〕、`INTEGER` は `Integer`〔23〕など。疑似列 `id` は `Numeric`〔1700〕） |
| 式列（スカラー式／比較式／TEXT・DATE・TIMESTAMP 式） | `Double`（701）／`Boolean`（16）／`Text`／`Date`／`Timestamp` |
| 投影位置の `+ - * /`（Issue #1539・SQL-42） | 両オペランドが整数形リテラル／`INTEGER`／`BIGINT` 列／入れ子の整数算術なら `Integer`（23。i32 同士）または `BigInt`（20。混在・i64）、両方 `REAL` 列なら `Real`（700）、それ以外（小数リテラル・`DOUBLE` 列・疑似列 `id`・関数・`CASE` など）は `Double`（701）。整数除算は 0 方向への切り捨て、溢れは `22003`、0 除算は `22012`。TEXT オペランドは `42883`。整数形リテラル単独の投影は `Integer`／`BigInt`。別名なしの列名は `?column?`。`engine::sql::udf_call::expr_result_column_type` が唯一の写像 |
| ベクトル式・`EXPLAIN` の `QUERY PLAN` | 型なし（ベクトル式）は `text`。`QUERY PLAN` は `Text` |
| ウィンドウ関数の結果列（Issue #1344） | 順位関数（`ROW_NUMBER`／`RANK`／`DENSE_RANK`）と `COUNT` は `int8`（20）。`SUM`／`AVG`／`MIN`／`MAX` は集計式と同じ規則（`aggregate_result_type`）で決まる型。実行経路と Describe は `window_result_type` を共有する |

`REAL`（`float4`）列のテキスト値は PostgreSQL の float4 出力形式で出す
（`result_encoder::cell_to_text_for_column`。`docs/design/float-column-types.md` F6）。
`encode_data_row*` は列メタを受け取る（値の整形が列の公告型に依存するため。列数と
セル数が食い違う場合は `EncodeError`）。バイナリ形式は Issue #1407 で `Computed{ty: Some(t)}` が `t` の対応可否に従う
（`ty: None`・非対応型は引き続き `column_binary_support = false`。fail-closed）。

NoSQL（HTTP）表層の `columns[].type` は NOSQL-11 の契約に従い `Computed` を `"text"`
固定のまま据え置く（wire 側との意図的な非対称。計算列の型名化は spec 判断が必要）。

## Issue #1606 追記（配列型 OID の公告）

親 #1601・TABLE-35 (3)(4)・WIRE-13・WIRE-14・WIRE-24 のポインタ。

- **公告**: 配列列と、結果型が確定する配列式（`ARRAY[...]`・スライス・`CAST(.. AS t[])`）は要素型ごとの
  PostgreSQL 配列型 OID を公告する（`WireType` に 13 variant を追加。typlen は -1、typmod は -1）。
  次元数は OID に影響しない（`INTEGER[][]` も 1007）。クライアントから見える OID が 25 から変わるため
  BREAKING（`feat(wire)!`）。NoSQL（HTTP）の `columns[].type` は独自の型名のまま不変。
- **ENUM[]**: `ENUM` のスカラーと同じく text（25）のまま。PostgreSQL では型ごとに動的な OID になり、
  組み込みの OID が無いため。PostgreSQL との差分として据え置く。
- **Parse の宣言 OID**: `WireType::from_oid` は配列 OID も引けるが、`declared_param_type()` を
  `Option` 化して配列は `None` とし、宣言された配列 OID は従来どおり `0A000`（WIRE-24）。
  ParameterDescription は配列列のスロットで配列 OID を返す（テキスト形式のパラメータ受理は不変）。
- **バイナリ**: 配列は `supports_binary = false`（TABLE-35 (4)・WIRE-14）。結果形式 1 は `0A000` で接続は維持。
- **制約**: `column_type_for_expr_type` が型を返さない配列式（CASE などで配列を返すもの）は
  `Computed{ty: None}` のままで text（25）にフォールバックする。`numeric(p,s)[]` の typmod も `-1`。

## Issue #3797 追記（ENUM 列の型 OID を据え置く判断）

親 #3533・SQL-80・WIRE-13 のポインタ。PG17 は ENUM 列に型固有の動的 OID を返し、本実装は `25`（text）・typlen -1 を返す。

### 再現（結論: 照合の形の未対応でも Tx 固有でもない）

| 形 | 文 | 行・タグ | 結果列の OID |
| -- | -- | -------- | ------------ |
| autocommit（`public` の ENUM・ENUM[]） | 受理 | PG17 と一致 | `25`・-1 |
| Tx 内（DDL 済み・COMMIT 後・SAVEPOINT 経由） | 受理 | 同 | `25`・-1 |
| 確定済み SCHEMA の型を Tx 内で作る（照合の出典の形） | 受理 | 同 | `25`・-1 |
| 拡張クエリ（Describe S・Describe P） | 受理 | 同 | `25`・-1 |

`column_wire_type` が ENUM を静的に text へ写すため、経路による差は無い。

### 判断

据え置く（受理しない）。ENUM・ENUM[] とも `25`、値のテキスト表現とバイナリ形式の `0A000` は不変。

- 型固有の OID を公告するか否か（`system-catalog-tenant-boundary.md` §7 O2）は #3562 の U7 で決める。ここでは先取りしない
- OID 台帳（同 ADR の I1、要件 R1〜R4）が未実装。`public` の ENUM は全テナント共有の定義で、場当たりの払い出しは他テナントの DDL 履歴を OID の欠番として漏らす
- `pg_catalog` は未提供のため、組み込みでない OID を公告すると未知の OID を `pg_type` で引くクライアントが ENUM 列を読めなくなりうる

PG17 との差は意図的ではなく判断待ち。受け皿は #3562。U7 で公告すると決まった後に、別 Issue で BREAKING（`feat(wire)!`）として変える。そのとき固定テストの `tracked: #3562` を外し新しい挙動へ更新する。

固定テスト: `crates/wire-server/tests/wire_proto/sql3797_enum_result_oid.rs`。

## Issue #4385 追記（`oid` の型 OID）

- `oid` は式・結果列の型で、表の列としては持たない。`ColumnType::Oid` は `WireType::Oid`（OID 26・typlen 4・typmod -1）へ写り、`DataRow` の text は符号なし 10 進
- 結果のバイナリ形式（`oidsend`）と、Parse での OID 26 の宣言（`oidrecv`・宣言型なし）は `0A000`（fail-closed）。受け皿は #3562（P3）。固定テストは `tracked: #3562` つき
- HTTP 面の `columns[].type` は `oid`、セルは JSON number（符号なし 32 ビットは安全整数に収まる）
- 固定テスト: `crates/wire-server/tests/wire_proto/wire_oid_type.rs`。PG17 との照合は `scripts/pg17_compare/oid_type/describe.scn`（一致）

## Issue #4386 追記（`regtype`・`regproc`・`regnamespace` の型 OID）

- 型 OID は 2206・24・4089、typlen 4、typmod -1。text は解決後の名前、HTTP 面の `columns[].type` は型名・セルは JSON 文字列。
- 結果のバイナリ形式と Parse での宣言 OID は `0A000`（受け皿 #3562）。Describe は型だけを公告し、カタログを読まない。
- 組み込み型の情報源は `engine::builtin_catalog` の 1 つで、`WireType` との双方向一致を単体テストで固定した。
- 固定テスト: `crates/wire-server/tests/wire_proto/wire_reg_types.rs`
