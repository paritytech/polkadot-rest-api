// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::extractors::JsonQuery;
use crate::handlers::coretime::common::{
    AtResponse, CoretimeError, CoretimeQueryParams, has_broker_pallet, has_coretime_pallet,
};
use crate::handlers::runtime_queries::{broker, coretime, parachain_system};
use crate::state::AppState;
use crate::utils::{BlockId, resolve_block};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use polkadot_rest_api_config::ChainType;
use primitive_types::H256;
use scale_decode::DecodeAsType;
use serde::Serialize;
use std::str::FromStr;
use subxt::{SubstrateConfig, client::OnlineClientAtBlock};

const SCALE: u32 = 10000;

/// Response for GET /coretime/info endpoint on coretime chains.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoretimeInfoResponse {
    /// Block context (hash and height).
    pub at: AtResponse,
    /// Broker configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub configuration: Option<ConfigurationInfo>,
    /// Current region timing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_region: Option<CurrentRegionInfo>,
    /// Core availability and pricing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cores: Option<CoresInfo>,
    /// Sale phase information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<PhaseInfo>,
}

/// Broker configuration information.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigurationInfo {
    /// Length of a region in timeslices.
    pub region_length: u32,
    /// Length of the interlude period in relay blocks.
    pub interlude_length: u32,
    /// Length of the leadin period in relay blocks.
    pub leadin_length: u32,
    /// Number of relay chain blocks per timeslice.
    pub relay_blocks_per_timeslice: u32,
}

/// Current region timing information.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentRegionInfo {
    /// Start timeslice of the current region.
    pub start: Option<u32>,
    /// End timeslice of the current region.
    pub end: Option<u32>,
}

/// Core availability and pricing information.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoresInfo {
    /// Number of cores available for purchase.
    pub available: u32,
    /// Number of cores already sold.
    pub sold: u32,
    /// Total cores offered for sale.
    pub total: u32,
    /// Current price per core (u128 — serialized as string to avoid JSON precision loss).
    pub current_core_price: String,
    /// Price at which cores sold out (u128 — serialized as string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sellout_price: Option<String>,
    /// First core index in the sale.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_core: Option<u32>,
}

/// Sale phase information.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseInfo {
    /// Name of the current phase.
    pub current_phase: String,
    /// Configuration of all phases.
    pub config: Vec<PhaseConfig>,
}

/// Configuration for a single sale phase.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseConfig {
    /// Name of the phase.
    pub phase_name: String,
    /// Last relay block of this phase.
    pub last_relay_block: u32,
    /// Last timeslice of this phase.
    pub last_timeslice: u32,
}

/// Response for GET /coretime/info endpoint on relay chains.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoretimeRelayInfoResponse {
    /// Block context (hash and height).
    pub at: AtResponse,
    /// Parachain ID of the coretime broker chain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_id: Option<u32>,
    /// Pallet's storage version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_version: Option<u16>,
    /// Maximum historical revenue blocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_historical_revenue: Option<u32>,
}

/// Derives DecodeAsType for subxt dynamic storage compatibility.
#[derive(Debug, Clone, Default, DecodeAsType)]
struct ConfigRecord {
    interlude_length: u32,
    leadin_length: u32,
    region_length: u32,
}

/// Derives DecodeAsType for subxt dynamic storage compatibility.
#[derive(Debug, Clone, Default, DecodeAsType)]
struct SaleInfoRecord {
    sale_start: u32,
    leadin_length: u32,
    end_price: u128,
    region_begin: u32,
    region_end: u32,
    cores_offered: u16,
    first_core: u16,
    sellout_price: Option<u128>,
    cores_sold: u16,
}

/// StatusRecord from Broker pallet - decoded directly via SCALE.
/// Derives DecodeAsType for subxt dynamic storage compatibility.
#[derive(Debug, Clone, Default, DecodeAsType)]
struct StatusRecord {
    last_committed_timeslice: u32,
}

