//! 書き込みの占有を取った直後の権限の再判定（SQL-40・RLS-12 のポインタ。Issue #4675。設計記録:
//! `docs/design/privilege-check-paths.md` の「占有の後の再判定」節）。
//!
//! 役割: 文の権限は解析時に判定する。占有を待つ間に `REVOKE` などが確定しても気付けるよう、ゲートが評価した要求を
//! 文の区間（[`WriterRecheckScope`]）に置き、`Storage` が占有を取った直後に [`check_acquired`] が同じ関数で判定し直す。
//! ビューの本文は、そのビューの所有者の権限で判定する（[`super::view_body`]。Issue #4693）。所有者相当の主体の文も対象にする。
//! 関数の `EXECUTE`（`sql/object_privilege.rs`）と、占有の前に見た行ポリシー（`sql/policy_reads.rs`）も同じ時点で確かめる。
//!
//! 契約:
//! - 判定の時点は、占有を取った後の確定状態。占有をすでに持つ Tx の文は判定し直さず、主体が `Bind` のときと違いうる
//!   準備済みの文だけを、実行の入口（`execute_prepared_in_txn_unscrubbed`）が判定する。
//! - 入れ子の文（関数の本体など）が占有を取るときは、外側の文の要求も一緒に判定する。
//! - 区間は必ず [`AfterWriter`] を決める。決めないまま占有を取った文と、区間を張らずに束縛済みのロールで占有を取った
//!   処理は拒否する。読み取りの文も要求を置き、占有を取らなければ何も読まない。
//! - 一時表専用の DB と、文の権限で動かない処理（`WriterUse::Internal`）には効かない。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use redb::ReadableDatabase;

use super::columns::{ColumnSpec, Want};
use super::read::{recheck_expanded_in_txn, ReadRequirement};
use super::view_definitions::{require_unchanged, StatementViews};
use super::write::WriteRequirement;
use super::Principal;
use crate::catalog::namespace::{
    ensure_tenant_key_schema_alive_in_txn, relation_name_part, RelationKey,
};
use crate::catalog::privilege::{
    denied_function_keys_in_txn, schema_privileges_in_txn, PRIV_USAGE,
};
use crate::catalog::role::{role_exists_in_txn, RoleIdMemo};
use crate::catalog::CatalogError;
use crate::core::ParsedSql;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::Token;
use crate::sql::object_privilege::FunctionAclScope;
use crate::sql::policy_reads::PolicyReads;
use crate::sql::schema_privilege::check_schema_privilege_of_role;
use crate::sql::temp_catalog::ExpandedView;
use crate::sql::view_write_dispatch::ViewWriteCommand;
use crate::storage::read_source::ReadSource;
use crate::storage::writer_gate::releases_on_this_thread;
use crate::storage::writer_use::enum_with_all;
use crate::storage::StorageError;

enum_with_all! {
    /// 占有の後に、文の区間として判定し直さない理由。
    NotNeeded {
        /// 主体がロールに束縛されていないか、所有者相当（運用者・初期ロール）で、文が表・ビューを参照しない。
        NoAclSubject,
        /// 文が、権限の要る表・列と、名前を書いた SCHEMA を持たない（`SELECT nextval('s')`・`SET` など）。`SEQUENCE` の
        /// 権限は採番の本体が判定する。
        NoRelation,
        /// 所有者・付与権限・モードごとの権限など、本体が占有の後に自分で判定する（DDL・`GRANT`・`LOCK TABLE` など）。
        JudgedInBody,
        /// 分割実行。チャンクごとに、その書き込みトランザクションの中で判定する。
        JudgedPerChunk,
        /// 分割実行のジョブの記録だけに触れる（`CANCEL PARTITIONED DML`）。
        JobRecord,
        /// 中の文を 1 つずつ判定する（`DO`・Sync 区間と複数文の暗黙 Tx の開始）。
        JudgedPerStatement,
        /// 開いているカーソルの操作。権限は `DECLARE` が判定する。
        OpenCursor,
        /// 占有をすでに持つ Tx の中で判定済み（`COPY` の確定）。
        WriterHeld,
        /// 解析済みの文を受け取る公開の入口。権限は、渡す側の解析・束縛の入口が判定する。
        JudgedByCaller,
        /// 一時表だけに触れる。
        TempOnly,
    }
}

/// 占有を取った直後の判定についての、1 文の決定。
#[derive(Debug)]
#[must_use]
pub(crate) enum AfterWriter {
    Check(RecordedRequirement),
    /// 理由は動作を変えない。書いた人が確かめたことを、読み手と一覧の試験へ伝える。
    #[allow(dead_code)]
    NotNeeded(NotNeeded),
}

