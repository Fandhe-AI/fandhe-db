//! 同じ Tx で作った SCHEMA 配下の表の拡張クエリと巻き戻し（SQL-80・TABLE-27 のポインタ、Issue #4033。親 #3700）。
//! 作成より前の SAVEPOINT への `ROLLBACK TO` の後、未修飾の `t` は `public.t` へ戻り、`public.t` は変わらない。

use crate::sql4032_common::*;

#[test]
fn rollback_to_before_creation_returns_unqualified_names_to_public() {
    let (core, _g) = base_world("sql4033-rewind", true);
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, PATH_FIRST);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
    tx_ok(
        &core,
        &mut s,
        &mut txn,
        &format!("CREATE TABLE s.t {T_DEF}"),
    );
    let v = verdict(&wire_ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t",
    ));
    assert_eq!(v, "rows []");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    let v = verdict(&wire_ext(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "SELECT id FROM t ORDER BY id",
    ));
    assert_eq!(v, "rows [[SignedInteger(1)], [SignedInteger(2)]]");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert!(read(&core, "alice", "SELECT id FROM s.t").starts_with("3F000|"));
}
