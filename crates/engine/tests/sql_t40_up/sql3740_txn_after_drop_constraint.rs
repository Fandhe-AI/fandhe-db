//! 明示トランザクションで `ALTER TABLE ... DROP CONSTRAINT` を積んだ後の参照（Issue #3740。SQL-80 のポインタ。
//! 設計記録: `docs/design/explicit-transaction.md`）の結合テスト。
//!
//! `EngineCore::execute_sql_in_txn`（明示 Tx の production 入口）で、制約の削除が表・列・ビューの名前も
//! ACL・ポリシー・トリガの対応先も変えないため、後続の非 DDL 文が write txn／重ね見のスキーマで受理されること、
//! 外した制約は効かず残る制約は効くこと、`ROLLBACK TO`・`ROLLBACK` で制約が復元すること、他テナントの行が
//! 判定に現れないことを固定する。RENAME との併用は従来どおり `0A000`（受け皿 #3693）。

use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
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

fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_code(core: &EngineCore, tenant: &str, sql: &str) -> &'static str {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .expect_err(sql)
        .wire_code()
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_txn(&ctx("alice"), session, txn, sql)
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx(core, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

fn tx_code<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> &'static str {
    tx(core, session, txn, sql).expect_err(sql).wire_code()
}

fn query_len(out: SqlOutcome) -> usize {
    match out {
        SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("expected Query, got {other:?}"),
    }
}

fn fetch_len(out: SqlOutcome) -> usize {
    match out {
        SqlOutcome::Fetch(r) => r.rows.len(),
        other => panic!("expected Fetch, got {other:?}"),
    }
}

/// 別セッション（autocommit）の SELECT の行数。`Err` は `wire_code`。
fn rows(core: &EngineCore, tenant: &str, sql: &str) -> Result<usize, &'static str> {
    match core.execute_sql_in_session(&ctx(tenant), &mut SessionState::default(), sql) {
        Ok(out) => Ok(query_len(out)),
        Err(e) => Err(e.wire_code()),
    }
}

/// `t(id PK, code UNIQUE `t_code`, n CHECK `t_ck` (n >= 0))` に 2 行。
fn setup(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    auto(
        &core,
        "alice",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER)",
    );
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)",
    );
    auto(
        &core,
        "alice",
        "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 0)",
    );
    for i in 1..=2 {
        auto(
            &core,
            "alice",
            &format!(
                "INSERT INTO t (id, code, n) VALUES ({i}, 'c{i}', {i}) USING OPERATION_ID 'op-{i}'"
            ),
        );
    }
    (core, guard)
}

fn begin(core: &EngineCore) -> (SessionState, SessionTransaction<'_>) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(core, &mut session, &mut txn, "BEGIN");
    (session, txn)
}

#[test]
fn dml_and_select_after_drop_constraint_are_accepted() {
    let (core, _g) = setup("sql3740-accept");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    // 外した CHECK に反する INSERT・UPDATE が通る。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1) USING OPERATION_ID 'x-3'",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "UPDATE t SET n = -5 WHERE id = 1 USING OPERATION_ID 'x-u'",
    );
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t WHERE n < 0")),
        2
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "DELETE FROM t WHERE id = 2 USING OPERATION_ID 'x-d'",
    );
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "TRUNCATE t");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        0
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(t.status(), TransactionStatus::Idle);
    // COMMIT 後も CHECK は外れたまま、UNIQUE は残る。
    auto(
        &core,
        "alice",
        "INSERT INTO t (id, code, n) VALUES (9, 'z', -1) USING OPERATION_ID 'a-9'",
    );
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, code, n) VALUES (10, 'z', 1) USING OPERATION_ID 'a-10'"
        ),
        "23505"
    );
}

#[test]
fn dropped_unique_allows_duplicates_and_remaining_constraints_still_hold() {
    let (core, _g) = setup("sql3740-unique");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    // 残る CHECK は効く。失敗した Tx は Failed。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (4, 'c4', -1) USING OPERATION_ID 'x-4'"
        ),
        "23514"
    );
    assert_eq!(t.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    // ROLLBACK 後は UNIQUE が復元している。
    assert_eq!(
        auto_code(
            &core,
            "alice",
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'y-3'"
        ),
        "23505"
    );
}

#[test]
fn rollback_to_savepoint_restores_unique_after_duplicate_written() {
    let (core, _g) = setup("sql3740-savepoint");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT s0");
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s0");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    // UNIQUE が Tx 内でも復元している。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-5'"
        ),
        "23505"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(2));
}

