//! ポリシー・行セキュリティの適用点が、同じ write txn に積んだ定義へ従うことの単体テスト（SQL-80・RLS-13・Issue #3751）。
//!
//! ゲートの内側の実行入口（`read_only_in_active_txn`・各書き込みのフォーム関数）を直接呼ぶ。期待値は「同じ DDL を
//! autocommit で確定した別 DB の結果」（オラクル）と一致することで固定し、確定済みの定義（古い定義）の結果とは別物であることも確かめる。
//! 入口での受理は `tests/sql_t40_up` の `sql3751`・`sql4150` が固定する。

use super::{EngineCore, InsertSchemaLookup};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::DeleteStatement;
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::tenant::WriteTarget;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

use super::ParsedSql;

pub(super) const TENANT: &str = "t1";

pub(super) fn ctx_for(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(super) fn ctx() -> PolicyContext {
    ctx_for(TENANT)
}

pub(super) fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

/// 表の所有者（ロール ID 1。運用者権限つき）。
pub(super) fn alice() -> SessionState {
    let mut s = operator();
    s.bind_role_ids(1, 1);
    s
}

/// 非所有者（ロール ID 2。DDL 権限なし。`docs` へ DML を GRANT 済み）。
pub(super) fn bob() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(2, 2);
    s
}

