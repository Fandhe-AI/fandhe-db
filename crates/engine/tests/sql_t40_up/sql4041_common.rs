//! `sql4041_*` 共通の世界の組み立てと観測の補助（Issue #4041。SQL-80・SQL-40 のポインタ。親 #3700）。
//!
//! #4039 の世界（`sql4039_common`）を土台に、REVOKE を流す主体を所有者相当でない `rc`（束縛のみ・`allow_ddl` なし）にする。
//! 付与は `WITH GRANT OPTION` 付きで autocommit の前準備として確定させ、Tx に積むのは素の `REVOKE USAGE ON SCHEMA`
//! だけにする（`WITH GRANT OPTION` は guarded の形ではなく Tx を閉じるため）。

use engine::core::EngineCore;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

pub(crate) use crate::sql4039_common::{
    ctx, member, observe, owner, run, step, step_ok, verdict, world, World, TENANTS as TENANT_NAMES,
};

/// テナント番号 `i` の `rc` の ID（`world` の作成順: `ra`・`rb`・`rc`・`grp`）。
pub(crate) fn rc_id(i: usize) -> u64 {
    4 * i as u64 + 3
}

/// 所有者相当でない `rc` のセッション（DDL 許可なし・束縛のみ）。REVOKE を流す非所有者。
pub(crate) fn revoker(i: usize) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(rc_id(i), rc_id(i));
    s
}

/// 文を流す主体。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Who {
    /// 運用者（束縛なし・DDL 許可）。ロールの作成。
    Op,
    /// 所有者相当の `ra`。
    Owner,
    /// 非所有者の `rc`。
    Revoker,
    /// 剥奪される側の `rb` 自身（GRANT OPTION なし）。
    Member,
}

pub(crate) fn who_session(w: Who, i: usize) -> SessionState {
    match w {
        Who::Op => {
            let mut o = SessionState::default();
            o.allow_ddl();
            o
        }
        Who::Owner => owner(i),
        Who::Revoker => revoker(i),
        Who::Member => member(i),
    }
}

pub(crate) type Prep = &'static [(Who, &'static str)];

/// 前準備を autocommit で確定させる。
pub(crate) fn run_prep(core: &EngineCore, tenant: &str, i: usize, prep: Prep) {
    for (who, sql) in prep {
        run(core, tenant, &mut who_session(*who, i), sql);
    }
}

/// 観測主体。
#[derive(Clone, Copy, Debug)]
pub(crate) enum Obs {
    Rb,
    Rc,
}

pub(crate) fn obs_session(o: Obs, i: usize) -> SessionState {
    match o {
        Obs::Rb => member(i),
        Obs::Rc => revoker(i),
    }
}

/// 経路 1 件。`prep` は autocommit で確定させ、`ddls` は `by` が Tx に積む（Oracle では autocommit で先に確定させる）。
pub(crate) struct Case {
    pub(crate) name: &'static str,
    pub(crate) prep: Prep,
    pub(crate) by: Who,
    pub(crate) ddls: &'static [&'static str],
    /// `ddls` の後の `rb` の `SELECT a FROM s.t` の結果（SQLSTATE、成功は `rows`）。
    pub(crate) rb_after: &'static str,
}

/// 1 つの世界で、各シナリオを新しい Tx（`ROLLBACK` で終える）で観測主体として流した表示を返す。
/// 各行の先頭は `ddls` の結果の表示。
pub(crate) fn run_world_by(
    label: &str,
    kind: World,
    c: &Case,
    obs: Obs,
    scenarios: &[&[&str]],
) -> Vec<Vec<String>> {
    let (core, _g) = world(&format!("{label}-{kind:?}"), false);
    run_prep(&core, "alice", 0, c.prep);
    let mut oracle_ddl = Vec::new();
    if kind == World::Oracle {
        let mut by = who_session(c.by, 0);
        for sql in c.ddls {
            oracle_ddl.push(verdict(&core.execute_sql_in_session(
                &ctx("alice"),
                &mut by,
                sql,
            )));
        }
    }
    scenarios
        .iter()
        .map(|stmts| {
            let mut by = who_session(c.by, 0);
            let mut m = obs_session(obs, 0);
            let mut txn = core.new_session_transaction();
            step_ok(&core, "alice", &mut by, &mut txn, "BEGIN");
            let mut row = oracle_ddl.clone();
            if kind == World::Target {
                for sql in c.ddls {
                    row.push(step(&core, "alice", &mut by, &mut txn, sql));
                }
            }
            for sql in *stmts {
                row.push(format!(
                    "{} [{:?}]",
                    step(&core, "alice", &mut m, &mut txn, sql),
                    txn.status()
                ));
            }
            end_txn(&core, &mut by, &mut txn);
            row
        })
        .collect()
}