impl AfterWriter {
    /// 要求があれば判定し、無ければ `reason` を理由にする。
    pub(crate) fn check_or(requirement: Option<RecordedRequirement>, reason: NotNeeded) -> Self {
        requirement.map_or(Self::NotNeeded(reason), Self::Check)
    }
}

/// 文の入口で実在を確かめる、セッションに束縛されたロール（現在ロールと、`SET ROLE` 中はセッションロールも）。
/// 占有を待つ間に削除されうるため、占有を取った直後に確かめ直す。
#[derive(Debug, Clone)]
pub(crate) struct SwitchedRole {
    tenant: String,
    id: u64,
    name: Option<Arc<str>>,
    /// 現在ロールと異なるセッションロール（切り替えていなければ `None`）。
    session: Option<(u64, Option<Arc<str>>)>,
    /// 走査の結果の覚え（Issue #4731）。占有の後の確認も同じ覚えを引けるよう、値と一緒に持ち運ぶ。
    memo: Option<Arc<RoleIdMemo>>,
}

impl SwitchedRole {
    pub(crate) fn new(tenant: &str, id: u64, name: Option<&str>) -> Self {
        Self {
            tenant: tenant.to_string(),
            id,
            name: name.map(Arc::from),
            session: None,
            memo: None,
        }
    }

    /// 実在確認が `Storage` の覚えを使うようにする。
    pub(crate) fn with_memo(mut self, memo: Arc<RoleIdMemo>) -> Self {
        self.memo = Some(memo);
        self
    }

    /// 切り替え中のセッションで、セッションロールの実在も確かめる。
    pub(crate) fn with_session(mut self, id: u64, name: Option<&str>) -> Self {
        self.session = Some((id, name.map(Arc::from)));
        self
    }

    /// `src` で ID の実在を確かめる。不在は固定文言の `42501`、読み取りの失敗は `XX000`（どちらも拒否）。
    pub(crate) fn check<R: ReadSource>(&self, src: &R) -> Result<(), SqlSurfaceError> {
        self.exists(src, self.id, self.name.as_deref())?;
        match &self.session {
            Some((id, name)) => self.exists(src, *id, name.as_deref()),
            None => Ok(()),
        }
    }

    /// `SET ROLE` で切り替え中で、セッションロールは実在するか（現在ロールだけが消えた状態の判別に使う）。
    pub(crate) fn only_switched_role_is_gone<R: ReadSource>(&self, src: &R) -> bool {
        self.session
            .as_ref()
            .is_some_and(|(id, name)| self.exists(src, *id, name.as_deref()).is_ok())
    }

    fn exists<R: ReadSource>(
        &self,
        src: &R,
        id: u64,
        name: Option<&str>,
    ) -> Result<(), SqlSurfaceError> {
        match role_exists_in_txn(src, &self.tenant, id, name, self.memo.as_deref()) {
            Ok(true) => Ok(()),
            Ok(false) => Err(SqlSurfaceError::InsufficientPrivilege),
            Err(_) => Err(SqlSurfaceError::Internal {
                detail: "could not verify the current role".to_string(),
            }),
        }
    }
}

/// 文の区間を張るときに必ず渡す、占有の後に実在を確かめる束縛ロール（Issue #4354・#4713）。区間の決定とは独立で、判定し
/// 直さない理由を持つ区間でも [`check_acquired`] が確かめる。引数にしているのは、渡し忘れを
/// コンパイルエラーにするため。本番の値は `EngineCore::statement_role` がセッションの主体から作る。
#[derive(Debug, Clone)]
pub(crate) struct StatementRole(Option<Box<SwitchedRole>>);

impl StatementRole {
    /// `EngineCore::statement_role` だけが呼ぶ（一覧の試験が固定する）。
    pub(crate) fn of(switched: Option<SwitchedRole>) -> Self {
        Self(switched.map(Box::new))
    }

    /// 暗黙 Tx の開始だけが渡す。中の文は 1 つずつ入口で確かめ直すので、開始の占有では確かめない
    /// （先頭の `RESET ROLE` で戻る経路を残す）。
    pub(crate) fn per_statement() -> Self {
        Self(None)
    }

    /// ロールに束縛しない試験の区間。
    #[cfg(test)]
    pub(crate) fn unswitched() -> Self {
        Self(None)
    }

    /// ロールに束縛していないので何も読まない値か。
    pub(crate) fn is_unswitched(&self) -> bool {
        self.0.is_none()
    }

