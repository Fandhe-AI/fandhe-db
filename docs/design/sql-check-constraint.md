# `CHECK` 制約（TABLE-16・TASK-204、Issue #906）

## 概要

`CREATE TABLE` に列制約・表制約として `CHECK` を宣言し、すべての書き込み経路
（SQL 表層・明示トランザクション・COPY・NoSQL・ファイル形 INSERT・Rust API）で
書き込み時に検査する。違反行を含む文全体を `23514` で副作用ゼロのまま拒否する
（`ErrorClass::CheckViolation`）。`PRIMARY KEY`（#903）・NOT NULL/DEFAULT（#904）・
UNIQUE（#905）の機構（`constraint` モジュールの単一検査点・カタログの版管理）の
上へ配線している。

## 受理する構文

```text
CREATE TABLE <table> (
  <col> <type> [CONSTRAINT <name>] CHECK (<述語>),  -- 列制約
  ...
  [CONSTRAINT <name>] CHECK (<述語>)                -- 表制約
)
```

`CHECK`／`CONSTRAINT` は `sql::lexer::Keyword` へ含めず、`CREATE`／`SET` 等と
同じ方針で構文上のこの位置のみ文脈的キーワードとして照合する
（`sql::allowlist::Parser::peek_check_clause_start`）。

- 列制約 `CHECK` は他の列制約（`NOT NULL`／`DEFAULT`／`UNIQUE`／`PRIMARY KEY`）の
  後ろに 0 個以上置ける。表制約は列リスト中の任意位置に置ける（列を追加しない
  ため、列数上限〔256〕の位置非依存な判定には影響しない）。
- 件数上限 `MAX_CHECK_CONSTRAINTS_PER_TABLE`（32）超過は `Vec` へ積む前に `54000`。

**曖昧さの排除（PR レビュー指摘 Medium の是正）**: `CREATE TABLE` の列名
`check`／`constraint` は予約語として `42601` で拒否する（PostgreSQL でも両語は
予約語。`ALTER TABLE ADD COLUMN` の予約列名も同じく揃える）。これにより列リスト要素先頭の `CHECK (`／`CONSTRAINT` は常に制約宣言の
開始として扱える。加えて、制約名が列型キーワード（`TEXT`／`VECTOR`。
`CREATE_TABLE_COLUMN_TYPE_KEYWORDS`）と一致する場合も `42601` とする。
`CREATE TABLE t (constraint TEXT CHECK (body = 'a'), body TEXT)` のように
「列 `constraint` の定義」とも「制約名 `TEXT` の表制約」とも読める入力は、
どちらの解釈でも黙って受理されず必ず拒否される（旧実装は後者として受理し、
列 `constraint` を黙って消した別スキーマを作っていた）。

## D1. 述語文法 = `WHERE` 述語文法（AND 連結）

`CHECK` の本体は `sql::allowlist::Parser::parse_check_body`（`parse_where` と
同一の文法。唯一の違いは `)` を境界トークンとして扱う点）で解析する。束縛は
`sql::parser::bind_check_predicates`（`sql::parser::bind_where_predicates` と
束縛経路〔`bind_where_predicates_recursive`〕を共有する CHECK 専用の薄い
ラッパー。空の `UdfRegistry` で呼び、セッションの UDF を解決させない）で行う
ため、評価器は完全に既存のものを再利用する（第 2 の実装を作らない）。

**受け付ける `IN`／`BETWEEN`／`IS [NOT] NULL`（Issue #3244・TABLE-16・SQL-24 ポインタ）**:
列を左辺にとる `IN`（文字列・数値）・`NOT IN`・`BETWEEN`（数値・型付きリテラル）・
`NOT BETWEEN`・`IS NULL`・`IS NOT NULL` を受理する。数値の `IN`／`BETWEEN` は WHERE と同じ展開で
保持・永続化する（`n IN (1, 2)` は `(n = 1 OR n = 2)`、`n BETWEEN 1 AND 3` は
`n >= 1 AND n <= 3` として保存される。PG も `BETWEEN` は展開して保存する）。この展開で生じる
`Or` は許可し、`reject_forbidden_elements` は各分岐へ再帰して `visible()`・非組み込み関数・
サブクエリが分岐に隠れても拒否する。利用者が書いた `OR`・`NOT` も受理済みで
ある（#3243）。