pub(crate) fn end_txn<'a>(
    core: &'a EngineCore,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
) {
    let _ = core.execute_sql_in_txn(&ctx("alice"), s, txn, "ROLLBACK");
}

const GO: (Who, &str) = (
    Who::Owner,
    "GRANT USAGE ON SCHEMA s TO rc WITH GRANT OPTION",
);
const REVOKE_RB: &[&str] = &["REVOKE USAGE ON SCHEMA s FROM rb"];

pub(crate) const CASES: &[Case] = &[
    Case {
        name: "go-direct",
        prep: &[GO, (Who::Revoker, "GRANT USAGE ON SCHEMA s TO rb")],
        by: Who::Revoker,
        ddls: REVOKE_RB,
        rb_after: "42501",
    },
    Case {
        name: "go-via-group",
        prep: &[
            (Who::Op, "CREATE ROLE gq"),
            (Who::Owner, "GRANT gq TO rc"),
            (
                Who::Owner,
                "GRANT USAGE ON SCHEMA s TO gq WITH GRANT OPTION",
            ),
            (Who::Revoker, "GRANT USAGE ON SCHEMA s TO rb"),
        ],
        by: Who::Revoker,
        ddls: REVOKE_RB,
        rb_after: "42501",
    },
    Case {
        name: "owner-member",
        prep: &[
            (Who::Op, "CREATE ROLE gq"),
            (Who::Owner, "GRANT gq TO rc"),
            (Who::Owner, "ALTER SCHEMA s OWNER TO gq"),
            (Who::Revoker, "GRANT USAGE ON SCHEMA s TO rb"),
        ],
        by: Who::Revoker,
        ddls: REVOKE_RB,
        rb_after: "42501",
    },
    Case {
        name: "public",
        prep: &[GO, (Who::Revoker, "GRANT USAGE ON SCHEMA s TO PUBLIC")],
        by: Who::Revoker,
        ddls: &["REVOKE USAGE ON SCHEMA s FROM PUBLIC"],
        rb_after: "42501",
    },
    Case {
        name: "two-grantors",
        prep: &[
            GO,
            (Who::Revoker, "GRANT USAGE ON SCHEMA s TO rb"),
            (Who::Owner, "GRANT USAGE ON SCHEMA s TO rb"),
        ],
        by: Who::Revoker,
        ddls: REVOKE_RB,
        rb_after: "rows",
    },
    Case {
        name: "not-granted-by-revoker",
        prep: &[GO, (Who::Owner, "GRANT USAGE ON SCHEMA s TO rb")],
        by: Who::Revoker,
        ddls: REVOKE_RB,
        rb_after: "rows",
    },
    Case {
        name: "grant-then-revoke",
        prep: &[GO],
        by: Who::Revoker,
        ddls: &[
            "GRANT USAGE ON SCHEMA s TO rb",
            "REVOKE USAGE ON SCHEMA s FROM rb",
        ],
        rb_after: "42501",
    },
    Case {
        name: "no-grant-option",
        prep: &[(Who::Owner, "GRANT USAGE ON SCHEMA s TO rb")],
        by: Who::Member,
        ddls: &["REVOKE USAGE ON SCHEMA s FROM rc"],
        rb_after: "rows",
    },
];
