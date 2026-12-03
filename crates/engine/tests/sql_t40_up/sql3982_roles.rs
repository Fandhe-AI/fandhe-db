//! `dropped` の Tx の `INSERT`・`INSERT ... SELECT`（`ON CONFLICT DO UPDATE` を含む）の束縛ロールの結果表（SQL-80・TABLE-45
//! のポインタ、Issue #3982。設計記録: `docs/design/explicit-transaction.md` の「#3982 の実装記録」。手本は
//! `sql3977_roles.rs`・`sql3737_sessions_and_roles.rs`）。
//!
//! DROP は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `INSERT` だけを
//! 各主体のセッションで流す。DDL 段の成功を assert してから主体の文を流すため、主体が DDL を積めずに `dropped` の Tx へ
//! 届かない誤りを避けられる。基準は「同じ DROP を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。トリガ本体は
//! 呼び出し側（invoker）の権限で動くため、`audit` への INSERT の権限も要る。

use engine::sql::mode::SessionState;
use engine::sql::transaction::TransactionStatus;
use engine::sql::SqlOutcome;

use crate::sql3743_common::{auto, code, ext, ok, operator, run, shown, world, World};
use crate::sql3982_common::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 運用者権限つきの未束縛セッション。
    Operator,
    /// 運用者権限つきの束縛ロール（所有者。DROP を積む主体）。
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
    /// `s` の USAGE、`s.t` の SELECT・INSERT・UPDATE、`src` の SELECT、`audit` の INSERT。
    Full,
    /// `s.t` の INSERT が無い。
    NoInsert,
    /// `src` の SELECT が無い（`INSERT ... SELECT`）。
    NoSource,
    /// `s.t` の UPDATE が無い（`DO UPDATE`）。
    NoUpdate,
    /// `audit` の INSERT が無い（トリガ本体の権限不足）。
    NoAudit,
    /// 何も付与しない。
    Nothing,
    /// `Full` を付与した後、確定済みの `REVOKE` で `s.t` の INSERT を取り消した後。
    RevokedInsert,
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

const USAGE: &str = "GRANT USAGE ON SCHEMA s TO rb";
const T_ALL: &str = "GRANT SELECT, INSERT, UPDATE ON s.t TO rb";
const SEL_SRC: &str = "GRANT SELECT ON src TO rb";
const INS_AUDIT: &str = "GRANT INSERT ON audit TO rb";

fn grants(who: Who) -> Vec<&'static str> {
    match who {
        Who::Acl(Grant::Full) => vec![USAGE, T_ALL, SEL_SRC, INS_AUDIT],
        Who::Acl(Grant::NoInsert) => {
            vec![
                USAGE,
                "GRANT SELECT, UPDATE ON s.t TO rb",
                SEL_SRC,
                INS_AUDIT,
            ]
        }
        Who::Acl(Grant::NoSource) => vec![USAGE, T_ALL, INS_AUDIT],
        Who::Acl(Grant::NoUpdate) => {
            vec![
                USAGE,
                "GRANT SELECT, INSERT ON s.t TO rb",
                SEL_SRC,
                INS_AUDIT,
            ]
        }
        Who::Acl(Grant::NoAudit) => vec![USAGE, T_ALL, SEL_SRC],
        Who::Acl(Grant::RevokedInsert) => {
            vec![
                USAGE,
                T_ALL,
                SEL_SRC,
                INS_AUDIT,
                "REVOKE INSERT ON s.t FROM rb",
            ]
        }
        Who::Acl(Grant::RevokedAll) => vec![
            USAGE,
            T_ALL,
            SEL_SRC,
            INS_AUDIT,
            "REVOKE SELECT, INSERT, UPDATE ON s.t FROM rb",
            "REVOKE SELECT ON src FROM rb",
            "REVOKE INSERT ON audit FROM rb",
        ],
        _ => vec![],
    }
}

fn world_for(label: &str, form: usize, who: Who, drop_committed: bool, others: bool) -> World {
    let w = world(label);
    seed(&w, form, drop_committed, others, 0);
    let mut op = operator("alice");
    // ACL の対象 `rb` は 2 番目のロール（束縛する ID は 2）。
    auto(&w, "alice", &mut op, "CREATE ROLE ra");
    auto(&w, "alice", &mut op, "CREATE ROLE rb");
    let mut own = principal(Who::RoleDdl);
    for q in grants(who) {
        auto(&w, "alice", &mut own, q);
    }
    w
}

