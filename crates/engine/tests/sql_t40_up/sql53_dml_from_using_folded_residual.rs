//! 畳み込む source（FROM／USING が 2 表以上、または `JOIN ... ON` の段あり）にまたがる非等値・`OR` を、
//! `UPDATE ... FROM`／`DELETE ... USING` の残余として評価する結合テスト
//! （SQL-53 (b)・RLS-10・RECOVER-10/11・SQL-28。Issue #4367。親 #3534）。
//!
//! 更新・削除される行集合と件数は PG 17 の照合結果（`scripts/pg17_compare/dml_from_folded_residual`）と
//! 同じ期待値で固定する。多重一致は行集合と件数だけを比べる。3 テナント（alice・bob・carol）で、他テナントの
//! Private 行を持つコアと持たないコアの結果が一致すること（他テナントの行を書き換えず、source 側にも
//! 現れない）を、自動コミット・明示 Tx の両方で固定する。
//! ポインタ: `docs/design/update-from-delete-using.md`。

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::join_limits::JoinSizeLimits;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::exec::{Cell, ReturningOutcome};
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

fn build(label: &str, tune: impl FnOnce(EngineCore) -> EngineCore) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    for (name, col) in [("t", "x"), ("s", "v"), ("u", "w")] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("k", ColumnType::Text, false),
                    ColumnDef::new(col, ColumnType::Integer, true),
                ],
            ))
            .expect("create table");
    }
    storage
        .create_table(&TableSchema::new(
            "m",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("k", ColumnType::Text, false),
                ColumnDef::new("tm", ColumnType::Time, true),
                ColumnDef::new("tz", ColumnType::TimestampTz, true),
                ColumnDef::new("iv", ColumnType::Interval, true),
                ColumnDef::new("j", ColumnType::Jsonb, true),
            ],
        ))
        .expect("create table m");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    (tune(core), CleanupGuard(path))
}

fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    build(label, |c| c)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn run(core: &EngineCore, ctx: &PolicyContext, sql: &str) -> Result<String, SqlSurfaceError> {
    core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)
        .map(|o| format!("{o:?}"))
}

fn code(r: Result<String, SqlSurfaceError>) -> String {
    r.expect_err("must be rejected").wire_code().to_string()
}

fn insert(core: &EngineCore, ctx: &PolicyContext, table: &str, id: u64, k: &str, n: i64) {
    let col = match table {
        "t" => "x",
        "s" => "v",
        _ => "w",
    };
    run(
        core,
        ctx,
        &format!(
            "INSERT INTO {table} (id, embedding, k, {col}) VALUES ({id}, '[0.1,0.2]', '{k}', {n})"
        ),
    )
    .expect("insert");
}

/// t: (1,a,10) (2,b,20) (3,c,30)。s: (1,a,100) (2,b,200)。u: (1,a,7) (2,b,8) (3,z,9)。
fn seed(core: &EngineCore, ctx: &PolicyContext) {
    for (id, k, x) in [(1, "a", 10), (2, "b", 20), (3, "c", 30)] {
        insert(core, ctx, "t", id, k, x);
    }
    for (id, k, v) in [(1, "a", 100), (2, "b", 200)] {
        insert(core, ctx, "s", id, k, v);
    }
    for (id, k, w) in [(1, "a", 7), (2, "b", 8), (3, "z", 9)] {
        insert(core, ctx, "u", id, k, w);
    }
}

/// 他テナントの Private 行。漏れれば残余が真になる値（`c` に一致する s・u 行、小さい `w`）にする。
fn seed_other(core: &EngineCore, ctx: &PolicyContext, base: u64) {
    insert(core, ctx, "t", base, "c", 31);
    insert(core, ctx, "t", base + 1, "a", 12);
    insert(core, ctx, "s", base, "c", 300);
    insert(core, ctx, "s", base + 1, "a", 999);
    insert(core, ctx, "u", base, "c", 1);
    insert(core, ctx, "u", base + 1, "a", 1);
}

fn xs(core: &EngineCore, ctx: &PolicyContext) -> Vec<(u64, Option<i64>)> {
    match core
        .execute_sql_in_session(
            ctx,
            &mut SessionState::default(),
            "SELECT id, x FROM t ORDER BY id LIMIT 100",
        )
        .expect("scan t")
    {
        SqlOutcome::Query(r) => r
            .rows
            .iter()
            .map(|row| {
                let id = match row.cells.first() {
                    Some(Cell::Integer(n)) => *n,
                    other => panic!("unexpected id cell {other:?}"),
                };
                let x = match row.cells.get(1) {
                    Some(Cell::SignedInteger(n)) => Some(*n),
                    Some(Cell::Null) => None,
                    other => panic!("unexpected x cell {other:?}"),
                };
                (id, x)
            })
            .collect(),
        other => panic!("expected a query result, got {other:?}"),
    }
}

