//! 読む表の `SELECT` を、文と経路ごとに確かめる（SQL-40・RLS-12 のポインタ）。
//! 設計は `docs/design/privilege-check-paths.md`「実行する構文木から集める対象」。
//!
//! 文の種類 × 経路の行列を、読める表・読めない表の 2 組で回す。
//! - 読めない表を読む文は、所有者で成功するものがすべて固定の `42501` になる
//! - 同じ形で読める表だけを使う文は、所有者と同じ応答になる（拒否を増やしすぎない）
//!
//! 名前は [`WORDS`]（`src/test_util/sql_words.rs`）の全部を使う。文は明示 Tx で流して取り消すので、セルは互いに独立している。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::LedgerMode;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db::{unique_db_path, CleanupGuard};

use crate::sql_words::quotable_words;
pub(super) use crate::sql_words::SQL_WORDS as WORDS;

const TENANT: &str = "tenant-a";
/// 読めないロール `reader`・所有者 `own`・列単位の付与だけを持つ `cols` の ID（作成順）。
pub(super) const READER: u64 = 1;
pub(super) const OWNER: u64 = 2;
/// 初期ロール。全部の表の権限を持つ。
pub(super) const BOOT: u64 = 5;
pub(super) const COLS: u64 = 3;

pub(super) fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(super) struct World {
    pub(super) core: EngineCore,
    _guard: CleanupGuard,
}

impl World {
    pub(super) fn new(label: &str) -> Self {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger);
        let w = Self {
            core,
            _guard: guard,
        };
        let mut op = SessionState::default();
        op.allow_ddl();
        assert!(op.bind_resolution_tenant(TENANT));
        for sql in ["CREATE ROLE reader", "CREATE ROLE own", "CREATE ROLE cols"] {
            w.core
                .execute_sql_in_session(&ctx(), &mut op, sql)
                .expect(sql);
        }
        for sql in [
            "CREATE TABLE mine (v BIGINT PRIMARY KEY)",
            "INSERT INTO mine (v) VALUES (1), (2)",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON mine TO reader",
            "GRANT SELECT, INSERT, UPDATE, DELETE ON mine TO cols",
            "CREATE TABLE sink (v BIGINT PRIMARY KEY)",
            "GRANT SELECT, INSERT ON sink TO reader",
            "CREATE TABLE closed (id BIGINT PRIMARY KEY, s TEXT, n BIGINT)",
            "INSERT INTO closed (id, s, n) VALUES (1, 'k', 5), (3, 'z', 6)",
            "CREATE TABLE open (id BIGINT PRIMARY KEY, s TEXT, n BIGINT)",
            "INSERT INTO open (id, s, n) VALUES (1, 'k', 5), (3, 'z', 6)",
            // 行ロック句の文は、部分クエリの中の表にも UPDATE を要求する（いまの契約）。
            "GRANT SELECT, UPDATE ON open TO reader",
        ] {
            w.owner(sql);
        }
        w
    }

    pub(super) fn session(&self, role: u64) -> SessionState {
        let mut s = SessionState::default();
        s.bind_role_ids(role, role);
        assert!(s.bind_resolution_tenant(TENANT));
        if role == OWNER {
            s.allow_ddl();
        }
        if role == BOOT {
            s.grant_bootstrap_all_privileges();
        }
        self.core
            .load_session_udfs(&ctx(), &mut s)
            .expect("load functions");
        s
    }

    pub(super) fn owner(&self, sql: &str) {
        self.core
            .execute_sql_in_session(&ctx(), &mut self.session(OWNER), sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    /// `role` で自動コミットの 1 文を実行する。
    pub(super) fn run(&self, role: u64, sql: &str) -> String {
        show(
            self.core
                .execute_sql_in_session(&ctx(), &mut self.session(role), sql),
        )
    }

    /// `role` で `sqls` を明示 Tx の中で順に流し、取り消す。最初の失敗か、最後の文の応答を返す。
    pub(super) fn run_tx(&self, role: u64, route: Route, sqls: &[String]) -> String {
        let mut s = self.session(role);
        let mut t = self.core.new_session_transaction();
        self.core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "BEGIN")
            .expect("BEGIN");
        let mut last = String::new();
        for sql in sqls {
            last = show(match route {
                Route::Simple => self.core.execute_sql_in_txn(&ctx(), &mut s, &mut t, sql),
                Route::Extended => prepared(&self.core, &mut s, &mut t, sql),
            });
            if !last.starts_with("ok") {
                break;
            }
        }
        let _ = self
            .core
            .execute_sql_in_txn(&ctx(), &mut s, &mut t, "ROLLBACK");
        last
    }

    /// `COPY (<問い合わせ>) TO STDOUT` の開始の応答。
    pub(super) fn copy(&self, role: u64, query: &str) -> String {
        match self.core.begin_copy(
            &ctx(),
            &self.session(role),
            &format!("COPY ({query}) TO STDOUT"),
        ) {
            Ok(_) => "ok".to_string(),
            Err(e) => code(&e),
        }
    }
}

