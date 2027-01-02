//! 解析が失敗した文の権限の判定（SQL-40 ポインタ）。拡張クエリの Parse・再解決・Bind、簡易クエリの解析
//! （`parse_tokens_gated`。PL/pgSQL の本体の文も通る）、簡易クエリの `COPY` の検証が呼ぶ。
//!
//! 参照する relation のどれかに権限を 1 つも持たない主体には、誤りの種類に依らない固定の `42501` を返す。
//! 文の種類・必要な権限・列名は判定しない。ビューは、本文が読む物への所有者の権限も同じ基準で判定する（Issue #4693）。
//! 判定順は `search_path` の参照ゲート → SCHEMA の USAGE → relation の権限 → ビューの本文の権限 → 元の誤り。relation の収集は
//! 成功時のゲートと同じ [`gate_targets`] を使う。成功した文はここを通らない。
//!
//! 同じ Tx で作った relation が ACL の読み取り元に無い場合は、成功した文のゲートと同じ `42P01` を返す。

use std::cell::Cell;

use super::acl_points::AclPoints;
use super::plpgsql_validate::BodyNames;
use super::{temp_route, EngineCore, PreparedSql};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::lexer::Token;
use crate::sql::mode::SessionState;
use crate::sql::privilege_gate::read::{
    gate_targets, gate_targets_of, relation_grant_absences, require_any_on_view_bodies, AclSource,
    GateTargets, ParsedScope, MAX_READ_RELATION_REFS,
};
use crate::sql::privilege_gate::Principal;
use crate::sql::temp_catalog::ExpandedView;

/// 名前解決を終えた後に失敗した解析の記録。
pub(crate) struct FailedParse {
    /// 名前解決済みのトークン列。
    pub(crate) tokens: Vec<Token>,
    /// 解析が失敗するまでに直接解決した relation。
    pub(crate) recorded: Vec<String>,
    /// 解析が失敗するまでに展開したビューの定義（内側のビューを含む）。
    pub(crate) expanded: Vec<ExpandedView>,
    /// `$n` の型の推論が列の型を引いた名前（実在しない名前も含む）。誤りがこの表の型で変わりうる。
    pub(crate) inferred: Vec<String>,
    /// 関係のカタログを 1 度も引かずに失敗したか。真なら、元の誤りは文の字句だけで決まる。
    pub(crate) text_only: bool,
    /// `search_path` の解決・参照ゲートの誤り（権限の判定より先に返す）。
    pub(crate) path_error: Option<SqlSurfaceError>,
    /// 名前の解決が、解決した SCHEMA の USAGE を判定し終えているか（簡易クエリ・`COPY`）。拡張クエリの Parse は判定しない。
    pub(crate) usage_resolved: bool,
}

impl FailedParse {
    /// 解析には成功し、その後の形の検査で拒否する文の記録。
    pub(super) fn of_rejected(prepared: &PreparedSql) -> Self {
        Self {
            tokens: prepared.tokens.to_vec(),
            recorded: prepared.parsed_relations.to_vec(),
            expanded: prepared.expanded_views.to_vec(),
            inferred: Vec::new(),
            text_only: false,
            path_error: None,
            usage_resolved: false,
        }
    }
}

/// 解析の 1 回分の観測（呼び出し側が持ち、解析の入口が書く）。
#[derive(Default)]
pub(crate) struct ParseTrace {
    /// 名前解決・参照ゲートの判定まで到達したか。
    pub(crate) reached: Cell<bool>,
    /// 名前解決の後に失敗したときだけ `Some`。名前解決の段で失敗した解析は元の誤りのままにする。
    pub(crate) failed: Cell<Option<FailedParse>>,
}

/// この主体の解析の失敗に権限の判定が要るか（トークン列の複製を省くための事前判定）。
pub(crate) fn needs_failed_parse_check(session: &SessionState) -> bool {
    Principal::from_session(session).needs_acl_lookup()
        || crate::sql::schema_privilege::acl_checked_principal(session).is_some()
}

/// 資源の上限（`54xxx`）の誤りか。同じ `54000` でも、Tx の時間の上限は文の中断として扱う（[`is_interrupt`]）。
pub(super) fn is_resource_limit(e: &SqlSurfaceError) -> bool {
    e.wire_code().starts_with("54") && !is_interrupt(e)
}

/// 文の中断（取り消し・期限の `57014`、Tx の時間の上限の `54000`）か。文の誤りではないので、判定を続けずそのまま返す。
fn is_interrupt(e: &SqlSurfaceError) -> bool {
    matches!(e, SqlSurfaceError::QueryCanceled { .. })
}

/// 権限の判定で決まった拒否か。元の参照先などで判定し直さず、そのまま返す。
fn is_denial(e: &SqlSurfaceError) -> bool {
    e.wire_code() == "42501"
}

impl EngineCore {
    /// 失敗した Parse の誤りを、権限の無い主体には固定の `42501` に置き換える。
    /// 判定できない読み取りの失敗はその誤りを返す（元の型の誤りへは戻さない。fail-closed）。
    pub(super) fn mask_failed_parse(
        &self,
        session: &SessionState,
        trace: &ParseTrace,
        points: AclPoints<'_>,
        original: SqlSurfaceError,
    ) -> SqlSurfaceError {
        match trace.failed.take() {
            Some(failed) => self.mask_failed_statement(
                session,
                session.resolution_tenant(),
                failed,
                points,
                original,
            ),
            None => original,
        }
    }

    /// [`Self::mask_failed_parse`] の本体。`tenant` は名前を解決したテナント（未束縛なら判定しない）。
    pub(super) fn mask_failed_statement(
        &self,
        session: &SessionState,
        tenant: Option<&str>,
        mut failed: FailedParse,
        points: AclPoints<'_>,
        original: SqlSurfaceError,
    ) -> SqlSurfaceError {
        if is_interrupt(&original) {
            return original;
        }
        let is_refresh =
            crate::sql::allowlist::is_refresh_materialized_view_statement(&failed.tokens);
        let path_error = failed
            .path_error
            .take()
            .map(|e| super::mask_refresh_name_error(session, is_refresh, e));
        // `public` が見えない path では、参照ゲートを先に返す（非可視の表と無い名前を分けない）。例外は表を引く前に見つかった
        // 構文の誤りで、応答が文の字句だけで決まるので `42601` のまま返す。表を引いた後の誤りは、種類によらず参照ゲートを先に
        // する。
        if session.search_path_hides_public() {
            if let Some(e) = path_error {
                return if failed.text_only && original.wire_code() == "42601" {
                    original
                } else {
                    e
                };
            }
        }
        // 対象を集める途中で資源の上限に達した場合は、分かった対象の権限を先に判定し、通っても元の誤りは返さない。
        let mut limit = None;
        for acl_src in points.iter() {
            let targets = || -> Result<GateTargets, SqlSurfaceError> {
                let (targets, reached) =
                    self.failed_statement_targets(session, &failed, acl_src)?;
                if limit.is_none() {
                    limit = reached;
                }
                Ok(targets)
            };
            // 成功した文の USAGE は名前の解決だけが判定するので、`BEGIN` の時点では重ねない。
            let usage = match acl_src {
                AclSource::Snapshot(_) | AclSource::Begin(_) if failed.usage_resolved => Ok(()),
                _ => self.require_usage(session, tenant, &failed.tokens, acl_src),
            };
            match usage.and_then(|()| {
                self.require_relation_privilege(session, tenant, targets, &failed.expanded, acl_src)
            }) {
                Ok(()) => {}
                Err(e) if is_interrupt(&e) => return e,
                Err(denied) => return path_error.unwrap_or(denied),
            }
        }
        limit
            .filter(|_| !is_resource_limit(&original))
            .unwrap_or(original)
    }

