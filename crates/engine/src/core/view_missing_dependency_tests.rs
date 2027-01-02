//! 依存先が既に無いビューの読み取りの応答（TABLE-18 のポインタ。Issue #4584）。依存の記録が漏れていた版が
//! 残しうる状態を、カタログの行を直接消して作る。`EngineCore` の SQL 入口を通す。

use super::EngineCore;
use crate::catalog::role::{RoleAttributes, RoleDef};
use crate::kernel::CpuScalarProvider;
use crate::policy::PolicyContext;
use crate::sql::mode::SessionState;
use crate::storage::{Storage, Visibility};
use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

fn run(core: &EngineCore, sql: &str) -> Result<(), (String, String)> {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    core.execute_sql_in_session(&ctx, &mut session, sql)
        .map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.client_message()))
}

#[test]
fn reading_a_view_whose_dependency_is_gone_reports_undefined_table() {
    let path = unique_db_path("view-missing-dependency");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for sql in [
            "CREATE TABLE a (embedding VECTOR(2), k INTEGER)",
            "CREATE TABLE \"lateral\" (embedding VECTOR(2), k INTEGER, x INTEGER)",
            "CREATE VIEW v AS SELECT s.x FROM a, \
             LATERAL (SELECT x FROM \"lateral\" WHERE k = a.k) s LIMIT 5",
            "CREATE VIEW over_v AS SELECT x FROM v LIMIT 5",
            "CREATE VIEW simple_over_v AS SELECT x FROM v",
            "CREATE VIEW over_simple AS SELECT x FROM simple_over_v LIMIT 5",
            "CREATE VIEW limited AS SELECT x FROM \"lateral\" LIMIT 5",
        ] {
            run(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
    {
        let storage = Storage::open(&path).expect("reopen storage");
        let write_txn = storage.db().begin_write().expect("begin write");
        {
            let mut catalog = write_txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("catalog"))
                .expect("open catalog");
            assert!(catalog.remove("lateral").expect("remove").is_some());
        }
        write_txn.commit().expect("commit");
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    for view in ["v", "over_v", "simple_over_v", "over_simple", "limited"] {
        let err = run(&core, &format!("SELECT * FROM {view} LIMIT 5"))
            .expect_err("the dependency is gone");
        let message =
            format!("undefined table: a relation read by view \"{view}\" no longer exists");
        assert_eq!(err, ("42P01".to_string(), message), "{view}");
    }
}

/// ロールに束縛したセッション。ビューだけに `SELECT` を持つロールへ定義の中の名前を出さず、権限の無い
/// ロールは依存先の有無によらず `42501`。所有者がロールのビューは、欠けた表への所有者の権限を
/// 確かめられないので `42501`、所有者の記録が無いビューは固定文の `42P01`。
#[test]
fn a_role_learns_nothing_about_the_view_body_from_a_missing_dependency() {
    for owned in [true, false] {
        assert_role_answers(owned);
    }
}

fn assert_role_answers(owned: bool) {
    let path = unique_db_path("view-missing-dependency-role");
    let _guard = CleanupGuard(path.clone());
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let bound = |id: u64| {
        let mut s = SessionState::default();
        s.bind_role_ids(id, id);
        assert!(s.bind_resolution_tenant("t1"));
        s
    };
    let views = ["v", "over_v", "simple_over_v", "limited"];
    let read = |core: &EngineCore, id: u64, view: &str| {
        core.execute_sql_in_session(
            &ctx,
            &mut bound(id),
            &format!("SELECT * FROM {view} LIMIT 5"),
        )
        .map(|_| ())
        .map_err(|e| (e.wire_code().to_string(), e.client_message()))
    };
    let (owner, reader, stranger);
    {
        let storage = Storage::open(&path).expect("open storage");
        let role = |name: &str| {
            storage
                .create_role(
                    "t1",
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
        };
        (owner, reader, stranger) = (role("owner_r"), role("reader_r"), role("stranger_r"));
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for sql in [
            "CREATE TABLE a (embedding VECTOR(2), k INTEGER)",
            "CREATE TABLE \"lateral\" (embedding VECTOR(2), k INTEGER, x INTEGER)",
            "CREATE VIEW v AS SELECT s.x FROM a, \
             LATERAL (SELECT x FROM \"lateral\" WHERE k = a.k) s LIMIT 5",
            "CREATE VIEW over_v AS SELECT x FROM v LIMIT 5",
            "CREATE VIEW simple_over_v AS SELECT x FROM v",
            "CREATE VIEW limited AS SELECT x FROM \"lateral\" LIMIT 5",
            "GRANT SELECT ON a TO owner_r",
            "GRANT SELECT ON \"lateral\" TO owner_r",
            "GRANT SELECT ON v TO reader_r",
            "GRANT SELECT ON over_v TO reader_r",
            "GRANT SELECT ON simple_over_v TO reader_r",
            "GRANT SELECT ON limited TO reader_r",
            "CREATE TABLE sink (embedding VECTOR(2), x INTEGER)",
            "GRANT SELECT, DELETE ON sink TO reader_r",
            "GRANT DELETE ON limited TO reader_r",
        ] {
            // 所有者の記録を持たないビューは、ロールに束縛しないセッションで作る。
            let mut session = if owned || !sql.starts_with("CREATE VIEW") {
                bound(owner)
            } else {
                SessionState::default()
            };
            session.allow_ddl();
            core.execute_sql_in_session(&ctx, &mut session, sql)
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        for view in views {
            assert_eq!(read(&core, reader, view), Ok(()), "{view}");
            assert_eq!(
                read(&core, stranger, view).map_err(|e| e.0),
                Err("42501".to_string())
            );
        }
    }
    {
        let storage = Storage::open(&path).expect("reopen storage");
        let write_txn = storage.db().begin_write().expect("begin write");
        {
            let mut catalog = write_txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("catalog"))
                .expect("open catalog");
            assert!(catalog.remove("lateral").expect("remove").is_some());
        }
        write_txn.commit().expect("commit");
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let mut wrong = Vec::new();
    for view in views {
        assert_eq!(
            read(&core, stranger, view).map_err(|e| e.0),
            Err("42501".to_string()),
            "{view}"
        );
        let want = if owned {
            (
                "42501".to_string(),
                "permission denied for relation".to_string(),
            )
        } else {
            (
                "42P01".to_string(),
                format!("undefined table: a relation read by view \"{view}\" no longer exists"),
            )
        };
        let got = read(&core, reader, view);
        if got != Err(want) {
            wrong.push(format!("{view}: {got:?}"));
        }
    }
    // `MERGE` も権限の判定が先。`v` は読むだけ、`limited` は `DELETE` も持つ。
    let denied = "42501: permission denied for relation";
    for (id, view) in [
        (reader, "v"),
        (reader, "limited"),
        (stranger, "v"),
        (stranger, "limited"),
    ] {
        let using =
            format!("MERGE INTO sink AS s USING {view} ON s.x = {view}.x WHEN MATCHED THEN DELETE");
        let into =
            format!("MERGE INTO {view} USING sink AS s ON {view}.x = s.x WHEN MATCHED THEN DELETE");
        let want_using = if id == reader && !owned {
            format!("42P01: undefined table: a relation read by view \"{view}\" no longer exists")
        } else {
            denied.to_string()
        };
        let want_into = if id == reader && view == "limited" && !owned {
            "55000: cannot merge into view".to_string()
        } else {
            denied.to_string()
        };
        for (sql, want) in [(using, want_using), (into, want_into)] {
            let got = simple(&core, &mut bound(id), false, &sql);
            if got != want {
                wrong.push(format!("{sql} (role {id}): {got}"));
            }
            let got = extended(&core, &mut bound(id), &sql);
            if !got.ends_with(&want) {
                wrong.push(format!("extended {sql} (role {id}): {got}"));
            }
        }
    }
    // 読み取りと書き込みのほかの経路も、所有者がロールなら `42501`。
    let gone_limited =
        "42P01: undefined table: a relation read by view \"limited\" no longer exists";
    let (read_want, write_want) = if owned {
        (denied, denied)
    } else {
        (gone_limited, "55000: cannot delete from view")
    };
    for (txn, sql) in [
        (false, "SELECT count(*) FROM limited"),
        (false, "EXPLAIN SELECT x FROM limited LIMIT 5"),
        (true, "DECLARE c CURSOR FOR SELECT x FROM limited LIMIT 5"),
    ] {
        let got = simple(&core, &mut bound(reader), txn, sql);
        if got != read_want {
            wrong.push(format!("{sql}: {got}"));
        }
    }
    let delete = "DELETE FROM limited WHERE x = 1";
    let got = simple(&core, &mut bound(reader), false, delete);
    if got != write_want {
        wrong.push(format!("{delete}: {got}"));
    }
    let copy = "COPY (SELECT x FROM limited LIMIT 5) TO STDOUT";
    let got = match core.begin_copy(&ctx, &bound(reader), copy) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.wire_code(), e.client_message()),
    };
    if got != read_want {
        wrong.push(format!("{copy}: {got}"));
    }
    assert!(wrong.is_empty(), "owned={owned}: {wrong:#?}");
}

/// SCHEMA 配下のビューは、文言に内部キーではなく `<schema>.<name>` を出す。
#[test]
fn a_view_in_a_schema_is_named_by_its_qualified_name() {
    let path = unique_db_path("view-missing-dependency-schema");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for sql in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.a (embedding VECTOR(2), k INTEGER)",
            "CREATE TABLE s.gone_t (embedding VECTOR(2), k INTEGER, x INTEGER)",
            "CREATE TABLE sink (embedding VECTOR(2), x INTEGER)",
            "CREATE VIEW s.v AS SELECT q.x FROM s.a a, \
             LATERAL (SELECT x FROM s.gone_t WHERE k = a.k) q LIMIT 5",
        ] {
            run(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }
    {
        let storage = Storage::open(&path).expect("reopen storage");
        let write_txn = storage.db().begin_write().expect("begin write");
        {
            let mut catalog = write_txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("catalog"))
                .expect("open catalog");
            let keys: Vec<String> = redb::ReadableTable::iter(&catalog)
                .expect("iter")
                .map(|e| e.expect("entry").0.value().to_string())
                .filter(|k| k.ends_with(".gone_t"))
                .collect();
            let [key] = keys.as_slice() else {
                panic!("one schema table: {keys:?}");
            };
            assert!(catalog.remove(key.as_str()).expect("remove").is_some());
        }
        write_txn.commit().expect("commit");
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let read = "42P01: undefined table: a relation read by view \"s.v\" no longer exists";
    for (sql, want) in [
        ("SELECT x FROM s.v LIMIT 5", read),
        (
            "MERGE INTO sink AS t USING s.v AS q ON t.x = q.x WHEN MATCHED THEN DELETE",
            read,
        ),
        (
            "MERGE INTO s.v AS q USING sink AS t ON q.x = t.x WHEN MATCHED THEN DELETE",
            "55000: cannot merge into view",
        ),
    ] {
        let mut session = SessionState::default();
        session.allow_ddl();
        assert_eq!(simple(&core, &mut session, false, sql), want, "{sql}");
    }
}

/// `SELECT x FROM v` を拡張クエリの Parse → Describe → Execute で流し、最初に失敗した段と応答を返す。
fn extended(core: &EngineCore, session: &mut SessionState, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut txn = core.new_session_transaction();
    let shown = |stage: &str, e: crate::sql::allowlist::SqlSurfaceError| {
        format!("{stage} {}: {}", e.wire_code(), e.client_message())
    };
    let prepared = match core.parse_sql_prepared_with_declared_in_session(session, sql, &[]) {
        Ok(p) => std::sync::Arc::new(p),
        Err(e) => return shown("parse", e),
    };
    if let Err(e) = core.describe_prepared_in_txn(session, &txn, &prepared) {
        return shown("describe", e);
    }
    let bound = prepared.dummy_parsed.clone();
    match core.execute_prepared_in_txn(&ctx, session, &mut txn, &prepared, &bound) {
        Ok(_) => "ok".to_string(),
        Err(e) => shown("execute", e),
    }
}

/// 1 文を簡易クエリで流す（`txn` が `true` なら明示 Tx の中で流す）。
fn simple(core: &EngineCore, session: &mut SessionState, txn: bool, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut t = core.new_session_transaction();
    if txn {
        core.execute_sql_in_txn(&ctx, session, &mut t, "BEGIN")
            .expect("begin");
    }
    match core.execute_sql_in_txn(&ctx, session, &mut t, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.wire_code(), e.client_message()),
    }
}

/// 1 文を Tx を持たない入口で流す。
fn in_session(core: &EngineCore, session: &mut SessionState, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    core.load_session_udfs(&ctx, session)
        .expect("load functions");
    match core.execute_sql_in_session(&ctx, session, sql) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.wire_code(), e.client_message()),
    }
}

