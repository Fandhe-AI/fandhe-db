//! DDL を積んだ Tx のビュー経由の書き込みで、基表のトリガが素の DML と同じ経路で発火すること（SQL-80・TABLE-43・TABLE-45 の
//! ポインタ、Issue #3974）。結果と監査表の行を、同じ DDL を先に確定させた世界と比べる。

use crate::sql3974_common::run_pair_with;

const EXTRA: [&str; 11] = [
    "CREATE SCHEMA s",
    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
    "INSERT INTO s.t (id, body) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    "CREATE VIEW s.sv AS SELECT id, body FROM s.t",
    "CREATE TABLE audit (tg TEXT, op TEXT)",
    "CREATE FUNCTION rec_new() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op) VALUES (TG_NAME, TG_OP); RETURN NEW; END $$",
    "CREATE FUNCTION rec_old() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op) VALUES (TG_NAME, TG_OP); RETURN OLD; END $$",
    "CREATE TRIGGER b_ins BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec_new()",
    "CREATE TRIGGER a_ins AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION rec_new()",
    "CREATE TRIGGER a_upd AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec_new()",
    "CREATE TRIGGER a_del AFTER DELETE ON s.t FOR EACH ROW EXECUTE FUNCTION rec_old()",
];

#[test]
fn base_table_triggers_fire_through_the_view() {
    let (a, b) = run_pair_with(
        "g3974",
        &EXTRA,
        &["ALTER TABLE s.t ADD COLUMN extra TEXT"],
        &[
            "INSERT INTO s.sv (id, body) VALUES (10, 'n')",
            "UPDATE s.sv SET body = 'x' WHERE id = 1",
            "DELETE FROM s.sv WHERE id = 2",
            "COMMIT",
        ],
        &["SELECT tg, op FROM audit ORDER BY tg, op"],
    );
    assert_eq!(a, b);
    assert_eq!(
        a,
        [
            "Insert(InsertOutcome { rows_affected: 1, incremental: None }) [InTransaction]",
            "UPDATE 1 [InTransaction]",
            "DELETE 1 [InTransaction]",
            "Commit [Idle]",
            "ROWS [a_del,DELETE;a_ins,INSERT;a_upd,UPDATE;b_ins,INSERT]",
        ]
    );
}
