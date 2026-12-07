//! 結合テストの束ね先 `wire_proto`。各ファイルを `mod` として束ね、テストバイナリ数を減らす
//! （方針・個別実行方法は README「wire-server の結合テストの束ね方と個別実行」）。

#[path = "../common/mod.rs"]
mod common;
#[path = "../http_common/mod.rs"]
mod http_common;
// `http_common` が `temp_db` を取り込んでいるため、二重取り込み（`clippy::duplicate_mod`）を避けて再公開名で参照する。
use http_common::temp_db;
#[path = "../../../engine/src/test_util/legacy_table.rs"]
mod legacy_table;

mod explain_ddl_wire;
mod rls11_read_your_writes;
mod sql31_trailing_semicolon;
mod sql3550_txn_explain_copy;
mod sql3610_txn_serial_identity;
mod sql3717_txn_describe_rejected_forms;
mod sql3737_txn_update_delete_triggers;
mod sql3738_txn_truncate_triggers;
mod sql3740_txn_drop_constraint;
mod sql3745_txn_param_type_change;
mod sql3748_txn_schema_added;
mod sql3749_txn_schema_create;
mod sql3750_txn_create_view_precheck;
mod sql3770_txn_dropped_insert_triggers;
mod sql3773_txn_dropped_copy_from;
mod sql3774_txn_dropped_copy_to;
mod sql3775_txn_explain_verbose;
mod sql3776_txn_explain_cte;
mod sql3777_txn_explain_joined_dml;
mod sql3778_txn_explain_merge;
mod sql3780_txn_drop_owned_sequence;
mod sql3781_txn_drop_type;
mod sql3782_txn_after_rename;
mod sql38_set_transaction;
mod sql3982_txn_dropped_insert_select_triggers;
mod sql4020_txn_schema_view;
mod sql4021_txn_schema_sequence;
mod sql4022_txn_schema_alter_sequence;
mod sql4023_txn_schema_drop_type;
mod sql4025_txn_schema_rename_drop_constraint;
mod sql4029_txn_schema_ddl_entries;
mod sql4032_txn_schema_populated;
mod sql4035_txn_schema_added_joined;
mod sql4036_txn_schema_added_writes;
mod sql4037_txn_schema_fn;
mod sql4040_txn_schema_usage_extended;
mod sql69_savepoint_syntax;
mod sql69_txn_aliases;
mod sql70_raise_notice;
mod sql80_txn_matview_ddl;
mod sql80_txn_matview_generation_reuse;
mod sql80_txn_object_ddl;
mod sql80_txn_table_ddl;
mod wire11_bind_execute_sync;
mod wire11_message_limits;
mod wire11_parse_describe;
mod wire11_portal_txn_lifetime;
mod wire12_param_binding;
mod wire13_char_typmod;
mod wire13_type_oid;
mod wire14_binary_format;
mod wire14_binary_params;
mod wire14_binary_typed_columns;
mod wire15_cursor;
mod wire15_cursor_portal_binding;
mod wire16_implicit_transaction;
mod wire16_implicit_txn_ctas;
mod wire16_multi_statement;
mod wire1798_limit_omitted_streaming;
mod wire17_copy;
mod wire17_copy_limits;
mod wire19_ready_for_query_status;
mod wire20_copy_atomicity;
mod wire20_copy_multi_statement;
mod wire21_copy_execute;
mod wire21_copy_parse_bind;
mod wire21_copy_sync_recovery;
mod wire22_copy_to_table;
mod wire23_copy_binary_from;
mod wire23_copy_binary_to;
mod wire24_declared_param_oids;
mod wire26_numeric_pg17_vectors;
mod wire_copy_to_aggregate;
mod wire_policy_copy;
mod wire_policy_nonleak;
mod wire_require_operation_id_matrix;
