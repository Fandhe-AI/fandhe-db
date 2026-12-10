//! 所有 SEQUENCE を道連れにする `DROP TABLE` の後の `search_path` 解決（USAGE の無い主体を含む）と、
//! SERIAL の自動名の取り直しが旧ポリシー・旧 RLS を引き継がないこと（SQL-80 のポインタ、Issue #4236）。
//! 比較対象の世界は、同じ DDL を autocommit で先に確定させた世界。

use crate::sql3782_common::{owner_session, Worlds};
use crate::sql3784_inherit::{ddl_role, role, RB};

/// 道連れ DROP の後、USAGE の無い束縛ロールの `nextval` は基準の世界と一致し、SCHEMA 内の存在を漏らさない。
#[test]
fn owned_drop_search_path_without_usage() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE sq (id SERIAL PRIMARY KEY, v BIGINT)",
        "CREATE SCHEMA s",
        "CREATE TABLE s.sq (id SERIAL PRIMARY KEY, v BIGINT)",
    ];
    let ddl = "DROP TABLE public.sq";
    let w = Worlds::new("sql4236-owned-sp", &setup, &[ddl]);
    for path in ["public, s", "s, public"] {
        let pre = format!("SET search_path = {path}");
        let q = "SELECT nextval('sq_id_seq')";
        for who in ["rb", "owner"] {
            let mk = || {
                if who == "rb" {
                    role(RB)
                } else {
                    owner_session()
                }
            };
            let oracle = w.oracle_run(&mut mk(), &[&pre, q]).remove(1);
            let stacked = w
                .stacked_split(&mut ddl_role(1), &mut mk(), &[ddl], &[&pre, q])
                .remove(1);
            assert_eq!(oracle, stacked, "{path} {who}");
            // 期待値は who と path の組ごとに固定する（USAGE の無い rb には SCHEMA 内の存在が見えない）。
            let want = match (who, path) {
                ("rb", _) => "42P01",
                ("owner", _) => "ok",
                _ => unreachable!(),
            };
            assert!(stacked.starts_with(want), "{path} {who}: {stacked}");
        }
    }
}

/// 消した表に付いていたポリシー・RLS は、同名で取り直した新しい表・SEQUENCE に効かない。
#[test]
fn old_policy_and_rls_do_not_reach_the_retaken_objects() {
    let setup = [
        "CREATE ROLE ra",
        "CREATE ROLE rb",
        "CREATE TABLE x_n_seq (id INTEGER PRIMARY KEY)",
        "ALTER TABLE x_n_seq ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON x_n_seq FOR ALL USING (id > 0) WITH CHECK (id > 0)",
        "CREATE TABLE x (n SERIAL PRIMARY KEY, v INTEGER)",
        "ALTER TABLE x ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY px ON x FOR ALL USING (v > 0) WITH CHECK (v > 0)",
    ];
    let cases: [(&str, &[&str]); 2] = [
        (
            "table-name",
            &[
                "DROP TABLE x_n_seq",
                "DROP TABLE x",
                "CREATE TABLE x (n SERIAL PRIMARY KEY, v INTEGER)",
            ],
        ),
        (
            "recreate-serial-table",
            &[
                "DROP TABLE x",
                "CREATE TABLE x (n SERIAL PRIMARY KEY, v INTEGER)",
            ],
        ),
    ];
    for (label, ddl) in cases {
        for (i, q) in [
            "INSERT INTO x (v) VALUES (-5) RETURNING n",
            "INSERT INTO x (v) VALUES (5)",
            "SELECT n FROM x",
            "SELECT nextval('x_n_seq')",
        ]
        .into_iter()
        .enumerate()
        {
            let w = Worlds::new(&format!("sql4236-pol-{label}-{i}"), &setup, ddl);
            let oracle = w.oracle_run(&mut owner_session(), &[q]).remove(0);
            let stacked = w
                .stacked_split(&mut ddl_role(1), &mut owner_session(), ddl, &[q])
                .remove(0);
            assert_eq!(oracle, stacked, "{label}: {q}");
        }
        // 新しい表は旧ポリシーの `v > 0` を引き継がず、負の値も通る。
        let w = Worlds::new(&format!("sql4236-pol-{label}-neg"), &setup, ddl);
        let got = w
            .stacked_split(
                &mut ddl_role(1),
                &mut owner_session(),
                ddl,
                &["INSERT INTO x (v) VALUES (-5)"],
            )
            .remove(0);
        assert!(got.starts_with("ok INSERT 1"), "{label}: {got}");
    }
}