**数値列の式参照（Issue #1075・TABLE-16 ポインタ）**: `sql::udf_call::
bind_expr_in` の `Expr::Ident` 分岐は、束縛環境の列参照ポリシー
（`ColumnRefPolicy`）に応じて INTEGER/BIGINT/REAL/DOUBLE 列の式内参照を許可
する。`WHERE`／`SELECT`／Describe 系の汎用式束縛（`bind_expr`。常に
`ColumnRefPolicy::IdAndVectorOnly`）は挙動を変えず、`CHECK` の式述語束縛
（`bind_check_predicates`。`ColumnRefPolicy::AllowNumericColumns`）だけが
数値列の算術・比較（`CHECK (qty > 0)` 等）を受理する opt-in 拡張であり、
汎用の `WHERE`／`SELECT` へ数値列の式参照を広げるレーン A は依然として
別 Issue の対象（未起票）。TEXT/BOOLEAN/DATE/NUMERIC 等の他の列型は
ポリシーに関わらず引き続き拒否される。CREATE TABLE の SQL 表層は現状
TEXT／VECTOR／INTEGER／BIGINT 列のみ宣言できる（REAL/DOUBLE 列は Rust API
経由に限る）。

**禁止要素**（`sql::check_constraint::reject_forbidden_elements`。`42601`）:

- `visible()`（`WherePredicate::PredicateCall`）: RLS 文脈に依存し、CHECK の
  参照可能範囲（テーブル列と `id` のみ）を破るため。
- 組み込み関数以外の `Expr::Call`（セッション UDF・WASM UDF・未知関数）:
  空の `UdfRegistry` で束縛すると「未知の関数」（`42883`）へ丸まってしまい
  CHECK の禁止要素として区別できないため、束縛より前に検出する
  （`sql::udf_call::is_builtin_function_name`）。

## D1. 三値論理（SQL 標準・PostgreSQL 準拠）

CHECK が違反になるのは述語が FALSE のときだけで、UNKNOWN（NULL）は通過させる
（Issue #3242。TABLE-16・SQL-24・SQL-26 のポインタ）。評価は述語木
（AND の連言と入れ子の `OR` 群）を Kleene の三値論理で行う
（`sql::where_tree::BoundConjunction::eval_three_valued`）。

- 葉の評価器は WHERE と共有する（宣言的フィルタは `MetadataFilter::eval`、式は
  `ExprProgram::eval`。第 2 の葉評価器を作らない）。WHERE 側の二値 `matches` は
  UNKNOWN の葉で打ち切るため、三値版は別メソッドとして並べ、WHERE 側の評価順・
  エラー順序は変えない。
- 連言は `metadata_filters` → `expr_filters` → `or_groups` の順に評価し、FALSE で
  打ち切る。UNKNOWN は記録して評価を続ける（旧評価と同じ順序のため、許可形の
  合否・違反した制約名・式評価エラーの `wire_code` は置換前後で一致する）。
- 「列が NULL なら合格」という列単位の短絡は持たない。NULL は葉へ渡して評価する
  （`IS NULL`／`IS NOT NULL` などを正しく扱うための前提）。
- 非 NULL の値に対して葉が UNKNOWN になる場合（型不一致・壊れた格納値）と、列
  インデックスが復号範囲外の場合は、合格にも `23514` にもせず `Internal`（`XX000`）
  で拒否する。UNKNOWN＝合格にすると黙って通り、FALSE に写すと `NOT` を付けたとき
  TRUE へ反転し得るため。単一検査点からは到達しない不変条件違反で、旧実装は
  型不一致を `23514` にしていたが、正常な入力の結果は変わらない。
- 式が Bool／NULL 以外を返した場合も `XX000`。式評価エラー（0 除算等）は元の
  `wire_code` のまま透過する（D1'）。
- `bind_check_predicates` が返す `OR` 群は捨てずに保持し、`column_mask` へ
  再帰的に反映する（マスク漏れはマスク外＝NULL 扱いで合格する fail-open）。
  `IN`／`NOT IN`／`BETWEEN`／`IS [NOT] NULL` は #3244 で解禁した（下記）。
- **`OR`・`NOT` の受理（Issue #3243）**: 構文段の拒否（`OR`・`NOT (...)`・裸の
  `NOT <式比較>`）を外し、WHERE と同じ経路へ流す。否定は構文段の `negate_conjunction`
  （De Morgan・演算子反転。Kleene の三値論理でも厳密に成り立つ）で葉まで押し下げ、
  束縛木（`BoundConjunction`／`BoundOrGroup`）に `Not` 節点を足さない。したがって
  第 2 の評価器は作らず、`Truth::not` は葉の宣言的フィルタ（`FilterOp::Not`）の内側で
  既に効いており、群の上に Not を置く経路は不要（#3242 の申し送りへの回答）。例:
  `NOT (a = 0)` は `a < 0 OR a > 0`、`NOT (a = 0 OR b = 0)` は連言 `[NOT a = 0, NOT b = 0]`、
  `<>`／`!=` も同様に脱糖する。表示・永続形は正規化テキストで、往復一致は
  `build_check_constraint` が検証する（カタログ版の変更なし。旧バイナリが新形式の述語を
  読むと `compile` が `XX000` で fail-closed になるため、ダウングレード時は注意）。
  `reject_forbidden_elements` は `OR` の各分岐・`NOT` の内側へ再帰し（ワイルドカードなしの
  `match`）、UDF・`visible()`・式左辺の LIKE が紛れて通る経路を作らない。
- **NULL の扱い（#3244）**: `IS NOT NULL` だけが NULL を違反にする。`IN`／`NOT IN`／
  `BETWEEN`／`NOT BETWEEN` は NULL で UNKNOWN になり合格する。`IS NULL` は非 NULL を違反にする。
- **依存列の OR 網羅（Issue #3243）**: `referenced_column_names` は `OR` 群の内側
  （脱糖された `NOT (n = 0)`・`n <> 0` を含む）の列も依存列に含める。取りこぼすと
  `DROP COLUMN` の依存検査・`RENAME COLUMN` の追随・`ALTER COLUMN TYPE` の再計算を
  すり抜け、CHECK を黙って壊す（fail-open）ため。
- `VECTOR` 列を参照する式は、その行の embedding が NULL（`dim == 0`）なら
  `ExprProgram::eval` が NULL（UNKNOWN）を返す（`ExprStep::PushVector`）。

## D1'. 数値列比較の評価規則（Issue #1075・TABLE-16 ポインタ）

- **NULL**: 参照している数値列のいずれかが NULL なら、その連言は UNKNOWN
  になり違反にしない（D1 の三値論理を式にも一様に適用する。既存の宣言的
  フィルタ・`VECTOR` 列参照と同じ規則）。
- **非有限値**: 格納値としての NaN/±∞ は `row_codec` が encode 時にも decode
  時にも拒否するため実際には到達しない。評価の途中で生じる非有限値
  （オーバーフロー）・0 除算（例: `CHECK (100 / qty > 1)` で `qty = 0`）は、
  既存の評価器契約どおり `Err` になり、`TenantWriteError::
  CheckEvaluationFailed`（詳細はクライアントへ返さない）で書き込みを拒否する
  （違反〔`23514`〕に丸めない・黙って通過もさせない）。**オーナー判断
  （2026-09-28・Issue #1075）**: `wire_code` は `XX000` 固定ではなく、通常の
  式評価（`WHERE`／`SELECT` と共有する `sql::expr_program::ExprProgram`・
  `sql::udf_call::apply_scalar_op`）と同じ分類で返す（0 除算は
  `SqlSurfaceError::DivisionByZero` すなわち `22012`、非有限値は
  `SqlSurfaceError::NumericOutOfRange` すなわち `22003`。Issue #1163 で是正）。旧実装は
  `sql::check_constraint::CompiledChecks::enforce` が評価エラーの種別を
  区別せず一律 `XX000` へ丸めていたため是正した（D4 参照）。PostgreSQL と
  同様、CHECK 評価中のエラーは制約違反ではなく式評価エラーとして扱う。
- **精度**: `BIGINT` の絶対値が `2^53` を超える値は `f64` で正確に表現できない
  ため拒否する（`id`（`id_as_finite_scalar`）と同じ境界。黙って丸めて誤った
  判定をしない）。`wire_code` は通常の式評価と同じ `22003`
  （`sql::udf_call::numeric_scalar_from_ref` の
  `SqlSurfaceError::NumericOutOfRange`）になる。当初は `22000` だったが、
  オーナー判断（2026-10-02・Issue #1336・TABLE-16）で数値あふれと同じ `22003` へ
  是正した（拒否の判定境界は不変）。`INTEGER`／`REAL` は `f64` で常に
  正確に表現できる。
- **整数の算術**（Issue #4647）: 新しく作る制約は、文の条件・投影と同じ型付きの算術で
  検査する（整数どうしの `/` は 0 の方向へ切り捨て、`smallint`・`integer`・`bigint` の
  範囲を超えると `22003`。PostgreSQL 17 と同じ）。以前の版で作った制約は、作り直すまで
  `f64` で計算する（`3 / 2` は 1.5）。制約ごとの計算の版は
  [stored-definition-arithmetic.md](stored-definition-arithmetic.md)
- **既知の PostgreSQL との相違**（記録のみ）: `REAL` と小数リテラルの比較は `f32` を
  `f64` へ昇格した値で行う。単項マイナスがないため `CHECK (qty > -1)` は
  `42601` になり、`CHECK (qty > 0 - 1)` なら受理される。
- **エラーコード**: CHECK 用の新しい variant は追加していない（`SqlSurfaceError` を
  `TenantWriteError::CheckEvaluationFailed` がそのまま透過するのみ）。当初は
  通常式評価に追随して 0 除算も `22000` だったが、Issue #1163（SQL-26）で
  式評価器側を `22012`（0 除算）・`22003`（数値あふれ）へ是正し、CHECK も
  同じ評価器を共有するため自動的に追随した。

## D2. 永続化（カタログ v7）

`TableSchema` に非公開フィールド `checks: Vec<CheckConstraint>` を追加した
（`pub(crate) fn with_checks`／`checks()`。任意の SQL テキストを差し込めない
よう `pub(crate)` に留める）。

- `checks` が空なら既存の v2〜v6 とバイト完全一致（既存ゴールデンテストに
  影響しない）。1 件以上なら main の最新（v6。UNIQUE）の次の `v7` で書く。
  v7 は v6 の上位集合で、`pk:` 行（主キー未宣言なら空）・6 フィールドの列行・
  `uniq:<n>` セクション（v7 に限り `n == 0` を許容）の後ろに `checks:<N>` 行
  （`N >= 1`）+ N 行の `check:<name>:<col1,col2,...>:<hex(predicate_sql)>` を
  追記する（`encode_check_section`／`parse_check_section`）。v2〜v7 は互いに
  排他な正規形（`checks:0` の v7 は形式の一意性違反として拒否）。
- 述語テキストは hex エンコードし、区切り文字・改行・引用符との衝突を避ける
  （`DEFAULT` の符号化と同じ `hex_encode_byte`／`hex_decode` を共有。依存
  追加なし）。
- デコードは fail-closed（件数上限 → 行形状 → 識別子検証 → 参照列数上限 →
  hex 長上限 → hex 検証 → UTF-8 検証の順。参照列の実在・制約名の一意性・
  空述語は `validate_schema` が再検証）。確保は宣言件数（上限検査済み）の
  範囲に限る。
- 上限（実装既定値）: `MAX_CHECK_CONSTRAINTS_PER_TABLE`＝32、
  `MAX_CHECK_PREDICATE_SQL_LEN`＝4096 バイト、
  `MAX_CHECK_REFERENCED_COLUMNS`＝32。式ノード数・深さは既存の
  `MAX_EXPR_NODES`／`MAX_EXPR_DEPTH` を再利用する。
- **正規化レンダリング**（`sql::check_constraint::render_predicates`）:
  `WherePredicate` から SQL テキストへ変換する。算術部分式（`Expr::Binary`）
  は常に丸括弧で囲み、木構造に依存しない一意な往復を保証する。文字列
  リテラルは `'` を `''` にエスケープする。**生の SQL 原文は保存しない**。
  DDL 時に `lex → parse(render(x)) == x` の往復一致を検証し、不一致なら
  `42601` で拒否する（キーワードと衝突する識別子など、往復できない入力を
  永続化しないためのガード）。

