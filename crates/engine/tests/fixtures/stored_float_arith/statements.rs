//! 保存される定義（`CHECK`・索引・行ポリシー・関数）の計算の版が導入される前のバイナリで固定 DB を作る文と、
//! その DB へ流す問い合わせの一覧（Issue #4647）。生成器（`examples/stored_arith_fixture.rs`）と、固定 DB を
//! 開く試験（`tests/table_rls/stored_float_arith_fixture.rs`）が同じ一覧を使う。
//!
//! `a / 2` は、整数で計算すると `a = 2` と `a = 3` が同じ 1 になり、倍精度で計算すると 1 と 1.5 に分かれる。
//! 一覧はこの違いが結果に出る形だけを選ぶ。資格情報は含まない。

/// 固定 DB を作る文（テナント, SQL）。どちらのテナントも同じ値の行を持つ。
pub const SETUP: &[(&str, &str)] = &[
    ("tenant-a", "CREATE TABLE ck (id INT PRIMARY KEY, a INT, b BIGINT, CONSTRAINT ck_half CHECK (a / 2 = 1), CHECK (b / 2 < 4.5))"),
    ("tenant-a", "CREATE TABLE ix (id INT PRIMARY KEY, a INT, v TEXT)"),
    ("tenant-a", "CREATE INDEX ix_half ON ix ((a / 2))"),
    ("tenant-a", "CREATE INDEX ix_part ON ix (v) WHERE a / 2 = 1"),
    ("tenant-a", "CREATE TABLE ux (id INT PRIMARY KEY, a INT, v TEXT)"),
    ("tenant-a", "CREATE UNIQUE INDEX ux_half ON ux ((a / 2))"),
    ("tenant-a", "CREATE TABLE up (id INT PRIMARY KEY, a INT, k INT)"),
    ("tenant-a", "CREATE UNIQUE INDEX up_part ON up (k) WHERE a / 2 = 1"),
    ("tenant-a", "CREATE TABLE ue (id INT PRIMARY KEY, a INT, k INT)"),
    ("tenant-a", "CREATE UNIQUE INDEX ue_part ON ue ((k / 2)) WHERE a / 2 > 1"),
    ("tenant-a", "CREATE TABLE plain_u (id INT PRIMARY KEY, code TEXT UNIQUE)"),
    ("tenant-a", "CREATE TABLE pol (id INT PRIMARY KEY, a INT)"),
    ("tenant-a", "CREATE FUNCTION half_decl(x) AS x / 2"),
    ("tenant-a", "CREATE FUNCTION half_sql(x INT) RETURNS DOUBLE PRECISION LANGUAGE sql IMMUTABLE AS 'SELECT x / 2'"),
    ("tenant-b", "CREATE FUNCTION half_decl(x) AS x / 4"),
    ("tenant-a", "INSERT INTO ck (id, a, b) VALUES (1, 2, 8)"),
    ("tenant-b", "INSERT INTO ck (id, a, b) VALUES (1, 2, 8)"),
    ("tenant-a", "INSERT INTO ix (id, a, v) VALUES (1, 2, 'x'), (2, 3, 'y'), (3, 5, 'z')"),
    ("tenant-b", "INSERT INTO ix (id, a, v) VALUES (1, 2, 'bx'), (2, 3, 'by')"),
    ("tenant-a", "INSERT INTO ux (id, a, v) VALUES (1, 2, 'x'), (2, 3, 'y')"),
    ("tenant-b", "INSERT INTO ux (id, a, v) VALUES (1, 2, 'bx'), (2, 3, 'by'), (3, 9, 'bz')"),
    ("tenant-a", "INSERT INTO up (id, a, k) VALUES (1, 2, 7), (2, 3, 7)"),
    ("tenant-b", "INSERT INTO up (id, a, k) VALUES (1, 2, 7)"),
    ("tenant-a", "INSERT INTO ue (id, a, k) VALUES (1, 3, 4), (2, 3, 5), (3, 2, 4)"),
    ("tenant-b", "INSERT INTO ue (id, a, k) VALUES (1, 3, 4)"),
    ("tenant-a", "INSERT INTO plain_u (id, code) VALUES (1, 'c1')"),
    ("tenant-b", "INSERT INTO plain_u (id, code) VALUES (1, 'c1')"),
    ("tenant-a", "INSERT INTO pol (id, a) VALUES (1, 2), (2, 3), (3, 4)"),
    ("tenant-b", "INSERT INTO pol (id, a) VALUES (1, 2), (2, 3), (3, 4)"),
    ("tenant-a", "CREATE POLICY p_half ON pol USING (a / 2 >= 1.5) WITH CHECK (a / 2 <= 1)"),
    ("tenant-b", "CREATE POLICY p_half ON pol USING (a / 2 = 1) WITH CHECK (a / 2 = 1)"),
    ("tenant-a", "ALTER TABLE pol ENABLE ROW LEVEL SECURITY"),
    ("tenant-a", "ALTER TABLE pol FORCE ROW LEVEL SECURITY"),
    ("tenant-b", "ALTER TABLE pol ENABLE ROW LEVEL SECURITY"),
    ("tenant-b", "ALTER TABLE pol FORCE ROW LEVEL SECURITY"),
];

