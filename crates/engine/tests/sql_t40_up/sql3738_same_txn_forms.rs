//! DDL を積んだ Tx の `TRUNCATE` の対象（とその `CASCADE` の子）を、同じ Tx で作った・列を足した・外部キーを足した形で、
//! 古い定義を読まずに発火・閉包が決まることを、DDL を確定させた世界の Tx と絶対値で比べて固定する結合テスト
//! （Issue #3738。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の「#3738 の実装記録」）。
//! 巻き戻し（DDL の前後の `ROLLBACK TO`・戻した後の積み直し・失敗した文の部分適用なし）の絶対値もここで固定する。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};

use crate::sql3737_common::{brief, run_script_ddl, Ddl, Run};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ctx, ddl_session, ext, new_core, tx, tx_ok, PUBLIC_DDL, SETUP,
};

/// 同じ Tx で DDL を 1 つ積む形の世界の部品。SCHEMA の表への DDL は同じ Tx の表・関数 DDL の後は固定文言で拒否される（受け皿は
/// #3700）ので、DDL は 1 文だけ積み、関数・トリガ・基になる表は DDL の前に確定させておく。
const TRIG_T: &str =
    "CREATE TRIGGER g_t AFTER TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()";

/// 1 形の観測。簡易クエリの `(DDL を積んだ Tx, 確定させた世界の Tx)` と拡張クエリの同じ組。
struct Obs {
    simple: (Run, Run),
    ext: (Run, Run),
}

fn run(label: &str, ddls: &[&str], extra: &[&str], stmts: &[&str], probes: &[&str]) -> Obs {
    let r =
        |ddl, extended| run_script_ddl(label, ddls, ddl, extended, extra, stmts, probes, "COMMIT");
    Obs {
        simple: (r(Ddl::InTx, false), r(Ddl::Committed, false)),
        ext: (r(Ddl::InTx, true), r(Ddl::Committed, true)),
    }
}

const PUB: [&str; 6] = [
    "CREATE TABLE pr (id BIGINT PRIMARY KEY)",
    "CREATE TABLE pt (id BIGINT PRIMARY KEY, v INTEGER)",
    "INSERT INTO pr (id) VALUES (1) USING OPERATION_ID 'r1'",
    "INSERT INTO pt (id, v) VALUES (1, 10) USING OPERATION_ID 't1'",
    "INSERT INTO pt (id, v) VALUES (2, 20) USING OPERATION_ID 't2'",
    TRIG_T,
];

const ATTR: &str = "SELECT tg, op, o, n FROM audit ORDER BY tg, op, o, n";

/// 1 形の確認。簡易・拡張とも「DDL を積んだ Tx」と「確定させた世界の Tx」が一致し、絶対値（各文の応答・Tx 内の probe・COMMIT 後の
/// probe）も固定する。
fn check(o: &Obs, label: &str, stmts: &[&str], probes: &[&str], after: &[&str]) {
    assert_eq!(
        o.simple.0, o.simple.1,
        "{label}: simple vs committed oracle"
    );
    assert_eq!(o.ext.0, o.ext.1, "{label}: extended vs committed oracle");
    assert_eq!(o.simple.0, o.ext.0, "{label}: simple vs extended");
    let got = &o.simple.0;
    assert_eq!(got.stmts.len(), stmts.len(), "{label}");
    for (g, w) in got.stmts.iter().zip(stmts) {
        assert!(g.starts_with(w), "{label}: {g} vs {w}");
    }
    assert_eq!(got.probes, probes, "{label}: probes");
    assert_eq!(got.after, after, "{label}: after COMMIT");
}

