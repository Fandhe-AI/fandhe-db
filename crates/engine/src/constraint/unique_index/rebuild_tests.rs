//! 永続の一意キー索引（`user_uniq/{table}`）の再構築の単体テスト（TABLE-16、Issue #4647。設計記録:
//! `docs/design/stored-definition-arithmetic.md`）。
//!
//! 索引の形式の版（[`FORMAT_VERSION`]）を上げると、既存のテナントは次の書き込みで索引を 1 回だけ作り直す。
//! ここでは、作り直しの前・途中・失敗後のどの状態でも、不完全なキーや古いキーで検査しないこと（重複を
//! `23505` で拒否する）と、作り直しがほかのテナントの索引に触れないことを固定する。古い状態は、DB を閉じて
//! から索引のバイト列を直接書き換えて作る。

use super::*;
use crate::core::EngineCore;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::Visibility;
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};
use std::path::Path;

/// 1 テナント分の索引の中身（サブキーと値。昇順）。
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

const ROWS: i32 = 40;

fn exec(core: &EngineCore, tenant: &str, sql: &str) -> Result<(), String> {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| e.wire_code().to_string())
}

/// 主キー・一意の式索引・部分一意索引を持つ表を作り、2 テナントに同じ値の行を入れて閉じる。
fn seed(path: &Path) {
    let core = EngineCore::open(path).expect("create");
    for sql in [
        "CREATE TABLE ux (id INT PRIMARY KEY, a INT, k INT)",
        "CREATE UNIQUE INDEX ux_half ON ux ((a / 2))",
        "CREATE UNIQUE INDEX ux_part ON ux (k) WHERE a / 2 > 1",
    ] {
        exec(&core, "t1", sql).expect(sql);
    }
    for tenant in ["t1", "t2"] {
        let values: Vec<String> = (1..=ROWS).map(|i| format!("({i}, {i}, {i})")).collect();
        let sql = format!("INSERT INTO ux (id, a, k) VALUES {}", values.join(", "));
        exec(&core, tenant, &sql).expect("seed rows");
    }
}

