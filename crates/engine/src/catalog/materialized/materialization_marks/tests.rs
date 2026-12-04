//! 実体化待ちの印（Issue #3939・TABLE-42 のポインタ）の Storage 水準の単体テスト。
//!
//! 鍵・値の形式、4 つの部品の比較つきの振る舞い（版の不一致で印に触れない）、ROLLBACK、3 テナントの独立、
//! 列挙、読み取り経路が印を参照しないこと、整合検査の分類・変更ログの経路を固定する。

use super::*;
use crate::catalog::materialized::{read_materialized_view_in, MaterializedViewDef};
use crate::catalog::{ColumnDef, ColumnType, Storage, TableSchema};
use crate::policy::PolicyContext;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use redb::{ReadableDatabase, TableDefinition, TableHandle};

fn open(label: &str) -> (CleanupGuard, Storage) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let s = Storage::open(&path).expect("open");
    prepare(&s);
    (guard, s)
}

fn prepare(s: &Storage) {
    s.create_table(&TableSchema::new(
        "base",
        vec![ColumnDef::new("a", ColumnType::Text, true)],
    ))
    .expect("base");
    s.create_materialized_view(&MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    })
    .expect("mv");
}

fn lineage(s: &Storage) -> MatviewLineage {
    let rt = s.db().begin_read().expect("read");
    read_lineage_in(&rt, "mv").expect("lineage").expect("def")
}

fn key(tenant: &str) -> ContextKey {
    ContextKey::from_context(
        &PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
            .expect("ctx"),
    )
}

fn public_only_key(tenant: &str) -> ContextKey {
    ContextKey::from_context(
        &PolicyContext::with_visibilities(tenant, [Visibility::Public]).expect("ctx"),
    )
}

fn tokyo() -> SessionTimeZone {
    SessionTimeZone::parse_setting("Asia/Tokyo").expect("tz")
}

fn txn_commit(s: &Storage, f: impl FnOnce(&redb::WriteTransaction)) {
    let txn = s.begin_write_txn().expect("txn");
    f(&txn);
    crate::recovery::commit_boundary::commit(txn).expect("commit");
}

fn stamp(s: &Storage, lin: MatviewLineage, k: &ContextKey) {
    txn_commit(s, |t| {
        stamp_pending_mark_in_txn(t, "mv", lin, k, &tokyo()).expect("stamp");
    });
}

/// 印の表の生の内容（表が無ければ `None`）。
type RawRow = (String, Vec<u8>, Vec<u8>);

fn raw(s: &Storage) -> Option<Vec<RawRow>> {
    let rt = s.db().begin_read().expect("read");
    let t = match redb::ReadTransaction::open_table(&rt, MATVIEW_MATERIALIZATION_MARKS_TABLE) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return None,
        Err(e) => panic!("{e}"),
    };
    let rows = t
        .iter()
        .expect("iter")
        .map(|r| {
            let (k, v) = r.expect("row");
            let (n, c) = k.value();
            (n.to_string(), c.to_vec(), v.value().to_vec())
        })
        .collect();
    Some(rows)
}

fn put_raw(s: &Storage, name: &str, ctx_part: &[u8], value: &[u8]) {
    let w = s.db().begin_write().expect("write");
    {
        let mut t = w
            .open_table(MATVIEW_MATERIALIZATION_MARKS_TABLE)
            .expect("table");
        t.insert((name, ctx_part), value).expect("insert");
    }
    w.commit().expect("commit");
}

fn decode_at(s: &Storage, lin: MatviewLineage, k: &ContextKey) -> Option<MaterializationMark> {
    let part = mark_context_part(lin.generation, k);
    raw(s)?
        .into_iter()
        .find(|(n, c, _)| n == "mv" && *c == part)
        .map(|(_, _, v)| decode_mark(&v).expect("decode"))
}

fn audit(s: &Storage) -> MarkAudit {
    let rt = s.db().begin_read().expect("read");
    audit_materialization_marks(&rt).expect("audit")
}

