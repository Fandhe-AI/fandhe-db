//! DDL を積んだ Tx の `UPDATE ... FROM`・`DELETE ... USING` の束縛ロールの結果表（SQL-53・SQL-80 のポインタ、Issue #4231。
//! 設計記録: `docs/design/explicit-transaction.md` の「#4231 の実装記録」。手本は `sql3977_roles.rs`）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の結合 DML だけを
//! 各主体のセッションで流す。DDL 段の成功を assert してから主体の文を流すため、主体が DDL を積めずに DDL 済みの Tx へ
//! 届かない誤りを避けられる。基準は「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。
//! 権限の要件は、書き込み先に SELECT と動詞（UPDATE／DELETE）、元に SELECT。

use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;

use crate::sql3743_common::{auto, code, ext, ok, operator, run, shown, world, World};
use crate::sql4231_common::*;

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
    /// 文と別の動詞だけ（`UPDATE ... FROM` には DELETE、`DELETE ... USING` には UPDATE）と `t`・`u` の SELECT。
    WrongVerb,
    /// `u` の SELECT が無い。
    NoSource,
    /// 何も付与しない。
    Nothing,
    /// `Full` を付与した後、確定済みの `REVOKE`（文の動詞）で一部を取り消した後（古い権限で通らない）。
    RevokedVerb,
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

/// 形（0 が `UPDATE ... FROM`、1 が `DELETE ... USING`）ごとの文の動詞と、別の動詞。
fn verbs(form: usize) -> (&'static str, &'static str) {
    if form == 0 {
        ("UPDATE", "DELETE")
    } else {
        ("DELETE", "UPDATE")
    }
}

fn grants(who: Who, form: usize) -> Vec<String> {
    let (verb, other) = verbs(form);
    match who {
        Who::Acl(Grant::Full) => vec![FULL_T.into(), SEL_U.into()],
        Who::Acl(Grant::WrongVerb) => {
            vec![format!("GRANT SELECT, {other} ON t TO rb"), SEL_U.into()]
        }
        Who::Acl(Grant::NoSource) => vec![FULL_T.into()],
        Who::Acl(Grant::RevokedVerb) => vec![
            FULL_T.into(),
            SEL_U.into(),
            format!("REVOKE {verb} ON t FROM rb"),
        ],
        Who::Acl(Grant::RevokedAll) => vec![
            FULL_T.into(),
            SEL_U.into(),
            "REVOKE SELECT, INSERT, UPDATE, DELETE ON t FROM rb".into(),
            "REVOKE SELECT ON u FROM rb".into(),
        ],
        _ => vec![],
    }
}

fn world_for(label: &str, who: Who, form: usize, ddl_committed: bool, others: bool) -> World {
    let w = world(label);
    seed(&w, false, others, 0);
    let mut op = operator("alice");
    auto(&w, "alice", &mut op, "CREATE ROLE ra");
    auto(&w, "alice", &mut op, "CREATE ROLE rb");
    let mut own = principal(Who::RoleDdl);
    for q in grants(who, form) {
        auto(&w, "alice", &mut own, &q);
    }
    if ddl_committed {
        auto(&w, "alice", &mut own, DDL);
    }
    w
}

/// 1 セル: 主体の結合 DML の簡約表示（Tx の状態つき）。受理されたときは、同じ Tx の所有者の目線の `t` の読みを続ける
/// （書き込みが起きたことの観測）。
fn cell(who: Who, form: usize, extended: bool, in_tx: bool, others: bool) -> String {
    let stmt = FORMS[form].1;
    let w = world_for(
        &format!("sql4231ro-{who:?}-{form}-{extended}-{in_tx}-{others}"),
        who,
        form,
        !in_tx,
        others,
    );
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut t = begin_with_ddl(&w, &mut owner, in_tx);
    let r = if extended {
        ext(&w.core, "alice", &mut subject, &mut t, stmt)
    } else {
        run(&w.core, "alice", &mut subject, &mut t, stmt)
    };
    let mut out = format!("{} [{:?}]", brief(&r), t.status());
    if t.status() == TransactionStatus::InTransaction && r.is_ok() {
        let read = run(&w.core, "alice", &mut owner, &mut t, READ_T);
        out.push_str(&format!(" {}", shown(&read)));
    }
    let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
    out
}

