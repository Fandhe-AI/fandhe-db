//! 権限検査の共通ゲート（SQL-40・SQL-23・RLS-12。設計は `docs/design/role-privilege-model.md`
//! の D4・D8・D10、経路一覧は `docs/design/privilege-check-paths.md`）。
//!
//! 権限判定の唯一の判定点。`(主体, 対象, 必要な権限)` で判定し、対象は DDL 文種と、読み取り系の文が参照する
//! relation（表・ビュー・matview）。参照先の収集と ACL 照会は [`read`] が担い、実効権限のビットを [`check`] へ渡す。
//! 呼び出し元: `core.rs` の DDL 腕（[`require_ddl`]）、`sql::ddl::require_ddl_permission`、`sql::search_path`、
//! `sql::grant_ddl`（[`bound_principal`]・[`is_owner_equivalent`]）。
//!
//! - DDL の可否は `SessionState::operator_privilege_active`（`--ddl-allowed-users` 由来。`SET ROLE` の間は外れる。Issue
//!   #4676）だけで決め、ACL・所有者は混ぜない。
//! - `&Storage`・テナント ID を取らない。カタログ照会より前に判定でき、権限の無い主体に対象の有無を示さない（存在オラクルの防止）。
//! - 拒否は固定文言の [`SqlSurfaceError::InsufficientPrivilege`]（`42501`）。ロール ID・文種名は含めない。
//! - 主体は認証層が 1 回だけ設定した値の写しで、SQL 文から書き換える経路は持たない。RLS の `PolicyContext` には触れない。
//! - オブジェクト権限（[`RequiredPrivilege::Object`]）は現在ロールが束縛されたセッションにだけ適用する。
//!   未束縛（`None`）は判定しない（`check_required` の明示の腕）。`Some(0)`（PUBLIC の予約 ID）は拒否する。
//!   運用者権限は所有者相当として全権限を持つ。
//! - 列単位の付与（ADR `docs/design/column-level-privilege.md`）: 表単位のビットで満たせれば列は見ない。満たせない
//!   `SELECT`／`INSERT`／`UPDATE`／`REFERENCES` だけが、要求した列すべてへの付与で満たせる
//!   （[`PrivilegeTarget::RelationColumns`] の `column_cover_bits`）。`DELETE` などは常に表単位。判別できない形は
//!   全列（`All`）、ビュー・疑似列 `id` は表単位（`TableOnly`）として厳しい側に倒す。

use crate::catalog::privilege::owner::OwnerGate;
use crate::sql::allowlist::SqlSurfaceError;
use crate::sql::mode::SessionState;

/// 検査主体。[`SessionState`] から導出する写しで、コンストラクタは [`Principal::from_session`] のみ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Principal {
    /// 今の現在のロールで効いている運用者権限（`--ddl-allowed-users` 由来。`SET ROLE` の間は偽）。
    operator: bool,
    /// オブジェクト権限で ACL を飛ばす所有者相当（運用者権限、または初期ロールの全権限。DDL 可否とは別。Issue #2238）。
    owner_equivalent: bool,
    /// 現在ロール ID（未束縛は `None`。`0` は PUBLIC の予約値で未束縛と同一視する）。
    current_role_id: Option<u64>,
}

impl Principal {
    /// オブジェクト権限の判定に ACL の照会が要るか（束縛済みで運用者権限を持たない主体）。
    /// 偽なら [`check`] は ACL の中身に関係なく結果が決まるので、呼び出し元は照会を省略できる。
    pub(crate) fn needs_acl_lookup(&self) -> bool {
        self.current_role_id.is_some() && !self.owner_equivalent
    }

    /// ACL の照会に使う付与先ロール ID（束縛済みのときだけ `Some`）。
    pub(crate) fn current_role_id(&self) -> Option<u64> {
        self.current_role_id
    }

