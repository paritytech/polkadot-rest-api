// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

//! Common block processing logic shared by block-related handlers.
//!
//! This module contains foundational utilities for block data:
//! - `BlockClient` type alias for working with blocks at specific heights
//! - Common error types used across multiple block endpoints
//! - Digest log decoding (PreRuntime, Consensus, Seal)
//! - Chain state queries (canonical hash, finalized head, validators)
//! - Block author extraction from consensus digests
//! - Documentation helpers for events

use crate::state::AppState;
use crate::utils::{self, hex_with_prefix};
use axum::{Json, http::StatusCode, response::IntoResponse};
use heck::ToUpperCamelCase;
use parity_scale_codec::Decode;
use serde_json::{Value, json};
use sp_core::crypto::{AccountId32, Ss58Codec};
use std::sync::Arc;
use subxt::config::substrate::DigestItem;
use subxt::{OnlineClient, OnlineClientAtBlock, SubstrateConfig, error::OnlineClientAtBlockError};
use subxt_rpcs::{RpcClient, rpc_params};
use thiserror::Error;

use serde::Serialize;

use super::docs::Docs;
use super::types::{DigestLog, Event, ExtrinsicInfo, ExtrinsicOutcome, GetBlockError};
use heck::ToSnakeCase;

/// Relay chain block header response
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RcBlockHeaderResponse {
    pub parent_hash: String,
    pub number: String,
    pub state_root: String,
    pub extrinsics_root: String,
    pub digest: serde_json::Value,
}

/// Type alias for the ClientAtBlock type used throughout the codebase.
/// This represents a client pinned to a specific block height with access to
/// storage, extrinsics, and metadata for that block.
pub type BlockClient = OnlineClientAtBlock<SubstrateConfig>;

// ================================================================================================
// Common Error Types
// ================================================================================================

