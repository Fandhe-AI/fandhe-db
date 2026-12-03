//! DDL 済みの Tx の UPDATE・DELETE 起点の 6 形で、外部キーの参照アクションの子表走査が実行本体の 1 回だけである
//! ことの単体テスト（Issue #3983・SQL-80・TABLE-45 のポインタ。親 #3692、PR #3836 の対象外の残り）。
//!
//! かつては `check_post_ddl_triggers`（事前拒否）と実行本体（`trigger::plan::walk_referential_children` の `FireRow`）が
//! 子表を 2 回走査していた。事前拒否の撤去後、走査の確認点（`trigger_walk`・`referencing_fks_scan`・
//! `referencing_fks_decode`）の通過回数が、DDL を積んでいない Tx（DDL を先に確定させた世界）と一致することを固定する。
//! 確認点の総数は比べない（DDL 済みの Tx は計画・世代の再照合で総数が多い。#3982 の記録）。確認点の記録は
//! `take_site_log`（スレッドローカル・テスト専用）で、時間には依存しない。設計記録は
//! `docs/design/explicit-transaction.md` の #3983 の節。

use super::EngineCore;
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::SqlOutcome;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const TENANT: &str = "t1";

const RECID: &str = "CREATE FUNCTION recid() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o) VALUES (TG_NAME, TG_OP, OLD.id); RETURN NULL; END $$";

/// 祖父 gp・親 pa・CASCADE の子 ch・SET NULL の子 sn の 3 段と、監査表・元になる実表 src・無関係な表 zz2 を置く。
fn setup_sql() -> Vec<String> {
    let mut qs: Vec<String> = [
        "CREATE SCHEMA s",
        "CREATE TABLE audit (tg TEXT, op TEXT, o INTEGER)",
        "CREATE TABLE s.gp (id BIGINT PRIMARY KEY)",
        "CREATE TABLE s.pa (id BIGINT PRIMARY KEY, gid BIGINT REFERENCES s.gp ON DELETE CASCADE ON UPDATE CASCADE)",
        "CREATE TABLE s.ch (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.pa ON DELETE CASCADE ON UPDATE CASCADE)",
        "CREATE TABLE s.sn (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.pa ON DELETE SET NULL ON UPDATE CASCADE)",
        "CREATE TABLE s.src (id BIGINT PRIMARY KEY, nid BIGINT)",
        "CREATE TABLE zz2 (k INTEGER)",
        "INSERT INTO s.gp (id) VALUES (1) USING OPERATION_ID 'gp1'",
        "INSERT INTO s.pa (id, gid) VALUES (1, 1) USING OPERATION_ID 'pa1'",
        "INSERT INTO s.ch (id, pid) VALUES (1, 1) USING OPERATION_ID 'ch1'",
        "INSERT INTO s.sn (id, pid) VALUES (1, 1) USING OPERATION_ID 'sn1'",
        "INSERT INTO s.src (id, nid) VALUES (1, 10) USING OPERATION_ID 'src1'",
        RECID,
    ]
    .map(String::from)
    .to_vec();
    for (t, ev) in [
        ("pa", "DELETE"),
        ("pa", "UPDATE"),
        ("ch", "DELETE"),
        ("ch", "UPDATE"),
        ("sn", "UPDATE"),
    ] {
        qs.push(format!(
            "CREATE TRIGGER t_{t}_{} AFTER {ev} ON s.{t} FOR EACH ROW EXECUTE FUNCTION recid()",
            ev.to_lowercase()
        ));
    }
    qs
}

/// 対象の 6 形（MERGE は UPDATE・DELETE の 2 腕）。すべて簡易クエリ。
const SHAPES: [(&str, &str); 7] = [
    ("update", "UPDATE s.gp SET id = 10 WHERE id = 1"),
    ("delete", "DELETE FROM s.gp WHERE id = 1"),
    (
        "update-from",
        "UPDATE s.gp AS g SET id = q.nid FROM s.src q WHERE g.id = q.id",
    ),
    (
        "delete-using",
        "DELETE FROM s.gp AS g USING s.src q WHERE g.id = q.id",
    ),
    (
        "merge-update",
        "MERGE INTO s.gp AS x USING s.src AS q ON x.id = q.id WHEN MATCHED THEN UPDATE SET id = q.nid",
    ),
    (
        "merge-delete",
        "MERGE INTO s.gp AS x USING s.src AS q ON x.id = q.id WHEN MATCHED THEN DELETE",
    ),
    (
        "cte-delete",
        "WITH d AS (DELETE FROM s.gp WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10",
    ),
];

/// データ変更 CTE の UPDATE 版（`SHAPES` と同じ扱い。配列長を揃えないよう別に持つ）。
const CTE_UPDATE: (&str, &str) = (
    "cte-update",
    "WITH d AS (UPDATE s.gp SET id = 10 WHERE id >= 1 AND id <= 1 RETURNING id) SELECT id FROM d LIMIT 10",
);

