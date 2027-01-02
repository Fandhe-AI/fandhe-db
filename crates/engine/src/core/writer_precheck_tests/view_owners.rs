//! 占有を待つ間に、ビューの所有者の側の権限（所有者・所有者への付与・内側のビューの所有者への付与）が変わったときの
//! テスト（SQL-40・RLS-12・SQL-38 のポインタ。Issue #4693・#4675）。実行者の権限は変わらず、本文を所有者の権限で読めなく
//! なる。所有者相当の実行者（運用者・初期ロール）でも、同じ変更を同じ応答で拒否する。

use super::*;

/// 文を流す主体。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Executor {
    /// ビューに権限を付与されたロール `act`。
    Granted,
    /// 運用者 `op`。
    Operator,
    /// 全権限を持つ初期ロール。
    Initial,
}

const EXECUTORS: [Executor; 3] = [Executor::Granted, Executor::Operator, Executor::Initial];

impl Executor {
    fn session(self) -> SessionState {
        match self {
            Self::Granted => bound(2, false),
            Self::Operator => bound(1, true),
            Self::Initial => {
                let mut s = bound(2, false);
                s.grant_bootstrap_all_privileges();
                s
            }
        }
    }
}

const PATHS: [Path; 5] = [
    Path::Autocommit,
    Path::Txn,
    Path::Extended,
    Path::ExtendedTxn,
    Path::Implicit,
];

/// `ov`（所有者 `oth`）は表 `b` を、`nv`（所有者 `oth`）は `iv`（所有者 `grp`）を通して表 `c` を読む。
const VIEWS: [&str; 20] = [
    "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d (id, n) VALUES (1, 1), (2, 2), (11, 1)",
    "CREATE TABLE b (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO b (id, n) VALUES (11, 5), (12, 6)",
    "CREATE TABLE c (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO c (id, n) VALUES (11, 5), (12, 6)",
    "CREATE VIEW ov AS SELECT id, n FROM b",
    "CREATE VIEW iv AS SELECT id, n FROM c",
    "CREATE VIEW nv AS SELECT id, n FROM iv",
    "GRANT ALL ON b TO oth",
    "GRANT ALL ON c TO grp",
    "ALTER VIEW ov OWNER TO oth",
    "ALTER VIEW iv OWNER TO grp",
    "GRANT ALL ON iv TO oth",
    "ALTER VIEW nv OWNER TO oth",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON d, ov, nv TO act",
    "CREATE MATERIALIZED VIEW mo AS SELECT id, n FROM ov",
    "CREATE MATERIALIZED VIEW mn AS SELECT id, n FROM nv",
    "ALTER MATERIALIZED VIEW mo OWNER TO op",
    "ALTER MATERIALIZED VIEW mn OWNER TO op",
];

/// ビュー `@` を読む文・`@` へ書く文。
const STATEMENTS: [&str; 14] = [
    "INSERT INTO d (id, n) SELECT id, n FROM @ WHERE id = 12",
    "UPDATE d SET n = 5 WHERE id IN (SELECT id FROM @)",
    "DELETE FROM d WHERE id IN (SELECT id FROM @)",
    "UPDATE d SET n = @.n FROM @ WHERE d.id = @.id",
    "DELETE FROM d USING @ WHERE d.id = @.id",
    "MERGE INTO d USING @ ON d.id = @.id WHEN MATCHED THEN UPDATE SET n = @.n",
    "WITH x AS (INSERT INTO d (id, n) VALUES (9, 9) RETURNING id) SELECT n FROM @",
    "SELECT nextval('sq'), n FROM @",
    COPY_TO,
    "INSERT INTO @ (id, n) VALUES (9, 9)",
    "UPDATE @ SET n = 7 WHERE id = 11",
    "DELETE FROM @ WHERE id = 11",
    "MERGE INTO @ USING d ON @.id = d.id WHEN MATCHED THEN UPDATE SET n = d.n",
    "EXPLAIN ANALYZE SELECT nextval('sq'), n FROM @",
];
const COPY_TO: &str = "COPY (SELECT nextval('sq'), n FROM @) TO STDOUT";

/// 本体が占有の後に自分で判定する文。DDL の権限を持つ運用者だけが流せる。
const IN_BODY: [&str; 4] = [
    "CREATE TABLE made AS SELECT id, n FROM @",
    "CREATE MATERIALIZED VIEW made AS SELECT id, n FROM @",
    "REFRESH MATERIALIZED VIEW m@",
    "LOCK TABLE @ IN ROW EXCLUSIVE MODE",
];

