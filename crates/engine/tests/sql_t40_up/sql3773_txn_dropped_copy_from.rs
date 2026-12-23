//! `dropped` の Tx（表・索引・ビューを DROP した明示 Tx。SQL-80・TABLE-45 の周辺。Issue #3773）の
//! 簡易クエリ `COPY ... FROM STDIN` が、入口で拒否されず実行本体（commit 時）でトリガを発火させて受理されることの結合テスト。
//!
//! 同じ DDL を autocommit で先に確定させた世界（DDL を積まない Tx）をオラクルとし、各文の件数・SQLSTATE・Tx の状態・
//! 終端後の確定済みの状態の一致を確かめる（`sql3737_common::run_script_ddl` が `COPY` を流せる）。あわせて絶対値も固定する。
//! `COPY ... TO`（Issue #3774）・拡張クエリの `COPY`（Issue #4046）は別 Issue で受理済み。拒否のままなのは `removed`・SCHEMA の DDL の後で、
//! 本ファイルの末尾で固定する。設計記録: `docs/design/explicit-transaction.md`「#3773 の実装記録」。

use crate::sql3737_common::{copy_in, probe_auto, run_script_ddl, with_world, Ddl, Run, PROBE_SET};
use crate::sql3737_txn_update_delete_triggers::{auto, ddl_session, new_core, tx_ok, SETUP};
use engine::sql::transaction::TransactionStatus;

const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$";

const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];

const DROPS: [&str; 3] = ["DROP TABLE dx", "DROP INDEX dix", "DROP VIEW dv"];

const ROW_TRIGGERS: [&str; 4] = [
    "CREATE TRIGGER b_r BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER a_r AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER b_s BEFORE INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER a_s AFTER INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
];

