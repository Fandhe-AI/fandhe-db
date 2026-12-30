//! 保存される定義の計算の版が導入される前のバイナリが書いた固定 DB と、その DB での問い合わせの結果を作る
//! （Issue #4647。`tests/table_rls/stored_float_arith_fixture.rs` が使う）。
//!
//! 使い方: `stored_arith_fixture <出力するファイル.redb> <期待値の出力先.rs>`
//!
//! **このツールはコミット `a9a37a74d` の `crates/engine` でビルドして実行する。** 現在の作業ツリーで作り直すと、
//! 期待値が現在の挙動と一緒に動き、試験が何も確かめなくなる。手順:
//! 1. `git worktree add --detach <dir> a9a37a74d`
//! 2. 本ファイルと `tests/fixtures/stored_float_arith/statements.rs` を `<dir>` の同じパスへ複製する
//! 3. `<dir>` で `cargo run -p fandhe-db-engine --example stored_arith_fixture -- <redb> <期待値>` を実行し、
//!    出力を `tests/fixtures/stored_float_arith/` の `legacy.redb` と `expected.rs` へ置く
//!
//! `a9a37a74d` にも在る公開 API だけを使う（そのコミットでビルドできなくなるため）。

use std::io::Write as _;
use std::path::Path;

use engine::core::EngineCore;
use engine::policy::PolicyContext;
use engine::sql::mode::SessionState;
use engine::sql::SqlOutcome;
use engine::storage::Visibility;

#[path = "../tests/fixtures/stored_float_arith/statements.rs"]
mod statements;

fn run(core: &EngineCore, tenant: &str, sql: &str) -> String {
    let ctx = PolicyContext::with_visibilities(tenant, [Visibility::Public, Visibility::Private])
        .expect("valid tenant");
    let mut session = SessionState::default();
    session.allow_ddl();
    // 接続時と同じく、テナントの関数カタログをセッションへ読み込む。
    core.load_session_udfs(&ctx, &mut session)
        .expect("load the function catalog");
    match core.execute_sql_in_session(&ctx, &mut session, sql) {
        Ok(SqlOutcome::Query(q)) => {
            let cells: Vec<_> = q.rows.iter().map(|r| r.cells.clone()).collect();
            format!("rows:{cells:?}")
        }
        Ok(_) => "ok".to_string(),
        Err(e) => format!("err:{}", e.wire_code()),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let (Some(db), Some(expected)) = (args.next(), args.next()) else {
        panic!("usage: stored_arith_fixture <db-file> <expected-file>");
    };
    let db = Path::new(&db);
    assert!(!db.exists(), "the output database must not exist yet");
    {
        let core = EngineCore::open(db).expect("create the fixture database");
        for (tenant, sql) in statements::SETUP {
            let got = run(&core, tenant, sql);
            assert_eq!(got, "ok", "{tenant}: {sql}");
        }
    }
    redb::Database::create(db)
        .expect("open the fixture database for compaction")
        .compact()
        .expect("compact the fixture database");

    // 期待値は複製に対して記録する（固定 DB へは流さない）。
    let copy = db.with_extension("probe");
    std::fs::copy(db, &copy).expect("copy the fixture database");
    let core = EngineCore::open(&copy).expect("open the copy");
    let mut out = String::from(
        "//! 固定 DB `legacy.redb` に対する `statements::PROBES` の結果（コミット `a9a37a74d` のバイナリの記録。\n\
         //! Issue #4647）。`examples/stored_arith_fixture.rs` の出力で、手で書き換えない。\n\n\
         /// `PROBES` と同じ順の結果。行は `rows:<セル>`、成功は `ok`、失敗は `err:<wire_code>`。\n\
         #[rustfmt::skip]\n\
         pub const EXPECTED: &[&str] = &[\n",
    );
    for (tenant, sql) in statements::PROBES {
        out.push_str(&format!("    // {tenant}: {sql}\n"));
        out.push_str(&format!("    r#\"{}\"#,\n", run(&core, tenant, sql)));
    }
    out.push_str("];\n");
    drop(core);
    std::fs::remove_file(&copy).expect("remove the copy");
    std::fs::File::create(expected)
        .and_then(|mut f| f.write_all(out.as_bytes()))
        .expect("write the recorded results");
}
