//! DDL を積んだ Tx の `MERGE` の束縛ロールの結果表（SQL-79・SQL-80 のポインタ、Issue #3977。設計記録:
//! `docs/design/explicit-transaction.md` の「#3977 の実装記録」。手本は `sql3743_roles.rs`・`sql3738_roles_matrix.rs`）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `MERGE` だけを
//! 各主体のセッションで流す。DDL 段の成功を assert してから主体の文を流すため、主体が DDL を積めずに DDL 済みの Tx へ
//! 届かない誤りを避けられる。基準は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。
//! 権限の要件は WHEN 句に現れた操作ごとに INSERT・UPDATE・DELETE、元に SELECT（SQL-79 のポインタ）。

use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3743_common::{auto, code, ext, ok, operator, run, shown, world, World};
use crate::sql3977_common::*;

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
    /// ACL の対象 `rb`。付与は [`Grant`]。
    Acl(Grant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grant {
    /// `t` に SELECT・INSERT・UPDATE・DELETE、`u` に SELECT。
    Full,
    /// `t` に SELECT・UPDATE、`u` に SELECT（INSERT・DELETE の句を含む文は権限不足）。
    UpdateOnly,
    /// `u` の SELECT が無い。
    NoSource,
    /// 何も付与しない。
    Nothing,
    /// `Full` を付与した後、確定済みの `REVOKE DELETE ON t` で一部を取り消した後（古い権限で通らない）。
    RevokedDelete,
    /// `Full` を付与した後、確定済みの `REVOKE` ですべて取り消した後。
    RevokedAll,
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

const FULL_T: &str = "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO rb";
const SEL_U: &str = "GRANT SELECT ON u TO rb";

fn grants(who: Who) -> Vec<&'static str> {
    match who {
        Who::Acl(Grant::Full) => vec![FULL_T, SEL_U],
        Who::Acl(Grant::UpdateOnly) => vec!["GRANT SELECT, UPDATE ON t TO rb", SEL_U],
        Who::Acl(Grant::NoSource) => vec![FULL_T],
        Who::Acl(Grant::RevokedDelete) => {
            vec![FULL_T, SEL_U, "REVOKE DELETE ON t FROM rb"]
        }
        Who::Acl(Grant::RevokedAll) => vec![
            FULL_T,
            SEL_U,
            "REVOKE SELECT, INSERT, UPDATE, DELETE ON t FROM rb",
            "REVOKE SELECT ON u FROM rb",
        ],
        _ => vec![],
    }
}

fn world_for(label: &str, who: Who, ddl_committed: bool, others: bool) -> World {
    let w = world(label);
    seed(&w, false, others, 0);
    let mut op = operator("alice");
    auto(&w, "alice", &mut op, "CREATE ROLE ra");
    auto(&w, "alice", &mut op, "CREATE ROLE rb");
    let mut own = principal(Who::RoleDdl);
    for q in grants(who) {
        auto(&w, "alice", &mut own, q);
    }
    if ddl_committed {
        auto(&w, "alice", &mut own, DDL);
    }
    w
}

/// 1 セル: 主体の `MERGE` の簡約表示（Tx の状態つき）。受理されたときは、同じ Tx の所有者の目線の `t` の読みを続ける
/// （書き込みが起きたことの観測）。
fn cell(who: Who, extended: bool, in_tx: bool, others: bool) -> String {
    let w = world_for(
        &format!("sql3977ro-{who:?}-{extended}-{in_tx}-{others}"),
        who,
        !in_tx,
        others,
    );
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut t = begin_with_ddl(&w, &mut owner, in_tx);
    let r = if extended {
        ext(&w.core, "alice", &mut subject, &mut t, M_ALL)
    } else {
        run(&w.core, "alice", &mut subject, &mut t, M_ALL)
    };
    let mut out = format!("{} [{:?}]", brief(&r), t.status());
    if t.status() == TransactionStatus::InTransaction && r.is_ok() {
        let read = run(&w.core, "alice", &mut owner, &mut t, READ_T);
        out.push_str(&format!(" {}", shown(&read)));
    }
    let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
    out
}

/// 結果の要約: 受理は `MERGE <rows_affected>`、拒否は `<SQLSTATE>: <文言>`。
fn brief(r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(engine::sql::SqlOutcome::Returning(q)) => format!("MERGE {}", q.rows_affected),
        Ok(engine::sql::SqlOutcome::Merge(m)) => format!("MERGE {}", m.rows_affected),
        Ok(other) => format!("{other:?}"),
        Err(_) => shown(r),
    }
}

