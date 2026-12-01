//! VIEW の事前検査（列別名の突合・`WITH CHECK OPTION` の宣言検査・`CREATE OR REPLACE VIEW` の計画）が、
//! 確定済みカタログのほかに共有 write txn も読み取り元にできること（Issue #3728・SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`「#3728 の実装記録」）の単体テスト。
//!
//! 本番の呼び出し元（自動コミットの腕・Tx の `CreateView` の腕・`execute_create_or_replace_view_in_txn`）は
//! すべて `None`（確定済みカタログ）を渡す。write txn の経路は、DDL を積んだ後の受理を結線する後続 Issue
//! （#3750・#3701 の子）が使う土台で、ここでは `txn.write_txn()` を直接渡して固定する。DDL の後の拒否
//! （`0A000`）が従来どおり残ることもあわせて固定する。検査はカタログ（表・ビューの定義）だけを読み、行は
//! 読まない。

use super::{EngineCore, ParsedSql};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedCreateView};
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const CREATE_T: &str = "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)";

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn tx_ok<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
        .unwrap_or_else(|e| panic!("{sql}: {} {e}", e.wire_code()));
}

fn tx_err<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> SqlSurfaceError {
    core.execute_sql_in_txn(&ctx(tenant), s, txn, sql)
        .expect_err(sql)
}

/// 本番と同じ解析経路で `CREATE [OR REPLACE] VIEW` を `ValidatedCreateView` にする。
fn view_stmt(core: &EngineCore, sql: &str) -> ValidatedCreateView {
    match core
        .parse_sql(sql)
        .unwrap_or_else(|e| panic!("parse {sql}: {e}"))
    {
        ParsedSql::CreateView(stmt) => stmt,
        _ => panic!("not a CREATE VIEW: {sql}"),
    }
}

fn view_def(stmt: &ValidatedCreateView) -> crate::catalog::ViewDef {
    crate::catalog::ViewDef {
        base_relation: stmt.base_relation().to_string(),
        body_sql: stmt.body_sql().to_string(),
        column_aliases: stmt.column_aliases().to_vec(),
        check_option: stmt.check_option(),
    }
}

/// 結果の同値比較用（SQLSTATE と文言）。
fn shape<T>(r: Result<T, SqlSurfaceError>) -> Result<(), (&'static str, String)> {
    r.map(|_| ()).map_err(|e| (e.wire_code(), e.to_string()))
}

fn aliases(
    core: &EngineCore,
    s: &SessionState,
    stmt: &ValidatedCreateView,
    writer: Option<&redb::WriteTransaction>,
) -> Result<(), SqlSurfaceError> {
    core.check_create_view_column_aliases_src(s, stmt, writer)
}

fn code<T>(r: Result<T, SqlSurfaceError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) => e.wire_code(),
    }
}

/// 列別名: Tx で足した列は write txn 側でだけ見える（別名の過多・重複の判定も write txn の列名で行う）。
#[test]
fn column_aliases_read_the_write_txn_columns() {
    let (core, _g) = new_core("view-src-aliases");
    auto(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN m BIGINT",
    );
    let w = txn.write_txn().expect("writer");

    // 別名 3 個: write txn の列は id・n・m（3 本）、確定済みは id・n（2 本）。
    let over = view_stmt(&core, "CREATE VIEW v (a, b, c) AS SELECT * FROM t");
    assert_eq!(code(aliases(&core, &s, &over, Some(w))), "ok");
    assert_eq!(code(aliases(&core, &s, &over, None)), "42601");

    // 重複: 別名 m と、残りの導出名 m（write txn の列）。確定済みには m が無いので重複しない。
    let dup = view_stmt(&core, "CREATE VIEW v (m) AS SELECT * FROM t");
    assert_eq!(code(aliases(&core, &s, &dup, Some(w))), "42701");
    assert_eq!(code(aliases(&core, &s, &dup, None)), "ok");
}

