//! DDL を積んだ Tx の `TRUNCATE` の束縛ロールの結果表（Issue #3738。SQL-80・TABLE-45 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md` の「#3738 の実装記録」）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `TRUNCATE` だけを
//! 各主体のセッションで流す（`SessionTransaction` はセッションと独立）。基準は「同じ DDL を autocommit で先に確定させた世界の、
//! DDL を積んでいない Tx」。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{brief, probe_auto, probe_in_tx};
use crate::sql3737_txn_update_delete_triggers::{
    auto, ddl_session, ext, new_core, trigger, tx, tx_ok, PUBLIC_DDL, SETUP,
};
use crate::temp_db::CleanupGuard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 運用者権限つきの未束縛セッション。
    Operator,
    /// 運用者権限つきの束縛ロール（所有者。DDL を積む主体）。
    RoleDdl,
    /// 初期ロールの全権限（DDL 権限なし）。
    Bootstrap,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
    /// ACL の対象。`rb` に付与した権限は [`Grants`]。
    Acl(Grants),
}

/// `rb` への付与の組。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grants {
    /// `TRUNCATE ON s.t`＋`INSERT ON audit`（トリガ本体の書き込み）。
    TruncateT,
    /// `USAGE ON SCHEMA s` のみ。
    None,
    /// `TRUNCATE ON s.par`＋`INSERT ON audit`（`CASCADE` で加わる `s.chi` の権限なし）。
    TruncatePar,
    /// `TRUNCATE ON s.t` のみ（トリガ本体の `INSERT ON audit` なし）。
    TruncateTNoInsert,
    /// `TRUNCATE ON s.par`・`s.chi`＋`INSERT ON audit`（`CASCADE` の閉包の全表に権限あり）。
    TruncateParChi,
    /// `TRUNCATE ON s.t` を付与して確定済みの `REVOKE` で取り消した後（古い権限で通らない）。
    TruncateTRevoked,
}

fn principal(who: Who) -> SessionState {
    let mut s = SessionState::default();
    assert!(s.bind_resolution_tenant("alice"));
    match who {
        Who::Operator => s.allow_ddl(),
        Who::RoleDdl => {
            s.bind_role_ids(1, 1);
            s.allow_ddl();
        }
        Who::Bootstrap => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
        }
        Who::BootstrapDdl => {
            s.bind_role_ids(1, 1);
            s.grant_bootstrap_all_privileges();
            s.allow_ddl();
        }
        Who::Acl(_) => s.bind_role_ids(2, 2),
    }
    s
}

fn world(label: &str, grants: Option<Grants>, ddl_committed: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    for q in SETUP {
        auto(&core, "alice", &mut op, q);
    }
    for q in [
        trigger("tg_t", "AFTER TRUNCATE", "s.t", "STATEMENT", "recs"),
        trigger("tg_c", "AFTER TRUNCATE", "s.chi", "STATEMENT", "recs"),
    ] {
        auto(&core, "alice", &mut op, &q);
    }
    // 初期ロール相当の所有者 ra（ID 1）と、ACL の主体 rb（ID 2）。
    auto(&core, "alice", &mut op, "CREATE ROLE ra");
    auto(&core, "alice", &mut op, "CREATE ROLE rb");
    let mut owner = principal(Who::RoleDdl);
    let g_list: &[&str] = match grants {
        Some(Grants::TruncateT) => &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT TRUNCATE ON s.t TO rb",
            "GRANT INSERT ON audit TO rb",
        ],
        Some(Grants::None) => &["GRANT USAGE ON SCHEMA s TO rb"],
        Some(Grants::TruncatePar) => &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT TRUNCATE ON s.par TO rb",
            "GRANT INSERT ON audit TO rb",
        ],
        Some(Grants::TruncateTNoInsert) => &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT TRUNCATE ON s.t TO rb",
        ],
        Some(Grants::TruncateParChi) => &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT TRUNCATE ON s.par TO rb",
            "GRANT TRUNCATE ON s.chi TO rb",
            "GRANT INSERT ON audit TO rb",
        ],
        Some(Grants::TruncateTRevoked) => &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "GRANT TRUNCATE ON s.t TO rb",
            "GRANT INSERT ON audit TO rb",
            "REVOKE TRUNCATE ON s.t FROM rb",
        ],
        None => &[],
    };
    for q in g_list {
        auto(&core, "alice", &mut owner, q);
    }
    if ddl_committed {
        for q in PUBLIC_DDL {
            auto(&core, "alice", &mut owner, q);
        }
    }
    (core, g)
}