`ENUM` 型の依存判定（`catalog_value_references_enum_type`。完全デコードを
経由しない軽量テキストスキャナ）も v7 形式を認識するよう拡張した——認識
しないと `CHECK` 制約を持つすべてのテーブルで `DROP TYPE`／`ALTER TYPE` の
依存判定が無関係に `CorruptSchema` へ倒れてしまう。`uniq:` と同じく、行数を
読み飛ばすだけでなく共有パーサー `parse_check_section` で構造を検証し、参照列の
実在・制約名の一意性も確認する（壊れたセクションを持つ値を本関数だけが
「依存なし」に丸めないため）。

## D3. 単一の検査点（`constraint::enforce_row_constraints_in_txn`）

- `CompiledChecks::compile(schema)`: `schema.checks()` が空なら `None`
  （CHECK の無いテーブルはオーバーヘッドゼロ）。各 `predicate_sql` を
  再パース → 禁止要素検査 → `bind_where_predicates` の順で処理し、宣言的
  フィルタは `MetadataFilter`、式フィルタは `ExprProgram::compile` した形で
  保持する。永続化済みの CHECK が再束縛に失敗した場合（カタログの手書き
  改変・実装不整合による漂流）は `TenantWriteError::Catalog(CorruptSchema)`
  （`XX000`）で書き込みを拒否する（スキップしない。fail-closed）。
