//! 取得モード（`recall`／`precision`）の構文解決コア（TASK-161、SQL-12。
//! ポインタ: docs/spec/05-tasks.md TASK-161・docs/spec/04-behavior/sql-surface.md SQL-12）。
//!
//! クエリ単位の `USING MODE` 句・セッション変数 `SET search_mode`（いずれも [`allowlist`](crate::sql::allowlist)
//! が受理し、生のリテラル文字列を返す）から得られる値と、`query_planner.rs::QueryExpansion::mode_hint` 由来の
//! プランナー推定を [`resolve_mode_with_planner`] が決定的に解決する（優先順位・fail-safe の解決契約は
//! spec〔TASK-164・PLAN-11〕）。解決結果（[`ResolvedMode`]）は
//! [`parser::BoundStatement`](crate::sql::parser::BoundStatement)（`bind_with_session`）が保持する。
//! SQL 表層はプランナー推定の結線を持たない（TASK-77/78 の管轄）ため、そちらは [`resolve_mode`]（2 引数版）を呼ぶ。
//!
//! `precision` の実行契約（確信度判定・空集合 fail-closed 応答）は本モジュールの管轄外（TASK-162・SEARCH-9）。
//! 構文・優先順位の解決までを担い、`recall`／`precision` いずれも対等に解決する（値の書き換えによる
//! fail-open はしない）。
//!
//! [`SessionState`] は wire 接続 1 本につき 1 個、呼び出し元（wire-server の接続ハンドラ。TASK-73・TASK-165）
//! が所有する値型。`EngineCore` 等の複数接続で共有される構造体には置かない（接続間でモードが混線しない
//! 構造を型で担保するため）。

use crate::sql::allowlist::SqlSurfaceError;

/// 取得モード（README「実装方針（要点）」で公開済みの `recall`〔既定・広域〕／
/// `precision`〔ピンポイント〕の 2 値）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Recall,
    Precision,
}

impl SearchMode {
    /// `USING MODE`／`SET search_mode` のリテラル値を解決する（SQL-12）。
    ///
    /// 完全一致のみ受理する（大文字・前後空白・空文字はすべて拒否）。fail-closed
    /// 側に倒す方針（緩和は後から容易だが、逆〔一度緩めた受理範囲を狭める〕は
    /// 互換性破壊になるため）。不一致は [`SqlSurfaceError::InvalidInput`]
    /// （ERR-2: `22000`。構文上は文字列リテラルとして正しく受理されたが値が不正）。
    pub fn parse_literal(literal: &str) -> Result<Self, SqlSurfaceError> {
        match literal {
            "recall" => Ok(SearchMode::Recall),
            "precision" => Ok(SearchMode::Precision),
            other => Err(SqlSurfaceError::invalid_input(format!(
                "unknown search mode: {other}"
            ))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            SearchMode::Recall => "recall",
            SearchMode::Precision => "precision",
        }
    }
}

/// 実効モードの指定元（4 値。優先順位の解決契約は spec のビヘイビア定義〔PLAN-11〕を参照）。
///
/// `#[non_exhaustive]`: variant 追加でクレート外の `match` が壊れないよう（AGENTS.md「公開 API・エラー
/// 契約の互換性（P1）」）拡張点を保護する。クレート外で本 enum を `match` する場合は `_ => ...` 等の
/// ワイルドカードアームが必須。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModeSource {
    QueryClause,
    SessionVariable,
    /// LLM クエリプランナー（`query_planner.rs`。TASK-110・PLAN-1）の展開結果に
    /// 含まれる `mode_hint` を採用した場合の指定元（TASK-164・PLAN-11。採用条件は
    /// [`resolve_mode_with_planner`] のドキュメント参照）。
    PlannerEstimate,
    Default,
}

impl ModeSource {
    /// `EXPLAIN` 等での可視化用の識別子（プログラム出力文字列は英語。
    /// TASK-78・SQL-6 が wire 応答へ載せる際の値として使う想定の安定した公開契約
    /// のため、一度出した値は今後変更しない）。
    pub fn as_str(&self) -> &'static str {
        match self {
            ModeSource::QueryClause => "query_clause",
            ModeSource::SessionVariable => "session_variable",
            ModeSource::PlannerEstimate => "planner_estimate",
            ModeSource::Default => "default",
        }
    }
}

/// 優先順位解決を終えた実効モードと、その指定元。
///
/// フィールドは `pub(crate)` で `#[non_exhaustive]`: クレート外からの直接のフィールド参照・構造体リテラル
/// 構築は不可。構築は [`ResolvedMode::new`]、読み取りは [`ResolvedMode::mode`]／[`ResolvedMode::source`]
/// を使う。将来フィールドを追加しても、既存の構築コードが必須フィールド不足でコンパイル不能にならない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedMode {
    pub(crate) mode: SearchMode,
    pub(crate) source: ModeSource,
}

impl ResolvedMode {
    /// クレート外から解決済みモードを構築する constructor（`resolve_mode` を経ない
    /// テスト・拡張コード向け）。
    pub fn new(mode: SearchMode, source: ModeSource) -> Self {
        Self { mode, source }
    }

    /// 解決された実効モード。
    pub fn mode(&self) -> SearchMode {
        self.mode
    }

    /// 実効モードの指定元。
    pub fn source(&self) -> ModeSource {
        self.source
    }
}

/// クエリ句・セッション変数それぞれの解決済み値から実効モードを決定する
/// （副作用なし・決定的。同一入力には常に同一の結果を返す）。優先順位は
/// **クエリ句 > セッション変数 > 既定（`recall`）**（SQL-12）。
///
/// SQL 表層（`sql/parser.rs::bind_with_session` 等。TASK-77/78 が管轄する
/// `USING PLAN`／`EXPLAIN` 結線までは未実装）はプランナー推定を持たないため、
/// 引き続きこの 2 引数版を呼ぶ（[`resolve_mode_with_planner`] へ `planner: None`
/// を渡す後方互換の薄い委譲。TASK-164・PLAN-11）。
pub fn resolve_mode(query: Option<SearchMode>, session: Option<SearchMode>) -> ResolvedMode {
    resolve_mode_with_planner(query, session, None)
}

/// クエリ句・セッション変数・プランナー推定の 3 系統から実効モードを短絡順序で
/// 決定的に解決する（TASK-164・PLAN-11。解決契約〔優先順位・fail-safe 方針〕は
/// spec のビヘイビア定義〔PLAN-11〕を参照）。`planner`
/// （`query_planner.rs::QueryExpansion::mode_hint` 由来。不正値の丸めは
/// `query_planner::parse_expansion` 側が担う）は既に検証済みの
/// `Option<SearchMode>` を受け取るだけの契約とする。
pub fn resolve_mode_with_planner(
    query: Option<SearchMode>,
    session: Option<SearchMode>,
    planner: Option<SearchMode>,
) -> ResolvedMode {
    if let Some(mode) = query {
        return ResolvedMode {
            mode,
            source: ModeSource::QueryClause,
        };
    }
    if let Some(mode) = session {
        return ResolvedMode {
            mode,
            source: ModeSource::SessionVariable,
        };
    }
    if let Some(mode) = planner {
        return ResolvedMode {
            mode,
            source: ModeSource::PlannerEstimate,
        };
    }
    ResolvedMode {
        mode: SearchMode::Recall,
        source: ModeSource::Default,
    }
}

