// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::extractors::JsonQuery;
use crate::handlers::blocks::common::{
    BlockClient, add_docs_to_events, add_docs_to_extrinsic, associate_events_with_extrinsics,
    convert_digest_items_to_logs, extract_author_with_prefix,
    get_canonical_hash_at_number_with_rpc, get_finalized_block_number_with_rpc, parse_range,
};
use crate::handlers::blocks::decode::XcmDecoder;
use crate::handlers::blocks::processing::{
    CategorizedEvents, categorize_events, extract_extrinsics_with_prefix,
    extract_fee_info_for_extrinsic, fetch_block_events_with_prefix,
};
use crate::handlers::blocks::types::{
    BlockQueryParams, BlockResponse, GetBlockError, has_decode_errors,
};
use crate::state::AppState;
use crate::utils;
use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Deserialize;

/// Query parameters for GET /rc/blocks endpoint
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RcBlocksRangeQueryParams {
    /// Range of blocks to fetch
    pub range: Option<String>,
    /// Include documentation for events
    #[serde(default)]
    pub event_docs: bool,
    /// Include documentation for extrinsics
    #[serde(default)]
    pub extrinsic_docs: bool,
    /// Skip fee calculation
    #[serde(default)]
    pub no_fees: bool,
    /// When true, decode and include XCM messages from the block's extrinsics
    #[serde(default)]
    pub decoded_xcm_msgs: bool,
    /// Filter messages by parachain ID
    #[serde(default)]
    pub para_id: Option<u32>,
}