/// Common errors that appear across multiple block-related endpoints.
///
/// This enum consolidates frequently repeated error variants to reduce code duplication.
/// Endpoint-specific error types can include these variants via composition or wrapping.
#[derive(Debug, Error)]
pub enum CommonBlockError {
    #[error("Invalid block parameter")]
    InvalidBlockParam(#[from] utils::BlockIdParseError),

    #[error("Block resolution failed")]
    BlockResolveFailed(#[from] utils::BlockResolveError),

    #[error("Failed to get client at block: {0}")]
    ClientAtBlockFailed(#[source] Box<OnlineClientAtBlockError>),

    #[error("Failed to fetch storage: {0}")]
    StorageFetchFailed(String),

    #[error("Failed to decode events: {0}")]
    EventsDecodeFailed(String),
}

impl From<utils::AtBlockError> for CommonBlockError {
    fn from(err: utils::AtBlockError) -> Self {
        match err {
            utils::AtBlockError::BlockNotFound(msg) => {
                CommonBlockError::BlockResolveFailed(utils::BlockResolveError::NotFound(msg))
            }
            utils::AtBlockError::Client(e) => CommonBlockError::ClientAtBlockFailed(Box::new(e)),
        }
    }
}

impl From<subxt::error::OnlineClientAtBlockError> for CommonBlockError {
    fn from(err: subxt::error::OnlineClientAtBlockError) -> Self {
        CommonBlockError::from(utils::AtBlockError::from(err))
    }
}

impl IntoResponse for CommonBlockError {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match &self {
            CommonBlockError::InvalidBlockParam(_) => (StatusCode::BAD_REQUEST, self.to_string()),
            CommonBlockError::BlockResolveFailed(inner) => (inner.status_code(), inner.to_string()),
            CommonBlockError::ClientAtBlockFailed(err) => {
                if utils::is_online_client_at_block_disconnected(err.as_ref()) {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Service temporarily unavailable".to_string(),
                    )
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                }
            }
            CommonBlockError::StorageFetchFailed(_) | CommonBlockError::EventsDecodeFailed(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
            }
        };

        let body = Json(json!({
            "error": message,
        }));

        (status, body).into_response()
    }
}

// ================================================================================================
// Digest Processing
// ================================================================================================

pub fn convert_digest_items_to_logs(items: &[DigestItem]) -> Vec<DigestLog> {
    items
        .iter()
        .map(|item| match item {
            DigestItem::PreRuntime(engine_id, data) => DigestLog {
                log_type: "PreRuntime".to_string(),
                index: "6".to_string(),
                value: json!([hex_with_prefix(engine_id), hex_with_prefix(data)]),
            },
            DigestItem::Consensus(engine_id, data) => DigestLog {
                log_type: "Consensus".to_string(),
                index: "4".to_string(),
                value: json!([hex_with_prefix(engine_id), hex_with_prefix(data)]),
            },
            DigestItem::Seal(engine_id, data) => DigestLog {
                log_type: "Seal".to_string(),
                index: "5".to_string(),
                value: json!([hex_with_prefix(engine_id), hex_with_prefix(data)]),
            },
            DigestItem::RuntimeEnvironmentUpdated => DigestLog {
                log_type: "RuntimeEnvironmentUpdated".to_string(),
                index: "8".to_string(),
                value: Value::Null,
            },
            DigestItem::Other(data) => DigestLog {
                log_type: "Other".to_string(),
                index: "0".to_string(),
                value: json!(hex_with_prefix(data)),
            },
        })
        .collect()
}

// ================================================================================================
// Block Header & Chain State
// ================================================================================================

/// Fetch validator set from chain state at a specific block
pub async fn get_validators_at_block(
    client_at_block: &BlockClient,
) -> Result<Vec<AccountId32>, GetBlockError> {
    use crate::handlers::runtime_queries::session;

    session::get_validators(client_at_block).await.map_err(|e| {
        tracing::debug!("Failed to get validators: {:?}", e);
        match e {
            session::SessionStorageError::NoValidatorsFound => GetBlockError::StorageDecodeFailed(
                parity_scale_codec::Error::from("no validators found in storage"),
            ),
            _ => GetBlockError::StorageDecodeFailed(parity_scale_codec::Error::from(
                "Failed to decode validators",
            )),
        }
    })
}

/// Extract author ID from block header digest logs by mapping authority index to validator
pub async fn extract_author(
    state: &AppState,
    client_at_block: &BlockClient,
    logs: &[DigestLog],
    block_number: u64,
) -> Option<String> {
    extract_author_with_prefix(
        client_at_block,
        logs,
        state.chain_info.ss58_prefix,
        block_number,
    )
    .await
}

/// Extract author ID from block header digest logs by mapping authority index to validator.
/// This is the core implementation that accepts ss58_prefix directly.
pub async fn extract_author_with_prefix(
    client_at_block: &BlockClient,
    logs: &[DigestLog],
    ss58_prefix: u16,
    block_number: u64,
) -> Option<String> {
    use sp_consensus_babe::digests::PreDigest;

    const BABE_ENGINE: &[u8] = b"BABE";
    const AURA_ENGINE: &[u8] = b"aura";
    const POW_ENGINE: &[u8] = b"pow_";

    // Fetch validators once for this block
    let validators = match get_validators_at_block(client_at_block).await {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(
                "Failed to get validators for block {:?}: {:?}",
                block_number,
                e
            );
            return None;
        }
    };

