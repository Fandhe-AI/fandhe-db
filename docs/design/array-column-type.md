# ARRAY 列型（複合型のうち配列部分）（Issue #888）

- ステータス: Accepted（実装済み）
- 対象ビヘイビア（ポインタ表記のみ。spec 本文は転記しない）: TABLE-1, TABLE-6,
  TABLE-7, TABLE-14・TASK-198・WIRE-13・ERR-1・ERR-2・ERR-4

## 背景・目的

`VECTOR(N)` は固定次元の f32 配列専用で、検索カーネル・ANN・hybrid の入力に
なる。可変長の同型配列（タグ列など）を一般の列として保持・往復させる型が
無かった。本 Issue では複合型のうち配列部分（TABLE-14 の `<スカラー型>[]`）を
追加する。

着手時点（origin/main）では要素型候補のうち TEXT・BOOLEAN のみがマージ済み
だったため、要素型は `ArrayElemType`（`Text`／`Bool` の 2 値）に限定した。
数値・日時要素型は兄弟実装のマージ後に追加できるよう `from_catalog_tag`
一箇所へ判定を集約してある。

## 設計判断

### D-A1: 型表現

- `catalog::ColumnType::Array(ArrayType)` を追加。`ColumnType` は非
  `non_exhaustive`・ワイルドカード腕禁止のまま維持し、コンパイラに全
  ディスパッチ地点を列挙させる（`column-type-extension.md` D1 を踏襲）。
- `ArrayType` は `Copy` 構造体・フィールド private。生成は
  `ArrayType::new(elem, max_len) -> Result`（範囲 `1..=MAX_ARRAY_ELEMENTS`
  ＝ 1,024。本リポの実装既定値）。アクセサー `elem()`／`max_len()`。
- `ArrayElemType` は `VECTOR`・`ARRAY`（入れ子・多次元）を構造的に除外する
  （`Text`／`Bool` の 2 値のみ）。1 次元・可変長（0〜`max_len` 要素）限定で
  多次元配列・固定長配列は非対応（固定長数値配列は `VECTOR(N)` の責務）。
- 宣言経路: SQL `CREATE TABLE` 構文（SQL-23・#899）は未実装のため、宣言は
  Rust API（`Catalog::create_table`／`ColumnDef::new(.., ColumnType::Array(..),
  nullable)`）経由のみ（BOOLEAN と同じ扱い）。

### D-A2: カタログ v2 の文法

- 型タグは `"array"`、`param` は `"<elem_tag>,<max_len>"`（例: `text,64`）。
  `validate_catalog_param` の許容文字 `[A-Za-z0-9_,]` に収まる。
- `from_catalog_fields` の検証: カンマ区切りがちょうど 2 要素、elem_tag が
  配列要素として許される型（`vector`／`array`／パラメータつき型を拒否）、
  max_len が 10 進正準形（先頭ゼロ等を `s != n.to_string()` で拒否）、
  max_len が `1..=1024` の範囲。違反はすべて `CatalogError::Invalid`。
- TEXT/VECTOR/BOOLEAN の列行バイト列・v2 ヘッダは不変（golden テストで固定）。

### D-A3: 行バイト表現（スカラーペイロード内）

presence(1) → flags(1・`0x00` 固定。NULL 要素ビットマップ等の将来予約) →
要素数(`u32 LE`) → ペイロード長(`u32 LE`) → 要素列。

- TEXT 要素: `u32 LE` 長 + UTF-8 本文
- BOOL 要素: 1 バイト（`0x00`/`0x01`）

decode の検証順序: 要素数 ≤ `min(スキーマ max_len, MAX_ARRAY_ELEMENTS)` →
ペイロード長 ≤ 残りバッファ長かつ ≤ `MAX_ARRAY_PAYLOAD_LEN`（`MAX_TEXT_FIELD_LEN`
と同値）→ 要素列を構造・UTF-8 検証しながら読む（`row_codec::decode_array_elements`
／`parse_array_frame`。未参照列でも常に全検証。Issue #350／PR #369 と同方針）。

フレーム長計算は `row_codec::scalar_array_entry_len` に集約し、
`encode_scalar_columns`・`merge_encode_scalar_columns`・
`tenant::validate_set_assignments`（UPDATE SET の事前検証）が共有する
（事前検証と実エンコードの乖離によるテナント境界漏えいを防ぐ。既存 TEXT の
`scalar_text_entry_len` と同じ理由）。

### D-A4: 値型・借用型・結果セル

- `row_codec::Value::Array(ArrayValue)`（`ArrayValue::Text(Vec<String>)`／
  `Bool(Vec<bool>)`）。
- `row_codec::ScalarRef::Array(ArrayRef<'a>)`。`ArrayRef` は `Copy`・走査時に
  構造・UTF-8 を検証済みの借用（`bytes` は要素列のみ）を保持し、
  `to_value()` で複製する。`as_text()`／`as_bool()` は `Array` に対し常に
  `None`（fail-closed。TEXT 前提の消費側へ届かない）。
- `sql::exec::Cell::Array(ArrayValue)`。
  - wire（`result_encoder.rs`）: `RowDescription` の OID は既存の text（25）の
    まま変更しない（WIRE-13）。値は PostgreSQL 配列テキスト形式
    （`{a,b}`。空配列は `{}`、BOOL 要素は `t`/`f`）で描画する。TEXT 要素の
    うち空文字列・`,{}"\`／空白を含むもの・大小無視で `NULL` に一致する
    ものは `"..."` で囲み `"`／`\` をバックスラッシュでエスケープする。
  - NoSQL 応答（`http/query/response.rs`）: ネイティブ JSON 配列で描画する。
  - 投影時の確保は既存の `MAX_CANDIDATE_SCALAR_BYTES`／
    `try_alloc_text_for_budget` 系の予算に要素本文を計上する
    （`try_alloc_array_for_budget`／`try_clone_array_for_budget`）。

### D-A5: SQL リテラル（INSERT／UPDATE SET／UPSERT）

字句解析器は変更せず、VECTOR と同じく文字列リテラル `'{...}'` を束縛時に
`sql::parser::parse_array_literal(literal, array_ty)` で解釈する。

1. リテラルのバイト長 ≤ `MAX_ARRAY_LITERAL_BYTES`（4 MiB。`MAX_TEXT_FIELD_LEN`
   と同値の実装既定値）を先に確認（超過は `54000`）。
2. `{`〜`}` で囲まれていることを確認。
3. 1 パスの状態機械で要素を切り出す（引用・バックスラッシュエスケープ・
   引用なし要素の前後空白除去に対応）。要素数が `max_len` を超えた時点で
   打ち切り `54000`。リテラル自体のバイト長上限（1）が総確保量の上限を
   兼ねるため、累計エンコード長の追加チェックは不要（要素は元リテラルの
   部分文字列であり、確保量がリテラル長を超えない）。
4. 要素型ごとに変換（BOOL は `t|f|true|false` を大小無視で受理）。

形式違反（入れ子の `{`、閉じていない引用、末尾カンマ、BOOL の不正語）は
当初は `22000` へ統一していたが、Issue #1187 で形式違反は `22P02` へ変更した（NULL 要素は機能未対応のため `22000` のまま）。

NULL 要素（D-A6）: 引用なしの `NULL`（大小無視）は `22000` で拒否。引用つき
`"NULL"` は TEXT 要素の文字列 `NULL` として往復する。

`(ColumnType::Array(t), InsertLiteral::String(s))` を上記で束縛する
（`Number`/`Bool` リテラルは型不一致として拒否）。対象は
`sql::parser::bind_insert`／`bind_set_assignments`（UPDATE SET・SQL-17/19 共有）／
`bind_upsert_assignments`（`ON CONFLICT ... DO UPDATE SET`）の 3 箇所。
ファイル形 INSERT（`bind_file_insert`）は BOOLEAN と同じく対象外として拒否。

### D-A6: NULL 要素

（Issue #1193 で置き換え済み。NULL 要素を受理する。末尾の「Issue #1193 追記」参照）
NULL 要素は受理しない。理由: (1) 等価述語（対象外だが将来追加時）の三値論理を
避ける、(2) エンコードを単純にできる、(3) flags バイトを予約済みのため
将来フォーマット版を上げずに緩和できる。列そのものの NULL（presence
`0x00`）と空配列 `{}` は区別して往復する。

### D-A7: VECTOR・検索経路との境界

