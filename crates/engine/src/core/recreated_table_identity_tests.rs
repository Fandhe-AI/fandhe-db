//! 同じ名前で作り直された表の識別（Issue #3576。SQL-40 のポインタ。設計は
//! `docs/design/schema-tenant-namespace.md`「同じ名前の作り直し」）の単体テスト。
//!
//! 自動コミットの Bind は wire と同じ呼び出し順（同一性 → 束縛 → 列の導出 → Bind 用の照合）で呼ぶ。
//! 判定の後・列の導出の前の DDL は wire 越しに決定的に起こせないため、ここで固定する。

use super::EngineCore;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

const A: &str = "tenant-a";

pub(super) struct Fx {
    pub(super) core: EngineCore,
    _g: CleanupGuard,
    pub(super) admin: u64,
    pub(super) alice: u64,
}

pub(super) fn ctx() -> PolicyContext {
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

pub(super) fn fx(label: &str) -> Fx {
    let path = unique_db_path(label);
    let g = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open");
    storage
        .create_table(&TableSchema::new(
            "ca",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("n", ColumnType::BigInt, false),
            ],
        ))
        .expect("table");
    let admin = role(&storage, "admin_r");
    let alice = role(&storage, "alice");
    Fx {
        core: EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        _g: g,
        admin,
        alice,
    }
}

pub(super) fn bound(id: u64, ddl: bool) -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(id, id);
    assert!(s.bind_resolution_tenant(A));
    if ddl {
        s.allow_ddl();
    }
    s
}

impl Fx {
    pub(super) fn admin_run(&self, sql: &str) {
        let mut s = bound(self.admin, true);
        self.core
            .execute_sql_in_session(&ctx(), &mut s, sql)
            .unwrap_or_else(|e| panic!("{sql} must succeed, got {e:?}"));
    }

    /// 同じ名前で、別の列の構成の表へ作り直す（任意で `alice` へ SELECT を付ける）。
    fn recreate_ca(&self, grant: bool) {
        self.admin_run("DROP TABLE ca");
        self.admin_run("CREATE TABLE ca (embedding VECTOR(2), n BIGINT, extra TEXT)");
        if grant {
            self.admin_run("GRANT SELECT ON ca TO alice");
        }
    }

    fn begin(&self, s: &mut SessionState) -> crate::sql::transaction::SessionTransaction<'_> {
        let mut txn = self.core.new_session_transaction();
        self.core
            .execute_sql_in_txn(&ctx(), s, &mut txn, "BEGIN")
            .expect("begin");
        txn
    }
}

pub(super) const SQL: &str = "SELECT n FROM ca LIMIT 5";

/// 自動コミットの Bind: 同一性の取得の後・列の導出の前に表が作り直されたら、Bind 用の照合が `0A000` で拒否する。
/// 作り直しが無い場合と、行の書き込みだけを挟んだ場合は、Bind 用の照合も Execute の照合も通る。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直された表は別の表として固定文言の 0A000 で拒否する
#[test]
fn autocommit_bind_rejects_table_recreated_between_identity_and_describe() {
    for (label, grant) in [("grant", true), ("nogrant", false)] {
        let f = fx(&format!("recreated-bind-{label}"));
        f.admin_run("GRANT SELECT ON ca TO alice");
        let s = bound(f.alice, false);
        let prepared = f
            .core
            .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
            .expect("parse");
        let txn = f.core.new_session_transaction();

        // 陰性対照: 行の書き込みだけ。
        let identity = f
            .core
            .prepared_relation_identity_in_txn(&s, &txn, &prepared)
            .expect("identity");
        f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
        f.admin_run("UPDATE ca SET n = 2");
        f.admin_run("DELETE FROM ca");
        f.core
            .check_prepared_relation_identity_at_bind(&s, &txn, &prepared, &identity)
            .expect("row writes keep the bind check");
        f.core
            .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
            .expect("row writes keep the execute check");

        let identity = f
            .core
            .prepared_relation_identity_in_txn(&s, &txn, &prepared)
            .expect("identity");
        let parsed = f
            .core
            .bind_refreshed_in_txn(&s, &txn, &prepared, &[])
            .expect("bind");
        f.recreate_ca(grant);
        let _ = f.core.describe_parsed_in_txn(&s, &txn, &parsed);
        let e = f
            .core
            .check_prepared_relation_identity_at_bind(&s, &txn, &prepared, &identity)
            .expect_err("recreated table must be rejected");
        assert_eq!(e.wire_code(), "0A000", "{label}");
        let msg = e.to_string();
        for needle in ["ca", "tenant", "#"] {
            assert!(!msg.contains(needle), "{needle} leaked: {msg}");
        }
        // Execute の照合は従来どおり、種別だけを比べる（表の作り直しは同じ種別）。
        f.core
            .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
            .expect("execute check compares identity only");
    }
}

