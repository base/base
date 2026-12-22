# Proofs history schema

The RocksDB proofs store saves versioned trie branches and hashed state in separate column
families. It is independent of the main execution database.

| Column family | Contents |
| --- | --- |
| `AccountTrieHistory` | Account trie branches by path |
| `StorageTrieHistory` | Storage trie branches by hashed account and path |
| `HashedAccountHistory` | Account state by hashed address |
| `HashedStorageHistory` | Slot values by hashed account and hashed slot |
| `ProofWindow` | Initialization and retained block bounds |
| `BlockChangeSet` | State and trie keys changed by each block |

The four history families append a reverse-ordered block number to each encoded key.
This lets a seek find the newest version at or below the requested block. Values can
contain a tombstone to record deletion. See `rocksdb.rs` for the encodings.