`TableSchema::vector_dim()`／`sql::parser::vector_column`／`text_column_index`
はいずれも Array を非該当として除外する。hybrid 本文列規則（TEXT 限定）・
`sql::using_plan::body_column_index` も同様に拒否側へ倒す。
`sql::scalar_index::ScalarIndex` は Array 列を索引化しない
（`per_column.push(None)`）。`sql::scalar_plan`・アリーナ・HNSW・疎索引・
GPU 経路は Array 列を一切読まない（masked 走査で不要列として飛ばすのみ）。

`tests/composite_types.rs::vector_search_is_bit_identical_with_and_without_array_column`
で、Array 列を持つテーブルと持たないテーブルの KNN 結果（id・score のビット
一致）が完全に一致することを固定した。

### D-A8: 述語・集計・その他の表層

- （Issue #1193 で置き換え済み。等価・`IN`・`IS [NOT] NULL` は受理する。末尾の「Issue #1193 追記」参照）
  WHERE で Array 列を参照した場合（等価・`IS NULL` を含む）は既存の型不一致
  エラーで fail-closed に拒否（対象外・申し送り）。要素・パス演算子
  （`tags[1]`・`@>`・`->`）は字句解析の時点で `42601`。
- 集計: `COUNT(<Array 列>)`（非 NULL 行数）のみ受理
  （`AggregateInput::ArrayColumn`）。`SUM`/`AVG`/`MIN`/`MAX` は `42883`（Issue #1349）。
  `GROUP BY` キーは引き続き TEXT 限定。
- `RETURNING`（`sql/returning.rs`）: `Value::Array` から `Cell::Array` へ
  予算つきで複製する（`try_clone_array_for_budget`）。
- NoSQL: `http/query/insert.rs`・`update.rs` は Array 列への JSON 値を明示的に
  拒否する（`22000`）。JSON 配列の束縛は #896（NOSQL-17）へ申し送り。

### D-A9: content_hash（台帳の内容照合）

`recovery/content_hash.rs::push_value` に `Value::Array` のタグ `10` を追加
（0=Null／1=Text／2=Vector／7=Bool は既存、3〜6・8〜9 は他型向け予約）。
ハッシュ入力は「タグ(10)、要素型タグ(1B: Text=0/Bool=1)、要素数(u64)、各要素
（TEXT は長さプレフィックス＋本文、BOOL は 1 バイト）」で単射（`{ab}` と
`{a,b}` が衝突しない）。

## 対象外（申し送り。Issue 起票はユーザー承認後）

- 配列列への等価（`=`・`IN`）・`IS NULL` 述語（TABLE-14）
- NoSQL の JSON 配列束縛と応答パリティ（#896・NOSQL-17）
- `22P02` の新設: Issue #1187 で解消
- SQL `CREATE TABLE` 構文での `<型>[]` 宣言（#899）
- 数値・日時の要素型（兄弟 PR マージ後）
- NULL 要素対応（flags バイトの予約を使う）
- 配列列の二次索引化

## テスト

- `crates/engine/src/row_codec.rs`：encode/decode 往復・空配列・NULL 列との
  区別・要素数超過・型不一致・flags 非 0・不正 UTF-8・不正 bool バイト・
  `scan_scalar_columns`／`merge_encode_scalar_columns` 往復（unit）。
- `crates/engine/src/catalog.rs`：カタログ v2 往復・malformed param・非正準
  max_len・上限超過・入れ子要素型拒否（unit）。
- `crates/engine/src/sql/parser.rs`：`parse_array_literal` の受理・拒否
  パターン一式（unit）。
- `crates/engine/tests/composite_types.rs`：INSERT/SELECT/UPDATE 往復・要素数
  上限・NULL 要素拒否・RLS 分離・KNN 非影響・WHERE 拒否・COUNT/SUM の可否
  （結合）。
- `crates/wire-server/src/result_encoder.rs`：PG 配列テキスト表現・引用
  エスケープ・空配列（unit）。
- `crates/wire-server/tests/wire_array_column.rs`：simple query 経由の
  往復・NULL 列と空配列の区別・要素数上限（`54000`）・形式違反（`22000`）・
  WHERE 拒否（層 A）。

## Issue #896 追記

NoSQL 表層の JSON 束縛（`insert`／`update`／`filter`）の型別対応・`columns[].type` の型名整備は Issue #896（NOSQL-17）で実施済み。詳細は `docs/design/nosql-typed-json-binding.md` 参照。

## Issue #1193 追記: 要素型の拡大・NULL 要素・複合型の等価述語と `IS NULL`

TABLE-14・NOSQL-17・WIRE-13 ポインタ（関連: TABLE-16 の UNIQUE 正準キー、SQL-24 の `IN`／`IS NULL`）。D-A1・D-A3・D-A6・D-A8・D-A9 の一部を次のとおり置き換える。破壊的変更（`row_codec::ArrayValue` の形・22000 拒否から受理への緩和）を含むため `feat(engine)!` として扱う。

### 要素型の拡大（D-A1 の置き換え）

`ArrayElemType` に `Integer`・`BigInt`・`Real`・`Double`・`Date`・`Timestamp`・`Uuid` を追加した。カタログ v2 の要素タグはスカラー型タグと同じ綴り（`integer`・`bigint`・`real`・`double`・`date`・`timestamp`・`uuid`）で、既存の `text`・`boolean` の表現は不変。`numeric`・`bytea`・`enum`・`json`・`vector`・`array` は従来どおりカタログ読み込みで拒否する。値型 `ArrayValue` は要素を `Option<T>`（`None` が NULL 要素）に持つ variant を要素型ごとに持つ。SQL 表層のリテラルは要素をスカラー列と同じ束縛関数（`bind_integer_literal`・`bind_real_literal`・`bind_double_literal`・`bind_datetime_literal`・`bind_uuid_literal`）へ委譲するため、エラー分類（`22P02`・`22003`・`22007`・`22008`）は列と一致する。

### 行バイトの NULL ビットマップ（D-A3 の拡張・D-A6 の置き換え）

flags は `0x00`（従来どおり）または `0x01`（NULL 要素あり）。`0x01` のときペイロード先頭に `ceil(count/8)` バイトのビットマップ（LSB first・1 が NULL・余りビットは 0）が付き、その後ろに非 NULL 要素だけが並ぶ。`0x01` は NULL が 1 個以上あるときだけ使う。decode 側は非正準形（`0x01` なのに NULL ビットが無い・余りビットが 1・未知の flags・ペイロード長の不一致・非有限の浮動小数・範囲外の日時）を拒否する（等価判定と UNIQUE キーがこの単射性に依存するため）。NULL を含まない TEXT／BOOLEAN 配列の行バイト・カタログ表現は #888 から 1 バイトも変わらない（`column_type_codec_roundtrip.rs` の golden で固定）。固定長要素は INTEGER・DATE が 4 バイト LE、BIGINT・TIMESTAMP が 8 バイト LE、REAL・DOUBLE は `-0.0` 正規化後のビット列、UUID は 16 バイト。

### 等価述語と `IS NULL`（D-A8 の置き換え）

配列列に対する `=`・`IN`（`NOT` 含む）・`IS [NOT] NULL` を受理する。右辺は `'{...}'` の文字列リテラルで、INSERT と同じ `parse_array_literal` で列の配列型に束縛してから、行と同じ正準エンコードのバイト一致で比較する（`FilterOp::ArrayEquals`／`InArray`）。NULL 要素どうしは等しい（PostgreSQL の `array_eq` と同じ）。列自体が NULL の行・型不一致は UNKNOWN（`NOT` 越しでも一致しない）。右辺が配列リテラルとして不正なら書き込みと同じ分類（`22P02`／`54000`）で拒否する。二次索引は対応せず、`sql::scalar_plan::classify_scalar_plan` の事前ゲートで常に `PlainScan` へ倒す（複合述語が索引被覆済みと誤判定される fail-open を防ぐ）。範囲比較・`LIKE`・`BETWEEN`・要素・パス演算子は従来どおり拒否。

DISTANCE 先行の再評価経路（`sql::exec` の `candidate_value_to_scalar_ref`）は、従来 `Value::Array` を内容を読まれない空プレースホルダで表していた。等価述語が内容を読むため、行ごとに正準ペイロードを再エンコードして本物の `ArrayRef` を再構成する形へ置き換えた（プレースホルダのままでは OR 群の中の配列等価が誤判定される）。

### UNIQUE キーと content_hash（D-A9 の拡張）

