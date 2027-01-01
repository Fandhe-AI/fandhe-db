//! 共有 write txn 上の `RENAME TO`・`RENAME COLUMN`・`ALTER COLUMN TYPE`（Issue #3552）の中断確認点の
//! 固定テスト。各確認点（`interrupt::check_now_at`・`check_reason_at` の名前）を通過ごとに 1 回ずつ期限超過にして、
//! 同じ名前の確認点で `CatalogError::Interrupted` になり、txn を破棄すると何も変わらないことを確かめる。
//! 確認点を消す・別の名前へ付け替える・順序を入れ替えると、較正した通過列が変わって落ちる。
//! 長い走査ループの確認点（間引き付き）は、スコープ内の最初の通過だけが時計を読むため、ここでは最初の通過だけを固定する。

use super::*;
use crate::interrupt::{
    clock_reads, schedule_clock_jump, take_site_log, DeadlineScope, StatementDeadline,
};

const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);

fn tmp_storage(label: &str) -> (Storage, crate::test_util::temp_db::CleanupGuard) {
    let path = crate::test_util::temp_db::unique_db_path(label);
    let guard = crate::test_util::temp_db::CleanupGuard(path.clone());
    (Storage::open(&path).expect("open storage"), guard)
}

/// 親表 `t`（主キー `a`）と、それを参照する子表 `c`（FK `b`）。子表は改名の「子表の付け替え」の対象になる。
fn fixture(storage: &Storage) {
    let parent = TableSchema::new(
        "t",
        vec![
            ColumnDef::new("a", ColumnType::Integer, false),
            ColumnDef::new("d", ColumnType::Integer, true),
        ],
    )
    .with_primary_key(vec!["a".to_string()]);
    storage.create_table(&parent).expect("create parent");
    let child = TableSchema::new("c", vec![ColumnDef::new("b", ColumnType::Integer, true)])
        .with_foreign_keys(vec![ForeignKeyDef::new(
            vec!["b".to_string()],
            "t".to_string(),
            vec!["a".to_string()],
            ReferentialAction::NoAction,
            ReferentialAction::NoAction,
        )]);
    storage.create_table(&child).expect("create child");
}

fn into_catalog(e: AlterCheckError) -> CatalogError {
    match e {
        AlterCheckError::Catalog(c) => c,
        AlterCheckError::Sql(s) => panic!("unexpected sql error: {s:?}"),
    }
}

/// 共有 write txn の合流点を通した列改名（本体は DDL 印の候補を返すだけで、最終確認と一括適用は合流点が行う）。
fn rename_column_entry(txn: &redb::WriteTransaction) -> Result<()> {
    Storage::alter_table_in_shared_txn_with_notes(txn, "t", |t| {
        let notes = Storage::alter_table_rename_column_in_txn(t, "t", "d", "e")?;
        Ok(((), notes, Vec::new()))
    })
    .map(|_| ())
    .map_err(into_catalog)
}

/// 共有 write txn の合流点を通した型変更（[`rename_column_entry`] と同じ構造）。
fn alter_type_entry(txn: &redb::WriteTransaction) -> Result<()> {
    Storage::alter_table_in_shared_txn_with_notes(txn, "t", |t| {
        let notes = Storage::alter_table_alter_column_type_collated_in_txn(
            t,
            "t",
            "d",
            &ColumnType::BigInt,
            None,
            None,
        )?;
        Ok(((), notes, Vec::new()))
    })
    .map(|_| ())
    .map_err(into_catalog)
}

/// `run` を較正して時計を読んだ確認点の名前列が `expected` と一致することを確かめ、続いて各通過を
/// 1 回ずつ期限超過にして、その名前の確認点で最初に中断することを確かめる。
fn assert_reading_sites_fire(
    label: &str,
    expect_footprint: bool,
    expected: &[&str],
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
) {
    let (storage, _g) = tmp_storage(label);
    fixture(&storage);
    let calibrate = {
        let _d = DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        let base = clock_reads();
        run(&txn).expect("calibration run");
        // 成功した文は足跡に DDL を積む（観測手段が生きていることの確認。中断時の「何も積まない」の対照）。
        let recorded = crate::storage::commit_log::ddl_tables_for_test(&txn)
            .expect("the write txn has a commit-log frame");
        assert_eq!(recorded.is_empty(), !expect_footprint, "{recorded:?}");
        (base, take_site_log())
    };
    let (base, log) = calibrate;
    let reading: Vec<(&str, u64)> = log
        .iter()
        .filter(|(_, before, after, _)| after > before)
        .map(|(name, before, _, _)| (*name, *before - base))
        .collect();
    let names: Vec<&str> = reading.iter().map(|(n, _)| *n).collect();
    assert_eq!(names, expected, "reading passes: {log:?}");
    for (site, left) in reading {
        let _d = DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        let _j = schedule_clock_jump(left, HOUR * 2);
        let err = run(&txn).expect_err("the targeted check fires");
        assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
        let fired: Vec<&str> = take_site_log()
            .iter()
            .filter(|r| r.3)
            .map(|r| r.0)
            .collect();
        assert_eq!(fired.first().copied(), Some(site), "{fired:?}");
        // 中断した文は、確認点が `note_ddl` より前にあるため、足跡（DDL の記録）を何も残していない。
        assert_eq!(
            crate::storage::commit_log::ddl_tables_for_test(&txn),
            Some(Vec::new()),
            "{site}"
        );
        // txn は破棄する（commit しない）。何も確定していない。
        drop(txn);
        let schema = storage.get_table_schema("t").expect("t is untouched");
        assert_eq!(schema.columns.len(), 2);
        assert!(storage.get_table_schema("t2").is_err());
    }
}

#[test]
fn rename_table_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "rename-sites",
        true,
        &[
            "rename_views",
            // 即時確認（`check_now_at`）が先に時計を読むと、直後の間引き付きの確認は時計を読まない（間引きの周期が進む）。
            "referencing_fks_decode",
            "rename_index_defs",
            "rename_triggers",
            "rename_policies",
            "rename_row_security",
            "rename_acl",
            "rename_owners",
            "rename_key_indexes",
            "rename_key_indexes",
            "rename_ledgers",
            "rename_sequences",
            "ddl_final",
        ],
        |txn| Storage::alter_table_rename_in_txn(txn, "t", "t2").map_err(into_catalog),
    );
}

#[test]
fn rename_column_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "rename-col-sites",
        true,
        &[
            "referencing_fks_scan",
            "referencing_fks_decode",
            "rename_column_acl",
            "rename_column_sequences",
            "ddl_final",
        ],
        rename_column_entry,
    );
}

#[test]
fn alter_column_type_checkpoints_each_fire_and_leave_nothing() {
    assert_reading_sites_fire(
        "alter-type-sites",
        true,
        &["alter_type_guards", "ddl_final"],
        alter_type_entry,
    );
}

// --- 最終確認での切断（ClientGone）の検出 ----------------------------------------------------------
//
// 最終確認（`check_now_at`）は期限だけでなく poll スタック（切断・キャンセル）も間引きなしで評価する。
// 期限を張らず、poll が「最後の呼び出し」で `ClientGone` を返す形で、最終確認が切断を検出し、
// `note_ddl` を記録せずに中断することを固定する（期限だけを見る確認に退行すると、成功を返して落ちる）。

/// `run` を 2 回実行する。1 回目は poll が常に `None` を返して呼び出し回数 `n` を数え、2 回目は `n` 回目
/// （最後の確認＝最終確認）だけ `ClientGone` を返す。2 回目は `expected_site` の確認点で `Interrupted(ClientGone)`
/// になり、DDL の足跡（`note_ddl`）が何も積まれていないことを確かめる。
fn assert_final_check_detects_client_gone(
    label: &str,
    expected_site: &str,
    body_records_ddl: bool,
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
) {
    assert_final_check_detects_client_gone_with(
        label,
        expected_site,
        body_records_ddl,
        false,
        false,
        run,
    );
}

/// [`assert_final_check_detects_client_gone`] の本体。`preexisting` が真なら、文の前に別の表の DDL の記録
/// （savepoint より前の足跡に当たる）を積んでおき、中断した文がそのフレーム（記録の一覧と水位）を一切変えない
/// ことを確かめる（中断した文が、取り消せない DDL の記録を中断の前に足したり、以前の記録を外したりしない）。
fn assert_final_check_detects_client_gone_with(
    label: &str,
    expected_site: &str,
    body_records_ddl: bool,
    preexisting: bool,
    target_bumped_before_final: bool,
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
) {
    use crate::interrupt::{InterruptReason, InterruptScope};
    use std::cell::Cell;
    use std::rc::Rc;
    let (storage, _g) = tmp_storage(label);
    fixture(&storage);
    let calls = Rc::new(Cell::new(0u32));
    let total = {
        let c = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let txn = storage.begin_write_txn().expect("begin");
        if preexisting {
            crate::storage::commit_log::note_ddl(&txn, "zz_pre");
        }
        run(&txn).expect("calibration run");
        // 本体が自分で DDL を記録する経路は、成功時に足跡が積まれる（観測手段が生きていることの確認）。
        let recorded =
            crate::storage::commit_log::ddl_tables_for_test(&txn).expect("commit-log frame");
        if !preexisting {
            assert_eq!(
                !recorded.is_empty(),
                body_records_ddl,
                "{label}: {recorded:?}"
            );
        }
        calls.get()
    };
    assert!(total >= 1, "{label}: poll was never consulted");
    let seen = Rc::new(Cell::new(0u32));
    let c = Rc::clone(&seen);
    let _scope = InterruptScope::install(Box::new(move || {
        c.set(c.get() + 1);
        (c.get() == total).then_some(InterruptReason::ClientGone)
    }));
    let txn = storage.begin_write_txn().expect("begin");
    if preexisting {
        crate::storage::commit_log::note_ddl(&txn, "zz_pre");
    }
    let mark_before = crate::storage::commit_log::footprint_mark(&txn);
    let generation_before = table_generation_in_txn(&*txn, "t").expect("generation");
    let _ = take_site_log();
    let err = run(&txn).expect_err("the final check detects the disconnect");
    assert!(
        matches!(err, CatalogError::Interrupted(InterruptReason::ClientGone)),
        "{label}: {err:?}"
    );
    let fired: Vec<&str> = take_site_log()
        .iter()
        .filter(|r| r.3)
        .map(|r| r.0)
        .collect();
    assert_eq!(
        fired.first().copied(),
        Some(expected_site),
        "{label}: {fired:?}"
    );
    let expected: Vec<String> = if preexisting {
        vec!["zz_pre".to_string()]
    } else {
        Vec::new()
    };
    assert_eq!(
        crate::storage::commit_log::ddl_tables_for_test(&txn),
        Some(expected),
        "{label}: the frame is unchanged"
    );
    assert_eq!(
        crate::storage::commit_log::footprint_mark(&txn),
        mark_before,
        "{label}: the DDL mark is unchanged"
    );
    if target_bumped_before_final {
        // 対象表の世代更新（redb への書き込み）は最終確認より前に済んでいる。最終確認の後に世代の書き込みが
        // 残っていると、その区間の期限切れ・切断を見逃すため、中断した時点で世代が進んでいることで順序を固定する。
        assert_eq!(
            table_generation_in_txn(&*txn, "t").expect("generation"),
            generation_before + 1,
            "{label}: the target generation is bumped before the final check"
        );
    }
}

