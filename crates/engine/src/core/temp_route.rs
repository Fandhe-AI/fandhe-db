//! 一時表（TABLE-44）の文の振り分けと実行。
//!
//! `EngineCore`（永続コア）が受けた SQL のうち**一時表だけを参照する文**を、セッション専用の一時コア
//! （[`crate::sql::temp_rows::TempRowStore`] が持つ、一時 DB だけをストレージとする別の `EngineCore`）へ振り分ける。
//! 一時コアは永続コアと同じ実行器を使うため振る舞いが永続表と一致し、`self.storage` を直接引く経路も一時 DB を引く
//! （同名の永続表へ作用する経路が構造上存在しない。P0）。
//!
//! 振り分け（parse 時。[`EngineCore::parse_tokens_gated`]）:
//! - 一時カタログ優先の lookup で一時表に当たり永続の関係に当たらなければ、一時コアで parse し直して
//!   [`ParsedSql::SessionRouted`] に包む。永続ビューの本文が一時表を引く場合も「永続に当たった」扱いで混在として
//!   拒否される（永続ビューが一時表を読む fail-open を作らない）。
//! - 一時表と永続の関係の混在、振り分け対象外の文種（`ALTER`・ビュー・型・カーソル・`PARTITIONED` など）で
//!   一時表の名前が現れる文、`USING OPERATION_ID` 付きの一時表への書き込みは `0A000`（固定文言。永続側の存否を含めない）。
//!   一時コアの台帳モードは `CompareOnlyWithoutLedger` で、`Ledgered` 構成でも id を要求せず台帳表にも触れない。
//!
//! 実行: 自動コミットの書き込み文は一時の write txn の中で実行し、commit の前に総バイト数の上限を判定する
//! （超過は abort して `54000`）。明示・暗黙トランザクションでは最初の一時表の文で一時の write txn を開き
//! （`SessionTransaction::ensure_temp_txn`）、COMMIT で永続側の commit 後に commit、ROLLBACK・失敗・drop で abort する。
//! 索引 DDL はセッション内で閉じるため DDL 権限ゲートの対象外で、明示トランザクション内では `0A000`。
//! 準備済み文（[`SessionRoutedSql`]）は振り分け時の一時カタログの世代を持ち、食い違えば `0A000` で拒否する。

use std::sync::Arc;

use crate::policy::PolicyContext;
use crate::recovery::required_op_id::LedgerMode;
use crate::sql::allowlist::{DeleteStatement, SqlSurfaceError, Statement, ValidatedUpdateForm};
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::read::identity_lookup_error;
use crate::sql::privilege_gate::Principal;
use crate::sql::temp_catalog::{SessionTempCatalog, TempRelationId};
use crate::sql::temp_rows::TempRowStore;
use crate::sql::transaction::SessionTransaction;
use crate::storage::{GatedWriteTxn, Storage};

use super::acl_points::AclPoints;
use super::{parsed_operation_id, EngineCore, InsertSchemaLookup, ParsedSql};

/// 準備済み文（[`super::PreparedSql`]）の経路。
#[derive(Debug, Clone)]
pub(super) enum PreparedRoute {
    /// 永続コアで parse した文（セッションを持たない Parse、または一時表の名前を含まない文）。
    Plain,
    /// 一時コアで構造検証した、一時表だけを参照する文。Bind も同じ一時コアで行う。
    Temp(Arc<TempRowStore>),
}

/// 振り分け済みの経路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// 一時表だけを参照する文。一時コアで実行する。
    Temp,
    /// 一時表を参照しないと確認した永続側の文。永続コアで従来どおり実行する（セッション対応の
    /// parse／Bind が、一時カタログが空でない間に作る。陳腐化の検出だけを担う）。
    Persistent,
}

/// セッションの一時カタログに対して振り分け済みの文（TABLE-44・Issue #1684）。
/// `ParsedSql::SessionRouted` が運ぶ。
///
/// 一時表の文を永続コアで実行する [`ParsedSql`] と型で区別するのは、一時表の文が誤って永続 DB へ
/// 作用する fail-open を、網羅 `match` のコンパイル時検査で防ぐため（`CreateTempTable` を別 variant に
/// した #1683 と同じ理由）。`Temp` 経路の `inner` は一時コアで parse した構文形で、永続コアの
/// 実行器へは渡さない。`Persistent` 経路は、振り分け時点で一時表の名前を含まないことを確かめた
/// 永続側の文で、実行時に一時カタログの世代が変わっていれば拒否する（準備済み文が、後から作られた
/// 同名の一時表に黙って別の意味で解決される誤りを防ぐ。PostgreSQL なら再計画する場面）。
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRoutedSql {
    inner: ParsedSql,
    /// 振り分け時の一時カタログの世代（[`SessionTempCatalog::epoch`]）。
    epoch: u64,
    /// 参照する一時表の識別子（同名の再作成との区別。`Temp` 経路のみ）。
    relations: Vec<TempRelationId>,
    route: Route,
    /// 一時表の経路の文が `(` の直前に書いた名前（UDF 呼び出しかの照合に使う。Parse の後の関数の増減へ追随するため、
    /// 判定のたびにセッションの登録簿と突き合わせる）。
    calls: CalledNames,
    /// 振り分け時に一時カタログが未変更（世代 0）だったか。`public.` 修飾つきの準備済み文が、
    /// 一時表を持たないセッションでも世代の検査を受けるための印（世代 0 は通常「未設定」の
    /// 予約値で拒否されるが、この印がある文だけは世代 0 の一致を現行とみなす）。
    fresh: bool,
    /// 包んだ時点で `public` が見えない `search_path` だったときの世代（TABLE-27・Issue #1715）。
    /// `public` が見えないセッションで実行するとき、永続側の文はこの世代が現在の `search_path` の
    /// 世代と一致していなければ陳腐化として拒否する（準備・Bind の後に `SET search_path` された文が、
    /// 古い解決結果のまま実行されない。PostgreSQL なら再計画する場面）。
    path_epoch: Option<u64>,
    /// `public` が見える path でも `path_epoch` の一致を要求する印（Issue #3197）。`COPY` は Execute で元の SQL を
    /// 現在の `search_path` へ再解決するため、Bind で検証した宛先とずれないよう世代の食い違いを拒否する。
    path_strict: bool,
    /// `COPY` の Bind 時に解決した宛先（`search_path` による書き換え。Issue #3197）。Execute が同じ規則で
    /// 解決し直した結果と照合し、同じ世代のまま path 前方に後から作られた同名の関係へ宛先が化けるのを拒否する。
    copy_pin: Option<Vec<(usize, crate::sql::lexer::Token)>>,
    /// 束縛の再 parse が準備のときと違う定義で展開したときの、展開したビューの全部（永続側の文だけ）。実行の直前の権限の
    /// 判定が、実行する本文を判定するために使う（SQL-40・Issue #4693）。
    rebound: Option<ReboundViews>,
}

impl SessionRoutedSql {
    fn temp(
        inner: ParsedSql,
        catalog: &SessionTempCatalog,
        relations: Vec<TempRelationId>,
        calls: CalledNames,
    ) -> Self {
        Self {
            inner,
            epoch: catalog.epoch(),
            relations,
            calls,
            route: Route::Temp,
            fresh: false,
            path_epoch: None,
            path_strict: false,
            copy_pin: None,
            rebound: None,
        }
    }

    /// 永続側の文を、現在の一時カタログの世代つきで包む。
    pub(crate) fn persistent(inner: ParsedSql, catalog: &SessionTempCatalog) -> Self {
        Self {
            inner,
            epoch: catalog.epoch(),
            relations: Vec::new(),
            calls: CalledNames::default(),
            route: Route::Persistent,
            fresh: false,
            path_epoch: None,
            path_strict: false,
            copy_pin: None,
            rebound: None,
        }
    }

    /// `public` が見えない `search_path` のセッションで、現在の `search_path` の世代を刻む
    /// （TABLE-27・Issue #1715）。既定の path のセッションでは何もしない。
    pub(crate) fn stamped_with_path(mut self, session: &SessionState) -> Self {
        if session.search_path_hides_public() {
            self.path_epoch = Some(session.search_path_epoch());
        }
        self
    }

    /// `COPY` 用に、`public` が見えても Bind 時点の世代を刻み、Execute で世代の一致を要求する（Issue #3197）。
    /// Bind 時に path 解決が無効でも、Bind 後の `SET search_path` で宛先が変わりうるため無条件に刻む。
    pub(crate) fn stamped_with_path_for_copy(mut self, session: &SessionState) -> Self {
        self.path_epoch = Some(session.search_path_epoch());
        self.path_strict = true;
        self
    }

    /// `COPY` の Bind 時に解決した宛先を記録する（Issue #3197）。
    pub(crate) fn with_copy_pin(mut self, pin: Vec<(usize, crate::sql::lexer::Token)>) -> Self {
        self.copy_pin = Some(pin);
        self
    }

    /// 束縛の再 parse が準備のときと違う定義で展開したビューを記録する。
    fn with_rebound(mut self, rebound: Option<ReboundViews>) -> Self {
        self.rebound = rebound;
        self
    }

    /// `public.` 修飾の表名を持つ準備済み文を、世代つきの永続側の文として包む（TABLE-27・
    /// Issue #1714）。Bind 後〜Execute 前に同名の一時表が作られると、`DROP TABLE` 等の免除文は
    /// 粗いゲートを素通りして一時表へ作用しうるため、世代の変化を実行時に拒否させる。
    pub(crate) fn persistent_guarded(inner: ParsedSql, catalog: &SessionTempCatalog) -> Self {
        Self {
            fresh: catalog.epoch() == 0 && catalog.is_empty(),
            ..Self::persistent(inner, catalog)
        }
    }

    /// 振り分け後の構文形を書き換える（`ParsedSql::use_typed_aggregates` が使う）。
    pub(crate) fn inner_mut(&mut self) -> &mut ParsedSql {
        &mut self.inner
    }

    /// 振り分け後の構文形。
    pub(crate) fn inner(&self) -> &ParsedSql {
        &self.inner
    }

    /// 永続側の文か（`false` は一時コアで実行する文）。
    pub(crate) fn is_persistent(&self) -> bool {
        self.route == Route::Persistent
    }

    /// 現在のセッションの一時カタログで、この文の前提（世代・参照する一時表）がまだ有効か。
    fn is_current(&self, catalog: &SessionTempCatalog) -> bool {
        (self.epoch != 0 || self.fresh)
            && self.epoch == catalog.epoch()
            && self.relations.iter().all(|id| {
                catalog
                    .names()
                    .any(|n| catalog.get(n).is_some_and(|e| e.id == *id))
            })
    }

    /// 前提が有効でなければ `0A000`（陳腐化。固定文言で永続側の存否を含まない）。
    pub(crate) fn require_current(&self, session: &SessionState) -> Result<(), SqlSurfaceError> {
        if !self.is_current(session.temp_tables()) {
            return Err(crate::sql::temp_catalog::temp_statement_stale());
        }
        // 永続側の文は、`public` が見えない `search_path` のもとで解決した世代と一致するときだけ通す
        // （一時表の経路の文は一時表だけを参照し path に依らない）。
        if self.route == Route::Persistent
            && (session.search_path_hides_public() || self.path_strict)
            && !is_search_path_exempt(&self.inner)
            && self.path_epoch != Some(session.search_path_epoch())
        {
            return Err(search_path_stale());
        }
        Ok(())
    }
}

impl super::BoundSql {
    /// 準備のときと違う本文を展開した文を、その定義と一緒に運ぶ包みにする。実行の直前の権限の判定が、実行する本文を見る
    /// （SQL-40・Issue #4693）。
    pub(super) fn into_parsed(self, temp: &SessionTempCatalog) -> ParsedSql {
        if self.rebound.is_none() {
            return self.parsed;
        }
        ParsedSql::SessionRouted(Box::new(
            SessionRoutedSql::persistent_guarded(self.parsed, temp).with_rebound(self.rebound),
        ))
    }
}

impl super::PreparedSql {
    /// 束縛済みの文 `parsed` が実行しうるビューの本文（準備と束縛で展開した定義）。権限の判定が全部を見る（SQL-40・
    /// Issue #4693）。`parsed` は包みを外さずに渡す。
    pub(super) fn executed_views(
        &self,
        parsed: &ParsedSql,
    ) -> std::sync::Arc<Vec<crate::sql::temp_catalog::ExpandedView>> {
        match rebound_views(parsed) {
            Some(now) => {
                let mut both = self.expanded_views.to_vec();
                for v in now.runs.iter().chain(&now.judged_only) {
                    if !both.contains(v) {
                        both.push(v.clone());
                    }
                }
                std::sync::Arc::new(both)
            }
            None => std::sync::Arc::clone(&self.expanded_views),
        }
    }

    /// 束縛済みの文 `parsed` が実行するビューの本文。
    pub(super) fn bound_views(
        &self,
        parsed: &ParsedSql,
    ) -> std::sync::Arc<Vec<crate::sql::temp_catalog::ExpandedView>> {
        match rebound_views(parsed) {
            Some(now) => std::sync::Arc::new(now.runs.clone()),
            None => std::sync::Arc::clone(&self.expanded_views),
        }
    }

    /// ビューの定義の照合がこの文を拒否したかを記録する。拒否した後の束縛は、文の種類によらず定義の変更を見る。
    pub(super) fn note_views_refused(&self, refused: bool) {
        self.views_refused
            .store(refused, std::sync::atomic::Ordering::Relaxed);
    }

    pub(super) fn views_were_refused(&self) -> bool {
        self.views_refused
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// 束縛の再 parse が準備のときと違う定義で展開したときの定義（永続側の文の包みが運ぶ）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReboundViews {
    /// 束縛した文が実行する本文の定義の全部。占有の後の照合と権限の判定が使う。
    runs: Vec<crate::sql::temp_catalog::ExpandedView>,
    /// 別の読み取り源で展開し、実行しない本文の定義。権限の判定だけが使う。
    judged_only: Vec<crate::sql::temp_catalog::ExpandedView>,
}

impl ReboundViews {
    /// 束縛の記録 `hits` が準備のときの定義 `prepared` と同じなら `None`。
    pub(super) fn of(
        hits: &crate::sql::temp_catalog::RelationHits,
        prepared: &[crate::sql::temp_catalog::ExpandedView],
    ) -> Option<Self> {
        let runs = hits.runnable_views();
        let judged_only = hits.superseded_views();
        let same = runs == prepared && judged_only.iter().all(|v| prepared.contains(v));
        (!same).then_some(Self { runs, judged_only })
    }
}

fn rebound_views(parsed: &ParsedSql) -> Option<&ReboundViews> {
    match parsed {
        ParsedSql::SessionRouted(r) => r.rebound.as_ref(),
        _ => None,
    }
}

/// 権限の判定に使う構文形。永続側の文の包みだけを外す（一時表の経路の文は、包みのまま一時表の文として扱う）。
fn judged_sql(parsed: &ParsedSql) -> &ParsedSql {
    match parsed {
        ParsedSql::SessionRouted(r) if r.is_persistent() => r.inner(),
        other => other,
    }
}

/// 字句列の「`(` の直前の名前」。UDF 呼び出しを含みうる文かを、登録簿と突き合わせて判定する。
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct CalledNames {
    /// 小文字化した非修飾の名前。
    names: Vec<String>,
    /// 修飾名の呼び出し形があるか。名前の解決先を照合しないため、UDF 呼び出しとみなす。
    qualified: bool,
}

impl CalledNames {
    pub(super) fn of(tokens: &[crate::sql::lexer::Token]) -> Self {
        use crate::sql::lexer::Token;
        let mut out = Self::default();
        for w in tokens.windows(2) {
            match w {
                // 引用付きの `"default"` 等は `QuotedNull` で来る。式の構文段は識別子として呼び出しに解析する。
                [Token::Ident(n) | Token::QuotedBoolWord(n) | Token::QuotedNull(n), Token::Punct('(')] => {
                    out.names.push(n.to_ascii_lowercase())
                }
                [Token::QualifiedIdent { .. }, Token::Punct('(')] => out.qualified = true,
                _ => {}
            }
        }
        out
    }

    /// 登録済み UDF を呼びうるか（表名と同名の関数があれば真になる。拒否側の過大判定）。
    pub(super) fn may_call_udf(&self, udfs: &crate::sql::udf_call::UdfRegistry) -> bool {
        self.qualified || self.names.iter().any(|n| udfs.is_name_taken(n))
    }
}

/// 一時コアだけで完結し、DDL の状態に依らず受理できる文か（一時コアは一時 DB だけを読み書きし、
/// Tx 中は一時表の DDL を拒否するため、永続側の未確定の DDL の影響を受けない）。
///
/// UDF を呼ぶ文と採番つきの走査は、権限と名前の解決が永続側の状態に依るため偽。DDL 済みの Tx の後続文
/// ゲートと portal の版の照合が、この述語を共有する。
pub(super) fn is_self_contained_temp(parsed: &ParsedSql, session: &SessionState) -> bool {
    let ParsedSql::SessionRouted(routed) = parsed else {
        return false;
    };
    routed.route == Route::Temp
        && !routed.calls.may_call_udf(session.udfs())
        && !is_temp_sequence_scan(parsed, session)
        && is_self_contained_form(&routed.inner)
}

/// 一時側へ振り分けた、投影に `nextval`／`currval` を持つ単一表走査か。走査は一時コア、採番は永続側の
/// Tx が行うため、実行の振り分けと DDL 済みの Tx のゲートがこの述語を共有する。
pub(super) fn is_temp_sequence_scan(parsed: &ParsedSql, session: &SessionState) -> bool {
    let ParsedSql::SessionRouted(routed) = parsed else {
        return false;
    };
    routed.route == Route::Temp
        && matches!(&routed.inner, ParsedSql::Statement(Statement::Scan(v))
            if crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()))
}

