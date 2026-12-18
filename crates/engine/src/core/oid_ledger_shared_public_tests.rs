//! 共有の `public` のオブジェクトの OID（Issue #4384）の試験。
//!
//! 払い出し方式が無い構成では `public` のオブジェクトは OID を持たず、共有の範囲もテナントのカウンタも
//! 消費しない。B・C の `public` の履歴の有無で A の台帳・払い出し器が完全一致することを固定する（K1・K5）。

use super::EngineCore;
use crate::catalog::oid_ledger::{
    scan_reverse_in_txn, OidObjectKind, MAX_REVERSE_SCAN, TENANT_OID_MAX, TENANT_OID_MIN,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

const A: &str = "tenant-a";
const B: &str = "tenant-b";
const C: &str = "tenant-c";
/// 共有の範囲（組み込みの範囲の次〜テナントの範囲の手前）。
const SHARED_MIN: u32 = 16384;

type Rows = Vec<(u32, OidObjectKind, String)>;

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

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = session();
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .expect_err(sql)
        .wire_code()
        .to_string()
}

/// 1 つのセッションで文を順に流す（明示 Tx・SAVEPOINT の試験用）。エラーは握り、`ROLLBACK` で閉じる前提。
fn run_in_session(core: &EngineCore, tenant: &str, stmts: &[&str]) {
    let mut s = session();
    let mut txn = core.new_session_transaction();
    for sql in stmts {
        if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), &mut s, &mut txn, sql) {
            panic!("{sql} must succeed: {} {e}", e.wire_code());
        }
    }
}

