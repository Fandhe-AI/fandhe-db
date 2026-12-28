//! 一般の設定の `SHOW`・`SET`・`RESET`・`set_config` と `pg_is_in_recovery()`（SQL-43・Issue #4529）の
//! 結合テスト。応答の一覧は `docs/design/system-catalog-tenant-boundary.md`「P5・P8 の実装（#4529）」。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::exec::{Cell, ColumnMeta, QueryResult};
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn new_replica(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let mut storage = Storage::open(&path).expect("open storage");
    storage.enable_change_log().expect("enable change log");
    drop(storage);
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (
        core.with_read_replica().expect("replica"),
        CleanupGuard(path),
    )
}

struct Conn<'e> {
    core: &'e EngineCore,
    ctx: PolicyContext,
    session: SessionState,
    txn: SessionTransaction<'e>,
}

impl<'e> Conn<'e> {
    fn new(core: &'e EngineCore, tenant: &str) -> Self {
        let mut session = SessionState::default();
        session.allow_ddl();
        session.bind_resolution_tenant(tenant);
        Conn {
            core,
            ctx: PolicyContext::with_visibilities(
                tenant,
                [Visibility::Public, Visibility::Private],
            )
            .expect("valid tenant"),
            session,
            txn: core.new_session_transaction(),
        }
    }

    fn run(&mut self, sql: &str) -> Result<SqlOutcome, (&'static str, String)> {
        self.core
            .execute_sql_in_txn(&self.ctx, &mut self.session, &mut self.txn, sql)
            .map_err(|e| (e.wire_code(), e.client_message()))
    }

    fn ok(&mut self, sql: &str) -> SqlOutcome {
        self.run(sql)
            .unwrap_or_else(|e| panic!("{sql:?} should succeed: {e:?}"))
    }

    fn query(&mut self, sql: &str) -> QueryResult {
        match self.ok(sql) {
            SqlOutcome::Query(r) | SqlOutcome::Show(r) => r,
            other => panic!("expected rows for {sql:?}, got {other:?}"),
        }
    }

    fn cell(&mut self, sql: &str) -> Cell {
        let r = self.query(sql);
        r.rows
            .first()
            .and_then(|row| row.cells.first())
            .cloned()
            .unwrap_or_else(|| panic!("no cell for {sql:?}"))
    }

    fn text(&mut self, sql: &str) -> String {
        match self.cell(sql) {
            Cell::Text(s) => s,
            other => panic!("expected text for {sql:?}, got {other:?}"),
        }
    }

    fn show(&mut self, name: &str) -> String {
        self.text(&format!("SHOW {name}"))
    }

    fn code(&mut self, sql: &str) -> &'static str {
        match self.run(sql) {
            Ok(o) => panic!("{sql:?} should be rejected, got {o:?}"),
            Err((code, _)) => code,
        }
    }
}

fn column_name(r: &QueryResult) -> &str {
    match r.columns.as_slice() {
        [ColumnMeta::Computed { name, .. }] => name,
        other => panic!("expected one computed column, got {other:?}"),
    }
}

#[test]
fn show_returns_one_text_row_with_the_canonical_column_name() {
    let (core, _g) = new_core("sql4529-show");
    let mut c = Conn::new(&core, "alice");
    for (spelling, name, value) in [
        (
            "standard_conforming_strings",
            "standard_conforming_strings",
            "on",
        ),
        ("Transaction_Read_Only", "transaction_read_only", "off"),
        (
            "default_transaction_read_only",
            "default_transaction_read_only",
            "off",
        ),
        ("intervalstyle", "IntervalStyle", "postgres"),
        ("client_min_messages", "client_min_messages", "notice"),
        ("extra_float_digits", "extra_float_digits", "1"),
        ("application_name", "application_name", ""),
        ("server_version", "server_version", "14.0"),
        ("SERVER_VERSION_NUM", "server_version_num", "140000"),
        ("client_encoding", "client_encoding", "UTF8"),
    ] {
        let r = c.query(&format!("SHOW {spelling};"));
        assert_eq!(column_name(&r), name);
        assert_eq!(r.rows.len(), 1);
        assert_eq!(
            r.rows[0].cells,
            vec![Cell::Text(value.to_string())],
            "{name}"
        );
    }
}

