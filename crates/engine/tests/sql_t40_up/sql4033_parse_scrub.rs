//! 同じ Tx で作った SCHEMA の配下を指す拡張クエリの Parse の段のエラーが、内部キー `#<id>.<name>` を出さないことの固定
//! （SQL-80・TABLE-27 のポインタ、Issue #4033。親 #3700）。作成を先に確定させた世界（オラクル）と同じ文言になる。

use crate::sql4032_common::*;

/// Parse（拡張クエリの最初の段）だけを流した結果の表示。
fn parse_only(world: World, stmt: &str) -> String {
    let (core, _g) = base_world(&format!("sql4033-parse-scrub-{world:?}"), true);
    let ddl = format!("CREATE TABLE s.t {T_DEF}");
    if world == World::Oracle {
        auto(&core, "alice", "CREATE SCHEMA s");
        auto(&core, "alice", &ddl);
    }
    let mut s = session_for("alice");
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    if world == World::Target {
        tx_ok(&core, &mut s, &mut txn, "CREATE SCHEMA s");
        tx_ok(&core, &mut s, &mut txn, &ddl);
    }
    match core.parse_sql_prepared_with_declared_in_txn(&s, &txn, stmt, &[]) {
        Ok(_) => "parsed".to_string(),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

#[test]
fn parse_errors_under_an_uncommitted_schema_show_display_names() {
    for stmt in [
        "SELECT nosuch FROM s.t",
        "SELECT s.t.nosuch FROM s.t",
        "SELECT t.nosuch FROM s.t",
        "SELECT * FROM s.nosuch",
        "SELECT id FROM s.t WHERE nosuch = 1",
        "SELECT id FROM s.t ORDER BY nosuch",
        "INSERT INTO s.t (id, nosuch) VALUES (1, 'x')",
        "UPDATE s.t SET nosuch = 1",
        "DELETE FROM s.t WHERE nosuch = 1",
        "SELECT id + 'x' FROM s.t",
        "SELECT body + 1 FROM s.t",
        "CREATE INDEX i ON s.t (nosuch)",
        "SELECT id FROM s.t JOIN s.nosuch ON true",
        "CREATE TABLE s.t (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.u (id BIGINT PRIMARY KEY, r BIGINT REFERENCES s.nosuch (id))",
        "DROP TABLE s.nosuch",
        "DROP TABLE s.t, s.nosuch",
        "ALTER TABLE s.t ADD COLUMN id BIGINT",
        "ALTER TABLE s.t DROP COLUMN nosuch",
        "ALTER TABLE s.t RENAME TO t",
        "CREATE INDEX i ON s.nosuch (id)",
        "CREATE VIEW s.v AS SELECT nosuch FROM s.t",
        "CREATE VIEW s.v AS SELECT id FROM s.nosuch",
        "INSERT INTO s.nosuch VALUES (1)",
        "TRUNCATE s.nosuch",
        "COMMENT ON TABLE s.nosuch IS 'x'",
        "GRANT SELECT ON s.nosuch TO PUBLIC",
        "CREATE TRIGGER g BEFORE INSERT ON s.nosuch FOR EACH ROW EXECUTE FUNCTION f()",
        "SELECT nextval('s.nosuch')",
        "SELECT * FROM s.t t JOIN s.t t ON true",
    ] {
        let oracle = parse_only(World::Oracle, stmt);
        let target = parse_only(World::Target, stmt);
        assert!(!target.contains('#'), "{stmt}: {target}");
        assert_eq!(oracle, target, "{stmt}");
    }
}
