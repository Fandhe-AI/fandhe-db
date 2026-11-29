//! DROP の依存オブジェクト列挙層（TABLE-37 のポインタ・Issue #1640。親: #1638）。
//!
//! 役割: DROP 文の対象（[`DropTarget`]。複数指定可）に依存するオブジェクトを、名前つきで・
//! 推移的に・決定的な順序で列挙する（[`enumerate_drop_dependents_in_txn`]）。従来の依存検査は
//! 種別ごと（`Storage::drop_table`・`drop_view`・`drop_index` の一意索引分岐・`drop_enum_type`）
//! に散在し「1 件でも依存があれば `2BP01`」という真偽しか返せなかった。本層は #1641
//! （CASCADE の適用は Issue #1641 で `drop_tables`・`drop_view_with_behavior` に結線済み）と #1639（複数指定の原子実行）が共通に使う前段で、
//! **列挙のみ**を担う。削除の適用・`2BP01` の判定切り替え・NOTICE 送出・SQL 構文は持たない
//! （既存の DROP／ALTER の挙動は変えない）。
//!
//! 呼び出し元の想定: `Storage::drop_*` と同じ write txn 内で呼び（TOCTOU 回避）、読み取りのみ
//! 行う。カタログ表（`CATALOG_TABLE`／`VIEWS_TABLE`／`INDEX_CATALOG_TABLE`／`ENUM_TYPES_TABLE`）
//! だけを読み、`user_rows/*` など行ストアには触れないため、他テナントの行の有無は結果に
//! 影響しない（`TRUNCATE` の対象閉包 [`truncate_closure_in_txn`]、Issue #1644 も同じ読み取り専用契約）。返す名前は内部判断用で、エラー文言や wire へ出すかどうかは呼び出し元（#1641）が決める。
//!
//! 依存に数えないもの: 表に付随するオブジェクト（その表自身の索引・PK・UNIQUE・CHECK・
//! 自己参照を含む自分が持つ FK）は表と一緒に消える付随物であり、依存ではない
//! （PostgreSQL の挙動に合わせる。本層は付随する索引名を別途返さない。必要なら呼び出し元が
//! `INDEX_CATALOG_TABLE` から表名で引く）。
//!
//! 根集合の除外: 依存先が同じ文で DROP する対象（根集合）に含まれるなら、列挙結果に入れない
//! （参照元の表ごと消える FK、同時に消えるビュー、同時に消える表の列）。ただし辺
//! （`(依存される側, Target(根))`）は残す。残るオブジェクトが根に依存される関係を失うと、
//! 削除順の入力として使う `edges` が不完全になるため。
//!
//! 走査: 再帰せず明示スタックと訪問済み集合で反復する（深い連鎖でスタックを消費しない）。
//! 子は名前順、出力は帰りがけ順で「依存する側が先」。ビューの循環は構造上作れない
//! （`create_view` が拒否する）ため、検出した場合はカタログ破損として
//! [`CatalogError::CorruptSchema`]。走査量は上限で頭打ちにし、超過・decode 失敗は `Err`
//! （fail-closed）。判定を列単位で正確にできない要素（本文を再検証できないビュー、評価後射影形
//! ビュー）は依存に加えたうえで [`DependencyClosure::conservative`] を立てる（黙って省かない）。
//!
//! UDF 参照: 現状は辺が構造的に存在しない。UDF はセッション単位で永続化されず
//! （`sql::udf_call::UdfRegistry`）、永続オブジェクト（ビュー本文・CHECK・索引）は作成時に
//! 非組み込み呼び出しを拒否するため、永続オブジェクトが UDF に依存することがない。永続関数
//! （SQL-66〜68 のポインタ）を導入する際に、ここへ辺を追加する。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use redb::ReadableTable;

use super::{
    decode_index_def, decode_view_def, dependent_tables_in_txn, exposed_columns_of_view,
    foreign_keys_relying_on_unique_columns_in_txn, referencing_foreign_keys_in_txn,
    require_table_schema_write_any_identity, view_body_shape, view_def_dependence_on, CatalogError,
    ColumnType, ForeignKeyDef, IndexDef, Result, TableSchema, ViewDef, ViewDependence,
    ViewExposure, CATALOG_TABLE, ENUM_TYPES_TABLE, INDEX_CATALOG_TABLE, MAX_LIST_TABLES, MAX_VIEWS,
    MAX_VIEW_CHAIN_WALK, VIEWS_TABLE,
};

/// 走査で訪問するオブジェクト数・記録する辺数の上限（本リポの実装既定値。DoS 対策として
/// 無制限の `Vec`／集合を確保しないための頭打ち）。ちょうど上限までは通す。
const MAX_DEPENDENCY_WALK: usize = MAX_LIST_TABLES * 2;

/// DROP 文が指定する根（TABLE-37）。複数指定はスライスで渡す。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DropTarget {
    Table(String),
    View(String),
    /// matview（TABLE-42 (5)、Issue #1667）。
    MaterializedView(String),
    // `Index`／`EnumType` は列挙のみ対応済みで、`DROP INDEX／TYPE ... CASCADE` の適用は
    // 未対応（Issue #1641 の対象外）。適用側が結線されるまでは単体テストのみが構築する。
    #[allow(dead_code)]
    Index(String),
    #[allow(dead_code)]
    EnumType(String),
}

/// `TRUNCATE` の対象表集合（SQL-48 (2)、Issue #1644）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TruncateClosure {
    /// 実際に空にする表の全体。利用者が書いた表（文中の順）に、CASCADE で加わった表
    /// （発見順・同じ親の子は名前順）が続く。重複しない。
    pub tables: Vec<String>,
    /// `tables` のうち CASCADE で加わった表（通知用。順序は `tables` と同じ）。
    pub cascaded: Vec<String>,
}

/// [`truncate_closure_in_txn`] の失敗。
#[derive(Debug)]
pub(crate) enum TruncateClosureError {
    /// RESTRICT で、`table` を指定外の表 `referencing_table` の FK が参照している。
    Referenced {
        table: String,
        referencing_table: String,
    },
    /// カタログ読み取りの失敗・走査上限超過（fail-closed に全体 abort する）。
    Catalog(CatalogError),
}

impl From<CatalogError> for TruncateClosureError {
    fn from(e: CatalogError) -> Self {
        Self::Catalog(e)
    }
}

/// `TRUNCATE` の対象表 `tables` に対し、FK で参照している表を推移的に求める（SQL-48 (2)）。
///
/// 呼び出し元は `tenant::truncate_tables_unchecked`（行の削除より前の同一 write txn 内）。
/// 判定材料はカタログの FK 宣言だけで行ストアには触れないため、他テナントの行の有無は
/// 結果に影響しない（存在オラクルにならない）。自己参照 FK は依存に数えない。
/// `Restrict` は指定外の参照元が 1 つでもあれば最初の違反（文中の順の表 → 名前順の参照元）で
/// [`TruncateClosureError::Referenced`]。`Cascade` は参照元を対象へ加えて走査を続ける。
/// 再帰せずキューで反復し、対象数が [`MAX_LIST_TABLES`] を超えたら `Err`（DoS 対策）。
pub(crate) fn truncate_closure_in_txn(
    write_txn: &redb::WriteTransaction,
    tables: &[String],
    behavior: super::DropBehavior,
) -> std::result::Result<TruncateClosure, TruncateClosureError> {
    truncate_closure_scan_in_txn(write_txn, tables, behavior, false)
}

/// [`truncate_closure_in_txn`] の、各表の逆参照の走査に間引き付きの中断確認（`57014`）を入れた版（Issue #3546。
/// DDL 済みの Tx のトリガの事前判定だけが使う。既存の `TRUNCATE` の実行・他の呼び出しは変えない）。
pub(crate) fn truncate_closure_interruptible_in_txn(
    write_txn: &redb::WriteTransaction,
    tables: &[String],
    behavior: super::DropBehavior,
) -> std::result::Result<TruncateClosure, TruncateClosureError> {
    truncate_closure_scan_in_txn(write_txn, tables, behavior, true)
}

/// 中断確認の有無を切り替える本体（`interruptible` が偽なら従来と完全に同一）。
fn truncate_closure_scan_in_txn(
    write_txn: &redb::WriteTransaction,
    tables: &[String],
    behavior: super::DropBehavior,
    interruptible: bool,
) -> std::result::Result<TruncateClosure, TruncateClosureError> {
    let mut all: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for t in tables {
        if seen.insert(t.clone()) {
            all.push(t.clone());
        }
    }
    let explicit_len = all.len();
    let mut cursor = 0usize;
    while let Some(parent) = all.get(cursor).cloned() {
        cursor += 1;
        if interruptible {
            crate::interrupt::check_reason_at("truncate_closure")
                .map_err(CatalogError::Interrupted)?;
        }
        let referencing = if interruptible {
            super::referencing_foreign_keys_interruptible_in_txn(write_txn, &parent)?
        } else {
            referencing_foreign_keys_in_txn(write_txn, &parent)?
        };
        let mut children: Vec<String> = referencing
            .into_iter()
            .map(|(child, _)| child.name)
            .filter(|name| *name != parent)
            .collect();
        children.sort();
        children.dedup();
        for child in children {
            if seen.contains(&child) {
                continue;
            }
            if behavior == super::DropBehavior::Restrict {
                return Err(TruncateClosureError::Referenced {
                    table: parent,
                    referencing_table: child,
                });
            }
            if all.len() >= MAX_LIST_TABLES {
                return Err(CatalogError::Invalid(format!(
                    "too many tables: TRUNCATE CASCADE exceeds {MAX_LIST_TABLES}"
                ))
                .into());
            }
            seen.insert(child.clone());
            all.push(child);
        }
    }
    let cascaded = all.get(explicit_len..).unwrap_or(&[]).to_vec();
    Ok(TruncateClosure {
        tables: all,
        cascaded,
    })
}