/// 固定 DB へ順に流す文（テナント, SQL）。前の文の書き込みは後の文に見える。
pub const PROBES: &[(&str, &str)] = &[
    // CHECK
    ("tenant-a", "INSERT INTO ck (id, a, b) VALUES (2, 3, 8)"),
    ("tenant-a", "INSERT INTO ck (id, a, b) VALUES (3, 2, 9)"),
    ("tenant-a", "INSERT INTO ck (id, a, b) VALUES (4, 2, 7)"),
    ("tenant-b", "UPDATE ck SET a = 3 WHERE id = 1"),
    ("tenant-a", "SELECT id, a, b FROM ck ORDER BY id"),
    ("tenant-b", "SELECT id, a, b FROM ck ORDER BY id"),
    // 式索引・部分索引のある表の読み取り
    ("tenant-a", "SELECT id FROM ix WHERE a / 2 = 1 ORDER BY id"),
    (
        "tenant-a",
        "SELECT id FROM ix WHERE a / 2 = 1 AND v = 'y' ORDER BY id",
    ),
    ("tenant-b", "SELECT id FROM ix WHERE a / 2 = 1 ORDER BY id"),
    ("tenant-a", "INSERT INTO ix (id, a, v) VALUES (4, 3, 'x')"),
    (
        "tenant-a",
        "SELECT id FROM ix WHERE a / 2 = 1 AND v = 'x' ORDER BY id",
    ),
    // 一意の式索引: 1 と 1.5 は別のキー
    ("tenant-a", "INSERT INTO ux (id, a, v) VALUES (3, 2, 'dup')"),
    ("tenant-a", "INSERT INTO ux (id, a, v) VALUES (4, 3, 'dup')"),
    (
        "tenant-a",
        "INSERT INTO ux (id, a, v) VALUES (5, 9, 'other tenant only')",
    ),
    (
        "tenant-a",
        "INSERT INTO ux (id, a, v) VALUES (6, 8, 'next to 9')",
    ),
    ("tenant-b", "INSERT INTO ux (id, a, v) VALUES (4, 9, 'dup')"),
    ("tenant-b", "UPDATE ux SET a = 2 WHERE id = 2"),
    ("tenant-a", "SELECT id, a FROM ux ORDER BY id"),
    ("tenant-b", "SELECT id, a FROM ux ORDER BY id"),
    // 部分一意索引: 述語が真になるのは a = 2 の行だけ
    ("tenant-a", "INSERT INTO up (id, a, k) VALUES (3, 2, 7)"),
    ("tenant-a", "INSERT INTO up (id, a, k) VALUES (4, 3, 7)"),
    ("tenant-a", "UPDATE up SET a = 2 WHERE id = 2"),
    ("tenant-b", "INSERT INTO up (id, a, k) VALUES (2, 3, 7)"),
    ("tenant-a", "SELECT id, a, k FROM up ORDER BY id"),
    // 式を要素に持つ部分一意索引
    ("tenant-a", "INSERT INTO ue (id, a, k) VALUES (4, 3, 4)"),
    ("tenant-a", "INSERT INTO ue (id, a, k) VALUES (5, 2, 4)"),
    ("tenant-a", "INSERT INTO ue (id, a, k) VALUES (6, 3, 7)"),
    ("tenant-a", "INSERT INTO ue (id, a, k) VALUES (7, 3, 6)"),
    ("tenant-a", "SELECT id, a, k FROM ue ORDER BY id"),
    // 式を含まない一意制約（永続索引の形式の版だけが変わる）
    (
        "tenant-a",
        "INSERT INTO plain_u (id, code) VALUES (2, 'c1')",
    ),
    (
        "tenant-b",
        "INSERT INTO plain_u (id, code) VALUES (2, 'c2')",
    ),
    (
        "tenant-a",
        "INSERT INTO plain_u (id, code) VALUES (2, 'c2')",
    ),
    // 行ポリシー: 見える行と書ける行
    ("tenant-a", "SELECT id, a FROM pol ORDER BY id"),
    ("tenant-b", "SELECT id, a FROM pol ORDER BY id"),
    ("tenant-a", "INSERT INTO pol (id, a) VALUES (4, 3)"),
    ("tenant-a", "INSERT INTO pol (id, a) VALUES (5, 2)"),
    ("tenant-b", "UPDATE pol SET a = 3 WHERE id = 1"),
    ("tenant-b", "INSERT INTO pol (id, a) VALUES (6, 2)"),
    ("tenant-b", "SELECT id, a FROM pol ORDER BY id"),
    // 関数の本体
    ("tenant-a", "SELECT id, half_decl(a) FROM ix ORDER BY id"),
    ("tenant-b", "SELECT id, half_decl(a) FROM ix ORDER BY id"),
    ("tenant-a", "SELECT half_sql(3)"),
    ("tenant-a", "SELECT half_sql(-3)"),
    (
        "tenant-a",
        "SELECT id FROM ix WHERE half_decl(a) = 1.5 ORDER BY id",
    ),
    // 名前の変更は計算を変えない
    ("tenant-a", "ALTER TABLE ck RENAME COLUMN a TO a2"),
    ("tenant-a", "INSERT INTO ck (id, a2, b) VALUES (5, 3, 1)"),
    ("tenant-a", "INSERT INTO ck (id, a2, b) VALUES (5, 2, 1)"),
    ("tenant-a", "ALTER TABLE ux RENAME COLUMN a TO a2"),
    (
        "tenant-a",
        "INSERT INTO ux (id, a2, v) VALUES (7, 3, 'dup')",
    ),
    ("tenant-a", "INSERT INTO ux (id, a2, v) VALUES (7, 5, 'ok')"),
    (
        "tenant-a",
        "INSERT INTO ux (id, a2, v) VALUES (8, 4, 'next to 5')",
    ),
    ("tenant-a", "ALTER TABLE up RENAME COLUMN a TO a2"),
    ("tenant-a", "INSERT INTO up (id, a2, k) VALUES (8, 3, 7)"),
    ("tenant-a", "INSERT INTO up (id, a2, k) VALUES (9, 2, 7)"),
    ("tenant-a", "ALTER POLICY p_half ON pol RENAME TO p_half2"),
    ("tenant-a", "SELECT id, a FROM pol ORDER BY id"),
    ("tenant-a", "ALTER TABLE pol RENAME TO pol2"),
    ("tenant-a", "SELECT id, a FROM pol2 ORDER BY id"),
    ("tenant-b", "SELECT id, a FROM pol2 ORDER BY id"),
];