/// 拡張クエリの Parse・Bind・Describe・Execute と同じ順の呼び出し。
pub(super) fn prepared<'e>(
    core: &'e EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'e>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let p = Arc::new(core.parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])?);
    let r = core.refresh_prepared_in_txn(s, t, &p)?;
    let b = core.bind_refreshed_in_txn(s, t, &r, &[])?;
    core.describe_parsed_in_txn(s, t, &b)?;
    core.recheck_prepared_read_privileges_in_txn(s, t, &r, &b)?;
    core.execute_prepared_in_txn(&ctx(), s, t, &r, &b)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Route {
    Simple,
    Extended,
}

pub(super) fn code(e: &SqlSurfaceError) -> String {
    e.wire_code().to_string()
}

/// 応答の比べる部分（成功なら行の値まで、失敗なら SQLSTATE）。
pub(super) fn show(r: Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => {
            let rows: Vec<String> = q.rows.iter().map(|r| format!("{:?}", r.cells)).collect();
            format!("ok {rows:?}")
        }
        Ok(o) => format!(
            "ok {}",
            format!("{o:?}").chars().take(60).collect::<String>()
        ),
        Err(e) => code(&e),
    }
}

/// 表 `t` を読む 1 列の問い合わせ。語 `w` を別名・式の別名・表の別名の位置に置く。
fn bodies(w: &str, t: &str) -> Vec<(&'static str, String)> {
    vec![
        ("column alias", format!("SELECT id AS \"{w}\" FROM {t}")),
        ("bare column alias", format!("SELECT id AS {w} FROM {t}")),
        (
            "implicit column alias",
            format!("SELECT id \"{w}\" FROM {t}"),
        ),
        (
            "expression alias",
            format!("SELECT id + 1 AS \"{w}\" FROM {t}"),
        ),
        (
            "aggregate alias",
            format!("SELECT max(id) AS \"{w}\" FROM {t}"),
        ),
        (
            "table alias",
            format!("SELECT \"{w}\".id FROM {t} AS \"{w}\""),
        ),
    ]
}

/// 問い合わせ `i` を部分に含む文。
pub(super) fn statements(i: &str) -> Vec<(&'static str, Vec<String>)> {
    let one = |s: String| vec![s];
    vec![
        ("direct", one(i.to_string())),
        ("scalar", one(format!("SELECT v, ({i} LIMIT 1) FROM mine"))),
        ("in", one(format!("SELECT v FROM mine WHERE v IN ({i})"))),
        (
            "not in",
            one(format!("SELECT v FROM mine WHERE v NOT IN ({i})")),
        ),
        (
            "comparison",
            one(format!("SELECT v FROM mine WHERE v = ({i} LIMIT 1)")),
        ),
        (
            "any",
            one(format!("SELECT v FROM mine WHERE v = ANY ({i})")),
        ),
        (
            "exists",
            one(format!("SELECT v FROM mine WHERE EXISTS ({i})")),
        ),
        (
            "nested",
            one(format!(
                "SELECT v FROM mine WHERE v IN (SELECT v FROM mine WHERE v IN ({i}))"
            )),
        ),
        (
            "filter",
            one(format!(
                "SELECT count(*) FILTER (WHERE v IN ({i})) FROM mine"
            )),
        ),
        (
            "for update",
            one(format!("SELECT v FROM mine WHERE v IN ({i}) FOR UPDATE")),
        ),
        ("derived", one(format!("SELECT count(*) FROM ({i}) d"))),
        ("derived rows", one(format!("SELECT * FROM ({i}) d"))),
        ("cte rows", one(format!("WITH c AS ({i}) SELECT * FROM c"))),
        (
            "cte",
            one(format!("WITH c AS ({i}) SELECT count(*) FROM c")),
        ),
        (
            "set operation",
            one(format!("SELECT v FROM mine UNION ALL {i}")),
        ),
        (
            "cursor",
            vec![
                format!("DECLARE k CURSOR FOR {i}"),
                "FETCH ALL FROM k".into(),
            ],
        ),
        (
            "cursor with hold",
            vec![
                format!("DECLARE k CURSOR WITH HOLD FOR {i}"),
                "FETCH ALL FROM k".into(),
            ],
        ),
        (
            "update",
            one(format!("UPDATE mine SET v = v WHERE v IN ({i})")),
        ),
        ("delete", one(format!("DELETE FROM mine WHERE v IN ({i})"))),
        ("insert select", one(format!("INSERT INTO sink (v) {i}"))),
        (
            "data-modifying cte",
            one(format!(
                "WITH d AS (DELETE FROM mine WHERE v IN ({i}) RETURNING v) SELECT v FROM d"
            )),
        ),
        (
            "merge",
            one(format!(
                "MERGE INTO mine USING ({i}) AS src ON mine.v = 77 WHEN MATCHED THEN DELETE"
            )),
        ),
        (
            "explain",
            one(format!("EXPLAIN SELECT v FROM mine WHERE v IN ({i})")),
        ),
        (
            "do perform",
            one(format!(
                "DO $q$ BEGIN PERFORM v FROM mine WHERE v IN ({i}); END $q$"
            )),
        ),
        (
            "do execute",
            one(format!(
                "DO $q$ BEGIN EXECUTE 'SELECT v FROM mine WHERE v IN ({i})'; END $q$"
            )),
        ),
        (
            "do cursor",
            one(format!(
                "DO $q$ DECLARE r RECORD; BEGIN FOR r IN {i} LOOP NULL; END LOOP; END $q$"
            )),
        ),
    ]
}

