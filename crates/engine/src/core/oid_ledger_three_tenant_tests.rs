//! OID 台帳の越境を 3 テナントで固定する単体テスト（Issue #4383・ADR D4 の R1・R2・R4・R5）。
//!
//! テナント名は redb のキー順で A を B と C で挟む。A の範囲走査や点引きが隣のスコープへ
//! はみ出せば、構造検査や復号の失敗として現れる。カタログを通した越境は #3348 の対象。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use super::EngineCore;
use crate::catalog::oid_ledger::{
    lookup_object_in_txn, lookup_oid_in_txn, scan_reverse_in_txn, OidObjectKind, MAX_REVERSE_SCAN,
    OID_LEDGER_FORWARD_TABLE, OID_LEDGER_REVERSE_TABLE, REVERSE_SCAN_VISITED, TENANT_OID_MAX,
    TENANT_OID_MIN,
};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::sql::transaction::SessionTransaction;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::ReadableDatabase;

/// A のスコープは B と C のスコープの間に並ぶ。
const A: &str = "tenant-m";
const B: &str = "tenant-a";
const C: &str = "tenant-z";
const BODY: &str = "RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$";

type Rows = Vec<(u32, OidObjectKind, String)>;
/// 払い出し器の `(next, ceiling, pending_demand)`。
type AllocState = Option<(u32, u32, u32)>;
/// `scenario` の結果: A の名前対応・払い出し器の状態・最後に作った表の OID。
type Outcome = (BTreeMap<String, u32>, AllocState, u32);

fn open_core(path: &Path) -> EngineCore {
    EngineCore::from_storage(
        Storage::open(path).expect("open storage"),
        Box::new(CpuScalarProvider),
    )
}

fn new_core(tag: &str) -> (EngineCore, std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(tag);
    let guard = CleanupGuard(path.clone());
    (open_core(&path), path, guard)
}

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn session() -> SessionState {
    let mut s = SessionState::default();
    s.allow_ddl();
    s
}