/// 中断した改名・列改名は、文の前から在る DDL の記録（savepoint より前の足跡）を含め、commit_log のフレームを
/// 一切変えない（中断してから `rollback_footprint_to` で戻す設計ではなく、取り消せない記録を最終確認の後まで積まない
/// 構造で保証する）。
#[test]
fn interrupted_rename_leaves_a_preexisting_frame_untouched() {
    assert_final_check_detects_client_gone_with(
        "pre-rename",
        "ddl_final",
        true,
        true,
        false,
        |txn| Storage::alter_table_rename_in_txn(txn, "t", "t2").map_err(into_catalog),
    );
    assert_final_check_detects_client_gone_with(
        "pre-rename-col",
        "ddl_final",
        true,
        true,
        true,
        rename_column_entry,
    );
}

/// 列改名・型変更の対象表の世代更新は、本体の最終確認より前に済んでいる（最終確認の後に redb への世代の書き込みを
/// 残さない。残すと、その区間の期限切れ・切断を見逃して成功を返す）。最終確認で中断した時点で世代が進んでいる。
/// 修正前（世代更新が合流点＝最終確認の後）は、中断した時点で世代が進んでおらず落ちる。
#[test]
fn target_generation_is_bumped_before_the_final_check() {
    assert_final_check_detects_client_gone_with(
        "gen-rename-col",
        "ddl_final",
        true,
        false,
        true,
        rename_column_entry,
    );
    assert_final_check_detects_client_gone_with(
        "gen-type",
        "ddl_final",
        true,
        false,
        true,
        alter_type_entry,
    );
}

#[test]
fn final_checks_detect_client_gone_before_recording_ddl() {
    // 表改名・列改名・型変更は、共有本体が最終確認を持たず、入口（合流点）が `ddl_final` を 1 回だけ置く。
    assert_final_check_detects_client_gone("gone-rename", "ddl_final", true, |txn| {
        Storage::alter_table_rename_in_txn(txn, "t", "t2").map_err(into_catalog)
    });
    assert_final_check_detects_client_gone(
        "gone-rename-col",
        "ddl_final",
        true,
        rename_column_entry,
    );
    assert_final_check_detects_client_gone("gone-type", "ddl_final", true, alter_type_entry);
    // 共有 Tx の合流点（`ddl_final`）。本体は何も変えず、変更ありとして返し、記録の直前の確認だけを通す。
    assert_final_check_detects_client_gone("gone-shared", "ddl_final", true, |txn| {
        Storage::alter_table_in_shared_txn(txn, "t", |_| Ok(((), true, Vec::new())))
            .map(|_| ())
            .map_err(into_catalog)
    });
}

// --- 共有本体ごとの「最後の確認点は最後の書き込みの後」の固定 ------------------------------------------
//
// 共有本体（`rename_table_key_in_txn`・列改名・型変更・SET SCHEMA の本体）は最終確認も DDL 印の記録も持たず、
// 入口が最後の書き込みの後に `ddl_final` を 1 回だけ置く。次の 2 点を入口ごとに固定する。
//  (1) 成功した文の確認点の通過列は、`ddl_final` がちょうど 1 回で、かつ最後である。
//  (2) 切断を `ddl_final`（最後の確認）で検出して中断した時点で、txn 内の redb にはその文の書き込みがすべて
//      済んでいる（最後の書き込みが確認より後ろに残っていない）。フレームは文の前のままである。

/// `run` を 2 回実行する。1 回目で `ddl_final` が最後の 1 回であることを確かめ、2 回目は最後の確認で
/// `ClientGone` を返して中断させ、`applied` が真（書き込みが済んでいる）かつフレームが未変更であることを確かめる。
fn assert_last_check_is_final_after_all_writes(
    label: &str,
    setup: impl Fn(&Storage),
    run: impl Fn(&redb::WriteTransaction) -> Result<()>,
    applied: impl Fn(&redb::WriteTransaction) -> bool,
) {
    use crate::interrupt::{InterruptReason, InterruptScope};
    use std::cell::Cell;
    use std::rc::Rc;
    let (storage, _g) = tmp_storage(label);
    setup(&storage);
    let calls = Rc::new(Cell::new(0u32));
    let total = {
        let c = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        run(&txn).expect("calibration run");
        let log: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        assert_eq!(
            log.iter().filter(|n| **n == "ddl_final").count(),
            1,
            "{label}: exactly one final check: {log:?}"
        );
        assert_eq!(log.last().copied(), Some("ddl_final"), "{label}: {log:?}");
        assert!(applied(&txn), "{label}: the statement applied on success");
        calls.get()
    };
    let seen = Rc::new(Cell::new(0u32));
    let c = Rc::clone(&seen);
    let _scope = InterruptScope::install(Box::new(move || {
        c.set(c.get() + 1);
        (c.get() == total).then_some(InterruptReason::ClientGone)
    }));
    let txn = storage.begin_write_txn().expect("begin");
    let mark_before = crate::storage::commit_log::footprint_mark(&txn);
    let _ = take_site_log();
    let err = run(&txn).expect_err("the final check detects the disconnect");
    assert!(
        matches!(err, CatalogError::Interrupted(InterruptReason::ClientGone)),
        "{label}: {err:?}"
    );
    let fired: Vec<&str> = take_site_log()
        .iter()
        .filter(|r| r.3)
        .map(|r| r.0)
        .collect();
    assert_eq!(
        fired.first().copied(),
        Some("ddl_final"),
        "{label}: {fired:?}"
    );
    assert!(
        applied(&txn),
        "{label}: every write precedes the final check"
    );
    assert_eq!(
        crate::storage::commit_log::ddl_tables_for_test(&txn),
        Some(Vec::new()),
        "{label}: the frame is unchanged"
    );
    assert_eq!(
        crate::storage::commit_log::footprint_mark(&txn),
        mark_before
    );
}

#[test]
fn last_check_is_after_the_last_write_for_rename_and_column_bodies() {
    assert_last_check_is_final_after_all_writes(
        "last-rename",
        fixture,
        |txn| Storage::alter_table_rename_in_txn(txn, "t", "t2").map_err(into_catalog),
        |txn| {
            table_exists_in_txn(txn, "t2").expect("exists")
                && !table_exists_in_txn(txn, "t").expect("exists")
        },
    );
    assert_last_check_is_final_after_all_writes(
        "last-rename-col",
        fixture,
        rename_column_entry,
        |txn| {
            get_table_schema_in_txn_impl(txn, "t", false)
                .is_ok_and(|s| s.columns.iter().any(|c| c.name == "e"))
        },
    );
    assert_last_check_is_final_after_all_writes("last-type", fixture, alter_type_entry, |txn| {
        get_table_schema_in_txn_impl(txn, "t", false).is_ok_and(|s| {
            s.columns
                .iter()
                .any(|c| c.name == "d" && c.ty == ColumnType::BigInt)
        })
    });
}

/// SET SCHEMA 用の fixture。`alice` の SCHEMA `a1`・`a2`、`a1` 配下の表 `t`（SERIAL 列 `n`・`name`・JSONB 列 `j`）と
/// その btree 索引 `i`・GIN 索引 `g`・所有 SEQUENCE。索引・GIN・SEQUENCE・`DEFAULT nextval` が揃っていないと、
/// 共通本体の後に続く書き込みが走らず、最終確認の位置を固定できない。
fn set_schema_key(s: &Storage, schema: &str, name: &str) -> String {
    crate::catalog::namespace::RelationKey::InSchema {
        schema_id: s.schema_id("alice", schema).expect("id").expect("exists"),
        name: name.to_string(),
    }
    .encode()
}

fn set_schema_setup(s: &Storage) {
    for name in ["a1", "a2"] {
        s.create_schema("alice", name, false).expect("schema");
    }
    let table = TableSchema::new(
        set_schema_key(s, "a1", "t"),
        vec![
            ColumnDef::new("n", ColumnType::BigInt, false),
            ColumnDef::new("name", ColumnType::Text, true),
            ColumnDef::new("j", ColumnType::Jsonb, true),
        ],
    );
    let serials = [crate::catalog::sequence::ImplicitSequence {
        column: "n".to_string(),
        params: crate::catalog::sequence::SequenceParams {
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start: 1,
            cycle: false,
        },
        identity: None,
    }];
    s.create_table_with_implicit_sequences(&table, &serials, Default::default())
        .expect("table with serial");
    // 別表 `o`（自分の SERIAL 列だけを持つ）。SET SCHEMA の依存確認は他表の `DEFAULT nextval` を 1 表ずつ照合するため、
    // 他表が 1 つ以上あって初めて `sequence_move_scan_3` を通る。`t` の SEQUENCE は参照しないので移動は拒否されない。
    let other = TableSchema::new(
        set_schema_key(s, "a2", "o"),
        vec![ColumnDef::new("m", ColumnType::BigInt, false)],
    );
    let other_serials = [crate::catalog::sequence::ImplicitSequence {
        column: "m".to_string(),
        params: serials[0].params,
        identity: None,
    }];
    s.create_table_with_implicit_sequences(&other, &other_serials, Default::default())
        .expect("other table with serial");
    s.create_index(&IndexDef::new(
        set_schema_key(s, "a1", "i"),
        set_schema_key(s, "a1", "t"),
        IndexKind::Scalar,
        vec!["name".to_string()],
    ))
    .expect("btree index");
    s.create_index(&IndexDef::new(
        set_schema_key(s, "a1", "g"),
        set_schema_key(s, "a1", "t"),
        IndexKind::Gin(GinOpClass::JsonbOps),
        vec!["j".to_string()],
    ))
    .expect("gin index");
}