/// どの経路でも欠けた relation の名前は出ない。読み取りは `42P01`、書き込みは `55000`。
#[test]
fn every_path_answers_without_naming_the_missing_relation() {
    let path = unique_db_path("view-missing-dependency-paths");
    let _guard = CleanupGuard(path.clone());
    {
        let storage = Storage::open(&path).expect("open storage");
        let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
        for sql in [
            "CREATE TABLE a (embedding VECTOR(2), k INTEGER)",
            "CREATE TABLE gone_t (embedding VECTOR(2), k INTEGER, x INTEGER)",
            "CREATE TABLE sink (embedding VECTOR(2), x INTEGER)",
            "CREATE VIEW v AS SELECT s.x FROM a, \
             LATERAL (SELECT x FROM gone_t WHERE k = a.k) s LIMIT 5",
            "CREATE MATERIALIZED VIEW mv AS SELECT x FROM v LIMIT 5",
            "CREATE FUNCTION f() RETURNS INTEGER LANGUAGE plpgsql AS $$ \
             DECLARE r integer; BEGIN SELECT x INTO r FROM v LIMIT 1; RETURN r; END $$",
        ] {
            run(&core, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        // 占有と `COPY FROM` の応答は、健全なビューでも同じ。
        let mut session = SessionState::default();
        assert_eq!(simple(&core, &mut session, true, "LOCK TABLE v"), "ok");
        assert_eq!(
            extended(&core, &mut session, "COPY v (x) FROM STDIN"),
            "parse 42P01: undefined table: v"
        );
    }
    {
        let storage = Storage::open(&path).expect("reopen storage");
        let write_txn = storage.db().begin_write().expect("begin write");
        {
            let mut catalog = write_txn
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("catalog"))
                .expect("open catalog");
            assert!(catalog.remove("gone_t").expect("remove").is_some());
        }
        write_txn.commit().expect("commit");
    }
    let storage = Storage::open(&path).expect("reopen storage");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let session = || {
        let mut s = SessionState::default();
        s.allow_ddl();
        s
    };
    const GONE: &str = "undefined table: a relation read by view \"v\" no longer exists";
    let read = format!("42P01: {GONE}");
    let mut wrong = Vec::new();
    let mut check = |sql: &str, got: String, want: &str| {
        if got != want || got.contains("gone_t") {
            wrong.push(format!("{sql} => {got}, want {want}"));
        }
    };
    for (txn, sql) in [
        (false, "SELECT x FROM v LIMIT 5"),
        (false, "SELECT count(*) FROM v"),
        (false, "SELECT a.k FROM a JOIN v ON a.k = v.x LIMIT 5"),
        (false, "EXPLAIN SELECT x FROM v LIMIT 5"),
        (false, "INSERT INTO sink (id, x) SELECT x, x FROM v LIMIT 5"),
        (true, "DECLARE c CURSOR FOR SELECT x FROM v LIMIT 5"),
        (false, "REFRESH MATERIALIZED VIEW mv"),
        (
            false,
            "MERGE INTO sink AS s USING v ON s.x = v.x WHEN MATCHED THEN DELETE",
        ),
    ] {
        check(sql, simple(&core, &mut session(), txn, sql), &read);
    }
    // 書き込みの入口ごと（`WHERE` の副問い合わせ・`LOCK`・`COPY FROM` を含む）。
    for sql in [
        "DELETE FROM sink WHERE x IN (SELECT x FROM v LIMIT 5)",
        "UPDATE sink SET x = 1 WHERE x IN (SELECT x FROM v LIMIT 5)",
    ] {
        check(sql, simple(&core, &mut session(), false, sql), &read);
    }
    for (sql, want) in [
        (
            "MERGE INTO v USING sink AS s ON v.x = s.x WHEN MATCHED THEN DELETE",
            "55000: cannot merge into view",
        ),
        (
            "INSERT INTO v (x) VALUES (1)",
            "55000: cannot insert into view",
        ),
        (
            "UPDATE v SET x = 1 WHERE x = 1",
            "55000: cannot update view",
        ),
        (
            "DELETE FROM v WHERE x = 1",
            "55000: cannot delete from view",
        ),
        // 行を直接持たないビューは、依存先の有無に関わらず `42809`。
        ("TRUNCATE v", "42809: wrong object type: v"),
    ] {
        check(sql, simple(&core, &mut session(), false, sql), want);
    }
    // PL/pgSQL の本体と、永続関数の呼び出しの入口。
    check(
        "SELECT f()",
        in_session(&core, &mut session(), "SELECT f()"),
        &read,
    );
    // 拡張クエリは Parse で拒否する。書き込みは Describe か Execute で拒否する。
    for (sql, want) in [
        ("SELECT x FROM v LIMIT 5", format!("parse {read}")),
        (
            "INSERT INTO sink (id, x) SELECT x, x FROM v LIMIT 5",
            format!("parse {read}"),
        ),
        (
            "MERGE INTO sink AS s USING v ON s.x = v.x WHEN MATCHED THEN DELETE",
            format!("parse {read}"),
        ),
        (
            "DELETE FROM v WHERE x = 1",
            "describe 55000: cannot delete from view".to_string(),
        ),
        (
            "COPY (SELECT x FROM v LIMIT 5) TO STDOUT",
            format!("parse {read}"),
        ),
        (
            "MERGE INTO v USING sink AS s ON v.x = s.x WHEN MATCHED THEN DELETE",
            "describe 55000: cannot merge into view".to_string(),
        ),
    ] {
        check(sql, extended(&core, &mut session(), sql), &want);
    }
    // 占有だけを取る `LOCK` と、表だけを対象にする `COPY FROM` は、依存先を名前にしない。
    check(
        "LOCK TABLE v",
        simple(&core, &mut session(), true, "LOCK TABLE v"),
        "ok",
    );
    let from = "COPY v (x) FROM STDIN";
    check(
        from,
        extended(&core, &mut session(), from),
        "parse 42P01: undefined table: v",
    );
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let copy = "COPY (SELECT x FROM v LIMIT 5) TO STDOUT";
    let got = match core.begin_copy(&ctx, &session(), copy) {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.wire_code(), e.client_message()),
    };
    check(copy, got, &read);
    assert_eq!(wrong, Vec::<String>::new());
    assert_eq!(run(&core, "DROP MATERIALIZED VIEW mv"), Ok(()));
    assert_eq!(run(&core, "DROP VIEW v"), Ok(()));
}

