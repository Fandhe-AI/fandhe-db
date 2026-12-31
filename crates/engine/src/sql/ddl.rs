//! DDL（`CREATE TABLE`・`DROP TABLE`・`ALTER TABLE ADD COLUMN`・`CREATE INDEX` 等）の
//! 実行権限ゲートと実行本体（SQL-23・TASK-85・TASK-202・TASK-203・TASK-205・
//! TASK-206、Issue #899・#900・#902・#909・#908）。
//!
//! `core.rs::EngineCore::execute_parsed_in_session` の `ParsedSql::CreateTable`／`DropTable`／
//! `AlterTable` 分岐から呼ばれる唯一の入口。DDL 実行権限の判定（[`require_ddl_permission`]。
//! 全 DDL 文が通る単一の判定点）と、`crate::catalog::Storage` のカタログ反映・削除
//! （`PolicyContext` を取らない全テナント対象の DDL）を [`crate::sql::allowlist::SqlSurfaceError`]
//! 契約へ写像する実行本体（[`execute_create_table`]・[`execute_drop_table`]・
//! [`execute_alter_table_add_column`]）を担う。構文判定は `sql::allowlist` の管轄。
//!
//! **判定順序（fail-closed。決定的）**: 構文検証（カタログ照会なし）→ [`require_ddl_permission`]
//! （`42501`。カタログ照会なし・書き込みトランザクション未開始）→ 実行本体（書き込み
//! トランザクション内で存在・重複を判定。`42P07`／`42P01`／`42701`）。権限を持たない主体には
//! 対象の有無を問わず常に `42501` を返し、DDL 権限をテーブル存在のオラクルにしない。
//!
//! [`crate::policy::PolicyContext`] は認証主体を持たないため、DDL 権限は接続単位の
//! [`crate::sql::mode::SessionState`] が持ち（`operator_privilege_active`）、wire-server の handshake が
//! 認証成功後に 1 回だけ付与する。テナント境界とは別軸の権限で（テーブル・カタログは
//! 全テナント共有）、RLS の判定を変更しない。

use crate::catalog::materialized::ContextKey;
use crate::catalog::privilege::owner::OwnerGate;
use crate::catalog::sequence::AlterSequenceError;
use crate::catalog::{
    AlterApply, AlterCheckError, CascadedObject, CatalogError, ColumnDef, ColumnDefault,
    ColumnType, CreateIndexError, IndexDef, IndexKind, TableSchema, MAX_COLUMN_DEFAULT_LEN,
};
use crate::policy::PolicyContext;
use crate::schema_limits::{ObjectCountLimits, SchemaLimits};
use crate::sql::allowlist::AlterSequenceAction;
use crate::sql::allowlist::{
    InsertLiteral, SqlSurfaceError, ValidatedAlterSchema, ValidatedAlterSequence,
    ValidatedAlterTable, ValidatedAlterTableAddCheck, ValidatedAlterTableAddColumn,
    ValidatedAlterTableAddUnique, ValidatedAlterTableAlterColumnDropDefault,
    ValidatedAlterTableAlterColumnDropExpression, ValidatedAlterTableAlterColumnDropNotNull,
    ValidatedAlterTableAlterColumnSetDefault, ValidatedAlterTableAlterColumnSetNotNull,
    ValidatedAlterTableAlterColumnType, ValidatedAlterTableDropColumn,
    ValidatedAlterTableDropConstraint, ValidatedAlterTableMultiple,
    ValidatedAlterTableRenameColumn, ValidatedAlterTableRenameTable, ValidatedAlterTableSetSchema,
    ValidatedCreateIndex, ValidatedCreateSchema, ValidatedCreateSequence, ValidatedCreateTable,
    ValidatedCreateTempTable, ValidatedCreateType, ValidatedCreateView, ValidatedDropIndex,
    ValidatedDropMaterializedView, ValidatedDropSchema, ValidatedDropSequence, ValidatedDropTable,
    ValidatedDropType, ValidatedDropView,
};
use crate::sql::ddl_column_type::{
    alias_spelling, to_static_column_type_with_array_default, SqlColumnTypeName, StaticColumnType,
};
use crate::sql::mode::SessionState;
use crate::storage::Storage;

/// DDL 実行権限の判定（共通ゲート `sql::privilege_gate` への薄いファサード。ADR D8）。
/// 権限が無い（既定）場合、カタログ照会・書き込みトランザクション開始のいずれよりも前に
/// [`SqlSurfaceError::InsufficientPrivilege`]（`42501`）へ fail-closed に落とす。
/// 新しい呼び出し側は文種付きの `privilege_gate::require_ddl` を使う。
pub(crate) fn require_ddl_permission(session: &SessionState) -> Result<(), SqlSurfaceError> {
    crate::sql::privilege_gate::require_server_ddl(session)
}

/// `CREATE TABLE`（SQL-23・TASK-85）の成功応答。行数・件数のいずれも返さない
/// （[`DropTableOutcome`] と同じ設計。DDL はテナント横断の共有資源
///〔カタログ〕を変更するのみで、テナント固有の件数概念を持たない）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CreateTableOutcome {}

/// `CREATE TABLE ... AS`（CTAS。SQL-52・Issue #1678）の成功応答。
///
/// テナント境界（P0）: 件数は **この文を実行したセッション自身の文脈で挿入した行数**だけで、他テナントの
/// 行数を含まない（内側の問い合わせは RLS を暗黙に適用する既存の読み取り経路でだけ評価する）。
/// `wire-server::simple_query` は投入した場合 `SELECT <n>`、それ以外（`WITH NO DATA`・`IF NOT EXISTS` の
/// no-op）は `CREATE TABLE AS` のタグへ写す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTableAsOutcome {
    /// `IF NOT EXISTS` で同名の関係が既にあり、何もしなかったか。
    pub(crate) skipped: bool,
    /// 内側の問い合わせを評価して行を投入する経路（`WITH DATA`）を通ったか。
    pub(crate) populated: bool,
    /// 投入した行数（`populated` のときだけ `Some`）。
    pub(crate) rows: Option<u64>,
}

impl CreateTableAsOutcome {
    /// `IF NOT EXISTS` の no-op か。
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// `WITH DATA` で投入を行ったか。
    pub fn populated(&self) -> bool {
        self.populated
    }

    /// 投入した行数（自セッションの文脈で挿入した件数。投入しなかったときは `None`）。
    pub fn rows(&self) -> Option<u64> {
        self.rows
    }
}

/// `CREATE TABLE`／`CREATE TEMP TABLE` が共有する、ストレージへ書く前のスキーマ構築
/// （列数上限・配列要素数・ENUM 解決・COLLATE・既定値の正規化と束縛・各種制約）。
/// 永続表の挙動とエラーの順序は切り出し前と同一。`storage` が `None` の場合
/// （`CREATE TEMP TABLE`。TABLE-44・Issue #1683）は永続カタログを一切参照しない:
/// ENUM 列は構文段が `0A000` で拒否済みで、ここへ来た場合も `0A000`（多層防御）。
pub(crate) fn build_table_schema(
    storage: Option<&Storage>,
    validated: &ValidatedCreateTable,
    limits: &SchemaLimits,
) -> Result<TableSchema, SqlSurfaceError> {
    build_table_schema_with(storage.map(EnumTypeSource::Committed), validated, limits)
}

/// ENUM 型の解決元（Issue #3547・SQL-80）。autocommit・CTAS・DDL 前の Tx の要素つき `CREATE SCHEMA` は
/// 確定済みカタログ（`Committed`）、共有 write txn（明示・暗黙 Tx）の `CREATE TABLE`・DDL 後の要素つき作成は同じ Tx で
/// 作った型・`DROP` した型を見誤らないよう write txn（`WriteTxn`）から引く。
#[derive(Clone, Copy)]
pub(crate) enum EnumTypeSource<'a> {
    Committed(&'a Storage),
    /// 共有 write txn と、1 文内で共有する「ENUM 型の内部表が在るか」のキャッシュ（走査を 1 回にする）。
    WriteTxn(
        &'a redb::WriteTransaction,
        &'a crate::storage::read_source::TableExistenceCache,
    ),
}

impl EnumTypeSource<'_> {
    /// 型名で ENUM 定義を引く。どちらの解決元でも先にキー検証を行い、エラー型を揃える。
    fn get(&self, name: &str) -> Result<std::sync::Arc<crate::catalog::EnumTypeDef>, CatalogError> {
        match self {
            Self::Committed(storage) => storage.get_enum_type(name),
            Self::WriteTxn(write_txn, exists) => {
                Storage::get_enum_type_in_shared_txn(write_txn, exists, name)
            }
        }
    }
}

/// [`build_table_schema`] の本体。`storage` が `None` なら一時表（永続カタログを参照しない）。
pub(crate) fn build_table_schema_with(
    storage: Option<EnumTypeSource<'_>>,
    validated: &ValidatedCreateTable,
    limits: &SchemaLimits,
) -> Result<TableSchema, SqlSurfaceError> {
    // 起動時設定 `--max-table-columns`（Issue #1548）。構文段の上限（ハード上限）は
    // 変えず、定義が増えるここでだけ設定値と比較する（decode 経路には入れない）。
    // カタログを参照しない判定のため存在オラクルにならず、storage 呼び出しより前に
    // 行うことで従来と同じ `54000` に揃える。
    if validated.columns.len() > limits.max_table_columns() {
        return Err(SqlSurfaceError::payload_too_large(
            "too many columns in CREATE TABLE",
        ));
    }
    // ENUM 列（構文段は未解決マーカー）を登録済みの型定義へ差し替える。型の存在確認は
    // DDL 権限ゲート（`core.rs` の `require_ddl_permission`）の後のここでのみ行い、
    // 未登録は `ADD COLUMN` と同じ `42704`（Issue #2306）。解決から `create_table` までの間に
    // `DROP TYPE` が割り込んだ場合も `create_table` 側の `TypeNotFound` を `42704` へ写す。
    if let Some(source) = storage {
        for alias in &validated.alias_type_names {
            reject_alias_enum_collision_with(source, alias)?;
        }
    }
    let mut columns = validated.columns.clone();
    for column in &mut columns {
        // 配列列の要素数上限（Issue #1548）。`[]` 省略列は設定値で組み直し、明示 `[N]` は
        // 設定値を超えたら `42601`（既存の範囲外 `[N]` と同じ分類）。
        if let ColumnType::Array(array_ty) = &column.ty {
            let max = limits.max_array_elements();
            if validated.array_len_defaulted.contains(&column.name) {
                let rebuilt = array_ty.with_max_len(max).map_err(|e| {
                    SqlSurfaceError::unsupported(format!("invalid array type: {e}"))
                })?;
                column.ty = ColumnType::Array(rebuilt);
            } else if array_ty.max_len() > max {
                return Err(array_len_over_limit(max, array_ty.max_len()));
            }
        }
        if let ColumnType::Enum(def) = &column.ty {
            column.ty = ColumnType::Enum(resolve_enum_type_with(
                require_enum_storage(storage)?,
                def.name(),
            )?);
        } else if let ColumnType::Array(array_ty) = &column.ty {
            // `<enum>[]` 列（Issue #1357）も同様に登録済みの語彙へ差し替える。
            if let Some(def) = array_ty.enum_def() {
                let resolved = resolve_enum_type_with(require_enum_storage(storage)?, def.name())?;
                let array = crate::catalog::ArrayType::new_enum(resolved, array_ty.max_len())
                    .and_then(|a| a.with_ndims(array_ty.ndims()))
                    .map_err(|e| {
                        SqlSurfaceError::unsupported(format!("invalid array type: {e}"))
                    })?;
                column.ty = ColumnType::Array(array);
            }
        }
    }
    // 解決後の列型に対して `COLLATE` の適用可否を判定する（TABLE-28・Issue #1609。
    // ENUM 解決後の型で判定するため、未登録 ENUM の `42704` が `42804` より先になる）。
    for column in &mut columns {
        column.collation = check_column_collation(&column.ty, column.collation)?;
    }
    // TIMESTAMPTZ の TZ 無し既定値は DDL 時点のセッション TimeZone で解釈して固定する
    // （TABLE-33・Issue #1575。PG と同じ）。
    for column in &mut columns {
        normalize_timestamptz_default(column)?;
    }
    // 解決後の列型に対して DEFAULT を束縛検証する（ENUM の語彙外・DATE/NUMERIC の
    // 不正リテラル等を永続化前に SQLSTATE 付きで拒否する）。
    for column in &columns {
        if let Some(default) = &column.default_expr {
            // 時刻・SEQUENCE の DEFAULT は評価せず（型適合は構文段・`validate_schema` が検査済み）、
            // `bind_column_default` へ流さない（あちらは定数 DEFAULT 専用）。
            if !default.is_statement_evaluated() {
                crate::sql::parser::bind_column_default(column, default)?;
            }
        }
    }
    reject_time_default_set_default(&columns, &validated.foreign_keys)?;
    // SERIAL 列の暗黙 `DEFAULT nextval` は展開が後段（カタログ側）で付くため、上の検査では
    // 見えない。`INTEGER DEFAULT nextval(...)` と同じく `SET DEFAULT` の対象にできず `0A000`
    // で拒否する（ON DELETE／ON UPDATE 双方。Issue #1694）。
    reject_serial_set_default(
        &validated.serial_columns,
        &validated.identity_columns,
        &validated.foreign_keys,
    )?;
    // 行識別方式は CHECK 制約の束縛（疑似列 `id` を参照できるか）より前に確定させる。SQL 表層で新しく作る表は
    // 暗黙の `id` を持たない採番方式（TABLE-23・Issue #2199。PG と同じ表定義）。永続表
    // （[`execute_create_table`]）と一時表（[`execute_create_temp_table`]）が共有するため、行識別方式の
    // 決定点はここ 1 か所。NoSQL 表層の表作成（`legacy_row_identity`）・Rust API の表作成・既存表は従来方式。
    let row_identity = if validated.legacy_row_identity {
        crate::catalog::RowIdentity::LegacyId
    } else {
        crate::catalog::RowIdentity::Allocated
    };
    let mut schema =
        TableSchema::new(validated.table_name.clone(), columns).with_row_identity(row_identity);
    // `PRIMARY KEY`（TABLE-16・TASK-204、Issue #903）。`validated.primary_key` は
    // `sql::allowlist::finalize_primary_key` が `id` 単独宣言を `None` へ既に
    // 正規化済みのため、ここでは素通しするだけでよい。
    if let Some(primary_key) = validated.primary_key.clone() {
        schema = schema.with_primary_key(primary_key);
    }
    // 明示主キー名（TABLE-22(a)・Issue #1412）。導出名 `<table>_pkey` と同じ名前は
    // カタログ側が `None` へ正規化する。名前衝突は `validate_schema` の `Invalid`
    // として下記の `42601` へ写像される。
    schema = schema.with_primary_key_name(validated.primary_key_name.clone());
    // UNIQUE 制約（TABLE-16・TASK-204、Issue #905）。参照列の実在・型適格性は
    // `sql::allowlist` が構造検証段階で判定済みで、`catalog::validate_schema`
    // （`create_table` 内）が同じ不変条件を再検証する（違反は `Invalid` として
    // 下記の `42601` へ写像される）。
    if !validated.unique_constraints.is_empty() {
        schema = schema.with_unique_constraints(validated.unique_constraints.clone());
    }
    // 生成列（TABLE-50・Issue #3327）。全列がそろった定義に対して式を束縛・検証し、正規描画と
    // 参照列を各列へ取り付ける（前方参照を許す）。CHECK・UNIQUE・FK・索引が生成列を参照できる状態に
    // するため CHECK の束縛より前に行う。カタログを参照しないため存在オラクルにならない。
    if !validated.generated_columns.is_empty() {
        let names: Vec<String> = validated
            .generated_columns
            .iter()
            .map(|g| g.column.clone())
            .collect();
        let mut bound: Vec<(usize, crate::catalog::GeneratedColumnDef)> = Vec::new();
        for generated in &validated.generated_columns {
            let Some(index) = schema
                .columns
                .iter()
                .position(|c| c.name == generated.column)
            else {
                return Err(SqlSurfaceError::Internal {
                    detail: "internal error".to_string(),
                });
            };
            let Some(column) = schema.columns.get(index) else {
                continue;
            };
            let def = crate::sql::generated_column::bind_generated_column(
                &generated.expression,
                column,
                &schema,
                &names,
            )?;
            bound.push((index, def));
        }
        for (index, def) in bound {
            if let Some(column) = schema.columns.get_mut(index) {
                column.generated = Some(def);
            }
        }
    }
    // `CHECK` 制約（TABLE-16・TASK-204、Issue #906）。意味論検証（列の存在・型・
    // 禁止要素・正規化の往復一致）は列定義だけを持つスキーマに対して行う（他の
    // `CHECK` を参照する `CHECK` は許可しない）。カタログを参照しないため、
    // テーブル名の既存衝突（`42P07`）より先に判定しても存在オラクルにならない。
    if !validated.checks.is_empty() {
        let checks = crate::sql::check_constraint::validate_and_build(
            &schema,
            &validated.checks,
            crate::sql::udf_call::ExprArith::NEW_STORED_DEFINITION,
        )?;
        schema = schema.with_checks(checks);
    }
    // `FOREIGN KEY`（TABLE-17・TASK-205、Issue #907）。参照先の名前解決・主キー／
    // UNIQUE 制約との照合・型の照合はカタログ参照を要するため、`Storage::create_table`
    // の write トランザクション内（テーブル名重複判定の後）で行う（TOCTOU 回避）。
    if !validated.foreign_keys.is_empty() {
        schema = schema.with_foreign_keys(validated.foreign_keys.clone());
    }
    Ok(schema)
}

/// ENUM 解決に使う永続ストレージ。一時表の定義（`storage` なし）に ENUM が残っていた場合は
/// `0A000`（一時表は永続カタログの型依存を追跡できないため。fail-closed）。
fn require_enum_storage(
    storage: Option<EnumTypeSource<'_>>,
) -> Result<EnumTypeSource<'_>, SqlSurfaceError> {
    storage.ok_or_else(|| {
        SqlSurfaceError::feature_not_supported("ENUM columns are not supported in temporary tables")
    })
}

/// 構造検証済みの `CREATE TABLE`（[`ValidatedCreateTable`]）をカタログへ反映する
/// （SQL-23・TASK-85・TABLE-4）。実行本体は既存の [`Storage::create_table`]
/// （単一 write トランザクション内で存在確認・挿入・世代進行・commit を行う。
/// TOCTOU なし）にそのまま委譲し、第 2 の DDL 実行器を作らない。
///
/// `CatalogError` の写像:
/// - `TableAlreadyExists` → [`SqlSurfaceError::DuplicateTable`]（`42P07`）
/// - `Invalid`（列数・`VECTOR` 列複数宣言等の意味論的不正。列数・識別子形状の
///   大半は [`crate::sql::allowlist::validate_create_table_tokens`] が構造検証
///   段階で既に拒否済みのため、ここに到達するのは主に `VECTOR` の次元範囲・
///   複数 `VECTOR` 列宣言）→ [`SqlSurfaceError::unsupported`]（`42601`）
/// - `WriteLockTimeout`（書き込みゲートの待機上限超過。SQL-31）→
///   `SqlSurfaceError::LockNotAvailable`（`55P03`）
/// - その他（`redb` I/O 等）→ `SqlSurfaceError::Internal`（`XX000`。詳細を
///   クライアントへ渡さない。security.md「情報漏えい」対応）
pub(crate) fn execute_create_table(
    storage: &Storage,
    validated: &ValidatedCreateTable,
    limits: &SchemaLimits,
) -> Result<CreateTableOutcome, SqlSurfaceError> {
    // `IF NOT EXISTS`（TABLE-36、Issue #1613）。同名の関係（表・ビュー・索引）が既にあれば、
    // 定義の意味検証（列数・型解決・DEFAULT 等）より前に何もせず成功を返す（定義は比較しない）。
    // 権限ゲート（`42501`）は呼び出し元で通過済みのため存在オラクルにならない。最終判定は
    // 下の `create_table` の書き込みトランザクションで、競合時の `TableAlreadyExists` も no-op に写す。
    if validated.if_not_exists
        && storage
            .relation_name_exists(&validated.table_name)
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?
    {
        return Ok(CreateTableOutcome {});
    }
    // ADR D7（TABLE-27・Issue #1717）: public の表は SCHEMA 配下のオブジェクトへ依存しない。
    // 検査は定義だけで決まる（カタログ非依存）ため、上の既存名 no-op を抜けた時点で必ず通す。
    // 呼び出し元の事前存在判定が競合で古くなっても、実作成へ進む定義は常に検査済みになる。
    crate::sql::schema_dependency::check_create_table(validated)?;
    let schema = build_table_schema(Some(storage), validated, limits)?;
    // 早期判定〔上〕と書き込みの間に他セッションが同名を作った場合の TOCTOU 対策。名前衝突は
    // commit・世代 bump の前に返るため、no-op は副作用を残さない。
    // SERIAL 系の列（TABLE-24・Issue #1694）があれば、暗黙 SEQUENCE の作成・所有者設定・
    // `DEFAULT nextval` の付与を表の作成と同じ write txn で行う（部分的な成功を残さない）。
    // SERIAL 列の無い表は従来の `create_table` のままで、挙動・カタログのバイト列は変わらない。
    let serials = implicit_sequences_in_column_order(&schema, validated)?;
    let created = if serials.is_empty() {
        storage.create_table(&schema)
    } else {
        storage
            .create_table_with_implicit_sequences(&schema, &serials, limits.object_counts())
            .map(|_| ())
    };
    match created {
        Err(CatalogError::TableAlreadyExists(_)) if validated.if_not_exists => {
            return Ok(CreateTableOutcome {});
        }
        result => result,
    }
    .map_err(map_create_table_catalog_error)?;
    Ok(CreateTableOutcome {})
}

/// [`precheck_create_table_in_txn`] の戻り値（表スキーマと暗黙 SEQUENCE の宣言）。
pub(crate) type PrecheckedCreateTable =
    (TableSchema, Vec<crate::catalog::sequence::ImplicitSequence>);

/// `CREATE TABLE` の Tx 内実行の書き込み前検査（IDENTITY オプションの `22023` 等を含む）。何も書かないため、
/// 呼び出し元は DDL を積んだ印（`mark_ddl_started`）を立てる前に呼び、拒否された Tx を `ROLLBACK TO` で
/// 戻せるままにする（Issue #3313）。検査を通った表スキーマと暗黙 SEQUENCE の宣言（SERIAL 系・IDENTITY 列。
/// 無ければ空。SQL-80・TABLE-24・Issue #3553）を返す。
pub(crate) fn precheck_create_table_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateTable,
    limits: &SchemaLimits,
) -> Result<PrecheckedCreateTable, SqlSurfaceError> {
    crate::sql::schema_dependency::check_create_table(validated)?;
    // ENUM 型は共有 write txn から解決する（同じ Tx で作った型を使える。Issue #3547）。
    let enum_table_exists = crate::storage::read_source::TableExistenceCache::default();
    let schema = build_table_schema_with(
        Some(EnumTypeSource::WriteTxn(write_txn, &enum_table_exists)),
        validated,
        limits,
    )?;
    let serials = implicit_sequences_in_column_order(&schema, validated)?;
    Ok((schema, serials))
}

/// `CREATE TABLE` を共有 write txn（明示・暗黙 Tx）の中で作る（SQL-80・Issue #3313）。判定順・検査・
/// エラー写像は [`execute_create_table`] と同じで、名前の存在確認は write txn で確定する（同じ Tx の
/// 前の文で作った表・DROP した表を確定済みカタログで見誤らない）。
///
/// SERIAL 系・IDENTITY 列（Issue #3553）の暗黙 SEQUENCE は表と同じ共有 write txn に積む。内部 ID の払い出しは
/// `create_sequence_in_txn_evicting` が行い、その ID のメモリ上のカーソルを全テナント分捨てる（Issue #3315）ため、
/// ROLLBACK・`ROLLBACK TO` で内部 ID のカウンタが戻っても再利用 ID が古いカーソルを引き継がない。
/// 状態行・定義・既定値は表と一緒に COMMIT で確定し、ROLLBACK で残らない。
pub(crate) fn execute_create_table_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateTable,
    prechecked: Option<PrecheckedCreateTable>,
    limits: &SchemaLimits,
) -> Result<CreateTableOutcome, SqlSurfaceError> {
    let internal = || SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    };
    if validated.if_not_exists
        && crate::catalog::relation_name_exists_in_txn(write_txn, &validated.table_name)
            .map_err(|_| internal())?
    {
        return Ok(CreateTableOutcome {});
    }
    // 呼び出し元が事前検査（`precheck_create_table_in_txn`）で構築済みの表スキーマと暗黙 SEQUENCE の宣言を渡したときは
    // 再構築しない（ENUM 定義の取得・存在確認の走査を同じ文で二重にしない）。
    let (schema, serials) = match prechecked {
        Some(p) => p,
        None => precheck_create_table_in_txn(write_txn, validated, limits)?,
    };
    let created = if serials.is_empty() {
        Storage::create_table_in_shared_txn(write_txn, &schema)
    } else {
        // `Storage::create_table_in_shared_txn` と同じく commit 記録と表世代の bump を本体の直後に行う
        // （commit は Tx 側が 1 回だけ行う）。本体の `Err` では呼び出し側が Tx を `Failed` にし、
        // 以降の `COMMIT` は確定せず `25P02` になる（途中まで積んだ暗黙 SEQUENCE を確定させない）。復帰できるのは、
        // 復帰可能なエラー（`42P01` など）で、かつ有効な savepoint がある場合だけで、`ROLLBACK TO` が
        // その書き込みごと巻き戻す。ストレージエラー等の `XX000`（`SessionTransaction::fail_for`）は共有 write txn を
        // 破棄して復帰不可にするため、savepoint があっても `ROLLBACK` しか受け付けない。
        crate::catalog::sequence::create_table_with_implicit_sequences_in_txn(
            storage.sequence_allocator(),
            write_txn,
            &schema,
            &serials,
            limits.object_counts(),
        )
        .and_then(|_| {
            crate::storage::commit_log::note_ddl(write_txn, &schema.name);
            // 期限の最終確認は `create_table_with_implicit_sequences_in_txn` の終端にある（`note_ddl` の前。`Interrupted`
            // は下の `map_create_table_catalog_error` が `57014` へ写す）。ここから先は入力長に比例しない。
            crate::catalog::bump_table_generation_in_txn(write_txn, &schema.name)
        })
    };
    match created {
        Err(CatalogError::TableAlreadyExists(_)) if validated.if_not_exists => {
            Ok(CreateTableOutcome {})
        }
        Err(e) => Err(map_create_table_catalog_error(e)),
        Ok(()) => Ok(CreateTableOutcome {}),
    }
}

/// `CREATE TABLE`／`CREATE TABLE AS` が共有する、作成時の `CatalogError` から wire の
/// SQLSTATE への写像（固定文言。内部詳細・他テナントの情報を含めない）。
pub(crate) fn map_create_table_catalog_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TableAlreadyExists(name) => SqlSurfaceError::duplicate_table(name),
        // 暗黙 SEQUENCE の件数上限（名前の決定の打ち切りを含む）。`CREATE SEQUENCE` と同じ `54000`。
        CatalogError::ViewLimitExceeded(_) => {
            SqlSurfaceError::payload_too_large("too many sequences")
        }
        // `FOREIGN KEY` の参照先（TABLE-17・TASK-205、Issue #907）。`create_table` が
        // `TableNotFound` を返すのは参照先テーブルの不在のみ（作成対象自身の重複は
        // 上の `TableAlreadyExists` が先に判定する）。参照先名がビュー・索引名なら
        // 種別不一致（`42809`）、参照先列が一意キーと一致しない・整数型どうし以外の型不一致は `42830`。
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::InvalidForeignKey(detail) => SqlSurfaceError::invalid_foreign_key(detail),
        // 行識別方式が未対応の組み合わせ（採番方式の表の暗黙 id 前提の経路など）は固定文言の `0A000`
        // （TABLE-23・Issue #2199。入力不正ではない）。
        CatalogError::Invalid(detail)
            if detail == crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE =>
        {
            SqlSurfaceError::FeatureNotSupported { detail }
        }
        CatalogError::Invalid(detail) => {
            SqlSurfaceError::unsupported(format!("invalid table schema: {detail}"))
        }
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で書き込み
        // ゲートの待機上限を超えた。他の書き込み入口と同じく `55P03` を返す。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        // ENUM 列が参照する型が解決後〜書き込みトランザクションまでの間に削除された
        // 場合（Issue #1348）。事前解決の未登録と同じ `42704` に揃える（Issue #2306）。
        CatalogError::TypeNotFound(name) => SqlSurfaceError::UndefinedType { name },
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::Backend(_)
        | CatalogError::CorruptSchema(_)
        | CatalogError::ColumnAlreadyExists(_)
        | CatalogError::RowNotFound(_)
        | CatalogError::IncompatibleRowKeyFormat
        | CatalogError::TableGenerationCounterOverflow
        | CatalogError::TypeAlreadyExists(_)
        | CatalogError::DependentObjectsStillExist(_)
        // `ColumnNotFound`／`ProtectedColumn`／`IncompatibleTypeChange` は
        // `ALTER TABLE`（Issue #901・`Storage::alter_table_drop_column` 等）
        // 専用の変種で、`Storage::create_table` からは返らない（到達不能）。
        | CatalogError::ColumnNotFound(_)
        | CatalogError::AmbiguousColumn(_)
        | CatalogError::ProtectedColumn(_)
        | CatalogError::IncompatibleTypeChange { .. }
        // `ViewNotFound`／`DependentViewsExist`／`ViewLimitExceeded` は
        // `CREATE VIEW`／`DROP VIEW`（TABLE-18・SQL-23・TASK-205、Issue #909）
        // 専用の変種で、`Storage::create_table` からは返らない（到達不能）。
        | CatalogError::ViewNotFound(_)
        | CatalogError::DependentViewsExist(_)
        | CatalogError::ViewDefinitionChanged(_)
        | CatalogError::ViewReferenceCycle(_)
        | CatalogError::SchemaAlreadyExists(_)
        | CatalogError::SchemaNotFound(_)
        | CatalogError::ReservedSchemaName(_)
        | CatalogError::BuiltinSchema(_)
        | CatalogError::NotObjectOwner
        // `TooManyColumns` は `ALTER TABLE ADD COLUMN`（Issue #900・
        // `Storage::alter_table_add_column`）専用の変種で、`Storage::create_table`
        // からは返らない（列数上限は `validate_create_table_tokens` が構造検証
        // 段階で `54000` として既に拒否する。到達不能）。
        | CatalogError::TooManyColumns { .. }
        // `UniqueConstraintViolation` は `Storage::alter_table_add_unique_constraint`
        // 専用（既存行の走査結果）で、`create_table`（新規テーブル・既存行なし）
        // からは返らない（到達不能）。
        | CatalogError::UniqueConstraintViolation
        // 索引宣言（TASK-206・INDEX-7、Issue #908）専用の変種で、
        // `Storage::create_table` からは返らない（到達不能）。索引名との衝突は
        // `TableAlreadyExists` として返る。
        | CatalogError::IndexAlreadyExists(_)
        | CatalogError::IndexNotFound(_)
        | CatalogError::IndexKindMismatch(_)
        | CatalogError::IndexCollationNotSupported(_)
        | CatalogError::IndexLimitExceeded(_)
        // 制約名の操作（`ALTER TABLE ... ADD/DROP CONSTRAINT`。Issue #1067）専用の
        // 変種で、`Storage::create_table` からは返らない（到達不能。`CREATE TABLE`
        // 内の明示制約名の重複は構文段〔`check_create_table_constraint_namespace`。
        // Issue #1428〕が `42P07`／`42710` で先に拒否する。主キー重複も構造段が
        // `42P16` で先に拒否するため `MultiplePrimaryKeys` も返らない）。
        | CatalogError::ConstraintAlreadyExists(_)
        | CatalogError::MultiplePrimaryKeys(_)
        | CatalogError::ColumnInPrimaryKey(_)
        | CatalogError::ConstraintNotFound(_)
        | CatalogError::ConstraintLimitExceeded(_)
        // `ForeignKeyViolation` は `Storage::alter_table_add_foreign_key`
        // 専用（既存行の走査結果。TABLE-22・TASK-233、Issue #1069）で、
        // `create_table`（新規テーブル・既存行なし）からは返らない（到達不能）。
        | CatalogError::ForeignKeyViolation
        | CatalogError::NotNullConstraintViolation(_) => SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        },
    }
}

/// 構造検証済みの `CREATE TEMP TABLE`（[`ValidatedCreateTempTable`]）をセッションの一時カタログへ
/// 登録する（TABLE-44・Issue #1683）。永続カタログ・永続ストレージには一切触れない。
///
/// **DDL 実行権限ゲート（[`require_ddl_permission`]）の対象外**: 一時表の作成は呼び出し
/// セッションの中で閉じ、他セッション・他テナントに影響しないため（TABLE-44 (6)）。呼び出し元は
/// `core.rs` の `ParsedSql::CreateTempTable` 分岐。
///
/// 判定順序（fail-closed）: `IF NOT EXISTS` の既存一時表 → `FOREIGN KEY`（一時表の制約は
/// 一時表だけを参照できるため、永続表の参照は `42P16`。一時表どうしは実行段が未実装で `0A000`）→
/// スキーマ構築・検証（永続表と共有）→ 件数上限（`54000`）と同名重複（`42P07`）→ OID の確保（`54000`）→
/// 行ストアの遅延生成 → 登録。重い確保（行ストア）は上限・重複の判定の後に行う。OID の払い出しは
/// 非トランザクションで、以降の失敗でも戻らない（値は再利用しない）。同名の永続表があっても作成できる（一時表が名前解決で優先される）。
pub(crate) fn execute_create_temp_table(
    session: &mut SessionState,
    tenant_id: &str,
    validated: &ValidatedCreateTempTable,
    schema_limits: &SchemaLimits,
    temp_limits: crate::temp_table_limits::TempTableLimits,
    template: &crate::core::EngineCore,
) -> Result<CreateTableOutcome, SqlSurfaceError> {
    let table = &validated.table;
    if table.if_not_exists && session.temp_tables().contains(&table.table_name) {
        return Ok(CreateTableOutcome {});
    }
    // 一時索引など一時カタログに載らない同名関係との衝突も、永続の `CREATE TABLE IF NOT EXISTS`
    // と同じく FK 拒否・スキーマ検証・表数上限より前に no-op 成功にする（無指定なら後段の
    // `create_table` が `42P07` を返す）。一時領域が未初期化なら一時索引も無いので素通りする。
    if table.if_not_exists {
        if let Some(store) = session.temp_rows_arc() {
            if store.relation_name_exists(&table.table_name)? {
                return Ok(CreateTableOutcome {});
            }
        }
    }
    if let Some(fk) = table.foreign_keys.first() {
        let parent = fk.parent_table();
        return Err(
            if parent == table.table_name || session.temp_tables().contains(parent) {
                SqlSurfaceError::feature_not_supported(
                    "FOREIGN KEY constraints between temporary tables are not supported",
                )
            } else {
                SqlSurfaceError::invalid_table_definition(table.table_name.clone())
            },
        );
    }
    // SERIAL 系は暗黙 SEQUENCE を永続カタログへ作る必要があるが、一時表は永続 DB を参照できない
    // （下の `DEFAULT nextval` と同じ理由。TABLE-24・Issue #1694）。`42P01`／`42704` へ化けさせず
    // 構文検証済みの宣言の時点で `0A000` にする。
    if !table.serial_columns.is_empty() {
        return Err(SqlSurfaceError::feature_not_supported(
            "serial columns are not supported for temporary tables",
        ));
    }
    // IDENTITY 列も同じ理由で一時表では未対応（TABLE-24・Issue #1695）。
    if !table.identity_columns.is_empty() {
        return Err(SqlSurfaceError::feature_not_supported(
            "identity columns are not supported for temporary tables",
        ));
    }
    // 生成列も一時表では未対応（行ストアの確保・セッションの変更・式の束縛より前に拒否する。
    // TABLE-50・Issue #3327）。
    // intentional: docs/design/generated-column.md
    if !table.generated_columns.is_empty() {
        return Err(SqlSurfaceError::feature_not_supported(
            "generated columns are not supported for temporary tables",
        ));
    }
    let schema = build_table_schema(None, table, schema_limits)?;
    // 一時表は永続 DB の SEQUENCE カタログを参照できないため、`DEFAULT nextval(...)` は
    // 作成時に `0A000` で拒否する（INSERT 時に `42P01` へ化けさせない。TABLE-24・TABLE-44）。
    if schema.columns.iter().any(|c| {
        c.default_expr
            .as_ref()
            .and_then(crate::catalog::ColumnDefault::sequence_name)
            .is_some()
    }) {
        return Err(SqlSurfaceError::feature_not_supported(
            "DEFAULT nextval is not supported for temporary tables",
        ));
    }
    let schema = crate::catalog::prepare_temp_table_schema(&schema).map_err(|e| match e {
        // 行識別方式が未対応の組み合わせ（採番方式の表の暗黙 id 前提の経路など）は固定文言の `0A000`
        // （TABLE-23・Issue #2199。入力不正ではない）。
        CatalogError::Invalid(detail)
            if detail == crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE =>
        {
            SqlSurfaceError::FeatureNotSupported { detail }
        }
        CatalogError::Invalid(detail) => {
            SqlSurfaceError::unsupported(format!("invalid table schema: {detail}"))
        }
        _ => SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        },
    })?;
    let max_tables = temp_limits.max_tables_per_session();
    if session.temp_tables().contains(&schema.name) {
        return Err(SqlSurfaceError::duplicate_table(schema.name.clone()));
    }
    if session.temp_tables().len() >= max_tables {
        return Err(SqlSurfaceError::payload_too_large(
            "too many temporary tables in this session",
        ));
    }
    // OID の確保（枯渇は `54000`）。行ストアの生成・一時 DB への作成より前に拒否する。確保した値は
    // 以降の失敗でも戻さない（払い出しは非トランザクション）。
    let oid_block = session
        .temp_tables()
        .oid_allocator()
        .reserve(crate::sql::temp_catalog::oid_demand(&schema)?)?;
    session.temp_rows_or_init(tenant_id, temp_limits.max_bytes_per_session(), template)?;
    let store = session
        .temp_rows_arc()
        .ok_or_else(|| SqlSurfaceError::Internal {
            detail: "temporary storage error".to_string(),
        })?;
    // 一時 DB のカタログへ先に実体を作る。以降の DML・索引・制約は一時コアが永続表と同じ
    // 実行器でこの定義を読む。カタログ登録に失敗した場合は作った実体を戻す（孤児を残さない）。
    store.create_table(&schema)?;
    let name = schema.name.clone();
    if let Err(e) = session.temp_tables_mut().register_with_oids(
        schema,
        validated.on_commit,
        max_tables,
        oid_block,
    ) {
        let _ = store.drop_tables(&[name]);
        return Err(e);
    }
    Ok(CreateTableOutcome {})
}