    // Check PreRuntime logs for BABE/Aura
    for log in logs {
        if log.log_type == "PreRuntime"
            && let Some(arr) = log.value.as_array()
            && arr.len() >= 2
        {
            let engine_id_hex = arr[0].as_str()?;
            let payload_hex = arr[1].as_str()?;
            let payload = hex::decode(payload_hex.strip_prefix("0x")?).ok()?;

            // Decode hex-encoded engine ID to bytes for comparison
            let engine_id_bytes = hex::decode(engine_id_hex.strip_prefix("0x")?).ok()?;

            match engine_id_bytes.as_slice() {
                BABE_ENGINE => {
                    if payload.is_empty() {
                        continue;
                    }

                    // The payload has already been decoded from SCALE in decode_consensus_digest
                    // So we can decode the PreDigest directly without skipping compact length
                    let mut cursor = &payload[..];
                    let pre_digest = PreDigest::decode(&mut cursor).ok()?;
                    let authority_index = pre_digest.authority_index() as usize;
                    let author = validators.get(authority_index)?;

                    // Convert to SS58 format
                    return Some(author.clone().to_ss58check_with_version(ss58_prefix.into()));
                }
                AURA_ENGINE => {
                    // Aura: slot_number (u64 LE), calculate index = slot % validator_count
                    if payload.len() >= 8 {
                        let slot = u64::from_le_bytes([
                            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5],
                            payload[6], payload[7],
                        ]) as usize;

                        let index = slot % validators.len();
                        let author = validators.get(index)?;

                        // Convert to SS58 format
                        return Some(author.clone().to_ss58check_with_version(ss58_prefix.into()));
                    }
                }
                _ => continue,
            }
        }
    }

    // Check Consensus logs for PoW
    for log in logs {
        if log.log_type == "Consensus"
            && let Some(arr) = log.value.as_array()
            && arr.len() >= 2
        {
            let engine_id_hex = arr[0].as_str()?;
            let payload_hex = arr[1].as_str()?;

            // Decode hex-encoded engine ID to bytes for comparison
            let engine_id_bytes = hex::decode(engine_id_hex.strip_prefix("0x")?).ok()?;

            if engine_id_bytes.as_slice() == POW_ENGINE {
                // PoW: author is directly in payload (32-byte AccountId)
                let payload = hex::decode(payload_hex.strip_prefix("0x")?).ok()?;
                if payload.len() == 32 {
                    // Payload is exactly 32 bytes, convert directly to AccountId32
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&payload);
                    let account_id = AccountId32::from(arr);
                    return Some(account_id.to_ss58check_with_version(ss58_prefix.into()));
                } else {
                    tracing::debug!(
                        "PoW payload has unexpected length: {} bytes (expected 32)",
                        payload.len()
                    );
                }
            }
        }
    }

    None
}

// ================================================================================================
// Documentation Helpers
// ================================================================================================

/// Add documentation to events if eventDocs is enabled
pub fn add_docs_to_events(events: &mut [Event], metadata: &subxt::Metadata) {
    for event in events.iter_mut() {
        // Pallet names in metadata are PascalCase, but our pallet names are lowerCamelCase
        // We need to convert back: "system" -> "System", "balances" -> "Balances"
        let pallet_name = event.method.pallet.to_upper_camel_case();
        event.docs = Docs::for_event_subxt(metadata, &pallet_name, &event.method.method)
            .map(|d| d.to_string());
    }
}

/// Add documentation to a single extrinsic if extrinsicDocs is enabled
pub fn add_docs_to_extrinsic(extrinsic: &mut ExtrinsicInfo, metadata: &subxt::Metadata) {
    let Some(method) = &extrinsic.method else {
        return;
    };
    let pallet_name = method.pallet.to_upper_camel_case();
    let method_name = method.method.to_snake_case();
    extrinsic.docs =
        Docs::for_call_subxt(metadata, &pallet_name, &method_name).map(|d| d.to_string());
}

/// Associate events and outcomes with extrinsics.
///
/// This function takes the categorized events and outcomes and attaches them
/// to the corresponding extrinsics in-place. Events are moved, not cloned.
pub fn associate_events_with_extrinsics(
    extrinsics: &mut [ExtrinsicInfo],
    per_extrinsic_events: &mut [Vec<Event>],
    extrinsic_outcomes: &[ExtrinsicOutcome],
) {
    for (i, outcome) in extrinsic_outcomes.iter().enumerate() {
        if let Some(extrinsic) = extrinsics.get_mut(i) {
            if let Some(events) = per_extrinsic_events.get_mut(i) {
                extrinsic.events = std::mem::take(events);
            }
            extrinsic.success = outcome.success;
            // An undecodable entry has no signature to read, so only the events know.
            if extrinsic.signature.is_some() || extrinsic.decode_error.is_some() {
                if outcome.pays_fee.is_some() {
                    extrinsic.pays_fee = outcome.pays_fee;
                }
            } else {
                extrinsic.pays_fee = Some(false);
            }
        }
    }
}

