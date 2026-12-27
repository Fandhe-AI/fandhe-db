//! `ErrorClass` → HTTP ステータスの決定的射影（Issue #744。対象ビヘイビア ERR-4。
//! ポインタ: `docs/spec/05-tasks.md` TASK-180・`docs/spec/04-behavior/error-format.md`
//! ERR-4）。
//!
//! NoSQL 表層は SQL 表層とエラー契約（`wire_code`）を完全共有し、新規 `wire_code` を
//! 追加しない方針のもと、分類済みの [`ErrorClass`] を受け取って対応する HTTP ステータス
//! を返すだけの純関数を提供する。分類そのもの（どの失敗をどの `ErrorClass` に分類するか）
//! の決定にはここでは関与しない——上位層（要求パーサ・認証・SQL 表層の委譲結果）が
//! 既に `ErrorClass` を確定させたあとの写像のみを担う。
//!
//! 呼び出し元は後続 Issue（#745 の JSON エラー本文エンコーダ・#746 の応答エンコーダの
//! ステータス行）を想定する。

use engine::error_format::ErrorClass;

/// `ErrorClass` から HTTP ステータスコードへの決定的射影。
///
/// 「1 つの `wire_code`（＝ `ErrorClass`）→ 常に 1 つのステータス」の方向にのみ 1:1 で、
/// 逆方向（ステータス → `wire_code`）は 1:1 ではない（例えば 400 は複数分類が共有する）。
///
/// 外部状態・時刻・乱数を参照しない `const fn` の網羅 `match`。[`ErrorClass`] へ
/// variant が追加されるとこの `match` はコンパイルエラーになる（`#[non_exhaustive]`
/// を付けない設計方針。`docs/design/error-enum-non-exhaustive-policy.md`）。
/// `_` アームを置かないことは `#[deny(clippy::wildcard_enum_match_arm)]` によって
/// `make lint`（`-D warnings`）でも機械的に強制する。
#[deny(clippy::wildcard_enum_match_arm)]
pub const fn http_status(class: ErrorClass) -> u16 {
    match class {
        ErrorClass::AuthRequired | ErrorClass::AuthInvalid => 401,
        ErrorClass::ForbiddenTenantMismatch => 403,
        // `InvalidCursorName`（`34000`。WIRE-15・TASK-218）は NoSQL 表層の `op`
        // 語彙にカーソル操作が無く構造的に到達しないが、`ErrorClass` の網羅性
        // のため「対象が存在しない」という同じ意味論を持つ `TableNotFound`／
        // `RowNotFound` と同じ 404 へ寄せる。
        ErrorClass::TableNotFound | ErrorClass::RowNotFound | ErrorClass::InvalidCursorName => {
            404
        }
        // Issue #2225・SQL-68: PL/pgSQL の実行時エラー。NoSQL 表層から PL/pgSQL 関数を
        // 呼ぶ op は無く構造的に到達しないが、網羅性のため定める。`NoDataFound`（`P0002`）は
        // `RowNotFound` と同じ 404、他は入力・定義起因の拒否として 400。
        ErrorClass::NoDataFound => 404,
        ErrorClass::TooManyRows
        | ErrorClass::CaseNotFound
        | ErrorClass::FunctionExecutedNoReturnStatement
        // Issue #2227・SQL-70: `RAISE EXCEPTION`。NoSQL 表層は PL を直接呼べないが（トリガ経由の到達は
        // 本番結線の後続）、利用者の定義した関数が拒否した結果として 400 に写す。
        | ErrorClass::RaisedException => 400,
        // `DuplicateTable`（`42P07`。SQL-23・TASK-85、Issue #899）は
        // `CREATE TABLE` が指定したテーブル名の既存衝突であり、`UniqueViolation`
        // と同じ「対象が既に存在する」意味論のため同じ 409 とする。
        // `CheckViolation`（`23514`。TABLE-16・TASK-204、Issue #906）は書き込む
        // 行の値が宣言済み制約と矛盾するという `UniqueViolation` と同じ
        // 「対象の状態と矛盾する」意味論のため、同じ 409 とする（ERR-6）。
        // `ForeignKeyViolation`（`23503`。TABLE-17・TASK-205、Issue #907）も同じ
        // 意味論（参照整合性と矛盾する書き込み）のため 409 とする（ERR-6）。
        // `DuplicateOperationId`（`23505`。Issue #1180・ERR-6）は `UniqueViolation` と
        // `wire_code` を共有し、`code` ラベルでのみ区別するため 409 のまま。
        ErrorClass::UniqueViolation
        | ErrorClass::DuplicateOperationId
        | ErrorClass::DuplicateTable
        | ErrorClass::CheckViolation
        | ErrorClass::ForeignKeyViolation
        // Issue #1129・SQL-19・RECOVER-11: 分割実行 DML の部分完了（`VD001`）・取り消し
        // （`VD002`）。commit 済みのチャンクと矛盾する状態（再送で再開する対象の状態）の
        // ため `UniqueViolation` と同じ「対象の状態と矛盾する」意味論として 409 とする。
        // NoSQL 表層からも Issue #1130 で `update`／`delete` の分割実行修飾から到達可能
        // （本文は `data.committed`・`data.operation_id` 付き。`error_body::encode_partitioned`）。
        | ErrorClass::PartialCompletion
        | ErrorClass::PartitionedDmlCancelled => 409,
        ErrorClass::PayloadTooLarge => 413,
        ErrorClass::InternalError => 500,
        ErrorClass::FeatureNotSupported => 501,
        ErrorClass::ConnectionLimitExceeded => 503,
        // 明示トランザクション（SQL-31・TASK-221）の単一ライタ占有によるロック
        // 待ちタイムアウト。NoSQL 表層からは `insert`／`update`／`delete` op が
        // 待たされて到達しうる（一時的なサーバー側の輻輳として 503 に射影する）。
        ErrorClass::LockNotAvailable => 503,
        // TASK-333・Issue #2398・ERR-4・ERR-7: 直列化の失敗（`40001`）。対象の状態と矛盾する
        // 一時的な失敗で、`ROLLBACK` の後に最初から再試行してよいため 409 に射影する。
        // NoSQL の 1 要求は開始時に writer を取る暗黙トランザクションのため到達しない。
        ErrorClass::SerializationFailure => 409,
        // アドバイザリロックの循環（`40P01`）は再試行できる一時的な失敗として `40001` と同じ 409。
        // NoSQL 表層にはロック関数が無く到達しない。
        ErrorClass::DeadlockDetected => 409,
        // Issue #1934・ERR-6: 読み取り専用トランザクション内の書き込み（`25006`）。要求の状態が
        // 操作を許さないため 403 に射影する。NoSQL 表層にはトランザクション制御が無く到達しない。
        ErrorClass::ReadOnlySqlTransaction => 403,
        // Issue #1798・ERR-6: 協調的中断（`57014`）。サーバー側の都合で打ち切られた一時的な失敗として
        // `LockNotAvailable` と同じ 503 に射影する（HTTP 表層への到達経路は #1951 以降）。
        ErrorClass::QueryCanceled => 503,
        // TABLE-42・Issue #1664: 未実体化の MATERIALIZED VIEW の読み取り。対象の状態と
        // 矛盾する操作として 409（NoSQL 表層からは matview へ到達できないが網羅 match のため定義）。
        ErrorClass::ObjectNotInPrerequisiteState => 409,
        // 利用中の対象（`55006`）。`55000` と同じく対象の状態と矛盾する操作として 409
        // （NoSQL 表層からはロール DDL へ到達できないが網羅 match のため定義）。
        ErrorClass::ObjectInUse => 409,
        // TABLE-24・Issue #1690: SEQUENCE の上限・下限到達（`2200H`）は入力（採番の累積）起因の
        // 拒否として 400（`NumericOutOfRange` と同類）。
        ErrorClass::SequenceGeneratorLimitExceeded => 400,
        // TABLE-27・Issue #1713: SCHEMA 名の重複は `DuplicateTable` と同じ 409、呼び出し元テナントに
        // 無い SCHEMA は 404、予約名の指定は入力起因の 400（NoSQL 表層からは SCHEMA DDL へ到達
        // できないが、網羅 match のため定義）。
        ErrorClass::DuplicateSchema => 409,
        ErrorClass::InvalidSchemaName => 404,
        ErrorClass::ReservedName => 400,
        // TABLE-27・Issue #3286: 要素つき CREATE SCHEMA の別 SCHEMA 修飾（`42P15`）は入力起因の 400。
        ErrorClass::InvalidSchemaDefinition => 400,
        // TABLE-24・Issue #1695: GENERATED ALWAYS 列への明示値（`428C9`）は入力起因の拒否として 400。
        ErrorClass::GeneratedAlways => 400,
        // TABLE-43 (2)・Issue #1673: ビューの `WITH CHECK OPTION` 違反（`44000`）。書き込む行の値が
        // ビューの条件と矛盾する入力起因の拒否として 400（NoSQL 表層からはビューへ書けないため到達しない
        // が、網羅 match のため定義）。
        ErrorClass::WithCheckOptionViolation => 400,
        ErrorClass::ProtocolViolation
        | ErrorClass::UnsupportedSqlSyntax
        | ErrorClass::InvalidInput
        | ErrorClass::StringDataRightTruncation
        | ErrorClass::NumericOutOfRange
        // Issue #1163・SQL-26: 0 除算（`22012`）も入力値起因の拒否（`22000`／`22003` と同類）。
        | ErrorClass::DivisionByZero
        | ErrorClass::SubstringError
        // Issue #1907・SQL-65: `ln`／`log` の定義域外（`2201E`）も入力値起因の拒否。
        | ErrorClass::InvalidArgumentForLogarithm
        // Issue #1404・SQL-29・ERR-4: スカラーサブクエリの 2 行以上返却（`21000`）も入力起因の拒否。
        | ErrorClass::CardinalityViolation
        | ErrorClass::OperationIdContentMismatch
        // Issue #2304: `FLOAT(p)` の精度範囲外（`22023`）。入力値起因の拒否として 400。
        | ErrorClass::InvalidParameterValue
        // Issue #1546: `$n` の型を決められない（`42P18`）も入力起因の拒否として 400。
        | ErrorClass::IndeterminateDatatype
        // Issue #1869・SQL-35 (2)・ERR-6: 不正な再帰（`42P19`）。入力起因の拒否として 400。
        // NoSQL 表層には再帰 CTE を書く op が無く到達しない（`ErrorClass` の網羅性のため定める）。
        | ErrorClass::InvalidRecursion
        // Issue #1759: COPY 文の `$n`（`42P02`）も入力起因の拒否として 400。
        | ErrorClass::UndefinedParameter
        // Issue #2190: 照合の不一致（`42P21`）・照合を決められない（`42P22`）も入力起因で 400。
        | ErrorClass::CollationMismatch
        // Issue #1779: LIKE の不正エスケープ（`22025`）も入力起因の拒否として 400。
        | ErrorClass::InvalidEscapeSequence
        // Issue #1647・INDEX-10: 式索引の式の拒否（`42P17`・`42803`・`42P20`）も入力起因で 400。
        | ErrorClass::InvalidObjectDefinition
        | ErrorClass::GroupingError
        | ErrorClass::WindowingError
        // Issue #1889・SQL-64: フレーム句オフセットが負（`22013`）も入力起因で 400。
        | ErrorClass::InvalidPrecedingOrFollowingSize
        // Issue #1883・SQL-64: `nth_value` の第 2 引数が 0 以下（`22016`）も入力起因で 400。
        | ErrorClass::InvalidArgumentForNthValue
        // Issue #1884・SQL-64: `ntile` の引数が 0 以下（`22014`）も入力起因で 400。
        | ErrorClass::InvalidArgumentForNtileFunction
        // Issue #1821・SQL-59: グルーピングセットの上限超過（`54001`・`54011`）も入力起因で 400。
        | ErrorClass::StatementTooComplex
        | ErrorClass::TooManyColumns
        // Issue #1823・SQL-59: `GROUPING()` の引数上限超過（`54023`）も入力起因で 400。
        | ErrorClass::TooManyArguments
        | ErrorClass::CannotCoerce
        | ErrorClass::IndeterminateCollation
        // Issue #1599: `jsonb_build_object` の NULL キー（`22004`）も入力起因の拒否として 400。
        | ErrorClass::NullValueNotAllowed
        // Issue #2184: jsonpath 評価器の `2203x` 系は入力起因の拒否として 400（SQL 表層へは
        // `jsonb_path_*`〔#2185〕で配線済み。NoSQL 表層からは到達不能）。`22P05`（#2185）も同様。
        | ErrorClass::UntranslatableCharacter
        // Issue #2443: numeric バイナリ受信の外部表現不正（`22P03`）も入力起因で 400。
        | ErrorClass::InvalidBinaryRepresentation
        // Issue #1769: COPY binary のフレーム不正（`22P04`）も入力起因で 400。
        | ErrorClass::BadCopyFileFormat
        // Issue #1786: 正規表現パターンの構文誤り（`2201B`）も入力起因で 400（SQL 表層専用）。
        | ErrorClass::InvalidRegularExpression
        | ErrorClass::JsonSubscriptInvalid
        | ErrorClass::NonNumericJsonItem
        | ErrorClass::SingletonJsonItemRequired
        | ErrorClass::JsonArrayNotFound
        | ErrorClass::JsonMemberNotFound
        | ErrorClass::JsonNumberNotFound
        | ErrorClass::JsonObjectNotFound
        // Issue #2187: SQL/JSON 問い合わせ関数の `22034`／`22035`／`2203F` も入力起因の拒否。
        | ErrorClass::MoreThanOneSqlJsonItem
        | ErrorClass::NoSqlJsonItem
        | ErrorClass::SqlJsonScalarRequired
        | ErrorClass::MissingOperationId
        | ErrorClass::DatetimeFieldOverflow
        | ErrorClass::InvalidDatetimeFormat
        // Issue #1579: INTERVAL リテラルのフィールド値の範囲外（`22015`）も入力起因で 400。
        | ErrorClass::IntervalFieldOverflow
        // Issue #2021: BIT(n) 列への文字列のビット数が宣言長と異なる（`22026`）も入力起因で 400。
        | ErrorClass::StringDataLengthMismatch
        | ErrorClass::InvalidTextRepresentation
        // `DuplicateColumn`（`42701`。Issue #899）は `CREATE TABLE` の列リスト
        // 自体が不正という構文的な分類のため、他の 42xxx 系と同じ 400 とする。
        | ErrorClass::DuplicateColumn
        // Issue #1707・SQL-49・ERR-6: ON CONFLICT 対象の不一致（`42P10`）も入力起因で 400。
        | ErrorClass::InvalidColumnReference
        // Issue #1195・TABLE-22・ERR-6: 制約名重複（`42710`）。ERR-4 の「ERR-6 新設行は
        // 400」規則に従い、`DuplicateColumn` と同じ DDL 宣言不正の分類として 400
        // とする（`42P07` の 409 とはあえて揃えない）。NoSQL の `alter_table` は
        // ADD CONSTRAINT を持たず構造的に到達しないが網羅性のため射影を定める。
        // `CREATE TYPE` の型名重複（Issue #1405）も同分類（型 DDL は SQL 表層専用）。
        | ErrorClass::DuplicateObject
        // ERR-4・ERR-6（Issue #1364）: `ALTER TABLE ... ADD PRIMARY KEY` の主キー
        // 重複宣言（`42P16`）。`DuplicateObject` と同じ DDL 宣言不正の分類として 400。
        // NoSQL の `alter_table` は ADD CONSTRAINT を持たず構造的に到達しない。
        | ErrorClass::InvalidTableDefinition
        // TABLE-18・SQL-23・TASK-205（Issue #909）: `CREATE VIEW`／`DROP VIEW`
        // が新設する 2 分類（`DuplicateTable` は上で `UniqueViolation` と
        // 同じ 409 に既に分類済みのためここには含めない）。いずれも
        // クライアント入力（対象名・依存関係）に起因する拒否のため、既存の
        // SQL 構文エラー系と同じ 400 とする。
        | ErrorClass::DependentObjectsStillExist
        | ErrorClass::WrongObjectType
        // SQL-40（Issue #1965）: `GRANT`／`REVOKE` の不正な操作（`0LP01`）。NoSQL 表層に GRANT 相当の op は無く
        // 構造的に到達しないが、網羅性のためクライアント入力起因の拒否として 400 とする。
        | ErrorClass::InvalidGrantOperation
        // トランザクション状態エラー（SQL-31・TASK-221）は NoSQL 表層の `op` 語彙に
        // トランザクション制御が無く構造的に到達しないが、`ErrorClass` の網羅性の
        // ため他の `42601`／`22000` 系と同じ 400 へ寄せる。
        | ErrorClass::InvalidTransactionState
        | ErrorClass::ActiveSqlTransaction
        | ErrorClass::NoActiveSqlTransaction
        | ErrorClass::InFailedSqlTransaction
        // `InvalidSavepointSpecification`（`3B001`。SQL-69・Issue #1942）も NoSQL 表層には
        // トランザクション制御が無く到達しないが、クライアント側の状態誤りとして 400 に寄せる。
        | ErrorClass::InvalidSavepointSpecification
        // `NotNullViolation`（`23502`。TABLE-16・TASK-204、Issue #904）は
        // `wire_code` を共有する `MissingOperationId` と同じくクライアント側の
        // 入力不備であり 400 とする。
        | ErrorClass::NotNullViolation
        // TASK-206・INDEX-7・SQL-23（Issue #908）: 索引 DDL の対象不在（`42704`）・
        // 参照列不在（`42703`）。ERR-4 の射影規則（ERR-6 新設行は 400）に従う。
        // 索引 DDL は NoSQL 表層の `op` 語彙に無いが、`42704` は未登録 ENUM 型名
        // （`create_table`／`alter_table`。Issue #2306）から到達可能。`42703` は
        // 到達しないが `ErrorClass` の網羅性のため射影を定める。
        | ErrorClass::UndefinedObject
        | ErrorClass::UndefinedColumn
        // `InvalidForeignKey`（`42830`。TABLE-17・TASK-205、Issue #907）は
        // `FOREIGN KEY` 宣言（`CREATE TABLE`。NoSQL 表層の `op` 語彙に DDL が無く
        // 構造的に到達しない）の不正。ERR-6 新設行の射影規則に従い 400 とする。
        | ErrorClass::InvalidForeignKey
        // `DatatypeMismatch`（`42804`）は 2 つの発生源を共有する: `CASE`/
        // `COALESCE`/`NULLIF` の型不一致（SQL-26・Issue #921）と、集合演算の
        // 両辺の列数・列型不一致（SQL-29 (c)・RLS-10 (b)・TASK-213、Issue #929）
        // に加え、`INNER JOIN` の結合キー型不一致（SQL-28・RLS-10、TASK-212、
        // Issue #925）でも到達するようになった。いずれも NoSQL 表層の `op`
        // 語彙に対応する経路が無く構造的に到達しないが、`ErrorClass` の
        // 網羅性のため他の 42xxx 系と同じ 400 とする。
        | ErrorClass::DatatypeMismatch
        // `UndefinedFunction`（`42883`）・`DuplicateFunction`（`42723`）は ERR-6 の
        // 新設行で 400（Issue #1186）。`42723` は NoSQL に `CREATE FUNCTION` の op が
        // 無く到達しない。`42883` は `aggregate` op の `sum`／`avg` を DATE／
        // TIMESTAMP 列に指定すると到達する。式層の型不一致（`42804`）は SQL 表層
        // 専用で、NoSQL の filter レーンは `Leaf` しか組み立てないため到達しない。
        | ErrorClass::UndefinedFunction
        | ErrorClass::DuplicateFunction
        // `InvalidFunctionDefinition`（`42P13`。SQL-66、Issue #1916）も NoSQL に
        // `CREATE FUNCTION` の op が無く到達しない。網羅性のため 400。
        | ErrorClass::InvalidFunctionDefinition
        // `AmbiguousFunction`（`42725`。SQL-66、Issue #1917）も NoSQL に `DROP FUNCTION` の op が無く
        // 到達しない。網羅性のため 400。
        | ErrorClass::AmbiguousFunction
        // `AmbiguousColumn`（`42702`。SQL-28・RLS-10、Issue #924）は複数テーブル
        // 参照スコープでの非修飾列の曖昧解決。SQL 表層は `INNER JOIN`（Issue
        // #925）で到達可能になった。NoSQL 表層は JOIN 経路を持たないが、
        // `aggregate.sort` が出力名を複数一致で解決できない場合（例: 同名の既定
        // エイリアスになる `count(*)` と `count(<列>)` を併記した `count`）に
        // engine の共有リゾルバから到達可能（Issue #1270）。
        // `ErrorClass` の網羅性のため ERR-6 新設行の射影規則（400）を定める。
        | ErrorClass::AmbiguousColumn
        // `DuplicateAlias`（`42712`。SQL-53 (b)・Issue #3297）は結合 DML（`UPDATE ... FROM`／
        // `DELETE ... USING`）の公開名重複で、NoSQL 表層に該当する op が無く到達しない。網羅性のため 400。
        | ErrorClass::DuplicateAlias => 400,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 期待表を明示的に列挙し、`ErrorClass::ALL` との突き合わせで非 vacuous に検証する。
    /// `match` にアームを足したが期待表の更新を忘れた、という乖離を (a)(b) が検出する。
    const EXPECTED: [(ErrorClass, u16); 107] = [
        (ErrorClass::InvalidInput, 400),
        (ErrorClass::StringDataRightTruncation, 400),
        (ErrorClass::AuthInvalid, 401),
        (ErrorClass::AuthRequired, 401),
        (ErrorClass::ForbiddenTenantMismatch, 403),
        (ErrorClass::TableNotFound, 404),
        (ErrorClass::RowNotFound, 404),
        (ErrorClass::UniqueViolation, 409),
        (ErrorClass::DuplicateOperationId, 409),
        (ErrorClass::MissingOperationId, 400),
        (ErrorClass::PayloadTooLarge, 413),
        (ErrorClass::ConnectionLimitExceeded, 503),
        (ErrorClass::FeatureNotSupported, 501),
        (ErrorClass::UnsupportedSqlSyntax, 400),
        (ErrorClass::ProtocolViolation, 400),
        (ErrorClass::InternalError, 500),
        (ErrorClass::NumericOutOfRange, 400),
        (ErrorClass::DivisionByZero, 400),
        (ErrorClass::SubstringError, 400),
        (ErrorClass::InvalidArgumentForLogarithm, 400),
        (ErrorClass::DuplicateObject, 400),
        (ErrorClass::InvalidTableDefinition, 400),
        (ErrorClass::PartialCompletion, 409),
        (ErrorClass::PartitionedDmlCancelled, 409),
        (ErrorClass::CardinalityViolation, 400),
        (ErrorClass::OperationIdContentMismatch, 400),
        (ErrorClass::DatetimeFieldOverflow, 400),
        (ErrorClass::InvalidDatetimeFormat, 400),
        (ErrorClass::IntervalFieldOverflow, 400),
        (ErrorClass::StringDataLengthMismatch, 400),
        (ErrorClass::InvalidTextRepresentation, 400),
        (ErrorClass::LockNotAvailable, 503),
        (ErrorClass::SerializationFailure, 409),
        (ErrorClass::DeadlockDetected, 409),
        (ErrorClass::ReadOnlySqlTransaction, 403),
        (ErrorClass::ObjectNotInPrerequisiteState, 409),
        (ErrorClass::ObjectInUse, 409),
        (ErrorClass::SequenceGeneratorLimitExceeded, 400),
        (ErrorClass::DuplicateSchema, 409),
        (ErrorClass::InvalidSchemaName, 404),
        (ErrorClass::ReservedName, 400),
        (ErrorClass::InvalidSchemaDefinition, 400),
        (ErrorClass::GeneratedAlways, 400),
        (ErrorClass::WithCheckOptionViolation, 400),
        (ErrorClass::InvalidTransactionState, 400),
        (ErrorClass::ActiveSqlTransaction, 400),
        (ErrorClass::NoActiveSqlTransaction, 400),
        (ErrorClass::InFailedSqlTransaction, 400),
        (ErrorClass::DuplicateTable, 409),
        (ErrorClass::DuplicateColumn, 400),
        (ErrorClass::InvalidColumnReference, 400),
        (ErrorClass::InvalidCursorName, 404),
        (ErrorClass::InvalidSavepointSpecification, 400),
        (ErrorClass::NoDataFound, 404),
        (ErrorClass::TooManyRows, 400),
        (ErrorClass::CaseNotFound, 400),
        (ErrorClass::FunctionExecutedNoReturnStatement, 400),
        (ErrorClass::RaisedException, 400),
        (ErrorClass::DependentObjectsStillExist, 400),
        (ErrorClass::WrongObjectType, 400),
        (ErrorClass::InvalidGrantOperation, 400),
        (ErrorClass::NotNullViolation, 400),
        (ErrorClass::UndefinedObject, 400),
        (ErrorClass::UndefinedColumn, 400),
        (ErrorClass::CheckViolation, 409),
        (ErrorClass::ForeignKeyViolation, 409),
        (ErrorClass::InvalidForeignKey, 400),
        (ErrorClass::DatatypeMismatch, 400),
        (ErrorClass::UndefinedFunction, 400),
        (ErrorClass::DuplicateFunction, 400),
        (ErrorClass::InvalidFunctionDefinition, 400),
        (ErrorClass::AmbiguousFunction, 400),
        (ErrorClass::AmbiguousColumn, 400),
        (ErrorClass::DuplicateAlias, 400),
        (ErrorClass::InvalidParameterValue, 400),
        (ErrorClass::IndeterminateDatatype, 400),
        (ErrorClass::InvalidRecursion, 400),
        (ErrorClass::UndefinedParameter, 400),
        (ErrorClass::CollationMismatch, 400),
        (ErrorClass::InvalidEscapeSequence, 400),
        (ErrorClass::InvalidObjectDefinition, 400),
        (ErrorClass::GroupingError, 400),
        (ErrorClass::WindowingError, 400),
        (ErrorClass::InvalidPrecedingOrFollowingSize, 400),
        (ErrorClass::InvalidArgumentForNthValue, 400),
        (ErrorClass::InvalidArgumentForNtileFunction, 400),
        (ErrorClass::StatementTooComplex, 400),
        (ErrorClass::TooManyColumns, 400),
        (ErrorClass::TooManyArguments, 400),
        (ErrorClass::CannotCoerce, 400),
        (ErrorClass::IndeterminateCollation, 400),
        (ErrorClass::NullValueNotAllowed, 400),
        (ErrorClass::JsonSubscriptInvalid, 400),
        (ErrorClass::NonNumericJsonItem, 400),
        (ErrorClass::SingletonJsonItemRequired, 400),
        (ErrorClass::JsonArrayNotFound, 400),
        (ErrorClass::JsonMemberNotFound, 400),
        (ErrorClass::JsonNumberNotFound, 400),
        (ErrorClass::JsonObjectNotFound, 400),
        (ErrorClass::MoreThanOneSqlJsonItem, 400),
        (ErrorClass::NoSqlJsonItem, 400),
        (ErrorClass::SqlJsonScalarRequired, 400),
        (ErrorClass::QueryCanceled, 503),
        (ErrorClass::UntranslatableCharacter, 400),
        (ErrorClass::InvalidBinaryRepresentation, 400),
        (ErrorClass::BadCopyFileFormat, 400),
        (ErrorClass::InvalidRegularExpression, 400),
    ];

    #[test]
    fn expected_table_length_matches_all_classes() {
        // (a) 表の長さが `ErrorClass::ALL` と一致すること。
        assert_eq!(EXPECTED.len(), ErrorClass::ALL.len());
    }

    #[test]
    fn expected_table_covers_every_class_exactly_once() {
        // (b) `ALL` の各 variant が期待表にちょうど 1 回現れること。
        for class in ErrorClass::ALL {
            let occurrences = EXPECTED.iter().filter(|(c, _)| *c == class).count();
            assert_eq!(
                occurrences, 1,
                "class {:?} は期待表にちょうど 1 回現れるべき",
                class
            );
        }
    }

    #[test]
    fn http_status_matches_expected_table() {
        // (c) 各行で実装の返値が期待値と一致すること。
        for (class, expected) in EXPECTED {
            assert_eq!(
                http_status(class),
                expected,
                "class {:?} の射影が期待値と不一致",
                class
            );
        }
    }

    #[test]
    fn projection_is_deterministic_across_wire_code_round_trip() {
        // 「1 つの wire_code → 常に 1 つのステータス」の固定。`wire_code()` で
        // 一度シリアライズしてから `from_wire_code` で復元しても射影が変わらないこと、
        // かつ同一入力の 2 回呼び出しが一致することを確認する。
        for class in ErrorClass::ALL {
            let round_tripped = ErrorClass::from_wire_code(class.wire_code())
                .expect("ALL の各 class の wire_code は必ず逆引きできる");
            assert_eq!(http_status(class), http_status(round_tripped));
            assert_eq!(http_status(class), http_status(class));
        }
    }

    #[test]
    fn all_projections_are_client_error_or_server_error_range() {
        // エラー分類が 2xx/3xx へ誤って射影されないことの範囲健全性チェック。
        for class in ErrorClass::ALL {
            let status = http_status(class);
            assert!(
                (400..=599).contains(&status),
                "class {:?} のステータス {} が 400..=599 の範囲外",
                class,
                status
            );
        }
    }

    #[test]
    fn auth_required_projects_to_401_with_connected_send_path() {
        // `AuthRequired` の送出経路は TASK-174／HTTP-8（Issue #753）で
        // `http::session::close`／`http::session::bearer` から接続済み
        // （`has_connected_send_path() == true`）。射影テーブル上は他の
        // 認証系分類と同じ 401 として確定している。
        assert!(ErrorClass::AuthRequired.has_connected_send_path());
        assert_eq!(http_status(ErrorClass::AuthRequired), 401);
    }

    /// `const fn` であることの固定。#745/#746 が定数文脈から利用する形態を先取りして
    /// コンパイル時に検証する。
    const _: u16 = http_status(ErrorClass::InternalError);
}