/// 名前がすべてセッションの一時表なら `Some(true)`、一つも一時表でなければ `Some(false)`、
/// 混在していれば `None`（TABLE-44・Issue #1683）。`DROP TABLE` の振り分けに使う。自セッションの
/// 一時カタログだけで決まるため、他セッション・他テナントの存在を観測するオラクルにならない。
/// 一時表以外の名前は存在有無によらず「永続側」扱いのため、`IF EXISTS` 付きで未存在の名前が
/// 一時表と混在した場合も `None`（拒否側に倒す既知の制約）。
pub(crate) fn classify_drop_targets(session: &SessionState, names: &[String]) -> Option<bool> {
    let temp = session.temp_tables();
    let hits = names.iter().filter(|n| temp.contains(n)).count();
    if hits == names.len() {
        Some(true)
    } else if hits == 0 {
        Some(false)
    } else {
        None
    }
}

/// 一時表の `DROP TABLE`（TABLE-44・Issue #1683）。DDL 権限ゲートの対象外で、永続カタログには
/// 触れない。呼び出し元は [`classify_drop_targets`] が `Some(true)`（全名が一時表）を返した
/// 場合に限る。一時表には依存物（ビュー・FOREIGN KEY）が無いため `CASCADE`／`RESTRICT` は
/// 同じ挙動。一時 DB から実体を削除してから一時カタログから外す（実体の削除に失敗した場合は
/// カタログを変えず、固定文言のエラーを返す）。
pub(crate) fn execute_drop_temp_tables(
    session: &mut SessionState,
    validated: &ValidatedDropTable,
) -> Result<DropTableOutcome, SqlSurfaceError> {
    if let Some(store) = session.temp_rows_arc() {
        store.drop_tables(&validated.table_names)?;
    }
    for name in &validated.table_names {
        // 重複指定（`DROP TABLE t, t`）は 1 回として扱う（永続側と同じ）。
        session.temp_tables_mut().remove(name);
    }
    Ok(DropTableOutcome {
        skipped: false,
        cascaded: Vec::new(),
    })
}

/// `DROP TABLE <table>`（SQL-23、TASK-203、Issue #902）の成功応答。
/// [`crate::sql::exec::TruncateOutcome`] と同じく削除件数（全テナント分の
/// 行数）を一切保持しないフィールドなし構造体——他テナントの行数を応答から
/// 推測できないようにする（RLS-9 と同じ設計判断。`DROP TABLE` はテナント
/// スコープの操作ではないため、そもそも「自テナント分の件数」という概念を
/// 持たない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropTableOutcome {
    /// `IF EXISTS` で全対象が無く何も削除しなかったか（Issue #1614・TABLE-36 ポインタ。
    /// 複数指定〔TABLE-37 (1)〕では「1 件も削除しなかった」）。
    /// CommandComplete のタグは通常の DROP と同一のため、wire 側は参照しない。
    pub(crate) skipped: bool,
    /// `CASCADE` で連鎖削除したオブジェクト（適用順。TABLE-37 (3)、Issue #1641。NOTICE 相当の
    /// 報告用）。オブジェクト名のみで行数・テナント情報は持たない。
    /// **BREAKING CHANGE**: 本フィールドのため `Copy` を外した。
    pub(crate) cascaded: Vec<CascadedObject>,
}

impl DropTableOutcome {
    /// `IF EXISTS` により対象不在で no-op 成功した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// `CASCADE` で連鎖削除した依存オブジェクト（`RESTRICT` 時は空）。
    pub fn cascaded(&self) -> &[CascadedObject] {
        &self.cascaded
    }
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体。複数テーブル指定は
/// 文全体が 1 つの write txn で原子的（TABLE-37 (1)、Issue #1639。判定順は構文 → 権限 →
/// 解決 → 依存）。
/// `crate::catalog::Storage::drop_tables`（カタログエントリ・全テナント行
/// ストア・`operation_id` 台帳エントリの単一 write txn 削除。テーブル単位
/// 世代 bump を含む）へ委譲し、`CatalogError` を SQL 表層の契約へ写像する。
///
/// 依存オブジェクト検査（`2BP01`。VIEW〔#909〕・FOREIGN KEY〔#907。TABLE-15・
/// TABLE-17〕からの参照）は `Storage::drop_table` 自身の write トランザクション内
/// （カタログエントリ削除の前）で判定し、[`map_drop_table_error`] が
/// `DependentViewsExist`／`DependentObjectsStillExist` を `2BP01` へ写像する。
pub(crate) fn execute_drop_table(
    storage: &Storage,
    validated: &ValidatedDropTable,
) -> Result<DropTableOutcome, SqlSurfaceError> {
    // 複数指定・`IF EXISTS` の判定（不在の skip を含む）はカタログ層が単一 write txn 内で行う
    // （TABLE-37 (1)。`Storage::drop_tables`）。種類違い（`42809`）・依存（`2BP01`）・
    // ロック timeout 等は読み替えず従来の写像へ流す（fail-closed。権限ゲートは呼び出し元で
    // 通過済みのため存在オラクルにならない）。
    match storage.drop_tables(
        &validated.table_names,
        validated.if_exists,
        validated.behavior,
    ) {
        Ok(report) => Ok(DropTableOutcome {
            skipped: report.dropped == 0,
            cascaded: report.cascaded,
        }),
        Err(e) => Err(map_drop_table_error(e)),
    }
}

/// `DROP TABLE` を共有 write txn（明示・暗黙 Tx）の中で実行する（SQL-80・Issue #3313）。判定・依存検査・
/// 連鎖削除・エラー写像は [`execute_drop_table`] と同じ本体を通す。戻り値の第 2 要素は道連れに削除した
/// 所有 SEQUENCE の内部 ID（呼び出し側が Tx の commit 成功後に採番器から捨てる）。
pub(crate) fn execute_drop_table_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropTable,
) -> Result<(DropTableOutcome, Vec<u64>), SqlSurfaceError> {
    match storage.drop_tables_in_shared_txn(
        write_txn,
        &validated.table_names,
        validated.if_exists,
        validated.behavior,
    ) {
        Ok((report, ids)) => Ok((
            DropTableOutcome {
                skipped: report.dropped == 0,
                cascaded: report.cascaded,
            },
            ids,
        )),
        Err(e) => Err(map_drop_table_error(e)),
    }
}

/// `Storage::drop_table` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （`catalog::table_lookup_error` と同じ役割分担だが、`TableNotFound` を
/// `Ok(false)` ではなく `42P01` 応答へ写像する点が異なるため独立させる）。
/// エラー文言にテナント・行内容・redb 内部詳細は含めない
/// （security.md「エラー・ログ経由で他テナントのデータ・存在情報を漏らさない」対応）。
pub(crate) fn map_drop_table_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        // `name` は字句解析済みの識別子（既に長さ上限の対象）で、`CatalogError`
        // 側もテナント・行内容を含まないため、`exec.rs::map_insert_write_error`
        // と同じくそのまま運んでよい。
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        // 識別子形式の不正（現状の呼び出し経路では構文検証済みの識別子しか
        // 渡らないため到達しないはずだが、`validate_identifier` の判定基準が
        // 将来変わった場合に備えて fail-closed に `42601` へ丸める）。
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed table reference in DROP TABLE")
        }
        // TABLE-18・SQL-23・TASK-205（Issue #909）: 対象名がビューだった場合
        // （`42809`）、対象テーブルをビューが参照している場合（`2BP01`）。
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::DependentViewsExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        // 他テーブルの `FOREIGN KEY` が対象テーブルを参照している（TABLE-15・
        // TABLE-17・TASK-205、Issue #907）。カタログ情報のみによる判定で、`name` は
        // 対象テーブル名そのもの（参照元テーブル名・テナントデータは含めない）。
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で、書き込み
        // ゲートの待機上限を超えた。他の書き込み入口と同じく `55P03` を返す
        // （`catalog::table_lookup_error` 系の写像と同じ契約）。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        // 共有 write txn（Tx）の `DROP TABLE` の走査・最終確認が文の期限・切断を検出した（Issue #3707）。
        // 固定文言の `57014` で、対象名・他テナントの情報は含めない。自動コミットは確認点を通らず到達しない。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        // それ以外（redb バックエンド障害・カタログ破損・世代カウンタ枯渇等）は
        // サーバー側の内部事象として `XX000` へ丸める（`Storage::drop_table` の
        // ドキュメントが一覧する他の `CatalogError` variant はいずれもこの
        // 経路には現れない設計だが、`_` 節で網羅する。detail は固定文言のみ）。
        _ => SqlSurfaceError::Internal {
            detail: "DROP TABLE failed".to_string(),
        },
    }
}

/// `ALTER TABLE ...`（SQL-23・TASK-202・TASK-204、Issue #900・#1067）の成功応答。
/// 返す情報は文に書かれたテーブル名と、確定した変更内容（[`AlterTableAction`]）に
/// 限定する（行数・テナント固有の件数は持たない。[`CreateTableOutcome`]・
/// [`DropTableOutcome`] と同じ設計）。`wire-server::simple_query` は中身を見ず
/// `CommandComplete "ALTER TABLE"` のみを返すため、本構造体の変更は wire 層に
/// 影響しない（**BREAKING CHANGE**〔Issue #1067〕: 旧 `column_name: String`
/// フィールドを `action: AlterTableAction` へ置き換えた。クレート外でこの構造体を
/// 直接構築・分解するコードは追随が必要）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlterTableOutcome {
    pub table_name: String,
    pub action: AlterTableAction,
}

/// [`AlterTableOutcome`] が運ぶ、確定した `ALTER TABLE` の変更内容
/// （Issue #900・#1067・#1068）。`AddConstraint`／`DropConstraint` の
/// `constraint_name` は確定済みの実名（`ADD` で名前省略時は設計 D2 の既定名。
/// カタログに `pg_constraint` 相当の照会手段が無いため、呼び出し元がこの応答で
/// 確定名を知る唯一の手段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterTableAction {
    /// `ADD COLUMN`（TASK-202、Issue #900）。
    AddColumn { column_name: String },
    /// `ADD COLUMN IF NOT EXISTS` が同名の生存列を見つけて何も変えなかった（TABLE-36、
    /// Issue #1633）。**BREAKING CHANGE**: variant 追加。
    AddColumnSkipped { column_name: String },
    /// 複数アクションを単一 txn で適用した結果（TABLE-39 (5)、Issue #1633）。要素は記述順。
    /// **BREAKING CHANGE**: variant 追加。
    Multiple { actions: Vec<AlterTableAction> },
    /// `ADD [CONSTRAINT <name>] UNIQUE (...)`（TABLE-16・TASK-204、Issue #1067）・
    /// `ADD [CONSTRAINT <name>] CHECK (<述語>)`（TABLE-16・TASK-204、
    /// Issue #1068）のいずれの成功も本 variant を共有する（新しい variant を
    /// 追加しない。呼び出し元は制約の種別を区別しない）。
    AddConstraint { constraint_name: String },
    /// `DROP CONSTRAINT <name>`（Issue #1067）。CHECK 名を指定した DROP も本 variant を返す。
    DropConstraint { constraint_name: String },
    /// `DROP COLUMN <col>`（TABLE-19、Issue #1167）。**BREAKING CHANGE**: variant 追加。
    DropColumn { column_name: String },
    /// `ALTER COLUMN <col> TYPE <型>`（TABLE-19、Issue #1167）。**BREAKING CHANGE**: variant 追加。
    AlterColumnType { column_name: String },
    /// `ALTER COLUMN <col> SET NOT NULL`（TABLE-39 (3)、Issue #1631）。**BREAKING CHANGE**: variant 追加。
    AlterColumnSetNotNull { column_name: String },
    /// `ALTER COLUMN <col> DROP NOT NULL`（TABLE-39 (4)、Issue #1632）。**BREAKING CHANGE**: variant 追加。
    AlterColumnDropNotNull { column_name: String },
    /// `ALTER COLUMN <col> DROP EXPRESSION [IF EXISTS]`（TABLE-50 (3)、Issue #3331）。
    /// **BREAKING CHANGE**: variant 追加。
    AlterColumnDropExpression { column_name: String },
    /// `ALTER COLUMN <col> SET DEFAULT <式>`（TABLE-39 (1)、Issue #1628）。**BREAKING CHANGE**: variant 追加。
    AlterColumnSetDefault { column_name: String },
    /// `ALTER COLUMN <col> DROP DEFAULT`（TABLE-39 (2)、Issue #1628）。**BREAKING CHANGE**: variant 追加。
    AlterColumnDropDefault { column_name: String },
    /// `RENAME [COLUMN] <old> TO <new>`（TABLE-38 のポインタ、Issue #1619）。
    /// **BREAKING CHANGE**: variant 追加。
    RenameColumn {
        column_name: String,
        new_column_name: String,
    },
    /// `RENAME TO <new>`（表の改名。TABLE-38 のポインタ、Issue #1623）。
    /// **BREAKING CHANGE**: variant 追加。
    RenameTable { new_table_name: String },
    /// `SET SCHEMA <schema>`（表の SCHEMA 移動。TABLE-27 のポインタ、Issue #1716）。移動先の
    /// 名前は利用者が書いた原文のまま。**BREAKING CHANGE**: variant 追加。
    SetSchema { schema_name: String },
    /// `ENABLE／DISABLE／FORCE／NO FORCE ROW LEVEL SECURITY`（RLS-13 のポインタ、Issue #2275）。
    /// 状態が変わらない再指定でも同じ応答になる。**BREAKING CHANGE**: variant 追加。
    RowSecurity {
        action: crate::catalog::row_security::RowSecurityAction,
    },
}

/// 疑似列 `id` を持つ表（従来方式・移行済み）への `id` 列の追加・削除・型変更を 42601 で拒否する。
/// - 前提: DDL 権限ゲートと表の存在確認の後に呼ぶ（行識別方式は権限を持つ主体にだけ見える）
/// - 文言: 固定（値・テナントを含めない）。`IF NOT EXISTS` の skip・型の解決より前に判定する
fn reject_pseudo_id_column(
    schema: &crate::catalog::TableSchema,
    column_name: &str,
) -> Result<(), SqlSurfaceError> {
    if schema.has_pseudo_id() && column_name.eq_ignore_ascii_case("id") {
        return Err(SqlSurfaceError::unsupported(format!(
            "column name {column_name:?} is reserved"
        )));
    }
    Ok(())
}

/// 疑似列 `id` を持つ表の `RENAME COLUMN` で、改名元・改名先の `id` を 42703 で拒否する（改名元を先に判定）。
fn reject_pseudo_id_rename(
    schema: &crate::catalog::TableSchema,
    old_name: &str,
    new_name: &str,
) -> Result<(), SqlSurfaceError> {
    if schema.has_pseudo_id() {
        for name in [old_name, new_name] {
            if name.eq_ignore_ascii_case("id") {
                return Err(SqlSurfaceError::UndefinedColumn {
                    name: name.to_string(),
                });
            }
        }
    }
    Ok(())
}

/// `ALTER TABLE <table> ADD COLUMN <column> <type>` の実行本体（Issue #900）。
/// 呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に呼んでいる前提
/// （存在確認・ENUM 型名解決はカタログ照会のため権限ゲートより後に置く）。
///
/// 判定順序（決定的）:
/// 1. 対象テーブルの存在確認。無ければ、同名のビューがあれば `42809`、無ければ `42P01`。
///    型名解決より先に行い、存在しないテーブルへの要求が型名の不正で答えられないようにする。
/// 2. 型名解決: `VECTOR` は常に `0A000`（`sql::ddl_column_type` 参照）、ENUM 型名候補は
///    `storage.get_enum_type` で存在確認（未登録は `42601`）、他のスカラー型は
///    `catalog::ColumnType` へ変換する。
/// 3. `catalog::Storage::alter_table_add_column`（単一 write トランザクション内で存在・
///    列数上限・列名重複を再確認。TOCTOU なし。1. と 3. の間の削除も 1. と同じ写像）。
///
/// `DEFAULT` は列型との整合（[`add_column_default`]）・値の束縛（`22000`／`22003`／`22007`／
/// `22008`／`22P02`）を検証してから渡し、既存行は読み出し時に既定値として見える。`DEFAULT`
/// なしの `NOT NULL` は行の有無によらず構造検証段階で一律 `42601` 拒否される
/// （他テナントの行の存在を漏らさない。`Storage` 直接呼びは `CatalogError::Invalid`）。
pub(crate) fn execute_alter_table_add_column(
    storage: &Storage,
    stmt: &ValidatedAlterTableAddColumn,
    limits: &SchemaLimits,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = match storage.get_table_schema(&stmt.table_name) {
        Ok(s) => s,
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_add_column_error(other)),
    };
    reject_pseudo_id_column(&schema, &stmt.column_name)?;
    // `IF NOT EXISTS`（TABLE-36、Issue #1633）: 同名の生存列があれば型解決・DEFAULT の束縛より
    // 前に成功扱いで返す（カタログ・世代は変えない。墓標は名前空間に入らない）。
    if stmt.if_not_exists && schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Ok(add_column_skipped_outcome(stmt));
    }
    // 生成列（TABLE-50・RECOVER-11・Issue #3330）。fast default（O(1)）は使えず、全行を計算して
    // 書き直す。束縛・全行の計算・世代 bump・commit は 1 つの write txn で行う（部分状態を残さない）。
    if let Some(expr) = &stmt.generated {
        let action = storage
            .alter_table_in_single_txn(&stmt.table_name, |txn| {
                let (action, apply) = add_generated_column_in_txn(
                    storage,
                    txn,
                    &stmt.table_name,
                    stmt,
                    expr,
                    limits,
                    false,
                )?;
                Ok((action, apply == AlterApply::Applied, Vec::new()))
            })
            .map_err(|e| match e {
                AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                    undefined_table_or_view(storage, &stmt.table_name)
                }
                AlterCheckError::Catalog(other) => map_add_column_error(other),
                AlterCheckError::Sql(sql_err) => sql_err,
            })?;
        return Ok(AlterTableOutcome {
            table_name: stmt.table_name.clone(),
            action,
        });
    }
    // SERIAL・IDENTITY 列（TABLE-24・SQL-80・Issue #3605）。暗黙 SEQUENCE の作成・列の追加・既存行への採番の
    // 埋め戻しを 1 つの write txn で行う（部分状態を残さない）。複数アクション・Tx と同じ helper を共有する。
    if stmt.serial.is_some() || stmt.identity.is_some() {
        let action = storage
            .alter_table_in_single_txn(&stmt.table_name, |txn| {
                let (action, apply) = add_implicit_sequence_column_in_txn(
                    storage,
                    txn,
                    &stmt.table_name,
                    stmt,
                    limits,
                    &mut Vec::new(),
                )?;
                Ok((action, apply == AlterApply::Applied, Vec::new()))
            })
            .map_err(|e| map_alter_check_error_add_column(storage, &stmt.table_name, e))?;
        return Ok(AlterTableOutcome {
            table_name: stmt.table_name.clone(),
            action,
        });
    }
    // 既存 SEQUENCE の DEFAULT nextval（TABLE-24・SQL-80・Issue #3731）。列の追加と既存行への採番の埋め戻しを
    // 1 つの write txn で行う。複数アクション・Tx と同じ helper を共有する。
    if matches!(stmt.default, Some(InsertLiteral::SequenceCall { .. })) {
        let action = storage
            .alter_table_in_single_txn(&stmt.table_name, |txn| {
                let (action, apply) = add_sequence_default_column_in_txn(
                    storage,
                    txn,
                    &stmt.table_name,
                    stmt,
                    limits,
                    false,
                )?;
                Ok((action, apply == AlterApply::Applied, Vec::new()))
            })
            .map_err(|e| map_alter_check_error_add_column(storage, &stmt.table_name, e))?;
        return Ok(AlterTableOutcome {
            table_name: stmt.table_name.clone(),
            action,
        });
    }
    let column = build_add_column_def(storage, stmt, limits, None)?;
    match storage.alter_table_add_column_with_limit(
        &stmt.table_name,
        column,
        limits.max_table_columns(),
    ) {
        Ok(()) => {}
        // 判定と書き込みの間に並行して同名列が追加された場合も `IF NOT EXISTS` なら成功扱い。
        Err(CatalogError::ColumnAlreadyExists(_)) if stmt.if_not_exists => {
            return Ok(add_column_skipped_outcome(stmt));
        }
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_add_column_error(other)),
    }
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddColumn {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// 生成列の ADD COLUMN を write txn 内で適用する共有 helper（TABLE-50・RECOVER-11・Issue #3330）。
/// 単一アクション経路（[`execute_alter_table_add_column`]）と複数アクション経路
/// （[`apply_alter_action_in_txn`]）が呼ぶ。呼び出し元は DDL 権限ゲートと表の存在確認を済ませている。
///
/// 判定順（決定的）: txn 内のスキーマ取得 → `IF NOT EXISTS` の skip → 型名解決
/// （[`build_add_column_def`]）→ 従来の行識別方式の表は `0A000` → 列名の重複 → 候補スキーマ（新しい列を
/// 足したもの）への式の束縛（[`crate::sql::generated_column::bind_generated_column`]。CREATE TABLE と同じ
/// 判定と SQLSTATE）→ カタログへの追加と全テナント・全可視性の全行の計算
/// （`Storage::alter_table_add_generated_column_in_txn`）。束縛を txn 内で行うので判定と書き込みの間に
/// TOCTOU を作らない。評価エラーは固定文言で返り、呼び出し元は commit せず txn を破棄する。
/// `enum_in_txn` が真なら ENUM 型名を txn 上で解決する（共有 write txn の Tx 経路。Issue #3621）。
fn add_generated_column_in_txn(
    storage: &Storage,
    txn: &redb::WriteTransaction,
    table_name: &str,
    stmt: &ValidatedAlterTableAddColumn,
    expr: &crate::sql::udf_call::Expr,
    limits: &SchemaLimits,
    enum_in_txn: bool,
) -> Result<(AlterTableAction, AlterApply), AlterCheckError> {
    let schema = crate::catalog::get_table_schema_in_txn_impl(txn, table_name, false)
        .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
    if stmt.if_not_exists && schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Ok((
            AlterTableAction::AddColumnSkipped {
                column_name: stmt.column_name.clone(),
            },
            AlterApply::Unchanged,
        ));
    }
    let mut column = build_add_column_def(storage, stmt, limits, enum_in_txn.then_some(txn))
        .map_err(AlterCheckError::Sql)?;
    // NoSQL 表層が作る従来方式の表は、生成列の計算点が無いため CREATE TABLE と同じ `0A000`。
    // intentional: docs/design/generated-column.md
    if schema.row_identity() == crate::catalog::RowIdentity::LegacyId {
        return Err(AlterCheckError::Sql(
            SqlSurfaceError::feature_not_supported(
                "generated columns are not supported on this table surface",
            ),
        ));
    }
    if schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Err(alter_in_txn_error(
            CatalogError::ColumnAlreadyExists(stmt.column_name.clone()),
            map_add_column_error,
        ));
    }
    let mut candidate = schema.clone();
    candidate.columns.push(column.clone());
    let mut generated_names: Vec<String> = schema
        .columns
        .iter()
        .filter(|c| c.generated.is_some())
        .map(|c| c.name.clone())
        .collect();
    generated_names.push(column.name.clone());
    let def = crate::sql::generated_column::bind_generated_column(
        expr,
        &column,
        &candidate,
        &generated_names,
    )
    .map_err(AlterCheckError::Sql)?;
    column.generated = Some(def);
    // 呼び出し元の経路によらず、列数上限の判定はカタログ側（物理スロット総数）が行う。
    Storage::alter_table_add_generated_column_in_txn(
        txn,
        table_name,
        column,
        limits.max_table_columns(),
        true,
    )
    .map_err(|e| match e {
        AlterCheckError::Catalog(c) => alter_in_txn_error(c, map_add_column_error),
        other => other,
    })?;
    Ok((
        AlterTableAction::AddColumn {
            column_name: stmt.column_name.clone(),
        },
        AlterApply::Applied,
    ))
}

/// 単一アクション経路の ADD COLUMN の `AlterCheckError` を SQL 表層の契約へ写す
/// （`TableNotFound` は確定済みカタログで `42P01`／`42809` を判別する）。
fn map_alter_check_error_add_column(
    storage: &Storage,
    table_name: &str,
    e: AlterCheckError,
) -> SqlSurfaceError {
    match e {
        AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
            undefined_table_or_view(storage, table_name)
        }
        AlterCheckError::Catalog(other) => map_add_column_error(other),
        AlterCheckError::Sql(sql_err) => sql_err,
    }
}

/// SERIAL 系の暗黙 SEQUENCE の定義値（`CREATE TABLE` と `ADD COLUMN` が共有。TABLE-24・Issue #1694・#3605）。
fn serial_sequence_params(
    kind: crate::sql::ddl_column_type::SerialKind,
) -> crate::catalog::sequence::SequenceParams {
    crate::catalog::sequence::SequenceParams {
        increment: 1,
        min_value: 1,
        max_value: kind.max_value(),
        start: 1,
        cycle: false,
    }
}

/// SERIAL・IDENTITY 列の ADD COLUMN を write txn 内で適用する共有 helper（TABLE-24・SQL-80・Issue #3605）。
/// 単一アクション経路（[`execute_alter_table_add_column`]）と複数アクション・Tx 経路
/// （[`apply_alter_action_in_txn`]）が呼ぶ。呼び出し元は DDL 権限ゲートと表の存在確認を済ませている。
///
/// 判定順（決定的。書き込みの前に決まるものを先に判定する）: txn 内のスキーマ取得 → `IF NOT EXISTS` の skip
/// （SEQUENCE を作らない）→ 型名解決（[`build_add_column_def`]）→ 採番方式以外の行識別方式の表は `0A000` →
/// 列名の重複 → IDENTITY のオプションの意味検証（`22023`）→ カタログ層の本体
/// （`Storage::alter_table_add_implicit_sequence_column_in_txn`。暗黙 SEQUENCE の作成・列の追加・既存行への
/// 採番の埋め戻し・所有者の設定）。判定は txn 内のスキーマで行うので TOCTOU を作らない。失敗は固定文言で返り、
/// 呼び出し元は commit せず txn を破棄する。作った SEQUENCE の内部 ID を `created_sequence_ids` へ積む
/// （複数アクションの一括削除から除くため）。
fn add_implicit_sequence_column_in_txn(
    storage: &Storage,
    txn: &redb::WriteTransaction,
    table_name: &str,
    stmt: &ValidatedAlterTableAddColumn,
    limits: &SchemaLimits,
    created_sequence_ids: &mut Vec<u64>,
) -> Result<(AlterTableAction, AlterApply), AlterCheckError> {
    let schema = crate::catalog::get_table_schema_in_txn_impl(txn, table_name, false)
        .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
    if stmt.if_not_exists && schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Ok((
            AlterTableAction::AddColumnSkipped {
                column_name: stmt.column_name.clone(),
            },
            AlterApply::Unchanged,
        ));
    }
    let column = build_add_column_def(storage, stmt, limits, None).map_err(AlterCheckError::Sql)?;
    // 採番方式以外の表（NoSQL 表層が作る従来方式・移行済みの従来方式）は、挿入が暗黙 SEQUENCE の既定値を
    // 採番するかを確認できていないため、安全側に倒して拒否する（fail-closed）。
    // intentional: docs/design/sequence-namespace-and-ledger.md
    if schema.row_identity() != crate::catalog::RowIdentity::Allocated {
        return Err(AlterCheckError::Sql(
            SqlSurfaceError::feature_not_supported(
                "serial and identity columns cannot be added to this table surface",
            ),
        ));
    }
    if schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Err(alter_in_txn_error(
            CatalogError::ColumnAlreadyExists(stmt.column_name.clone()),
            map_add_column_error,
        ));
    }
    let (params, identity) = match (&stmt.serial, &stmt.identity) {
        (Some(kind), None) => (serial_sequence_params(*kind), None),
        (None, Some((kind, options))) => (
            resolve_identity_sequence_params(&column.ty, options).map_err(AlterCheckError::Sql)?,
            Some(*kind),
        ),
        // 構文段が排他にしている（多層防御。fail-closed）。
        _ => {
            return Err(AlterCheckError::Sql(SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            }))
        }
    };
    let seq_id = storage
        .alter_table_add_implicit_sequence_column_in_txn(
            txn, table_name, column, &params, identity, limits,
        )
        .map_err(|e| match e {
            AlterCheckError::Catalog(c) => alter_in_txn_error(c, map_add_column_error),
            other => other,
        })?;
    created_sequence_ids.push(seq_id);
    Ok((
        AlterTableAction::AddColumn {
            column_name: stmt.column_name.clone(),
        },
        AlterApply::Applied,
    ))
}

/// 既存 SEQUENCE を既定値にする列（`ADD COLUMN <col> <整数型> DEFAULT nextval('<名前>')`）の ADD COLUMN を
/// write txn 内で適用する共有 helper（TABLE-24・SQL-80・Issue #3731）。単一アクション経路・複数アクション・
/// Tx 経路が共有する。呼び出し元は DDL 権限ゲートと表の存在確認を済ませている。
///
/// 判定順（書き込みの前に決まるものを先に判定）: txn 内のスキーマ取得 → `IF NOT EXISTS` の skip（SEQUENCE の
/// 存在も確かめず採番もしない）→ 型解決・DEFAULT の型整合（整数 3 型以外は `42601`）→ 採番方式以外の行識別方式の
/// 表は `0A000` → 列名の重複 → カタログ層の本体（SEQUENCE の存在確認は同じ txn。無ければ SEQUENCE 名で `42P01`）。
/// 失敗は固定文言で返り、呼び出し元は commit せず txn を破棄する。
fn add_sequence_default_column_in_txn(
    storage: &Storage,
    txn: &redb::WriteTransaction,
    table_name: &str,
    stmt: &ValidatedAlterTableAddColumn,
    limits: &SchemaLimits,
    enum_in_txn: bool,
) -> Result<(AlterTableAction, AlterApply), AlterCheckError> {
    let schema = crate::catalog::get_table_schema_in_txn_impl(txn, table_name, false)
        .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
    if stmt.if_not_exists && schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Ok((
            AlterTableAction::AddColumnSkipped {
                column_name: stmt.column_name.clone(),
            },
            AlterApply::Unchanged,
        ));
    }
    let Some(literal) = &stmt.default else {
        return Err(AlterCheckError::Sql(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        }));
    };
    let ty = resolve_column_type(
        storage,
        &stmt.column_type,
        limits,
        enum_in_txn.then_some(txn),
    )
    .map_err(AlterCheckError::Sql)?;
    let collation = check_column_collation(&ty, stmt.collation).map_err(AlterCheckError::Sql)?;
    // 型整合（整数 3 型以外・currval は拒否）。保存形の `Sequence` はカタログ層が付けるので捨てる。
    let ColumnDefault::Sequence(seq_name) =
        add_column_default(&stmt.column_name, &ty, literal).map_err(AlterCheckError::Sql)?
    else {
        return Err(AlterCheckError::Sql(SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        }));
    };
    // 採番方式以外の表（NoSQL 表層が作る従来方式・移行済みの従来方式）は、挿入が列の DEFAULT nextval を
    // 採番するかを確認できていないため、安全側に倒して拒否する（fail-closed）。
    // intentional: docs/design/sequence-namespace-and-ledger.md
    if schema.row_identity() != crate::catalog::RowIdentity::Allocated {
        return Err(AlterCheckError::Sql(
            SqlSurfaceError::feature_not_supported(
                "sequence DEFAULT columns cannot be added to this table surface",
            ),
        ));
    }
    if schema.columns.iter().any(|c| c.name == stmt.column_name) {
        return Err(alter_in_txn_error(
            CatalogError::ColumnAlreadyExists(stmt.column_name.clone()),
            map_add_column_error,
        ));
    }
    let mut column = ColumnDef::new(stmt.column_name.clone(), ty, !stmt.not_null);
    column.collation = collation;
    storage
        .alter_table_add_sequence_default_column_in_txn(
            txn,
            table_name,
            column,
            &seq_name,
            limits.max_table_columns(),
        )
        .map_err(|e| match e {
            // 表は上で確認済みなので、不在は SEQUENCE（表名で読み替えない）。
            AlterCheckError::Catalog(CatalogError::TableNotFound(name)) => {
                AlterCheckError::Sql(SqlSurfaceError::UndefinedTable { name })
            }
            AlterCheckError::Catalog(c) => alter_in_txn_error(c, map_add_column_error),
            other => other,
        })?;
    Ok((
        AlterTableAction::AddColumn {
            column_name: stmt.column_name.clone(),
        },
        AlterApply::Applied,
    ))
}

/// `ADD COLUMN IF NOT EXISTS` が何もしなかったときの応答（Issue #1633）。
fn add_column_skipped_outcome(stmt: &ValidatedAlterTableAddColumn) -> AlterTableOutcome {
    AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddColumnSkipped {
            column_name: stmt.column_name.clone(),
        },
    }
}

/// `ADD COLUMN` 文から `ColumnDef` を組み立てる（型解決・COLLATE 適合・DEFAULT の列型整合と
/// 束縛検証）。単一アクション経路と複数アクション経路（Issue #1633）が共有する。
///
/// `write_txn` が `Some` のとき（共有 write txn 上の明示 Tx。Issue #3621）は、ENUM 型名の解決を確定済み
/// カタログではなくその txn 上で行う（同じ Tx で作った型を使え、同じ Tx で DROP した型は `42704` になる）。
/// autocommit 経路は `None`（読み取り源・中断点を変えない）。
fn build_add_column_def(
    storage: &Storage,
    stmt: &ValidatedAlterTableAddColumn,
    limits: &SchemaLimits,
    write_txn: Option<&redb::WriteTransaction>,
) -> Result<ColumnDef, SqlSurfaceError> {
    let ty = resolve_column_type(storage, &stmt.column_type, limits, write_txn)?;
    let collation = check_column_collation(&ty, stmt.collation)?;
    let default = match &stmt.default {
        None => None,
        Some(literal) => Some(add_column_default(&stmt.column_name, &ty, literal)?),
    };
    let mut column = ColumnDef::new(stmt.column_name.clone(), ty, !stmt.not_null);
    column.collation = collation;
    if let Some(default) = default {
        column = column.with_default(default);
        // TZ 無しの TIMESTAMPTZ 既定値は DDL 時点のセッション TimeZone で固定する（#1575）。
        normalize_timestamptz_default(&mut column)?;
        // 束縛できない DEFAULT（範囲外・桁数超過等）は永続化前に SQLSTATE 付きで拒否する
        // （既存行の読み出し時補完が常に失敗する状態をカタログへ残さない）。
        if let Some(default) = &column.default_expr {
            crate::sql::parser::bind_column_default(&column, default)?;
        }
    }
    Ok(column)
}

/// `ALTER TABLE <table> ADD [CONSTRAINT <name>] UNIQUE (<col>[, ...])` の実行本体
/// （TABLE-16・TASK-204、Issue #1067）。呼び出し元（`core.rs`）は
/// [`require_ddl_permission`] を必ず先に呼んでいる前提。
///
/// 判定順序（決定的。設計 D7）:
/// 1. 対象テーブルの存在確認（`execute_alter_table_add_column` と同じ
///    `undefined_table_or_view` 判定。`42P01`／`42809`）
/// 2. `catalog::Storage::alter_table_add_named_unique_constraint`
///    （単一 write トランザクション内で名前衝突・件数上限・列存在・型・
///    既存行の重複を判定。TOCTOU なし）。
pub(crate) fn execute_alter_table_add_unique(
    storage: &Storage,
    stmt: &ValidatedAlterTableAddUnique,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    match storage.get_table_schema(&stmt.table_name) {
        Ok(_) => {}
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_alter_constraint_error(other)),
    }
    let columns: Vec<&str> = stmt.columns.iter().map(|c| c.as_str()).collect();
    let confirmed_name = storage
        .alter_table_add_named_unique_constraint(
            &stmt.table_name,
            stmt.constraint_name.as_deref(),
            &columns,
        )
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_constraint_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddConstraint {
            constraint_name: confirmed_name,
        },
    })
}

/// `ALTER TABLE <table> ADD [CONSTRAINT <name>] PRIMARY KEY (<col>[, ...])` の実行本体
/// （TABLE-22 (a)(d)・TASK-233、Issue #1196・#1364）。呼び出し元（`core.rs`）は [`require_ddl_permission`] を
/// 必ず先に呼んでいる前提（権限の無い主体への存在オラクル化を防ぐ）。
///
/// 判定順序（決定的）: テーブル存在確認（`42P01`／`42809`）→
/// `catalog::Storage::alter_table_add_named_primary_key`（単一 write txn 内で PK 宣言済み
/// 〔`42P16`〕・名前衝突・スキーマ検証・全テナント既存行の NULL／重複検査を判定。
/// TOCTOU なし）。応答の制約名は明示名、省略時は導出擬似名 `<table>_pkey`。
pub(crate) fn execute_alter_table_add_primary_key(
    storage: &Storage,
    stmt: &crate::sql::allowlist::ValidatedAlterTableAddPrimaryKey,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    let columns: Vec<&str> = stmt.columns.iter().map(|c| c.as_str()).collect();
    let confirmed_name = storage
        .alter_table_add_named_primary_key(
            &stmt.table_name,
            stmt.constraint_name.as_deref(),
            &columns,
        )
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_constraint_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddConstraint {
            constraint_name: confirmed_name,
        },
    })
}