/// 版は比べるだけで、portal の同一性の等価には入らない: `ALTER TABLE` の後も Execute の照合は通る。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直された表は別の表として固定文言の 0A000 で拒否する
#[test]
fn execute_check_ignores_revisions_after_alter() {
    let f = fx("recreated-exec-alter");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity");
    f.admin_run("ALTER TABLE ca ADD COLUMN extra TEXT");
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect("alter keeps the execute check");
    let e = f
        .core
        .check_prepared_relation_identity_at_bind(&s, &txn, &prepared, &identity)
        .expect_err("alter inside the bind window is rejected (fail-closed)");
    assert_eq!(e.wire_code(), "0A000");
}

/// 明示 Tx: `BEGIN` の後に取り消し → 削除 → 同名の作成 → 付与されても、Describe(S)・Bind・
/// Execute の再検査は `40001` で拒否する（`BEGIN` 時点の取り消しを作り直しで覆い隠せない）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn explicit_txn_rejects_table_recreated_after_begin_even_with_new_grant() {
    let f = fx("recreated-explicit");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.begin(&mut s);
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind before recreation");
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    f.recreate_ca(true);

    for (what, r) in [
        (
            "describe",
            f.core.describe_prepared_in_txn(&s, &txn, &prepared).err(),
        ),
        (
            "bind",
            f.core.bind_prepared_in_txn(&s, &txn, &prepared, &[]).err(),
        ),
        (
            "recheck",
            f.core
                .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
                .err(),
        ),
    ] {
        let e = r.unwrap_or_else(|| panic!("{what} must be rejected"));
        assert_eq!(e.wire_code(), "40001", "{what}");
    }
}

/// 拒否の順序: `BEGIN` 時点で SELECT が無ければ、作り直されても `42501`（`40001` にして DDL の有無を示さない）。
/// 新しい表に SELECT が無い場合も `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn explicit_txn_denial_comes_before_recreation_check() {
    // BEGIN 時点で権限が無い。
    let f = fx("recreated-order-begin");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[]);
    assert_eq!(prepared.err().map(|e| e.wire_code()), Some("42501"));
    f.admin_run("GRANT SELECT ON ca TO alice");
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    f.admin_run("REVOKE SELECT ON ca FROM alice");
    let txn = f.begin(&mut s);
    f.recreate_ca(true);
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("denied at begin");
    assert_eq!(e.wire_code(), "42501");

    // 新しい表に権限が無い。
    let f = fx("recreated-order-latest");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.begin(&mut s);
    f.recreate_ca(false);
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("denied on the new table");
    assert_eq!(e.wire_code(), "42501");
}

/// 明示 Tx の対照: DDL が無い場合と行の書き込みだけの場合は通る。`ALTER TABLE` は版が進むため `40001`
/// （Issue #4726）。権限を判定しないセッションは従来どおり。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn explicit_txn_controls() {
    let f = fx("recreated-explicit-controls");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.begin(&mut s);
    f.core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("no ddl");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    f.core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("row writes only");
    f.core
        .describe_prepared_in_txn(&s, &txn, &prepared)
        .expect("describe after row writes");

    // 権限を判定しないセッションは、作り直しの後も `BEGIN` 時点の表で通る。
    let mut open = SessionState::default();
    assert!(open.bind_resolution_tenant(A));
    let prepared_open = f
        .core
        .parse_sql_prepared_with_declared_in_session(&open, SQL, &[])
        .expect("parse");
    let txn_open = f.begin(&mut open);
    f.recreate_ca(false);
    f.core
        .bind_prepared_in_txn(&open, &txn_open, &prepared_open, &[])
        .expect("unenforced session keeps the begin snapshot");

    let f = fx("recreated-explicit-alter");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.begin(&mut s);
    f.admin_run("ALTER TABLE ca ADD COLUMN extra TEXT");
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("alter after begin is rejected (fail-closed)");
    assert_eq!(e.wire_code(), "40001");
}

