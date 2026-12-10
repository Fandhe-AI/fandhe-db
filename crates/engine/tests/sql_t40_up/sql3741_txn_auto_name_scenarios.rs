//! 同じ Tx で消した名前と自動命名の衝突（SQL-80・Issue #3741。設計記録: `docs/design/explicit-transaction.md` の
//! 「#3741 の実装記録」）の場面別の結合テスト。基準世界（同じ DDL を自動コミットで先に確定し、DDL を積んでいない Tx）と
//! 応答を比べ、期待は絶対値でも固定する。越境（3 テナント）・巻き戻し・入口（拡張・Describe・COPY・EXPLAIN・暗黙 Tx）・
//! 消す側 × 取り直す側の表を持つ。拒否の受け皿は #3693（再作成名の参照の受理）。
use std::sync::Arc;

use engine::catalog::ddl_export::SchemaDdlScope;
use engine::core::{CopyPlan, EngineCore, ParsedSql};
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use super::sql3741_txn_auto_name_matrix::{
    ctx, new_core, session_of, summarize, Resp, OPERATOR, STRICT_MSG,
};
use crate::temp_db::CleanupGuard;

pub(super) struct Sess<'a> {
    pub core: &'a EngineCore,
    pub tenant: &'static str,
    pub s: SessionState,
    pub txn: SessionTransaction<'a>,
}

impl<'a> Sess<'a> {
    pub fn new(core: &'a EngineCore, tenant: &'static str) -> Self {
        let mut who = OPERATOR;
        who.tenant = tenant;
        Self {
            core,
            tenant,
            s: session_of(who),
            txn: core.new_session_transaction(),
        }
    }
    pub fn q(&mut self, sql: &str) -> Resp {
        summarize(
            self.core
                .execute_sql_in_txn(&ctx(self.tenant), &mut self.s, &mut self.txn, sql),
        )
    }
    /// 拡張クエリ（Parse → refresh → Bind → Describe → Execute）。
    pub fn ext(&mut self, sql: &str) -> Resp {
        let c = ctx(self.tenant);
        let r = (|| {
            let p = self
                .core
                .parse_sql_prepared_with_declared_in_txn(&self.s, &self.txn, sql, &[])
                .map(Arc::new)?;
            let refreshed = self.core.refresh_prepared_in_txn(&self.s, &self.txn, &p)?;
            let parsed: ParsedSql =
                self.core
                    .bind_refreshed_in_txn(&self.s, &self.txn, &refreshed, &[])?;
            self.core
                .describe_parsed_in_txn(&self.s, &self.txn, &parsed)?;
            self.core
                .execute_prepared_in_txn(&c, &mut self.s, &mut self.txn, &refreshed, &parsed)
        })();
        summarize(r)
    }
    /// Describe だけ（Execute しない）。
    pub fn describe(&mut self, sql: &str) -> Resp {
        let r: Result<(), SqlSurfaceError> = (|| {
            let p = self
                .core
                .parse_sql_prepared_with_declared_in_txn(&self.s, &self.txn, sql, &[])
                .map(Arc::new)?;
            let refreshed = self.core.refresh_prepared_in_txn(&self.s, &self.txn, &p)?;
            let parsed: ParsedSql =
                self.core
                    .bind_refreshed_in_txn(&self.s, &self.txn, &refreshed, &[])?;
            self.core
                .describe_parsed_in_txn(&self.s, &self.txn, &parsed)?;
            Ok(())
        })();
        match r {
            Ok(()) => Resp::Done("Described".into()),
            Err(e) => Resp::Err(e.wire_code(), e.client_message()),
        }
    }
    pub fn copy_from(&mut self, sql: &str, data: &[u8]) -> Resp {
        let policy = ctx(self.tenant);
        let r = (|| {
            let plan = self
                .core
                .begin_copy_in_txn(&policy, &self.s, &mut self.txn, sql)?;
            let CopyPlan::From(mut cs) = plan else {
                panic!("not COPY FROM")
            };
            cs.feed(data)?;
            let batch = cs.finish()?;
            self.core
                .commit_copy_in_txn_in_session(&policy, &mut self.s, &mut self.txn, batch)
                .map(|o| o.rows_affected)
        })();
        match r {
            Ok(n) => Resp::Affected(n),
            Err(e) => Resp::Err(e.wire_code(), e.client_message()),
        }
    }
    pub fn copy_to(&mut self, sql: &str) -> Resp {
        match self
            .core
            .begin_copy_in_txn(&ctx(self.tenant), &self.s, &mut self.txn, sql)
        {
            Ok(CopyPlan::To(_, result, _)) => Resp::Affected(result.rows.len() as u64),
            Ok(CopyPlan::From(_)) => panic!("COPY FROM"),
            Err(e) => Resp::Err(e.wire_code(), e.client_message()),
        }
    }
    /// 各文を SAVEPOINT の内側で流して `ROLLBACK TO` で戻す（失敗しても次の文へ進める。書き込みも残さない）。
    pub fn each(&mut self, probes: &[&str]) -> Vec<Resp> {
        let mut out = Vec::new();
        for p in probes {
            assert_eq!(self.q("SAVEPOINT pr"), Resp::Done("Savepoint".into()));
            out.push(self.q(p));
            assert_eq!(
                self.q("ROLLBACK TO pr"),
                Resp::Done("Rollback".into()),
                "{p}"
            );
        }
        out
    }
    /// SAVEPOINT の内側で `f` を流し、`ROLLBACK TO` で戻す（失敗した文の後も次の観測へ進める）。
    pub fn guarded(&mut self, f: impl FnOnce(&mut Self) -> Resp) -> Resp {
        assert_eq!(self.q("SAVEPOINT gd"), Resp::Done("Savepoint".into()));
        let r = f(self);
        assert_eq!(self.q("ROLLBACK TO gd"), Resp::Done("Rollback".into()));
        r
    }
    /// 暗黙 Tx（`BEGIN` を含まない複数文メッセージ）。最初の失敗で中断して全体を巻き戻す（wire 層と同じ）。
    pub fn implicit(&mut self, stmts: &[&str]) -> (Vec<Resp>, bool) {
        self.core
            .begin_implicit_transaction(&mut self.txn, &self.s)
            .expect("begin implicit");
        let mut out = Vec::new();
        for q in stmts {
            let r = self.q(q);
            let failed = matches!(r, Resp::Err(..));
            out.push(r);
            if failed {
                self.txn.abort_implicit();
                return (out, false);
            }
        }
        (out, self.txn.commit_implicit(&mut self.s).is_ok())
    }
    /// 自動コミット（Tx 外）で 1 文。
    pub fn auto(&mut self, sql: &str) -> Resp {
        summarize(
            self.core
                .execute_sql_in_session(&ctx(self.tenant), &mut self.s, sql),
        )
    }
}

