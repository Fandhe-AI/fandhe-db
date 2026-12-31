//! 明示・暗黙トランザクション内の表・索引の DDL（`CREATE TABLE`・`DROP TABLE`・`ALTER TABLE` の一部・
//! `CREATE INDEX`・`DROP INDEX`）の実行入口と、DDL を積んだ後の文の許可リスト（SQL-80。設計記録:
//! `docs/design/explicit-transaction.md`「明示トランザクション内の DDL の方式」）。
//!
//! VIEW・SEQUENCE・SCHEMA・ENUM 型の DDL は `core/txn_ddl_objects.rs`、`CREATE MATERIALIZED VIEW` は
//! `core/txn_matview_ddl.rs`、`CREATE TABLE ... AS` は `core/txn_ctas.rs` が本体を担う（`REFRESH`・`DROP` は Tx 内では受理しない）。
//!
//! `core.rs` の `execute_in_active_txn_inner` が [`EngineCore::execute_table_ddl_in_txn`] を呼ぶ。本体は autocommit と
//! 同じ `sql::ddl` の `*_in_txn`（共有 write txn を受け取る）で、第 2 の DDL 実行器は作らない。commit は Tx の COMMIT が
//! 1 回だけ行い、メモリ上の状態は `SessionTransaction::mark_ddl_done` が積んだ commit 後フックだけが変える。
//!
//! 判定順（権限の無い主体へ対象の有無を返さない）: DDL 権限（`42501`）→ 作成先の検査 → 未対応の形の拒否
//! （`0A000`。writer を取る前・カタログを読む前）→ writer の取得（`55P03`・`40001`）→ SCHEMA 配下の作成先の再判定
//! （write txn 上の生存確認・USAGE・CREATE）→ DDL 本体。本体が失敗した Tx は `Failed` になり COMMIT できない。
//!
//! DDL を積んだ後に同じ Tx で実行できる文は、結線を済ませた最小の種類だけ（[`check_post_ddl_statement`]。
//! `EXPLAIN` 系・`COPY` は write txn を読み取り源にした形のみ）。確定済みカタログと write txn 上の内容が
//! 食い違う経路を作らないため、それ以外は `0A000` で拒否する（fail-closed）。既存行を走査する DDL は、Tx の
//! 持続時間上限（`SessionTransaction::duration_deadline`）を走査ループが見て打ち切る（超過は `Failed` と `54000`）。
//! 拡張クエリで照合の根拠を持たない文（版が食い違う portal 等）は [`check_extended_execute_after_ddl`] が拒否する。

use super::{EngineCore, ParsedSql};
use crate::policy::PolicyContext;
use crate::sql::allowlist::{BufferedOrigin, SqlSurfaceError, Statement};
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::{require_ddl, DdlStatementKind, Principal};
use crate::sql::transaction::{
    GuardedKind, GuardedMarks, GuardedWiring, SessionTransaction, ACL_CATALOG_KINDS,
};
use crate::sql::SqlOutcome;

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "internal error".to_string(),
    }
}

/// 内部キー（`#<id>.<name>`）で表す SCHEMA 配下の関係か。`CREATE TABLE`（Issue #3607）・索引 DDL（Issue #3725）以外の
/// SCHEMA 配下の DDL（`DROP TABLE`・`ALTER`）は、後続の文の `search_path` の解決が確定済みカタログを読むため
/// DDL 後に別の表へ解決されうる。結線（#3533）までは `0A000`。
fn is_schema_key(name: &str) -> bool {
    name.starts_with('#')
}

/// 本体が write txn だけを読む、権限・ポリシー・ロール・トリガ・関数削除の DDL か（SQL-80・Issue #3316）。
/// `CREATE [OR REPLACE] FUNCTION` は関数本体の束縛が確定済みカタログを読むため含めない。
fn is_security_ddl(parsed: &ParsedSql) -> bool {
    matches!(
        parsed,
        ParsedSql::DropFunction(_)
            | ParsedSql::CreatePolicy(_)
            | ParsedSql::AlterPolicy(_)
            | ParsedSql::DropPolicy(_)
            | ParsedSql::GrantRevoke(_)
            | ParsedSql::AlterDefaultPrivileges(_)
            | ParsedSql::AlterOwner(_)
            | ParsedSql::CreateRole(_)
            | ParsedSql::DropRole(_)
            | ParsedSql::AlterRole(_)
            | ParsedSql::CreateTrigger(_)
            | ParsedSql::DropTrigger(_)
    )
}

/// セッション変数だけを変える・読む文か（DDL 後でも読み取り源に影響しない）。
fn is_session_variable_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::SetSearchMode { .. }
            | Statement::SetTimeZone { .. }
            | Statement::ShowTimeZone
            | Statement::SetSearchPath { .. }
            | Statement::ShowSearchPath
            | Statement::SetRowSecurity { .. }
            | Statement::ShowRowSecurity
            | Statement::ShowRestoreGeneration
            | Statement::SetStatementTimeout { .. }
            | Statement::ShowStatementTimeout
            | Statement::SetHnswEfSearch { .. }
            | Statement::ShowHnswEfSearch
            | Statement::SetHnswScanSetting { .. }
            | Statement::ShowSetting(_)
            | Statement::SetSetting { .. }
            | Statement::ShowHnswScanSetting(_)
            | Statement::ResetAll
            | Statement::DeallocateAll
    ) || matches!(stmt, Statement::ConstSelect(v)
        if crate::sql::session_settings::set_config_form(v).is_some()
            || crate::sql::advisory_lock_fn::form(v).is_some())
}

fn after_guarded_ddl_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet",
    )
}

fn schema_scoped_ddl_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "DDL on relations inside a schema is not supported inside a transaction block yet",
    )
}

/// SCHEMA 配下の関係の名前が消えた・変わった Tx（`schema_relation_names_changed`）で、照合の根拠が無い文
/// （DDL の前に Bind した portal 等）の受理判定。Parse 時の解決が古く別の関係を指しうるため、Tx 制御・
/// セッション変数の `SET`/`SHOW` だけを通す（文言は固定。名前・存在・件数を含めない）。
fn check_stale_after_schema_names_changed(parsed: &ParsedSql) -> Result<(), SqlSurfaceError> {
    let allowed = match parsed {
        ParsedSql::Transaction(_) | ParsedSql::SetTransaction(_) | ParsedSql::SetConstraints(_) => {
            true
        }
        ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after changing relation names inside a schema in a transaction block yet",
        ))
    }
}

/// [`EngineCore::recheck_schema_target_in_write_txn`] への要求（Issue #3725）。呼び出し元の DDL 種別ごとに、必要な
/// SCHEMA の権限と、SCHEMA 不在の SQLSTATE への写像を渡す。
pub(super) struct SchemaTargetRecheck {
    /// USAGE に加えて CREATE を要求するか（作成系の表・型は真。索引 DDL は USAGE のみで偽）。
    pub(super) require_create: bool,
    /// SCHEMA の不在（`ensure_key_schema_alive_in_txn` の失敗）を、autocommit の本体と同じ SQLSTATE へ写す関数。
    pub(super) missing: fn(crate::catalog::CatalogError) -> SqlSurfaceError,
}

/// txn の `DROP INDEX`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #3725）。
///
/// SCHEMA の不在（`TableNotFound`）だけを `UndefinedObject` にし、呼び出し元が `IF EXISTS` の no-op 成功か `42704` に
/// 振り分ける。カタログの読み取り・ストレージの失敗やキャンセルは不在扱いにせず、既存の
/// [`crate::sql::ddl::map_drop_index_error`] のエラー契約（内部エラー・キャンセル等）のまま伝播する（fail-closed）。
fn map_drop_index_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_index_error(other),
    }
}

/// txn の `DROP TABLE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #3746）。
///
/// SCHEMA の不在（`TableNotFound`）だけを `UndefinedObject` で「不在」として返し、呼び出し元は USAGE を判定せずに本体へ渡す
/// （整合したカタログでは消えた SCHEMA の表も消えているため、本体の解決が autocommit と同じ `42P01`／`IF EXISTS` の
/// skip を返す）。中断は `57014`、それ以外は [`crate::sql::ddl::map_drop_table_error`] の契約のまま伝播する（fail-closed）。
fn map_drop_table_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_table_error(other),
    }
}

/// 権限・ポリシー・トリガ・行セキュリティの DDL（SCHEMA 配下）の SCHEMA 生存確認の失敗を写す（Issue #4028）。
///
/// SCHEMA の不在（`TableNotFound`）だけを `UndefinedObject` の番兵にし、呼び出し元が USAGE を判定せずに本体へ渡す。
/// 中断は `57014`、それ以外は内部エラー（fail-closed）。
fn map_security_ddl_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        _ => internal(),
    }
}

/// txn の `DROP VIEW`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #4020）。
///
/// SCHEMA の不在（`TableNotFound`）だけを `UndefinedObject` の番兵にし、呼び出し元が USAGE を判定せずに本体へ渡す
/// （本体の解決が autocommit と同じ `42P01`／`IF EXISTS` の skip を返す）。中断は `57014`、それ以外は
/// [`crate::sql::ddl::map_drop_view_error`] の契約のまま伝播する（fail-closed）。
fn map_drop_view_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_view_error(other),
    }
}

/// txn の `DROP MATERIALIZED VIEW`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #3703）。
/// [`map_drop_view_schema_recheck_error`] と同じ形（不在は番兵、中断は `57014`、他は matview の写像）。
fn map_drop_matview_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_matview_error(other),
    }
}

/// txn の `DROP SEQUENCE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #4021）。
/// 不在は番兵（本体が `42P01`）、中断は `57014`、他は [`crate::sql::ddl::map_sequence_error`]（fail-closed）。
fn map_drop_sequence_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_sequence_error(other, "DROP SEQUENCE failed"),
    }
}

/// txn の `DROP TYPE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #4023）。
/// 不在は番兵（本体が `42704`・`IF EXISTS` なら skip）、中断は `57014`、他は [`crate::sql::ddl::map_drop_type_error`]。
fn map_drop_type_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_type_error(other),
    }
}

/// txn の `ALTER SEQUENCE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #4022）。
/// 不在は番兵（本体が `42P01`）、中断は `57014`、他は [`crate::sql::ddl::map_sequence_error`]（fail-closed）。
fn map_alter_sequence_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_sequence_error(other, "ALTER SEQUENCE failed"),
    }
}

/// txn の `CREATE SEQUENCE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #4021）。
/// 本体と同じ契約（不在は `42P01`・中断は `57014`）。
fn map_create_sequence_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    crate::sql::ddl::map_sequence_error(e, "CREATE SEQUENCE failed")
}

/// txn の `CREATE VIEW` の本文が読む別 SCHEMA の生存確認の失敗を SQLSTATE へ写す（Issue #4020）。
/// 不在は番兵（本体の参照先検証が `42P01` を返す）、中断は `57014`、他は [`crate::sql::ddl::map_create_view_error`]。
fn map_view_body_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_create_view_error(other),
    }
}

/// `DROP TABLE` の対象のうち SCHEMA 配下のキーの、異なる `schema_id` と代表キー（記述順。Issue #3746）。
fn drop_target_schema_keys(table_names: &[String]) -> Vec<(u64, &str)> {
    use crate::catalog::namespace::RelationKey;
    let mut out: Vec<(u64, &str)> = Vec::new();
    for n in table_names {
        if !is_schema_key(n) {
            continue;
        }
        if let Ok(RelationKey::InSchema { schema_id, .. }) = RelationKey::parse(n) {
            if !out.iter().any(|(id, _)| *id == schema_id) {
                out.push((schema_id, n.as_str()));
            }
        }
    }
    out
}

/// txn の `ALTER TABLE`（SCHEMA 配下）の SCHEMA 生存確認の失敗を SQLSTATE へ写す（Issue #3747）。
///
/// SCHEMA の不在（`TableNotFound`）だけを `UndefinedObject` の番兵にし、呼び出し元が不変条件を確かめたうえで本体へ
/// 渡す（本体の解決が autocommit と同じ `42P01` 等を返す）。中断は `57014`、それ以外は
/// [`crate::sql::ddl::map_drop_alter_column_error`] の契約のまま伝播する（fail-closed）。
fn map_alter_table_schema_recheck_error(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::UndefinedObject {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_alter_column_error(other),
    }
}

/// `SET SCHEMA` の移動先 SCHEMA の生存確認の失敗を SQLSTATE へ写す（Issue #4026）。不在は `3F000`
/// （名前は呼び出し元が利用者の書いた移動先名へ差し替える）、中断は `57014`、それ以外は fail-closed。
fn map_set_schema_target_missing(e: crate::catalog::CatalogError) -> SqlSurfaceError {
    match e {
        crate::catalog::CatalogError::TableNotFound(_) => SqlSurfaceError::InvalidSchemaName {
            name: String::new(),
        },
        crate::catalog::CatalogError::Interrupted(reason) => {
            SqlSurfaceError::QueryCanceled { reason }
        }
        other => crate::sql::ddl::map_drop_alter_column_error(other),
    }
}

