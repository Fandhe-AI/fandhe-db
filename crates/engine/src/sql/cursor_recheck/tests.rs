//! 持ち越したカーソルの再検査（[`super`]）の単体テスト（Issue #3573・ADR `sql-cursor-with-hold.md` D4）。
//! 確定状態ごとの結果（REVOKE の確定後は `42501`、定義を狭める置換と付与が同じ commit で確定した後は `55000`）と、
//! 全段が入口で開いた 1 つの読み取り源だけを読むこと（古い読み取り源は新しい確定状態を見ない）を固定する。

use super::*;
use crate::catalog::privilege::{upsert_acl_in_txn, PrivilegeObject, PRIV_SELECT};
use crate::catalog::{ColumnDef, ColumnType, TableSchema, ViewCheckOption, ViewDef};
use crate::sql::lexer::Token;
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
    for (id, name) in [(ROLE, "r_bound"), (99, "r_from")] {
        put_role(&storage, id, name);
    }
    Fixture { storage, path }
}

/// 固定 ID のロール行を直接書く（束縛済みロールの実在検査のため。ID 払い出しを経ない）。
fn put_role(storage: &Storage, id: u64, name: &str) {
    use crate::catalog::role::{encode_role_def, RoleAttributes, RoleDef, ROLES_TABLE};
    let def = RoleDef {
        id,
        name: name.to_string(),
        attributes: RoleAttributes::default(),
        connection_limit: -1,
        valid_until: None,
        scram_verifier: Vec::new(),
        legacy_phc: Vec::new(),
    };
    let blob = encode_role_def(&def).expect("encode role");
    let txn = storage.begin_write_txn().expect("begin write");
    {
        let mut t = txn.open_table_logged(ROLES_TABLE).expect("open roles");
        t.insert((TENANT, name), blob.as_slice()).expect("put role");
    }
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn grant(storage: &Storage, tenant: &str, relation: &str, privileges: u16) {
    grant_in(storage, tenant, ROLE, relation, privileges);
}

/// 付与先 ID（`PUBLIC_GRANTEE_ID` を含む）を指定して ACL を書く。
fn grant_to(storage: &Storage, grantee: u64, relation: &str, privileges: u16) {
    grant_in(storage, TENANT, grantee, relation, privileges);
}

fn grant_in(storage: &Storage, tenant: &str, grantee: u64, relation: &str, privileges: u16) {
    let txn = storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        tenant,
        &PrivilegeObject::Table(relation.to_string()),
        grantee,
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

/// 宣言・操作の両方で使う行可視性のコンテキスト（テナント `TENANT`、既定の許可可視性）。
fn test_ctx() -> crate::policy::PolicyContext {
    crate::policy::PolicyContext::new(TENANT).expect("ctx")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.bind_role_ids(ROLE, ROLE);
    s
}

/// 権限ゲートの宣言用の唯一の入口（`require_read_privileges_declared_in_txn`）に、トークン列と解析が確認した名前を渡して記録を
/// 受け取る（本番の宣言と同じ入口。名前解決・SCHEMA の `USAGE`・`SELECT` を同じ読み取り源で行う）。ゲートが拒否すれば panic する。
fn gate_record<'s, R: ReadSource>(
    src: &'s R,
    session: &SessionState,
    tokens: &[Token],
    parsed: &[String],
) -> GateRecord<'s, R> {
    gate_record_in(src, session, tokens, parsed).expect("the gate accepts")
}

/// [`gate_record`] の、読み取り源を呼び出し元が渡す版（拒否も返す）。
fn gate_record_in<'s, R: ReadSource>(
    src: &'s R,
    session: &SessionState,
    tokens: &[Token],
    parsed: &[String],
) -> Result<GateRecord<'s, R>, SqlSurfaceError> {
    use crate::sql::privilege_gate::read::{
        require_read_privileges_declared_in_txn, ReadRequirement,
    };
    require_read_privileges_declared_in_txn(
        src,
        TENANT,
        session,
        tokens,
        ReadRequirement::Select,
        parsed,
    )
}

fn begin_read(storage: &Storage) -> redb::ReadTransaction {
    use redb::ReadableDatabase;
    storage.db().begin_read().expect("begin read")
}

fn capture_on<R: ReadSource>(src: &R, root: &str, session: &SessionState) -> HeldCursorPremise {
    capture_premise_in_txn(
        &test_ctx(),
        session,
        vec![root.to_string()],
        GateRecord::from_parts(
            src,
            Want::all(root, PRIV_SELECT),
            Vec::new(),
            vec![root.to_string()],
        ),
    )
    .expect("capture")
}

