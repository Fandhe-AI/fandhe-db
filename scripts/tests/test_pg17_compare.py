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

    def collect_until_ready(self, quiet, notices=False, params=False):
        self.notices = notices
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


class ParameterStatusRecordTest(unittest.TestCase):
    def test_only_time_zone_is_recorded_and_only_when_opted_in(self):
        conn = pc.Conn.__new__(pc.Conn)
        tz = b"TimeZone\x00Asia/Tokyo\x00"
        self.assertEqual(conn.render_msg(b"S", tz, False), [])
        self.assertEqual(conn.render_msg(b"S", tz, False, params=True), ["PARAM TimeZone Asia/Tokyo"])
        self.assertEqual(conn.render_msg(b"S", b"application_name\x00x\x00", False, params=True), [])

    def test_sp_ends_a_pending_batch_like_s(self):
        cmds = pc.parse_scenario("P s SELECT 1\nSP\nQP SELECT 1\n", "pg")
        self.assertEqual([c[0] for c in cmds], ["P", "SP", "QP"])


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


class AuxAndFlushParseTest(unittest.TestCase):
    def test_q2_does_not_change_pending(self):
        cmds = pc.parse_scenario("P a SELECT 1\nH\nQ2 SELECT 2\nS\n", "pg")
        self.assertEqual([c[0] for c in cmds], ["P", "H", "Q2", "S"])

    def test_q2_after_unflushed_extended_is_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("P a SELECT 1\nQ2 SELECT 2\n", "pg")

    def test_q2_after_sync_or_flush_is_allowed(self):
        pc.parse_scenario("P a SELECT 1\nS\nQ2 SELECT 2\n", "pg")
        pc.parse_scenario("P a SELECT 1\nH\nQ2 SELECT 2\n", "pg")

    def test_q2_after_new_extended_following_flush_is_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("P a SELECT 1\nH\nB p a\nQ2 SELECT 2\n", "pg")

    def test_one_sided_q2_and_h_are_rejected(self):
        for line in ("Q2 SELECT 1", "H"):
            for target in ("pg", "fandhe"):
                with self.assertRaises(pc.ScenarioError):
                    pc.parse_scenario("@pg\n%s\nQ SELECT 1\n" % line, target)

    def test_h_keeps_pending(self):
        # H の後も Q は共通バッチを Sync する（run で SYNC が出る）
        out = io.StringIO()
        conn = _FlushConn([[(b"1", b"")]])
        pc.run(conn, pc.parse_scenario("P a SELECT 1\nH\nQ SELECT 2\n", "pg"), out)
        self.assertIn("== FLUSH\nPARSE_OK\n== SYNC", out.getvalue())


class _FlushConn:
    """H の読み取りの検証用。collect_flushed は固定のメッセージ列を実際の Conn と同じ規則で読む。"""

    def __init__(self, batches):
        self.sent = []
        self.msgs = [m for b in batches for m in b]

    def send(self, data):
        self.sent.append(data)

    def read_msg(self):
        return self.msgs.pop(0)

    def collect_until_ready(self, quiet, notices=False, params=False):
        return ["RFQ I"]

    render_msg = pc.Conn.render_msg
    collect_flushed = pc.Conn.collect_flushed


class FlushReadTest(unittest.TestCase):
    def _run(self, text, msgs):
        conn = _FlushConn([msgs])
        out = io.StringIO()
        pc.run(conn, pc.parse_scenario(text, "pg"), out)
        return conn, out.getvalue()

    def test_stops_after_one_completion_per_command(self):
        done = struct.pack("!H", 0)
        conn, out = self._run(
            "P a SELECT 1\nB p a\nD S a\nH\n",
            [(b"1", b""), (b"2", b""), (b"t", done), (b"n", b"")],
        )
        self.assertIn("PARSE_OK\nBIND_OK\nPARAMS \nNODATA\n", out)
        self.assertEqual(conn.msgs, [])

    def test_describe_t_message_is_not_a_completion(self):
        conn, out = self._run("D S a\nH\n", [(b"t", struct.pack("!H", 0)), (b"n", b"")])
        self.assertEqual(conn.msgs, [])

    def test_portal_suspended_counts_as_completion(self):
        _, out = self._run("E p 1\nH\n", [(b"s", b"")])
        self.assertIn("SUSPENDED", out)

    def test_error_stops_and_later_h_reads_nothing(self):
        err = b"C23505\0\0"
        conn, out = self._run(
            "E p\nE q\nH\nE r\nH\n", [(b"E", err)]
        )
        self.assertIn("ERR 23505", out)
        self.assertEqual(out.count("== FLUSH"), 2)

    def test_unexpected_ready_for_query_is_rejected(self):
        with self.assertRaises(pc.ProtocolError):
            self._run("P a SELECT 1\nH\n", [(b"Z", b"I")])


