//! `sql4047_*` の追加テスト（Issue #4047。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4047 の実装記録」）が共有する部品。`dropped` の Tx（表を DROP した明示 Tx）の簡易クエリ `COPY ... FROM STDIN` を、
//! 中断・世代キャッシュ・束縛ロール・一時表の 4 方向から固定するための世界の下ごしらえと probe を持つ。
//!
//! 基準（オラクル）は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。入口の `copy_in` と
//! 世界の入口（`new_core`・`auto`・`tx_ok`）は `sql3737_*` の部品を再利用する。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use std::time::Duration;

use engine::sql::transaction::{
    SessionTransaction, TransactionLimits, MAX_TRANSACTION_DURATION_MS,
};

use crate::sql3737_common::{probe_auto, probe_in_tx};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session, ddl_session_for, new_core, SETUP,
};
use crate::temp_db::CleanupGuard;

/// 行ごとに監査表へ書く AFTER ROW トリガ関数（`sql3773_txn_dropped_copy_from.rs` と同じ形）。
const RECINS: &str = "CREATE FUNCTION recins() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (tg, op, o, n) VALUES (TG_NAME, TG_OP, NULL, NEW.v); RETURN NEW; END $$";

/// DROP の対象（`dx`）と、巻き込まれない表・ビュー・索引。
const DROP_PREP: [&str; 4] = [
    "CREATE TABLE dx (k INTEGER)",
    "CREATE TABLE dw (k INTEGER)",
    "CREATE INDEX dix ON dx (k)",
    "CREATE VIEW dv AS SELECT k FROM dw",
];

/// `COPY` で入れる行と同じ主キーを他テナントが持つ世界の追加行（越境の観測用）。
const OTHER_ROWS: [(&str, u32, u32); 2] = [("bob", 10, 99), ("carol", 10, 98)];

/// 世界。`ddl_committed` が真なら `DROP TABLE dx` を先に確定させた基準の世界。`others` が真なら bob・carol が同じ表に
/// COPY と同じ主キーの行を持つ。
pub(crate) fn world(
    label: &str,
    ddl_committed: bool,
    others: bool,
) -> (EngineCore, CleanupGuard, SessionState) {
    let (core, g) = new_core(label);
    // 掃引は 1 本の Tx の中で COPY を数十回流すため、既定の持続時間上限（20 秒）は負荷の高い CI で実時間により
    // 超えうる（`PayloadTooLarge`）。位置は回数で決める試験なので、持続時間はハード上限まで広げて時間依存を外す。
    let core = core.with_transaction_limits(TransactionLimits {
        max_duration: Duration::from_millis(MAX_TRANSACTION_DURATION_MS),
        ..TransactionLimits::default()
    });
    let mut s = ddl_session();
    for q in SETUP.iter().copied().chain(DROP_PREP).chain([
        RECINS,
        "CREATE TRIGGER tb AFTER INSERT ON s.t FOR EACH ROW EXECUTE FUNCTION recins()",
        "CREATE INDEX tw ON s.t (w)",
    ]) {
        auto(&core, "alice", &mut s, q);
    }
    if others {
        for (tenant, id, w) in OTHER_ROWS {
            let mut o = ddl_session_for(tenant);
            // SCHEMA はテナントごと。同名の `s.t` を別テナントが持っても alice の観測は変わらない。
            for q in [
                "CREATE SCHEMA s",
                "CREATE TABLE s.t (id BIGINT PRIMARY KEY, v INTEGER, w INTEGER)",
            ] {
                auto(&core, tenant, &mut o, q);
            }
            auto(
                &core,
                tenant,
                &mut o,
                &format!(
                    "INSERT INTO s.t (id, v, w) VALUES ({id}, 1, {w}) USING OPERATION_ID 'o-{tenant}'"
                ),
            );
        }
    }
    if ddl_committed {
        auto(&core, "alice", &mut s, "DROP TABLE dx");
    }
    (core, g, s)
}

/// Tx の中の probe 文（行・主キー点照会・二次索引・監査）。
pub(crate) const PROBES: [&str; 4] = [
    "SELECT id, v, w FROM s.t ORDER BY id",
    "SELECT id FROM s.t WHERE id = 10",
    "SELECT id FROM s.t WHERE w = 70 ORDER BY id",
    "SELECT tg, op, n FROM audit ORDER BY n, tg",
];

pub(crate) fn probes_in_tx<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
) -> Vec<String> {
    PROBES.iter().map(|q| probe_in_tx(core, s, t, q)).collect()
}

/// 確定済みの状態の probe（alice の別セッション）。
pub(crate) fn probes_auto(core: &EngineCore) -> Vec<String> {
    PROBES
        .iter()
        .map(|q| probe_auto(core, "alice", q))
        .collect()
}

/// bob・carol の確定済みの読み（`s.t` の全行と二次索引の照会）。
pub(crate) fn other_tenant_reads(core: &EngineCore) -> Vec<String> {
    let mut v = Vec::new();
    for tenant in ["bob", "carol"] {
        for q in [
            "SELECT id, v, w FROM s.t ORDER BY id",
            "SELECT id FROM s.t WHERE w = 70",
        ] {
            v.push(format!("{tenant}: {}", probe_auto(core, tenant, q)));
        }
    }
    v
}

/// 小さな `COPY`（2 行・台帳つき）。
pub(crate) const COPY_SMALL: &str =
    "COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'cp-4047'\n10\t7\t70\n11\t8\t80\n";

/// 大きな `COPY`（`CHECK_STRIDE` の 1024 を 2 回越える 2,100 行。w は全行 70）。
pub(crate) fn copy_big() -> String {
    copy_rows(2100)
}

/// `rows` 行の `COPY`（行の形は [`copy_big`] と同じ）。
pub(crate) fn copy_rows(rows: u32) -> String {
    let mut s = String::from("COPY s.t (id, v, w) FROM STDIN USING OPERATION_ID 'cp-4047'\n");
    for i in 0..rows {
        s.push_str(&format!("{}\t1\t70\n", 1000 + i));
    }
    s
}
