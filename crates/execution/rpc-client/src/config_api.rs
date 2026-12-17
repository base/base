macro_rules! define_config_api {
    ($attr:meta) => {
        #[$attr]
        /// RPC endpoint support for Base's `eth_config` response.
        ///
        /// Base does not currently support native blob transactions, so its `blobSchedule` should be
        /// reported as zeroed rather than inheriting synthetic Cancun/Prague/Osaka defaults from the
        /// upstream Ethereum handler.
        pub trait BaseEthConfigApi {
            /// Returns an object with data about recent and upcoming fork configurations.
            #[method(name = "config")]
            fn config(&self) -> RpcResult<EthConfig>;
        }
    };
}
