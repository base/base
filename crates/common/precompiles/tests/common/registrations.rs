//! Register the same named tests in every binary that exercises a given feature.
//! Only the shims expand at the call site. The bodies are ordinary typed suite methods.

/// Bind a case group or a list of methods with optional variant-specific pins to a suite.
#[macro_export]
macro_rules! golden_tests {
    ($suite:expr; $($case:ident $(($pin:expr))?),+ $(,)?) => {
        $(
            #[test]
            fn $case() {
                $suite.$case($($pin)?);
            }
        )+
    };
    (policy, $suite:expr) => {
        $crate::golden_tests!($suite;
            dispatch_reverts_before_beryl,
            golden_is_authorized_empty_policies,
            golden_reads_for_nonexistent_and_builtins,
            golden_create_blocklist,
            golden_create_allowlist,
            golden_create_reverts_zero_admin,
            golden_create_with_accounts,
            golden_create_with_accounts_reverts_batch_too_large,
            golden_create_with_accounts_blocklist,
        );
    };
}
