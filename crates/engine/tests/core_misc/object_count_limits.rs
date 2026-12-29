//! テナント／`public` ごとのカタログオブジェクト数の上限（Issue #4551。ポインタ:
//! `docs/spec/04-behavior/` SQL-46）の結合テスト。
//!
//! 小さい上限を `EngineCore::with_schema_limits` で注入し、SQL の実行入口から、5 種別
//! （ENUM 型・ビュー・索引・SEQUENCE・matview）の超過が固定文言の `54000` になることと、
//! 単位（テナントの全 SCHEMA・`public`）が互いに独立であることを確認する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::schema_limits::{ObjectCountLimits, SchemaLimits};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

#[derive(Debug, Clone, Copy)]
enum Kind {
    Type,
    View,
    Index,
    Sequence,
    Matview,
}

const KINDS: [Kind; 5] = [
    Kind::Type,
    Kind::View,
    Kind::Index,
    Kind::Sequence,
    Kind::Matview,
];

impl Kind {
    /// `prefix`（空なら `public`、`app.` なら SCHEMA）の下に `n` 番目のオブジェクトを作る文。
    /// ビュー・索引・matview は同じ場所の表 `t` を参照する。
    fn create(self, prefix: &str, n: usize) -> String {
        match self {
            Kind::Type => format!("CREATE TYPE {prefix}ty{n} AS ENUM ('a')"),
            Kind::View => format!("CREATE VIEW {prefix}v{n} AS SELECT a FROM {prefix}t"),
            Kind::Index => format!("CREATE INDEX i{n} ON {prefix}t (a)"),
            Kind::Sequence => format!("CREATE SEQUENCE {prefix}s{n}"),
            Kind::Matview => format!(
                "CREATE MATERIALIZED VIEW {prefix}m{n} AS SELECT a FROM {prefix}t WITH NO DATA"
            ),
        }
    }
}

fn limits(per_tenant: usize, public: usize) -> SchemaLimits {
    SchemaLimits::default().with_object_counts(ObjectCountLimits::new(per_tenant, public))
}

fn open(path: &std::path::Path, limits: SchemaLimits) -> EngineCore {
    let storage = Storage::open(path).expect("open storage");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider)).with_schema_limits(limits)
}

fn core(label: &str, l: SchemaLimits) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    (open(&path, l), CleanupGuard(path))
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

fn run(core: &EngineCore, tenant: &str, sql: &str) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut session(), sql)
}