fn code(r: Result<(), HeldCursorInvalidated>) -> &'static str {
    match r {
        Ok(()) => "ok",
        Err(e) => {
            let closes = e.closes_cursor();
            let err = e.into_error();
            // `34000`（ロールの不一致）だけがカーソルを残し、他はすべて閉じる。
            assert_eq!(closes, err.wire_code() != "34000");
            match err.wire_code() {
                "42501" => "42501",
                "55000" => "55000",
                "34000" => "34000",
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
    assert_eq!(code(recheck_in_txn(&rt0, &premise, &s, &test_ctx())), "ok");

    // S1: REVOKE の確定。
    grant(&f.storage, TENANT, "v", 0);
    let rt1 = begin_read(&f.storage);
    assert_eq!(
        code(recheck_in_txn(&rt1, &premise, &s, &test_ctx())),
        "42501"
    );
    // 古い読み取り源は変わらない。
    assert_eq!(code(recheck_in_txn(&rt0, &premise, &s, &test_ctx())), "ok");

    // S2: 定義を狭める置換と GRANT を 1 つの commit で確定。
    let txn = f.storage.begin_write_txn().expect("begin write");
    put_view(&txn, "SELECT * FROM t WHERE 1 = 0");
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
    assert_eq!(
        code(recheck_in_txn(&rt2, &premise, &s, &test_ctx())),
        "55000"
    );
    // rt1 を開いたまま S2 が確定した後も `42501` のまま。どれかの段が最新の確定状態を読むと、定義は S1（一致）、
    // ACL は S2（付与あり）の組になって `ok` に化ける。
    assert_eq!(
        code(recheck_in_txn(&rt1, &premise, &s, &test_ctx())),
        "42501"
    );

    // 入口は確定済みの最新を 1 つの読み取りで見る。
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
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
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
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
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    put_view(&w, "SELECT * FROM t WHERE 1 = 0");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
    // 確定済みの見え方だけなら通る（未 commit の変更は確定済み側に影響しない）。
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    drop(w);

    // 確定済み側が失敗し、writer 側が通る場合も失敗する（確定済み側の誤りを返す）。REVOKE を確定させた後に writer を開き、
    // writer の中だけで SELECT を再付与する（writer 単独の再検査は成功する状態）。
    grant(&f.storage, TENANT, "v", 0);
    let w = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &w,
        TENANT,
        &PrivilegeObject::Table("v".to_string()),
        ROLE,
        GRANTOR,
        PRIV_SELECT,
        0,
    )
    .expect("regrant in writer");
    // writer 単独では成功し、確定済み側を飛ばすと失敗が見逃される構成であることを確かめる。
    assert_eq!(
        code(recheck_in_txn::<redb::WriteTransaction>(
            &w,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 確定済み側が権限失効でも、呼び出し元の Tx だけが参照ビューの定義を変えているなら `55000` を優先する（ADR D4 の判定順）。
#[test]
fn caller_txn_definition_change_wins_over_committed_privilege_loss() {
    let f = fixture("own_def_first");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    grant(&f.storage, TENANT, "v", 0);
    let w = f.storage.begin_write_txn().expect("begin write");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
    put_view(&w, "SELECT * FROM t WHERE 1 = 0");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 到達した実表の定義（列の追加など格納バイト列）が変わると、ACL・RLS が同じでも `55000`。
#[test]
fn table_definition_change_is_premise_changed() {
    let f = fixture("tabledef");
    let s = session();
    grant(&f.storage, TENANT, "t", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "t", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .alter_table_add_column("t", ColumnDef::new("extra", ColumnType::Text, true))
        .expect("alter table");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// SCHEMA の USAGE が取り消されると、relation の ACL が残っていても `42501`。
#[test]
fn schema_usage_revoke_is_privilege_lost() {
    let f = fixture("schemausage");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let set_usage = |bits: u16| {
        let txn = f.storage.begin_write_txn().expect("begin write");
        upsert_acl_in_txn(
            &txn,
            TENANT,
            &PrivilegeObject::Schema(sid),
            ROLE,
            GRANTOR,
            bits,
            0,
        )
        .expect("schema acl");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    };
    set_usage(crate::catalog::privilege::PRIV_USAGE);
    let premise = capture_on(&begin_read(&f.storage), &key, &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    set_usage(0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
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
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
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
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    // 自テナントの取り消しの後は、他テナントの付与があっても通らない。
    grant(&f.storage, TENANT, "v", 0);
    grant(&f.storage, "other", "v", PRIV_SELECT);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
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
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 行セキュリティが無効な表でも、宣言時と再検査時の `row_security` の差は指紋の不一致になる（fail-closed）。
#[test]
fn row_security_toggle_is_premise_changed() {
    let f = fixture("rs-toggle");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let mut off = session();
    off.set_row_security(false);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &off,
            &test_ctx()
        )),
        "55000"
    );
}

/// 切替元ロール（セッション側 99）の `SET` 資格で切替先 `ROLE`（現在ロール側）へ切り替えている間だけ通る。
/// `bind_role_ids` の引数順は (current, session)。資格だけを取り消すと `42501`（`ROLE` の `SELECT` 付与は残る）。
#[test]
fn switched_role_requires_set_membership_until_revoked() {
    let f = fixture("setrole");
    const FROM: u64 = 99;
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let mut s = SessionState::default();
    s.bind_role_ids(ROLE, FROM);
    let set_membership = |on: bool| {
        let txn = f.storage.begin_write_txn().expect("begin write");
        if on {
            crate::catalog::role::put_membership_in_txn(
                &txn,
                TENANT,
                FROM,
                ROLE,
                crate::catalog::role::MembershipOptions {
                    set: true,
                    ..Default::default()
                },
            )
            .expect("put membership");
        } else {
            crate::catalog::role::remove_membership_in_txn(&txn, TENANT, FROM, ROLE)
                .expect("remove membership");
        }
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    };
    set_membership(true);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    set_membership(false);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 再検査の呼び出し先（定義・ロール・SCHEMA・権限・可視性）には名前付きの取り消しの確認点が無い（#4402 の調査）。
/// 確認点が足されたらこの固定が落ちる。名前なしの確認点は記録に出ないため、呼び出しグラフの調査結果は ADR に書く。
#[test]
fn recheck_passes_no_named_interrupt_site() {
    let f = fixture("sites");
    const FROM: u64 = 99;
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let mut s = SessionState::default();
    s.bind_role_ids(ROLE, FROM);
    let txn = f.storage.begin_write_txn().expect("begin write");
    crate::catalog::role::put_membership_in_txn(
        &txn,
        TENANT,
        FROM,
        ROLE,
        crate::catalog::role::MembershipOptions {
            set: true,
            ..Default::default()
        },
    )
    .expect("put membership");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let _ = crate::interrupt::take_site_log();
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    let sites: Vec<&str> = crate::interrupt::take_site_log()
        .into_iter()
        .map(|r| r.0)
        .collect();
    assert_eq!(sites, Vec::<&str>::new());
}

/// `FORCE` の切替は、判定の結果（ここでは `Skip` のまま）が同じでも指紋の不一致になる。
#[test]
fn force_toggle_is_premise_changed() {
    let f = fixture("force");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    f.storage
        .alter_table_row_security(
            TENANT,
            "t",
            crate::catalog::row_security::RowSecurityAction::Force,
        )
        .expect("force rls");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 所有者の変更は、旧所有者に明示 `SELECT` が残って ACL が通っても `55000`。
#[test]
fn owner_change_is_premise_changed() {
    let f = fixture("owner");
    let s = session();
    grant(&f.storage, TENANT, "t", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "t", &s);
    let txn = f.storage.begin_write_txn().expect("begin write");
    crate::catalog::privilege::owner::set_owner_unchecked_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Table("t".to_string()),
        ROLE,
    )
    .expect("set owner");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 記録全体の概算保持量が取れ、トークン列・要求が増えると大きくなる。
#[test]
fn retained_bytes_counts_whole_record() {
    let f = fixture("bytes");
    let s = session();
    grant(&f.storage, TENANT, "t", PRIV_SELECT);
    let rt = begin_read(&f.storage);
    let small = capture_on(&rt, "t", &s);
    let big = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["t".to_string()],
        GateRecord::from_parts(
            &rt,
            Want::all("t", PRIV_SELECT),
            (0..1000).map(|_| Token::Ident("x".repeat(100))).collect(),
            vec!["t".to_string()],
        ),
    )
    .expect("capture");
    assert!(small.retained_bytes() > 0);
    assert!(big.retained_bytes() >= small.retained_bytes() + 100_000);
}

/// 余剰容量を持つ入力（`Vec`・`String`）は確保容量で課金される（長さだけで数えると実保持量が予算を超えうる）。
#[test]
fn retained_bytes_charges_spare_capacity() {
    let f = fixture("bytes-cap");
    let s = session();
    grant(&f.storage, TENANT, "t", PRIV_SELECT);
    let rt = begin_read(&f.storage);
    let build = |spare: usize| {
        let mut tok = String::with_capacity(10 + spare);
        tok.push_str("0123456789");
        let mut tokens = Vec::with_capacity(1 + spare);
        tokens.push(Token::Ident(tok));
        capture_premise_in_txn(
            &test_ctx(),
            &s,
            vec!["t".to_string()],
            GateRecord::from_parts(
                &rt,
                Want::all("t", PRIV_SELECT),
                tokens,
                vec!["t".to_string()],
            ),
        )
        .expect("capture")
    };
    let tight = build(0);
    let loose = build(50_000);
    assert!(
        loose.retained_bytes()
            >= tight.retained_bytes() + 50_000 + 50_000 * std::mem::size_of::<Token>()
    );
}

/// `ALL` ポリシーの `WITH CHECK` だけが変わっても読み取りの可視性は変わらないので、カーソルは閉じない。
#[test]
fn all_policy_with_check_change_keeps_cursor() {
    use crate::catalog::policy::{PolicyCommand, PolicyDef, PolicyExprs, PolicyRole};
    let f = fixture("policy-check");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    f.storage
        .alter_table_row_security(
            TENANT,
            "t",
            crate::catalog::row_security::RowSecurityAction::Enable,
        )
        .expect("enable rls");
    let def = PolicyDef {
        id: 0,
        name: "p".to_string(),
        permissive: true,
        command: PolicyCommand::All,
        roles: vec![PolicyRole::Public],
        using_sql: None,
        check_sql: None,
        referenced_columns: Vec::new(),
        arith: crate::sql::udf_call::ExprArith::Float,
    };
    f.storage
        .create_policy::<CatalogError, _>(TENANT, "t", &def, |_| {
            Ok(PolicyExprs {
                using_sql: Some("true".to_string()),
                check_sql: Some("true".to_string()),
                referenced_columns: Vec::new(),
            })
        })
        .expect("create policy");
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    f.storage
        .alter_policy::<CatalogError, _>(TENANT, "t", "p", |_, cur| {
            let mut next = cur.clone();
            next.check_sql = Some("false".to_string());
            Ok(next)
        })
        .expect("alter policy");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 実表の定義（格納バイト列）は閉包が 1 度だけ読んで指紋へ載せ、記録の保持量に含まれる（定義の複製と予算は #3574 の閉包の責務）。
#[test]
fn table_definition_is_carried_by_the_fingerprint() {
    let f = fixture("defbudget");
    let premise = capture_on(&begin_read(&f.storage), "t", &session());
    let entry = premise
        .fingerprint
        .iter()
        .find(|e| e.name == "t")
        .expect("t is in the fingerprint");
    assert!(!entry.table_definition.is_empty());
    assert!(premise.retained_bytes() >= entry.table_definition.len());
}

/// 閉じる失敗（`42501`・`55000`）の文言は固定でカーソル名・relation 名を含まない。ロール・コンテキストの不一致（`34000`）は残す。
#[test]
fn invalidated_errors_are_fixed_and_close_the_cursor() {
    for v in [
        HeldCursorInvalidated::PrivilegeLost,
        HeldCursorInvalidated::PremiseChanged,
    ] {
        assert!(v.closes_cursor());
    }
    assert!(!HeldCursorInvalidated::RoleMismatch.closes_cursor());
    let e = HeldCursorInvalidated::RoleMismatch.into_error();
    assert_eq!(e.wire_code(), "34000");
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

/// 束縛済みのログインロールが `DROP ROLE` 相当で消えると、PUBLIC の付与だけで宣言したカーソルでも `42501` で閉じる。
#[test]
fn dropped_bound_role_is_privilege_lost() {
    let f = fixture("droprole");
    let s = session();
    grant_to(
        &f.storage,
        crate::catalog::privilege::PUBLIC_GRANTEE_ID,
        "v",
        PRIV_SELECT,
    );
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    let txn = f.storage.begin_write_txn().expect("begin write");
    crate::catalog::role::remove_role_in_txn(&txn, TENANT, "r_bound").expect("remove role");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 行セキュリティが有効なまま、`SELECT` ポリシーの `USING` だけが変わると可視性の指紋が変わり `55000` で閉じる。
#[test]
fn select_policy_using_change_is_premise_changed() {
    use crate::catalog::policy::{PolicyCommand, PolicyDef, PolicyExprs, PolicyRole};
    let f = fixture("policy-using");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    f.storage
        .alter_table_row_security(
            TENANT,
            "t",
            crate::catalog::row_security::RowSecurityAction::Enable,
        )
        .expect("enable rls");
    let def = PolicyDef {
        id: 0,
        name: "p".to_string(),
        permissive: true,
        command: PolicyCommand::Select,
        roles: vec![PolicyRole::Public],
        using_sql: None,
        check_sql: None,
        referenced_columns: Vec::new(),
        arith: crate::sql::udf_call::ExprArith::Float,
    };
    f.storage
        .create_policy::<CatalogError, _>(TENANT, "t", &def, |_| {
            Ok(PolicyExprs {
                using_sql: Some("true".to_string()),
                check_sql: None,
                referenced_columns: Vec::new(),
            })
        })
        .expect("create policy");
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .alter_policy::<CatalogError, _>(TENANT, "t", "p", |_, cur| {
            let mut next = cur.clone();
            next.using_sql = Some("false".to_string());
            Ok(next)
        })
        .expect("alter policy");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 計上バイト数は修飾子・列名・`QuotedNull` の内容を含む。
#[test]
fn token_bytes_counts_owned_strings() {
    let base = std::mem::size_of::<Token>();
    assert_eq!(token_bytes(&Token::QuotedNull("abc".into())), base + 3);
    assert_eq!(
        token_bytes(&Token::QualifiedStar {
            qualifier: "ab".into()
        }),
        base + 2
    );
    assert_eq!(
        token_bytes(&Token::QualifiedIdent {
            qualifier: "ab".into(),
            name: "cde".into()
        }),
        base + 5
    );
}

/// matview の `REFRESH`（`populated` の書き戻し）と `WITH NO DATA` への戻しは行の状態の変化で、定義の変化ではない。
/// 持ち越しカーソルを閉じない（#3600 の定義の指紋と同じ扱い）。
#[test]
fn matview_refresh_keeps_cursor() {
    let f = fixture("mv-refresh");
    let s = session();
    let def = crate::catalog::materialized::MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["t".to_string()],
        body_sql: "SELECT embedding FROM t".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        populated: false,
    };
    f.storage.create_materialized_view(&def).expect("mv");
    grant(&f.storage, TENANT, "mv", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "mv", &s);
    f.storage
        .replace_materialized_view_entities("mv", &[], 10)
        .expect("refresh");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .clear_materialized_view_entities("mv")
        .expect("clear");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 起点は呼び出し元が渡した名前と、権限の要求・解析が解決した名前の和になる。要求にだけ現れる relation（ここでは `t2`）の
/// 定義変更も閉包に入っており、持ち越しカーソルを閉じる。
#[test]
fn wants_and_parsed_relations_join_the_roots() {
    let f = fixture("roots-union");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let wants = [Want::all("v", PRIV_SELECT), Want::all("t2", PRIV_SELECT)].concat();
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            wants,
            Vec::new(),
            vec!["v".to_string(), "t2".to_string()],
        ),
    )
    .expect("capture");
    assert!(premise.roots.iter().any(|r| r == "t2"));
    assert!(premise.fingerprint.iter().any(|e| e.name == "t2"));
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .alter_table_add_column("t2", ColumnDef::new("extra", ColumnType::Text, true))
        .expect("alter t2");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 行の書き込み（INSERT・UPDATE・DELETE・TRUNCATE）はカタログの定義・権限・可視性を変えないので、閉じない。
#[test]
fn row_writes_keep_cursor() {
    use crate::catalog::DropBehavior;
    use crate::sql::using_operation_id::OperationId;
    use crate::storage::{RowInput, Visibility};
    let f = fixture("row-writes");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let ok = |label: &str| {
        assert_eq!(
            code(recheck_at_operation(
                &f.storage,
                None,
                &premise,
                &s,
                &test_ctx()
            )),
            "ok",
            "{label}"
        );
    };
    let ctx = crate::policy::PolicyContext::new(TENANT).expect("ctx");
    let row = RowInput {
        tenant_id: TENANT,
        visibility: Visibility::Private,
        embedding: &[1.0, 0.0],
        metadata: &[],
    };
    f.storage
        .insert_rows_into_table("t", &[(1, row)])
        .expect("insert");
    ok("insert");
    let row = RowInput {
        tenant_id: TENANT,
        visibility: Visibility::Private,
        embedding: &[0.0, 1.0],
        metadata: &[],
    };
    let op = OperationId::parse("op-upd").expect("op");
    crate::tenant::update_row(&f.storage, "t", &ctx, 1, &row, &op).expect("update");
    ok("update");
    let op = OperationId::parse("op-del").expect("op");
    crate::tenant::delete_row(&f.storage, "t", &ctx, 1, &op).expect("delete");
    ok("delete");
    let op = OperationId::parse("op-trunc").expect("op");
    let ledger = crate::recovery::required_op_id::LedgerMode::Ledgered
        .resolve(Some(&op))
        .expect("ledger");
    crate::tenant::truncate_tables_unchecked(
        crate::tenant::WriteTarget::Autocommit(&f.storage),
        &["t".to_string()],
        DropBehavior::Restrict,
        false,
        &ctx,
        ledger,
        None,
        None,
    )
    .expect("truncate");
    ok("truncate");
}

/// データを持つ matview の `REFRESH` も、定義の変化ではないので閉じない（`populated` と実体は照合に入らない）。
#[test]
fn matview_refresh_with_rows_keeps_cursor() {
    use crate::row_codec::Value;
    let f = fixture("mv-refresh-rows");
    let s = session();
    let def = crate::catalog::materialized::MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["t".to_string()],
        body_sql: "SELECT embedding FROM t".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        populated: false,
    };
    f.storage.create_materialized_view(&def).expect("mv");
    grant(&f.storage, TENANT, "mv", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "mv", &s);
    let ctx = crate::policy::PolicyContext::new(TENANT).expect("ctx");
    f.storage
        .replace_materialized_view_entities(
            "mv",
            &[(ctx, vec![vec![Value::Vector(vec![1.0, 0.0])]])],
            10,
        )
        .expect("refresh with rows");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 入れ子のビュー（ビュー→ビュー）の内側の定義を置換すると、外側のビューを起点にしたカーソルが閉じる。
#[test]
fn nested_view_replacement_is_premise_changed() {
    let f = fixture("nested-view");
    let s = session();
    f.storage
        .create_view("v2", "v", "SELECT * FROM v")
        .expect("outer view");
    grant(&f.storage, TENANT, "v2", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v2", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .create_or_replace_view_checked(
            "v",
            "t",
            "SELECT * FROM t WHERE 1 = 0",
            &[],
            Some(&ViewDef {
                base_relation: "t".to_string(),
                body_sql: "SELECT * FROM t".to_string(),
                column_aliases: Vec::new(),
                check_option: ViewCheckOption::None,
            }),
            None,
            false,
            ViewCheckOption::None,
            Default::default(),
        )
        .expect("replace inner view");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// `mv` を基底に持つビュー `vm` を、ビュー表へ直接書く（`create_view` は基底に実表だけを受けるため。SQL 表層の
/// `CREATE VIEW ... FROM mv` が作る形と同じ格納）。
fn put_view_over_mv(storage: &Storage) {
    let bytes = crate::catalog::encode_view_def(&ViewDef {
        base_relation: "mv".to_string(),
        body_sql: "SELECT * FROM mv".to_string(),
        column_aliases: Vec::new(),
        check_option: ViewCheckOption::None,
    })
    .expect("encode view");
    let txn = storage.begin_write_txn().expect("begin write");
    {
        let mut views = txn
            .open_table_logged(crate::catalog::VIEWS_TABLE)
            .expect("open views");
        views.insert("vm", bytes.as_slice()).expect("put view");
    }
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

/// ビュー→matview の入れ子: 外側のビューを起点にしたカーソルは、matview を作り直す（定義を変える）と閉じる。
#[test]
fn view_over_materialized_view_redefinition_is_premise_changed() {
    let f = fixture("view-over-mv");
    let s = session();
    let mv = |body: &str| crate::catalog::materialized::MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["t".to_string()],
        body_sql: body.to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        populated: false,
    };
    f.storage
        .create_materialized_view(&mv("SELECT embedding FROM t"))
        .expect("mv");
    put_view_over_mv(&f.storage);
    grant(&f.storage, TENANT, "vm", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "vm", &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    // 依存ビューがあるので、いったんビューを外してから matview を別の定義で作り直し、同じ名前・同じ形のビューを張り直す。
    f.storage.drop_view("vm").expect("drop view");
    f.storage.drop_materialized_view("mv").expect("drop mv");
    f.storage
        .create_materialized_view(&mv("SELECT embedding FROM t WHERE 1 = 0"))
        .expect("recreate mv");
    put_view_over_mv(&f.storage);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// SCHEMA 配下の起点の実表の定義変更でも閉じる（USAGE は付与済み）。
#[test]
fn schema_rooted_table_definition_change_is_premise_changed() {
    let f = fixture("schema-root-def");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let txn = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Schema(sid),
        ROLE,
        GRANTOR,
        crate::catalog::privilege::PRIV_USAGE,
        0,
    )
    .expect("schema acl");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let premise = capture_on(&begin_read(&f.storage), &key, &s);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    f.storage
        .alter_table_add_column(&key, ColumnDef::new("extra", ColumnType::Text, true))
        .expect("alter table in schema");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 段の順序: 確定済み側に可視性の差（RLS の有効化）があり、呼び出し元の Tx 側に権限失効があるとき、権限（`42501`）が
/// 可視性（`55000`）より先に返る。
#[test]
fn caller_txn_privilege_loss_wins_over_committed_visibility_change() {
    let f = fixture("own-priv-first");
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
    let w = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &w,
        TENANT,
        &PrivilegeObject::Table("v".to_string()),
        ROLE,
        GRANTOR,
        0,
        0,
    )
    .expect("revoke in writer");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// トークン走査由来で解析が実在を確認しておらず、カタログにも無い名前候補（構文語・別名の誤分類）が要求に混じっても、
/// 宣言は失敗しない（権限ゲートと同じく読み飛ばし、起点にも加えない）。実在する要求側の名前は起点に入る。
#[test]
fn unresolved_token_candidates_do_not_fail_the_declaration() {
    let f = fixture("unresolved-candidate");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let wants = [
        Want::all("v", PRIV_SELECT),
        Want::all("not_a_relation", PRIV_SELECT),
    ]
    .concat();
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            wants,
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("declaration must pass");
    assert!(!premise.roots.iter().any(|r| r == "not_a_relation"));
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 同じ名前・同じ定義で作り直した relation は、定義の版が進むので食い違う（定義のバイト列は一致する）。
#[test]
fn recreated_relation_with_same_definition_is_premise_changed() {
    let f = fixture("recreate-same-def");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    f.storage.drop_view("v").expect("drop view");
    f.storage
        .create_view("v", "t", "SELECT * FROM t")
        .expect("recreate view with the same definition");
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// 権限の要求にだけ現れ、カタログに実在する名前（`parsed_relations` には無い）も起点に加わり、その定義変更で閉じる。
#[test]
fn existing_want_only_candidate_joins_the_roots() {
    let f = fixture("want-only-root");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let wants = [Want::all("v", PRIV_SELECT), Want::all("t2", PRIV_SELECT)].concat();
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            wants,
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("capture");
    assert!(premise.roots.iter().any(|r| r == "t2"));
    f.storage
        .alter_table_add_column("t2", ColumnDef::new("extra", ColumnType::Text, true))
        .expect("alter t2");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "55000"
    );
}

/// SCHEMA の USAGE は呼び出し元が渡した起点だけで要求する。解析・要求が運んできた名前（ビューの展開先など）が USAGE の
/// 無い SCHEMA に属していても、宣言は通り、最初の再検査も `ok` になる。
#[test]
fn schema_usage_is_not_required_for_names_outside_the_gate_record() {
    let f = fixture("usage-roots-only");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("capture");
    assert!(premise.schema_ids.is_empty());
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 宣言時と異なるロールの操作は、定義・権限の状態によらず `34000`（カーソルを残す）。権限が失われた状態でも `42501`・`55000` に
/// ならない（他のロールのカーソルの状態を応答差で漏らさない）。
#[test]
fn role_mismatch_is_34000_and_keeps_cursor() {
    let f = fixture("role-mismatch");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let mut other = SessionState::default();
    other.bind_role_ids(99, 99);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &other,
            &test_ctx()
        )),
        "34000"
    );
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &other,
            &test_ctx()
        )),
        "34000"
    );
    // 宣言したロール自身は権限の取り消しで閉じる。
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 宣言時の読み取り源に無かった名前候補は、起点だけでなく保持する要求からも除く。後から同名の表が作られ、権限が無くても閉じない。
#[test]
fn absent_candidate_is_dropped_from_wants() {
    let f = fixture("absent-want");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let wants = [
        Want::all("v", PRIV_SELECT),
        Want::all("late_table", PRIV_SELECT),
    ]
    .concat();
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            wants,
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("capture");
    assert!(premise.wants.iter().all(|w| w.relation != "late_table"));
    f.storage
        .create_table(&TableSchema::new(
            "late_table",
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create unrelated table with the same name");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    // 実在する要求（`v`）は引き続き再検査され、取り消しで `42501` になる。
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 件数の上限は重複を除いた名前の数に適用する。重複を含んで入力が上限を超えても、異なる名前が少なければ通り、
/// 異なる名前が上限を超えれば拒否する（`54000`）。
#[test]
fn name_limit_applies_to_distinct_names() {
    use crate::catalog::privilege::MAX_IDENTITY_RELATIONS;
    let f = fixture("distinct-limit");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let dup = |n: usize| vec!["v".to_string(); n];
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            Vec::new(),
            dup(MAX_IDENTITY_RELATIONS + 100),
        ),
    )
    .expect("duplicates are not counted twice");
    assert_eq!(premise.roots, vec!["v".to_string()]);
    // 入力の長さが上限の 2 倍を超えても、異なる名前が少なければ通る（同じ表を何度も参照する正当な文を拒否しない）。
    capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            Vec::new(),
            dup(MAX_IDENTITY_RELATIONS * 2 + 1),
        ),
    )
    .expect("long input with few distinct names");
    // 異なる名前が上限を超えれば拒否する（`54000`）。
    let many: Vec<String> = (0..=MAX_IDENTITY_RELATIONS)
        .map(|i| format!("x{i}"))
        .collect();
    let err = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            many.iter()
                .flat_map(|n| Want::all(n, PRIV_SELECT))
                .chain(Want::all("v", PRIV_SELECT))
                .collect(),
            Vec::new(),
            many.clone(),
        ),
    )
    .expect_err("too many distinct names");
    assert_eq!(err.wire_code(), "54000");
}

/// ロールの不一致の各形: 現在ロールだけが違う（`SET ROLE` 後）、宣言時に `SET ROLE` 中で `RESET ROLE` 後の操作、
/// 呼び出し元の Tx がある経路。どれも `34000`（カーソルを残す）。
#[test]
fn role_mismatch_covers_set_role_reset_role_and_caller_txn() {
    let f = fixture("role-mismatch-forms");
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    // 宣言時: ログインロール 99、現在ロール ROLE（SET ROLE 中）。
    let mut declared = SessionState::default();
    declared.bind_role_ids(ROLE, 99);
    let premise = capture_on(&begin_read(&f.storage), "v", &declared);
    // 同じログインロールのまま現在ロールだけが違う。
    let mut other_current = SessionState::default();
    other_current.bind_role_ids(55, 99);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &other_current,
            &test_ctx()
        )),
        "34000"
    );
    // RESET ROLE 後（現在ロール = ログインロール）。
    let mut reset = SessionState::default();
    reset.bind_role_ids(99, 99);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &reset,
            &test_ctx()
        )),
        "34000"
    );
    // 呼び出し元の Tx がある経路でも、読み取り源を引く前に `34000`。
    let w = f.storage.begin_write_txn().expect("begin write");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &reset,
            &test_ctx()
        )),
        "34000"
    );
    // 宣言時と同じロールの組なら、ロールの照合は通る。
    assert!(check_caller(&premise, &declared, &test_ctx()).is_ok());
}

