//! 占有を取った直後の権限の再判定（`sql/privilege_gate/writer_recheck.rs`。SQL-40・RLS-12 のポインタ、Issue #4675）の、
//! 区間・占有の入口・エラーの写像の試験。
//!
//! 解析時の判定に先に拒否されないよう、実行する文には権限を付け、外側の区間に別の表への要求を手で置いて、占有の後の
//! 判定だけを失敗させる。待っている間の `REVOKE` との組み合わせは `writer_precheck_tests.rs` が受け持つ。

use super::EngineCore;
use crate::catalog::namespace::{schema_id_in_txn, RelationKey};
use crate::catalog::privilege::{PRIV_DELETE, PRIV_INSERT};
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::columns::Want;
use crate::sql::privilege_gate::read::{require_read_privileges_declared_in_txn, ReadRequirement};
use crate::sql::privilege_gate::view_definitions::StatementViews;
use crate::sql::privilege_gate::write::RelationPrivilegeRecheck;
use crate::sql::privilege_gate::writer_recheck::{
    note_committed, AfterWriter, Evaluated, NotNeeded, PreparedDemand, RecordedRequirement,
    StatementRole, WriterRecheckScope,
};
use crate::sql::privilege_gate::Principal;
use crate::sql::transaction::{SessionTransaction, TransactionLimits, TransactionStatus};
use crate::sql::view_write_dispatch::ViewWriteCommand;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::time::Duration;

const A: &str = "tenant-a";

struct Fx {
    core: EngineCore,
    _g: CleanupGuard,
    admin: u64,
    alice: u64,
}

fn ctx() -> PolicyContext {
    PolicyContext::with_visibilities(A, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn role(storage: &Storage, name: &str) -> u64 {
    storage
        .create_role(
            A,
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
}

fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(A));
    if ddl {
        s.allow_ddl();
    }
    s
}

/// `ta`（`alice` が書ける）・`tb`（書けない）・SCHEMA の表 `sc.ts`（書ける）。SCHEMA があるので、明示 Tx の占有の前に
/// OID の払い出しの先取りも走る（残りがあれば書かない。書かせるときは [`Fx::reopened`]）。
fn fx(label: &str) -> Fx {
    let path = unique_db_path(label);
    let g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    let admin = role(&storage, "admin_r");
    let alice = role(&storage, "alice");
    let f = Fx {
        core: EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        _g: g,
        admin,
        alice,
    };
    for sql in [
        "CREATE TABLE ta (k BIGINT PRIMARY KEY)",
        "CREATE TABLE tb (k BIGINT PRIMARY KEY)",
        "CREATE SCHEMA sc",
        "CREATE TABLE sc.ts (k BIGINT PRIMARY KEY)",
        "CREATE SEQUENCE sq",
        "GRANT INSERT ON ta TO alice",
        "GRANT USAGE ON SCHEMA sc TO alice",
        "GRANT INSERT ON sc.ts TO alice",
        "GRANT USAGE ON SEQUENCE sq TO alice",
    ] {
        f.admin_run(sql);
    }
    f
}

impl Fx {
    /// 同じ DB を開き直す。払い出しの残りを忘れるので、次の先取りは必ず書く。
    fn reopened(self) -> Self {
        let Self {
            core,
            _g,
            admin,
            alice,
        } = self;
        drop(core);
        let storage = Storage::open(&_g.0).expect("reopen");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        Self {
            core,
            _g,
            admin,
            alice,
        }
    }

    fn admin_run(&self, sql: &str) {
        let mut s = bound(self.admin, true);
        self.core
            .execute_sql_in_session(&ctx(), &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let mut s = bound(self.admin, true);
        match self.core.execute_sql_in_session(&ctx(), &mut s, sql) {
            Ok(crate::sql::SqlOutcome::Query(q)) => {
                q.rows.iter().map(|r| format!("{r:?}")).collect()
            }
            other => panic!("{sql}: unexpected {other:?}"),
        }
    }

    fn schema_key(&self, name: &str) -> String {
        let r = self.core.begin_read_txn().expect("read txn");
        let schema_id = schema_id_in_txn(&r, A, "sc")
            .expect("lookup")
            .expect("sc exists");
        format!("{}{name}", RelationKey::schema_prefix(schema_id))
    }

    /// `alice` の、`table` への `INSERT` の要求。
    fn requirement(&self, table: &str) -> AfterWriter {
        self.requirement_of(table, None)
    }

    /// [`Self::requirement`] の、ビューへ書く文のコマンドを持つ版。
    fn requirement_of(&self, table: &str, command: Option<ViewWriteCommand>) -> AfterWriter {
        let requirement = RecordedRequirement::new(
            Principal::from_session(&bound(self.alice, false)),
            A,
            Evaluated {
                wants: Want::all(table, PRIV_INSERT)
                    .into_iter()
                    .map(|want| Want { command, ..want })
                    .collect(),
                parsed_relations: vec![table.to_string()],
                ..Default::default()
            },
        );
        AfterWriter::check_or(requirement, NotNeeded::NoAclSubject)
    }

    fn alice_run(&self, sql: &str) -> String {
        let mut s = bound(self.alice, false);
        code(self.core.execute_sql_in_session(&ctx(), &mut s, sql))
    }

    /// 占有が空いているか（待たずに取れるか）。
    fn writer_is_free(&self) -> bool {
        self.core.storage.begin_explicit_write_txn_nowait().is_ok()
    }
}

fn code<T>(r: Result<T, SqlSurfaceError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => e.wire_code().to_string(),
    }
}

fn run_txn<'e>(
    f: &'e Fx,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) -> String {
    code(f.core.execute_sql_in_txn(&ctx(), s, txn, sql))
}