class Q2RunTest(unittest.TestCase):
    def test_q2_goes_to_aux_without_sync_on_main(self):
        aux = _ScriptedConn()
        out = io.StringIO()
        text = "P a SELECT 1\nH\nQ2 SELECT 2\n"
        pc.run(_FlushConn([[(b"1", b"")]]), pc.parse_scenario(text, "pg"), out, None, lambda: aux)
        self.assertIn("-- Q2 SELECT 2\n[2] TAG OK\n[2] RFQ I\n", out.getvalue())
        self.assertEqual(aux.sent[0][:1], b"Q")
        self.assertEqual(aux.sent[-1][:1], b"X")

    def test_q2_without_factory_is_rejected(self):
        with self.assertRaises(pc.ScenarioError):
            pc.run(_ScriptedConn(), pc.parse_scenario("Q2 SELECT 1\n", "pg"), io.StringIO())


class InterruptingQueryTest(unittest.TestCase):
    """`QI`（Issue #4574）は Sync を足さずに簡易クエリを流す。`""` は無名の名前。"""

    def test_parse_requires_flush_and_rejects_one_sided(self):
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("P a SELECT 1\nQI SELECT 2\n", "pg")
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("@pg\nQI SELECT 1\n", "pg")
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("QI\n", "pg")
        # QI は共通バッチを Sync しないので、後の片側 Q は拒否のまま
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("P a SELECT 1\nH\nQI SELECT 2\n@pg\nQ SELECT 3\n", "pg")

    def test_no_sync_before_qi_and_describe_stays_in_the_same_cycle(self):
        conn = _FlushConn([[(b"1", b"")]])
        out = io.StringIO()
        pc.run(conn, pc.parse_scenario("P a SELECT 1\nH\nQI SELECT 2\nD S a\nS\n", "pg"), out)
        self.assertEqual([m[:1] for m in conn.sent], [b"P", b"H", b"Q", b"D", b"S", b"X"])
        self.assertIn("-- QI SELECT 2\nRFQ I\n-- D S a\n== SYNC\n", out.getvalue())

    def test_qi_after_an_error_in_the_cycle_is_rejected(self):
        conn = _FlushConn([[(b"E", b"C42703\0\0")]])
        cmds = pc.parse_scenario("P a SELECT nope\nH\nQI SELECT 2\n", "pg")
        with self.assertRaises(pc.ScenarioError):
            pc.run(conn, cmds, io.StringIO())

    def test_empty_name_token(self):
        self.assertEqual(pc.build_ext("B", '"" s'), pc.frame(b"B", b"\0s\0" + struct.pack("!HHH", 0, 0, 0)))
        self.assertEqual(pc.build_ext("P", '"" SELECT 1'), pc.frame(b"P", b"\0SELECT 1\0" + struct.pack("!H", 0)))
        self.assertEqual(pc.build_ext("D", 'P ""'), pc.frame(b"D", b"P\0"))
        self.assertEqual(pc.build_ext("C", 'P ""'), pc.frame(b"C", b"P\0"))
        self.assertEqual(pc.build_ext("E", '""'), pc.frame(b"E", b"\0" + struct.pack("!i", 0)))


class NoticeDirectiveTest(unittest.TestCase):
    """`QN`（Issue #4413）は NOTICE も記録する。`Q` は従来どおり記録しない。"""

    NOTICE = _msg(
        b"N",
        b"SNOTICE\0VNOTICE\0C00000\0Mdrop cascades to materialized view mv\0Dline1\nline2\0\0",
    )
    READY = _msg(b"Z", b"I")

    def test_parse_accepts_qn_and_one_sided_qn(self):
        self.assertEqual(pc.parse_scenario("QN DROP TABLE t\n", "pg"), [("QN", "DROP TABLE t", False)])
        text = "@pg\nQN SELECT 1\n"
        self.assertEqual(pc.parse_scenario(text, "pg"), [("QN", "SELECT 1", True)])
        self.assertEqual(pc.parse_scenario(text, "fandhe"), [])
        with self.assertRaises(pc.ScenarioError):
            pc.parse_scenario("QN\n", "pg")

    def test_qn_records_notice_and_q_does_not(self):
        data = self.NOTICE + self.READY
        self.assertEqual(
            _conn_with(data).collect_until_ready(False, True),
            ["NOTICE NOTICE 00000 drop cascades to materialized view mv DETAIL line1\\nline2", "RFQ I"],
        )
        self.assertEqual(_conn_with(data).collect_until_ready(False), ["RFQ I"])

    def test_qn_still_rejects_a_malformed_notice(self):
        with self.assertRaises(pc.ProtocolError):
            _conn_with(_msg(b"N", b"SNOTICE\0") + self.READY).collect_until_ready(False, True)

    def test_run_passes_notices_flag_only_for_qn(self):
        for line, want in (("QN SELECT 1", True), ("Q SELECT 1", False)):
            conn = _ScriptedConn()
            pc.run(conn, pc.parse_scenario(line + "\n", "pg"), io.StringIO(), io.StringIO())
            self.assertEqual(conn.notices, want)


if __name__ == "__main__":
    unittest.main()
