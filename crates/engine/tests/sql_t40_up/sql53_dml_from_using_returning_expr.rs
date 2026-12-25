//! `UPDATE ... FROM`／`DELETE ... USING` の `RETURNING` の式が FROM／USING 側の列を参照する形
//! （SQL-53・SQL-21・RLS-10、Issue #3557）の受け入れテスト。
//!
//! 契約: 値は UPDATE が更新後・DELETE が削除前の対象行と、一致した source 行から決まる。列名・型は
//! Describe と Execute で一致し、名前解決の失敗（`42702`・`42703`・`42P01`）は書き込み前に返る。
//! 他テナントの Private な行は式の入力にも結果の件数にも現れない。
//! ポインタ: `docs/design/sql-returning.md`・`docs/design/update-from-delete-using.md`。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ColumnMeta, ReturningOutcome};
use engine::sql::mode::SessionState;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "t",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("x", ColumnType::Integer, true),
            ],
        ))
        .expect("create t");
    storage
        .create_table(&TableSchema::new(
            "s",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("v", ColumnType::Integer, true),
            ],
        ))
        .expect("create s");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<String, SqlSurfaceError> {
    core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)
        .map(|o| format!("{o:?}"))
}

fn returning(
    core: &EngineCore,
    ctx: &PolicyContext,
    sql: &str,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    match core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)? {
        engine::sql::SqlOutcome::Returning(r) => Ok(r),
        other => panic!("{sql}: expected Returning, got {other:?}"),
    }
}

fn insert(core: &EngineCore, ctx: &PolicyContext, table: &str, id: u64, k: &str, n: i64) {
    let col = if table == "t" { "x" } else { "v" };
    run(
        core,
        ctx,
        &format!(
            "INSERT INTO {table} (id, embedding, k, {col}) VALUES ({id}, '[0.1,0.2]', '{k}', {n})"
        ),
    )
    .expect("insert");
}

/// t: (1,a,10) (2,b,20) (3,c,30)。s: (1,a,100) (2,b,200)。
fn seed(core: &EngineCore, ctx: &PolicyContext) {
    for (id, k, x) in [(1, "a", 10), (2, "b", 20), (3, "c", 30)] {
        insert(core, ctx, "t", id, k, x);
    }
    for (id, k, v) in [(1, "a", 100), (2, "b", 200)] {
        insert(core, ctx, "s", id, k, v);
    }
}

fn xs(core: &EngineCore, ctx: &PolicyContext) -> String {
    run(core, ctx, "SELECT id, x FROM t ORDER BY id LIMIT 100").expect("scan")
}

fn names(r: &ReturningOutcome) -> Vec<String> {
    r.result
        .columns
        .iter()
        .map(|c| match c {
            ColumnMeta::Id => "id".to_string(),
            ColumnMeta::Scalar { name, .. }
            | ColumnMeta::Computed { name, .. }
            | ColumnMeta::AliasedId { name } => name.clone(),
            other => panic!("unexpected column {other:?}"),
        })
        .collect()
}

fn rows(r: &ReturningOutcome) -> Vec<Vec<Cell>> {
    r.result.rows.iter().map(|r| r.cells.clone()).collect()
}

fn int(n: i64) -> Cell {
    Cell::SignedInteger(n)
}

fn text(s: &str) -> Cell {
    Cell::Text(s.to_string())
}

/// UPDATE・DELETE の双方で、FROM／USING 側の列を式の中で参照できる。列名は PG の既定名
/// （関数名・`?column?`・キャスト元の列名）か `AS` 別名で、合成名を含まない。
#[test]
fn expressions_over_source_columns_are_returned() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-upd");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s WHERE t.k = s.k \
         RETURNING lower(s.k), s.v + 1, v + 1, s.k::text, t.x + s.v AS tot, s.*",
    )
    .expect("update");
    assert_eq!(r.rows_affected, 2);
    assert_eq!(
        names(&r),
        vec![
            "lower",
            "?column?",
            "?column?",
            "k",
            "tot",
            "id",
            "embedding",
            "k",
            "v"
        ]
    );
    for n in names(&r) {
        assert!(!n.contains('\0'), "{n:?}");
    }
    let first: Vec<Cell> = rows(&r)[0][..5].to_vec();
    assert_eq!(
        first,
        vec![text("a"), int(101), int(101), text("a"), int(101)]
    );
    let second: Vec<Cell> = rows(&r)[1][..5].to_vec();
    assert_eq!(
        second,
        vec![text("b"), int(201), int(201), text("b"), int(201)]
    );

    let (core, _g) = new_core("sql53-retx-del");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "DELETE FROM t USING s WHERE t.k = s.k RETURNING upper(s.k) AS u, t.x + s.v AS tot;",
    )
    .expect("delete");
    assert_eq!(names(&r), vec!["u", "tot"]);
    assert_eq!(
        rows(&r),
        vec![vec![text("A"), int(110)], vec![text("B"), int(220)]]
    );
}

