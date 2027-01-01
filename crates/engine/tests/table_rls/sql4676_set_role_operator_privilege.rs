//! `SET ROLE` の間は `--ddl-allowed-users` の運用者権限を外し、切り替え先のロールで判定することの結合テスト
//! （SQL-39・SQL-40・SQL-23・RLS-12 のポインタ。Issue #4676。設計記録: `docs/design/role-privilege-model.md` の
//! 「`SET ROLE` の間の運用者権限」節）。
//!
//! 基準は 2 つ置く。
//! - `postgres:17.11`: スーパーユーザーが何の権限も無いロールへ `SET ROLE` した後の [`DENIED_STATEMENTS`] は、実測で
//!   すべて `42501`。
//! - 同じロールへ直接束縛した、DDL 権限の無いセッション（[`direct`]）: 切り替えた後の応答が、文言まで一致する。元の
//!   ユーザーの権限が残る経路があれば、ここで食い違う。
//!
//! 経路は、autocommit・明示 Tx・暗黙 Tx の簡易クエリと、autocommit・明示 Tx の拡張クエリ（[`ROUTES`]）。`COPY` と実接続は
//! wire-server の `wire_proto/sql4676_set_role_operator_privilege.rs` が、書き込みの占有の前後の判定の一致は
//! `sql4676_set_role_writer_precheck.rs` が受け持つ。

use std::sync::Arc;

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::rls13_matview_refresh_owner_eval::{
    bound, code, ctx, initial_role, new_core, ok, operator, tx,
};
use crate::temp_db::CleanupGuard;

/// ロール ID は新しい DB での作成順（1 始まり）で決まる。
pub(crate) const OP: u64 = 1;
pub(crate) const LOW: u64 = 2;
const OW: u64 = 3;
const ADM: u64 = 5;

/// `low` には何の権限も無い対象への、全種類の文。`postgres:17.11` ではどれも `42501`。
pub(crate) const DENIED_STATEMENTS: &[&str] = &[
    // 表・列・ビュー・matview・シーケンス・SCHEMA 配下の読み書き。
    "SELECT id FROM secret",
    "SELECT count(*) FROM secret",
    "SELECT id FROM secret WHERE id = 1 FOR UPDATE",
    "INSERT INTO secret (id, name) VALUES (9, 'z')",
    "UPDATE secret SET name = 'y' WHERE id = 1",
    "DELETE FROM secret WHERE id = 1",
    "TRUNCATE secret",
    "SELECT id FROM v",
    "SELECT id FROM mv",
    "REFRESH MATERIALIZED VIEW mv",
    "SELECT nextval('sq')",
    "SELECT id FROM s.t",
    "INSERT INTO s.t (id) VALUES (1)",
    // 表・ビュー・索引・型・シーケンス・SCHEMA・関数・トリガの DDL。
    "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
    "CREATE TABLE s.n2 (id INTEGER PRIMARY KEY)",
    "CREATE TABLE n3 AS SELECT id FROM secret",
    "ALTER TABLE secret ADD COLUMN c INTEGER",
    "ALTER TABLE secret RENAME TO secret2",
    "ALTER TABLE secret ENABLE ROW LEVEL SECURITY",
    "DROP TABLE secret",
    "CREATE VIEW v2 AS SELECT id FROM secret",
    "DROP VIEW v",
    "CREATE MATERIALIZED VIEW mv2 AS SELECT id FROM secret",
    "DROP MATERIALIZED VIEW mv",
    "CREATE INDEX ix2 ON secret (name)",
    "DROP INDEX ix",
    "CREATE TYPE ty2 AS ENUM ('a')",
    "DROP TYPE ty",
    "CREATE SEQUENCE sq2",
    "ALTER SEQUENCE sq RESTART",
    "DROP SEQUENCE sq",
    "CREATE SCHEMA s2",
    "ALTER SCHEMA s RENAME TO s3",
    "DROP SCHEMA s CASCADE",
    "CREATE FUNCTION f2(a INTEGER) RETURNS INTEGER LANGUAGE sql AS 'SELECT a'",
    "DROP FUNCTION f(INTEGER)",
    "CREATE TRIGGER tr2 BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION tf()",
    "DROP TRIGGER tr ON s.t",
    // ポリシー・ロール・権限・所有者の DDL。
    "CREATE POLICY p2 ON secret USING (true)",
    "ALTER POLICY p ON secret USING (false)",
    "DROP POLICY p ON secret",
    "CREATE ROLE nr",
    "ALTER ROLE other LOGIN",
    "DROP ROLE other",
    "GRANT other TO low",
    "REVOKE other FROM low",
    "GRANT SELECT ON secret TO low",
    "REVOKE SELECT ON secret FROM low",
    "GRANT USAGE ON SCHEMA s TO low",
    "GRANT USAGE ON SEQUENCE sq TO low",
    "ALTER DEFAULT PRIVILEGES FOR ROLE other GRANT SELECT ON TABLES TO low",
    "ALTER TABLE secret OWNER TO low",
    "ALTER VIEW v OWNER TO low",
    "ALTER MATERIALIZED VIEW mv OWNER TO low",
    "ALTER SCHEMA s OWNER TO low",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Auto,
    Tx,
    Implicit,
    ExtAuto,
    ExtTx,
}

