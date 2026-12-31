//! `sql::row_policy` の単体テスト（RLS-13・Issue #2276）。コマンド別の層の選択、解決の入口（未有効化は
//! `None`・有効化のみは全行拒否・DISABLE で `None`・他テナントの状態は引けない）、固定文言の拒否を確認する。
//! 行ごとの評価（合成規則の全行列）は `tests/table_rls/rls13_policy_using.rs` が独立オラクルで固定する。

use super::*;
use crate::catalog::policy::{PolicyDef, PolicyExprs, PolicyRole};
use crate::catalog::row_security::RowSecurityAction;
use crate::catalog::{ColumnDef, ColumnType};
use crate::sql::allowlist::SqlSurfaceError;
use crate::storage::Storage;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

fn schema() -> TableSchema {
    TableSchema::new(
        "t",
        vec![
            ColumnDef::new("lang", ColumnType::Text, false),
            ColumnDef::new("n", ColumnType::Integer, false),
        ],
    )
}

fn open(label: &str) -> (Storage, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage.create_table(&schema()).expect("create table");
    (storage, guard)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::new(tenant).expect("valid tenant")
}

fn add_policy(storage: &Storage, tenant: &str, name: &str, permissive: bool, using: &str) {
    let def = PolicyDef {
        id: 0,
        name: name.to_string(),
        permissive,
        command: PolicyCommand::All,
        roles: vec![PolicyRole::Public],
        using_sql: None,
        check_sql: None,
        referenced_columns: Vec::new(),
        arith: crate::sql::udf_call::ExprArith::Float,
    };
    storage
        .create_policy::<crate::catalog::CatalogError, _>(tenant, "t", &def, |_| {
            Ok(PolicyExprs {
                using_sql: Some(using.to_string()),
                check_sql: None,
                referenced_columns: vec!["lang".to_string()],
            })
        })
        .expect("create policy");
}

#[test]
fn layers_add_select_only_when_the_statement_reads_existing_rows() {
    assert_eq!(PolicyCmd::Select.layers(), vec![PolicyCommand::Select]);
    assert_eq!(
        PolicyCmd::Update {
            reads_existing: false
        }
        .layers(),
        vec![PolicyCommand::Update]
    );
    assert_eq!(
        PolicyCmd::Update {
            reads_existing: true
        }
        .layers(),
        vec![PolicyCommand::Select, PolicyCommand::Update]
    );
    assert_eq!(
        PolicyCmd::Delete {
            reads_existing: true
        }
        .layers(),
        vec![PolicyCommand::Select, PolicyCommand::Delete]
    );
}

/// 式の評価が行の値を原因とするエラーになった行の結果。ほかの条件が偽なら隠し（並び順に依らない）、偽に決まらなければエラーを返す。
/// エラーを真とはみなさない。
#[test]
fn row_value_errors_hide_the_row_only_when_another_condition_is_false() {
    const FAILS: &str = "1 / (n - 5) > 0";
    // 結果が長さの上限を超える（`54000`）。
    const TOO_LONG: &str = "length(lpad(lang, n * 1000000, 'y')) > 0";
    let run = |policies: &[(bool, &str)]| {
        let (storage, _g) = open("row-policy-unit-data-error");
        for (i, (permissive, using)) in policies.iter().enumerate() {
            add_policy(&storage, "alice", &format!("p{i}"), *permissive, using);
        }
        storage
            .alter_table_row_security("alice", "t", RowSecurityAction::Enable)
            .expect("enable");
        let txn = storage.db().begin_read().expect("begin_read");
        let policy = resolve_row_policy(&txn, &ctx("alice"), &schema(), "t", PolicyCmd::Select)
            .expect("resolve")
            .expect("applies");
        policy
            .passes(
                &[Some(ScalarRef::Text("ja")), Some(ScalarRef::Integer(5))],
                1,
                &[],
                0,
                &mut Vec::new(),
            )
            .map_err(|e| e.wire_code())
    };
    let (hides, holds) = ("lang = 'en'", "lang = 'ja'");
    for policies in [
        &[(true, FAILS), (false, hides)][..],
        &[(true, hides), (false, FAILS)],
        &[(true, holds), (false, FAILS), (false, "n + 0 = 6")],
        &[(true, "1 / (n - 5) > 0 AND (n = 6 OR lang = 'en')")],
        &[
            (true, "1 / (n - 5) > 0 AND upper(lang) = 'EN'"),
            (true, hides),
        ],
        &[(true, TOO_LONG), (false, hides)],
        &[(true, hides), (false, TOO_LONG)],
        &[(
            true,
            "length(lpad(lang, n * 1000000, 'y')) > 0 AND upper(lang) = 'EN'",
        )],
        &[
            (true, FAILS),
            (false, TOO_LONG),
            (false, "upper(lang) = 'EN'"),
        ],
    ] {
        assert_eq!(run(policies), Ok(false), "{policies:?}");
    }
    for policies in [
        &[(true, FAILS)][..],
        &[(true, FAILS), (false, holds)],
        &[(true, FAILS), (false, FAILS)],
        &[(true, FAILS), (true, hides)],
        &[(true, "(1 / (n - 5) > 0 AND n = 6) OR lang = 'ja'")],
    ] {
        assert_eq!(run(policies), Err("22012"), "{policies:?}");
    }
    for policies in [&[(true, TOO_LONG)][..], &[(true, holds), (false, TOO_LONG)]] {
        assert_eq!(run(policies), Err("54000"), "{policies:?}");
    }
    assert_eq!(run(&[(true, holds), (true, FAILS)]), Ok(true));
}