/// 結果の要約: 受理は `INSERT <rows_affected>`、拒否は `<SQLSTATE>: <文言>`。
fn brief(r: &Result<SqlOutcome, engine::sql::allowlist::SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Insert(o)) => format!("INSERT {}", o.rows_affected),
        Ok(other) => format!("{other:?}"),
        Err(_) => shown(r),
    }
}

/// 1 セル: 主体の文の簡約表示（Tx の状態つき）。受理されたときは、同じ Tx の所有者の目線の `s.t`・`audit` の読みを続ける
/// （書き込みが起きたことの観測）。
fn cell(sql: &str, form: usize, who: Who, extended: bool, in_tx: bool, others: bool) -> String {
    let w = world_for(
        &format!("sql3982ro-{form}-{who:?}-{extended}-{in_tx}-{others}"),
        form,
        who,
        !in_tx,
        others,
    );
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut t = begin_with_drop(&w, &mut owner, in_tx);
    let r = if extended {
        ext(&w.core, "alice", &mut subject, &mut t, sql)
    } else {
        run(&w.core, "alice", &mut subject, &mut t, sql)
    };
    let mut out = format!("{} [{:?}]", brief(&r), t.status());
    if t.status() == TransactionStatus::InTransaction && r.is_ok() {
        out.push_str(&format!(
            " {}",
            probes(&w, &mut owner, &mut t)[..2].join(" | ")
        ));
    }
    let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
    out
}

/// 簡易クエリの権限拒否（文が `Failed` にする）。固定文言で、名前・存在・件数を含まない。
const D_S: &str = "42501: permission denied for relation [Failed]";
/// `s` の USAGE も無い主体の簡易クエリの拒否（関係名を含まない固定文言）。
const D_N: &str = "42501: permission denied [Failed]";
/// 拡張クエリの権限拒否（Bind の段で止まり、Tx は `InTransaction` のまま）。
const D_E: &str = "42501: permission denied for relation [InTransaction]";
/// ACL の対象の拡張クエリは DDL 済みの Tx で固定文言（基準より広く通らない）。
const A0: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [InTransaction]";

/// 受理の主体の期待。文の形ごとに受理時の件数（`INSERT n`）を絶対値で固定し、所有者の目線の `s.t`・`audit` の読みは運用者の
/// 基準のセルを参照にして、他の主体・DROP を積んだ世界が同じ読みになることを確かめる。
fn accepted(form: usize) -> String {
    let reference = cell(FORMS[form].1, form, Who::Operator, false, false, false);
    let n = [2, 3, 2, 2][form];
    assert!(
        reference.starts_with(&format!("INSERT {n} [InTransaction] SELECT ")),
        "{reference}"
    );
    reference
}

/// 形ごとに、付与の不足で拒否される形か。`INSERT` の権限は常に要り、`src` は SELECT 形、`UPDATE` は `DO UPDATE` 形だけが要る。
fn denied(form: usize, g: Grant) -> bool {
    let select = form == 1 || form == 3;
    let do_update = form == 2 || form == 3;
    match g {
        Grant::Full => false,
        Grant::NoSource => select,
        Grant::NoUpdate => do_update,
        Grant::NoInsert
        | Grant::NoAudit
        | Grant::Nothing
        | Grant::RevokedInsert
        | Grant::RevokedAll => true,
    }
}

