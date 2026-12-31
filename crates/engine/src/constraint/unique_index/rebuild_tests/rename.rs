//! `RENAME COLUMN` が永続の一意キー索引を作り直さず、マーカーだけを付け替えることの試験（TABLE-16、Issue #4661）。
//!
//! 最も重い誤りは、中身の欠けた・別の宣言のキーを持つ索引を有効と判定して重複を通すこと。付け替えた索引が、
//! 同じ DB の索引を消して作り直したものとバイト列で一致すること（[`assert_matches_rebuilt`]）と、重複が
//! `23505` になることの両方で確かめる。

use super::*;
use crate::kernel::CpuScalarProvider;
use crate::storage::change_log::CaptureLimits;
use crate::storage::Storage;

/// 名前が前方一致する組（`t1` と `t10`）を含める。付け替えのテナントの列挙が隣を飛ばさないことの確認。
pub(super) const TENANTS: [&str; 3] = ["t1", "t10", "t2"];

/// 主キー・複合 `UNIQUE`・式・列と式の混在・部分・式つきの部分索引を持つ表 `ux`。整数の除算の索引は以前の版で作った
/// もの（倍精度）、`ux_typed` は新しく作ったもの（型付きの計算）。
pub(super) fn seed_all_kinds(path: &Path) {
    let core = EngineCore::open(path).expect("create");
    for sql in [
        "CREATE TABLE ux (id INT PRIMARY KEY, a INT, k INT, v TEXT, UNIQUE (k, v))",
        "CREATE UNIQUE INDEX ux_half ON ux ((a / 2))",
        "CREATE UNIQUE INDEX ux_mix ON ux (k, (lower(v)))",
        "CREATE UNIQUE INDEX ux_part ON ux (k) WHERE a / 2 > 1",
        "CREATE UNIQUE INDEX ux_pexpr ON ux ((lower(v))) WHERE k > 3",
    ] {
        exec_float(&core, "t1", sql);
    }
    let typed = "CREATE UNIQUE INDEX ux_typed ON ux ((a * 2 + k)) WHERE a / 2 <> 0";
    exec(&core, "t1", typed).expect(typed);
    for tenant in TENANTS {
        let values: Vec<String> = (1..=ROWS)
            .map(|i| format!("({i}, {i}, {i}, 'V{i}')"))
            .collect();
        let sql = format!("INSERT INTO ux (id, a, k, v) VALUES {}", values.join(", "));
        exec(&core, tenant, &sql).expect("seed rows");
    }
}