/// ビューと、その間に確定する変更と、期待する SQLSTATE。
const CHANGES: [(&str, &[&str], &str); 9] = [
    ("ov", &[], "ok"),
    (
        "ov",
        &["REVOKE ALL ON t FROM oth", "REVOKE ALL ON b FROM grp"],
        "ok",
    ),
    ("ov", &["REVOKE ALL ON b FROM oth"], "42501"),
    ("ov", &["ALTER VIEW ov OWNER TO grp"], "42501"),
    ("nv", &[], "ok"),
    ("nv", &["REVOKE ALL ON c FROM oth"], "ok"),
    ("nv", &["REVOKE ALL ON c FROM grp"], "42501"),
    ("nv", &["ALTER VIEW iv OWNER TO oth"], "42501"),
    ("nv", &["REVOKE ALL ON iv FROM oth"], "42501"),
];

fn race(path: Path, at: SyncPoint) -> Race<'static> {
    Race {
        label: "writer-recheck-view-owner",
        setup: &VIEWS,
        before: &[],
        first: &["SAVEPOINT a"],
        path,
        at,
    }
}

/// `template` の `@` をビューの名前にする（`m@` は、そのビューを読むマテリアライズドビュー）。
fn on(template: &str, view: &str) -> String {
    let short = view.trim_end_matches('v');
    template
        .replace("m@", &format!("m{short}"))
        .replace('@', view)
}

/// 応答の全部を確かめて、期待と違うものを返す。`42501` は、実行者自身の不足と同じ固定文言で、占有を残さない。
fn check(
    executor: Executor,
    path: Path,
    at: SyncPoint,
    sql: &str,
    changes: &[&str],
    want: &str,
) -> Option<String> {
    let race = race(path, at);
    let (core, _g, s, calls) = race.start_as(executor.session(), changes);
    let (got, reached) = race.answer_on(&core, s, &calls, sql);
    let fixed = match want {
        "42501" => got == format!("42501: {}", denied_text()),
        _ => got == want,
    };
    (!reached || !fixed).then(|| {
        format!("{executor:?} {path:?} {at:?} {sql} / {changes:?}: {got} (reached {reached}), want {want}")
    })
}

fn denied_text() -> String {
    crate::sql::allowlist::SqlSurfaceError::RelationPermissionDenied.to_string()
}

