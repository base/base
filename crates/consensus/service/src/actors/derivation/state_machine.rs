use base_protocol::{AttributesWithParent, L2BlockInfo};
use derive_more::PartialEq;
use thiserror::Error;

/// The possible states of the [`DerivationStateMachine`] implemented by the
/// [`crate::DerivationActor`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DerivationState {
    /// The [`crate::DerivationActor`] is waiting for notification that the EL sync has completed
    /// before it can start derivation.
    AwaitingELSyncCompletion,
    /// An engine reset is pending and EL sync has not yet completed.
    AwaitingSignalAndELSync,
    /// The [`crate::DerivationActor`] is idle awaiting data.
    AwaitingL1Data,
    /// [`base_protocol::AttributesWithParent`] were sent to the [`crate::EngineActor`], and the
    /// [`crate::DerivationActor`] is waiting for confirmation that they were processed into a safe
    /// head.
    AwaitingSafeHeadConfirmation,
    /// A reorg or some other inconsistency was detected, necessitating a [`base_consensus_derive::Signal`] to
    /// be processed before continuing derivation.
    AwaitingSignal,
    /// After receiving a [`base_consensus_derive::Signal`], we need an update of L1 data or a new engine
    /// safe head to start deriving again. This represents the state waiting for one of the two.
    AwaitingUpdateAfterSignal,
    /// The [`crate::DerivationActor`] is actively attempting derivation.
    Deriving,
}

/// The possible updates of the [`DerivationStateMachine`] implemented by the
/// [`crate::DerivationActor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DerivationStateUpdate {
    /// The initial EL sync has completed along with the current safe head, allowing derivation to
    /// start.
    ELSyncCompleted(Box<L2BlockInfo>),
    /// More L1 data has become available to process.
    L1DataReceived,
    /// Further derivation is not possible without additional L1 data becoming available.
    MoreDataNeeded,
    /// Derivation has produced new [`base_protocol::AttributesWithParent`].
    NewAttributesDerived(Box<AttributesWithParent>),
    /// The EL has confirmed the derived [`base_protocol::AttributesWithParent`] as the new safe
    /// head.
    NewAttributesConfirmed(Box<L2BlockInfo>),
    /// A [`base_consensus_derive::Signal`] is necessary to update the derivation pipeline in order to
    /// continue.
    SignalNeeded,
    /// A [`base_consensus_derive::Signal`] has been received and processed.
    SignalProcessed,
}

/// An error processing a [`DerivationStateMachine`] state transition.
#[derive(Debug, Error)]
pub enum DerivationStateTransitionError {
    /// An invalid state transition was attempted.
    #[error("Invalid state transition, starting state: {state:?}, state_update: {update:?}.")]
    InvalidTransition {
        /// The [`DerivationState`] from which an invalid transition was attempted.
        state: DerivationState,
        /// The [`DerivationStateUpdate`] that is invalid from the [`DerivationState`].
        update: DerivationStateUpdate,
    },
}