pub(super) fn run(path: &Path, statements: &[&str]) {
    let core = EngineCore::open(path).expect("open");
    for sql in statements {
        exec(&core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// 列の位置の順（`id`, `a`, `k`, `v`）の今の名前。
pub(super) type Names<'a> = [&'a str; 4];

/// 既存の行と重なる書き込みが、どの種類の一意キーでも `23505` になり、重ならない書き込みは通ること。
pub(super) fn assert_enforced(core: &EngineCore, tenant: &str, names: Names<'_>, fresh: i32) {
    let [id, a, k, v] = names;
    let columns = format!("{id}, {a}, {k}, {v}");
    for (what, values) in [
        ("primary key", format!("7, {fresh}, {fresh}, 'n'")),
        ("expression", format!("{fresh}, 7, {fresh}, 'n'")),
        // `a / 2 > 1` を満たさないので部分索引の外。`(k, v)` の 2 本だけが拒否する。
        ("composite", format!("{fresh}, -{fresh}, 2, 'V2'")),
        ("partial", format!("{fresh}, {fresh}, 7, 'n'")),
        (
            "partial expression",
            format!("{fresh}, -{fresh}, {fresh}, 'v7'"),
        ),
        // `id` = 7 の行と `a * 2 + k` だけが同じ。
        (
            "typed expression",
            format!("{fresh}, {fresh}, {}, 'n'", 21 - 2 * fresh),
        ),
    ] {
        let sql = format!("INSERT INTO ux ({columns}) VALUES ({values})");
        assert_eq!(
            exec(core, tenant, &sql),
            Err("23505".to_string()),
            "{tenant} {what}: {sql}"
        );
    }
    let update = format!("UPDATE ux SET {a} = 7 WHERE {id} = 8");
    assert_eq!(exec(core, tenant, &update), Err("23505".to_string()));
    let ok = format!("INSERT INTO ux ({columns}) VALUES ({fresh}, {fresh}, {fresh}, 'n{fresh}')");
    exec(core, tenant, &ok).unwrap_or_else(|e| panic!("{tenant}: {ok}: {e}"));
}

pub(super) fn delete_index_table(path: &Path) {
    let db = redb::Database::create(path).expect("open raw");
    let txn = db.begin_write().expect("begin");
    let name = crate::catalog::user_uniq_table_name("ux");
    assert!(txn
        .delete_table(crate::catalog::user_uniq_table_def(&name))
        .expect("delete"));
    txn.commit().expect("commit");
}

/// 今の索引が、同じ DB から索引を消して作り直したものと、マーカーを含めて一致すること。両方へ同じ行を書いて
/// 比べる（作り直しは書き込みの中で起きる）。`path` 側が作り直されていないことは目印で確かめる。
pub(super) fn assert_matches_rebuilt(path: &Path, names: Names<'_>, fresh: i32) {
    let reference = unique_db_path("uniq-rename-reference");
    let _g = CleanupGuard(reference.clone());
    std::fs::copy(path, &reference).expect("copy");
    delete_index_table(&reference);
    for tenant in TENANTS {
        plant_sentinel(path, "ux", tenant);
    }
    for db in [path, reference.as_path()] {
        let mut storage = Storage::open(db).expect("open");
        if storage.change_log_required() {
            storage.enable_change_log().expect("enable");
        }
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for tenant in TENANTS {
            assert_enforced(&core, tenant, names, fresh);
        }
    }
    for tenant in TENANTS {
        let mut carried = entries(path, tenant);
        assert!(has_sentinel(&carried), "{tenant}: the index was rebuilt");
        carried.retain(|(k, _)| k.as_slice() != SENTINEL);
        let rebuilt = entries(&reference, tenant);
        assert!(marker(&rebuilt).is_some(), "{tenant}");
        assert_eq!(carried, rebuilt, "{tenant}");
    }
}

/// どの種類のキーの列を改名しても、作り直しと同じ索引を使い続ける。
#[test]
fn every_key_kind_is_carried_and_equals_a_rebuilt_index() {
    for (old, new, names) in [
        ("id", "id2", ["id2", "a", "k", "v"]),
        (
            "a",
            "a_much_longer_name",
            ["id", "a_much_longer_name", "k", "v"],
        ),
        ("k", "k2", ["id", "a", "k2", "v"]),
        ("v", "v2", ["id", "a", "k", "v2"]),
    ] {
        let path = unique_db_path("uniq-rename-kinds");
        let _g = CleanupGuard(path.clone());
        seed_all_kinds(&path);
        run(
            &path,
            &[&format!("ALTER TABLE ux RENAME COLUMN {old} TO {new}")],
        );
        assert_matches_rebuilt(&path, names, 1000);
    }
}

/// 往復（a→b→a）と 2 列の入れ替え。入れ替えの後は、名前ではなく元の列のキーで判定する。
#[test]
fn round_trip_and_swapped_names_keep_the_keys_of_the_original_columns() {
    let path = unique_db_path("uniq-rename-chain");
    let _g = CleanupGuard(path.clone());
    seed_all_kinds(&path);
    let before: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    run(
        &path,
        &[
            "ALTER TABLE ux RENAME COLUMN a TO b",
            "ALTER TABLE ux RENAME COLUMN b TO a",
        ],
    );
    let after: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    assert_eq!(after, before, "a round trip restores the same bytes");

    run(
        &path,
        &[
            "ALTER TABLE ux RENAME COLUMN a TO tmp",
            "ALTER TABLE ux RENAME COLUMN k TO a",
            "ALTER TABLE ux RENAME COLUMN tmp TO k",
        ],
    );
    assert_matches_rebuilt(&path, ["id", "k", "a", "v"], 1000);
}

/// 有効な索引だけを引き継ぐ。形式の版が古い・1 バイトだけ違うマーカーのテナントは、キーが欠けていても重複を
/// 通さない（マーカーを消し、次の書き込みで作り直す）。ほかのテナントの索引には影響しない。
#[test]
fn outdated_markers_are_removed_and_not_promoted_by_a_rename() {
    let corrupt: [fn(&mut Vec<u8>); 3] = [
        |m| {
            m.splice(0..4, (FORMAT_VERSION - 1).to_be_bytes());
        },
        |m| m.push(0),
        |m| {
            if let Some(last) = m.last_mut() {
                *last ^= 1;
            }
        },
    ];
    for change in corrupt {
        let path = unique_db_path("uniq-rename-outdated");
        let _g = CleanupGuard(path.clone());
        seed_all_kinds(&path);
        // `t10` は、合わないマーカーだけを残してキーを全部落とす。
        let mut broken: Entries = entries(&path, "t10")
            .into_iter()
            .filter(|(k, _)| k.as_slice() == MARKER_SUBKEY.as_slice())
            .collect();
        change(&mut broken[0].1);
        replace_entries(&path, "t10", &broken);
        run(&path, &["ALTER TABLE ux RENAME COLUMN a TO b"]);

        assert!(marker(&entries(&path, "t10")).is_none());
        let valid = entries(&path, "t1");
        assert!(marker(&valid).is_some());
        assert_eq!(valid.len(), entries(&path, "t2").len());
        let core = EngineCore::open(&path).expect("open");
        for tenant in TENANTS {
            assert_enforced(&core, tenant, ["id", "b", "k", "v"], 1000);
        }
    }
}

/// 制約を外して残った古いマーカーは、改名を重ねても有効にならない。
#[test]
fn marker_of_a_dropped_constraint_is_not_revived() {
    let path = unique_db_path("uniq-rename-dropped");
    let _g = CleanupGuard(path.clone());
    run(
        &path,
        &[
            "CREATE TABLE ux (id INT PRIMARY KEY, a INT, b INT, CONSTRAINT ua UNIQUE (a), CONSTRAINT ub UNIQUE (b))",
            "INSERT INTO ux (id, a, b) VALUES (1, 1, 1), (2, 2, 2)",
            "ALTER TABLE ux DROP CONSTRAINT ub",
            "ALTER TABLE ux RENAME COLUMN a TO c",
        ],
    );
    assert!(marker(&entries(&path, "t1")).is_none());
    let core = EngineCore::open(&path).expect("open");
    exec(&core, "t1", "INSERT INTO ux (id, c, b) VALUES (3, 3, 1)").expect("b is free");
    for sql in [
        "INSERT INTO ux (id, c, b) VALUES (4, 1, 4)",
        "INSERT INTO ux (id, c, b) VALUES (1, 4, 4)",
    ] {
        assert_eq!(exec(&core, "t1", sql), Err("23505".to_string()), "{sql}");
    }
}

/// 1 つの Tx で文を順に流し、文ごとに期待する符号（`None` は成功）と照合する。
pub(super) fn in_txn(core: &EngineCore, tenant: &str, steps: &[(&str, Option<&str>)]) {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    let mut txn = core.new_session_transaction();
    for (sql, expected) in steps {
        let got = core
            .execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code());
        assert_eq!(got.err(), *expected, "{sql}");
    }
}

/// 同じ Tx の中の書き込みと改名。改名の前に書いた行も含めて一意性を保ち、`ROLLBACK`・`ROLLBACK TO` で
/// 索引と宣言が一緒に戻る。
#[test]
fn rename_inside_a_transaction_commits_and_rolls_back_with_the_index() {
    const FAIL: Option<&str> = Some("23505");
    let path = unique_db_path("uniq-rename-txn");
    let _g = CleanupGuard(path.clone());
    seed_all_kinds(&path);
    let before: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    {
        let core = EngineCore::open(&path).expect("open");
        in_txn(
            &core,
            "t1",
            &[
                ("BEGIN", None),
                (
                    "INSERT INTO ux (id, a, k, v) VALUES (500, 500, 500, 'x')",
                    None,
                ),
                ("ALTER TABLE ux RENAME COLUMN a TO b", None),
                (
                    "INSERT INTO ux (id, b, k, v) VALUES (501, 501, 501, 'y')",
                    None,
                ),
                ("ROLLBACK", None),
            ],
        );
    }
    let after: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    assert_eq!(after, before, "a rolled back rename leaves no trace");
    {
        let core = EngineCore::open(&path).expect("open");
        in_txn(
            &core,
            "t1",
            &[
                ("BEGIN", None),
                (
                    "INSERT INTO ux (id, a, k, v) VALUES (500, 500, 500, 'x')",
                    None,
                ),
                ("SAVEPOINT s", None),
                ("ALTER TABLE ux RENAME COLUMN a TO b", None),
                (
                    "INSERT INTO ux (id, b, k, v) VALUES (501, 501, 501, 'y')",
                    None,
                ),
                ("ROLLBACK TO s", None),
                // 戻した行のキーは空き、Tx の前半の行のキーは使用中。
                (
                    "INSERT INTO ux (id, a, k, v) VALUES (501, 501, 501, 'y')",
                    None,
                ),
                ("SAVEPOINT s2", None),
                (
                    "INSERT INTO ux (id, a, k, v) VALUES (502, 500, 502, 'z')",
                    FAIL,
                ),
                ("ROLLBACK TO s2", None),
                ("ALTER TABLE ux RENAME COLUMN a TO b", None),
                ("SAVEPOINT s3", None),
                (
                    "INSERT INTO ux (id, b, k, v) VALUES (502, 500, 502, 'z')",
                    FAIL,
                ),
                ("ROLLBACK TO s3", None),
                (
                    "INSERT INTO ux (id, b, k, v) VALUES (503, 7, 503, 'w')",
                    FAIL,
                ),
                ("ROLLBACK TO s3", None),
                (
                    "INSERT INTO ux (id, b, k, v) VALUES (504, 504, 504, 'u')",
                    None,
                ),
                ("COMMIT", None),
            ],
        );
    }
    assert_matches_rebuilt(&path, ["id", "b", "k", "v"], 1000);
}

/// `sql` が通る確認点の数。成功する文に使う。
fn count_checks(path: &Path, sql: &str) -> u32 {
    let core = EngineCore::open(path).expect("open");
    let _probe = crate::interrupt::install_fire_after_checks_counting_immediate(u32::MAX);
    exec(&core, "t1", sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    crate::interrupt::checks_seen()
}

/// 改名をどの確認点で中断しても、宣言も索引も変わらない。
#[test]
fn interrupted_rename_changes_nothing() {
    const RENAME: &str = "ALTER TABLE ux RENAME COLUMN a TO b";
    let path = unique_db_path("uniq-rename-interrupt");
    let _g = CleanupGuard(path.clone());
    seed_all_kinds(&path);
    let renamed = unique_db_path("uniq-rename-interrupt-count");
    let _g2 = CleanupGuard(renamed.clone());
    std::fs::copy(&path, &renamed).expect("copy");
    let before: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    let total = count_checks(&renamed, RENAME);
    assert!(total > 0);
    {
        let core = EngineCore::open(&path).expect("open");
        for n in 0..total {
            let _probe = crate::interrupt::install_fire_after_checks_counting_immediate(n);
            let result = exec(&core, "t1", RENAME);
            assert_eq!(result, Err("57014".to_string()), "check {n}");
        }
        exec(&core, "t1", "SELECT a FROM ux WHERE id = 1").expect("the old name remains");
    }
    let after: Vec<Entries> = TENANTS.iter().map(|t| entries(&path, t)).collect();
    assert_eq!(after, before);
    run(&path, &[RENAME]);
    assert_matches_rebuilt(&path, ["id", "b", "k", "v"], 1000);
}

/// 変更ログの上限を小さくして開く。索引の作り直し（1 行で 6 キー）は収まらず、1 行の書き込みは収まる。
pub(super) fn open_limited(path: &Path) -> EngineCore {
    open_with_max_keys(path, 100)
}

/// 1 commit に積めるキーの数の上限を `max_keys` にして開く。
pub(super) fn open_with_max_keys(path: &Path, max_keys: usize) -> EngineCore {
    let mut storage = Storage::open(path).expect("open");
    storage
        .enable_change_log_with(CaptureLimits {
            max_keys,
            ..CaptureLimits::default()
        })
        .expect("enable");
    EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
}

/// 改名する列が、一意キーの 1 つの役割（制約・索引の素の列・式の中・述語）でだけ使われる表でも引き継ぐ。
#[test]
fn a_column_with_a_single_role_is_carried() {
    let expression = "CREATE UNIQUE INDEX ux_i ON ux (k, (lower(v)))";
    let partial = "CREATE UNIQUE INDEX ux_i ON ux (k) WHERE a > 0";
    let constraint = "ALTER TABLE ux ADD CONSTRAINT ux_c UNIQUE (k)";
    for (declare, column) in [
        (expression, "k"),
        (expression, "v"),
        (partial, "k"),
        (partial, "a"),
        (constraint, "k"),
        (constraint, "id"),
    ] {
        let path = unique_db_path("uniq-rename-single-role");
        let _g = CleanupGuard(path.clone());
        let values: Vec<String> = (1..=ROWS)
            .map(|i| format!("({i}, {i}, {i}, 'V{i}')"))
            .collect();
        run(
            &path,
            &[
                "CREATE TABLE ux (id INT PRIMARY KEY, a INT, k INT, v TEXT)",
                declare,
                &format!("INSERT INTO ux (id, a, k, v) VALUES {}", values.join(", ")),
                &format!("ALTER TABLE ux RENAME COLUMN {column} TO renamed"),
            ],
        );
        plant_sentinel(&path, "ux", "t1");
        let columns = ["id", "a", "k", "v"].map(|c| if c == column { "renamed" } else { c });
        let insert =
            |values: &str| format!("INSERT INTO ux ({}) VALUES ({values})", columns.join(", "));
        {
            let core = open_limited(&path);
            let case = format!("{declare} / {column}");
            exec(&core, "t1", &insert("1000, 1000, 1000, 'n'")).expect(&case);
            for duplicate in ["1001, 7, 7, 'V7'", "7, 1001, 1001, 'm'"] {
                let got = exec(&core, "t1", &insert(duplicate));
                assert_eq!(got, Err("23505".to_string()), "{case}: {duplicate}");
            }
        }
        assert!(
            has_sentinel(&entries(&path, "t1")),
            "{declare} / {column}: the index was rebuilt"
        );
    }
}

/// 変更ログの上限を超える大きさの索引でも、改名の後に 1 行の `INSERT`・`UPDATE`・`DELETE` ができる。
#[test]
fn writes_after_a_rename_fit_the_change_log_limit() {
    let path = unique_db_path("uniq-rename-limit");
    let _g = CleanupGuard(path.clone());
    seed_all_kinds(&path);
    let core = open_limited(&path);
    for (old, new) in [("k", "k2"), ("a", "a2"), ("v", "v2"), ("id", "id2")] {
        exec(
            &core,
            "t1",
            &format!("ALTER TABLE ux RENAME COLUMN {old} TO {new}"),
        )
        .expect(old);
    }
    for tenant in TENANTS {
        assert_enforced(&core, tenant, ["id2", "a2", "k2", "v2"], 1000);
        for sql in [
            "UPDATE ux SET a2 = 2000 WHERE id2 = 8",
            "DELETE FROM ux WHERE id2 = 9",
            "INSERT INTO ux (id2, a2, k2, v2) VALUES (9, 9, 9, 'V9')",
        ] {
            exec(&core, tenant, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e}"));
        }
    }
}

/// 明示 Tx の中の作り直しが変更ログの上限に当たると、commit を待たずにその文が `54000` になる。作り終えて
/// いない索引で行を受け入れることは無く、自動コミットの文は作り直しを終えてから判定する。
#[test]
fn rebuild_over_the_change_log_limit_stops_in_the_statement() {
    let path = unique_db_path("uniq-rebuild-limit");
    let _g = CleanupGuard(path.clone());
    {
        let core = EngineCore::open(&path).expect("create");
        exec(&core, "t1", "CREATE TABLE ux (id INT PRIMARY KEY, a INT)").expect("create");
        // 確認の間隔（`OVERFLOW_CHECK_INTERVAL`）を超える行数。
        let values: Vec<String> = (1..=1000).map(|i| format!("({i}, {i})")).collect();
        let sql = format!("INSERT INTO ux (id, a) VALUES {}", values.join(", "));
        exec(&core, "t1", &sql).expect("rows");
    }
    downgrade(&path, "t1", |_| true);
    {
        let core = open_limited(&path);
        in_txn(
            &core,
            "t1",
            &[
                ("BEGIN", None),
                ("SAVEPOINT s", None),
                ("INSERT INTO ux (id, a) VALUES (5000, 1)", Some("54000")),
                // 戻せば上限の内側へ戻り、作り直しの要らない文は通る。
                ("ROLLBACK TO s", None),
                ("DELETE FROM ux WHERE id = 1000", None),
                ("COMMIT", None),
            ],
        );
        assert_eq!(
            exec(&core, "t1", "INSERT INTO ux (id, a) VALUES (7, 1)"),
            Err("23505".to_string()),
            "an unbuilt index is never used to accept a row"
        );
    }
    let rebuilt = entries(&path, "t1");
    assert_eq!(
        rebuilt.len(),
        999 * 2 + 1,
        "two keys per row and the marker"
    );
}

/// 作り直しは行ごと・消すキーごとに取り消しと期限を確かめる。中断した文は索引を途中の状態で残さず、
/// 中断が無くなれば次の書き込みが作り直す。自動コミットの文は期限で終わった後に 1 区切り進めるので、文の中の作り直し
/// だけを見るために、占有を持ち続ける明示 Tx（SAVEPOINT あり）で中断し、Tx ごと捨てる。
#[test]
fn rebuild_is_interruptible_and_leaves_nothing_behind() {
    const INSERT: &str = "INSERT INTO ux (id, a, k, v) VALUES (1000, 1000, 1000, 'n')";
    let copy_of = |path: &Path| {
        let copy = unique_db_path("uniq-rebuild-checks-copy");
        std::fs::copy(path, &copy).expect("copy");
        (CleanupGuard(copy.clone()), copy)
    };
    let valid = unique_db_path("uniq-rebuild-checks-valid");
    let _g = CleanupGuard(valid.clone());
    seed_all_kinds(&valid);
    let (_g2, outdated) = copy_of(&valid);
    downgrade(&outdated, "t1", |_| true);
    let before = entries(&outdated, "t1");

    // `after` 回目の確認点で中断する。戻り値は結果と、通った確認点の数。
    let interrupted = |path: &Path, after: u32| {
        let core = EngineCore::open(path).expect("open");
        let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
            .expect("valid tenant");
        let mut session = SessionState::default();
        let mut txn = core.new_session_transaction();
        for sql in ["BEGIN", "SAVEPOINT p"] {
            core.execute_sql_in_txn(&ctx, &mut session, &mut txn, sql)
                .expect(sql);
        }
        let _probe = crate::interrupt::install_fire_after_checks_counting_immediate(after);
        let result = core
            .execute_sql_in_txn(&ctx, &mut session, &mut txn, INSERT)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string());
        (result, crate::interrupt::checks_seen())
    };
    let count = |path: &Path| {
        let (result, checks) = interrupted(path, u32::MAX);
        assert_eq!(result, Ok(()));
        checks
    };
    let total = count(&outdated);
    let extra = total - count(&valid);
    let expected = before.len() as u32 + ROWS as u32;
    assert!(
        extra >= expected,
        "{extra} checks for {expected} entries and rows"
    );
    // 消去の途中と、作り直しの途中を含む間隔で中断する。
    for n in (0..total).step_by(37).chain([total - 1]) {
        let (result, _) = interrupted(&outdated, n);
        assert_eq!(result, Err("57014".to_string()), "check {n}");
    }
    assert_eq!(entries(&outdated, "t1"), before);
    run(&outdated, &[INSERT]);
    run(&valid, &[INSERT]);
    assert_eq!(entries(&outdated, "t1"), entries(&valid, "t1"));
}
