// Consolidated workspace integration test suite (all non-allocator integration tests in 1 binary).
#![allow(
    dead_code,
    unused_imports,
    unused_macros,
    clippy::all,
    clippy::pedantic
)]

#[path = "../../php-bcmath/tests"]
mod php_bcmath_tests {
    mod oracle;
    mod phpt;
}

#[path = "../../php-bz2/tests"]
mod php_bz2_tests {
    mod phpt_files;
}

#[path = "../../php-calendar/tests"]
mod php_calendar_tests {
    mod oracle;
}

#[path = "."]
mod php_cli_tests {
    mod accessor_method_calls;
    mod argument_messages;
    mod array_copies;
    mod array_ends;
    mod array_growth_memory_limit;
    mod array_literals;
    mod array_object_storage;
    mod array_pad_memory_limit;
    mod array_result_sharing;
    mod array_source_unchanged;
    mod array_to_list_references;
    mod array_unpack;
    mod assign_from_reference;
    mod assign_op_failed_value;
    mod attribute_argument_text;
    mod autoload_direct_calls;
    mod built_keys;
    mod builtin_argument_ways;
    mod builtin_constant_defaults;
    mod builtin_edges;
    mod builtin_function_short_ways;
    mod builtin_method_short_ways;
    mod builtin_named_skips;
    mod builtin_new;
    mod cached_constant_expressions;
    mod call_plans;
    mod call_shapes;
    mod callables_and_names;
    mod callback_names;
    mod calling_protocol;
    mod calls_in_progress;
    mod candidate_26_array_core;
    mod candidate_27_xml_fast_paths;
    mod candidates_16_to_25_fast_paths;
    mod candidates_3_to_7_fast_paths;
    mod casts_and_static_calls;
    mod catch_alias;
    mod catch_class_alias;
    mod cgi_requests;
    mod cgi_script_dir_and_preload;
    mod cgi_startup_errors;
    mod class_const_folding;
    mod class_defaults_between_requests;
    mod class_files;
    mod class_literal_defaults;
    mod class_operand;
    mod cli_options;
    mod closure_binds;
    mod closure_call_kept;
    mod closure_constructor;
    mod closure_frameless_branch;
    mod closure_invoke_reflected;
    mod closure_lives;
    mod closure_static_variables;
    mod collator_composite_locale;
    mod concat_chains;
    mod concat_empty_literal;
    mod concat_operands;
    mod concat_peak_memory;
    mod constant_expression_evaluation;
    mod constant_strings;
    mod curl_lazy_load;
    mod curl_stream_options;
    mod curl_verbose_log;
    mod date_interval_props;
    mod debug_zval_dump_prop_refs;
    mod debug_zval_dump_references;
    mod declared_values;
    mod dimension_exceptions;
    mod dom_kept_items;
    mod dom_node_arguments_memory;
    mod dom_read_only_nodes;
    mod dom_register_node_class;
    mod dump_property_names;
    mod element_writes_keep_chains;
    mod empty_array_results;
    mod empty_cdata_section;
    mod enum_from_strictness;
    mod exception_file_string;
    mod exception_leftovers;
    mod extra_args;
    mod extract_skip;
    mod failed_filter_reads;
    mod fast_value_builtins;
    mod fastcgi;
    mod fiber_callable_cycles;
    mod fiber_generators;
    mod fiber_in_generator_destructor;
    mod file_contents_memory;
    mod file_static_variables;
    mod filter_default_jit_globals;
    mod first_call_lookups;
    mod first_output_memory;
    mod foreach_by_ref;
    mod foreach_in_a_generator_body;
    mod foreach_object_props;
    mod foreach_steps;
    mod foreach_temporaries;
    mod foreach_user_iterator;
    mod fork_threads;
    mod fpm_e2e;
    mod fpm_worker_requests;
    mod frameless_call_context;
    mod frameless_calls;
    mod frameless_strtr;
    mod frames_left;
    mod fuzz_findings;
    mod gc_array_owners;
    mod gc_array_in_reference;
    mod gc_handle_order;
    mod gc_last_handles;
    mod gc_roots;
    mod gc_run_memory;
    mod gc_unused_results;
    mod generator_return_destructor;
    mod generator_walks;
    mod globals_key_asked;
    mod globals_key_exists;
    mod held_elements;
    mod icall_arguments;
    mod implode_gc_roots;
    mod in_place_and_generator_fast_paths;
    mod include_again;
    mod include_context;
    mod include_in_error_handler;
    mod include_in_function;
    mod include_replaced_file_wrapper;
    mod include_reuse_memory;
    mod include_scope_cache;
    mod incomplete_objects;
    mod inherited_method_sites;
    mod ini_options;
    mod internal_callbacks;
    mod intl_error_reset_before_args;
    mod intl_timezone_param_type;
    mod intl_transliterator_ids;
    mod isset_by_name;
    mod isset_globals_free_shared;
    mod isset_values;
    mod iterator_forwarding;
    mod json_memory_limit;
    mod kept_caches;
    mod kept_links;
    mod large_blocks;
    mod lazy_operations;
    mod leaf_builtins;
    mod list_offsets;
    mod long_class_name_memory;
    mod made_objects;
    mod magic_lets_go;
    mod ordinary_statements;
    mod memory_size_classes;
    mod multibyte;
    mod named_arguments_callbacks;
    mod native_method_calls;
    mod native_prop_handlers;
    mod native_subclass_props;
    mod new_dynamic;
    mod new_fetched_class;
    mod new_missing_class;
    mod ns_calls;
    mod object_numbers_after_destructors;
    mod objects_freed;
    mod observer_between_requests;
    mod observer_memory_usage;
    mod oom_builtin_trace;
    mod oom_location;
    mod op_pairs;
    mod opcache_echo_merge;
    mod opcache_multiprocess;
    mod opcache_revalidate;
    mod opcache_right_script;
    mod own_callables_and_traces;
    mod pack_conversions;
    mod partial_application;
    mod partial_const_args;
    mod pfa_const_args_opt;
    mod preg_in_place;
    mod preload_as_another_user;
    mod property_places;
    mod property_reads;
    mod property_unset;
    mod property_writes;
    mod preload_declared_classes;
    mod preload_user;
    mod prop_redeclare_order;
    mod prop_refs;
    mod properties_bound;
    mod property_order;
    mod property_table_sharing;
    mod quick_includes;
    mod quick_iterators;
    mod realpath_cache_memory;
    mod reference_append_memory;
    mod reference_element_assign;
    mod reflection_handles;
    mod reflection_objects;
    mod reflection_state;
    mod reflection_types;
    mod release;
    mod release_roots;
    mod request_end_order;
    mod request_objects_end;
    mod row_objects;
    mod rtd_key_order;
    mod self_holding_array;
    mod serialize_shapes;
    mod server_client_abort;
    mod session_handler_errors;
    mod session_regenerate_throw;
    mod session_shutdown_errors;
    mod session_shutdown_bailout;
    mod short_circuit_conditions;
    mod short_merges;
    mod single_builtins;
    mod single_file_app;
    mod sites_between_requests;
    mod sites_kept_between_requests;
    mod slow_paths;
    mod socket_peek;
    mod spl_class_names;
    mod spl_constant_defaults;
    mod spl_iterator_steps;
    mod spl_many_files;
    mod spl_method_calls;
    mod static_builtin_sites;
    mod static_defaults;
    mod static_method_through_object;
    mod static_prop_sites;
    mod static_properties;
    mod static_property_writes;
    mod static_props;
    mod static_typed_writes;
    mod statics_between_requests;
    mod std_stream_descriptors;
    mod stream_read_all_stats;
    mod streams_left_open;
    mod string_blocks;
    mod string_result_sharing;
    mod superglobals;
    mod svg_probe_libxml_errors;
    mod temporary_release;
    mod temporary_releases;
    mod time_limit_cpu_time;
    mod tiny_block_charge;
    mod trace_strings;
    mod trace_text;
    mod trait_property_types;
    mod trivial_methods;
    mod type_comparisons;
    mod typed_internal_constants;
    mod typed_param_plain_calls;
    mod typed_property_strictness;
    mod uconverter_callbacks;
    mod uncloneable_subclasses;
    mod undefined_written;
    mod uninitialized;
    mod uninit_props;
    mod unserialize_references;
    mod unset_variable_variable;
    mod user_stream_stat_warning;
    mod xmlreader_empty_element;
    mod xsd_derived_types;
    mod xsd_substitution_groups;
    mod xsl_copies;
    mod xsl_exslt;
    mod zend_mm_custom_handlers_startup;
    mod zip_lazy_load;
    mod zts_threads;
}