/// 同じ Tx で足した列（`pt.q`）を持つ表の `TRUNCATE`（既存の `s.t` の文トリガも発火）の後、新しい列へ書ける（古い定義を読まない）。
#[test]
fn truncate_of_a_table_with_a_column_added_in_the_same_txn() {
    let o = run(
        "f3b",
        &["ALTER TABLE pt ADD COLUMN q INTEGER"],
        &PUB,
        &[
            "TRUNCATE pt, s.t",
            "INSERT INTO pt (id, v, q) VALUES (1, 5, 7) USING OPERATION_ID 'n1'",
        ],
        &[
            ATTR,
            "SELECT id, q FROM pt ORDER BY id",
            "SELECT id FROM s.t",
        ],
    );
    check(
        &o,
        "f3b",
        &["Truncate(", "Insert("],
        &["g_t,TRUNCATE,NULL,NULL", "1,7", ""],
        &["g_t,TRUNCATE,NULL,NULL", "1,7", ""],
    );
}

/// 同じ Tx で外部キーを足した表（`pt.pid → pr`）が、`RESTRICT` では参照元として `0A000` で拒否し（古い定義では通る形）、
/// `CASCADE` では閉包に加わって空になる。拒否は Tx を `Failed` にし、`ROLLBACK TO` で復帰して部分適用を残さない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn truncate_sees_a_foreign_key_added_in_the_same_txn() {
    let o = run(
        "f4",
        &[
            "ALTER TABLE pt ADD COLUMN pid BIGINT",
            "ALTER TABLE pt ADD CONSTRAINT fk_tp FOREIGN KEY (pid) REFERENCES pr",
        ],
        &PUB,
        &[
            "SAVEPOINT sp",
            "TRUNCATE pr",
            "ROLLBACK TO sp",
            "TRUNCATE pr, s.t CASCADE",
        ],
        &[ATTR, "SELECT id FROM pt ORDER BY id", "SELECT id FROM pr"],
    );
    check(
        &o,
        "f4",
        &[
            "Savepoint",
            "0A000: feature not supported: cannot truncate a table referenced in a foreign key constraint: table \"pt\" references \"pr\" [Failed]",
            "Rollback",
            "Truncate(TruncateOutcome { cascaded: [\"pt\"] }) [InTransaction]",
        ],
        &["g_t,TRUNCATE,NULL,NULL", "", ""],
        &["g_t,TRUNCATE,NULL,NULL", "", ""],
    );
}

/// 同じ Tx で外部キーを外した表（`pc.pid → pp` を `DROP CONSTRAINT`）は参照元でなくなり、`RESTRICT` の `TRUNCATE pp` が通って
/// `pc` の行は残る（古い定義では `0A000`）。
#[test]
fn truncate_sees_a_foreign_key_dropped_in_the_same_txn() {
    let extra = [
        "CREATE TABLE pp (id BIGINT PRIMARY KEY)",
        "CREATE TABLE pc (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT fk_pc FOREIGN KEY (pid) REFERENCES pp)",
        "INSERT INTO pp (id) VALUES (1) USING OPERATION_ID 'p1'",
        "INSERT INTO pc (id, pid) VALUES (1, 1) USING OPERATION_ID 'c1'",
    ];
    let o = run(
        "f5",
        &["ALTER TABLE pc DROP CONSTRAINT fk_pc"],
        &extra,
        &["TRUNCATE pp"],
        &[ATTR, "SELECT id FROM pc", "SELECT id FROM pp"],
    );
    check(&o, "f5", &["Truncate("], &["", "1", ""], &["", "1", ""]);
}