fn ok(core: &EngineCore, tenant: &str, sql: &str) {
    run(core, tenant, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    match run(core, tenant, sql) {
        Ok(o) => panic!("{tenant}: {sql} must fail, got {o:?}"),
        Err(e) => e.wire_code(),
    }
}

/// `tenant` の SCHEMA `schema`（空なら `public`）に、参照先の表 `t` を用意する。
fn setup(core: &EngineCore, tenant: &str, schema: &str) -> String {
    let prefix = if schema.is_empty() {
        String::new()
    } else {
        ok(core, tenant, &format!("CREATE SCHEMA {schema}"));
        format!("{schema}.")
    };
    ok(core, tenant, &format!("CREATE TABLE {prefix}t (a INTEGER)"));
    prefix
}

#[test]
fn each_kind_is_limited_per_unit() {
    for kind in KINDS {
        let (core, _g) = core("object-count-boundary", limits(2, 2));
        for (schema, label) in [("app", "schema"), ("", "public")] {
            let prefix = setup(&core, "alice", schema);
            ok(&core, "alice", &kind.create(&prefix, 1));
            ok(&core, "alice", &kind.create(&prefix, 2));
            assert_eq!(
                code(&core, "alice", &kind.create(&prefix, 3)),
                "54000",
                "{kind:?} {label}"
            );
        }
    }
}

#[test]
fn matview_indexes_count_as_indexes() {
    let (core, _g) = core("object-count-matview-index", limits(2, 2));
    let p = setup(&core, "alice", "app");
    ok(&core, "alice", &Kind::Matview.create(&p, 1));
    ok(&core, "alice", &Kind::Index.create(&p, 1));
    ok(&core, "alice", "CREATE INDEX mi1 ON app.m1 (a)");
    assert_eq!(
        code(&core, "alice", "CREATE INDEX mi2 ON app.m1 (a)"),
        "54000"
    );
    assert_eq!(code(&core, "alice", &Kind::Index.create(&p, 2)), "54000");
}

#[test]
fn schemas_of_one_tenant_share_the_limit() {
    for kind in KINDS {
        let (core, _g) = core("object-count-two-schemas", limits(2, 10));
        let a = setup(&core, "alice", "a");
        let b = setup(&core, "alice", "b");
        ok(&core, "alice", &kind.create(&a, 1));
        ok(&core, "alice", &kind.create(&b, 2));
        assert_eq!(
            code(&core, "alice", &kind.create(&a, 3)),
            "54000",
            "{kind:?}"
        );
        assert_eq!(
            code(&core, "alice", &kind.create(&b, 4)),
            "54000",
            "{kind:?}"
        );
    }
}

#[test]
fn tenants_and_public_are_independent_units() {
    for kind in KINDS {
        let (core, _g) = core("object-count-independent", limits(1, 1));
        let alice = setup(&core, "alice", "app");
        ok(&core, "alice", &kind.create(&alice, 1));
        assert_eq!(code(&core, "alice", &kind.create(&alice, 2)), "54000");
        let bob = setup(&core, "bob", "work");
        ok(&core, "bob", &kind.create(&bob, 3));
        // `public` は SCHEMA 配下の件数と独立し、使い切っても SCHEMA 配下に影響しない。
        let public = setup(&core, "alice", "");
        ok(&core, "alice", &kind.create(&public, 4));
        assert_eq!(code(&core, "alice", &kind.create(&public, 5)), "54000");
        assert_eq!(code(&core, "bob", &kind.create(&public, 6)), "54000");
        let carol = setup(&core, "carol", "other");
        ok(&core, "carol", &kind.create(&carol, 7));
    }
}

#[test]
fn explicit_transaction_counts_uncommitted_objects() {
    for kind in KINDS {
        let (core, _g) = core("object-count-txn", limits(2, 2));
        // SCHEMA 配下の matview の DDL は Tx 内で未対応のため `public` で確認する。
        let schema = if matches!(kind, Kind::Matview) {
            ""
        } else {
            "app"
        };
        let p = setup(&core, "alice", schema);
        ok(&core, "alice", &kind.create(&p, 1));
        let mut s = session();
        let mut txn = core.new_session_transaction();
        let alice = ctx("alice");
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, "BEGIN")
            .expect("begin");
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, &kind.create(&p, 2))
            .unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        let err = core
            .execute_sql_in_txn(&alice, &mut s, &mut txn, &kind.create(&p, 3))
            .expect_err("limit");
        assert_eq!(err.wire_code(), "54000", "{kind:?}");
        core.execute_sql_in_txn(&alice, &mut s, &mut txn, "ROLLBACK")
            .expect("rollback");
        drop(txn);
        ok(&core, "alice", &kind.create(&p, 2));
    }
}