#[path = "../../php-cli-server/tests"]
mod php_cli_server_tests {
    mod request_parse_body;
    mod server;
}

#[path = "../../php-date/tests"]
mod php_date_tests {
    #[macro_use]
    pub(crate) mod common;
    mod dst_suite;
    mod oracle;
    mod phpt_cases;
}

#[path = "../../php-dom/tests"]
mod php_dom_tests {
    #[macro_use]
    pub(crate) mod minphp;
    mod html5_api;
    mod phpt_suite;
    mod shared_tree;
}

#[path = "../../php-exif/tests"]
mod php_exif_tests {
    mod api;
    mod fuzz;
    mod oracle;
    mod phpt_replay;
}

#[path = "../../php-ext-bcmath/tests"]
mod php_ext_bcmath_tests {
    mod script;
}

#[path = "../../php-ext-calendar/tests"]
mod php_ext_calendar_tests {
    mod script;
}

#[path = "../../php-ext-curl/tests"]
mod php_ext_curl_tests {
    mod script;
}

#[path = "../../php-ext-date/tests"]
mod php_ext_date_tests {
    mod script;
}

#[path = "../../php-ext-dom/tests"]
mod php_ext_dom_tests {
    mod dtd_validity;
    mod external_entity;
    mod script;
}

#[path = "../../php-ext-exif/tests"]
mod php_ext_exif_tests {
    mod script;
}

