//! A FoundationDB client for the experimental KV state backend (feature `kv`): the dozen calls
//! of libfdb_c's C API it needs, bound by hand so the feature adds no crates. Linking needs
//! libfdb_c (the `foundationdb-clients` package, API version 730).
//!
//! The network thread starts once per process. One [`FdbTxn`] is one FoundationDB transaction:
//! every read in it sees one snapshot (one read version), reads issued together are in flight at
//! once, and its writes commit atomically, failing on a conflict with a concurrent commit.

use std::{
    ffi::{CStr, CString, c_char, c_int},
    sync::OnceLock,
};

use crate::{Kv, KvTxn};

/// The libfdb_c API version this binding is written against.
const API_VERSION: c_int = 730;

#[repr(C)]
struct FdbFuture {
    _opaque: [u8; 0],
}

#[repr(C)]
struct FdbDatabase {
    _opaque: [u8; 0],
}

#[repr(C)]
struct FdbTransaction {
    _opaque: [u8; 0],
}

#[link(name = "fdb_c")]
unsafe extern "C" {
    fn fdb_select_api_version_impl(runtime_version: c_int, header_version: c_int) -> c_int;
    fn fdb_get_error(code: c_int) -> *const c_char;
    fn fdb_setup_network() -> c_int;
    fn fdb_run_network() -> c_int;
    fn fdb_create_database(cluster_file_path: *const c_char, out_database: *mut *mut FdbDatabase) -> c_int;
    fn fdb_database_create_transaction(database: *mut FdbDatabase, out_transaction: *mut *mut FdbTransaction) -> c_int;
    fn fdb_transaction_destroy(transaction: *mut FdbTransaction);
    fn fdb_transaction_reset(transaction: *mut FdbTransaction);
    fn fdb_transaction_get(transaction: *mut FdbTransaction, key: *const u8, key_length: c_int, snapshot: c_int) -> *mut FdbFuture;
    fn fdb_transaction_set(transaction: *mut FdbTransaction, key: *const u8, key_length: c_int, value: *const u8, value_length: c_int);
    fn fdb_transaction_clear(transaction: *mut FdbTransaction, key: *const u8, key_length: c_int);
    fn fdb_transaction_clear_range(transaction: *mut FdbTransaction, begin: *const u8, begin_length: c_int, end: *const u8, end_length: c_int);
    fn fdb_transaction_commit(transaction: *mut FdbTransaction) -> *mut FdbFuture;
    fn fdb_future_block_until_ready(future: *mut FdbFuture) -> c_int;
    fn fdb_future_get_error(future: *mut FdbFuture) -> c_int;
    fn fdb_future_get_value(future: *mut FdbFuture, out_present: *mut c_int, out_value: *mut *const u8, out_length: *mut c_int) -> c_int;
    fn fdb_future_destroy(future: *mut FdbFuture);
}

fn check(code: c_int) -> Result<(), String> {
    if code == 0 {
        return Ok(());
    }
    // SAFETY: fdb_get_error returns a static NUL-terminated string for any code.
    let message = unsafe { CStr::from_ptr(fdb_get_error(code)) };
    Err(format!("foundationdb error {code}: {}", message.to_string_lossy()))
}

fn len(bytes: &[u8]) -> c_int {
    c_int::try_from(bytes.len()).expect("keys and values are far below 2 GiB")
}

/// A future's result: waits for it, then hands it to `read` before destroying it.
fn wait<T>(future: *mut FdbFuture, read: impl FnOnce(*mut FdbFuture) -> Result<T, String>) -> Result<T, String> {
    assert!(!future.is_null(), "libfdb_c returned no future");
    // SAFETY: `future` came from libfdb_c and is destroyed exactly once, here.
    let result = unsafe { check(fdb_future_block_until_ready(future)).and_then(|()| check(fdb_future_get_error(future))) }
        .and_then(|()| read(future));
    // SAFETY: as above.
    unsafe { fdb_future_destroy(future) };
    result
}

/// A FoundationDB database handle.
#[derive(Debug)]
pub struct Fdb {
    database: *mut FdbDatabase,
}

// SAFETY: libfdb_c database handles are thread-safe.
unsafe impl Send for Fdb {}
// SAFETY: as above.
unsafe impl Sync for Fdb {}