/// 同じ Tx で作った公開（SCHEMA なし）の表: 新しい表（`pn`）が対象の列挙に入る形と、新しい子表（`pk → pr`）が `CASCADE` の閉包に
/// 加わる形。簡易・拡張とも基準と一致する（SCHEMA 配下の表を作った Tx の拡張クエリの拒否とは別）。`s.t` の文トリガも発火する。
// intentional: docs/design/explicit-transaction.md
#[test]
fn truncate_of_public_tables_created_in_the_same_txn() {
    let o = run(
        "f6",
        &[
            "CREATE TABLE pn (id BIGINT PRIMARY KEY)",
            "CREATE TABLE pk (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES pr)",
        ],
        &PUB,
        &[
            "SAVEPOINT sp",
            "TRUNCATE pr",
            "ROLLBACK TO sp",
            "TRUNCATE pn, pr, s.t CASCADE",
        ],
        &[
            ATTR,
            "SELECT id FROM pk",
            "SELECT id FROM pr",
            "SELECT id FROM pn",
        ],
    );
    check(
        &o,
        "f6",
        &[
            "Savepoint",
            "0A000: feature not supported: cannot truncate a table referenced in a foreign key constraint: table \"pk\" references \"pr\" [Failed]",
            "Rollback",
            "Truncate(TruncateOutcome { cascaded: [\"pk\"] }) [InTransaction]",
        ],
        &["g_t,TRUNCATE,NULL,NULL", "", "", ""],
        &["g_t,TRUNCATE,NULL,NULL", "", "", ""],
    );
}

/// 同じ Tx で作った SCHEMA 配下の子表（`s.kid → s.pq`）が閉包に加わる。簡易クエリは基準と一致して `RESTRICT` で `0A000`・`CASCADE` で
/// 空になる。拡張クエリは、SCHEMA 配下の関係を作った Tx の後続文が固定文言の `0A000` のまま（基準より広く通らず、部分適用なし）。
// tracked: #3533
#[test]
fn truncate_sees_a_schema_child_created_in_the_same_txn() {
    let extra = [
        "CREATE TABLE s.pq (id BIGINT PRIMARY KEY)",
        "INSERT INTO s.pq (id) VALUES (1) USING OPERATION_ID 'q1'",
    ];
    let o = run(
        "f1",
        &["CREATE TABLE s.kid (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES s.pq)"],
        &extra,
        &[
            "SAVEPOINT sp",
            "TRUNCATE s.pq",
            "ROLLBACK TO sp",
            "TRUNCATE s.pq CASCADE",
        ],
        &[ATTR, "SELECT id FROM s.kid", "SELECT id FROM s.pq"],
    );
    assert_eq!(o.simple.0, o.simple.1, "simple vs committed oracle");
    assert_eq!(o.ext.1, o.simple.1, "committed oracle: simple vs extended");
    let want = [
        "Savepoint [InTransaction]",
        "0A000: feature not supported: cannot truncate a table referenced in a foreign key constraint: table \"s.kid\" references \"s.pq\" [Failed]",
        "Rollback [InTransaction]",
        "Truncate(TruncateOutcome { cascaded: [\"#1.kid\"] }) [InTransaction]",
    ];
    assert_eq!(o.simple.0.stmts, want);
    assert_eq!(o.simple.0.probes, ["", "", ""]);
    assert_eq!(o.simple.0.after, ["", "", ""]);
    // 拡張クエリ: 固定文言（名前・存在を含まない）で拒否し、COMMIT の後に TRUNCATE の痕跡が無い（`s.pq` は 1 行のまま）。
    let fixed = "0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema in a transaction block yet [Failed]";
    assert_eq!(
        o.ext.0.stmts,
        [
            "Savepoint [InTransaction]",
            fixed,
            "Rollback [InTransaction]",
            fixed
        ]
    );
    assert_eq!(
        o.ext.0.after,
        ["", "probe failed: 42P01: undefined table: s.kid", "1"]
    );
}