/// SCHEMA 配下の表への `ALTER TABLE` のうち Tx 内で受理する形か（Issue #3747。SQL-80・TABLE-27 のポインタ）。
///
/// 正の許可リストで、列単位のアクション（`DROP EXPRESSION`・ENUM 型の列の追加を含む。SERIAL・IDENTITY は Issue #4027）・
/// 単独の制約の追加・単独の `RENAME COLUMN`・`ALTER COLUMN TYPE`（ENUM 型名を含む）・単独の `RENAME TO`・
/// `DROP CONSTRAINT` だけを受理する。`SET SCHEMA` は専用の入口が先に受理するためここでは到達しない。
/// 複数アクションの子には `ALTER COLUMN TYPE` を含めない（`0A000`。受け皿 #3533）。
/// `alter_table_in_txn_target` の `Some` を流用しない。
fn schema_alter_shape_allowed(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> bool {
    use crate::sql::allowlist::ValidatedAlterTable as A;
    fn column_action(a: &A) -> bool {
        matches!(
            a,
            A::AddColumn(_)
                | A::DropColumn(_)
                | A::AlterColumnSetNotNull(_)
                | A::AlterColumnDropNotNull(_)
                | A::AlterColumnSetDefault(_)
                | A::AlterColumnDropDefault(_)
                | A::AlterColumnDropExpression(_)
        )
    }
    match stmt {
        A::Multiple(m) => m.actions.iter().all(column_action),
        A::AddUnique(_) | A::AddPrimaryKey(_) | A::AddCheck(_) | A::AddForeignKey(_) => true,
        A::RenameColumn(_) | A::RenameTable(_) | A::DropConstraint(_) | A::SetSchema(_) => true,
        A::AlterColumnType(_) => true,
        other => column_action(other),
    }
}

/// `ALTER TABLE` が参照する SCHEMA 配下の依存先（外部キーの参照先・`DEFAULT nextval` の SEQUENCE・ENUM 型）のキーのうち、
/// 異なる `schema_id` ごとの代表キー（記述順。Issue #3747）。
fn alter_dependency_schema_keys(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> Vec<String> {
    use crate::sql::allowlist::{InsertLiteral, ValidatedAlterTable as A};
    fn collect<'a>(a: &'a A, out: &mut Vec<&'a str>) {
        let seq = |d: &'a Option<InsertLiteral>, out: &mut Vec<&'a str>| {
            if let Some(InsertLiteral::SequenceCall { name, .. }) = d {
                out.push(name.as_str());
            }
        };
        // ENUM 型名（配列の要素を含む）。型の SCHEMA の生存・USAGE も write txn で判定し直す。
        fn enum_name(ty: &crate::sql::ddl_column_type::SqlColumnTypeName) -> Option<&str> {
            use crate::sql::ddl_column_type::SqlColumnTypeName as T;
            match ty {
                T::Enum(n) => Some(n.as_str()),
                T::Array { elem, .. } => enum_name(elem),
                _ => None,
            }
        }
        match a {
            A::Multiple(m) => m.actions.iter().for_each(|c| collect(c, out)),
            A::AddColumn(c) => {
                seq(&c.default, out);
                out.extend(enum_name(&c.column_type));
            }
            A::AlterColumnType(c) => out.extend(enum_name(&c.column_type)),
            A::AlterColumnSetDefault(c) => seq(&c.default, out),
            A::AddForeignKey(c) => out.push(c.foreign_key.parent_table()),
            _ => {}
        }
    }
    let mut names: Vec<&str> = Vec::new();
    collect(stmt, &mut names);
    let owned: Vec<String> = names
        .into_iter()
        .filter(|n| is_schema_key(n))
        .map(str::to_string)
        .collect();
    drop_target_schema_keys(&owned)
        .into_iter()
        .map(|(_, k)| k.to_string())
        .collect()
}

/// DDL を積んだ Tx で受理する `EXPLAIN` の形か（Issue #3550。SQL-75・SQL-80 のポインタ。受け皿は #3533）。
///
/// 「`EXPLAIN X` は X 自体が DDL 後に受理される場合に限って受理する」を原則に、実行本体が write txn を読み取り源に
/// 結線済みの形（`EngineCore::execute_explain_in_writer`・`run_insert_explain`・`run_explain_dml` の `Writer` 経路）だけを
/// 列挙する。呼び出し元（[`check_post_ddl_statement`]）が `!removed` を別に要求し、SCHEMA の DDL を積んだ Tx は `schema_added` のみの形だけを許可ゲート（Issue #4035）が通す。結線していない形は
/// `false`（`0A000`。fail-closed）:
/// - 結合 DML・`MERGE` の元・対象がビューまたは部分クエリの形は、本体と同じ述語（[`post_ddl_explain_dml_allowed`]）で受理する
/// - JOIN・集合演算・CTE を入力にする形のビュー（受け皿は #3533・#4333）
///
/// 具体化経路・再帰 CTE（本文が `Scan`・`Aggregate`・`RecursiveCte` の具体化 CTE）と、CTE・派生表を入力にする JOIN は
/// Issue #3776 で受理する（[`post_ddl_materialized_cte_allowed`]。素の `SELECT` と判定を共有する）。結果列の導出・走査分類は
/// 共有 write txn から行う。
///
/// `EXPLAIN INSERT ... SELECT` は、内側が本体と同じ判定（[`post_ddl_read_allowed`]）を通り、かつ `EXPLAIN SELECT` 側の
/// 判定も通る形だけ受理する（Issue #3722。2 つの積なので本体より広がらない。内側の形は #3695 で
/// [`post_ddl_insert_select_inner_allowed`] に広げた）。
///
/// `EXPLAIN ANALYZE` は対象を実際に実行するため、DDL 後の素の `SELECT` が拒否される形（`USING PLAN` を伴う検索）は
/// 同じ判定で拒否する（未結線の検索本体を write txn 上で走らせて拒否ゲートを迂回させない。fail-closed）。`USING PLAN` を伴う `EXPLAIN ANALYZE` は
/// DDL の有無によらず構文の段で `0A000` になる（`explain-search-engine-exposure.md` の #2054 節）ため、この腕は多重防御。
/// `dropped` の Tx も同じ `Writer` 経路で受理する（Issue #3721。消えた表・ビューは解析段の重ね見と write txn の読み取りで
/// `42P01` になる。`EXPLAIN ANALYZE` の内側の DML は実行経路が許可リスト・トリガ判定を再適用する）。
/// `EXPLAIN`（ANALYZE なし）は計画と世代照合だけで完結するため `USING PLAN` を伴う形も受理する。
fn explain_allowed_after_ddl(session: &SessionState, parsed: &ParsedSql) -> bool {
    explain_allowed_after_ddl_inner(session, parsed, false)
}

fn explain_target_allowed(t: &crate::sql::allowlist::ExplainTarget, analyze: bool) -> bool {
    use crate::sql::allowlist::{CteExplainMain, ExplainTarget};
    match t {
        ExplainTarget::Search(v) => !analyze || v.using_plan().is_none(),
        ExplainTarget::Aggregate(_)
        | ExplainTarget::Scan(_)
        | ExplainTarget::Join(_)
        | ExplainTarget::SetOperation(_) => true,
        ExplainTarget::Cte(v) => match &v.main {
            CteExplainMain::Buffered(view) => post_ddl_materialized_cte_allowed(view),
            _ => true,
        },
    }
}

/// DDL を積んだ Tx で、具体化経路・再帰 CTE（`BufferedView` の origin が `MaterializedCte`）を write txn 上で
/// 導出・評価してよい形か（Issue #3776。SQL-75・SQL-80・SQL-35 のポインタ）。最上位の素の `SELECT`
/// （[`post_ddl_top_level_read_allowed`]）と `EXPLAIN [ANALYZE]`（[`explain_target_allowed`]）が共有する唯一の述語で、
/// 「`EXPLAIN X` は X が受理される場合に限る」を保つため 2 か所に別の判定を持たない。本文が `Scan`・`Aggregate`・
/// `RecursiveCte` の具体化 CTE だけを `true` にし、ビュー・matview・集計窓関数・集合返却関数の `BufferedView` は
/// `false`（受け皿は #3533 ほか。fail-closed）。`EXPLAIN (VERBOSE)` も [`post_ddl_explain_verbose_target_allowed`] 経由で共有する（#4044）。
fn post_ddl_materialized_cte_allowed(view: &crate::sql::allowlist::ValidatedBufferedView) -> bool {
    matches!(view.origin, BufferedOrigin::MaterializedCte)
        && matches!(
            view.body.as_ref(),
            Statement::Scan(_) | Statement::Aggregate(_) | Statement::RecursiveCte(_)
        )
}

/// 集合返却関数・JOIN の窓を持つ派生表を外側が読む文か。本文が最上位の読み取りと同じ判定を通る形だけ
/// 受理する。`EXPLAIN` はこの形を解析の段で拒否するため、素の `SELECT` だけが使う。
fn post_ddl_expanded_derived_allowed(
    session: &SessionState,
    view: &crate::sql::allowlist::ValidatedBufferedView,
) -> bool {
    matches!(view.origin, BufferedOrigin::MaterializedCte)
        && matches!(view.body.as_ref(), Statement::BufferedView(inner)
            if matches!(inner.origin, BufferedOrigin::SelectSrf | BufferedOrigin::JoinWindow)
                && post_ddl_read_allowed(session, inner.body.as_ref()))
}

/// DDL を積んだ Tx での `EXPLAIN (VERBOSE)` の SELECT 系対象を受理してよい形か（Issue #4044。SQL-80・SQL-76 のポインタ）。
/// 入口（[`explain_allowed_after_ddl_inner`]）と `verbose_lines` の多重防御が共有する唯一の述語。素の `EXPLAIN` と同じ判定
/// （[`explain_target_allowed`]。具体化経路・再帰 CTE・CTE／派生表を入力にする JOIN・`USING PLAN` 検索を含む）と同値。
/// `USING PLAN` 検索の `output:` は `verbose_lines` が共有 write txn のスキーマから導く（Issue #4045）。
pub(super) fn post_ddl_explain_verbose_target_allowed(
    t: &crate::sql::allowlist::ExplainTarget,
) -> bool {
    explain_target_allowed(t, false)
}

/// DDL を積んだ Tx での `EXPLAIN` 対象の DML を受理してよい形か（SQL-80・SQL-76 のポインタ）。
/// 素の `EXPLAIN`・`EXPLAIN ANALYZE`・`EXPLAIN (VERBOSE)` と `verbose_lines` の多重防御が共有する唯一の述語。
/// 結合形・`MERGE` は本体と同じ述語（[`dml_sources_wired`]・[`joined_dml_shape_allowed`]）に寄せ、
/// 「`EXPLAIN X` は X が受理される場合に限る」を保つ。ビュー元・ビュー対象の最終判定は束縛が持つ。
pub(super) fn post_ddl_explain_dml_allowed(
    session: &SessionState,
    d: &crate::sql::explain_dml::ExplainDml,
) -> bool {
    use crate::sql::explain_dml::ExplainDml;
    match d {
        ExplainDml::Update(_) | ExplainDml::Delete(_) => true,
        ExplainDml::UpdateFrom(v) => dml_sources_wired(&v.sources),
        ExplainDml::DeleteUsing(v) => dml_sources_wired(&v.sources),
        ExplainDml::Merge(v) => merge_source_wired(session, &v.source),
    }
}

/// `MERGE` の元が DDL 済みの Tx で受理する形（表名、または本体と同じ判定を通る部分クエリ）か。
fn merge_source_wired(session: &SessionState, source: &crate::sql::allowlist::MergeSource) -> bool {
    match source {
        crate::sql::allowlist::MergeSource::Table(_) => true,
        crate::sql::allowlist::MergeSource::Subquery { query, .. } => {
            post_ddl_read_allowed(session, query)
        }
    }
}

fn explain_allowed_after_ddl_inner(
    session: &SessionState,
    parsed: &ParsedSql,
    analyze: bool,
) -> bool {
    use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
    use crate::sql::insert_explain::ExplainInsertTarget;
    let target_ok = |t: &crate::sql::allowlist::ExplainTarget| explain_target_allowed(t, analyze);
    let dml_ok = |d: &crate::sql::explain_dml::ExplainDml| post_ddl_explain_dml_allowed(session, d);
    // Issue #3722: `INSERT ... SELECT` は内側 SELECT が本体と同じ許可判定を通る形だけ受理する。
    let insert_ok = |t: &ExplainInsertTarget, analyze: bool| match t {
        ExplainInsertTarget::Values(_) => true,
        ExplainInsertTarget::Select { insert, inner } => {
            post_ddl_insert_select_inner_allowed(session, &insert.query)
                && match inner {
                    crate::sql::insert_explain::InsertSelectExplainInner::Constant => true,
                    crate::sql::insert_explain::InsertSelectExplainInner::Target(t) => {
                        explain_target_allowed(t, analyze)
                    }
                }
        }
    };
    match parsed {
        ParsedSql::Statement(Statement::Explain(t)) => target_ok(t),
        ParsedSql::ExplainInsert(t) => insert_ok(t, analyze),
        ParsedSql::ExplainDml(d) => dml_ok(d),
        ParsedSql::ExplainJson(inner) => explain_allowed_after_ddl_inner(session, inner, analyze),
        // `EXPLAIN (VERBOSE)`: `output:` の列導出（`verbose_lines`）は共有 write txn を読む（#3775）。
        // 受理は SELECT 系（`USING PLAN` 検索を含む。#4045）と DML（素の `EXPLAIN` と同じ述語。#4043）のみ。
        ParsedSql::ExplainVerbose(inner) => match &**inner {
            // 具体化経路・再帰 CTE・CTE／派生表を入力にする JOIN も受理する（Issue #4044。素の `EXPLAIN` と同じ述語）。
            ParsedSql::Statement(Statement::Explain(t)) => {
                post_ddl_explain_verbose_target_allowed(t)
            }
            ParsedSql::ExplainDml(d) => dml_ok(d),
            _ => false,
        },
        ParsedSql::ExplainAnalyze(ea) => explain_target_allowed(&ea.target, true),
        // 実行時は `execute_in_active_txn_inner` が内側の DML へ `check_post_ddl_statement` だけを再適用する。
        // トリガは事前に判定せず実行本体が発火する（Issue #3737・#3979〜#3981。事前拒否の関数は #3983 で撤去）。
        ParsedSql::ExplainAnalyzeDml(ea) => match &ea.target {
            ExplainAnalyzeDmlTarget::Dml(d) => dml_ok(d),
            ExplainAnalyzeDmlTarget::Insert(t) => insert_ok(t, true),
        },
        _ => false,
    }
}

/// 列型の構文木が ENUM 型名（別名・配列の要素を含む）を指しうるか。
fn sql_type_may_name_enum(ty: &crate::sql::ddl_column_type::SqlColumnTypeName) -> bool {
    use crate::sql::ddl_column_type::SqlColumnTypeName as T;
    match ty {
        // 組み込み別名（`INT4`・`INT8`・`FLOAT4`・`FLOAT8` 等の `Alias`）は `CREATE TYPE` が予約しており、
        // 同一 Tx の SCHEMA 配下の ENUM を指せないため対象外（既存 ENUM との衝突は実行段が拒否する）。
        T::Enum(_) => true,
        T::Array { elem, .. } => sql_type_may_name_enum(elem),
        _ => false,
    }
}

/// `ALTER TABLE` のアクションが ENUM 型の列型を持つか（`Multiple` の子を含む）。照合の根拠が無い経路の安全弁が使う。
fn alter_table_uses_enum_type(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> bool {
    use crate::sql::allowlist::ValidatedAlterTable as A;
    match stmt {
        A::AddColumn(a) => sql_type_may_name_enum(&a.column_type),
        A::AlterColumnType(a) => sql_type_may_name_enum(&a.column_type),
        A::Multiple(m) => m.actions.iter().any(alter_table_uses_enum_type),
        _ => false,
    }
}

/// `CREATE TABLE` の ENUM 列（配列の要素を含む）の型が属する SCHEMA の ID（内部キーのものだけ。重複なし。
/// Issue #3609）。
fn enum_column_type_schema_ids(stmt: &crate::sql::allowlist::ValidatedCreateTable) -> Vec<u64> {
    use crate::catalog::namespace::RelationKey;
    use crate::catalog::ColumnType;
    let mut ids: Vec<u64> = Vec::new();
    for c in &stmt.columns {
        let name = match &c.ty {
            ColumnType::Enum(d) => Some(d.name()),
            ColumnType::Array(a) => a.enum_def().map(|d| d.name()),
            _ => None,
        };
        let Some(name) = name else { continue };
        if !is_schema_key(name) {
            continue;
        }
        if let Ok(RelationKey::InSchema { schema_id, .. }) = RelationKey::parse(name) {
            if !ids.contains(&schema_id) {
                ids.push(schema_id);
            }
        }
    }
    ids
}

/// DDL 済みの Tx の Describe が、拒否側の Tx（`removed`・`schema_changed`・`guarded`・印なし）で Execute と同じ判定を通す形か
/// （`MERGE`・結合 DML・データ変更 CTE・ビューへの書き込み）（Issue #3717。SQL-80 のポインタ）。
/// 一時カタログ・`search_path` の振り分けの包みは中身で判定する。
fn describe_rejected_after_ddl_form(parsed: &ParsedSql) -> bool {
    matches!(
        parsed.peel_session_route(),
        ParsedSql::Merge(_)
            | ParsedSql::UpdateFrom(_)
            | ParsedSql::DeleteUsing(_)
            | ParsedSql::DataModifyingCte(_)
            | ParsedSql::ViewInsert(_)
            | ParsedSql::ViewUpdate(_)
            | ParsedSql::ViewDelete(_)
    )
}

/// DDL 済みの Tx の Describe の入口（Issue #3717。SQL-80 のポインタ）。`MERGE`・`UPDATE ... FROM`・
/// `DELETE ... USING`・データ変更 CTE・一時表の採番つき走査に限り、Execute と同じ [`check_post_ddl_statement`] で判定し、
/// SQLSTATE（`0A000`）と固定文言を共有する（拒否される文の列を公告しない。fail-closed）。
/// 他の形は従来どおり（拒否を増やすだけで受理の範囲は広げない）。engine の `describe_parsed_in_txn_unscrubbed`・
/// `describe_prepared_in_txn_observed`・`refresh_prepared_src_view` から呼ばれる。
///
/// 許可リストが受理する形はここも `Ok` を返し、列の導出は呼び出し側が行う。拒否側の判定（`removed`・`schema_changed`・
/// `guarded` の Tx）だけをここで Execute と共有する。
/// `UPDATE ... FROM`（Issue #3827）・`DELETE ... USING`（Issue #3828）は Describe を重ね見での導出へ置き換え、拡張クエリも受理する。
/// `MERGE`（Issue #3829）・データ変更 CTE（Issue #3969）は Describe を共有 write txn からの束縛
/// （`describe_merge_writer`・`describe_dm_cte_in_txn_writer`）へ置き換え、拡張クエリも受理する。
/// ビューへの `INSERT`・`UPDATE`・`DELETE`（Issue #3975）も同じく `describe_view_write_in_txn_writer` で導く。
pub(super) fn check_post_ddl_describe(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
) -> Result<(), SqlSurfaceError> {
    // `COPY` は簡易クエリと同じ判定（`check_post_ddl_copy`）で受理の範囲を決める。許可リストは通らない。
    let is_copy = matches!(parsed.peel_session_route(), ParsedSql::Copy(_));
    // SCHEMA 配下へ表・型を作った Tx の Describe は、Execute と同じ判定を通す（拒否する形の列を公告しない）。
    if txn.has_ddl() && txn.ddl_schema_added_then_populated() {
        if is_copy {
            check_post_ddl_copy(txn, CopyTarget::of_parsed(parsed))?;
        } else {
            check_post_ddl_statement(session, txn, parsed)?;
        }
    }
    let rejected_form = describe_rejected_after_ddl_form(parsed)
        || super::temp_route::is_temp_sequence_scan(parsed, session)
        || super::EngineCore::explained_sequence_scan(session, parsed).is_some();
    if !txn.has_ddl() || !rejected_form {
        return Ok(());
    }
    check_post_ddl_statement(session, txn, parsed)?;
    check_simple_query_only_after_ddl(session, txn, parsed)
}

/// DDL 済みの Tx で、簡易クエリの実行だけを受理し、拡張クエリ（Describe・Bind・Execute）は拒否する形か
/// （Issue #3718。SQL-80 のポインタ）。現在この形は無い（ビュー経由の `INSERT`・`UPDATE`・`DELETE` は Issue #3975 で
/// 拡張クエリも受理した）。簡易クエリだけを先に受理する形を足すときの結線先として残す
/// （[`check_post_ddl_describe`]・[`check_prepared_portal_after_ddl`]）。
fn simple_query_only_after_ddl_form(_parsed: &ParsedSql) -> bool {
    false
}

/// 簡易クエリ専用の形（[`simple_query_only_after_ddl_form`]）を拡張クエリの入口で拒否する（Issue #3718）。
/// 先に [`check_post_ddl_statement`] を通すため、SCHEMA・guarded・removed の文言は簡易クエリと同じ。通った場合も
/// 固定文言の `0A000` を返す（文言は文の種類だけで、名前・存在を含めない）。許可リストを開くと拡張クエリも
/// 一緒に開いてしまうため、受理の追加と同じコミットで本ゲートを Describe（[`check_post_ddl_describe`]）と
/// Execute・COPY の portal（[`check_prepared_portal_after_ddl`]）へ結線する（fail-open にしない。P0）。
/// DDL を積んでいない Tx・対象外の形では何もしない。
fn check_simple_query_only_after_ddl(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
) -> Result<(), SqlSurfaceError> {
    if !txn.has_ddl() || !simple_query_only_after_ddl_form(parsed) {
        return Ok(());
    }
    check_post_ddl_statement(session, txn, parsed)?;
    Err(SqlSurfaceError::transaction_feature_not_supported(
        "this statement is not supported after DDL inside a transaction block yet",
    ))
}

/// `UPDATE ... FROM`・`DELETE ... USING` の source のうち、DDL 済みの Tx で受理する形（実表・単純形ビュー）か（Issue #3971）。
/// source の個数が 1 のときだけビュー source を受理する（ビューが単純形かどうかは束縛側が判定する）。解決は [`crate::sql::txn_overlay::with_view_reads`] の区間で共有 write txn の
/// ビュー定義から行う。新しい変種は黙って受理しない（fail-closed）。
fn dml_sources_wired(sources: &[crate::sql::allowlist::DmlFromSource]) -> bool {
    use crate::sql::allowlist::DmlFromSource;
    let each = |s: &DmlFromSource| match s {
        DmlFromSource::Table => true,
        DmlFromSource::View(_) => sources.len() == 1,
        // matview の元は DDL 済みの Tx では未結線（受け皿は #3533）。固定文言の `0A000` で拒否する。
        DmlFromSource::Matview(_) => false,
    };
    sources.iter().all(each)
}

/// 結合 DML（`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`）の形を、DDL 済みの Tx で受理してよいか（Issue #3718・#3735・#3736・#4035）。
/// 許可ゲート（[`schema_added_allows`]）と本体の腕が共有する唯一の述語で、ゲートが本体より広がらないようにする。
/// 結合 DML 以外は `false`。`removed`・`temp_routed` の判定は呼び出し元が行う。
fn joined_dml_shape_allowed(session: &SessionState, parsed: &ParsedSql) -> bool {
    match parsed {
        ParsedSql::UpdateFrom(v) => dml_sources_wired(&v.sources),
        ParsedSql::DeleteUsing(v) => dml_sources_wired(&v.sources),
        ParsedSql::Merge(v) => merge_source_wired(session, &v.source),
        _ => false,
    }
}

/// データ変更 CTE・`setval`/`lastval`・CTAS の形を、`schema_added` のみの Tx で受理してよいか（Issue #4036。SQL-63・SQL-52・SQL-80 のポインタ）。
/// 許可ゲート（[`schema_added_allows`]）と本体の腕が共有する唯一の述語で、ゲートが本体より広がらないようにする。
/// CTAS の内側の形は構文段では分からないため、入口の [`check_post_ddl_ctas_inner`] が判定する。対象外の形は `false`。
fn schema_added_write_form_allowed(session: &SessionState, parsed: &ParsedSql) -> bool {
    use crate::sql::allowlist::DmMain;
    match parsed {
        ParsedSql::SequenceFunction(_) | ParsedSql::CreateTableAs(_) => true,
        ParsedSql::DataModifyingCte(v) => match &v.main {
            DmMain::Referenced { .. } => true,
            DmMain::Read(read) => post_ddl_read_allowed(session, read),
        },
        _ => false,
    }
}

/// 結合 DML、またはその `EXPLAIN [ANALYZE]`（`VERBOSE`・`JSON` の包みを含む）か（Issue #4035）。
fn is_joined_dml_or_explain(parsed: &ParsedSql) -> bool {
    use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
    use crate::sql::explain_dml::ExplainDml;
    let joined = |d: &ExplainDml| !matches!(d, ExplainDml::Update(_) | ExplainDml::Delete(_));
    match parsed {
        ParsedSql::UpdateFrom(_) | ParsedSql::DeleteUsing(_) | ParsedSql::Merge(_) => true,
        ParsedSql::ExplainDml(d) => joined(d),
        ParsedSql::ExplainAnalyzeDml(ea) => {
            matches!(&ea.target, ExplainAnalyzeDmlTarget::Dml(d) if joined(d))
        }
        ParsedSql::ExplainJson(inner) | ParsedSql::ExplainVerbose(inner) => {
            is_joined_dml_or_explain(inner)
        }
        _ => false,
    }
}

/// 空の SCHEMA の変更だけを積んだ Tx（配下へ表・型を作った後を含む）で受理する `ALTER TABLE` の形（Issue #4339）。
/// `ADD COLUMN`（複数アクションは全部が `ADD COLUMN`）と単独の `ALTER COLUMN TYPE` に限る。採番の解決は
/// 結線していないため `SERIAL`・`IDENTITY`・`DEFAULT` の SEQUENCE 呼び出しは除く。列挙外は `false`。
fn schema_added_alter_allowed(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> bool {
    use crate::sql::allowlist::{InsertLiteral, ValidatedAlterTable as A};
    fn plain_add(a: &A) -> bool {
        matches!(a, A::AddColumn(c) if c.serial.is_none()
            && c.identity.is_none()
            && !matches!(c.default, Some(InsertLiteral::SequenceCall { .. })))
    }
    match stmt {
        A::AlterColumnType(_) => true,
        A::Multiple(m) => m.actions.iter().all(plain_add),
        other => plain_add(other),
    }
}

/// 空の SCHEMA を足しただけの Tx（`schema_added` のみ。削除・改名・要素つき作成・保護対象 DDL・名前を消す DDL を
/// 伴わない）で受理する形の許可ゲート（Issue #3748。SQL-80・TABLE-27 のポインタ。親 #3700）。
///
/// 新しい SCHEMA は空で、この Tx が writer を持つ間は他セッションが commit できないため、既存の関係の名前解決は
/// 確定済みカタログのままで変わらない。受理するのは SCHEMA の DDL・Tx 制御・セッション変数の `SET`/`SHOW`・
/// `INSERT`/`INSERT ... SELECT`/`UPDATE`/`DELETE`/`TRUNCATE`・最上位の読み取り・`EXPLAIN` 系（対象が上の形のとき）・`CREATE TABLE`/`CREATE TYPE`（Issue #3749）に限る。
/// 結合 DML（`UPDATE ... FROM`・`DELETE ... USING`・`MERGE`。Issue #4035）とその EXPLAIN も、DDL 済みの Tx と同じ形に限り受理する。
/// データ変更 CTE・`setval`/`lastval`・CTAS（Issue #4036）も受理する。`CREATE TABLE`・`CREATE TYPE`・列挙した形の `ALTER TABLE`（[`schema_added_alter_allowed`]）以外の DDL は閉じたまま
/// （受け皿は #3533。#3749 で表・型の作成を受理した）。SCHEMA 配下の `CREATE OR REPLACE VIEW` は呼び出し元が
/// [`schema_view_replace_allowed_after_schema_ddl`] で足す（Issue #4339）。`current_schema()`/`current_schemas()` を含む
/// 定数 SELECT は、共有 write txn から SCHEMA の実在を引いて受理する（Issue #4037）。
/// 表・型を作った後も同じ範囲を受理する（Issue #4032。解決は writer）。拡張クエリの閉鎖は [`check_prepared_portal_after_ddl`] が担い、`COPY` は許可リストを通さず `check_post_ddl_copy` で判定する。
/// 列挙外の新しい形は既定で `false`。呼び出し元（[`check_post_ddl_statement`]）が、通した文を後続の判定へ進める。
fn schema_added_allows(session: &SessionState, parsed: &ParsedSql) -> bool {
    use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
    match parsed {
        ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_) | ParsedSql::SetConstraints(_)
        | ParsedSql::Insert(_)
        | ParsedSql::Update(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Truncate(_)
        // Issue #3749: 同じ Tx で足した SCHEMA の配下への `CREATE TABLE`・`CREATE TYPE`（ENUM）。作成先の解決は
        // 解析段・実行腕とも共有 write txn から引く（`EngineCore::schema_added_path_src`）。作成後は SCHEMA が
        // 空でなくなるため、後続文は `schema_added_then_populated` の印で絞る（`check_post_ddl_statement`）。
        | ParsedSql::CreateTable(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::Statement(Statement::Explain(_)) => true,
        // 一時表を対象にする形は呼び出し元（`check_post_ddl_statement`）が閉じる。
        ParsedSql::AlterTable(stmt) => schema_added_alter_allowed(stmt),
        // `current_schema()`・`current_schemas()` を含む定数 SELECT も受理する（Issue #4037。SCHEMA の実在は
        // 共有 write txn から引く）。
        // 内側に採番を持つ形は、素の採番つき走査と同じく SCHEMA の DDL の後は受理しない。
        ParsedSql::InsertSelect(v) => {
            !super::insert_select_exec::insert_select_calls_sequence(session, v)
        }
        ParsedSql::ExplainInsert(_) => true,
        // Issue #4035: 結合 DML とその EXPLAIN は、DDL 済みの Tx と同じ述語（形が実表・許可された元）を共有する。
        ParsedSql::UpdateFrom(_) | ParsedSql::DeleteUsing(_) | ParsedSql::Merge(_) => {
            joined_dml_shape_allowed(session, parsed)
        }
        // Issue #4036: データ変更 CTE・`setval`/`lastval`・CTAS も DDL 済みの Tx と同じ述語を共有する。
        ParsedSql::DataModifyingCte(_)
        | ParsedSql::SequenceFunction(_)
        | ParsedSql::CreateTableAs(_) => schema_added_write_form_allowed(session, parsed),
        ParsedSql::ExplainDml(d) => post_ddl_explain_dml_allowed(session, d),
        ParsedSql::ExplainAnalyzeDml(ea) => match &ea.target {
            ExplainAnalyzeDmlTarget::Dml(d) => post_ddl_explain_dml_allowed(session, d),
            ExplainAnalyzeDmlTarget::Insert(_) => true,
        },
        ParsedSql::ExplainJson(inner) | ParsedSql::ExplainVerbose(inner) => {
            schema_added_allows(session, inner)
        }
        ParsedSql::Statement(stmt) => {
            if is_session_variable_statement(stmt) {
                return true;
            }
            post_ddl_top_level_read_allowed(session, stmt)
        }
        _ => false,
    }
}

/// 後続文を種別ごとに受理する guarded の種別の集合（空 = 全種別が未結線で、従来どおり拒否）。
/// 種別を足す PR は、和を見る読み手の監査表（`docs/design/explicit-transaction.md`）を同じ PR で見直す。
/// 列挙した形は [`guarded_followers_allow`] が受理する（単体テストで単位の和と一致を固定）。
/// ACL 系の 3 種別は [`ACL_CATALOG_KINDS`] から導く（受理と読み取り元をずらさないため）。
const WIRED_GUARDED_KINDS: GuardedMarks = GuardedMarks::of(GuardedKind::Policy)
    .with(GuardedKind::Trigger)
    .with(GuardedKind::Function)
    .with(GuardedKind::SchemaUsage)
    .union(ACL_CATALOG_KINDS);

/// 立っている guarded の印がすべて結線済みの種別か。印が無い Tx は真。
pub(super) fn guarded_marks_all_wired(txn: &SessionTransaction<'_>) -> bool {
    txn.guarded_marks().is_subset_of(WIRED_GUARDED_KINDS)
}

/// DDL・Tx 制御・セキュリティ DDL・セッション変数の `SET`/`SHOW`（結線済みの guarded の許可リストが共通で受理する形）。
fn ddl_control_or_session_allowed(parsed: &ParsedSql) -> bool {
    match parsed {
        ParsedSql::CreateTable(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_)
        | ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::DropType(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_)
        | ParsedSql::SetConstraints(_) => true,
        other if is_security_ddl(other) => true,
        ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
        _ => false,
    }
}

/// 結線済みの guarded を積んだ Tx で受理する形の許可リスト（既定は偽。Issue #4150・#4151・#4153・#4154。
/// SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ）。
/// - 常に受理: DDL・Tx 制御・セキュリティ DDL・`SET`/`SHOW`。
/// - 単位が 1 つに定まるとき: [`schema_usage_only_allows`] が列挙する形（読み取り・DML・EXPLAIN・COPY 等）。
/// - 閉じる（固定文言の `0A000`）: 単位をまたぐ混在・ビュー経由の書き込み・DO・列挙外の形（#3533。「#4155 の整理記録」）。
fn guarded_followers_allow(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
    temp_routed: bool,
) -> bool {
    ddl_control_or_session_allowed(parsed)
        || (guarded_follower_forms_open(txn)
            && schema_usage_only_allows(
                session,
                txn,
                parsed,
                temp_routed,
                txn.guarded_wiring().is_some_and(GuardedWiring::is_open),
            ))
}

/// 列挙した形（[`schema_usage_only_allows`]）を開けてよい Tx か。文の形に依らない部分。
fn guarded_follower_forms_open(txn: &SessionTransaction<'_>) -> bool {
    txn.guarded_wiring().is_some()
}

/// SCHEMA の USAGE の `GRANT`／`REVOKE` だけを積んだ Tx（`ddl_schema_usage_only`。Issue #4039。SQL-80・SQL-40 のポインタ）で
/// 受理する形の許可リスト。解決器・`search_path`・ACL は write txn から引く（`EngineCore::schema_usage_writer`）。
/// 結合 DML・`MERGE`・データ変更 CTE とそれらの `EXPLAIN` は `open`（混在の除外状態を積んでいない）のときだけ受理し、
/// 形の述語は本体の腕と共有する（Issue #4346。SQL-80・SQL-40・RLS-13・TABLE-45 のポインタ）。
/// 列挙外（一時表の経路・ルーチン呼び出し・カーソル等）は既定で `false`
/// （従来の guarded の許可リストで判定される）。拡張クエリも同じ許可リストで受理する（Issue #4040・#4343）。
fn schema_usage_only_allows(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
    temp_routed: bool,
    open: bool,
) -> bool {
    if temp_routed {
        return false;
    }
    match parsed {
        ParsedSql::Insert(_)
        | ParsedSql::Update(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Truncate(_) => true,
        // 内側に採番を持つ形は、採番側の条件だけを課す（読む形は単一表走査か `FROM` なし）。
        ParsedSql::InsertSelect(v)
            if super::insert_select_exec::insert_select_calls_sequence(session, v) =>
        {
            open && post_ddl_sequence_state_allowed(txn)
        }
        ParsedSql::InsertSelect(v) => post_ddl_insert_select_inner_allowed(session, &v.query),
        ParsedSql::Statement(Statement::Explain(_))
        | ParsedSql::ExplainInsert(_)
        | ParsedSql::ExplainDml(_)
        | ParsedSql::ExplainJson(_)
        | ParsedSql::ExplainVerbose(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::ExplainAnalyzeDml(_) => {
            explain_allowed_after_ddl(session, parsed)
                && (open || !is_joined_dml_or_explain(parsed))
        }
        ParsedSql::UpdateFrom(_) | ParsedSql::DeleteUsing(_) | ParsedSql::Merge(_) => {
            open && joined_dml_shape_allowed(session, parsed)
        }
        ParsedSql::DataModifyingCte(_) => open && schema_added_write_form_allowed(session, parsed),
        ParsedSql::CreateTableAs(_) => {
            open && post_ddl_ctas_state_allowed(txn)
                && schema_added_write_form_allowed(session, parsed)
        }
        ParsedSql::SequenceFunction(_) => {
            open && post_ddl_sequence_state_allowed(txn)
                && schema_added_write_form_allowed(session, parsed)
        }
        ParsedSql::Statement(Statement::ConstSelect(v))
            if crate::sql::const_select::calls_sequence_only(v, session.udfs()) =>
        {
            open && post_ddl_sequence_state_allowed(txn)
        }
        ParsedSql::Statement(Statement::Scan(v))
            if crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()) =>
        {
            open && post_ddl_sequence_state_allowed(txn)
        }
        ParsedSql::Statement(stmt) => {
            !is_session_variable_statement(stmt) && post_ddl_top_level_read_allowed(session, stmt)
        }
        _ => false,
    }
}

/// SCHEMA の DDL を積んだ Tx で、SCHEMA 配下の `CREATE OR REPLACE VIEW` を受理してよいか（Issue #4339）。
/// 許可リストと実行の腕（`txn_ddl_objects.rs`）が共有する唯一の述語。public のビューと、名前を消す DDL・改名・
/// guarded を伴う形は `false`。
pub(super) fn schema_view_replace_allowed_after_schema_ddl(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    stmt: &crate::sql::allowlist::ValidatedCreateView,
) -> bool {
    stmt.or_replace()
        && stmt.name().starts_with('#')
        && (txn.ddl_schema_empty_changes_only() || txn.ddl_reshaped_resolution_open())
        // V2: ACL を引く主体は、確定済みカタログの古い付与で判定しうるため閉じる。
        && !extended_after_ddl_needs_acl(session)
}

/// SCHEMA を作り変えた Tx で `ALTER TABLE` を受理してよいか（Issue #4339）。形は
/// [`schema_added_alter_allowed`] と同じ。
fn reshaped_alter_allowed(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    stmt: &crate::sql::allowlist::ValidatedAlterTable,
) -> bool {
    txn.ddl_reshaped_resolution_open()
        && schema_added_alter_allowed(stmt)
        && !extended_after_ddl_needs_acl(session)
}

/// CTAS を受理してよい DDL の積み方か。許可リスト（早期 `Ok` を含む）と本体の腕が共有する唯一の述語。
pub(super) fn post_ddl_ctas_state_allowed(txn: &SessionTransaction<'_>) -> bool {
    !txn.ddl_removed()
        && !txn.ddl_recreated()
        && (!txn.ddl_schema_changed()
            || txn.ddl_schema_empty_changes_only()
            || txn.ddl_reshaped_resolution_open())
}

/// `setval`・`lastval`・採番つきの読み取りを受理してよい DDL の積み方か（[`post_ddl_ctas_state_allowed`] と同じ役割）。
fn post_ddl_sequence_state_allowed(txn: &SessionTransaction<'_>) -> bool {
    !txn.ddl_removed() && (!txn.ddl_schema_changed() || txn.ddl_schema_empty_changes_only())
}

/// DDL を積んだ Tx に対し、`parsed` を実行してよいか判定する（暫定の許可リスト。受け皿は #3311。V1・V5・V7）。
///
/// 許可するのは、本モジュールが受理する DDL・Tx 制御・セッション変数の `SET`/`SHOW`・結線を済ませた
/// `INSERT ... VALUES`・`INSERT ... SELECT`（内側が読み取りの許可形のとき。Issue #3548）・読み取り・`EXPLAIN` 系
/// （Issue #3550。結線済みの形だけ。[`explain_allowed_after_ddl`]）。最上位の `USING PLAN` を伴う `SELECT` は Issue #3743 で受理する
/// （`INSERT ... SELECT` の内側は autocommit と同じ意図的な拒否のまま。`docs/design/insert-select.md`）。（ルーチン呼び出し・
/// 集合返却関数・ビュー展開を伴う形は `view_definition` 側で拒否）。`COPY` はこの許可リストを通らない入口のため
/// [`check_post_ddl_copy`] が同じ条件で判定する（`dropped` の `COPY` は簡易クエリの両方向で受理。Issue #3773・#3774。拡張クエリも Issue #4046 で受理）。
/// 後続の参照を結線していない形の DDL（`removed`。SCHEMA 配下の `DROP MATERIALIZED VIEW`・`RENAME COLUMN`・取り直し・
/// ビューの置換、SCHEMA 配下の `SET SCHEMA` の改名先が確定済みの形と、改名先が確定済みの `RENAME TO`・
/// `ALTER SEQUENCE ... RENAME`〔意図的な拒否〕。列挙は設計記録「#4335 の実装記録」）を積んだ後は、
/// 確定済みカタログでの解析・ビュー展開が古い名前を見るため DDL 以外を拒否する。`DROP CONSTRAINT` は名前を
/// 変えないため閉じず、重ね見が外した制約を「無い」とする（Issue #3740）。
/// `DROP TABLE`・`DROP INDEX` のうち結線済みの形（`dropped`。Issue #3549）と、`DROP VIEW`（matview を道連れに
/// しない CASCADE を含む。Issue #3720）は閉じず、重ね見が消えた表・ビューを「無い」とする。
/// 空の SCHEMA を足しただけの Tx（`schema_added` のみ）は、[`schema_added_allows`] が列挙した形だけを通して後続の判定へ進める
/// （Issue #3748。SELECT・INSERT・UPDATE・DELETE・TRUNCATE・`INSERT ... SELECT`・EXPLAIN 系）。結合 DML は Issue #4035 で
/// 開いた（populated の後は閉じたまま）。`schema_reshaped` の Tx は、SCHEMA の DDL・Tx 制御・`SET`/`SHOW` のほか、
/// CTAS・列挙した形の `ALTER TABLE`・SCHEMA 配下の `CREATE OR REPLACE VIEW` を受理する（Issue #4339）。`guarded`・
/// `removed` との組み合わせは SCHEMA の文言で閉じる。
/// 後続の腕の `!schema_changed` は、開かない形（DDL）の多重防御として残す。
/// DDL を積んでいない Tx では何もしない。文言は文の種類だけで、対象の名前・存在を含めない。
pub(super) fn check_post_ddl_statement(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
) -> Result<(), SqlSurfaceError> {
    if !txn.has_ddl() {
        return Ok(());
    }
    // 採番つき走査を包む `EXPLAIN` 系は、素の走査と同じ可否も満たすこと（以降の判定と併せて両方が必要）。
    if let Some((scan, _)) = super::EngineCore::explained_sequence_scan(session, parsed) {
        let bare = ParsedSql::Statement(Statement::Scan(scan.clone()));
        check_post_ddl_statement(session, txn, &bare)?;
    }
    let removed = txn.ddl_removed();
    // Issue #3315: SCHEMA の DDL を積んだ後は、後続文の `search_path` の解決が確定済みカタログを読むため、
    // SCHEMA の DDL・`SET`/`SHOW` 以外を拒否する（暫定。受け皿は #3311）。
    let schema_changed = txn.ddl_schema_changed();
    // Issue #3748: 空の SCHEMA を足しただけの Tx（`schema_added` のみ。SQL-80・TABLE-27 のポインタ）は、列挙した形に限り
    // 受理する。削除・改名・要素つき作成（`schema_reshaped`）の Tx は、write txn で解決する 3 種（CTAS・`ALTER TABLE`・
    // SCHEMA 配下の `OR REPLACE VIEW`。Issue #4339）だけを通す。保護対象 DDL（`guarded`）・名前を消す DDL（`removed`）との
    // 組み合わせは早期拒否（SCHEMA の文言）へ倒す。
    // 名前解決側（`schema_added_path_src`・`renamed_acl_writer`）と同じ判定にそろえる（`RENAME TO` も除く）。
    let added_only = txn.ddl_schema_empty_changes_only();
    // 一時コアだけで完結する文は DDL の状態に依らず受理する。以降の腕へ来る一時表の経路は UDF を呼ぶ文などで、
    // 従来の条件で閉じる。
    if super::temp_route::is_self_contained_temp(parsed, session) {
        return Ok(());
    }
    // 一時表の採番つき走査は永続側の SEQUENCE の定義・ACL に依るため、以降の許可一覧へ進めず閉じる。
    if super::temp_route::is_temp_sequence_scan(parsed, session) {
        return Err(temp_after_ddl_unsupported());
    }
    // 包みを外す前に一時表の経路かを判別する（外した後は永続表の文と区別できない）。
    let temp_routed = matches!(parsed, ParsedSql::SessionRouted(r) if !r.is_persistent());
    // 一時カタログ・`search_path` の振り分けの包みは中身で判定する（包んだままだと許可対象の文も拒否される）。
    let parsed = parsed.peel_session_route();
    // SQL-80・Issue #3316: 権限・ポリシー・ロール・トリガ・関数削除の DDL を積んだ Tx は、権限ゲート・ポリシー
    // 適用・トリガの発火・関数の解決が確定済みカタログを読むため、古い判定で後続文を通さない（fail-closed）。
    // DDL・Tx 制御・セッション変数の `SET`/`SHOW` だけを許す。文言は文の種類だけで、名前・存在を含めない。
    // Issue #3315: SCHEMA の DDL を積んだ後は、権限・ポリシー等の DDL や表・索引の DDL を含め、名前解決が
    // 確定済みカタログの旧スキーマを見るため、SCHEMA の DDL・Tx 制御・セッション変数の `SET`/`SHOW` 以外を
    // 拒否する（fail-closed。保護対象 DDL の分岐より先に適用する）。
    if schema_changed {
        let allowed = if added_only {
            // Issue #3749: 一時表の `CREATE TABLE` は受理しない（非修飾名が write txn から解決され、確定済みカタログの
            // 一時表の解決とずれるため。fail-closed）。
            (schema_added_allows(session, parsed)
                || matches!(parsed, ParsedSql::CreateView(v)
                    if schema_view_replace_allowed_after_schema_ddl(session, txn, v)))
                && !(temp_routed
                    && matches!(parsed, ParsedSql::CreateTable(_) | ParsedSql::AlterTable(_)))
        } else {
            match parsed {
                ParsedSql::CreateSchema(_)
                | ParsedSql::DropSchema(_)
                | ParsedSql::AlterSchema(_)
                | ParsedSql::Transaction(_)
                | ParsedSql::SetTransaction(_)
                | ParsedSql::SetConstraints(_) => true,
                ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
                // Issue #4339: 次の 3 種は本文・対象・型名を write txn で解決する（後段の状態と形の判定へ進める）。
                ParsedSql::CreateTableAs(_) => txn.ddl_reshaped_resolution_open() && !temp_routed,
                ParsedSql::AlterTable(stmt) => {
                    !temp_routed && reshaped_alter_allowed(session, txn, stmt)
                }
                ParsedSql::CreateView(v) => {
                    !temp_routed && schema_view_replace_allowed_after_schema_ddl(session, txn, v)
                }
                _ => false,
            }
        };
        // 許可ゲートを通った `added_only` の文と上の 3 種は、後続の判定（`dropped`・形ごとの判定）へ進む。
        if !allowed {
            return Err(SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported after SCHEMA DDL inside a transaction block yet",
            ));
        }
        if !added_only
            && !matches!(
                parsed,
                ParsedSql::CreateTableAs(_) | ParsedSql::AlterTable(_) | ParsedSql::CreateView(_)
            )
        {
            return Ok(());
        }
        // Issue #4035: 結合 DML とその EXPLAIN は、表・型を作った後（populated）は無条件に閉じる（意図的な拒否）。
        // 解決が writer へ移った他の形（Issue #4032）と違い、結合 DML の後置解決は未検証のため fail-closed に残す。
        if txn.ddl_schema_added_then_populated() && is_joined_dml_or_explain(parsed) {
            return Err(SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported after SCHEMA DDL inside a transaction block yet",
            ));
        }
    }
    // Issue #4039: SCHEMA の USAGE の `GRANT`／`REVOKE` だけを積んだ Tx は、列挙した形を受理する（下の汎用の腕へ落とさない）。
    if txn.ddl_schema_usage_only()
        && schema_usage_only_allows(session, txn, parsed, temp_routed, true)
    {
        return Ok(());
    }
    if !guarded_marks_all_wired(txn) {
        let allowed = match parsed {
            ParsedSql::CreateTable(_)
            | ParsedSql::DropTable(_)
            | ParsedSql::AlterTable(_)
            | ParsedSql::CreateIndex(_)
            | ParsedSql::DropIndex(_)
            | ParsedSql::Transaction(_)
            | ParsedSql::SetTransaction(_)
            | ParsedSql::SetConstraints(_) => true,
            // Issue #3315: SCHEMA の DDL は常に、VIEW・SEQUENCE・ENUM 型の DDL は SCHEMA の DDL を積む前なら、
            // 保護対象 DDL の後も受理する（拡張 Execute 経路と同じ結果にそろえる）。
            ParsedSql::CreateSchema(_) | ParsedSql::DropSchema(_) | ParsedSql::AlterSchema(_) => {
                true
            }
            ParsedSql::CreateView(_)
            | ParsedSql::DropView(_)
            | ParsedSql::CreateSequence(_)
            | ParsedSql::DropSequence(_)
            | ParsedSql::AlterSequence(_)
            | ParsedSql::CreateType(_)
            | ParsedSql::DropType(_) => !schema_changed,
            ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
            other => is_security_ddl(other),
        };
        return if allowed {
            Ok(())
        } else {
            Err(after_guarded_ddl_unsupported())
        };
    }
    if txn.has_guarded_ddl() && !guarded_followers_allow(session, txn, parsed, temp_routed) {
        return Err(after_guarded_ddl_unsupported());
    }
    let allowed = match parsed {
        // Issue #3749: `schema_added` のみの Tx の `CREATE TABLE`・`CREATE TYPE` は受理する（作成先は共有 write txn で解決する）。
        ParsedSql::CreateTable(_) | ParsedSql::CreateType(_) => !schema_changed || added_only,
        ParsedSql::AlterTable(stmt) => {
            !schema_changed
                || (!temp_routed
                    && ((added_only && schema_added_alter_allowed(stmt))
                        || reshaped_alter_allowed(session, txn, stmt)))
        }
        ParsedSql::DropTable(_) | ParsedSql::CreateIndex(_) | ParsedSql::DropIndex(_) => {
            !schema_changed
        }
        // Issue #3315: SCHEMA の DDL は SCHEMA の DDL を積んだ後も受理する。VIEW・SEQUENCE・ENUM 型の DDL は
        // SCHEMA の DDL を積んだ後は未修飾名の作成先が確定済みカタログの `search_path` で決まるため拒否する。
        ParsedSql::CreateSchema(_) | ParsedSql::DropSchema(_) | ParsedSql::AlterSchema(_) => true,
        // Issue #4339: SCHEMA 配下の `OR REPLACE VIEW` は SCHEMA の DDL の後も受理する。
        ParsedSql::CreateView(v) => {
            !schema_changed
                || (!temp_routed && schema_view_replace_allowed_after_schema_ddl(session, txn, v))
        }
        ParsedSql::DropView(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::DropType(_) => !schema_changed,
        other if is_security_ddl(other) => true,
        ParsedSql::Insert(_) => !removed,
        // Issue #3702: `setval`・`lastval` の実行本体は定義・ACL・存在を共有 write txn から読む（`sql::sequence_fn`）。
        // RESTART 済みの ID は Tx カーソルで更新するため（`catalog::sequence`）、`removed`（SCHEMA 配下や改名先が
        // 確定済みの `RENAME TO`・他の `RENAME`。受け皿は #3533）だけ拒否する。`DROP SEQUENCE`・RESTART の無いオプション変更は
        // Issue #3779 で受理した（`DROP SEQUENCE` は `dropped`）と `schema_changed`（意図的な拒否）の間だけ拒否する。
        // guarded の Tx は許可リスト（`schema_usage_only_allows`）が `open` のときだけ通す。
        ParsedSql::SequenceFunction(_) => {
            post_ddl_sequence_state_allowed(txn) && schema_added_write_form_allowed(session, parsed)
        }
        // Issue #3548: `INSERT ... SELECT` は、束縛（挿入先スキーマ・内側 SELECT の結果列・`ON CONFLICT ON
        // CONSTRAINT` の索引名の判定）も実行（挿入先スキーマ・内側 SELECT の評価）も共有 write txn を読むため、
        // 同じ Tx で作った表・追加した列・索引を解決できる。内側の文は、write txn を読み取り源に結線した読み取りの
        // 形（下の `post_ddl_insert_select_inner_allowed`。Issue #3695 でルーチン呼び出し・matview・集計＋窓を足した）に限る。
        // 評価後射影形ビュー・単純形ビューは Issue #3769 で受理した（形の判定は [`check_view_read_shape`]）。再帰 CTE・
        // 集合返却関数・`USING PLAN` は構文の段の拒否で DDL の有無に依らない。`removed` の Tx は #3533 まで `0A000`、
        // `dropped` の Tx（#3549）は受理し、トリガは実行本体の発火に任せる（Issue #3771 で事前拒否を外した）。
        // 内側に採番を持つ形は、採番側の条件も課す（`post_ddl_sequence_state_allowed` は `removed` を含む）。
        ParsedSql::InsertSelect(v)
            if super::insert_select_exec::insert_select_calls_sequence(session, v) =>
        {
            post_ddl_sequence_state_allowed(txn) && !temp_routed
        }
        ParsedSql::InsertSelect(v) => {
            !removed && post_ddl_insert_select_inner_allowed(session, &v.query)
        }
        // Issue #4340（SQL-80・TABLE-42 のポインタ）: `CREATE MATERIALIZED VIEW` は、本文の束縛・評価計画・名前の確認とも
        // 共有 write txn を読む（`core/txn_matview_ddl.rs`）。本文の形のゲートは束縛の後に入口が掛ける。`removed`・`schema_changed`・
        // `schema_relations_created`・一時表の経路は閉じたまま（`guarded` は上の分岐。受け皿は #3533）。
        ParsedSql::CreateMaterializedView(_) => {
            !removed && !schema_changed && !temp_routed && !txn.ddl_schema_relations_created()
        }
        // Issue #3860: `CREATE TABLE ... AS` は、出力列の導出・ENUM の解決・内側の評価・名前の確認とも共有 write txn を読む
        // （`core/txn_ctas.rs`）。内側の形は構文段の後でしか分からないため、形のゲート（`check_post_ddl_ctas_inner`）は
        // 入口が重ね見の区間で検証した後に掛ける。`removed`・`recreated`・`schema_changed` は閉じたまま（`guarded` は上の分岐）。
        // 結線済みの RENAME TO・RENAME COLUMN の後は、読み取りが write txn と重ね見で閉じるため受理する（Issue #4336）。
        // 一時表の CTAS は構文段で拒否済みだが、振り分けの包みが付いた形も多重防御として閉じる。
        ParsedSql::CreateTableAs(_) => {
            post_ddl_ctas_state_allowed(txn)
                && !temp_routed
                && schema_added_write_form_allowed(session, parsed)
        }
        // Issue #3546: `UPDATE`・`DELETE`・`TRUNCATE` は束縛・実行とも共有 write txn 上の表スキーマを読む
        // （`EngineCore::dml_table_schema`）ため、同じ Tx で作った表・追加した列・索引を解決できる。
        // 世代キャッシュには触れない（V4）。名前が消える DDL の後（`removed`。受け皿は #3533）と、
        // データ変更 CTE・ビュー経由の更新（独自の read txn を開く経路。受け皿は #3533）は下の
        // `_ => false` で拒否したまま（データ変更 CTE は Issue #3967 で下の腕が受理する）。
        ParsedSql::Update(_) | ParsedSql::Delete(_) | ParsedSql::Truncate(_) => !removed,
        // Issue #3974（SQL-80・TABLE-43 のポインタ）: ビューへの `INSERT`・`UPDATE`・`DELETE` は、解析を重ね見の区間で検査した
        // 文（`post_ddl_checked`）だけ簡易クエリで受理する。実行は共有 write txn を読む。印の無い文（セッション内の PL/pgSQL 本体・区間外の
        // 解析。トリガ関数の本体は Issue #4228 で、重ね見の `body_view_writes`〔`sql::txn_overlay`〕が別に判定する）は閉じたまま（受け皿は #3533）。INSTEAD OF つきビューへの書き込みは別経路で固定文言の `0A000` に閉じる（受け皿は #3533）。
        ParsedSql::ViewInsert(v) => {
            !removed && !schema_changed && !temp_routed && v.post_ddl_checked()
        }
        ParsedSql::ViewUpdate(v) => {
            !removed && !schema_changed && !temp_routed && v.post_ddl_checked()
        }
        ParsedSql::ViewDelete(v) => {
            !removed && !schema_changed && !temp_routed && v.post_ddl_checked()
        }
        // Issue #3718: `UPDATE ... FROM` は、実表だけの形に限り簡易クエリで受理する。束縛（`execute_update_from_in_txn` が
        // 共有 write txn からスキーマを読む）・実行器（source の照合・走査・書き込み）とも write txn を読む。
        // 一時表だけの形（非永続の振り分け）は Issue #3970 で受理する（一時コアが一時 DB の上で束縛・実行し、永続カタログの
        // DDL の影響を受けない。混在・`USING OPERATION_ID` は振り分けの段で拒否済み）。UPDATE トリガの発火は Issue #3979 で
        // 受理し、実行本体に任せる。拡張クエリも Issue #3827 で受理する（Describe は
        // 重ね見で列を導く）。`schema_changed` の Tx は上の分岐で閉じる（guarded は #4346 で許可リストが受理）。
        ParsedSql::UpdateFrom(_) => {
            !removed && (!schema_changed || added_only) && joined_dml_shape_allowed(session, parsed)
        }
        // Issue #3735: `DELETE ... USING` も同じ条件（実表だけ）で受理する。拡張クエリも Issue #3828 で受理し、Describe は
        // 重ね見で列を導く。DELETE のトリガ・CASCADE／SET NULL で波及する子表のトリガは事前に判定せず、
        // 実行本体が発火する（Issue #3980。事前拒否の関数は #3983 で撤去）。
        ParsedSql::DeleteUsing(_) => {
            !removed && (!schema_changed || added_only) && joined_dml_shape_allowed(session, parsed)
        }
        // Issue #3736: `MERGE` は、元が `MergeSource::Table` の形に限り受理する。構文の段では実表とビューを区別できない
        // （単純形ビューも `Table`）ため、種別の最終判定は `bind_merge_stmt_in_writer`（共有 write txn の
        // `resolve_from`）が持つ。元の単純形ビューは Issue #3973、ビュー対象は Issue #3976 で受理し、ビュー対象とビュー元の組・
        // 内側が列挙外の部分クエリの元は固定文言の `0A000`（設計記録を参照。受け皿は #3533）。トリガの発火は
        // Issue #3981 で実行本体に任せた（事前拒否しない）。拡張クエリは Issue #3829 で受理する（Describe は
        // `describe_merge_writer` が共有 write txn から列を導く。writer を返さない Tx はここで拒否済み）。
        ParsedSql::Merge(_) => {
            !removed
                && (!schema_changed || added_only)
                && !temp_routed
                && joined_dml_shape_allowed(session, parsed)
        }
        // Issue #3967（SQL-63・SQL-80 のポインタ）: データ変更 CTE を受理する（拡張クエリは Issue #3969）。事前 3 段（外側の事前計画・
        // `RETURNING` の事前束縛・`WHERE` サブクエリの事前解決）・副文・台帳・主クエリの読み取りとも共有 write txn を読む
        // （`dm_cte_exec`。`ddl_writer`）。主クエリが実表等を読む形（`DmMain::Read`）は最上位の読み取りと同じ
        // [`post_ddl_read_allowed`] に通す（ビューを読む形は [`check_view_read_shape`] が閉じる。受け皿は #3533）。
        // `DmMain` は網羅的に match し、新しい形は黙って受理しない（fail-closed）。拡張クエリは Issue #3969 で受理する
        // （Describe は `describe_dm_cte_in_txn_writer` が共有 write txn から列を導く。writer を返さない Tx はここで拒否済み）。
        // 副文の対象表・波及先のトリガは Issue #3968 で実行本体の発火に任せる。`schema_changed` は上の分岐で閉じる。
        ParsedSql::DataModifyingCte(_) => {
            !removed
                && (!schema_changed || added_only)
                && !temp_routed
                && schema_added_write_form_allowed(session, parsed)
        }
        // Issue #3550: `EXPLAIN` 系は、write txn を読み取り源に結線済みの形だけ受理する（`explain_allowed_after_ddl`）。
        // `USING PLAN` を伴う `EXPLAIN` は行を返さず計画と世代照合だけで完結するため受理に含める。
        ParsedSql::Statement(Statement::Explain(_))
        | ParsedSql::ExplainInsert(_)
        | ParsedSql::ExplainDml(_)
        | ParsedSql::ExplainJson(_)
        | ParsedSql::ExplainVerbose(_)
        | ParsedSql::ExplainAnalyze(_)
        | ParsedSql::ExplainAnalyzeDml(_) => {
            // Issue #3721: 表・索引を DROP した Tx（`dropped`）も #3550 と同じ `Writer` 経路で受理する。消えた表・ビューは
            // 解析段の重ね見と write txn の読み取りで `42P01`／`42P10`／`42704` になる。`EXPLAIN ANALYZE` の内側の DML は
            // 実行経路で許可リスト・トリガ判定を再適用する。残る拒否は `removed`・`schema_changed`・guarded・ビュー・DDL によらない拒否で、記録は設計記録の「#4052 の実装記録」。
            !removed && explain_allowed_after_ddl(session, parsed)
        }
        // Issue #4211: 式位置の `nextval`・`currval`（`SELECT` の畳み込み）は、`SequenceFunction` と同じく共有 write txn から
        // 定義・ACL・存在を読む。同じ条件で受理する。
        ParsedSql::Statement(Statement::ConstSelect(v))
            if crate::sql::const_select::calls_sequence_only(v, session.udfs()) =>
        {
            post_ddl_sequence_state_allowed(txn) && !temp_routed
        }
        // Issue #4280: 投影に `nextval`・`currval` を持つ単一表走査。読み取り（走査）と採番の両方の条件を満たすときだけ受理する。
        // 単一表の `Scan` は [`post_ddl_read_allowed`] が常に受理する形なので、ここは採番側の条件だけを足す。
        ParsedSql::Statement(Statement::Scan(v))
            if crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()) =>
        {
            post_ddl_sequence_state_allowed(txn) && !temp_routed
        }
        // Issue #4337: カーソルは宣言時に行を確定し、読み取りは write txn から行う。`DECLARE` の内側の形は入口
        // （`check_post_ddl_cursor_inner`）、宣言の後に DDL が入った個体は `FETCH`／`MOVE` の入口が閉じる。
        // `WITH HOLD`・`removed`・SCHEMA の DDL・一時表の経路は閉じたまま。
        ParsedSql::Cursor(c) => {
            use crate::sql::cursor::CursorStatement;
            match c {
                CursorStatement::Declare { hold, .. } => {
                    !*hold && !removed && !schema_changed && !temp_routed
                }
                CursorStatement::Fetch { .. }
                | CursorStatement::Move { .. }
                | CursorStatement::Close { .. } => true,
                CursorStatement::CloseAll => false,
            }
        }
        ParsedSql::Statement(stmt) => match stmt {
            Statement::SetSearchMode { .. }
            | Statement::SetTimeZone { .. }
            | Statement::ShowTimeZone
            | Statement::SetSearchPath { .. }
            | Statement::ShowSearchPath
            | Statement::SetRowSecurity { .. }
            | Statement::ShowRowSecurity
            | Statement::ShowRestoreGeneration
            | Statement::SetStatementTimeout { .. }
            | Statement::ShowStatementTimeout
            | Statement::SetHnswEfSearch { .. }
            | Statement::ShowHnswEfSearch
            | Statement::SetHnswScanSetting { .. }
            | Statement::ShowSetting(_)
            | Statement::SetSetting { .. }
            | Statement::ShowHnswScanSetting(_)
            | Statement::ResetAll
            | Statement::DeallocateAll => true,
            read if post_ddl_top_level_read_allowed(session, read) => !removed,
            _ => false,
        },
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after DDL inside a transaction block yet",
        ))
    }
}

/// DDL を積んだ Tx で `COPY` を開始してよいか判定する（Issue #3550。SQL-80・WIRE-17・WIRE-20 のポインタ。
/// 受け皿は #3533）。`COPY` は [`check_post_ddl_statement`] の許可リストを通らない入口
/// （`EngineCore::begin_copy_in_txn_unscrubbed`）から入るため、同じ条件をここで再現する。
///
/// 受理するのは、同等の `INSERT`（`COPY FROM`）・`SELECT`（`COPY TO`）が DDL 後に受理される条件
/// （権限・ポリシー・ロール・トリガの DDL を積んでいない・SCHEMA の DDL を積んでいない・`removed`〔未結線の形〕でない）に限る。権限・ポリシーは確定済みカタログから読まれるため、
/// guarded の後に開けると fail-open になる（P0）。
/// `dropped`（表・索引・ビューの DROP）は、簡易クエリでは `COPY FROM`（Issue #3773）・`COPY TO`（Issue #3774）の
/// 両方向を受理する（`COPY TO` は write txn を読み取り源にする読み取りで、トリガ・外部キーの波及に関わらない）。
/// 拡張クエリの `dropped` も同じ範囲で受理する（Issue #4046。入口の `arm_copy_target` が重ね見の下で宛先を再解決する）。
/// 拡張クエリの Execute 経由は、入口の `EngineCore::arm_copy_target` が [`check_prepared_portal_after_ddl`]
/// （版の照合・SCHEMA 配下の関係の作成・束縛ロール）を通した portal だけがここへ来る（Issue #3723）。
/// DDL を積んでいない Tx では何もしない。文言は文の種類だけで、名前・存在を含めない。
pub(super) fn check_post_ddl_copy(
    txn: &SessionTransaction<'_>,
    target: CopyTarget,
) -> Result<(), SqlSurfaceError> {
    if !txn.has_ddl() {
        return Ok(());
    }
    if !guarded_marks_all_wired(txn) {
        return Err(after_guarded_ddl_unsupported());
    }
    // 印が結線単位の和に収まるときだけ受理する。権限系・トリガを含む和は、宛先を判別できない `COPY` を閉じる。
    if txn.has_guarded_ddl()
        && !txn
            .guarded_wiring()
            .is_some_and(|w| !w.copy_needs_classified_target() || target != CopyTarget::Unknown)
    {
        return Err(after_guarded_ddl_unsupported());
    }
    // 空の SCHEMA の追加だけの形以外（`check_post_ddl_statement` が早期拒否する形）は閉じる。
    if (txn.ddl_schema_changed() && !txn.ddl_schema_empty_changes_only()) || txn.ddl_removed() {
        return Err(SqlSurfaceError::transaction_feature_not_supported(
            POST_DDL_COPY_UNSUPPORTED,
        ));
    }
    Ok(())
}

/// DDL 済みの Tx の `COPY` の宛先の分類（[`check_post_ddl_copy`] の入力）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyTarget {
    /// 一時表を参照しない。
    Persistent,
    /// 一時表を参照し、UDF を呼ばない（混在は `begin_copy_temp` が `0A000` にする）。
    Temp,
    /// 判別できない（字句解析に失敗、または一時表の `COPY` が UDF を呼びうる）。
    Unknown,
}