/// 接続（セッション）単位のモード状態。呼び出し元が 1 接続につき 1 個所有する
/// 値型（モジュールドキュメント参照）。意図的に `Copy` を実装しない
/// （`Copy` だと呼び出し元が値でコピーを保持したまま `set_search_mode` を
/// コピー側へ適用し、`SET` が見かけ上成功しつつ元のセッションへ反映されない
/// 事故を型で防げなくなるため。呼び出し元は `&mut SessionState` を経由して
/// 更新する契約とする）。
#[derive(Debug, Clone, Default)]
pub struct SessionState {
    search_mode: Option<SearchMode>,
    /// DDL（`CREATE TABLE`・`DROP TABLE` 等）実行権限（SQL-23・TASK-202・
    /// TASK-203、Issue #899・#902）。既定 `false`（fail-closed。
    /// `#[derive(Default)]` により未設定接続・NoSQL 表層・既存テストが使う
    /// `SessionState::default()` は構造上すべての DDL を実行できない）。
    ///
    /// [`crate::policy::PolicyContext`] はテナント ID と可視性のみを運び認証主体を
    /// 持たないため、DDL 権限はテナント境界とは別軸の権限として本フィールドが
    /// 担う（テーブル・カタログは全テナント共有であり、DDL 文はテナント
    /// スコープの操作ではない）。付与は認証層（wire-server の handshake）が
    /// 認証成功後に 1 回だけ行う契約——SQL 文経由で自身の権限を昇格する経路は
    /// 構造的に存在しない（[`Self::allow_ddl`] 以外に本フィールドを変更する
    /// 公開手段を持たない）。`sql::privilege_gate` が唯一の判定点（`require_ddl_permission` はそのファサード）。
    ///
    /// 付与の記録であって、今効いているかではない。判定は必ず [`Self::operator_privilege_active`] を通す
    /// （`SET ROLE` の間は外れる。Issue #4676）。直接読んでよいのは、写しを作る所とその関数だけ。
    ddl_allowed: bool,
    /// ブートストラップで作られた初期ロールの「テナントのオブジェクトへの全権限」（SQL-39 (5)、Issue #2238）。
    /// 既定 `false`。認証層（wire-server）が、永続化された初期権限を見て認証成功後に 1 回だけ立てる契約で、
    /// SQL 文経由の経路は持たない。作用するのはオブジェクト権限（ACL）の判定だけで、DDL・テナント境界・
    /// RLS には作用しない。`SET ROLE` で別ロールへ切り替えると効かなくなる（[`Self::owner_equivalent`]）。
    bootstrap_all_privileges: bool,
    /// TASK-79（SQL-9）: `CREATE FUNCTION` で登録した宣言的 UDF のセッション単位
    /// レジストリ。`SessionState` 自体が接続（＝認証済みテナント）単位の値型であるため、
    /// UDF 定義が他接続・他テナントへ漏れる経路は構造上存在しない。永続化しない
    /// （`crate::sql::udf_call` モジュールドキュメント参照）。
    udfs: crate::sql::udf_call::UdfRegistry,
    /// セッションの現在の TimeZone（TABLE-33・Issue #1575）。既定は UTC。接続単位の値型である
    /// ため他接続・他テナントへ影響する経路は構造上存在せず、`sql/transaction.rs` が
    /// ROLLBACK／abort で `SessionState` ごと巻き戻すため PG と同じく取り消しで値が戻る。
    time_zone: crate::datetime::SessionTimeZone,
    /// `SET TIME ZONE DEFAULT|LOCAL` の戻り先（reset 値）。StartupMessage の `TimeZone` が
    /// あればその値、無ければサーバー既定の UTC。
    time_zone_reset: crate::datetime::SessionTimeZone,
    /// セッション単位の一時カタログ（TABLE-44・Issue #1681）。接続単位の値型である
    /// ため他接続・他テナントへ漏れる経路は構造上存在せず、永続化もしない。ROLLBACK／abort
    /// の `SessionState` 巻き戻しに乗って取り消される。スキーマは `Arc` 共有のため
    /// BEGIN／メッセージ単位の `clone` は安い。行データは持たない（行は `temp_rows` の行ストアが持つ）。
    temp_tables: crate::sql::temp_catalog::SessionTempCatalog,
    /// 一時表の行ストア（TABLE-44・Issue #1682）。最初に行領域が要るとき
    /// （[`Self::temp_rows_or_init`]）まで `None`（使わない接続のコストはゼロ）。
    /// `Arc` を持つのは本構造体とその巻き戻し用 clone だけで、全部 drop されるとメモリごと
    /// 消える（切断時の破棄）。詳細は `sql::temp_rows` のモジュールドキュメント。
    temp_rows: Option<std::sync::Arc<crate::sql::temp_rows::TempRowStore>>,
    /// `currval` 用の状態（TABLE-24・Issue #1690）。接続単位の値型であるため他接続・他テナントへ
    /// 漏れる経路は構造上存在しない。`Arc` 共有なので、BEGIN 時のコピーを ROLLBACK／abort で
    /// 戻しても値は消えない（PostgreSQL の `currval` と同じ。`sql/transaction.rs` 参照）。
    sequences: crate::sql::sequence_scope::SharedSessionSequences,
    /// セッションの `search_path`（TABLE-27・Issue #1715）。既定は `"$user", public`。接続単位の値型
    /// であるため他接続へ漏れず、ROLLBACK／abort の `SessionState` 巻き戻しに乗って取り消される
    /// （ADR D5）。変更は検証成功後の [`Self::set_search_path`] だけで行う。
    search_path: std::sync::Arc<crate::sql::search_path::SearchPath>,
    /// `search_path` の変更ごとに進むプロセス全体で単調な世代（0 は未設定の予約値）。準備済み文・
    /// 解析済み文が、path が変わった後の実行で陳腐化していないかの照合に使う
    /// （[`crate::core::SessionRoutedSql`]）。値が等しければ path も等しい。
    search_path_epoch: u64,
    /// `"$user"` の展開に使う、接続した主体の username。認証層（wire-server の handshake）が認証成功後に
    /// 1 回だけ設定する契約で、SQL 文から変える経路は持たない（`allow_ddl` と同じ。ADR D6）。
    session_user: Option<std::sync::Arc<str>>,
    /// 拡張クエリの Parse が `schema.name` の修飾を解決するテナント（TABLE-27・Issue #1717、ADR D6）。
    /// Parse には認証コンテキスト（`PolicyContext`）が渡らないため、接続の認証済みテナントを
    /// 認証成功後に 1 回だけ束縛する（[`Self::bind_resolution_tenant`]）。SQL 文経由で変更する
    /// 手段は無い。未束縛（既定）の Parse はテナント SCHEMA の修飾を `3F000` にする（fail-closed）。
    ///
    /// `Box<str>`: `SessionState` を抱える `sql::transaction::TxnState` の enum 内サイズ差（clippy
    /// `large_enum_variant`）を増やさないため、`String` より小さい表現にする。
    resolution_tenant: Option<Box<str>>,
    /// `current_database()` の値（Issue #4528）。認証層が認証成功後に 1 回だけ束縛する表示専用の値で、
    /// テナントの決定には使わない。`None` は固定値。
    database: Option<Box<str>>,
    /// 汎用の `SET` で変えた設定（Issue #4529）。`None` はすべて既定値。`Box` は `TxnState` の
    /// enum 内サイズ差を抑えるため。
    general: Option<Box<crate::sql::session_settings::GeneralSettings>>,
    /// 起動パラメータの `application_name`（正規化済み。Issue #4529）。`SET` していない間の値で、
    /// `RESET`・`RESET ALL`・`DISCARD ALL` の戻り先。表示専用で、どの判定にも使わない。
    startup_application_name: Option<Box<str>>,
    /// `row_security = off` か（RLS-13。既定は `false` = on）。`#[derive(Default)]` で既定が on に
    /// なるよう、否定形で持つ。利用者ポリシーの適用可否だけに作用し、テナント境界には作用しない
    /// （判定は [`crate::sql::policy_applicability::decide`]）。ROLLBACK／abort の巻き戻しで取り消される。
    row_security_off: bool,
    /// `RESET row_security`／`SET row_security TO DEFAULT` の戻り先が off か（起動パラメータ由来）。
    row_security_reset_off: bool,
    /// セッションの `statement_timeout`（ミリ秒。`0` は無効。Issue #1954・SQL-71 ポインタ）。
    /// `SessionState` に置くため `BEGIN`／`SAVEPOINT` 時の複製と `ROLLBACK`／`ROLLBACK TO` で巻き戻る。
    statement_timeout_ms: u32,
    /// `RESET statement_timeout`／`SET ... TO DEFAULT` の戻り先（起動時 CLI の既定値）。
    statement_timeout_reset_ms: u32,
    /// セッションの `hnsw.ef_search` 上書き値（1..=1000。SQL-73・Issue #2030）。`None` は上書きなしで、
    /// エンジン構築時の `ef_search` を使う。HNSW 探索の候補幅だけに作用し、取得モード
    /// （`USING MODE`／`SET search_mode`）とは独立。`SessionState` に置くため `BEGIN`／`SAVEPOINT` 時の
    /// 複製と `ROLLBACK`／`ROLLBACK TO` で巻き戻る。
    hnsw_ef_search: Option<u16>,
    /// セッションの `hnsw.iterative_scan` 上書き値（SQL-73・Issue #2033）。`None` は既定
    /// （`strict_order`）。HNSW を使える kNN の DISTANCE 先行（SCALAR 事後フィルタ）だけに作用し、
    /// `hnsw_ef_search` と同様に `ROLLBACK` で巻き戻る。
    hnsw_iterative_scan: Option<crate::hnsw::HnswIterativeScan>,
    /// セッションの `hnsw.max_scan_tuples` 上書き値（1..=2,147,483,647。SQL-73・Issue #2033）。
    /// `None` は既定（20,000）。
    hnsw_max_scan_tuples: Option<u32>,
    /// 明示トランザクションブロック内か（`BEGIN` 後に立ち、`COMMIT` で下ろす。`ROLLBACK` は
    /// `BEGIN` 時点の複製の復元で false に戻る）。`SET LOCAL hnsw.*` はこの間だけ効く。
    in_txn_block: bool,
    /// `SET LOCAL hnsw.iterative_scan` の復元値（最初の LOCAL 直前の値。`COMMIT` で戻す）。
    hnsw_iterative_scan_local_restore: Option<Option<crate::hnsw::HnswIterativeScan>>,
    /// `SET LOCAL hnsw.max_scan_tuples` の復元値（同上）。
    hnsw_max_scan_tuples_local_restore: Option<Option<u32>>,
    /// 現在のロール ID（#1971 以降で認証層が認証成功後に 1 回だけ束縛する契約。以後 SQL 文から変えられる
    /// のは認可済みの `SET ROLE`／`RESET ROLE`〔`sql::role_ddl`〕だけで、`session_role_id` に戻る側へも
    /// 到達できる範囲にしか動かない）。`None`（現状の全セッション）は「BYPASSRLS なし・非所有者」として
    /// 扱う（利用者ポリシーを適用する＝狭める側。fail-closed）。
    current_role_id: Option<u64>,
    /// `SET ROLE` で指定した現在ロールの名前。切り替え中の実在確認がキーを 1 件引くための手掛かりで、判定は
    /// 引いた行の ID が `current_role_id` と一致することだけで行う（改名・作り直しの後は一致しない。Issue #4354）。
    current_role_name: Option<std::sync::Arc<str>>,
    /// セッションのロール ID（`SESSION_USER` 相当。認証層の束縛だけで決まり、SQL 文から書き換える経路は
    /// 持たない。`SET ROLE` の認可の起点）。
    session_role_id: Option<u64>,
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY|READ WRITE` で設定した既定アクセスモード
    /// （Issue #1939・#4627）。`None` は未設定（`READ WRITE`）。接続単位の値型で、ROLLBACK／abort の
    /// 巻き戻しで取り消される。文の実行は直接読まず `SessionTransaction::autocommit_access_mode` を通す。
    default_access_mode: Option<crate::sql::transaction::TxnAccessMode>,
    /// 同じく既定の要求分離レベル（記録のみ。実行の保証は変えない）。
    default_isolation_level: Option<crate::sql::transaction::RequestedIsolationLevel>,
    /// 拡張クエリの Execute が `COPY` の開始へ渡す、Bind で検証した宛先の解決結果（Issue #3197）。
    /// 照合直後に [`crate::EngineCore::arm_copy_target`] が置き、`COPY` 開始（`begin_copy_in_txn_armed`）が
    /// 取り出して再解決の代わりに適用する（照合と開始の間に先行 path へ同名の表が作られても宛先が変わらない）。
    /// 実行ごとに必ず取り除かれ、トリガ用の写しへは引き継がない。
    copy_target_pin: Option<Box<CopyTargetPin>>,
    /// アドバイザリロックの所有者。写し（`BEGIN`・`SAVEPOINT` の巻き戻し用など）は同じハンドルを共有する
    /// ため `ROLLBACK` で解放されず、最後の写しの drop で全解放する。
    advisory_locks: std::sync::Arc<crate::advisory_lock::SessionLocks>,
    /// `COPY` の呼び出し側（wire 層）がバイナリ形式で出力できる列型の判定（Issue #4587）。
    /// 採番つきの `COPY TO` が、値を払い出す前に非対応型を拒否するために使う。
    copy_binary_support: Option<CopyBinarySupport>,
}

/// 結果列 1 つをバイナリ形式で出力できるかの判定。
type CopyBinarySupport = fn(&crate::sql::exec::ColumnMeta) -> bool;

/// 検証済みの `COPY` 宛先（Issue #3197）。元 SQL と、その字句列への `search_path` の書き換えの組。
#[derive(Debug, Clone)]
pub(crate) struct CopyTargetPin {
    pub(crate) sql: String,
    pub(crate) rewrites: Vec<(usize, crate::sql::lexer::Token)>,
}

/// `search_path` の世代の採番元。0 は採番されない。
static NEXT_SEARCH_PATH_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl SessionState {
    /// トリガ関数の本体を実行する派生セッションの元になる、発火元セッションの主体の写し（Issue #3184）。
    ///
    /// 発火点（`trigger::fire`）はセッションを持たないため、文の実行入口が `trigger::subject` の区間へこの
    /// 写しを張り、`EngineCore` のトリガ用ホストが読む。ロール・権限・`search_path`・TimeZone・一時カタログ・
    /// `row_security`・解決テナントは発火元のまま引き継ぎ（権限を広げも狭めもしない）、セッションの宣言的
    /// UDF だけは持ち込まない（本体からのルーチン呼び出しは未定義関数の `42883` で失敗する）。全フィールドを明示的に列挙して
    /// いるため、フィールドを足すとここがコンパイルエラーになり、引き継ぎの要否を決める必要がある。
    pub(crate) fn trigger_subject_snapshot(&self) -> SessionState {
        let Self {
            search_mode,
            ddl_allowed,
            bootstrap_all_privileges,
            udfs: _,
            time_zone,
            time_zone_reset,
            temp_tables,
            temp_rows,
            sequences,
            search_path,
            search_path_epoch,
            session_user,
            resolution_tenant,
            database,
            general,
            startup_application_name,
            row_security_off,
            row_security_reset_off,
            statement_timeout_ms,
            statement_timeout_reset_ms,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            in_txn_block,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            current_role_id,
            current_role_name,
            session_role_id,
            default_access_mode,
            default_isolation_level,
            copy_target_pin: _,
            advisory_locks: _,
            copy_binary_support: _,
        } = self;
        SessionState {
            search_mode: *search_mode,
            ddl_allowed: *ddl_allowed,
            bootstrap_all_privileges: *bootstrap_all_privileges,
            udfs: crate::sql::udf_call::UdfRegistry::default(),
            time_zone: time_zone.clone(),
            time_zone_reset: time_zone_reset.clone(),
            temp_tables: temp_tables.clone(),
            temp_rows: temp_rows.clone(),
            sequences: sequences.clone(),
            search_path: search_path.clone(),
            search_path_epoch: *search_path_epoch,
            session_user: session_user.clone(),
            resolution_tenant: resolution_tenant.clone(),
            database: database.clone(),
            general: general.clone(),
            startup_application_name: startup_application_name.clone(),
            row_security_off: *row_security_off,
            row_security_reset_off: *row_security_reset_off,
            statement_timeout_ms: *statement_timeout_ms,
            statement_timeout_reset_ms: *statement_timeout_reset_ms,
            hnsw_ef_search: *hnsw_ef_search,
            hnsw_iterative_scan: *hnsw_iterative_scan,
            hnsw_max_scan_tuples: *hnsw_max_scan_tuples,
            in_txn_block: *in_txn_block,
            hnsw_iterative_scan_local_restore: *hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore: *hnsw_max_scan_tuples_local_restore,
            current_role_id: *current_role_id,
            current_role_name: current_role_name.clone(),
            session_role_id: *session_role_id,
            default_access_mode: *default_access_mode,
            default_isolation_level: *default_isolation_level,
            copy_target_pin: None,
            advisory_locks: std::sync::Arc::default(),
            copy_binary_support: None,
        }
    }

    /// `SET`／`RESET` で変わる設定だけを `base` の値へ戻す（失敗した区間の巻き戻し。`base` は同じセッションの
    /// 過去の写しに限る）。自動コミット済みの関数・一時表・シーケンス、認証時の束縛、reset 値は変えない。
    /// `search_path` は世代と組で戻す。全フィールドを分解するため、追加時は扱いを決める必要がある。
    pub fn restore_settings_from(&mut self, base: &SessionState) {
        let SessionState {
            search_mode,
            ddl_allowed: _,
            bootstrap_all_privileges: _,
            udfs: _,
            time_zone,
            time_zone_reset: _,
            temp_tables: _,
            temp_rows: _,
            sequences: _,
            search_path,
            search_path_epoch,
            session_user: _,
            resolution_tenant: _,
            database: _,
            general,
            startup_application_name: _,
            row_security_off,
            row_security_reset_off: _,
            statement_timeout_ms,
            statement_timeout_reset_ms: _,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            in_txn_block: _,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            current_role_id,
            current_role_name,
            session_role_id: _,
            default_access_mode,
            default_isolation_level,
            copy_target_pin: _,
            advisory_locks: _,
            copy_binary_support: _,
        } = base;
        self.search_mode = *search_mode;
        self.time_zone = time_zone.clone();
        self.search_path = search_path.clone();
        self.search_path_epoch = *search_path_epoch;
        self.general = general.clone();
        self.row_security_off = *row_security_off;
        self.statement_timeout_ms = *statement_timeout_ms;
        self.hnsw_ef_search = *hnsw_ef_search;
        self.hnsw_iterative_scan = *hnsw_iterative_scan;
        self.hnsw_max_scan_tuples = *hnsw_max_scan_tuples;
        self.hnsw_iterative_scan_local_restore = *hnsw_iterative_scan_local_restore;
        self.hnsw_max_scan_tuples_local_restore = *hnsw_max_scan_tuples_local_restore;
        self.current_role_id = *current_role_id;
        self.current_role_name = current_role_name.clone();
        self.default_access_mode = *default_access_mode;
        self.default_isolation_level = *default_isolation_level;
    }

    /// `RESET ALL` の実体: `SET` できる設定を起動時の値・既定へ戻す（範囲は `docs/design/discard-all.md`）。
    ///
    /// 現在ロール（PG17 と同じく戻さない）・一時表・UDF・採番・認証時の束縛・reset 値・Tx のアクセスモードは
    /// 変えない。失敗しうる `search_path` の世代の採番を最初に行い、失敗時は何も変えない。全フィールドを
    /// 分解しているため、フィールドを足すとここがコンパイルエラーになり戻す要否を決める必要がある。
    pub(crate) fn reset_all_settings(&mut self) -> Result<(), SqlSurfaceError> {
        self.reset_search_path()?;
        let Self {
            search_mode,
            ddl_allowed: _,
            bootstrap_all_privileges: _,
            udfs: _,
            time_zone,
            time_zone_reset,
            temp_tables: _,
            temp_rows: _,
            sequences: _,
            search_path: _,
            search_path_epoch: _,
            session_user: _,
            resolution_tenant: _,
            database: _,
            general,
            startup_application_name: _,
            row_security_off,
            row_security_reset_off,
            statement_timeout_ms,
            statement_timeout_reset_ms,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            in_txn_block: _,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            current_role_id: _,
            current_role_name: _,
            session_role_id: _,
            default_access_mode,
            default_isolation_level,
            copy_target_pin: _,
            advisory_locks: _,
            copy_binary_support: _,
        } = self;
        *search_mode = None;
        *general = None;
        *time_zone = time_zone_reset.clone();
        *row_security_off = *row_security_reset_off;
        *statement_timeout_ms = *statement_timeout_reset_ms;
        *hnsw_ef_search = None;
        *hnsw_iterative_scan = None;
        *hnsw_max_scan_tuples = None;
        // `SET LOCAL` の復元値も捨てる（`COMMIT` 後も起動時の値のまま）。
        *hnsw_iterative_scan_local_restore = None;
        *hnsw_max_scan_tuples_local_restore = None;
        *default_access_mode = None;
        *default_isolation_level = None;
        Ok(())
    }

    /// `DISCARD ALL` 後のセッションを返す（範囲は `docs/design/discard-all.md`）。`self` は変えない。
    ///
    /// 認証時に束縛した値と各 reset 値は残し、他を初期値へ戻す。一時カタログと `search_path` は世代を進める
    /// （巻き戻すと準備済み文の陳腐化の検出が通らない）。失敗しうる手順は戻る前に済ませる。全フィールドを分解
    /// しているため、フィールドを足すとここがコンパイルエラーになり初期化の要否を決める必要がある。
    pub(crate) fn discard_all_reset(&self) -> Result<SessionState, SqlSurfaceError> {
        let Self {
            search_mode,
            ddl_allowed,
            bootstrap_all_privileges,
            udfs,
            time_zone,
            time_zone_reset,
            temp_tables,
            temp_rows,
            sequences: _,
            search_path,
            search_path_epoch,
            session_user,
            resolution_tenant,
            database,
            general,
            startup_application_name,
            row_security_off,
            row_security_reset_off,
            statement_timeout_ms,
            statement_timeout_reset_ms,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            in_txn_block,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            current_role_id: _,
            current_role_name: _,
            session_role_id,
            default_access_mode,
            default_isolation_level,
            copy_target_pin: _,
            advisory_locks,
            copy_binary_support: _,
        } = self;
        let mut udfs = udfs.clone();
        udfs.discard_session_defined();
        let mut next = SessionState {
            search_mode: *search_mode,
            ddl_allowed: *ddl_allowed,
            bootstrap_all_privileges: *bootstrap_all_privileges,
            udfs,
            time_zone: time_zone.clone(),
            time_zone_reset: time_zone_reset.clone(),
            temp_tables: temp_tables.clone(),
            // 旧ストアは手放して DB と枯渇状態を解放する（次の利用で作り直す）。
            temp_rows: None,
            sequences: std::sync::Arc::default(),
            search_path: search_path.clone(),
            search_path_epoch: *search_path_epoch,
            session_user: session_user.clone(),
            resolution_tenant: resolution_tenant.clone(),
            database: database.clone(),
            general: general.clone(),
            startup_application_name: startup_application_name.clone(),
            row_security_off: *row_security_off,
            row_security_reset_off: *row_security_reset_off,
            statement_timeout_ms: *statement_timeout_ms,
            statement_timeout_reset_ms: *statement_timeout_reset_ms,
            hnsw_ef_search: *hnsw_ef_search,
            hnsw_iterative_scan: *hnsw_iterative_scan,
            hnsw_max_scan_tuples: *hnsw_max_scan_tuples,
            in_txn_block: *in_txn_block,
            hnsw_iterative_scan_local_restore: *hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore: *hnsw_max_scan_tuples_local_restore,
            current_role_id: *session_role_id,
            current_role_name: None,
            session_role_id: *session_role_id,
            default_access_mode: *default_access_mode,
            default_isolation_level: *default_isolation_level,
            copy_target_pin: None,
            // 解放は差し替えが確定してから呼び出し元が行う。
            advisory_locks: std::sync::Arc::clone(advisory_locks),
            copy_binary_support: None,
        };
        next.reset_all_settings()?;
        if let Some(store) = temp_rows {
            let names: Vec<String> = temp_tables.names().map(str::to_string).collect();
            store.drop_tables(&names)?;
        }
        next.temp_tables.clear_all();
        Ok(next)
    }

    /// 汎用の `SET`・`RESET`・`set_config` の適用（`None` は既定値）。失敗時は何も変えない。
    pub(crate) fn apply_general_setting(
        &mut self,
        key: crate::sql::session_settings::SettingKey,
        value: Option<&str>,
    ) -> Result<(), SqlSurfaceError> {
        let mut next = self.general_settings();
        next.apply(key, value)?;
        self.general = (next != Default::default()).then(|| Box::new(next));
        Ok(())
    }

    /// 汎用の設定の現在値。
    pub(crate) fn general_settings(&self) -> crate::sql::session_settings::GeneralSettings {
        self.general.as_deref().cloned().unwrap_or_default()
    }

    /// 起動パラメータの `application_name` を束縛する。認証層が認証成功後に 1 回だけ呼ぶ契約。
    ///
    /// 値は未検証の入力で、`SET application_name` と同じ正規化（切り詰め・`\xNN`）を通す。拒否はしない。
    pub fn apply_startup_application_name(&mut self, value: &str) {
        self.startup_application_name =
            Some(crate::sql::session_settings::clean_application_name(value).into_boxed_str());
    }

    /// `application_name` の現在値（`SET` の値、無ければ起動パラメータの値、どちらも無ければ空）。
    pub(crate) fn application_name(&self) -> &str {
        self.general
            .as_deref()
            .and_then(|g| g.application_name())
            .or(self.startup_application_name.as_deref())
            .unwrap_or("")
    }

    /// `client_min_messages` の現在値（通知の区間を張る側が使う）。
    pub fn client_min_messages(&self) -> crate::notice::MinMessages {
        self.general
            .as_deref()
            .map(|g| g.client_min_messages)
            .unwrap_or_default()
    }

    /// バイナリ形式の `COPY TO` で出力できる列の判定を置く（Issue #4587）。結果を符号化する側が
    /// `COPY` の開始前に呼ぶ。
    pub fn set_copy_binary_support(&mut self, supports: CopyBinarySupport) {
        self.copy_binary_support = Some(supports);
    }

    /// バイナリ形式で全列を出力できるかを検査する。判定が置かれていなければ拒否する（fail-closed）。
    pub(crate) fn check_copy_binary_columns(
        &self,
        columns: &[crate::sql::exec::ColumnMeta],
    ) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        match self.copy_binary_support {
            Some(supports) if columns.iter().all(supports) => Ok(()),
            _ => Err(
                crate::sql::allowlist::SqlSurfaceError::feature_not_supported(
                    "COPY BINARY does not support the column type",
                ),
            ),
        }
    }

    /// 検証済みの `COPY` 宛先を次の `COPY` 開始のために置く（Issue #3197。engine 内部用）。
    pub(crate) fn arm_copy_target_pin(&mut self, pin: CopyTargetPin) {
        self.copy_target_pin = Some(Box::new(pin));
    }

    /// 置かれた宛先を取り出す。元 SQL が一致するものだけ返し、いずれにせよ空にする。
    pub(crate) fn take_copy_target_pin(&mut self, sql: &str) -> Option<Box<CopyTargetPin>> {
        self.copy_target_pin.take().filter(|p| p.sql == sql)
    }

    /// 置かれた `COPY` 宛先を破棄する（実行が `COPY` 開始まで進まなかった場合に呼び出し元が残さない）。
    pub fn clear_copy_target_pin(&mut self) {
        self.copy_target_pin = None;
    }

    /// `SET SESSION CHARACTERISTICS` が設定した既定アクセスモード（未設定は `None`。Issue #1939）。
    pub fn default_access_mode(&self) -> Option<crate::sql::transaction::TxnAccessMode> {
        self.default_access_mode
    }

    /// `SET SESSION CHARACTERISTICS` が設定した既定の要求分離レベル（未設定は `None`）。
    pub fn default_isolation_level(
        &self,
    ) -> Option<crate::sql::transaction::RequestedIsolationLevel> {
        self.default_isolation_level
    }

    /// `SET SESSION CHARACTERISTICS AS TRANSACTION ...` の適用。`Some` の項目だけを上書きする
    /// （指定しなかった項目の既定は変えない）。`core.rs` の実行分岐が検証成功後にだけ呼ぶ。
    pub(crate) fn apply_transaction_defaults(
        &mut self,
        access_mode: Option<crate::sql::transaction::TxnAccessMode>,
        isolation_level: Option<crate::sql::transaction::RequestedIsolationLevel>,
    ) {
        if access_mode.is_some() {
            self.default_access_mode = access_mode;
        }
        if isolation_level.is_some() {
            self.default_isolation_level = isolation_level;
        }
    }

    /// セッションの現在の `search_path`（TABLE-27・Issue #1715）。
    pub fn search_path(&self) -> &crate::sql::search_path::SearchPath {
        self.search_path.as_ref()
    }

    /// 検証済みの `search_path` を現在値にして世代を進める。呼び出し元（`core.rs` の `SetSearchPath`
    /// 実行腕）が検証成功後にのみ呼ぶ（失敗した `SET` はセッションを変えない）。世代の採番が尽きた
    /// 場合は `Internal`（fail-closed。到達しない想定）。
    pub(crate) fn set_search_path(
        &mut self,
        path: crate::sql::search_path::SearchPath,
    ) -> Result<(), SqlSurfaceError> {
        let epoch = NEXT_SEARCH_PATH_EPOCH
            .try_update(
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
                |v| v.checked_add(1),
            )
            .map_err(|_| SqlSurfaceError::Internal {
                detail: "search_path epoch space exhausted".to_string(),
            })?;
        self.search_path = std::sync::Arc::new(path);
        self.search_path_epoch = epoch;
        Ok(())
    }

    /// `RESET search_path`／`SET search_path TO DEFAULT` の実体。既定値へ戻す。
    pub(crate) fn reset_search_path(&mut self) -> Result<(), SqlSurfaceError> {
        self.set_search_path(crate::sql::search_path::SearchPath::default())
    }

    /// `search_path` の現在の世代（変更ごとに進む。未変更は 0）。
    pub(crate) fn search_path_epoch(&self) -> u64 {
        self.search_path_epoch
    }

    /// 実効 `search_path` に `public` が含まれないか。真のセッションだけが未修飾名の参照ゲート・
    /// 作成先判定・準備済み文の再検証の対象になる（既定の path は常に偽で、追加コストを払わない）。
    pub fn search_path_hides_public(&self) -> bool {
        self.search_path.hides_public(self.session_user.as_deref())
    }

    /// 実効 `search_path` の展開後の要素に、`public`・組み込み SCHEMA・`pg_temp` 以外の名前（自テナントの
    /// SCHEMA かもしれない名前）があるか。偽なら未修飾名の解決（`sql::search_path::resolve_path_refs`）は
    /// カタログを引かない（Rust API の既定セッション〔username 無し〕がこれに当たる。Issue #3195）。
    pub(crate) fn search_path_may_hold_tenant_schema(&self) -> bool {
        self.search_path
            .may_contain_tenant_schema(self.session_user.as_deref())
    }

    /// `"$user"` の展開に使う username（未設定なら `None`）。
    pub(crate) fn session_user(&self) -> Option<&str> {
        self.session_user.as_deref()
    }

    /// 接続した主体の username を設定する。wire-server の handshake が認証成功後に 1 回だけ呼ぶ契約
    /// （SQL 文経由の経路は持たない。`allow_ddl` と同じ。TABLE-27・Issue #1715・ADR D6）。
    pub fn set_session_user(&mut self, username: &str) {
        self.session_user = Some(std::sync::Arc::from(username));
    }

    /// 接続が要求したデータベース名を束縛する。認証層が認証成功後に 1 回だけ呼ぶ契約。
    ///
    /// 指定が無い・識別子の規則（TABLE-6）に合わない値は固定値に倒し、エラーにしない。
    pub fn bind_database_name(&mut self, requested: Option<&str>) {
        self.database = requested
            .filter(|name| crate::catalog::validate_identifier(name).is_ok())
            .map(Box::from);
    }

    /// `current_database()` の値（Issue #4528。`pg_database.datname` もこれを読む）。
    pub fn current_database(&self) -> &str {
        self.database
            .as_deref()
            .unwrap_or(crate::sql::session_settings::DEFAULT_DATABASE_NAME)
    }

    /// セッションの現在の TimeZone。
    pub fn time_zone(&self) -> &crate::datetime::SessionTimeZone {
        &self.time_zone
    }

    /// 検証済みの TimeZone を現在値にする。呼び出し元（`core.rs` の `SetTimeZone` 実行腕）が
    /// `SessionTimeZone::parse_setting` 成功後にのみ呼ぶ（失敗した `SET` はセッションを変えない）。
    pub fn set_time_zone(&mut self, tz: crate::datetime::SessionTimeZone) {
        self.time_zone = tz;
    }

    /// `SET TIME ZONE DEFAULT|LOCAL` の実体。現在値を reset 値へ戻す。
    pub fn reset_time_zone(&mut self) {
        self.time_zone = self.time_zone_reset.clone();
    }

    /// StartupMessage の `TimeZone` を現在値と reset 値の両方へ設定する。wire-server の
    /// handshake が認証成功後に 1 回だけ呼ぶ契約（SQL 文経由の経路は持たない）。
    pub fn apply_startup_time_zone(&mut self, tz: crate::datetime::SessionTimeZone) {
        self.time_zone_reset = tz.clone();
        self.time_zone = tz;
    }

    /// セッションの `row_security`（既定 on = `true`。RLS-13）。
    pub fn row_security(&self) -> bool {
        !self.row_security_off
    }

    /// 検証済みの `row_security` を現在値にする（`core.rs` の `SetRowSecurity` 実行腕が値の検証後にのみ呼ぶ）。
    pub(crate) fn set_row_security(&mut self, on: bool) {
        self.row_security_off = !on;
    }

    /// `RESET row_security`／`SET row_security TO DEFAULT` の実体。現在値を reset 値へ戻す。
    pub(crate) fn reset_row_security(&mut self) {
        self.row_security_off = self.row_security_reset_off;
    }

    /// StartupMessage の `row_security` を現在値と reset 値の両方へ設定する。wire-server の handshake が
    /// 認証成功後に 1 回だけ呼ぶ契約（SQL 文経由の経路は持たない）。
    pub fn apply_startup_row_security(&mut self, on: bool) {
        self.row_security_off = !on;
        self.row_security_reset_off = !on;
    }

    /// セッションの `statement_timeout`（`0` は無効。wire-server が文ごとに期限を張るときに読む）。
    pub fn statement_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.statement_timeout_ms))
    }

    /// 検証済みの `statement_timeout` を現在値にする（`core.rs` の `SetStatementTimeout` 実行腕のみ）。
    pub(crate) fn set_statement_timeout_ms(&mut self, ms: u32) {
        self.statement_timeout_ms = ms;
    }

    /// `RESET statement_timeout`／`SET statement_timeout TO DEFAULT` の実体。現在値を reset 値へ戻す。
    pub(crate) fn reset_statement_timeout(&mut self) {
        self.statement_timeout_ms = self.statement_timeout_reset_ms;
    }

    /// セッションの `hnsw.ef_search` 上書き値（`None` は上書きなし。`core.rs` が HNSW 探索へ渡す）。
    pub fn hnsw_ef_search(&self) -> Option<usize> {
        self.hnsw_ef_search.map(usize::from)
    }

    /// 検証済みの `hnsw.ef_search` を現在値にする（`core.rs` の `SetHnswEfSearch` 実行腕のみ）。
    pub(crate) fn set_hnsw_ef_search(&mut self, v: u16) {
        self.hnsw_ef_search = Some(v);
    }

    /// `RESET hnsw.ef_search`／`SET hnsw.ef_search TO DEFAULT` の実体。上書きを外す。
    pub(crate) fn reset_hnsw_ef_search(&mut self) {
        self.hnsw_ef_search = None;
    }

    /// セッションの `hnsw.iterative_scan` 上書き値（`None` は上書きなし＝`strict_order`）。
    pub fn hnsw_iterative_scan(&self) -> Option<crate::hnsw::HnswIterativeScan> {
        self.hnsw_iterative_scan
    }

    /// セッションの `hnsw.max_scan_tuples` 上書き値（`None` は上書きなし＝20,000）。
    pub fn hnsw_max_scan_tuples(&self) -> Option<usize> {
        self.hnsw_max_scan_tuples
            .and_then(|v| usize::try_from(v).ok())
    }

    /// 検証済みの `hnsw.iterative_scan` を現在値にする（`core.rs` の `SetHnswScan` 実行腕のみ）。
    pub(crate) fn set_hnsw_iterative_scan(&mut self, v: crate::hnsw::HnswIterativeScan) {
        self.hnsw_iterative_scan = Some(v);
        self.hnsw_iterative_scan_local_restore = None;
    }

    /// 検証済みの `hnsw.max_scan_tuples` を現在値にする（`core.rs` の `SetHnswScan` 実行腕のみ）。
    pub(crate) fn set_hnsw_max_scan_tuples(&mut self, v: u32) {
        self.hnsw_max_scan_tuples = Some(v);
        self.hnsw_max_scan_tuples_local_restore = None;
    }

    /// `RESET hnsw.iterative_scan`／`SET ... TO DEFAULT` の実体。上書きを外す。
    pub(crate) fn reset_hnsw_iterative_scan(&mut self) {
        self.hnsw_iterative_scan = None;
        // セッション値の SET は先行する LOCAL を上書きして COMMIT 後も残る（PostgreSQL 同様）。
        self.hnsw_iterative_scan_local_restore = None;
    }

    /// `RESET hnsw.max_scan_tuples`／`SET ... TO DEFAULT` の実体。上書きを外す。
    pub(crate) fn reset_hnsw_max_scan_tuples(&mut self) {
        self.hnsw_max_scan_tuples = None;
        self.hnsw_max_scan_tuples_local_restore = None;
    }

    /// 明示 `BEGIN` の成功後に呼ぶ（`core.rs` の Begin 腕のみ）。`SET LOCAL` を有効にする。
    pub(crate) fn enter_txn_block(&mut self) {
        self.in_txn_block = true;
    }

    /// `COMMIT` 成功時に呼ぶ（`transaction.rs` の `commit_active` のみ）。`SET LOCAL` した
    /// `hnsw.*` を LOCAL 直前の値へ戻し、トランザクションブロックを抜ける。`ROLLBACK` は
    /// `BEGIN` 時点の複製の復元で同じ状態になるため、この関数を通らない。
    pub(crate) fn leave_txn_block_on_commit(&mut self) {
        if let Some(prev) = self.hnsw_iterative_scan_local_restore.take() {
            self.hnsw_iterative_scan = prev;
        }
        if let Some(prev) = self.hnsw_max_scan_tuples_local_restore.take() {
            self.hnsw_max_scan_tuples = prev;
        }
        self.in_txn_block = false;
    }

    /// `SET LOCAL hnsw.iterative_scan`（`None` は `DEFAULT`）。明示トランザクション外では
    /// 何もしない（PostgreSQL と同じく単独文の LOCAL は効果を持たない）。
    pub(crate) fn set_hnsw_iterative_scan_local(
        &mut self,
        v: Option<crate::hnsw::HnswIterativeScan>,
    ) {
        if !self.in_txn_block {
            return;
        }
        if self.hnsw_iterative_scan_local_restore.is_none() {
            self.hnsw_iterative_scan_local_restore = Some(self.hnsw_iterative_scan);
        }
        self.hnsw_iterative_scan = v;
    }

    /// `SET LOCAL hnsw.max_scan_tuples`（`None` は `DEFAULT`）。トランザクション外は何もしない。
    pub(crate) fn set_hnsw_max_scan_tuples_local(&mut self, v: Option<u32>) {
        if !self.in_txn_block {
            return;
        }
        if self.hnsw_max_scan_tuples_local_restore.is_none() {
            self.hnsw_max_scan_tuples_local_restore = Some(self.hnsw_max_scan_tuples);
        }
        self.hnsw_max_scan_tuples = v;
    }

    /// セッションの `hnsw.*` 検索設定 3 種を束ねて返す（`core.rs` が検索実行・EXPLAIN へ渡す）。
    pub(crate) fn hnsw_search_settings(&self) -> crate::hnsw::HnswSessionSearch {
        crate::hnsw::HnswSessionSearch {
            ef_search: self.hnsw_ef_search(),
            iterative_scan: self.hnsw_iterative_scan,
            max_scan_tuples: self.hnsw_max_scan_tuples(),
        }
    }

    /// 起動時 CLI の既定値を現在値と reset 値の両方へ設定する。wire-server の handshake が認証成功後に
    /// 1 回だけ呼ぶ契約（SQL 文経由の経路は持たない）。CLI 側で検証済みの値が来る前提だが、上限超過は
    /// 上限へ丸める（`0`＝無効側へは倒さない）。
    pub fn apply_default_statement_timeout(&mut self, timeout: std::time::Duration) {
        let max = crate::interrupt::MAX_STATEMENT_TIMEOUT_MS;
        let ms = u64::try_from(timeout.as_millis()).unwrap_or(max).min(max);
        let ms = u32::try_from(ms).unwrap_or(u32::MAX);
        self.statement_timeout_ms = ms;
        self.statement_timeout_reset_ms = ms;
    }

    /// 現在のロール ID（未紐付けは `None`）。
    pub fn current_role_id(&self) -> Option<u64> {
        self.current_role_id
    }

    /// セッションのロール ID（未紐付けは `None`）。
    pub fn session_role_id(&self) -> Option<u64> {
        self.session_role_id
    }

    /// 認証主体のロール ID を束縛する。認証層が認証成功後に 1 回だけ呼ぶ契約（`set_session_user` と同じ。
    /// `session_role_id` を SQL 文から書き換える経路は持たない）。
    pub fn bind_role_ids(&mut self, current: u64, session: u64) {
        self.current_role_id = Some(current);
        self.current_role_name = None;
        self.session_role_id = Some(session);
    }

    /// 認可済みの `SET ROLE` の結果を現在のロールにする（`sql::role_ddl::execute_set_role` だけが、
    /// セッションのロールから `SET` 真のメンバーシップの経路で到達できると確認した後に呼ぶ。
    /// `session_role_id`・テナントの可視範囲は変えない。Issue #1963）。運用者権限と初期ロールの全権限は、付与の
    /// 記録を残したまま、別のロールの間は効かなくなる（Issue #4676）。
    pub(crate) fn set_current_role_id(&mut self, id: u64) {
        self.current_role_id = Some(id);
        self.current_role_name = None;
    }

    /// [`Self::set_current_role_id`] に、指定された名前を添える版（`SET ROLE <name>`。Issue #4354）。
    pub(crate) fn set_current_role(&mut self, id: u64, name: &str) {
        self.set_current_role_id(id);
        self.current_role_name = Some(std::sync::Arc::from(name));
    }

    /// 現在ロールの名前の手掛かり（`SET ROLE` していなければ `None`）。
    pub(crate) fn current_role_name(&self) -> Option<&str> {
        self.current_role_name.as_deref()
    }

    /// `RESET ROLE`／`SET ROLE NONE` の実体。現在のロールをセッションのロールへ戻す（未束縛なら何も
    /// 変えない。Issue #1963）。認証時に付与された権限が再び効くだけで、新しい権限は与えない。
    pub(crate) fn reset_current_role(&mut self) {
        self.current_role_id = self.session_role_id;
        self.current_role_name = None;
    }

    pub fn search_mode(&self) -> Option<SearchMode> {
        self.search_mode
    }

    /// このセッションが一時表を 1 つでも持つか（TABLE-44・Issue #1684）。wire-server が、一時表を持つ
    /// セッションでは準備済み文を Bind のたびにセッション対応の経路（`bind_prepared_in_session`）で
    /// 検証し直すかどうかの判定に使う。一時表を持たないセッションの挙動は従来と同一。
    pub fn has_temp_tables(&self) -> bool {
        !self.temp_tables.is_empty()
    }

    /// アドバイザリロックの所有者ハンドル。
    pub(crate) fn advisory_locks(&self) -> &crate::advisory_lock::SessionLocks {
        &self.advisory_locks
    }

    /// `currval` 用の状態の共有ハンドル（INSERT 実行区間の `SequenceScope` が受け取る。
    /// TABLE-24・Issue #1690）。
    pub(crate) fn sequences_handle(&self) -> crate::sql::sequence_scope::SharedSessionSequences {
        std::sync::Arc::clone(&self.sequences)
    }

    /// このセッションの一時カタログ（読み取り専用。TABLE-44・Issue #1681）。
    pub(crate) fn temp_tables(&self) -> &crate::sql::temp_catalog::SessionTempCatalog {
        &self.temp_tables
    }

    /// このセッションの一時カタログ（更新用。`core.rs` の `CREATE TEMP TABLE`／一時表の
    /// `DROP TABLE` 実行腕が使う。TABLE-44・Issue #1683）。
    pub(crate) fn temp_tables_mut(&mut self) -> &mut crate::sql::temp_catalog::SessionTempCatalog {
        &mut self.temp_tables
    }

    /// このセッションの一時表ストア（生成済みなら）を `Arc` で返す。一時表の文の実行腕
    /// （`core/temp_route.rs`）が、セッションの借用と切り離して一時コアを使うために呼ぶ。
    pub(crate) fn temp_rows_arc(
        &self,
    ) -> Option<std::sync::Arc<crate::sql::temp_rows::TempRowStore>> {
        self.temp_rows.clone()
    }

    #[cfg(test)]
    pub(crate) fn temp_rows_arc_for_test(
        &self,
    ) -> Option<std::sync::Arc<crate::sql::temp_rows::TempRowStore>> {
        self.temp_rows.clone()
    }

    /// 一時表ストアを返す。未生成なら `tenant_id` 所有で生成する（遅延生成。`template` は構成を
    /// 引き継ぐ永続コア）。生成済みで所有テナントが違う場合は fail-closed で拒否する。
    /// `CREATE TEMP TABLE` の実行腕が呼ぶ（TABLE-44・Issue #1683）。
    pub(crate) fn temp_rows_or_init(
        &mut self,
        tenant_id: &str,
        max_total_bytes: u64,
        template: &crate::core::EngineCore,
    ) -> Result<&crate::sql::temp_rows::TempRowStore, crate::sql::allowlist::SqlSurfaceError> {
        let store = match self.temp_rows.take() {
            Some(s) => s,
            None => std::sync::Arc::new(crate::sql::temp_rows::TempRowStore::new(
                tenant_id,
                max_total_bytes,
                template,
            )?),
        };
        let mismatch = !store.owner_matches(tenant_id);
        let store = self.temp_rows.insert(store);
        if mismatch {
            return Err(crate::sql::allowlist::SqlSurfaceError::Internal {
                detail: "temporary storage error".to_string(),
            });
        }
        Ok(store)
    }

    /// commit 時の `ON COMMIT` 動作を適用する（TABLE-44・Issue #1683）。`DROP` の一時表は
    /// 一時 DB から削除して一時カタログから外し、`DELETE ROWS` の一時表は行を消す。
    /// 呼び出し元は自動コミットの文の成功直後（`core.rs`）と、明示・暗黙トランザクションの
    /// commit 成功直後（`sql::transaction`）。ROLLBACK・失敗した文では呼ばない。
    ///
    /// **一時の書き込みトランザクションが開いていない状態で呼ぶこと**（一時 DB の単一ライタを
    /// 取り直すため。開いていると `55P03` になる）。呼び出し元は先に一時側を commit する。
    /// 対象が無ければ何もしない（一時表を使わない接続のコストはゼロ）。一時 DB を先に更新し、
    /// 成功してからカタログを更新する（失敗してもカタログと実体が食い違わない）。失敗は
    /// 固定文言の `XX000` を返し詳細を渡さない。
    pub(crate) fn apply_temp_on_commit(
        &mut self,
    ) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        use crate::sql::allowlist::TempOnCommit;
        let mut delete_rows = Vec::new();
        let mut dropped = Vec::new();
        for name in self.temp_tables.names() {
            let Some(entry) = self.temp_tables.get(name) else {
                continue;
            };
            match entry.on_commit {
                TempOnCommit::PreserveRows => {}
                TempOnCommit::DeleteRows => delete_rows.push(name.to_string()),
                TempOnCommit::Drop => dropped.push(name.to_string()),
            }
        }
        if delete_rows.is_empty() && dropped.is_empty() {
            return Ok(());
        }
        let Some(store) = self.temp_rows.clone() else {
            return Err(crate::sql::allowlist::SqlSurfaceError::Internal {
                detail: "temporary storage error".to_string(),
            });
        };
        store.apply_on_commit(&delete_rows, &dropped)?;
        for name in &dropped {
            self.temp_tables.remove(name);
        }
        Ok(())
    }

    /// このセッションに登録済みの UDF レジストリ（読み取り専用）。
    pub fn udfs(&self) -> &crate::sql::udf_call::UdfRegistry {
        &self.udfs
    }

    /// `core.rs::EngineCore::execute_sql_in_session` の `CreateFunction` 分岐から
    /// 呼ばれる。登録の検証自体は `udf_call::define_function` が担い、本メソッドは
    /// セッションが保持する `&mut UdfRegistry` を貸し出すだけの薄いアクセサ。
    pub fn udfs_mut(&mut self) -> &mut crate::sql::udf_call::UdfRegistry {
        &mut self.udfs
    }

    /// 運用者権限（`--ddl-allowed-users`。SQL-23・SQL-39・SQL-40 のポインタ）が、今の現在のロールで効いているか。
    ///
    /// 認証時に付与され（[`Self::allow_ddl`]）、かつ現在のロールがセッションのロール本人のときだけ真。`SET ROLE` で
    /// 別のロールへ切り替えている間は外れ、`RESET ROLE` や `ROLLBACK` で現在のロールが戻れば追加の処理なしで戻る
    /// （Issue #4676。PostgreSQL 17 が、スーパーユーザーでも切り替え先のロールで判定するのと同じ）。ロールに束縛されて
    /// いないセッションは `SET ROLE` を実行できず、両方の ID が `None` なので付与のとおり。
    ///
    /// 運用者権限を読む唯一の入口。付与だけを見る値（切り替えを無視する値）は公開しない。
    pub fn operator_privilege_active(&self) -> bool {
        self.ddl_allowed && self.current_role_id == self.session_role_id
    }

    /// オブジェクト権限の判定で「所有者相当」として ACL を飛ばす主体か。運用者権限か初期ロールの全権限が、今の
    /// 現在のロールで効いているとき（どちらも `SET ROLE` の間は外れる。PostgreSQL のスーパーユーザー相当の位置づけで、
    /// fail-closed）。DDL の可否は含まない（[`Self::operator_privilege_active`] のみ）。
    pub fn owner_equivalent(&self) -> bool {
        self.operator_privilege_active() || self.acts_with_all_object_privileges()
    }

    /// 初期ロールの全権限が今のセッションに効いているか（現在のロールがセッションのロール本人のとき。`SET ROLE` 後は
    /// 外れる）。[`Self::owner_equivalent`] と違い運用者権限（[`Self::operator_privilege_active`]）を数えない。DDL 権限だけでは許さない
    /// 判定（`REFRESH MATERIALIZED VIEW`。Issue #4665）が使う。
    pub(crate) fn acts_with_all_object_privileges(&self) -> bool {
        self.bootstrap_all_privileges
            && self.current_role_id.is_some()
            && self.current_role_id == self.session_role_id
    }

    /// 初期ロールの全権限を付与する。認証層が認証成功後（ロールの束縛〔`bind_role_ids`〕と併せて）に 1 回だけ
    /// 呼ぶ契約とし、SQL 文経由の経路は持たない。DDL 権限は与えない。
    pub fn grant_bootstrap_all_privileges(&mut self) {
        self.bootstrap_all_privileges = true;
    }

    /// オブジェクト権限（ACL）の検査がこのセッションに適用されるか（現在ロールが束縛済みか）。
    /// 未束縛のセッションは移行期の主体として判定しない（#1971 で束縛されると有効になる。
    /// `sql::privilege_gate` の契約）。wire-server の Bind が、Parse と Execute の間の `REVOKE` を
    /// 反映するために、束縛済みのセッションでだけ検証済みの文を再検証する条件に使う。
    pub fn object_privileges_enforced(&self) -> bool {
        self.current_role_id.is_some()
    }

    /// 拡張クエリの Parse が SCHEMA 修飾の解決に使うテナント（未束縛なら `None`）。
    pub fn resolution_tenant(&self) -> Option<&str> {
        self.resolution_tenant.as_deref()
    }

    /// 拡張クエリの Parse が SCHEMA 修飾を解決するテナントを束縛する。wire-server の handshake が
    /// 認証成功直後に 1 回だけ呼ぶ契約（[`Self::allow_ddl`] と同じ。SQL 文経由の経路は無い）。
    /// 既に別のテナントへ束縛済みなら変更せず `false` を返す（接続の途中でテナントを差し替えて
    /// 他テナントの SCHEMA を解決する経路を作らない）。
    pub fn bind_resolution_tenant(&mut self, tenant: &str) -> bool {
        match &self.resolution_tenant {
            None => {
                self.resolution_tenant = Some(tenant.into());
                true
            }
            Some(existing) => &**existing == tenant,
        }
    }

    /// このセッションへ DDL 実行権限を付与する。wire-server の handshake が
    /// 認証成功直後（`UserStore::is_ddl_allowed` が真の場合）に 1 回だけ呼ぶ
    /// 契約とし、SQL 文経由で呼ばれる経路は持たない。効くのは現在のロールがセッションの
    /// ロール本人の間だけ（[`Self::operator_privilege_active`]）。
    pub fn allow_ddl(&mut self) {
        self.ddl_allowed = true;
    }

    /// TASK-149（対象ビヘイビア: EXT-5, EXT-6）: 検証済みの `Arc<dyn WasmUdfBackend>`
    /// をこのセッションのレジストリへ登録する。名前空間の衝突検査は
    /// `udf_call::define_wasm_function` が担い、登録は宣言的 UDF と同じ
    /// 「セッション（＝認証済みテナントの接続単位）に閉じる・永続化しない」構造に
    /// 従う。モジュールのバイト列からの登録は [`Self::register_wasm_udf_from_module`]。
    /// SQL からの登録構文（`LANGUAGE wasm`）・wire 経由のモジュール搬送は範囲外。
    pub fn register_wasm_udf(
        &mut self,
        name: &str,
        backend: std::sync::Arc<dyn crate::wasm_udf::WasmUdfBackend>,
    ) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        crate::sql::udf_call::define_wasm_function(&mut self.udfs, name, backend)
    }

    /// Issue #1926（EXT-9 ポインタ）: WASM モジュールのバイト列を宣言シグネチャと ABI の
    /// 照合・検証・コンパイルを経てこのセッションへ登録する。feature `wasm-udf` 無効の
    /// ビルドでは常に `0A000`。失敗時はレジストリを変えない。Rust の呼び出し元専用で、
    /// SQL・wire からは到達できない。
    pub fn register_wasm_udf_from_module(
        &mut self,
        name: &str,
        signature: &crate::wasm_udf::WasmUdfSignature,
        module_bytes: &[u8],
        entry: &str,
        limits: crate::wasm_udf::SandboxLimits,
    ) -> Result<(), crate::sql::allowlist::SqlSurfaceError> {
        crate::sql::udf_call::define_wasm_function_from_module(
            &mut self.udfs,
            name,
            signature,
            module_bytes,
            entry,
            limits,
        )
    }

    /// 検証済みの値のみを受け取る契約（呼び出し元 `core.rs::EngineCore::execute_sql_in_session`
    /// が `SearchMode::parse_literal` の検証成功後にのみ呼ぶ）。失敗した `SET` が
    /// セッションを変更しないことは、この「検証→代入」の呼び出し順序で保証する
    /// （部分更新＝黙った既定化と同種の fail-open を防ぐ。security.md 準拠）。
    pub fn set_search_mode(&mut self, mode: SearchMode) {
        self.search_mode = Some(mode);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 運用者権限の付与の記録（`ddl_allowed`）を、`SET ROLE` を考えずに読む所が増えたら落とす（Issue #4676）。
    ///
    /// フィールドは非公開なので、読めるのは本モジュールだけ。ここに並ぶ行のほかで読む必要が出たら、判定なら
    /// `operator_privilege_active` を使い、写しなら期待値に足す。
    #[test]
    fn operator_grant_is_read_only_by_the_effective_check() {
        let source = include_str!("mode.rs");
        let production = source
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("tests module")
            .0;
        let uses: Vec<&str> = production
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with("//") && l.contains("ddl_allowed"))
            .collect();
        assert_eq!(
            uses,
            [
                // 定義。
                "ddl_allowed: bool,",
                // `trigger_subject_snapshot`: 発火元の写し（現在のロールとセッションのロールも一緒に写す）。
                "ddl_allowed,",
                "ddl_allowed: *ddl_allowed,",
                // `restore_settings_from`・`reset_all_settings`: 触らない。
                "ddl_allowed: _,",
                "ddl_allowed: _,",
                // `discard_all_reset`: 認証時の付与を残す。
                "ddl_allowed,",
                "ddl_allowed: *ddl_allowed,",
                // 唯一の判定。
                "self.ddl_allowed && self.current_role_id == self.session_role_id",
                // `allow_ddl`: 認証層の付与。
                "self.ddl_allowed = true;",
            ]
        );
    }

    #[test]
    fn time_zone_defaults_to_utc_and_resets_to_startup_value() {
        use crate::datetime::SessionTimeZone;
        let mut session = SessionState::default();
        assert_eq!(session.time_zone().display(), "UTC");
        session.set_time_zone(SessionTimeZone::parse_setting("Asia/Tokyo").unwrap());
        assert_eq!(session.time_zone().display(), "Asia/Tokyo");
        session.reset_time_zone();
        assert_eq!(session.time_zone().display(), "UTC");

        session
            .apply_startup_time_zone(SessionTimeZone::parse_setting("America/New_York").unwrap());
        session.set_time_zone(SessionTimeZone::utc());
        let snapshot = session.clone();
        session.reset_time_zone();
        assert_eq!(session.time_zone().display(), "America/New_York");
        assert_eq!(snapshot.time_zone().display(), "UTC");
    }

    #[test]
    fn resolve_mode_defaults_to_recall_when_unset() {
        let resolved = resolve_mode(None, None);
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::Default);
    }

    #[test]
    fn resolve_mode_session_variable_wins_over_default() {
        let resolved = resolve_mode(None, Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::SessionVariable);
    }

    #[test]
    fn resolve_mode_query_clause_wins_over_session_variable() {
        let resolved = resolve_mode(Some(SearchMode::Recall), Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn resolve_mode_query_clause_alone_wins_over_default() {
        let resolved = resolve_mode(Some(SearchMode::Precision), None);
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn parse_literal_accepts_only_exact_lowercase_values() {
        assert_eq!(
            SearchMode::parse_literal("recall").expect("recall should parse"),
            SearchMode::Recall
        );
        assert_eq!(
            SearchMode::parse_literal("precision").expect("precision should parse"),
            SearchMode::Precision
        );
    }

    #[test]
    fn parse_literal_rejects_case_variants_whitespace_and_unknown_values() {
        assert!(SearchMode::parse_literal("RECALL").is_err());
        assert!(SearchMode::parse_literal("Recall").is_err());
        assert!(SearchMode::parse_literal(" recall").is_err());
        assert!(SearchMode::parse_literal("recall ").is_err());
        assert!(SearchMode::parse_literal("").is_err());
        assert!(SearchMode::parse_literal("fuzzy").is_err());
    }

    #[test]
    fn session_state_defaults_to_none_and_can_be_overwritten() {
        let mut session = SessionState::default();
        assert_eq!(session.search_mode(), None);
        session.set_search_mode(SearchMode::Precision);
        assert_eq!(session.search_mode(), Some(SearchMode::Precision));
        session.set_search_mode(SearchMode::Recall);
        assert_eq!(session.search_mode(), Some(SearchMode::Recall));
    }

    #[test]
    fn mode_source_as_str_is_stable() {
        // EXPLAIN 出力（TASK-78）が読む公開契約のため、4 値を明示的に固定する
        // （TASK-164・PLAN-11）。
        assert_eq!(ModeSource::QueryClause.as_str(), "query_clause");
        assert_eq!(ModeSource::SessionVariable.as_str(), "session_variable");
        assert_eq!(ModeSource::PlannerEstimate.as_str(), "planner_estimate");
        assert_eq!(ModeSource::Default.as_str(), "default");
    }

    // TASK-164・PLAN-11: query × session × planner の全 8 組合せで解決結果と
    // `source` を検査する（解決契約は spec のビヘイビア定義〔PLAN-11〕参照）。
    #[test]
    fn resolve_mode_with_planner_query_session_planner_all_set_query_wins() {
        let resolved = resolve_mode_with_planner(
            Some(SearchMode::Recall),
            Some(SearchMode::Precision),
            Some(SearchMode::Precision),
        );
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn resolve_mode_with_planner_query_and_session_set_planner_unset_query_wins() {
        let resolved =
            resolve_mode_with_planner(Some(SearchMode::Recall), Some(SearchMode::Precision), None);
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn resolve_mode_with_planner_query_and_planner_set_session_unset_query_wins() {
        let resolved =
            resolve_mode_with_planner(Some(SearchMode::Recall), None, Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn resolve_mode_with_planner_query_alone_wins() {
        let resolved = resolve_mode_with_planner(Some(SearchMode::Precision), None, None);
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::QueryClause);
    }

    #[test]
    fn resolve_mode_with_planner_session_and_planner_set_query_unset_session_wins() {
        let resolved =
            resolve_mode_with_planner(None, Some(SearchMode::Recall), Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::SessionVariable);
    }

    #[test]
    fn resolve_mode_with_planner_session_alone_wins() {
        let resolved = resolve_mode_with_planner(None, Some(SearchMode::Precision), None);
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::SessionVariable);
    }

    #[test]
    fn resolve_mode_with_planner_planner_alone_wins_over_default() {
        let resolved = resolve_mode_with_planner(None, None, Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::PlannerEstimate);
    }

    #[test]
    fn resolve_mode_with_planner_all_unset_defaults_to_recall() {
        let resolved = resolve_mode_with_planner(None, None, None);
        assert_eq!(resolved.mode, SearchMode::Recall);
        assert_eq!(resolved.source, ModeSource::Default);
    }

    #[test]
    fn resolve_mode_delegates_to_resolve_mode_with_planner_none() {
        // 後方互換の委譲そのものを検査する（TASK-164 で `resolve_mode` の外部
        // シグネチャは変えていないことの回帰テスト）。
        let resolved = resolve_mode(None, Some(SearchMode::Precision));
        assert_eq!(resolved.mode, SearchMode::Precision);
        assert_eq!(resolved.source, ModeSource::SessionVariable);
    }

    /// TABLE-27・Issue #1715: `search_path` の既定値・変更・世代・巻き戻し（clone）・`$user` の扱い。
    #[test]
    fn search_path_defaults_epoch_and_clone_independence() {
        use crate::sql::search_path::{SearchPath, SearchPathElem};
        let mut a = SessionState::default();
        assert_eq!(a.search_path().display(), "\"$user\", public");
        assert_eq!(a.search_path_epoch(), 0);
        assert!(!a.search_path_hides_public());
        let snapshot = a.clone();
        let only_x = SearchPath::new(vec![SearchPathElem::from_ident("x").unwrap()]).unwrap();
        a.set_search_path(only_x).unwrap();
        assert!(a.search_path_hides_public());
        let epoch_after_set = a.search_path_epoch();
        assert_ne!(epoch_after_set, 0);
        // 巻き戻し用 clone は独立で、世代も戻る（ROLLBACK で path が戻る契約）。
        assert!(!snapshot.search_path_hides_public());
        assert_eq!(snapshot.search_path_epoch(), 0);
        a.reset_search_path().unwrap();
        assert!(!a.search_path_hides_public());
        assert!(a.search_path_epoch() > epoch_after_set);
        // `$user` は username が `public` のときだけ public を見せる。
        let only_user = SearchPath::new(vec![SearchPathElem::User]).unwrap();
        a.set_search_path(only_user).unwrap();
        assert!(a.search_path_hides_public());
        a.set_session_user("alice");
        assert!(a.search_path_hides_public());
        a.set_session_user("PUBLIC");
        assert!(!a.search_path_hides_public());
    }

    #[test]
    fn session_state_instances_are_independent() {
        // TASK-161 設計判断: セッション状態は接続単位の値型。2 つの独立したインスタンス間で
        // 一方への `set_search_mode` が他方へ波及しないことを検査する（接続間漏えいの
        // 構造的排除。security.md「テナント境界」と同種の分離思想）。
        let mut session_a = SessionState::default();
        let session_b = SessionState::default();
        session_a.set_search_mode(SearchMode::Precision);
        assert_eq!(session_a.search_mode(), Some(SearchMode::Precision));
        assert_eq!(session_b.search_mode(), None);
    }

    #[test]
    fn database_name_is_bound_only_when_it_is_a_valid_identifier() {
        let default = crate::sql::session_settings::DEFAULT_DATABASE_NAME;
        let mut s = SessionState::default();
        assert_eq!(s.current_database(), default);
        s.bind_database_name(Some("app_db"));
        assert_eq!(s.current_database(), "app_db");
        let long = "a".repeat(64);
        for bad in ["", "1db", "my-db", "d b", "データ", long.as_str()] {
            s.bind_database_name(Some(bad));
            assert_eq!(s.current_database(), default, "{bad}");
        }
        s.bind_database_name(None);
        assert_eq!(s.current_database(), default);
    }

    #[test]
    fn database_name_survives_setting_resets() {
        let mut s = SessionState::default();
        s.bind_database_name(Some("app_db"));
        let base = SessionState::default();
        s.restore_settings_from(&base);
        s.reset_all_settings().expect("reset all");
        assert_eq!(s.current_database(), "app_db");
        let next = s.discard_all_reset().expect("discard all");
        assert_eq!(next.current_database(), "app_db");
        assert_eq!(next.trigger_subject_snapshot().current_database(), "app_db");
    }

    /// `DISCARD ALL`（Issue #3545）: 認証時に束縛した値は残り、それ以外は起動時の値・既定へ戻る。
    #[test]
    fn discard_all_reset_keeps_bound_values_and_restores_startup_values() {
        use crate::datetime::SessionTimeZone;
        let mut s = SessionState::default();
        s.allow_ddl();
        s.set_session_user("alice");
        assert!(s.bind_resolution_tenant("alice"));
        s.bind_role_ids(7, 7);
        s.apply_startup_time_zone(SessionTimeZone::parse_setting("Asia/Tokyo").unwrap());
        s.apply_startup_row_security(false);
        s.apply_default_statement_timeout(std::time::Duration::from_millis(900));
        s.apply_startup_application_name("boot");
        s.apply_general_setting(
            crate::sql::session_settings::SettingKey::ApplicationName,
            Some("app"),
        )
        .unwrap();
        s.set_current_role_id(9);
        s.set_search_mode(SearchMode::Precision);
        s.set_time_zone(SessionTimeZone::utc());
        s.set_row_security(true);
        s.set_statement_timeout_ms(1);
        s.set_hnsw_ef_search(10);
        s.apply_transaction_defaults(Some(crate::sql::transaction::TxnAccessMode::ReadOnly), None);
        let epoch = s.search_path_epoch();
        let next = s.discard_all_reset().unwrap();
        assert!(
            !s.operator_privilege_active(),
            "元のセッションは切り替えたまま"
        );
        assert_eq!(s.current_role_id(), Some(9));
        assert!(next.operator_privilege_active());
        assert_eq!(next.resolution_tenant(), Some("alice"));
        assert_eq!(next.session_user(), Some("alice"));
        assert_eq!(next.session_role_id(), Some(7));
        assert_eq!(next.current_role_id(), Some(7));
        assert_eq!(next.search_mode(), None);
        assert_eq!(next.time_zone().display(), "Asia/Tokyo");
        assert!(!next.row_security());
        assert_eq!(next.statement_timeout().as_millis(), 900);
        assert_eq!(next.application_name(), "boot");
        assert_eq!(next.hnsw_ef_search(), None);
        assert_eq!(next.default_access_mode(), None);
        assert!(next.search_path_epoch() > epoch, "世代は進む（戻さない）");
    }

    /// 設定は `base` へ戻り、一時カタログ・認証時の束縛・reset 値は現在のまま残る。
    #[test]
    fn restore_settings_from_reverts_settings_only() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        use crate::datetime::SessionTimeZone;
        let mut s = SessionState::default();
        s.bind_role_ids(7, 7);
        let base = s.clone();

        s.allow_ddl();
        s.set_search_mode(SearchMode::Precision);
        s.set_time_zone(SessionTimeZone::parse_setting("Asia/Tokyo").unwrap());
        s.set_search_path(crate::sql::search_path::SearchPath::default())
            .unwrap();
        s.set_row_security(false);
        s.set_statement_timeout_ms(1);
        s.set_hnsw_ef_search(10);
        s.set_current_role_id(9);
        s.apply_transaction_defaults(Some(crate::sql::transaction::TxnAccessMode::ReadOnly), None);
        s.apply_default_statement_timeout(std::time::Duration::from_millis(900));
        s.set_statement_timeout_ms(1);
        let schema = TableSchema::new("tt", vec![ColumnDef::new("a", ColumnType::Text, false)]);
        s.temp_tables_mut()
            .register(schema, crate::sql::allowlist::TempOnCommit::PreserveRows, 8)
            .unwrap();
        assert!(s.search_path_epoch() > base.search_path_epoch());

        s.restore_settings_from(&base);

        assert_eq!(s.search_mode(), None);
        assert_eq!(s.time_zone().display(), base.time_zone().display());
        assert_eq!(s.search_path_epoch(), base.search_path_epoch());
        assert!(s.row_security());
        assert_eq!(s.statement_timeout(), base.statement_timeout());
        assert_eq!(s.hnsw_ef_search(), None);
        assert_eq!(s.current_role_id(), Some(7));
        assert_eq!(s.default_access_mode(), None);
        assert!(s.has_temp_tables());
        assert!(s.operator_privilege_active());
        assert_eq!(s.statement_timeout_reset_ms, 900);
    }

    /// `RESET ALL`（Issue #4575）: 全設定が開始時の値へ戻り、戻さないものは残る。設定を足すと下の分解が
    /// コンパイルエラーになり、ここで変更と復帰を確かめる必要がある。
    #[test]
    fn reset_all_settings_restores_every_setting_to_its_startup_value() {
        use crate::datetime::SessionTimeZone;
        let mut s = SessionState::default();
        s.set_session_user("alice");
        s.bind_role_ids(7, 7);
        s.apply_startup_time_zone(SessionTimeZone::parse_setting("Asia/Tokyo").unwrap());
        s.apply_startup_row_security(false);
        s.apply_default_statement_timeout(std::time::Duration::from_millis(900));
        let start = s.clone();

        s.set_search_mode(SearchMode::Precision);
        s.set_time_zone(SessionTimeZone::utc());
        s.set_search_path(
            crate::sql::search_path::SearchPath::new_for_user(
                vec![crate::sql::search_path::SearchPathElem::from_ident("sc").unwrap()],
                Some("alice"),
            )
            .unwrap(),
        )
        .unwrap();
        s.set_row_security(true);
        s.set_statement_timeout_ms(1);
        s.set_hnsw_ef_search(10);
        s.set_hnsw_iterative_scan(crate::hnsw::HnswIterativeScan::Off);
        s.set_hnsw_max_scan_tuples(5);
        s.hnsw_iterative_scan_local_restore = Some(Some(crate::hnsw::HnswIterativeScan::Off));
        s.hnsw_max_scan_tuples_local_restore = Some(Some(6));
        s.set_current_role_id(9);
        s.apply_general_setting(
            crate::sql::session_settings::SettingKey::ApplicationName,
            Some("app"),
        )
        .unwrap();
        s.apply_transaction_defaults(
            Some(crate::sql::transaction::TxnAccessMode::ReadOnly),
            Some(crate::sql::transaction::RequestedIsolationLevel::Serializable),
        );
        let changed = s.clone();
        let epoch = s.search_path_epoch();
        s.reset_all_settings().unwrap();

        let SessionState {
            search_mode,
            ddl_allowed: _,
            bootstrap_all_privileges: _,
            udfs: _,
            time_zone,
            time_zone_reset: _,
            temp_tables: _,
            temp_rows: _,
            sequences: _,
            search_path,
            search_path_epoch,
            session_user: _,
            resolution_tenant: _,
            database: _,
            general,
            startup_application_name: _,
            row_security_off,
            row_security_reset_off: _,
            statement_timeout_ms,
            statement_timeout_reset_ms: _,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            in_txn_block: _,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            current_role_id,
            current_role_name: _,
            session_role_id,
            default_access_mode,
            default_isolation_level,
            copy_target_pin: _,
            advisory_locks: _,
            copy_binary_support: _,
        } = &s;
        macro_rules! restored {
            ($($f:ident),+) => {$(
                assert_ne!(changed.$f, start.$f, "変更していない: {}", stringify!($f));
                assert_eq!(*$f, start.$f, "戻っていない: {}", stringify!($f));
            )+};
        }
        restored!(
            search_mode,
            general,
            row_security_off,
            statement_timeout_ms,
            hnsw_ef_search,
            hnsw_iterative_scan,
            hnsw_max_scan_tuples,
            hnsw_iterative_scan_local_restore,
            hnsw_max_scan_tuples_local_restore,
            default_access_mode,
            default_isolation_level
        );
        assert_ne!(changed.time_zone.display(), start.time_zone.display());
        assert_eq!(time_zone.display(), start.time_zone.display());
        assert_ne!(changed.search_path.as_ref(), start.search_path.as_ref());
        assert_eq!(search_path.as_ref(), start.search_path.as_ref());
        assert!(*search_path_epoch > epoch, "世代は戻さず進める");
        assert_eq!(*current_role_id, Some(9), "ロールは戻さない");
        assert_eq!(*session_role_id, Some(7));
    }

    /// 一時カタログは空になり、世代は進む（準備済み文の陳腐化の検出を保つ）。
    #[test]
    fn discard_all_reset_clears_the_temp_catalog_and_advances_its_epoch() {
        use crate::catalog::{ColumnDef, ColumnType, TableSchema};
        let mut s = SessionState::default();
        let schema = TableSchema::new("tt", vec![ColumnDef::new("a", ColumnType::Text, false)]);
        s.temp_tables_mut()
            .register(schema, crate::sql::allowlist::TempOnCommit::PreserveRows, 8)
            .unwrap();
        assert!(s.has_temp_tables());
        let epoch = s.temp_tables().epoch();
        let next = s.discard_all_reset().unwrap();
        assert!(!next.has_temp_tables());
        assert!(next.temp_tables().epoch() > epoch);
        assert!(s.has_temp_tables(), "元のセッションは変わらない");
    }

    /// `search_path` の世代は単調に進み、巻き戻らない（古い準備済み文の陳腐化の検出を保つ）。
    #[test]
    fn discard_all_reset_advances_the_search_path_epoch_monotonically() {
        let s = SessionState::default();
        let a = s.discard_all_reset().unwrap();
        let b = a.discard_all_reset().unwrap();
        assert!(a.search_path_epoch() > s.search_path_epoch());
        assert!(b.search_path_epoch() > a.search_path_epoch());
    }
}
