"""scripts/pg17_compare.py（Issue #3698 の PG17 照合ドライバ）の単体テスト。

ネットワーク・docker を使わず、シナリオ解析・メッセージ枠・応答の正規化・受信検証だけを確かめる。
`make scripts-test` から走る。
"""

import importlib.util
import io
import pathlib
import struct
import unittest
import unittest.mock

_SPEC = importlib.util.spec_from_file_location(
    "pg17_compare", pathlib.Path(__file__).resolve().parent.parent / "pg17_compare.py"
)
pc = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(pc)


class ParseScenarioTest(unittest.TestCase):
    def test_comments_and_blank_lines_are_skipped(self):
        cmds = pc.parse_scenario("# c\n\nQ SELECT 1\nS\n", "pg")
        self.assertEqual(cmds, [("Q", "SELECT 1", False), ("S", "", False)])

    def test_target_directive_applies_to_next_line_only(self):
        text = "@pg\nQ SELECT 1\n@fandhe\nQ SELECT 2\nQ SELECT 3\n"
        self.assertEqual(pc.parse_scenario(text, "pg"), [("Q", "SELECT 1", True), ("Q", "SELECT 3", False)])
        self.assertEqual(pc.parse_scenario(text, "fandhe"), [("Q", "SELECT 2", True), ("Q", "SELECT 3", False)])

    def test_unknown_directive_is_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("X nope\n", "pg")

    def test_missing_arguments_are_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("Q\n", "pg")

    def test_dangling_or_consecutive_target_directives_are_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("@pg\n", "pg")
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("@pg\n@fandhe\nQ SELECT 1\n", "pg")


class _ScriptedConn:
    """run の記録先の検証用。送信を溜め、応答は固定の記録行（タグと RFQ）で返す。"""

    def __init__(self):
        self.sent = []

    def send(self, data):
        self.sent.append(data)

    def collect_until_ready(self, quiet):
        return ["TAG OK", "RFQ I"]


class RunRecordTest(unittest.TestCase):
    def test_one_sided_commands_stay_out_of_comparison_record(self):
        text = "Q SELECT 1\n@pg\nQ CREATE TABLE only_pg(a int)\n@pg\nQ SELECT 2\nQ SELECT 3\n"
        out, diag = io.StringIO(), io.StringIO()
        pc.run(_ScriptedConn(), pc.parse_scenario(text, "pg"), out, diag)
        self.assertIn("-- Q SELECT 1", out.getvalue())
        self.assertIn("-- Q SELECT 3", out.getvalue())
        self.assertNotIn("only_pg", out.getvalue())
        self.assertIn("-- Q CREATE TABLE only_pg(a int)", diag.getvalue())
        self.assertIn("-- Q SELECT 2", diag.getvalue())

    def test_both_sides_record_identically_when_only_common_commands_remain(self):
        text = "Q SELECT 1\n@pg\nQ SELECT 9\nQ SELECT 3\n"
        outs = {}
        for target in ("pg", "fandhe"):
            out = io.StringIO()
            pc.run(_ScriptedConn(), pc.parse_scenario(text, target), out, io.StringIO())
            outs[target] = out.getvalue()
        self.assertEqual(outs["pg"], outs["fandhe"])
        self.assertIn("-- Q SELECT 3", outs["pg"])

    def test_one_sided_q_bang_stays_out_of_comparison_record(self):
        text = "@fandhe\nQ! EXPLAIN SELECT 1\nQ SELECT 2\n"
        out, diag = io.StringIO(), io.StringIO()
        pc.run(_ScriptedConn(), pc.parse_scenario(text, "fandhe"), out, diag)
        self.assertNotIn("EXPLAIN", out.getvalue())
        self.assertIn("-- Q! EXPLAIN SELECT 1", diag.getvalue())

    def test_one_sided_q_in_pending_extended_batch_is_rejected(self):
        for one in ("Q SELECT 9", "Q! SELECT 9"):
            text = "P a SELECT 1\n@pg\n%s\nS\n" % one
            for target in ("pg", "fandhe"):
                with self.assertRaises(pc.ScenarioError):
                    pc.parse_scenario(text, target)

    def test_one_sided_q_after_sync_is_allowed(self):
        text = "P a SELECT 1\nS\n@pg\nQ SELECT 9\nQ SELECT 3\n"
        out = io.StringIO()
        pc.run(_ScriptedConn(), pc.parse_scenario(text, "pg"), out, io.StringIO())
        self.assertNotIn("SELECT 9", out.getvalue())

    def test_one_sided_s_and_extended_are_rejected_on_both_targets(self):
        for line in ("S", "P a SELECT 1", "B p a", "D S a", "E p", "C S a"):
            for target in ("pg", "fandhe"):
                with self.assertRaises(pc.ScenarioError):
                    pc.parse_scenario("@pg\n%s\nQ SELECT 1\n" % line, target)


