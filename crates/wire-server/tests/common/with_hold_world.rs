//! `WITH HOLD` カーソルの結合テストが共有する 3 テナントの fixture と、受信した全バイトを記録する
//! クライアント（WIRE-27・TASK-347・TASK-348）。取り込み側は `crate::common`・`crate::temp_db` を持つこと。
#![allow(dead_code)]

use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;

use engine::catalog::{ColumnDef, ColumnType, TableSchema};
use engine::core::EngineCore;
use engine::kernel::CpuScalarProvider;
use engine::policy::PolicyContext;
use engine::row_codec::Value;
use engine::sql::transaction::TransactionLimits;
use engine::storage::{
    StandbyHandle, Storage, SyncCommitConfig, SyncCommitCoordinator, SyncCommitStage,
    SyncTimeoutAction, Visibility,
};

use crate::common;
use crate::temp_db;

/// テナント・利用者・パスワード・印。
pub const TENANTS: [(&str, &str, &str, &str); 3] = [
    ("tenant-a", "alice", "correct-horse", "ta"),
    ("tenant-b", "bob", "battery-staple", "tb"),
    ("tenant-c", "carol", "purple-monkey", "tc"),
];

/// 持ち越すカーソルの内側の `SELECT`。
pub const SELECT_DOCS: &str = "SELECT id, lang FROM docs ORDER BY id LIMIT 100";
/// [`SELECT_DOCS`] が tenant-a に返す全行（自テナントの行と、他テナントの `Public` 行）。他テナントの
/// `Private` 行は後方に並ぶため、漏れは末尾まで読んで照合する。
pub const ALICE_VIEW: [&str; 8] = ["1", "2", "3", "4", "102", "104", "202", "204"];

/// 同期確認の上限。ハンドルを手放した後の commit は確認が来ないため、短くても結果は変わらない。
const SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Default)]
pub struct Options {
    pub limits: Option<TransactionLimits>,
    /// 同期レプリケーションを有効にする（変更ログ有効＋調停役。[`World::standby`] を持つ）。
    pub sync_commit: bool,
    /// tenant-a の 1 MB の行を持つ表 `big` の行数。0 でなければ他テナントの `Private` 行も置く。
    pub big_rows: u64,
    /// tenant-a の利用者へ DDL 実行権限を付ける。
    pub ddl: bool,
}

pub struct World {
    pub core: Arc<EngineCore>,
    pub addr: SocketAddr,
    /// 手放すと、以後の commit の確認が取れなくなる。
    pub standby: Option<StandbyHandle>,
    _users: common::UserStoreFile,
    _guard: temp_db::CleanupGuard,
}

pub fn ctx(tenant: &str) -> PolicyContext {
    PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant")
}

fn insert_row(
    storage: &Storage,
    table: &str,
    tenant: &str,
    id: u64,
    visibility: Visibility,
    text: &str,
) {
    let op = format!("seed-{table}-{tenant}-{id}");
    let op_id = engine::recovery::required_op_id::OperationId::parse(&op).expect("valid op id");
    engine::tenant::insert_typed_row(
        storage,
        table,
        &ctx(tenant),
        id,
        visibility,
        &[
            Value::Vector(vec![1.0, 0.0, 0.0]),
            Value::Text(text.to_string()),
        ],
        &op_id,
    )
    .expect("insert row");
}

fn schema(table: &str) -> TableSchema {
    TableSchema::new(
        table,
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(3), false),
            ColumnDef::new("lang", ColumnType::Text, false),
        ],
    )
}