// ================================================================================================
// Range Parsing
// ================================================================================================

/// Error type for range parsing
#[derive(Debug, Clone, Copy)]
pub enum RangeParseError {
    InvalidFormat,
    InvalidMin,
    InvalidMax,
    MinGreaterThanOrEqualToMax,
    RangeTooLarge,
}

impl From<RangeParseError> for GetBlockError {
    fn from(err: RangeParseError) -> Self {
        match err {
            RangeParseError::InvalidFormat => GetBlockError::InvalidRangeFormat,
            RangeParseError::InvalidMin => GetBlockError::InvalidRangeMin,
            RangeParseError::InvalidMax => GetBlockError::InvalidRangeMax,
            RangeParseError::MinGreaterThanOrEqualToMax => GetBlockError::InvalidRangeMinMax,
            RangeParseError::RangeTooLarge => GetBlockError::RangeTooLarge,
        }
    }
}

pub fn parse_range(range: &str) -> Result<(u64, u64), RangeParseError> {
    let parts: Vec<_> = range.split('-').collect();
    if parts.len() != 2 {
        return Err(RangeParseError::InvalidFormat);
    }

    let start_str = parts[0].trim();
    let end_str = parts[1].trim();

    if start_str.is_empty() || end_str.is_empty() {
        return Err(RangeParseError::InvalidFormat);
    }

    let start: u64 = start_str.parse().map_err(|_| RangeParseError::InvalidMin)?;
    let end: u64 = end_str.parse().map_err(|_| RangeParseError::InvalidMax)?;

    if start >= end {
        return Err(RangeParseError::MinGreaterThanOrEqualToMax);
    }

    let count = end
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .ok_or(RangeParseError::RangeTooLarge)?;

    if count > 500 {
        return Err(RangeParseError::RangeTooLarge);
    }

    Ok((start, end))
}

// ================================================================================================
// Relay Chain State Queries
// ================================================================================================

pub async fn get_finalized_block_number_with_rpc(
    legacy_rpc: &Arc<crate::state::SubstrateLegacyRpc>,
    rpc_client: &Arc<RpcClient>,
) -> Result<u64, GetBlockError> {
    let finalized_hash = legacy_rpc
        .chain_get_finalized_head()
        .await
        .map_err(GetBlockError::FinalizedHeadFailed)?;

    let finalized_hash_str = format!("0x{}", hex::encode(finalized_hash.0));

    let header_json: serde_json::Value = rpc_client
        .request("chain_getHeader", rpc_params![finalized_hash_str])
        .await
        .map_err(GetBlockError::HeaderFetchFailed)?;

    let number_hex = header_json
        .get("number")
        .and_then(|v| v.as_str())
        .ok_or_else(|| GetBlockError::HeaderFieldMissing("number".to_string()))?;

    let number = u64::from_str_radix(number_hex.trim_start_matches("0x"), 16)
        .map_err(|_| GetBlockError::HeaderFieldMissing("number (invalid format)".to_string()))?;

    Ok(number)
}

pub async fn get_canonical_hash_at_number_with_rpc(
    legacy_rpc: &Arc<crate::state::SubstrateLegacyRpc>,
    block_number: u64,
) -> Result<Option<String>, GetBlockError> {
    let hash = legacy_rpc
        .chain_get_block_hash(Some(block_number.into()))
        .await
        .map_err(GetBlockError::CanonicalHashFailed)?;

    Ok(hash.map(|h| format!("0x{}", hex::encode(h.0))))
}

// ================================================================================================
// Generic Block Response Builder
// ================================================================================================