fn tag(kind: &str, n: u64) -> String {
    match kind {
        "UPD" => format!("Update(UpdateOutcome {{ rows_affected: {n} }})"),
        _ => format!("Delete(DeleteOutcome {{ rows_affected: {n} }})"),
    }
}

fn returning(
    core: &EngineCore,
    ctx: &PolicyContext,
    sql: &str,
) -> Result<ReturningOutcome, SqlSurfaceError> {
    match core.execute_sql_in_session(ctx, &mut SessionState::default(), sql)? {
        SqlOutcome::Returning(r) => Ok(r),
        other => panic!("{sql}: expected Returning, got {other:?}"),
    }
}

fn explicit_one(
    core: &EngineCore,
    ctx: &PolicyContext,
    sql: &str,
    finish: &str,
) -> Result<String, String> {
    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, "BEGIN")
        .expect("begin");
    let out = core
        .execute_sql_in_txn(ctx, &mut session, &mut txn, sql)
        .map(|o| format!("{o:?}"))
        .map_err(|e| e.wire_code().to_string());
    core.execute_sql_in_txn(ctx, &mut session, &mut txn, finish)
        .expect("finish");
    out
}

fn op(sql: &str, id: &str) -> String {
    format!("{sql} USING OPERATION_ID '{id}'")
}

/// (文, 種別, 影響件数, 実行後の t の `(id, x)`)。seed のデータに対する PG 17 照合済みの期待値。
type Case = (&'static str, &'static str, u64, Vec<(u64, Option<i64>)>);

fn cases() -> Vec<Case> {
    let all = |v: [Option<i64>; 3]| -> Vec<(u64, Option<i64>)> {
        v.iter()
            .enumerate()
            .map(|(i, x)| (i as u64 + 1, *x))
            .collect()
    };
    vec![
        // JOIN ON の u と非等値
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w",
            "DEL",
            2,
            vec![(3, Some(30))],
        ),
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x < u.w",
            "DEL",
            0,
            all([Some(10), Some(20), Some(30)]),
        ),
        // カンマ 2 表
        (
            "DELETE FROM t USING s, u WHERE t.k = s.k AND s.k = u.k AND t.x > u.w",
            "DEL",
            2,
            vec![(3, Some(30))],
        ),
        // キー無しの OR
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k OR t.k = u.k",
            "DEL",
            2,
            vec![(3, Some(30))],
        ),
        // AND／OR の混在
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND (t.x < s.v OR t.x > u.w)",
            "DEL",
            2,
            vec![(3, Some(30))],
        ),
        // キー無し非等値の多重一致（定数 SET）
        (
            "UPDATE t SET x = 0 FROM s, u WHERE s.k = u.k AND t.x < s.v AND t.x > u.w",
            "UPD",
            3,
            all([Some(0), Some(0), Some(0)]),
        ),
        // 3 表（自己結合を含む）
        (
            "DELETE FROM t USING s, u, s AS s2 WHERE t.k = s.k AND s.k = u.k AND t.x < s2.v",
            "DEL",
            2,
            vec![(3, Some(30))],
        ),
        // 数値リテラルと IS NULL を含む OR
        (
            "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND (t.x < u.w OR u.w IS NULL OR t.x > 25)",
            "DEL",
            0,
            all([Some(10), Some(20), Some(30)]),
        ),
        // SET が source の値を読む（一意に当たる形）
        (
            "UPDATE t SET x = u.w FROM s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w",
            "UPD",
            2,
            all([Some(7), Some(8), Some(30)]),
        ),
    ]
}

// ---- 1. PG 17 一致 ----