/// 根に依存するオブジェクト。`Ord` は決定的な整列に使う。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DependentObject {
    /// ビュー全体が依存する。
    View { name: String },
    /// 他表の FK 制約。参照元の表は残り、制約だけが依存する。
    ForeignKey { table: String, constraint: String },
    /// ENUM 型を使う列（表は残り、列が依存する）。
    Column { table: String, column: String },
    /// matview 全体が依存する（`base_relations` に依存元を含むもの。TABLE-42 (5)、Issue #1667）。
    /// 削除順の整列で既存の種別の後ろに並ぶよう末尾に置く。
    MaterializedView { name: String },
}

/// 辺の端点（向きは [`DependencyClosure::edges`] 参照）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DependencyNode {
    Target(DropTarget),
    Object(DependentObject),
}

/// 列挙結果（TABLE-37）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct DependencyClosure {
    /// 依存オブジェクト。削除順（依存する側が先）で、決定的に並ぶ。重複しない。
    pub objects: Vec<DependentObject>,
    /// `(依存される側, 依存する側)` の辺。NOTICE の文面と順序決定に使う。
    pub edges: BTreeSet<(DependencyNode, DependencyNode)>,
    /// 列単位で正確に判定できず、保守的に「依存あり」とした要素があるか
    /// （本文を再検証できないビュー・評価後射影形ビュー）。呼び出し元は CASCADE を拒否するなど
    /// fail-closed に扱える。
    pub conservative: bool,
}

/// 子の候補。`soft` は「本文を再検証できないため依存とみなした」辺で、循環に見えても
/// 破損とは扱わず黙って打ち切る（保守フラグは別途立っている）。
#[derive(Debug, Clone)]
struct Child {
    obj: DependentObject,
    soft: bool,
    /// 依存側が同じ文の根集合の要素（そのビュー・表）である場合の根。`objects` には入れず
    /// 辺（`(依存される側, Target(根))`）だけを出す（削除順の入力として、残るオブジェクトが
    /// まだ根に依存されている関係を `edges` から失わないため）。
    root: Option<DropTarget>,
}

/// 走査中の 1 オブジェクト分の状態（明示スタックの要素）。
struct Frame {
    node: DependencyNode,
    children: Vec<Child>,
    next: usize,
}

/// `targets` の依存を推移的に列挙する。読み取りのみで何も書かない。根が存在しなければ
/// 種類ごとの `*NotFound`（種類不一致の `42809` は既存 DROP 経路の判定に委ねる）。
pub(crate) fn enumerate_drop_dependents_in_txn(
    write_txn: &redb::WriteTransaction,
    targets: &[DropTarget],
) -> Result<DependencyClosure> {
    let roots: BTreeSet<DropTarget> = targets.iter().cloned().collect();
    for root in &roots {
        require_root_exists(write_txn, root)?;
    }
    let mut walker = Walker {
        write_txn,
        views: load_views(write_txn)?,
        root_tables: roots
            .iter()
            .filter_map(|t| match t {
                DropTarget::Table(n) => Some(n.clone()),
                _ => None,
            })
            .collect(),
        root_views: roots
            .iter()
            .filter_map(|t| match t {
                DropTarget::View(n) => Some(n.clone()),
                _ => None,
            })
            .collect(),
        matviews: crate::catalog::materialized::load_materialized_view_bases_in_txn(write_txn)?,
        root_matviews: roots
            .iter()
            .filter_map(|t| match t {
                DropTarget::MaterializedView(n) => Some(n.clone()),
                _ => None,
            })
            .collect(),
        conservative: false,
    };

    let mut closure = DependencyClosure::default();
    let mut visited: BTreeSet<DependentObject> = BTreeSet::new();
    let mut on_stack: BTreeSet<DependentObject> = BTreeSet::new();
    // 本文を確認できた（soft でない）ビュー→ビュー辺。根ビューは `continue` で辺だけになり
    // `on_stack` 検査を通らないため、根を経由する循環（v1→v2→v1）はこの辺集合で最後に検出する。
    let mut hard_view_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for root in roots {
        let node = DependencyNode::Target(root);
        let children = walker.children(&node)?;
        let mut stack = vec![Frame {
            node,
            children,
            next: 0,
        }];
        while let Some(top) = stack.last_mut() {
            if let Some(child) = top.children.get(top.next).cloned() {
                top.next = top.next.saturating_add(1);
                let parent = top.node.clone();
                if let (false, Some(from), DependentObject::View { name: to }) =
                    (child.soft, view_name_of(&parent), &child.obj)
                {
                    if hard_view_edges.values().map(BTreeSet::len).sum::<usize>()
                        >= MAX_DEPENDENCY_WALK
                    {
                        return Err(walk_limit_error());
                    }
                    hard_view_edges
                        .entry(from.to_string())
                        .or_default()
                        .insert(to.clone());
                }
                if let Some(root) = child.root {
                    // 依存側が根: オブジェクトには入れず辺だけ残す（根自体は最上位ループが走査する）。
                    if closure.edges.len() >= MAX_DEPENDENCY_WALK {
                        return Err(walk_limit_error());
                    }
                    closure.edges.insert((parent, DependencyNode::Target(root)));
                    continue;
                }
                if on_stack.contains(&child.obj) {
                    if child.soft {
                        continue;
                    }
                    return Err(CatalogError::CorruptSchema(
                        "dependency cycle detected".to_string(),
                    ));
                }
                if closure.edges.len() >= MAX_DEPENDENCY_WALK {
                    return Err(walk_limit_error());
                }
                let child_node = DependencyNode::Object(child.obj.clone());
                closure.edges.insert((parent, child_node.clone()));
                if visited.contains(&child.obj) {
                    continue;
                }
                if visited.len() >= MAX_DEPENDENCY_WALK {
                    return Err(walk_limit_error());
                }
                visited.insert(child.obj.clone());
                on_stack.insert(child.obj);
                let grandchildren = walker.children(&child_node)?;
                stack.push(Frame {
                    node: child_node,
                    children: grandchildren,
                    next: 0,
                });
            } else if let Some(done) = stack.pop() {
                if let DependencyNode::Object(obj) = done.node {
                    on_stack.remove(&obj);
                    closure.objects.push(obj);
                }
            }
        }
    }
    if has_view_cycle(&hard_view_edges) {
        return Err(CatalogError::CorruptSchema(
            "dependency cycle detected".to_string(),
        ));
    }
    closure.conservative = walker.conservative;
    Ok(closure)
}

/// 走査ノードがビュー（根または依存オブジェクト）ならその名前。
fn view_name_of(node: &DependencyNode) -> Option<&str> {
    match node {
        DependencyNode::Target(DropTarget::View(n))
        | DependencyNode::Object(DependentObject::View { name: n }) => Some(n.as_str()),
        _ => None,
    }
}

/// ビュー間の確定辺に循環（自己参照を含む）があるか。明示スタックの 3 色 DFS（再帰しない）。
fn has_view_cycle(edges: &BTreeMap<String, BTreeSet<String>>) -> bool {
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for start in edges.keys() {
        if done.contains(start.as_str()) {
            continue;
        }
        let mut path: BTreeSet<&str> = BTreeSet::new();
        path.insert(start.as_str());
        let mut stack: Vec<(&str, std::collections::btree_set::Iter<'_, String>)> = vec![(
            start.as_str(),
            edges.get(start).map(BTreeSet::iter).unwrap_or_default(),
        )];
        while let Some((node, iter)) = stack.last_mut() {
            let node = *node;
            match iter.next() {
                Some(next) => {
                    if path.contains(next.as_str()) {
                        return true;
                    }
                    if done.contains(next.as_str()) {
                        continue;
                    }
                    path.insert(next.as_str());
                    stack.push((
                        next.as_str(),
                        edges.get(next).map(BTreeSet::iter).unwrap_or_default(),
                    ));
                }
                None => {
                    path.remove(node);
                    done.insert(node);
                    stack.pop();
                }
            }
        }
    }
    false
}

fn walk_limit_error() -> CatalogError {
    CatalogError::ViewLimitExceeded("too many dependent objects".to_string())
}