/// 列別名: 同じ Tx で作った表を本文にできるのは write txn 側だけ（確定済みでは不在）。
#[test]
fn column_aliases_resolve_a_table_created_in_the_txn() {
    let (core, _g) = new_core("view-src-aliases-new-table");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE u (id BIGINT PRIMARY KEY, x BIGINT)",
    );
    let w = txn.write_txn().expect("writer");
    let stmt = view_stmt(&core, "CREATE VIEW v (a, b) AS SELECT id, x FROM u");
    assert_eq!(code(aliases(&core, &s, &stmt, Some(w))), "ok");
    assert_eq!(code(aliases(&core, &s, &stmt, None)), "42P01");
}

/// 列別名: 集計などの Statement 形の本文は、Describe が write txn のスキーマで列を導く。
#[test]
fn column_aliases_describe_a_statement_body_over_the_write_txn() {
    let (core, _g) = new_core("view-src-aliases-stmt");
    auto(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN m BIGINT",
    );
    let w = txn.write_txn().expect("writer");
    let stmt = view_stmt(
        &core,
        "CREATE VIEW v (a, b) AS SELECT m, COUNT(*) FROM t GROUP BY m",
    );
    assert_eq!(code(aliases(&core, &s, &stmt, Some(w))), "ok");
    // 確定済みには列 m が無く、本文が解決できない。
    assert_ne!(code(aliases(&core, &s, &stmt, None)), "ok");
}

/// CHECK OPTION の宣言: 述語は write txn の基表スキーマで束縛され、基底が Tx で作った更新できない形なら
/// 拒否する（確定済みでは基底が無く、作成段に任せて通る）。
// tracked: #3701
#[test]
fn check_option_declaration_reads_the_write_txn() {
    let (core, _g) = new_core("view-src-check-option");
    auto(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN m BIGINT",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE VIEW lim AS SELECT * FROM t LIMIT 5",
    );
    let w = txn.write_txn().expect("writer");
    let check = |sql: &str, writer: Option<&redb::WriteTransaction>| {
        let stmt = view_stmt(&core, sql);
        crate::sql::view_check::check_declaration_src(
            &core.storage,
            writer,
            stmt.name(),
            view_def(&stmt),
        )
    };

    // Tx で足した列を述語にする: write txn で束縛できる。確定済みの基表には列が無く、束縛に失敗する。
    let on_new_col = "CREATE VIEW v AS SELECT * FROM t WHERE m > 0 WITH CHECK OPTION";
    assert_eq!(code(check(on_new_col, Some(w))), "ok");
    assert_ne!(code(check(on_new_col, None)), "ok");

    // 基底が Tx で作った評価後射影形ビュー: write txn では更新できない形（`0A000`）、確定済みでは基底が
    // 無いので作成段（`42P01`）に任せて通る。
    let over_lim = "CREATE VIEW v2 AS SELECT * FROM lim WITH CHECK OPTION";
    assert_eq!(code(check(over_lim, Some(w))), "0A000");
    assert_eq!(code(check(over_lim, None)), "ok");
}

/// `CREATE OR REPLACE VIEW` の計画: 旧定義・列の互換・循環・指紋を write txn から導く。
#[test]
fn replace_plan_reads_the_write_txn() {
    let (core, _g) = new_core("view-src-replace");
    auto(&core, "alice", CREATE_T);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "ALTER TABLE t ADD COLUMN m BIGINT",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE VIEW v AS SELECT id, n FROM t",
    );
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE VIEW w2 AS SELECT id, n FROM v",
    );
    let w = txn.write_txn().expect("writer");

    // 旧定義は Tx で作ったビュー。列の削除は `42P16`。確定済みには旧定義が無く、計画は旧定義なしで通る。
    let drop_col = view_stmt(&core, "CREATE OR REPLACE VIEW v AS SELECT id FROM t");
    assert_eq!(
        code(core.plan_replace_view_src(&s, &drop_col, Some(w))),
        "42P16"
    );
    let committed = core
        .plan_replace_view_src(&s, &drop_col, None)
        .expect("committed plan");
    assert!(committed.old.is_none() && committed.fingerprint.is_none());

    // 循環: v の本文を、v を読む w2 にすると `42P17`。
    let cycle = view_stmt(&core, "CREATE OR REPLACE VIEW v AS SELECT id, n FROM w2");
    assert_eq!(
        code(core.plan_replace_view_src(&s, &cycle, Some(w))),
        "42P17"
    );

    // 互換な置換（末尾に列を足す）: 旧定義と指紋が得られ、同じ write txn の置換本体の照合を通る。
    let append = view_stmt(&core, "CREATE OR REPLACE VIEW v AS SELECT id, n, m FROM t");
    let plan = core
        .plan_replace_view_src(&s, &append, Some(w))
        .expect("plan");
    assert!(plan.old.is_some() && plan.appends_columns);
    let fp = plan.fingerprint.as_deref().expect("fingerprint");
    let (_, replaced) = crate::sql::ddl::execute_create_or_replace_view_in_txn(
        w,
        &append,
        plan.old.as_ref(),
        Some(fp),
        plan.appends_columns,
    )
    .expect("replace with the same-txn fingerprint");
    assert!(replaced);
}

