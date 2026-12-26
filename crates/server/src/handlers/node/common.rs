// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

//! Common logic shared between node/* and rc/node/* handlers
//!
//! This module contains the core business logic that is identical between
//! Asset Hub and Relay Chain queries. The handlers simply provide the appropriate
//! RPC client and call these shared functions.

use frame_metadata::RuntimeMetadataPrefixed;
use parity_scale_codec::Decode;
use scale_decode::DecodeAsType;
use serde_json::{Value, json};
use sp_core::hashing::blake2_256;
use std::cmp;
use subxt::SubstrateConfig;
use subxt::config::RpcConfigFor;
use subxt_rpcs::{LegacyRpcMethods, RpcClient, client::rpc_params};

// ================================================================================================
// SCALE Decode Types for metadata constants
// ================================================================================================

/// BlockWeights constant structure
#[derive(Debug, DecodeAsType)]
#[allow(dead_code)]
struct BlockWeights {
    base_block: WeightValue,
    max_block: WeightValue,
    per_class: PerDispatchClass,
}

/// BlockLength constant structure
#[derive(Debug, DecodeAsType)]
#[allow(dead_code)]
struct BlockLength {
    max: PerDispatchClassLength,
}

/// Weight with ref_time and proof_size
#[derive(Debug, DecodeAsType)]
struct WeightValue {
    ref_time: u64,
    #[allow(dead_code)]
    proof_size: u64,
}

/// Per-dispatch-class weights (not used for extraction, but needed for decoding)
#[derive(Debug, DecodeAsType)]
#[allow(dead_code)]
struct PerDispatchClass {
    normal: DispatchClassWeights,
    operational: DispatchClassWeights,
    mandatory: DispatchClassWeights,
}

/// Weights for a single dispatch class
#[derive(Debug, DecodeAsType)]
#[allow(dead_code)]
struct DispatchClassWeights {
    base_extrinsic: WeightValue,
    max_extrinsic: Option<WeightValue>,
    max_total: Option<WeightValue>,
    reserved: Option<WeightValue>,
}

/// Per-dispatch-class lengths
#[derive(Debug, DecodeAsType)]
struct PerDispatchClassLength {
    normal: u32,
    operational: u32,
    mandatory: u32,
}