type Subject = (&'static str, fn() -> SessionState);

pub(super) const SUBJECTS: [Subject; 3] = [("operator", operator), ("alice", alice), ("bob", bob)];

/// 確定済みの定義 A（`lang = 'en'`）と、行 4 件（en・en・ja・fr）を持つ DB。`enabled` で ENABLE の有無を選ぶ。
pub(super) fn fixture(enabled: bool) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path("policy_write_txn");
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut op = operator();
    for sql in ["CREATE ROLE alice", "CREATE ROLE bob"] {
        core.execute_sql_in_session(&ctx(), &mut op, sql)
            .expect("create role");
    }
    let mut a = alice();
    let mut setup = vec![
        "CREATE TABLE docs (id BIGINT PRIMARY KEY, lang TEXT, embedding VECTOR(2) NOT NULL)",
        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON docs TO bob",
        "INSERT INTO docs (id, lang, embedding) VALUES (1, 'en', '[1,0]'), (2, 'en', '[0.9,0.1]'), (3, 'ja', '[0.5,0.5]'), (4, 'fr', '[0,1]')",
        "CREATE POLICY pa ON docs FOR ALL USING (lang = 'en')",
    ];
    if enabled {
        setup.push("ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    }
    for sql in setup {
        if let Err(e) = core.execute_sql_in_session(&ctx(), &mut a, sql) {
            panic!("{sql} must succeed: {} {e}", e.wire_code());
        }
    }
    (core, guard)
}

/// 結果の比較用の文字列（成功は内容、失敗は SQLSTATE と文言）。
pub(super) fn norm(r: Result<SqlOutcome, crate::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(o) => format!("ok {o:?}"),
        Err(e) => format!("err {} {e}", e.wire_code()),
    }
}

/// 後続文の許可リストを通さず、ゲートの内側の実行入口へ直接渡す（テスト専用。本番の入口は変えない）。
pub(super) fn bypass<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> String {
    let c = ctx();
    let _scope = super::session_time_zone_scope(s);
    let parsed = core.parse_sql(sql).expect("parse");
    let w = txn.write_txn().expect("writer held");
    let target = WriteTarget::InTxn(w);
    let r = match &parsed {
        ParsedSql::Statement(stmt) => core.read_only_in_active_txn(&c, s, txn, stmt.clone()),
        ParsedSql::Insert(stmt) => {
            let lookup = InsertSchemaLookup::new(&core.storage);
            core.execute_insert_form(target, &c, stmt, &lookup)
                .map(SqlOutcome::Insert)
        }
        ParsedSql::Delete(DeleteStatement::Predicate(v)) => core
            .execute_predicate_delete_form(target, &c, s, v)
            .map(SqlOutcome::Delete),
        ParsedSql::Delete(DeleteStatement::SingleRow(v)) => core
            .execute_delete_form(target, &c, v)
            .map(SqlOutcome::Delete),
        ParsedSql::Update(stmt) => core
            .execute_predicate_update_form(target, &c, s, stmt)
            .map(SqlOutcome::Update),
        ParsedSql::Truncate(stmt) => {
            let recheck = crate::sql::privilege_gate::write::RelationPrivilegeRecheck::for_session(
                s,
                c.tenant_id(),
                crate::catalog::privilege::PRIV_TRUNCATE,
            );
            crate::sql::exec::execute_truncate_in(
                target,
                &c,
                stmt,
                core.ledger_mode,
                Some(&core.trigger_runtime.bind(core)),
                recheck.as_ref(),
            )
            .map(SqlOutcome::Truncate)
        }
        _ => panic!("unsupported form in test: {sql}"),
    };
    norm(r)
}

pub(super) fn exec_ok(core: &EngineCore, s: &mut SessionState, sql: &str) {
    if let Err(e) = core.execute_sql_in_session(&ctx(), s, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

pub(super) fn tx_ok<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

pub(super) fn auto(core: &EngineCore, s: &mut SessionState, sql: &str) -> String {
    norm(core.execute_sql_in_session(&ctx(), s, sql))
}

/// 読み取りの適用点（通常・集計・GROUP BY・窓・JOIN・集合演算・検索）。
pub(super) const READS: [(&str, &str); 7] = [
    ("scan", "SELECT id, lang FROM docs"),
    ("aggregate", "SELECT count(*) FROM docs"),
    ("group_by", "SELECT lang, count(*) FROM docs GROUP BY lang"),
    (
        "window",
        "SELECT id, row_number() OVER (ORDER BY id) FROM docs",
    ),
    (
        "join",
        "SELECT a.id, b.id FROM docs a JOIN docs b ON a.lang = b.lang",
    ),
    (
        "set_op",
        "SELECT id FROM docs UNION ALL SELECT id FROM docs",
    ),
    (
        "search",
        "SELECT id FROM docs ORDER BY embedding <=> '[1,0]' LIMIT 10",
    ),
];

/// 書き込みの適用点（INSERT の WITH CHECK・UPDATE と DELETE の述語形と id 形・TRUNCATE）。
pub(super) const WRITES: [(&str, &str); 7] = [
    (
        "insert_en",
        "INSERT INTO docs (id, lang, embedding) VALUES (10, 'en', '[1,1]')",
    ),
    (
        "insert_ja",
        "INSERT INTO docs (id, lang, embedding) VALUES (11, 'ja', '[1,1]')",
    ),
    ("update_pred", "UPDATE docs SET lang = 'en' WHERE id > 0"),
    ("update_id", "UPDATE docs SET lang = 'ja' WHERE id = 3"),
    ("delete_pred", "DELETE FROM docs WHERE id > 0"),
    ("delete_id", "DELETE FROM docs WHERE id = 3"),
    ("truncate", "TRUNCATE docs"),
];

/// 定義の変更（確定済みは `enabled` 引数の状態で ENABLE 済み・ポリシー A）。`changes` は読みの結果が A のときと変わるか。
pub(super) struct DdlCase {
    pub name: &'static str,
    pub enabled: bool,
    pub ddl: &'static [&'static str],
    pub changes: bool,
}

pub(super) const CASES: &[DdlCase] = &[
    DdlCase {
        name: "alter_using",
        enabled: true,
        ddl: &["ALTER POLICY pa ON docs USING (lang = 'ja')"],
        changes: true,
    },
    DdlCase {
        name: "create_second_policy",
        enabled: true,
        ddl: &["CREATE POLICY pb ON docs FOR ALL USING (lang = 'ja')"],
        changes: true,
    },
    DdlCase {
        name: "drop_policy",
        enabled: true,
        ddl: &["DROP POLICY pa ON docs"],
        changes: true,
    },
    DdlCase {
        name: "rename_policy",
        enabled: true,
        ddl: &["ALTER POLICY pa ON docs RENAME TO pz"],
        changes: false,
    },
    DdlCase {
        name: "disable",
        enabled: true,
        ddl: &["ALTER TABLE docs DISABLE ROW LEVEL SECURITY"],
        changes: true,
    },
    DdlCase {
        name: "enable",
        enabled: false,
        ddl: &["ALTER TABLE docs ENABLE ROW LEVEL SECURITY"],
        changes: true,
    },
    DdlCase {
        name: "force",
        enabled: true,
        ddl: &["ALTER TABLE docs FORCE ROW LEVEL SECURITY"],
        changes: false,
    },
    DdlCase {
        name: "no_force",
        enabled: true,
        ddl: &[
            "ALTER TABLE docs FORCE ROW LEVEL SECURITY",
            "ALTER TABLE docs NO FORCE ROW LEVEL SECURITY",
        ],
        changes: false,
    },
    DdlCase {
        name: "create_then_drop_in_tx",
        enabled: true,
        ddl: &[
            "CREATE POLICY pb ON docs FOR ALL USING (lang = 'ja')",
            "DROP POLICY pa ON docs",
        ],
        changes: true,
    },
];

/// 同じ DDL を autocommit で確定した別 DB で `sqls` を実行した結果（オラクル）。書き込みは文ごとに新しい DB で流す。
fn oracle(case: &DdlCase, subject: fn() -> SessionState, sql: &str, rs_off: bool) -> String {
    let (core, _g) = fixture(case.enabled);
    let mut a = alice();
    for d in case.ddl {
        exec_ok(&core, &mut a, d);
    }
    let mut s = subject();
    if rs_off {
        exec_ok(&core, &mut s, "SET row_security = off");
    }
    auto(&core, &mut s, sql)
}

fn baseline(case: &DdlCase, subject: fn() -> SessionState, sql: &str, rs_off: bool) -> String {
    let (core, _g) = fixture(case.enabled);
    let mut s = subject();
    if rs_off {
        exec_ok(&core, &mut s, "SET row_security = off");
    }
    auto(&core, &mut s, sql)
}

/// DDL を積んだ Tx の中で、ゲートの内側から `sql` を実行した結果。
/// 書き込みの副作用は `ROLLBACK` で捨てるため、同じ DB で続けて流せる。
fn in_txn(
    core: &EngineCore,
    case: &DdlCase,
    subject: fn() -> SessionState,
    sqls: &[&str],
    rs_off: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    for sql in sqls {
        let mut s = subject();
        if rs_off {
            exec_ok(core, &mut s, "SET row_security = off");
        }
        let mut a = alice();
        let mut txn = core.new_session_transaction();
        tx_ok(core, &mut a, &mut txn, "BEGIN");
        for d in case.ddl {
            tx_ok(core, &mut a, &mut txn, d);
        }
        out.push(bypass(core, &mut s, &mut txn, sql));
        tx_ok(core, &mut a, &mut txn, "ROLLBACK");
    }
    out
}

/// 読みの全適用点が、積んだ定義の結果（オラクル）と一致し、定義が変わる場合は確定済みの結果とは別物になる。
#[test]
fn read_points_follow_the_definitions_stacked_in_the_txn() {
    for case in CASES {
        for (who, subject) in SUBJECTS {
            let (core, _g) = fixture(case.enabled);
            let sqls: Vec<&str> = READS.iter().map(|(_, q)| *q).collect();
            let got = in_txn(&core, case, subject, &sqls, false);
            for ((shape, q), got) in READS.iter().zip(&got) {
                let want = oracle(case, subject, q, false);
                assert_eq!(got, &want, "{} {who} {shape}", case.name);
                let base = baseline(case, subject, q, false);
                if *shape == "scan" {
                    assert_eq!(
                        got != &base,
                        case.changes,
                        "{} {who} scan vs stale",
                        case.name
                    );
                }
            }
        }
    }
}

/// 書きの全適用点（WITH CHECK・対象件数・TRUNCATE）が、積んだ定義の結果（オラクル）と一致する。
#[test]
fn write_points_follow_the_definitions_stacked_in_the_txn() {
    for case in CASES {
        for (who, subject) in SUBJECTS {
            let (core, _g) = fixture(case.enabled);
            let sqls: Vec<&str> = WRITES.iter().map(|(_, q)| *q).collect();
            let got = in_txn(&core, case, subject, &sqls, false);
            for ((shape, q), got) in WRITES.iter().zip(&got) {
                assert_eq!(
                    got,
                    &oracle(case, subject, q, false),
                    "{} {who} {shape}",
                    case.name
                );
            }
        }
    }
}

/// 書きの結果が定義ごとに変わること（INSERT の WITH CHECK が A と B で反転する）。オラクルが全部同じ値の空振りを防ぐ。
#[test]
fn insert_check_flips_with_the_stacked_policy() {
    let alter = &CASES[0];
    let (core, _g) = fixture(true);
    let got = in_txn(&core, alter, operator, &[WRITES[0].1, WRITES[1].1], false);
    assert!(
        got[0].starts_with("err "),
        "en must violate the new check: {}",
        got[0]
    );
    assert!(
        got[1].starts_with("ok "),
        "ja must pass the new check: {}",
        got[1]
    );
    let base_en = baseline(alter, operator, WRITES[0].1, false);
    assert!(
        base_en.starts_with("ok "),
        "en passes the confirmed check: {base_en}"
    );
}

/// `row_security = off` の拒否が、積んだ ENABLE・DISABLE に追従する。
#[test]
fn row_security_off_follows_stacked_enable_and_disable() {
    for case in CASES
        .iter()
        .filter(|c| matches!(c.name, "disable" | "enable" | "alter_using"))
    {
        for (who, subject) in SUBJECTS {
            let (core, _g) = fixture(case.enabled);
            for (shape, q) in [READS[0], WRITES[0], WRITES[6]] {
                let got = in_txn(&core, case, subject, &[q], true).remove(0);
                assert_eq!(
                    got,
                    oracle(case, subject, q, true),
                    "{} {who} {shape}",
                    case.name
                );
            }
        }
    }
}

/// `FORCE` の印は write txn の中でだけ立ち、確定済みは COMMIT まで・ROLLBACK 後も立たない（Issue #4150）。
#[test]
fn force_is_visible_only_inside_the_write_txn() {
    use crate::catalog::row_security::row_security_state_in_txn;
    let (core, _g) = fixture(true);
    let confirmed = || {
        core.storage_for_test()
            .table_row_security(TENANT, "docs")
            .expect("confirmed state")
    };
    assert!(!confirmed().forced);
    let mut a = alice();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut a, &mut txn, "BEGIN");
    tx_ok(
        &core,
        &mut a,
        &mut txn,
        "ALTER TABLE docs FORCE ROW LEVEL SECURITY",
    );
    let w = txn.write_txn().expect("write txn");
    let inside = row_security_state_in_txn(w, TENANT, "docs").expect("state in txn");
    assert!(inside.enabled && inside.forced);
    assert!(!confirmed().forced);
    tx_ok(&core, &mut a, &mut txn, "ROLLBACK");
    assert!(!confirmed().forced);
}

/// `TO` の名前付きロールは autocommit・Tx 内とも同じ結果になる。実在すれば受理し、不在は同じ SQLSTATE で拒否する。
#[test]
fn named_role_target_resolves_identically_in_both_paths() {
    let (core, _g) = fixture(true);
    let mut a = alice();
    for target in ["alice", "ghost", "CURRENT_USER"] {
        let sql = format!("CREATE POLICY px ON docs FOR ALL TO {target} USING (lang = 'en')");
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut a, &mut txn, "BEGIN");
        let got = norm(core.execute_sql_in_txn(&ctx(), &mut a, &mut txn, &sql));
        tx_ok(&core, &mut a, &mut txn, "ROLLBACK");
        let want = auto(&core, &mut a, &sql);
        assert_eq!(got, want, "{target}");
        assert_eq!(
            want.starts_with("ok "),
            target != "ghost",
            "{target}: {want}"
        );
        if target != "ghost" {
            auto(&core, &mut a, "DROP POLICY px ON docs");
        }
    }
}