    /// `src` で確かめる。
    pub(crate) fn check<R: ReadSource>(&self, src: &R) -> Result<(), SqlSurfaceError> {
        self.0.as_ref().map_or(Ok(()), |role| role.check(src))
    }

    /// [`SwitchedRole::only_switched_role_is_gone`]。束縛していなければ偽。
    pub(crate) fn only_switched_role_is_gone<R: ReadSource>(&self, src: &R) -> bool {
        self.0
            .as_ref()
            .is_some_and(|role| role.only_switched_role_is_gone(src))
    }
}

/// 実行中の区間が持つ束縛ロール。
fn switched_roles() -> Vec<SwitchedRole> {
    FRAMES.with_borrow(|frames| {
        let roles = frames.iter().filter_map(|f| f.role.0.as_deref());
        roles.cloned().collect()
    })
}

/// 分割実行と同じ形でチャンクを commit する処理の区別（Issue #4354）。占有の入口の引数にして、文のチャンクが
/// 現在ロールを渡し忘れるとコンパイルエラーになるようにする。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ChunkRole<'a> {
    /// 利用者の文のチャンク。区間の有無に依らず、渡された現在ロールを確かめる。
    Statement(&'a StatementRole),
    /// 裏の処理のチャンク。文の主体を持たない。
    Internal,
}

/// 占有を取った直後に、チャンクの文の束縛ロールの実在だけを確かめる。権限はチャンクが自分で判定する。
/// 前提とエラーは [`check_acquired`] と同じ。
pub(crate) fn check_chunk_role(
    db: &redb::Database,
    role: ChunkRole<'_>,
) -> Result<(), StorageError> {
    match role {
        ChunkRole::Statement(role) if !role.is_unswitched() => {
            role.check(&db.begin_read()?).map_err(refuse)
        }
        ChunkRole::Statement(_) | ChunkRole::Internal => Ok(()),
    }
}

/// 解析時の権限ゲートが評価した要求。
#[derive(Debug)]
pub(crate) struct RecordedRequirement {
    principal: Principal,
    tenant: String,
    source: Source,
}

/// 要求の持ち方。準備済みの文は、占有を取るときまで組み立てない（占有を取らない読み取りに負荷を足さない）。
#[derive(Debug)]
enum Source {
    Evaluated(Evaluated),
    Prepared {
        demand: PreparedDemand,
        tokens: Arc<Vec<Token>>,
        parsed_relations: Arc<Vec<String>>,
        expanded: Arc<Vec<ExpandedView>>,
    },
}

/// ゲートが評価した 1 文の要求。
#[derive(Debug, Default)]
pub(crate) struct Evaluated {
    pub(crate) wants: Vec<Want>,
    /// 名前解決済みのトークン列（列の指定の解決と、名前を書いた SCHEMA の収集に使う）。
    pub(crate) tokens: Arc<Vec<Token>>,
    /// 解析が実在を確かめた relation の内部キー。
    pub(crate) parsed_relations: Vec<String>,
    /// 解析が展開したビューの定義。実行する本文を判定するために持つ（[`super::view_body`]）。
    pub(crate) expanded: Vec<ExpandedView>,
}

/// 準備済みの文の要求の分類（`read::classify`・`write::classify_write` の結果）。
#[derive(Debug)]
pub(crate) enum PreparedDemand {
    Read(ReadRequirement),
    Write(WriteRequirement),
}

impl RecordedRequirement {
    /// 未束縛の主体と、要求を持たない文は `None`。トークン列を全部持つのは、列をそこから集める要求があるときだけで、
    /// ほかは SCHEMA 配下の名前だけを持つ。SCHEMA の収集は、占有を取るときまで行わない。所有者相当の主体は、ビューの本文の
    /// 判定だけが残るので、トークン列を持たない。
    pub(crate) fn new(
        principal: Principal,
        tenant: &str,
        mut evaluated: Evaluated,
    ) -> Option<Self> {
        principal.current_role_id()?;
        let scans = |w: &Want| matches!(w.cols, ColumnSpec::Scan | ColumnSpec::ScanExcludingWrites);
        if !principal.needs_acl_lookup() {
            evaluated.tokens = Arc::default();
        } else if !evaluated.wants.iter().any(scans) {
            let in_schema = |t: &&Token| matches!(t, Token::Ident(name) if name.starts_with('#'));
            evaluated.tokens = Arc::new(
                (evaluated.tokens.iter())
                    .filter(in_schema)
                    .cloned()
                    .collect(),
            );
        }
        if evaluated.wants.is_empty() && evaluated.tokens.is_empty() {
            return None;
        }
        Some(Self {
            principal,
            tenant: tenant.to_string(),
            source: Source::Evaluated(evaluated),
        })
    }

