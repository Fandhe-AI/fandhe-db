//! 同じ Tx で消した名前と自動命名（暗黙 SEQUENCE）の衝突の網羅表（SQL-80・Issue #3741。設計記録:
//! `docs/design/explicit-transaction.md` の「#3741 の実装記録」）。
//!
//! 基準世界（同じ DDL を自動コミットで先に確定し、DDL を積んでいない Tx）と、DDL を積んだ Tx の応答
//! （結果・コマンドタグ・SQLSTATE・文言）を比べる。受理側は絶対値でも固定し、拒否側は固定文言まで比べる。

use std::sync::Arc;

use engine::core::{EngineCore, ParsedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(super) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(super) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

// ---------------------------------------------------------------------

/// 1 文の応答の要約。成功は結果・件数、失敗は `wire_code` と `client_message`（文言まで比較する）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Resp {
    Rows(String),
    Affected(u64),
    Done(String),
    Err(&'static str, String),
}

pub(super) fn summarize(r: Result<SqlOutcome, SqlSurfaceError>) -> Resp {
    match r {
        Ok(SqlOutcome::Query(q)) => Resp::Rows(format!(
            "{:?}",
            q.rows
                .iter()
                .map(|r| format!("{:?}", r.cells))
                .collect::<Vec<_>>()
        )),
        Ok(SqlOutcome::Update(u)) => Resp::Affected(u.rows_affected),
        Ok(SqlOutcome::Delete(d)) => Resp::Affected(d.rows_affected),
        Ok(SqlOutcome::Returning(r)) => Resp::Affected(r.rows_affected),
        Ok(o) => Resp::Done(format!("{o:?}")),
        Err(e) => Resp::Err(e.wire_code(), e.client_message()),
    }
}

/// セッションの主体の種類。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kind {
    /// 未束縛の運用者（DDL 権限つき・ACL を検査しない）。
    Operator,
    /// 運用者権限つきの束縛ロール（所有者相当。ACL を飛ばす）。
    BoundDdl,
    /// 初期ロールの全権限（束縛・DDL 権限なし・ACL は所有者相当で飛ばす）。
    Bootstrap,
    /// ACL の対象（束縛・DDL 権限なし）。
    AclSubject,
}

/// Tx を張るセッションの主体。`role` が `Some` なら現在ロールを束縛する（ACL の検査が有効になる）。
#[derive(Clone, Copy)]
pub(super) struct Who {
    pub(super) tenant: &'static str,
    pub(super) role: Option<u64>,
    pub(super) kind: Kind,
}

pub(super) const OPERATOR: Who = Who {
    tenant: "alice",
    role: None,
    kind: Kind::Operator,
};
/// 運用者権限つきの束縛ロール `own`（ID 1）。
pub(super) const OWN: Who = Who {
    tenant: "alice",
    role: Some(1),
    kind: Kind::BoundDdl,
};
/// 初期ロールの全権限（ロール ID 1。DDL 権限なし）。
pub(super) const BOOT: Who = Who {
    tenant: "alice",
    role: Some(1),
    kind: Kind::Bootstrap,
};
/// ACL の対象のロール `r`（ID 2。GRANT 済み）。
pub(super) const ACL: Who = Who {
    tenant: "alice",
    role: Some(2),
    kind: Kind::AclSubject,
};
/// ACL の対象のロール `r3`（ID 3。GRANT なし）。
pub(super) const ACL3: Who = Who {
    tenant: "alice",
    role: Some(3),
    kind: Kind::AclSubject,
};
pub(super) const ALL_WHO: [Who; 5] = [OPERATOR, OWN, BOOT, ACL, ACL3];

pub(super) fn session_of(who: Who) -> SessionState {
    let mut s = SessionState::default();
    if matches!(who.kind, Kind::Operator | Kind::BoundDdl) {
        s.allow_ddl();
    }
    if let Some(r) = who.role {
        s.bind_role_ids(r, r);
    }
    if who.kind == Kind::Bootstrap {
        s.grant_bootstrap_all_privileges();
    }
    assert!(s.bind_resolution_tenant(who.tenant));
    s
}

