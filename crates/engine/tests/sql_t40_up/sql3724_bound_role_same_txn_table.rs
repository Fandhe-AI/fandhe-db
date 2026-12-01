//! 束縛ロールが同じ Tx で作った表へ触れる経路の現状固定（SQL-80 のポインタ、Issue #3724。設計記録:
//! `docs/design/explicit-transaction.md` の「#3724 の実装記録」）。実装は変えず、現状の結果を絶対値で固定する。
//!
//! 測る形は 2 つ。
//! - 自分で DDL を積む形: 1 つのセッションが `BEGIN` → `CREATE TABLE` → 後続文を流す（実接続で起こりうる唯一の形）。
//!   `SET ROLE` は `BEGIN` の前に autocommit で流す。
//! - セッションを分けた形: 所有者（運用者権限つきの束縛ロール）が同じ `SessionTransaction` へ `CREATE TABLE` を積み、
//!   主体が後続文を流す（1 接続 1 主体の実接続では起こらない、テスト上の形。`sql3738_*`・`sql3743_*` と同じ手本）。
//!
//! 主体は 5 種（運用者・運用者権限つきの束縛ロール・初期ロールの全権限・その両方・ACL の対象）、経路は簡易クエリと
//! 拡張クエリ（Parse → 再照合 → Bind → Describe → Execute。wire と同じ順）、後続文は `INSERT`・`UPDATE`・`DELETE`・
//! `TRUNCATE`・`SELECT`。基準は「同じ表を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。
//! 全セッションで解決テナント（`alice`）を束縛する（未束縛だと別経路の `42501` になる）。

use engine::core::EngineCore;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::rows_text;
use crate::sql3737_txn_update_delete_triggers::{auto, ctx, ddl_session, ext, new_core, tx};
use crate::temp_db::CleanupGuard;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    /// 運用者権限つきの未束縛セッション（参考行）。
    Operator,
    /// 運用者権限つきの束縛ロール `ra`（ID 1）。
    RoleDdl,
    /// 初期ロールの全権限（DDL 権限なし）。
    Bootstrap,
    /// 初期ロールの全権限＋運用者権限。
    BootstrapDdl,
    /// ACL の対象 `rb`（ID 2。何も付与しない）。
    Acl,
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
        Who::Acl => s.bind_role_ids(2, 2),
    }
    s
}

/// 世界: `ra`（ID 1）・`rb`（ID 2）と、`SET ROLE rb` を許す `GRANT rb TO ra`（メンバーシップの付与は束縛ロールが行う）。
fn world(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let mut op = ddl_session();
    for q in ["CREATE ROLE ra", "CREATE ROLE rb"] {
        auto(&core, "alice", &mut op, q);
    }
    let mut own = principal(Who::RoleDdl);
    auto(&core, "alice", &mut own, "GRANT rb TO ra");
    (core, g)
}

const CREATE_T: &str = "CREATE TABLE tb (n INTEGER, m INTEGER)";
const INS: &str = "INSERT INTO tb (n, m) VALUES (1, 1) USING OPERATION_ID 'op-3724'";
/// 後続文の種類（名前, 文）。INSERT 以外は同じ Tx で先に INSERT を流して 1 行入れる（0 件の誤読を避ける）。
const FOLLOWERS: [(&str, &str); 5] = [
    ("INSERT", INS),
    ("UPDATE", "UPDATE tb SET m = 2 WHERE n = 1"),
    ("DELETE", "DELETE FROM tb WHERE n = 1"),
    ("TRUNCATE", "TRUNCATE tb"),
    ("SELECT", "SELECT n, m FROM tb"),
];

/// 結果の簡約表示。成功は件数・行・コマンドの種類、失敗は `<SQLSTATE>: <文言>`（文言に名前・件数・テナントを含まない
/// ことも比較で固定する。`42P01` の表名は文に書かれた自分の名前）。
fn tag(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) => format!("ok SELECT {} [{}]", q.rows.len(), rows_text(q)),
        Ok(SqlOutcome::Update(o)) => format!("ok UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("ok DELETE {}", o.rows_affected),
        Ok(other) => {
            let d = format!("{other:?}");
            let name: String = d.chars().take_while(|c| c.is_alphanumeric()).collect();
            format!("ok {name}")
        }
        Err(e) => format!("{}: {e}", e.wire_code()),
    }
}

