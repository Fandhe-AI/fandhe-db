//! `catalog::privilege` の単体テスト（SQL-40 のポインタ、Issue #1961）。
//!
//! 受入基準 (B) 破損した ACL を許可側へ倒さない、テナント境界、relation のライフサイクル（DROP・RENAME・
//! 列の DROP・RENAME）への追随を Storage 水準で固定する。

use super::*;
use crate::catalog::materialized::MaterializedViewDef;
use crate::catalog::{ColumnDef, ColumnType, TableSchema};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    (guard, s)
}

fn write<T>(s: &Storage, f: impl FnOnce(&redb::WriteTransaction) -> Result<T>) -> Result<T> {
    let txn = s.begin_write_txn().expect("begin");
    let out = f(&txn)?;
    crate::recovery::commit_boundary::commit(txn).expect("commit");
    Ok(out)
}

fn tbl(name: &str) -> PrivilegeObject {
    PrivilegeObject::Table(name.to_string())
}

fn col(table: &str, column: &str) -> PrivilegeObject {
    PrivilegeObject::Column {
        table: table.to_string(),
        column: column.to_string(),
    }
}

fn grant(s: &Storage, tenant: &str, obj: &PrivilegeObject, grantee: u64, privs: u16) {
    write(s, |t| {
        upsert_acl_in_txn(t, tenant, obj, grantee, 1, privs, 0)
    })
    .expect("grant");
}

fn list(s: &Storage, tenant: &str, obj: &PrivilegeObject) -> Vec<AclEntry> {
    s.list_acl_for_object(tenant, obj).expect("list")
}

fn mk_table(s: &Storage, name: &str) {
    s.create_table(&TableSchema::new(
        name,
        vec![
            ColumnDef::new("a", ColumnType::Text, true),
            ColumnDef::new("b", ColumnType::Text, true),
        ],
    ))
    .expect("table");
}

fn is_fixed_corrupt<T: std::fmt::Debug>(r: Result<T>) -> bool {
    matches!(r, Err(CatalogError::CorruptSchema(m)) if m == "invalid privilege catalog entry")
}

#[test]
fn acl_blob_roundtrip_and_golden_bytes() {
    let obj = tbl("t");
    let bytes = encode_acl_blob(&obj, PRIV_SELECT | PRIV_UPDATE, PRIV_SELECT).expect("encode");
    assert_eq!(bytes, vec![1, 0b101, 0, 0b001, 0]);
    assert_eq!(
        decode_acl_blob(&obj, &bytes).expect("decode"),
        (PRIV_SELECT | PRIV_UPDATE, PRIV_SELECT)
    );
}

#[test]
fn corrupt_acl_blobs_fail_closed_with_fixed_message() {
    let t = tbl("t");
    for bad in [
        vec![],
        vec![1, 1, 0, 0],
        vec![1, 1, 0, 0, 0, 0],
        vec![2, 1, 0, 0, 0],
        // privileges が 0
        vec![1, 0, 0, 0, 0],
        // 表の許可集合の外（USAGE）
        vec![1, 0, 1, 0, 0],
        // grant_options が privileges の部分集合でない
        vec![1, 1, 0, 2, 0],
        // 未定義ビット
        vec![1, 0, 0x80, 0, 0],
    ] {
        assert!(is_fixed_corrupt(decode_acl_blob(&t, &bad)), "{bad:?}");
    }
    // 種別ごとの許可集合。
    assert!(decode_acl_blob(&PrivilegeObject::Function(1), &[1, 0, 4, 0, 0]).is_ok());
    assert!(is_fixed_corrupt(decode_acl_blob(
        &PrivilegeObject::Function(1),
        &[1, 1, 0, 0, 0]
    )));
    assert!(is_fixed_corrupt(decode_acl_blob(
        &col("t", "a"),
        &[1, PRIV_DELETE as u8, 0, 0, 0]
    )));
    assert!(encode_acl_blob(&PrivilegeObject::Schema(1), PRIV_SELECT, 0).is_err());
}

#[test]
fn corrupt_key_components_are_rejected() {
    // 未知のタグ・column の不整合・ID の非正規形・0。
    assert!(PrivilegeObject::from_components(9, "t", "").is_err());
    assert!(PrivilegeObject::from_components(KIND_TABLE, "t", "c").is_err());
    assert!(PrivilegeObject::from_components(KIND_COLUMN, "t", "").is_err());
    assert!(PrivilegeObject::from_components(KIND_SCHEMA, "01", "").is_err());
    assert!(PrivilegeObject::from_components(KIND_SCHEMA, "0", "").is_err());
    assert!(PrivilegeObject::from_components(KIND_SEQUENCE, "x", "").is_err());
    assert_eq!(
        PrivilegeObject::from_components(KIND_FUNCTION, "12", "").expect("ok"),
        PrivilegeObject::Function(12)
    );
}

#[test]
fn corrupt_row_in_store_returns_err_not_grant_or_empty() {
    let (_g, s) = open("acl-corrupt");
    write(&s, |t| {
        t.open_table(ACL_TABLE)?.insert(
            ("t1", KIND_TABLE, "tbl", "", 5u64, 1u64),
            [9u8, 9].as_slice(),
        )?;
        Ok(())
    })
    .expect("raw");
    assert!(is_fixed_corrupt(s.list_acl_for_object("t1", &tbl("tbl"))));
    // grantor が 0 の行も破損。
    write(&s, |t| {
        let blob = encode_acl_blob(&tbl("tbl2"), PRIV_SELECT, 0)?;
        t.open_table(ACL_TABLE)?
            .insert(("t1", KIND_TABLE, "tbl2", "", 5u64, 0u64), blob.as_slice())?;
        Ok(())
    })
    .expect("raw");
    assert!(is_fixed_corrupt(s.list_acl_for_object("t1", &tbl("tbl2"))));
    // 他テナントは影響を受けない。
    assert!(list(&s, "t2", &tbl("tbl")).is_empty());
}

#[test]
fn upsert_validates_and_zero_privileges_removes() {
    let (_g, s) = open("acl-upsert");
    let t = tbl("tbl");
    grant(&s, "t1", &t, 5, PRIV_SELECT | PRIV_INSERT);
    let got = list(&s, "t1", &t);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].privileges, PRIV_SELECT | PRIV_INSERT);
    // 置き換え。
    write(&s, |tx| {
        upsert_acl_in_txn(tx, "t1", &t, 5, 1, PRIV_SELECT, PRIV_SELECT)
    })
    .expect("replace");
    assert_eq!(list(&s, "t1", &t)[0].grant_options, PRIV_SELECT);
    // 拒否: grantor 0・許可集合の外・部分集合違反。
    for (grantor, p, g) in [
        (0, PRIV_SELECT, 0),
        (1, PRIV_USAGE, 0),
        (1, PRIV_SELECT, PRIV_INSERT),
        (1, 0, PRIV_SELECT),
    ] {
        let r = write(&s, |tx| upsert_acl_in_txn(tx, "t1", &t, 5, grantor, p, g));
        assert!(
            matches!(r, Err(CatalogError::Invalid(_))),
            "{grantor} {p} {g}"
        );
    }
    // privileges 0 は行を消す。
    write(&s, |tx| upsert_acl_in_txn(tx, "t1", &t, 5, 1, 0, 0)).expect("remove");
    assert!(list(&s, "t1", &t).is_empty());
    assert!(!write(&s, |tx| remove_acl_in_txn(tx, "t1", &t, 5, 1)).expect("absent"));
}

#[test]
fn per_tenant_limits_are_enforced() {
    let (_g, s) = open("acl-limits");
    let txn = s.begin_write_txn().expect("begin");
    let t = tbl("tbl");
    upsert_acl_limited(&txn, "t1", &t, 1, 1, PRIV_SELECT, 0, 2).expect("1");
    upsert_acl_limited(&txn, "t1", &t, 2, 1, PRIV_SELECT, 0, 2).expect("2");
    let over = upsert_acl_limited(&txn, "t1", &t, 3, 1, PRIV_SELECT, 0, 2);
    assert!(matches!(over, Err(CatalogError::ViewLimitExceeded(m)) if m == ACL_LIMIT_MESSAGE));
    // 既存行の置き換えは件数を増やさないので通る。
    upsert_acl_limited(&txn, "t1", &t, 2, 1, PRIV_INSERT, 0, 2).expect("replace");
    // 別テナントには影響しない。
    upsert_acl_limited(&txn, "t2", &t, 3, 1, PRIV_SELECT, 0, 2).expect("other tenant");
    drop(txn);
}

#[test]
fn public_grantee_is_tenant_local() {
    let (_g, s) = open("acl-public");
    let t = tbl("tbl");
    grant(&s, "t1", &t, PUBLIC_GRANTEE_ID, PRIV_SELECT);
    assert_eq!(list(&s, "t1", &t).len(), 1);
    assert_eq!(list(&s, "t1", &t)[0].grantee_id, PUBLIC_GRANTEE_ID);
    assert!(list(&s, "t2", &t).is_empty());
}

#[test]
fn other_tenant_rows_unreachable_and_kinds_separate() {
    let (_g, s) = open("acl-boundary");
    grant(&s, "t1", &tbl("tbl"), 5, PRIV_SELECT);
    grant(&s, "t1", &col("tbl", "a"), 5, PRIV_SELECT);
    grant(&s, "t1", &PrivilegeObject::Schema(3), 5, PRIV_USAGE);
    assert!(list(&s, "t2", &tbl("tbl")).is_empty());
    assert_eq!(list(&s, "t1", &tbl("tbl")).len(), 1);
    assert_eq!(list(&s, "t1", &col("tbl", "a")).len(), 1);
    assert!(list(&s, "t1", &col("tbl", "b")).is_empty());
    assert_eq!(list(&s, "t1", &PrivilegeObject::Schema(3)).len(), 1);
    assert!(list(&s, "t1", &PrivilegeObject::Sequence(3)).is_empty());
}