/// 所有者で成功する文は、読めない表を使えば `42501`、読める表だけなら所有者と同じ応答になる。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn statements_check_every_table_they_read() {
    let w = World::new("sql40-target-matrix");
    // (文, 経路) ごとの、所有者で成功した語の数。
    let mut covered: BTreeMap<(&'static str, Route), usize> = BTreeMap::new();
    let mut bad: Vec<String> = Vec::new();
    for word in WORDS {
        for ((place, closed), (_, open)) in
            bodies(word, "closed").into_iter().zip(bodies(word, "open"))
        {
            for ((name, denied), (_, allowed)) in
                statements(&closed).into_iter().zip(statements(&open))
            {
                for route in [Route::Simple, Route::Extended] {
                    if w.run_tx(OWNER, route, &denied).starts_with("ok") {
                        *covered.entry((name, route)).or_default() += 1;
                        let got = w.run_tx(READER, route, &denied);
                        if got != "42501" {
                            bad.push(format!("closed {word}/{place}/{name}/{route:?}: {got}"));
                        }
                    } else if w.run_tx(READER, route, &denied).starts_with("ok") {
                        bad.push(format!(
                            "closed {word}/{place}/{name}/{route:?}: only reader"
                        ));
                    }
                    let want = w.run_tx(OWNER, route, &allowed);
                    let got = w.run_tx(READER, route, &allowed);
                    if want.starts_with("ok") && got != want {
                        bad.push(format!("open {word}/{place}/{name}/{route:?}: {got}"));
                    }
                }
            }
            if w.copy(OWNER, &closed) == "ok" {
                *covered.entry(("copy", Route::Simple)).or_default() += 1;
                let got = w.copy(READER, &closed);
                if got != "42501" {
                    bad.push(format!("closed {word}/{place}/copy: {got}"));
                }
            }
            if w.copy(OWNER, &open) == "ok" && w.copy(READER, &open) != "ok" {
                bad.push(format!("open {word}/{place}/copy"));
            }
            // `COPY` の問い合わせは部分クエリを受け付けない。
            let nested = format!("SELECT v FROM mine WHERE v IN ({closed})");
            if w.copy(READER, &nested) == "ok" {
                bad.push(format!("closed {word}/{place}/copy with a subquery"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} cells: {:#?}",
        bad.len(),
        &bad[..bad.len().min(60)]
    );
    // 空振りの防止: どの文も、ほとんどの語（その位置に書けない語を除く）で成功している。
    let least = WORDS.len() * 9 / 10;
    let ran = |name, route| covered.get(&(name, route)).copied().unwrap_or(0);
    let names: BTreeSet<&str> = statements("SELECT 1").iter().map(|(n, _)| *n).collect();
    for name in names.iter().copied().chain(["copy"]) {
        let n = ran(name, Route::Simple);
        assert!(n >= least, "{name}: only {n} cells ran: {covered:?}");
    }
    // 拡張クエリは、部分クエリを含む `SELECT` を束縛で受け付けない（`docs/design/implementation-status.md`）。
    for name in [
        "direct", "update", "delete", "derived", "cte", "cursor", "merge",
    ] {
        let n = ran(name, Route::Extended);
        assert!(
            n >= least,
            "{name}: only {n} extended cells ran: {covered:?}"
        );
    }
}

/// 引用した名前の表と列でも、判定は同じ。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn statements_check_tables_with_quoted_names() {
    let w = World::new("sql40-target-names");
    let (mut ran, mut locks) = (0, 0);
    let mut bad: Vec<String> = Vec::new();
    for word in WORDS {
        // 引用しても名前に使えない語は飛ばす。下で件数を確かめる。
        let create = format!("CREATE TABLE \"{word}\" (\"{word}\" BIGINT PRIMARY KEY)");
        if !w.run(OWNER, &create).starts_with("ok") {
            continue;
        }
        w.owner(&format!(
            "INSERT INTO \"{word}\" (\"{word}\") VALUES (1), (3)"
        ));
        let body = format!("SELECT \"{word}\" FROM \"{word}\"");
        let all = statements(&body);
        for (name, sqls) in &all {
            if w.run_tx(OWNER, Route::Simple, sqls).starts_with("ok") {
                ran += 1;
                let got = w.run_tx(READER, Route::Simple, sqls);
                if got != "42501" {
                    bad.push(format!("closed {word}/{name}: {got}"));
                }
            }
        }
        let lock = vec![format!("LOCK TABLE \"{word}\" IN ACCESS SHARE MODE")];
        let locked = w.run_tx(OWNER, Route::Simple, &lock).starts_with("ok");
        if locked && w.run_tx(READER, Route::Simple, &lock) != "42501" {
            bad.push(format!("closed {word}/lock"));
        }
        w.owner(&format!("GRANT SELECT, UPDATE ON \"{word}\" TO reader"));
        if locked && !w.run_tx(READER, Route::Simple, &lock).starts_with("ok") {
            bad.push(format!("open {word}/lock"));
        }
        locks += usize::from(locked);
        for (name, sqls) in &all {
            let want = w.run_tx(OWNER, Route::Simple, sqls);
            let got = w.run_tx(READER, Route::Simple, sqls);
            if want.starts_with("ok") && got != want {
                bad.push(format!("open {word}/{name}: {got}"));
            }
        }
    }
    assert!(bad.is_empty(), "{} cells: {bad:#?}", bad.len());
    assert!(ran >= WORDS.len() * 15, "only {ran} cells ran");
    assert!(locks >= WORDS.len() * 8 / 10, "only {locks} locks ran");
}

/// `LOCK` でビューを占有するとき、本文の表はビューの所有者の権限で判定する。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn locked_view_bodies_are_checked_as_the_view_owner() {
    let w = World::new("sql40-target-lock-views");
    w.owner("GRANT SELECT ON open TO cols");
    let mut creator = w.session(COLS);
    creator.allow_ddl();
    let mut as_cols = |sql: &str| show(w.core.execute_sql_in_session(&ctx(), &mut creator, sql));
    let mut ran = 0;
    let mut bad: Vec<String> = Vec::new();
    // `cols` は `open` の `SELECT` を持ち、`closed` の `SELECT` を途中で失う。
    w.owner("GRANT SELECT ON closed TO cols");
    let mut views = Vec::new();
    for word in WORDS {
        for ((place, closed), (_, open)) in
            bodies(word, "closed").into_iter().zip(bodies(word, "open"))
        {
            let (c, o) = (format!("vc{}", views.len()), format!("vo{}", views.len()));
            let made = [(&c, &closed), (&o, &open)].iter().all(|(v, body)| {
                as_cols(&format!("CREATE VIEW {v} AS {body} LIMIT 5")).starts_with("ok")
                    && as_cols(&format!("GRANT SELECT ON {v} TO reader")).starts_with("ok")
            });
            if made {
                views.push((format!("{word}/{place}"), c, o));
            }
        }
    }
    let lock = |view: &str| {
        let sql = vec![format!("LOCK TABLE {view} IN ACCESS SHARE MODE")];
        w.run_tx(READER, Route::Simple, &sql)
    };
    for step in ["granted", "revoked"] {
        for (at, c, o) in &views {
            let want_closed = if step == "granted" { "ok" } else { "42501" };
            ran += 1;
            for (view, want) in [(c, want_closed), (o, "ok")] {
                let got = lock(view);
                if !got.starts_with(want) {
                    bad.push(format!("{step} {at} {view}: {got}"));
                }
            }
        }
        if step == "granted" {
            w.owner("REVOKE SELECT ON closed FROM cols");
        }
    }
    assert!(bad.is_empty(), "{} cells: {bad:#?}", bad.len());
    assert!(ran >= WORDS.len() * 4, "only {ran} cells ran");
}

/// 関数・トリガー・`DO` の本体は、定義した人ではなく実行した人の権限で判定する。
// intentional: docs/design/plpgsql-subset.md
#[test]
fn routine_bodies_are_checked_with_the_privileges_of_the_caller() {
    let w = World::new("sql40-target-routines");
    for sql in [
        "CREATE SCHEMA s",
        "GRANT USAGE ON SCHEMA s TO reader",
        "CREATE TABLE s.ev (id BIGINT PRIMARY KEY)",
        "GRANT SELECT, INSERT ON s.ev TO reader",
    ] {
        w.owner(sql);
    }
    let mut refused = BTreeSet::new();
    for (t, want) in [("closed", "42501"), ("open", "ok")] {
        for word in quotable_words() {
            let body = format!("SELECT v FROM mine WHERE v IN (SELECT id AS \"{word}\" FROM {t})");
            for (kind, def) in [
                (
                    "perform",
                    format!(
                        "LANGUAGE plpgsql AS $q$ BEGIN PERFORM {}; RETURN 1; END $q$",
                        &body[7..]
                    ),
                ),
                (
                    "execute",
                    format!("LANGUAGE plpgsql AS $q$ BEGIN EXECUTE '{body}'; RETURN 1; END $q$"),
                ),
                ("sql", format!("LANGUAGE sql AS $q$ {body} $q$")),
            ] {
                let f = format!("f_{kind}");
                let create = format!("CREATE FUNCTION s.{f}() RETURNS BIGINT {def}");
                let created = w.run(OWNER, &create);
                if created == "0A000" {
                    refused.insert((word, kind));
                    continue;
                }
                assert!(created.starts_with("ok"), "{create}: {created}");
                w.owner(&format!("GRANT EXECUTE ON FUNCTION s.{f}() TO reader"));
                let sql = format!("SELECT s.{f}()");
                assert!(
                    w.run(OWNER, &sql).starts_with("ok"),
                    "{sql}: {}",
                    w.run(OWNER, &sql)
                );
                assert!(
                    w.run(READER, &sql).starts_with(want),
                    "{sql}: {}",
                    w.run(READER, &sql)
                );
                w.owner(&format!("DROP FUNCTION s.{f}()"));
            }
            if refused.contains(&(word, "perform")) {
                continue;
            }
            w.owner(&format!(
                "CREATE FUNCTION s.tf() RETURNS trigger LANGUAGE plpgsql AS $q$ BEGIN PERFORM {}; RETURN NEW; END $q$",
                &body[7..]
            ));
            w.owner("CREATE TRIGGER tg BEFORE INSERT ON s.ev FOR EACH ROW EXECUTE FUNCTION s.tf()");
            let ins = vec!["INSERT INTO s.ev (id) VALUES (1)".to_string()];
            assert!(w.run_tx(OWNER, Route::Simple, &ins).starts_with("ok"));
            let got = w.run_tx(READER, Route::Simple, &ins);
            assert!(got.starts_with(want), "trigger {t}/{word}: {got}");
            w.owner("DROP TRIGGER tg ON s.ev");
            w.owner("DROP FUNCTION s.tf()");
        }
    }
    // 本体に直接書いた文は、この別名を変数・引数の解決の段で受け付けない（`EXECUTE` は受け付ける）。
    assert_eq!(
        refused,
        BTreeSet::from([("window", "perform"), ("window", "sql")])
    );
}

/// 列単位の付与だけのロール: 許可された列だけを読む部分クエリは通り、許可の無い列を読む形は `42501`。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn column_grants_apply_to_the_tables_inside_subqueries_and_cursors() {
    let w = World::new("sql40-target-columns");
    w.owner("GRANT SELECT (n) ON closed TO cols");
    // 部分クエリの中と外で同じ表だけを読む文は、名指しした列で判定する。
    for ok in [
        "SELECT n FROM closed WHERE n = 5",
        "SELECT n FROM closed WHERE n IN (SELECT n FROM closed)",
        "SELECT count(*) FROM closed WHERE EXISTS (SELECT n FROM closed WHERE n = 5)",
    ] {
        let got = w.run(COLS, ok);
        assert_eq!(got, w.run(OWNER, ok), "{ok}");
        assert!(got.starts_with("ok"), "{ok}: {got}");
    }
    let mut ran = 0;
    for word in quotable_words() {
        let ok = format!("SELECT n FROM closed WHERE n IN (SELECT n AS \"{word}\" FROM closed)");
        assert!(w.run(COLS, &ok).starts_with("ok"), "{ok}");
        // `COPY` の問い合わせは名指しした列で、`DECLARE` は表の全列で判定する。
        let ok = format!("SELECT n AS \"{word}\" FROM closed WHERE n = 5");
        assert_eq!(w.copy(COLS, &ok), "ok", "{ok}");
        let cursor = vec![
            format!("DECLARE k CURSOR FOR {ok}"),
            "FETCH ALL FROM k".into(),
        ];
        assert!(w.run_tx(OWNER, Route::Simple, &cursor).starts_with("ok"));
        assert_eq!(w.run_tx(COLS, Route::Simple, &cursor), "42501", "{ok}");
        for body in [
            format!("SELECT s AS \"{word}\" FROM closed"),
            format!("SELECT n AS \"{word}\" FROM closed WHERE s = 'k'"),
            format!("SELECT n AS \"{word}\" FROM closed ORDER BY s LIMIT 5"),
            format!("SELECT closed.s AS \"{word}\" FROM closed"),
        ] {
            for sql in [
                format!("SELECT n FROM closed WHERE EXISTS ({body})"),
                format!("SELECT count(*) FROM closed WHERE EXISTS ({body})"),
                format!("SELECT v FROM mine WHERE EXISTS ({body})"),
                format!("UPDATE mine SET v = v WHERE EXISTS ({body})"),
                format!("DELETE FROM mine WHERE EXISTS ({body})"),
            ] {
                let sql = vec![sql];
                // 受け付けない組み合わせ（型・順序）は数えない。下で件数を確かめる。
                if w.run_tx(OWNER, Route::Simple, &sql).starts_with("ok") {
                    ran += 1;
                    assert_eq!(w.run_tx(COLS, Route::Simple, &sql), "42501", "{sql:?}");
                }
            }
            let cur = vec![
                format!("DECLARE k CURSOR FOR {body}"),
                "FETCH ALL FROM k".into(),
            ];
            assert!(
                w.run_tx(OWNER, Route::Simple, &cur).starts_with("ok"),
                "{cur:?}"
            );
            assert_eq!(w.run_tx(COLS, Route::Simple, &cur), "42501", "{cur:?}");
            assert_eq!(w.copy(OWNER, &body), "ok", "{body}");
            assert_eq!(w.copy(COLS, &body), "42501", "{body}");
        }
        // 行全体・行数だけの参照。`FROM` の別名に書けない語は、同じ形を素の別名で確かめる。
        let alias = if w.run(OWNER, &format!("SELECT * FROM closed AS \"{word}\"")) == "42601" {
            "plain"
        } else {
            word
        };
        for sql in [
            format!("SELECT v FROM mine WHERE EXISTS (SELECT * FROM closed AS \"{alias}\")"),
            format!("SELECT v FROM mine WHERE v < (SELECT count(*) AS \"{word}\" FROM closed)"),
        ] {
            assert!(w.run(OWNER, &sql).starts_with("ok"), "{sql}");
            assert_eq!(w.run(READER, &sql), "42501", "{sql}");
            assert_eq!(w.run(COLS, &sql), "42501", "{sql}");
        }
    }
    assert!(ran >= 20, "only {ran} statements ran");
}

/// PostgreSQL との差（安全側）: 列単位の付与だけのロールでは、許可の無い列と同じ名前の別名も、その列の要求に数える。2 つ以上の表を
/// 読む文は、読む列によらず全列を要求する。PostgreSQL は、どちらの文も受け付ける。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn column_grants_are_judged_more_strictly_than_postgresql() {
    let w = World::new("sql40-target-alias");
    w.owner("GRANT SELECT (n) ON closed TO cols");
    let check = |sql: String, want: &str| {
        assert!(w.run(OWNER, &sql).starts_with("ok"), "{sql}");
        let got = w.run(COLS, &sql);
        assert!(got.starts_with(want), "{sql}: {got}");
    };
    for (alias, want) in [("m", "ok"), ("n", "ok"), ("s", "42501"), ("\"s\"", "42501")] {
        let body = format!("SELECT n AS {alias} FROM closed");
        check(body.clone(), want);
        check(format!("SELECT n FROM closed WHERE n IN ({body})"), want);
        check(
            format!("SELECT v FROM mine WHERE v NOT IN ({body})"),
            "42501",
        );
    }
}