use super::{NodeNetworkResponse, NodeVersionResponse};
use crate::utils::{ChargeAssetTxPayment, ChargeTransactionPayment, decode_extrinsic_info};

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("RPC call failed")]
    RpcFailed(#[source] subxt_rpcs::Error),

    #[error("Failed to fetch runtime metadata: {0}")]
    MetadataFetchFailed(String),

    #[error("Failed to decode metadata")]
    MetadataDecodeFailed(#[source] parity_scale_codec::Error),

    #[error("Constant not found: {0}")]
    ConstantNotFound(String),

    #[error("Tip extraction failed: {0}")]
    TipExtraction(#[from] TipExtractionError),
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum TipExtractionError {
    #[error("Empty extrinsic")]
    Empty,

    #[error("Failed to decode extrinsic: {0}")]
    Decode(String),

    #[error("Malformed extrinsic: {0}")]
    Malformed(&'static str),
}

// ============================================================================
// VERSION
// ============================================================================

pub async fn fetch_node_version(
    rpc_client: &RpcClient,
    legacy_rpc: &LegacyRpcMethods<RpcConfigFor<SubstrateConfig>>,
) -> Result<NodeVersionResponse, FetchError> {
    let (runtime_version_result, chain_result, version_result) = tokio::join!(
        legacy_rpc.state_get_runtime_version(None),
        rpc_client.request::<String>("system_chain", rpc_params![]),
        rpc_client.request::<String>("system_version", rpc_params![]),
    );

    let runtime_version = runtime_version_result.map_err(FetchError::RpcFailed)?;
    let chain = chain_result.map_err(FetchError::RpcFailed)?;
    let client_version = version_result.map_err(FetchError::RpcFailed)?;

    let client_impl_name = runtime_version
        .other
        .get("implName")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    Ok(NodeVersionResponse {
        client_version,
        client_impl_name,
        chain,
    })
}

// ============================================================================
// NETWORK
// ============================================================================

pub async fn fetch_node_network(rpc_client: &RpcClient) -> Result<NodeNetworkResponse, FetchError> {
    let (health_result, peer_id_result, roles_result, addresses_result) = tokio::join!(
        rpc_client.request::<Value>("system_health", rpc_params![]),
        rpc_client.request::<String>("system_localPeerId", rpc_params![]),
        rpc_client.request::<Vec<String>>("system_nodeRoles", rpc_params![]),
        rpc_client.request::<Vec<String>>("system_localListenAddresses", rpc_params![]),
    );

    let health = health_result.map_err(FetchError::RpcFailed)?;
    let local_peer_id = peer_id_result.map_err(FetchError::RpcFailed)?;
    let node_roles_raw = roles_result.map_err(FetchError::RpcFailed)?;
    let local_listen_addresses = addresses_result.map_err(FetchError::RpcFailed)?;

    let node_roles: Vec<Value> = node_roles_raw
        .into_iter()
        .map(|role| json!({ role.to_lowercase(): null }))
        .collect();

    let num_peers = health.get("peers").and_then(|v| v.as_u64()).unwrap_or(0);
    let is_syncing = health
        .get("isSyncing")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let should_have_peers = health
        .get("shouldHavePeers")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let peers_info = match rpc_client
        .request::<Value>("system_peers", rpc_params![])
        .await
    {
        Ok(peers) => transform_peers_info(peers),
        Err(e) => {
            tracing::debug!("Failed to query system_peers: {e:?}");
            Value::String("Cannot query system_peers from node.".to_string())
        }
    };

    Ok(NodeNetworkResponse {
        node_roles,
        num_peers,
        is_syncing,
        should_have_peers,
        local_peer_id,
        local_listen_addresses,
        peers_info,
    })
}

fn transform_peers_info(peers: Value) -> Value {
    let Value::Array(peers_array) = peers else {
        return Value::Array(vec![]);
    };

    let transformed: Vec<Value> = peers_array
        .into_iter()
        .filter_map(|peer| {
            let Value::Object(peer_obj) = peer else {
                return None;
            };

            let peer_id = peer_obj.get("peerId")?.as_str()?;

            let mut result = serde_json::Map::new();
            result.insert("peerId".to_string(), Value::String(peer_id.to_string()));

            if let Some(roles) = peer_obj.get("roles").and_then(|v| v.as_str()) {
                result.insert("roles".to_string(), Value::String(roles.to_string()));
            }

            if let Some(protocol_version) = peer_obj.get("protocolVersion") {
                let version_str = match protocol_version {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => protocol_version.to_string(),
                };
                result.insert("protocolVersion".to_string(), Value::String(version_str));
            }

            if let Some(best_hash) = peer_obj.get("bestHash").and_then(|v| v.as_str()) {
                result.insert("bestHash".to_string(), Value::String(best_hash.to_string()));
            }

            if let Some(best_number) = peer_obj.get("bestNumber") {
                let num_str = match best_number {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.clone(),
                    _ => return Some(Value::Object(result)),
                };
                result.insert("bestNumber".to_string(), Value::String(num_str));
            }

            Some(Value::Object(result))
        })
        .collect();

    Value::Array(transformed)
}

// ============================================================================
// TRANSACTION POOL
// ============================================================================

use super::{TransactionPoolEntry, TransactionPoolResponse};

pub async fn fetch_transaction_pool_simple(
    rpc_client: &RpcClient,
) -> Result<TransactionPoolResponse, FetchError> {
    let extrinsics: Vec<String> = rpc_client
        .request("author_pendingExtrinsics", rpc_params![])
        .await
        .map_err(FetchError::RpcFailed)?;

    let pool: Vec<TransactionPoolEntry> = extrinsics
        .into_iter()
        .map(|encoded_extrinsic| {
            let extrinsic_bytes =
                hex::decode(encoded_extrinsic.trim_start_matches("0x")).unwrap_or_default();
            let hash_bytes = blake2_256(&extrinsic_bytes);
            let hash = format!("0x{}", hex::encode(hash_bytes));

            TransactionPoolEntry {
                hash,
                encoded_extrinsic,
                tip: None,
                priority: None,
                partial_fee: None,
            }
        })
        .collect();

    Ok(TransactionPoolResponse { pool })
}

pub async fn fetch_transaction_pool_with_fees(
    rpc_client: &RpcClient,
    client: &subxt::OnlineClient<SubstrateConfig>,
) -> Result<TransactionPoolResponse, FetchError> {
    let (extrinsics_result, latest_hash_result) = tokio::join!(
        rpc_client.request::<Vec<String>>("author_pendingExtrinsics", rpc_params![]),
        rpc_client.request::<String>("chain_getFinalizedHead", rpc_params![])
    );

    let extrinsics = extrinsics_result.map_err(FetchError::RpcFailed)?;
    if extrinsics.is_empty() {
        return Ok(TransactionPoolResponse { pool: Vec::new() });
    }

    let latest_hash = latest_hash_result.map_err(FetchError::RpcFailed)?;
    let block_hash: subxt::utils::H256 = latest_hash
        .parse()
        .map_err(|e| FetchError::MetadataFetchFailed(format!("Invalid finalized hash: {e}")))?;
    let metadata = client
        .at_block(block_hash)
        .await
        .map_err(|e| FetchError::MetadataFetchFailed(e.to_string()))?
        .metadata();

    let mut pool = Vec::new();

    for encoded_extrinsic in extrinsics {
        let extrinsic_bytes =
            hex::decode(encoded_extrinsic.trim_start_matches("0x")).unwrap_or_default();
        let hash_bytes = blake2_256(&extrinsic_bytes);
        let hash = format!("0x{}", hex::encode(hash_bytes));

        let encoded_length = extrinsic_bytes.len();
        let tip = extract_tip_from_extrinsic_bytes(&extrinsic_bytes, &metadata)?;

        let fee_info = query_fee_info(rpc_client, &encoded_extrinsic, &latest_hash)
            .await
            .map_err(FetchError::RpcFailed)?;

        let partial_fee = fee_info
            .get("partialFee")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let priority = calculate_priority(
            &fee_info,
            rpc_client,
            &encoded_extrinsic,
            &latest_hash,
            encoded_length,
            tip.as_ref()
                .and_then(|t| t.parse::<u128>().ok())
                .unwrap_or(0),
        )
        .await
        .ok()
        .flatten();

        pool.push(TransactionPoolEntry {
            hash,
            encoded_extrinsic,
            tip,
            priority,
            partial_fee,
        });
    }

    Ok(TransactionPoolResponse { pool })
}

/// Extracts the tip from a SCALE-encoded extrinsic using the runtime metadata.
///
/// Decodes via [`decode_extrinsic_info`] so both v4 signed extrinsics and v5
/// `General` extrinsics (whose extensions sit behind an explicit version byte
/// with no top-level signature field) are handled identically.
///
/// # Returns
///
/// - `Ok(Some(tip))` as a decimal string when the extrinsic carries a
///   `ChargeTransactionPayment` or `ChargeAssetTxPayment` extension
/// - `Ok(None)` for bare/unsigned extrinsics or extrinsics without a fee-payment extension
/// - `Err(...)` for empty or undecodable extrinsics
pub fn extract_tip_from_extrinsic_bytes(
    bytes: &[u8],
    metadata: &subxt::Metadata,
) -> Result<Option<String>, TipExtractionError> {
    if bytes.is_empty() {
        return Err(TipExtractionError::Empty);
    }

    let info = decode_extrinsic_info(bytes, metadata)
        .map_err(|e| TipExtractionError::Decode(e.to_string()))?;

    let Some(extensions) = info.transaction_extension_payload() else {
        return Ok(None);
    };

    for ext in extensions.iter() {
        let ext_bytes = &bytes[ext.range()];
        match ext.name() {
            "ChargeTransactionPayment" => {
                let payment =
                    ChargeTransactionPayment::decode(&mut &ext_bytes[..]).map_err(|_| {
                        TipExtractionError::Malformed("invalid ChargeTransactionPayment")
                    })?;
                return Ok(Some(payment.0.to_string()));
            }
            "ChargeAssetTxPayment" => {
                let payment = ChargeAssetTxPayment::decode(&mut &ext_bytes[..])
                    .map_err(|_| TipExtractionError::Malformed("invalid ChargeAssetTxPayment"))?;
                return Ok(Some(payment.tip.to_string()));
            }
            _ => {}
        }
    }

    Ok(None)
}

async fn query_fee_info(
    rpc_client: &RpcClient,
    encoded_extrinsic: &str,
    block_hash: &str,
) -> Result<Value, subxt_rpcs::Error> {
    rpc_client
        .request(
            "payment_queryInfo",
            rpc_params![encoded_extrinsic, block_hash],
        )
        .await
}

async fn query_fee_details(
    rpc_client: &RpcClient,
    encoded_extrinsic: &str,
    block_hash: &str,
) -> Result<Value, subxt_rpcs::Error> {
    rpc_client
        .request(
            "payment_queryFeeDetails",
            rpc_params![encoded_extrinsic, block_hash],
        )
        .await
}

async fn calculate_priority(
    fee_info: &Value,
    rpc_client: &RpcClient,
    encoded_extrinsic: &str,
    latest_hash: &str,
    encoded_length: usize,
    tip: u128,
) -> Result<Option<String>, FetchError> {
    let class_str = fee_info
        .get("class")
        .and_then(|v| v.as_str())
        .unwrap_or("Normal")
        .to_lowercase();

    let versioned_weight =
        if let Some(weight_obj) = fee_info.get("weight").and_then(|w| w.as_object()) {
            weight_obj
                .get("refTime")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| FetchError::ConstantNotFound("weight.refTime".to_string()))?
        } else {
            fee_info
                .get("weight")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(|| FetchError::ConstantNotFound("weight".to_string()))?
        };

    let metadata = get_runtime_metadata(rpc_client, latest_hash).await?;

    let max_block_weight = extract_max_block_weight(&metadata).ok_or_else(|| {
        FetchError::ConstantNotFound("System::BlockWeights::maxBlock::refTime".to_string())
    })?;

    let max_length = extract_max_block_length(&metadata, &class_str).ok_or_else(|| {
        FetchError::ConstantNotFound(format!("System::BlockLength::max[{}]", class_str))
    })?;

    let bounded_weight = cmp::max(cmp::min(versioned_weight, max_block_weight), 1);
    let bounded_length = cmp::max(cmp::min(encoded_length, max_length as usize), 1);

    let max_tx_per_block_weight = max_block_weight / bounded_weight;
    let max_tx_per_block_length = max_length / bounded_length as u64;
    let max_tx_per_block = cmp::min(max_tx_per_block_weight, max_tx_per_block_length);

    let saturated_tip = tip.saturating_add(1);
    let scaled_tip = saturated_tip.saturating_mul(max_tx_per_block as u128);

    let priority = match class_str.as_str() {
        "normal" | "mandatory" => scaled_tip.to_string(),
        "operational" => {
            match query_fee_details(rpc_client, encoded_extrinsic, latest_hash).await {
                Ok(fee_details) => {
                    if let Some(inclusion_fee) =
                        fee_details.get("inclusionFee").and_then(|v| v.as_object())
                    {
                        let base_fee = inclusion_fee
                            .get("baseFee")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<u128>().ok())
                            .ok_or_else(|| FetchError::ConstantNotFound("baseFee".to_string()))?;
                        let len_fee = inclusion_fee
                            .get("lenFee")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<u128>().ok())
                            .ok_or_else(|| FetchError::ConstantNotFound("lenFee".to_string()))?;
                        let adjusted_weight_fee = inclusion_fee
                            .get("adjustedWeightFee")
                            .and_then(|v| v.as_str())
                            .and_then(|s| s.parse::<u128>().ok())
                            .ok_or_else(|| {
                                FetchError::ConstantNotFound("adjustedWeightFee".to_string())
                            })?;

                        let computed_inclusion_fee = base_fee
                            .saturating_add(len_fee)
                            .saturating_add(adjusted_weight_fee);
                        let final_fee = computed_inclusion_fee.saturating_add(tip);

                        let operational_fee_multiplier =
                            extract_operational_fee_multiplier(&metadata).ok_or_else(|| {
                                FetchError::ConstantNotFound(
                                    "TransactionPayment::operationalFeeMultiplier".to_string(),
                                )
                            })?;

                        let virtual_tip = final_fee.saturating_mul(operational_fee_multiplier);
                        let scaled_virtual_tip =
                            virtual_tip.saturating_mul(max_tx_per_block as u128);

                        scaled_tip.saturating_add(scaled_virtual_tip).to_string()
                    } else {
                        "0".to_string()
                    }
                }
                Err(e) => {
                    tracing::debug!("Failed to query fee details for operational priority: {e:?}");
                    "0".to_string()
                }
            }
        }
        _ => "0".to_string(),
    };

    Ok(Some(priority))
}

async fn get_runtime_metadata(
    rpc_client: &RpcClient,
    block_hash: &str,
) -> Result<RuntimeMetadataPrefixed, FetchError> {
    let metadata_hex: String = rpc_client
        .request("state_getMetadata", rpc_params![block_hash])
        .await
        .map_err(FetchError::RpcFailed)?;

    let hex_str = metadata_hex.strip_prefix("0x").unwrap_or(&metadata_hex);
    let metadata_bytes = hex::decode(hex_str).map_err(|_| {
        FetchError::MetadataDecodeFailed(parity_scale_codec::Error::from("Failed to decode hex"))
    })?;

    RuntimeMetadataPrefixed::decode(&mut &metadata_bytes[..])
        .map_err(FetchError::MetadataDecodeFailed)
}

fn extract_max_block_weight(metadata: &RuntimeMetadataPrefixed) -> Option<u64> {
    use frame_metadata::RuntimeMetadata;

    let (registry, constant_value, type_id) = match &metadata.1 {
        RuntimeMetadata::V14(m) => {
            let system_pallet = m.pallets.iter().find(|p| p.name == "System")?;
            let constant = system_pallet
                .constants
                .iter()
                .find(|c| c.name == "BlockWeights")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        RuntimeMetadata::V15(m) => {
            let system_pallet = m.pallets.iter().find(|p| p.name == "System")?;
            let constant = system_pallet
                .constants
                .iter()
                .find(|c| c.name == "BlockWeights")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        _ => return None,
    };

    let decoded = BlockWeights::decode_as_type(&mut &constant_value[..], type_id, registry).ok()?;
    Some(decoded.max_block.ref_time)
}

fn extract_max_block_length(metadata: &RuntimeMetadataPrefixed, class: &str) -> Option<u64> {
    use frame_metadata::RuntimeMetadata;

    let (registry, constant_value, type_id) = match &metadata.1 {
        RuntimeMetadata::V14(m) => {
            let system_pallet = m.pallets.iter().find(|p| p.name == "System")?;
            let constant = system_pallet
                .constants
                .iter()
                .find(|c| c.name == "BlockLength")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        RuntimeMetadata::V15(m) => {
            let system_pallet = m.pallets.iter().find(|p| p.name == "System")?;
            let constant = system_pallet
                .constants
                .iter()
                .find(|c| c.name == "BlockLength")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        _ => return None,
    };

    let decoded = BlockLength::decode_as_type(&mut &constant_value[..], type_id, registry).ok()?;

    let length = match class {
        "normal" => decoded.max.normal,
        "operational" => decoded.max.operational,
        "mandatory" => decoded.max.mandatory,
        _ => return None,
    };
    Some(length as u64)
}

fn extract_operational_fee_multiplier(metadata: &RuntimeMetadataPrefixed) -> Option<u128> {
    use frame_metadata::RuntimeMetadata;

    let (registry, constant_value, type_id) = match &metadata.1 {
        RuntimeMetadata::V14(m) => {
            let tx_payment_pallet = m.pallets.iter().find(|p| p.name == "TransactionPayment")?;
            let constant = tx_payment_pallet
                .constants
                .iter()
                .find(|c| c.name == "OperationalFeeMultiplier")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        RuntimeMetadata::V15(m) => {
            let tx_payment_pallet = m.pallets.iter().find(|p| p.name == "TransactionPayment")?;
            let constant = tx_payment_pallet
                .constants
                .iter()
                .find(|c| c.name == "OperationalFeeMultiplier")?;
            (&m.types, &constant.value[..], constant.ty.id)
        }
        _ => return None,
    };

    let decoded = u8::decode_as_type(&mut &constant_value[..], type_id, registry).ok()?;
    Some(decoded as u128)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::ASSET_HUB_METADATA_V16;
    use parity_scale_codec::{Compact, Encode};

    /// Polkadot Asset Hub block 20487777, extrinsic #2: a V4 signed `Balances.transfer_allow_death`.
    const V4_TRANSFER_ALLOW_DEATH: &str = "0x59028400bf2f813dcbe2d0f9cb7b9dc61e46b2bcae7b6783adf184516229c891bc5359f500e8c8525ab31ec292d3762a583a93f2ca5f7b451185dd2c5a491e80e1fabf05235f83656132074cb9e6be03d7b25a40bd70af0861edfe7961ccb7d8894d0729007925152b025a620200000a00007a3584265306b5f6a6bd158f57e490c0f32d1135301b2fc89d7d8f76362af69007008824bf68";

    /// Polkadot Asset Hub block 20487777, extrinsic #3: a V4 signed `Balances.transfer_keep_alive`.
    const V4_TRANSFER_KEEP_ALIVE: &str = "0x55028400dc0c5e6f6c8265265f0bb9bbfa5c46a2471c05152066ed925e450361ad229913003132c42127d205558668f484efeafe4edcc8b49197e1f3f408774c411abc541d167c4f365bc62462bc2a46ca5db6284bf55bb48713171f15903e55cf7c415d01580529130000000a03001d46ccb04c50f93bde3457fd8e1dcee7da4ae2b8719f6d1df89f25afd75557c90f00506d96f51401";

    /// Polkadot Asset Hub block 20487777, extrinsic #1: a V5 `Bare` `Timestamp.set` inherent.
    const V5_BARE_TIMESTAMP_SET: &str = "0x280503000b80e44f8ba001";

    /// Polkadot Asset Hub block 20494727, extrinsic #2: a V5 `General` `Utility.forceBatch`.
    const V5_GENERAL_FORCE_BATCH: &str = "0x5d0245010101e89a5ce385d8186d9649b75f8007ac4be2a27e01cd3451be557d00e653ccab55b6053c58faedd4e04b4fb85d59cba2139ad5426875785fdeb592349bd053aa834c2545283514c51c1b5aeac53e68694cbd5913c14044657db192a3e014d8df660000014607390500000028040459124a45b84757c48776f4c5d887e269e8e6c3f2fc55f75adf222662f129f9fa5b40f0080000";

    fn asset_hub_metadata() -> subxt::Metadata {
        let prefixed =
            RuntimeMetadataPrefixed::decode(&mut &ASSET_HUB_METADATA_V16[..]).expect("valid v16");
        subxt::Metadata::try_from(prefixed).expect("converts to subxt metadata")
    }

    fn decode_hex(s: &str) -> Vec<u8> {
        hex::decode(s.trim_start_matches("0x")).expect("valid hex")
    }

    #[test]
    fn test_extract_tip_real_extrinsics() {
        let metadata = asset_hub_metadata();
        let test_cases = [
            (
                "V4 transfer_allow_death",
                V4_TRANSFER_ALLOW_DEATH,
                Some("10000000"),
            ),
            ("V4 transfer_keep_alive", V4_TRANSFER_KEEP_ALIVE, Some("0")),
            ("V5 General forceBatch", V5_GENERAL_FORCE_BATCH, Some("0")),
            ("V5 Bare timestamp_set", V5_BARE_TIMESTAMP_SET, None),
        ];

        for (name, hex, expected_tip) in test_cases {
            let bytes = decode_hex(hex);
            let tip = extract_tip_from_extrinsic_bytes(&bytes, &metadata).expect("should parse");
            assert_eq!(tip.as_deref(), expected_tip, "Failed for: {name}");
        }
    }

    #[test]
    fn test_extract_tip_v5_general_with_nonzero_tip() {
        let metadata = asset_hub_metadata();
        let base_bytes = decode_hex(V5_GENERAL_FORCE_BATCH);
        let info = decode_extrinsic_info(&base_bytes, &metadata).expect("base decodes");
        let charge_ext = info
            .transaction_extension_payload()
            .expect("has extensions")
            .iter()
            .find(|ext| ext.name() == "ChargeAssetTxPayment")
            .expect("has ChargeAssetTxPayment");
        let charge_range = charge_ext.range();

        // Replace ChargeAssetTxPayment bytes (tip=0, asset_id=None) with each non-zero tip + None.
        let mut inner_prefix = base_bytes[..charge_range.start].to_vec();
        let mut len_cursor = &inner_prefix[..];
        let Compact(_old_len) = Compact::<u32>::decode(&mut len_cursor).expect("len prefix");
        let prefix_len = inner_prefix.len() - len_cursor.len();
        inner_prefix = inner_prefix[prefix_len..].to_vec();
        let suffix = &base_bytes[charge_range.end..];

        for expected_tip in [1u128, 100, 1_000_000, u64::MAX as u128, u128::MAX / 2] {
            let mut body = inner_prefix.clone();
            Compact(expected_tip).encode_to(&mut body);
            body.push(0x00); // asset_id: None
            body.extend_from_slice(suffix);

            let mut extrinsic = Vec::new();
            Compact(body.len() as u32).encode_to(&mut extrinsic);
            extrinsic.extend(body);

            let tip = extract_tip_from_extrinsic_bytes(&extrinsic, &metadata)
                .expect("should parse v5 General extrinsic");
            assert_eq!(
                tip,
                Some(expected_tip.to_string()),
                "Failed for v5 General tip: {expected_tip}"
            );
        }
    }

    #[test]
    fn test_extract_tip_edge_cases() {
        let metadata = asset_hub_metadata();

        assert!(matches!(
            extract_tip_from_extrinsic_bytes(&[], &metadata),
            Err(TipExtractionError::Empty)
        ));

        assert!(matches!(
            extract_tip_from_extrinsic_bytes(&[0x00], &metadata),
            Err(TipExtractionError::Decode(_))
        ));

        let bare = decode_hex(V5_BARE_TIMESTAMP_SET);
        assert_eq!(extract_tip_from_extrinsic_bytes(&bare, &metadata), Ok(None));
    }
}