- `CompiledChecks::enforce(schema, id, embedding, metadata)`:
  `row_codec::scan_scalar_columns_masked` で参照列だけを借用デコードし
  （Issue #350 と同じ必要列限定デコード）、三値論理（D1）で評価する。最初の
  違反で `TenantWriteError::CheckViolation { constraint }` を返す。

**呼び出し位置**: main の一意性制約（#903・#905）と同じ単一の検査点
`constraint::enforce_row_constraints_in_txn` に統合した。`tenant.rs` の全書き込み
関数（`insert_row_unchecked`／`insert_rows_unchecked`／`insert_typed_row_unchecked`／
`insert_typed_rows_unchecked`／`upsert_typed_rows_unchecked`／`update_row_unchecked`／
`update_row_columns_unchecked`／`update_rows_where_unchecked`／
`replace_typed_rows_by_text_key`）は、台帳照合（`ledger::record_in_txn`）と行の
書き込みの**後**、テーブル世代 bump・commit の**前**に、書き込んだ行 id 集合を
渡してこの入口を呼ぶ。検査点は各行を同一 write トランザクション内で読み戻し、
書き込まれた最終値（UPSERT の `DO UPDATE`・UPDATE の SET 適用後の値を含む）に
対して `CompiledChecks::enforce` を評価してから、一意性検査
（`enforce_unique_keys_in_txn`）へ進む（CHECK を一意性より先に評価する。両方に
違反する行は `23514`。PostgreSQL と同じ順序）。