/// `IS DISTINCT FROM` の左が構文語と同じ綴りの引用付きの列でも、普通の名前の列と同じ応答になる（右側と同じ名前の、読めない表が
/// あっても通る）。
///
/// 選択リストの中の比較は、下の形ではどれも受け付けない。受け付けるように変えると、`sql::relation_name` の `may_open_operand` が
/// 選ぶ語の列だけ、右側を表の名前と読む（検査が増える側）ので、そのとき PostgreSQL との差を見直す。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn comparisons_do_not_name_relations() {
    let w = World::new("sql40-target-distinct-from");
    w.owner("CREATE TABLE other (id BIGINT PRIMARY KEY)");
    // 応答の一覧（文, 選択リストの比較か, 応答）。文の中の列と表の名前は、語によらない形にそろえる。
    let results = |word: &str| -> Vec<(String, bool, String)> {
        let t = format!("c_{word}");
        for sql in [
            format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, \"{word}\" BIGINT, other BIGINT)"),
            format!("INSERT INTO {t} (id, \"{word}\", other) VALUES (1, 1, 1), (2, 1, 2)"),
            format!("GRANT SELECT, UPDATE, DELETE ON {t} TO reader"),
        ] {
            w.owner(&sql);
        }
        let mut out = Vec::new();
        for right in ["other".to_string(), format!("{t}.other")] {
            let cmp = format!("\"{word}\" IS DISTINCT FROM {right}");
            let case = format!("CASE WHEN {cmp} THEN 1 ELSE 0 END");
            let join = format!("{t} JOIN mine ON {t}.id = mine.v");
            for (in_list, inner) in [
                (false, format!("SELECT id FROM {t} WHERE {cmp}")),
                (
                    false,
                    format!("SELECT count(*) FILTER (WHERE {cmp}) AS d FROM {t}"),
                ),
                (false, format!("SELECT {t}.id FROM {join} WHERE {cmp}")),
                (false, format!("SELECT 1 AS d WHERE {cmp}")),
                (true, format!("SELECT {cmp} AS d FROM {t}")),
                (true, format!("SELECT {case} AS d FROM {t}")),
                (true, format!("SELECT {case} AS d FROM {join}")),
                (true, format!("SELECT max({case}) AS d FROM {t}")),
                (true, format!("SELECT sum({case}) OVER () AS d FROM {t}")),
            ] {
                let mut all = statements(&inner);
                all.push((
                    "create table as",
                    vec![format!("CREATE TABLE made AS {inner}")],
                ));
                all.push(("create view", vec![format!("CREATE VIEW made AS {inner}")]));
                for (name, sqls) in all {
                    for route in [Route::Simple, Route::Extended] {
                        for role in [OWNER, READER] {
                            let got = w.run_tx(role, route, &sqls);
                            let label = inner.replace(&t, "t").replace(word, "col");
                            out.push((format!("{name} {route:?} {role}: {label}"), in_list, got));
                        }
                    }
                }
            }
        }
        out
    };
    let plain = results("plain");
    let ok = |r: &str| r.starts_with("ok");
    assert!(plain.iter().filter(|(_, _, r)| ok(r)).count() >= 100);
    for (label, in_list, got) in &plain {
        assert!(!(*in_list && ok(got)), "{label}: {got}");
    }
    for word in ["all", "collate", "ilike", "or", "to"] {
        for ((label, _, want), (_, _, got)) in plain.iter().zip(results(word)) {
            assert_eq!(ok(want), ok(&got), "{word}: {label}: {want} / {got}");
            assert!(!ok(want) || *want == got, "{word}: {label}: {want} / {got}");
        }
    }
}

