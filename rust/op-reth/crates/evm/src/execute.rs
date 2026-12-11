//! Optimism block execution strategy.

/// Helper type with backwards compatible methods to obtain executor providers.
pub type OpExecutorProvider = crate::OpEvmConfig;

#[cfg(test)]
mod tests {
    use crate::OpEvmConfig;
    use alloc::sync::Arc;
    use alloy_consensus::{Block, BlockBody, Eip658Value, Header, SignableTransaction, TxEip1559};
    use alloy_primitives::{Address, Signature, U256, address, b256};
    use evm2::evm::{AccountInfo, InMemoryDB};
    use op_alloy_consensus::TxDeposit;
    use op_evm2::constants::L1_BLOCK_CONTRACT;
    use reth_chainspec::MIN_TRANSACTION_GAS;
    use reth_evm::execute::{BasicBlockExecutor, BlockExecutionOutput, Executor};
    use reth_optimism_chainspec::{OP_DEV, OpChainSpec, OpChainSpecBuilder};
    use reth_optimism_primitives::{OpReceipt, OpTransactionSigned};
    use reth_primitives_traits::RecoveredBlock;
    use std::str::FromStr;

    fn create_op_state_provider() -> InMemoryDB {
        let mut db = InMemoryDB::default();

        db.insert_account_info(
            &L1_BLOCK_CONTRACT,
            AccountInfo { balance: U256::ZERO, nonce: 1, ..AccountInfo::empty() },
        );

        for (slot, value) in [
            // base fee
            (1, U256::from(1000000000)),
            // l1 fee overhead
            (5, U256::from(188)),
            // l1 fee scalar
            (6, U256::from(684000)),
            // l1 fee scalars post ecotone
            (
                3,
                U256::from_str(
                    "0x0000000000000000000000000000000000001db0000d27300000000000000005",
                )
                .unwrap(),
            ),
        ] {
            db.insert_account_storage(&L1_BLOCK_CONTRACT, &U256::from(slot), &value);
        }

        db
    }

    fn insert_account(db: &mut InMemoryDB, address: Address, balance: U256) {
        db.insert_account_info(&address, AccountInfo { balance, ..AccountInfo::empty() });
    }

    fn evm_config(chain_spec: Arc<OpChainSpec>) -> OpEvmConfig {
        OpEvmConfig::optimism(chain_spec)
    }

    /// Executes `transactions` (with their recovered `senders`) in a block with `header` on
    /// `db`.
    fn execute_block(
        chain_spec: Arc<OpChainSpec>,
        db: &InMemoryDB,
        header: Header,
        transactions: Vec<OpTransactionSigned>,
        senders: Vec<Address>,
    ) -> BlockExecutionOutput<OpReceipt> {
        let provider = evm_config(chain_spec);
        let executor = BasicBlockExecutor::new(provider, db.clone());

        executor
            .execute(&RecoveredBlock::new_unhashed(
                Block { header, body: BlockBody { transactions, ..Default::default() } },
                senders,
            ))
            .expect("block execution should succeed")
    }

    #[test]
    fn op_deposit_fields_pre_canyon() {
        let header = Header {
            timestamp: 1,
            number: 1,
            gas_limit: 1_000_000,
            gas_used: 42_000,
            receipts_root: b256!(
                "0x83465d1e7d01578c0d609be33570f91242f013e9e295b0879905346abbd63731"
            ),
            ..Default::default()
        };

        let mut db = create_op_state_provider();

        let addr = Address::ZERO;
        insert_account(&mut db, addr, U256::MAX);

        let chain_spec =
            Arc::new(OpChainSpecBuilder::optimism_mainnet().regolith_activated().build());

        let tx: OpTransactionSigned = TxEip1559 {
            chain_id: chain_spec.chain.id(),
            nonce: 0,
            gas_limit: MIN_TRANSACTION_GAS,
            to: addr.into(),
            ..Default::default()
        }
        .into_signed(Signature::test_signature())
        .into();

        let tx_deposit: OpTransactionSigned = TxDeposit {
            from: addr,
            to: addr.into(),
            gas_limit: MIN_TRANSACTION_GAS,
            ..Default::default()
        }
        .into();

        // Attempt to execute a block with one deposit and one non-deposit transaction
        let output = execute_block(chain_spec, &db, header, vec![tx, tx_deposit], vec![addr, addr]);

        let receipts = &output.receipts;
        let tx_receipt = &receipts[0];
        let deposit_receipt = &receipts[1];

        assert!(!matches!(tx_receipt, OpReceipt::Deposit(_)));
        // deposit_nonce is present only in deposit transactions
        let OpReceipt::Deposit(deposit_receipt) = deposit_receipt else {
            panic!("expected deposit")
        };
        assert!(deposit_receipt.deposit_nonce.is_some());
        // deposit_receipt_version is not present in pre canyon transactions
        assert!(deposit_receipt.deposit_receipt_version.is_none());
    }

