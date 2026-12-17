//! DDL を積んだ明示トランザクションで `ALTER TABLE ... DROP CONSTRAINT` の後に流す文の表駆動検証
//! （Issue #3740。SQL-80 のポインタ。設計記録: `docs/design/explicit-transaction.md`「#3740 の実装記録」）。
//!
//! 各ケースは「同じ DROP CONSTRAINT を autocommit で先に確定させた世界の、DDL を積まない Tx」（オラクル）と
//! 「DROP を同じ Tx に積んだ世界」を同じ文で流し、結果・コマンドタグ・SQLSTATE・文言・COMMIT 後の表の中身の
//! 一致を比べる。あわせて絶対値（SQLSTATE）も固定し、両世界が同じ理由で誤る場合も検出する。
//! 入口は簡易クエリ・拡張クエリ（DROP の前後に Parse・Bind したもの）。ほかの入口・越境・巻き戻し・キャッシュ・
//! 束縛ロールは `sql3740_drop_constraint_boundaries.rs`。ここの helper は同ファイルから共有する。

use std::sync::Arc;

use engine::core::{CopyPlan, EngineCore, ParsedSql, PreparedSql};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

pub(crate) fn new_core(label: &str) -> (EngineCore, CleanupGuard) {
    let path = unique_db_path(label);
    let storage = Storage::open(&path).expect("open storage");
    (
        EngineCore::from_storage(storage, Box::new(CpuScalarProvider)),
        CleanupGuard(path),
    )
}

pub(crate) fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

pub(crate) fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

/// 解決テナントを束縛したセッション（wire-server の接続と同じ）。
pub(crate) fn bound_session(tenant: &str) -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

/// autocommit で 1 文を流す（準備用。失敗は panic）。
pub(crate) fn auto(core: &EngineCore, tenant: &str, sql: &str) {
    core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
}

/// 結果・エラーの文字列表現。エラーは SQLSTATE と文言（`to_string()`）を併せて返す。
pub(crate) type Obs = Result<String, String>;