- 台帳照合が先に行われるため、同一 `operation_id` の再送判定〔`23505`／
  `22023`〕が CHECK 違反より優先される。
- 違反時は `write_txn` を commit しないため、行・台帳・テーブル世代のいずれにも
  痕跡が残らない（同一 `operation_id` で正しい行を再送すれば成功する）。複数行
  文（複数行 INSERT・COPY・述語つき UPDATE・ファイル形 INSERT）は 1 行でも違反
  すれば全体が未反映のまま拒否される。
- 明示トランザクション（SQL-31・TASK-221）中の書き込みは `WriteTarget::InTxn` が
  共有 write トランザクションを渡すため同じ検査点を通る。違反文は `23514` で
  トランザクションを `Failed` へ遷移させ、ROLLBACK 後は先行文の行も残らない。
- 旧実装（main 取り込み前）は各書き込みシームで「行を書き込む前」に個別検査し、
  Rust API の生 `RowInput` 経路（`insert_row_unchecked` 等）を「非構造化
  metadata 契約」を理由に対象外としていた。main 側で一意性検査が同経路にも
  `row_codec::scan_scalar_columns_masked` を適用する契約になったことを受け、
  単一検査点への統合で生 `RowInput` 経路も検査対象になった（CHECK を持つ
  テーブルに正規レイアウトでない metadata を書くと、デコード失敗として
  fail-closed に拒否される）。

## D4. エラー契約

