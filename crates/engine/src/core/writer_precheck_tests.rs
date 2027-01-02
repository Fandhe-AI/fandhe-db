//! 占有の前の判定（`writer_precheck`）と、占有の後の判定の間に権限・対象が変わったときのクレート内テスト（SQL-40・RLS-12・
//! SQL-80 のポインタ。Issue #4675）。前の判定を通っても、後の判定が変化を拾って拒否することを、同期点で別スレッドから
//! 変化を確定させて確かめる。文ごとの応答と占有の有無は `tests/table_rls/sql40_authorize_before_writer.rs` が受け持つ。

use super::matview_job_tests::{ctx, new_core_with, run_ok};
use super::EngineCore;
use crate::sql::mode::SessionState;
use crate::test_sync::SyncPoint;
use crate::test_util::temp_db::CleanupGuard;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    s.bind_role_ids(id, id);
    if ddl {
        s.allow_ddl();
    }
    s
}

/// ロールに束縛しない運用者。
fn operator_of(tenant: &str) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant(tenant));
    s.allow_ddl();
    s
}

/// ロール `op`（1。運用者）・`act`（2。文を実行する）・`oth`（3）・`grp`（4）。
fn world(core: &EngineCore) {
    use crate::catalog::{ColumnDef, ColumnType, TableSchema};
    // HTTP の入口が行を指す疑似列 `id` を持つ表。
    let doc = TableSchema::new(
        "doc",
        vec![
            ColumnDef::new("lang", ColumnType::Text, true),
            ColumnDef::new("n", ColumnType::BigInt, true),
        ],
    );
    core.storage.create_table(&doc).expect("create doc");
    for r in ["op", "act", "oth", "grp"] {
        run_ok(core, "alice", &format!("CREATE ROLE {r}"));
    }
    for sql in [
        "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE TABLE par (id BIGINT PRIMARY KEY)",
        "CREATE TABLE chi (id BIGINT PRIMARY KEY, p BIGINT REFERENCES par (id))",
        "CREATE SEQUENCE sq",
        "CREATE SCHEMA se",
        "GRANT INSERT ON t TO act",
        "GRANT USAGE, UPDATE ON SEQUENCE sq TO act",
        "GRANT TRUNCATE ON par, chi TO act",
        "ALTER SCHEMA se OWNER TO act",
        "GRANT oth TO act WITH ADMIN OPTION",
        "GRANT grp TO act",
        "CREATE TABLE mine (id BIGINT PRIMARY KEY)",
        "ALTER TABLE mine OWNER TO act",
        "CREATE VIEW lv AS SELECT id FROM mine",
        "ALTER VIEW lv OWNER TO act",
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.t (id BIGINT PRIMARY KEY)",
        "CREATE VIEW sc.v AS SELECT id FROM sc.t",
        "GRANT USAGE ON SCHEMA sc TO act",
        "GRANT ALL ON sc.t, sc.v TO act",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // 関数は作成者が所有者になる。
    let f = "CREATE FUNCTION f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a + 1'";
    core.execute_sql_in_session(&ctx("alice"), &mut bound(2, true), f)
        .unwrap_or_else(|e| panic!("{f}: {e}"));
}

mod objects;
mod view_definitions;
mod view_owners;

/// 文を流す経路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Path {
    Autocommit,
    Txn,
    /// Tx の外の、区間の Tx に載らない拡張クエリ。
    Extended,
    /// 明示 Tx の拡張クエリ。
    ExtendedTxn,
    /// 複数文の簡易クエリの暗黙 Tx。占有は、文を解析する前の開始のときに取る。
    Implicit,
}

/// 1 件の競合の試験の条件。
struct Race<'a> {
    label: &'a str,
    /// [`world`] の後に運用者が流す文。
    setup: &'a [&'a str],
    /// 競合の前に `act` のセッションで流す文。
    before: &'a [&'a str],
    /// 明示 Tx の `BEGIN` の後、`sql` の前に流す文。
    first: &'a [&'a str],
    path: Path,
    /// `changes` を確定させる同期点。
    at: SyncPoint,
}