/// `ALTER TABLE <table> DROP CONSTRAINT <name>` の実行本体（Issue #1067）。
/// 呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に呼んでいる
/// 前提。判定順序は [`execute_alter_table_add_unique`] と同じ
/// テーブル存在確認 → 実行本体（`catalog::Storage::alter_table_drop_constraint`。
/// 設計 D7: 名前検索 → CHECK 名なら `0A000`／未検出なら `42704` → FK 依存検査
/// 〔`2BP01`〕）。
pub(crate) fn execute_alter_table_drop_constraint(
    storage: &Storage,
    stmt: &ValidatedAlterTableDropConstraint,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    match storage.get_table_schema(&stmt.table_name) {
        Ok(_) => {}
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_alter_constraint_error(other)),
    }
    storage
        .alter_table_drop_constraint(&stmt.table_name, &stmt.constraint_name)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_constraint_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::DropConstraint {
            constraint_name: stmt.constraint_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> ADD [CONSTRAINT <name>] CHECK (<述語>)` の実行本体
/// （TABLE-16・TASK-204、Issue #1068）。呼び出し元（`core.rs`）は
/// [`require_ddl_permission`] を必ず先に呼んでいる前提。
///
/// 判定順序（決定的。設計 D5）:
/// 1. 対象テーブルの存在確認（`execute_alter_table_add_column` と同じ
///    `undefined_table_or_view` 判定。`42P01`／`42809`）
/// 2. `catalog::Storage::alter_table_add_check_constraint`（単一 write
///    トランザクション内で名前衝突・件数上限・意味論検証・既存行の全件走査を
///    判定。TOCTOU なし）。`AlterCheckError::Sql` は評価エラー・意味論検証
///    エラーの `SqlSurfaceError` をそのまま透過し、`AlterCheckError::Catalog`
///    は [`map_add_check_or_foreign_key_error`] へ委譲する（名前衝突のみ
///    `42710`、他は UNIQUE と共有する [`map_alter_constraint_error`] の契約）。
pub(crate) fn execute_alter_table_add_check(
    storage: &Storage,
    stmt: &ValidatedAlterTableAddCheck,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    match storage.get_table_schema(&stmt.table_name) {
        Ok(_) => {}
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_add_check_or_foreign_key_error(other)),
    }
    let confirmed_name = storage
        .alter_table_add_check_constraint(&stmt.table_name, &stmt.check)
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            AlterCheckError::Catalog(other) => map_add_check_or_foreign_key_error(other),
            AlterCheckError::Sql(sql_err) => sql_err,
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddConstraint {
            constraint_name: confirmed_name,
        },
    })
}

/// `ParsedSql::AlterTable`（[`crate::sql::allowlist::ValidatedAlterTable`]）の
/// 唯一の実行入口（Issue #1067・#1068・#1069）。`core.rs::EngineCore::
/// execute_parsed_in_session` から `require_ddl_permission` 通過後に呼ばれ、
/// 許可形状（`ADD COLUMN`／`ADD [CONSTRAINT] UNIQUE`／
/// `ADD [CONSTRAINT] CHECK`／`DROP CONSTRAINT`／`ADD [CONSTRAINT] FOREIGN KEY`／
/// `DROP COLUMN`／`ALTER COLUMN TYPE`／`ALTER COLUMN SET NOT NULL`／
/// `ALTER COLUMN SET／DROP DEFAULT`〔Issue #1628〕／`RENAME COLUMN`）
/// を対応する実行本体へ振り分ける（構文の許可リスト判定は `sql::allowlist` の
/// 管轄、ディスパッチはここと `core.rs` の管轄という既存の責務分担を維持する）。
pub(crate) fn execute_alter_table(
    storage: &Storage,
    tenant_id: &str,
    validated: &crate::sql::allowlist::ValidatedAlterTable,
    limits: &SchemaLimits,
    check_create: &dyn Fn(u64) -> Result<(), SqlSurfaceError>,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    match validated {
        crate::sql::allowlist::ValidatedAlterTable::Multiple(stmt) => {
            execute_alter_table_multiple(storage, stmt, limits)
        }
        crate::sql::allowlist::ValidatedAlterTable::AddColumn(stmt) => {
            execute_alter_table_add_column(storage, stmt, limits)
        }
        crate::sql::allowlist::ValidatedAlterTable::AddUnique(stmt) => {
            execute_alter_table_add_unique(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AddCheck(stmt) => {
            execute_alter_table_add_check(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::DropConstraint(stmt) => {
            execute_alter_table_drop_constraint(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AddForeignKey(stmt) => {
            execute_alter_table_add_foreign_key(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::DropColumn(stmt) => {
            execute_alter_table_drop_column(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnType(stmt) => {
            execute_alter_table_alter_column_type(storage, stmt, limits)
        }
        crate::sql::allowlist::ValidatedAlterTable::AddPrimaryKey(stmt) => {
            execute_alter_table_add_primary_key(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnSetNotNull(stmt) => {
            execute_alter_table_alter_column_set_not_null(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnDropNotNull(stmt) => {
            execute_alter_table_alter_column_drop_not_null(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnDropExpression(stmt) => {
            execute_alter_table_alter_column_drop_expression(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnSetDefault(stmt) => {
            execute_alter_table_alter_column_set_default(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::AlterColumnDropDefault(stmt) => {
            execute_alter_table_alter_column_drop_default(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::RenameColumn(stmt) => {
            execute_alter_table_rename_column(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::RenameTable(stmt) => {
            execute_alter_table_rename_table(storage, stmt)
        }
        crate::sql::allowlist::ValidatedAlterTable::SetSchema(stmt) => {
            execute_alter_table_set_schema(storage, tenant_id, stmt, check_create)
        }
        crate::sql::allowlist::ValidatedAlterTable::RowSecurity(stmt) => {
            execute_alter_table_row_security(storage, tenant_id, stmt)
        }
    }
}

/// `ALTER TABLE <table> <アクション>, <アクション>, ...` の実行本体（TABLE-39 (5) のポインタ、
/// Issue #1633）。呼び出し元（[`execute_alter_table`]）は `core.rs` が
/// [`require_ddl_permission`] を先に通した後に呼ぶ。
///
/// 全アクションを `Storage::alter_table_in_single_txn` の単一 write txn 内で適用する。途中の
/// アクションが失敗したら txn ごと破棄され何も適用されない（カタログ・世代とも不変）。適用順は
/// PostgreSQL の `AlterTablePass` に倣い、pass（`DROP COLUMN` → `ADD COLUMN` →
/// 列属性変更〔SET／DROP NOT NULL・SET／DROP DEFAULT〕）の昇順で、同じ pass 内は記述順。応答の `actions` は記述順に並べ直す。各アクションは txn 内のスキーマ（前のアクションの
/// 結果を含む）に対して判定し、エラーの SQLSTATE は単一アクション経路と同じ写像を使う。
/// いずれのアクションもカタログを変えなかった場合（`IF NOT EXISTS` の skip・冪等な no-op のみ）は
/// commit せず世代も進めない。
pub(crate) fn execute_alter_table_multiple(
    storage: &Storage,
    stmt: &ValidatedAlterTableMultiple,
    limits: &SchemaLimits,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    let actions: Vec<&ValidatedAlterTable> = stmt.actions.iter().collect();
    let results = storage
        .alter_table_in_single_txn(&stmt.table_name, |txn| {
            run_alter_actions_in_txn(storage, txn, &stmt.table_name, &actions, limits, false)
        })
        .map_err(|e| map_alter_check_error(storage, &stmt.table_name, e))?
        .0;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::Multiple {
            actions: results.into_iter().flatten().collect(),
        },
    })
}

/// 複数アクション経路のエラー（[`AlterCheckError`]）を SQL 表層の契約へ写す。`TableNotFound` は
/// 確定済みカタログで `42P01`／`42809` を判別する（ビュー・索引は Tx 内で作れないため、共有 write txn 版
/// [`execute_alter_table_in_txn`] でも食い違わない）。
fn map_alter_check_error(
    storage: &Storage,
    table_name: &str,
    e: AlterCheckError,
) -> SqlSurfaceError {
    match e {
        AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
            undefined_table_or_view(storage, table_name)
        }
        AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
        AlterCheckError::Sql(sql_err) => sql_err,
    }
}

/// [`run_alter_actions_in_txn`] の結果（記述順の各アクションの結果・いずれかがカタログを変えたか・
/// 道連れに削除した所有 SEQUENCE の内部 ID）。
///
/// 第 1 要素は（記述順の各アクションの結果・暗黙 SEQUENCE を実際に作ったか）の組。
type AlterActionsApplied = ((Vec<Option<AlterTableAction>>, bool), bool, Vec<u64>);

/// 複数アクション（単一アクションを含む）を write txn 内で pass 順に適用する共通本体
/// （[`execute_alter_table_multiple`] の autocommit と、共有 write txn 版
/// [`execute_alter_table_in_txn`] が共有する。第 2 の適用経路を作らない）。戻り値は
/// （記述順の結果・いずれかがカタログを変えたか・道連れに削除した所有 SEQUENCE の内部 ID）。
/// `enum_in_txn` は ADD COLUMN の ENUM 型名を txn 上で解決するか（Tx 経路のみ真。Issue #3621）。
fn run_alter_actions_in_txn(
    storage: &Storage,
    txn: &redb::WriteTransaction,
    table_name: &str,
    actions: &[&ValidatedAlterTable],
    limits: &SchemaLimits,
    enum_in_txn: bool,
) -> Result<AlterActionsApplied, AlterCheckError> {
    let mut order: Vec<usize> = (0..actions.len()).collect();
    // 安定ソート: 同じ pass 内は記述順を保つ。
    let type_targets: Vec<&str> = actions
        .iter()
        .filter_map(|a| match a {
            ValidatedAlterTable::AlterColumnType(t) => Some(t.column_name.as_str()),
            _ => None,
        })
        .collect();
    order.sort_by_key(|&i| {
        actions
            .get(i)
            .map_or(u8::MAX, |a| alter_action_pass(a, &type_targets))
    });
    reject_multi_type_with_shared_check_in_txn(txn, table_name, &type_targets)?;
    let mut results: Vec<Option<AlterTableAction>> = vec![None; actions.len()];
    let mut changed = false;
    let mut live_checked = false;
    // DROP COLUMN した列名。所有 SEQUENCE の削除・依存検査は全アクション適用後に行う。
    let mut dropped_columns: Vec<String> = Vec::new();
    // 同じ文で作った暗黙 SEQUENCE の内部 ID（`DROP COLUMN m, ADD COLUMN m SERIAL` の新しい SEQUENCE を、
    // 同名の列の所有 SEQUENCE の一括削除から守る。Issue #3605）。
    let mut created_sequence_ids: Vec<u64> = Vec::new();
    for &i in &order {
        let Some(action) = actions.get(i) else {
            continue;
        };
        // 列属性変更 pass に入る前に、DROP／ADD pass の結果として生存列が残っていることを
        // 確かめる（0 本のまま属性変更が内部エラーにならないよう、ここで 42601 にする）。
        if !live_checked && alter_action_pass(action, &type_targets) >= ALTER_PASS_ATTRIBUTES {
            Storage::ensure_table_has_live_column_in_txn(txn, table_name)
                .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
            live_checked = true;
        }
        let (done, apply) = apply_alter_action_in_txn(
            storage,
            txn,
            table_name,
            action,
            limits,
            &mut dropped_columns,
            enum_in_txn,
            &mut created_sequence_ids,
        )?;
        changed |= apply == AlterApply::Applied;
        if let Some(slot) = results.get_mut(i) {
            *slot = Some(done);
        }
    }
    // DROP COLUMN の「生存列 1 本以上」検証は中間状態では保留しているため、全アクション
    // 適用後にここで検証する（最後の列を置き換える `ADD COLUMN b, DROP COLUMN a` 等を許す。
    // 0 本のままなら単一 DROP と同じ 42601 で txn ごと破棄）。
    Storage::ensure_table_has_live_column_in_txn(txn, table_name)
        .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
    // 全アクション適用後のスキーマで、削除列が所有する SEQUENCE の依存検査・削除を行う
    // （同じ文で DEFAULT を外した／参照列を落とした場合は依存なしとして通す）。
    let dropped_sequence_ids = Storage::drop_owned_sequences_of_columns_in_txn(
        txn,
        table_name,
        &dropped_columns,
        &created_sequence_ids,
    )
    .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
    // 暗黙 SEQUENCE（SERIAL・IDENTITY）を実際に作ったか（`IF NOT EXISTS` で skip した採番列は積まれない）。
    Ok((
        (results, !created_sequence_ids.is_empty()),
        changed,
        dropped_sequence_ids,
    ))
}

/// 複数の `ALTER COLUMN TYPE` を含む文で、2 本以上の型変更対象列を同時に参照する CHECK を持つ表を
/// 固定文言の `0A000` で拒否する（fail-closed）。型変更は列ごとに CHECK を再検証するため、
/// `CHECK (a = b)` の表で両列を同じ文で変えると、最終状態では満たすのに途中の状態で `23514` になり
/// PostgreSQL（最終状態を検証する）と挙動が割れる。txn ごと破棄されるため副作用は残らない。
/// CHECK の列の再計算に失敗した場合も拒否側に倒す。
fn reject_multi_type_with_shared_check_in_txn(
    txn: &redb::WriteTransaction,
    table_name: &str,
    type_targets: &[&str],
) -> Result<(), AlterCheckError> {
    if type_targets.len() < 2 {
        return Ok(());
    }
    let schema = crate::catalog::get_table_schema_in_txn_impl(txn, table_name, false)
        .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
    let shared = schema.checks().iter().any(|c| {
        match crate::sql::check_constraint::recompute_referenced_columns(&schema, c) {
            Ok(columns) => {
                type_targets
                    .iter()
                    .filter(|t| {
                        columns.iter().any(|col| col == *t) || c.columns.iter().any(|col| col == *t)
                    })
                    .count()
                    >= 2
            }
            Err(_) => true,
        }
    });
    if shared {
        return Err(AlterCheckError::Sql(SqlSurfaceError::FeatureNotSupported {
            detail: "ALTER COLUMN TYPE of several columns referenced by the same CHECK constraint in one ALTER TABLE is not supported".to_string(),
        }));
    }
    Ok(())
}

/// 共有 write txn で適用できる `ALTER TABLE` の形なら対象の表名を返す（`ADD COLUMN`・`DROP COLUMN`・
/// `ALTER COLUMN SET/DROP NOT NULL`・`SET/DROP DEFAULT`・`DROP EXPRESSION` と、それらと `ALTER COLUMN TYPE` だけの複数アクション。および単独の
/// `ADD [CONSTRAINT] UNIQUE／PRIMARY KEY／CHECK／FOREIGN KEY`・`DROP CONSTRAINT`・`RENAME TO`・
/// `RENAME COLUMN`・`ALTER COLUMN TYPE`。SQL-80・Issue #3313・#3552・#3715）。それ以外（制約・改名を含む複数アクション）は `None`（呼び出し元が writer を取る前に `0A000` で
/// 拒否する。fail-closed）。行セキュリティの切替の単独形は、呼び出し元（`core/txn_ddl.rs`）が本関数より前に
/// 権限・ポリシーの DDL と同じ入口へ、`SET SCHEMA` の単独形も専用の入口（Issue #4026）へ回して受理するため、ここでは `None` のままでよい。
pub(crate) fn alter_table_in_txn_target(validated: &ValidatedAlterTable) -> Option<&str> {
    match validated {
        // 複数アクションの各アクションにも形式フィルタを適用する（制約・改名を
        // 複数アクションの中から Tx 内へ持ち込ませない。構文段の拒否と二重の防御）。入れ子の Multiple は
        // 構文段で作られないため拒否する。
        ValidatedAlterTable::Multiple(stmt) => stmt
            .actions
            .iter()
            .all(multi_action_child_in_txn)
            .then_some(stmt.table_name.as_str()),
        ValidatedAlterTable::AddColumn(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::DropColumn(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnSetNotNull(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnDropNotNull(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnSetDefault(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnDropDefault(stmt) => Some(stmt.table_name.as_str()),
        // 単独形のみ（SQL-80・Issue #3552）。複数アクションの子としては受理しない。
        ValidatedAlterTable::AddUnique(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AddPrimaryKey(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AddCheck(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AddForeignKey(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::DropConstraint(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::RenameColumn(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::RenameTable(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnType(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::AlterColumnDropExpression(stmt) => Some(stmt.table_name.as_str()),
        ValidatedAlterTable::SetSchema(_) | ValidatedAlterTable::RowSecurity(_) => None,
    }
}

/// 複数アクションの子として共有 write txn で適用できる形か（`ADD COLUMN`・`DROP COLUMN`・
/// `ALTER COLUMN SET/DROP NOT NULL`・`SET/DROP DEFAULT`・`DROP EXPRESSION`・`ALTER COLUMN TYPE`。Issue #3313・#3715・#4370）。制約の追加・削除・改名は
/// 単独形だけを受理し（Issue #3552）、複数アクションの中では構文段と同じく拒否する。
fn multi_action_child_in_txn(action: &ValidatedAlterTable) -> bool {
    matches!(action, ValidatedAlterTable::AlterColumnType(_)) || column_action_single_in_txn(action)
}

/// 単独形として列アクションの経路（[`run_alter_actions_in_txn`]）で適用する形か（型変更は含まない）。
fn column_action_single_in_txn(action: &ValidatedAlterTable) -> bool {
    matches!(
        action,
        ValidatedAlterTable::AddColumn(_)
            | ValidatedAlterTable::DropColumn(_)
            | ValidatedAlterTable::AlterColumnSetNotNull(_)
            | ValidatedAlterTable::AlterColumnDropNotNull(_)
            | ValidatedAlterTable::AlterColumnSetDefault(_)
            | ValidatedAlterTable::AlterColumnDropDefault(_)
            | ValidatedAlterTable::AlterColumnDropExpression(_)
    )
}

/// `ALTER TABLE` を共有 write txn（明示・暗黙 Tx）の中で適用する（SQL-80・Issue #3313・#3552）。受理するのは
/// `ADD COLUMN`・`DROP COLUMN`・`ALTER COLUMN SET/DROP NOT NULL`・`SET/DROP DEFAULT`・`DROP EXPRESSION` と、
/// それらと `ALTER COLUMN TYPE` だけの複数アクション、および単独の制約の追加・削除・改名・型変更（[`execute_constraint_alter_in_txn`]）。
/// 適用の本体は自動コミット側と同じ catalog の `*_in_txn` 本体で、スキーマは常に write txn 内のもの
/// （同じ Tx で作った表・前の文の変更を含む）を読む。それ以外の形（制約や
/// 改名を含む複数アクション）は `0A000`（何も適用しない。行セキュリティの切替・`SET SCHEMA` は呼び出し元が先に受理する）。
/// 戻り値の第 2 要素は DROP COLUMN が道連れに削除した所有 SEQUENCE の内部 ID（commit 成功後に採番器から捨てる）、
/// 第 3 要素は全アクションのうちカタログを変えたものがあったか（`false` は全て冪等な no-op。呼び出し元が
/// DDL を積んだ印を巻き戻すのに使う）、第 4 要素は暗黙 SEQUENCE（SERIAL・IDENTITY）を実際に作ったか
/// （`IF NOT EXISTS` で skip した採番列は含めない。Issue #4027）。
pub(crate) fn execute_alter_table_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedAlterTable,
    limits: &SchemaLimits,
) -> Result<(AlterTableOutcome, Vec<u64>, bool, bool), SqlSurfaceError> {
    let Some(table_name) = alter_table_in_txn_target(validated) else {
        return Err(SqlSurfaceError::transaction_feature_not_supported(
            "this ALTER TABLE action is not supported inside a transaction block",
        ));
    };
    if !matches!(validated, ValidatedAlterTable::Multiple(_))
        && !column_action_single_in_txn(validated)
    {
        return execute_constraint_alter_in_txn(storage, write_txn, validated, limits)
            .map(|(o, d, c)| (o, d, c, false));
    }
    let actions: Vec<&ValidatedAlterTable> = match validated {
        ValidatedAlterTable::Multiple(stmt) => stmt.actions.iter().collect(),
        _ => vec![validated],
    };
    // 対象表の存在確認は write txn で行う（同じ Tx で作った表を確定済みカタログの 42P01 で見失わない）。
    match crate::catalog::get_table_schema_in_txn_impl(write_txn, table_name, false) {
        Ok(_) => {}
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view_in_txn(write_txn, table_name));
        }
        Err(other) => return Err(map_drop_alter_column_error(other)),
    }
    let changed = std::cell::Cell::new(false);
    let ((results, created_sequence), dropped_sequence_ids) =
        Storage::alter_table_in_shared_txn(write_txn, table_name, |txn| {
            let applied =
                run_alter_actions_in_txn(storage, txn, table_name, &actions, limits, true)?;
            changed.set(applied.1);
            Ok(applied)
        })
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view_in_txn(write_txn, table_name)
            }
            other => map_alter_check_error(storage, table_name, other),
        })?;
    let done: Vec<AlterTableAction> = results.into_iter().flatten().collect();
    let action = match validated {
        ValidatedAlterTable::Multiple(_) => AlterTableAction::Multiple { actions: done },
        _ => done
            .into_iter()
            .next()
            .ok_or_else(|| SqlSurfaceError::Internal {
                detail: "internal error".to_string(),
            })?,
    };
    Ok((
        AlterTableOutcome {
            table_name: table_name.to_string(),
            action,
        },
        dropped_sequence_ids,
        changed.get(),
        created_sequence,
    ))
}

/// 共有 write txn 内の `AlterCheckError` を SQL 表層の契約へ写す（自動コミットの各 `execute_alter_table_*` と
/// 同じ写像 `map` を通す）。`TableNotFound` は対象表の不在として write txn から `42P01`／`42809` を判別する。
fn map_constraint_alter_in_txn_error(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    e: AlterCheckError,
    map: fn(CatalogError) -> SqlSurfaceError,
) -> SqlSurfaceError {
    match e {
        AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
            undefined_table_or_view_in_txn(write_txn, table_name)
        }
        AlterCheckError::Catalog(other) => map(other),
        AlterCheckError::Sql(sql_err) => sql_err,
    }
}

/// 対象表のスキーマを write txn から読む（不在は `42P01`／`42809`、読み出し失敗は `map` で fail-closed）。
/// 自動コミットの存在確認・事前判定が確定済みカタログから読むのに対し、Tx では同じ Tx で作った表・
/// 前の文の変更を含む write txn の状態を読む（SQL-80 V1・V3）。
fn schema_in_txn(
    write_txn: &redb::WriteTransaction,
    table_name: &str,
    map: fn(CatalogError) -> SqlSurfaceError,
) -> Result<TableSchema, SqlSurfaceError> {
    match crate::catalog::get_table_schema_in_txn_impl(write_txn, table_name, false) {
        Ok(schema) => Ok(schema),
        Err(CatalogError::TableNotFound(_)) => {
            Err(undefined_table_or_view_in_txn(write_txn, table_name))
        }
        Err(other) => Err(map(other)),
    }
}

/// 単独の制約の追加・削除・改名・型変更を共有 write txn（明示・暗黙 Tx）の中で適用する（SQL-80・
/// Issue #3552）。`ADD [CONSTRAINT] UNIQUE／PRIMARY KEY／CHECK／FOREIGN KEY`・`DROP CONSTRAINT`・
/// `RENAME TO`・`RENAME COLUMN`・`ALTER COLUMN TYPE` の各形について、自動コミットの
/// `execute_alter_table_*` と同じ判定順・同じ写像（SQLSTATE・文言）・同じ catalog の `*_in_txn` 本体を通す
/// （第 2 の実装を作らない）。`Err` の場合は呼び出し側が Tx を復帰不可の失敗にする（部分適用を commit しない）。
///
/// 呼び出し元は `core::txn_ddl`（DDL 権限ゲート・writer 取得・DDL 済みの印の後）で、`ALTER TABLE` の
/// 形が [`alter_table_in_txn_target`] を通っていること・一時表と SCHEMA 配下の表は振り分け段で拒否済みで
/// あることが前提。戻り値は [`execute_alter_table_in_txn`] と同じ（所有 SEQUENCE の削除は無いので空、
/// 変更は常にあるので `true`）。
fn execute_constraint_alter_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedAlterTable,
    limits: &SchemaLimits,
) -> Result<(AlterTableOutcome, Vec<u64>, bool), SqlSurfaceError> {
    let (table_name, action) = match validated {
        ValidatedAlterTable::AddUnique(stmt) => {
            schema_in_txn(write_txn, &stmt.table_name, map_alter_constraint_error)?;
            let columns: Vec<&str> = stmt.columns.iter().map(|c| c.as_str()).collect();
            let (confirmed_name, _) =
                Storage::alter_table_in_shared_txn(write_txn, &stmt.table_name, |txn| {
                    let name = Storage::alter_table_add_named_unique_constraint_in_txn(
                        txn,
                        &stmt.table_name,
                        stmt.constraint_name.as_deref(),
                        &columns,
                    )?;
                    Ok((name, true, Vec::new()))
                })
                .map_err(|e| {
                    map_constraint_alter_in_txn_error(
                        write_txn,
                        &stmt.table_name,
                        e,
                        map_alter_constraint_error,
                    )
                })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::AddConstraint {
                    constraint_name: confirmed_name,
                },
            )
        }
        ValidatedAlterTable::AddPrimaryKey(stmt) => {
            schema_in_txn(write_txn, &stmt.table_name, map_drop_alter_column_error)?;
            let columns: Vec<&str> = stmt.columns.iter().map(|c| c.as_str()).collect();
            let (confirmed_name, _) =
                Storage::alter_table_in_shared_txn(write_txn, &stmt.table_name, |txn| {
                    let name = Storage::alter_table_add_named_primary_key_in_txn(
                        txn,
                        &stmt.table_name,
                        stmt.constraint_name.as_deref(),
                        &columns,
                    )?;
                    Ok((name, true, Vec::new()))
                })
                .map_err(|e| {
                    map_constraint_alter_in_txn_error(
                        write_txn,
                        &stmt.table_name,
                        e,
                        map_alter_constraint_error,
                    )
                })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::AddConstraint {
                    constraint_name: confirmed_name,
                },
            )
        }
        ValidatedAlterTable::AddCheck(stmt) => {
            schema_in_txn(
                write_txn,
                &stmt.table_name,
                map_add_check_or_foreign_key_error,
            )?;
            let (confirmed_name, _) =
                Storage::alter_table_in_shared_txn(write_txn, &stmt.table_name, |txn| {
                    let name = Storage::alter_table_add_check_constraint_in_txn(
                        txn,
                        &stmt.table_name,
                        &stmt.check,
                    )?;
                    Ok((name, true, Vec::new()))
                })
                .map_err(|e| {
                    map_constraint_alter_in_txn_error(
                        write_txn,
                        &stmt.table_name,
                        e,
                        map_add_check_or_foreign_key_error,
                    )
                })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::AddConstraint {
                    constraint_name: confirmed_name,
                },
            )
        }
        ValidatedAlterTable::AddForeignKey(stmt) => {
            let schema = schema_in_txn(
                write_txn,
                &stmt.table_name,
                map_add_check_or_foreign_key_error,
            )?;
            precheck_add_foreign_key(&schema, stmt)?;
            let (confirmed_name, _) =
                Storage::alter_table_in_shared_txn(write_txn, &stmt.table_name, |txn| {
                    let name = Storage::alter_table_add_foreign_key_in_txn(
                        txn,
                        &stmt.table_name,
                        stmt.constraint_name.as_deref(),
                        stmt.foreign_key.clone(),
                    )?;
                    Ok((name, true, Vec::new()))
                })
                .map_err(|e| match e {
                    // 参照先（親）表の不在は、エラーが運ぶ親表名のまま写す（自動コミットと同じ。子表名で
                    // 一律に置き換えない）。
                    AlterCheckError::Catalog(CatalogError::TableNotFound(name))
                        if name != stmt.table_name =>
                    {
                        map_add_check_or_foreign_key_error(CatalogError::TableNotFound(name))
                    }
                    other => map_constraint_alter_in_txn_error(
                        write_txn,
                        &stmt.table_name,
                        other,
                        map_add_check_or_foreign_key_error,
                    ),
                })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::AddConstraint {
                    constraint_name: confirmed_name,
                },
            )
        }
        ValidatedAlterTable::DropConstraint(stmt) => {
            schema_in_txn(write_txn, &stmt.table_name, map_alter_constraint_error)?;
            Storage::alter_table_in_shared_txn(write_txn, &stmt.table_name, |txn| {
                Storage::alter_table_drop_constraint_in_txn(
                    txn,
                    &stmt.table_name,
                    &stmt.constraint_name,
                )?;
                Ok(((), true, Vec::new()))
            })
            .map_err(|e| {
                map_constraint_alter_in_txn_error(
                    write_txn,
                    &stmt.table_name,
                    e,
                    map_alter_constraint_error,
                )
            })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::DropConstraint {
                    constraint_name: stmt.constraint_name.clone(),
                },
            )
        }
        ValidatedAlterTable::RenameColumn(stmt) => {
            let schema = schema_in_txn(write_txn, &stmt.table_name, map_drop_alter_column_error)?;
            reject_pseudo_id_rename(&schema, &stmt.column_name, &stmt.new_column_name)?;
            Storage::alter_table_in_shared_txn_with_notes(write_txn, &stmt.table_name, |txn| {
                let notes = Storage::alter_table_rename_column_in_txn(
                    txn,
                    &stmt.table_name,
                    &stmt.column_name,
                    &stmt.new_column_name,
                )?;
                Ok(((), notes, Vec::new()))
            })
            .map_err(|e| {
                map_constraint_alter_in_txn_error(
                    write_txn,
                    &stmt.table_name,
                    e,
                    map_rename_column_error,
                )
            })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::RenameColumn {
                    column_name: stmt.column_name.clone(),
                    new_column_name: stmt.new_column_name.clone(),
                },
            )
        }
        ValidatedAlterTable::RenameTable(stmt) => {
            schema_in_txn(write_txn, &stmt.table_name, map_drop_alter_column_error)?;
            // 改名先は同じ SCHEMA に置く（自動コミットと同じ。TABLE-27・Issue #1717）。
            let new_key =
                crate::catalog::namespace::sibling_key(&stmt.table_name, &stmt.new_table_name)
                    .map_err(crate::catalog::table_lookup_error)?;
            // 旧名・新名・子表の `note_ddl`・世代 bump は本体が行う（`alter_table_in_shared_txn` を通さない。
            // 旧名を二重に bump しない）。
            Storage::alter_table_rename_in_txn(write_txn, &stmt.table_name, &new_key).map_err(
                |e| match e {
                    AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                        undefined_table_or_view_in_txn(write_txn, &stmt.table_name)
                    }
                    AlterCheckError::Catalog(CatalogError::TableAlreadyExists(name)) => {
                        SqlSurfaceError::duplicate_table(name)
                    }
                    AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
                    AlterCheckError::Sql(sql_err) => sql_err,
                },
            )?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::RenameTable {
                    new_table_name: stmt.new_table_name.clone(),
                },
            )
        }
        ValidatedAlterTable::AlterColumnType(stmt) => {
            let (target, collation) =
                prepare_alter_type_in_txn(storage, write_txn, stmt, limits, true)?;
            Storage::alter_table_in_shared_txn_with_notes(write_txn, &stmt.table_name, |txn| {
                let notes = Storage::alter_table_alter_column_type_collated_in_txn(
                    txn,
                    &stmt.table_name,
                    &stmt.column_name,
                    &target,
                    collation,
                    stmt.using.as_ref(),
                )?;
                Ok(((), notes, Vec::new()))
            })
            .map_err(|e| {
                map_constraint_alter_in_txn_error(
                    write_txn,
                    &stmt.table_name,
                    e,
                    map_drop_alter_column_error,
                )
            })?;
            (
                stmt.table_name.as_str(),
                AlterTableAction::AlterColumnType {
                    column_name: stmt.column_name.clone(),
                },
            )
        }
        // 呼び出し元が [`alter_table_in_txn_target`] で受理した形だけを渡す。それ以外へ到達した場合は
        // fail-closed で拒否する（何も適用しない）。
        ValidatedAlterTable::Multiple(_)
        | ValidatedAlterTable::AddColumn(_)
        | ValidatedAlterTable::DropColumn(_)
        | ValidatedAlterTable::AlterColumnSetNotNull(_)
        | ValidatedAlterTable::AlterColumnDropNotNull(_)
        | ValidatedAlterTable::AlterColumnSetDefault(_)
        | ValidatedAlterTable::AlterColumnDropDefault(_)
        | ValidatedAlterTable::AlterColumnDropExpression(_)
        | ValidatedAlterTable::SetSchema(_)
        | ValidatedAlterTable::RowSecurity(_) => {
            return Err(SqlSurfaceError::transaction_feature_not_supported(
                "this ALTER TABLE action is not supported inside a transaction block",
            ));
        }
    };
    Ok((
        AlterTableOutcome {
            table_name: table_name.to_string(),
            action,
        },
        Vec::new(),
        true,
    ))
}

/// `ALTER COLUMN TYPE` の事前処理（疑似 `id` の拒否・目標型の解決・照合・変換可否）を write txn 上のスキーマで行い、
/// 解決した目標型と保存する照合を返す。単独形の Tx 経路と複数アクションの TYPE が共有する。
/// - 前提: DDL 権限ゲートと表の存在確認の後。スキーマは前のアクションの結果を含む
/// - `enum_in_txn`: 真なら ENUM 型名を write txn 上で解決し、解決後に生存も確かめる
fn prepare_alter_type_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    stmt: &ValidatedAlterTableAlterColumnType,
    limits: &SchemaLimits,
    enum_in_txn: bool,
) -> Result<(ColumnType, Option<crate::collation::Collation>), SqlSurfaceError> {
    let schema = schema_in_txn(write_txn, &stmt.table_name, map_drop_alter_column_error)?;
    reject_pseudo_id_column(&schema, &stmt.column_name)?;
    let target = resolve_alter_target_type(
        storage,
        &stmt.column_type,
        limits,
        enum_in_txn.then_some(write_txn),
    )?;
    let collation = check_column_collation(&target, stmt.collation)?;
    if enum_in_txn {
        ensure_enum_types_alive_in_txn(write_txn, &target)?;
    }
    precheck_alter_type_conversion_with_schema(&schema, stmt, &target)?;
    Ok((target, collation))
}

/// 型変更の目標型が ENUM（配列の要素を含む）なら、その型が write txn 上にも存在することを確かめる
/// （同じ Tx で `DROP TYPE` した型への変更を `42704` で拒否する。SQL-80・Issue #3552）。
fn ensure_enum_types_alive_in_txn(
    write_txn: &redb::WriteTransaction,
    target: &ColumnType,
) -> Result<(), SqlSurfaceError> {
    let def = match target {
        ColumnType::Enum(def) => Some(def),
        ColumnType::Array(array) => array.enum_def(),
        _ => None,
    };
    let Some(def) = def else {
        return Ok(());
    };
    match crate::catalog::get_enum_type_in_write_txn(write_txn, def.name()) {
        Ok(_) => Ok(()),
        Err(CatalogError::TypeNotFound(_)) => Err(SqlSurfaceError::UndefinedType {
            name: def.name().to_string(),
        }),
        Err(other) => Err(map_drop_alter_column_error(other)),
    }
}

/// 複数アクションの型変更 pass の番号（[`alter_action_pass`] 参照）。
const ALTER_PASS_TYPE: u8 = 1;
/// 複数アクションの ADD COLUMN pass の番号。
const ALTER_PASS_ADD: u8 = 2;
/// 複数アクションの列属性変更 pass の番号。
const ALTER_PASS_ATTRIBUTES: u8 = 3;

/// 複数アクションの適用順（PostgreSQL の `AlterTablePass` 相当）。数値が小さいほど先に適用する。
/// 複数アクションに含められない種別は構文段で拒否済みのため最後尾（到達しない）に置く。
/// `type_targets` は同じ文の `ALTER COLUMN TYPE` の対象列名。その列への `DROP DEFAULT`・`DROP NOT NULL` は
/// PostgreSQL と同じく型変更より先に効かせるため DROP pass へ前倒しする（型変更を含まない文の順は不変）。
fn alter_action_pass(action: &ValidatedAlterTable, type_targets: &[&str]) -> u8 {
    match action {
        // `DROP EXPRESSION` も PostgreSQL の `AT_PASS_DROP` と同じ pass（同じ pass 内は記述順）。
        ValidatedAlterTable::DropColumn(_) | ValidatedAlterTable::AlterColumnDropExpression(_) => 0,
        ValidatedAlterTable::AlterColumnDropDefault(d)
            if type_targets.contains(&d.column_name.as_str()) =>
        {
            0
        }
        ValidatedAlterTable::AlterColumnDropNotNull(d)
            if type_targets.contains(&d.column_name.as_str()) =>
        {
            0
        }
        ValidatedAlterTable::AlterColumnType(_) => ALTER_PASS_TYPE,
        ValidatedAlterTable::AddColumn(_) => ALTER_PASS_ADD,
        // 列属性変更（SET／DROP NOT NULL・SET／DROP DEFAULT）は ADD COLUMN の後に記述順で適用する
        // （同一 pass 内は安定ソートで記述順を保つ）。
        ValidatedAlterTable::AlterColumnSetNotNull(_)
        | ValidatedAlterTable::AlterColumnDropNotNull(_)
        | ValidatedAlterTable::AlterColumnSetDefault(_)
        | ValidatedAlterTable::AlterColumnDropDefault(_) => ALTER_PASS_ATTRIBUTES,
        _ => u8::MAX,
    }
}

/// write txn 内の [`CatalogError`] を複数アクション経路のエラーへ写す。`TableNotFound` は
/// txn を破棄した後で `42P01`／`42809` を判別するため未変換のまま返し、それ以外は各アクション
/// 種別の写像 `map` で `SqlSurfaceError` にする。
fn alter_in_txn_error(
    e: CatalogError,
    map: fn(CatalogError) -> SqlSurfaceError,
) -> AlterCheckError {
    match e {
        CatalogError::TableNotFound(_) => AlterCheckError::Catalog(e),
        other => AlterCheckError::Sql(map(other)),
    }
}

/// 複数アクションの 1 個を write txn 内で適用する。前提・判定は単一アクション経路の
/// `execute_alter_table_*` と同じで、スキーマは txn 内のもの（前のアクションの結果を含む）を使う。
/// txn 内から `Storage` の write txn を開く API は呼ばない（書き込みゲートの再入で `55P03`
/// になるため）。`ENUM` 型名の解決元は `enum_in_txn` で決まる。真（共有 write txn の Tx 経路。
/// Issue #3621）なら `txn` 上で解決し、偽（autocommit）なら読み取り専用の `storage` 経由の確定済みカタログ。
#[allow(clippy::too_many_arguments)] // 共有 write txn の状態（削除列・採番 ID・ENUM 解決源）を引き回すため 8 引数
fn apply_alter_action_in_txn(
    storage: &Storage,
    txn: &redb::WriteTransaction,
    table_name: &str,
    action: &ValidatedAlterTable,
    limits: &SchemaLimits,
    dropped_columns: &mut Vec<String>,
    enum_in_txn: bool,
    created_sequence_ids: &mut Vec<u64>,
) -> Result<(AlterTableAction, AlterApply), AlterCheckError> {
    use crate::catalog::{get_table_schema_in_txn, get_table_schema_in_txn_impl};
    match action {
        ValidatedAlterTable::AddColumn(stmt) => {
            // DROP COLUMN pass 直後は生存列 0 本の中間状態がありうる（全アクション適用後に検証する）。
            let schema = get_table_schema_in_txn_impl(txn, table_name, false)
                .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
            reject_pseudo_id_column(&schema, &stmt.column_name).map_err(AlterCheckError::Sql)?;
            if stmt.if_not_exists && schema.columns.iter().any(|c| c.name == stmt.column_name) {
                return Ok((
                    AlterTableAction::AddColumnSkipped {
                        column_name: stmt.column_name.clone(),
                    },
                    AlterApply::Unchanged,
                ));
            }
            // 生成列は全行の計算を伴うため、専用の helper（単一アクション経路と共有）で適用する。
            if let Some(expr) = &stmt.generated {
                return add_generated_column_in_txn(
                    storage,
                    txn,
                    table_name,
                    stmt,
                    expr,
                    limits,
                    enum_in_txn,
                );
            }
            // SERIAL・IDENTITY 列は暗黙 SEQUENCE の作成と既存行への採番の埋め戻しを伴うため、専用の helper
            // （単一アクション経路と共有）で適用する（Issue #3605）。
            if stmt.serial.is_some() || stmt.identity.is_some() {
                return add_implicit_sequence_column_in_txn(
                    storage,
                    txn,
                    table_name,
                    stmt,
                    limits,
                    created_sequence_ids,
                );
            }
            // 既存 SEQUENCE の DEFAULT nextval は既存行への採番の埋め戻しを伴うため専用の helper で適用する（Issue #3731）。
            if matches!(stmt.default, Some(InsertLiteral::SequenceCall { .. })) {
                return add_sequence_default_column_in_txn(
                    storage,
                    txn,
                    table_name,
                    stmt,
                    limits,
                    enum_in_txn,
                );
            }
            let column = build_add_column_def(storage, stmt, limits, enum_in_txn.then_some(txn))
                .map_err(AlterCheckError::Sql)?;
            let max_columns =
                Storage::prevalidate_add_column(table_name, &column, limits.max_table_columns())
                    .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
            Storage::alter_table_add_column_in_txn(txn, table_name, column, max_columns, true)
                .map_err(|e| alter_in_txn_error(e, map_add_column_error))?;
            Ok((
                AlterTableAction::AddColumn {
                    column_name: stmt.column_name.clone(),
                },
                AlterApply::Applied,
            ))
        }
        ValidatedAlterTable::DropColumn(stmt) => {
            let map = map_drop_alter_column_error;
            Storage::validate_alter_column_target_except_id(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map))?;
            let schema = get_table_schema_in_txn_impl(txn, table_name, false)
                .map_err(|e| alter_in_txn_error(e, map))?;
            reject_pseudo_id_column(&schema, &stmt.column_name).map_err(AlterCheckError::Sql)?;
            // 所有 SEQUENCE は削除せず、列名だけ記録する（全アクション適用後に呼び出し元が一括処理）。
            // `CASCADE` で連鎖削除した生成列も記録する（Issue #3331）。
            let (_, cascaded) = Storage::alter_table_drop_column_with_behavior_in_txn(
                txn,
                table_name,
                &stmt.column_name,
                stmt.behavior,
                true,
                false,
            )
            .map_err(|e| alter_in_txn_error(e, map))?;
            dropped_columns.extend(cascaded);
            dropped_columns.push(stmt.column_name.clone());
            Ok((
                AlterTableAction::DropColumn {
                    column_name: stmt.column_name.clone(),
                },
                AlterApply::Applied,
            ))
        }
        ValidatedAlterTable::AlterColumnDropExpression(stmt) => {
            Storage::validate_alter_column_target(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
            let apply = Storage::alter_table_drop_expression_in_txn(
                txn,
                table_name,
                &stmt.column_name,
                stmt.if_exists,
            )
            .map_err(|e| match e {
                // `TableNotFound` は txn 破棄後に `42P01`／`42809` を判別するため未変換で返す。
                AlterCheckError::Catalog(c @ CatalogError::TableNotFound(_)) => {
                    AlterCheckError::Catalog(c)
                }
                other => AlterCheckError::Sql(map_drop_expression_error(other)),
            })?;
            Ok((
                AlterTableAction::AlterColumnDropExpression {
                    column_name: stmt.column_name.clone(),
                },
                apply,
            ))
        }
        ValidatedAlterTable::AlterColumnSetNotNull(stmt) => {
            let map = map_alter_column_nullability_error;
            Storage::validate_alter_column_target(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map))?;
            let apply =
                Storage::alter_table_set_not_null_in_txn(txn, table_name, &stmt.column_name)
                    .map_err(|e| alter_in_txn_error(e, map))?;
            Ok((
                AlterTableAction::AlterColumnSetNotNull {
                    column_name: stmt.column_name.clone(),
                },
                apply,
            ))
        }
        ValidatedAlterTable::AlterColumnDropNotNull(stmt) => {
            let map = map_alter_column_nullability_error;
            Storage::validate_alter_column_target(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map))?;
            let apply =
                Storage::alter_table_drop_not_null_in_txn(txn, table_name, &stmt.column_name)
                    .map_err(|e| alter_in_txn_error(e, map))?;
            Ok((
                AlterTableAction::AlterColumnDropNotNull {
                    column_name: stmt.column_name.clone(),
                },
                apply,
            ))
        }
        ValidatedAlterTable::AlterColumnSetDefault(stmt) => {
            let map = map_alter_column_default_error;
            let schema = get_table_schema_in_txn(txn, table_name)
                .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
            let probe = prepare_set_default_probe(&schema, stmt).map_err(AlterCheckError::Sql)?;
            Storage::validate_alter_column_target(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map))?;
            let apply = Storage::alter_table_set_default_expr_in_txn(
                txn,
                table_name,
                &stmt.column_name,
                &probe.ty,
                probe.default_expr.clone(),
            )
            .map_err(|e| alter_in_txn_error(e, map))?;
            Ok((
                AlterTableAction::AlterColumnSetDefault {
                    column_name: stmt.column_name.clone(),
                },
                apply,
            ))
        }
        ValidatedAlterTable::AlterColumnDropDefault(stmt) => {
            let map = map_alter_column_default_error;
            let schema = get_table_schema_in_txn(txn, table_name)
                .map_err(|e| alter_in_txn_error(e, map_drop_alter_column_error))?;
            let ty = schema
                .columns
                .iter()
                .find(|c| c.name == stmt.column_name)
                .map(|c| c.ty.clone())
                .ok_or_else(|| {
                    AlterCheckError::Sql(SqlSurfaceError::UndefinedColumn {
                        name: stmt.column_name.clone(),
                    })
                })?;
            Storage::validate_alter_column_target(table_name, &stmt.column_name)
                .map_err(|e| alter_in_txn_error(e, map))?;
            let apply = Storage::alter_table_set_default_expr_in_txn(
                txn,
                table_name,
                &stmt.column_name,
                &ty,
                None,
            )
            .map_err(|e| alter_in_txn_error(e, map))?;
            Ok((
                AlterTableAction::AlterColumnDropDefault {
                    column_name: stmt.column_name.clone(),
                },
                apply,
            ))
        }
        ValidatedAlterTable::AlterColumnType(stmt) => {
            // 同じ文の DROP COLUMN（連鎖削除を含む）の列を USING が読む形は、元の表で評価する
            // PostgreSQL と値が変わりうるため拒否する（構文段で直接の参照は拒否済み）。
            if let Some(using) = &stmt.using {
                let referenced = std::cell::RefCell::new(Vec::<String>::new());
                let _ = crate::sql::check_constraint::map_expr_idents(using, &|name| {
                    referenced.borrow_mut().push(name.to_string());
                    name.to_string()
                });
                if referenced
                    .into_inner()
                    .iter()
                    .any(|r| dropped_columns.contains(r))
                {
                    return Err(AlterCheckError::Sql(SqlSurfaceError::FeatureNotSupported {
                        detail: "ALTER COLUMN TYPE USING cannot reference a column changed by another action of the same ALTER TABLE".to_string(),
                    }));
                }
            }
            let (target, collation) =
                prepare_alter_type_in_txn(storage, txn, stmt, limits, enum_in_txn)
                    .map_err(AlterCheckError::Sql)?;
            let notes = Storage::alter_table_alter_column_type_collated_in_txn(
                txn,
                table_name,
                &stmt.column_name,
                &target,
                collation,
                stmt.using.as_ref(),
            )?;
            // 型変更の DDL 印は現在常に空。返すようになったら、ラッパーを notes 付きへ広げるまで fail-closed。
            if !notes.is_empty() {
                return Err(AlterCheckError::Sql(SqlSurfaceError::Internal {
                    detail: "internal error".to_string(),
                }));
            }
            Ok((
                AlterTableAction::AlterColumnType {
                    column_name: stmt.column_name.clone(),
                },
                AlterApply::Applied,
            ))
        }
        // 構文段（`into_validated_alter_table`）が複数アクションから除外済みの種別。到達した場合は
        // fail-closed で拒否する（何も適用しない）。
        ValidatedAlterTable::Multiple(_)
        | ValidatedAlterTable::AddUnique(_)
        | ValidatedAlterTable::AddCheck(_)
        | ValidatedAlterTable::DropConstraint(_)
        | ValidatedAlterTable::AddForeignKey(_)
        | ValidatedAlterTable::AddPrimaryKey(_)
        | ValidatedAlterTable::RenameColumn(_)
        | ValidatedAlterTable::RenameTable(_)
        | ValidatedAlterTable::SetSchema(_)
        | ValidatedAlterTable::RowSecurity(_) => {
            Err(AlterCheckError::Sql(SqlSurfaceError::FeatureNotSupported {
                detail: "multiple ALTER TABLE actions including this action are not supported"
                    .to_string(),
            }))
        }
    }
}

/// `ALTER TABLE <table> ADD [CONSTRAINT <name>] FOREIGN KEY (<col>[, ...])
/// REFERENCES ...` の実行本体（TABLE-22・TASK-233、Issue #1069）。呼び出し元
/// （`core.rs`）は [`require_ddl_permission`] を必ず先に呼んでいる前提。
///
/// 判定順序（決定的。設計 F7）:
/// 1. 対象テーブル（子）の存在確認（`execute_alter_table_add_column` と同じ
///    `undefined_table_or_view` 判定。`42P01`／`42809`）
/// 2. `catalog::Storage::alter_table_add_foreign_key`（単一 write トランザクション内で
///    名前衝突・件数上限・参照先解決・既存行の参照整合性検証を判定。TOCTOU なし）
///
/// 参照先（親）テーブルの不在・種別不一致は `TableNotFound`／`WrongObjectKind`
/// として返るが、これは**親テーブル名**についての判定であり、子テーブル名の
/// 判定（上記 1.）とは別物であるため、`map_alter_constraint_error` はエラーが
/// 運ぶ名前をそのまま使う（子表名で固定しない）。
pub(crate) fn execute_alter_table_add_foreign_key(
    storage: &Storage,
    stmt: &crate::sql::allowlist::ValidatedAlterTableAddForeignKey,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    match storage.get_table_schema(&stmt.table_name) {
        Ok(schema) => precheck_add_foreign_key(&schema, stmt)?,
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_add_check_or_foreign_key_error(other)),
    }
    let confirmed_name = storage
        .alter_table_add_foreign_key(
            &stmt.table_name,
            stmt.constraint_name.as_deref(),
            stmt.foreign_key.clone(),
        )
        .map_err(|e| match e {
            CatalogError::TableNotFound(name) if name == stmt.table_name => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            other => map_add_check_or_foreign_key_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AddConstraint {
            constraint_name: confirmed_name,
        },
    })
}

/// `ADD FOREIGN KEY` の、スキーマだけに依存する事前判定（時刻 DEFAULT 列への `SET DEFAULT` の禁止と、
/// 生成列を参照元に含む FK の禁止アクション。TABLE-50・Issue #3327）。自動コミット
/// （[`execute_alter_table_add_foreign_key`]。確定済みカタログのスキーマ）と共有 write txn 版
/// （[`execute_constraint_alter_in_txn`]。write txn のスキーマ）が同じ判定を通す（Issue #3552）。
fn precheck_add_foreign_key(
    schema: &TableSchema,
    stmt: &crate::sql::allowlist::ValidatedAlterTableAddForeignKey,
) -> Result<(), SqlSurfaceError> {
    reject_time_default_set_default(&schema.columns, std::slice::from_ref(&stmt.foreign_key))?;
    // 生成列を参照元に含む FK の禁止アクションは `CREATE TABLE` と同じ検査・同じ `42601`
    // （TABLE-50・Issue #3327）。
    let generated_names: Vec<&str> = schema
        .columns
        .iter()
        .filter(|c| c.generated.is_some())
        .map(|c| c.name.as_str())
        .collect();
    crate::sql::allowlist::reject_generated_fk_referential_actions(
        std::slice::from_ref(&stmt.foreign_key),
        &generated_names,
    )
}

/// `ALTER TABLE ... ADD CONSTRAINT` の CHECK・FOREIGN KEY 経路専用の写像
/// （TABLE-22・ERR-6、Issue #1195）。制約名衝突だけを `42710`
/// （[`SqlSurfaceError::DuplicateObject`]）へ写像し、他の variant は
/// [`map_alter_constraint_error`] へ委譲する（UNIQUE は `42P07` のまま）。
fn map_add_check_or_foreign_key_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ConstraintAlreadyExists(name) => SqlSurfaceError::duplicate_object(name),
        other => map_alter_constraint_error(other),
    }
}

/// `Storage::alter_table_add_named_unique_constraint`／
/// `Storage::alter_table_drop_constraint`／`Storage::alter_table_add_check_constraint`
/// （の `AlterCheckError::Catalog` 内側）／`Storage::alter_table_add_foreign_key`
/// の [`CatalogError`] を SQL 表層の契約へ写像する（設計 D4・F5、Issue #1067・
/// #1068・#1069）。ERR-6 の既存行のみを使い、新しい `wire_code` は追加しない——
/// `ADD UNIQUE`・`DROP CONSTRAINT` 経路の制約名衝突は索引名衝突と同じ `42P07`
/// （[`SqlSurfaceError::DuplicateTable`] を流用。CHECK・FOREIGN KEY 経路は
/// `map_add_check_or_foreign_key_error` が先に `42710` へ写像する）、未検出は `DROP INDEX` と同じ `42704`
/// （[`SqlSurfaceError::UndefinedObject`]）、`FOREIGN KEY` の宣言不正は `42830`
/// （[`SqlSurfaceError::invalid_foreign_key`]。`execute_create_table` と同じ
/// 写像）、既存行違反は `23503`（[`SqlSurfaceError::ForeignKeyViolation`]。
/// `TenantWriteError::ForeignKeyViolation` と同じ固定文言）。エラー文言に
/// テナント・行内容・redb 内部詳細は含めない（security.md P0）。
fn map_alter_constraint_error(e: CatalogError) -> SqlSurfaceError {
    if let Some(mapped) = map_alter_shared_user_errors(&e) {
        return mapped;
    }
    match e {
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::ColumnNotFound(name) => SqlSurfaceError::UndefinedColumn { name },
        CatalogError::AmbiguousColumn(name) => SqlSurfaceError::AmbiguousColumn { name },
        CatalogError::ConstraintAlreadyExists(name) => SqlSurfaceError::DuplicateTable { name },
        CatalogError::MultiplePrimaryKeys(table) => {
            SqlSurfaceError::invalid_table_definition(table)
        }
        CatalogError::ConstraintNotFound(name) => SqlSurfaceError::UndefinedObject { name },
        CatalogError::ConstraintLimitExceeded(detail) => {
            SqlSurfaceError::PayloadTooLarge { detail }
        }
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::UniqueConstraintViolation => SqlSurfaceError::UniqueViolation,
        CatalogError::InvalidForeignKey(detail) => SqlSurfaceError::invalid_foreign_key(detail),
        CatalogError::ForeignKeyViolation => SqlSurfaceError::ForeignKeyViolation,
        // 既存行に主キー構成列の NULL がある（`ADD PRIMARY KEY`。TABLE-22 (d)、
        // Issue #1196）。文言に含めるのは列名（スキーマ情報）のみ。
        CatalogError::NotNullConstraintViolation(column) => {
            SqlSurfaceError::not_null_violation(column)
        }
        // 行識別方式が未対応の組み合わせ（採番方式の表の暗黙 id 前提の経路など）は固定文言の `0A000`
        // （TABLE-23・Issue #2199。入力不正ではない）。
        CatalogError::Invalid(detail)
            if detail == crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE =>
        {
            SqlSurfaceError::FeatureNotSupported { detail }
        }
        CatalogError::Invalid(detail) => SqlSurfaceError::UnsupportedSyntax { detail },
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で書き込み
        // ゲートの待機上限を超えた。他の DDL・書き込み入口と同じく `55P03`。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        // ストレージ側の内部破損・想定外事象・本 DDL からは到達しないはずの
        // variant はいずれも詳細を露出しない `Internal`（`XX000`）へ丸める
        // （fail-closed。ワイルドカード腕を置かず全 variant を明示列挙する
        // ことで、将来の追加 variant をコンパイラに検出させる）。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::Backend(_)
        | CatalogError::CorruptSchema(_)
        | CatalogError::TableAlreadyExists(_)
        | CatalogError::ColumnAlreadyExists(_)
        | CatalogError::RowNotFound(_)
        | CatalogError::IncompatibleRowKeyFormat
        | CatalogError::TableGenerationCounterOverflow
        | CatalogError::TypeNotFound(_)
        | CatalogError::TypeAlreadyExists(_)
        | CatalogError::ViewNotFound(_)
        | CatalogError::DependentViewsExist(_)
        | CatalogError::ViewDefinitionChanged(_)
        | CatalogError::ViewReferenceCycle(_)
        | CatalogError::ViewLimitExceeded(_)
        | CatalogError::SchemaAlreadyExists(_)
        | CatalogError::SchemaNotFound(_)
        | CatalogError::ReservedSchemaName(_)
        | CatalogError::BuiltinSchema(_)
        | CatalogError::NotObjectOwner
        | CatalogError::ProtectedColumn(_)
        | CatalogError::IncompatibleTypeChange { .. }
        | CatalogError::TooManyColumns { .. }
        | CatalogError::IndexAlreadyExists(_)
        | CatalogError::IndexNotFound(_)
        | CatalogError::IndexKindMismatch(_)
        | CatalogError::IndexCollationNotSupported(_)
        | CatalogError::ColumnInPrimaryKey(_)
        | CatalogError::IndexLimitExceeded(_) => SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        },
    }
}

/// `ALTER TABLE <table> DROP COLUMN <column>` の実行本体（TABLE-19・SQL-23、
/// Issue #1167）。呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に
/// 呼んでいる前提。判定順序: テーブル存在確認（`42P01`／`42809`）→
/// `catalog::Storage::alter_table_drop_column`（単一 write txn 内。墓標方式の
/// O(1) 削除・世代 bump 込み）。写像は [`map_drop_alter_column_error`]。
pub(crate) fn execute_alter_table_drop_column(
    storage: &Storage,
    stmt: &ValidatedAlterTableDropColumn,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = table_schema_or_missing(storage, &stmt.table_name)?;
    reject_pseudo_id_column(&schema, &stmt.column_name)?;
    storage
        .alter_table_drop_column_with_behavior(&stmt.table_name, &stmt.column_name, stmt.behavior)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_drop_alter_column_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::DropColumn {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> RENAME [COLUMN] <old> TO <new>` の実行本体（TABLE-38 の
/// ポインタ、Issue #1619）。呼び出し元（`core.rs`）は [`require_ddl_permission`] を
/// 必ず先に呼んでいる前提。
///
/// 判定順序（決定的）: テーブル存在確認（`42P01`／`42809`）→
/// `catalog::Storage::alter_table_rename_column`（単一 write txn 内。改名元の不在
/// `42703` → 改名先の衝突 `42701` → 依存オブジェクトの拒否 `0A000` → ビュー定義の追随
/// 〔追随できない形は `0A000`、本文サイズ超過は `54000`。Issue #1621〕。カタログ名のみを
/// 書き換え行ストアには触れない）。写像は [`map_rename_column_error`]。
pub(crate) fn execute_alter_table_rename_column(
    storage: &Storage,
    stmt: &ValidatedAlterTableRenameColumn,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = table_schema_or_missing(storage, &stmt.table_name)?;
    reject_pseudo_id_rename(&schema, &stmt.column_name, &stmt.new_column_name)?;
    storage
        .alter_table_rename_column(&stmt.table_name, &stmt.column_name, &stmt.new_column_name)
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            AlterCheckError::Catalog(other) => map_rename_column_error(other),
            AlterCheckError::Sql(sql_err) => sql_err,
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::RenameColumn {
            column_name: stmt.column_name.clone(),
            new_column_name: stmt.new_column_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> RENAME TO <new>` の実行本体（TABLE-38 のポインタ、Issue #1623）。
/// 呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に呼んでいる前提。
///
/// 判定順序（決定的）: テーブル存在確認（`42P01`／`42809`）→
/// `catalog::Storage::alter_table_rename`（単一 write txn 内。改名先の衝突 `42P07` →
/// ビュー定義の追随〔単純形は付け替え、評価後射影形は `0A000`、本文超過は `54000`。
/// Issue #1625〕→ 制約・FK・索引宣言を含むカタログ・行ストア・世代・`operation_id` 台帳の
/// 付け替え。Issue #1624・#1625）。
pub(crate) fn execute_alter_table_rename_table(
    storage: &Storage,
    stmt: &ValidatedAlterTableRenameTable,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    // 改名先は同じ SCHEMA に置く（`s.t RENAME TO t2` は `s.t2`。新しい名前は修飾できない。
    // TABLE-27・Issue #1717）。
    let new_key = crate::catalog::namespace::sibling_key(&stmt.table_name, &stmt.new_table_name)
        .map_err(crate::catalog::table_lookup_error)?;
    storage
        .alter_table_rename(&stmt.table_name, &new_key)
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            AlterCheckError::Catalog(CatalogError::TableAlreadyExists(name)) => {
                SqlSurfaceError::duplicate_table(name)
            }
            AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
            AlterCheckError::Sql(sql_err) => sql_err,
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::RenameTable {
            new_table_name: stmt.new_table_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> ENABLE／DISABLE／FORCE／NO FORCE ROW LEVEL SECURITY` の実行本体（RLS-13 の
/// ポインタ、Issue #2275）。呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に通している
/// 前提（権限の無いセッションへ表の有無を返さない）。DDL を実行できる主体を「所有者」の代替とする。
///
/// 状態は `(表, tenant_id)` 単位で `Storage::alter_table_row_security` が単一 write txn で更新する。
/// 判定順序: 表の存在確認（不在 `42P01`・ビュー等 `42809`）→ 状態の遷移。状態が変わらない再指定は
/// 成功の no-op。ここが外す・付けるのは利用者ポリシーの適用だけで、テナント境界には触れない。
pub(crate) fn execute_alter_table_row_security(
    storage: &Storage,
    tenant_id: &str,
    stmt: &crate::sql::allowlist::ValidatedAlterTableRowSecurity,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    execute_alter_table_row_security_in(storage, None, tenant_id, stmt).map(|(o, _)| o)
}

/// [`execute_alter_table_row_security`] の書き込み先を選べる版。第 2 要素は状態が変わったか
/// （再指定の no-op は `false`。明示 Tx の呼び出し元が DDL を積んだ印を巻き戻すのに使う。SQL-80・Issue #3316）。
pub(crate) fn execute_alter_table_row_security_in(
    storage: &Storage,
    target: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    stmt: &crate::sql::allowlist::ValidatedAlterTableRowSecurity,
) -> Result<(AlterTableOutcome, bool), SqlSurfaceError> {
    let applied = storage
        .alter_table_row_security_in(target, tenant_id, &stmt.table_name, stmt.action)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_drop_alter_column_error(other),
        })?;
    let changed = matches!(applied, crate::catalog::AlterApply::Applied);
    Ok((
        AlterTableOutcome {
            table_name: stmt.table_name.clone(),
            action: AlterTableAction::RowSecurity {
                action: stmt.action,
            },
        },
        changed,
    ))
}

/// `ALTER TABLE <table> SET SCHEMA <schema>` の実行本体（TABLE-27 (7) のポインタ、Issue #1716・#3198。
/// 設計記録 D7）。呼び出し元（`core.rs`）は [`require_ddl_permission`] を必ず先に通している前提。
/// `check_create` は移動先 SCHEMA（内部 ID）への CREATE 権限の検査（`core.rs` が
/// `schema_privilege::check_schema_create` を束縛して渡す）。
///
/// 判定順序（決定的。権限の無い主体へ存在情報を返さない）: 表の存在確認（`42P01`／`42809`）→ 移動先の
/// 解決（`public` は ASCII の大小を無視。`pg_temp`・`pg_catalog`・`information_schema` は `0A000`。それ以外は
/// `(tenant_id, name)` の 1 回 get で、無い名前〔他テナントの SCHEMA を含む〕は同一の `3F000`）→
/// 境界（`public` とテナント SCHEMA の間は双方向とも `42501`。fail-closed）→ 移動元と移動先が同じなら
/// 何も書かない成功（no-op）→ 移動先の CREATE 権限（`42501`）→ [`Storage::alter_table_set_schema`]
/// （表・索引・制約・`OWNED BY` の SEQUENCE を単一 txn で移す。名前の衝突は `42P07`、関数・matview の依存と
/// SEQUENCE の外部参照は `2BP01`。ビューは移さない）。
pub(crate) fn execute_alter_table_set_schema(
    storage: &Storage,
    tenant_id: &str,
    stmt: &ValidatedAlterTableSetSchema,
    check_create: &dyn Fn(u64) -> Result<(), SqlSurfaceError>,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    execute_alter_table_set_schema_in(storage, None, tenant_id, stmt, check_create)
        .map(|(outcome, _)| outcome)
}

/// [`execute_alter_table_set_schema`] の書き込み先を選べる版（判定順は 1 つ）。`target` が `Some` のときは
/// 存在確認・移動先の解決・本体をすべてその共有 write txn から行う（明示・暗黙 Tx。SQL-80・Issue #4026）。
/// 第 2 要素は移動先のキーの一覧（先頭が表。実際に移したときだけ `Some`。no-op は `None`）。
pub(crate) fn execute_alter_table_set_schema_in(
    storage: &Storage,
    target: Option<&redb::WriteTransaction>,
    tenant_id: &str,
    stmt: &ValidatedAlterTableSetSchema,
    check_create: &dyn Fn(u64) -> Result<(), SqlSurfaceError>,
) -> Result<(AlterTableOutcome, Option<Vec<String>>), SqlSurfaceError> {
    match target {
        Some(w) => {
            schema_in_txn(w, &stmt.table_name, map_drop_alter_column_error)?;
        }
        None => ensure_table_exists(storage, &stmt.table_name)?,
    }
    let target_name = stmt.schema_name.as_str();
    let target_id: Option<u64> = if target_name.eq_ignore_ascii_case("public") {
        None
    } else if target_name.eq_ignore_ascii_case("pg_temp")
        || target_name.eq_ignore_ascii_case("pg_catalog")
        || target_name.eq_ignore_ascii_case("information_schema")
    {
        return Err(SqlSurfaceError::feature_not_supported(
            "ALTER TABLE SET SCHEMA to a system schema is not supported",
        ));
    } else {
        let found = match target {
            Some(w) => crate::catalog::namespace::schema_id_in_txn(w, tenant_id, target_name),
            None => storage.schema_id(tenant_id, target_name),
        };
        match found {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                return Err(SqlSurfaceError::InvalidSchemaName {
                    name: target_name.to_string(),
                })
            }
            Err(e) => return Err(map_schema_error(e, "ALTER TABLE SET SCHEMA failed")),
        }
    };
    let source = crate::catalog::namespace::RelationKey::parse(&stmt.table_name)
        .map_err(crate::catalog::table_lookup_error)?;
    let outcome = || AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::SetSchema {
            schema_name: stmt.schema_name.clone(),
        },
    };
    match (source, target_id) {
        // `public` から `public`: 何も書かない成功（PostgreSQL と同じ）。
        (crate::catalog::namespace::RelationKey::Public(_), None) => Ok((outcome(), None)),
        // 意図的な拒否: 共有の `public` の表（全テナントの行を持つ）をテナントの SCHEMA へ移すと他テナントの
        // 行の所有が移りうる。逆向き（SCHEMA 配下の表を共有の `public` へ戻す）も同じ境界の越境になるため、
        // 両方向とも拒否する（設計記録 D7・TABLE-27 (7) のポインタ。fail-closed）。
        (crate::catalog::namespace::RelationKey::Public(_), Some(_))
        | (crate::catalog::namespace::RelationKey::InSchema { .. }, None) => {
            Err(SqlSurfaceError::InsufficientPrivilege)
        }
        (
            crate::catalog::namespace::RelationKey::InSchema {
                schema_id: from_id,
                name,
            },
            Some(to_id),
        ) => {
            // 同じ SCHEMA への移動は何も書かない成功（権限・衝突も判定しない。PostgreSQL と同じ）。
            if from_id == to_id {
                return Ok((outcome(), None));
            }
            check_create(to_id)?;
            let new_key = crate::catalog::namespace::RelationKey::InSchema {
                schema_id: to_id,
                name,
            }
            .encode();
            let moved = match target {
                Some(w) => {
                    Storage::alter_table_set_schema_in_txn(w, tenant_id, &stmt.table_name, &new_key)
                }
                // 自動コミット側は移動先の一覧を使わない（表のキーだけを返す）。
                None => storage
                    .alter_table_set_schema(tenant_id, &stmt.table_name, &new_key)
                    .map(|()| vec![new_key.clone()]),
            };
            let moved = moved.map_err(|e| match e {
                AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => match target {
                    Some(w) => undefined_table_or_view_in_txn(w, &stmt.table_name),
                    None => undefined_table_or_view(storage, &stmt.table_name),
                },
                AlterCheckError::Catalog(CatalogError::TableAlreadyExists(name)) => {
                    SqlSurfaceError::duplicate_table(
                        crate::catalog::namespace::relation_name_part(&name).to_string(),
                    )
                }
                AlterCheckError::Catalog(
                    CatalogError::DependentObjectsStillExist(name)
                    | CatalogError::DependentViewsExist(name),
                ) => SqlSurfaceError::DependentObjectsStillExist {
                    name: crate::catalog::namespace::relation_name_part(&name).to_string(),
                },
                AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
                AlterCheckError::Sql(sql_err) => sql_err,
            })?;
            Ok((outcome(), Some(moved)))
        }
    }
}

/// `ALTER TABLE <table> ALTER COLUMN <column> TYPE <型>` の実行本体（TABLE-19・
/// SQL-23、Issue #1167）。前提は [`execute_alter_table_drop_column`] と同じ。
/// 判定順序: テーブル存在確認 → 目標型の解決（[`resolve_alter_target_type`]。
/// 未登録 ENUM は `42601`）→ 変換可否の事前判定（[`precheck_alter_type_conversion`]。
/// TABLE-40・Issue #1635）→ `catalog::Storage::alter_table_alter_column_type`
/// （単一 write txn 内で NUMERIC 範囲検証〔`42601`〕→ 列・型互換性判定〔`42804`〕→
/// 拡大変換なら全テナント既存行の再エンコード〔Issue #1361。PK／UNIQUE／FK 列も受理し
/// 索引を失効させる。Issue #1402〕。文字列系の縮小・`CHAR(n)` 変換は超過行を `22001`・重複を
/// `23505`・FK 違反を `23503`／`42804` で拒否し表は不変。Issue #1567））。
pub(crate) fn execute_alter_table_alter_column_type(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnType,
    limits: &SchemaLimits,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = table_schema_or_missing(storage, &stmt.table_name)?;
    reject_pseudo_id_column(&schema, &stmt.column_name)?;
    let target = resolve_alter_target_type(storage, &stmt.column_type, limits, None)?;
    let collation = check_column_collation(&target, stmt.collation)?;
    precheck_alter_type_conversion(storage, stmt, &target)?;
    storage
        .alter_table_alter_column_type_collated(
            &stmt.table_name,
            &stmt.column_name,
            &target,
            collation,
            stmt.using.as_ref(),
        )
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
            // 拡大変換後の CHECK 再検証失敗（`23514`・式評価エラー。Issue #1427）。
            AlterCheckError::Sql(sql_err) => sql_err,
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnType {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `ALTER COLUMN TYPE` の変換可否の事前判定（TABLE-40、Issue #1635）。DDL 権限ゲート・表の
/// 存在確認・目標型の解決の後に呼ばれる（権限の無い主体への存在オラクルにしない）。
///
/// - `USING` あり: 式を旧スキーマで束縛・型検査する（[`crate::sql::alter_using`]）。早期検証
///   だけで、行の書き換えはカタログが write txn 内で式を束縛し直して行う（Issue #1636）。
///   副作用は無い。
/// - `USING` 省略: 旧型から新型への代入変換が規則表（SQL-47）に無い組を `42804`（`USING` の
///   指定を促す固定文言）で拒否する。代入変換がある組は、カタログが全行を書き換えて受理する。
///   規則表の外の型（VECTOR・ENUM）は、従来どおりカタログの互換性判定（`42804`。TABLE-19 の
///   契約）に任せる。
/// - 列が見つからない場合はカタログの既存判定（`42703`）に委ねる。
fn precheck_alter_type_conversion(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnType,
    target: &ColumnType,
) -> Result<(), SqlSurfaceError> {
    let schema = storage
        .get_table_schema(&stmt.table_name)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_drop_alter_column_error(other),
        })?;
    precheck_alter_type_conversion_with_schema(&schema, stmt, target)
}

/// [`precheck_alter_type_conversion`] のスキーマを受け取る本体（自動コミットは確定済みカタログ、共有
/// write txn 版は write txn から読んだスキーマを渡す。判定のロジックは 1 つ。Issue #3552）。
fn precheck_alter_type_conversion_with_schema(
    schema: &TableSchema,
    stmt: &ValidatedAlterTableAlterColumnType,
    target: &ColumnType,
) -> Result<(), SqlSurfaceError> {
    let Some((index, column)) = schema
        .columns
        .iter()
        .enumerate()
        .find(|(_, c)| c.name == stmt.column_name)
    else {
        return Ok(());
    };
    if let Some(using) = &stmt.using {
        // 早期検証（束縛エラー・`42804`）だけを行う。式の束縛は、カタログが write txn 内で
        // 旧スキーマに対してやり直す（TOCTOU 対策）。行は読まない。
        crate::sql::alter_using::bind_alter_conversion(Some(using), schema, index, target)?;
        return Ok(());
    }
    if crate::sql::cast::column_assignment_convertible(&column.ty, target) == Some(false) {
        return Err(SqlSurfaceError::datatype_mismatch(format!(
            "column {:?} cannot be cast automatically to type {}; specify a USING expression",
            stmt.column_name,
            crate::sql::cast::cast_type_of_column(target)
                .map(|t| t.pg_label())
                .unwrap_or_default()
        )));
    }
    Ok(())
}

/// `ALTER TABLE <table> ALTER COLUMN <column> SET NOT NULL` の実行本体（TABLE-39 (3)、
/// Issue #1631）。前提は [`execute_alter_table_drop_column`] と同じ（`core.rs` が
/// [`require_ddl_permission`] を先に通す）。判定順序: テーブル存在確認 →
/// `catalog::Storage::alter_table_set_not_null`（単一 write txn 内で全テナント・全可視性の
/// 既存行の NULL 検査〔`23502`〕と FK 宣言の整合検査〔`42830`〕を行い、拒否時は副作用ゼロ）。
fn execute_alter_table_alter_column_set_not_null(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnSetNotNull,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    storage
        .alter_table_set_not_null(&stmt.table_name, &stmt.column_name)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_column_nullability_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnSetNotNull {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> ALTER COLUMN <column> DROP NOT NULL` の実行本体（TABLE-39 (4)、
/// Issue #1632）。前提は [`execute_alter_table_drop_column`] と同じ（`core.rs` が
/// [`require_ddl_permission`] を先に通す）。判定順序: テーブル存在確認 →
/// `catalog::Storage::alter_table_drop_not_null`（主キー構成列〔`42P16`〕・VECTOR 列・FK 参照先側
/// の整合〔`42830`〕を検査し、拒否時は副作用ゼロ。既存行は走査しない）。
fn execute_alter_table_alter_column_drop_not_null(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnDropNotNull,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    storage
        .alter_table_drop_not_null(&stmt.table_name, &stmt.column_name)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_column_nullability_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnDropNotNull {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> ALTER COLUMN <column> DROP EXPRESSION [IF EXISTS]` の実行本体
/// （TABLE-50 (3)、Issue #3331）。前提は [`execute_alter_table_drop_column`] と同じ（`core.rs` が
/// [`require_ddl_permission`] を先に通す）。判定順序: テーブル存在確認 →
/// `catalog::Storage::alter_table_drop_expression`（列の存在 `42703` → 生成列でなければ
/// `55000`〔`IF EXISTS` は no-op〕。行は書き換えない）。
fn execute_alter_table_alter_column_drop_expression(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnDropExpression,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    ensure_table_exists(storage, &stmt.table_name)?;
    storage
        .alter_table_drop_expression(&stmt.table_name, &stmt.column_name, stmt.if_exists)
        .map_err(|e| match e {
            AlterCheckError::Catalog(CatalogError::TableNotFound(_)) => {
                undefined_table_or_view(storage, &stmt.table_name)
            }
            other => map_drop_expression_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnDropExpression {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `DROP EXPRESSION` のカタログ層エラーを SQL 表層へ写す（`Sql` は透過、`Catalog` は
/// [`map_drop_alter_column_error`] の契約）。
fn map_drop_expression_error(e: AlterCheckError) -> SqlSurfaceError {
    match e {
        AlterCheckError::Sql(sql_err) => sql_err,
        AlterCheckError::Catalog(other) => map_drop_alter_column_error(other),
    }
}

/// `SET DEFAULT` の検証済み列定義（`default_expr` のみ差し替え済み）を作る。列の取得
/// （`42703`）・既定値の生成（型不一致 `42804`）・`TIMESTAMPTZ` 正規化・値の束縛検証・
/// 時刻既定値と FK `SET DEFAULT` の組の拒否（`0A000`）を行う。単一アクション経路と、
/// write txn 内のスキーマで呼ぶ複数アクション経路（Issue #1633）が共有する。
fn prepare_set_default_probe(
    schema: &TableSchema,
    stmt: &ValidatedAlterTableAlterColumnSetDefault,
) -> Result<ColumnDef, SqlSurfaceError> {
    let column = schema
        .columns
        .iter()
        .find(|c| c.name == stmt.column_name)
        .ok_or_else(|| SqlSurfaceError::UndefinedColumn {
            name: stmt.column_name.clone(),
        })?;
    let new_default = match (&stmt.time_default, &stmt.default) {
        (Some(time), _) => Some(time_column_default_for_set(
            &column.name,
            &column.ty,
            *time,
        )?),
        (None, Some(literal)) => Some(set_column_default_value(&column.name, &column.ty, literal)?),
        (None, None) => None,
    };
    let mut probe = column.clone();
    probe.set_default_expr(new_default);
    // 補完値（`fill_value`）まで書き換える `normalize_timestamptz_default` は使わず、
    // 変更対象の `default_expr` スロットだけを正規化する。
    normalize_timestamptz_slot_if_needed(&mut probe)?;
    if let Some(default) = &probe.default_expr {
        if !default.is_statement_evaluated() {
            crate::sql::parser::bind_column_default(&probe, default)?;
        }
    }
    let mut columns = schema.columns.clone();
    for c in columns.iter_mut() {
        if c.name == probe.name {
            *c = probe.clone();
        }
    }
    reject_time_default_set_default(&columns, schema.foreign_keys())?;
    Ok(probe)
}

/// `ALTER TABLE <table> ALTER COLUMN <column> SET DEFAULT <式>` の実行本体（TABLE-39 (1)、
/// Issue #1628）。前提は [`execute_alter_table_drop_column`] と同じ（`core.rs` が
/// [`require_ddl_permission`] を先に通す）。変えるのは以後の書き込みで使う INSERT 既定値
/// （`default_expr`）だけで、既存行の読み出し時補完値（`fill_value`）は変えない。
///
/// 判定順序: (1) テーブル存在確認（`42P01`／`42809`） (2) 列の取得（`42703`。保護列は
/// catalog 側で拒否） (3) 既定値の生成（リテラル→[`set_column_default_value`]、時刻値関数→
/// [`time_column_default_for_set`]。型不一致は `42804`） (4) `TIMESTAMPTZ` の正規化 (5) 値の束縛検証
/// （`22003`／`22P02` 等） (6) 時刻既定値と FK `SET DEFAULT` の組の拒否（`0A000`）
/// (7) `catalog::Storage::alter_table_set_default_expr`（単一 write txn 内で列型の一致・
/// 再検証・FK 宣言整合〔`42830`〕を行い、拒否時は副作用ゼロ）。
fn execute_alter_table_alter_column_set_default(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnSetDefault,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = match storage.get_table_schema(&stmt.table_name) {
        Ok(s) => s,
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_drop_alter_column_error(other)),
    };
    let probe = prepare_set_default_probe(&schema, stmt)?;
    storage
        .alter_table_set_default_expr(
            &stmt.table_name,
            &stmt.column_name,
            &probe.ty,
            probe.default_expr.clone(),
        )
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_column_default_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnSetDefault {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// `ALTER TABLE <table> ALTER COLUMN <column> DROP DEFAULT` の実行本体（TABLE-39 (2)、
/// Issue #1628）。前提・判定順序の骨格は [`execute_alter_table_alter_column_set_default`] と
/// 同じ（テーブル存在確認 → 列取得 → `catalog::Storage::alter_table_set_default_expr` に
/// `None` を渡す）。既定値の無い列への DROP は冪等に成功する。`fill_value` は変えない。
fn execute_alter_table_alter_column_drop_default(
    storage: &Storage,
    stmt: &ValidatedAlterTableAlterColumnDropDefault,
) -> Result<AlterTableOutcome, SqlSurfaceError> {
    let schema = match storage.get_table_schema(&stmt.table_name) {
        Ok(s) => s,
        Err(CatalogError::TableNotFound(_)) => {
            return Err(undefined_table_or_view(storage, &stmt.table_name));
        }
        Err(other) => return Err(map_drop_alter_column_error(other)),
    };
    let column = schema
        .columns
        .iter()
        .find(|c| c.name == stmt.column_name)
        .ok_or_else(|| SqlSurfaceError::UndefinedColumn {
            name: stmt.column_name.clone(),
        })?;
    storage
        .alter_table_set_default_expr(&stmt.table_name, &stmt.column_name, &column.ty, None)
        .map_err(|e| match e {
            CatalogError::TableNotFound(_) => undefined_table_or_view(storage, &stmt.table_name),
            other => map_alter_column_default_error(other),
        })?;
    Ok(AlterTableOutcome {
        table_name: stmt.table_name.clone(),
        action: AlterTableAction::AlterColumnDropDefault {
            column_name: stmt.column_name.clone(),
        },
    })
}

/// 列 DEFAULT 変更（`SET／DROP DEFAULT`。Issue #1628）の [`CatalogError`] を SQL 表層の契約へ
/// 写像する。FK の `SET DEFAULT` 参照アクションと整合しない変更は `42830`。全 variant を
/// 明示列挙する [`map_drop_alter_column_error`] へ残りを委譲する（ワイルドカード腕を置かない。
/// fail-closed）。
fn map_alter_column_default_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::InvalidForeignKey(detail) => SqlSurfaceError::invalid_foreign_key(detail),
        other => map_drop_alter_column_error(other),
    }
}

/// 列の nullability 変更（`SET NOT NULL`。Issue #1631）の [`CatalogError`] を SQL 表層の
/// 契約へ写像する。違反行はスキーマ情報（列名）しか持ち出さない（テナント・行 id・値・件数を
/// 含めない。ERR-6）。全 variant を明示列挙しワイルドカード腕を置かない（fail-closed）。
fn map_alter_column_nullability_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::NotNullConstraintViolation(column) => {
            SqlSurfaceError::not_null_violation(column)
        }
        CatalogError::ColumnInPrimaryKey(column) => SqlSurfaceError::column_in_primary_key(column),
        CatalogError::InvalidForeignKey(detail) => SqlSurfaceError::invalid_foreign_key(detail),
        // 残りは `map_drop_alter_column_error` の契約に従う（`TableNotFound`・
        // `ColumnNotFound`・`ProtectedColumn`・`Invalid`・`WriteLockTimeout` 等）。
        other => map_drop_alter_column_error(other),
    }
}

/// 列定義の `COLLATE` が列型に付けられるかを判定する（TABLE-28・Issue #1609）。照合を
/// 持てるのは文字列系（`TEXT`／`VARCHAR`／`CHAR`）だけで、それ以外のスカラー型は `42804`、
/// 配列は `0A000`（対象外）。照合名の解決（`42704`）は構文段で済んでいるため、判定順は
/// 名前 → 型になる。`CREATE TABLE`・`ADD COLUMN`・`ALTER COLUMN TYPE` の実行段が共有する。
/// 戻り値は保存する照合で、明示の既定照合は「指定なし」にする。呼び出し元は戻り値を保存すること。
fn check_column_collation(
    ty: &ColumnType,
    collation: Option<crate::collation::Collation>,
) -> Result<Option<crate::collation::Collation>, SqlSurfaceError> {
    if collation.is_none() || crate::collation::is_collatable(ty) {
        return Ok(collation.filter(|c| *c != crate::collation::Collation::Default));
    }
    if matches!(ty, ColumnType::Array(_)) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "COLLATE on an array column is not supported".to_string(),
        });
    }
    Err(SqlSurfaceError::datatype_mismatch(
        "collations are not supported by this column type",
    ))
}

/// 対象テーブルの存在確認（不在なら `42P01`／`42809`）。読み出し失敗は
/// [`map_drop_alter_column_error`] で fail-closed に写す。
fn ensure_table_exists(storage: &Storage, table_name: &str) -> Result<(), SqlSurfaceError> {
    table_schema_or_missing(storage, table_name).map(|_| ())
}

/// [`ensure_table_exists`] と同じ判定で、存在すればスキーマを返す。
fn table_schema_or_missing(
    storage: &Storage,
    table_name: &str,
) -> Result<TableSchema, SqlSurfaceError> {
    match storage.get_table_schema(table_name) {
        Ok(schema) => Ok(schema),
        Err(CatalogError::TableNotFound(_)) => Err(undefined_table_or_view(storage, table_name)),
        Err(other) => Err(map_drop_alter_column_error(other)),
    }
}

/// `ALTER COLUMN TYPE` の目標型解決。[`resolve_column_type`] と異なり `VECTOR` を
/// `0A000` にせず `ColumnType::Vector` へ写し、engine 側の互換性判定で
/// `IncompatibleTypeChange`（`42804`）に落とす。それ以外は [`resolve_column_type`] に委譲。
///
/// `write_txn` が `Some` のとき（共有 write txn 上の明示 Tx。Issue #3552）は、型名別名と ENUM の
/// 衝突判定を確定済みカタログではなくその txn 上で行う。
fn resolve_alter_target_type(
    storage: &Storage,
    ty: &SqlColumnTypeName,
    limits: &SchemaLimits,
    write_txn: Option<&redb::WriteTransaction>,
) -> Result<ColumnType, SqlSurfaceError> {
    match ty {
        SqlColumnTypeName::Vector(dim) => Ok(ColumnType::Vector(*dim)),
        SqlColumnTypeName::HalfVec(dim) => Ok(ColumnType::HalfVec(*dim)),
        SqlColumnTypeName::Int8Vec(dim) => Ok(ColumnType::Int8Vec(*dim)),
        SqlColumnTypeName::SparseVec(dim) => Ok(ColumnType::SparseVec(*dim)),
        other => resolve_column_type(storage, other, limits, write_txn),
    }
}

/// `DROP COLUMN`／`ALTER COLUMN TYPE` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （TABLE-19・ERR-6、Issue #1167）。`ProtectedColumn`（VECTOR 列・保護列）と
/// `Invalid` は `42601`、依存オブジェクト（PK・UNIQUE・CHECK・FK）は `2BP01`、
/// 非互換な型変更は `42804`。文言に含めるのは列名と型タグのみ（行値・テナント情報なし）。
/// 全 variant を明示列挙しワイルドカード腕を置かない（fail-closed）。
pub(crate) fn map_drop_alter_column_error(e: CatalogError) -> SqlSurfaceError {
    if let Some(mapped) = map_alter_shared_user_errors(&e) {
        return mapped;
    }
    match e {
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::ColumnNotFound(name) => SqlSurfaceError::UndefinedColumn { name },
        CatalogError::AmbiguousColumn(name) => SqlSurfaceError::AmbiguousColumn { name },
        CatalogError::ProtectedColumn(name) => {
            SqlSurfaceError::unsupported(format!("column {name:?} cannot be dropped or altered"))
        }
        // 行識別方式が未対応の組み合わせ（採番方式の表の暗黙 id 前提の経路など）は固定文言の `0A000`
        // （TABLE-23・Issue #2199。入力不正ではない）。
        CatalogError::Invalid(detail)
            if detail == crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE =>
        {
            SqlSurfaceError::FeatureNotSupported { detail }
        }
        CatalogError::Invalid(detail) => SqlSurfaceError::UnsupportedSyntax { detail },
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::IncompatibleTypeChange { column, from, to } => {
            SqlSurfaceError::datatype_mismatch(format!(
                "cannot change type of column {column:?} from {from} to {to}"
            ))
        }
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::Backend(_)
        | CatalogError::CorruptSchema(_)
        | CatalogError::TableAlreadyExists(_)
        | CatalogError::ColumnAlreadyExists(_)
        | CatalogError::RowNotFound(_)
        | CatalogError::IncompatibleRowKeyFormat
        | CatalogError::TableGenerationCounterOverflow
        | CatalogError::TypeNotFound(_)
        | CatalogError::TypeAlreadyExists(_)
        | CatalogError::ViewNotFound(_)
        | CatalogError::DependentViewsExist(_)
        | CatalogError::ViewDefinitionChanged(_)
        | CatalogError::ViewReferenceCycle(_)
        | CatalogError::ViewLimitExceeded(_)
        | CatalogError::SchemaAlreadyExists(_)
        | CatalogError::SchemaNotFound(_)
        | CatalogError::ReservedSchemaName(_)
        | CatalogError::BuiltinSchema(_)
        | CatalogError::NotObjectOwner
        | CatalogError::TooManyColumns { .. }
        | CatalogError::IndexAlreadyExists(_)
        | CatalogError::IndexNotFound(_)
        | CatalogError::IndexKindMismatch(_)
        | CatalogError::IndexCollationNotSupported(_)
        | CatalogError::IndexLimitExceeded(_)
        | CatalogError::UniqueConstraintViolation
        | CatalogError::InvalidForeignKey(_)
        | CatalogError::ConstraintAlreadyExists(_)
        | CatalogError::MultiplePrimaryKeys(_)
        | CatalogError::ColumnInPrimaryKey(_)
        | CatalogError::ConstraintNotFound(_)
        | CatalogError::ConstraintLimitExceeded(_)
        | CatalogError::ForeignKeyViolation
        | CatalogError::NotNullConstraintViolation(_) => SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        },
    }
}

/// `ALTER TABLE` の各経路（自動コミットと共有 write txn の両方。写像関数 [`map_drop_alter_column_error`]・
/// [`map_alter_constraint_error`] が先頭で呼ぶ共通部）で、利用者の操作で起きうるのに `XX000` へ落ちていた
/// [`CatalogError`] を写像する。該当しなければ `None`（各写像関数の本来の分岐へ進む）。
/// - `DependentViewsExist`: ビュー・マテビューに参照される表の改名など、追随が入るまでの暫定拒否は固定文言の
///   `0A000`（本リポの暫定拒否の方針。依存の存在は表名を含まない固定文言で伝える）
/// - `ViewDefinitionChanged`: `55P03`。`ALTER TABLE` の本体からは到達しない（返すのは `CREATE OR REPLACE VIEW` の
///   比較・置換だけ）安全網で、既存の `map_replace_view_error` と同じ写像にして `XX000` へ落とさない
/// - `ViewLimitExceeded`: ビュー本文・連鎖の上限は `54000`（`map_create_view_error` と同じ）
/// - `TableAlreadyExists`・`ColumnAlreadyExists`・`TypeNotFound`: 名前の衝突・不在は `42P07`・`42701`・
///   `42704`（型は他の経路と同じ `UndefinedType`）。relation の名前は `#<id>.<name>` の内部キーを出さないよう
///   `relation_name_part` を通した公開名にする
///
/// それ以外（破損・内部不整合・本 DDL から到達しない種類）は `None` のまま各関数の `Internal` へ丸める（fail-closed）。
fn map_alter_shared_user_errors(e: &CatalogError) -> Option<SqlSurfaceError> {
    Some(match e {
        CatalogError::DependentViewsExist(_) => SqlSurfaceError::feature_not_supported(
            "cannot alter a table referenced by a view or materialized view",
        ),
        CatalogError::ViewDefinitionChanged(_) => SqlSurfaceError::LockNotAvailable,
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge {
            detail: detail.clone(),
        },
        CatalogError::TableAlreadyExists(name) => SqlSurfaceError::duplicate_table(
            crate::catalog::namespace::relation_name_part(name).to_string(),
        ),
        CatalogError::ColumnAlreadyExists(name) => SqlSurfaceError::duplicate_column(name.clone()),
        CatalogError::TypeNotFound(name) => SqlSurfaceError::UndefinedType {
            name: crate::catalog::namespace::relation_name_part(name).to_string(),
        },
        _ => return None,
    })
}

/// `RENAME COLUMN` の [`CatalogError`] を SQL 表層の契約へ写像する（TABLE-38 の
/// ポインタ、Issue #1619）。改名先の衝突 `ColumnAlreadyExists` は `42701`、それ以外は
/// [`map_drop_alter_column_error`] に委譲する（`ColumnAlreadyExists` は同関数では
/// Internal に落ちるため、ここで先に拾う）。
fn map_rename_column_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ColumnAlreadyExists(name) => SqlSurfaceError::duplicate_column(name),
        // 内部列（`id`／`tenant_id`／`visibility`）は TABLE-38 に従い `42703`。
        CatalogError::ProtectedColumn(name) => SqlSurfaceError::UndefinedColumn { name },
        other => map_drop_alter_column_error(other),
    }
}

/// テーブルとして存在しない `name` について、ビューまたは索引（TASK-206・
/// INDEX-7、Issue #908。いずれもテーブルと relation 名前空間を共有する）として
/// 存在すれば `WrongObjectType`（`42809`）、しなければ `UndefinedTable`（`42P01`）を
/// 返す（`core.rs::EngineCore::reclassify_write_to_view_error` と同じ判定。
/// `catalog::Storage::view_definition`／`index_exists` を情報源とする）。読み直し
/// 自体が失敗した場合は「存在しない」と同一視せず `catalog::table_lookup_error` で
/// 写像する（fail-closed。破損したカタログを「存在しない」と誤報告しない）。
fn undefined_table_or_view(storage: &Storage, name: &str) -> SqlSurfaceError {
    let wrong_kind = match storage.view_definition(name) {
        Ok(Some(_)) => true,
        Ok(None) => match storage.index_exists(name) {
            Ok(true) => true,
            // matview（TABLE-42・Issue #1664）も表と名前空間を共有する別種のオブジェクト。
            Ok(false) => match storage.materialized_view_definition(name) {
                Ok(def) => def.is_some(),
                Err(e) => return crate::catalog::table_lookup_error(e),
            },
            Err(e) => return crate::catalog::table_lookup_error(e),
        },
        Err(e) => return crate::catalog::table_lookup_error(e),
    };
    if wrong_kind {
        SqlSurfaceError::WrongObjectType {
            name: name.to_string(),
        }
    } else {
        SqlSurfaceError::UndefinedTable {
            name: name.to_string(),
        }
    }
}

/// [`undefined_table_or_view`] の共有 write txn 版（明示・暗黙 Tx 内の DDL 用。Issue #3313）。種別（ビュー・
/// 索引・実体化ビュー）を write txn から読むため、同じ Tx で作った索引・DROP した索引が `42809`／`42P01` の
/// 判定に反映される。読み出し失敗は「存在しない」と同一視せず `catalog::table_lookup_error` で写す（fail-closed）。
fn undefined_table_or_view_in_txn(
    write_txn: &redb::WriteTransaction,
    name: &str,
) -> SqlSurfaceError {
    let wrong_kind = crate::catalog::view_exists_in_txn(write_txn, name).and_then(|v| {
        if v {
            return Ok(true);
        }
        if crate::catalog::index_name_exists_in_txn(write_txn, name)? {
            return Ok(true);
        }
        crate::catalog::materialized_view_exists_in_txn(write_txn, name)
    });
    match wrong_kind {
        Ok(true) => SqlSurfaceError::WrongObjectType {
            name: name.to_string(),
        },
        Ok(false) => SqlSurfaceError::UndefinedTable {
            name: name.to_string(),
        },
        Err(e) => crate::catalog::table_lookup_error(e),
    }
}

/// [`SqlColumnTypeName`]（構文木）を `catalog::ColumnType`（意味づけ済みの型）へ
/// 解決する。ENUM 型名候補の存在確認だけをここで行い、他の型は無条件で対応する
/// `ColumnType` へ写す（範囲検証は `catalog::alter_table_add_column` 内部の
/// `validate_column` に一本化。`sql::ddl_column_type` モジュールドキュメント
/// 参照）。
fn resolve_column_type(
    storage: &Storage,
    ty: &SqlColumnTypeName,
    limits: &SchemaLimits,
    write_txn: Option<&redb::WriteTransaction>,
) -> Result<ColumnType, SqlSurfaceError> {
    // VECTOR 列の追加は nullable な列としてのみ成立する（Issue #2042・TABLE-26 (4)）。
    // 既存行は embedding を持たない（空 = NULL）ため、`NOT NULL` 付き（DEFAULT を持てない）は
    // 既存の NOT NULL ADD COLUMN と同じ規則で拒否され、2 本目の VECTOR 列は TABLE-1 の
    // 既存エラーのまま。
    // HALFVEC 列の追加も同じ理由で拒否する（既存行に値が無く、補完値も持てない。
    // 担当 Issue 未定の fail-closed。TABLE-46・Issue #2014）。
    if matches!(ty, SqlColumnTypeName::HalfVec(_)) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "ALTER TABLE ADD COLUMN does not support HALFVEC columns yet".to_string(),
        });
    }
    // INT8VEC 列の追加も同じ理由で拒否する（担当 Issue 未定の fail-closed。TABLE-49・Issue #2018）。
    if matches!(ty, SqlColumnTypeName::Int8Vec(_)) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "ALTER TABLE ADD COLUMN does not support INT8VEC columns yet".to_string(),
        });
    }
    // SPARSEVEC 列の追加も同じ理由で拒否する（担当 Issue 未定の fail-closed。TABLE-47・Issue #2025）。
    if matches!(ty, SqlColumnTypeName::SparseVec(_)) {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "ALTER TABLE ADD COLUMN does not support SPARSEVEC columns yet".to_string(),
        });
    }
    // ENUM 型の解決元。共有 write txn 上の型変更は write txn から引く（同じ Tx で作った型・DROP した型を
    // 見誤らない。Issue #3552）。それ以外は確定済みカタログ。
    let enum_exists_cache = crate::storage::read_source::TableExistenceCache::default();
    let enum_source = match write_txn {
        Some(txn) => EnumTypeSource::WriteTxn(txn, &enum_exists_cache),
        None => EnumTypeSource::Committed(storage),
    };
    if let Some(alias) = alias_spelling(ty) {
        reject_alias_enum_collision_with(enum_source, alias)?;
    }
    // 明示 `[N]` が起動時設定 `--max-array-elements`（Issue #1548）を超える宣言は
    // `42601`。`[]` 省略は設定値を既定の要素数にする。
    if let SqlColumnTypeName::Array {
        max_len: Some(n), ..
    } = ty
    {
        if *n > limits.max_array_elements() {
            return Err(array_len_over_limit(limits.max_array_elements(), *n));
        }
    }
    match to_static_column_type_with_array_default(ty, limits.max_array_elements())? {
        StaticColumnType::Resolved(t) => Ok(t),
        StaticColumnType::EnumCandidate(name) => Ok(ColumnType::Enum(resolve_enum_type_with(
            enum_source,
            &name,
        )?)),
        // 要素が ENUM の配列（Issue #1357）。型名の存在確認（未登録は 42601）の
        // うえで登録済みの語彙を持つ配列型を組み立てる。
        StaticColumnType::ArrayOfEnumCandidate(name, max_len, ndims) => {
            let def = resolve_enum_type_with(enum_source, &name)?;
            let array = crate::catalog::ArrayType::new_enum(def, max_len)
                .and_then(|a| a.with_ndims(ndims))
                .map_err(|e| SqlSurfaceError::unsupported(format!("invalid array type: {e}")))?;
            Ok(ColumnType::Array(array))
        }
    }
}

/// 配列の要素数宣言が設定上限を超えたときの `42601`（Issue #1548）。文言は
/// `ArrayType::new` の範囲外エラー（`invalid array type: ...`）と同じ形に揃え、
/// 既定（設定値＝ハード上限）では従来と同一になる。
fn array_len_over_limit(max: u32, got: u32) -> SqlSurfaceError {
    SqlSurfaceError::unsupported(format!(
        "invalid array type: array max_len must be within 1..={max}, got {got}"
    ))
}

/// ENUM 型名を `Storage::get_enum_type` で解決する。未登録は `42704`
/// （`type does not exist`。Issue #2306。`ADD COLUMN`・`CREATE TABLE` 共通）。
/// 型名エイリアス（`INT4`・`INT8`・`FLOAT4`・`FLOAT8`。Issue #1528）と同じ綴りの ENUM 型が
/// 既に登録されている場合に `42601` で拒否する。エイリアス導入前は同綴りが ENUM 型名
/// として解決されていたため、組み込み型へ黙って解決し直すと既存の参照意図と食い違う
/// （fail-closed）。`CREATE TABLE`・`ADD COLUMN`・`ALTER COLUMN TYPE` が共有する。
#[cfg(test)]
pub(crate) fn reject_alias_enum_collision(
    storage: &Storage,
    alias: &str,
) -> Result<(), SqlSurfaceError> {
    reject_alias_enum_collision_with(EnumTypeSource::Committed(storage), alias)
}

/// [`reject_alias_enum_collision`] の解決元指定版（Tx 内 `CREATE TABLE` は write txn を渡す）。
fn reject_alias_enum_collision_with(
    source: EnumTypeSource<'_>,
    alias: &str,
) -> Result<(), SqlSurfaceError> {
    match source.get(alias) {
        Ok(_) => Err(SqlSurfaceError::UnsupportedSyntax {
            detail: format!("type name {alias} collides with an existing enum type"),
        }),
        Err(CatalogError::TypeNotFound(_)) => Ok(()),
        Err(other) => Err(map_add_column_error(other)),
    }
}

/// ENUM 型名を `source` から解決する（未登録は `42704`）。
fn resolve_enum_type_with(
    source: EnumTypeSource<'_>,
    name: &str,
) -> Result<std::sync::Arc<crate::catalog::EnumTypeDef>, SqlSurfaceError> {
    source.get(name).map_err(|e| match e {
        CatalogError::TypeNotFound(_) => SqlSurfaceError::UndefinedType {
            name: name.to_string(),
        },
        other => map_add_column_error(other),
    })
}

/// 時刻 DEFAULT 列を `ON DELETE／UPDATE SET DEFAULT` の対象にする FK 宣言を `0A000` で
/// 拒否する（SQL-37・Issue #1587、設計 D9。連鎖更新は台帳へ記録する主体の文が無く、
/// 評価時刻を再送で再現できないため fail-closed）。`CREATE TABLE`・`ALTER TABLE ADD FOREIGN
/// KEY` の両方が呼ぶ。参照元列が存在しない場合は後段の検証が従来どおり判定するため無視する。
fn reject_time_default_set_default(
    columns: &[ColumnDef],
    foreign_keys: &[crate::catalog::ForeignKeyDef],
) -> Result<(), SqlSurfaceError> {
    for fk in foreign_keys {
        if !fk.uses_set_default() {
            continue;
        }
        let has_time_default = fk.columns().iter().any(|name| {
            columns.iter().any(|c| {
                &c.name == name
                    && c.default_expr
                        .as_ref()
                        .is_some_and(ColumnDefault::is_statement_evaluated)
            })
        });
        if has_time_default {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: "SET DEFAULT referential action on a column with a time function DEFAULT is not supported".to_string(),
            });
        }
    }
    Ok(())
}

/// SERIAL 系と IDENTITY 列の暗黙 SEQUENCE 宣言を、列の宣言順の 1 本のリストへ組み立てる
/// （`<table>_<col>_seq` の衝突番号〔`seq1`…〕が列順に決まるようにするため。TABLE-24・
/// Issue #1694／#1695）。IDENTITY のオプションは列型の境界つきで意味検証する（`22023`）。
/// `execute_create_table` が `Storage::create_table_with_implicit_sequences` へ渡す。
fn implicit_sequences_in_column_order(
    schema: &TableSchema,
    validated: &ValidatedCreateTable,
) -> Result<Vec<crate::catalog::sequence::ImplicitSequence>, SqlSurfaceError> {
    use crate::catalog::sequence::ImplicitSequence;
    let mut out = Vec::with_capacity(
        validated
            .serial_columns
            .len()
            .saturating_add(validated.identity_columns.len()),
    );
    for column in &schema.columns {
        if let Some(s) = validated
            .serial_columns
            .iter()
            .find(|s| s.column == column.name)
        {
            out.push(ImplicitSequence {
                column: s.column.clone(),
                params: serial_sequence_params(s.kind),
                identity: None,
            });
        } else if let Some(i) = validated
            .identity_columns
            .iter()
            .find(|i| i.column == column.name)
        {
            out.push(ImplicitSequence {
                column: i.column.clone(),
                params: resolve_identity_sequence_params(&column.ty, &i.options)?,
                identity: Some(i.kind),
            });
        }
    }
    Ok(out)
}

/// IDENTITY 列の暗黙 SEQUENCE 定義の意味検証と既定値の補完（TABLE-24・Issue #1695）。
/// 型は列型（`SMALLINT`／`INTEGER`／`BIGINT`）から決まり、既定の境界は列型の範囲になる
/// （昇順: `MINVALUE 1`・`MAXVALUE` は型上限・`START = MINVALUE`。降順: `MINVALUE` は型下限・
/// `MAXVALUE -1`・`START = MAXVALUE`）。利用者指定が列型の範囲外なら `22023`
/// （固定文言。値を含めない）。判定順は [`resolve_sequence_params`] と同じ。
fn resolve_identity_sequence_params(
    ty: &ColumnType,
    options: &crate::sql::allowlist::SequenceOptions,
) -> Result<crate::catalog::sequence::SequenceParams, SqlSurfaceError> {
    let invalid = |detail: &'static str| SqlSurfaceError::InvalidParameterValue { detail };
    let (type_min, type_max) = crate::sql::ddl_column_type::identity_type_bounds(ty).ok_or(
        invalid("identity column type must be smallint, integer, or bigint"),
    )?;
    let increment = options.increment.unwrap_or(1);
    if increment == 0 {
        return Err(invalid("INCREMENT must not be zero"));
    }
    let ascending = increment > 0;
    let min_value = options
        .min_value
        .unwrap_or(if ascending { 1 } else { type_min });
    let max_value = options
        .max_value
        .unwrap_or(if ascending { type_max } else { -1 });
    if min_value < type_min || min_value > type_max {
        return Err(invalid(
            "MINVALUE is out of range for the identity column type",
        ));
    }
    if max_value < type_min || max_value > type_max {
        return Err(invalid(
            "MAXVALUE is out of range for the identity column type",
        ));
    }
    if min_value >= max_value {
        return Err(invalid("MINVALUE must be less than MAXVALUE"));
    }
    let start = options
        .start
        .unwrap_or(if ascending { min_value } else { max_value });
    if start < min_value {
        return Err(invalid("START value cannot be less than MINVALUE"));
    }
    if start > max_value {
        return Err(invalid("START value cannot be greater than MAXVALUE"));
    }
    Ok(crate::catalog::sequence::SequenceParams {
        increment,
        min_value,
        max_value,
        start,
        cycle: options.cycle.unwrap_or(false),
    })
}

/// SERIAL 列を `ON DELETE／UPDATE SET DEFAULT` の対象にする FK 宣言を `0A000` で拒否する
/// （暗黙 `DEFAULT nextval` は連鎖更新で評価できないため。時刻 DEFAULT と同じ契約）。
fn reject_serial_set_default(
    serial_columns: &[crate::sql::allowlist::SerialColumn],
    identity_columns: &[crate::sql::allowlist::IdentityColumn],
    foreign_keys: &[crate::catalog::ForeignKeyDef],
) -> Result<(), SqlSurfaceError> {
    for fk in foreign_keys {
        if fk.uses_set_default()
            && fk.columns().iter().any(|name| {
                serial_columns.iter().any(|s| &s.column == name)
                    || identity_columns.iter().any(|i| &i.column == name)
            })
        {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail:
                    "SET DEFAULT referential action on a SERIAL or identity column is not supported"
                        .to_string(),
            });
        }
    }
    Ok(())
}

/// 時刻値関数の `DEFAULT`（`DEFAULT now()` 系。SQL-37・TABLE-16・Issue #1587）を
/// 列型との適合だけ検査して [`ColumnDefault::CurrentTime`] にする（評価しない。評価は
/// INSERT の省略列補完のみ）。`TIMESTAMP` 系関数は `TIMESTAMP` 列、`CURRENT_DATE` は
/// `DATE` 列に限る。不一致は定数 DEFAULT の型不一致と同じ `42601`。
pub(crate) fn time_column_default(
    column_name: &str,
    ty: &ColumnType,
    time: crate::catalog::TimeDefault,
) -> Result<ColumnDefault, SqlSurfaceError> {
    time_column_default_with(column_name, ty, time, SqlSurfaceError::unsupported)
}

/// `ALTER COLUMN SET DEFAULT` 用の [`time_column_default`]（Issue #1628）。不一致は
/// `42804`（`ADD COLUMN`／`CREATE TABLE` の `42601` は既存契約のため据え置き、SET DEFAULT
/// の経路でだけ `42804` にする）。
fn time_column_default_for_set(
    column_name: &str,
    ty: &ColumnType,
    time: crate::catalog::TimeDefault,
) -> Result<ColumnDefault, SqlSurfaceError> {
    time_column_default_with(column_name, ty, time, SqlSurfaceError::datatype_mismatch)
}

/// [`time_column_default`] の本体。型不一致のエラー生成を呼び出し側が選ぶ。
fn time_column_default_with(
    column_name: &str,
    ty: &ColumnType,
    time: crate::catalog::TimeDefault,
    mismatch: fn(String) -> SqlSurfaceError,
) -> Result<ColumnDefault, SqlSurfaceError> {
    if time.compatible_with(ty) {
        Ok(ColumnDefault::CurrentTime(time))
    } else {
        Err(mismatch(format!(
            "column {column_name:?} DEFAULT time function does not match the column type"
        )))
    }
}

/// `ADD COLUMN` の `DEFAULT` リテラルを列型に応じた [`ColumnDefault`] へ変換する
/// （`CREATE TABLE` の列 DEFAULT と同じ規則。Issue #1169）。DEFAULT 非対応の列型
/// （VECTOR 等）は `0A000`、対応型でリテラル種別が合わない場合は `42601`、
/// 長さ上限超過は `54000`、BYTEA の `\x..` 形式不正は `22P02`（Issue #1373）。
pub(crate) fn add_column_default(
    column_name: &str,
    ty: &ColumnType,
    literal: &InsertLiteral,
) -> Result<ColumnDefault, SqlSurfaceError> {
    column_default_from_literal(column_name, ty, literal, SqlSurfaceError::unsupported)
}

/// `ALTER COLUMN SET DEFAULT` 用の [`add_column_default`]（Issue #1628）。変換規則は同一で、
/// リテラル種別と列型の不一致だけを `42804`（DATATYPE_MISMATCH）で返す。
fn set_column_default_value(
    column_name: &str,
    ty: &ColumnType,
    literal: &InsertLiteral,
) -> Result<ColumnDefault, SqlSurfaceError> {
    column_default_from_literal(column_name, ty, literal, SqlSurfaceError::datatype_mismatch)
}

/// [`add_column_default`]・[`set_column_default_value`] の共通本体。種別不一致のエラー生成
/// （`mismatch_error`）だけを呼び出し側が選び、その他の SQLSTATE（`0A000`・`54000`・
/// `22001`・`22P02` 等）は両経路で同一にする。
fn column_default_from_literal(
    column_name: &str,
    ty: &ColumnType,
    literal: &InsertLiteral,
    mismatch_error: fn(String) -> SqlSurfaceError,
) -> Result<ColumnDefault, SqlSurfaceError> {
    let kind = match ty {
        ColumnType::Text | ColumnType::Varchar(_) | ColumnType::Bpchar(_) => "text",
        ColumnType::SmallInt
        | ColumnType::Integer
        | ColumnType::BigInt
        | ColumnType::Real
        | ColumnType::Double
        | ColumnType::Numeric { .. } => "numeric",
        ColumnType::Boolean => "boolean",
        ColumnType::Date => "date",
        ColumnType::Enum(_) => "enum",
        ColumnType::Uuid => "uuid",
        ColumnType::Timestamp => "timestamp",
        ColumnType::Time => "time",
        // TIMESTAMPTZ の既定値は文字列リテラルの原文を保持し、解釈は束縛時
        // （`parser::bind_column_default`）に行う（Issue #1574）。
        ColumnType::TimestampTz => "timestamptz",
        // INTERVAL の既定値も文字列リテラルの原文を保持し、解釈は束縛時
        // （`parser::bind_column_default`）に行う（Issue #1579）。
        ColumnType::Interval => "interval",
        // BIT(n) の既定値は文字列リテラルの原文を保持し、解釈は束縛時
        // （`parser::bind_column_default`）に行う（Issue #2021）。
        ColumnType::Bit(_) => "bit",
        ColumnType::Json => "json",
        ColumnType::Jsonb => "jsonb",
        ColumnType::Bytea => "bytea",
        // 配列の `{..}` 原文はここでは種別と長さだけを検査し、要素の解析はしない
        // （Issue #1374）。`CREATE TABLE` の構文段（`allowlist::parse_create_table_column`）は
        // ENUM 要素の語彙が未解決の配列型でこの関数を呼ぶため、ここで解析すると
        // `mood[] DEFAULT '{happy}'` を誤って拒否する。要素の検証は語彙解決後の
        // `parser::bind_column_default`（`execute_create_table`・
        // `execute_alter_table_add_column` が永続化前に必ず通す）が INSERT と同じ
        // `parse_array_literal` で行う。BYTEA の形に揃えて解析をここへ移さないこと。
        ColumnType::Array(_) => "array",
        _ => {
            return Err(SqlSurfaceError::FeatureNotSupported {
                detail: format!("column {column_name:?}: DEFAULT is not supported for this type"),
            })
        }
    };
    let mismatch = || {
        mismatch_error(format!(
            "column {column_name:?} DEFAULT expects a {kind} literal"
        ))
    };
    match literal {
        // `DEFAULT nextval('<名前>')`（TABLE-24・Issue #1690）。整数 3 型の列だけが受理する。
        // SEQUENCE の存在確認は永続化と同じ write txn 内で行う（`catalog` の作成・SET DEFAULT）ため、
        // ここでは構文形を保存形にするだけ。`currval` の DEFAULT は PostgreSQL では可能だが未対応。
        InsertLiteral::SequenceCall { func, name } => {
            if *func != crate::sql::allowlist::SequenceFunc::Nextval {
                return Err(SqlSurfaceError::FeatureNotSupported {
                    detail: "currval is not supported as a column DEFAULT".to_string(),
                });
            }
            if !matches!(
                ty,
                ColumnType::SmallInt | ColumnType::Integer | ColumnType::BigInt
            ) {
                return Err(mismatch_error(format!(
                    "column {column_name:?} DEFAULT nextval requires an integer column"
                )));
            }
            Ok(ColumnDefault::Sequence(name.clone()))
        }
        // 定数式（`TIMESTAMPTZ '...'`・`timezone(...)`／`AT TIME ZONE` の結果）が畳み込まれた
        // 絶対時刻（Issue #1576・TABLE-33）。日時列の保持形（テキスト）へ DDL 時点の
        // セッション TimeZone で変換する。TIMESTAMPTZ は UTC の明示 offset 付き表記へ
        // 正規化し、読み出し時補完がセッションによらず同じ値になるようにする。
        InsertLiteral::TimestampTz(micros)
            if matches!(
                ty,
                ColumnType::TimestampTz | ColumnType::Timestamp | ColumnType::Date
            ) =>
        {
            let overflow = || {
                SqlSurfaceError::datetime_field_overflow(format!(
                    "column {column_name:?} DEFAULT is out of range for its type"
                ))
            };
            let text = match ty {
                ColumnType::TimestampTz => {
                    if !crate::datetime::validate_timestamptz_micros(*micros) {
                        return Err(overflow());
                    }
                    crate::datetime::format_timestamptz(
                        *micros,
                        &crate::datetime::SessionTimeZone::utc(),
                    )
                }
                ColumnType::Timestamp => crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamptz_to_timestamp(*micros)
                })
                .map(crate::datetime::format_timestamp)
                .ok_or_else(overflow)?,
                _ => crate::datetime::with_current_session_time_zone(|tz| {
                    tz.timestamptz_to_date(*micros)
                })
                .map(crate::datetime::format_date)
                .ok_or_else(overflow)?,
            };
            Ok(ColumnDefault::Text(text))
        }
        // `DATE`／`TIMESTAMP`／`UUID`／`ENUM` は文字列リテラルの原文を保持し、解釈（ENUM は語彙照合）は
        // 束縛時（`parser::bind_column_default`）に行う（Issue #1279・#1280・#1281・#1282）。
        // ENUM の型名解決（未登録は 42601）は DEFAULT 評価より先に済んでいる。
        InsertLiteral::String(s)
            if kind == "text"
                || kind == "array"
                || kind == "date"
                || kind == "timestamp"
                || kind == "time"
                || kind == "timestamptz"
                || kind == "interval"
                || kind == "bit"
                || kind == "uuid"
                || kind == "enum"
                || kind == "json" =>
        {
            if s.len() > MAX_COLUMN_DEFAULT_LEN {
                return Err(default_too_long(column_name));
            }
            // `VARCHAR(n)` の既定値は定義時に n 文字へ収める（超過は `22001` で DDL を拒否。
            // 超過部分が半角空白のみなら切り詰めて保存する。TABLE-31・Issue #1564）。
            // PostgreSQL は INSERT 時に判定するが、ADD COLUMN では既存行が既定値を読むため
            // 格納不変条件を保つ目的で定義時に fail-closed とする。
            // `CHAR(n)` の既定値は n 文字へ詰めた形で保持する（読み出し時補完が借用で返せる
            // よう、保持値＝格納形とする。詰め後の長さも上限で検査し、n が確保量を決めない。
            // TABLE-31・Issue #1566）。
            let stored = crate::row_codec::fit_pad_char_length(ty, s, MAX_COLUMN_DEFAULT_LEN)?;
            Ok(ColumnDefault::Text(stored.into_owned()))
        }
        // `JSONB` は DDL 時に正規化した形で保持する（読み出し時補完が借用で返せるよう、
        // 保持値＝格納形とする。Issue #1337）。エラー文言に値は含めない。
        InsertLiteral::String(s) if kind == "jsonb" => {
            if s.len() > MAX_COLUMN_DEFAULT_LEN {
                return Err(default_too_long(column_name));
            }
            let canonical = match crate::json::canonicalize_jsonb_text(s) {
                Ok(c) => c,
                Err(crate::json::JsonColumnError::TooLong) => {
                    return Err(default_too_long(column_name))
                }
                Err(crate::json::JsonColumnError::Invalid) => {
                    return Err(SqlSurfaceError::invalid_text_representation(format!(
                        "column {column_name:?} DEFAULT has an invalid input syntax for its type"
                    )))
                }
            };
            if canonical.len() > MAX_COLUMN_DEFAULT_LEN {
                return Err(default_too_long(column_name));
            }
            Ok(ColumnDefault::Text(canonical))
        }
        // `BYTEA` は `\x..` 原文を保持する（正規化しない）。形式の検証はここで
        // `bind_bytea_literal`（INSERT と同じ写像）に任せて 22P02 を返し、読み出し時補完は
        // `TableSchema::bytea_default_bytes` が原文をデコードして借用で渡す（Issue #1373）。
        InsertLiteral::String(s) if kind == "bytea" => {
            if s.len() > MAX_COLUMN_DEFAULT_LEN {
                return Err(default_too_long(column_name));
            }
            crate::sql::parser::bind_bytea_literal(s, column_name)?;
            Ok(ColumnDefault::Text(s.clone()))
        }
        InsertLiteral::Number(n) if kind == "numeric" => {
            if n.len() > MAX_COLUMN_DEFAULT_LEN {
                return Err(default_too_long(column_name));
            }
            Ok(ColumnDefault::Number(n.clone()))
        }
        InsertLiteral::Bool(b) if kind == "boolean" => Ok(ColumnDefault::Bool(*b)),
        _ => Err(mismatch()),
    }
}

/// `TIMESTAMPTZ` 列の既定値リテラルを、DDL 実行時点のセッション TimeZone
/// （[`crate::datetime::current_session_time_zone`]。engine の各セッション入口が張るスコープ）で
/// 解釈し、UTC の明示 offset 付き表記（`...+00`）へ正規化して保持する（TABLE-33・Issue #1575）。
///
/// 呼び出し元は `execute_create_table`／`execute_alter_table_add_column`（永続化前）。
/// 読み出し時補完（`row_codec::default_scalar`）は常に UTC で解釈するが、正規化後の値は
/// 明示 offset を持つためセッションによらず同じ値になる（既存カタログの TZ 無し既定値は
/// 当時の DDL セッション＝常に UTC と同じ解釈のまま）。TZ 付きの既定値も同じ UTC 表記へ揃う。
/// 解釈できない値は DDL を拒否する（エラー文言に値を含めない）。
fn normalize_timestamptz_default(column: &mut ColumnDef) -> Result<(), SqlSurfaceError> {
    if column.ty != ColumnType::TimestampTz {
        return Ok(());
    }
    // `default_expr` と `fill_value` の両方を同じ規則で正規化する（Issue #1627。
    // ミラー状態なら同じ値になる）。
    normalize_timestamptz_slot(&column.name, &mut column.default_expr)?;
    normalize_timestamptz_slot(&column.name, &mut column.fill_value)
}

/// `default_expr` スロットだけを `TIMESTAMPTZ` 向けに正規化する（`ALTER COLUMN SET DEFAULT`。
/// Issue #1628）。[`normalize_timestamptz_default`] は `fill_value` まで書き換えるため、補完値を
/// 変えてはならない本経路では使わない。
fn normalize_timestamptz_slot_if_needed(column: &mut ColumnDef) -> Result<(), SqlSurfaceError> {
    if column.ty != ColumnType::TimestampTz {
        return Ok(());
    }
    normalize_timestamptz_slot(&column.name, &mut column.default_expr)
}

/// [`normalize_timestamptz_default`] の 1 スロット分（INSERT 既定値または補完値）。
fn normalize_timestamptz_slot(
    column_name: &str,
    slot: &mut Option<ColumnDefault>,
) -> Result<(), SqlSurfaceError> {
    use crate::datetime::{DateTimeLiteralError, TimestampTzLiteralError};
    let Some(ColumnDefault::Text(text)) = &*slot else {
        return Ok(());
    };
    let tz = crate::datetime::current_session_time_zone();
    match crate::datetime::parse_timestamptz(text, &tz) {
        Ok(micros) => {
            *slot = Some(ColumnDefault::Text(crate::datetime::format_timestamptz(
                micros,
                &crate::datetime::SessionTimeZone::utc(),
            )));
            Ok(())
        }
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Format(_))) => {
            Err(SqlSurfaceError::invalid_datetime_format(format!(
                "column {:?} DEFAULT has an invalid datetime format for its type",
                column_name
            )))
        }
        Err(TimestampTzLiteralError::Literal(DateTimeLiteralError::Overflow(_))) => {
            Err(SqlSurfaceError::datetime_field_overflow(format!(
                "column {:?} DEFAULT is out of range for its type",
                column_name
            )))
        }
        Err(TimestampTzLiteralError::UnknownTimeZone) => {
            Err(SqlSurfaceError::InvalidParameterValue {
                detail: "time zone not recognized",
            })
        }
    }
}

