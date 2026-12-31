// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

pub mod block;
pub mod capabilities;
pub mod concurrency;
pub mod executing_runtime;
pub mod extrinsic;
pub mod extrinsic_decode;
pub mod fee;
pub mod format;
pub mod hash;
pub mod rc_block;
pub mod transaction_extensions;

pub use block::{
    AtBlockError, BlockId, BlockIdParseError, BlockResolveError, ResolveClientAtBlockError,
    ResolvedBlock, fetch_block_timestamp, get_block_number_from_hash_with_rpc, resolve_block,
    resolve_block_with_rpc, resolve_client_at_block,
};
pub use concurrency::{DEFAULT_CONCURRENCY, run_with_concurrency, run_with_concurrency_collect};
pub use executing_runtime::{BlockEventsError, client_at_executing_runtime, fetch_events};
pub use extrinsic::{
    EraInfo, decode_era_from_bytes, extract_era_from_extrinsic_bytes, parse_era_info,
};
pub use extrinsic_decode::{
    DecodeExtrinsicError, DecodedExtrinsic, decode_extrinsic_info, fetch_block_body,
};
pub use fee::{
    FeeCalcError, FeeDetails, FeeServiceError, QueryFeeDetailsCache, RuntimeDispatchInfoRaw,
    WeightRaw, calc_partial_fee, calc_partial_fee_raw, calculate_accurate_fee,
    decode_runtime_dispatch_info, dispatch_class_from_u8, extract_estimated_weight,
    parse_fee_details,
};
pub use format::{decode_address_to_ss58, hex_with_prefix, lowercase_first_char};
pub use hash::{HashError, compute_block_hash_from_header_json, parse_block_number_from_json};
pub use rc_block::{
    AhBlockInfo, RcBlockError, RcClientAtBlock, extract_block_number_from_header,
    find_ah_blocks_in_rc_block, find_ah_blocks_in_rc_block_at,
};
pub use transaction_extensions::{
    ChargeAssetTxPayment, ChargeTransactionPayment, CheckNonce, GeneralSignature,
    decode_general_signature, general_signature, is_authorization_extension,
};

/// Check if an RPC error indicates the connection was lost and reconnection is in progress.
///
/// When using the reconnecting RPC client, this error indicates temporary unavailability
/// while the client attempts to re-establish the WebSocket connection.
pub fn is_disconnected_error(err: &subxt_rpcs::Error) -> bool {
    matches!(err, subxt_rpcs::Error::DisconnectedWillReconnect(_))
}

/// Check if a BackendError indicates the connection was lost and reconnection is in progress.
///
/// This is the subxt 0.50+ variant that wraps RPC errors in BackendError.
pub fn is_backend_disconnected_error(err: &subxt::error::BackendError) -> bool {
    err.is_disconnected_will_reconnect()
}

/// Whether a `BackendError` is transient (retryable), i.e. an upstream failure to reach the node
/// rather than a fault of ours.
///
/// Every `BackendError` is a failed conversation with the node, so the default here is "retryable"
/// (503). Only two classes are excluded, because a retry cannot change the outcome:
///
/// - [`subxt_rpcs::Error::User`] — the node *answered*, with a JSON-RPC error (e.g. `-32000 State
///   already discarded` when `at=` points inside pruned state). A definitive response, not a blip.
/// - serialization / deserialization / SCALE-decode / insecure-URL — our own request and response
///   handling, or configuration, not the connection.
///
/// Everything else is retryable: `DisconnectedWillReconnect`, `LimitReached`,
/// `SubscriptionDropped`, request timeouts and any other transport or IO failure, plus
/// backend-level conditions such as "no available backend" (`BackendError::Other`).
///
/// Note this deliberately does not consult [`is_timeout_error`]: timeouts arrive as
/// `subxt_rpcs::Error::Client`, which is not in the definitive set, so that function's
/// Display-substring match is not load-bearing for HTTP status selection.
pub fn is_transient_backend_error(err: &subxt::error::BackendError) -> bool {
    use subxt::error::{BackendError, RpcError};

    match err {
        BackendError::Rpc(RpcError::ClientError(inner)) => is_transient_rpc_error(inner),
        _ => true,
    }
}