/// 自動コミットで 1 文（準備用。失敗は panic）。
pub(super) fn auto_as(core: &EngineCore, who: Who, sql: &str) {
    core.execute_sql_in_session(&ctx(who.tenant), &mut session_of(who), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 自動コミットで 1 文（応答を要約して返す）。
pub(super) fn auto_resp(core: &EngineCore, who: Who, sql: &str) -> Resp {
    summarize(core.execute_sql_in_session(&ctx(who.tenant), &mut session_of(who), sql))
}

/// 1 つの観測。新しい Tx（BEGIN → `pre` → `sql` →（成功時だけ）`follow` → ROLLBACK）の応答。
/// `sess_pre` は BEGIN の前に同じセッションで自動コミット実行する（セッション内の関数の定義用）。
/// `ext` が `Some(parse_before)` なら `sql` を拡張クエリの経路（Parse → Bind → Describe → Execute）で流す。
/// `parse_before` が真なら `pre` の前に Parse する（DDL 前に Parse した文）。
pub(super) struct Obs<'a> {
    pub(super) who: Who,
    pub(super) sess_pre: &'a [&'a str],
    pub(super) pre: &'a [&'a str],
    pub(super) sql: &'a str,
    pub(super) follow: Option<&'a str>,
    pub(super) ext: Option<bool>,
}

pub(super) fn obs<'a>(who: Who, pre: &'a [&'a str], sql: &'a str) -> Obs<'a> {
    Obs {
        who,
        sess_pre: &[],
        pre,
        sql,
        follow: None,
        ext: None,
    }
}

pub(super) fn run_obs(core: &EngineCore, o: &Obs<'_>) -> (Resp, Option<Resp>) {
    let mut session = session_of(o.who);
    for p in o.sess_pre {
        core.execute_sql_in_session(&ctx(o.who.tenant), &mut session, p)
            .unwrap_or_else(|e| panic!("{p}: {e:?}"));
    }
    let mut txn = core.new_session_transaction();
    let c = ctx(o.who.tenant);
    assert_eq!(
        summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, "BEGIN")),
        Resp::Done("Begin".to_string())
    );
    let parse = |session: &SessionState, txn: &SessionTransaction<'_>| {
        core.parse_sql_prepared_with_declared_in_txn(session, txn, o.sql, &[])
            .map(Arc::new)
    };
    let mut prepared = match o.ext {
        Some(true) => Some(parse(&session, &txn)),
        _ => None,
    };
    for p in o.pre {
        let r = summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, p));
        if let Resp::Err(..) = r {
            let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");
            return (r, None);
        }
    }
    if o.ext == Some(false) {
        prepared = Some(parse(&session, &txn));
    }
    let first = match &prepared {
        None => summarize(core.execute_sql_in_txn(&c, &mut session, &mut txn, o.sql)),
        Some(Err(e)) => Resp::Err(e.wire_code(), e.client_message()),
        Some(Ok(p)) => summarize((|| {
            let refreshed = core.refresh_prepared_in_txn(&session, &txn, p)?;
            let parsed: ParsedSql = core.bind_refreshed_in_txn(&session, &txn, &refreshed, &[])?;
            core.describe_parsed_in_txn(&session, &txn, &parsed)?;
            core.execute_prepared_in_txn(&c, &mut session, &mut txn, &refreshed, &parsed)
        })()),
    };
    let second =
        match (o.follow, &first) {
            (Some(f), r) if !matches!(r, Resp::Err(..)) => Some(summarize(
                core.execute_sql_in_txn(&c, &mut session, &mut txn, f),
            )),
            _ => None,
        };
    let _ = core.execute_sql_in_txn(&c, &mut session, &mut txn, "ROLLBACK");
    (first, second)
}

pub(super) fn world(label: &str, setup: &[&str], auto: &[&str]) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    for sql in ["CREATE ROLE own", "CREATE ROLE r", "CREATE ROLE r3"] {
        auto_as(&core, OPERATOR, sql);
    }
    for sql in setup.iter().chain(auto) {
        auto_as(&core, OWN, sql);
    }
    (core, g)
}

/// 消す前に確定しておく状態（`GRANT USAGE ON SEQUENCE` と採番値 100 は、取り直した SEQUENCE に効いてはならない旧い権限・値）。
pub(super) const SEQ_SETUP: &[&str] = &[
    "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT, n SERIAL)",
    "GRANT USAGE ON SEQUENCE t_n_seq TO r",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO r",
    "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO r3",
    "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-1'",
    "SELECT setval('t_n_seq', 100)",
];