- UNIQUE 正準キー（`constraint.rs`）: 要素タグの既存値（Text=0・Bool=1）は不変、新しい要素型に 2〜8 を割り当てる。NULL 要素を含む配列は要素タグに `0x80` を立て、NULL を含まない配列のキーと先頭バイトで区別する（NULL の位置が違えば別キー）。
- content_hash（タグ 10）: NULL を含まない TEXT／BOOLEAN 配列のバイト列は不変。新しい要素型は要素型タグ 2〜8。NULL を含む配列は要素型タグに `0x80` を立て、要素ごとに presence バイトを積む（`{NULL}`・`{}`・`{"NULL"}`・`{1,NULL}`・`{1}` が互いに衝突しない）。
- 集合演算の行キー（`sql::set_op`）は行バイトと同じ正準ペイロードを共有する（第 3 のエンコードを作らない）。

### wire・NoSQL

- SQL wire（`result_encoder::pg_array_text`）: NULL 要素は引用なしの `NULL`、文字列 `NULL` は引用して区別する。整数は 10 進、REAL／DOUBLE は `scalar_float::format_*`、DATE／TIMESTAMP は `datetime::format_*`（TIMESTAMP は空白を含むので引用）、UUID は正規テキスト。型公告 OID は text（25）のまま（WIRE-13）。
- NoSQL: `insert`／`update` の配列束縛（`typed_json::array_literal_text`）が新しい要素型と JSON `null` 要素を受け付ける（数値は生テキスト、日時・UUID は引用付き文字列。範囲・形式判定は engine が SQL 表層と同じ分類で行う）。応答の JSON 描画は NULL 要素を `null`、`columns[].type` は `integer[]`・`bigint[]`・`real[]`・`double precision[]`・`date[]`・`timestamp[]`・`uuid[]`。`filter` の `eq` は配列列（JSON 配列）・JSON／JSONB 列（JSON オブジェクト／配列）に対応する。`in` は配列列・JSON 列に対して明示的な `42601` で拒否する。

### JSON／JSONB 列の等価述語

`WHERE` の `=`・`IN`・`IS [NOT] NULL` を JSON・JSONB の両方で受理する（`FilterOp::JsonEquals`／`InJson`）。値としての等価は UNIQUE 制約と共通の `json::canonical_equality_text`（キー順・空白・数値表記 `1`／`1.0`／`1e0` の違いを吸収）を右辺と行の両側へ適用して比較する。右辺リテラルの長さ上限・構文・深さ・要素数は INSERT と同じ検証で、失敗は `22P02`／`54000`。PostgreSQL の `json` 型には `=` 演算子が無いが、本リポは JSON（非 B）も JSONB と同じ値等価で受理する（意図した差異）。破損した格納値の正規化失敗は UNKNOWN（fail-closed）。パス演算子（`->`）は従来どおり `42601`。

### 対象外（申し送り。Issue 起票はユーザー承認後）

- ~~要素型 `NUMERIC(p,s)`・`BYTEA`・`ENUM`・`JSON`~~（Issue #1357 で対応済み）
- ~~SQL `CREATE TABLE`／`ALTER TABLE` での `<型>[]` 宣言~~（Issue #1348 で対応済み）
- `ARRAY[...]` コンストラクタ、要素・パス演算子（`[]`・`@>`・`->`）による述語
- NoSQL `filter` の `in` を配列列・JSON 列に使うこと
- 配列列・JSON 列の二次索引化

## Issue #1348 追記: SQL DDL での配列列宣言

`lexer` が `[`／`]` を `Punct` として字句化するようになり、`CREATE TABLE`・
`ALTER TABLE ADD COLUMN` の型名（`<型>[]`・`<型>[N]`）で配列列を宣言できる
（SQL-23・TABLE-14）。`[N]` は PostgreSQL と異なりサイズ指定が無視されず、列の要素数
上限（`ArrayType::max_len`。書き込みの超過は `54000`）になる。要素・パス演算子
（`tags[1]` 等）は引き続き構文検証で `42601`。

## Issue #1357 追記: 要素型 NUMERIC・BYTEA・ENUM・JSON・JSONB

TABLE-14・NOSQL-17 に従い、配列の要素型に `NUMERIC(p,s)`・`BYTEA`・名前付き ENUM・
`JSON`・`JSONB` を加えた（SQL の `CREATE TABLE`／`ALTER TABLE ADD COLUMN` の宣言、
SQL の INSERT／UPDATE／UPSERT／COPY、NoSQL の insert／update／filter `eq`）。

- **型表現**: `ArrayElemType` は `Copy` を保ち、`Numeric { precision, scale }`・`Bytea`・
  `Json`・`Jsonb`・`Enum`（マーカー）を追加した。ENUM の語彙は `ArrayType::enum_def`
  （`Arc<EnumTypeDef>`）が持つため `ArrayType` は `Copy` ではなくなり、ENUM 要素は
  `ArrayType::new_enum` だけが構築経路。`ArrayValue` は variant を追加した（公開型への
  追加で破壊的）。
- **カタログ param**: `<tag>,<max_len>`（新規タグ `bytea`・`json`・`jsonb`）、
  `numeric,<p>,<s>,<max_len>`、`enum,<type_name>,<max_len>`。フィールド数は先頭の要素
  タグで決まり、過不足・非正準数値・範囲外は fail-closed に拒否する。フォーマット版は
  上げない（旧バイナリは未知タグで拒否側に倒れる）。
- **ENUM の依存判定（P0）**: `catalog_value_references_enum_type` は `array` 列の
  `enum,<type_name>,...` も依存として検出する（`DROP TYPE` の `2BP01` と
  `ALTER TYPE ADD VALUE` のテーブル世代更新）。壊れた param は `CorruptSchema`。
  削除済み列（墓標）は ENUM／JSON／JSONB 要素の配列を `TEXT[]` へ正規化し、依存に
  数えない（スカラー列と同じ扱い）。
- **行内表現**: `NUMERIC` は固定幅 16 バイト（`unscaled` の i128 LE。位取りは列宣言が
  正で、encode 時に位取り一致と精度を検査し、decode 時に再検証する）。`BYTEA`・`JSON`・
  `JSONB`・`ENUM` は TEXT と同じ長さ前置本文（`BYTEA` は UTF-8 検証なし。decode 時の
  JSON 再パース・ENUM 語彙検査はしない）。既存要素型のバイト列は不変。
- **値等価**: `JSON`／`JSONB`／`NUMERIC` 要素の `=`・UNIQUE キー・集合演算は、
  `ArrayValue::equality_payload`（`ArrayRef::equality_payload`）で値等価の正準形へ
  差し替える。JSON はスカラー JSON 列と同じ `canonical_equality_text`、`NUMERIC` は
  末尾ゼロを除いた `(unscaled, scale)`。UNIQUE キーの要素タグは 9〜13 を新規採番した
  （`user_uniq` へ永続化される値のため既存タグは不変）。
- **SQL リテラル**: 要素はスカラー列と同じ束縛関数へ委譲し、エラー分類を揃える
  （`NUMERIC` の形式不正 `22P02`・桁あふれ `22003`、`BYTEA` の `\x` 16 進、JSON の構文不正
  `22P02`、ENUM の語彙外 `22P02`、要素数超過 `54000`）。
- **wire**: pg wire は text（OID 25）のまま。`BYTEA` 要素は `"\\x0102"`、JSON 要素は
  引用・エスケープして描画し、同じ文字列を右辺に使うと元の値へ戻る。NoSQL は
  `numeric[]`・`bytea[]`・`json[]`・`jsonb[]`・`enum[]` を型名とし、NUMERIC は JSON number、
  BYTEA は base64 文字列、JSON／JSONB は native JSON（再パース＋正規化）、ENUM は文字列で
  描画する。束縛（insert／update／filter `eq`）はスカラー列と同じ入力形式で、JSON `null`
  要素は NULL 要素。
- **対象外（申し送り）**: NoSQL の DDL での配列宣言、配列列への DEFAULT（`0A000` を維持）、
  `numeric[]` の `ALTER COLUMN TYPE` による精度拡大（`42804` を維持）、配列要素・JSON パス
  演算子による述語、配列・JSON 列の二次索引化、NoSQL filter の `in` の配列列への適用。

## Issue #1602 追記: 配列コンストラクタと添字・スライス

対象ビヘイビアは TABLE-35（ポインタのみ。spec 本文は転記しない）。親 #1601。

- **構文**: `ARRAY[<式>, ...]`、`<列>[i]`、`<列>[lo:hi]`（`[:hi]`・`[lo:]`・`[:]` を含む）、括弧式への添字
  （`(<式>)[i]`）を受理する。字句は単独の `:` を `Punct(':')` にした（スライス専用。添字の外の `:` は
  各パーサーが `42601`）。添字は PG の文法（`c_expr opt_indirection`）どおり列参照と括弧式にだけ付き、
  `::` より強く結合する（`arr[1]::text` は要素の CAST）。引用された `"array"` は列参照のまま。
