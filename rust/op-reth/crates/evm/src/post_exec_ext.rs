use crate::{OpBlockExecutor, OpBlockExecutorFactory, OpEvmConfig, OpEvmEnv, PostExecMode};
use alloc::vec::Vec;
use reth_evm::{
    BlockExecutorFactory as _, ConfigureEvm, Database,
    execute::{BasicBlockBuilder, BlockBuilder},
};
use reth_optimism_primitives::OpPrimitives;
use reth_primitives_traits::{NodePrimitives, SealedBlock, SealedHeader};

/// Creates OP block executors and builders with an explicit [`PostExecMode`].
pub trait ConfigurePostExecEvm:
    ConfigureEvm<BlockExecutorFactory = OpBlockExecutorFactory>
{
    /// Returns a block executor for `block` with `post_exec_mode`.
    ///
    /// # Errors
    ///
    /// Returns an error if creating the block EVM fails.
    fn post_exec_executor_for_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        block: &'a SealedBlock<<Self::Primitives as NodePrimitives>::Block>,
        post_exec_mode: PostExecMode,
    ) -> Result<OpBlockExecutor<'a>, Self::Error>;

    /// Returns a block builder for the block after `parent` with `post_exec_mode`.
    ///
    /// # Errors
    ///
    /// Returns an error if deriving the next-block EVM environment fails.
    fn post_exec_builder_for_next_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        parent: &'a SealedHeader<<Self::Primitives as NodePrimitives>::BlockHeader>,
        attributes: Self::NextBlockEnvCtx,
        post_exec_mode: PostExecMode,
    ) -> Result<
        impl BlockBuilder<
            Primitives = Self::Primitives,
            Executor = OpBlockExecutor<'a>,
            EvmEnv = OpEvmEnv,
        > + 'a,
        Self::Error,
    >;
}

impl ConfigurePostExecEvm for OpEvmConfig {
    fn post_exec_executor_for_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        block: &'a SealedBlock<<Self::Primitives as NodePrimitives>::Block>,
        post_exec_mode: PostExecMode,
    ) -> Result<OpBlockExecutor<'a>, Self::Error> {
        let evm = self.evm_for_block(db, block.header())?;
        let ctx = self.context_for_block_with_post_exec_mode(block, Some(post_exec_mode));
        Ok(self.block_executor_factory().create_executor(evm, ctx))
    }

    fn post_exec_builder_for_next_block<'a, DB: Database + 'a>(
        &'a self,
        db: DB,
        parent: &'a SealedHeader<<Self::Primitives as NodePrimitives>::BlockHeader>,
        attributes: Self::NextBlockEnvCtx,
        post_exec_mode: PostExecMode,
    ) -> Result<
        impl BlockBuilder<
            Primitives = Self::Primitives,
            Executor = OpBlockExecutor<'a>,
            EvmEnv = OpEvmEnv,
        > + 'a,
        Self::Error,
    > {
        let evm_env = self.next_evm_env(parent, &attributes)?;
        let evm = self.evm_with_env(db, evm_env);
        let ctx =
            self.context_for_next_block_with_post_exec_mode(parent, attributes, post_exec_mode);
        Ok(BasicBlockBuilder::<'a, OpBlockExecutorFactory, _, _, OpPrimitives> {
            executor: self.block_executor_factory().create_executor(evm, ctx.clone()),
            evm_env,
            transactions: Vec::new(),
            ctx,
            parent,
            assembler: self.block_assembler(),
        })
    }
}