#[path = "../../php-ext-filter/tests"]
mod php_ext_filter_tests {
    mod script;
}

#[path = "../../php-ext-ftp/tests"]
mod php_ext_ftp_tests {
    mod script;
}

#[path = "../../php-ext-gd/tests"]
mod php_ext_gd_tests {
    mod script;
}

#[path = "../../php-ext-gettext/tests"]
mod php_ext_gettext_tests {
    mod script;
}

#[path = "../../php-ext-gmp/tests"]
mod php_ext_gmp_tests {
    mod script;
}

#[path = "../../php-ext-hash/tests"]
mod php_ext_hash_tests {
    mod script;
}

#[path = "../../php-ext-json/tests"]
mod php_ext_json_tests {
    mod memory_limit;
    mod script;
}

#[path = "../../php-ext-openssl/tests"]
mod php_ext_openssl_tests {
    mod script;
    mod tls;
}

#[path = "../../php-ext-pcntl/tests"]
mod php_ext_pcntl_tests {
    mod script;
}

#[path = "../../php-ext-pcre/tests"]
mod php_ext_pcre_tests {
    mod script;
}

#[path = "../../php-ext-phar/tests"]
mod php_ext_phar_tests {
    mod script;
}

#[path = "../../php-ext-random/tests"]
mod php_ext_random_tests {
    mod script;
}

#[path = "../../php-ext-session/tests"]
mod php_ext_session_tests {
    mod script;
}

#[path = "../../php-ext-simplexml/tests"]
mod php_ext_simplexml_tests {
    mod script;
}

#[path = "../../php-ext-soap/tests"]
mod php_ext_soap_tests {
    mod script;
}

#[path = "../../php-ext-sockets/tests"]
mod php_ext_sockets_tests {
    mod script;
}

#[path = "../../php-ext-spl/tests"]
mod php_ext_spl_tests {
    mod callbacks;
    mod dual_iterator_methods;
    mod lifetime;
    mod memory_limit;
    mod script;
    mod user_wrapper_dirs;
}

#[path = "../../php-ext-stdarr/tests"]
mod php_ext_stdarr_tests {
    mod script;
}

#[path = "../../php-ext-stdmisc/tests"]
mod php_ext_stdmisc_tests {
    mod configuration;
    mod error_include_args;
    mod script;
}

#[path = "../../php-ext-stdstr/tests"]
mod php_ext_stdstr_tests {
    mod script;
}

#[path = "../../php-ext-streams/tests"]
mod php_ext_streams_tests {
    mod async_connect;
    mod context_memory;
    mod crypto_hook_warnings;
    mod default_context_sharing;
    mod enclosed_stream;
    mod get_resources;
    mod include_origin;
    mod mkdir_recursive;
    mod notification_callable;
    mod popen_directory;
    mod socket_recvfrom;
    mod socket_write_timeout;
    mod stdio_teardown;
    mod uploads;
    mod userfilter_shutdown;
    mod xport_handler_throw;
}

#[path = "../../php-ext-sysv/tests"]
mod php_ext_sysv_tests {
    mod script;
}

