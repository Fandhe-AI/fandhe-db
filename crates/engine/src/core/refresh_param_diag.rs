//! 準備済み文の再 Parse の照合（`EngineCore::refresh_prepared_src_view`）が `$n` の型の食い違いを見つけたとき、
//! 拒否の SQLSTATE を PostgreSQL の再計画に揃えて細かくする診断（Issue #3824・SQL-80 のポインタ。設計記録:
//! `docs/design/explicit-transaction.md`）。
//!
//! 呼び出し元は `refresh_prepared_src_view` の `param_types` 食い違いの分岐（版が食い違うときだけ）で、Bind・Describe(S) が通る。
//! Issue #3823 で、Parse 時の型を宣言にした再解析が成功しガードを通る形に限り受理する（PostgreSQL は Bind で引数の型を
//! Parse 時のまま再計画する）。それ以外は拒否のまま（fail-closed）。判定順は次のとおり。
//!
//! 1. Parse 時に列へ解決していた `$n` が再 Parse で列に解決できなくなった（列を引けない出現がある）なら、名前を含まない
//!    固定文言の `42703`（[`SqlSurfaceError::PreparedColumnVanished`]）。
//! 2. Parse 時の型を宣言として再 Parse し直し、返ったエラーが型の食い違い（`42804`・`42883`）ならそれを返す。
//! 3. 再 Parse が成功し、route が Plain・件数一致・型の変わった各スロットが列型のまま（共有 `$n` の統合失敗などで
//!    `Text`・`Declared` へ倒れていない）なら受理する。型の変わったスロットだけを宣言にする（無関係なスロットに
//!    値検証を足さない）。
//! 4. それ以外（許可リスト外のエラー・宣言へ写せない型・ガード違反）は従来どおり `0A000`。
//!
//! 判定に使うのは再 Parse が自テナントの重ね見で計算した結果だけで、新しいカタログ照会を足さない
//! （他テナントの存在情報を応答へ出さない）。

use super::{EngineCore, PathSnap, PreparedSql};
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::exec::ColumnMeta;
use crate::sql::mode::SessionState;
use crate::sql::params::{DeclaredParamType, PreparedParamType};
use crate::sql::txn_overlay::NonTableProbe;

/// 列に解決していたスロットが、再 Parse で列に解決できなくなった（`Text`・`Declared`・`VectorText` へ倒れた）か。
/// 倒れたスロットが列を引けなかった出現を持つ（`new_unresolved`）ときだけ「消えた」と認める。共有 `$n` の型の統合失敗
/// （列は在るが種別が割れた）でも `Text` へ倒れるため、型の変化だけでは消失と推定しない。
/// 件数が違う場合は判定しない（`false`）。
pub(super) fn vanished_param_column(
    old: &[PreparedParamType],
    new: &[PreparedParamType],
    new_unresolved: &[bool],
) -> bool {
    old.len() == new.len()
        && old.len() == new_unresolved.len()
        && old.iter().zip(new).zip(new_unresolved).any(|((o, n), u)| {
            *u && matches!(o, PreparedParamType::Column(ColumnMeta::Scalar { .. }))
                && !matches!(n, PreparedParamType::Column(_))
        })
}

/// Parse 時に公告した型を宣言型へ写す（wire-server が公告する OID と同じ規則）。宣言があればそれを優先する。
/// 写せない型（ベクトル系・配列・ENUM・BIT・式列）は `None`（再解析を諦めて `0A000` に倒す）。
pub(super) fn declared_from_advertised(
    advertised: &PreparedParamType,
    declared: Option<DeclaredParamType>,
) -> Option<DeclaredParamType> {
    use crate::catalog::ColumnType as C;
    use DeclaredParamType as D;
    if declared.is_some() {
        return declared;
    }
    match advertised {
        PreparedParamType::Text => Some(D::Text),
        PreparedParamType::VectorText => None,
        PreparedParamType::Declared(d) => Some(*d),
        PreparedParamType::Column(ColumnMeta::Id) => Some(D::Numeric),
        PreparedParamType::Column(ColumnMeta::Scalar { ty, .. }) => match ty {
            C::Text => Some(D::Text),
            C::Varchar(_) => Some(D::Varchar),
            C::Bpchar(_) => Some(D::Bpchar),
            C::SmallInt => Some(D::Int2),
            C::Integer => Some(D::Int4),
            C::BigInt => Some(D::Int8),
            C::Real => Some(D::Float4),
            C::Double => Some(D::Float8),
            C::Boolean => Some(D::Bool),
            C::Numeric { .. } => Some(D::Numeric),
            C::Date => Some(D::Date),
            C::Timestamp => Some(D::Timestamp),
            C::TimestampTz => Some(D::TimestampTz),
            C::Interval => Some(D::Interval),
            C::Time => Some(D::Time),
            C::Bytea => Some(D::Bytea),
            C::Uuid => Some(D::Uuid),
            C::Json => Some(D::Json),
            C::Jsonb => Some(D::Jsonb),
            _ => None,
        },
        PreparedParamType::Column(_) => None,
    }
}