/// 宣言時と異なる行可視性のコンテキスト（別テナント・許可可視性が狭まったもの）は、読み取り Tx を開く前に `34000` で拒否する
/// （カーソルを残し、行は返さない）。宣言時の `premise.tenant` だけでカタログを照会して通る経路は無い。
#[test]
fn different_policy_context_is_rejected_before_reading() {
    use crate::storage::Visibility;
    let f = fixture("ctx-mismatch");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    // 宣言時: Public と Private を許可。
    let wide = crate::policy::PolicyContext::with_visibilities(
        TENANT,
        [Visibility::Public, Visibility::Private],
    )
    .expect("wide ctx");
    let premise = capture_premise_in_txn(
        &wide,
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("capture");
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s, &wide)),
        "ok"
    );
    // Public のみへ狭まった。
    let narrow = crate::policy::PolicyContext::with_visibilities(TENANT, [Visibility::Public])
        .expect("narrow ctx");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage, None, &premise, &s, &narrow
        )),
        "34000"
    );
    // 別テナント。
    let other = crate::policy::PolicyContext::with_visibilities(
        "t-other",
        [Visibility::Public, Visibility::Private],
    )
    .expect("other tenant ctx");
    assert_eq!(
        code(recheck_at_operation(&f.storage, None, &premise, &s, &other)),
        "34000"
    );
    // 呼び出し元の Tx がある経路でも同じ。
    let w = f.storage.begin_write_txn().expect("begin write");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            Some(&w),
            &premise,
            &s,
            &narrow
        )),
        "34000"
    );
}