impl Fdb {
    /// Connects to the cluster named by `cluster_file`, starting the client network once.
    pub fn open(cluster_file: &str) -> Result<Self, String> {
        static NETWORK: OnceLock<Result<(), String>> = OnceLock::new();
        NETWORK
            .get_or_init(|| {
                // SAFETY: called once per process, before any other libfdb_c call.
                unsafe { check(fdb_select_api_version_impl(API_VERSION, API_VERSION))? };
                // SAFETY: as above, after the API version.
                unsafe { check(fdb_setup_network())? };
                std::thread::Builder::new()
                    .name("fdb-network".into())
                    // SAFETY: the network runs on this one thread for the life of the process.
                    .spawn(|| unsafe { check(fdb_run_network()).expect("foundationdb network") })
                    .map_err(|error| error.to_string())?;
                Ok(())
            })
            .clone()?;
        let path = CString::new(cluster_file).map_err(|error| error.to_string())?;
        let mut database = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and `database` receives the handle.
        unsafe { check(fdb_create_database(path.as_ptr(), &mut database))? };
        Ok(Self { database })
    }
}

impl Kv for Fdb {
    fn begin(&self) -> Result<Box<dyn KvTxn + '_>, String> {
        let mut transaction = std::ptr::null_mut();
        // SAFETY: the database handle is live for `self`'s lifetime.
        unsafe { check(fdb_database_create_transaction(self.database, &mut transaction))? };
        Ok(Box::new(FdbTxn { transaction, written: false }))
    }
}

/// One FoundationDB transaction.
#[derive(Debug)]
pub struct FdbTxn {
    transaction: *mut FdbTransaction,
    /// Whether a write was made (a reset would drop it).
    written: bool,
}

/// `transaction_too_old`: the transaction's read version is more than 5 s old.
const TRANSACTION_TOO_OLD: &str = "foundationdb error 1007:";

impl Drop for FdbTxn {
    fn drop(&mut self) {
        // SAFETY: created by fdb_database_create_transaction and destroyed only here.
        unsafe { fdb_transaction_destroy(self.transaction) };
    }
}

impl KvTxn for FdbTxn {
    fn get_many(&mut self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String> {
        match self.get_once(keys) {
            // A block whose reads outlast FoundationDB's 5 s read window reads on at a new read
            // version. With one writer the state it reads has not changed; the commit's head
            // check still fails if another writer moved it.
            Err(error) if error.starts_with(TRANSACTION_TOO_OLD) && !self.written => {
                eprintln!("tiger kv: renewing the read version ({error})");
                // SAFETY: the transaction is live; a reset drops only its (empty) state.
                unsafe { fdb_transaction_reset(self.transaction) };
                self.get_once(keys)
            }
            result => result,
        }
    }

    fn set(&mut self, key: &[u8], value: &[u8]) {
        self.written = true;
        // SAFETY: libfdb_c copies the key and value.
        unsafe { fdb_transaction_set(self.transaction, key.as_ptr(), len(key), value.as_ptr(), len(value)) };
    }

    fn clear(&mut self, key: &[u8]) {
        self.written = true;
        // SAFETY: libfdb_c copies the key.
        unsafe { fdb_transaction_clear(self.transaction, key.as_ptr(), len(key)) };
    }

    fn clear_prefix(&mut self, prefix: &[u8]) {
        self.written = true;
        self.clear_range(prefix);
    }

    fn commit(self: Box<Self>) -> Result<(), String> {
        // SAFETY: the transaction is live until `self` drops after the commit completes.
        wait(unsafe { fdb_transaction_commit(self.transaction) }, |_| Ok(()))
    }
}

impl FdbTxn {
    fn get_once(&mut self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, String> {
        // Every read is issued before any is awaited, so they are in flight together.
        let futures: Vec<_> = keys
            .iter()
            // SAFETY: the key outlives the call (libfdb_c copies it).
            .map(|key| unsafe { fdb_transaction_get(self.transaction, key.as_ptr(), len(key), 0) })
            .collect();
        let mut values = Vec::with_capacity(keys.len());
        let mut first_error = None;
        for future in futures {
            let value = wait(future, |future| {
                let (mut present, mut value, mut length) = (0, std::ptr::null(), 0);
                // SAFETY: the future is ready and holds a value result.
                unsafe { check(fdb_future_get_value(future, &mut present, &mut value, &mut length))? };
                Ok((present != 0).then(|| {
                    // SAFETY: libfdb_c owns `length` bytes at `value` until the future is destroyed.
                    unsafe { std::slice::from_raw_parts(value, length as usize) }.to_vec()
                }))
            });
            match value {
                Ok(value) => values.push(value),
                Err(error) => {
                    first_error.get_or_insert(error);
                    values.push(None);
                }
            }
        }
        first_error.map_or(Ok(values), Err)
    }

    fn clear_range(&mut self, prefix: &[u8]) {
        // The first key after every key that starts with `prefix`.
        let mut end = prefix.to_vec();
        while end.last() == Some(&0xff) {
            end.pop();
        }
        *end.last_mut().expect("a prefix with a byte below 0xff") += 1;
        // SAFETY: libfdb_c copies both keys.
        unsafe { fdb_transaction_clear_range(self.transaction, prefix.as_ptr(), len(prefix), end.as_ptr(), len(&end)) };
    }
}