    /// 表・列の権限の要らない文の、名前を書いた SCHEMA の `USAGE` だけの要求（`SELECT nextval('s.q')` など）。
    pub(crate) fn schemas_only(
        principal: Principal,
        tenant: &str,
        resolved_tokens: Arc<Vec<Token>>,
    ) -> Option<Self> {
        let evaluated = Evaluated {
            tokens: resolved_tokens,
            ..Evaluated::default()
        };
        Self::new(principal, tenant, evaluated)
    }

    /// 準備済みの文の要求。Bind で判定したものと同じで、組み立ては占有を取った後に行う。
    pub(crate) fn prepared(
        principal: Principal,
        tenant: &str,
        demand: PreparedDemand,
        tokens: Arc<Vec<Token>>,
        parsed_relations: Arc<Vec<String>>,
        expanded: Arc<Vec<ExpandedView>>,
    ) -> Option<Self> {
        principal.current_role_id().map(|_| Self {
            principal,
            tenant: tenant.to_string(),
            source: Source::Prepared {
                demand,
                tokens,
                parsed_relations,
                expanded,
            },
        })
    }

    /// 最新の確定状態 `src` で判定し直す。`executed` は、要求を作った後に、実行の段が展開したビューの定義。
    pub(crate) fn check(
        &self,
        src: &redb::ReadTransaction,
        executed: &[ExpandedView],
    ) -> Result<(), SqlSurfaceError> {
        match &self.source {
            Source::Evaluated(e) => self.check_evaluated(src, e, executed),
            Source::Prepared {
                demand,
                tokens,
                parsed_relations,
                expanded,
            } => self.check_evaluated(
                src,
                &demand.assemble(Arc::clone(tokens), parsed_relations, expanded),
                executed,
            ),
        }
    }

    /// 評価済みの要求が、`relation` に `bits` の全部を求めるか。「いずれかの列」の要求（行ロック句）は数えない。
    /// トリガーに置き換わりうる文の要求は、`direct` のコマンドのものだけを数える（置き換わる文の判定は、表の権限を減らす）。
    fn asks_for(&self, relation: &str, bits: u16, direct: Option<ViewWriteCommand>) -> bool {
        let Source::Evaluated(e) = &self.source else {
            return false;
        };
        let asked = (e.wants.iter())
            .filter(|w| w.relation == relation && w.cols != ColumnSpec::Any)
            .filter(|w| w.command.is_none() || w.command == direct)
            .fold(0u16, |all, w| all | w.bits);
        asked & bits == bits
    }

    /// 組み立てた要求（準備済みの文も組み立てる。試験用）。
    #[cfg(test)]
    pub(crate) fn wants(&self) -> Vec<Want> {
        match &self.source {
            Source::Evaluated(e) => e.wants.clone(),
            Source::Prepared {
                demand,
                tokens,
                parsed_relations,
                expanded,
            } => {
                demand
                    .assemble(Arc::clone(tokens), parsed_relations, expanded)
                    .wants
            }
        }
    }

    /// 解析時と同じ順（SCHEMA の `USAGE` → 表・列）で判定し直す。待つ間に SCHEMA ごと消えた関係は、`USAGE` の不足では
    /// なく、関係の判定が返す `42P01` にする。
    fn check_evaluated(
        &self,
        src: &redb::ReadTransaction,
        e: &Evaluated,
        executed: &[ExpandedView],
    ) -> Result<(), SqlSurfaceError> {
        let mut gone = None;
        // 所有者相当の主体は、解析時と同じく `USAGE` を判定しない。
        let schemas = if self.principal.needs_acl_lookup() {
            e.schemas()
        } else {
            BTreeMap::new()
        };
        for (schema_id, key) in schemas {
            let verdict = check_schema_privilege_of_role(
                self.principal.current_role_id(),
                PRIV_USAGE,
                &|role| {
                    schema_privileges_in_txn(src, &self.tenant, schema_id, &[role])
                        .map_err(crate::catalog::table_lookup_error)
                },
            );
            match verdict {
                Err(SqlSurfaceError::InsufficientPrivilege) if self.schema_is_gone(src, key)? => {
                    gone = Some(key);
                }
                other => other?,
            }
        }
        let expanded = [e.expanded.as_slice(), executed].concat();
        recheck_expanded_in_txn(
            &self.principal,
            src,
            &self.tenant,
            &e.wants,
            &e.tokens,
            &e.parsed_relations,
            &expanded,
        )
        .map_err(|error| e.with_relation_key(error))?;
        // `SEQUENCE` など、関係の判定が見ない名前だけが SCHEMA を指していた。
        gone.map_or(Ok(()), |key| Err(SqlSurfaceError::undefined_table(key)))
    }