#[test]
fn refusal_in_a_savepoint_keeps_its_code_and_releases_the_writer() {
    let f = fx("recheck-savepoint").reopened();
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    assert_eq!(run_txn(&f, &mut s, &mut txn, "BEGIN"), "ok");
    assert_eq!(run_txn(&f, &mut s, &mut txn, "SAVEPOINT sp"), "ok");
    {
        let scope = WriterRecheckScope::enter(StatementRole::unswitched());
        scope.decide(f.requirement("tb"), StatementViews::None);
        let got = run_txn(
            &f,
            &mut s,
            &mut txn,
            "INSERT INTO ta VALUES (1) USING OPERATION_ID 'sp1'",
        );
        assert_eq!(got, "42501");
    }
    assert_eq!(txn.status(), TransactionStatus::Failed);
    assert!(f.writer_is_free());
    f.admin_run("INSERT INTO tb VALUES (9) USING OPERATION_ID 'other'");
    assert_eq!(
        run_txn(&f, &mut s, &mut txn, "ROLLBACK TO SAVEPOINT sp"),
        "ok"
    );
    assert_eq!(txn.status(), TransactionStatus::InTransaction);
    let sql = "INSERT INTO ta VALUES (2) USING OPERATION_ID 'sp2'";
    assert_eq!(run_txn(&f, &mut s, &mut txn, sql), "ok");
    assert_eq!(run_txn(&f, &mut s, &mut txn, "COMMIT"), "ok");
    assert_eq!(f.rows("SELECT k FROM ta LIMIT 10").len(), 1);
}

#[test]
fn refused_autocommit_statement_writes_nothing_and_the_next_one_is_not_affected() {
    let f = fx("recheck-autocommit");
    let sql = "INSERT INTO ta VALUES (1) USING OPERATION_ID 'a1'";
    {
        let scope = WriterRecheckScope::enter(StatementRole::unswitched());
        scope.decide(f.requirement("tb"), StatementViews::None);
        assert_eq!(f.alice_run(sql), "42501");
        assert!(f.rows("SELECT k FROM ta LIMIT 10").is_empty());
        // 同じ外側の区間で要求を満たせば、前の拒否は残らない。
        scope.decide(f.requirement("ta"), StatementViews::None);
        assert_eq!(f.alice_run(sql), "ok");
    }
    assert!(f.writer_is_free());
    assert_eq!(f.rows("SELECT k FROM ta LIMIT 10").len(), 1);
}

#[test]
fn refused_statement_does_not_advance_a_sequence() {
    let f = fx("recheck-sequence");
    let sql = "INSERT INTO ta VALUES (nextval('sq')) USING OPERATION_ID 'q1'";
    {
        let scope = WriterRecheckScope::enter(StatementRole::unswitched());
        scope.decide(f.requirement("tb"), StatementViews::None);
        assert_eq!(f.alice_run(sql), "42501");
    }
    assert_eq!(f.alice_run(sql), "ok");
    let rows = f.rows("SELECT k FROM ta LIMIT 10");
    assert_eq!(rows.len(), 1);
    assert!(rows[0].contains("SignedInteger(1)"), "{rows:?}");
}

