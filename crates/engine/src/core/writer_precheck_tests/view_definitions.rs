//! 占有を待つ間にビューの定義が変わった文の応答のテスト（SQL-31・SQL-40・SQL-38・TABLE-18 のポインタ。Issue #4675）。
//! 拒否する文は `40001`、成功する文は変わった後の定義の結果を返す。定義が変わらない文は、ほかの変更があっても拒否しない。

use super::*;
use crate::sql::transaction::SessionTransaction;
use std::time::Duration;

const PATHS: [Path; 5] = [
    Path::Autocommit,
    Path::Txn,
    Path::Extended,
    Path::ExtendedTxn,
    Path::Implicit,
];

/// `sv`・`sv2`（`sv` を読む）・`ag`（`sv` の集約）と、`src` を読むほかのビュー `ot`。
const WORLD: [&str; 17] = [
    "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d (id, n) VALUES (1, 1), (2, 2)",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO src (id, n) VALUES (1, 5), (6, 6)",
    "CREATE TABLE e (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE VIEW sv AS SELECT id, n FROM src",
    "CREATE VIEW sv2 AS SELECT id, n FROM sv",
    "CREATE VIEW ag AS SELECT count(*) AS c FROM sv",
    "CREATE VIEW ot AS SELECT id, n FROM src",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON d, src, e, sv, sv2, ag, ot TO act",
    "GRANT ALL ON src TO oth",
    "CREATE FUNCTION fw() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN INSERT INTO e (id, n) SELECT id, n FROM sv LIMIT 9; SELECT count(*) INTO v FROM e; RETURN v; END $$",
    "CREATE FUNCTION fc() RETURNS BIGINT LANGUAGE sql AS 'SELECT count(*) FROM sv'",
    "CREATE FUNCTION fq() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN SELECT count(*) INTO v FROM sv; RETURN v; END $$",
    "CREATE TABLE sc.tt (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM sv",
    "CREATE ROLE other_reader",
];

/// `sv` の定義を変える。`src` の 2 行のうち 1 行だけが残る。
const REPLACE: &str = "CREATE OR REPLACE VIEW sv AS SELECT id, n FROM src WHERE n = 6";

/// 文を流す主体。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    /// 権限を付与されたロール `act`。
    Granted,
    /// 運用者 `op`。
    Operator,
    /// ロールに束縛しないセッション。
    Unbound,
}

impl Who {
    fn session(self) -> SessionState {
        match self {
            Self::Granted => bound(2, false),
            Self::Operator => bound(1, true),
            Self::Unbound => operator_of("alice"),
        }
    }
}

/// 定義を変える時点ごとの応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Response {
    Refused,
    /// 明示 Tx のときだけ拒否する。
    RefusedInTxn,
    Succeeds,
}

impl Response {
    fn refused(self, path: Path) -> bool {
        let in_txn = matches!(path, Path::Txn | Path::ExtendedTxn);
        match self {
            _ if path == Path::Implicit => false,
            Self::Refused => true,
            Self::RefusedInTxn => in_txn,
            Self::Succeeds => false,
        }
    }
}

const COPY: &str = "COPY (SELECT nextval('sq'), n FROM sv) TO STDOUT";
const SKIP_LOCKED: &str = "SELECT n FROM sv FOR UPDATE SKIP LOCKED";
const INSERT: &str = "INSERT INTO e (id, n) SELECT id, n FROM sv LIMIT 9";
const CTAS: &str = "CREATE TABLE ct AS SELECT id, n FROM sv";

const STATEMENTS: [(&str, Response); 42] = [
    (INSERT, Response::Refused),
    (
        "INSERT INTO e (id, n) SELECT id, n FROM sv2 LIMIT 9",
        Response::Refused,
    ),
    ("INSERT INTO e (id) SELECT c FROM ag", Response::Refused),
    (
        "INSERT INTO e (id, n) SELECT id, n FROM sv UNION ALL SELECT id + 80, n FROM d",
        Response::Refused,
    ),
    (
        "UPDATE d SET n = sv.n FROM sv WHERE d.id = sv.id",
        Response::Refused,
    ),
    ("DELETE FROM d USING sv WHERE d.id = sv.id", Response::Refused),
    (
        "WITH x AS (INSERT INTO e (id, n) VALUES (70, 1) RETURNING id) SELECT count(*) FROM sv",
        Response::Refused,
    ),
    ("SELECT nextval('sq'), n FROM sv", Response::Refused),
    (
        "SELECT nextval('sq'), n FROM d WHERE id IN (SELECT id FROM sv) LIMIT 9",
        Response::RefusedInTxn,
    ),
    (
        "WITH x AS (SELECT id, n FROM sv) SELECT nextval('sq'), n FROM x",
        Response::Refused,
    ),
    ("SELECT n FROM sv FOR UPDATE", Response::Refused),
    ("SELECT n FROM sv FOR SHARE", Response::Refused),
    ("SELECT n FROM sv FOR UPDATE NOWAIT", Response::Refused),
    (SKIP_LOCKED, Response::Refused),
    (
        "EXPLAIN ANALYZE INSERT INTO e (id, n) SELECT id, n FROM sv LIMIT 9",
        Response::Refused,
    ),
    (
        "EXPLAIN ANALYZE UPDATE d SET n = sv.n FROM sv WHERE d.id = sv.id",
        Response::Refused,
    ),
    (
        "EXPLAIN ANALYZE SELECT nextval('sq'), n FROM sv",
        Response::Refused,
    ),
    (
        "MERGE INTO d USING sv ON d.id = sv.id WHEN MATCHED THEN UPDATE SET n = sv.n",
        Response::RefusedInTxn,
    ),
    (
        "MERGE INTO sv USING d ON sv.id = d.id WHEN MATCHED THEN UPDATE SET n = d.n",
        Response::RefusedInTxn,
    ),
    (COPY, Response::RefusedInTxn),
    ("SELECT fw()", Response::RefusedInTxn),
    ("SELECT fq(), nextval('sq')", Response::RefusedInTxn),
    (
        "DO $$ BEGIN INSERT INTO e (id, n) SELECT id, n FROM sv LIMIT 9; END $$",
        Response::RefusedInTxn,
    ),
    (
        "DO $$ BEGIN EXECUTE 'INSERT INTO e (id, n) SELECT id, n FROM sv LIMIT 9'; END $$",
        Response::RefusedInTxn,
    ),
    (
        "INSERT INTO e (id, n) WITH x AS (SELECT id, n FROM sv) SELECT id, n FROM x LIMIT 9",
        Response::Refused,
    ),
    (
        "MERGE INTO d USING (SELECT id, n FROM sv) s ON d.id = s.id WHEN MATCHED THEN UPDATE SET n = s.n",
        Response::Refused,
    ),
    (
        "MERGE INTO d USING (WITH x AS (SELECT id, n FROM sv) SELECT id, n FROM x) s ON d.id = s.id WHEN MATCHED THEN UPDATE SET n = s.n",
        Response::Refused,
    ),
    (
        "SELECT nextval('sq'), n FROM (SELECT id, n FROM sv) s",
        Response::Refused,
    ),
    (CTAS, Response::Succeeds),
    (
        "CREATE TABLE ct AS SELECT id, n FROM sv2 WITH NO DATA",
        Response::Succeeds,
    ),
    (
        "CREATE TABLE ct AS SELECT nextval('sq') AS s, n FROM sv",
        Response::Succeeds,
    ),
    (
        "CREATE MATERIALIZED VIEW cm AS SELECT id, n FROM sv",
        Response::Succeeds,
    ),
    ("REFRESH MATERIALIZED VIEW mv", Response::Succeeds),
    (
        "UPDATE d SET n = 9 WHERE id IN (SELECT id FROM sv)",
        Response::Succeeds,
    ),
    (
        "UPDATE d SET n = 9 WHERE EXISTS (SELECT 1 FROM sv WHERE n = 5)",
        Response::Succeeds,
    ),
    (
        "DELETE FROM d WHERE id IN (SELECT id FROM sv2)",
        Response::Succeeds,
    ),
    (
        "SELECT n FROM d WHERE id IN (SELECT id FROM sv) FOR UPDATE",
        Response::Succeeds,
    ),
    (
        "UPDATE sv SET n = 9 WHERE id = 1 RETURNING id",
        Response::Succeeds,
    ),
    (
        "UPDATE sv2 SET n = 9 WHERE id = 1 RETURNING id",
        Response::Succeeds,
    ),
    ("DELETE FROM sv WHERE id = 1 RETURNING id", Response::Succeeds),
    ("INSERT INTO sv (id, n) VALUES (9, 9)", Response::Succeeds),
    ("SELECT nextval('sq'), fc()", Response::Succeeds),
];