- `ErrorClass::CheckViolation`（`23514`。main〔#908 の索引 DDL を含む〕統合後の分類数 30 → 31）。
- `TenantWriteError::CheckViolation { constraint }` → `23514`。
  `TenantWriteError::CheckEvaluationFailed(SqlSurfaceError)`（式評価自体の
  失敗。0 除算・`BIGINT` 精度超過等）→ **オーナー判断（2026-09-28・
  Issue #1075）で是正**: 内側に保持する `SqlSurfaceError`（`CompiledChecks::
  enforce` が `ExprProgram::eval` から受け取った値）をそのまま
  `error_class()`／`wire_code()` へ委譲する。旧実装は variant がエラー種別を
  保持せず一律 `XX000` へ丸めていた（値・詳細をクライアントへ渡さない契約
  自体は維持。`SqlSurfaceError::client_message()` が `Internal` を固定文言
  へ丸める既存の redaction 契約をそのまま使う）。
- `SqlSurfaceError::CheckViolation { constraint }` → `23514`
  （`sql::exec::map_write_error`・ファイル形 INSERT 用の `map_incremental_error`
  に写像アームを追加）。
- wire-server: `http::status::http_status` で `23514 → 409`（`UniqueViolation`・
  `DuplicateTable` と同じ「対象の状態と矛盾する」区分）。NoSQL API doc
  （`crates/wire-server/docs/nosql-api.md`）の射影表へ行を追加した
  （`insert`／`update` op 経由で到達可能。`DuplicateTable`／`DuplicateColumn`
  とは異なり NoSQL の実要求からも到達する）。
- `Display`／`client_message` は制約名のみを含む固定文言
  （`new row violates check constraint "<name>"`）。行の値・id・テナントは
  一切含めない（security.md P0）。

## D5. DDL・ALTER との相互作用

- `CREATE TABLE` に加え、Issue #1068 で `ALTER TABLE ADD/DROP CONSTRAINT
  CHECK` に対応した（既存行の全テナント再検証つき。詳細は
  `docs/design/alter-table-check-constraint.md`）。
  `ALTER TABLE ADD COLUMN`（#900）で追加した列は既存の `CHECK` から参照
  されないため、既存制約の意味は変わらない。
- `alter_table_add_column`／`alter_table_widen_numeric_precision`：
  再エンコード時に `checks` を保持する（`decode_schema_with_resolver` →
  変更 → `encode_schema` の往復で自動的に保存される）。
- 依存列の収集は OR 群（数値の `IN`／`BETWEEN` の展開。#3244）の内側の参照列も含める
  （束縛済みの OR 群は評価側の列マスクと同じ `mark_scalar_column_mask`、未束縛の式述語は
  `Or` の分岐を再帰して識別子を集める。取りこぼすと `DROP COLUMN` の依存検査をすり抜ける）。
- 依存列（`CheckConstraint::columns`）は、宣言的フィルタの参照列に加え、式述語
  （組み込み関数の引数・算術式の内側を含む）が参照する列も集める（`vec_norm(embedding)`
  の `VECTOR` 列等。PR #1055 codex P1 の是正）。`ALTER TABLE` の依存検査は記録された
  依存列と、述語テキストからの再計算結果（`recompute_referenced_columns`）の両方で
  判定し、再計算に失敗した制約は依存ありとみなす（fail-closed）。書き込み時の
  コンパイルも記録が再計算結果を覆っていることを検査し、欠けていれば `XX000` で
  拒否する。
- `alter_table_drop_column`：CHECK が参照する列の削除は
  `CatalogError::DependentObjectsStillExist` で拒否する（PostgreSQL は制約を
  自動削除するが、制約を黙って弱める経路を作らないよう安全側に倒す）。
- `alter_table_widen_numeric_precision`：CHECK が参照する NUMERIC 列の精度拡大は
  同様に拒否する（`DependentObjectsStillExist`。意味不変の論証が無いため安全側）。
  NUMERIC 以外の列に対しては `IncompatibleTypeChange`（型互換性判定が先）。
- `ALTER COLUMN TYPE` の拡大変換（Issue #1427）：CHECK 参照列でも
  `INTEGER`→`BIGINT`・`REAL`→`DOUBLE PRECISION` は受理する。式評価の列参照は
  `f64` へ揃えられ（INTEGER 値・REAL 値はともに無損失）、算術・比較・0 除算
  （`22012`）・非有限（`22003`）の規則が列型に依存しないため、既存値の評価結果は
  変わらない。加えて同一 txn 内で変更列を参照する CHECK を新スキーマで再コンパイルし、
  全テナント・全可視性の既存行を再検証する（違反は `23514`、評価エラーは透過、
  拒否時は commit しない）。
- 新しい述語形の追随（Issue #3245）：`IN`／`NOT IN`／`BETWEEN`／`IS [NOT] NULL`／`OR`／`NOT`
  の `ADD CONSTRAINT` 再検証・`RENAME COLUMN`・`ALTER COLUMN TYPE` は、三値評価（Issue #3242）
  と同じ経路で全テナント・全可視性の既存行を再検証する（UNKNOWN は合格、`IS NOT NULL` だけが
  NULL を違反にする）。述語形の走査（`reject_vector_family_null_tests`・`referenced_column_names`
  の内部走査・`normalize_session_local_predicates`）はワイルドカード腕を使わず variant を列挙し、
  述語形の追加時の追随漏れをコンパイルエラーにする。`referenced_column_names` が宣言的な葉で
  列名を重ねて push しないのは、束縛済みフィルタと OR 群が依存列を収集するため（記録列の網羅
  検査と順序を変えない）。束縛できない型変更（INTEGER→TEXT 等）は `XX000` ではなく束縛エラー
  （`42883`・`22000`）で拒否され表は変わらない。
- 索引宣言（TASK-206・INDEX-7、Issue #908）との関係: `alter_table_drop_column` は
  削除列を含む索引宣言を同一 write トランザクションで掃除するが、CHECK 参照列の
  拒否はその掃除より前に判定し commit しないため、拒否時は索引宣言も一切変わら
  ない（CHECK 参照列を含む索引宣言は残る）。参照しない列の削除では従来どおり
  その列を含む宣言だけが掃除される。
- 列名 `check`／`constraint` の予約は `CREATE TABLE`／`ADD COLUMN` の列宣言の
  曖昧さを排除するためのもので、`CREATE INDEX ... (<col>, ...)` の列指定には
  適用しない（列指定は既存列名の参照のみで曖昧さが無く、SQL 表層からはこれらの
  名前の列を作れない）。
- `DROP TABLE` → 同じ名前で CHECK なしのテーブルを再作成した場合、旧制約は
  残らない（同一のカタログ値のため自動的に消える）。

## 対象外（申し送り）

- #3244 で fail-closed のまま残す形（拒否固定テストは `intentional:` でこの節を指す）。
  - 式を左辺にとる `IN`／`BETWEEN`／`IS NULL`（`n + 1 IS NULL` 等。`42601`。評価経路の保証範囲外）。
  - TEXT 列の `BETWEEN`（束縛段が TEXT 範囲を受け付けず `22000`。CHECK は範囲書き換えを行わない）。
  - 数値列 × 文字列要素の `IN`（`n IN ('1', '2')`。書き換えは WHERE 文脈だけで `22000`）。
  - `HALFVEC`／`INT8VEC`／`SPARSEVEC` 列の `IS [NOT] NULL`（各列型の Issue が固定した拒否で `42601`。
    `build_check_constraint` と `CompiledChecks::compile` の列型ガード）。
  - 受け皿 Issue は無い（対応しない判断。要否は別途判断）。
- レーン A（`WHERE`／`SELECT`／集計での INTEGER/BIGINT/REAL/DOUBLE 列の式
  参照。未起票）。`CHECK` は Issue #1075 で `ColumnRefPolicy::
  AllowNumericColumns` による opt-in 拡張として対応済みだが、汎用の
  `WHERE`／`SELECT` への拡大は別 Issue の対象。
- `CREATE TABLE` の列型へ `REAL`／`DOUBLE PRECISION` を追加すること
  （現状 SQL から宣言できる数値型は `INTEGER`／`BIGINT` のみのため、
  `REAL`／`DOUBLE` の `CHECK` は SQL 表層からは現状到達できず単体テストで
  担保する）。
- 単項マイナス・整数の
  切り捨て除算（数値列比較の評価規則。D1' 参照）。
- `qty > '5'`（INTEGER 列に文字列リテラルの `Compare` 形）の受理。
- `ALTER TABLE ADD/DROP CONSTRAINT CHECK` の `NOT VALID`／`VALIDATE
  CONSTRAINT` 形（Issue #1068 のスコープ外。同 Issue の設計ドキュメント参照）。
- NoSQL 表層の CHECK: `create_table` の CHECK は Issue #1199 で結線済みで、Issue #3246 で
  SQL と同じ拡張述語形（IN／BETWEEN／IS [NOT] NULL／OR／NOT／`<>`／LIKE）を受理する
  （[nosql-ddl-mapping.md](nosql-ddl-mapping.md)）。NoSQL での CHECK の ALTER（`alter_table` の
  add／drop constraint 相当）は受け皿 Issue なしの対象外のまま（要否は別途判断）。
- `CHECK` 参照列への `ALTER COLUMN TYPE`: 拡大変換・一般変換は再束縛と全行再検証つきで受理済み（Issue #1427・#1637）。カタログのみの変更（VARCHAR(n) の拡大等）で CHECK 依存がある場合は述語の意味不変を論証していないため `2BP01` のまま（意図的に維持）。
- `catalog.rs` の生書き込み API（`#[cfg(test)]` 限定・production では到達不能）は
  検査点を経由しない。Issue #1078 で、これら 3 API 自身が `CHECK` を含む制約付き
  テーブルへの書き込みを fail-closed に拒否するガードを追加したため、検査点を
  経由しなくても制約違反状態は作れない（一意性制約・FOREIGN KEY も同様）。