const ROUTES: [Route; 5] = [
    Route::Auto,
    Route::Tx,
    Route::Implicit,
    Route::ExtAuto,
    Route::ExtTx,
];

/// テナント `t` に、運用者 `op` が所有する対象一式と、`ow` が所有する対象を作る。
pub(crate) fn world(core: &EngineCore, t: &str) {
    let mut unbound = operator(t);
    for r in ["op", "low", "ow", "other", "adm"] {
        ok(core, t, &mut unbound, &format!("CREATE ROLE {r}"));
    }
    let mut op = bound(t, OP, true);
    for sql in [
        "GRANT low TO op",
        "GRANT ow TO op",
        "GRANT adm TO op",
        "CREATE TABLE secret (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO secret (id, name) VALUES (1, 'x')",
        "CREATE VIEW v AS SELECT id FROM secret",
        "CREATE MATERIALIZED VIEW mv AS SELECT id FROM secret",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t (id INTEGER PRIMARY KEY)",
        "CREATE TYPE ty AS ENUM ('a')",
        "CREATE INDEX ix ON secret (name)",
        "CREATE FUNCTION f(a INTEGER) RETURNS INTEGER LANGUAGE sql AS 'SELECT a'",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
        "CREATE TRIGGER tr BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION tf()",
        "CREATE POLICY p ON secret USING (true)",
        "CREATE TABLE ot (id INTEGER PRIMARY KEY)",
        "INSERT INTO ot (id) VALUES (1)",
        "CREATE SCHEMA os",
        "CREATE MATERIALIZED VIEW om AS SELECT id FROM ot",
        "CREATE MATERIALIZED VIEW omx AS SELECT id FROM secret",
        "ALTER TABLE ot OWNER TO ow",
        "ALTER SCHEMA os OWNER TO ow",
        "ALTER MATERIALIZED VIEW om OWNER TO ow",
        "ALTER MATERIALIZED VIEW omx OWNER TO ow",
    ] {
        ok(core, t, &mut op, sql);
    }
}

fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label, &["t1"]);
    world(&core, "t1");
    (core, g)
}

/// 運用者が `role` へ切り替えたセッション。
fn switched(core: &EngineCore, t: &str, role: &str) -> SessionState {
    let mut s = bound(t, OP, true);
    ok(core, t, &mut s, &format!("SET ROLE {role}"));
    s
}

/// ロール `id` に直接束縛した、DDL 権限の無いセッション（比べる基準）。
pub(crate) fn direct(t: &str, id: u64) -> SessionState {
    bound(t, id, false)
}

fn tag(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 拡張クエリの 1 文（Parse → 再照合 → Bind → Describe → Execute。wire と同じ順）。
pub(crate) fn ext<'a>(
    core: &'a EngineCore,
    t: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    let r = (|| {
        let prepared = Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, txn, sql, &[])?);
        let refreshed = core.refresh_prepared_in_txn(s, txn, &prepared)?;
        let parsed = core.bind_refreshed_in_txn(s, txn, &refreshed, &[])?;
        core.describe_parsed_in_txn(s, txn, &parsed)?;
        core.execute_prepared_in_txn(&ctx(t), s, txn, &refreshed, &parsed)
    })();
    tag(r)
}

