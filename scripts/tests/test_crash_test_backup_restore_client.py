"""scripts/crash_test_backup_restore_client.py の時刻解析（Issue #3153・RECOVER-14 ポインタ）の単体試験。

crash_test_pitr.sh が server の `clock_timestamp()` の文字列を µs へ変換する純関数
`parse_timestamptz_us` の正常系・境界・拒否を確かめる。標準ライブラリのみ。
"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from crash_test_backup_restore_client import (  # noqa: E402
    _bind_msg,
    _error_fields,
    _execute_msg,
    _parse_msg,
    _ss_stmts,
    _sync_msg,
    check_sections,
    cmd_ss_self_check,
    parse_timestamptz_us,
)

# 2024-01-02 03:04:05 UTC のエポック秒
BASE = 1704164645


class ParseTimestamptzTest(unittest.TestCase):
    def test_fraction_digits(self):
        self.assertEqual(parse_timestamptz_us("2024-01-02 03:04:05+00"), BASE * 10**6)
        self.assertEqual(parse_timestamptz_us("2024-01-02 03:04:05.5+00"), BASE * 10**6 + 500000)
        self.assertEqual(parse_timestamptz_us("2024-01-02 03:04:05.123456+00"), BASE * 10**6 + 123456)
        self.assertEqual(parse_timestamptz_us("2024-01-02 03:04:05.01+00"), BASE * 10**6 + 10000)

    def test_offsets(self):
        self.assertEqual(parse_timestamptz_us("2024-01-02 12:04:05+09:00"), BASE * 10**6)
        self.assertEqual(parse_timestamptz_us("2024-01-01 22:04:05-05"), BASE * 10**6)
        self.assertEqual(parse_timestamptz_us("2024-01-02 12:04:05+0900"), BASE * 10**6)

    def test_no_zone_is_utc(self):
        self.assertEqual(parse_timestamptz_us("2024-01-02 03:04:05.897727"), BASE * 10**6 + 897727)

    def test_second_rollover(self):
        a = parse_timestamptz_us("2024-12-31 23:59:59.999999+00")
        b = parse_timestamptz_us("2025-01-01 00:00:00+00")
        self.assertEqual(b - a, 1)

    def test_rejects(self):
        for bad in [
            "",
            "2024-01-02T03:04:05+00",
            "2024-01-02 03:04:05.1234567+00",
            "2024-01-02 03:04:05+00 x",
            "2024-13-02 03:04:05+00",
            "2024-02-30 03:04:05+00",
            "2024-01-02 24:04:05+00",
            "2024-01-02 03:60:05+00",
            "2024-01-02 03:04:05+24",
        ]:
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    parse_timestamptz_us(bad)


class SyncSectionHelpersTest(unittest.TestCase):
    """Issue #4324 の `ss-*` の純関数（フレーム組み立て・ErrorResponse の解析・判定）。"""

    def test_frames(self):
        self.assertEqual(_sync_msg(), b"S\x00\x00\x00\x04")
        self.assertEqual(_execute_msg(), b"E\x00\x00\x00\x09\x00\x00\x00\x00\x00")
        self.assertEqual(_bind_msg(), b"B\x00\x00\x00\x0c" + b"\x00" * 8)
        self.assertEqual(_parse_msg("X"), b"P\x00\x00\x00\x09\x00X\x00\x00\x00")

    def test_error_fields(self):
        payload = b"SERROR\x00C23505\x00Mboom\x00\x00"
        self.assertEqual(_error_fields(payload), ("23505", "boom"))
        self.assertEqual(_error_fields(b"\x00"), ("", ""))

    def test_statements_use_only_integers(self):
        stmts = _ss_stmts(7)
        self.assertEqual(len(stmts), 4)
        self.assertIn("VALUES (14, 7, 'a')", stmts[0])
        self.assertIn("'ss-7-log'", stmts[3])

    def test_check_sections(self):
        full = [("0", "0", "a"), ("1", "0", "b")]
        self.assertTrue(check_sections(full, [("0",)], 1)[0])
        self.assertTrue(check_sections([], [], 0)[0])
        self.assertFalse(check_sections(full[:1], [("0",)], 1)[0])
        self.assertFalse(check_sections(full, [], 1)[0])
        self.assertFalse(check_sections(full, [("0",)], 2)[0])
        self.assertFalse(check_sections(full, [("0",)], 0)[0])

    def test_self_check(self):
        self.assertEqual(cmd_ss_self_check(), 0)


if __name__ == "__main__":
    unittest.main()
