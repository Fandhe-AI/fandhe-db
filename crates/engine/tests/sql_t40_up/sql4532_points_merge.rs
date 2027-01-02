//! 明示 Tx の `MERGE` の束縛の失敗を判定する時点（SQL-40・RLS-12 ポインタ。Issue #4532）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;

use crate::sql3748_common::{base_world, ctx, session_for, verdict};

/// `role` のセッション。`1` は権限を配る側（`ra`）、`2` は文を実行する側（`rb`）。
pub(crate) fn role(id: u64) -> SessionState {
    let mut session = SessionState::default();
    assert!(session.bind_resolution_tenant("alice"));
    session.bind_role_ids(id, id);
    session
}

pub(crate) fn run(core: &EngineCore, session: &mut SessionState, sql: &str) {
    session.allow_ddl();
    let out = verdict(&core.execute_sql_in_session(&ctx("alice"), session, sql));
    assert!(!out.contains('|'), "{sql}: {out}");
}

/// `s.qt` と元の表 `kb`、所有者が `rc` のビュー `s.v`。`rb` は全部への権限を持つ。
pub(crate) fn world(label: &str) -> (EngineCore, crate::temp_db::CleanupGuard) {
    let (core, guard) = base_world(label, false);
    let mut operator = session_for("alice");
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.qt (id BIGINT PRIMARY KEY, k INTEGER)",
        "INSERT INTO s.qt (id, k) VALUES (1, 1)",
        "CREATE TABLE kb (id BIGINT PRIMARY KEY, aid INTEGER)",
        "INSERT INTO kb (id, aid) VALUES (1, 1)",
        "CREATE VIEW s.v AS SELECT id, k FROM s.qt",
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE ROLE rc",
    ] {
        run(&core, &mut operator, sql);
    }
    let mut grantor = role(1);
    run(&core, &mut grantor, "ALTER VIEW s.v OWNER TO rc");
    for sql in [
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.qt TO rc",
        "GRANT USAGE ON SCHEMA s TO rb",
        "GRANT SELECT ON kb TO rb",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.qt TO rb",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON s.v TO rb",
    ] {
        run(&core, &mut grantor, sql);
    }
    (core, guard)
}

pub(crate) const REVOKE_TABLE: &str = "REVOKE ALL ON s.qt FROM rb";
const REVOKE_VIEW_OWNER: &str = "REVOKE ALL ON s.qt FROM rc";
const ADD_COLUMN: &str = "ALTER TABLE s.qt ADD COLUMN z INTEGER";

/// `BEGIN` の後に `changes`（運用者）と `revokes`（権限を配る側）を確定させて `sql` を流した応答。
fn in_transaction(label: &str, changes: &[&str], revokes: &[&str], sql: &str) -> String {
    let (core, _guard) = world(label);
    let mut reader = role(2);
    let mut txn = core.new_session_transaction();
    let begin = core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, "BEGIN");
    assert!(begin.is_ok());
    for change in changes {
        run(&core, &mut session_for("alice"), change);
    }
    for revoke in revokes {
        run(&core, &mut role(1), revoke);
    }
    core.execute_sql_in_txn(&ctx("alice"), &mut reader, &mut txn, sql)
        .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string())
}

/// 束縛が失敗する `MERGE` は、`BEGIN` の時点と最新の両方で権限を満たすときだけ束縛の誤りを返し、どちらかで満たさなければ
/// `42501`。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn merge_binding_errors_need_the_privilege_at_both_points() {
    let merge = |target: &str, set: &str| {
        let name = target.rsplit('.').next().unwrap_or(target);
        format!(
            "MERGE INTO {target} USING kb ON {name}.id = kb.id WHEN MATCHED THEN UPDATE SET {set}"
        )
    };
    let mut failures = Vec::new();
    for (changes, set, privileged) in [
        (&[][..], "k = 5", "ok"),
        (&[ADD_COLUMN][..], "k = 5", "40001"),
        (&[][..], "nosuch = 5", "42703"),
        (&[ADD_COLUMN][..], "z = 5", "42703"),
        (&[][..], "k = 'x'", "22P02"),
    ] {
        for (target, revoke) in [("s.qt", REVOKE_TABLE), ("s.v", REVOKE_VIEW_OWNER)] {
            // ビューの列は作った時点のままなので、列を足す組は表だけで確かめる。
            if target == "s.v" && !changes.is_empty() {
                continue;
            }
            let sql = merge(target, set);
            for (revokes, expected) in [(&[][..], privileged), (&[revoke][..], "42501")] {
                let got = in_transaction("sql4532-merge-points", changes, revokes, &sql);
                if got != expected {
                    failures.push(format!("{sql} {changes:?} {revokes:?}: {got} / {expected}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `BEGIN` の後にビューの定義が変わった `MERGE` の応答（Issue #4675）。権限が無ければ `42501`。権限があれば、束縛の失敗も
/// 占有の後と同じ内容と順で判定し、拒否がなければ束縛の誤りを返す。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn merge_responses_after_a_view_change() {
    const CHANGE_VIEW: &str = "CREATE OR REPLACE VIEW s.v AS SELECT id, k FROM s.qt WHERE id > 0";
    const INTO_VIEW: &str =
        "MERGE INTO s.v USING kb ON v.id = kb.id WHEN MATCHED THEN UPDATE SET @";
    const FROM_VIEW: &str =
        "MERGE INTO s.qt USING s.v AS x ON qt.id = x.id WHEN MATCHED THEN UPDATE SET @";
    let mut failures = Vec::new();
    // 文・代入・定義が変わらないときの応答・変わったときの応答。
    for (form, set, unchanged, changed) in [
        (INTO_VIEW, "nosuch = 5", "42703", "42703"),
        (INTO_VIEW, "k = 'x'", "22P02", "22P02"),
        (INTO_VIEW, "k = 5", "ok", "22000"),
        (FROM_VIEW, "nosuch = 5", "42703", "40001"),
        (FROM_VIEW, "k = 'x'", "22P02", "40001"),
        (FROM_VIEW, "k = 5", "ok", "40001"),
    ] {
        let sql = form.replace('@', set);
        let revoke = if form == INTO_VIEW {
            REVOKE_VIEW_OWNER
        } else {
            REVOKE_TABLE
        };
        for (changes, revokes, expected) in [
            (&[][..], &[][..], unchanged),
            (&[CHANGE_VIEW][..], &[][..], changed),
            (&[CHANGE_VIEW][..], &[revoke][..], "42501"),
        ] {
            let got = in_transaction("sql4675-merge-view", changes, revokes, &sql);
            if got != expected {
                failures.push(format!("{sql} {changes:?} {revokes:?}: {got} / {expected}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
