// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::extractors::JsonQuery;
use crate::handlers::blocks::common::convert_digest_items_to_logs;
use crate::handlers::blocks::types::{BlockHeaderResponse, convert_digest_logs_to_sidecar_format};
use crate::state::{AppState, RelayChainError};
use crate::utils::{self, RcBlockError, fetch_block_timestamp, find_ah_blocks_in_rc_block_at};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use parity_scale_codec::Encode;
use polkadot_rest_api_config::ChainType;
use serde::Deserialize;
use serde_json::json;
use sp_core::blake2_256;
use subxt::error::OnlineClientAtBlockError;
use thiserror::Error;

/// Query parameters for /blocks/head/header endpoint
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockQueryParams {
    /// When true (default), query finalized head. When false, query canonical head.
    #[serde(default = "default_finalized")]
    pub finalized: bool,
    /// When true, treat block identifier as Relay Chain block and return Asset Hub blocks included in it
    #[serde(default, rename = "useRcBlock")]
    pub use_rc_block: bool,
}

fn default_finalized() -> bool {
    true
}

/// Error types for /blocks/head/header endpoint
#[derive(Debug, Error)]
pub enum GetBlockHeadHeaderError {
    #[error("Failed to get block header")]
    HeaderFetchFailed(#[source] subxt_rpcs::Error),

    #[error("Failed to get block header")]
    BlockHeaderFailed(#[source] subxt::error::BlockError),

    #[error("Header field missing: {0}")]
    HeaderFieldMissing(String),

    #[error("Block resolution failed")]
    BlockResolveFailed(#[from] utils::BlockResolveError),

    #[error("Service temporarily unavailable: {0}")]
    ServiceUnavailable(String),

    #[error("Failed to find Asset Hub blocks in Relay Chain block")]
    RcBlockError(#[source] Box<RcBlockError>),

    #[error("useRcBlock parameter is only supported for Asset Hub endpoints")]
    UseRcBlockNotSupported,

    #[error(transparent)]
    RelayChain(#[from] RelayChainError),

    #[error("Failed to get client at block: {0}")]
    ClientAtBlockFailed(#[source] Box<OnlineClientAtBlockError>),
}

impl From<utils::AtBlockError> for GetBlockHeadHeaderError {
    fn from(err: utils::AtBlockError) -> Self {
        match err {
            utils::AtBlockError::BlockNotFound(msg) => {
                GetBlockHeadHeaderError::BlockResolveFailed(utils::BlockResolveError::NotFound(msg))
            }
            utils::AtBlockError::Client(e) => {
                GetBlockHeadHeaderError::ClientAtBlockFailed(Box::new(e))
            }
        }
    }
}

impl From<subxt::error::OnlineClientAtBlockError> for GetBlockHeadHeaderError {
    fn from(err: subxt::error::OnlineClientAtBlockError) -> Self {
        GetBlockHeadHeaderError::from(utils::AtBlockError::from(err))
    }
}

impl IntoResponse for GetBlockHeadHeaderError {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match &self {
            GetBlockHeadHeaderError::UseRcBlockNotSupported => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            GetBlockHeadHeaderError::BlockResolveFailed(inner) => {
                (inner.status_code(), inner.to_string())
            }
            GetBlockHeadHeaderError::RelayChain(RelayChainError::NotConfigured) => {
                (StatusCode::BAD_REQUEST, self.to_string())
            }
            GetBlockHeadHeaderError::RelayChain(RelayChainError::ConnectionFailed(_)) => {
                (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
            }
            GetBlockHeadHeaderError::ServiceUnavailable(_) => {
                (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
            }
            GetBlockHeadHeaderError::HeaderFetchFailed(err) => utils::rpc_error_to_status(err),
            GetBlockHeadHeaderError::ClientAtBlockFailed(err) => {
                if utils::is_online_client_at_block_disconnected(err) {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Service temporarily unavailable".to_string(),
                    )
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                }
            }
            GetBlockHeadHeaderError::RcBlockError(inner) => {
                if matches!(
                    inner.as_ref(),
                    crate::utils::rc_block::RcBlockError::BlockNotFound(_)
                ) {
                    (StatusCode::BAD_REQUEST, inner.to_string())
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                }
            }
            GetBlockHeadHeaderError::HeaderFieldMissing(_)
            | GetBlockHeadHeaderError::BlockHeaderFailed(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
            }
        };

        let body = Json(json!({
            "error": message,
        }));

        (status, body).into_response()
    }
}

/// Handler for GET /blocks/head/header
///
/// Returns just the header of the latest block (lightweight)
///
/// Query Parameters:
/// - `finalized` (boolean, default: true): When true, returns finalized head. When false, returns canonical head.
/// - `useRcBlock` (boolean, default: false): When true, treat as Relay Chain block and return Asset Hub blocks
#[utoipa::path(
    get,
    path = "/v1/blocks/head/header",
    tag = "blocks",
    summary = "Get head block header",
    description = "Returns the header of the latest finalized or canonical block (lightweight, no extrinsics/events).",
    params(
        ("finalized" = Option<bool>, Query, description = "When true (default), returns finalized head header. When false, returns canonical head header."),
        ("useRcBlock" = Option<bool>, Query, description = "Treat as Relay Chain block and return Asset Hub blocks")
    ),
    responses(
        (status = 200, description = "Block header information", body = Object),
        (status = 503, description = "Service unavailable"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_blocks_head_header(
    State(state): State<AppState>,
    JsonQuery(params): JsonQuery<BlockQueryParams>,
) -> Result<Response, GetBlockHeadHeaderError> {
    if params.use_rc_block {
        return handle_use_rc_block(state, params).await;
    }

    let (block_hash, block_number, header) = if params.finalized {
        let client_at_block = retry_block_header_not_found(|| state.client.at_current_block())
            .await
            .map_err(GetBlockHeadHeaderError::ClientAtBlockFailed)?;

        let header = client_at_block
            .block_header()
            .await
            .map_err(GetBlockHeadHeaderError::BlockHeaderFailed)?;

        (
            format!("{:#x}", client_at_block.block_hash()),
            client_at_block.block_number(),
            header,
        )
    } else {
        let header = state
            .legacy_rpc
            .chain_get_header(None)
            .await
            .map_err(GetBlockHeadHeaderError::HeaderFetchFailed)?
            .ok_or_else(|| {
                GetBlockHeadHeaderError::HeaderFieldMissing("best block header".to_string())
            })?;

        (
            format!("0x{}", hex::encode(blake2_256(&header.encode()))),
            header.number,
            header,
        )
    };

    let parent_hash = format!("{:#x}", header.parent_hash);
    let state_root = format!("{:#x}", header.state_root);
    let extrinsics_root = format!("{:#x}", header.extrinsics_root);

    let digest_logs = convert_digest_items_to_logs(&header.digest.logs);
    let digest_logs_formatted = convert_digest_logs_to_sidecar_format(digest_logs);

    let response = BlockHeaderResponse {
        parent_hash,
        number: block_number.to_string(),
        state_root,
        extrinsics_root,
        digest: json!({
            "logs": digest_logs_formatted
        }),
        hash: Some(block_hash),
        rc_block_hash: None,
        rc_block_number: None,
        ah_timestamp: None,
    };

    Ok(Json(response).into_response())
}

/// Retries an operation once when the node does not have the header of the
/// resolved head block yet. This happens when the tip moves between resolving
/// the head hash and fetching its header, or when the request lands on a
/// lagging node behind a load balanced endpoint.
async fn retry_block_header_not_found<T, F, Fut>(
    mut op: F,
) -> Result<T, Box<OnlineClientAtBlockError>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, OnlineClientAtBlockError>>,
{
    match op().await {
        Err(OnlineClientAtBlockError::BlockHeaderNotFound { .. }) => op().await,
        result => result,
    }
    .map_err(Box::new)
}

async fn handle_use_rc_block(
    state: AppState,
    params: BlockQueryParams,
) -> Result<Response, GetBlockHeadHeaderError> {
    if state.chain_info.chain_type != ChainType::AssetHub {
        return Err(GetBlockHeadHeaderError::UseRcBlockNotSupported);
    }

    let relay_client = state.get_relay_chain_client().await?;

    let relay_rpc = state.get_relay_chain_rpc().await?;

    let rc_client_at_block = if params.finalized {
        retry_block_header_not_found(|| relay_client.at_current_block())
            .await
            .map_err(GetBlockHeadHeaderError::ClientAtBlockFailed)?
    } else {
        let best_hash = relay_rpc
            .chain_get_block_hash(None)
            .await
            .map_err(GetBlockHeadHeaderError::HeaderFetchFailed)?
            .ok_or_else(|| {
                GetBlockHeadHeaderError::HeaderFieldMissing("best block hash".to_string())
            })?;

        retry_block_header_not_found(|| relay_client.at_block(best_hash))
            .await
            .map_err(|e| GetBlockHeadHeaderError::from(*e))?
    };

    let ah_blocks = find_ah_blocks_in_rc_block_at(&rc_client_at_block)
        .await
        .map_err(|e| GetBlockHeadHeaderError::RcBlockError(Box::new(e)))?;

    if ah_blocks.is_empty() {
        return Ok(Json(json!([])).into_response());
    }

    let rc_block_number = rc_client_at_block.block_number().to_string();
    let rc_block_hash = format!("{:#x}", rc_client_at_block.block_hash());

    let mut results = Vec::new();
    for ah_block in ah_blocks {
        let client_at_block = state.client.at_block(ah_block.number).await?;

        let header = client_at_block
            .block_header()
            .await
            .map_err(GetBlockHeadHeaderError::BlockHeaderFailed)?;

        let parent_hash = format!("{:#x}", header.parent_hash);
        let state_root = format!("{:#x}", header.state_root);
        let extrinsics_root = format!("{:#x}", header.extrinsics_root);

        let digest_logs = convert_digest_items_to_logs(&header.digest.logs);
        let digest_logs_formatted = convert_digest_logs_to_sidecar_format(digest_logs);

        let ah_timestamp = fetch_block_timestamp(&client_at_block).await;

        results.push(BlockHeaderResponse {
            parent_hash,
            number: ah_block.number.to_string(),
            state_root,
            extrinsics_root,
            digest: json!({
                "logs": digest_logs_formatted
            }),
            hash: Some(ah_block.hash),
            rc_block_hash: Some(rc_block_hash.clone()),
            rc_block_number: Some(rc_block_number.clone()),
            ah_timestamp,
        });
    }

    Ok(Json(json!(results)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::mock_rpc_client_builder;
    use polkadot_rest_api_config::SidecarConfig;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use subxt_rpcs::LegacyRpcMethods;
    use subxt_rpcs::client::mock_rpc_client::Json as MockJson;
    use subxt_rpcs::client::{MockRpcClient, RpcClient};

    const TEST_BLOCK_HASH: &str =
        "0x1234567890123456789012345678901234567890123456789012345678901234";
    const TEST_GENESIS_HASH: &str =
        "0x0000000000000000000000000000000000000000000000000000000000000000";

    async fn create_test_state_with_client(
        rpc_client: Arc<RpcClient>,
        legacy_rpc: Arc<crate::state::SubstrateLegacyRpc>,
        client: subxt::OnlineClient<subxt::SubstrateConfig>,
    ) -> AppState {
        AppState {
            config: SidecarConfig::default(),
            client: Arc::new(client),
            legacy_rpc,
            rpc_client,
            chain_info: crate::state::ChainInfo {
                chain_type: ChainType::Relay,
                spec_name: "test".to_string(),
                spec_version: 1,
                ss58_prefix: 42,
            },
            relay_client: Arc::new(tokio::sync::OnceCell::new()),
            relay_rpc_client: Arc::new(tokio::sync::OnceCell::new()),
            relay_chain_info: Arc::new(tokio::sync::OnceCell::new()),
            fee_details_cache: Arc::new(crate::utils::QueryFeeDetailsCache::new()),
            chain_configs: Arc::new(polkadot_rest_api_config::ChainConfigs::default()),
            chain_config: Arc::new(polkadot_rest_api_config::Config::single_chain(
                polkadot_rest_api_config::ChainConfig::default(),
            )),
            route_registry: crate::routes::RouteRegistry::new(),
            relay_chain_rpc: Arc::new(tokio::sync::OnceCell::new()),
        }
    }

    async fn create_test_state(mock_client: MockRpcClient) -> AppState {
        let rpc_client = Arc::new(RpcClient::new(mock_client));
        let legacy_rpc = Arc::new(LegacyRpcMethods::new((*rpc_client).clone()));
        let client = subxt::OnlineClient::from_rpc_client((*rpc_client).clone())
            .await
            .expect("Failed to create test OnlineClient");
        create_test_state_with_client(rpc_client, legacy_rpc, client).await
    }

    fn header_json(number: u64) -> serde_json::Value {
        json!({
            "number": format!("0x{:x}", number),
            "parentHash": TEST_GENESIS_HASH,
            "stateRoot": TEST_GENESIS_HASH,
            "extrinsicsRoot": TEST_GENESIS_HASH,
            "digest": { "logs": [] }
        })
    }

    async fn response_json(result: Result<Response, GetBlockHeadHeaderError>) -> serde_json::Value {
        let response = result.expect("head header request should succeed");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn test_head_header_retries_when_head_block_header_not_found() {
        let fail_next = Arc::new(AtomicBool::new(false));
        let flag = fail_next.clone();
        let mock_client = mock_rpc_client_builder()
            .method_handler("chain_getHeader", move |_params| {
                let flag = flag.clone();
                async move {
                    if flag.swap(false, Ordering::SeqCst) {
                        MockJson(serde_json::Value::Null)
                    } else {
                        MockJson(header_json(101))
                    }
                }
            })
            .build();

        let rpc_client = Arc::new(RpcClient::new(mock_client));
        let legacy_rpc = Arc::new(LegacyRpcMethods::new((*rpc_client).clone()));
        let client = subxt::OnlineClient::from_rpc_client((*rpc_client).clone())
            .await
            .expect("Failed to create test OnlineClient");
        let state = create_test_state_with_client(rpc_client, legacy_rpc, client).await;

        fail_next.store(true, Ordering::SeqCst);

        let params = BlockQueryParams {
            finalized: true,
            use_rc_block: false,
        };
        let json =
            response_json(get_blocks_head_header(State(state), JsonQuery(params)).await).await;

        assert_eq!(json["number"], "101");
        assert_eq!(json["hash"], TEST_BLOCK_HASH);
    }

    #[tokio::test]
    async fn test_head_header_not_finalized_hashes_the_returned_header() {
        let header = header_json(102);
        let mock_client = mock_rpc_client_builder()
            .method_handler("chain_getHeader", move |_params| {
                let header = header.clone();
                async move { MockJson(header) }
            })
            .build();
        let state = create_test_state(mock_client).await;

        let params = BlockQueryParams {
            finalized: false,
            use_rc_block: false,
        };
        let json =
            response_json(get_blocks_head_header(State(state), JsonQuery(params)).await).await;

        let expected_hash = utils::compute_block_hash_from_header_json(&header_json(102))
            .unwrap()
            .to_string();
        assert_eq!(json["number"], "102");
        assert_eq!(json["hash"], expected_hash);
    }

    #[test]
    fn test_block_query_params_rejects_unknown_fields() {
        let json = r#"{"finalized": true, "unknownField": true}"#;
        let result: Result<BlockQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn test_block_query_params_accepts_known_fields() {
        let json = r#"{"finalized": false, "useRcBlock": true}"#;
        let result: Result<BlockQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        let params = result.unwrap();
        assert!(!params.finalized);
        assert!(params.use_rc_block);
    }

    #[test]
    fn test_block_query_params_accepts_empty_object() {
        let json = r#"{}"#;
        let result: Result<BlockQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        let params = result.unwrap();
        assert!(params.finalized); // default is true
        assert!(!params.use_rc_block); // default is false
    }
}
