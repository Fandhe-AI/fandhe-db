//! 同じ Tx で消した関係の名前を、SERIAL・IDENTITY の暗黙 SEQUENCE の自動命名が取り直す形
//! （SQL-80・Issue #3741・#3785。設計記録: `docs/design/explicit-transaction.md` の「#3741 の実装記録」「#3785 の実装記録」）の
//! 結合テスト。
//!
//! `DROP VIEW`・`DROP TABLE`・`DROP INDEX` を積んだ Tx（`dropped`）で、`CREATE TABLE` の SERIAL・IDENTITY と
//! `ALTER TABLE ADD COLUMN` の SERIAL・IDENTITY が自動命名した SEQUENCE が消した名前と一致しても、後続の非 DDL 文は
//! `recreated` として write txn 側の ACL・解決で受理し、同じ DDL を確定させた世界（DDL を積まない Tx）と一致する。
//! 名前が重ならない形・UNIQUE／PRIMARY KEY の自動名（関係の名前空間に載らない）も受理のまま固定する。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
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

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn setup(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 応答の要約。成功は件数、失敗は `wire_code` と `client_message`（文言まで比較する）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resp {
    /// 件数（SELECT の行数・UPDATE・DELETE の影響行数）。
    Ok(u64),
    /// 上以外の成功（コマンドの結果の Debug 表記。DDL・INSERT・TRUNCATE のタグ）。
    Done(String),
    Err(&'static str, String),
}

const STRICT: &str = "0A000";

fn summarize(r: Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> Resp {
    match r {
        Ok(SqlOutcome::Query(q)) => Resp::Ok(q.rows.len() as u64),
        Ok(SqlOutcome::Update(u)) => Resp::Ok(u.rows_affected),
        Ok(SqlOutcome::Delete(d)) => Resp::Ok(d.rows_affected),
        Ok(SqlOutcome::Returning(r)) => Resp::Ok(r.rows_affected),
        Ok(o) => Resp::Done(format!("{o:?}")),
        Err(e) => Resp::Err(e.wire_code(), e.client_message()),
    }
}

fn run<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Resp {
    summarize(core.execute_sql_in_txn(&ctx("alice"), session, txn, sql))
}

/// 自動コミットでの 1 文（別セッション）。
fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Resp {
    summarize(core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql))
}

fn is_ok(r: &Resp) -> bool {
    matches!(r, Resp::Ok(_) | Resp::Done(_))
}

fn seed(core: &EngineCore) {
    for table in ["t", "u"] {
        setup(
            core,
            "alice",
            &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, body TEXT)"),
        );
        for (tenant, base) in [("alice", 10u64), ("bob", 20), ("carol", 30)] {
            for i in 0..2 {
                let id = base + i;
                setup(
                    core,
                    tenant,
                    &format!(
                        "INSERT INTO {table} (id, body) VALUES ({id}, 'x') USING OPERATION_ID 'op-{table}-{tenant}-{id}'"
                    ),
                );
            }
        }
    }
}

/// 確定済みの「消される側」の関係を作る（`name` は自動命名と重なる名前）。
fn make_victim(core: &EngineCore, kind: &str, name: &str) {
    let sql = match kind {
        "view" => format!("CREATE VIEW {name} AS SELECT id, body FROM t"),
        "table" => format!("CREATE TABLE {name} (id BIGINT PRIMARY KEY, body TEXT)"),
        "index" => format!("CREATE INDEX {name} ON t (body)"),
        other => panic!("{other}"),
    };
    setup(core, "alice", &sql);
}

fn drop_sql(kind: &str, name: &str) -> String {
    match kind {
        "view" => format!("DROP VIEW {name}"),
        "table" => format!("DROP TABLE {name}"),
        "index" => format!("DROP INDEX {name}"),
        other => panic!("{other}"),
    }
}

/// 後続の非 DDL 文（無関係の表・旧名・新しい表宛て）。
const FOLLOW: &[&str] = &[
    "SELECT id FROM u",
    "SELECT id FROM t",
    "INSERT INTO u (id, body) VALUES (99, 'x')",
    "UPDATE u SET body = 'y' WHERE id = 10",
    "DELETE FROM u WHERE id = 10",
    "TRUNCATE u",
    "SELECT id FROM x",
];

/// fixture（`seed` ＋ 消される側）を作り、Tx で「DROP → `create` の各文 → `follow`」を流す。DDL 側の応答と
/// 後続文の応答を返す。Tx は ROLLBACK で閉じる。
fn after(
    label: &str,
    kind: &str,
    name: &str,
    precreate: &[&str],
    create: &[&str],
    follow: &str,
) -> (Vec<Resp>, Resp) {
    let (core, _g) = new_core(&format!("sql3741-{label}"));
    seed(&core);
    for p in precreate {
        setup(&core, "alice", p);
    }
    make_victim(&core, kind, name);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    let mut rs = vec![run(&core, &mut session, &mut txn, &drop_sql(kind, name))];
    for c in create {
        rs.push(run(&core, &mut session, &mut txn, c));
    }
    let f = run(&core, &mut session, &mut txn, follow);
    run(&core, &mut session, &mut txn, "ROLLBACK");
    (rs, f)
}

/// `after` と同じ fixture・DDL を autocommit で確定させた世界で、DDL を積まない Tx から `follow` を流した応答。
fn world_after(
    label: &str,
    kind: &str,
    name: &str,
    precreate: &[&str],
    create: &[&str],
    follow: &str,
) -> Resp {
    let (core, _g) = new_core(&format!("sql3741-w-{label}"));
    seed(&core);
    for p in precreate {
        setup(&core, "alice", p);
    }
    make_victim(&core, kind, name);
    setup(&core, "alice", &drop_sql(kind, name));
    for c in create {
        setup(&core, "alice", c);
    }
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    let f = run(&core, &mut session, &mut txn, follow);
    run(&core, &mut session, &mut txn, "ROLLBACK");
    f
}

#[test]
fn create_table_serial_reusing_a_dropped_name_matches_the_autocommit_world() {
    for kind in ["view", "table", "index"] {
        for (cname, create) in [
            ("serial", "CREATE TABLE x (n SERIAL PRIMARY KEY, body TEXT)"),
            (
                "identity-always",
                "CREATE TABLE x (n BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, body TEXT)",
            ),
            (
                "identity-default",
                "CREATE TABLE x (n BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, body TEXT)",
            ),
        ] {
            for f in FOLLOW {
                let (rs, got) = after(
                    &format!("ct-{kind}-{cname}"),
                    kind,
                    "x_n_seq",
                    &[],
                    &[create],
                    f,
                );
                assert!(rs.iter().all(is_ok), "{kind} {cname}: {rs:?}");
                let want = world_after(
                    &format!("ct-{kind}-{cname}"),
                    kind,
                    "x_n_seq",
                    &[],
                    &[create],
                    f,
                );
                assert!(!matches!(got, Resp::Err(STRICT, _)), "{kind} {cname}: {f}");
                assert_eq!(got, want, "{kind} {cname}: {f}");
            }
        }
    }
}

#[test]
fn add_column_serial_reusing_a_dropped_name_matches_the_autocommit_world() {
    for kind in ["view", "table", "index"] {
        for add in [
            "ALTER TABLE x ADD COLUMN n SERIAL",
            "ALTER TABLE x ADD COLUMN n BIGINT GENERATED ALWAYS AS IDENTITY",
            "ALTER TABLE x ADD COLUMN n BIGINT GENERATED BY DEFAULT AS IDENTITY",
            "ALTER TABLE x ADD COLUMN k INT, ADD COLUMN n SERIAL",
        ] {
            let (rs, got) = after(
                &format!("ac-{kind}"),
                kind,
                "x_n_seq",
                &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
                &[add],
                "SELECT id FROM u",
            );
            assert!(rs.iter().all(is_ok), "{kind} {add}: {rs:?}");
            let want = world_after(
                &format!("ac-{kind}"),
                kind,
                "x_n_seq",
                &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
                &[add],
                "SELECT id FROM u",
            );
            assert_eq!(got, want, "{kind} {add}");
            assert_eq!(got, Resp::Ok(2), "{kind} {add}");
        }
    }
}

/// 同じ `ALTER TABLE` で DEFAULT が消える・差し替わる複数アクション（`DROP DEFAULT`・`SET DEFAULT`）でも、
/// 暗黙 SEQUENCE は残るため名前の取り直しを検出する（所有者で引く）。
#[test]
fn add_column_serial_with_default_changed_in_same_statement_matches_the_autocommit_world() {
    for kind in ["view", "table", "index"] {
        for add in [
            "ALTER TABLE x ADD COLUMN n SERIAL, ALTER COLUMN n DROP DEFAULT",
            "ALTER TABLE x ADD COLUMN n SERIAL, ALTER COLUMN n SET DEFAULT 1",
        ] {
            let (rs, got) = after(
                &format!("acd-{kind}"),
                kind,
                "x_n_seq",
                &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
                &[add],
                "SELECT id FROM u",
            );
            assert!(rs.iter().all(is_ok), "{kind} {add}: {rs:?}");
            let want = world_after(
                &format!("acd-{kind}"),
                kind,
                "x_n_seq",
                &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
                &[add],
                "SELECT id FROM u",
            );
            assert_eq!(got, want, "{kind} {add}");
            assert_eq!(got, Resp::Ok(2), "{kind} {add}");
        }
    }
}

const DROP_VIEW_DONE: &str = "DropView(DropViewOutcome { skipped: false, cascaded: [] })";
const CREATE_TABLE_DONE: &str = "CreateTable(CreateTableOutcome)";
const ALTER_UNIQUE_DONE: &str = "AlterTable(AlterTableOutcome { table_name: \"x\", action: AddConstraint { constraint_name: \"x_body_key\" } })";
const ALTER_ADD_COLUMN_DONE: &str =
    "AlterTable(AlterTableOutcome { table_name: \"x\", action: AddColumn { column_name: \"n\" } })";
const DROP_INDEX_DONE: &str = "DropIndex(DropIndexOutcome { skipped: false })";
const CREATE_INDEX_DONE: &str = "CreateIndex(CreateIndexOutcome)";
const INSERT_DONE: &str = "Insert(InsertOutcome { rows_affected: 1, incremental: None })";
const TRUNCATE_DONE: &str = "Truncate(TruncateOutcome { cascaded: [] })";

fn done(s: &str) -> Resp {
    Resp::Done(s.to_string())
}

/// 受理のまま通る形の後続文の応答（`FOLLOW` の並びと同じ。最後の `SELECT id FROM x` は新しい表の形で変わる）。
fn accepted_follow(x: Resp) -> Vec<Resp> {
    vec![
        Resp::Ok(2),
        Resp::Ok(2),
        done(INSERT_DONE),
        Resp::Ok(1),
        Resp::Ok(1),
        done(TRUNCATE_DONE),
        x,
    ]
}

/// 名前が重ならない SERIAL・IDENTITY、UNIQUE・PRIMARY KEY の自動名が消した名前と一致する形、`dropped` でない
/// Tx は受理のまま（拒否を広げない）。DDL の応答・後続文の行数・タグ・新しい表の SELECT を絶対値で固定する。
#[test]
fn non_overlapping_or_non_relation_auto_names_stay_accepted() {
    let no_id = Resp::Err("42703", "column does not exist: id".into());
    // (消す名前, 取り直す DDL, 事前の DDL, DDL 側の期待, 新しい表への `SELECT id FROM x` の期待)
    type Case<'a> = (&'a str, &'a str, &'a [&'a str], Vec<Resp>, Resp);
    let cases: Vec<Case<'_>> = vec![
        // 名前が重ならない SERIAL・IDENTITY。
        (
            "other_view",
            "CREATE TABLE x (n SERIAL PRIMARY KEY)",
            &[],
            vec![done(DROP_VIEW_DONE), done(CREATE_TABLE_DONE)],
            no_id.clone(),
        ),
        (
            "other_view",
            "CREATE TABLE x (n BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
            &[],
            vec![done(DROP_VIEW_DONE), done(CREATE_TABLE_DONE)],
            no_id,
        ),
        // UNIQUE・PRIMARY KEY の自動名は関係の名前空間に載らない。
        (
            "x_pkey",
            "CREATE TABLE x (id BIGINT PRIMARY KEY)",
            &[],
            vec![done(DROP_VIEW_DONE), done(CREATE_TABLE_DONE)],
            Resp::Ok(0),
        ),
        (
            "x_id_key",
            "CREATE TABLE x (id BIGINT UNIQUE)",
            &[],
            vec![done(DROP_VIEW_DONE), done(CREATE_TABLE_DONE)],
            Resp::Ok(0),
        ),
        (
            "x_body_key",
            "ALTER TABLE x ADD UNIQUE (body)",
            &["CREATE TABLE x (id BIGINT, body TEXT)"],
            vec![done(DROP_VIEW_DONE), done(ALTER_UNIQUE_DONE)],
            Resp::Ok(0),
        ),
        // 採番列を足さない ADD COLUMN。
        (
            "x_n_seq",
            "ALTER TABLE x ADD COLUMN n INT",
            &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
            vec![done(DROP_VIEW_DONE), done(ALTER_ADD_COLUMN_DONE)],
            Resp::Ok(0),
        ),
    ];
    for (i, (name, create, pre, ddl_expect, x_expect)) in cases.iter().enumerate() {
        for (j, f) in FOLLOW.iter().enumerate() {
            let (rs, got) = after(&format!("acc-{i}"), "view", name, pre, &[create], f);
            assert_eq!(&rs, ddl_expect, "{create}");
            assert_eq!(got, accepted_follow(x_expect.clone())[j], "{create} / {f}");
        }
    }
}

/// `DROP INDEX i` → `CREATE INDEX i` は常に受理（DDL の応答と、後続文の行数）。
#[test]
fn drop_index_then_create_index_with_same_name_is_accepted() {
    let (core, _g) = new_core("sql3741-idx");
    seed(&core);
    make_victim(&core, "index", "i");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    for (sql, want) in [
        ("DROP INDEX i", done(DROP_INDEX_DONE)),
        ("CREATE INDEX i ON t (body)", done(CREATE_INDEX_DONE)),
        ("SELECT id FROM u", Resp::Ok(2)),
    ] {
        assert_eq!(run(&core, &mut session, &mut txn, sql), want, "{sql}");
    }
    run(&core, &mut session, &mut txn, "ROLLBACK");
}

/// まだ在る確定済みビューと同名の候補は `seq1` へ逃げるため重ならず、受理のまま。
#[test]
fn live_view_with_candidate_name_is_not_a_reuse() {
    let (core, _g) = new_core("sql3741-live");
    seed(&core);
    make_victim(&core, "view", "x_n_seq");
    setup(&core, "alice", "CREATE VIEW gone AS SELECT id FROM t");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    for (sql, want) in [
        ("DROP VIEW gone", done(DROP_VIEW_DONE)),
        (
            "CREATE TABLE x (n SERIAL PRIMARY KEY)",
            done(CREATE_TABLE_DONE),
        ),
        ("SELECT id FROM u", Resp::Ok(2)),
    ] {
        assert_eq!(run(&core, &mut session, &mut txn, sql), want, "{sql}");
    }
    run(&core, &mut session, &mut txn, "ROLLBACK");
}

/// `dropped` でない Tx（取り直しだけ）は受理のまま。
#[test]
fn create_only_transaction_is_accepted() {
    let (core, _g) = new_core("sql3741-nodrop");
    seed(&core);
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    for (sql, want) in [
        (
            "CREATE TABLE x (n SERIAL PRIMARY KEY)",
            done(CREATE_TABLE_DONE),
        ),
        ("SELECT id FROM u", Resp::Ok(2)),
    ] {
        assert_eq!(run(&core, &mut session, &mut txn, sql), want, "{sql}");
    }
    run(&core, &mut session, &mut txn, "ROLLBACK");
}

/// ROLLBACK TO の巻き戻し: 取り直しの前後どちらの SAVEPOINT へ戻っても、後続文は受理される。前の SAVEPOINT へ戻すと取り直しが巻き戻る。
#[test]
fn savepoint_rollback_restores_or_keeps_the_recreated_mark() {
    let (core, _g) = new_core("sql3741-savepoint");
    seed(&core);
    make_victim(&core, "view", "x_n_seq");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "DROP VIEW x_n_seq"
    )));
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "SAVEPOINT before"
    )));
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE x (n SERIAL PRIMARY KEY)"
    )));
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "SAVEPOINT after"
    )));
    assert_eq!(
        run(&core, &mut session, &mut txn, "SELECT id FROM u"),
        Resp::Ok(2)
    );
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "ROLLBACK TO after"
    )));
    assert_eq!(
        run(&core, &mut session, &mut txn, "SELECT id FROM u"),
        Resp::Ok(2)
    );
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "ROLLBACK TO before"
    )));
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "SELECT id FROM u"
    )));
    // 戻した後の積み直しでも受理される。
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE x (n SERIAL PRIMARY KEY)"
    )));
    assert_eq!(
        run(&core, &mut session, &mut txn, "SELECT id FROM u"),
        Resp::Ok(2)
    );
    run(&core, &mut session, &mut txn, "ROLLBACK");
}