/// 同じ Tx で作った SCHEMA 配下の表自身が対象の `TRUNCATE s.n, s.t`（`s.t` の文トリガが発火）。簡易クエリは基準と一致。拡張クエリは
/// 前項と同じ固定文言の `0A000`。
// tracked: #3533
#[test]
fn truncate_of_a_schema_table_created_in_the_same_txn() {
    let o = run(
        "f2",
        &["CREATE TABLE s.n (id BIGINT PRIMARY KEY)"],
        &[TRIG_T],
        &["TRUNCATE s.n, s.t"],
        &[ATTR, "SELECT id FROM s.n", "SELECT id FROM s.t"],
    );
    assert_eq!(o.simple.0, o.simple.1);
    assert_eq!(o.ext.0.stmts.len(), 1);
    assert!(
        o.ext.0.stmts[0].starts_with("0A000: not supported inside an explicit transaction: this statement is not supported after creating a relation inside a schema"),
        "{:?}",
        o.ext.0.stmts
    );
    assert_eq!(o.ext.1, o.simple.1);
    let got = &o.simple.0;
    assert!(got.stmts[0].starts_with("Truncate("), "{:?}", got.stmts);
    assert_eq!(got.probes, ["g_t,TRUNCATE,NULL,NULL", "", ""]);
    assert_eq!(got.after, ["g_t,TRUNCATE,NULL,NULL", "", ""]);
}

/// トリガの定義を同じ Tx で変えた後の `TRUNCATE` は固定文言の `0A000`（受け皿 #3713）。Tx は `Failed` で、`ROLLBACK` の後に何も残らない。
// tracked: #3713
#[test]
fn truncate_after_trigger_ddl_in_the_same_txn_stays_rejected() {
    let ddl =
        "CREATE TRIGGER g_new AFTER TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()";
    let o = run(
        "f2b",
        &[ddl],
        &[],
        &["TRUNCATE s.t"],
        &[ATTR, "SELECT id FROM s.t"],
    );
    let fixed = "0A000: not supported inside an explicit transaction: this statement is not supported after privilege, policy, role or trigger DDL inside a transaction block yet [Failed]";
    assert_eq!(o.simple.0.stmts, [fixed]);
    assert_eq!(o.ext.0.stmts, [fixed]);
    assert_eq!(o.simple.0.after, ["", "1;2;3"]);
    assert_eq!(o.ext.0.after, ["", "1;2;3"]);
}

// ---- 巻き戻し ----

const D0: &str = PUBLIC_DDL[0];
const D1: &str = PUBLIC_DDL[1];
/// 本体が AFTER で一意制約に違反する（`uq.k = 1` が既にある）表・関数・トリガ。BEFORE の文トリガは監査へ 1 行書く。
const FAILING_AFTER: [&str; 5] = [
    "CREATE TABLE uq (k BIGINT PRIMARY KEY)",
    "INSERT INTO uq (k) VALUES (1) USING OPERATION_ID 'u1'",
    "CREATE FUNCTION rdup() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO uq (k) VALUES (1); RETURN NULL; END $$",
    "CREATE TRIGGER gb BEFORE TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER ga AFTER TRUNCATE ON s.t FOR EACH STATEMENT EXECUTE FUNCTION rdup()",
];

/// 観測する問い合わせ。失敗は SQLSTATE 込みの簡約表示になる（DDL の効果の有無を `z` 列・`pubx` 表で見る）。
const OBS: [&str; 4] = [
    "SELECT tg, op FROM audit ORDER BY tg, op",
    "SELECT id FROM s.t ORDER BY id",
    "SELECT z FROM audit",
    "SELECT k FROM pubx",
];

#[derive(Debug, PartialEq)]
struct Script {
    stmts: Vec<String>,
    in_tx: Vec<String>,
    after: Vec<String>,
}

fn observe<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) -> Vec<String> {
    OBS.iter()
        .map(|q| {
            tx_ok(core, "alice", s, txn, "SAVEPOINT obs");
            let r = tx(core, "alice", s, txn, q);
            if txn.status() == TransactionStatus::Failed {
                tx_ok(core, "alice", s, txn, "ROLLBACK TO obs");
            }
            tx_ok(core, "alice", s, txn, "RELEASE obs");
            brief(&r)
        })
        .collect()
}