fn is_ddl(sql: &str) -> bool {
    sql.starts_with("CREATE") || sql.starts_with("REFRESH")
}

/// `sql` を受け付ける経路。
fn paths(sql: &str) -> Vec<Path> {
    let skipped = |p: &Path| match p {
        Path::Extended | Path::ExtendedTxn => sql == COPY,
        Path::Implicit => sql == COPY || sql == SKIP_LOCKED,
        _ => false,
    };
    PATHS.into_iter().filter(|p| !skipped(p)).collect()
}

fn race<'a>(path: Path, setup: &'a [&'a str]) -> Race<'a> {
    Race {
        label: "writer-recheck-view-definition",
        setup,
        before: &[],
        first: &[],
        path,
        at: SyncPoint::WriterWaiting,
    }
}

fn code(answer: &str) -> &str {
    if answer.starts_with("ok") {
        return "ok";
    }
    answer.split_once(':').map_or(answer, |(code, _)| code)
}

fn op(core: &EngineCore, sql: &str) {
    run_as(core, Who::Operator, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn run_as(
    core: &EngineCore,
    who: Who,
    sql: &str,
) -> Result<String, crate::sql::allowlist::SqlSurfaceError> {
    core.execute_sql_in_session(&ctx("alice"), &mut who.session(), sql)
        .map(|o| format!("{o:?}"))
}

/// 1 つの接続。文の応答を `ok <結果>` か `<SQLSTATE>: <文言>` で返す。
struct Client<'e> {
    core: &'e EngineCore,
    session: SessionState,
    txn: SessionTransaction<'e>,
    path: Path,
}

impl<'e> Client<'e> {
    fn new(core: &'e EngineCore, who: Who, path: Path) -> Self {
        let mut session = who.session();
        core.load_session_udfs(&ctx("alice"), &mut session)
            .expect("udfs");
        Self {
            core,
            session,
            txn: core.new_session_transaction(),
            path,
        }
    }

    fn simple(&mut self, sql: &str) -> String {
        let (ctx, s, t) = (ctx("alice"), &mut self.session, &mut self.txn);
        let result = if sql.starts_with("COPY") {
            let copied = self.core.begin_copy_in_txn(&ctx, s, t, sql);
            copied.map(|_| "copied".to_string())
        } else {
            let done = self.core.execute_sql_in_txn(&ctx, s, t, sql);
            done.map(|o| format!("{o:?}"))
        };
        answer(result)
    }

    /// 明示 Tx の経路なら `BEGIN` と `first` を流す。
    fn begin(&mut self, first: &[&str]) {
        if matches!(self.path, Path::Txn | Path::ExtendedTxn) {
            for sql in std::iter::once(&"BEGIN").chain(first) {
                let got = self.simple(sql);
                assert!(got.starts_with("ok"), "{sql}: {got}");
            }
        }
    }

    /// `sql` を経路のとおりに流す。拡張クエリは、束縛の後に `bound` を呼ぶ。
    fn send(&mut self, sql: &str, bound: impl FnOnce()) -> String {
        match self.path {
            Path::Autocommit | Path::Txn => self.simple(sql),
            Path::Implicit => {
                let statements = [sql, "SELECT 1"];
                let begun = self.core.begin_implicit_transaction_for(
                    &mut self.txn,
                    &self.session,
                    &statements,
                );
                match begun {
                    Ok(()) => self.simple(sql),
                    Err(e) => answer(Err(e)),
                }
            }
            Path::Extended | Path::ExtendedTxn => {
                let prepared = (self.core).parse_sql_prepared_with_declared_in_session(
                    &self.session,
                    sql,
                    &[],
                );
                let prepared = match prepared {
                    Ok(prepared) => prepared,
                    Err(e) => return answer(Err(e)),
                };
                let bind =
                    (self.core).bind_prepared_in_txn(&self.session, &self.txn, &prepared, &[]);
                let parsed = match bind {
                    Ok(parsed) => parsed,
                    Err(e) => return answer(Err(e)),
                };
                bound();
                let (s, t) = (&mut self.session, &mut self.txn);
                let done =
                    self.core
                        .execute_prepared_in_txn(&ctx("alice"), s, t, &prepared, &parsed);
                answer(done.map(|o| format!("{o:?}")))
            }
        }
    }

    /// 開いている Tx を確定する。
    fn commit(&mut self) {
        match self.path {
            Path::Txn | Path::ExtendedTxn => {
                self.simple("COMMIT");
            }
            Path::Implicit => self
                .txn
                .commit_implicit(&mut self.session)
                .expect("commit the implicit transaction"),
            Path::Autocommit | Path::Extended => {}
        }
    }
}

/// `EXPLAIN ANALYZE` の結果は時間を含むので、中身を比べない。
fn answer(result: Result<String, crate::sql::allowlist::SqlSurfaceError>) -> String {
    match result {
        Ok(detail) if detail.starts_with("Explain") => "ok explained".to_string(),
        Ok(detail) => format!("ok {detail}"),
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 表の中身と、次の採番の値。
fn state(core: &EngineCore) -> String {
    core.storage.set_sync_hook(None);
    ["d", "e", "src", "mv"]
        .map(|t| format!("SELECT id, n FROM {t} ORDER BY id LIMIT 50"))
        .iter()
        .map(|sql| answer(run_as(core, Who::Operator, sql)))
        .chain([run_as(core, Who::Operator, "SELECT nextval('sq')").expect("nextval")])
        .collect::<Vec<_>>()
        .join("\n")
}

/// 1 文を流した応答と、その後の状態と、占有を待ち始める同期点に届いたか。
struct Outcome {
    answer: String,
    state: String,
    waited: bool,
}

fn run(
    who: Who,
    path: Path,
    setup: &[&str],
    first: &[&str],
    sql: &str,
    changes: &[&str],
) -> Outcome {
    let (core, _g, _, calls) = race(path, setup).start_as(who.session(), changes);
    let mut client = Client::new(&core, who, path);
    // 先に流す文の同期点では反応しない。
    calls.store(1, Ordering::SeqCst);
    client.begin(first);
    calls.store(0, Ordering::SeqCst);
    let answer = client.send(sql, || {});
    let waited = calls.load(Ordering::SeqCst) >= 1;
    if answer.starts_with("ok") {
        client.commit();
    } else {
        let free = core
            .storage
            .begin_rebuild_txn(false, Duration::ZERO)
            .is_ok();
        assert!(free || path == Path::Implicit, "{path:?} {sql}: {answer}");
        // 失敗した Tx を破棄する。
        drop(client);
    }
    Outcome {
        answer,
        state: state(&core),
        waited,
    }
}

fn world_then(extra: &[&'static str]) -> Vec<&'static str> {
    WORLD.iter().chain(extra).copied().collect()
}

fn assert_none(wrong: &[String]) {
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// 拒否する文は `40001` で何も残さず、成功する文は変わった後の定義の結果を返す。
#[test]
fn a_statement_that_waited_returns_the_new_definition_or_a_serialization_failure() {
    let mut wrong = Vec::new();
    let (setup, settled) = (world_then(&[]), world_then(&[REPLACE]));
    for (sql, expected) in STATEMENTS {
        for path in paths(sql) {
            let who = if is_ddl(sql) {
                Who::Operator
            } else {
                Who::Granted
            };
            let got = run(who, path, &setup, &[], sql, &[REPLACE]);
            if expected.refused(path) {
                let untouched = run(who, path, &settled, &[], "SELECT 1", &[]);
                if code(&got.answer) != "40001" || !got.waited || got.state != untouched.state {
                    wrong.push(format!("{path:?} {sql}: {}", got.answer));
                }
                continue;
            }
            let want = run(who, path, &settled, &[], sql, &[]);
            let same = got.answer == want.answer && got.state == want.state;
            if !same || !got.waited || code(&got.answer) != "ok" {
                wrong.push(format!("{path:?} {sql}: {} / {}", got.answer, want.answer));
            }
        }
    }
    assert_none(&wrong);
}

/// 受理しない形は、定義が変わっても変わらなくても同じ誤りで、何も残さない。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn an_unsupported_source_shape_writes_nothing() {
    const SOURCE: &str = "(SELECT id, n FROM sv) s";
    let statements = [
        format!("INSERT INTO e (id, n) SELECT id, n FROM {SOURCE} LIMIT 9"),
        format!("UPDATE d SET n = s.n FROM {SOURCE} WHERE d.id = s.id"),
        format!("DELETE FROM d USING {SOURCE} WHERE d.id = s.id"),
        format!("COPY (SELECT nextval('sq'), n FROM {SOURCE}) TO STDOUT"),
        format!("SELECT n FROM {SOURCE} FOR UPDATE"),
        format!("WITH x AS (INSERT INTO e (id, n) VALUES (70, 1) RETURNING id) SELECT count(*) FROM {SOURCE}"),
        format!("CREATE TABLE ct AS SELECT id, n FROM {SOURCE}"),
    ];
    let (setup, settled) = (world_then(&[]), world_then(&[REPLACE]));
    let mut wrong = Vec::new();
    for sql in &statements {
        for path in [
            Path::Autocommit,
            Path::Txn,
            Path::Extended,
            Path::ExtendedTxn,
        ] {
            let got = run(Who::Operator, path, &setup, &[], sql, &[REPLACE]);
            let want = run(Who::Operator, path, &settled, &[], sql, &[]);
            let rejected =
                ["42601", "0A000"].contains(&code(&got.answer)) && got.state == want.state;
            if !rejected || got.answer != want.answer {
                wrong.push(format!("{path:?} {sql}: {}", got.answer));
            }
        }
    }
    assert_none(&wrong);
}

/// 内側のビューごと消えた形の `42P01` は、文が書いた名前だけを出す。
#[test]
fn a_dropped_view_error_names_only_the_relation_the_statement_reads() {
    let setup = world_then(&[]);
    let sql = "INSERT INTO e (id, n) SELECT id, n FROM sv2 LIMIT 9";
    let changes: &[&str] = &["DROP MATERIALIZED VIEW mv", "DROP VIEW sv CASCADE"];
    let mut wrong = Vec::new();
    for path in [
        Path::Autocommit,
        Path::Txn,
        Path::Extended,
        Path::ExtendedTxn,
    ] {
        let got = run(Who::Granted, path, &setup, &[], sql, changes).answer;
        let words: Vec<&str> = got
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        if code(&got) != "42P01" || !words.contains(&"sv2") || words.contains(&"sv") {
            wrong.push(format!("{path:?}: {got}"));
        }
    }
    assert_none(&wrong);
}

/// 名前つきの文で公告した列と違う結果になる束縛は `0A000`。列が同じなら、変わった後の定義で動く。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_named_statement_never_returns_columns_other_than_described() {
    let mut wrong = Vec::new();
    const NARROWED: &str = "CREATE VIEW cv AS SELECT id FROM src";
    const RETYPED: &str = "CREATE VIEW cv AS SELECT id, n FROM tx";
    const SAME: &str = "CREATE VIEW cv AS SELECT id, n FROM src WHERE n = 6";
    for (sql, views) in [
        (
            "SELECT * FROM cv FOR UPDATE",
            [(NARROWED, "0A000"), (RETYPED, "0A000"), (SAME, "ok")],
        ),
        (
            "SELECT * FROM cv FOR SHARE",
            [(NARROWED, "0A000"), (RETYPED, "0A000"), (SAME, "ok")],
        ),
        (
            "SELECT nextval('sq'), n FROM cv",
            [(RETYPED, "0A000"), (SAME, "ok"), (SAME, "ok")],
        ),
    ] {
        for (view, want) in views {
            let setup = world_then(&[
                "CREATE TABLE tx (id BIGINT PRIMARY KEY, n TEXT)",
                "INSERT INTO tx (id, n) VALUES (6, 'six')",
                "CREATE VIEW cv AS SELECT id, n FROM src",
            ]);
            let (core, _g, ..) = race(Path::Extended, &setup).start_as(Who::Unbound.session(), &[]);
            let mut s = Who::Unbound.session();
            let t = core.new_session_transaction();
            let prepared = core
                .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                .expect("parse");
            let prepared = std::sync::Arc::new(prepared);
            let described = core.describe_prepared_in_txn(&s, &t, &prepared);
            let described = described.expect("describe");
            for change in ["DROP VIEW cv", view] {
                op(&core, change);
            }
            let mut t = core.new_session_transaction();
            let got = core
                .refresh_prepared_in_txn(&s, &t, &prepared)
                .and_then(|p| {
                    let again = core.describe_prepared_in_txn(&s, &t, &p)?;
                    // wire と同じく、同じ `Arc` が返った文は Parse の結果をそのまま実行する。
                    let bound = if std::sync::Arc::ptr_eq(&p, &prepared) {
                        p.dummy_parsed.clone()
                    } else {
                        core.bind_refreshed_in_txn(&s, &t, &p, &[])?
                    };
                    let returned = core.describe_parsed_in_txn(&s, &t, &bound)?;
                    core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &p, &bound)?;
                    Ok((again, returned))
                });
            let got = match got {
                Ok((again, returned)) if again == described && returned == described => {
                    "ok".to_string()
                }
                Ok((again, returned)) => format!("{described:?} / {again:?} / {returned:?}"),
                Err(e) => e.wire_code().to_string(),
            };
            if got != want {
                wrong.push(format!("{sql} / {view}: {got}, want {want}"));
            }
        }
    }
    assert_none(&wrong);
}

/// 同じ応答を、権限を見ない主体と、ほかの分離レベルの Tx にも返す。
#[test]
fn every_subject_and_isolation_level_gets_the_same_answer() {
    const COMMITTED: &[&str] = &["SET TRANSACTION ISOLATION LEVEL READ COMMITTED"];
    const REPEATABLE: &[&str] = &["SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"];
    const SERIALIZABLE: &[&str] = &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"];
    let setup = world_then(&[]);
    let mut wrong = Vec::new();
    for (sql, expected) in STATEMENTS {
        for path in paths(sql) {
            let in_txn = matches!(path, Path::Txn | Path::ExtendedTxn);
            let who = if is_ddl(sql) {
                Who::Operator
            } else {
                Who::Granted
            };
            let mut cases: Vec<(Who, &[&str])> = vec![(Who::Operator, &[]), (Who::Unbound, &[])];
            if in_txn {
                cases.extend([(who, COMMITTED), (who, REPEATABLE), (who, SERIALIZABLE)]);
            }
            for (who, first) in cases {
                let got = run(who, path, &setup, first, sql, &[REPLACE]);
                let want = if expected.refused(path) {
                    "40001"
                } else {
                    "ok"
                };
                if code(&got.answer) != want || !got.waited {
                    wrong.push(format!("{who:?} {path:?} {first:?} {sql}: {}", got.answer));
                }
            }
        }
    }
    assert_none(&wrong);
}

/// 直接読むビューのほか、内側のビューの変更・列の並びの変更・別の表を読む作り直しも見つける。消えたビューは `42P01`。
#[test]
fn any_change_of_an_expanded_definition_is_noticed() {
    let setup = world_then(&[]);
    let nested = "INSERT INTO e (id, n) SELECT id, n FROM sv2 LIMIT 9";
    let recreated: &[&str] = &[
        "DROP MATERIALIZED VIEW mv",
        "DROP VIEW sv CASCADE",
        "CREATE VIEW sv AS SELECT id, n FROM d",
        "GRANT SELECT ON sv TO act",
    ];
    // 外側のビューが同じ名前の表・マテリアライズドビューになり、内側は同じ定義で作り直される。
    let as_table: &[&str] = &[
        "DROP MATERIALIZED VIEW mv",
        "DROP VIEW sv CASCADE",
        "CREATE VIEW sv AS SELECT id, n FROM src",
        "CREATE TABLE sv2 (id BIGINT PRIMARY KEY, n BIGINT)",
        "GRANT SELECT ON sv, sv2 TO act",
    ];
    let as_matview: &[&str] = &[
        "DROP MATERIALIZED VIEW mv",
        "DROP VIEW sv CASCADE",
        "CREATE VIEW sv AS SELECT id, n FROM src",
        "CREATE MATERIALIZED VIEW sv2 AS SELECT id, n FROM src",
        "GRANT SELECT ON sv, sv2 TO act",
    ];
    let cases: [(&str, &[&str], &str); 5] = [
        (nested, &[REPLACE], "40001"),
        (
            nested,
            &["CREATE OR REPLACE VIEW sv2 AS SELECT id, n FROM src"],
            "40001",
        ),
        (INSERT, recreated, "40001"),
        (
            INSERT,
            &["DROP MATERIALIZED VIEW mv", "DROP VIEW sv CASCADE"],
            "42P01",
        ),
        (
            nested,
            &["DROP MATERIALIZED VIEW mv", "DROP VIEW sv CASCADE"],
            "42P01",
        ),
    ];
    // 内側のビューが表になり、外側は同じ本文で作り直される。
    let inner_as_table: &[&str] = &[
        "DROP MATERIALIZED VIEW mv",
        "DROP VIEW sv CASCADE",
        "CREATE TABLE sv (id BIGINT PRIMARY KEY, n BIGINT)",
        "CREATE VIEW sv2 AS SELECT id, n FROM sv",
        "GRANT SELECT ON sv, sv2 TO act",
    ];
    let everyone = [Who::Granted, Who::Operator, Who::Unbound];
    let bound = [Who::Granted, Who::Operator];
    let mut all = Vec::from(cases.map(|(sql, changes, want)| (sql, changes, want, &everyone[..])));
    // ロールに束縛した文は、先の権限の判定が拒否する。
    all.extend([
        (nested, as_table, "40001", &[Who::Unbound][..]),
        (nested, as_matview, "40001", &[Who::Unbound][..]),
        (nested, inner_as_table, "40001", &[Who::Unbound][..]),
        (nested, inner_as_table, "42501", &bound[..]),
        (nested, as_table, "42501", &bound[..]),
    ]);
    let mut wrong = Vec::new();
    for (sql, changes, want, who) in all {
        for &who in who {
            for path in PATHS.into_iter().filter(|p| *p != Path::Implicit) {
                let got = run(who, path, &setup, &[], sql, changes);
                if code(&got.answer) != want || !got.waited {
                    wrong.push(format!(
                        "{who:?} {path:?} {sql} / {changes:?}: {}",
                        got.answer
                    ));
                }
            }
        }
    }
    assert_none(&wrong);
}

/// 読む本文が変わらなければ、ビューの作り直し・権限・所有者と、読まないビューの変更では拒否しない。
#[test]
fn changes_that_keep_the_definition_do_not_fail_the_statement() {
    let unchanged: [&[&str]; 9] = [
        &["CREATE OR REPLACE VIEW sv AS SELECT id, n FROM src"],
        &[
            "DROP MATERIALIZED VIEW mv",
            "DROP VIEW sv CASCADE",
            "CREATE VIEW sv AS SELECT id, n FROM src",
            "GRANT SELECT, UPDATE ON sv TO act",
            "CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM sv",
        ],
        &["CREATE OR REPLACE VIEW sv AS SELECT id, n FROM src WITH CHECK OPTION"],
        &["ALTER VIEW sv OWNER TO oth"],
        &["GRANT SELECT ON sv TO other_reader", "REVOKE INSERT ON sv FROM act"],
        &["CREATE OR REPLACE VIEW ot AS SELECT id, n FROM d"],
        &["CREATE OR REPLACE VIEW sv2 AS SELECT id, n FROM d"],
        &["DROP VIEW ot", "CREATE VIEW fresh AS SELECT id FROM d"],
        &["CREATE OR REPLACE FUNCTION fw() RETURNS BIGINT LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$"],
    ];
    let statements = [
        INSERT,
        "SELECT nextval('sq'), n FROM sv",
        "SELECT n FROM sv FOR UPDATE",
        "MERGE INTO d USING sv ON d.id = sv.id WHEN MATCHED THEN UPDATE SET n = sv.n",
        CTAS,
    ];
    let setup = world_then(&[]);
    let mut wrong = Vec::new();
    for sql in statements {
        let who = if is_ddl(sql) {
            Who::Operator
        } else {
            Who::Granted
        };
        for path in PATHS.into_iter().filter(|p| *p != Path::Implicit) {
            let want = run(who, path, &setup, &[], sql, &[]);
            for changes in unchanged {
                let got = run(who, path, &setup, &[], sql, changes);
                if got.answer != want.answer || got.state != want.state || !got.waited {
                    wrong.push(format!("{path:?} {sql} / {changes:?}: {}", got.answer));
                }
            }
        }
    }
    // ビューと同じ名前の別名・CTE は、ビューを読まない。
    for sql in [
        "SELECT nextval('sq'), ot.n FROM src AS ot",
        "WITH ot AS (SELECT id, n FROM src) SELECT nextval('sq'), n FROM ot",
    ] {
        for path in PATHS {
            let got = run(Who::Granted, path, &setup, &[], sql, unchanged[5]);
            if code(&got.answer) != "ok" {
                wrong.push(format!("{path:?} {sql}: {}", got.answer));
            }
        }
    }
    assert_none(&wrong);
}

/// 定義を変える時点ごとの応答。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn the_answer_depends_on_when_the_definition_changed() {
    let setup = world_then(&[]);
    let locking = "SELECT n FROM sv ORDER BY n FOR UPDATE";
    let changed = world_then(&[REPLACE]);
    for (sql, at_begin) in [
        (INSERT, false),
        ("UPDATE d SET n = sv.n FROM sv WHERE d.id = sv.id", false),
        ("DELETE FROM d USING sv WHERE d.id = sv.id", false),
        ("SELECT nextval('sq'), n FROM sv", true),
        (locking, true),
    ] {
        for (who, path) in [Who::Granted, Who::Unbound]
            .into_iter()
            .flat_map(|who| PATHS.map(|path| (who, path)))
            .filter(|(_, p)| *p != Path::Implicit)
        {
            let in_txn = matches!(path, Path::Txn | Path::ExtendedTxn);
            let start = || race(path, &setup).start_as(who.session(), &[]);
            let new = run(who, path, &changed, &[], sql, &[]).answer;
            let old = run(who, path, &setup, &[], sql, &[]).answer;
            assert!(new.starts_with("ok") && new != old, "{sql}: {new} / {old}");
            let case = format!("{who:?} {path:?} {sql}");

            let (core, _g, _, _) = start();
            op(&core, REPLACE);
            let mut c = Client::new(&core, who, path);
            c.begin(&[]);
            assert_eq!(c.send(sql, || {}), new, "before BEGIN, {case}");

            if in_txn {
                for first in [&[][..], &["SELECT id FROM d LIMIT 1"][..]] {
                    let (core, _g, _, _) = start();
                    let mut c = Client::new(&core, who, path);
                    c.begin(first);
                    op(&core, REPLACE);
                    let got = c.send(sql, || {});
                    if at_begin {
                        // この束縛は、それ自体が拒否する。
                        let binds = path == Path::ExtendedTxn && who != Who::Unbound;
                        let want = if binds { "0A000" } else { "40001" };
                        assert_eq!(code(&got), want, "after BEGIN {first:?}, {case}: {got}");
                        // やり直した Tx は、変わった後の定義で成功する。
                        c.simple("ROLLBACK");
                        c.begin(first);
                        let got = c.send(sql, || {});
                        assert_eq!(code(&got), "ok", "retried, {case}: {got}");
                    } else {
                        assert_eq!(got, new, "after BEGIN {first:?}, {case}");
                    }
                }

                // 占有を取った後の文は、占有の時点の定義を読む。
                let (core, _g, _, _) = start();
                let mut c = Client::new(&core, who, path);
                c.begin(&[]);
                op(&core, REPLACE);
                let got = c.simple("INSERT INTO e (id, n) VALUES (90, 90)");
                assert!(got.starts_with("ok"), "{got}");
                assert_eq!(c.send(sql, || {}), new, "after another write, {case}");
            }

            if matches!(path, Path::Extended | Path::ExtendedTxn) {
                let (core, _g, _, _) = start();
                let mut c = Client::new(&core, who, path);
                c.begin(&[]);
                let got = c.send(sql, || op(&core, REPLACE));
                assert_eq!(code(&got), "40001", "after Bind, {case}: {got}");
            }
        }
    }
}

/// 束縛した後に別の文が占有を取った Tx でも、束縛の後に変わった定義では実行しない。
#[test]
fn a_bound_statement_is_compared_when_the_writer_is_already_held() {
    let setup = world_then(&[]);
    const WRITE: &str = "INSERT INTO e (id, n) VALUES (90, 90)";
    // `ROLLBACK TO` は占有を手放さない。
    let writes: [&[&str]; 2] = [&[WRITE], &["SAVEPOINT a", WRITE, "ROLLBACK TO a"]];
    for ((who, change), write) in [Who::Granted, Who::Operator, Who::Unbound]
        .into_iter()
        .flat_map(|who| [(who, false), (who, true)])
        .flat_map(|case| writes.map(|write| (case, write)))
    {
        let (core, _g, _, _) = race(Path::ExtendedTxn, &setup).start_as(who.session(), &[]);
        let mut c = Client::new(&core, who, Path::ExtendedTxn);
        c.begin(&[]);
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&c.session, INSERT, &[])
            .expect("parse");
        let parsed = core
            .bind_prepared_in_txn(&c.session, &c.txn, &prepared, &[])
            .expect("bind");
        if change {
            op(&core, REPLACE);
        }
        for sql in write {
            let got = c.simple(sql);
            assert!(got.starts_with("ok"), "{sql}: {got}");
        }
        let (s, t) = (&mut c.session, &mut c.txn);
        let done = core.execute_prepared_in_txn(&ctx("alice"), s, t, &prepared, &parsed);
        let got = answer(done.map(|o| format!("{o:?}")));
        let want = if change { "40001" } else { "ok" };
        assert_eq!(code(&got), want, "{who:?}: {got}");
    }
}

/// 準備した後に定義が変わった文は、変わった後の定義で成功する。
#[test]
fn a_prepared_statement_bound_again_uses_the_new_definition() {
    let setup = world_then(&[]);
    let nested = "INSERT INTO e (id, n) SELECT id, n FROM sv2 LIMIT 9";
    let changes: [&[&str]; 2] = [
        &[REPLACE],
        // `sv2` は `sv` を読まなくなり、`sv` は消える。
        &[
            "CREATE OR REPLACE VIEW sv2 AS SELECT id, n FROM src WHERE n = 6",
            "DROP MATERIALIZED VIEW mv",
            "DROP VIEW sv CASCADE",
        ],
    ];
    for who in [Who::Granted, Who::Operator, Who::Unbound] {
        for path in [Path::Extended, Path::ExtendedTxn] {
            // 束縛済みのロールは、準備のときに展開した `sv` が消えると、権限の判定が `42501` にする。
            let count = if who == Who::Unbound { 2 } else { 1 };
            for change in changes.into_iter().take(count) {
                let (core, _g, _, _) = race(path, &setup).start_as(who.session(), &[]);
                let mut c = Client::new(&core, who, path);
                let prepared = core
                    .parse_sql_prepared_with_declared_in_session(&c.session, nested, &[])
                    .expect("parse");
                change.iter().for_each(|sql| op(&core, sql));
                c.begin(&[]);
                let parsed = core
                    .bind_prepared_in_txn(&c.session, &c.txn, &prepared, &[])
                    .expect("bind");
                let (s, t) = (&mut c.session, &mut c.txn);
                let done = core.execute_prepared_in_txn(&ctx("alice"), s, t, &prepared, &parsed);
                let got = answer(done.map(|o| format!("{o:?}")));
                assert!(
                    got.contains("rows_affected: 1"),
                    "{who:?} {path:?} {change:?}: {got}"
                );
            }
        }
    }
}

/// 公開の `bind_prepared` が返す文も、束縛で展開した定義を運ぶ。定義が変わった後に束縛すれば新しい定義で成功し、束縛の後に
/// 変われば `40001` にする。
#[test]
fn a_statement_bound_by_the_public_entry_carries_its_definitions() {
    let setup = world_then(&[]);
    for who in [Who::Granted, Who::Operator, Who::Unbound] {
        for path in [Path::Extended, Path::ExtendedTxn] {
            for bound_after_change in [true, false] {
                let (core, _g, _, _) = race(path, &setup).start_as(who.session(), &[]);
                let mut c = Client::new(&core, who, path);
                let prepared = core
                    .parse_sql_prepared_with_declared_in_session(&c.session, INSERT, &[])
                    .expect("parse");
                if bound_after_change {
                    op(&core, REPLACE);
                }
                let parsed = core.bind_prepared(&prepared, &[]).expect("bind");
                if !bound_after_change {
                    op(&core, REPLACE);
                }
                c.begin(&[]);
                let (s, t) = (&mut c.session, &mut c.txn);
                let done = core.execute_prepared_in_txn(&ctx("alice"), s, t, &prepared, &parsed);
                let got = answer(done.map(|o| format!("{o:?}")));
                let ok = if bound_after_change {
                    got.contains("rows_affected: 1")
                } else {
                    code(&got) == "40001"
                };
                assert!(ok, "{who:?} {path:?} {bound_after_change}: {got}");
            }
        }
    }
}

/// 拒否された明示 Tx は `ROLLBACK` まで `25P02` を返し（`ROLLBACK TO` でも戻せない）、やり直した Tx は、変わった後の定義で
/// 成功する。
#[test]
fn a_refused_transaction_has_to_be_restarted() {
    const SAVEPOINTS: [&[&str]; 3] = [
        &["SAVEPOINT a"],
        &["SELECT id FROM d LIMIT 1", "SAVEPOINT a"],
        &["SAVEPOINT a", "SELECT id FROM d LIMIT 1", "ROLLBACK TO a"],
    ];
    let (setup, settled) = (world_then(&[]), world_then(&[REPLACE]));
    for sql in [
        INSERT,
        "MERGE INTO d USING sv ON d.id = sv.id WHEN MATCHED THEN UPDATE SET n = sv.n",
        "SELECT nextval('sq'), n FROM sv",
        "SELECT n FROM sv ORDER BY n FOR UPDATE",
    ] {
        for (who, path) in [Who::Granted, Who::Unbound]
            .into_iter()
            .flat_map(|who| [(who, Path::Txn), (who, Path::ExtendedTxn)])
        {
            let want = run(who, path, &settled, &[], sql, &[]).answer;
            for first in SAVEPOINTS {
                let case = format!("{who:?} {path:?} {first:?} {sql}");
                let (core, _g, _, calls) = race(path, &setup).start_as(who.session(), &[REPLACE]);
                let mut c = Client::new(&core, who, path);
                c.begin(first);
                let refused = c.send(sql, || {});
                assert_eq!(code(&refused), "40001", "{case}: {refused}");
                assert!(calls.load(Ordering::SeqCst) >= 1, "{case}: did not wait");
                for next in ["SELECT 1", sql, "ROLLBACK TO a", "SELECT 1"] {
                    let got = c.simple(next);
                    assert_eq!(code(&got), "25P02", "{case}, {next}: {got}");
                }
                assert!(c.simple("ROLLBACK").starts_with("ok"), "{case}");
                c.begin(first);
                assert_eq!(c.send(sql, || {}), want, "{case}");
            }
        }
    }
}

/// ビューへの書き込みは、待つ間に付けられた `CHECK OPTION` にも従う。
#[test]
fn a_check_option_added_while_waiting_applies_to_the_write() {
    let plain = "CREATE VIEW lt AS SELECT id, n FROM src WHERE n < 7";
    let setup = world_then(&[plain, "GRANT SELECT, INSERT, UPDATE ON lt TO act"]);
    let checked =
        "CREATE OR REPLACE VIEW lt AS SELECT id, n FROM src WHERE n < 7 WITH CHECK OPTION";
    let mut wrong = Vec::new();
    for sql in [
        "INSERT INTO lt (id, n) VALUES (9, 9)",
        "UPDATE lt SET n = 9 WHERE id = 1",
    ] {
        for (who, path) in [Who::Granted, Who::Operator, Who::Unbound]
            .into_iter()
            .flat_map(|who| PATHS.map(|path| (who, path)))
        {
            let before = run(who, path, &setup, &[], sql, &[]);
            let got = run(who, path, &setup, &[], sql, &[checked]);
            if code(&before.answer) != "ok" || code(&got.answer) != "44000" || !got.waited {
                wrong.push(format!(
                    "{who:?} {path:?} {sql}: {} / {}",
                    before.answer, got.answer
                ));
            }
        }
    }
    assert_none(&wrong);
}

/// データ変更 CTE はビューを対象にできない。`CHECK OPTION` の有無によらず、占有を待たずに拒否する。
// tracked: #3534
#[test]
fn a_data_modifying_cte_on_a_view_is_rejected_without_waiting() {
    let setup = world_then(&[
        "CREATE VIEW lt AS SELECT id, n FROM src WHERE n < 7 WITH CHECK OPTION",
        "GRANT SELECT, INSERT, UPDATE, DELETE ON lt TO act",
    ]);
    for write in [
        "INSERT INTO lt (id, n) VALUES (9, 9)",
        "UPDATE lt SET n = 9 WHERE id = 1",
        "DELETE FROM lt WHERE id = 1",
        "INSERT INTO sv (id, n) VALUES (9, 9)",
    ] {
        let sql = format!("WITH x AS ({write} RETURNING id) SELECT count(*) FROM d");
        for who in [Who::Granted, Who::Operator, Who::Unbound] {
            for path in PATHS.into_iter().filter(|p| *p != Path::Implicit) {
                let got = run(who, path, &setup, &[], &sql, &[REPLACE]);
                assert_eq!(
                    code(&got.answer),
                    "0A000",
                    "{who:?} {path:?} {sql}: {}",
                    got.answer
                );
                assert!(!got.waited, "{who:?} {path:?} {sql}: waited");
            }
        }
    }
}

/// 同じ Tx の中で自分が変えた定義は、その Tx の文が読む。DDL の後に受け付けない文は `0A000` のまま。
// intentional: docs/design/explicit-transaction.md
#[test]
fn a_definition_changed_by_the_same_transaction_is_used() {
    let setup = world_then(&[]);
    for path in [Path::Txn, Path::ExtendedTxn] {
        for (sql, accepted) in [
            (INSERT, true),
            ("UPDATE d SET n = sv.n FROM sv WHERE sv.id = 6", true),
            ("SELECT nextval('sq'), n FROM sv", false),
            (CTAS, false),
        ] {
            let want = run(Who::Operator, path, &world_then(&[REPLACE]), &[], sql, &[]);
            let (core, _g, _, _) = race(path, &setup).start_as(Who::Operator.session(), &[]);
            let mut c = Client::new(&core, Who::Operator, path);
            c.begin(&[REPLACE]);
            let got = c.simple(sql);
            if accepted {
                assert_eq!(got, want.answer, "{path:?} {sql}");
            } else {
                assert_eq!(code(&got), "0A000", "{path:?} {sql}: {got}");
            }
        }
    }
}

/// 問い合わせの結果から作る表・マテリアライズドビューは、列も行も 1 つの定義から作る。拒否したら何も残らない。
#[test]
fn a_created_relation_has_the_columns_and_rows_of_one_definition() {
    let wider: &[&str] = &["CREATE OR REPLACE VIEW sv AS SELECT id, n, x FROM wd"];
    // 列の数を変えずに、`n` の型を変える。
    let retyped: &[&str] = &[
        "DROP MATERIALIZED VIEW mv",
        "DROP VIEW sv CASCADE",
        "CREATE VIEW sv AS SELECT id, n FROM tx",
    ];
    let setup = world_then(&[
        "CREATE TABLE wd (id BIGINT PRIMARY KEY, n BIGINT, x BIGINT)",
        "INSERT INTO wd (id, n, x) VALUES (6, 6, 7)",
        "CREATE TABLE tx (id BIGINT PRIMARY KEY, n TEXT)",
        "INSERT INTO tx (id, n) VALUES (6, 'six')",
    ]);
    let reads = "SELECT * FROM cr LIMIT 9";
    let mut wrong = Vec::new();
    for (sql, change, expected) in [
        (
            "CREATE TABLE cr AS SELECT * FROM sv",
            wider,
            Response::Succeeds,
        ),
        (
            "CREATE TABLE cr AS SELECT * FROM sv WITH NO DATA",
            wider,
            Response::Succeeds,
        ),
        (
            "CREATE TABLE cr AS SELECT nextval('sq') AS s, n FROM sv",
            retyped,
            Response::Succeeds,
        ),
        (
            "CREATE MATERIALIZED VIEW cr AS SELECT * FROM sv",
            wider,
            Response::Succeeds,
        ),
    ] {
        let changed: Vec<&str> = setup.iter().chain(change).copied().collect();
        for (who, path) in [Who::Operator, Who::Unbound]
            .into_iter()
            .flat_map(|who| PATHS.map(|path| (who, path)))
        {
            let create = |setup: &[&str], changes: &[&str]| {
                let (core, _g, _, _) = race(path, setup).start_as(who.session(), changes);
                let mut c = Client::new(&core, who, path);
                c.begin(&[]);
                let got = c.send(sql, || {});
                if code(&got) == "ok" {
                    c.commit();
                } else {
                    drop(c);
                }
                core.storage.set_sync_hook(None);
                (got, answer(run_as(&core, Who::Operator, reads)))
            };
            let want = create(&changed, &[]);
            let got = create(&setup, change);
            let same = if expected.refused(path) {
                code(&got.0) == "40001" && code(&got.1) == "42P01"
            } else {
                got == want
            };
            if code(&want.1) != "ok" || !same {
                wrong.push(format!("{who:?} {path:?} {sql}: {got:?} / {want:?}"));
            }
        }
    }
    assert_none(&wrong);
}

/// SCHEMA の中のビューも同じ扱いにする。消えたときの文言に、内部の名前を出さない。
#[test]
fn a_view_in_a_schema_is_compared() {
    let setup = world_then(&[
        "INSERT INTO sc.tt (id, n) VALUES (1, 5), (6, 6)",
        "CREATE VIEW sc.w AS SELECT id, n FROM sc.tt",
        "GRANT SELECT ON sc.w TO act",
    ]);
    let mut wrong = Vec::new();
    for sql in [
        "INSERT INTO e (id, n) SELECT id, n FROM sc.w LIMIT 9",
        "SELECT nextval('sq'), n FROM sc.w",
    ] {
        for (change, want) in [
            (
                "CREATE OR REPLACE VIEW sc.w AS SELECT id, n FROM sc.tt",
                "ok",
            ),
            (
                "CREATE OR REPLACE VIEW sc.w AS SELECT id, n FROM sc.tt WHERE n = 6",
                "40001",
            ),
            ("DROP VIEW sc.w", "42P01"),
        ] {
            for who in [Who::Granted, Who::Operator, Who::Unbound] {
                for path in paths(sql).into_iter().filter(|p| *p != Path::Implicit) {
                    let got = run(who, path, &setup, &[], sql, &[change]);
                    if code(&got.answer) != want || got.answer.contains('#') {
                        wrong.push(format!("{who:?} {path:?} {sql} / {change}: {}", got.answer));
                    }
                }
            }
        }
    }
    assert_none(&wrong);
}

/// 今の定義の本文を読む権限が所有者に無ければ拒否する。
#[test]
fn the_latest_definition_is_judged_as_well_as_the_one_that_runs() {
    let setup = world_then(&["ALTER VIEW sv OWNER TO oth"]);
    for path in [Path::Txn, Path::ExtendedTxn] {
        for sql in [
            "SELECT n FROM sv LIMIT 1",
            "SELECT nextval('sq'), n FROM sv",
        ] {
            let (core, _g, _, _) = race(path, &setup).start_as(Who::Granted.session(), &[]);
            let mut c = Client::new(&core, Who::Granted, path);
            c.begin(&[]);
            op(&core, "CREATE OR REPLACE VIEW sv AS SELECT id, n FROM d");
            let got = c.send(sql, || {});
            assert_eq!(code(&got), "42501", "{path:?} {sql}: {got}");
        }
    }
}

/// カーソルは占有を取らない。占有の要る問い合わせは `DECLARE` が受け付けない。
#[test]
fn cursors_never_wait_for_the_writer() {
    let setup = world_then(&[]);
    let mut wrong = Vec::new();
    for who in [Who::Granted, Who::Operator, Who::Unbound] {
        for hold in ["", "WITH HOLD "] {
            for (query, accepted) in [
                ("SELECT n FROM sv", true),
                ("SELECT nextval('sq'), n FROM sv", false),
                ("SELECT n FROM sv FOR UPDATE", false),
                ("SELECT fw()", false),
                ("SELECT fw(), n FROM sv", false),
            ] {
                let (core, _g, _, calls) =
                    race(Path::Txn, &setup).start_as(who.session(), &[REPLACE]);
                let mut c = Client::new(&core, who, Path::Txn);
                c.begin(&[]);
                let declared = c.simple(&format!("DECLARE c CURSOR {hold}FOR {query}"));
                let fetched = c.simple("FETCH ALL FROM c");
                let committed = c.simple("COMMIT");
                let waited = calls.load(Ordering::SeqCst);
                if (code(&declared) == "ok") != accepted || waited != 0 {
                    wrong.push(format!(
                        "{who:?} {hold}{query}: waited={waited} {declared} / {fetched} / {committed}"
                    ));
                }
            }
        }
    }
    assert_none(&wrong);
}

/// 権限を失った文は、定義が変わったことを知らずに `42501` になる。占有を取れない文は `55P03`。
#[test]
fn a_lost_privilege_is_reported_before_the_changed_definition() {
    let owned = world_then(&["ALTER VIEW sv OWNER TO oth"]);
    let setup = world_then(&[]);
    // `act` は `oth` に属するので、ビュー自身の権限を失う形では所有者を変えない。
    // 主体・用意・変更・文。
    type Case<'a> = (Who, &'a [&'a str], &'a [&'a str], &'a [&'a str]);
    let revoked: [Case<'_>; 3] = [
        (
            Who::Granted,
            &setup,
            &["REVOKE SELECT ON sv FROM act", REPLACE],
            &[
                INSERT,
                "SELECT nextval('sq'), n FROM sv",
                COPY,
                "SELECT fw()",
            ],
        ),
        (
            Who::Granted,
            &owned,
            &["REVOKE ALL ON src FROM oth", REPLACE],
            &[INSERT, "SELECT nextval('sq'), n FROM sv", COPY],
        ),
        (
            Who::Operator,
            &owned,
            &["REVOKE ALL ON src FROM oth", REPLACE],
            &[INSERT, COPY, CTAS],
        ),
    ];
    for (who, setup, changes, statements) in revoked {
        for sql in statements {
            for path in paths(sql).into_iter().filter(|p| *p != Path::Implicit) {
                let got = run(who, path, setup, &[], sql, changes);
                assert_eq!(
                    code(&got.answer),
                    "42501",
                    "{who:?} {path:?} {sql}: {}",
                    got.answer
                );
                let only = run(who, path, setup, &[], sql, &changes[..1]);
                assert_eq!(got.answer, only.answer, "{who:?} {path:?} {sql}");
            }
        }
    }

    let (core, _g) = new_core_with("writer-recheck-view-definition-held", None);
    let core = core.with_write_lock_wait(Duration::from_millis(50));
    world(&core);
    setup.iter().for_each(|sql| {
        let mut s = bound(1, true);
        core.load_session_udfs(&ctx("alice"), &mut s).expect("udfs");
        let ran = core.execute_sql_in_session(&ctx("alice"), &mut s, sql);
        ran.unwrap_or_else(|e| panic!("{sql}: {e}"));
    });
    let mut c = Client::new(&core, Who::Granted, Path::Txn);
    c.begin(&[]);
    op(&core, REPLACE);
    let holder = core
        .storage
        .begin_explicit_write_txn_nowait()
        .expect("hold");
    let got = c.send(INSERT, || {});
    assert_eq!(code(&got), "55P03", "{got}");
    drop(holder);
}

/// 関数の本体が読む表の権限が待つ間に変わった文は、行を返さず、経路ごとに決まったコードを返す。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_function_body_returns_no_rows_after_its_privilege_is_revoked() {
    const READ_COMMITTED: &[&str] = &["SET TRANSACTION ISOLATION LEVEL READ COMMITTED"];
    const REPEATABLE: &[&str] = &["SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"];
    const SERIALIZABLE: &[&str] = &["SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"];
    let setup = world_then(&[
        "CREATE TABLE pv (id BIGINT PRIMARY KEY, n BIGINT)",
        "INSERT INTO pv (id, n) VALUES (1, 5), (2, 6)",
        "GRANT SELECT ON pv TO act",
        "CREATE FUNCTION ft() RETURNS BIGINT LANGUAGE plpgsql AS $$ DECLARE v BIGINT; BEGIN SELECT count(*) INTO v FROM pv; RETURN v; END $$",
        "CREATE FUNCTION fs() RETURNS BIGINT LANGUAGE sql AS 'SELECT count(*) FROM pv'",
    ]);
    let mut wrong = Vec::new();
    // 第 2 要素は、明示 Tx の中でのコード（外では、どの文も `42501`）。
    for (sql, in_txn_code) in [
        ("SELECT ft(), nextval('sq')", "40001"),
        ("SELECT fs(), nextval('sq')", "40001"),
        ("SELECT nextval('sq'), ft()", "42501"),
    ] {
        for path in [
            Path::Autocommit,
            Path::Txn,
            Path::Extended,
            Path::ExtendedTxn,
        ] {
            let in_txn = matches!(path, Path::Txn | Path::ExtendedTxn);
            let levels: &[&[&str]] = if in_txn {
                &[&[], READ_COMMITTED, REPEATABLE, SERIALIZABLE]
            } else {
                &[&[]]
            };
            let want = if in_txn { in_txn_code } else { "42501" };
            for first in levels {
                let revoke = ["REVOKE SELECT ON pv FROM act"];
                let got = run(Who::Granted, path, &setup, first, sql, &revoke);
                if code(&got.answer) != want || !got.waited {
                    wrong.push(format!("{path:?} {first:?} {sql}: {}", got.answer));
                }
            }
        }
    }
    assert_none(&wrong);
}

/// 引数を持つ名前つきの文の、ビューの定義が変わった後の Describe・Bind・Execute の応答。公告した列と違えば `0A000`。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_parameterized_statement_survives_a_change_that_keeps_its_columns() {
    let setup = world_then(&[
        "CREATE TYPE mood AS ENUM ('a', 'b')",
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT, u UUID, d DATE, e mood)",
        "CREATE TABLE pt2 (id BIGINT PRIMARY KEY, n BIGINT, u UUID, d DATE, e mood)",
        "CREATE TABLE pt3 (id BIGINT PRIMARY KEY, n TEXT, u UUID, d DATE, e mood)",
        "INSERT INTO pt (id, n, u, d, e) VALUES (1, 11, '00000000-0000-0000-0000-000000000001', '2026-01-01', 'a')",
        "INSERT INTO pt2 (id, n, u, d, e) VALUES (2, 22, '00000000-0000-0000-0000-000000000001', '2026-01-01', 'a')",
        "INSERT INTO pt3 (id, n, u, d, e) VALUES (3, 'x', '00000000-0000-0000-0000-000000000001', '2026-01-01', 'a')",
        "CREATE TABLE pt4 (id BIGINT PRIMARY KEY, n BIGINT, u TEXT, d TEXT, e TEXT)",
        "CREATE TABLE pt5 (id BIGINT PRIMARY KEY, n TEXT, u TEXT, d TEXT, e TEXT)",
        "INSERT INTO pt4 (id, n, u, d, e) VALUES (4, 44, '00000000-0000-0000-0000-000000000001', '2026-01-01', 'a')",
        "INSERT INTO pt5 (id, n, u, d, e) VALUES (5, 'y', '00000000-0000-0000-0000-000000000001', '2026-01-01', 'a')",
        "CREATE VIEW pv AS SELECT id, n, u, d, e FROM pt",
    ]);
    const SAME: &str = "CREATE OR REPLACE VIEW pv AS SELECT id, n, u, d, e FROM pt2";
    type Case<'a> = (
        &'a [&'a str],
        &'a [&'a str],
        Option<&'a str>,
        Option<&'a str>,
    );
    const TO_PT3: [&str; 2] = [
        "DROP VIEW pv",
        "CREATE VIEW pv AS SELECT id, n, u, d, e FROM pt3",
    ];
    const TO_PT4: [&str; 2] = [
        "DROP VIEW pv",
        "CREATE VIEW pv AS SELECT id, n, u, d, e FROM pt4",
    ];
    const TO_PT5: [&str; 2] = [
        "DROP VIEW pv",
        "CREATE VIEW pv AS SELECT id, n, u, d, e FROM pt5",
    ];
    const TO_PT2: [&str; 2] = [
        "DROP VIEW pv",
        "CREATE VIEW pv AS SELECT id, n, u, d, e FROM pt2",
    ];
    // 準備の前の変更・準備の後の変更・bind と実行の結果の行に含まれる値・Describe の結果（`None` は確かめない）。
    let changes: [Case; 10] = [
        (
            &[],
            &[SAME, "ALTER TABLE pt DROP COLUMN n"],
            Some("SignedInteger(22)"),
            None,
        ),
        (&[], &[SAME], Some("SignedInteger(22)"), Some("2")),
        (
            &[],
            &[SAME, "DROP TABLE pt"],
            Some("SignedInteger(22)"),
            None,
        ),
        (&[], &TO_PT3, None, Some("2")),
        (&[], &[], Some("SignedInteger(11)"), Some("2")),
        (&[], &TO_PT4, Some("SignedInteger(44)"), Some("2")),
        (&[], &TO_PT5, None, Some("2")),
        (&TO_PT4, &TO_PT2, Some("SignedInteger(22)"), Some("2")),
        (&TO_PT4, &TO_PT3, None, Some("2")),
        (&TO_PT4, &TO_PT5, None, Some("2")),
    ];
    let values = [
        ("u", "00000000-0000-0000-0000-000000000001"),
        ("d", "2026-01-01"),
        ("e", "a"),
    ];
    let mut wrong = Vec::new();
    for form in [
        "SELECT id, n FROM pv WHERE @ = $1 FOR UPDATE",
        "SELECT nextval('sq'), n FROM pv WHERE @ = $1",
    ] {
        for (column, value) in values {
            let sql = form.replace('@', column);
            for (before, change, row, describes) in changes {
                // 一時表: 無し・準備の前・準備の後。
                for temp in 0..3 {
                    let (core, _g, ..) =
                        race(Path::Extended, &setup).start_as(Who::Unbound.session(), &[]);
                    let mut s = Who::Unbound.session();
                    let mut t = core.new_session_transaction();
                    let create = "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY)";
                    for c in before {
                        op(&core, c);
                    }
                    if temp == 1 {
                        core.execute_sql_in_session(&ctx("alice"), &mut s, create)
                            .expect("temp");
                    }
                    let prepared = core
                        .parse_sql_prepared_with_declared_in_session(&s, &sql, &[])
                        .expect("parse");
                    let prepared = std::sync::Arc::new(prepared);
                    core.describe_prepared_in_txn(&s, &t, &prepared)
                        .expect("describe");
                    if temp == 2 {
                        core.execute_sql_in_session(&ctx("alice"), &mut s, create)
                            .expect("temp");
                    }
                    for c in change {
                        op(&core, c);
                    }
                    let case = format!("{sql} temp={temp} {before:?} {change:?}");
                    let refreshed = core.refresh_prepared_in_txn(&s, &t, &prepared);
                    let Some(row) = row else {
                        match refreshed {
                            Err(e) if e.wire_code() == "0A000" => {}
                            Err(e) => wrong.push(format!("{case}: refresh {e}")),
                            Ok(p) => {
                                let bound = [Some(value.as_bytes().to_vec())];
                                let got =
                                    core.bind_refreshed_in_txn(&s, &t, &p, &bound)
                                        .and_then(|b| {
                                            let a = ctx("alice");
                                            core.execute_prepared_in_txn(&a, &mut s, &mut t, &p, &b)
                                        });
                                wrong.push(format!("{case}: passed {got:?}"));
                            }
                        }
                        continue;
                    };
                    let p = match refreshed {
                        Ok(p) => p,
                        Err(e) => {
                            wrong.push(format!("{case}: refresh {e}"));
                            continue;
                        }
                    };
                    if let Some(expected) = describes {
                        let described = match core.describe_prepared_in_txn(&s, &t, &p) {
                            Ok(c) => c.map_or(0, |c| c.len()).to_string(),
                            Err(e) => e.wire_code().to_string(),
                        };
                        if described != expected {
                            wrong.push(format!("{case}: describe {described}"));
                        }
                    }
                    let bound = [Some(value.as_bytes().to_vec())];
                    let got = core
                        .bind_refreshed_in_txn(&s, &t, &p, &bound)
                        .and_then(|b| {
                            core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &p, &b)
                        });
                    match got {
                        Ok(o) if format!("{o:?}").contains(row) => {}
                        other => wrong.push(format!("{case}: {other:?}")),
                    }
                }
            }
        }
    }
    assert_none(&wrong);
}