#[test]
fn value_codec_roundtrips_and_rejects_corruption() {
    let bytes = encode_mark(MarkState::Pending, 5, &tokyo());
    let m = decode_mark(&bytes).expect("decode");
    assert_eq!(m.state, MarkState::Pending);
    assert_eq!(m.version, 5);
    assert_eq!(m.time_zone.display(), "Asia/Tokyo");
    for cut in [0, 1, 2, 5, 9, 10, bytes.len() - 1] {
        assert!(
            matches!(
                decode_mark(&bytes[..cut]),
                Err(CatalogError::CorruptSchema(_))
            ),
            "cut {cut}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(decode_mark(&trailing).is_err());
    let mut bad = bytes.clone();
    bad[0] = 2;
    assert!(decode_mark(&bad).is_err());
    let mut bad = bytes.clone();
    bad[1] = 9;
    assert!(decode_mark(&bad).is_err());
    let mut bad = bytes.clone();
    bad[2..10].copy_from_slice(&0u64.to_le_bytes());
    assert!(decode_mark(&bad).is_err());
    let failed = encode_mark(MarkState::Failed, 1, &SessionTimeZone::utc());
    assert_eq!(decode_mark(&failed).expect("d").state, MarkState::Failed);
}

#[test]
fn key_orders_by_big_endian_generation_and_context_roundtrips() {
    let k = key("alice");
    assert!(mark_context_part(1, &k) < mark_context_part(2, &k));
    assert!(mark_context_part(255, &k) < mark_context_part(256, &k));
    let back = ContextKey::from_stored_bytes(k.as_bytes()).expect("ctx");
    assert_eq!(back, k);
    assert!(ContextKey::from_stored_bytes(&[]).is_none());
    assert!(ContextKey::from_stored_bytes(&[2, 3, b'a']).is_none());
    assert!(ContextKey::from_stored_bytes(&[1, 4, b'a']).is_none());
    let long = vec![1u8; 2 + usize::from(crate::storage::MAX_TENANT_ID_LEN) + 1];
    assert!(ContextKey::from_stored_bytes(&long).is_none());
}

#[test]
fn stamp_requires_matching_definition_and_never_writes_otherwise() {
    let (_g, s) = open("marks-stamp-guard");
    let lin = lineage(&s);
    let k = key("alice");
    let bad = [
        MatviewLineage {
            generation: lin.generation + 1,
            ..lin
        },
        MatviewLineage {
            version: lin.version + 1,
            ..lin
        },
        MatviewLineage {
            generation: 0,
            ..lin
        },
        MatviewLineage { version: 0, ..lin },
    ];
    for l in bad {
        let txn = s.begin_write_txn().expect("txn");
        assert!(stamp_pending_mark_in_txn(&txn, "mv", l, &k, &tokyo()).is_err());
        assert!(stamp_pending_mark_in_txn(&txn, "nope", lin, &k, &tokyo()).is_err());
        drop(txn);
    }
    assert!(raw(&s).is_none(), "失敗した立て方は表も作らない");
}

#[test]
fn stamp_overwrites_and_resets_failed_to_pending() {
    let (_g, s) = open("marks-restamp");
    let lin = lineage(&s);
    let k = key("alice");
    stamp(&s, lin, &k);
    txn_commit(&s, |t| {
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &k).expect("fail"),
            MarkCas::Applied
        );
    });
    assert_eq!(decode_at(&s, lin, &k).expect("m").state, MarkState::Failed);
    txn_commit(&s, |t| {
        stamp_pending_mark_in_txn(t, "mv", lin, &k, &SessionTimeZone::utc()).expect("restamp");
    });
    let m = decode_at(&s, lin, &k).expect("m");
    assert_eq!(m.state, MarkState::Pending);
    assert_eq!(m.time_zone.display(), "UTC");
}

#[test]
fn stamp_refuses_to_overwrite_a_newer_existing_version_but_replaces_corrupt_value() {
    let (_g, s) = open("marks-stale-stamp");
    let lin = lineage(&s);
    let k = key("alice");
    let part = mark_context_part(lin.generation, &k);
    put_raw(
        &s,
        "mv",
        &part,
        &encode_mark(MarkState::Pending, lin.version + 1, &tokyo()),
    );
    let before = raw(&s);
    let txn = s.begin_write_txn().expect("txn");
    assert!(stamp_pending_mark_in_txn(&txn, "mv", lin, &k, &tokyo()).is_err());
    drop(txn);
    assert_eq!(raw(&s), before);
    put_raw(&s, "mv", &part, b"garbage");
    stamp(&s, lin, &k);
    assert_eq!(decode_at(&s, lin, &k).expect("m").version, lin.version);
}