/// [`is_self_contained_temp`] の文の形。許可リスト（列挙外の新しい形は偽）。
fn is_self_contained_form(parsed: &ParsedSql) -> bool {
    match parsed {
        ParsedSql::ExplainJson(inner) => {
            matches!(inner.as_ref(), ParsedSql::Statement(Statement::Explain(_)))
        }
        ParsedSql::Insert(_)
        | ParsedSql::Update(_)
        | ParsedSql::Delete(_)
        | ParsedSql::Truncate(_)
        | ParsedSql::UpdateFrom(_)
        | ParsedSql::DeleteUsing(_) => true,
        ParsedSql::Statement(stmt) => matches!(
            stmt,
            Statement::Select(_)
                | Statement::Aggregate(_)
                | Statement::Scan(_)
                | Statement::Explain(_)
                | Statement::Join(_)
                | Statement::SetOperation(_)
        ),
        _ => false,
    }
}

/// `search_path` の変更後に陳腐化した文に返す固定の拒否（`0A000`。TABLE-27・Issue #1715）。
/// 名前を判定していないため `42P01` にはせず、再 Parse／Bind での再検証を促す。
pub(crate) fn search_path_stale() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported("statement must be re-prepared after search_path change")
}

/// 関係名を引かないため `search_path` の世代検査を免除する文か（トランザクション制御・セッション変数・
/// 一時表の作成・SCHEMA の作成削除・定数式・カーソルの `FETCH`／`CLOSE`・UDF 定義）。
pub(crate) fn is_search_path_exempt(parsed: &ParsedSql) -> bool {
    use crate::sql::cursor::CursorStatement;
    matches!(
        parsed,
        ParsedSql::Transaction(_)
            | ParsedSql::CreateTempTable(_)
            | ParsedSql::CreateSchema(_)
            | ParsedSql::DropSchema(_)
            | ParsedSql::DropFunction(_)
            | ParsedSql::CreateRole(_)
            | ParsedSql::DropRole(_)
            | ParsedSql::AlterRole(_)
            | ParsedSql::SetRole(_)
            | ParsedSql::DiscardAll
            | ParsedSql::Cursor(
                CursorStatement::Fetch { .. }
                    | CursorStatement::Move { .. }
                    | CursorStatement::Close { .. }
                    | CursorStatement::CloseAll,
            )
            | ParsedSql::Statement(
                Statement::SetSearchMode { .. }
                    | Statement::SetTimeZone { .. }
                    | Statement::ShowTimeZone
                    | Statement::SetSearchPath { .. }
                    | Statement::ShowSearchPath
                    | Statement::SetRowSecurity { .. }
                    | Statement::ShowRowSecurity
                    | Statement::ShowRestoreGeneration
                    | Statement::SetStatementTimeout { .. }
                    | Statement::ShowStatementTimeout
                    | Statement::SetHnswEfSearch { .. }
                    | Statement::ShowHnswEfSearch
                    | Statement::SetHnswScanSetting { .. }
                    | Statement::ShowSetting(_)
                    | Statement::SetSetting { .. }
                    | Statement::ShowHnswScanSetting(_)
                    | Statement::ResetAll
                    | Statement::DeallocateAll
                    | Statement::CreateFunction { .. }
                    | Statement::ConstSelect(_)
            )
    )
}

/// 一時コアで実行できる文種か（`operation_id` を持たず、分割実行でもない）。
fn is_routable(parsed: &ParsedSql) -> bool {
    if parsed_operation_id(parsed).is_some() {
        return false;
    }
    match parsed {
        // Issue #2059: `EXPLAIN (FORMAT JSON)` は中身の `EXPLAIN` が振り分け可能かで決まる。
        ParsedSql::ExplainJson(inner) => is_routable(inner),
        ParsedSql::Insert(_) | ParsedSql::Truncate(_) => true,
        ParsedSql::Delete(DeleteStatement::SingleRow(_)) => true,
        ParsedSql::Delete(DeleteStatement::Predicate(v)) => v.partitioned().is_none(),
        ParsedSql::Update(ValidatedUpdateForm::Single(_)) => true,
        ParsedSql::Update(ValidatedUpdateForm::Predicate(v)) => v.partitioned().is_none(),
        ParsedSql::Statement(
            Statement::Select(_)
            | Statement::Aggregate(_)
            | Statement::Scan(_)
            | Statement::Explain(_)
            | Statement::Join(_)
            | Statement::SetOperation(_),
        ) => true,
        // SQL-38・Issue #1957: 行ロック句付き SELECT は包んだ文が一時コアで実行できる形なら振り分け、
        // 実行段の行ロックゲート（一時表は未対応の `0A000`。Issue #2230 のスコープ外）に通す（振り分け不能の誤分類にしない）。
        ParsedSql::LockingSelect(l) => matches!(
            l.statement(),
            Statement::Select(_)
                | Statement::Aggregate(_)
                | Statement::Scan(_)
                | Statement::Join(_)
        ),
        ParsedSql::CreateIndex(_) | ParsedSql::DropIndex(_) => true,
        // Issue #2054: `EXPLAIN ANALYZE` は一時表の実行に未対応。振り分け対象にせず、一時表が絡めば `0A000`。
        ParsedSql::ExplainAnalyze(_) => false,
        // Issue #2060: `EXPLAIN (VERBOSE)` も一時表は未対応。一時表が絡めば `0A000`（黙って VERBOSE なしへ縮退しない）。
        ParsedSql::ExplainVerbose(_) => false,
        // Issue #2055: 一時表への DML の ANALYZE は対象外（振り分けず永続側の拒否に倒す）。
        ParsedSql::ExplainAnalyzeDml(_) => false,
        // SQL-53 (b)・Issue #3292: 一時表だけの FROM／USING 形（target・source とも一時表）は一時コアが
        // 自分の一時 DB の上で結合 DML を実行する。`operation_id` つきは冒頭の判定で `false`（台帳は一時表の
        // 対象外のため黙って捨てず拒否する）。永続表・ビューと混在する形は混在判定で `0A000` のまま。
        ParsedSql::UpdateFrom(_) | ParsedSql::DeleteUsing(_) => true,
        _ => false,
    }
}

/// 一時コアが書き込みトランザクションを要する文か（読み取り・索引 DDL 以外）。
/// 一時カタログが空でなくてもセッション対応の振り分けを要しない文（トランザクション制御・
/// `CREATE [TEMP] TABLE`・`DROP TABLE`。実行段が自セッションの一時カタログで名前を解決する）。
fn is_session_exempt(parsed: &ParsedSql) -> bool {
    matches!(
        parsed,
        ParsedSql::Transaction(_)
            | ParsedSql::SetTransaction(_)
            | ParsedSql::SetConstraints(_)
            | ParsedSql::CreateTable(_)
            | ParsedSql::CreateTempTable(_)
            | ParsedSql::DropTable(_)
            | ParsedSql::DiscardAll
            // 汎用の設定は関係を引かない（設定名・値が一時表の名前と一致してもよい。Issue #4529）。
            | ParsedSql::Statement(Statement::ShowSetting(_) | Statement::SetSetting { .. })
    )
}

fn is_write(parsed: &ParsedSql) -> bool {
    matches!(
        parsed,
        ParsedSql::Insert(_)
            | ParsedSql::InsertSelect(_)
            // SQL-63・Issue #1876: 振り分け対象外（`is_routable` が false で一時表が絡めば `0A000`）だが、
            // 書き込み文としての分類は他の DML と揃える。
            | ParsedSql::DataModifyingCte(_)
            | ParsedSql::Truncate(_)
            | ParsedSql::Delete(_)
            | ParsedSql::Update(_)
            | ParsedSql::UpdateFrom(_)
            | ParsedSql::DeleteUsing(_)
            // SQL-79・Issue #3351: 書き込み文として分類する（`is_routable` は既定の `false`。一時表が絡めば
            // 永続側の拒否〔`0A000`〕に倒れる）。
            | ParsedSql::Merge(_)
    )
}

fn internal() -> SqlSurfaceError {
    SqlSurfaceError::Internal {
        detail: "temporary storage error".to_string(),
    }
}

/// 名前解決済みのトークン列が参照する SCHEMA（内部 ID と初出の関係名）をトークン順・重複なしで集める。
pub(super) fn schema_refs(tokens: &[crate::sql::lexer::Token]) -> Vec<(u64, String)> {
    let mut seen: std::collections::BTreeSet<u64> = std::collections::BTreeSet::new();
    let mut refs: Vec<(u64, String)> = Vec::new();
    for t in tokens {
        let crate::sql::lexer::Token::Ident(name) = t else {
            continue;
        };
        if !name.starts_with('#') {
            continue;
        }
        if let Ok(crate::catalog::namespace::RelationKey::InSchema {
            schema_id,
            name: rel,
        }) = crate::catalog::namespace::RelationKey::parse(name)
        {
            if seen.insert(schema_id) {
                refs.push((schema_id, rel));
            }
        }
    }
    refs
}

impl EngineCore {
    /// 一時表専用のコアを作る。`template`（永続コア）の各種上限だけを引き継ぎ、ストレージ・
    /// キャッシュ・embedder・query planner は共有しない（一時 DB だけを見る独立したコア）。
    /// 台帳モードは `CompareOnlyWithoutLedger` 固定（一時表の書き込みは台帳の対象外。TABLE-44 (5)）。
    pub(crate) fn for_temp_session(template: &EngineCore, storage: Storage) -> EngineCore {
        // 一時表は `VECTOR` 列を持てない（`0A000`）ためベクトル検索を実行しない。provider は実行時に
        // スレッドを起こさない単純な実装にする（既定の並列 provider は使わない）。
        let mut core = Self::assemble(storage, Box::new(crate::kernel::CpuScalarProvider), None);
        core.ledger_mode = LedgerMode::CompareOnlyWithoutLedger;
        core.session_owned_storage = true;
        core.precision_policy = template.precision_policy;
        // `--require-where-for-dml`（Issue #2210）。拡張クエリの Parse は一時コア上で構造検証されるため、
        // 引き継がないと一時表だけ WHERE 省略の UPDATE/DELETE が通る（fail-open）。
        core.require_where_for_dml = template.require_where_for_dml;
        core.batch_limits = template.batch_limits;
        core.transaction_limits = template.transaction_limits;
        core.dml_limits = template.dml_limits;
        // 単位ごとの数の上限は引き継がない。一時 DB はセッション専用で、共有の `public` ではない。
        core.schema_limits = template
            .schema_limits
            .with_object_counts(Default::default());
        core.scan_limits = template.scan_limits;
        core.group_by_limits = template.group_by_limits;
        core.temp_table_limits = template.temp_table_limits;
        core.jsonpath_limits = template.jsonpath_limits;
        core.regex_limits = template.regex_limits;
        core.sparsevec_limits = template.sparsevec_limits;
        core.headline_limits = template.headline_limits;
        core.nesting_limits = template.nesting_limits;
        core.window_limits = template.window_limits;
        core.join_limits = template.join_limits;
        core.result_limits = template.result_limits;
        core.partitioned_dml_limits = template.partitioned_dml_limits;
        core
    }

    /// このコアのストレージ（一時コアでは一時 DB）。`TempRowStore` が DDL 実体の作成・削除に使う。
    pub(crate) fn storage_handle(&self) -> &Storage {
        &self.storage
    }

    /// 一時カタログが空でないセッションで、一時表の名前を含む文を振り分ける
    /// （モジュールドキュメント「振り分け（parse 時）」）。`tokens` は一時表の名前を含むことが
    /// 確認済みの文。`hits` は引いた関係の記録先で、永続の関係を引いてから失敗した文を、呼び出し元が権限の判定に掛ける。
    pub(super) fn route_temp_statement(
        &self,
        tokens: Vec<crate::sql::lexer::Token>,
        session: &SessionState,
        resolver: Option<crate::sql::relation_name::SchemaResolver<'_>>,
        hits: &crate::sql::temp_catalog::RelationHits,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        let temp = session.temp_tables();
        // 分類用の parse は台帳モードを緩めて行う（一時表への書き込みは `operation_id` を
        // 要求しないため、永続コアの `Ledgered` で先に `MissingOperationId` にならないように）。
        // この parse 結果は分類にしか使わず、永続コアでは実行しない。
        let classified = self.parse_tokens_in(
            tokens.clone(),
            temp,
            hits,
            LedgerMode::CompareOnlyWithoutLedger,
            resolver,
            None,
        )?;
        // 索引 DDL はカタログを引かず構造だけを検証するため、`hits` では判定できない。
        // 対象の表が一時表なら一時コアで実行し、そうでなければ（一時表の名前が現れる永続表の索引は）
        // 拒否する。
        if let ParsedSql::CreateIndex(stmt) = &classified {
            if let Some(entry) = temp.get(stmt.table()) {
                let relations = vec![entry.id];
                return Ok(ParsedSql::SessionRouted(Box::new(SessionRoutedSql::temp(
                    classified,
                    temp,
                    relations,
                    CalledNames::default(),
                ))));
            }
            return Err(crate::sql::temp_catalog::temp_table_unsupported());
        }
        if hits.persistent_hit() {
            // 永続の関係を引いた文は、混在の拒否（`0A000`）より前に永続側の読み取り権限を判定する
            // （SQL-40・Issue #1967。権限の無いロールへ、永続の relation が実在することを `0A000` の有無で
            // 示さない）。一時表に解決された名前は記録されず、一時表と同名の実表は検査対象にならない。
            // 束縛済みなのにテナントが分からないセッションは拒否する（fail-closed）。
            if session.object_privileges_enforced() {
                let tenant = session
                    .resolution_tenant()
                    .ok_or(SqlSurfaceError::InsufficientPrivilege)?;
                crate::sql::privilege_gate::read::require_read_privileges(
                    &self.storage,
                    tenant,
                    session,
                    &mut crate::sql::privilege_gate::read::GateTokens::new(
                        tokens.clone(),
                        resolver,
                    ),
                    crate::sql::privilege_gate::read::classify(&classified),
                    crate::sql::privilege_gate::read::ParsedScope {
                        acl_src: crate::sql::privilege_gate::read::AclSource::Latest,
                        parsed_relations: &hits.recorded_names(),
                        expanded: &hits.expanded_views(),
                    },
                )?;
            }
        }
        if !hits.temp_hit() || hits.persistent_hit() {
            // 一時表の名前が関係として引かれていない（列名との衝突・サブクエリ等）、または
            // 永続の関係と混在している。いずれも一時表を扱えないため拒否する（fail-closed）。
            return Err(crate::sql::temp_catalog::temp_table_unsupported());
        }
        let store = session.temp_rows_arc().ok_or_else(internal)?;
        let core = store.core()?;
        let calls = CalledNames::of(&tokens);
        let routed = core.parse_tokens(tokens)?;
        // Issue #2059（SQL-76 (6)）: `EXPLAIN (FORMAT JSON)` の包みは、中身が一時コアで実行できる
        // `EXPLAIN` のときに限り振り分け可否を中身で判定する（FORMAT TEXT と JSON の受理範囲を揃える）。
        let routable_form = match &routed {
            ParsedSql::ExplainJson(inner) => inner.as_ref(),
            other => other,
        };
        if !is_routable(routable_form)
            || matches!(routed, ParsedSql::CreateIndex(_) | ParsedSql::DropIndex(_))
        {
            return Err(crate::sql::temp_catalog::temp_table_unsupported());
        }
        let relations: Vec<TempRelationId> = temp
            .names()
            .filter_map(|n| temp.get(n))
            .map(|e| e.id)
            .collect();
        Ok(ParsedSql::SessionRouted(Box::new(SessionRoutedSql::temp(
            routed, temp, relations, calls,
        ))))
    }

    /// このコア（一時コア）に同名の索引があるか。`search_path` の参照ゲート
    /// （`sql::search_path`）が一時表の索引名を判定するために呼ぶ。照会失敗は `false`（fail-closed）。
    pub(crate) fn has_index_named(&self, name: &str) -> bool {
        self.storage.index_exists(name).unwrap_or(false)
    }

    /// `DROP INDEX` の振り分け。名前が一時 DB の索引なら一時コアで実行し（PostgreSQL が `pg_temp` を
    /// 先に探すのと同じく、同名の永続の索引より優先する）、そうでなければ従来の永続の経路
    /// （DDL 権限ゲートあり）へ回す。
    pub(super) fn route_drop_index(
        &self,
        tokens: Vec<crate::sql::lexer::Token>,
        session: &SessionState,
        resolver: Option<crate::sql::relation_name::SchemaResolver<'_>>,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        let parsed = self.parse_tokens_r(tokens, resolver, None)?;
        if let (ParsedSql::DropIndex(stmt), Some(store)) = (&parsed, session.temp_rows_arc()) {
            let is_temp_index = store
                .core()?
                .storage
                .index_exists(stmt.name())
                .map_err(|_| internal())?;
            if is_temp_index {
                return Ok(ParsedSql::SessionRouted(Box::new(SessionRoutedSql::temp(
                    parsed,
                    session.temp_tables(),
                    Vec::new(),
                    CalledNames::default(),
                ))));
            }
        }
        Ok(parsed)
    }