/// SET SCHEMA の本体は、表のキー付け替えの後に、索引宣言・GIN の物理テーブル・所有 SEQUENCE・`DEFAULT nextval`
/// の参照名を移す。最終確認はそのすべての後ろにある（共通本体の確認の後に書き込みが続く構造を作らない）。
/// 索引・GIN・SEQUENCE・DEFAULT を持つ表で、それぞれが移った後に `ddl_final` が最後に通ることを固定する。
#[test]
fn last_check_is_after_the_last_write_for_set_schema() {
    let (probe, _pg) = tmp_storage("last-set-schema-probe");
    set_schema_setup(&probe);
    let (a1t, a2t) = (
        set_schema_key(&probe, "a1", "t"),
        set_schema_key(&probe, "a2", "t"),
    );
    let (a2i, a2g) = (
        set_schema_key(&probe, "a2", "i"),
        set_schema_key(&probe, "a2", "g"),
    );
    let a2_seq = set_schema_key(&probe, "a2", "t_n_seq");
    let run = |txn: &redb::WriteTransaction| {
        Storage::alter_table_set_schema_in_txn(txn, "alice", &a1t, &a2t)
            .map(|_| ())
            .map_err(into_catalog)
    };
    let applied = |txn: &redb::WriteTransaction| {
        let gin_moved = {
            use redb::TableHandle;
            let target = user_gin_table_name(&a2g);
            txn.list_tables().expect("list").any(|h| h.name() == target)
        };
        let default_moved = get_table_schema_in_txn_impl(txn, &a2t, false).is_ok_and(|s| {
            s.columns.iter().any(|c| {
                matches!(&c.default_expr, Some(ColumnDefault::Sequence(name)) if *name == a2_seq)
            })
        });
        table_exists_in_txn(txn, &a2t).expect("exists")
            && relation_name_exists_in_txn(txn, &a2i).expect("exists")
            && gin_moved
            && sequence::sequence_exists_in_txn(txn, &a2_seq).expect("exists")
            && default_moved
    };
    assert_last_check_is_final_after_all_writes("last-set-schema", set_schema_setup, run, applied);
}

/// SET SCHEMA の走査・付け替えのループ（全テナントの SCHEMA 定義・索引カタログ・カタログ全体・移す索引・
/// 所有 SEQUENCE）が、それぞれ名前付きの確認点で中断でき、中断した文は何も変えない（Tx 内の本体を捨てると
/// 元の SCHEMA に表が残る）。確認点を消す・名前を変えると集合が変わって落ちる。
#[test]
fn set_schema_stride_sites_each_fire_and_leave_nothing() {
    use crate::interrupt::install_fire_at_nth_check;
    let (storage, _g) = tmp_storage("set-schema-stride");
    set_schema_setup(&storage);
    // GIN の物理表が未作成の状態にする（改名元が無い場合の、移動先の孤児確認 `table_listing_move` を通す）。
    {
        let wt = storage.db().begin_write().expect("begin");
        wt.delete_table(user_gin_table_def(&user_gin_table_name(&set_schema_key(
            &storage, "a1", "g",
        ))))
        .expect("drop physical gin table");
        wt.commit().expect("commit");
    }
    let (a1t, a2t) = (
        set_schema_key(&storage, "a1", "t"),
        set_schema_key(&storage, "a2", "t"),
    );
    let mut fired_names = std::collections::BTreeSet::new();
    let mut completed = false;
    for n in 0..2000u32 {
        let txn = storage.begin_write_txn().expect("begin");
        let _ = take_site_log();
        let g = install_fire_at_nth_check(n);
        let r = Storage::alter_table_set_schema_in_txn(&txn, "alice", &a1t, &a2t);
        drop(g);
        let log = take_site_log();
        match r {
            Ok(_) => {
                completed = true;
                break;
            }
            Err(AlterCheckError::Catalog(CatalogError::Interrupted(_))) => {
                if let Some(rec) = log.iter().find(|rec| rec.3) {
                    fired_names.insert(rec.0);
                }
            }
            Err(e) => panic!("probe n={n}: {e:?}"),
        }
        drop(txn);
        assert!(storage.get_table_schema(&a1t).is_ok(), "n={n}: moved");
        assert!(storage.get_table_schema(&a2t).is_err(), "n={n}: moved");
    }
    assert!(
        completed,
        "the statement never completed within 2000 checks"
    );
    let expected: std::collections::BTreeSet<&str> = [
        "catalog_scan_18",
        "catalog_scan_28",
        "catalog_scan_6",
        "ddl_final",
        "owner_sweep_1",
        "owner_sweep_3",
        "policy_sweep_1",
        "policy_sweep_3",
        "referencing_fks_decode",
        "referencing_fks_scan",
        "rename_acl",
        "rename_index_defs",
        "rename_key_indexes",
        "rename_ledgers",
        "rename_owners",
        "rename_policies",
        "rename_row_security",
        "rename_sequences",
        "rename_triggers",
        "rename_views",
        "row_security_sweep_1",
        "row_security_sweep_3",
        "schema_alive_scan_1",
        "sequence_move_apply_1",
        "sequence_move_collect_1",
        "sequence_move_scan_1",
        "sequence_move_scan_2",
        "sequence_move_scan_3",
        "sequence_owner_scan_1",
        "sequence_owner_scan_2",
        "set_schema_move_1",
        "set_schema_scan_1",
        "set_schema_scan_2",
        "table_listing_job",
        "table_listing_ledger",
        "table_listing_move",
        "table_listing_revision",
        "table_listing_rowid",
        "trigger_sweep_1",
        "trigger_sweep_3",
    ]
    .into_iter()
    .collect();
    assert_eq!(fired_names, expected, "got: {fired_names:?}");
}

/// `ALTER TYPE ... ADD VALUE` は、依存表すべての世代更新を終えてから、最終確認 `ddl_final` を 1 回だけ置き、
/// 依存表の DDL 印を一括で適用する（表ごとに「世代更新 → 確認 → 記録」を繰り返さない。Issue #3552）。
/// 最終確認が最後の通過で、そこで切断を検出すると、型の定義は変わらない（txn を破棄する）。
#[test]
fn enum_add_value_has_one_final_check_after_all_dependent_bumps() {
    use crate::interrupt::{InterruptReason, InterruptScope};
    use std::cell::Cell;
    use std::rc::Rc;
    let (storage, _g) = tmp_storage("enum-add-value");
    storage
        .create_enum_type("mood", vec!["a".to_string()])
        .expect("type");
    let ty = storage.get_enum_type("mood").expect("get");
    for name in ["e1", "e2", "e3"] {
        storage
            .create_table(&TableSchema::new(
                name,
                vec![ColumnDef::new("m", ColumnType::Enum(ty.clone()), true)],
            ))
            .expect("table");
    }
    let calls = Rc::new(Cell::new(0u32));
    let total = {
        let c = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let _ = take_site_log();
        storage
            .alter_enum_type_add_value("mood", "b".to_string())
            .expect("calibration run");
        let log: Vec<&str> = take_site_log().iter().map(|r| r.0).collect();
        assert_eq!(
            log.iter().filter(|n| **n == "ddl_final").count(),
            1,
            "{log:?}"
        );
        assert_eq!(log.last().copied(), Some("ddl_final"), "{log:?}");
        assert!(log.contains(&"enum_add_value_bump"), "{log:?}");
        assert!(log.contains(&"enum_dependents_scan"), "{log:?}");
        calls.get()
    };
    let seen = Rc::new(Cell::new(0u32));
    let c = Rc::clone(&seen);
    let _scope = InterruptScope::install(Box::new(move || {
        c.set(c.get() + 1);
        (c.get() == total).then_some(InterruptReason::ClientGone)
    }));
    let err = storage
        .alter_enum_type_add_value("mood", "c".to_string())
        .expect_err("the final check detects the disconnect");
    assert!(
        matches!(err, CatalogError::Interrupted(InterruptReason::ClientGone)),
        "{err:?}"
    );
    let labels = storage.get_enum_type("mood").expect("get").labels.clone();
    assert_eq!(labels, vec!["a".to_string(), "b".to_string()]);
}

/// 共有 Tx の型解決（`get_enum_type_in_shared_txn`。`ALTER COLUMN TYPE` の目標型の解決も通る）の物理表の
/// 存在確認は、列挙の反復ごとに `table_listing_enum` の確認点を通り、中断なら `Interrupted` を返す。
#[test]
fn enum_type_resolution_listing_fires_its_named_site() {
    use crate::interrupt::install_fire_at_nth_check;
    let (storage, _g) = tmp_storage("enum-listing");
    // 物理表が 1 つも無いと列挙の反復が 0 回で確認点を通らないため、先に型を 1 つ作って内部表を存在させる。
    storage
        .create_enum_type("other", vec!["a".to_string()])
        .expect("type");
    let txn = storage.begin_write_txn().expect("begin");
    let exists = crate::storage::read_source::TableExistenceCache::default();
    let _ = take_site_log();
    let g = install_fire_at_nth_check(0);
    let r = Storage::get_enum_type_in_shared_txn(&txn, &exists, "mood");
    drop(g);
    assert!(matches!(r, Err(CatalogError::Interrupted(_))), "{r:?}");
    let fired: Vec<&str> = take_site_log()
        .iter()
        .filter(|x| x.3)
        .map(|x| x.0)
        .collect();
    assert_eq!(fired.first().copied(), Some("table_listing_enum"));
}

/// FK 逆引きの候補のデコードループ（`referencing_fks_decode`）は、期限だけでなく切断（poll スタック）も評価する。
/// 期限を張らず、poll が最後の呼び出しで `ClientGone` を返す形で、そのループの確認点で中断することを固定する
/// （期限しか見ない確認では poll が一度も呼ばれず、中断しない）。
#[test]
fn referencing_fks_decode_loop_detects_client_gone() {
    use crate::interrupt::{InterruptReason, InterruptScope};
    use std::cell::Cell;
    use std::rc::Rc;
    let (storage, _g) = tmp_storage("fks-decode-gone");
    fixture(&storage);
    let calls = Rc::new(Cell::new(0u32));
    let total = {
        let c = Rc::clone(&calls);
        let _scope = InterruptScope::install(Box::new(move || {
            c.set(c.get() + 1);
            None
        }));
        let txn = storage.begin_write_txn().expect("begin");
        let found = referencing_foreign_keys_with(&txn, "t", true).expect("calibration run");
        assert_eq!(found.len(), 1);
        calls.get()
    };
    let seen = Rc::new(Cell::new(0u32));
    let c = Rc::clone(&seen);
    let _scope = InterruptScope::install(Box::new(move || {
        c.set(c.get() + 1);
        (c.get() == total).then_some(InterruptReason::ClientGone)
    }));
    let txn = storage.begin_write_txn().expect("begin");
    let _ = take_site_log();
    let err =
        referencing_foreign_keys_with(&txn, "t", true).expect_err("the decode loop detects it");
    assert!(
        matches!(err, CatalogError::Interrupted(InterruptReason::ClientGone)),
        "{err:?}"
    );
    let fired: Vec<&str> = take_site_log()
        .iter()
        .filter(|r| r.3)
        .map(|r| r.0)
        .collect();
    assert_eq!(
        fired.first().copied(),
        Some("referencing_fks_decode"),
        "{fired:?}"
    );
}