/// 依存の記録だけが列挙できる本文（保存時に修飾されない非修飾の外側参照）は、所有者がロールなら権限の
/// 判定が依存先を列挙できず `42501` のまま。作成の記録を広げても、読み取りの可否は変えない。
// intentional: docs/design/lateral-derived-table.md
#[test]
fn an_unrewritten_outer_reference_stays_denied_for_role_owned_views() {
    let path = unique_db_path("view-unrewritten-outer-ref");
    let _guard = CleanupGuard(path.clone());
    let ctx = PolicyContext::with_visibilities("t1", [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let storage = Storage::open(&path).expect("open storage");
    let owner = storage
        .create_role(
            "t1",
            &RoleDef {
                id: 0,
                name: "owner_r".to_string(),
                attributes: RoleAttributes::default(),
                connection_limit: -1,
                valid_until: None,
                scram_verifier: Vec::new(),
                legacy_phc: Vec::new(),
            },
        )
        .expect("role");
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    let as_owner = |sql: &str| {
        let mut s = SessionState::default();
        s.bind_role_ids(owner, owner);
        assert!(s.bind_resolution_tenant("t1"));
        s.allow_ddl();
        core.execute_sql_in_session(&ctx, &mut s, sql)
            .map(|_| ())
            .map_err(|e| e.wire_code().to_string())
    };
    for sql in [
        "CREATE TABLE a (embedding VECTOR(2), k INTEGER, k2 INTEGER)",
        "CREATE TABLE b (embedding VECTOR(2), k INTEGER, x INTEGER)",
        "CREATE VIEW v AS SELECT s.x FROM a, LATERAL (SELECT x FROM \
         (SELECT x, k FROM b) t WHERE k = a.k AND x = k2) s LIMIT 5",
        "GRANT SELECT ON a TO owner_r",
        "GRANT SELECT ON b TO owner_r",
    ] {
        assert_eq!(as_owner(sql), Ok(()), "{sql}");
    }
    assert_eq!(
        as_owner("SELECT x FROM v LIMIT 5"),
        Err("42501".to_string())
    );
}