/// 主体ごとの `BEGIN` → DROP（所有者）→ 文（主体）の結果表（簡易・拡張）。基準と DROP を積んだ Tx の両方を絶対値で固定し、
/// 他テナント（bob・carol）の行の有無でも変わらない。ACL の対象の拡張クエリは DDL 済みの Tx で固定文言の `0A000` で、
/// 基準より広く通らない（#3744・#3818 の意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
#[test]
#[allow(clippy::needless_range_loop)]
fn bound_role_matrix_for_insert_after_drop_is_pinned_per_principal_and_entry() {
    use Grant::*;
    for form in 0..4 {
        let sql = FORMS[form].1;
        let mut principals: Vec<Who> = vec![
            Who::Operator,
            Who::RoleDdl,
            Who::Bootstrap,
            Who::BootstrapDdl,
        ];
        principals.extend(
            [
                Full,
                NoInsert,
                NoSource,
                NoUpdate,
                NoAudit,
                Nothing,
                RevokedInsert,
                RevokedAll,
            ]
            .map(Who::Acl),
        );
        for who in principals {
            for extended in [false, true] {
                let mut seen: Vec<String> = Vec::new();
                for others in [false, true] {
                    let base = cell(sql, form, who, extended, false, others);
                    let ddl = cell(sql, form, who, extended, true, others);
                    seen.push(base.clone());
                    seen.push(ddl.clone());
                }
                // 他テナントの有無で応答は変わらない。
                assert_eq!(
                    seen[0], seen[2],
                    "{form} {who:?} ext={extended}: base vs tenants"
                );
                assert_eq!(
                    seen[1], seen[3],
                    "{form} {who:?} ext={extended}: ddl vs tenants"
                );
                let (base, ddl) = (&seen[0], &seen[1]);
                match who {
                    Who::Acl(g) if denied(form, g) => {
                        // 拡張クエリは Bind の段で止まる拒否（`InTransaction` のまま）。トリガ本体の権限不足は実行で起きるため
                        // 簡易クエリと同じく `Failed` になる。`s` の USAGE も無い主体（付与なし）の簡易クエリだけは、
                        // 関係名を含まない別の固定文言（`permission denied`）になる。いずれも基準と DROP を積んだ Tx で一致する。
                        let d = match (extended, g) {
                            (false, Nothing) => D_N,
                            (true, NoAudit) | (false, _) => D_S,
                            (true, _) => D_E,
                        };
                        assert_eq!(base, d, "{form} {who:?} ext={extended}");
                        // ACL の対象の拡張クエリは、実行の段で拒否される形（トリガ本体）だけ DDL 済みの Tx の固定文言の `0A000`。
                        let want = if extended && g == NoAudit { A0 } else { d };
                        assert_eq!(ddl, want, "{form} {who:?} ext={extended}");
                    }
                    Who::Acl(_) => {
                        assert_eq!(*base, accepted(form), "{form} {who:?} ext={extended}");
                        if extended {
                            assert_eq!(ddl, A0, "{form} {who:?} ext={extended}");
                        } else {
                            assert_eq!(*ddl, accepted(form), "{form} {who:?} ext={extended}");
                        }
                    }
                    _ => {
                        assert_eq!(*base, accepted(form), "{form} {who:?} ext={extended}");
                        assert_eq!(*ddl, accepted(form), "{form} {who:?} ext={extended}");
                    }
                }
            }
        }
    }
}

/// 同じ Tx の中の `REVOKE`（DROP の後）は、主体の文に古い権限で通る経路を残さない。`s` の中の表への `REVOKE` は、表の DDL の後は
/// DDL の段で固定文言の `0A000` になり Tx が `Failed` になる（主体の文へは届かない）。公開表 `audit` への `REVOKE` は積めるが、
/// その後の主体の文は guarded（権限・ポリシー・ロール・トリガの DDL の後）で固定文言の `0A000`。`REVOKE` を確定させた基準の
/// 世界は `42501`。どちらも拒否（SQLSTATE だけの過剰拒否。受け皿 #3713）。
// tracked: #3713
#[test]
#[allow(clippy::needless_range_loop)]
fn revoke_in_the_same_tx_never_leaves_the_stale_privilege_usable() {
    for extended in [false, true] {
        for others in [false, true] {
            for form in 0..4 {
                let sql = FORMS[form].1;
                // 基準: DROP と `REVOKE` を確定させた世界。
                let w = world_for(
                    "sql3982ro-rv-base",
                    form,
                    Who::Acl(Grant::RevokedAll),
                    true,
                    others,
                );
                let mut owner = principal(Who::RoleDdl);
                let mut subject = principal(Who::Acl(Grant::RevokedAll));
                let mut t = begin_with_drop(&w, &mut owner, false);
                let r = if extended {
                    ext(&w.core, "alice", &mut subject, &mut t, sql)
                } else {
                    run(&w.core, "alice", &mut subject, &mut t, sql)
                };
                assert_eq!(code(&r), "42501", "base form={form} ext={extended}");
                let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");

                // 同じ Tx: 付与は確定済みで、DROP と `REVOKE` を同じ Tx に積む。
                let w = world_for(
                    "sql3982ro-rv-tx",
                    form,
                    Who::Acl(Grant::Full),
                    false,
                    others,
                );
                let mut owner = principal(Who::RoleDdl);
                let mut subject = principal(Who::Acl(Grant::Full));
                let mut t = begin_with_drop(&w, &mut owner, true);
                ok(
                    &w.core,
                    "alice",
                    &mut owner,
                    &mut t,
                    "REVOKE INSERT ON audit FROM rb",
                );
                let r = if extended {
                    ext(&w.core, "alice", &mut subject, &mut t, sql)
                } else {
                    run(&w.core, "alice", &mut subject, &mut t, sql)
                };
                assert_eq!(
                    code(&r),
                    "0A000",
                    "form={form} ext={extended}: {}",
                    shown(&r)
                );
                let want = if extended {
                    "after DDL inside a transaction block"
                } else {
                    "after privilege, policy, role or trigger DDL"
                };
                assert!(
                    shown(&r).contains(want),
                    "form={form} ext={extended}: {}",
                    shown(&r)
                );
                let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");

                // `s` の中の表への `REVOKE` は DDL の段で拒否され、Tx は `Failed` になる（主体の文へは届かない）。
                let w = world_for("sql3982ro-rv-s", form, Who::Acl(Grant::Full), false, others);
                let mut owner = principal(Who::RoleDdl);
                let mut t = begin_with_drop(&w, &mut owner, true);
                let r = run(
                    &w.core,
                    "alice",
                    &mut owner,
                    &mut t,
                    "REVOKE INSERT ON s.t FROM rb",
                );
                assert_eq!(code(&r), "0A000", "{}", shown(&r));
                assert!(
                    shown(&r).contains("after table or function DDL inside a transaction block"),
                    "{}",
                    shown(&r)
                );
                assert_eq!(t.status(), TransactionStatus::Failed);
                let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
            }
        }
    }
}