    /// 本体の検証（`core::plpgsql_validate`）が解析する文 `tokens` の参照先に、権限を 1 つも持たない relation があるか。
    /// - [`BodyNames::Public`]（検証の時点）: 検証は一時表・`search_path` を見ず、未修飾名を `public` の relation として引く。
    ///   ここでも同じ relation を判定し、一時表と同じ名前も除かない。SCHEMA で修飾した名前は検証が解決しないので判定しない
    ///   （一様に拒否される）。
    /// - [`BodyNames::AtRun`]（実行の時点）: `tokens` は `search_path` を解決済み。一時表は判定の対象から除く。本体のデータ変更
    ///   CTE は一時表を扱えないので、権限が足りていれば実行と同じ `0A000` を返す（`public` の同名の表を引かせない）。
    /// - 存在しない relation は偽（検証の誤りのままにする）。読み取りの失敗・資源の上限は誤りを返す（fail-closed）。
    pub(super) fn lacks_any_privilege(
        &self,
        session: &SessionState,
        tenant: &str,
        tokens: &[Token],
        acl_src: AclSource<'_>,
        names: BodyNames<'_>,
    ) -> Result<bool, SqlSurfaceError> {
        if !Principal::from_session(session).needs_acl_lookup() {
            return Ok(false);
        }
        let Ok(mut tokens) = Self::normalize_row_count_clauses(tokens.to_vec()) else {
            return Ok(false);
        };
        if crate::sql::relation_name::rewrite_relation_names_full(&mut tokens, None).is_err() {
            return Ok(false);
        }
        let failed = FailedParse {
            tokens,
            recorded: Vec::new(),
            expanded: Vec::new(),
            inferred: Vec::new(),
            text_only: false,
            path_error: None,
            usage_resolved: false,
        };
        let (mut targets, limit) = self.failed_statement_targets(session, &failed, acl_src)?;
        let mut temporary = false;
        if matches!(names, BodyNames::AtRun { .. }) {
            let temp = session.temp_tables();
            targets.names.retain(|n| {
                let shadowed = temp.contains(n);
                temporary |= shadowed;
                !shadowed
            });
        }
        match self.require_any_grant(session, tenant, targets, &failed.expanded, acl_src) {
            Ok(()) if temporary => Err(crate::sql::temp_catalog::temp_table_unsupported()),
            Ok(()) | Err(SqlSurfaceError::UndefinedTable { .. }) => limit.map_or(Ok(false), Err),
            Err(SqlSurfaceError::RelationPermissionDenied) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// 失敗した文が参照する relation。成功する文と同じ集合になるよう、解析の記録・後で解析される本体の表・字句の収集を
    /// 合わせる。元の解析が失敗した後の関係は、記録つきの解析し直しで補う。
    /// 2 番目の戻り値は、解析し直しが資源の上限で止まった場合の誤り（対象を集めきれていない恐れがある）。
    fn failed_statement_targets(
        &self,
        session: &SessionState,
        failed: &FailedParse,
        acl_src: AclSource<'_>,
    ) -> Result<(GateTargets, Option<SqlSurfaceError>), SqlSurfaceError> {
        let read_snap = match acl_src {
            AclSource::Snapshot(snap) | AclSource::Begin(snap) => Some(snap),
            AclSource::Latest | AclSource::Writer(_) | AclSource::WriterGuarded(_) => None,
        };
        // 解析し直しは文の長さだけ時間がかかるので、前にも中断を確かめる（後は [`Self::require_any_grant`]）。
        crate::interrupt::check_now()?;
        let (mut direct, limit) = self.relations_of_failed_statement(&failed.tokens, read_snap)?;
        for name in &failed.recorded {
            if !direct.contains(name) {
                direct.push(name.clone());
            }
        }
        let mut targets = match acl_src {
            // 後で解析される本体の表は、解析し直しが同じ読み取り元で集め終えている。
            AclSource::Latest | AclSource::Snapshot(_) | AclSource::Begin(_) => {
                gate_targets_of(&failed.tokens, direct)
            }
            // 共有 write txn の側は解析し直しと読み取り元が違うので、成功する文と同じくそこからも集める。
            AclSource::Writer(_) | AclSource::WriterGuarded(_) => {
                let scope = ParsedScope {
                    acl_src,
                    parsed_relations: &direct,
                    expanded: &failed.expanded,
                };
                gate_targets(&self.storage, session, &failed.tokens, scope)?
            }
        };
        for name in &failed.inferred {
            if !targets.names.contains(name) {
                targets.names.push(name.clone());
            }
        }
        Ok((targets, limit))
    }

    /// 簡易クエリの `COPY` の検証。失敗した場合は、拡張クエリの `COPY` の Parse と同じ判定を通してから誤りを返す。
    /// `copy_tokens` は名前解決済みの字句列、`acl_src` は成功した場合の権限の判定と同じ読み取り元。検証が展開したビューの定義も返す。
    pub(super) fn validate_copy_gated(
        &self,
        session: &SessionState,
        tenant: &str,
        copy_tokens: &[Token],
        lookup: &impl crate::sql::allowlist::TableLookup,
        points: AclPoints<'_>,
    ) -> Result<(crate::sql::allowlist::CopyStatement, Vec<ExpandedView>), SqlSurfaceError> {
        let no_temp = crate::sql::temp_catalog::SessionTempCatalog::default();
        let hits = crate::sql::temp_catalog::RelationHits::default();
        let lookup = crate::sql::temp_catalog::SessionRelationLookup::new(
            lookup,
            &no_temp,
            hits.temp_cell(),
        )
        .with_recorded_names(&hits);
        let stmt =
            crate::sql::allowlist::validate_copy_tokens(copy_tokens, &lookup, self.ledger_mode)
                .map_err(|e| self.reclassify_matview_write_error(e))
                .map_err(|e| {
                    if !needs_failed_parse_check(session) {
                        return e;
                    }
                    let failed = FailedParse {
                        tokens: copy_tokens.to_vec(),
                        recorded: hits.recorded_names(),
                        expanded: hits.expanded_views(),
                        inferred: Vec::new(),
                        text_only: !hits.consulted(),
                        path_error: None,
                        usage_resolved: true,
                    };
                    self.mask_failed_statement(session, Some(tenant), failed, points, e)
                })?;
        Ok((stmt, hits.expanded_views()))
    }

    /// 準備済み文の再解決・束縛の失敗に同じ判定を掛ける。参照先が消えた誤り（`42P01`）も、SCHEMA の USAGE と残っている
    /// 参照先の権限を先に見る。`points` は成功した文の判定と同じ時点で、先頭から順に判定する。
    /// 再解析の先で決まった拒否（`42501`）と文の中断は、`prepared` の参照先で判定し直さずそのまま返す。
    /// `rebound` は、失敗した束縛が展開したビューの定義。準備のときの定義・カタログの今の定義と違っていても、誤りはその定義の
    /// 列で決まるので、束縛が成功した文（`BoundSql::rebound`）と同じく一緒に判定する（Issue #4693）。
    pub(super) fn mask_failed_rebind(
        &self,
        session: &SessionState,
        prepared: &PreparedSql,
        points: AclPoints<'_>,
        rebound: &[ExpandedView],
        original: SqlSurfaceError,
    ) -> SqlSurfaceError {
        if is_interrupt(&original) || is_denial(&original) {
            return original;
        }
        let mut expanded = prepared.expanded_views.to_vec();
        expanded.extend_from_slice(rebound);
        let tenant = session.resolution_tenant();
        for acl_src in points.iter() {
            // 準備済み文は、Parse の成功時に解析が解決した関係を持つ。
            let scope = ParsedScope {
                acl_src,
                parsed_relations: &prepared.parsed_relations,
                expanded: &expanded,
            };
            let targets = || gate_targets(&self.storage, session, &prepared.tokens, scope);
            match self
                .require_usage(session, tenant, &prepared.tokens, acl_src)
                .and_then(|()| {
                    self.require_relation_privilege(session, tenant, targets, &expanded, acl_src)
                }) {
                Ok(()) => {}
                // 消えた参照先の名前の表し方は、段ごとの元の誤りに合わせる。資源の上限も、参照先が消えただけなら変えない。
                Err(SqlSurfaceError::UndefinedTable { .. })
                    if original.wire_code() == "42P01" || is_resource_limit(&original) =>
                {
                    return original;
                }
                Err(denied) => return denied,
            }
        }
        original
    }

    /// relation ごとの「何か 1 つの権限」を確かめる（USAGE の判定の後に呼ぶ）。`targets` は対象の relation を集める処理で、
    /// 権限の照会が要る主体のときだけ呼ぶ。
    fn require_relation_privilege(
        &self,
        session: &SessionState,
        tenant: Option<&str>,
        targets: impl FnOnce() -> Result<GateTargets, SqlSurfaceError>,
        expanded: &[ExpandedView],
        acl_src: AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        let Some(tenant) = tenant else {
            return Ok(());
        };
        if !Principal::from_session(session).needs_acl_lookup() {
            return Ok(());
        }
        let mut targets = targets()?;
        let temp = session.temp_tables();
        targets.names.retain(|n| !temp.contains(n));
        self.require_any_grant(session, tenant, targets, expanded, acl_src)
    }

    /// 集めた relation のどれかに権限を 1 つも持たなければ `42501`、どれにも当たらず消えた relation があれば `42P01`。どちらでも
    /// なければ、ビューの本文が読む物への所有者の権限を同じ基準で判定する（`expanded` は解析が展開した定義）。
    /// 権限の照会の前後で中断（文の期限・Tx の時間の上限）を確かめる。過ぎていれば、元の誤りを返させずに中断を返す。
    fn require_any_grant(
        &self,
        session: &SessionState,
        tenant: &str,
        targets: GateTargets,
        expanded: &[ExpandedView],
        acl_src: AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        let GateTargets {
            mut names,
            parsed_relations,
        } = targets;
        names.sort_unstable();
        names.dedup();
        if names.len() > MAX_READ_RELATION_REFS {
            return Err(SqlSurfaceError::payload_too_large(
                "too many relation references",
            ));
        }
        crate::interrupt::check_now()?;
        let mut denied = false;
        let mut missing = None;
        let absences = relation_grant_absences(&self.storage, tenant, session, &names, acl_src)?;
        for (name, absence) in names.iter().zip(absences) {
            match absence {
                Some(absent) => denied |= absent,
                // 解析が実在を確認した名前が ACL の読み取り元に無いときは、成功時のゲートと同じ `42P01` にする。残っている
                // 参照先の権限を先に見る。
                None if parsed_relations.contains(name) => {
                    missing.get_or_insert(name);
                }
                // 存在しない relation は、元の誤りのままにする。
                None => {}
            }
        }
        if denied {
            return Err(SqlSurfaceError::RelationPermissionDenied);
        }
        if let Some(name) = missing {
            crate::interrupt::check_now()?;
            return Err(SqlSurfaceError::undefined_table(
                crate::catalog::namespace::relation_name_part(name),
            ));
        }
        require_any_on_view_bodies(&self.storage, tenant, session, &names, expanded, acl_src)?;
        crate::interrupt::check_now()
    }

    /// `tokens` が参照する SCHEMA の USAGE を `acl_src` の時点で確かめる（Parse の成功・失敗で共通）。
    pub(super) fn require_token_schema_usage(
        &self,
        session: &SessionState,
        tokens: &[Token],
        acl_src: AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        self.require_usage(session, session.resolution_tenant(), tokens, acl_src)
    }

    fn require_usage(
        &self,
        session: &SessionState,
        tenant: Option<&str>,
        tokens: &[Token],
        acl_src: AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        match tenant {
            Some(tenant) => self.require_schema_usage_for_tenant(session, tenant, tokens, acl_src),
            None => Ok(()),
        }
    }

    fn require_schema_usage_for_tenant(
        &self,
        session: &SessionState,
        tenant: &str,
        tokens: &[Token],
        acl_src: AclSource<'_>,
    ) -> Result<(), SqlSurfaceError> {
        if crate::sql::schema_privilege::acl_checked_principal(session).is_none() {
            return Ok(());
        }
        let refs = temp_route::schema_refs(tokens);
        if refs.is_empty() {
            return Ok(());
        }
        let ids: Vec<u64> = refs.iter().map(|(id, _)| *id).collect();
        match acl_src {
            AclSource::Snapshot(snap) | AclSource::Begin(snap) => {
                self.check_schema_refs_in_txn(snap, tenant, session, &refs, &ids)
            }
            AclSource::Writer(w) | AclSource::WriterGuarded(w) => {
                self.check_schema_refs_in_txn(w, tenant, session, &refs, &ids)
            }
            AclSource::Latest => {
                let latest = self.begin_read_txn()?;
                self.check_schema_refs_in_txn(&latest, tenant, session, &refs, &ids)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::CpuScalarProvider;
    use crate::policy::PolicyContext;
    use crate::recovery::required_op_id::LedgerMode;
    use crate::storage::{Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    const TENANT: &str = "t1";
    /// 構文語と同じ名前の表を含む、文が参照する relation（`kv` は `kc` のビュー）。
    const RELATIONS: [&str; 4] = ["ka", "kb", "only", "kv"];

    fn session(role: u64, ddl: bool) -> SessionState {
        let mut s = SessionState::default();
        assert!(s.bind_resolution_tenant(TENANT));
        s.bind_role_ids(role, role);
        if ddl {
            s.allow_ddl();
        }
        s
    }

    /// ロール 1 は所有者、ロール `2 + i` は [`RELATIONS`] の `i` 番目以外の全部にすべての権限を持つ。
    fn fixture(label: &str) -> (EngineCore, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        let core = EngineCore::from_storage(
            Storage::open(&path).expect("open storage"),
            Box::new(CpuScalarProvider),
        )
        .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger);
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let run = |s: &mut SessionState, sql: &str| {
            core.execute_sql_in_session(&ctx, s, sql).expect(sql);
        };
        let mut operator = SessionState::default();
        assert!(operator.bind_resolution_tenant(TENANT));
        operator.allow_ddl();
        run(&mut operator, "CREATE ROLE own");
        for name in RELATIONS {
            run(&mut operator, &format!("CREATE ROLE without_{name}"));
        }
        let mut own = session(1, true);
        for table in ["ka", "kb", "\"only\"", "kc"] {
            run(
                &mut own,
                &format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)"),
            );
        }
        run(&mut own, "CREATE VIEW kv AS SELECT id, s, k FROM kc");
        for denied in RELATIONS {
            for granted in RELATIONS.iter().filter(|r| **r != denied) {
                let bits = if *granted == "kv" {
                    "SELECT"
                } else {
                    "SELECT, INSERT, UPDATE, DELETE, TRUNCATE"
                };
                run(
                    &mut own,
                    &format!("GRANT {bits} ON \"{granted}\" TO without_{denied}"),
                );
            }
        }
        (core, guard)
    }

    /// 再解析の先で決まった拒否は、`42501` の誤りの種類によらず、準備した文の参照先が残っていても消えていてもそのまま返す。
    #[test]
    fn a_denial_decided_after_reparsing_is_not_judged_again_against_the_prepared_relations() {
        let (core, _g) = fixture("failed-rebind-denial");
        let owner = session(1, true);
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(&owner, "SELECT id FROM ka", &[])
            .expect("parse");
        let denial = || SqlSurfaceError::RowSecurityOffRejected {
            table: "kb".to_string(),
        };
        // 判定する主体は、準備した文の参照先（`ka`）の権限を持たないロール（拒否は再解析の先で決まった想定）。
        let reader = session(2, false);
        let judge = || {
            core.mask_failed_rebind(&reader, &prepared, AclSource::Latest.into(), &[], denial())
                .to_string()
        };
        assert_eq!(judge(), denial().to_string());
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        core.execute_sql_in_session(&ctx, &mut session(1, true), "DROP TABLE ka")
            .expect("drop");
        assert_eq!(judge(), denial().to_string());
    }

    /// 文の種類と、参照する relation。`{c}` は列、`{o}` は比較。
    const STATEMENTS: &[(&str, &[&str])] = &[
        ("SELECT id FROM ka WHERE {c} {o}", &["ka"]),
        ("SELECT id FROM \"only\" WHERE {c} {o}", &["only"]),
        ("SELECT id FROM kv WHERE {c} {o}", &["kv"]),
        (
            "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.id WHERE a.{c} {o}",
            &["ka", "kb"],
        ),
        (
            "SELECT a.id FROM ka AS a JOIN \"only\" AS b ON a.id = b.id WHERE a.{c} {o}",
            &["ka", "only"],
        ),
        (
            "SELECT id FROM ka WHERE {c} {o} AND id IN (SELECT id FROM kb)",
            &["ka", "kb"],
        ),
        (
            "SELECT id FROM ka WHERE {c} {o} AND id IN (SELECT id FROM \"only\")",
            &["ka", "only"],
        ),
        (
            "SELECT id FROM ka WHERE {c} {o} AND id IN (SELECT id FROM kv)",
            &["ka", "kv"],
        ),
        (
            "SELECT t.id FROM (SELECT id, k, s FROM ka) AS t WHERE t.{c} {o}",
            &["ka"],
        ),
        (
            "SELECT t.id FROM (SELECT a.id AS id FROM ka AS a JOIN kb AS x ON a.id = x.id \
             WHERE a.{c} {o}) AS t",
            &["ka", "kb"],
        ),
        (
            "SELECT id FROM ka WHERE {c} {o} UNION SELECT id FROM kb",
            &["ka", "kb"],
        ),
        (
            "SELECT id FROM kb UNION SELECT id FROM ka WHERE {c} {o}",
            &["ka", "kb"],
        ),
        (
            "WITH w AS (SELECT id, k FROM ka) SELECT id FROM w WHERE {c} {o}",
            &["ka"],
        ),
        ("UPDATE ka SET k = 1 WHERE {c} {o}", &["ka"]),
        (
            "UPDATE ka SET k = 1 FROM kb WHERE ka.id = kb.id AND ka.{c} {o}",
            &["ka", "kb"],
        ),
        ("DELETE FROM ka WHERE {c} {o}", &["ka"]),
        ("DELETE FROM \"only\" WHERE {c} {o}", &["only"]),
        (
            "DELETE FROM ka USING kb WHERE ka.id = kb.id AND ka.{c} {o}",
            &["ka", "kb"],
        ),
        (
            "INSERT INTO ka (id, s) SELECT id, s FROM kb WHERE {c} {o}",
            &["ka", "kb"],
        ),
        (
            "INSERT INTO ka (id, s) SELECT id, s FROM \"only\" WHERE {c} {o}",
            &["ka", "only"],
        ),
        ("COPY (SELECT id FROM ka WHERE {c} {o}) TO STDOUT", &["ka"]),
        ("EXPLAIN SELECT id FROM ka WHERE {c} {o}", &["ka"]),
        (
            "DECLARE c CURSOR FOR SELECT id FROM ka WHERE {c} {o}",
            &["ka"],
        ),
        ("SELECT id FROM ka WHERE {c} {o} FOR UPDATE", &["ka"]),
        ("COPY ka ({c}) TO STDOUT", &["ka"]),
        ("COPY \"only\" ({c}) TO STDOUT", &["only"]),
        ("COPY ka ({c}) FROM STDIN", &["ka"]),
        ("COPY \"only\" ({c}) FROM STDIN", &["only"]),
        ("INSERT INTO ka ({c}) VALUES (1)", &["ka"]),
        ("INSERT INTO \"only\" ({c}) VALUES (1)", &["only"]),
        ("UPDATE \"only\" SET {c} = 1 WHERE id = 1", &["only"]),
    ];

    fn fill(template: &str, column: &str, op: &str) -> String {
        template.replace("{c}", column).replace("{o}", op)
    }

    /// 受理される形の候補（文の種類ごとに受ける比較が違う）と、列・型のために失敗する形。
    fn variants(template: &str) -> (Vec<String>, Vec<String>) {
        let mut bad = vec![fill(template, "nosuch", "= 1")];
        if template.contains("{o}") {
            bad.push(fill(template, "k", "LIKE 'x'"));
            bad.push(fill(template, "k", "LIKE $1"));
            bad.push(fill(template, "k", "NOT LIKE $1"));
            bad.push(fill(template, "nosuch", "= $1"));
        } else if !template.starts_with("UPDATE") {
            bad.push(fill(template, "k, k", ""));
        }
        let good = [("k", "= 1"), ("s", "= 'x'"), ("s", "= $1")]
            .map(|(column, op)| fill(template, column, op))
            .to_vec();
        (good, bad)
    }

    /// 実在する relation だけを残して並べる。字句の収集は、引用付きの `"only"` の後の `AS`・`SET` のような実在しない語も拾うが、
    /// ACL に無い名前は判定に影響しない。
    fn keep_existing(names: &mut Vec<String>) {
        names.retain(|n| ["ka", "kb", "only", "kv"].contains(&n.as_str()));
        names.sort_unstable();
        names.dedup();
    }

    /// 成功した Parse のゲートが判定する relation（準備済み文から、本番と同じ関数で求める。Parse が失敗する文は `None`）。
    fn success_targets(core: &EngineCore, s: &SessionState, sql: &str) -> Option<Vec<String>> {
        let prepared = core
            .parse_sql_prepared_with_declared_in_session(s, sql, &[])
            .ok()?;
        let scope = ParsedScope {
            acl_src: AclSource::Latest,
            parsed_relations: &prepared.parsed_relations,
            expanded: &prepared.expanded_views,
        };
        let mut names = gate_targets(&core.storage, s, &prepared.tokens, scope)
            .expect("targets")
            .names;
        keep_existing(&mut names);
        Some(names)
    }

    /// 失敗した Parse の判定が対象にする relation（Parse が成功する文は `None`。無い列の比較は後の段が拒否する）。
    fn failed_targets(core: &EngineCore, s: &SessionState, sql: &str) -> Option<Vec<String>> {
        let trace = ParseTrace::default();
        let failed = core
            .parse_sql_prepared_in_session_inner(s, sql, &[], None, None, &trace)
            .map(|_| ());
        failed.err()?;
        let record = trace.failed.take().expect("resolved tokens");
        let (targets, limit) = core
            .failed_statement_targets(s, &record, AclSource::Latest)
            .expect("targets");
        assert!(limit.is_none(), "{sql}");
        let mut names = targets.names;
        keep_existing(&mut names);
        Some(names)
    }

    /// 同じ文の受理される形と失敗する形で、集める relation が一致する（どの種類の失敗でも）。
    #[test]
    fn failed_and_successful_parses_collect_the_same_relations() {
        let (core, _g) = fixture("failed-parse-targets");
        let own = session(1, false);
        let mut failures = Vec::new();
        let mut unfailing = Vec::new();
        for (template, expected) in STATEMENTS {
            let (good, bad) = variants(template);
            let Some(success) = good
                .iter()
                .find_map(|sql| success_targets(&core, &own, sql))
            else {
                failures.push(format!("{template}: no variant is accepted at Parse"));
                continue;
            };
            if success != *expected {
                failures.push(format!("{template}: {success:?}"));
            }
            let mut checked = 0usize;
            for sql in bad {
                let Some(failed) = failed_targets(&core, &own, &sql) else {
                    continue;
                };
                checked += 1;
                if failed != success {
                    failures.push(format!("{sql}: {failed:?} / {success:?}"));
                }
            }
            if checked == 0 {
                unfailing.push(*template);
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        // 並べた失敗の形がどれも Parse で成功し、成功側のゲートだけが判定する文。
        assert_eq!(
            unfailing,
            ["UPDATE \"only\" SET {c} = 1 WHERE id = 1"],
            "statements without a failing variant"
        );
    }

    /// 参照する relation のどれか 1 つに権限が無いロールは、受理される形でも失敗する形でも同じ `42501`・同じ文言になる。参照しない
    /// relation の権限だけが無いロールは、所有者と同じ応答になる。
    #[test]
    fn one_missing_relation_privilege_decides_both_outcomes_alike() {
        let (core, _g) = fixture("failed-parse-matrix");
        let own = session(1, false);
        let show = |s: &SessionState, sql: &str| {
            core.parse_sql_prepared_with_declared_in_session(s, sql, &[])
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
        };
        let denied = {
            let e = SqlSurfaceError::RelationPermissionDenied;
            format!("{}|{e}", e.wire_code())
        };
        let mut failures = Vec::new();
        for (template, expected) in STATEMENTS {
            let (good, bad) = variants(template);
            for (role, missing) in (2u64..).zip(RELATIONS) {
                let s = session(role, false);
                for sql in good.iter().chain(&bad) {
                    let want = if expected.contains(&missing) {
                        denied.clone()
                    } else {
                        show(&own, sql)
                    };
                    let got = show(&s, sql);
                    if got != want {
                        failures.push(format!("without {missing}: {sql}: {got} / {want}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// 簡易クエリと `COPY` も、参照する relation のどれか 1 つに権限が無いロールには、受理される形でも失敗する形でも同じ `42501` を
    /// 返す。構文語と同じ綴りの表と、部分クエリ・データ変更 CTE の中の参照を含む。
    #[test]
    fn simple_queries_deny_one_missing_relation_privilege_in_every_form() {
        let (core, _g) = fixture("failed-parse-simple");
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let denied = {
            let e = SqlSurfaceError::RelationPermissionDenied;
            format!("{}|{e}", e.wire_code())
        };
        let nested: &[(&str, &[&str])] = &[
            (
                "DELETE FROM kb WHERE id IN (SELECT id FROM \"only\" AS x WHERE x.{c} {o})",
                &["kb", "only"],
            ),
            ("UPDATE \"only\" SET k = 1 WHERE {c} {o}", &["only"]),
            (
                "WITH d AS (DELETE FROM \"only\" WHERE {c} {o} RETURNING id) SELECT id FROM d",
                &["only"],
            ),
            (
                "WITH d AS (UPDATE \"only\" SET k = 1 WHERE {c} {o} RETURNING id) SELECT id FROM d",
                &["only"],
            ),
        ];
        let mut failures = Vec::new();
        for (template, expected) in STATEMENTS.iter().chain(nested) {
            let (good, bad) = variants(template);
            for (role, missing) in (2u64..).zip(RELATIONS) {
                // 参照しない relation の権限だけが無いロールの文は、書き込みが起きるので流さない。
                if !expected.contains(&missing) {
                    continue;
                }
                for sql in good.iter().chain(&bad) {
                    let sql = sql.replace("$1", "'x'");
                    let mut s = session(role, false);
                    let result = if sql.starts_with("COPY") {
                        core.begin_copy(&ctx, &s, &sql).map(|_| ())
                    } else {
                        core.execute_sql_in_session(&ctx, &mut s, &sql).map(|_| ())
                    };
                    let got = result
                        .map_or_else(|e| format!("{}|{e}", e.wire_code()), |()| "ok".to_string());
                    if got != denied {
                        failures.push(format!("without {missing}: {sql}: {got}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// 失敗した解析が展開したビューの定義も判定する（判定の前に作り直されていても、元の誤りはその定義の列で決まる）。
    #[test]
    fn the_body_expanded_by_the_failed_parse_is_judged() {
        let (core, _g) = fixture("failed-parse-expanded");
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let run = |sql: &str| {
            core.execute_sql_in_session(&ctx, &mut session(1, true), sql)
                .expect(sql);
        };
        // 所有者 `without_kb` は、`ka` には権限を持ち、`kb` には持たない。利用者は `without_ka`（ロール 2）。
        run("ALTER VIEW kv OWNER TO without_kb");
        let s = session(2, false);
        let sql = "SELECT id FROM kv WHERE nosuch = 1";
        let fail = || {
            let trace = ParseTrace::default();
            let parsed = core.parse_sql_prepared_in_session_inner(&s, sql, &[], None, None, &trace);
            (trace, parsed.expect_err("fails"))
        };
        let judge = |(trace, e): (ParseTrace, SqlSurfaceError)| {
            core.mask_failed_parse(&s, &trace, AclSource::Latest.into(), e)
                .wire_code()
        };
        run("CREATE OR REPLACE VIEW kv AS SELECT id, s, k FROM kb");
        let stale = fail();
        assert_eq!(judge(fail()), "42501");
        run("CREATE OR REPLACE VIEW kv AS SELECT id, s, k FROM ka");
        assert_eq!(judge(stale), "42501");
        let current = fail();
        let original = current.1.wire_code();
        assert_eq!(judge(current), original);
        assert_ne!(original, "42501");
    }

    /// 無い関係だけを参照する文は、権限の無いロールにも所有者と同じ誤りを返す。実在して権限の無い関係は、無い関係を一緒に書いても
    /// 列・型によらず同じ拒否になる。
    #[test]
    fn missing_relations_keep_their_error_and_denied_ones_stay_uniform() {
        let (core, _g) = fixture("failed-parse-missing");
        let (own, s) = (session(1, false), session(2, false));
        let show = |s: &SessionState, sql: &str| {
            core.parse_sql_prepared_with_declared_in_session(s, sql, &[])
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
        };
        for sql in [
            "SELECT id FROM nosuch",
            "SELECT id FROM nosuch WHERE k = $1",
            "SELECT id FROM kb WHERE k = 1 UNION SELECT id FROM nosuch",
            "UPDATE nosuch SET k = 1",
            "COPY nosuch (k) TO STDOUT",
        ] {
            let got = show(&s, sql);
            assert!(got.starts_with("42P01|"), "{sql}: {got}");
            assert_eq!(got, show(&own, sql), "{sql}");
        }
        let untyped = "SELECT id FROM nosuch WHERE k LIKE $1";
        assert_eq!(show(&s, untyped), show(&own, untyped));
        let denied = show(&s, "SELECT id FROM ka");
        assert!(denied.starts_with("42501|"), "{denied}");
        for sql in [
            "SELECT a.id FROM ka AS a JOIN nosuch AS b ON a.id = b.id",
            "SELECT a.id FROM ka AS a JOIN nosuch AS b ON a.id = b.id WHERE a.k LIKE $1",
            "SELECT a.id FROM ka AS a JOIN nosuch AS b ON a.id = b.id WHERE a.nosuch = 1",
        ] {
            assert_eq!(show(&s, sql), denied, "{sql}");
        }
    }

    /// 解析も `$n` の型の推論も表を引かないまま構文だけで失敗した文は、構文語と同じ綴りの引用付きの表名を対象に集められず、構文の
    /// 誤りのまま返す。カタログを引いていないので、応答は列の有無・型によらず所有者と同じになる。
    #[test]
    fn syntax_errors_before_any_lookup_do_not_depend_on_the_catalog() {
        let (core, _g) = fixture("failed-parse-syntax");
        // 3 番目の表（`only`）の権限だけを持たないロール。
        let (own, s) = (session(1, false), session(4, false));
        let show = |s: &SessionState, sql: &str| {
            core.parse_sql_prepared_with_declared_in_session(s, sql, &[])
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
        };
        assert!(show(&s, "SELECT id FROM \"only\"").starts_with("42501|"));
        // `$n` の型の推論は構造検証より前に走るので、推論が型で失敗しうる形も並べる。
        let mut syntax = Vec::new();
        let mut failures = Vec::new();
        for template in [
            "UPDATE \"only\" SET {c}, k = 1 WHERE id = 1",
            "UPDATE \"only\" SET k, k = 1 WHERE {c} LIKE $1",
            "UPDATE \"only\" SET k, k = 1 WHERE {c} = $1",
            "UPDATE \"only\" SET k, k = $1 WHERE {c} LIKE $2",
            "UPDATE \"only\" SET {c} = $1, k WHERE id = 1",
            "UPDATE \"only\" SET k = 1 WHERE {c} LIKE $1 nonsense",
            "UPDATE \"only\" SET k = 1 WHERE {c} LIKE $1 RETURNING",
            "DELETE FROM \"only\" WHERE {c} LIKE $1 nonsense",
            "DELETE FROM \"only\" WHERE {c} LIKE $1 AND",
            "INSERT INTO \"only\" ({c}) VALUES ($1",
            "INSERT INTO \"only\" ({c}) VALUES ($1) nonsense",
            "INSERT INTO \"only\" ({c}, ) VALUES ($1)",
            "SELECT id FROM \"only\" WHERE {c} LIKE $1 nonsense",
            "SELECT id FROM \"only\" WHERE {c} LIKE $1 AND",
            "SELECT id, FROM \"only\" WHERE {c} LIKE $1",
            "SELECT id FROM \"only\" WHERE {c} LIKE $1 LIMIT",
            "SELECT id FROM \"only\" AS WHERE {c} LIKE $1",
        ] {
            let responses: Vec<String> = ["k", "s", "nosuch"]
                .iter()
                .map(|column| show(&s, &template.replace("{c}", column)))
                .collect();
            // 拒否に置き換わらない応答は、所有者が受け取る構文の誤りと同じ。
            if !responses[0].starts_with("42501|") {
                syntax.push(template);
                let sql = template.replace("{c}", "k");
                let trace = ParseTrace::default();
                let _ = core.parse_sql_prepared_in_session_inner(&s, &sql, &[], None, None, &trace);
                if !trace.failed.take().is_some_and(|f| f.text_only) {
                    failures.push(format!("{template}: a relation was looked up"));
                }
                let owner = show(&own, &sql);
                if !responses[0].starts_with("42601|") || responses[0] != owner {
                    failures.push(format!("{template}: {} / {owner}", responses[0]));
                }
            }
            if responses.iter().any(|r| *r != responses[0]) {
                failures.push(format!("{template}: {responses:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        // 例外になる文の全部。増えた場合は、表を引いた文が判定の対象から漏れていないかを確かめる。
        assert_eq!(
            syntax,
            [
                "UPDATE \"only\" SET {c}, k = 1 WHERE id = 1",
                "UPDATE \"only\" SET k, k = 1 WHERE {c} LIKE $1",
                "UPDATE \"only\" SET k, k = $1 WHERE {c} LIKE $2",
                "UPDATE \"only\" SET k = 1 WHERE {c} LIKE $1 nonsense",
                "UPDATE \"only\" SET k = 1 WHERE {c} LIKE $1 RETURNING",
            ],
            "statements that keep their syntax error"
        );
    }

    /// 拡張クエリの Parse では、`$n` の型の推論が構造検証より前に列の型で失敗する。推論が型を引いた表は、字句の走査が表と認識しない
    /// 構文語の綴りの名前（`"lateral"` など）でも判定の対象になる。下の語・文の形・末尾の組のすべてで、権限の無いロールへの応答が
    /// 列の有無・型によらず同じで、成功しないことを確かめる（`42501` か構文の誤りかは問わない）。`$n` の無い文と簡易クエリは
    /// `sql_t40_up/sql4532_parse_privilege.rs` が確かめる。
    #[test]
    fn type_errors_from_parameter_inference_are_denied_for_keyword_named_tables() {
        let (core, _g) = fixture("failed-parse-inference");
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let mut own = session(1, true);
        // 引用付きの名前として字句が受け付けない予約語（`"select"` など）は表を作れないので除く。
        let words: Vec<&str> = [
            "lateral",
            "if",
            "exists",
            "not",
            "table",
            "select",
            "as",
            "set",
            "where",
            "on",
            "using",
            "from",
            "join",
            "values",
            "unnest",
            "limit",
            "order",
            "group",
            "left",
            "cross",
            "natural",
            "inner",
            "union",
            "with",
            "into",
            "update",
            "delete",
            "insert",
            "and",
            "or",
            "null",
            "true",
            "case",
            "array",
            "returning",
            "for",
        ]
        .into_iter()
        .filter(|word| {
            let sql = format!("CREATE TABLE \"{word}\" (id BIGINT PRIMARY KEY, s TEXT, k INTEGER)");
            core.execute_sql_in_session(&ctx, &mut own, &sql).is_ok()
        })
        .collect();
        assert!(words.contains(&"lateral") && words.len() >= 20, "{words:?}");
        // `kb` の権限だけを持ち、上の表の権限を持たないロール。
        let s = session(4, false);
        let show = |sql: &str| {
            core.parse_sql_prepared_with_declared_in_session(&s, sql, &[])
                .map_or_else(|e| format!("{}|{e}", e.wire_code()), |_| "ok".to_string())
        };
        let upsert =
            "INSERT INTO {w} (id, k) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET {c} = {c} + $1";
        let templates = [
            upsert,
            "INSERT INTO {w} (id, k) VALUES (1, 1), ON CONFLICT (id) DO UPDATE SET {c} = {c} + $1",
            "UPDATE {w} SET {c} = {c} + $1",
            "UPDATE {w} SET k, {c} = $1",
            "DELETE FROM {w} WHERE {c} LIKE $1",
            "SELECT id FROM {w} WHERE {c} = $1",
            "SELECT id, FROM {w} WHERE {c} LIKE $1",
            "SELECT a.id FROM kb AS a, LATERAL (SELECT id FROM {w} WHERE {c} = $1) AS l",
            "SELECT a.id, FROM kb AS a, LATERAL (SELECT id FROM {w} WHERE {c} = $1) AS l",
            "SELECT d.id FROM (SELECT a.id AS id FROM kb AS b JOIN {w} AS a ON a.id = b.id \
             WHERE a.{c} = $1) AS d",
        ];
        let mut failures = Vec::new();
        for word in &words {
            for template in templates {
                for tail in ["", " nonsense", " WHERE", ","] {
                    let responses = ["k", "s", "nosuch"].map(|column| {
                        show(&format!(
                            "{}{tail}",
                            template
                                .replace("{w}", &format!("\"{word}\""))
                                .replace("{c}", column)
                        ))
                    });
                    if responses.iter().any(|r| *r != responses[0]) || responses[0] == "ok" {
                        failures.push(format!("{word} {template}{tail}: {responses:?}"));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        let denied = show(&upsert.replace("{w}", "\"lateral\"").replace("{c}", "s"));
        assert!(denied.starts_with("42501|"), "{denied}");
    }

    /// [`STATEMENTS`] に無い種類の文。`{c}` は列。
    const OTHER_STATEMENTS: &[&str] = &[
        "INSERT INTO kv ({c}) VALUES (1)",
        "INSERT INTO kv (id) SELECT {c} FROM ka",
        "UPDATE kv SET {c} = 1 WHERE id = 1",
        "UPDATE kv SET {c} = 1 WHERE {c} LIKE 'x'",
        "DELETE FROM kv WHERE {c} = 1",
        "DELETE FROM kv WHERE {c} LIKE 'x'",
        "WITH w AS (SELECT {c} FROM ka) SELECT {c} FROM w",
        "WITH d AS (DELETE FROM ka RETURNING {c}) SELECT {c} FROM d",
        "MERGE INTO ka AS t USING kb AS y ON t.{c} = y.id WHEN MATCHED THEN DELETE",
        "CREATE TABLE made AS SELECT {c} FROM ka",
        "CREATE TEMP TABLE made AS SELECT {c} FROM ka",
        "CREATE VIEW made AS SELECT {c} FROM ka",
        "CREATE MATERIALIZED VIEW made AS SELECT {c} FROM ka",
        "REFRESH MATERIALIZED VIEW kv",
        "CREATE INDEX made ON ka ({c})",
        "DROP INDEX made",
        "ALTER TABLE ka ADD COLUMN {c} INTEGER",
        "ALTER TABLE ka DROP COLUMN {c}",
        "ALTER TABLE ka ALTER COLUMN {c} TYPE TEXT",
        "ALTER TABLE ka RENAME COLUMN {c} TO made",
        "ALTER TABLE ka OWNER TO own",
        "ALTER VIEW kv RENAME TO made",
        "CREATE POLICY made ON ka USING ({c} > 0)",
        "COMMENT ON COLUMN ka.{c} IS 'x'",
        "GRANT SELECT ({c}) ON ka TO own",
        "REVOKE SELECT ON ka FROM own",
        "DROP TABLE ka",
        "DROP VIEW kv",
        "TRUNCATE ka",
        "LOCK TABLE ka",
        "ANALYZE ka",
        "EXPLAIN UPDATE ka SET {c} = 1",
        "SELECT {c} FROM ka, nosuch.kb",
        "SELECT {c} FROM ka ORDER BY",
    ];

    /// 「カタログを引いていない」と記録された解析の結果は、関係の有無・列の有無・列の型によらず同じになる。引いた印が付かない
    /// 経路が増えると、関係の違うカタログの間で結果が食い違い、ここで見つかる（一時表を持つセッションも含む）。
    #[test]
    fn parses_recorded_as_lookup_free_do_not_depend_on_the_catalog() {
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let catalogs: Vec<_> = [
            Some("k INTEGER"),
            Some("k TEXT"),
            Some("other INTEGER"),
            None,
        ]
        .into_iter()
        .map(|column| {
            let path = unique_db_path("failed-parse-consulted");
            let guard = CleanupGuard(path.clone());
            let core = EngineCore::from_storage(
                Storage::open(&path).expect("open storage"),
                Box::new(CpuScalarProvider),
            )
            .with_ledger_mode(LedgerMode::CompareOnlyWithoutLedger);
            let mut operator = SessionState::default();
            assert!(operator.bind_resolution_tenant(TENANT));
            operator.allow_ddl();
            core.execute_sql_in_session(&ctx, &mut operator, "CREATE ROLE own")
                .expect("role");
            let mut own = session(1, true);
            if let Some(column) = column {
                for table in ["ka", "kb", "\"only\"", "kc"] {
                    let sql =
                        format!("CREATE TABLE {table} (id BIGINT PRIMARY KEY, s TEXT, {column})");
                    core.execute_sql_in_session(&ctx, &mut own, &sql)
                        .expect("table");
                }
                let projected = column.split(' ').next().unwrap_or_default();
                let sql = format!("CREATE VIEW kv AS SELECT id, s, {projected} FROM kc");
                core.execute_sql_in_session(&ctx, &mut own, &sql)
                    .expect("view");
            }
            let mut with_temp = session(1, true);
            core.execute_sql_in_session(&ctx, &mut with_temp, "CREATE TEMP TABLE k (a INTEGER)")
                .expect("temporary table");
            (core, guard, [own, with_temp])
        })
        .collect();
        let mut statements: Vec<String> = Vec::new();
        for (template, _) in STATEMENTS {
            let (good, bad) = variants(template);
            statements.extend(good.into_iter().chain(bad));
        }
        for template in OTHER_STATEMENTS {
            for column in ["k", "s", "nosuch"] {
                statements.push(template.replace("{c}", column));
            }
        }
        let mut failures = Vec::new();
        let mut lookup_free = 0usize;
        for sql in statements {
            let sql = sql.replace("$1", "'1'");
            for kind in 0..2 {
                let outcomes: Vec<(bool, String)> = catalogs
                    .iter()
                    .map(|(core, _, sessions)| {
                        let s = &sessions[kind];
                        let hits = crate::sql::temp_catalog::RelationHits::default();
                        let resolver = core.schema_resolver_for(&ctx, s);
                        let tokens = crate::sql::lexer::tokenize(&sql).expect("lex");
                        let outcome = core
                            .parse_tokens_gated_grant_aware(tokens, s, Some(&resolver), None, &hits)
                            .map_or_else(
                                |e| format!("{}|{e}", e.wire_code()),
                                |_| "ok".to_string(),
                            );
                        (hits.consulted(), outcome)
                    })
                    .collect();
                if outcomes.iter().all(|(consulted, _)| *consulted) {
                    continue;
                }
                lookup_free += 1;
                if outcomes.iter().any(|(_, o)| *o != outcomes[0].1) {
                    failures.push(format!("{sql} (temp={}): {outcomes:?}", kind == 1));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert!(lookup_free > 0);
    }

    /// 解析・解析し直し・権限の照会のどこで中断しても、解析の誤りは返さない。Tx の時間の上限（`54000`）も文の期限（`57014`）も
    /// 同じで、権限の無いロールには中断か `42501`、権限のあるロールには中断か元の誤りだけを返す。Tx の上限は実行中の文
    /// （本体の文・`COPY`）にだけ効くので、解析だけの段（簡易クエリの解析・準備した文の解決し直し）は文の期限で確かめる。
    #[test]
    fn interrupts_during_the_check_replace_the_parse_error() {
        use crate::interrupt::{
            clock_reads, schedule_clock_jump, DeadlineScope, StatementDeadline,
        };
        use std::time::{Duration, Instant};
        const JUMP: Duration = Duration::from_secs(3600);
        #[derive(Clone, Copy)]
        enum Entry {
            Simple,
            Copy,
            Refresh,
        }
        let (core, _g) = fixture("failed-parse-interrupt");
        let ctx = PolicyContext::with_visibilities(TENANT, [Visibility::Public]).expect("tenant");
        let mut own = session(1, true);
        let mut setup = |sql: &str| {
            core.execute_sql_in_session(&ctx, &mut own, sql).expect(sql);
        };
        setup("CREATE TABLE other (id BIGINT PRIMARY KEY)");
        setup("CREATE TABLE kz (id BIGINT PRIMARY KEY, k TEXT)");
        setup("CREATE SCHEMA sx");
        setup("CREATE TABLE sx.kz (id BIGINT PRIMARY KEY, k INTEGER)");
        setup("GRANT SELECT ON sx.kz TO without_kb");
        for role in ["without_ka", "without_kb"] {
            setup(&format!("GRANT SELECT ON kz TO {role}"));
            setup(&format!("GRANT USAGE ON SCHEMA sx TO {role}"));
        }
        for role in ["without_ka", "without_kv", "without_kb"] {
            setup(&format!("GRANT INSERT ON other TO {role}"));
        }
        let moved = "SELECT id FROM kz WHERE k = $1";
        let prepared = [2u64, 3].map(|role| {
            core.parse_sql_prepared_with_declared_in_session(&session(role, false), moved, &[])
                .map(std::sync::Arc::new)
                .expect("parse")
        });
        let block = |body: &str| format!("DO $$ DECLARE n BIGINT; BEGIN {body} END $$");
        let cte =
            block("WITH d AS (DELETE FROM ka RETURNING nosuch) SELECT count(*) INTO n FROM d;");
        let plain = block("SELECT nosuch INTO n FROM kv;");
        // 文、参照先の権限を持たないロール、権限のあるロール、Tx の上限が効くか。
        let cases = [
            (
                Entry::Simple,
                "WITH w AS (SELECT nosuch FROM ka) SELECT 1 FROM w",
                2,
                3,
                false,
            ),
            (Entry::Simple, "SELECT nosuch FROM kv", 5, 3, false),
            (
                Entry::Simple,
                "SELECT id FROM ka WHERE nosuch LIKE",
                2,
                3,
                false,
            ),
            (Entry::Simple, cte.as_str(), 2, 3, true),
            (Entry::Simple, plain.as_str(), 5, 3, true),
            (Entry::Copy, "COPY ka (id) TO STDOUT nonsense", 2, 3, true),
            (Entry::Refresh, moved, 2, 3, false),
        ];
        let mut failures = Vec::new();
        for transaction_limit in [true, false] {
            let interrupted = if transaction_limit { "54000" } else { "57014" };
            for (entry, sql, denied_role, granted_role, executes) in cases {
                if transaction_limit && !executes {
                    continue;
                }
                for (role, denied) in [(denied_role, true), (granted_role, false)] {
                    let run = |jump_after: Option<u64>| {
                        let mut s = session(role, false);
                        if matches!(entry, Entry::Refresh) {
                            // 準備した文は `public` の表から、列の型が違う `sx` の表へ移る。
                            let path = "SET search_path = sx";
                            core.execute_sql_in_session(&ctx, &mut s, path).expect(path);
                        }
                        let mut txn = core.new_session_transaction();
                        // Tx の上限は占有を持つ間だけ効き、文の期限より優先される。
                        let writes =
                            transaction_limit.then_some("INSERT INTO other (id) VALUES (1)");
                        for before in std::iter::once("BEGIN").chain(writes) {
                            core.execute_sql_in_txn(&ctx, &mut s, &mut txn, before)
                                .expect(before);
                        }
                        let _deadline = (!transaction_limit).then(|| {
                            DeadlineScope::install(StatementDeadline::after(
                                Instant::now(),
                                JUMP / 2,
                            ))
                        });
                        let _jump = jump_after.map(|n| schedule_clock_jump(n, JUMP));
                        let reads = clock_reads();
                        let error = match entry {
                            Entry::Simple => core
                                .execute_sql_in_txn(&ctx, &mut s, &mut txn, sql)
                                .map(drop),
                            Entry::Copy => {
                                core.begin_copy_in_txn(&ctx, &s, &mut txn, sql).map(drop)
                            }
                            Entry::Refresh => core
                                .refresh_prepared_in_txn(&s, &txn, &prepared[usize::from(!denied)])
                                .map(drop),
                        }
                        .expect_err(sql);
                        if !matches!(entry, Entry::Refresh) {
                            let failed = crate::sql::transaction::TransactionStatus::Failed;
                            assert_eq!(txn.status(), failed, "{sql} {role} {jump_after:?}");
                        }
                        (error.wire_code(), clock_reads() - reads)
                    };
                    let (plain, reads) = run(None);
                    if denied != (plain == "42501") {
                        failures.push(format!("{sql} {role}: {plain}"));
                    }
                    let mut seen = 0usize;
                    for n in 0..=reads {
                        let (code, _) = run(Some(n));
                        if code == interrupted {
                            seen += 1;
                        } else if code != plain {
                            failures.push(format!("{interrupted} {sql} {role} {n}: {code}"));
                        }
                    }
                    if seen == 0 {
                        failures.push(format!(
                            "{interrupted} {sql} {role}: never interrupted in {reads} reads"
                        ));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// 成功時のゲートが判定する relation を、失敗した解析の収集が落とさない（文の種類ごと）。
    #[test]
    fn collected_relations_cover_every_statement_kind() {
        let cases: &[(&str, &[&str])] = &[
            ("SELECT id FROM ka WHERE s = $1", &["ka"]),
            (
                "SELECT a.id FROM ka AS a JOIN kb AS b ON a.id = b.id",
                &["ka", "kb"],
            ),
            (
                "SELECT a.id FROM ka AS a, kb AS b WHERE a.id = b.id",
                &["ka", "kb"],
            ),
            ("SELECT t.id FROM (SELECT id FROM ka) AS t", &["ka"]),
            ("WITH w AS (SELECT id FROM ka) SELECT id FROM w", &["ka"]),
            (
                "SELECT id FROM ka WHERE id IN (SELECT id FROM kb)",
                &["ka", "kb"],
            ),
            (
                "SELECT id FROM ka WHERE EXISTS (SELECT 1 FROM kb)",
                &["ka", "kb"],
            ),
            ("SELECT id FROM ka UNION SELECT id FROM kb", &["ka", "kb"]),
            (
                "SELECT a.id FROM ka AS a, LATERAL (SELECT id FROM kb) AS l",
                &["ka", "kb"],
            ),
            ("INSERT INTO ka (id) VALUES (1)", &["ka"]),
            ("INSERT INTO ka (id) SELECT id FROM kb", &["ka", "kb"]),
            (
                "INSERT INTO ka (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET k = 1",
                &["ka"],
            ),
            ("UPDATE ka SET k = 1 WHERE id = 1", &["ka"]),
            (
                "UPDATE ka SET k = 1 FROM kb WHERE ka.id = kb.id",
                &["ka", "kb"],
            ),
            ("DELETE FROM ka WHERE id = 1", &["ka"]),
            ("DELETE FROM ka USING kb WHERE ka.id = kb.id", &["ka", "kb"]),
            (
                "MERGE INTO ka AS t USING kb AS y ON t.id = y.id WHEN MATCHED THEN DELETE",
                &["ka", "kb"],
            ),
            ("COPY ka TO STDOUT", &["ka"]),
            ("COPY ka FROM STDIN", &["ka"]),
            ("COPY (SELECT id FROM ka) TO STDOUT", &["ka"]),
            ("TRUNCATE ka, kb", &["ka", "kb"]),
            ("EXPLAIN SELECT id FROM ka", &["ka"]),
            ("SELECT id FROM ka FOR UPDATE", &["ka"]),
        ];
        let mut failures = Vec::new();
        for (sql, expected) in cases {
            let tokens = crate::sql::lexer::tokenize_with_params(sql).expect("lex");
            let names = crate::sql::search_path::resolved_relation_ref_names(&tokens);
            if !expected.iter().all(|e| names.iter().any(|n| n == e)) {
                failures.push(format!("{sql}: {names:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
