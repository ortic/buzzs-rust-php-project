// buzzs-rust-php-project - Copyright (c) 2025-2026 David Buzz <davidbuzz@gmail.com>
// Licensed under the BSD-3-Clause, the license PHP master uses; see LICENSE.
//! Where `ext/pdo_sqlite` and `ext/sqlite3` still differ from C's: one script for
//! each gap, `gaps/NAME.php` prints `gaps/NAME.out`, which php8.5 wrote with
//! `SQLite` 3.46. A test that is ignored fails; the change that closes a gap
//! takes its `ignore` away. The gaps that are left:
//! `cargo test -p php-cli --test suite -- --ignored php_sqlite_tests::gaps`

use std::path::Path;

fn check(name: &str) {
    let scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../php-sqlite/tests/gaps");
    let dir = std::env::temp_dir().join(format!("php_sqlite_gap_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_php"))
        .args(["-n", "-d", "memory_limit=1G"])
        .arg(scripts.join(format!("{name}.php")))
        .arg(&dir)
        .output()
        .expect("spawn php");
    let _ = std::fs::remove_dir_all(&dir);
    let want = std::fs::read(scripts.join(format!("{name}.out"))).expect("read expected output");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&want),
        "{name}"
    );
}

macro_rules! gaps {
    ($($(#[$attr:meta])* $name:ident,)*) => {
        $(
            #[test]
            $(#[$attr])*
            fn $name() {
                check(stringify!($name));
            }
        )*
    };
}

gaps! {
    // Rows changed, lost or read wrongly, and what the application relies on for safety.
    cast_to_function,
    cast_typeof,
    cast_keeps_bytes,
    function_results_keep_bytes,
    bytes_are_text,
    text_written_by_sqlite,
    raw_text_neighbours,
    // Before the engine wrote the bytes of a text itself (master 9d009edaf) these
    // failed, all but raw_text_long. Written by us, in pages of 4,096 bytes: from
    // 250 bytes that are no characters on in an index, and from 1,015 on in a table,
    // the file had four bytes for each one, in both journal modes, after UPDATE,
    // DELETE and VACUUM. Written by SQLite: pages it had filled, and texts in
    // overflow pages, were "Corrupt database: TEXT value contains invalid UTF-8", or
    // their rows missing from an index. By us alone: the order of such texts beside
    // characters of three and four bytes, and substr(), instr(), replace(), trim(),
    // length(), unicode(), ||, LIKE and GLOB of them.
    raw_text_borders,
    raw_text_functions,
    raw_text_own_functions,
    raw_text_long,
    raw_text_full_pages,
    raw_text_index,
    raw_text_writes,
    recursive_triggers,
    instead_of,
    instead_of_authorizer,
    instead_of_returning,
    instead_of_schema,
    errors_in_index_expressions,
    replace_fires_delete_triggers,
    recursive_triggers_set,
    made_without_rowid,
    tables_changed_by_another,
    vacuum_into_without_rowid,
    vacuum_copies_the_trees,
    rowids_after_vacuum,
    insert_select_star,
    not_indexed_without_rowid,
    case_sensitive_like,
    like_patterns,
    functions_under_a_statement,
    empty_at_open,
    functions_replace_builtins,
    removed_file,
    killed_process,
    damaged_pages,
    missing_page_in_transaction,
    damaged_copies,
    index_without_row,
    attach_read_only,
    open_after_read_only,
    auto_vacuum_kept,
    persistent_beside_another,
    query_beside_failure,
    query_half_read,
    exit_in_callback,
    authorizer_ignore,
    authorizer_calls,
    authorizer_functions,
    authorizer_schema,

    // Several connections and processes.
    transactions_lock,
    data_version,
    query_beside_query,
    query_beside_large_writes,
    query_without_tables,
    journal_files,
    read_only_directory,
    process_reads_open_file,
    process_locked_out,
    process_waits,
    process_changes_schema,
    changed_before_run,
    process_in_wal_mode,

    // SQL.
    // Before the engine merged equal keys in their order (master 9d009edaf) a sort of
    // more rows than the cache holds gave them in another one.
    order_on_disk,
    update_delete_limit,
    without_rowid_unique,
    without_rowid_foreign_keys,
    without_rowid_types,
    without_rowid_with_unique,
    without_rowid_delete,
    without_rowid_update,
    without_rowid_replace,
    without_rowid_transactions,
    without_rowid_from_and_limit,
    key_collations,
    full_text_search_3_4,
    fts_of_sqlite,
    module_in_capitals,
    rtree,
    rtree_statements,
    rtree_nodes,
    rtree_file_of_sqlite,
    rtree_conflicts,
    rtree_transactions,
    rtree_beside_queries,
    rtree_triggers,
    rtree_databases,
    rtree_functions,
    rtree_rename,
    rtree_schema,
    rtree_texts,
    rtree_beside_others,
    virtual_tables_in_savepoints,
    virtual_tables_wait,
    rtree_rename_in_triggers,
    #[ignore = "OR FAIL and OR ROLLBACK are OR ABORT for an R*Tree table"]
    rtree_or_fail,
    prepared_again,
    prepared_again_beside_process,
    prepared_by_another_connection,
    text_of_another_process,
    dbstat,
    #[ignore = "an index with a COLLATE of its own that names one of the application can't be made"]
    collation_in_schema,
    collation_in_columns,
    collation_in_indexes,
    collation_distinct,
    collation_not_used,
    collation_inside,
    collation_unused,
    collation_alter,
    collation_compound,
    order_of_joins,
    utf16_database,
    long_conditions,
    foreign_key_in_other_order,
    foreign_key_mismatch,
    attach_names,
    attach_same_table_name,
    attach_schema_argument,
    attach_and_others,
    view_checked_late,
    too_much_accepted,
    compile_options,
    rowid_of_subquery,

    // What the schema says about itself.
    autoincrement_file,
    text_after_alter,
    texts_after_rename,
    one_transaction,
    default_values_text,
    index_column_names,
    quotes_in_constraints,
    foreign_key_names,
    view_column_types,
    names_of_columns,
    schema_words,
    writable_schema,

    // Pragmas.
    pragma_answers,
    pragma_answers_engine,
    pragma_settings,
    pragma_settings_engine,
    pragma_effects,
    pragma_effects_engine,
    vacuum_connections,
    vacuum_page_size,
    collation_page_size,

    // The classes of PHP.
    exception_codes,
    backup_databases,
    column_meta,
    not_a_database,
    read_only_statements,

    // Messages.
    messages_schema,
    messages_data,
    messages_syntax,
    messages_files,

    // Closed in part: what works of the scripts above, and more cases.
    authorizer_again,
    authorizer_inside,
    chains_of_conditions,
    pragmas_kept,
    open_and_close,
    places_of_readers,
    pragmas_of_databases,
    texts_of_objects,
    update_delete_limit_more,

    // Found with the test suites of Laravel and Doctrine.
    empty_statements,
    ends_of_statements,
    vacuum_empty,
    unknown_database,
    nothing_to_do,
    pragma_encoding,

    // A file that can't grow.
    io_errors,
    replaced_file,
    connections_take_turns,
    journal_mode_beside_a_select,
    longer_file,
    auto_vacuum_of_a_file,
    attach_files,
    attached_twice,
    temp_triggers_write_to_main,
    synchronous_of_databases,
    files_after_chdir,
    vacuum_into,
    attach_uri,
    data_version_number,
    journal_long,
    transaction_without_tmpdir,
    journal_rollback,
    wal_readers,
    wal_log,
    wal_long_log,
    wal_autocheckpoint,
    wal_checkpoint,
    wal_new_file,
    wal_vacuum,
    wal_statement_outlives_commit,
    temp_beside_writer,
    temp_beside_own_writer,
    open_while_locked,
    rollback_after_refused_commit,
    savepoints,
    savepoint_names,
    savepoints_beside_writers,
    two_connections,
    descriptors,
    begin_beside_others,
    main_left_alone,
    schema_of_another_process,
    schema_version_is_written,
    sorts_beside_writer,
    delete_schema_with_keys,
    first_page,
    links_beside,
    vacuum_into_checked,
    rows_in_every_mode,
    forked,
    forked_parent_dies,
    page_size_of_another,
    deleted_pages,
    not_a_database_settings,
    vacuum_beside_others,
    vacuum_keeps_texts,
    vacuum_of_an_attached_file,
    autoincrement_in_every_database,
    vacuum_attached_ways,
    ends_of_schema_texts,
    reindex_without_rowid,
    writes_reused_statement,
}