fn entries(path: &Path, tenant: &str) -> Entries {
    let db = redb::Database::create(path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    let out = {
        let name = crate::catalog::user_uniq_table_name("ux");
        let t = txn
            .open_table(crate::catalog::user_uniq_table_def(&name))
            .expect("index table");
        let all: Entries = t
            .range::<(&str, &[u8])>((tenant, &[][..])..)
            .expect("range")
            .map(|e| e.expect("entry"))
            .take_while(|(k, _)| k.value().0 == tenant)
            .map(|(k, v)| (k.value().1.to_vec(), v.value().to_vec()))
            .collect();
        all
    };
    txn.abort().expect("abort");
    out
}

/// テナントの索引の中身を `next` に置き換える。
fn replace_entries(path: &Path, tenant: &str, next: &Entries) {
    let current = entries(path, tenant);
    let db = redb::Database::create(path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    {
        let name = crate::catalog::user_uniq_table_name("ux");
        let mut t = txn
            .open_table(crate::catalog::user_uniq_table_def(&name))
            .expect("index table");
        for (k, _) in &current {
            t.remove((tenant, k.as_slice())).expect("remove");
        }
        for (k, v) in next {
            t.insert((tenant, k.as_slice()), v.as_slice())
                .expect("insert");
        }
    }
    txn.commit().expect("commit");
}

fn marker(entries: &Entries) -> Option<&Vec<u8>> {
    entries
        .iter()
        .find(|(k, _)| k.as_slice() == MARKER_SUBKEY.as_slice())
        .map(|(_, v)| v)
}

/// 版 4 のマーカーを持つ索引へ戻す。`keep` が偽を返すキーは落とす（古いキーが信用できない状態を作る）。
fn downgrade(path: &Path, tenant: &str, keep: impl Fn(&[u8]) -> bool) {
    let next = entries(path, tenant)
        .into_iter()
        .filter(|(k, _)| k.as_slice() == MARKER_SUBKEY.as_slice() || keep(k))
        .map(|(k, mut v)| {
            if k.as_slice() == MARKER_SUBKEY.as_slice() {
                v.splice(0..4, 4u32.to_be_bytes());
            }
            (k, v)
        })
        .collect();
    replace_entries(path, tenant, &next);
}

/// 既存の行と重なる 3 通りの書き込み（主キー・式索引・部分索引）が、どれも `23505` になること。
fn assert_duplicates_rejected(core: &EngineCore, tenant: &str) {
    for sql in [
        "INSERT INTO ux (id, a, k) VALUES (7, 1001, 1001)",
        "INSERT INTO ux (id, a, k) VALUES (1002, 7, 1002)",
        "INSERT INTO ux (id, a, k) VALUES (1003, 1003, 7)",
        "UPDATE ux SET a = 7 WHERE id = 8",
    ] {
        assert_eq!(exec(core, tenant, sql), Err("23505".to_string()), "{sql}");
    }
}

/// 版 4 のマーカーが付いたキーは、中身が欠けていても信用しない。作り直した後は、欠けの無い索引に戻る。
#[test]
fn outdated_version_is_rebuilt_even_when_its_keys_are_missing() {
    let path = unique_db_path("uniq-rebuild-outdated");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let full = entries(&path, "t1");
    assert_eq!(
        marker(&full).and_then(|m| m.get(..4)),
        Some(FORMAT_VERSION.to_be_bytes().as_slice())
    );
    downgrade(&path, "t1", |_| false);
    assert_eq!(entries(&path, "t1").len(), 1, "only the marker remains");

    let core = EngineCore::open(&path).expect("reopen");
    assert_duplicates_rejected(&core, "t1");
    // 拒否した文は索引を残さない（作り直しも一緒に取り消す）。成功した文で作り直しが残る。
    exec(&core, "t1", "DELETE FROM ux WHERE id = 40").expect("delete");
    exec(&core, "t1", "INSERT INTO ux (id, a, k) VALUES (40, 40, 40)").expect("insert");
    assert_duplicates_rejected(&core, "t1");
    drop(core);
    // 入れ直した行は内部の行番号が変わるので、行番号を含まない正引きのキーで比べる。
    let forward = |all: &Entries| -> Vec<Vec<u8>> {
        all.iter()
            .map(|(k, _)| k.clone())
            .filter(|k| k.first() == Some(&FORWARD_TAG))
            .collect()
    };
    let rebuilt = entries(&path, "t1");
    assert_eq!(marker(&rebuilt), marker(&full));
    assert_eq!(forward(&rebuilt), forward(&full));
    assert_eq!(rebuilt.len(), full.len());
}

/// マーカーの無い途中までの索引（作り直しの中断を想定）は、残っているキーの有無によらず作り直す。
#[test]
fn partially_built_index_without_a_marker_is_not_used() {
    let path = unique_db_path("uniq-rebuild-partial");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    let full = entries(&path, "t1");
    for keep in [0, 1, full.len() / 2, full.len().saturating_sub(2)] {
        let partial: Entries = full
            .iter()
            .filter(|(k, _)| k.as_slice() != MARKER_SUBKEY.as_slice())
            .take(keep)
            .cloned()
            .collect();
        replace_entries(&path, "t1", &partial);
        let core = EngineCore::open(&path).expect("reopen");
        assert_duplicates_rejected(&core, "t1");
        // 読み取りも、途中までの索引ではなく行から答える。
        exec(&core, "t1", "SELECT a FROM ux WHERE id = 7").expect("select");
        drop(core);
        assert_eq!(
            entries(&path, "t1"),
            partial,
            "a rejected write leaves no trace"
        );
    }
}

/// `t1` の最後の行のバイト列を置き換え、元の値を返す。`None` なら復号できない値にする。作り直しは行を昇順に
/// 読むので、前の行のキーを書いた後で失敗する。
fn set_last_row(path: &Path, bytes: Option<Vec<u8>>) -> Vec<u8> {
    let db = redb::Database::create(path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    let old = {
        let name = crate::catalog::user_rows_table_name("ux");
        let mut t = txn
            .open_table(crate::catalog::user_rows_table_def(&name))
            .expect("rows");
        let mut target = None;
        for e in t.range::<(&str, u64)>(("t1", 0)..).expect("range") {
            let (k, v) = e.expect("entry");
            if k.value().0 != "t1" {
                break;
            }
            target = Some((k.value().1, v.value().to_vec()));
        }
        let (id, old) = target.expect("last row");
        let next = bytes.unwrap_or_else(|| vec![0xff; 3]);
        t.insert(("t1", id), next.as_slice()).expect("insert");
        old
    };
    txn.commit().expect("commit");
    old
}

/// 作り直しの途中で失敗した文は、索引を途中の状態で残さない。原因が無くなれば、次の書き込みが作り直す。
#[test]
fn failed_rebuild_leaves_the_previous_index_untouched() {
    let path = unique_db_path("uniq-rebuild-failed");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    downgrade(&path, "t1", |_| true);
    let before = entries(&path, "t1");

    let good = set_last_row(&path, None);
    {
        // 対照: 索引が有効なら、壊れた行を読まない同じ文は成功する。下の失敗は作り直しの走査によるもの。
        let control = unique_db_path("uniq-rebuild-failed-control");
        let _g = CleanupGuard(control.clone());
        seed(&control);
        set_last_row(&control, None);
        let core = EngineCore::open(&control).expect("open control");
        exec(
            &core,
            "t1",
            "INSERT INTO ux (id, a, k) VALUES (1001, 1001, 1001)",
        )
        .expect("control");
    }
    {
        let core = EngineCore::open(&path).expect("reopen");
        for sql in [
            "INSERT INTO ux (id, a, k) VALUES (7, 1001, 1001)",
            "INSERT INTO ux (id, a, k) VALUES (1001, 1001, 1001)",
        ] {
            let code = exec(&core, "t1", sql).expect_err(sql);
            assert_eq!(code, "22000", "{sql}");
        }
        // 別のテナントの書き込みは影響を受けない。
        assert_duplicates_rejected(&core, "t2");
        exec(
            &core,
            "t2",
            "INSERT INTO ux (id, a, k) VALUES (1001, 1001, 1001)",
        )
        .expect("t2");
    }
    assert_eq!(
        entries(&path, "t1"),
        before,
        "the failed rebuild is rolled back"
    );

    set_last_row(&path, Some(good));
    let core = EngineCore::open(&path).expect("reopen");
    assert_duplicates_rejected(&core, "t1");
    exec(
        &core,
        "t1",
        "INSERT INTO ux (id, a, k) VALUES (1001, 1001, 1001)",
    )
    .expect("t1");
    drop(core);
    let after = entries(&path, "t1");
    assert_eq!(
        marker(&after).and_then(|m| m.get(..4)),
        Some(FORMAT_VERSION.to_be_bytes().as_slice())
    );
}

/// 作り直しは書いたテナントだけに及ぶ。両方のテナントが同時に書いても、それぞれの重複を拒否する。
#[test]
fn rebuild_is_confined_to_the_writing_tenant_and_safe_under_concurrent_writers() {
    let path = unique_db_path("uniq-rebuild-tenants");
    let _g = CleanupGuard(path.clone());
    seed(&path);
    // t1 はキーを全部落とした古い索引、t2 は中身のそろった古い索引。
    downgrade(&path, "t1", |_| false);
    downgrade(&path, "t2", |_| true);
    let t2_before = entries(&path, "t2");
    {
        let core = EngineCore::open(&path).expect("reopen");
        exec(
            &core,
            "t1",
            "INSERT INTO ux (id, a, k) VALUES (500, 500, 500)",
        )
        .expect("t1");
    }
    assert_eq!(
        entries(&path, "t2"),
        t2_before,
        "the other tenant is untouched"
    );

    downgrade(&path, "t1", |_| false);
    let core = EngineCore::open(&path).expect("reopen");
    let barrier = std::sync::Barrier::new(4);
    let accepted: Vec<(&str, usize)> = std::thread::scope(|s| {
        let handles: Vec<_> = ["t1", "t2", "t1", "t2"]
            .into_iter()
            .map(|tenant| {
                let (core, barrier) = (&core, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    let mut ok = 0;
                    for i in 0..20 {
                        // 2 本のスレッドが同じ新しい値を書く。成功は 1 本だけ。
                        let n = 2000 + i;
                        let sql = format!("INSERT INTO ux (id, a, k) VALUES ({n}, {n}, {n})");
                        match exec(core, tenant, &sql) {
                            Ok(()) => ok += 1,
                            Err(code) => assert_eq!(code, "23505"),
                        }
                        // 既存の行との重複は、いつ書いても拒否する。
                        let old = i % ROWS + 1;
                        let sql = format!("INSERT INTO ux (id, a, k) VALUES ({old}, 9000, 9000)");
                        assert_eq!(exec(core, tenant, &sql), Err("23505".to_string()));
                    }
                    (tenant, ok)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("writer"))
            .collect()
    });
    for tenant in ["t1", "t2"] {
        let total: usize = accepted
            .iter()
            .filter(|(t, _)| *t == tenant)
            .map(|(_, n)| n)
            .sum();
        assert_eq!(total, 20, "{tenant}");
        assert_duplicates_rejected(&core, tenant);
    }
}