pub(super) fn setup_as(core: &EngineCore, tenant: &'static str, sqls: &[&str]) {
    let mut who = OPERATOR;
    who.tenant = tenant;
    let mut s = session_of(who);
    for q in sqls {
        core.execute_sql_in_session(&ctx(tenant), &mut s, q)
            .unwrap_or_else(|e| panic!("{tenant}: {q}: {e:?}"));
    }
}

pub(super) fn fixture(label: &str, crowd: bool) -> (EngineCore, CleanupGuard) {
    fixture_with(label, crowd, false)
}

/// `legacy` が真なら、従来方式の表 `lg(v INTEGER)`（疑似列 `id`）へ、公開 API（`insert_typed_row`）で alice・bob・carol の
/// Public・Private の行を同じ id 空間に入れる（alice: id 1 Public・2 Private、bob: 3 Private・4 Public、
/// carol: 5 Private・6 Public。値は id × 10 の位取りで alice 10・20、bob 300・400、carol 500・600）。
pub(super) fn fixture_with(label: &str, crowd: bool, legacy: bool) -> (EngineCore, CleanupGuard) {
    let (core, g) = if legacy {
        let path = crate::temp_db::unique_db_path(label);
        let storage = engine::storage::Storage::open(&path).expect("open storage");
        storage
            .create_table(&engine::catalog::TableSchema::new(
                "lg",
                vec![engine::catalog::ColumnDef::new(
                    "v",
                    engine::catalog::ColumnType::Integer,
                    true,
                )],
            ))
            .expect("legacy table");
        use engine::storage::Visibility::{Private, Public};
        for (tenant, id, vis, v) in [
            ("alice", 1u64, Public, 10),
            ("alice", 2, Private, 20),
            ("bob", 3, Private, 300),
            ("bob", 4, Public, 400),
            ("carol", 5, Private, 500),
            ("carol", 6, Public, 600),
        ] {
            engine::tenant::insert_typed_row(
                &storage,
                "lg",
                &ctx(tenant),
                id,
                vis,
                &[engine::row_codec::Value::Integer(v)],
                &engine::recovery::required_op_id::OperationId::parse(&format!("lg-{id}"))
                    .expect("op id"),
            )
            .expect("insert legacy row");
        }
        (
            EngineCore::from_storage(storage, Box::new(engine::kernel::CpuScalarProvider)),
            CleanupGuard(path),
        )
    } else {
        new_core(label)
    };
    setup_as(
        &core,
        "alice",
        &[
            "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
            "INSERT INTO u (id, body) VALUES (10, 'a') USING OPERATION_ID 'a10'",
            "INSERT INTO u (id, body) VALUES (11, 'a') USING OPERATION_ID 'a11'",
            "CREATE TABLE t (id BIGINT PRIMARY KEY, n SERIAL)",
            "INSERT INTO t (id) VALUES (1) USING OPERATION_ID 'at1'",
            "CREATE VIEW x_n_seq AS SELECT id FROM u",
        ],
    );
    if crowd {
        for (tenant, schema) in [("bob", "hidden"), ("carol", "vault")] {
            setup_as(&core, tenant, &[
                &format!("CREATE SCHEMA {schema}"),
                &format!("CREATE TABLE {schema}.u (id BIGINT PRIMARY KEY, body TEXT)"),
                &format!("INSERT INTO {schema}.u (id, body) VALUES (10, 'secret') USING OPERATION_ID '{tenant}-s10'"),
                "INSERT INTO u (id, body) VALUES (10, 'pub-secret') USING OPERATION_ID 'x10'",
                "INSERT INTO u (id, body) VALUES (11, 'priv-secret') USING OPERATION_ID 'x11'",
            ]);
        }
    }
    (core, g)
}