/// DDL 済みの Tx に積む DDL（`dropped` でないものと `dropped` のもの）。
const DDLS: [(&str, &str); 2] = [
    ("create", "CREATE TABLE zz (a INT)"),
    ("drop", "DROP TABLE zz2"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct WalkCounts {
    trigger_walk: usize,
    fks_scan: usize,
    fks_decode: usize,
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(TENANT, [Visibility::Public, Visibility::Private])
        .expect("tenant")
}

fn owner() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    assert!(s.bind_resolution_tenant(TENANT));
    s
}

fn new_core(tag: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        guard,
    )
}

fn count(log: &[crate::interrupt::SiteRecord]) -> WalkCounts {
    let n = |name: &str| log.iter().filter(|r| r.0 == name).count();
    WalkCounts {
        trigger_walk: n("trigger_walk"),
        fks_scan: n("referencing_fks_scan"),
        fks_decode: n("referencing_fks_decode"),
    }
}

/// 1 つの世界で文を実行し、走査の確認点の件数・文の結果・Tx 内で読んだ監査表を返す。
/// `ddl_in_tx` が真なら DDL を同じ Tx に積み、偽なら先に確定させてから Tx を開く。
fn observe(tag: &str, ddl: &str, ddl_in_tx: bool, stmt: &str) -> (WalkCounts, String, String) {
    let (core, _g) = new_core(tag);
    let mut s = owner();
    for q in setup_sql() {
        core.execute_sql_in_session(&ctx(), &mut s, &q)
            .unwrap_or_else(|e| panic!("{q}: {} {e}", e.wire_code()));
    }
    if !ddl_in_tx {
        core.execute_sql_in_session(&ctx(), &mut s, ddl)
            .unwrap_or_else(|e| panic!("{ddl}: {} {e}", e.wire_code()));
    }
    let mut txn = core.new_session_transaction();
    let mut run =
        |s: &mut SessionState, sql: &str| core.execute_sql_in_txn(&ctx(), s, &mut txn, sql);
    run(&mut s, "BEGIN").expect("begin");
    if ddl_in_tx {
        run(&mut s, ddl).expect("ddl");
    }
    let _ = crate::interrupt::take_site_log();
    let outcome = run(&mut s, stmt);
    let counts = count(&crate::interrupt::take_site_log());
    let outcome = match outcome {
        Ok(SqlOutcome::Query(q)) => format!("query {:?}", q.rows),
        Ok(other) => format!("{other:?}"),
        Err(e) => panic!("{stmt}: {} {e}", e.wire_code()),
    };
    let audit = match run(&mut s, "SELECT tg, op, o FROM audit ORDER BY tg, op, o") {
        Ok(SqlOutcome::Query(q)) => format!("{:?}", q.rows),
        other => panic!("audit probe: {other:?}"),
    };
    let _ = run(&mut s, "ROLLBACK");
    (counts, outcome, audit)
}

/// 形ごと・DDL 種別ごとに、走査の確認点の件数が DDL を積んでいない Tx と一致し、実行本体の 1 回分（1 以上）で、
/// 結果（文の戻り・監査表の行）も一致する。
#[test]
fn referential_child_walk_runs_once_per_statement_after_ddl() {
    let mut seen_nonzero = 0;
    for (shape, stmt) in SHAPES.iter().chain(std::iter::once(&CTE_UPDATE)) {
        for (kind, ddl) in DDLS {
            let tag = format!("walk-overlap-{shape}-{kind}");
            let want = observe(&format!("{tag}-c"), ddl, false, stmt);
            let got = observe(&format!("{tag}-t"), ddl, true, stmt);
            assert!(want.0.trigger_walk >= 1, "{shape}/{kind}: walk vacuous");
            assert_eq!(got.0, want.0, "{shape}/{kind}: walk counts");
            // 実行本体の 1 回分の `trigger_walk` の絶対値（DDL を積んでいない世界と同じ。事前の走査が戻れば増える）。
            let walks = [
                ("update", 4),
                ("delete", 4),
                ("update-from", 8),
                ("delete-using", 4),
                ("merge-update", 12),
                ("merge-delete", 8),
                ("cte-delete", 4),
                ("cte-update", 4),
            ];
            let expected = walks.iter().find(|w| w.0 == *shape).expect("shape").1;
            assert_eq!(
                got.0.trigger_walk, expected,
                "{shape}/{kind}: walk absolute"
            );
            assert_eq!(got.1, want.1, "{shape}/{kind}: outcome");
            assert_eq!(got.2, want.2, "{shape}/{kind}: audit rows");
            assert!(got.2 != "[]", "{shape}/{kind}: triggers fired");
            seen_nonzero += 1;
        }
    }
    assert_eq!(seen_nonzero, 16);
}