/// DDL を積む前の Tx（確定済みカタログと write txn の起点が一致する）では、既存の代表ケースの結果と文言が
/// 読み取り元によらず一致する。本番の呼び出し元が `None` のままなのは、write txn 側の Describe が未結線の形
/// （評価後射影形ビューなど）を `0A000` にするため、DDL 前の Tx を write txn へ切り替えると今受理している形が
/// 拒否へ変わるから（Issue #3728 の D2）。この表には、その差が出る形を入れない。
#[test]
fn both_sources_agree_when_no_ddl_was_stacked() {
    let (core, _g) = new_core("view-src-equivalence");
    auto(&core, "alice", CREATE_T);
    auto(&core, "alice", "CREATE VIEW base_v AS SELECT id, n FROM t");
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "INSERT INTO t (id, n) VALUES (1, 1)",
    );
    let w = txn.write_txn().expect("writer");

    for sql in [
        "CREATE VIEW x (a, b) AS SELECT id, n FROM t",
        "CREATE VIEW x (a, b, c) AS SELECT * FROM t",
        "CREATE VIEW x (id) AS SELECT n, id FROM t",
        "CREATE VIEW x (n) AS SELECT id, n FROM t",
    ] {
        let stmt = view_stmt(&core, sql);
        assert_eq!(
            shape(aliases(&core, &s, &stmt, None)),
            shape(aliases(&core, &s, &stmt, Some(w))),
            "{sql}"
        );
    }
    for sql in [
        "CREATE VIEW x AS SELECT * FROM t WHERE n > 0 WITH CHECK OPTION",
        "CREATE VIEW x AS SELECT * FROM t WITH CASCADED CHECK OPTION",
        "CREATE VIEW x AS SELECT * FROM base_v WHERE n > 0 WITH CHECK OPTION",
        "CREATE VIEW x AS SELECT * FROM missing WITH CHECK OPTION",
    ] {
        let stmt = view_stmt(&core, sql);
        let run = |writer| {
            crate::sql::view_check::check_declaration_src(
                &core.storage,
                writer,
                stmt.name(),
                view_def(&stmt),
            )
        };
        assert_eq!(shape(run(None)), shape(run(Some(w))), "{sql}");
    }
    for sql in [
        "CREATE OR REPLACE VIEW base_v AS SELECT id, n FROM t",
        "CREATE OR REPLACE VIEW base_v AS SELECT n, id FROM t",
        "CREATE OR REPLACE VIEW base_v AS SELECT id FROM t",
        "CREATE OR REPLACE VIEW base_v AS SELECT id, n FROM base_v",
        "CREATE OR REPLACE VIEW fresh AS SELECT id FROM t",
    ] {
        let stmt = view_stmt(&core, sql);
        let a = core.plan_replace_view_src(&s, &stmt, None);
        let b = core.plan_replace_view_src(&s, &stmt, Some(w));
        match (&a, &b) {
            (Ok(x), Ok(y)) => {
                assert_eq!(x.old, y.old, "{sql}");
                assert_eq!(x.fingerprint, y.fingerprint, "{sql}");
                assert_eq!(x.appends_columns, y.appends_columns, "{sql}");
            }
            _ => assert_eq!(shape(a), shape(b), "{sql}"),
        }
    }
}

