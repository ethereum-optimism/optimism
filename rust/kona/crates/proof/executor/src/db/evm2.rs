//! The [`TrieDB`] as the backing database of an [`evm2`] EVM.

use super::TrieDB;
use crate::{TrieDBError, TrieDBProvider};
use ::evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, Database},
    interpreter::Word,
};
use alloc::string::ToString;
use alloy_primitives::{Address, B256};
use kona_mpt::TrieHinter;

/// Reads through the [`revm::Database`] implementation, so that both EVMs open the same trie
/// paths and cache the same storage roots. The hints can differ: no storage root is cached for an
/// account that the trie does not hold, so each slot read of such an account repeats the account
/// lookup and its account proof hint.
impl<F, H> Database for TrieDB<F, H>
where
    F: TrieDBProvider,
    H: TrieHinter,
{
    type Error = TrieDBError;

    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(revm::Database::basic(self, *address)?
            .map(|info| AccountInfo::new(info.balance, info.nonce, info.code_hash, None)))
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        self.fetcher
            .bytecode_by_hash(*code_hash)
            .map(Bytecode::from_stored)
            .map_err(|e| TrieDBError::Provider(e.to_string()))
    }

    fn get_storage(&mut self, address: &Address, key: &Word) -> Result<Word, Self::Error> {
        // An evm2 EVM can read a slot of an account that it has not loaded, and the storage root
        // of an account is only known once the account is loaded.
        if !self.storage_roots.contains_key(address) {
            revm::Database::basic(self, *address)?;
        }
        revm::Database::storage(self, *address, *key)
    }

    fn get_block_hash(&mut self, number: &Word) -> Result<B256, Self::Error> {
        revm::Database::block_hash(self, number.saturating_to())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{rc::Rc, string::String};
    use alloy_consensus::{Header, Sealable};
    use alloy_primitives::{Bytes, U256};
    use core::cell::RefCell;
    use kona_mpt::{NoopTrieHinter, TrieNode, TrieProvider};
    use revm::{
        database::{AccountStatus, BundleAccount, BundleState, states::StorageSlot},
        primitives::HashMap,
    };

    /// Serves the trie nodes that a test puts into it.
    #[derive(Clone, Debug, Default)]
    struct Nodes(Rc<RefCell<HashMap<B256, TrieNode>>>);

    impl TrieProvider for Nodes {
        type Error = String;

        fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, Self::Error> {
            self.0.borrow().get(&key).cloned().ok_or_else(|| "unknown trie node".to_string())
        }
    }

    impl TrieDBProvider for Nodes {
        fn bytecode_by_hash(&self, _: B256) -> Result<Bytes, Self::Error> {
            Err("unknown code".to_string())
        }

        fn header_by_hash(&self, _: B256) -> Result<Header, Self::Error> {
            Err("unknown header".to_string())
        }
    }

    /// An EVM reads the slots of the `L1Block` contract without loading the account, and the
    /// storage root of an account is only known once the account is loaded.
    #[test]
    fn storage_is_read_without_loading_the_account() {
        let address = Address::repeat_byte(0x15);
        let (slot, value) = (U256::from(7), U256::from(9));
        let nodes = Nodes::default();
        let mut db = TrieDB::new(Header::default().seal_slow(), nodes.clone(), NoopTrieHinter);
        let account = BundleAccount::new(
            None,
            Some(revm::state::AccountInfo { nonce: 1, ..Default::default() }),
            HashMap::from_iter([(slot, StorageSlot::new_changed(U256::ZERO, value))]),
            AccountStatus::InMemoryChange,
        );
        db.state_root(&BundleState {
            state: HashMap::from_iter([(address, account)]),
            ..Default::default()
        })
        .unwrap();
        // The database forgets the storage of the account, as one that starts from the state of
        // a parent block has not seen it.
        let storage_root = db.storage_roots.remove(&address).unwrap();
        nodes.0.borrow_mut().insert(storage_root.blind(), storage_root);

        assert_eq!(Database::get_storage(&mut db, &address, &slot).unwrap(), value);
        assert_eq!(Database::get_storage(&mut db, &Address::ZERO, &slot).unwrap(), U256::ZERO);
    }
}