class FrameTest(unittest.TestCase):
    def test_frame_length_includes_itself(self):
        self.assertEqual(pc.frame(b"S", b""), b"S\x00\x00\x00\x04")

    def test_parse_message(self):
        msg = pc.build_ext("P", "s1 SELECT 1")
        self.assertEqual(msg[:1], b"P")
        self.assertEqual(struct.unpack("!I", msg[1:5])[0], len(msg) - 1)
        self.assertIn(b"s1\x00SELECT 1\x00", msg)

    def test_bind_null_param(self):
        msg = pc.build_ext("B", "p s \\N 5")
        self.assertIn(struct.pack("!i", -1), msg)
        self.assertIn(struct.pack("!i", 1) + b"5", msg)

    def test_invalid_extended_arguments_are_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.build_ext("D", "X name")
        with self.assertRaises(pc.ScenarioError):
            pc.build_ext("E", "p abc")
        with self.assertRaises(pc.ScenarioError):
            pc.build_ext("B", "onlyportal")


class NormalizeTest(unittest.TestCase):
    def test_error_sqlstate(self):
        payload = b"SERROR\x00C42P01\x00Mmsg\x00\x00"
        self.assertEqual(pc.error_sqlstate(payload), "42P01")
        self.assertEqual(pc.error_sqlstate(b"Mmsg\x00\x00"), "?????")

    def test_escape_value(self):
        self.assertEqual(pc.escape_value(None), "\\N")
        self.assertEqual(pc.escape_value("a\tb\nc\\"), "a\\tb\\nc\\\\")

    def test_data_row_and_null(self):
        payload = struct.pack("!H", 2) + struct.pack("!i", 1) + b"x" + struct.pack("!i", -1)
        self.assertEqual(pc.parse_data_row(payload), ["x", None])

    def test_data_row_negative_length_other_than_minus_one_is_rejected(self):
        for ln in (-2, -100, -(2**31)):
            payload = struct.pack("!H", 1) + struct.pack("!i", ln)
            with self.assertRaises(pc.ProtocolError):
                pc.parse_data_row(payload)

    def test_trailing_bytes_are_rejected(self):
        row = struct.pack("!H", 1) + struct.pack("!i", 1) + b"x" + b"\0"
        with self.assertRaises(pc.ProtocolError):
            pc.parse_data_row(row)
        field = b"id\x00" + struct.pack("!IHIhih", 0, 0, 23, 4, -1, 0)
        with self.assertRaises(pc.ProtocolError):
            pc.parse_row_description(struct.pack("!H", 1) + field + b"\0")
        with self.assertRaises(pc.ProtocolError):
            pc.parse_param_description(struct.pack("!H", 1) + struct.pack("!I", 23) + b"\0")

    def test_invalid_utf8_is_rejected_and_replacement_char_is_kept(self):
        with self.assertRaises(pc.ProtocolError):
            pc.parse_data_row(struct.pack("!H", 1) + struct.pack("!i", 1) + b"\xff")
        ok = pc.parse_data_row(struct.pack("!H", 1) + struct.pack("!i", 3) + "\ufffd".encode())
        self.assertEqual(ok, ["\ufffd"])
        field = b"\xff\x00" + struct.pack("!IHIhih", 0, 0, 23, 4, -1, 0)
        with self.assertRaises(pc.ProtocolError):
            pc.parse_row_description(struct.pack("!H", 1) + field)

    def test_truncated_data_row_is_rejected(self):
        payload = struct.pack("!H", 1) + struct.pack("!i", 50) + b"x"
        with self.assertRaises(pc.ProtocolError):
            pc.parse_data_row(payload)

    def test_row_description(self):
        field = b"id\x00" + struct.pack("!IHIhih", 0, 0, 23, 4, -1, 0)
        payload = struct.pack("!H", 1) + field
        self.assertEqual(pc.parse_row_description(payload), ["id:23"])

    def test_param_description_bounds(self):
        with self.assertRaises(pc.ProtocolError):
            pc.parse_param_description(struct.pack("!H", 3) + struct.pack("!I", 23))


class _FakeSock:
    def __init__(self, data):
        self.data = data

    def recv(self, n):
        chunk, self.data = self.data[:n], self.data[n:]
        return chunk


def _msg(ty, body):
    return ty + struct.pack("!I", len(body) + 4) + body


def _conn_with(data):
    conn = pc.Conn.__new__(pc.Conn)
    conn.sock = _FakeSock(data)
    return conn


class ReceiveValidationTest(unittest.TestCase):
    def test_negative_or_too_small_length_is_rejected(self):
        with self.assertRaises(pc.ProtocolError):
            _conn_with(b"Z" + struct.pack("!I", 3)).read_msg()

    def test_oversized_length_is_rejected(self):
        with self.assertRaises(pc.ProtocolError):
            _conn_with(b"D" + struct.pack("!I", pc.MAX_MSG_LEN + 5)).read_msg()

    def test_unknown_message_type_aborts_record(self):
        data = b"?" + struct.pack("!I", 4)
        with self.assertRaises(pc.ProtocolError):
            _conn_with(data).collect_until_ready(False)

    def test_ready_for_query_state_is_recorded(self):
        data = b"C" + struct.pack("!I", 4 + 6) + b"BEGIN\x00"[:6]
        data += b"Z" + struct.pack("!I", 5) + b"T"
        self.assertEqual(_conn_with(data).collect_until_ready(False), ["TAG BEGIN", "RFQ T"])

    def test_unsupported_auth_fails_closed(self):
        data = b"R" + struct.pack("!I", 8) + struct.pack("!I", 10)
        fake = _FakeSock(data)
        fake.settimeout = lambda _t: None
        fake.sendall = lambda _d: None
        with unittest.mock.patch.object(pc.socket, "create_connection", return_value=fake):
            with self.assertRaises(pc.ProtocolError):
                pc.Conn("127.0.0.1", 1, "u", "d", "pw")


