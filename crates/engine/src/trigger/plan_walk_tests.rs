//! `trigger::plan` の参照アクションの子表走査（`walk_referential_children`）の中断確認の単体テスト。
//!
//! 実行本体（`FireRow`）の子表走査だけが間引き付きの確認点 `trigger_walk` を通り、分割実行専用の
//! `reject_referential_child_triggers` は確認しない（既存の経路を変えない）ことを固定する。
//! 旧版の確認（DDL 済みの Tx の事前判定用の別関数）は Issue #3983 で撤去し、本番の唯一の中断可能な経路へ移した。
//! SQL-80・TABLE-45 のポインタ。

use super::*;
use crate::catalog::function::{
    FunctionAttributes, FunctionDef, FunctionLanguage, FunctionType, ReturnShape,
};
use crate::catalog::{ColumnDef, ColumnType, ForeignKeyDef, ReferentialAction, TableSchema};
use crate::storage::Storage;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn cols() -> Vec<ColumnDef> {
    vec![
        ColumnDef::new("embedding", ColumnType::Vector(2), false),
        ColumnDef::new("a", ColumnType::Text, false),
        ColumnDef::new("b", ColumnType::Text, true),
    ]
}

/// 親 `a`（PK）と、子 `b`（`ON DELETE SET NULL`）に指定レベルの UPDATE トリガを置いた記憶域。
fn fixture(label: &str, level: TriggerLevel) -> (Storage, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new("a", cols()).with_primary_key(vec!["a".to_string()]))
        .expect("a");
    let child = TableSchema::new("b", cols()).with_foreign_keys(vec![ForeignKeyDef::new(
        vec!["b".to_string()],
        "a".to_string(),
        vec!["a".to_string()],
        ReferentialAction::SetNull,
        ReferentialAction::NoAction,
    )]);
    storage.create_table(&child).expect("b");
    let def = crate::catalog::trigger::TriggerDef {
        id: 0,
        name: "g".to_string(),
        timing: crate::catalog::trigger::TriggerTiming::After,
        events: TriggerEvents::from_bits(TriggerEvents::UPDATE).expect("events"),
        level,
        update_of: Vec::new(),
        function_key: "f".to_string(),
        tg_args: Vec::new(),
        when_sql: None,
    };
    let func = FunctionDef {
        id: 1,
        function_key: "f".to_string(),
        params: Vec::new(),
        return_type: Some(FunctionType::from_column_type(&ColumnType::Integer).expect("type")),
        return_shape: ReturnShape::Scalar,
        language: FunctionLanguage::Sql,
        body_source: "SELECT 1".to_string(),
        attrs: FunctionAttributes::default(),
        standard_body: false,
        arith: crate::sql::udf_call::ExprArith::Float,
    };
    storage.create_function("tenant", &func).expect("function");
    storage
        .create_trigger_for_test("tenant", "b", &def)
        .expect("trigger");
    (storage, guard)
}

fn cancel_on_nth_poll(n: u32) -> crate::interrupt::InterruptGuard {
    let mut calls = 0u32;
    crate::interrupt::InterruptScope::install(Box::new(move || {
        calls += 1;
        (calls == n).then_some(crate::interrupt::InterruptReason::UserCancel)
    }))
}

fn fired_sites() -> Vec<&'static str> {
    crate::interrupt::take_site_log()
        .iter()
        .filter(|r| r.3)
        .map(|r| r.0)
        .collect()
}

/// 中断スコープが無ければ、子表の ROW トリガ（`SET NULL` → UPDATE）を見つけて `true` を返す。
#[test]
fn walk_finds_row_trigger_on_referential_child() {
    let (storage, _g) = fixture("plan-walk-find", TriggerLevel::Row);
    let txn = storage.begin_write_txn().expect("begin write");
    let found = inspect_referential_children(&txn, "tenant", "a", true).expect("walk");
    assert!(found);
}

/// 実行本体の走査（`FireRow`）は確認点 `trigger_walk` で `QueryCanceled`（`57014`）になる。分割実行専用の
/// `reject_referential_child_triggers` は同じスコープでも確認せず、従来どおり固定の `0A000` で拒否する。
#[test]
// intentional: docs/design/trigger-partitioned-dml.md
fn walk_is_interruptible_only_for_the_fire_row_path() {
    let (storage, _g) = fixture("plan-walk-interrupt", TriggerLevel::Row);
    let txn = storage.begin_write_txn().expect("begin write");
    let _scope = cancel_on_nth_poll(1);
    let plain = reject_referential_child_triggers(&txn, "tenant", "a", TriggerEvents::DELETE);
    assert!(
        matches!(
            plain,
            Err(TenantWriteError::TriggerFailed(
                SqlSurfaceError::FeatureNotSupported { .. }
            ))
        ),
        "{plain:?}"
    );
    assert!(
        !fired_sites().contains(&"trigger_walk"),
        "reject_referential_child_triggers must not poll"
    );
    let _ = crate::interrupt::take_site_log();
    let walk = inspect_referential_children(&txn, "tenant", "a", true);
    assert!(
        matches!(
            walk,
            Err(TenantWriteError::TriggerFailed(
                SqlSurfaceError::QueryCanceled { .. }
            ))
        ),
        "{walk:?}"
    );
    assert_eq!(fired_sites().first().copied(), Some("trigger_walk"));
}

/// 子表の FOR EACH STATEMENT トリガは、実行本体の走査でも固定文言の `0A000` で拒否する（行の書き換えで文トリガは発火しない）。
#[test]
// intentional: docs/design/trigger-execution-model.md
fn walk_rejects_statement_trigger_on_referential_child() {
    let (storage, _g) = fixture("plan-walk-stmt", TriggerLevel::Statement);
    let txn = storage.begin_write_txn().expect("begin write");
    let walk = inspect_referential_children(&txn, "tenant", "a", true);
    assert!(
        matches!(
            walk,
            Err(TenantWriteError::TriggerFailed(
                SqlSurfaceError::FeatureNotSupported { .. }
            ))
        ),
        "{walk:?}"
    );
}