impl CopyTarget {
    /// 簡易クエリの SQL を字句列だけで分類する（カタログは読まない）。
    pub(super) fn of_sql(sql: &str, session: &SessionState) -> Self {
        let Ok(tokens) = crate::sql::lexer::tokenize_marked(sql) else {
            return Self::Unknown;
        };
        if !crate::sql::temp_catalog::tokens_reference_temp(&tokens, session.temp_tables()) {
            Self::Persistent
        } else if super::temp_route::CalledNames::of(&tokens).may_call_udf(session.udfs()) {
            Self::Unknown
        } else {
            Self::Temp
        }
    }

    /// 拡張クエリの portal の文の分類。一時表の `COPY` は Parse が拒否するため、永続でない形は閉じる側に置く。
    pub(super) fn of_parsed(parsed: &ParsedSql) -> Self {
        let persistent = !matches!(parsed, ParsedSql::SessionRouted(r) if !r.is_persistent())
            && matches!(parsed.peel_session_route(), ParsedSql::Copy(_));
        if persistent {
            Self::Persistent
        } else {
            Self::Unknown
        }
    }
}

/// ACL を write txn で引く結線済みの印（`RENAME TO`・`RENAME COLUMN`・`DROP COLUMN`・作り直し）のどれかが立っているか。
/// [`renamed_acl_writer`] の受理条件と [`acl_writer_marks_with_function_ddl`] の閉じる条件が同じ式を使う（1 か所）。
fn acl_writer_marks(txn: &SessionTransaction<'_>) -> bool {
    txn.ddl_acl_writer_marks()
}

