//! 既定 ACL（`ALTER DEFAULT PRIVILEGES`）が暗黙 SEQUENCE（SERIAL・IDENTITY）へ効くかを、autocommit と
//! 明示 Tx で比べて固定する（Issue #3711。TABLE-24・SQL-40・SQL-80 のポインタ）。
//!
//! 固定する契約: `CREATE TABLE` の暗黙 SEQUENCE は autocommit でも Tx でも既定 ACL を受ける（全体と
//! `IN SCHEMA` の合成）。`ADD COLUMN` の暗黙 SEQUENCE は既定 ACL を受けない（fail-closed の意図的な差。
//! 記録は `docs/design/explicit-transaction.md` の #3711 の節）。Tx の結果が autocommit より広がらないこと、
//! テナントを越えないこと、ROLLBACK 後に再利用される内部 ID へ ACL が残らないことも固定する。
//! 観測は COMMIT 後の autocommit で、bob・cindy が明示 `nextval` を流した結果（`ok` か SQLSTATE）で行う。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const ALICE: u64 = 1;
const BOB: u64 = 2;
const CINDY: u64 = 3;
const CAROL: u64 = 4;
const DAVE: u64 = 5;
const ERIN: u64 = 6;

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn operator() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

struct Fx {
    _g: CleanupGuard,
    core: EngineCore,
}

impl Fx {
    fn run(
        &self,
        tenant: &str,
        s: &mut SessionState,
        sql: &str,
    ) -> Result<SqlOutcome, SqlSurfaceError> {
        self.core.execute_sql_in_session(&ctx(tenant), s, sql)
    }

    fn ok(&self, tenant: &str, s: &mut SessionState, sql: &str) {
        if let Err(e) = self.run(tenant, s, sql) {
            panic!("{sql} must succeed: {} {e}", e.wire_code());
        }
    }

    /// 文を明示 Tx（BEGIN → 各文 → COMMIT か ROLLBACK）で流す。
    fn in_txn(&self, tenant: &str, s: &mut SessionState, stmts: &[&str], commit: bool) {
        let c = ctx(tenant);
        let mut txn = self.core.new_session_transaction();
        let end = if commit { "COMMIT" } else { "ROLLBACK" };
        let all = std::iter::once("BEGIN")
            .chain(stmts.iter().copied())
            .chain(std::iter::once(end));
        for sql in all {
            if let Err(e) = self.core.execute_sql_in_txn(&c, s, &mut txn, sql) {
                panic!("{sql} must succeed in Tx: {} {e}", e.wire_code());
            }
        }
    }

    /// 観測: `INSERT INTO sink (n) VALUES (nextval('<seq>'))` の結果（`ok` か SQLSTATE）。
    fn seen(&self, tenant: &str, role: u64, seq: &str) -> &'static str {
        let mut s = bound(role, false);
        let sink = match tenant {
            "t1" => "sink",
            "t2" => "sink2",
            _ => "sink3",
        };
        let sql = format!("INSERT INTO {sink} (n) VALUES (nextval('{seq}'))");
        match self.run(tenant, &mut s, &sql) {
            Ok(_) => "ok",
            Err(e) => e.wire_code(),
        }
    }
}

/// t1 に alice・bob・cindy、t2 に carol・dave、t3 に erin。ID は作成順。
fn fx(label: &str) -> Fx {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let f = Fx { _g: guard, core };
    let mut op = operator();
    for (t, r) in [
        ("t1", "alice"),
        ("t1", "bob"),
        ("t1", "cindy"),
        ("t2", "carol"),
        ("t2", "dave"),
        ("t3", "erin"),
    ] {
        f.ok(t, &mut op, &format!("CREATE ROLE {r}"));
    }
    // 表権限・SCHEMA の USAGE は SEQUENCE の検査と別軸なので先に付けて観測から外す。
    let mut alice = bound(ALICE, true);
    f.ok("t1", &mut alice, "CREATE SCHEMA s");
    f.ok("t1", &mut alice, "GRANT USAGE ON SCHEMA s TO bob, cindy");
    // 表名はテナントをまたいで共有されるので、テナントごとに別名にする。
    for (t, owner, sink) in [
        ("t1", ALICE, "sink"),
        ("t2", CAROL, "sink2"),
        ("t3", ERIN, "sink3"),
    ] {
        let mut o = bound(owner, true);
        f.ok(t, &mut o, &format!("CREATE TABLE {sink} (n BIGINT)"));
        f.ok(
            t,
            &mut o,
            &format!("GRANT INSERT, SELECT ON {sink} TO PUBLIC"),
        );
    }
    f
}