- **AST・束縛**: `Expr::{ArrayConstructor, Subscript}` と `BoundExpr::{ArrayConstructor, ArrayIndex, ArraySlice}`
  を追加した（`pub enum` のため破壊的変更）。束縛・評価は新モジュール `sql::array_expr`。要素の変換は
  `sql::cast::bind_cast` に委ねる（変換の実装を増やさない）。内容ハッシュは新タグ 17（コンストラクタ）・
  18（添字・スライス）。
- **要素型の統一**: 暗黙・代入変換で届く型だけを共通型にする。整数 → bigint → real/double の拡幅、
  型なし文字列リテラルと `NULL` は決まった型の入力として解釈（要素が全て不明なら text）、
  text 系は text、date と timestamp は timestamp。カテゴリが異なる組は `42804`、リテラルの形式不正は
  `22P02`。
- **添字の意味**: 1 始まり。範囲外・NULL 添字・NULL 配列は NULL。スライスは範囲を切り詰め、空なら `{}`、
  指定した境界が NULL なら NULL。添字の型は整数型・整数リテラル・型なし文字列リテラルのみ。
- **利用箇所**: 投影、`INSERT ... VALUES`（評価後に配列テキストへ畳み、列側の `parse_array_literal` が列の
  要素型で解釈し直す）、列 `DEFAULT`、`UPDATE ... SET <配列列> = <配列式>`（要素型が違えば代入変換を挟み、
  行ごとに要素数上限を再検証して `54000`）、`WHERE` の式述語内の添字（スカラーとして比較・算術に流れる）。
  添字を含む述語は従来の式述語の経路で、二次索引では被覆されず全走査になる。
- **PG との差分（記録）**:
  - 小数リテラル・numeric を含む要素（`ARRAY[1.5]`）、smallint のみ・`character(n)` のみ・時刻系・
    interval・ENUM・vector の要素は `0A000`（`::float8` 等で型を指定する）。
  - 空の `ARRAY[]`（CAST の直下以外）は PG の `42P18` ではなく `42804`。
  - `INSERT ... VALUES` は配列テキスト経由のため、PG なら `42804` になる要素型の食い違い
    （`ARRAY['1']` を `integer[]` 列へ等）が値を変えずに受理される、または `22P02` になる。
  - 添字に float／numeric を使う形は `0A000`（PG は丸めて受理）。
  - `INSERT ... VALUES` の定数式では CAST が未対応（`0A000`）のため、`ARRAY[...::T]` は使えない。
- **対象外**: 多次元（`ARRAY[[...]]`・`arr[i][j]`・入れ子）と配列関数・比較・`ANY`/`ALL`・包含演算子
  （#1603〜#1606 の担当）、添字への代入、CHECK／UDF 本体での使用（`0A000`）、jsonb の添字、
  `WHERE <配列列> = ARRAY[...]`（従来どおり式との比較は拒否）、`ORDER BY`／`GROUP BY` での添字。

## Issue #1604 追記: 配列関数

TABLE-35 の配列関数 8 種（`array_length`・`cardinality`・`array_append`・`array_prepend`・`array_cat`・
`array_position`・`array_remove`・`array_to_string`）を追加した。#4532 で `array_upper` を足して 9 種。

- **構成**: 新モジュール `sql::array_fn` が束縛（`bind_call` から委譲）と評価（`eval_with_scalars`
  から委譲）を持つ。`BoundExpr::ArrayFn` を追加した（`pub enum` のため破壊的変更）。`Expr` は
  `Expr::Call` のままで AST・内容ハッシュは変えない。要素型の共通化は `array_expr::common_element_type`
  を共有し、要素の変換は `sql::cast` に委ねる。
- **要素型の解決**: 配列と要素の共通型へ寄せる（`int[]` と bigint 値は `bigint[]`）。型なし文字列リテラルと
  裸の `NULL` は決まった型の入力として解釈。配列でない引数・共通型の無い組は `42883`、他の引数から型が
  決まらない裸の `NULL`・型なし文字列リテラルの配列引数は `42804`、アリティ違いは `42883`。
- **意味論**: `array_length`・`cardinality`・`array_to_string` は strict（空配列の `array_length` と
  1 以外の次元は NULL、`cardinality` は 0）。append／prepend／cat／position／remove は NULL 配列と
  NULL 要素を PG と同じに扱う（NULL 配列に追加すると 1 要素配列、`array_cat` は NULL でない側を返す、
  `array_position`・`array_remove` は NULL 要素を `IS NOT DISTINCT FROM` で検索する。開始位置 NULL は
  `22004`）。`array_to_string` は NULL 要素を既定で飛ばし（区切りも出さない）、NULL 文字列があればそれで出力。
- **native 比較**: 検索・除去・連結・文字列化は `ArrayValue` の variant ごとの値で行い、f64 を経由しない
  （2^53 超の bigint 要素を含む配列でも `22003` にならない）。`real`／`double` は NaN どうしを等しく、
  `numeric` は末尾ゼロを無視、`jsonb` は正規化テキストで比較する。
- **上限**: 結果の要素数（`MAX_ARRAY_ELEMENTS`）・可変長本文の累計・`array_to_string` の出力長を、確保前に検査して
  `54000`。
- **PG との差分（記録）**:
  - `array_length` の次元・`array_position` の開始位置に float／numeric を使う形は `0A000`（PG は `42883`）。
  - numeric 要素・ENUM 要素の配列に対する要素を取る関数、`json` 要素の検索は拒否（`0A000`／`42883`）。
  - 検索値・追加する要素は式評価の整数表現（2^53 以内）に限られる（配列に格納済みの要素は 2^53 超でも扱える）。
  - CHECK 本体・UDF 本体での使用は `0A000`。
- **対象外**: `||`・`ANY`/`ALL`・`@>` などの演算子と配列比較（#1603）、多次元（#1605・#1606）、
  `array_dims`・`array_lower`・`array_fill`・`unnest` など（`array_upper` は #4532 で追加。下限が常に 1 なので
  `array_length` と同じ束縛を使う）。

## Issue #1603 追記: ANY／ALL と配列の比較・包含演算子

対象ビヘイビアは TABLE-35（ポインタのみ。spec 本文は転記しない）。親 #1601。

- **構文**: `WHERE` の式述語で `<式> <比較演算子> ANY|SOME|ALL (<配列式>)`、配列どうしの `=`・`<>`（`!=`）・`<`・
  `<=`・`>`・`>=`、`@>`・`<@`・`&&` を受理する。字句は `&&` を新トークン（`Token::ArrayOverlap`。単独の `&` は
  字句エラーのまま）にした。`&&` と `@>`／`<@` は jsonb 演算子と同じ「その他の演算子」の段の
  `Expr::JsonAccess`（`JsonAccessOp::Overlap` を追加）で、束縛段が配列オペランドの有無で振り分ける。
  量化比較は `Expr::Quantified`（`SOME` は `ANY` に正規化）。いずれも `pub enum` への variant 追加で破壊的変更。
- **文脈的キーワード**: `any`／`some`／`all` は比較演算子の直後で `(` が続くときだけ量化子。それ以外
  （`any` という名前の列）は識別子のまま。量化子の位置以外の `ANY(`／`SOME(`／`ALL(` は `42601`。
  引用付き `"any"(` を量化子から除外する印は付けていない（PG なら存在しない関数として拒否される形が
  量化子として通る差分）。
- **`<>` の脱糖**: 式の AST に `<>` は無いため、`a <> b` は既に受理されている `NOT a = b` と同じ
  `Or([a < b], [a > b])` へ構文段で脱糖する。副作用としてスカラーの `WHERE id + 1 <> 5` も受理される。
- **束縛・評価**: 新モジュール `sql::array_ops`。配列オペランドは配列列・`ARRAY[...]`・スライス・配列型への
  CAST。反対側が型なしリテラル（`'{1,2}'`・`NULL`）なら配列として解釈する。比較と包含は要素型が同じ
  配列どうしのみ（違えば `42883`）。量化比較の左辺は要素型と比較できる型（数値どうし、text、bool、date、
  timestamp、uuid、bytea、jsonb）。要素の比較は型付きの借用ビュー（`Key`）に一本化し、bigint は f64 に
  落とさず正確に比べる。numeric・json（原文）・ENUM の要素と jsonb 要素の順序比較は `0A000`。