fn strict() -> Resp {
    Resp::Err("0A000", STRICT_MSG.to_string())
}

fn schema_missing(name: &str) -> Resp {
    Resp::Err("3F000", format!("schema does not exist: {name}"))
}

fn ids(v: &[i64]) -> Resp {
    Resp::Rows(format!(
        "{:?}",
        v.iter()
            .map(|n| format!("[SignedInteger({n})]"))
            .collect::<Vec<_>>()
    ))
}

fn pairs(v: &[(i64, i64)]) -> Resp {
    Resp::Rows(format!(
        "{:?}",
        v.iter()
            .map(|(a, b)| format!("[SignedInteger({a}), SignedInteger({b})]"))
            .collect::<Vec<_>>()
    ))
}

fn id_text(v: &[(i64, &str)]) -> Resp {
    Resp::Rows(format!(
        "{:?}",
        v.iter()
            .map(|(a, b)| format!("[SignedInteger({a}), Text({b:?})]"))
            .collect::<Vec<_>>()
    ))
}

fn inserted() -> Resp {
    Resp::Done("Insert(InsertOutcome { rows_affected: 1, incremental: None })".into())
}

fn dump_of(core: &EngineCore, tenant: &str) -> Vec<String> {
    let mut out = Vec::new();
    core.export_schema_ddl(&SchemaDdlScope::shared_and_tenant(tenant), |st| {
        out.push(st.sql.to_string());
        Ok::<(), std::convert::Infallible>(())
    })
    .expect("dump");
    out
}

const VIEW_THEN_SERIAL: &[&str] = &["DROP VIEW x_n_seq", "CREATE TABLE x (n SERIAL PRIMARY KEY)"];
const DROPCOL_ADDCOL: &[&str] = &[
    "ALTER TABLE t DROP COLUMN n",
    "ALTER TABLE t ADD COLUMN n SERIAL",
];

const TENANT_PROBES: [&str; 10] = [
    "SELECT id FROM u",
    "SELECT id, body FROM u ORDER BY id",
    "UPDATE u SET body = 'z' WHERE id = 10",
    "DELETE FROM u WHERE id = 11",
    "INSERT INTO u (id, body) VALUES (12, 'n') USING OPERATION_ID 'n12'",
    "SELECT id FROM hidden.u",
    "SELECT id FROM vault.u",
    "INSERT INTO hidden.u (id, body) VALUES (1, 'x') USING OPERATION_ID 'h1'",
    "UPDATE vault.u SET body = 'z'",
    "SELECT nextval('hidden.q')",
];

/// 越境（Issue #3741）: alice の取り直しの形（`DROP VIEW` → SERIAL の表、`DROP COLUMN` → `ADD COLUMN` の SERIAL）の後の文は、
/// bob・carol（同じキーの行・SCHEMA の同名表・public の同名ビュー）の有無で応答（件数・タグ・SQLSTATE・文言）が変わらず、
/// 他テナントの SCHEMA を指す文は誰も持たない世界と同じ `3F000`（`to_string()` まで）になる。値は絶対値で固定する。
#[test]
// tracked: #3693
fn retake_responses_do_not_depend_on_other_tenants() {
    let base_expect = [
        ids(&[10, 11]),
        id_text(&[(10, "a"), (11, "a")]),
        Resp::Affected(1),
        Resp::Affected(1),
        inserted(),
        schema_missing("hidden"),
        schema_missing("vault"),
        schema_missing("hidden"),
        schema_missing("vault"),
        schema_missing("hidden"),
    ];
    let mut strict_expect = vec![strict(); 5];
    strict_expect.extend_from_slice(&base_expect[5..]);
    for (name, ddl, tx_expect) in [
        ("view-then-serial", VIEW_THEN_SERIAL, &strict_expect),
        ("dropcol-addcol", DROPCOL_ADDCOL, &base_expect.to_vec()),
    ] {
        let mut seen: Vec<(Vec<Resp>, Vec<Resp>)> = Vec::new();
        for crowd in [false, true] {
            let (core, _g) = fixture("t3741-A", crowd);
            let mut a = Sess::new(&core, "alice");
            for d in ddl {
                assert!(matches!(a.auto(d), Resp::Done(_)), "{name}: {d}");
            }
            a.q("BEGIN");
            let base = a.each(&TENANT_PROBES);
            let (core2, _g2) = fixture("t3741-B", crowd);
            let mut b = Sess::new(&core2, "alice");
            b.q("BEGIN");
            for d in ddl {
                assert!(matches!(b.q(d), Resp::Done(_)), "{name}: {d}");
            }
            let tx = b.each(&TENANT_PROBES);
            assert_eq!(base, base_expect, "{name} crowd={crowd} base");
            assert_eq!(&tx, tx_expect, "{name} crowd={crowd} tx");
            seen.push((base, tx));
        }
        // bob・carol がいる世界と誰もいない世界で、alice の応答は 1 文ずつ同じ（`to_string()` まで）。
        for (x, y) in seen[0].1.iter().zip(&seen[1].1) {
            assert_eq!(format!("{x:?}"), format!("{y:?}"), "{name}");
        }
    }
}

