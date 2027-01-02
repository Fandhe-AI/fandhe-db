//! OID 別名型（`regtype`・`regproc`・`regnamespace`）の解決スコープを張る入口（Issue #4386）。
//!
//! - 対象は最上位の FROM なし定数 SELECT の実行だけ。DML・FROM つき SELECT・EXPLAIN では張らず、
//!   ルーチン本体・`DO`・CTAS は `RegBlock` で無効にする（いずれも束縛が `0A000`）。
//! - 可視集合は文と同じ読み取り元（明示 Tx では共有 write txn）から作る。列挙は自テナントのキーだけで、
//!   共有の `public` は必要な名前の点引きだけ。キャッシュ・準備済み文への保存はしない。

use std::sync::Arc;

use super::EngineCore;
use crate::catalog::oid_ledger::{lookup_oid_in_txn, OidObjectKind};
use crate::policy::PolicyContext;
use crate::sql::allowlist::{SqlSurfaceError, ValidatedConstSelect};
use crate::sql::mode::SessionState;
use crate::sql::reg_resolve::{
    reg_blocked, EnumEntry, RegMode, RegScope, RegSnapshot, SchemaEntry, MAX_REG_PUBLIC_PROBES,
    MAX_REG_SNAPSHOT_ENUMS,
};
use crate::storage::read_source::ReadSource;

fn limit_exceeded() -> SqlSurfaceError {
    SqlSurfaceError::payload_too_large("too many visible objects for reg type resolution")
}