/// `$n` を持つ `INSERT ... SELECT` は受理しない。公告列を保存しない入口で準備した文は、行を返すなら `0A000`。
// intentional: docs/design/privilege-check-paths.md
#[test]
fn a_statement_without_announced_columns_is_not_silently_rebound() {
    let setup = world_then(&["CREATE VIEW cv AS SELECT id, n FROM src"]);
    let (core, _g, ..) = race(Path::Extended, &setup).start_as(Who::Unbound.session(), &[]);
    let s = Who::Unbound.session();
    let t = core.new_session_transaction();
    for sql in [
        "INSERT INTO e (id, n) SELECT id, n FROM cv WHERE n = $1",
        "INSERT INTO e (id, n) SELECT id, n FROM cv WHERE n = $1 RETURNING id",
    ] {
        let parsed = core.parse_sql_prepared_with_declared_in_session(&s, sql, &[]);
        assert_eq!(
            parsed.map(|_| ()).expect_err(sql).wire_code(),
            "0A000",
            "{sql}"
        );
    }
    let prepared = core
        .parse_sql_prepared("SELECT id, n FROM cv FOR UPDATE")
        .expect("parse");
    let prepared = std::sync::Arc::new(prepared);
    // 定義が変わらないうちは拒否しない。
    core.refresh_prepared_in_txn(&s, &t, &prepared)
        .expect("unchanged");
    op(
        &core,
        "CREATE OR REPLACE VIEW cv AS SELECT id, n FROM src WHERE n = 6",
    );
    let got = core.refresh_prepared_in_txn(&s, &t, &prepared);
    assert_eq!(
        got.map(|_| ()).expect_err("no baseline").wire_code(),
        "0A000"
    );
}