/// 表 `docs` に各テナントの `Public` 2 行（`<印>-public-<id>`）と `Private` 2 行（`<印>-secret-<id>`）を置いて起動する。
pub fn world(label: &str, options: Options) -> World {
    let path = temp_db::unique_db_path(label);
    let guard = temp_db::CleanupGuard(path.clone());
    let mut storage = Storage::open(&path).expect("open storage");
    if options.sync_commit {
        storage.enable_change_log().expect("enable change log");
    }
    storage.create_table(&schema("docs")).expect("create table");
    for (base, (tenant, _, _, mark)) in [0u64, 100, 200].into_iter().zip(TENANTS) {
        for n in 1..=4u64 {
            let id = base + n;
            let (visibility, kind) = if id.is_multiple_of(2) {
                (Visibility::Public, "public")
            } else {
                (Visibility::Private, "secret")
            };
            let text = format!("{mark}-{kind}-{id}");
            insert_row(&storage, "docs", tenant, id, visibility, &text);
        }
    }
    if options.big_rows > 0 {
        storage.create_table(&schema("big")).expect("create table");
        let body = "x".repeat(1_000_000);
        for id in 1..=options.big_rows {
            insert_row(&storage, "big", "tenant-a", id, Visibility::Private, &body);
        }
        // tenant-a の id の間に並ぶので、漏れれば先頭の数行の `FETCH` から現れる。
        for ((tenant, _, _, mark), id) in TENANTS.into_iter().skip(1).zip([1u64, 5]) {
            let text = format!("{mark}-secret-big");
            insert_row(&storage, "big", tenant, id, Visibility::Private, &text);
        }
    }
    let mut core = EngineCore::from_storage(storage, Box::new(CpuScalarProvider));
    if let Some(limits) = options.limits {
        core = core.with_transaction_limits(limits);
    }
    let mut standby = None;
    if options.sync_commit {
        let coordinator = Arc::new(SyncCommitCoordinator::new(SyncCommitConfig {
            standbys: vec!["standby".to_string()],
            stage: SyncCommitStage::On,
            timeout: Some(SYNC_TIMEOUT),
            on_timeout: SyncTimeoutAction::Reject,
        }));
        let handle = coordinator
            .attach_standby("standby", 0)
            .expect("attach")
            .expect("tracked role");
        handle.report_durable(u64::MAX);
        standby = Some(handle);
        core = core.with_sync_commit(coordinator);
    }
    let core = Arc::new(core);
    let records: Vec<(&str, &str, &str)> = TENANTS.iter().map(|t| (t.1, t.0, t.2)).collect();
    let users = common::write_user_store_file(&records);
    let addr = if options.ddl {
        common::spawn_server_with_engine_ddl_users(&users, Arc::clone(&core), &[TENANTS[0].1])
    } else {
        common::spawn_server_with_engine(&users, Arc::clone(&core))
    };
    World {
        core,
        addr,
        standby,
        _users: users,
        _guard: guard,
    }
}

/// 1 メッセージ分の要求への応答。
#[derive(Debug, Default)]
pub struct Reply {
    /// 受信した順の種別。
    pub kinds: Vec<u8>,
    /// `DataRow` の各列（テキスト形式）。
    pub rows: Vec<Vec<String>>,
    /// `ErrorResponse` のフィールド（タグ, 値）。
    pub errors: Vec<Vec<(u8, String)>>,
    /// `ReadyForQuery` の状態バイト。
    pub status: Option<u8>,
}

impl Reply {
    pub fn sqlstate(&self) -> Option<&str> {
        self.field(b'C')
    }

    pub fn field(&self, tag: u8) -> Option<&str> {
        self.errors
            .first()?
            .iter()
            .find(|f| f.0 == tag)
            .map(|f| f.1.as_str())
    }

    pub fn ids(&self) -> Vec<String> {
        self.rows.iter().map(|r| r[0].clone()).collect()
    }
}

fn error_fields(body: &[u8]) -> Vec<(u8, String)> {
    body.split(|b| *b == 0)
        .filter_map(|part| {
            let (tag, value) = part.split_first()?;
            Some((*tag, String::from_utf8_lossy(value).into_owned()))
        })
        .collect()
}

fn data_cells(body: &[u8]) -> Vec<String> {
    let n = u16::from_be_bytes([body[0], body[1]]) as usize;
    let mut pos = 2;
    (0..n)
        .map(|_| {
            let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
            pos += 4;
            let len = usize::try_from(len).expect("non-null cell");
            let cell = String::from_utf8_lossy(&body[pos..pos + len]).into_owned();
            pos += len;
            cell
        })
        .collect()
}

/// 受信した全バイトを記録する接続。読み取りは [`Conn::recv`] の 1 か所だけを通る。
pub struct Conn {
    stream: TcpStream,
    tenant: usize,
    received: Vec<u8>,
}

impl Conn {
    pub fn open(world: &World, tenant: usize) -> Self {
        let (_, user, password, _) = TENANTS[tenant];
        Self {
            stream: common::authenticate_to_ready_for_query(world.addr, user, password),
            tenant,
            received: Vec::new(),
        }
    }

    pub fn recv(&mut self) -> (u8, Vec<u8>) {
        let (kind, body) = common::read_message(&mut self.stream);
        self.received.push(kind);
        self.received.extend_from_slice(&body);
        (kind, body)
    }

    fn take_into(&mut self, reply: &mut Reply) -> u8 {
        let (kind, body) = self.recv();
        reply.kinds.push(kind);
        match kind {
            b'D' => reply.rows.push(data_cells(&body)),
            b'E' => reply.errors.push(error_fields(&body)),
            b'Z' => reply.status = body.first().copied(),
            _ => {}
        }
        kind
    }

