//! `sql4029_*` 共通の部品（Issue #4029。SQL-80・TABLE-27 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! 「#4029 の実装記録」）。SCHEMA 配下の索引・`DROP TABLE`・`ALTER TABLE` を明示 Tx に積んだ世界を、同じ DDL を
//! autocommit で確定させた世界（オラクル）と入口別に比べるための世界の組み立て・入口の helper・観測を持つ。

use std::sync::Arc;

use engine::core::{EngineCore, PreparedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

use crate::sql3737_common::{copy_in, rows_text};
use crate::sql3746_common::{ctx, ddl_session, ext_execute, ext_parse, new_core, shown, tx_as};
use crate::temp_db::CleanupGuard;

/// 入口。DDL・後続文をどの経路で流すか。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// 簡易クエリ。
    Simple,
    /// 拡張クエリ。流す文をその場で Parse する（DDL の後に Parse した文）。
    Ext,
    /// 拡張クエリ。DDL の前に Parse した文を、DDL の後に Bind・Execute する。
    ExtBefore,
}

/// 検査対象の DDL。
pub(crate) struct Ddl {
    pub(crate) name: &'static str,
    pub(crate) sql: &'static str,
}

pub(crate) const DDLS: &[Ddl] = &[
    Ddl {
        name: "create_index",
        sql: "CREATE INDEX i2 ON s.t (body)",
    },
    Ddl {
        name: "create_unique_index",
        sql: "CREATE UNIQUE INDEX u ON s.t (id)",
    },
    Ddl {
        name: "create_unique_index_body",
        sql: "CREATE UNIQUE INDEX ub ON s.t (body)",
    },
    Ddl {
        name: "drop_index",
        sql: "DROP INDEX s.i",
    },
    Ddl {
        name: "drop_table",
        sql: "DROP TABLE s.t",
    },
    Ddl {
        name: "alter_add_column",
        sql: "ALTER TABLE s.t ADD COLUMN c2 INTEGER DEFAULT 7",
    },
    Ddl {
        name: "alter_drop_column",
        sql: "ALTER TABLE s.t DROP COLUMN body",
    },
    Ddl {
        name: "alter_set_not_null",
        sql: "ALTER TABLE s.t ALTER COLUMN body SET NOT NULL",
    },
    Ddl {
        name: "alter_add_unique",
        sql: "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body)",
    },
];

/// 後続文の代表。
pub(crate) const FOLLOWS: &[&str] = &[
    "SELECT id FROM s.t ORDER BY id",
    "INSERT INTO s.t (id, body) VALUES (9, 'z')",
    "UPDATE s.t SET id = id WHERE id = 1",
    "DELETE FROM s.t WHERE id = 2",
];

/// 各テナントの世界。alice は `s.t`（id 1..3・`body` 索引 `s.i`）と共有の `public.t`（alice の行は id 100）。`others` が真なら bob・carol も
/// 同名の SCHEMA・表を別の行で持ち、bob だけが SCHEMA `bobonly` を持つ。
pub(crate) fn world(label: &str, others: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = new_core(label);
    let tenants: &[(&str, &[i64])] = if others {
        &[
            ("alice", &[1, 2, 3]),
            ("bob", &[1, 2, 3, 11]),
            ("carol", &[21]),
        ]
    } else {
        &[("alice", &[1, 2, 3])]
    };
    for (tenant, ids) in tenants {
        for q in [
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (id BIGINT PRIMARY KEY, body TEXT)",
            "CREATE INDEX i ON s.t (body)",
        ] {
            auto_ok_as(&core, tenant, q);
        }
        // 公開の表は全テナントで共有され、行がテナントで分かれる。
        if *tenant == "alice" {
            auto_ok_as(
                &core,
                tenant,
                "CREATE TABLE public.t (id BIGINT PRIMARY KEY)",
            );
        }
        for id in *ids {
            auto_ok_as(
                &core,
                tenant,
                &format!("INSERT INTO s.t (id, body) VALUES ({id}, 'b{id}')"),
            );
        }
        let pid = match *tenant {
            "alice" => 100,
            "bob" => 200,
            _ => 300,
        };
        auto_ok_as(
            &core,
            tenant,
            &format!("INSERT INTO public.t (id) VALUES ({pid})"),
        );
    }
    if others {
        auto_ok_as(&core, "bob", "CREATE SCHEMA bobonly");
        auto_ok_as(
            &core,
            "bob",
            "CREATE TABLE bobonly.t (id BIGINT PRIMARY KEY)",
        );
    }
    (core, g)
}

/// テナントの確定済みの状態の断面。`s.t` の行・列・`public.t` の行と、索引名・制約名（`i`・`i2`・`u`・`ub`・`u1`）の有無（同名の作成の応答）・`body` の NOT NULL 属性（NULL 挿入の応答）を返す。
/// 索引の探りは世界を変えるため、末尾でだけ呼ぶ。
pub(crate) fn state(core: &EngineCore, tenant: &str) -> String {
    let cols = match auto_as(core, tenant, "SELECT * FROM s.t LIMIT 1") {
        Ok(SqlOutcome::Query(q)) => format!("{:?}", q.columns),
        Ok(_) => "non-query".to_string(),
        Err(e) => e.wire_code().to_string(),
    };
    let mut out = format!(
        "s.t={:?} cols={cols} public.t={:?}",
        ids_of(core, tenant, "s.t"),
        ids_of(core, tenant, "public.t")
    );
    for probe in [
        "CREATE INDEX i ON s.t (body)",
        "CREATE INDEX i2 ON s.t (body)",
        "CREATE INDEX u ON s.t (id)",
        "CREATE UNIQUE INDEX ub ON s.t (body)",
        "ALTER TABLE s.t ADD CONSTRAINT u1 UNIQUE (body)",
        // NOT NULL 属性の有無（`SET NOT NULL` の確定・巻き戻しの差）。行を足すため最後に置く。
        "INSERT INTO s.t (id, body) VALUES (9999, NULL)",
    ] {
        let r = shown(&auto_as(core, tenant, probe));
        out.push_str(&format!(" | {}", r.split(':').next().unwrap_or("")));
    }
    out
}

