//! `sql4049_*` の追加テスト（Issue #4049。SQL-80・SQL-76 のポインタ。設計記録: `docs/design/explicit-transaction.md` の
//! 「#4049 の実装記録」）が共有する部品。DDL 済みの明示 Tx の `EXPLAIN [ANALYZE]` の残形（#3775 の VERBOSE、#3776 の CTE 経路、
//! #3777 の `UPDATE ... FROM`・`DELETE ... USING`、#3778 の `MERGE`、#4043〜#4045 の VERBOSE）を、拡張クエリの段
//! （Parse → Describe(S) → refresh → Bind → Describe(P) → Execute）ごとに観測する部品を持つ。
//!
//! wire-server の拡張クエリ経路（`extended_query.rs`）が呼ぶ engine の API を同じ順で呼ぶ。基準（オラクル）は
//! 「同じ DDL を autocommit で先に確定させた世界の、DDL を積んでいない Tx」。世界の下ごしらえ・簡約表示は
//! `sql4048_common`・`sql3743_common` を再利用する。

use std::sync::Arc;

use engine::core::PreparedSql;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;

pub(crate) use crate::sql3743_common::{auto, ctx, ok, operator, run, shown, world, World};
use crate::sql4048_common::norm;
pub(crate) use crate::sql4048_common::{
    begin_with_ddl, other_tenant_reads, seed, DDL, FORMS, READ_T, READ_U,
};

/// 拡張クエリで流す形。`(名前, 文, 束縛値)`。`$n` を含む形は Describe(S) の Parameterized 経路、含まない形は Parsed 経路を踏む。
pub(crate) type Form = (String, String, Vec<Option<Vec<u8>>>);

pub(crate) fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// 形の表。`sql4048_common::FORMS` の 8 形に、素の `EXPLAIN`・`$n` つき・`FORMAT JSON` の形を足す。
pub(crate) fn forms() -> Vec<Form> {
    let mut v: Vec<Form> = FORMS
        .iter()
        .map(|(n, q)| (n.to_string(), q.to_string(), vec![]))
        .collect();
    let mut add = |n: &str, q: String, vals: Vec<Option<Vec<u8>>>| v.push((n.to_string(), q, vals));
    add(
        "plain-update-from",
        "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.id".into(),
        vec![],
    );
    add(
        "plain-delete-using",
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id RETURNING t.id".into(),
        vec![],
    );
    add(
        "plain-merge",
        "EXPLAIN MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.id".into(),
        vec![],
    );
    add(
        "param-update-from",
        "EXPLAIN UPDATE t SET extra = u.body FROM u WHERE t.id = u.id AND t.id = $1 RETURNING t.id"
            .into(),
        vec![text("1")],
    );
    add(
        "param-delete-using",
        "EXPLAIN DELETE FROM t USING u WHERE t.id = u.id AND t.id = $1 RETURNING t.id".into(),
        vec![text("1")],
    );
    add(
        "param-verbose",
        "EXPLAIN SELECT id, extra FROM t WHERE id = $1".into(),
        vec![text("1")],
    );
    add(
        "json-update-from",
        "EXPLAIN (FORMAT JSON) UPDATE t SET extra = u.body FROM u WHERE t.id = u.id RETURNING t.extra".into(),
        vec![],
    );
    add(
        "json-merge",
        "EXPLAIN (FORMAT JSON) MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN UPDATE SET extra = u.body RETURNING t.extra".into(),
        vec![],
    );
    add(
        "json-cte-join",
        "EXPLAIN (FORMAT JSON) WITH c AS (SELECT id, extra FROM t) SELECT c.id, c.extra FROM c JOIN u ON c.id = u.id".into(),
        vec![],
    );
    v
}

/// Parse の時点。`BeforeDdl` は `BEGIN` の直後（DDL を積む前）、`AfterDdl` は DDL の後。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParseAt {
    BeforeDdl,
    AfterDdl,
}

/// 段ごとの観測。成功は列の Debug 表示（Describe）・`ok`（Parse・refresh・Bind）・簡約表示と Tx の状態（Execute）。
/// 失敗は `<SQLSTATE>: <文言>`。前段が失敗した後段は `-`（未到達）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stages {
    pub(crate) parse: String,
    pub(crate) describe_s: String,
    pub(crate) refresh: String,
    pub(crate) bind: String,
    pub(crate) describe_p: String,
    pub(crate) execute: String,
}