class QuietValidationTest(unittest.TestCase):
    """Q! でも応答の検証は行い、記録への出力だけを省くことを固定する。"""

    ZREADY = _msg(b"Z", b"I")

    def test_quiet_still_rejects_malformed_data_row(self):
        for body in (
            struct.pack("!H", 1) + struct.pack("!i", 1) + b"x" + b"\0",  # 余剰バイト
            struct.pack("!H", 1) + struct.pack("!i", 1) + b"\xff",  # 不正な UTF-8
            struct.pack("!H", 1) + struct.pack("!i", -2),  # 不正な長さ
        ):
            with self.assertRaises(pc.ProtocolError):
                _conn_with(_msg(b"D", body) + self.ZREADY).collect_until_ready(True)

    def test_quiet_still_rejects_malformed_row_description(self):
        field = b"id\x00" + struct.pack("!IHIhih", 0, 0, 23, 4, -1, 0)
        with self.assertRaises(pc.ProtocolError):
            _conn_with(_msg(b"T", struct.pack("!H", 1) + field + b"\0") + self.ZREADY).collect_until_ready(True)

    def test_quiet_omits_valid_rows_and_columns(self):
        field = b"id\x00" + struct.pack("!IHIhih", 0, 0, 23, 4, -1, 0)
        data = (
            _msg(b"T", struct.pack("!H", 1) + field)
            + _msg(b"D", struct.pack("!H", 1) + struct.pack("!i", 1) + b"x")
            + self.ZREADY
        )
        self.assertEqual(_conn_with(data).collect_until_ready(True), ["RFQ I"])


class StrictMessageShapeTest(unittest.TestCase):
    """受信する全メッセージ種別について、宣言された形と完全に一致しないものを拒否する。"""

    READY = _msg(b"Z", b"I")

    def _collect(self, ty, body):
        return _conn_with(_msg(ty, body) + self.READY).collect_until_ready(False)

    def test_ready_for_query_shape(self):
        for body in (b"", b"IX", b"X", b"i"):
            with self.assertRaises(pc.ProtocolError):
                _conn_with(_msg(b"Z", body)).collect_until_ready(False)
        for st in (b"I", b"T", b"E"):
            self.assertEqual(_conn_with(_msg(b"Z", st)).collect_until_ready(False), ["RFQ " + st.decode()])

    def test_command_complete_terminator(self):
        for body in (b"BEGIN", b"BEGIN\0\0", b"BE\0GIN\0", b"\0\0", b""):
            with self.assertRaises(pc.ProtocolError):
                self._collect(b"C", body)
        self.assertEqual(self._collect(b"C", b"INSERT 0 1\0"), ["TAG INSERT 0 1", "RFQ I"])
        with self.assertRaises(pc.ProtocolError):
            self._collect(b"C", b"\xff\0")

    def test_empty_payload_messages_reject_extra_bytes(self):
        for ty in (b"I", b"1", b"2", b"3", b"n", b"s"):
            self.assertEqual(len(self._collect(ty, b"")), 2)
            with self.assertRaises(pc.ProtocolError):
                self._collect(ty, b"x")

    def test_error_and_notice_shape(self):
        good = b"C42P01\0Mmsg\0\0"
        self.assertEqual(self._collect(b"E", good), ["ERR 42P01", "RFQ I"])
        self.assertEqual(self._collect(b"N", good), ["RFQ I"])
        for ty in (b"E", b"N"):
            for body in (b"C42P01\0", b"C42P01\0\0x", b"C42P01", b"", b"C\xff\0\0"):
                with self.assertRaises(pc.ProtocolError):
                    self._collect(ty, body)

    def test_parameter_status_and_backend_key_data_shape(self):
        self.assertEqual(self._collect(b"S", b"a\0b\0"), ["RFQ I"])
        self.assertEqual(self._collect(b"K", struct.pack("!II", 1, 2)), ["RFQ I"])
        for body in (b"a\0b", b"a\0b\0\0", b"a\0", b""):
            with self.assertRaises(pc.ProtocolError):
                self._collect(b"S", body)
        for body in (b"", struct.pack("!I", 1), struct.pack("!III", 1, 2, 3)):
            with self.assertRaises(pc.ProtocolError):
                self._collect(b"K", body)

    def test_parameter_description_length_must_match(self):
        with self.assertRaises(pc.ProtocolError):
            self._collect(b"t", struct.pack("!H", 1))
        with self.assertRaises(pc.ProtocolError):
            self._collect(b"t", struct.pack("!H", 0) + b"\0")


if __name__ == "__main__":
    unittest.main()