#[test]
fn schema_usage_is_checked_and_a_dropped_schema_is_reported_as_missing() {
    let f = fx("recheck-schema");
    let key = f.schema_key("ts");
    let scope = WriterRecheckScope::enter(StatementRole::unswitched());
    scope.decide(f.requirement(&key), StatementViews::None);
    let sql = |n: u8| format!("INSERT INTO ta VALUES ({n}) USING OPERATION_ID 's{n}'");
    assert_eq!(f.alice_run(&sql(1)), "ok");
    scope.decide(
        AfterWriter::NotNeeded(NotNeeded::NoRelation),
        StatementViews::None,
    );
    f.admin_run("REVOKE USAGE ON SCHEMA sc FROM alice");
    scope.decide(f.requirement(&key), StatementViews::None);
    assert_eq!(f.alice_run(&sql(2)), "42501");
    scope.decide(
        AfterWriter::NotNeeded(NotNeeded::NoRelation),
        StatementViews::None,
    );
    f.admin_run("GRANT USAGE ON SCHEMA sc TO alice");
    f.admin_run("DROP SCHEMA sc CASCADE");
    scope.decide(f.requirement(&key), StatementViews::None);
    assert_eq!(f.alice_run(&sql(3)), "42P01");
}

/// 分割実行のチャンクと COPY の commit 時の再判定も、名前を書いた表の SCHEMA の `USAGE` を見る。
#[test]
fn chunk_and_copy_recheck_requires_schema_usage() {
    let f = fx("recheck-named");
    let key = f.schema_key("ts");
    let recheck =
        RelationPrivilegeRecheck::for_session(&bound(f.alice, false), A, PRIV_INSERT).expect("acl");
    let check = || {
        let r = f.core.begin_read_txn().expect("read txn");
        let tables = [key.clone()];
        (
            recheck.check_named_in_txn(&r, &tables).is_ok(),
            recheck.check_in_txn(&r, &tables).is_ok(),
        )
    };
    assert_eq!(check(), (true, true));
    f.admin_run("REVOKE USAGE ON SCHEMA sc FROM alice");
    assert_eq!(check(), (false, true));
}

#[test]
fn swallowed_refusal_is_reported_unless_the_write_was_committed() {
    let f = fx("recheck-swallowed");
    let refused = |committed: bool| {
        WriterRecheckScope::run(StatementRole::unswitched(), |scope| {
            scope.decide(f.requirement("tb"), StatementViews::None);
            if committed {
                note_committed();
            }
            assert!(f.core.storage.begin_write_txn().is_err());
            Ok(())
        })
    };
    assert_eq!(code(refused(false)), "42501");
    assert_eq!(code(refused(true)), "ok");
    // 保守・裏のジョブ・索引の作り直しの占有は、文の要求では判定しない。
    let scope = WriterRecheckScope::enter(StatementRole::unswitched());
    scope.decide(f.requirement("tb"), StatementViews::None);
    let wait = std::time::Duration::from_secs(1);
    assert!(f.core.storage.begin_rebuild_txn(false, wait).is_ok());
    assert!(matches!(
        f.core.storage.begin_background_job_txn(),
        Ok(Some(_))
    ));
    assert_eq!(code(scope.finish(Ok(()))), "ok");
}