/// 同じ Tx が書いた観測の対象（同じテナントの別 alice・bob・carol の別セッション）。
fn observers(core: &EngineCore, probe: &str) -> Vec<Resp> {
    ["alice", "bob", "carol"]
        .iter()
        .map(|t| Sess::new(core, t).auto(probe))
        .collect()
}

/// 越境の書き込みと可視性: 取り直しの DDL は未コミットの間、同じテナントの別セッション（別 alice）・bob・carol の
/// どれからも見えず（旧い定義のまま）、COMMIT の後にだけ見える。COMMIT した alice の UPDATE・DELETE は bob・carol の
/// 同じキーの行・SCHEMA の表に及ばない。ROLLBACK すると他のセッションからは何も変わらない。値は絶対値で固定する。
#[test]
fn retake_writes_and_visibility_stay_inside_the_tenant() {
    let undefined = |n: &str| Resp::Err("42P01", format!("undefined table: {n}"));
    let no_column = Resp::Err("42703", "column does not exist: extra".into());
    let none = Resp::Rows("[]".into());
    // --- `DROP VIEW` → SERIAL の表: 未コミットは旧ビューのまま、ROLLBACK は何も変えず、COMMIT で新しい表だけが見える。
    let (core, _g) = fixture("t3741-W", true);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    for d in VIEW_THEN_SERIAL {
        assert!(matches!(a.q(d), Resp::Done(_)), "{d}");
    }
    assert_eq!(
        observers(&core, "SELECT id FROM x_n_seq"),
        vec![ids(&[10, 11]); 3],
        "uncommitted view"
    );
    assert_eq!(
        observers(&core, "SELECT n FROM x"),
        vec![undefined("x"); 3],
        "uncommitted table"
    );
    assert_eq!(a.q("UPDATE u SET body = 'z'"), strict());
    assert_eq!(a.q("ROLLBACK"), Resp::Done("Rollback".into()));
    assert_eq!(
        observers(&core, "SELECT id FROM x_n_seq"),
        vec![ids(&[10, 11]); 3],
        "after rollback"
    );
    assert_eq!(
        observers(&core, "SELECT n FROM x"),
        vec![undefined("x"); 3],
        "after rollback"
    );
    let (core, _g) = fixture("t3741-W2", true);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    for d in VIEW_THEN_SERIAL {
        a.q(d);
    }
    assert_eq!(a.q("COMMIT"), Resp::Done("Commit".into()));
    assert_eq!(
        observers(&core, "SELECT id FROM x_n_seq"),
        vec![undefined("x_n_seq"); 3],
        "after commit"
    );
    assert_eq!(
        observers(&core, "SELECT n FROM x"),
        vec![none.clone(); 3],
        "after commit"
    );
    // --- `DROP COLUMN` → `ADD COLUMN` の SERIAL（と、後続の列追加で旧い定義と区別する）: 未コミットは旧い定義。
    let (core, _g) = fixture("t3741-W3", true);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    for d in DROPCOL_ADDCOL
        .iter()
        .chain(&["ALTER TABLE t ADD COLUMN extra INT"])
    {
        assert!(matches!(a.q(d), Resp::Done(_)), "{d}");
    }
    assert_eq!(
        observers(&core, "SELECT extra FROM t"),
        vec![no_column.clone(); 3],
        "uncommitted column"
    );
    assert_eq!(
        observers(&core, "SELECT id, n FROM t ORDER BY id"),
        vec![pairs(&[(1, 1)]), none.clone(), none.clone()]
    );
    assert_eq!(a.q("UPDATE u SET body = 'z'"), Resp::Affected(2));
    assert_eq!(a.q("DELETE FROM u WHERE id = 11"), Resp::Affected(1));
    assert_eq!(a.q("COMMIT"), Resp::Done("Commit".into()));
    assert_eq!(
        observers(&core, "SELECT extra FROM t"),
        vec![
            Resp::Rows(r#"["[Null]"]"#.into()),
            none.clone(),
            none.clone()
        ],
        "after commit"
    );
    assert_eq!(
        a.auto("SELECT id, body FROM u ORDER BY id"),
        id_text(&[(10, "z")])
    );
    // bob・carol の行・SCHEMA の表は変わらない。
    for tenant in ["bob", "carol"] {
        let mut o = Sess::new(&core, tenant);
        assert_eq!(
            o.auto("SELECT id, body FROM u ORDER BY id"),
            id_text(&[(10, "pub-secret"), (11, "priv-secret")]),
            "{tenant}"
        );
        let schema = if tenant == "bob" { "hidden" } else { "vault" };
        assert_eq!(
            o.auto(&format!("SELECT id, body FROM {schema}.u")),
            id_text(&[(10, "secret")]),
            "{tenant}"
        );
    }
}

/// 巻き戻し（Issue #3741）: 取り直しの前の SAVEPOINT へ `ROLLBACK TO` すると旧い名前・SEQUENCE が戻る。Tx の中・COMMIT の後の
/// autocommit のどちらでも、何もしなかった世界と同じ応答・同じ採番になり、戻した後に積み直すと再び固定文言の `0A000`。
#[test]
// tracked: #3693
fn rollback_to_before_retake_restores_names_and_sequences() {
    let probes = [
        "SELECT id FROM x_n_seq",
        "SELECT n FROM x",
        "SELECT id, n FROM t ORDER BY id",
        "SELECT id FROM u",
    ];
    let expect = [
        ids(&[10, 11]),
        Resp::Err("42P01", "undefined table: x".into()),
        pairs(&[(1, 1)]),
        ids(&[10, 11]),
    ];
    for (name, ddl) in [
        ("view-then-serial", VIEW_THEN_SERIAL),
        ("dropcol-addcol", DROPCOL_ADDCOL),
    ] {
        let (core, _g) = fixture("t3741-RB", false);
        let mut a = Sess::new(&core, "alice");
        a.q("BEGIN");
        a.q("SAVEPOINT s0");
        for d in ddl {
            assert!(matches!(a.q(d), Resp::Done(_)), "{name}: {d}");
        }
        assert_eq!(a.q("ROLLBACK TO s0"), Resp::Done("Rollback".into()));
        assert_eq!(a.each(&probes), expect, "{name} inside");
        // 旧い SEQUENCE の採番が続く（取り直した SEQUENCE の 1 からではない）。
        assert_eq!(
            a.q("INSERT INTO t (id, n) VALUES (3, nextval('t_n_seq')) USING OPERATION_ID 'p3'"),
            inserted()
        );
        assert_eq!(
            a.q("INSERT INTO t (id) VALUES (2) USING OPERATION_ID 'p2'"),
            inserted()
        );
        assert_eq!(
            a.q("SELECT id, n FROM t ORDER BY id"),
            pairs(&[(1, 1), (2, 3), (3, 2)]),
            "{name}"
        );
        assert_eq!(a.q("COMMIT"), Resp::Done("Commit".into()));
        let after: Vec<Resp> = probes.iter().map(|p| a.auto(p)).collect();
        // 何もしなかった世界。
        let (core0, _g0) = fixture("t3741-RB0", false);
        let mut z = Sess::new(&core0, "alice");
        z.auto("INSERT INTO t (id, n) VALUES (3, nextval('t_n_seq')) USING OPERATION_ID 'p3'");
        z.auto("INSERT INTO t (id) VALUES (2) USING OPERATION_ID 'p2'");
        let pristine: Vec<Resp> = probes.iter().map(|p| z.auto(p)).collect();
        assert_eq!(after[0], expect[0], "{name}");
        assert_eq!(after[1], expect[1], "{name}");
        assert_eq!(after[3], expect[3], "{name}");
        assert_eq!(
            after[2],
            pairs(&[(1, 1), (2, 3), (3, 2)]),
            "{name} after commit"
        );
        assert_eq!(after, pristine, "{name}");
        assert_eq!(dump_of(&core, "alice"), dump_of(&core0, "alice"), "{name}");
    }
    // 戻した後の積み直しは再び厳格側。
    let (core, _g) = fixture("t3741-RB2", false);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    a.q("SAVEPOINT s0");
    for d in VIEW_THEN_SERIAL {
        a.q(d);
    }
    a.q("ROLLBACK TO s0");
    assert_eq!(a.q("SELECT id FROM u"), ids(&[10, 11]));
    for d in VIEW_THEN_SERIAL {
        assert!(matches!(a.q(d), Resp::Done(_)));
    }
    assert_eq!(a.q("SELECT id FROM u"), strict());
    // DDL の後の SAVEPOINT へ戻っても厳格側のまま（取り直しは巻き戻っていない）。
    assert_eq!(a.q("ROLLBACK TO s0"), Resp::Done("Rollback".into()));
    assert_eq!(a.q("SELECT id FROM u"), ids(&[10, 11]));
}

/// ROLLBACK の後の別接続の読み取り・書き込み: 取り直しを積んだ Tx の ROLLBACK の後、同じ表への別セッションの書き込みを
/// COMMIT しても、別接続の読み取りは Tx を流さなかった世界と一致する（世代キャッシュに古い取り直しが残らない）。
#[test]
fn rollback_leaves_no_stale_generation_for_other_connections() {
    for (name, ddl) in [
        ("view-then-serial", VIEW_THEN_SERIAL),
        ("dropcol-addcol", DROPCOL_ADDCOL),
    ] {
        let run = |with_tx: bool| -> Vec<Resp> {
            let (core, _g) = fixture("t3741-GC", false);
            if with_tx {
                let mut a = Sess::new(&core, "alice");
                a.q("BEGIN");
                for d in ddl {
                    assert!(matches!(a.q(d), Resp::Done(_)));
                }
                // 取り直した表・列を Tx の中で読み書きしてから ROLLBACK する。
                let _ = a.q("SELECT id FROM u");
                assert_eq!(a.q("ROLLBACK"), Resp::Done("Rollback".into()));
            }
            let mut w = Sess::new(&core, "alice");
            let mut out = vec![
                w.auto("INSERT INTO u (id, body) VALUES (12, 'w') USING OPERATION_ID 'w12'"),
                w.auto("INSERT INTO t (id) VALUES (2) USING OPERATION_ID 'wt2'"),
            ];
            for q in [
                "SELECT id FROM u",
                "SELECT id, n FROM t ORDER BY id",
                "SELECT id FROM x_n_seq",
                "SELECT n FROM x",
            ] {
                out.push(Sess::new(&core, "alice").auto(q));
                out.push(Sess::new(&core, "bob").auto(q));
            }
            out
        };
        let with = run(true);
        assert_eq!(with, run(false), "{name}");
        assert_eq!(
            with,
            vec![
                inserted(),
                inserted(),
                ids(&[10, 11, 12]),
                ids(&[]),
                pairs(&[(1, 1), (2, 2)]),
                ids(&[]),
                ids(&[10, 11, 12]),
                ids(&[]),
                Resp::Err("42P01", "undefined table: x".into()),
                Resp::Err("42P01", "undefined table: x".into()),
            ],
            "{name}"
        );
    }
}

/// 入口（Issue #3741）: 取り直しで厳格側（`removed`）になった Tx の拡張クエリ（Execute）・`COPY FROM STDIN`・`COPY TO STDOUT`・
/// `EXPLAIN` は固定文言の `0A000`、Describe だけは受理（スキーマの記述だけで行を読まない）。同じ DDL を自動コミットで
/// 確定した世界（DDL を積んでいない Tx）では、拡張クエリは行を返し、COPY・EXPLAIN は受理される。
#[test]
// tracked: #3693
fn entries_are_strict_after_retake_and_accepted_in_the_autocommit_world() {
    let explain = Resp::Done(
        "Explain(QueryResult { columns: [Computed { name: \"QUERY PLAN\", ty: Some(Text) }], rows: [ResultRow { id: 0, score: 0.0, cells: [Text(\"scalar_plan: plain_scan\")] }, ResultRow { id: 0, score: 0.0, cells: [Text(\"access_path: full_scan\")] }] })"
            .into(),
    );
    let copy_from = "COPY u (id, body) FROM STDIN USING OPERATION_ID 'c1'";
    let data = b"30\tz\n";
    let observe = |a: &mut Sess<'_>| -> Vec<Resp> {
        vec![
            a.guarded(|s| s.ext("SELECT id FROM u")),
            a.guarded(|s| s.describe("SELECT id FROM u")),
            a.guarded(|s| s.copy_from(copy_from, data)),
            a.guarded(|s| s.copy_to("COPY u TO STDOUT")),
            a.guarded(|s| s.q("EXPLAIN SELECT id FROM u")),
        ]
    };
    let (core, _g) = fixture("t3741-EN", false);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    for d in VIEW_THEN_SERIAL {
        assert!(matches!(a.q(d), Resp::Done(_)));
    }
    let described = Resp::Done("Described".into());
    assert_eq!(
        observe(&mut a),
        vec![strict(), described.clone(), strict(), strict(), strict()]
    );
    // 暗黙 Tx（複数文メッセージ）: 取り直しの後の参照で全体が巻き戻る。取り直しだけなら確定する。
    let (core, _g) = fixture("t3741-IM", false);
    let (rs, committed) = Sess::new(&core, "alice").implicit(&[
        VIEW_THEN_SERIAL[0],
        VIEW_THEN_SERIAL[1],
        "SELECT id FROM u",
    ]);
    assert!(!committed);
    assert_eq!(rs[2], strict());
    assert!(matches!(rs[0], Resp::Done(_)) && matches!(rs[1], Resp::Done(_)));
    assert_eq!(
        Sess::new(&core, "alice").auto("SELECT id FROM x_n_seq"),
        ids(&[10, 11]),
        "rolled back as a whole"
    );
    let (rs, committed) = Sess::new(&core, "alice").implicit(VIEW_THEN_SERIAL);
    assert!(committed && rs.len() == 2);
    assert_eq!(
        Sess::new(&core, "alice").auto("SELECT id FROM x_n_seq"),
        Resp::Err("42P01", "undefined table: x_n_seq".into())
    );
    // 基準世界。
    let (core, _g) = fixture("t3741-EN0", false);
    setup_as(&core, "alice", VIEW_THEN_SERIAL);
    let mut a = Sess::new(&core, "alice");
    a.q("BEGIN");
    assert_eq!(
        observe(&mut a),
        vec![
            ids(&[10, 11]),
            described,
            Resp::Affected(1),
            Resp::Affected(2),
            explain
        ]
    );
}

