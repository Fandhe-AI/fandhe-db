//! matview の UNIQUE 索引の一意性の有効性（#3858・#3862・#3864・#3865）を、alice・bob・carol の 3 テナントの
//! 越境の観点で通しに固定する結合テスト（TABLE-42・RLS-10 (b)・TASK-349 のポインタ。Issue #3866、親: #3730）。
//!
//! 固定する規則は 4 つ:
//! 1. `CREATE UNIQUE INDEX` の走査は実行者の文脈だけ。bob の文脈の重複は alice の結果（成否・SQLSTATE・文言・
//!    応答・確認点の数）を変えない
//! 2. 実行者以外の文脈の一意性は、実体化・REFRESH の時点で文脈ごとに判定して記録する
//! 3. 一意性を満たさない文脈は `REFRESH ... CONCURRENTLY` の適格から外れる（`55000`）
//! 4. 判定できない文脈（印なし・認証構成から外れた文脈・上限超過）も適格から外れる（fail-closed）
//!
//! 所要時間は壁時計ではなく、中断の確認点の通過回数（`install_fire_after_checks_counting_immediate`・
//! `checks_seen`）で決定的に比べる。壁時計・環境変数・スレッド数には依存しない（束ね先の基準。確認点の状態は
//! thread-local）。
//!
//! Tx 内の形の前提: 3 テナントを注入した構成では、Tx 内の `CREATE MATERIALIZED VIEW` は `42501`（#3629）。
//! 他テナントの実体と共存できる Tx 内の形は「確定済み matview への `CREATE UNIQUE INDEX`」だけで、
//! 「同じ Tx で作った matview」は実行者が全文脈を包含する構成に限られ、他テナントの実体と共存しない。
//!
//! REFRESH ... WITH DATA（#3943）は実行者の文脈だけを同期で入れ替え、他文脈は旧実体を残したまま印を打ち直して
//! commit 後のジョブへ委ねる。他文脈の一意性の有効性は、そのジョブの完了で新しい実体とともに記録される（テストは
//! `drain_materialization_jobs` で流しきる）。認証構成から外した文脈の旧実体は REFRESH で消えず、起動時の掃除（#3950。
//! `request_matview_startup_sweep` を要求した起動）が回収する（本ファイルは要求しない構成なので残る）。本ファイルは索引作成と適格判定の経路だけを比べ、残る経路の現状は末尾のテストが固定する。

use std::cell::Cell;
use std::rc::Rc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::{EngineCore, MaterializationJobLimits};
use engine::interrupt::{
    checks_seen, install_fire_after_checks_counting_immediate, probe_fired_site, InterruptReason,
    InterruptScope,
};
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::result_limits::ResultLimits;
use engine::row_codec::Value;
use engine::sql::allowlist::SqlSurfaceError;
use engine::sql::mode::SessionState;
use engine::sql::transaction::{SessionTransaction, TransactionStatus};
use engine::sql::SqlOutcome;
use engine::storage::{Storage, Visibility};

use crate::matview_jobs::drain_materialization_jobs;
use crate::temp_db;
use temp_db::{unique_db_path, CleanupGuard};

const MV: &str = "CREATE MATERIALIZED VIEW mv AS SELECT body FROM docs";
const INDEX: &str = "CREATE UNIQUE INDEX ux_body ON mv (body)";
const CONCURRENTLY: &str = "REFRESH MATERIALIZED VIEW CONCURRENTLY mv";
const PLAIN: &str = "REFRESH MATERIALIZED VIEW mv";
const READ_MV: &str = "SELECT body FROM mv ORDER BY body LIMIT 3";

fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn ddl_session() -> SessionState {
    let mut session = SessionState::default();
    session.allow_ddl();
    session
}

fn seed(storage: &Storage, tenant: &str, id: u64, body: &str) {
    engine::tenant::insert_typed_row(
        storage,
        "docs",
        &ctx(tenant),
        id,
        Visibility::Private,
        &[
            Value::Vector(vec![id as f32, 0.0]),
            Value::Text("ja".to_string()),
            Value::Text(body.to_string()),
        ],
        &OperationId::parse(&format!("seed-{id}")).expect("valid operation id"),
    )
    .expect("seed row");
}

/// 世界の構成。基表の行は注入の有無によらず同じ（bob の行は常に基表にある）。
#[derive(Clone)]
struct Spec {
    /// 実体化対象に注入するテナント（この順）。
    injected: Vec<&'static str>,
    /// bob の行の body。重複を含めれば bob の文脈だけが一意でなくなる。
    bob: Vec<String>,
    /// alice の追加の行の body。重複を含めれば alice の文脈が一意でなくなる。
    alice_extra: Vec<&'static str>,
    /// 実体化・REFRESH の文脈ごとの行数の上限。
    limit: Option<usize>,
}