fn default_too_long(column_name: &str) -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large(format!(
        "column {column_name:?} DEFAULT literal exceeds length limit"
    ))
}

/// `Storage::alter_table_add_column`（および ENUM 型名解決）の [`CatalogError`] を
/// SQL 表層の契約へ写像する（ERR-2。Issue #900）。`catalog::table_lookup_error`
/// （読み取り専用経路向け）とは意図的に共有しない——`ColumnAlreadyExists`・
/// `TooManyColumns` は読み取り経路には現れない DDL 固有の意味を持つため。
/// エラー文言にテナント・行内容・redb 内部詳細は含めない（security.md）。
fn map_add_column_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::ColumnAlreadyExists(name) => SqlSurfaceError::duplicate_column(name),
        // 列数上限超過は `CREATE TABLE` の列数上限（`validate_create_table_tokens`）
        // と同じく `54000` へ写像する。
        CatalogError::TooManyColumns { count } => {
            SqlSurfaceError::payload_too_large(format!("too many columns: {count}"))
        }
        // 行識別方式が未対応の組み合わせ（採番方式の表の暗黙 id 前提の経路など）は固定文言の `0A000`
        // （TABLE-23・Issue #2199。入力不正ではない）。
        CatalogError::Invalid(detail)
            if detail == crate::catalog::ROW_IDENTITY_UNSUPPORTED_MESSAGE =>
        {
            SqlSurfaceError::FeatureNotSupported { detail }
        }
        CatalogError::Invalid(detail) => SqlSurfaceError::UnsupportedSyntax { detail },
        CatalogError::TypeNotFound(name) => SqlSurfaceError::UndefinedType { name },
        // 依存ビューの列束縛を壊す・変える追加（Issue #3642）。表名・ビュー名は含めない。
        // 依存ビューの束縛検査の上限超過（ビュー数・連鎖長）。他のビュー DDL と同じ `54000`。
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        CatalogError::DependentViewsExist(_) => SqlSurfaceError::FeatureNotSupported {
            detail: "cannot add a column that would change how a dependent view resolves its columns"
                .to_string(),
        },
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で書き込み
        // ゲートの待機上限を超えた。他の DDL・書き込み入口と同じく `55P03`。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        // 対象名がビュー（Issue #909）。現行の `alter_table_add_column` はテーブル
        // 名前空間のみを引くため到達しないが、将来ビュー判別を内包した場合も
        // `42809` に揃える。
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        // ストレージ側の内部破損・想定外事象・本 DDL からは到達しないはずの
        // variant はいずれも詳細を露出しない `Internal`（`XX000`）へ丸める
        // （fail-closed。ワイルドカード腕を置かず全 variant を明示列挙する
        // ことで、将来の追加 variant をコンパイラに検出させる）。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::Backend(_)
        | CatalogError::CorruptSchema(_)
        | CatalogError::TableAlreadyExists(_)
        | CatalogError::RowNotFound(_)
        | CatalogError::IncompatibleRowKeyFormat
        | CatalogError::TableGenerationCounterOverflow
        | CatalogError::TypeAlreadyExists(_)
        | CatalogError::DependentObjectsStillExist(_)
        | CatalogError::ColumnNotFound(_)
        | CatalogError::AmbiguousColumn(_)
        | CatalogError::ProtectedColumn(_)
        | CatalogError::IncompatibleTypeChange { .. }
        | CatalogError::ViewNotFound(_)
        | CatalogError::ViewDefinitionChanged(_)
        | CatalogError::ViewReferenceCycle(_)
        | CatalogError::SchemaAlreadyExists(_)
        | CatalogError::SchemaNotFound(_)
        | CatalogError::ReservedSchemaName(_)
        | CatalogError::BuiltinSchema(_)
        | CatalogError::NotObjectOwner
        // `UniqueConstraintViolation` は `Storage::alter_table_add_unique_constraint`
        // 専用（TABLE-16・TASK-204、Issue #905）で、`alter_table_add_column` からは
        // 返らない（到達不能）。
        | CatalogError::UniqueConstraintViolation
        // 索引宣言（TASK-206・INDEX-7、Issue #908）専用の変種で、
        // `alter_table_add_column` からは返らない（到達不能）。
        | CatalogError::IndexAlreadyExists(_)
        | CatalogError::IndexNotFound(_)
        | CatalogError::IndexKindMismatch(_)
        | CatalogError::IndexCollationNotSupported(_)
        | CatalogError::IndexLimitExceeded(_)
        // `FOREIGN KEY` 宣言の照合（`create_table` 専用。TABLE-17・TASK-205、
        // Issue #907）は `alter_table_add_column` からは返らない（到達不能）。
        | CatalogError::InvalidForeignKey(_)
        // 制約名の操作（`ALTER TABLE ... ADD/DROP CONSTRAINT`。Issue #1067）専用の
        // 変種で、`alter_table_add_column` からは返らない（到達不能）。
        | CatalogError::ConstraintAlreadyExists(_)
        | CatalogError::MultiplePrimaryKeys(_)
        | CatalogError::ColumnInPrimaryKey(_)
        | CatalogError::ConstraintNotFound(_)
        | CatalogError::ConstraintLimitExceeded(_)
        // `ALTER TABLE ... ADD FOREIGN KEY` の既存行検証違反（TABLE-22・
        // TASK-233、Issue #1069）専用の変種で、`alter_table_add_column` からは
        // 返らない（到達不能）。
        | CatalogError::ForeignKeyViolation
        | CatalogError::NotNullConstraintViolation(_) => SqlSurfaceError::Internal {
            detail: "internal error".to_string(),
        },
    }
}