#[test]
fn explicit_transaction_limits_implicit_creations() {
    let alice = ctx("alice");
    // Tx 内の未コミットの 1 件で上限に達した状態で、別の経路の作成が超過することを確認する。
    let check = |first: String, excess: String| {
        let (core, _g) = core("object-count-txn-implicit", limits(1, 1));
        for prefix in [setup(&core, "alice", "app"), setup(&core, "alice", "")] {
            ok(
                &core,
                "alice",
                &format!("CREATE TABLE {prefix}u (a INTEGER)"),
            );
            let mut s = session();
            let mut txn = core.new_session_transaction();
            let fill = first.replace("{p}", &prefix);
            let sql = excess.replace("{p}", &prefix);
            for stmt in ["BEGIN", &fill] {
                core.execute_sql_in_txn(&alice, &mut s, &mut txn, stmt)
                    .unwrap_or_else(|e| panic!("{stmt}: {e:?}"));
            }
            let err = core
                .execute_sql_in_txn(&alice, &mut s, &mut txn, &sql)
                .expect_err(&sql);
            assert_eq!(err.wire_code(), "54000", "{sql}");
            core.execute_sql_in_txn(&alice, &mut s, &mut txn, "ROLLBACK")
                .expect("rollback");
        }
    };
    for serial in ["SERIAL", "INTEGER GENERATED ALWAYS AS IDENTITY"] {
        check(
            format!("CREATE TABLE {{p}}t1 (n {serial})"),
            format!("CREATE TABLE {{p}}t2 (n {serial})"),
        );
        check(
            format!("CREATE TABLE {{p}}t1 (n {serial})"),
            format!("ALTER TABLE {{p}}u ADD COLUMN n {serial}"),
        );
    }
    check(
        "CREATE OR REPLACE VIEW {p}v1 AS SELECT a FROM {p}t".to_string(),
        "CREATE OR REPLACE VIEW {p}v2 AS SELECT a FROM {p}t".to_string(),
    );
}

#[test]
fn create_schema_with_elements_leaves_nothing_on_excess() {
    for elements in [
        "CREATE TABLE t (a INTEGER) CREATE VIEW v1 AS SELECT a FROM t \
         CREATE VIEW v2 AS SELECT a FROM t",
        "CREATE SEQUENCE s1 CREATE SEQUENCE s2",
        "CREATE TABLE t (a SERIAL, b SERIAL)",
    ] {
        let (core, _g) = core("object-count-schema-elements", limits(1, 1));
        let sql = format!("CREATE SCHEMA app {elements}");
        assert_eq!(code(&core, "alice", &sql), "54000", "{sql}");
        // SCHEMA も要素も残らないため、同じ名前で作り直せる。
        ok(&core, "alice", "CREATE SCHEMA app");
        ok(&core, "alice", "CREATE TABLE app.t (a INTEGER)");
        ok(&core, "alice", "CREATE VIEW app.v1 AS SELECT a FROM app.t");
        ok(&core, "alice", "CREATE SEQUENCE app.s1");
    }
}

#[test]
fn implicit_sequences_are_limited() {
    for serial in ["SERIAL", "INTEGER GENERATED ALWAYS AS IDENTITY"] {
        let (core, _g) = core("object-count-serial", limits(1, 1));
        for prefix in [setup(&core, "alice", "app"), setup(&core, "alice", "")] {
            ok(
                &core,
                "alice",
                &format!("CREATE TABLE {prefix}t1 (n {serial}, a INTEGER)"),
            );
            assert_eq!(
                code(
                    &core,
                    "alice",
                    &format!("CREATE TABLE {prefix}t2 (n {serial})")
                ),
                "54000"
            );
            ok(
                &core,
                "alice",
                &format!("CREATE TABLE {prefix}t2 (a INTEGER)"),
            );
            assert_eq!(
                code(
                    &core,
                    "alice",
                    &format!("ALTER TABLE {prefix}t2 ADD COLUMN n {serial}")
                ),
                "54000"
            );
            // 列も SEQUENCE も残らないため、同名の列を足せる。
            ok(
                &core,
                "alice",
                &format!("ALTER TABLE {prefix}t2 ADD COLUMN n INTEGER"),
            );
        }
    }
}

#[test]
fn set_schema_cannot_bypass_the_limit() {
    let (core, _g) = core("object-count-set-schema", limits(1, 10));
    setup(&core, "alice", "a");
    ok(&core, "alice", "CREATE SCHEMA b");
    setup(&core, "alice", "");
    ok(&core, "alice", "CREATE INDEX pi ON t (a)");
    // `public` から SCHEMA へは移せないため、移動で上限を超えられない。
    assert_eq!(code(&core, "alice", "ALTER TABLE t SET SCHEMA b"), "42501");
    ok(&core, "alice", "CREATE INDEX ai ON a.t (a)");
    // 同じテナントの SCHEMA 間の移動は合計を変えない。
    ok(&core, "alice", "ALTER TABLE a.t SET SCHEMA b");
    assert_eq!(code(&core, "alice", "CREATE INDEX bi ON b.t (a)"), "54000");
}

