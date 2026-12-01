// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

use super::types::{
    AccountsError, BlockInfo, EraPayouts, StakingPayoutsQueryParams, StakingPayoutsResponse,
};
use super::utils::validate_and_parse_address;
use crate::consts::get_migration_boundaries;
use crate::extractors::JsonQuery;
use crate::handlers::common::accounts::{
    RawStakingPayouts, StakingPayoutsParams, query_staking_payouts,
};
use crate::state::{AppState, RelayChainError};
use crate::utils::{self, fetch_block_timestamp, find_ah_blocks_in_rc_block};
use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use polkadot_rest_api_config::ChainType;
use serde_json::json;
use sp_core::crypto::AccountId32;

// ================================================================================================
// Main Handler
// ================================================================================================

/// Handler for GET /accounts/{accountId}/staking-payouts
///
/// Returns staking payout information for a given account address.
///
/// Query Parameters:
/// - `at` (optional): Block identifier (hash or height) - defaults to latest finalized
/// - `depth` (optional): Number of eras to query (default: 1)
/// - `era` (optional): The era to query at (default: active_era - 1)
/// - `unclaimedOnly` (optional): Only show unclaimed rewards (default: true)
/// - `useRcBlock` (optional): When true, treat 'at' as relay chain block identifier
#[utoipa::path(
    get,
    path = "/v1/accounts/{accountId}/staking-payouts",
    tag = "accounts",
    summary = "Account staking payouts",
    description = "Returns staking payout history for a given account including era rewards and claimed status.",
    params(
        ("accountId" = String, Path, description = "SS58-encoded stash account address"),
        ("at" = Option<String>, Query, description = "Block hash or number to query at"),
        ("depth" = Option<String>, Query, description = "Number of eras to query (default: 1)"),
        ("era" = Option<String>, Query, description = "The era to query at (default: active_era - 1)"),
        ("unclaimedOnly" = Option<bool>, Query, description = "Only show unclaimed rewards (default: true)"),
        ("useRcBlock" = Option<bool>, Query, description = "Treat 'at' as relay chain block identifier")
    ),
    responses(
        (status = 200, description = "Staking payout information", body = StakingPayoutsResponse),
        (status = 400, description = "Invalid parameters"),
        (status = 503, description = "Service unavailable"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_staking_payouts(
    State(state): State<AppState>,
    Path(account_id): Path<String>,
    JsonQuery(params): JsonQuery<StakingPayoutsQueryParams>,
) -> Result<Response, AccountsError> {
    let account = validate_and_parse_address(&account_id)?;

    if params.use_rc_block {
        return handle_use_rc_block(state, account, params).await;
    }

    let block_id = params
        .at
        .clone()
        .map(|s| s.parse::<utils::BlockId>())
        .transpose()?;
    let resolved_block = utils::resolve_block(&state, block_id).await?;

    let client_at_block = utils::resolve_client_at_block(&state.client, params.at.as_ref()).await?;

    let staking_params = StakingPayoutsParams {
        depth: params.depth,
        era: params.era,
        unclaimed_only: params.unclaimed_only,
    };

    // Create relay chain client for migration-aware era splitting
    let relay_at_block = create_relay_client_for_migration(&state).await?;

    let raw_payouts = query_staking_payouts(
        &client_at_block,
        &account,
        &resolved_block,
        &staking_params,
        state.chain_info.ss58_prefix,
        &state.chain_info.spec_name,
        relay_at_block.as_ref(),
    )
    .await?;

    let response = format_response(&raw_payouts, None, None, None);

    Ok(Json(response).into_response())
}

/// Create a relay chain client at a block just before the migration started.
///
/// `Ok(None)` means there is genuinely nothing to do: the chain has no migration boundaries, or
/// no relay chain is configured. A relay chain that is configured but could not be reached is an
/// error instead. Treating that as absence computes the payouts as if no migration had happened,
/// which under-reports them with a 200, exactly the failure #423 fixed elsewhere in this handler.
async fn create_relay_client_for_migration(
    state: &AppState,
) -> Result<Option<subxt::OnlineClientAtBlock<subxt::SubstrateConfig>>, AccountsError> {
    let Some(boundaries) = get_migration_boundaries(&state.chain_info.spec_name) else {
        return Ok(None);
    };

    let relay_client = match state.get_relay_chain_client().await {
        Ok(client) => client,
        Err(RelayChainError::NotConfigured) => return Ok(None),
        Err(err) => return Err(err.into()),
    };

    let relay_at_block = relay_client
        .at_block(boundaries.relay_migration_started_at as u64 - 1)
        .await
        .map_err(|err| AccountsError::ClientAtBlockFailed(Box::new(err)))?;

    Ok(Some(relay_at_block))
}

// ================================================================================================
// Response Formatting
// ================================================================================================

fn format_response(
    raw: &RawStakingPayouts,
    rc_block_hash: Option<String>,
    rc_block_number: Option<String>,
    ah_timestamp: Option<String>,
) -> StakingPayoutsResponse {
    let eras_payouts = raw.eras_payouts.iter().map(EraPayouts::from).collect();

    StakingPayoutsResponse {
        at: BlockInfo {
            hash: raw.block.hash.clone(),
            height: raw.block.number.to_string(),
        },
        eras_payouts,
        rc_block_hash,
        rc_block_number,
        ah_timestamp,
    }
}

// ================================================================================================
// Relay Chain Block Handling
// ================================================================================================

async fn handle_use_rc_block(
    state: AppState,
    account: AccountId32,
    params: StakingPayoutsQueryParams,
) -> Result<Response, AccountsError> {
    // Validate Asset Hub
    if state.chain_info.chain_type != ChainType::AssetHub {
        return Err(AccountsError::UseRcBlockNotSupported);
    }

    let rc_rpc_client = state.get_relay_chain_rpc_client().await?;
    let rc_rpc = state.get_relay_chain_rpc().await?;

    // Resolve RC block
    let rc_block_id = params
        .at
        .clone()
        .unwrap_or_else(|| "head".to_string())
        .parse::<utils::BlockId>()?;
    let rc_resolved =
        utils::resolve_block_with_rpc(&rc_rpc_client, &rc_rpc, Some(rc_block_id)).await?;

    // Find AH blocks
    let ah_blocks = find_ah_blocks_in_rc_block(&state, &rc_resolved).await?;

    if ah_blocks.is_empty() {
        return Ok(Json(json!([])).into_response());
    }

    let rc_block_hash = rc_resolved.hash.clone();
    let rc_block_number = rc_resolved.number.to_string();

    let staking_params = StakingPayoutsParams {
        depth: params.depth,
        era: params.era,
        unclaimed_only: params.unclaimed_only,
    };

    // Create relay chain client for migration-aware era splitting
    let relay_at_block = create_relay_client_for_migration(&state).await?;

    // Process each AH block
    let mut results = Vec::new();
    for ah_block in ah_blocks {
        let ah_resolved = utils::ResolvedBlock {
            hash: ah_block.hash.clone(),
            number: ah_block.number,
        };
        let client_at_block = state.client.at_block(ah_resolved.number).await?;
        let raw_payouts = query_staking_payouts(
            &client_at_block,
            &account,
            &ah_resolved,
            &staking_params,
            state.chain_info.ss58_prefix,
            &state.chain_info.spec_name,
            relay_at_block.as_ref(),
        )
        .await?;

        let response = format_response(
            &raw_payouts,
            Some(rc_block_hash.clone()),
            Some(rc_block_number.clone()),
            fetch_block_timestamp(&client_at_block).await,
        );

        results.push(response);
    }

    Ok(Json(results).into_response())
}