/// 実表を参照する束縛済みロールでは、起点の名前に対する権限の要求が欠けた記録を宣言時に拒否する（`REVOKE` 後も空の要求で
/// 再検査が通る経路を作らない）。要求のある記録は受理し、`REVOKE` で `42501` になる。
#[test]
fn declaration_without_requirement_for_a_root_is_rejected() {
    let f = fixture("missing-wants");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let err = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Vec::new(),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect_err("empty requirements must be rejected");
    assert_eq!(err.wire_code(), "XX000");
    // 別の名前の要求だけでも、起点 `v` の要求が無ければ、同じ理由（要求の欠落）で拒否する。
    let err = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("t2", PRIV_SELECT),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect_err("requirement for another name only");
    assert!(format!("{err:?}").contains("lacks a privilege requirement"));
    // 要求のある記録は受理され、取り消しで閉じる。
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// ゲートの評価点が返す記録は、ゲートが評価した要求そのもの（解析が確認した名前の `SELECT` 要求）を持つ。
#[test]
fn gate_record_carries_the_gate_requirements() {
    let f = fixture("gate-record");
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let rt = begin_read(&f.storage);
    let rec = gate_record(&rt, &session(), &[], &["v".to_string()]);
    assert_eq!(rec.wanted_relations().collect::<Vec<_>>(), vec!["v"]);
    assert!(rec.has_select_requirement("v"));
}

/// `parsed_relations`（解析が実在を確認した名前）にだけ現れ、要求が無い名前は、起点でなくても拒否する。要求があれば受理する。
#[test]
fn parsed_relation_without_requirement_is_rejected() {
    let f = fixture("parsed-missing-want");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let parsed = vec!["v".to_string(), "t2".to_string()];
    let err = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            Vec::new(),
            parsed.clone(),
        ),
    )
    .expect_err("parsed relation without requirement");
    assert!(format!("{err:?}").contains("lacks a privilege requirement"));
    capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            [Want::all("v", PRIV_SELECT), Want::all("t2", PRIV_SELECT)].concat(),
            Vec::new(),
            parsed,
        ),
    )
    .expect("with requirements");
}

/// 実トークン（SCHEMA 修飾の内部キー `#<id>.t` と CTE を含む文）から権限ゲートと同じ関数で作った記録が、宣言で受理され、
/// SCHEMA の USAGE の再検査の対象はトークン由来の名前から導かれる。CTE 名は要求に入らない。
#[test]
fn recorded_requirements_from_real_tokens_are_accepted() {
    let f = fixture("real-tokens");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let txn = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Schema(sid),
        ROLE,
        GRANTOR,
        crate::catalog::privilege::PRIV_USAGE,
        0,
    )
    .expect("schema acl");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    // 名前解決後のトークン列（SCHEMA 修飾は内部キーへ解決済み）。
    let mut tokens = crate::sql::lexer::tokenize("WITH c AS (SELECT * FROM st) SELECT * FROM c")
        .expect("tokenize");
    // 名前解決器が行う、SCHEMA 修飾名の内部キーへの置き換え。
    for t in &mut tokens {
        if matches!(t, Token::Ident(n) if n == "st") {
            *t = Token::Ident(key.clone());
        }
    }
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &tokens, std::slice::from_ref(&key));
    assert!(record.wanted_relations().all(|n| n != "c"));
    let premise = capture_premise_in_txn(&test_ctx(), &s, Vec::new(), record)
        .expect("declaration from real tokens");
    assert_eq!(premise.schema_ids, vec![sid]);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 未束縛・所有者相当のセッション（権限ゲートが ACL を引かない主体）は、空の記録でも宣言でき、操作も通る。操作時に ACL を
/// 引く主体へ変わっていれば `34000`（宣言時の前提と違うため）。
#[test]
fn declaration_by_principal_without_acl_lookup_is_accepted_and_bound_to_it() {
    let f = fixture("no-acl-principal");
    let unbound = SessionState::default();
    let premise = capture_premise_in_txn(
        &test_ctx(),
        &unbound,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Vec::new(),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("unbound session with an empty record");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &unbound,
            &test_ctx()
        )),
        "ok"
    );
    // 所有者相当（初期ロールの全権限）も同じ。
    let mut owner = SessionState::default();
    owner.bind_role_ids(ROLE, ROLE);
    owner.grant_bootstrap_all_privileges();
    let premise_owner = capture_premise_in_txn(
        &test_ctx(),
        &owner,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Vec::new(),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("owner-equivalent session with an empty record");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise_owner,
            &owner,
            &test_ctx()
        )),
        "ok"
    );
    // ACL を引く主体（所有者相当が外れた `SET ROLE` 後）で、要求の無い記録を再検査へ通さない。
    let mut bound = SessionState::default();
    bound.bind_role_ids(ROLE, ROLE);
    let premise_unbound_roles = capture_premise_in_txn(
        &test_ctx(),
        &unbound,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Vec::new(),
            Vec::new(),
            vec!["v".to_string()],
        ),
    )
    .expect("capture");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise_unbound_roles,
            &bound,
            &test_ctx()
        )),
        "34000"
    );
}

/// ロールの照合は読み取り Tx の開設より前（別ロールの操作は、読み取りの失敗でも `34000`。開設を呼ばない）。一致するロールで
/// 開設に失敗すれば `55000`（変化なしに倒さない）。
#[test]
fn caller_check_runs_before_opening_the_read_source() {
    let f = fixture("before-open");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let opened = std::cell::Cell::new(false);
    let mut other = SessionState::default();
    other.bind_role_ids(55, 55);
    let r = recheck_at_operation_with::<redb::ReadTransaction, redb::WriteTransaction>(
        || {
            opened.set(true);
            Err(())
        },
        None,
        &premise,
        &other,
        &test_ctx(),
    );
    assert_eq!(code(r), "34000");
    assert!(!opened.get(), "the read source must not be opened");
    let r = recheck_at_operation_with::<redb::ReadTransaction, redb::WriteTransaction>(
        || Err(()),
        None,
        &premise,
        &s,
        &test_ctx(),
    );
    assert_eq!(code(r), "55000");
}