/// Whether a `subxt_rpcs::Error` is transient (retryable). Same definitive set as
/// [`is_transient_backend_error`], for call sites that hold the RPC error directly.
pub fn is_transient_rpc_error(err: &subxt_rpcs::Error) -> bool {
    !matches!(
        err,
        subxt_rpcs::Error::User(_)
            | subxt_rpcs::Error::Serialization(_)
            | subxt_rpcs::Error::Deserialization(_)
            | subxt_rpcs::Error::Decode(_)
            | subxt_rpcs::Error::InsecureUrl(_)
    )
}

/// Whether a `StorageError` is transient (retryable): a `BackendError`-wrapping variant whose
/// inner error is itself transient (see [`is_transient_backend_error`]). Used to pick 503 vs 500.
pub fn is_transient_storage_error(err: &subxt::error::StorageError) -> bool {
    use subxt::error::StorageError;
    match err {
        StorageError::CannotFetchValue(be)
        | StorageError::CannotIterateValues(be)
        | StorageError::StreamFailure(be) => is_transient_backend_error(be),
        _ => false,
    }
}

/// Check if an OnlineClientAtBlockError contains a disconnection error.
///
/// The OnlineClientAtBlockError may wrap a BackendError (e.g., in CannotGetBlockHash)
/// that indicates the connection was lost. This helper extracts and checks that inner error.
pub fn is_online_client_at_block_disconnected(
    err: &subxt::error::OnlineClientAtBlockError,
) -> bool {
    use subxt::error::OnlineClientAtBlockError;

    match err {
        OnlineClientAtBlockError::CannotGetBlockHash { reason, .. } => {
            is_backend_disconnected_error(reason)
        }
        OnlineClientAtBlockError::CannotGetCurrentBlock { reason } => {
            is_backend_disconnected_error(reason)
        }
        OnlineClientAtBlockError::CannotGetBlockHeader { reason, .. } => {
            is_backend_disconnected_error(reason)
        }
        OnlineClientAtBlockError::CannotGetSpecVersion { reason, .. } => {
            is_backend_disconnected_error(reason)
        }
        // Other variants don't contain BackendErrors that could be disconnection errors
        _ => false,
    }
}

/// Check if an RPC error is a request timeout.
///
/// Timeout errors occur when an RPC request takes longer than the configured
/// request_timeout (default: 30s). This typically happens when the node is
/// unresponsive or the connection is degraded.
pub fn is_timeout_error(err: &subxt_rpcs::Error) -> bool {
    match err {
        subxt_rpcs::Error::Client(inner) => {
            // jsonrpsee returns "Request timeout" for timeout errors
            inner.to_string().contains("Request timeout")
        }
        _ => false,
    }
}

/// Convert an RPC error to an appropriate HTTP status code and message.
///
/// This centralizes the logic for handling different RPC error types:
/// - Timeout errors → 504 Gateway Timeout
/// - Disconnection errors → 503 Service Unavailable
/// - Other errors → 500 Internal Server Error
pub fn rpc_error_to_status(err: &subxt_rpcs::Error) -> (axum::http::StatusCode, String) {
    use axum::http::StatusCode;

    if is_timeout_error(err) {
        (
            StatusCode::GATEWAY_TIMEOUT,
            "Request timed out while waiting for node response".to_string(),
        )
    } else if is_disconnected_error(err) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Service temporarily unavailable: {}", err),
        )
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
}

#[cfg(test)]
mod rpc_error_tests {
    use super::*;
    use axum::http::StatusCode;