impl Race<'_> {
    /// `sql` を `act` で流し、占有の前後の判定の間に運用者の `changes` を確定させる。応答の SQLSTATE（成功は `ok`）を返す。
    fn run(&self, sql: &str, changes: &[&str]) -> String {
        let (answer, reached) = self.answer(sql, changes);
        assert!(reached, "{sql}: no sync point");
        match answer.split_once(':') {
            Some((code, _)) => code.to_string(),
            None => answer,
        }
    }

    /// `act` のセッションを用意し、同期点で `changes` を確定させるようにする。戻り値の数は、同期点に届いた回数。
    fn start(
        &self,
        changes: &[&str],
    ) -> (
        Arc<EngineCore>,
        CleanupGuard,
        SessionState,
        Arc<AtomicUsize>,
    ) {
        self.start_as(bound(2, false), changes)
    }

    /// [`Self::start`] の、`act` の代わりに `s` を使う版。
    fn start_as(
        &self,
        mut s: SessionState,
        changes: &[&str],
    ) -> (
        Arc<EngineCore>,
        CleanupGuard,
        SessionState,
        Arc<AtomicUsize>,
    ) {
        let (core, guard) = new_core_with(self.label, None);
        let core = Arc::new(core);
        world(&core);
        for sql in self.setup {
            let mut op = bound(1, true);
            // 先の文が作った関数を見せる。
            core.load_session_udfs(&ctx("alice"), &mut op)
                .expect("udfs");
            core.execute_sql_in_session(&ctx("alice"), &mut op, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        for sql in self.before {
            core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        core.load_session_udfs(&ctx("alice"), &mut s).expect("udfs");
        let calls = Arc::new(AtomicUsize::new(0));
        let at = self.at;
        let (weak, seen): (Weak<_>, _) = (Arc::downgrade(&core), Arc::clone(&calls));
        let changes: Vec<String> = changes.iter().map(|s| s.to_string()).collect();
        core.storage.set_sync_hook(Some(Arc::new(move |p| {
            // 変化の側の文も同じ同期点を通るので、最初の 1 回だけ反応する。
            if p != at || seen.fetch_add(1, Ordering::SeqCst) != 0 {
                return;
            }
            let core = weak.upgrade().expect("core");
            let changes = changes.clone();
            std::thread::spawn(move || {
                for sql in &changes {
                    let (tenant, mut s, sql) = match sql.strip_prefix("bob: ") {
                        Some(sql) => ("bob", operator_of("bob"), sql),
                        None => ("alice", bound(1, true), sql.as_str()),
                    };
                    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            })
            .join()
            .expect("join");
        })));
        (core, guard, s, calls)
    }

    /// [`Self::run`] の本体。`<SQLSTATE>: <文言>`（成功は `ok`）と、同期点に届いたかを返す。`bob: ` で始まる変更は
    /// 別テナントの運用者が流す。明示 Tx の拒否の後に占有が残っていれば、応答の末尾に ` (writer kept)` を付ける。
    fn answer(&self, sql: &str, changes: &[&str]) -> (String, bool) {
        let (core, _g, s, calls) = self.start(changes);
        self.answer_on(&core, s, &calls, sql)
    }

    /// [`Self::answer`] の、[`Self::start`] が用意した DB で流す側。
    fn answer_on(
        &self,
        core: &EngineCore,
        s: SessionState,
        calls: &AtomicUsize,
        sql: &str,
    ) -> (String, bool) {
        let (answer, reached) = self.detail_on(core, s, calls, sql);
        match answer.starts_with("ok") {
            true => ("ok".to_string(), reached),
            false => (answer, reached),
        }
    }

    /// [`Self::answer_on`] の、成功の応答に結果の中身を付ける版（`ok <結果>`）。
    fn detail_on(
        &self,
        core: &EngineCore,
        mut s: SessionState,
        calls: &AtomicUsize,
        sql: &str,
    ) -> (String, bool) {
        let mut t = core.new_session_transaction();
        self.detail_in(core, &mut s, &mut t, calls, sql)
    }

    /// [`Self::detail_on`] の、Tx を呼び出し元が持つ版。
    fn detail_in<'e>(
        &self,
        core: &'e EngineCore,
        s: &mut SessionState,
        t: &mut crate::sql::transaction::SessionTransaction<'e>,
        calls: &AtomicUsize,
        sql: &str,
    ) -> (String, bool) {
        if matches!(self.path, Path::Txn | Path::ExtendedTxn) {
            // 先に流す文の同期点では反応しない。
            calls.store(1, Ordering::SeqCst);
            core.execute_sql_in_txn(&ctx("alice"), s, t, "BEGIN")
                .expect("begin");
            for sql in self.first {
                // `op: ` で始まる文は、運用者が別のセッションで確定させる。
                if let Some(sql) = sql.strip_prefix("op: ") {
                    core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                    continue;
                }
                core.execute_sql_in_txn(&ctx("alice"), s, t, sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
            calls.store(0, Ordering::SeqCst);
        }
        let result = match self.path {
            // `COPY ... TO` は専用の入口が実行まで行う。
            Path::Autocommit | Path::Txn if sql.starts_with("COPY") => core
                .begin_copy_in_txn(&ctx("alice"), s, t, sql)
                .map(|p| format!("{p:?}")),
            Path::Autocommit => core
                .execute_sql_in_session(&ctx("alice"), s, sql)
                .map(|o| format!("{o:?}")),
            Path::Txn => core
                .execute_sql_in_txn(&ctx("alice"), s, t, sql)
                .map(|o| format!("{o:?}")),
            Path::Implicit => core
                .begin_implicit_transaction_for(t, s, &[sql, "SELECT 1"])
                .and_then(|()| core.execute_sql_in_txn(&ctx("alice"), s, t, sql))
                .map(|o| format!("{o:?}")),
            Path::Extended | Path::ExtendedTxn => {
                let prepared = match core.parse_sql_prepared_with_declared_in_session(s, sql, &[]) {
                    Ok(prepared) => prepared,
                    Err(e) => {
                        let reached = calls.load(Ordering::SeqCst) >= 1;
                        return (format!("{}: {e}", e.wire_code()), reached);
                    }
                };
                // `$n` には、どれも `sc.q`（SEQUENCE の名前）を渡す。
                let count = (1..=9)
                    .take_while(|n| sql.contains(&format!("${n}")))
                    .count();
                let values = vec![Some(b"sc.q".to_vec()); count];
                core.bind_prepared_in_session(s, &prepared, &values)
                    .and_then(|parsed| {
                        core.execute_prepared_in_txn(&ctx("alice"), s, t, &prepared, &parsed)
                    })
                    .map(|o| format!("{o:?}"))
            }
        };
        let mut answer = match result {
            Ok(detail) => format!("ok {detail}"),
            Err(e) => format!("{}: {e}", e.wire_code()),
        };
        if !answer.starts_with("ok") && core.storage.begin_explicit_write_txn_nowait().is_err() {
            answer.push_str(" (writer kept)");
        }
        (answer, calls.load(Ordering::SeqCst) >= 1)
    }
}

/// [`world`] だけで [`Race::run`] を流す。
fn run_with_change(label: &str, in_txn: bool, sql: &str, changes: &[&str]) -> String {
    let race = Race {
        label,
        setup: &[],
        before: &[],
        first: &[],
        path: if in_txn { Path::Txn } else { Path::Autocommit },
        at: SyncPoint::WriterPrechecked,
    };
    race.run(sql, changes)
}

/// 前の判定を通った後の `REVOKE`・所有者の変更・`DROP`・作り直しは、占有の後の判定が拒否する。
#[test]
fn changes_between_the_two_checks_are_seen_by_the_second_one() {
    let recreated_function = [
        "DROP FUNCTION f",
        "CREATE FUNCTION f(a BIGINT) RETURNS BIGINT LANGUAGE sql AS 'SELECT a + 2'",
    ];
    let recreated_sequence = ["DROP SEQUENCE sq", "CREATE SEQUENCE sq"];
    let cases: &[(&str, &[&str], &str)] = &[
        (
            "SELECT nextval('sq')",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        ("SELECT nextval('sq')", &["DROP SEQUENCE sq"], "42P01"),
        ("SELECT nextval('sq')", &recreated_sequence, "42501"),
        (
            "SELECT setval('sq', 5)",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        (
            "INSERT INTO t (id, n) VALUES (1, nextval('sq'))",
            &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
            "42501",
        ),
        (
            "TRUNCATE par CASCADE",
            &["REVOKE TRUNCATE ON chi FROM act"],
            "42501",
        ),
        (
            "GRANT SELECT ON mine TO oth",
            &["ALTER TABLE mine OWNER TO op"],
            "42501",
        ),
        (
            "ALTER TABLE mine OWNER TO grp",
            &["ALTER TABLE mine OWNER TO op"],
            "42501",
        ),
        ("DROP SCHEMA se", &["ALTER SCHEMA se OWNER TO op"], "42501"),
        (
            "DROP SCHEMA se",
            &["CREATE TABLE se.x (id BIGINT PRIMARY KEY)"],
            "2BP01",
        ),
        (
            "ALTER SCHEMA se RENAME TO s9",
            &["CREATE SCHEMA s9"],
            "42P06",
        ),
        ("DROP FUNCTION f", &recreated_function, "42501"),
        ("GRANT oth TO grp", &["REVOKE oth FROM act"], "42501"),
        (
            "ALTER DEFAULT PRIVILEGES FOR ROLE grp GRANT SELECT ON TABLES TO oth",
            &["REVOKE grp FROM act"],
            "42501",
        ),
    ];
    for in_txn in [false, true] {
        for (sql, changes, want) in cases {
            let got = run_with_change("writer-precheck-toctou", in_txn, sql, changes);
            assert_eq!(&got, want, "in_txn={in_txn} {sql} / {changes:?}");
        }
    }
}

/// `LOCK TABLE` も 2 つの判定の間の変化を後の判定で見る（ビューの所有者の権限・同名の別の種別への作り直し・SCHEMA の
/// `USAGE` を含む）。
#[test]
fn lock_table_is_checked_again_after_the_writer() {
    let usage: &[&str] = &["REVOKE USAGE ON SCHEMA sc FROM act"];
    let cases: &[(&str, &[&str], &str)] = &[
        ("LOCK TABLE t IN ROW EXCLUSIVE MODE", &[], "ok"),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["REVOKE INSERT ON t FROM act"],
            "42501",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["DROP TABLE t"],
            "42P01",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &["DROP TABLE t", "CREATE TABLE t (id BIGINT PRIMARY KEY)"],
            "42501",
        ),
        (
            "LOCK TABLE t IN ROW EXCLUSIVE MODE",
            &[
                "DROP TABLE t",
                "CREATE MATERIALIZED VIEW t AS SELECT id FROM par",
            ],
            "42809",
        ),
        ("LOCK TABLE lv", &[], "ok"),
        ("LOCK TABLE lv", &["ALTER TABLE mine OWNER TO op"], "42501"),
        ("LOCK TABLE sc.t", &[], "ok"),
        ("LOCK TABLE sc.v", &[], "ok"),
        ("LOCK TABLE sc.t", usage, "42501"),
        ("LOCK TABLE sc.t IN ACCESS SHARE MODE", usage, "42501"),
        ("LOCK TABLE sc.v", usage, "42501"),
        ("LOCK TABLE lv, sc.t", usage, "42501"),
        ("LOCK TABLE lv", usage, "ok"),
        ("LOCK TABLE sc.t", &["DROP SCHEMA sc CASCADE"], "42P01"),
        ("LOCK TABLE sc.t", &["ALTER SCHEMA sc RENAME TO sd"], "ok"),
    ];
    for (sql, changes, want) in cases {
        let got = run_with_change("writer-precheck-lock", true, sql, changes);
        assert_eq!(&got, want, "{sql} / {changes:?}");
    }
}

/// 前の判定を通った後に、別の主体が同じ変更を先に確定させても成功する（後の判定が「変更なし」を扱う）。
#[test]
fn the_same_change_made_in_between_still_succeeds() {
    for in_txn in [false, true] {
        for (sql, change) in [
            ("GRANT SELECT ON mine TO oth", "GRANT SELECT ON mine TO oth"),
            ("GRANT oth TO grp", "GRANT oth TO grp"),
        ] {
            let got = run_with_change("writer-precheck-same", in_txn, sql, &[change]);
            assert_eq!(got, "ok", "in_txn={in_txn} {sql}");
        }
    }
}

/// 事前判定の読みは Tx の読み取り集合に入らず、占有を取るときの `40001` を増やさない。判定が終われば記録は元に戻る。
#[test]
fn the_first_check_does_not_extend_the_read_set() {
    let (core, _g) = new_core_with("writer-precheck-readset", None);
    world(&core);
    let scope = crate::sql::read_set::ReadSetScope::enter();
    let pre = core.storage.begin_preflight().expect("preflight");
    crate::catalog::get_table_schema_in_txn(pre.read_txn(), "par").expect("schema");
    drop(pre);
    crate::sql::read_set::record("mine");
    let set = scope.finish();
    assert!(!set.contains("par"));
    assert!(set.contains("mine"));
}

/// `d`・`src`・`sc.t`・ビュー `dv` を `act` が読み書きでき、`g` は `grp` を通じて、`mine` は所有者として書ける。
const RACE_WORLD: [&str; 9] = [
    "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d (id, n) VALUES (1, 1), (2, 2)",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO src (id, n) VALUES (1, 5), (6, 6)",
    "CREATE TABLE g (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE VIEW dv AS SELECT id, n FROM d",
    "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON d, sc.t, dv TO act",
    "GRANT SELECT ON src TO act",
    "GRANT INSERT ON g TO grp",
];

const INS: &str = "INSERT INTO d (id, n) VALUES (9, 9)";
const INS_RETURNING: &str = "INSERT INTO d (id, n) VALUES (9, 9) RETURNING n";
const INS_SELECT: &str = "INSERT INTO d (id, n) SELECT id, n FROM src WHERE id = 6 LIMIT 10";
const UPSERT: &str = "INSERT INTO d (id, n) VALUES (1, 9) ON CONFLICT (id) DO UPDATE SET n = 9";
const UPD: &str = "UPDATE d SET n = 5 WHERE id = 1";
const UPD_RANGE: &str = "UPDATE d SET n = 5 WHERE n > 0";
const UPD_FROM: &str = "UPDATE d SET n = src.n FROM src WHERE d.id = src.id";
const UPD_SUBQUERY: &str = "UPDATE d SET n = 5 WHERE id IN (SELECT id FROM src)";
const DEL: &str = "DELETE FROM d WHERE id = 1";
const DEL_USING: &str = "DELETE FROM d USING src WHERE d.id = src.id";
const MERGE: &str =
    "MERGE INTO d USING src ON d.id = src.id WHEN MATCHED THEN UPDATE SET n = src.n \
                     WHEN NOT MATCHED THEN INSERT (id, n) VALUES (src.id, src.n)";
const CTE: &str = "WITH x AS (INSERT INTO d (id, n) VALUES (9, 9) RETURNING id) SELECT id FROM x";
const TRUNCATE: &str = "TRUNCATE d";
const DO: &str = "DO $$ BEGIN INSERT INTO d (id, n) VALUES (9, 9); END $$";
const VIEW_INS: &str = "INSERT INTO dv (id, n) VALUES (9, 9)";
const VIEW_UPD: &str = "UPDATE dv SET n = 5 WHERE id = 1";
const VIEW_DEL: &str = "DELETE FROM dv WHERE id = 1";
const SC_INS: &str = "INSERT INTO sc.t (id) VALUES (9)";
const SC_UPD: &str = "UPDATE sc.t SET id = 5 WHERE id = 1";
const SC_DEL: &str = "DELETE FROM sc.t WHERE id = 1";
const SC_TRUNCATE: &str = "TRUNCATE sc.t";
const GRP_INS: &str = "INSERT INTO g (id, n) VALUES (9, 9)";
const OWNER_INS: &str = "INSERT INTO mine (id) VALUES (9)";

const FOR_UPDATE: &str = "SELECT id FROM d WHERE id = 1 FOR UPDATE";
const FOR_SHARE: &str = "SELECT id FROM d WHERE id = 1 FOR SHARE";
const FOR_UPDATE_NOWAIT: &str = "SELECT id FROM d WHERE id = 1 FOR UPDATE NOWAIT";
const FOR_UPDATE_SKIP: &str = "SELECT id FROM d WHERE id = 1 FOR UPDATE SKIP LOCKED";
const SC_FOR_UPDATE: &str = "SELECT id FROM sc.t WHERE id = 1 FOR UPDATE";

const EXPLAIN_UPD: &str = "EXPLAIN ANALYZE UPDATE d SET n = 5 WHERE id = 1";
const EXPLAIN_INS: &str = "EXPLAIN ANALYZE INSERT INTO d (id, n) VALUES (9, 9)";
const EXPLAIN_MERGE: &str =
    "EXPLAIN ANALYZE MERGE INTO d USING src ON d.id = src.id WHEN MATCHED THEN DELETE";

const ON_D: [&str; 21] = [
    INS,
    INS_RETURNING,
    INS_SELECT,
    UPSERT,
    UPD,
    UPD_RANGE,
    UPD_FROM,
    UPD_SUBQUERY,
    DEL,
    DEL_USING,
    MERGE,
    CTE,
    TRUNCATE,
    DO,
    FOR_UPDATE,
    FOR_SHARE,
    FOR_UPDATE_NOWAIT,
    FOR_UPDATE_SKIP,
    EXPLAIN_UPD,
    EXPLAIN_INS,
    EXPLAIN_MERGE,
];

/// 占有を待つ間に確定した変更を、書き込みの文が占有の後に見る。変更が無い・関係しない変更なら、前の判定を通った文は
/// そのまま成功する（後の判定だけが厳しくならない）。
#[test]
fn write_statements_are_checked_again_after_the_writer() {
    // `TRUNCATE` は、占有の前の判定が、消えた表を権限の無い表と同じに扱う。
    let missing = |sql: &str| {
        if sql.starts_with("TRUNCATE") {
            "42501"
        } else {
            "42P01"
        }
    };
    let mut cases: Vec<(&str, &[&str], &str)> = Vec::new();
    let all = ON_D.iter().chain(&[
        VIEW_INS,
        VIEW_UPD,
        VIEW_DEL,
        SC_INS,
        SC_UPD,
        SC_DEL,
        SC_TRUNCATE,
        SC_FOR_UPDATE,
        GRP_INS,
        OWNER_INS,
    ]);
    for sql in all {
        cases.push((sql, &[], "ok"));
        cases.push((sql, &["REVOKE INSERT ON t FROM act"], "ok"));
    }
    for sql in ON_D {
        cases.push((sql, &["REVOKE ALL ON d FROM act"], "42501"));
    }
    for sql in [UPD, UPD_RANGE, DEL, UPSERT, INS_RETURNING, MERGE] {
        cases.push((sql, &["REVOKE SELECT ON d FROM act"], "42501"));
    }
    for sql in [FOR_UPDATE, FOR_SHARE, FOR_UPDATE_NOWAIT, FOR_UPDATE_SKIP] {
        cases.push((sql, &["REVOKE UPDATE ON d FROM act"], "42501"));
        cases.push((sql, &["REVOKE SELECT ON d FROM act"], "42501"));
    }
    for sql in [INS_SELECT, UPD_FROM, UPD_SUBQUERY, DEL_USING, MERGE] {
        cases.push((sql, &["REVOKE SELECT ON src FROM act"], "42501"));
    }
    let narrowed: &[&str] = &[
        "REVOKE INSERT, UPDATE ON d FROM act",
        "GRANT INSERT (id), UPDATE (id) ON d TO act",
    ];
    for sql in [INS, INS_SELECT, UPD, UPSERT] {
        cases.push((sql, narrowed, "42501"));
    }
    // 残った列の付与だけで足りる文。列を調べる読み取りが Tx の読み取り集合に入ると `40001` になる。
    cases.push(("INSERT INTO d (id) VALUES (9)", narrowed, "ok"));
    for sql in [VIEW_INS, VIEW_UPD, VIEW_DEL] {
        cases.push((sql, &["REVOKE ALL ON dv FROM act"], "42501"));
    }
    for sql in [SC_INS, SC_UPD, SC_DEL, SC_TRUNCATE, SC_FOR_UPDATE] {
        cases.push((sql, &["REVOKE USAGE ON SCHEMA sc FROM act"], "42501"));
        cases.push((sql, &["DROP SCHEMA sc CASCADE"], missing(sql)));
    }
    cases.push((GRP_INS, &["REVOKE grp FROM act"], "42501"));
    cases.push((GRP_INS, &["REVOKE INSERT ON g FROM grp"], "42501"));
    cases.push((OWNER_INS, &["ALTER TABLE mine OWNER TO op"], "42501"));
    for sql in [INS, UPD, INS_SELECT, DEL, TRUNCATE, FOR_UPDATE] {
        cases.push((
            sql,
            &[
                "DROP VIEW dv",
                "DROP TABLE d",
                "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
            ],
            "42501",
        ));
        cases.push((sql, &["DROP VIEW dv", "DROP TABLE d"], missing(sql)));
    }
    let mut wrong = Vec::new();
    let paths = [
        Path::Autocommit,
        Path::Txn,
        Path::Extended,
        Path::ExtendedTxn,
    ];
    for path in paths {
        for (sql, changes, want) in &cases {
            // 自動コミットの `DO` は、本体の文を解析する前に占有を取るので、間に変更が入らない。
            if *sql == DO && matches!(path, Path::Autocommit | Path::Extended) {
                continue;
            }
            let race = Race {
                label: "writer-recheck-dml",
                setup: &RACE_WORLD,
                before: &[],
                first: &[],
                path,
                at: SyncPoint::WriteRequirementRecorded,
            };
            let (got, reached) = race.answer(sql, changes);
            assert!(reached, "{path:?} {sql}: no sync point");
            // 文言に SCHEMA の内部キー（`#<id>.`）を出さない。
            if got.split(':').next() != Some(*want) || got.contains('#') {
                wrong.push(format!("{path:?} {sql} / {changes:?}: {got}, want {want}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// 書き込みの文の中の問い合わせだけが読む表の `SELECT` も、占有の直後に入口と同じ集め方で判定し直す。実行の段の検査より
/// 先に拒否するので、SAVEPOINT のある Tx にも占有が残らない。応答は、変更が文の前に確定していたときと同じ。
#[test]
fn reads_inside_a_write_are_checked_again_after_the_writer() {
    let mut setup = RACE_WORLD.to_vec();
    setup.extend([
        "CREATE TABLE deep (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO deep (id, n) VALUES (1, 5)",
        "GRANT SELECT, UPDATE ON src, deep TO act",
    ]);
    let nested = "id IN (SELECT id FROM src WHERE n IN (SELECT n FROM deep))";
    let mut statements = vec![
        "UPDATE d SET n = 5 WHERE @".to_string(),
        "DELETE FROM d WHERE @".to_string(),
        "DELETE FROM d WHERE @ RETURNING id".to_string(),
        "SELECT id FROM d WHERE @ FOR UPDATE".to_string(),
        "DO $$ BEGIN DELETE FROM d WHERE @; END $$".to_string(),
    ];
    for s in &mut statements {
        *s = s.replace('@', nested);
    }
    // 語を別名の位置に置いた形。
    for word in crate::test_util::sql_words::quotable_words() {
        statements.push(format!(
            "DELETE FROM d WHERE id IN (SELECT id AS \"{word}\" FROM src WHERE n IN (SELECT n AS \"{word}\" FROM deep))"
        ));
    }
    let cases: [(&[&str], &str); 6] = [
        (&[], "ok"),
        (&["REVOKE SELECT ON t FROM act"], "ok"),
        (&["REVOKE SELECT ON src FROM act"], "42501"),
        (&["REVOKE SELECT ON deep FROM act"], "42501"),
        (
            &[
                "REVOKE SELECT ON deep FROM act",
                "GRANT SELECT (id) ON deep TO act",
            ],
            "42501",
        ),
        (&["DROP TABLE deep"], "42P01"),
    ];
    let mut wrong = Vec::new();
    let mut run = |sql: &str, path: Path, changes: &[&str], want: &str| {
        // 自動コミットの `DO` は、本体の文を解析する前に占有を取るので、間に変更が入らない。
        if sql.starts_with("DO") && matches!(path, Path::Autocommit | Path::Extended) {
            return;
        }
        let race = |setup: &[&str], changes: &[&str], path: Path| {
            Race {
                label: "writer-recheck-inner-read",
                setup,
                before: &[],
                first: &["SAVEPOINT a"],
                path,
                at: SyncPoint::WriteRequirementRecorded,
            }
            .answer(sql, changes)
        };
        let (during, reached) = race(&setup, changes, path);
        let mut early = setup.clone();
        early.extend(changes);
        // 準備済みの文は、先に確定した変更では Parse が拒否するので、簡易クエリの応答と比べる。
        let (before, _) = race(&early, &[], Path::Txn);
        // 文の前から無い表は、本体が占有の後に拒否する（設計記録の「残っている形」）。
        let before = before.trim_end_matches(" (writer kept)");
        if !reached || during.split(':').next() != Some(want) || during != before {
            wrong.push(format!(
                "{path:?} {sql} / {changes:?}: during {during} | before {before}, want {want}"
            ));
        }
    };
    let paths = [
        Path::Autocommit,
        Path::Txn,
        Path::Extended,
        Path::ExtendedTxn,
    ];
    for (i, sql) in statements.iter().enumerate() {
        for path in paths {
            for (changes, want) in cases {
                // 語の一覧は、明示 Tx の 2 つの経路と、読む表の片方の `REVOKE` だけで見る。
                let words = i >= 5;
                let one = changes == ["REVOKE SELECT ON deep FROM act"];
                if !words || (one && matches!(path, Path::Txn | Path::ExtendedTxn)) {
                    run(sql, path, changes, want);
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// 占有を遅らせる暗黙 Tx の PL/pgSQL の列名の衝突検査（`42702`）は、列の定義も文のスナップショットから読む。本体の
/// 1 つ目の読み取りの間に列が足されても、その文は足される前の定義で衝突を判定して読む（Issue #4675）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_variable_conflict_is_checked_against_the_statement_snapshot() {
    let (core, _g) = new_core_with("writer-precheck-conflict-snapshot", None);
    let core = Arc::new(core);
    world(&core);
    let mut s = bound(1, true);
    for sql in [
        "INSERT INTO t (id, n) VALUES (1, 5)",
        "CREATE FUNCTION cf() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; extra BIGINT; \
         BEGIN SELECT count(*) INTO v FROM t; extra := 0; \
         SELECT count(*) INTO v FROM t WHERE id >= extra; RETURN v; END $$",
    ] {
        core.execute_sql_in_session(&ctx("alice"), &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    core.load_session_udfs(&ctx("alice"), &mut s).expect("udfs");
    let mut setup = core.new_session_transaction();
    let set = "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY";
    core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut setup, set)
        .expect("read only");
    let mut t = core.new_session_transaction();
    core.begin_implicit_transaction(&mut t, &s)
        .expect("implicit transaction");
    let calls = Arc::new(AtomicUsize::new(0));
    let (weak, seen): (Weak<_>, _) = (Arc::downgrade(&core), Arc::clone(&calls));
    core.storage.set_sync_hook(Some(Arc::new(move |p| {
        if p != SyncPoint::ReadStatementSnapshotAcquired || seen.fetch_add(1, Ordering::SeqCst) != 0
        {
            return;
        }
        let core = weak.upgrade().expect("core");
        std::thread::spawn(move || {
            let sql = "ALTER TABLE t ADD COLUMN extra BIGINT";
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        })
        .join()
        .expect("join");
    })));
    let got = core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "SELECT cf()");
    core.storage.set_sync_hook(None);
    assert!(calls.load(Ordering::SeqCst) >= 1, "no sync point");
    assert!(got.is_ok(), "{got:?}");
}

/// `CREATE TRIGGER ... WHEN` の列の検査は占有の後にあり、占有を待つ間に消えた列を参照するトリガは作らない
/// （Issue #4675）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_trigger_condition_is_checked_against_the_table_after_the_writer() {
    let setup: &[&str] =
        &["CREATE FUNCTION tw() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$"];
    const SQL: &str =
        "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.n > 0) EXECUTE FUNCTION tw()";
    for path in [Path::Txn, Path::Implicit] {
        let race = Race {
            label: "writer-precheck-trigger-when",
            setup,
            before: &[],
            first: &[],
            path,
            at: SyncPoint::WriterWaiting,
        };
        let (core, _g, s, calls) = race.start_as(bound(1, true), &["ALTER TABLE t DROP COLUMN n"]);
        let (answer, reached) = race.answer_on(&core, s, &calls, SQL);
        assert!(reached, "{path:?}: no sync point");
        assert!(answer.starts_with("42703"), "{path:?}: {answer}");
    }
}

/// 占有を取る読み取りの文（採番・データ変更 CTE の読み取り側）と、トリガの本体の読み取り。どの経路でも、占有を待つ間の
/// 変更を占有の直後に見る。拒否された文は、行を返さず、値を進めず、占有を残さない。
#[test]
fn reads_that_take_the_writer_are_checked_again() {
    let mut setup = RACE_WORLD.to_vec();
    setup.extend([
        // 明示 Tx は、行があって採番するときだけ占有を取る。
        "INSERT INTO sc.t (id) VALUES (1)",
        // 本体が `src` を読む行トリガ。本体の権限は発火元のロールで判定する。
        "CREATE TABLE sc.tt (id BIGINT PRIMARY KEY, n BIGINT)",
        "GRANT INSERT ON sc.tt TO act",
        "CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS \
         $$ DECLARE v BIGINT; BEGIN SELECT max(n) INTO v FROM src; NEW.n := v; RETURN NEW; END $$",
        "CREATE TRIGGER tr BEFORE INSERT ON sc.tt FOR EACH ROW EXECUTE FUNCTION tf()",
    ]);
    const NEXT: &str = "SELECT nextval('sq'), n FROM src";
    const NEXT_IN_SCHEMA: &str = "SELECT nextval('sq'), id FROM sc.t";
    const COPY_TO: &str = "COPY (SELECT nextval('sq'), n FROM src) TO STDOUT";
    const TRIGGER: &str = "INSERT INTO sc.tt (id, n) VALUES (nextval('sq'), 1)";
    let on_src = [
        NEXT,
        "EXPLAIN ANALYZE SELECT nextval('sq'), n FROM src",
        "WITH x AS (INSERT INTO d (id, n) VALUES (9, 9) RETURNING id) SELECT n FROM src",
        COPY_TO,
        TRIGGER,
    ];
    let mut cases: Vec<(&str, &[&str], &str)> = Vec::new();
    for sql in on_src {
        cases.push((sql, &[], "ok"));
        cases.push((sql, &["REVOKE SELECT ON d FROM grp"], "ok"));
        // 取り消しと同時に確定した行も返さない。
        cases.push((
            sql,
            &[
                "REVOKE SELECT ON src FROM act",
                "INSERT INTO src (id, n) VALUES (77, 777)",
            ],
            "42501",
        ));
        cases.push((
            sql,
            &[
                "REVOKE SELECT ON src FROM act",
                "GRANT SELECT (id) ON src TO act",
            ],
            "42501",
        ));
        cases.push((sql, &["DROP TABLE src"], "42P01"));
        if sql.contains("nextval") {
            // `SEQUENCE` の権限は、採番の本体が占有の後に判定する。
            cases.push((
                sql,
                &["REVOKE USAGE, UPDATE ON SEQUENCE sq FROM act"],
                "42501",
            ));
        }
    }
    cases.push((NEXT_IN_SCHEMA, &[], "ok"));
    cases.push((
        NEXT_IN_SCHEMA,
        &["REVOKE USAGE ON SCHEMA sc FROM act"],
        "42501",
    ));
    let mut wrong = Vec::new();
    for path in [
        Path::Autocommit,
        Path::Txn,
        Path::Extended,
        Path::ExtendedTxn,
    ] {
        for (sql, changes, want) in &cases {
            // `COPY` は拡張クエリの Bind を通らない（wire が同じ入口を呼ぶ）。
            if *sql == COPY_TO && matches!(path, Path::Extended | Path::ExtendedTxn) {
                continue;
            }
            let race = |setup: &[&str], changes: &[&str], path: Path| {
                let race = Race {
                    label: "writer-recheck-read",
                    setup,
                    before: &[],
                    first: &["SAVEPOINT a"],
                    path,
                    at: SyncPoint::WriteRequirementRecorded,
                };
                let (core, guard, s, calls) = race.start(changes);
                let (answer, reached) = race.answer_on(&core, s, &calls, sql);
                let next = op_rows(&core, "SELECT nextval('sq')");
                drop(guard);
                (answer, reached, next)
            };
            let (during, reached, next) = race(&setup, changes, path);
            // 準備済みの文は、先に確定した変更では Parse が拒否するので、簡易クエリの応答と比べる。
            let mut early = setup.clone();
            early.extend(*changes);
            let (before, ..) = race(&early, &[], Path::Txn);
            let untouched = *want == "ok" || next.contains("SignedInteger(1)");
            // トリガの本体の読み取りは、占有と採番の後に、本体の文の解析が拒否する（設計記録の「残っている形」）。
            let in_body = *sql == TRIGGER && changes.iter().any(|c| c.contains("src"));
            let same = if in_body {
                let answer = |s: &str| s.trim_end_matches(" (writer kept)").to_string();
                answer(&during) == answer(&before)
            } else {
                during == before && untouched
            };
            if !reached || during.split(':').next() != Some(*want) || !same {
                wrong.push(format!(
                    "{path:?} {sql} / {changes:?}: during {during} | before {before}, want {want}, next {next}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// `SET ROLE` 中の文は、切り替え先のロールの権限で判定し直す。
#[test]
fn a_switched_role_is_checked_again_after_the_writer() {
    for path in [
        Path::Autocommit,
        Path::Txn,
        Path::Extended,
        Path::ExtendedTxn,
    ] {
        let race = Race {
            label: "writer-recheck-setrole",
            setup: &RACE_WORLD,
            before: &["SET ROLE grp"],
            first: &[],
            path,
            at: SyncPoint::WriteRequirementRecorded,
        };
        assert_eq!(race.run(GRP_INS, &[]), "ok");
        assert_eq!(race.run(GRP_INS, &["REVOKE INSERT ON g FROM act"]), "ok");
        let revoked = race.run(GRP_INS, &["REVOKE INSERT ON g FROM grp"]);
        assert_eq!(revoked, "42501", "{path:?}");
    }
}

/// 再判定の読み取りは `40001` の判定に入らず、利用者の文の読み取りは入る。
#[test]
fn only_the_recheck_is_left_out_of_the_read_set() {
    // 列だけの付与なので、再判定は `d` の列の一覧を読む。
    let mut setup = RACE_WORLD.to_vec();
    setup.push("REVOKE INSERT ON d FROM act");
    setup.push("GRANT INSERT (id) ON d TO act");
    let ins = "INSERT INTO d (id) VALUES (9)";
    let d_changes: &[&str] = &["UPDATE d SET n = 7 WHERE id = 2"];
    let src_changes: &[&str] = &["UPDATE src SET n = 7 WHERE id = 6"];
    let cases: [(&[&str], &str, &[&str], &str); 10] = [
        (&[], ins, d_changes, "ok"),
        (&["SELECT id FROM src"], ins, d_changes, "ok"),
        (&["SELECT id FROM d"], ins, d_changes, "40001"),
        (&["SELECT id FROM src"], ins, src_changes, "40001"),
        (&["SELECT id FROM d"], ins, src_changes, "ok"),
        (&["SELECT id FROM d"], FOR_UPDATE, d_changes, "40001"),
        (&["SELECT id FROM d"], TRUNCATE, d_changes, "40001"),
        // 占有の前に文自身が読む表。
        (&[], UPD_FROM, src_changes, "40001"),
        (&[], DEL_USING, src_changes, "40001"),
        (&[], MERGE, src_changes, "40001"),
    ];
    let mut wrong = Vec::new();
    for path in [Path::Txn, Path::ExtendedTxn] {
        for (first, sql, changes, want) in cases {
            // `MERGE` は `d` の全列への `INSERT` が要る。
            let setup: &[&str] = if sql == MERGE { &RACE_WORLD } else { &setup };
            let race = Race {
                label: "writer-recheck-readset",
                setup,
                before: &[],
                first,
                path,
                at: SyncPoint::WriteRequirementRecorded,
            };
            let got = race.run(sql, changes);
            if got != want {
                wrong.push(format!(
                    "{path:?} {first:?} {sql} / {changes:?}: {got}, want {want}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong:\n{}", wrong.join("\n"));
}

/// 待つ間に確定した変更への拒否は、同じ変更が文の前に確定していたときの拒否と、コード・文言・順番が同じ。別テナントが
/// 同名の SCHEMA・表を変えても、共有の表へ書いても、応答は変わらない。
#[test]
fn a_refusal_after_the_writer_tells_nothing_new() {
    let revoke_d = "REVOKE ALL ON d FROM act";
    let revoke_src = "REVOKE ALL ON src FROM act";
    let bob: &[&str] = &[
        "bob: CREATE SCHEMA sc",
        "bob: CREATE TABLE sc.t (id BIGINT PRIMARY KEY)",
        "bob: DROP TABLE sc.t",
        "bob: INSERT INTO d (id, n) VALUES (50, 50)",
        "bob: INSERT INTO src (id, n) VALUES (50, 50)",
    ];
    let remade: &[&str] = &[
        "DROP VIEW dv",
        "DROP TABLE d",
        "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    ];
    let on_d: Vec<Vec<&str>> = vec![
        vec![revoke_d],
        remade.to_vec(),
        vec!["DROP VIEW dv", "DROP TABLE d"],
        vec![revoke_d, "DROP VIEW dv", "DROP TABLE d"],
    ];
    let mut cases: Vec<(&str, Vec<&str>)> = Vec::new();
    for sql in [
        INS,
        UPD,
        DEL,
        UPSERT,
        INS_SELECT,
        UPD_FROM,
        MERGE,
        FOR_UPDATE,
        EXPLAIN_UPD,
    ] {
        cases.extend(on_d.iter().map(|c| (sql, c.clone())));
    }
    cases.push((TRUNCATE, vec![revoke_d]));
    cases.push((TRUNCATE, remade.to_vec()));
    for sql in [INS_SELECT, UPD_FROM, DEL_USING, MERGE] {
        cases.push((sql, vec![revoke_src]));
        cases.push((sql, vec!["DROP TABLE src"]));
        cases.push((sql, vec![revoke_d, "DROP TABLE src"]));
        cases.push((sql, vec![revoke_src, "DROP VIEW dv", "DROP TABLE d"]));
    }
    for sql in [SC_INS, SC_UPD, SC_DEL, SC_TRUNCATE, SC_FOR_UPDATE] {
        let usage = "REVOKE USAGE ON SCHEMA sc FROM act";
        cases.push((sql, vec![usage]));
        cases.push((sql, vec!["REVOKE ALL ON sc.t FROM act"]));
        // 消えた表への `TRUNCATE` は、占有の前の判定が `42501` にする。
        if sql != SC_TRUNCATE {
            cases.push((sql, vec![usage, "DROP VIEW sc.v", "DROP TABLE sc.t"]));
            cases.push((sql, vec!["DROP VIEW sc.v", "DROP TABLE sc.t"]));
        }
    }
    let mut wrong = Vec::new();
    for path in [Path::Autocommit, Path::Txn] {
        for (sql, changes) in &cases {
            // 本体が占有の前に表を読み直す文は、消えた表をそこで `42P01` にする（既知の差。設計記録の表）。自動コミットの DML は
            // SCHEMA の表を、自動コミットの `INSERT ... SELECT` と明示 Tx の `UPDATE ... FROM`・`DELETE ... USING` は、
            // 対象の表と読む表を読み直す。
            let drops = |table: &str| changes.contains(&format!("DROP TABLE {table}").as_str());
            let other_table_dropped = if changes[0] == revoke_d && drops("src") {
                Some("42P01: undefined table: src")
            } else {
                (changes[0] == revoke_src && drops("d")).then_some("42P01: undefined table: d")
            };
            let missing_first = match path {
                Path::Autocommit if *sql != SC_FOR_UPDATE && changes[0].contains("USAGE") => {
                    drops("sc.t").then_some("42P01: undefined table: sc.t")
                }
                Path::Autocommit if *sql == INS_SELECT => other_table_dropped,
                Path::Txn if *sql == UPD_FROM || *sql == DEL_USING => other_table_dropped,
                _ => None,
            };
            let race = |setup: &[&str], changes: &[&str]| {
                Race {
                    label: "writer-recheck-answer",
                    setup,
                    before: &[],
                    first: &[],
                    path,
                    at: SyncPoint::WriteRequirementRecorded,
                }
                .answer(sql, changes)
            };
            let mut early = RACE_WORLD.to_vec();
            early.extend(changes);
            let (before, reached) = race(&early, &[]);
            assert!(!reached, "{sql} / {changes:?}: not refused by the parser");
            let (during, reached) = race(&RACE_WORLD, changes);
            assert!(reached, "{sql} / {changes:?}: no sync point");
            let mut with_bob = bob.to_vec();
            with_bob.extend(changes);
            let (with_bob, _) = race(&RACE_WORLD, &with_bob);
            let hidden = !during.contains('#');
            let expected = match missing_first {
                Some(answer) => before.starts_with("42501: ") && during == answer,
                None => during == before,
            };
            if !expected || with_bob != during || !hidden {
                wrong.push(format!(
                    "{path:?} {sql} / {changes:?}: before {before} | during {during} | bob {with_bob}"
                ));
            }
        }
        for sql in [INS, MERGE, FOR_UPDATE, TRUNCATE, SC_INS] {
            let race = Race {
                label: "writer-recheck-tenant",
                setup: &RACE_WORLD,
                before: &[],
                first: &[],
                path,
                at: SyncPoint::WriteRequirementRecorded,
            };
            assert_eq!(race.run(sql, bob), "ok", "{path:?} {sql}");
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// HTTP 表層の bound 書き込み入口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    Insert,
    InsertReturning,
    Upsert,
    UpsertUpdate,
    Update,
    UpdateReturning,
    Delete,
    DeleteChecked,
    DeleteCheckedReturning,
    PredicateUpdate,
    PredicateUpdateReturning,
    PredicateDelete,
    PredicateDeleteReturning,
}

/// 表 `doc`（`lang`・`n`）へ `entry` で書く。
fn bound_write(
    core: &EngineCore,
    s: &SessionState,
    entry: Bound,
) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
    use crate::row_codec::Value;
    use crate::sql::allowlist::{
        InsertLiteral, Projection, SetValue, ValidatedUpdate, WherePredicate,
    };
    use crate::sql::parser::{
        bind_update, BoundConflictAction, BoundConflictTarget, BoundDelete, BoundInsert,
        BoundUpsert, BoundUpsertValue,
    };
    let c = &ctx("alice");
    let row = |id| BoundInsert {
        table: "doc".to_string(),
        id,
        values: vec![Value::Text("fr".to_string()), Value::BigInt(9)],
        operation_id: None,
        volatile_default_columns: Vec::new(),
        id_omitted: false,
    };
    let update = |schema: &crate::catalog::TableSchema| {
        let validated = ValidatedUpdate {
            table_name: "doc".to_string(),
            assignments: vec![(
                "n".to_string(),
                SetValue::Literal(InsertLiteral::Number("5".to_string())),
            )],
            id_literal: "1".to_string(),
            operation_id: None,
            returning: None,
        };
        bind_update(&validated, schema)
    };
    let set = || vec![("n".to_string(), InsertLiteral::Number("5".to_string()))];
    let filter = || {
        vec![WherePredicate::Equality {
            column: "lang".to_string(),
            value: "ja".to_string(),
        }]
    };
    let delete = BoundDelete {
        table: "doc".to_string(),
        id: 1,
        operation_id: None,
    };
    let all = &Projection::All;
    match entry {
        Bound::Insert => core
            .execute_bound_insert_in_session(c, s, "doc", 1, None, |_| Ok(vec![row(9)]))
            .map(drop),
        Bound::InsertReturning => core
            .execute_bound_insert_returning_in_session(c, s, "doc", 1, None, all, |_| {
                Ok(vec![row(9)])
            })
            .map(drop),
        Bound::Upsert | Bound::UpsertUpdate => core
            .execute_bound_upsert_in_session(c, s, "doc", 1, None, |_| {
                let (target, action) = if entry == Bound::Upsert {
                    (
                        BoundConflictTarget::AnyUnique,
                        BoundConflictAction::DoNothing,
                    )
                } else {
                    let set = BoundUpsertValue::Literal(Value::BigInt(5));
                    let action = BoundConflictAction::DoUpdate {
                        assignments: vec![(1, set)],
                        condition: Vec::new(),
                    };
                    (BoundConflictTarget::RowId, action)
                };
                Ok(BoundUpsert {
                    table: "doc".to_string(),
                    rows: vec![row(1 + 8 * u64::from(entry == Bound::Upsert))],
                    target,
                    action,
                    operation_id: None,
                })
            })
            .map(drop),
        Bound::Update => core
            .execute_bound_update_in_session(c, s, "doc", &["n"], None, update)
            .map(drop),
        Bound::UpdateReturning => core
            .execute_bound_update_returning_in_session(c, s, "doc", None, all, update)
            .map(drop),
        Bound::Delete => core
            .execute_bound_delete_in_session(c, s, &delete)
            .map(drop),
        Bound::DeleteChecked => core
            .execute_bound_delete_checked_in_session(c, s, &delete, |_| Ok(()))
            .map(drop),
        Bound::DeleteCheckedReturning => core
            .execute_bound_delete_checked_returning_in_session(c, s, &delete, all, |_| Ok(()))
            .map(drop),
        Bound::PredicateUpdate => core
            .execute_bound_predicate_update_in_session(c, s, "doc", None, |_| Ok((set(), filter())))
            .map(drop),
        Bound::PredicateUpdateReturning => core
            .execute_bound_predicate_update_returning_in_session(c, s, "doc", None, all, |_| {
                Ok((set(), filter()))
            })
            .map(drop),
        Bound::PredicateDelete => core
            .execute_bound_predicate_delete_in_session(c, s, "doc", None, |_| Ok(filter()))
            .map(drop),
        Bound::PredicateDeleteReturning => core
            .execute_bound_predicate_delete_returning_in_session(c, s, "doc", None, all, |_| {
                Ok(filter())
            })
            .map(drop),
    }
}

/// HTTP 表層の bound 書き込み入口も、占有を待つ間の `REVOKE` を見て、何も書かずに拒否する。要る権限のどれか 1 つだけを
/// 取り消しても拒否し、要らない権限の取り消しでは拒否しない。
#[test]
fn bound_writes_are_checked_again_after_the_writer() {
    let setup = [
        "INSERT INTO doc (id, lang, n) VALUES (1, 'ja', 1), (2, 'ja', 2)",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON doc TO act",
    ];
    let mut wrong = Vec::new();
    for (entry, need) in [
        (Bound::Insert, &["INSERT"][..]),
        (Bound::InsertReturning, &["INSERT", "SELECT"]),
        (Bound::Upsert, &["INSERT"]),
        (Bound::UpsertUpdate, &["INSERT", "UPDATE", "SELECT"]),
        (Bound::Update, &["UPDATE", "SELECT"]),
        (Bound::UpdateReturning, &["UPDATE", "SELECT"]),
        (Bound::Delete, &["DELETE", "SELECT"]),
        (Bound::DeleteChecked, &["DELETE", "SELECT"]),
        (Bound::DeleteCheckedReturning, &["DELETE", "SELECT"]),
        (Bound::PredicateUpdate, &["UPDATE", "SELECT"]),
        (Bound::PredicateUpdateReturning, &["UPDATE", "SELECT"]),
        (Bound::PredicateDelete, &["DELETE", "SELECT"]),
        (Bound::PredicateDeleteReturning, &["DELETE", "SELECT"]),
    ] {
        let mut cases = vec![
            (vec![], "ok"),
            (vec!["REVOKE INSERT ON t FROM act".to_string()], "ok"),
            (vec!["REVOKE ALL ON doc FROM act".to_string()], "42501"),
            (vec!["DROP TABLE doc".to_string()], "42P01"),
        ];
        for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
            let want = if need.contains(&privilege) {
                "42501"
            } else {
                "ok"
            };
            cases.push((vec![format!("REVOKE {privilege} ON doc FROM act")], want));
        }
        for (changes, want) in cases {
            let changes: Vec<&str> = changes.iter().map(String::as_str).collect();
            let changes = changes.as_slice();
            let race = Race {
                label: "writer-recheck-bound",
                setup: &setup,
                before: &[],
                first: &[],
                path: Path::Autocommit,
                at: SyncPoint::WriteRequirementRecorded,
            };
            let (core, _g, s, calls) = race.start(changes);
            let rows = |core: &EngineCore| {
                let sql = "SELECT id, lang, n FROM doc ORDER BY id";
                let r = core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql);
                r.map(|r| format!("{r:?}")).ok()
            };
            let before = rows(&core);
            let got = match bound_write(&core, &s, entry) {
                Ok(()) => "ok".to_string(),
                Err(e) => e.wire_code().to_string(),
            };
            assert!(
                calls.load(Ordering::SeqCst) >= 1,
                "{entry:?}: no sync point"
            );
            let kept = want != "42501" || rows(&core) == before;
            if got != want || !kept {
                wrong.push(format!(
                    "{entry:?} / {changes:?}: {got}, want {want}, kept {kept}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong:\n{}", wrong.join("\n"));
}

/// `act` のセッションで `sql`（`COPY ... FROM STDIN`）を始め、`data` を渡して確定する。
fn copy_in<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
    t: &mut crate::sql::transaction::SessionTransaction<'e>,
    sql: &str,
    data: &str,
    before_commit: impl FnOnce(),
) -> String {
    let c = ctx("alice");
    let answer = (|| {
        let crate::core::CopyPlan::From(mut copy) = core.begin_copy_in_txn(&c, s, t, sql)? else {
            panic!("{sql}: not COPY FROM");
        };
        copy.feed(data.as_bytes())?;
        let batch = copy.finish()?;
        before_commit();
        core.commit_copy_in_txn_in_session(&c, s, t, batch)
    })();
    match answer {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 運用者が流した `SELECT` の結果。
fn op_rows(core: &EngineCore, sql: &str) -> String {
    match core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql) {
        Ok(crate::sql::SqlOutcome::Query(q)) => format!("{:?}", q.rows),
        other => panic!("{sql}: {:?}", other.map(|_| ())),
    }
}

/// `COPY ... FROM STDIN` の確定も、占有を待つ間の変更を見る。拒否なら、行・採番・占有を残さず、応答は同じ変更が文の前に
/// 確定していたときと同じ。別テナント・関係の無い表の変更では成功する。
#[test]
fn copy_from_is_checked_again_after_the_writer() {
    let mut setup = RACE_WORLD.to_vec();
    setup.extend([
        "CREATE TABLE cs (id BIGINT PRIMARY KEY, n BIGINT DEFAULT nextval('sq'))",
        "GRANT INSERT ON cs TO act",
    ]);
    let both = "COPY d (id, n) FROM STDIN";
    let one = "COPY d (id) FROM STDIN";
    let in_schema = "COPY sc.t (id) FROM STDIN";
    let numbered = "COPY cs (id) FROM STDIN";
    let narrowed: &[&str] = &[
        "REVOKE INSERT ON d FROM act",
        "GRANT INSERT (id) ON d TO act",
    ];
    let usage = "REVOKE USAGE ON SCHEMA sc FROM act";
    let cases: &[(&str, &[&str], &str)] = &[
        (both, &[], "ok"),
        (in_schema, &[], "ok"),
        (numbered, &[], "ok"),
        (both, &["REVOKE INSERT ON t FROM act"], "ok"),
        (both, &["REVOKE SELECT, UPDATE, DELETE ON d FROM act"], "ok"),
        (
            both,
            &[
                "bob: CREATE TABLE bt (id BIGINT PRIMARY KEY)",
                "bob: INSERT INTO d (id, n) VALUES (50, 50)",
            ],
            "ok",
        ),
        (both, &["REVOKE INSERT ON d FROM act"], "42501"),
        (both, narrowed, "42501"),
        (one, narrowed, "ok"),
        (in_schema, &[usage], "42501"),
        (in_schema, &["REVOKE INSERT ON sc.t FROM act"], "42501"),
        (numbered, &["REVOKE INSERT ON cs FROM act"], "42501"),
        (both, &["DROP VIEW dv", "DROP TABLE d"], "42P01"),
        (
            both,
            &[
                "DROP VIEW dv",
                "DROP TABLE d",
                "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
            ],
            "42501",
        ),
    ];
    // 一度も採番していない SEQUENCE の最初の値。
    let first_number = {
        let (core, _g) = new_core_with("writer-recheck-copy-first", None);
        world(&core);
        op_rows(&core, "SELECT nextval('sq')")
    };
    let mut wrong = Vec::new();
    for path in [Path::Autocommit, Path::Txn] {
        for (sql, changes, want) in cases {
            let race = |setup: &[&str], changes: &[&str]| {
                let race = Race {
                    label: "writer-recheck-copy",
                    setup,
                    before: &[],
                    first: &[],
                    path,
                    at: SyncPoint::WriteRequirementRecorded,
                };
                let (core, guard, mut s, calls) = race.start(changes);
                let mut t = core.new_session_transaction();
                for sql in ["BEGIN", "SAVEPOINT a"] {
                    if path == Path::Txn {
                        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql)
                            .expect("begin");
                    }
                }
                let data = if *sql == both { "9\t9\n" } else { "9\n" };
                let answer = copy_in(&core, &mut s, &mut t, sql, data, || ());
                let free = core.storage.begin_explicit_write_txn_nowait().is_ok();
                drop(t);
                drop(s);
                (answer, calls.load(Ordering::SeqCst) >= 1, free, core, guard)
            };
            let (during, reached, free, core, _g) = race(&setup, changes);
            assert!(reached, "{path:?} {sql} / {changes:?}: no sync point");
            let refused = *want != "ok";
            let mut early = setup.clone();
            early.extend(changes.iter().filter(|c| !c.starts_with("bob: ")));
            let (before, reached, ..) = race(&early, &[]);
            assert_eq!(reached, !refused, "{path:?} {sql} / {changes:?}: {before}");
            let mut kept = true;
            if refused {
                kept = free && op_rows(&core, "SELECT id FROM cs LIMIT 9") == "[]";
                kept &= op_rows(&core, "SELECT id FROM sc.t LIMIT 9") == "[]";
                if *want != "42P01" {
                    kept &= op_rows(&core, "SELECT id FROM d WHERE id = 9 LIMIT 9") == "[]";
                }
                kept &= op_rows(&core, "SELECT nextval('sq')") == first_number;
            }
            if during.split(':').next() != Some(*want)
                || during != before
                || during.contains('#')
                || !kept
            {
                wrong.push(format!(
                    "{path:?} {sql} / {changes:?}: during {during} | before {before} | kept {kept}, want {want}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// `COPY` の権限の読み取りは `40001` の判定に入らず、利用者の文の読み取りは入る。
#[test]
fn copy_recheck_neither_adds_nor_hides_a_serialization_failure() {
    let mut setup = RACE_WORLD.to_vec();
    setup.extend([
        "REVOKE INSERT ON d FROM act",
        "GRANT INSERT (id) ON d TO act",
    ]);
    let on_d: &[&str] = &["UPDATE d SET n = 7 WHERE id = 2"];
    let on_src: &[&str] = &["UPDATE src SET n = 7 WHERE id = 6"];
    for (first, changes, want) in [
        ("SELECT id FROM src", on_d, "ok"),
        ("SELECT id FROM d", on_d, "40001"),
        ("SELECT id FROM src", on_src, "40001"),
        ("SELECT id FROM d", on_src, "ok"),
    ] {
        let race = Race {
            label: "writer-recheck-copy-readset",
            setup: &setup,
            before: &[],
            first: &[],
            path: Path::Txn,
            at: SyncPoint::WriteRequirementRecorded,
        };
        let (core, _g, mut s, calls) = race.start(changes);
        let mut t = core.new_session_transaction();
        for sql in ["BEGIN", first] {
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let got = copy_in(
            &core,
            &mut s,
            &mut t,
            "COPY d (id) FROM STDIN",
            "9\n",
            || (),
        );
        assert!(calls.load(Ordering::SeqCst) >= 1, "{first}");
        assert_eq!(got.split(':').next(), Some(want), "{first} / {changes:?}");
    }
}

/// データの受信中に権限を失った `COPY` は、ほかの書き込みの最中でも、占有を待たずに `42501` になる。
#[test]
fn copy_revoked_while_receiving_is_refused_without_waiting() {
    for in_txn in [false, true] {
        let (core, _g) = new_core_with("writer-recheck-copy-busy", None);
        world(&core);
        let mut s = bound(2, false);
        let mut t = core.new_session_transaction();
        if in_txn {
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "BEGIN")
                .expect("begin");
        }
        let mut holder = bound(1, true);
        let mut held = core.new_session_transaction();
        let got = copy_in(
            &core,
            &mut s,
            &mut t,
            "COPY t (id, n) FROM STDIN",
            "9\t9\n",
            || {
                let revoke = "REVOKE INSERT ON t FROM act";
                core.execute_sql_in_session(&ctx("alice"), &mut holder, revoke)
                    .expect("revoke");
                for sql in ["BEGIN", "INSERT INTO par (id) VALUES (1)"] {
                    core.execute_sql_in_txn(&ctx("alice"), &mut holder, &mut held, sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
            },
        );
        assert_eq!(got.split(':').next(), Some("42501"), "in_txn={in_txn}");
    }
}

/// 同じ Tx の未確定の `GRANT` で書けるようになった表へは、どの経路でも書ける。`ROLLBACK TO` で付与を戻せば拒否に戻る。
/// 文を流すロール自身の権限が Tx の中で増えるよう、表に書けるロール `holder` への継承を足す（`SET ROLE` は使わない）。
#[test]
fn a_grant_in_the_same_transaction_is_honoured() {
    let own = [
        "CREATE ROLE holder",
        "CREATE ROLE adm",
        "CREATE TABLE ng (id BIGINT PRIMARY KEY)",
        "GRANT INSERT ON ng TO holder",
        "GRANT holder TO adm WITH ADMIN TRUE, INHERIT FALSE",
        "GRANT adm TO act",
    ];
    let c = ctx("alice");
    for path in [Path::Txn, Path::ExtendedTxn] {
        for (kind, sql) in [
            ("dml", "INSERT INTO ng (id) VALUES (9)"),
            ("copy", "COPY ng (id) FROM STDIN"),
        ] {
            let race = Race {
                label: "writer-recheck-own-grant",
                setup: &own,
                before: &[],
                first: &[],
                path,
                at: SyncPoint::WriterPrechecked,
            };
            let (core, _g, mut s, _) = race.start(&[]);
            let core = &*core;
            let mut t = core.new_session_transaction();
            let run = |s: &mut SessionState, t: &mut _, sql: &str| {
                core.execute_sql_in_txn(&c, s, t, sql)
                    .map(drop)
                    .map_err(|e| e.wire_code().to_string())
            };
            let write = |s: &mut SessionState, t: &mut _| -> String {
                if kind == "copy" {
                    let got = copy_in(core, s, t, sql, "9\n", || ());
                    return got.split(':').next().unwrap_or_default().to_string();
                }
                let got = if path == Path::Txn {
                    core.execute_sql_in_txn(&c, s, t, sql).map(drop)
                } else {
                    core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])
                        .and_then(|p| core.refresh_prepared_in_txn(s, t, &Arc::new(p)))
                        .and_then(|p| {
                            let parsed = core.bind_refreshed_in_txn(s, t, &p, &[])?;
                            core.execute_prepared_in_txn(&c, s, t, &p, &parsed)
                        })
                        .map(drop)
                };
                got.map_or_else(|e| e.wire_code().to_string(), |()| "ok".to_string())
            };
            for sql in ["BEGIN", "SAVEPOINT a"] {
                assert_eq!(run(&mut s, &mut t, sql), Ok(()), "{sql}");
            }
            assert_eq!(write(&mut s, &mut t), "42501", "{path:?} {kind}: no grant");
            assert_eq!(run(&mut s, &mut t, "ROLLBACK TO a"), Ok(()));
            assert_eq!(
                run(&mut s, &mut t, "GRANT holder TO act WITH INHERIT TRUE"),
                Ok(()),
                "{path:?} {kind}"
            );
            assert_eq!(write(&mut s, &mut t), "ok", "{path:?} {kind}: granted");
            assert_eq!(run(&mut s, &mut t, "ROLLBACK TO a"), Ok(()));
            assert_eq!(
                write(&mut s, &mut t),
                "42501",
                "{path:?} {kind}: rolled back"
            );
        }
    }
}

/// 占有を待つ間に現在ロール（`SET ROLE` 済み）が削除された文は、要求が `PUBLIC` の付与で満たされる形・占有の後の
/// 判定を持たない文でも固定文言の `42501`（Issue #4354）。削除しなければ成功する。
#[test]
fn a_current_role_dropped_while_waiting_for_the_writer_is_refused() {
    const SETUP: &[&str] = &[
        "CREATE ROLE sw",
        "GRANT sw TO act",
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
        "GRANT SELECT, INSERT, UPDATE, DELETE, TRUNCATE ON pt TO PUBLIC",
        "CREATE SEQUENCE ps",
        "GRANT USAGE, UPDATE ON SEQUENCE ps TO PUBLIC",
    ];
    const STATEMENTS: &[&str] = &[
        "INSERT INTO pt (id, n) VALUES (1, 1)",
        "UPDATE pt SET n = 2",
        "DELETE FROM pt",
        "TRUNCATE pt",
        "SELECT id FROM pt FOR UPDATE",
        "SELECT nextval('ps')",
        "LOCK TABLE pt IN ACCESS SHARE MODE",
    ];
    let mut failures = Vec::new();
    for path in [
        Path::Autocommit,
        Path::Txn,
        Path::Implicit,
        Path::Extended,
        Path::ExtendedTxn,
    ] {
        for sql in STATEMENTS {
            // `LOCK TABLE` は明示 Tx の簡易クエリで流す。
            if sql.starts_with("LOCK") && !matches!(path, Path::Txn) {
                continue;
            }
            let race = Race {
                label: "writer-recheck-dropped-role",
                setup: SETUP,
                before: &["SET ROLE sw"],
                first: &[],
                path,
                at: SyncPoint::WriterWaiting,
            };
            for (changes, want) in [(&[][..], "ok"), (&["DROP ROLE sw"][..], "42501")] {
                let (core, _g, mut s, calls) = race.start(changes);
                s.allow_ddl();
                let (answer, reached) = race.answer_on(&core, s, &calls, sql);
                if !reached || !answer.starts_with(want) || answer.contains("writer kept") {
                    failures.push(format!(
                        "{path:?} {sql} {changes:?}: reached={reached} {answer}"
                    ));
                }
            }
        }
    }
    // `COPY ... FROM STDIN` は確定の占有を待つ間に削除する。
    for in_txn in [false, true] {
        let race = Race {
            label: "writer-recheck-dropped-role-copy",
            setup: SETUP,
            before: &["SET ROLE sw"],
            first: &[],
            path: Path::Autocommit,
            at: SyncPoint::WriterWaiting,
        };
        for (changes, want) in [(&[][..], "ok"), (&["DROP ROLE sw"][..], "42501")] {
            let (core, _g, mut s, calls) = race.start(changes);
            let mut t = core.new_session_transaction();
            if in_txn {
                core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "BEGIN")
                    .expect("begin");
            }
            let sql = "COPY pt (id, n) FROM STDIN";
            let answer = copy_in(&core, &mut s, &mut t, sql, "9\t9\n", || {});
            let reached = calls.load(Ordering::SeqCst) >= 1;
            if !reached || !answer.starts_with(want) {
                failures.push(format!(
                    "COPY in_txn={in_txn} {changes:?}: reached={reached} {answer}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

const SWITCHED_SETUP: &[&str] = &[
    "CREATE ROLE sw",
    "GRANT sw TO act",
    "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO pt (id, n) VALUES (1, 1), (2, 2), (3, 3)",
    "GRANT SELECT, UPDATE, DELETE ON pt TO PUBLIC",
    "CREATE SEQUENCE ps",
    "GRANT USAGE, UPDATE ON SEQUENCE ps TO PUBLIC",
];

/// `at` 番目（0 始まり）に占有を待ち始めた時点で、別の接続が `sw` を削除するようにする。
fn drop_sw_at_wait(core: &Arc<EngineCore>, at: usize) -> Arc<AtomicUsize> {
    let seen = Arc::new(AtomicUsize::new(0));
    let (weak, count): (Weak<_>, _) = (Arc::downgrade(core), Arc::clone(&seen));
    core.storage.set_sync_hook(Some(Arc::new(move |p| {
        if p != SyncPoint::WriterWaiting || count.fetch_add(1, Ordering::SeqCst) != at {
            return;
        }
        let core = weak.upgrade().expect("core");
        std::thread::spawn(move || {
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), "DROP ROLE sw")
                .expect("drop role");
        })
        .join()
        .expect("join");
    })));
    seen
}

/// 採番つきの `COPY ... TO`（占有を持たない入口の 3 つ）も、占有を待つ間の削除を拒否する（Issue #4354）。
#[test]
fn a_current_role_dropped_while_a_numbering_copy_waits_is_refused() {
    const SQL: &str = "COPY (SELECT nextval('ps') FROM pt) TO STDOUT";
    let mut failures = Vec::new();
    for entry in ["begin_copy", "begin_copy_in_txn", "in BEGIN"] {
        for (dropped, want) in [(false, "ok"), (true, "42501")] {
            let (core, _g) = new_core_with("writer-recheck-dropped-copy-to", None);
            let core = Arc::new(core);
            world(&core);
            for sql in SWITCHED_SETUP {
                core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
            let mut s = bound(2, false);
            core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
                .expect("set role");
            let mut t = core.new_session_transaction();
            if entry == "in BEGIN" {
                core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "BEGIN")
                    .expect("begin");
            }
            // 削除しない回は、同期点に反応しない。
            let seen = drop_sw_at_wait(&core, if dropped { 0 } else { usize::MAX });
            let got = match entry {
                "begin_copy" => core.begin_copy(&ctx("alice"), &s, SQL).map(drop),
                _ => core
                    .begin_copy_in_txn(&ctx("alice"), &s, &mut t, SQL)
                    .map(drop),
            };
            let got = got.map_or_else(|e| format!("{}: {e}", e.wire_code()), |()| "ok".into());
            if seen.load(Ordering::SeqCst) == 0 || !got.starts_with(want) {
                failures.push(format!("{entry} dropped={dropped}: {got}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 分割実行は、最初のチャンクの前でも、チャンクの間でも、削除された現在ロールでは書き続けない（Issue #4354）。
#[test]
fn a_current_role_dropped_during_partitioned_dml_stops_the_job() {
    let statements = [
        (
            "UPDATE pt SET n = 9 WHERE id > 0 USING OPERATION_ID 'u1' PARTITIONED CHUNK 1",
            "SELECT count(*) FROM pt WHERE n = 9",
        ),
        (
            "DELETE FROM pt WHERE id > 0 USING OPERATION_ID 'd1' PARTITIONED CHUNK 1",
            "SELECT 3 - count(*) FROM pt",
        ),
    ];
    let mut failures = Vec::new();
    for (sql, changed) in statements {
        // `(削除する占有待ちの順番, 期待の応答, 適用される行数)`。
        for (at, want, rows) in [(usize::MAX, "ok", 3), (0, "42501", 0), (1, "VD001", 1)] {
            let (core, _g) = new_core_with("writer-recheck-dropped-chunk", None);
            let core = Arc::new(core);
            world(&core);
            for sql in SWITCHED_SETUP {
                core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
            let mut s = bound(2, false);
            core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
                .expect("set role");
            drop_sw_at_wait(&core, at);
            let got = core.execute_sql_in_session(&ctx("alice"), &mut s, sql);
            let got = got.map_or_else(|e| format!("{}: {e}", e.wire_code()), |_| "ok".into());
            core.storage.set_sync_hook(None);
            let applied = op_rows(&core, changed);
            if !got.starts_with(want) || !applied.contains(&format!("({rows})")) {
                failures.push(format!("{sql} at={at}: {got} applied={applied}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 区間へ現在ロールを渡さない 3 つの開始（複数文の暗黙 Tx の 2 入口と `Sync` 区間）は、占有を待つ間に削除されると、
/// 中の最初の文が何も書かずに `42501` になる（Issue #4354）。
#[test]
fn a_current_role_dropped_while_an_implicit_transaction_waits_is_refused() {
    const UPDATE: &str = "UPDATE pt SET n = 9 WHERE id > 0 USING OPERATION_ID 'u1'";
    let mut failures = Vec::new();
    for entry in ["implicit", "implicit_for", "sync_section"] {
        for sql in [UPDATE, "SELECT nextval('ps')"] {
            for (dropped, want) in [(false, "ok"), (true, "42501")] {
                let (core, _g) = new_core_with("writer-recheck-dropped-implicit", None);
                let core = Arc::new(core);
                world(&core);
                for sql in SWITCHED_SETUP {
                    core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                        .unwrap_or_else(|e| panic!("{sql}: {e}"));
                }
                let mut s = bound(2, false);
                core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
                    .expect("set role");
                let parsed = core.parse_sql(sql).expect("parse");
                let mut t = core.new_session_transaction();
                let seen = drop_sw_at_wait(&core, if dropped { 0 } else { usize::MAX });
                match entry {
                    "implicit" => core.begin_implicit_transaction(&mut t, &s),
                    "implicit_for" => core.begin_implicit_transaction_for(&mut t, &s, &[sql]),
                    _ => core
                        .begin_sync_section_transaction(&mut t, &s, &parsed)
                        .map(|started| assert!(started)),
                }
                .expect("begin");
                // 占有を待つのは、開始か最初の書き込みの文のどちらか。
                let got = core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql);
                core.storage.set_sync_hook(None);
                let got = got.map_or_else(|e| format!("{}: {e}", e.wire_code()), |_| "ok".into());
                if seen.load(Ordering::SeqCst) == 0 || !got.starts_with(want) {
                    failures.push(format!("{entry} {sql} dropped={dropped}: {got}"));
                }
                // 拒否された文の後に確定を試みても、行も採番も残らない。
                if dropped {
                    let _ = t.commit_implicit(&mut s);
                    let rows = op_rows(&core, "SELECT count(*) FROM pt WHERE n = 9");
                    let next = op_rows(&core, "SELECT nextval('ps')");
                    if !rows.contains("(0)") || !next.contains("(1)") {
                        failures.push(format!("{entry} {sql} left rows={rows} next={next}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// 区間へ現在ロールを渡さない 3 つの開始は、削除された後でも先頭の `RESET ROLE` で元のロールへ戻り、書ける
/// （渡さない理由。Issue #4354）。
#[test]
fn reset_role_leads_an_implicit_transaction_after_the_current_role_was_dropped() {
    const UPDATE: &str = "UPDATE pt SET n = 9 WHERE id > 0 USING OPERATION_ID 'u1'";
    for entry in ["implicit", "implicit_for", "sync_section"] {
        let (core, _g) = new_core_with("writer-recheck-reset-implicit", None);
        let core = Arc::new(core);
        world(&core);
        for sql in SWITCHED_SETUP {
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let mut s = bound(2, false);
        core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
            .expect("set role");
        let parsed = core.parse_sql(UPDATE).expect("parse");
        let mut t = core.new_session_transaction();
        drop_sw_at_wait(&core, 0);
        match entry {
            "implicit" => core.begin_implicit_transaction(&mut t, &s),
            "implicit_for" => {
                core.begin_implicit_transaction_for(&mut t, &s, &["RESET ROLE", UPDATE])
            }
            _ => core
                .begin_sync_section_transaction(&mut t, &s, &parsed)
                .map(|started| assert!(started)),
        }
        .unwrap_or_else(|e| panic!("{entry}: {e}"));
        core.storage.set_sync_hook(None);
        for sql in ["RESET ROLE", UPDATE] {
            core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, sql)
                .unwrap_or_else(|e| panic!("{entry} {sql}: {e}"));
        }
        t.commit_implicit(&mut s).expect("commit");
        let rows = op_rows(&core, "SELECT count(*) FROM pt WHERE n = 9");
        assert!(rows.contains("(3)"), "{entry}: {rows}");
    }
}

/// 分割実行の取り消しの後始末の占有を待つ間に現在ロールが削除されると、後始末は拒否され、ジョブは中断のまま残る
/// （応答は部分完了の `VD001`）。残った記録は権限のある側の `CANCEL` で片づく。権限の剥奪では後始末が通り、
/// 取り消し済み（`VD002`）になる（Issue #4354）。
#[test]
fn a_cancel_cleanup_after_a_dropped_role_leaves_a_cancellable_job() {
    const UPDATE: &str =
        "UPDATE pt SET n = 9 WHERE id > 0 USING OPERATION_ID 'u1' PARTITIONED CHUNK 1";
    const CANCEL: &str = "CANCEL PARTITIONED DML 'u1' ON pt";
    const SHOW: &str = "SHOW PARTITIONED DML 'u1' ON pt";
    let mut observed = Vec::new();
    for change in ["DROP ROLE sw", "REVOKE UPDATE ON pt FROM PUBLIC"] {
        let (core, _g) = new_core_with("writer-recheck-cancel-cleanup", None);
        let core = Arc::new(core);
        world(&core);
        for sql in SWITCHED_SETUP {
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let mut s = bound(2, false);
        core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
            .expect("set role");
        // 2 番目のチャンクの占有待ちで取り消しを要求し、その後始末の占有待ちで変更を確定させる。
        let (weak, count): (Weak<_>, _) = (Arc::downgrade(&core), AtomicUsize::new(0));
        core.storage.set_sync_hook(Some(Arc::new(move |p| {
            if p != SyncPoint::WriterWaiting {
                return;
            }
            let sql = match count.fetch_add(1, Ordering::SeqCst) {
                1 => CANCEL,
                2 => change,
                _ => return,
            };
            let core = weak.upgrade().expect("core");
            std::thread::spawn(move || {
                core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            })
            .join()
            .expect("join");
        })));
        let got = core.execute_sql_in_session(&ctx("alice"), &mut s, UPDATE);
        let got = got.map_or_else(|e| e.wire_code().to_string(), |_| "ok".into());
        core.storage.set_sync_hook(None);
        let left = op_rows(&core, SHOW);
        let cancelled = core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), CANCEL);
        cancelled.unwrap_or_else(|e| panic!("cancel: {e}"));
        let after = op_rows(&core, SHOW);
        let rows = op_rows(&core, "SELECT count(*) FROM pt WHERE n = 9");
        observed.push((got, left, after, rows));
    }
    let want = [("VD001", "interrupted"), ("VD002", "cancelled")];
    for ((got, left, after, rows), (code, status)) in observed.iter().zip(want) {
        assert_eq!(got, code, "{observed:?}");
        assert!(left.contains(status), "{observed:?}");
        assert!(after.contains("cancelled"), "{observed:?}");
        assert!(rows.contains("(1)"), "{observed:?}");
    }
    assert_eq!(observed.len(), want.len());
}

/// 中断のまま残ったジョブは、同じ文の再実行でも続きから完了する（取り消しの要求は記録に残らない）。
#[test]
fn a_job_left_by_a_refused_cancel_cleanup_resumes_when_run_again() {
    const UPDATE: &str =
        "UPDATE pt SET n = 9 WHERE id > 0 USING OPERATION_ID 'u1' PARTITIONED CHUNK 1";
    let (core, _g) = new_core_with("writer-recheck-cancel-resume", None);
    let core = Arc::new(core);
    world(&core);
    for sql in SWITCHED_SETUP {
        core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let mut s = bound(2, false);
    core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE sw")
        .expect("set role");
    let (weak, count): (Weak<_>, _) = (Arc::downgrade(&core), AtomicUsize::new(0));
    core.storage.set_sync_hook(Some(Arc::new(move |p| {
        if p != SyncPoint::WriterWaiting {
            return;
        }
        let sql = match count.fetch_add(1, Ordering::SeqCst) {
            1 => "CANCEL PARTITIONED DML 'u1' ON pt",
            2 => "DROP ROLE sw",
            _ => return,
        };
        let core = weak.upgrade().expect("core");
        std::thread::spawn(move || {
            core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        })
        .join()
        .expect("join");
    })));
    assert!(core
        .execute_sql_in_session(&ctx("alice"), &mut s, UPDATE)
        .is_err());
    core.storage.set_sync_hook(None);
    core.execute_sql_in_session(&ctx("alice"), &mut s, "RESET ROLE")
        .expect("reset role");
    core.execute_sql_in_session(&ctx("alice"), &mut s, UPDATE)
        .expect("run again");
    let rows = op_rows(&core, "SELECT count(*) FROM pt WHERE n = 9");
    assert!(rows.contains("(3)"), "{rows}");
}