/// 準備済みの文の要求は、占有を取るまで組み立てない。組み立てた結果は、読み取りのゲートが解析時に評価する要求と同じ。
#[test]
fn a_prepared_read_requirement_matches_the_read_gate() {
    let f = fx("recheck-prepared-read");
    let session = bound(f.admin, true);
    let alice = Principal::from_session(&bound(f.alice, false));
    let read = f.core.begin_read_txn().expect("read txn");
    let nested = "SELECT id FROM ta WHERE id IN (SELECT id FROM tb)";
    for (sql, class, tables) in [
        (
            "SELECT id FROM ta WHERE id = 1 FOR UPDATE",
            ReadRequirement::SelectForUpdate,
            &["ta"][..],
        ),
        (nested, ReadRequirement::SelectForUpdate, &["ta", "tb"]),
        (nested, ReadRequirement::Select, &["ta", "tb"]),
        ("SELECT id FROM ta", ReadRequirement::SelectPrecise, &["ta"]),
    ] {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokens");
        let names: Vec<String> = tables.iter().map(|t| t.to_string()).collect();
        let (gate, ..) =
            require_read_privileges_declared_in_txn(&read, A, &session, &tokens, class, &names)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .into_parts();
        assert!(!gate.is_empty());
        let prepared = RecordedRequirement::prepared(
            alice,
            A,
            PreparedDemand::Read(class),
            tokens.into(),
            names.into(),
            Default::default(),
        )
        .expect("acl subject");
        assert_eq!(prepared.wants(), gate, "{sql} {class:?}");
    }
}

/// 要求を決めていない文と、区間を張らずに束縛済みのロールで占有を取る処理は、固定文言の内部エラーで拒否する。占有は
/// 残らず、外側の区間だけが決めていない形も同じ。主体の無い処理（Rust の API・起動時の処理）は取れる。
#[test]
fn undecided_or_unscoped_statements_do_not_take_the_writer() {
    use crate::sql::policy_applicability::RowSecurityScope;
    let f = fx("recheck-undecided");
    let take = || {
        f.core
            .storage
            .begin_write_txn()
            .map(drop)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(crate::catalog::table_lookup_error)
    };
    let not_needed = || AfterWriter::NotNeeded(NotNeeded::NoRelation);
    let undecided = [
        WriterRecheckScope::run(StatementRole::unswitched(), |_| take()),
        WriterRecheckScope::run(StatementRole::unswitched(), |_| {
            WriterRecheckScope::run_decided(
                StatementRole::unswitched(),
                not_needed(),
                StatementViews::None,
                take,
            )
        }),
        WriterRecheckScope::run_decided(
            StatementRole::unswitched(),
            not_needed(),
            StatementViews::None,
            || WriterRecheckScope::run(StatementRole::unswitched(), |_| take()),
        ),
        // 失敗を握りつぶしても、成功として返らない。
        WriterRecheckScope::run(StatementRole::unswitched(), |_| {
            let _ = take();
            Ok(())
        }),
    ];
    for r in undecided {
        let e = r.expect_err("must be refused");
        assert_eq!(e.wire_code(), "XX000");
        assert_eq!(
            e.to_string(),
            "internal error: write privileges were not decided for the statement"
        );
        assert!(f.writer_is_free());
    }
    {
        let _role = RowSecurityScope::enter(true, Some(f.alice));
        assert!(take().is_err());
        assert_eq!(
            code(WriterRecheckScope::run_decided(
                StatementRole::unswitched(),
                not_needed(),
                StatementViews::None,
                take
            )),
            "ok"
        );
    }
    assert_eq!(code(take()), "ok");
}

/// 解析に失敗した文は、誤りを権限の拒否へ置き換えるときも、区間の決定を足さず、消さない。決めていない区間は占有を取れないまま、
/// 決めた区間は前の要求のまま。成功した文だけが自分の要求に置き換える。
#[test]
fn a_failed_parse_leaves_the_decision_unchanged() {
    let f = fx("recheck-failed-parse");
    let session = bound(f.alice, false);
    let tenant = ctx();
    let resolver = f.core.schema_resolver_for(&tenant, &session);
    let parse = |scope: &WriterRecheckScope, sql: &str| {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokens");
        let parsed = f.core.parse_tokens_gated(
            tokens,
            &session,
            A,
            Some(&resolver),
            None,
            None,
            None,
            scope,
        );
        code(parsed)
    };
    let takes_the_writer = || f.core.storage.begin_write_txn().is_ok();
    for (sql, expected) in [
        ("SELECT k FROM tb WHERE", "42501"),
        (
            "SELECT k FROM ta WHERE k IN (SELECT k FROM tb WHERE)",
            "42501",
        ),
        ("INSERT INTO ta (k) SELECT k FROM tb WHERE", "42501"),
        ("INSERT INTO sc.ts (k) SELECT k FROM tb WHERE", "42501"),
        ("INSERT INTO sc.ts (k) VALUES (nextval('sq')", "42601"),
        ("INSERT INTO ta (k) VALUES (1", "42601"),
    ] {
        let scope = WriterRecheckScope::enter(StatementRole::unswitched());
        assert_eq!(parse(&scope, sql), expected, "{sql}");
        assert!(!takes_the_writer(), "undecided: {sql}");
        scope.decide(f.requirement("ta"), StatementViews::None);
        assert_eq!(parse(&scope, sql), expected, "{sql}");
        assert!(takes_the_writer(), "satisfied: {sql}");
        scope.decide(f.requirement("tb"), StatementViews::None);
        assert_eq!(parse(&scope, sql), expected, "{sql}");
        assert!(!takes_the_writer(), "refused: {sql}");
        assert_eq!(parse(&scope, "INSERT INTO ta (k) VALUES (1)"), "ok");
        assert!(takes_the_writer(), "replaced: {sql}");
    }
}