    /// セッションの認証済み状態から主体を導出する。
    pub(crate) fn from_session(session: &SessionState) -> Self {
        Self {
            operator: session.operator_privilege_active(),
            owner_equivalent: session.owner_equivalent(),
            current_role_id: session.current_role_id(),
        }
    }
}

/// ゲートで判定する DDL 文種。`core.rs` の DDL 腕と 1 対 1 に対応する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DdlStatementKind {
    CreateTable,
    CreateTableAs,
    DropTable,
    AlterTable,
    CreateView,
    CreateMaterializedView,
    RefreshMaterializedView,
    DropView,
    DropMaterializedView,
    CreateIndex,
    DropIndex,
    CreateType,
    DropType,
    CreateSequence,
    DropSequence,
    AlterSequence,
    CreateTrigger,
    DropTrigger,
    CreatePolicy,
    AlterPolicy,
    DropPolicy,
    CreateRole,
    DropRole,
    CreateSchema,
    DropSchema,
    AlterSchema,
    CreateFunction,
    DropFunction,
    AlterOwner,
}

impl DdlStatementKind {
    /// 全文種（表の全域性をテストで確認するための列挙）。
    #[cfg(test)]
    pub(crate) const ALL: &'static [DdlStatementKind] = &[
        Self::CreateTable,
        Self::CreateTableAs,
        Self::DropTable,
        Self::AlterTable,
        Self::CreateView,
        Self::CreateMaterializedView,
        Self::RefreshMaterializedView,
        Self::DropView,
        Self::DropMaterializedView,
        Self::CreateIndex,
        Self::DropIndex,
        Self::CreateType,
        Self::DropType,
        Self::CreateSequence,
        Self::DropSequence,
        Self::AlterSequence,
        Self::CreateTrigger,
        Self::DropTrigger,
        Self::CreatePolicy,
        Self::AlterPolicy,
        Self::DropPolicy,
        Self::CreateRole,
        Self::DropRole,
        Self::CreateSchema,
        Self::DropSchema,
        Self::AlterSchema,
        Self::CreateFunction,
        Self::DropFunction,
        Self::AlterOwner,
    ];

    /// 文種と必要権限の表。ワイルドカード腕を使わない網羅 `match` で、文種の追加時に表の更新を強制する。
    /// 共有カタログを変える文種は運用者権限（`ServerDdl`）のまま。テナント別定義（SCHEMA・関数）の
    /// DROP・ALTER は所有者にも許す（`ServerDdlOrOwner`。ADR D6・Issue #2236）。`OWNER TO` は文種の
    /// 段では運用者権限を要求せず、所有者判定を含む実行本体（`sql::owner_ddl`）が判定する。`REFRESH MATERIALIZED VIEW` も
    /// 同じで、この段は未束縛・DDL 権限なしの主体を落とすだけ（運用者権限で `Allowed` でも、所有者の記録がある matview では
    /// 実行本体 `core/matview_subject.rs` が所有者・`MAINTAIN` を判定する。Issue #4665）。
    pub(crate) fn required_privilege(self) -> RequiredPrivilege {
        match self {
            Self::CreateTable
            | Self::CreateTableAs
            | Self::DropTable
            | Self::AlterTable
            | Self::CreateView
            | Self::CreateMaterializedView
            | Self::DropView
            | Self::DropMaterializedView
            | Self::CreateIndex
            | Self::DropIndex
            | Self::CreateType
            | Self::DropType
            | Self::CreateSequence
            | Self::DropSequence
            | Self::AlterSequence
            | Self::CreateTrigger
            | Self::DropTrigger
            | Self::CreatePolicy
            | Self::AlterPolicy
            | Self::DropPolicy
            | Self::CreateRole
            | Self::DropRole
            | Self::CreateSchema
            | Self::CreateFunction => RequiredPrivilege::ServerDdl,
            Self::DropSchema
            | Self::AlterSchema
            | Self::DropFunction
            | Self::AlterOwner
            | Self::RefreshMaterializedView => RequiredPrivilege::ServerDdlOrOwner,
        }
    }
}