/// ACL の対象が自分で DROP を流しても `dropped` の Tx には到達しない（DDL の段で `42501`、Tx は `Failed`）。到達してしまえば
/// 上の表の拒否の前提が崩れるため、この前提を独立に固定する。
#[test]
fn acl_principal_cannot_stack_its_own_drop_before_an_insert() {
    let w = world_for("sql3982ro-own-ddl", 0, Who::Acl(Grant::Full), false, false);
    let mut subject = principal(Who::Acl(Grant::Full));
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut subject, &mut t, "BEGIN");
    let r = run(&w.core, "alice", &mut subject, &mut t, DROP);
    assert_eq!(code(&r), "42501", "{}", shown(&r));
    assert_eq!(t.status(), TransactionStatus::Failed);
}

/// RLS あり（`s.t` に INSERT の `WITH CHECK` と SELECT のポリシー）。ポリシーを通る行は受理、通らない行は `dropped` の Tx でも
/// 基準と同じ拒否（固定文言の `42501`。値を含まない）になる。ACL の対象も基準と同じ結果で、所有者相当は RLS を迂回しない。
#[test]
fn rls_with_check_rejects_the_same_rows_after_drop() {
    for who in [Who::Acl(Grant::Full), Who::RoleDdl] {
        for extended in [false, true] {
            let mut seen = Vec::new();
            for in_tx in [false, true] {
                let mut row = Vec::new();
                for sql in [
                    "INSERT INTO s.t (id, v, w) VALUES (12, 1, 1) USING OPERATION_ID 'r1'",
                    "INSERT INTO s.t (id, v, w) VALUES (50, 1, 1) USING OPERATION_ID 'r2'",
                ] {
                    let w = world_for(
                        &format!("sql3982rls-{who:?}-{extended}-{in_tx}"),
                        0,
                        who,
                        !in_tx,
                        true,
                    );
                    let mut op = operator("alice");
                    for q in [
                        "ALTER TABLE s.t ENABLE ROW LEVEL SECURITY",
                        "CREATE POLICY p ON s.t FOR INSERT WITH CHECK (id < 20)",
                        "CREATE POLICY ps ON s.t FOR SELECT USING (true)",
                    ] {
                        auto(&w, "alice", &mut op, q);
                    }
                    let mut owner = principal(Who::RoleDdl);
                    let mut subject = principal(who);
                    let mut t = begin_with_drop(&w, &mut owner, in_tx);
                    let r = if extended {
                        ext(&w.core, "alice", &mut subject, &mut t, sql)
                    } else {
                        run(&w.core, "alice", &mut subject, &mut t, sql)
                    };
                    row.push(format!("{} [{:?}]", brief(&r), t.status()));
                    let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
                }
                seen.push(row);
            }
            // `dropped` の Tx は基準と一致する（ACL の対象の拡張クエリは固定文言の `0A000`。基準より広く通らない）。
            let pinned = [
                "INSERT 1 [InTransaction]".to_string(),
                "42501: new row violates row-level security policy for table \"s.t\" [Failed]"
                    .to_string(),
            ];
            assert_eq!(seen[0], pinned, "base {who:?} ext={extended}");
            if who == Who::Acl(Grant::Full) && extended {
                assert_eq!(seen[1], [A0, A0], "{who:?} ext={extended}");
            } else {
                assert_eq!(seen[1], pinned, "{who:?} ext={extended}");
            }
        }
    }
}
