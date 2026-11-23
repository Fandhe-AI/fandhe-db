//! 持ち越したカーソルの再検査（[`super`]）の単体テスト（Issue #3573・ADR `sql-cursor-with-hold.md` D4）。
//! 確定状態ごとの結果（REVOKE の確定後は `42501`、定義を狭める置換と付与が同じ commit で確定した後は `55000`）と、
//! 全段が入口で開いた 1 つの読み取り源だけを読むこと（古い読み取り源は新しい確定状態を見ない）を固定する。

use super::*;
use crate::catalog::privilege::{upsert_acl_in_txn, PrivilegeObject, PRIV_SELECT};
use crate::catalog::{ColumnDef, ColumnType, TableSchema, ViewCheckOption, ViewDef};
use crate::storage::change_log::CaptureWriteTxn;

const TENANT: &str = "t1";
const ROLE: u64 = 7;
const GRANTOR: u64 = 1;

struct Fixture {
    storage: Storage,
    path: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn fixture(tag: &str) -> Fixture {
    let path = std::env::temp_dir().join(format!(
        "cursor-recheck-{tag}-{}-{:?}.redb",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let storage = Storage::open(&path).expect("open storage");
    for name in ["t", "t2"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
            ))
            .expect("create table");
    }
    storage
        .create_view("v", "t", "SELECT * FROM t")
        .expect("create view");
    Fixture { storage, path }
}

fn grant(storage: &Storage, tenant: &str, relation: &str, privileges: u16) {
    let txn = storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        tenant,
        &PrivilegeObject::Table(relation.to_string()),
        ROLE,
        GRANTOR,
        privileges,
        0,
    )
    .expect("upsert acl");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn view_bytes(body: &str) -> Vec<u8> {
    crate::catalog::encode_view_def(&ViewDef {
        base_relation: "t".to_string(),
        body_sql: body.to_string(),
        column_aliases: Vec::new(),
        check_option: ViewCheckOption::None,
    })
    .expect("encode view")
}

/// `v` の定義を `body` に置き換える（write txn に積むだけで commit しない）。
fn put_view(txn: &redb::WriteTransaction, body: &str) {
    let mut views = txn
        .open_table_logged(crate::catalog::VIEWS_TABLE)
        .expect("open views");
    views
        .insert("v", view_bytes(body).as_slice())
        .expect("put view");
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(ROLE, ROLE);
    s
}

fn begin_read(storage: &Storage) -> redb::ReadTransaction {
    use redb::ReadableDatabase;
    storage.db().begin_read().expect("begin read")
}

fn capture_on<R: ReadSource>(src: &R, root: &str, session: &SessionState) -> HeldCursorPremise {
    capture_premise_in_txn(
        src,
        TENANT,
        session,
        vec![root.to_string()],
        Want::all(root, PRIV_SELECT),
        Vec::new(),
        vec![root.to_string()],
    )
    .expect("capture")
}

fn code(r: Result<(), HeldCursorInvalidated>) -> &'static str {
    match r {
        Ok(()) => "ok",
        Err(e) => {
            assert!(e.closes_cursor());
            let err = e.into_error();
            match err.wire_code() {
                "42501" => "42501",
                "55000" => "55000",
                other => panic!("unexpected code {other}"),
            }
        }
    }
}

/// S0（宣言）・S1（REVOKE の確定）・S2（定義を狭める置換と GRANT を同じ commit で確定）の結果が固定され、
/// 古い読み取り源は新しい確定状態を段ごとに読み分けない。
#[test]
fn outcomes_are_fixed_per_committed_state_and_snapshot_is_stable() {
    let f = fixture("states");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let rt0 = begin_read(&f.storage);
    let premise = capture_on(&rt0, "v", &s);
    assert_eq!(code(recheck_in_txn(&rt0, &premise, &s)), "ok");

    // S1: REVOKE の確定。
    grant(&f.storage, TENANT, "v", 0);
    let rt1 = begin_read(&f.storage);
    assert_eq!(code(recheck_in_txn(&rt1, &premise, &s)), "42501");
    // 古い読み取り源は変わらない。
    assert_eq!(code(recheck_in_txn(&rt0, &premise, &s)), "ok");

    // S2: 定義を狭める置換と GRANT を 1 つの commit で確定。
    let txn = f.storage.begin_write_txn().expect("begin write");
    put_view(&txn, "SELECT * FROM t WHERE embedding IS NOT NULL");
    upsert_acl_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Table("v".to_string()),
        ROLE,
        GRANTOR,
        PRIV_SELECT,
        0,
    )
    .expect("grant");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let rt2 = begin_read(&f.storage);
    assert_eq!(code(recheck_in_txn(&rt2, &premise, &s)), "55000");
    // rt1 を開いたまま S2 が確定した後も `42501` のまま。どれかの段が最新の確定状態を読むと、定義は S1（一致）、
    // ACL は S2（付与あり）の組になって `ok` に化ける。
    assert_eq!(code(recheck_in_txn(&rt1, &premise, &s)), "42501");

    // 入口は確定済みの最新を 1 つの読み取りで見る。
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "55000"
    );
}