#[test]
fn drop_table_purges_acl_for_all_tenants() {
    let (_g, s) = open("acl-drop-table");
    mk_table(&s, "tbl");
    for tenant in ["t1", "t2"] {
        grant(&s, tenant, &tbl("tbl"), 5, PRIV_SELECT);
        grant(&s, tenant, &col("tbl", "a"), 5, PRIV_SELECT);
    }
    grant(&s, "t1", &tbl("other"), 5, PRIV_SELECT);
    s.drop_table("tbl").expect("drop");
    mk_table(&s, "tbl");
    for tenant in ["t1", "t2"] {
        assert!(list(&s, tenant, &tbl("tbl")).is_empty());
        assert!(list(&s, tenant, &col("tbl", "a")).is_empty());
    }
    assert_eq!(list(&s, "t1", &tbl("other")).len(), 1);
}

#[test]
fn rename_table_moves_acl() {
    let (_g, s) = open("acl-rename-table");
    mk_table(&s, "old_t");
    grant(&s, "t1", &tbl("old_t"), 5, PRIV_SELECT);
    grant(&s, "t2", &col("old_t", "a"), 6, PRIV_UPDATE);
    // 改名先に残っていた孤児の行。
    grant(&s, "t1", &tbl("new_t"), 9, PRIV_DELETE);
    s.alter_table_rename("old_t", "new_t")
        .map_err(|e| format!("{e:?}"))
        .expect("rename");
    assert!(list(&s, "t1", &tbl("old_t")).is_empty());
    let moved = list(&s, "t1", &tbl("new_t"));
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].grantee_id, 5);
    assert_eq!(list(&s, "t2", &col("new_t", "a"))[0].grantee_id, 6);
}

#[test]
fn drop_column_purges_and_rename_column_moves_column_acl() {
    let (_g, s) = open("acl-columns");
    mk_table(&s, "tbl");
    grant(&s, "t1", &col("tbl", "a"), 5, PRIV_SELECT);
    grant(&s, "t2", &col("tbl", "a"), 6, PRIV_SELECT);
    grant(&s, "t1", &col("tbl", "b"), 7, PRIV_SELECT);
    // 改名先に残っていた孤児。
    grant(&s, "t1", &col("tbl", "c"), 9, PRIV_UPDATE);
    s.alter_table_rename_column("tbl", "a", "c")
        .map_err(|e| format!("{e:?}"))
        .expect("rename column");
    assert!(list(&s, "t1", &col("tbl", "a")).is_empty());
    let moved = list(&s, "t1", &col("tbl", "c"));
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].grantee_id, 5);
    assert_eq!(list(&s, "t2", &col("tbl", "c"))[0].grantee_id, 6);
    s.alter_table_drop_column("tbl", "c").expect("drop column");
    assert!(list(&s, "t1", &col("tbl", "c")).is_empty());
    assert!(list(&s, "t2", &col("tbl", "c")).is_empty());
    // 他の列は残る。
    assert_eq!(list(&s, "t1", &col("tbl", "b")).len(), 1);
    // 同名列の再追加へ旧付与が復活しない。
    s.alter_table_add_column("tbl", ColumnDef::new("c", ColumnType::Text, true))
        .expect("re-add");
    assert!(list(&s, "t1", &col("tbl", "c")).is_empty());
}

#[test]
fn drop_view_and_matview_purge_acl() {
    let (_g, s) = open("acl-views");
    s.create_table(&TableSchema::new(
        "base",
        vec![ColumnDef::new("embedding", ColumnType::Vector(2), false)],
    ))
    .expect("base");
    s.create_view("v", "base", "SELECT embedding FROM base")
        .expect("view");
    s.create_materialized_view(&MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT embedding FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("label", ColumnType::Text, true)],
        populated: false,
    })
    .expect("matview");
    for name in ["v", "mv"] {
        grant(&s, "t1", &tbl(name), 5, PRIV_SELECT);
        grant(&s, "t2", &col(name, "label"), 5, PRIV_SELECT);
    }
    s.drop_view("v").expect("drop view");
    s.drop_materialized_view("mv").expect("drop matview");
    for name in ["v", "mv"] {
        assert!(list(&s, "t1", &tbl(name)).is_empty());
        assert!(list(&s, "t2", &col(name, "label")).is_empty());
    }
}

#[test]
fn id_keyed_objects_unaffected_by_relation_sweep() {
    let (_g, s) = open("acl-id-keyed");
    grant(&s, "t1", &PrivilegeObject::Schema(5), 5, PRIV_USAGE);
    grant(&s, "t1", &PrivilegeObject::Sequence(5), 5, PRIV_USAGE);
    grant(&s, "t1", &PrivilegeObject::Function(5), 5, PRIV_EXECUTE);
    write(&s, |t| {
        remove_relation_acl_in_txn(t, "5")?;
        rename_relation_acl_in_txn(t, "5", "6")?;
        remove_column_acl_in_txn(t, "5", "a")
    })
    .expect("sweep");
    assert_eq!(list(&s, "t1", &PrivilegeObject::Schema(5)).len(), 1);
    assert_eq!(list(&s, "t1", &PrivilegeObject::Sequence(5)).len(), 1);
    assert_eq!(list(&s, "t1", &PrivilegeObject::Function(5)).len(), 1);
}

#[test]
fn acl_survives_reopen() {
    let path = unique_db_path("acl-reopen");
    let _g = CleanupGuard(path.clone());
    {
        let s = Storage::open(&path).expect("open");
        write(&s, |t| {
            upsert_acl_in_txn(t, "t1", &tbl("tbl"), 5, 1, PRIV_SELECT, PRIV_SELECT)
        })
        .expect("grant");
    }
    let s = Storage::open(&path).expect("reopen");
    let got = list(&s, "t1", &tbl("tbl"));
    assert_eq!(
        got,
        vec![AclEntry {
            grantee_id: 5,
            grantor_id: 1,
            privileges: PRIV_SELECT,
            grant_options: PRIV_SELECT,
        }]
    );
}
// ---- GRANT／REVOKE の依存解決（Issue #1965 レビュー指摘。表と列をまたぐ GRANT OPTION の伝播）----

mod apply_deps {
    use super::*;
    use crate::catalog::privilege::apply::{
        AclApplyOutcome, AclChangeError, AclItem, AclRequest, GranteeSpec,
    };
    use crate::catalog::role::{RoleAttributes, RoleDef};

    const T: &str = "acl_t";