/// HTTP の書き込み入口の区間は、要求を置くまで占有を取れない。現在のロールの束縛（`RowSecurityScope`）が無くても見つかる。
#[test]
fn a_bound_write_entry_has_to_decide_before_the_writer() {
    let f = fx("recheck-bound-entry");
    let session = bound(f.alice, false);
    let take = || {
        f.core
            .storage
            .begin_write_txn_for(crate::storage::writer_use::WriterUse::Statement)
            .map(drop)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(crate::catalog::table_lookup_error)
    };
    let open = || f.core.begin_bound_write(&ctx(), &session).expect("scope");
    let undecided = open();
    assert_eq!(code(undecided.finish(take())), "XX000");
    assert!(f.writer_is_free());
    let decided = open();
    f.core
        .require_table_write_privilege(&decided, &ctx(), &session, "ta", PRIV_INSERT)
        .expect("granted");
    assert_eq!(code(decided.finish(take())), "ok");
    // 権限が無ければ、決める前に拒否する。
    let refused = open();
    let denied = crate::catalog::privilege::PRIV_DELETE;
    let verdict = f
        .core
        .require_table_write_privilege(&refused, &ctx(), &session, "ta", denied);
    assert_eq!(code(verdict), "42501");
}

/// 占有をすでに持つ Tx でも、準備済みの書き込みは、`Bind` した主体ではなく渡した主体のロールで判定する。占有を DDL で
/// 取った場合と DML で取った場合、まだ取っていない場合で、結果は同じになる。
#[test]
fn prepared_writes_use_the_executing_role_whoever_holds_the_writer() {
    for before in [
        "SELECT 1",
        "INSERT INTO tb VALUES (7) USING OPERATION_ID 'held'",
        "CREATE TABLE extra (k BIGINT)",
    ] {
        for (table, want) in [("ta", "ok"), ("tb", "42501")] {
            let f = fx("recheck-prepared-holder");
            let mut admin = bound(f.admin, true);
            let mut alice = bound(f.alice, false);
            let mut txn = f.core.new_session_transaction();
            assert_eq!(run_txn(&f, &mut admin, &mut txn, "BEGIN"), "ok");
            assert_eq!(run_txn(&f, &mut admin, &mut txn, before), "ok", "{before}");
            let sql = format!("INSERT INTO {table} VALUES (1) USING OPERATION_ID 'p'");
            let prepared = f
                .core
                .parse_sql_prepared_with_declared_in_txn(&admin, &txn, &sql, &[])
                .expect("prepare");
            let refreshed = f
                .core
                .refresh_prepared_in_txn(&admin, &txn, &std::sync::Arc::new(prepared))
                .expect("refresh");
            let parsed = f
                .core
                .bind_refreshed_in_txn(&admin, &txn, &refreshed, &[])
                .expect("bind");
            let got =
                f.core
                    .execute_prepared_in_txn(&ctx(), &mut alice, &mut txn, &refreshed, &parsed);
            assert_eq!(code(got), want, "{before} / {table}");
            let status = if want == "ok" {
                TransactionStatus::InTransaction
            } else {
                TransactionStatus::Failed
            };
            assert_eq!(txn.status(), status, "{before} / {table}");
        }
    }
}

