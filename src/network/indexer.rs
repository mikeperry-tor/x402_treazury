//! RPC adaptation over the application-owned progress transport.
//
// Adapted from Zingolabs zingolib/zl-netutils revision
// 4f38ffdbd2fd127bb693582b0df5ca66e5b6e74c (v9.0.0).
// Copyright (c) 2022-present Zingolabs. MIT license: vendor/ZINGO-LICENSE-MIT.
use std::time::Duration;
use tonic::{Request, codegen::http};
use zl_common::blockchain::TreeStateReply;
use zl_netutils::{
    IndexerError,
    lightwallet_protocol::{
        Address, AddressList, Balance, BlockId, BlockRange, ChainSpec, CompactBlock, CompactTx,
        CompactTxStreamerClient, Empty, GetAddressUtxosArg, GetAddressUtxosReply,
        GetAddressUtxosReplyList, GetMempoolTxRequest, GetSubtreeRootsArg, LightdInfo,
        RawTransaction, SubtreeRoot, TransparentAddressBlockFilter, TreeState, TxFilter,
    },
    wire::Vocabulary as _,
};

pub(super) type IndexerTransport = tower::util::BoxCloneSyncService<
    http::Request<tonic::body::Body>,
    http::Response<tonic::body::Body>,
    tonic::Status,
>;

#[derive(Clone, Debug)]
pub struct GrpcIndexer {
    pub(super) clear_net_client: CompactTxStreamerClient<IndexerTransport>,
}

/// Codes can originate locally or at the peer; never infer a local byte count
/// or retain the status message when reporting a possible resource rejection.
fn warn_resource_status(status: &tonic::Status) {
    if matches!(
        status.code(),
        tonic::Code::OutOfRange | tonic::Code::ResourceExhausted
    ) {
        tracing::warn!(
            stage = "grpc_response_decode_or_status",
            grpc_code = status.code() as i32,
            "gRPC response rejected with a resource-related status"
        );
    }
}

// Preserve the existing gRPC submission contract: error codes become Unknown
// with the bare server message; a successful message is the optionally quoted
// transaction ID. Submission validates that ID against the durable transaction.
fn parse_send_response(error_code: i32, message: String) -> Result<String, tonic::Status> {
    if error_code != 0 {
        return Err(tonic::Status::unknown(message));
    }
    if message.len() >= 2 && message.starts_with('"') && message.ends_with('"') {
        Ok(message[1..message.len() - 1].to_owned())
    } else {
        Ok(message)
    }
}

// Required by the SDK trait bound; address-indexed wallet discovery is forbidden.
fn transparent_queries_disabled() -> tonic::Status {
    tonic::Status::unimplemented(
        "Transparent address RPC queries are disabled by the Ironwood-only wallet policy",
    )
}

/// Classifies raw tonic statuses using typed transport causes (including hyper
/// mid-stream disconnects) and local inactivity markers so transient drops
/// remain retryable via `pepper_sync::SyncClient`.
fn classify_status(status: tonic::Status) -> IndexerError {
    if status.code() == tonic::Code::DeadlineExceeded
        && matches!(
            status.message(),
            "grpc_headers_inactivity" | "grpc_dispatch_inactivity" | "grpc_body_inactivity"
        )
    {
        return IndexerError::Deadline(status);
    }
    let mut source = std::error::Error::source(&status);
    while let Some(cause) = source {
        if cause.is::<tonic::ConnectError>() {
            return IndexerError::Unreached(status);
        }
        if let Some(hyper_err) = cause.downcast_ref::<hyper::Error>() {
            if hyper_err.is_canceled() {
                return IndexerError::Unreached(status);
            }
            return IndexerError::Lost(status);
        }
        if cause.is::<tonic::TimeoutExpired>() {
            return IndexerError::Deadline(status);
        }
        if cause.is::<super::grpc::StreamCut>()
            || cause.is::<tonic::transport::Error>()
            || cause.is::<std::io::Error>()
        {
            return IndexerError::Lost(status);
        }
        source = cause.source();
    }
    IndexerError::Answered(status)
}