// --- 間引き付きの確認点（長い走査ループ）の固定 --------------------------------------------------
//
// 間引き付きの確認はスコープ内で間引きカウンタを共有し、データの少ない fixture では最初の通過しか時計を
// 読まない。そこで「n 回目の `check_reason` で発火する」テスト用プローブ（時計に依存せず、期限は 1 日先に
// 置くため即時の確認点は巻き込まない）で、確認回数 0..N を 1 つずつ発火させ、最初に発火した名前付き確認点の
// 集合が期待と一致することを確かめる。確認点を消す・名前を変えると、集合が変わって落ちる。

mod stride_sites {
    use crate::core::EngineCore;
    use crate::interrupt::{install_fire_at_nth_check, take_site_log};
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::sql::allowlist::SqlSurfaceError;
    use crate::sql::mode::SessionState;
    use crate::sql::transaction::TransactionStatus;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
    use std::collections::BTreeSet;

    pub(super) fn ctx() -> PolicyContext {
        PolicyContext::with_visibilities("tenant-a", [Visibility::Public, Visibility::Private])
            .expect("valid tenant")
    }

    pub(super) fn operator() -> SessionState {
        let mut s = SessionState::default();
        s.bind_role_ids(1, 1);
        s.allow_ddl();
        s
    }

    pub(super) fn setup(label: &str) -> (EngineCore, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        );
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        // `operator` が束縛するロール（ID 1）は、束縛しないセッションで作る。
        let mut unbound = SessionState::default();
        unbound.allow_ddl();
        core.execute_sql_in_session(&ctx(), &mut unbound, "CREATE ROLE alice")
            .expect("CREATE ROLE alice");
        run("CREATE ROLE bob");
        // 所有者・SEQUENCE の所有者・UNIQUE・主キーを持つ親表。
        run("CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT UNIQUE, n SERIAL)");
        run("INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'op-1'");
        // 子表の FK（親表のキー索引の登録・子表の付け替え）。
        run("CREATE TABLE c (id BIGINT PRIMARY KEY, p BIGINT, FOREIGN KEY (p) REFERENCES t (id))");
        run("INSERT INTO c (id, p) VALUES (1, 1) USING OPERATION_ID 'op-c1'");
        run("CREATE INDEX t_body_idx ON t (body)");
        run("CREATE VIEW v AS SELECT id, body FROM t");
        run("GRANT SELECT ON t TO bob");
        run("ALTER TABLE t ENABLE ROW LEVEL SECURITY");
        run("CREATE POLICY p ON t FOR SELECT USING (id > 0)");
        // 型変更用（ビューが列を使うと型変更は拒否されるため、ビューの無い別表に置く）。
        run("CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT UNIQUE, p BIGINT, FOREIGN KEY (p) REFERENCES t (id))");
        run("INSERT INTO u (id, body, p) VALUES (1, 'a', 1) USING OPERATION_ID 'op-u1'");
        // FK を持つ表と、その検査で登録される親・子のキー索引（DROP CONSTRAINT の刈り込み対象）。
        run("CREATE TABLE x (id BIGINT PRIMARY KEY, q BIGINT, CONSTRAINT x_fk FOREIGN KEY (q) REFERENCES u (id))");
        run("INSERT INTO x (id, q) VALUES (1, 1) USING OPERATION_ID 'op-x1'");
        run("CREATE TABLE np (k BIGINT, b TEXT)");
        // 評価後射影形ビュー（集計）。別表を読むため、`t` の改名・列改名では拒否されず、依存検査の区間を通る。
        run("CREATE VIEW vb AS SELECT count(*) FROM np");
        run("INSERT INTO np (k, b) VALUES (1, 'a') USING OPERATION_ID 'op-np1'");
        run("ALTER TABLE u ADD CONSTRAINT u_ck CHECK (id > 0)");
        // NOT NULL の非主キー列を FK の親にした表（`DROP NOT NULL` の参照元 FK 照合ループを通す）。
        run("CREATE TABLE r (id BIGINT PRIMARY KEY, k BIGINT NOT NULL UNIQUE)");
        run("CREATE TABLE rc (id BIGINT PRIMARY KEY, k BIGINT, FOREIGN KEY (k) REFERENCES r (k))");
        run("CREATE TABLE w (id BIGINT PRIMARY KEY, b TEXT, p BIGINT)");
        run("INSERT INTO w (id, b, p) VALUES (1, 'a', 1) USING OPERATION_ID 'op-w1'");
        run("ALTER TABLE u ENABLE ROW LEVEL SECURITY");
        run("CREATE POLICY pu ON u FOR SELECT USING (id > 0)");
        // GIN 索引つきの列の改名（マーカーの付け替え。Issue #4669）。
        run("CREATE TABLE gj (id BIGINT PRIMARY KEY, doc JSONB)");
        run("INSERT INTO gj (id, doc) VALUES (1, '{}') USING OPERATION_ID 'op-gj1'");
        run("CREATE INDEX gj_doc ON gj USING gin (doc)");
        (core, guard)
    }

    /// `sql` を Tx 内で実行し（最後は ROLLBACK）、プローブの発火位置 n を 0 から 1 つずつ進めて、最初に
    /// 発火した名前付き確認点の集合を返す。文が最後まで成功した n（確認回数を超えた）で打ち切る。
    /// 発火した実行は Tx が `Failed` になり、ROLLBACK で何も残らない。
    pub(super) fn first_fired_sites(core: &EngineCore, sql: &str) -> BTreeSet<&'static str> {
        let mut session = operator();
        let mut fired_names = BTreeSet::new();
        for n in 0..5000u32 {
            let mut txn = core.new_session_transaction();
            core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "BEGIN")
                .expect("begin");
            let _ = take_site_log();
            let g = install_fire_at_nth_check(n);
            let r = core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, sql);
            drop(g);
            let log = take_site_log();
            let completed = match r {
                Ok(_) => true,
                Err(SqlSurfaceError::QueryCanceled { .. }) => {
                    assert_eq!(txn.status(), TransactionStatus::Failed, "n={n}");
                    if let Some(rec) = log.iter().find(|rec| rec.3) {
                        fired_names.insert(rec.0);
                    }
                    false
                }
                Err(e) => panic!("{sql}: probe n={n}: {e:?}"),
            };
            core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                .expect("rollback");
            if completed {
                return fired_names;
            }
        }
        panic!("{sql}: the statement never completed within 5000 checks");
    }

    fn set(names: &[&'static str]) -> BTreeSet<&'static str> {
        names.iter().copied().collect()
    }

    /// 各文について、間引き付きの確認点（`check_reason_at`）が 1 つずつ発火し、文が失敗しても何も残らない。
    /// 期待は到達する名前付き確認点の全集合。確認点を消す・名前を変えると集合が変わって落ちる。
    /// 掃除対象が無いと走らない確認点（改名先の孤児行の掃除ループなど）は、この fixture では通過しない。
    /// それらは `orphan_sites`（Issue #3627）が孤児行・トリガ・従来方式の親を足した別 fixture で固定する。
    #[test]
    fn stride_sites_each_fire_for_rename_and_type_change() {
        let cases: &[(&str, &[&str])] = &[
            (
                "ALTER TABLE t RENAME TO t2",
                &[
                    "acl_sweep_1",
                    "acl_sweep_3",
                    "catalog_scan_1",
                    "catalog_scan_18",
                    "catalog_scan_2",
                    "catalog_scan_6",
                    "ddl_final",
                    "key_index_scan_1",
                    "key_index_scan_2",
                    "key_index_scan_5",
                    "ledger_scan_1",
                    "ledger_scan_2",
                    "ledger_scan_3",
                    "ledger_scan_4",
                    "ledger_write_3",
                    "ledger_write_4",
                    "owner_sweep_1",
                    "owner_sweep_3",
                    "owner_sweep_4",
                    "policy_sweep_1",
                    "policy_sweep_3",
                    "policy_sweep_4",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "rename_acl",
                    "rename_children",
                    "rename_index_defs",
                    "rename_key_indexes",
                    "rename_ledgers",
                    "rename_owners",
                    "rename_policies",
                    "rename_row_security",
                    "rename_sequences",
                    "rename_triggers",
                    "rename_views",
                    "row_security_sweep_1",
                    "row_security_sweep_3",
                    "row_security_sweep_4",
                    "rowid_scan_1",
                    "rowid_scan_3",
                    "rowid_scan_4",
                    "sequence_owner_scan_1",
                    "sequence_owner_scan_2",
                    "table_listing_job",
                    "table_listing_ledger",
                    "table_listing_revision",
                    "table_listing_rowid",
                    "trigger_sweep_1",
                    "trigger_sweep_3",
                ],
            ),
            (
                "ALTER TABLE t RENAME COLUMN body TO body2",
                &[
                    "acl_sweep_1",
                    "catalog_scan_10",
                    "catalog_scan_16",
                    "catalog_scan_17",
                    "catalog_scan_19",
                    "catalog_scan_24",
                    "catalog_scan_25",
                    "catalog_scan_3",
                    "catalog_scan_4",
                    "catalog_scan_5",
                    "catalog_scan_7",
                    "ddl_final",
                    "key_index_scan_5",
                    "key_index_scan_8",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "rename_column_acl",
                    "rename_column_children",
                    "rename_column_sequences",
                    "rename_column_unique_index",
                    "rename_column_unique_markers",
                    "sequence_owner_scan_1",
                ],
            ),
            (
                "ALTER TABLE t RENAME COLUMN n TO n2",
                &[
                    "acl_sweep_1",
                    "catalog_scan_10",
                    "catalog_scan_16",
                    "catalog_scan_17",
                    "catalog_scan_24",
                    "catalog_scan_25",
                    "catalog_scan_3",
                    "catalog_scan_4",
                    "catalog_scan_7",
                    "ddl_final",
                    "key_index_scan_5",
                    "key_index_scan_8",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "rename_column_acl",
                    "rename_column_children",
                    "rename_column_sequences",
                    "rename_column_unique_index",
                    "sequence_owner_scan_1",
                    "sequence_owner_scan_2",
                ],
            ),
            (
                "ALTER TABLE gj RENAME COLUMN doc TO doc2",
                &[
                    "acl_sweep_1",
                    "catalog_scan_10",
                    "catalog_scan_16",
                    "catalog_scan_17",
                    "catalog_scan_19",
                    "catalog_scan_24",
                    "catalog_scan_25",
                    "catalog_scan_3",
                    "catalog_scan_4",
                    "catalog_scan_7",
                    "ddl_final",
                    "key_index_scan_5",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "rename_column_acl",
                    "rename_column_gin_index",
                    "rename_column_gin_markers",
                    "rename_column_sequences",
                    "rename_column_unique_index",
                    "sequence_owner_scan_1",
                ],
            ),
            (
                "ALTER TABLE u ALTER COLUMN body TYPE CHAR(3)",
                &[
                    "alter_type_guards",
                    "catalog_scan_8",
                    "column_rewrite_scan_2",
                    "ddl_final",
                    "key_index_scan_5",
                    "key_index_scan_8",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "revalidate_fk_children",
                    "table_listing_enum",
                ],
            ),
            (
                "ALTER TABLE u ALTER COLUMN body TYPE VARCHAR(20) USING body::varchar",
                &[
                    "alter_type_guards",
                    "catalog_scan_10",
                    "catalog_scan_11",
                    "catalog_scan_12",
                    "catalog_scan_13",
                    "catalog_scan_15",
                    "catalog_scan_21",
                    "catalog_scan_22",
                    "catalog_scan_23",
                    "catalog_scan_24",
                    "catalog_scan_25",
                    "catalog_scan_8",
                    "column_rewrite_scan_1",
                    "ddl_final",
                    "key_index_scan_5",
                    "key_index_scan_8",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "revalidate_fk_children",
                    "table_listing_enum",
                ],
            ),
            (
                "ALTER TABLE u ALTER COLUMN p TYPE BIGINT USING p + 0",
                &[
                    "alter_type_guards",
                    "catalog_scan_10",
                    "catalog_scan_11",
                    "catalog_scan_12",
                    "catalog_scan_13",
                    "catalog_scan_15",
                    "catalog_scan_21",
                    "catalog_scan_22",
                    "catalog_scan_23",
                    "catalog_scan_24",
                    "catalog_scan_25",
                    "catalog_scan_8",
                    "column_rewrite_scan_1",
                    "constraint_scan_3",
                    "constraint_scan_5",
                    "constraint_scan_6",
                    "ddl_final",
                    "fk_verify_final",
                    "key_index_scan_4",
                    "key_index_scan_5",
                    "key_index_scan_8",
                    "policy_sweep_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "revalidate_fk_children",
                    "revalidate_fk_verify",
                    "table_listing_key_index",
                ],
            ),
            (
                // 行ストアが未作成の表の改名は、改名先の孤児を物理表の一覧で確認する（`table_listing_rename`）。
                "ALTER TABLE rc RENAME TO rc2",
                &[
                    "acl_sweep_1",
                    "catalog_scan_1",
                    "catalog_scan_6",
                    "ddl_final",
                    "key_index_scan_5",
                    "ledger_scan_1",
                    "ledger_scan_2",
                    "ledger_scan_3",
                    "ledger_scan_4",
                    "owner_sweep_1",
                    "owner_sweep_3",
                    "owner_sweep_4",
                    "policy_sweep_1",
                    "policy_sweep_3",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "rename_acl",
                    "rename_index_defs",
                    "rename_key_indexes",
                    "rename_ledgers",
                    "rename_owners",
                    "rename_policies",
                    "rename_row_security",
                    "rename_sequences",
                    "rename_triggers",
                    "rename_views",
                    "row_security_sweep_1",
                    "row_security_sweep_3",
                    "rowid_scan_1",
                    "rowid_scan_3",
                    "sequence_owner_scan_1",
                    "table_listing_job",
                    "table_listing_ledger",
                    "table_listing_rename",
                    "table_listing_revision",
                    "table_listing_rowid",
                    "trigger_sweep_1",
                    "trigger_sweep_3",
                ],
            ),
            (
                "ALTER TABLE r ALTER COLUMN k DROP NOT NULL",
                &[
                    "alter_fk_children",
                    "ddl_final",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                ],
            ),
            (
                "ALTER TABLE x DROP CONSTRAINT x_fk",
                &[
                    "ddl_final",
                    "key_index_scan_10",
                    "key_index_scan_5",
                    "key_index_scan_6",
                    "key_index_scan_9",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                ],
            ),
            (
                "ALTER TABLE t DROP CONSTRAINT t_body_key",
                &[
                    "catalog_scan_26",
                    "ddl_final",
                    "key_index_scan_10",
                    "key_index_scan_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "required_index_names_scan",
                ],
            ),
            (
                "ALTER TABLE u ADD CONSTRAINT ck CHECK (id > 0)",
                &["ddl_final", "constraint_scan_1"],
            ),
            (
                "ALTER TABLE w ADD FOREIGN KEY (b) REFERENCES t (body)",
                &[
                    "catalog_scan_9",
                    "constraint_scan_3",
                    "constraint_scan_4",
                    "constraint_scan_5",
                    "constraint_scan_6",
                    "ddl_final",
                    "fk_verify_final",
                    "key_index_scan_10",
                    "key_index_scan_3",
                    "key_index_scan_5",
                    "referencing_fks_decode",
                    "referencing_fks_scan",
                    "required_index_names_scan",
                ],
            ),
        ];
        let mut mismatches = Vec::new();
        for (sql, expected) in cases {
            let (core, _g) = setup("stride-sites");
            let got = first_fired_sites(&core, sql);
            if got != set(expected) {
                mismatches.push(format!("{sql}\n  got: {got:?}"));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    /// 共有 write txn の `ALTER TABLE` は全経路が `alter_table_in_shared_txn` に合流し、`note_ddl` の直前の
    /// 最終確認（`ddl_final`）が、期限と切断を間引きなしで評価する。制約の追加・削除・列追加を含む
    /// 各形で、その確認点が発火することを固定する（個別の経路に確認点を足し忘れても、合流点が受け止める）。
    #[test]
    fn shared_alter_final_check_fires_for_every_constraint_path() {
        for sql in [
            "ALTER TABLE u ADD CONSTRAINT u_p_u UNIQUE (p)",
            "ALTER TABLE np ADD PRIMARY KEY (k)",
            "ALTER TABLE u ADD CONSTRAINT u_ck2 CHECK (id > 0)",
            "ALTER TABLE u DROP CONSTRAINT u_ck",
            "ALTER TABLE np ADD COLUMN c TEXT",
        ] {
            let (core, _g) = setup("stride-final");
            let got = first_fired_sites(&core, sql);
            assert!(got.contains("ddl_final"), "{sql}: {got:?}");
        }
    }

    /// Issue #3741: `dropped` の Tx の `CREATE TABLE` は、採番列（SERIAL・IDENTITY）が無ければ取り直し判定の SEQUENCE 走査
    /// （確認点 `owned_sequence_names_scan`）に入らない（無関係な SEQUENCE 定義の破損・中断の影響を受けない）。採番列があれば
    /// 従来どおり走査の確認点が発火する（陽性対照）。確認回数 0..N を 1 つずつ発火させ、最初に発火した確認点の名前を集める。
    #[test]
    fn create_table_without_sequence_columns_skips_the_reuse_scan() {
        let (core, _g) = setup("sql3741-skip");
        let mut session = operator();
        let mut fired = |pre: &str, sql: &str| -> BTreeSet<&'static str> {
            let mut names = BTreeSet::new();
            for n in 0..5000u32 {
                let mut txn = core.new_session_transaction();
                for q in ["BEGIN", pre] {
                    core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, q)
                        .unwrap_or_else(|e| panic!("{q}: {e:?}"));
                }
                let _ = take_site_log();
                let g = install_fire_at_nth_check(n);
                let r = core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, sql);
                drop(g);
                let log = take_site_log();
                let completed = match r {
                    Ok(_) => true,
                    Err(SqlSurfaceError::QueryCanceled { .. }) => {
                        if let Some(rec) = log.iter().find(|rec| rec.3) {
                            names.insert(rec.0);
                        }
                        false
                    }
                    Err(e) => panic!("{sql}: n={n}: {e:?}"),
                };
                core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                    .expect("rollback");
                if completed {
                    return names;
                }
            }
            panic!("{sql}: never completed");
        };
        core.execute_sql_in_session(
            &ctx(),
            &mut operator(),
            "CREATE VIEW zv AS SELECT id FROM t",
        )
        .expect("view");
        let plain = fired(
            "DROP VIEW zv",
            "CREATE TABLE zn (id BIGINT PRIMARY KEY, b TEXT)",
        );
        let serial = fired("DROP VIEW zv", "CREATE TABLE zs (n SERIAL PRIMARY KEY)");
        let identity = fired(
            "DROP VIEW zv",
            "CREATE TABLE zi (n BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
        );
        assert!(!plain.contains("owned_sequence_names_scan"), "{plain:?}");
        assert!(serial.contains("owned_sequence_names_scan"), "{serial:?}");
        assert!(
            identity.contains("owned_sequence_names_scan"),
            "{identity:?}"
        );
    }

    /// Issue #3741: `DROP VIEW` を積んだ Tx で、SERIAL の暗黙 SEQUENCE の名前の取り直し判定を含む `CREATE TABLE`・
    /// `ADD COLUMN` を、確認回数 0..N で 1 つずつ中断する。どの中断も固定の 57014（`QueryCanceled`）で返り（内部エラー
    /// `XX000` に潰れない）、Tx は `Failed`、取り直しの判定の走査（`owned_sequence_names_scan`）の確認点も発火する。
    /// 中断した文の SAVEPOINT へ `ROLLBACK TO` すると Tx が復帰し、部分適用（作った表・列・SEQUENCE）が残らない。
    #[test]
    fn auto_name_reuse_check_is_interruptible_and_leaves_nothing() {
        let (core, _g) = setup("sql3741-sweep");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        run("CREATE VIEW zq_n_seq AS SELECT id FROM t");
        run("CREATE TABLE za (id BIGINT PRIMARY KEY)");
        run("CREATE VIEW za_n_seq AS SELECT id FROM t");
        let cases: &[(&str, &str, &str)] = &[
            (
                "DROP VIEW zq_n_seq",
                "CREATE TABLE zq (n SERIAL PRIMARY KEY)",
                "SELECT id FROM zq",
            ),
            (
                "DROP VIEW za_n_seq",
                "ALTER TABLE za ADD COLUMN n SERIAL",
                "SELECT n FROM za",
            ),
        ];
        let mut session = operator();
        let mut fired_names = BTreeSet::new();
        for (pre, sql, probe) in cases {
            let mut completed = false;
            for n in 0..5000u32 {
                let mut txn = core.new_session_transaction();
                for q in ["BEGIN", pre, "SAVEPOINT sp"] {
                    core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, q)
                        .unwrap_or_else(|e| panic!("{q}: {e:?}"));
                }
                let _ = take_site_log();
                let g = install_fire_at_nth_check(n);
                let r = core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, sql);
                drop(g);
                let log = take_site_log();
                match r {
                    Ok(_) => completed = true,
                    Err(SqlSurfaceError::QueryCanceled { .. }) => {
                        assert_eq!(txn.status(), TransactionStatus::Failed, "{sql} n={n}");
                        if let Some(rec) = log.iter().find(|rec| rec.3) {
                            fired_names.insert(rec.0);
                        }
                        core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK TO sp")
                            .unwrap_or_else(|e| panic!("{sql} n={n}: ROLLBACK TO: {e:?}"));
                        assert_eq!(txn.status(), TransactionStatus::InTransaction, "{n}");
                        // 部分適用が無い: 作った表・追加した列は参照できない。
                        match core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, probe) {
                            Err(e) => assert!(
                                ["42P01", "42703"].contains(&e.wire_code()),
                                "{sql} n={n}: {e:?}"
                            ),
                            Ok(_) => {
                                // `DROP VIEW` の後の厳格な 0A000 を含まず Ok になるのは部分適用が残った場合。
                                panic!("{sql} n={n}: partial application survived")
                            }
                        }
                    }
                    Err(e) => panic!("{sql}: n={n}: {e:?}"),
                }
                core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                    .expect("rollback");
                if completed {
                    break;
                }
            }
            assert!(completed, "{sql}: never completed");
        }
        assert!(
            fired_names.contains("owned_sequence_names_scan"),
            "{fired_names:?}"
        );
    }
}
/// 通常の fixture では通らない確認点 8 点（Issue #3627。親: Issue #3552）の固定テスト。
/// 改名先の孤児行の掃除ループ（`acl_sweep_2`・`owner_sweep_2`・`policy_sweep_2`・`row_security_sweep_2`・
/// `trigger_sweep_2`）、改名する表のトリガ移送（`trigger_sweep_4`）、SCHEMA 配下の表のトリガ走査
/// （`trigger_sweep_5`）、FK が `id` を参照する全行検証（`constraint_scan_2`）を、それぞれ通る fixture で固定する。
/// 共有の `stride_sites::setup` は変えず（既存の全集合の期待を保つため）、このモジュールが別 fixture を持つ。
/// 孤児は production に入口を足さず、テストが redb を直接書いて作る（旧キーの実在する行を複製して改名先の
/// キーへ書き換える。blob を自作しないので他の走査のデコードも壊れない）。
mod orphan_sites {
    use super::stride_sites::{ctx, first_fired_sites, operator, setup};
    use super::*;
    use crate::catalog::policy::POLICIES_TABLE;
    use crate::catalog::privilege::owner::OWNERS_TABLE;
    use crate::catalog::privilege::ACL_TABLE;
    use crate::catalog::row_security::ROW_SECURITY_TABLE;
    use crate::catalog::trigger::{
        TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming, TRIGGERS_TABLE,
    };
    use crate::core::EngineCore;
    use crate::interrupt::install_fire_at_nth_check;
    use crate::sql::transaction::{SessionTransaction, TransactionStatus};
    use redb::TableHandle;
    use std::collections::BTreeSet;

