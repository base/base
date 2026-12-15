//! Block verification shared by archive publishers, readers, and auditors.
//!
//! The transaction root commits to the body and the OP receipt root (chain-spec aware: the
//! Regolith window strips the deposit nonce for the root only) commits to the receipts.
//! Senders are not covered by any root, so they are recovered from the signatures and compared.
//! In the Regolith window the receipt root does not cover the deposit nonce, so each deposit
//! nonce is checked against its sender's before-nonce in the account changeset.
//! Changesets cannot be checked without re-executing the block.

use std::sync::Arc;

use alloy_consensus::{
    EMPTY_OMMER_ROOT_HASH, EMPTY_ROOT_HASH, Header,
    proofs::{calculate_transaction_root, calculate_withdrawals_root},
    transaction::SignerRecoverable,
};
use alloy_primitives::{Address, B256};
use base_common_chains::{BaseFeature, Upgrades};
use base_common_consensus::{BaseReceipt, BaseTxEnvelope, DepositReceiptExt};
use base_execution_chainspec::BaseChainSpec;
use base_execution_consensus::calculate_receipt_root_no_memo;
use rayon::prelude::*;

use crate::{AccountChange, ArchiveDomain, ArchiveError, BlockBody, BlockData};

/// Verifies block data against its header.
#[derive(Debug, Clone)]
pub struct BlockVerifier {
    /// Chain spec for the receipt-root rules.
    pub chain_spec: Arc<BaseChainSpec>,
}

impl BlockVerifier {
    /// Creates a verifier.
    pub const fn new(chain_spec: Arc<BaseChainSpec>) -> Self {
        Self { chain_spec }
    }

    /// Checks the body against the header with the node's own consensus rule without cloning
    /// transactions or withdrawals: ommers hash, transaction root, and the withdrawals list
    /// (absent before Canyon, root-checked before Isthmus, present and empty from Isthmus on).
    pub fn verify_body(&self, header: &Header, body: &BlockBody) -> Result<(), ArchiveError> {
        let err = |msg: String| {
            ArchiveError::unavailable(
                ArchiveDomain::Body,
                format!("block {}: {msg}", header.number),
            )
        };
        if header.ommers_hash != EMPTY_OMMER_ROOT_HASH {
            return Err(err(format!(
                "ommers hash {} does not match empty ommers root {EMPTY_OMMER_ROOT_HASH}",
                header.ommers_hash
            )));
        }
        let tx_root = calculate_transaction_root(&body.transactions);
        if header.transactions_root != tx_root {
            return Err(err(format!(
                "transaction root {tx_root} does not match header {}",
                header.transactions_root
            )));
        }
        let body_withdrawals_root =
            body.withdrawals.as_ref().map(|w| calculate_withdrawals_root(w.as_slice()));
        match (header.withdrawals_root, body_withdrawals_root) {
            (Some(header_withdrawals_root), Some(withdrawals_root)) => {
                // After Isthmus, `header.withdrawals_root` stores the L2-to-L1 message root
                // rather than the body withdrawals trie root, so the body must carry an empty
                // withdrawals list.
                let expected = if self.chain_spec.is_feature_active_at_timestamp(
                    BaseFeature::L2ToL1MessageRoot,
                    header.timestamp,
                ) {
                    EMPTY_ROOT_HASH
                } else {
                    header_withdrawals_root
                };
                if withdrawals_root != expected {
                    return Err(err(format!(
                        "withdrawals root {withdrawals_root} does not match expected {expected}"
                    )));
                }
            }
            (None, None) => {}
            _ => return Err(err("unexpected withdrawals root presence mismatch".to_string())),
        }
        Ok(())
    }