fn verdict(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Truncate(_)) => "TRUNCATE".to_string(),
        Ok(_) => brief(r),
        Err(e) => format!("{}|{e}", e.wire_code()),
    }
}

/// 1 セル。`in_tx` が真なら DDL を所有者のセッションで Tx に積み、偽なら先に確定した世界（基準）。
/// 返り値は `応答|Tx の状態|監査の行数|s.t の行数`（Tx の中で所有者のセッションが読む。`Failed` の Tx では読めないので `-`）。
fn cell(who: Who, extended: bool, in_tx: bool, sql: &str) -> String {
    let grants = if let Who::Acl(g) = who { Some(g) } else { None };
    let (core, _g) = world(
        &format!("sql3738-role-{who:?}-{extended}-{in_tx}"),
        grants,
        !in_tx,
    );
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut txn = core.new_session_transaction();
    tx_ok(&core, "alice", &mut owner, &mut txn, "BEGIN");
    if in_tx {
        for q in PUBLIC_DDL {
            let r = tx(&core, "alice", &mut owner, &mut txn, q);
            assert!(r.is_ok(), "DDL stage: {q}: {}", verdict(&r));
        }
    }
    let r = if extended {
        ext(&core, "alice", &mut subject, &mut txn, sql)
    } else {
        tx(&core, "alice", &mut subject, &mut txn, sql)
    };
    let status = txn.status();
    let (audit, rows) = if status == TransactionStatus::Failed {
        ("-".to_string(), "-".to_string())
    } else {
        (
            probe_in_tx(
                &core,
                &mut owner,
                &mut txn,
                "SELECT tg FROM audit ORDER BY tg",
            ),
            probe_in_tx(
                &core,
                &mut owner,
                &mut txn,
                "SELECT id FROM s.t ORDER BY id",
            ),
        )
    };
    let _ = tx(&core, "alice", &mut owner, &mut txn, "ROLLBACK");
    // 拒否・成功のどちらでも ROLLBACK の後は確定済みの状態に戻る。
    assert_eq!(
        probe_auto(&core, "alice", "SELECT id FROM s.t ORDER BY id"),
        "1;2;3"
    );
    assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "");
    format!("{}|{:?}|{}|{}", verdict(&r), status, audit, rows)
}

const OK_T: &str = "TRUNCATE|InTransaction|tg_t|";
const OK_C: &str = "TRUNCATE|InTransaction|tg_c|1;2;3";
/// ACL の対象の拡張クエリが DDL 済みの Tx で受ける固定文言（名前・存在・件数を含まない）。基準より広く通らない。
const A0: &str = "0A000|not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet|InTransaction||1;2;3";
/// 簡易クエリの権限拒否（文が `Failed` にする）。
const D_S: &str = "42501|permission denied for relation|Failed|-|-";
/// 拡張クエリの権限拒否（Bind の段で止まり、Tx は `InTransaction` のまま）。
const D_E: &str = "42501|permission denied for relation|InTransaction||1;2;3";

const T: &str = "TRUNCATE s.t";
const C: &str = "TRUNCATE s.par CASCADE";