/// `AS` の無い別名は、どの文でも構文の段で `42601` になる。
///
/// 受け付けるように変えるときは、表参照の位置の判定（`sql::relation_name` の `may_open_operand` の説明）を先に見直す。引用なしで
/// 列名にできる語（`ESCAPE`・`OVER`・`ZONE`）や `OPERATOR(...)` の直後に列と別名 `"distinct"` が続く形を、比較演算子と
/// 区別する方法がいまは無い。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn select_list_aliases_without_as_are_rejected() {
    let w = World::new("sql40-target-bare-alias");
    w.owner("CREATE TABLE words (id BIGINT PRIMARY KEY, \"is\" BIGINT, zone BIGINT)");
    w.owner("INSERT INTO words (id, \"is\", zone) VALUES (1, 1, 1)");
    for head in [
        "SELECT",
        "SELECT DISTINCT",
        "SELECT ALL",
        "SELECT DISTINCT ON (id)",
        "SELECT id +",
        "SELECT zone,",
    ] {
        for alias in ["alias", "\"alias\"", "\"distinct\""] {
            let inner = format!("{head} \"is\" {alias} FROM words");
            for (name, sqls) in statements(&inner) {
                for route in [Route::Simple, Route::Extended] {
                    let got = w.run_tx(OWNER, route, &sqls);
                    assert_eq!(got, "42601", "{name} {route:?}: {sqls:?}");
                }
            }
        }
    }
    // 対照: `AS` を付けると受け付ける。
    for alias in ["alias", "\"alias\"", "\"distinct\""] {
        let ok = format!("SELECT DISTINCT \"is\" AS {alias} FROM words");
        assert!(w.run(OWNER, &ok).starts_with("ok"), "{ok}");
    }
}

