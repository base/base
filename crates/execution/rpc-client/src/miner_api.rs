macro_rules! define_miner_api {
    ($attr:meta) => {
        #[$attr]
        /// Base API extension for controlling the miner.
        pub trait MinerApiExt {
            /// Sets the maximum data availability size of any transaction allowed in a block, and the
            /// total maximum L1
            /// data size of the block. 0 means no maximum.
            #[method(name = "setMaxDASize")]
            async fn set_max_da_size(&self, max_tx_size: U64, max_block_size: U64) -> RpcResult<bool>;

            /// Returns the current maximum data availability size limits as (`max_tx_size`,
            /// `max_block_size`). Returns 0 for either value when no limit is set.
            #[method(name = "getMaxDASize")]
            async fn get_max_da_size(&self) -> RpcResult<(U64, U64)>;

            /// Sets the gas limit for future blocks produced by the miner.
            #[method(name = "setGasLimit")]
            async fn set_gas_limit(&self, gas_limit: U64) -> RpcResult<bool>;
        }
    };
}
