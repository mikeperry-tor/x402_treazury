#![forbid(unsafe_code)]

use std::ops::Range;

use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;
use zl_netutils::request;

pub(crate) use zl_netutils::lightwallet_protocol::{
    BlockId, BlockRange, CompactBlock, CompactOrchardAction, CompactSaplingOutput, CompactTx,
    GetAddressUtxosArg, GetAddressUtxosReply, GetSubtreeRootsArg, LightdInfo, PoolType,
    RawTransaction, SubtreeRoot, TransparentAddressBlockFilter, TreeState, TxFilter,
};

#[cfg(test)]
pub(crate) use zl_netutils::lightwallet_protocol::{
    ChainMetadata, CompactSaplingSpend, CompactTxIn, TxOut,
};

pub(crate) use tonic::{Code, Status};
pub(crate) use zl_netutils::{IndexerError, IndexerStream};

use std::future::Future;
use std::time::Duration;
use zl_common::blockchain;
use zl_netutils::{Indexer, TransparentIndexer};

/// Classifies a raw tonic status into [`IndexerError`] using typed causes only.
pub fn classify_tonic_status(status: tonic::Status) -> IndexerError {
    let mut source = std::error::Error::source(&status);
    while let Some(cause) = source {
        if cause.is::<tonic::ConnectError>() {
            return IndexerError::Unreached(status);
        }
        if cause.is::<tonic::TimeoutExpired>() {
            return IndexerError::Deadline(status);
        }
        if cause.is::<tonic::transport::Error>() || cause.is::<std::io::Error>() {
            return IndexerError::Lost(status);
        }
        source = cause.source();
    }
    IndexerError::Answered(status)
}

/// Server stream accepted by `pepper-sync`, supporting both `zl-netutils` and raw tonic streams.
pub enum SyncStream<T> {
    Indexer(IndexerStream<T>),
    Tonic {
        stream: tonic::Streaming<T>,
        classify: fn(tonic::Status) -> IndexerError,
    },
}

impl<T: std::fmt::Debug> std::fmt::Debug for SyncStream<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Indexer(stream) => f.debug_tuple("Indexer").field(stream).finish(),
            Self::Tonic { stream, .. } => f.debug_tuple("Tonic").field(stream).finish(),
        }
    }
}

impl<T> SyncStream<T> {
    pub async fn next(&mut self) -> Result<Option<T>, IndexerError> {
        match self {
            Self::Indexer(stream) => stream.next().await,
            Self::Tonic { stream, classify } => stream.message().await.map_err(*classify),
        }
    }
}

