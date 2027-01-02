//! 準備した文の Execute の直前の判定の順（権限 → 参照先の同一性。SQL-40・RLS-12 ポインタ。Issue #4532）。

use std::sync::Arc;

use engine::core::AutocommitReadPoint;
use engine::sql::allowlist::SqlSurfaceError;

use crate::sql3748_common::{ctx, session_for};
use crate::sql4532_points_merge::{role, run, world, REVOKE_TABLE};

const TABLE: &str = "SELECT id, k FROM s.qt";
const VIEW: &str = "SELECT id, k FROM s.v";

const DROP: [&str; 2] = ["DROP VIEW s.v", "DROP TABLE s.qt"];
const CREATE: &str = "CREATE TABLE s.qt (id BIGINT PRIMARY KEY, k INTEGER)";
const REPLACE_VIEW: [&str; 3] = [
    "DROP VIEW s.v",
    "CREATE VIEW s.v AS SELECT id, k FROM s.qt",
    "ALTER VIEW s.v OWNER TO rc",
];
const GRANT_TABLE: &str = "GRANT SELECT ON s.qt TO rb";
const GRANT_VIEW: &str = "GRANT SELECT ON s.v TO rb";

/// (文, 運用者の変更, 権限の変更, 自動コミットの応答, 明示 Tx の応答)
type Case<'a> = (&'a str, &'a [&'a str], Vec<&'a str>, &'a str, &'a str);

/// Bind の後、Execute の前に `operator`（運用者）、`grantor`（権限を配る側）の順で確定させた状態の、直前の判定の応答。
fn check_after(explicit: bool, sql: &str, operator: &[&str], grantor: &[&str]) -> String {
    let (core, _guard) = world("sql4532-execute-order");
    let mut reader = role(2);
    let mut txn = core.new_session_transaction();
    if explicit {
        let begin = core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN");
        assert!(begin.is_ok());
    }
    let prepared = core
        .parse_sql_prepared_with_declared_in_txn(&reader, &txn, sql, &[])
        .expect(sql);
    let prepared = core
        .refresh_prepared_in_txn(&reader, &txn, &Arc::new(prepared))
        .expect(sql);
    let identity = core
        .prepared_relation_identity_in_txn(&reader, &txn, &prepared)
        .expect(sql);
    let parsed = core
        .bind_refreshed_in_txn(&reader, &txn, &prepared, &[])
        .expect(sql);
    for change in operator {
        // 所有者の付け替えは、ロールを束ねたセッション（権限を配る側）で行う。
        if change.starts_with("ALTER VIEW") {
            run(&core, &mut role(1), change);
        } else {
            run(&core, &mut session_for("alice"), change);
        }
    }
    for change in grantor {
        run(&core, &mut role(1), change);
    }
    let point = core
        .open_autocommit_read_point(&reader, &txn)
        .unwrap_or_else(|_| AutocommitReadPoint::empty());
    core.check_prepared_before_execute_at(&reader, &txn, &prepared, &parsed, &identity, &point)
        .map_or_else(
            |e: SqlSurfaceError| e.wire_code().to_string(),
            |_| "ok".to_string(),
        )
}