/// 世界（`SETUP`・`extra`・`s.t` の AFTER TRUNCATE 文トリガ `g_t`（`extra` に同名の別構成を渡す場合は `with_g_t` を偽にする））で
/// `stmts` を流し、Tx の中と `end`（`COMMIT`／`ROLLBACK`）の後の autocommit で `OBS` を読む。`ddl` 系の文は `tx` で、`TRUNCATE` は
/// `extended` なら拡張クエリで流す。
fn script(
    label: &str,
    extended: bool,
    with_g_t: bool,
    extra: &[&str],
    stmts: &[&str],
    end: &str,
) -> Script {
    let (core, _g) = new_core(&format!("sql3738-scr-{label}-{extended}-{end}"));
    let mut s = ddl_session();
    for q in SETUP.iter().chain(extra) {
        auto(&core, "alice", &mut s, q);
    }
    if with_g_t {
        auto(&core, "alice", &mut s, TRIG_T);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    let mut out = Vec::new();
    for sql in stmts {
        let r = if extended && sql.starts_with("TRUNCATE") {
            ext(&core, "alice", &mut s, &mut txn, sql)
        } else {
            tx(&core, "alice", &mut s, &mut txn, sql)
        };
        out.push(format!("{} [{:?}]", brief(&r), txn.status()));
    }
    let in_tx = if txn.status() == TransactionStatus::Failed {
        Vec::new()
    } else {
        observe(&core, &mut s, &mut txn)
    };
    let end = if txn.status() == TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        end
    };
    tx_ok(&core, "alice", &mut s, &mut txn, end);
    let after = OBS
        .iter()
        .map(|q| {
            brief(&core.execute_sql_in_session(&ctx("alice"), &mut SessionState::default(), q))
        })
        .collect();
    Script {
        stmts: out,
        in_tx,
        after,
    }
}

/// 簡易・拡張で同じ観測になることを確かめて返す。
fn script_both(label: &str, with_g_t: bool, extra: &[&str], stmts: &[&str], end: &str) -> Script {
    let simple = script(label, false, with_g_t, extra, stmts, end);
    let extended = script(label, true, with_g_t, extra, stmts, end);
    assert_eq!(simple, extended, "{label}: simple vs extended");
    simple
}

const AUDIT_ONE: &str = "ROWS [g_t,TRUNCATE]";
const NO_Z: &str = "42703: column does not exist: z";
const NO_PUBX: &str = "42P01: undefined table: pubx";
const ROWS3: &str = "ROWS [1;2;3]";
const NONE: &str = "ROWS []";

/// DDL の前の `SAVEPOINT` への `ROLLBACK TO`: DDL（`z` 列・`pubx` 表）とともに `TRUNCATE`（行の削除・発火）が戻る。Tx の中でも、COMMIT・
/// ROLLBACK の後の autocommit でも痕跡が無い。
#[test]
fn rollback_to_a_savepoint_before_the_ddl_undoes_the_truncate_with_it() {
    for end in ["COMMIT", "ROLLBACK"] {
        let o = script_both(
            "r1",
            true,
            &[],
            &["SAVEPOINT sp", D0, D1, "TRUNCATE s.t", "ROLLBACK TO sp"],
            end,
        );
        assert_eq!(
            o.stmts[3],
            "Truncate(TruncateOutcome { cascaded: [] }) [InTransaction]"
        );
        assert_eq!(o.in_tx, [NONE, ROWS3, NO_Z, NO_PUBX], "{end}");
        assert_eq!(o.after, [NONE, ROWS3, NO_Z, NO_PUBX], "{end}");
    }
}