/// 結果の要約: 受理は `DML <rows_affected>`、拒否は `<SQLSTATE>: <文言>`。
fn brief(r: &Result<engine::sql::SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(engine::sql::SqlOutcome::Returning(q)) => format!("DML {}", q.rows_affected),
        Ok(other) => format!("{other:?}"),
        Err(_) => shown(r),
    }
}

/// 受理の観測（形ごと）。`UPDATE ... FROM` は `t` の 1・2 行目の `extra` が `u.body` になり、`DELETE ... USING` は 1・2 行目が消える。
const OK_U: &str = "DML 2 [InTransaction] SELECT 3 [1,a,ua;2,b,del;3,c,NULL]";
const OK_D: &str = "DML 2 [InTransaction] SELECT 1 [3,c,NULL]";
/// 簡易クエリの権限拒否（文が `Failed` にする）。固定文言で、名前・存在・件数を含まない。
const D_S: &str = "42501: permission denied for relation [Failed]";
/// 拡張クエリの権限拒否（Bind の段で止まり、Tx は `InTransaction` のまま）。
const D_E: &str = "42501: permission denied for relation [InTransaction]";
/// ACL の対象の拡張クエリは DDL 済みの Tx で固定文言（基準より広く通らない）。
const A0: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [InTransaction]";

/// 期待表。`(主体, 拡張か, 基準, DDL を積んだ Tx)`。
fn table(form: usize) -> Vec<(Who, bool, &'static str, &'static str)> {
    use Grant::*;
    let ok = if form == 0 { OK_U } else { OK_D };
    let mut v = Vec::new();
    // 運用者・束縛ロール（運用者権限つき・初期ロールの全権限・その両方）は所有者相当で、簡易・拡張とも基準と一致して受理する。
    for who in [
        Who::Operator,
        Who::RoleDdl,
        Who::Bootstrap,
        Who::BootstrapDdl,
    ] {
        v.push((who, false, ok, ok));
        v.push((who, true, ok, ok));
    }
    v.extend([
        (Who::Acl(Full), false, ok, ok),
        (Who::Acl(Full), true, ok, A0),
    ]);
    // 権限が足りない主体は DDL の有無によらず同じ `42501`。別の動詞だけの付与は文に広がらず、確定済みの `REVOKE`
    // （一部・全部）の後に古い権限で通る経路も無い。
    for g in [WrongVerb, NoSource, Nothing, RevokedVerb, RevokedAll] {
        v.push((Who::Acl(g), false, D_S, D_S));
        v.push((Who::Acl(g), true, D_E, D_E));
    }
    v
}