/// 宣言的 UDF（セッション内の定義）も、FROM 側の列を引数にできる。
#[test]
fn session_udf_accepts_source_columns() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-udf");
    seed(&core, &alice);
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&alice, &mut session, "CREATE FUNCTION twice(a) AS a + a")
        .expect("create function");
    let out = core
        .execute_sql_in_session(
            &alice,
            &mut session,
            "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING twice(s.v) AS d",
        )
        .expect("update");
    let engine::sql::SqlOutcome::Returning(r) = out else {
        panic!("expected Returning");
    };
    assert_eq!(
        rows(&r),
        vec![vec![Cell::Float(200.0)], vec![Cell::Float(400.0)]]
    );
}

/// 2 表以上・JOIN 段・自己結合・外部結合の NULL 補完側のいずれでも式が評価できる。
#[test]
fn expressions_work_over_folded_sources() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-fold");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s AS a, s AS b WHERE t.k = a.k AND a.k = b.k \
         RETURNING a.v + b.v AS sum2",
    )
    .expect("self join");
    assert_eq!(rows(&r), vec![vec![int(200)], vec![int(400)]]);

    let (core, _g) = new_core("sql53-retx-left");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "DELETE FROM t USING s AS a LEFT JOIN s AS b ON a.k = b.k AND b.k = 'b' \
         WHERE t.k = a.k RETURNING coalesce(b.v, 0) AS bv, b.v + 1 AS nx, a.v",
    )
    .expect("left join");
    assert_eq!(
        rows(&r),
        vec![
            vec![int(0), Cell::Null, int(100)],
            vec![int(200), int(201), int(200)]
        ]
    );
}

/// Describe の列メタは Execute と一致し、明示 Tx の ROLLBACK で書き込みは巻き戻る。
#[test]
fn describe_agrees_with_execute_and_rolls_back() {
    let alice = ctx("alice");
    let sql = "UPDATE t SET x = s.v FROM s WHERE t.k = s.k RETURNING lower(s.k), s.v + 1 AS w";
    let (core, _g) = new_core("sql53-retx-desc");
    seed(&core, &alice);
    let before = xs(&core, &alice);
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(&alice, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let out = core
        .execute_sql_in_txn(&alice, &mut session, &mut txn, sql)
        .expect("txn");
    core.execute_sql_in_txn(&alice, &mut session, &mut txn, "ROLLBACK")
        .expect("rollback");
    assert_eq!(before, xs(&core, &alice));
    let engine::sql::SqlOutcome::Returning(in_txn) = out else {
        panic!("expected Returning");
    };
    let auto = returning(&core, &alice, sql).expect("auto");
    assert_eq!(in_txn, auto);
    let parsed = core.parse_sql(sql).expect("parse");
    let meta = core
        .describe_parsed_in_session(&SessionState::default(), &parsed)
        .expect("describe")
        .expect("columns");
    assert_eq!(meta, auto.result.columns);
}

/// 名前解決の失敗は PG と同じ SQLSTATE で、書き込み前に返る。
#[test]
fn name_resolution_errors_match_postgres_codes() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-names");
    seed(&core, &alice);
    let before = xs(&core, &alice);
    for (sql, code) in [
        (
            "DELETE FROM t USING s WHERE t.k = s.k RETURNING upper(k)",
            "42702",
        ),
        (
            "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.nope + 1",
            "42703",
        ),
        (
            "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING z.k || 'x'",
            "42P01",
        ),
        // 別名を付けた表は元の表名では修飾できない。
        (
            "UPDATE t SET x = 1 FROM s AS q WHERE t.k = q.k RETURNING s.v + 1",
            "42P01",
        ),
        // 型エラーも書き込み前。
        (
            "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.k + 1",
            "42883",
        ),
    ] {
        let err = run(&core, &alice, sql).expect_err(sql);
        assert_eq!(err.wire_code(), code, "{sql}");
        assert!(!err.client_message().contains('\0'), "{sql}");
    }
    assert_eq!(before, xs(&core, &alice));
}