/// 戻した後の積み直し: `ROLLBACK TO` の後に同じ DDL（`ADD COLUMN z` は戻っていなければ「既にある」で失敗する）と `TRUNCATE` を
/// 積み直すと、DDL・発火・削除がちょうど 1 回分だけ確定する。ROLLBACK で終えれば何も残らない。
#[test]
fn restacking_after_rollback_to_applies_exactly_once() {
    let stmts = [
        "SAVEPOINT sp",
        D0,
        D1,
        "TRUNCATE s.t",
        "ROLLBACK TO sp",
        D0,
        D1,
        "TRUNCATE s.t",
    ];
    let o = script_both("r2", true, &[], &stmts, "COMMIT");
    assert!(o.stmts[5].starts_with("AlterTable("), "{:?}", o.stmts);
    assert_eq!(o.in_tx, [AUDIT_ONE, NONE, "ROWS [NULL]", NONE]);
    assert_eq!(o.after, o.in_tx);
    let o = script_both("r2", true, &[], &stmts, "ROLLBACK");
    assert_eq!(o.in_tx, [AUDIT_ONE, NONE, "ROWS [NULL]", NONE]);
    assert_eq!(o.after, [NONE, ROWS3, NO_Z, NO_PUBX]);
}

/// DDL の後の `SAVEPOINT` への `ROLLBACK TO`: `TRUNCATE`（行・発火）だけが戻り、DDL は残る。戻した後の再 `TRUNCATE` は 1 回分だけ。
#[test]
fn rollback_to_a_savepoint_after_the_ddl_keeps_the_ddl_and_undoes_only_the_truncate() {
    let o = script_both(
        "r3",
        true,
        &[],
        &[D0, D1, "SAVEPOINT sp", "TRUNCATE s.t", "ROLLBACK TO sp"],
        "COMMIT",
    );
    assert_eq!(o.in_tx, [NONE, ROWS3, "ROWS []", NONE]);
    assert_eq!(o.after, o.in_tx);
    let o = script_both(
        "r3b",
        true,
        &[],
        &[
            D0,
            D1,
            "SAVEPOINT sp",
            "TRUNCATE s.t",
            "ROLLBACK TO sp",
            "TRUNCATE s.t",
        ],
        "COMMIT",
    );
    assert_eq!(o.in_tx, [AUDIT_ONE, NONE, "ROWS [NULL]", NONE]);
    assert_eq!(o.after, o.in_tx);
}

/// 失敗した文（`RESTRICT` で参照元がある表を含む複数表の列挙・本体が AFTER で `23505` になる文）は Tx を `Failed` にし、後続は `25P02`。
/// `ROLLBACK TO` で復帰すると、BEFORE トリガの監査・行の削除などの部分適用が残らず、続く `TRUNCATE` は 1 回分だけ通る。
// intentional: docs/design/explicit-transaction.md
#[test]
fn failed_truncate_leaves_no_partial_application_and_recovers_with_rollback_to() {
    let failed = "25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]";
    // (a) RESTRICT の拒否（`s.t` の BEFORE が先に書く前に閉包の段で止まる）。
    let o = script_both(
        "r5",
        true,
        &[],
        &[
            D0,
            "SAVEPOINT sp",
            "TRUNCATE s.t, s.par",
            "TRUNCATE s.t",
            "ROLLBACK TO sp",
            "TRUNCATE s.t",
        ],
        "COMMIT",
    );
    assert!(o.stmts[2].starts_with("0A000: feature not supported: cannot truncate a table referenced in a foreign key constraint"), "{:?}", o.stmts);
    assert!(o.stmts[2].ends_with("[Failed]"));
    assert_eq!(o.stmts[3], failed);
    assert_eq!(o.in_tx, [AUDIT_ONE, NONE, "ROWS [NULL]", NO_PUBX]);
    assert_eq!(o.after, o.in_tx);
    // (b) 行の削除と BEFORE の監査の後に AFTER の本体が失敗する。
    let o = script_both(
        "r6",
        false,
        &FAILING_AFTER,
        &[
            D0,
            "SAVEPOINT sp",
            "TRUNCATE s.t",
            "TRUNCATE s.t",
            "ROLLBACK TO sp",
        ],
        "COMMIT",
    );
    assert!(o.stmts[2].starts_with("23505"), "{:?}", o.stmts);
    assert!(o.stmts[2].ends_with("[Failed]"));
    assert_eq!(o.stmts[3], failed);
    assert_eq!(o.in_tx, [NONE, ROWS3, "ROWS []", NO_PUBX]);
    assert_eq!(o.after, o.in_tx);
}

