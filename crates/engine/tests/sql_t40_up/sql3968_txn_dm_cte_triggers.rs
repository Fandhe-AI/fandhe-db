//! DDL を積んだ明示 Tx のデータ変更 CTE（`WITH d AS (INSERT|UPDATE|DELETE ...) SELECT ...`。簡易クエリ）の副文の
//! トリガ発火の結合テスト（Issue #3968。SQL-63・SQL-80・TABLE-45 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の #3968 の実装記録）。
//!
//! 副文は単独の DML と同じフォーム関数を共有 write txn で通るため、トリガの計画・本体・子表の走査は write txn を読む。
//! オラクルは「同じ DDL を自動コミットで先に確定させた世界の、DDL なしの Tx」で、(1) 行列（トリガ × 副文の形）の全組み合わせが
//! 結果・Tx 内の観測・終端後の観測まで一致すること、(2) 発火の件数・順序・行の値が絶対値と一致すること、(3) 比較対象も
//! 拒否する組み合わせは同じ SQLSTATE・文言で拒否され部分適用が無いこと、(4) 巻き戻し・中断・テナント越境、を固定する。
//! 残る拒否（removed・SCHEMA・guarded）は固定文言の `0A000` のままで、受け皿を注記で付ける。

use std::cell::Cell;
use std::rc::Rc;

use engine::core::EngineCore;
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, InterruptReason, InterruptScope,
};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::sql3737_common::brief;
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

fn run<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), session, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

fn tx<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> String {
    brief(&run(core, "alice", session, txn, sql))
}