#[utoipa::path(
    get,
    path = "/v1/coretime/info",
    tag = "coretime",
    summary = "Get coretime info",
    description = "Returns coretime chain status information including the last committed timeslice.",
    params(
        ("at" = Option<String>, Query, description = "Block identifier (number or hash)")
    ),
    responses(
        (status = 200, description = "Coretime info", body = Object),
        (status = 400, description = "Invalid block identifier"),
        (status = 503, description = "Service unavailable"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn coretime_info(
    State(state): State<AppState>,
    JsonQuery(params): JsonQuery<CoretimeQueryParams>,
) -> Result<Response, CoretimeError> {
    // Parse the block ID if provided
    let block_id = match &params.at {
        None => None,
        Some(at_str) => Some(at_str.parse::<BlockId>()?),
    };

    // Resolve the block
    let resolved_block = resolve_block(&state, block_id).await?;

    // Get client at the resolved block hash
    let block_hash =
        H256::from_str(&resolved_block.hash).map_err(|_| CoretimeError::InvalidBlockHash)?;
    let client_at_block = state.client.at_block(block_hash).await?;

    let at = AtResponse {
        hash: resolved_block.hash,
        height: resolved_block.number.to_string(),
    };

    // Route based on chain type
    match state.chain_info.chain_type {
        ChainType::Coretime => {
            // Coretime chain - return full broker info
            handle_coretime_chain_info(&client_at_block, at, resolved_block.number).await
        }
        ChainType::Relay => {
            // Relay chain - return minimal coretime pallet info
            handle_relay_chain_info(&client_at_block, at).await
        }
        _ => {
            // Other chain types - check if broker pallet exists
            if has_broker_pallet(&client_at_block) {
                handle_coretime_chain_info(&client_at_block, at, resolved_block.number).await
            } else if has_coretime_pallet(&client_at_block) {
                handle_relay_chain_info(&client_at_block, at).await
            } else {
                Err(CoretimeError::UnsupportedChainType)
            }
        }
    }
}

async fn handle_coretime_chain_info(
    client_at_block: &OnlineClientAtBlock<SubstrateConfig>,
    at: AtResponse,
    block_number: u64,
) -> Result<Response, CoretimeError> {
    // Verify broker pallet exists
    if !has_broker_pallet(client_at_block) {
        return Err(CoretimeError::BrokerPalletNotFound);
    }

    // Fetch all data in parallel using runtime_queries modules
    let (config_result, sale_result, status_result, timeslice_period_result, relay_block_result) = tokio::join!(
        broker::get_configuration::<ConfigRecord>(client_at_block),
        broker::get_sale_info::<SaleInfoRecord>(client_at_block),
        broker::get_status::<StatusRecord>(client_at_block),
        broker::get_timeslice_period(client_at_block),
        parachain_system::get_last_relay_block_number(client_at_block)
    );

    let config = config_result.map_err(|e| CoretimeError::StorageQueryFailed {
        details: e.to_string(),
    })?;
    let sale_info = sale_result.map_err(|e| CoretimeError::StorageQueryFailed {
        details: e.to_string(),
    })?;
    let status = status_result.map_err(|e| CoretimeError::StorageQueryFailed {
        details: e.to_string(),
    })?;
    let timeslice_period = timeslice_period_result.unwrap_or(80); // Default to 80 if not found
    // Use relay chain block number for price calculation since sale_start/leadin_length
    // are stored as relay block numbers. Fall back to parachain block number if unavailable.
    let price_block_number = relay_block_result
        .unwrap_or(None)
        .unwrap_or(block_number as u32);

    // Build response based on available data
    let configuration = config.as_ref().map(|c| ConfigurationInfo {
        region_length: c.region_length,
        interlude_length: c.interlude_length,
        leadin_length: sale_info
            .as_ref()
            .map(|s| s.leadin_length)
            .unwrap_or(c.leadin_length),
        relay_blocks_per_timeslice: timeslice_period,
    });

    let current_region = sale_info.as_ref().map(|sale| CurrentRegionInfo {
        start: Some(sale.region_begin),
        end: Some(sale.region_end),
    });

    let cores = sale_info.as_ref().map(|sale| {
        let current_price = calculate_current_core_price(price_block_number, sale);
        CoresInfo {
            available: (sale.cores_offered as u32).saturating_sub(sale.cores_sold as u32),
            sold: sale.cores_sold as u32,
            total: sale.cores_offered as u32,
            current_core_price: current_price.to_string(),
            sellout_price: sale.sellout_price.map(|p| p.to_string()),
            first_core: Some(sale.first_core as u32),
        }
    });

    let phase = if let (Some(cfg), Some(sale), Some(st)) = (&config, &sale_info, &status) {
        Some(calculate_phase_config(
            sale.region_begin,
            cfg.region_length,
            cfg.interlude_length,
            sale.leadin_length,
            st.last_committed_timeslice,
            timeslice_period,
        ))
    } else {
        None
    };

    let response = CoretimeInfoResponse {
        at,
        configuration,
        current_region,
        cores,
        phase,
    };

    Ok((StatusCode::OK, Json(response)).into_response())
}

async fn handle_relay_chain_info(
    client_at_block: &OnlineClientAtBlock<SubstrateConfig>,
    at: AtResponse,
) -> Result<Response, CoretimeError> {
    // Verify at least one of the expected pallets exists
    if !has_coretime_pallet(client_at_block) {
        return Err(CoretimeError::CoretimePalletNotFound);
    }

    // Fetch relay chain coretime info using runtime_queries modules
    let (broker_id, storage_version, max_historical_revenue) = tokio::join!(
        coretime::get_broker_id(client_at_block),
        coretime::get_assignment_provider_storage_version(client_at_block),
        coretime::get_max_historical_revenue(client_at_block)
    );

    let response = CoretimeRelayInfoResponse {
        at,
        broker_id: broker_id.ok().flatten(),
        storage_version: storage_version.ok().flatten(),
        max_historical_revenue: max_historical_revenue.ok().flatten(),
    };

    Ok((StatusCode::OK, Json(response)).into_response())
}

// ============================================================================
// Value Extraction Helpers
// ============================================================================
fn calculate_leading_at(scaled_when: u32) -> u32 {
    let scaled_half = SCALE.saturating_div(2);

    if scaled_when.lt(&scaled_half) || scaled_when.eq(&scaled_half) {
        SCALE
            .saturating_mul(100)
            .saturating_sub(scaled_when.saturating_mul(180))
    } else {
        SCALE
            .saturating_mul(19)
            .saturating_sub(scaled_when.saturating_mul(18))
    }
}
fn calculate_current_core_price(block_number: u32, sale_info: &SaleInfoRecord) -> u128 {
    let sale_start = sale_info.sale_start;
    let leadin_length = sale_info.leadin_length;
    let end_price = sale_info.end_price;

    // A leadin of zero length is already over, and past the leadin the price is the end price.
    // This also keeps the division below from panicking: saturating_div saturates on overflow,
    // not on a zero divisor.
    if leadin_length == 0 {
        return end_price;
    }

    let elapsed_time_since_sale_start = block_number.saturating_sub(sale_start);
    let capped_elapsed_time = match elapsed_time_since_sale_start.lt(&leadin_length) {
        true => elapsed_time_since_sale_start,
        false => leadin_length,
    };

    let scaled_progress: u32 = capped_elapsed_time
        .saturating_mul(SCALE)
        .saturating_div(leadin_length);

    let leadin_factor: u128 = calculate_leading_at(scaled_progress).into();

    leadin_factor
        .saturating_mul(end_price)
        .saturating_div(u128::from(SCALE))
}

/// Calculates the phase configuration for the current sale.
fn calculate_phase_config(
    region_begin: u32,
    region_length: u32,
    interlude_length: u32,
    leadin_length: u32,
    last_committed_timeslice: u32,
    timeslice_period: u32,
) -> PhaseInfo {
    // Calculate phase boundaries in timeslices
    // The sale cycle goes: renewals -> priceDiscovery -> fixedPrice
    //
    // renewals: from region_begin - interlude_length/timeslice_period to region_begin
    // priceDiscovery: from region_begin to region_begin + leadin_length/timeslice_period
    // fixedPrice: rest of the region

    let interlude_timeslices = interlude_length.checked_div(timeslice_period).unwrap_or(0);
    let leadin_timeslices = leadin_length.checked_div(timeslice_period).unwrap_or(0);

    let renewals_end = region_begin;
    let price_discovery_end = renewals_end.saturating_add(leadin_timeslices);
    let fixed_price_end = region_begin.saturating_add(region_length);

    // Determine current phase based on last_committed_timeslice
    let current_phase =
        if last_committed_timeslice < renewals_end.saturating_sub(interlude_timeslices) {
            "renewals"
        } else if last_committed_timeslice < price_discovery_end {
            "priceDiscovery"
        } else {
            "fixedPrice"
        };

    PhaseInfo {
        current_phase: current_phase.to_string(),
        config: vec![
            PhaseConfig {
                phase_name: "renewals".to_string(),
                last_relay_block: renewals_end.saturating_mul(timeslice_period),
                last_timeslice: renewals_end,
            },
            PhaseConfig {
                phase_name: "priceDiscovery".to_string(),
                last_relay_block: price_discovery_end.saturating_mul(timeslice_period),
                last_timeslice: price_discovery_end,
            },
            PhaseConfig {
                phase_name: "fixedPrice".to_string(),
                last_relay_block: fixed_price_end.saturating_mul(timeslice_period),
                last_timeslice: fixed_price_end,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_price_before_sale_start() {
        let sale_info = SaleInfoRecord {
            sale_start: 1000,
            leadin_length: 500,
            end_price: 1_000_000_000_000, // 1 DOT
            region_begin: 100,
            region_end: 200,
            cores_offered: 20,
            cores_sold: 5,
            first_core: 0,
            sellout_price: None,
        };

        // Before sale starts (elapsed=0), price should be 100x end price (max leadin factor)
        let price = calculate_current_core_price(500, &sale_info);
        assert_eq!(price, 100_000_000_000_000);
    }

    #[test]
    fn test_price_at_sale_start() {
        let sale_info = SaleInfoRecord {
            sale_start: 1000,
            leadin_length: 500,
            end_price: 1_000_000_000_000,
            region_begin: 100,
            region_end: 200,
            cores_offered: 20,
            cores_sold: 5,
            first_core: 0,
            sellout_price: None,
        };

        // At sale start (elapsed=0), price should be 100x end price (max leadin factor)
        let price = calculate_current_core_price(1000, &sale_info);
        assert_eq!(price, 100_000_000_000_000);
    }

    #[test]
    fn test_price_after_leadin() {
        let sale_info = SaleInfoRecord {
            sale_start: 1000,
            leadin_length: 500,
            end_price: 1_000_000_000_000,
            region_begin: 100,
            region_end: 200,
            cores_offered: 20,
            cores_sold: 5,
            first_core: 0,
            sellout_price: None,
        };

        // After leadin period, price should be end_price
        let price = calculate_current_core_price(1600, &sale_info);
        assert_eq!(price, 1_000_000_000_000);
    }

    #[test]
    fn test_price_with_zero_leadin_length() {
        let sale_info = SaleInfoRecord {
            sale_start: 1000,
            leadin_length: 0,
            end_price: 1_000_000_000_000,
            region_begin: 100,
            region_end: 200,
            cores_offered: 20,
            cores_sold: 5,
            first_core: 0,
            sellout_price: None,
        };

        // A zero length leadin is already over, so the price is the end price rather than a
        // division by zero. Checked on both sides of sale_start because the guard has to hold
        // before the sale as well.
        assert_eq!(
            calculate_current_core_price(500, &sale_info),
            1_000_000_000_000
        );
        assert_eq!(
            calculate_current_core_price(1500, &sale_info),
            1_000_000_000_000
        );
    }

    #[test]
    fn test_price_midway_through_leadin() {
        let sale_info = SaleInfoRecord {
            sale_start: 1000,
            leadin_length: 1000,
            end_price: 1_000_000_000_000,
            region_begin: 100,
            region_end: 200,
            cores_offered: 20,
            cores_sold: 5,
            first_core: 0,
            sellout_price: None,
        };

        // At 50% through leadin, CenterTargetPrice factor is 10x end_price
        let price = calculate_current_core_price(1500, &sale_info);
        assert_eq!(price, 10_000_000_000_000);
    }

    #[test]
    fn test_phase_config_structure() {
        let phase = calculate_phase_config(
            100,  // region_begin
            1000, // region_length
            800,  // interlude_length
            400,  // leadin_length
            50,   // last_committed_timeslice
            80,   // timeslice_period
        );

        assert_eq!(phase.config.len(), 3);
        assert_eq!(phase.config[0].phase_name, "renewals");
        assert_eq!(phase.config[1].phase_name, "priceDiscovery");
        assert_eq!(phase.config[2].phase_name, "fixedPrice");
    }

    #[test]
    fn test_current_phase_renewals() {
        let phase = calculate_phase_config(
            100,  // region_begin
            1000, // region_length
            800,  // interlude_length (10 timeslices)
            400,  // leadin_length (5 timeslices)
            80,   // last_committed_timeslice (before renewals_end - interlude)
            80,   // timeslice_period
        );

        assert_eq!(phase.current_phase, "renewals");
    }

    #[test]
    fn test_current_phase_price_discovery() {
        let phase = calculate_phase_config(
            100,  // region_begin
            1000, // region_length
            800,  // interlude_length
            400,  // leadin_length (5 timeslices)
            102,  // last_committed_timeslice (between region_begin and leadin end)
            80,   // timeslice_period
        );

        assert_eq!(phase.current_phase, "priceDiscovery");
    }

    #[test]
    fn test_current_phase_fixed_price() {
        let phase = calculate_phase_config(
            100,  // region_begin
            1000, // region_length
            800,  // interlude_length
            400,  // leadin_length (5 timeslices)
            200,  // last_committed_timeslice (after leadin)
            80,   // timeslice_period
        );

        assert_eq!(phase.current_phase, "fixedPrice");
    }

    #[test]
    fn test_coretime_info_response_serialization() {
        let response = CoretimeInfoResponse {
            at: AtResponse {
                hash: "0xabc123".to_string(),
                height: "12345".to_string(),
            },
            configuration: Some(ConfigurationInfo {
                region_length: 5040,
                interlude_length: 50400,
                leadin_length: 100800,
                relay_blocks_per_timeslice: 80,
            }),
            current_region: Some(CurrentRegionInfo {
                start: Some(100),
                end: Some(200),
            }),
            cores: Some(CoresInfo {
                available: 15,
                sold: 5,
                total: 20,
                current_core_price: "1000000000000".to_string(),
                sellout_price: None,
                first_core: Some(43),
            }),
            phase: Some(PhaseInfo {
                current_phase: "priceDiscovery".to_string(),
                config: vec![],
            }),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"at\""));
        assert!(json.contains("\"configuration\""));
        assert!(json.contains("\"regionLength\":5040"));
        assert!(json.contains("\"cores\""));
        assert!(json.contains("\"available\":15"));
        assert!(json.contains("\"currentCorePrice\":\"1000000000000\""));
        assert!(json.contains("\"phase\""));
        assert!(json.contains("\"currentPhase\":\"priceDiscovery\""));
    }

    #[test]
    fn test_relay_info_response_serialization() {
        let response = CoretimeRelayInfoResponse {
            at: AtResponse {
                hash: "0xabc123".to_string(),
                height: "12345".to_string(),
            },
            broker_id: Some(1005),
            storage_version: Some(1),
            max_historical_revenue: Some(28800),
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("\"brokerId\":1005"));
        assert!(json.contains("\"storageVersion\":1"));
        assert!(json.contains("\"maxHistoricalRevenue\":28800"));
    }

    #[test]
    fn test_relay_info_response_skips_none() {
        let response = CoretimeRelayInfoResponse {
            at: AtResponse {
                hash: "0xabc123".to_string(),
                height: "12345".to_string(),
            },
            broker_id: None,
            storage_version: None,
            max_historical_revenue: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(!json.contains("brokerId"));
        assert!(!json.contains("storageVersion"));
        assert!(!json.contains("maxHistoricalRevenue"));
    }

    #[test]
    fn test_cores_info_serialization() {
        let cores = CoresInfo {
            available: 10,
            sold: 5,
            total: 15,
            current_core_price: "1000000000000".to_string(),
            sellout_price: Some("500000000000".to_string()),
            first_core: Some(43),
        };

        let json = serde_json::to_string(&cores).unwrap();
        assert!(json.contains("\"available\":10"));
        assert!(json.contains("\"sold\":5"));
        assert!(json.contains("\"total\":15"));
        assert!(json.contains("\"currentCorePrice\":\"1000000000000\""));
        assert!(json.contains("\"selloutPrice\":\"500000000000\""));
        assert!(json.contains("\"firstCore\":43"));
    }

    #[test]
    fn test_cores_info_serialization_without_optional_fields() {
        let cores = CoresInfo {
            available: 10,
            sold: 5,
            total: 15,
            current_core_price: "1000000000000".to_string(),
            sellout_price: None,
            first_core: None,
        };

        let json = serde_json::to_string(&cores).unwrap();
        assert!(!json.contains("selloutPrice"));
        assert!(!json.contains("firstCore"));
    }
}