## 自動生成名と明示名の衝突（PR レビュー指摘 Low の是正）

`sql::check_constraint::validate_and_build` は、明示 `CONSTRAINT` 名を宣言位置に
関わらず先に全件確定し（明示名同士の重複は `42601`）、自動生成名
（`<table>_<col>_check`／`<table>_check`。衝突時は `_2`・`_3`… の接尾辞）は明示名を
**すべて**避けて決める。旧実装は自動生成名の解決時に「それまでに現れた名前」しか
見ていなかったため、自動命名の制約が同名の明示 `CONSTRAINT` より前に宣言されると
重複名のままカタログ検証へ進み、宣言順によって結果が変わっていた。現在は同じ
入力集合から常に同じ結果（受理なら同じ名前集合、重複なら同じエラー）になる。

## テスト

- `crates/engine/src/sql/allowlist.rs`（構文段。列制約・表制約・複数制約・
  `CONSTRAINT` 名・列名 `check`/`constraint` の予約・曖昧入力の拒否・上限超過・
  列数上限との独立性）。
- `crates/engine/src/catalog.rs`（v2〜v6 バイト不変・v7 往復・破損データの
  fail-closed 拒否〔`DROP TYPE` 依存判定を含む〕・ALTER 相互作用）。
- `crates/engine/src/sql/check_constraint.rs`（意味論検証・制約名の自動生成
  と衝突解決〔宣言順非依存〕・禁止要素・往復一致検証・`CompiledChecks` の
  compile/enforce・三値論理・数値列比較〔INTEGER/BIGINT/REAL/DOUBLE の
  合否・列マスク OR の fail-open 回帰ガード・BIGINT 精度超過・0 除算の
  fail-closed・数値列以外は引き続き拒否〕）。