fn assert_none(wrong: Vec<String>) {
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// 占有を待つ間に所有者の側の権限が変われば、占有の直後に拒否する。関係しない変更は拒否しない。
#[test]
fn view_bodies_are_checked_again_against_the_owner_after_the_writer() {
    let mut wrong = Vec::new();
    for executor in EXECUTORS {
        for path in PATHS {
            for template in STATEMENTS {
                // `COPY` は専用の入口が実行する（拡張クエリの Bind・複数文の暗黙 Tx を通らない）。
                if template == COPY_TO && !matches!(path, Path::Autocommit | Path::Txn) {
                    continue;
                }
                for (view, changes, want) in CHANGES {
                    // 主体と経路の全部の組で見るのは、所有者の変更と、内側の所有者の取り消しだけにする。
                    let every = want == "42501" && changes != ["REVOKE ALL ON iv FROM oth"];
                    if !every && (executor != Executor::Operator || path == Path::ExtendedTxn) {
                        continue;
                    }
                    let sql = on(template, view);
                    let at = SyncPoint::WriterWaiting;
                    wrong.extend(check(executor, path, at, &sql, changes, want));
                }
            }
        }
    }
    assert_none(wrong);
}

/// `CREATE TABLE AS`・`CREATE MATERIALIZED VIEW`・`REFRESH`・`LOCK TABLE` は、本体が占有の後に同じ判定をする。
#[test]
fn statements_judged_in_their_body_see_the_owner_after_the_writer() {
    let mut wrong = Vec::new();
    for path in [Path::Autocommit, Path::Txn] {
        for template in IN_BODY {
            // `LOCK TABLE` は Tx の中でだけ流せる。
            if template.starts_with("LOCK") && path == Path::Autocommit {
                continue;
            }
            for (view, changes, want) in CHANGES {
                let sql = on(template, view);
                let race = race(path, SyncPoint::WriterWaiting);
                let operator = Executor::Operator.session();
                let (core, _g, s, calls) = race.start_as(operator, changes);
                let (got, reached) = race.answer_on(&core, s, &calls, &sql);
                if !reached || got.split(':').next() != Some(want) {
                    wrong.push(format!("{path:?} {sql} / {changes:?}: {got}, want {want}"));
                }
            }
        }
    }
    assert_none(wrong);
}

/// 所有者相当の主体の文も、ゲートが評価した要求を置く。文が読むビューが待つ間に消えれば、どの経路でも、付与で読む主体と同じ `42P01`。
#[test]
fn a_view_dropped_after_the_gate_is_reported_as_missing_to_every_executor() {
    let mut wrong = Vec::new();
    for executor in EXECUTORS {
        for path in PATHS {
            // 複数文の暗黙 Tx は、解析の前に占有を取るので、占有を待つ間に消す。
            let at = match path {
                Path::Implicit => SyncPoint::WriterWaiting,
                _ => SyncPoint::WriteRequirementRecorded,
            };
            let sql = "INSERT INTO d (id, n) SELECT id, n FROM ov WHERE id = 12";
            let dropped: &[&str] = &["DROP MATERIALIZED VIEW mo", "DROP VIEW ov"];
            let race = race(path, at);
            let (core, _g, s, calls) = race.start_as(executor.session(), dropped);
            let (got, reached) = race.answer_on(&core, s, &calls, sql);
            if !reached || got.split(':').next() != Some("42P01") || !got.contains("ov") {
                wrong.push(format!("{executor:?} {path:?}: {got} (reached {reached})"));
            }
        }
    }
    assert_none(wrong);
}

/// 所有者相当の主体には、解析時と同じく SCHEMA の `USAGE` を求めない。
#[test]
fn schema_usage_is_only_required_of_the_executors_that_needed_it_at_the_gate() {
    for (executor, want) in EXECUTORS.into_iter().zip(["42501", "ok", "ok"]) {
        for path in PATHS {
            let sql = "SELECT nextval('sq'), id FROM sc.v";
            let race = Race {
                setup: &["INSERT INTO sc.t (id) VALUES (1)"],
                ..race(path, SyncPoint::WriterWaiting)
            };
            let changes = &["REVOKE USAGE ON SCHEMA sc FROM act"];
            let (core, _g, s, calls) = race.start_as(executor.session(), changes);
            let (got, reached) = race.answer_on(&core, s, &calls, sql);
            assert!(reached, "{executor:?} {path:?}");
            assert_eq!(
                got.split(':').next(),
                Some(want),
                "{executor:?} {path:?}: {got}"
            );
        }
    }
}

/// 自動コミットのビューへの書き込みは占有を 2 回取る（`INSTEAD OF` のトリガーの確認と、書き込み）。1 回目の判定を、2 回目の
/// 占有には使わない。
#[test]
fn a_view_write_is_checked_for_the_writer_it_writes_with() {
    let mut wrong = Vec::new();
    for executor in EXECUTORS {
        for template in STATEMENTS {
            let writes_view = template.contains("INTO @") || template.starts_with("UPDATE @");
            if !(writes_view || template.starts_with("DELETE FROM @")) || template.contains("MERGE")
            {
                continue;
            }
            for (view, changes, want) in CHANGES {
                let sql = on(template, view);
                let race = race(Path::Autocommit, SyncPoint::WriterWaiting);
                let (core, _g, s, calls) = race.start_as(executor.session(), changes);
                // 1 回目の同期点では反応しない。
                calls.store(usize::MAX, Ordering::SeqCst);
                let (got, _) = race.answer_on(&core, s, &calls, &sql);
                let waited = calls.load(Ordering::SeqCst);
                if waited == 0 || waited == usize::MAX || got.split(':').next() != Some(want) {
                    wrong.push(format!(
                        "{executor:?} {sql} / {changes:?}: {got} (waited {waited}), want {want}"
                    ));
                }
            }
        }
    }
    assert_none(wrong);
}

/// `sv` と、`sv` を読む `nv` は、`oth` がロール `grp` を通して読める表 `a1` の行を返す。
const REPLACEABLE: [&str; 23] = [
    "CREATE TABLE d (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d (id, n) VALUES (1, 1), (2, 2)",
    "CREATE TABLE d3 (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO d3 (id, n) VALUES (1, 100), (2, 200)",
    "CREATE TABLE e (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE TABLE a1 (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO a1 (id, n) VALUES (1, 100)",
    "CREATE TABLE a2 (id BIGINT PRIMARY KEY, n BIGINT)",
    "INSERT INTO a2 (id, n) VALUES (2, 200)",
    "CREATE TABLE a3 (id BIGINT PRIMARY KEY, n BIGINT)",
    "CREATE VIEW sv AS SELECT id, n FROM a1",
    "CREATE VIEW nv AS SELECT id, n FROM sv",
    "GRANT ALL ON a1 TO grp",
    "GRANT grp TO oth",
    "GRANT ALL ON a2, sv TO oth",
    "ALTER VIEW sv OWNER TO oth",
    "ALTER VIEW nv OWNER TO oth",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON d, d3, e, sv, nv TO act",
    "CREATE MATERIALIZED VIEW ms AS SELECT id, n FROM sv",
    "CREATE MATERIALIZED VIEW mn AS SELECT id, n FROM nv",
    "ALTER MATERIALIZED VIEW ms OWNER TO op",
    "ALTER MATERIALIZED VIEW mn OWNER TO op",
    "GRANT UPDATE ON SEQUENCE sq TO act",
];

/// `sv` の本文を、所有者が直接の付与で読める `a2` に替え、前の本文の表は読めなくする。
const REPLACED: [&str; 2] = [
    "CREATE OR REPLACE VIEW sv AS SELECT id, n FROM a2",
    "REVOKE grp FROM oth",
];
/// [`REPLACED`] を、明示 Tx の `BEGIN` の後・文の前に、別のセッションが確定させる。
const REPLACED_AFTER_BEGIN: [&str; 2] = [
    "op: CREATE OR REPLACE VIEW sv AS SELECT id, n FROM a2",
    "op: REVOKE grp FROM oth",
];
/// `sv` の本文を、所有者が読めない `a3` に替える。
const REPLACED_UNREADABLE: [&str; 1] = ["CREATE OR REPLACE VIEW sv AS SELECT id, n FROM a3"];
const UNREADABLE_AFTER_BEGIN: [&str; 1] = ["op: CREATE OR REPLACE VIEW sv AS SELECT id, n FROM a3"];

/// 占有を待つ間に定義が変わった文の応答。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Response {
    Succeeds,
    Refused,
}
use Response::{Refused, Succeeds};