/// `CREATE VIEW <name> AS <body>`（TABLE-18・SQL-23・TASK-205、Issue #909）の
/// 成功応答。[`DropTableOutcome`] と同じくフィールドを持たない（作成した
/// ビューの内容・他テナントの存在情報を応答から推測できないようにする必要は
/// ないが、`Insert`／`Truncate` と異なり返す値自体がないため設計を揃える）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateViewOutcome {}

/// `CREATE MATERIALIZED VIEW ...`（TABLE-42・Issue #1664）の成功応答。
///
/// テナント境界（P0）: 行数は **作成したセッション自身の文脈の実体の行数だけ**を運ぶ。他の文脈
/// （他テナント・別の可視性集合）の件数を合算すると、DDL 権限を持つ主体に他テナントの件数が
/// 漏れるため、合算は構造的にできない（フィールドを 1 つの `Option<u64>` に限る）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateMaterializedViewOutcome {
    /// `IF NOT EXISTS` により同名の relation があって何もしなかったか。
    pub(crate) skipped: bool,
    /// `WITH DATA` で初回実体化したか（`WITH NO DATA`・`skipped` では偽）。
    pub(crate) populated: bool,
    /// 作成者の文脈の実体の行数（`WITH DATA` で作成者の文脈が実体化対象だったときだけ `Some`）。
    pub(crate) own_rows: Option<u64>,
}