/// ビューの下の基底表だけを作り直した場合も `40001`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。明示 Tx の `BEGIN` の後の作り直しは 40001（Issue #4726）
#[test]
fn explicit_txn_rejects_recreated_base_table_under_a_view() {
    let f = fx("recreated-view-base");
    f.admin_run("CREATE VIEW v AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON v TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM v", &[])
        .expect("parse");
    let txn = f.begin(&mut s);
    f.admin_run("DROP VIEW v");
    f.admin_run("DROP TABLE ca");
    f.admin_run("CREATE TABLE ca (embedding VECTOR(2), n BIGINT)");
    f.admin_run("CREATE VIEW v AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON v TO alice");
    let e = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect_err("recreated view and base must be rejected");
    assert_eq!(e.wire_code(), "40001");
}

/// 本文が同一のまま作り直したビューは、Execute の照合でも `0A000` になる（ビューは版も比べる）。
/// 表の ALTER は通る（`execute_check_ignores_revisions_after_alter`）。
/// ビューの `ids` は定義のバイト列そのものなので、本文が同一なら作り直しても `ids` は変わらない（実測）。
/// このテストが拒否されるのは版の比較（`matches_for_execute`）だけによる。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直されたビューは別のビューとして固定文言の 0A000 で拒否する
#[test]
fn execute_check_rejects_view_recreated_with_same_body() {
    let f = fx("recreated-view-same-body");
    f.admin_run("CREATE VIEW va AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON va TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    let s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM va", &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity");
    f.core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect("unchanged view passes");
    f.admin_run("DROP VIEW va");
    f.admin_run("CREATE VIEW va AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON va TO alice");
    let e = f
        .core
        .check_prepared_relation_identity(&s, &txn, &prepared, &identity)
        .expect_err("same-body recreated view must be rejected");
    assert_eq!(e.wire_code(), "0A000");
    let msg = e.to_string();
    for needle in ["va", "tenant", "#"] {
        assert!(!msg.contains(needle), "{needle} leaked: {msg}");
    }
}

/// 自動コミットの共有スナップショット（Issue #4302）。`point` を開いた後の作り直し・取り消しは、`point` を渡した
/// 段（同一性・束縛）には見えず、渡さない段（従来の入口）には見える。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）の「それ以外」と残る差 (1)。Bind 内は 1 つのスナップショットで判定する
#[test]
fn autocommit_bind_stages_share_the_opened_snapshot() {
    let f = fx("readpoint-bind");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let txn = f.core.new_session_transaction();
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    assert!(point.is_open());
    let before = f
        .core
        .prepared_relation_identity_in_txn_at(&s, &txn, &prepared, &point)
        .expect("identity");

    // 作り直し後に付与も無い: 最新を読む段は拒否し、`point` を読む段は作り直し前の状態で通る。
    f.recreate_ca(false);
    let shared = f
        .core
        .prepared_relation_identity_in_txn_at(&s, &txn, &prepared, &point)
        .expect("identity at point");
    assert_eq!(shared, before, "the point must not see the recreation");
    let fresh = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, &prepared)
        .expect("identity fresh");
    assert_ne!(fresh, before);
    f.core
        .bind_refreshed_in_txn_at(&s, &txn, &prepared, &[], &point)
        .expect("every decision of the bind comes from the one snapshot");
    let e = f
        .core
        .bind_refreshed_in_txn(&s, &txn, &prepared, &[])
        .expect_err("a fresh snapshot has no grant on the recreated table");
    assert_eq!(e.wire_code(), "42501");
    assert!(!e.to_string().contains('#'));

    // Bind の終わりの照合は新しい最新を読むので、Bind 中の作り直しは従来どおり `0A000`。
    let e = f
        .core
        .check_prepared_relation_identity_at_bind(&s, &txn, &prepared, &before)
        .expect_err("the end-of-bind check still sees the recreation");
    assert_eq!(e.wire_code(), "0A000");
}

/// 明示 Tx では共有スナップショットは空で、`BEGIN` 時点の読み取り元の選択は変わらない。
#[test]
fn explicit_txn_has_no_autocommit_read_point() {
    let f = fx("readpoint-explicit");
    let mut s = bound(f.alice, false);
    let txn = f.begin(&mut s);
    assert!(!f
        .core
        .open_autocommit_read_point(&s, &txn)
        .expect("point")
        .is_open());

    // 権限を強制しない（未束縛の）セッションは、自動コミットでも読み取り Tx を開かない。
    let unbound = SessionState::default();
    let idle = f.core.new_session_transaction();
    assert!(!f
        .core
        .open_autocommit_read_point(&unbound, &idle)
        .expect("point")
        .is_open());
}