/// ビュー `@` を読む文と、占有を待つ文が実行する本文（自動コミット・明示 Tx）。
const READS: [(&str, Response, Response); 19] = [
    (
        "CREATE TABLE made AS SELECT id, n FROM @",
        Succeeds,
        Succeeds,
    ),
    (
        "CREATE TABLE made AS WITH x AS (SELECT id, n FROM @) SELECT id, n FROM x",
        Succeeds,
        Succeeds,
    ),
    (
        "CREATE MATERIALIZED VIEW made AS SELECT id, n FROM @",
        Succeeds,
        Succeeds,
    ),
    ("REFRESH MATERIALIZED VIEW m@", Succeeds, Succeeds),
    (
        "INSERT INTO e (id, n) SELECT id, n FROM @",
        Refused,
        Refused,
    ),
    (
        "UPDATE d SET n = @.n FROM @ WHERE d.id = @.id",
        Refused,
        Refused,
    ),
    (
        "UPDATE d SET n = 50 WHERE id IN (SELECT id FROM @)",
        Succeeds,
        Succeeds,
    ),
    (
        "DELETE FROM d WHERE id IN (SELECT id FROM @)",
        Succeeds,
        Succeeds,
    ),
    (MERGE_FROM_VIEW, Refused, Refused),
    (SEQUENCE_OVER_SUBQUERY, Succeeds, Refused),
    (SEQUENCE_FROM_VIEW, Refused, Refused),
    (COPY_TO, Succeeds, Refused),
    (LOCK_ROWS, Refused, Refused),
    (
        "WITH x AS (INSERT INTO e (id, n) VALUES (9, 9) RETURNING id) SELECT n FROM @",
        Refused,
        Refused,
    ),
    (
        "EXPLAIN ANALYZE INSERT INTO e (id, n) SELECT id, n FROM @",
        Refused,
        Refused,
    ),
    (
        "INSERT INTO e (id, n) WITH x AS (SELECT id, n FROM @) SELECT id, n FROM x",
        Refused,
        Refused,
    ),
    (MERGE_FROM_SUBQUERY, Refused, Refused),
    (DO_INSERT, Succeeds, Refused),
    (DO_SEQUENCE, Succeeds, Refused),
];
const MERGE_FROM_SUBQUERY: &str =
    "MERGE INTO d USING (SELECT id, n FROM @) s ON d.id = s.id WHEN MATCHED THEN UPDATE SET n = s.n";