/// 占有の前のスナップショットから見た行ポリシーは、文の形によらず控え、占有の後に照合する。行を書かない文と、占有の後の
/// 書き込みトランザクションからの読み取りは控えない。
#[test]
fn a_policy_seen_before_the_writer_is_compared_after_it() {
    use crate::sql::row_policy::policies_apply;
    let f = fx("recheck-policy-reads");
    let take = || {
        f.core
            .storage
            .begin_write_txn_for(crate::storage::writer_use::WriterUse::Statement)
            .map(drop)
            .map_err(crate::catalog::convert_storage_error)
            .map_err(crate::catalog::table_lookup_error)
    };
    let toggle = |on: bool| {
        let verb = if on { "ENABLE" } else { "DISABLE" };
        let sql = format!("ALTER TABLE ta {verb} ROW LEVEL SECURITY");
        std::thread::scope(|t| t.spawn(|| f.admin_run(&sql)).join().expect("toggle"));
    };
    let run = |kind: Option<&str>, change: Option<bool>, in_writer: bool| {
        WriterRecheckScope::run(StatementRole::unswitched(), |scope| {
            if let Some(sql) = kind {
                scope.note_kind(&f.core.parse_sql(sql).expect(sql));
            }
            scope.decide(
                AfterWriter::NotNeeded(NotNeeded::NoRelation),
                StatementViews::None,
            );
            if in_writer {
                let w = f.core.storage.db().begin_write().expect("write txn");
                policies_apply(&w, &ctx(), "ta")?;
            } else {
                policies_apply(&f.core.begin_read_txn()?, &ctx(), "ta")?;
            }
            change.into_iter().for_each(toggle);
            take()
        })
    };
    assert_eq!(code(run(None, None, false)), "ok");
    assert_eq!(code(run(None, Some(true), false)), "40001");
    assert!(f.writer_is_free());
    let insert = "INSERT INTO ta (k) SELECT k FROM tb LIMIT 1";
    assert_eq!(code(run(Some(insert), Some(false), false)), "40001");
    let select = "SELECT k FROM ta LIMIT 1";
    assert_eq!(code(run(Some(select), Some(true), false)), "ok");
    assert_eq!(code(run(None, Some(false), true)), "ok");
}

/// 控えたビューの照合が拒否したときだけ、`views_refused` が立つ。ほかの判定の拒否と、同じ定義のままの占有では立たない。
#[test]
fn only_a_changed_view_marks_the_views_as_refused() {
    use crate::sql::row_policy::policies_apply;
    let f = fx("recheck-views-refused");
    f.admin_run("CREATE VIEW vt AS SELECT k FROM ta");
    let views = |changed: bool| {
        let read = f.core.begin_read_txn().expect("read");
        let def = crate::catalog::view_definition_in(&read, "vt").expect("vt");
        let mut def = def.expect("vt");
        if changed {
            def.body_sql.push_str(" LIMIT 1");
        }
        let name = "vt".to_string();
        StatementViews::owned(vec![crate::sql::temp_catalog::ExpandedView { name, def }])
    };
    // `tb` への権限は無い。行ポリシーは、控えた後に別のセッションが有効にする。
    for (table, changed, policy, want) in [
        ("ta", false, false, ("ok", false)),
        ("ta", true, false, ("40001", true)),
        ("tb", true, false, ("42501", false)),
        ("ta", false, true, ("40001", false)),
    ] {
        let mut refused = None;
        let result = WriterRecheckScope::run(StatementRole::unswitched(), |scope| {
            scope.decide(f.requirement(table), views(changed));
            if policy {
                policies_apply(&f.core.begin_read_txn()?, &ctx(), "ta")?;
                let sql = "ALTER TABLE ta ENABLE ROW LEVEL SECURITY";
                std::thread::scope(|t| t.spawn(|| f.admin_run(sql)).join().expect("enable"));
            }
            let taken = f
                .core
                .storage
                .begin_write_txn_for(crate::storage::writer_use::WriterUse::Statement)
                .map(drop)
                .map_err(crate::catalog::convert_storage_error)
                .map_err(crate::catalog::table_lookup_error);
            refused = Some(scope.views_refused());
            taken
        });
        let got = code(result);
        assert_eq!(
            (got.as_str(), refused),
            (want.0, Some(want.1)),
            "{table} {changed} {policy}"
        );
    }
    assert!(f.writer_is_free());
}