/// `SHOW` できる設定は `current_setting` と同じ値を返す（Tx の中と外の両方）。
#[test]
fn show_matches_current_setting_for_every_key() {
    let keys = [
        "server_version",
        "server_version_num",
        "client_encoding",
        "TimeZone",
        "search_path",
        "statement_timeout",
        "row_security",
        "hnsw.ef_search",
        "hnsw.iterative_scan",
        "hnsw.max_scan_tuples",
        "standard_conforming_strings",
        "transaction_read_only",
        "default_transaction_read_only",
        "IntervalStyle",
        "client_min_messages",
        "extra_float_digits",
        "application_name",
    ];
    let (core, _g) = new_core("sql4529-parity");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET application_name = 'app'");
    for begin in [None, Some("BEGIN READ ONLY")] {
        if let Some(sql) = begin {
            c.ok(sql);
        }
        for key in keys {
            let shown = c.show(key);
            assert_eq!(
                c.text(&format!("SELECT current_setting('{key}')")),
                shown,
                "{key}"
            );
        }
    }
}

#[test]
fn transaction_read_only_follows_the_running_transaction() {
    let (core, _g) = new_core("sql4529-txn-ro");
    let mut c = Conn::new(&core, "alice");
    let observe = |c: &mut Conn<'_>| {
        let shown = c.show("transaction_read_only");
        assert_eq!(
            c.text("SELECT current_setting('transaction_read_only')"),
            shown
        );
        shown
    };
    for (setup, expected) in [
        (vec![], "off"),
        (vec!["BEGIN"], "off"),
        (vec!["BEGIN READ ONLY"], "on"),
        (vec!["BEGIN", "SET TRANSACTION READ ONLY"], "on"),
        (
            vec![
                "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
                "BEGIN",
            ],
            "on",
        ),
    ] {
        for sql in &setup {
            c.ok(sql);
        }
        assert_eq!(observe(&mut c), expected, "{setup:?}");
        if setup.iter().any(|s| s.starts_with("BEGIN")) {
            c.ok("ROLLBACK");
        }
        c.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE");
    }
    // 既定の READ ONLY は自動コミットの文にも効く（PG17.11 と同じく `on` で、書き込みを拒否する。#4627）。
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY)");
    c.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY");
    assert_eq!(observe(&mut c), "on");
    assert_eq!(c.show("default_transaction_read_only"), "on");
    let insert = "INSERT INTO t (id) VALUES (1) USING OPERATION_ID 'op-4529'";
    assert_eq!(c.code(insert), "25006");
    c.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE");
    c.ok(insert);
}

#[test]
fn replica_reports_read_only_and_recovery() {
    let (core, _g) = new_replica("sql4529-replica");
    let mut c = Conn::new(&core, "alice");
    assert_eq!(c.show("transaction_read_only"), "on");
    assert_eq!(c.show("default_transaction_read_only"), "off");
    assert_eq!(
        c.cell("SELECT pg_catalog.pg_is_in_recovery()"),
        Cell::Bool(true)
    );
    c.ok("BEGIN");
    assert_eq!(c.show("transaction_read_only"), "on");
    c.ok("COMMIT");
    c.ok("SET application_name = 'r'");
    assert_eq!(c.show("application_name"), "r");
}

#[test]
fn pg_is_in_recovery_is_a_boolean_and_false_on_a_primary() {
    let (core, _g) = new_core("sql4529-recovery");
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "SELECT pg_is_in_recovery()",
        "SELECT pg_catalog.pg_is_in_recovery()",
    ] {
        let r = c.query(sql);
        assert_eq!(column_name(&r), "pg_is_in_recovery");
        assert_eq!(r.rows[0].cells, vec![Cell::Bool(false)]);
        let described = core
            .describe_parsed_in_session(&c.session, &core.parse_sql(sql).expect("parse"))
            .expect("describe")
            .expect("columns");
        assert_eq!(described, r.columns);
    }
    assert_eq!(c.code("SELECT pg_is_in_recovery(1)"), "42883");
}