fn err(e: &SqlSurfaceError) -> String {
    format!("{}: {e}", e.wire_code())
}

pub(crate) fn columns_text(
    r: &Result<Option<Vec<engine::sql::exec::ColumnMeta>>, SqlSurfaceError>,
) -> String {
    match r {
        Ok(c) => format!("{c:?}"),
        Err(e) => err(e),
    }
}

/// 結果の公告列（簡易クエリの成功結果の列メタ）。
pub(crate) fn outcome_columns(r: &Result<SqlOutcome, SqlSurfaceError>) -> String {
    match r {
        Ok(SqlOutcome::Query(q)) | Ok(SqlOutcome::Explain(q)) => format!("{:?}", q.columns),
        Ok(o) => format!("{o:?}"),
        Err(e) => err(e),
    }
}

/// `BEGIN`（必要なら DDL）の前後どちらかで Parse した準備済み文と Tx を返す。
pub(crate) fn open<'a>(
    w: &'a World,
    s: &mut SessionState,
    ddl_in_tx: bool,
    at: ParseAt,
    sql: &str,
) -> (
    SessionTransaction<'a>,
    Result<Arc<PreparedSql>, SqlSurfaceError>,
) {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", s, &mut t, "BEGIN");
    let mut early = None;
    if at == ParseAt::BeforeDdl {
        early = Some(parse(w, s, &t, sql));
    }
    if ddl_in_tx {
        let r = run(&w.core, "alice", s, &mut t, DDL);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
    }
    let p = early.unwrap_or_else(|| parse(w, s, &t, sql));
    (t, p)
}

pub(crate) fn parse(
    w: &World,
    s: &SessionState,
    t: &SessionTransaction<'_>,
    sql: &str,
) -> Result<Arc<PreparedSql>, SqlSurfaceError> {
    w.core
        .parse_sql_prepared_with_declared_in_txn(s, t, sql, &[])
        .map(Arc::new)
}

/// 準備済み文から Describe(S)・refresh・Bind・Describe(P)・Execute を順に観測する。Execute は最後に 1 回だけ流す。
pub(crate) fn stages<'a>(
    w: &'a World,
    tenant: &str,
    s: &mut SessionState,
    t: &mut SessionTransaction<'a>,
    prepared: &Result<Arc<PreparedSql>, SqlSurfaceError>,
    values: &[Option<Vec<u8>>],
) -> Stages {
    let skip = || "-".to_string();
    let p = match prepared {
        Ok(p) => p,
        Err(e) => {
            return Stages {
                parse: err(e),
                describe_s: skip(),
                refresh: skip(),
                bind: skip(),
                describe_p: skip(),
                execute: skip(),
            }
        }
    };
    let describe_s = columns_text(&w.core.describe_prepared_in_txn(s, t, p));
    let mut st = Stages {
        parse: "ok".into(),
        describe_s,
        refresh: skip(),
        bind: skip(),
        describe_p: skip(),
        execute: skip(),
    };
    let refreshed = match w.core.refresh_prepared_in_txn(s, t, p) {
        Ok(r) => r,
        Err(e) => {
            st.refresh = err(&e);
            return st;
        }
    };
    st.refresh = "ok".into();
    let parsed = match w.core.bind_refreshed_in_txn(s, t, &refreshed, values) {
        Ok(x) => x,
        Err(e) => {
            st.bind = err(&e);
            return st;
        }
    };
    st.bind = "ok".into();
    st.describe_p = columns_text(&w.core.describe_parsed_in_txn(s, t, &parsed));
    let r = w
        .core
        .execute_prepared_in_txn(&ctx(tenant), s, t, &refreshed, &parsed);
    st.execute = format!("{} [{:?}]", norm(shown(&r)), t.status());
    st
}

/// 簡易クエリの同じ文（束縛値を持つ形は `$n` を値で置き換える）。
pub(crate) fn inline(sql: &str, values: &[Option<Vec<u8>>]) -> String {
    let mut out = sql.to_string();
    for (i, v) in values.iter().enumerate().rev() {
        let lit = match v {
            Some(b) => {
                let s = String::from_utf8_lossy(b).to_string();
                if s.parse::<i64>().is_ok() {
                    s
                } else {
                    format!("'{s}'")
                }
            }
            None => "NULL".to_string(),
        };
        out = out.replace(&format!("${}", i + 1), &lit);
    }
    out
}