#[path = "../../php-ext-xmlreader/tests"]
mod php_ext_xmlreader_tests {
    mod script;
}

#[path = "../../php-ext-xsl/tests"]
mod php_ext_xsl_tests {
    mod script;
}

#[path = "../../php-ext-zendtest/tests"]
mod php_ext_zendtest_tests {
    mod open_basedir;
    mod script;
    mod serialization;
}

#[path = "../../php-ext-zip/tests"]
mod php_ext_zip_tests {
    mod script;
}

#[path = "../../php-ext-zlib/tests"]
mod php_ext_zlib_tests {
    mod script;
}

#[path = "../../php-fileinfo/tests"]
mod php_fileinfo_tests {
    mod oracle;
    mod phpt_ports;
}

#[cfg(feature = "ext-fileinfo")]
#[path = "../../php-ext-fileinfo/tests"]
mod php_ext_fileinfo_tests {
    mod script;
}

#[path = "../../php-gd/tests"]
mod php_gd_tests {
    mod roundtrip;
}

#[path = "../../php-gmp/tests"]
mod php_gmp_tests {
    #[macro_use]
    pub(crate) mod harness;
    mod oracle;
    mod phpt_class;
    mod phpt_functions;
}

#[path = "../../php-hash/tests"]
mod php_hash_tests {
    #[macro_use]
    pub(crate) mod vectors;
    mod oracle;
}

#[path = "../../php-iconv/tests"]
mod php_iconv_tests {
    mod oracle;
}

#[path = "../../php-intl/tests"]
mod php_intl_tests {
    #[macro_use]
    pub(crate) mod common;
    mod breakiterator_oracle;
    mod calendar_oracle;
    mod collator_oracle;
    mod dateformat_oracle;
    mod grapheme_oracle;
    mod idn_normalizer_oracle;
    mod intlchar_oracle;
    mod locale_oracle;
    mod msgformat_oracle;
    mod numfmt_oracle;
    mod oracle_regen;
    mod phpt_collator;
    mod phpt_converter;
    mod phpt_dateformat;
    mod phpt_grapheme;
    mod phpt_listformatter;
    mod phpt_locale;
    mod phpt_msgformat;
    mod phpt_numberformatter;
    mod phpt_rangeformatter;
    mod phpt_reldateformatter;
    mod phpt_resourcebundle;
    mod phpt_spoofchecker;
    mod spoofchecker_oracle;
    mod timezone_oracle;
    mod transliterator_oracle;
}

#[path = "../../php-lexer/tests"]
mod php_lexer_tests {
    #[macro_use]
    pub(crate) mod common;
    mod corpus;
    mod encoding;
    mod errors;
    mod fuzz;
    mod oracle;
}

#[path = "../../php-libxml/tests"]
mod php_libxml_tests {
    #[macro_use]
    pub(crate) mod common;
    mod libxml_phpt;
    mod shared;
    mod tree;
    mod xml_phpt;
    mod xmlwriter_phpt;
}

#[path = "../../php-mbstring/tests"]
mod php_mbstring_tests {
    #[macro_use]
    pub(crate) mod common;
    mod phpt_master;
    mod phpt_replay;
    mod strings_oracle;
    mod unicode_codecs;
}

#[path = "../../php-memlimit/tests"]
mod php_memlimit_tests {
    mod overhead;
}

#[path = "../../php-mysqlnd/tests"]
mod php_mysqlnd_tests {
    #[macro_use]
    pub(crate) mod common;
    mod live_basic;
    mod live_conn;
    mod live_misc;
    mod live_stmt;
    mod live_types;
    mod mock_auth;
}

#[path = "../../php-openssl/tests"]
mod php_openssl_tests {
    #[macro_use]
    pub(crate) mod common;
    mod asym;
    mod csr;
    mod csr_attribs;
    mod error_queue;
    mod pkey;
    mod smime;
    mod spki_pkcs12;
    mod symmetric;
    mod tls;
    mod x509;
}

#[path = "../../php-parser/tests"]
mod php_parser_tests {
    mod ast_footprint;
    mod constructs;
    mod corpus;
    mod errors;
    mod export;
    mod multibyte;
}

#[path = "../../php-pcntl/tests"]
mod php_pcntl_tests {
    mod process_signals;
}

#[path = "../../php-pcre/tests"]
mod php_pcre_tests {
    mod oracle;
}