/// 判定に必要な権限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequiredPrivilege {
    /// 全テナント共有カタログを変更する運用者権限（`--ddl-allowed-users`）。
    ServerDdl,
    /// relation への表単位のオブジェクト権限（`catalog::privilege::PRIV_*` ビットの集合。全ビットが必要）。
    /// 後続の #1968（DML）・#1969（COPY）が同じ variant を使う。
    Object { bits: u16 },
    /// 運用者権限、またはテナント別定義（SCHEMA・関数）の所有者（Issue #2236）。所有者かどうかは
    /// カタログを引かないと決まらないため、ゲートは [`GateDecision::OwnerCheckRequired`] を返し、
    /// 実行本体が書き込み txn の中で判定する。
    ServerDdlOrOwner,
}

/// ゲートの判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateDecision {
    /// 運用者権限で許可（所有者検査は不要）。
    Allowed,
    /// 束縛ロール `role_id` が対象の所有者であることを、実行本体が write txn 内で確認する。
    OwnerCheckRequired(u64),
}

impl GateDecision {
    /// 実行本体（write txn 内）へ渡す所有者検査の要求へ変換する。
    pub(crate) fn owner_gate(self) -> OwnerGate {
        match self {
            Self::Allowed => OwnerGate::Skip,
            Self::OwnerCheckRequired(role_id) => OwnerGate::RequireOwner(role_id),
        }
    }
}

/// 判定の対象。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivilegeTarget {
    /// DDL 文種。
    Ddl(DdlStatementKind),
    /// relation（表・ビュー・matview）。`granted_bits` は呼び出し元が ACL から解決した実効権限
    /// （現在ロールの INHERIT 閉包への付与と PUBLIC の和。表単位の行だけで、列単位の付与は含めない）。
    /// 列単位の付与を考慮する判定は [`PrivilegeTarget::RelationColumns`]。
    Relation {
        required_bits: u16,
        granted_bits: u16,
    },
    /// 列単位の付与を考慮する relation の判定（Issue #2083）。`column_cover_bits` は、表単位では満たせない
    /// 要求ビットのうち、要求した列すべてへの列単位の付与で満たせたもの（呼び出し元が
    /// [`columns::cover_bits`] で計算する。所有する値を持たず `Copy` を保つ）。
    RelationColumns {
        required_bits: u16,
        granted_bits: u16,
        column_cover_bits: u16,
    },
}

/// 権限判定の唯一の関数。権限不足は固定文言の `42501`（fail-closed）。
/// `RequiredPrivilege` に variant を足したときは、未実装の判定を `Ok` に倒さず拒否側にする
/// （ワイルドカード腕を置かない）。
pub(crate) fn check(
    principal: &Principal,
    target: PrivilegeTarget,
) -> Result<GateDecision, SqlSurfaceError> {
    match target {
        PrivilegeTarget::Ddl(kind) => check_required(principal, kind.required_privilege(), 0),
        PrivilegeTarget::Relation {
            required_bits,
            granted_bits,
        } => check_required(
            principal,
            RequiredPrivilege::Object {
                bits: required_bits,
            },
            granted_bits,
        ),
        PrivilegeTarget::RelationColumns {
            required_bits,
            granted_bits,
            column_cover_bits,
        } => check_required(
            principal,
            RequiredPrivilege::Object {
                bits: required_bits,
            },
            granted_bits | column_cover_bits,
        ),
    }
}