    /// `key` の SCHEMA が、もう無いか。
    fn schema_is_gone(
        &self,
        src: &redb::ReadTransaction,
        key: &str,
    ) -> Result<bool, SqlSurfaceError> {
        match ensure_tenant_key_schema_alive_in_txn(src, &self.tenant, key) {
            Ok(()) => Ok(false),
            Err(CatalogError::TableNotFound(_)) => Ok(true),
            Err(e) => Err(crate::catalog::table_lookup_error(e)),
        }
    }
}

impl Evaluated {
    /// 文が名前を書いた SCHEMA の ID と、その下の名前の内部キーを、SCHEMA ごとに 1 組返す。関係のほかに、解決済みの
    /// トークン列からも集める（`SEQUENCE`・型は関係の要求に現れない。解決器が `USAGE` を確かめた名前は、内部キーの
    /// `Ident` になっている）。
    fn schemas(&self) -> BTreeMap<u64, &str> {
        let names = self.tokens.iter().filter_map(|t| match t {
            Token::Ident(name) => Some(name),
            _ => None,
        });
        let mut schemas = BTreeMap::new();
        for name in (self.wants.iter().map(|w| &w.relation))
            .chain(&self.parsed_relations)
            .chain(names)
            .filter(|name| name.starts_with('#'))
        {
            if let Ok(RelationKey::InSchema { schema_id, .. }) = RelationKey::parse(name) {
                schemas.entry(schema_id).or_insert(name.as_str());
            }
        }
        schemas
    }

    /// 消えた関係の `42P01` の名前を、名前部から内部キーへ戻す。文の入口の出口が `<schema>.<name>` に直すので、本体の
    /// 判定が返す文言と同じになる。どの関係か 1 つに決まらなければ、名前部のままにする。
    fn with_relation_key(&self, e: SqlSurfaceError) -> SqlSurfaceError {
        let SqlSurfaceError::UndefinedTable { name } = &e else {
            return e;
        };
        let mut same = self
            .parsed_relations
            .iter()
            .filter(|key| relation_name_part(key) == name.as_str());
        match (same.next(), same.next()) {
            (Some(key), None) => SqlSurfaceError::undefined_table(key.as_str()),
            _ => e,
        }
    }
}

/// 再判定が占有を拒否した印。`Backend` の `io::Error` の中身として運び、公開の `StorageError` に variant を足さない。
/// SQL 表層へは [`take_refusal`] か [`WriterRecheckScope::finish`] が本来のエラーに戻して返す。
#[derive(Debug)]
struct WriterRefused;

impl std::fmt::Display for WriterRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "write transaction refused by the privilege recheck")
    }
}

impl std::error::Error for WriterRefused {}

/// 区間の決定。`Undecided` のまま占有を取った文は拒否する。
#[derive(Default, Clone)]
enum Decision {
    #[default]
    Undecided,
    NotNeeded,
    Check(Rc<RecordedRequirement>),
}

struct Frame {
    decision: Decision,
    /// 要求を占有の直後に判定したときの、このスレッドの解放の回数（[`judged_since_acquired`]）。
    judged_at: Option<u64>,
    /// 区間の中で再判定が返した拒否。
    refused: Option<SqlSurfaceError>,
    /// 区間の中で利用者の書き込みが確定したか。
    committed: bool,
    /// 行を書かない文か。読んだ行がどこにも残らないので、行ポリシーを控えない。
    only_reads: bool,
    /// 占有の前に読んだ表の行ポリシー。
    policies: PolicyReads,
    /// 実行の段が、占有の前の状態から展開したビューの定義（[`note_executed_views`]）。
    executed: Vec<ExpandedView>,
    /// 占有の後に実在を確かめる現在ロール。
    role: StatementRole,
    /// 占有の後に照合するビューの定義。未決定は `None` で、占有を拒否する（[`WriterRecheckScope::decide`] が置く）。
    views: Option<StatementViews>,
    /// 控えた `views` の照合が、占有を拒否したか。
    views_refused: bool,
}