/// 作成できるビューの形（`IS DISTINCT FROM`）の本文由来の名前候補が、`Missing` として宣言を誤拒否しない。
/// 作成の成功を必須にする（失敗したまま通らない）。CTE・表関数・`EXTRACT` の本文は `create_view` の形の制約で作成できず、閉包の依存先の
/// 取得側（#3593 が構造検証つきの抽出に置き換え済み）の対象で、別名の後ろの句は下の `view_alias_followed_by_clause_…` が SQL の
/// `CREATE VIEW` で作った本文で固定する。
#[test]
fn view_body_candidates_do_not_reject_the_declaration() {
    let f = fixture("view-body-candidates");
    let s = session();
    let bodies = [("vd", "SELECT * FROM t WHERE 1 IS DISTINCT FROM 2")];
    for (name, body) in bodies {
        f.storage
            .create_view(name, "t", body)
            .unwrap_or_else(|e| panic!("view {name} must be creatable: {e:?}"));
        grant(&f.storage, TENANT, name, PRIV_SELECT);
        let r = capture_premise_in_txn(
            &test_ctx(),
            &s,
            vec![name.to_string()],
            GateRecord::from_parts(
                &begin_read(&f.storage),
                Want::all(name, PRIV_SELECT),
                Vec::new(),
                vec![name.to_string()],
            ),
        );
        assert!(r.is_ok(), "declaration rejected for {name}: {r:?}");
    }
}

/// 表 `t`・`t2`（どちらも `embedding`・`k` 列）を持つ `EngineCore` と、終了時に消す一時ファイル。SQL の `CREATE VIEW` で
/// 実際に作成できる本文を使うテストの土台。
fn core_with_tables(tag: &str) -> (crate::core::EngineCore, RemoveOnDrop) {
    let path = std::env::temp_dir().join(format!(
        "cursor-recheck-{tag}-{}-{:?}.redb",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_file(&path);
    let cleanup = RemoveOnDrop(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    for name in ["t", "t2"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("k", ColumnType::Text, true),
                ],
            ))
            .expect("create table");
    }
    let core =
        crate::core::EngineCore::from_storage(storage, Box::new(crate::kernel::CpuScalarProvider));
    (core, cleanup)
}

/// SQL の `CREATE VIEW` を管理者のセッションで実行する（作成の成功を必須にする）。
fn create_view_sql(core: &crate::core::EngineCore, sql: &str) {
    let mut ddl = SessionState::default();
    ddl.allow_ddl();
    core.execute_sql_in_session(&test_ctx(), &mut ddl, sql)
        .unwrap_or_else(|e| panic!("view must be creatable: {} {e}: {sql}", e.wire_code()));
}

/// 名前 `name` のビューを起点にした宣言（`capture_premise_in_txn`）の結果。
fn declare_view(
    core: &crate::core::EngineCore,
    name: &str,
) -> Result<HeldCursorPremise, SqlSurfaceError> {
    let storage = core.storage_for_test();
    grant(storage, TENANT, name, PRIV_SELECT);
    capture_premise_in_txn(
        &test_ctx(),
        &session(),
        vec![name.to_string()],
        GateRecord::from_parts(
            &begin_read(storage),
            Want::all(name, PRIV_SELECT),
            Vec::new(),
            vec![name.to_string()],
        ),
    )
}

/// ビュー本文の別名の後ろの句（`ON`）を、参照先の候補と誤認して宣言を拒否しない（別名 `only` は、字句走査が参照先の導入語
/// として扱う語と同じ綴り）。別名が `only` のビュー `vj` を SQL の `CREATE VIEW` で作成することと、その宣言（前提の取得）が
/// 成功することの両方を必須にする。対照 `vk`（通常の別名）も同じ。
#[test]
fn view_alias_followed_by_clause_does_not_reject_the_declaration() {
    let (core, _cleanup) = core_with_tables("view-alias-clause");
    create_view_sql(
        &core,
        "CREATE VIEW vk AS SELECT d.k AS kk FROM t d JOIN t2 o ON d.k = o.k LIMIT 100",
    );
    create_view_sql(
        &core,
        "CREATE VIEW vj AS SELECT d.k AS kk FROM t d JOIN t2 AS \"only\" ON d.k = d.k LIMIT 100",
    );
    for name in ["vk", "vj"] {
        let r = declare_view(&core, name);
        assert!(r.is_ok(), "declaration rejected for {name}: {r:?}");
    }
}

/// 相関 LATERAL を含むビュー（ビューを根にしても matview の下でも）の `WITH HOLD` の宣言は成功し、宣言後に内側の表の定義を
/// 変えると定義の再検査が失効（`55000`）にする。
#[test]
fn lateral_views_are_declared_and_invalidated_by_inner_table_changes() {
    let (core, _cleanup) = core_with_tables("held-lateral");
    create_view_sql(
        &core,
        "CREATE VIEW vl AS SELECT d.k AS dk, x2.k AS xk FROM t d, LATERAL (SELECT k FROM t2 x WHERE x.k = d.k ORDER BY k LIMIT 2) x2 LIMIT 100",
    );
    create_view_sql(&core, "CREATE MATERIALIZED VIEW ml AS SELECT * FROM vl");
    put_role(core.storage_for_test(), ROLE, "r_bound");
    for table in ["t", "t2"] {
        grant(core.storage_for_test(), TENANT, table, PRIV_SELECT);
    }
    for name in ["vl", "ml"] {
        let premise = declare_view(&core, name).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(
            premise.fingerprint.iter().any(|e| e.name == "t2"),
            "{name}: inner table must be in the fingerprint"
        );
        let storage = core.storage_for_test();
        assert_eq!(
            code(recheck_at_operation(
                storage,
                None,
                &premise,
                &session(),
                &test_ctx()
            )),
            "ok",
            "{name}"
        );
        storage
            .alter_table_add_column(
                "t2",
                ColumnDef::new(format!("extra_{name}"), ColumnType::Text, true),
            )
            .expect("alter t2");
        assert_eq!(
            code(recheck_at_operation(
                storage,
                None,
                &premise,
                &session(),
                &test_ctx()
            )),
            "55000",
            "{name}"
        );
    }
}

/// 集計 `FILTER` 内の受理されない副問い合わせ（作成はできるが実行時に `42601` で失敗する形）を持つビューの `WITH HOLD` の
/// 宣言は、固定の `0A000` で拒否される（成功しうる宣言を拒否しない。docs/design/sql-cursor-with-hold.md D4）。
// intentional: docs/design/sql-cursor-with-hold.md
#[test]
fn unsupported_filter_views_are_rejected_at_declaration_with_0a000() {
    let (core, _cleanup) = core_with_tables("held-0a000");
    create_view_sql(
        &core,
        "CREATE VIEW vf AS SELECT count(*) FILTER (WHERE k IN (SELECT k FROM (SELECT k FROM t2) d)) AS c FROM t",
    );
    let err = declare_view(&core, "vf").expect_err("must be rejected");
    assert_eq!(err.wire_code(), "0A000", "{err:?}");
}

/// テスト終了時に一時ファイルを消す。
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 解決済みトークン列にだけ現れ、`roots`・`parsed_relations` に無い参照先（ここでは `t2`）も、ゲートの記録に要求として入り、
/// 宣言の起点（定義の指紋）と ACL の再検査の両方に入る。その `SELECT` の取り消しで、再検査は `42501` になる。
#[test]
fn token_only_reference_is_gated_recorded_and_closed_on_revoke() {
    let f = fixture("token-only-ref");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let tokens = crate::sql::lexer::tokenize("SELECT * FROM v, t2").expect("tokenize");
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &tokens, &["v".to_string()]);
    assert!(record.has_select_requirement("t2"));
    let premise =
        capture_premise_in_txn(&test_ctx(), &s, vec!["v".to_string()], record).expect("capture");
    assert!(premise.roots.iter().any(|r| r == "t2"));
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    grant(&f.storage, TENANT, "t2", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// ゲートの評価とは別に組み立てた記録（トークン列には `t2` があるが、要求は `v` だけ）は、`t2` の `SELECT` の取り消しを
/// 再検査で見逃す。宣言時に、トークン列にだけ現れる参照先の要求の欠落として拒否側に倒す。
#[test]
fn record_missing_a_token_only_reference_is_rejected_at_declaration() {
    let f = fixture("token-only-missing");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    grant(&f.storage, TENANT, "t2", PRIV_SELECT);
    let tokens = crate::sql::lexer::tokenize("SELECT * FROM v, t2").expect("tokenize");
    let err = capture_premise_in_txn(
        &test_ctx(),
        &s,
        vec!["v".to_string()],
        GateRecord::from_parts(
            &begin_read(&f.storage),
            Want::all("v", PRIV_SELECT),
            tokens,
            vec!["v".to_string()],
        ),
    )
    .expect_err("a token-only reference without a requirement must be rejected");
    assert!(format!("{err:?}").contains("lacks a privilege requirement"));
}

/// 検査項目 SCHEMA の `USAGE`: 解析が直接解決した名前（`parsed_relations`）にだけ現れる SCHEMA 内の表（`roots`・トークン列には無い）も、
/// ゲートの記録の `schema_ids` に入り、`USAGE` の取り消しで再検査が `42501` になる（呼び出し元が同じ名前を `roots` に渡す契約に頼らない）。
#[test]
fn parsed_only_schema_reference_is_usage_checked_from_the_record() {
    let f = fixture("parsed-only-usage");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let set_usage = |bits: u16| {
        let txn = f.storage.begin_write_txn().expect("begin write");
        upsert_acl_in_txn(
            &txn,
            TENANT,
            &PrivilegeObject::Schema(sid),
            ROLE,
            GRANTOR,
            bits,
            0,
        )
        .expect("schema acl");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    };
    set_usage(crate::catalog::privilege::PRIV_USAGE);
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &[], std::slice::from_ref(&key));
    assert_eq!(record.schema_ids(), &[sid]);
    let premise = capture_premise_in_txn(&test_ctx(), &s, Vec::new(), record).expect("capture");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    set_usage(0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 検査項目 relation の `SELECT`（解析が確認した名前）: 記録の `wants` から、`SELECT` の取り消しで再検査が `42501` になる。
#[test]
fn parsed_relation_select_revoke_closes_via_the_record() {
    let f = fixture("parsed-select-revoke");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &[], &["v".to_string()]);
    let premise = capture_premise_in_txn(&test_ctx(), &s, Vec::new(), record).expect("capture");
    grant(&f.storage, TENANT, "v", 0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 読み取り源の一致: ゲートは呼び出し元の Tx の読み取り源で評価する。未 commit の `REVOKE` を持つ Tx では、確定済みに付与が
/// 残っていても、ゲートが拒否する（確定済み側の付与で記録が作られない）。
#[test]
fn the_gate_evaluates_on_the_callers_read_source() {
    let f = fixture("gate-caller-source");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let w = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &w,
        TENANT,
        &PrivilegeObject::Table("v".to_string()),
        ROLE,
        GRANTOR,
        0,
        0,
    )
    .expect("uncommitted revoke");
    let err = gate_record_in::<redb::WriteTransaction>(&w, &s, &[], &["v".to_string()])
        .expect_err("rejected");
    assert_eq!(err.wire_code(), "42501");
    // 確定済みの読み取り源なら、付与が残っているので通る。
    assert!(gate_record_in(&begin_read(&f.storage), &s, &[], &["v".to_string()]).is_ok());
}

/// 検査項目 SCHEMA の `USAGE`（表の位置ではない修飾）: `SELECT sc.f(1) FROM t` の `sc` は関数名の位置の修飾で、表の名前からは導けない。
/// 解決器が `USAGE` を確かめた SCHEMA（`ResolvedTokens`）が記録の `schema_ids` に入り、`USAGE` の取り消しで再検査が `42501` になる。
#[test]
fn non_relation_position_schema_qualifier_is_usage_checked_from_the_resolver_set() {
    let f = fixture("fn-position-schema");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    grant(&f.storage, TENANT, "t", PRIV_SELECT);
    let set_usage = |bits: u16| {
        let txn = f.storage.begin_write_txn().expect("begin write");
        upsert_acl_in_txn(
            &txn,
            TENANT,
            &PrivilegeObject::Schema(sid),
            ROLE,
            GRANTOR,
            bits,
            0,
        )
        .expect("schema acl");
        crate::recovery::commit_boundary::commit(txn).expect("commit");
    };
    set_usage(crate::catalog::privilege::PRIV_USAGE);
    let tokens = crate::sql::lexer::tokenize("SELECT sc.f(1) FROM t").expect("tokenize");
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &tokens, &["t".to_string()]);
    // 名前（表の位置）からは導けない SCHEMA が、記録に入っている。
    assert_eq!(record.schema_ids(), &[sid]);
    let premise =
        capture_premise_in_txn(&test_ctx(), &s, vec!["t".to_string()], record).expect("capture");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
    set_usage(0);
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "42501"
    );
}