/// 結線済みの `RENAME TO` を積んだ Tx で、権限ゲートの ACL の読み取り元にする共有 write txn（Issue #3782）。
/// ACL は名前がキーで、改名は write txn 上で ACL・所有者を新名へ付け替える。確定済みカタログを引くと新名の ACL が無く、
/// 古い名前の ACL が別の表へ残るため、判定は write txn で行う。権限・ポリシー・関数の DDL（`guarded`・関数 DDL）、
/// SCHEMA の DDL、`removed` と同居する Tx には渡さない（それらは後続文を固定文言の `0A000` で閉じる）。
pub(super) fn renamed_acl_writer<'t>(
    txn: &'t SessionTransaction<'_>,
) -> Option<&'t redb::WriteTransaction> {
    let wired = txn.status() == crate::sql::transaction::TransactionStatus::InTransaction
        && acl_writer_marks(txn)
        && !txn.ddl_removed()
        && guarded_marks_all_wired(txn)
        && !txn.ddl_schema_changed();
    if wired {
        txn.write_txn()
    } else {
        None
    }
}

/// 関係の作成が、同じ Tx で消した（改名で空けた）確定済みの名前の取り直しか、その受理の区分（Issue #4335）。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NameRetake {
    /// 取り直さない。
    None,
    /// 取り直すが、作り直しとして write txn で解決できる（`recreated`）。
    Wired,
    /// SCHEMA 配下の取り直し（`removed`）。
    Strict,
}

/// 結線済みの形の ACL の読み取り元（Issue #4039）。[`acl_source_for_txn`] が先に引く（関数 EXECUTE の拒否集合は
/// [`function_acl_source_for_txn`]）。結線済みの改名・列の改名／DROP・作り直し
/// （[`renamed_acl_writer`]）と、USAGE・権限・ロール・所有者の DDL だけの Tx（`ddl_acl_writer_wired`。Issue #4151）は
/// [`AclSource::Writer`]。それ以外は `None`（DDL 済みの Tx の読み取り元は [`acl_source_for_txn`] が
/// [`AclSource::WriterGuarded`] として決める）。
pub(super) fn acl_source_for_wired_txn<'t>(
    txn: &'t SessionTransaction<'_>,
) -> Option<crate::sql::privilege_gate::read::AclSource<'t>> {
    use crate::sql::privilege_gate::read::AclSource;
    if let Some(w) = renamed_acl_writer(txn) {
        return Some(AclSource::Writer(w));
    }
    if txn.status() == crate::sql::transaction::TransactionStatus::InTransaction
        && txn.ddl_acl_writer_wired()
        && txn.guarded_wiring().is_some_and(|w| w.is_clean())
    {
        txn.write_txn().map(AclSource::Writer)
    } else {
        None
    }
}

/// 関数 EXECUTE の拒否集合の読み取り元。DDL 済みの Tx では必ず write txn から引き、確定済みの ACL へ落とさない
/// （同じ Tx の `REVOKE EXECUTE`・`DROP FUNCTION` の後に古い ACL で通さない）。`None` は DDL を積んでいない Tx。
pub(super) fn function_acl_source_for_txn<'t>(
    txn: &'t SessionTransaction<'_>,
) -> Option<crate::sql::privilege_gate::read::AclSource<'t>> {
    acl_source_for_txn(txn).or_else(|| {
        // 関数 DDL だけの Tx は関係の DDL の印を持たないため、別に引く。
        (txn.status() == crate::sql::transaction::TransactionStatus::InTransaction
            && txn.has_function_ddl())
        .then(|| txn.write_txn())
        .flatten()
        .map(crate::sql::privilege_gate::read::AclSource::Writer)
    })
}

/// 簡易クエリ・`COPY`・拡張クエリ（Parse・Describe(S)・Bind・Execute 前の再検査・USAGE の再検査・同一性の照会）の、DDL 済みの Tx の
/// 読み取り元（Issue #4343・#4344）。[`acl_source_for_wired_txn`] が `Some` ならそれ。それ以外の DDL 済みの Tx（write txn あり）は
/// [`AclSource::WriterGuarded`]（write txn で判定し、同じ Tx で作った関係への参照だけ従来どおり `42P01`。確定済みカタログは
/// 存在の照合にだけ使い、受理には使わない）。DDL を積んでいない Tx・write txn 未取得・`Failed` は `None`。
pub(super) fn acl_source_for_txn<'t>(
    txn: &'t SessionTransaction<'_>,
) -> Option<crate::sql::privilege_gate::read::AclSource<'t>> {
    use crate::sql::privilege_gate::read::AclSource;
    if let Some(src) = acl_source_for_wired_txn(txn) {
        return Some(src);
    }
    if txn.status() == crate::sql::transaction::TransactionStatus::InTransaction && txn.has_ddl() {
        txn.write_txn().map(AclSource::WriterGuarded)
    } else {
        None
    }
}

/// `COPY` の拒否の固定文言（名前・存在・件数を含めない）。[`check_post_ddl_copy`] が使う。
const POST_DDL_COPY_UNSUPPORTED: &str =
    "this statement is not supported after DDL inside a transaction block yet";

/// DDL を積んだ Tx で、読み取り文 `stmt` を write txn 上で束縛・評価してよい形か（Issue #3548）。最上位の読み取りと、
/// `INSERT ... SELECT` の内側 SELECT が同じ判定を共有する（判定を 2 か所に持たない）。許可するのは `USING PLAN`
/// を持たない `Select`・`Aggregate`・`Scan`・`Join`・`SetOperation` と、ルーチンを呼ばない `ConstSelect`。
/// それ以外（評価後射影形ビュー・集合返却関数・matview・ルーチン呼び出し・`USING PLAN`）は
/// 確定済みカタログや独自の read txn を読むため `false`（受け皿は #3533）。具体化 CTE・再帰 CTE は最上位だけが
/// [`post_ddl_top_level_read_allowed`] で受理する（#3776）。`removed`・`schema_changed` の判定は
/// 呼び出し元が行う。
pub(super) fn post_ddl_read_allowed(session: &SessionState, stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(v) => v.using_plan().is_none(),
        // Issue #4280: 採番付きの `Scan` は書き込み（カーソル更新）を伴うため、読み取りとして素通りさせない
        // （受理は `check_post_ddl_statement` の専用腕だけ）。
        Statement::Scan(v) => !crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()),
        Statement::Aggregate(_) | Statement::Join(_) | Statement::SetOperation(_) => true,
        Statement::ConstSelect(v) => !crate::sql::const_select::calls_routine(v, session.udfs()),
        _ => false,
    }
}

/// DDL を積んだ Tx の `INSERT ... SELECT` の内側 SELECT が、本体の段へ進んでよい形か（Issue #3695。SQL-80 のポインタ）。
/// 最上位の読み取りと共有する [`post_ddl_read_allowed`] に、内側専用の形を足したもの。最上位の読み取りには使わない
/// （ここで通す形を最上位へ開かない。副作用で開くと範囲外の経路が fail-open になる）。足す形:
/// - ルーチンを呼ぶ `ConstSelect`: 本体の段（`const_select::run`）が、DDL を積んでいない Tx と同じ `0A000`
///   （`calling a LANGUAGE sql or plpgsql function is not supported in this context`）で拒否する。束縛は型検査だけで
///   本体を評価しないため、書き込み・台帳・監査は残らない。ゲートの固定文言ではなく、オラクルと同じ文言にそろえる。
/// - matview の葉: 実行段（`matview::execute_read`）が write txn 上の実体を、読み手の文脈の行だけで読む。
/// - 組み込みの `generate_series` を FROM に置く形: 行源が純粋でカタログに触れない。
///
/// 列挙した形だけ `true` にし、新しい variant は `false`（fail-closed）に倒す。
fn post_ddl_insert_select_inner_allowed(session: &SessionState, stmt: &Statement) -> bool {
    match stmt {
        Statement::ConstSelect(_) => true,
        // matview の葉（`origin: View` の本文が `MaterializedView` のもの）と、集計 SELECT に窓関数をかける経路
        // （`GroupedWindow`。本文が許可する形のとき）。評価後射影形ビュー（本文が `Scan`・`Aggregate` 等）は、解析の段の
        // 重ね見のゲート（`Storage::view_definition`）が先に拒否するためここへ届かないが、届いても `false` に倒す。
        Statement::BufferedView(v) => match (v.origin, v.body.as_ref()) {
            (BufferedOrigin::View, body) => post_ddl_view_body_allowed(session, body),
            (BufferedOrigin::GroupedWindow, body) => post_ddl_read_allowed(session, body),
            // 組み込みの整数 `generate_series`（カタログ・記憶域に触れない純粋な行源）。同名のルーチンが
            // 解決された場合は実行段が固定文言の `0A000` で拒否する。
            (BufferedOrigin::FunctionScan, Statement::FunctionScan(scan)) => {
                crate::sql::function_scan::is_series_name(&scan.name)
            }
            _ => false,
        },
        other => post_ddl_read_allowed(session, other),
    }
}