/// 拡張クエリの 1 文を、wire と同じく Sync 区間の暗黙 Tx を始めてから Execute する（占有を取る前の判定の 3 つ目の入口）。
/// 区間の Tx は取り消す。
pub(crate) fn ext_section(core: &EngineCore, t: &str, s: &mut SessionState, sql: &str) -> String {
    let mut txn = core.new_session_transaction();
    let r = (|| {
        let parsed = core
            .parse_sql_prepared_with_declared_in_session(s, sql, &[])
            .and_then(|p| core.bind_prepared_in_session(s, &p, &[]))?;
        if EngineCore::sync_section_starts_with(s, &parsed) {
            let start = s.clone();
            core.begin_sync_section_transaction(&mut txn, &start, &parsed)?;
        }
        core.execute_parsed_in_txn(&ctx(t), s, &mut txn, &parsed)
    })();
    txn.abort_implicit();
    tag(r)
}

/// `route` で 1 文を流す。明示 Tx・暗黙 Tx は流した後に必ず取り消す。
fn run_on(core: &EngineCore, t: &str, s: &mut SessionState, route: Route, sql: &str) -> String {
    let mut txn = core.new_session_transaction();
    match route {
        Route::Auto => code(core, t, s, sql),
        Route::ExtAuto => ext(core, t, s, &mut txn, sql),
        Route::Tx | Route::ExtTx => {
            assert_eq!(tx(core, t, s, &mut txn, "BEGIN"), "ok");
            let r = if route == Route::Tx {
                tx(core, t, s, &mut txn, sql)
            } else {
                ext(core, t, s, &mut txn, sql)
            };
            assert_eq!(tx(core, t, s, &mut txn, "ROLLBACK"), "ok");
            r
        }
        Route::Implicit => {
            core.begin_implicit_transaction_for(&mut txn, s, &[sql, "SELECT 1"])
                .expect("begin implicit");
            let r = tx(core, t, s, &mut txn, sql);
            txn.abort_implicit();
            r
        }
    }
}

/// 運用者の権限が効いているか（読み書き・`GRANT`・DDL の代表。書いた内容は取り消す）。
fn acts_as_operator(core: &EngineCore, s: &mut SessionState) -> bool {
    let results: Vec<bool> = [
        "SELECT id FROM secret",
        "UPDATE secret SET name = 'y' WHERE id = 1",
        "GRANT SELECT ON secret TO low",
        "GRANT other TO low",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
    ]
    .iter()
    .map(|sql| run_on(core, "t1", s, Route::Tx, sql) == "ok")
    .collect();
    assert!(
        results.iter().all(|r| *r == results[0]),
        "partially switched: {results:?}"
    );
    results[0]
}