/// 期待表。`(主体, 拡張か, 文, 基準, DDL を積んだ Tx)`。
fn table() -> Vec<(Who, bool, &'static str, &'static str, &'static str)> {
    let mut v = Vec::new();
    for (ext, stmt, ok) in [
        (false, T, OK_T),
        (false, C, OK_C),
        (true, T, OK_T),
        (true, C, OK_C),
    ] {
        // 運用者（未束縛）: 簡易・拡張とも受理。
        v.push((Who::Operator, ext, stmt, ok, ok));
        // 束縛ロール（運用者権限つき・初期ロールの全権限・その両方）は所有者相当で、簡易・拡張とも基準と一致して受理する
        // （Issue #3744）。
        for who in [Who::RoleDdl, Who::Bootstrap, Who::BootstrapDdl] {
            v.push((who, ext, stmt, ok, ok));
        }
    }
    let acl = |g| Who::Acl(g);
    use Grants::*;
    v.extend([
        (acl(TruncateT), false, T, OK_T, OK_T),
        (acl(TruncateT), false, C, D_S, D_S),
        (acl(TruncateT), true, T, OK_T, A0),
        (acl(TruncateT), true, C, D_E, D_E),
        (acl(None), false, T, D_S, D_S),
        (acl(None), false, C, D_S, D_S),
        (acl(None), true, T, D_E, D_E),
        (acl(None), true, C, D_E, D_E),
        (acl(TruncatePar), false, T, D_S, D_S),
        (acl(TruncatePar), false, C, D_S, D_S),
        (acl(TruncatePar), true, T, D_E, D_E),
        (acl(TruncatePar), true, C, D_S, A0),
        (acl(TruncateTNoInsert), false, T, D_S, D_S),
        (acl(TruncateTNoInsert), false, C, D_S, D_S),
        (acl(TruncateTNoInsert), true, T, D_S, A0),
        (acl(TruncateTNoInsert), true, C, D_E, D_E),
        (acl(TruncateParChi), false, T, D_S, D_S),
        (acl(TruncateParChi), false, C, OK_C, OK_C),
        (acl(TruncateParChi), true, T, D_E, D_E),
        (acl(TruncateParChi), true, C, OK_C, A0),
        (acl(TruncateTRevoked), false, T, D_S, D_S),
        (acl(TruncateTRevoked), true, T, D_E, D_E),
    ]);
    v
}

/// 主体ごとの `BEGIN` → DDL（所有者）→ `TRUNCATE`（主体）の結果表（簡易・拡張）。基準（同じ DDL を確定させた世界の Tx）と
/// DDL を積んだ Tx の両方を絶対値で固定する。権限の再判定は `CASCADE` の閉包の全表に及び、確定済みの `REVOKE` の後に古い権限で
/// 通らない。DDL 済みの Tx の方が基準より広く通る形は無い（ACL の対象の拡張クエリは固定文言の `0A000`。意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3818 の実装記録」
#[test]
fn bound_role_matrix_for_truncate_after_ddl_is_pinned() {
    let mut bad = Vec::new();
    for (who, extended, sql, want_base, want_tx) in table() {
        let base = cell(who, extended, false, sql);
        let got = cell(who, extended, true, sql);
        if base != want_base || got != want_tx {
            bad.push(format!(
                "{who:?} ext={extended} {sql}: base={base} tx={got}"
            ));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// DDL 権限のない主体（初期ロールの全権限・ACL の対象）が自分で DDL を積もうとすると、DDL の段で `42501`。Tx は `Failed` になり、
/// 後続の `TRUNCATE` は `25P02`（簡易）。DDL 済みの Tx に到達しない（`TRUNCATE` 側の新しい経路は無い）。
#[test]
fn principals_without_ddl_stop_at_the_ddl_stage() {
    let cases = [
        (Who::Bootstrap, None),
        (Who::Acl(Grants::TruncateT), Some(Grants::TruncateT)),
        (Who::Acl(Grants::None), Some(Grants::None)),
    ];
    for (who, grants) in cases {
        for extended in [false, true] {
            let (core, _g) = world(
                &format!("sql3738-ddlstage-{who:?}-{extended}"),
                grants,
                false,
            );
            let mut s = principal(who);
            let mut txn = core.new_session_transaction();
            tx_ok(&core, "alice", &mut s, &mut txn, "BEGIN");
            let d = tx(&core, "alice", &mut s, &mut txn, PUBLIC_DDL[0]);
            assert_eq!(verdict(&d), "42501|permission denied", "{who:?}");
            let r = if extended {
                ext(&core, "alice", &mut s, &mut txn, "TRUNCATE s.t")
            } else {
                tx(&core, "alice", &mut s, &mut txn, "TRUNCATE s.t")
            };
            // 拡張クエリの Parse は権限のない表の解決の段で `42501`（`Failed` の Tx の `25P02` より先）。
            let want = if who == Who::Acl(Grants::None) && extended {
                "42501|permission denied for relation"
            } else {
                "25P02|current transaction is aborted, commands ignored until end of transaction block"
            };
            assert_eq!(verdict(&r), want, "{who:?} extended={extended}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "{who:?}");
            let _ = tx(&core, "alice", &mut s, &mut txn, "ROLLBACK");
            assert_eq!(
                probe_auto(&core, "alice", "SELECT id FROM s.t ORDER BY id"),
                "1;2;3"
            );
            assert_eq!(probe_auto(&core, "alice", "SELECT tg FROM audit"), "");
        }
    }
}