/// 畳み込み source にまたがる非等値・`OR` の件数と更新・削除後の行集合が PG 17 の照合結果と一致する。
/// autocommit と明示 Tx（COMMIT）で同じになる。
#[test]
fn folded_residual_matches_pg17_row_sets_and_tags() {
    let alice = ctx("alice");
    for (sql, kind, n, rows) in cases() {
        for explicit in [false, true] {
            let (core, _g) = new_core("sql53-fr-pg17");
            seed(&core, &alice);
            let out = if explicit {
                explicit_one(&core, &alice, sql, "COMMIT").unwrap_or_else(|e| panic!("{sql}: {e}"))
            } else {
                run(&core, &alice, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
            };
            assert_eq!(out, tag(kind, n), "{sql}");
            assert_eq!(xs(&core, &alice), rows, "{sql}");
        }
    }
}

/// 明示 Tx の ROLLBACK は破棄し、同じ Tx 内で書いた行は読める。
#[test]
fn explicit_transaction_rolls_back_and_reads_own_writes() {
    let alice = ctx("alice");
    let sql = "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w";
    let (core, _g) = new_core("sql53-fr-tx");
    seed(&core, &alice);
    assert_eq!(
        explicit_one(&core, &alice, sql, "ROLLBACK").expect("rollback"),
        tag("DEL", 2)
    );
    assert_eq!(xs(&core, &alice).len(), 3);

    let mut session = SessionState::default();
    let mut txn = core.new_session_transaction();
    for s in ["BEGIN", sql] {
        core.execute_sql_in_txn(&alice, &mut session, &mut txn, s)
            .expect("stmt");
    }
    // 同じ Tx 内の 2 文目は 1 文目の削除を読む（残りの c は s に一致しないので 0 件）。
    let again = core
        .execute_sql_in_txn(&alice, &mut session, &mut txn, sql)
        .map(|o| format!("{o:?}"))
        .expect("again");
    assert_eq!(again, tag("DEL", 0));
    core.execute_sql_in_txn(&alice, &mut session, &mut txn, "COMMIT")
        .expect("commit");
    assert_eq!(xs(&core, &alice), vec![(3, Some(30))]);
}

/// LEFT JOIN の NULL 補完行: `IS NULL` は真、比較は偽（PG 17 と同じ）。
#[test]
fn left_join_null_extended_rows_follow_three_valued_logic() {
    let alice = ctx("alice");
    for (sql, want, rest) in [
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND (u.w IS NULL OR t.x < u.w)",
            1u64,
            vec![(1, Some(10)), (2, Some(20))],
        ),
        (
            "DELETE FROM t USING s LEFT JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x < u.w",
            0,
            vec![(1, Some(10)), (2, Some(20)), (3, Some(30))],
        ),
    ] {
        let (core, _g) = new_core("sql53-fr-left");
        seed(&core, &alice);
        insert(&core, &alice, "s", 3, "c", 300);
        assert_eq!(run(&core, &alice, sql).expect(sql), tag("DEL", want), "{sql}");
        assert_eq!(xs(&core, &alice), rest, "{sql}");
    }
}

/// TIME・TIMESTAMPTZ・INTERVAL・JSONB の畳み込み source 列を残余で `IS [NOT] NULL` 比較できる。
#[test]
fn time_family_and_jsonb_columns_are_usable_in_the_residual() {
    let alice = ctx("alice");
    for col in ["tm", "tz", "iv", "j"] {
        for pred in ["IS NULL", "IS NOT NULL"] {
            let (core, _g) = new_core("sql53-fr-types");
            seed(&core, &alice);
            for ins in [
                "INSERT INTO m (id, embedding, k, tm, tz, iv, j) VALUES (1, '[0.1,0.2]', 'a', '01:02:03', \
                 '2026-01-02 00:00:00Z', '1 day', '{\"a\": 1}')",
                "INSERT INTO m (id, embedding, k, tm, tz, iv, j) VALUES (2, '[0.1,0.2]', 'b', NULL, NULL, NULL, NULL)",
            ] {
                run(&core, &alice, ins).expect("insert m");
            }
            let sql = format!(
                "DELETE FROM t USING m, u WHERE t.k = m.k AND m.k = u.k AND (t.x = 1 OR m.{col} {pred})"
            );
            // m1（a）は列が非 NULL、m2（b）は NULL。t.x = 1 は常に偽。
            let out = run(&core, &alice, &sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            assert_eq!(out, tag("DEL", 1), "{sql}");
            let left: Vec<u64> = xs(&core, &alice).iter().map(|r| r.0).collect();
            let gone = if pred == "IS NULL" { 2 } else { 1 };
            assert!(!left.contains(&gone), "{sql}: {left:?}");
        }
    }
}

// ---- 2. 決定性・台帳・上限 ----

/// 多重一致でも、新しい 2 つのコアで同じ結果になる（SET が source の値を読む形を含む）。
#[test]
fn multi_match_is_deterministic_across_cores() {
    let alice = ctx("alice");
    let sql = "UPDATE t SET x = s.v FROM s, u WHERE s.k = u.k AND t.x < s.v AND t.x > u.w";
    let mut outs = Vec::new();
    for _ in 0..2 {
        let (core, _g) = new_core("sql53-fr-det");
        seed(&core, &alice);
        let out = run(&core, &alice, sql).expect("update");
        outs.push((out, xs(&core, &alice)));
    }
    assert_eq!(outs[0], outs[1]);
    assert_eq!(outs[0].0, tag("UPD", 3));
}

/// 同じ op id の再送は `23505`。拒否された文は op id を消費しない。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn ledger_resend_is_rejected_and_rejection_does_not_consume_the_op_id() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-fr-ledger");
    seed(&core, &alice);
    let ok = "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w";
    let bad = "DELETE FROM t USING s, u WHERE t.k = s.k AND t.x < u.id";
    assert_eq!(code(run(&core, &alice, &op(bad, "fr-1"))), "0A000");
    assert_eq!(
        run(&core, &alice, &op(ok, "fr-1")).expect("ok"),
        tag("DEL", 2)
    );
    assert_eq!(code(run(&core, &alice, &op(ok, "fr-1"))), "23505");
}