thread_local! {
    /// 実行中の文の区間（内側が末尾）。
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

/// 1 文の区間。drop で外側の区間へ戻す。
#[must_use]
pub(crate) struct WriterRecheckScope {
    depth: usize,
    /// スレッドを跨いで drop させない。
    _not_send: PhantomData<*const ()>,
}

impl WriterRecheckScope {
    pub(crate) fn enter(role: StatementRole) -> Self {
        let depth = FRAMES.with_borrow_mut(|f| {
            f.push(Frame {
                decision: Decision::default(),
                judged_at: None,
                refused: None,
                committed: false,
                only_reads: false,
                policies: PolicyReads::default(),
                executed: Vec::new(),
                role,
                views: None,
                views_refused: false,
            });
            f.len()
        });
        Self {
            depth,
            _not_send: PhantomData,
        }
    }

    /// `run` を 1 つの区間で実行し、[`Self::finish`] を通した結果を返す。
    /// - 前提: 文をやり直す呼び出し元は、やり直しごとに呼ぶ（前の回の拒否・確定の印を持ち越さない）
    pub(crate) fn run<T>(
        role: StatementRole,
        run: impl FnOnce(&Self) -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        let scope = Self::enter(role);
        let result = run(&scope);
        scope.finish(result)
    }

    /// 決定が先に分かっている [`Self::run`]。
    pub(crate) fn run_decided<T>(
        role: StatementRole,
        decision: AfterWriter,
        views: StatementViews,
        run: impl FnOnce() -> Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        Self::run(role, |scope| {
            scope.decide(decision, views);
            run()
        })
    }

    /// 占有を取った直後の判定と照合を、この区間に置く。`views` は、展開した本文のまま実行するビューの定義で、
    /// 無いことも値で渡す。
    pub(crate) fn decide(&self, decision: AfterWriter, views: StatementViews) {
        let decision = match decision {
            AfterWriter::Check(r) => Decision::Check(Rc::new(r)),
            AfterWriter::NotNeeded(_) => Decision::NotNeeded,
        };
        self.with_frame(|f| {
            f.decision = decision;
            f.judged_at = None;
            f.views = Some(views);
        });
    }

    /// `parsed` が行を書かない読み取りなら、行ポリシーを控えない区間にする。
    pub(crate) fn note_kind(&self, parsed: &ParsedSql) {
        let only_reads = super::read::classify(parsed).is_plain_read();
        self.with_frame(|f| f.only_reads = only_reads);
    }

    /// 控えたビューの定義の照合が、占有を拒否したか。
    pub(crate) fn views_refused(&self) -> bool {
        self.with_frame(|f| f.views_refused).unwrap_or(false)
    }

    /// 文の結果を確定する。再判定の拒否は本来のエラーに戻す。何も確定していないのに成功を返す文も拒否にし、
    /// 確定した後の後始末だけが拒否された文は成功のままにする。
    pub(crate) fn finish<T>(
        self,
        result: Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        let refused = self
            .with_frame(|f| f.refused.take().filter(|_| result.is_err() || !f.committed))
            .flatten();
        match refused {
            Some(e) => Err(e),
            None => result,
        }
    }

    fn with_frame<R>(&self, f: impl FnOnce(&mut Frame) -> R) -> Option<R> {
        FRAMES.with_borrow_mut(|frames| frames.get_mut(self.depth.saturating_sub(1)).map(f))
    }
}

impl Drop for WriterRecheckScope {
    fn drop(&mut self) {
        FRAMES.with_borrow_mut(|f| {
            let depth = self.depth.saturating_sub(1).min(f.len());
            let closed = f.split_off(depth);
            // 関数の本体など、内側の区間が展開した定義は外側の文の実行に使われるので、外側の占有の後の判定へ引き継ぐ。
            let Some(outer) = f.last_mut() else { return };
            for inner in closed {
                let noted = inner
                    .views
                    .iter()
                    .flat_map(|v| v.expanded().iter().cloned());
                for view in noted.chain(inner.executed.iter().cloned()) {
                    if !outer.executed.contains(&view) {
                        outer.executed.push(view);
                    }
                }
            }
        });
    }
}

/// 占有を取った直後（redb の書き込みトランザクションを開く前）に、実行中の文の要求を判定し直す。`Storage` の、文の
/// 書き込みの入口が、目的が文のときに呼ぶ。保守・裏の処理・分割実行のチャンクの入口は呼ばない（チャンクは自前で判定し直す）。
/// - 前提: 呼び出し元が占有を持っている（`db` の確定状態は、返すまで変わらない）
/// - エラー: 拒否・読み取りの失敗とも占有を返す（fail-closed）
pub(crate) fn check_acquired(db: &redb::Database) -> Result<(), StorageError> {
    if judge_requirements(db)? {
        let now = Some(releases_on_this_thread());
        FRAMES.with_borrow_mut(|f| f.iter_mut().for_each(|x| x.judged_at = now));
    }
    Ok(())
}

/// [`check_acquired`] の判定だけを行う（占有後に判定した印は付けない）。判定する要求が無ければ `false`。
fn judge_requirements(db: &redb::Database) -> Result<bool, StorageError> {
    let Some(requirements) = decided_requirements() else {
        return Err(refuse(SqlSurfaceError::Internal {
            detail: "write privileges were not decided for the statement".to_string(),
        }));
    };
    let policies: Vec<PolicyReads> = FRAMES.with_borrow(|frames| {
        let noted = frames.iter().filter(|f| !f.policies.is_empty());
        noted.map(|f| f.policies.clone()).collect()
    });
    let views: Vec<(usize, Arc<Vec<ExpandedView>>)> = FRAMES.with_borrow(|frames| {
        let noted = frames.iter().enumerate();
        noted
            .flat_map(|(i, f)| {
                // 実行の段が控えた定義（[`note_executed_views`]）も、同じ照合に掛ける。
                let executed = (!f.executed.is_empty()).then(|| Arc::new(f.executed.clone()));
                f.views
                    .as_ref()
                    .and_then(StatementViews::shared_expanded)
                    .into_iter()
                    .chain(executed)
                    .map(move |v| (i, v))
            })
            .collect()
    });
    let switched = switched_roles();
    if requirements.is_empty()
        && !FunctionAclScope::is_active()
        && policies.is_empty()
        && switched.is_empty()
        && views.is_empty()
    {
        return Ok(false);
    }
    // 列の一覧を読むことが、Tx の読み取り集合に入って `40001` を増やさないようにする。
    let _not_a_statement_read = crate::sql::read_set::SuspendGuard::enter();
    let src = db.begin_read()?;
    // 削除されたロールは、権限の要求より先に拒否する。
    for role in switched {
        role.check(&src).map_err(refuse)?;
    }
    for (r, executed) in requirements {
        r.check(&src, &executed).map_err(refuse)?;
    }
    refresh_functions_in_txn(&src).map_err(refuse)?;
    for (i, expanded) in &views {
        if let Err(e) = require_unchanged(&src, expanded) {
            FRAMES.with_borrow_mut(|f| {
                if let Some(frame) = f.get_mut(*i) {
                    frame.views_refused = true;
                }
            });
            return Err(refuse(e));
        }
    }
    policies
        .iter()
        .try_for_each(|noted| noted.recheck_in_txn(&src))
        .map_err(refuse)?;
    Ok(true)
}

/// 占有を取る前に、実行中の文の要求を確定済みの最新で判定する。束縛に失敗した文が、束縛の誤り（列の有無や型で変わる）を
/// 返す前に呼ぶ。判定する内容と順は、占有を取った直後（[`check_acquired`]）と同じ。呼んだ後は、文を失敗で終える。
pub(crate) fn check_before_acquire(db: &redb::Database) -> Result<(), SqlSurfaceError> {
    judge_requirements(db).map(drop).map_err(|e| {
        take_refusal(&e).unwrap_or_else(|| SqlSurfaceError::Internal {
            detail: "could not verify the privileges".to_string(),
        })
    })
}

/// `principal` が `relation` に求める `bits`（表単位）を、いま持っている占有を取った直後に、実行中の文の要求として判定
/// したか。占有を手放していないので、その占有で開いた write txn の始まりの状態で判定し直しても同じ結果になる。ビューへの
/// 書き込み（`sql/view_write_scope.rs`）が、同じ判定を 2 回しないために使う。
/// - 偽なら、呼び出し元が自分で判定する（要求を決めていない文・求める権限が足りない要求・準備済みの文・占有を取り直した後）
pub(super) fn judged_since_acquired(
    principal: &Principal,
    tenant: &str,
    relation: &str,
    bits: u16,
    direct: Option<ViewWriteCommand>,
) -> bool {
    FRAMES.with_borrow(|frames| {
        frames.last().is_some_and(|f| match &f.decision {
            Decision::Check(r) => {
                f.judged_at == Some(releases_on_this_thread())
                    && r.principal == *principal
                    && r.tenant == tenant
                    && r.asks_for(relation, bits, direct)
            }
            Decision::Undecided | Decision::NotNeeded => false,
        })
    })
}

/// 実行中の文が、確定済みのスナップショット `src` から表 `table` の行ポリシーを見たことを控える。占有を取った後の
/// 書き込みトランザクションから読む文と、行を書かない文では何もしない。
pub(crate) fn note_policy_read<R: ReadSource>(
    src: &R,
    tenant: &str,
    table: &str,
) -> Result<(), SqlSurfaceError> {
    let wanted = src.snapshot().is_some()
        && FRAMES.with_borrow(|f| {
            f.last()
                .is_some_and(|f| !f.only_reads && !f.policies.contains(tenant, table))
        });
    if wanted {
        let stamp = PolicyReads::stamp(src, tenant, table)?;
        FRAMES.with_borrow_mut(|f| {
            if let Some(frame) = f.last_mut() {
                frame.policies.insert(tenant, table, stamp);
            }
        });
    }
    Ok(())
}

/// 実行の段が、確定済みのスナップショット `src` を読む文のために展開したビューの定義を控える。占有を取った直後の判定が、
/// 解析が展開した定義と一緒に、所有者の権限で判定する（ビューの本文。[`super::view_body`]）。占有を取った後の書き込み
/// トランザクションから読む文は、同じ状態で判定と実行をするので控えない。
pub(crate) fn note_executed_views<R: ReadSource>(src: &R, views: Vec<ExpandedView>) {
    if src.snapshot().is_none() {
        return;
    }
    FRAMES.with_borrow_mut(|f| {
        if let Some(frame) = f.last_mut() {
            for view in views {
                if !frame.executed.contains(&view) {
                    frame.executed.push(view);
                }
            }
        }
    });
}

/// 内側の区間が控えた定義（単体テスト用）。
#[cfg(test)]
pub(crate) fn executed_views_for_tests() -> Vec<ExpandedView> {
    FRAMES.with_borrow(|f| f.last().map_or_else(Vec::new, |f| f.executed.clone()))
}

/// 実行中の文の関数 `EXECUTE` の拒否の集合を `src` で引き直し、すでに通した関数も判定し直す。分割実行のチャンクも呼ぶ。
pub(super) fn refresh_functions_in_txn<R: ReadSource>(src: &R) -> Result<(), SqlSurfaceError> {
    FunctionAclScope::refresh(|tenant, role| {
        denied_function_keys_in_txn(src, tenant, role).map_err(|_| SqlSurfaceError::Internal {
            detail: "could not evaluate function privileges".to_string(),
        })
    })
}

/// 実行中の区間の要求と、その区間の実行の段が展開したビューの定義（外側から）。決めていない区間があるか、区間が無いのに
/// 束縛済みのロールの文の中なら `None`。
/// デバッグビルドでは、区間の無い入口を試験で見つけるため、ロールに束縛しない文の中でも `None` にする。
fn decided_requirements() -> Option<Vec<(Rc<RecordedRequirement>, Vec<ExpandedView>)>> {
    let in_statement = crate::sql::policy_applicability::current_policy_role().is_some()
        || (cfg!(debug_assertions) && crate::trigger::subject::is_active());
    FRAMES.with_borrow(|frames| {
        if frames.is_empty() && in_statement {
            return None;
        }
        let mut out = Vec::new();
        for f in frames {
            // 照合する定義を決めていない区間も、判定を決めていない区間と同じく拒否する。
            f.views.as_ref()?;
            match &f.decision {
                Decision::Undecided => return None,
                Decision::NotNeeded => {}
                Decision::Check(r) => out.push((Rc::clone(r), f.executed.clone())),
            }
        }
        Some(out)
    })
}

/// 拒否を一番内側の区間へ残し、占有を返すための印を作る。
fn refuse(e: SqlSurfaceError) -> StorageError {
    FRAMES.with_borrow_mut(|f| {
        if let Some(frame) = f.last_mut() {
            frame.refused = Some(e);
        }
    });
    let marker = std::io::Error::new(std::io::ErrorKind::PermissionDenied, WriterRefused);
    StorageError::Backend(redb::Error::Io(marker))
}

/// `error` が再判定の拒否なら、本来のエラーを取り出す。明示 Tx の占有の取得（`sql/transaction.rs`）が、Tx を失敗に
/// する前の写像で使う。
pub(crate) fn take_refusal(error: &StorageError) -> Option<SqlSurfaceError> {
    let StorageError::Backend(redb::Error::Io(io)) = error else {
        return None;
    };
    if !io
        .get_ref()
        .is_some_and(|inner| inner.is::<WriterRefused>())
    {
        return None;
    }
    FRAMES.with_borrow_mut(|f| f.last_mut().and_then(|frame| frame.refused.take()))
}

/// 利用者の書き込みの確定を、実行中の文の区間へ伝える。`recovery::commit_boundary` が確定の後に呼ぶ。
pub(crate) fn note_committed() {
    FRAMES.with_borrow_mut(|f| f.iter_mut().for_each(|x| x.committed = true));
}
