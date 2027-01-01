use base_execution_txpool::DEFAULT_MAX_VALIDITY_PREDICATES;
use serde::{Deserialize, Serialize};

use super::{TxTypeConfig, ensure_ratio};
use crate::{
    runner::ValidityPredicateTemplate,
    utils::{BaselineError, Result},
};

/// How the load tester supplies user authorization for validity predicates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValiditySigningMode {
    /// Start unsigned, then sign future submissions to an endpoint after an explicit
    /// signature-required response. Asynchronous builder drops cannot trigger this.
    #[default]
    Adaptive,
    /// Sign every validity sidecar, allowing clients to migrate before enforcement.
    Signed,
}

/// Validity-transaction workload configuration.
///
/// A fraction of *senders* route their entire traffic through
/// `base_sendRawTransactionValidity`, carrying the configured predicates.
/// Routing is per sender (not per transaction) so each sender's nonce stream
/// stays on a single submission origin.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidityConfig {
    /// Signing strategy; `signed` supports proactive fleet migration.
    pub signing: ValiditySigningMode,
    /// Fraction `0.0..=1.0` of senders assigned to the validity path.
    pub ratio: f64,

    /// Fraction `0.0..=1.0` of validity senders in the priority-lead cohort.
    ///
    /// The remaining validity senders use [`Self::priority_fee_divisor`]. A small lead
    /// cohort can park predicates before plain transactions mutate
    /// watched state, while the lower-priority bulk cohort sustains cutoff pressure.
    pub priority_lead_ratio: f64,

    /// Priority-tip multiplier for senders in the priority-lead cohort.
    pub priority_lead_multiplier: u128,

    /// Priority-tip divisor for validity-cohort measured transactions.
    pub priority_fee_divisor: u128,

    /// Payload generated for every priority-lead sender instead of the weighted `transactions`
    /// mix, so the lead cohort can send a different transaction shape (for example
    /// `revert_arb`) at a higher tip than the bulk. Requires `priority_lead_ratio > 0`.
    /// Chain preparation never runs for this slot, so payloads that depend on it (B-20, swaps,
    /// x402, token moves, AA bundles, `storage` without an explicit contract) are rejected, as is
    /// `eip8430_transfer`, whose native envelope cannot carry validity predicates.
    pub priority_lead_payload: Option<TxTypeConfig>,

    /// Predicate templates attached to each validity-bearing transaction.
    ///
    /// Must be non-empty when `ratio > 0`, and must contain at most
    /// [`DEFAULT_MAX_VALIDITY_PREDICATES`] entries.
    pub predicates: Vec<ValidityPredicateTemplate>,
}

impl Default for ValidityConfig {
    fn default() -> Self {
        Self {
            signing: ValiditySigningMode::Adaptive,
            ratio: 0.0,
            priority_lead_ratio: 0.0,
            priority_lead_multiplier: 1,
            priority_fee_divisor: 1,
            priority_lead_payload: None,
            predicates: Vec::new(),
        }
    }
}

impl ValidityConfig {
    /// Validates the validity configuration.
    pub fn validate(&self) -> Result<()> {
        Self::check(
            self.ratio,
            self.priority_lead_ratio,
            self.priority_lead_multiplier,
            self.priority_fee_divisor,
            self.priority_lead_payload.as_ref(),
            self.predicates.len(),
        )
    }

