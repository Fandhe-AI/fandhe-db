//! `sql3982_*` の追加テスト（Issue #3982。SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3982 の実装記録」）が共有する部品。`dropped` の Tx（表・索引・ビューを DROP した明示 Tx）の `INSERT`・
//! `INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）のトリガ発火を、中断・世代キャッシュ・束縛ロールの 3 方向から
//! 固定するための世界の下ごしらえ（alice の表・トリガ・他テナントの同名の公開表の行）と、文の 5 形を持つ。
//!
//! 入口（簡易・拡張）・観測の簡約表示は `sql3743_common`、世界の骨格（`SETUP`）は `sql3737_txn_update_delete_triggers`
//! の部品を再利用する。基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。

use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3737_txn_update_delete_triggers::SETUP;
use crate::sql3743_common::{auto, ok, operator, run, shown, World};

/// DROP 対象と `INSERT ... SELECT` の元表 `src`（id 10・11・20 は挿入の対象、id 1 は衝突の対象）、外部キーの親へ流す `psrc`。
const WORLD: [&str; 8] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
    "CREATE TABLE src (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
    "INSERT INTO src (id, v, w) VALUES (10, 7, 70), (11, 8, 80), (1, 50, 0), (20, 60, 0) USING OPERATION_ID 'seed-src'",
    "CREATE TABLE psrc (id BIGINT PRIMARY KEY)",
    "INSERT INTO psrc (id) VALUES (1) USING OPERATION_ID 'seed-psrc'",
];

const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";
const BUMP: &str = "CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 100; RETURN NEW; END $$";
const RECC: &str = "CREATE FUNCTION recc() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, OLD.pid, NEW.pid); RETURN NEW; END $$";

/// `s.t` への INSERT 形の 5 つのトリガ（BEFORE・AFTER × ROW・STATEMENT と、BEFORE ROW の NEW の書き換え）。
const INSERT_TRIGGERS: [&str; 5] = [
    "CREATE TRIGGER b_r BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER a_r AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
    "CREATE TRIGGER b_s BEFORE INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER a_s AFTER INSERT ON s.t FOR EACH STATEMENT EXECUTE FUNCTION recs()",
    "CREATE TRIGGER b_x BEFORE INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION bump()",
];
/// `DO UPDATE` の経路で発火する UPDATE のトリガ（BEFORE・AFTER ROW）。
const UPDATE_TRIGGERS: [&str; 2] = [
    "CREATE TRIGGER u_b BEFORE UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
    "CREATE TRIGGER u_a AFTER UPDATE ON s.t FOR EACH ROW EXECUTE FUNCTION rec()",
];
const CASCADE_TRIGGER: &str =
    "CREATE TRIGGER cu AFTER UPDATE ON s.chi FOR EACH ROW EXECUTE FUNCTION recc()";

/// 文の 5 形。`USING OPERATION_ID`（台帳）つき。
pub(crate) const FORMS: [(&str, &str); 5] = [
    (
        "values",
        "INSERT INTO s.t (id, v, w) VALUES (10, 7, 70), (11, 8, 80) USING OPERATION_ID 'c1'",
    ),
    (
        "select",
        "INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id >= 10 AND id < 1000 USING OPERATION_ID 'c1'",
    ),
    (
        "values-do-update",
        "INSERT INTO s.t (id, v, w) VALUES (1, 50, 0), (20, 60, 0) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v USING OPERATION_ID 'c1'",
    ),
    (
        "select-do-update",
        "INSERT INTO s.t (id, v, w) SELECT id, v, w FROM src WHERE id IN (1, 20) ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v USING OPERATION_ID 'c1'",
    ),
    (
        "select-do-update-cascade",
        "INSERT INTO s.par (id) SELECT id FROM psrc ON CONFLICT (id) DO UPDATE SET id = 9 USING OPERATION_ID 'c1'",
    ),
];

/// 事後の状態を読む文（監査表・対象表・子表・親表）。
pub(crate) const PROBES: [&str; 4] = [
    "SELECT tg, op, o, n FROM audit ORDER BY o, n, tg, op",
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id, pid FROM s.chi ORDER BY id",
    "SELECT id FROM s.par ORDER BY id",
];