fn ledger_all(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

/// 3 スコープの逆引きのうち、共有の範囲の値の行数。
fn shared_range_or_public_rows(core: &EngineCore) -> usize {
    let r = core.storage.db().begin_read().expect("read");
    let mut n = 0;
    for scope in [A, B, C] {
        // 共有の範囲を走査しても何も出ない（テナントの範囲より下は台帳へ書かない）。
        n += scan_reverse_in_txn(&r, scope, SHARED_MIN, TENANT_OID_MIN - 1, MAX_REVERSE_SCAN)
            .expect("scan")
            .len();
    }
    n
}

/// 共通の前段: A が SCHEMA と表を作る。
fn prelude(core: &EngineCore) {
    run(core, A, "CREATE SCHEMA s");
    run(core, A, "CREATE TABLE s.t1 (a TEXT)");
}

/// 最終の `public` の定義の集合 S: B の表と、B のポリシー（B のスコープに付く）。
fn final_public_set(core: &EngineCore) {
    run(core, B, "CREATE TABLE keep (lang TEXT)");
    run(
        core,
        B,
        "CREATE POLICY pol ON keep FOR ALL USING (lang = 'en')",
    );
}

/// B・C の `public` の作成・削除・ロールバックの履歴（X だけが流す）。
fn public_history(core: &EngineCore) {
    for (t, n) in [(B, "hb"), (C, "hc")] {
        for round in 0..3 {
            let p = format!("{n}{round}");
            for sql in [
                format!("CREATE TABLE {p}_parent (id INTEGER PRIMARY KEY, u TEXT UNIQUE)"),
                format!(
                    "CREATE TABLE {p}_child (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES {p}_parent(id), \
                     n INTEGER DEFAULT 1 CHECK (n > 0), g INTEGER GENERATED ALWAYS AS (n + 1) STORED, s SERIAL)"
                ),
                format!("CREATE VIEW {p}_v AS SELECT id FROM {p}_parent"),
                format!("CREATE MATERIALIZED VIEW {p}_m AS SELECT id FROM {p}_parent"),
                format!("CREATE SEQUENCE {p}_q"),
                format!("CREATE TYPE {p}_e AS ENUM ('x')"),
                format!("CREATE INDEX {p}_i ON {p}_parent (u)"),
                format!("CREATE POLICY {p}_pol ON {p}_parent FOR ALL USING (u = 'x')"),
            ] {
                run(core, t, &sql);
            }
            for sql in [
                format!("DROP MATERIALIZED VIEW {p}_m"),
                format!("DROP VIEW {p}_v"),
                format!("DROP TABLE {p}_child"),
                format!("DROP TABLE {p}_parent"),
                format!("DROP SEQUENCE {p}_q"),
                format!("DROP TYPE {p}_e"),
            ] {
                run(core, t, &sql);
            }
        }
        // 明示 Tx の作成と ROLLBACK、SAVEPOINT と ROLLBACK TO。
        run_in_session(
            core,
            t,
            &[
                "BEGIN",
                &format!("CREATE TABLE {n}_rb (a TEXT)"),
                "ROLLBACK",
            ],
        );
        run_in_session(
            core,
            t,
            &[
                "BEGIN",
                "SAVEPOINT sp",
                &format!("CREATE TABLE {n}_sp (a TEXT)"),
                "ROLLBACK TO sp",
                "ROLLBACK",
            ],
        );
    }
}

/// A の続きの DDL（従属物つき）。
fn a_tail(core: &EngineCore) {
    run(
        core,
        A,
        "CREATE TABLE s.t2 (id INTEGER PRIMARY KEY, n INTEGER DEFAULT 1 CHECK (n > 0), q SERIAL)",
    );
    run(core, A, "CREATE TABLE s.t3 (a TEXT)");
}

/// 比較に使う A の観測: 台帳の全行と払い出し器の状態。
fn observe(core: &EngineCore) -> (Rows, Option<(u32, u32, u32)>) {
    (
        ledger_all(core, A),
        core.storage.oid_allocator().state_for_test(A),
    )
}

#[test]
fn public_history_of_other_tenants_is_invisible_in_a_ledger_and_counter() {
    let (x, _gx) = new_core("oid-pub-x");
    let (y, _gy) = new_core("oid-pub-y");
    for core in [&x, &y] {
        prelude(core);
    }
    public_history(&x);
    final_public_set(&x);
    final_public_set(&y);
    for core in [&x, &y] {
        a_tail(core);
    }
    let (rows_x, st_x) = observe(&x);
    let (rows_y, st_y) = observe(&y);
    assert!(!rows_x.is_empty());
    assert_eq!(
        rows_x, rows_y,
        "A's ledger must not depend on public history"
    );
    assert_eq!(
        st_x, st_y,
        "A's allocator state must not depend on public history"
    );

    // 共有の範囲の値は現れず、B・C のスコープには従属しない `public` の表・ビュー等の行が無い（ポリシーだけ）。
    for core in [&x, &y] {
        assert_eq!(shared_range_or_public_rows(core), 0);
        for scope in [B, C] {
            assert!(ledger_all(core, scope)
                .iter()
                .all(|(_, k, _)| *k == OidObjectKind::Policy));
        }
        assert!(ledger_all(core, B)
            .iter()
            .any(|(_, k, _)| *k == OidObjectKind::Policy));
        assert!(ledger_all(core, A)
            .iter()
            .all(|(_, k, _)| *k != OidObjectKind::Policy));
    }
}

#[test]
fn exhaustion_point_of_a_does_not_depend_on_public_history() {
    let mut codes = Vec::new();
    for with_history in [true, false] {
        let (core, _g) = new_core(&format!("oid-pub-exh-{with_history}"));
        prelude(&core);
        if with_history {
            public_history(&core);
        }
        final_public_set(&core);
        core.storage
            .oid_allocator()
            .set_state_for_test(A, TENANT_OID_MAX + 1, TENANT_OID_MAX + 1);
        codes.push(code(&core, A, "CREATE TABLE s.t9 (a TEXT)"));
    }
    assert_eq!(codes[0], codes[1]);
    assert_eq!(codes[0], "54000");
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_while_no_scheme_exists() {
    let (core, _g) = new_core("oid-pub-catalog");
    prelude(&core);
    final_public_set(&core);
    for sql in [
        "SELECT * FROM pg_catalog.pg_class",
        "SELECT * FROM information_schema.tables",
    ] {
        assert_eq!(code(&core, A, sql), "0A000", "{sql}");
    }
}