/// 1 文の結果の表示（Tx の状態つき）。
pub(crate) fn shown_tx(
    r: &Result<SqlOutcome, SqlSurfaceError>,
    txn: &SessionTransaction<'_>,
) -> String {
    let body = match r {
        Ok(SqlOutcome::Query(q)) => format!("rows[{}]", rows_text(q)),
        Ok(SqlOutcome::Update(o)) => format!("UPDATE {}", o.rows_affected),
        Ok(SqlOutcome::Delete(o)) => format!("DELETE {}", o.rows_affected),
        other => shown(other),
    };
    format!("{body} [{:?}]", txn.status())
}

/// 解決テナントを束縛した、DDL 権限つきのセッション。
pub(crate) fn session_for(tenant: &str) -> SessionState {
    let mut s = ddl_session();
    assert!(s.bind_resolution_tenant(tenant));
    s
}

/// テナントの autocommit（束縛したセッション。他テナントの同名の表と混ざらない）。
pub(crate) fn auto_as(
    core: &EngineCore,
    tenant: &str,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_sql_in_session(&ctx(tenant), &mut session_for(tenant), sql)
}

pub(crate) fn auto_ok_as(core: &EngineCore, tenant: &str, sql: &str) {
    auto_as(core, tenant, sql).unwrap_or_else(|e| panic!("{tenant}: {sql}: {e:?}"));
}

pub(crate) fn auto_ok(core: &EngineCore, sql: &str) {
    auto_ok_as(core, "alice", sql);
}

/// 表の `id` 列の昇順。表が無ければ SQLSTATE を `Err` で返す。
pub(crate) fn ids_of(core: &EngineCore, tenant: &str, table: &str) -> Result<Vec<i64>, String> {
    match auto_as(
        core,
        tenant,
        &format!("SELECT id FROM {table} ORDER BY id LIMIT 1000"),
    ) {
        Ok(SqlOutcome::Query(q)) => Ok(rows_text(&q)
            .split(';')
            .filter(|c| !c.is_empty())
            .map(|c| c.parse().expect("integer id"))
            .collect()),
        Ok(other) => panic!("query expected: {other:?}"),
        Err(e) => Err(e.wire_code().to_string()),
    }
}

/// 束縛済みで DDL 権限を持つ alice のセッション。
pub(crate) fn alice_session() -> SessionState {
    session_for("alice")
}

/// 解決テナントを束縛した alice の明示 Tx を開始する（拡張クエリの名前解決に要る）。
pub(crate) fn begin_alice(core: &EngineCore) -> (SessionState, SessionTransaction<'_>) {
    let mut session = alice_session();
    let mut txn = core.new_session_transaction();
    tx_as(core, "alice", &mut session, &mut txn, "BEGIN").expect("BEGIN");
    (session, txn)
}

/// 入口 `entry` で 1 文を流す。`pre` は [`Entry::ExtBefore`] で DDL の前に Parse した文。
pub(crate) fn run_stmt<'a>(
    core: &'a EngineCore,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    entry: Entry,
    sql: &str,
    pre: Option<&Arc<PreparedSql>>,
) -> Result<SqlOutcome, SqlSurfaceError> {
    match (entry, pre) {
        (Entry::Simple, _) => tx_as(core, "alice", session, txn, sql),
        (Entry::ExtBefore, Some(p)) => ext_execute(core, "alice", session, txn, p),
        _ => {
            let p = ext_parse(core, session, txn, sql)?;
            ext_execute(core, "alice", session, txn, &p)
        }
    }
}

/// 暗黙 Tx（`BEGIN` を含まない複数文メッセージ）で `stmts` を順に流し、末尾に `copy`（1 行目が文、以降が本文）があれば
/// 流して確定する。失敗はメッセージ全体の破棄とセッションの復元。失敗は `<SQLSTATE>: <文言>`。
pub(crate) fn implicit(
    core: &EngineCore,
    stmts: &[&str],
    copy: Option<&str>,
) -> Result<(), String> {
    let mut session = alice_session();
    let before = session.clone();
    let mut txn = core.new_session_transaction();
    let fail = |txn: &mut SessionTransaction<'_>, session: &mut SessionState, m: String| {
        txn.abort_implicit();
        *session = before.clone();
        m
    };
    core.begin_implicit_transaction_for(&mut txn, &session, stmts)
        .map_err(|e| format!("{}: {e}", e.wire_code()))?;
    for sql in stmts {
        if let Err(e) = tx_as(core, "alice", &mut session, &mut txn, sql) {
            let m = format!("{}: {e}", e.wire_code());
            return Err(fail(&mut txn, &mut session, m));
        }
    }
    if let Some(c) = copy {
        let r = copy_in(core, "alice", &mut session, &mut txn, c);
        if !r.starts_with("COPY ") {
            return Err(fail(&mut txn, &mut session, r));
        }
    }
    match txn.commit_implicit(&mut session) {
        Ok(()) => Ok(()),
        Err(e) => {
            let m = format!("{}: {e}", e.wire_code());
            Err(fail(&mut txn, &mut session, m))
        }
    }
}