const OK: &str = "MERGE 3 [InTransaction] SELECT 3 [1,a,ua;3,c,NULL;9,new,new]";
/// 簡易クエリの権限拒否（文が `Failed` にする）。固定文言で、名前・存在・件数を含まない。
const D_S: &str = "42501: permission denied for relation [Failed]";
/// 拡張クエリの権限拒否（Bind の段で止まり、Tx は `InTransaction` のまま）。
const D_E: &str = "42501: permission denied for relation [InTransaction]";
/// ACL の対象の拡張クエリは DDL 済みの Tx で固定文言（基準より広く通らない）。
const A0: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [InTransaction]";

/// 期待表。`(主体, 拡張か, 基準, DDL を積んだ Tx)`。
fn table() -> Vec<(Who, bool, &'static str, &'static str)> {
    use Grant::*;
    let mut v = Vec::new();
    // 運用者・束縛ロール（運用者権限つき・初期ロールの全権限・その両方）は所有者相当で、簡易・拡張とも基準と一致して受理する。
    for who in [
        Who::Operator,
        Who::RoleDdl,
        Who::Bootstrap,
        Who::BootstrapDdl,
    ] {
        v.push((who, false, OK, OK));
        v.push((who, true, OK, OK));
    }
    v.extend([
        (Who::Acl(Full), false, OK, OK),
        (Who::Acl(Full), true, OK, A0),
    ]);
    // 権限が足りない主体は DDL の有無によらず同じ `42501`。UPDATE だけの付与は INSERT・DELETE の句を含む文に広がらず、
    // 確定済みの `REVOKE`（一部・全部）の後に古い権限で通る経路も無い。
    for g in [UpdateOnly, NoSource, Nothing, RevokedDelete, RevokedAll] {
        v.push((Who::Acl(g), false, D_S, D_S));
        v.push((Who::Acl(g), true, D_E, D_E));
    }
    v
}

/// 主体ごとの `BEGIN` → DDL（所有者）→ `MERGE`（主体）の結果表（簡易・拡張）。基準と DDL を積んだ Tx の両方を絶対値で固定し、
/// 他テナント（bob・carol）の行の有無でも変わらない。ACL の対象の拡張クエリは DDL 済みの Tx で固定文言の `0A000` で、
/// 基準より広く通らない（#3818 の意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn bound_role_matrix_for_merge_after_ddl_is_pinned_per_principal_and_entry() {
    for (who, extended, base, ddl) in table() {
        for others in [false, true] {
            assert_eq!(
                cell(who, extended, false, others),
                base,
                "{who:?} ext={extended} others={others}: base"
            );
            assert_eq!(
                cell(who, extended, true, others),
                ddl,
                "{who:?} ext={extended} others={others}: ddl"
            );
        }
    }
}