/// テーブルを読み取り専用で開く。欠落なら `None`（書き込みトランザクションでも作成せず、
/// 読み取り列挙が空テーブルを COMMIT で永続化しないようにする。列挙の read-only 契約）。
fn open_existing<'t, K, V>(
    write_txn: &'t redb::WriteTransaction,
    def: redb::TableDefinition<'_, K, V>,
) -> Result<
    Option<<redb::WriteTransaction as crate::storage::read_source::ReadSource>::Table<'t, K, V>>,
>
where
    K: redb::Key + 'static,
    V: redb::Value + 'static,
{
    match crate::storage::read_source::ReadSource::open_table(write_txn, def) {
        Ok(t) => Ok(Some(t)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// 根の存在を確認する（無ければ種類ごとの `*NotFound`。`Ok(空)` へ丸めない）。
fn require_root_exists(write_txn: &redb::WriteTransaction, root: &DropTarget) -> Result<()> {
    let (def, name, missing) = match root {
        DropTarget::Table(n) => (CATALOG_TABLE, n, CatalogError::TableNotFound(n.clone())),
        DropTarget::View(n) => (VIEWS_TABLE, n, CatalogError::ViewNotFound(n.clone())),
        DropTarget::MaterializedView(n) => (
            crate::catalog::materialized::MATERIALIZED_VIEWS_TABLE,
            n,
            CatalogError::ViewNotFound(n.clone()),
        ),
        DropTarget::Index(n) => (
            INDEX_CATALOG_TABLE,
            n,
            CatalogError::IndexNotFound(n.clone()),
        ),
        DropTarget::EnumType(n) => (ENUM_TYPES_TABLE, n, CatalogError::TypeNotFound(n.clone())),
    };
    // `WriteTransaction::open_table` は欠落テーブルを作成するため、作成しない
    // `ReadSource` 経由で開く（欠落は「根なし」＝ `*NotFound`）。
    let Some(table) = open_existing(write_txn, def)? else {
        return Err(missing);
    };
    if table.get(name.as_str())?.is_none() {
        return Err(missing);
    }
    Ok(())
}

/// 全ビュー定義を名前順に 1 回だけ読む（以降の走査で表ハンドルを保持しないため。
/// 件数は [`MAX_VIEWS`] で頭打ちにし、超過は `Err`）。
fn load_views(write_txn: &redb::WriteTransaction) -> Result<Vec<(String, ViewDef)>> {
    // VIEWS_TABLE 欠落は「ビュー無し」（既存 DROP 経路と同じ扱い。空テーブルを作らない）。
    let Some(table) = open_existing(write_txn, VIEWS_TABLE)? else {
        return Ok(Vec::new());
    };
    let mut views = Vec::new();
    for entry in table.iter()? {
        let (key, value) = entry?;
        if views.len() >= MAX_VIEWS {
            return Err(CatalogError::ViewLimitExceeded(
                "too many views".to_string(),
            ));
        }
        views.push((key.value().to_string(), decode_view_def(value.value())?));
    }
    Ok(views)
}

struct Walker<'a> {
    write_txn: &'a redb::WriteTransaction,
    views: Vec<(String, ViewDef)>,
    root_tables: BTreeSet<String>,
    root_views: BTreeSet<String>,
    /// 全 matview の `(名前, 直接の参照元)`（名前順。walk 中に表ハンドルを保持しないため先読み）。
    matviews: Vec<(String, Vec<String>)>,
    root_matviews: BTreeSet<String>,
    conservative: bool,
}

fn fk_object(child: &TableSchema, fk: &ForeignKeyDef, root: Option<DropTarget>) -> Child {
    Child {
        obj: DependentObject::ForeignKey {
            table: child.name.clone(),
            constraint: fk.name().to_string(),
        },
        soft: false,
        root,
    }
}

impl Walker<'_> {
    /// `node` に直接依存するオブジェクトを名前順で返す（根集合に含まれるものは `Child::root` を付けて返し、
    /// 走査側が辺だけを記録する）。
    fn children(&mut self, node: &DependencyNode) -> Result<Vec<Child>> {
        let mut out = match node {
            DependencyNode::Target(DropTarget::Table(name)) => self.table_children(name)?,
            DependencyNode::Target(DropTarget::View(name))
            | DependencyNode::Object(DependentObject::View { name }) => {
                let mut out = self.views_reading(name);
                out.extend(self.matviews_reading(name));
                out
            }
            // 現状ビューは matview を参照できない（作成時に TableNotFound）ため、matview の子は
            // それを読む matview だけ。ビューを足すと本文を再検証できないビューが無関係な
            // matview の CASCADE を保守的に拒否してしまう。
            DependencyNode::Target(DropTarget::MaterializedView(name))
            | DependencyNode::Object(DependentObject::MaterializedView { name }) => {
                self.matviews_reading(name)
            }
            DependencyNode::Target(DropTarget::Index(name)) => self.index_children(name)?,
            DependencyNode::Target(DropTarget::EnumType(name)) => self.enum_children(name)?,
            DependencyNode::Object(DependentObject::Column { table, column }) => {
                self.column_children(table, column)?
            }
            // FK 制約は葉（制約だけが消え、そこから先に依存するものはない）。
            DependencyNode::Object(DependentObject::ForeignKey { .. }) => Vec::new(),
        };
        out.sort_by(|a, b| a.obj.cmp(&b.obj));
        out.dedup_by(|a, b| a.obj == b.obj);
        Ok(out)
    }

    /// 根集合の表なら対応する根（`Child::root` 用）。
    fn root_for_table(&self, name: &str) -> Option<DropTarget> {
        self.root_tables
            .contains(name)
            .then(|| DropTarget::Table(name.to_string()))
    }

    /// 根集合のビューなら対応する根（`Child::root` 用）。
    fn root_for_view(&self, name: &str) -> Option<DropTarget> {
        self.root_views
            .contains(name)
            .then(|| DropTarget::View(name.to_string()))
    }

    /// 他表の FK（自己参照は除く。参照元が根集合の表でも返し、`fk_object` が根を付ける）。
    fn foreign_keys_into(&self, table: &str) -> Result<Vec<(TableSchema, ForeignKeyDef)>> {
        Ok(referencing_foreign_keys_in_txn(self.write_txn, table)?
            .into_iter()
            .filter(|(child, _)| child.name != table)
            .collect())
    }

    fn table_children(&mut self, table: &str) -> Result<Vec<Child>> {
        let mut out: Vec<Child> = self
            .foreign_keys_into(table)?
            .iter()
            .map(|(child, fk)| fk_object(child, fk, self.root_for_table(&child.name)))
            .collect();
        out.extend(self.views_reading(table));
        out.extend(self.matviews_reading(table));
        Ok(out)
    }

    /// 根集合の matview なら対応する根（`Child::root` 用）。
    fn root_for_matview(&self, name: &str) -> Option<DropTarget> {
        self.root_matviews
            .contains(name)
            .then(|| DropTarget::MaterializedView(name.to_string()))
    }

    /// relation `relation` を直接の参照元とする matview（根集合の matview は `root` 付きで返す）。
    /// 参照元は定義の `base_relations` から確定するため、ビューと違って `soft` にはならない。
    fn matviews_reading(&self, relation: &str) -> Vec<Child> {
        self.matviews
            .iter()
            .filter(|(_, bases)| bases.iter().any(|b| b == relation))
            .map(|(name, _)| Child {
                obj: DependentObject::MaterializedView { name: name.clone() },
                soft: false,
                root: self.root_for_matview(name),
            })
            .collect()
    }

    /// relation `relation` を読むビュー（根集合のビューは `root` 付きで返す）。
    fn views_reading(&mut self, relation: &str) -> Vec<Child> {
        let mut out = Vec::new();
        for (name, def) in &self.views {
            let soft = match view_def_dependence_on(def, relation) {
                ViewDependence::No => continue,
                ViewDependence::Direct => false,
                ViewDependence::Unverifiable => true,
            };
            let root = self.root_for_view(name);
            // 本文を再検証できない根ビュー自身を自分の依存として数えない（自己辺・保守フラグとも
            // 立てると削除順が循環に見え CASCADE が不当に拒否される。根は objects に入らない）。
            if soft && name == relation && root.is_some() {
                continue;
            }
            if soft {
                self.conservative = true;
            }
            out.push(Child {
                obj: DependentObject::View { name: name.clone() },
                soft,
                root,
            });
        }
        out
    }

    /// 一意索引なら、その列集合を参照先とする FK（索引は自己参照 FK も依存に数える。
    /// 索引だけを消しても表は残るため）。非 unique 索引に依存はない。
    fn index_children(&mut self, index: &str) -> Result<Vec<Child>> {
        let def: IndexDef = {
            let table = open_existing(self.write_txn, INDEX_CATALOG_TABLE)?
                .ok_or_else(|| CatalogError::IndexNotFound(index.to_string()))?;
            let guard = table
                .get(index)?
                .ok_or_else(|| CatalogError::IndexNotFound(index.to_string()))?;
            decode_index_def(index, guard.value())?
        };
        // 部分 UNIQUE 索引（述語付き。Issue #1657）は UNIQUE 制約へ展開しておらず、FK の参照先にも
        // ならない（述語外の行を参照できてしまうため）。制約の照合より前に依存なしを返す。
        if !def.unique || def.has_predicate() {
            return Ok(Vec::new());
        }
        // matview の UNIQUE 索引（Issue #1667）は表の制約ではなく、FK の参照先になり得ない。
        if crate::catalog::materialized::load_materialized_view_bases_in_txn(self.write_txn)?
            .iter()
            .any(|(name, _)| *name == def.table)
        {
            return Ok(Vec::new());
        }
        let corrupt = || {
            CatalogError::CorruptSchema(format!(
                "unique index {} has no matching unique constraint",
                def.name
            ))
        };
        let schema = match require_table_schema_write_any_identity(self.write_txn, &def.table) {
            Ok(s) => s,
            Err(CatalogError::TableNotFound(_)) => return Err(corrupt()),
            Err(e) => return Err(e),
        };
        let target_set: std::collections::HashSet<&str> = schema
            .unique_constraints
            .iter()
            .find(|u| u.name() == def.name)
            .ok_or_else(corrupt)?
            .columns()
            .iter()
            .map(String::as_str)
            .collect();
        Ok(
            foreign_keys_relying_on_unique_columns_in_txn(self.write_txn, &def.table, &target_set)?
                .iter()
                .map(|(child, fk)| fk_object(child, fk, self.root_for_table(&child.name)))
                .collect(),
        )
    }

    /// ENUM 型 `type_name` を（直接または配列要素として）使う列。
    fn enum_children(&mut self, type_name: &str) -> Result<Vec<Child>> {
        let mut out = Vec::new();
        for table in dependent_tables_in_txn(self.write_txn, type_name)? {
            let root = self.root_for_table(&table);
            let schema = require_table_schema_write_any_identity(self.write_txn, &table)?;
            for column in &schema.columns {
                let uses = match &column.ty {
                    ColumnType::Enum(def) => def.name() == type_name,
                    ColumnType::Array(array) => {
                        array.enum_def().is_some_and(|def| def.name() == type_name)
                    }
                    _ => false,
                };
                if uses {
                    out.push(Child {
                        obj: DependentObject::Column {
                            table: table.clone(),
                            column: column.name.clone(),
                        },
                        soft: false,
                        root: root.clone(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// 列 `column` に依存する他表の FK と、その列を参照・公開するビュー。
    /// 同じ表の PK・UNIQUE・CHECK・自分の FK・その列を含む索引は列に付随する（数えない）。
    fn column_children(&mut self, table: &str, column: &str) -> Result<Vec<Child>> {
        let mut out: Vec<Child> = self
            .foreign_keys_into(table)?
            .iter()
            .filter(|(_, fk)| fk.parent_columns().iter().any(|c| c == column))
            .map(|(child, fk)| fk_object(child, fk, self.root_for_table(&child.name)))
            .collect();
        let schema = require_table_schema_write_any_identity(self.write_txn, table)?;
        out.extend(self.views_affected_by_column(&schema, column)?);
        Ok(out)
    }

    /// `schema` の表から `column` が無くなると壊れる、または `column` を公開するビュー
    /// （`alter_table_drop_column` の依存ビュー検査と同じ判定部品を使う）。評価後射影形ビューが
    /// 表へ到達する場合と本文を再検証できない場合は列単位で判定できないため、依存に加えて
    /// 保守フラグを立てる。
    fn views_affected_by_column(
        &mut self,
        schema: &TableSchema,
        column: &str,
    ) -> Result<Vec<Child>> {
        let table = schema.name.as_str();
        let reserved = ["id", "tenant_id", "visibility"].map(String::from);
        let remaining: Vec<String> = reserved
            .iter()
            .cloned()
            .chain(
                schema
                    .columns
                    .iter()
                    .filter(|c| c.name != column)
                    .map(|c| c.name.clone()),
            )
            .collect();
        let full: Vec<String> = reserved
            .iter()
            .cloned()
            .chain(schema.columns.iter().map(|c| c.name.clone()))
            .collect();

        // 値は「列単位で判定できず保守的に依存とした」か。
        let mut affected: BTreeMap<String, bool> = BTreeMap::new();
        let mut simple: HashMap<String, ViewDef> = HashMap::new();
        let mut buffered: Vec<(String, Vec<String>)> = Vec::new();
        for (name, def) in &self.views {
            match view_body_shape(&def.body_sql) {
                Ok(shape) if shape.buffered => buffered.push((name.clone(), shape.relations)),
                Ok(_) => {
                    simple.insert(name.clone(), def.clone());
                }
                Err(_) => {
                    affected.insert(name.clone(), true);
                }
            }
        }
        // 評価後射影形ビューが（直接、または単純形ビューの連鎖経由で）表へ到達するなら保守的に依存。
        // 連鎖が過大な場合も打ち切って依存とする（fail-closed）。
        for (name, relations) in &buffered {
            for rel in relations {
                let mut cur: &str = rel;
                let mut steps = 0usize;
                loop {
                    if cur == table {
                        affected.insert(name.clone(), true);
                        break;
                    }
                    steps = steps.saturating_add(1);
                    if steps > MAX_VIEW_CHAIN_WALK {
                        affected.insert(name.clone(), true);
                        break;
                    }
                    match simple.get(cur) {
                        Some(d) => cur = d.base_relation.as_str(),
                        None => break,
                    }
                }
            }
        }
        // 単純形ビュー: 削除後の公開列で壊れるもの、または対象列を公開するもの。
        let mut names: Vec<&String> = simple.keys().collect();
        names.sort();
        let mut memo_remaining = HashMap::new();
        let mut memo_full = HashMap::new();
        for name in names {
            let broken =
                exposed_columns_of_view(&simple, &mut memo_remaining, name, table, &remaining)?
                    .is_broken();
            let exposes =
                match exposed_columns_of_view(&simple, &mut memo_full, name, table, &full)? {
                    ViewExposure::Broken => true,
                    ViewExposure::Columns(cols) => cols.iter().any(|c| c == column),
                    ViewExposure::Unrelated => false,
                };
            if broken || exposes {
                affected.entry(name.clone()).or_insert(false);
            }
        }
        let mut out = Vec::new();
        for (name, conservative) in affected {
            if conservative {
                self.conservative = true;
            }
            let root = self.root_for_view(&name);
            out.push(Child {
                obj: DependentObject::View { name },
                soft: conservative,
                root,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{encode_view_def, ColumnDef, IndexKind, ReferentialAction};
    use crate::storage::{RowInput, Storage, Visibility};
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    fn cols() -> Vec<ColumnDef> {
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(2), false),
            ColumnDef::new("a", ColumnType::Text, false),
            ColumnDef::new("b", ColumnType::Text, true),
        ]
    }

    fn fk(columns: &[&str], parent: &str, parent_columns: &[&str]) -> ForeignKeyDef {
        ForeignKeyDef::new(
            columns.iter().map(|c| c.to_string()).collect(),
            parent.to_string(),
            parent_columns.iter().map(|c| c.to_string()).collect(),
            ReferentialAction::NoAction,
            ReferentialAction::NoAction,
        )
    }

    fn parent_table(name: &str) -> TableSchema {
        TableSchema::new(name, cols()).with_primary_key(vec!["a".to_string()])
    }

    fn child_table(name: &str, parent: &str) -> TableSchema {
        TableSchema::new(name, cols()).with_foreign_keys(vec![fk(&["b"], parent, &["a"])])
    }

    fn open(label: &str) -> (Storage, CleanupGuard) {
        let path = unique_db_path(label);
        let guard = CleanupGuard(path.clone());
        (Storage::open(&path).expect("open storage"), guard)
    }

    fn run(storage: &Storage, targets: &[DropTarget]) -> Result<DependencyClosure> {
        let txn = storage.begin_write_txn().expect("begin write");
        let result = enumerate_drop_dependents_in_txn(&txn, targets);
        drop(txn);
        result
    }

    fn view(name: &str) -> DependentObject {
        DependentObject::View {
            name: name.to_string(),
        }
    }

    fn table(name: &str) -> DropTarget {
        DropTarget::Table(name.to_string())
    }

    fn is_fk_of(obj: Option<&DependentObject>, child: &str) -> bool {
        matches!(obj, Some(DependentObject::ForeignKey { table, .. }) if table == child)
    }

    fn truncate_run(
        storage: &Storage,
        tables: &[&str],
        behavior: super::super::DropBehavior,
    ) -> std::result::Result<TruncateClosure, TruncateClosureError> {
        let txn = storage.begin_write_txn().expect("begin write");
        let names: Vec<String> = tables.iter().map(|t| t.to_string()).collect();
        let r = truncate_closure_in_txn(&txn, &names, behavior);
        drop(txn);
        r
    }

    /// SQL-48 (2): RESTRICT は指定外の参照元で拒否、指定済みなら通る。CASCADE は推移的に加える。
    #[test]
    fn truncate_closure_restrict_cascade_transitive_and_cycle() {
        use super::super::DropBehavior::{Cascade, Restrict};
        let (storage, _g) = open("dep-trunc");
        storage.create_table(&parent_table("a")).expect("a");
        // b -> a, c -> b（c は PK を持たせ b を親にできるよう b も PK 付き）
        let b = TableSchema::new("b", cols())
            .with_primary_key(vec!["a".to_string()])
            .with_foreign_keys(vec![fk(&["b"], "a", &["a"])]);
        storage.create_table(&b).expect("b");
        storage.create_table(&child_table("c", "b")).expect("c");
        let selfref = TableSchema::new("s", cols())
            .with_primary_key(vec!["a".to_string()])
            .with_foreign_keys(vec![fk(&["b"], "s", &["a"])]);
        storage.create_table(&selfref).expect("s");

        match truncate_run(&storage, &["a"], Restrict) {
            Err(TruncateClosureError::Referenced {
                table,
                referencing_table,
            }) => assert_eq!((table.as_str(), referencing_table.as_str()), ("a", "b")),
            other => panic!("expected Referenced, got {other:?}"),
        }
        let ok = truncate_run(&storage, &["a", "b", "c"], Restrict).expect("all explicit");
        assert_eq!(ok.tables, vec!["a", "b", "c"]);
        assert!(ok.cascaded.is_empty());
        let casc = truncate_run(&storage, &["a"], Cascade).expect("cascade");
        assert_eq!(casc.tables, vec!["a", "b", "c"]);
        assert_eq!(casc.cascaded, vec!["b", "c"]);
        // 自己参照は依存に数えない。
        let s = truncate_run(&storage, &["s"], Restrict).expect("self reference");
        assert_eq!(s.tables, vec!["s"]);
    }

    /// 他表の FK は `ForeignKey` として列挙され、自己参照 FK だけの表は依存なし（TABLE-37）。
    #[test]
    fn t1_foreign_key_dependents_exclude_self_reference() {
        let (storage, _g) = open("dep-t1");
        storage.create_table(&parent_table("p")).expect("p");
        storage.create_table(&child_table("c", "p")).expect("c");
        let selfref = TableSchema::new("s", cols())
            .with_primary_key(vec!["a".to_string()])
            .with_foreign_keys(vec![fk(&["b"], "s", &["a"])]);
        storage.create_table(&selfref).expect("s");

        let closure = run(&storage, &[table("p")]).expect("enumerate");
        assert_eq!(closure.objects.len(), 1);
        assert!(is_fk_of(closure.objects.first(), "c"));
        assert!(!closure.conservative);
        let selfref_closure = run(&storage, &[table("s")]).expect("enumerate");
        assert!(selfref_closure.objects.is_empty());
        assert!(selfref_closure.edges.is_empty());
    }

    /// 同じ文で DROP する対象どうしの依存は数えない（根集合の除外。TABLE-37）。
    #[test]
    fn t2_root_set_members_are_excluded() {
        let (storage, _g) = open("dep-t2");
        storage.create_table(&parent_table("p")).expect("p");
        storage.create_table(&child_table("c", "p")).expect("c");
        let both = run(&storage, &[table("p"), table("c")]).expect("enumerate");
        assert!(both.objects.is_empty());

        storage
            .create_view("v1", "p", "SELECT a FROM p")
            .expect("v1");
        storage
            .create_view("v2", "v1", "SELECT a FROM v1")
            .expect("v2");
        let views = run(
            &storage,
            &[
                DropTarget::View("v1".to_string()),
                DropTarget::View("v2".to_string()),
            ],
        )
        .expect("enumerate");
        assert!(views.objects.is_empty());
        let only_v1 = run(&storage, &[DropTarget::View("v1".to_string())]).expect("enumerate");
        assert_eq!(only_v1.objects, vec![view("v2")]);
    }

    /// 根のビューに依存される非根ビューの辺は残る（`DROP TABLE t` + `DROP VIEW v2`、v2→v1→t）。
    #[test]
    fn t2b_edge_to_root_dependent_is_kept() {
        let (storage, _g) = open("dep-t2b");
        storage.create_table(&parent_table("t")).expect("t");
        storage
            .create_view("v1", "t", "SELECT a FROM t")
            .expect("v1");
        storage
            .create_view("v2", "v1", "SELECT a FROM v1")
            .expect("v2");
        let closure =
            run(&storage, &[table("t"), DropTarget::View("v2".to_string())]).expect("enumerate");
        assert_eq!(closure.objects, vec![view("v1")]);
        assert!(closure.edges.contains(&(
            DependencyNode::Object(view("v1")),
            DependencyNode::Target(DropTarget::View("v2".to_string()))
        )));
        assert!(closure.edges.contains(&(
            DependencyNode::Target(table("t")),
            DependencyNode::Object(view("v1"))
        )));
    }

    /// ビューの連鎖は推移的に辿り、依存する側が先に並ぶ。複数の枝でも重複しない（TABLE-37）。
    #[test]
    fn t3_view_chain_is_transitive_ordered_and_deduplicated() {
        let (storage, _g) = open("dep-t3");
        storage.create_table(&parent_table("t")).expect("t");
        storage
            .create_view("v1", "t", "SELECT a FROM t")
            .expect("v1");
        storage
            .create_view("v2", "v1", "SELECT a FROM v1")
            .expect("v2");
        let closure = run(&storage, &[table("t")]).expect("enumerate");
        assert_eq!(closure.objects, vec![view("v2"), view("v1")]);

        storage
            .create_view("w1", "t", "SELECT a FROM t")
            .expect("w1");
        storage
            .create_view("w2", "w1", "SELECT a FROM w1")
            .expect("w2");
        let closure = run(&storage, &[table("t")]).expect("enumerate");
        let unique: BTreeSet<_> = closure.objects.iter().collect();
        assert_eq!(unique.len(), closure.objects.len());
        assert_eq!(closure.objects.len(), 4);
        let pos = |n: &str| closure.objects.iter().position(|o| *o == view(n));
        assert!(pos("v2") < pos("v1"));
        assert!(pos("w2") < pos("w1"));
    }

    /// 評価後射影形ビュー（表を読む）も依存として列挙される（TABLE-37）。
    #[test]
    fn t4_buffered_view_is_listed() {
        let (storage, _g) = open("dep-t4");
        storage.create_table(&parent_table("t")).expect("t");
        storage
            .create_view("vb", "t", "SELECT a FROM t ORDER BY a LIMIT 5")
            .expect("vb");
        let closure = run(&storage, &[table("t")]).expect("enumerate");
        assert_eq!(closure.objects, vec![view("vb")]);
        assert!(!closure.conservative);
    }

    /// 一意索引の依存は、列集合が一致する FK だけ。非 unique 索引は依存なし（TABLE-37）。
    #[test]
    fn t5_unique_index_depends_only_on_matching_foreign_keys() {
        let (storage, _g) = open("dep-t5");
        storage
            .create_table(&TableSchema::new("p", cols()))
            .expect("p");
        let mk = |name: &str, col: &str, unique: bool| {
            IndexDef::new(
                name.to_string(),
                "p".to_string(),
                IndexKind::Scalar,
                vec![col.to_string()],
            )
            .with_unique(unique)
        };
        storage.create_index(&mk("u_a", "a", true)).expect("u_a");
        storage.create_index(&mk("u_b", "b", true)).expect("u_b");
        storage.create_table(&child_table("c", "p")).expect("c");

        let on_a = run(&storage, &[DropTarget::Index("u_a".to_string())]).expect("enumerate");
        assert_eq!(on_a.objects.len(), 1);
        assert!(is_fk_of(on_a.objects.first(), "c"));
        let on_b = run(&storage, &[DropTarget::Index("u_b".to_string())]).expect("enumerate");
        assert!(on_b.objects.is_empty());
    }

    /// 非 unique 索引は依存を持たない（TABLE-37）。
    #[test]
    fn t5b_plain_index_has_no_dependents() {
        let (storage, _g) = open("dep-t5b");
        storage
            .create_table(&TableSchema::new("p", cols()))
            .expect("p");
        storage
            .create_index(&IndexDef::new(
                "plain".to_string(),
                "p".to_string(),
                IndexKind::Scalar,
                vec!["a".to_string()],
            ))
            .expect("plain");
        let closure = run(&storage, &[DropTarget::Index("plain".to_string())]).expect("enumerate");
        assert!(closure.objects.is_empty());
    }

    /// ENUM 型は使う列へ、列はそれを参照するビューへ推移的に辿る。参照しない列のビューは含まない。
    #[test]
    fn t6_enum_type_reaches_columns_and_views() {
        let (storage, _g) = open("dep-t6");
        let def = storage
            .create_enum_type("mood", vec!["x".to_string(), "y".to_string()])
            .expect("enum");
        storage
            .create_table(&TableSchema::new(
                "t",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(2), false),
                    ColumnDef::new("m", ColumnType::Enum(def), true),
                    ColumnDef::new("a", ColumnType::Text, true),
                ],
            ))
            .expect("t");
        storage
            .create_view("vm", "t", "SELECT m FROM t")
            .expect("vm");
        storage
            .create_view("vm2", "vm", "SELECT m FROM vm")
            .expect("vm2");
        storage
            .create_view("va", "t", "SELECT a FROM t")
            .expect("va");
        let closure = run(&storage, &[DropTarget::EnumType("mood".to_string())]).expect("enum");
        assert_eq!(
            closure.objects,
            vec![
                view("vm2"),
                view("vm"),
                DependentObject::Column {
                    table: "t".to_string(),
                    column: "m".to_string()
                }
            ]
        );
        assert!(!closure.objects.contains(&view("va")));
    }

    /// 同じ DB の再列挙と、作成順を入れ替えた DB で結果が完全に一致する（決定性）。
    #[test]
    fn t7_enumeration_is_deterministic() {
        let build = |label: &str, reverse: bool| {
            let (storage, g) = open(label);
            storage.create_table(&parent_table("p")).expect("p");
            let mut names = vec!["c1", "c2", "c3"];
            if reverse {
                names.reverse();
            }
            for n in names {
                storage.create_table(&child_table(n, "p")).expect("child");
            }
            let mut vs = vec!["va", "vb"];
            if reverse {
                vs.reverse();
            }
            for v in vs {
                storage
                    .create_view(v, "p", "SELECT a FROM p")
                    .expect("view");
            }
            (storage, g)
        };
        let (s1, _g1) = build("dep-t7a", false);
        let (s2, _g2) = build("dep-t7b", true);
        let a = run(&s1, &[table("p")]).expect("a");
        let a2 = run(&s1, &[table("p")]).expect("a2");
        let b = run(&s2, &[table("p")]).expect("b");
        assert_eq!(a, a2);
        assert_eq!(a.objects, b.objects);
        assert_eq!(a.edges, b.edges);
        assert_eq!(a.objects.len(), 5);
    }

    /// ビュー数がちょうど上限なら通り、上限を超える破損カタログは `Err`（fail-closed）。
    #[test]
    fn t8_view_scan_limit_boundary() {
        let (storage, _g) = open("dep-t8");
        storage.create_table(&parent_table("t")).expect("t");
        let encoded = encode_view_def(&ViewDef {
            check_option: crate::catalog::ViewCheckOption::None,
            base_relation: "other".to_string(),
            body_sql: "SELECT a FROM other".to_string(),
            column_aliases: Vec::new(),
        })
        .expect("encode");
        let write_txn = storage.db().begin_write().expect("begin");
        {
            let mut views = write_txn.open_table(VIEWS_TABLE).expect("views");
            for i in 0..MAX_VIEWS {
                views
                    .insert(format!("v{i:05}").as_str(), encoded.as_slice())
                    .expect("insert");
            }
        }
        let ok = enumerate_drop_dependents_in_txn(&write_txn, &[table("t")]);
        assert!(matches!(ok, Ok(ref c) if c.objects.is_empty()), "{ok:?}");
        {
            let mut views = write_txn.open_table(VIEWS_TABLE).expect("views");
            views.insert("v_over", encoded.as_slice()).expect("insert");
        }
        let over = enumerate_drop_dependents_in_txn(&write_txn, &[table("t")]);
        assert!(matches!(over, Err(CatalogError::ViewLimitExceeded(_))));
        write_txn.abort().expect("abort");
    }

    /// 本文を再検証できないビューは依存ありかつ保守フラグ付き。循環した定義は `CorruptSchema`。
    #[test]
    fn t9_unverifiable_view_is_conservative_and_cycle_is_corrupt() {
        let (storage, _g) = open("dep-t9");
        storage.create_table(&parent_table("t")).expect("t");
        let inject = |name: &str, base: &str, body: &str| {
            let encoded = encode_view_def(&ViewDef {
                check_option: crate::catalog::ViewCheckOption::None,
                base_relation: base.to_string(),
                body_sql: body.to_string(),
                column_aliases: Vec::new(),
            })
            .expect("encode");
            let txn = storage.db().begin_write().expect("begin");
            {
                let mut views = txn.open_table(VIEWS_TABLE).expect("views");
                views.insert(name, encoded.as_slice()).expect("insert");
            }
            txn.commit().expect("commit");
        };
        inject("broken", "other", "THIS IS NOT SQL");
        let closure = run(&storage, &[table("t")]).expect("enumerate");
        assert_eq!(closure.objects, vec![view("broken")]);
        assert!(closure.conservative);

        // c4 は基底が t、本文が c1 を読む（食い違う定義を直接注入）。c1 は c4 を読むので、
        // t -> c4 -> c1 -> c4 の循環になる。
        inject("c4", "t", "SELECT a FROM c1");
        inject("c1", "c4", "SELECT a FROM c4");
        let err = run(&storage, &[table("t")]).expect_err("cycle");
        assert!(matches!(err, CatalogError::CorruptSchema(_)), "{err:?}");
    }

    /// 本文を再検証できない根ビュー自身は自己辺・保守フラグを生まない（PR #2521 指摘）。
    /// 根集合に含まれるビューの循環（v1→v2→v1）も `CorruptSchema`（根の `continue` を素通りしない）。
    #[test]
    fn t9b_root_views_no_self_loop_and_root_cycle_is_corrupt() {
        let (storage, _g) = open("dep-t9b");
        storage.create_table(&parent_table("t")).expect("t");
        let inject = |name: &str, base: &str, body: &str| {
            let encoded = encode_view_def(&ViewDef {
                check_option: crate::catalog::ViewCheckOption::None,
                base_relation: base.to_string(),
                body_sql: body.to_string(),
                column_aliases: Vec::new(),
            })
            .expect("encode");
            let txn = storage.db().begin_write().expect("begin");
            {
                let mut views = txn.open_table(VIEWS_TABLE).expect("views");
                views.insert(name, encoded.as_slice()).expect("insert");
            }
            txn.commit().expect("commit");
        };
        inject("broken", "other", "THIS IS NOT SQL");
        let closure = run(&storage, &[DropTarget::View("broken".to_string())]).expect("enum");
        assert!(closure.objects.is_empty());
        assert!(closure.edges.is_empty(), "{:?}", closure.edges);
        assert!(!closure.conservative);

        inject("c4", "t", "SELECT a FROM c1");
        inject("c1", "c4", "SELECT a FROM c4");
        for roots in [
            vec![DropTarget::View("c1".to_string())],
            vec![
                DropTarget::View("c1".to_string()),
                DropTarget::View("c4".to_string()),
            ],
        ] {
            let err = run(&storage, &roots).expect_err("cycle");
            assert!(matches!(err, CatalogError::CorruptSchema(_)), "{err:?}");
        }
    }

    /// テナントの行データは結果に影響しない（カタログのみを読む。TABLE-37）。
    #[test]
    fn t10_enumeration_ignores_row_data() {
        let (storage, _g) = open("dep-t10");
        storage
            .create_table(&TableSchema::new("t", cols()))
            .expect("t");
        storage.create_view("v", "t", "SELECT a FROM t").expect("v");
        let before = run(&storage, &[table("t")]).expect("before");
        for (id, tenant) in [(1u64, "tenant-a"), (2, "tenant-b")] {
            storage
                .insert_row_into_table(
                    "t",
                    id,
                    &RowInput {
                        tenant_id: tenant,
                        visibility: Visibility::Public,
                        embedding: &[0.1, 0.2],
                        metadata: &[],
                    },
                )
                .expect("insert row");
        }
        let after = run(&storage, &[table("t")]).expect("after");
        assert_eq!(before, after);
        assert_eq!(after.objects, vec![view("v")]);
    }

    /// 根が存在しなければ種類ごとの `*NotFound`（`Ok(空)` へ丸めない）。
    #[test]
    fn t11_missing_roots_are_not_found() {
        let (storage, _g) = open("dep-t11");
        assert!(matches!(
            run(&storage, &[table("nope")]),
            Err(CatalogError::TableNotFound(_))
        ));
        assert!(matches!(
            run(&storage, &[DropTarget::View("nope".to_string())]),
            Err(CatalogError::ViewNotFound(_))
        ));
        assert!(matches!(
            run(&storage, &[DropTarget::Index("nope".to_string())]),
            Err(CatalogError::IndexNotFound(_))
        ));
        assert!(matches!(
            run(&storage, &[DropTarget::EnumType("nope".to_string())]),
            Err(CatalogError::TypeNotFound(_))
        ));
    }

    /// 列挙は欠落したカタログ表を作成しない（空の VIEWS／INDEX／ENUM 表を COMMIT で永続化しない）。
    #[test]
    fn t11b_enumeration_does_not_create_missing_tables() {
        use redb::TableHandle;
        let (storage, _g) = open("dep-t11b");
        storage.create_table(&parent_table("t")).expect("t");
        let guarded = [
            VIEWS_TABLE.name().to_string(),
            INDEX_CATALOG_TABLE.name().to_string(),
            ENUM_TYPES_TABLE.name().to_string(),
        ];
        let existing = |txn: &redb::WriteTransaction| -> Vec<String> {
            txn.list_tables()
                .expect("list")
                .map(|h| h.name().to_string())
                .filter(|n| guarded.contains(n))
                .collect()
        };
        let write_txn = storage.db().begin_write().expect("begin");
        let before = existing(&write_txn);
        let closure = enumerate_drop_dependents_in_txn(&write_txn, &[table("t")]).expect("enum");
        assert!(closure.objects.is_empty());
        for missing in [
            DropTarget::View("nope".to_string()),
            DropTarget::Index("nope".to_string()),
            DropTarget::EnumType("nope".to_string()),
        ] {
            assert!(enumerate_drop_dependents_in_txn(&write_txn, &[missing]).is_err());
        }
        assert_eq!(existing(&write_txn), before);
        write_txn.abort().expect("abort");
    }

    /// ENUM 型だけがある新規 DB でも、列挙は空のカタログ表を作らない（PR #2521 指摘）。
    #[test]
    fn t11c_enum_enumeration_does_not_create_catalog_table() {
        use redb::TableHandle;
        let (storage, _g) = open("dep-t11c");
        storage
            .create_enum_type("mood", vec!["x".to_string(), "y".to_string()])
            .expect("enum");
        let write_txn = storage.db().begin_write().expect("begin");
        let has_catalog = |txn: &redb::WriteTransaction| {
            txn.list_tables()
                .expect("list")
                .any(|h| h.name() == CATALOG_TABLE.name())
        };
        assert!(!has_catalog(&write_txn));
        let closure = enumerate_drop_dependents_in_txn(
            &write_txn,
            &[DropTarget::EnumType("mood".to_string())],
        )
        .expect("enum");
        assert!(closure.objects.is_empty());
        assert!(!has_catalog(&write_txn));
        write_txn.abort().expect("abort");
    }

    /// 列挙は何も書かない: 列挙後も既存の DROP の判定結果が変わらない。
    #[test]
    fn t12_enumeration_does_not_change_existing_drop_behavior() {
        let (storage, _g) = open("dep-t12");
        storage.create_table(&parent_table("p")).expect("p");
        storage.create_table(&child_table("c", "p")).expect("c");
        storage.create_view("v", "c", "SELECT a FROM c").expect("v");
        run(&storage, &[table("p"), DropTarget::View("v".to_string())]).expect("enumerate");
        assert!(matches!(
            storage.drop_table("p"),
            Err(CatalogError::DependentObjectsStillExist(_))
        ));
        assert!(matches!(
            storage.drop_table("c"),
            Err(CatalogError::DependentViewsExist(_))
        ));
        storage.drop_view("v").expect("drop view");
        storage.drop_table("c").expect("drop child");
        storage.drop_table("p").expect("drop parent");
    }

    // ---- DDL 済みの Tx のトリガ判定が使う走査の中断確認（Issue #3546）----

    /// `n` 回目の `poll` で中断を確定するスコープ（間引きのため、先頭の確認点で 1 回、
    /// 以降は即時評価の確認点だけが `poll` を呼ぶ）。
    fn cancel_on_nth_poll(n: u32) -> crate::interrupt::InterruptGuard {
        let mut calls = 0u32;
        crate::interrupt::InterruptScope::install(Box::new(move || {
            calls += 1;
            (calls == n).then_some(crate::interrupt::InterruptReason::UserCancel)
        }))
    }

    fn fired_sites() -> Vec<&'static str> {
        crate::interrupt::take_site_log()
            .iter()
            .filter(|r| r.3)
            .map(|r| r.0)
            .collect()
    }

    /// 逆参照の走査: 新しい版だけが走査・復号の各確認点で `Interrupted` になり、従来の版は同じスコープでも
    /// 確認しない（既存の DML・COMMIT・分割実行の経路を変えない）。走査の確認点は poll（間引き付き）、復号の確認点は
    /// 期限（時計の読み出し）で、確認点の名前は発火の記録で識別する。
    #[test]
    fn referencing_scan_checks_only_in_the_interruptible_variant() {
        use crate::interrupt::{
            clock_reads, schedule_clock_jump, take_site_log, DeadlineScope, StatementDeadline,
        };
        const HOUR: std::time::Duration = std::time::Duration::from_secs(3600);
        let (storage, _g) = open("dep-fk-interrupt");
        storage.create_table(&parent_table("a")).expect("a");
        storage.create_table(&child_table("b", "a")).expect("b");
        // 走査の確認点（poll の先頭の確認）。
        {
            let txn = storage.begin_write_txn().expect("begin write");
            let _ = take_site_log();
            let _scope = cancel_on_nth_poll(1);
            assert_eq!(
                referencing_foreign_keys_in_txn(&txn, "a")
                    .expect("plain")
                    .len(),
                1
            );
            assert!(fired_sites().is_empty());
            let _ = take_site_log();
            let err = crate::catalog::referencing_foreign_keys_interruptible_in_txn(&txn, "a")
                .expect_err("interrupted");
            assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
            assert_eq!(fired_sites().first().copied(), Some("referencing_fks_scan"));
        }
        // 復号の確認点（期限）。時計の読み出し回数を較正して、その読み出しだけで期限を超えさせる。
        let txn = storage.begin_write_txn().expect("begin write");
        let run = || crate::catalog::referencing_foreign_keys_interruptible_in_txn(&txn, "a");
        let (base, log) = {
            let _d =
                DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
            let _ = take_site_log();
            let base = clock_reads();
            run().expect("calibration run");
            (base, take_site_log())
        };
        let left = log
            .iter()
            .find(|(name, before, after, _)| *name == "referencing_fks_decode" && after > before)
            .map(|(_, before, _, _)| *before - base)
            .expect("the decode check reads the clock");
        let _d = DeadlineScope::install(StatementDeadline::after(std::time::Instant::now(), HOUR));
        let _ = take_site_log();
        let _j = schedule_clock_jump(left, HOUR * 2);
        let err = run().expect_err("the decode check fires");
        assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
        assert_eq!(
            fired_sites().first().copied(),
            Some("referencing_fks_decode")
        );
    }

    /// 非表の関係キーの収集（この PR が新設）: ビュー・SEQUENCE の各走査で中断できる。
    #[test]
    fn non_table_relation_keys_scan_is_interruptible() {
        let (storage, _g) = open("dep-nontable-interrupt");
        storage.create_table(&parent_table("a")).expect("a");
        {
            let txn = storage.begin_write_txn().expect("begin write");
            let _ = crate::interrupt::take_site_log();
            let _scope = cancel_on_nth_poll(1);
            // ビューが無ければ SEQUENCE の確認点が最初の確認になる（SEQUENCE も無ければ確認点は無い）。
            assert!(crate::catalog::non_table_relation_keys_in(&*txn)
                .expect("no keys")
                .is_empty());
            assert!(fired_sites().is_empty());
        }
        storage
            .create_view("v", "a", "SELECT a FROM a")
            .expect("view");
        {
            let txn = storage.begin_write_txn().expect("begin write");
            let _ = crate::interrupt::take_site_log();
            let _scope = cancel_on_nth_poll(1);
            let err = crate::catalog::non_table_relation_keys_in(&*txn).expect_err("interrupted");
            assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
            assert_eq!(fired_sites().first().copied(), Some("non_table_keys_views"));
        }
        // ビューが無い DB では、SEQUENCE の走査が最初の確認点になる。
        let (seq_storage, _g2) = open("dep-nontable-interrupt-seq");
        let txn = seq_storage.begin_write_txn().expect("begin write");
        crate::catalog::sequence::create_sequence_in_txn(
            &txn,
            "sq",
            &crate::catalog::sequence::SequenceParams {
                increment: 1,
                min_value: 1,
                max_value: i64::MAX,
                start: 1,
                cycle: false,
            },
        )
        .expect("sequence");
        let _ = crate::interrupt::take_site_log();
        let _scope = cancel_on_nth_poll(1);
        let err = crate::catalog::non_table_relation_keys_in(&*txn).expect_err("interrupted");
        assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
        assert_eq!(
            fired_sites().first().copied(),
            Some("non_table_keys_sequences")
        );
    }

    /// 名前解決の呼び出し内で共有する窓口（`CachedProbe`）は、内部表が未作成でも候補キーの数によらず
    /// `list_tables` の走査を 1 回に抑える（Issue #3633 のレビュー指摘）。
    #[test]
    fn cached_probe_lists_internal_tables_once_regardless_of_key_count() {
        use crate::sql::txn_overlay::{CachedProbe, NonTableProbe};
        let (storage, _g) = open("dep-nontable-cached");
        storage.create_table(&parent_table("a")).expect("a");
        let txn = storage.begin_write_txn().expect("begin write");
        let probe = CachedProbe::new(&*txn);
        let before = crate::storage::table_listing::write_txn_list_tables_count();
        for i in 0..20 {
            let key = format!("k{i}");
            let p = probe.non_table_presence(&key).expect("probe");
            assert!(!p.view && !p.sequence, "{key}");
        }
        let after = crate::storage::table_listing::write_txn_list_tables_count();
        assert_eq!(after - before, 1);
    }

    /// 点照会（Issue #3633）は、全走査（`non_table_relation_keys_split_in`）と同じ集合判定を、キー 1 件ごとに行う。
    /// ビュー・SEQUENCE（裸の名前と SCHEMA 配下の内部キー `#<id>.<name>`）の在る・無いで一致し、点照会は
    /// 中断確認（`overlay_probe`）でも `Interrupted` になる。
    #[test]
    fn non_table_presence_agrees_with_the_full_scan_and_is_interruptible() {
        let (storage, _g) = open("dep-nontable-presence");
        storage.create_table(&parent_table("a")).expect("a");
        storage
            .create_view("v", "a", "SELECT a FROM a")
            .expect("view");
        let params = crate::catalog::sequence::SequenceParams {
            increment: 1,
            min_value: 1,
            max_value: i64::MAX,
            start: 1,
            cycle: false,
        };
        let txn = storage.begin_write_txn().expect("begin write");
        for name in ["sq", "sq2"] {
            crate::catalog::sequence::create_sequence_in_txn(&txn, name, &params)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        }
        let (views, seqs) =
            crate::catalog::non_table_relation_keys_split_in(&*txn).expect("full scan");
        for key in [
            "v", "sq", "sq2", "a", "missing", "#7.v", "#7.sq2", "#7.sq", "q",
        ] {
            let presence = crate::catalog::non_table_relation_presence_in(&txn, key)
                .unwrap_or_else(|e| panic!("{key}: {e:?}"));
            assert_eq!(presence.view, views.contains(key), "{key}");
            assert_eq!(presence.sequence, seqs.contains(key), "{key}");
        }
        assert!(
            crate::catalog::non_table_relation_presence_in(&txn, "v")
                .unwrap()
                .view
        );
        assert!(
            crate::catalog::non_table_relation_presence_in(&txn, "sq2")
                .unwrap()
                .sequence
        );
        let _ = crate::interrupt::take_site_log();
        let _scope = cancel_on_nth_poll(1);
        let err = crate::catalog::non_table_relation_presence_in(&txn, "v").expect_err("cancel");
        assert!(matches!(err, CatalogError::Interrupted(_)), "{err:?}");
        assert_eq!(fired_sites().first().copied(), Some("overlay_probe"));
    }

    /// 子表のトリガ判定の走査: 新しい版だけが間引き付きの確認で `QueryCanceled`（`57014`）になり、従来の版は
    /// 同じスコープでも確認せず、子表のトリガ（`SET NULL` → UPDATE）を従来どおり固定の `0A000` で拒否する。
    #[test]
    // tracked: #3533
    fn referential_trigger_walk_is_interruptible_only_in_the_new_variant() {
        use crate::catalog::trigger::{TriggerDef, TriggerEvents, TriggerLevel, TriggerTiming};
        use crate::sql::allowlist::SqlSurfaceError;
        use crate::tenant::TenantWriteError;
        let (storage, _g) = open("dep-trigger-walk-interrupt");
        storage.create_table(&parent_table("a")).expect("a");
        let child = TableSchema::new("b", cols()).with_foreign_keys(vec![ForeignKeyDef::new(
            vec!["b".to_string()],
            "a".to_string(),
            vec!["a".to_string()],
            ReferentialAction::SetNull,
            ReferentialAction::NoAction,
        )]);
        storage.create_table(&child).expect("b");
        let def = TriggerDef {
            id: 0,
            name: "g".to_string(),
            timing: TriggerTiming::After,
            events: TriggerEvents::from_bits(TriggerEvents::UPDATE).expect("events"),
            level: TriggerLevel::Row,
            update_of: Vec::new(),
            function_key: "f".to_string(),
            tg_args: Vec::new(),
            when_sql: None,
        };
        let func = crate::catalog::function::FunctionDef {
            id: 1,
            function_key: "f".to_string(),
            params: Vec::new(),
            return_type: Some(
                crate::catalog::function::FunctionType::from_column_type(&ColumnType::Integer)
                    .expect("type"),
            ),
            return_shape: crate::catalog::function::ReturnShape::Scalar,
            language: crate::catalog::function::FunctionLanguage::Sql,
            body_source: "SELECT 1".to_string(),
            attrs: crate::catalog::function::FunctionAttributes::default(),
            standard_body: false,
        };
        storage.create_function("tenant", &func).expect("function");
        storage
            .create_trigger_for_test("tenant", "b", &def)
            .expect("trigger");
        let txn = storage.begin_write_txn().expect("begin write");
        let _scope = cancel_on_nth_poll(1);
        let plain = crate::trigger::plan::reject_referential_child_triggers(
            &txn,
            "tenant",
            "a",
            TriggerEvents::DELETE,
        );
        assert!(
            matches!(
                plain,
                Err(TenantWriteError::TriggerFailed(
                    SqlSurfaceError::FeatureNotSupported { .. }
                ))
            ),
            "{plain:?}"
        );
        let _ = crate::interrupt::take_site_log();
        let new = crate::trigger::plan::reject_referential_child_triggers_interruptible(
            &txn,
            "tenant",
            "a",
            TriggerEvents::DELETE,
        );
        assert!(
            matches!(
                new,
                Err(TenantWriteError::TriggerFailed(
                    SqlSurfaceError::QueryCanceled { .. }
                ))
            ),
            "{new:?}"
        );
        assert_eq!(fired_sites().first().copied(), Some("trigger_walk"));
    }

    /// `TRUNCATE` の対象集合: 新しい版だけが走査の確認点で中断し、従来の版は同じスコープでも確認しない。
    /// `RESTRICT` で参照元が見つかる場合も、走査の前に確認されるので中断が優先される。
    #[test]
    fn truncate_closure_checks_only_in_the_interruptible_variant() {
        use super::super::DropBehavior::{Cascade, Restrict};
        let (storage, _g) = open("dep-trunc-interrupt");
        storage.create_table(&parent_table("a")).expect("a");
        storage.create_table(&child_table("b", "a")).expect("b");
        for behavior in [Cascade, Restrict] {
            let txn = storage.begin_write_txn().expect("begin write");
            let names = vec!["a".to_string()];
            let _ = crate::interrupt::take_site_log();
            let _scope = cancel_on_nth_poll(1);
            let plain = truncate_closure_in_txn(&txn, &names, behavior);
            assert!(
                !matches!(plain, Err(TruncateClosureError::Catalog(_))),
                "{plain:?}"
            );
            assert!(fired_sites().is_empty());
            let _ = crate::interrupt::take_site_log();
            let err = truncate_closure_interruptible_in_txn(&txn, &names, behavior)
                .expect_err("interrupted");
            assert!(
                matches!(
                    err,
                    TruncateClosureError::Catalog(CatalogError::Interrupted(_))
                ),
                "{err:?}"
            );
            assert_eq!(fired_sites().first().copied(), Some("truncate_closure"));
        }
    }

    /// 字句解析の結果で判定する: Tx 制御・`SET`/`SHOW`・`SELECT 1`・完全修飾名だけの文（先頭コメント・大文字小文字を含む）は
    /// 関係名を解決しない文として非表キーの収集を省き、未修飾名を持つ文・字句解析できない文・`regclass` を含む文は走査する。
    #[test]
    fn statements_that_resolve_names_are_distinguished_by_tokens() {
        // 名前解決が関係名を照会しうるかの字句判定（`search_path` の解決側と同じ関数）。DDL 済みの Tx の重ね見は
        // この判定で走査を省かず、解決が引いたキーだけを点照会する（Issue #3633）。ここでは解決側の判定の区別を固定する。
        let may = |sql: &str| match crate::sql::lexer::tokenize_marked(sql) {
            Ok(tokens) => crate::sql::search_path::may_probe_relation_names(&tokens),
            Err(_) => true,
        };
        for sql in [
            "COMMIT",
            "  -- note\n rollback to sp",
            "/* c */ SAVEPOINT x",
            "set search_path = s",
            "SHOW x",
            "BEGIN",
            "SELECT 1",
            "SELECT 'x'::regclass",
            "UPDATE s.t SET a = 1",
            "DELETE FROM s.t WHERE a = 1",
            "TRUNCATE s.t",
        ] {
            assert!(!may(sql), "{sql}");
        }
        for sql in [
            "UPDATE t SET a = 1",
            "delete from t",
            "-- c\nTRUNCATE t",
            "SELECT a FROM t",
            "INSERT INTO t VALUES (1)",
            "SELECT 'unterminated",
            "UPDATE \"current_date\" SET a = 1",
            "TRUNCATE \"null\"",
            "DELETE FROM \"user\" WHERE a = 1",
            "INSERT INTO \"current_date\" (a) VALUES (1)",
            "SELECT a FROM \"current_timestamp\"",
            "CREATE TABLE t (a INTEGER)",
            "DROP TABLE t",
        ] {
            assert!(may(sql), "{sql}");
        }
    }
}