    /// 旧キー `from` の実在する行を複製し、関係名だけを `to` へ書き換えて 5 つのカタログ表へ挿入する。
    /// 複製元が 0 件の表があれば panic する（注入が空振りすると対照にならないため）。
    fn plant_orphans(storage: &Storage, from: &str, to: &str) {
        let wt = storage.db().begin_write().expect("begin");
        let mut counts = [0usize; 5];
        {
            let mut t = wt.open_table(ACL_TABLE).expect("acl");
            let rows: Vec<_> = t
                .iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("row");
                    let (a, b, c, d, e2, f) = k.value();
                    (
                        (a.to_string(), b, c.to_string(), d.to_string(), e2, f),
                        v.value().to_vec(),
                    )
                })
                .filter(|((_, _, c, _, _, _), _)| c == from)
                .collect();
            counts[0] = rows.len();
            for ((a, b, _, d, e2, f), v) in rows {
                t.insert((a.as_str(), b, to, d.as_str(), e2, f), v.as_slice())
                    .expect("insert");
            }
        }
        {
            let mut t = wt.open_table(OWNERS_TABLE).expect("owners");
            let rows: Vec<_> = t
                .iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("row");
                    let (a, b, c) = k.value();
                    ((a, b.to_string(), c.to_string()), v.value().to_vec())
                })
                .filter(|((_, b, _), _)| b == from)
                .collect();
            counts[1] = rows.len();
            for ((a, _, c), v) in rows {
                t.insert((a, to, c.as_str()), v.as_slice()).expect("insert");
            }
        }
        {
            let mut t = wt.open_table(POLICIES_TABLE).expect("policies");
            let rows: Vec<_> = t
                .iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("row");
                    let (a, b, c) = k.value();
                    (
                        (a.to_string(), b.to_string(), c.to_string()),
                        v.value().to_vec(),
                    )
                })
                .filter(|((a, _, _), _)| a == from)
                .collect();
            counts[2] = rows.len();
            for ((_, b, c), v) in rows {
                t.insert((to, b.as_str(), c.as_str()), v.as_slice())
                    .expect("insert");
            }
        }
        {
            let mut t = wt.open_table(ROW_SECURITY_TABLE).expect("row security");
            let rows: Vec<_> = t
                .iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("row");
                    let (a, b) = k.value();
                    ((a.to_string(), b.to_string()), v.value().to_vec())
                })
                .filter(|((a, _), _)| a == from)
                .collect();
            counts[3] = rows.len();
            for ((_, b), v) in rows {
                t.insert((to, b.as_str()), v.as_slice()).expect("insert");
            }
        }
        {
            let mut t = wt.open_table(TRIGGERS_TABLE).expect("triggers");
            let rows: Vec<_> = t
                .iter()
                .expect("iter")
                .map(|e| {
                    let (k, v) = e.expect("row");
                    let (a, b, c) = k.value();
                    (
                        (a.to_string(), b.to_string(), c.to_string()),
                        v.value().to_vec(),
                    )
                })
                .filter(|((a, _, _), _)| a == from)
                .collect();
            counts[4] = rows.len();
            for ((_, b, c), v) in rows {
                t.insert((to, b.as_str(), c.as_str()), v.as_slice())
                    .expect("insert");
            }
        }
        wt.commit().expect("commit");
        for (i, n) in counts.iter().enumerate() {
            assert!(*n > 0, "no source rows to clone for catalog table #{i}");
        }
    }

    fn trigger_def() -> TriggerDef {
        TriggerDef {
            id: 0,
            name: "trg".to_string(),
            timing: TriggerTiming::After,
            events: TriggerEvents::from_bits(TriggerEvents::INSERT).expect("events"),
            level: TriggerLevel::Row,
            update_of: Vec::new(),
            function_key: "f".to_string(),
            tg_args: Vec::new(),
            when_sql: None,
        }
    }

    fn trigger_function() -> crate::catalog::function::FunctionDef {
        use crate::catalog::function::*;
        FunctionDef {
            id: 1,
            function_key: "f".to_string(),
            params: Vec::<FunctionParam>::new(),
            return_type: Some(FunctionType::from_column_type(&ColumnType::Integer).expect("ty")),
            return_shape: ReturnShape::Scalar,
            language: FunctionLanguage::Sql,
            body_source: "SELECT 1".to_string(),
            attrs: FunctionAttributes::default(),
            standard_body: false,
            arith: crate::sql::udf_call::ExprArith::Float,
        }
    }

    /// 改名先 `t2` に孤児（ACL・所有者・POLICY・RLS 状態・トリガ）があり、改名する表 `t` にもトリガがあると、
    /// `RENAME TO` は孤児の行ごとの掃除 5 点と、トリガ定義の移送 `trigger_sweep_4` を通る。文は中断すると
    /// 何も残さない（ROLLBACK 後も `t` が在り、注入した孤児はそのまま残る）。確認点を消す・名前を変えると落ちる。
    /// 対照: 孤児・トリガの無い `stride_sites::setup` の全集合（`stride_sites_each_fire_for_rename_and_type_change`）
    /// にはこの 6 点が無い。
    #[test]
    fn rename_to_fires_orphan_sweep_and_trigger_move_sites() {
        let (core, _g) = setup("orphan-rename");
        let storage = core.storage_for_test();
        storage
            .create_function("tenant-a", &trigger_function())
            .expect("function");
        storage
            .create_trigger_for_test("tenant-a", "t", &trigger_def())
            .expect("trigger");
        plant_orphans(storage, "t", "t2");
        let got = first_fired_sites(&core, "ALTER TABLE t RENAME TO t2");
        for site in [
            "acl_sweep_2",
            "owner_sweep_2",
            "policy_sweep_2",
            "row_security_sweep_2",
            "trigger_sweep_2",
            "trigger_sweep_4",
        ] {
            assert!(got.contains(site), "{site} missing: {got:?}");
        }
        // 中断した文は何も変えない: 改名元は残り、注入した孤児も掃除されずに残る。
        assert!(storage.get_table_schema("t").is_ok());
        assert!(storage.get_table_schema("t2").is_err());
        let rt = storage.db().begin_read().expect("read");
        let acl = rt.open_table(ACL_TABLE).expect("acl");
        let orphan_acl = acl
            .iter()
            .expect("iter")
            .filter(|e| e.as_ref().expect("row").0.value().2 == "t2")
            .count();
        assert!(orphan_acl > 0, "the planted orphan ACL rows must survive");
    }

    /// SCHEMA 配下の表（キー `#<id>.tt`）のトリガがあると、列改名・型変更のガードは `trigger_sweep_5` を通る。
    /// - 構成: 表とトリガは autocommit のストレージ層で作り、`ALTER` 本体もストレージ層から合流点を通して呼ぶ。
    /// - 結果: トリガが `UPDATE OF`・`WHEN` を持たないのでガードは拒否せず、中断だけが起きる（列定義は元のまま）。
    /// - 対照: トリガの無い表は通らない。走査は `table_key` 以上を読み進めるため、対照の表は辞書順で後ろに置く。
    #[test]
    fn column_guards_fire_trigger_scan_site_for_schema_table() {
        use crate::interrupt::take_site_log;
        let (storage, _g) = tmp_storage("orphan-trigger-scan");
        storage.create_schema("alice", "s", false).expect("schema");
        let key_with = set_schema_key(&storage, "s", "tt");
        let key_without = set_schema_key(&storage, "s", "zz");
        for key in [&key_with, &key_without] {
            let table = TableSchema::new(
                key.clone(),
                vec![
                    ColumnDef::new("n", ColumnType::Integer, true),
                    ColumnDef::new("m", ColumnType::Integer, true),
                ],
            );
            storage.create_table(&table).expect("create table");
        }
        storage
            .create_function("alice", &trigger_function())
            .expect("function");
        storage
            .create_trigger_for_test("alice", &key_with, &trigger_def())
            .expect("trigger");
        type Run = fn(&redb::WriteTransaction, &str) -> Result<()>;
        let rename: Run = |txn, key| {
            Storage::alter_table_in_shared_txn_with_notes(txn, key, |t| {
                let notes = Storage::alter_table_rename_column_in_txn(t, key, "m", "m2")?;
                Ok(((), notes, Vec::new()))
            })
            .map(|_| ())
            .map_err(into_catalog)
        };
        let retype: Run = |txn, key| {
            Storage::alter_table_in_shared_txn_with_notes(txn, key, |t| {
                let notes = Storage::alter_table_alter_column_type_collated_in_txn(
                    t,
                    key,
                    "m",
                    &ColumnType::BigInt,
                    None,
                    None,
                )?;
                Ok(((), notes, Vec::new()))
            })
            .map(|_| ())
            .map_err(into_catalog)
        };
        let fired = |key: &str, run: Run| -> BTreeSet<&'static str> {
            let mut names = BTreeSet::new();
            for n in 0..2000u32 {
                let txn = storage.begin_write_txn().expect("begin");
                let _ = take_site_log();
                let g = install_fire_at_nth_check(n);
                let r = run(&txn, key);
                drop(g);
                let log = take_site_log();
                match r {
                    Ok(()) => return names,
                    Err(CatalogError::Interrupted(_)) => {
                        if let Some(rec) = log.iter().find(|rec| rec.3) {
                            names.insert(rec.0);
                        }
                    }
                    Err(e) => panic!("probe n={n}: {e:?}"),
                }
                drop(txn);
                let schema = storage.get_table_schema(key).expect("schema");
                assert!(schema.columns.iter().any(|c| c.name == "m"), "n={n}");
            }
            panic!("never completed within 2000 checks");
        };
        for (label, run) in [("rename column", rename), ("alter type", retype)] {
            let with = fired(&key_with, run);
            assert!(with.contains("trigger_sweep_5"), "{label}: {with:?}");
            let without = fired(&key_without, run);
            assert!(!without.contains("trigger_sweep_5"), "{label}: {without:?}");
        }
    }

    /// Tx 内の SQL の `ALTER`（SCHEMA 配下の表への `RENAME COLUMN`・`ALTER COLUMN TYPE`。Issue #4024）も
    /// `trigger_sweep_5` を通る。対照のトリガの無い表（辞書順で最後）では通らない。
    #[test]
    fn sql_layer_schema_column_alter_fires_trigger_scan_site() {
        let (core, _g) = setup("orphan-trigger-scan-sql");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        run("CREATE SCHEMA s");
        run("CREATE TABLE s.tt (n INTEGER, m INTEGER)");
        run("CREATE TABLE s.zz (n INTEGER, m INTEGER)");
        run(
            "CREATE FUNCTION s.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        );
        run("CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION s.f()");
        for (label, with, without) in [
            (
                "rename column",
                "ALTER TABLE s.tt RENAME COLUMN m TO m2",
                "ALTER TABLE s.zz RENAME COLUMN m TO m2",
            ),
            (
                "alter type",
                "ALTER TABLE s.tt ALTER COLUMN m TYPE BIGINT",
                "ALTER TABLE s.zz ALTER COLUMN m TYPE BIGINT",
            ),
        ] {
            let fired = first_fired_sites(&core, with);
            assert!(fired.contains("trigger_sweep_5"), "{label}: {fired:?}");
            let fired = first_fired_sites(&core, without);
            assert!(!fired.contains("trigger_sweep_5"), "{label}: {fired:?}");
        }
        // 中断の後も列定義とトリガは残る（毎回 ROLLBACK 済み）。
        run("ALTER TABLE s.tt RENAME COLUMN m TO m2");
    }

    type Snapshot = std::collections::BTreeMap<&'static str, Vec<String>>;

    macro_rules! rows {
        ($t:expr) => {{
            let t = $t;
            let mut v = Vec::new();
            for e in t.iter().expect("iter") {
                let (k, val) = e.expect("row");
                v.push(format!("{:?} => {:?}", k.value(), val.value()));
            }
            v
        }};
    }

    /// 比較対象のカタログ表を `$sec!(ラベル, 表定義)` の形で並べる。
    /// 世代・リビジョン・ID のカウンタ表はキャッシュ無効化用の値でカタログの中身ではないので含めない。
    macro_rules! catalog_sections {
        ($sec:ident) => {
            $sec!("catalog", super::super::CATALOG_TABLE);
            $sec!("index_catalog", super::super::INDEX_CATALOG_TABLE);
            $sec!("views", super::super::VIEWS_TABLE);
            $sec!("schemas", crate::catalog::namespace::SCHEMAS_TABLE);
            $sec!("acl", ACL_TABLE);
            $sec!("owners", OWNERS_TABLE);
            $sec!("policies", POLICIES_TABLE);
            $sec!("row_security", ROW_SECURITY_TABLE);
            $sec!("sequences", crate::catalog::sequence::SEQUENCES_TABLE);
            $sec!(
                "sequence_state",
                crate::catalog::sequence::SEQUENCE_STATE_TABLE
            );
            $sec!("triggers", TRIGGERS_TABLE);
            // OID 台帳の正引き・逆引き（改名・移動の移送が中断で食い違わないことを見る）。
            // `oid_ledger_scope` はカウンタ表で、先取りの commit で確定状態が変わるため含めない。
            $sec!(
                "oid_ledger_forward",
                crate::catalog::oid_ledger::OID_LEDGER_FORWARD_TABLE
            );
            $sec!(
                "oid_ledger_reverse",
                crate::catalog::oid_ledger::OID_LEDGER_REVERSE_TABLE
            );
        };
    }

    /// 確定状態のカタログ表の全行と redb の全表名（キー索引の物理表を含む）を集める。
    fn snapshot_read(rt: &redb::ReadTransaction) -> Snapshot {
        let mut m = Snapshot::new();
        macro_rules! sec {
            ($label:expr, $def:expr) => {
                let rows = match rt.open_table($def) {
                    Ok(t) => rows!(t),
                    Err(redb::TableError::TableDoesNotExist(_)) => Vec::new(),
                    Err(e) => panic!("{}: {e:?}", $label),
                };
                m.insert($label, rows);
            };
        }
        catalog_sections!(sec);
        let names = rt
            .list_tables()
            .expect("list")
            .map(|h| h.name().to_string())
            .collect();
        m.insert("redb_tables", names);
        m
    }

    /// 書き込み中の Tx 内のカタログを `snapshot_read` と同じ形で集める（表が無ければ作らず空にする）。
    fn snapshot_write(wt: &redb::WriteTransaction) -> Snapshot {
        let mut m = Snapshot::new();
        let names: Vec<String> = wt
            .list_tables()
            .expect("list")
            .map(|h| h.name().to_string())
            .collect();
        macro_rules! sec {
            ($label:expr, $def:expr) => {
                let def = $def;
                let rows = if names.iter().any(|n| n == def.name()) {
                    rows!(wt.open_table(def).expect("open"))
                } else {
                    Vec::new()
                };
                m.insert($label, rows);
            };
        }
        catalog_sections!(sec);
        m.insert("redb_tables", names);
        m
    }

    /// SQL 層のテナント（`ctx()`）の SCHEMA `s` 配下の表のカタログキー。
    fn schema_key_of(core: &EngineCore, name: &str) -> String {
        let id = core
            .storage_for_test()
            .schema_id("tenant-a", "s")
            .expect("id")
            .expect("exists");
        crate::catalog::namespace::RelationKey::InSchema {
            schema_id: id,
            name: name.to_string(),
        }
        .encode()
    }

    fn snapshot_committed(core: &EngineCore) -> Snapshot {
        snapshot_read(&core.storage_for_test().db().begin_read().expect("read"))
    }

    /// `first_fired_sites` の SAVEPOINT 版。各中断の後に `ROLLBACK TO` して、Tx 内（書き込み側）と
    /// ROLLBACK 後（確定状態）のカタログが `before` と一致することも確かめる。
    /// 戻り値は、発火した最初の確認点の集合と、文が完走したときの Tx 内のカタログ。
    fn fired_sites_leaving_catalog(
        core: &EngineCore,
        sql: &str,
        before: &Snapshot,
    ) -> (BTreeSet<&'static str>, Snapshot) {
        use crate::interrupt::take_site_log;
        let mut session = operator();
        let mut names = BTreeSet::new();
        for n in 0..5000u32 {
            let mut txn = core.new_session_transaction();
            for q in ["BEGIN", "SAVEPOINT sp"] {
                core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, q)
                    .unwrap_or_else(|e| panic!("{q}: {e:?}"));
            }
            let _ = take_site_log();
            let g = install_fire_at_nth_check(n);
            let r = core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, sql);
            drop(g);
            let log = take_site_log();
            let in_txn = |txn: &SessionTransaction| match txn.write_txn() {
                Some(w) => snapshot_write(w),
                None => snapshot_committed(core),
            };
            match r {
                Ok(_) => {
                    let after = in_txn(&txn);
                    core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                        .expect("rollback");
                    return (names, after);
                }
                Err(SqlSurfaceError::QueryCanceled { .. }) => {
                    assert_eq!(txn.status(), TransactionStatus::Failed, "{sql} n={n}");
                    let fired = log.iter().find(|rec| rec.3).map(|rec| rec.0);
                    names.extend(fired);
                    core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK TO sp")
                        .unwrap_or_else(|e| panic!("{sql} n={n}: ROLLBACK TO: {e:?}"));
                    assert_eq!(txn.status(), TransactionStatus::InTransaction, "{n}");
                    assert_eq!(
                        &in_txn(&txn),
                        before,
                        "{sql} n={n} ({fired:?}): catalog changed in the txn"
                    );
                    core.execute_sql_in_txn(&ctx(), &mut session, &mut txn, "ROLLBACK")
                        .expect("rollback");
                    assert_eq!(
                        &snapshot_committed(core),
                        before,
                        "{sql} n={n} ({fired:?}): committed catalog changed"
                    );
                }
                Err(e) => panic!("{sql}: probe n={n}: {e:?}"),
            }
        }
        panic!("{sql}: the statement never completed within 5000 checks");
    }

    /// Tx 内の SQL の `RENAME TO`・`DROP CONSTRAINT`（SCHEMA 配下の表）の中断を固定する。
    /// - 確認点: 到達する名前付き確認点の全集合と一致する（部分集合では見ない）。
    /// - 中断後: 各位置で `ROLLBACK TO` した後の Tx 内と ROLLBACK 後の確定状態のカタログ（表・制約・FK・
    ///   二次索引・SCHEMA の所属・GRANT・RLS・POLICY・SEQUENCE・トリガ・キー索引の物理表名）が中断前と一致する。
    /// - 対照: 完走時のカタログは中断前と異なる。比較対象が空だと検査が空振りになるため、各表の実在も確かめる。
    #[test]
    fn sql_layer_schema_rename_and_drop_constraint_fire_sites() {
        let (core, _g) = setup("orphan-rename-sql");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        run("CREATE SCHEMA s");
        run("CREATE TABLE s.tt (id BIGINT PRIMARY KEY, n INTEGER, k SERIAL, CONSTRAINT tt_n CHECK (n < 100))");
        run("CREATE INDEX tt_n_idx ON s.tt (n)");
        run("CREATE TABLE s.cc (id BIGINT PRIMARY KEY, p BIGINT, CONSTRAINT cc_fk FOREIGN KEY (p) REFERENCES s.tt (id))");
        run("INSERT INTO s.tt (id, n) VALUES (1, 1) USING OPERATION_ID 'op-tt1'");
        run("INSERT INTO s.cc (id, p) VALUES (1, 1) USING OPERATION_ID 'op-cc1'");
        run("GRANT SELECT ON s.tt TO bob");
        run("ALTER TABLE s.tt ENABLE ROW LEVEL SECURITY");
        run("CREATE POLICY ps ON s.tt FOR SELECT USING (id > 0)");
        run(
            "CREATE FUNCTION s.f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$",
        );
        run("CREATE TRIGGER g AFTER INSERT ON s.tt FOR EACH ROW EXECUTE FUNCTION s.f()");

        let before = snapshot_committed(&core);
        for section in [
            "catalog",
            "index_catalog",
            "schemas",
            "acl",
            "policies",
            "row_security",
            "sequences",
            "triggers",
            "oid_ledger_forward",
            "oid_ledger_reverse",
        ] {
            assert!(!before[section].is_empty(), "{section} is empty");
        }
        let tt_key = schema_key_of(&core, "tt");
        let key_index = format!("key_index/{tt_key}/");
        assert!(
            before["redb_tables"]
                .iter()
                .any(|n| n.starts_with(&key_index)),
            "no key index table for {tt_key}: {:?}",
            before["redb_tables"]
        );

        let (fired, after) =
            fired_sites_leaving_catalog(&core, "ALTER TABLE s.tt RENAME TO uu", &before);
        assert_eq!(
            fired,
            BTreeSet::from([
                "acl_sweep_1",
                "acl_sweep_3",
                "catalog_scan_1",
                "catalog_scan_18",
                "catalog_scan_6",
                "ddl_final",
                "key_index_scan_1",
                "key_index_scan_2",
                "key_index_scan_5",
                "ledger_scan_1",
                "ledger_scan_2",
                "ledger_scan_3",
                "ledger_scan_4",
                "ledger_write_3",
                "ledger_write_4",
                "owner_sweep_1",
                "owner_sweep_3",
                "owner_sweep_4",
                "policy_sweep_1",
                "policy_sweep_3",
                "policy_sweep_4",
                "referencing_fks_decode",
                "referencing_fks_scan",
                "rename_acl",
                "rename_children",
                "rename_index_defs",
                "rename_key_indexes",
                "rename_ledgers",
                "rename_owners",
                "rename_policies",
                "rename_row_security",
                "rename_sequences",
                "rename_triggers",
                "rename_views",
                "row_security_sweep_1",
                "row_security_sweep_3",
                "row_security_sweep_4",
                "rowid_scan_1",
                "rowid_scan_3",
                "rowid_scan_4",
                "sequence_owner_scan_1",
                "sequence_owner_scan_2",
                "table_listing_job",
                "table_listing_ledger",
                "table_listing_revision",
                "table_listing_rowid",
                "trigger_sweep_1",
                "trigger_sweep_3",
                "trigger_sweep_4"
            ]),
            "rename"
        );
        let uu_key = schema_key_of(&core, "uu");
        assert!(after["catalog"].iter().any(|r| r.contains(&uu_key)));
        assert!(!after["catalog"]
            .iter()
            .any(|r| r.contains(&format!("\"{tt_key}\" =>"))));
        assert_ne!(after["redb_tables"], before["redb_tables"]);
        // 台帳は行数が変わらず、正引きの表の鍵だけが付け替わる（逆引きの値は符号化済みで文字列では見ない）。
        // 鍵は引用符で囲んで完全一致にする（SERIAL の SEQUENCE 名が表名を含むため）。
        for section in ["oid_ledger_forward", "oid_ledger_reverse"] {
            assert_eq!(after[section].len(), before[section].len(), "{section}");
        }
        let fwd = &after["oid_ledger_forward"];
        assert!(fwd.iter().any(|r| r.contains(&format!("\"{uu_key}\""))));
        assert!(!fwd.iter().any(|r| r.contains(&format!("\"{tt_key}\""))));

        let (fired, after) =
            fired_sites_leaving_catalog(&core, "ALTER TABLE s.tt DROP CONSTRAINT tt_n", &before);
        assert_eq!(
            fired,
            BTreeSet::from([
                "ddl_final",
                "key_index_scan_10",
                "key_index_scan_5",
                "referencing_fks_decode",
                "referencing_fks_scan",
                "required_index_names_scan"
            ]),
            "drop constraint"
        );
        assert_ne!(after["catalog"], before["catalog"]);

        // 中断の後も元の名前・制約が残り、同じ文が成功する。
        run("ALTER TABLE s.tt DROP CONSTRAINT tt_n");
        run("ALTER TABLE s.tt RENAME TO uu");
    }

    /// SQL 層の Tx 内 `SET SCHEMA` から本体の確認点に到達し、中断の後に元の SCHEMA のまま残る（Issue #4026）。
    #[test]
    fn sql_layer_schema_set_schema_fires_sites() {
        let (core, _g) = setup("orphan-set-schema-sql");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        run("CREATE SCHEMA s1");
        run("CREATE SCHEMA s2");
        run("CREATE TABLE s1.tt (id BIGINT PRIMARY KEY, n INTEGER, k SERIAL)");
        run("CREATE INDEX tt_n ON s1.tt (n)");
        let before = snapshot_committed(&core);
        for section in ["oid_ledger_forward", "oid_ledger_reverse"] {
            // setup のロール・ポリシー等の行と、SCHEMA 2 件、表・索引・SERIAL の行、表の行型・配列型・PK・既定値。
            assert_eq!(before[section].len(), 13, "{section}");
        }
        let (fired, after) =
            fired_sites_leaving_catalog(&core, "ALTER TABLE s1.tt SET SCHEMA s2", &before);
        for site in ["schema_alive_scan_1", "set_schema_scan_1", "ddl_final"] {
            assert!(fired.contains(site), "{site}: {fired:?}");
        }
        // 完走時は 全行が同じ件数のまま、キーだけが付け替わる。
        for section in ["oid_ledger_forward", "oid_ledger_reverse"] {
            assert_eq!(after[section].len(), 13, "{section}");
            assert_ne!(after[section], before[section], "{section}");
        }
        // 中断の後も元の SCHEMA に残り、移せる（毎回 ROLLBACK 済み）。
        run("ALTER TABLE s1.tt SET SCHEMA s2");
    }

    /// 親が疑似列 `id` を持つ従来方式（`Storage::create_table` の既定）の表で、子の FK が `id` を参照し、
    /// 子に非 NULL 行があると、`ADD FOREIGN KEY` の全行検証は `RequiredParentKeys::Ids` の腕（`constraint_scan_2`）を
    /// 通る。対照: 列参照の FK（`stride_sites_each_fire_for_rename_and_type_change` の `REFERENCES t (body)`）の
    /// 全集合にはこの確認点が無い。
    #[test]
    fn add_foreign_key_to_legacy_id_parent_fires_id_lookup_site() {
        let (core, _g) = setup("orphan-fk-id");
        let storage = core.storage_for_test();
        let parent = TableSchema::new("lp", vec![ColumnDef::new("k", ColumnType::Integer, true)]);
        storage.create_table(&parent).expect("legacy parent");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx(), &mut operator(), sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        };
        run("INSERT INTO lp (id, k) VALUES (1, 1) USING OPERATION_ID 'op-lp1'");
        run("CREATE TABLE lc (id BIGINT PRIMARY KEY, p BIGINT)");
        run("INSERT INTO lc (id, p) VALUES (1, 1) USING OPERATION_ID 'op-lc1'");
        let got = first_fired_sites(
            &core,
            "ALTER TABLE lc ADD FOREIGN KEY (p) REFERENCES lp (id)",
        );
        assert!(got.contains("constraint_scan_2"), "{got:?}");
    }
}