#[test]
fn version_mismatch_leaves_the_mark_untouched() {
    let (_g, s) = open("marks-mismatch");
    let lin = lineage(&s);
    let k = key("alice");
    stamp(&s, lin, &k);
    let before = raw(&s);
    let old = MatviewLineage {
        version: lin.version + 1,
        ..lin
    };
    txn_commit(&s, |t| {
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", old, &k).expect("rm"),
            MarkCas::VersionMismatch
        );
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", old, &k).expect("fail"),
            MarkCas::VersionMismatch
        );
    });
    assert_eq!(raw(&s), before);
}

#[test]
fn match_removes_or_fails_and_failed_is_idempotent_and_preserves_fields() {
    let (_g, s) = open("marks-apply");
    let lin = lineage(&s);
    let k = key("alice");
    stamp(&s, lin, &k);
    txn_commit(&s, |t| {
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &k).expect("f"),
            MarkCas::Applied
        );
    });
    let failed = raw(&s);
    let m = decode_at(&s, lin, &k).expect("m");
    assert_eq!((m.state, m.version), (MarkState::Failed, lin.version));
    assert_eq!(m.time_zone.display(), "Asia/Tokyo");
    txn_commit(&s, |t| {
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &k).expect("f2"),
            MarkCas::Applied
        );
    });
    assert_eq!(raw(&s), failed);
    txn_commit(&s, |t| {
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &k).expect("rm"),
            MarkCas::Applied
        );
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &k).expect("rm2"),
            MarkCas::Absent
        );
    });
    assert_eq!(raw(&s), Some(Vec::new()));
}

#[test]
fn removal_and_failure_do_not_create_the_table() {
    let (_g, s) = open("marks-no-table");
    let lin = lineage(&s);
    let k = key("alice");
    txn_commit(&s, |t| {
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &k).expect("rm"),
            MarkCas::Absent
        );
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &k).expect("f"),
            MarkCas::Absent
        );
    });
    assert!(raw(&s).is_none());
    let rt = s.db().begin_read().expect("read");
    let page = list_marks_page_in(&rt, "mv", lin.generation, None, 10).expect("list");
    assert!(page.entries.is_empty() && page.next.is_none());
    let exists = rt
        .list_tables()
        .expect("list")
        .any(|t| t.name() == MARKS_TABLE_NAME);
    assert!(!exists);
}

#[test]
fn undecodable_value_is_not_touched_by_cas_parts() {
    let (_g, s) = open("marks-corrupt-cas");
    let lin = lineage(&s);
    let k = key("alice");
    put_raw(&s, "mv", &mark_context_part(lin.generation, &k), b"junk");
    let before = raw(&s);
    let txn = s.begin_write_txn().expect("txn");
    assert!(remove_mark_if_matches_in_txn(&txn, "mv", lin, &k).is_err());
    assert!(mark_failed_if_matches_in_txn(&txn, "mv", lin, &k).is_err());
    drop(txn);
    assert_eq!(raw(&s), before);
}

#[test]
fn rollback_leaves_nothing_and_commit_keeps() {
    let (_g, s) = open("marks-rollback");
    let lin = lineage(&s);
    let k = key("alice");
    let txn = s.begin_write_txn().expect("txn");
    stamp_pending_mark_in_txn(&txn, "mv", lin, &k, &tokyo()).expect("stamp");
    drop(txn);
    assert!(raw(&s).is_none(), "巻き戻りで表も残らない");
    stamp(&s, lin, &k);
    let committed = raw(&s);
    let txn = s.begin_write_txn().expect("txn");
    remove_mark_if_matches_in_txn(&txn, "mv", lin, &k).expect("rm");
    drop(txn);
    assert_eq!(raw(&s), committed);
}