/// 権限を満たさなければ、参照先の削除・作り直しの有無によらず権限の判定の応答を返す。満たすときは、参照先が変わって
/// いれば `0A000`。明示 Tx は `BEGIN` の時点の参照先を引き、`BEGIN` の後の定義の変化は `40001`。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn execute_checks_privileges_before_the_identity_of_relations() {
    let drop_and_create = [DROP[0], DROP[1], CREATE];
    let replace_table = [DROP[0], DROP[1], CREATE, REPLACE_VIEW[1], REPLACE_VIEW[2]];
    let revoke_usage = ["REVOKE USAGE ON SCHEMA s FROM rb"];
    let revoke_view = ["REVOKE ALL ON s.v FROM rb"];
    let revoke_owner = ["REVOKE ALL ON s.qt FROM rc"];
    let grant_owner = "GRANT SELECT ON s.qt TO rc";
    let cases: Vec<Case<'_>> = vec![
        (TABLE, &[], vec![], "ok", "ok"),
        (TABLE, &[], vec![REVOKE_TABLE], "42501", "42501"),
        (TABLE, &DROP, vec![], "42P01", "42P01"),
        (TABLE, &DROP, revoke_usage.to_vec(), "42501", "42501"),
        (TABLE, &drop_and_create, vec![], "42501", "42501"),
        (TABLE, &drop_and_create, vec![GRANT_TABLE], "ok", "40001"),
        (VIEW, &[], vec![], "ok", "ok"),
        (VIEW, &[], revoke_view.to_vec(), "42501", "42501"),
        (VIEW, &[], revoke_owner.to_vec(), "42501", "42501"),
        (VIEW, &DROP, vec![], "42P01", "42P01"),
        (VIEW, &DROP, revoke_usage.to_vec(), "42501", "42501"),
        (VIEW, &REPLACE_VIEW, vec![], "42501", "42501"),
        (VIEW, &REPLACE_VIEW, vec![GRANT_VIEW], "0A000", "40001"),
        (
            VIEW,
            &REPLACE_VIEW,
            vec![GRANT_VIEW, revoke_owner[0]],
            "42501",
            "42501",
        ),
        (VIEW, &replace_table, vec![grant_owner], "42501", "42501"),
        (
            VIEW,
            &replace_table,
            vec![grant_owner, GRANT_VIEW],
            "0A000",
            "40001",
        ),
    ];
    let mut failures = Vec::new();
    for (sql, operator, grantor, autocommit, explicit) in &cases {
        for (in_txn, expected) in [(false, autocommit), (true, explicit)] {
            let got = check_after(in_txn, sql, operator, grantor);
            if got != *expected {
                failures.push(format!(
                    "txn={in_txn} {sql} {operator:?} {grantor:?}: {got} / {expected}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 同一性を取る処理が失敗する状態（参照する定義の合計が上限を超える）でも、権限を先に判定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn execute_checks_privileges_before_an_identity_lookup_error() {
    const VIEWS: [&str; 5] = ["w1", "w2", "w3", "w4", "w5"];
    let sql = VIEWS
        .map(|v| format!("SELECT id FROM {v}"))
        .join(" UNION ALL ");
    let padding = "x".repeat(60_000);
    let mut got = Vec::new();
    for revoke in [false, true] {
        let (core, _guard) = world("sql4532-execute-identity-limit");
        let mut operator = session_for("alice");
        run(&core, &mut operator, "ALTER TABLE kb ADD COLUMN t TEXT");
        for v in VIEWS {
            run(
                &core,
                &mut operator,
                &format!("CREATE VIEW {v} AS SELECT id FROM kb"),
            );
            run(&core, &mut role(1), &format!("GRANT SELECT ON {v} TO rb"));
        }
        let reader = role(2);
        let txn = core.new_session_transaction();
        let prepared = core
            .parse_sql_prepared_with_declared_in_txn(&reader, &txn, &sql, &[])
            .expect("parse");
        let identity = core
            .prepared_relation_identity_in_txn(&reader, &txn, &prepared)
            .expect("identity");
        let parsed = core
            .bind_prepared_in_txn(&reader, &txn, &prepared, &[])
            .expect("bind");
        for v in VIEWS {
            run(
                &core,
                &mut operator,
                &format!("CREATE OR REPLACE VIEW {v} AS SELECT id FROM kb WHERE t = '{padding}'"),
            );
        }
        if revoke {
            run(&core, &mut role(1), "REVOKE SELECT ON w1 FROM rb");
        }
        let point = core
            .open_autocommit_read_point(&reader, &txn)
            .unwrap_or_else(|_| AutocommitReadPoint::empty());
        let checked = core
            .check_prepared_before_execute_at(&reader, &txn, &prepared, &parsed, &identity, &point);
        got.push(checked.map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string()));
    }
    assert_eq!(got, ["54000", "42501"]);
}