// Legacy total-timeout arguments are ignored; ProgressChannel owns response
// inactivity and strips total deadlines so valid streams are never cut short.
impl GrpcIndexer {
    pub async fn get_lightd_info(
        &mut self,
        _timeout: Duration,
    ) -> Result<LightdInfo, tonic::Status> {
        let request = Request::new(Empty {});
        Ok(self
            .clear_net_client
            .get_lightd_info(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_latest_block(&mut self, _timeout: Duration) -> Result<BlockId, tonic::Status> {
        let request = Request::new(ChainSpec {});
        Ok(self
            .clear_net_client
            .get_latest_block(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn send_transaction(
        &mut self,
        tx: RawTransaction,
        _timeout: Duration,
    ) -> Result<String, tonic::Status> {
        let request = Request::new(tx);
        let sendresponse = self
            .clear_net_client
            .send_transaction(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner();
        parse_send_response(sendresponse.error_code, sendresponse.error_message)
    }

    pub async fn get_tree_state(
        &mut self,
        block_id: BlockId,
        _timeout: Duration,
    ) -> Result<TreeState, tonic::Status> {
        let request = Request::new(block_id);
        Ok(self
            .clear_net_client
            .get_tree_state(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_block(
        &mut self,
        block_id: BlockId,
        _timeout: Duration,
    ) -> Result<CompactBlock, tonic::Status> {
        let request = Request::new(block_id);
        Ok(self
            .clear_net_client
            .get_block(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    #[allow(deprecated)]
    pub async fn get_block_nullifiers(
        &mut self,
        block_id: BlockId,
        _timeout: Duration,
    ) -> Result<CompactBlock, tonic::Status> {
        let request = Request::new(block_id);
        Ok(self
            .clear_net_client
            .get_block_nullifiers(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_block_range(
        &mut self,
        range: BlockRange,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<CompactBlock>, tonic::Status> {
        let request = Request::new(range);
        Ok(self
            .clear_net_client
            .get_block_range(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    #[allow(deprecated)]
    pub async fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<CompactBlock>, tonic::Status> {
        let request = Request::new(range);
        Ok(self
            .clear_net_client
            .get_block_range_nullifiers(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_transaction(
        &mut self,
        filter: TxFilter,
        _timeout: Duration,
    ) -> Result<RawTransaction, tonic::Status> {
        let request = Request::new(filter);
        Ok(self
            .clear_net_client
            .get_transaction(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_mempool_tx(
        &mut self,
        request: GetMempoolTxRequest,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<CompactTx>, tonic::Status> {
        let request = Request::new(request);
        Ok(self
            .clear_net_client
            .get_mempool_tx(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_mempool_stream(
        &mut self,
    ) -> Result<tonic::Streaming<RawTransaction>, tonic::Status> {
        let request = Request::new(Empty {});
        Ok(self
            .clear_net_client
            .get_mempool_stream(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_latest_tree_state(
        &mut self,
        _timeout: Duration,
    ) -> Result<TreeState, tonic::Status> {
        let request = Request::new(Empty {});
        Ok(self
            .clear_net_client
            .get_latest_tree_state(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    pub async fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<SubtreeRoot>, tonic::Status> {
        let request = Request::new(arg);
        Ok(self
            .clear_net_client
            .get_subtree_roots(request)
            .await
            .inspect_err(warn_resource_status)?
            .into_inner())
    }

    #[allow(deprecated)]
    pub async fn get_taddress_txids(
        &mut self,
        _filter: TransparentAddressBlockFilter,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<RawTransaction>, tonic::Status> {
        Err(transparent_queries_disabled())
    }

    pub async fn get_taddress_transactions(
        &mut self,
        _filter: TransparentAddressBlockFilter,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<RawTransaction>, tonic::Status> {
        Err(transparent_queries_disabled())
    }

    pub async fn get_taddress_balance(
        &mut self,
        _addresses: AddressList,
        _timeout: Duration,
    ) -> Result<Balance, tonic::Status> {
        Err(transparent_queries_disabled())
    }

    pub async fn get_taddress_balance_stream(
        &mut self,
        _addresses: Vec<Address>,
    ) -> Result<Balance, tonic::Status> {
        Err(transparent_queries_disabled())
    }

    pub async fn get_address_utxos(
        &mut self,
        _arg: GetAddressUtxosArg,
        _timeout: Duration,
    ) -> Result<GetAddressUtxosReplyList, tonic::Status> {
        Err(transparent_queries_disabled())
    }

    pub async fn get_address_utxos_stream(
        &mut self,
        _arg: GetAddressUtxosArg,
        _timeout: Duration,
    ) -> Result<tonic::Streaming<GetAddressUtxosReply>, tonic::Status> {
        Err(transparent_queries_disabled())
    }
}

impl pepper_sync::SyncClient for GrpcIndexer {
    async fn get_lightd_info(&mut self, timeout: Duration) -> Result<LightdInfo, IndexerError> {
        GrpcIndexer::get_lightd_info(self, timeout)
            .await
            .map_err(classify_status)
    }

    async fn get_latest_block(&mut self, timeout: Duration) -> Result<BlockId, IndexerError> {
        GrpcIndexer::get_latest_block(self, timeout)
            .await
            .map_err(classify_status)
    }

    async fn get_tree_state(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<TreeStateReply, IndexerError> {
        GrpcIndexer::get_tree_state(self, block_id, timeout)
            .await
            .map(pepper_sync::vocabulary::Zcash::tree_state)
            .map_err(classify_status)
    }

    async fn get_block(
        &mut self,
        block_id: BlockId,
        timeout: Duration,
    ) -> Result<CompactBlock, IndexerError> {
        GrpcIndexer::get_block(self, block_id, timeout)
            .await
            .map_err(classify_status)
    }

    async fn get_block_range(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<pepper_sync::SyncStream<CompactBlock>, IndexerError> {
        GrpcIndexer::get_block_range(self, range, timeout)
            .await
            .map(|stream| pepper_sync::SyncStream::Tonic {
                stream,
                classify: classify_status,
            })
            .map_err(classify_status)
    }

    async fn get_block_range_nullifiers(
        &mut self,
        range: BlockRange,
        timeout: Duration,
    ) -> Result<pepper_sync::SyncStream<CompactBlock>, IndexerError> {
        #[allow(deprecated)]
        GrpcIndexer::get_block_range_nullifiers(self, range, timeout)
            .await
            .map(|stream| pepper_sync::SyncStream::Tonic {
                stream,
                classify: classify_status,
            })
            .map_err(classify_status)
    }

    async fn get_transaction(
        &mut self,
        filter: TxFilter,
        timeout: Duration,
    ) -> Result<RawTransaction, IndexerError> {
        GrpcIndexer::get_transaction(self, filter, timeout)
            .await
            .map_err(classify_status)
    }

    async fn get_mempool_stream(
        &mut self,
    ) -> Result<pepper_sync::SyncStream<RawTransaction>, IndexerError> {
        GrpcIndexer::get_mempool_stream(self)
            .await
            .map(|stream| pepper_sync::SyncStream::Tonic {
                stream,
                classify: classify_status,
            })
            .map_err(classify_status)
    }

    async fn get_subtree_roots(
        &mut self,
        arg: GetSubtreeRootsArg,
        timeout: Duration,
    ) -> Result<pepper_sync::SyncStream<SubtreeRoot>, IndexerError> {
        GrpcIndexer::get_subtree_roots(self, arg, timeout)
            .await
            .map(|stream| pepper_sync::SyncStream::Tonic {
                stream,
                classify: classify_status,
            })
            .map_err(classify_status)
    }

    async fn get_address_utxos(
        &mut self,
        arg: GetAddressUtxosArg,
        timeout: Duration,
    ) -> Result<GetAddressUtxosReplyList, IndexerError> {
        GrpcIndexer::get_address_utxos(self, arg, timeout)
            .await
            .map_err(classify_status)
    }

    async fn get_taddress_txids(
        &mut self,
        filter: TransparentAddressBlockFilter,
        timeout: Duration,
    ) -> Result<pepper_sync::SyncStream<RawTransaction>, IndexerError> {
        #[allow(deprecated)]
        GrpcIndexer::get_taddress_txids(self, filter, timeout)
            .await
            .map(|stream| pepper_sync::SyncStream::Tonic {
                stream,
                classify: classify_status,
            })
            .map_err(classify_status)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_send_response;

    #[test]
    fn resource_status_warning_preserves_codes_without_upstream_prose() {
        let logs = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.reopen().unwrap())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            for code in [
                tonic::Code::OutOfRange,
                tonic::Code::ResourceExhausted,
                tonic::Code::Unavailable,
            ] {
                let status = tonic::Status::new(code, "PRIVATE_UPSTREAM_PROSE");
                super::warn_resource_status(&status);
                assert_eq!(status.code(), code);
                assert_eq!(status.message(), "PRIVATE_UPSTREAM_PROSE");
            }
        });
        let text = std::fs::read_to_string(logs.path()).unwrap();
        assert_eq!(
            text.lines().filter(|line| line.contains("WARN")).count(),
            2,
            "{text}"
        );
        assert!(
            text.contains("grpc_code=11") && text.contains("grpc_code=8"),
            "{text}"
        );
        assert!(
            !text.contains("PRIVATE_") && !text.contains("grpc_code=14"),
            "{text}"
        );
    }

    #[test]
    fn successful_submission_preserves_bare_and_safely_unquotes_paired_txids() {
        for (message, expected) in [
            ("deadbeef", "deadbeef"),
            ("\"deadbeef\"", "deadbeef"),
            ("\"", "\""),
            ("\"\"", ""),
            ("", ""),
        ] {
            assert_eq!(
                parse_send_response(0, message.to_owned()).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn rejected_submission_preserves_unknown_status_and_bare_server_message() {
        for code in [-25, 1] {
            let error = parse_send_response(code, "failed to validate".to_owned()).unwrap_err();
            assert_eq!(error.code(), tonic::Code::Unknown);
            assert_eq!(error.message(), "failed to validate");
        }
    }

    #[test]
    fn transport_drops_and_inactivity_remain_retryable_while_refusals_do_not() {
        use pepper_sync::error::{ServerError, SyncRecoveryObservables};
        let io_drop = tonic::Status::from_error(Box::new(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "mid-stream reset",
        )));
        let classified = super::classify_status(io_drop);
        assert!(matches!(classified, zl_netutils::IndexerError::Lost(_)));
        assert_eq!(
            ServerError::RequestFailed(classified).recovery_recommendation(),
            SyncRecoveryObservables::MaybeRecoverableServer
        );

        for stage in [
            "grpc_headers_inactivity",
            "grpc_dispatch_inactivity",
            "grpc_body_inactivity",
        ] {
            let classified = super::classify_status(tonic::Status::deadline_exceeded(stage));
            assert!(matches!(classified, zl_netutils::IndexerError::Deadline(_)));
            assert_eq!(
                ServerError::RequestFailed(classified).recovery_recommendation(),
                SyncRecoveryObservables::MaybeRecoverableServer
            );
        }

        let stream_cut = tonic::Status::from_error(Box::new(super::super::grpc::StreamCut));
        let classified = super::classify_status(stream_cut);
        assert!(matches!(classified, zl_netutils::IndexerError::Lost(_)));
        assert_eq!(
            ServerError::RequestFailed(classified).recovery_recommendation(),
            SyncRecoveryObservables::MaybeRecoverableServer
        );

        let refusal = super::classify_status(tonic::Status::not_found("missing"));
        assert!(matches!(refusal, zl_netutils::IndexerError::Answered(_)));
        assert_eq!(
            ServerError::RequestFailed(refusal).recovery_recommendation(),
            SyncRecoveryObservables::ServerUnavailable
        );
    }
}
