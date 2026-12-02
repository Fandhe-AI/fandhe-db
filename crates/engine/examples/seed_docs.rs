//! 動作検証用シード投入ツール（手動検証専用・CI 非配線）。wire-server を起動して psql 等の実クライアントから `USING PLAN` や hybrid 検索を
//! 手で叩く際に、`docs` テーブルへ合成コーパスを用意する。引数はローカル運用者の入力で wire 経由の untrusted 入力ではないため、解析失敗は `expect` で即終了させる。
//!
//! - `seed <db> <rows> <dim>`: 2 テナント（`tenant-a`／`tenant-b`。約 1 割のバッチが `tenant-b`。`rows < 10` は拒否）分の合成文書を投入する。
//!   `tenant-a` は `Visibility::Public`、`tenant-b` は `Visibility::Private` で、他 DB 横断ベンチで RLS 相当のテナント境界を比較できるようにする。
//!   wire-server の既定認証経路（`auth::verify` → `PolicyContext::new`）は `Public` のみを許可可視性とするため（RLS-6/RLS-7。
//!   `crates/wire-server/src/simple_query.rs` 冒頭コメント参照）、wire 経由の可視行数はどちらのテナントのセッションでも `tenant-a` の `Public` 行数だけで、
//!   `tenant-b` 自身の `Private` 行は含まれない（Rust API の `PolicyContext::with_visibilities` で明示許可すれば確認できる）。
//! - 再開: 合成文書は決定的（固定シード）で、バッチごとの `operation_id`（`seed-batch-<n>`）も決定的。同じ `<rows> <dim>` での再実行は既存の `docs`
//!   （スキーマ一致時のみ再利用）へ未投入バッチだけを追加し、投入済みは台帳の同一内容再送（`DuplicateOperationId`）として検出してスキップする。
//!   生成形式バージョン（`SEED_FORMAT_VERSION`）と `<rows> <dim>` は補助テーブル `seed_meta` に固定 `operation_id`（`seed-meta`）で最初に記録し、再実行時は
//!   同一内容（再開）か不一致（fail-closed に停止）かを処理開始前に判定する。生成内容が変わる改訂はバージョンを進めるため旧形式の DB へは再開できず、
//!   `<dim>` の変更は `docs` のスキーマ不一致としても停止する。
//! - `embed <dim> <text>`: 同じ `HashingEmbedder` によるクエリベクトルのリテラル（SQL へ貼り付ける形式）を出力する。
//! - `export <db> <out.jsonl>`: 他 DB（pgvector・sqlite-vec・Qdrant 等）との横断ベンチ用に `docs` の全行（両テナント・両可視性）を id 昇順の
//!   JSON Lines（`"visibility":"public"|"private"` つき）へ書き出す。RLS 相当のポリシー評価を経由せず `Storage::scan` で生の行ストアを読む
//!   （ローカル運用者向けのエクスポート専用でテナント境界は強制しない。wire 経由の読み取り経路とは別物）。
//! - `queries <dim> <n> <out.jsonl>`: `seed` と同じ文生成器を別シードで駆動し、決定的な検索クエリ n 件を埋め込みつきで書き出す。
use engine::catalog::{CatalogError, ColumnDef, ColumnType, TableSchema};
use engine::embedding::{Embedder, HashingEmbedder};
use engine::policy::PolicyContext;
use engine::recovery::required_op_id::OperationId;
use engine::row_codec::{decode_scalar_columns, encode_scalar_columns, Value};
use engine::storage::{RowInput, Storage, Visibility};
use engine::tenant::TenantWriteError;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[(self.next() as usize) % xs.len()]
    }
}

