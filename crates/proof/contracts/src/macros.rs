//! Macros for shared contract client boilerplate.

macro_rules! contract_call {
    ($contract:expr => $getter:ident) => {
        contract_call!($contract.$getter().call(), concat!(stringify!($getter), " failed"))
    };
    ($call:expr, $context:expr) => {
        $call.await.map_err(|error| $crate::ContractError::call($context, error))
    };
}