#[test]
fn entry_reports_revoke_before_replace() {
    let f = fixture("entry");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "ok"
    );
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "42501"
    );
}

/// 呼び出し元の Tx が未 commit の変更を持つときは、その見え方でも判定し、両方が通るときだけ通す。
#[test]
fn caller_txn_uncommitted_view_must_also_pass() {
    let f = fixture("own");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);

    // 確定済みは変わらず、呼び出し元の Tx だけがビューを狭める（未 commit）。
    let w = f.storage.begin_write_txn().expect("begin write");
    assert_eq!(
        code(recheck_at_operation(&f.storage, Some(&w), &premise, &s)),
        "ok"
    );
    put_view(&w, "SELECT * FROM t WHERE embedding IS NOT NULL");
    assert_eq!(
        code(recheck_at_operation(&f.storage, Some(&w), &premise, &s)),
        "55000"
    );
    // 確定済みの見え方だけなら通る（未 commit の変更は確定済み側に影響しない）。
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "ok"
    );
    drop(w);

    // 確定済み側が失敗し、writer 側が通る場合も失敗する（確定済み側の誤りを返す）。
    grant(&f.storage, TENANT, "v", 0);
    let w = f.storage.begin_write_txn().expect("begin write");
    assert_eq!(
        code(recheck_at_operation(&f.storage, Some(&w), &premise, &s)),
        "42501"
    );
}

/// 参照先が消えたときは、ACL を引かずに `55000`（`42P01`・`42501` にならない）。
#[test]
fn dropped_relation_is_premise_changed_before_privilege() {
    let f = fixture("drop");
    let s = session();
    // 付与は無い（宣言時に通らない）が、不在の判定が先なので `42501` にならないことも確かめるため、先に付与して宣言する。
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "t2", &s);
    f.storage.drop_table("t2").expect("drop");
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "55000"
    );
}

/// 他テナントの付与・取り消しは結果を変えない。
#[test]
fn other_tenant_changes_do_not_affect_outcome() {
    let f = fixture("tenant");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    // 他テナントの付与・取り消しがあっても自テナントの結果は変わらない。
    grant(&f.storage, "other", "v", PRIV_SELECT);
    grant(&f.storage, "other", "v", 0);
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "ok"
    );
    // 自テナントの取り消しの後は、他テナントの付与があっても通らない。
    grant(&f.storage, TENANT, "v", 0);
    grant(&f.storage, "other", "v", PRIV_SELECT);
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "42501"
    );
}

/// 基底表に行セキュリティを有効にすると可視性の指紋が変わる。
#[test]
fn visibility_change_is_premise_changed() {
    let f = fixture("rls");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    f.storage
        .alter_table_row_security(
            TENANT,
            "t",
            crate::catalog::row_security::RowSecurityAction::Enable,
        )
        .expect("enable rls");
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "55000"
    );
}

/// `SET ROLE` 中は、切替先ロールへ引き続き切り替えられることも再検査する。メンバーシップが無ければ `42501`。
#[test]
fn switched_role_without_membership_is_privilege_lost() {
    let f = fixture("setrole");
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let mut s = SessionState::default();
    s.bind_role_ids(ROLE, 99);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s)),
        "42501"
    );
}

/// 失敗は常にカーソルを閉じ、文言は固定でカーソル名・relation 名を含まない。
#[test]
fn invalidated_errors_are_fixed_and_close_the_cursor() {
    for v in [
        HeldCursorInvalidated::PrivilegeLost,
        HeldCursorInvalidated::PremiseChanged,
    ] {
        assert!(v.closes_cursor());
    }
    let e = HeldCursorInvalidated::PremiseChanged.into_error();
    assert_eq!(e.wire_code(), "55000");
    assert_eq!(e.client_message(), "cursor is no longer valid");
    let e = HeldCursorInvalidated::PrivilegeLost.into_error();
    assert_eq!(e.wire_code(), "42501");
    assert_eq!(e.client_message(), "permission denied for relation");
    // 後退走査の拒否（カーソルを残す）とは文言で区別する。
    assert_ne!(
        SqlSurfaceError::CursorCanOnlyScanForward.client_message(),
        SqlSurfaceError::CursorNoLongerValid.client_message()
    );
}