impl CreateMaterializedViewOutcome {
    /// `IF NOT EXISTS` の no-op か。
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// 初回実体化を行ったか。
    pub fn populated(&self) -> bool {
        self.populated
    }

    /// 作成者自身の文脈の実体の行数（`SELECT <n>` タグ用）。他文脈の件数は含まない。
    /// 実体化していない場合・作成者の文脈が実体化対象外の場合は `None`。
    pub fn own_rows(&self) -> Option<u64> {
        self.own_rows
    }
}

/// `CatalogError` を `CREATE MATERIALIZED VIEW`（TABLE-42・Issue #1664）の SQL 表層の契約へ写像する。
/// 名前衝突 `42P07`、参照先不存在 `42P01`、件数・行数・本文サイズ上限 `54000`、書き込みゲート待機の
/// 超過 `55P03`。文言に他テナントの情報・内部詳細を含めない。
pub(crate) fn map_create_matview_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TableAlreadyExists(name) => SqlSurfaceError::DuplicateTable { name },
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        // 一意索引（Issue #1667）の宣言がある matview の実体書き込みで文脈内に重複があった。
        // 固定文言で、テナント・値・件数を含めない。
        CatalogError::UniqueConstraintViolation => SqlSurfaceError::UniqueViolation,
        CatalogError::Invalid(_) => SqlSurfaceError::feature_not_supported(
            "materialized view definition or data cannot be stored",
        ),
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        // Tx 内の CREATE の符号化・一意性検査・挿入の行ループで検出した期限切れ・切断（`write_context_entity_in_txn` の
        // `interruptible`）。文脈によらず `57014` で伝播する。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "CREATE MATERIALIZED VIEW failed".to_string(),
        },
    }
}

/// `REFRESH MATERIALIZED VIEW ...`（TABLE-42・Issue #1665）の成功応答。
///
/// テナント境界（P0）: 件数を運ばない（pg の固定タグ `REFRESH MATERIALIZED VIEW` に件数は無く、
/// 他文脈の件数を DDL 権限を持つ主体へ返せない構造にする）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshMaterializedViewOutcome {
    /// `WITH DATA` で再実体化したか（`WITH NO DATA` では偽）。
    pub(crate) populated: bool,
}

impl RefreshMaterializedViewOutcome {
    /// 再実体化を行ったか（`WITH NO DATA` なら偽）。
    pub fn populated(&self) -> bool {
        self.populated
    }
}

/// `CatalogError` を `REFRESH MATERIALIZED VIEW`（TABLE-42・Issue #1665）の SQL 表層の契約へ写像する。
/// 不存在 `42P01`、種別違い `42809`、行数上限 `54000`、書き込みゲート待機の超過 `55P03`。
/// 文言に他テナントの情報・内部詳細を含めない。
pub(crate) fn map_refresh_matview_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ViewNotFound(name) | CatalogError::TableNotFound(name) => {
            SqlSurfaceError::UndefinedTable { name }
        }
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        CatalogError::UniqueConstraintViolation => SqlSurfaceError::UniqueViolation,
        CatalogError::Invalid(_) => SqlSurfaceError::feature_not_supported(
            "materialized view definition or data cannot be stored",
        ),
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "REFRESH MATERIALIZED VIEW failed".to_string(),
        },
    }
}

/// `DROP VIEW <name>`（TABLE-18・SQL-23・TASK-205、Issue #909）の成功応答。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropViewOutcome {
    /// `IF EXISTS` で全対象が無く何も削除しなかったか（Issue #1614・TABLE-36 ポインタ。
    /// 複数指定〔TABLE-37 (1)〕では「1 件も削除しなかった」）。
    /// CommandComplete のタグは通常の DROP と同一のため、wire 側は参照しない。
    pub(crate) skipped: bool,
    /// `CASCADE` で連鎖削除した依存ビュー（適用順。TABLE-37、Issue #1641）。
    /// **BREAKING CHANGE**: 本フィールドのため `Copy` を外した。
    pub(crate) cascaded: Vec<CascadedObject>,
}

impl DropViewOutcome {
    /// `IF EXISTS` により対象不在で no-op 成功した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// `CASCADE` で連鎖削除した依存オブジェクト（`RESTRICT` 時は空）。
    pub fn cascaded(&self) -> &[CascadedObject] {
        &self.cascaded
    }
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体。
/// `crate::catalog::Storage::create_view` へ委譲する（構文検証段〔
/// `validate_create_view_tokens`〕はカタログを一切照会していないため、
/// 参照先の存在確認・ネスト深さ判定・名前衝突判定はすべてこの呼び出しの
/// 中で初めて行われる）。
pub(crate) fn execute_create_view(
    storage: &Storage,
    validated: &ValidatedCreateView,
    limits: ObjectCountLimits,
) -> Result<CreateViewOutcome, SqlSurfaceError> {
    storage
        .create_view_with_object_limits(
            validated.name(),
            validated.base_relation(),
            validated.body_sql(),
            validated.column_aliases(),
            validated.check_option(),
            limits,
        )
        .map_err(map_create_view_error)?;
    Ok(CreateViewOutcome {})
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体。
/// `crate::catalog::Storage::drop_view` へ委譲する。
pub(crate) fn execute_drop_view(
    storage: &Storage,
    validated: &ValidatedDropView,
) -> Result<DropViewOutcome, SqlSurfaceError> {
    // `IF EXISTS` かつ対象不在（`ViewNotFound`）だけを成功へ読み替える。`Storage::drop_view` は
    // `ViewNotFound` を commit 前に返し txn が破棄されるため、カタログ・台帳・世代は変わらない。
    // 種類違い（`42809`）・依存（`2BP01`）・ロック timeout 等は読み替えず従来の写像へ流す
    // （fail-closed。権限ゲートは呼び出し元で通過済みのため存在オラクルにならない）。
    match storage.drop_view_with_behavior(validated.name(), validated.behavior()) {
        Ok(cascaded) => Ok(DropViewOutcome {
            skipped: false,
            cascaded,
        }),
        Err(CatalogError::ViewNotFound(_)) if validated.if_exists() => Ok(DropViewOutcome {
            skipped: true,
            cascaded: Vec::new(),
        }),
        Err(e) => Err(map_drop_view_error(e)),
    }
}

/// `DROP MATERIALIZED VIEW ...`（TABLE-42 (5)・TABLE-37、Issue #1667）の成功応答。
/// 連鎖削除の報告には共有カタログのオブジェクト名だけを含み、テナント・行数の情報は持たない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropMaterializedViewOutcome {
    /// `IF EXISTS` で 1 件も削除しなかったか（全対象が不在）。
    pub(crate) skipped: bool,
    /// `CASCADE` で連鎖削除した依存オブジェクト（適用順。依存する側が先）。
    pub(crate) cascaded: Vec<CascadedObject>,
}

impl DropMaterializedViewOutcome {
    /// `IF EXISTS` により全対象が不在で no-op 成功した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// `CASCADE` で連鎖削除した依存オブジェクト（`RESTRICT` 時は空）。
    pub fn cascaded(&self) -> &[CascadedObject] {
        &self.cascaded
    }
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体。
/// `Storage::drop_materialized_views` へ委譲する（全体で単一 write txn・単一 commit）。
pub(crate) fn execute_drop_materialized_view(
    storage: &Storage,
    validated: &ValidatedDropMaterializedView,
) -> Result<DropMaterializedViewOutcome, SqlSurfaceError> {
    let report = storage
        .drop_materialized_views(
            validated.names(),
            validated.if_exists(),
            validated.behavior(),
        )
        .map_err(map_drop_matview_error)?;
    Ok(DropMaterializedViewOutcome {
        skipped: report.dropped == 0,
        cascaded: report.cascaded,
    })
}

/// `DROP MATERIALIZED VIEW` を共有 write txn の中で実行する（Issue #3703）。commit はしない。
/// 確認点は文の期限・切断を確認する。写像は autocommit と同じ [`map_drop_matview_error`]。
pub(crate) fn execute_drop_materialized_view_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropMaterializedView,
) -> Result<DropMaterializedViewOutcome, SqlSurfaceError> {
    let report = crate::catalog::materialized::drop_materialized_views_in_txn(
        write_txn,
        validated.names(),
        validated.if_exists(),
        validated.behavior(),
        true,
    )
    .map_err(map_drop_matview_error)?;
    Ok(DropMaterializedViewOutcome {
        skipped: report.dropped == 0,
        cascaded: report.cascaded,
    })
}

/// `Storage::drop_materialized_views` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （対象不存在 `42P01`、表・ビュー・索引名を指定 `42809`、依存が残存 `2BP01`、書き込みゲート
/// 待機の超過 `55P03`）。文言に他テナントの情報・内部詳細を含めない。
pub(crate) fn map_drop_matview_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ViewNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::DependentViewsExist(name)
        | CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed relation reference in DROP MATERIALIZED VIEW")
        }
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "DROP MATERIALIZED VIEW failed".to_string(),
        },
    }
}

/// `Storage::create_view` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （ERR-6 の管轄表: 名前衝突 `42P07`、参照先不存在 `42P01`、ネスト深さ・
/// 登録件数上限超過 `54000`）。エラー文言にテナント・行内容・redb 内部詳細は
/// 含めない（security.md P0）。
pub(crate) fn map_create_view_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TableAlreadyExists(name) => SqlSurfaceError::DuplicateTable { name },
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        // LATERAL を含むビュー本文の遅延再検証（Issue #3324）は未知列・曖昧列の分類を保つ。
        CatalogError::ColumnNotFound(name) => SqlSurfaceError::UndefinedColumn { name },
        CatalogError::AmbiguousColumn(name) => SqlSurfaceError::AmbiguousColumn { name },
        // 原因別の固定文言（Issue #3240。TABLE-18・TABLE-41・ERR-6）。catalog 側の定数と
        // 完全一致したものだけを写し、未知の detail は汎用文言へ丸める（fail-closed。
        // detail は応答へ連結しない）。
        CatalogError::Invalid(d) => view_definition_error(&d),
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で書き込み
        // ゲートの待機上限を超えた。他の書き込み入口（`CREATE TABLE`／
        // `DROP TABLE`）と同じく `55P03` を返す（`XX000` へ丸めない）。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "CREATE VIEW failed".to_string(),
        },
    }
}

/// `CatalogError::Invalid` の detail（catalog の `VIEW_*_MESSAGE` 定数）を SQL 表層の契約へ
/// 写像する（Issue #3240）。未対応機能は `0A000`、それ以外の定義エラーは `42601`。
/// 定数以外の detail は汎用の固定文言にし、そのまま外へ出さない。
fn view_definition_error(detail: &str) -> SqlSurfaceError {
    use crate::catalog::{
        VIEW_BASE_MISMATCH_MESSAGE, VIEW_BODY_LEXICAL_MESSAGE, VIEW_BODY_SHAPE_MESSAGE,
        VIEW_BUFFERED_POSITION_MESSAGE, VIEW_DUPLICATE_ALIAS_MESSAGE,
        VIEW_JOIN_REFERENCES_VIEW_MESSAGE, VIEW_OVER_ALIASED_MESSAGE,
        VIEW_OVER_BUFFERED_LAYER_MESSAGE, VIEW_TOO_MANY_ALIASES_MESSAGE,
        VIEW_UNSUPPORTED_FEATURE_MESSAGE,
    };
    if detail == VIEW_UNSUPPORTED_FEATURE_MESSAGE {
        return SqlSurfaceError::feature_not_supported(VIEW_UNSUPPORTED_FEATURE_MESSAGE);
    }
    let known: [&'static str; 9] = [
        VIEW_BODY_LEXICAL_MESSAGE,
        VIEW_BODY_SHAPE_MESSAGE,
        VIEW_BASE_MISMATCH_MESSAGE,
        VIEW_JOIN_REFERENCES_VIEW_MESSAGE,
        VIEW_BUFFERED_POSITION_MESSAGE,
        VIEW_OVER_BUFFERED_LAYER_MESSAGE,
        VIEW_OVER_ALIASED_MESSAGE,
        VIEW_TOO_MANY_ALIASES_MESSAGE,
        VIEW_DUPLICATE_ALIAS_MESSAGE,
    ];
    match known.iter().find(|m| **m == detail) {
        Some(m) => SqlSurfaceError::unsupported(*m),
        None => SqlSurfaceError::unsupported("invalid view definition"),
    }
}

/// `CREATE OR REPLACE VIEW`（TABLE-41 (2)・Issue #1660）の実行本体。`require_ddl_permission` と
/// 互換性検査（`core`）を通過したセッションに限り呼ばれ、`expected_old`（検査に使った旧定義）を
/// `Storage::create_or_replace_view_checked` の compare-and-swap へ渡す（旧定義と、検査が参照した
/// スキーマの指紋）と、新定義が列を末尾に追加するか（`appends_columns`。依存ビューの保守的ゲート用。
/// Issue #1661）。旧定義または参照スキーマが検査後に変わっていた
/// 場合は [`CatalogError::ViewDefinitionChanged`] が返り、呼び出し元が検査からやり直す。
pub(crate) fn execute_create_or_replace_view(
    storage: &Storage,
    validated: &ValidatedCreateView,
    expected_old: Option<&crate::catalog::ViewDef>,
    expected_fingerprint: Option<&[u8]>,
    appends_columns: bool,
    limits: ObjectCountLimits,
) -> Result<CreateViewOutcome, CatalogError> {
    storage.create_or_replace_view_checked(
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        validated.column_aliases(),
        expected_old,
        expected_fingerprint,
        appends_columns,
        validated.check_option(),
        limits,
    )?;
    Ok(CreateViewOutcome {})
}

/// [`execute_create_or_replace_view`] の [`CatalogError`] を SQL 表層の契約へ写像する
/// （種別違い `42809`、自己参照・循環 `42P17`、依存ビューを無効化する置換 `0A000`〔Issue #1661〕、
/// 競合による旧定義の変化 `55P03`。他は [`map_create_view_error`] と同じ）。
pub(crate) fn map_replace_view_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::ViewReferenceCycle(_) => SqlSurfaceError::InvalidObjectDefinition {
            detail: "view definition must not reference the view itself",
        },
        CatalogError::DependentViewsExist(_) => SqlSurfaceError::feature_not_supported(
            "cannot replace view because a dependent view would become invalid",
        ),
        CatalogError::ViewDefinitionChanged(_) => SqlSurfaceError::LockNotAvailable,
        other => map_create_view_error(other),
    }
}

/// `Storage::drop_view` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （ERR-6 の管轄表: 対象不存在 `42P01`、テーブル名を指定 `42809`、依存する
/// ビューが残存 `2BP01`）。
pub(crate) fn map_drop_view_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::ViewNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        // 標準形の関数本体が参照するビュー（Issue #2219）も同じ `2BP01`。
        CatalogError::DependentViewsExist(name)
        | CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed view reference in DROP VIEW")
        }
        // 明示トランザクション（SQL-31・TASK-221）が単一ライタを保持中で書き込み
        // ゲートの待機上限を超えた。他の書き込み入口（`CREATE TABLE`／
        // `DROP TABLE`）と同じく `55P03` を返す（`XX000` へ丸めない）。
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        // CASCADE の依存走査は cancel 有効で走るため、timeout・cancel は `57014` にする（Tx の期限昇格と整合）。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "DROP VIEW failed".to_string(),
        },
    }
}

/// `CREATE INDEX`（TASK-206・INDEX-7・SQL-23、Issue #908）の成功応答。
/// [`CreateTableOutcome`] と同じくフィールドを持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateIndexOutcome {}

/// `DROP INDEX`（TASK-206・INDEX-7・SQL-23、Issue #908）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropIndexOutcome {
    /// `IF EXISTS` で全対象が無く何も削除しなかったか（Issue #1614・TABLE-36 ポインタ。
    /// 複数指定〔TABLE-37 (1)〕では「1 件も削除しなかった」）。
    /// CommandComplete のタグは通常の DROP と同一のため、wire 側は参照しない。
    pub(crate) skipped: bool,
}