/// 評価時エラーは書き込みも台帳も残さない（同じ operation_id で正常な文を実行できる）。
#[test]
fn runtime_error_leaves_no_side_effects_and_no_ledger_entry() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-rt");
    seed(&core, &alice);
    let before = xs(&core, &alice);
    let err = run(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.v / 0 USING OPERATION_ID 'rt-1'",
    )
    .expect_err("division by zero");
    assert_eq!(err.wire_code(), "22012");
    assert_eq!(before, xs(&core, &alice));
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.v + 1 USING OPERATION_ID 'rt-1'",
    )
    .expect("same op id is reusable");
    assert_eq!(r.rows_affected, 2);
}

/// source の疑似列 `id` は式から参照できる（Issue #4362）。UPDATE FROM・DELETE USING とも BIGINT。
#[test]
fn source_pseudo_id_is_accepted_in_expressions() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-sid");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.id + 1 AS n",
    )
    .expect("update from");
    assert_eq!(names(&r), vec!["n".to_string()]);
    let mut got = rows(&r);
    got.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(got, vec![vec![int(2)], vec![int(3)]]);
    let r = returning(
        &core,
        &alice,
        "DELETE FROM t USING s WHERE t.k = s.k RETURNING s.id * 2",
    )
    .expect("delete using");
    let mut got = rows(&r);
    got.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(got, vec![vec![int(2)], vec![int(4)]]);
}

/// 写像できない型（VECTOR 列）の式参照は束縛段で `0A000`。台帳を消費しない。
// VECTOR 列を式で参照する RETURNING の拒否
// tracked: #4588
#[test]
fn source_vector_inputs_fail_closed() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-retx-rej");
    seed(&core, &alice);
    let expr = "vector_dims(s.embedding)";
    let before = xs(&core, &alice);
    let sql = format!(
        "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING {expr} USING OPERATION_ID 'rej-0'"
    );
    let err = run(&core, &alice, &sql).expect_err(&sql);
    assert_eq!(err.wire_code(), "0A000", "{sql}");
    assert_eq!(before, xs(&core, &alice));
    let ok = "UPDATE t SET x = 1 FROM s WHERE t.k = s.k RETURNING s.v USING OPERATION_ID 'rej-0'";
    returning(&core, &alice, ok).expect("op id was not consumed");
}

/// RLS-10: 3 テナントで、他テナントの Private な source 行は式の結果にも件数にも現れず、
/// 他テナントの対象行も返らず変わらない。
#[test]
fn other_tenants_rows_never_reach_expressions() {
    let (core, _g) = new_core("sql53-retx-rls");
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    insert(&core, &alice, "t", 1, "a", 10);
    insert(&core, &alice, "s", 1, "a", 100);
    insert(&core, &bob, "t", 1, "a", 20);
    insert(&core, &bob, "s", 1, "a", 7777);
    insert(&core, &carol, "t", 1, "a", 30);
    let bob_before = xs(&core, &bob);
    let carol_before = xs(&core, &carol);
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 5 FROM s WHERE t.k = s.k RETURNING s.v + 1 AS w, t.x + s.v AS tot",
    )
    .expect("alice");
    assert_eq!(r.rows_affected, 1);
    assert_eq!(rows(&r), vec![vec![int(101), int(105)]]);
    assert_eq!(bob_before, xs(&core, &bob));
    assert_eq!(carol_before, xs(&core, &carol));
    let r = returning(
        &core,
        &carol,
        "DELETE FROM t USING s WHERE t.k = s.k RETURNING s.v + 1",
    )
    .expect("carol");
    assert_eq!(r.rows_affected, 0);
    assert!(r.result.rows.is_empty());
    assert_eq!(carol_before, xs(&core, &carol));
}