const TOPICS: &[(&str, &[&str], &[&str])] = &[
    (
        "vector-search",
        &[
            "cosine similarity",
            "HNSW index",
            "approximate nearest neighbor",
            "embedding dimension",
            "recall at k",
        ],
        &["コサイン類似度", "近似最近傍探索", "埋め込み次元", "再現率"],
    ),
    (
        "postgres-wire",
        &[
            "startup message",
            "cleartext password",
            "simple query protocol",
            "extended query bind",
            "ErrorResponse SQLSTATE",
        ],
        &[
            "ワイヤプロトコル",
            "認証ハンドシェイク",
            "簡易クエリ",
            "エラー応答",
        ],
    ),
    (
        "storage",
        &[
            "redb write transaction",
            "commit boundary",
            "crash recovery",
            "operation id ledger",
            "durable fsync",
        ],
        &[
            "書き込みトランザクション",
            "クラッシュ回復",
            "台帳",
            "永続化",
        ],
    ),
    (
        "tenant-security",
        &[
            "row level security",
            "tenant boundary",
            "fail closed policy",
            "visibility label",
            "privilege escalation",
        ],
        &[
            "テナント境界",
            "行レベルセキュリティ",
            "可視性ラベル",
            "権限昇格",
        ],
    ),
    (
        "gpu",
        &[
            "wgpu compute shader",
            "f16 resident batch",
            "Vulkan backend",
            "Metal unified memory",
            "kernel dispatch",
        ],
        &[
            "コンピュートシェーダ",
            "半精度常駐",
            "バッチ距離計算",
            "GPU ディスパッチ",
        ],
    ),
    (
        "llm-planning",
        &[
            "query expansion",
            "Ollama endpoint",
            "intent classification",
            "soft boost hint",
            "re-embedding rule",
        ],
        &["クエリ展開", "意図分類", "ソフトブースト", "再埋め込み"],
    ),
    (
        "rerank",
        &[
            "cross encoder",
            "lexical overlap",
            "reciprocal rank fusion",
            "tie break",
            "candidate pool",
        ],
        &["クロスエンコーダ", "字句一致", "順位融合", "同点規約"],
    ),
    (
        "sql-surface",
        &[
            "allowlist parser",
            "GROUP BY HAVING",
            "aggregate COUNT SUM AVG",
            "EXPLAIN plan",
            "USING PLAN syntax",
        ],
        &["許可リスト", "集計関数", "実行計画", "構文検証"],
    ),
    (
        "cooking",
        &[
            "sourdough starter",
            "miso soup",
            "slow braised pork",
            "knife sharpening",
            "fermentation",
        ],
        &["味噌汁の出汁", "発酵", "包丁研ぎ", "煮込み料理"],
    ),
    (
        "astronomy",
        &[
            "exoplanet transit",
            "red giant",
            "radio telescope",
            "dark matter halo",
            "gravitational lensing",
        ],
        &["系外惑星", "赤色巨星", "電波望遠鏡", "重力レンズ"],
    ),
    (
        "gardening",
        &[
            "tomato seedlings",
            "compost pile",
            "drip irrigation",
            "pruning shears",
            "soil pH",
        ],
        &["トマトの苗", "堆肥", "点滴灌漑", "土壌の酸度"],
    ),
    (
        "finance",
        &[
            "index fund",
            "compound interest",
            "bond yield curve",
            "portfolio rebalance",
            "tax loss harvesting",
        ],
        &["インデックス投資", "複利", "利回り曲線", "リバランス"],
    ),
];

const EN_TPL: &[&str] = &[
    "This note explains {a} and how it relates to {b} in the {t} module.",
    "Troubleshooting guide: when {a} fails, first inspect {b} before touching {t}.",
    "Design decision for {t}: we chose {a} over {b} because of latency.",
    "FAQ about {t}. Q: what is {a}? A: it is the mechanism behind {b}.",
    "Meeting summary ({t}): agreed to benchmark {a} against {b} next week.",
];
const JA_TPL: &[&str] = &[
    "{t} に関するメモ。{a}と{b}の関係を整理する。",
    "{t} の障害対応手順。{a}が失敗した場合はまず{b}を確認する。",
    "{t} の設計判断。レイテンシの観点から{b}ではなく{a}を採用した。",
    "{t} についての FAQ。{a}とは{b}を支える仕組みである。",
];

fn render(tpl: &str, t: &str, a: &str, b: &str) -> String {
    tpl.replace("{t}", t).replace("{a}", a).replace("{b}", b)
}

fn vec_literal(v: &[f32]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:.6}")).collect();
    format!("[{}]", parts.join(","))
}