/// 名前の重複除去と件数の上限（`MAX_READ_RELATION_REFS`）は、既存のゲート・宣言用の記録つきの入口・再検査で同じ判定になる。
/// 上限ちょうどは通り、上限 + 1 は `54000` で拒否される。
#[test]
fn relation_name_limit_is_the_same_at_declaration_and_recheck() {
    use crate::sql::privilege_gate::read::{
        recheck_recorded_in_txn, require_read_privileges_resolved, ParsedScope, ReadRequirement,
        MAX_READ_RELATION_REFS,
    };
    use crate::sql::privilege_gate::Principal;
    let f = fixture("name-limit");
    let s = session();
    for n in [MAX_READ_RELATION_REFS, MAX_READ_RELATION_REFS + 1] {
        // 重複を含む入力（同じ名前を 2 回）でも、異なる名前の数だけが数えられる。
        let names: Vec<String> = (0..n).map(|i| format!("x{i}")).collect();
        let sql = format!("SELECT * FROM {}, x0", names.join(", "));
        let tokens = crate::sql::lexer::tokenize(&sql).expect("tokenize");
        let scope = ParsedScope {
            acl_src: crate::sql::privilege_gate::read::AclSource::Latest,
            parsed_relations: &[],
            expanded: &[],
        };
        let existing = require_read_privileges_resolved(
            &f.storage,
            TENANT,
            &s,
            &tokens,
            ReadRequirement::Select,
            scope,
        );
        let rt_decl = begin_read(&f.storage);
        let declared = gate_record_in(&rt_decl, &s, &tokens, &[]);
        let wants: Vec<Want> = names
            .iter()
            .flat_map(|n| Want::all(n, PRIV_SELECT))
            .collect();
        let rechecked = recheck_recorded_in_txn(
            &Principal::from_session(&s),
            &begin_read(&f.storage),
            TENANT,
            &wants,
            &[],
            &[],
        );
        let code_of = |r: Result<(), SqlSurfaceError>| match r {
            Ok(()) => "ok".to_string(),
            Err(e) => e.wire_code().to_string(),
        };
        let expected = if n > MAX_READ_RELATION_REFS {
            "54000"
        } else {
            "ok"
        };
        assert_eq!(code_of(existing), expected, "existing gate, n={n}");
        assert_eq!(
            code_of(declared.map(|_| ())),
            expected,
            "declaration gate, n={n}"
        );
        assert_eq!(code_of(rechecked), expected, "recheck, n={n}");
    }
}

/// 宣言そのものの拒否: 解析済みの relation が属する SCHEMA について、`SELECT` はあるが `USAGE` が無いとき、宣言（ゲートの記録つき入口）が
/// `42501` で拒否される（記録を返さない）。`USAGE` を与えれば通り、宣言の直後（カタログを変えない）の再検査は `42501` にならず通る。
#[test]
fn declaration_is_rejected_without_schema_usage_and_passes_immediately_with_it() {
    let f = fixture("declare-no-usage");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let key = format!("#{sid}.st");
    f.storage
        .create_table(&TableSchema::new(
            &key,
            vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
        ))
        .expect("create table in schema");
    grant(&f.storage, TENANT, &key, PRIV_SELECT);
    let parsed = [key.clone()];
    let err = gate_record_in(&begin_read(&f.storage), &s, &[], &parsed)
        .expect_err("SELECT without USAGE must be rejected at declaration");
    assert_eq!(err.wire_code(), "42501");
    // USAGE を与える。宣言は通り、カタログを変えずに最初の再検査（FETCH）も通る。
    let txn = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Schema(sid),
        ROLE,
        GRANTOR,
        crate::catalog::privilege::PRIV_USAGE,
        0,
    )
    .expect("schema acl");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let rt = begin_read(&f.storage);
    let record = gate_record(&rt, &s, &[], &parsed);
    assert_eq!(record.schema_ids(), &[sid]);
    let premise = capture_premise_in_txn(&test_ctx(), &s, Vec::new(), record).expect("capture");
    assert_eq!(
        code(recheck_at_operation(
            &f.storage,
            None,
            &premise,
            &s,
            &test_ctx()
        )),
        "ok"
    );
}

/// 名前解決が `src` を読む: Tx 内で作った未 commit の SCHEMA は、その Tx の読み取り源では解決でき（`USAGE` は所有者の暗黙の
/// 権限）、確定済みの読み取り源では解決できない（`3F000`）。解決器が `src` とは別にカタログを読めば、この差は出ない。
#[test]
fn name_resolution_reads_the_callers_source() {
    use crate::sql::relation_name::ResolvedTokens;
    let f = fixture("resolve-src");
    let s = session();
    let w = f.storage.begin_write_txn().expect("begin write");
    let sid = crate::catalog::namespace::create_schema_in_txn(
        &w,
        TENANT,
        "scx",
        crate::catalog::namespace::MAX_SCHEMAS_PER_TENANT,
        Some(ROLE),
    )
    .expect("uncommitted schema");
    let tokens = crate::sql::lexer::tokenize("SELECT * FROM scx.t").expect("tokenize");
    let in_tx = ResolvedTokens::resolve_in_txn::<redb::WriteTransaction>(&w, TENANT, &s, &tokens)
        .expect("resolves on the caller's source");
    assert_eq!(in_tx.verified_schemas(), &[sid]);
    assert!(in_tx
        .tokens()
        .iter()
        .any(|t| matches!(t, Token::Ident(n) if n == &format!("#{sid}.t"))));
    // 確定済みの読み取り源には、未 commit の SCHEMA は無い。
    let err = ResolvedTokens::resolve_in_txn(&begin_read(&f.storage), TENANT, &s, &tokens)
        .expect_err("not visible on the committed source");
    assert_eq!(err.wire_code(), "3F000");
}

/// 記録する SCHEMA の数の上限（`MAX_IDENTITY_RELATIONS`）は、`USAGE` の検査より前に確かめる。表の位置ではない修飾（関数名の位置）の
/// SCHEMA を上限ちょうど（1024）まで集められ、上限 + 1 は `54000` で拒否される（上限 + 1 番目の SCHEMA は `USAGE` が無いが、
/// `42501` ではなく `54000` が先に返る）。解決器の集合と名前から導いた集合の和にも同じ上限が掛かる。
#[test]
fn recorded_schema_count_limit_is_checked_before_usage_at_the_boundary() {
    use crate::catalog::namespace::{create_schema_in_txn, MAX_SCHEMAS_PER_TENANT};
    use crate::catalog::privilege::MAX_IDENTITY_RELATIONS;
    use crate::sql::relation_name::ResolvedTokens;
    let f = fixture("schema-limit");
    let s = session();
    let w = f.storage.begin_write_txn().expect("begin write");
    // 先頭 MAX 個はセッションのロールが所有者（暗黙の `USAGE`）。最後の 1 個は別のロールの所有で、`USAGE` が無い。
    let mut ids = Vec::new();
    for i in 0..=MAX_IDENTITY_RELATIONS {
        let owner = if i < MAX_IDENTITY_RELATIONS { ROLE } else { 99 };
        ids.push(
            create_schema_in_txn(
                &w,
                TENANT,
                &format!("s{i}"),
                MAX_SCHEMAS_PER_TENANT,
                Some(owner),
            )
            .expect("create schema"),
        );
    }
    let sql = |n: usize| {
        let calls: Vec<String> = (0..n).map(|i| format!("s{i}.f(1)")).collect();
        format!("SELECT {} FROM t", calls.join(", "))
    };
    let at_limit = crate::sql::lexer::tokenize(&sql(MAX_IDENTITY_RELATIONS)).expect("tokenize");
    let ok = ResolvedTokens::resolve_in_txn::<redb::WriteTransaction>(&w, TENANT, &s, &at_limit)
        .expect("exactly at the limit");
    assert_eq!(ok.verified_schemas().len(), MAX_IDENTITY_RELATIONS);
    let over = crate::sql::lexer::tokenize(&sql(MAX_IDENTITY_RELATIONS + 1)).expect("tokenize");
    let err = ResolvedTokens::resolve_in_txn::<redb::WriteTransaction>(&w, TENANT, &s, &over)
        .expect_err("limit + 1");
    assert_eq!(
        err.wire_code(),
        "54000",
        "the limit is checked before USAGE"
    );
    // 解決器の集合（上限ちょうど）と、解析済みの名前から導いた別の SCHEMA の和が上限を超えると、ゲートの入口が `54000`。
    let extra = format!("#{}.t", ids[MAX_IDENTITY_RELATIONS]);
    let err = gate_record_in::<redb::WriteTransaction>(&w, &s, &at_limit, &[extra])
        .expect_err("union over the limit");
    assert_eq!(err.wire_code(), "54000");
}