impl Spec {
    /// bob を注入しない世界（bob の実体が無い世界）。比較の基準。
    fn w0() -> Self {
        Spec {
            injected: vec!["alice", "carol"],
            bob: vec!["b1".into()],
            alice_extra: vec![],
            limit: None,
        }
    }
    /// bob が一意の世界。
    fn w1() -> Self {
        Spec {
            injected: vec!["alice", "bob", "carol"],
            ..Spec::w0()
        }
    }
    /// bob の文脈に重複がある世界。
    fn w2() -> Self {
        Spec {
            bob: vec!["dup".into(), "dup".into()],
            ..Spec::w1()
        }
    }
    /// bob の文脈に重複があり、行数も多い世界（他テナントの量の差を作る）。
    fn w3() -> Self {
        Spec {
            bob: (0..40).map(|i| format!("dup{}", i % 20)).collect(),
            ..Spec::w1()
        }
    }
    fn all() -> Vec<(&'static str, Spec)> {
        vec![
            ("w0", Spec::w0()),
            ("w1", Spec::w1()),
            ("w2", Spec::w2()),
            ("w3", Spec::w3()),
        ]
    }
}

fn build_storage(label: &str, spec: &Spec) -> (Storage, std::path::PathBuf, CleanupGuard) {
    let path = unique_db_path(label);
    let guard = CleanupGuard(path.clone());
    let storage = Storage::open(&path).expect("open storage");
    storage
        .create_table(&TableSchema::new(
            "docs",
            vec![
                ColumnDef::new("embedding", ColumnType::Vector(2), false),
                ColumnDef::new("lang", ColumnType::Text, false),
                ColumnDef::new("body", ColumnType::Text, false),
            ],
        ))
        .expect("create table");
    let mut id = 1u64;
    let mut put = |tenant: &str, body: &str| {
        seed(&storage, tenant, id, body);
        id += 1;
    };
    for body in ["a1", "a2", "a3"].iter().chain(spec.alice_extra.iter()) {
        put("alice", body);
    }
    for body in &spec.bob {
        put("bob", body);
    }
    put("carol", "c1");
    (storage, path, guard)
}

fn core_over(storage: Storage, spec: &Spec) -> EngineCore {
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    if let Some(n) = spec.limit {
        core = core.with_result_limits(ResultLimits::new(n));
    }
    core.with_materialization_contexts(spec.injected.iter().map(|t| ctx(t)).collect::<Vec<_>>())
        // 他文脈の実体化ジョブの失敗を待たずに流しきれるよう、再試行 0 回・待ち 0 にする（#3943）。
        .with_materialization_job_limits(
            MaterializationJobLimits::new(
                usize::MAX,
                std::time::Duration::from_secs(60),
                0,
                std::time::Duration::ZERO,
            )
            .expect("limits"),
        )
}

/// 先頭が `CleanupGuard`: 呼び出し側は `let (_g, core) = world(..)` と束縛し、ローカルの逆順 drop で
/// `EngineCore`（redb 保持）が先に落ち、一時 DB の unlink が最後になるようにする。
fn world(label: &str, spec: &Spec) -> (CleanupGuard, EngineCore) {
    let (storage, _path, guard) = build_storage(label, spec);
    (guard, core_over(storage, spec))
}

/// 実行者から見える観測値。成否・SQLSTATE・文言・応答と、確認点の通過回数（所要時間の決定的な代替）。
#[derive(Debug, PartialEq, Clone)]
struct Observed {
    result: Result<String, (&'static str, String, String, String)>,
    checks: u32,
}

impl Observed {
    fn code(&self) -> Option<&'static str> {
        self.result.as_ref().err().map(|e| e.0)
    }
}

fn summarize(
    r: &Result<SqlOutcome, SqlSurfaceError>,
) -> Result<String, (&'static str, String, String, String)> {
    match r {
        Ok(o) => Ok(format!("{o:?}")),
        Err(e) => Err((
            e.wire_code(),
            format!("{e}"),
            e.client_message(),
            format!("{e:?}"),
        )),
    }
}

/// 発火させず確認点だけを数える中で `f` を実行する。
fn observe(f: impl FnOnce() -> Result<SqlOutcome, SqlSurfaceError>) -> Observed {
    let guard = install_fire_after_checks_counting_immediate(u32::MAX);
    let r = f();
    let checks = checks_seen();
    drop(guard);
    Observed {
        result: summarize(&r),
        checks,
    }
}

fn auto(core: &EngineCore, tenant: &str, sql: &str) -> Observed {
    observe(|| {
        let mut session = ddl_session();
        core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
    })
}

/// 成功を要求して実行する。`CREATE MATERIALIZED VIEW` の後は、commit 後に積まれた他文脈の実体化ジョブを
/// 流しきってから返す（Issue #3944。autocommit の同期範囲は実行者の文脈だけで、他文脈の実体は後続のジョブが書く）。
fn auto_ok(core: &EngineCore, tenant: &str, sql: &str) {
    let mut session = ddl_session();
    core.execute_sql_in_session(&ctx(tenant), &mut session, sql)
        .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    if sql.starts_with("CREATE MATERIALIZED VIEW") {
        drain_materialization_jobs(core);
    }
}

