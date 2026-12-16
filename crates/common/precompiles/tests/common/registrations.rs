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
    (token, $suite:expr) => {
        $crate::golden_tests!($suite;
            golden_transfer_privileged,
            golden_transfer_unprivileged_allowed,
            golden_transfer_unprivileged_blocked_sender_reverts,
            golden_transfer_reverts_zero_receiver,
            golden_transfer_reverts_insufficient_balance,
            golden_transfer_reverts_when_paused,
        );
    };
}