#[test]
fn three_tenants_are_independent_even_when_a_neighbour_is_corrupt() {
    let (_g, s) = open("marks-tenants");
    let lin = lineage(&s);
    let (a, b, c) = (key("alice"), key("bob"), key("carol"));
    for k in [&a, &b, &c] {
        stamp(&s, lin, k);
    }
    let snapshot = |s: &Storage, skip: &ContextKey| {
        let part = mark_context_part(lin.generation, skip);
        raw(s)
            .expect("table")
            .into_iter()
            .filter(|(_, c, _)| *c != part)
            .collect::<Vec<_>>()
    };
    let others = snapshot(&s, &a);
    txn_commit(&s, |t| {
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &a).expect("f"),
            MarkCas::Applied
        );
    });
    assert_eq!(snapshot(&s, &a), others);
    let others = snapshot(&s, &a);
    txn_commit(&s, |t| {
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &a).expect("rm"),
            MarkCas::Applied
        );
    });
    assert_eq!(snapshot(&s, &a).len(), 2);
    assert_eq!(snapshot(&s, &a), others);

    // bob の値を decode 不能にしても alice・carol の操作は成功する（他文脈の値を読まない）。
    put_raw(&s, "mv", &mark_context_part(lin.generation, &b), b"junk");
    let bob_before = snapshot(&s, &c);
    txn_commit(&s, |t| {
        stamp_pending_mark_in_txn(t, "mv", lin, &a, &tokyo()).expect("stamp a");
        assert_eq!(
            mark_failed_if_matches_in_txn(t, "mv", lin, &c).expect("f c"),
            MarkCas::Applied
        );
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &a).expect("rm a"),
            MarkCas::Applied
        );
    });
    let bob_after = snapshot(&s, &c);
    assert_eq!(bob_before, bob_after);

    // 可視性の集合だけが違う文脈は別の印。
    let pub_only = public_only_key("carol");
    assert_ne!(pub_only, c);
    stamp(&s, lin, &pub_only);
    txn_commit(&s, |t| {
        assert_eq!(
            remove_mark_if_matches_in_txn(t, "mv", lin, &pub_only).expect("rm"),
            MarkCas::Applied
        );
    });
    assert_eq!(decode_at(&s, lin, &c).expect("c").state, MarkState::Failed);
}

#[test]
fn listing_pages_without_gaps_and_isolates_generation_and_name() {
    let (_g, s) = open("marks-list");
    let lin = lineage(&s);
    for t in ["alice", "bob", "carol"] {
        stamp(&s, lin, &key(t));
    }
    // 別の世代・別の名前の行を混ぜる。
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation + 1, &key("zed")),
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    put_raw(
        &s,
        "mw",
        &mark_context_part(lin.generation, &key("zed")),
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    let rt = s.db().begin_read().expect("read");
    let mut seen = Vec::new();
    let mut cursor: Option<MarkCursor> = None;
    let mut pages = 0;
    loop {
        let page = list_marks_page_in(&rt, "mv", lin.generation, cursor.as_ref(), 1).expect("list");
        assert!(page.entries.len() <= 1);
        for e in page.entries {
            match e {
                ListedMark::Valid { context, .. } => seen.push(context),
                ListedMark::Undecodable => panic!("unexpected"),
            }
        }
        pages += 1;
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    let mut want = vec![key("alice"), key("bob"), key("carol")];
    want.sort();
    assert_eq!(seen, want);
    assert!(list_marks_page_in(&rt, "mv", lin.generation, None, 0).is_err());
    assert!(list_marks_page_in(&rt, "mv", 0, None, 1).is_err());
    let all = list_marks_page_in(&rt, "mv", lin.generation, None, usize::MAX).expect("list");
    assert_eq!(all.entries.len(), 3);
    assert!(all.next.is_none());
}

#[test]
fn listing_returns_undecodable_entries_without_stopping() {
    let (_g, s) = open("marks-list-corrupt");
    let lin = lineage(&s);
    stamp(&s, lin, &key("alice"));
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation, &key("bob")),
        b"x",
    );
    let mut short = lin.generation.to_be_bytes().to_vec();
    short.push(9);
    put_raw(
        &s,
        "mv",
        &short,
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    let rt = s.db().begin_read().expect("read");
    let page = list_marks_page_in(&rt, "mv", lin.generation, None, 10).expect("list");
    let bad = page
        .entries
        .iter()
        .filter(|e| matches!(e, ListedMark::Undecodable))
        .count();
    assert_eq!(page.entries.len(), 3);
    assert_eq!(bad, 2);
}