fn extra(more: &[&'static str]) -> Vec<&'static str> {
    let mut v = vec![RECINS, BUMP];
    v.extend(DROP_PREP);
    v.extend(more.iter().copied());
    v
}

/// オラクル（DDL を先に確定）と DDL を Tx に積んだ世界を、簡易クエリで比べて一致を確かめ、積んだ側の観測を返す。
fn run(label: &str, ddl: &[&str], more: &[&'static str], stmts: &[&str], end: &str) -> Run {
    let ex = extra(more);
    let r = |d| run_script_ddl(label, ddl, d, false, &ex, stmts, &PROBE_SET, end);
    let want = r(Ddl::Committed);
    let got = r(Ddl::InTx);
    assert_eq!(got, want, "{label}: dropped Tx vs committed-DDL oracle");
    got
}

/// 3 種の DROP × BEFORE・AFTER × ROW・STATEMENT × `USING OPERATION_ID` の有無。受理され、オラクルと一致し、
/// 件数・監査行も絶対値で固定する。
#[test]
fn copy_from_fires_all_trigger_kinds_after_each_drop() {
    for (i, drop) in DROPS.iter().enumerate() {
        for (j, trg) in ROW_TRIGGERS.iter().enumerate() {
            for (k, opid) in ["", " USING OPERATION_ID 'cp1'"].iter().enumerate() {
                let label = format!("m{i}{j}{k}");
                let stmt = format!("COPY s.t (id, v, w) FROM STDIN{opid}\n10\t7\t70\n11\t8\t80\n");
                let got = run(&label, &[drop], &[trg], &[&stmt], "COMMIT");
                assert!(
                    got.stmts[0].starts_with("COPY 2 [InTransaction]"),
                    "{label}: {got:?}"
                );
                let want_audit = if j < 2 { 2 } else { 1 };
                assert_eq!(
                    got.after[0].split(';').count(),
                    want_audit,
                    "{label}: {}",
                    got.after[0]
                );
                assert!(
                    got.after[1].contains("10,7,70;11,8,80"),
                    "{label}: {}",
                    got.after[1]
                );
            }
        }
    }
}

/// BEFORE ROW が NEW を書き換える形。書き換え後の値が入る。
#[test]
fn before_row_rewrite_is_applied() {
    let got = run(
        "rw",
        &["DROP TABLE dx"],
        &["CREATE TRIGGER tb BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION bump()"],
        &["COPY s.t (id, v, w) FROM STDIN\n30\t1\t0\n"],
        "COMMIT",
    );
    assert!(got.after[1].contains("30,101,0"), "{got:?}");
}

/// トリガの無い表・既定値の列・CHECK・生成列。CHECK 違反は `23514` でオラクルと一致する。
#[test]
fn table_kinds_match_oracle() {
    let more = [
        "CREATE TABLE s.d (id BIGINT PRIMARY KEY, v INTEGER DEFAULT 5, w INTEGER CHECK (w < 100))",
        "CREATE TABLE s.g (k TEXT, a INTEGER, b INTEGER GENERATED ALWAYS AS (a * 2) STORED)",
    ];
    for (i, drop) in DROPS.iter().enumerate() {
        let got = run(
            &format!("tk{i}"),
            &[drop],
            &more,
            &[
                "COPY s.d (id, w) FROM STDIN\n1\t10\n2\t20\n",
                "COPY s.g (k, a) FROM STDIN\nx\t4\n",
                "SAVEPOINT p",
                "COPY s.d (id, w) FROM STDIN\n3\t500\n",
                "ROLLBACK TO p",
                "COPY s.d (id, w) FROM STDIN\n4\t40\n",
            ],
            "COMMIT",
        );
        assert!(got.stmts[0].starts_with("COPY 2 "), "{got:?}");
        assert!(got.stmts[1].starts_with("COPY 1 "), "{got:?}");
        assert!(got.stmts[3].starts_with("23514"), "{got:?}");
        assert!(got.stmts[3].ends_with("[Failed]"), "{got:?}");
        assert!(got.stmts[5].starts_with("COPY 1 "), "{got:?}");
    }
}

/// 同じ Tx の `USING OPERATION_ID` の再送は、オラクルと同じ結果になる。
#[test]
fn same_tx_operation_id_replay_matches_oracle() {
    let got = run(
        "rp",
        &["DROP TABLE dx"],
        &[],
        &[
            "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'r1'\n40\t1\t1\n",
            "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'r1'\n40\t1\t1\n",
        ],
        "COMMIT",
    );
    assert!(got.stmts[0].starts_with("COPY 1 "), "{got:?}");
}

/// 消えた表・ビューそのものへの `COPY FROM` は、オラクルと同じ SQLSTATE（`42P01`）で `Failed`。
#[test]
fn copy_from_the_dropped_relation_matches_oracle() {
    for (drop, target) in [("DROP TABLE dx", "dx"), ("DROP VIEW dv", "dv")] {
        let got = run(
            &format!("gone-{target}"),
            &[drop],
            &[],
            &[&format!("COPY {target} (k) FROM STDIN\n1\n")],
            "ROLLBACK",
        );
        assert!(got.stmts[0].starts_with("42P01"), "{got:?}");
        assert!(got.stmts[0].ends_with("[Failed]"), "{got:?}");
    }
}

/// `search_path = public, s` の `dropped` の Tx で、同じ Tx で作った `public.t` へ書き、後順位の確定済みの `s.t` へは書かない。
#[test]
fn search_path_does_not_fall_through_to_later_schema() {
    let got = run(
        "sp",
        &["DROP TABLE dx"],
        &[],
        &[
            "SET search_path = public, s",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
            "COPY t (id, v, w) FROM STDIN\n90\t9\t9\n",
        ],
        "COMMIT",
    );
    assert!(got.stmts[2].starts_with("COPY 1 "), "{got:?}");
    // s.t は不変（SETUP の 3 行のみ）。
    assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30", "{got:?}");
}

/// 失敗の形（行データの不正・引数の不足）は部分適用を残さず `Failed`。`ROLLBACK TO` で復帰し、積み直しが成功する。
#[test]
fn failed_copy_leaves_no_partial_and_recovers() {
    let got = run(
        "fl",
        &["DROP TABLE dx"],
        &["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"],
        &[
            "SAVEPOINT p",
            "COPY s.t (id, v, w) FROM STDIN\n60\t1\t1\n61\tnotint\t2\n",
            "ROLLBACK TO p",
            "COPY s.t (id, v, w) FROM STDIN\n62\t2\t2\n",
        ],
        "COMMIT",
    );
    assert!(got.stmts[1].ends_with("[Failed]"), "{got:?}");
    assert!(got.stmts[3].starts_with("COPY 1 "), "{got:?}");
    assert_eq!(got.after[0].split(';').count(), 1, "{}", got.after[0]);
    assert!(!got.after[1].contains("60,"), "{}", got.after[1]);
}

/// 巻き戻し: ROLLBACK では行・監査行が残らない。DDL の前の SAVEPOINT へ戻すと `dropped` が外れ、後の SAVEPOINT へ戻すと
/// `dropped` のまま `COPY FROM` を受理する。
#[test]
fn rollback_forms_match_oracle() {
    let trg = ["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"];
    let got = run(
        "rb",
        &["DROP TABLE dx"],
        &trg,
        &["COPY s.t (id, v, w) FROM STDIN\n50\t5\t5\n"],
        "ROLLBACK",
    );
    assert_eq!(got.after[0], "");
    assert_eq!(got.after[1], "1,1,10;2,2,20;3,3,30");

    // DDL の後の SAVEPOINT への ROLLBACK TO は dropped のまま。
    let got = run(
        "rt",
        &["DROP TABLE dx"],
        &trg,
        &[
            "SAVEPOINT after_drop",
            "COPY s.t (id, v, w) FROM STDIN\n51\t5\t5\n",
            "ROLLBACK TO after_drop",
            "COPY s.t (id, v, w) FROM STDIN\n52\t6\t6\n",
        ],
        "COMMIT",
    );
    assert!(got.stmts[3].starts_with("COPY 1 "), "{got:?}");
    assert_eq!(got.after[0].split(';').count(), 1);
}

/// DDL の前の SAVEPOINT へ戻した後の積み直し（`dropped` が外れ、再度 DROP して COPY する）。
#[test]
fn rewind_before_ddl_then_restack() {
    for (label, end) in [("rs-c", "COMMIT"), ("rs-r", "ROLLBACK")] {
        let (core, _g) = new_core(&format!("sql3773-{label}"));
        let mut s = ddl_session();
        for q in SETUP.iter().copied().chain([RECINS]).chain(DROP_PREP) {
            auto(&core, "alice", &mut s, q);
        }
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
        );
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        tx_ok(&core, "alice", &mut s, &mut txn, "SAVEPOINT before");
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
        assert_eq!(
            copy_in(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "COPY s.t (id, v, w) FROM STDIN\n70\t1\t1\n"
            ),
            "COPY 1"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO before");
        assert_eq!(txn.status(), TransactionStatus::InTransaction);
        // 戻した後は DDL を積んでいない Tx。COPY は従来どおり受理される。
        assert_eq!(
            copy_in(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "COPY s.t (id, v, w) FROM STDIN\n71\t1\t1\n"
            ),
            "COPY 1"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW dv");
        assert_eq!(
            copy_in(
                &core,
                "alice",
                &mut s,
                &mut txn,
                "COPY s.t (id, v, w) FROM STDIN\n72\t1\t1\n"
            ),
            "COPY 1"
        );
        tx_ok(&core, "alice", &mut s, &mut txn, end);
        let rows = probe_auto(&core, "alice", "SELECT id FROM s.t ORDER BY id");
        let audit = probe_auto(&core, "alice", "SELECT tg FROM audit");
        if end == "COMMIT" {
            assert_eq!(rows, "1;2;3;71;72", "{label}");
            assert_eq!(audit, "tb;tb", "{label}");
        } else {
            assert_eq!(rows, "1;2;3", "{label}");
            assert_eq!(audit, "", "{label}");
        }
    }
}

/// `enter_for_copy_commit` の重ね見: 同じ Tx で作った表へ AFTER INSERT トリガの本体が書く形でも `42P01` にならない。
#[test]
fn trigger_body_writing_to_table_created_in_same_tx() {
    let (core, _g) = new_core("sql3773-overlay");
    let mut s = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP) {
        auto(&core, "alice", &mut s, q);
    }
    // トリガ・関数は Tx の外で確定させる（本体が書く `newlog` は Tx の中で作る）。
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE FUNCTION lognew() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO newlog (tg, n) VALUES (TG_NAME, NEW.v); RETURN NEW; END $$",
    );
    auto(
        &core,
        "alice",
        &mut s,
        "CREATE TRIGGER ln AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION lognew()",
    );
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    tx_ok(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "CREATE TABLE newlog (tg TEXT, n INTEGER)",
    );
    assert_eq!(
        copy_in(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "COPY s.t (id, v, w) FROM STDIN\n80\t8\t8\n"
        ),
        "COPY 1"
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(
        probe_auto(&core, "alice", "SELECT tg, n FROM newlog"),
        "ln,8"
    );
}

/// 3 テナント: 未コミットの行・監査行は別テナントに見えず、COMMIT の後も自テナントの行だけが増える。
/// bob・carol の同名の表の行は書き換わらない。
#[test]
fn uncommitted_rows_are_invisible_and_tenants_are_isolated() {
    let (core, _g) = new_core("sql3773-tenants");
    let mut s = ddl_session();
    for q in SETUP
        .iter()
        .copied()
        .chain([RECINS])
        .chain(DROP_PREP)
        .chain(["CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()"])
    {
        auto(&core, "alice", &mut s, q);
    }
    for tenant in ["bob", "carol"] {
        let mut bs = crate::sql3737_txn_update_delete_triggers::ddl_session_for(tenant);
        for q in [
            "CREATE SCHEMA s",
            "CREATE SCHEMA bobonly",
            "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY)",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
        ] {
            auto(&core, tenant, &mut bs, q);
        }
        auto(
            &core,
            tenant,
            &mut bs,
            "INSERT INTO s.t (id, v, w) VALUES (70, 7, 7) USING OPERATION_ID 'b1'",
        );
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP TABLE dx");
    assert_eq!(
        copy_in(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "COPY s.t (id, v, w) FROM STDIN\n70\t9\t9\n"
        ),
        "COPY 1"
    );
    for tenant in ["alice", "bob", "carol"] {
        assert_eq!(
            probe_auto(&core, tenant, "SELECT tg FROM audit"),
            "",
            "{tenant}"
        );
    }
    tx_ok(&core, "alice", &mut s, &mut txn, "COMMIT");
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "tb");
    assert_eq!(probe_auto(&core, "bob", "SELECT tg FROM audit"), "");
    assert_eq!(probe_auto(&core, "carol", "SELECT tg FROM audit"), "");
    assert_eq!(probe_auto(&core, "bob", "SELECT id, v FROM s.t"), "70,7");
    assert_eq!(probe_auto(&core, "carol", "SELECT id, v FROM s.t"), "70,7");
    // 他テナントの SCHEMA を指す文: 誰も持たない世界と同じ SQLSTATE・文言。
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    tx_ok(&core, "alice", &mut s, &mut txn, "DROP VIEW dv");
    let missing = copy_in(
        &core,
        "alice",
        &mut s,
        &mut txn,
        "COPY bobonly.t (id) FROM STDIN\n1\n",
    );
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
    assert!(missing.starts_with("3F000"), "{missing}");
    // bob の有無に関わらず同一であること（bob が作った SCHEMA 名で比べる）。
    let (core2, _g2) = new_core("sql3773-tenants-none");
    let mut s2 = ddl_session();
    auto(&core2, "alice", &mut s2, "CREATE TABLE dw (k INTEGER)");
    auto(
        &core2,
        "alice",
        &mut s2,
        "CREATE VIEW dv AS SELECT k FROM dw",
    );
    let mut txn2 = core2.new_session_transaction();
    tx_ok(&core2, "alice", &mut s2, &mut txn2, "BEGIN");
    tx_ok(&core2, "alice", &mut s2, &mut txn2, "DROP VIEW dv");
    let missing2 = copy_in(
        &core2,
        "alice",
        &mut s2,
        &mut txn2,
        "COPY bobonly.t (id) FROM STDIN\n1\n",
    );
    assert_eq!(missing, missing2);
}

// ---- 拒否が残ることの固定 ----

const REJECT: &str =
    "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// `dropped` × `COPY ... TO`（未修飾・`public.` 修飾・SCHEMA 修飾・問い合わせ形）は Issue #3774 で受理する
/// （詳細と比較対象との一致は `sql3774_txn_dropped_copy_to.rs`）。ここでは入口が拒否しないことだけを固定する。
#[test]
fn copy_to_after_drop_is_accepted() {
    for (form, want) in [
        ("COPY dw TO STDOUT", "COPY 0 "),
        ("COPY public.dw TO STDOUT", "COPY 0 "),
        ("COPY s.t TO STDOUT", "COPY 3 "),
        ("COPY s.t (id) TO STDOUT", "COPY 3 "),
        ("COPY (SELECT k FROM dw) TO STDOUT", "COPY 0 "),
    ] {
        with_world("copyto", Ddl::Never, &DROP_PREP, |core, session, txn| {
            tx_ok(core, "alice", session, txn, "DROP TABLE dx");
            let shown = copy_in(core, "alice", session, txn, form);
            assert!(shown.starts_with(want), "{form}: {shown}");
            assert_eq!(txn.status(), TransactionStatus::InTransaction, "{form}");
        });
    }
}

/// `removed`（`ALTER TABLE ... RENAME TO` の戻し）の後の `COPY FROM` は拒否し、SCHEMA 配下の DROP の後は受理する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn removed_stays_rejected_and_schema_drop_is_accepted() {
    for (i, (ddls, expected)) in [
        (
            &["ALTER TABLE sq RENAME TO sq_rn ;; ALTER TABLE sq_rn RENAME TO sq"][..],
            REJECT,
        ),
        (
            &["CREATE TABLE s.z (a INTEGER)", "DROP TABLE s.z"][..],
            "COPY 1",
        ),
    ]
    .iter()
    .enumerate()
    {
        let (core, _g) = new_core(&format!("sql3773-rej-{i}"));
        let mut s = ddl_session();
        for q in SETUP.iter().copied().chain(DROP_PREP) {
            auto(&core, "alice", &mut s, q);
        }
        auto(
            &core,
            "alice",
            &mut s,
            "CREATE TABLE sq (id SERIAL PRIMARY KEY, w INTEGER)",
        );
        let mut txn = core.new_session_transaction();
        tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
        for d in ddls.iter() {
            tx_ok(&core, "alice", &mut s, &mut txn, d);
        }
        let shown = copy_in(
            &core,
            "alice",
            &mut s,
            &mut txn,
            "COPY s.t (id, v, w) FROM STDIN\n95\t1\t1\n",
        );
        assert_eq!(shown, *expected, "{i}");
        assert_eq!(
            txn.status() == TransactionStatus::Failed,
            *expected == REJECT
        );
    }
}

/// Tx で `public.t` を DROP した後の `COPY t`（`search_path = public, s`）は、オラクルと同じく後順位の確定済みの `s.t` へ解決する。
#[test]
fn dropping_first_path_table_resolves_like_oracle() {
    let got = run(
        "sp2",
        &["DROP TABLE t"],
        &[
            "CREATE TABLE t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
            "SET search_path = public, s",
        ],
        &["COPY t (id, v, w) FROM STDIN\n91\t9\t9\n"],
        "COMMIT",
    );
    // オラクルとの一致は run が確認済み。結果は実測で固定する。
    assert!(got.stmts[0].starts_with("COPY 1 "), "{got:?}");
    assert!(got.after[1].contains("91,9,9"), "{got:?}");
}