#[path = "../../php-pdo/tests"]
mod php_pdo_tests {
    #[macro_use]
    pub(crate) mod common;
    mod bug_phpt;
    mod class_phpt;
    mod fetch_phpt;
    mod pdo_phpt;
    mod sqlite_phpt;
    mod stmt_phpt;
    mod unit;
}

#[path = "../../php-phar/tests"]
mod php_phar_tests {
    mod features;
    mod oracle;
    mod scenarios;
}

#[path = "../../php-random/tests"]
mod php_random_tests {
    mod engines;
    mod oracle;
}

#[path = "../../php-runtime/tests"]
mod php_runtime_tests {
    mod add_new_str;
    mod casts_table;
    mod comparison;
    mod dump;
    mod nan_coercion;
    mod ops_table;
    mod serialize_objects;
    mod sort_php;
    mod unserialize_php;
}

#[path = "../../php-session/tests"]
mod php_session_tests {
    #[macro_use]
    pub(crate) mod common;
    mod files_handler;
    mod lifecycle;
    mod serializer_oracle;
    mod user_handlers;
}

#[path = "../../php-simplexml/tests"]
mod php_simplexml_tests {
    #[macro_use]
    pub(crate) mod common;
    mod basic;
    mod bugs;
    mod fuzz;
    mod gh;
    mod misc;
    mod profile;
    mod sxe;
}

#[path = "../../php-soap/tests"]
mod php_soap_tests {
    #[macro_use]
    pub(crate) mod common;
    mod fuzz;
    mod http;
    mod phpt;
    mod schema;
    mod soap12;
    mod soapvar;
}

#[path = "../../php-sodium/tests"]
mod php_sodium_tests {
    mod oracle;
    mod phpt_ports;
}

#[path = "../../php-spl/tests"]
mod php_spl_tests {
    #[macro_use]
    pub(crate) mod harness;
    mod oracle;
    mod phpt;
}

#[path = "../../php-sqlite/tests"]
mod php_sqlite_tests {
    #[macro_use]
    pub(crate) mod common;
    mod applications;
    mod compat;
    mod fork;
    mod journal_mode;
    mod multiprocess;
    mod open_basedir;
    mod pdo;
    mod pdo_parser;
    mod regressions;
    mod sqlite3;

    // What still differs from C's SQLite, ignored until it is closed.
    mod gaps;
}

#[path = "../../php-stdarr/tests"]
mod php_stdarr_tests {
    mod locale;
    mod oracle;
}

#[path = "../../php-stdmisc/tests"]
mod php_stdmisc_tests {
    #[macro_use]
    pub(crate) mod common;
    mod crypt;
    mod getopt;
    mod highlight;
    mod locale;
    mod mail;
    mod net;
    mod phpt_ports;
    mod process;
    mod query;
    mod regenerate;
    mod system;
}

#[path = "../../php-stdstr/tests"]
mod php_stdstr_tests {
    #[macro_use]
    pub(crate) mod common;
    mod oracle_analysis;
    mod oracle_compare;
    mod oracle_csv;
    mod oracle_encoding;
    mod oracle_html;
    mod oracle_math;
    mod oracle_pack;
    mod oracle_scanf;
    mod oracle_search;
    mod oracle_slashes;
    mod oracle_smoke;
    mod oracle_strip_tags;
    mod oracle_transform;
    mod oracle_url;
    mod oracle_versioning;
}

#[path = "../../php-streams/tests"]
mod php_streams_tests {
    mod filters_oracle;
    mod fread_memory_limit;
    mod readops_oracle;
    mod writeops_oracle;
}

#[path = "../../php-uri/tests"]
mod php_uri_tests {
    #[macro_use]
    pub(crate) mod phpt;
    mod error_context_memory;
    mod phpt_suite;
    mod robustness;
}