#[test]
fn reads_ignore_marks() {
    let (_g, s) = open("marks-read");
    let lin = lineage(&s);
    let ctx = PolicyContext::with_visibilities("alice", [Visibility::Public, Visibility::Private])
        .expect("ctx");
    let rt = s.db().begin_read().expect("read");
    let none = read_materialized_view_in(&rt, "mv", &ctx).expect("read");
    drop(rt);
    assert!(none.is_none());
    stamp(&s, lin, &key("alice"));
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation, &key("bob")),
        b"x",
    );
    let rt = s.db().begin_read().expect("read");
    assert!(read_materialized_view_in(&rt, "mv", &ctx)
        .expect("read")
        .is_none());
    drop(rt);

    s.replace_materialized_view_entities("mv", &[(ctx.clone(), Vec::new())], 10)
        .expect("fill");
    let rt = s.db().begin_read().expect("read");
    let with_mark = read_materialized_view_in(&rt, "mv", &ctx)
        .expect("read")
        .expect("entity");
    drop(rt);
    txn_commit(&s, |t| {
        remove_mark_if_matches_in_txn(t, "mv", lineage(&s), &key("alice")).expect("rm");
    });
    let rt = s.db().begin_read().expect("read");
    let without = read_materialized_view_in(&rt, "mv", &ctx)
        .expect("read")
        .expect("entity");
    assert_eq!(with_mark, without);
}

#[test]
fn audit_classifies_orphan_undecodable_and_ahead_marks() {
    let (_g, s) = open("marks-audit");
    let lin = lineage(&s);
    stamp(&s, lin, &key("alice"));
    let a = audit(&s);
    assert_eq!(
        (a.orphan, a.undecodable, a.ahead, a.unavailable),
        (0, 0, 0, 0)
    );

    let valid = encode_mark(MarkState::Pending, 1, &tokyo());
    // 孤児（定義なし）
    put_raw(&s, "gone", &mark_context_part(1, &key("alice")), &valid);
    // 値が壊れている・鍵が短い・世代 0・文脈の形式違い
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation, &key("bob")),
        b"x",
    );
    put_raw(&s, "mv", &[1, 2, 3], &valid);
    put_raw(&s, "mv", &mark_context_part(0, &key("carol")), &valid);
    let mut badctx = lin.generation.to_be_bytes().to_vec();
    badctx.extend_from_slice(&[7, 7, b'x']);
    put_raw(&s, "mv", &badctx, &valid);
    // 先行世代・同じ世代の先行版
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation + 1, &key("dave")),
        &valid,
    );
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin.generation, &key("erin")),
        &encode_mark(MarkState::Pending, lin.version + 1, &tokyo()),
    );
    let a = audit(&s);
    assert_eq!(a.orphan, 1);
    assert_eq!(a.undecodable, 4);
    assert_eq!(a.ahead, 2);
    assert_eq!(a.unavailable, 0);
}