pub(super) const RETAKE: &[&str] = &[
    "ALTER TABLE t DROP COLUMN n",
    "ALTER TABLE t ADD COLUMN n SERIAL",
];

const CELL_STMTS: [&str; 4] = [
    "SELECT id FROM t",
    "INSERT INTO t (id) VALUES (2) USING OPERATION_ID 'op-2'",
    "INSERT INTO t (id, n) VALUES (3, nextval('t_n_seq')) USING OPERATION_ID 'op-3'",
    "SELECT setval('t_n_seq', 500)",
];

/// 応答の短い表記（表に固定する値）。
fn short(r: &(Resp, Option<Resp>)) -> String {
    fn one(r: &Resp) -> String {
        match r {
            Resp::Rows(s) => format!("R{}", s.replace("SignedInteger", "").replace("\\\"", "")),
            Resp::Affected(n) => format!("A{n}"),
            Resp::Done(d) => d.split('(').next().unwrap_or("").to_string(),
            Resp::Err(c, m) => format!("E{c}:{m}"),
        }
    }
    match &r.1 {
        Some(f) => format!("{} / {}", one(&r.0), one(f)),
        None => one(&r.0),
    }
}

/// 1 セル。`in_tx` が真なら DDL を Tx に積み、偽なら自動コミットで先に確定した世界（基準）。
fn cell(who: Who, ext: Option<bool>, in_tx: bool, q: &str) -> String {
    let (core, _g) = world("sql3741-cell", SEQ_SETUP, if in_tx { &[] } else { RETAKE });
    let pre: &[&str] = if in_tx { RETAKE } else { &[] };
    let mut o = obs(who, pre, q);
    o.follow = Some("SELECT id, n FROM t ORDER BY id");
    o.ext = ext;
    short(&run_obs(&core, &o))
}

const S_ID: &str = r#"R["[(1)]"] / R["[(1), (1)]"]"#;
const S_INS: &str = r#"Insert / R["[(1), (1)]", "[(2), (2)]"]"#;
const S_NEXTVAL: &str = r#"Insert / R["[(1), (1)]", "[(3), (2)]"]"#;
const S_SETVAL: &str = r#"R["[(500)]"] / R["[(1), (1)]"]"#;
const DENIED: &str = "E42501:permission denied";
const AFTER_DDL: &str = "E0A000:not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";

/// `DROP COLUMN n` → `ADD COLUMN n SERIAL`（同名の `t_n_seq` を取り直す）の後の 4 文の応答の絶対値。
/// 返すのは（基準世界 = 同じ DDL を自動コミットで先に確定、DDL を積んだ Tx）の各 4 文。基準で通る文を Tx が拒否する
/// のは fail-closed 側の差（Tx は取り直した表・SEQUENCE への古い ACL・値を引かない）。Tx が基準より広く通る文は無い。
fn expected(kind: Kind, ext: bool) -> ([&'static str; 4], [&'static str; 4]) {
    let full = [S_ID, S_INS, S_NEXTVAL, S_SETVAL];
    match (kind, ext) {
        (Kind::Operator | Kind::BoundDdl, false) => (full, full),
        // 束縛ロールの拡張クエリは DDL 済みの Tx で固定文言の 0A000（#3551）。
        (Kind::BoundDdl, true) => (full, [AFTER_DDL; 4]),
        (Kind::Operator, true) => (full, full),
        // 初期ロールの全権限は基準では所有者相当。Tx では取り直した表の ACL を確定済みカタログから引かず拒否。
        (Kind::Bootstrap, _) => (full, [DENIED; 4]),
        // ACL の対象: 旧 GRANT USAGE は取り直した SEQUENCE に効かない（基準でも 42501）。表の ACL は Tx では引かず拒否。
        (Kind::AclSubject, _) => ([S_ID, S_INS, DENIED, DENIED], [DENIED; 4]),
    }
}