/// Execute: ゲートが読んだスナップショットのまま読み取る。ゲートの後に増えた行は見えず、点を渡さなければ見える。
/// 一時表の文は別のコアが実行するので、固定したスナップショットを取り出さない。
#[test]
fn autocommit_execute_reads_the_snapshot_the_gate_checked() {
    let f = fx("readpoint-exec");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let mut txn = f.core.new_session_transaction();
    let parsed = f
        .core
        .bind_refreshed_in_txn(&s, &txn, &prepared, &[])
        .expect("bind");
    macro_rules! rows {
        ($point:expr) => {
            match f
                .core
                .execute_prepared_in_txn_expecting_at(
                    &ctx(),
                    &mut s,
                    &mut txn,
                    &prepared,
                    &parsed,
                    None,
                    $point,
                )
                .expect("execute")
            {
                crate::sql::SqlOutcome::Query(r) => r.rows.len(),
                other => panic!("unexpected outcome {other:?}"),
            }
        };
    }

    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");
    assert_eq!(rows!(point), 1);
    let empty = crate::core::AutocommitReadPoint::empty();
    assert_eq!(rows!(empty), 2);

    // 固定は 1 回の実行だけに効く。次の実行は新しい行を見る。
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    assert_eq!(rows!(point), 2);

    // 一時表の文は、点が開いていても一時表の行を読む。
    f.core
        .execute_sql_in_session(
            &ctx(),
            &mut s,
            "CREATE TEMP TABLE tmp1 (id BIGINT PRIMARY KEY, n BIGINT)",
        )
        .expect("temp table");
    f.core
        .execute_sql_in_session(&ctx(), &mut s, "INSERT INTO tmp1 (id, n) VALUES (7, 7)")
        .expect("temp row");
    let tprep = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, "SELECT n FROM tmp1 LIMIT 5", &[])
        .expect("parse temp");
    let tparsed = f
        .core
        .bind_refreshed_in_txn(&s, &txn, &tprep, &[])
        .expect("bind temp");
    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    match f
        .core
        .execute_prepared_in_txn_expecting_at(
            &ctx(),
            &mut s,
            &mut txn,
            &tprep,
            &tparsed,
            None,
            point,
        )
        .expect("temp execute")
    {
        crate::sql::SqlOutcome::Query(r) => assert_eq!(r.rows.len(), 1),
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// 読み取り文を Bind 済みにする（テスト用）。
pub(super) fn prepare_read(
    f: &Fx,
    s: &SessionState,
    txn: &crate::sql::transaction::SessionTransaction<'_>,
    sql: &str,
) -> (super::PreparedSql, super::ParsedSql) {
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(s, sql, &[])
        .expect("parse");
    let parsed = f
        .core
        .bind_refreshed_in_txn(s, txn, &prepared, &[])
        .expect("bind");
    (prepared, parsed)
}

/// Bind 済みの読み取り文を `point` つきで実行して行数を返す（テスト用）。
pub(super) fn exec_rows<'a>(
    f: &'a Fx,
    s: &mut SessionState,
    txn: &mut crate::sql::transaction::SessionTransaction<'a>,
    bound_stmt: &(super::PreparedSql, super::ParsedSql),
    point: crate::core::AutocommitReadPoint,
) -> usize {
    match f
        .core
        .execute_prepared_in_txn_expecting_at(
            &ctx(),
            s,
            txn,
            &bound_stmt.0,
            &bound_stmt.1,
            None,
            point,
        )
        .expect("execute")
    {
        crate::sql::SqlOutcome::Query(r) => r.rows.len(),
        other => panic!("unexpected outcome {other:?}"),
    }
}

/// Execute のゲートを `point` で通した後に別接続で `REVOKE` と行の追加が入っても、同じ `point` の読み取りは
/// ゲートの時点の内容で行う（判定と読み取りが同じ時点）。対照として、最新で判定し直す呼び出しは `42501`。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）の残る差 (1)。REVOKE は最新の判定で拒否する（共有点の判定は点の時点に固定）
#[test]
fn autocommit_gate_and_read_share_one_point_across_revoke() {
    let f = fx("readpoint-revoke");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    let mut txn = f.core.new_session_transaction();
    let stmt = prepare_read(&f, &s, &txn, SQL);
    let (prepared, parsed) = (&stmt.0, &stmt.1);
    let identity = f
        .core
        .prepared_relation_identity_in_txn(&s, &txn, prepared)
        .expect("identity");

    let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
    f.core
        .check_prepared_relation_identity_at(&s, &txn, prepared, &identity, &point)
        .expect("identity at point");
    f.core
        .recheck_prepared_read_privileges_in_txn_at(&s, &txn, prepared, parsed, &point)
        .expect("gate passes at the point");

    f.admin_run("REVOKE SELECT ON ca FROM alice");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (2, '[1,2]', 2)");

    // 同じ `point` の読み取りは、ゲートの時点（付与あり・1 行）のまま。
    assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, point), 1);

    // 対照: 最新で判定し直す呼び出しは `42501`（他表の存在情報を含まない）。
    let e = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, prepared, parsed)
        .expect_err("a fresh gate sees the revoke");
    assert_eq!(e.wire_code(), "42501");
    assert!(!e.to_string().contains('#'));
}