/// 一致ペア数が上限を超えると `54000` で副作用が無い。上限内なら成功する。
#[test]
fn pair_limit_rejects_with_54000_and_no_side_effects() {
    let alice = ctx("alice");
    let sql = "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k OR t.k = u.k";
    let (core, _g) = build("sql53-fr-lim", |c| {
        c.with_join_limits(JoinSizeLimits::new(3, 100_000, 1))
    });
    seed(&core, &alice);
    let before = xs(&core, &alice);
    assert_eq!(code(run(&core, &alice, sql)), "54000");
    assert_eq!(before, xs(&core, &alice));
    let (core, _g) = build("sql53-fr-lim-ok", |c| {
        c.with_join_limits(JoinSizeLimits::new(3, 100_000, 100_000))
    });
    seed(&core, &alice);
    assert_eq!(run(&core, &alice, sql).expect("ok"), tag("DEL", 2));
}

/// RETURNING は残余を通った行だけを返す。
#[test]
fn returning_lists_only_rows_passing_the_residual() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-fr-ret");
    seed(&core, &alice);
    let r = returning(
        &core,
        &alice,
        "UPDATE t SET x = 1 FROM s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w AND t.x < 15 \
         RETURNING t.id, u.w",
    )
    .expect("returning");
    assert_eq!(r.rows_affected, 1);
    let rows: Vec<Vec<Cell>> = r.result.rows.iter().map(|r| r.cells.clone()).collect();
    assert_eq!(rows, vec![vec![Cell::Integer(1), Cell::SignedInteger(7)]]);
}

// ---- 3. 3 テナントの RLS ----

const RLS_STMTS: [(&str, &str); 4] = [
    (
        "UPD",
        "UPDATE t SET x = 0 FROM s JOIN u ON s.k = u.k WHERE t.k = s.k AND t.x > u.w",
    ),
    (
        "DEL",
        "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k OR t.k = u.k",
    ),
    (
        "UPD",
        "UPDATE t SET x = 0 FROM s, u WHERE s.k = u.k AND t.k = s.k AND (t.x > u.w OR u.w IS NULL)",
    ),
    (
        "DEL",
        "DELETE FROM t USING s, u, s AS s2 WHERE t.k = s.k AND s.k = u.k AND t.x < s2.v",
    ),
];

