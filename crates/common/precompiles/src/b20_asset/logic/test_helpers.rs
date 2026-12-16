use alloc::{
    string::{String, ToString},
    vec,
};

use alloy_primitives::{Address, B256, FixedBytes, LogData, U256};
use alloy_sol_types::SolEvent;
use base_precompile_storage::BasePrecompileError;

use crate::{
    Asset as Logic, AssetAccounting, B20AssetStorage, B20AssetToken, B20TokenRole,
    FakePolicyAccounting, IB20, IB20Asset, InMemoryTokenAccounting, PolicyVersion, Token,
    TokenAccounting,
    common::token_test_helpers::{ADMIN, ALICE, BOB, Cases, fund, grant, last_event_sig},
    macros::test_group,
};

pub(super) const TOKEN: Address = Address::repeat_byte(0x21);

/// Accounting seeded with the asset metadata and WAD multiplier these tests assume.
pub(super) fn accounting() -> InMemoryTokenAccounting {
    let mut accounting = InMemoryTokenAccounting::new(TOKEN);
    accounting.name = "Real World Asset".to_string();
    accounting.symbol = "RWA".to_string();
    accounting.decimals = 6;
    accounting.multiplier = B20AssetStorage::WAD;
    accounting
}

pub(super) type Tok = B20AssetToken<InMemoryTokenAccounting, FakePolicyAccounting>;

pub(super) fn token() -> Tok {
    B20AssetToken::with_storage_and_policy(
        accounting(),
        FakePolicyAccounting::with_caller(ADMIN),
        PolicyVersion::V1,
    )
}

pub(super) fn last_event(tok: &Tok) -> LogData {
    tok.accounting().events.last().unwrap().clone()
}

pub(super) fn wad() -> U256 {
    B20AssetStorage::WAD
}

pub(super) fn set_now(tok: &mut Tok, now: U256) {
    tok.accounting_mut().timestamp = now;
}

impl<L: Logic<InMemoryTokenAccounting, FakePolicyAccounting>> Cases<L, Tok> {
    // --- mint ---