#[test]
fn replace_and_if_not_exists_succeed_at_the_limit() {
    let (core, _g) = core("object-count-noop", limits(1, 1));
    for p in [setup(&core, "alice", "app"), setup(&core, "alice", "")] {
        for kind in KINDS {
            ok(&core, "alice", &kind.create(&p, 1));
        }
        ok(
            &core,
            "alice",
            &format!("CREATE OR REPLACE VIEW {p}v1 AS SELECT a FROM {p}t"),
        );
        ok(
            &core,
            "alice",
            &format!("CREATE INDEX IF NOT EXISTS i1 ON {p}t (a)"),
        );
        ok(
            &core,
            "alice",
            &format!("CREATE MATERIALIZED VIEW IF NOT EXISTS {p}m1 AS SELECT a FROM {p}t"),
        );
        assert_eq!(
            code(
                &core,
                "alice",
                &format!("CREATE OR REPLACE VIEW {p}v2 AS SELECT a FROM {p}t")
            ),
            "54000"
        );
    }
}

#[test]
fn lowered_limits_keep_existing_objects_usable_and_droppable() {
    let path = unique_db_path("object-count-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let core = open(&path, SchemaLimits::default());
        let p = setup(&core, "alice", "app");
        for n in 1..=2 {
            for kind in KINDS {
                ok(&core, "alice", &kind.create(&p, n));
            }
        }
    }
    let core = open(&path, limits(1, 1));
    ok(&core, "alice", "CREATE TABLE app.u (c app.ty1)");
    ok(&core, "alice", "SELECT a FROM app.v2");
    ok(&core, "alice", "SELECT nextval('app.s2')");
    ok(&core, "alice", "REFRESH MATERIALIZED VIEW app.m2");
    ok(&core, "alice", "SELECT a FROM app.m2");
    ok(&core, "alice", "SELECT a FROM app.t WHERE a = 1");
    for kind in KINDS {
        assert_eq!(
            code(&core, "alice", &kind.create("app.", 3)),
            "54000",
            "{kind:?}"
        );
    }
    ok(&core, "alice", "DROP TABLE app.u");
    for n in 1..=2 {
        for sql in [
            format!("DROP TYPE app.ty{n}"),
            format!("DROP VIEW app.v{n}"),
            format!("DROP INDEX app.i{n}"),
            format!("DROP SEQUENCE app.s{n}"),
            format!("DROP MATERIALIZED VIEW app.m{n}"),
        ] {
            ok(&core, "alice", &sql);
        }
    }
    for kind in KINDS {
        ok(&core, "alice", &kind.create("app.", 3));
    }
}

#[test]
fn error_does_not_depend_on_other_tenants_and_carries_no_count() {
    for kind in KINDS {
        let message = |others: usize| {
            let (core, _g) = core("object-count-message", limits(3, 3));
            let bob = setup(&core, "bob", "work");
            for n in 0..others {
                ok(&core, "bob", &kind.create(&bob, 10 + n));
            }
            let p = setup(&core, "alice", "app");
            for n in 1..=3 {
                ok(&core, "alice", &kind.create(&p, n));
            }
            let err = run(&core, "alice", &kind.create(&p, 4)).expect_err("limit");
            (err.wire_code(), err.to_string())
        };
        let alone = message(0);
        assert_eq!(alone.0, "54000", "{kind:?}");
        assert!(!alone.1.chars().any(|c| c.is_ascii_digit()), "{}", alone.1);
        assert_eq!(alone, message(3), "{kind:?}");
    }
}

#[test]
fn temporary_indexes_are_not_limited_by_the_public_limit() {
    let (core, _g) = core("object-count-temp", limits(1, 1));
    let mut s = session();
    let alice = ctx("alice");
    for sql in [
        "CREATE TEMP TABLE tt (a INTEGER, b INTEGER)",
        "CREATE INDEX ti1 ON tt (a)",
        "CREATE INDEX ti2 ON tt (b)",
    ] {
        core.execute_sql_in_session(&alice, &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}