/// 可視集合の読み取り元。明示 Tx では文の読み取り元（`TxnReadSource`）に合わせる。
#[derive(Clone, Copy)]
pub(crate) enum RegSrc<'a> {
    /// 文ごとの確定済みスナップショット。
    Committed,
    /// `BEGIN` 時点のスナップショット。
    Snapshot(&'a redb::ReadTransaction),
    /// 文の時点のスナップショット（占有を遅らせる暗黙 Tx）。USAGE はこの 1 つの時点で判定する。
    Statement(&'a redb::ReadTransaction),
    /// 共有 write txn（未 commit の変更が見える）。
    Writer(&'a redb::WriteTransaction),
}

impl EngineCore {
    /// 自テナントの可視集合を `src` から作る。SCHEMA の列挙と USAGE 判定は同じ `src` で行う（不可視は載せない）。
    fn build_reg_snapshot<R: ReadSource>(
        &self,
        src: &R,
        tenant: &str,
        session: &SessionState,
        from_begin: bool,
    ) -> Result<RegSnapshot, SqlSurfaceError> {
        let to_surface = crate::catalog::table_lookup_error;
        let mut snap = RegSnapshot::default();
        for elem in session.search_path().elems() {
            if let Some(n) = crate::sql::search_path::expand_elem(session, elem) {
                if !snap.search_path.contains(&n) {
                    snap.search_path.push(n);
                }
            }
        }
        snap.udf_names = session.udfs().lowercase_names();
        let schemas = crate::catalog::namespace::schema_names_for_tenant_in_txn(src, tenant)
            .map_err(to_surface)?;
        // `BEGIN` の時点から作るときは、文の開始時点でも `USAGE` のある SCHEMA だけを見せる（最新は 1 つだけ開く）。
        let latest = (from_begin
            && crate::sql::privilege_gate::Principal::from_session(session).needs_acl_lookup())
        .then(|| self.begin_read_txn())
        .transpose()?;
        let mut visible = Vec::new();
        for (id, name) in &schemas {
            if crate::catalog::namespace::is_builtin_schema_name(name) {
                continue;
            }
            let usage = self
                .check_schema_usage_for_in_txn(src, tenant, session, *id)
                .and_then(|()| match &latest {
                    Some(l) => self.check_schema_usage_for_in_txn(l, tenant, session, *id),
                    None => Ok(()),
                });
            match usage {
                Ok(()) => {}
                Err(SqlSurfaceError::InsufficientPrivilege) => continue,
                Err(e) => return Err(e),
            }
            let remaining = MAX_REG_SNAPSHOT_ENUMS.saturating_sub(snap.enums.len());
            let keys = crate::catalog::list_enum_type_keys_in(src, *id, remaining)
                .map_err(to_surface)?
                .ok_or_else(limit_exceeded)?;
            for key in keys {
                let oid = lookup_oid_in_txn(src, tenant, OidObjectKind::EnumType, &key)
                    .map_err(to_surface)?;
                let array_oid = match oid {
                    Some(o) => lookup_oid_in_txn(
                        src,
                        tenant,
                        OidObjectKind::ArrayType,
                        &crate::catalog::oid_ddl::oid_key(o),
                    )
                    .map_err(to_surface)?,
                    None => None,
                };
                snap.enums.push(EnumEntry {
                    schema: name.clone(),
                    name: crate::catalog::namespace::relation_name_part(&key).to_string(),
                    oid,
                    array_oid,
                });
            }
            // 内部 ID は台帳の鍵の中だけで使い、可視集合・エラーへ出さない。
            let key = crate::catalog::oid_ddl::schema_ledger_key(*id).map_err(to_surface)?;
            let oid =
                lookup_oid_in_txn(src, tenant, OidObjectKind::Schema, &key).map_err(to_surface)?;
            visible.push(SchemaEntry {
                name: name.clone(),
                oid,
            });
        }
        snap.schemas = visible;
        // 出力の修飾の要否に使うので、自分の型と同名の `public` の型を先に点引きする。
        if snap.search_path.iter().any(|s| s == "public") {
            for e in &snap.enums {
                let found =
                    crate::catalog::enum_type_exists_in(src, &e.name).map_err(to_surface)?;
                snap.public_types.insert(e.name.clone(), found);
            }
        }
        Ok(snap)
    }

    /// `src` の可視集合でスコープを張って評価する。未調査の `public` の名前に当たったら同じ `src` から
    /// 点引きして評価し直す（呼び出し元が副作用のある呼び出しを拒否済みなので、再評価は安全）。
    fn execute_with_reg_scope<R: ReadSource>(
        &self,
        src: &R,
        ctx: &PolicyContext,
        session: &mut SessionState,
        validated: &ValidatedConstSelect,
        writer: Option<&redb::WriteTransaction>,
        from_begin: bool,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let mut snap =
            Arc::new(self.build_reg_snapshot(src, ctx.tenant_id(), session, from_begin)?);
        for _ in 0..=MAX_REG_PUBLIC_PROBES {
            let scope = RegScope::enter(RegMode::Values(Arc::clone(&snap)));
            let result = self.execute_const_select_src(ctx, session, validated, writer);
            let Some(name) = scope.take_public_miss() else {
                return result;
            };
            drop(scope);
            let found = crate::catalog::enum_type_exists_in(src, &name)
                .map_err(crate::catalog::table_lookup_error)?;
            Arc::make_mut(&mut snap).public_types.insert(name, found);
        }
        Err(limit_exceeded())
    }

    /// 最上位の FROM なし定数 SELECT の実行。OID 別名型を含む文だけスコープを張る。
    /// - 前提: `writer` があれば `reg_src` は同じ共有 write txn（未 commit の型も見える）
    /// - エラー: 副作用がありうる呼び出し（採番・ルーチン）と同居する文は `0A000`（状態を変える前に拒否）
    pub(crate) fn execute_const_select_top(
        &self,
        ctx: &PolicyContext,
        session: &mut SessionState,
        validated: &ValidatedConstSelect,
        writer: Option<&redb::WriteTransaction>,
        reg_src: RegSrc<'_>,
        txn_mode: Option<crate::sql::transaction::TxnAccessMode>,
    ) -> Result<crate::sql::SqlOutcome, SqlSurfaceError> {
        let _session_info = self.enter_session_info_scope(session, validated, txn_mode);
        if reg_blocked() || !crate::sql::const_select::uses_reg_types(validated) {
            return self.execute_const_select_src(ctx, session, validated, writer);
        }
        if crate::sql::const_select::calls_routine(validated, session.udfs()) {
            return Err(SqlSurfaceError::feature_not_supported(
                "reg type input and output cannot be combined with function calls that may write",
            ));
        }
        match reg_src {
            RegSrc::Writer(w) => {
                self.execute_with_reg_scope(w, ctx, session, validated, writer, false)
            }
            RegSrc::Snapshot(r) => {
                self.execute_with_reg_scope(r, ctx, session, validated, writer, true)
            }
            RegSrc::Statement(r) => {
                self.execute_with_reg_scope(r, ctx, session, validated, writer, false)
            }
            RegSrc::Committed => {
                let rt = self
                    .storage
                    .begin_read()
                    .map_err(|_| SqlSurfaceError::Internal {
                        detail: "internal error".to_string(),
                    })?;
                self.execute_with_reg_scope(rt.raw_txn(), ctx, session, validated, writer, false)
            }
        }
    }
}

#[cfg(test)]
#[path = "reg_scope_tests.rs"]
mod tests;