// Details all valid state transitions.
fn transition(
    state: &DerivationState,
    update: &DerivationStateUpdate,
) -> Result<DerivationState, DerivationStateTransitionError> {
    // The engine can initiate a reset independently of the derivation loop.
    if matches!(update, DerivationStateUpdate::SignalNeeded) {
        return Ok(match state {
            DerivationState::AwaitingELSyncCompletion
            | DerivationState::AwaitingSignalAndELSync => DerivationState::AwaitingSignalAndELSync,
            _ => DerivationState::AwaitingSignal,
        });
    }
    match state {
        DerivationState::AwaitingSignalAndELSync => match update {
            DerivationStateUpdate::ELSyncCompleted(_) => Ok(DerivationState::AwaitingSignal),
            DerivationStateUpdate::SignalProcessed => Ok(DerivationState::AwaitingELSyncCompletion),
            DerivationStateUpdate::L1DataReceived => Ok(DerivationState::AwaitingSignalAndELSync),
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::AwaitingELSyncCompletion => match update {
            DerivationStateUpdate::ELSyncCompleted(_) => Ok(DerivationState::Deriving),
            DerivationStateUpdate::NewAttributesConfirmed(_)
            | DerivationStateUpdate::SignalProcessed
            | DerivationStateUpdate::L1DataReceived => {
                Ok(DerivationState::AwaitingELSyncCompletion)
            }
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::AwaitingL1Data => match update {
            // The engine can consolidate in-flight attributes after a reset reached EOF.
            DerivationStateUpdate::L1DataReceived
            | DerivationStateUpdate::NewAttributesConfirmed(_) => Ok(DerivationState::Deriving),
            DerivationStateUpdate::SignalProcessed => {
                Ok(DerivationState::AwaitingUpdateAfterSignal)
            }
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::AwaitingSafeHeadConfirmation => match update {
            DerivationStateUpdate::NewAttributesConfirmed(_) => Ok(DerivationState::Deriving),
            DerivationStateUpdate::SignalProcessed => {
                Ok(DerivationState::AwaitingUpdateAfterSignal)
            }
            DerivationStateUpdate::L1DataReceived => {
                Ok(DerivationState::AwaitingSafeHeadConfirmation)
            }
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::AwaitingSignal => match update {
            DerivationStateUpdate::SignalProcessed => {
                Ok(DerivationState::AwaitingUpdateAfterSignal)
            }
            DerivationStateUpdate::L1DataReceived
            | DerivationStateUpdate::ELSyncCompleted(_)
            | DerivationStateUpdate::MoreDataNeeded => Ok(DerivationState::AwaitingSignal),
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::AwaitingUpdateAfterSignal => match update {
            DerivationStateUpdate::L1DataReceived
            | DerivationStateUpdate::NewAttributesConfirmed(_) => Ok(DerivationState::Deriving),
            DerivationStateUpdate::SignalProcessed => {
                Ok(DerivationState::AwaitingUpdateAfterSignal)
            }
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
        DerivationState::Deriving => match update {
            DerivationStateUpdate::NewAttributesDerived(_) => {
                Ok(DerivationState::AwaitingSafeHeadConfirmation)
            }
            DerivationStateUpdate::MoreDataNeeded => Ok(DerivationState::AwaitingL1Data),
            _ => Err(DerivationStateTransitionError::InvalidTransition {
                state: *state,
                update: update.clone(),
            }),
        },
    }
}

/// The state machine that controls the state of the [`crate::DerivationActor`].
/// This machine enforces the following conditions:
///
/// ## General prerequisites:
/// 1. Derivation may not occur until EL sync has completed
/// 2. Derivation may not happen until the Engine L2 safe head is known
///
/// ## Derive -> Message EL -> Receive confirmation
/// When new [`base_protocol::AttributesWithParent`] are derived, they must be sent to the EL,
/// and the EL must confirm them by creating a new L2 safe head from them prior to further
/// derivation. There will be at most one [`base_protocol::AttributesWithParent`] awaiting
/// confirmation at any given time.
///
/// ## Signal handling
/// Certain conditions require a [`base_consensus_derive::Signal`] to be processed by the
/// [`base_consensus_derive::Pipeline`], updating derivation state before continuing derivation. This struct
/// allows a caller to register that it is waiting on a signal as well as mark that it was
/// processed.
#[derive(Debug)]
pub struct DerivationStateMachine {
    /// The last safe head confirmed by the engine, which is the base of the current derivation
    pub confirmed_safe_head: L2BlockInfo,
    /// The derivation state.
    pub state: DerivationState,
}

impl Default for DerivationStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl DerivationStateMachine {
    /// Constructs a new [`DerivationStateMachine`].
    fn new() -> Self {
        Self {
            confirmed_safe_head: L2BlockInfo::default(),
            state: DerivationState::AwaitingELSyncCompletion,
        }
    }

    /// Gets the current [`DerivationState`] of the state machine.
    pub const fn current_state(&self) -> DerivationState {
        self.state
    }

    /// Gets the last [`L2BlockInfo`] confirmed by the engine.
    pub const fn last_confirmed_safe_head(&self) -> L2BlockInfo {
        self.confirmed_safe_head
    }

    /// Applies the provided  [`DerivationStateUpdate`], returning an
    /// [`DerivationStateTransitionError`] if the state transition was invalid.
    pub fn update(
        &mut self,
        state_update: &DerivationStateUpdate,
    ) -> Result<(), DerivationStateTransitionError> {
        debug!(target: "derivation", state=?self.state, ?state_update, "Executing derivation state update.");
        self.state = transition(&self.state, state_update)?;

        // Sync completion can lift the sync gate without validating a pending reset head.
        if self.state != DerivationState::AwaitingSignal
            && let DerivationStateUpdate::NewAttributesConfirmed(safe_head)
            | DerivationStateUpdate::ELSyncCompleted(safe_head) = state_update
        {
            self.confirmed_safe_head = **safe_head;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloy_eips::BlockNumHash;
    use alloy_primitives::{BlockHash, b256};
    use base_common_rpc_types_engine::BasePayloadAttributes;
    use base_protocol::{AttributesWithParent, BlockInfo};
    use rstest::rstest;

    use super::{
        DerivationState::*, DerivationStateMachine, DerivationStateTransitionError,
        DerivationStateUpdate::*, L2BlockInfo, transition,
    };

    /// Creates a dummy `L2BlockInfo` for testing
    fn dummy_l2_block_info() -> L2BlockInfo {
        L2BlockInfo {
            block_info: BlockInfo {
                hash: b256!("0000000000000000000000000000000000000000000000000000000000000001"),
                number: 1,
                parent_hash: BlockHash::default(),
                timestamp: 0,
            },
            l1_origin: BlockNumHash { hash: BlockHash::default(), number: 0 },
            seq_num: 0,
        }
    }

    /// Creates a dummy `AttributesWithParent` for testing
    fn dummy_base_attributes() -> AttributesWithParent {
        AttributesWithParent {
            attributes: BasePayloadAttributes::default(),
            parent: dummy_l2_block_info(),
            derived_from: None,
            is_last_in_span: false,
        }
    }

    // This is just here to shrink the #[case(...)] statements below for readability.
    fn attrs() -> Box<AttributesWithParent> {
        Box::new(dummy_base_attributes())
    }

    // This is just here to shrink the #[case(...)] statements below for readability.
    fn block() -> Box<L2BlockInfo> {
        Box::new(dummy_l2_block_info())
    }

    #[rstest]
    // AwaitingELSyncCompletion valid transitions
    #[case(AwaitingELSyncCompletion, ELSyncCompleted(block()), Deriving)]
    #[case(AwaitingELSyncCompletion, NewAttributesConfirmed(block()), AwaitingELSyncCompletion)]
    #[case(AwaitingELSyncCompletion, SignalProcessed, AwaitingELSyncCompletion)]
    #[case(AwaitingELSyncCompletion, L1DataReceived, AwaitingELSyncCompletion)]
    #[case(AwaitingELSyncCompletion, SignalNeeded, AwaitingSignalAndELSync)]
    #[case(AwaitingSignalAndELSync, SignalNeeded, AwaitingSignalAndELSync)]
    #[case(AwaitingSignalAndELSync, L1DataReceived, AwaitingSignalAndELSync)]
    #[case(AwaitingSignalAndELSync, SignalProcessed, AwaitingELSyncCompletion)]
    #[case(AwaitingSignalAndELSync, ELSyncCompleted(block()), AwaitingSignal)]
    #[case(AwaitingL1Data, SignalNeeded, AwaitingSignal)]
    #[case(AwaitingSafeHeadConfirmation, SignalNeeded, AwaitingSignal)]
    #[case(AwaitingSignal, SignalNeeded, AwaitingSignal)]
    #[case(AwaitingUpdateAfterSignal, SignalNeeded, AwaitingSignal)]
    // AwaitingL1Data valid transitions
    #[case(AwaitingL1Data, L1DataReceived, Deriving)]
    #[case(AwaitingL1Data, NewAttributesConfirmed(block()), Deriving)]
    #[case(AwaitingL1Data, SignalProcessed, AwaitingUpdateAfterSignal)]
    // AwaitingSafeHeadConfirmation valid transitions
    #[case(AwaitingSafeHeadConfirmation, NewAttributesConfirmed(block()), Deriving)]
    #[case(AwaitingSafeHeadConfirmation, SignalProcessed, AwaitingUpdateAfterSignal)]
    #[case(AwaitingSafeHeadConfirmation, L1DataReceived, AwaitingSafeHeadConfirmation)]
    // AwaitingSignal valid transitions
    #[case(AwaitingSignal, SignalProcessed, AwaitingUpdateAfterSignal)]
    #[case(AwaitingSignal, L1DataReceived, AwaitingSignal)]
    #[case(AwaitingSignal, ELSyncCompleted(block()), AwaitingSignal)]
    #[case(AwaitingSignal, MoreDataNeeded, AwaitingSignal)]
    // AwaitingUpdateAfterSignal valid transitions
    #[case(AwaitingUpdateAfterSignal, L1DataReceived, Deriving)]
    #[case(AwaitingUpdateAfterSignal, NewAttributesConfirmed(block()), Deriving)]
    #[case(AwaitingUpdateAfterSignal, SignalProcessed, AwaitingUpdateAfterSignal)]
    // Deriving valid transitions
    #[case(Deriving, NewAttributesDerived(attrs()), AwaitingSafeHeadConfirmation)]
    #[case(Deriving, SignalNeeded, AwaitingSignal)]
    #[case(Deriving, MoreDataNeeded, AwaitingL1Data)]
    fn test_valid_transitions(
        #[case] state: super::DerivationState,
        #[case] update: super::DerivationStateUpdate,
        #[case] expected_state: super::DerivationState,
    ) {
        let result = transition(&state, &update);
        assert!(result.is_ok(), "Expected valid transition from {state:?} with {update:?}");
        assert_eq!(
            result.unwrap(),
            expected_state,
            "Transition from {state:?} with {update:?} should result in {expected_state:?}"
        );
    }

    #[rstest]
    // AwaitingELSyncCompletion invalid transitions
    #[case(AwaitingELSyncCompletion, MoreDataNeeded)]
    #[case(AwaitingELSyncCompletion, NewAttributesDerived(attrs()))]
    #[case(AwaitingSignalAndELSync, MoreDataNeeded)]
    #[case(AwaitingSignalAndELSync, NewAttributesDerived(attrs()))]
    #[case(AwaitingSignalAndELSync, NewAttributesConfirmed(block()))]
    // AwaitingL1Data invalid transitions
    #[case(AwaitingL1Data, ELSyncCompleted(block()))]
    #[case(AwaitingL1Data, MoreDataNeeded)]
    #[case(AwaitingL1Data, NewAttributesDerived(attrs()))]
    // AwaitingSafeHeadConfirmation invalid transitions
    #[case(AwaitingSafeHeadConfirmation, ELSyncCompleted(block()))]
    #[case(AwaitingSafeHeadConfirmation, MoreDataNeeded)]
    #[case(AwaitingSafeHeadConfirmation, NewAttributesDerived(attrs()))]
    // AwaitingSignal invalid transitions
    #[case(AwaitingSignal, NewAttributesDerived(attrs()))]
    #[case(AwaitingSignal, NewAttributesConfirmed(block()))]
    // AwaitingUpdateAfterSignal invalid transitions
    #[case(AwaitingUpdateAfterSignal, ELSyncCompleted(block()))]
    #[case(AwaitingUpdateAfterSignal, MoreDataNeeded)]
    #[case(AwaitingUpdateAfterSignal, NewAttributesDerived(attrs()))]
    // Deriving invalid transitions
    #[case(Deriving, ELSyncCompleted(block()))]
    #[case(Deriving, L1DataReceived)]
    #[case(Deriving, NewAttributesConfirmed(block()))]
    #[case(Deriving, SignalProcessed)]
    fn test_invalid_transitions(
        #[case] state: super::DerivationState,
        #[case] update: super::DerivationStateUpdate,
    ) {
        let result = transition(&state, &update);
        assert!(result.is_err(), "Expected invalid transition from {state:?} with {update:?}");
        match result.unwrap_err() {
            DerivationStateTransitionError::InvalidTransition {
                state: err_state,
                update: err_update,
            } => {
                assert_eq!(err_state, state);
                assert_eq!(err_update, update);
            }
        }
    }

    #[test]
    fn test_state_machine_initial_state() {
        let machine = DerivationStateMachine::new();
        assert_eq!(machine.current_state(), AwaitingELSyncCompletion);
        assert_eq!(machine.last_confirmed_safe_head(), L2BlockInfo::default());
    }

    #[test]
    fn sync_completion_does_not_adopt_a_pending_reset_head() {
        let mut machine = DerivationStateMachine::new();
        machine.update(&NewAttributesConfirmed(block())).unwrap();
        let confirmed = machine.last_confirmed_safe_head();
        machine.update(&SignalNeeded).unwrap();
        machine.update(&ELSyncCompleted(Box::default())).unwrap();
        assert_eq!(machine.current_state(), AwaitingSignal);
        assert_eq!(machine.last_confirmed_safe_head(), confirmed);
    }

    #[test]
    fn test_state_machine_sync_completed_safe_head_update() {
        let mut machine = DerivationStateMachine::new();
        let safe_head = dummy_l2_block_info();

        machine.update(&ELSyncCompleted(Box::new(safe_head))).unwrap();

        assert_eq!(machine.current_state(), Deriving);
        assert_eq!(machine.last_confirmed_safe_head(), safe_head);
    }

    #[test]
    fn test_state_machine_update_preserves_confirmed_safe_head() {
        let mut machine = DerivationStateMachine::new();
        let first_safe_head = dummy_l2_block_info();

        machine.update(&ELSyncCompleted(Box::new(first_safe_head))).unwrap();

        // Transition to AwaitingL1Data
        machine.update(&MoreDataNeeded).unwrap();

        // Receive L1 data and go back to Deriving
        machine.update(&L1DataReceived).unwrap();

        // Safe head should still be the first one
        assert_eq!(machine.last_confirmed_safe_head(), first_safe_head);
    }

    #[test]
    fn test_state_machine_updates_safe_head_on_confirmation() {
        let mut machine = DerivationStateMachine::new();
        let initial_safe_head = dummy_l2_block_info();

        machine.update(&ELSyncCompleted(Box::new(initial_safe_head))).unwrap();

        // Derive new attributes
        machine.update(&NewAttributesDerived(Box::new(dummy_base_attributes()))).unwrap();

        let new_safe_head = L2BlockInfo {
            block_info: BlockInfo {
                hash: b256!("0000000000000000000000000000000000000000000000000000000000000002"),
                number: 2,
                parent_hash: initial_safe_head.block_info.hash,
                timestamp: 1,
            },
            l1_origin: BlockNumHash { hash: BlockHash::default(), number: 0 },
            seq_num: 0,
        };

        // Confirm new attributes
        machine.update(&NewAttributesConfirmed(Box::new(new_safe_head))).unwrap();

        assert_eq!(machine.current_state(), Deriving);
        assert_eq!(machine.last_confirmed_safe_head(), new_safe_head);
    }

    #[test]
    fn test_state_machine_invalid_transition_error() {
        let mut machine = DerivationStateMachine::new();

        let result = machine.update(&MoreDataNeeded);
        assert!(result.is_err());

        match result.unwrap_err() {
            DerivationStateTransitionError::InvalidTransition { state, update } => {
                assert_eq!(state, AwaitingELSyncCompletion);
                assert!(matches!(update, MoreDataNeeded));
            }
        }
    }
}