/// 1 文を流し、結果の簡約表示に直後の Tx の状態を付ける。
fn step<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    extended: bool,
    sql: &str,
) -> String {
    let r = if extended {
        ext(core, "alice", s, t, sql)
    } else {
        tx(core, "alice", s, t, sql)
    };
    format!("{} [{:?}]", tag(&r), t.status())
}

fn join(parts: Vec<String>) -> String {
    parts.join(" / ")
}

/// 自分で DDL を積む 1 セル。`SET ROLE rb` は `BEGIN` の前。各段の簡約表示を ` / ` で連ねる。
fn self_cell(
    core: &EngineCore,
    who: Who,
    set_role: bool,
    extended: bool,
    follower: &str,
) -> String {
    let mut s = principal(who);
    if set_role {
        let r = core.execute_sql_in_session(&ctx("alice"), &mut s, "SET ROLE rb");
        assert!(r.is_ok(), "SET ROLE: {}", tag(&r));
    }
    let mut t = core.new_session_transaction();
    let mut parts = vec![step(core, &mut s, &mut t, false, "BEGIN")];
    parts.push(step(core, &mut s, &mut t, extended, CREATE_T));
    if follower != INS {
        parts.push(step(core, &mut s, &mut t, extended, INS));
    }
    parts.push(step(core, &mut s, &mut t, extended, follower));
    let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
    join(parts)
}

/// セッションを分けた 1 セル。所有者が表の作成と行の投入（と任意の `GRANT`）を積み、主体が後続文を流す。
fn split_cell(core: &EngineCore, who: Who, extended: bool, follower: &str, grant: bool) -> String {
    let mut owner = principal(Who::RoleDdl);
    let mut subject = principal(who);
    let mut t = core.new_session_transaction();
    let mut parts = vec![step(core, &mut owner, &mut t, false, "BEGIN")];
    parts.push(step(core, &mut owner, &mut t, false, CREATE_T));
    if follower != INS {
        parts.push(step(core, &mut owner, &mut t, false, INS));
    }
    if grant {
        parts.push(step(
            core,
            &mut owner,
            &mut t,
            false,
            "GRANT SELECT ON tb TO rb",
        ));
    }
    parts.push(step(core, &mut subject, &mut t, extended, follower));
    let _ = tx(core, "alice", &mut owner, &mut t, "ROLLBACK");
    join(parts)
}

/// 基準の 1 セル（表を確定させた世界の、DDL を積んでいない Tx）。
fn base_cell(core: &EngineCore, who: Who, extended: bool, follower: &str) -> String {
    let mut s = principal(who);
    let mut t = core.new_session_transaction();
    let mut parts = vec![step(core, &mut s, &mut t, false, "BEGIN")];
    if follower != INS {
        parts.push(step(core, &mut s, &mut t, extended, INS));
    }
    parts.push(step(core, &mut s, &mut t, extended, follower));
    let _ = tx(core, "alice", &mut s, &mut t, "ROLLBACK");
    join(parts)
}

const BEGIN_OK: &str = "ok Begin [InTransaction]";
const CREATED: &str = "ok CreateTable [InTransaction]";
const SEEDED: &str = "ok Insert [InTransaction]";
/// 拡張クエリの束縛ロールが DDL 済みの Tx で受ける固定文言（名前・存在・件数を含まない。基準より広く通らない）。
const A0: &str = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet [InTransaction]";
/// DDL 権限の無い主体の `CREATE TABLE`（簡易・拡張とも Tx は `Failed`）。
const NO_DDL: &str = "42501: permission denied [Failed]";
const ABORTED: &str = "25P02: current transaction is aborted, commands ignored until end of transaction block [Failed]";
const UNDEFINED: &str = "42P01: undefined table: tb [Failed]";

/// 後続文が受理されたときの表示。
fn follow_ok(name: &str) -> &'static str {
    match name {
        "INSERT" => SEEDED,
        "UPDATE" => "ok UPDATE 1 [InTransaction]",
        "DELETE" => "ok DELETE 1 [InTransaction]",
        "TRUNCATE" => "ok Truncate [InTransaction]",
        "SELECT" => "ok SELECT 1 [1,1] [InTransaction]",
        other => panic!("unknown follower {other}"),
    }
}