    /// `ReadyForQuery` まで読む。
    fn drain(&mut self) -> Reply {
        let mut reply = Reply::default();
        while self.take_into(&mut reply) != b'Z' {}
        reply
    }

    pub fn query(&mut self, sql: &str) -> Reply {
        common::send_simple_query(&mut self.stream, sql);
        self.drain()
    }

    pub fn ok(&mut self, sql: &str) -> Reply {
        let reply = self.query(sql);
        assert!(reply.errors.is_empty(), "{sql}: {:?}", reply.errors);
        reply
    }

    /// エラー 1 件（`code`）だけで、行が 1 件も届かないこと。
    pub fn err(&mut self, sql: &str, code: &str) -> Reply {
        let reply = self.query(sql);
        assert_eq!(reply.sqlstate(), Some(code), "{sql}: {:?}", reply.errors);
        assert_eq!(reply.errors.len(), 1, "{sql}: {:?}", reply.errors);
        assert!(reply.rows.is_empty(), "{sql}: rows with error");
        reply
    }

    /// `FETCH` が `ids` をこの順で返すこと。
    pub fn fetch(&mut self, sql: &str, ids: &[&str]) {
        assert_eq!(self.ok(sql).ids(), ids, "{sql}");
    }

    pub fn send(&mut self, kind: u8, body: &[u8]) {
        common::send_length_prefixed_message(&mut self.stream, kind, body);
    }

    /// Sync を送り `ReadyForQuery` まで読む。
    pub fn sync(&mut self) -> Reply {
        self.send(b'S', b"");
        self.drain()
    }

    pub fn parse(&mut self, name: &str, sql: &str) {
        self.send(b'P', &common::parse_body(name, sql, 0));
        assert_eq!(self.recv().0, b'1', "Parse {sql}");
    }

    pub fn bind(&mut self, portal: &str, statement: &str) {
        self.send(b'B', &common::bind_body(portal, statement));
        assert_eq!(self.recv().0, b'2', "Bind {portal}");
    }

    /// statement と portal を同じ名前で作る。
    pub fn parse_bind(&mut self, name: &str, sql: &str) {
        self.parse(name, sql);
        self.bind(name, name);
    }

    /// Execute の応答を `PortalSuspended`・`CommandComplete`・`ErrorResponse` のいずれかまで読む。
    pub fn execute(&mut self, portal: &str, max_rows: i32) -> Reply {
        self.send(b'E', &common::execute_body(portal, max_rows));
        let mut reply = Reply::default();
        while !matches!(self.take_into(&mut reply), b's' | b'C' | b'E') {}
        reply
    }

    /// `FETCH` の portal を作り、1 行だけ受けて中断させる。
    pub fn suspend(&mut self, name: &str, sql: &str) {
        self.parse_bind(name, sql);
        let reply = self.execute(name, 1);
        assert_eq!(reply.kinds, b"Ds", "{sql}: {:?}", reply.errors);
    }

    /// 他テナントの非 public の印とテナント名が、行にもエラー本文にも現れていないこと。
    pub fn assert_no_foreign_private(&self) {
        assert!(!self.received.is_empty(), "nothing received");
        for (i, (tenant, _, _, mark)) in TENANTS.iter().enumerate() {
            if i == self.tenant {
                continue;
            }
            for needle in [format!("{mark}-secret"), (*tenant).to_string()] {
                assert!(
                    !self.contains(&needle),
                    "tenant {} received {needle:?}",
                    self.tenant
                );
            }
        }
    }

    pub fn contains(&self, needle: &str) -> bool {
        self.received
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    }
}

/// 別テナントが同じ名前 `c` を保持している状態を作る。[`assert_bystander`] で経路の後を確かめる。
pub fn bystander(world: &World) -> Conn {
    let mut other = Conn::open(world, 1);
    other.ok(&format!("DECLARE c CURSOR WITH HOLD FOR {SELECT_DOCS}"));
    other.fetch("FETCH 1 FROM c", &["2"]);
    other
}

/// 他テナントのカーソルが自分の続きの行を返し、tenant-b 自身の非 public の行が読めること（印の実在の対照）。
pub fn assert_bystander(mut other: Conn) {
    other.fetch("FETCH 2 FROM c", &["4", "101"]);
    other.fetch("FETCH ALL FROM c", &["102", "103", "104", "202", "204"]);
    assert!(other.contains("tb-secret-101"), "positive control");
    other.assert_no_foreign_private();
}