use super::decode::XcmDecoder;
use super::processing::{
    CategorizedEvents, categorize_events, extract_extrinsics_with_prefix,
    extract_fee_info_for_extrinsic, fetch_block_events_with_prefix,
};
use super::types::{BlockBuildParams, BlockResponse, has_decode_errors};
use polkadot_rest_api_config::ChainType;

/// Context for building a block response.
pub struct BlockBuildContext<'a> {
    /// Application state (needed for fee extraction)
    pub state: &'a AppState,
    /// OnlineClient for Subxt 0.50 APIs (finalized head, canonical hash, fee queries)
    pub client: &'a Arc<OnlineClient<SubstrateConfig>>,
    /// Legacy RPC methods for the *same* chain as `client`, used to fetch raw block bodies
    pub legacy_rpc: &'a crate::state::SubstrateLegacyRpc,
    /// SS58 prefix for address encoding
    pub ss58_prefix: u16,
    /// Chain type for XCM decoding
    pub chain_type: ChainType,
    /// Runtime spec name for fee cache lookup
    pub spec_name: String,
}

/// Build a block response using the generic context.
pub async fn build_block_response_generic(
    ctx: &BlockBuildContext<'_>,
    client_at_block: &BlockClient,
    block_hash: &str,
    block_number: u64,
    queried_by_hash: bool,
    params: &BlockBuildParams,
    include_finalized: bool,
) -> Result<BlockResponse, GetBlockError> {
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

    let (author_id, extrinsics_result, events_result, finalized_result, canonical_hash_result) = tokio::join!(
        extract_author_with_prefix(client_at_block, &logs, ctx.ss58_prefix, block_number),
        extract_extrinsics_with_prefix(
            ctx.ss58_prefix,
            ctx.legacy_rpc,
            client_at_block,
            &executing_metadata,
            block_number
        ),
        fetch_block_events_with_prefix(
            ctx.ss58_prefix,
            client_at_block,
            &executing_metadata,
            block_number
        ),
        async {
            if include_finalized {
                Some(
                    ctx.client
                        .at_current_block()
                        .await
                        .map(|b| b.block_number())
                        .map_err(|e| GetBlockError::ClientAtBlockFailed(Box::new(e))),
                )
            } else {
                None
            }
        },
        async {
            if queried_by_hash && include_finalized {
                let hash = ctx
                    .client
                    .at_block(block_number)
                    .await
                    .ok()
                    .map(|b| format!("{:#x}", b.block_hash()));
                Some(Ok::<_, GetBlockError>(hash))
            } else {
                None
            }
        },
    );

    let extrinsics = extrinsics_result?;
    let block_events = events_result?;

    let finalized = if let Some(finalized_result) = finalized_result {
        match finalized_result {
            Ok(finalized_number) => {
                if block_number <= finalized_number {
                    if queried_by_hash {
                        if let Some(canonical_result) = canonical_hash_result {
                            match canonical_result {
                                Ok(Some(canonical_hash)) => Some(canonical_hash == block_hash),
                                Ok(None) => Some(false),
                                Err(e) => {
                                    tracing::debug!(
                                        "Failed to fetch canonical hash for block: {e:?}"
                                    );
                                    Some(false)
                                }
                            }
                        } else {
                            Some(true)
                        }
                    } else {
                        Some(true)
                    }
                } else {
                    Some(false)
                }
            }
            Err(e) => {
                tracing::debug!("Failed to get finalized block number: {e:?}");
                None
            }
        }
    } else {
        None
    };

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
                        ctx.state,
                        &client_at_parent,
                        &extrinsic.raw_hex,
                        &extrinsic.events,
                        extrinsic_outcomes.get(i),
                        spec_version,
                        &ctx.spec_name,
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

    let decoded_xcm_msgs = if params.decoded_xcm_msgs {
        let decoder = XcmDecoder::new(
            ctx.chain_type.clone(),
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
        finalized,
        decoded_xcm_msgs,
        rc_block_hash: None,
        rc_block_number: None,
        ah_timestamp: None,
    })
}
