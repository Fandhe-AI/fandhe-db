//! `sql4231_*` の追加テスト（Issue #4231。SQL-53・SQL-80・TABLE-45 のポインタ。設計記録: `docs/design/explicit-transaction.md`
//! の「#4231 の実装記録」）が共有する部品。DDL 済みの明示 Tx の `UPDATE ... FROM`・`DELETE ... USING` を、中断・束縛ロール・
//! 不可視・世代キャッシュの方向から固定するための世界の下ごしらえ（alice の表 `t`・`u`、他テナントの同名の表）と、2 形の文面を持つ。
//!
//! 入口（簡易・拡張）・観測の簡約表示は `sql3743_common` の部品を再利用する。基準（オラクル）は「同じ DDL を autocommit で先に
//! 確定させた世界の、DDL を積んでいない Tx」。

use engine::sql::mode::SessionState;
use engine::sql::transaction::SessionTransaction;

use crate::sql3743_common::{auto, ctx, ok, operator, owner, run, shown, World};

/// 同じ Tx に積む DDL（列の追加）。
pub(crate) const DDL: &str = "ALTER TABLE t ADD COLUMN extra TEXT";

/// 追加した列 `extra` を SET・RETURNING で参照する `UPDATE ... FROM`（台帳つき）。
pub(crate) const UPD_ALL: &str = "UPDATE t SET extra = u.body FROM u WHERE t.id = u.id \
    RETURNING t.id, t.extra USING OPERATION_ID 'op-4231-u'";

/// 追加した列 `extra` を WHERE・RETURNING で参照する `DELETE ... USING`（台帳つき）。
pub(crate) const DEL_ALL: &str = "DELETE FROM t USING u WHERE t.id = u.id AND t.extra IS NULL \
    RETURNING t.id, t.extra USING OPERATION_ID 'op-4231-d'";

/// 2 形。`(名前, 文)`。
pub(crate) const FORMS: [(&str, &str); 2] = [("update-from", UPD_ALL), ("delete-using", DEL_ALL)];

/// 事後の状態を読む文。
pub(crate) const READ_T: &str = "SELECT id, body, extra FROM t ORDER BY id";
pub(crate) const READ_U: &str = "SELECT id, body FROM u ORDER BY id";

/// alice の表 `t`・`u` を作り、`extra_committed` が真なら DDL を先に確定させる（基準の世界）。`others` が真なら bob・carol も
/// 同名の表に同じキーで別の値の行を持つ（他テナントの有無で応答が変わらないことの観測用）。`big_rows` は一致しない元の行の
/// 追加数（計画段階のループの確認点は 1,024 行おき）。
pub(crate) fn seed(w: &World, extra_committed: bool, others: bool, big_rows: usize) {
    let mut op = operator("alice");
    let mut stmts: Vec<String> = vec![
        "CREATE TABLE t (id BIGINT PRIMARY KEY, body TEXT)".into(),
        "CREATE TABLE u (id BIGINT PRIMARY KEY, body TEXT)".into(),
        "INSERT INTO t (id, body) VALUES (1, 'a') USING OPERATION_ID 'st1'".into(),
        "INSERT INTO t (id, body) VALUES (2, 'b') USING OPERATION_ID 'st2'".into(),
        "INSERT INTO t (id, body) VALUES (3, 'c') USING OPERATION_ID 'st3'".into(),
        "INSERT INTO u (id, body) VALUES (1, 'ua') USING OPERATION_ID 'su1'".into(),
        "INSERT INTO u (id, body) VALUES (2, 'del') USING OPERATION_ID 'su2'".into(),
        "INSERT INTO u (id, body) VALUES (9, 'new') USING OPERATION_ID 'su9'".into(),
    ];
    for i in 0..big_rows {
        let id = 100 + i;
        stmts.push(format!(
            "INSERT INTO u (id, body) VALUES ({id}, 'n{id}') USING OPERATION_ID 'sbig{id}'"
        ));
    }
    for q in &stmts {
        auto(w, "alice", &mut op, q);
    }
    if extra_committed {
        auto(w, "alice", &mut op, DDL);
    }
    if others {
        // 公開表の定義はテナント間で共有され、行だけがテナントごとに分かれる。bob・carol は同じ表へ同じキーで別の値の行を入れる。
        for tenant in ["bob", "carol"] {
            let mut s = operator(tenant);
            for q in [
                format!("INSERT INTO t (id, body) VALUES (1, '{tenant}-a') USING OPERATION_ID '{tenant}-t1'"),
                format!("INSERT INTO t (id, body) VALUES (2, '{tenant}-b') USING OPERATION_ID '{tenant}-t2'"),
                format!("INSERT INTO u (id, body) VALUES (1, '{tenant}-ua') USING OPERATION_ID '{tenant}-u1'"),
                format!("INSERT INTO u (id, body) VALUES (7, '{tenant}-n') USING OPERATION_ID '{tenant}-u7'"),
            ] {
                auto(w, tenant, &mut s, &q);
            }
        }
    }
}

/// bob・carol の autocommit の読み（`t`・`u`。`extra` 列は持たない）。確定後に変わっていないことの観測に使う。
pub(crate) fn other_tenant_reads(w: &World, tenant: &str) -> Vec<String> {
    let mut s = operator(tenant);
    ["SELECT id, body FROM t ORDER BY id", READ_U]
        .iter()
        .map(|q| shown(&w.core.execute_sql_in_session(&ctx(tenant), &mut s, q)))
        .collect()
}

/// 所有者（運用者権限つきの束縛ロール）のセッション。
pub(crate) fn owner_session() -> SessionState {
    owner("alice")
}

/// `BEGIN` し、`ddl_in_tx` が真なら DDL を同じ Tx に積む（成功を確かめる。主体が DDL を積めずに DDL 済みの Tx へ届かない誤りを避ける）。
pub(crate) fn begin_with_ddl<'a>(
    w: &'a World,
    s: &mut SessionState,
    ddl_in_tx: bool,
) -> SessionTransaction<'a> {
    let mut t = w.core.new_session_transaction();
    ok(&w.core, "alice", s, &mut t, "BEGIN");
    if ddl_in_tx {
        let r = run(&w.core, "alice", s, &mut t, DDL);
        assert!(r.is_ok(), "DDL stage: {}", shown(&r));
    }
    t
}