/// ビューの本文の表は利用者に要求しない。その扱いは本文の中だけで、同じ文・同じセッションのほかの問い合わせへ
/// 広がらない（エラー・早い終わり・入れ子のビュー・関数の呼び出し・途中までの FETCH のあとも同じ）。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn view_bodies_keep_their_own_rights_only_inside_the_body() {
    let w = World::new("sql40-target-views");
    // 保存できるビューの本文の形（内側は素の列と `LIMIT`）。
    let stored = "SELECT id FROM closed LIMIT 5";
    for sql in [
        "CREATE SCHEMA s".to_string(),
        "GRANT USAGE ON SCHEMA s TO reader".to_string(),
        format!("CREATE VIEW vb AS SELECT v FROM mine WHERE v IN ({stored}) LIMIT 5"),
        "CREATE VIEW vc AS SELECT id FROM closed".to_string(),
        "GRANT SELECT ON vc TO reader".to_string(),
        "CREATE VIEW vn AS SELECT v FROM vb LIMIT 5".to_string(),
        format!("CREATE VIEW va AS SELECT count(*) AS c FROM mine WHERE v IN ({stored})"),
        // 本文の実行がエラーで終わるビュー（1 行を返すはずの部分クエリが 2 行を返す）。
        "CREATE VIEW verr AS SELECT v FROM mine WHERE v = (SELECT id FROM closed LIMIT 5) LIMIT 5"
            .to_string(),
        "GRANT SELECT ON vb TO reader".to_string(),
        "GRANT SELECT ON vn TO reader".to_string(),
        "GRANT SELECT ON va TO reader".to_string(),
        "GRANT SELECT ON verr TO reader".to_string(),
    ] {
        w.owner(&sql);
    }
    for word in quotable_words() {
        let inner = format!("SELECT id AS \"{word}\" FROM closed");
        w.owner(&format!(
            "CREATE FUNCTION s.f() RETURNS BIGINT LANGUAGE plpgsql AS $q$ BEGIN EXECUTE 'SELECT v FROM mine WHERE v IN ({inner})'; RETURN 1; END $q$"
        ));
        w.owner("GRANT EXECUTE ON FUNCTION s.f() TO reader");
        check_view_bodies(&w, &inner);
        w.owner("DROP FUNCTION s.f()");
    }
}