/// RLS ポリシー式・UDF・ビュー展開を含む SELECT でも、外側の文が固定点を 1 回目に取り出して読む
/// （式の評価・展開が先に別の読み取り Tx を開いて固定分を消費しない）。点の後の行の追加は見えない。
#[test]
fn autocommit_outer_statement_takes_the_pinned_point_with_rls_udf_view() {
    let f = fx("readpoint-reentry");
    f.admin_run("CREATE FUNCTION plus1(x) AS x + 1");
    f.admin_run("GRANT SELECT ON ca TO alice");
    f.admin_run("ALTER TABLE ca ENABLE ROW LEVEL SECURITY");
    f.admin_run("CREATE POLICY p ON ca USING (n > 0)");
    f.admin_run("CREATE VIEW vca AS SELECT n FROM ca");
    f.admin_run("GRANT SELECT ON vca TO alice");
    f.admin_run("GRANT SELECT ON ca TO admin_r");
    f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (1, '[1,2]', 1)");
    let mut s = bound(f.alice, false);
    f.core.load_session_udfs(&ctx(), &mut s).expect("load udfs");
    let mut txn = f.core.new_session_transaction();
    for sql in [
        "SELECT n FROM ca LIMIT 5",
        "SELECT n FROM ca WHERE plus1(n) > 0 LIMIT 5",
        "SELECT n FROM vca LIMIT 5",
        "SELECT n FROM vca WHERE plus1(n) > 0 LIMIT 5",
    ] {
        let stmt = prepare_read(&f, &s, &txn, sql);
        let point = f.core.open_autocommit_read_point(&s, &txn).expect("point");
        f.admin_run("INSERT INTO ca (id, embedding, n) VALUES (9, '[1,2]', 9)");
        assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, point), 1, "{sql}");
        let empty = crate::core::AutocommitReadPoint::empty();
        assert_eq!(exec_rows(&f, &mut s, &mut txn, &stmt, empty), 2, "{sql}");
        f.admin_run("DELETE FROM ca WHERE n = 9");
    }
}

/// `Idle` で開いた点を `BEGIN` 後の Tx へ渡しても無視する: `BEGIN` 後の `REVOKE` を、点なしと同じく `42501` で
/// 検出する（古い点で最新の判定をすり替えて取り消しの検査をすり抜けない）。
// intentional: docs/design/schema-tenant-namespace.md
// 根拠の節: 判定の時点（Issue #3561）。REVOKE は最新の判定で拒否し、`Idle` 以外では共有点を使わない
#[test]
fn idle_point_is_ignored_once_the_txn_has_begun() {
    let f = fx("readpoint-stale-after-begin");
    f.admin_run("GRANT SELECT ON ca TO alice");
    let mut s = bound(f.alice, false);
    let idle = f.core.new_session_transaction();
    let prepared = f
        .core
        .parse_sql_prepared_with_declared_in_session(&s, SQL, &[])
        .expect("parse");
    let point = f.core.open_autocommit_read_point(&s, &idle).expect("point");
    assert!(point.is_open());
    let txn = f.begin(&mut s);
    let parsed = f
        .core
        .bind_prepared_in_txn(&s, &txn, &prepared, &[])
        .expect("bind before revoke");
    f.admin_run("REVOKE SELECT ON ca FROM alice");

    let baseline = f
        .core
        .recheck_prepared_read_privileges_in_txn(&s, &txn, &prepared, &parsed)
        .expect_err("a point-less recheck sees the revoke");
    assert_eq!(baseline.wire_code(), "42501");
    for (what, r) in [
        (
            "recheck",
            f.core
                .recheck_prepared_read_privileges_in_txn_at(&s, &txn, &prepared, &parsed, &point)
                .err(),
        ),
        (
            "bind",
            f.core
                .bind_refreshed_in_txn_at(&s, &txn, &prepared, &[], &point)
                .err(),
        ),
    ] {
        let e = r.unwrap_or_else(|| panic!("{what} must see the revoke"));
        assert_eq!(e.wire_code(), "42501", "{what}");
    }
}