/// UPDATE の句だけの `MERGE` は UPDATE と元の SELECT の付与だけで通る（権限は句ごとに足りるかで決まり、INSERT・DELETE の
/// 句が無ければそれらの権限は要らない）。基準と DDL を積んだ Tx で一致する。
#[test]
fn update_only_grant_suffices_for_an_update_only_merge() {
    let m = "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body";
    for in_tx in [false, true] {
        let w = world_for(
            &format!("sql3977ro-upd-{in_tx}"),
            Who::Acl(Grant::UpdateOnly),
            !in_tx,
            false,
        );
        let mut owner = principal(Who::RoleDdl);
        let mut subject = principal(Who::Acl(Grant::UpdateOnly));
        let mut t = begin_with_ddl(&w, &mut owner, in_tx);
        let r = run(&w.core, "alice", &mut subject, &mut t, m);
        assert_eq!(brief(&r), "MERGE 2", "in_tx={in_tx}");
        assert_eq!(t.status(), TransactionStatus::InTransaction);
        let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
    }
}

/// 同じ Tx の中の `REVOKE`（DDL の後）は、主体の `MERGE` に古い権限で通る経路を残さない。DDL 済みの Tx は guarded で固定文言の
/// `0A000`、`REVOKE` を確定させた基準の世界は `42501`。どちらも拒否（SQLSTATE だけの過剰拒否。意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#4155 の整理記録」
#[test]
fn revoke_in_the_same_tx_never_leaves_the_stale_privilege_usable() {
    for extended in [false, true] {
        for others in [false, true] {
            // 基準: DDL と `REVOKE` を確定させた世界。
            let w = world_for(
                "sql3977ro-rv-base",
                Who::Acl(Grant::RevokedAll),
                true,
                others,
            );
            let mut owner = principal(Who::RoleDdl);
            let mut subject = principal(Who::Acl(Grant::RevokedAll));
            let mut t = begin_with_ddl(&w, &mut owner, false);
            let r = if extended {
                ext(&w.core, "alice", &mut subject, &mut t, M_ALL)
            } else {
                run(&w.core, "alice", &mut subject, &mut t, M_ALL)
            };
            assert_eq!(code(&r), "42501", "base ext={extended}");
            let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");

            // 同じ Tx: 付与は確定済みで、DDL と `REVOKE` を同じ Tx に積む。
            let w = world_for("sql3977ro-rv-tx", Who::Acl(Grant::Full), false, others);
            let mut owner = principal(Who::RoleDdl);
            let mut subject = principal(Who::Acl(Grant::Full));
            let mut t = begin_with_ddl(&w, &mut owner, true);
            for q in [
                "REVOKE SELECT, INSERT, UPDATE, DELETE ON t FROM rb",
                "REVOKE SELECT ON u FROM rb",
            ] {
                ok(&w.core, "alice", &mut owner, &mut t, q);
            }
            let r = if extended {
                ext(&w.core, "alice", &mut subject, &mut t, M_ALL)
            } else {
                run(&w.core, "alice", &mut subject, &mut t, M_ALL)
            };
            // 簡易クエリは guarded（権限・ポリシー・ロール・トリガの DDL の後）、拡張クエリは ACL の対象の一般の拒否が先に当たる。
            // どちらも固定文言の `0A000` で、古い権限で通らない。
            assert_eq!(code(&r), "0A000", "ext={extended}: {}", shown(&r));
            let want = if extended {
                "after DDL inside a transaction block"
            } else {
                "after privilege, policy, role or trigger DDL"
            };
            assert!(shown(&r).contains(want), "ext={extended}: {}", shown(&r));
            let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
        }
    }
}

/// ACL の対象が自分で DDL を流しても DDL 済みの Tx には到達しない（DDL の段で `42501`、Tx は `Failed`）。到達してしまえば
/// 上の表の拒否の前提が崩れるため、この前提を独立に固定する。
#[test]
fn acl_principal_cannot_stack_its_own_ddl_before_a_merge() {
    let w = world_for("sql3977ro-own-ddl", Who::Acl(Grant::Full), false, false);
    let mut subject = principal(Who::Acl(Grant::Full));
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut subject, &mut t, "BEGIN");
    let r = run(&w.core, "alice", &mut subject, &mut t, DDL);
    assert_eq!(code(&r), "42501", "{}", shown(&r));
    assert_eq!(t.status(), TransactionStatus::Failed);
}