/// 主体ごとの `BEGIN` → DDL（所有者）→ 結合 DML（主体）の結果表（2 形 × 簡易・拡張）。基準と DDL を積んだ Tx の両方を絶対値で
/// 固定し、他テナント（bob・carol）の行の有無でも変わらない。ACL の対象の拡張クエリは DDL 済みの Tx で固定文言の `0A000` で、
/// 基準より広く通らない（#3818・#3533 の残件）。
// tracked: #3533
#[test]
fn bound_role_matrix_for_joined_dml_after_ddl_is_pinned_per_principal_and_entry() {
    let mut diffs = Vec::new();
    for form in 0..2 {
        for (who, extended, base, ddl) in table(form) {
            for others in [false, true] {
                let got = cell(who, form, extended, false, others);
                if got != base {
                    diffs.push(format!(
                        "{who:?} f={form} ext={extended} others={others} base: {got}"
                    ));
                }
                let got = cell(who, form, extended, true, others);
                if got != ddl {
                    diffs.push(format!(
                        "{who:?} f={form} ext={extended} others={others} ddl: {got}"
                    ));
                }
            }
        }
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
}

/// 他テナントの有無で、拒否の文言・Tx の状態が変わらず、他テナントの名前を含まない（存在を漏らさない）。
#[test]
fn denials_never_mention_other_tenants() {
    for form in 0..2 {
        for extended in [false, true] {
            let a = cell(Who::Acl(Grant::Nothing), form, extended, true, false);
            let b = cell(Who::Acl(Grant::Nothing), form, extended, true, true);
            assert_eq!(a, b, "f={form} ext={extended}");
            for needle in ["bob", "carol"] {
                assert!(!b.contains(needle), "{b}");
            }
        }
    }
}

/// 文の動詞と SELECT だけの付与で通る（基準と DDL を積んだ Tx で一致）。
#[test]
fn exact_verb_grant_suffices_for_the_joined_form() {
    for (form, (_, stmt)) in FORMS.iter().enumerate() {
        let (verb, _) = verbs(form);
        let want = if form == 0 { OK_U } else { OK_D };
        for in_tx in [false, true] {
            let w = world_for(
                &format!("sql4231ro-exact-{form}-{in_tx}"),
                Who::Acl(Grant::Nothing),
                form,
                !in_tx,
                false,
            );
            let mut own = principal(Who::RoleDdl);
            for q in [
                format!("GRANT SELECT, {verb} ON t TO rb"),
                SEL_U.to_string(),
            ] {
                auto(&w, "alice", &mut own, &q);
            }
            let mut owner = principal(Who::RoleDdl);
            let mut subject = principal(Who::Acl(Grant::Nothing));
            let mut t = begin_with_ddl(&w, &mut owner, in_tx);
            let r = run(&w.core, "alice", &mut subject, &mut t, stmt);
            let mut out = format!("{} [{:?}]", brief(&r), t.status());
            let read = run(&w.core, "alice", &mut owner, &mut t, READ_T);
            out.push_str(&format!(" {}", shown(&read)));
            assert_eq!(out, want, "form={form} in_tx={in_tx}");
            let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
        }
    }
}

/// 同じ Tx の中の `REVOKE`（DDL の後）は、主体の結合 DML に古い権限で通る経路を残さない。DDL 済みの Tx は guarded で固定文言の
/// `0A000`、`REVOKE` を確定させた基準の世界は `42501`。どちらも拒否（SQLSTATE だけの過剰拒否。#3533 の残件）。
// tracked: #3533
#[test]
fn revoke_in_the_same_tx_never_leaves_the_stale_privilege_usable() {
    for (form, (_, stmt)) in FORMS.iter().enumerate() {
        for extended in [false, true] {
            for others in [false, true] {
                // 基準: DDL と `REVOKE` を確定させた世界。
                let w = world_for(
                    "sql4231ro-rv-base",
                    Who::Acl(Grant::RevokedAll),
                    form,
                    true,
                    others,
                );
                let mut owner = principal(Who::RoleDdl);
                let mut subject = principal(Who::Acl(Grant::RevokedAll));
                let mut t = begin_with_ddl(&w, &mut owner, false);
                let r = if extended {
                    ext(&w.core, "alice", &mut subject, &mut t, stmt)
                } else {
                    run(&w.core, "alice", &mut subject, &mut t, stmt)
                };
                assert_eq!(code(&r), "42501", "base f={form} ext={extended}");
                let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");

                // 同じ Tx: 付与は確定済みで、DDL と `REVOKE` を同じ Tx に積む。
                let w = world_for(
                    "sql4231ro-rv-tx",
                    Who::Acl(Grant::Full),
                    form,
                    false,
                    others,
                );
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
                    ext(&w.core, "alice", &mut subject, &mut t, stmt)
                } else {
                    run(&w.core, "alice", &mut subject, &mut t, stmt)
                };
                assert_eq!(code(&r), "0A000", "f={form} ext={extended}: {}", shown(&r));
                let want = if extended {
                    "after DDL inside a transaction block"
                } else {
                    "after privilege, policy, role or trigger DDL"
                };
                assert!(
                    shown(&r).contains(want),
                    "f={form} ext={extended}: {}",
                    shown(&r)
                );
                let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
            }
        }
    }
}

/// ACL の対象が自分で DDL を流しても DDL 済みの Tx には到達しない（DDL の段で `42501`、Tx は `Failed`）。到達してしまえば
/// 上の表の拒否の前提が崩れるため、この前提を独立に固定する。
#[test]
fn acl_principal_cannot_stack_its_own_ddl_before_a_joined_dml() {
    let w = world_for("sql4231ro-own-ddl", Who::Acl(Grant::Full), 0, false, false);
    let mut subject = principal(Who::Acl(Grant::Full));
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut subject, &mut t, "BEGIN");
    let r = run(&w.core, "alice", &mut subject, &mut t, DDL);
    assert_eq!(code(&r), "42501", "{}", shown(&r));
    assert_eq!(t.status(), TransactionStatus::Failed);
}
