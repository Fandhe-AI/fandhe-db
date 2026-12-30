//! 固定 DB `legacy.redb` に対する `statements::PROBES` の結果（コミット `a9a37a74d` のバイナリの記録。
//! Issue #4647）。`examples/stored_arith_fixture.rs` の出力で、手で書き換えない。

/// `PROBES` と同じ順の結果。行は `rows:<セル>`、成功は `ok`、失敗は `err:<wire_code>`。
#[rustfmt::skip]
pub const EXPECTED: &[&str] = &[
    // tenant-a: INSERT INTO ck (id, a, b) VALUES (2, 3, 8)
    r#"err:23514"#,
    // tenant-a: INSERT INTO ck (id, a, b) VALUES (3, 2, 9)
    r#"err:23514"#,
    // tenant-a: INSERT INTO ck (id, a, b) VALUES (4, 2, 7)
    r#"ok"#,
    // tenant-b: UPDATE ck SET a = 3 WHERE id = 1
    r#"err:23514"#,
    // tenant-a: SELECT id, a, b FROM ck ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2), SignedInteger(8)], [SignedInteger(4), SignedInteger(2), SignedInteger(7)]]"#,
    // tenant-b: SELECT id, a, b FROM ck ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2), SignedInteger(8)]]"#,
    // tenant-a: SELECT id FROM ix WHERE a / 2 = 1 ORDER BY id
    r#"rows:[[SignedInteger(1)], [SignedInteger(2)]]"#,
    // tenant-a: SELECT id FROM ix WHERE a / 2 = 1 AND v = 'y' ORDER BY id
    r#"rows:[[SignedInteger(2)]]"#,
    // tenant-b: SELECT id FROM ix WHERE a / 2 = 1 ORDER BY id
    r#"rows:[[SignedInteger(1)], [SignedInteger(2)]]"#,
    // tenant-a: INSERT INTO ix (id, a, v) VALUES (4, 3, 'x')
    r#"ok"#,
    // tenant-a: SELECT id FROM ix WHERE a / 2 = 1 AND v = 'x' ORDER BY id
    r#"rows:[[SignedInteger(1)], [SignedInteger(4)]]"#,
    // tenant-a: INSERT INTO ux (id, a, v) VALUES (3, 2, 'dup')
    r#"err:23505"#,
    // tenant-a: INSERT INTO ux (id, a, v) VALUES (4, 3, 'dup')
    r#"err:23505"#,
    // tenant-a: INSERT INTO ux (id, a, v) VALUES (5, 9, 'other tenant only')
    r#"ok"#,
    // tenant-a: INSERT INTO ux (id, a, v) VALUES (6, 8, 'next to 9')
    r#"ok"#,
    // tenant-b: INSERT INTO ux (id, a, v) VALUES (4, 9, 'dup')
    r#"err:23505"#,
    // tenant-b: UPDATE ux SET a = 2 WHERE id = 2
    r#"err:23505"#,
    // tenant-a: SELECT id, a FROM ux ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2)], [SignedInteger(2), SignedInteger(3)], [SignedInteger(5), SignedInteger(9)], [SignedInteger(6), SignedInteger(8)]]"#,
    // tenant-b: SELECT id, a FROM ux ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2)], [SignedInteger(2), SignedInteger(3)], [SignedInteger(3), SignedInteger(9)]]"#,
    // tenant-a: INSERT INTO up (id, a, k) VALUES (3, 2, 7)
    r#"err:23505"#,
    // tenant-a: INSERT INTO up (id, a, k) VALUES (4, 3, 7)
    r#"ok"#,
    // tenant-a: UPDATE up SET a = 2 WHERE id = 2
    r#"err:23505"#,
    // tenant-b: INSERT INTO up (id, a, k) VALUES (2, 3, 7)
    r#"ok"#,
    // tenant-a: SELECT id, a, k FROM up ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2), SignedInteger(7)], [SignedInteger(2), SignedInteger(3), SignedInteger(7)], [SignedInteger(4), SignedInteger(3), SignedInteger(7)]]"#,
    // tenant-a: INSERT INTO ue (id, a, k) VALUES (4, 3, 4)
    r#"err:23505"#,
    // tenant-a: INSERT INTO ue (id, a, k) VALUES (5, 2, 4)
    r#"ok"#,
    // tenant-a: INSERT INTO ue (id, a, k) VALUES (6, 3, 7)
    r#"ok"#,
    // tenant-a: INSERT INTO ue (id, a, k) VALUES (7, 3, 6)
    r#"ok"#,
    // tenant-a: SELECT id, a, k FROM ue ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(3), SignedInteger(4)], [SignedInteger(2), SignedInteger(3), SignedInteger(5)], [SignedInteger(3), SignedInteger(2), SignedInteger(4)], [SignedInteger(5), SignedInteger(2), SignedInteger(4)], [SignedInteger(6), SignedInteger(3), SignedInteger(7)], [SignedInteger(7), SignedInteger(3), SignedInteger(6)]]"#,
    // tenant-a: INSERT INTO plain_u (id, code) VALUES (2, 'c1')
    r#"err:23505"#,
    // tenant-b: INSERT INTO plain_u (id, code) VALUES (2, 'c2')
    r#"ok"#,
    // tenant-a: INSERT INTO plain_u (id, code) VALUES (2, 'c2')
    r#"ok"#,
    // tenant-a: SELECT id, a FROM pol ORDER BY id
    r#"rows:[[SignedInteger(2), SignedInteger(3)], [SignedInteger(3), SignedInteger(4)]]"#,
    // tenant-b: SELECT id, a FROM pol ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2)]]"#,
    // tenant-a: INSERT INTO pol (id, a) VALUES (4, 3)
    r#"err:42501"#,
    // tenant-a: INSERT INTO pol (id, a) VALUES (5, 2)
    r#"ok"#,
    // tenant-b: UPDATE pol SET a = 3 WHERE id = 1
    r#"err:42501"#,
    // tenant-b: INSERT INTO pol (id, a) VALUES (6, 2)
    r#"ok"#,
    // tenant-b: SELECT id, a FROM pol ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2)], [SignedInteger(6), SignedInteger(2)]]"#,
    // tenant-a: SELECT id, half_decl(a) FROM ix ORDER BY id
    r#"rows:[[SignedInteger(1), Float(1.0)], [SignedInteger(2), Float(1.5)], [SignedInteger(3), Float(2.5)], [SignedInteger(4), Float(1.5)]]"#,
    // tenant-b: SELECT id, half_decl(a) FROM ix ORDER BY id
    r#"rows:[[SignedInteger(1), Float(0.5)], [SignedInteger(2), Float(0.75)]]"#,
    // tenant-a: SELECT half_sql(3)
    r#"rows:[[Float(1.0)]]"#,
    // tenant-a: SELECT half_sql(-3)
    r#"rows:[[Float(-1.0)]]"#,
    // tenant-a: SELECT id FROM ix WHERE half_decl(a) = 1.5 ORDER BY id
    r#"rows:[[SignedInteger(2)], [SignedInteger(4)]]"#,
    // tenant-a: ALTER TABLE ck RENAME COLUMN a TO a2
    r#"ok"#,
    // tenant-a: INSERT INTO ck (id, a2, b) VALUES (5, 3, 1)
    r#"err:23514"#,
    // tenant-a: INSERT INTO ck (id, a2, b) VALUES (5, 2, 1)
    r#"ok"#,
    // tenant-a: ALTER TABLE ux RENAME COLUMN a TO a2
    r#"ok"#,
    // tenant-a: INSERT INTO ux (id, a2, v) VALUES (7, 3, 'dup')
    r#"err:23505"#,
    // tenant-a: INSERT INTO ux (id, a2, v) VALUES (7, 5, 'ok')
    r#"ok"#,
    // tenant-a: INSERT INTO ux (id, a2, v) VALUES (8, 4, 'next to 5')
    r#"ok"#,
    // tenant-a: ALTER TABLE up RENAME COLUMN a TO a2
    r#"ok"#,
    // tenant-a: INSERT INTO up (id, a2, k) VALUES (8, 3, 7)
    r#"ok"#,
    // tenant-a: INSERT INTO up (id, a2, k) VALUES (9, 2, 7)
    r#"err:23505"#,
    // tenant-a: ALTER POLICY p_half ON pol RENAME TO p_half2
    r#"ok"#,
    // tenant-a: SELECT id, a FROM pol ORDER BY id
    r#"rows:[[SignedInteger(2), SignedInteger(3)], [SignedInteger(3), SignedInteger(4)]]"#,
    // tenant-a: ALTER TABLE pol RENAME TO pol2
    r#"ok"#,
    // tenant-a: SELECT id, a FROM pol2 ORDER BY id
    r#"rows:[[SignedInteger(2), SignedInteger(3)], [SignedInteger(3), SignedInteger(4)]]"#,
    // tenant-b: SELECT id, a FROM pol2 ORDER BY id
    r#"rows:[[SignedInteger(1), SignedInteger(2)], [SignedInteger(6), SignedInteger(2)]]"#,
];