- Issue #3244: `check_constraint.rs` の単体テスト（受理形の描画と往復一致・NULL を含む
  三値評価・OR 展開の依存列と列マスク・未対応形の `wire_code` 固定）、
  `tests/table_rls/table16_check_constraint.rs`（INSERT・UPDATE・`ALTER TABLE ADD CHECK`・
  DROP／RENAME COLUMN の依存）、wire-server の `wire_create_table.rs`（末尾 `;` 付き単独文）。
- Issue #3245: `sql_alter_table_check_constraint.rs`（新しい述語形の ADD 再検証・別テナント行・
  NULL の逆向きケース・エラー文言の非漏えい）、`sql_alter_column_type_check_columns.rs`
  （拡大・一般変換・CharFamily の ALTER TYPE）、`table16_check_constraint.rs`（RENAME 追随と再オープン）、
  `wire_create_table.rs`（末尾 `;` 付きの ADD CONSTRAINT・RENAME・ALTER TYPE）。
- Issue #3246: wire-server の `http/query/ddl.rs` 単体テスト（SQL とのパリティ行列・形の拒否の
  `wire_code`）、`tests/http_nosql/nosql13_ddl.rs`（NoSQL `create_table` の拡張述語形・三値論理・
  テナント越境・engine 拒否の SQL パリティ・末尾 `;` 付き SQL INSERT との混在）、
  `tests/table_rls/table16_check_constraint.rs`（拡張述語形の越境・RLS 述語名の `OR`／`NOT`
  への紛れ込み拒否・テナント列参照の `42703`）。
- `crates/engine/src/sql/where_tree.rs`（三値評価器。Kleene の真理値表・`OR`
  群の短絡と UNKNOWN の伝播・非 NULL で UNKNOWN の葉と範囲外 index の
  `Internal`）。`check_constraint.rs` には置換前の `enforce`（連言ごとの NULL
  短絡）を参照実装としてテスト内に残し、許可形の行列（NULL・充足・違反・境界値・
  UNKNOWN の後の評価エラー）で新旧の結果が一致することを差分テストで固定する。
- `crates/engine/src/sql/udf_call.rs`・`crates/engine/src/sql/
  expr_program.rs`（`ColumnRefPolicy`・`BoundExpr::ColumnRef` の束縛・
  評価差分テスト。既定ポリシーでの回帰確認を含む）。
- `crates/engine/tests/table16_check_constraint.rs`（結合テスト。単一行
  INSERT・複数行 INSERT・UPSERT〔`DO UPDATE`／`DO NOTHING`〕・単一行
  UPDATE・述語つき UPDATE・ファイル形 INSERT・COPY FROM・明示トランザクション・
  Rust API の生 `RowInput` 経路で `23514`・副作用ゼロ・台帳再送成功・永続化
  再オープン・CHECK と UNIQUE の評価順・曖昧な列定義の拒否・数値列 CHECK の
  宣言/永続化/再オープン後の継続検査・NULL 通過・0 除算（INSERT・UPDATE・
  `ON CONFLICT DO UPDATE` の各経路で通常の式評価と同じ SQLSTATE。オーナー
  判断 2026-09-28・Issue #1075。0 除算は Issue #1163 で `22012` へ是正）・`DROP COLUMN` 依存拒否・`WHERE` 側の
  既存拒否の非回帰を固定）。

## Issue #4365 追記: 行値の比較

- CHECK 本体に行値の比較（`CHECK ((a, b) < (3, 5))`・行値の `[NOT] IN`）を書ける。違反は `23514`、UNKNOWN は合格。成分の列は依存列に含まれる。詳細は `docs/design/row-compare-definition-contexts.md`。