/// 評価後射影形ビュー（`BufferedView` の origin `View`）の本文を、DDL を積んだ Tx で write txn 上に評価してよい形か
/// （Issue #3769）。matview の葉と、最上位の読み取りと同じ判定（[`post_ddl_read_allowed`]）を通る本文だけ受理する。
/// ビューを重ねた本文（本文自体が `BufferedView`）は `false`（fail-closed）。
fn post_ddl_view_body_allowed(session: &SessionState, body: &Statement) -> bool {
    matches!(body, Statement::MaterializedView(_)) || post_ddl_read_allowed(session, body)
}

/// DDL を積んだ Tx の CTAS の内側の問い合わせが、本体の段へ進んでよい形か（Issue #3860）。`INSERT ... SELECT` の内側
/// （[`post_ddl_insert_select_inner_allowed`]）と判定を共有し、2 か所に持たない。違いは 1 つだけで、ルーチンを呼ぶ
/// `ConstSelect` は拒否する（CTAS の投入は `INSERT ... SELECT` の本体段と別の経路で評価するため、本体段の拒否に
/// 頼れない。DDL を積んだ Tx ではルーチンを呼ばない決定〔#3854〕に沿う）。文言は固定で、対象の名前・存在を含めない。
/// 入口（`core/txn_ctas.rs`）が内側の検証の後・DDL の印の前に呼ぶ。`schema_changed` は SCHEMA の DDL を積んだ Tx か、
/// `calls_schema_fn` は内側が `current_schema` 系の呼び出しを含むか。
pub(super) fn check_post_ddl_ctas_inner(
    session: &SessionState,
    stmt: &Statement,
    schema_changed: bool,
    calls_schema_fn: bool,
) -> Result<(), SqlSurfaceError> {
    let allowed = match stmt {
        // SCHEMA の DDL を積んだ Tx は、`current_schema()`・`current_schemas()` を含む定数 SELECT も拒否する（`INSERT ... SELECT` と同じ）。
        Statement::ConstSelect(v) => {
            !(schema_changed && crate::sql::const_select::uses_schema_fn(v))
                && !crate::sql::const_select::calls_routine(v, session.udfs())
                && post_ddl_insert_select_inner_allowed(session, stmt)
        }
        other => {
            !(schema_changed && calls_schema_fn)
                && post_ddl_insert_select_inner_allowed(session, other)
        }
    };
    if allowed {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after DDL inside a transaction block yet",
        ))
    }
}

/// DDL を積んだ Tx で、内側に採番を持つ CTAS を受理してよいか。採番側の条件を満たし、SCHEMA の DDL を積んで
/// いないこと。マテリアライズドビューの本文には使わない（[`check_post_ddl_ctas_inner`] が閉じる）。
pub(super) fn check_post_ddl_numbering_ctas(
    txn: &SessionTransaction<'_>,
) -> Result<(), SqlSurfaceError> {
    if post_ddl_sequence_state_allowed(txn) && !txn.ddl_schema_changed() {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after DDL inside a transaction block yet",
        ))
    }
}

/// DDL を積んだ Tx の `DECLARE` の内側の問い合わせが、write txn で評価してよい形か（Issue #4337）。
/// 最上位の読み取りと同じ判定を再利用する。入口（`core.rs` の `declare_cursor_rows`）が、内側の検証の後・
/// 実行と登録の前に呼ぶ。文言は固定で、対象の名前・存在を含めない。
pub(super) fn check_post_ddl_cursor_inner(
    session: &SessionState,
    inner: &Statement,
) -> Result<(), SqlSurfaceError> {
    if !is_session_variable_statement(inner) && post_ddl_top_level_read_allowed(session, inner) {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after DDL inside a transaction block yet",
        ))
    }
}

/// 最上位の読み取り文用の判定（Issue #3743）。[`post_ddl_read_allowed`] に加え、`USING PLAN` を伴う `SELECT` も
/// 受理する（実行本体 `run_using_plan_select` が表スキーマ・世代の照合・辞書・行を同じ Tx の write txn から読むため。
/// 設計記録 explicit-transaction.md の V5）。`INSERT ... SELECT` の内側（[`post_ddl_insert_select_inner_allowed`]）には
/// 使わず、内側の `USING PLAN` は構文の段で autocommit と同じ意図的な拒否のまま（`docs/design/insert-select.md`）。
fn post_ddl_top_level_read_allowed(session: &SessionState, stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(v) if v.using_plan().is_some() => true,
        // Issue #3776: 具体化経路・再帰 CTE。`INSERT ... SELECT` の内側には開かない（本関数は最上位専用）。
        Statement::BufferedView(v) => {
            post_ddl_materialized_cte_allowed(v)
                || post_ddl_expanded_derived_allowed(session, v)
                || (matches!(
                    v.origin,
                    BufferedOrigin::SelectSrf | BufferedOrigin::JoinWindow
                ) && post_ddl_read_allowed(session, v.body.as_ref()))
                || (matches!(v.origin, BufferedOrigin::View)
                    && post_ddl_view_body_allowed(session, v.body.as_ref()))
        }
        other => post_ddl_read_allowed(session, other),
    }
}

/// DDL を積んだ Tx で、刻印（Tx の版）を持たない文・版が食い違う文を実行してよいか判定する安全弁
/// （SQL-80・Issue #3313。V7。Issue #3551 で受理範囲を狭めた）。公開入口 `execute_parsed_in_txn` が渡す生の
/// [`ParsedSql`]（照合の根拠を持たない文）と、Bind の後に同じ Tx で DDL・`ROLLBACK TO` を挟んだ portal、DDL 済みの
/// Tx で ACL の照会が要る主体の文（Issue #3744）は、同じ Tx で変更した表のスキーマと食い違いうるため、
/// DDL・Tx 制御・`SET`/`SHOW` だけを許す。照合できた文（Tx の版が現在と一致する準備済み文）は本関数を通らず、
/// `check_post_ddl_statement` が簡易クエリと同じ受理範囲で判定する。
///
/// `force` が偽なら、DDL を積んでいない Tx では何もしない。真なら（版が食い違う portal）DDL の有無に関わらず判定する。
/// 永続側を包んだ文（`SessionRouted`）は中身で判定する。
pub(super) fn check_extended_execute_after_ddl(
    txn: &SessionTransaction<'_>,
    parsed: &ParsedSql,
    force: bool,
) -> Result<(), SqlSurfaceError> {
    if !force && !txn.has_ddl() {
        return Ok(());
    }
    // Issue #3314: Tx 内で禁じる文（分割実行。SQL-32）の `25001` は、DDL 後の `0A000` より先に返す。
    // ここでは素通りさせ、`execute_parsed_in_txn_inner` の既存の `25001` 判定へ到達させる。
    if super::is_partitioned_write(parsed) {
        return Ok(());
    }
    let schema_changed = txn.ddl_schema_changed();
    let inner = match parsed {
        ParsedSql::SessionRouted(routed) if routed.is_persistent() => routed.inner(),
        other => other,
    };
    if schema_changed {
        let allowed = match inner {
            ParsedSql::CreateSchema(_)
            | ParsedSql::DropSchema(_)
            | ParsedSql::AlterSchema(_)
            | ParsedSql::Transaction(_)
            | ParsedSql::SetTransaction(_)
            | ParsedSql::SetConstraints(_) => true,
            ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
            _ => false,
        };
        return if allowed {
            Ok(())
        } else {
            Err(SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported after SCHEMA DDL inside a transaction block yet",
            ))
        };
    }
    // Issue #3607: この Tx で SCHEMA 配下の関係を作った後は、拡張クエリの Bind が名前を確定済みカタログで
    // 再解決する（同じ Tx の重ね見を見ない）ため、未修飾名が `public` の同名の表へ解決されて別の表を変えうる。
    // Tx 制御・セッション変数の `SET`/`SHOW` 以外を固定文言の `0A000` にする（fail-closed。受け皿は #3533）。
    if txn.ddl_schema_relations_created() {
        let allowed = match inner {
            ParsedSql::Transaction(_)
            | ParsedSql::SetTransaction(_)
            | ParsedSql::SetConstraints(_) => true,
            ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
            _ => false,
        };
        return if allowed {
            Ok(())
        } else {
            Err(SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported after creating a relation inside a schema in a transaction block yet",
            ))
        };
    }
    // 照合の根拠が無い文は、同じ Tx で SCHEMA 配下の ENUM 型を作った後の ENUM 型つき `ALTER TABLE` を閉じる
    // （型名が確定済みカタログで書き換わっていて、同名の別の型を指しうる。固定文言。名前・存在を含めない）。
    if txn.ddl_schema_types_created() {
        if let ParsedSql::AlterTable(stmt) = inner {
            if alter_table_uses_enum_type(stmt) {
                return Err(SqlSurfaceError::transaction_feature_not_supported(
                    "ALTER TABLE with an ENUM column type is not supported after creating a type inside a schema in a transaction block yet",
                ));
            }
        }
    }
    // SCHEMA 配下の名前が消えた・変わった後は、Parse 時の解決が別の関係を指しうるため閉じる。
    if txn.ddl_schema_relation_names_changed() {
        return check_stale_after_schema_names_changed(inner);
    }
    let allowed = match inner {
        ParsedSql::CreateTable(_)
        | ParsedSql::DropTable(_)
        | ParsedSql::AlterTable(_)
        | ParsedSql::CreateIndex(_)
        | ParsedSql::DropIndex(_) => !schema_changed,
        ParsedSql::CreateSchema(_)
        | ParsedSql::DropSchema(_)
        | ParsedSql::AlterSchema(_)
        | ParsedSql::Transaction(_)
        | ParsedSql::SetTransaction(_)
        | ParsedSql::SetConstraints(_) => true,
        // Issue #3315: VIEW・SEQUENCE・ENUM 型の DDL（SCHEMA の DDL を積んだ後は拒否）。
        ParsedSql::CreateView(_)
        | ParsedSql::DropView(_)
        | ParsedSql::CreateSequence(_)
        | ParsedSql::DropSequence(_)
        | ParsedSql::AlterSequence(_)
        | ParsedSql::CreateType(_)
        | ParsedSql::DropType(_) => !schema_changed,
        ParsedSql::Statement(stmt) => is_session_variable_statement(stmt),
        other => is_security_ddl(other),
    };
    if allowed {
        Ok(())
    } else {
        Err(SqlSurfaceError::transaction_feature_not_supported(
            "this statement is not supported after DDL inside a transaction block yet",
        ))
    }
}

/// 拡張クエリが DDL 済みの Tx で ACL の照会を要する主体か（Issue #3744。判定を 1 か所に寄せる）。
/// [`Principal::needs_acl_lookup`]（束縛済みで所有者相当でない）と同じ軸で、現在のセッションから毎回導く
/// （`SET ROLE` の後の主体を反映する。運用者権限と初期ロールの全権限は `SET ROLE` の間、所有者相当から外れる）。
pub(super) fn extended_after_ddl_needs_acl(session: &SessionState) -> bool {
    Principal::from_session(session).needs_acl_lookup()
}

/// 拡張クエリの Execute の入口が、Bind 時に解決した準備済み文を持つ portal を DDL 済みの Tx で実行してよいか
/// 判定する共通ゲート（Issue #3551・#3723。SQL-80 のポインタ）。`EngineCore::execute_prepared_in_txn_unscrubbed`
/// （通常の文）と `EngineCore::arm_copy_target`（wire-server が横取りする `COPY` の portal）が同じ判定を共有する
/// （判定を 2 か所に持たない）。
///
/// 次のいずれかなら、`check_extended_execute_after_ddl`（DDL・Tx 制御・`SET`/`SHOW` 以外を拒否）へ通す。
/// - 版の食い違い: Bind 時の Tx の版が現在と違う（Bind の後に同じ Tx で DDL・`ROLLBACK TO` があった）。準備済み文を
///   持たない portal（`prepared` が `None`）は、DDL 済みの Tx では食い違いとみなす（fail-closed）。
/// - 版が一致する portal は、SCHEMA 配下の関係を作った Tx でも閉じない（Issue #4033。Parse・Bind・Describe が write txn と
///   重ね見で解決するため。受理の範囲は [`check_post_ddl_statement`]）。
///
/// 拒否の文言は、一時表の経路の文の版の食い違い・Bind し直しを促す版の食い違い・元の判定の 3 種。
///
/// 上の判定を通った portal にも、簡易クエリ専用の形（[`check_simple_query_only_after_ddl`]。
/// Issue #3718）の拒否を最後に適用する。
pub(super) fn check_prepared_portal_after_ddl(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    prepared: Option<&super::PreparedSql>,
    parsed: &ParsedSql,
) -> Result<(), SqlSurfaceError> {
    check_prepared_portal_after_ddl_inner(session, txn, prepared, parsed)?;
    check_simple_query_only_after_ddl(session, txn, parsed)
}

/// トークン列が SEQUENCE の関数（`nextval`・`currval`・`setval`・`lastval`）を呼ぶか。
pub(super) fn uses_sequence_function(tokens: &[crate::sql::lexer::Token]) -> bool {
    use crate::sql::lexer::Token;
    tokens.windows(2).any(|w| {
        matches!(w, [Token::Ident(name), Token::Punct('(')]
            if ["nextval", "currval", "setval", "lastval"]
                .iter()
                .any(|k| name.eq_ignore_ascii_case(k)))
    })
}

/// DDL 済みの Tx で受理しない一時表の文の固定の拒否（`0A000`）。
fn temp_after_ddl_unsupported() -> SqlSurfaceError {
    SqlSurfaceError::transaction_feature_not_supported(
        "statements using temporary tables are not supported after DDL inside a transaction block yet",
    )
}

/// [`check_prepared_portal_after_ddl`] の版・ACL・SCHEMA 配下の関係の判定本体。
fn check_prepared_portal_after_ddl_inner(
    session: &SessionState,
    txn: &SessionTransaction<'_>,
    prepared: Option<&super::PreparedSql>,
    parsed: &ParsedSql,
) -> Result<(), SqlSurfaceError> {
    // 一時コアだけで完結する文と一時表の結合 DML は、版の食い違い（一時表の経路は版を刻まない）とはみなさない。
    // 結合 DML は UDF を呼んでも除外する（EXECUTE 権限は `function_acl_source_for_txn` が write txn から引く）。
    // 後続文ゲートの判定は Execute 本体にも残る。
    let stale = match prepared {
        Some(p) => {
            p.catalog_view != txn.catalog_view()
                && !(matches!(p.route, super::temp_route::PreparedRoute::Temp(_))
                    && (super::temp_route::is_self_contained_temp(parsed, session)
                        || is_temp_joined_dml(parsed)))
        }
        None => txn.has_ddl(),
    };
    // Bind が DDL より前の portal は `#` キーが DDL 前の解決のままのため、権限系 DDL を拒否する（P0）。
    if stale
        && txn.has_relation_ddl()
        && !super::txn_security_ddl::security_ddl_relation_keys(parsed.peel_session_route())
            .is_empty()
    {
        return Err(SqlSurfaceError::transaction_feature_not_supported(
            "the portal was bound before DDL in this transaction; bind it again",
        ));
    }
    // 版が一致する portal は、Parse・Bind・Describe が簡易クエリと同じ読み取り源（write txn と重ね見）で解決済みのため、
    // SCHEMA 配下の関係の作成だけでは閉じない（受理の範囲は `check_post_ddl_statement` が簡易クエリと共有する。Issue #4033）。
    // SCHEMA 配下の関係を作った Tx では、SEQUENCE の関数を持つ文を閉じたままにする
    // （`public` の同名の SEQUENCE を進める fail-open を防ぐ。意図的な拒否）。
    let sequence_call_after_creation = (txn.ddl_schema_relations_created()
        || txn.ddl_schema_added_then_populated())
        && prepared.is_some_and(|p| uses_sequence_function(&p.tokens));
    if !(stale || sequence_call_after_creation) {
        return Ok(());
    }
    match check_extended_execute_after_ddl(txn, parsed, true) {
        Ok(()) => Ok(()),
        Err(e) => Err(
            if stale
                && prepared
                    .is_some_and(|p| !matches!(p.route, super::temp_route::PreparedRoute::Plain))
            {
                // 一時表の経路の文は版を刻まない（版は常に `None`）ため、DDL 済みの Tx では再 Bind しても
                // 版が一致しない。一時コアだけで完結しない文（UDF を呼ぶ形など）は受理せず拒否する
                // （fail-closed。受け皿は #3533）。
                temp_after_ddl_unsupported()
            } else if stale {
                // Bind 済み portal は再計画せず拒否する（PG17 も再計画しない。意図的な差。`docs/design/explicit-transaction.md` の「#3822 の実装記録」）。
                SqlSurfaceError::transaction_feature_not_supported(
                    "the portal was bound before DDL in this transaction; bind it again",
                )
            } else {
                e
            },
        ),
    }
}

/// 非永続の振り分けで包まれた `UPDATE ... FROM`・`DELETE ... USING` か（版の照合の除外対象）。
fn is_temp_joined_dml(parsed: &ParsedSql) -> bool {
    matches!(parsed, ParsedSql::SessionRouted(r) if !r.is_persistent())
        && matches!(
            parsed.peel_session_route(),
            ParsedSql::UpdateFrom(_) | ParsedSql::DeleteUsing(_)
        )
}