    pub(super) fn mint_privileged_increases_supply_and_balance(&self) {
        let mut tok = token();
        self.logic.mint(&mut tok, ADMIN, BOB, U256::from(100u64), true).unwrap();
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(100u64));
    }

    // --- burn ---

    pub(super) fn burn_requires_role_then_decreases_supply(&self) {
        let mut tok = token();
        fund(&mut tok, ALICE, U256::from(100u64));
        let err = self.logic.burn(&mut tok, ALICE, U256::from(1u64)).unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: B20TokenRole::Burn.id(),
            })
        );
        grant(&mut tok, B20TokenRole::Burn.id(), ALICE);
        self.logic.burn(&mut tok, ALICE, U256::from(40u64)).unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(60u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(60u64));
    }

    // --- pause ---

    pub(super) fn pause_and_unpause_toggle_feature_bit(&self) {
        let mut tok = token();
        self.logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(self.logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
        self.logic.unpause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        assert!(!self.logic.is_paused(&tok, IB20::PausableFeature::MINT).unwrap());
    }

    // --- asset: multiplier ---

    pub(super) fn to_scaled_balance_one_to_one_multiplier(&self) {
        let tok = token();
        assert_eq!(
            self.logic.to_scaled_balance(&tok, U256::from(100u64)).unwrap(),
            U256::from(100u64)
        );
    }

    pub(super) fn to_scaled_balance_two_to_one_multiplier(&self) {
        let mut tok = token();
        tok.accounting_mut().set_multiplier(B20AssetStorage::WAD * U256::from(2u64)).unwrap();
        assert_eq!(
            self.logic.to_scaled_balance(&tok, U256::from(50u64)).unwrap(),
            U256::from(100u64)
        );
    }

    pub(super) fn scaled_balance_of_derives_from_balance(&self) {
        let mut tok = token();
        tok.accounting_mut().set_balance(ALICE, U256::from(75u64)).unwrap();
        assert_eq!(self.logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(75u64));
    }

    pub(super) fn to_scaled_balance_overflows_when_product_exceeds_u256_max(&self) {
        let mut tok = token();
        tok.accounting_mut().set_multiplier(U256::MAX / U256::from(2u64) + U256::ONE).unwrap();
        assert_eq!(
            self.logic.to_scaled_balance(&tok, U256::from(2u64)).unwrap_err(),
            BasePrecompileError::under_overflow()
        );
    }

    pub(super) fn update_multiplier_rejects_zero(&self) {
        let mut tok = token();
        let err = self.logic.update_multiplier(&mut tok, ADMIN, U256::ZERO, true).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    // --- asset: batch mint ---

    pub(super) fn batch_mint_increases_balances(&self) {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        // The inner mints enforce the MintReceiver policy even when privileged.
        self.logic
            .batch_mint(
                &mut tok,
                ALICE,
                vec![ALICE, BOB],
                vec![U256::from(100u64), U256::from(200u64)],
                false,
            )
            .unwrap();
        assert_eq!(tok.accounting().balance_of(ALICE).unwrap(), U256::from(100u64));
        assert_eq!(tok.accounting().balance_of(BOB).unwrap(), U256::from(200u64));
        assert_eq!(tok.accounting().total_supply().unwrap(), U256::from(300u64));
    }

    pub(super) fn batch_mint_rejects_empty(&self) {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        let err = self.logic.batch_mint(&mut tok, ALICE, vec![], vec![], false).unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::EmptyBatch {}));
    }

    pub(super) fn batch_mint_rejects_length_mismatch(&self) {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Mint.id(), ALICE);
        let err = self
            .logic
            .batch_mint(&mut tok, ALICE, vec![ALICE], vec![U256::ONE, U256::ONE], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20Asset::LengthMismatch {
                leftLen: U256::ONE,
                rightLen: U256::from(2u64),
            })
        );
    }

    /// PAUSE fires before the role check.
    pub(super) fn batch_mint_paused_gets_pause_error(&self) {
        let mut tok = token();
        self.logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::MINT], true).unwrap();
        let err = self
            .logic
            .batch_mint(&mut tok, ALICE, vec![ALICE, BOB], vec![U256::ONE], false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::ContractPaused {
                feature: IB20::PausableFeature::MINT
            })
        );
    }

    // --- asset: extra metadata ---

    pub(super) fn update_extra_metadata_roundtrip_and_clear(&self) {
        let mut tok = token();
        grant(&mut tok, B20TokenRole::Metadata.id(), ADMIN);
        self.logic
            .update_extra_metadata(
                &mut tok,
                ADMIN,
                "category".to_string(),
                "real-world-asset".to_string(),
                false,
            )
            .unwrap();
        assert_eq!(self.logic.extra_metadata(&tok, "category").unwrap(), "real-world-asset");
        assert_eq!(last_event_sig(&tok), IB20Asset::ExtraMetadataUpdated::SIGNATURE_HASH);
        // Empty value clears the entry.
        self.logic
            .update_extra_metadata(&mut tok, ADMIN, "category".to_string(), String::new(), false)
            .unwrap();
        assert_eq!(self.logic.extra_metadata(&tok, "category").unwrap(), "");
    }

    pub(super) fn update_extra_metadata_rejects_empty_key(&self) {
        let mut tok = token();
        let err = self
            .logic
            .update_extra_metadata(&mut tok, ADMIN, String::new(), "v".to_string(), true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::InvalidMetadataKey {}));
    }

    // --- asset: announcements ---

    pub(super) fn begin_announce_marks_id_and_emits(&self) {
        let mut tok = token();
        let id = "2026-Q1-split".to_string();
        assert!(!self.logic.is_announcement_id_used(&tok, &id).unwrap());
        self.logic
            .begin_announce(&mut tok, ADMIN, id.clone(), "split".to_string(), String::new(), true)
            .unwrap();
        assert!(self.logic.is_announcement_id_used(&tok, &id).unwrap());
        assert_eq!(last_event_sig(&tok), IB20Asset::Announcement::SIGNATURE_HASH);
    }

    pub(super) fn begin_announce_rejects_reused_id(&self) {
        let mut tok = token();
        let id = "dup".to_string();
        tok.accounting_mut().mark_announcement_id_used(&id).unwrap();
        let err = self
            .logic
            .begin_announce(&mut tok, ADMIN, id.clone(), String::new(), String::new(), true)
            .unwrap_err();
        assert_eq!(err, BasePrecompileError::revert(IB20Asset::AnnouncementIdAlreadyUsed { id }));
    }

    pub(super) fn end_announce_emits_end_event(&self) {
        let mut tok = token();
        self.logic.end_announce(&mut tok, "id".to_string()).unwrap();
        assert_eq!(last_event_sig(&tok), IB20Asset::EndAnnouncement::SIGNATURE_HASH);
    }

    // --- reads ---

    pub(super) fn decimals_reads_storage(&self) {
        let mut tok = token();
        assert_eq!(self.logic.decimals(&tok).unwrap(), 6);
        tok.accounting_mut().decimals = 18;
        assert_eq!(self.logic.decimals(&tok).unwrap(), 18);
    }

    pub(super) fn max_ui_multiplier_getter_returns_uint128_max(&self, max: U256) {
        // Pins the const definition (the U256 limbs must equal type(uint128).max, the value the
        // setter guards enforce) and the getter that exposes it.
        assert_eq!(max, U256::from(u128::MAX));
        let value = self.logic.max_ui_multiplier().unwrap();
        assert_eq!(value, U256::from(u128::MAX));
    }

    pub(super) fn supports_interface_advertises_claimed_ids_only(&self) {
        // IERC165, IScaledUIAmount, IScaledUIAmountNewUIMultiplier, IScaledUIAmountBalances, and the
        // IScaledUIAmountConversion extension (0x57854fc3), claimed by the interface review.
        for id in [
            [0x01, 0xff, 0xc9, 0xa7],
            [0xa6, 0x0b, 0xf1, 0x3d],
            [0x4b, 0xd2, 0x76, 0x48],
            [0xd8, 0x90, 0xfd, 0x71],
            [0x57, 0x85, 0x4f, 0xc3],
        ] {
            assert!(self.logic.supports_interface(FixedBytes::new(id)).unwrap());
        }
        // An arbitrary id is not advertised.
        for id in [[0xde, 0xad, 0xbe, 0xef], [0xff, 0xff, 0xff, 0xff]] {
            assert!(!self.logic.supports_interface(FixedBytes::new(id)).unwrap());
        }
    }

    pub(super) fn update_ui_multiplier_requires_operator_role(&self, role: B256) {
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let err = self
            .logic
            .update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false)
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20::AccessControlUnauthorizedAccount {
                account: ALICE,
                neededRole: role,
            })
        );
        // Once granted, the same call succeeds.
        grant(&mut tok, role, ALICE);
        self.logic.update_ui_multiplier(&mut tok, ALICE, wad(), U256::from(2u64), false).unwrap();
    }

    pub(super) fn paused_features_includes_seize(&self) {
        let mut tok = token();
        self.logic.pause(&mut tok, ADMIN, vec![IB20::PausableFeature::SEIZE], true).unwrap();
        let features = self.logic.paused_features(&tok).unwrap();
        assert_eq!(features, vec![IB20::PausableFeature::SEIZE]);
    }

    pub(super) fn update_multiplier_persists_and_emits(&self) {
        let mut tok = token();
        let new_multiplier = B20AssetStorage::WAD * U256::from(3u64);
        self.logic.update_multiplier(&mut tok, ADMIN, new_multiplier, true).unwrap();
        assert_eq!(tok.accounting().multiplier().unwrap(), new_multiplier);
        // V2's instant setter emits the deprecated `MultiplierUpdated` (backward compat) then the
        // ERC-8056 `UIMultiplierUpdated`.
        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 2].topics()[0],
            IB20Asset::MultiplierUpdated::SIGNATURE_HASH
        );
        assert_eq!(last_event_sig(&tok), IB20Asset::UIMultiplierUpdated::SIGNATURE_HASH);
    }

    // --- ERC-8056 scheduled multiplier (V2 divergences) ---

    pub(super) fn multiplier_defaults_to_wad(&self) {
        let tok = token();
        assert_eq!(self.logic.multiplier(&tok).unwrap(), wad());
    }

    pub(super) fn multiplier_flips_lazily_at_effective_at_boundary(&self) {
        let mut tok = token();
        let target = wad() * U256::from(3u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(10u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        // T-1: still the old (current) multiplier.
        set_now(&mut tok, U256::from(99u64));
        assert_eq!(self.logic.multiplier(&tok).unwrap(), wad());
        // T: flips to the pending target.
        set_now(&mut tok, U256::from(100u64));
        assert_eq!(self.logic.multiplier(&tok).unwrap(), target);
        // T+1: stays flipped.
        set_now(&mut tok, U256::from(101u64));
        assert_eq!(self.logic.multiplier(&tok).unwrap(), target);
        // ui_multiplier is an alias.
        assert_eq!(self.logic.ui_multiplier(&tok).unwrap(), target);
    }

    pub(super) fn update_ui_multiplier_emits_event_and_records_pending(&self) {
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(500u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: target,
                effectiveAtTimestamp: effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(self.logic.new_ui_multiplier(&tok).unwrap(), target);
        assert_eq!(self.logic.effective_at(&tok).unwrap(), effective_at);
    }

    pub(super) fn update_ui_multiplier_rejects_zero_and_above_uint128(&self) {
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let zero = self
            .logic
            .update_ui_multiplier(&mut tok, ALICE, U256::ZERO, U256::from(2u64), true)
            .unwrap_err();
        assert_eq!(zero, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));

        let too_big = U256::from(u128::MAX) + U256::ONE;
        let over = self
            .logic
            .update_ui_multiplier(&mut tok, ALICE, too_big, U256::from(2u64), true)
            .unwrap_err();
        assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    pub(super) fn update_ui_multiplier_rejects_effective_at_in_past_and_too_far(&self) {
        let mut tok = token();
        let now = U256::from(100u64);
        set_now(&mut tok, now);
        // effectiveAt == now is not in the future.
        let past = self.logic.update_ui_multiplier(&mut tok, ALICE, wad(), now, true).unwrap_err();
        assert_eq!(
            past,
            BasePrecompileError::revert(IB20Asset::EffectiveAtInPast { effectiveAt: now })
        );

        let too_far = U256::from(u64::MAX) + U256::ONE;
        let far =
            self.logic.update_ui_multiplier(&mut tok, ALICE, wad(), too_far, true).unwrap_err();
        assert_eq!(
            far,
            BasePrecompileError::revert(IB20Asset::EffectiveAtTooFar { effectiveAt: too_far })
        );
    }

    pub(super) fn update_ui_multiplier_reverts_on_live_overlap(&self) {
        let mut tok = token();
        let first_effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(2u64),
                first_effective_at,
                true,
            )
            .unwrap();
        let err = self
            .logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(3u64),
                U256::from(2_000u64),
                true,
            )
            .unwrap_err();
        assert_eq!(
            err,
            BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateExists {
                effectiveAt: first_effective_at,
            })
        );
    }

    pub(super) fn update_ui_multiplier_materializes_matured_pending(&self) {
        let mut tok = token();
        let first = wad() * U256::from(2u64);
        let first_effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, first, first_effective_at, true).unwrap();

        // After maturity, schedule a second: the matured first must fold into the current slot.
        let now = U256::from(150u64);
        set_now(&mut tok, now);
        assert_eq!(self.logic.multiplier(&tok).unwrap(), first, "first has matured");
        let second = wad() * U256::from(3u64);
        let second_effective_at = U256::from(300u64);
        self.logic
            .update_ui_multiplier(&mut tok, ALICE, second, second_effective_at, true)
            .unwrap();

        // `old` in the emitted event is the folded (matured) value, not the pre-fold WAD.
        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: first,
                newMultiplier: second,
                effectiveAtTimestamp: second_effective_at,
            }
            .encode_log_data()
        );
        // Slot 1 (current) now holds the folded matured multiplier and is still effective.
        assert_eq!(tok.accounting().multiplier().unwrap(), first);
        assert_eq!(self.logic.multiplier(&tok).unwrap(), first);
        // The second flips in on maturity.
        set_now(&mut tok, second_effective_at);
        assert_eq!(self.logic.multiplier(&tok).unwrap(), second);
    }

    pub(super) fn cancel_clears_pending_and_emits(&self) {
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        self.logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap();

        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdateCancelled {
                cancelledMultiplier: target,
                cancelledEffectiveAt: effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(self.logic.effective_at(&tok).unwrap(), U256::ZERO);
        // No-live-pending invariant.
        assert_eq!(
            self.logic.new_ui_multiplier(&tok).unwrap(),
            self.logic.ui_multiplier(&tok).unwrap()
        );
    }

    pub(super) fn cancel_reverts_without_live_pending(&self) {
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let none = self.logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
        assert_eq!(none, BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {}));

        // A matured pending is no longer "live", so cancel still reverts.
        self.logic
            .update_ui_multiplier(
                &mut tok,
                ALICE,
                wad() * U256::from(2u64),
                U256::from(100u64),
                true,
            )
            .unwrap();
        set_now(&mut tok, U256::from(100u64));
        let matured = self.logic.cancel_ui_multiplier_update(&mut tok, ALICE, true).unwrap_err();
        assert_eq!(
            matured,
            BasePrecompileError::revert(IB20Asset::UIMultiplierUpdateDoesNotExist {})
        );
    }

    pub(super) fn update_multiplier_emits_ui_event_at_now(&self) {
        let mut tok = token();
        let now = U256::from(42u64);
        let target = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        self.logic.update_multiplier(&mut tok, ALICE, target, true).unwrap();
        assert_eq!(
            last_event(&tok),
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: target,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        assert_eq!(self.logic.multiplier(&tok).unwrap(), target);
    }

    pub(super) fn update_multiplier_clears_live_pending_with_cancel_event(&self) {
        let mut tok = token();
        let pending = wad() * U256::from(2u64);
        let pending_effective_at = U256::from(1_000u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic
            .update_ui_multiplier(&mut tok, ALICE, pending, pending_effective_at, true)
            .unwrap();

        let now = U256::from(10u64);
        let instant = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        self.logic.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 3],
            IB20Asset::UIMultiplierUpdateCancelled {
                cancelledMultiplier: pending,
                cancelledEffectiveAt: pending_effective_at,
            }
            .encode_log_data()
        );
        assert_eq!(
            events[events.len() - 2],
            IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
        );
        assert_eq!(
            events[events.len() - 1],
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: wad(),
                newMultiplier: instant,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        assert_eq!(self.logic.effective_at(&tok).unwrap(), U256::ZERO);
        assert_eq!(self.logic.multiplier(&tok).unwrap(), instant);
    }

    pub(super) fn update_multiplier_clears_matured_pending_without_cancel_event(&self) {
        let mut tok = token();
        let matured = wad() * U256::from(2u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic
            .update_ui_multiplier(&mut tok, ALICE, matured, U256::from(100u64), true)
            .unwrap();

        let now = U256::from(150u64); // matured
        let instant = wad() * U256::from(5u64);
        set_now(&mut tok, now);
        self.logic.update_multiplier(&mut tok, ALICE, instant, true).unwrap();

        // MultiplierUpdated + UIMultiplierUpdated are emitted (no cancellation for a matured
        // pending, which folds into `old` silently); `old` is the matured effective value.
        let events = &tok.accounting().events;
        assert_eq!(
            events[events.len() - 2],
            IB20Asset::MultiplierUpdated { multiplier: instant }.encode_log_data()
        );
        assert_eq!(
            events[events.len() - 1],
            IB20Asset::UIMultiplierUpdated {
                oldMultiplier: matured,
                newMultiplier: instant,
                effectiveAtTimestamp: now,
            }
            .encode_log_data()
        );
        let cancelled_sig = IB20Asset::UIMultiplierUpdateCancelled::SIGNATURE_HASH;
        assert!(
            !tok.accounting().events.iter().any(|log| log.topics()[0] == cancelled_sig),
            "no cancellation event for a matured pending"
        );
        assert_eq!(self.logic.effective_at(&tok).unwrap(), U256::ZERO);
    }

    pub(super) fn update_multiplier_rejects_above_uint128(&self) {
        let mut tok = token();
        set_now(&mut tok, U256::from(1u64));
        let over = self
            .logic
            .update_multiplier(&mut tok, ADMIN, U256::from(u128::MAX) + U256::ONE, true)
            .unwrap_err();
        assert_eq!(over, BasePrecompileError::revert(IB20Asset::InvalidMultiplier {}));
    }

    pub(super) fn new_ui_multiplier_matured_mirrors_ui_multiplier_and_keeps_past_effective_at(
        &self,
    ) {
        let mut tok = token();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        let now = U256::from(150u64);
        set_now(&mut tok, now);
        assert_eq!(
            self.logic.new_ui_multiplier(&tok).unwrap(),
            self.logic.ui_multiplier(&tok).unwrap()
        );
        assert_eq!(self.logic.new_ui_multiplier(&tok).unwrap(), target);
        // A matured pending keeps its (now past) effectiveAt until a set/cancel materializes it.
        assert_eq!(self.logic.effective_at(&tok).unwrap(), effective_at);
    }

    pub(super) fn scaled_reads_use_effective_multiplier(&self) {
        let mut tok = token();
        tok.accounting_mut().set_balance(ALICE, U256::from(100u64)).unwrap();
        tok.accounting_mut().set_total_supply(U256::from(100u64)).unwrap();
        let target = wad() * U256::from(2u64);
        let effective_at = U256::from(100u64);
        set_now(&mut tok, U256::from(1u64));
        self.logic.update_ui_multiplier(&mut tok, ALICE, target, effective_at, true).unwrap();

        // Before maturity: 1:1.
        set_now(&mut tok, U256::from(50u64));
        assert_eq!(
            self.logic.to_scaled_balance(&tok, U256::from(10u64)).unwrap(),
            U256::from(10u64)
        );
        assert_eq!(self.logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(100u64));
        assert_eq!(self.logic.balance_of_ui(&tok, ALICE).unwrap(), U256::from(100u64));
        assert_eq!(self.logic.total_supply_ui(&tok).unwrap(), U256::from(100u64));

        // After maturity: doubled.
        set_now(&mut tok, U256::from(100u64));
        assert_eq!(
            self.logic.to_scaled_balance(&tok, U256::from(10u64)).unwrap(),
            U256::from(20u64)
        );
        assert_eq!(self.logic.to_raw_balance(&tok, U256::from(20u64)).unwrap(), U256::from(10u64));
        assert_eq!(self.logic.scaled_balance_of(&tok, ALICE).unwrap(), U256::from(200u64));
        assert_eq!(self.logic.balance_of_ui(&tok, ALICE).unwrap(), U256::from(200u64));
        assert_eq!(self.logic.total_supply_ui(&tok).unwrap(), U256::from(200u64));
    }
}

test_group!(
    asset_tests,
    transfer_reverts_on_zero_receiver,
    mint_privileged_increases_supply_and_balance,
    burn_requires_role_then_decreases_supply,
    pause_and_unpause_toggle_feature_bit,
    to_scaled_balance_one_to_one_multiplier,
    to_scaled_balance_two_to_one_multiplier,
    scaled_balance_of_derives_from_balance,
    to_scaled_balance_overflows_when_product_exceeds_u256_max,
    update_multiplier_rejects_zero,
    batch_mint_increases_balances,
    batch_mint_rejects_empty,
    batch_mint_rejects_length_mismatch,
    batch_mint_paused_gets_pause_error,
    update_extra_metadata_roundtrip_and_clear,
    update_extra_metadata_rejects_empty_key,
    begin_announce_marks_id_and_emits,
    begin_announce_rejects_reused_id,
    end_announce_emits_end_event,
    decimals_reads_storage,
);

test_group!(
    asset_v2_plus_tests,
    seize_reverts_on_zero_receiver,
    supports_interface_advertises_claimed_ids_only,
    paused_features_includes_seize,
    update_multiplier_persists_and_emits,
    multiplier_defaults_to_wad,
    multiplier_flips_lazily_at_effective_at_boundary,
    update_ui_multiplier_emits_event_and_records_pending,
    update_ui_multiplier_rejects_zero_and_above_uint128,
    update_ui_multiplier_rejects_effective_at_in_past_and_too_far,
    update_ui_multiplier_reverts_on_live_overlap,
    update_ui_multiplier_materializes_matured_pending,
    cancel_clears_pending_and_emits,
    cancel_reverts_without_live_pending,
    update_multiplier_emits_ui_event_at_now,
    update_multiplier_clears_live_pending_with_cancel_event,
    update_multiplier_clears_matured_pending_without_cancel_event,
    update_multiplier_rejects_above_uint128,
    new_ui_multiplier_matured_mirrors_ui_multiplier_and_keeps_past_effective_at,
    scaled_reads_use_effective_multiplier,
);