/// 再解析のエラーのうち、そのまま返してよい型の食い違い（名前を含まない `$n` と型名だけの文言）。
pub(super) fn is_passthrough_type_error(e: &SqlSurfaceError) -> bool {
    matches!(
        e,
        SqlSurfaceError::DatatypeMismatch { .. } | SqlSurfaceError::UndefinedFunction { .. }
    )
}

/// 型の変わった `$n` の再解析の結果（[`EngineCore::resolve_param_type_change`] の返り値）。
pub(super) enum ParamTypeChangeOutcome {
    /// Parse 時の型を宣言にした再解析が成功し、受理のガードも通った。呼び出し元は再 Parse した文を後段へ進める。
    Accept(Box<PreparedSql>),
    /// 従来どおりの拒否（`0A000`・`42703`・`42804`・`42883`）。
    Reject(SqlSurfaceError),
}

/// 再解析の宣言列を組む。Parse 時と型が変わったスロットにだけ Parse 時の型を宣言として写し、
/// 変わっていないスロットは元の宣言のままにする（型の変わらないスロットへ Bind の値検証を新しく加えない）。
/// 変わったスロットが宣言へ写せない型（ベクトル・配列・ENUM 等）なら `None`（`0A000` に倒す）。
pub(super) fn replan_declarations(
    old: &[PreparedParamType],
    new: &[PreparedParamType],
    declared: &[Option<DeclaredParamType>],
) -> Option<Vec<Option<DeclaredParamType>>> {
    if old.len() != new.len() || old.len() != declared.len() {
        return None;
    }
    let mut out = Vec::with_capacity(old.len());
    for ((o, n), d) in old.iter().zip(new).zip(declared) {
        if o == n {
            out.push(*d);
        } else {
            out.push(Some(declared_from_advertised(o, *d)?));
        }
    }
    Some(out)
}

/// 受理のガード。変わった各スロットが再解析後も 1 つの列型へ推論できていること、かつ件数が同じであること。
/// `Text`・`VectorText`・`Declared` への倒れ（共有 `$n` の統合失敗など）は受理しない（fail-closed）。
pub(super) fn replan_guard_passes(old: &[PreparedParamType], new: &[PreparedParamType]) -> bool {
    old.len() == new.len()
        && old
            .iter()
            .zip(new)
            .all(|(o, n)| o == n || matches!(n, PreparedParamType::Column(_)))
}