/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn pg_is_in_recovery_is_reserved_and_rejected_in_definitions() {
    let (core, _g) = new_core("sql4529-recovery-reject");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY, a BOOLEAN)");
    let call = "pg_is_in_recovery()";
    for (sql, code) in [
        (format!("CREATE INDEX i ON t (({call}))"), "42P17"),
        (
            format!("CREATE TABLE g (a BOOLEAN GENERATED ALWAYS AS ({call}) STORED)"),
            "42P17",
        ),
        (
            format!("CREATE TABLE k (a BOOLEAN CHECK ({call}))"),
            "42601",
        ),
        (format!("CREATE VIEW v AS SELECT {call}"), "42601"),
        (
            "CREATE FUNCTION pg_is_in_recovery() RETURNS int LANGUAGE sql AS 'select 1'"
                .to_string(),
            "42723",
        ),
    ] {
        assert_eq!(c.code(&sql), code, "{sql}");
    }
}

#[test]
fn set_and_reset_change_the_value_and_show_reports_it() {
    let (core, _g) = new_core("sql4529-set");
    let mut c = Conn::new(&core, "alice");
    for (sql, name, value) in [
        ("SET application_name = 'web'", "application_name", "web"),
        (
            "SET SESSION application_name TO \"Web\"",
            "application_name",
            "Web",
        ),
        (
            "SET application_name TO \"my-app\"",
            "application_name",
            "my-app",
        ),
        ("SET application_name TO -1.5", "application_name", "-1.5"),
        ("SET application_name TO on", "application_name", "on"),
        ("SET application_name TO DEFAULT", "application_name", ""),
        ("SET extra_float_digits = 3", "extra_float_digits", "3"),
        ("SET extra_float_digits TO ' 2 '", "extra_float_digits", "2"),
        ("RESET extra_float_digits", "extra_float_digits", "1"),
        (
            "SET client_min_messages TO WARNING",
            "client_min_messages",
            "warning",
        ),
        (
            "SET SESSION client_min_messages = 'error'",
            "client_min_messages",
            "error",
        ),
        (
            "RESET client_min_messages;",
            "client_min_messages",
            "notice",
        ),
        (
            "SET IntervalStyle = 'POSTGRES'",
            "IntervalStyle",
            "postgres",
        ),
        (
            "SET standard_conforming_strings = 'true'",
            "standard_conforming_strings",
            "on",
        ),
        (
            "RESET standard_conforming_strings",
            "standard_conforming_strings",
            "on",
        ),
    ] {
        let outcome = c.ok(sql);
        assert!(
            matches!(
                outcome,
                SqlOutcome::SetSetting { reset } if reset == sql.starts_with("RESET")
            ),
            "{sql}: {outcome:?}"
        );
        assert_eq!(c.show(name), value, "{sql}");
    }
}

/// 汎用の設定の文・関数の拒否は、どの段で落ちても入力の値・名前を文言に載せない。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn rejections_never_echo_the_input() {
    let (core, _g) = new_core("sql4529-echo");
    let mut c = Conn::new(&core, "alice");
    for sql in [
        "SET application_name 'secretvalue'",
        "SET application_name secretvalue",
        "SET application_name 12345",
        "SET SESSION application_name 'secretvalue'",
        "SET extra_float_digits = - 'secretvalue'",
        "SET extra_float_digits = - secretvalue",
        "SET extra_float_digits = + 'secretvalue'",
        "SET application_name = 'a' 'secretvalue'",
        "SET application_name = ('secretvalue')",
        "SET application_name TO DEFAULT secretvalue",
        "SHOW application_name 'secretvalue'",
        "SHOW 'secretvalue'",
        "SHOW secretvalue",
        "RESET application_name 'secretvalue'",
        "SELECT current_setting('secretvalue')",
        "SELECT current_setting(secretvalue)",
        "SELECT current_setting('application_name', 'secretvalue')",
        "SELECT set_config('secretvalue', 'x', false)",
        "SELECT set_config('client_min_messages', 'secretvalue', false)",
        "SELECT set_config('application_name', 'secretvalue', true)",
        "SELECT set_config('application_name', 'x', 'secretvalue')",
        "SELECT set_config(secretvalue, 'x', false)",
    ] {
        let (_, message) = c.run(sql).expect_err(sql);
        for input in ["secretvalue", "12345"] {
            assert!(!message.contains(input), "{sql}: {message}");
        }
    }
    assert_eq!(c.show("application_name"), "");
}