pub(crate) fn render(r: Result<SqlOutcome, SqlSurfaceError>) -> Obs {
    match r {
        Ok(SqlOutcome::Query(q)) => Ok(format!("{:?}", q.rows)),
        Ok(SqlOutcome::Explain(q)) => Ok(format!("{:?}", q.rows)),
        Ok(other) => Ok(format!("{other:?}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// SQLSTATE だけを取り出す（`Err("23505: ...")` → `"23505"`、成功は `"ok"`）。
pub(crate) fn code(o: &Obs) -> &str {
    match o {
        Ok(_) => "ok",
        Err(e) => e.split(':').next().unwrap_or(""),
    }
}

pub(crate) fn tx_as<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Result<SqlOutcome, SqlSurfaceError> {
    let mut last = None;
    for part in sql.split(" ;; ") {
        let r = core.execute_sql_in_txn(&ctx(tenant), session, txn, part);
        let failed = r.is_err();
        last = Some(r);
        if failed {
            break;
        }
    }
    last.expect("non-empty sql")
}

pub(crate) fn tx_ok<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> SqlOutcome {
    tx_as(core, tenant, session, txn, sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

pub(crate) fn text(v: &str) -> Option<Vec<u8>> {
    Some(v.as_bytes().to_vec())
}

/// 拡張クエリの portal 相当（準備済み文と束縛済みの文）。
pub(crate) type Portal = (Arc<PreparedSql>, ParsedSql);

/// Parse → Bind → Describe（wire の拡張クエリと同じ順）。
pub(crate) fn bind<'a>(
    core: &'a EngineCore,
    session: &SessionState,
    txn: &SessionTransaction<'a>,
    sql: &str,
    values: &[Option<Vec<u8>>],
) -> Result<Portal, SqlSurfaceError> {
    let prepared =
        Arc::new(core.parse_sql_prepared_with_declared_in_txn(session, txn, sql, &[])?);
    let refreshed = core.refresh_prepared_in_txn(session, txn, &prepared)?;
    let parsed = core.bind_refreshed_in_txn(session, txn, &refreshed, values)?;
    core.describe_parsed_in_txn(session, txn, &parsed)?;
    Ok((refreshed, parsed))
}

pub(crate) fn execute<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    portal: &Portal,
) -> Result<SqlOutcome, SqlSurfaceError> {
    core.execute_prepared_in_txn(&ctx(tenant), session, txn, &portal.0, &portal.1)
}

/// `COPY ... FROM STDIN` を開始 → 投入 → 確定する（wire-server の COPY 入口と同じ呼び出し順）。
pub(crate) fn copy_in<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    stmt: &str,
    data: &[u8],
) -> Obs {
    fn run<'e>(
        core: &'e EngineCore,
        policy: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        stmt: &str,
        data: &[u8],
    ) -> Result<u64, SqlSurfaceError> {
        let plan = core.begin_copy_in_txn(policy, session, txn, stmt)?;
        let CopyPlan::From(mut cs) = plan else {
            panic!("expected COPY FROM STDIN plan");
        };
        cs.feed(data)?;
        let batch = cs.finish()?;
        core.commit_copy_in_txn_in_session(policy, session, txn, batch)
            .map(|o| o.rows_affected)
    }
    match run(core, &ctx(tenant), session, txn, stmt, data) {
        Ok(n) => Ok(format!("copy {n}")),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// `COPY ... TO STDOUT`（結果行の Debug 表現）。
pub(crate) fn copy_out<'e>(
    core: &'e EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'e>,
    stmt: &str,
) -> Obs {
    match core.begin_copy_in_txn(&ctx(tenant), session, txn, stmt) {
        Ok(CopyPlan::To(_, result, _)) => Ok(format!("{:?}", result.rows)),
        Ok(CopyPlan::From(_)) => panic!("expected COPY TO plan"),
        Err(e) => Err(format!("{}: {e}", e.wire_code())),
    }
}

/// 自動コミットで 1 文を流した結果（別セッション）。
pub(crate) fn dump(core: &EngineCore, tenant: &str, sql: &str) -> Obs {
    render(core.execute_sql_in_session(&ctx(tenant), &mut ddl_session(), sql))
}

/// 基本スキーマ。`par` を `t.pid` が外部キー（`t_fk`・ON DELETE CASCADE）で参照する。名前つき制約は `t_code`（UNIQUE）・
/// `t_ck`（CHECK）、主キーは `t_pkey`（導出名）。`u` は複合 UNIQUE（`u_ab`）・列制約 UNIQUE（導出名 `u_v_key`）・CHECK
/// （`u_pos`）、`par2` を `kn`（SET NULL）・`ka`（NO ACTION）・`kd`（DEFERRABLE INITIALLY DEFERRED）が参照する。
pub(crate) const SETUP: [&str; 10] = [
    "CREATE TABLE par (id BIGINT PRIMARY KEY, k TEXT)",
    "CREATE TABLE t (id BIGINT PRIMARY KEY, code TEXT, n INTEGER, pid BIGINT)",
    "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)",
    "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 0)",
    "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES par (id) ON DELETE CASCADE",
    "CREATE TABLE u (id BIGINT PRIMARY KEY, a TEXT, b TEXT, v TEXT UNIQUE, CONSTRAINT u_ab UNIQUE (a, b), CONSTRAINT u_pos CHECK (id > 0))",
    "CREATE TABLE par2 (id BIGINT PRIMARY KEY)",
    "CREATE TABLE kn (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT kn_fk FOREIGN KEY (pid) REFERENCES par2 (id) ON DELETE SET NULL)",
    "CREATE TABLE ka (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT ka_fk FOREIGN KEY (pid) REFERENCES par2 (id) ON DELETE NO ACTION)",
    "CREATE TABLE kd (id BIGINT PRIMARY KEY, pid BIGINT, CONSTRAINT kd_fk FOREIGN KEY (pid) REFERENCES par2 (id) DEFERRABLE INITIALLY DEFERRED)",
];

pub(crate) const SEED: [&str; 7] = [
    "INSERT INTO par (id, k) VALUES (1, 'p1'), (2, 'p2') USING OPERATION_ID 'seed-par'",
    "INSERT INTO t (id, code, n, pid) VALUES (1, 'c1', 1, 1), (2, 'c2', 2, 2) USING OPERATION_ID 'seed-t'",
    "INSERT INTO u (id, a, b, v) VALUES (1, 'a1', 'b1', 'v1'), (2, 'a2', 'b2', 'v2') USING OPERATION_ID 'seed-u'",
    "INSERT INTO par2 (id) VALUES (1), (2) USING OPERATION_ID 'seed-par2'",
    "INSERT INTO kn (id, pid) VALUES (1, 1), (2, 2) USING OPERATION_ID 'seed-kn'",
    "INSERT INTO ka (id, pid) VALUES (1, 1), (2, 2) USING OPERATION_ID 'seed-ka'",
    "INSERT INTO kd (id, pid) VALUES (1, 1), (2, 2) USING OPERATION_ID 'seed-kd'",
];

/// COMMIT 後に読む表の中身。添字は 0=t・1=par・2=u・3=kn・4=ka・5=kd・6=par2。
pub(crate) const DUMPS: [&str; 7] = [
    "SELECT id, code, n, pid FROM t ORDER BY id, code",
    "SELECT id, k FROM par ORDER BY id",
    "SELECT id, a, b, v FROM u ORDER BY id",
    "SELECT id, pid FROM kn ORDER BY id",
    "SELECT id, pid FROM ka ORDER BY id",
    "SELECT id, pid FROM kd ORDER BY id",
    "SELECT id FROM par2 ORDER BY id",
];

/// 結果行の Debug 表現を `[[1,c1,1,1],[2,c2,2,2]]` 形へ縮める（絶対値の期待を読める形で書くため）。
pub(crate) fn compact(o: &Obs) -> String {
    match o {
        Err(e) => format!("ERR {e}"),
        Ok(s) => {
            let mut s = s.clone();
            // `ResultRow { id: N, score: X, cells: ` の接頭辞を落とす（ベクトル検索の score は読まない）。
            while let Some(a) = s.find("ResultRow { id: ") {
                match s[a..].find("cells: ") {
                    Some(b) => s.replace_range(a..a + b + "cells: ".len(), ""),
                    None => break,
                }
            }
            for (from, to) in [
                ("SignedInteger(", ""),
                ("Integer(", ""),
                ("Text(\"", ""),
                ("\")", ""),
                (")", ""),
                (" }", ""),
                (" ", ""),
            ] {
                s = s.replace(from, to);
            }
            s
        }
    }
}

pub(crate) fn seeded(label: &str) -> (EngineCore, CleanupGuard) {
    let (core, guard) = new_core(label);
    for s in SETUP {
        auto(&core, "alice", s);
    }
    for s in SEED {
        auto(&core, "alice", s);
    }
    (core, guard)
}

/// 1 文。`values` は `$n` に渡すテキスト値（空なら値なし）。
#[derive(Clone)]
pub(crate) struct Stmt {
    pub sql: &'static str,
    pub values: &'static [&'static str],
}

pub(crate) const fn stmt(sql: &'static str) -> Stmt {
    Stmt { sql, values: &[] }
}

pub(crate) const fn stmt_v(sql: &'static str, values: &'static [&'static str]) -> Stmt {
    Stmt { sql, values }
}

fn values_of(s: &Stmt) -> Vec<Option<Vec<u8>>> {
    s.values.iter().map(|v| text(v)).collect()
}

/// 台本の 1 手。`Drop` は DROP を積む位置（Tx の世界ではここで `drops` を流し、オラクルの世界では何もしない）。
/// `Bind` は名前つきで Parse・Bind・Describe を済ませ、`Exec` は同じ名前の portal を Execute する。
#[derive(Clone)]
pub(crate) enum Step {
    Sql(&'static str),
    Drop,
    Bind(&'static str, Stmt),
    Exec(&'static str),
    /// Parse だけを済ませる（名前つき。DROP の前・`BEGIN` の前の Parse を作る）。
    Prepare(&'static str, &'static str),
    /// `Prepare` 済みの文を Bind（`refresh_prepared_in_txn` → Bind → Describe）して portal にする。
    BindPrepared(&'static str, &'static [&'static str]),
    /// `COPY ... FROM STDIN` を開始 → 投入 → 確定する。
    CopyIn(&'static str, &'static [u8]),
    /// `COPY ... TO STDOUT`。結果行の Debug 表現を返す。
    CopyOut(&'static str),
}

/// オラクルの作り方。`Committed` は DROP を先に autocommit で確定させる。`NoDrop` は DROP を一切流さない
/// （`ROLLBACK TO` で DROP を戻した台本の比較基準）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Oracle {
    Committed,
    NoDrop,
}

#[derive(Clone)]
pub(crate) struct Script {
    pub setup_extra: &'static [&'static str],
    pub drops: &'static [&'static str],
    pub steps: Vec<Step>,
    pub oracle: Oracle,
    /// 解決テナントを束縛したセッション（wire-server の接続と同じ）で流すか。
    pub bound: bool,
    /// 真なら `BEGIN` を台本の中（`Step::Sql("BEGIN")`）に置く（`BEGIN` の前の Parse を作るため）。
    pub explicit_begin: bool,
}

impl Script {
    pub(crate) fn new(drops: &'static [&'static str], steps: Vec<Step>) -> Self {
        Script {
            setup_extra: &[],
            drops,
            steps,
            oracle: Oracle::Committed,
            bound: true,
            explicit_begin: false,
        }
    }
}

/// 名前つきの 1 ケース（名前・DROP・台本・Tx 側の各手の期待 SQLSTATE）。
type NamedCase = (
    &'static str,
    &'static [&'static str],
    Vec<Step>,
    Vec<&'static str>,
);

/// 台本の観測結果。各手の結果・最後の COMMIT の結果・表の中身。
#[derive(Debug, PartialEq)]
pub(crate) struct Run {
    pub steps: Vec<Obs>,
    pub commit: Obs,
    pub dumps: Vec<Obs>,
}

/// 1 つの世界で台本を流す。`in_tx` が真なら `Step::Drop` の位置で DROP を積む。
pub(crate) fn play(label: &str, sc: &Script, in_tx: bool) -> Run {
    let (core, _g) = seeded(label);
    for s in sc.setup_extra {
        auto(&core, "alice", s);
    }
    if !in_tx && sc.oracle == Oracle::Committed {
        for d in sc.drops {
            auto(&core, "alice", d);
        }
    }
    let mut session = if sc.bound {
        bound_session("alice")
    } else {
        ddl_session()
    };
    let mut txn = core.new_session_transaction();
    if !sc.explicit_begin {
        tx_ok(&core, "alice", &mut session, &mut txn, "BEGIN");
    }
    let mut prepared: Vec<(&'static str, Result<Arc<PreparedSql>, String>)> = Vec::new();
    let mut portals: Vec<(&'static str, Result<Portal, String>)> = Vec::new();
    let mut steps = Vec::new();
    for step in &sc.steps {
        match step {
            Step::Sql(sql) => {
                steps.push(render(tx_as(&core, "alice", &mut session, &mut txn, sql)))
            }
            Step::Drop => {
                if in_tx {
                    for d in sc.drops {
                        steps.push(render(tx_as(&core, "alice", &mut session, &mut txn, d)));
                    }
                }
            }
            Step::Bind(name, st) => {
                let r = bind(&core, &session, &txn, st.sql, &values_of(st));
                steps.push(match &r {
                    Ok(_) => Ok(format!("bind {name}")),
                    Err(e) => Err(format!("{}: {e}", e.wire_code())),
                });
                portals.push((name, r.map_err(|e| format!("{}: {e}", e.wire_code()))));
            }
            Step::CopyIn(sql, data) => {
                steps.push(copy_in(&core, "alice", &mut session, &mut txn, sql, data))
            }
            Step::CopyOut(sql) => steps.push(copy_out(&core, "alice", &mut session, &mut txn, sql)),
            Step::Prepare(name, sql) => {
                let r = core
                    .parse_sql_prepared_with_declared_in_txn(&session, &txn, sql, &[])
                    .map(Arc::new);
                steps.push(match &r {
                    Ok(_) => Ok(format!("parse {name}")),
                    Err(e) => Err(format!("{}: {e}", e.wire_code())),
                });
                prepared.push((name, r.map_err(|e| format!("{}: {e}", e.wire_code()))));
            }
            Step::BindPrepared(name, values) => {
                let p = prepared
                    .iter()
                    .rev()
                    .find(|(n, _)| n == name)
                    .expect("prepared");
                let vals: Vec<Option<Vec<u8>>> = values.iter().map(|v| text(v)).collect();
                let r: Result<Portal, String> = match &p.1 {
                    Err(e) => Err(e.clone()),
                    Ok(pre) => core
                        .refresh_prepared_in_txn(&session, &txn, pre)
                        .and_then(|refreshed| {
                            let parsed =
                                core.bind_refreshed_in_txn(&session, &txn, &refreshed, &vals)?;
                            core.describe_parsed_in_txn(&session, &txn, &parsed)?;
                            Ok((refreshed, parsed))
                        })
                        .map_err(|e| format!("{}: {e}", e.wire_code())),
                };
                steps.push(match &r {
                    Ok(_) => Ok(format!("bind {name}")),
                    Err(e) => Err(e.clone()),
                });
                portals.push((name, r));
            }
            Step::Exec(name) => {
                let p = portals
                    .iter()
                    .rev()
                    .find(|(n, _)| n == name)
                    .expect("portal");
                match &p.1 {
                    Ok(p) => steps.push(render(execute(&core, "alice", &mut session, &mut txn, p))),
                    Err(e) => steps.push(Err(e.clone())),
                }
            }
        }
    }
    let commit = render(tx_as(&core, "alice", &mut session, &mut txn, "COMMIT"));
    if commit.is_err() {
        let _ = tx_as(&core, "alice", &mut session, &mut txn, "ROLLBACK");
    }
    let dumps = DUMPS.iter().map(|d| dump(&core, "alice", d)).collect();
    Run {
        steps,
        commit,
        dumps,
    }
}

/// Tx に DROP を積んだ世界とオラクルを流し、全手の結果・COMMIT・表の中身の一致を確かめて Tx 側を返す。
pub(crate) fn differential(label: &str, sc: &Script) -> Run {
    let got = play(&format!("{label}-tx"), sc, true);
    let want = play(&format!("{label}-or"), sc, false);
    // Drop の手はオラクルに無いため、手の数がずれる。DROP の応答を除いて比べる。
    let skip = if sc.drops.is_empty() {
        0
    } else {
        sc.drops.len()
    };
    let dropped = sc.steps.iter().filter(|s| matches!(s, Step::Drop)).count() * skip;
    assert_eq!(got.steps.len(), want.steps.len() + dropped, "{label}");
    let mut gi = 0;
    let mut wi = 0;
    for s in &sc.steps {
        if matches!(s, Step::Drop) {
            gi += skip;
            continue;
        }
        assert_eq!(
            got.steps[gi], want.steps[wi],
            "{label}: {:?}: step {wi}",
            sc.drops
        );
        gi += 1;
        wi += 1;
    }
    assert_eq!(got.commit, want.commit, "{label}: commit");
    assert_eq!(got.dumps, want.dumps, "{label}: contents");
    got
}

/// 台本の各手（`Step::Drop` を除く）について、Tx 側とオラクル側の結果を並べる。
pub(crate) fn aligned_pairs(sc: &Script, got: &Run, orc: &Run) -> Vec<(Obs, Obs)> {
    let nd = sc.drops.len();
    let (mut gi, mut wi) = (0, 0);
    let mut out = Vec::new();
    for st in &sc.steps {
        if matches!(st, Step::Drop) {
            gi += nd;
            continue;
        }
        out.push((got.steps[gi].clone(), orc.steps[wi].clone()));
        gi += 1;
        wi += 1;
    }
    out
}

/// 入口 1 手分の台本。`Simple` は簡易、`Ext` は DROP の後に Parse・Bind。DROP の前の Parse・Bind は `pre_cases` が扱う。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Simple,
    Ext,
}

pub(crate) fn single(entry: Entry, st: &Stmt) -> Vec<Step> {
    match entry {
        Entry::Simple => vec![Step::Drop, Step::Sql(st.sql)],
        Entry::Ext => vec![Step::Drop, Step::Bind("p", st.clone()), Step::Exec("p")],
    }
}

// ---- 最優先の確認: DROP の前に Parse・Bind した文を DROP の後に Execute する ----

pub(crate) const UPSERT_CODE: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (code) DO UPDATE SET n = excluded.n";
pub(crate) const UPSERT_ID: &str =
    "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (id) DO UPDATE SET n = excluded.n";
pub(crate) const INS3: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3)";
pub(crate) const INS4: &str = "INSERT INTO t (id, code, n, pid) VALUES ($1, $2, $3, $4)";
pub(crate) const D_CODE: &[&str] = &["ALTER TABLE t DROP CONSTRAINT t_code"];
pub(crate) const D_PK: &[&str] = &["ALTER TABLE t DROP CONSTRAINT t_pkey"];
pub(crate) const D_CK: &[&str] = &["ALTER TABLE t DROP CONSTRAINT t_ck"];
pub(crate) const D_FK: &[&str] = &["ALTER TABLE t DROP CONSTRAINT t_fk"];

/// 古い索引・古い推論で成功しないことを見る台本。pre-bound の文の前後に重複行を足す（簡易クエリ）。
struct Pre {
    name: &'static str,
    drops: &'static [&'static str],
    steps: Vec<Step>,
    /// Tx 側の各手の SQLSTATE（`ok` は成功。DROP の応答は含めない）。
    want: Vec<&'static str>,
}

fn pre_cases() -> Vec<Pre> {
    use Step::*;
    vec![
        Pre {
            name: "upsert code after unique dropped",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt_v(UPSERT_CODE, &["3", "c1", "9"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "42P10"],
        },
        Pre {
            name: "on constraint t_code after unique dropped",
            drops: D_CODE,
            steps: vec![
                Bind(
                    "p",
                    stmt_v(
                        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT ON CONSTRAINT t_code DO NOTHING",
                        &["3", "c1", "9"],
                    ),
                ),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "42704"],
        },
        Pre {
            name: "plain do nothing after unique dropped inserts the duplicate",
            drops: D_CODE,
            steps: vec![
                Bind(
                    "p",
                    stmt_v(
                        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                        &["3", "c1", "9"],
                    ),
                ),
                Drop,
                Exec("p"),
                Sql("SELECT id FROM t WHERE code = 'c1' ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok"],
        },
        Pre {
            name: "unique dropped, duplicate inserted, pre-bound select sees both",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt("SELECT id FROM t WHERE code = 'c1' ORDER BY id")),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
                Exec("p"),
            ],
            want: vec!["ok", "ok", "ok"],
        },
        Pre {
            name: "unique dropped, duplicate inserted, pre-bound update hits both",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt("UPDATE t SET n = 7 WHERE code = 'c1'")),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
                Exec("p"),
                Sql("SELECT id, n FROM t ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "unique dropped, duplicate inserted, pre-bound delete hits both",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt("DELETE FROM t WHERE code = 'c1'")),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
                Exec("p"),
                Sql("SELECT id FROM t ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "pk dropped, duplicate id inserted, pre-bound point select sees both",
            drops: D_PK,
            steps: vec![
                Bind("p", stmt_v("SELECT code FROM t WHERE id = $1 ORDER BY code", &["1"])),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (1, 'dup', 3)"),
                Exec("p"),
            ],
            want: vec!["ok", "ok", "ok"],
        },
        Pre {
            name: "pk dropped, duplicate id inserted, pre-bound update hits both",
            drops: D_PK,
            steps: vec![
                Bind("p", stmt_v("UPDATE t SET n = 9 WHERE id = $1", &["1"])),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (1, 'dup', 3)"),
                Exec("p"),
                Sql("SELECT code, n FROM t WHERE id = 1 ORDER BY code"),
            ],
            want: vec!["ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "pk dropped, pre-bound delete by id hits both",
            drops: D_PK,
            steps: vec![
                Bind("p", stmt_v("DELETE FROM t WHERE id = $1", &["1"])),
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (1, 'dup', 3)"),
                Exec("p"),
                Sql("SELECT id FROM t ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "pk dropped, pre-bound duplicate insert succeeds",
            drops: D_PK,
            steps: vec![
                Bind("p", stmt_v(INS3, &["1", "z", "9"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "ok"],
        },
        Pre {
            name: "pk dropped, upsert on id is 42P10",
            drops: D_PK,
            steps: vec![
                Bind("p", stmt_v(UPSERT_ID, &["1", "z", "9"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "42P10"],
        },
        Pre {
            name: "pk dropped, on constraint t_pkey is 42704",
            drops: D_PK,
            steps: vec![
                Bind(
                    "p",
                    stmt_v(
                        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING",
                        &["1", "z", "9"],
                    ),
                ),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "42704"],
        },
        Pre {
            name: "check dropped, pre-bound violating insert and update succeed",
            drops: D_CK,
            steps: vec![
                Bind("i", stmt_v(INS3, &["3", "c3", "-1"])),
                Bind("u", stmt_v("UPDATE t SET n = $1 WHERE id = $2", &["-1", "1"])),
                Drop,
                Exec("i"),
                Exec("u"),
                Sql("SELECT id, n FROM t ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "fk dropped, pre-bound orphan insert and parent delete succeed",
            drops: D_FK,
            steps: vec![
                Bind("i", stmt_v(INS4, &["3", "c3", "3", "99"])),
                Bind("d", stmt_v("DELETE FROM par WHERE id = $1", &["1"])),
                Drop,
                Exec("i"),
                Exec("d"),
                Sql("SELECT id, pid FROM t ORDER BY id"),
            ],
            want: vec!["ok", "ok", "ok", "ok", "ok"],
        },
        Pre {
            name: "remaining unique still rejects pre-bound duplicate after check dropped",
            drops: D_CK,
            steps: vec![
                Bind("p", stmt_v(INS3, &["3", "c1", "3"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "23505"],
        },
        Pre {
            name: "remaining check still rejects pre-bound insert after unique dropped",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt_v(INS3, &["3", "c3", "-1"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "23514"],
        },
        Pre {
            name: "remaining fk still rejects pre-bound orphan after check dropped",
            drops: D_CK,
            steps: vec![
                Bind("p", stmt_v(INS4, &["3", "c3", "3", "99"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "23503"],
        },
        Pre {
            name: "remaining pk still rejects pre-bound duplicate id after unique dropped",
            drops: D_CODE,
            steps: vec![
                Bind("p", stmt_v(INS3, &["1", "c3", "3"])),
                Drop,
                Exec("p"),
            ],
            want: vec!["ok", "23505"],
        },
    ]
}

/// DROP を積んだ世界とオラクルの全手を並べ、不一致を集めて一度に報告する。
fn collect_mismatches(label: &str, cases: &[(String, Script, Option<Vec<&'static str>>)]) {
    let mut bad = Vec::new();
    for (i, (name, sc, want)) in cases.iter().enumerate() {
        let got = play(&format!("{label}-{i}-tx"), sc, true);
        let orc = play(&format!("{label}-{i}-or"), sc, false);
        let ndrop = sc.drops.len();
        let mut gi = 0;
        let mut wi = 0;
        let mut got_codes = Vec::new();
        for s in &sc.steps {
            if matches!(s, Step::Drop) {
                gi += ndrop;
                continue;
            }
            if got.steps[gi] != orc.steps[wi] {
                bad.push(format!(
                    "{name}: step {wi}: tx={:?} oracle={:?}",
                    got.steps[gi], orc.steps[wi]
                ));
            }
            got_codes.push(code(&got.steps[gi]).to_string());
            gi += 1;
            wi += 1;
        }
        if got.commit != orc.commit {
            bad.push(format!(
                "{name}: commit tx={:?} oracle={:?}",
                got.commit, orc.commit
            ));
        }
        if got.dumps != orc.dumps {
            bad.push(format!(
                "{name}: dumps tx={:?} oracle={:?}",
                got.dumps, orc.dumps
            ));
        }
        if let Some(w) = want {
            if got_codes != *w {
                bad.push(format!("{name}: codes got={got_codes:?} want={w:?}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

/// DROP の前に Bind した portal を DDL の後に Execute したときの固定文言（DDL を積んだ Tx に共通の拒否。
/// 古い計画・古い索引で成功する fail-open を作らない）。
pub(crate) const PORTAL_GATE: &str = "0A000: not supported inside an explicit transaction: the portal was bound before DDL in this transaction; bind it again";

/// 台本の先頭にある Bind を最初の Drop の後ろへ移す（DROP の後に Parse・Bind し直した形）。
fn rebind(steps: &[Step]) -> Vec<Step> {
    let first_drop = steps
        .iter()
        .position(|s| matches!(s, Step::Drop))
        .unwrap_or(0);
    let mut out = Vec::new();
    let mut binds = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        match s {
            Step::Bind(..) if i < first_drop => binds.push(s.clone()),
            _ => out.push(s.clone()),
        }
    }
    let at = out
        .iter()
        .position(|s| matches!(s, Step::Drop))
        .map_or(0, |p| p + 1);
    for (k, b) in binds.into_iter().enumerate() {
        out.insert(at + k, b);
    }
    out
}

pub(crate) fn seed_dumps() -> Vec<Obs> {
    let (core, _g) = seeded("sql3740-seed-dumps");
    DUMPS.iter().map(|d| dump(&core, "alice", d)).collect()
}

/// 最優先: DROP の前に Bind した portal は、DROP の後の Execute で固定文言の `0A000` になり、古い索引・推論で
/// 成功しない。それまでに成功した手（重複行の挿入）も ROLLBACK で残らず、表の中身は種のまま。
#[test]
fn statement_bound_before_drop_constraint_is_rejected_fail_closed_on_execute() {
    let seed = seed_dumps();
    let mut bad = Vec::new();
    for (i, c) in pre_cases().into_iter().enumerate() {
        let sc = Script::new(c.drops, c.steps);
        let got = play(&format!("sql3740-gate-{i}"), &sc, true);
        let mut failed = false;
        let mut k = 0;
        for (j, s) in sc.steps.iter().enumerate() {
            if matches!(s, Step::Drop) {
                k += sc.drops.len();
                continue;
            }
            let obs = &got.steps[k];
            k += 1;
            let want: Obs = if failed {
                Err("25P02: current transaction is aborted, commands ignored until end of transaction block".into())
            } else if matches!(s, Step::Exec(_)) {
                failed = true;
                Err(PORTAL_GATE.into())
            } else {
                match obs {
                    Ok(_) => obs.clone(),
                    Err(_) => Err("<unexpected failure>".into()),
                }
            };
            if *obs != want {
                bad.push(format!("{}: step {j}: got {obs:?}", c.name));
            }
        }
        if got.dumps != seed {
            bad.push(format!("{}: contents changed: {:?}", c.name, got.dumps));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// DROP の後に Parse・Bind し直した形は、DROP を先に確定させたオラクルと全手一致し、期待の SQLSTATE になる。
#[test]
fn statement_rebound_after_drop_constraint_matches_oracle() {
    let cases: Vec<_> = pre_cases()
        .into_iter()
        .map(|c| {
            (
                c.name.to_string(),
                Script::new(c.drops, rebind(&c.steps)),
                Some(c.want),
            )
        })
        .collect();
    collect_mismatches("sql3740-rebind", &cases);
}

pub(crate) fn no_drop(drops: &'static [&'static str], steps: Vec<Step>) -> Script {
    let mut sc = Script::new(drops, steps);
    sc.oracle = Oracle::NoDrop;
    sc
}

/// 全手の一致（DROP の応答を除く）を `differential` で確かめ、Tx 側の各手の SQLSTATE を返す。
fn codes_of(label: &str, sc: &Script) -> Vec<String> {
    let got = differential(label, sc);
    let mut k = 0;
    let mut out = Vec::new();
    for s in &sc.steps {
        if matches!(s, Step::Drop) {
            k += sc.drops.len();
            continue;
        }
        out.push(code(&got.steps[k]).to_string());
        k += 1;
    }
    out
}

/// `SAVEPOINT` → DROP → `ROLLBACK TO` で DROP を戻した後は、DROP を一切流さない世界と全手一致し、制約が再び効く。
/// DROP の前に Bind した portal はそのまま使え（`23505`）、DROP を戻した後に Bind し直しても同じ。
#[test]
fn rollback_to_after_drop_constraint_restores_the_constraint_like_no_drop_oracle() {
    use Step::*;
    let dup = stmt_v(INS3, &["3", "c1", "9"]);
    let ups = stmt_v(UPSERT_CODE, &["3", "c1", "9"]);
    let on_con = stmt_v(
        "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT ON CONSTRAINT t_code DO NOTHING",
        &["3", "c1", "9"],
    );
    let cases = [
        (
            "bound before savepoint, duplicate",
            vec![
                Bind("p", dup.clone()),
                Sql("SAVEPOINT s"),
                Drop,
                Sql("ROLLBACK TO s"),
                Exec("p"),
            ],
            vec!["ok", "ok", "ok", "23505"],
        ),
        (
            "bound before savepoint, upsert works again",
            vec![
                Bind("p", ups.clone()),
                Sql("SAVEPOINT s"),
                Drop,
                Sql("ROLLBACK TO s"),
                Exec("p"),
                Sql("SELECT id, n FROM t ORDER BY id"),
            ],
            vec!["ok", "ok", "ok", "ok", "ok"],
        ),
        (
            "bound before savepoint, on constraint resolves again",
            vec![
                Bind("p", on_con.clone()),
                Sql("SAVEPOINT s"),
                Drop,
                Sql("ROLLBACK TO s"),
                Exec("p"),
            ],
            vec!["ok", "ok", "ok", "ok"],
        ),
        (
            "rebound after rollback to",
            vec![
                Sql("SAVEPOINT s"),
                Drop,
                Sql("ROLLBACK TO s"),
                Bind("p", dup.clone()),
                Exec("p"),
            ],
            vec!["ok", "ok", "ok", "23505"],
        ),
        (
            "simple after rollback to",
            vec![
                Sql("SAVEPOINT s"),
                Drop,
                Sql("ROLLBACK TO s"),
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)"),
            ],
            vec!["ok", "ok", "23505"],
        ),
    ];
    for (i, (name, steps, want)) in cases.into_iter().enumerate() {
        let got = codes_of(&format!("sql3740-rb-{i}"), &no_drop(D_CODE, steps));
        assert_eq!(got, want, "{name}");
    }
}

/// DROP を積んだ状態で Bind した portal は、`ROLLBACK TO` で DROP を戻した後の Execute で固定文言の `0A000`
/// になる（DDL を積んだ Tx に共通の拒否。DROP を流さない世界は受理するので、この過剰な拒否は fail-closed 側の差）。
/// 表の中身には何も残らない。
// intentional: docs/design/explicit-transaction.md
#[test]
fn portal_bound_under_dropped_state_is_rejected_after_rollback_to() {
    use Step::*;
    for (i, (name, st)) in [
        ("duplicate", stmt_v(INS3, &["3", "c1", "9"])),
        ("upsert", stmt_v(UPSERT_CODE, &["3", "c1", "9"])),
    ]
    .into_iter()
    .enumerate()
    {
        let sc = no_drop(
            D_CODE,
            vec![
                Sql("SAVEPOINT s"),
                Drop,
                Bind("p", st),
                Sql("ROLLBACK TO s"),
                Exec("p"),
            ],
        );
        let got = play(&format!("sql3740-gate-rb-{i}"), &sc, true);
        assert_eq!(got.steps[4], Err(PORTAL_GATE.to_string()), "{name}");
        assert_eq!(got.dumps, seed_dumps(), "{name}");
    }
}

const FETCH_ALL_T: &str = "Fetch(QueryResult { columns: [Scalar { name: \"id\", ty: BigInt }], rows: [ResultRow { id: 0, score: 0.0, cells: [SignedInteger(1)] }, ResultRow { id: 0, score: 0.0, cells: [SignedInteger(2)] }] })";

/// DROP の後に宣言したカーソルの FETCH は受理し、DROP を積まない世界（オラクル）と結果・COMMIT 後の状態が一致する。
#[test]
fn cursor_declared_after_drop_constraint_fetches_like_the_oracle() {
    use Step::*;
    let sc = Script::new(
        D_CODE,
        vec![
            Drop,
            Sql("DECLARE c CURSOR FOR SELECT id FROM t"),
            Sql("FETCH ALL FROM c"),
        ],
    );
    let got = play("sql3740-cur-after-tx", &sc, true);
    let orc = play("sql3740-cur-after-or", &sc, false);
    assert_eq!(got.steps.last(), Some(&Ok(FETCH_ALL_T.to_string())));
    // オラクルは DROP を先に確定させるため、DROP の step の分だけ短い。
    assert_eq!(got.steps[1..], orc.steps[..]);
    assert_eq!(got.dumps, orc.dumps);
}

/// DROP の前に宣言したカーソルの FETCH は、DDL を積んだ Tx に共通の固定文言で拒否する（宣言時点の版と食い違う個体は
/// 閉じる意図的な差。fail-closed で行は何も返らない）。
// intentional: docs/design/explicit-transaction.md
#[test]
fn cursor_declared_before_drop_constraint_is_rejected_by_the_ddl_gate() {
    use Step::*;
    let gate = "0A000: not supported inside an explicit transaction: this statement is not supported after DDL inside a transaction block yet";
    let sc = Script::new(
        D_CODE,
        vec![
            Sql("DECLARE c CURSOR FOR SELECT id FROM t"),
            Drop,
            Sql("FETCH ALL FROM c"),
        ],
    );
    let got = play("sql3740-cur-before-tx", &sc, true);
    let orc = play("sql3740-cur-before-or", &sc, false);
    assert!(
        got.steps.contains(&Err(gate.to_string())),
        "{:?}",
        got.steps
    );
    assert_eq!(orc.steps.last(), Some(&Ok(FETCH_ALL_T.to_string())));
    assert_eq!(got.dumps, seed_dumps());
}

/// `PREPARE`・`EXECUTE` は DROP の有無と関係なく構文が受理されない（`42601`）。DROP の前後で文言も同じ。
#[test]
fn sql_level_prepare_is_not_reachable_with_or_without_drop_constraint() {
    use Step::*;
    let sc = Script::new(
        D_CODE,
        vec![
            Sql("PREPARE q AS INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)"),
            Drop,
            Sql("EXECUTE q"),
        ],
    );
    let got = play("sql3740-prep-tx", &sc, true);
    let orc = play("sql3740-prep-or", &sc, false);
    assert_eq!(code(&got.steps[0]), "42601");
    assert_eq!(got.steps[0], orc.steps[0]);
    assert_eq!(got.dumps, seed_dumps());
}

// ---- 制約 × 文の表（簡易・拡張の両入口。DROP を積んだ世界とオラクルの一致と絶対値の両方を固定する） ----

pub(crate) const D_UAB: &[&str] = &["ALTER TABLE u DROP CONSTRAINT u_ab"];
pub(crate) const D_UV: &[&str] = &["ALTER TABLE u DROP CONSTRAINT u_v_key"];
pub(crate) const D_UPOS: &[&str] = &["ALTER TABLE u DROP CONSTRAINT u_pos"];
pub(crate) const D_KN: &[&str] = &["ALTER TABLE kn DROP CONSTRAINT kn_fk"];
pub(crate) const D_KA: &[&str] = &["ALTER TABLE ka DROP CONSTRAINT ka_fk"];
pub(crate) const D_KD: &[&str] = &["ALTER TABLE kd DROP CONSTRAINT kd_fk"];
pub(crate) const D_KA_KD: &[&str] = &[
    "ALTER TABLE ka DROP CONSTRAINT ka_fk",
    "ALTER TABLE kd DROP CONSTRAINT kd_fk",
];
pub(crate) const D_KN_KA_KD: &[&str] = &[
    "ALTER TABLE kn DROP CONSTRAINT kn_fk",
    "ALTER TABLE ka DROP CONSTRAINT ka_fk",
    "ALTER TABLE kd DROP CONSTRAINT kd_fk",
];
pub(crate) const D_KN_KA: &[&str] = &[
    "ALTER TABLE kn DROP CONSTRAINT kn_fk",
    "ALTER TABLE ka DROP CONSTRAINT ka_fk",
];
pub(crate) const D_KN_KD: &[&str] = &[
    "ALTER TABLE kn DROP CONSTRAINT kn_fk",
    "ALTER TABLE kd DROP CONSTRAINT kd_fk",
];
pub(crate) const D_NONE: &[&str] = &[];

/// 表の 1 件。`want` は文の SQLSTATE（`ok` は成功）、`commit` は COMMIT の結果、`after` は COMMIT 後の表の中身
/// （[`DUMPS`] の添字と [`compact`] 形）。文が失敗するか COMMIT が失敗するなら、表は種のままであることも確かめる。
struct Case {
    name: &'static str,
    drops: &'static [&'static str],
    sql: &'static str,
    want: &'static str,
    commit: &'static str,
    after: &'static [(usize, &'static str)],
}

const fn c(
    name: &'static str,
    drops: &'static [&'static str],
    sql: &'static str,
    want: &'static str,
    after: &'static [(usize, &'static str)],
) -> Case {
    Case {
        name,
        drops,
        sql,
        want,
        commit: "ok",
        after,
    }
}

/// 表を `Entry::Simple`・`Entry::Ext` の両方で、DROP を積んだ世界とオラクルへ流し、不一致を集めて報告する。
fn run_cases(label: &str, cases: &[Case]) {
    run_cases_with(label, &[], cases);
}

/// [`run_cases`] に、全ケースの世界へ足す準備（`setup_extra`）を付けたもの。
fn run_cases_with(label: &str, setup: &'static [&'static str], cases: &[Case]) {
    let seed = seed_dumps();
    let mut bad = Vec::new();
    for (i, cs) in cases.iter().enumerate() {
        for (e, entry) in [Entry::Simple, Entry::Ext].into_iter().enumerate() {
            let mut sc = Script::new(cs.drops, single(entry, &stmt(cs.sql)));
            sc.setup_extra = setup;
            let got = play(&format!("{label}-{i}-{e}t"), &sc, true);
            let orc = play(&format!("{label}-{i}-{e}o"), &sc, false);
            let nd = cs.drops.len();
            let tag = format!("{} [{entry:?}]: {}", cs.name, cs.sql);
            if got.steps[..nd].iter().any(|r| r.is_err()) {
                bad.push(format!("{tag}: drop failed: {:?}", &got.steps[..nd]));
            }
            if got.steps[nd..] != orc.steps[..] {
                bad.push(format!(
                    "{tag}: result tx={:?} oracle={:?}",
                    &got.steps[nd..],
                    orc.steps
                ));
            }
            if got.commit != orc.commit || got.dumps != orc.dumps {
                bad.push(format!(
                    "{tag}: commit/contents differ: tx={:?} oracle={:?}",
                    got.commit, orc.commit
                ));
            }
            let last = got.steps.last().expect("steps");
            if code(last) != cs.want {
                bad.push(format!("{tag}: want {} got {last:?}", cs.want));
                continue;
            }
            if cs.want == "ok" && code(&got.commit) != cs.commit {
                bad.push(format!(
                    "{tag}: want commit {} got {:?}",
                    cs.commit, got.commit
                ));
            }
            if cs.want != "ok" || cs.commit != "ok" {
                if got.dumps != seed {
                    bad.push(format!("{tag}: failed statement left contents"));
                }
                continue;
            }
            for (idx, exp) in cs.after {
                let g = compact(&got.dumps[*idx]);
                if g != *exp {
                    bad.push(format!("{tag}: dump {idx} want {exp} got {g}"));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} mismatches:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

const T_DUP_C1: &str = "[[1,c1,1,1],[2,c2,2,2],[3,c1,9,Null]]";

#[test]
fn unique_constraint_dropped_matches_oracle_for_every_statement() {
    run_cases(
        "sql3740-m-code",
        &[
            c("insert dup code", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)", "ok", &[(0, T_DUP_C1)]),
            c("upsert code", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO UPDATE SET n = excluded.n", "42P10", &[]),
            c("do nothing code", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING", "42P10", &[]),
            c("on constraint nothing", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT ON CONSTRAINT t_code DO NOTHING", "42704", &[]),
            c("on constraint update", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT ON CONSTRAINT t_code DO UPDATE SET n = excluded.n", "42704", &[]),
            c("bare do nothing", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT DO NOTHING", "ok", &[(0, T_DUP_C1)]),
            c("dup id stays rejected", D_CODE, "INSERT INTO t (id, code, n) VALUES (1, 'x', 9)", "23505", &[]),
            c("check stays", D_CODE, "INSERT INTO t (id, code, n) VALUES (3, 'x', -1)", "23514", &[]),
            c("fk stays", D_CODE, "INSERT INTO t (id, code, n, pid) VALUES (3, 'x', 1, 99)", "23503", &[]),
            c("update to dup code", D_CODE, "UPDATE t SET code = 'c2' WHERE id = 1", "ok", &[(0, "[[1,c2,1,1],[2,c2,2,2]]")]),
            c("update check stays", D_CODE, "UPDATE t SET n = -1 WHERE id = 1", "23514", &[]),
            c("delete", D_CODE, "DELETE FROM t WHERE id = 1", "ok", &[(0, "[[2,c2,2,2]]")]),
            c("select", D_CODE, "SELECT id FROM t WHERE code = 'c1'", "ok", &[]),
            c("truncate", D_CODE, "TRUNCATE t", "ok", &[(0, "[]")]),
            c("insert select dup codes", D_CODE, "INSERT INTO t (id, code, n) SELECT id + 10, code, n FROM t", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2],[11,c1,1,Null],[12,c2,2,Null]]")]),
            c("insert select pk conflict", D_CODE, "INSERT INTO t (id, code, n) SELECT id, code, n FROM t", "23505", &[]),
            c("upsert id stays", D_CODE, "INSERT INTO t (id, code, n) VALUES (1, 'c1', 9) ON CONFLICT (id) DO UPDATE SET n = excluded.n", "ok", &[(0, "[[1,c1,9,1],[2,c2,2,2]]")]),
            c("on constraint pkey stays", D_CODE, "INSERT INTO t (id, code, n) VALUES (1, 'zz', 9) ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING", "ok", &[]),
            c("control: no drop upsert code", D_NONE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO UPDATE SET n = excluded.n", "ok", &[(0, "[[1,c1,9,1],[2,c2,2,2]]")]),
            c("control: no drop dup code", D_NONE, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)", "23505", &[]),
        ],
    );
}

#[test]
fn primary_key_dropped_matches_oracle_for_every_statement() {
    run_cases(
        "sql3740-m-pk",
        &[
            c("insert dup id", D_PK, "INSERT INTO t (id, code, n) VALUES (1, 'z', 9)", "ok", &[(0, "[[1,c1,1,1],[1,z,9,Null],[2,c2,2,2]]")]),
            c("dup code stays", D_PK, "INSERT INTO t (id, code, n) VALUES (1, 'c1', 9)", "23505", &[]),
            c("upsert id", D_PK, "INSERT INTO t (id, code, n) VALUES (1, 'z', 9) ON CONFLICT (id) DO UPDATE SET n = excluded.n", "42P10", &[]),
            c("on constraint pkey", D_PK, "INSERT INTO t (id, code, n) VALUES (1, 'z', 9) ON CONFLICT ON CONSTRAINT t_pkey DO NOTHING", "42704", &[]),
            c("upsert code stays", D_PK, "INSERT INTO t (id, code, n) VALUES (7, 'c1', 9) ON CONFLICT (code) DO UPDATE SET n = excluded.n", "ok", &[(0, "[[1,c1,9,1],[2,c2,2,2]]")]),
            c("bare do nothing inserts", D_PK, "INSERT INTO t (id, code, n) VALUES (1, 'z', 9) ON CONFLICT DO NOTHING", "ok", &[(0, "[[1,c1,1,1],[1,z,9,Null],[2,c2,2,2]]")]),
            c("point select", D_PK, "SELECT code FROM t WHERE id = 1", "ok", &[]),
            c("update by id", D_PK, "UPDATE t SET n = 5 WHERE id = 1", "ok", &[(0, "[[1,c1,5,1],[2,c2,2,2]]")]),
            c("delete by id", D_PK, "DELETE FROM t WHERE id = 1", "ok", &[(0, "[[2,c2,2,2]]")]),
            c("insert select dup id", D_PK, "INSERT INTO t (id, code) SELECT id, k FROM par WHERE id = 1", "ok", &[(0, "[[1,c1,1,1],[1,p1,Null,Null],[2,c2,2,2]]")]),
            c("truncate", D_PK, "TRUNCATE t", "ok", &[(0, "[]")]),
            c("update id to dup", D_PK, "UPDATE t SET id = 2 WHERE id = 1", "ok", &[(0, "[[2,c1,1,1],[2,c2,2,2]]")]),
            c("check stays", D_PK, "INSERT INTO t (id, code, n) VALUES (3, 'x', -1)", "23514", &[]),
            c("fk stays", D_PK, "INSERT INTO t (id, code, n, pid) VALUES (3, 'x', 1, 99)", "23503", &[]),
            c("control: no drop dup id", D_NONE, "INSERT INTO t (id, code, n) VALUES (1, 'z', 9)", "23505", &[]),
        ],
    );
}

#[test]
fn check_and_foreign_key_dropped_match_oracle_for_every_statement() {
    run_cases(
        "sql3740-m-ckfk",
        &[
            c("insert violating check", D_CK, "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1)", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2],[3,c3,-1,Null]]")]),
            c("update violating check", D_CK, "UPDATE t SET n = -1 WHERE id = 1", "ok", &[(0, "[[1,c1,-1,1],[2,c2,2,2]]")]),
            c("update all violating check", D_CK, "UPDATE t SET n = -1", "ok", &[(0, "[[1,c1,-1,1],[2,c2,-1,2]]")]),
            c("dup code stays", D_CK, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)", "23505", &[]),
            c("dup id stays", D_CK, "INSERT INTO t (id, code, n) VALUES (1, 'c3', 3)", "23505", &[]),
            c("fk stays", D_CK, "INSERT INTO t (id, code, n, pid) VALUES (3, 'c3', 3, 99)", "23503", &[]),
            c("insert select violating check", D_CK, "INSERT INTO t (id, code, n) SELECT id + 10, k, id - 5 FROM par", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2],[11,p1,-4,Null],[12,p2,-3,Null]]")]),
            c("upsert violating check", D_CK, "INSERT INTO t (id, code, n) VALUES (3, 'c1', -9) ON CONFLICT (code) DO UPDATE SET n = excluded.n", "ok", &[(0, "[[1,c1,-9,1],[2,c2,2,2]]")]),
            c("on constraint check", D_CK, "INSERT INTO t (id, code, n) VALUES (3, 'c3', 3) ON CONFLICT ON CONSTRAINT t_ck DO NOTHING", "42704", &[]),
            c("control: on constraint check before drop", D_NONE, "INSERT INTO t (id, code, n) VALUES (3, 'c3', 3) ON CONFLICT ON CONSTRAINT t_ck DO NOTHING", "42809", &[]),
            c("delete", D_CK, "DELETE FROM t WHERE id = 1", "ok", &[(0, "[[2,c2,2,2]]")]),
            c("truncate", D_CK, "TRUNCATE t", "ok", &[(0, "[]")]),
            c("control: no drop check", D_NONE, "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1)", "23514", &[]),
            c("insert orphan", D_FK, "INSERT INTO t (id, code, n, pid) VALUES (3, 'c3', 3, 99)", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2],[3,c3,3,99]]")]),
            c("delete parent keeps children", D_FK, "DELETE FROM par WHERE id = 1", "ok", &[(1, "[[2,p2]]"), (0, "[[1,c1,1,1],[2,c2,2,2]]")]),
            c("update child to orphan", D_FK, "UPDATE t SET pid = 99", "ok", &[(0, "[[1,c1,1,99],[2,c2,2,99]]")]),
            c("update parent key", D_FK, "UPDATE par SET id = 3 WHERE id = 1", "ok", &[(1, "[[2,p2],[3,p1]]")]),
            c("truncate parent", D_FK, "TRUNCATE par", "ok", &[(1, "[]")]),
            c("insert select orphan", D_FK, "INSERT INTO t (id, code, pid) SELECT id + 10, k, id + 98 FROM par", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2],[11,p1,Null,99],[12,p2,Null,100]]")]),
            c("check stays", D_FK, "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1)", "23514", &[]),
            c("dup code stays", D_FK, "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)", "23505", &[]),
            c("control: cascade delete before drop", D_NONE, "DELETE FROM par WHERE id = 1", "ok", &[(1, "[[2,p2]]"), (0, "[[2,c2,2,2]]")]),
        ],
    );
}

#[test]
fn composite_and_column_unique_and_table_check_dropped_match_oracle() {
    run_cases(
        "sql3740-m-u",
        &[
            c("insert dup pair", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3')", "ok", &[(2, "[[1,a1,b1,v1],[2,a2,b2,v2],[3,a1,b1,v3]]")]),
            c("dup v stays", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v1')", "23505", &[]),
            c("check stays", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (0, 'a1', 'b1', 'v3')", "23514", &[]),
            c("upsert pair", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3') ON CONFLICT (a, b) DO NOTHING", "42P10", &[]),
            c("upsert pair reversed", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3') ON CONFLICT (b, a) DO NOTHING", "42P10", &[]),
            c("on constraint pair", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3') ON CONFLICT ON CONSTRAINT u_ab DO NOTHING", "42704", &[]),
            c("upsert v stays", D_UAB, "INSERT INTO u (id, a, b, v) VALUES (9, 'x', 'y', 'v1') ON CONFLICT (v) DO UPDATE SET a = 'z'", "ok", &[(2, "[[1,z,b1,v1],[2,a2,b2,v2]]")]),
            c("control: dup pair", D_NONE, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3')", "23505", &[]),
            c("insert dup v", D_UV, "INSERT INTO u (id, a, b, v) VALUES (3, 'a3', 'b3', 'v1')", "ok", &[(2, "[[1,a1,b1,v1],[2,a2,b2,v2],[3,a3,b3,v1]]")]),
            c("dup pair stays", D_UV, "INSERT INTO u (id, a, b, v) VALUES (3, 'a1', 'b1', 'v3')", "23505", &[]),
            c("upsert v", D_UV, "INSERT INTO u (id, a, b, v) VALUES (3, 'a3', 'b3', 'v1') ON CONFLICT (v) DO NOTHING", "42P10", &[]),
            c("on constraint v key", D_UV, "INSERT INTO u (id, a, b, v) VALUES (3, 'a3', 'b3', 'v1') ON CONFLICT ON CONSTRAINT u_v_key DO NOTHING", "42704", &[]),
            c("upsert pair stays", D_UV, "INSERT INTO u (id, a, b, v) VALUES (9, 'a1', 'b1', 'v9') ON CONFLICT (a, b) DO UPDATE SET v = 'w'", "ok", &[(2, "[[1,a1,b1,w],[2,a2,b2,v2]]")]),
            c("insert id zero", D_UPOS, "INSERT INTO u (id, a, b, v) VALUES (0, 'a3', 'b3', 'v3')", "ok", &[(2, "[[0,a3,b3,v3],[1,a1,b1,v1],[2,a2,b2,v2]]")]),
            c("update id negative", D_UPOS, "UPDATE u SET id = -5 WHERE id = 1", "ok", &[(2, "[[-5,a1,b1,v1],[2,a2,b2,v2]]")]),
            c("dup pk stays", D_UPOS, "INSERT INTO u (id, a, b, v) VALUES (1, 'a3', 'b3', 'v3')", "23505", &[]),
            c("control: id zero", D_NONE, "INSERT INTO u (id, a, b, v) VALUES (0, 'a3', 'b3', 'v3')", "23514", &[]),
        ],
    );
}

const KN_NULL: &str = "[[1,Null],[2,2]]";
const K_SEED: &str = "[[1,1],[2,2]]";

#[test]
fn foreign_key_actions_and_deferred_commit_match_oracle() {
    let del = "DELETE FROM par2 WHERE id = 1";
    let upd = "UPDATE par2 SET id = 5 WHERE id = 1";
    let mut deferred = c(
        "deferred fk stays, commit fails",
        D_NONE,
        "INSERT INTO kd (id, pid) VALUES (3, 99)",
        "ok",
        &[],
    );
    deferred.commit = "23503";
    let mut deferred_ka = c(
        "only ka dropped, deferred kd fails at commit",
        D_KA,
        del,
        "ok",
        &[],
    );
    deferred_ka.commit = "23503";
    let mut deferred_ka_upd = c(
        "ka and kn dropped, deferred kd update fails at commit",
        D_KN_KA,
        upd,
        "ok",
        &[],
    );
    deferred_ka_upd.commit = "23503";
    run_cases(
        "sql3740-m-fk",
        &[
            c("no action blocks delete", D_KD, del, "23503", &[]),
            c(
                "no action blocks delete with kn and kd dropped",
                D_KN_KD,
                del,
                "23503",
                &[],
            ),
            deferred_ka,
            deferred_ka_upd,
            c(
                "ka and kd dropped, set null applies",
                D_KA_KD,
                del,
                "ok",
                &[(6, "[[2]]"), (3, KN_NULL), (4, K_SEED), (5, K_SEED)],
            ),
            c(
                "all dropped, set null does not apply",
                D_KN_KA_KD,
                del,
                "ok",
                &[(6, "[[2]]"), (3, K_SEED), (4, K_SEED), (5, K_SEED)],
            ),
            c(
                "all dropped, update parent key",
                D_KN_KA_KD,
                upd,
                "ok",
                &[(6, "[[2],[5]]"), (3, K_SEED)],
            ),
            c("ka stays blocks update", D_KN_KD, upd, "23503", &[]),
            deferred,
            c(
                "deferred dropped, orphan commit ok",
                D_KD,
                "INSERT INTO kd (id, pid) VALUES (3, 99)",
                "ok",
                &[(5, "[[1,1],[2,2],[3,99]]")],
            ),
            c(
                "ka dropped, orphan ok",
                D_KA,
                "INSERT INTO ka (id, pid) VALUES (3, 99)",
                "ok",
                &[(4, "[[1,1],[2,2],[3,99]]")],
            ),
            c(
                "kn dropped, orphan ok",
                D_KN,
                "INSERT INTO kn (id, pid) VALUES (3, 99)",
                "ok",
                &[(3, "[[1,1],[2,2],[3,99]]")],
            ),
            c(
                "control: kn orphan before drop",
                D_NONE,
                "INSERT INTO kn (id, pid) VALUES (3, 99)",
                "23503",
                &[],
            ),
            c(
                "control: ka orphan before drop",
                D_NONE,
                "INSERT INTO ka (id, pid) VALUES (3, 99)",
                "23503",
                &[],
            ),
            c(
                "kn kept, orphan stays rejected after ka dropped",
                D_KA,
                "INSERT INTO kn (id, pid) VALUES (3, 99)",
                "23503",
                &[],
            ),
            c(
                "truncate parent after fks dropped",
                D_KN_KA_KD,
                "TRUNCATE par2",
                "ok",
                &[(6, "[]")],
            ),
        ],
    );
}

// ---- 入口: COPY・EXPLAIN・暗黙 Tx ----

/// `COPY FROM STDIN`・`COPY TO STDOUT` は DROP を先に確定させた世界と一致し、外した制約は効かず残る制約は効く。
/// 途中の行で失敗した COPY は Tx を `Failed` にし、先に成功した文の値だけが残る（`ROLLBACK TO` で戻した後も）。
#[test]
fn copy_after_drop_constraint_matches_oracle_and_leaves_no_partial_rows() {
    use Step::*;
    let ins = "COPY t (id, code, n) FROM STDIN";
    let ins4 = "COPY t (id, code, n, pid) FROM STDIN";
    let cases: Vec<NamedCase> = vec![
        (
            "dup code allowed",
            D_CODE,
            vec![Drop, CopyIn(ins, b"3\tc1\t9\n")],
            vec!["ok"],
        ),
        (
            "dup code kept",
            D_CK,
            vec![Drop, CopyIn(ins, b"3\tc1\t9\n")],
            vec!["23505"],
        ),
        (
            "dup id after code dropped",
            D_CODE,
            vec![Drop, CopyIn(ins, b"1\tzz\t9\n")],
            vec!["23505"],
        ),
        (
            "dup id after pk dropped",
            D_PK,
            vec![Drop, CopyIn(ins, b"1\tzz\t9\n")],
            vec!["ok"],
        ),
        (
            "check dropped",
            D_CK,
            vec![Drop, CopyIn(ins, b"3\tc3\t-1\n")],
            vec!["ok"],
        ),
        (
            "check kept",
            D_CODE,
            vec![Drop, CopyIn(ins, b"3\tc3\t-1\n")],
            vec!["23514"],
        ),
        (
            "fk dropped",
            D_FK,
            vec![Drop, CopyIn(ins4, b"3\tc3\t3\t99\n")],
            vec!["ok"],
        ),
        (
            "fk kept",
            D_CK,
            vec![Drop, CopyIn(ins4, b"3\tc3\t3\t99\n")],
            vec!["23503"],
        ),
        (
            "copy out sees the duplicate",
            D_CODE,
            vec![
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)"),
                CopyOut("COPY t TO STDOUT"),
            ],
            vec!["ok", "ok"],
        ),
        (
            "copy out",
            D_PK,
            vec![Drop, CopyOut("COPY t TO STDOUT")],
            vec!["ok"],
        ),
        (
            "failing row in the middle keeps nothing of the copy",
            D_CODE,
            vec![
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c3', 3)"),
                Sql("SAVEPOINT g"),
                CopyIn(ins, b"5\tz5\t5\n6\tz6\t-1\n"),
                Sql("ROLLBACK TO g"),
                Sql("SELECT id FROM t ORDER BY id"),
            ],
            vec!["ok", "ok", "23514", "ok", "ok"],
        ),
        (
            "duplicate in the middle keeps nothing of the copy",
            D_CK,
            vec![
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c3', 3)"),
                Sql("SAVEPOINT g"),
                CopyIn(ins, b"5\tz5\t5\n6\tc1\t-1\n"),
                Sql("ROLLBACK TO g"),
                Sql("SELECT id FROM t ORDER BY id"),
            ],
            vec!["ok", "ok", "23505", "ok", "ok"],
        ),
    ];
    let cases: Vec<_> = cases
        .into_iter()
        .map(|(n, d, steps, want)| (n.to_string(), Script::new(d, steps), Some(want)))
        .collect();
    collect_mismatches("sql3740-copy", &cases);
    // 絶対値: 途中で失敗した COPY の行（5）は COMMIT 後に残らず、先に成功した INSERT（3）だけが残る。
    for (i, (name, sc, _)) in cases.iter().enumerate() {
        if name.contains("in the middle") {
            let got = play(&format!("sql3740-copy-abs-{i}"), sc, true);
            assert_eq!(got.commit, Ok("Commit".to_string()), "{name}");
            assert_eq!(
                compact(&got.dumps[0]),
                "[[1,c1,1,1],[2,c2,2,2],[3,c3,3,Null]]",
                "{name}"
            );
        }
    }
}

/// `EXPLAIN`・`EXPLAIN ANALYZE` の形は DROP を先に確定させた世界と一致する（`ANALYZE` は実行して巻き戻す）。
#[test]
fn explain_after_drop_constraint_matches_oracle() {
    let seed_t: &[(usize, &str)] = &[(0, "[[1,c1,1,1],[2,c2,2,2]]")];
    run_cases(
        "sql3740-explain",
        &[
            c("explain upsert code", D_CODE, "EXPLAIN INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING", "42P10", &[]),
            c("explain on constraint", D_CODE, "EXPLAIN INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT ON CONSTRAINT t_code DO NOTHING", "42704", &[]),
            c("explain upsert code control", D_CK, "EXPLAIN INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING", "ok", seed_t),
            c("explain upsert id after pk dropped", D_PK, "EXPLAIN INSERT INTO t (id, code, n) VALUES (3, 'c3', 9) ON CONFLICT (id) DO NOTHING", "42P10", &[]),
            c("explain select", D_CODE, "EXPLAIN SELECT id FROM t WHERE code = 'c1'", "ok", seed_t),
            c("explain point select", D_PK, "EXPLAIN SELECT id FROM t WHERE id = 1", "ok", seed_t),
            c("explain update", D_CK, "EXPLAIN UPDATE t SET n = -1 WHERE id = 1", "ok", seed_t),
            c("explain delete", D_FK, "EXPLAIN DELETE FROM par WHERE id = 1", "ok", seed_t),
            c("analyze dup code", D_CODE, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)", "ok", &[(0, T_DUP_C1)]),
            c("analyze dup code kept", D_CK, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)", "23505", &[]),
            c("analyze check", D_CK, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET n = -1 WHERE id = 1", "ok", &[(0, "[[1,c1,-1,1],[2,c2,2,2]]")]),
            c("analyze check kept", D_CODE, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) UPDATE t SET n = -1 WHERE id = 1", "23514", &[]),
            c("analyze fk cascade gone", D_FK, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) DELETE FROM par WHERE id = 1", "ok", &[(0, "[[1,c1,1,1],[2,c2,2,2]]"), (1, "[[2,p2]]")]),
            c("analyze upsert", D_CODE, "EXPLAIN (ANALYZE, TIMING OFF, SUMMARY OFF) INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING", "42P10", &[]),
        ],
    );
}

/// 暗黙 Tx（`BEGIN` を含まない複数文メッセージ）。DROP を同じメッセージに積んだ世界と、DROP を先に確定させた世界の
/// 全文の結果・COMMIT・表の中身が一致する。途中の文が失敗したらメッセージ全体が戻る（先に成功した文の値も残らない）。
#[test]
fn implicit_transaction_after_drop_constraint_matches_oracle() {
    struct Msg {
        name: &'static str,
        drops: &'static [&'static str],
        stmts: &'static [&'static str],
        want: &'static [&'static str],
        after: Option<&'static str>,
    }
    let msgs = [
        Msg {
            name: "two duplicates",
            drops: D_CODE,
            stmts: &[
                "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)",
                "INSERT INTO t (id, code, n) VALUES (4, 'c1', 4)",
            ],
            want: &["ok", "ok"],
            after: Some("[[1,c1,1,1],[2,c2,2,2],[3,c1,3,Null],[4,c1,4,Null]]"),
        },
        Msg {
            name: "second statement violates a kept check",
            drops: D_CODE,
            stmts: &[
                "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)",
                "INSERT INTO t (id, code, n) VALUES (4, 'c4', -1)",
            ],
            want: &["ok", "23514"],
            after: None,
        },
        Msg {
            name: "second statement violates a kept unique",
            drops: D_CK,
            stmts: &[
                "INSERT INTO t (id, code, n) VALUES (3, 'c3', -1)",
                "INSERT INTO t (id, code, n) VALUES (4, 'c1', 4)",
            ],
            want: &["ok", "23505"],
            after: None,
        },
        Msg {
            name: "upsert is rejected",
            drops: D_CODE,
            stmts: &[
                "INSERT INTO t (id, code, n) VALUES (3, 'c1', 3) ON CONFLICT (code) DO NOTHING",
            ],
            want: &["42P10"],
            after: None,
        },
        Msg {
            name: "truncate then insert",
            drops: D_PK,
            stmts: &[
                "TRUNCATE t",
                "INSERT INTO t (id, code, n) VALUES (1, 'a', 1), (1, 'b', 2)",
            ],
            want: &["ok", "ok"],
            after: Some("[[1,a,1,Null],[1,b,2,Null]]"),
        },
    ];
    let seed = seed_dumps();
    for (i, m) in msgs.iter().enumerate() {
        let mut worlds = Vec::new();
        for in_tx in [true, false] {
            let (core, _g) = seeded(&format!("sql3740-implicit-{i}-{in_tx}"));
            if !in_tx {
                for d in m.drops {
                    auto(&core, "alice", d);
                }
            }
            let mut session = bound_session("alice");
            let mut txn = core.new_session_transaction();
            core.begin_implicit_transaction(&mut txn, &session)
                .expect("begin implicit");
            let mut seen = Vec::new();
            let all: Vec<&str> = if in_tx {
                m.drops.iter().chain(m.stmts.iter()).copied().collect()
            } else {
                m.stmts.to_vec()
            };
            let nd = if in_tx { m.drops.len() } else { 0 };
            let mut failed = false;
            for (k, st) in all.iter().enumerate() {
                let r = render(tx_as(&core, "alice", &mut session, &mut txn, st));
                if k >= nd {
                    seen.push(r.clone());
                }
                if r.is_err() {
                    failed = true;
                    break;
                }
            }
            let commit = if failed {
                Err("rolled back".to_string())
            } else {
                txn.commit_implicit(&mut session)
                    .map(|_| "commit".to_string())
                    .map_err(|e| format!("{}: {e}", e.wire_code()))
            };
            let dumps: Vec<Obs> = DUMPS.iter().map(|d| dump(&core, "alice", d)).collect();
            worlds.push((seen, commit, dumps));
        }
        let (got, want) = (&worlds[0], &worlds[1]);
        assert_eq!(got, want, "{}", m.name);
        let codes: Vec<&str> = got.0.iter().map(code).collect();
        assert_eq!(codes, m.want, "{}", m.name);
        match m.after {
            Some(exp) => assert_eq!(compact(&got.2[0]), exp, "{}", m.name),
            None => assert_eq!(got.2, seed, "{}: nothing of the message remains", m.name),
        }
    }
}

// ---- 足し直し・巻き戻し ----

/// 同名の制約の足し直し: 外した後に同じ名前で作り直すと、以降は新しい制約に従う（正の検証と `23505`・`23514`・
/// `23503`）。足し直し自体も、外している間に書いた行を検査する。
#[test]
fn re_added_constraint_with_the_same_name_governs_later_statements() {
    use Step::*;
    const RE_CODE: &[&str] = &[
        "ALTER TABLE t DROP CONSTRAINT t_code",
        "ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (n)",
    ];
    const RE_CK: &[&str] = &[
        "ALTER TABLE t DROP CONSTRAINT t_ck",
        "ALTER TABLE t ADD CONSTRAINT t_ck CHECK (n >= 1)",
    ];
    const RE_PK: &[&str] = &[
        "ALTER TABLE t DROP CONSTRAINT t_code",
        "ALTER TABLE t DROP CONSTRAINT t_pkey",
        "ALTER TABLE t ADD CONSTRAINT t_pkey PRIMARY KEY (code)",
    ];
    const RE_FK: &[&str] = &[
        "ALTER TABLE t DROP CONSTRAINT t_fk",
        "ALTER TABLE t ADD CONSTRAINT t_fk FOREIGN KEY (pid) REFERENCES par (id)",
    ];
    let cases: Vec<NamedCase> = vec![
        (
            "unique moved to n: dup n rejected",
            RE_CODE,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 1)")],
            vec!["23505"],
        ),
        (
            "unique moved to n: dup code now allowed",
            RE_CODE,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 9)")],
            vec!["ok"],
        ),
        (
            "unique moved to n: upsert on n resolves",
            RE_CODE,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'x', 1) ON CONFLICT (n) DO UPDATE SET code = excluded.code")],
            vec!["ok"],
        ),
        (
            "unique moved to n: upsert on code is 42P10",
            RE_CODE,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 9) ON CONFLICT (code) DO NOTHING")],
            vec!["42P10"],
        ),
        (
            "unique moved to n: on constraint resolves the new key",
            RE_CODE,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'x', 1) ON CONFLICT ON CONSTRAINT t_code DO NOTHING")],
            vec!["ok"],
        ),
        (
            "check tightened: new bound rejects 0",
            RE_CK,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'c3', 0)")],
            vec!["23514"],
        ),
        (
            "check tightened: new bound accepts 1",
            RE_CK,
            vec![Drop, Sql("INSERT INTO t (id, code, n) VALUES (3, 'c3', 1)")],
            vec!["ok"],
        ),
        (
            "unique re-added over duplicates written while dropped",
            D_NONE,
            vec![
                Sql("ALTER TABLE t DROP CONSTRAINT t_code"),
                Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
                Sql("ALTER TABLE t ADD CONSTRAINT t_code UNIQUE (code)"),
            ],
            vec!["ok", "ok", "23505"],
        ),
        (
            "pk moved to code: dup id allowed, dup code rejected",
            RE_PK,
            vec![
                Drop,
                Sql("INSERT INTO t (id, code, n) VALUES (1, 'z', 3)"),
                Sql("INSERT INTO t (id, code, n) VALUES (9, 'c1', 3)"),
            ],
            vec!["ok", "23505"],
        ),
        (
            "fk re-added with no action: parent delete is rejected",
            RE_FK,
            vec![Drop, Sql("DELETE FROM par WHERE id = 1")],
            vec!["23503"],
        ),
        (
            "fk re-added: orphan is rejected",
            RE_FK,
            vec![Drop, Sql("INSERT INTO t (id, code, n, pid) VALUES (3, 'c3', 3, 99)")],
            vec!["23503"],
        ),
        (
            "fk re-added: valid child accepted",
            RE_FK,
            vec![Drop, Sql("INSERT INTO t (id, code, n, pid) VALUES (3, 'c3', 3, 2)")],
            vec!["ok"],
        ),
    ];
    let cases: Vec<_> = cases
        .into_iter()
        .map(|(n, d, steps, want)| (n.to_string(), Script::new(d, steps), Some(want)))
        .collect();
    collect_mismatches("sql3740-readd", &cases);
}

/// 制約の名前を書き込み先に指した文（`reclassify_dropped_index_name` と同じ系統の名前引き）。制約の名前は関係名でも
/// 索引名でもないため、DROP の前（`control`）も後も `42P01` で、DROP を積んだ世界は DROP を先に確定させた世界と一致する
/// （`CREATE INDEX` の索引名のような `42809` の補正は要らない。この表は DROP の寄与ではなく、名前引きが無いことの固定）。
#[test]
fn writes_to_a_dropped_constraint_index_name_match_oracle() {
    run_cases(
        "sql3740-idxname",
        &[
            c(
                "insert into unique name",
                D_CODE,
                "INSERT INTO t_code (id) VALUES (1)",
                "42P01",
                &[],
            ),
            c(
                "update unique name",
                D_CODE,
                "UPDATE t_code SET id = 1",
                "42P01",
                &[],
            ),
            c(
                "delete unique name",
                D_CODE,
                "DELETE FROM t_code",
                "42P01",
                &[],
            ),
            c(
                "truncate unique name",
                D_CODE,
                "TRUNCATE t_code",
                "42P01",
                &[],
            ),
            c(
                "insert into pk name",
                D_PK,
                "INSERT INTO t_pkey (id) VALUES (1)",
                "42P01",
                &[],
            ),
            c("delete pk name", D_PK, "DELETE FROM t_pkey", "42P01", &[]),
            c(
                "control: insert into unique name",
                D_NONE,
                "INSERT INTO t_code (id) VALUES (1)",
                "42P01",
                &[],
            ),
            c(
                "control: delete pk name",
                D_NONE,
                "DELETE FROM t_pkey",
                "42P01",
                &[],
            ),
            c(
                "select dropped check name",
                D_CK,
                "SELECT id FROM t_ck",
                "42P01",
                &[],
            ),
        ],
    );
}

// ---- Parse を DROP の前（`BEGIN` の前を含む）に済ませ、Bind を DROP の後に行う形 ----

/// ドライバが `BEGIN` の前・DROP の前に Parse だけ済ませ、DROP の後に Bind・Execute する形。DROP を先に確定させた世界と
/// 全手一致し、古い推論・古い索引で成功しない（`ON CONFLICT (列)` は `42P10`、`ON CONSTRAINT` は `42704`、外した制約は
/// 効かず、残した制約は効く）。`want` は Tx 側の各手（Prepare・BEGIN・DROP を除く）の SQLSTATE。
#[test]
fn statement_parsed_before_drop_and_bound_after_matches_oracle() {
    use Step::*;
    const UPS: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (code) DO UPDATE SET n = excluded.n";
    const UPS_ID: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT (id) DO UPDATE SET n = excluded.n";
    const ON_CON: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3) ON CONFLICT ON CONSTRAINT t_code DO NOTHING";
    const DUP: &str = "INSERT INTO t (id, code, n) VALUES ($1, $2, $3)";
    const VALS: &[&str] = &["3", "c1", "9"];
    struct P {
        name: &'static str,
        drops: &'static [&'static str],
        sql: &'static str,
        vals: &'static [&'static str],
        want: &'static str,
    }
    let cases = [
        P {
            name: "upsert code",
            drops: D_CODE,
            sql: UPS,
            vals: VALS,
            want: "42P10",
        },
        P {
            name: "on constraint",
            drops: D_CODE,
            sql: ON_CON,
            vals: VALS,
            want: "42704",
        },
        P {
            name: "dup code",
            drops: D_CODE,
            sql: DUP,
            vals: VALS,
            want: "ok",
        },
        P {
            name: "upsert id after pk dropped",
            drops: D_PK,
            sql: UPS_ID,
            vals: &["1", "z", "9"],
            want: "42P10",
        },
        P {
            name: "dup id after pk dropped",
            drops: D_PK,
            sql: DUP,
            vals: &["1", "z", "9"],
            want: "ok",
        },
        P {
            name: "check dropped",
            drops: D_CK,
            sql: DUP,
            vals: &["3", "c3", "-1"],
            want: "ok",
        },
        P {
            name: "unique kept",
            drops: D_CK,
            sql: DUP,
            vals: VALS,
            want: "23505",
        },
        P {
            name: "check kept",
            drops: D_CODE,
            sql: DUP,
            vals: &["3", "c3", "-1"],
            want: "23514",
        },
        P {
            name: "pk kept",
            drops: D_CODE,
            sql: DUP,
            vals: &["1", "c9", "9"],
            want: "23505",
        },
    ];
    for before_begin in [true, false] {
        let mut bad = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let steps = if before_begin {
                vec![
                    Prepare("p", c.sql),
                    Sql("BEGIN"),
                    Drop,
                    BindPrepared("p", c.vals),
                    Exec("p"),
                ]
            } else {
                vec![
                    Prepare("p", c.sql),
                    Drop,
                    BindPrepared("p", c.vals),
                    Exec("p"),
                ]
            };
            let mut sc = Script::new(c.drops, steps);
            sc.explicit_begin = before_begin;
            let got = play(&format!("sql3740-parse-{before_begin}-{i}-t"), &sc, true);
            let orc = play(&format!("sql3740-parse-{before_begin}-{i}-o"), &sc, false);
            // 各手から DROP の応答を除いて並べる。
            let nd = c.drops.len();
            let skip = if before_begin { 2 } else { 1 };
            let g: Vec<&Obs> = got
                .steps
                .iter()
                .enumerate()
                .filter(|(k, _)| !(*k >= skip && *k < skip + nd))
                .map(|(_, o)| o)
                .collect();
            let o: Vec<&Obs> = orc.steps.iter().collect();
            if g != o {
                bad.push(format!(
                    "{}: before_begin={before_begin}: tx={g:?} oracle={o:?}",
                    c.name
                ));
            }
            if got.commit != orc.commit || got.dumps != orc.dumps {
                bad.push(format!("{}: commit/contents differ", c.name));
            }
            let last = g.last().map(|o| code(o)).unwrap_or("none");
            if last != c.want {
                bad.push(format!(
                    "{}: before_begin={before_begin}: want {} got {last}",
                    c.name, c.want
                ));
            }
        }
        assert!(
            bad.is_empty(),
            "{} mismatches:\n{}",
            bad.len(),
            bad.join("\n")
        );
    }
}

/// PRIMARY KEY を外して同じ `id` の行を 2 つにした後の点検索・UPDATE・DELETE は、2 行に当たる（古い PK 索引・疑似 id で
/// 1 行に絞らない）。簡易クエリと、PK を外す前に Parse した拡張クエリの Bind 後の両方。
#[test]
fn point_forms_hit_both_rows_after_primary_key_is_dropped() {
    use Step::*;
    let dup = Sql("INSERT INTO t (id, code, n) VALUES (1, 'z', 9)");
    for (name, tail) in [
        (
            "select",
            Sql("SELECT code FROM t WHERE id = 1 ORDER BY code"),
        ),
        ("update", Sql("UPDATE t SET n = 7 WHERE id = 1")),
        ("delete", Sql("DELETE FROM t WHERE id = 1")),
    ] {
        for ext in [false, true] {
            let tail_steps = if ext {
                let sql = match name {
                    "select" => "SELECT code FROM t WHERE id = $1 ORDER BY code",
                    "update" => "UPDATE t SET n = 7 WHERE id = $1",
                    _ => "DELETE FROM t WHERE id = $1",
                };
                vec![Prepare("p", sql), BindPrepared("p", &["1"]), Exec("p")]
            } else {
                vec![tail.clone()]
            };
            // Parse は PK を外す前（Tx の前）に済ませる拡張クエリの形も含める。
            let mut steps = Vec::new();
            if ext {
                steps.push(tail_steps[0].clone());
                steps.push(Sql("BEGIN"));
                steps.push(Drop);
                steps.push(dup.clone());
                steps.push(tail_steps[1].clone());
                steps.push(tail_steps[2].clone());
            } else {
                steps.push(Drop);
                steps.push(dup.clone());
                steps.push(tail_steps[0].clone());
            }
            let mut sc = Script::new(D_PK, steps);
            sc.explicit_begin = ext;
            let got = play(&format!("sql3740-pt-{name}-{ext}-t"), &sc, true);
            let orc = play(&format!("sql3740-pt-{name}-{ext}-o"), &sc, false);
            let last_g = got.steps.last().expect("steps");
            let last_o = orc.steps.last().expect("steps");
            assert_eq!(last_g, last_o, "{name} ext={ext}");
            let expect: Obs = match name {
                "select" => Ok("[ResultRow { id: 0, score: 0.0, cells: [Text(\"c1\")] }, ResultRow { id: 0, score: 0.0, cells: [Text(\"z\")] }]".to_string()),
                "update" => Ok("Update(UpdateOutcome { rows_affected: 2 })".to_string()),
                _ => Ok("Delete(DeleteOutcome { rows_affected: 2 })".to_string()),
            };
            assert_eq!(last_g, &expect, "{name} ext={ext}");
            assert_eq!(got.dumps, orc.dumps, "{name} ext={ext}");
        }
    }
}

/// 同じ Tx の中での積み直し: `ROLLBACK TO` で DROP を戻した後に、同じ DROP を積み直しても、重複 INSERT が通る
/// （DROP を先に確定させた世界と一致し、巻き戻しの残骸が無い）。巻き戻した間の重複は残らない。
#[test]
fn drop_restacked_inside_the_same_tx_after_rollback_to_matches_oracle() {
    use Step::*;
    let sc = Script::new(
        D_CODE,
        vec![
            Sql("SAVEPOINT s0"),
            Drop,
            Sql("INSERT INTO t (id, code, n) VALUES (3, 'c1', 3)"),
            Sql("ROLLBACK TO s0"),
            Sql("SAVEPOINT g"),
            Sql("INSERT INTO t (id, code, n) VALUES (4, 'c1', 4)"),
            Sql("ROLLBACK TO g"),
            Drop,
            Sql("INSERT INTO t (id, code, n) VALUES (5, 'c1', 5)"),
        ],
    );
    let got = play("sql3740-restack-t", &sc, true);
    // 戻した後・積み直す前の重複は `23505`（制約が復元している）。積み直した後は通る。Tx 側だけの手順なので、
    // 比較はオラクル（DROP 確定済み）ではなく絶対値で行う。
    let codes: Vec<&str> = got.steps.iter().map(code).collect();
    assert_eq!(
        codes,
        ["ok", "ok", "ok", "ok", "ok", "23505", "ok", "ok", "ok"],
        "{:?}",
        got.steps
    );
}

/// 主キーを外した後の `GROUP BY id` の形。PostgreSQL が主キーへの関数従属で許す「`GROUP BY id` で他の列を出す」形は、この
/// エンジンでは集計項目の無い SELECT 句として DROP の有無・PK の有無に関わらず `42601` で拒否され（`control` も同じ）、
/// 主キーへの関数従属の判定自体が存在しない。集計を伴う形は PK の有無で応答が変わらない。いずれも PK を先に確定させた世界と
/// 応答（SQLSTATE・文言）が一致する。
#[test]
fn group_by_primary_key_dependency_is_not_a_feature_and_is_unchanged_by_the_drop() {
    run_cases(
        "sql3740-groupby",
        &[
            c(
                "control: group by id with pk",
                D_NONE,
                "SELECT id, code FROM t GROUP BY id",
                "42601",
                &[],
            ),
            c(
                "group by id after pk dropped",
                D_PK,
                "SELECT id, code FROM t GROUP BY id",
                "42601",
                &[],
            ),
            c(
                "group by id, code after pk dropped",
                D_PK,
                "SELECT id, code FROM t GROUP BY id, code",
                "42601",
                &[],
            ),
            c(
                "aggregate by id after pk dropped",
                D_PK,
                "SELECT id, count(*) FROM t GROUP BY id",
                "ok",
                &[],
            ),
            c(
                "aggregate by id after unique dropped",
                D_CODE,
                "SELECT id, count(*) FROM t GROUP BY id",
                "ok",
                &[],
            ),
        ],
    );
}