/// 既定 ACL を設定する（全体は bob、`IN SCHEMA s` は cindy）。BEGIN の前に autocommit で流す。
fn set_defaults(f: &Fx) {
    let mut alice = bound(ALICE, true);
    f.ok(
        "t1",
        &mut alice,
        "ALTER DEFAULT PRIVILEGES GRANT USAGE ON SEQUENCES TO bob",
    );
    f.ok(
        "t1",
        &mut alice,
        "ALTER DEFAULT PRIVILEGES IN SCHEMA s GRANT USAGE ON SEQUENCES TO cindy",
    );
}

/// (形, CREATE TABLE, SEQUENCE 名)。
const CREATE_SHAPES: [(&str, &str, &str); 4] = [
    (
        "public SERIAL",
        "CREATE TABLE p_x (id SERIAL, v INT)",
        "p_x_id_seq",
    ),
    (
        "public IDENTITY",
        "CREATE TABLE p_y (id INT GENERATED ALWAYS AS IDENTITY, v INT)",
        "p_y_id_seq",
    ),
    (
        "schema SERIAL",
        "CREATE TABLE s.x (id SERIAL, v INT)",
        "s.x_id_seq",
    ),
    (
        "schema IDENTITY",
        "CREATE TABLE s.y (id INT GENERATED ALWAYS AS IDENTITY, v INT)",
        "s.y_id_seq",
    ),
];

/// (形, 空の表の作成, ADD COLUMN, SEQUENCE 名)。
const ADD_SHAPES: [(&str, &str, &str, &str); 4] = [
    (
        "public ADD SERIAL",
        "CREATE TABLE pa_x (v INT)",
        "ALTER TABLE pa_x ADD COLUMN n SERIAL",
        "pa_x_n_seq",
    ),
    (
        "public ADD IDENTITY",
        "CREATE TABLE pa_y (v INT)",
        "ALTER TABLE pa_y ADD COLUMN n INT GENERATED BY DEFAULT AS IDENTITY",
        "pa_y_n_seq",
    ),
    (
        "schema ADD SERIAL",
        "CREATE TABLE s.a (v INT)",
        "ALTER TABLE s.a ADD COLUMN n SERIAL",
        "s.a_n_seq",
    ),
    (
        "schema ADD IDENTITY",
        "CREATE TABLE s.b (v INT)",
        "ALTER TABLE s.b ADD COLUMN n INT GENERATED BY DEFAULT AS IDENTITY",
        "s.b_n_seq",
    ),
];

/// 世界を作る。`txn` なら DDL を 1 本の明示 Tx で積んで COMMIT し、そうでなければ autocommit で流す。
fn world(label: &str, txn: bool, defaults: bool) -> Fx {
    let f = fx(label);
    let mut alice = bound(ALICE, true);
    // ADD COLUMN の対象表は既定の設定より前に作る（観測するのは ADD COLUMN の SEQUENCE だけ）。
    for (_, create, _, _) in ADD_SHAPES {
        f.ok("t1", &mut alice, create);
    }
    if defaults {
        set_defaults(&f);
    }
    let ddl: Vec<&str> = CREATE_SHAPES
        .iter()
        .map(|(_, sql, _)| *sql)
        .chain(ADD_SHAPES.iter().map(|(_, _, sql, _)| *sql))
        .collect();
    if txn {
        f.in_txn("t1", &mut alice, &ddl, true);
    } else {
        for sql in ddl {
            f.ok("t1", &mut alice, sql);
        }
    }
    f
}

fn observe(f: &Fx, seq: &str) -> (&'static str, &'static str) {
    (f.seen("t1", BOB, seq), f.seen("t1", CINDY, seq))
}

/// CREATE TABLE の暗黙 SEQUENCE: autocommit と Tx が一致し、全体（bob）と `IN SCHEMA`（cindy）が合成される。
#[test]
fn create_table_implicit_sequence_defaults_match_autocommit() {
    let auto = world("sql40_dpts_c_auto", false, true);
    let tx = world("sql40_dpts_c_tx", true, true);
    for (shape, _, seq) in CREATE_SHAPES {
        let a = observe(&auto, seq);
        let t = observe(&tx, seq);
        assert_eq!(a, t, "{shape}: Tx must match autocommit");
        // public は全体の既定（bob）だけ。SCHEMA 配下は全体と IN SCHEMA の合成（bob・cindy）。
        let want = if seq.starts_with("s.") {
            ("ok", "ok")
        } else {
            ("ok", "42501")
        };
        assert_eq!(t, want, "{shape}");
    }
}