#[test]
fn audit_does_not_report_older_generation_marks_and_reports_nothing_in_findings_text() {
    let (_g, s) = open("marks-audit-old");
    let lin = lineage(&s);
    // 世代 0 は払い出されないので、現行より古い世代として 0 でない世代は作れない。定義を作り直して世代を進める。
    stamp(&s, lin, &key("secret-tenant"));
    s.drop_materialized_view("mv").expect("drop");
    prepare_mv(&s);
    let lin2 = lineage(&s);
    assert!(lin2.generation > lin.generation);
    let a = audit(&s);
    assert_eq!((a.orphan, a.undecodable, a.ahead), (0, 0, 0));
    put_raw(
        &s,
        "mv",
        &mark_context_part(lin2.generation + 5, &key("secret-tenant")),
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    let report = s
        .verify_integrity(&crate::storage::IntegrityOptions::default())
        .expect("verify");
    assert_eq!(
        report.total(crate::storage::FindingKind::MaterializationMarkAheadOfDefinition),
        1
    );
    assert!(!report.is_consistent());
    let text = format!("{:?}", report.findings);
    assert!(!text.contains("secret-tenant"));
    assert!(text.contains(MARKS_TABLE_NAME));
}

fn prepare_mv(s: &Storage) {
    s.create_materialized_view(&MaterializedViewDef {
        name: "mv".to_string(),
        base_relations: vec!["base".to_string()],
        body_sql: "SELECT a FROM base".to_string(),
        column_aliases: Vec::new(),
        columns: vec![ColumnDef::new("a", ColumnType::Text, true)],
        populated: false,
    })
    .expect("mv");
}

#[test]
fn change_log_and_integrity_accept_the_marks_table() {
    let path = unique_db_path("marks-change-log");
    let _g = CleanupGuard(path.clone());
    let mut s = Storage::open(&path).expect("open");
    s.enable_change_log().expect("enable");
    prepare(&s);
    let lin = lineage(&s);
    stamp(&s, lin, &key("alice"));
    assert!(decode_at(&s, lin, &key("alice")).is_some());
    let report = s
        .verify_integrity(&crate::storage::IntegrityOptions::default())
        .expect("verify");
    assert!(report.is_consistent());
}

/// Issue #3940: 点読みは鍵（名前・世代・文脈）の印だけを返し、表が無い・印が無い・他文脈では `None`。
/// decode できない値は固定文言の `CorruptSchema`。表を作らない。
#[test]
fn read_mark_in_reads_only_the_exact_key() {
    let (_g, s) = open("marks-read-point");
    let lin = lineage(&s);
    let rt = s.db().begin_read().expect("read");
    assert!(read_mark_in(&rt, "mv", lin.generation, &key("alice"))
        .expect("read")
        .is_none());
    drop(rt);
    assert!(raw(&s).is_none(), "reading must not create the table");
    stamp(&s, lin, &key("alice"));
    let rt = s.db().begin_read().expect("read");
    let m = read_mark_in(&rt, "mv", lin.generation, &key("alice"))
        .expect("read")
        .expect("mark");
    assert_eq!(m.version, lin.version);
    assert_eq!(m.state, MarkState::Pending);
    assert!(read_mark_in(&rt, "mv", lin.generation, &key("bob"))
        .expect("read")
        .is_none());
    assert!(read_mark_in(&rt, "mv", lin.generation + 1, &key("alice"))
        .expect("read")
        .is_none());
    assert!(read_mark_in(&rt, "mv", 0, &key("alice")).is_err());
    drop(rt);
    txn_commit(&s, |t| {
        let mut table = t
            .open_table_logged(MATVIEW_MATERIALIZATION_MARKS_TABLE)
            .expect("table");
        let ctx = mark_context_part(lin.generation, &key("alice"));
        table
            .insert(("mv", ctx.as_slice()), [9u8, 9].as_slice())
            .expect("insert");
    });
    let rt = s.db().begin_read().expect("read");
    let err = read_mark_in(&rt, "mv", lin.generation, &key("alice")).expect_err("corrupt");
    assert!(
        matches!(err, CatalogError::CorruptSchema(m) if m == "materialization mark is corrupt")
    );
}

/// Issue #3946: 定義の無い印は、同じ（名前・世代）に decode できる掃除要求があれば孤児にしない。
/// 要求が壊れている・別の世代を指すときは孤児のまま。
#[test]
fn orphan_mark_is_covered_only_by_a_decodable_request_for_the_same_generation() {
    use crate::catalog::materialized::cleanup_requests::{
        record_cleanup_request_in_txn, CLEANUP_REQUESTS_TABLE_NAME,
    };
    let (_g, s) = open("marks-covered");
    let lin = lineage(&s);
    stamp(&s, lin, &key("alice"));
    txn_commit(&s, |t| {
        let mut table = t
            .open_table_logged(crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE)
            .expect("defs");
        table.remove("mv").expect("remove");
    });
    assert_eq!(audit(&s).orphan, 1);
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, "mv", lin.generation + 1).expect("other generation");
    });
    assert_eq!(audit(&s).orphan, 1, "another generation does not cover");
    txn_commit(&s, |t| {
        record_cleanup_request_in_txn(t, "mv", lin.generation).expect("record");
    });
    assert_eq!(audit(&s).orphan, 0);
    let def = TableDefinition::<(&str, &[u8]), &[u8]>::new(CLEANUP_REQUESTS_TABLE_NAME);
    let w = s.db().begin_write().expect("write");
    {
        let mut t = w.open_table(def).expect("table");
        t.insert(
            ("mv", lin.generation.to_be_bytes().as_slice()),
            [9u8].as_slice(),
        )
        .expect("corrupt");
    }
    w.commit().expect("commit");
    assert_eq!(audit(&s).orphan, 1, "a corrupt request does not cover");
}