/// 束縛ロール 4 主体（未束縛の運用者・運用者権限つき・初期ロール・ACL の対象 2 種）× 簡易・拡張 × 4 文を、
/// 基準世界と DDL を積んだ Tx で絶対値と照合する。旧い GRANT・旧い採番値（100）が取り直した SEQUENCE に効かない。
#[test]
// tracked: #3696
fn drop_column_then_add_serial_matches_the_autocommit_world() {
    for who in ALL_WHO {
        for ext in [None, Some(false)] {
            let (eb, et) = expected(who.kind, ext.is_some());
            for (i, q) in CELL_STMTS.iter().enumerate() {
                assert_eq!(
                    cell(who, ext, false, q),
                    eb[i],
                    "base {:?} ext={ext:?} {q}",
                    who.kind
                );
                assert_eq!(
                    cell(who, ext, true, q),
                    et[i],
                    "txn {:?} ext={ext:?} {q}",
                    who.kind
                );
            }
        }
    }
}

/// DDL を `in_tx` なら Tx（COMMIT）で、偽なら自動コミットで確定した世界で、`who` が Tx の外の 1 文 `q` を流した応答。
fn committed(form: &[&str], in_tx: bool, who: Who, q: &str) -> Resp {
    let (core, _g) = world("sql3741-cm", SEQ_SETUP, if in_tx { &[] } else { form });
    if in_tx {
        let mut s = session_of(OWN);
        let mut txn = core.new_session_transaction();
        let c = ctx("alice");
        let mut qs = vec!["BEGIN"];
        qs.extend(form.iter().copied());
        qs.push("COMMIT");
        for step in qs {
            let r = summarize(core.execute_sql_in_txn(&c, &mut s, &mut txn, step));
            assert!(matches!(r, Resp::Done(_)), "{step}: {r:?}");
        }
    }
    auto_resp(&core, who, q)
}

/// COMMIT の後（Tx の外の自動コミット）の応答が、同じ DDL を自動コミットで確定した世界と一致し、値は絶対値で固定する。
/// 取り直した SEQUENCE は 1 から採番し（旧い 100 を引き継がない）、旧 GRANT USAGE のロールは nextval・setval が `42501`。
#[test]
fn committed_retake_matches_the_autocommit_world_for_every_principal() {
    let forms: [&[&str]; 2] = [
        RETAKE,
        &["ALTER TABLE t DROP COLUMN n, ADD COLUMN n SERIAL"],
    ];
    let insert = Resp::Done("Insert(InsertOutcome { rows_affected: 1, incremental: None })".into());
    let denied = Resp::Err("42501", "permission denied".into());
    let rows = |s: &str| Resp::Rows(s.to_string());
    // 1 文の複数アクションは、旧 SEQUENCE が同じ文の中ではまだ在るため、新しい暗黙 SEQUENCE は `t_n_seq` を
    // 取らない（基準世界でも同じ）。`t_n_seq` は両世界とも未定義になる。
    let undefined = Resp::Err("42P01", "undefined table: t_n_seq".into());
    for form in forms {
        let multi = form.len() == 1;
        for who in ALL_WHO {
            let acl = who.kind == Kind::AclSubject;
            let cases: [(&str, Resp); 3] = [
                (
                    "INSERT INTO t (id) VALUES (20) USING OPERATION_ID 'op-20'",
                    insert.clone(),
                ),
                (
                    "INSERT INTO t (id, n) VALUES (21, nextval('t_n_seq')) USING OPERATION_ID 'op-21'",
                    if multi {
                        undefined.clone()
                    } else if acl {
                        denied.clone()
                    } else {
                        insert.clone()
                    },
                ),
                (
                    "SELECT setval('t_n_seq', 700)",
                    if multi {
                        undefined.clone()
                    } else if acl {
                        denied.clone()
                    } else {
                        rows(r#"["[SignedInteger(700)]"]"#)
                    },
                ),
            ];
            for (q, want) in cases {
                assert_eq!(
                    committed(form, true, who, q),
                    want,
                    "txn {form:?} {:?} {q}",
                    who.kind
                );
                assert_eq!(
                    committed(form, false, who, q),
                    want,
                    "base {form:?} {:?} {q}",
                    who.kind
                );
            }
        }
    }
    // 取り直した列の値は 1 から（backfill）。旧い採番値 100 は残らない。
    for form in forms {
        let want = rows(r#"["[SignedInteger(1), SignedInteger(1)]"]"#);
        assert_eq!(committed(form, true, OWN, "SELECT id, n FROM t"), want);
        assert_eq!(committed(form, false, OWN, "SELECT id, n FROM t"), want);
    }
}
