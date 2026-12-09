//! DDL を積んだ Tx の `SELECT ... USING PLAN` の束縛ロールの結果表（SQL-80 のポインタ、Issue #3743。設計記録:
//! `docs/design/explicit-transaction.md` の「#3743 の実装記録」。手本は `sql3738_roles_matrix.rs`）。
//!
//! DDL は常に所有者（運用者権限つきの束縛ロール）のセッションで同じ `SessionTransaction` に積み、後続の `SELECT` だけを
//! 各主体のセッションで流す（`SessionTransaction` はセッションと独立）。DDL 権限の無い主体で DDL を流して DDL 済みの Tx に
//! 届かない、という誤りを避けるため、DDL 段の成功を assert してから主体の文を流す。基準は「同じ DDL を autocommit で先に
//! 確定させた世界の、DDL を積んでいない Tx」。

use engine::sql::mode::SessionState;

use crate::sql3743_common::*;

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
    /// ACL の対象 `rb`。
    Acl(Grant),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grant {
    /// `SELECT ON files` を付与済み。
    Select,
    /// `USAGE ON SCHEMA public` 相当の付与なし（何も付与しない）。
    Nothing,
    /// 付与して確定済みの `REVOKE` で取り消した後（古い権限で通らない）。
    Revoked,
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

fn world_for(label: &str, who: Who, ddl_committed: bool) -> World {
    let w = world(label);
    let mut op = operator("alice");
    auto(&w, "alice", &mut op, CREATE);
    auto(
        &w,
        "alice",
        &mut op,
        "INSERT INTO files (path, body) VALUES ('c.md', 'alpha alpha') USING OPERATION_ID 'c1'",
    );
    auto(&w, "alice", &mut op, "CREATE ROLE ra");
    auto(&w, "alice", &mut op, "CREATE ROLE rb");
    let mut own = principal(Who::RoleDdl);
    let grants: &[&str] = match who {
        Who::Acl(Grant::Select) => &["GRANT SELECT ON files TO rb"],
        Who::Acl(Grant::Revoked) => &[
            "GRANT SELECT ON files TO rb",
            "REVOKE SELECT ON files FROM rb",
        ],
        _ => &[],
    };
    for q in grants {
        auto(&w, "alice", &mut own, q);
    }
    if ddl_committed {
        auto(&w, "alice", &mut own, ADD_COL);
    }
    w
}

/// 1 セル: 返り値は主体の `SELECT` の簡約表示（Tx の状態つき）。
fn cell(who: Who, extended: bool, in_tx: bool, sql: &str) -> String {
    let w = world_for(
        &format!("sql3743ro-{who:?}-{extended}-{in_tx}"),
        who,
        !in_tx,
    );
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut owner, &mut t, "BEGIN");
    if in_tx {
        // DDL 段は所有者が積み、成功を確かめる（主体が DDL を積めずに DDL 済みの Tx に届かない誤りを避ける）。
        let r = run(&w.core, "alice", &mut owner, &mut t, ADD_COL);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
    }
    let r = if extended {
        ext(&w.core, "alice", &mut subject, &mut t, sql)
    } else {
        run(&w.core, "alice", &mut subject, &mut t, sql)
    };
    let out = format!("{} [{:?}]", shown(&r), t.status());
    let _ = run(&w.core, "alice", &mut owner, &mut t, "ROLLBACK");
    out
}

const Q: &str = "SELECT path, tag FROM files USING PLAN('find alpha') LIMIT 10";

const OK: &str = "SELECT 1 [c.md,NULL] [InTransaction]";
/// 拡張クエリの束縛ロールは DDL 済みの Tx で固定文言（名前・存在・件数を含まない）。基準より広く通らない。
const A0: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [InTransaction]";
/// 簡易クエリの権限拒否（文が `Failed` にする）。
const D_S: &str = "42501: permission denied for relation [Failed]";
/// 拡張クエリの権限拒否（Bind の段で止まり、Tx は `InTransaction` のまま）。
const D_E: &str = "42501: permission denied for relation [InTransaction]";

/// 期待表。`(主体, 拡張か, 基準, DDL を積んだ Tx)`。
fn table() -> Vec<(Who, bool, &'static str, &'static str)> {
    let mut v = vec![
        // 運用者（未束縛）: 簡易・拡張とも受理（束縛ロールが無いので拡張クエリも DDL 済みの Tx で通る）。
        (Who::Operator, false, OK, OK),
        (Who::Operator, true, OK, OK),
    ];
    // 束縛ロール（運用者権限つき・初期ロールの全権限・その両方）は所有者相当で、簡易・拡張とも基準と一致して受理する
    // （Issue #3744）。
    for who in [Who::RoleDdl, Who::Bootstrap, Who::BootstrapDdl] {
        v.push((who, false, OK, OK));
        v.push((who, true, OK, OK));
    }
    use Grant::*;
    v.extend([
        (Who::Acl(Select), false, OK, OK),
        (Who::Acl(Select), true, OK, A0),
        (Who::Acl(Nothing), false, D_S, D_S),
        (Who::Acl(Nothing), true, D_E, D_E),
        (Who::Acl(Revoked), false, D_S, D_S),
        (Who::Acl(Revoked), true, D_E, D_E),
    ]);
    v
}

/// 主体ごとの `BEGIN` → DDL（所有者）→ `SELECT ... USING PLAN`（主体）の結果表（簡易・拡張）。基準（同じ DDL を確定させた
/// 世界の Tx）と DDL を積んだ Tx の両方を絶対値で固定する。権限は確定済みの `REVOKE` の後に古い権限で通らず、権限の無い主体は
/// DDL の有無によらず同じ `42501`。ACL の対象の拡張クエリは DDL 済みの Tx で固定文言の `0A000` で、どの権限でも
/// 基準より広く通らない（意図的な拒否）。
// intentional: docs/design/explicit-transaction.md
// 根拠の節: 「#3818 の実装記録」
#[test]
fn bound_role_matrix_after_ddl_is_pinned_per_principal_and_entry() {
    for (who, extended, base, ddl) in table() {
        assert_eq!(
            cell(who, extended, false, Q),
            base,
            "{who:?} ext={extended}: base"
        );
        assert_eq!(
            cell(who, extended, true, Q),
            ddl,
            "{who:?} ext={extended}: ddl"
        );
    }
}

/// ACL の対象が自分で DDL を流しても DDL 済みの Tx には到達しない（DDL の段で `42501`、Tx は `Failed`）。
/// 到達してしまえば拒否の前提が崩れるため、この前提を独立に固定する。
#[test]
fn acl_principal_cannot_stack_its_own_ddl() {
    let w = world_for("sql3743ro-own-ddl", Who::Acl(Grant::Select), false);
    let mut subject = principal(Who::Acl(Grant::Select));
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", &mut subject, &mut t, "BEGIN");
    let r = run(&w.core, "alice", &mut subject, &mut t, ADD_COL);
    assert_eq!(code(&r), "42501", "{}", shown(&r));
    assert_eq!(
        t.status(),
        engine::sql::transaction::TransactionStatus::Failed
    );
}