const LOCK_ROWS: &str = "SELECT id, n FROM @ FOR UPDATE";
const DO_INSERT: &str = "DO $$ BEGIN INSERT INTO e (id, n) SELECT id, n FROM @; END $$";
const SEQUENCE_OVER_SUBQUERY: &str =
    "SELECT nextval('sq'), n FROM d3 WHERE id IN (SELECT id FROM @)";
const DO_SEQUENCE: &str =
    "DO $$ BEGIN PERFORM nextval('sq') FROM d3 WHERE id IN (SELECT id FROM @); END $$";
const SEQUENCE_FROM_VIEW: &str = "SELECT nextval('sq'), n FROM @";
const MERGE_FROM_VIEW: &str =
    "MERGE INTO d USING @ ON d.id = @.id WHEN MATCHED THEN UPDATE SET n = @.n";

/// `sql` を流して確定し、応答と、書き込み先の行を返す。拒否は `<SQLSTATE>: <文言>`。
fn effect(executor: Executor, race: &Race<'_>, changes: &[&str], sql: &str) -> String {
    let (core, _g, mut s, calls) = race.start_as(executor.session(), changes);
    let mut t = core.new_session_transaction();
    let (answer, reached) = race.detail_in(&core, &mut s, &mut t, &calls, sql);
    assert!(changes.is_empty() || reached, "{sql}: no sync point");
    if !answer.starts_with("ok") {
        return answer;
    }
    if matches!(race.path, Path::Txn | Path::ExtendedTxn) {
        core.execute_sql_in_txn(&ctx("alice"), &mut s, &mut t, "COMMIT")
            .unwrap_or_else(|e| panic!("commit {sql}: {e}"));
    }
    let rows = ["d", "e", "made", "ms", "mn"].map(|table| {
        let sql = format!("SELECT id, n FROM {table} ORDER BY id");
        core.execute_sql_in_session(&ctx("alice"), &mut bound(1, true), &sql)
            .map_or_else(|e| e.wire_code().to_string(), |o| format!("{o:?}"))
    });
    format!("{} {rows:?}", without_times(&answer))
}

/// `EXPLAIN ANALYZE` の応答から、流すたびに変わる時間の値を除く。
fn without_times(answer: &str) -> String {
    let mut parts = answer.split("time_ms: ");
    let head = parts.next().unwrap_or_default().to_string();
    parts.fold(head, |out, part| {
        let rest = part.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        out + "time_ms: " + rest
    })
}

/// DDL の権限を持つ運用者だけが流せる文か。
fn needs_operator(template: &str) -> bool {
    template.starts_with("CREATE") || template.starts_with("REFRESH")
}

/// 占有を取る文は、所有者が読めない本文を実行しない。成功する文は最新の定義で動き、拒否する文は、
/// 控えた本文の権限が無ければ `42501`、権限があっても定義が変わっていれば `40001` にする。
#[test]
fn statements_only_run_view_bodies_the_owner_can_read_after_the_writer() {
    let mut wrong = Vec::new();
    let replaced_before: Vec<&str> = REPLACEABLE.iter().chain(&REPLACED).copied().collect();
    let replaced_readable: Vec<&str> = REPLACEABLE.iter().chain(&REPLACED[..1]).copied().collect();
    let replaced_unreadable: Vec<&str> = REPLACEABLE
        .iter()
        .chain(&REPLACED_UNREADABLE)
        .copied()
        .collect();
    let denied = format!("42501: {}", denied_text());
    for executor in [Executor::Operator, Executor::Granted] {
        for path in [
            Path::Autocommit,
            Path::Extended,
            Path::Txn,
            Path::ExtendedTxn,
        ] {
            let in_txn = matches!(path, Path::Txn | Path::ExtendedTxn);
            for (template, autocommit, explicit) in READS {
                if template == COPY_TO && !matches!(path, Path::Autocommit | Path::Txn)
                    || needs_operator(template) && executor != Executor::Operator
                {
                    continue;
                }
                for view in ["sv", "nv"] {
                    let sql = on(template, view);
                    let run = |setup, changes: &[&str]| {
                        let waiting = Race {
                            setup,
                            first: &[],
                            ..race(path, SyncPoint::WriterWaiting)
                        };
                        effect(executor, &waiting, changes, &sql)
                    };
                    let latest = run(&replaced_before, &[]);
                    assert!(latest.starts_with("ok"), "{sql}: {latest}");
                    // 占有を待つ間に替わった。
                    let want = match if in_txn { explicit } else { autocommit } {
                        Succeeds => &latest,
                        Refused => &denied,
                    };
                    let got = run(&REPLACEABLE, &REPLACED);
                    if got != *want {
                        wrong.push(format!("{executor:?} {path:?} {sql}: {got}, want {want}"));
                    }
                    // 所有者がどちらの本文も読めれば、権限では拒否しない。
                    let got = run(&REPLACEABLE, &REPLACED[..1]);
                    let succeeds = template == MERGE_FROM_VIEW && !in_txn;
                    let want = match if in_txn { explicit } else { autocommit } {
                        _ if succeeds => run(&replaced_readable, &[]),
                        Succeeds => "ok".to_string(),
                        Refused => "40001".to_string(),
                    };
                    if !got.starts_with(&want) {
                        wrong.push(format!("{executor:?} {path:?} {sql} (readable): {got}"));
                    }
                    // 替わった後の本文を所有者が読めない。
                    let got = run(&REPLACEABLE, &REPLACED_UNREADABLE);
                    if got != denied {
                        wrong.push(format!("{executor:?} {path:?} {sql} (unreadable): {got}"));
                    }
                    // 先に確定していても拒否する。
                    let got = run(&replaced_unreadable, &[]);
                    if got != denied {
                        wrong.push(format!("{executor:?} {path:?} {sql} (before): {got}"));
                    }
                }
            }
        }
    }
    assert_none(wrong);
}