/// `out` の末尾へ JSON 文字列リテラル（引用符込み）として `s` をエスケープ出力する
/// （`export`／`queries` サブコマンド専用の手書き JSON 出力。依存追加なしのため
/// `serde_json` は使わない。リクエスト組み立て専用の最小エスケーパで応答パースは
/// 対象外という点で `query_planner.rs::json_write_escaped_string` と同じ設計）。
fn json_write_escaped_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `out` の末尾へ embedding を JSON 配列として書き出す。`{:?}` の丸め表示ではなく
/// `f32` の `Display`（最短往復表現）で書き出し、他 DB 側での再解釈精度を落とさない。
fn json_write_embedding(out: &mut String, v: &[f32]) {
    out.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!("{x}"));
    }
    out.push(']');
}

/// テーブルを作成する。既存の場合はカタログのスキーマが期待値と完全一致するときだけ
/// 再利用し、不一致なら fail-closed に終了する（`insert_rows` は embedding 次元しか
/// 検証しないため、スカラー列の型・順序の不一致をここで塞ぐ）。
fn create_or_verify_table(storage: &Storage, schema: &TableSchema) -> bool {
    match storage.create_table(schema) {
        Ok(()) => false,
        Err(CatalogError::TableAlreadyExists(_)) => {
            let existing = storage
                .get_table_schema(&schema.name)
                .expect("get_table_schema");
            if &existing != schema {
                eprintln!(
                    "error: table {} already exists with a different schema; \
                     use a new <db> path or the same <dim>",
                    schema.name
                );
                std::process::exit(2);
            }
            true
        }
        Err(e) => panic!("create table {}: {e}", schema.name),
    }
}

/// 合成文書の生成形式バージョン。生成内容が変わる改訂（例: tenant-b 行を Private で
/// 投入する変更）で 1 つ進め、旧形式で作った DB への再開を `seed_meta` の照合で
/// 処理開始前に拒否する。
const SEED_FORMAT_VERSION: u32 = 2;

/// 実行全体の生成形式・`<rows> <dim>` を補助テーブル `seed_meta` へ固定 `operation_id` で記録し、
/// 再実行時は台帳の内容照合で「同一（再開）／不一致（停止）」を処理開始前に判定する。
fn record_or_verify_run_meta(storage: &Storage, ctx: &PolicyContext, rows: u64, dim: u32) {
    let schema = TableSchema::new(
        "seed_meta",
        vec![
            ColumnDef::new("embedding", ColumnType::Vector(1), false),
            ColumnDef::new("params", ColumnType::Text, false),
        ],
    );
    create_or_verify_table(storage, &schema);
    // 生成形式のバージョンも照合対象に含める。tenant-b 行の Public→Private 変更のように
    // 同じ `<rows> <dim>` でも生成内容が変わる改訂では、旧形式 DB への再開を最初の
    // バッチの内容不一致で失敗させるのではなく、処理開始前にここで検出して停止する。
    let params = format!("format={SEED_FORMAT_VERSION};rows={rows};dim={dim}");
    let meta = encode_scalar_columns(
        &schema,
        &[Value::Vector(vec![0.0]), Value::Text(params.clone())],
    )
    .expect("encode seed_meta");
    let embedding = [0.0f32];
    let inputs = [(
        1u64,
        RowInput {
            tenant_id: ctx.tenant_id(),
            visibility: Visibility::Public,
            embedding: &embedding,
            metadata: &meta,
        },
    )];
    let op = OperationId::parse("seed-meta").expect("op");
    match engine::tenant::insert_rows(storage, "seed_meta", ctx, &inputs, &op) {
        Ok(()) => {}
        Err(TenantWriteError::DuplicateOperationId) => {
            eprintln!("resuming: run metadata matches ({params})");
        }
        Err(TenantWriteError::OperationIdContentMismatch) => {
            eprintln!(
                "error: this db was seeded with different <rows> <dim> or an older \
                 seed format (current: format={SEED_FORMAT_VERSION}); rerun with the \
                 original values on the same format or use a new <db> path"
            );
            std::process::exit(2);
        }
        Err(e) => panic!("insert seed_meta: {e}"),
    }
}