/// 消す側（VIEW・TABLE・INDEX・SEQUENCE・CASCADE で消えたビュー・制約）× 取り直す側（CREATE TABLE の SERIAL・IDENTITY、
/// ADD COLUMN、複数アクション、列名が重ならない形、明示名の表・索引・制約、RENAME）の表。各組で、DDL 各文の応答は自動コミットで
/// 先に確定した世界と同じ、後続文は表の判定（`S` = 固定文言の `0A000`、`A` = 受理で行 10・11）、Tx を COMMIT した後の
/// カタログ（論理ダンプ）は基準世界と一致し、厳格側で ROLLBACK した後は何も残らない。
/// 同じ種類の作り直し（表 → 表・ビュー → 索引）は Issue #3784 で受理した（`A`）。
/// 選ばなかった組: `RENAME` を消す側にする形（`removed` で、常に `S`。#3552 の既存テスト）。
#[test]
// tracked: #3693
fn drop_side_by_retake_side_table() {
    const VICTIMS: [(&str, &[&str], &str); 6] = [
        (
            "view",
            &["CREATE VIEW x_n_seq AS SELECT id FROM u"],
            "DROP VIEW x_n_seq",
        ),
        (
            "table",
            &["CREATE TABLE x_n_seq (id BIGINT PRIMARY KEY)"],
            "DROP TABLE x_n_seq",
        ),
        (
            "index",
            &["CREATE INDEX x_n_seq ON u (body)"],
            "DROP INDEX x_n_seq",
        ),
        (
            "sequence",
            &["CREATE SEQUENCE x_n_seq"],
            "DROP SEQUENCE x_n_seq",
        ),
        (
            "cascaded-view",
            &[
                "CREATE TABLE w (id BIGINT PRIMARY KEY)",
                "CREATE VIEW x_n_seq AS SELECT id FROM w",
            ],
            "DROP TABLE w CASCADE",
        ),
        (
            "constraint",
            &["ALTER TABLE u ADD CONSTRAINT x_n_seq UNIQUE (body)"],
            "ALTER TABLE u DROP CONSTRAINT x_n_seq",
        ),
    ];
    const TAKERS: [(&str, &[&str], &[&str]); 10] = [
        (
            "create-serial",
            &[],
            &["CREATE TABLE x (n SERIAL PRIMARY KEY)"],
        ),
        (
            "create-identity",
            &[],
            &["CREATE TABLE x (n BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)"],
        ),
        (
            "add-serial",
            &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
            &["ALTER TABLE x ADD COLUMN n SERIAL"],
        ),
        (
            "add-identity",
            &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
            &["ALTER TABLE x ADD COLUMN n BIGINT GENERATED BY DEFAULT AS IDENTITY"],
        ),
        (
            "multi-add",
            &["CREATE TABLE x (id BIGINT PRIMARY KEY)"],
            &["ALTER TABLE x ADD COLUMN k INT, ADD COLUMN n SERIAL"],
        ),
        (
            "other-column",
            &[],
            &["CREATE TABLE x (m SERIAL PRIMARY KEY)"],
        ),
        (
            "explicit-table",
            &[],
            &["CREATE TABLE x_n_seq (id BIGINT PRIMARY KEY)"],
        ),
        ("create-index", &[], &["CREATE INDEX x_n_seq ON u (body)"]),
        (
            "add-constraint",
            &[],
            &["ALTER TABLE u ADD CONSTRAINT x_n_seq UNIQUE (body)"],
        ),
        (
            "rename",
            &["CREATE TABLE w2 (id BIGINT PRIMARY KEY)"],
            &["ALTER TABLE w2 RENAME TO x_n_seq"],
        ),
    ];
    // 行 = 消す側、列 = 取り直す側（TAKERS の順）。
    const VERDICT: [&str; 6] = [
        "SSSSSASAAS",
        "SSSSSAAAAS",
        "SSSSSASAAS",
        "SSSSSASSAS",
        "SSSSSASAAS",
        "AAAAAAAAAA",
    ];
    for (vi, (vn, vpre, vdrop)) in VICTIMS.iter().enumerate() {
        for (ti, (tn, tpre, tddl)) in TAKERS.iter().enumerate() {
            let build = |label: &str| {
                let (core, g) = new_core(label);
                setup_as(
                    &core,
                    "alice",
                    &[
                        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)",
                        "INSERT INTO u (id, body) VALUES (10, 'a') USING OPERATION_ID 'a10'",
                        "INSERT INTO u (id, body) VALUES (11, 'b') USING OPERATION_ID 'a11'",
                    ],
                );
                setup_as(&core, "alice", vpre);
                setup_as(&core, "alice", tpre);
                (core, g)
            };
            let mut ddl = vec![*vdrop];
            ddl.extend(tddl.iter().copied());
            let label = format!("{vn} x {tn}");
            let want_strict = VERDICT[vi].as_bytes()[ti] == b'S';
            // 基準世界。
            let (base, _g0) = build("t3741-MX0");
            let mut b = Sess::new(&base, "alice");
            let base_ddl: Vec<Resp> = ddl.iter().map(|d| b.auto(d)).collect();
            assert!(
                base_ddl.iter().all(|r| matches!(r, Resp::Done(_))),
                "{label}: {base_ddl:?}"
            );
            b.q("BEGIN");
            assert_eq!(b.q("SELECT id FROM u"), ids(&[10, 11]), "{label} base");
            // DDL を積んだ Tx（後続文の判定）。
            let (core, _g1) = build("t3741-MX1");
            let mut a = Sess::new(&core, "alice");
            a.q("BEGIN");
            let tx_ddl: Vec<Resp> = ddl.iter().map(|d| a.q(d)).collect();
            assert_eq!(tx_ddl, base_ddl, "{label}");
            let follow = a.q("SELECT id FROM u");
            if want_strict {
                assert_eq!(follow, strict(), "{label}");
                assert_eq!(a.q("ROLLBACK"), Resp::Done("Rollback".into()), "{label}");
                let (pristine, _g2) = build("t3741-MX2");
                assert_eq!(
                    dump_of(&core, "alice"),
                    dump_of(&pristine, "alice"),
                    "{label} rollback leaves nothing"
                );
            } else {
                assert_eq!(follow, ids(&[10, 11]), "{label}");
                assert_eq!(a.q("COMMIT"), Resp::Done("Commit".into()), "{label}");
                assert_eq!(
                    dump_of(&core, "alice"),
                    dump_of(&base, "alice"),
                    "{label} commit matches autocommit"
                );
            }
            // 後続文なしで COMMIT した Tx のカタログは、厳格側でも基準世界と一致する。
            let (core3, _g3) = build("t3741-MX3");
            let mut c = Sess::new(&core3, "alice");
            c.q("BEGIN");
            for d in &ddl {
                c.q(d);
            }
            assert_eq!(c.q("COMMIT"), Resp::Done("Commit".into()), "{label}");
            assert_eq!(
                dump_of(&core3, "alice"),
                dump_of(&base, "alice"),
                "{label} DDL-only commit"
            );
        }
    }
}