- **意味論（PG の `array_eq`／`array_cmp`／`array_contain_compare` に合わせる）**:
  - 配列が NULL なら結果は NULL。`=` は NULL 要素どうしを等しいとし（宣言的レーンの配列等価と一致）、
    順序比較は NULL 要素を最大・短い方を小さいとする全順序（`NOT =` の押し下げと整合）。
  - `@>`／`<@`: 含まれる側の NULL 要素があれば偽（どの要素とも一致しない）、空配列は常に含まれる。`&&`: NULL は
    無視し、空配列との重なりは偽。計算量は整列と二分探索で O((n+m) log n)。
  - `ANY`: 真の比較があれば真、無くて不明（左辺 NULL・NULL 要素）があれば NULL、無ければ偽。`ALL` はその双対。
    空配列は左辺が NULL でも ANY が偽・ALL が真。
- **否定**: `NOT x op ANY(a)` は量化子の反転と演算子の否定（`x !op ALL(a)`）へ押し下げる（三値論理でも厳密）。
  配列の `=` は既存の `Or([<],[>])`。`NOT (a @> b)`・`NOT a && b` は jsonb の述語と同じく押し下げず `42601`。
- **利用箇所と制約**: `WHERE`（SELECT／UPDATE／DELETE）。`@>`／`<@`／`&&` は投影位置でも bool を返す。
  式述語の経路のため二次索引では被覆されず全走査で、RLS の述語と AND で評価される。`ANY`／`ALL` 内の `$n`
  は型を導けず `42P18`。内容ハッシュは新タグ 19（量化比較）と `JsonAccessOp` の種別 14（`&&`）。
- **対象外**: 配列の `||`（`array_cat` 等と同じ意味のため #1604 で扱う想定。#1602 の対象外記述とは
  担当が食い違っている）、式左辺の `ANY／ALL (SELECT ...)` とサブクエリ文脈外（`0A000`。列が左辺の形は Issue #1855 で受理）、`IN (ARRAY[...])`（拒否のまま）、
  HAVING・CASE の条件・定数 SELECT での量化比較、CHECK・UDF 本体での使用（`0A000`）、date と timestamp 要素の
  混在比較（`0A000`）、numeric／json／ENUM 要素、多次元（#1605）、包含の索引利用。

## Issue #1605 追記: 多次元配列の型表現・codec・リテラル解析

対象ビヘイビアは TABLE-35 (2)(3)(6)（ポインタのみ。spec 本文は転記しない）。親 #1601。

- **宣言**: `<型>[][]`…（`[]` の連続数が次元数。上限 `catalog::MAX_ARRAY_DIMS` = 6、超過は `54000`）。
  `[N]`（要素総数の上限）は全体で高々 1 個で、2 個目以降は `0A000`（PG はサイズを無視するが本実装は書き込み
  上限として使うため曖昧さを避ける）。宣言次元数は `ArrayType::ndims()` に持ち、格納できる値を制限しない
  （`INTEGER[]` 列に 2 次元値、`INTEGER[][]` 列に 1 次元値を入れてよい）。宣言次元数は `ArrayType` の等価に
  含まれるため、`ALTER COLUMN TYPE INTEGER[] → INTEGER[][]` や宣言次元数の異なる列どうしの型照合は
  従来どおり不一致として拒否する（fail-closed。PG との差分・申し送り）。`<型> ARRAY` 構文は従来どおり対象外。
- **カタログ param**: 1 次元は従来のバイト列のまま。2 次元以上のときだけ末尾に `,d<N>`（`N` は 2〜6 の
  正準 10 進）を足す。旧バイナリは末尾フィールドを max_len の非正準として拒否側に倒れる。フォーマット版は
  上げない。`ENUM` 要素配列の依存判定（`array_param_enum_name`）も `d<N>` を受理する。
- **値表現**: `row_codec::ArrayValue::Multi(MultiArray)`（破壊的変更）。要素は行優先の平坦な列、次元長は
  `MultiArray::dims()`。構築は検証付きの `ArrayValue::with_dims` のみ（1 次元はラップしない・各次元 1 以上・
  積は `checked_mul` で要素数と一致・次元数 2〜6）。空配列 `{}` は 0 要素の 1 次元値。
- **行フレーム**: flags に `ARRAY_FLAG_HAS_DIMS = 0x02` を追加（許可値 `0x00`〜`0x03`）。ペイロード先頭に
  `ndims(u8)` + 各次元長（`u32` LE）が付き、続けて従来の NULL ビットマップと要素列。`count` は総要素数。
  decode は ndims 範囲外・次元長 0・積と `count` の不一致・未知ビットを拒否する。事前検証
  （`scalar_array_entry_len`）と実エンコードは同じ計算式を共有し、次元ヘッダ長を含む。1 次元のバイト列は不変。
- **単射なキー**: UNIQUE キー（`constraint.rs`）は要素タグに `0x40` を立てる。内容ハッシュ
  （`recovery/content_hash.rs`）は要素型タグの前に `0x40`・次元数・各次元長を積む。集合演算・配列等価は
  次元ヘッダを含む正準ペイロードを共有するため自動的に区別される。1 次元の永続値は不変。
- **リテラル**: `'{{1,2},{3,4}}'` を深さ上限つきの再帰下降で読む。各階層の長さが揃わない・部分配列と要素の
  混在・要素の階層が揃わない・部分配列の位置の NULL・空の部分配列（`{{}}`）・括弧の過不足は `22P02`。
  7 次元以上と総要素数（列の `max_len`、確保前に検査）の超過は `54000`。
- **SQLSTATE の判断**: Issue 本文は不整列を `2202E` としているが、spec と PostgreSQL ではリテラルの不整列は
  `22P02`（`2202E` は `ARRAY[[..]]` の次元不一致用）。spec を正として `22P02` を採用した。
- **出力**: `ArrayValue::to_pg_text` が入れ子の `{{..},{..}}` を描画する（CAST・wire の DataRow 共有。
  上限つきで打ち切る）。NoSQL の応答は入れ子の JSON 配列。型公告 OID は #1606 で配列型 OID へ更新した。
- **既存の消費側**: 単一添字 `m[1]` は NULL、スライス `m[lo:hi]` は第 1 次元に沿った切り出し、
  配列 → 配列の CAST は次元を保つ。`ARRAY[[..]]`・多重添字 `arr[i][j]` は `0A000` のまま。
- **対象外（申し送り）**: 入れ子の `ARRAY[[1,2],[3,4]]` コンストラクタと次元不一致の `2202E`、多重添字、
  配列型 OID の公告・NoSQL の入れ子 JSON 束縛（#1606・NOSQL-17）、`[1:2]={..}` の下限装飾、`{{}}` の
  PostgreSQL との一致確認（現状は fail-closed の `22P02`）、添字への代入。

## Issue #1606 追記（wire の型公告と上限設定）

親 #1601・TABLE-35 (3)(4)・SQL-46・WIRE-13・WIRE-14・WIRE-24 のポインタ。

- **型公告**: 配列は要素型ごとの PostgreSQL 配列型 OID で RowDescription に公告する（`int4[]`=1007 など。
  多次元でも同じ。ENUM[] は text のまま）。写像は [wire-type-oid-mapping.md](wire-type-oid-mapping.md)
  の「Issue #1606 追記」。テキスト出力（入れ子 `{}`）は #1605 で実装済みで、値は不変。
- **バイナリ**: 配列のバイナリ形式は対象外のまま（`0A000`・接続維持）。
- **上限の CLI**: `--max-array-elements`（#1548）が多次元の宣言にも効くことを wire 結合テスト
  （`wire_array_multidim_output.rs`）で固定した。式の結果や中間値の総数へ設定値を通すことは
  engine 横断の変更のため対象外（現状は定数 1024 で、既定値の挙動は一致）。

## Issue #3229 追記（要素型追加の土台）

親 #3228・TABLE-14・TABLE-35 のポインタ。`ArrayElemType` に要素型を足す子 Issue（#3230〜#3235）の前提として、
漏れをコンパイルエラーで検出できる形に整えた。挙動（受理する型・SQLSTATE・wire の OID・永続化表現）は不変。

- **一覧と序数**: `ArrayElemType::ALL_KINDS`（全種別の代表値）と `kind_ordinal`（ワイルドカード無しの網羅 match）。
  `const` assert が両者の並びを固定し、型を足すと `kind_ordinal` で E0004 になる。