/// 二重の名前解決: 呼び出し側が既に解決した（`search_path` の展開で `#<id>.<name>` の内部キーにした）トークン列に、宣言用の入口が
/// もう一度解決を掛けても、トークン列は変わらず、解決器は呼ばれない（解決は `QualifiedIdent` の位置だけに働き、内部キーの
/// `Ident` は対象外。`relation_name::rewrite_relation_names_full` の `QualifiedIdent` が無ければ早期に戻る分岐）。
#[test]
fn resolving_already_resolved_tokens_is_a_no_op() {
    use crate::sql::relation_name::ResolvedTokens;
    let f = fixture("double-resolve");
    let s = session();
    f.storage
        .create_schema(TENANT, "sc", false)
        .expect("create schema");
    let sid = f
        .storage
        .schema_id(TENANT, "sc")
        .expect("lookup")
        .expect("some");
    let txn = f.storage.begin_write_txn().expect("begin write");
    upsert_acl_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Schema(sid),
        ROLE,
        GRANTOR,
        crate::catalog::privilege::PRIV_USAGE,
        0,
    )
    .expect("schema acl");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    let rt = begin_read(&f.storage);
    let tokens = crate::sql::lexer::tokenize("SELECT * FROM sc.t").expect("tokenize");
    let first = ResolvedTokens::resolve_in_txn(&rt, TENANT, &s, &tokens).expect("first");
    assert_eq!(first.verified_schemas(), &[sid]);
    let second = ResolvedTokens::resolve_in_txn(&rt, TENANT, &s, first.tokens()).expect("second");
    assert_eq!(
        format!("{:?}", second.tokens()),
        format!("{:?}", first.tokens())
    );
    assert!(second.verified_schemas().is_empty());
}

