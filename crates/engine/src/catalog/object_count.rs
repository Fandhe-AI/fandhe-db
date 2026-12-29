//! カタログオブジェクト（ENUM 型・ビュー・索引・SEQUENCE・matview）の単位ごとの数の上限。
//!
//! 単位は「1 テナントの全 SCHEMA の合計」と「共有の `public`」の 2 つで、作成するオブジェクトの
//! 保存キーから導く。判定は保存と同じ write txn で行う（設定は
//! [`crate::schema_limits::ObjectCountLimits`]）。全体のハード上限は呼び出し側が別に判定する。

use std::collections::BTreeSet;

use redb::ReadableTable;

use super::namespace::{schema_names_for_tenant_in_txn, schema_owner_tenants_in};
use super::{Result, MAX_CATALOG_OBJECTS};
use crate::schema_limits::ObjectCountLimits;

// 種別ごとの全体上限が同じ値であることを前提に、単位の上限の範囲と走査の省略を決めている。
const _: () = {
    assert!(super::MAX_ENUM_TYPES == MAX_CATALOG_OBJECTS);
    assert!(super::MAX_VIEWS == MAX_CATALOG_OBJECTS);
    assert!(super::MAX_INDEX_COUNT == MAX_CATALOG_OBJECTS);
    assert!(super::sequence::MAX_SEQUENCES == MAX_CATALOG_OBJECTS);
    assert!(super::materialized::MAX_MATERIALIZED_VIEWS == MAX_CATALOG_OBJECTS);
};

/// 件数を数える単位。
struct Unit {
    /// `None` は `public`。`Some` は所有テナントの全 SCHEMA の内部 ID。
    schema_ids: Option<BTreeSet<u64>>,
}

impl Unit {
    /// `part`（relation キー、または SEQUENCE のキーの第 1 要素）がこの単位に属するか。
    /// `#` で始まるのに ID を読めないキーはどの単位にも数えない。
    fn contains(&self, part: &str) -> bool {
        match (part.strip_prefix('#'), &self.schema_ids) {
            (None, None) => true,
            (Some(rest), Some(ids)) => {
                let digits = rest.split_once('.').map_or(rest, |(id, _)| id);
                digits.parse::<u64>().is_ok_and(|id| ids.contains(&id))
            }
            _ => false,
        }
    }
}

/// `new_key` の単位と、その上限を返す。上限が全体のハード上限以上なら `None`（走査しない）。
fn unit_of(
    write_txn: &redb::WriteTransaction,
    new_key: &str,
    limits: ObjectCountLimits,
) -> Result<Option<(Unit, usize)>> {
    let in_schema = new_key.starts_with('#');
    let limit = if in_schema {
        limits.per_tenant()
    } else {
        limits.public()
    };
    if limit >= MAX_CATALOG_OBJECTS {
        return Ok(None);
    }
    let Some(owners) = schema_owner_tenants_in(write_txn, new_key)? else {
        return Ok(Some((Unit { schema_ids: None }, limit)));
    };
    let mut ids = BTreeSet::new();
    for tenant in &owners {
        ids.extend(schema_names_for_tenant_in_txn(write_txn, tenant)?.into_keys());
    }
    Ok(Some((
        Unit {
            schema_ids: Some(ids),
        },
        limit,
    )))
}

/// 単位に属する行を `limit` 件まで数え、達したかを返す。
fn reaches<T, E>(
    entries: impl Iterator<Item = std::result::Result<T, E>>,
    limit: usize,
    belongs: impl Fn(&T) -> bool,
) -> Result<bool>
where
    super::CatalogError: From<E>,
{
    let mut count = 0usize;
    for entry in entries {
        if belongs(&entry?) {
            count = count.saturating_add(1);
            if count >= limit {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// relation キーを持つ内部表で、`new_key` の単位が上限に達しているか。`table` は呼び出し元が
/// 開いているハンドル（同じ write txn で同じ表は 2 重に開けない）。
pub(super) fn relation_limit_reached(
    write_txn: &redb::WriteTransaction,
    new_key: &str,
    limits: ObjectCountLimits,
    table: &impl ReadableTable<&'static str, &'static [u8]>,
) -> Result<bool> {
    let Some((unit, limit)) = unit_of(write_txn, new_key, limits)? else {
        return Ok(false);
    };
    reaches(table.iter()?, limit, |(k, _)| unit.contains(k.value()))
}

/// [`relation_limit_reached`] の SEQUENCE の定義表（キーは `(schema, name)`）版。
pub(super) fn sequence_limit_reached(
    write_txn: &redb::WriteTransaction,
    new_key: &str,
    limits: ObjectCountLimits,
    table: &impl ReadableTable<(&'static str, &'static str), &'static [u8]>,
) -> Result<bool> {
    let Some((unit, limit)) = unit_of(write_txn, new_key, limits)? else {
        return Ok(false);
    };
    reaches(table.iter()?, limit, |(k, _)| unit.contains(k.value().0))
}

#[cfg(test)]
mod tests {
    use super::super::namespace::{encode_schema_def, SCHEMAS_TABLE};
    use super::*;
    use crate::test_util::temp_db::{unique_db_path, CleanupGuard};

    const TABLE: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("t");

    fn reached(keys: &[&str], new_key: &str, limits: ObjectCountLimits) -> bool {
        let path = unique_db_path("object-count");
        let _guard = CleanupGuard(path.clone());
        let db = redb::Database::create(&path).expect("create");
        let txn = db.begin_write().expect("begin");
        {
            let mut schemas = txn.open_table(SCHEMAS_TABLE).expect("schemas");
            for (tenant, name, id) in [("alice", "a", 1u64), ("alice", "b", 2), ("bob", "c", 12)] {
                let def = encode_schema_def(id);
                schemas
                    .insert((tenant, name), def.as_slice())
                    .expect("insert");
            }
        }
        let mut table = txn.open_table(TABLE).expect("table");
        for key in keys {
            table.insert(*key, [].as_slice()).expect("insert");
        }
        relation_limit_reached(&txn, new_key, limits, &table).expect("count")
    }

    #[test]
    fn counts_only_own_unit() {
        let keys = [
            "p1", "p2", "#1.x", "#2.y", "#12.z", "#12.w", "#bad.q", "#.r",
        ];
        let limits = |n| ObjectCountLimits::new(n, n);
        // alice は `#1`・`#2` の 2 件だけ（`#12` と混同しない）。
        assert!(reached(&keys, "#1.new", limits(2)));
        assert!(!reached(&keys, "#1.new", limits(3)));
        assert!(reached(&keys, "#12.new", limits(2)));
        assert!(!reached(&keys, "#12.new", limits(3)));
        // public は裸の名前の 2 件だけ。
        assert!(reached(&keys, "new", limits(2)));
        assert!(!reached(&keys, "new", limits(3)));
    }
}