/// Handler for GET /rc/blocks
///
/// Returns a collection of Relay Chain blocks given a numeric range.
///
/// Query Parameters:
/// - `range` (required): Range of block numbers (e.g., "100-200"). Max 500 blocks.
/// - `eventDocs` (boolean, default: false): Include documentation for events
/// - `extrinsicDocs` (boolean, default: false): Include documentation for extrinsics
/// - `noFees` (boolean, default: false): Skip fee calculation
/// - `decodedXcmMsgs` (boolean, default: false): Decode and include XCM messages
/// - `paraId` (number, optional): Filter XCM messages by parachain ID
#[utoipa::path(
    get,
    path = "/v1/rc/blocks",
    tag = "rc",
    summary = "RC get blocks by range",
    description = "Returns relay chain blocks within a specified range (max 500 blocks). An entry that could not be decoded is still returned at its own index, with `decodeError` set, no `method` or `args`, and `era` as an empty object, and the response carries `partial: true`; its `events`, `success` and `paysFee` come from the block's events, and `success` is false when the block carried no outcome event for that index. Events emitted after the last extrinsic, by the FRAME poll hook or a multi block migration, are returned in a separate `afterExtrinsics` object, omitted when the block has none.",
    params(
        ("range" = Option<String>, Query, description = "Block range (e.g., '100-200')"),
        ("eventDocs" = Option<bool>, Query, description = "Include event documentation"),
        ("extrinsicDocs" = Option<bool>, Query, description = "Include extrinsic documentation"),
        ("noFees" = Option<bool>, Query, description = "Skip fee calculation"),
        ("decodedXcmMsgs" = Option<bool>, Query, description = "Decode and include XCM messages"),
        ("paraId" = Option<u32>, Query, description = "Filter XCM messages by parachain ID")
    ),
    responses(
        (status = 200, description = "Relay chain blocks", body = Object),
        (status = 400, description = "Invalid range or missing parameter"),
        (status = 503, description = "Relay chain not configured"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_rc_blocks(
    State(state): State<AppState>,
    JsonQuery(params): JsonQuery<RcBlocksRangeQueryParams>,
) -> Result<Response, GetBlockError> {
    let range_str = params.range.clone().ok_or(GetBlockError::MissingRange)?;

    let (start, end) = parse_range(&range_str)?;

    let relay_client = state.get_relay_chain_client().await?;
    let relay_rpc_client = state.get_relay_chain_rpc_client().await?;
    let relay_chain_rpc = state.get_relay_chain_rpc().await?;

    let relay_chain_info = state.get_relay_chain_info().await?;

    let base_params = BlockQueryParams {
        event_docs: params.event_docs,
        extrinsic_docs: params.extrinsic_docs,
        no_fees: params.no_fees,
        finalized_key: true, // RC blocks endpoint includes finalized field
        decoded_xcm_msgs: params.decoded_xcm_msgs,
        para_id: params.para_id,
        ..BlockQueryParams::default()
    };

    let finalized_block_number =
        get_finalized_block_number_with_rpc(&relay_chain_rpc, &relay_rpc_client).await?;

    let concurrency = state.config.express.block_fetch_concurrency;

    let blocks: Vec<BlockResponse> = stream::iter(start..=end)
        .map(|number| {
            let relay_client = relay_client.clone();
            let relay_chain_rpc = relay_chain_rpc.clone();
            let relay_chain_info = relay_chain_info.clone();
            let params = base_params.clone();
            let state = state.clone();
            async move {
                let client_at_block = relay_client.at_block(number).await?;

                let block_hash = format!("{:#x}", client_at_block.block_hash());

                let is_finalized = if number <= finalized_block_number {
                    match get_canonical_hash_at_number_with_rpc(&relay_chain_rpc, number).await? {
                        Some(canonical_hash) => canonical_hash == block_hash,
                        None => false,
                    }
                } else {
                    false
                };

                build_rc_block_response(
                    &state,
                    &relay_chain_info,
                    &block_hash,
                    number,
                    &client_at_block,
                    &params,
                    is_finalized,
                )
                .await
            }
        })
        .buffered(concurrency)
        .try_collect()
        .await?;

    Ok(Json(blocks).into_response())
}

/// Build a BlockResponse for a Relay Chain block
async fn build_rc_block_response(
    state: &AppState,
    relay_chain_info: &crate::state::ChainInfo,
    block_hash: &str,
    block_number: u64,
    client_at_block: &BlockClient,
    params: &BlockQueryParams,
    is_finalized: bool,
) -> Result<BlockResponse, GetBlockError> {
    let ss58_prefix = relay_chain_info.ss58_prefix;
    let relay_rpc = state.get_relay_chain_rpc().await?;

    let header = client_at_block
        .block_header()
        .await
        .map_err(GetBlockError::BlockHeaderFailed)?;

    let parent_hash = format!("{:#x}", header.parent_hash);
    let state_root = format!("{:#x}", header.state_root);
    let extrinsics_root = format!("{:#x}", header.extrinsics_root);

    let logs = convert_digest_items_to_logs(&header.digest.logs);

    let author_id =
        extract_author_with_prefix(client_at_block, &logs, ss58_prefix, block_number).await;

    // The runtime that executed this block, which for a runtime upgrade is not the one
    // at its own hash. It is a client at the parent, so fees are queried through it too.
    let client_at_parent =
        utils::client_at_executing_runtime(client_at_block, header.parent_hash).await?;
    let executing_metadata = client_at_parent.metadata();

    let (extrinsics_result, events_result) = tokio::join!(
        extract_extrinsics_with_prefix(
            ss58_prefix,
            &relay_rpc,
            client_at_block,
            &executing_metadata,
            block_number
        ),
        fetch_block_events_with_prefix(
            ss58_prefix,
            client_at_block,
            &executing_metadata,
            block_number
        ),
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
                        &relay_chain_info.spec_name,
                    )
                })
                .collect();

            let fee_results = futures::future::join_all(fee_futures).await;

            for (idx, fee_info) in fee_indices.into_iter().zip(fee_results) {
                extrinsics_with_events[idx].info = fee_info;
            }
        }
    }

    if params.event_docs || params.extrinsic_docs {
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
    }

    let decoded_xcm_msgs = if params.decoded_xcm_msgs {
        let decoder = XcmDecoder::new(
            relay_chain_info.chain_type.clone(),
            &extrinsics_with_events,
            params.para_id,
        );
        Some(decoder.decode())
    } else {
        None
    };

    Ok(BlockResponse {
        number: block_number.to_string(),
        hash: block_hash.to_string(),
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
        finalized: Some(is_finalized),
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
    fn test_rc_blocks_range_query_params_rejects_unknown_fields() {
        let json = r#"{"range": "100-200", "unknownField": true}"#;
        let result: Result<RcBlocksRangeQueryParams, _> = serde_json::from_str(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("unknown field"));
    }
}