/// 上の試験の 1 語ぶん。`inner` は、利用者が読めない表を読む問い合わせ。
fn check_view_bodies(w: &World, inner: &str) {
    let denied = format!("SELECT v FROM mine WHERE v IN ({inner})");
    let mut s = w.session(READER);
    let mut go = |sql: &str| show(w.core.execute_sql_in_session(&ctx(), &mut s, sql));
    for view in ["vb", "vn", "va", "verr"] {
        let sql = format!("SELECT * FROM {view}");
        let got = go(&sql);
        assert_eq!(got, w.run(OWNER, &sql), "{sql}");
        assert_eq!(got.starts_with("ok"), view != "verr", "{sql}: {got}");
        // 直後の文も、同じ文の中の別の問い合わせも、利用者の権限で判定する。
        assert_eq!(go(&denied), "42501", "after {view}");
        assert_eq!(go("SELECT s.f()"), "42501", "after {view}");
    }
    let mut ran = 0;
    for mixed in [
        format!("SELECT id FROM vc UNION ALL {inner}"),
        format!("SELECT v FROM mine WHERE v IN (SELECT id FROM vc) AND v IN ({inner})"),
        format!("SELECT id FROM vc WHERE id IN ({inner})"),
    ] {
        if w.run(OWNER, &mixed).starts_with("ok") {
            ran += 1;
        }
        assert_eq!(go(&mixed), "42501", "{mixed}");
    }
    assert!(ran >= 2, "only {ran} mixed statements ran");
    // 部分クエリの中でビューを読む文は、本文の表の権限を要求しない。
    let through = "SELECT v FROM mine WHERE v IN (SELECT id FROM vc)";
    let got = go(through);
    assert_eq!(got, w.run(OWNER, through));
    assert!(got.starts_with("ok"), "{through}: {got}");
    // カーソルでビューを途中まで読んだ状態でも、次の文は利用者の権限で判定する。
    let cur = |last: &str| {
        vec![
            "DECLARE k CURSOR FOR SELECT id FROM vc".to_string(),
            "FETCH 1 FROM k".to_string(),
            last.to_string(),
        ]
    };
    let more = cur("FETCH 1 FROM k");
    let got = w.run_tx(READER, Route::Simple, &more);
    assert_eq!(got, w.run_tx(OWNER, Route::Simple, &more));
    assert!(got.starts_with("ok"), "{got}");
    assert_eq!(w.run_tx(READER, Route::Simple, &cur(&denied)), "42501");
}