/// 占有の直後の判定を使い回すのは、同じ占有を持ち続けていて、同じ主体・テナント・表への、求める権限を含む要求のときだけ。
#[test]
fn a_judgement_is_reused_only_while_the_same_writer_is_held() {
    let f = fx("recheck-reuse");
    let ask = |id: u64, tenant: &str, table: &str, bits: u16| {
        RelationPrivilegeRecheck::for_view_write(&bound(id, false), tenant, bits)
            .expect("bound")
            .judged_since_acquired(table, None)
    };
    let same = || ask(f.alice, A, "ta", PRIV_INSERT);
    let scope = WriterRecheckScope::enter(StatementRole::unswitched());
    scope.decide(f.requirement("ta"), StatementViews::None);
    assert!(!same(), "before the writer");
    let writer = f.core.storage.begin_write_txn().expect("writer");
    assert!(same());
    assert!(!ask(f.admin, A, "ta", PRIV_INSERT));
    assert!(!ask(f.alice, "tenant-b", "ta", PRIV_INSERT));
    assert!(!ask(f.alice, A, "tb", PRIV_INSERT));
    assert!(!ask(f.alice, A, "ta", PRIV_INSERT | PRIV_DELETE));
    assert!(!ask(f.alice, A, "ta", 0));
    {
        // 内側の文は、外側の文の要求を使わない。
        let _inner = WriterRecheckScope::enter(StatementRole::unswitched());
        assert!(!same());
    }
    drop(writer);
    assert!(!same(), "after the release");
    // 文の要求で判定しない占有では、取り直しても使わない。
    let wait = std::time::Duration::from_secs(1);
    let rebuild = f.core.storage.begin_rebuild_txn(false, wait);
    assert!(rebuild.is_ok() && !same());
    drop(rebuild);
    let writer = f.core.storage.begin_write_txn().expect("writer");
    assert!(same());
    // トリガーに置き換わりうる文の要求は、置き換わらないと確かめたコマンドのときだけ使う。
    let insert = Some(ViewWriteCommand::Insert);
    let as_command = |direct| {
        RelationPrivilegeRecheck::for_view_write(&bound(f.alice, false), A, PRIV_INSERT)
            .expect("bound")
            .judged_since_acquired("ta", direct)
    };
    assert!(as_command(insert));
    drop(writer);
    scope.decide(f.requirement_of("ta", insert), StatementViews::None);
    let writer = f.core.storage.begin_write_txn().expect("writer");
    assert!(as_command(insert));
    assert!(!as_command(None));
    assert!(!as_command(Some(ViewWriteCommand::Update)));
    scope.decide(
        AfterWriter::NotNeeded(NotNeeded::NoRelation),
        StatementViews::None,
    );
    assert!(!same(), "not judged");
    scope.decide(f.requirement("ta"), StatementViews::None);
    assert!(!same(), "decided again");
    drop(writer);
}

/// 時間の上限を過ぎた Tx に重ねる、直列化の衝突。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Conflict {
    None,
    Row,
    View,
}

/// 読んだ後に時間の上限を過ぎた明示 Tx が、待たずに占有を取るときのコードを、`tb`（権限なし）と `ta`（権限あり）の要求の
/// 順に返す。`conflict` が `Row` なら、読んだ表へほかの書き手が先に確定し、`View` なら、文が展開したビューの定義が変わって
/// いる。上限の前に読み終えなければ `None`。
fn codes_past_the_limit(f: &Fx, limit: Duration, conflict: Conflict) -> Option<[String; 2]> {
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    for sql in ["BEGIN", "SELECT k FROM ta LIMIT 1"] {
        if run_txn(f, &mut s, &mut txn, sql) != "ok" {
            return None;
        }
    }
    if conflict == Conflict::Row {
        f.admin_run("INSERT INTO ta VALUES (1) USING OPERATION_ID 'conflict'");
    }
    let expanded = (conflict == Conflict::View).then(|| {
        let read = f.core.begin_read_txn().expect("read");
        let def = crate::catalog::view_definition_in(&read, "vt").expect("vt");
        let mut def = def.expect("vt");
        def.body_sql.push_str(" LIMIT 1");
        let name = "vt".to_string();
        crate::sql::temp_catalog::ExpandedView { name, def }
    });
    std::thread::sleep(limit);
    let codes = ["tb", "ta"].map(|table| {
        let views = expanded.iter().cloned().collect::<Vec<_>>();
        code(WriterRecheckScope::run(
            StatementRole::unswitched(),
            |scope| {
                scope.decide(f.requirement(table), StatementViews::owned(views));
                txn.ensure_writer_with(&ctx(), true)
            },
        ))
    });
    // 占有の直後の判定の拒否では、Tx を失敗にするのは文の実行側。
    if conflict != Conflict::View {
        assert_eq!(txn.status(), TransactionStatus::Failed, "{codes:?}");
    }
    assert!(f.writer_is_free(), "{codes:?}");
    Some(codes)
}