#[test]
fn re_adding_constraint_detects_duplicates_written_while_dropped() {
    let (core, _g) = setup("sql3740-readd");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) USING OPERATION_ID 'x-3'",
    );
    // 古い索引を信じず、足し直しの検査が重複を見つける。
    assert_eq!(
        tx_code(
            &core,
            &mut s,
            &mut t,
            "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)"
        ),
        "23505"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// 外した制約の名前は関係として引けない（`42P01`。制約の名前は DROP の前から関係名ではない）。DROP の寄与は、制約名を
/// 指す `ON CONFLICT ON CONSTRAINT` の解決（DROP の前は受理、後は DROP を先に確定させた世界と同じ `42704`）で検出する。
#[test]
fn dropped_constraint_name_is_not_a_relation() {
    let (core, _g) = setup("sql3740-name");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    assert_eq!(
        tx_code(&core, &mut s, &mut t, "SELECT id FROM t_ck"),
        "42P01"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    // UNIQUE の索引名: DROP の前・Tx 内の DROP の後・DROP を先に確定させた世界の 3 つの応答を並べる。
    let probe = "SELECT id FROM t_code";
    let (mut s, mut t) = begin(&core);
    let before = tx(&core, &mut s, &mut t, probe)
        .expect_err(probe)
        .to_string();
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    let in_tx = tx(&core, &mut s, &mut t, probe)
        .expect_err(probe)
        .to_string();
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (oracle_core, _g2) = setup("sql3740-name-oracle");
    auto(
        &oracle_core,
        "alice",
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    let (mut s, mut t) = begin(&oracle_core);
    let committed = tx(&oracle_core, &mut s, &mut t, probe)
        .expect_err(probe)
        .to_string();
    tx_ok(&oracle_core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        in_tx, committed,
        "the dropped index name resolves like the committed world"
    );
    assert_eq!(in_tx, "undefined table: t_code");
    // 関係としての応答は DROP の前後で変わらない（制約の索引は関係ではない）ため、DROP の寄与は `ON CONFLICT ON CONSTRAINT`
    // の解決で検出する: DROP の前は受理、DROP の後は DROP を先に確定させた世界と同じ `42704`。
    let upsert =
        "INSERT INTO t (id, code, n) VALUES (3, 'c3', 3) ON CONFLICT ON CONSTRAINT t_code DO NOTHING";
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, upsert);
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "ALTER TABLE t DROP CONSTRAINT t_code",
    );
    let after = tx(&core, &mut s, &mut t, upsert).expect_err(upsert);
    assert_eq!(after.wire_code(), "42704");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    let (mut s, mut t) = begin(&oracle_core);
    let want = tx(&oracle_core, &mut s, &mut t, upsert).expect_err(upsert);
    assert_eq!(after.to_string(), want.to_string());
    tx_ok(&oracle_core, &mut s, &mut t, "ROLLBACK");
    assert_eq!(
        before, in_tx,
        "a constraint name is not a relation before or after the drop"
    );
}

/// `IF EXISTS`・`CASCADE`・`RESTRICT` は DDL の無い autocommit でも `42601`（未対応）で、Tx 内も同じ応答になる。
/// 拒否は印を立てず、Tx は `Failed` になるだけで、`ROLLBACK TO` で DDL の無い状態へ戻れる。構文の対応は #3740 の対象にしない
/// （根拠は docs/design/explicit-transaction.md の「#3740 の実装記録」）。
#[test]
fn drop_constraint_if_exists_cascade_restrict_are_rejected_like_autocommit() {
    let (core, _g) = setup("sql3740-if-exists");
    for sql in [
        "ALTER TABLE t DROP CONSTRAINT IF EXISTS nope",
        "ALTER TABLE t DROP CONSTRAINT IF EXISTS t_ck",
        "ALTER TABLE t DROP CONSTRAINT t_ck CASCADE",
        "ALTER TABLE t DROP CONSTRAINT t_ck RESTRICT",
    ] {
        let auto_err = core
            .execute_sql_in_session(&ctx("alice"), &mut ddl_session(), sql)
            .expect_err(sql)
            .to_string();
        let (mut s, mut t) = begin(&core);
        tx_ok(&core, &mut s, &mut t, "SAVEPOINT s0");
        let tx_err = tx(&core, &mut s, &mut t, sql).expect_err(sql);
        assert_eq!(tx_err.wire_code(), "42601", "{sql}");
        assert_eq!(tx_err.to_string(), auto_err, "{sql}");
        tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s0");
        // 印を立てていない: DDL 済みの Tx で拒否される FETCH が受理される。
        tx_ok(
            &core,
            &mut s,
            &mut t,
            "DECLARE c CURSOR FOR SELECT id FROM t",
        );
        assert_eq!(
            fetch_len(tx_ok(&core, &mut s, &mut t, "FETCH ALL FROM c")),
            2,
            "{sql}"
        );
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
        // 制約はそのまま（外れていない）。
        assert_eq!(
            auto_code(
                &core,
                "alice",
                "INSERT INTO t (id, code, n) VALUES (9, 'c1', 1) USING OPERATION_ID 'ie-9'"
            ),
            "23505",
            "{sql}"
        );
    }
}

// FETCH は DDL を積んだ Tx で固定文言の `0A000`（受け皿 #3533）。印の有無の検出にだけ使う。
// tracked: #3533
#[test]
fn missing_constraint_failure_leaves_no_ddl_mark_after_rollback_to() {
    let (core, _g) = setup("sql3740-missing");
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT s0");
    assert_eq!(
        tx_code(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT nope"),
        "42704"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s0");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    // 失敗した DROP は DDL の印を残さない: DDL 済みの Tx で拒否される FETCH が受理される（陽性対照は次の Tx）。
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "DECLARE c CURSOR FOR SELECT id FROM t",
    );
    assert_eq!(
        fetch_len(tx_ok(&core, &mut s, &mut t, "FETCH ALL FROM c")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    // 陽性対照: 成功した DROP は DDL の印を立てる（同じ FETCH が拒否される）ので、上の受理は印の有無を検出している。
    let (mut s, mut t) = begin(&core);
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "DECLARE c CURSOR FOR SELECT id FROM t",
    );
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    assert_eq!(tx_code(&core, &mut s, &mut t, "FETCH ALL FROM c"), "0A000");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

/// DROP CONSTRAINT 単独は Tx を閉じず（後続の文を受理する）、RENAME は閉じる（`0A000`）。併用した Tx の拒否文言は
/// RENAME 単独と同じで、DROP の寄与はない。RENAME だけを `ROLLBACK TO` で戻せば、残る DROP は閉じない。
// tracked: #3693
#[test]
fn drop_constraint_combined_with_rename_stays_rejected() {
    let (core, _g) = setup("sql3740-rename");
    // 基準: RENAME 単独の拒否文言。
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t RENAME TO t2");
    let alone_err = tx(&core, &mut s, &mut t, "SELECT id FROM t2").expect_err("rename alone");
    assert_eq!(alone_err.wire_code(), "0A000");
    let alone = alone_err.to_string();
    assert_eq!(
        alone,
        "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    // 基準: DROP CONSTRAINT 単独は閉じない。
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    for ddls in [
        [
            "ALTER TABLE t DROP CONSTRAINT t_ck",
            "ALTER TABLE t RENAME TO t2",
        ],
        [
            "ALTER TABLE t RENAME TO t2",
            "ALTER TABLE t2 DROP CONSTRAINT t_ck",
        ],
    ] {
        let (mut s, mut t) = begin(&core);
        for d in ddls {
            tx_ok(&core, &mut s, &mut t, d);
        }
        let err = tx(&core, &mut s, &mut t, "SELECT id FROM t2").expect_err("combined");
        assert_eq!(err.wire_code(), "0A000", "{ddls:?}");
        assert_eq!(
            err.to_string(),
            alone,
            "{ddls:?}: the wording is the RENAME's alone"
        );
        tx_ok(&core, &mut s, &mut t, "ROLLBACK");
    }
    // RENAME だけを戻すと、DROP は閉じないので後続の文を受理する。
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    tx_ok(&core, &mut s, &mut t, "SAVEPOINT s1");
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t RENAME TO t2");
    tx_ok(&core, &mut s, &mut t, "ROLLBACK TO SAVEPOINT s1");
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(&core, &mut s, &mut t, "ROLLBACK");
}

#[test]
fn drop_constraint_does_not_leak_or_touch_other_tenants() {
    let (core, _g) = setup("sql3740-tenant");
    // 表カタログは共有で行だけがテナント別。bob は同じキー・同じ code の行を持つ。
    auto(
        &core,
        "bob",
        "INSERT INTO t (id, code, n) VALUES (1, 'c1', 1) USING OPERATION_ID 'b-1'",
    );
    let (mut s, mut t) = begin(&core);
    tx_ok(&core, &mut s, &mut t, "ALTER TABLE t DROP CONSTRAINT t_ck");
    // alice の件数は bob の行に影響されず、未コミットの内容は他テナントから見えない。
    assert_eq!(
        query_len(tx_ok(&core, &mut s, &mut t, "SELECT id FROM t")),
        2
    );
    tx_ok(
        &core,
        &mut s,
        &mut t,
        "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1) USING OPERATION_ID 'x-3'",
    );
    assert_eq!(rows(&core, "bob", "SELECT id FROM t"), Ok(1));
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(2));
    tx_ok(&core, &mut s, &mut t, "COMMIT");
    assert_eq!(rows(&core, "alice", "SELECT id FROM t"), Ok(3));
    assert_eq!(rows(&core, "bob", "SELECT id FROM t"), Ok(1));
}