fn tx_ok<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) {
    run(core, "alice", session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

fn auto_as(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) -> String {
    brief(&core.execute_sql_in_session(&ctx(tenant), session, sql))
}

fn auto_ok(core: &EngineCore, tenant: &str, session: &mut SessionState, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// Tx に積む DDL（トリガの対象表とは無関係な公開表 `t` への列追加）。
const ADD_EXTRA: &str = "ALTER TABLE t ADD COLUMN extra TEXT";
const CREATE_N: &str = "CREATE TABLE n (id BIGINT PRIMARY KEY)";
const DROP_JUNK: &str = "DROP TABLE junk";
const ADD_CHECK: &str = "ALTER TABLE t ADD CHECK (id > 0)";

const FUNCS: &[&str] = &[
    "CREATE FUNCTION rec() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, 0); IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$",
    "CREATE FUNCTION recs() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, 0); RETURN NULL; END $$",
    "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.w := NEW.w + 100; RETURN NEW; END $$",
    "CREATE FUNCTION nullit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, 0); RETURN NULL; END $$",
];

/// 世界の下ごしらえ（`tenant` の自動コミット）。トリガは SCHEMA `s` 配下の表にだけ置ける。`audit` は公開表。
fn world(core: &EngineCore, tenant: &str, public: bool, action: &str, triggers: &[&str]) {
    let mut s = ddl_session();
    let child =
        format!("CREATE TABLE s.c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.p {action})");
    let public_ddl = [
        "CREATE TABLE audit (tg TEXT, op TEXT, o BIGINT)",
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)",
        "CREATE TABLE junk (id BIGINT PRIMARY KEY)",
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 's-t1'",
    ];
    if public {
        for sql in public_ddl {
            auto_ok(core, tenant, &mut s, sql);
        }
    }
    for sql in [
        "CREATE SCHEMA s",
        "CREATE TABLE s.tt (id BIGINT PRIMARY KEY, body TEXT, w BIGINT)",
        "CREATE TABLE s.p (id BIGINT PRIMARY KEY, v TEXT)",
        child.as_str(),
        "INSERT INTO s.tt (id, body, w) VALUES (1, 'orig', 1) USING OPERATION_ID 's-tt1'",
        "INSERT INTO s.tt (id, body, w) VALUES (2, 'two', 2) USING OPERATION_ID 's-tt2'",
        "INSERT INTO s.p (id, v) VALUES (1, 'pv') USING OPERATION_ID 's-p1'",
        "INSERT INTO s.c (id, pid) VALUES (1, 1) USING OPERATION_ID 's-c1'",
    ] {
        auto_ok(core, tenant, &mut s, sql);
    }
    for f in FUNCS {
        auto_ok(core, tenant, &mut s, f);
    }
    for t in triggers {
        auto_ok(core, tenant, &mut s, t);
    }
}

const PROBES: &[&str] = &[
    "SELECT tg, op, o FROM audit",
    "SELECT id, body, w FROM s.tt ORDER BY id",
    "SELECT id, v FROM s.p ORDER BY id",
    "SELECT id, pid FROM s.c ORDER BY id",
];

/// 1 つの世界で `sql` を 1 文流した観測（文の結果・Tx 内の probe・COMMIT 後の probe）。`committed` が真なら DDL を先に確定する。
/// 文が失敗したときは Tx を ROLLBACK し、終端後の probe だけを並べる。
fn observe(
    label: &str,
    committed: bool,
    ddl: &str,
    action: &str,
    triggers: &[&str],
    sql: &str,
) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql3968-{label}-{committed}"));
    world(&core, "alice", true, action, triggers);
    let mut s = ddl_session();
    if committed {
        auto_ok(&core, "alice", &mut s, ddl);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    if !committed {
        tx_ok(&core, &mut s, &mut txn, ddl);
    }
    let mut out = vec![tx(&core, &mut s, &mut txn, sql)];
    if out[0].contains(": ") && out[0].chars().next().is_some_and(|c| c.is_ascii_digit()) {
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    } else {
        for p in PROBES {
            out.push(tx(&core, &mut s, &mut txn, p));
        }
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
    }
    for p in PROBES {
        out.push(auto_as(&core, "alice", &mut s, p));
    }
    out
}

/// 観測の要約。失敗は `E<SQLSTATE>`、成功は Tx 内の `audit` の行数。
fn sig(obs: &[String]) -> String {
    let head = &obs[0];
    if head.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        let code: String = head.chars().take(5).collect();
        return format!("E{code}");
    }
    let audit = &obs[1];
    let n = if audit == "ROWS []" {
        0
    } else {
        audit.matches(';').count() + 1
    };
    n.to_string()
}

fn trg(name: &str, timing: &str, ev: &str, tbl: &str, level: &str, f: &str) -> String {
    format!("CREATE TRIGGER {name} {timing} {ev} ON {tbl} FOR EACH {level} EXECUTE FUNCTION {f}()")
}

fn wrap(b: &str) -> String {
    format!("WITH d AS ({b}) SELECT id FROM d LIMIT 10")
}

fn wrap_read(b: &str) -> String {
    format!("WITH d AS ({b}) SELECT id FROM s.tt ORDER BY id LIMIT 10")
}

/// 副文の形（ラベル, 文）。`RETURNING` の有無・主クエリが参照形か実表を読む形か・起点の表・副文の数を振る。
fn bodies() -> Vec<(&'static str, String)> {
    vec![
        ("ins", wrap("INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1) RETURNING id, w")),
        ("ins-read", wrap_read("INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1)")),
        ("ups-nothing", wrap("INSERT INTO s.tt (id, body, w) VALUES (1, 'n', 1) ON CONFLICT (id) DO NOTHING RETURNING id")),
        ("ups-upd", wrap("INSERT INTO s.tt (id, body, w) VALUES (1, 'n', 1) ON CONFLICT (id) DO UPDATE SET body = 'n' RETURNING id, body")),
        ("ups-nothing-read", wrap_read("INSERT INTO s.tt (id, body, w) VALUES (1, 'n', 1) ON CONFLICT (id) DO NOTHING")),
        ("ups-upd-read", wrap_read("INSERT INTO s.tt (id, body, w) VALUES (1, 'n', 1) ON CONFLICT (id) DO UPDATE SET body = 'n'")),
        ("upd1", wrap("UPDATE s.tt SET body = 'q' WHERE id >= 1 AND id <= 1 RETURNING id, w")),
        ("upd0", wrap("UPDATE s.tt SET body = 'q' WHERE id >= 99 AND id <= 99 RETURNING id")),
        ("upd-pred", wrap("UPDATE s.tt SET body = 'q' WHERE id IN (SELECT id FROM s.p) RETURNING id")),
        ("upd-read", wrap_read("UPDATE s.tt SET body = 'q' WHERE id >= 1 AND id <= 1")),
        ("del1", wrap("DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id")),
        ("del0", wrap("DELETE FROM s.tt WHERE id >= 99 AND id <= 99 RETURNING id")),
        ("del-pred", wrap("DELETE FROM s.tt WHERE id IN (SELECT id FROM s.p) RETURNING id")),
        ("del-read", wrap_read("DELETE FROM s.tt WHERE id >= 1 AND id <= 1")),
        ("del-p", wrap("DELETE FROM s.p WHERE id >= 1 AND id <= 1 RETURNING id")),
        ("del-p0", wrap("DELETE FROM s.p WHERE id >= 99 AND id <= 99 RETURNING id")),
        ("upd-p", wrap("UPDATE s.p SET id = 5 WHERE id >= 1 AND id <= 1 RETURNING id")),
        ("two", "WITH a AS (INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1) RETURNING id), b AS (DELETE FROM s.tt WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM a LIMIT 10".to_string()),
        ("two-same", "WITH a AS (UPDATE s.tt SET body = 'x' WHERE id >= 1 AND id <= 1 RETURNING id), b AS (UPDATE s.tt SET body = 'y' WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM a LIMIT 10".to_string()),
    ]
}

/// トリガの組（ラベル, 子表の参照アクション, トリガ DDL）。BEFORE・AFTER × ROW・STATEMENT × INSERT・UPDATE・DELETE、
/// NEW の書き換え・`RETURN NULL`、複数トリガの定義順、参照アクションの子表のトリガを振る。
fn trigger_sets() -> Vec<(&'static str, &'static str, Vec<String>)> {
    let t = |name: &str, timing: &str, ev: &str, tbl: &str, level: &str, f: &str| {
        trg(name, timing, ev, tbl, level, f)
    };
    vec![
        (
            "a-row-ins-tt",
            "",
            vec![t("g", "AFTER", "INSERT", "s.tt", "ROW", "rec")],
        ),
        (
            "a-row-upd-tt",
            "",
            vec![t("g", "AFTER", "UPDATE", "s.tt", "ROW", "rec")],
        ),
        (
            "a-row-del-tt",
            "",
            vec![t("g", "AFTER", "DELETE", "s.tt", "ROW", "rec")],
        ),
        (
            "b-row-ins-tt",
            "",
            vec![t("g", "BEFORE", "INSERT", "s.tt", "ROW", "rec")],
        ),
        (
            "b-row-upd-tt",
            "",
            vec![t("g", "BEFORE", "UPDATE", "s.tt", "ROW", "rec")],
        ),
        (
            "b-row-del-tt",
            "",
            vec![t("g", "BEFORE", "DELETE", "s.tt", "ROW", "rec")],
        ),
        (
            "bump-ins",
            "",
            vec![t("g", "BEFORE", "INSERT", "s.tt", "ROW", "bump")],
        ),
        (
            "bump-upd",
            "",
            vec![t("g", "BEFORE", "UPDATE", "s.tt", "ROW", "bump")],
        ),
        (
            "null-del",
            "",
            vec![t("g", "BEFORE", "DELETE", "s.tt", "ROW", "nullit")],
        ),
        (
            "null-upd",
            "",
            vec![t("g", "BEFORE", "UPDATE", "s.tt", "ROW", "nullit")],
        ),
        (
            "a-stmt-ins-tt",
            "",
            vec![t("g", "AFTER", "INSERT", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "a-stmt-upd-tt",
            "",
            vec![t("g", "AFTER", "UPDATE", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "a-stmt-del-tt",
            "",
            vec![t("g", "AFTER", "DELETE", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "b-stmt-ins-tt",
            "",
            vec![t("g", "BEFORE", "INSERT", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "b-stmt-upd-tt",
            "",
            vec![t("g", "BEFORE", "UPDATE", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "b-stmt-del-tt",
            "",
            vec![t("g", "BEFORE", "DELETE", "s.tt", "STATEMENT", "recs")],
        ),
        (
            "a-row-ins-p",
            "",
            vec![t("g", "AFTER", "INSERT", "s.p", "ROW", "rec")],
        ),
        (
            "a-row-del-p",
            "",
            vec![t("g", "AFTER", "DELETE", "s.p", "ROW", "rec")],
        ),
        (
            "a-row-upd-p",
            "",
            vec![t("g", "AFTER", "UPDATE", "s.p", "ROW", "rec")],
        ),
        (
            "multi-tt",
            "",
            vec![
                t("g1", "BEFORE", "UPDATE", "s.tt", "ROW", "rec"),
                t("g2", "AFTER", "UPDATE", "s.tt", "ROW", "rec"),
                t("g3", "AFTER", "INSERT", "s.tt", "ROW", "rec"),
                t("g4", "AFTER", "DELETE", "s.tt", "ROW", "rec"),
            ],
        ),
        (
            "cas-del-c-row",
            "ON DELETE CASCADE",
            vec![t("g", "AFTER", "DELETE", "s.c", "ROW", "rec")],
        ),
        (
            "cas-del-c-stmt",
            "ON DELETE CASCADE",
            vec![t("g", "AFTER", "DELETE", "s.c", "STATEMENT", "recs")],
        ),
        (
            "cas-del-c-brow",
            "ON DELETE CASCADE",
            vec![t("g", "BEFORE", "DELETE", "s.c", "ROW", "rec")],
        ),
        (
            "setnull-c-row",
            "ON DELETE SET NULL",
            vec![t("g", "AFTER", "UPDATE", "s.c", "ROW", "rec")],
        ),
        (
            "setnull-c-stmt",
            "ON DELETE SET NULL",
            vec![t("g", "AFTER", "UPDATE", "s.c", "STATEMENT", "recs")],
        ),
        (
            "setdef-c-row",
            "ON DELETE SET DEFAULT",
            vec![t("g", "AFTER", "UPDATE", "s.c", "ROW", "rec")],
        ),
        (
            "updcas-c-row",
            "ON UPDATE CASCADE",
            vec![t("g", "AFTER", "UPDATE", "s.c", "ROW", "rec")],
        ),
        (
            "updcas-c-stmt",
            "ON UPDATE CASCADE",
            vec![t("g", "AFTER", "UPDATE", "s.c", "STATEMENT", "recs")],
        ),
        (
            "noact-c-del",
            "",
            vec![t("g", "AFTER", "DELETE", "s.c", "ROW", "rec")],
        ),
    ]
}

/// 行列の絶対値（`<トリガ組>: <副文の形ごとの要約をカンマ区切り>`。副文の形は `bodies()` の順）。要約は `E<SQLSTATE>`
/// （拒否）か、Tx 内の `audit` の行数（発火の件数）。比較対象の世界の観測で確定させた値。
const EXPECT: &str = "\
a-row-ins-tt: 1,1,E0A000,E0A000,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,1,0\n\
a-row-upd-tt: 0,0,0,E0A000,0,1,1,0,1,1,0,0,0,0,E23503,0,E23503,0,2\n\
a-row-del-tt: 0,0,0,0,0,0,0,0,0,0,1,0,1,1,E23503,0,E23503,1,0\n\
b-row-ins-tt: 1,1,E0A000,E0A000,1,1,0,0,0,0,0,0,0,0,E23503,0,E23503,1,0\n\
b-row-upd-tt: 0,0,0,E0A000,0,1,1,0,1,1,0,0,0,0,E23503,0,E23503,0,2\n\
b-row-del-tt: 0,0,0,0,0,0,0,0,0,0,1,0,1,1,E23503,0,E23503,1,0\n\
bump-ins: 0,0,E0A000,E0A000,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
bump-upd: 0,0,0,E0A000,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
null-del: 0,0,0,0,0,0,0,0,0,0,1,0,1,1,E23503,0,E23503,1,0\n\
null-upd: 0,0,0,E0A000,0,1,1,0,1,1,0,0,0,0,E23503,0,E23503,0,2\n\
a-stmt-ins-tt: 1,1,E0A000,E0A000,1,1,0,0,0,0,0,0,0,0,E23503,0,E23503,1,0\n\
a-stmt-upd-tt: 0,0,0,E0A000,0,1,1,1,1,1,0,0,0,0,E23503,0,E23503,0,2\n\
a-stmt-del-tt: 0,0,0,0,0,0,0,0,0,0,1,1,1,1,E23503,0,E23503,1,0\n\
b-stmt-ins-tt: 1,1,E0A000,E0A000,1,1,0,0,0,0,0,0,0,0,E23503,0,E23503,1,0\n\
b-stmt-upd-tt: 0,0,0,E0A000,0,1,1,1,1,1,0,0,0,0,E23503,0,E23503,0,2\n\
b-stmt-del-tt: 0,0,0,0,0,0,0,0,0,0,1,1,1,1,E23503,0,E23503,1,0\n\
a-row-ins-p: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
a-row-del-p: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
a-row-upd-p: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
multi-tt: 1,1,E0A000,E0A000,0,2,2,0,2,2,1,0,1,1,E23503,0,E23503,2,4\n\
cas-del-c-row: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,1,0,E23503,0,0\n\
cas-del-c-stmt: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E0A000,E0A000,E23503,0,0\n\
cas-del-c-brow: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,1,0,E23503,0,0\n\
setnull-c-row: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,1,0,E23503,0,0\n\
setnull-c-stmt: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E0A000,E0A000,E23503,0,0\n\
setdef-c-row: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,1,0,E23503,0,0\n\
updcas-c-row: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,1,0,0\n\
updcas-c-stmt: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,E0A000,0,0\n\
noact-c-del: 0,0,0,0,0,0,0,0,0,0,0,0,0,0,E23503,0,E23503,0,0\n\
";

/// 行列（トリガ × 副文の形）を DDL を積んだ世界と比較対象の世界へ流し、(1) 観測が全項目一致すること、(2) 要約が
/// 絶対値（`EXPECT`）と一致することを固定する。
fn check_matrix(ddl: &str, tag: &str) {
    let bodies = bodies();
    let mut actual = String::new();
    for (tl, action, trigs) in trigger_sets() {
        let tr: Vec<&str> = trigs.iter().map(String::as_str).collect();
        let mut sigs: Vec<String> = Vec::new();
        for (bl, sql) in &bodies {
            let l = format!("{tag}-{tl}-{bl}");
            let oracle = observe(&l, true, ddl, action, &tr, sql);
            let stacked = observe(&l, false, ddl, action, &tr, sql);
            assert_eq!(stacked, oracle, "{l}");
            sigs.push(sig(&oracle));
        }
        actual.push_str(&format!("{tl}: {}\n", sigs.join(",")));
    }
    assert_eq!(
        actual.trim_end(),
        EXPECT.trim_end(),
        "matrix for {tag}:\n{actual}"
    );
}

#[test]
fn dm_cte_trigger_firing_matches_the_committed_ddl_oracle_add_column() {
    check_matrix(ADD_EXTRA, "addcol");
}

#[test]
fn dm_cte_trigger_firing_matches_the_committed_ddl_oracle_create_table() {
    check_matrix(CREATE_N, "newtab");
}

#[test]
fn dm_cte_trigger_firing_matches_the_committed_ddl_oracle_check_constraint() {
    check_matrix(ADD_CHECK, "check");
}

// `dropped`（同じ Tx での `DROP TABLE`）の Tx でも、行列は比較対象の世界と一致する。
#[test]
fn dm_cte_trigger_firing_matches_the_committed_ddl_oracle_dropped() {
    check_matrix(DROP_JUNK, "dropped");
}
/// 追加の関数・トリガ（`extra`）と任意の probe を使う観測（絶対値・本体の読み取り元・巻き戻しの検証用）。
fn observe_x(
    label: &str,
    committed: bool,
    ddl: &str,
    action: &str,
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
) -> Vec<String> {
    let (core, _g) = new_core(&format!("sql3968x-{label}-{committed}"));
    world(&core, "alice", true, action, &[]);
    let mut s = ddl_session();
    for q in extra {
        auto_ok(&core, "alice", &mut s, q);
    }
    if committed {
        auto_ok(&core, "alice", &mut s, ddl);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    if !committed {
        tx_ok(&core, &mut s, &mut txn, ddl);
    }
    let mut out = Vec::new();
    for q in stmts {
        out.push(tx(&core, &mut s, &mut txn, q));
    }
    if txn.status() == TransactionStatus::Failed {
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    } else {
        for p in probes {
            out.push(tx(&core, &mut s, &mut txn, p));
        }
        tx_ok(&core, &mut s, &mut txn, "COMMIT");
    }
    for p in probes {
        out.push(auto_as(&core, "alice", &mut s, p));
    }
    out
}

/// 比較対象と一致し、かつ絶対値（`expect`）と一致すること。食い違いは文字列で返す（呼び出し側が集めて 1 回で落とす）。
fn check_x(
    label: &str,
    ddl: &str,
    action: &str,
    extra: &[&str],
    stmts: &[&str],
    probes: &[&str],
    expect: &str,
) -> Option<String> {
    let oracle = observe_x(label, true, ddl, action, extra, stmts, probes);
    let stacked = observe_x(label, false, ddl, action, extra, stmts, probes);
    let a = oracle.join(" | ");
    if stacked != oracle {
        return Some(format!(
            "{label}: worlds differ\n  oracle ={a}\n  stacked={}",
            stacked.join(" | ")
        ));
    }
    (a != expect).then(|| format!("{label}: {a}"))
}

fn assert_no_failures(fails: Vec<Option<String>>) {
    let f: Vec<String> = fails.into_iter().flatten().collect();
    assert!(f.is_empty(), "\n{}", f.join("\n"));
}

const AUDIT: &str = "SELECT tg, op, o FROM audit";
const TT_ROWS: &str = "SELECT id, body, w FROM s.tt ORDER BY id";
const P_ROWS: &str = "SELECT id, v FROM s.p ORDER BY id";
const C_ROWS: &str = "SELECT id, pid FROM s.c ORDER BY id";
const DM_INS: &str = "WITH d AS (INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1) RETURNING id, w) SELECT id, w FROM d LIMIT 10";
const DM_UPD1: &str = "WITH d AS (UPDATE s.tt SET body = 'q' WHERE id >= 1 AND id <= 1 RETURNING id, body) SELECT id, body FROM d LIMIT 10";
const DM_DEL_P: &str =
    "WITH d AS (DELETE FROM s.p WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";

// 発火の順序・件数・行の値・RETURNING への反映・RETURN NULL の取り消し・参照アクションの子表の絶対値（両世界で一致）。
#[test]
fn dm_cte_trigger_effects_have_exact_values() {
    let multi = [
        trg("g1", "BEFORE", "UPDATE", "s.tt", "ROW", "rec"),
        trg("g2", "AFTER", "UPDATE", "s.tt", "ROW", "rec"),
        trg("g3", "AFTER", "INSERT", "s.tt", "ROW", "rec"),
        trg("g4", "AFTER", "DELETE", "s.tt", "ROW", "rec"),
        trg("g5", "AFTER", "UPDATE", "s.tt", "STATEMENT", "recs"),
    ];
    let multi: Vec<&str> = multi.iter().map(String::as_str).collect();
    let two_same = "WITH a AS (UPDATE s.tt SET body = 'x' WHERE id >= 1 AND id <= 1 RETURNING id), b AS (UPDATE s.tt SET body = 'y' WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM a LIMIT 10";
    let ins_del = "WITH a AS (INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1) RETURNING id), b AS (DELETE FROM s.tt WHERE id >= 2 AND id <= 2 RETURNING id) SELECT id FROM a LIMIT 10";
    let bump = [trg("g", "BEFORE", "INSERT", "s.tt", "ROW", "bump")];
    let nul = [trg("g", "BEFORE", "UPDATE", "s.tt", "ROW", "nullit")];
    let cas = [trg("g", "AFTER", "DELETE", "s.c", "ROW", "rec")];
    let setnull = [trg("g", "AFTER", "UPDATE", "s.c", "ROW", "rec")];
    let bump: Vec<&str> = bump.iter().map(String::as_str).collect();
    let nul: Vec<&str> = nul.iter().map(String::as_str).collect();
    let cas: Vec<&str> = cas.iter().map(String::as_str).collect();
    let setnull: Vec<&str> = setnull.iter().map(String::as_str).collect();
    let all = [AUDIT, TT_ROWS, P_ROWS, C_ROWS];
    assert_no_failures(vec![
        check_x(
            "multi-two-same",
            ADD_EXTRA,
            "",
            &multi,
            &[two_same],
            &all,
            "ROWS [1] | ROWS [g1,UPDATE,0;g2,UPDATE,0;g5,UPDATE,0;g1,UPDATE,0;g2,UPDATE,0;g5,UPDATE,0] | ROWS [1,x,1;2,y,2] | ROWS [1,pv] | ROWS [1,1] | ROWS [g1,UPDATE,0;g2,UPDATE,0;g5,UPDATE,0;g1,UPDATE,0;g2,UPDATE,0;g5,UPDATE,0] | ROWS [1,x,1;2,y,2] | ROWS [1,pv] | ROWS [1,1]",
        ),
        check_x(
            "multi-ins-del",
            ADD_EXTRA,
            "",
            &multi,
            &[ins_del],
            &all,
            "ROWS [7] | ROWS [g3,INSERT,0;g4,DELETE,0] | ROWS [1,orig,1;7,n,1] | ROWS [1,pv] | ROWS [1,1] | ROWS [g3,INSERT,0;g4,DELETE,0] | ROWS [1,orig,1;7,n,1] | ROWS [1,pv] | ROWS [1,1]",
        ),
        check_x("bump", ADD_EXTRA, "", &bump, &[DM_INS], &all, "ROWS [7,101] | ROWS [] | ROWS [1,orig,1;2,two,2;7,n,101] | ROWS [1,pv] | ROWS [1,1] | ROWS [] | ROWS [1,orig,1;2,two,2;7,n,101] | ROWS [1,pv] | ROWS [1,1]"),
        check_x("null-upd", ADD_EXTRA, "", &nul, &[DM_UPD1], &all, "ROWS [] | ROWS [g,UPDATE,0] | ROWS [1,orig,1;2,two,2] | ROWS [1,pv] | ROWS [1,1] | ROWS [g,UPDATE,0] | ROWS [1,orig,1;2,two,2] | ROWS [1,pv] | ROWS [1,1]"),
        check_x(
            "cascade-del",
            ADD_EXTRA,
            "ON DELETE CASCADE",
            &cas,
            &[DM_DEL_P],
            &all,
            "ROWS [1] | ROWS [g,DELETE,0] | ROWS [1,orig,1;2,two,2] | ROWS [] | ROWS [] | ROWS [g,DELETE,0] | ROWS [1,orig,1;2,two,2] | ROWS [] | ROWS []",
        ),
        check_x(
            "setnull-del",
            ADD_EXTRA,
            "ON DELETE SET NULL",
            &setnull,
            &[DM_DEL_P],
            &all,
            "ROWS [1] | ROWS [g,UPDATE,0] | ROWS [1,orig,1;2,two,2] | ROWS [] | ROWS [1,NULL] | ROWS [g,UPDATE,0] | ROWS [1,orig,1;2,two,2] | ROWS [] | ROWS [1,NULL]",
        ),
    ]);
}

// 本体が同じ Tx で足した列・作った表を読み書きする形、`dropped` の Tx で本体が DROP 済みの表を読む形は比較対象と一致する
// （古いカタログで通る経路が無い）。
#[test]
fn dm_cte_trigger_body_reads_the_tx_local_catalog() {
    let mk = |f: &'static str, body: &str| -> Vec<String> {
        vec![
            format!("CREATE FUNCTION {f}() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE x INTEGER; BEGIN {body} RETURN NEW; END $$"),
            trg("g", "AFTER", "INSERT", "s.tt", "ROW", f),
        ]
    };
    let read_col = mk(
        "rdx",
        "SELECT COUNT(*) INTO x FROM t WHERE extra IS NULL; INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, x);",
    );
    let write_col = mk("wcol", "UPDATE t SET extra = 'z' WHERE id = 1;");
    let new_tab = mk("wn", "INSERT INTO n (id) VALUES (NEW.id);");
    let dropped = mk(
        "rdj",
        "SELECT COUNT(*) INTO x FROM junk; INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, x);",
    );
    let a: Vec<&str> = read_col.iter().map(String::as_str).collect();
    let b: Vec<&str> = write_col.iter().map(String::as_str).collect();
    let c: Vec<&str> = new_tab.iter().map(String::as_str).collect();
    let d: Vec<&str> = dropped.iter().map(String::as_str).collect();
    assert_no_failures(vec![
        check_x(
            "read-col",
            ADD_EXTRA,
            "",
            &a,
            &[DM_INS],
            &[AUDIT, "SELECT id, extra FROM t"],
            "ROWS [7,1] | ROWS [g,INSERT,1] | ROWS [1,NULL] | ROWS [g,INSERT,1] | ROWS [1,NULL]",
        ),
        check_x(
            "write-col",
            ADD_EXTRA,
            "",
            &b,
            &[DM_INS],
            &[AUDIT, "SELECT id, extra FROM t"],
            "ROWS [7,1] | ROWS [] | ROWS [1,z] | ROWS [] | ROWS [1,z]",
        ),
        check_x(
            "new-table",
            CREATE_N,
            "",
            &c,
            &[DM_INS],
            &[AUDIT, "SELECT id FROM n"],
            "ROWS [7,1] | ROWS [] | ROWS [7] | ROWS [] | ROWS [7]",
        ),
        check_x(
            "dropped-table",
            DROP_JUNK,
            "",
            &d,
            &[DM_INS],
            &[AUDIT, TT_ROWS],
            "42P01: undefined table: junk | ROWS [] | ROWS [1,orig,1;2,two,2]",
        ),
    ]);
}
const BASELINE: [&str; 4] = [
    "ROWS []",
    "ROWS [1,orig,1;2,two,2]",
    "ROWS [1,pv]",
    "ROWS [1,1]",
];

/// 比較対象の世界も拒否する組み合わせ: 両世界が同じ SQLSTATE・文言で拒否し、部分適用（発火・行の変更）が残らない。
fn check_rejection(
    label: &str,
    action: &str,
    trigger: &str,
    sql: &str,
    expect: &str,
) -> Option<String> {
    let oracle = observe(label, true, ADD_EXTRA, action, &[trigger], sql);
    let stacked = observe(label, false, ADD_EXTRA, action, &[trigger], sql);
    if stacked != oracle {
        return Some(format!("{label}: worlds differ {oracle:?} / {stacked:?}"));
    }
    if oracle[0] != expect || oracle[1..] != BASELINE {
        return Some(format!("{label}: {oracle:?}"));
    }
    None
}

// 比較対象の世界でも拒否される組み合わせ（UPSERT の `RETURNING` 付き・参照アクションの子表の文トリガ）を、同じ SQLSTATE・
// 文言・部分適用なしで固定する。
// intentional: docs/design/trigger-execution-model.md
#[test]
fn dm_cte_trigger_rejections_match_the_oracle() {
    let bodies = bodies();
    let body = |l: &str| {
        bodies
            .iter()
            .find(|(k, _)| *k == l)
            .expect("body")
            .1
            .clone()
    };
    assert_no_failures(vec![
        check_rejection(
            "rej-upsert-nothing",
            "",
            &trg("g", "AFTER", "INSERT", "s.tt", "ROW", "rec"),
            &body("ups-nothing"),
            "0A000: feature not supported: triggers are not supported for this write path",
        ),
        check_rejection(
            "rej-upsert-update",
            "",
            &trg("g", "AFTER", "UPDATE", "s.tt", "ROW", "rec"),
            &body("ups-upd"),
            "0A000: feature not supported: triggers are not supported for this write path",
        ),
        check_rejection(
            "rej-child-stmt-del",
            "ON DELETE CASCADE",
            &trg("g", "AFTER", "DELETE", "s.c", "STATEMENT", "recs"),
            &body("del-p"),
            "0A000: feature not supported: statement-level triggers on tables affected by referential actions are not supported",
        ),
        check_rejection(
            "rej-child-stmt-upd",
            "ON UPDATE CASCADE",
            &trg("g", "AFTER", "UPDATE", "s.c", "STATEMENT", "recs"),
            &body("upd-p"),
            "0A000: feature not supported: statement-level triggers on tables affected by referential actions are not supported",
        ),
    ]);
}

/// 巻き戻しの検証用の世界: 公開表 `t`・SCHEMA `s` の表と、`s.tt` の AFTER INSERT ROW トリガ `g`（`rec`）。
fn rewind_world(label: &str, extra: &[&str]) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(&format!("sql3968r-{label}"));
    let t = trg("g", "AFTER", "INSERT", "s.tt", "ROW", "rec");
    let mut all: Vec<&str> = vec![t.as_str()];
    all.extend_from_slice(extra);
    world(&core, "alice", true, "", &all);
    (core, g)
}

fn snap_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    [AUDIT, TT_ROWS, P_ROWS, C_ROWS]
        .iter()
        .map(|q| tx(core, s, txn, q))
        .collect()
}

fn snap_auto(core: &EngineCore, s: &mut SessionState) -> Vec<String> {
    [AUDIT, TT_ROWS, P_ROWS, C_ROWS]
        .iter()
        .map(|q| auto_as(core, "alice", s, q))
        .collect()
}

fn baseline() -> Vec<String> {
    BASELINE.iter().map(|s| s.to_string()).collect()
}

/// `DM_INS` を 1 回流した後の観測（`audit` に 1 行・`s.tt` に 7 が入る）。
fn after_insert() -> Vec<String> {
    vec![
        "ROWS [g,INSERT,0]".to_string(),
        "ROWS [1,orig,1;2,two,2;7,n,1]".to_string(),
        "ROWS [1,pv]".to_string(),
        "ROWS [1,1]".to_string(),
    ]
}

// COMMIT・ROLLBACK・DDL の前後の SAVEPOINT への `ROLLBACK TO`・積み直しで、トリガが書いた行・監査行が Tx の中と終端後の
// autocommit の両方で巻き戻る（残らない）こと。
#[test]
fn dm_cte_triggers_rewind_on_commit_rollback_and_savepoints() {
    // ROLLBACK
    let (core, _g) = rewind_world("rollback", &[]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    assert_eq!(tx(&core, &mut s, &mut txn, DM_INS), "ROWS [7,1]");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), after_insert());
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(snap_auto(&core, &mut s), baseline());
    assert!(auto_as(&core, "alice", &mut s, "SELECT extra FROM t").starts_with("42703"));

    // COMMIT
    let (core, _g) = rewind_world("commit", &[]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    assert_eq!(tx(&core, &mut s, &mut txn, DM_INS), "ROWS [7,1]");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(snap_auto(&core, &mut s), after_insert());
    assert_eq!(
        auto_as(&core, "alice", &mut s, "SELECT id, extra FROM t"),
        "ROWS [1,NULL]"
    );

    // DDL の前の SAVEPOINT への ROLLBACK TO
    let (core, _g) = rewind_world("sp-before", &[]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    assert_eq!(tx(&core, &mut s, &mut txn, DM_INS), "ROWS [7,1]");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), baseline());
    assert!(tx(&core, &mut s, &mut txn, "SELECT extra FROM t").starts_with("42703"));
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(snap_auto(&core, &mut s), baseline());

    // DDL の後の SAVEPOINT への ROLLBACK TO と、積み直し（監査行は二重にならない）
    let (core, _g) = rewind_world("sp-after", &[]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT b");
    assert_eq!(tx(&core, &mut s, &mut txn, DM_INS), "ROWS [7,1]");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO b");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), baseline());
    assert_eq!(tx(&core, &mut s, &mut txn, DM_INS), "ROWS [7,1]");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), after_insert());
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(snap_auto(&core, &mut s), after_insert());

    // 起点の副文が後から失敗する形（2 つ目の副文の 23505）: 1 つ目の副文のトリガの監査行も残らない
    let (core, _g) = rewind_world("sub-fail", &[]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    let dup = "WITH a AS (INSERT INTO s.tt (id, body, w) VALUES (7, 'n', 1) RETURNING id), b AS (INSERT INTO s.p (id, v) VALUES (1, 'dup') RETURNING id) SELECT id FROM a LIMIT 10";
    let r = tx(&core, &mut s, &mut txn, dup);
    assert!(r.starts_with("23505"), "{r}");
    assert_eq!(txn.status(), TransactionStatus::Failed);
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), baseline());
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    assert_eq!(snap_auto(&core, &mut s), baseline());

    // トリガ本体が 23505 で失敗する形: 同じ副文で先に入った行も残らない
    let dupf = "CREATE FUNCTION dupf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO junk (id) VALUES (1); INSERT INTO junk (id) VALUES (1); RETURN NEW; END $$";
    let dupt = trg("g2", "AFTER", "INSERT", "s.tt", "ROW", "dupf");
    let (core, _g) = rewind_world("body-fail", &[dupf, dupt.as_str()]);
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, "SAVEPOINT a");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    let r = tx(&core, &mut s, &mut txn, DM_INS);
    assert!(r.starts_with("23505"), "{r}");
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO a");
    assert_eq!(snap_tx(&core, &mut s, &mut txn), baseline());
    assert_eq!(
        tx(&core, &mut s, &mut txn, "SELECT id FROM junk"),
        "ROWS []"
    );
    tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
    assert_eq!(snap_auto(&core, &mut s), baseline());
    assert_eq!(
        auto_as(&core, "alice", &mut s, "SELECT id FROM junk"),
        "ROWS []"
    );
}

// 確認点の通過回数 N を 0 から全回数まで掃引する中断（`57014`）: どの位置でも部分適用が無く、`ROLLBACK TO` で復帰でき、
// 全回数ぶん通せば完了して効果が現れる。起点は自表のトリガと、参照アクション（CASCADE）の子表のトリガ。
#[test]
fn dm_cte_trigger_cancellation_leaves_no_partial_effect() {
    let cases: [(&str, &str, String, &str); 2] = [
        (
            "own",
            "",
            trg("g", "AFTER", "INSERT", "s.tt", "ROW", "rec"),
            DM_INS,
        ),
        (
            "cascade",
            "ON DELETE CASCADE",
            trg("g", "AFTER", "DELETE", "s.c", "ROW", "rec"),
            DM_DEL_P,
        ),
    ];
    for (label, action, trigger, stmt) in cases {
        let (core, _g) = new_core(&format!("sql3968c-{label}"));
        world(&core, "alice", true, action, &[trigger.as_str()]);
        let mut s = ddl_session();
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
        tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
        let base = snap_tx(&core, &mut s, &mut txn);
        let total = {
            let _g = install_fire_after_checks_counting_immediate(u32::MAX);
            let r = tx(&core, &mut s, &mut txn, stmt);
            assert!(
                !r.contains("57014") && r.starts_with("ROWS"),
                "{label}: {r}"
            );
            checks_seen()
        };
        assert_ne!(snap_tx(&core, &mut s, &mut txn), base, "{label}: effect");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
        assert!(total >= 1, "{label}: expect check points");
        for n in 0..total {
            let r = {
                let _g = install_fire_after_checks_counting_immediate(n);
                tx(&core, &mut s, &mut txn, stmt)
            };
            assert!(r.starts_with("57014"), "{label}: n={n}: {r}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "{label}: n={n}");
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
            assert_eq!(snap_tx(&core, &mut s, &mut txn), base, "{label}: n={n}");
        }
        let done = {
            let _g = install_fire_after_checks_counting_immediate(total);
            tx(&core, &mut s, &mut txn, stmt)
        };
        assert!(done.starts_with("ROWS"), "{label}: n={total}: {done}");
        assert_ne!(snap_tx(&core, &mut s, &mut txn), base, "{label}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        assert_eq!(snap_auto(&core, &mut s), baseline(), "{label}");

        // キャンセル（poll の N 回目に `UserCancel`）も同じ。
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
        tx_ok(&core, &mut s, &mut txn, "SAVEPOINT sp");
        let polls = Rc::new(Cell::new(0u32));
        {
            let p = polls.clone();
            let _g = InterruptScope::install(Box::new(move || {
                p.set(p.get() + 1);
                None
            }));
            assert!(
                tx(&core, &mut s, &mut txn, stmt).starts_with("ROWS"),
                "{label}"
            );
        }
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
        for fire_at in 1..=polls.get() {
            let seen = Rc::new(Cell::new(0u32));
            let k = seen.clone();
            let r = {
                let _g = InterruptScope::install(Box::new(move || {
                    k.set(k.get() + 1);
                    (k.get() == fire_at).then_some(InterruptReason::UserCancel)
                }));
                tx(&core, &mut s, &mut txn, stmt)
            };
            assert!(r.starts_with("57014"), "{label}: poll {fire_at}: {r}");
            tx_ok(&core, &mut s, &mut txn, "ROLLBACK TO sp");
            assert_eq!(
                snap_tx(&core, &mut s, &mut txn),
                base,
                "{label}: poll {fire_at}"
            );
        }
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        assert_eq!(snap_auto(&core, &mut s), baseline(), "{label}");
    }
}

/// bob・carol が持つ定義（alice と同名の表・関数・トリガ。全イベント・全レベル）と行。alice の文で変わらないこと。
const OTHER_TRIGGERS: [(&str, &str, &str, &str); 6] = [
    ("o1", "AFTER", "INSERT", "ROW"),
    ("o2", "AFTER", "UPDATE", "ROW"),
    ("o3", "AFTER", "DELETE", "ROW"),
    ("o4", "BEFORE", "INSERT", "STATEMENT"),
    ("o5", "AFTER", "UPDATE", "STATEMENT"),
    ("o6", "AFTER", "DELETE", "STATEMENT"),
];

fn others_world(core: &EngineCore) {
    for (tenant, base) in [("bob", 100), ("carol", 200)] {
        world(core, tenant, false, "", &[]);
        let mut s = ddl_session();
        auto_ok(
            core,
            tenant,
            &mut s,
            &format!("INSERT INTO s.tt (id, body, w) VALUES ({}, 'other', 9) USING OPERATION_ID 'o-{tenant}'", base + 7),
        );
        for (name, timing, ev, level) in OTHER_TRIGGERS {
            let f = if level == "ROW" { "rec" } else { "recs" };
            auto_ok(
                core,
                tenant,
                &mut s,
                &trg(name, timing, ev, "s.tt", level, f),
            );
        }
    }
}

/// alice の Tx（DDL・`stmts`）の観測と、bob・carol の観測（alice の Tx の最中と終端後）。
fn tenant_run(others: bool, alice_trigger: &[&str], stmts: &[&str]) -> (Vec<String>, Vec<String>) {
    let (core, _g) = new_core(&format!("sql3968t-{others}-{}", alice_trigger.len()));
    world(&core, "alice", true, "", alice_trigger);
    if others {
        others_world(&core);
    }
    let mut s = ddl_session();
    let mut txn = core.new_session_transaction();
    tx_ok(&core, &mut s, &mut txn, "BEGIN");
    tx_ok(&core, &mut s, &mut txn, ADD_EXTRA);
    let mut mine: Vec<String> = Vec::new();
    for q in stmts {
        mine.push(tx(&core, &mut s, &mut txn, q));
    }
    mine.extend(snap_tx(&core, &mut s, &mut txn));
    // alice の未コミットの監査行・行は、別テナント・別セッションから見えない。
    let mut theirs: Vec<String> = Vec::new();
    if others {
        for tenant in ["bob", "carol"] {
            let mut o = ddl_session();
            theirs.push(auto_as(&core, tenant, &mut o, AUDIT));
            theirs.push(auto_as(&core, tenant, &mut o, TT_ROWS));
        }
    }
    tx_ok(&core, &mut s, &mut txn, "COMMIT");
    mine.extend(snap_auto(&core, &mut s));
    if others {
        for tenant in ["bob", "carol"] {
            let mut o = ddl_session();
            theirs.push(auto_as(&core, tenant, &mut o, AUDIT));
            theirs.push(auto_as(&core, tenant, &mut o, TT_ROWS));
        }
    }
    (mine, theirs)
}

// トリガは自テナントの定義だけを引く: 他テナントのトリガは発火せず、他テナントのトリガ・行の有無で alice の応答
// （結果・件数・SQLSTATE・文言）が変わらず、他テナントの状態も変わらない。
#[test]
fn dm_cte_triggers_do_not_cross_tenants() {
    let own = trg("g", "AFTER", "INSERT", "s.tt", "ROW", "rec");
    let del_tt = "WITH d AS (DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
    for (label, triggers) in [("own-trigger", vec![own.as_str()]), ("no-trigger", vec![])] {
        let stmts = [DM_INS, DM_UPD1, del_tt];
        let (alone, _) = tenant_run(false, &triggers, &stmts);
        let (shared, theirs) = tenant_run(true, &triggers, &stmts);
        assert_eq!(
            shared, alone,
            "{label}: alice's responses depend on other tenants"
        );
        // bob・carol の最中と終端後の観測は変わらない（監査行なし・自分の行だけ）。
        let before = ["ROWS []", "ROWS [1,orig,1;2,two,2;107,other,9]"];
        let carol = ["ROWS []", "ROWS [1,orig,1;2,two,2;207,other,9]"];
        let expect: Vec<&str> = [before, carol, before, carol].concat();
        assert_eq!(theirs, expect, "{label}");
    }
}

// 許可リストが先に作用する形（removed・SCHEMA の変更・guarded）は、トリガ付きの表でもトリガの文言ではなく従来の固定文言
// の `0A000` のまま。書き込みも監査行も残らない。
// tracked: #4335
// intentional: docs/design/explicit-transaction.md
#[test]
fn forms_that_stay_rejected_after_ddl_on_a_table_with_triggers() {
    let del_trg = trg("g", "AFTER", "DELETE", "s.tt", "ROW", "rec");
    let dm = "WITH d AS (DELETE FROM s.tt WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10";
    let cases: [(&str, &[&str], &str, &str); 3] = [
        ("removed", &["CREATE SEQUENCE q"], "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t", "not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet"),
        ("schema-changed", &[], "CREATE SCHEMA s1 CREATE TABLE s1t (k INTEGER)", "not supported inside an explicit transaction: this statement is not supported after SCHEMA DDL inside a transaction block yet"),
        ("guarded-removed", &[], "ALTER TABLE t RENAME TO t_rn ;; ALTER TABLE t_rn RENAME TO t ;; CREATE ROLE rx", "not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet"),
    ];
    for (label, setup, ddl, message) in cases {
        let (core, _g) = new_core(&format!("sql3968-rej-{label}"));
        world(&core, "alice", true, "", &[del_trg.as_str()]);
        let mut s = ddl_session();
        for q in setup {
            auto_ok(&core, "alice", &mut s, q);
        }
        let mut txn = core.new_session_transaction();
        tx_ok(&core, &mut s, &mut txn, "BEGIN");
        tx_ok(&core, &mut s, &mut txn, ddl);
        let e = run(&core, "alice", &mut s, &mut txn, dm).expect_err(label);
        assert_eq!(e.wire_code(), "0A000", "{label}: {e}");
        assert_eq!(e.to_string(), message, "{label}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{label}");
        tx_ok(&core, &mut s, &mut txn, "ROLLBACK");
        assert_eq!(snap_auto(&core, &mut s), baseline(), "{label}");
    }
}