fn tx<'a>(
    core: &'a EngineCore,
    tenant: &str,
    session: &mut SessionState,
    txn: &mut SessionTransaction<'a>,
    sql: &str,
) -> Observed {
    observe(|| core.execute_sql_in_txn(&ctx(tenant), session, txn, sql))
}

/// 確定済み matview への alice の `CREATE UNIQUE INDEX` を明示 Tx で行い、各文の観測値と Tx の状態を返す。
fn index_in_txn(core: &EngineCore) -> (Vec<Observed>, TransactionStatus) {
    let mut session = ddl_session();
    let mut txn = core.new_session_transaction();
    let mut out = vec![tx(core, "alice", &mut session, &mut txn, "BEGIN")];
    out.push(tx(core, "alice", &mut session, &mut txn, INDEX));
    let status = txn.status();
    let end = if status == TransactionStatus::Failed {
        "ROLLBACK"
    } else {
        "COMMIT"
    };
    out.push(tx(core, "alice", &mut session, &mut txn, end));
    (out, status)
}

fn read(core: &EngineCore, tenant: &str) -> Result<Vec<String>, &'static str> {
    let mut session = SessionState::default();
    match core.execute_sql_in_session(&ctx(tenant), &mut session, READ_MV) {
        Ok(SqlOutcome::Query(q)) => Ok(q
            .rows
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| format!("{c:?}"))
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()),
        Ok(other) => panic!("expected Query, got {other:?}"),
        Err(e) => Err(e.wire_code()),
    }
}

// --- AC1 (a): 走査は実行者の文脈だけ ---------------------------------------------------------

/// bob の文脈の重複・量によらず、alice の autocommit の `CREATE UNIQUE INDEX` の観測値は、bob の実体が無い世界と一致する。
#[test]
fn alice_unique_index_matches_the_world_without_bob_entity_in_autocommit() {
    let mut base: Option<Observed> = None;
    for (name, spec) in Spec::all() {
        let (_g, core) = world(&format!("t42x-auto-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let seen = auto(&core, "alice", INDEX);
        assert!(seen.result.is_ok(), "{name}: {seen:?}");
        assert!(seen.checks > 0, "{name}: the scan must pass check points");
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name} differs from the world without bob"),
        }
        // 続けて alice の CONCURRENTLY は、全世界で適格として通る。
        assert!(auto(&core, "alice", CONCURRENTLY).result.is_ok(), "{name}");
    }
}

/// 同じ比較を明示 Tx（確定済み matview への索引作成）でも行う。Tx の状態も一致する。
#[test]
fn alice_unique_index_matches_the_world_without_bob_entity_in_a_transaction() {
    let mut base: Option<(Vec<Observed>, TransactionStatus)> = None;
    for (name, spec) in Spec::all() {
        let (_g, core) = world(&format!("t42x-txn-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let seen = index_in_txn(&core);
        assert_eq!(seen.1, TransactionStatus::InTransaction, "{name}");
        assert!(seen.0.iter().all(|o| o.result.is_ok()), "{name}: {seen:?}");
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name} differs from the world without bob"),
        }
    }
}

// --- AC1 (b): 実行者の文脈の重複は 23505（固定文言） --------------------------------------------

