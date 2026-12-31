// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

//! Handler for GET /blocks/head endpoint.
//!
//! This module provides the handler for fetching the latest block (head).

use crate::extractors::JsonQuery;
use crate::state::AppState;
use crate::utils::{self, fetch_block_timestamp, find_ah_blocks_in_rc_block};
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use polkadot_rest_api_config::ChainType;
use serde::Deserialize;
use serde_json::json;

use super::common::{
    add_docs_to_events, add_docs_to_extrinsic, associate_events_with_extrinsics,
    convert_digest_items_to_logs, extract_author,
};
use super::decode::XcmDecoder;
use super::processing::{
    CategorizedEvents, categorize_events, extract_extrinsics, extract_fee_info_for_extrinsic,
    fetch_block_events,
};
use super::types::{BlockResponse, GetBlockError, has_decode_errors};

// ================================================================================================
// Query Parameters
// ================================================================================================

/// Query parameters for /blocks/head endpoint
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlockHeadQueryParams {
    /// When true (default), returns finalized head. When false, returns canonical head.
    #[serde(default = "default_true")]
    pub finalized: bool,
    /// When true, include documentation for events
    #[serde(default)]
    pub event_docs: bool,
    /// When true, include documentation for extrinsics
    #[serde(default)]
    pub extrinsic_docs: bool,
    /// When true, skip fee calculation for extrinsics (info will be empty object)
    #[serde(default)]
    pub no_fees: bool,
    /// When true, decode and include XCM messages from the block's extrinsics
    #[serde(default)]
    pub decoded_xcm_msgs: bool,
    /// Filter decoded XCM messages by parachain ID (only used when decodedXcmMsgs=true)
    #[serde(default)]
    pub para_id: Option<u32>,
    /// When true, use relay chain block to find corresponding Asset Hub blocks
    #[serde(default, rename = "useRcBlock")]
    pub use_rc_block: bool,
    /// When true, convert AccountId32 addresses to EVM format for revive pallet events
    #[serde(default)]
    pub use_evm_format: bool,
}

fn default_true() -> bool {
    true
}

impl Default for BlockHeadQueryParams {
    fn default() -> Self {
        Self {
            finalized: true,
            event_docs: false,
            extrinsic_docs: false,
            no_fees: false,
            decoded_xcm_msgs: false,
            para_id: None,
            use_rc_block: false,
            use_evm_format: false,
        }
    }
}

// ================================================================================================
// Main Handler
// ================================================================================================