/// 越境の行（Public・Private）: 従来方式の表 `lg` に alice・bob・carol の Public・Private の行が同じ id 空間に在るとき、
/// 取り直しを積んだ alice の読み取りは自分の行と他テナントの Public 行（RLS-10 の読み取り規則）だけで、bob・carol の Private 行は
/// 読めない。書き込みは自分の行だけに及び、他テナントの Public・Private の行は書き換わらず消えない（id の指定を含む）。厳格側（`DROP VIEW` → SERIAL）は固定文言の `0A000`、受理される形（`DROP COLUMN` → `ADD COLUMN`）は
/// 基準世界と同じ。COMMIT した後も bob・carol の行は変わらない。
#[test]
// tracked: #3693
fn retake_does_not_touch_other_tenants_public_and_private_rows() {
    let probes = [
        "SELECT id, v FROM lg ORDER BY id",
        "SELECT v FROM lg WHERE id = 3",
        "UPDATE lg SET v = 0 WHERE id = 4",
        "UPDATE lg SET v = 99",
        "DELETE FROM lg WHERE id = 6",
        "DELETE FROM lg",
    ];
    // 疑似列 `id` の型は `Integer`、`v` は `SignedInteger`。
    let own = |v: &[(i64, i64)]| {
        Resp::Rows(format!(
            "{:?}",
            v.iter()
                .map(|(a, b)| format!("[Integer({a}), SignedInteger({b})]"))
                .collect::<Vec<_>>()
        ))
    };
    let base_expect = [
        own(&[(1, 10), (2, 20), (4, 400), (6, 600)]),
        ids(&[]),
        Resp::Affected(0),
        Resp::Affected(2),
        Resp::Affected(0),
        Resp::Affected(2),
    ];
    for (name, ddl, tx_expect) in [
        ("view-then-serial", VIEW_THEN_SERIAL, vec![strict(); 6]),
        ("dropcol-addcol", DROPCOL_ADDCOL, base_expect.to_vec()),
    ] {
        let (core, _g) = fixture_with("t3741-LG0", true, true);
        let mut a = Sess::new(&core, "alice");
        for d in ddl {
            assert!(matches!(a.auto(d), Resp::Done(_)), "{name}: {d}");
        }
        a.q("BEGIN");
        assert_eq!(a.each(&probes), base_expect, "{name} base");
        let (core2, _g2) = fixture_with("t3741-LG1", true, true);
        let mut b = Sess::new(&core2, "alice");
        b.q("BEGIN");
        for d in ddl {
            assert!(matches!(b.q(d), Resp::Done(_)), "{name}: {d}");
        }
        assert_eq!(b.each(&probes), tx_expect, "{name} tx");
        // 書き込みを COMMIT しても bob・carol の行は変わらない（受理される形のみ書ける）。
        if name == "dropcol-addcol" {
            assert_eq!(b.q("UPDATE lg SET v = 99"), Resp::Affected(2));
            assert_eq!(b.q("DELETE FROM lg WHERE id = 1"), Resp::Affected(1));
            assert_eq!(b.q("COMMIT"), Resp::Done("Commit".into()));
            assert_eq!(
                b.auto("SELECT id, v FROM lg ORDER BY id"),
                own(&[(2, 99), (4, 400), (6, 600)])
            );
        } else {
            assert_eq!(b.q("ROLLBACK"), Resp::Done("Rollback".into()));
        }
        // bob・carol の自分の行は変わらず、alice の Private 行（id 2）は見えない。alice の Public 行（id 1）は、
        // 受理される形で alice が消した後は見えず、そうでなければ他テナントの Public 行として見える。
        let (bob, carol) = if name == "dropcol-addcol" {
            (
                own(&[(3, 300), (4, 400), (6, 600)]),
                own(&[(4, 400), (5, 500), (6, 600)]),
            )
        } else {
            (
                own(&[(1, 10), (3, 300), (4, 400), (6, 600)]),
                own(&[(1, 10), (4, 400), (5, 500), (6, 600)]),
            )
        };
        assert_eq!(
            Sess::new(&core2, "bob").auto("SELECT id, v FROM lg ORDER BY id"),
            bob,
            "{name} bob"
        );
        assert_eq!(
            Sess::new(&core2, "carol").auto("SELECT id, v FROM lg ORDER BY id"),
            carol,
            "{name} carol"
        );
    }
}