/// 使い方を表示して終了する（引数不足・不明なサブコマンド）。
fn usage() -> ! {
    eprintln!(
        "usage: seed_docs seed <db> <rows> <dim> | embed <dim> <text...> \
         | export <db> <out.jsonl> | queries <dim> <n> <out.jsonl>"
    );
    std::process::exit(2);
}

/// `docs` テーブルの全行（両テナント）を id 昇順の JSON Lines で `out` へ書き出す
/// （他 DB との横断ベンチ用。`seed` サブコマンドが投入したコーパスをそのまま流用する）。
/// RLS 相当のポリシー評価を経由しない `Storage::scan` で行ストアを直接読む
/// （本ツールはローカル運用者向けのエクスポート専用。wire 経由の読み取りではない）。
fn run_export(db: &str, out_path: &str) {
    let storage = Storage::open(db).expect("open");
    let schema = storage.get_table_schema("docs").expect("get_table_schema");
    // ユーザーテーブル（`docs`）は物理テーブルがテーブル名ごとに分かれるため
    // （`catalog.rs::user_rows_table_def`）、汎用の `Storage::scan`（固定名 "rows"
    // テーブル専用。本ツールでは未使用）ではなく `Storage::scan_table_page` の
    // ページングを cursor が尽きるまで繰り返して全行を集める。ページ内は
    // `(tenant_id, id)` 昇順だがページをまたぐと単純な id 順にならないため、
    // 全ページ収集後に id で明示的にソートする。
    let mut rows = Vec::new();
    let mut after: Option<(String, u64)> = None;
    loop {
        let after_ref = after.as_ref().map(|(t, i)| (t.as_str(), *i));
        let (page, next) = storage
            .scan_table_page("docs", after_ref, 10_000)
            .expect("scan_table_page");
        rows.extend(page);
        match next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    rows.sort_by_key(|r| r.id);
    let file = File::create(out_path).expect("create out file");
    let mut w = BufWriter::new(file);
    for row in &rows {
        let values = decode_scalar_columns(&schema, &row.metadata).expect("decode metadata");
        // スキーマ列順は `embedding, lang, topic, body`（`seed` 参照）。embedding の
        // 位置は `decode_scalar_columns` の契約により常に `Value::Null` のダミーで、
        // 実体は `row.embedding` から取る。
        let (lang, topic, body) = match (values.get(1), values.get(2), values.get(3)) {
            (Some(Value::Text(l)), Some(Value::Text(t)), Some(Value::Text(b))) => (l, t, b),
            _ => panic!("unexpected docs schema for row {}", row.id),
        };
        let mut line = String::new();
        line.push('{');
        line.push_str(&format!("\"id\":{}", row.id));
        line.push_str(",\"tenant\":");
        json_write_escaped_string(&mut line, &row.tenant_id);
        line.push_str(",\"visibility\":");
        let visibility_str = match row.visibility {
            Visibility::Public => "public",
            Visibility::Private => "private",
        };
        json_write_escaped_string(&mut line, visibility_str);
        line.push_str(",\"lang\":");
        json_write_escaped_string(&mut line, lang);
        line.push_str(",\"topic\":");
        json_write_escaped_string(&mut line, topic);
        line.push_str(",\"body\":");
        json_write_escaped_string(&mut line, body);
        line.push_str(",\"embedding\":");
        json_write_embedding(&mut line, &row.embedding);
        line.push('}');
        writeln!(w, "{line}").expect("write line");
    }
    w.flush().expect("flush");
    eprintln!("done: exported {} rows to {out_path}", rows.len());
}

/// `seed` と同じ文生成器を別シード（`queries` 専用の固定シード）で駆動し、決定的な
/// 検索クエリ n 件を生成して `HashingEmbedder` で埋め込み、JSON Lines へ書き出す。
/// `seed` の文書生成（本文の合成）とは独立した rng ストリームを使うため、生成される
/// クエリ集合は `<rows>` に依存せず再現可能。
fn run_queries(dim: u32, n: u64, out_path: &str) {
    let embedder = HashingEmbedder::new(dim).expect("embedder");
    let mut rng = Lcg(20260905);
    let file = File::create(out_path).expect("create out file");
    let mut w = BufWriter::new(file);
    for _ in 0..n {
        let (topic, en, ja) = rng.pick(TOPICS);
        let is_ja = rng.next().is_multiple_of(3);
        let text = if is_ja {
            let a = rng.pick(ja);
            let b = rng.pick(ja);
            render(rng.pick(JA_TPL), topic, a, b)
        } else {
            let a = rng.pick(en);
            let b = rng.pick(en);
            render(rng.pick(EN_TPL), topic, a, b)
        };
        let lang = if is_ja { "ja" } else { "en" };
        let embedding = embedder.embed_batch(&[text.as_str()]).expect("embed");
        let mut line = String::new();
        line.push('{');
        line.push_str("\"text\":");
        json_write_escaped_string(&mut line, &text);
        line.push_str(",\"lang\":");
        json_write_escaped_string(&mut line, lang);
        line.push_str(",\"topic\":");
        json_write_escaped_string(&mut line, topic);
        line.push_str(",\"embedding\":");
        json_write_embedding(&mut line, &embedding[0]);
        line.push('}');
        writeln!(w, "{line}").expect("write line");
    }
    w.flush().expect("flush");
    eprintln!("done: wrote {n} queries to {out_path}");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("embed") => {
            let Some(dim) = args.get(2) else { usage() };
            let dim: u32 = dim.parse().expect("dim");
            let text = args.get(3..).unwrap_or(&[]).join(" ");
            if text.is_empty() {
                usage();
            }
            let e = HashingEmbedder::new(dim).expect("embedder");
            let v = e.embed_batch(&[&text]).expect("embed");
            println!("{}", vec_literal(&v[0]));
        }
        Some("seed") => {
            let (Some(db), Some(rows), Some(dim)) = (args.get(2), args.get(3), args.get(4)) else {
                usage()
            };
            let rows: u64 = rows.parse().expect("rows");
            let dim: u32 = dim.parse().expect("dim");
            // バッチ単位でテナントを固定し 10 バッチごとに 1 バッチを tenant-b へ割り当てる。
            // 少量投入でも必ず両テナントが作られるよう、バッチ幅は「行数の 1/10（切り捨て）」
            // を上限 1,000 で丸めた値とする（`rows >= 10` なら総バッチ数は必ず 10 以上になり、
            // 10 バッチ目〔`batch_no == 9`〕が存在する）。`rows < 10` は拒否する。
            if rows < 10 {
                eprintln!("error: rows must be >= 10 so that both tenants receive documents");
                std::process::exit(2);
            }
            let embedder = HashingEmbedder::new(dim).expect("embedder");
            let storage = Storage::open(db).expect("open");
            let schema = TableSchema::new(
                "docs",
                vec![
                    ColumnDef::new("embedding", ColumnType::Vector(dim), false),
                    ColumnDef::new("lang", ColumnType::Text, false),
                    ColumnDef::new("topic", ColumnType::Text, false),
                    ColumnDef::new("body", ColumnType::Text, false),
                ],
            );
            if create_or_verify_table(&storage, &schema) {
                eprintln!("resuming: table docs exists; batches already recorded are skipped");
            }
            let ctx_a = PolicyContext::new("tenant-a").expect("ctx");
            record_or_verify_run_meta(&storage, &ctx_a, rows, dim);
            let ctx_b = PolicyContext::new("tenant-b").expect("ctx");
            let mut rng = Lcg(20260831);
            let batch = (rows / 10).clamp(1, 1000);
            let start = Instant::now();
            let mut id = 1u64;
            let mut batch_no = 0u64;
            let (mut rows_a, mut rows_b) = (0u64, 0u64);
            while id <= rows {
                // `id <= rows` のため `rows - id` は非負で、`end <= rows` が保証される
                // （`id + batch - 1` の直接加算は `rows` が `u64::MAX` 付近でオーバーフローする）。
                let end = id + (batch - 1).min(rows - id);
                // 1 バッチ内はテナントを固定（末尾 1 桁バッチを tenant-b へ）。
                // tenant-a は Public、tenant-b は Private で投入し、RLS 相当の
                // テナント境界を他 DB と比較できるようにする（モジュール冒頭コメント
                // 参照。wire 経由では Private 行は所有テナントにも見えない）。
                let (ctx, tenant_tag, visibility) = if batch_no % 10 == 9 {
                    (&ctx_b, "b", Visibility::Private)
                } else {
                    (&ctx_a, "a", Visibility::Public)
                };
                let mut bodies = Vec::new();
                let mut metas: Vec<(u64, String, String)> = Vec::new();
                for i in id..=end {
                    let (topic, en, ja) = rng.pick(TOPICS);
                    let is_ja = rng.next().is_multiple_of(3);
                    let body = if is_ja {
                        let a = rng.pick(ja);
                        let b = rng.pick(ja);
                        render(rng.pick(JA_TPL), topic, a, b)
                    } else {
                        let a = rng.pick(en);
                        let b = rng.pick(en);
                        render(rng.pick(EN_TPL), topic, a, b)
                    };
                    let body = format!("{body} (doc #{i}, tenant {tenant_tag})");
                    metas.push((
                        i,
                        if is_ja { "ja".into() } else { "en".into() },
                        topic.to_string(),
                    ));
                    bodies.push(body);
                }
                let refs: Vec<&str> = bodies.iter().map(String::as_str).collect();
                let embs = embedder.embed_batch(&refs).expect("embed");
                let encoded: Vec<Vec<u8>> = metas
                    .iter()
                    .zip(bodies.iter())
                    .zip(embs.iter())
                    .map(|(((_, lang, topic), body), emb)| {
                        encode_scalar_columns(
                            &schema,
                            &[
                                Value::Vector(emb.clone()),
                                Value::Text(lang.clone()),
                                Value::Text(topic.clone()),
                                Value::Text(body.clone()),
                            ],
                        )
                        .expect("encode")
                    })
                    .collect();
                let inputs: Vec<(u64, RowInput<'_>)> = metas
                    .iter()
                    .zip(embs.iter())
                    .zip(encoded.iter())
                    .map(|(((i, _, _), emb), meta)| {
                        (
                            *i,
                            RowInput {
                                tenant_id: ctx.tenant_id(),
                                visibility,
                                embedding: emb,
                                metadata: meta,
                            },
                        )
                    })
                    .collect();
                let op = OperationId::parse(&format!("seed-batch-{batch_no}")).expect("op");
                match engine::tenant::insert_rows(&storage, "docs", ctx, &inputs, &op) {
                    Ok(()) => {}
                    Err(TenantWriteError::DuplicateOperationId) => {
                        eprintln!("skip: batch {batch_no} already recorded");
                    }
                    Err(TenantWriteError::OperationIdContentMismatch) => {
                        eprintln!(
                            "error: batch {batch_no} was recorded with different content; \
                             rerun with the same <rows> <dim> or use a new <db> path"
                        );
                        std::process::exit(2);
                    }
                    Err(e) => panic!("insert_rows: {e}"),
                }
                if tenant_tag == "b" {
                    rows_b += end - id + 1;
                } else {
                    rows_a += end - id + 1;
                }
                batch_no += 1;
                if end == rows {
                    break;
                }
                id = end + 1;
                if batch_no.is_multiple_of(10) {
                    eprintln!(
                        "inserted {} rows ({:.1}s)",
                        end,
                        start.elapsed().as_secs_f64()
                    );
                }
            }
            eprintln!(
                "done: {rows} rows (tenant-a {rows_a}, tenant-b {rows_b}), dim {dim}, {:.1}s",
                start.elapsed().as_secs_f64()
            );
        }
        Some("export") => {
            let (Some(db), Some(out_path)) = (args.get(2), args.get(3)) else {
                usage()
            };
            run_export(db, out_path);
        }
        Some("queries") => {
            let (Some(dim), Some(n), Some(out_path)) = (args.get(2), args.get(3), args.get(4))
            else {
                usage()
            };
            let dim: u32 = dim.parse().expect("dim");
            let n: u64 = n.parse().expect("n");
            run_queries(dim, n, out_path);
        }
        _ => usage(),
    }
}