/// Stream-agnostic indexer client for [`crate::sync::sync_with_client`].
pub trait SyncClient: Clone + Send + Sync + 'static {
    fn get_lightd_info(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<LightdInfo, IndexerError>> + Send;
    fn get_latest_block(
        &mut self,
        timeout: Duration,
    ) -> impl Future<Output = Result<BlockId, IndexerError>> + Send;
    fn get_tree_state(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> impl Future<Output = Result<blockchain::TreeStateReply, IndexerError>> + Send;
    fn get_block(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> impl Future<Output = Result<CompactBlock, IndexerError>> + Send;
    fn get_block_range(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> impl Future<Output = Result<SyncStream<CompactBlock>, IndexerError>> + Send;
    fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> impl Future<Output = Result<SyncStream<CompactBlock>, IndexerError>> + Send;
    fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> impl Future<Output = Result<RawTransaction, IndexerError>> + Send;
    fn get_mempool_stream(
        &mut self,
    ) -> impl Future<Output = Result<SyncStream<RawTransaction>, IndexerError>> + Send;
    fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        timeout: Duration,
    ) -> impl Future<Output = Result<SyncStream<SubtreeRoot>, IndexerError>> + Send;
    fn get_address_utxos(
        &mut self,
        arg: GetAddressUtxosArg,
        timeout: Duration,
    ) -> impl Future<Output = Result<zl_netutils::lightwallet_protocol::GetAddressUtxosReplyList, IndexerError>>
    + Send;
    fn get_taddress_txids(
        &mut self,
        filter: TransparentAddressBlockFilter,
        timeout: Duration,
    ) -> impl Future<Output = Result<SyncStream<RawTransaction>, IndexerError>> + Send;
}

#[derive(Clone)]
pub(crate) struct NetutilsClient<C>(pub(crate) C);

impl<C> SyncClient for NetutilsClient<C>
where
    C: Clone
        + Indexer<TreeState = blockchain::TreeStateReply>
        + TransparentIndexer
        + Sync
        + Send
        + 'static,
{
    async fn get_lightd_info(&mut self, timeout: Duration) -> Result<LightdInfo, IndexerError> {
        self.0.get_lightd_info(timeout).await
    }
    async fn get_latest_block(&mut self, timeout: Duration) -> Result<BlockId, IndexerError> {
        self.0.get_latest_block(timeout).await
    }
    async fn get_tree_state(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<blockchain::TreeStateReply, IndexerError> {
        self.0.get_tree_state(block_id, timeout).await
    }
    async fn get_block(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<CompactBlock, IndexerError> {
        self.0.get_block(block_id, timeout).await
    }
    async fn get_block_range(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<SyncStream<CompactBlock>, IndexerError> {
        self.0
            .get_block_range(range, timeout)
            .await
            .map(SyncStream::Indexer)
    }
    async fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<SyncStream<CompactBlock>, IndexerError> {
        #[allow(deprecated)]
        self.0
            .get_block_range_nullifiers(range, timeout)
            .await
            .map(SyncStream::Indexer)
    }
    async fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> Result<RawTransaction, IndexerError> {
        self.0.get_transaction(filter, timeout).await
    }
    async fn get_mempool_stream(&mut self) -> Result<SyncStream<RawTransaction>, IndexerError> {
        self.0
            .get_mempool_stream()
            .await
            .map(SyncStream::Indexer)
    }
    async fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        timeout: Duration,
    ) -> Result<SyncStream<SubtreeRoot>, IndexerError> {
        self.0
            .get_subtree_roots(arg, timeout)
            .await
            .map(SyncStream::Indexer)
    }
    async fn get_address_utxos(
        &mut self,
        arg: GetAddressUtxosArg,
        timeout: Duration,
    ) -> Result<zl_netutils::lightwallet_protocol::GetAddressUtxosReplyList, IndexerError> {
        self.0.get_address_utxos(arg, timeout).await
    }
    async fn get_taddress_txids(
        &mut self,
        filter: TransparentAddressBlockFilter,
        timeout: Duration,
    ) -> Result<SyncStream<RawTransaction>, IndexerError> {
        #[allow(deprecated)]
        self.0
            .get_taddress_txids(filter, timeout)
            .await
            .map(SyncStream::Indexer)
    }
}

pub(crate) type CompactBlocks = SyncStream<CompactBlock>;
pub(crate) type RawTransactions = SyncStream<RawTransaction>;
pub(crate) type SubtreeRoots = SyncStream<SubtreeRoot>;

pub(crate) const UNLIMITED_ENTRIES: u32 = 0;

const SHIELDED_POOL_TYPES: [PoolType; 3] =
    [PoolType::Sapling, PoolType::Orchard, PoolType::Ironwood];
const ALL_POOL_TYPES: [PoolType; 4] = [
    PoolType::Transparent,
    PoolType::Sapling,
    PoolType::Orchard,
    PoolType::Ironwood,
];
const EVERY_POOL_BY_DEFAULT: [PoolType; 0] = [];

const EXCLUSIVE_END: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockSpan {
    first: BlockHeight,
    last: BlockHeight,
}

impl BlockSpan {
    pub(crate) fn of(range: &Range<BlockHeight>) -> Option<Self> {
        (range.start < range.end).then(|| Self {
            first: range.start,
            last: range.end - EXCLUSIVE_END,
        })
    }
}

pub(crate) fn pool_types(include_transparent: bool) -> &'static [PoolType] {
    if include_transparent {
        &ALL_POOL_TYPES
    } else {
        &SHIELDED_POOL_TYPES
    }
}

pub(crate) fn block_id_at(height: BlockHeight) -> BlockId {
    request::block_id(u64::from(height))
}

pub(crate) fn block_range(span: BlockSpan, pool_types: &[PoolType]) -> BlockRange {
    request::block_range(u64::from(span.first), u64::from(span.last), pool_types)
}

pub(crate) fn nullifier_range(span: BlockSpan) -> BlockRange {
    block_range(span, &EVERY_POOL_BY_DEFAULT)
}

pub(crate) fn tx_filter(txid: TxId) -> TxFilter {
    request::tx_filter(txid.as_ref().to_vec())
}

pub(crate) fn subtree_roots_arg(
    start_index: u32,
    shielded_protocol: i32,
    max_entries: u32,
) -> GetSubtreeRootsArg {
    GetSubtreeRootsArg {
        start_index,
        shielded_protocol,
        max_entries,
    }
}

pub(crate) fn address_utxos_arg(
    addresses: Vec<String>,
    start_height: BlockHeight,
    max_entries: u32,
) -> GetAddressUtxosArg {
    GetAddressUtxosArg {
        addresses,
        start_height: u64::from(start_height),
        max_entries,
    }
}

pub(crate) fn address_block_filter(
    address: String,
    span: BlockSpan,
) -> TransparentAddressBlockFilter {
    TransparentAddressBlockFilter {
        address,
        range: Some(nullifier_range(span)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENESIS: u32 = 0;
    const FIRST: u32 = 3;
    const END: u32 = 6;
    const LAST: u32 = END - EXCLUSIVE_END;

    fn span(start: u32, end: u32) -> Option<BlockSpan> {
        BlockSpan::of(&(start.into()..end.into()))
    }

    #[test]
    fn a_block_range_ends_at_the_block_below_its_exclusive_end() {
        let range = span(FIRST, END).map(|span| block_range(span, pool_types(false)));

        assert_eq!(
            range,
            Some(request::block_range(
                u64::from(FIRST),
                u64::from(LAST),
                &SHIELDED_POOL_TYPES
            ))
        );
    }

    #[test]
    fn an_empty_block_range_builds_no_request() {
        assert_eq!(span(FIRST, FIRST), None);
    }

    #[test]
    fn an_inverted_block_range_builds_no_request() {
        assert_eq!(span(END, FIRST), None);
    }

    #[test]
    fn a_block_range_that_ends_at_genesis_builds_no_request() {
        assert_eq!(span(GENESIS, GENESIS), None);
    }
}