/// 二重引用符の `"default"`・`"null"` はキーワードではなく値（PostgreSQL 17 と同じ）。
#[test]
fn quoted_default_and_null_are_values() {
    let (core, _g) = new_core("sql4529-quoted");
    let mut c = Conn::new(&core, "alice");
    for word in ["default", "DEFAULT", "null", "NULL", "array"] {
        for assign in ["TO", "="] {
            c.ok(&format!("SET application_name {assign} \"{word}\""));
            assert_eq!(c.show("application_name"), word);
        }
    }
    c.ok("BEGIN");
    c.ok("SET SESSION application_name TO \"default\";");
    assert_eq!(c.show("application_name"), "default");
    c.ok("COMMIT");
    for name in [
        "client_min_messages",
        "extra_float_digits",
        "IntervalStyle",
        "standard_conforming_strings",
    ] {
        assert_eq!(c.code(&format!("SET {name} TO \"default\"")), "22023");
        c.ok(&format!("SET {name} TO DEFAULT"));
    }
}

/// tracked: #3562
#[test]
fn unsupported_and_invalid_values_keep_the_previous_value() {
    let (core, _g) = new_core("sql4529-values");
    let mut c = Conn::new(&core, "alice");
    c.ok("SET client_min_messages = warning");
    c.ok("SET extra_float_digits = 2");
    for (sql, code) in [
        ("SET IntervalStyle = iso_8601", "0A000"),
        ("SET IntervalStyle = secretvalue", "22023"),
        ("SET client_min_messages = debug1", "0A000"),
        ("SET client_min_messages = secretvalue", "22023"),
        ("SET extra_float_digits = 0", "0A000"),
        ("SET extra_float_digits = secretvalue", "22023"),
        ("SET standard_conforming_strings = off", "0A000"),
        ("SET standard_conforming_strings = secretvalue", "22023"),
        ("SET LOCAL application_name = 'x'", "0A000"),
        ("SET application_name = NULL", "42601"),
        ("SET application_name = a, b", "42601"),
        ("SET application_name", "42601"),
        ("RESET application_name extra", "42601"),
    ] {
        let (got, message) = c.run(sql).expect_err(sql);
        assert_eq!(got, code, "{sql}");
        assert!(!message.contains("secretvalue"), "{sql}: {message}");
    }
    assert_eq!(c.show("client_min_messages"), "warning");
    assert_eq!(c.show("extra_float_digits"), "2");
    assert_eq!(c.show("application_name"), "");
}

#[test]
fn settings_follow_transaction_rollback_and_reset_all() {
    let (core, _g) = new_core("sql4529-rollback");
    let mut c = Conn::new(&core, "alice");
    c.ok("BEGIN");
    c.ok("SET application_name = 'a'");
    c.ok("ROLLBACK");
    assert_eq!(c.show("application_name"), "");
    c.ok("BEGIN");
    c.ok("SET application_name = 'kept'");
    c.ok("SAVEPOINT s");
    c.ok("SET application_name = 'dropped'");
    c.ok("ROLLBACK TO s");
    assert_eq!(c.show("application_name"), "kept");
    c.ok("COMMIT");
    assert_eq!(c.show("application_name"), "kept");
    for reset in ["RESET ALL", "DISCARD ALL"] {
        c.ok("SET application_name = 'x'");
        c.ok("SET extra_float_digits = 3");
        c.ok(reset);
        assert_eq!(c.show("application_name"), "", "{reset}");
        assert_eq!(c.show("extra_float_digits"), "1", "{reset}");
    }
}

/// tracked: #3562
#[test]
fn set_config_goes_through_the_same_validation() {
    let (core, _g) = new_core("sql4529-set-config");
    let mut c = Conn::new(&core, "alice");
    assert_eq!(
        c.text("SELECT set_config('application_name', 'sc', false)"),
        "sc"
    );
    assert_eq!(c.show("application_name"), "sc");
    assert_eq!(
        c.text("SELECT set_config('application_name', NULL, false)"),
        ""
    );
    assert_eq!(
        c.text("SELECT set_config('intervalstyle', 'postgres', false)"),
        "postgres"
    );
    c.ok("BEGIN READ ONLY");
    assert_eq!(
        c.text("SELECT set_config('client_min_messages', 'error', false)"),
        "error"
    );
    c.ok("ROLLBACK");
    assert_eq!(c.show("client_min_messages"), "notice");
    assert_eq!(
        c.code("SELECT set_config('extra_float_digits', '0', false)"),
        "0A000"
    );
}