/// 引数を持つ書き込みの文は、ビューの定義が変わっても結果の列が同じなら成功する。
#[test]
fn a_parameterized_write_succeeds_after_a_change_that_keeps_its_columns() {
    let setup = world_then(&[
        "CREATE TABLE pt (id BIGINT PRIMARY KEY, n BIGINT, u UUID, i VECTOR(3))",
        "CREATE TABLE pt2 (id BIGINT PRIMARY KEY, n BIGINT, u UUID, i VECTOR(3))",
        "INSERT INTO pt (id, n, u, i) VALUES (1, 11, '00000000-0000-0000-0000-000000000001', '[1,2,3]')",
        "INSERT INTO pt2 (id, n, u, i) VALUES (2, 22, '00000000-0000-0000-0000-000000000001', '[1,2,3]')",
        "CREATE TABLE tt (id BIGINT PRIMARY KEY, k BIGINT, x BIGINT)",
        "INSERT INTO tt (id, k, x) VALUES (1, 11, 0), (2, 22, 0)",
        "CREATE VIEW pv AS SELECT id, n, u, i FROM pt",
    ]);
    let uuid = "00000000-0000-0000-0000-000000000001";
    let forms = [
        "UPDATE tt SET x = 1 FROM pv WHERE tt.k = pv.n AND pv.u = $1 RETURNING tt.k",
        "DELETE FROM tt USING pv WHERE tt.k = pv.n AND pv.u = $1 RETURNING tt.k",
    ];
    let mut wrong = Vec::new();
    for sql in forms {
        let (core, _g, ..) = race(Path::Extended, &setup).start_as(Who::Unbound.session(), &[]);
        let mut s = Who::Unbound.session();
        let mut t = core.new_session_transaction();
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&s, sql, &[])
            .map(std::sync::Arc::new);
        let prepared = match prepared {
            Ok(p) => p,
            Err(e) => {
                wrong.push(format!("{sql}: parse {e}"));
                continue;
            }
        };
        op(
            &core,
            "CREATE OR REPLACE VIEW pv AS SELECT id, n, u, i FROM pt2",
        );
        let bound = [Some(uuid.as_bytes().to_vec())];
        let got = core
            .refresh_prepared_in_txn(&s, &t, &prepared)
            .and_then(|p| {
                let b = core.bind_refreshed_in_txn(&s, &t, &p, &bound)?;
                core.execute_prepared_in_txn(&ctx("alice"), &mut s, &mut t, &p, &b)
            });
        match got {
            Ok(o) if format!("{o:?}").contains("SignedInteger(22)") => {}
            other => wrong.push(format!("{sql}: {other:?}")),
        }
    }
    assert_none(&wrong);
}