/// 行の投入が前段に要る後続文か（INSERT 自身は不要）。
fn seeds(name: &str) -> bool {
    name != "INSERT"
}

/// 全段が受理される期待（`with_create` なら作成の段を含む）。
fn all_ok(name: &str, with_create: bool) -> String {
    let mut v = vec![BEGIN_OK.to_string()];
    if with_create {
        v.push(CREATED.to_string());
    }
    if seeds(name) {
        v.push(SEEDED.to_string());
    }
    v.push(follow_ok(name).to_string());
    join(v)
}

/// 作成の段だけ通り、行の投入と後続文が `A0`（拡張クエリの束縛ロール）になる期待。
fn created_then_a0(name: &str) -> String {
    let mut v = vec![BEGIN_OK.to_string(), CREATED.to_string()];
    if seeds(name) {
        v.push(A0.to_string());
    }
    v.push(A0.to_string());
    join(v)
}

/// 作成の段が拒否され、後続の各段が `rest` になる期待。
fn denied_then(name: &str, extended: bool) -> String {
    let rest = if extended { UNDEFINED } else { ABORTED };
    let mut v = vec![BEGIN_OK.to_string(), NO_DDL.to_string()];
    if seeds(name) {
        v.push(rest.to_string());
    }
    v.push(rest.to_string());
    join(v)
}

/// 自分で DDL を積む形・運用者相当の主体（運用者・運用者権限つきの束縛ロール・初期ロールの全権限＋運用者権限。
/// `SET ROLE` を `BEGIN` の前に流しても所有者相当のまま）。簡易クエリは全段を受理し、基準（表を確定させた世界）と一致する。
/// 拡張クエリの束縛ロールは作成の段だけ通り、その後は固定文言の `0A000`（基準は受理なので、基準より厳しい側の拒否。
/// 受理への書き換えは #3744）。未束縛の運用者は拡張クエリでも受理する。
// tracked: #3696
#[test]
fn self_stacked_owner_equivalent_principals_follow_the_simple_oracle() {
    let (core, _g) = world("sql3724-self-owner");
    let (base_core, _bg) = world("sql3724-base-owner");
    let mut maker = principal(Who::RoleDdl);
    auto(&base_core, "alice", &mut maker, CREATE_T);
    for who in [Who::Operator, Who::RoleDdl, Who::BootstrapDdl] {
        for set_role in [false, true] {
            if set_role && who == Who::Operator {
                continue; // 未束縛は `SET ROLE` を受けない（`42501`）。
            }
            for (name, sql) in FOLLOWERS {
                let simple = self_cell(&core, who, set_role, false, sql);
                assert_eq!(
                    simple,
                    all_ok(name, true),
                    "{who:?} set_role={set_role} simple {name}"
                );
                assert_eq!(
                    base_cell(&base_core, who, false, sql),
                    all_ok(name, false),
                    "{who:?} base simple {name}"
                );
                let extended = self_cell(&core, who, set_role, true, sql);
                let want = if who == Who::Operator {
                    all_ok(name, true)
                } else {
                    created_then_a0(name)
                };
                assert_eq!(
                    extended, want,
                    "{who:?} set_role={set_role} extended {name}"
                );
                // 基準は拡張クエリでも全段受理（Tx に DDL が無い束縛ロールは通る）。
                assert_eq!(
                    base_cell(&base_core, who, true, sql),
                    all_ok(name, false),
                    "{who:?} base extended {name}"
                );
            }
        }
    }
}

/// 自分で DDL を積む形・DDL 権限の無い主体（初期ロールの全権限・ACL の対象。`SET ROLE` の後を含む）は、作成の段で
/// `42501`（Tx は `Failed`）になり、DDL 済みの Tx に到達しない。後続の段は簡易クエリで `25P02`、拡張クエリでは
/// 存在しない表の `42P01`（表は作られていない）。表に触れて成功する経路は無い。
#[test]
fn self_stacked_principals_without_ddl_permission_stop_at_the_create_stage() {
    let (core, _g) = world("sql3724-self-denied");
    for (who, set_role) in [
        (Who::Bootstrap, false),
        (Who::Bootstrap, true),
        (Who::Acl, false),
    ] {
        for extended in [false, true] {
            for (name, sql) in FOLLOWERS {
                assert_eq!(
                    self_cell(&core, who, set_role, extended, sql),
                    denied_then(name, extended),
                    "{who:?} set_role={set_role} ext={extended} {name}"
                );
            }
        }
    }
}