/// DDL の後の列別名つき・CHECK OPTION つき `CREATE VIEW` は、`CREATE SEQUENCE` の後なら共有 write txn の上の
/// 事前検査で受理する（Issue #3750）。`CREATE FUNCTION`（`has_function_ddl`）の後・`CREATE OR REPLACE VIEW` の後は
/// 従来どおり固定文言の `0A000`（名前を含まない）。拒否した Tx は ROLLBACK で痕跡を残さない。
// tracked: #3713, #3701
#[test]
fn forms_after_ddl_are_accepted_or_rejected_with_a_fixed_message() {
    let (core, _g) = new_core("view-src-rejection-pin");
    auto(&core, "alice", CREATE_T);
    auto(&core, "alice", "CREATE VIEW v AS SELECT id, n FROM t");
    let accepted = [
        "CREATE VIEW v2 (a, b) AS SELECT id, n FROM t",
        "CREATE VIEW v2 AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION",
    ];
    for form in accepted {
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "CREATE SEQUENCE zz");
        tx_ok(&core, "alice", &mut s, &mut txn, form);
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    let rejected = [
        (
            "CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE VIEW v2 (a, b) AS SELECT id, n FROM t",
        ),
        (
            "CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE VIEW v2 AS SELECT id, n FROM t WHERE n > 0 WITH CHECK OPTION",
        ),
        (
            "CREATE SEQUENCE zz",
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        ),
        (
            "CREATE FUNCTION f1() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$",
            "CREATE OR REPLACE VIEW v AS SELECT id, n FROM t",
        ),
    ];
    for (setup, form) in rejected {
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, setup);
        let e = tx_err(&core, "alice", &mut s, &mut txn, form);
        assert_eq!(e.wire_code(), "0A000", "{setup} / {form}");
        // 対象の名前を文言に含めない。
        let m = e.to_string();
        assert!(
            !m.contains("v2") && !m.contains("zz") && !m.contains("f1"),
            "{m}"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    }
    // ROLLBACK で何も残らない。
    let mut s = ddl_session();
    let err = core
        .execute_sql_in_session(&ctx("alice"), &mut s, "DROP SEQUENCE zz")
        .expect_err("rolled back");
    assert_eq!(err.wire_code(), "42P01");
}

/// 3 テナント（alice・bob・carol）。bob・carol の行・SCHEMA・オブジェクトの有無で、alice の事前検査の結果と文言が
/// 変わらない（読み取り元が確定済みでも write txn でも）。検査はカタログしか読まず、行を読まない。
#[test]
fn other_tenants_do_not_change_the_precheck_outcome() {
    let run = |with_others: bool| {
        let (core, _g) = new_core(if with_others {
            "view-src-tenants-a"
        } else {
            "view-src-tenants-b"
        });
        auto(&core, "alice", CREATE_T);
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut s = ddl_session();
                let c = ctx(tenant);
                core.execute_sql_in_session(&c, &mut s, "CREATE SCHEMA s")
                    .expect("schema");
                core.execute_sql_in_session(
                    &c,
                    &mut s,
                    "CREATE TABLE s.t (id BIGINT PRIMARY KEY, n BIGINT, z BIGINT)",
                )
                .expect("schema view");
                core.execute_sql_in_session(&c, &mut s, "INSERT INTO t (id, n) VALUES (7, 7)")
                    .expect("row");
            }
        }
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "INSERT INTO t (id, n) VALUES (1, 1)",
        );
        let w = txn.write_txn().expect("writer");
        let mut seen = Vec::new();
        for sql in [
            "CREATE VIEW x (a, b, c) AS SELECT * FROM t",
            "CREATE VIEW x (id) AS SELECT n, id FROM t",
        ] {
            let stmt = view_stmt(&core, sql);
            seen.push(shape(aliases(&core, &s, &stmt, None)));
            seen.push(shape(aliases(&core, &s, &stmt, Some(w))));
        }
        let stmt = view_stmt(&core, "CREATE OR REPLACE VIEW x AS SELECT id FROM t");
        seen.push(shape(core.plan_replace_view_src(&s, &stmt, None)));
        seen.push(shape(core.plan_replace_view_src(&s, &stmt, Some(w))));
        seen
    };
    assert_eq!(run(true), run(false));
}