/// ROLLBACK 後は旧ビューが全テナントで元のまま見え、COMMIT 後は新しい表・旧ビューの消滅が autocommit の世界と一致する。
#[test]
fn rollback_keeps_old_view_and_commit_matches_autocommit_world() {
    let (core, _g) = new_core("sql3741-commit");
    seed(&core);
    make_victim(&core, "view", "x_n_seq");
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "DROP VIEW x_n_seq"
    )));
    assert!(is_ok(&run(
        &core,
        &mut session,
        &mut txn,
        "CREATE TABLE x (n SERIAL PRIMARY KEY)"
    )));
    // 未コミットの変更は別セッション・他テナントから見えない。
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            auto(&core, tenant, "SELECT id FROM x_n_seq"),
            Resp::Ok(2),
            "{tenant} uncommitted"
        );
    }
    run(&core, &mut session, &mut txn, "ROLLBACK");
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            auto(&core, tenant, "SELECT id FROM x_n_seq"),
            Resp::Ok(2),
            "{tenant}"
        );
    }
    // COMMIT。基準は同じ DDL を自動コミットで確定した世界。
    let mut txn = core.new_session_transaction();
    run(&core, &mut session, &mut txn, "BEGIN");
    for (sql, want) in [
        ("DROP VIEW x_n_seq", done(DROP_VIEW_DONE)),
        (
            "CREATE TABLE x (n SERIAL PRIMARY KEY)",
            done(CREATE_TABLE_DONE),
        ),
    ] {
        assert_eq!(run(&core, &mut session, &mut txn, sql), want, "{sql}");
    }
    assert_eq!(run(&core, &mut session, &mut txn, "COMMIT"), done("Commit"));
    let (base, _g2) = new_core("sql3741-commit-base");
    seed(&base);
    make_victim(&base, "view", "x_n_seq");
    setup(&base, "alice", "DROP VIEW x_n_seq");
    setup(&base, "alice", "CREATE TABLE x (n SERIAL PRIMARY KEY)");
    for tenant in ["alice", "bob", "carol"] {
        // COMMIT の後の応答は基準世界と同じで、値は絶対値でも固定する（旧ビューは消え、新しい表は空）。
        for (q, want) in [
            (
                "SELECT id FROM x_n_seq",
                Resp::Err("42P01", "undefined table: x_n_seq".into()),
            ),
            ("SELECT n FROM x", Resp::Ok(0)),
            ("SELECT id FROM u", Resp::Ok(2)),
            (
                "INSERT INTO x (n) VALUES (1) USING OPERATION_ID 'op-x-1'",
                done(INSERT_DONE),
            ),
        ] {
            let got = auto(&core, tenant, q);
            assert_eq!(got, auto(&base, tenant, q), "{tenant}: {q}");
            assert_eq!(got, want, "{tenant}: {q}");
        }
    }
}

/// 他テナントの SCHEMA に同名オブジェクトが在っても、alice の判定・応答は変わらない（越境しない）。
#[test]
fn other_tenant_objects_do_not_change_the_verdict() {
    for hidden in [false, true] {
        let (core, _g) = new_core(&format!("sql3741-tenant-{hidden}"));
        seed(&core);
        make_victim(&core, "view", "x_n_seq");
        if hidden {
            for q in [
                "CREATE SCHEMA hidden",
                "CREATE TABLE hidden.x (id BIGINT)",
                "CREATE VIEW hidden.x_n_seq AS SELECT id FROM hidden.x",
            ] {
                setup(&core, "bob", q);
            }
        }
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        run(&core, &mut session, &mut txn, "BEGIN");
        for sql in ["DROP VIEW x_n_seq", "CREATE TABLE x (n SERIAL PRIMARY KEY)"] {
            assert!(is_ok(&run(&core, &mut session, &mut txn, sql)), "{sql}");
        }
        assert_eq!(
            run(&core, &mut session, &mut txn, "SELECT id FROM u"),
            Resp::Ok(2),
            "hidden={hidden}"
        );
        run(&core, &mut session, &mut txn, "ROLLBACK");
    }
}