/// セッションを分けた形（テスト上の形）。運用者相当の主体は簡易クエリで受理し、拡張クエリの束縛ロールは固定文言の
/// `0A000`。ACL の対象は付与が無く、同じ Tx の表は確定済みのカタログに無いので `42P01`（簡易は `Failed`、拡張は Tx を
/// 保つ）で、成功する経路は無い。基準（確定済みの表）では存在する表への `42501` になり、表が見えない分だけ厳しい側。
// tracked: #3696
#[test]
fn split_sessions_pin_owner_equivalent_and_acl_subjects() {
    let (core, _g) = world("sql3724-split");
    for (name, sql) in FOLLOWERS {
        for who in [
            Who::Operator,
            Who::RoleDdl,
            Who::Bootstrap,
            Who::BootstrapDdl,
        ] {
            let mut want_simple = vec![BEGIN_OK.to_string(), CREATED.to_string()];
            if seeds(name) {
                want_simple.push(SEEDED.to_string());
            }
            let mut want_ext = want_simple.clone();
            want_simple.push(follow_ok(name).to_string());
            want_ext.push(if who == Who::Operator {
                follow_ok(name).to_string()
            } else {
                A0.to_string()
            });
            assert_eq!(
                split_cell(&core, who, false, sql, false),
                join(want_simple),
                "{who:?} simple {name}"
            );
            assert_eq!(
                split_cell(&core, who, true, sql, false),
                join(want_ext),
                "{who:?} extended {name}"
            );
        }
        for (extended, status) in [(false, "Failed"), (true, "InTransaction")] {
            let mut want = vec![BEGIN_OK.to_string(), CREATED.to_string()];
            if seeds(name) {
                want.push(SEEDED.to_string());
            }
            want.push(format!("42P01: undefined table: tb [{status}]"));
            assert_eq!(
                split_cell(&core, Who::Acl, extended, sql, false),
                join(want),
                "Acl ext={extended} {name}"
            );
        }
    }
}

/// 基準（確定済みの表）の ACL の対象。付与が無ければ存在する表への `42501`（簡易は `Failed`、拡張は Tx を保つ）。
#[test]
fn committed_table_without_grant_is_denied_for_acl_subject() {
    let (core, _g) = world("sql3724-base-acl");
    let mut maker = principal(Who::RoleDdl);
    auto(&core, "alice", &mut maker, CREATE_T);
    let denied = "42501: permission denied for relation";
    assert_eq!(
        base_cell(&core, Who::Acl, false, "SELECT n, m FROM tb"),
        format!("{BEGIN_OK} / {denied} [Failed] / {ABORTED}")
    );
    assert_eq!(
        base_cell(&core, Who::Acl, true, "SELECT n, m FROM tb"),
        format!("{BEGIN_OK} / {denied} [InTransaction] / {denied} [InTransaction]")
    );
}

/// DDL の後の `SET ROLE` は、表の DDL の後でも固定文言の `0A000`（Tx は `Failed`）。運用者相当の主体でも同じ。
// tracked: #3533
#[test]
fn set_role_after_table_ddl_is_rejected_with_a_fixed_message() {
    let (core, _g) = world("sql3724-set-role-after-ddl");
    for who in [Who::RoleDdl, Who::BootstrapDdl] {
        let mut s = principal(who);
        let mut t = core.new_session_transaction();
        let got = join(vec![
            step(&core, &mut s, &mut t, false, "BEGIN"),
            step(&core, &mut s, &mut t, false, CREATE_T),
            step(&core, &mut s, &mut t, false, "SET ROLE rb"),
            step(&core, &mut s, &mut t, false, "SELECT n FROM tb"),
        ]);
        let _ = tx(&core, "alice", &mut s, &mut t, "ROLLBACK");
        let a0_failed = A0.replace("[InTransaction]", "[Failed]");
        assert_eq!(
            got,
            format!("{BEGIN_OK} / {CREATED} / {a0_failed} / {ABORTED}"),
            "{who:?}"
        );
    }
}