fn run(core: &EngineCore, tenant: &str, sql: &str) {
    let mut s = session();
    if let Err(e) = core.execute_sql_in_session(&ctx(tenant), &mut s, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

fn run_all(core: &EngineCore, tenant: &str, sqls: &[&str]) {
    for sql in sqls {
        run(core, tenant, sql);
    }
}

fn code(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let mut s = session();
    core.execute_sql_in_session(&ctx(tenant), &mut s, sql)
        .expect_err(sql)
        .wire_code()
        .to_string()
}

/// 明示 Tx の中の 1 文。
fn txn_run<'e>(
    core: &'e EngineCore,
    tenant: &str,
    s: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    sql: &str,
) {
    if let Err(e) = core.execute_sql_in_txn(&ctx(tenant), s, txn, sql) {
        panic!("{sql} must succeed: {} {e}", e.wire_code());
    }
}

fn ledger(core: &EngineCore, scope: &str) -> Rows {
    let r = core.storage.db().begin_read().expect("read");
    scan_reverse_in_txn(&r, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn ledger_in_txn(txn: &SessionTransaction<'_>, scope: &str) -> Rows {
    let w = txn.write_txn().expect("writer");
    scan_reverse_in_txn(w, scope, TENANT_OID_MIN, TENANT_OID_MAX, MAX_REVERSE_SCAN).expect("scan")
}

fn state(core: &EngineCore, scope: &str) -> AllocState {
    core.storage.oid_allocator().state_for_test(scope)
}

fn max_oid(rows: &Rows) -> u32 {
    rows.iter().map(|r| r.0).max().expect("rows")
}

/// 台帳を `種別:SCHEMA 名.名前 -> OID` に直す（内部 ID は全テナント共有のため名前へ置き換える）。
/// 従属物は親の名前で表す。
fn named(core: &EngineCore, scope: &str) -> BTreeMap<String, u32> {
    let names = {
        let r = core.storage.db().begin_read().expect("read");
        crate::catalog::namespace::schema_names_for_tenant_in_txn(&r, scope).expect("names")
    };
    let norm = |key: &str| -> String {
        let name_of = |id: &str| names[&id.parse::<u64>().expect("id")].clone();
        match key.strip_prefix('#') {
            Some(r) => match r.split_once('.') {
                Some((id, rest)) => format!("{}.{rest}", name_of(id)),
                // SCHEMA 自体の鍵は `#<id>`。
                None => name_of(r),
            },
            None => key.to_string(),
        }
    };
    let order = |k: OidObjectKind| match k {
        OidObjectKind::RowType => 1,
        OidObjectKind::ArrayType => 2,
        OidObjectKind::Constraint | OidObjectKind::ColumnDefault => 3,
        _ => 0,
    };
    let mut sorted = ledger(core, scope);
    sorted.sort_by_key(|r| (order(r.1), r.0));
    let mut by_oid: HashMap<u32, String> = HashMap::new();
    let mut out = BTreeMap::new();
    for (oid, kind, key) in sorted {
        let name = if order(kind) == 0 {
            norm(&key)
        } else {
            let (parent, rest) = key.split_at(10);
            let p = by_oid[&parent.parse::<u32>().expect("parent oid")].clone();
            format!("{p}{rest}")
        };
        let full = format!("{kind:?}:{name}");
        by_oid.insert(oid, full.clone());
        assert!(out.insert(full, oid).is_none(), "duplicate name");
    }
    out
}

/// 逆引きと正引きが 1 対 1 で、値が重複せず範囲内であること。
fn assert_consistent(core: &EngineCore, scope: &str) {
    let rows = ledger(core, scope);
    let r = core.storage.db().begin_read().expect("read");
    let mut seen = BTreeSet::new();
    for (oid, kind, key) in &rows {
        assert!(seen.insert(*oid), "oid reused in {scope}");
        assert!((TENANT_OID_MIN..=TENANT_OID_MAX).contains(oid));
        assert_eq!(
            lookup_oid_in_txn(&r, scope, *kind, key).expect("lookup"),
            Some(*oid)
        );
        assert_eq!(
            lookup_object_in_txn(&r, scope, *oid).expect("reverse"),
            Some((*kind, key.clone()))
        );
    }
}

/// SCHEMA `sc` の下に主な種別のオブジェクトを作る。
fn populate_schema(core: &EngineCore, tenant: &str, sc: &str) {
    for sql in [
        format!("CREATE SCHEMA {sc}"),
        format!("CREATE TABLE {sc}.p (id INTEGER PRIMARY KEY)"),
        format!(
            "CREATE TABLE {sc}.t (id INTEGER PRIMARY KEY, a TEXT UNIQUE, \
             b INTEGER CHECK (b > 0), c INTEGER DEFAULT 5, n SERIAL, \
             pid INTEGER REFERENCES {sc}.p (id))"
        ),
        format!("CREATE VIEW {sc}.v AS SELECT id FROM {sc}.p"),
        format!("CREATE MATERIALIZED VIEW {sc}.m AS SELECT id FROM {sc}.p"),
        format!("CREATE TYPE {sc}.e AS ENUM ('x')"),
        format!("CREATE SEQUENCE {sc}.q"),
        format!("CREATE INDEX i ON {sc}.p (id)"),
        format!("CREATE FUNCTION {sc}.f() {BODY}"),
        format!("CREATE TRIGGER tg AFTER INSERT ON {sc}.t FOR EACH ROW EXECUTE FUNCTION {sc}.f()"),
        format!("CREATE POLICY sp ON {sc}.t FOR ALL USING (a = 'en')"),
        format!("CREATE TABLE {sc}.r1 (a TEXT)"),
    ] {
        run(core, tenant, &sql);
    }
}

/// B・C の操作（A と無関係な作成・改名・削除・巻き戻し）。`round` ごとに内容が変わる。
fn others(core: &EngineCore, round: u32) {
    for (tenant, tag) in [(B, "b"), (C, "c")] {
        match round {
            0 => {
                // 内部 ID の桁を A より先に進める。
                run_all(core, tenant, &["CREATE SCHEMA x1", "CREATE SCHEMA x2"]);
                populate_schema(core, tenant, "s");
                run(core, tenant, &format!("CREATE ROLE role_{tag}"));
                run(core, tenant, &format!("CREATE FUNCTION fn_{tag}() {BODY}"));
            }
            1 => {
                run_all(
                    core,
                    tenant,
                    &[
                        "ALTER TABLE s.r1 RENAME TO r2",
                        "ALTER TABLE s.r2 SET SCHEMA x1",
                        "ALTER SEQUENCE s.q RENAME TO q2",
                    ],
                );
                let mut s = session();
                let mut txn = core.new_session_transaction();
                txn_run(core, tenant, &mut s, &mut txn, "BEGIN");
                txn_run(core, tenant, &mut s, &mut txn, "CREATE TABLE s.g (a TEXT)");
                txn_run(core, tenant, &mut s, &mut txn, "SAVEPOINT sp");
                txn_run(core, tenant, &mut s, &mut txn, "CREATE SEQUENCE s.g2");
                txn_run(core, tenant, &mut s, &mut txn, "ROLLBACK TO sp");
                txn_run(core, tenant, &mut s, &mut txn, "ROLLBACK");
                assert!(!code(core, tenant, "CREATE TABLE s.p (id INTEGER)").is_empty());
            }
            2 => {
                run_all(
                    core,
                    tenant,
                    &[
                        "DROP TABLE s.t CASCADE",
                        &format!("DROP FUNCTION fn_{tag}"),
                        &format!("DROP ROLE role_{tag}"),
                        "DROP SCHEMA s CASCADE",
                    ],
                );
            }
            _ => run(core, tenant, &format!("CREATE TABLE x1.e{round} (a TEXT)")),
        }
    }
}

/// A の手順を流し、`with_others` なら B・C の操作を挟んで A の台帳と払い出し器が動かないことも確かめる。
fn scenario(core: &EngineCore, with_others: bool) -> Outcome {
    let mid = |round: u32| {
        if !with_others {
            return;
        }
        let before = (ledger(core, A), state(core, A));
        others(core, round);
        assert_eq!(before, (ledger(core, A), state(core, A)), "round {round}");
    };
    mid(0);
    populate_schema(core, A, "s");
    populate_schema(core, A, "u");
    run(core, A, "CREATE ROLE ra");
    run(core, A, &format!("CREATE FUNCTION fa() {BODY}"));
    mid(1);
    run_all(
        core,
        A,
        &[
            "ALTER TABLE s.r1 RENAME TO r2",
            "ALTER TABLE s.r2 SET SCHEMA u",
            "ALTER SEQUENCE s.q RENAME TO q2",
        ],
    );
    mid(2);
    let mut s = session();
    let mut txn = core.new_session_transaction();
    txn_run(core, A, &mut s, &mut txn, "BEGIN");
    txn_run(core, A, &mut s, &mut txn, "CREATE TABLE s.g (a TEXT)");
    txn_run(core, A, &mut s, &mut txn, "ALTER TABLE s.g RENAME TO g2");
    txn_run(core, A, &mut s, &mut txn, "ROLLBACK");
    let mut txn = core.new_session_transaction();
    txn_run(core, A, &mut s, &mut txn, "BEGIN");
    txn_run(core, A, &mut s, &mut txn, "SAVEPOINT sp");
    txn_run(core, A, &mut s, &mut txn, "CREATE SEQUENCE s.g3");
    txn_run(core, A, &mut s, &mut txn, "ROLLBACK TO sp");
    txn_run(core, A, &mut s, &mut txn, "COMMIT");
    assert!(!code(core, A, "CREATE TABLE s.p (id INTEGER)").is_empty());
    mid(3);
    run_all(
        core,
        A,
        &[
            "DROP TABLE s.t CASCADE",
            "DROP FUNCTION fa",
            "DROP ROLE ra",
            "ALTER SCHEMA u RENAME TO u2",
            "DROP SCHEMA u2 CASCADE",
        ],
    );
    mid(4);
    run(core, A, "CREATE TABLE s.z (a TEXT)");
    let z = ledger(core, A)
        .into_iter()
        .find(|r| r.1 == OidObjectKind::Table && r.2.ends_with(".z"))
        .expect("z")
        .0;
    (named(core, A), state(core, A), z)
}

#[test]
fn other_tenants_ddl_and_rollbacks_never_change_this_tenants_oids() {
    let (alone, _p1, _g1) = new_core("three-r1-alone");
    let (mixed, _p2, _g2) = new_core("three-r1-mixed");
    let a = scenario(&alone, false);
    let m = scenario(&mixed, true);
    assert_eq!(a, m);
    for scope in [A, B, C] {
        assert_consistent(&mixed, scope);
    }
    assert_consistent(&alone, A);
}

/// 3 テナントが同じ形の手順で、名前だけ違うオブジェクトを作る。
fn build_same_shape(core: &EngineCore, tenant: &str, x: &str) {
    run_all(
        core,
        tenant,
        &[
            "CREATE SCHEMA s",
            &format!("CREATE TABLE s.t{x} (a TEXT)"),
            &format!("CREATE SEQUENCE s.q{x}"),
        ],
    );
}

#[test]
fn equal_oid_values_in_other_tenants_never_resolve_from_this_tenant() {
    let (core, _p, _g) = new_core("three-r2");
    let tenants = [(A, "a"), (B, "b"), (C, "c")];
    for (t, x) in tenants {
        build_same_shape(&core, t, x);
    }
    let rows: Vec<Rows> = tenants.iter().map(|(t, _)| ledger(&core, t)).collect();
    // 前提: 3 テナントで OID の生の値が一致している。
    let values = |r: &Rows| r.iter().map(|x| x.0).collect::<Vec<_>>();
    assert_eq!(values(&rows[0]), values(&rows[1]));
    assert_eq!(values(&rows[0]), values(&rows[2]));
    assert!(!rows[0].is_empty());

    let r = core.storage.db().begin_read().expect("read");
    for (i, (me, _)) in tenants.iter().enumerate() {
        for (j, (other, _)) in tenants.iter().enumerate() {
            for (oid, kind, key) in &rows[j] {
                let got = lookup_object_in_txn(&r, me, *oid).expect("reverse");
                if i == j {
                    assert_eq!(got, Some((*kind, key.clone())));
                } else {
                    let mine = rows[i].iter().find(|x| x.0 == *oid).expect("same value");
                    assert_eq!(got, Some((mine.1, mine.2.clone())));
                    // 従属物の鍵は親の OID（テナント内の値）で表すため、値が等しければ鍵も等しい。
                    // 親のある鍵以外は、他テナントの鍵として自分のスコープに無いこと。
                    if !key.as_bytes()[0].is_ascii_digit() {
                        assert_ne!(mine.2, *key, "{me} resolved {other}'s key");
                        assert_eq!(lookup_oid_in_txn(&r, me, *kind, key).expect("fwd"), None);
                    }
                }
            }
        }
    }
    drop(r);

    // B だけが追加で作ったオブジェクトは、A・C から逆引きできない。
    let a_max = max_oid(&rows[0]);
    run(&core, B, "CREATE TABLE s.only_b (a TEXT)");
    let extra: Vec<u32> = ledger(&core, B)
        .into_iter()
        .map(|x| x.0)
        .filter(|v| *v > a_max)
        .collect();
    assert!(!extra.is_empty());
    let r = core.storage.db().begin_read().expect("read");
    for v in extra {
        for other in [A, C] {
            assert_eq!(lookup_object_in_txn(&r, other, v).expect("reverse"), None);
            assert!(!ledger(&core, other).iter().any(|x| x.0 == v));
        }
    }
}

#[test]
fn oids_stay_stable_across_restart_and_rename_and_are_never_reused_in_three_tenants() {
    let (core, path, _g) = new_core("three-r4");
    let tenants = [(A, "a"), (B, "b"), (C, "c")];
    let mut seen: HashMap<&str, BTreeSet<u32>> = HashMap::new();
    for (t, x) in tenants {
        build_same_shape(&core, t, x);
        run_all(
            &core,
            t,
            &[
                "CREATE TABLE s.t (a TEXT, n SERIAL)",
                "CREATE TABLE s.k (a TEXT)",
                "CREATE VIEW s.v AS SELECT a FROM s.k",
                "CREATE TABLE s.r1 (a TEXT)",
                "CREATE SCHEMA s2",
                &format!("CREATE FUNCTION s.f() {BODY}"),
                &format!("CREATE ROLE role_{x}"),
            ],
        );
        // 明示 Tx で作った未 commit の OID を読んでから巻き戻す。
        let mut s = session();
        let mut txn = core.new_session_transaction();
        txn_run(&core, t, &mut s, &mut txn, "BEGIN");
        txn_run(&core, t, &mut s, &mut txn, "CREATE TABLE s.gone (a TEXT)");
        let inside = ledger_in_txn(&txn, t);
        txn_run(&core, t, &mut s, &mut txn, "ROLLBACK");
        let set = seen.entry(t).or_default();
        set.extend(inside.iter().map(|r| r.0));
        set.extend(ledger(&core, t).iter().map(|r| r.0));
        run(&core, t, "DROP TABLE s.t CASCADE");
    }
    let before: Vec<Rows> = tenants.iter().map(|(t, _)| ledger(&core, t)).collect();
    drop(core);

    let core = open_core(&path);
    for (i, (t, _)) in tenants.iter().enumerate() {
        assert_eq!(ledger(&core, t), before[i], "{t} changed by restart");
        assert_consistent(&core, t);
    }

    // 改名・SET SCHEMA・SEQUENCE の改名で、値の集合は変わらない。
    let pairs = |rows: &Rows| {
        rows.iter()
            .map(|r| (r.0, r.1.to_code()))
            .collect::<BTreeSet<(u32, u8)>>()
    };
    for (i, (t, x)) in tenants.iter().enumerate() {
        let named_before = named(&core, t);
        run_all(
            &core,
            t,
            &[
                "ALTER TABLE s.r1 RENAME TO r2",
                "ALTER TABLE s.r2 SET SCHEMA s2",
                &format!("ALTER SEQUENCE s.q{x} RENAME TO qq"),
            ],
        );
        let after = ledger(&core, t);
        assert_eq!(pairs(&after), pairs(&before[i]), "{t} oids moved");
        // 改名・移動の後の鍵で、同じ対象が同じ OID のまま引ける（同種の別対象との入れ替わりを許さない）。
        let named_after = named(&core, t);
        for (old, new) in [
            ("Table:s.r1".to_string(), "Table:s2.r2".to_string()),
            (format!("Sequence:s.q{x}"), "Sequence:s.qq".to_string()),
        ] {
            assert_eq!(
                named_before.get(&old).expect("old key"),
                named_after.get(&new).expect("new key"),
                "{t}: {old} -> {new}"
            );
        }
        let old = before[i]
            .iter()
            .find(|r| r.1 == OidObjectKind::Table && r.2.ends_with(".r1"))
            .expect("old r1");
        let r = core.storage.db().begin_read().expect("read");
        assert_eq!(
            lookup_oid_in_txn(&r, t, old.1, &old.2).expect("lookup"),
            None
        );
    }
    drop(core);

    let core = open_core(&path);
    for (t, _) in tenants {
        let old_t = before[tenants.iter().position(|x| x.0 == t).expect("idx")].clone();
        let floor = *seen[t].iter().max().expect("seen");
        run(&core, t, "CREATE TABLE s.t (a TEXT, n SERIAL)");
        let rows = ledger(&core, t);
        let fresh: Vec<&(u32, OidObjectKind, String)> = rows
            .iter()
            .filter(|r| !old_t.iter().any(|o| o.0 == r.0))
            .collect();
        assert!(!fresh.is_empty());
        // 作った表と従属物（行型・配列型・既定値）が全部新規の行として現れる。
        assert!(fresh
            .iter()
            .any(|r| r.1 == OidObjectKind::Table && r.2.ends_with(".t")));
        assert!(fresh.len() >= 3, "{t}: table and dependents expected");
        assert!(
            fresh.iter().all(|r| r.0 > floor),
            "{t} reused a value at or below {floor}"
        );
        assert_consistent(&core, t);
    }
}

/// 他スコープ（B・C・A の隣の擬似スコープ）へ、復号できない行を A の範囲の両側を含む OID で植える。
fn plant_foreign_rows(core: &EngineCore, a_rows: &Rows) {
    let mut oids: Vec<u32> = a_rows.iter().map(|r| r.0).collect();
    oids.extend([TENANT_OID_MIN, TENANT_OID_MIN + 1, TENANT_OID_MAX]);
    let w = core.storage.begin_write_txn().expect("txn");
    {
        let mut fwd = w.open_table(OID_LEDGER_FORWARD_TABLE).expect("fwd");
        let mut rev = w.open_table(OID_LEDGER_REVERSE_TABLE).expect("rev");
        for scope in [B, C, "tenant-l", "tenant-m\0"] {
            for (n, oid) in oids.iter().enumerate() {
                rev.insert((scope, u64::from(*oid)), &[0xffu8, 0xff][..])
                    .expect("rev insert");
                fwd.insert(
                    (scope, 1u8, format!("planted-{n}").as_str()),
                    &[0xffu8, 0xff][..],
                )
                .expect("fwd insert");
            }
        }
    }
    crate::recovery::commit_boundary::commit(w).expect("commit");
}

/// A の逆引きの走査件数（`limit` の境界で厳密に測る）と点引きの結果。
fn probe(core: &EngineCore) -> (usize, Vec<Option<(OidObjectKind, String)>>) {
    let rows = ledger(core, A);
    let n = rows.len();
    let r = core.storage.db().begin_read().expect("read");
    // 実際に訪問したキー数が A の行数と一致する（他テナントのキーを読んで捨てる実装なら増える）。
    REVERSE_SCAN_VISITED.with(|c| c.set(0));
    assert!(scan_reverse_in_txn(&r, A, TENANT_OID_MIN, TENANT_OID_MAX, n).is_ok());
    assert_eq!(REVERSE_SCAN_VISITED.with(|c| c.get()), n, "visited keys");
    assert!(scan_reverse_in_txn(&r, A, TENANT_OID_MIN, TENANT_OID_MAX, n - 1).is_err());
    let points = rows
        .iter()
        .map(|x| lookup_object_in_txn(&r, A, x.0).expect("reverse"))
        .collect();
    (n, points)
}

#[test]
fn reverse_lookup_cost_is_independent_of_other_tenants_size() {
    let (core, _p, _g) = new_core("three-r5");
    populate_schema(&core, A, "s");
    build_same_shape(&core, B, "b");
    run(&core, C, "CREATE SCHEMA s");
    let small = probe(&core);
    assert!(small.0 > 0);

    // B・C を大きくしても、A の走査件数・点引きは変わらない。
    for t in [B, C] {
        for i in 0..40 {
            run(
                &core,
                t,
                &format!("CREATE TABLE s.big{i} (id INTEGER PRIMARY KEY, a TEXT UNIQUE)"),
            );
        }
        assert!(ledger(&core, t).len() > 100);
        assert!(ledger(&core, t).len() < MAX_REVERSE_SCAN);
    }
    let big = probe(&core);
    assert_eq!(small.0, big.0);
    assert_eq!(small.1, big.1);

    // 他スコープに復号できない行があっても、A の DDL・走査・点引きは成功する。
    plant_foreign_rows(&core, &ledger(&core, A));
    run_all(
        &core,
        A,
        &[
            "CREATE SCHEMA w",
            "CREATE TABLE w.a (id INTEGER PRIMARY KEY)",
            "ALTER TABLE w.a RENAME TO a2",
            "CREATE TABLE s.mv (a TEXT)",
            "ALTER TABLE s.mv SET SCHEMA w",
            "DROP TABLE w.a2",
        ],
    );
    let mut s = session();
    let mut txn = core.new_session_transaction();
    txn_run(&core, A, &mut s, &mut txn, "BEGIN");
    txn_run(&core, A, &mut s, &mut txn, "CREATE TABLE s.g (a TEXT)");
    txn_run(&core, A, &mut s, &mut txn, "ROLLBACK");
    run(&core, A, "DROP SCHEMA w CASCADE");
    let (n, points) = probe(&core);
    assert_eq!(n, small.0, "A's rows after the same shape");
    assert_eq!(points.len(), n);
    assert_consistent(&core, A);
}

// tracked: #3345, #3346
#[test]
fn catalog_reads_stay_rejected_with_three_tenants() {
    let (core, _p, _g) = new_core("three-catalog");
    for (t, x) in [(A, "a"), (B, "b"), (C, "c")] {
        build_same_shape(&core, t, x);
    }
    let b_oid = max_oid(&ledger(&core, B));
    let by_oid = format!("SELECT relname FROM pg_catalog.pg_class WHERE oid = {b_oid}");
    for t in [A, B, C] {
        for sql in [
            "SELECT * FROM pg_catalog.pg_class",
            "SELECT * FROM pg_catalog.pg_type",
            "SELECT * FROM information_schema.tables",
            by_oid.as_str(),
        ] {
            assert_eq!(code(&core, t, sql), "0A000", "{t}: {sql}");
        }
    }
}

#[test]
fn other_tenants_schema_ddl_never_moves_this_tenants_schema_oids() {
    let (core, _p, _g) = new_core("three-schema");
    run(&core, A, "CREATE SCHEMA s");
    let before = (ledger(&core, A), state(&core, A));
    for t in [B, C] {
        run_all(
            &core,
            t,
            &[
                "CREATE SCHEMA s",
                "ALTER SCHEMA s RENAME TO s2",
                "CREATE SCHEMA s",
                "DROP SCHEMA s2",
                "DROP SCHEMA s CASCADE",
                "CREATE SCHEMA s",
            ],
        );
        let mut s = session();
        let mut txn = core.new_session_transaction();
        txn_run(&core, t, &mut s, &mut txn, "BEGIN");
        txn_run(&core, t, &mut s, &mut txn, "CREATE SCHEMA gone");
        txn_run(&core, t, &mut s, &mut txn, "DROP SCHEMA s");
        txn_run(&core, t, &mut s, &mut txn, "ROLLBACK");
    }
    assert_eq!((ledger(&core, A), state(&core, A)), before);
    let previous = max_oid(&before.0);
    run(&core, A, "CREATE SCHEMA u");
    assert_eq!(max_oid(&ledger(&core, A)), previous + 1);
    for scope in [A, B, C] {
        assert_consistent(&core, scope);
    }
}
