//! Lints that depend only on the code of a function, and so mean the same in
//! a patch as in the whole crate.
pub const CHECKED: &[&str] = &[
    "arithmetic_overflow", "bare_trait_objects", "deprecated", "dropping_copy_types", "dropping_references",
    "ellipsis_inclusive_range_patterns", "for_loops_over_fallibles", "forgetting_copy_types", "forgetting_references",
    "invalid_value", "irrefutable_let_patterns", "let_underscore_lock", "map_unit_fn", "non_shorthand_field_patterns",
    "non_snake_case", "noop_method_call", "overflowing_literals", "path_statements", "redundant_semicolons",
    "static_mut_refs", "suspicious_double_ref_op", "trivial_casts", "trivial_numeric_casts", "unconditional_panic",
    "unconditional_recursion", "unreachable_code", "unreachable_patterns", "unsafe_code", "unsafe_op_in_unsafe_fn",
    "unused_allocation", "unused_assignments", "unused_braces", "unused_comparisons", "unused_doc_comments",
    "unused_labels", "unused_must_use", "unused_mut", "unused_parens", "unused_results", "unused_unsafe",
    "unused_variables", "while_true",
];