    /// `COPY` の一時表への振り分け。一時カタログが空、または文が一時表の名前を含まなければ `Ok(None)`
    /// （従来の永続の経路へ進む）。一時表の名前を含む文は、一時 DB のカタログで構造検証し、
    /// 一時表向けなら一時コアで受け入れ（`FROM STDIN` は [`TempCopyTarget`] の印を付ける）、
    /// 一時 DB に無い表（永続表・混在）は `0A000` で拒否する（固定文言）。`USING OPERATION_ID` 付きは
    /// `0A000`（TABLE-44 (5)）。明示トランザクション内の `COPY ... TO` は一時側の書き込み
    /// トランザクションを読み取り源にする（自トランザクションの未 commit の変更が見える）。
    pub(super) fn begin_copy_temp<'e>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: Option<&mut SessionTransaction<'e>>,
        sql: &str,
        access_mode: crate::sql::transaction::TxnAccessMode,
    ) -> Result<Option<super::CopyPlan>, SqlSurfaceError> {
        let temp = session.temp_tables();
        if temp.is_empty() {
            return Ok(None);
        }
        // 字句解析に失敗する入力は通常の検証へ任せる。
        let Ok(tokens) = crate::sql::lexer::tokenize_marked(sql) else {
            return Ok(None);
        };
        crate::sql::temp_catalog::reject_public_qualified_temp(&tokens, temp)?;
        if !crate::sql::temp_catalog::tokens_reference_temp(&tokens, temp) {
            return Ok(None);
        }
        let store = session.temp_rows_arc().ok_or_else(internal)?;
        store.check_tenant(ctx.tenant_id())?;
        let core = store.core()?;
        let stmt = match crate::sql::allowlist::validate_copy(
            sql,
            &core.storage,
            LedgerMode::CompareOnlyWithoutLedger,
        ) {
            Ok(stmt) => stmt,
            // 一時 DB に無い表（永続表・混在）。永続側の存否を観測させない固定の拒否にする。
            Err(SqlSurfaceError::UndefinedTable { .. }) => {
                return Err(crate::sql::temp_catalog::temp_table_unsupported())
            }
            Err(e) => return Err(e),
        };
        let epoch = temp.epoch();
        match stmt {
            crate::sql::allowlist::CopyStatement::From(v) => {
                // Issue #1934・SQL-38 (3): 読み取り専用の Tx・自動コミットは一時表への `COPY FROM` も拒否する
                // （fail-closed。PostgreSQL と異なり一時表を除外しない）。
                if access_mode == crate::sql::transaction::TxnAccessMode::ReadOnly {
                    return Err(SqlSurfaceError::ReadOnlySqlTransaction);
                }
                if v.operation_id.is_some() {
                    return Err(crate::sql::temp_catalog::temp_table_unsupported());
                }
                let txn_start = txn.as_ref().and_then(|t| t.txn_start_micros());
                let plan = core.begin_copy_validated(
                    ctx,
                    session,
                    crate::sql::allowlist::CopyStatement::From(v),
                    txn_start,
                    None,
                    None,
                    access_mode,
                )?;
                Ok(Some(match plan {
                    super::CopyPlan::From(copy) => super::CopyPlan::From(copy.with_temp(
                        crate::sql::temp_rows::TempCopyTarget {
                            store: Arc::clone(&store),
                            epoch,
                        },
                    )),
                    other => other,
                }))
            }
            crate::sql::allowlist::CopyStatement::To(v) => match txn {
                Some(txn) if txn.is_active() => {
                    // 通常の読み取り文と同じ文実行前チェック（文数・持続時間の上限）。
                    txn.check_and_register_statement(None)?;
                    txn.ensure_temp_txn(&store)?;
                    let write_txn: &redb::WriteTransaction =
                        txn.temp_write_txn().ok_or_else(internal)?;
                    let schema = super::table_schema_in(write_txn, v.inner.table_name())?;
                    // 値は SCHEMA を持つ永続側（`self`）で解決し、走査だけを一時コアが行う。
                    let writer = Self::schema_fn_writer(txn)?;
                    let result = self.run_copy_to_with_schema_fn(ctx, session, writer, || {
                        core.run_copy_to_scan(write_txn, ctx, session, &schema, &v)
                    })?;
                    Ok(Some(super::CopyPlan::To(v.format, result, v.options)))
                }
                _ => {
                    let (read_txn, schema) = core.read_txn_with_schema(v.inner.table_name())?;
                    let result = self.run_copy_to_with_schema_fn(ctx, session, None, || {
                        core.run_copy_to_scan(&read_txn, ctx, session, &schema, &v)
                    })?;
                    Ok(Some(super::CopyPlan::To(v.format, result, v.options)))
                }
            },
        }
    }

    /// `COPY FROM STDIN` の完了処理（セッション対応版）。`wire-server` の COPY 完了処理が、接続の
    /// [`SessionState`]・[`SessionTransaction`] とともに呼ぶ唯一の入口。
    ///
    /// - 永続表向けのバッチ: [`Self::commit_copy_in_txn`] と同一。自動コミットで成功したときは、
    ///   他の自動コミットの文と同じく一時表の `ON COMMIT` 動作を適用する（#1683 の申し送り）。
    /// - 一時表向けのバッチ（[`TempCopyTarget`] の印付き）: 一時コアが一時 DB へ書き込む。自動コミットは
    ///   一時の書き込みトランザクションの中で実行して総バイト数の上限を判定してから commit し、
    ///   続けて `ON COMMIT` を適用する。明示・暗黙トランザクション内は一時側の書き込みトランザクションに
    ///   書き、失敗時はトランザクションを `Failed` にする。
    pub fn commit_copy_in_txn_in_session<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        batch: crate::sql::copy::CopyInBatch,
    ) -> Result<crate::sql::exec::InsertOutcome, SqlSurfaceError> {
        use crate::sql::transaction::TransactionStatus;
        // Issue #4354: データの受信中に現在ロールが削除されうるので、確定の前にもう一度確かめる。
        if txn.status() != TransactionStatus::Failed {
            if let Err(e) = self.require_switched_role_exists(
                Some(ctx.tenant_id()),
                session,
                txn.role_catalog_writer(),
            ) {
                txn.fail_for(&e);
                return Err(e);
            }
        }
        // RLS-13・Issue #2278: COPY の書き込み検査点にもセッションの `row_security` を張る
        // （RLS 有効かつ off の表へは行を書く前に `42501`）。
        let _row_security_scope = crate::sql::policy_applicability::RowSecurityScope::enter(
            session.row_security(),
            session.current_role_id(),
        );
        let Some(target) = batch.temp.clone() else {
            let was_idle = txn.status() == TransactionStatus::Idle;
            // `id` 省略の COPY（TABLE-24・Issue #1700）と `DEFAULT nextval` の列の省略（Issue #3762）は
            // 書き込み段が採番するため、INSERT 文と同じ採番文脈（アロケータとセッションの `currval` 状態）を
            // 張る。印の無い COPY には張らない。
            let _sequence_scope = batch.has_sequence_marks().then(|| {
                crate::sql::sequence_scope::SequenceScope::enter(
                    Arc::clone(self.storage.sequence_allocator()),
                    session.sequences_handle(),
                    crate::sql::schema_privilege::acl_checked_principal(session),
                )
            });
            // Issue #3281: 発火元の主体の写し（COPY を出したセッション）を張り、通過証を渡す。トリガ本体は
            // 発火元と同じロール・`search_path`・`row_security` で同じ write txn の中で実行される。
            let _trigger_subject = crate::trigger::subject::TriggerSubjectScope::enter(session);
            let outcome = self.commit_copy_in_txn_inner(
                ctx,
                txn,
                batch,
                Some(&self.trigger_runtime.bind(self)),
            )?;
            if was_idle {
                session.apply_temp_on_commit()?;
            }
            return Ok(outcome);
        };
        // 一時表は採番を持たない（定義時に `DEFAULT nextval` を拒否済み。多層防御で印があれば拒否する）。
        if batch.has_sequence_marks() {
            return Err(
                crate::sql::allowlist::SqlSurfaceError::FeatureNotSupported {
                    detail: "nextval is not supported for temporary tables".to_string(),
                },
            );
        }
        match txn.status() {
            TransactionStatus::Failed => Err(txn.take_failed_error()),
            TransactionStatus::Idle => {
                let outcome = self.commit_temp_copy_autocommit(ctx, session, &target, batch)?;
                session.apply_temp_on_commit()?;
                Ok(outcome)
            }
            TransactionStatus::InTransaction => {
                let result = txn.with_duration_limit(|txn| {
                    self.commit_temp_copy_in_txn(ctx, session, txn, &target, batch)
                });
                if let Err(e) = &result {
                    txn.fail_for(e);
                }
                result
            }
        }
    }

    /// 一時表向け `COPY` の前提（準備時からの一時カタログの変化・テナント）を確かめる。
    fn check_temp_copy_target(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        target: &crate::sql::temp_rows::TempCopyTarget,
    ) -> Result<(), SqlSurfaceError> {
        if session.temp_tables().epoch() != target.epoch || target.epoch == 0 {
            return Err(crate::sql::temp_catalog::temp_statement_stale());
        }
        // セッションの一時表ストアと同一でなければ拒否する（別セッション由来のバッチを通さない）。
        match session.temp_rows_arc() {
            Some(current) if Arc::ptr_eq(&current, &target.store) => {}
            _ => return Err(internal()),
        }
        target.store.check_tenant(ctx.tenant_id())
    }

    fn commit_temp_copy_autocommit(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        target: &crate::sql::temp_rows::TempCopyTarget,
        batch: crate::sql::copy::CopyInBatch,
    ) -> Result<crate::sql::exec::InsertOutcome, SqlSurfaceError> {
        // Issue #1953（SQL-71）: 公開入口を通らない一時表経路でも COPY 開始時の期限を復元して確認する。
        let _deadline_scope = crate::interrupt::DeadlineScope::install(batch.deadline);
        batch.deadline.check()?;
        self.check_temp_copy_target(ctx, session, target)?;
        let store = &target.store;
        let core = store.core()?;
        let gated = store.begin_write()?;
        let write_txn: &redb::WriteTransaction = &gated;
        let outcome = core.commit_copy_in_with_target(
            crate::tenant::WriteTarget::InTxn(write_txn),
            ctx,
            batch,
            // 一時表へのトリガは定義時に `0A000` のため発火対象が無い（通過証なし）。
            None,
            // 一時コアの束縛はロールを持たない。権限は一時 DB の write txn で判定する。
            super::CopyCommitReads {
                roles: super::CatalogRead::Committed,
                acl: super::CatalogRead::TxnWriter,
            },
        )?;
        store.enforce_budget(write_txn)?;
        store.commit(gated)?;
        Ok(outcome)
    }

    fn commit_temp_copy_in_txn<'e>(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        txn: &mut SessionTransaction<'e>,
        target: &crate::sql::temp_rows::TempCopyTarget,
        batch: crate::sql::copy::CopyInBatch,
    ) -> Result<crate::sql::exec::InsertOutcome, SqlSurfaceError> {
        // Issue #1953（SQL-71）: 同上。期限切れの `Err` は呼び出し元（`commit_copy_in_txn_in_session`）が
        // `txn.fail_for` へ渡す。
        let _deadline_scope = crate::interrupt::DeadlineScope::install(batch.deadline);
        crate::interrupt::check_now()?;
        self.check_temp_copy_target(ctx, session, target)?;
        txn.check_and_register_statement(None)?;
        let store = &target.store;
        let core = store.core()?;
        txn.ensure_temp_txn(store)?;
        let write_txn: &redb::WriteTransaction = txn.temp_write_txn().ok_or_else(internal)?;
        let outcome = core.commit_copy_in_with_target(
            crate::tenant::WriteTarget::InTxn(write_txn),
            ctx,
            batch,
            // 一時表へのトリガは定義時に `0A000` のため発火対象が無い（通過証なし）。
            None,
            // 一時コアの束縛はロールを持たない。権限は一時 DB の write txn で判定する。
            super::CopyCommitReads {
                roles: super::CatalogRead::Committed,
                acl: super::CatalogRead::TxnWriter,
            },
        )?;
        store.enforce_budget(write_txn)?;
        Ok(outcome)
    }

    /// 準備済み文を、セッションの一時カタログに照らして検証する（Describe 用）。一時表向けの文は
    /// 世代の検査（[`SessionRoutedSql::require_current`]）、それ以外は一時カタログが空でなければ
    /// 一時表の名前を含まないことの確認（含めば陳腐化＝`0A000`。後から作られた同名の一時表に
    /// 黙って別の意味で解決されない）。トランザクション制御・`CREATE [TEMP] TABLE`・`DROP TABLE` は
    /// 実行段が一時カタログで名前を解決するため通す。
    pub(super) fn check_prepared_for_session(
        session: &SessionState,
        prepared: &super::PreparedSql,
    ) -> Result<(), SqlSurfaceError> {
        match &prepared.route {
            PreparedRoute::Temp(_) => Self::coarse_temp_gate(session, &prepared.dummy_parsed),
            PreparedRoute::Plain => {
                let temp = session.temp_tables();
                // `public` が見えない `search_path` では、一時表以外の未修飾名を `42P01` にする
                // （TABLE-27・Issue #1715。既定の path では何もしない）。
                crate::sql::search_path::check_unqualified_refs(
                    session,
                    &prepared.tokens,
                    &prepared.qualified_positions,
                )?;
                // 免除文（`DROP TABLE` 等）でも、Parse 後に作られた同名の一時表へ `public.` 修飾の
                // 表名が化けないよう先に拒否する（TABLE-27・Issue #1714）。
                crate::sql::temp_catalog::reject_public_names_temp(
                    &prepared.public_qualified,
                    temp,
                )?;
                if temp.is_empty() || is_session_exempt(&prepared.dummy_parsed) {
                    return Ok(());
                }
                if crate::sql::temp_catalog::tokens_reference_temp(&prepared.tokens, temp) {
                    return Err(crate::sql::temp_catalog::temp_statement_stale());
                }
                Ok(())
            }
        }
    }

    /// 準備済み文（永続側の経路）の読み取り権限検査（SQL-40・Issue #1967）。拡張クエリの Parse・Bind・
    /// Describe が、`parsed`（Parse の `dummy_parsed` か Bind が返した文）の文種に応じて、`PreparedSql` が
    /// 保持する名前解決済みのトークン列の参照先を共通ゲートで判定する。現在ロール未束縛のセッションと
    /// 一時表の経路は何もしない。束縛済みなのにテナントが分からないセッションは拒否する（fail-closed）。
    ///
    /// 本入口は ACL の読み取り元を呼び出し側が選び済みの版（Issue #3561）。`acl_snap` は [`Self::acl_snapshot_for`] で
    /// 選んだ後の値で、`None` は最新の確定済みスナップショット。Bind・Describe(S) は USAGE の再検査と同じ時点にそろえて渡す。
    pub(super) fn require_prepared_read_privileges_acl(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
        acl_snap: Option<&redb::ReadTransaction>,
    ) -> Result<(), SqlSurfaceError> {
        self.require_prepared_read_privileges_src(
            session,
            prepared,
            parsed,
            acl_snap.map_or(
                crate::sql::privilege_gate::read::AclSource::Latest,
                crate::sql::privilege_gate::read::AclSource::Snapshot,
            ),
        )
    }

    /// 3 状態版。`Writer` は共有 write txn の ACL だけで判定する（確定済みとの AND にしない。Issue #4040）。
    ///
    /// `parsed` が、束縛の再 parse で準備のときと違う本文を展開した文（[`SessionRoutedSql`] が記録を持つ）なら、その本文も
    /// 判定する。呼び出し元は包みを外さずに渡す。
    pub(super) fn require_prepared_read_privileges_src(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
        acl_src: crate::sql::privilege_gate::read::AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        let expanded = prepared.executed_views(parsed);
        let parsed = judged_sql(parsed);
        if !session.object_privileges_enforced() || matches!(prepared.route, PreparedRoute::Temp(_))
        {
            return Ok(());
        }
        let tenant = session
            .resolution_tenant()
            .ok_or(SqlSurfaceError::InsufficientPrivilege)?;
        let scope = crate::sql::privilege_gate::read::ParsedScope {
            acl_src,
            parsed_relations: &prepared.parsed_relations,
            expanded: &expanded,
        };
        crate::sql::privilege_gate::read::require_read_privileges_resolved(
            &self.storage,
            tenant,
            session,
            &prepared.tokens,
            crate::sql::privilege_gate::read::classify(parsed),
            scope,
        )?;
        // SQL-40・Issue #1969: `COPY` は Parse・Bind・Describe でも判定する（権限の無い主体に列の型情報を
        // 返さない）。Execute は `begin_copy*` が判定する。
        if let ParsedSql::Copy(vc) = parsed {
            return crate::sql::privilege_gate::copy::require_copy_privileges_at_point(
                &self.storage,
                tenant,
                session,
                vc.statement(),
                &prepared.tokens,
                scope.acl_src,
                // 占有の後に判定する要求は、Execute の入口が作る。
                &[],
            )
            .map(drop);
        }
        // 繰り延べで Parse を通したビュー対象の `TRUNCATE` は、必ず Execute 前の `42809`（`reject_truncate_view_targets`）で
        // 止まり書き込みに届かない。ここで `PRIV_TRUNCATE` を課すと ACL の有無で `42501` と `42809` に分かれるため課さない。
        // 表へ解決された名前は、Bind の再 Parse の後にこの入口で `PRIV_TRUNCATE` が必ず課される（Issue #3754）。
        if let ParsedSql::Truncate(stmt) = parsed {
            // 読み取りの失敗は `?` で伝播させ、検査を省かない（fail-closed）。
            for name in &stmt.table_names {
                if self.try_is_view_overlaid(name)? {
                    return Ok(());
                }
            }
        }
        // SQL-40・Issue #1968: 書き込み系の文（INSERT／UPDATE／DELETE／TRUNCATE 等）も同じ入口で判定する。
        crate::sql::privilege_gate::write::require_write_privileges_resolved(
            &self.storage,
            tenant,
            session,
            &prepared.tokens,
            parsed,
            scope,
        )
    }

    /// [`Self::parse_sql_prepared_with_declared`] のセッション対応版（拡張クエリの Parse。TABLE-44・
    /// Issue #1684）。一時カタログが空、または文が一時表の名前を含まなければ従来と同一。一時表の
    /// 名前を含む文は一時コアで構造検証し（一時表だけを参照する DML・読み取り・索引 DDL のみ。
    /// 混在・対象外の文種は `0A000`）、結果を一時表の経路として印付けする。
    /// - 権限: 主体を受ける入口として表・列の ACL を検査する（`docs/design/privilege-check-paths.md` 「実行入口の責務」）。
    pub fn parse_sql_prepared_with_declared_in_session(
        &self,
        session: &SessionState,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        // Tx 外の Parse（重ね見なし）なので点照会の窓口は要らない。
        let result = self
            .parse_sql_prepared_with_declared_in_session_unscrubbed(
                session, sql, declared, None, None, None,
            )
            .map_err(|e| {
                self.mask_error_for_dropped_role(session.resolution_tenant(), session, None, e)
            })
            .and_then(|prepared| {
                // Issue #4354: 削除された現在ロールには、構造だけの結果も返さない。
                self.require_switched_role_for(
                    &prepared.dummy_parsed,
                    session.resolution_tenant(),
                    session,
                    None,
                )?;
                Ok(prepared)
            });
        self.scrub_for_session(session, result)
    }

    /// [`Self::parse_sql_prepared_with_declared_in_session`] の本体（scrub は公開入口が行う）。
    /// `overlay_probe` は DDL 済みの Tx の重ね見が張られた区間の呼び出しだけが渡す（Issue #3633）。
    fn parse_sql_prepared_with_declared_in_session_unscrubbed(
        &self,
        session: &SessionState,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
        overlay_probe: Option<&dyn crate::sql::txn_overlay::NonTableProbe>,
        path_src: Option<super::PathSnap<'_>>,
        acl_override: Option<crate::sql::privilege_gate::read::AclSource<'_>>,
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        let trace = super::failed_parse_gate::ParseTrace::default();
        // 未修飾名の解決の読み取り源は呼び出し側が決める（`schema_added` のみの Tx と SCHEMA の USAGE の DDL だけの Tx は
        // `schema_added_path_src` が共有 write txn を渡す。CTAS・一時表の作成は除く）。表の権限は USAGE の DDL だけの Tx
        // なら共有 write txn で判定する。
        let acl_src = acl_override.unwrap_or(crate::sql::privilege_gate::read::AclSource::Latest);
        let result = self.parse_sql_prepared_in_session_inner(
            session,
            sql,
            declared,
            path_src,
            overlay_probe,
            &trace,
        );
        // Issue #3197: 未修飾名の `search_path` 解決と、TABLE-27・Issue #1715 の参照ゲート（`public` が見えない
        // path の `42P01`）は、通常の経路では Parse の中で解決済みのトークンに対して行う。ここで元の SQL を
        // 字句解析して検査するのは、その判定に到達する前に失敗・振り分けられた場合（一時表の経路、字句・修飾名の
        // 解決エラー等）に限る。
        // 判定順は、名前解決より前の構文エラー `42601` → 参照ゲート → SCHEMA の USAGE → 表の権限 → 残りの検証エラー
        // （構文エラーを含む）。参照ゲートを権限検査より前に行うのは、権限の無いロールへ `42501` で非可視の表の存在を
        // 漏らさないため。参照ゲートで拒否する文でも、表を引く前に見つかった構文エラーは `42601` のまま返す
        // （`failed_parse_gate`）。
        if session.search_path_hides_public()
            && !trace.reached.get()
            && !matches!(&result, Err(e) if e.wire_code() == "42601")
        {
            if let Ok(tokens) = crate::sql::lexer::tokenize_with_params(sql) {
                crate::sql::search_path::check_unqualified_refs(session, &tokens, &[])?;
            }
        }
        // SQL-40・Issue #1967: Describe 前の Parse の時点でも権限の不足を拒否する（権限の無い主体に列の型情報を
        // 返さない。SCHEMA の USAGE は PostgreSQL も Parse で検査する。表の権限を Parse で検査するのは意図的な差）。
        // どちらも Bind で再検査する。
        // 解析の失敗は、参照先に権限を 1 つも持たない主体には型に依らない `42501` にする（Issue #4532）。
        let result = result.map_err(|e| self.mask_failed_parse(session, &trace, acl_src.into(), e));
        if let Ok(prepared) = &result {
            // 失敗した解析と応答が割れないよう、成功した解析も SCHEMA の USAGE をここで確かめる。
            if !matches!(prepared.route, PreparedRoute::Temp(_)) {
                self.require_token_schema_usage(session, &prepared.tokens, acl_src)?;
            }
            self.require_prepared_read_privileges_src(
                session,
                prepared,
                &prepared.dummy_parsed,
                acl_src,
            )?;
        }
        result
    }

    /// [`Self::parse_sql_prepared_with_declared_in_session`] の一時カタログ対応の本体。
    ///
    /// 通常の経路は [`Self::parse_sql_prepared_for_tenant_in_session`] へ渡し、`search_path` の解決（Issue #3197）を
    /// 通す。`read_snap` は明示 Tx の `BEGIN` 時点のスナップショット（再 Parse 時。Parse の入口は `None`）。
    pub(super) fn parse_sql_prepared_in_session_inner(
        &self,
        session: &SessionState,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
        read_snap: Option<super::PathSnap<'_>>,
        overlay_probe: Option<&dyn crate::sql::txn_overlay::NonTableProbe>,
        trace: &super::failed_parse_gate::ParseTrace,
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        // Issue #3769: DDL 済みの Tx（点照会の窓口がある区間）は、解析の区間だけビュー・matview の定義を write txn から読み、
        // 定義を返した文は write txn に結線済みの形だけ通す（簡易クエリと同じ判定。それ以外は従来の固定文言の `0A000`）。
        if overlay_probe.is_none() {
            return self.parse_sql_prepared_in_session_plain(
                session,
                sql,
                declared,
                read_snap,
                overlay_probe,
                trace,
            );
        }
        let (result, expanded) = crate::sql::txn_overlay::with_view_reads(&self.storage, || {
            self.parse_sql_prepared_in_session_plain(
                session,
                sql,
                declared,
                read_snap,
                overlay_probe,
                trace,
            )
        });
        if expanded {
            let prepared = result?;
            let checked = if matches!(prepared.route, PreparedRoute::Plain) {
                super::txn_ddl::check_view_read_shape(session, &prepared.dummy_parsed, &|name| {
                    self.is_view_overlaid(name)
                })
            } else {
                Err(crate::catalog::view_read_after_ddl_unsupported())
            };
            if let Err(e) = checked {
                // ビューを読む文だけが受ける拒否なので、呼び出し元が権限を先に判定できるよう、解析の失敗と同じ記録を残す。
                if super::failed_parse_gate::needs_failed_parse_check(session) {
                    let failed = super::failed_parse_gate::FailedParse::of_rejected(&prepared);
                    trace.failed.set(Some(failed));
                }
                return Err(e);
            }
            return Ok(prepared);
        }
        result
    }

    fn parse_sql_prepared_in_session_plain(
        &self,
        session: &SessionState,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
        read_snap: Option<super::PathSnap<'_>>,
        overlay_probe: Option<&dyn crate::sql::txn_overlay::NonTableProbe>,
        trace: &super::failed_parse_gate::ParseTrace,
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        let temp = session.temp_tables();
        if temp.is_empty() {
            return self.parse_sql_prepared_for_tenant_in_session(
                sql,
                declared,
                session,
                read_snap,
                overlay_probe,
                trace,
            );
        }
        let tokens = crate::sql::lexer::tokenize_with_params(sql)?;
        // `public.<一時表の名前>` は解決より前に拒否する（TABLE-27・Issue #1714）。
        crate::sql::temp_catalog::reject_public_qualified_temp(&tokens, temp)?;
        // トランザクション制御・`CREATE [TEMP] TABLE`・`DROP TABLE` は実行段が一時カタログで名前を解決する。
        let txn_control_head = crate::sql::transaction::is_transaction_control_head(&tokens)
            || crate::sql::transaction::is_set_transaction_head(&tokens)
            || crate::sql::set_constraints::is_set_constraints_head(&tokens);
        let is_drop_table = matches!(tokens.first(), Some(crate::sql::lexer::Token::Ident(a)) if a.eq_ignore_ascii_case("DROP"))
            && matches!(tokens.get(1), Some(crate::sql::lexer::Token::Ident(b)) if b.eq_ignore_ascii_case("TABLE"));
        if txn_control_head
            || is_drop_table
            // CTAS は内側の問い合わせが一時表を読みうるため免除しない（simple-query 経路と同じ。`0A000`）。
            || (crate::sql::allowlist::is_create_table_statement(&tokens)
                && !crate::sql::allowlist::is_create_table_as_statement(&tokens))
            || crate::sql::allowlist::is_create_temp_table_statement(&tokens)
        {
            return self.parse_sql_prepared_for_tenant_in_session(
                sql,
                declared,
                session,
                read_snap,
                overlay_probe,
                trace,
            );
        }
        // `DROP INDEX <名前>` は一時表の名前が現れない。一時 DB の索引なら一時コアで検証する。
        if crate::sql::allowlist::is_drop_index_statement(&tokens) {
            let plain = self.parse_sql_prepared_for_tenant_in_session(
                sql,
                declared,
                session,
                read_snap,
                overlay_probe,
                trace,
            )?;
            if let (ParsedSql::DropIndex(stmt), Some(store)) =
                (&plain.dummy_parsed, session.temp_rows_arc())
            {
                let is_temp_index = store
                    .core()?
                    .storage
                    .index_exists(stmt.name())
                    .map_err(|_| internal())?;
                if is_temp_index {
                    let prepared = store
                        .core()?
                        .parse_sql_prepared_with_declared(sql, declared)?;
                    return Self::into_temp_prepared(prepared, store, temp);
                }
            }
            return Ok(plain);
        }
        if !crate::sql::temp_catalog::tokens_reference_temp(&tokens, temp)
            || crate::sql::allowlist::is_general_setting_statement(&tokens)
        {
            return self.parse_sql_prepared_for_tenant_in_session(
                sql,
                declared,
                session,
                read_snap,
                overlay_probe,
                trace,
            );
        }
        let store = session.temp_rows_arc().ok_or_else(internal)?;
        match store
            .core()?
            .parse_sql_prepared_with_declared(sql, declared)
        {
            Ok(prepared) => Self::into_temp_prepared(prepared, store, temp),
            // 一時 DB に無い表（永続表・混在）。永続側の存否を観測させない固定の拒否にする。
            Err(SqlSurfaceError::UndefinedTable { .. }) => {
                Err(crate::sql::temp_catalog::temp_table_unsupported())
            }
            Err(e) => Err(e),
        }
    }

    /// 一時コアで構造検証した準備済み文を、一時表の経路として印付けする。
    fn into_temp_prepared(
        mut prepared: super::PreparedSql,
        store: Arc<TempRowStore>,
        temp: &SessionTempCatalog,
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        if !is_routable(&prepared.dummy_parsed) {
            return Err(crate::sql::temp_catalog::temp_table_unsupported());
        }
        let relations: Vec<TempRelationId> = temp
            .names()
            .filter_map(|n| temp.get(n))
            .map(|e| e.id)
            .collect();
        let inner = std::mem::replace(
            &mut prepared.dummy_parsed,
            ParsedSql::Statement(Statement::ShowTimeZone),
        );
        let calls = CalledNames::of(&prepared.tokens);
        prepared.dummy_parsed = ParsedSql::SessionRouted(Box::new(SessionRoutedSql::temp(
            inner, temp, relations, calls,
        )));
        prepared.route = PreparedRoute::Temp(store);
        Ok(prepared)
    }

    /// [`Self::bind_prepared`] のセッション対応版（拡張クエリの Bind。TABLE-44・Issue #1684）。
    ///
    /// - 一時表の経路で準備した文: 準備時から一時カタログが変わっていなければ（世代・参照する一時表・
    ///   セッションの一時表ストア）、一時コアで値を束縛して一時表の経路の [`ParsedSql`] を返す。
    ///   変わっていれば `0A000`。
    /// - それ以外: 従来の [`Self::bind_prepared`]。一時カタログが空でなければ、文が一時表の名前を
    ///   含まないことを確かめてから永続側の文として世代つきで包む（含めば陳腐化＝`0A000`）。
    /// - 権限: 主体を受ける入口として表・列の ACL を検査する（`docs/design/privilege-check-paths.md` 「実行入口の責務」）。
    pub fn bind_prepared_in_session(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
    ) -> Result<ParsedSql, SqlSurfaceError> {
        let result = self
            .require_switched_role_for(
                &prepared.dummy_parsed,
                session.resolution_tenant(),
                session,
                None,
            )
            .and_then(|()| {
                self.bind_prepared_in_session_snap(
                    session,
                    prepared,
                    values,
                    None,
                    (None, None, None, None),
                    true,
                    None,
                )
            });
        self.scrub_for_session(session, result)
    }

    /// [`Self::bind_prepared_in_session`] の明示トランザクション対応版（拡張クエリの Bind。Issue #2403）。
    /// writer 取得前のトランザクションでは、永続側の再 parse（検証・ビュー展開）を `BEGIN` 時点の
    /// スナップショットのカタログで行い、簡易クエリ経路と検証の参照時点を揃える。
    /// - 権限: 主体を受ける入口として表・列の ACL を検査する（`docs/design/privilege-check-paths.md` 「実行入口の責務」）。
    /// - 前提: `Failed` の Tx では束縛ロールを確かめず、この入口は `25P02` も返さない。`wire-server` は `ROLLBACK`・
    ///   `ROLLBACK TO`（と空文）を除き、呼ぶ前に `25P02` にする。組み込み利用も同じ順にする（ロールが削除済み
    ///   でも解析の結果が返る）。
    pub fn bind_prepared_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
    ) -> Result<ParsedSql, SqlSurfaceError> {
        self.bind_prepared_in_txn_impl(session, txn, prepared, values, true, None)
    }

    /// [`Self::bind_prepared_in_txn`] の再解決なし版（Issue #3197）。呼び出し元が
    /// [`crate::core::EngineCore::refresh_prepared_in_txn`] で解決し直した文を渡す入口で、Bind の中で再度 refresh しない。
    /// 検査・束縛・関係の同一性・portal の保持が同じ 1 回の解決結果を見る（refresh を 2 回挟むと、その間に別接続が
    /// path 前方へ同名の関係を作った場合に、同一性検査の対象と実際の束縛先が食い違う）。
    /// - 権限: 主体を受ける入口として表・列の ACL を検査する（`docs/design/privilege-check-paths.md` 「実行入口の責務」）。
    /// - 前提: `Failed` の Tx では束縛ロールを確かめず、この入口は `25P02` も返さない。`wire-server` は `ROLLBACK`・
    ///   `ROLLBACK TO`（と空文）を除き、呼ぶ前に `25P02` にする。組み込み利用も同じ順にする（ロールが削除済み
    ///   でも解析の結果が返る）。
    pub fn bind_refreshed_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
    ) -> Result<ParsedSql, SqlSurfaceError> {
        self.bind_refreshed_in_txn_at(
            session,
            txn,
            prepared,
            values,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::bind_refreshed_in_txn`] の、自動コミットの共有スナップショット `point` を使う版（Issue #4302）。
    /// USAGE・表の権限の判定と束縛の再 parse が `point` の 1 つの時点を読む。
    pub fn bind_refreshed_in_txn_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
        point: &super::AutocommitReadPoint,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        self.bind_prepared_in_txn_impl(
            session,
            txn,
            prepared,
            values,
            false,
            point.snapshot_for(txn),
        )
    }

    /// 拡張クエリの公開入口が返すエラーを、解決テナントに応じて scrub する共通の出口（内部キー `#<id>.<name>` を
    /// 利用者向けの `<schema>.<name>` へ戻す。未束縛のセッションは何もしない。二重に scrub しても結果は変わらない）。
    fn scrub_for_session<T>(
        &self,
        session: &SessionState,
        result: Result<T, SqlSurfaceError>,
    ) -> Result<T, SqlSurfaceError> {
        result.map_err(|e| match session.resolution_tenant() {
            Some(t) => self.scrub_error_for_tenant(t, e),
            None => e,
        })
    }

    /// Bind の公開入口（[`Self::bind_prepared_in_txn`]・[`Self::bind_refreshed_in_txn`]）の共通の出口。
    /// 失敗は `refresh` の値・経路（再 Parse・束縛）に関わらず、ここ 1 か所で解決テナントに応じて scrub する
    /// （内部キー `#<id>.<name>` を利用者向けの `<schema>.<name>` へ戻す。二重に scrub しても結果は変わらない）。
    fn bind_prepared_in_txn_impl(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
        refresh: bool,
        shared: Option<&redb::ReadTransaction>,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        self.require_switched_role_in_txn(&prepared.dummy_parsed, session, txn)
            .and_then(|()| {
                self.bind_prepared_in_txn_unscrubbed(
                    session, txn, prepared, values, refresh, shared,
                )
            })
            .map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// [`Self::bind_prepared_in_txn_impl`] の本体（scrub は呼び出し元が行う）。
    fn bind_prepared_in_txn_unscrubbed(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
        refresh: bool,
        shared: Option<&redb::ReadTransaction>,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        // Issue #3551: DDL 済みの Tx の Bind は、再 parse・検証・ビュー展開の名前解決を write txn の内容
        // （重ね見）で行う。重ね見は拒否の判定（ビュー展開・`ON CONFLICT ON CONSTRAINT` 等）も兼ねる。
        let _overlay = crate::sql::txn_overlay::TxnCatalogOverlayScope::enter_for_prepared(
            &self.storage,
            txn,
            session,
            prepared.base_tokens(),
        )?;
        // Issue #3769: 束縛・再解決の区間だけビュー・matview の定義を write txn から読み、定義を返した文は
        // 簡易クエリと同じ形の判定を通す（それ以外は従来の固定文言の `0A000`）。
        let (result, expanded) = crate::sql::txn_overlay::with_view_reads(&self.storage, || {
            self.bind_prepared_in_txn_body(session, txn, prepared, values, refresh, shared)
        });
        if expanded {
            let parsed = result?;
            super::txn_ddl::check_view_read_shape(session, &parsed, &|name| {
                self.is_view_overlaid(name)
            })?;
            return Ok(parsed);
        }
        result
    }

    /// [`Self::bind_prepared_in_txn_unscrubbed`] の本体（重ね見は呼び出し元が張る）。
    fn bind_prepared_in_txn_body(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
        refresh: bool,
        shared: Option<&redb::ReadTransaction>,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        // Tx の版を持つ文・DDL 済みの Tx は、Tx の版の照合つきで解決し直してから束縛する
        // （版が食い違う文は再 Parse して公告済みの内容と照合する）。
        if refresh && (txn.has_ddl() || prepared.catalog_view().is_some()) {
            let refreshed = self.refresh_prepared_for_txn_at(session, txn, prepared, shared)?;
            let prepared = refreshed.as_ref().unwrap_or(prepared);
            let read_snap = Self::begin_snapshot_of(txn)?;
            return self.bind_prepared_in_session_snap(
                session,
                prepared,
                values,
                read_snap,
                (
                    None,
                    crate::sql::txn_overlay::probe_of(txn),
                    Self::schema_usage_writer(txn)?,
                    Self::acl_source_in_txn(txn),
                ),
                false,
                shared,
            );
        }
        let read_snap = Self::begin_snapshot_of(txn)?;
        // 同じ Tx で作った型・SCHEMA を未修飾名の解決に含める読み取り源（`refresh_prepared_in_txn` と同じ選択。
        // 公開 Bind API 経由でも wire の Bind と同じ名前解決にする。Issue #3547）。
        let writer_src = if refresh {
            Self::writer_path_src(txn, prepared)?
        } else {
            None
        };
        self.bind_prepared_in_session_snap(
            session,
            prepared,
            values,
            read_snap,
            (
                writer_src,
                crate::sql::txn_overlay::probe_of(txn),
                Self::schema_usage_writer(txn)?,
                Self::acl_source_in_txn(txn),
            ),
            refresh,
            shared,
        )
    }

    /// 明示 Tx が writer 取得前なら `BEGIN` 時点のスナップショット（それ以外は `None`）。
    fn begin_snapshot_of<'t>(
        txn: &'t crate::sql::transaction::SessionTransaction<'_>,
    ) -> Result<Option<&'t redb::ReadTransaction>, SqlSurfaceError> {
        if txn.status() == crate::sql::transaction::TransactionStatus::InTransaction {
            match txn.read_source()? {
                crate::sql::transaction::TxnReadSource::BeginSnapshot(snap) => Ok(Some(snap)),
                _ => Ok(None),
            }
        } else {
            Ok(None)
        }
    }

    /// [`Self::parse_sql_prepared_with_declared_in_session`] の明示トランザクション対応版（拡張クエリの Parse。
    /// Issue #3551）。DDL を積んだ Tx では、write txn 上の表スキーマ（重ね見）で解析し、同じ Tx で作った表・
    /// 追加した列を参照する文も Parse できるようにする。結果の準備済み文には Tx の表・索引の見え方の版を刻み、
    /// Bind・Execute が現在の版と照合する（食い違えば再 Parse して公告済みの内容と照合する）。
    /// DDL を積んでいない Tx・自動コミットでは従来の入口と同じ（版は `None`）。一時表の経路の文は版を刻まない
    /// （版は常に `None`）。そのため DDL 済みの Tx の Execute は版の不一致として閉じる。例外は一時コアだけで完結する文
    /// （[`is_self_contained_temp`]）と一時表の結合 DML で、版を照合せず受理する。
    /// - 前提: `Failed` の Tx では束縛ロールを確かめず、この入口は `25P02` も返さない。`wire-server` は `ROLLBACK`・
    ///   `ROLLBACK TO`（と空文）を除き、呼ぶ前に `25P02` にする。組み込み利用も同じ順にする（ロールが削除済み
    ///   でも解析の結果が返る）。
    pub fn parse_sql_prepared_with_declared_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        // 同じ Tx で作った未確定の SCHEMA の配下を Parse の段で解決しうるため、エラー文言の内部キーは確定済みカタログに
        // 加えて Tx の write txn の SCHEMA 名でも表示名へ戻す（Bind の出口と同じ `scrub_error_in_txn`）。
        self.parse_sql_prepared_with_declared_in_txn_unscrubbed(session, txn, sql, declared)
            .map_err(|e| {
                // Issue #4354: `Failed` の Tx は何も読まない。
                if txn.status() == crate::sql::transaction::TransactionStatus::Failed {
                    return e;
                }
                self.mask_error_for_dropped_role(
                    session.resolution_tenant(),
                    session,
                    txn.role_catalog_writer(),
                    e,
                )
            })
            .map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// [`Self::parse_sql_prepared_with_declared_in_txn`] の本体（scrub は公開入口が Tx 対応で行う）。
    fn parse_sql_prepared_with_declared_in_txn_unscrubbed(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        sql: &str,
        declared: &[Option<crate::sql::params::DeclaredParamType>],
    ) -> Result<super::PreparedSql, SqlSurfaceError> {
        let _overlay = crate::sql::txn_overlay::TxnCatalogOverlayScope::enter(
            &self.storage,
            txn,
            session,
            sql,
        )?;
        // 同じ Tx で足した SCHEMA は確定済みカタログに無いため、未修飾名の解決を共有 write txn から引く
        // （簡易クエリと同じ読み取り源。引けない文は従来どおり確定済みカタログ）。
        let path_src = match crate::sql::lexer::tokenize_with_params(sql) {
            Ok(tokens) => Self::schema_added_path_src(txn, &tokens)?,
            Err(_) => None,
        };
        // 明示 Tx の Parse は `TRUNCATE <ビュー>` の種別エラーを確定させない（DROP の後の Bind・Execute が、その時点の
        // カタログで `42P01`・後順位の表への解決・`42809` を決める。Issue #3754）。`Failed`・自動コミットは従来どおり。
        let _defer = (txn.status() == crate::sql::transaction::TransactionStatus::InTransaction)
            .then(super::TruncateViewKindDeferScope::enter);
        let mut prepared = self.parse_sql_prepared_with_declared_in_session_unscrubbed(
            session,
            sql,
            declared,
            crate::sql::txn_overlay::probe_of(txn),
            path_src,
            Self::acl_source_in_txn(txn),
        )?;
        drop(_defer);
        self.require_switched_role_in_txn(&prepared.dummy_parsed, session, txn)?;
        // ACL の照会が要る主体（運用者権限・初期ロールの全権限を持たない束縛ロール）の ACL 判定は確定済みカタログを引く
        // （Issue #3551・D7・#3744。#3533 の残件）。
        if matches!(prepared.route, PreparedRoute::Plain) {
            prepared.catalog_view = txn.catalog_view();
            // Issue #3695: DDL 済みの Tx の重ね見の区間で Parse した `INSERT ... SELECT` は、Parse の入口が write txn を
            // 持たず公告列（`RETURNING` の列メタ）を導けない。基準が無いと、後続の DDL で版が古くなった後の再解決が
            // 固定文言の `0A000` になる（列は変わっていなくても）。ここで Describe と同じ読み取り源（共有 write txn）から
            // 基準を保存する。導けない（束縛エラー等）ときは基準なしのまま（再解決側が fail-closed に倒す）。
            if let Some((stmt, write_txn)) =
                Self::insert_select_writer_target(txn, &prepared.dummy_parsed)
            {
                if let Some(stamp) = prepared.path_stamp.as_mut() {
                    if stamp.columns.is_none() {
                        stamp.columns = self
                            .describe_insert_select_writer(
                                session,
                                stmt,
                                &prepared.literal_skip,
                                &self.result_limits,
                                write_txn,
                            )
                            .ok();
                    }
                }
            }
            // Issue #3829: DDL 済みの Tx の永続 `MERGE` の基準列は、writer 束縛の結果で**上書き**する。上の汎用の刻印
            // （確定済みカタログでの導出）は同じ Tx で作った表・足した列を解決できず成否が食い違いうるため、残すと後の
            // 再解決が誤って固定文言の `0A000` になる。導けない（束縛エラー等）ときは基準なしにする。
            if let Some(r) = self.describe_merge_in_txn_writer(
                session,
                txn,
                &prepared.dummy_parsed,
                &prepared.where_equality_dummy_flags,
            ) {
                if let Some(stamp) = prepared.path_stamp.as_mut() {
                    stamp.columns = r.ok();
                }
            }
            // Issue #3969: DDL 済みの Tx の永続データ変更 CTE の基準列も、writer 導出の結果で上書きする（MERGE と同じ理由。
            // 上書きしないと、Parse の後に 2 つ目の DDL を挟んだ Bind が誤った「cached plan」の `0A000` になる）。
            if let Some(r) = self.describe_dm_cte_in_txn_writer(
                session,
                txn,
                &prepared.dummy_parsed,
                &prepared.literal_skip,
            ) {
                if let Some(stamp) = prepared.path_stamp.as_mut() {
                    stamp.columns = r.ok();
                }
            }
            // Issue #3975: DDL 済みの Tx の永続ビュー書き込みの基準列も、writer 導出の結果で上書きする（同じ理由）。
            if let Some(r) =
                self.describe_view_write_in_txn_writer(session, txn, &prepared.dummy_parsed)
            {
                if let Some(stamp) = prepared.path_stamp.as_mut() {
                    stamp.columns = r.ok();
                }
            }
        }
        Ok(prepared)
    }

    /// portal の Execute 直前の読み取り権限の再検査（SQL-40・Issue #1967）。拡張クエリの Execute が、
    /// 結果を初めて具体化する前と、中断保持分を再送する前（Issue #3567）に、Bind 後の `REVOKE` や別 portal の `SET ROLE` を反映するため、
    /// 現在の主体と実行時のカタログ（明示 Tx では `BEGIN` 時のスナップショットと最新の確定済み状態の両方）で
    /// 参照先を判定し直す。SCHEMA の生存・USAGE も同じ規則で判定する（Issue #3561）。
    /// `parsed` は portal が保持する文（振り分けの包みは外して分類する）。未束縛のセッションと一時表の
    /// 経路は何もしない。
    pub fn recheck_prepared_read_privileges_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_prepared_read_privileges_in_txn_at(
            session,
            txn,
            prepared,
            parsed,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::recheck_prepared_read_privileges_in_txn`] の、自動コミットの共有スナップショット `point` を使う版
    /// （Issue #4302）。最新の判定が `point` を読むので、同一性の照合（[`Self::check_prepared_relation_identity_at`]）と
    /// 同じ時点になる。
    pub fn recheck_prepared_read_privileges_in_txn_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
        point: &super::AutocommitReadPoint,
    ) -> Result<(), SqlSurfaceError> {
        let result = self.recheck_prepared_read_privileges_unscrubbed(
            session,
            txn,
            prepared,
            parsed,
            point.snapshot_for(txn),
        );
        result.map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// 拡張クエリの Execute の直前に行う検査の全部（SCHEMA の生存・USAGE → 表・列の権限 → 同一性）を、`point` の
    /// 1 つの時点で行う。portal の初回の実行と、一意キー索引の作り直しの後のやり直し（Issue #4661）が共有する。
    /// - `expected`: Bind のときの同一性。権限を強制しないセッションでは同一性だけを照合する
    /// - エラー: 権限を満たさなければ `42P01`・`42501`、満たして同一性が一致しなければ `0A000`
    pub fn check_prepared_before_execute_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
        expected: &PreparedRelationIdentity,
        point: &super::AutocommitReadPoint,
    ) -> Result<(), SqlSurfaceError> {
        // Issue #4354: 中断した portal の続きの前にもここを通る。削除された現在ロールには残りの行も返さない。
        self.require_switched_role_in_txn(parsed, session, txn)?;
        // 権限を同一性より先に判定する。満たさない主体の応答は、参照先の状態（変わったか、同一性が取れないか）によらない
        // （Issue #4532）。
        self.recheck_prepared_read_privileges_in_txn_at(session, txn, prepared, parsed, point)?;
        let current = self.relation_identity_at(session, txn, prepared, point)?;
        if !current.matches_for_execute(expected) {
            return Err(relations_changed_error());
        }
        Ok(())
    }

    /// Describe(S) が、解決結果を使い回す分岐（束縛ロールではカーソル文）で呼ぶ権限の再検査。読み取り元と
    /// 判定順は Bind と同じ（`check_prepared_acl_by_point`）で、時点ごとに生存 → USAGE → 表の権限を判定する。
    /// 拒否は Bind と同じ `42501`・`42P01` で、出口も Bind と同じ Tx 対応の scrub を通す。未束縛のセッションは何もしない。
    pub fn recheck_prepared_privileges_for_describe_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
    ) -> Result<(), SqlSurfaceError> {
        self.require_switched_role_in_txn(parsed, session, txn)?;
        // Bind と同じ順（拡張クエリの DDL 済み Tx の拒否が権限の判定より先）。
        self.recheck_prepared_read_privileges_unscrubbed(session, txn, prepared, parsed, None)
            .map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// 上の 2 つの入口と、占有を持つ Tx の準備済み文の実行（`execute_prepared_in_txn_unscrubbed`）が共有する判定の
    /// 本体（scrub しない）。
    pub(super) fn recheck_prepared_read_privileges_unscrubbed(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        parsed: &ParsedSql,
        shared: Option<&redb::ReadTransaction>,
    ) -> Result<(), SqlSurfaceError> {
        // 束縛で展開した本文の記録を持つ文は、判定が記録を読むので包んだまま渡す。
        let parsed = match parsed {
            ParsedSql::SessionRouted(r) if r.rebound.is_some() => parsed,
            _ => parsed.peel_session_route(),
        };
        let writer = Self::acl_source_in_txn(txn);
        let begin = Self::describe_snapshot(txn)?;
        // 生存・USAGE・表の権限は、1 回だけ開く同じ最新のスナップショットで判定する。
        let latest_own;
        let shared = Self::statement_snapshot_of(txn)?.or(shared);
        let latest = if session.object_privileges_enforced() && writer.is_none() && shared.is_none()
        {
            latest_own = self.begin_read_txn()?;
            Some(&latest_own)
        } else {
            shared
        };
        // Bind と同じ規則（`check_prepared_acl_by_point`）で、時点ごとに生存 → USAGE → 表の権限を判定し直す
        // （Bind 後の `REVOKE USAGE` も反映する）。
        let points = AclPoints::of_statement(
            &prepared.dummy_parsed,
            writer,
            begin,
            latest.map_or(
                crate::sql::privilege_gate::read::AclSource::Latest,
                crate::sql::privilege_gate::read::AclSource::Snapshot,
            ),
        );
        self.check_prepared_acl_by_point(session, prepared, points, || Ok(parsed))
            .map(|_| ())
    }

    /// 準備済み文の参照先（文に直接現れる表・ビュー・matview）の同一性を、実行時のカタログ（明示 Tx では
    /// `BEGIN` 時のスナップショット）で引く（Issue #1967）。Bind は Bind 前後で取り直して一致を確かめ、portal に
    /// 保持し、Execute は [`Self::check_prepared_relation_identity`] で照合する。現在ロール未束縛のセッションと
    /// 一時表の経路は空（検査不要）を返す。
    pub fn prepared_relation_identity_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
    ) -> Result<PreparedRelationIdentity, SqlSurfaceError> {
        self.prepared_relation_identity_in_txn_at(
            session,
            txn,
            prepared,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::prepared_relation_identity_in_txn`] の、自動コミットの共有スナップショット `point` を使う版
    /// （Issue #4302）。`BEGIN` 時点のスナップショットが無いとき、最新を開き直さず `point` から引く。
    pub fn prepared_relation_identity_in_txn_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        point: &super::AutocommitReadPoint,
    ) -> Result<PreparedRelationIdentity, SqlSurfaceError> {
        if !session.object_privileges_enforced() {
            return Ok(PreparedRelationIdentity::default());
        }
        self.relation_identity_at(session, txn, prepared, point)
    }

    /// 権限を強制しないセッションでも引く版（[`Self::check_prepared_before_execute_at`] の照合用）。
    pub(super) fn relation_identity_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        point: &super::AutocommitReadPoint,
    ) -> Result<PreparedRelationIdentity, SqlSurfaceError> {
        let result = (|| {
            if matches!(prepared.route, PreparedRoute::Temp(_)) {
                return Ok(PreparedRelationIdentity::default());
            }
            let names = prepared_relation_names(prepared)?;
            let read_snap = if txn.status()
                == crate::sql::transaction::TransactionStatus::InTransaction
            {
                match txn.read_source()? {
                    crate::sql::transaction::TxnReadSource::BeginSnapshot(snap)
                    | crate::sql::transaction::TxnReadSource::StatementSnapshot(snap) => Some(snap),
                    _ => None,
                }
            } else {
                None
            };
            // DDL 済みの Tx は ACL・USAGE と同じ共有 write txn から引く（同じ Tx の作り直しを含む。Issue #4343）。
            let (ids, revisions) = match (Self::acl_source_in_txn(txn), read_snap) {
                (Some(acl), _) if acl.write_txn().is_some() => {
                    let w = acl.write_txn().ok_or_else(internal)?;
                    crate::catalog::privilege::relation_identity_closure_with_revisions_in_txn(
                        w, &names,
                    )
                }
                _ => match read_snap.or(point.snapshot_for(txn)) {
                    Some(snap) => {
                        crate::catalog::privilege::relation_identity_closure_with_revisions_in_txn(
                            snap, &names,
                        )
                    }
                    None => self.storage.relation_identities_with_revisions(&names),
                },
            }
            .map_err(identity_lookup_error)?;
            Ok(PreparedRelationIdentity { ids, revisions })
        })();
        result.map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// `expected`（Bind 時の同一性）が現在のカタログと一致するかを確かめる。1 つでも違えば（DROP・置換・
    /// 再作成・定義変更）、実行する本文が Bind 時に展開した古い定義のままなので、失効として拒否する
    /// （fail-closed。メッセージに名前・他テナントの情報を含めない）。
    pub fn check_prepared_relation_identity(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        expected: &PreparedRelationIdentity,
    ) -> Result<(), SqlSurfaceError> {
        self.check_prepared_relation_identity_at(
            session,
            txn,
            prepared,
            expected,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::check_prepared_relation_identity`] の、自動コミットの共有スナップショット `point` を使う版（Issue #4302）。
    pub fn check_prepared_relation_identity_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        expected: &PreparedRelationIdentity,
        point: &super::AutocommitReadPoint,
    ) -> Result<(), SqlSurfaceError> {
        if !session.object_privileges_enforced() {
            return Ok(());
        }
        let current = self.prepared_relation_identity_in_txn_at(session, txn, prepared, point)?;
        // 表の版は比べない（索引・制約の DDL で既存の portal を失効させない。`sql-cursor-with-hold.md` D4）。
        // ビュー・matview は本文が同一の作り直しも拾うため版も比べる。
        if current.matches_for_execute(expected) {
            Ok(())
        } else {
            Err(relations_changed_error())
        }
    }

    /// Bind の終わり（列の導出の後・portal の保存の前）の照合（Issue #3576）。[`Self::check_prepared_relation_identity`]
    /// に加えて定義の版も比べる。`expected` は Bind の先頭で同じ読み取り元から取った値で、版は作り直しのたびに
    /// 進み再利用されないため、両端で一致すれば間の権限判定・再解析・列の導出は同じ表を見ている。
    pub fn check_prepared_relation_identity_at_bind(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        expected: &PreparedRelationIdentity,
    ) -> Result<(), SqlSurfaceError> {
        if !session.object_privileges_enforced() {
            return Ok(());
        }
        let current = self.prepared_relation_identity_in_txn(session, txn, prepared)?;
        if &current == expected {
            Ok(())
        } else {
            Err(relations_changed_error())
        }
    }

    /// 明示トランザクションが writer 取得前（`BEGIN` 時点のスナップショットで読む）か。
    /// wire 層が、Parse 時の解決結果を使い回さず Bind で再検証すべきかの判定に使う（Issue #2403）。
    pub fn txn_reads_begin_snapshot(txn: &crate::sql::transaction::SessionTransaction<'_>) -> bool {
        txn.status() == crate::sql::transaction::TransactionStatus::InTransaction
            && matches!(
                txn.read_source(),
                Ok(crate::sql::transaction::TxnReadSource::BeginSnapshot(_)
                    | crate::sql::transaction::TxnReadSource::StatementSnapshot(_))
            )
    }

    /// 明示トランザクションが表・索引の DDL を積んでいるか（Issue #3551）。wire 層が、Parse 時の解決結果を使い回さず
    /// Bind で write txn 上のスキーマにより再検証すべきかの判定に使う。
    pub fn txn_has_ddl(txn: &crate::sql::transaction::SessionTransaction<'_>) -> bool {
        txn.has_ddl()
    }

    /// 準備済み文のトークン列に現れる SCHEMA 修飾の内部キー（`#<id>.<名前>`。解決器だけが作れる）から
    /// SCHEMA ID を集め、束縛ロールの USAGE を再検査する（Bind と Describe(S) の入口。件数はトークン数で有界）。
    /// 解決時のテナント（`resolution_tenant`）が無ければ Parse が SCHEMA を解決していないため何もしない。
    /// 本入口は最新の確定済みスナップショットで判定する（トランザクションを持たない呼び出し元とテスト用）。
    /// 明示トランザクションの中では [`Self::recheck_prepared_schema_usage_in_txn`] を使う。
    pub fn recheck_prepared_schema_usage(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_prepared_schema_usage_snap(session, prepared, None)
    }

    /// [`Self::recheck_prepared_schema_usage`] の明示トランザクション対応版（Issue #3561）。表の権限検査と同じ
    /// 読み取り元で判定する: writer 取得前は `BEGIN` 時点のスナップショット（Issue #2403 の読み取り元の契約。
    /// 最新のカタログで判定する静的な `EXPLAIN`・`USING PLAN` は除く）、それ以外は最新の確定済みスナップショット。
    /// `BEGIN` 時点で判定したときは、最新の確定済み状態でも生存と USAGE を確かめる（両方の時点で満たすときだけ通す）。
    /// wire-server の Bind が、解決結果を使い回す分岐（`PreparedStatement::Parsed`）で呼ぶ
    /// （Parse は Parse の時点の USAGE だけを見る。その後の取り消しはここで反映する）。Describe(S) の同じ分岐は、
    /// 表の権限も判定する [`Self::recheck_prepared_privileges_for_describe_in_txn`] を使う。
    pub fn recheck_prepared_schema_usage_in_txn(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
    ) -> Result<(), SqlSurfaceError> {
        self.recheck_prepared_schema_usage_in_txn_at(
            session,
            txn,
            prepared,
            &super::AutocommitReadPoint::empty(),
        )
    }

    /// [`Self::recheck_prepared_schema_usage_in_txn`] の、自動コミットの共有スナップショット `point` を使う版
    /// （Issue #4302）。`BEGIN` 時点のスナップショットで判定しないときは `point` を読む。
    pub fn recheck_prepared_schema_usage_in_txn_at(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        prepared: &super::PreparedSql,
        point: &super::AutocommitReadPoint,
    ) -> Result<(), SqlSurfaceError> {
        let result = (|| {
            let points = AclPoints::of_statement(
                &prepared.dummy_parsed,
                Self::acl_source_in_txn(txn),
                Self::describe_snapshot(txn)?,
                Self::statement_snapshot_of(txn)?
                    .or(point.snapshot_for(txn))
                    .map_or(
                        crate::sql::privilege_gate::read::AclSource::Latest,
                        crate::sql::privilege_gate::read::AclSource::Snapshot,
                    ),
            );
            for acl_src in points.iter() {
                self.require_token_schema_usage(session, &prepared.tokens, acl_src)?;
            }
            Ok(())
        })();
        result.map_err(|e| self.scrub_error_in_txn(session, txn, e))
    }

    /// 準備済み文の USAGE と表の権限を、時点ごとに「生存 → USAGE → 表の権限」の順で判定する共通入口。
    /// - 前提: `points` は [`AclPoints::of_statement`] が選んだ時点。最新の状態は、判定の対象の主体なら呼び出し側が 1 回だけ
    ///   開いたスナップショットを渡す（USAGE と表の権限を同じ時点で判定する）
    /// - 戻り値: `target` の結果。USAGE の判定の後・表の権限の判定の前に 1 回だけ評価する（Bind の束縛）
    /// - エラー: `BEGIN` 時点の判定を終えてから最新の判定へ進む。どちらかを満たさなければ拒否する（fail-closed）
    pub(super) fn check_prepared_acl_by_point<P: std::borrow::Borrow<ParsedSql>>(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        points: AclPoints<'_>,
        target: impl FnOnce() -> Result<P, SqlSurfaceError>,
    ) -> Result<P, SqlSurfaceError> {
        use crate::sql::privilege_gate::read::AclSource as Src;
        let first = points.first();
        self.require_token_schema_usage(session, &prepared.tokens, first)?;
        let parsed = target()?;
        self.require_prepared_read_privileges_src(session, prepared, parsed.borrow(), first)?;
        // `BEGIN` 時点で判定した文は、最新でも重ねる。
        if let Some(then) = points.then() {
            self.require_token_schema_usage(session, &prepared.tokens, then)?;
            self.require_prepared_read_privileges_src(session, prepared, parsed.borrow(), then)?;
            // 行と列を `BEGIN` 時点から返す読み取りの文は、`BEGIN` 時点に在った relation が最新で作り直されて
            // いれば拒否する。最新の判定は最新の表に付いた権限を見るため、`BEGIN` 時点の表の権限の取り消し
            // （Issue #3561）を作り直しで覆い隠せてしまう（Issue #3576）。判定をすべて通した後に置くので、
            // 権限の無い主体には従来どおり `42501`・`42P01` が先に返る。
            if let (Src::Begin(begin), Src::Snapshot(latest)) = (first, then) {
                use crate::sql::privilege_gate::read::{classify, ReadRequirement};
                let judged = judged_sql(parsed.borrow());
                // `COPY TO` は読み取りの文の分類の外にあるので別に拾う。ACL を引かない主体の `COPY TO` は照合しない。
                let copy_target = match judged {
                    ParsedSql::Copy(vc) => match vc.statement() {
                        crate::sql::allowlist::CopyStatement::To(v)
                            if Principal::from_session(session).needs_acl_lookup() =>
                        {
                            Some(v.inner.table_name().to_string())
                        }
                        _ => None,
                    },
                    _ => None,
                };
                if copy_target.is_some()
                    || matches!(
                        classify(judged),
                        ReadRequirement::Select
                            | ReadRequirement::SelectPrecise
                            | ReadRequirement::SelectForUpdate
                    )
                {
                    let mut names = prepared_relation_names(prepared)?;
                    names.extend(copy_target.filter(|t| !names.contains(t)));
                    // テナントが無ければ、ACL を引く主体は照合せず拒否する。ACL を引かない主体は `EXECUTE` を照会しない。
                    let tenant = session.resolution_tenant();
                    if tenant.is_none() && Principal::from_session(session).needs_acl_lookup() {
                        return Err(SqlSurfaceError::InsufficientPrivilege);
                    }
                    crate::sql::privilege_gate::read::require_unchanged_definitions(
                        begin,
                        latest,
                        &names,
                        crate::sql::privilege_gate::read::StatementCaller {
                            tenant,
                            session,
                            tokens: &prepared.tokens,
                        },
                    )
                    .map_err(|e| match e {
                        // ACL を引かない主体（運用者・初期ロール）は、同一性の変化の応答のまま。
                        SqlSurfaceError::SerializationFailure
                            if !Principal::from_session(session).needs_acl_lookup() =>
                        {
                            relations_changed_error()
                        }
                        other => other,
                    })?;
                }
            } else if session.object_privileges_enforced() {
                // 判定の対象の主体には、開いた最新のスナップショットが必ず渡る。渡らなければ照合できないので拒否する。
                return Err(internal());
            }
        }
        Ok(parsed)
    }

    /// USAGE 再検査の本体。生存確認と全参照先の USAGE 判定を、`snap`（`None` なら参照先がある場合だけ
    /// ここで 1 つ開く最新の確定済みスナップショット）だけで行う。Bind（`bind_prepared_in_session_snap`）と
    /// Describe(S)（`describe_prepared_in_*`）は、表の権限検査・列の導出と同じ読み取り元を渡す（Issue #3561。
    /// 時点が分かれると、USAGE と SELECT が同時に有効だった時点が無くても列や行を返しうる）。
    /// Parse 後に SCHEMA が削除されていれば、権限拒否（`42501`）ではなく不在（`42P01`）として扱う
    /// （同じ読み取り元で見るため、並行 DROP SCHEMA で 42P01 が 42501 に化けない。Issue #3532）。
    /// 明示 Tx の複数の時点での判定は [`Self::check_prepared_acl_by_point`] が行う。
    pub(crate) fn recheck_prepared_schema_usage_snap(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        snap: Option<&redb::ReadTransaction>,
    ) -> Result<(), SqlSurfaceError> {
        if crate::sql::schema_privilege::acl_checked_principal(session).is_none() {
            return Ok(());
        }
        let Some(tenant) = session.resolution_tenant() else {
            return Ok(());
        };
        let refs = schema_refs(&prepared.tokens);
        if refs.is_empty() {
            return Ok(());
        }
        let own;
        let snap = match snap {
            Some(s) => s,
            None => {
                own = self.begin_read_txn()?;
                &own
            }
        };
        let ids: Vec<u64> = refs.iter().map(|(id, _)| *id).collect();
        self.check_schema_refs_in_txn(snap, tenant, session, &refs, &ids)?;
        Ok(())
    }

    /// `refs` の SCHEMA の生存と USAGE を 1 つのスナップショット `snap` で判定する（`recheck_prepared_schema_usage_snap`
    /// の 1 時点分）。Parse 後に DROP SCHEMA された場合は ACL 行も消えるため、USAGE 検査より先に生存を見て、
    /// 解決器経路と同じ undefined table（42P01）にする（42501 に化けさせない）。
    pub(super) fn check_schema_refs_in_txn<R: crate::storage::read_source::ReadSource>(
        &self,
        snap: &R,
        tenant: &str,
        session: &SessionState,
        refs: &[(u64, String)],
        ids: &[u64],
    ) -> Result<(), SqlSurfaceError> {
        let alive = crate::catalog::namespace::alive_schema_ids_in_txn(snap, tenant, ids)
            .map_err(crate::catalog::table_lookup_error)?;
        for (schema_id, rel) in refs {
            if !alive.contains(schema_id) {
                return Err(SqlSurfaceError::undefined_table(rel.clone()));
            }
            self.check_schema_usage_for_in_txn(snap, tenant, session, *schema_id)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_prepared_in_session_snap(
        &self,
        session: &SessionState,
        prepared: &super::PreparedSql,
        values: &[Option<Vec<u8>>],
        read_snap: Option<&redb::ReadTransaction>,
        // 名前解決の入力（共有 write txn を読み取り源にするときの `writer_src`・DDL 済みの Tx の重ね見の点照会の窓口
        // （Issue #3633）・USAGE の DDL だけの Tx の `acl_writer`（`COPY` の宛先の記録に使う解決器用の write txn）・DDL 済みの Tx の
        // `acl_src`（あれば USAGE・表の権限をこれだけで判定する。Issue #4040・#4343）。
        (writer_src, overlay_probe, acl_writer, acl_src): (
            Option<super::PathSnap<'_>>,
            Option<&dyn crate::sql::txn_overlay::NonTableProbe>,
            Option<&redb::WriteTransaction>,
            Option<crate::sql::privilege_gate::read::AclSource<'_>>,
        ),
        refresh: bool,
        // 自動コミットで共有する最新のスナップショット。`read_snap`（`BEGIN` 時点）が無いときだけ、再解決・束縛・
        // 最新側の権限判定が自前で開く代わりにこれを読む（Issue #4302）。
        shared: Option<&redb::ReadTransaction>,
    ) -> Result<ParsedSql, SqlSurfaceError> {
        let temp = session.temp_tables();
        match &prepared.route {
            PreparedRoute::Temp(store) => {
                let ParsedSql::SessionRouted(prepared_routed) = &prepared.dummy_parsed else {
                    return Err(internal());
                };
                prepared_routed.require_current(session)?;
                match session.temp_rows_arc() {
                    Some(current) if Arc::ptr_eq(&current, store) => {}
                    _ => return Err(internal()),
                }
                let inner = store.core()?.bind_prepared(prepared, values)?;
                if !is_routable(&inner) {
                    return Err(crate::sql::temp_catalog::temp_table_unsupported());
                }
                Ok(ParsedSql::SessionRouted(Box::new(SessionRoutedSql {
                    inner,
                    epoch: prepared_routed.epoch,
                    relations: prepared_routed.relations.clone(),
                    calls: prepared_routed.calls.clone(),
                    route: Route::Temp,
                    fresh: false,
                    path_epoch: None,
                    path_strict: false,
                    copy_pin: None,
                    rebound: None,
                })))
            }
            PreparedRoute::Plain => {
                crate::sql::temp_catalog::reject_public_names_temp(
                    &prepared.public_qualified,
                    temp,
                )?;
                // `COPY` は再解決（refresh）と宛先の記録（pin）を同じ読み取り源で行う。読み取り源が無い入口
                // （自動コミット）では、ここで 1 つ確定したスナップショットを両方に使い、2 回の照会の間に別接続が
                // 先行 path へ同名の表を作っても、検証した表と記録する表がずれないようにする（Issue #3197）。
                let own_snap = if read_snap.is_none()
                    && shared.is_none()
                    && matches!(prepared.dummy_parsed, ParsedSql::Copy(_))
                    && (session.search_path_may_hold_tenant_schema()
                        || session.search_path_hides_public())
                {
                    Some(self.begin_read_txn()?)
                } else {
                    None
                };
                // `BEGIN` 時点のスナップショットか（呼び出し元が渡した読み取り元。`COPY` 用に自前で開いた
                // 最新のスナップショットとは区別する。Issue #3561 の最新状態での USAGE の追加判定に使う）。
                let begin = read_snap;
                let read_snap = read_snap.or(shared).or(own_snap.as_ref());
                // Issue #3197: Parse 後に変わった path・カタログで解決し直す（解決が変わっていれば再 Parse した
                // 文を使う。以降の検査・束縛は解決後の文に対して行う）。
                // `refresh == false` は呼び出し元が解決済みの文を渡した入口（二重解決を避ける）。
                // 最新のカタログで判定する文（静的な `EXPLAIN`・`USING PLAN`）は、`BEGIN` の後でも最新のカタログで
                // 解決し直す（権限判定と同じ読み取り元。Issue #3561）。
                let refreshed = if refresh {
                    let path_src = writer_src.or_else(|| {
                        Self::acl_snapshot_for(&prepared.dummy_parsed, read_snap)
                            .or(shared)
                            .map(super::PathSnap::Read)
                    });
                    let points = AclPoints::of_statement(
                        &prepared.dummy_parsed,
                        acl_src,
                        begin,
                        shared.map_or(
                            crate::sql::privilege_gate::read::AclSource::Latest,
                            crate::sql::privilege_gate::read::AclSource::Snapshot,
                        ),
                    );
                    self.refresh_prepared_src(session, prepared, path_src, overlay_probe, points)?
                } else {
                    None
                };
                let prepared = refreshed.as_ref().unwrap_or(prepared);
                // `public` が見えない `search_path` では、Parse 後に変わった path でも一時表以外の
                // 未修飾名を `42P01` にする（TABLE-27・Issue #1715。既定の path では何もしない）。
                crate::sql::search_path::check_unqualified_refs(
                    session,
                    &prepared.tokens,
                    &prepared.qualified_positions,
                )?;
                // Issue #3561: SCHEMA の生存確認・USAGE と表の権限は、同じ読み取り元で判定する。
                // writer 取得前の明示 Tx は `BEGIN` 時点のスナップショット（`read_snap`。列・行の導出と同じ）で
                // 判定したうえで、ここで 1 回だけ開く最新の確定済みスナップショットでも同じ順（生存 → USAGE →
                // 表の権限）で判定し、両方の時点で満たすときだけ通す（`BEGIN` 後の取り消し・削除も拒否する）。
                // それ以外（自動コミット・writer 取得後）と最新のカタログで判定する文（静的な `EXPLAIN`・
                // `USING PLAN`）は、その最新のスナップショットだけで判定する。
                // 共有 write txn で判定する文は、その判定だけで通す（確定済みとの AND にしない。Issue #4040・#4343）。
                let latest_own;
                let latest = match shared.or(own_snap.as_ref()) {
                    None if session.object_privileges_enforced() && acl_src.is_none() => {
                        latest_own = self.begin_read_txn()?;
                        Some(&latest_own)
                    }
                    opened => opened,
                };
                let points = AclPoints::of_statement(
                    &prepared.dummy_parsed,
                    acl_src,
                    begin,
                    latest.map_or(
                        crate::sql::privilege_gate::read::AclSource::Latest,
                        crate::sql::privilege_gate::read::AclSource::Snapshot,
                    ),
                );
                // 時点ごとに生存 → USAGE → 束縛 → 表の権限（Issue #2234・K12・SQL-40。Parse 後の `REVOKE` を反映する）。
                // 束縛の失敗も同じ時点で判定する。再 parse が準備のときと違う本文を展開したら、その定義を文と一緒に運び、
                // ここと実行の直前で判定する。
                let parsed = self.check_prepared_acl_by_point(session, prepared, points, || {
                    let hits = crate::sql::temp_catalog::RelationHits::default();
                    self.bind_prepared_snap(prepared, values, read_snap, &hits)
                        .map(|b| b.into_parsed(temp))
                        .map_err(|e| {
                            let rebound = hits.expanded_views();
                            self.mask_failed_rebind(session, prepared, points, &rebound, e)
                        })
                })?;
                // 記録は、この後で作る包みへ移す。
                let (parsed, rebound) = match parsed {
                    ParsedSql::SessionRouted(r) => {
                        let SessionRoutedSql { inner, rebound, .. } = *r;
                        (inner, rebound)
                    }
                    other => (other, None),
                };
                // `COPY`（Issue #1760）は Execute で元 SQL を現在のカタログへ再解決する
                // （`begin_copy_temp`）ため、Bind 後に一時表が作成・削除されると宛先が永続表から
                // 一時表（または逆）へ化ける。一時カタログの世代つきで包み、Execute 前の
                // `require_current` で陳腐化を `0A000` として拒否させる（fail-closed）。
                if matches!(parsed, ParsedSql::Copy(_)) {
                    // Parse 後に同名の一時表が作られていれば、他の文と同じく Bind 時点で陳腐化として
                    // 拒否する（current と刻印して Execute で一時表へ化けさせない。fail-closed）。
                    if crate::sql::temp_catalog::tokens_reference_temp(&prepared.tokens, temp) {
                        return Err(crate::sql::temp_catalog::temp_statement_stale());
                    }
                    // Bind 時の宛先の解決結果も記録し、Execute で照合する（同じ世代のまま path 前方に
                    // 同名の関係が作られても宛先を化けさせない。Issue #3197）。
                    let ParsedSql::Copy(vc) = &parsed else {
                        return Err(internal());
                    };
                    let pin_src = match acl_writer {
                        Some(w) => Some(super::PathSnap::Writer(w)),
                        None => read_snap.map(super::PathSnap::Read),
                    };
                    let pin = self.copy_pin_for_sql(session, vc.sql(), pin_src, overlay_probe)?;
                    return Ok(ParsedSql::SessionRouted(Box::new(
                        SessionRoutedSql::persistent_guarded(parsed, temp)
                            .stamped_with_path_for_copy(session)
                            .with_copy_pin(pin),
                    )));
                }
                // `DROP INDEX <名前>` は一時表の名前トークンが現れない。準備後に同名の一時索引が
                // 作られていれば、通常の Parse（`route_drop_index`）なら一時索引に当たるため、
                // 永続の索引を黙って削除せず陳腐化として拒否する（fail-closed）。
                if let (ParsedSql::DropIndex(stmt), Some(store)) =
                    (&parsed, session.temp_rows_arc())
                {
                    let is_temp_index = store
                        .core()?
                        .storage
                        .index_exists(stmt.name())
                        .map_err(|_| internal())?;
                    if is_temp_index {
                        return Err(crate::sql::temp_catalog::temp_statement_stale());
                    }
                }
                if temp.is_empty() || is_session_exempt(&parsed) {
                    if prepared.public_qualified.is_empty()
                        && !session.search_path_hides_public()
                        && rebound.is_none()
                    {
                        return Ok(parsed);
                    }
                    // `public.` 修飾つきの文は、実行までに同名の一時表が作られても一時表へ
                    // 化けないよう世代を持たせる（Execute の粗いゲートが検査する）。`public` が
                    // 見えない `search_path` では、path の世代も刻む（Bind 後の `SET search_path` で
                    // 陳腐化した文を実行しない。TABLE-27・Issue #1715）。
                    return Ok(ParsedSql::SessionRouted(Box::new(
                        SessionRoutedSql::persistent_guarded(parsed, temp)
                            .stamped_with_path(session)
                            .with_rebound(rebound),
                    )));
                }
                if crate::sql::temp_catalog::tokens_reference_temp(&prepared.tokens, temp) {
                    return Err(crate::sql::temp_catalog::temp_statement_stale());
                }
                Ok(ParsedSql::SessionRouted(Box::new(
                    SessionRoutedSql::persistent(parsed, temp)
                        .stamped_with_path(session)
                        .with_rebound(rebound),
                )))
            }
        }
    }

    /// `COPY` の元 SQL を現在の `search_path`・カタログで解決した宛先（書き換え）を返す（Issue #3197）。
    /// 字句解析に失敗する入力は検証済みのはずだが、失敗時は固定の陳腐化として拒否する（fail-closed）。
    /// path 解決が不要（`search_path` が公開側のみ）なら宛先照会を省略して空の記録を返し、テナント未束縛でも
    /// 従来の Bind 契約を保つ。解決が必要なのにテナント未束縛なら Execute と同じ `search_path_stale`（`0A000`）。
    fn copy_pin_for_sql(
        &self,
        session: &SessionState,
        sql: &str,
        read_snap: Option<super::PathSnap<'_>>,
        overlay_probe: Option<&dyn crate::sql::txn_overlay::NonTableProbe>,
    ) -> Result<Vec<(usize, crate::sql::lexer::Token)>, SqlSurfaceError> {
        if !(session.search_path_may_hold_tenant_schema() || session.search_path_hides_public()) {
            return Ok(Vec::new());
        }
        let tenant = session.resolution_tenant().ok_or_else(search_path_stale)?;
        let tokens = crate::sql::lexer::tokenize_marked(sql).map_err(|_| search_path_stale())?;
        self.copy_path_rewrites_src(tenant, session, &tokens, read_snap, overlay_probe)
    }

    /// Execute 直前に、`COPY` の宛先が Bind 時と同じ関係へ解決されることを確かめる（Issue #3197）。
    /// 包み（[`SessionRoutedSql`]）が宛先を記録していない文は何もしない。違えば固定文言の `0A000`。
    /// wire-server の `COPY` 委譲経路が `require_session_current` の直後に呼ぶ。
    pub fn require_copy_target_current(
        &self,
        session: &SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        parsed: &ParsedSql,
    ) -> Result<(), SqlSurfaceError> {
        let ParsedSql::SessionRouted(routed) = parsed else {
            return Ok(());
        };
        let (Some(pin), ParsedSql::Copy(vc)) = (routed.copy_pin.as_ref(), routed.inner()) else {
            return Ok(());
        };
        let snap = match Self::schema_usage_writer(txn)? {
            Some(w) => Some(super::PathSnap::Writer(w)),
            None => Self::describe_snapshot(txn)?.map(super::PathSnap::Read),
        };
        if self.copy_pin_for_sql(
            session,
            vc.sql(),
            snap,
            crate::sql::txn_overlay::probe_of(txn),
        )? == *pin
        {
            Ok(())
        } else {
            Err(search_path_stale())
        }
    }

    /// [`Self::require_copy_target_current`] で照合した宛先を、直後の `COPY` 開始へ渡すためセッションに置く
    /// （Issue #3197）。`COPY` 開始（`begin_copy_in_txn_armed`）は再解決せずこの宛先を適用するので、照合から開始までの
    /// 間に先行 path へ同名の表が作られても、検証した関係とは別の表へ `COPY` されない。記録の無い文は何も置かない。
    /// 呼び出し元は `COPY` 開始まで進まなかった場合に [`SessionState::clear_copy_target_pin`] で破棄する。
    pub fn arm_copy_target(
        &self,
        session: &mut SessionState,
        txn: &crate::sql::transaction::SessionTransaction<'_>,
        parsed: &ParsedSql,
        prepared: Option<&super::PreparedSql>,
    ) -> Result<(), SqlSurfaceError> {
        // Issue #3723（SQL-80 のポインタ。簡易クエリは #3550）: DDL を積んだ Tx の拡張クエリの `COPY` は、portal の
        // Bind 時の版（`prepared`）を現在の Tx の版と照合し、通常の文と同じゲート（版の食い違い・束縛ロール・SCHEMA 配下の
        // 関係の作成）の後に、簡易クエリと同じ範囲（`check_post_ddl_copy`）だけ受理する。準備済み文を持たない portal は
        // DDL 済みの Tx では拒否する（fail-closed）。`dropped` の Tx も同じ範囲で受理する（Issue #4046）。呼び出し元（`extended_query::execute_portal`）は失敗を Tx の中断として扱う。
        let is_copy = matches!(parsed.peel_session_route(), ParsedSql::Copy(_));
        // 失敗した Tx の `COPY` は、版・宛先の照合・pin の設定を含めて判定を丸ごと省く（`execute_prepared_in_txn_unscrubbed`
        // と同じ順序）。`Failed` では `catalog_view()` が空・`has_ddl()` が偽になり、Bind 時の版や宛先が確定済みカタログとの
        // 比較で食い違って見え、`25P02` より先に `0A000`・`42P01` が返ってしまう。省いても受理はせず（pin を置かない）、
        // 後段の `begin_copy*` が `Failed` を簡易クエリと同じ `25P02` で拒否する（fail-closed）。
        if is_copy && txn.status() == crate::sql::transaction::TransactionStatus::Failed {
            session.clear_copy_target_pin();
            return Ok(());
        }
        if is_copy {
            super::txn_ddl::check_prepared_portal_after_ddl(session, txn, prepared, parsed)?;
            super::txn_ddl::check_post_ddl_copy(
                txn,
                super::txn_ddl::CopyTarget::of_parsed(parsed),
            )?;
            // `dropped` は簡易クエリ（#3773・#3774）と同じ範囲で拡張クエリも受理する（Issue #4046）。宛先の再解決は
            // 下の重ね見の区間で write txn を読み、確定済みカタログへ落とさない（消した関係は `42P01`）。
        }
        // 宛先の再計算は、Bind 時の記録と同じ読み取り源（DDL 済みの Tx では write txn 上の重ね見）で行う。重ね見の無い
        // 区間で引くと、同じ Tx で作った表が見えず Bind 時と食い違う（偽の `0A000`・`42P01`）。張れなければ拒否する。
        let _overlay = if is_copy && txn.has_ddl() {
            crate::sql::txn_overlay::TxnCatalogOverlayScope::enter_for_prepared(
                &self.storage,
                txn,
                session,
                prepared.and_then(|p| p.base_tokens()),
            )?
        } else {
            None
        };
        self.require_copy_target_current(session, txn, parsed)?;
        session.clear_copy_target_pin();
        if let ParsedSql::SessionRouted(routed) = parsed {
            if let (Some(pin), ParsedSql::Copy(vc)) = (routed.copy_pin.as_ref(), routed.inner()) {
                session.arm_copy_target_pin(crate::sql::mode::CopyTargetPin {
                    sql: vc.sql().to_owned(),
                    rewrites: pin.clone(),
                });
            }
        }
        Ok(())
    }

    /// 振り分け済みの文の前提（世代・テナント）を確かめ、一時表ストアを返す。
    fn temp_store_for(
        &self,
        ctx: &PolicyContext,
        session: &SessionState,
        routed: &SessionRoutedSql,
    ) -> Result<Arc<TempRowStore>, SqlSurfaceError> {
        if !routed.is_current(session.temp_tables()) {
            return Err(crate::sql::temp_catalog::temp_statement_stale());
        }
        let store = session.temp_rows_arc().ok_or_else(internal)?;
        store.check_tenant(ctx.tenant_id())?;
        Ok(store)
    }

    /// 自動コミットでの一時表の文の実行（`execute_parsed_statement` の `SessionRouted` 腕）。
    pub(super) fn execute_temp_routed_autocommit(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        routed: &SessionRoutedSql,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let store = self.temp_store_for(ctx, session, routed)?;
        let core = store.core()?;
        // 一時表の採番つき走査の `EXPLAIN` は未対応（一時コアには SEQUENCE が無い）。
        if Self::explained_sequence_scan(session, routed.inner()).is_some() {
            return Err(crate::sql::sequence_scan::unsupported());
        }
        let inner = routed.inner();
        match inner {
            ParsedSql::CreateIndex(stmt) => {
                // `IF NOT EXISTS` で既存索引に当たる no-op を区別する（戻す対象は今回作った索引だけ）。
                let existed = core
                    .storage
                    .relation_name_exists(stmt.name())
                    .map_err(|_| internal())?;
                // 新規の索引だけセッション内 OID を払い出す（枯渇は索引を作る前に `54000`）。
                // 列だけの一意索引は同名の UNIQUE 制約へ展開されるため、制約用の OID も事前に確保する。
                let expands_to_constraint = stmt.is_unique()
                    && stmt.predicate().is_none()
                    && stmt.expression_keys().iter().all(Option::is_none);
                if !existed && !session.temp_tables().has_table(&stmt.table) {
                    return Err(internal());
                }
                let mut index_oid = if existed {
                    None
                } else {
                    let n = if expands_to_constraint { 2 } else { 1 };
                    Some(session.temp_tables().oid_allocator().reserve(n)?)
                };
                let outcome = crate::sql::ddl::execute_create_index(
                    &core.storage,
                    ctx,
                    stmt,
                    core.schema_limits.object_counts(),
                )?;
                // 確定後に容量上限を検査し、超過なら今回作った索引を戻して `54000`（DDL も上限を
                // 迂回させない）。既存索引への no-op 成功では何も戻さない。
                if !existed {
                    if let Err(e) = store.enforce_budget_after_ddl() {
                        let _ = core.storage.drop_index(stmt.name());
                        return Err(e);
                    }
                }
                if let Some(block) = index_oid.as_mut() {
                    let oid = block.take()?;
                    let constraint_oid = if expands_to_constraint {
                        Some(block.take()?)
                    } else {
                        None
                    };
                    session.temp_tables_mut().attach_index_oid(
                        &stmt.table,
                        stmt.name(),
                        oid,
                        constraint_oid,
                    )?;
                }
                session.temp_tables_mut().bump_epoch()?;
                Ok(crate::sql::SqlOutcome::CreateIndex(outcome))
            }
            ParsedSql::DropIndex(stmt) => {
                let outcome = crate::sql::ddl::execute_drop_index(&core.storage, stmt)?;
                session.temp_tables_mut().detach_index_oid(stmt.name());
                session.temp_tables_mut().bump_epoch()?;
                Ok(crate::sql::SqlOutcome::DropIndex(outcome))
            }
            // SQL-38・Issue #1957: 行ロック句付き SELECT は一時表の行ロック句は未対応のゲート（ロックを取らずに
            // 素の SELECT として実行しない）。
            ParsedSql::LockingSelect(_) => Err(super::row_lock_not_supported()),
            // 値は SCHEMA を持つ永続側（`self`）で解決する（一時コアの storage は一時 DB）。
            ParsedSql::Statement(stmt) => self.run_with_schema_fn(ctx, session, None, stmt, |s| {
                core.execute_validated_in_session(ctx, s, stmt.clone())
            }),
            // Issue #2059: 一時表に対する `EXPLAIN (FORMAT JSON)`。中身の `EXPLAIN` を実行し、
            // 内部キーを表示名へ戻した後で JSON へ変換する（永続側の `ExplainJson` と同じ順序）。
            ParsedSql::ExplainJson(json_inner) => match json_inner.as_ref() {
                ParsedSql::Statement(stmt @ Statement::Explain(_)) => {
                    let outcome = self.run_with_schema_fn(ctx, session, None, stmt, |s| {
                        core.execute_validated_in_session(ctx, s, stmt.clone())
                    })?;
                    crate::sql::explain_json::outcome_to_json(core.scrub_outcome(ctx, outcome))
                }
                _ => Err(internal()),
            },
            _ if is_write(inner) => {
                let gated = store.begin_write()?;
                // `Err` を返すと `gated` が drop され abort する（部分書き込みを残さない）。
                let outcome = core.temp_dispatch(ctx, session, &gated, inner)?;
                store.enforce_budget(&gated)?;
                store.commit(gated)?;
                Ok(outcome)
            }
            _ => Err(internal()),
        }
    }

    /// 明示・暗黙トランザクション内での一時表の文の実行（`execute_in_active_txn` の `SessionRouted` 腕）。
    pub(super) fn execute_temp_routed_in_txn<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &mut SessionTransaction<'e>,
        routed: &SessionRoutedSql,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        // 一時表の採番つき走査の `EXPLAIN` は未対応（一時コアには SEQUENCE が無い）。
        if Self::explained_sequence_scan(session, routed.inner()).is_some() {
            return Err(crate::sql::sequence_scan::unsupported());
        }
        let inner = routed.inner();
        if matches!(inner, ParsedSql::CreateIndex(_) | ParsedSql::DropIndex(_)) {
            // 永続側の DDL と同じく、明示トランザクション内の DDL は対象外。
            return Err(SqlSurfaceError::transaction_feature_not_supported(
                "this statement is not supported inside an explicit transaction",
            ));
        }
        let store = self.temp_store_for(ctx, session, routed)?;
        let core = store.core()?;
        txn.ensure_temp_txn(&store)?;
        // 採番つきの走査は永続側の Tx も使う。一時表の読み取りだけを走査側で読み取り集合から外す。
        if let ParsedSql::Statement(Statement::Scan(v)) = inner {
            if crate::sql::sequence_scan::scan_calls_sequence(v, session.udfs()) {
                return self.execute_scan_with_sequences(ctx, session, txn, v, Some(&store));
            }
        }
        // 一時表はセッションローカルで他セッションの commit の影響を受けないため、この区間の読み取りは
        // 明示トランザクションの読み取り集合へ記録しない（TABLE-44・SQL-38・Issue #2404）。
        let _read_set_suspend = crate::sql::read_set::SuspendGuard::enter();
        let gated = txn.temp_write_txn().ok_or_else(internal)?;
        // `EXPLAIN (FORMAT JSON)` も中身の文で解決の時期を決める。
        let read = match inner {
            ParsedSql::ExplainJson(json_inner) => json_inner.as_ref(),
            other => other,
        };
        let outcome = match read {
            // 値は SCHEMA を持つ永続側の Tx で解決する。
            ParsedSql::Statement(stmt) => {
                let writer = Self::schema_fn_writer(txn)?;
                self.run_with_schema_fn(ctx, session, writer, stmt, |s| {
                    core.temp_dispatch(ctx, s, gated, inner)
                })?
            }
            _ => core.temp_dispatch(ctx, session, gated, inner)?,
        };
        if is_write(inner) {
            store.enforce_budget(gated)?;
        }
        Ok(outcome)
    }

    /// 採番つき走査が参照する一時表のスキーマ（開いた一時 Tx の上で読む）。
    pub(super) fn temp_scan_schema(
        txn: &SessionTransaction<'_>,
        store: &TempRowStore,
        table_name: &str,
    ) -> Result<crate::catalog::TableSchema, SqlSurfaceError> {
        // 一時表の列定義の参照は読み取り集合へ記録しない（同名の永続表と区別できないため）。
        let _read_set_suspend = crate::sql::read_set::SuspendGuard::enter();
        let gated = txn.temp_write_txn().ok_or_else(internal)?;
        store
            .core()?
            .describe_table_schema(None, Some(gated), table_name)
    }

    /// 採番項目を除いた一時表の走査を一時コアで実行する。`current_schema` 系は永続側（`self`）の
    /// Tx の値で解決する。一時表の読み取りは読み取り集合へ記録しない。
    pub(super) fn scan_temp_for_sequences<'e>(
        &'e self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        txn: &SessionTransaction<'e>,
        store: &TempRowStore,
        scan: crate::sql::allowlist::ValidatedScan,
    ) -> Result<crate::sql::exec::QueryResult, SqlSurfaceError> {
        let _read_set_suspend = crate::sql::read_set::SuspendGuard::enter();
        let core = store.core()?;
        let gated = txn.temp_write_txn().ok_or_else(internal)?;
        let statement = Statement::Scan(scan);
        let parsed = ParsedSql::Statement(statement.clone());
        let writer = Self::schema_fn_writer(txn)?;
        let outcome = self.run_with_schema_fn(ctx, session, writer, &statement, |s| {
            core.temp_dispatch(ctx, s, gated, &parsed)
        })?;
        match outcome {
            crate::sql::SqlOutcome::Query(result) => Ok(result),
            _ => Err(internal()),
        }
    }

    /// Describe（結果列メタデータの導出）。一時コアの導出本体へ委譲する。
    pub(super) fn describe_temp_routed(
        &self,
        session: &SessionState,
        routed: &SessionRoutedSql,
        skip_vector_literal_validation: &crate::sql::parser::LiteralSkip,
        dummy_equality_flags: &[bool],
        limits: &crate::result_limits::ResultLimits,
    ) -> Result<Option<Vec<crate::sql::exec::ColumnMeta>>, SqlSurfaceError> {
        if !routed.is_current(session.temp_tables()) {
            return Err(crate::sql::temp_catalog::temp_statement_stale());
        }
        let store = session.temp_rows_arc().ok_or_else(internal)?;
        store.core()?.describe_parsed_in_session_impl(
            session,
            routed.inner(),
            skip_vector_literal_validation,
            dummy_equality_flags,
            limits,
        )
    }

    /// 一時コア（`self`）で、開いている一時の書き込みトランザクション `gated` の上に 1 文を
    /// 実行する。`self.storage` は一時 DB のため、フォーム関数（永続表と共通）が引くスキーマ・
    /// 行・索引・世代はすべて一時 DB のものになる。commit／abort は呼び出し元が行う。
    /// 時刻関数のスコープは呼び出し元（`execute_parsed_statement`／`execute_in_active_txn`）が
    /// 文頭で張り済み（`SessionRouted` の中身を見て決める）。
    fn temp_dispatch(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        gated: &GatedWriteTxn,
        inner: &ParsedSql,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let write_txn: &redb::WriteTransaction = gated;
        let target = crate::tenant::WriteTarget::InTxn(write_txn);
        // 外側（永続コア）が張った SEQUENCE の採番文脈を一時表の書き込みへ持ち込まない
        // （一時 DB は永続の SEQUENCE を解決できず、カーソルを一時 DB へ書いてしまうため。TABLE-24）。
        let _no_sequence_scope = crate::sql::sequence_scope::SequenceScope::suspend();
        match inner {
            ParsedSql::Insert(stmt) => {
                let lookup = InsertSchemaLookup::new(&self.storage);
                if stmt.returning.is_some() {
                    Ok(crate::sql::SqlOutcome::Returning(
                        self.execute_insert_returning_form(
                            target,
                            ctx,
                            stmt,
                            &lookup,
                            session.udfs(),
                        )?,
                    ))
                } else {
                    Ok(crate::sql::SqlOutcome::Insert(
                        self.execute_insert_form(target, ctx, stmt, &lookup)?,
                    ))
                }
            }
            ParsedSql::Delete(DeleteStatement::SingleRow(v)) => {
                if v.returning.is_some() {
                    Ok(crate::sql::SqlOutcome::Returning(
                        self.execute_delete_returning_form(target, ctx, v, session.udfs())?,
                    ))
                } else {
                    Ok(crate::sql::SqlOutcome::Delete(
                        self.execute_delete_form(target, ctx, v)?,
                    ))
                }
            }
            ParsedSql::Delete(DeleteStatement::Predicate(v)) => {
                if v.returning().is_some() {
                    Ok(crate::sql::SqlOutcome::Returning(
                        self.execute_predicate_delete_returning_form(target, ctx, session, v)?,
                    ))
                } else {
                    Ok(crate::sql::SqlOutcome::Delete(
                        self.execute_predicate_delete_form(target, ctx, session, v)?,
                    ))
                }
            }
            ParsedSql::Update(stmt) => {
                let has_returning = match stmt {
                    ValidatedUpdateForm::Single(v) => v.returning.is_some(),
                    ValidatedUpdateForm::Predicate(v) => v.returning().is_some(),
                };
                if has_returning {
                    Ok(crate::sql::SqlOutcome::Returning(
                        self.execute_update_returning_form(target, ctx, session, stmt)?,
                    ))
                } else {
                    Ok(crate::sql::SqlOutcome::Update(
                        self.execute_predicate_update_form(target, ctx, session, stmt)?,
                    ))
                }
            }
            // Issue #3292: 一時表だけの結合 DML。一時コアが自分の一時 DB で計画し、同じ gated txn で実行する
            // （一時コアは台帳なし。総バイト数の上限は呼び出し元の `enforce_budget` が判定する）。
            ParsedSql::UpdateFrom(stmt) => self.execute_update_from_on(target, ctx, session, stmt),
            ParsedSql::DeleteUsing(stmt) => {
                self.execute_delete_using_on(target, ctx, session, stmt)
            }
            ParsedSql::Truncate(stmt) => {
                // SQL-40・Issue #1968: CASCADE の連鎖後の最終集合を write txn 内で再判定する。
                let privilege_recheck =
                    crate::sql::privilege_gate::write::RelationPrivilegeRecheck::for_session(
                        session,
                        ctx.tenant_id(),
                        crate::catalog::privilege::PRIV_TRUNCATE,
                    );
                Ok(crate::sql::SqlOutcome::Truncate(
                    crate::sql::exec::execute_truncate_in(
                        target,
                        ctx,
                        stmt,
                        self.ledger_mode,
                        Some(&self.trigger_runtime.bind(self)),
                        privilege_recheck.as_ref(),
                    )?,
                ))
            }
            // 読み取り系は開いている書き込みトランザクションを読み取り源にする（自トランザクションの
            // 未 commit の変更を読める。キャッシュは使われない brute-force 経路）。
            ParsedSql::LockingSelect(_) => Err(super::row_lock_not_supported()),
            // Issue #2059: 中身の `EXPLAIN` を同じ書き込みトランザクションで実行し、scrub の後で JSON 化する。
            ParsedSql::ExplainJson(json_inner) => {
                let outcome = self.temp_dispatch(ctx, session, gated, json_inner)?;
                crate::sql::explain_json::outcome_to_json(self.scrub_outcome(ctx, outcome))
            }
            ParsedSql::Statement(stmt) => match stmt {
                Statement::Select(v) if v.using_plan().is_some() => {
                    self.execute_validated_with_dict(ctx, session, stmt.clone(), Some(write_txn))
                }
                Statement::Explain(_) => {
                    self.execute_validated_with_dict(ctx, session, stmt.clone(), Some(write_txn))
                }
                Statement::Select(_)
                | Statement::Aggregate(_)
                | Statement::Scan(_)
                | Statement::SetOperation(_)
                | Statement::Join(_) => {
                    self.execute_read_statement(ctx, session, stmt.clone(), write_txn)
                }
                _ => Err(internal()),
            },
            _ => Err(internal()),
        }
    }
}

/// Bind 時点で文が直接参照した relation の同一性（[`EngineCore::prepared_relation_identity_in_txn`]）。
/// wire-server は portal ごとに保持して Execute 前に照合するだけで、中身は読まない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedRelationIdentity {
    ids: Vec<(String, crate::catalog::privilege::RelationIdentity)>,
    /// `ids` と同じスナップショットで引いた定義の版。Bind の内側の照合（Issue #3576）と、
    /// Execute の照合のビュー・matview の要素（Issue #4299）が使う。
    revisions: Vec<(String, u64)>,
}

impl PreparedRelationIdentity {
    /// Execute の照合。`ids` の一致に加え、ビュー・matview の要素だけ定義の版も求める（表は求めない）。
    /// 版は両側に在って一致する場合だけ通す（欠落は None 同士でも不一致。fail-closed）。
    fn matches_for_execute(&self, expected: &Self) -> bool {
        if self.ids != expected.ids {
            return false;
        }
        expected.ids.iter().all(|(name, id)| {
            use crate::catalog::privilege::RelationIdentity as R;
            if !matches!(id, R::View(_) | R::MaterializedView(_)) {
                return true;
            }
            let rev = |r: &Self| r.revisions.iter().find(|(n, _)| n == name).map(|(_, v)| *v);
            matches!((rev(self), rev(expected)), (Some(a), Some(b)) if a == b)
        })
    }

    /// 保持している量の見積り（名前・定義のバイト数・版。portal の接続単位の保持量へ算入する）。
    pub fn retained_bytes(&self) -> usize {
        let ids = self.ids.iter().fold(0usize, |acc, (n, id)| {
            acc.saturating_add(n.len())
                .saturating_add(id.retained_bytes())
        });
        self.revisions.iter().fold(ids, |acc, (n, _)| {
            acc.saturating_add(n.len())
                .saturating_add(crate::catalog::relation_revision::RELATION_REVISION_RETAINED_BYTES)
        })
    }
}

/// portal の照合が失敗したときの固定文言の `0A000`（名前・版・他テナントの情報を含めない）。
fn relations_changed_error() -> SqlSurfaceError {
    SqlSurfaceError::feature_not_supported(
        "the relations referenced by this portal changed since it was bound",
    )
}

/// 準備済み文が直接参照する relation 名（トークン列の解決結果と解析が直接解決した名前。重複なし）。
/// 件数は [`MAX_READ_RELATION_REFS`] 以内（超過は `54000`）。
fn prepared_relation_names(prepared: &super::PreparedSql) -> Result<Vec<String>, SqlSurfaceError> {
    let mut names: Vec<String> = Vec::new();
    for n in crate::sql::search_path::resolved_relation_ref_names(&prepared.tokens) {
        if !names.contains(&n) {
            names.push(n);
        }
        if names.len() > crate::sql::privilege_gate::read::MAX_READ_RELATION_REFS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many relation references",
            ));
        }
    }
    // 収集器の取りこぼしに依存しないよう、解析が直接解決した名前も取る。
    for n in prepared.parsed_relations.iter() {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod identity_error_tests {
    use super::*;

    fn identity(
        ids: Vec<(&str, crate::catalog::privilege::RelationIdentity)>,
        revisions: Vec<(&str, u64)>,
    ) -> PreparedRelationIdentity {
        PreparedRelationIdentity {
            ids: ids.into_iter().map(|(n, i)| (n.to_string(), i)).collect(),
            revisions: revisions
                .into_iter()
                .map(|(n, v)| (n.to_string(), v))
                .collect(),
        }
    }

    /// Execute の照合: ids が同じで版だけが違うとき、ビュー・matview は不一致、表は一致（表の版は比べない）。
    // intentional: docs/design/schema-tenant-namespace.md
    // 根拠の節: 同じ名前の作り直し（Issue #3576）。作り直されたビューは別のビューとして固定文言の 0A000 で拒否する
    #[test]
    fn matches_for_execute_compares_revisions_only_for_views() {
        use crate::catalog::privilege::RelationIdentity as R;
        let body = || b"def".to_vec();
        for (id, same_rev_matches_other) in [
            (R::View(body()), false),
            (R::MaterializedView(body()), false),
            (R::Table, true),
        ] {
            let a = identity(vec![("r", id.clone())], vec![("r", 1)]);
            let b = identity(vec![("r", id.clone())], vec![("r", 2)]);
            assert!(a.matches_for_execute(&a), "{id:?} same revision");
            assert_eq!(
                a.matches_for_execute(&b),
                same_rev_matches_other,
                "{id:?} differing revision"
            );
            // 版が片側に無い場合も、ビュー・matview は不一致（fail-closed）。
            let none = identity(vec![("r", id.clone())], vec![]);
            assert_eq!(none.matches_for_execute(&a), same_rev_matches_other);
            assert_eq!(a.matches_for_execute(&none), same_rev_matches_other);
            // 両側とも版が無い場合（None 同士）もビュー・matview は不一致。
            assert_eq!(none.matches_for_execute(&none), same_rev_matches_other);
        }
        // ids が違えば版が同じでも不一致。
        let a = identity(vec![("r", R::View(b"x".to_vec()))], vec![("r", 1)]);
        let b = identity(vec![("r", R::View(b"y".to_vec()))], vec![("r", 1)]);
        assert!(!a.matches_for_execute(&b));
    }

    #[test]
    fn identity_limit_errors_are_54000_not_internal() {
        let e = identity_lookup_error(crate::catalog::CatalogError::ViewLimitExceeded(
            "x".to_string(),
        ));
        assert_eq!(e.wire_code(), "54000");
    }
}
