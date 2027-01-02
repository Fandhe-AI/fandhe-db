//! 明示 Tx の `COPY ... FROM STDIN` の開始を判定する時点（SQL-40・RLS-12 ポインタ。Issue #4532）。

use crate::sql3748_common::{ctx, session_for};
use crate::sql4532_points_merge::{role, run, world, REVOKE_TABLE};

/// 開始の表・列の権限は `BEGIN` の時点と最新の両方で判定し、どちらかで満たさなければ `42501`。両方で満たすときは、
/// 最新の定義で検証する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn copy_from_start_needs_the_privilege_at_both_points() {
    let mut failures = Vec::new();
    let add: &[&str] = &["ALTER TABLE s.qt ADD COLUMN z INTEGER"];
    for (changes, columns, privileged) in [
        (&[][..], "id, k", "ok"),
        (&[][..], "id, nosuch", "42703"),
        (&[][..], "id, z", "42703"),
        (add, "id, z", "ok"),
    ] {
        let sql = format!("COPY s.qt ({columns}) FROM STDIN");
        for (revoked, expected) in [(false, privileged), (true, "42501")] {
            let (core, _guard) = world("sql4532-copy-points");
            let mut writer = role(2);
            let mut txn = core.new_session_transaction();
            let begin = core.execute_sql_in_txn(&ctx("alice"), &mut writer, &mut txn, "BEGIN");
            assert!(begin.is_ok());
            for change in changes {
                run(&core, &mut session_for("alice"), change);
            }
            if revoked {
                run(&core, &mut role(1), REVOKE_TABLE);
            }
            let got = core
                .begin_copy_in_txn(&ctx("alice"), &writer, &mut txn, &sql)
                .map_or_else(|e| e.wire_code().to_string(), |_| "ok".to_string());
            if got != expected {
                failures.push(format!("{sql} {changes:?} {revoked}: {got} / {expected}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