/// 同じ Tx で外部キーを足した表（`pt.pid → pr`）を閉包に含む `TRUNCATE pr, s.t CASCADE` の中断: 確認点を 0 から全回数まで掃引し、
/// どこで `57014` にしても Tx は `Failed`・`ROLLBACK TO` で復帰して部分適用（行の削除・発火）が残らない。確認点には閉包の走査
/// （`truncate_closure`）が含まれ、全回数ぶんなら完了して `pt` が空になる。
#[test]
fn cancellation_sweep_over_a_closure_built_from_a_foreign_key_added_in_the_same_txn() {
    use engine::interrupt::{
        checks_seen, install_fire_after_checks_counting_immediate, probe_fired_site,
    };
    let (core, _g) = new_core("sql3738-closure-sweep");
    let mut s = ddl_session();
    for q in SETUP.iter().chain(PUB.iter()) {
        auto(&core, "alice", &mut s, q);
    }
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
    for q in [
        "ALTER TABLE pt ADD COLUMN pid BIGINT",
        "ALTER TABLE pt ADD CONSTRAINT fk_tp FOREIGN KEY (pid) REFERENCES pr",
        "SAVEPOINT sp",
    ] {
        tx_ok(&core, "alice", &mut s, &mut txn, q);
    }
    let stmt = "TRUNCATE pr, s.t CASCADE";
    let probes = [
        "SELECT id FROM pt ORDER BY id",
        "SELECT id FROM pr",
        "SELECT id FROM s.t ORDER BY id",
        "SELECT tg FROM audit",
    ];
    fn state<'a>(
        core: &'a EngineCore,
        s: &mut SessionState,
        txn: &mut SessionTransaction<'a>,
        probes: &[&str],
    ) -> Vec<String> {
        probes
            .iter()
            .map(|q| crate::sql3737_common::probe_in_tx(core, s, txn, q))
            .collect()
    }
    let base = state(&core, &mut s, &mut txn, &probes);
    assert_eq!(base, ["1;2", "1", "1;2;3", ""]);
    let total = {
        let g = install_fire_after_checks_counting_immediate(u32::MAX);
        let r = tx(&core, "alice", &mut s, &mut txn, stmt);
        let seen = checks_seen();
        drop(g);
        assert!(r.is_ok(), "{}", brief(&r));
        seen
    };
    assert_eq!(state(&core, &mut s, &mut txn, &probes), ["", "", "", "g_t"]);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
    assert!(total > 6, "{total} check points");
    let mut sites = std::collections::BTreeSet::new();
    for n in 0..total {
        let (r, site) = {
            let _g = install_fire_after_checks_counting_immediate(n);
            let r = tx(&core, "alice", &mut s, &mut txn, stmt);
            (r, probe_fired_site())
        };
        let e = r.expect_err(&format!("n={n}: must be interrupted"));
        assert_eq!(e.wire_code(), "57014", "n={n}");
        sites.insert(site.unwrap_or_else(|| panic!("n={n}: no site")));
        assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
        tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK TO sp");
        assert_eq!(
            state(&core, &mut s, &mut txn, &probes),
            base,
            "n={n}: partial application"
        );
    }
    assert!(sites.contains("truncate_closure"), "{sites:?}");
    {
        let _g = install_fire_after_checks_counting_immediate(total);
        let r = tx(&core, "alice", &mut s, &mut txn, stmt);
        assert!(r.is_ok(), "{}", brief(&r));
    }
    assert_eq!(state(&core, &mut s, &mut txn, &probes), ["", "", "", "g_t"]);
    tx_ok(&core, "alice", &mut s, &mut txn, "ROLLBACK");
}