/// 宣言用の解決は、解決器が返したエラーを 1 件も捨てない。`rewrite_relation_names_full` は、修飾列（存在しない SCHEMA の
/// 関数位置の修飾 `nosuch.lower(k)`）が残る文では 42501 以外の保留したエラーを捨てて `Ok` を返すが、宣言用の解決は最初の
/// 解決器のエラーを必ず返す（fail-closed）。
#[test]
fn declaration_resolution_never_drops_resolver_errors_with_residual_column_qualifier() {
    use crate::catalog::namespace::{create_schema_in_txn, MAX_SCHEMAS_PER_TENANT};
    use crate::catalog::privilege::MAX_IDENTITY_RELATIONS;
    use crate::sql::relation_name::ResolvedTokens;
    let f = fixture("resolver-errors");
    let s = session();
    let w = f.storage.begin_write_txn().expect("begin write");
    // s0.. は所有者がセッションのロール（暗黙の `USAGE`）。`nu` は所有者が別のロール（`USAGE` が無い）。
    for i in 0..=MAX_IDENTITY_RELATIONS {
        create_schema_in_txn(
            &w,
            TENANT,
            &format!("s{i}"),
            MAX_SCHEMAS_PER_TENANT,
            Some(ROLE),
        )
        .expect("create schema");
    }
    create_schema_in_txn(&w, TENANT, "nu", MAX_SCHEMAS_PER_TENANT, Some(99)).expect("nu");
    let resolve = |sql: &str| {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        ResolvedTokens::resolve_in_txn::<redb::WriteTransaction>(&w, TENANT, &s, &tokens)
    };
    let calls = |n: usize| -> String {
        (0..n)
            .map(|i| format!("s{i}.f(1)"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // 修飾列（存在しない SCHEMA の関数位置の修飾）が残る文でも、SCHEMA の数の上限は `54000`。
    let err = resolve(&format!(
        "SELECT nosuch.lower(k), {} FROM t",
        calls(MAX_IDENTITY_RELATIONS + 1)
    ))
    .expect_err("limit + 1 must not be swallowed");
    assert_eq!(err.wire_code(), "54000");
    // 上限ちょうどは通る（修飾列が残っていても）。
    let ok = resolve(&format!(
        "SELECT nosuch.lower(k), {} FROM t",
        calls(MAX_IDENTITY_RELATIONS)
    ))
    .expect("exactly at the limit");
    assert_eq!(ok.verified_schemas().len(), MAX_IDENTITY_RELATIONS);
    // 上限内の後ろの方の SCHEMA に `USAGE` が無ければ `42501`。
    let err = resolve(&format!(
        "SELECT nosuch.lower(k), {}, nu.f(1) FROM t",
        calls(10)
    ))
    .expect_err("late schema without USAGE");
    assert_eq!(err.wire_code(), "42501");
}

/// カタログの参照の失敗（壊れた SCHEMA の行）も、修飾列が残る文で捨てず、拒否側に倒れる。
#[test]
fn declaration_resolution_fails_closed_on_catalog_lookup_failure() {
    use crate::sql::relation_name::ResolvedTokens;
    let f = fixture("resolver-corrupt");
    let s = session();
    let w = f.storage.begin_write_txn().expect("begin write");
    {
        let mut t = w
            .open_table_logged(crate::catalog::namespace::SCHEMAS_TABLE)
            .expect("open schemas");
        t.insert((TENANT, "bad"), &[1u8, 2][..])
            .expect("corrupt row");
    }
    let tokens =
        crate::sql::lexer::tokenize("SELECT nosuch.lower(k), bad.f(1) FROM t").expect("tokenize");
    let r = ResolvedTokens::resolve_in_txn::<redb::WriteTransaction>(&w, TENANT, &s, &tokens);
    assert!(r.is_err(), "a failed catalog lookup must be rejected");
}

// --- 宣言時の記録と課金（#4401。ADR D4・D5）-----------------------------------

fn empty_result() -> crate::sql::exec::QueryResult {
    crate::sql::exec::QueryResult {
        columns: vec![],
        rows: vec![],
    }
}

#[test]
fn rows_budget_after_premise_boundaries() {
    use crate::sql::cursor::rows_budget_after_premise as f;
    assert_eq!(f(100, 30).expect("ok"), 70);
    assert_eq!(f(100, 100).expect("ok"), 0);
    assert_eq!(f(0, 0).expect("ok"), 0);
    assert_eq!(f(usize::MAX, usize::MAX).expect("ok"), 0);
    assert_eq!(f(100, 101).expect_err("over").wire_code(), "54000");
    assert_eq!(f(0, 1).expect_err("over").wire_code(), "54000");
}

#[test]
fn premise_bytes_are_charged_moved_and_released_with_the_cursor() {
    use crate::sql::cursor::CursorRegistry;
    let (core, _cleanup) = core_with_tables("premise-charge");
    let storage = core.storage_for_test();
    let premise = capture_on(&begin_read(storage), "t", &SessionState::default());
    let p = premise.retained_bytes();
    assert!(p > 0);
    let charge = p + std::mem::size_of::<usize>();
    let base = crate::sql::cursor::estimate_result_bytes(&empty_result());

    let mut reg = CursorRegistry::new();
    reg.declare_with_hold(
        "h".into(),
        empty_result(),
        crate::sql::cursor::CursorScroll::NoScroll,
        true,
        1,
        None,
        Some(premise),
    )
    .expect("declare");
    assert_eq!(reg.charged_bytes(), base + charge);
    assert_eq!(
        reg.remaining_bytes(None),
        crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION - (base + charge)
    );

    // 移しても課金は変わらない（再課金しない）。
    let mut held = CursorRegistry::new();
    reg.move_held_into(&mut held);
    assert_eq!(reg.charged_bytes(), 0);
    assert_eq!(held.charged_bytes(), base + charge);
    // 合算: 相手側の保持量として残容量・登録時の判定に含まれる。
    assert_eq!(
        CursorRegistry::new().remaining_bytes(Some(&held)),
        crate::sql::cursor::MAX_CURSOR_BYTES_PER_SESSION - (base + charge)
    );
    held.close("h").expect("close");
    assert_eq!(held.charged_bytes(), 0);

    // `hold == false` で記録を渡す形は拒否する。
    let premise = capture_on(&begin_read(storage), "t", &SessionState::default());
    let err = CursorRegistry::new()
        .declare_with_hold(
            "x".into(),
            empty_result(),
            crate::sql::cursor::CursorScroll::NoScroll,
            false,
            2,
            None,
            Some(premise),
        )
        .expect_err("premise without hold");
    assert_eq!(err.wire_code(), "XX000");
}

#[test]
fn with_hold_declare_charges_premise_and_commit_does_not_recharge() {
    let (core, _cleanup) = core_with_tables("premise-declare");
    let ctx = test_ctx();
    let mut s = SessionState::default();
    let mut txn = core.new_session_transaction();
    macro_rules! run {
        ($sql:expr) => {
            core.execute_sql_in_txn(&ctx, &mut s, &mut txn, $sql)
                .unwrap_or_else(|e| panic!("{}: {e}", $sql))
        };
    }
    run!("BEGIN");
    run!("DECLARE w CURSOR WITHOUT HOLD FOR SELECT id FROM t LIMIT 10");
    let (without, _) = txn.cursor_charged_bytes_for_test();
    run!("CLOSE w");
    run!("DECLARE h CURSOR WITH HOLD FOR SELECT id FROM t LIMIT 10");
    let (with, held0) = txn.cursor_charged_bytes_for_test();
    assert_eq!(held0, 0);
    assert!(
        with > without,
        "premise bytes must be charged: {with} vs {without}"
    );
    run!("COMMIT");
    let (tx1, held1) = txn.cursor_charged_bytes_for_test();
    assert_eq!((tx1, held1), (0, with));
}

/// 指紋の保持量が上限を超える宣言は `54000` で失敗し、カーソルを作らない（`WITHOUT HOLD` は記録を取らず通る）。
#[test]
fn with_hold_declare_over_fingerprint_limit_is_54000_and_creates_nothing() {
    let (core, _cleanup) = core_with_tables("premise-limit");
    // 1 本の本文は 64 KiB 未満なので、50 KiB のビューを UNION ALL して定義の合計を指紋の上限（256 KiB）超へ積む。
    let lit = "x".repeat(50 * 1024);
    let count = crate::catalog::privilege::MAX_IDENTITY_BYTES / (50 * 1024) + 2;
    for i in 0..count {
        create_view_sql(
            &core,
            &format!("CREATE VIEW vbig{i} AS SELECT k FROM t WHERE k <> '{lit}'"),
        );
    }
    let top = (0..count)
        .map(|i| format!("SELECT k FROM vbig{i}"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let ctx = test_ctx();
    let mut s = SessionState::default();
    let mut txn = core.new_session_transaction();
    let sql = format!("DECLARE h CURSOR WITH HOLD FOR {top}");
    let err = core
        .execute_sql_in_txn(&ctx, &mut s, &mut txn, &sql)
        .expect_err("over the limit");
    assert_eq!(err.wire_code(), "54000", "{err}");
    assert!(
        err.to_string().contains("definitions exceed the limit"),
        "{err}"
    );
    assert_eq!(txn.cursor_charged_bytes_for_test(), (0, 0));
    // 本数も消費していない（同名の再宣言が `22000` にならない）。
    let err = core
        .execute_sql_in_txn(&ctx, &mut s, &mut txn, &sql)
        .expect_err("still over the limit");
    assert_eq!(err.wire_code(), "54000");
    core.execute_sql_in_txn(&ctx, &mut s, &mut txn, "BEGIN")
        .expect("begin");
    core.execute_sql_in_txn(
        &ctx,
        &mut s,
        &mut txn,
        &format!("DECLARE w CURSOR WITHOUT HOLD FOR {top}"),
    )
    .expect("without hold needs no premise");
}

// ---- Issue #4503: 元に戻す変更と所有者の INHERIT ----

fn rls_action(f: &Fixture, action: crate::catalog::row_security::RowSecurityAction) {
    f.storage
        .alter_table_row_security(TENANT, "t", action)
        .expect("alter rls");
}

fn select_policy(
    f: &Fixture,
    name: &str,
    using: &str,
    command: crate::catalog::policy::PolicyCommand,
) {
    use crate::catalog::policy::{PolicyDef, PolicyExprs, PolicyRole};
    let def = PolicyDef {
        id: 0,
        name: name.to_string(),
        permissive: true,
        command,
        roles: vec![PolicyRole::Public],
        using_sql: None,
        check_sql: None,
        referenced_columns: Vec::new(),
        arith: crate::sql::udf_call::ExprArith::Float,
    };
    let using = using.to_string();
    f.storage
        .create_policy::<CatalogError, _>(TENANT, "t", &def, move |_| {
            let insert = command == crate::catalog::policy::PolicyCommand::Insert;
            Ok(PolicyExprs {
                using_sql: (!insert).then(|| using.clone()),
                check_sql: insert.then_some(using),
                referenced_columns: Vec::new(),
            })
        })
        .expect("create policy");
}

fn recheck_code(f: &Fixture, premise: &HeldCursorPremise, s: &SessionState) -> &'static str {
    code(recheck_at_operation(
        &f.storage,
        None,
        premise,
        s,
        &test_ctx(),
    ))
}

#[test]
fn reverted_row_security_state_is_premise_changed() {
    use crate::catalog::row_security::RowSecurityAction as A;
    for (first, second) in [(A::Disable, A::Enable), (A::NoForce, A::Force)] {
        let f = fixture("rev-state");
        let s = session();
        grant(&f.storage, TENANT, "v", PRIV_SELECT);
        rls_action(&f, A::Enable);
        rls_action(&f, A::Force);
        let premise = capture_on(&begin_read(&f.storage), "v", &s);
        assert_eq!(recheck_code(&f, &premise, &s), "ok");
        rls_action(&f, first);
        rls_action(&f, second);
        assert_eq!(recheck_code(&f, &premise, &s), "55000");
    }
}

#[test]
fn reverted_toggle_on_table_declared_without_rls_is_premise_changed() {
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("rev-state-off");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    rls_action(&f, A::Enable);
    rls_action(&f, A::Disable);
    assert_eq!(recheck_code(&f, &premise, &s), "55000");
}

#[test]
fn idempotent_enable_keeps_cursor() {
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("rev-idem");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    rls_action(&f, A::Enable);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    rls_action(&f, A::Enable);
    assert_eq!(recheck_code(&f, &premise, &s), "ok");
}

#[test]
fn recreated_and_reverted_policies_are_premise_changed() {
    use crate::catalog::policy::PolicyCommand;
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("rev-policy");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    rls_action(&f, A::Enable);
    select_policy(&f, "p", "true", PolicyCommand::Select);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    f.storage.drop_policy(TENANT, "t", "p").expect("drop");
    select_policy(&f, "p", "true", PolicyCommand::Select);
    assert_eq!(recheck_code(&f, &premise, &s), "55000");

    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    for using in ["false", "true"] {
        f.storage
            .alter_policy::<CatalogError, _>(TENANT, "t", "p", |_, cur| {
                let mut next = cur.clone();
                next.using_sql = Some(using.to_string());
                Ok(next)
            })
            .expect("alter");
    }
    assert_eq!(recheck_code(&f, &premise, &s), "55000");
}

#[test]
fn write_only_and_renamed_policies_and_skipped_tables_keep_cursor() {
    use crate::catalog::policy::PolicyCommand;
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("rev-keep");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    rls_action(&f, A::Enable);
    select_policy(&f, "p", "true", PolicyCommand::Select);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    select_policy(&f, "w", "true", PolicyCommand::Insert);
    f.storage.drop_policy(TENANT, "t", "w").expect("drop");
    f.storage
        .rename_policy(TENANT, "t", "p", "p2")
        .expect("rename");
    assert_eq!(recheck_code(&f, &premise, &s), "ok");

    // RLS が無効（判定 Skip）の表のポリシー変更では閉じない。
    let g = fixture("rev-skip");
    grant(&g.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&g.storage), "v", &s);
    select_policy(&g, "p", "true", PolicyCommand::Select);
    assert_eq!(recheck_code(&g, &premise, &s), "ok");
}

#[test]
fn other_tenant_changes_do_not_close_the_cursor() {
    use crate::catalog::policy::PolicyCommand;
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("rev-tenant");
    let s = session();
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    rls_action(&f, A::Enable);
    select_policy(&f, "p", "true", PolicyCommand::Select);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    let txn = f.storage.begin_write_txn().expect("begin");
    for kind in [
        crate::catalog::visibility_revision::KIND_STATE,
        crate::catalog::visibility_revision::KIND_POLICY,
    ] {
        crate::catalog::visibility_revision::stamp_visibility_revision_in_txn(
            &txn, "t", "other", kind,
        )
        .expect("stamp");
    }
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    assert_eq!(recheck_code(&f, &premise, &s), "ok");
}

fn put_inherit_membership(f: &Fixture, member: u64, granted: u64, inherit: bool) {
    let txn = f.storage.begin_write_txn().expect("begin");
    crate::catalog::role::put_membership_in_txn(
        &txn,
        TENANT,
        member,
        granted,
        crate::catalog::role::MembershipOptions {
            inherit,
            set: true,
            ..Default::default()
        },
    )
    .expect("membership");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn set_table_owner(f: &Fixture, owner: u64) {
    let txn = f.storage.begin_write_txn().expect("begin");
    crate::catalog::privilege::owner::set_owner_unchecked_in_txn(
        &txn,
        TENANT,
        &PrivilegeObject::Table("t".to_string()),
        owner,
    )
    .expect("set owner");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn remove_membership(f: &Fixture, member: u64, granted: u64) {
    let txn = f.storage.begin_write_txn().expect("begin");
    crate::catalog::role::remove_membership_in_txn(&txn, TENANT, member, granted).expect("remove");
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

#[test]
fn inherited_owner_membership_revoke_is_premise_changed() {
    use crate::catalog::row_security::RowSecurityAction as A;
    let f = fixture("inh-owner");
    let s = session();
    put_role(&f.storage, 55, "r_owner");
    set_table_owner(&f, 55);
    put_inherit_membership(&f, ROLE, 55, true);
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    rls_action(&f, A::Enable);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    // 直接の所有者ではないが、INHERIT の閉包で所有者に届く。判定は所有者を渡さないので Apply のまま。
    assert!(premise.visibility.iter().all(|v| !v.is_owner));
    assert!(premise.visibility.iter().any(|v| v.inherits_owner));
    assert!(premise.visibility.iter().all(|v| v.decision == 1));
    assert_eq!(recheck_code(&f, &premise, &s), "ok");
    remove_membership(&f, ROLE, 55);
    assert_eq!(recheck_code(&f, &premise, &s), "55000");
}

#[test]
fn noinherit_edge_does_not_reach_the_owner() {
    let f = fixture("noinh-owner");
    let s = session();
    put_role(&f.storage, 55, "r_owner");
    set_table_owner(&f, 55);
    put_inherit_membership(&f, ROLE, 55, false);
    grant(&f.storage, TENANT, "v", PRIV_SELECT);
    let premise = capture_on(&begin_read(&f.storage), "v", &s);
    assert!(premise.visibility.iter().all(|v| !v.inherits_owner));
    remove_membership(&f, ROLE, 55);
    assert_eq!(recheck_code(&f, &premise, &s), "ok");
}

#[test]
fn unbound_role_has_no_inherited_ownership() {
    let f = fixture("unbound-owner");
    let s = SessionState::default();
    set_table_owner(&f, ROLE);
    let src = begin_read(&f.storage);
    let o =
        InheritedOwnership::for_role_in_txn(&src, TENANT, s.current_role_id()).expect("closure");
    assert!(!o
        .owns_in_txn(&src, TENANT, &PrivilegeObject::Table("t".to_string()))
        .expect("owns"));
    let zero = InheritedOwnership::for_role_in_txn(&src, TENANT, Some(0)).expect("closure");
    assert!(!zero
        .owns_in_txn(&src, TENANT, &PrivilegeObject::Table("t".to_string()))
        .expect("owns"));
}

/// 開いたカーソルの前提には `USING` の計算の版も含める（式の文字列が同じでも見える行が変わりうる。Issue #4647）。
#[test]
fn visibility_encoding_distinguishes_the_arithmetic_version() {
    use crate::catalog::policy::{PolicyCommand, PolicyDef, PolicyRole};
    use crate::sql::udf_call::ExprArith;
    let def = |arith| PolicyDef {
        id: 1,
        name: "p".to_string(),
        permissive: true,
        command: PolicyCommand::All,
        roles: vec![PolicyRole::Public],
        using_sql: Some("(a / 2) = 1".to_string()),
        check_sql: None,
        referenced_columns: vec!["a".to_string()],
        arith,
    };
    assert_ne!(
        encode_select_visibility(&def(ExprArith::Float)),
        encode_select_visibility(&def(ExprArith::Typed))
    );
}