    #[test]
    fn op_deposit_fields_post_canyon() {
        // ensure_create2_deployer will fail if timestamp is set to less than 2
        let header = Header {
            timestamp: 2,
            number: 1,
            gas_limit: 1_000_000,
            gas_used: 42_000,
            receipts_root: b256!(
                "0xfffc85c4004fd03c7bfbe5491fae98a7473126c099ac11e8286fd0013f15f908"
            ),
            ..Default::default()
        };

        let mut db = create_op_state_provider();
        let addr = Address::ZERO;
        insert_account(&mut db, addr, U256::MAX);

        let chain_spec =
            Arc::new(OpChainSpecBuilder::optimism_mainnet().canyon_activated().build());

        let tx: OpTransactionSigned = TxEip1559 {
            chain_id: chain_spec.chain.id(),
            nonce: 0,
            gas_limit: MIN_TRANSACTION_GAS,
            to: addr.into(),
            ..Default::default()
        }
        .into_signed(Signature::test_signature())
        .into();

        let tx_deposit: OpTransactionSigned = TxDeposit {
            from: addr,
            to: addr.into(),
            gas_limit: MIN_TRANSACTION_GAS,
            ..Default::default()
        }
        .into();

        // attempt to execute an empty block with parent beacon block root, this should not fail
        let output = execute_block(chain_spec, &db, header, vec![tx, tx_deposit], vec![addr, addr]);

        let receipts = &output.receipts;
        let tx_receipt = &receipts[0];
        let deposit_receipt = &receipts[1];

        // deposit_receipt_version is set to 1 for post canyon deposit transactions
        assert!(!matches!(tx_receipt, OpReceipt::Deposit(_)));
        let OpReceipt::Deposit(deposit_receipt) = deposit_receipt else {
            panic!("expected deposit")
        };
        assert_eq!(deposit_receipt.deposit_receipt_version, Some(1));

        // deposit_nonce is present only in deposit transactions
        assert!(deposit_receipt.deposit_nonce.is_some());
    }

    /// Test that demonstrates constructing, executing, and verifying a transaction
    /// on the `OP_DEV` network without constructing a full node.
    ///
    /// This test uses prefunded accounts from the dev genesis (derived from mnemonic
    /// "test test test test test test test test test test test junk").
    #[test]
    fn op_dev_transaction_execution() {
        // First prefunded account from OP_DEV genesis
        // Derived from "test test test test test test test test test test test junk"
        let sender = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
        let recipient = address!("70997970C51812dc3A010C7d01b50e0d17dc79C8");

        // Use OP_DEV chain specification
        let chain_spec = OP_DEV.clone();

        // Create state provider with prefunded accounts and L1 block contract
        let mut db = create_op_state_provider();

        // Add sender account with balance from OP_DEV genesis (1,000,000 ETH)
        let sender_balance = U256::from_str("0xD3C21BCECCEDA1000000").unwrap();
        insert_account(&mut db, sender, sender_balance);

        // Add recipient account with zero balance so the post-state assertion is exact
        insert_account(&mut db, recipient, U256::ZERO);

        // Create EIP-1559 transfer transaction
        let transfer_value = U256::from(1_000_000_000_000_000_000u128); // 1 ETH
        let tx: OpTransactionSigned = TxEip1559 {
            chain_id: chain_spec.chain.id(),
            nonce: 0,
            gas_limit: MIN_TRANSACTION_GAS,
            max_fee_per_gas: 20_000_000_000,         // 20 gwei
            max_priority_fee_per_gas: 1_000_000_000, // 1 gwei
            to: recipient.into(),
            value: transfer_value,
            ..Default::default()
        }
        .into_signed(Signature::test_signature())
        .into();

        // Block header for execution (OP_DEV has all hardforks active, so we need
        // parent_beacon_block_root for Cancun compatibility)
        let header = Header {
            timestamp: 2,
            number: 1,
            gas_limit: 30_000_000,
            gas_used: MIN_TRANSACTION_GAS,
            base_fee_per_gas: Some(1_000_000_000), // 1 gwei base fee
            parent_beacon_block_root: Some(b256!(
                "0x0000000000000000000000000000000000000000000000000000000000000001"
            )),
            ..Default::default()
        };

        // Execute block with single transfer transaction
        let output = execute_block(chain_spec, &db, header, vec![tx], vec![sender]);

        // Verify execution results
        assert_eq!(output.receipts.len(), 1, "Should have exactly one receipt");

        let receipt = &output.receipts[0];

        // Verify transaction succeeded
        let OpReceipt::Eip1559(eip1559_receipt) = receipt else {
            panic!("Expected EIP-1559 receipt, got {receipt:?}");
        };
        assert_eq!(eip1559_receipt.status, Eip658Value::Eip658(true), "Transaction should succeed");

        // Verify gas was consumed (21000 for simple transfer)
        assert_eq!(
            eip1559_receipt.cumulative_gas_used, MIN_TRANSACTION_GAS,
            "Gas used should match minimum transaction gas"
        );

        // Verify the post-state: the transfer moved funds and the sender nonce was bumped.
        let sender_post = output
            .state
            .account(&sender)
            .and_then(|acc| acc.info.as_ref())
            .expect("sender account should be present in post-state");
        assert_eq!(sender_post.nonce, 1, "Sender nonce should be incremented to 1");

        let recipient_post = output
            .state
            .account(&recipient)
            .and_then(|acc| acc.info.as_ref())
            .expect("recipient account should be present in post-state");
        assert_eq!(
            recipient_post.balance, transfer_value,
            "Recipient balance should equal the transferred value"
        );
    }
}