/// 全表列挙（Issue #3942）: 複数の名前・世代・文脈を、ページをまたいで漏れ・重複なく鍵順に返す。
/// 再開位置の鍵が消されても続きから読め、壊れた鍵・値は `Undecodable` で列挙を止めない。
#[test]
fn list_all_pages_across_names_and_survives_removed_cursor_and_corruption() {
    let (_g, s) = open("marks-list-all");
    let lin = lineage(&s);
    for t in ["alice", "bob", "carol"] {
        stamp(&s, lin, &key(t));
    }
    // 別の名前・壊れた鍵（世代部が短い・世代 0）・壊れた値。
    put_raw(
        &s,
        "zz",
        &mark_context_part(7, &key("alice")),
        &encode_mark(MarkState::Failed, 3, &tokyo()),
    );
    put_raw(
        &s,
        "mv0",
        &[1, 2, 3],
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    put_raw(
        &s,
        "mv1",
        &mark_context_part(0, &key("bob")),
        &encode_mark(MarkState::Pending, 1, &tokyo()),
    );
    put_raw(&s, "mv2", &mark_context_part(1, &key("bob")), b"x");

    let rt = s.db().begin_read().expect("read");
    let mut all = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = list_all_marks_page_in(&rt, cursor.as_ref(), 2).expect("list");
        assert!(page.entries.len() <= 2);
        all.extend(page.entries);
        pages += 1;
        match page.next {
            Some(c) => cursor = Some(c),
            None => break,
        }
    }
    drop(rt);
    assert_eq!(all.len(), 7);
    assert_eq!(pages, 4);
    let valid = all
        .iter()
        .filter(|e| matches!(e, AllListedMark::Valid { .. }))
        .count();
    assert_eq!(valid, 4);

    // 再開位置の鍵を消しても、その次から読める。
    let rt = s.db().begin_read().expect("read");
    let first = list_all_marks_page_in(&rt, None, 1).expect("list");
    drop(rt);
    let cursor = first.next.expect("more");
    txn_commit(&s, |t| {
        remove_mark_if_matches_in_txn(t, "mv", lin, &key("alice")).expect("remove");
    });
    let rt = s.db().begin_read().expect("read");
    let rest = list_all_marks_page_in(&rt, Some(&cursor), MAX_MARK_PAGE).expect("list");
    assert_eq!(rest.entries.len(), 6);
    assert!(rest.next.is_none());
    assert_eq!(format!("{cursor:?}"), "MarkTableCursor(..)");
}

#[test]
fn list_all_rejects_zero_limit_clamps_and_never_creates_the_table() {
    let (_g, s) = open("marks-list-all-empty");
    let rt = s.db().begin_read().expect("read");
    assert!(list_all_marks_page_in(&rt, None, 0).is_err());
    let page = list_all_marks_page_in(&rt, None, usize::MAX).expect("list");
    assert!(page.entries.is_empty() && page.next.is_none());
    drop(rt);
    assert!(raw(&s).is_none());
}

/// 実行者自身の古い印の消し込み（#3943）: 版が小さい印だけを消し、同じ版・新しい版・decode できない印・
/// 無い印・表が無い場合は書かない（表も作らない）。他の文脈の印には触れない。
#[test]
fn removing_a_superseded_mark_only_removes_a_strictly_older_decodable_mark() {
    let (_g, s) = open("marks-superseded");
    let lin = lineage(&s);
    let k = key("alice");
    let other = key("bob");
    txn_commit(&s, |t| {
        assert!(!remove_superseded_mark_in_txn(t, "mv", lin, &k).expect("no table"));
    });
    assert!(raw(&s).is_none());
    stamp(&s, lin, &k);
    stamp(&s, lin, &other);
    let newer = MatviewLineage {
        version: lin.version + 1,
        ..lin
    };
    // 同じ版の要求では消さない。
    txn_commit(&s, |t| {
        assert!(!remove_superseded_mark_in_txn(t, "mv", lin, &k).expect("same"));
    });
    // 新しい版の要求では、自分の古い印だけを消す。
    txn_commit(&s, |t| {
        assert!(remove_superseded_mark_in_txn(t, "mv", newer, &k).expect("older"));
        assert!(!remove_superseded_mark_in_txn(t, "mv", newer, &k).expect("absent"));
    });
    assert_eq!(
        decode_at(&s, lin, &other).expect("bob").version,
        lin.version
    );
    // decode できない印は残す（Err にもしない）。
    let part = mark_context_part(lin.generation, &other);
    put_raw(&s, "mv", &part, b"garbage");
    let garbage = raw(&s);
    txn_commit(&s, |t| {
        assert!(!remove_superseded_mark_in_txn(t, "mv", newer, &other).expect("garbage"));
    });
    assert_eq!(raw(&s), garbage);
}