    fn role(s: &Storage, name: &str) -> u64 {
        s.create_role(
            "tn",
            &RoleDef {
                id: 0,
                name: name.to_string(),
                attributes: RoleAttributes {
                    login: true,
                    inherit: true,
                    ..RoleAttributes::default()
                },
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role")
    }

    #[allow(clippy::too_many_arguments)]
    fn run(
        s: &Storage,
        grantor: u64,
        owner: bool,
        is_grant: bool,
        bits: u16,
        columns: &[&str],
        grantee: u64,
        go: bool,
        cascade: bool,
    ) -> std::result::Result<AclApplyOutcome, AclChangeError> {
        let items = [AclItem {
            bits,
            columns: columns.iter().map(|c| c.to_string()).collect(),
        }];
        let tables = [T.to_string()];
        let grantees = [GranteeSpec::Id(grantee)];
        s.apply_acl_changes(
            "tn",
            &AclRequest {
                is_grant,
                grantor_id: grantor,
                owner_equivalent: owner,
                scope: AclScope::Tables,
                tables: &tables,
                schemas: &[],
                sequences: &[],
                functions: &[],
                items: &items,
                grantees: &grantees,
                grant_option: go,
                cascade,
            },
        )
    }

    fn col_rows(s: &Storage, c: &str) -> Vec<AclEntry> {
        s.list_acl_for_object("tn", &col(T, c)).expect("list")
    }

    #[test]
    fn revoking_table_grant_option_restricts_or_cascades_to_column_grants() {
        for cascade in [false, true] {
            let (_g, s) = open("acl_dep_tbl_go");
            mk_table(&s, T);
            let owner = role(&s, "owner");
            let bob = role(&s, "bob");
            let carol = role(&s, "carol");
            run(&s, owner, true, true, PRIV_SELECT, &[], bob, true, false).expect("g1");
            run(
                &s,
                bob,
                false,
                true,
                PRIV_SELECT,
                &["a"],
                carol,
                false,
                false,
            )
            .expect("g2");
            let r = run(&s, owner, true, false, PRIV_SELECT, &[], bob, true, cascade);
            if cascade {
                r.expect("cascade");
                assert!(col_rows(&s, "a").iter().all(|e| e.grantee_id != carol));
            } else {
                assert!(matches!(r, Err(AclChangeError::DependentPrivileges)));
                assert_eq!(col_rows(&s, "a").len(), 1);
            }
        }
    }

    /// 表の GRANT OPTION を持たない非オーナーの表単位 REVOKE は、警告のみで ACL を変えず、
    /// 呼び出し元が付与した列権限も残す（Issue #1965 レビュー指摘）。
    #[test]
    fn table_revoke_without_table_grant_option_warns_and_keeps_column_grants() {
        let (_g, s) = open("acl_dep_tbl_rev_nogo");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let bob = role(&s, "bob");
        let carol = role(&s, "carol");
        run(&s, owner, true, true, PRIV_SELECT, &["a"], bob, true, false).expect("g1");
        run(
            &s,
            bob,
            false,
            true,
            PRIV_SELECT,
            &["a"],
            carol,
            false,
            false,
        )
        .expect("g2");
        let before = col_rows(&s, "a");
        let out =
            run(&s, bob, false, false, PRIV_SELECT, &[], carol, false, false).expect("revoke");
        assert_eq!(out.warning, Some(AclWarning::NoPrivileges));
        assert_eq!(out.rows_changed, 0);
        assert_eq!(col_rows(&s, "a"), before);
    }

    #[test]
    fn column_revoke_keeps_grant_when_table_grant_option_remains() {
        let (_g, s) = open("acl_dep_col_keep");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let bob = role(&s, "bob");
        let carol = role(&s, "carol");
        run(&s, owner, true, true, PRIV_SELECT, &[], bob, true, false).expect("g1");
        run(&s, owner, true, true, PRIV_SELECT, &["a"], bob, true, false).expect("g2");
        run(
            &s,
            bob,
            false,
            true,
            PRIV_SELECT,
            &["a"],
            carol,
            false,
            false,
        )
        .expect("g3");
        run(
            &s,
            owner,
            true,
            false,
            PRIV_SELECT,
            &["a"],
            bob,
            true,
            false,
        )
        .expect("restrict ok");
        assert!(col_rows(&s, "a").iter().any(|e| e.grantee_id == carol));
    }

    /// SEQUENCE 対象の GRANT／REVOKE（所有者を持てない種別）。所有者判定が Invalid にならず、
    /// GRANT OPTION による委譲付与と、依存解決つきの REVOKE が通る（Issue #2236 レビュー指摘）。
    fn run_seq(
        s: &Storage,
        grantor: u64,
        owner: bool,
        is_grant: bool,
        grantee: u64,
        go: bool,
        cascade: bool,
    ) -> std::result::Result<AclApplyOutcome, AclChangeError> {
        let items = [AclItem {
            bits: PRIV_USAGE,
            columns: Vec::new(),
        }];
        let sequences = ["acl_seq".to_string()];
        let grantees = [GranteeSpec::Id(grantee)];
        s.apply_acl_changes(
            "tn",
            &AclRequest {
                is_grant,
                grantor_id: grantor,
                owner_equivalent: owner,
                scope: AclScope::Sequences,
                tables: &[],
                schemas: &[],
                sequences: &sequences,
                functions: &[],
                items: &items,
                grantees: &grantees,
                grant_option: go,
                cascade,
            },
        )
    }

    #[test]
    fn sequence_grant_and_revoke_do_not_fail_owner_check() {
        let (_g, s) = open("acl_seq_owner");
        let params = crate::catalog::sequence::SequenceParams {
            increment: 1,
            min_value: 1,
            max_value: 100,
            start: 1,
            cycle: false,
        };
        s.create_sequence("acl_seq", &params).expect("seq");
        let op = role(&s, "op");
        let alice = role(&s, "alice");
        let bob = role(&s, "bob");
        run_seq(&s, op, true, true, alice, true, false).expect("operator grant");
        // WITH GRANT OPTION を持つ非運用者による再付与。
        run_seq(&s, alice, false, true, bob, false, false).expect("delegated grant");
        // 運用者による GRANT OPTION の REVOKE（依存解決で所有者判定を通る）。
        let r = run_seq(&s, op, true, false, alice, true, true);
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn grant_option_cycle_is_judged_per_privilege_bit() {
        let (_g, s) = open("acl_dep_bits");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let alice = role(&s, "alice");
        let bob = role(&s, "bob");
        run(&s, owner, true, true, PRIV_SELECT, &[], alice, true, false).expect("1");
        run(&s, owner, true, true, PRIV_UPDATE, &[], bob, true, false).expect("2");
        run(&s, alice, false, true, PRIV_SELECT, &[], bob, true, false).expect("3");
        run(&s, bob, false, true, PRIV_UPDATE, &[], alice, true, false).expect("update ok");
        let r = run(&s, bob, false, true, PRIV_SELECT, &[], alice, true, false);
        assert!(matches!(r, Err(AclChangeError::InvalidGrant(_))));
    }
    #[test]
    fn column_grant_option_cycle_follows_table_level_path() {
        let (_g, s) = open("acl_dep_col_cycle");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let a = role(&s, "a");
        let b = role(&s, "b");
        run(&s, owner, true, true, PRIV_SELECT, &[], a, true, false).expect("1");
        run(&s, a, false, true, PRIV_SELECT, &[], b, true, false).expect("2");
        let r = run(&s, b, false, true, PRIV_SELECT, &["a"], a, true, false);
        assert!(matches!(r, Err(AclChangeError::InvalidGrant(_))));
    }

    fn run_items(
        s: &Storage,
        grantor: u64,
        is_grant: bool,
        items: &[(u16, &[&str])],
        grantee: u64,
    ) -> std::result::Result<AclApplyOutcome, AclChangeError> {
        let items: Vec<AclItem> = items
            .iter()
            .map(|(bits, cols)| AclItem {
                bits: *bits,
                columns: cols.iter().map(|c| c.to_string()).collect(),
            })
            .collect();
        let tables = [T.to_string()];
        let grantees = [GranteeSpec::Id(grantee)];
        s.apply_acl_changes(
            "tn",
            &AclRequest {
                is_grant,
                grantor_id: grantor,
                owner_equivalent: false,
                scope: AclScope::Tables,
                tables: &tables,
                schemas: &[],
                sequences: &[],
                functions: &[],
                items: &items,
                grantees: &grantees,
                grant_option: false,
                cascade: false,
            },
        )
    }

    /// 表由来の波及ビットは、同じ列への明示指定と統合されても表の GRANT OPTION で絞られる
    /// （列の GRANT OPTION だけでは取り消せない。Issue #1965 レビュー指摘）。
    #[test]
    fn merged_column_target_keeps_propagated_bits_gated_by_table_go() {
        let (_g, s) = open("acl_dep_merge_prop");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let bob = role(&s, "bob");
        let carol = role(&s, "carol");
        run(&s, owner, true, true, PRIV_SELECT, &["a"], bob, true, false).expect("g1");
        run(
            &s,
            owner,
            true,
            true,
            PRIV_UPDATE,
            &["a"],
            bob,
            false,
            false,
        )
        .expect("g2");
        run(
            &s,
            bob,
            false,
            true,
            PRIV_SELECT,
            &["a"],
            carol,
            false,
            false,
        )
        .expect("g3");
        let before = col_rows(&s, "a");
        let out = run_items(
            &s,
            bob,
            false,
            &[(PRIV_SELECT, &[]), (PRIV_UPDATE, &["a"])],
            carol,
        )
        .expect("revoke");
        assert_eq!(out.rows_changed, 0);
        assert_eq!(col_rows(&s, "a"), before);
    }

    /// 列 GRANT が列 GRANT OPTION を持つ近いロールを付与者に記録しても、表単位 REVOKE が列権限を残さない。
    #[test]
    fn table_revoke_removes_column_grant_recorded_under_nearer_grantor() {
        let (_g, s) = open("acl_dep_tbl_rev_nearer");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let bob = role(&s, "bob");
        let carol = role(&s, "carol");
        run(&s, owner, true, true, PRIV_SELECT, &[], bob, true, false).expect("g1");
        run(
            &s,
            bob,
            false,
            true,
            PRIV_SELECT,
            &["a"],
            carol,
            false,
            false,
        )
        .expect("g2");
        assert_eq!(
            col_rows(&s, "a")
                .iter()
                .filter(|e| e.grantee_id == carol)
                .count(),
            1
        );
        run(&s, bob, false, false, PRIV_SELECT, &[], carol, false, false).expect("revoke");
        assert!(col_rows(&s, "a")
            .iter()
            .all(|e| e.grantee_id != carol || e.privileges == 0));
    }

    /// 先行ターゲットで付与が成立していれば、後続が何も付与しなくても 01006 になる（01007 ではない）。
    #[test]
    fn partial_success_across_targets_warns_not_all_privileges() {
        let (_g, s) = open("acl_dep_warn_merge");
        mk_table(&s, T);
        let owner = role(&s, "owner");
        let bob = role(&s, "bob");
        let carol = role(&s, "carol");
        run(&s, owner, true, true, PRIV_SELECT, &["a"], bob, true, false).expect("g1");
        run(
            &s,
            owner,
            true,
            true,
            PRIV_UPDATE,
            &["b"],
            bob,
            false,
            false,
        )
        .expect("g2");
        let out = run_items(
            &s,
            bob,
            true,
            &[(PRIV_SELECT, &["a"]), (PRIV_UPDATE, &["b"])],
            carol,
        )
        .expect("grant");
        assert_eq!(out.warning, Some(AclWarning::NotAllPrivileges));
        assert_eq!(out.rows_changed, 1);
    }
}

/// 保存済みビュー本文に直接書き込む（`CREATE VIEW` の検証を通らない形も作るため）。
fn put_view(s: &Storage, name: &str, base: &str, body: &str) {
    write(s, |t| {
        let def = crate::catalog::ViewDef {
            base_relation: base.to_string(),
            body_sql: body.to_string(),
            column_aliases: Vec::new(),
            check_option: crate::catalog::ViewCheckOption::None,
        };
        let bytes = crate::catalog::encode_view_def(&def)?;
        let mut v = t.open_table(crate::catalog::VIEWS_TABLE)?;
        v.insert(name, bytes.as_slice())?;
        Ok(())
    })
    .expect("put view");
}

/// 同一性の閉包は、保存済み本文を展開側と同じ字句解析で読み、引用された内部キー（`"#<id>.<name>"`）の
/// 参照も辿る。読めない本文は無視せず `Err`（fail-closed。入れ子の置換を見逃して失効させ損ねない）。
#[test]
fn identity_closure_reads_stored_bodies_like_expansion_and_fails_closed() {
    use redb::ReadableDatabase;
    let (_g, s) = open("priv-identity-closure");
    put_view(
        &s,
        "v_key",
        "bt",
        "SELECT n FROM bt UNION ALL SELECT n FROM \"#7.inner\"",
    );
    let rt = s.db().begin_read().expect("read");
    let ids = relation_identity_closure_in_txn(&rt, &["v_key".to_string()]).expect("closure");
    assert!(
        ids.iter().any(|(n, _)| n == "#7.inner"),
        "internal key reference must be walked: {ids:?}"
    );
    drop(rt);
    put_view(
        &s,
        "v_bad",
        "bt",
        "SELECT n FROM bt WHERE n = 'unterminated",
    );
    let rt = s.db().begin_read().expect("read");
    assert!(relation_identity_closure_in_txn(&rt, &["v_bad".to_string()]).is_err());
}

/// 同一性の閉包は、定義のバイト列の合計が上限を超えたら生成中に打ち切って `Err`（fail-closed）。
#[test]
fn identity_closure_stops_when_definition_bytes_exceed_the_budget() {
    use redb::ReadableDatabase;
    let (_g, s) = open("priv-identity-budget");
    let pad = "x".repeat(40 * 1024);
    let mut roots = Vec::new();
    for i in 0..8 {
        let name = format!("v{i}");
        put_view(
            &s,
            &name,
            "bt",
            &format!("SELECT n FROM bt WHERE n = '{pad}'"),
        );
        roots.push(name);
    }
    let rt = s.db().begin_read().expect("read");
    assert!(relation_identity_closure_in_txn(&rt, &roots).is_err());
    assert!(relation_identity_closure_in_txn(&rt, &roots[..2]).is_ok());
}
/// 列単位の付与を表単位の付与と同じ閉包・PUBLIC 規則で集める（Issue #2083）。他テナント・他ロールの列の行は
/// 数えず、形（列名・疑似列 `id`・ビュー）は列単位の判定が要るときだけ引ける。
#[test]
fn relation_grants_collect_column_rows_for_the_role_and_public_only() {
    use redb::ReadableDatabase;
    let (_g, s) = open("priv-relgrants");
    mk_table(&s, "rg");
    grant(&s, "t1", &col("rg", "a"), 7, PRIV_SELECT);
    grant(&s, "t1", &col("rg", "a"), PUBLIC_GRANTEE_ID, PRIV_INSERT);
    grant(&s, "t1", &col("rg", "b"), 8, PRIV_UPDATE);
    grant(&s, "t2", &col("rg", "b"), 7, PRIV_SELECT);
    grant(&s, "t1", &tbl("rg"), 7, PRIV_DELETE);
    let rt = s.db().begin_read().expect("read");
    let keys = vec!["rg".to_string(), "missing".to_string()];
    let got = relation_grants_in_txn(&rt, "t1", &keys, 7).expect("grants");
    let g = got[0].as_ref().expect("exists");
    assert_eq!(g.table_bits, PRIV_DELETE);
    assert_eq!(
        g.column_bits,
        vec![("a".to_string(), PRIV_SELECT | PRIV_INSERT)]
    );
    assert!(got[1].is_none());
    // 別テナントの行は引けない。
    let other = relation_grants_in_txn(&rt, "t2", &keys, 7).expect("grants");
    assert_eq!(
        other[0].as_ref().expect("exists").column_bits,
        vec![("b".to_string(), PRIV_SELECT)]
    );
    // 形は実表の生存列と、疑似列 `id` の有無を返す。
    let shape = relation_shape_in_txn(&rt, "rg").expect("shape");
    assert_eq!(shape.columns, vec!["a".to_string(), "b".to_string()]);
    assert!(shape.pseudo_id && !shape.view_like);
    assert!(relation_shape_in_txn(&rt, "missing").is_err());
}
// ---- Issue #3574: WITH HOLD カーソルの定義の指紋が matview の基底表まで届く ----

/// 名前と依存先だけを指定して matview を作る（`MaterializedViewDef` の他の欄は固定）。
fn mk_matview(s: &Storage, name: &str, bases: &[&str]) {
    let mut body = if bases.len() > 1 {
        format!("SELECT {}.a FROM ", bases[0])
    } else {
        "SELECT a FROM ".to_string()
    };
    for (i, b) in bases.iter().enumerate() {
        if i > 0 {
            body.push_str(" JOIN ");
        }
        body.push_str(b);
        if i > 0 {
            body.push_str(&format!(" ON {}.a = {b}.a", bases[0]));
        }
    }
    if bases.len() > 1 {
        body.push_str(" LIMIT 100");
    }
    mk_matview_with_body(s, name, bases, &body);
}

/// 依存先一覧と保存本文を独立に指定して matview を作る（食い違う定義の回帰用）。
fn mk_matview_with_body(s: &Storage, name: &str, bases: &[&str], body: &str) {
    s.create_materialized_view(&MaterializedViewDef {
        name: name.to_string(),
        base_relations: bases.iter().map(|b| b.to_string()).collect(),
        body_sql: body.to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    })
    .expect("matview");
}

/// 列別名・`CHECK OPTION` つきで保存済みビューへ直接書き込む（作成時の検証を通らない形も作る）。
fn put_view_full(
    s: &Storage,
    name: &str,
    base: &str,
    body: &str,
    aliases: &[&str],
    check_option: crate::catalog::ViewCheckOption,
) {
    write(s, |t| {
        let def = crate::catalog::ViewDef {
            base_relation: base.to_string(),
            body_sql: body.to_string(),
            column_aliases: aliases.iter().map(|a| a.to_string()).collect(),
            check_option,
        };
        let bytes = crate::catalog::encode_view_def(&def)?;
        let mut v = t.open_table(crate::catalog::VIEWS_TABLE)?;
        v.insert(name, bytes.as_slice())?;
        Ok(())
    })
    .expect("put view");
}

/// 列別名・列スキーマの件数を指定して matview を作る（別名や列数が本文と食い違う定義の回帰用）。
fn mk_matview_shaped(
    s: &Storage,
    name: &str,
    bases: &[&str],
    body: &str,
    aliases: &[&str],
    cols: &[&str],
) {
    s.create_materialized_view(&MaterializedViewDef {
        name: name.to_string(),
        base_relations: bases.iter().map(|b| b.to_string()).collect(),
        body_sql: body.to_string(),
        column_aliases: aliases.iter().map(|a| a.to_string()).collect(),
        columns: cols
            .iter()
            .map(|c| ColumnDef::new(*c, ColumnType::Text, true))
            .collect(),
        populated: false,
    })
    .expect("matview");
}

fn held(s: &Storage, roots: &[&str]) -> Result<Vec<(String, RelationIdentity)>> {
    use redb::ReadableDatabase;
    let rt = s.db().begin_read().expect("read");
    let roots: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
    held_cursor_definition_identity_in_txn(&rt, &roots)
}

fn portal(s: &Storage, roots: &[&str]) -> Result<Vec<(String, RelationIdentity)>> {
    use redb::ReadableDatabase;
    let rt = s.db().begin_read().expect("read");
    let roots: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
    relation_identity_closure_in_txn(&rt, &roots)
}

/// 入れ子 fixture の根（mv_outer と mv_t2）。
const NESTED_ROOTS: [&str; 2] = ["mv_outer", "mv_t2"];

/// t1 -> v1 -> mv_inner -> mv_outer と t2 -> mv_t2（根は [`NESTED_ROOTS`]）の入れ子を作る。
fn nested_matview_fixture(label: &str) -> (CleanupGuard, Storage) {
    let (g, s) = open(label);
    mk_table(&s, "t1");
    mk_table(&s, "t2");
    s.create_view("v1", "t1", "SELECT a FROM t1").expect("view");
    mk_matview(&s, "mv_inner", &["v1"]);
    mk_matview(&s, "mv_outer", &["mv_inner"]);
    // 表・ビュー・matview の混在 JOIN は本文の許可形状外のため、t2 へは別の matview 経由で届かせる。
    mk_matview(&s, "mv_t2", &["t2"]);
    (g, s)
}

/// HeldCursor の閉包は入れ子の matview の下の基底表まで届き、表は格納バイト列で表す。portal の閉包は
/// matview で止まり表は種別のまま（スコープを分けたことの固定。#1967 の挙動は変えない）。
#[test]
fn held_cursor_closure_reaches_base_tables_through_nested_matviews() {
    let (_g, s) = nested_matview_fixture("priv-held-reach");
    let ids = held(&s, &NESTED_ROOTS).expect("held");
    for n in ["mv_outer", "mv_inner", "v1", "t1", "t2"] {
        assert!(ids.iter().any(|(k, _)| k == n), "{n} missing: {ids:?}");
    }
    for n in ["t1", "t2"] {
        let (_, id) = ids.iter().find(|(k, _)| k == n).expect("table");
        assert!(matches!(id, RelationIdentity::TableSchema(b) if !b.is_empty()));
    }
    let ids = portal(&s, &["mv_outer"]).expect("portal");
    assert_eq!(ids.len(), 1, "portal stops at the matview: {ids:?}");
}

/// 基底表・入れ子のビューの定義が変われば、matview の定義が不変でも HeldCursor の閉包が変わる。
/// portal の閉包は基底表の変更を見ない（誤失効を増やさない）。
#[test]
fn held_cursor_closure_changes_when_a_base_definition_changes() {
    let (_g, s) = nested_matview_fixture("priv-held-alter");
    let portal_before = portal(&s, &["mv_outer"]).expect("p");
    let before = held(&s, &NESTED_ROOTS).expect("before");
    s.alter_table_add_column("t1", ColumnDef::new("c", ColumnType::Text, true))
        .expect("alter t1");
    let after_t1 = held(&s, &NESTED_ROOTS).expect("after t1");
    assert_ne!(before, after_t1);
    s.alter_table_add_column("t2", ColumnDef::new("c", ColumnType::Text, true))
        .expect("alter t2");
    let after_t2 = held(&s, &NESTED_ROOTS).expect("after t2");
    assert_ne!(after_t1, after_t2);
    put_view(&s, "v1", "t1", "SELECT b FROM t1");
    let after_v1 = held(&s, &NESTED_ROOTS).expect("after v1");
    assert_ne!(after_t2, after_v1);
    assert_eq!(portal_before, portal(&s, &["mv_outer"]).expect("p"));
}

/// 定義のバイト列の合計上限は matview の下の基底へ辿った分にも効く（portal は matview で止まるので通る）。
#[test]
fn held_cursor_closure_enforces_byte_budget_through_matview_bases() {
    let (_g, s) = open("priv-held-budget");
    mk_table(&s, "t1");
    let pad = "x".repeat(40 * 1024);
    let mut names = Vec::new();
    for i in 0..8 {
        let name = format!("v{i}");
        put_view(
            &s,
            &name,
            "t1",
            &format!("SELECT a FROM t1 WHERE a = '{pad}'"),
        );
        names.push(name);
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    mk_matview(&s, "mv_big", &refs);
    assert!(matches!(
        held(&s, &["mv_big"]),
        Err(CatalogError::ViewLimitExceeded(_))
    ));
    assert!(portal(&s, &["mv_big"]).is_ok());
}

/// 件数の上限（1024）も matview の下の基底へ辿った分に効く。
#[test]
fn held_cursor_closure_enforces_relation_count_through_matview_bases() {
    let (_g, s) = open("priv-held-count");
    mk_table(&s, "t1");
    // 120 本の matview がそれぞれ 8 本（JOIN の表数上限）の異なるビューを参照する（合計 1080 relation > 1024）。
    let mut mids = Vec::new();
    for m in 0..120 {
        let mut views = Vec::new();
        for i in 0..8 {
            let name = format!("v{m}_{i}");
            put_view(&s, &name, "t1", "SELECT a FROM t1");
            views.push(name);
        }
        let refs: Vec<&str> = views.iter().map(String::as_str).collect();
        let mid = format!("mv{m}");
        mk_matview(&s, &mid, &refs);
        mids.push(mid);
    }
    let refs: Vec<&str> = mids.iter().map(String::as_str).collect();
    assert!(matches!(
        held(&s, &refs),
        Err(CatalogError::ViewLimitExceeded(_))
    ));
}

/// matview の定義が破損していれば HeldCursor の閉包は `Err`（fail-closed）。portal は保持するだけで通る。
#[test]
fn held_cursor_closure_fails_closed_on_corrupt_matview_definition() {
    let (_g, s) = open("priv-held-corrupt");
    write(&s, |t| {
        let mut m = t.open_table(crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE)?;
        m.insert("mv_bad", [0xffu8, 0, 0].as_slice())?;
        Ok(())
    })
    .expect("put corrupt");
    assert!(matches!(
        held(&s, &["mv_bad"]),
        Err(CatalogError::CorruptSchema(_))
    ));
    assert!(portal(&s, &["mv_bad"]).is_ok());
}

/// matview が自身を依存先に持つ循環は `CorruptSchema`。同じ依存先を複数の経路が共有する菱形は通る。
#[test]
fn held_cursor_closure_rejects_matview_cycle_but_allows_shared_base() {
    let (_g, s) = open("priv-held-cycle");
    mk_table(&s, "t1");
    mk_matview(&s, "mv_a", &["t1"]);
    mk_matview(&s, "mv_b", &["mv_a"]);
    // mv_b の定義（mv_a を読む）を mv_a のキーへ複製し、mv_a が自身を読む破損を作る。
    write(&s, |t| {
        let mut m = t.open_table(crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE)?;
        let bytes = m.get("mv_b")?.expect("mv_b").value().to_vec();
        m.insert("mv_a", bytes.as_slice())?;
        Ok(())
    })
    .expect("make cycle");
    assert!(matches!(
        held(&s, &["mv_a"]),
        Err(CatalogError::CorruptSchema(ref m)) if m.contains("cyclic")
    ));
    assert!(matches!(
        held(&s, &["mv_b"]),
        Err(CatalogError::CorruptSchema(ref m)) if m.contains("cyclic")
    ));

    let (_g2, s2) = open("priv-held-diamond");
    mk_table(&s2, "t1");
    put_view(&s2, "v1", "t1", "SELECT a FROM t1");
    put_view(&s2, "v2", "t1", "SELECT a FROM t1");
    mk_matview(&s2, "mv_d", &["v1", "v2"]);
    let ids = held(&s2, &["mv_d"]).expect("diamond");
    assert_eq!(ids.iter().filter(|(k, _)| k == "t1").count(), 1);
}

/// カタログ（実表の登録）から `name` の行だけを除去する（依存先の欠落を作る。登録 API は依存先の実在を要求する）。
fn remove_table_entry(s: &Storage, name: &str) {
    write(s, |t| {
        let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
        c.remove(name)?;
        Ok(())
    })
    .expect("remove entry");
}

/// 外側に `LIMIT` を持たない非集計の LATERAL JOIN 本文（作成時に拒否される形。作成できる形は末尾に `LIMIT 100`）。
const LATERAL_BODY: &str = "SELECT d.a AS da, t.b AS tb FROM t1 d, LATERAL (SELECT b FROM t2 x WHERE x.b = d.b ORDER BY b LIMIT 2) t";

/// 閉包が `CorruptSchema` で拒否するのは、依存先の列挙ができない定義（復号・字句解析・構造検証に失敗する本文、
/// 読めない定義、循環）だけ。意味の妥当性（実在・別名・列数など）は見ない（`held_cursor_definition_identity_in_txn` の契約）。
#[test]
fn held_cursor_closure_rejects_only_definitions_whose_dependencies_cannot_be_listed() {
    type Setup = fn(&Storage);
    let cases: Vec<(&str, Setup, &str)> = vec![
        (
            "view self cycle",
            |s| put_view(s, "r", "r", "SELECT a FROM r"),
            "cyclic",
        ),
        (
            "view to view cycle",
            |s| {
                put_view(s, "r", "v2", "SELECT a FROM v2");
                put_view(s, "v2", "r", "SELECT a FROM r");
            },
            "cyclic",
        ),
        (
            "matview and view cycle",
            |s| {
                mk_table(s, "t1");
                put_view(s, "v", "t1", "SELECT a FROM t1");
                mk_matview(s, "r", &["v"]);
                put_view(s, "v", "r", "SELECT a FROM r");
            },
            "cyclic",
        ),
        (
            "view definition unreadable",
            |s| {
                write(s, |t| {
                    let mut v = t.open_table(crate::catalog::VIEWS_TABLE)?;
                    v.insert("r", [0xffu8, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage");
            },
            "",
        ),
        (
            "view body lexically invalid",
            |s| {
                mk_table(s, "t1");
                put_view(s, "r", "t1", "SELECT 'unterminated FROM t1");
            },
            "invalid stored view body",
        ),
        (
            "view body outside the allowed shape",
            |s| {
                mk_table(s, "t1");
                put_view(s, "r", "t1", "SELECT a + 1 FROM t1");
            },
            "invalid stored view body",
        ),
        (
            "stored CTE view body",
            |s| {
                mk_table(s, "t1");
                put_view(s, "r", "c", "WITH c AS (SELECT a FROM t1) SELECT a FROM c");
            },
            "invalid stored view body",
        ),
        (
            "matview definition unreadable behind a view",
            |s| {
                write(s, |t| {
                    let mut m =
                        t.open_table(crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE)?;
                    m.insert("mv_bad", [0xffu8, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage matview");
                put_view(s, "r", "mv_bad", "SELECT a FROM mv_bad");
            },
            "",
        ),
        (
            "matview body outside the allowed shape",
            |s| {
                mk_table(s, "t1");
                mk_matview_with_body(s, "r", &["t1"], "SELECT a + 1 FROM t1");
            },
            "invalid stored view body",
        ),
    ];
    for (label, setup, fragment) in cases {
        let (_g, s) = open(&format!("priv-held-reject-{}", label.replace(' ', "-")));
        setup(&s);
        let r = held(&s, &["r"]);
        assert!(
            matches!(&r, Err(CatalogError::CorruptSchema(m)) if m.contains(fragment)),
            "{label}: {r:?}"
        );
    }
}

/// `t2`・`t3` の定義へ列を足す（本文にしかない・保存済みの依存先にしかない表の変更。`bump_t1` と同じ）。
fn bump_t2(s: &Storage) {
    s.alter_table_add_column("t2", ColumnDef::new("zz", ColumnType::Text, true))
        .expect("alter t2");
}

fn bump_t3(s: &Storage) {
    s.alter_table_add_column("t3", ColumnDef::new("zz", ColumnType::Text, true))
        .expect("alter t3");
}

/// 表の定義へ列を足して、閉包が届く表の格納バイト列を変える（意味だけの破損の行の既定の変更）。
fn bump_t1(s: &Storage) {
    s.alter_table_add_column("t1", ColumnDef::new("zz", ColumnType::Text, true))
        .expect("alter t1");
}

/// 定義の意味だけが壊れた形（依存先の実在・別名・列数・`CHECK OPTION`・表定義の復号可否・LATERAL の外側 `LIMIT`・
/// 一覧と本文の食い違い・種別の二重登録）では、閉包はエラーにせず指紋が取れる。宣言後に格納バイト列を変えれば
/// 指紋は食い違う（見逃しが出ない理由: 材料が格納バイト列全体で、`Missing` も材料に入る）。意味の妥当性は
/// 宣言時の SELECT が同じスナップショットで確かめる。
#[test]
fn held_cursor_closure_takes_a_fingerprint_of_semantically_broken_definitions_and_detects_changes()
{
    type Setup = fn(&Storage);
    let cases: Vec<(&str, Setup, Setup)> = vec![
        (
            "view base missing",
            |s| put_view(s, "r", "t_gone", "SELECT a FROM t_gone"),
            |s| mk_table(s, "t_gone"),
        ),
        (
            "view join body ref missing",
            |s| {
                mk_table(s, "t1");
                put_view(
                    s,
                    "r",
                    "t1",
                    "SELECT t1.a FROM t1 JOIN t_gone ON t1.a = t_gone.a LIMIT 100",
                );
            },
            |s| mk_table(s, "t_gone"),
        ),
        (
            "matview over a view with a missing base",
            |s| {
                put_view(s, "v", "t_gone", "SELECT a FROM t_gone");
                mk_matview(s, "r", &["v"]);
            },
            |s| mk_table(s, "t_gone"),
        ),
        (
            "base table removed behind nested matviews",
            |s| {
                mk_table(s, "t1");
                mk_matview(s, "mv1", &["t1"]);
                mk_matview(s, "r", &["mv1"]);
                remove_table_entry(s, "t1");
            },
            |s| mk_table(s, "t1"),
        ),
        (
            "base table removed behind nested views",
            |s| {
                mk_table(s, "t1");
                put_view(s, "v1", "t1", "SELECT a FROM t1");
                put_view(s, "r", "v1", "SELECT a FROM v1");
                remove_table_entry(s, "t1");
            },
            |s| mk_table(s, "t1"),
        ),
        (
            "matview body references a view that vanished",
            |s| {
                mk_table(s, "t1");
                put_view(s, "v", "t1", "SELECT a FROM t1");
                mk_matview(s, "r", &["v"]);
                write(s, |t| {
                    let mut v = t.open_table(crate::catalog::VIEWS_TABLE)?;
                    v.remove("v")?;
                    Ok(())
                })
                .expect("remove view");
            },
            |s| put_view(s, "v", "t_other", "SELECT a FROM t_other"),
        ),
        (
            "view registered as table too",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "r");
                put_view(s, "r", "t1", "SELECT a FROM t1");
            },
            bump_t1,
        ),
        (
            "table definition undecodable",
            |s| {
                write(s, |t| {
                    let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
                    c.insert("r", [0xffu8, 0, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage table");
            },
            |s| {
                write(s, |t| {
                    let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
                    c.insert("r", [0xfeu8, 0, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage table");
            },
        ),
        (
            "table definition undecodable behind a view",
            |s| {
                write(s, |t| {
                    let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
                    c.insert("t1", [0xffu8, 0, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage table");
                put_view(s, "r", "t1", "SELECT a FROM t1");
            },
            |s| {
                write(s, |t| {
                    let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
                    c.insert("t1", [0xfeu8, 0, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage table");
            },
        ),
        (
            "table definition references a missing enum type",
            |s| {
                let def = s
                    .create_enum_type("mood", vec!["a".to_string(), "b".to_string()])
                    .expect("enum");
                s.create_table(&TableSchema::new(
                    "r",
                    vec![ColumnDef::new("m", ColumnType::Enum(def), true)],
                ))
                .expect("table");
                write(s, |t| {
                    let mut e = t.open_table(crate::catalog::ENUM_TYPES_TABLE)?;
                    e.remove("mood")?;
                    Ok(())
                })
                .expect("drop enum row");
            },
            |s| {
                write(s, |t| {
                    let mut c = t.open_table(crate::catalog::CATALOG_TABLE)?;
                    c.insert("r", [0xfeu8, 0, 0, 0].as_slice())?;
                    Ok(())
                })
                .expect("garbage table");
            },
        ),
        (
            "view base relation differs from body",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                put_view(s, "r", "t1", "SELECT a FROM t2");
            },
            bump_t1,
        ),
        (
            "view base relation differs from body: a table only the body reads",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                put_view(s, "r", "t1", "SELECT a FROM t2");
            },
            bump_t2,
        ),
        (
            "matview dependency list differs from body: a table only the body reads",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                mk_table(s, "t3");
                mk_matview_with_body(
                    s,
                    "r",
                    &["t1", "t3"],
                    "SELECT t1.a FROM t1 JOIN t2 ON t1.a = t2.a LIMIT 100",
                );
            },
            bump_t2,
        ),
        (
            "matview dependency list differs from body: a table only the list names",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                mk_table(s, "t3");
                mk_matview_with_body(
                    s,
                    "r",
                    &["t1", "t3"],
                    "SELECT t1.a FROM t1 JOIN t2 ON t1.a = t2.a LIMIT 100",
                );
            },
            bump_t3,
        ),
        (
            "matview dependency list differs from body",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                mk_table(s, "t3");
                mk_matview_with_body(
                    s,
                    "r",
                    &["t1", "t3"],
                    "SELECT t1.a FROM t1 JOIN t2 ON t1.a = t2.a LIMIT 100",
                );
            },
            bump_t1,
        ),
        (
            "matview dependency list has an extra table",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                mk_matview_with_body(s, "r", &["t1", "t2"], "SELECT a FROM t1");
            },
            |s| {
                s.alter_table_add_column("t2", ColumnDef::new("zz", ColumnType::Text, true))
                    .expect("alter t2");
            },
        ),
        (
            "view alias count exceeds the body columns",
            |s| {
                mk_table(s, "t1");
                put_view_full(
                    s,
                    "r",
                    "t1",
                    "SELECT a FROM t1",
                    &["x", "y"],
                    crate::catalog::ViewCheckOption::None,
                );
            },
            bump_t1,
        ),
        (
            "view duplicate aliases",
            |s| {
                mk_table(s, "t1");
                put_view_full(
                    s,
                    "r",
                    "t1",
                    "SELECT a, b FROM t1",
                    &["x", "x"],
                    crate::catalog::ViewCheckOption::None,
                );
            },
            bump_t1,
        ),
        (
            "view alias is not an identifier",
            |s| {
                mk_table(s, "t1");
                put_view_full(
                    s,
                    "r",
                    "t1",
                    "SELECT a FROM t1",
                    &["1 bad"],
                    crate::catalog::ViewCheckOption::None,
                );
            },
            bump_t1,
        ),
        (
            "check option on a buffered body",
            |s| {
                mk_table(s, "t1");
                put_view_full(
                    s,
                    "r",
                    "t1",
                    "SELECT a FROM t1 LIMIT 10",
                    &[],
                    crate::catalog::ViewCheckOption::Local,
                );
            },
            bump_t1,
        ),
        (
            "matview alias count exceeds the columns",
            |s| {
                mk_table(s, "t1");
                mk_matview_shaped(s, "r", &["t1"], "SELECT a FROM t1", &["x", "y"], &["a"]);
            },
            bump_t1,
        ),
        (
            "matview column count differs from the body projection",
            |s| {
                mk_table(s, "t1");
                mk_matview_shaped(s, "r", &["t1"], "SELECT a FROM t1", &[], &["a", "b"]);
            },
            bump_t1,
        ),
        (
            "matview column name differs from its alias",
            |s| {
                mk_table(s, "t1");
                mk_matview_shaped(s, "r", &["t1"], "SELECT a FROM t1", &["x"], &["a"]);
            },
            bump_t1,
        ),
        (
            "lateral view body without an outer LIMIT",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                put_view(s, "r", "t1", LATERAL_BODY);
            },
            bump_t1,
        ),
        (
            "lateral view body without an outer LIMIT behind a matview",
            |s| {
                mk_table(s, "t1");
                mk_table(s, "t2");
                put_view(s, "v", "t1", LATERAL_BODY);
                mk_matview(s, "r", &["v"]);
            },
            bump_t1,
        ),
    ];
    for (label, setup, change) in cases {
        let (_g, s) = open(&format!("priv-held-semantic-{}", label.replace(' ', "-")));
        setup(&s);
        let before = held(&s, &["r"]).unwrap_or_else(|e| panic!("{label}: before: {e:?}"));
        change(&s);
        let after = held(&s, &["r"]).unwrap_or_else(|e| panic!("{label}: after: {e:?}"));
        assert_ne!(before, after, "{label}: the change must be detected");
    }
}

/// 構文として読めない保存本文の matview は `CorruptSchema`（参照名を抽出できても指紋を作らない）。
#[test]
fn held_cursor_closure_rejects_syntactically_invalid_matview_body() {
    let (_g, s) = open("priv-held-badsyntax");
    mk_table(&s, "t1");
    mk_matview_with_body(&s, "mv_syn", &["t1"], "SELECT FROM FROM t1 WHERE");
    assert!(matches!(
        held(&s, &["mv_syn"]),
        Err(CatalogError::CorruptSchema(_))
    ));
    assert!(portal(&s, &["mv_syn"]).is_ok());
}

/// 循環検出（Kahn の方式）の単体: 鎖・菱形・表への依存は循環ではなく、自己ループ・相互・長い輪は循環。
/// 長い鎖でも辺の数に比例して終わる（二次時間にしない）。
#[test]
fn dependency_cycle_detection_distinguishes_diamonds_from_cycles() {
    let e = |n: &str, d: &[&str]| (n.to_string(), d.iter().map(|x| x.to_string()).collect());
    assert!(!has_dependency_cycle(Vec::new()));
    assert!(!has_dependency_cycle(vec![
        e("a", &["t"]),
        e("b", &["a", "t"])
    ]));
    assert!(!has_dependency_cycle(vec![
        e("top", &["l", "r"]),
        e("l", &["base"]),
        e("r", &["base"]),
        e("base", &["t"]),
    ]));
    assert!(has_dependency_cycle(vec![e("a", &["a"])]));
    assert!(has_dependency_cycle(vec![e("a", &["b"]), e("b", &["a"])]));
    assert!(has_dependency_cycle(vec![
        e("top", &["x"]),
        e("x", &["y"]),
        e("y", &["x", "t"]),
    ]));
    let n = 20_000;
    let chain: Vec<(String, Vec<String>)> = (0..n)
        .map(|i| (format!("n{i}"), vec![format!("n{}", i + 1)]))
        .collect();
    assert!(!has_dependency_cycle(chain.clone()));
    let mut ring = chain;
    ring.push((format!("n{n}"), vec!["n0".to_string()]));
    assert!(has_dependency_cycle(ring));
}

/// 作成時に受理される形（列別名つきのビュー・matview、列名を明示した本文、`CHECK OPTION` つきの単純形ビュー）の
/// 保存済み定義は、再検証でも受理される（誤拒否の確認）。
#[test]
fn held_cursor_closure_accepts_aliased_and_checked_definitions() {
    let (_g, s) = open("priv-held-aliased-ok");
    mk_table(&s, "t1");
    put_view_full(
        &s,
        "v_al",
        "t1",
        "SELECT a, b FROM t1",
        &["x"],
        crate::catalog::ViewCheckOption::None,
    );
    put_view_full(
        &s,
        "v_all",
        "t1",
        "SELECT a, b FROM t1",
        &["x", "y"],
        crate::catalog::ViewCheckOption::None,
    );
    put_view_full(
        &s,
        "v_chk",
        "t1",
        "SELECT a FROM t1 WHERE a = 'x'",
        &[],
        crate::catalog::ViewCheckOption::Cascaded,
    );
    put_view_full(
        &s,
        "v_lim",
        "t1",
        "SELECT a FROM t1 LIMIT 10",
        &["x"],
        crate::catalog::ViewCheckOption::None,
    );
    mk_matview_shaped(
        &s,
        "m_al",
        &["t1"],
        "SELECT a, b FROM t1",
        &["x"],
        &["x", "b"],
    );
    mk_matview_shaped(&s, "m_star", &["t1"], "SELECT * FROM t1", &[], &["a", "b"]);
    for root in ["v_al", "v_all", "v_chk", "v_lim", "m_al", "m_star"] {
        held(&s, &[root]).unwrap_or_else(|e| panic!("{root}: {e:?}"));
    }
}

/// 作成できる LATERAL ビュー（外側に `LIMIT` つき）の保存済み定義は、参照時と同じ解決を通り、閉包は内側の表まで届く。
#[test]
fn held_cursor_closure_accepts_a_creatable_lateral_view() {
    let (_g, s) = open("priv-held-lateral-ok");
    mk_table(&s, "t1");
    mk_table(&s, "t2");
    put_view(&s, "r", "t1", &format!("{LATERAL_BODY} LIMIT 100"));
    let ids = held(&s, &["r"]).expect("lateral view");
    for n in ["r", "t1", "t2"] {
        assert!(ids.iter().any(|(k, _)| k == n), "{n} missing: {ids:?}");
    }
}

/// 宣言後に基底の表を取り除くと、指紋は `Missing` へ変わって食い違う（実在の検査を閉包に持たせなくても、宣言後の
/// `DROP` はバイト列の差として検知できる）。ビューを経由する場合も、matview の下のビューの基底でも同じ。
#[test]
fn held_cursor_closure_detects_a_base_removed_after_declaration() {
    let (_g, s) = open("priv-held-drop-after");
    mk_table(&s, "t1");
    put_view(&s, "v", "t1", "SELECT a FROM t1");
    mk_matview(&s, "mv", &["v"]);
    for root in ["v", "mv"] {
        let before = held(&s, &[root]).expect("before");
        assert!(before
            .iter()
            .any(|(k, i)| k == "t1" && !matches!(i, RelationIdentity::Missing)));
        remove_table_entry(&s, "t1");
        let after = held(&s, &[root]).expect("after");
        assert!(after
            .iter()
            .any(|(k, i)| k == "t1" && matches!(i, RelationIdentity::Missing)));
        assert_ne!(before, after, "{root}");
        // 次の根のために戻す（版・定義が違えば別の指紋）。
        mk_table(&s, "t1");
        assert_ne!(after, held(&s, &[root]).expect("recreated"), "{root}");
    }
}

/// 参照先を `DROP` してから同じキー・同じ定義で作り直すと、格納バイト列は同じでも、作成時に払い出す新しい版の差で
/// 指紋が食い違う（Issue #3581。表・ビュー・matview の各種別。ADR D4 の作成ごとの識別子の役割を版が受け持つ）。
#[test]
fn fingerprint_detects_drop_and_recreate_with_the_same_definition() {
    use crate::catalog::privilege::relation_definition_fingerprint_in_txn;
    let (_g, s) = open("priv-fp-recreate");
    let fp = |s: &Storage, root: &str| {
        use redb::ReadableDatabase;
        let rt = s.db().begin_read().expect("read");
        relation_definition_fingerprint_in_txn(&rt, &[root.to_string()]).expect("fp")
    };
    mk_table(&s, "t1");
    s.create_view("v", "t1", "SELECT a FROM t1").expect("view");
    mk_matview(&s, "m", &["t1"]);
    let (fv, fm, ft) = (fp(&s, "v"), fp(&s, "m"), fp(&s, "t1"));
    s.drop_view("v").expect("drop view");
    s.create_view("v", "t1", "SELECT a FROM t1")
        .expect("recreate view");
    assert_ne!(fv, fp(&s, "v"), "view");
    s.drop_materialized_view("m").expect("drop matview");
    mk_matview(&s, "m", &["t1"]);
    assert_ne!(fm, fp(&s, "m"), "matview");
    // 表は依存するビュー・matview があると DROP できないため、先に取り除く。
    s.drop_view("v").expect("drop view");
    s.drop_materialized_view("m").expect("drop matview");
    s.drop_table("t1").expect("drop table");
    mk_table(&s, "t1");
    assert_ne!(ft, fp(&s, "t1"), "table");
}

/// `populated` の正規化は、復号できた定義の格納バイト列から該当バイトだけを落とす。作成時の検証には通らない保存値
/// （重複した基底表名・識別子でない別名）でも指紋が取れ、`populated` の差では変わらず、ほかの差では変わる。
#[test]
fn fingerprint_normalizes_populated_without_the_creation_time_validation() {
    use crate::catalog::privilege::relation_definition_fingerprint_in_txn;
    // 正規化の結果は、`populated` を偽にした定義の作成時の符号化と一致する（格納形式の位置の前提を固定する）。
    let mut def = MaterializedViewDef {
        name: "m".to_string(),
        base_relations: vec!["t1".to_string()],
        body_sql: "SELECT a FROM t1".to_string(),
        column_aliases: vec!["x".to_string()],
        columns: vec![ColumnDef::new("x", ColumnType::Text, true)],
        populated: true,
    };
    let on = crate::catalog::materialized::encode_materialized_view_def(&def).expect("encode");
    def.populated = false;
    let off = crate::catalog::materialized::encode_materialized_view_def(&def).expect("encode");
    assert_ne!(on, off);
    assert_eq!(
        normalize_materialized_definition(on.clone()).expect("normalize"),
        off
    );

    let (_g, s) = open("priv-fp-populated");
    mk_table(&s, "t1");
    mk_table(&s, "tx");
    mk_matview_shaped(&s, "r", &["t1", "tx"], "SELECT a FROM t1", &["zz"], &["a"]);
    // 復号はできるが作成時の検証には通らない形へ書き換える（基底表名の重複・識別子でない別名）。
    let mut bytes = {
        use redb::ReadableDatabase;
        let rt = s.db().begin_read().expect("read");
        let t = redb::ReadTransaction::open_table(
            &rt,
            crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE,
        )
        .expect("table");
        let v = t.get("r").expect("get").expect("row");
        v.value().to_vec()
    };
    let replace = |b: &mut Vec<u8>, from: &[u8], to: &[u8]| {
        let at = b
            .windows(from.len())
            .position(|w| w == from)
            .expect("pattern present");
        b[at..at + to.len()].copy_from_slice(to);
    };
    replace(&mut bytes, b"tx", b"t1");
    replace(&mut bytes, b"zz", b"1 ");
    let put = |s: &Storage, b: &[u8]| {
        write(s, |t| {
            let mut m = t.open_table(crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE)?;
            m.insert("r", b)?;
            Ok(())
        })
        .expect("put");
    };
    put(&s, &bytes);
    let fp = |s: &Storage| {
        use redb::ReadableDatabase;
        let rt = s.db().begin_read().expect("read");
        relation_definition_fingerprint_in_txn(&rt, &["r".to_string()]).expect("fingerprint")
    };
    let before = fp(&s);
    // `populated` だけを反転しても指紋は変わらない。
    let mut flipped = bytes.clone();
    flipped[1] ^= 1;
    put(&s, &flipped);
    assert_eq!(before, fp(&s));
    // 本文が読む表の定義を変えれば変わる。
    bump_t1(&s);
    assert_ne!(before, fp(&s));
}

/// 導入語としての `LATERAL` だけの本文は、無関係な表 `lateral`・`Lateral`・`LATERAL` の作成・変更・削除で指紋が変わらない
/// （導入語は relation ではない。FROM 句のパーサと同じ条件で判定する）。
#[test]
fn held_cursor_closure_ignores_unrelated_tables_named_like_the_lateral_keyword() {
    let (_g, s) = open("priv-held-lateral-intro");
    mk_table(&s, "t1");
    mk_table(&s, "t2");
    put_view(&s, "r", "t1", &format!("{LATERAL_BODY} LIMIT 100"));
    let before = held(&s, &["r"]).expect("before");
    assert!(!before
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("lateral")));
    for n in ["lateral", "Lateral", "LATERAL"] {
        mk_table(&s, n);
        assert_eq!(before, held(&s, &["r"]).expect("created"), "{n}");
        s.alter_table_add_column(n, ColumnDef::new("zz", ColumnType::Text, true))
            .expect("alter");
        assert_eq!(before, held(&s, &["r"]).expect("altered"), "{n}");
        remove_table_entry(&s, n);
        assert_eq!(before, held(&s, &["r"]).expect("removed"), "{n}");
    }
}

/// 実表 `lateral`・`Lateral`（relation 名の位置で、導入語の条件を満たさない）を読む LATERAL 本文は、元の綴りのまま
/// 依存先に入り、その表の変更で指紋が変わる。
#[test]
fn held_cursor_closure_follows_tables_named_like_the_lateral_keyword() {
    for table in ["lateral", "Lateral"] {
        let (_g, s) = open(&format!("priv-held-lateral-table-{table}"));
        mk_table(&s, "t1");
        mk_table(&s, "t2");
        mk_table(&s, table);
        let body = format!(
            "SELECT d.a AS da, l.a AS la, t.b AS tb FROM t1 d, {table} l, LATERAL (SELECT b FROM t2 x WHERE x.b = d.b ORDER BY b LIMIT 2) t LIMIT 100"
        );
        put_view(&s, "r", "t1", &body);
        let before = held(&s, &["r"]).expect("closure");
        for n in ["r", "t1", "t2", table] {
            assert!(
                before.iter().any(|(k, _)| k == n),
                "{n} missing: {before:?}"
            );
        }
        s.alter_table_add_column(table, ColumnDef::new("zz", ColumnType::Text, true))
            .expect("alter");
        assert_ne!(before, held(&s, &["r"]).expect("after"), "{table}");
    }
}

/// ビュー `lateral` が自身（または `Lateral` を介して互い）を実表名の位置で読む LATERAL 本文は、循環として拒否される。
#[test]
fn held_cursor_closure_treats_views_named_like_the_lateral_keyword_as_cycles() {
    let body = |t: &str| {
        format!(
            "SELECT d.a AS da, l.a AS la, t.b AS tb FROM t1 d, {t} l, LATERAL (SELECT b FROM t2 x WHERE x.b = d.b ORDER BY b LIMIT 2) t LIMIT 100"
        )
    };
    let (_g, s) = open("priv-held-lateral-self");
    mk_table(&s, "t1");
    mk_table(&s, "t2");
    put_view(&s, "lateral", "t1", &body("lateral"));
    assert!(matches!(
        held(&s, &["lateral"]),
        Err(CatalogError::CorruptSchema(m)) if m.contains("cyclic")
    ));
    let (_g2, s2) = open("priv-held-lateral-mutual");
    mk_table(&s2, "t1");
    mk_table(&s2, "t2");
    put_view(&s2, "lateral", "t1", &body("Lateral"));
    put_view(&s2, "Lateral", "t1", &body("lateral"));
    assert!(matches!(
        held(&s2, &["lateral"]),
        Err(CatalogError::CorruptSchema(m)) if m.contains("cyclic")
    ));
}

/// 位置走査 `search_path::resolved_relation_names`（RLS の判定と同じ。`relation_name::relation_positions` に基づく）に、
/// LATERAL の実表名の走査（`lateral_table_names_in_body`）を足した和集合が、保存済み本文の依存先として過不足なく列挙する形の表。
/// 余分（列名・式・別名・関数名・CTE 名）も取りこぼしも出ない。文脈キーワードと同名の引用表（`having`・`window`・
/// `offset`・`group`）の後ろのカンマ結合は、字句の段階では FROM 句の終端と区別できず、ビューとして作成できない
/// （実 SQL の `held_cursor_identity_reaches_tables_after_context_keyword_named_tables` で固定）。このためここでは、
/// それらの名前で余分が出ないことだけを確かめる。`"union" u, later z` のように集合演算子と同名の表の後ろのカンマ結合は、
/// この位置走査は取りこぼす（作成できる形）が、作成時と同じ構造検証が返す依存先との和集合（閉包）で届く。
#[test]
fn resolved_relation_names_enumerates_exactly_the_relation_positions() {
    let cases: Vec<(&str, Vec<&str>)> = vec![
        ("SELECT a FROM t1, \"union\" u LIMIT 5", vec!["t1", "union"]),
        ("SELECT a FROM t1, later z LIMIT 5", vec!["t1", "later"]),
        ("SELECT a FROM t1 a JOIN t2 b ON a.a = b.a JOIN t3 c ON b.a = c.a LEFT JOIN t4 ON true, t5 LIMIT 5", vec!["t1", "t2", "t3", "t4", "t5"]),
        ("SELECT a FROM t1 WHERE a IN (SELECT a FROM t2) AND EXISTS (SELECT 1 FROM t3 WHERE t3.a = t1.a) LIMIT 5", vec!["t1", "t2", "t3"]),
        ("SELECT d.a FROM (SELECT a FROM t2) d LIMIT 5", vec!["t2"]),
        ("SELECT EXTRACT(EPOCH FROM a), SUBSTRING(a FROM 1), TRIM(BOTH 'x' FROM a) FROM t1 WHERE a IS DISTINCT FROM 'x' LIMIT 5", vec!["t1"]),
        ("SELECT a FROM t1 AS x, t2 y LIMIT 5", vec!["t1", "t2"]),
        ("SELECT d.a FROM t1 d, LATERAL (SELECT b FROM t2 x WHERE x.b = d.b ORDER BY b LIMIT 2) t LIMIT 5", vec!["t1", "t2"]),
        ("SELECT d.a FROM t1 d, LATERAL unnest(d.arr) AS u(v) LIMIT 5", vec!["t1"]),
        ("SELECT d.a FROM t1 d JOIN lateral ON (d.a = lateral.a) JOIN LATERAL (SELECT b FROM t2 x WHERE x.b = d.b LIMIT 2) t ON true LIMIT 5", vec!["t1", "lateral", "t2"]),
        ("SELECT d.a FROM t1 d JOIN lateral USING (a) LIMIT 5", vec!["t1", "lateral"]),
        ("SELECT d.a FROM lateral JOIN t1 d ON (d.a = lateral.a) LIMIT 5", vec!["lateral", "t1"]),
        ("SELECT d.a FROM t1 d, lateral WHERE (d.a = lateral.a) LIMIT 5", vec!["t1", "lateral"]),
        ("SELECT d.a FROM t1 d, lateral, LATERAL (SELECT b FROM t2 x WHERE x.b = d.b LIMIT 2) t LIMIT 5", vec!["t1", "lateral", "t2"]),
    ];
    let mut mismatches = Vec::new();
    let union_of = |tokens: &[crate::sql::lexer::Token]| {
        let mut got = crate::sql::search_path::resolved_relation_names(tokens);
        got.extend(crate::sql::allowlist::lateral_table_names_in_body(tokens));
        got.sort();
        got.dedup();
        got
    };
    for kw in ["having", "window", "offset", "group"] {
        let sql = format!("SELECT a FROM t1, \"{kw}\" k, t9 LIMIT 5");
        let tokens = crate::sql::lexer::tokenize(&sql).expect("tokenize");
        let got = union_of(&tokens);
        if let Some(extra) = got.iter().find(|n| !["t1", kw, "t9"].contains(&n.as_str())) {
            mismatches.push(format!("{sql}: extra {extra}"));
        }
    }
    for (sql, expected) in cases {
        let tokens = crate::sql::lexer::tokenize(sql).expect("tokenize");
        let got = union_of(&tokens);
        let mut want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
        want.sort();
        if got != want {
            mismatches.push(format!("{sql}\n   got  {got:?}\n   want {want:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