impl DropIndexOutcome {
    /// `IF EXISTS` により対象不在で no-op 成功した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体
/// （TASK-206・INDEX-7、Issue #908）。`crate::catalog::Storage::create_index`
/// （単一 write txn 内で名前衝突・対象の種別と存在・列整合・件数上限を判定して
/// 保存し、対象テーブルの世代を進める）へ委譲する。構文検証段
/// （`validate_create_index_tokens`）はカタログを一切照会していない。
pub(crate) fn execute_create_index(
    storage: &Storage,
    ctx: &PolicyContext,
    validated: &ValidatedCreateIndex,
    limits: ObjectCountLimits,
) -> Result<CreateIndexOutcome, SqlSurfaceError> {
    let def = build_create_index_def(validated)?;
    // `IF NOT EXISTS`（TABLE-36、Issue #1613）。`create_index` の write txn は名前衝突を最初に
    // 判定し commit・世代 bump の前に返るため、同名があれば定義を比較せず副作用なしで成功にする。
    // 式要素（INDEX-10、Issue #1648）の束縛エラーは `Sql` としてそのまま透過し、カタログ側の
    // 失敗だけを `map_create_index_error` で写像する。
    finish_create_index(
        storage.create_index_bound_with_arith(
            &def,
            validated.expression_keys(),
            validated.predicate(),
            index_arith(validated),
            validated.hnsw_family(),
            Some(&ContextKey::from_context(ctx)),
            limits,
        ),
        validated,
    )
}

/// `CREATE INDEX` を共有 write txn（明示・暗黙 Tx）の中で実行する（SQL-80・Issue #3313）。防御ゲート・
/// 定義の組み立て・束縛・既存行の検証・エラー写像は [`execute_create_index`] と同じ本体を通る。
/// 索引の構築ループ（既存行の走査）の期限は、呼び出し元が張る文の期限（`crate::interrupt`）が担う。
pub(crate) fn execute_create_index_in_txn(
    write_txn: &redb::WriteTransaction,
    ctx: &PolicyContext,
    validated: &ValidatedCreateIndex,
    limits: ObjectCountLimits,
) -> Result<CreateIndexOutcome, SqlSurfaceError> {
    let def = build_create_index_def(validated)?;
    finish_create_index(
        Storage::create_index_in_shared_txn(
            write_txn,
            &def,
            validated.expression_keys(),
            validated.predicate(),
            index_arith(validated),
            validated.hnsw_family(),
            Some(&ContextKey::from_context(ctx)),
            limits,
        ),
        validated,
    )
}

/// 作る索引の計算の版。論理ダンプの復元が付けた版があればそれ、無ければ新しい定義の版（Issue #4647）。
fn index_arith(validated: &ValidatedCreateIndex) -> crate::sql::udf_call::ExprArith {
    validated
        .restored_arith
        .unwrap_or(crate::sql::udf_call::ExprArith::NEW_STORED_DEFINITION)
}

/// [`execute_create_index`]／[`execute_create_index_in_txn`] が共有する、カタログ書き込みの結果の写像
/// （`IF NOT EXISTS` の同名 no-op・カタログエラーの SQLSTATE 写像）。
fn finish_create_index(
    result: Result<(), CreateIndexError>,
    validated: &ValidatedCreateIndex,
) -> Result<CreateIndexOutcome, SqlSurfaceError> {
    match result {
        Ok(()) => {}
        Err(CreateIndexError::Catalog(CatalogError::IndexAlreadyExists(_)))
            if validated.if_not_exists() => {}
        Err(CreateIndexError::Catalog(e)) => return Err(map_create_index_error(e)),
        Err(CreateIndexError::Sql(e)) => return Err(e),
    }
    Ok(CreateIndexOutcome {})
}

/// `CREATE INDEX` の構造検証済み入力から、カタログへ渡す索引定義を組み立てる（防御ゲートを含む。
/// カタログは引かない）。autocommit・共有 write txn の両方の実行本体が使う。
fn build_create_index_def(validated: &ValidatedCreateIndex) -> Result<IndexDef, SqlSurfaceError> {
    // 防御ゲート（INDEX-10、Issue #1648）: hnsw と式要素の組み合わせは構文段の最終ゲートで拒否
    // 済みだが、将来の経路変更で届いても、式を黙って落として列だけで保存しない（fail-closed）。
    // 式要素そのものは `create_index_bound` が書き込み txn 内で束縛する。一意索引と式要素の組
    // （Issue #1651）は受理し、`create_index_bound` が強制の前提を同一 txn で整える。
    // 防御ゲート（Issue #2217）: 組み込み以外の関数の判定を保留した文は、`core.rs` が UDF カタログの
    // 揮発性で必ずエラーへ解決する。ここへ届いても索引を作らない（fail-closed）。
    if validated.pending_user_function.is_some() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "user-defined functions in index expressions are not supported".to_string(),
        });
    }
    let has_expressions = validated.expression_keys().iter().any(Option::is_some);
    if has_expressions
        && !matches!(
            validated.method(),
            crate::sql::allowlist::IndexMethod::Btree
        )
    {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "expression indexes are not supported for this index kind yet".to_string(),
        });
    }
    // 防御ゲート（INDEX-11、Issue #1653・#1654）: 述語付きの未対応の組み合わせ（hnsw・COLLATE。
    // 部分 UNIQUE は Issue #1657 で受理）は構文段の最終ゲートで拒否済みだが、将来の経路変更で届いても、述語を黙って落として
    // 列だけの索引を保存しない（fail-closed）。述語そのものは `create_index_bound` が書き込み txn 内で
    // 束縛して正規化テキストと参照列を確定する。
    if validated.predicate().is_some()
        && (!matches!(
            validated.method(),
            crate::sql::allowlist::IndexMethod::Btree
        ) || validated.column_collations().iter().any(Option::is_some))
    {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "partial indexes are not supported for this index definition yet".to_string(),
        });
    }
    // 防御ゲート（Issue #2206・INDEX-8）: GIN と一意・照合の組み合わせは構文段で拒否済み。
    if validated.gin_opclass().is_some()
        && (validated.is_unique() || validated.column_collations().iter().any(Option::is_some))
    {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "USING gin does not support this index definition".to_string(),
        });
    }
    // 防御ゲート（SQL-33 (5)、Issue #2029）: `WITH (m, ef_construction)` は HNSW だけが持てる。
    // 構文段で拒否済みだが、将来の経路変更で届いても黙って落とさない（fail-closed）。
    if validated.hnsw_options().is_some() && !validated.is_hnsw() {
        return Err(SqlSurfaceError::FeatureNotSupported {
            detail: "storage parameters are only supported for USING hnsw".to_string(),
        });
    }
    let kind = match validated.method() {
        // 演算子クラス省略は `vector_cosine_ops` の別名で、明示の cosine と同じ `IndexDef`
        // （永続形 v1）になる（Issue #2239）。
        crate::sql::allowlist::IndexMethod::Hnsw(opclass) => IndexKind::Hnsw(opclass),
        crate::sql::allowlist::IndexMethod::Gin(opclass) => IndexKind::Gin(opclass),
        crate::sql::allowlist::IndexMethod::Btree => IndexKind::Scalar,
    };
    // 索引は対象表と同じ SCHEMA に置く（`CREATE INDEX i ON s.t` の索引は `s` の `i`。PG と同じく
    // 索引名は修飾できない。TABLE-27・Issue #1717）。
    let index_key = crate::catalog::namespace::sibling_key(validated.table(), validated.name())
        .map_err(map_create_index_error)?;
    let def = IndexDef::new(
        index_key,
        validated.table().to_string(),
        kind,
        validated.columns().to_vec(),
    )
    .with_column_collations(validated.column_collations().to_vec())
    // `CREATE UNIQUE INDEX`（Issue #1616・INDEX-9）。UNIQUE 制約への展開と既存行の重複検査は
    // `Storage::create_index` が同一 write txn で行う。
    .with_unique(validated.is_unique())
    // HNSW の構築パラメータ（SQL-33 (5)、Issue #2029）。`WITH` 省略は `None`（従来の永続形）。
    .with_hnsw_options(validated.hnsw_options());
    Ok(def)
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体
/// （TASK-206・INDEX-7、Issue #908）。`crate::catalog::Storage::drop_index` へ委譲する。
pub(crate) fn execute_drop_index(
    storage: &Storage,
    validated: &ValidatedDropIndex,
) -> Result<DropIndexOutcome, SqlSurfaceError> {
    // `IF EXISTS` かつ対象不在（`IndexNotFound`）だけを成功へ読み替える。`Storage::drop_index` は
    // `IndexNotFound` を commit 前に返し txn が破棄されるため、カタログ・台帳・世代は変わらない。
    // 種類違い（`42809`）・依存（`2BP01`）・ロック timeout 等は読み替えず従来の写像へ流す
    // （fail-closed。権限ゲートは呼び出し元で通過済みのため存在オラクルにならない）。
    match storage.drop_index(validated.name()) {
        Ok(()) => Ok(DropIndexOutcome { skipped: false }),
        Err(CatalogError::IndexNotFound(_)) if validated.if_exists() => {
            Ok(DropIndexOutcome { skipped: true })
        }
        Err(e) => Err(map_drop_index_error(e)),
    }
}

/// `DROP INDEX` を共有 write txn（明示・暗黙 Tx）の中で実行する（SQL-80・Issue #3313）。判定・削除・
/// `IF EXISTS` の読み替え・エラー写像は [`execute_drop_index`] と同じ。
pub(crate) fn execute_drop_index_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropIndex,
) -> Result<DropIndexOutcome, SqlSurfaceError> {
    match Storage::drop_index_in_shared_txn(write_txn, validated.name()) {
        Ok(()) => Ok(DropIndexOutcome { skipped: false }),
        Err(CatalogError::IndexNotFound(_)) if validated.if_exists() => {
            Ok(DropIndexOutcome { skipped: true })
        }
        Err(e) => Err(map_drop_index_error(e)),
    }
}

/// `Storage::create_index` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （ERR-6: 名前衝突 `42P07`、対象テーブル不存在 `42P01`、対象がビュー `42809`、
/// 列不存在 `42703`、種別と列型の不整合 `0A000`、照合を持てない列への `COLLATE` `42804`、
/// 件数上限 `54000`）。エラー文言に
/// テナント・行内容・redb 内部詳細は含めない（security.md P0）。
pub(crate) fn map_create_index_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::IndexAlreadyExists(name) => SqlSurfaceError::DuplicateTable { name },
        CatalogError::TableNotFound(name) => SqlSurfaceError::UndefinedTable { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::ColumnNotFound(name) => SqlSurfaceError::UndefinedColumn { name },
        CatalogError::IndexKindMismatch(detail) => SqlSurfaceError::FeatureNotSupported { detail },
        // 照合を持てない列（`id`・数値・`VECTOR` 等）・`USING hnsw` への `COLLATE`（Issue #2191。
        // PostgreSQL と同じ `42804`）。
        CatalogError::IndexCollationNotSupported(detail) => {
            SqlSurfaceError::datatype_mismatch(detail)
        }
        CatalogError::IndexLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        // 一意索引（`CREATE UNIQUE INDEX`。Issue #1616・INDEX-9）: 既存行の重複は `23505`
        // （固定文言。テナント・値・件数を含めない）、制約名前空間の衝突は `42P07`、
        // 制約数上限は `54000`。
        CatalogError::UniqueConstraintViolation => SqlSurfaceError::UniqueViolation,
        CatalogError::ConstraintAlreadyExists(name) => SqlSurfaceError::DuplicateTable { name },
        CatalogError::ConstraintLimitExceeded(detail) => {
            SqlSurfaceError::PayloadTooLarge { detail }
        }
        // 識別子形状・列数（構文検証段で既に拒否済みのため通常は到達しない）。
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed index definition in CREATE INDEX")
        }
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "CREATE INDEX failed".to_string(),
        },
    }
}

/// `Storage::drop_index` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （ERR-6: 索引不存在 `42704`、テーブル・ビュー名を指定 `42809`）。
pub(crate) fn map_drop_index_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::IndexNotFound(name) => SqlSurfaceError::UndefinedObject { name },
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        // 一意索引が他の FOREIGN KEY の参照先になっている（Issue #1616・INDEX-9）。
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed index reference in DROP INDEX")
        }
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "DROP INDEX failed".to_string(),
        },
    }
}

/// `CREATE SEQUENCE`（TABLE-24・SQL-23、Issue #1688）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateSequenceOutcome {}

/// `DROP SEQUENCE`（TABLE-24・SQL-23、Issue #1688）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropSequenceOutcome {}

/// `ALTER SEQUENCE`（TABLE-24・SQL-23、Issue #1689）の成功応答（RENAME も同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlterSequenceOutcome {}

/// SEQUENCE 定義の意味検証と既定値の補完（bigint 前提。PostgreSQL 17 の公開挙動）。
/// 昇順の既定は `MINVALUE 1`・`MAXVALUE i64::MAX`・`START = MINVALUE`、降順の既定は
/// `MINVALUE i64::MIN`・`MAXVALUE -1`・`START = MAXVALUE`。違反は `22023`（固定文言。値を含めない）。
fn resolve_sequence_params(
    validated: &ValidatedCreateSequence,
) -> Result<crate::catalog::sequence::SequenceParams, SqlSurfaceError> {
    let invalid = |detail: &'static str| SqlSurfaceError::InvalidParameterValue { detail };
    let increment = validated.increment.unwrap_or(1);
    if increment == 0 {
        return Err(invalid("INCREMENT must not be zero"));
    }
    let ascending = increment > 0;
    let min_value = validated
        .min_value
        .unwrap_or(if ascending { 1 } else { i64::MIN });
    let max_value = validated
        .max_value
        .unwrap_or(if ascending { i64::MAX } else { -1 });
    if min_value >= max_value {
        return Err(invalid("MINVALUE must be less than MAXVALUE"));
    }
    let start = validated
        .start
        .unwrap_or(if ascending { min_value } else { max_value });
    if start < min_value {
        return Err(invalid("START value cannot be less than MINVALUE"));
    }
    if start > max_value {
        return Err(invalid("START value cannot be greater than MAXVALUE"));
    }
    Ok(crate::catalog::sequence::SequenceParams {
        increment,
        min_value,
        max_value,
        start,
        cycle: validated.cycle.unwrap_or(false),
    })
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1688）。
/// 意味検証の後、`Storage::create_sequence`（単一 write txn 内で名前空間の衝突判定・件数上限）へ
/// 委譲する。SEQUENCE の定義は全テナント共有カタログのため `PolicyContext` は取らない。
pub(crate) fn execute_create_sequence(
    storage: &Storage,
    validated: &ValidatedCreateSequence,
    limits: ObjectCountLimits,
) -> Result<CreateSequenceOutcome, SqlSurfaceError> {
    let params = resolve_sequence_params(validated)?;
    storage
        .create_sequence_with_object_limits(validated.name(), &params, limits)
        .map_err(|e| map_sequence_error(e, "CREATE SEQUENCE failed"))?;
    Ok(CreateSequenceOutcome {})
}

/// 要素つき `CREATE SCHEMA` の `CREATE TABLE` 要素を、呼び出し側（`core::schema_elements`）が開いた write txn の
/// 中で作る（Issue #3286）。begin・commit・表の世代 bump は呼び出し側が行う。単独の
/// [`execute_create_table`] と同じ検査（SCHEMA 越境依存の拒否・定義の意味検証・暗黙 SEQUENCE の作成）と
/// 同じ txn 内本体を通し、第 2 の作成経路を作らない。要素側の `IF NOT EXISTS` は構文段が拒否済みのため扱わない。
/// `Err` の場合は呼び出し側が txn を破棄する（SCHEMA・作成済みの要素を含めて何も残らない）。
/// `enum_from_writer` が真なら ENUM 型を write txn から引く（DDL 後の Tx。同じ Tx の型の作成・削除を反映）。
pub(crate) fn create_table_element_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateTable,
    limits: &SchemaLimits,
    enum_from_writer: bool,
) -> Result<(), SqlSurfaceError> {
    crate::sql::schema_dependency::check_create_table(validated)?;
    // 要素の作成が write txn へ書くため、キャッシュは呼び出しごとの局所にする。
    let enum_exists_cache = crate::storage::read_source::TableExistenceCache::default();
    let enum_source = if enum_from_writer {
        EnumTypeSource::WriteTxn(write_txn, &enum_exists_cache)
    } else {
        EnumTypeSource::Committed(storage)
    };
    let schema = build_table_schema_with(Some(enum_source), validated, limits)?;
    let serials = implicit_sequences_in_column_order(&schema, validated)?;
    let created = if serials.is_empty() {
        Storage::create_table_in_write_txn(write_txn, &schema)
    } else {
        crate::catalog::sequence::create_table_with_implicit_sequences_in_txn(
            storage.sequence_allocator(),
            write_txn,
            &schema,
            &serials,
            limits.object_counts(),
        )
        .map(|_| ())
    };
    created.map_err(map_create_table_catalog_error)?;
    // commit 記録（SQL-38・Issue #2404）: スキーマ・カタログを変える書き込みは DDL として記録する。
    crate::storage::commit_log::note_ddl(write_txn, &schema.name);
    Ok(())
}

/// 要素つき `CREATE SCHEMA` の `CREATE VIEW` 要素を、呼び出し側の write txn の中で作る（Issue #3286。
/// [`create_table_element_in_txn`] と同じ位置づけ）。単独の `CREATE VIEW` 腕と同じ SCHEMA 越境依存の拒否と
/// 事前検証（`Storage::prepare_create_view`）・txn 内本体（`Storage::create_view_in_txn`）を通す。列別名・
/// `WITH CHECK OPTION`・`OR REPLACE` は構文段が拒否済みで、カタログを引く追加の事前検査は要らない。
pub(crate) fn create_view_element_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateView,
    limits: ObjectCountLimits,
) -> Result<(), SqlSurfaceError> {
    crate::sql::schema_dependency::check_view_body(validated.name(), validated.body_sql())?;
    let (encoded, shape) = Storage::prepare_create_view(
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        &[],
        crate::catalog::ViewCheckOption::None,
    )
    .map_err(map_create_view_error)?;
    Storage::create_view_in_txn(
        write_txn,
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        &encoded,
        &shape,
        limits,
    )
    .map_err(map_create_view_error)
}

/// 要素つき `CREATE SCHEMA` の `CREATE SEQUENCE` 要素を、呼び出し側の write txn の中で作る（Issue #3286）。
/// 意味検証（範囲 `22023`）と既定値の補完は単独の [`execute_create_sequence`] と同じ。
pub(crate) fn create_sequence_element_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateSequence,
    limits: ObjectCountLimits,
) -> Result<(), SqlSurfaceError> {
    let params = resolve_sequence_params(validated)?;
    crate::catalog::sequence::create_sequence_with_default_acl_in_txn(
        storage.sequence_allocator(),
        write_txn,
        validated.name(),
        &params,
        limits,
    )
    .map(|_| ())
    .map_err(|e| map_sequence_error(e, "CREATE SEQUENCE failed"))
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1688）。
/// `Storage::drop_sequence`（同一 write txn 内で依存 DEFAULT の検査・定義と全テナント分の
/// 状態行の削除）へ委譲する。
pub(crate) fn execute_drop_sequence(
    storage: &Storage,
    validated: &ValidatedDropSequence,
) -> Result<DropSequenceOutcome, SqlSurfaceError> {
    storage
        .drop_sequence(validated.name())
        .map_err(|e| map_sequence_error(e, "DROP SEQUENCE failed"))?;
    Ok(DropSequenceOutcome {})
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1689）。
/// オプション変更は `Storage::alter_sequence`（範囲違反は `22023`）、`RENAME TO` は
/// `Storage::rename_sequence` へ委譲する。`tenant_id` は RESTART なしの範囲検査で
/// 呼び出し元テナントの現在値を読むためだけに使う（他テナントの状態は読まない）。
pub(crate) fn execute_alter_sequence(
    storage: &Storage,
    tenant_id: &str,
    validated: &ValidatedAlterSequence,
) -> Result<AlterSequenceOutcome, SqlSurfaceError> {
    match &validated.action {
        AlterSequenceAction::Options(alter) => storage
            .alter_sequence(validated.name(), tenant_id, alter)
            .map_err(|e| match e {
                AlterSequenceError::Range(r) => {
                    SqlSurfaceError::InvalidParameterValue { detail: r.detail() }
                }
                AlterSequenceError::Catalog(c) => map_sequence_error(c, "ALTER SEQUENCE failed"),
            })?,
        AlterSequenceAction::Rename { new_name } => storage
            .rename_sequence(
                validated.name(),
                // 改名先は同じ SCHEMA に置く（TABLE-27・Issue #1717）。
                &crate::catalog::namespace::sibling_key(validated.name(), new_name)
                    .map_err(|e| map_sequence_error(e, "ALTER SEQUENCE failed"))?,
            )
            .map_err(|e| match e {
                // 名前参照の DEFAULT が壊れるため RENAME は拒否する（fail-closed）。
                CatalogError::DependentObjectsStillExist(_) => {
                    SqlSurfaceError::feature_not_supported(
                        "ALTER SEQUENCE RENAME of a sequence used by a column default is not supported",
                    )
                }
                other => map_sequence_error(other, "ALTER SEQUENCE failed"),
            })?,
    }
    Ok(AlterSequenceOutcome {})
}

/// SEQUENCE DDL の [`CatalogError`] を SQL 表層の契約へ写像する（名前重複 `42P07`・不在 `42P01`・
/// 種別違い `42809`・依存あり `2BP01`・上限超過 `54000`・ロック timeout `55P03`）。
/// 不在は未知の名前も（#1711 以降の）他テナントの名前も同じ経路で、エラー文言に存在情報を
/// 含めない（security.md P0）。
pub(crate) fn map_sequence_error(e: CatalogError, internal_detail: &str) -> SqlSurfaceError {
    match e {
        CatalogError::TableAlreadyExists(name) => SqlSurfaceError::duplicate_table(name),
        CatalogError::TableNotFound(name) => SqlSurfaceError::undefined_table(name),
        CatalogError::WrongObjectKind(name) => SqlSurfaceError::WrongObjectType { name },
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::ViewLimitExceeded(_) => {
            SqlSurfaceError::payload_too_large("too many sequences")
        }
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        // 依存・状態行・ACL の走査中の期限切れ・切断（Issue #3647。`57014`。Tx の持続時間超過は呼び出し側が `54000` へ変える）。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: internal_detail.to_string(),
        },
    }
}

/// `CREATE SCHEMA`（TABLE-27、Issue #1713）の成功応答（`IF NOT EXISTS` の no-op も同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateSchemaOutcome {}

/// `DROP SCHEMA`（TABLE-27、Issue #1713）の成功応答（`IF EXISTS` の no-op も同じ）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropSchemaOutcome {}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1713）。
/// 予約名・重複・件数上限の判定は `Storage::create_schema`（単一 write txn）に一本化する。
/// SCHEMA はテナント単位のため、`tenant_id`（呼び出し元の `PolicyContext`）を必ず渡す。
///
/// `owner` は作成者として記録するロール ID（束縛セッションの現在ロール。未束縛は `None` で所有者行を
/// 書かない。Issue #2236）。
pub(crate) fn execute_create_schema(
    storage: &Storage,
    tenant_id: &str,
    validated: &ValidatedCreateSchema,
    owner: Option<u64>,
) -> Result<CreateSchemaOutcome, SqlSurfaceError> {
    storage
        .create_schema_owned(tenant_id, validated.name(), validated.if_not_exists, owner)
        .map_err(|e| map_schema_error(e, "CREATE SCHEMA failed"))?;
    Ok(CreateSchemaOutcome {})
}

/// `ALTER SCHEMA ... RENAME TO`（TABLE-27、Issue #1716）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlterSchemaOutcome {}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1716）。
/// 組み込み名・存在・重複・予約名の判定は `Storage::rename_schema`（単一 write txn）に一本化する。
///
/// `gate` は [`crate::sql::privilege_gate::GateDecision`] 由来の所有者検査（運用者権限なら `Skip`。
/// 所有者検査は書き込み txn の中で行い、非所有者は `42501`。Issue #2236）。
pub(crate) fn execute_alter_schema(
    storage: &Storage,
    tenant_id: &str,
    validated: &ValidatedAlterSchema,
    gate: OwnerGate,
) -> Result<AlterSchemaOutcome, SqlSurfaceError> {
    storage
        .rename_schema_gated(tenant_id, validated.name(), validated.new_name(), gate)
        .map_err(|e| map_schema_error(e, "ALTER SCHEMA failed"))?;
    Ok(AlterSchemaOutcome {})
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体（Issue #1713）。
/// 組み込み SCHEMA の拒否・存在判定・空判定は `Storage::drop_schema` に一本化する。
///
/// `gate` は所有者検査（[`execute_alter_schema`] と同じ）。所有者が運用者権限なしで配下に relation の
/// ある `CASCADE` を実行すると `42501`（共有カタログの削除は運用者権限。Issue #2236）。
pub(crate) fn execute_drop_schema(
    storage: &Storage,
    tenant_id: &str,
    validated: &ValidatedDropSchema,
    gate: OwnerGate,
) -> Result<DropSchemaOutcome, SqlSurfaceError> {
    if validated.cascade {
        storage.drop_schema_cascade_gated(tenant_id, validated.name(), validated.if_exists, gate)
    } else {
        storage.drop_schema_gated(tenant_id, validated.name(), validated.if_exists, gate)
    }
    .map_err(|e| map_schema_error(e, "DROP SCHEMA failed"))?;
    Ok(DropSchemaOutcome {})
}

/// SCHEMA DDL の [`CatalogError`] を SQL 表層の契約へ写像する（重複 `42P06`・不在 `3F000`・
/// 予約名 `42939`・組み込み SCHEMA の削除 `42501`・中身あり `2BP01`・上限超過 `54000`・
/// ロック timeout `55P03`）。文言には利用者が書いた名前だけを含め、内部 ID・他テナントの
/// 情報・依存オブジェクト名は含めない（security.md P0）。
pub(crate) fn map_schema_error(e: CatalogError, internal_detail: &str) -> SqlSurfaceError {
    match e {
        CatalogError::SchemaAlreadyExists(name) => SqlSurfaceError::DuplicateSchema { name },
        CatalogError::SchemaNotFound(name) => SqlSurfaceError::InvalidSchemaName { name },
        CatalogError::ReservedSchemaName(name) => SqlSurfaceError::ReservedName { name },
        CatalogError::BuiltinSchema(_) | CatalogError::NotObjectOwner => {
            SqlSurfaceError::InsufficientPrivilege
        }
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::ViewLimitExceeded(_) => {
            SqlSurfaceError::payload_too_large("too many schemas")
        }
        CatalogError::Invalid(_) => SqlSurfaceError::unsupported("invalid schema name"),
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        // Tx 内の `DROP SCHEMA ... CASCADE` の走査・最終確認が文の期限・切断を検出した（Issue #3707）。
        // 固定文言の `57014` で、名前・他テナントの情報は含めない。
        CatalogError::Interrupted(reason) => SqlSurfaceError::QueryCanceled { reason },
        _ => SqlSurfaceError::Internal {
            detail: internal_detail.to_string(),
        },
    }
}

/// `CREATE TYPE ... AS ENUM`（TABLE-14・SQL-23・TASK-198、Issue #1194）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateTypeOutcome {}

/// `DROP TYPE`（TABLE-14・SQL-23・TASK-198、Issue #1194）の成功応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropTypeOutcome {
    /// `IF EXISTS` で全対象が無く何も削除しなかったか（Issue #1614・TABLE-36 ポインタ。
    /// 複数指定〔TABLE-37 (1)〕では「1 件も削除しなかった」）。
    /// CommandComplete のタグは通常の DROP と同一のため、wire 側は参照しない。
    pub(crate) skipped: bool,
}

impl DropTypeOutcome {
    /// `IF EXISTS` により対象不在で no-op 成功した場合に真。
    pub fn skipped(&self) -> bool {
        self.skipped
    }
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体
/// （Issue #1194）。`Storage::create_enum_type`（単一 write txn 内で名前検証・
/// 重複判定・件数上限を行う）へ委譲する。ENUM 型のカタログは全テナント共有で `PolicyContext` は取らない。
/// 型名は裸の名前（public）か、解決器が自テナントの SCHEMA から作った内部キー `#<schema_id>.<name>`
/// （Issue #3288。呼び出し元 `core::EngineCore` の実行腕が作成先の権限を検査済み）。
pub(crate) fn execute_create_type(
    storage: &Storage,
    validated: &ValidatedCreateType,
    limits: &SchemaLimits,
) -> Result<CreateTypeOutcome, SqlSurfaceError> {
    // 起動時設定 `--max-enum-labels`（Issue #1548）。storage 側の `CatalogError::Invalid`
    // は `42601` に写像されるため、構文段と同じ `54000` を保つにはここで先に判定する。
    if validated.labels().len() > limits.max_enum_labels() {
        return Err(SqlSurfaceError::payload_too_large("too many enum labels"));
    }
    storage
        .create_enum_type_with_object_limits(
            validated.name(),
            validated.labels().to_vec(),
            limits.object_counts(),
        )
        .map_err(map_create_type_error)?;
    Ok(CreateTypeOutcome {})
}

/// `require_ddl_permission` を通過したセッションに限り呼ばれる実行本体
/// （Issue #1194）。`Storage::drop_enum_type`（同一 write txn 内で依存列を判定し、
/// 残っていれば `DependentObjectsStillExist`）へ委譲する。型名は [`execute_create_type`] と同じく
/// 裸の名前か内部キー（Issue #3288）。
pub(crate) fn execute_drop_type(
    storage: &Storage,
    validated: &ValidatedDropType,
) -> Result<DropTypeOutcome, SqlSurfaceError> {
    // `IF EXISTS` かつ対象不在（`TypeNotFound`）だけを成功へ読み替える。`Storage::drop_enum_type` は
    // `TypeNotFound` を commit 前に返し txn が破棄されるため、カタログ・台帳・世代は変わらない。
    // 種類違い（`42809`）・依存（`2BP01`）・ロック timeout 等は読み替えず従来の写像へ流す
    // （fail-closed。権限ゲートは呼び出し元で通過済みのため存在オラクルにならない）。
    match storage.drop_enum_type(validated.name()) {
        Ok(()) => Ok(DropTypeOutcome { skipped: false }),
        Err(CatalogError::TypeNotFound(_)) if validated.if_exists() => {
            Ok(DropTypeOutcome { skipped: true })
        }
        Err(e) => Err(map_drop_type_error(e)),
    }
}

/// `Storage::create_enum_type` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （型名重複は `42710`（Issue #1405・TABLE-14・ERR-6）。定義不正・型数上限は `42601`）。
/// エラー文言にはラベル・テナント・redb 内部詳細を含めない（security.md P0）。
fn map_create_type_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TypeAlreadyExists(name) => SqlSurfaceError::duplicate_type(name),
        // 解析と実行の間に作成先の SCHEMA が消えた競合（Issue #3288。表・SEQUENCE の作成と同じ `42P01`）。
        // 名前は内部キーのまま渡し、ctx を持つ入口の出口（`map_text`）が公開名へ戻す。
        CatalogError::TableNotFound(name) => SqlSurfaceError::undefined_table(name),
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("invalid enum type definition in CREATE TYPE")
        }
        CatalogError::ViewLimitExceeded(detail) => SqlSurfaceError::PayloadTooLarge { detail },
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "CREATE TYPE failed".to_string(),
        },
    }
}

/// `Storage::drop_enum_type` の [`CatalogError`] を SQL 表層の契約へ写像する
/// （型不在 `42704`、依存列が残っている場合 `2BP01`）。文言に含めるのは削除対象の
/// 型名のみで、依存テーブル名は含めない。
pub(crate) fn map_drop_type_error(e: CatalogError) -> SqlSurfaceError {
    match e {
        CatalogError::TypeNotFound(name) => SqlSurfaceError::UndefinedObject { name },
        CatalogError::DependentObjectsStillExist(name) => {
            SqlSurfaceError::DependentObjectsStillExist { name }
        }
        CatalogError::Invalid(_) => {
            SqlSurfaceError::unsupported("malformed type reference in DROP TYPE")
        }
        CatalogError::WriteLockTimeout => crate::interrupt::lock_wait_error(),
        CatalogError::CommitFootprintUnrecordable => SqlSurfaceError::PayloadTooLarge {
            detail: "commit footprint limit exceeded".to_string(),
        },
        _ => SqlSurfaceError::Internal {
            detail: "DROP TYPE failed".to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// 明示・暗黙 Tx の VIEW・SEQUENCE・SCHEMA・型の DDL（SQL-80・Issue #3315）。
//
// 呼び出し元は `core/txn_ddl_objects.rs`（権限ゲート・writer の取得・DDL 状態の印の後に呼ぶ）。実行本体は
// autocommit と同じ catalog の write txn 内本体を共有し、エラーの写像も同じ `map_*` を通す。commit は
// Tx の COMMIT が 1 回だけ行う（ここでは begin・commit・メモリ上の状態の変更をしない）。
// ---------------------------------------------------------------------------

/// `CREATE VIEW`（`OR REPLACE` を除く）を共有 write txn の中で実行する（Issue #3315）。本文の構文検証・
/// 名前衝突・参照先の存在と深さ・件数上限は [`execute_create_view`] と同じ `Storage::prepare_create_view`・
/// `Storage::create_view_in_txn` を通す。列別名・`WITH CHECK OPTION` の事前検査は呼び出し側が済ませる。
pub(crate) fn execute_create_view_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateView,
    limits: ObjectCountLimits,
) -> Result<CreateViewOutcome, SqlSurfaceError> {
    let (encoded, shape) = Storage::prepare_create_view(
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        validated.column_aliases(),
        validated.check_option(),
    )
    .map_err(map_create_view_error)?;
    Storage::create_view_in_txn(
        write_txn,
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        &encoded,
        &shape,
        limits,
    )
    .map_err(map_create_view_error)?;
    Ok(CreateViewOutcome {})
}

/// `CREATE OR REPLACE VIEW` を共有 write txn の中で実行する（Issue #3554）。検査（旧定義・循環・列の互換）は
/// 呼び出し側が `EngineCore::plan_replace_view` で済ませ、その結果を compare-and-swap の材料として渡す。
/// 置換本体は autocommit と同じ `Storage::create_or_replace_view_in_txn`（旧定義の CAS・指紋・新本文の検証・
/// 依存ビューの再検証）を通し、エラーの写像も [`map_replace_view_error`] を共有する。Tx 内で CAS が食い違う
/// ことは、計画と置換が同じ write txn を読むため起こらない。起きたら再試行せず `XX000`（fail-closed）。
/// 戻り値の真偽は「既存の定義を置換した」（偽は新規作成。所有者は同じ txn で予約済みの作成者になる）。
pub(crate) fn execute_create_or_replace_view_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateView,
    expected_old: Option<&crate::catalog::ViewDef>,
    expected_fingerprint: Option<&[u8]>,
    appends_columns: bool,
    limits: ObjectCountLimits,
) -> Result<(CreateViewOutcome, bool), SqlSurfaceError> {
    let (shape, encoded) = Storage::prepare_replace_view(
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        validated.column_aliases(),
        validated.check_option(),
    )
    .map_err(map_replace_view_error)?;
    let replaced = Storage::create_or_replace_view_in_txn(
        write_txn,
        validated.name(),
        validated.base_relation(),
        validated.body_sql(),
        expected_old,
        expected_fingerprint,
        appends_columns,
        &shape,
        &encoded,
        limits,
    )
    .map_err(|e| match e {
        CatalogError::ViewDefinitionChanged(_) => SqlSurfaceError::Internal {
            detail: "CREATE VIEW failed".to_string(),
        },
        other => map_replace_view_error(other),
    })?;
    Ok((CreateViewOutcome {}, replaced))
}

/// `DROP VIEW` を共有 write txn の中で実行する（Issue #3315）。`IF EXISTS` で対象が無いときだけ
/// `skipped` の成功にする（何も書いていない）。連鎖削除（`CASCADE`）も同じ txn に載り、文の期限・切断で中断できる
/// （中断は `57014`。DDL 印は最終確認の後にだけ記録する）。
pub(crate) fn execute_drop_view_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropView,
) -> Result<DropViewOutcome, SqlSurfaceError> {
    match Storage::drop_view_with_behavior_in_txn(
        write_txn,
        validated.name(),
        validated.behavior(),
        true,
    ) {
        Ok(cascaded) => Ok(DropViewOutcome {
            skipped: false,
            cascaded,
        }),
        Err(CatalogError::ViewNotFound(_)) if validated.if_exists() => Ok(DropViewOutcome {
            skipped: true,
            cascaded: Vec::new(),
        }),
        Err(e) => Err(map_drop_view_error(e)),
    }
}

/// `CREATE SEQUENCE` を共有 write txn の中で実行する（Issue #3315）。払い出した内部 ID のメモリ上の
/// カーソルは作成時に捨てる（ROLLBACK で巻き戻る内部 ID の再利用対策。`catalog::sequence` の
/// `create_sequence_in_txn_evicting`）。
pub(crate) fn execute_create_sequence_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateSequence,
    limits: ObjectCountLimits,
) -> Result<CreateSequenceOutcome, SqlSurfaceError> {
    create_sequence_element_in_txn(storage, write_txn, validated, limits)?;
    Ok(CreateSequenceOutcome {})
}

/// `DROP SEQUENCE` を共有 write txn の中で実行する（Issue #3315）。戻り値の内部 ID は、Tx の commit 成功後に
/// 採番器から捨てるために呼び出し側が積む。
pub(crate) fn execute_drop_sequence_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropSequence,
) -> Result<(DropSequenceOutcome, u64), SqlSurfaceError> {
    let id = crate::catalog::sequence::drop_sequence_checked_in_txn(write_txn, validated.name())
        .map_err(|e| map_sequence_error(e, "DROP SEQUENCE failed"))?;
    Ok((DropSequenceOutcome {}, id))
}

/// `ALTER SEQUENCE`（オプション変更・`RESTART`・`RENAME TO`）を共有 write txn の中で実行する（Issue #3315・#3554・#3702）。
/// 戻り値は `RESTART` した SEQUENCE の内部 ID（`RESTART` でなければ `None`）。採番器のメモリ上の現在値はここでは
/// 変えない。RESTART は write txn 単位の Tx カーソル（`storage::commit_log::begin_sequence_restart`）に記録し、
/// 以後の採番はそのカーソルで行い、COMMIT が書き戻して採番器のメモリを捨てる。記録できない write txn
/// （一時ストレージ等）では、状態行を消す前に固定文言の `0A000` で拒否する（fail-closed）。
pub(crate) fn execute_alter_sequence_in_txn(
    storage: &Storage,
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    validated: &ValidatedAlterSequence,
) -> Result<(AlterSequenceOutcome, Option<u64>), SqlSurfaceError> {
    if matches!(&validated.action, AlterSequenceAction::Options(a) if a.restart.is_some())
        && !crate::storage::commit_log::sequence_restarts_available(write_txn)
    {
        return Err(SqlSurfaceError::feature_not_supported(
            "ALTER SEQUENCE RESTART is not supported in this transaction context",
        ));
    }
    let mut restarted = None;
    match &validated.action {
        AlterSequenceAction::Options(alter) => {
            let id = crate::catalog::sequence::alter_sequence_in_txn(
                storage.sequence_allocator(),
                write_txn,
                validated.name(),
                tenant_id,
                alter,
            )
            .map_err(|e| match e {
                AlterSequenceError::Range(r) => {
                    SqlSurfaceError::InvalidParameterValue { detail: r.detail() }
                }
                AlterSequenceError::Catalog(c) => map_sequence_error(c, "ALTER SEQUENCE failed"),
            })?;
            if alter.restart.is_some() {
                if !crate::storage::commit_log::begin_sequence_restart(write_txn, id) {
                    return Err(SqlSurfaceError::Internal {
                        detail: "sequence restart record unavailable".to_string(),
                    });
                }
                restarted = Some(id);
            }
        }
        AlterSequenceAction::Rename { new_name } => {
            crate::catalog::sequence::rename_sequence_checked_in_txn(
                write_txn,
                validated.name(),
                // 改名先は同じ SCHEMA に置く（TABLE-27・Issue #1717）。
                &crate::catalog::namespace::sibling_key(validated.name(), new_name)
                    .map_err(|e| map_sequence_error(e, "ALTER SEQUENCE failed"))?,
            )
            .map_err(|e| {
                match e {
            // 名前参照の DEFAULT が壊れるため RENAME は拒否する（fail-closed）。
            CatalogError::DependentObjectsStillExist(_) => SqlSurfaceError::feature_not_supported(
                "ALTER SEQUENCE RENAME of a sequence used by a column default is not supported",
            ),
            other => map_sequence_error(other, "ALTER SEQUENCE failed"),
        }
            })?
        }
    }
    Ok((AlterSequenceOutcome {}, restarted))
}

/// Tx 内の SCHEMA DDL が writer を取る前に行う静的検査（識別子・予約名・組み込み名。Issue #3315）。
/// autocommit と同じく、拒否が writer 競合（`55P03`）や Failed Tx の writer 保持に化けないようにする。
pub(crate) fn precheck_create_schema_in_txn(
    tenant_id: &str,
    validated: &ValidatedCreateSchema,
) -> Result<(), SqlSurfaceError> {
    crate::catalog::namespace::precheck_create_schema(tenant_id, validated.name())
        .map_err(|e| map_schema_error(e, "CREATE SCHEMA failed"))
}

