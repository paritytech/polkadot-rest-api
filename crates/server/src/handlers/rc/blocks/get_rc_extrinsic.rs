// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

//! Handler for GET /rc/blocks/{blockId}/extrinsics/{extrinsicIndex} endpoint.
//!
//! This module provides the handler for fetching a specific extrinsic by its index
//! within a Relay Chain block.

use crate::extractors::JsonQuery;
use crate::handlers::blocks::common::{
    add_docs_to_events, add_docs_to_extrinsic, associate_events_with_extrinsics,
};
use crate::handlers::blocks::processing::{
    CategorizedEvents, categorize_events, extract_extrinsics_with_prefix,
    extract_fee_info_for_extrinsic, fetch_block_events_with_prefix,
};
use crate::handlers::blocks::types::{
    BlockIdentifiers, ExtrinsicIndexResponse, ExtrinsicPathParams, ExtrinsicQueryParams,
    GetBlockError,
};
use crate::state::AppState;
use crate::utils;
use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};

/// Handler for GET /rc/blocks/{blockId}/extrinsics/{extrinsicIndex}
///
/// Returns a specific extrinsic from a Relay Chain block by its index
///
/// Query Parameters:
/// - `eventDocs` (boolean, default: false): Include documentation for events
/// - `extrinsicDocs` (boolean, default: false): Include documentation for extrinsics
/// - `noFees` (boolean, default: false): Skip fee calculation (info will be empty object)
#[utoipa::path(
    get,
    path = "/v1/rc/blocks/{blockId}/extrinsics/{extrinsicIndex}",
    tag = "rc",
    summary = "RC get extrinsic by index",
    description = "Returns a specific extrinsic from a relay chain block by its index. If that entry could not be decoded it is still returned, with `decodeError` set, no `method` or `args`, and `era` as an empty object; its `events`, `success` and `paysFee` come from the block's events, and `success` is false when the block carried no outcome event for that index.",
    params(
        ("blockId" = String, Path, description = "Block height number or block hash"),
        ("extrinsicIndex" = String, Path, description = "Index of the extrinsic in the block"),
        ("eventDocs" = Option<bool>, Query, description = "Include event documentation"),
        ("extrinsicDocs" = Option<bool>, Query, description = "Include extrinsic documentation"),
        ("noFees" = Option<bool>, Query, description = "Skip fee calculation")
    ),
    responses(
        (status = 200, description = "Extrinsic details", body = Object),
        (status = 400, description = "Invalid block ID or extrinsic index"),
        (status = 503, description = "Relay chain not configured"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_rc_extrinsic(
    State(state): State<AppState>,
    Path(path_params): Path<ExtrinsicPathParams>,
    JsonQuery(params): JsonQuery<ExtrinsicQueryParams>,
) -> Result<impl IntoResponse, GetBlockError> {
    let extrinsic_index: usize = path_params
        .extrinsic_index
        .parse()
        .map_err(|_| GetBlockError::InvalidExtrinsicIndex(path_params.extrinsic_index.clone()))?;

    let relay_client = state.get_relay_chain_client().await?;
    let relay_rpc = state.get_relay_chain_rpc().await?;
    let relay_chain_info = state.get_relay_chain_info().await?;

    let ss58_prefix = relay_chain_info.ss58_prefix;

    let client_at_block =
        utils::resolve_client_at_block(relay_client.as_ref(), Some(&path_params.block_id)).await?;

    let block_hash = format!("{:#x}", client_at_block.block_hash());
    let block_number = client_at_block.block_number();

    let header = client_at_block
        .block_header()
        .await
        .map_err(GetBlockError::BlockHeaderFailed)?;

    // The runtime that executed this block, which for a runtime upgrade is not the one
    // at its own hash. It is a client at the parent, so fees are queried through it too.
    let client_at_parent =
        utils::client_at_executing_runtime(&client_at_block, header.parent_hash).await?;
    let executing_metadata = client_at_parent.metadata();

    let (extrinsics_result, events_result) = tokio::join!(
        extract_extrinsics_with_prefix(
            ss58_prefix,
            &relay_rpc,
            &client_at_block,
            &executing_metadata,
            block_number
        ),
        fetch_block_events_with_prefix(
            ss58_prefix,
            &client_at_block,
            &executing_metadata,
            block_number
        ),
    );

    let extrinsics = extrinsics_result?;
    let block_events = events_result?;

    if extrinsic_index >= extrinsics.len() {
        return Err(GetBlockError::ExtrinsicIndexNotFound);
    }

    let CategorizedEvents {
        per_extrinsic: mut per_extrinsic_events,
        outcomes: extrinsic_outcomes,
        ..
    } = categorize_events(block_events, extrinsics.len());

    let mut extrinsics_with_events = extrinsics;
    associate_events_with_extrinsics(
        &mut extrinsics_with_events,
        &mut per_extrinsic_events,
        &extrinsic_outcomes,
    );

    let mut extrinsic = extrinsics_with_events
        .into_iter()
        .nth(extrinsic_index)
        .ok_or(GetBlockError::ExtrinsicIndexNotFound)?;

    if !params.no_fees && extrinsic.signature.is_some() && extrinsic.pays_fee == Some(true) {
        let spec_version = client_at_parent.spec_version();

        let fee_info = extract_fee_info_for_extrinsic(
            &state,
            &client_at_parent,
            &extrinsic.raw_hex,
            &extrinsic.events,
            extrinsic_outcomes.get(extrinsic_index),
            spec_version,
            &relay_chain_info.spec_name,
        )
        .await;

        extrinsic.info = fee_info;
    }

    if params.event_docs || params.extrinsic_docs {
        if params.event_docs {
            add_docs_to_events(&mut extrinsic.events, &executing_metadata);
        }

        if params.extrinsic_docs {
            add_docs_to_extrinsic(&mut extrinsic, &executing_metadata);
        }
    }

    let response = ExtrinsicIndexResponse {
        at: BlockIdentifiers {
            height: block_number.to_string(),
            hash: block_hash,
        },
        extrinsics: extrinsic,
        rc_block_hash: None,
        rc_block_number: None,
        ah_timestamp: None,
    };

    Ok(Json(response))
}