    /// Helper to create a timeout error (simulates jsonrpsee RequestTimeout)
    fn make_timeout_error() -> subxt_rpcs::Error {
        subxt_rpcs::Error::Client(Box::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Request timeout",
        )))
    }

    /// Helper to create a disconnection error
    fn make_disconnected_error() -> subxt_rpcs::Error {
        subxt_rpcs::Error::DisconnectedWillReconnect("Connection lost".to_string())
    }

    /// Helper to create a generic RPC error
    fn make_generic_error() -> subxt_rpcs::Error {
        subxt_rpcs::Error::Client(Box::new(std::io::Error::other("Some other error")))
    }

    /// Helper to create a node-returned JSON-RPC error (what a pruned-state query looks like)
    fn make_user_error() -> subxt_rpcs::Error {
        subxt_rpcs::Error::User(subxt_rpcs::UserError {
            code: -32000,
            message: "State already discarded for hash".to_string(),
            data: None,
        })
    }

    #[test]
    fn test_is_disconnected_error_true() {
        let err = make_disconnected_error();
        assert!(is_disconnected_error(&err));
    }

    #[test]
    fn test_is_disconnected_error_false_for_timeout() {
        let err = make_timeout_error();
        assert!(!is_disconnected_error(&err));
    }

    #[test]
    fn test_is_disconnected_error_false_for_generic() {
        let err = make_generic_error();
        assert!(!is_disconnected_error(&err));
    }

    #[test]
    fn test_is_timeout_error_true() {
        let err = make_timeout_error();
        assert!(is_timeout_error(&err));
    }

    #[test]
    fn test_is_timeout_error_false_for_disconnected() {
        let err = make_disconnected_error();
        assert!(!is_timeout_error(&err));
    }

    #[test]
    fn test_is_timeout_error_false_for_generic() {
        let err = make_generic_error();
        assert!(!is_timeout_error(&err));
    }

    #[test]
    fn test_rpc_error_to_status_timeout() {
        let err = make_timeout_error();
        let (status, message) = rpc_error_to_status(&err);
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert!(message.contains("timed out"));
    }

    #[test]
    fn test_rpc_error_to_status_disconnected() {
        let err = make_disconnected_error();
        let (status, message) = rpc_error_to_status(&err);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(message.contains("temporarily unavailable"));
    }

    #[test]
    fn test_rpc_error_to_status_generic() {
        let err = make_generic_error();
        let (status, _message) = rpc_error_to_status(&err);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn test_is_transient_backend_error_disconnect() {
        let be = subxt::error::BackendError::from(make_disconnected_error());
        assert!(is_transient_backend_error(&be));
    }

    #[test]
    fn test_is_transient_backend_error_timeout() {
        let be = subxt::error::BackendError::from(make_timeout_error());
        assert!(is_transient_backend_error(&be));
    }

    /// A transport error whose `Display` is not "Request timeout" (connection reset, TLS failure,
    /// closed socket) is still an upstream blip, so it must be retryable.
    #[test]
    fn test_is_transient_backend_error_generic_client_error() {
        let be = subxt::error::BackendError::from(make_generic_error());
        assert!(is_transient_backend_error(&be));
    }

    /// Backend-level conditions (e.g. "no available backend") are upstream availability failures.
    #[test]
    fn test_is_transient_backend_error_other() {
        let be = subxt::error::BackendError::other("custom backend failure");
        assert!(is_transient_backend_error(&be));
    }

    /// The node answered with a JSON-RPC error: definitive, so not retryable.
    #[test]
    fn test_is_transient_backend_error_user_error_is_not() {
        let be = subxt::error::BackendError::from(make_user_error());
        assert!(!is_transient_backend_error(&be));
    }

    /// A response we could not SCALE-decode is our problem, not a connection problem.
    #[test]
    fn test_is_transient_backend_error_decode_is_not() {
        let be = subxt::error::BackendError::from(subxt_rpcs::Error::Decode(
            "bad response bytes".into(),
        ));
        assert!(!is_transient_backend_error(&be));
    }

    /// Storage fetch failures inherit the backend classification.
    #[test]
    fn test_is_transient_storage_error_follows_backend() {
        let transient = subxt::error::StorageError::CannotFetchValue(
            subxt::error::BackendError::from(make_generic_error()),
        );
        assert!(is_transient_storage_error(&transient));

        let definitive = subxt::error::StorageError::CannotFetchValue(
            subxt::error::BackendError::from(make_user_error()),
        );
        assert!(!is_transient_storage_error(&definitive));

        // Not a backend-carrying variant at all.
        assert!(!is_transient_storage_error(
            &subxt::error::StorageError::NoValueFound
        ));
    }
}