/// ADD COLUMN の暗黙 SEQUENCE は既定 ACL を受けない（autocommit・Tx とも `42501`）。PG17 は受けるので
/// 意図的な差（権限を広げない側へ倒す）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn add_column_implicit_sequence_defaults_not_applied_in_autocommit_or_txn() {
    let auto = world("sql40_dpts_a_auto", false, true);
    let tx = world("sql40_dpts_a_tx", true, true);
    for (shape, _, _, seq) in ADD_SHAPES {
        assert_eq!(
            observe(&auto, seq),
            ("42501", "42501"),
            "{shape} autocommit"
        );
        assert_eq!(observe(&tx, seq), ("42501", "42501"), "{shape} Tx");
    }
}

/// 既定を設定しない世界では、全形が autocommit・Tx とも `42501`（所有者相当以外は不可）。
#[test]
fn without_defaults_every_implicit_sequence_is_denied() {
    for (txn, label) in [(false, "sql40_dpts_n_auto"), (true, "sql40_dpts_n_tx")] {
        let f = world(label, txn, false);
        let seqs = CREATE_SHAPES
            .iter()
            .map(|s| s.2)
            .chain(ADD_SHAPES.iter().map(|s| s.3));
        for seq in seqs {
            assert_eq!(observe(&f, seq), ("42501", "42501"), "{seq} txn={txn}");
        }
    }
}

/// 陽性対照: `42501` の原因は SEQUENCE の ACL で、明示の GRANT で解ける。
#[test]
fn explicit_grant_unlocks_add_column_sequence() {
    let f = world("sql40_dpts_pos", true, true);
    let mut alice = bound(ALICE, true);
    assert_eq!(observe(&f, "pa_x_n_seq").0, "42501");
    f.ok(
        "t1",
        &mut alice,
        "GRANT USAGE ON SEQUENCE pa_x_n_seq TO bob",
    );
    assert_eq!(observe(&f, "pa_x_n_seq").0, "ok");
}

/// 3 テナント: 既定 ACL の付与先は他テナントへ越境せず、他テナントの既定は t1 の SEQUENCE へ効かない。
#[test]
fn tx_created_sequence_acl_does_not_cross_tenants() {
    let f = fx("sql40_dpts_tenants");
    let mut alice = bound(ALICE, true);
    let mut carol = bound(CAROL, true);
    set_defaults(&f);
    f.ok(
        "t2",
        &mut carol,
        "ALTER DEFAULT PRIVILEGES GRANT USAGE ON SEQUENCES TO dave",
    );
    f.in_txn("t1", &mut alice, &["CREATE TABLE xt1 (id SERIAL)"], true);
    f.in_txn("t2", &mut carol, &["CREATE TABLE xt2 (id SERIAL)"], true);
    assert_eq!(f.seen("t1", BOB, "xt1_id_seq"), "ok");
    assert_eq!(f.seen("t2", DAVE, "xt2_id_seq"), "ok");
    // 他テナントからは、SEQUENCE が存在しない扱い（存在オラクルにしない）か権限不足で拒否される。
    for (tenant, role, seq) in [
        ("t2", DAVE, "xt1_id_seq"),
        ("t3", ERIN, "xt1_id_seq"),
        ("t1", BOB, "xt2_id_seq"),
        ("t3", ERIN, "xt2_id_seq"),
    ] {
        let got = f.seen(tenant, role, seq);
        assert_ne!(got, "ok", "{tenant} {seq}");
    }
}

/// ROLLBACK・SAVEPOINT への ROLLBACK TO で巻き戻した SEQUENCE の ACL は、再利用される内部 ID へ残らない。
#[test]
fn rolled_back_sequence_acl_does_not_leak_to_reused_ids() {
    let f = fx("sql40_dpts_rollback");
    set_defaults(&f);
    let mut alice = bound(ALICE, true);
    f.in_txn("t1", &mut alice, &["CREATE TABLE r (id SERIAL)"], false);
    f.in_txn(
        "t1",
        &mut alice,
        &[
            "SAVEPOINT sp",
            "CREATE TABLE r2 (id SERIAL)",
            "ROLLBACK TO sp",
        ],
        true,
    );
    // 運用者（未束縛）が作る SEQUENCE には既定 ACL が付かない。
    let mut op = operator();
    f.ok("t1", &mut op, "CREATE SEQUENCE q");
    f.ok("t1", &mut op, "CREATE SEQUENCE q2");
    assert_eq!(observe(&f, "q"), ("42501", "42501"));
    assert_eq!(observe(&f, "q2"), ("42501", "42501"));
}