/// 行の値が原因のエラーは型に依らず対象にし、内部エラーと取り消しだけを除く。
// intentional: docs/design/row-security-policy-composition.md
#[test]
fn only_internal_errors_and_cancellation_are_not_row_value_errors() {
    use crate::json::jsonpath::JsonPathEvalError;
    use crate::regex_match::RegexError;
    use crate::sql::allowlist::SqlSurfaceError as E;
    for e in [
        E::numeric_out_of_range("x"),
        E::payload_too_large("x"),
        E::unsupported("x"),
        E::Regex(RegexError::Unsupported),
        E::Regex(RegexError::InputTooLong),
        E::JsonPathEval(JsonPathEvalError::StepLimitExceeded),
        E::JsonPathEval(JsonPathEvalError::UndefinedVariable),
    ] {
        assert!(is_row_value_error(&e), "{e:?}");
    }
    for e in [
        E::Internal {
            detail: "x".to_string(),
        },
        E::JsonPathEval(JsonPathEvalError::Internal),
        E::QueryCanceled {
            reason: crate::interrupt::InterruptReason::ClientGone,
        },
    ] {
        assert!(!is_row_value_error(&e), "{e:?}");
    }
}

#[test]
fn unenabled_table_resolves_to_none_and_is_not_rejected() {
    let (storage, _g) = open("row-policy-unit-none");
    let txn = storage.db().begin_read().expect("begin_read");
    let c = ctx("alice");
    assert!(
        resolve_row_policy(&txn, &c, &schema(), "t", PolicyCmd::Select)
            .expect("resolve")
            .is_none()
    );
    reject_if_policies_apply(&txn, &c, "t").expect("not applied");
}

#[test]
fn enabled_without_policies_denies_all_and_rejects_unsupported_paths() {
    let (storage, _g) = open("row-policy-unit-deny");
    storage
        .alter_table_row_security("alice", "t", RowSecurityAction::Enable)
        .expect("enable");
    let txn = storage.db().begin_read().expect("begin_read");
    let c = ctx("alice");
    let policy = resolve_row_policy(&txn, &c, &schema(), "t", PolicyCmd::Select)
        .expect("resolve")
        .expect("applies");
    assert!(policy.is_deny_all());
    match reject_if_policies_apply(&txn, &c, "t") {
        Err(SqlSurfaceError::FeatureNotSupported { detail }) => {
            assert!(detail.contains("row-level security"));
            assert!(!detail.contains("alice"));
        }
        other => panic!("expected FeatureNotSupported, got {other:?}"),
    }
    // 他テナントの状態は引けない（alice の有効化は bob に効かない）。
    let bob = ctx("bob");
    assert!(
        resolve_row_policy(&txn, &bob, &schema(), "t", PolicyCmd::Select)
            .expect("resolve")
            .is_none()
    );
}

#[test]
fn permissive_and_restrictive_compose_and_disable_returns_none() {
    let (storage, _g) = open("row-policy-unit-compose");
    storage
        .alter_table_row_security("alice", "t", RowSecurityAction::Enable)
        .expect("enable");
    add_policy(&storage, "alice", "p1", true, "lang = 'ja'");
    add_policy(&storage, "alice", "r1", false, "n >= 3");
    {
        let txn = storage.db().begin_read().expect("begin_read");
        let policy = resolve_row_policy(&txn, &ctx("alice"), &schema(), "t", PolicyCmd::Select)
            .expect("resolve")
            .expect("applies");
        assert!(!policy.is_deny_all());
        let mut mask = vec![false; 2];
        let needs = policy.mark_needs(&mut mask);
        assert!(needs.scalar);
        assert!(!needs.embedding);
        assert_eq!(mask, vec![true, true]);
    }
    storage
        .alter_table_row_security("alice", "t", RowSecurityAction::Disable)
        .expect("disable");
    let txn = storage.db().begin_read().expect("begin_read");
    assert!(
        resolve_row_policy(&txn, &ctx("alice"), &schema(), "t", PolicyCmd::Select)
            .expect("resolve")
            .is_none()
    );
}

#[test]
fn corrupt_stored_expression_fails_closed_with_a_fixed_message() {
    let (storage, _g) = open("row-policy-unit-corrupt");
    storage
        .alter_table_row_security("alice", "t", RowSecurityAction::Enable)
        .expect("enable");
    // 束縛できない保存テキスト（存在しない列）。DDL を経由せず保存して再束縛の失敗を作る。
    add_policy(&storage, "alice", "bad", true, "nosuchcol = 'x'");
    let txn = storage.db().begin_read().expect("begin_read");
    match resolve_row_policy(&txn, &ctx("alice"), &schema(), "t", PolicyCmd::Select) {
        Err(SqlSurfaceError::Internal { detail }) => {
            assert_eq!(detail, MSG_UNRESOLVABLE);
            assert!(!detail.contains("nosuchcol"));
        }
        other => panic!("expected a fixed Internal error, got {other:?}"),
    }
}