/// bob・carol の Private 行（s・u・自己結合の各 source 位置に一致しうる値）が alice の件数・行・RETURNING に
/// 影響せず、bob・carol の行は変わらない。
#[test]
fn other_tenants_private_rows_never_match_or_change() {
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    for (kind, sql) in RLS_STMTS {
        for explicit in [false, true] {
            let (clean, _g1) = new_core("sql53-fr-rls-clean");
            seed(&clean, &alice);
            let (noisy, _g2) = new_core("sql53-fr-rls-noisy");
            seed(&noisy, &alice);
            seed_other(&noisy, &bob, 100);
            seed_other(&noisy, &carol, 200);
            let (bob_before, carol_before) = (xs(&noisy, &bob), xs(&noisy, &carol));
            let run_one = |core: &EngineCore| {
                if explicit {
                    explicit_one(core, &alice, sql, "COMMIT").unwrap_or_else(|e| panic!("{e}"))
                } else {
                    run(core, &alice, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
                }
            };
            assert_eq!(run_one(&clean), run_one(&noisy), "{sql}");
            assert_eq!(xs(&clean, &alice), xs(&noisy, &alice), "{sql} ({kind})");
            assert_eq!(bob_before, xs(&noisy, &bob), "{sql}");
            assert_eq!(carol_before, xs(&noisy, &carol), "{sql}");
        }
    }
}

/// RETURNING に他テナントの値は出ない。
#[test]
fn returning_never_exposes_other_tenants_values() {
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    let sql = "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k OR t.k = u.k \
               RETURNING t.id, s.v, u.w";
    let (clean, _g1) = new_core("sql53-fr-rrls-clean");
    seed(&clean, &alice);
    let (noisy, _g2) = new_core("sql53-fr-rrls-noisy");
    seed(&noisy, &alice);
    seed_other(&noisy, &bob, 100);
    seed_other(&noisy, &carol, 200);
    let a = returning(&clean, &alice, sql).expect("clean");
    let b = returning(&noisy, &alice, sql).expect("noisy");
    assert_eq!(a.rows_affected, b.rows_affected);
    assert_eq!(
        format!("{:?}", a.result.rows),
        format!("{:?}", b.result.rows)
    );
}

/// 他テナントしか持たない表が source の途中にあると 0 件（成功の no-op）で、エラーにも件数にも出ない。
#[test]
fn table_owned_only_by_other_tenants_yields_zero_rows() {
    let (alice, bob, carol) = (ctx("alice"), ctx("bob"), ctx("carol"));
    for (kind, sql) in RLS_STMTS {
        let (core, _g) = new_core("sql53-fr-onlyother");
        for (id, k, x) in [(1, "a", 10), (2, "b", 20), (3, "c", 30)] {
            insert(&core, &alice, "t", id, k, x);
        }
        for (id, k, v) in [(1, "a", 100), (2, "b", 200)] {
            insert(&core, &alice, "s", id, k, v);
        }
        seed_other(&core, &bob, 100);
        seed_other(&core, &carol, 200);
        let before = xs(&core, &alice);
        let out = run(&core, &alice, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(out, tag(kind, 0), "{sql}");
        assert_eq!(before, xs(&core, &alice), "{sql}");
    }
}

// ---- 4. Describe・EXPLAIN・fail-closed ----

/// 受理形は Describe も通り、拒否形は Execute と同じ SQLSTATE になる。
#[test]
fn describe_and_execute_agree_on_folded_residual_forms() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-fr-describe");
    seed(&core, &alice);
    let session = SessionState::default();
    for (sql, _, _, _) in cases() {
        let parsed = core.parse_sql(sql).expect("parse");
        core.describe_parsed_in_session(&session, &parsed)
            .unwrap_or_else(|e| panic!("describe failed for {sql}: {e:?}"));
    }
    for sql in [
        "DELETE FROM t USING s, u WHERE t.x < u.id",
        "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k OR s.id = 1",
        "DELETE FROM t USING s, u WHERE t.embedding < u.embedding",
    ] {
        let parsed = core.parse_sql(sql).expect("parse");
        let d = match core.describe_parsed_in_session(&session, &parsed) {
            Ok(v) => panic!("expected an error for {sql}, got {v:?}"),
            Err(e) => e.wire_code().to_string(),
        };
        assert_eq!(d, code(run(&core, &alice, sql)), "{sql}");
    }
}

/// 畳み込み＋残余の EXPLAIN は成功し、行を変えない。
#[test]
fn explain_of_folded_residual_succeeds_without_changing_rows() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-fr-explain");
    seed(&core, &alice);
    let before = xs(&core, &alice);
    for (sql, _, _, _) in cases() {
        run(&core, &alice, &format!("EXPLAIN {sql}"))
            .unwrap_or_else(|e| panic!("EXPLAIN {sql}: {e:?}"));
    }
    assert_eq!(before, xs(&core, &alice));
}

/// 残余が source の疑似列 `id`・VECTOR 列を参照する形は、畳み込み source でも `0A000` で行は変わらない。
// intentional: docs/design/update-from-delete-using.md
#[test]
fn folded_residual_on_pseudo_id_or_vector_fails_closed() {
    let alice = ctx("alice");
    let (core, _g) = new_core("sql53-fr-reject");
    seed(&core, &alice);
    let before = xs(&core, &alice);
    for sql in [
        "DELETE FROM t USING s, u WHERE t.k = s.k AND t.x < u.id",
        "DELETE FROM t USING s JOIN u ON s.k = u.k WHERE t.k = s.k AND (t.x = 1 OR s.id = 2)",
        "DELETE FROM t USING s, u WHERE t.k = s.k AND t.embedding < u.embedding",
        "DELETE FROM t USING s, u WHERE t.k = s.k AND (t.x = 1 OR u.embedding IS NULL)",
    ] {
        assert_eq!(code(run(&core, &alice, sql)), "0A000", "{sql}");
        assert_eq!(before, xs(&core, &alice), "{sql}");
    }
}