/// 占有を取った後の失敗が重なれば、権限の拒否・直列化の衝突・Tx の時間の上限の順に返す（SQL-31・SQL-38 のポインタ、
/// Issue #4661）。上限を過ぎていても権限の拒否を見落とさず、どの失敗でも占有は残らない。
#[test]
fn failures_after_the_writer_are_reported_in_a_fixed_order() {
    let mut f = fx("recheck-order");
    f.admin_run("GRANT SELECT ON ta TO alice");
    f.admin_run("CREATE VIEW vt AS SELECT k FROM ta");
    for (conflict, second) in [
        (Conflict::None, "54000"),
        (Conflict::Row, "40001"),
        (Conflict::View, "40001"),
    ] {
        let mut limit = Duration::from_millis(50);
        let codes = loop {
            let limits = TransactionLimits {
                max_duration: limit,
                ..TransactionLimits::default()
            };
            f = Fx {
                core: f.core.with_transaction_limits(limits),
                ..f
            };
            if let Some(codes) = codes_past_the_limit(&f, limit, conflict) {
                break codes;
            }
            // 遅い機械では、読み終わる長さまで上限を延ばす。
            limit *= 2;
            assert!(limit < Duration::from_secs(60), "the read never finished");
        };
        assert_eq!(codes, ["42501", second], "{conflict:?}");
    }
}

/// 残り時間が切れる位置を文の全体で 1 つずつずらす。占有を取れなければ `55P03` で、権限の拒否は見せない。取れれば、
/// 再判定の前後のどこで切れても `42501` で拒否する。待つ前に切れていれば `54000`。
#[test]
fn time_running_out_never_hides_or_leaks_the_refusal() {
    use crate::interrupt::{clock_reads, schedule_clock_jump};
    let f = fx("recheck-time-left");
    let f = Fx {
        core: f.core.with_write_lock_wait(Duration::from_millis(100)),
        ..f
    };
    let outer = WriterRecheckScope::enter(StatementRole::unswitched());
    outer.decide(f.requirement("tb"), StatementViews::None);
    let sweep = |refusal: &str, held: bool| {
        let mut seen = Vec::new();
        for after in 0.. {
            let mut s = bound(f.alice, false);
            let mut txn = f.core.new_session_transaction();
            assert_eq!(run_txn(&f, &mut s, &mut txn, "BEGIN"), "ok");
            let before = clock_reads();
            let got = {
                let _jump = schedule_clock_jump(after, Duration::from_secs(3600));
                let sql = "INSERT INTO ta VALUES (1) USING OPERATION_ID 'late'";
                run_txn(&f, &mut s, &mut txn, sql)
            };
            assert!(got == "54000" || got == refusal, "read {after}: {got}");
            assert_eq!(txn.status(), TransactionStatus::Failed, "read {after}");
            // 外側の要求に拒否されない、文の権限で判定しない入口で見る。
            let free = || {
                f.core
                    .storage
                    .begin_rebuild_txn(false, Duration::ZERO)
                    .is_ok()
            };
            assert!(held || free(), "read {after}");
            if clock_reads() - before <= after {
                break;
            }
            seen.push(got);
        }
        assert!(seen.iter().any(|c| c == refusal), "{seen:?}");
        assert!(seen.iter().any(|c| c == "54000"), "{seen:?}");
    };
    std::thread::scope(|t| {
        let (held, wait_held) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let storage = &f.core.storage;
        t.spawn(move || {
            let _writer = storage.begin_explicit_write_txn().expect("holder");
            held.send(()).expect("held");
            let _ = wait_release.recv();
        });
        wait_held.recv().expect("held");
        sweep("55P03", true);
        drop(release);
    });
    sweep("42501", false);
    drop(outer);
    assert!(f.rows("SELECT k FROM ta LIMIT 10").is_empty());
}