/// alice の文脈に重複があれば、全世界・autocommit と Tx で `23505` になり、文言・確認点の数が一致する。
/// 文言に値・テナント名・件数を含まない。autocommit ではカタログが変わらず、Tx は失敗状態で ROLLBACK に痕跡が無い。
#[test]
fn alice_duplicate_is_23505_with_a_fixed_message_in_every_world() {
    let mut base_auto: Option<Observed> = None;
    let mut base_tx: Option<Observed> = None;
    for (name, spec) in Spec::all() {
        let spec = Spec {
            alice_extra: vec!["a1"],
            ..spec
        };
        // autocommit
        let (_g, core) = world(&format!("t42x-dup-auto-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let seen = auto(&core, "alice", INDEX);
        assert_eq!(seen.code(), Some("23505"), "{name}: {seen:?}");
        let text = format!("{seen:?}");
        for leaked in ["alice", "bob", "carol", "a1", "dup", "b1", "c1"] {
            assert!(!text.contains(leaked), "{name}: leaks {leaked}: {text}");
        }
        match &base_auto {
            None => base_auto = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name}"),
        }
        // カタログ不変: 同名の通常索引をそのまま作れる。
        auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");

        // 明示 Tx
        let (_g2, core) = world(&format!("t42x-dup-tx-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let mut session = ddl_session();
        let mut txn = core.new_session_transaction();
        tx(&core, "alice", &mut session, &mut txn, "BEGIN");
        let seen = tx(&core, "alice", &mut session, &mut txn, INDEX);
        assert_eq!(seen.code(), Some("23505"), "{name}: {seen:?}");
        assert_eq!(txn.status(), TransactionStatus::Failed, "{name}");
        match &base_tx {
            None => base_tx = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name}"),
        }
        tx(&core, "alice", &mut session, &mut txn, "ROLLBACK");
        drop(txn);
        auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");
    }
}

// --- AC1 (c)(e): 適格判定は各自の文脈の有効性だけ ---------------------------------------------

type Summary = Result<String, (&'static str, String, String, String)>;

/// alice の索引の直後、carol の CONCURRENTLY は有効性の記録が無く `55000`（固定文言）。文言・確認点の数は全世界で一致する。
/// carol の plain REFRESH の後は、他テナントの状態・件数によらず carol の CONCURRENTLY が通る（成功経路の確認点は REFRESH 本体の
/// 基表の走査の確認点を含み、設計記録の 4 節で受容したため比べない）。
#[test]
fn bob_and_carol_concurrently_depend_only_on_their_own_validity() {
    let mut base_55000: Option<Observed> = None;
    let mut base_ok: Option<Summary> = None;
    for (name, spec) in Spec::all() {
        let (_g, core) = world(&format!("t42x-conc-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        auto_ok(&core, "alice", INDEX);
        // intentional: docs/design/create-view.md
        let seen = auto(&core, "carol", CONCURRENTLY);
        assert_eq!(seen.code(), Some("55000"), "{name}: {seen:?}");
        match &base_55000 {
            None => base_55000 = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name}"),
        }
        auto_ok(&core, "carol", PLAIN);
        // bob の文脈の実体化と有効性の記録は commit 後のジョブが行う（#3943）。
        drain_materialization_jobs(&core);
        let ok = auto(&core, "carol", CONCURRENTLY);
        assert!(ok.result.is_ok(), "{name}: {ok:?}");
        match &base_ok {
            None => base_ok = Some(ok.result),
            Some(b) => assert_eq!(&ok.result, b, "{name}"),
        }
        // bob の CONCURRENTLY は、bob の文脈が一意のときだけ通る（W0 は bob を注入せず対象外）。
        let bob = auto(&core, "bob", CONCURRENTLY);
        match name {
            "w1" => assert!(bob.result.is_ok(), "{name}: {bob:?}"),
            _ => assert!(bob.result.is_err(), "{name}: {bob:?}"),
        }
    }
}

/// 一意でない実体は、CONCURRENTLY の適格にならない。bob が重複の世界で、他者の plain REFRESH の後も、bob 自身の
/// plain REFRESH が `23505` のあとも、bob の CONCURRENTLY は `55000` のまま。
#[test]
fn non_unique_entity_is_never_read_as_unique() {
    for (name, spec) in [("w2", Spec::w2()), ("w3", Spec::w3())] {
        let (_g, core) = world(&format!("t42x-nonuniq-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        auto_ok(&core, "alice", INDEX);
        let bob_rows = read(&core, "bob").expect("bob entity readable before");
        // intentional: docs/design/create-view.md
        assert_eq!(
            auto(&core, "bob", CONCURRENTLY).code(),
            Some("55000"),
            "{name}"
        );
        assert_eq!(
            read(&core, "bob"),
            Ok(bob_rows.clone()),
            "{name}: old entity must stay"
        );
        // 他者（carol）の plain REFRESH。bob の文脈の失敗は carol へ現れない。
        auto_ok(&core, "carol", PLAIN);
        // 更新待ちの間も、ジョブが失敗（重複）した後も、bob は自分の旧実体を返し続ける（3.6）。
        assert_eq!(
            read(&core, "bob"),
            Ok(bob_rows.clone()),
            "{name}: old entity must stay while pending"
        );
        drain_materialization_jobs(&core);
        assert_eq!(
            read(&core, "bob"),
            Ok(bob_rows),
            "{name}: old entity must stay after the failed job"
        );
        // intentional: docs/design/create-view.md
        assert_eq!(
            auto(&core, "bob", CONCURRENTLY).code(),
            Some("55000"),
            "{name}"
        );
        // bob 自身の plain REFRESH は固定文言の `23505`。
        let own = auto(&core, "bob", PLAIN);
        assert_eq!(own.code(), Some("23505"), "{name}: {own:?}");
        let text = format!("{own:?}");
        for leaked in ["alice", "carol", "dup", "b1", "a1"] {
            assert!(!text.contains(leaked), "{name}: leaks {leaked}: {text}");
        }
        // intentional: docs/design/create-view.md
        assert_eq!(
            auto(&core, "bob", CONCURRENTLY).code(),
            Some("55000"),
            "{name}"
        );
    }
}

/// matview の UNIQUE 索引宣言を `ON CONFLICT` の裁定に読む経路は無い。有効・無効が混在する状態（alice・carol は有効、bob は
/// 一意でなく無効）でも、3 テナントのどの形も書き込み拒否の `42809` で、実体の読み取りは変わらない。将来裁定に読むなら
/// `concurrent_refresh_eligible_in_txn` と同じ規則を通すこと。
#[test]
fn on_conflict_into_a_matview_is_wrong_object_type_for_every_tenant() {
    let (_g, core) = world("t42x-on-conflict", &Spec::w2());
    auto_ok(&core, "alice", MV);
    auto_ok(&core, "alice", INDEX);
    auto_ok(&core, "carol", PLAIN);
    let before: Vec<_> = ["alice", "bob", "carol"]
        .iter()
        .map(|t| read(&core, t))
        .collect();
    let forms = [
        "ON CONFLICT DO NOTHING",
        "ON CONFLICT (body) DO NOTHING",
        "ON CONFLICT (body) DO UPDATE SET body = 'x'",
        "ON CONFLICT ON CONSTRAINT ux_body DO NOTHING",
    ];
    for tenant in ["alice", "bob", "carol"] {
        for (i, form) in forms.iter().enumerate() {
            let sql = format!(
                "INSERT INTO mv (body) VALUES ('z') {form} USING OPERATION_ID 'op-oc-{tenant}-{i}'"
            );
            assert_eq!(auto(&core, tenant, &sql).code(), Some("42809"), "{sql}");
        }
    }
    let after: Vec<_> = ["alice", "bob", "carol"]
        .iter()
        .map(|t| read(&core, t))
        .collect();
    assert_eq!(before, after);
}

// --- AC1 (d): 認証構成から外した文脈の旧実体 -----------------------------------------------------

/// bob を認証構成から外して開き直し、bob の旧実体（重複・多数行）が残っていても、実行者（alice・carol）の成否・応答・
/// 文言・確認点の数は、bob の実体が無い世界と一致する。REFRESH は実行者の文脈だけを入れ替え、外した文脈の旧実体を
/// 消さない（#3943）ので、消す量が実行者の文に乗らない。外した文脈の旧実体は bob 自身の旧行のまま残り、回収は
/// 起動時の掃除（#3950）が担う。
#[test]
fn removed_context_old_entity_is_invisible_to_executors() {
    // 基準: bob の実体が無い世界。
    let (_bg, base_core) = world("t42x-removed-base", &Spec::w0());
    auto_ok(&base_core, "alice", MV);
    let base_index = auto(&base_core, "alice", INDEX);
    let base_conc = auto(&base_core, "carol", CONCURRENTLY);
    auto_ok(&base_core, "carol", PLAIN);
    let base_conc_ok = auto(&base_core, "carol", CONCURRENTLY).result;

    // bob を含めて実体化した後、認証構成から外して開き直す。
    let spec = Spec::w3();
    let (storage, path, _g) = build_storage("t42x-removed", &spec);
    let core = core_over(storage, &spec);
    auto_ok(&core, "alice", MV);
    drop(core);
    let reopened = Spec::w0();
    let storage = Storage::open(&path).expect("reopen storage");
    let core = core_over(storage, &reopened);
    assert_eq!(auto(&core, "alice", INDEX), base_index);
    // intentional: docs/design/create-view.md
    assert_eq!(auto(&core, "carol", CONCURRENTLY), base_conc);
    // carol の plain REFRESH の前（bob の旧実体がディスクに残っている間）: bob の読み取りは bob 自身の旧行だけで、
    // 重複があっても CONCURRENTLY は適格にならない。旧実体を消すのは次の REFRESH。
    // intentional: docs/design/create-view.md
    assert_eq!(auto(&core, "bob", CONCURRENTLY).code(), Some("55000"));
    let old = read(&core, "bob").expect("bob old entity still readable before clear");
    assert!(old.iter().all(|r| r.contains("dup")), "{old:?}");
    auto_ok(&core, "carol", PLAIN);
    assert_eq!(auto(&core, "carol", CONCURRENTLY).result, base_conc_ok);
    // 外した文脈は、重複・多数行の旧実体があっても適格にならない。REFRESH は他文脈の旧実体を消さないので、
    // 旧実体は bob 自身の旧行のまま残る（起動時の掃除を要求しない構成。回収は #3950 で結線済み。他テナントの行を含まない）。
    // intentional: docs/design/create-view.md
    assert_eq!(auto(&core, "bob", CONCURRENTLY).code(), Some("55000"));
    drain_materialization_jobs(&core);
    assert_eq!(read(&core, "bob"), Ok(old));
}

// --- AC2: 中断と上限 ----------------------------------------------------------------------------

/// 確認点の通過回数 `k` で期限を発火させて `f` を実行し、（SQLSTATE か成功・発火した確認点）を返す。
fn with_deadline_at(
    k: u32,
    f: impl FnOnce() -> Result<SqlOutcome, SqlSurfaceError>,
) -> (Option<&'static str>, Option<&'static str>) {
    let guard = install_fire_after_checks_counting_immediate(k);
    let r = f();
    let site = probe_fired_site();
    drop(guard);
    (r.err().map(|e| e.wire_code()), site)
}

/// alice の `CREATE UNIQUE INDEX` を autocommit・明示 Tx で、carol の CONCURRENTLY の `55000` 経路（適格判定）を、
/// 期限の確認点の全位置（0..=総数）で掃引する。`57014` の出方（SQLSTATE と発火した確認点）は bob の文脈の重複・量
/// （`W0` と `W3`）によらず一致し、総数も一致する。`54000`（Tx の持続時間の上限）は時計に依存するため扱わず、
/// 単独バイナリ `sql80_txn_ddl_deadline.rs` の範囲。
#[test]
fn deadline_at_every_check_point_depends_only_on_the_executor_context() {
    type Sweep = Vec<(Option<&'static str>, Option<&'static str>)>;
    let mut base: Option<(Sweep, Sweep, Sweep)> = None;
    for (name, spec) in [("w0", Spec::w0()), ("w3", Spec::w3())] {
        // 較正: 発火させず確認点の総数を数える。
        let (_g, core) = world(&format!("t42x-dl-cal-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let total = auto(&core, "alice", INDEX).checks;
        assert!(total > 0, "{name}");
        // Tx 経路は暗黙の write txn の開始・確定が無く確認点の数が異なり得る（`checks_seen` も Tx 経路では
        // 文の確認点を数えない）ため、期限を位置 k で発火させ、最初に発火しない k を総数として別途較正する。
        let mut ttotal = 0;
        loop {
            let (_gt, core) = world(&format!("t42x-dl-calt-{name}"), &spec);
            auto_ok(&core, "alice", MV);
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            tx(&core, "alice", &mut session, &mut txn, "BEGIN");
            let r = with_deadline_at(ttotal, || {
                core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, INDEX)
            });
            if r.0 != Some("57014") {
                break;
            }
            ttotal += 1;
            assert!(ttotal < 10_000, "{name}: unbounded check points");
        }
        assert!(ttotal > 0, "{name} {ttotal}");

        let mut auto_sweep: Sweep = Vec::new();
        let mut tx_sweep: Sweep = Vec::new();
        for k in 0..=total {
            let (_g, core) = world(&format!("t42x-dl-a-{name}"), &spec);
            auto_ok(&core, "alice", MV);
            let mut session = ddl_session();
            let r = with_deadline_at(k, || {
                core.execute_sql_in_session(&ctx("alice"), &mut session, INDEX)
            });
            if k < total {
                assert_eq!(r.0, Some("57014"), "{name} auto k={k}");
                // 痕跡なし: 同名の通常索引を作れる。
                auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");
            } else {
                assert_eq!(r.0, None, "{name} auto k={k}");
            }
            auto_sweep.push(r);
        }
        for k in 0..=ttotal {
            let (_g, core) = world(&format!("t42x-dl-t-{name}"), &spec);
            auto_ok(&core, "alice", MV);
            let mut session = ddl_session();
            let mut txn = core.new_session_transaction();
            tx(&core, "alice", &mut session, &mut txn, "BEGIN");
            let r = with_deadline_at(k, || {
                core.execute_sql_in_txn(&ctx("alice"), &mut session, &mut txn, INDEX)
            });
            if k < ttotal {
                assert_eq!(r.0, Some("57014"), "{name} tx k={k}");
                assert_eq!(txn.status(), TransactionStatus::Failed, "{name} k={k}");
                tx(&core, "alice", &mut session, &mut txn, "ROLLBACK");
                drop(txn);
                auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");
            } else {
                assert_eq!(r.0, None, "{name} tx k={k}");
            }
            tx_sweep.push(r);
        }

        // carol の CONCURRENTLY（`55000` の適格判定）。失敗は副作用が無く、同じ core で掃引できる。
        let (_g, core) = world(&format!("t42x-dl-c-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        auto_ok(&core, "alice", INDEX);
        let ctotal = auto(&core, "carol", CONCURRENTLY).checks;
        let mut conc_sweep: Sweep = Vec::new();
        for k in 0..=ctotal {
            let mut session = ddl_session();
            let r = with_deadline_at(k, || {
                core.execute_sql_in_session(&ctx("carol"), &mut session, CONCURRENTLY)
            });
            // intentional: docs/design/create-view.md
            let want = if k < ctotal { "57014" } else { "55000" };
            assert_eq!(r.0, Some(want), "{name} conc k={k}");
            conc_sweep.push(r);
        }
        match &base {
            None => base = Some((auto_sweep, tx_sweep, conc_sweep)),
            Some(b) => assert_eq!(&(auto_sweep, tx_sweep, conc_sweep), b, "{name}"),
        }
    }
}

/// クライアント切断（`InterruptScope`）の全位置の掃引。切断の判定回数の総数と、各位置の結果は、bob の文脈の重複・量
/// （`W0` と `W3`）によらず一致し、中断した文は痕跡を残さない。
#[test]
fn client_gone_at_every_poll_depends_only_on_the_executor_context() {
    let mut base: Option<(u32, Vec<Option<&'static str>>)> = None;
    for (name, spec) in [("w0", Spec::w0()), ("w3", Spec::w3())] {
        let run = |n: u32| {
            let (_g, core) = world(&format!("t42x-gone-{name}"), &spec);
            auto_ok(&core, "alice", MV);
            let calls = Rc::new(Cell::new(0u32));
            let seen = Rc::clone(&calls);
            let scope = InterruptScope::install(Box::new(move || {
                seen.set(seen.get() + 1);
                (seen.get() > n).then_some(InterruptReason::ClientGone)
            }));
            let mut session = ddl_session();
            let r = core.execute_sql_in_session(&ctx("alice"), &mut session, INDEX);
            let code = r.err().map(|e| e.wire_code());
            // 発火後は理由が latch されるため、痕跡の確認前に中断の設定を外す。
            drop(scope);
            if code.is_some() {
                auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");
            }
            (calls.get(), code)
        };
        let (polls, first) = run(u32::MAX);
        assert_eq!(first, None, "{name}");
        assert!(polls > 0, "{name}");
        let mut codes = Vec::new();
        for n in 0..=polls {
            let (_, code) = run(n);
            assert_eq!(code, (n < polls).then_some("57014"), "{name} n={n}");
            codes.push(code);
        }
        match &base {
            None => base = Some((polls, codes)),
            Some(b) => assert_eq!(&(polls, codes), b, "{name}"),
        }
    }
}

/// 行数の上限（文脈ごと）を超えるのは bob の文脈だけの世界と、超えない世界で、実行者（alice・carol）の成否・応答は同じ。
/// bob の文脈は未実体化（`55000`）になるだけで、alice の `CREATE UNIQUE INDEX` は上限に影響されない。
/// 実行者自身が上限を超えたときの `54000` は `table42_refresh_materialized_view.rs` の
/// `refresher_row_limit_overflow_is_54000_and_keeps_old_entities` が固定している。索引走査の上限
/// （`MAX_RESULT_ROWS_HARD_CAP`）は実行者のキー範囲だけを数える（10 万行の投入が重いためここでは投入しない）。
#[test]
fn row_limit_of_other_contexts_does_not_reach_the_executor() {
    let mut base: Option<(Observed, Summary, Summary)> = None;
    for (name, bob_rows, bob_readable) in [("over", 5usize, false), ("under", 1usize, true)] {
        let spec = Spec {
            bob: (0..bob_rows).map(|i| format!("b{i}")).collect(),
            limit: Some(3),
            ..Spec::w1()
        };
        let (_g, core) = world(&format!("t42x-limit-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        assert_eq!(read(&core, "bob").is_ok(), bob_readable, "{name}");
        let index = auto(&core, "alice", INDEX);
        assert!(index.result.is_ok(), "{name}: {index:?}");
        // intentional: docs/design/create-view.md
        assert_eq!(
            auto(&core, "carol", CONCURRENTLY).code(),
            Some("55000"),
            "{name}"
        );
        let plain = summarize(&{
            let mut session = ddl_session();
            core.execute_sql_in_session(&ctx("carol"), &mut session, PLAIN)
        });
        let conc = auto(&core, "carol", CONCURRENTLY).result;
        assert!(plain.is_ok() && conc.is_ok(), "{name}");
        match &base {
            None => base = Some((index, plain, conc)),
            Some(b) => assert_eq!(&(index, plain, conc), b, "{name}"),
        }
        // bob の文脈の上限超過は、bob の読み取りにだけ現れる（未実体化）。
        assert_eq!(read(&core, "bob").is_ok(), bob_readable, "{name}");
    }
}

/// 文脈数の上限（`MAX_MATVIEW_CONTEXTS`）は認証構成だけで決まり、テナントのデータに依存しない。確定済み matview への
/// alice の `CREATE UNIQUE INDEX` は注入数に依存せず成功し（走査は実行者のキー範囲だけ）、REFRESH は固定文言の `54000`
/// （テナント名・件数を含まない）になる。`54000` が出るかどうかは認証構成で決まり、他テナントの行・状態は現れない。
#[test]
fn context_count_limit_is_config_only() {
    let spec = Spec::w3();
    let (storage, path, _g) = build_storage("t42x-ctx-limit", &spec);
    let core = core_over(storage, &spec);
    auto_ok(&core, "alice", MV);
    drop(core);
    let storage = Storage::open(&path).expect("reopen storage");
    let mut contexts = vec![ctx("alice")];
    contexts.extend((0..10_001).map(|i| ctx(&format!("tenant-{i}"))));
    let core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider))
        .with_materialization_contexts(contexts);
    assert!(auto(&core, "alice", INDEX).result.is_ok());
    let refresh = auto(&core, "alice", PLAIN);
    assert_eq!(refresh.code(), Some("54000"), "{refresh:?}");
    let text = format!("{refresh:?}");
    for leaked in ["alice", "bob", "carol", "tenant-", "dup"] {
        assert!(!text.contains(leaked), "leaks {leaked}: {text}");
    }
}

/// REFRESH ... WITH DATA は実行者の文脈だけを同期で評価し、他文脈の評価は commit 後のジョブへ移った（#3943）。
/// 同じ基表のデータで、bob を注入した世界と注入しない世界の、実行者（alice）の REFRESH の確認点の通過回数は一致する
/// （以前は注入された他文脈の評価ぶんだけ増えた）。基表の走査が他テナントの行を読み飛ばす分は、注入の有無によらず
/// 同じで、通常の SELECT と同じ既存の性質である。
#[test]
fn refresh_body_does_not_evaluate_other_contexts_in_the_executors_statement() {
    let mut checks = Vec::new();
    for (name, injected) in [
        ("alice-carol", vec!["alice", "carol"]),
        ("bob-alice-carol", vec!["bob", "alice", "carol"]),
    ] {
        let spec = Spec {
            injected,
            bob: (0..40).map(|i| format!("b{i}")).collect(),
            ..Spec::w0()
        };
        let (_g, core) = world(&format!("t42x-residual-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let refresh = auto(&core, "alice", PLAIN);
        assert!(refresh.result.is_ok(), "{name}: {refresh:?}");
        checks.push(refresh.checks);
    }
    assert_eq!(checks[0], checks[1], "{checks:?}");
}

// --- #4003: 拡張クエリ（Parse/Bind/Execute）の入口 ---------------------------------------------

/// DDL 権限と解決テナントを束縛したセッション（wire-server の接続と同じ）。
fn ext_session(tenant: &str) -> SessionState {
    let mut session = ddl_session();
    assert!(session.bind_resolution_tenant(tenant));
    session
}

/// 拡張クエリの呼び出し順（Parse → Bind → Describe → Execute）で `CREATE UNIQUE INDEX` を 1 文実行する。
fn ext_index(core: &EngineCore, tenant: &str) -> Observed {
    observe(|| {
        let mut session = ext_session(tenant);
        let mut txn = core.new_session_transaction();
        let prepared = std::sync::Arc::new(core.parse_sql_prepared_with_declared_in_txn(
            &session,
            &txn,
            INDEX,
            &[],
        )?);
        let refreshed = core.refresh_prepared_in_txn(&session, &txn, &prepared)?;
        let parsed = core.bind_refreshed_in_txn(&session, &txn, &refreshed, &[])?;
        core.describe_parsed_in_txn(&session, &txn, &parsed)?;
        core.execute_prepared_in_txn(&ctx(tenant), &mut session, &mut txn, &refreshed, &parsed)
    })
}

/// 拡張クエリでも、bob の文脈の重複・量によらず alice の観測値は bob の実体が無い世界と一致する。
#[test]
fn alice_unique_index_via_extended_query_matches_the_world_without_bob_entity() {
    let mut base: Option<Observed> = None;
    for (name, spec) in Spec::all() {
        let (_g, core) = world(&format!("t42x-ext-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let seen = ext_index(&core, "alice");
        assert!(seen.result.is_ok(), "{name}: {seen:?}");
        assert!(seen.checks > 0, "{name}: the scan must pass check points");
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name} differs from the world without bob"),
        }
        assert!(auto(&core, "alice", CONCURRENTLY).result.is_ok(), "{name}");
    }
}

/// alice の文脈の重複は、拡張クエリでも全世界で `23505` かつ同一の固定文言・確認点の数になる。
#[test]
fn alice_duplicate_via_extended_query_is_23505_with_a_fixed_message_in_every_world() {
    let mut base: Option<Observed> = None;
    for (name, spec) in Spec::all() {
        let spec = Spec {
            alice_extra: vec!["a1"],
            ..spec
        };
        let (_g, core) = world(&format!("t42x-ext-dup-{name}"), &spec);
        auto_ok(&core, "alice", MV);
        let seen = ext_index(&core, "alice");
        assert_eq!(seen.code(), Some("23505"), "{name}: {seen:?}");
        let text = format!("{seen:?}");
        for leaked in ["alice", "bob", "carol", "a1", "dup", "b1", "c1"] {
            assert!(!text.contains(leaked), "{name}: leaks {leaked}: {text}");
        }
        match &base {
            None => base = Some(seen),
            Some(b) => assert_eq!(&seen, b, "{name}"),
        }
        auto_ok(&core, "alice", "CREATE INDEX ux_body ON mv (body)");
    }
}