impl EngineCore {
    /// `$n` の型が Parse 時から変わった準備済み文を、Parse 時の型で再解析して受理するか拒否する（Issue #3823・#3824）。
    /// `fallback` は従来の拒否（`0A000`）。受理は「再解析が成功し、ガードを通る」ときだけ（fail-closed）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn resolve_param_type_change(
        &self,
        session: &SessionState,
        prepared: &PreparedSql,
        new_types: &[PreparedParamType],
        new_unresolved: &[bool],
        source_sql: &str,
        path_src: Option<PathSnap<'_>>,
        probe: Option<&dyn NonTableProbe>,
        fallback: SqlSurfaceError,
        acl_src: crate::sql::privilege_gate::read::AclSource<'_>,
    ) -> ParamTypeChangeOutcome {
        use ParamTypeChangeOutcome::{Accept, Reject};
        if vanished_param_column(&prepared.param_types, new_types, new_unresolved) {
            return Reject(SqlSurfaceError::PreparedColumnVanished);
        }
        let Some(decl) = replan_declarations(&prepared.param_types, new_types, &prepared.declared)
        else {
            return Reject(fallback);
        };
        let _session_tz_scope =
            crate::datetime::SessionTimeZoneScope::enter(session.time_zone().clone());
        match self.parse_sql_prepared_in_session_inner(
            session,
            source_sql,
            &decl,
            path_src,
            probe,
            &std::cell::Cell::new(false),
            acl_src,
        ) {
            Err(e) if is_passthrough_type_error(&e) => Reject(e),
            Ok(re)
                if matches!(re.route, crate::core::temp_route::PreparedRoute::Plain)
                    && re.param_count == prepared.param_count
                    && replan_guard_passes(&prepared.param_types, &re.param_types) =>
            {
                Accept(Box::new(re))
            }
            _ => Reject(fallback),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnType;

    fn scalar(ty: ColumnType) -> PreparedParamType {
        PreparedParamType::Column(ColumnMeta::Scalar {
            name: "k".to_string(),
            ty,
        })
    }

    #[test]
    fn vanished_when_a_scalar_column_slot_falls_back_with_an_unresolved_occurrence() {
        let old = [
            PreparedParamType::Column(ColumnMeta::Id),
            scalar(ColumnType::Text),
        ];
        let hit = [false, true];
        assert!(vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Text
            ],
            &hit
        ));
        assert!(vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Declared(DeclaredParamType::Text)
            ],
            &hit
        ));
        // 列を引けない出現が無い（共有 `$n` の統合失敗）・列のまま・件数違いは「消えた」ではない。
        assert!(!vanished_param_column(
            &old,
            &[
                PreparedParamType::Column(ColumnMeta::Id),
                PreparedParamType::Text
            ],
            &[false, false]
        ));
        assert!(!vanished_param_column(
            &old,
            &[PreparedParamType::Text, scalar(ColumnType::BigInt)],
            &[true, true]
        ));
        assert!(!vanished_param_column(
            &old,
            &[PreparedParamType::Text],
            &[true]
        ));
        assert!(!vanished_param_column(
            &[PreparedParamType::Text],
            &[PreparedParamType::VectorText],
            &[true]
        ));
    }

    #[test]
    fn declared_mapping_follows_the_advertised_oid_rules() {
        use DeclaredParamType as D;
        let m = |t: ColumnType| declared_from_advertised(&scalar(t), None);
        assert_eq!(m(ColumnType::Integer), Some(D::Int4));
        assert_eq!(m(ColumnType::BigInt), Some(D::Int8));
        assert_eq!(m(ColumnType::SmallInt), Some(D::Int2));
        assert_eq!(m(ColumnType::Text), Some(D::Text));
        assert_eq!(m(ColumnType::Varchar(None)), Some(D::Varchar));
        assert_eq!(m(ColumnType::Boolean), Some(D::Bool));
        assert_eq!(m(ColumnType::Vector(3)), None);
        assert_eq!(
            declared_from_advertised(&PreparedParamType::Column(ColumnMeta::Id), None),
            Some(D::Numeric)
        );
        assert_eq!(
            declared_from_advertised(&PreparedParamType::Text, None),
            Some(D::Text)
        );
        assert_eq!(
            declared_from_advertised(&PreparedParamType::VectorText, None),
            None
        );
        // 宣言があれば推論型より優先する。
        assert_eq!(
            declared_from_advertised(&scalar(ColumnType::Text), Some(D::Int8)),
            Some(D::Int8)
        );
    }

    #[test]
    fn only_type_mismatch_errors_pass_through() {
        assert!(is_passthrough_type_error(
            &SqlSurfaceError::DatatypeMismatch {
                detail: String::new()
            }
        ));
        assert!(!is_passthrough_type_error(
            &SqlSurfaceError::PreparedColumnVanished
        ));
        assert!(!is_passthrough_type_error(
            &EngineCore::refresh_incompatible()
        ));
    }

    #[test]
    fn replan_declarations_cover_only_changed_slots() {
        use DeclaredParamType as D;
        let old = [scalar(ColumnType::Integer), scalar(ColumnType::Text)];
        let new = [scalar(ColumnType::BigInt), scalar(ColumnType::Text)];
        assert_eq!(
            replan_declarations(&old, &new, &[None, None]),
            Some(vec![Some(D::Int4), None])
        );
        // 変わっていないスロットの宣言は保つ。変わったスロットは元の宣言を優先する。
        assert_eq!(
            replan_declarations(&old, &new, &[Some(D::Int8), Some(D::Text)]),
            Some(vec![Some(D::Int8), Some(D::Text)])
        );
        // 変わったスロットが写せない型なら None。
        let vec_old = [scalar(ColumnType::Vector(3))];
        assert_eq!(
            replan_declarations(&vec_old, &[scalar(ColumnType::Text)], &[None]),
            None
        );
        assert_eq!(replan_declarations(&old, &new[..1], &[None, None]), None);
    }

    #[test]
    fn replan_guard_requires_changed_slots_to_stay_column_typed() {
        let old = [scalar(ColumnType::Integer), scalar(ColumnType::Text)];
        assert!(replan_guard_passes(
            &old,
            &[scalar(ColumnType::BigInt), scalar(ColumnType::Text)]
        ));
        assert!(!replan_guard_passes(
            &old,
            &[PreparedParamType::Text, scalar(ColumnType::Text)]
        ));
        assert!(!replan_guard_passes(
            &old,
            &[
                PreparedParamType::Declared(DeclaredParamType::Int4),
                scalar(ColumnType::Text)
            ]
        ));
        assert!(!replan_guard_passes(
            &old,
            &[PreparedParamType::VectorText, scalar(ColumnType::Text)]
        ));
        assert!(!replan_guard_passes(&old, &old[..1]));
    }
}