    /// Checks the receipts against the header's receipt root.
    pub fn verify_receipts(
        &self,
        header: &Header,
        tx_count: usize,
        receipts: &[BaseReceipt],
    ) -> Result<(), ArchiveError> {
        if receipts.len() != tx_count {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Receipts,
                format!(
                    "block {} has {} receipts for {tx_count} transactions",
                    header.number,
                    receipts.len()
                ),
            ));
        }
        let root =
            calculate_receipt_root_no_memo(receipts, self.chain_spec.as_ref(), header.timestamp);
        if root != header.receipts_root {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Receipts,
                format!(
                    "block {} receipt root {root} does not match header {}",
                    header.number, header.receipts_root
                ),
            ));
        }
        Ok(())
    }

    /// Checks that each sender recovers from its transaction.
    pub fn verify_senders(
        &self,
        number: u64,
        transactions: &[BaseTxEnvelope],
        senders: &[Address],
    ) -> Result<(), ArchiveError> {
        if senders.len() != transactions.len() {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Senders,
                format!(
                    "block {number} has {} senders for {} transactions",
                    senders.len(),
                    transactions.len()
                ),
            ));
        }
        // Recovery costs tens of microseconds a transaction, so a large block is checked
        // across threads.
        let mismatch = transactions
            .par_iter()
            .zip(senders)
            .enumerate()
            .find_first(|(_, (tx, sender))| tx.recover_signer().ok() != Some(**sender));
        if let Some((index, (tx, sender))) = mismatch {
            let recovered = tx.recover_signer().ok();
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Senders,
                format!("block {number} tx {index} sender {sender} recovers as {recovered:?}"),
            ));
        }
        Ok(())
    }

    /// Recovers the senders of `transactions`, for nodes that pruned their sender table.
    pub fn recover_senders(
        number: u64,
        transactions: &[BaseTxEnvelope],
    ) -> Result<Vec<Address>, ArchiveError> {
        transactions
            .par_iter()
            .enumerate()
            .map(|(index, tx)| {
                tx.recover_signer().map_err(|e| ArchiveError::InvalidBlock {
                    block: number,
                    reason: format!("tx {index} sender recovery failed: {e}"),
                })
            })
            .collect()
    }

    /// Whether the receipt root at `timestamp` leaves the deposit nonce uncovered (Regolith
    /// active, Canyon not yet).
    pub fn deposit_nonce_uncovered(&self, timestamp: u64) -> bool {
        let spec = self.chain_spec.as_ref();
        spec.is_feature_active_at_timestamp(BaseFeature::DepositNonce, timestamp)
            && !spec.is_feature_active_at_timestamp(BaseFeature::DepositReceiptVersion, timestamp)
    }

    /// In the Regolith window, checks each deposit receipt's nonce, which the receipt root does
    /// not cover: it must equal the sender's nonce before the block (from the account
    /// changeset) plus the number of earlier transactions of the block from the same sender,
    /// since every transaction increments its sender's nonce once. A deposit sender absent from
    /// the changeset is `Unavailable`. Outside the window this is a no-op.
    pub fn verify_deposit_nonces(
        &self,
        header: &Header,
        senders: &[Address],
        receipts: &[BaseReceipt],
        account_changes: &[AccountChange],
    ) -> Result<(), ArchiveError> {
        if !self.deposit_nonce_uncovered(header.timestamp) {
            return Ok(());
        }
        let number = header.number;
        for (index, receipt) in receipts.iter().enumerate() {
            let Some(deposit) = receipt.as_deposit_receipt() else { continue };
            let sender = *senders.get(index).ok_or_else(|| {
                ArchiveError::unavailable(
                    ArchiveDomain::Senders,
                    format!("block {number} lacks sender {index}"),
                )
            })?;
            let before = account_changes.iter().find(|c| c.address == sender).ok_or_else(|| {
                ArchiveError::unavailable(
                    ArchiveDomain::AccountChanges,
                    format!("block {number} deposit {index} sender {sender} is not in the account changeset"),
                )
            })?;
            let earlier = senders[..index].iter().filter(|s| **s == sender).count() as u64;
            let expected = before.before.map_or(0, |a| a.nonce).saturating_add(earlier);
            if deposit.deposit_nonce != Some(expected) {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Receipts,
                    format!(
                        "block {number} deposit {index} nonce {:?} differs from sender nonce {expected}",
                        deposit.deposit_nonce
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Checks body, receipts (including Regolith deposit nonces) and senders of one block.
    pub fn verify_block(&self, block: &BlockData) -> Result<(), ArchiveError> {
        self.verify_body(&block.header, &block.body)?;
        self.verify_receipts(&block.header, block.body.transactions.len(), &block.receipts)?;
        self.verify_senders(block.number(), &block.body.transactions, &block.senders)?;
        self.verify_deposit_nonces(
            &block.header,
            &block.senders,
            &block.receipts,
            &block.account_changes,
        )
    }

    /// Checks that `headers` (consecutive, ascending) chain by parent hash and that the last one
    /// hashes to `last_hash`. Returns each header's hash.
    pub fn verify_linkage(headers: &[Header], last_hash: B256) -> Result<Vec<B256>, ArchiveError> {
        let hashes: Vec<B256> = headers.iter().map(Header::hash_slow).collect();
        for (i, pair) in headers.windows(2).enumerate() {
            if pair[0].number.checked_add(1) != Some(pair[1].number)
                || pair[1].parent_hash != hashes[i]
            {
                return Err(ArchiveError::unavailable(
                    ArchiveDomain::Header,
                    format!("header {} does not link to header {}", pair[1].number, pair[0].number),
                ));
            }
        }
        if hashes.last() != Some(&last_hash) {
            return Err(ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!("segment's last header does not hash to the marker's {last_hash}"),
            ));
        }
        Ok(hashes)
    }
}

#[cfg(test)]
mod tests {
    use base_common_consensus::DepositReceiptExt;

    use super::*;
    use crate::test_utils::ChainFixture;

    /// Every fixture block verifies; the Regolith-window blocks only verify because the root
    /// strips the deposit nonce, which the archive keeps.
    #[test]
    fn fixture_verifies_across_canyon() {
        let fixture = ChainFixture::standard();
        let verifier = fixture.verifier();
        for block in &fixture.blocks {
            verifier
                .verify_block(block)
                .unwrap_or_else(|e| panic!("block {} verifies: {e}", block.number()));
        }
        let regolith = &fixture.blocks[5];
        let mut stripped = regolith.receipts.clone();
        stripped[0].as_deposit_receipt_mut().expect("deposit").deposit_nonce = None;
        let canyon_rule = alloy_consensus::proofs::ordered_trie_root_with_encoder(
            &regolith.receipts,
            |r, buf| {
                alloy_eips::eip2718::Encodable2718::encode_2718(
                    &alloy_consensus::TxReceipt::with_bloom_ref(r),
                    buf,
                )
            },
        );
        assert_ne!(
            canyon_rule, regolith.header.receipts_root,
            "a Regolith block's root excludes the nonce"
        );
        assert_eq!(
            regolith.receipts[0].as_deposit_receipt().unwrap().deposit_nonce,
            Some(4),
            "archive keeps the nonce"
        );
        let canyon = &fixture.blocks[20];
        assert_eq!(
            canyon.receipts[0].as_deposit_receipt().unwrap().deposit_receipt_version,
            Some(1),
            "Canyon receipt version"
        );
    }

    /// Wrong senders, swapped transactions, altered receipts and broken links are rejected.
    #[test]
    fn tampering_is_rejected() {
        let fixture = ChainFixture::standard();
        let verifier = fixture.verifier();
        let mut block = fixture.blocks[9].clone();
        block.senders[1] = Address::with_last_byte(0x42);
        assert!(
            matches!(
                verifier.verify_block(&block),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Senders, .. })
            ),
            "wrong sender"
        );
        let mut block = fixture.blocks[9].clone();
        block.body.transactions.swap(1, 2);
        assert!(
            matches!(
                verifier.verify_block(&block),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
            ),
            "swapped txs"
        );
        let mut block = fixture.blocks[9].clone();
        block.receipts.swap(1, 2);
        assert!(
            matches!(
                verifier.verify_block(&block),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ),
            "swapped receipts"
        );
        let headers: Vec<_> = fixture.blocks[8..16].iter().map(|b| b.header.clone()).collect();
        assert_eq!(
            BlockVerifier::verify_linkage(&headers, fixture.blocks[15].hash()).unwrap().len(),
            8,
            "segment links"
        );
        assert_eq!(
            BlockVerifier::verify_linkage(&headers, fixture.blocks[14].hash()).unwrap_err(),
            ArchiveError::unavailable(
                ArchiveDomain::Header,
                format!(
                    "segment's last header does not hash to the marker's {}",
                    fixture.blocks[14].hash()
                )
            ),
            "wrong last hash"
        );
        // An interior parent broken while the real terminal hash is kept.
        let mut broken = headers;
        broken[4].parent_hash = B256::repeat_byte(0x77);
        let last = broken[7].hash_slow();
        assert_eq!(
            BlockVerifier::verify_linkage(&broken, last).unwrap_err(),
            ArchiveError::unavailable(
                ArchiveDomain::Header,
                "header 12 does not link to header 11"
            ),
            "an interior break is found even with the terminal hash intact"
        );
        // A forged u64::MAX header number must return Unavailable instead of overflowing.
        let overflow_headers = [
            Header { number: u64::MAX, ..Default::default() },
            Header { number: 0, ..Default::default() },
        ];
        assert!(matches!(
            BlockVerifier::verify_linkage(&overflow_headers, overflow_headers[1].hash_slow()),
            Err(ArchiveError::Unavailable { domain: ArchiveDomain::Header, .. })
        ));
    }

    /// Dropping the empty withdrawals list after Canyon or adding one before Canyon is
    /// rejected, although the transaction root still matches.
    #[test]
    fn withdrawals_presence_follows_canyon() {
        let fixture = ChainFixture::standard();
        let verifier = fixture.verifier();
        let mut post = fixture.blocks[20].clone();
        assert_eq!(
            post.body.withdrawals,
            Some(Default::default()),
            "Canyon block has empty withdrawals"
        );
        post.body.withdrawals = None;
        assert!(
            matches!(
                verifier.verify_block(&post),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
            ),
            "dropped withdrawals after Canyon rejected"
        );
        let mut pre = fixture.blocks[5].clone();
        assert_eq!(pre.body.withdrawals, None, "pre-Canyon block has no withdrawals");
        pre.body.withdrawals = Some(Default::default());
        assert!(
            matches!(
                verifier.verify_block(&pre),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Body, .. })
            ),
            "added withdrawals before Canyon rejected"
        );
    }

    /// A Regolith-window deposit nonce is not covered by the receipt root, so a nonce-only
    /// change passes the root check but fails the changeset check; a deposit sender missing
    /// from the changeset is unavailable. After Canyon the root covers the nonce.
    #[test]
    fn regolith_deposit_nonce_is_checked_against_changeset() {
        let fixture = ChainFixture::standard();
        let verifier = fixture.verifier();
        let block = &fixture.blocks[5];
        assert!(
            verifier.deposit_nonce_uncovered(block.header.timestamp),
            "block 5 is in the Regolith window"
        );
        assert!(
            !verifier.deposit_nonce_uncovered(fixture.blocks[20].header.timestamp),
            "block 20 is after Canyon"
        );
        let mut corrupt = block.clone();
        corrupt.receipts[0].as_deposit_receipt_mut().expect("deposit").deposit_nonce = Some(99);
        assert_eq!(
            verifier.verify_receipts(
                &corrupt.header,
                corrupt.body.transactions.len(),
                &corrupt.receipts
            ),
            Ok(()),
            "the receipt root does not see the nonce"
        );
        assert!(
            matches!(
                verifier.verify_block(&corrupt),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ),
            "nonce-only corruption rejected"
        );
        let mut missing = block.clone();
        missing.account_changes.retain(|c| c.address != fixture.depositor);
        assert!(
            matches!(
                verifier.verify_block(&missing),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::AccountChanges, .. })
            ),
            "deposit sender missing from the changeset"
        );
        let mut canyon = fixture.blocks[20].clone();
        canyon.receipts[0].as_deposit_receipt_mut().expect("deposit").deposit_nonce = Some(99);
        assert!(
            matches!(
                verifier.verify_block(&canyon),
                Err(ArchiveError::Unavailable { domain: ArchiveDomain::Receipts, .. })
            ),
            "after Canyon the root covers the nonce"
        );
    }
}