    /// Validates validity settings wherever they live, so [`ValidityConfig::validate`] and
    /// [`LoadConfig::validate`](crate::LoadConfig::validate) share one implementation.
    pub fn check(
        ratio: f64,
        priority_lead_ratio: f64,
        priority_lead_multiplier: u128,
        priority_fee_divisor: u128,
        priority_lead_payload: Option<&TxTypeConfig>,
        predicate_count: usize,
    ) -> Result<()> {
        if priority_fee_divisor < 1 {
            return Err(BaselineError::Config("validity.priority_fee_divisor must be >= 1".into()));
        }
        if priority_lead_multiplier < 1 {
            return Err(BaselineError::Config(
                "validity.priority_lead_multiplier must be >= 1".into(),
            ));
        }
        ensure_ratio(ratio, "validity.ratio")?;
        ensure_ratio(priority_lead_ratio, "validity.priority_lead_ratio")?;
        if predicate_count > DEFAULT_MAX_VALIDITY_PREDICATES {
            return Err(BaselineError::Config(format!(
                "validity.predicates has {predicate_count} entries, exceeding the maximum of {DEFAULT_MAX_VALIDITY_PREDICATES}"
            )));
        }
        if ratio > 0.0 && predicate_count == 0 {
            return Err(BaselineError::Config(
                "validity.predicates must be non-empty when validity.ratio > 0".into(),
            ));
        }
        if let Some(payload) = priority_lead_payload {
            if ratio <= 0.0 || priority_lead_ratio <= 0.0 {
                return Err(BaselineError::Config(
                    "validity.priority_lead_payload requires validity.ratio > 0 and validity.priority_lead_ratio > 0"
                        .into(),
                ));
            }
            if payload.requires_chain_preparation() {
                return Err(BaselineError::Config(
                    "validity.priority_lead_payload must not need chain preparation (b20, swaps, x402, token_move, aa_bundle, storage without a contract): the lead cohort is never prepared"
                        .into(),
                ));
            }
            if matches!(payload, TxTypeConfig::Eip8430Transfer) {
                return Err(BaselineError::Config(
                    "validity.priority_lead_payload cannot be eip8430_transfer: native EIP-8430 envelopes do not carry validity predicates"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{Address, U256};
    use base_execution_txpool::ValidityOperator;

    use super::*;
    use crate::runner::{BlockNumberBound, PredicateAddress, PredicateValue, SlotTemplate};

    fn parse(yaml: &str) -> std::result::Result<ValidityPredicateTemplate, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    fn balance_predicate() -> ValidityPredicateTemplate {
        ValidityPredicateTemplate::Balance {
            address: PredicateAddress::Sender,
            op: ValidityOperator::GreaterThanOrEqual,
            value: U256::ZERO,
        }
    }

    #[test]
    fn operator_symbols_deserialize() {
        for (symbol, expected) in [
            ("<", ValidityOperator::LessThan),
            ("<=", ValidityOperator::LessThanOrEqual),
            ("=", ValidityOperator::Equal),
            ("!=", ValidityOperator::NotEqual),
            (">", ValidityOperator::GreaterThan),
            (">=", ValidityOperator::GreaterThanOrEqual),
        ] {
            let template = parse(&format!("type: balance\nop: '{symbol}'\nvalue: '0'")).unwrap();
            assert!(
                matches!(template, ValidityPredicateTemplate::Balance { op, .. } if op == expected),
                "{symbol}"
            );
        }
        assert!(parse("type: balance\nop: '=='\nvalue: '0'").is_err());
    }

    #[test]
    fn nonce_predicate_deserializes_recipient_and_hex_value() {
        match parse("type: nonce\naddress: recipient\nop: '>='\nvalue: '0x2'").unwrap() {
            ValidityPredicateTemplate::Nonce { address, op, value } => {
                assert!(matches!(address, PredicateAddress::Recipient));
                assert_eq!(op, ValidityOperator::GreaterThanOrEqual);
                assert_eq!(value, U256::from(2));
            }
            other => panic!("expected nonce template, got {other:?}"),
        }
    }

    #[test]
    fn predicate_address_defaults_to_sender_and_rejects_bad_literals() {
        let template = parse("type: balance\nop: '>='\nvalue: '0'").unwrap();
        assert!(matches!(
            template,
            ValidityPredicateTemplate::Balance { address: PredicateAddress::Sender, .. }
        ));
        let error = parse("type: balance\naddress: '0x12'\nop: '>='\nvalue: '0'").unwrap_err();
        assert!(error.to_string().contains("invalid validity predicate address '0x12'"), "{error}");
    }

    #[test]
    fn storage_predicate_parses_hex_slot_mask_and_fixed_address() {
        let template = parse(
            "type: storage\naddress: \"0x1234567890123456789012345678901234567890\"\nslot:\n  kind: fixed\n  value: \"0x100\"\nmask: \"0xff\"\nop: \"=\"\nvalue: \"0x1\"\n",
        )
        .unwrap();
        match template {
            ValidityPredicateTemplate::Storage { address, slot, mask, op, value } => {
                assert!(matches!(
                    address,
                    PredicateAddress::Fixed(a) if a == "0x1234567890123456789012345678901234567890".parse::<Address>().unwrap()
                ));
                assert!(
                    matches!(slot, SlotTemplate::Fixed { value } if value == U256::from(0x100))
                );
                assert_eq!(mask, Some(U256::from(0xffu64)));
                assert_eq!(op, ValidityOperator::Equal);
                assert_eq!(value, PredicateValue::Fixed(U256::from(1u64)));
            }
            other => panic!("expected storage template, got {other:?}"),
        }
    }

    #[test]
    fn mapping_slot_key_defaults_to_sender() {
        let template = parse(
            "type: storage\nslot:\n  kind: mapping\n  mapping_slot: \"0x3\"\nop: \"=\"\nvalue: \"0\"\n",
        )
        .unwrap();
        let ValidityPredicateTemplate::Storage { slot, .. } = template else {
            panic!("expected storage template");
        };
        assert!(matches!(
            slot,
            SlotTemplate::Mapping { mapping_slot, key: PredicateAddress::Sender }
                if mapping_slot == U256::from(3)
        ));
    }

    #[test]
    fn storage_value_accepts_sender_parity_and_rejects_other_sources() {
        let yaml = "type: storage\naddress: sender\nslot:\n  kind: fixed\n  value: \"0x0\"\nmask: \"0x1\"\nop: \"=\"\nvalue: sender_parity\n";
        assert!(matches!(
            parse(yaml).unwrap(),
            ValidityPredicateTemplate::Storage { value: PredicateValue::SenderParity, .. }
        ));
        let error = parse(&yaml.replace("sender_parity", "sender_hash")).unwrap_err();
        assert!(error.to_string().contains("expected 'sender_parity'"), "{error}");
    }

    #[test]
    fn block_number_predicate_requires_exactly_one_bound() {
        for (fields, expected) in [
            ("offset: \"10\"", BlockNumberBound::Offset(U256::from(10))),
            ("value: \"12345\"", BlockNumberBound::Absolute(U256::from(12345))),
        ] {
            match parse(&format!("type: block_number\nop: \">=\"\n{fields}\n")).unwrap() {
                ValidityPredicateTemplate::BlockNumber { op, bound } => {
                    assert_eq!(op, ValidityOperator::GreaterThanOrEqual);
                    assert_eq!(bound, expected);
                }
                other => panic!("expected block_number template, got {other:?}"),
            }
        }
        for fields in ["value: \"1\"\noffset: \"10\"", ""] {
            let error = parse(&format!("type: block_number\nop: \">=\"\n{fields}\n")).unwrap_err();
            assert!(error.to_string().contains("exactly one of 'value' or 'offset'"), "{error}");
        }
    }

    #[test]
    fn predicates_round_trip_through_serialization() {
        let yaml = "- type: storage\n  address: \"0x1234567890123456789012345678901234567890\"\n  slot: {kind: mapping, mapping_slot: \"0x3\", key: recipient}\n  mask: \"0xff\"\n  op: \"!=\"\n  value: sender_parity\n- type: block_number\n  op: \"<\"\n  offset: \"30\"\n";
        let parsed: Vec<ValidityPredicateTemplate> = serde_yaml::from_str(yaml).unwrap();
        let reparsed: Vec<ValidityPredicateTemplate> =
            serde_yaml::from_str(&serde_yaml::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn validate_rejects_ratio_above_one() {
        let config = ValidityConfig { ratio: 1.5, ..Default::default() };
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_empty_predicates_when_enabled() {
        let config = ValidityConfig { ratio: 0.5, ..Default::default() };
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("validity.predicates must be non-empty"));
    }

    #[test]
    fn validate_allows_empty_predicates_when_disabled() {
        let config = ValidityConfig { ratio: 0.0, ..Default::default() };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_too_many_predicates() {
        let config = ValidityConfig {
            ratio: 1.0,
            predicates: vec![balance_predicate(); DEFAULT_MAX_VALIDITY_PREDICATES + 1],
            ..Default::default()
        };
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("exceeding the maximum"));
    }

    #[test]
    fn validate_rejects_lead_payload_without_lead_ratio() {
        let mut config = ValidityConfig {
            ratio: 1.0,
            priority_lead_payload: Some(TxTypeConfig::Transfer),
            predicates: vec![balance_predicate()],
            ..Default::default()
        };
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("priority_lead_payload requires"));

        config.priority_lead_ratio = 0.25;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validate_rejects_lead_payload_that_needs_chain_preparation() {
        let mut config = ValidityConfig {
            ratio: 1.0,
            priority_lead_ratio: 0.25,
            predicates: vec![balance_predicate()],
            ..Default::default()
        };
        for payload in [
            TxTypeConfig::B20,
            TxTypeConfig::X402 { context: Default::default() },
            TxTypeConfig::AaBundle { ops_per_bundle: 1, padding_bytes: 0 },
            TxTypeConfig::Storage { contract: None, slots_per_tx: 4, new_slot_ratio: 1.0 },
        ] {
            config.priority_lead_payload = Some(payload);
            let err = config.validate().unwrap_err();
            assert!(err.to_string().contains("must not need chain preparation"), "{err}");
        }

        config.priority_lead_payload = Some(TxTypeConfig::Storage {
            contract: Some(Address::repeat_byte(0x11)),
            slots_per_tx: 4,
            new_slot_ratio: 1.0,
        });
        assert!(config.validate().is_ok(), "an explicit contract needs no deployment");

        config.priority_lead_payload = Some(TxTypeConfig::Eip8430Transfer);
        let err = config.validate().unwrap_err();
        assert!(err.to_string().contains("cannot be eip8430_transfer"), "{err}");
    }
}