/// 同じ Tx に積む DROP。
pub(crate) const DROP: &str = "DROP TABLE dx";

/// alice の世界を作る。`form` は [`FORMS`] の番号で、`DO UPDATE` 形は UPDATE のトリガを、最後の形は子表の波及先のトリガを足す。
/// `drop_committed` が真なら DROP を先に確定させる（基準の世界）。`others` が真なら bob・carol が公開表 `src`・`audit` に
/// 同じキー・別の値の行を持つ（他テナントの有無で応答が変わらないことの観測用）。`big_rows` は一致しない元の行の追加数
/// （計画段階のループの確認点は 1,024 行おき）。
pub(crate) fn seed(w: &World, form: usize, drop_committed: bool, others: bool, big_rows: usize) {
    let mut op = operator("alice");
    let mut stmts: Vec<String> = SETUP.iter().map(|q| q.to_string()).collect();
    stmts.extend([RECINS, BUMP, RECC].map(String::from));
    stmts.extend(WORLD.map(String::from));
    for i in 0..big_rows {
        let id = 1000 + i;
        stmts.push(format!(
            "INSERT INTO src (id, v, w) VALUES ({id}, 1, 1) USING OPERATION_ID 'big{id}'"
        ));
    }
    if form < 4 {
        stmts.extend(INSERT_TRIGGERS.map(String::from));
    }
    if form == 2 || form == 3 {
        stmts.extend(UPDATE_TRIGGERS.map(String::from));
    }
    if form == 4 {
        stmts.push(CASCADE_TRIGGER.to_string());
    }
    for q in &stmts {
        auto(w, "alice", &mut op, q);
    }
    if drop_committed {
        auto(w, "alice", &mut op, DROP);
    }
    if others {
        // 公開表の定義はテナント間で共有され、行だけがテナントごとに分かれる。
        for tenant in ["bob", "carol"] {
            let mut s = operator(tenant);
            for q in [
                format!("INSERT INTO src (id, v, w) VALUES (10, 900, 9), (1, 901, 9), (20, 902, 9) USING OPERATION_ID '{tenant}-s'"),
                format!("INSERT INTO psrc (id) VALUES (1) USING OPERATION_ID '{tenant}-p'"),
                format!("INSERT INTO audit (tg, op, o, n) VALUES ('{tenant}-pre', 'X', 1, 2) USING OPERATION_ID '{tenant}-a'"),
            ] {
                auto(w, tenant, &mut s, &q);
            }
        }
    }
}

/// bob・carol の autocommit の読み（`audit`・`src`）。確定後・中断後に変わっていないことの観測に使う。
pub(crate) fn other_tenant_reads(w: &World, tenant: &str) -> Vec<String> {
    [
        "SELECT tg FROM audit ORDER BY tg",
        "SELECT id, v FROM src ORDER BY id",
    ]
    .iter()
    .map(|q| crate::sql3737_common::probe_auto(&w.core, tenant, q))
    .collect()
}

/// alice の確定済みの状態（別セッションの autocommit）の読み。
pub(crate) fn committed_probes(w: &World) -> Vec<String> {
    PROBES
        .iter()
        .map(|q| crate::sql3737_common::probe_auto(&w.core, "alice", q))
        .collect()
}

/// `BEGIN` し、`ddl_in_tx` が真なら DROP を同じ Tx に積む（成功を確かめる。主体が DDL を積めずに `dropped` の Tx へ届かない
/// 誤りを避ける）。
pub(crate) fn begin_with_drop<'a>(
    w: &'a World,
    s: &mut SessionState,
    ddl_in_tx: bool,
) -> SessionTransaction<'a> {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", s, &mut t, "BEGIN");
    if ddl_in_tx {
        let r = run(&w.core, "alice", s, &mut t, DROP);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
    }
    t
}

/// Tx の中の probe（所有者の目線）。
pub(crate) fn probes<'a>(
    w: &'a World,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBES
        .iter()
        .map(|q| shown(&run(&w.core, "alice", s, t, q)))
        .collect()
}
