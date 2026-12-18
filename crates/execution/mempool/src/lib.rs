#![doc = include_str!("../README.md")]

mod arena;
pub use arena::{AccountIdx, Arena, ArenaId, EntryId, LaneIdx};

mod condition;
pub use condition::{
    Condition, Conditional, Field, Form, Key, Op, Predicate, StorageSlot, Subject, SubjectKind,
    Test,
};

mod env;
pub use env::{Env, Prices, Ratio};

mod facts;
pub use facts::{
    Accounts, Budget, CONDITION_BYTES, Charge, Facts, FactsError, Fees, LaneKey,
    MAX_PREDICATE_CONDITIONS, MAX_RANK_TERM, ReplaySlot, Window,
};

mod checked;
pub use checked::{AccountState, Checked, CheckedError, CodeHash, Reads};

mod chain;
pub use chain::{Block, Change, Changes, Direction};

mod io;
pub use io::{
    Admission, Alert, ConditionSource, Effects, PoolRefusal, Removal, Removed, Status, Wait, Waits,
};

mod config;
pub use config::{BudgetLimits, Config};

mod order;
pub use order::{
    Band, Class, Order, OrderKey, Place, Standing, Stream, Terms, Walk, WalkDirection,
};

mod condition_index;
pub use condition_index::{ConditionIndex, ConditionRef, Group, KeyConditions, Refs, Thresholds};

mod pool;
pub use pool::{Account, Entry, Lane, LiveCharge, Pool, Ranked, TxInfo, Usage};

mod wake;
pub use wake::{Unmet, Wakeable};

mod admit;
pub use admit::{Newcomer, PoolRoom};

mod follow;

mod settle;

mod audit;
pub use audit::AuditError;
