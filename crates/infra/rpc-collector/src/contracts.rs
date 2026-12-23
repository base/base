use alloy_sol_types::sol;

sol! {
    /// L2 gas price oracle predeploy.
    #[sol(rpc)]
    interface IGasPriceOracle {
        /// L1 base fee known to L2.
        function l1BaseFee() external view returns (uint256);
        /// L1 blob base fee known to L2.
        function blobBaseFee() external view returns (uint256);
    }

    /// L2 predeploy holding L1 attributes.
    #[sol(rpc)]
    interface IL1Block {
        /// Active data availability footprint gas scalar.
        function daFootprintGasScalar() external view returns (uint16);
    }

    /// L1 system configuration.
    #[sol(rpc)]
    interface ISystemConfig {
        /// EIP-1559 elasticity.
        function eip1559Elasticity() external view returns (uint32);
    }

    /// L1 side of the standard bridge.
    interface IL1StandardBridge {
        /// ETH deposit started.
        event ETHBridgeInitiated(address indexed from, address indexed to, uint256 amount, bytes extraData);
        /// ERC-20 deposit started.
        event ERC20BridgeInitiated(
            address indexed localToken, address indexed remoteToken, address indexed from,
            address to, uint256 amount, bytes extraData
        );
        /// ETH withdrawal completed.
        event ETHWithdrawalFinalized(address indexed from, address indexed to, uint256 amount, bytes extraData);
        /// ERC-20 withdrawal completed.
        event ERC20WithdrawalFinalized(
            address indexed l1Token, address indexed l2Token, address indexed from,
            address to, uint256 amount, bytes extraData
        );
    }

    /// L2 side of the standard bridge.
    interface IL2StandardBridge {
        /// Withdrawal started.
        event WithdrawalInitiated(
            address indexed l1Token, address indexed l2Token, address indexed from,
            address to, uint256 amount, bytes extraData
        );
        /// Deposit completed.
        event DepositFinalized(
            address indexed l1Token, address indexed l2Token, address indexed from,
            address to, uint256 amount, bytes extraData
        );
    }

    /// L1 portal for deposits and withdrawals.
    interface IOptimismPortal {
        /// Deposit transaction accepted.
        event TransactionDeposited(address indexed from, address indexed to, uint256 indexed version, bytes opaqueData);
        /// Withdrawal executed.
        event WithdrawalFinalized(bytes32 indexed withdrawalHash, bool success);
    }

    /// L2 predeploy recording withdrawal messages.
    interface IL2ToL1MessagePasser {
        /// Withdrawal message recorded.
        event MessagePassed(
            uint256 indexed nonce, address indexed sender, address indexed target,
            uint256 value, uint256 gasLimit, bytes data, bytes32 withdrawalHash
        );
    }

    /// L2 fee disburser.
    interface IFeeDisburser {
        /// Collected fees were paid out.
        event FeesDisbursed(uint256 disbursementTime, uint256 paidToOptimism, uint256 totalFeesDisbursed);
    }

    /// L1 balance tracker funding system addresses.
    interface IBalanceTracker {
        /// Funds arrived.
        event ReceivedFunds(address indexed sender, uint256 amount);
        /// Surplus was sent to the profit wallet.
        event SentProfit(address indexed profitWallet, bool indexed success, uint256 balanceSent);
    }

    /// Legacy L1 output oracle.
    #[sol(rpc)]
    interface IL2OutputOracle {
        /// L2 block of the latest proposed output.
        function latestBlockNumber() external view returns (uint256);
    }

    /// L1 dispute game factory.
    #[sol(rpc)]
    interface IDisputeGameFactory {
        /// Entry returned by `findLatestGames`.
        struct GameSearchResult {
            /// Factory index.
            uint256 index;
            /// Packed game identifier.
            bytes32 metadata;
            /// Creation time.
            uint64 timestamp;
            /// Claimed output root.
            bytes32 rootClaim;
            /// Game-specific data.
            bytes extraData;
        }

        /// Number of games created.
        function gameCount() external view returns (uint256);
        /// Searches backwards from `start` for up to `n` games of a type.
        function findLatestGames(uint32 gameType, uint256 start, uint256 n)
            external view returns (GameSearchResult[] memory games);
        /// Game at a factory index.
        function gameAtIndex(uint256 index)
            external view returns (uint32 gameType, uint64 timestamp, address proxy);
        /// Game registered for a claim, or the zero address.
        function games(uint32 gameType, bytes32 rootClaim, bytes calldata extraData)
            external view returns (address proxy, uint64 timestamp);
    }

    /// Reads shared by all dispute games.
    #[sol(rpc)]
    interface IFaultDisputeGame {
        /// Fields identifying the game in its factory.
        function gameData() external view returns (uint32 gameType, bytes32 rootClaim, bytes memory extraData);
        /// Proposed L2 block.
        function l2BlockNumber() external view returns (uint256);
    }

    /// Dispute game accepting TEE and ZK proofs.
    interface IAggregateVerifier {
        /// Proof accepted.
        event Proved(address indexed proposer, uint8 indexed proofType);
        /// Claim challenged.
        event Challenged(address indexed challenger, uint256 intermediateRootIndex);
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{B256, b256};
    use alloy_sol_types::SolEvent;
    use rstest::rstest;

    use super::*;

    /// Expected hashes are the event IDs of the deployed contracts.
    #[rstest]
    #[case(IL1StandardBridge::ETHBridgeInitiated::SIGNATURE_HASH, b256!("2849b43074093a05396b6f2a937dee8565b15a48a7b3d4bffb732a5017380af5"))]
    #[case(IL1StandardBridge::ERC20BridgeInitiated::SIGNATURE_HASH, b256!("7ff126db8024424bbfd9826e8ab82ff59136289ea440b04b39a0df1b03b9cabf"))]
    #[case(IL1StandardBridge::ETHWithdrawalFinalized::SIGNATURE_HASH, b256!("2ac69ee804d9a7a0984249f508dfab7cb2534b465b6ce1580f99a38ba9c5e631"))]
    #[case(IL1StandardBridge::ERC20WithdrawalFinalized::SIGNATURE_HASH, b256!("3ceee06c1e37648fcbb6ed52e17b3e1f275a1f8c7b22a84b2b84732431e046b3"))]
    #[case(IL2StandardBridge::WithdrawalInitiated::SIGNATURE_HASH, b256!("73d170910aba9e6d50b102db522b1dbcd796216f5128b445aa2135272886497e"))]
    #[case(IL2StandardBridge::DepositFinalized::SIGNATURE_HASH, b256!("b0444523268717a02698be47d0803aa7468c00acbed2f8bd93a0459cde61dd89"))]
    #[case(IOptimismPortal::TransactionDeposited::SIGNATURE_HASH, b256!("b3813568d9991fc951961fcb4c784893574240a28925604d09fc577c55bb7c32"))]
    #[case(IOptimismPortal::WithdrawalFinalized::SIGNATURE_HASH, b256!("db5c7652857aa163daadd670e116628fb42e869d8ac4251ef8971d9e5727df1b"))]
    #[case(IL2ToL1MessagePasser::MessagePassed::SIGNATURE_HASH, b256!("02a52367d10742d8032712c1bb8e0144ff1ec5ffda1ed7d70bb05a2744955054"))]
    #[case(IFeeDisburser::FeesDisbursed::SIGNATURE_HASH, b256!("e155e054cfe69655d6d2f8bbfb856aa8cdf49ecbea6557901533364539caad94"))]
    #[case(IBalanceTracker::ReceivedFunds::SIGNATURE_HASH, b256!("5741979df5f3e491501da74d3b0a83dd2496ab1f34929865b3e190a8ad75859a"))]
    #[case(IBalanceTracker::SentProfit::SIGNATURE_HASH, b256!("badd9d7563efca77438dc132e885aa156837e0b784469f68fbd810cbfb6cda77"))]
    #[case(IAggregateVerifier::Proved::SIGNATURE_HASH, b256!("62f393acfb3d3425116fe9be7a6509a4b652bda54fdac2df2b7273135ecd58e7"))]
    #[case(
        IAggregateVerifier::Challenged::SIGNATURE_HASH,
        b256!("7a180232c19fd38c83e493856a42688c477bae7e82039103b2c1ea6a6162e529")
    )]
    fn event_topics_match_deployed_contracts(#[case] actual: B256, #[case] expected: B256) {
        assert_eq!(actual, expected);
    }
}