- **網羅化した関数**（`_ =>` や `matches!` を網羅 match へ置換。内側に `_` を持たない関数には
  `#[deny(clippy::wildcard_enum_match_arm)]`）: `ArrayType::new`・`ArrayType::catalog_param`・
  `is_text_framed_array_elem`（catalog）、`ArrayRef::equality_payload`・`validate_array_elements`（row_codec）、
  `elem_from_scalar`・`elem_from_expr`・`collect` 系（array_agg）、`ArrayIndex` の `NumericKind`（udf_call）、
  array_agg の DISTINCT／ORDER BY 判定（parser）、`comparable_elem`・`is_float_elem`・`lhs_kinds_for`（array_ops）、
  `array_elem_lacks_equality`（recursive_eval）、`CastType::array_elem_type`（cast）。
- **もともと網羅済み**: `catalog_tag`、`ddl_export/table.rs`、`array_fixed_width`、`array_elem_tag`、
  `elem_cast_type`／`elem_cast_src`／`elem_cast_dst`、`values_to_array`、wire の `array_wire_type`・
  `nosql_type_name`・`array_literal_text`。
- **コンパイラで強制できない箇所**: `from_catalog_tag`（文字列 match）・`parse_array_param` の `expected`。
  往復テスト（`ALL_KINDS` 全件）で守る。
- **凍結値**: `catalog_tag` の文字列（カタログ v2 の param）と `constraint::array_elem_tag` の番号 0〜13
  （`user_uniq` 索引キーの一部）は変えない。新しい型には 14 以降（0x80 未満）を振る。
- **OID**: 要素型 → OID の対応は wire の `array_wire_type` と `WireType::oid` の 1 か所だけ。engine は
  OID を持たない。全要素型の対応は `result_encoder.rs` のテストで固定した。
- **漏れ検出の確認**: 隔離 worktree で一時的にダミー variant を足すと engine ライブラリで 25 件
  （lib test を含め 26 件）の E0004 が出て、上記の関数と `kind_ordinal` を指した（確認後に戻して未コミット）。

## Issue #3231 追記（VARCHAR[]・CHAR(n)[] を要素型として受理）

親 #3228・TABLE-14・TABLE-31・TABLE-35 のポインタ。`ArrayElemType` に `Varchar(Option<u32>)`・`Bpchar(u32)` を
追加した。専用の配列 OID（1015・1014）があるため TEXT へ写さず、型の区別を列宣言が持つ。

- **値表現**: `ArrayValue::Text` を共有する（スカラーの TEXT・VARCHAR・CHAR が `Value::Text` を共有するのと同じ）。
  物理フレームは TEXT 要素と同一で、型の区別は列宣言（`ArrayType::elem()`）だけが持つ。
- **種別照合**: `row_codec::array_elem_kind_eq` は照合前に `Varchar`・`Bpchar` を `Text` の格納種別へ正規化する。
  文字数の上限は書き込み前の正規化と codec の最後の砦が守る。
- **カタログ param**: 固定フィールド数の文法にした。`varchar,<max_len>`（長さなし）・`varchar_n,<n>,<max_len>`・
  `bpchar,<n>,<max_len>`。`parse_array_param` は「タグごとの固定フィールド数 + 1」を末尾の `d<N>` と読むため、
  長さの有無でフィールド数が変わる文法は採らない。既存の型の param は 1 バイトも変えない。
  旧バイナリは未知タグを `Invalid` で拒否する（fail-closed）。
- **代入の意味**: 要素ごとにスカラーと同じ規則（`row_codec::normalize_char_array_value`。超過は `22001`・
  超過部分が U+0020 のみなら切り詰め・`CHAR(n)` は空白詰め）。共有点は `sql::parser::convert_array_elements`
  （配列リテラル・`ARRAY[...]`）、`sql::set_expr::expr_value_to_column_value`（UPDATE の SET 式・`INSERT ... SELECT`）、
  `row_codec::normalize_char_length_value`（UPSERT の `EXCLUDED` 等）。配列の代入変換は
  `cast::bind_array_assignment` が長さを変換ノードで扱わず（スカラーの `bind_scalar_assignment` と同じ分担）、
  評価後の列値化へ任せる。codec の `validate_array_elements` が未正規化の値を拒否する最後の砦になる。
- **明示 CAST の意味**: PG と同じく n 文字へ黙って切り詰め、`CHAR(n)` は空白詰めにする（`22001` にしない）。
  `CHAR(n)[]` から `CHAR(n)` 以外の配列へ変換するときは、各要素の末尾の U+0020 を除く。
- **DoS 対策**: `CHAR(n)` の空白詰めは、要素ごとの確保の前に累計バイト数を配列ペイロード上限で打ち切り `54000`
  にする（代入と CAST の両方。`CHAR(10485760)[]` への多数要素による巨大確保を防ぐ）。
- **一意キー**: `constraint::array_elem_tag` は `Varchar`・`Bpchar` を TEXT と同じタグ 0 にする。新規値の経路は
  `ArrayValue::elem()`（Text）、既存行の経路は列宣言の要素型からタグを引くため、番号がずれると同値の重複が
  UNIQUE を素通りする（fail-open）。`CHAR(n)` は詰め済みのため、`'{a}'` と `'{"a  "}'` は同じキーになる。
  既存タグ 0〜13・マーカーは不変。
- **比較・包含・量化比較**: `sql::array_ops` は Text・Varchar・Bpchar を 1 つの比較系として扱い、`CHAR(n)` の
  被演算子は束縛段で「要素ごとに末尾空白を除いた `text[]`」への変換で包む（投影では包まず、空白詰めのまま返る）。
- **配列関数**: 要素が `CHAR(n)` のみの配列関数（`array_append(c, 'x')` 等）は `text[]` として評価する。
  `CHAR(n)[]` 列へ代入するとき列の格納形へ空白詰めされる。`ARRAY[...]` 構築子の `bpchar` のみの要素は従来どおり
  `0A000`。
- **wire**: OID は `_varchar`（1015）・`_bpchar`（1014）。typmod は PG の `atttypmod` と同じ `n + 4`
  （長さなしの `VARCHAR[]`・他の配列は -1）。バイナリ形式は対象外のまま（`0A000`）。NoSQL（HTTP）の型名は
  `varchar[]`・`bpchar[]`。
- **ALTER COLUMN TYPE**: `TEXT[]` と `VARCHAR(n)[]`・`CHAR(n)[]` の間は代入変換として受理し、長すぎる行が
  あれば `22001` で失敗する（スカラーと同じ）。
- **PG との既知の差（セキュリティ影響なし）**: `array_agg(varchar 列)` は従来どおり `text[]`（1009）を返し、
  `array_agg(char 列)` は `0A000` のまま。式から推論される配列型（`ARRAY['a'::varchar(3)]` 等）は `text[]` のまま
  （値は同一）。`bpchar[]` 列そのものの ORDER BY は、U+0020 未満の文字を含む要素で順序が PG（末尾空白除去後の
  比較）とずれうる（等価判定は正しい）。

## Issue #3230 追記（`SMALLINT[]` の受理）

親 #3228・TABLE-14・TABLE-35 のポインタ。#3229 のチェックリストに従い、`SMALLINT[]`／`INT2[n]` を専用の
要素型 `ArrayElemType::SmallInt` として受理した（別 OID の `_int2`=1005 を公告するため `Integer` へは丸めない）。

- **値表現**: `ArrayValue::SmallInt(Vec<Option<i16>>)`。範囲（`-32768..=32767`）は型で保証し、変換点
  （配列リテラル・CAST・`ARRAY[...]`・`array_agg`・NoSQL の JSON 束縛）の範囲外は `22003`。
- **行内表現**: 固定幅 2 バイト LE（新しい要素型タグなので既存のバイト列は不変）。壊れた幅は Invalid で fail-closed。
- **凍結値（新規採番。既存値は振り直さない）**: カタログ param のタグ `smallint`、`constraint::array_elem_tag`
  と `canonical_parts` の序数と content hash の要素型タグはいずれも 14（0x40 の次元マーカー未満）。
- **wire**: `WireType::Int2Array`（OID 1005・typlen -1・`_int2`）。テキスト形式のみで、バイナリは従来の配列と同じく
  `0A000`。Parse で 1005 を宣言した場合は従来どおり `0A000`（`declared_param_type_for_oid` の単体テストで固定）。
  NoSQL の `element_type: "smallint"` も受理し、応答の型名は `smallint[]`。
- **副次的に受理した面**: 要素がすべて smallint の `ARRAY[...]`（結果は `smallint[]`。int4 との混在は従来どおり int4）、
  smallint 列の `array_agg`、`CAST(... AS smallint[])`、添字（結果型 smallint）・スライス。