/// `ALTER TABLE` が列を DROP するアクションを含むか（単独・複数アクション。Issue #4208）。
/// ACL の読み取り元を write txn へ切り替える印（`column_dropped`）を立てる判定の唯一の式。
fn alter_drops_column(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> bool {
    use crate::sql::allowlist::ValidatedAlterTable as V;
    match stmt {
        V::DropColumn(_) => true,
        V::Multiple(m) => m.actions.iter().any(|a| matches!(a, V::DropColumn(_))),
        _ => false,
    }
}

/// `ALTER TABLE` が追加する SERIAL・IDENTITY 列の名前（単独・複数アクション。Issue #3741）。
fn added_sequence_columns(stmt: &crate::sql::allowlist::ValidatedAlterTable) -> Vec<&str> {
    use crate::sql::allowlist::ValidatedAlterTable as V;
    match stmt {
        V::AddColumn(a) if a.serial.is_some() || a.identity.is_some() => {
            vec![a.column_name.as_str()]
        }
        V::Multiple(m) => m
            .actions
            .iter()
            .filter_map(|act| match act {
                V::AddColumn(a) if a.serial.is_some() || a.identity.is_some() => {
                    Some(a.column_name.as_str())
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

impl EngineCore {
    /// `stmt` が単独の `RENAME TO` で、改名先のキーが確定済みカタログの関係にも SEQUENCE にも無いか（Issue #3782）。
    /// 偽（`RENAME TO` 以外・改名先が確定済みカタログに在る入れ替え・元の名前への戻し・消した名前への改名）は
    /// 厳格側（`removed`）に倒す。判定はカタログだけで行い、行・テナントのデータに依存しない。失敗は固定文言の内部エラー。
    fn rename_target_is_fresh(
        &self,
        stmt: &crate::sql::allowlist::ValidatedAlterTable,
        table_key: &str,
    ) -> Result<bool, SqlSurfaceError> {
        let crate::sql::allowlist::ValidatedAlterTable::RenameTable(r) = stmt else {
            return Ok(false);
        };
        let key = crate::catalog::namespace::sibling_key(table_key, &r.new_table_name)
            .map_err(|_| internal())?;
        self.target_key_is_fresh(&key)
    }

    /// `key` が確定済みカタログの関係にも SEQUENCE にも無いか（[`Self::rename_target_is_fresh`] と SEQUENCE の改名が共有）。
    pub(super) fn target_key_is_fresh(&self, key: &str) -> Result<bool, SqlSurfaceError> {
        let relation = self
            .storage
            .relation_name_exists(key)
            .map_err(|_| internal())?;
        let sequence = self
            .storage
            .sequence_name_exists(key)
            .map_err(|_| internal())?;
        Ok(!relation && !sequence)
    }

    /// 関係の作成が、同じ Tx で `DROP` した名前の再利用か（Issue #3549）。`dropped` の Tx に限り、作った関係のキーが
    /// 確定済みカタログに在るか（= 確定済みの関係を消して作り直した）を点引きで判定する。判定はカタログだけで行い、
    /// 行・テナントのデータに依存しない。読み取りの失敗は固定文言の内部エラー（fail-closed）。
    pub(super) fn reuses_dropped_name(
        &self,
        txn: &SessionTransaction<'_>,
        key: &str,
    ) -> Result<bool, SqlSurfaceError> {
        if !txn.ddl_dropped() {
            return Ok(false);
        }
        // SEQUENCE は `relation_name_exists` の名前空間に含まれないため別に引く（`DROP SEQUENCE` を `dropped`
        // で受理する Issue #3779 の取り直しの検出）。
        let exists = self
            .storage
            .relation_name_exists(key)
            .map_err(|_| internal())?;
        if exists {
            return Ok(true);
        }
        self.storage
            .sequence_name_exists(key)
            .map_err(|_| internal())
    }

    /// `key` の関係の作成が取り直し（[`Self::reuses_dropped_name`]）かを区分する。前の種類と改名の有無は問わず、
    /// SCHEMA 配下だけを [`NameRetake::Strict`] にする。読み取りの失敗は固定文言の内部エラー（fail-closed）。
    pub(super) fn classify_retake(
        &self,
        txn: &SessionTransaction<'_>,
        key: &str,
        in_schema: bool,
    ) -> Result<NameRetake, SqlSurfaceError> {
        Ok(if !self.reuses_dropped_name(txn, key)? {
            NameRetake::None
        } else if in_schema {
            NameRetake::Strict
        } else {
            NameRetake::Wired
        })
    }

    /// `CREATE TABLE`・`ADD COLUMN` が自動命名した暗黙 SEQUENCE（SERIAL・IDENTITY）の名前の取り直しを区分する
    /// （Issue #3741・#3785）。`dropped` の Tx に限り、本体成功後の write txn から対象列（`only_columns` が `Some` なら
    /// その列だけ）の暗黙 SEQUENCE 名を所有者で引く。UNIQUE・PRIMARY KEY の自動名は関係の名前空間に載らないため対象外。
    /// 読み取りの失敗は固定文言の内部エラー（fail-closed）。
    pub(super) fn auto_names_reuse_dropped(
        &self,
        txn: &SessionTransaction<'_>,
        table_key: &str,
        only_columns: Option<&[&str]>,
    ) -> Result<NameRetake, SqlSurfaceError> {
        if !txn.ddl_dropped() {
            return Ok(NameRetake::None);
        }
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        // 最終スキーマの DEFAULT ではなく所有者で引く（同じ文の `DROP DEFAULT`・`SET DEFAULT` で DEFAULT が
        // 消えても暗黙 SEQUENCE は残るため）。
        let names = crate::catalog::sequence::owned_sequence_names_in_txn(
            write_txn,
            table_key,
            only_columns,
        )
        .map_err(|e| match e {
            // 中断（文の期限・切断）は内部エラーに潰さず 57014 のまま返す（呼び出し元が Tx を `Failed` にする）。
            crate::catalog::CatalogError::Interrupted(reason) => {
                SqlSurfaceError::QueryCanceled { reason }
            }
            _ => internal(),
        })?;
        let in_schema = is_schema_key(table_key);
        let mut result = NameRetake::None;
        for seq in &names {
            match self.classify_retake(txn, seq, in_schema)? {
                NameRetake::None => {}
                NameRetake::Wired => result = NameRetake::Wired,
                NameRetake::Strict => return Ok(NameRetake::Strict),
            }
        }
        Ok(result)
    }

    /// 明示・暗黙 Tx の表・索引の DDL を、Tx の共有 write txn へ積む（`execute_in_active_txn_inner` の
    /// `CreateTable`・`DropTable`・`AlterTable`・`CreateIndex`・`DropIndex` の腕から呼ばれる）。
    /// 判定順・失敗時の Tx の遷移はモジュールドキュメントのとおり。呼び出し元が `Err` で Tx を `Failed` にする。
    ///
    /// Issue #3314: 本体の前に Tx の持続時間上限の期限を張り（writer の待機と既存行の走査ループの確認点が
    /// 打ち切る。`statement_timeout` との早い方が勝つ）、Tx の期限で打ち切られた場合は復帰不可の `Failed` と
    /// `54000` にする（文の開始時点の上限超過と同じ契約）。確認点はすべて commit 前にあるため副作用は残らない。
    pub(super) fn execute_table_ddl_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        let deadline = match txn.duration_deadline() {
            Ok(d) => d,
            Err(e) => {
                txn.fail_unrecoverable();
                return Err(e);
            }
        };
        let guard = deadline.map(crate::interrupt::DeadlineScope::install);
        let result = self.execute_table_ddl_in_txn_inner(ctx, session, txn, parsed);
        drop(guard);
        match result {
            Err(SqlSurfaceError::QueryCanceled {
                reason: crate::interrupt::InterruptReason::StatementTimeout,
            }) if txn.duration_exceeded() => Err(txn.fail_duration_exceeded()),
            other => other,
        }
    }

    /// 内部キー（`#<id>.<name>`）の SCHEMA が、この Tx で新しく足したものか（確定済みカタログに無いか。Issue #3749）。
    /// SCHEMA ID は再利用されず、writer を持つ間は他セッションが commit できないため、確定済みカタログに ID が
    /// 無ければこの Tx の追加と判定できる。読み取りの失敗は fail-closed（`internal`）で返す。
    pub(super) fn schema_key_added_in_txn(&self, key: &str) -> Result<bool, SqlSurfaceError> {
        if !is_schema_key(key) {
            return Ok(false);
        }
        use redb::ReadableDatabase;
        let read = self.storage.db().begin_read().map_err(|_| internal())?;
        match crate::catalog::namespace::ensure_key_schema_alive_in_txn(&read, key) {
            Ok(()) => Ok(false),
            Err(crate::catalog::CatalogError::TableNotFound(_)) => Ok(true),
            Err(_) => Err(internal()),
        }
    }

    /// SCHEMA 配下の関係の作成先を、Tx の共有 write txn 上で判定し直す（Issue #3607。`require_creation_target` は
    /// 確定済みカタログを読むため、同じ Tx の `GRANT`・`REVOKE` や別セッションの確定を見落とす）。
    /// [`Self::recheck_schema_target_in_write_txn`] に USAGE と CREATE を要求し、不在を作成系の写像にした薄い包み。
    pub(super) fn recheck_schema_creation_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        relation_key: &str,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_schema_target_in_write_txn(
            ctx,
            session,
            write_txn,
            relation_key,
            SchemaTargetRecheck {
                require_create: true,
                missing: crate::sql::ddl::map_create_table_catalog_error,
            },
        )
    }

    /// SCHEMA 配下の関係を対象にする DDL の SCHEMA の生存・権限を、Tx の共有 write txn 上で判定し直す共通関数
    /// （Issue #3725。作成系〔表・型〕と索引 DDL が共有する）。順序は生存確認（不在は `req.missing` の写像）→ USAGE →
    /// （`req.require_create` のときだけ）CREATE。ACL は自テナントの行だけを引く。権限を持たない束縛ロールは `42501`。
    /// 所有者ゲートは持たない（autocommit の表・型・索引 DDL も DDL 権限だけを要求し、所有者要件を足すと権限を
    /// 縮める・広げるため）。失敗は DDL の印を立てる前に返るため、`ROLLBACK TO` で戻れる。
    /// 占有の前の事前判定（`writer_precheck`。Issue #4675）は、確定済みスナップショットを `src` に渡す。
    pub(super) fn recheck_schema_target_in_write_txn<R: crate::storage::read_source::ReadSource>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        src: &R,
        relation_key: &str,
        req: SchemaTargetRecheck,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        let Ok(RelationKey::InSchema { schema_id, .. }) = RelationKey::parse(relation_key) else {
            return Err(internal());
        };
        crate::catalog::namespace::ensure_key_schema_alive_in_txn(src, relation_key)
            .map_err(req.missing)?;
        let lookup = |role: u64| {
            crate::catalog::privilege::schema_privileges_in_txn(
                src,
                ctx.tenant_id(),
                schema_id,
                &[role],
            )
            .map_err(crate::catalog::table_lookup_error)
        };
        crate::sql::schema_privilege::check_schema_usage(session, &lookup)?;
        if req.require_create {
            crate::sql::schema_privilege::check_schema_create(session, &lookup)?;
        }
        Ok(())
    }

    /// `ALTER TABLE ... SET SCHEMA` の移動先の再判定。生存と CREATE だけを見る（USAGE は要求しない。autocommit の
    /// `check_create` と同じ契約）。不在は権限判定より先に写像する（権限の有無が存在オラクルにならない）。
    pub(super) fn recheck_set_schema_target_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        relation_key: &str,
        schema_id: u64,
    ) -> Result<(), SqlSurfaceError> {
        crate::catalog::namespace::ensure_key_schema_alive_in_txn(write_txn, relation_key)
            .map_err(map_set_schema_target_missing)?;
        let lookup = |role: u64| {
            crate::catalog::privilege::schema_privileges_in_txn(
                write_txn,
                ctx.tenant_id(),
                schema_id,
                &[role],
            )
            .map_err(crate::catalog::table_lookup_error)
        };
        crate::sql::schema_privilege::check_schema_create(session, &lookup)
    }

    /// Tx 内の SCHEMA 配下を含む `DROP TABLE` の事前判定（Issue #3746。`execute_table_ddl_in_txn_inner` の
    /// `DropTable` の腕から、writer 取得後・DDL の印を立てる前に呼ばれる）。何も書かないため、失敗しても
    /// `ROLLBACK TO` で戻れる。SCHEMA ごとの生存・USAGE を
    /// [`Self::recheck_schema_target_in_write_txn`] で判定し直す（所有者ゲートは持たない）。
    ///
    /// SCHEMA の不在は USAGE を判定せずに本体へ渡す（整合したカタログでは消えた SCHEMA の表も消えており、本体の解決が
    /// autocommit と同じ `42P01`／`IF EXISTS` の skip を返す）。不在の SCHEMA の表が write txn に残っていれば不変条件の
    /// 違反として内部エラーにする（fail-closed）。
    fn recheck_drop_table_schemas_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &crate::sql::allowlist::ValidatedDropTable,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        // SCHEMA 配下の内部キーとして読めない名前は解決器の不整合として拒否する（再判定を素通りさせない。fail-closed）。
        if stmt.table_names.iter().any(|n| {
            is_schema_key(n) && !matches!(RelationKey::parse(n), Ok(RelationKey::InSchema { .. }))
        }) {
            return Err(internal());
        }
        for (schema_id, key) in drop_target_schema_keys(&stmt.table_names) {
            match self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                write_txn,
                key,
                SchemaTargetRecheck {
                    require_create: false,
                    missing: map_drop_table_schema_recheck_error,
                },
            ) {
                Ok(()) => {}
                Err(SqlSurfaceError::UndefinedObject { .. }) => {
                    for n in &stmt.table_names {
                        let same = matches!(
                            RelationKey::parse(n),
                            Ok(RelationKey::InSchema { schema_id: id, .. }) if id == schema_id
                        );
                        // 関係名と ENUM 型名は別の名前空間のため、どちらかが残っていれば不変条件の違反（fail-closed）。
                        if same
                            && (crate::catalog::relation_name_exists_in_txn(write_txn, n)
                                .map_err(|_| internal())?
                                || crate::catalog::enum_type_exists_in(write_txn, n)
                                    .map_err(|_| internal())?)
                        {
                            return Err(internal());
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if stmt.behavior == crate::catalog::DropBehavior::Cascade {
            // matview を道連れにする形は、直接の DROP と同じ包含の認可（`42501`）を掛ける（P0）。
            // 包含する構成では読み取りを省く。
            for name in stmt.table_names.iter().filter(|n| is_schema_key(n)) {
                if self.require_matview_targets_covered(ctx, name).is_ok() {
                    continue;
                }
                if self
                    .storage
                    .drop_tables_cascade_reaches_matview_in_txn(
                        write_txn,
                        &stmt.table_names,
                        stmt.if_exists,
                    )
                    .map_err(crate::sql::ddl::map_drop_table_error)?
                {
                    return Err(SqlSurfaceError::InsufficientPrivilege);
                }
                break;
            }
        }
        Ok(())
    }

    /// Tx 内の権限・ポリシー・トリガ・行セキュリティの DDL の対象 SCHEMA を write txn 上で判定し直す（Issue #4028。
    /// SQL-80 のポインタ。`txn_security_ddl.rs` の各腕から、writer 取得後・DDL の印を立てる前に呼ばれる）。
    /// `keys` のうち SCHEMA 配下（`#`）の関係について、SCHEMA ごとに生存と USAGE を
    /// [`Self::recheck_schema_target_in_write_txn`] で判定する（所有者ゲートは持たない）。
    /// 不在の SCHEMA は USAGE を判定せず本体へ渡し、その SCHEMA の関係が write txn に残っていれば内部エラーにする。
    pub(super) fn recheck_security_target_schemas_in_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &SessionTransaction<'_>,
        keys: &[&str],
    ) -> Result<(), SqlSurfaceError> {
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        self.recheck_security_target_schemas(ctx, session, write_txn, keys, |name| {
            crate::catalog::relation_name_exists_in_txn(write_txn, name)
        })
    }

    /// [`Self::recheck_security_target_schemas_in_txn`] の本体。占有の前の事前判定（`writer_precheck`。Issue #4675）も
    /// 同じ判定を確定済みスナップショットの上で行い、何も変えずに終わる `GRANT`／`REVOKE` に検査を省かせない。
    /// `relation_name_exists` は、消えた SCHEMA の関係が残っていないことを確かめる照会（不変条件の検査だけに使う）。
    pub(super) fn recheck_security_target_schemas<R: crate::storage::read_source::ReadSource>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        src: &R,
        keys: &[&str],
        relation_name_exists: impl Fn(&str) -> crate::catalog::Result<bool>,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        let owned: Vec<String> = keys
            .iter()
            .filter(|k| is_schema_key(k))
            .map(|k| (*k).to_string())
            .collect();
        if owned.is_empty() {
            return Ok(());
        }
        for (schema_id, key) in drop_target_schema_keys(&owned) {
            match self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                src,
                key,
                SchemaTargetRecheck {
                    require_create: false,
                    missing: map_security_ddl_schema_recheck_error,
                },
            ) {
                Ok(()) => {}
                Err(SqlSurfaceError::UndefinedObject { .. }) => {
                    for n in &owned {
                        let same = matches!(
                            RelationKey::parse(n),
                            Ok(RelationKey::InSchema { schema_id: id, .. }) if id == schema_id
                        );
                        // 関係名と ENUM 型名は別の名前空間のため、どちらかが残っていれば不変条件の違反（fail-closed）。
                        if same
                            && (relation_name_exists(n).map_err(|_| internal())?
                                || crate::catalog::enum_type_exists_in(src, n)
                                    .map_err(|_| internal())?)
                        {
                            return Err(internal());
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Tx 内の SCHEMA 配下の `CREATE VIEW` の事前判定（Issue #4020。SQL-80・TABLE-27 のポインタ。`CreateView` の腕から、
    /// writer 取得後・DDL の印を立てる前に呼ばれる）。作成先は生存・USAGE・CREATE を、本文が読む別の SCHEMA は
    /// 生存・USAGE を、[`Self::recheck_schema_target_in_write_txn`] で write txn 上で判定し直す（所有者ゲートは持たない）。
    /// 本文の SCHEMA の不在は USAGE を判定せず本体の参照先検証へ渡し、不在の SCHEMA の関係が write txn に残っていれば
    /// 内部エラーにする。本文を解析できないときは拒否側に倒す。何も書かないため `ROLLBACK TO` で戻れる。
    pub(super) fn recheck_create_view_schemas_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &crate::sql::allowlist::ValidatedCreateView,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        let target = stmt.name();
        let target_id = match RelationKey::parse(target) {
            Ok(RelationKey::InSchema { schema_id, .. }) => Some(schema_id),
            _ => None,
        };
        if is_schema_key(target) {
            self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                write_txn,
                target,
                SchemaTargetRecheck {
                    require_create: true,
                    missing: crate::sql::ddl::map_create_view_error,
                },
            )?;
        }
        let mut relations = crate::catalog::view_body_relations(stmt.body_sql()).map_err(|_| {
            SqlSurfaceError::Internal {
                detail: "invalid view definition".to_string(),
            }
        })?;
        relations.push(stmt.base_relation().to_string());
        let owned: Vec<String> = relations.into_iter().filter(|n| is_schema_key(n)).collect();
        if owned
            .iter()
            .any(|n| !matches!(RelationKey::parse(n), Ok(RelationKey::InSchema { .. })))
        {
            return Err(internal());
        }
        for (schema_id, key) in drop_target_schema_keys(&owned) {
            if Some(schema_id) == target_id {
                continue;
            }
            match self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                write_txn,
                key,
                SchemaTargetRecheck {
                    require_create: false,
                    missing: map_view_body_schema_recheck_error,
                },
            ) {
                Ok(()) => {}
                Err(SqlSurfaceError::UndefinedObject { .. }) => {
                    for n in &owned {
                        let same = matches!(
                            RelationKey::parse(n),
                            Ok(RelationKey::InSchema { schema_id: id, .. }) if id == schema_id
                        );
                        // 関係名と ENUM 型名は別の名前空間のため、どちらかが残っていれば不変条件の違反（fail-closed）。
                        if same
                            && (crate::catalog::relation_name_exists_in_txn(write_txn, n)
                                .map_err(|_| internal())?
                                || crate::catalog::enum_type_exists_in(write_txn, n)
                                    .map_err(|_| internal())?)
                        {
                            return Err(internal());
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Tx 内の SCHEMA 配下の `DROP VIEW` の事前判定（Issue #4020。`DropView` の腕から、writer 取得後・DDL の印を
    /// 立てる前に呼ばれる）。SCHEMA の生存・USAGE を [`Self::recheck_schema_target_in_write_txn`] で判定し直す
    /// （所有者ゲートは持たない）。SCHEMA の不在は USAGE を判定せず本体へ渡し（`42P01`／`IF EXISTS` の skip）、ビューが write txn に残っていれば
    /// 内部エラーにする。何も書かないため `ROLLBACK TO` で戻れる。
    pub(super) fn recheck_drop_view_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &crate::sql::allowlist::ValidatedDropView,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        let key = stmt.name();
        if !matches!(RelationKey::parse(key), Ok(RelationKey::InSchema { .. })) {
            return Err(internal());
        }
        match self.recheck_schema_target_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            SchemaTargetRecheck {
                require_create: false,
                missing: map_drop_view_schema_recheck_error,
            },
        ) {
            Ok(()) => {}
            Err(SqlSurfaceError::UndefinedObject { .. }) => {
                if crate::catalog::relation_name_exists_in_txn(write_txn, key)
                    .map_err(|_| internal())?
                {
                    return Err(internal());
                }
                return Ok(());
            }
            Err(e) => return Err(e),
        }
        if stmt.behavior() == crate::catalog::DropBehavior::Cascade
            && self.require_matview_targets_covered(ctx, key).is_err()
            && self
                .storage
                .drop_view_cascade_reaches_matview_in_txn(write_txn, key, stmt.if_exists())
                .map_err(crate::sql::ddl::map_drop_view_error)?
        {
            // matview を道連れにする形は、直接の DROP と同じ包含の認可（`42501`）を掛ける（P0）。
            return Err(SqlSurfaceError::InsufficientPrivilege);
        }
        Ok(())
    }

    /// Tx 内の SCHEMA 配下を含む `DROP MATERIALIZED VIEW` の事前判定（Issue #3703。writer 取得後・DDL の印を立てる前に
    /// 呼ばれる）。SCHEMA 配下の名前ごとに、SCHEMA の生存・USAGE を write txn 上で判定し直す（所有者ゲートは持たない）。
    /// SCHEMA の不在は本体へ渡し（`42P01`／`IF EXISTS` の skip）、関係が write txn に残っていれば内部エラーにする。
    /// 何も書かないため `ROLLBACK TO` で戻れる。
    pub(super) fn recheck_drop_matview_schemas_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &crate::sql::allowlist::ValidatedDropMaterializedView,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        for key in stmt.names().iter().filter(|n| is_schema_key(n)) {
            if !matches!(RelationKey::parse(key), Ok(RelationKey::InSchema { .. })) {
                return Err(internal());
            }
            match self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                write_txn,
                key,
                SchemaTargetRecheck {
                    require_create: false,
                    missing: map_drop_matview_schema_recheck_error,
                },
            ) {
                Ok(()) => {}
                Err(SqlSurfaceError::UndefinedObject { .. }) => {
                    if crate::catalog::relation_name_exists_in_txn(write_txn, key)
                        .map_err(|_| internal())?
                    {
                        return Err(internal());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Tx 内の SCHEMA 配下の `CREATE SEQUENCE` の事前判定（Issue #4021。writer 取得後・DDL の印を立てる前に呼ばれる）。
    /// SCHEMA の生存・USAGE・CREATE を write txn 上で判定し直す（所有者ゲートは持たない）。何も書かない。
    pub(super) fn recheck_create_sequence_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        key: &str,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_schema_target_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            SchemaTargetRecheck {
                require_create: true,
                missing: map_create_sequence_schema_recheck_error,
            },
        )
    }

    /// Tx 内の SCHEMA 配下の `DROP SEQUENCE` の事前判定（Issue #4021。writer 取得後・DDL の印を立てる前に呼ばれる）。
    /// SCHEMA の生存・USAGE を write txn 上で判定し直す（所有者ゲートは持たない）。SCHEMA が不在なのに SEQUENCE が
    /// write txn に残る不変条件の違反は内部エラー、不在なら本体へ渡す（`42P01`）。何も書かない。
    pub(super) fn recheck_drop_sequence_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        key: &str,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_existing_sequence_schema_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            map_drop_sequence_schema_recheck_error,
        )
    }

    /// Tx 内の SCHEMA 配下の `DROP TYPE` の事前判定（Issue #4023。writer 取得後・DDL の印を立てる前に呼ばれる）。
    /// SCHEMA の生存・USAGE を write txn 上で判定し直す（所有者ゲートは autocommit にも無いため持たない）。
    /// SCHEMA が不在なのに型が write txn に残る不変条件の違反は内部エラー、不在なら本体へ渡す。何も書かない。
    pub(super) fn recheck_drop_type_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        key: &str,
    ) -> Result<(), SqlSurfaceError> {
        match self.recheck_schema_target_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            SchemaTargetRecheck {
                require_create: false,
                missing: map_drop_type_schema_recheck_error,
            },
        ) {
            Ok(()) => Ok(()),
            Err(SqlSurfaceError::UndefinedObject { .. }) => {
                if crate::catalog::enum_type_exists_in(write_txn, key).map_err(|_| internal())? {
                    return Err(internal());
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Tx 内の SCHEMA 配下の `ALTER SEQUENCE` の事前判定（Issue #4022。writer 取得後・DDL の印を立てる前に呼ばれる）。
    /// 判定は `DROP SEQUENCE` と同じ（所有者ゲートは autocommit にも無いため持たない）。何も書かない。
    pub(super) fn recheck_alter_sequence_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        key: &str,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_existing_sequence_schema_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            map_alter_sequence_schema_recheck_error,
        )
    }

    /// 既存 SEQUENCE を対象にする文（DROP・ALTER）の SCHEMA 再判定の共通部。不在は本体へ渡す（`42P01`）。
    fn recheck_existing_sequence_schema_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        key: &str,
        missing: fn(crate::catalog::CatalogError) -> SqlSurfaceError,
    ) -> Result<(), SqlSurfaceError> {
        match self.recheck_schema_target_in_write_txn(
            ctx,
            session,
            write_txn,
            key,
            SchemaTargetRecheck {
                require_create: false,
                missing,
            },
        ) {
            Ok(()) => Ok(()),
            Err(SqlSurfaceError::UndefinedObject { .. }) => {
                if crate::catalog::sequence::sequence_exists_in_txn(write_txn, key)
                    .map_err(|_| internal())?
                {
                    return Err(internal());
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Tx 内の SCHEMA 配下の `ALTER TABLE` の事前判定（Issue #3747。`AlterTable` の腕から、writer 取得後・DDL の印を
    /// 立てる前に呼ばれる）。対象表と、外部キーの参照先・`nextval` の SEQUENCE の SCHEMA について、
    /// [`Self::recheck_schema_target_in_write_txn`] で生存と USAGE を判定し直す（所有者ゲートは持たない）。
    /// SCHEMA の不在は USAGE を判定せず本体へ渡し、不在の SCHEMA の関係が write txn に残っていれば内部エラーにする。
    /// 採番列（SERIAL・IDENTITY）を足す文は、暗黙 SEQUENCE の作成先として対象表の SCHEMA の CREATE も要求する（Issue #4027）。
    fn recheck_alter_table_schemas_in_write_txn(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        table_key: &str,
        stmt: &crate::sql::allowlist::ValidatedAlterTable,
    ) -> Result<(), SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        let deps = alter_dependency_schema_keys(stmt);
        let adds_sequence = !added_sequence_columns(stmt).is_empty();
        let mut keys: Vec<&str> = vec![table_key];
        keys.extend(deps.iter().map(String::as_str));
        for key in keys.iter().copied() {
            let Ok(RelationKey::InSchema { schema_id, .. }) = RelationKey::parse(key) else {
                return Err(internal());
            };
            match self.recheck_schema_target_in_write_txn(
                ctx,
                session,
                write_txn,
                key,
                SchemaTargetRecheck {
                    require_create: adds_sequence && key == table_key,
                    missing: map_alter_table_schema_recheck_error,
                },
            ) {
                Ok(()) => {}
                Err(SqlSurfaceError::UndefinedObject { .. }) => {
                    for n in keys.iter().copied() {
                        let same = matches!(
                            RelationKey::parse(n),
                            Ok(RelationKey::InSchema { schema_id: id, .. }) if id == schema_id
                        );
                        // 関係名と ENUM 型名は別の名前空間のため、どちらかが残っていれば不変条件の違反（fail-closed）。
                        if same
                            && (crate::catalog::relation_name_exists_in_txn(write_txn, n)
                                .map_err(|_| internal())?
                                || crate::catalog::enum_type_exists_in(write_txn, n)
                                    .map_err(|_| internal())?)
                        {
                            return Err(internal());
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Tx 内の `ALTER TABLE ... SET SCHEMA`（SQL-80・TABLE-27 のポインタ、Issue #4026。`AlterTable` の腕から、
    /// DDL 権限ゲートの後に呼ばれる）。判定順と本体は自動コミットと共有する
    /// （[`crate::sql::ddl::execute_alter_table_set_schema_in`]）。writer 取得後に、移動元の生存・USAGE と、
    /// 移動先の生存・CREATE（USAGE は要求しない。autocommit と同じ契約）を write txn 上で判定し直す。移したときは旧キーが消えるため、DROP と同じ
    /// 厳格側の印で後続の非 DDL 文を閉じる。移さない成功（no-op）は印を巻き戻す。
    fn execute_set_schema_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &crate::sql::allowlist::ValidatedAlterTable,
        ss: &crate::sql::allowlist::ValidatedAlterTableSetSchema,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        use crate::catalog::namespace::RelationKey;
        txn.ensure_writer(ctx)?;
        if is_schema_key(&ss.table_name) {
            let w = txn.write_txn().ok_or_else(internal)?;
            self.recheck_alter_table_schemas_in_write_txn(ctx, session, w, &ss.table_name, stmt)?;
        }
        let snap = txn.mark_ddl_started();
        let write_txn = txn.write_txn().ok_or_else(internal)?;
        let check_create = |to_id: u64| {
            let RelationKey::InSchema { name, .. } =
                RelationKey::parse(&ss.table_name).map_err(crate::catalog::table_lookup_error)?
            else {
                return Err(internal());
            };
            let key = RelationKey::InSchema {
                schema_id: to_id,
                name,
            }
            .encode();
            self.recheck_set_schema_target_in_write_txn(ctx, session, write_txn, &key, to_id)
                .map_err(|e| match e {
                    SqlSurfaceError::InvalidSchemaName { .. } => {
                        SqlSurfaceError::InvalidSchemaName {
                            name: ss.schema_name.clone(),
                        }
                    }
                    other => other,
                })
        };
        let (outcome, moved_to) = crate::sql::ddl::execute_alter_table_set_schema_in(
            &self.storage,
            Some(write_txn),
            ctx.tenant_id(),
            ss,
            &check_create,
        )?;
        match moved_to {
            None => txn.restore_ddl_started(snap),
            Some(moved) => {
                let new_key = moved.first().ok_or_else(internal)?;
                // 移した表・索引・所有 SEQUENCE のすべてが確定済みに無い名前のときだけ結線済み（`renamed`）。
                // 1 つでも確定済みの名前を取り直すと、旧オブジェクトの ACL 等が名前で残るため `removed` に倒す。
                let mut wired = true;
                for key in &moved {
                    wired &= self.target_key_is_fresh(key)?;
                }
                txn.rename_constraint_mode_keys(&ss.table_name, new_key);
                txn.mark_ddl_done(!wired, Vec::new());
                if wired {
                    txn.mark_ddl_renamed();
                }
                txn.mark_schema_relation_names_changed();
                if txn.ddl_schema_added() && self.schema_key_added_in_txn(new_key)? {
                    txn.mark_schema_added_then_populated();
                }
            }
        }
        Ok(SqlOutcome::AlterTable(outcome))
    }

    /// `CREATE TABLE` の ENUM 列の型が属する SCHEMA の USAGE を、Tx の共有 write txn 上で判定し直す
    /// （Issue #3609）。修飾名の解決（`schema_resolver_for`）は確定済みカタログの ACL を読むため、同じ Tx の
    /// `REVOKE USAGE` を見落とす。autocommit と同じ `42501` に揃える。ACL は自テナントの行だけを引く。
    /// 失敗は DDL の印を立てる前に返るため、`ROLLBACK TO` で戻れる。
    fn recheck_enum_type_schema_usage_in_write_txn(
        ctx: &PolicyContext,
        session: &SessionState,
        write_txn: &redb::WriteTransaction,
        stmt: &crate::sql::allowlist::ValidatedCreateTable,
    ) -> Result<(), SqlSurfaceError> {
        for schema_id in enum_column_type_schema_ids(stmt) {
            let lookup = |role: u64| {
                crate::catalog::privilege::schema_privileges_in_txn(
                    write_txn,
                    ctx.tenant_id(),
                    schema_id,
                    &[role],
                )
                .map_err(crate::catalog::table_lookup_error)
            };
            crate::sql::schema_privilege::check_schema_usage(session, &lookup)?;
        }
        Ok(())
    }

    /// [`Self::execute_table_ddl_in_txn`] の本体（期限を張った区間の内側で実行される）。
    fn execute_table_ddl_in_txn_inner<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        parsed: &ParsedSql,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        match parsed {
            ParsedSql::CreateTable(stmt) => {
                require_ddl(session, DdlStatementKind::CreateTable)?;
                // Issue #3749: `schema_added` のみの Tx は、作成先の SCHEMA の照会を共有 write txn から行う
                // （同じ Tx で足した SCHEMA を飛ばして `public` へ作らない多重防御）。
                self.require_creation_target_with(
                    ctx,
                    session,
                    stmt.public_qualified,
                    &stmt.table_name,
                    Self::schema_added_writer(txn)?,
                )?;
                let in_schema = is_schema_key(&stmt.table_name);
                txn.ensure_writer(ctx)?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // writer 取得後に、作成先の SCHEMA の生存・USAGE・CREATE を write txn 上で判定し直す
                // （同じ Tx の GRANT・REVOKE と、BEGIN 以降に確定した別セッションの変更を反映する）。
                if in_schema {
                    self.recheck_schema_creation_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        &stmt.table_name,
                    )?;
                }
                // Issue #3609: 列型の ENUM 型の SCHEMA の USAGE も write txn 上で判定し直す（作成先が public の
                // 表でも同じ）。
                Self::recheck_enum_type_schema_usage_in_write_txn(ctx, session, write_txn, stmt)?;
                // 永続表の FOREIGN KEY がこのセッションの一時表の名前に解決される場合は `42P16`
                // （autocommit の腕と同じ。`IF NOT EXISTS` で同名が既にあるときは no-op 成功が先）。
                let existing_noop = stmt.if_not_exists
                    && crate::catalog::relation_name_exists_in_txn(write_txn, &stmt.table_name)
                        .map_err(|_| internal())?;
                let mut prechecked = None;
                if !existing_noop {
                    // 何も書かない拒否（`42P16`・IDENTITY オプションの `22023` 等）は、DDL を積んだ印を立てる前に
                    // 返す（`ROLLBACK TO` で戻せるままにする）。
                    if stmt
                        .foreign_keys
                        .iter()
                        .any(|fk| session.temp_tables().contains(fk.parent_table()))
                    {
                        return Err(SqlSurfaceError::invalid_table_definition(
                            stmt.table_name.clone(),
                        ));
                    }
                    prechecked = Some(crate::sql::ddl::precheck_create_table_in_txn(
                        write_txn,
                        stmt,
                        &self.schema_limits,
                    )?);
                }
                // 既存名への `IF NOT EXISTS` は何も変えない成功のため、DDL を積んだ印を立てない。
                if !existing_noop {
                    txn.mark_ddl_started();
                }
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let _owner_guard = self.arm_created_relation_owner(ctx, session, &stmt.table_name);
                let outcome = crate::sql::ddl::execute_create_table_in_txn(
                    &self.storage,
                    write_txn,
                    stmt,
                    prechecked,
                    &self.schema_limits,
                )?;
                // 同じ Tx で空けた名前の作成は、ACL・解決を write txn で行う作り直し（`recreated`）にする。SCHEMA 配下は
                // `removed`（[`Self::classify_retake`]）。`IF NOT EXISTS` の no-op は対象外。
                // 採番列の無い表は暗黙 SEQUENCE を作らないため、SEQUENCE 定義の走査（無関係な定義の破損・中断の影響を
                // 受ける）には入らない。
                let has_sequence_columns =
                    !stmt.serial_columns.is_empty() || !stmt.identity_columns.is_empty();
                let mut retakes = Vec::new();
                if !existing_noop {
                    retakes.push(self.classify_retake(txn, &stmt.table_name, in_schema)?);
                    if has_sequence_columns {
                        retakes.push(self.auto_names_reuse_dropped(txn, &stmt.table_name, None)?);
                    }
                }
                let reused = retakes.contains(&NameRetake::Strict);
                let recreated = retakes.contains(&NameRetake::Wired);
                if in_schema && !existing_noop {
                    txn.mark_schema_relation_created();
                    // Issue #3749: この Tx で追加した SCHEMA が空でなくなった印（後続文を閉じる。`check_post_ddl_statement`）。
                    // 既存（確定済み）の SCHEMA への作成では立てない。
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(&stmt.table_name)? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(reused, Vec::new());
                if recreated && !reused {
                    txn.mark_ddl_recreated();
                }
                Ok(SqlOutcome::CreateTable(outcome))
            }
            ParsedSql::DropTable(stmt) => {
                // 一時表だけ・混在の `DROP TABLE` は、一時側と永続側の 2 つのストアにまたがるため本入口では
                // 扱わない（`0A000`。判定は自セッションの一時カタログだけで決まり、永続表の存否は観測できない）。
                match crate::sql::ddl::classify_drop_targets(session, &stmt.table_names) {
                    Some(false) => {}
                    _ => {
                        return Err(SqlSurfaceError::transaction_feature_not_supported(
                            "DROP TABLE of temporary tables is not supported inside a transaction block yet",
                        ));
                    }
                }
                require_ddl(session, DdlStatementKind::DropTable)?;
                // Issue #3746: 対象に SCHEMA 配下のキー（`s.t`、または `search_path` で解決された未修飾名）を含む形。
                let in_schema = stmt.table_names.iter().any(|n| is_schema_key(n));
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_drop_table_schemas_in_write_txn(ctx, session, write_txn, stmt)?;
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, evict) =
                    crate::sql::ddl::execute_drop_table_in_txn(&self.storage, write_txn, stmt)?;
                if outcome.skipped {
                    // `IF EXISTS` で対象が無い no-op は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                // Issue #3786: matview を道連れにした DROP も、消えた matview は重ね見の `overlay_view_absent` が
                // 「無い」とするため `dropped` で足りる。SERIAL・IDENTITY の所有 SEQUENCE を
                // 道連れにした DROP は、SEQUENCE の名前解決・採番が write txn を正とする（`overlay_sequence`・
                // `DroppedInWriteTxn`。#3608・#3702・#3779）ため `dropped` で足りる。`dropped` を立てるのは、
                // 同名の再作成・自動名の取り直しの検出（`reuses_dropped_name`・`auto_names_reuse_dropped`）が
                // `dropped` を前提にしており、印が無いと確定済みカタログに残る旧 SEQUENCE の名前が開く（fail-open）ため。
                // ビュー・外部キーの連鎖だけの DROP も重ね見が消えた名前を「無い」とするため `dropped` で足りる。
                txn.mark_ddl_done(false, evict);
                if !outcome.skipped {
                    txn.mark_ddl_dropped();
                    // DDL の前に Bind した portal を閉じる印（SCHEMA 配下を含む DROP）。
                    if in_schema {
                        txn.mark_schema_relation_names_changed();
                    }
                }
                Ok(SqlOutcome::DropTable(outcome))
            }
            ParsedSql::AlterTable(stmt) => {
                require_ddl(session, DdlStatementKind::AlterTable)?;
                crate::sql::schema_dependency::check_alter_table(stmt)?;
                // SQL-80・Issue #3316: 行セキュリティだけのアクションは権限・ポリシーの DDL と同じ入口へ回す
                // （他のアクションと混ぜた形は下の `0A000`）。
                if let crate::sql::allowlist::ValidatedAlterTable::RowSecurity(rs) = stmt {
                    // RLS-13（Issue #2275）: 自動コミット側と同じく、同名の一時表が永続表を隠しているときは
                    // 永続表の有効化状態を黙って変えない（fail-closed の `0A000`）。
                    if session.temp_tables().contains(&rs.table_name) {
                        return Err(SqlSurfaceError::feature_not_supported(
                            "ROW LEVEL SECURITY is not supported for temporary tables",
                        ));
                    }
                    return self.execute_row_security_in_txn(ctx, session, txn, rs);
                }
                if let crate::sql::allowlist::ValidatedAlterTable::SetSchema(ss) = stmt {
                    return self.execute_set_schema_in_txn(ctx, session, txn, stmt, ss);
                }
                let Some(table_name) = crate::sql::ddl::alter_table_in_txn_target(stmt) else {
                    return Err(SqlSurfaceError::transaction_feature_not_supported(
                        "this ALTER TABLE action is not supported inside a transaction block yet",
                    ));
                };
                // Issue #3747: SCHEMA 配下の表は正の許可リストの形だけ受理する（writer を取る前に固定文言の `0A000`。
                // 対象の有無で応答を変えない。受け皿は列アクション以外の複数アクションが #3533）。
                let in_schema = is_schema_key(table_name);
                if in_schema && !schema_alter_shape_allowed(stmt) {
                    return Err(schema_scoped_ddl_unsupported());
                }
                txn.ensure_writer(ctx)?;
                if in_schema {
                    // Issue #3747: SCHEMA の生存・USAGE を write txn 上で判定し直す（同じ Tx の REVOKE・
                    // 別セッションが確定した DROP SCHEMA を見落とさない）。DDL の印を立てる前に返る。
                    let w = txn.write_txn().ok_or_else(internal)?;
                    self.recheck_alter_table_schemas_in_write_txn(
                        ctx, session, w, table_name, stmt,
                    )?;
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let (outcome, evict, changed, created_sequence) =
                    crate::sql::ddl::execute_alter_table_in_txn(
                        &self.storage,
                        write_txn,
                        stmt,
                        &self.schema_limits,
                    )?;
                if !changed {
                    // 全アクションが冪等な no-op（`ADD COLUMN IF NOT EXISTS` の既存列等）は印を巻き戻す。
                    txn.restore_ddl_started(snap);
                }
                if changed {
                    if let crate::sql::allowlist::ValidatedAlterTable::RenameTable(r) = stmt {
                        // `SET CONSTRAINTS` の個別指定は子表の内部キーで引くため、改名先のキーへ移す。
                        let new_key =
                            crate::catalog::namespace::sibling_key(table_name, &r.new_table_name)
                                .map_err(|_| internal())?;
                        txn.rename_constraint_mode_keys(table_name, &new_key);
                    }
                }
                // `RENAME COLUMN` と、結線していない形の `RENAME TO` は、DROP の後と同じく後続の非 DDL 文を拒否する。権限ゲート
                // （表・列の ACL）・ビュー展開・`search_path` は確定済みカタログを名前で読むため、名前の入れ替えで古い ACL のまま
                // 別の表・列の行を読む fail-open を作らない（SQL-80・Issue #3552。受け皿は #3533）。結線した形（public の表の
                // 単独 `RENAME TO` で、改名先が確定済みカタログに無い）は `renamed`＋`dropped` にとどめる（Issue #3782）。
                // `ADD CONSTRAINT`・`DROP CONSTRAINT`・`ALTER COLUMN TYPE` は表・列・ビューの名前も ACL・ポリシー・トリガの
                // 対応先も変えないため、`ADD COLUMN` 等と同じく実行・解析とも write txn／重ね見で新しいスキーマを見る（Issue #3740）。
                let wired_rename = if changed {
                    self.rename_target_is_fresh(stmt, table_name)?
                } else {
                    false
                };
                // Issue #3783: public の表の `RENAME COLUMN` は `column_renamed` にとどめる（SCHEMA 配下は閉じたまま）。
                let wired_column = changed
                    && !in_schema
                    && matches!(
                        stmt,
                        crate::sql::allowlist::ValidatedAlterTable::RenameColumn(_)
                    );
                // Issue #4208: `DROP COLUMN`（複数アクションの子を含む）は ACL の読み取り元だけを write txn へ切り替える印
                // （`column_dropped`）にする。列の ACL は名前がキーで、確定済みカタログには旧列の ACL が残る一方、write txn の ACL は
                // DROP が消している（`remove_column_acl_interruptible_in_txn`）。同じ Tx で同名の列を `ADD COLUMN` し直すと、
                // 確定済みカタログを読む判定では旧付与が新しい列へ効く（fail-open）。SCHEMA 配下の表も同じ（ACL は内部キーで引く）。
                let wired_drop_column = changed && alter_drops_column(stmt);
                let removes_name = !wired_rename
                    && !wired_column
                    && matches!(
                        stmt,
                        crate::sql::allowlist::ValidatedAlterTable::RenameTable(_)
                            | crate::sql::allowlist::ValidatedAlterTable::RenameColumn(_)
                    );
                // `ADD COLUMN` の SERIAL・IDENTITY が自動命名した SEQUENCE が消した名前を取り直す形は、結線済みなら
                // `recreated`、それ以外は厳格側。追加した採番列だけを読む（他のアクションでは読み取りを増やさない）。
                let auto_retake = if changed {
                    let added = added_sequence_columns(stmt);
                    if added.is_empty() {
                        NameRetake::None
                    } else {
                        self.auto_names_reuse_dropped(txn, table_name, Some(&added))?
                    }
                } else {
                    NameRetake::None
                };
                let auto_reused = auto_retake == NameRetake::Strict;
                // Issue #4027: SCHEMA 配下で暗黙 SEQUENCE を作ったら、拡張 Bind が未修飾の `nextval` を確定済みカタログで
                // `public` の同名へ解決して採番（非トランザクション）を進める穴を塞ぐ印を立てる（#4021 と同じ）。
                if in_schema && created_sequence {
                    txn.mark_schema_relation_created();
                    if txn.ddl_schema_added() && self.schema_key_added_in_txn(table_name)? {
                        txn.mark_schema_added_then_populated();
                    }
                }
                txn.mark_ddl_done(removes_name || auto_reused, evict);
                if auto_retake == NameRetake::Wired && !removes_name {
                    txn.mark_ddl_recreated();
                }
                if wired_rename {
                    txn.mark_ddl_renamed();
                }
                if wired_column {
                    txn.mark_ddl_column_renamed();
                }
                if wired_drop_column {
                    txn.mark_ddl_column_dropped();
                }
                // SCHEMA 配下の `RENAME TO` は、DDL の前に Bind した portal を閉じる印も立てる。
                if in_schema
                    && changed
                    && matches!(
                        stmt,
                        crate::sql::allowlist::ValidatedAlterTable::RenameTable(_)
                    )
                {
                    txn.mark_schema_relation_names_changed();
                }
                Ok(SqlOutcome::AlterTable(outcome))
            }
            ParsedSql::CreateIndex(stmt) => {
                // 権限の無いセッションにはカタログを引かず、従来どおりの `0A000`（構文段で組み込み以外の
                // 関数に当たったときの拒否。権限検査より前）を返す。存在情報を出さない（autocommit の腕と同じ）。
                if let Some(pending) = stmt.pending_user_function.as_ref() {
                    if require_ddl(session, DdlStatementKind::CreateIndex).is_err() {
                        return Err(crate::sql::index_expr::udf_unsupported(pending.site));
                    }
                }
                require_ddl(session, DdlStatementKind::CreateIndex)?;
                if let Some(pending) = stmt.pending_user_function.as_ref() {
                    return Err(crate::sql::index_udf::index_user_function_verdict(
                        &self.storage,
                        ctx.tenant_id(),
                        session,
                        pending,
                    ));
                }
                // 索引名は構文上修飾できないため `#` で始まらない（始まれば解決器の不整合として fail-closed）。
                if is_schema_key(stmt.name()) {
                    return Err(internal());
                }
                // Issue #3725: 対象表が SCHEMA 配下（`s.t`、または `search_path` で解決された未修飾名）の索引 DDL。
                let in_schema = is_schema_key(stmt.table());
                txn.ensure_writer(ctx)?;
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                // writer 取得後に、SCHEMA の生存と USAGE を write txn 上で判定し直す（同じ Tx の REVOKE・BEGIN 以降に
                // 確定した別セッションの変更を反映する。確定済みカタログを読む解決時の判定は古い）。
                if in_schema {
                    self.recheck_schema_target_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.table(),
                        SchemaTargetRecheck {
                            require_create: false,
                            missing: crate::sql::ddl::map_create_index_error,
                        },
                    )?;
                }
                // 同名の relation が既にある場合は構築（走査）に入る前に結果が決まる（`IF NOT EXISTS` の
                // no-op 成功・名前衝突のエラー）。既存行の走査（一意・式・述語つき・GIN）は走査ループの
                // 確認点が Tx の残り時間で打ち切る（Issue #3314）。
                let name_taken = crate::catalog::namespace::sibling_key(stmt.table(), stmt.name())
                    .ok()
                    .and_then(|key| {
                        crate::catalog::relation_name_exists_in_txn(write_txn, &key).ok()
                    })
                    .unwrap_or(false);
                // 同名の relation があり `IF NOT EXISTS` なら何も変えない成功のため、印を立てない。
                if !(name_taken && stmt.if_not_exists()) {
                    txn.mark_ddl_started();
                }
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_create_index_in_txn(
                    write_txn,
                    ctx,
                    stmt,
                    self.schema_limits.object_counts(),
                )?;
                // 消したビュー・SEQUENCE の名前を索引名が取る形は、確定済みカタログに旧定義・旧 ACL が名前で残るため
                // 取り直し（[`Self::classify_retake`]）にする。`DROP INDEX i` → `CREATE INDEX i` のように確定済みの
                // ビュー・SEQUENCE が無い名前は印を足さない（後続の CTAS を閉じないため）。
                let mut retake = NameRetake::None;
                if txn.ddl_dropped() && !name_taken {
                    // 鍵の導出に失敗したら判定できないため fail-closed（内部エラー）にする。
                    let key = crate::catalog::namespace::sibling_key(stmt.table(), stmt.name())
                        .map_err(|_| internal())?;
                    let view = self
                        .storage
                        .view_definition(&key)
                        .map_err(|_| internal())?
                        .is_some();
                    if view
                        || self
                            .storage
                            .sequence_name_exists(&key)
                            .map_err(|_| internal())?
                    {
                        retake = self.classify_retake(txn, &key, in_schema)?;
                    }
                }
                // Issue #3725: SCHEMA 配下の関係名（`#<id>.<i>`）を作ったため、拡張クエリの Bind の再解決の穴を塞ぐ
                // 印を立てる（`CREATE TABLE` と同じ。`IF NOT EXISTS` の no-op は対象外）。
                if in_schema && !(name_taken && stmt.if_not_exists()) {
                    txn.mark_schema_relation_created();
                }
                txn.mark_ddl_done(retake == NameRetake::Strict, Vec::new());
                if retake == NameRetake::Wired {
                    txn.mark_ddl_recreated();
                }
                Ok(SqlOutcome::CreateIndex(outcome))
            }
            ParsedSql::DropIndex(stmt) => {
                require_ddl(session, DdlStatementKind::DropIndex)?;
                // Issue #3725: SCHEMA 配下の索引（`s.i`、または `search_path` で解決された未修飾名）。
                let in_schema = is_schema_key(stmt.name());
                txn.ensure_writer(ctx)?;
                if in_schema {
                    let write_txn = txn.write_txn().ok_or_else(internal)?;
                    // writer 取得後に SCHEMA の生存と USAGE を write txn 上で判定し直す。SCHEMA が既に無いときは
                    // 本体の不在判定と同じく `IF EXISTS` なら no-op 成功、そうでなければ `42704`。
                    match self.recheck_schema_target_in_write_txn(
                        ctx,
                        session,
                        write_txn,
                        stmt.name(),
                        SchemaTargetRecheck {
                            require_create: false,
                            missing: map_drop_index_schema_recheck_error,
                        },
                    ) {
                        Ok(()) => {}
                        Err(SqlSurfaceError::UndefinedObject { .. }) if stmt.if_exists() => {
                            return Ok(SqlOutcome::DropIndex(crate::sql::ddl::DropIndexOutcome {
                                skipped: true,
                            }));
                        }
                        Err(SqlSurfaceError::UndefinedObject { .. }) => {
                            return Err(crate::sql::ddl::map_drop_index_error(
                                crate::catalog::CatalogError::IndexNotFound(
                                    stmt.name().to_string(),
                                ),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                let snap = txn.mark_ddl_started();
                let write_txn = txn.write_txn().ok_or_else(internal)?;
                let outcome = crate::sql::ddl::execute_drop_index_in_txn(write_txn, stmt)?;
                if outcome.skipped() {
                    txn.restore_ddl_started(snap);
                }
                // Issue #3549: 索引は ACL・ポリシー・トリガを持たず、実行の読み取り源は writer のため `dropped`
                // （許可リストは閉じない）。
                txn.mark_ddl_done(false, Vec::new());
                if !outcome.skipped() {
                    txn.mark_ddl_dropped();
                }
                Ok(SqlOutcome::DropIndex(outcome))
            }
            // VIEW・SEQUENCE・SCHEMA・ENUM 型の DDL は `txn_ddl_objects.rs`（Issue #3315）。
            ParsedSql::CreateView(_)
            | ParsedSql::DropView(_)
            | ParsedSql::CreateSequence(_)
            | ParsedSql::DropSequence(_)
            | ParsedSql::AlterSequence(_)
            | ParsedSql::CreateSchema(_)
            | ParsedSql::DropSchema(_)
            | ParsedSql::AlterSchema(_)
            | ParsedSql::CreateType(_)
            | ParsedSql::DropType(_) => {
                self.execute_object_ddl_in_txn_inner(ctx, session, txn, parsed)
            }
            // matview の `CREATE`・`REFRESH`・`DROP` は `txn_matview_ddl.rs`（Issue #3555・#3703）。
            ParsedSql::CreateMaterializedView(_)
            | ParsedSql::RefreshMaterializedView(_)
            | ParsedSql::DropMaterializedView(_) => {
                self.execute_matview_ddl_in_txn_inner(ctx, session, txn, parsed)
            }
            // `CREATE TABLE ... AS` は `txn_ctas.rs`（Issue #3856）。
            ParsedSql::CreateTableAs(_) => {
                self.execute_ctas_in_txn_inner(ctx, session, txn, parsed)
            }
            // 呼び出し元の腕が上の種類だけを渡す。到達したら fail-closed。
            _ => Err(internal()),
        }
    }
}

// SCHEMA 配下の DDL の再判定（Issue #3725）の単体テスト。
#[cfg(test)]
mod schema_recheck_tests;

/// DDL 済みの Tx の拡張クエリが ACL の照会を要する主体の分類（Issue #3744。SQL-80 のポインタ）の単体テスト。
#[cfg(test)]
mod needs_acl_tests {
    use super::extended_after_ddl_needs_acl;
    use crate::sql::mode::SessionState;

    fn bound(ddl: bool, bootstrap: bool, current: u64, session: u64) -> SessionState {
        let mut s = SessionState::default();
        if ddl {
            s.allow_ddl();
        }
        if bootstrap {
            s.grant_bootstrap_all_privileges();
        }
        s.bind_role_ids(current, session);
        s
    }

    #[test]
    fn unbound_principals_are_not_gated() {
        let mut s = SessionState::default();
        assert!(!extended_after_ddl_needs_acl(&s));
        s.allow_ddl();
        assert!(!extended_after_ddl_needs_acl(&s));
    }

    #[test]
    fn owner_equivalent_bound_principals_are_not_gated() {
        // 運用者権限つき・初期ロールの全権限・両方。
        assert!(!extended_after_ddl_needs_acl(&bound(true, false, 7, 7)));
        assert!(!extended_after_ddl_needs_acl(&bound(false, true, 7, 7)));
        assert!(!extended_after_ddl_needs_acl(&bound(true, true, 7, 7)));
    }

    #[test]
    fn acl_subjects_and_switched_principals_are_gated() {
        assert!(extended_after_ddl_needs_acl(&bound(false, false, 7, 7)));
        // 運用者権限（Issue #4676）も初期ロールの全権限も、SET ROLE の間は所有者相当から外れる。
        assert!(extended_after_ddl_needs_acl(&bound(true, false, 8, 7)));
        assert!(extended_after_ddl_needs_acl(&bound(false, true, 8, 7)));
        assert!(extended_after_ddl_needs_acl(&bound(true, true, 8, 7)));
        // Some(0)（PUBLIC の予約値）は拒否側に倒れる。
        assert!(extended_after_ddl_needs_acl(&bound(false, false, 0, 0)));
    }
}

/// guarded の後続文ゲートの述語（Issue #4149。SQL-80・SQL-40 のポインタ）の単体テスト。
#[cfg(test)]
mod wired_predicate_tests {
    use super::{guarded_follower_forms_open, guarded_marks_all_wired, WIRED_GUARDED_KINDS};
    use crate::sql::mode::SessionState;
    use crate::sql::transaction::{
        GuardedKind, GuardedMarks, SessionTransaction, TransactionLimits, ACL_CATALOG_KINDS,
    };
    use crate::storage::Storage;
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    const ALL_KINDS: [GuardedKind; 7] = [
        GuardedKind::SchemaUsage,
        GuardedKind::Privilege,
        GuardedKind::Role,
        GuardedKind::Owner,
        GuardedKind::Policy,
        GuardedKind::Trigger,
        GuardedKind::Function,
    ];

    /// 結線済みの集合は `{SchemaUsage, Policy, Privilege, Role, Owner, Trigger, Function}`。種別を足す変更は、この固定と和を見る読み手の監査表を意図して見直す。
    #[test]
    fn wired_set_is_usage_policy_acl_catalog_and_trigger() {
        assert_eq!(
            WIRED_GUARDED_KINDS,
            GuardedMarks::of(GuardedKind::Policy)
                .with(GuardedKind::SchemaUsage)
                .with(GuardedKind::Privilege)
                .with(GuardedKind::Role)
                .with(GuardedKind::Owner)
                .with(GuardedKind::Trigger)
                .with(GuardedKind::Function)
        );
    }

    /// 結線済みの集合は、単位の kinds の和と一致する。
    #[test]
    fn wired_set_is_the_union_of_unit_kinds() {
        let union = crate::sql::transaction::GUARDED_UNITS
            .into_iter()
            .fold(GuardedMarks::default(), |acc, u| acc.union(u.kinds()));
        assert_eq!(union, WIRED_GUARDED_KINDS);
    }

    /// 全 128 集合 × clean／汚れ × 永続／一時で、COPY・許可リストの本体側の開閉が、結線の有無から独立に求めた期待値と一致する。
    #[test]
    fn consolidated_gates_match_the_reference() {
        let path = unique_db_path("wired-gates");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        for dirty in [false, true] {
            for bits in 1u8..128 {
                let mut txn = SessionTransaction::new(TransactionLimits::default());
                txn.begin(&storage, &SessionState::default()).unwrap();
                let kinds: Vec<GuardedKind> = ALL_KINDS
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| bits >> i & 1 == 1)
                    .map(|(_, k)| k)
                    .collect();
                for k in &kinds {
                    txn.mark_ddl_guarded(*k);
                }
                if dirty {
                    txn.mark_ddl_started();
                }
                let has = |k: GuardedKind| kinds.contains(&k);
                let acl = kinds.iter().any(|k| ACL_CATALOG_KINDS.contains(*k));
                let wired = kinds.iter().all(|k| WIRED_GUARDED_KINDS.contains(*k));
                let ctx = format!("dirty={dirty} {kinds:?}");
                // 結線済みの種別だけで、関係の DDL との同居（`dirty`）を許す混在はすべて開く。
                assert_eq!(guarded_follower_forms_open(&txn), wired, "{ctx}");
                use super::CopyTarget;
                for target in [
                    CopyTarget::Persistent,
                    CopyTarget::Temp,
                    CopyTarget::Unknown,
                ] {
                    if wired {
                        let restricted =
                            acl || has(GuardedKind::Trigger) || has(GuardedKind::Function);
                        // 名前が消える DDL（`dirty` は該当しない）を伴わないので、guarded の条件だけで決まる。
                        let want = !(restricted && target == CopyTarget::Unknown);
                        let got = super::check_post_ddl_copy(&txn, target).is_ok();
                        assert_eq!(got, want, "{ctx} {target:?}");
                    }
                }
            }
        }
    }

    /// 名前が消える DDL と guarded を混ぜた Tx（結線の無い状態）でも、関数 EXECUTE の拒否集合は write txn から引く。
    #[test]
    fn function_acl_source_stays_on_the_write_txn_for_mixed_ddl() {
        use super::function_acl_source_for_txn;
        let path = unique_db_path("wired-fn-acl");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let mut txn = SessionTransaction::new(TransactionLimits::default());
        txn.begin(&storage, &SessionState::default()).unwrap();
        assert!(function_acl_source_for_txn(&txn).is_none());
        let ctx = crate::policy::PolicyContext::with_visibilities(
            "alice",
            [crate::storage::Visibility::Public],
        )
        .unwrap();
        txn.ensure_writer(&ctx).unwrap();
        txn.mark_ddl_started();
        txn.mark_ddl_done(true, Vec::new());
        txn.mark_ddl_guarded(GuardedKind::Privilege);
        assert!(txn.guarded_wiring().is_none());
        assert!(function_acl_source_for_txn(&txn).is_some());
    }

    /// CTAS・SEQUENCE 関数の状態述語（許可リストと本体の腕が共有）は、名前が消える DDL を積んだ Tx で閉じる。
    /// `SessionTransaction::guarded_marks_open` は印が無ければ真、関数の印を含めば偽。
    #[test]
    fn ctas_and_sequence_state_predicates_follow_the_marks() {
        use super::{post_ddl_ctas_state_allowed, post_ddl_sequence_state_allowed};
        let path = unique_db_path("wired-ctas-state");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let fresh = || {
            let mut txn = SessionTransaction::new(TransactionLimits::default());
            txn.begin(&storage, &SessionState::default()).unwrap();
            txn
        };
        let mut clean = fresh();
        assert!(clean.guarded_marks_open());
        assert!(post_ddl_ctas_state_allowed(&clean) && post_ddl_sequence_state_allowed(&clean));
        clean.mark_ddl_guarded(GuardedKind::Privilege);
        assert!(clean.guarded_marks_open());
        let mut removed = fresh();
        removed.mark_ddl_started();
        removed.mark_ddl_done(true, Vec::new());
        assert!(!post_ddl_ctas_state_allowed(&removed));
        assert!(!post_ddl_sequence_state_allowed(&removed));
        removed.mark_ddl_guarded(GuardedKind::Privilege);
        assert!(!removed.guarded_marks_open());
        let mut function = fresh();
        function.mark_ddl_guarded(GuardedKind::Function);
        assert!(function.guarded_marks_open());
    }

    /// 全 128 集合で、述語は「印が `{SchemaUsage, Policy, Privilege, Role, Owner, Trigger, Function}` の部分集合」と一致する。
    #[test]
    fn predicate_is_subset_of_wired_kinds_for_every_set() {
        let path = unique_db_path("wired-predicate");
        let _guard = CleanupGuard(path.clone());
        let storage = Storage::open(&path).expect("open storage");
        let bit_of = |kind: GuardedKind| {
            ALL_KINDS
                .iter()
                .position(|k| *k == kind)
                .expect("known kind")
        };
        let wired_bits = [
            GuardedKind::SchemaUsage,
            GuardedKind::Policy,
            GuardedKind::Privilege,
            GuardedKind::Role,
            GuardedKind::Owner,
            GuardedKind::Trigger,
            GuardedKind::Function,
        ]
        .into_iter()
        .fold(0u8, |acc, k| acc | (1u8 << bit_of(k)));
        for bits in 0u8..128 {
            let mut txn = SessionTransaction::new(TransactionLimits::default());
            txn.begin(&storage, &SessionState::default()).unwrap();
            for (i, kind) in ALL_KINDS.into_iter().enumerate() {
                if bits >> i & 1 == 1 {
                    txn.mark_ddl_guarded(kind);
                }
            }
            let only_wired_or_none = bits & !wired_bits == 0;
            assert_eq!(
                guarded_marks_all_wired(&txn),
                only_wired_or_none,
                "{bits:#b}"
            );
        }
    }
}

/// ビュー・matview の定義を読んだ文（[`crate::sql::txn_overlay::with_view_reads`] の区間で `expanded` が真）の形を、
/// 解析の後で判定する（Issue #3769）。write txn を読み取り源に結線済みの形だけ通し、それ以外は従来と同じ固定文言の
/// `0A000`（`reading a view after DDL ...`。名前・存在を含めない）で閉じる。`ParsedSql` の変種を網羅的に判定し、
/// 新しい変種は閉じる側（fail-closed）に倒す。受理する形は「最上位の単一の読み取り（実表・単純形・評価後射影形ビュー・
/// matview の葉・ビューを入力にする具体化 CTE・再帰 CTE）」「`INSERT ... SELECT` の内側」「結合 DML・`MERGE`」「それらの
/// `EXPLAIN [ANALYZE]`・`VERBOSE`」で、JOIN・集合演算がビューを読む形、ビューへの書き込み、カーソル・`COPY` 等は閉じる（トリガ本体は `plpgsql_trigger_host` の本体専用の形ゲートが、同じ判定を再利用して通す）。`is_view` は `INSERT` の挿入先がビューかの判定
/// （ビューを挿入先にする形は閉じる）。
pub(super) fn check_view_read_shape(
    session: &SessionState,
    parsed: &ParsedSql,
    is_view: &dyn Fn(&str) -> bool,
) -> Result<(), SqlSurfaceError> {
    if view_read_shape_allowed(session, parsed, is_view) {
        Ok(())
    } else {
        Err(crate::catalog::view_read_after_ddl_unsupported())
    }
}

fn view_read_shape_allowed(
    session: &SessionState,
    parsed: &ParsedSql,
    is_view: &dyn Fn(&str) -> bool,
) -> bool {
    use crate::sql::explain_analyze::ExplainAnalyzeDmlTarget;
    use crate::sql::insert_explain::{ExplainInsertTarget, InsertSelectExplainInner};
    let read_ok = |stmt: &Statement, top: bool| match stmt {
        Statement::Select(_) | Statement::Scan(_) | Statement::Aggregate(_) => {
            if top {
                post_ddl_top_level_read_allowed(session, stmt)
            } else {
                post_ddl_read_allowed(session, stmt)
            }
        }
        // 最上位だけ、ビューを入力にする具体化 CTE・再帰 CTE（origin が `MaterializedCte`）も本体と同じ判定で通す。
        Statement::BufferedView(_) if top => post_ddl_top_level_read_allowed(session, stmt),
        Statement::BufferedView(v) => {
            matches!(v.origin, BufferedOrigin::View)
                && post_ddl_view_body_allowed(session, v.body.as_ref())
        }
        Statement::MaterializedView(_) => true,
        _ => false,
    };
    // `EXPLAIN X` は X が受理される場合に限る。CTE は本体の判定（最上位の読み取り）との積にする。
    let explain_ok = |t: &crate::sql::allowlist::ExplainTarget, analyze: bool| {
        use crate::sql::allowlist::ExplainTarget;
        match t {
            ExplainTarget::Search(_) | ExplainTarget::Aggregate(_) | ExplainTarget::Scan(_) => {
                explain_target_allowed(t, analyze)
            }
            ExplainTarget::Cte(_) => {
                explain_target_allowed(t, analyze)
                    && read_ok(&crate::sql::explain_analyze::executable_statement(t), true)
            }
            _ => false,
        }
    };
    // `MERGE`: 元が表名なら対象と元のちょうど一方だけがビュー、部分クエリ元なら対象が実表のときだけ内側のビューを読める
    // （`expanded` は文全体で 1 つの印のため、ビュー対象と部分クエリ元の組は閉じる）。
    let merge_view_shape_ok =
        |target: &crate::sql::relation::TableRef, source: &crate::sql::allowlist::MergeSource| {
            match source {
                crate::sql::allowlist::MergeSource::Table(rel) => {
                    is_view(target.table()) != is_view(rel.table())
                }
                crate::sql::allowlist::MergeSource::Subquery { query, .. } => {
                    !is_view(target.table()) && read_ok(query, false)
                }
            }
        };
    let dml_ok = |d: &crate::sql::explain_dml::ExplainDml| {
        use crate::sql::explain_dml::ExplainDml;
        match d {
            ExplainDml::UpdateFrom(v) => dml_sources_wired(&v.sources),
            ExplainDml::DeleteUsing(v) => dml_sources_wired(&v.sources),
            ExplainDml::Merge(v) => merge_view_shape_ok(&v.target, &v.source),
            ExplainDml::Update(_) | ExplainDml::Delete(_) => false,
        }
    };
    let insert_ok = |t: &ExplainInsertTarget, analyze: bool| match t {
        ExplainInsertTarget::Select { insert, inner } => {
            !is_view(insert.table_name())
                && read_ok(&insert.query, false)
                && match inner {
                    InsertSelectExplainInner::Constant => true,
                    InsertSelectExplainInner::Target(t) => explain_ok(t, analyze),
                }
        }
        _ => false,
    };
    match parsed {
        ParsedSql::Statement(Statement::Explain(t)) => explain_ok(t, false),
        ParsedSql::Statement(stmt) => read_ok(stmt, true),
        ParsedSql::InsertSelect(v) => !is_view(v.table_name()) && read_ok(&v.query, false),
        ParsedSql::ExplainInsert(t) => insert_ok(t, false),
        ParsedSql::ExplainDml(d) => dml_ok(d),
        ParsedSql::ExplainVerbose(inner) => match &**inner {
            ParsedSql::Statement(Statement::Explain(t)) => explain_ok(t, false),
            ParsedSql::ExplainDml(d) => dml_ok(d),
            _ => false,
        },
        ParsedSql::UpdateFrom(v) => dml_sources_wired(&v.sources),
        ParsedSql::DeleteUsing(v) => dml_sources_wired(&v.sources),
        // Issue #3973・#3976: `MERGE` は元が表名の形で、対象と元のちょうど一方だけがビューの形を開く（`expanded` は文全体で
        // 1 つの印のため、ビュー対象とビュー元の組・部分クエリの元は閉じたまま。ビューの形の最終判定は束縛が持つ）。
        ParsedSql::Merge(v) => merge_view_shape_ok(&v.target, &v.source),
        // データ変更 CTE は主クエリが読み取りの形だけ開く（副文側の形はオラクルと同じ述語を束縛が通す）。
        ParsedSql::DataModifyingCte(v) => match &v.main {
            crate::sql::allowlist::DmMain::Read(read) => read_ok(read, true),
            crate::sql::allowlist::DmMain::Referenced { .. } => false,
        },
        ParsedSql::ViewInsert(v) => v.post_ddl_checked(),
        ParsedSql::ViewUpdate(v) => v.post_ddl_checked(),
        ParsedSql::ViewDelete(v) => v.post_ddl_checked(),
        ParsedSql::ExplainJson(inner) => view_read_shape_allowed(session, inner, is_view),
        ParsedSql::ExplainAnalyze(ea) => explain_ok(&ea.target, true),
        ParsedSql::ExplainAnalyzeDml(ea) => match &ea.target {
            ExplainAnalyzeDmlTarget::Insert(t) => insert_ok(t, true),
            ExplainAnalyzeDmlTarget::Dml(d) => dml_ok(d),
        },
        // 永続側の文を包んだ形（`public.` 修飾・search_path・一時表ありのセッション）は中身で判定する。
        // 一時表側は閉じる（fail-closed）。
        ParsedSql::SessionRouted(routed) if routed.is_persistent() => {
            view_read_shape_allowed(session, routed.inner(), is_view)
        }
        _ => false,
    }
}