/// マテリアライズドビューの本文は所有者の権限で判定する。評価用のセッションはロールを持たないが、本文が直接読む表の
/// `SELECT` を所有者が持たなければ、評価の前に拒否する。本文は部分クエリを持てない（ビュー越しでも同じ）。
// intentional: docs/design/role-privilege-model.md
#[test]
fn materialized_view_refresh_is_checked_as_its_owner() {
    let w = World::new("sql40-target-matview");
    for sql in [
        "CREATE VIEW vb AS SELECT v FROM mine WHERE v IN (SELECT id FROM closed LIMIT 5) LIMIT 5",
        "CREATE VIEW vl AS SELECT id FROM closed LIMIT 5",
        "GRANT SELECT ON vl TO reader",
        "CREATE MATERIALIZED VIEW mo AS SELECT id FROM vl LIMIT 5",
        "ALTER MATERIALIZED VIEW mo OWNER TO reader",
        "CREATE MATERIALIZED VIEW mc AS SELECT id FROM closed",
        "ALTER MATERIALIZED VIEW mc OWNER TO reader",
    ] {
        w.owner(sql);
    }
    let got = w.run(READER, "REFRESH MATERIALIZED VIEW mo");
    assert!(got.starts_with("ok"), "{got}");
    assert_eq!(w.run(READER, "REFRESH MATERIALIZED VIEW mc"), "42501");
    for body in [
        "SELECT v FROM mine WHERE v IN (SELECT id FROM closed LIMIT 5) LIMIT 5",
        "SELECT v FROM vb",
    ] {
        let sql = format!("CREATE MATERIALIZED VIEW mx AS {body}");
        assert_eq!(w.run(OWNER, &sql), "42601", "{sql}");
    }
}

/// 行ポリシーの付いた表を部分クエリの中で読むときも、利用者に見える行だけが比較に使われる。`SKIP LOCKED` の空の
/// 結果の前の行ポリシーの検査は、部分クエリの中の表も対象にする。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn row_policies_apply_to_the_tables_inside_subqueries() {
    let w = World::new("sql40-target-policies");
    for sql in [
        "ALTER TABLE open ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON open FOR SELECT TO reader USING (n = 6)",
    ] {
        w.owner(sql);
    }
    for word in quotable_words() {
        let body = format!("SELECT id AS \"{word}\" FROM open");
        // 見える行は id = 3 だけなので、`mine` の 1・2 は一致しない。
        let sql = format!("SELECT v FROM mine WHERE v IN ({body})");
        assert_eq!(w.run(READER, &sql), "ok []", "{sql}");
        let sql = format!("SELECT v FROM mine WHERE v IN ({body}) FOR UPDATE SKIP LOCKED");
        for setting in ["off", "on"] {
            let mut s = w.session(READER);
            let mut go = |q: &str| show(w.core.execute_sql_in_session(&ctx(), &mut s, q));
            assert!(go(&format!("SET row_security = {setting}")).starts_with("ok"));
            let got = go(&sql);
            if setting == "off" {
                assert_eq!(got, "42501", "{sql}");
            } else {
                assert_eq!(got, "ok []", "{sql}");
            }
        }
    }
}

/// 準備済みの文: 準備した後に権限が変わると、部分クエリの中の表も実行の前に判定し直す。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn prepared_statements_recheck_the_tables_inside_subqueries() {
    let w = World::new("sql40-target-prepared");
    for word in quotable_words() {
        for sql in [
            format!("SELECT v FROM mine WHERE v IN (SELECT id AS \"{word}\" FROM open)"),
            format!("DELETE FROM mine WHERE v IN (SELECT id AS \"{word}\" FROM open)"),
        ] {
            w.owner("GRANT SELECT ON open TO reader");
            let mut s = w.session(READER);
            let prepared = Arc::new(
                w.core
                    .parse_sql_prepared_with_declared_in_session(&s, &sql, &[])
                    .unwrap_or_else(|e| panic!("{sql}: {e:?}")),
            );
            w.owner("REVOKE SELECT ON open FROM reader");
            let mut t = w.core.new_session_transaction();
            let got = show((|| {
                let r = w.core.refresh_prepared_in_txn(&s, &t, &prepared)?;
                let b = w.core.bind_refreshed_in_txn(&s, &t, &r, &[])?;
                w.core
                    .recheck_prepared_read_privileges_in_txn(&s, &t, &r, &b)?;
                w.core
                    .execute_prepared_in_txn(&ctx(), &mut s, &mut t, &r, &b)
            })());
            assert_eq!(got, "42501", "{sql}");
        }
    }
}