#[path = "../../php-vm/tests"]
mod php_vm_tests {
    #[macro_use]
    pub(crate) mod common;
    mod accessor_calls;
    mod array_step_paths;
    mod array_union;
    mod assert_bail;
    mod assign_ref_order;
    mod attribute_lines;
    mod attribute_semantics;
    mod auto_globals;
    mod builtin_by_ref_args;
    mod builtin_call_buffers;
    mod builtin_frame_args;
    mod builtin_method_calls;
    mod call_return_paths;
    mod call_user_func_ops;
    mod callable_resolution;
    mod class_const_fetch;
    mod class_const_static_reads;
    mod class_tables;
    mod class_vars;
    mod coalesce_targets;
    mod compile_time_binding;
    mod compiler_notices;
    mod corpus;
    mod ct_constants;
    mod cv_access;
    mod cv_walk;
    mod declared_lists;
    mod deep_recursion;
    mod defined_cache;
    mod destructor_unwinding;
    mod direct_extra;
    mod dynamic_prop_names;
    mod element_refs;
    mod empty_magic_guard;
    mod error_diagnostics;
    mod error_include_args;
    mod fast_path_fallbacks;
    mod fiber_traces;
    mod frame_reuse;
    mod frameless_calls;
    mod gc_owner_children;
    mod gc_release_roots;
    mod generator_frames;
    mod generator_release;
    mod identical_last_handles;
    mod include_globals;
    mod include_paths;
    mod inheritance_semantics;
    mod ini_integer_settings;
    mod interface_link_order;
    mod interface_method_inheritance;
    mod interface_method_override;
    mod interrupt_after_throw;
    mod intval_base;
    mod iteration_semantics;
    mod iterator_methods;
    mod jit_float_arith;
    mod jit_handler_rows;
    mod jit_loops;
    mod jit_rows;
    mod kept_units;
    mod lazy_object_iteration;
    mod lazy_object_properties;
    mod linked_class_reuse;
    mod list_assign_lines;
    mod magic_guards;
    mod method_names;
    mod module_versions;
    mod multiline_member_lines;
    mod multiline_place_lines;
    mod multiline_write_lines;
    mod name_collisions;
    mod namespaced_constants;
    mod nan_array_key;
    mod nan_coercion;
    mod native_callbacks;
    mod native_dim_write_after_throw;
    mod native_floatbool;
    mod native_method_calls;
    mod native_nx_rows;
    mod native_spaceship;
    mod nested_access_paths;
    mod nested_returns;
    mod object_as_array_errors;
    mod object_creation;
    mod object_footprint;
    mod object_identity;
    mod observer;
    mod opcache_jit_regressions;
    mod optimizer_parity;
    mod output_lifecycle;
    mod parser_regressions;
    mod pending_builtin_calls;
    mod pfa_lifecycle;
    mod pipe_partial_application;
    mod place_tmp_keys;
    mod prefix_op_lines;
    mod preload_persistence;
    mod prop_hit_paths;
    mod prop_plain_hits;
    mod prop_reference_slots;
    mod property_of_released_object;
    mod property_release;
    mod property_semantics;
    mod ref_and_named_vars;
    mod reference_op_paths;
    mod reflection_semantics;
    mod repeated_errors;
    mod request_startup;
    mod request_state_reset;
    mod return_types;
    mod script_as_include;
    mod script_cache_zend_ops;
    mod send_place_args;
    mod serialize_output;
    mod special_constants;
    mod special_func_lines;
    mod special_ops;
    mod static_visibility;
    mod string_concat_paths;
    mod string_offset_writes;
    mod string_semantics;
    mod switch_tables;
    mod tape_long_tail;
    mod tape_read_paths;
    mod tape_value_rows;
    mod tentative_return_named_interfaces;
    mod type_decl_size;
    mod typed_calls;
    mod typed_prop_failed_assign_op;
    mod typed_ref_builtin_writes;
    mod ucalls;
    mod unit_lifetime;
    mod unpack_iterator_handles;
    mod unused_return_release;
    mod var_names;
    mod variable_access;
    mod variadic_params;
    mod variadic_ref_entry;
    mod variadics;
    mod write_context_temporaries;
    mod zend_misc2_regressions;
    mod zend_misc_regressions;
    mod zend_ops_coverage;
}

#[path = "../../php-xmlreader/tests"]
mod php_xmlreader_tests {
    mod fuzz;
    mod phpt;
}

#[path = "../../php-xsl/tests"]
mod php_xsl_tests {
    #[macro_use]
    pub(crate) mod common;
    mod behaviour;
    mod fuzz;
    mod phpt_basic;
    mod phpt_callbacks;
    mod phpt_misc;
}

#[path = "../../php-zip/tests"]
mod php_zip_tests {
    #[macro_use]
    pub(crate) mod harness;
    mod api;
    mod oracle;
}

#[path = "../../php-zlib/tests"]
mod php_zlib_tests {
    mod oracle;
}