/// 明示 Tx の最初の書き込みは、実行する本文を占有の後の権限で判定する。
#[test]
fn bodies_in_an_explicit_transaction_are_checked_after_the_writer() {
    let mut wrong = Vec::new();
    let replaced_before: Vec<&str> = REPLACEABLE.iter().chain(&REPLACED).copied().collect();
    let replaced_unreadable: Vec<&str> = REPLACEABLE
        .iter()
        .chain(&REPLACED_UNREADABLE)
        .copied()
        .collect();
    let denied = format!("42501: {}", denied_text());
    for executor in [Executor::Operator, Executor::Granted] {
        for path in [Path::Txn, Path::ExtendedTxn] {
            // 控えた本文の権限で拒否する文。
            let earlier = match path {
                Path::Txn => vec![MERGE_FROM_VIEW, SEQUENCE_FROM_VIEW, LOCK_ROWS, COPY_TO],
                _ => vec![MERGE_FROM_VIEW],
            };
            for (template, ..) in READS {
                if template == COPY_TO && path != Path::Txn
                    || needs_operator(template) && executor != Executor::Operator
                {
                    continue;
                }
                for view in ["sv", "nv"] {
                    let sql = on(template, view);
                    let run = |setup, first| {
                        let started = Race {
                            setup,
                            first,
                            ..race(path, SyncPoint::WriterWaiting)
                        };
                        effect(executor, &started, &[], &sql)
                    };
                    let want = match earlier.contains(&template) {
                        true => format!("42501: {}", denied_text()),
                        false => run(&replaced_before, &[]),
                    };
                    // 採番する読み取りは、占有を取る前に文の開始時点の定義の版も照合する。ACL を引くロールは、本文を
                    // 所有者が読めれば、`BEGIN` の後の定義の変化で `40001`（Issue #4726）。
                    let changed = executor == Executor::Granted
                        && (template == DO_SEQUENCE
                            || path == Path::Txn && template == SEQUENCE_OVER_SUBQUERY);
                    let want = match changed {
                        true => "40001: could not serialize access due to read/write dependencies among transactions".to_string(),
                        false => want,
                    };
                    let got = run(&REPLACEABLE, &REPLACED_AFTER_BEGIN);
                    if got != want {
                        wrong.push(format!("{executor:?} {path:?} {sql}: {got}, want {want}"));
                    }
                    let got = run(&REPLACEABLE, &REPLACED_AFTER_BEGIN[..1]);
                    let want = match earlier.contains(&template) || changed {
                        true => "40001",
                        false => "ok",
                    };
                    if !got.starts_with(want) {
                        wrong.push(format!("{executor:?} {path:?} {sql} (readable): {got}"));
                    }
                    // 替わった後の本文を所有者が読めなければ、`BEGIN` の後でも、先に確定していても拒否する。
                    for (at, got) in [
                        ("after begin", run(&REPLACEABLE, &UNREADABLE_AFTER_BEGIN)),
                        ("before", run(&replaced_unreadable, &[])),
                    ] {
                        if got != denied {
                            wrong.push(format!("{executor:?} {path:?} {at} {sql}: {got}"));
                        }
                    }
                }
            }
        }
    }
    assert_none(wrong);
}