/// Handler for GET /blocks/head
///
/// Returns block information for the latest block (head)
///
/// Query Parameters:
/// - `finalized` (boolean, default: true): When true, returns finalized head. When false, returns canonical head.
/// - `eventDocs` (boolean, default: false): Include documentation for events
/// - `extrinsicDocs` (boolean, default: false): Include documentation for extrinsics
/// - `noFees` (boolean, default: false): Skip fee calculation
/// - `decodedXcmMsgs` (boolean, default: false): Decode and include XCM messages
/// - `paraId` (number, optional): Filter XCM messages by parachain ID
/// - `useRcBlock` (boolean, default: false): When true, use relay chain head to find corresponding Asset Hub blocks
#[utoipa::path(
    get,
    path = "/v1/blocks/head",
    tag = "blocks",
    summary = "Get latest block",
    description = "Returns the latest finalized or canonical block with full extrinsic and event details. An entry that could not be decoded is still returned at its own index, with `decodeError` set, no `method` or `args`, and `era` as an empty object, and the response carries `partial: true`; its `events`, `success` and `paysFee` come from the block's events, and `success` is false when the block carried no outcome event for that index. Events emitted after the last extrinsic, by the FRAME poll hook or a multi block migration, are returned in a separate `afterExtrinsics` object, omitted when the block has none.",
    params(
        ("finalized" = Option<bool>, Query, description = "When true (default), returns finalized head. When false, returns canonical head."),
        ("eventDocs" = Option<bool>, Query, description = "Include documentation for events"),
        ("extrinsicDocs" = Option<bool>, Query, description = "Include documentation for extrinsics"),
        ("noFees" = Option<bool>, Query, description = "Skip fee calculation for extrinsics"),
        ("decodedXcmMsgs" = Option<bool>, Query, description = "Decode and include XCM messages"),
        ("paraId" = Option<u32>, Query, description = "Filter XCM messages by parachain ID"),
        ("useRcBlock" = Option<bool>, Query, description = "When true, use relay chain head to find corresponding Asset Hub blocks"),
        ("useEvmFormat" = Option<bool>, Query, description = "Convert AccountId32 addresses to EVM format for revive pallet events")
    ),
    responses(
        (status = 200, description = "Latest block information", body = Object),
        (status = 503, description = "Service unavailable"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_block_head(
    State(state): State<AppState>,
    JsonQuery(params): JsonQuery<BlockHeadQueryParams>,
) -> Result<Response, GetBlockError> {
    if params.use_rc_block {
        return handle_use_rc_block(state, params).await;
    }
    let (client_at_block, is_finalized) = if params.finalized {
        let client = state
            .client
            .at_current_block()
            .await
            .map_err(|e| GetBlockError::ClientAtBlockFailed(Box::new(e)))?;

        (client, true)
    } else {
        let best_hash = state
            .legacy_rpc
            .chain_get_block_hash(None)
            .await
            .map_err(GetBlockError::RpcCallFailed)?
            .ok_or_else(|| GetBlockError::HeaderFieldMissing("best block hash".to_string()))?;

        let (canonical_client, finalized_client) = tokio::try_join!(
            async {
                state
                    .client
                    .at_block(best_hash)
                    .await
                    .map_err(GetBlockError::from)
            },
            async {
                state
                    .client
                    .at_current_block()
                    .await
                    .map_err(|e| GetBlockError::ClientAtBlockFailed(Box::new(e)))
            }
        )?;

        let is_finalized = canonical_client.block_number() <= finalized_client.block_number();

        (canonical_client, is_finalized)
    };

    let response =
        build_head_block_response(&state, &client_at_block, &params, Some(is_finalized)).await?;

    Ok(Json(response).into_response())
}

async fn handle_use_rc_block(
    state: AppState,
    params: BlockHeadQueryParams,
) -> Result<Response, GetBlockError> {
    if state.chain_info.chain_type != ChainType::AssetHub {
        return Err(GetBlockError::UseRcBlockNotSupported);
    }

    let rc_rpc = state.get_relay_chain_rpc().await?;
    let rc_rpc_client = state.get_relay_chain_rpc_client().await?;

    // Determine which relay chain block to use (finalized or canonical head)
    let rc_hash = if params.finalized {
        rc_rpc
            .chain_get_finalized_head()
            .await
            .map_err(GetBlockError::RpcCallFailed)?
    } else {
        rc_rpc
            .chain_get_block_hash(None)
            .await
            .map_err(GetBlockError::RpcCallFailed)?
            .ok_or_else(|| GetBlockError::HeaderFieldMissing("canonical head hash".to_string()))?
    };

    let rc_resolved_block =
        utils::resolve_block_with_rpc(&rc_rpc_client, &rc_rpc, Some(utils::BlockId::Hash(rc_hash)))
            .await?;

    let ah_blocks = find_ah_blocks_in_rc_block(&state, &rc_resolved_block)
        .await
        .map_err(|e| GetBlockError::RcBlockError(Box::new(e)))?;

    if ah_blocks.is_empty() {
        return Ok(Json(json!([])).into_response());
    }

    let rc_block_number = rc_resolved_block.number.to_string();
    let rc_block_hash = rc_resolved_block.hash.clone();

    let results = futures::future::try_join_all(ah_blocks.into_iter().map(|ah_block| {
        let state = &state;
        let params = &params;
        let rc_block_hash = &rc_block_hash;
        let rc_block_number = &rc_block_number;
        async move {
            let client_at_block = state.client.at_block(ah_block.number).await?;

            let mut response = build_head_block_response(
                state,
                &client_at_block,
                params,
                Some(true), // For useRcBlock, blocks are always considered finalized
            )
            .await?;

            response.rc_block_hash = Some(rc_block_hash.clone());
            response.rc_block_number = Some(rc_block_number.clone());
            response.ah_timestamp = fetch_block_timestamp(&client_at_block).await;

            Ok::<_, GetBlockError>(response)
        }
    }))
    .await?;

    Ok(Json(json!(results)).into_response())
}

/// Build block response for a specific client_at_block
/// This is extracted from the main handler to allow reuse in useRcBlock logic
async fn build_head_block_response(
    state: &AppState,
    client_at_block: &super::common::BlockClient,
    params: &BlockHeadQueryParams,
    finalized: Option<bool>,
) -> Result<BlockResponse, GetBlockError> {
    let block_hash = format!("{:#x}", client_at_block.block_hash());
    let block_number = client_at_block.block_number();

    let header = client_at_block
        .block_header()
        .await
        .map_err(GetBlockError::BlockHeaderFailed)?;

    let parent_hash = format!("{:#x}", header.parent_hash);
    let state_root = format!("{:#x}", header.state_root);
    let extrinsics_root = format!("{:#x}", header.extrinsics_root);

    let logs = convert_digest_items_to_logs(&header.digest.logs);

    // The runtime that executed this block, which for a runtime upgrade is not the one
    // at its own hash. It is a client at the parent, so fees are queried through it too.
    let client_at_parent =
        utils::client_at_executing_runtime(client_at_block, header.parent_hash).await?;
    let executing_metadata = client_at_parent.metadata();

    let (author_id, extrinsics_result, events_result) = tokio::join!(
        extract_author(state, client_at_block, &logs, block_number),
        extract_extrinsics(state, client_at_block, &executing_metadata, block_number),
        fetch_block_events(state, client_at_block, &executing_metadata, block_number),
    );

    let extrinsics = extrinsics_result?;
    let block_events = events_result?;

    let CategorizedEvents {
        mut on_initialize,
        per_extrinsic: mut per_extrinsic_events,
        mut after_extrinsics,
        mut on_finalize,
        outcomes: extrinsic_outcomes,
    } = categorize_events(block_events, extrinsics.len());

    let mut extrinsics_with_events = extrinsics;
    associate_events_with_extrinsics(
        &mut extrinsics_with_events,
        &mut per_extrinsic_events,
        &extrinsic_outcomes,
    );

    // Populate fee info for signed extrinsics that pay fees (unless noFees=true)
    if !params.no_fees {
        let fee_indices: Vec<usize> = extrinsics_with_events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.signature.is_some() && e.pays_fee == Some(true))
            .map(|(i, _)| i)
            .collect();

        if !fee_indices.is_empty() {
            let spec_version = client_at_parent.spec_version();

            let fee_futures: Vec<_> = fee_indices
                .iter()
                .map(|&i| {
                    let extrinsic = &extrinsics_with_events[i];
                    extract_fee_info_for_extrinsic(
                        state,
                        &client_at_parent,
                        &extrinsic.raw_hex,
                        &extrinsic.events,
                        extrinsic_outcomes.get(i),
                        spec_version,
                        &state.chain_info.spec_name,
                    )
                })
                .collect();

            let fee_results = futures::future::join_all(fee_futures).await;

            for (idx, fee_info) in fee_indices.into_iter().zip(fee_results) {
                extrinsics_with_events[idx].info = fee_info;
            }
        }
    }

    if params.event_docs || params.extrinsic_docs || params.use_evm_format {
        if params.event_docs {
            add_docs_to_events(&mut on_initialize.events, &executing_metadata);
            add_docs_to_events(&mut after_extrinsics.events, &executing_metadata);
            add_docs_to_events(&mut on_finalize.events, &executing_metadata);

            for extrinsic in extrinsics_with_events.iter_mut() {
                add_docs_to_events(&mut extrinsic.events, &executing_metadata);
            }
        }

        if params.extrinsic_docs {
            for extrinsic in extrinsics_with_events.iter_mut() {
                add_docs_to_extrinsic(extrinsic, &executing_metadata);
            }
        }

        if params.use_evm_format {
            super::evm_format::apply_evm_format(&mut extrinsics_with_events, &executing_metadata);
        }
    }

    // Decode XCM messages if requested
    let decoded_xcm_msgs = if params.decoded_xcm_msgs {
        let decoder = XcmDecoder::new(
            state.chain_info.chain_type.clone(),
            &extrinsics_with_events,
            params.para_id,
        );
        Some(decoder.decode())
    } else {
        None
    };

    Ok(BlockResponse {
        number: block_number.to_string(),
        hash: block_hash,
        parent_hash,
        state_root,
        extrinsics_root,
        author_id,
        logs,
        on_initialize,
        partial: has_decode_errors(&extrinsics_with_events),
        extrinsics: extrinsics_with_events,
        after_extrinsics: (!after_extrinsics.events.is_empty()).then_some(after_extrinsics),
        on_finalize,
        finalized,
        decoded_xcm_msgs,
        rc_block_hash: None,
        rc_block_number: None,
        ah_timestamp: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_block_head_query_params_rejects_unknown_fields() {
        let json = r#"{"finalized": true, "unknownField": true}"#;
        let result: Result<BlockHeadQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn test_block_head_query_params_accepts_known_fields() {
        let json = r#"{
            "finalized": false,
            "eventDocs": true,
            "extrinsicDocs": true,
            "noFees": true,
            "decodedXcmMsgs": true,
            "paraId": 1000,
            "useRcBlock": true,
            "useEvmFormat": true
        }"#;
        let result: Result<BlockHeadQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_ok());
        let params = result.unwrap();
        assert!(!params.finalized);
        assert!(params.event_docs);
        assert!(params.extrinsic_docs);
        assert!(params.no_fees);
        assert!(params.decoded_xcm_msgs);
        assert_eq!(params.para_id, Some(1000));
        assert!(params.use_rc_block);
        assert!(params.use_evm_format);
    }

    #[test]
    fn test_block_head_query_params_rejects_snake_case_field() {
        let json = r#"{"event_docs": true}"#;
        let result: Result<BlockHeadQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }
}