/// 権限の無いロールへ切り替えた後は、全種類の文 × 全経路が `42501` で、直接束縛したセッションと文言まで一致する。
/// 初期ロールの全権限を併せ持つ運用者でも同じ。
#[test]
fn every_statement_is_denied_like_a_direct_login_of_the_target_role() {
    let (core, _g) = fixture("sql4676-denied");
    let mut wrong = Vec::new();
    for sql in DENIED_STATEMENTS {
        for route in ROUTES {
            let want = run_on(&core, "t1", &mut direct("t1", LOW), route, sql);
            assert!(want.starts_with("42501"), "direct {route:?} {sql}: {want}");
            for initial in [false, true] {
                let mut s = if initial {
                    initial_role("t1", OP, true)
                } else {
                    bound("t1", OP, true)
                };
                ok(&core, "t1", &mut s, "SET ROLE low");
                let got = run_on(&core, "t1", &mut s, route, sql);
                if got != want {
                    wrong.push(format!("{route:?} initial={initial} {sql}: {got}"));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} cells:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
    // 何も書かれておらず、元の権限も失われていない。
    assert!(acts_as_operator(&core, &mut bound("t1", OP, true)));
}

/// 上の文が権限以外の理由で拒否されていないことの対照。切り替えていない運用者は、どの文も `42501` にならない。
#[test]
fn the_same_statements_are_not_denied_without_set_role() {
    let (core, _g) = fixture("sql4676-control");
    for sql in DENIED_STATEMENTS {
        for back in ["", "RESET ROLE", "SET ROLE NONE", "SET ROLE op"] {
            let mut s = bound("t1", OP, true);
            if !back.is_empty() {
                ok(&core, "t1", &mut s, "SET ROLE low");
                ok(&core, "t1", &mut s, back);
            }
            let got = run_on(&core, "t1", &mut s, Route::Tx, sql);
            assert!(!got.starts_with("42501"), "{back:?} {sql}: {got}");
        }
    }
}

/// `RESET ROLE`・`SET ROLE NONE`・明示 Tx の `ROLLBACK`・`ROLLBACK TO` で戻り、`COMMIT` では戻らない。接続の層が処理する
/// `DISCARD ALL` は wire-server の試験が確かめる。
#[test]
fn operator_privilege_comes_back_with_the_session_role() {
    let (core, _g) = fixture("sql4676-back");
    let mut s = bound("t1", OP, true);
    for back in ["RESET ROLE", "SET ROLE NONE", "SET ROLE op"] {
        assert!(acts_as_operator(&core, &mut s), "before {back}");
        ok(&core, "t1", &mut s, "SET ROLE low");
        assert!(!acts_as_operator(&core, &mut s), "switched before {back}");
        ok(&core, "t1", &mut s, back);
    }
    assert!(acts_as_operator(&core, &mut s));

    const READ: &str = "SELECT id FROM secret";
    let mut t = core.new_session_transaction();
    let mut step = |s: &mut SessionState, sql: &str| tx(&core, "t1", s, &mut t, sql);
    // `ROLLBACK`: Tx の中の `SET ROLE` が取り消される。
    for sql in ["BEGIN", READ, "SET ROLE low"] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    assert!(step(&mut s, READ).starts_with("42501"));
    assert_eq!(step(&mut s, "ROLLBACK"), "ok");
    assert_eq!(s.current_role_id(), Some(OP));
    // `ROLLBACK TO`: 拒否で失敗した Tx も、切り替える前の SAVEPOINT へ戻れば続けられる。
    for sql in ["BEGIN", "SAVEPOINT a", "SET ROLE low"] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    assert!(step(&mut s, READ).starts_with("42501"));
    for sql in [
        "ROLLBACK TO a",
        READ,
        "GRANT SELECT ON secret TO low",
        "ROLLBACK",
    ] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    // 切り替えたまま始めた Tx の中でも、`RESET ROLE` は必ず通る。`ROLLBACK` で切り替えた状態へ戻る。
    ok(&core, "t1", &mut s, "SET ROLE low");
    let mut t = core.new_session_transaction();
    let mut step = |s: &mut SessionState, sql: &str| tx(&core, "t1", s, &mut t, sql);
    for sql in ["BEGIN READ ONLY", "RESET ROLE", READ, "ROLLBACK"] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    assert!(!acts_as_operator(&core, &mut s));
    // `COMMIT`: 切り替えは残る。
    ok(&core, "t1", &mut s, "RESET ROLE");
    for sql in ["BEGIN", "SET ROLE low", "COMMIT"] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    assert!(!acts_as_operator(&core, &mut s));
}

/// どのロールへ切り替えられるかは、切り替えた後もセッションのロールで決まる。`low` は `ow` のメンバーではない。
#[test]
fn set_role_is_still_authorized_by_the_session_role() {
    let (core, _g) = fixture("sql4676-target");
    let mut s = switched(&core, "t1", "low");
    ok(&core, "t1", &mut s, "SET ROLE ow");
    assert_eq!(s.current_role_id(), Some(OW));
    assert_eq!(s.session_role_id(), Some(OP));
    // メンバーでないロール・不在のロールは、運用者でも従来どおり拒否し、切り替えを変えない。
    assert!(code(&core, "t1", &mut s, "SET ROLE other").starts_with("42501"));
    assert!(code(&core, "t1", &mut s, "SET ROLE nosuch").starts_with("42704"));
    assert_eq!(s.current_role_id(), Some(OW));
    let mut low = direct("t1", LOW);
    assert!(code(&core, "t1", &mut low, "SET ROLE ow").starts_with("42501"));
}

/// 切り替え先が対象の所有者でも、応答は所有者に直接束縛したセッションと一致する（運用者の分の上乗せが無い）。
///
/// `postgres:17.11` との差は、共有カタログの DDL（`ALTER TABLE ADD COLUMN`・`DROP TABLE`・`CREATE TABLE os.x`）だけ。
/// PostgreSQL は所有者・`CREATE` 権限の保持者に許すが、本 DB は所有者が直接ログインしても `42501` にする。
// intentional: docs/design/role-privilege-model.md
// 根拠の節: 「`SET ROLE` の間の運用者権限」
#[test]
fn switching_to_an_owner_gives_exactly_the_owner_privileges() {
    let (core, _g) = fixture("sql4676-owner");
    for (sql, allowed) in [
        ("SELECT id FROM ot", true),
        ("INSERT INTO ot (id) VALUES (9)", true),
        ("GRANT SELECT ON ot TO low", true),
        ("REFRESH MATERIALIZED VIEW om", true),
        ("DROP SCHEMA os", true),
        // 所有者でも本文の表の `SELECT` が無い matview・自分の物でない表・メンバーでないロールへの譲渡。
        ("REFRESH MATERIALIZED VIEW omx", false),
        ("SELECT id FROM secret", false),
        ("ALTER TABLE ot OWNER TO low", false),
        ("ALTER TABLE ot ADD COLUMN c INTEGER", false),
        ("DROP TABLE ot CASCADE", false),
        ("CREATE TABLE os.x (id INTEGER PRIMARY KEY)", false),
        ("CREATE TABLE n1 (id INTEGER PRIMARY KEY)", false),
    ] {
        for route in [Route::Tx, Route::ExtTx] {
            let want = run_on(&core, "t1", &mut direct("t1", OW), route, sql);
            let got = run_on(&core, "t1", &mut switched(&core, "t1", "ow"), route, sql);
            assert_eq!(got, want, "{route:?} {sql}");
            assert_eq!(got == "ok", allowed, "{route:?} {sql}: {got}");
            assert!(
                allowed || got.starts_with("42501"),
                "{route:?} {sql}: {got}"
            );
        }
    }
}

/// 切り替え先が列や一部の操作の権限だけを持つときも、応答は直接束縛したセッションと一致する（表全体・運用者の権限が
/// 残らない）。
#[test]
fn switching_to_a_partially_granted_role_gives_exactly_its_grants() {
    let (core, _g) = fixture("sql4676-partial");
    let mut op = bound("t1", OP, true);
    for sql in [
        "GRANT SELECT (id), INSERT (id), UPDATE (name) ON secret TO adm",
        "GRANT SELECT ON v TO adm",
        "GRANT USAGE ON SCHEMA s TO adm",
        "GRANT INSERT ON s.t TO adm",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    for (sql, allowed) in [
        ("SELECT id FROM secret", true),
        ("SELECT name FROM secret", false),
        ("SELECT * FROM secret", false),
        ("SELECT id FROM secret WHERE name = 'x'", false),
        ("INSERT INTO secret (id) VALUES (9)", true),
        ("INSERT INTO secret (id, name) VALUES (9, 'z')", false),
        ("UPDATE secret SET name = 'y' WHERE id = 1", true),
        ("UPDATE secret SET id = 5 WHERE id = 1", false),
        ("DELETE FROM secret WHERE id = 1", false),
        // 付与の権利が無い権限の `GRANT`・`REVOKE` は、何も変えずに成功する（下で確かめる。`GRANT` は PG17 の実測と同じ）。
        ("GRANT SELECT (id) ON secret TO low", true),
        ("REVOKE SELECT (id) ON secret FROM adm", true),
        ("SELECT id FROM v", true),
        ("SELECT id FROM mv", false),
        ("INSERT INTO s.t (id) VALUES (1)", true),
        ("SELECT id FROM s.t", false),
    ] {
        for route in [Route::Tx, Route::Implicit, Route::ExtTx] {
            let want = run_on(&core, "t1", &mut direct("t1", ADM), route, sql);
            let got = run_on(&core, "t1", &mut switched(&core, "t1", "adm"), route, sql);
            assert_eq!(got, want, "{route:?} {sql}");
            assert_eq!(got == "ok", allowed, "{route:?} {sql}: {got}");
            assert!(
                allowed || got.starts_with("42501"),
                "{route:?} {sql}: {got}"
            );
        }
    }
    let mut s = switched(&core, "t1", "adm");
    ok(&core, "t1", &mut s, "GRANT SELECT (id) ON secret TO low");
    ok(&core, "t1", &mut s, "REVOKE SELECT (id) ON secret FROM adm");
    const READ: &str = "SELECT id FROM secret";
    assert!(code(&core, "t1", &mut direct("t1", LOW), READ).starts_with("42501"));
    ok(&core, "t1", &mut direct("t1", ADM), READ);
}

/// 切り替え先が別の運用者（`--ddl-allowed-users` に載るロール）でも、運用者権限は移らない。PostgreSQL は切り替え先の
/// `SUPERUSER` 属性で判定するが、運用者かどうかは接続の認証で決まりロールの属性ではないため、狭い側に倒す。
// intentional: docs/design/role-privilege-model.md
// 根拠の節: 「`SET ROLE` の間の運用者権限」
#[test]
fn switching_to_another_operator_role_does_not_carry_the_privilege() {
    let (core, _g) = fixture("sql4676-adm");
    assert!(acts_as_operator(&core, &mut bound("t1", ADM, true)));
    let mut s = switched(&core, "t1", "adm");
    assert!(!acts_as_operator(&core, &mut s));
    ok(&core, "t1", &mut s, "RESET ROLE");
    assert!(acts_as_operator(&core, &mut s));
}

/// 運用者として Parse した文は、切り替えた後の実行で今のロールで判定する（読み書き・`GRANT`・DDL）。戻せばまた通る。
#[test]
fn prepared_statements_are_judged_by_the_role_at_execution() {
    let (core, _g) = fixture("sql4676-prepared");
    for sql in [
        "SELECT id FROM secret",
        "UPDATE secret SET name = 'y' WHERE id = 1",
        "GRANT SELECT ON secret TO low",
        "GRANT other TO low",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
        "CREATE ROLE nr",
        "REFRESH MATERIALIZED VIEW mv",
        "ALTER TABLE secret OWNER TO low",
    ] {
        let mut s = bound("t1", OP, true);
        let mut t = core.new_session_transaction();
        let prepared = Arc::new(
            core.parse_sql_prepared_with_declared_in_txn(&s, &t, sql, &[])
                .expect("parse as operator"),
        );
        let refreshed = core
            .refresh_prepared_in_txn(&s, &t, &prepared)
            .expect("refresh as operator");
        let parsed = core
            .bind_refreshed_in_txn(&s, &t, &refreshed, &[])
            .expect("bind as operator");
        // Bind まで済んだ portal を、切り替えた後に実行する。
        ok(&core, "t1", &mut s, "SET ROLE low");
        // wire の Execute と同じく、実行の前に読み取り権限を今の主体で再検査する。
        assert!(s.object_privileges_enforced(), "{sql}");
        let got = tag(core
            .recheck_prepared_read_privileges_in_txn(&s, &t, &refreshed, &parsed)
            .and_then(|()| {
                core.execute_prepared_in_txn(&ctx("t1"), &mut s, &mut t, &refreshed, &parsed)
            }));
        assert!(got.starts_with("42501"), "bound portal {sql}: {got}");
        // 準備済み文を Bind し直して実行する。
        let again = (|| {
            let r = core.refresh_prepared_in_txn(&s, &t, &prepared)?;
            let p = core.bind_refreshed_in_txn(&s, &t, &r, &[])?;
            core.execute_prepared_in_txn(&ctx("t1"), &mut s, &mut t, &r, &p)
        })();
        let got = tag(again);
        assert!(got.starts_with("42501"), "re-bound {sql}: {got}");
        ok(&core, "t1", &mut s, "RESET ROLE");
        assert_eq!(ext(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
        if sql.starts_with("ALTER TABLE") {
            break;
        }
    }
}

/// 関数・`DO`・トリガの本体は、呼び出したときの今のロールで判定する（`SECURITY DEFINER` は未対応の `0A000`）。
// intentional: docs/design/role-privilege-model.md
// 根拠の節: 「`SET ROLE` の間の運用者権限」
#[test]
fn routine_bodies_run_with_the_switched_role() {
    let (core, _g) = fixture("sql4676-body");
    let mut op = bound("t1", OP, true);
    for sql in [
        "CREATE FUNCTION rd() RETURNS BIGINT LANGUAGE sql AS 'SELECT count(*) FROM secret'",
        "CREATE FUNCTION wr() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN UPDATE secret SET name = ''t'' WHERE id = 1; RETURN NEW; END'",
        "CREATE TABLE s.inbox (id INTEGER PRIMARY KEY)",
        "CREATE TRIGGER itr BEFORE INSERT ON s.inbox FOR EACH ROW EXECUTE FUNCTION wr()",
        "GRANT USAGE ON SCHEMA s TO low",
        "GRANT INSERT ON s.inbox TO low",
    ] {
        ok(&core, "t1", &mut op, sql);
    }
    let definer =
        "CREATE FUNCTION sd() RETURNS BIGINT SECURITY DEFINER LANGUAGE sql AS 'SELECT count(*) FROM secret'";
    assert!(code(&core, "t1", &mut op, definer).starts_with("0A000"));
    for sql in [
        "SELECT rd()",
        "DO 'BEGIN UPDATE secret SET name = ''d'' WHERE id = 1; END'",
        "INSERT INTO s.inbox (id) VALUES (1)",
    ] {
        for route in ROUTES {
            // 関数は wire の handshake と同じく、接続のはじめに読み込む。
            let mut s = switched(&core, "t1", "low");
            let mut low = direct("t1", LOW);
            for session in [&mut s, &mut low] {
                core.load_session_udfs(&ctx("t1"), session)
                    .expect("load functions");
            }
            let got = run_on(&core, "t1", &mut s, route, sql);
            let want = run_on(&core, "t1", &mut low, route, sql);
            assert!(got.starts_with("42501"), "{route:?} {sql}: {got}");
            assert_eq!(got, want, "{route:?} {sql}");
        }
        assert_eq!(run_on(&core, "t1", &mut op, Route::Tx, sql), "ok", "{sql}");
    }
}

/// 開いているカーソル。通常のカーソルの `FETCH` は、`DECLARE` で確定した結果を読むだけなので切り替えた後も続く
/// （`postgres:17.11` と同じ）。Tx を越えて残るカーソルは、切り替えた後は見えない（`34000`）。新しい `DECLARE` は `42501`。
#[test]
fn open_cursors_after_set_role() {
    let (core, _g) = fixture("sql4676-cursor");
    let mut s = bound("t1", OP, true);
    let mut t = core.new_session_transaction();
    let mut step = |s: &mut SessionState, sql: &str| tx(&core, "t1", s, &mut t, sql);
    for sql in [
        "BEGIN",
        "DECLARE c CURSOR FOR SELECT id FROM secret",
        "SET ROLE low",
        "FETCH 1 FROM c",
    ] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    let denied = step(&mut s, "DECLARE c2 CURSOR FOR SELECT id FROM secret");
    assert!(denied.starts_with("42501"), "{denied}");
    assert_eq!(step(&mut s, "ROLLBACK"), "ok");
    for sql in [
        "BEGIN",
        "DECLARE h CURSOR WITH HOLD FOR SELECT id FROM secret",
        "COMMIT",
        "SET ROLE low",
    ] {
        assert_eq!(step(&mut s, sql), "ok", "{sql}");
    }
    let hidden = step(&mut s, "FETCH 1 FROM h");
    assert!(hidden.starts_with("34000"), "{hidden}");
    assert_eq!(step(&mut s, "RESET ROLE"), "ok");
    assert_eq!(step(&mut s, "FETCH 1 FROM h"), "ok");
}

/// 切り替えた後は、対象の有無を応答で区別できない（運用者の `42P01`・`42809` の細かい応答が残らない）。
#[test]
fn missing_objects_answer_like_a_direct_login() {
    let (core, _g) = fixture("sql4676-oracle");
    for sql in [
        "REFRESH MATERIALIZED VIEW nosuch",
        "REFRESH MATERIALIZED VIEW secret",
        "REFRESH MATERIALIZED VIEW nosuch.mv",
        "REFRESH MATERIALIZED VIEW s.nosuch",
        "ALTER TABLE nosuch OWNER TO low",
        "ALTER TABLE secret OWNER TO nosuch",
        "GRANT nosuch TO low",
        "DROP TABLE nosuch",
        "DROP SCHEMA nosuch",
        "CREATE TABLE nosuch.x (id INTEGER PRIMARY KEY)",
        "ALTER DEFAULT PRIVILEGES FOR ROLE nosuch GRANT SELECT ON TABLES TO low",
        "SELECT id FROM nosuch",
        "SELECT id FROM s.nosuch",
    ] {
        for route in ROUTES {
            let want = run_on(&core, "t1", &mut direct("t1", LOW), route, sql);
            let got = run_on(&core, "t1", &mut switched(&core, "t1", "low"), route, sql);
            assert_eq!(got, want, "{route:?} {sql}");
        }
    }
}

/// ロールに束縛されていない運用者（ロールの無いテナント）は変わらない。`SET ROLE` は `42501` で、`RESET ROLE` は何も
/// 変えず、DDL・読み書きは通る。
#[test]
fn unbound_operator_is_unchanged() {
    let (core, _g) = fixture("sql4676-unbound");
    let mut s = operator("t1");
    assert!(code(&core, "t1", &mut s, "SET ROLE low").starts_with("42501"));
    for sql in [
        "RESET ROLE",
        "SET ROLE NONE",
        "SELECT id FROM secret",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
        "CREATE ROLE nr",
        "REFRESH MATERIALIZED VIEW mv",
        "DROP TABLE n1",
    ] {
        ok(&core, "t1", &mut s, sql);
    }
}

/// 3 テナント。他テナントが同じ名前のロールを持つ世界（`t2`）でも持たない世界（`t3`）でも、`t1` の切り替えは他テナントの
/// セッションの権限を変えず、他テナントのロールへは切り替えられない。
#[test]
fn switching_does_not_reach_other_tenants() {
    let (core, _g) = fixture("sql4676-tenants");
    let mut t2_admin = operator("t2");
    for r in ["op", "low", "only_t2"] {
        ok(&core, "t2", &mut t2_admin, &format!("CREATE ROLE {r}"));
    }
    // ロール ID は全テナントで通し番号（`t2` の `op` は `t1` の 5 つの次）。
    let mut t2 = bound("t2", 6, true);
    ok(&core, "t2", &mut t2, "GRANT low TO op");
    ok(
        &core,
        "t2",
        &mut t2,
        "INSERT INTO secret (id, name) VALUES (7, 'b')",
    );
    let mut t3 = operator("t3");

    let mut s = switched(&core, "t1", "low");
    assert!(code(&core, "t1", &mut s, "SELECT id FROM secret").starts_with("42501"));
    assert!(code(&core, "t1", &mut s, "SET ROLE only_t2").starts_with("42704"));
    ok(&core, "t2", &mut t2, "SELECT id FROM secret");
    ok(&core, "t2", &mut t2, "GRANT SELECT ON secret TO low");
    ok(
        &core,
        "t3",
        &mut t3,
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
    );
    // `t2` での付与は、`t1` の同じ名前のロールに効かない。
    assert!(code(&core, "t1", &mut s, "SELECT id FROM secret").starts_with("42501"));
    let mut t2_low = bound("t2", 6, true);
    ok(&core, "t2", &mut t2_low, "SET ROLE low");
    ok(&core, "t2", &mut t2_low, "SELECT id FROM secret");
    assert!(code(&core, "t2", &mut t2_low, "DELETE FROM secret").starts_with("42501"));
}

/// DDL を積んだ Tx で切り替えた後も、運用者権限は外れたままになる（Issue #4354・#4676）。切り替え先の権限だけで
/// 判定し、`ROLLBACK` は切り替えを戻す。`COMMIT` は切り替えを残す。
#[test]
fn role_switch_after_ddl_drops_operator_privilege_until_reset() {
    let (core, _g) = fixture("sql4676-after-ddl");
    let mut s = bound("t1", OP, true);
    let mut t = core.new_session_transaction();
    for pre in [
        "BEGIN",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
        "SET ROLE low",
    ] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, pre), "ok", "{pre}");
    }
    assert_ne!(s.current_role_id(), Some(OP));
    let got = tx(&core, "t1", &mut s, &mut t, "CREATE TABLE n2 (id INTEGER)");
    assert!(got.starts_with("42501"), "{got}");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");
    assert_eq!(s.current_role_id(), Some(OP));

    for pre in [
        "BEGIN",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
        "SET ROLE low",
    ] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, pre), "ok", "{pre}");
    }
    let got = tx(&core, "t1", &mut s, &mut t, "SELECT id FROM secret");
    assert!(got.starts_with("42501"), "{got}");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");

    // 他テナントにだけ在るロールは、DDL の後でも不在と同じ `42704`。
    for pre in ["BEGIN", "CREATE TABLE n1 (id INTEGER PRIMARY KEY)"] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, pre), "ok", "{pre}");
    }
    let got = tx(&core, "t1", &mut s, &mut t, "SET ROLE only_t2");
    assert!(got.starts_with("42704"), "{got}");
    assert_eq!(tx(&core, "t1", &mut s, &mut t, "ROLLBACK"), "ok");

    for sql in [
        "BEGIN",
        "CREATE TABLE n1 (id INTEGER PRIMARY KEY)",
        "SET ROLE low",
        "RESET ROLE",
        "CREATE TABLE n2 (id INTEGER PRIMARY KEY)",
        "SET ROLE low",
        "COMMIT",
    ] {
        assert_eq!(tx(&core, "t1", &mut s, &mut t, sql), "ok", "{sql}");
    }
    assert_ne!(s.current_role_id(), Some(OP));
}