/// [`precheck_create_schema_in_txn`] の `DROP SCHEMA` 版。
pub(crate) fn precheck_drop_schema_in_txn(
    tenant_id: &str,
    validated: &ValidatedDropSchema,
) -> Result<(), SqlSurfaceError> {
    crate::catalog::namespace::precheck_schema_name_change(tenant_id, validated.name(), None)
        .map_err(|e| map_schema_error(e, "DROP SCHEMA failed"))
}

/// [`precheck_create_schema_in_txn`] の `ALTER SCHEMA RENAME` 版。
pub(crate) fn precheck_alter_schema_in_txn(
    tenant_id: &str,
    validated: &ValidatedAlterSchema,
) -> Result<(), SqlSurfaceError> {
    crate::catalog::namespace::precheck_schema_name_change(
        tenant_id,
        validated.name(),
        Some(validated.new_name()),
    )
    .map_err(|e| map_schema_error(e, "ALTER SCHEMA failed"))
}

/// 要素なしの `CREATE SCHEMA` を共有 write txn の中で実行する（Issue #3315）。戻り値の真偽は「新規に作った」
/// （`IF NOT EXISTS` で既存のときは何も書かず偽）。
pub(crate) fn execute_create_schema_in_txn(
    write_txn: &redb::WriteTransaction,
    tenant_id: &str,
    validated: &ValidatedCreateSchema,
    owner: Option<u64>,
) -> Result<(CreateSchemaOutcome, bool), SqlSurfaceError> {
    let result = crate::catalog::namespace::create_schema_if_absent_in_txn(
        write_txn,
        tenant_id,
        validated.name(),
        validated.if_not_exists,
        crate::catalog::namespace::MAX_SCHEMAS_PER_TENANT,
        owner,
    )
    .map_err(|e| map_schema_error(e, "CREATE SCHEMA failed"))?;
    Ok((
        CreateSchemaOutcome {},
        result == crate::catalog::namespace::CreateSchemaResult::Created,
    ))
}

/// `ALTER SCHEMA ... RENAME TO` を共有 write txn の中で実行する（Issue #3315）。所有者検査は write txn 上で行う。
pub(crate) fn execute_alter_schema_in_txn(
    stage: &crate::catalog::txn_target::CatalogStage<'_>,
    tenant_id: &str,
    validated: &ValidatedAlterSchema,
    gate: OwnerGate,
) -> Result<AlterSchemaOutcome, SqlSurfaceError> {
    crate::catalog::namespace::rename_schema_gated_in_txn(
        stage,
        tenant_id,
        validated.name(),
        validated.new_name(),
        gate,
    )
    .map_err(|e| map_schema_error(e, "ALTER SCHEMA failed"))?;
    Ok(AlterSchemaOutcome {})
}

/// `DROP SCHEMA`（`CASCADE` あり・なし）を共有 write txn の中で実行する（Issue #3315・#3554）。
/// 戻り値は [`TxnDropSchema`]。`CASCADE` は `matviews` が `Drop` なら配下・依存の matview も同じ txn で消す
/// （掃除要求だけを書く）。`Reject` で matview に届くときは何も書かずに、包含の認可の拒否（`42501`）を返す
/// （呼び出し側は、実行者が注入された全文脈を包含しない構成でだけ `Reject` を渡す。所有者・権限の検査が先）。
pub(crate) fn execute_drop_schema_in_txn(
    storage: &Storage,
    stage: &crate::catalog::txn_target::CatalogStage<'_>,
    tenant_id: &str,
    validated: &ValidatedDropSchema,
    gate: OwnerGate,
    matviews: crate::catalog::namespace::MatviewCascade,
) -> Result<TxnDropSchema, SqlSurfaceError> {
    use crate::catalog::namespace::{CascadeMode, DropSchemaCascade, DropSchemaResult};
    if validated.cascade {
        return match storage
            .drop_schema_cascade_gated_in_txn(
                stage,
                tenant_id,
                validated.name(),
                validated.if_exists,
                gate,
                // 共有 write txn の走査・掃除は文の期限・切断を確認する（Issue #3707）。占有の前の事前判定は自動コミットも
                // 通るので、確認点を通さない（自動コミットの DROP は中断しない）。
                CascadeMode {
                    matviews,
                    interruptible: !stage.is_preflight(),
                },
            )
            .map_err(|e| map_schema_error(e, "DROP SCHEMA failed"))?
        {
            DropSchemaCascade::MatviewBlocked => Err(SqlSurfaceError::InsufficientPrivilege),
            DropSchemaCascade::Dropped { sequence_ids } => Ok(TxnDropSchema::Dropped {
                sequence_ids,
                functions_touched: true,
            }),
            DropSchemaCascade::NotFoundSkipped => Ok(TxnDropSchema::Skipped),
        };
    }
    let result = crate::catalog::namespace::drop_schema_gated_in_txn(
        stage,
        tenant_id,
        validated.name(),
        validated.if_exists,
        gate,
    )
    .map_err(|e| map_schema_error(e, "DROP SCHEMA failed"))?;
    Ok(match result {
        DropSchemaResult::Dropped => TxnDropSchema::Dropped {
            sequence_ids: Vec::new(),
            functions_touched: false,
        },
        DropSchemaResult::NotFoundSkipped => TxnDropSchema::Skipped,
    })
}

/// [`execute_drop_schema_in_txn`] の結果（`core/txn_ddl_objects.rs` が Tx の印・commit 後の副作用へ写す）。
pub(crate) enum TxnDropSchema {
    /// 削除した。`sequence_ids` は commit 成功後に採番器から捨てる ID、`functions_touched` は配下の関数行を
    /// 消しうるか（commit 後に UDF カタログの世代を進める）。
    Dropped {
        sequence_ids: Vec<u64>,
        functions_touched: bool,
    },
    /// `IF EXISTS` で不在の no-op。
    Skipped,
}

/// Tx 内 `CREATE TYPE` の事前検査（Issue #3315）。ラベル数の上限と予約名・ラベルの検証だけを行い何も書かない。
/// writer 取得・DDL 印より前に呼び、失敗しても Tx を継続できるようにする。
pub(crate) fn precheck_create_type_in_txn(
    validated: &ValidatedCreateType,
    limits: &SchemaLimits,
) -> Result<(), SqlSurfaceError> {
    if validated.labels().len() > limits.max_enum_labels() {
        return Err(SqlSurfaceError::payload_too_large("too many enum labels"));
    }
    Storage::prepare_create_enum_type(validated.name(), validated.labels())
        .map_err(map_create_type_error)?;
    Ok(())
}

/// `CREATE TYPE ... AS ENUM` を共有 write txn の中で実行する（Issue #3315）。ラベル数の上限と予約名は
/// [`execute_create_type`] と同じ判定を write txn を使う前に行う。
pub(crate) fn execute_create_type_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedCreateType,
    limits: &SchemaLimits,
) -> Result<CreateTypeOutcome, SqlSurfaceError> {
    if validated.labels().len() > limits.max_enum_labels() {
        return Err(SqlSurfaceError::payload_too_large("too many enum labels"));
    }
    let encoded = Storage::prepare_create_enum_type(validated.name(), validated.labels())
        .map_err(map_create_type_error)?;
    Storage::create_enum_type_in_txn(
        write_txn,
        validated.name(),
        &encoded,
        limits.object_counts(),
    )
    .map_err(map_create_type_error)?;
    Ok(CreateTypeOutcome {})
}

/// `DROP TYPE` を共有 write txn の中で実行する（Issue #3315）。`IF EXISTS` で対象が無いときだけ
/// `skipped` の成功にする（何も書いていない）。
pub(crate) fn execute_drop_type_in_txn(
    write_txn: &redb::WriteTransaction,
    validated: &ValidatedDropType,
) -> Result<DropTypeOutcome, SqlSurfaceError> {
    match Storage::drop_enum_type_in_txn(write_txn, validated.name()) {
        Ok(()) => Ok(DropTypeOutcome { skipped: false }),
        Err(CatalogError::TypeNotFound(_)) if validated.if_exists() => {
            Ok(DropTypeOutcome { skipped: true })
        }
        Err(e) => Err(map_drop_type_error(e)),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// `ALTER TABLE` の各写像関数（自動コミットと共有 write txn が共有する [`map_drop_alter_column_error`]・
    /// [`map_alter_constraint_error`]・[`map_rename_column_error`]）は、利用者の操作で起きうる [`CatalogError`] を
    /// `XX000` へ落とさず、期待する SQLSTATE を直接返す（「両経路が一致する」だけでは、両方が `XX000` でも通る）。
    /// 表は CatalogError の種類 → SQLSTATE。内部の破損・不整合だけが `XX000` のまま残る。
    // intentional: docs/design/alter-table-rename-table.md, docs/design/alter-table-rename-column.md
    #[test]
    fn alter_error_mappings_pin_user_reachable_variants_and_keep_internal_ones_xx000() {
        type Map = fn(CatalogError) -> SqlSurfaceError;
        let maps: [(&str, Map); 3] = [
            ("drop_alter_column", map_drop_alter_column_error),
            ("alter_constraint", map_alter_constraint_error),
            ("rename_column", map_rename_column_error),
        ];
        type Case = (&'static str, fn() -> CatalogError, &'static str);
        let user_reachable: [Case; 6] = [
            // 暫定拒否: ビュー・マテビューに参照される表の改名など。
            (
                "DependentViewsExist",
                || CatalogError::DependentViewsExist("t".into()),
                "0A000",
            ),
            (
                "ViewDefinitionChanged",
                || CatalogError::ViewDefinitionChanged("v".into()),
                "55P03",
            ),
            (
                "ViewLimitExceeded",
                || CatalogError::ViewLimitExceeded("limit".into()),
                "54000",
            ),
            (
                "TableAlreadyExists",
                || CatalogError::TableAlreadyExists("t".into()),
                "42P07",
            ),
            (
                "ColumnAlreadyExists",
                || CatalogError::ColumnAlreadyExists("c".into()),
                "42701",
            ),
            (
                "TypeNotFound",
                || CatalogError::TypeNotFound("e".into()),
                "42704",
            ),
        ];
        // relation の名前は内部キー（`#<id>.<name>`）を出さず、公開名だけにする（P2。共通の写像でも同じ）。
        for (_, map) in maps {
            for make in [
                (|| CatalogError::TableAlreadyExists("#7.t".into())) as fn() -> CatalogError,
                || CatalogError::TypeNotFound("#7.e".into()),
            ] {
                let shown = map(make()).to_string();
                assert!(!shown.contains("#7."), "{shown}");
            }
        }
        // 依存オブジェクトの名前は応答に出さない（固定文言）。
        for (_, map) in maps {
            let shown = map(CatalogError::DependentViewsExist("secret_dep_mv".into())).to_string();
            assert!(!shown.contains("secret_dep_mv"), "{shown}");
        }
        for (map_name, map) in maps {
            for (variant, make, code) in user_reachable {
                assert_eq!(map(make()).wire_code(), code, "{map_name}: {variant}");
            }
            // 内部の破損・不整合は詳細を出さない `XX000` のまま（fail-closed）。
            for make in [
                (|| CatalogError::CorruptSchema("x".into())) as fn() -> CatalogError,
                || CatalogError::RowNotFound(1),
                || CatalogError::IncompatibleRowKeyFormat,
                || CatalogError::TableGenerationCounterOverflow,
            ] {
                assert_eq!(map(make()).wire_code(), "XX000", "{map_name}");
            }
        }
    }

    /// Issue #3240: ビュー定義の拒否は原因別の固定文言へ写り、未知の detail は汎用文言へ丸める
    /// （内部キー・識別子を応答へ出さない）。未対応機能だけが `0A000`。
    #[test]
    fn view_definition_error_maps_known_causes_and_hides_unknown_detail() {
        use crate::catalog::{VIEW_JOIN_REFERENCES_VIEW_MESSAGE, VIEW_UNSUPPORTED_FEATURE_MESSAGE};
        let e = map_create_view_error(CatalogError::Invalid(
            VIEW_UNSUPPORTED_FEATURE_MESSAGE.to_string(),
        ));
        assert_eq!(e.wire_code(), "0A000");
        assert!(e.to_string().ends_with(VIEW_UNSUPPORTED_FEATURE_MESSAGE));
        let e = map_create_view_error(CatalogError::Invalid(
            VIEW_JOIN_REFERENCES_VIEW_MESSAGE.to_string(),
        ));
        assert_eq!(e.wire_code(), "42601");
        assert!(e.to_string().ends_with(VIEW_JOIN_REFERENCES_VIEW_MESSAGE));
        let e = map_create_view_error(CatalogError::Invalid("#1.secret".to_string()));
        assert_eq!(e.wire_code(), "42601");
        assert!(!e.to_string().contains("secret"));
        assert!(e.to_string().ends_with("invalid view definition"));
    }

    /// ADR D7（TABLE-27・Issue #1717）の回帰: 呼び出し元が「既存名」と判断して事前検査を省いた後に
    /// 名前が消えた競合を模す（対象名が存在しない状態で `IF NOT EXISTS` を直接実行する）。
    /// SCHEMA 配下のオブジェクトへ依存する public 表は、実作成へ進む前に必ず拒否される。
    #[test]
    fn create_if_not_exists_still_enforces_schema_dependency_when_name_vanished() {
        let path = crate::test_util::temp_db::unique_db_path("ddl-ine-d7-race");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let tokens = crate::sql::lexer::tokenize(
            "CREATE TABLE IF NOT EXISTS c (id BIGINT PRIMARY KEY, n BIGINT)",
        )
        .expect("tokenize");
        let mut validated =
            crate::sql::allowlist::validate_create_table_tokens(&tokens).expect("validate");
        // 名前解決器が作る SCHEMA 配下の内部キー（`#<id>.<name>`）への `DEFAULT nextval` 依存を与える。
        let col = validated.columns.last_mut().expect("column");
        col.default_expr = Some(crate::catalog::ColumnDefault::Sequence("#1.sq".to_string()));
        let err = execute_create_table(&storage, &validated, &SchemaLimits::default())
            .expect_err("D7 must reject");
        assert_eq!(err.wire_code(), "42501");
        assert!(!storage.relation_name_exists("c").expect("exists"));
    }

    /// `IF EXISTS` の対象不在 no-op は全体世代・テーブル単位世代・索引カタログ世代を
    /// 進めない（Issue #1614・TABLE-36 ポインタ）。対照として実在する索引の DROP は
    /// 索引カタログ世代を進める（検査が何も見ていない状態を防ぐ）。
    #[test]
    fn if_exists_noop_leaves_all_generations_untouched() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::sql::allowlist::{
            ValidatedDropIndex, ValidatedDropTable, ValidatedDropType, ValidatedDropView,
        };
        use redb::ReadableDatabase;

        let path = crate::test_util::temp_db::unique_db_path("ddl-drop-ie-gen");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "docs",
                vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
            ))
            .expect("create table");
        let snapshot = |st: &Storage| {
            let read = st.db().begin_read().expect("read txn");
            (
                st.current_generation().expect("generation"),
                st.table_generation("docs").expect("table generation"),
                crate::catalog::index_catalog_generation_in_txn(&read).expect("index generation"),
            )
        };
        let before = snapshot(&storage);

        let t = ValidatedDropTable {
            table_names: vec!["ghost".into()],
            if_exists: true,
            behavior: crate::catalog::DropBehavior::Restrict,
            public_qualified: Vec::new(),
        };
        assert!(execute_drop_table(&storage, &t).expect("table").skipped());
        let v = ValidatedDropView {
            name: "ghost".into(),
            if_exists: true,
            behavior: crate::catalog::DropBehavior::Restrict,
        };
        assert!(execute_drop_view(&storage, &v).expect("view").skipped());
        let i = ValidatedDropIndex {
            name: "ghost".into(),
            if_exists: true,
        };
        assert!(execute_drop_index(&storage, &i).expect("index").skipped());
        let y = ValidatedDropType {
            name: "ghost".into(),
            if_exists: true,
        };
        assert!(execute_drop_type(&storage, &y).expect("type").skipped());
        assert_eq!(
            snapshot(&storage),
            before,
            "no-op must not bump generations"
        );

        // IF EXISTS なしでは従来どおり不在エラー。
        let strict = ValidatedDropIndex {
            name: "ghost".into(),
            if_exists: false,
        };
        assert_eq!(
            execute_drop_index(&storage, &strict)
                .expect_err("missing")
                .wire_code(),
            "42704"
        );
        assert_eq!(snapshot(&storage), before);
    }

    /// 未登録の型名は解決前後（race を含む）とも `42704` に写す（Issue #2306）。
    #[test]
    fn missing_type_maps_to_42704() {
        let e = map_add_column_error(CatalogError::TypeNotFound("t".to_string()));
        assert_eq!(e.wire_code(), "42704");
        assert_eq!(e.to_string(), "type does not exist: t");
    }

    /// 型 DDL のエラー写像（Issue #1194）。
    #[test]
    fn type_ddl_error_mapping() {
        let code = |e: SqlSurfaceError| e.wire_code();
        assert_eq!(
            code(map_create_type_error(CatalogError::TypeAlreadyExists(
                "t".into()
            ))),
            "42710"
        );
        // 制約用 variant への退行を防ぐ（Issue #1405）。
        let dup = map_create_type_error(CatalogError::TypeAlreadyExists("t".into()));
        assert!(matches!(dup, SqlSurfaceError::DuplicateType { .. }));
        assert!(dup.to_string().starts_with("type already exists"));
        assert_eq!(
            code(map_create_type_error(CatalogError::Invalid("x".into()))),
            "42601"
        );
        assert_eq!(
            code(map_create_type_error(CatalogError::WriteLockTimeout)),
            "55P03"
        );
        assert_eq!(
            code(map_create_type_error(CatalogError::ViewLimitExceeded(
                "too many enum types".into()
            ))),
            "54000"
        );
        assert_eq!(
            code(map_drop_type_error(CatalogError::TypeNotFound("t".into()))),
            "42704"
        );
        assert_eq!(
            code(map_drop_type_error(
                CatalogError::DependentObjectsStillExist("t".into())
            )),
            "2BP01"
        );
        assert_eq!(
            code(map_drop_type_error(CatalogError::CorruptSchema("x".into()))),
            "XX000"
        );
    }

    /// 書き込みゲートの待機上限超過は `ALTER TABLE ADD COLUMN` でも `55P03`
    /// （SQL-31・TASK-221。他の DDL 入口と同じ契約。Issue #900）。
    #[test]
    fn add_column_write_lock_timeout_maps_to_lock_not_available() {
        let err = map_add_column_error(CatalogError::WriteLockTimeout);
        assert_eq!(err.wire_code(), "55P03");
    }

    /// 型名エイリアスと同綴りの ENUM 型が登録済みなら `42601` で拒否し、未登録なら通す
    /// （Issue #1528。判定は綴り非依存のため任意の ENUM 名で検証する）。
    #[test]
    fn alias_enum_collision_is_rejected_only_when_enum_exists() {
        let (storage, _guard) = tmp_storage("alias-enum-collision");
        assert!(reject_alias_enum_collision(&storage, "mood").is_ok());
        storage
            .create_enum_type("mood", vec!["a".to_string()])
            .expect("create enum");
        let e = reject_alias_enum_collision(&storage, "mood").expect_err("collision");
        assert_eq!(e.wire_code(), "42601");
    }

    /// テーブルとして存在しない名前は、ビューなら `42809`、どちらでもなければ
    /// `42P01`（`execute_alter_table_add_column` の事前確認・書き込み txn 内の
    /// 再確認〔競合でテーブルが消えた場合〕の双方が共有する判定。Issue #900）。
    #[test]
    fn undefined_table_or_view_distinguishes_view_and_missing() {
        let (storage, _guard) = tmp_storage("undefined-or-view");
        let validated = ValidatedCreateTable {
            if_not_exists: false,
            primary_key_name: None,
            alias_type_names: Vec::new(),
            array_len_defaulted: Vec::new(),
            serial_columns: Vec::new(),
            identity_columns: Vec::new(),
            generated_columns: Vec::new(),
            legacy_row_identity: false,
            public_qualified: false,
            table_name: "docs".to_string(),
            columns: vec![crate::catalog::ColumnDef::new(
                "body",
                crate::catalog::ColumnType::Text,
                true,
            )],
            primary_key: None,
            unique_constraints: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        };
        execute_create_table(&storage, &validated, &SchemaLimits::default()).expect("create table");
        storage
            .create_view("v_docs", "docs", "SELECT * FROM docs")
            .expect("create view");

        assert_eq!(
            undefined_table_or_view(&storage, "v_docs").wire_code(),
            "42809"
        );
        assert_eq!(
            undefined_table_or_view(&storage, "missing").wire_code(),
            "42P01"
        );
    }

    /// 列数上限超過は `54000`、列名重複は `42701` へ写像する（Issue #900）。
    #[test]
    fn add_column_error_mapping_distinguishes_limit_and_duplicate() {
        assert_eq!(
            map_add_column_error(CatalogError::TooManyColumns { count: 257 }).wire_code(),
            "54000"
        );
        assert_eq!(
            map_add_column_error(CatalogError::ColumnAlreadyExists("c".to_string())).wire_code(),
            "42701"
        );
    }

    /// `RENAME COLUMN` の写像（Issue #1619）: 衝突は `42701`、不在は `42703`、
    /// 内部列は `42703`（TABLE-38）、ロック競合は既存写像に従う。
    #[test]
    fn rename_column_error_mapping() {
        assert_eq!(
            map_rename_column_error(CatalogError::ColumnAlreadyExists("c".to_string())).wire_code(),
            "42701"
        );
        assert_eq!(
            map_rename_column_error(CatalogError::ColumnNotFound("c".to_string())).wire_code(),
            "42703"
        );
        assert_eq!(
            map_rename_column_error(CatalogError::ProtectedColumn("id".to_string())).wire_code(),
            "42703"
        );
    }

    /// 書き込みゲートの待機上限超過は `XX000` ではなく `55P03` へ写像する
    /// （SQL-31・TASK-221。DROP TABLE も他の書き込み入口と同じ契約）。
    #[test]
    fn drop_table_write_lock_timeout_maps_to_lock_not_available() {
        let err = map_drop_table_error(CatalogError::WriteLockTimeout);
        assert_eq!(err.wire_code(), "55P03");
    }

    /// `CREATE VIEW`／`DROP VIEW`（TABLE-18・SQL-23・TASK-205、Issue #909）も
    /// `CREATE TABLE`／`DROP TABLE` と同じ書き込み入口の契約を守り、書き込み
    /// ゲートの待機上限超過を `XX000`（内部エラー）へ丸めず `55P03` として
    /// 返すことを固定する（SQL-31・TASK-221 との base 取り込みマージ統合で
    /// 見落としやすい写像の一つ）。
    #[test]
    fn create_view_write_lock_timeout_maps_to_lock_not_available() {
        let err = map_create_view_error(CatalogError::WriteLockTimeout);
        assert_eq!(err.wire_code(), "55P03");
    }

    #[test]
    fn drop_view_write_lock_timeout_maps_to_lock_not_available() {
        let err = map_drop_view_error(CatalogError::WriteLockTimeout);
        assert_eq!(err.wire_code(), "55P03");
    }

    /// CASCADE の依存走査で中断（timeout・cancel）が起きたら `57014` にする（`XX000` へ丸めない）。
    #[test]
    fn drop_view_interrupted_maps_to_query_canceled() {
        let err = map_drop_view_error(CatalogError::Interrupted(
            crate::interrupt::InterruptReason::StatementTimeout,
        ));
        assert_eq!(err.wire_code(), "57014");
    }

    /// `CREATE INDEX`／`DROP INDEX`（TASK-206・INDEX-7、Issue #908）の
    /// `CatalogError` 写像（ERR-6。書き込みゲートの待機上限超過は他の DDL と
    /// 同じく `55P03`、索引件数上限は `54000`、未知の内部事象は `XX000`）。
    #[test]
    fn index_ddl_catalog_errors_map_to_err6_codes() {
        let cases: [(SqlSurfaceError, &str); 14] = [
            (
                map_create_index_error(CatalogError::IndexAlreadyExists("i".into())),
                "42P07",
            ),
            (
                map_create_index_error(CatalogError::TableNotFound("t".into())),
                "42P01",
            ),
            (
                map_create_index_error(CatalogError::WrongObjectKind("v".into())),
                "42809",
            ),
            (
                map_create_index_error(CatalogError::ColumnNotFound("c".into())),
                "42703",
            ),
            (
                map_create_index_error(CatalogError::IndexKindMismatch("k".into())),
                "0A000",
            ),
            (
                map_create_index_error(CatalogError::IndexLimitExceeded("n".into())),
                "54000",
            ),
            (
                map_create_index_error(CatalogError::WriteLockTimeout),
                "55P03",
            ),
            // 一意索引（Issue #1616・INDEX-9）。
            (
                map_create_index_error(CatalogError::UniqueConstraintViolation),
                "23505",
            ),
            (
                map_create_index_error(CatalogError::ConstraintAlreadyExists("c".into())),
                "42P07",
            ),
            (
                map_create_index_error(CatalogError::ConstraintLimitExceeded("n".into())),
                "54000",
            ),
            (
                map_drop_index_error(CatalogError::DependentObjectsStillExist("i".into())),
                "2BP01",
            ),
            (
                map_drop_index_error(CatalogError::IndexNotFound("i".into())),
                "42704",
            ),
            (
                map_drop_index_error(CatalogError::WrongObjectKind("t".into())),
                "42809",
            ),
            (
                map_drop_index_error(CatalogError::WriteLockTimeout),
                "55P03",
            ),
        ];
        for (err, code) in cases {
            assert_eq!(err.wire_code(), code, "{err:?}");
        }
        let internal = map_drop_index_error(CatalogError::CorruptSchema("x".into()));
        assert_eq!(internal.wire_code(), "XX000");
        assert_eq!(internal.client_message(), "internal error");
    }

    #[test]
    fn require_ddl_permission_rejects_default_session() {
        let session = SessionState::default();
        let err = require_ddl_permission(&session).expect_err("default session must be denied");
        assert!(matches!(err, SqlSurfaceError::InsufficientPrivilege));
        assert_eq!(err.wire_code(), "42501");
    }

    #[test]
    fn require_ddl_permission_accepts_after_allow_ddl() {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert!(require_ddl_permission(&session).is_ok());
    }

    #[test]
    fn insufficient_privilege_client_message_has_no_identifying_detail() {
        let msg = SqlSurfaceError::InsufficientPrivilege.client_message();
        assert_eq!(msg, "permission denied");
    }

    /// 一時 DB の払い出しは Issue #173 の共通ヘルパー（`crate::test_util::
    /// temp_db`）へ一本化する（重複実装を作らない）。
    fn tmp_storage(label: &str) -> (Storage, crate::test_util::temp_db::CleanupGuard) {
        let path = crate::test_util::temp_db::unique_db_path(label);
        let guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        (storage, guard)
    }

    #[test]
    fn execute_create_table_succeeds_for_new_table() {
        let (storage, _guard) = tmp_storage("succeeds");
        let validated = ValidatedCreateTable {
            if_not_exists: false,
            primary_key_name: None,
            alias_type_names: Vec::new(),
            array_len_defaulted: Vec::new(),
            serial_columns: Vec::new(),
            identity_columns: Vec::new(),
            generated_columns: Vec::new(),
            legacy_row_identity: false,
            public_qualified: false,
            table_name: "docs".to_string(),
            columns: vec![
                crate::catalog::ColumnDef::new(
                    "embedding",
                    crate::catalog::ColumnType::Vector(4),
                    false,
                ),
                crate::catalog::ColumnDef::new("body", crate::catalog::ColumnType::Text, true),
            ],
            primary_key: None,
            unique_constraints: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        };
        execute_create_table(&storage, &validated, &SchemaLimits::default())
            .expect("create table must succeed");
        let schema = storage.get_table_schema("docs").expect("schema must exist");
        assert_eq!(schema.columns.len(), 2);
    }

    /// `IF NOT EXISTS`（TABLE-36）の no-op は表・索引カタログの世代を変えない。
    #[test]
    fn if_not_exists_noop_leaves_generations_unchanged() {
        let (storage, _guard) = tmp_storage("if-not-exists-gen");
        let mut validated = ValidatedCreateTable {
            if_not_exists: true,
            primary_key_name: None,
            alias_type_names: Vec::new(),
            array_len_defaulted: Vec::new(),
            serial_columns: Vec::new(),
            identity_columns: Vec::new(),
            generated_columns: Vec::new(),
            legacy_row_identity: false,
            public_qualified: false,
            table_name: "docs".to_string(),
            columns: vec![crate::catalog::ColumnDef::new(
                "body",
                crate::catalog::ColumnType::Text,
                true,
            )],
            primary_key: None,
            unique_constraints: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        };
        execute_create_table(&storage, &validated, &SchemaLimits::default()).expect("create");
        let index = ValidatedCreateIndex {
            name: "i".to_string(),
            if_not_exists: true,
            table: "docs".to_string(),
            method: crate::sql::allowlist::IndexMethod::Btree,
            columns: vec!["body".to_string()],
            expressions: vec![None],
            collations: vec![None],
            unique: false,
            predicate: None,
            pending_user_function: None,
            hnsw_options: None,
            hnsw_family: None,
            restored_arith: None,
        };
        execute_create_index(
            &storage,
            &PolicyContext::new("t").expect("ctx"),
            &index,
            Default::default(),
        )
        .expect("create index");
        let snapshot = |storage: &Storage| {
            use redb::ReadableDatabase;
            let read = storage.db().begin_read().expect("read");
            (
                crate::catalog::table_generation_in_txn(&read, "docs").expect("table gen"),
                crate::catalog::index_catalog_generation_in_txn(&read).expect("index gen"),
            )
        };
        let before = snapshot(&storage);
        execute_create_table(&storage, &validated, &SchemaLimits::default()).expect("noop table");
        validated.table_name = "i".to_string();
        execute_create_table(&storage, &validated, &SchemaLimits::default()).expect("noop name");
        execute_create_index(
            &storage,
            &PolicyContext::new("t").expect("ctx"),
            &index,
            Default::default(),
        )
        .expect("noop index");
        assert_eq!(before, snapshot(&storage));
    }

    #[test]
    fn execute_create_table_rejects_duplicate_name() {
        let (storage, _guard) = tmp_storage("duplicate-name");
        let validated = ValidatedCreateTable {
            if_not_exists: false,
            primary_key_name: None,
            alias_type_names: Vec::new(),
            array_len_defaulted: Vec::new(),
            serial_columns: Vec::new(),
            identity_columns: Vec::new(),
            generated_columns: Vec::new(),
            legacy_row_identity: false,
            public_qualified: false,
            table_name: "docs".to_string(),
            columns: vec![crate::catalog::ColumnDef::new(
                "body",
                crate::catalog::ColumnType::Text,
                true,
            )],
            primary_key: None,
            unique_constraints: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        };
        execute_create_table(&storage, &validated, &SchemaLimits::default())
            .expect("first create must succeed");
        let err = execute_create_table(&storage, &validated, &SchemaLimits::default())
            .expect_err("second create with same name must fail");
        assert!(matches!(err, SqlSurfaceError::DuplicateTable { .. }));
        assert_eq!(err.wire_code(), "42P07");
    }

    #[test]
    fn execute_create_table_rejects_two_vector_columns() {
        let (storage, _guard) = tmp_storage("two-vector");
        let validated = ValidatedCreateTable {
            if_not_exists: false,
            primary_key_name: None,
            alias_type_names: Vec::new(),
            array_len_defaulted: Vec::new(),
            serial_columns: Vec::new(),
            identity_columns: Vec::new(),
            generated_columns: Vec::new(),
            legacy_row_identity: false,
            public_qualified: false,
            table_name: "docs".to_string(),
            columns: vec![
                crate::catalog::ColumnDef::new("a", crate::catalog::ColumnType::Vector(4), false),
                crate::catalog::ColumnDef::new("b", crate::catalog::ColumnType::Vector(4), false),
            ],
            primary_key: None,
            unique_constraints: Vec::new(),
            checks: Vec::new(),
            foreign_keys: Vec::new(),
        };
        let err = execute_create_table(&storage, &validated, &SchemaLimits::default())
            .expect_err("two VECTOR columns must be rejected");
        assert_eq!(err.wire_code(), "42601");
    }

    /// Issue #1195: 制約名衝突は UNIQUE・DROP 経路で `42P07`、CHECK・FK 経路で
    /// `42710`。他の variant は両写像で同一。
    #[test]
    fn constraint_name_collision_maps_by_constraint_kind() {
        let dup = || CatalogError::ConstraintAlreadyExists("c".to_string());
        assert_eq!(map_alter_constraint_error(dup()).wire_code(), "42P07");
        let err = map_add_check_or_foreign_key_error(dup());
        assert!(matches!(err, SqlSurfaceError::DuplicateObject { .. }));
        assert_eq!(err.wire_code(), "42710");
        let others = || {
            vec![
                CatalogError::TableNotFound("t".to_string()),
                CatalogError::ConstraintNotFound("c".to_string()),
                CatalogError::ConstraintLimitExceeded("limit".to_string()),
            ]
        };
        for (a, b) in others().into_iter().zip(others()) {
            assert_eq!(
                map_alter_constraint_error(a).wire_code(),
                map_add_check_or_foreign_key_error(b).wire_code()
            );
        }
    }

    /// `ADD COLUMN IF NOT EXISTS` の skip と複数アクションの全 no-op は世代を進めず、途中失敗は
    /// カタログも世代も変えない。成功時だけ世代が 1 だけ進む（TABLE-36・TABLE-39 (5)、
    /// Issue #1633）。
    #[test]
    fn alter_table_if_not_exists_and_multi_action_generation_contract() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::sql::allowlist::validate_alter_table;

        let path = crate::test_util::temp_db::unique_db_path("ddl-alter-multi-gen");
        let _guard = crate::test_util::temp_db::CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        storage
            .create_table(&TableSchema::new(
                "docs",
                vec![ColumnDef::new("a", ColumnType::Text, true)],
            ))
            .expect("create table");
        let limits = SchemaLimits::default();
        let run = |sql: &str| {
            let v = validate_alter_table(sql).expect("valid shape");
            execute_alter_table(&storage, "t", &v, &limits, &|_| Ok(()))
        };
        let generation = || storage.table_generation("docs").expect("generation");
        let schema = || storage.get_table_schema("docs").expect("schema");

        // 既存列への IF NOT EXISTS は skip（世代・スキーマ不変）。
        let (g0, s0) = (generation(), schema());
        let out = run("ALTER TABLE docs ADD COLUMN IF NOT EXISTS a TEXT").expect("skip");
        assert_eq!(
            out.action,
            AlterTableAction::AddColumnSkipped {
                column_name: "a".to_string()
            }
        );
        assert_eq!(generation(), g0);
        assert_eq!(schema(), s0);

        // 全アクションが no-op（skip と冪等な DROP DEFAULT）なら commit しない。
        run("ALTER TABLE docs ADD COLUMN IF NOT EXISTS a TEXT, ALTER COLUMN a DROP DEFAULT")
            .expect("all no-op");
        assert_eq!(generation(), g0);

        // 途中失敗（3 個目が存在しない列）は何も適用せず世代も進めない。
        let err = run("ALTER TABLE docs ADD COLUMN b TEXT, ADD COLUMN c INTEGER, DROP COLUMN zz")
            .expect_err("must fail");
        assert_eq!(err.wire_code(), "42703");
        assert_eq!(generation(), g0);
        assert_eq!(schema(), s0);

        // 成功は世代を 1 だけ進める（複数アクションでも bump は 1 回）。
        run("ALTER TABLE docs ADD COLUMN b TEXT, ADD COLUMN c INTEGER DEFAULT 1")
            .expect("multi success");
        assert_eq!(generation(), g0 + 1);
        assert_eq!(schema().columns.len(), 3);

        // 型変更を含む文も世代は 1 だけ進み、途中失敗（型変更の後の DROP 失敗）は何も変えない（Issue #4370）。
        let (g1, s1) = (generation(), schema());
        run("ALTER TABLE docs ALTER COLUMN c TYPE BIGINT, DROP COLUMN zz").expect_err("must fail");
        assert_eq!((generation(), schema()), (g1, s1));
        run("ALTER TABLE docs ALTER COLUMN c TYPE BIGINT, ADD COLUMN d TEXT").expect("type + add");
        assert_eq!(generation(), g1 + 1);
        assert_eq!(schema().columns.len(), 4);
    }

    /// 複数アクション内の型変更は DROP の後・ADD の前に適用し、対象列への DROP DEFAULT・DROP NOT NULL だけを
    /// DROP pass へ前倒しする（Issue #4370）。
    #[test]
    fn multi_action_type_pass_order() {
        use crate::sql::allowlist::validate_alter_table;
        let sql = "ALTER TABLE t ADD COLUMN x INT, ALTER COLUMN a SET DEFAULT 1, ALTER COLUMN a TYPE BIGINT, ALTER COLUMN a DROP DEFAULT, ALTER COLUMN b DROP DEFAULT, ALTER COLUMN a DROP NOT NULL, DROP COLUMN z";
        let ValidatedAlterTable::Multiple(m) = validate_alter_table(sql).expect("valid") else {
            panic!("multiple");
        };
        let passes: Vec<u8> = m
            .actions
            .iter()
            .map(|a| alter_action_pass(a, &["a"]))
            .collect();
        assert_eq!(
            passes,
            [
                ALTER_PASS_ADD,
                ALTER_PASS_ATTRIBUTES,
                ALTER_PASS_TYPE,
                0,
                ALTER_PASS_ATTRIBUTES,
                0,
                0
            ]
        );
    }

    /// ADD COLUMN の依存ビュー検査の上限超過（Issue #3642）は、他のビュー DDL と同じ `54000` になる。
    #[test]
    fn add_column_view_limit_exceeded_maps_to_54000() {
        let e = map_add_column_error(CatalogError::ViewLimitExceeded("limit".into()));
        assert_eq!(e.wire_code(), "54000", "{e:?}");
    }
}