- **据え置いた面**: 左辺が smallint で右辺が型なしリテラルの量化比較（`array_ops::lhs_elem_cast_type`）は従来どおり
  integer[] として解釈する（既存の受理形の結果が変わるため）。`smallint[]` と `integer[]` の直接比較は `42883` のまま。
  `ALTER COLUMN TYPE` の配列要素型変更は既存の配列どうしの判定に従い拡張しない（fail-closed）。
- **対象外**: 配列のバイナリ形式（TABLE-35 (4)・WIRE-14。対応しない）。VARCHAR・TIME・TIMESTAMPTZ・INTERVAL・BIT の
  各要素型は #3231〜#3235。

## Issue #3232 追記（`TIME[]` の受理）

親 #3228・TABLE-14・TABLE-35 のポインタ。#3229 のチェックリストと #3230 の手順に従い、`TIME[]`／`TIME[n]`／
`TIME WITHOUT TIME ZONE[]` を専用の要素型 `ArrayElemType::Time` として受理した（別 OID の `_time`=1183 を公告する
ため `Timestamp` へは丸めない）。Issue #1569 で拒否していた形の反転。

- **値表現**: `ArrayValue::Time(Vec<Option<i64>>)`。0 時起点のマイクロ秒で、スカラー `Value::Time` と同じ。範囲は
  `00:00:00`〜`24:00:00`（両端を含む）。変換点（配列リテラル・CAST・`ARRAY[...]`・`array_agg`・NoSQL の JSON 束縛）
  の範囲外は `22008`、書式不正は `22007`（スカラー `TIME` と同じ契約）。
- **行内表現**: 固定幅 8 バイト LE（`Timestamp` と同形）。encode・decode の両方で範囲を検証し、範囲外は Invalid で
  fail-closed（破損データを黙って丸めない）。
- **凍結値（新規採番。既存値は振り直さない）**: カタログ param のタグ `time`、`constraint::array_elem_tag` と
  `canonical_parts` の序数と content hash の要素型タグはいずれも 15（0x40 の次元マーカー未満）。
- **wire**: `WireType::TimeArray`（OID 1183・typlen -1・`_time`）。テキスト形式のみで、バイナリは従来の配列と同じく
  `0A000`。Parse で 1183 を宣言した場合は従来どおり `0A000`。NoSQL の `element_type: "time"` も受理し、要素は JSON
  文字列のみ（それ以外は `42601`）、応答の型名は `time[]`。
- **副次的に受理した面**: 要素がすべて time の `ARRAY[...]`（他の型との混在は `42804`）、time 列の `array_agg`、
  `CAST(... AS time[])`（整数配列からは規則表どおり `42846`）、添字（結果型 time）・スライス、time 左辺の量化比較
  （`t = ANY(arr)`・型なしリテラル配列。以前は `0A000`）、`TIME[] UNIQUE`（`23505`）。
- **据え置いた面**: `TIME(p)[]`・`TIMETZ[]`・`TIME WITH TIME ZONE[]` は `0A000` のまま。`ALTER COLUMN TYPE` の配列要素型
  変更は既存の配列どうしの判定に従い拡張しない（fail-closed）。スカラー `TIME` の UNIQUE／PRIMARY KEY は変更なし。
- **対象外**: 配列のバイナリ形式（TABLE-35 (4)・WIRE-14。対応しない）。VARCHAR・TIMESTAMPTZ・INTERVAL・BIT の
  各要素型は #3231・#3233〜#3235。

## Issue #3235 追記（BIT(n)[] を要素型として受理）

親 #3228・TABLE-14・TABLE-35・TABLE-48 のポインタ。`ArrayElemType` に `Bit(u32)`（`n` は `1..=MAX_BIT_LENGTH`）を
追加した。専用の配列 OID（`_bit` = 1561）があるため TEXT へ写さない。長さなしの `BIT[]` はスカラーと同じく
`BIT(1)[]`。`VARBIT[]`・`BIT VARYING[]`（OID 1563・1562）はスカラーの VARBIT が構文段で `0A000` のため未対応のまま。

- **値表現**: `ArrayValue::Bit(Vec<Option<BitString>>)`。`n` は値が持たず（空配列・全 NULL 配列から復元できない）、
  正は列宣言の `ArrayElemType::Bit(n)`。`ArrayValue::elem()` は先頭の非 NULL 要素の長さ（無ければ 1）を代表値として
  返し、種別照合（`array_elem_kind_eq`）は `n` に依らず同じ種別とみなす。宣言長との照合は
  `validate_array_elements`（要素ごとに `bit_len == n`）が担う。
- **行内表現**: 要素ごとに固定幅 `ceil(n / 8)` バイト（MSB 先頭・詰め物ビットは 0。スカラーの `BitString` と同じ）。
  decode は `BitString::from_parts` で詰め物ビットを検証し、破損データは `Invalid`（黙って受理しない）。
  本文長は `NULL ビットマップ + 非 NULL 数 x ceil(n / 8)`。
- **カタログ param**: 固定フィールド数の文法 `bit,<n>,<max_len>`（2 次元以上は末尾に `d<N>`）。`from_catalog_tag` には
  `bit` を入れず、スカラーの 2 フィールド形 `bit,<n>` を受理しない。先頭ゼロ・0・上限超過・符号は `Invalid`。
  既存の型の param は 1 バイトも変えない。旧バイナリは未知タグを `Invalid` で拒否する（fail-closed）。
- **凍結タグ**: 一意キーの要素タグ・正準序数・content hash の要素型タグはいずれも **18**（0〜15 は使用済み、16・17 は
  並行する TIMESTAMPTZ・INTERVAL の要素型が使う。既存値は振り直さない）。
- **等価ペイロード**: `bit(4)` の `1000` と `bit(8)` の `10000000` は行バイトが同じ 0x80 になるため、
  `equality_payload`・content hash は非 NULL 要素ごとに **ビット長（u32 LE）+ バイト列**を積む。保存側
  （`ArrayRef`）は値へ復号してから同じ関数で正準化するので、新規値と既存行の経路は一致する（UNIQUE の `23505`）。
- **DoS 対策**: 配列リテラルの束縛は、非 NULL 要素数 x 要素バイト幅が配列ペイロード上限を超えるなら確保の前に
  `54000` にする。BIT の代入は長さ不一致を `22026` にし、空白詰めはしない（入力長が出力長を抑えるため増幅しない）。
- **SQL 表層**: INSERT・UPDATE・UPSERT・列 DEFAULT・ALTER ADD COLUMN・配列リテラル・添字（`v[1]` は `bit(n)`、
  OID 1560）・スライス（`bit(n)[]`）を受理する。値の等価（`=`・`<>`・UNIQUE・集合演算）は長さを含む正準
  ペイロードで判定するため受理する。同じ宣言の `BIT(n)[]` 列どうしの代入（`UPDATE SET v = w`・`INSERT ... SELECT`）は
  恒等として受理し、宣言が違う列・他の型の配列からの代入は `0A000`。
- **fail-closed の面**: 等価比較（`=`・`<>`）は上記のとおり対応済み。それ以外の未対応の機能は拒否する。包含・重なり・量化比較（`@>`・`&&`・`ANY`）・
  順序比較・ORDER BY・DISTINCT・GROUP BY・`array_agg`・`ARRAY[...]` 構築子・配列関数・CAST（`::text`・
  `::bit(n)[]` 等）・索引・ALTER COLUMN TYPE。`CastType` に BIT が無いため、`elem_cast_type(Bit)` は `None` を返し、
  そのままでは ENUM 配列（`SourceKind::Array(None)`）と取り違えて通してしまう。`cast::array_source_kind` が bit 配列を
  `SourceKind::Bit`（CAST は `0A000`）へ振り分け、添字の束縛は `cast::bit_array_elem` で `n` つきの要素型を得る。
- **wire**: `WireType::BitArray`（OID 1561・`_bit`）。typmod は `n`（VARHDRSZ を足さない。スカラーと同じ）。
  バイナリ形式は対象外のまま（`0A000`）。Parse で 1561 を宣言した場合も `0A000`。NoSQL（HTTP）の型名は `bit[]`、
  要素は `"1010"` の JSON 文字列（入力も JSON 文字列のみ。文字種・長さは engine が検査）。
- **据え置いた面（対象外）**: `VARBIT[]`・`BIT VARYING[]`、`bit[]` の比較・包含・並べ替え・集計・CAST（スカラー BIT の
  解禁に合わせて別 Issue）、配列のバイナリ形式（TABLE-35 (4)・WIRE-14）、NoSQL DDL の `element_type: "bit"`。

## Issue #3234 追記（INTERVAL[] を要素型として受理）