/// DDL を積んだ Tx の中と、設定値と同じ名前の一時表があっても動く。
#[test]
fn settings_work_after_ddl_and_beside_a_temp_table_of_the_same_name() {
    let (core, _g) = new_core("sql4529-ddl");
    let mut c = Conn::new(&core, "alice");
    c.ok("CREATE TEMP TABLE warning (a TEXT)");
    c.ok("SET client_min_messages TO warning");
    c.ok("BEGIN");
    c.ok("CREATE TABLE t (id INTEGER PRIMARY KEY)");
    c.ok("SET application_name = 'ddl'");
    assert_eq!(c.show("application_name"), "ddl");
    assert_eq!(c.show("transaction_read_only"), "off");
    assert_eq!(c.cell("SELECT pg_is_in_recovery()"), Cell::Bool(false));
    c.ok("ROLLBACK");
    c.ok("SET search_path TO public");
    assert_eq!(c.show("client_min_messages"), "warning");
}

/// 認証・テナント・ロール・RLS の設定名と未知の名前は、同じ応答で拒否する。
/// intentional: docs/design/system-catalog-tenant-boundary.md
#[test]
fn forbidden_and_unknown_names_are_indistinguishable() {
    let (core, _g) = new_core("sql4529-boundary");
    let mut c = Conn::new(&core, "alice");
    let forbidden = ["fandhe_db.tenant", "role", "session_authorization"];
    let unknown = "no_such_key_xyz";
    for template in [
        "SHOW {}",
        "SELECT current_setting('{}')",
        "SELECT set_config('{}', 'bob', false)",
    ] {
        let expected = c.run(&template.replace("{}", unknown)).expect_err(unknown);
        for name in forbidden {
            let got = c.run(&template.replace("{}", name)).expect_err(name);
            assert_eq!(got, expected, "{template} {name}");
            assert!(!got.1.contains(name), "{}", got.1);
        }
    }
    // `SET`・`RESET` は、専用文を持たない名前どうしで応答が一致し、名前も値も載せない。
    for template in ["SET {} = 'bob'", "SET SESSION {} TO 'bob'", "RESET {}"] {
        let expected = c.run(&template.replace("{}", unknown)).expect_err(unknown);
        for name in [
            "a.no_such_key_xyz",
            "fandhe_db.tenant",
            "session_authorization_x",
            "default_transaction_read_only",
            "transaction_read_only",
            "server_version",
        ] {
            let got = c.run(&template.replace("{}", name)).expect_err(name);
            assert_eq!(got, expected, "{template} {name}");
        }
        assert!(!expected.1.contains(unknown), "{}", expected.1);
        assert!(!expected.1.contains("bob"), "{}", expected.1);
    }
    assert_eq!(c.code("SHOW ALL"), "42601");
}

/// 他テナント（bob・carol）のオブジェクトと設定の有無で alice の応答が変わらず、設定は漏れない。
#[test]
fn responses_do_not_depend_on_other_tenants() {
    let probes = [
        "SHOW application_name",
        "SHOW transaction_read_only",
        "SHOW default_transaction_read_only",
        "SHOW role",
        "SHOW role_bob",
        "SELECT pg_is_in_recovery()",
        "SELECT current_setting('application_name')",
    ];
    let observe = |with_others: bool| {
        let (core, _g) = new_core("sql4529-tenants");
        // 一時表と設定はセッションの状態なので、alice の問い合わせが終わるまで接続を保持する。
        let mut others = Vec::new();
        if with_others {
            for tenant in ["bob", "carol"] {
                let mut other = Conn::new(&core, tenant);
                other.ok(&format!("CREATE ROLE role_{tenant}"));
                other.ok(&format!("CREATE TABLE t_{tenant} (id INTEGER PRIMARY KEY)"));
                other.ok(&format!(
                    "INSERT INTO t_{tenant} (id) VALUES (1) USING OPERATION_ID 'op-{tenant}'"
                ));
                other.ok("CREATE TEMP TABLE application_name (a TEXT)");
                other.ok("SET application_name = 'other-app'");
                other.ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY");
                other.ok("BEGIN");
                others.push(other);
            }
        }
        let mut alice = Conn::new(&core, "alice");
        probes
            .iter()
            .map(|sql| format!("{:?}", alice.run(sql)))
            .collect::<Vec<_>>()
    };
    assert_eq!(observe(false), observe(true));
}