fn check_required(
    principal: &Principal,
    required: RequiredPrivilege,
    granted_bits: u16,
) -> Result<GateDecision, SqlSurfaceError> {
    match required {
        RequiredPrivilege::Object { bits } => match principal.current_role_id {
            // 現在ロールが未束縛の主体（#1971 まで本番のセッションはすべてここ）。オブジェクト権限は判定しない。
            None => Ok(GateDecision::Allowed),
            // PUBLIC の予約 ID は主体になれない（`bound_principal` と同じく拒否）。
            Some(0) => Err(SqlSurfaceError::RelationPermissionDenied),
            Some(_) => {
                if principal.owner_equivalent || (bits != 0 && granted_bits & bits == bits) {
                    Ok(GateDecision::Allowed)
                } else {
                    Err(SqlSurfaceError::RelationPermissionDenied)
                }
            }
        },
        RequiredPrivilege::ServerDdl => {
            if principal.operator {
                Ok(GateDecision::Allowed)
            } else {
                Err(SqlSurfaceError::InsufficientPrivilege)
            }
        }
        RequiredPrivilege::ServerDdlOrOwner => {
            if principal.operator {
                return Ok(GateDecision::Allowed);
            }
            // 未束縛はカタログを引く前に拒否する（存在オラクルの防止）。
            match principal.current_role_id {
                Some(id) if id != 0 => Ok(GateDecision::OwnerCheckRequired(id)),
                _ => Err(SqlSurfaceError::InsufficientPrivilege),
            }
        }
    }
}

/// `core.rs` の DDL 腕から呼ぶ。文種付きで [`check`] を経由する。所有者検査を要する判定
/// （[`GateDecision::OwnerCheckRequired`]）は、所有者検査を持たない呼び出し元では拒否に倒す。
pub(crate) fn require_ddl(
    session: &SessionState,
    kind: DdlStatementKind,
) -> Result<(), SqlSurfaceError> {
    match require_ddl_or_owner(session, kind)? {
        GateDecision::Allowed => Ok(()),
        GateDecision::OwnerCheckRequired(_) => Err(SqlSurfaceError::InsufficientPrivilege),
    }
}

/// 所有者検査を実行本体が担う腕（`DROP SCHEMA`・`ALTER SCHEMA`・`DROP FUNCTION`・`OWNER TO`）から呼ぶ。
/// 運用者権限があれば `Allowed`、束縛ロールだけなら `OwnerCheckRequired`、未束縛は `42501`。
pub(crate) fn require_ddl_or_owner(
    session: &SessionState,
    kind: DdlStatementKind,
) -> Result<GateDecision, SqlSurfaceError> {
    check(
        &Principal::from_session(session),
        PrivilegeTarget::Ddl(kind),
    )
}

/// 文種を特定しない呼び出し（`require_ddl_permission` のファサード・束ねた腕）用。
/// 必要権限 `ServerDdl` を直接判定し、結果は [`require_ddl`] と常に一致する。
pub(crate) fn require_server_ddl(session: &SessionState) -> Result<(), SqlSurfaceError> {
    check_required(
        &Principal::from_session(session),
        RequiredPrivilege::ServerDdl,
        0,
    )
    .map(|_| ())
}

/// 現在ロールの束縛判定。未束縛と PUBLIC の予約 ID `0` は `42501`（カタログ照会・`0A000` より前）。
pub(crate) fn bound_principal(session: &SessionState) -> Result<u64, SqlSurfaceError> {
    match Principal::from_session(session).current_role_id {
        Some(id) if id != 0 => Ok(id),
        _ => Err(SqlSurfaceError::InsufficientPrivilege),
    }
}

/// 運用者権限、または初期ロールの全権限による「所有者相当」の判定（どちらも現在ロール＝セッションのロールのとき
/// だけ。Issue #2238・#4676。DDL の可否とは別軸）。実際のオブジェクト所有者（#2236）は、これとは別に所有者行で判定して
/// 加算する（縮めない。ADR O1）。
pub(crate) fn is_owner_equivalent(session: &SessionState) -> bool {
    session.owner_equivalent()
}

pub(crate) mod columns;
pub(crate) mod copy;
pub(crate) mod deferred;
pub(crate) mod lock;
pub(crate) mod read;
pub(crate) mod view_body;
pub(crate) mod view_definitions;
pub(crate) mod write;
#[cfg(test)]
mod writer_inventory_tests;
pub(crate) mod writer_recheck;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod statement_start_sites_tests;