親 #3228・TABLE-14・TABLE-34・TABLE-35 のポインタ。`ArrayElemType` に `Interval` を追加した。専用の配列 OID
（`_interval` = 1187）があるため Text 等へ写さない。

- **値表現**: `ArrayValue::Interval(Vec<Option<Interval>>)`。要素は月・日・マイクロ秒を独立に持ち、派生 `PartialEq` は
  生の三要素の一致（codec の往復用）。SQL の等価はスカラー INTERVAL と同じ正規化キー（1 か月 = 30 日。
  `interval_cmp_key`）で判定する。
- **行内表現**: 要素ごとに固定幅 16 バイト（`months: i32 LE`・`days: i32 LE`・`micros: i64 LE`）。encode・decode の
  両方で番兵（±infinity の予約値）を `Invalid` で拒否する。行バイトと content hash は生の三要素のまま
  （`1 mon` と `30 days` は別バイト・別ハッシュ。`datetime/interval.rs` の契約どおり）。
- **カタログ param**: `interval,<max_len>`（2 次元以上は末尾に `d<N>`）。既存の型の param は 1 バイトも変えない。
- **凍結タグ**: 一意キーの要素タグ・正準序数・content hash の要素型タグはいずれも **17**（`constraint.rs` が TIMESTAMPTZ・
  INTERVAL 用に予約していた番号のうち INTERVAL 側。既存値は振り直さない）。永続されない `kind_ordinal` は 19、
  `ALL_KINDS` は 20 件、`WireType::ALL` は 41 件。
- **正規化等価**: `equality_payload`（UNIQUE キー・集合演算・宣言的フィルタが経由する）は要素ごとに
  `interval_cmp_key` の i128 BE 16 バイトを積む。保存側（`ArrayRef`）は値へ復号してから同じ関数で正準化するので
  新規値と既存行の経路は一致し、`{1 mon}` と `{30 days}` は UNIQUE で `23505` になる。`array_ops` の比較キーも
  `Key::Interval(i128)` で、`=`・`<>`・`@>`・`<@`・`&&`・`ANY`／`ALL` がスカラーと同じ意味になる。
- **テキスト**: 出力は `format_interval`（IntervalStyle=postgres）を `array_out` の引用規則で包む
  （`{"1 day",NULL,"1 mon 02:00:00"}`）。入力は列束縛と同じ `bind_datetime_literal`（書式不正 `22007`・
  フィールドあふれ `22015`・範囲外 `22008`・`infinity` `0A000`）。
- **SQL 表層**: CREATE／ALTER ADD COLUMN・INSERT・UPDATE・UPSERT・列 DEFAULT・配列リテラル・`ARRAY[...]` 構築子・
  添字（`interval`）・スライス・`CAST(... AS interval[])`・`array_agg(<interval 列>)` を受理する。整数配列から
  `interval[]` への CAST は規則表の `×`（`42846`）のまま。
- **fail-closed の面**: `INTERVAL(p)[]`・フィールド制限付き（`INTERVAL YEAR TO MONTH[]` 等）は構文段で `0A000`。
  `interval[]` を含む集合演算は scalar INTERVAL と同じ側に置いて `0A000`。`array_agg(DISTINCT／ORDER BY <interval>)` は
  スカラーの式キー並べ替えが未対応のため `0A000`。ALTER COLUMN TYPE による要素型変更は拡張しない。
- **wire**: `WireType::IntervalArray`（OID 1187・`_interval`。typmod は -1）。バイナリ形式は対象外のまま（`0A000`）。
  Parse で 1187 を宣言した場合も `0A000`。NoSQL（HTTP）の型名は `interval[]`、要素は `"1 day"` の JSON 文字列。
- **据え置いた面（対象外）**: 配列のバイナリ形式（TABLE-35 (4)・WIRE-14）、`INTERVAL(p)[]`・フィールド制限付き配列、
  集合演算（スカラー INTERVAL の解禁に合わせる）。

## Issue #3233 追記（`TIMESTAMPTZ[]` の受理）

親 #3228・TABLE-14・TABLE-35・TABLE-33 のポインタ。#3232 と同じ手順で、`TIMESTAMPTZ[]`／`TIMESTAMPTZ[n]`／
`TIMESTAMP WITH TIME ZONE[]` を専用の要素型 `ArrayElemType::TimestampTz` として受理した（別 OID の
`_timestamptz`=1185 を公告するため `Timestamp` へは丸めない）。Issue #1574 で拒否していた形の反転。
`TIME[]` との本質的な違いは、**テキスト出力がセッション TimeZone に依存する**こと。

- **値表現**: `ArrayValue::TimestampTz(Vec<Option<i64>>)`。UTC 起点のマイクロ秒で、スカラー `Value::TimestampTz` と
  同じ。範囲は `validate_timestamptz_micros` に従い、変換点（配列リテラル・CAST・`ARRAY[...]`・`array_agg`・NoSQL の
  JSON 束縛）の範囲外は `22008`、書式不正は `22007`、未知の TZ 名は `22023`（スカラー `TIMESTAMPTZ` と同じ契約）。
- **行内表現**: 固定幅 8 バイト LE（`Timestamp`・`Time` と同形）。encode・decode の両方で範囲を検証し、範囲外は
  Invalid で fail-closed。
- **凍結値（新規採番。既存値は振り直さない）**: カタログ param のタグ `timestamptz`、`constraint::array_elem_tag` と
  `canonical_parts` の序数と content hash の要素型タグはいずれも 16（0x40 の次元マーカー未満）。
- **入力の TZ 解釈**: 配列リテラルの各要素はスカラー列と同じ `bind_datetime_literal` を通り、offset 無しの要素は
  セッション TimeZone で解釈する。UTC 起点で保存するため、行内表現・一意キー・content hash は TimeZone に依存しない。
- **出力の TZ**: engine に `ArrayValue::to_pg_text_in_tz`・`to_pg_text_bounded_in_tz` を追加した。既存の
  `to_pg_text`・`to_pg_text_bounded` は UTC で委譲するため、他の要素型の出力はバイト単位で不変。

  | 出力面 | 使う TimeZone |
  | ------ | ------------- |
  | wire の DataRow（簡易・拡張）・COPY TO | 接続のセッション TimeZone（スカラー `timestamptz` と同じ） |
  | `CAST(<timestamptz[]> AS text)`・`array_to_string` | 評価時のセッション TimeZone |
  | 定数畳み込み（再 parse で往復）・論理ダンプ | UTC 固定（offset 付きで出すため、どの TimeZone でも同じ瞬間へ往復する） |
  | NoSQL（HTTP）応答 | UTC 固定（TABLE-33 (5)。HTTP 面はセッション TimeZone を持たない） |

- **wire**: `WireType::TimestampTzArray`（OID 1185・typlen -1・`_timestamptz`）。テキスト形式のみで、バイナリは
  従来の配列と同じく `0A000`。Parse で 1185 を宣言した場合は従来どおり `0A000`。NoSQL の
  `element_type: "timestamptz"` も受理し、要素は JSON 文字列のみ（それ以外は `42601`）、応答の型名は `timestamptz[]`。
- **副次的に受理した面**: 要素がすべて timestamptz の `ARRAY[...]`（timestamp との混在は `42804`）、timestamptz 列の
  `array_agg`、`CAST(... AS timestamptz[])`（text 配列からは要素ごとの io 変換、整数配列からは規則表どおり `42846`）、
  添字（結果型 timestamptz）・スライス、timestamptz 左辺の量化比較、`TIMESTAMPTZ[] UNIQUE`（キーは UTC マイクロ秒の
  ため、異なる offset で書いた同じ瞬間は `23505`）。
- **据え置いた面**: `TIMESTAMPTZ(p)[]` はスカラー `TIMESTAMPTZ(p)` が未対応のため `0A000` のまま。`ALTER COLUMN TYPE`
  の配列要素型変更は既存の配列どうしの判定に従い拡張しない（fail-closed）。スカラー `TIMESTAMPTZ` の UNIQUE／PRIMARY
  KEY／FK は変更なし。
- **対象外**: 配列のバイナリ形式（TABLE-35 (4)・WIRE-14。対応しない）。VARCHAR・INTERVAL・BIT の各要素型は #3231・
  #3234・#3235。

## Issue #3258 追記（LIKE の量化形）

`<式> [NOT] LIKE|ILIKE ANY|SOME|ALL (<配列式>)` と `~~` 系演算子（TABLE-35・SQL-9 のポインタ）は
`Expr::Quantified` の演算子型を `QuantifiedOp` へ広げて受理する。設計は
[like-wildcard-patterns.md](like-wildcard-patterns.md) の「実装メモ（Issue #3258）」を参照。
