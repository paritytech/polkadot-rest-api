// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

use super::types::{AccountConvertQueryParams, AccountConvertResponse, AccountsError};
use super::utils::get_network_name;
use crate::extractors::JsonQuery;
use axum::{
    Json,
    extract::Path,
    response::{IntoResponse, Response},
};
use sp_core::crypto::{AccountId32, Ss58AddressFormat, Ss58Codec};

// ================================================================================================
// Main Handler
// ================================================================================================

/// Handler for GET /accounts/{accountId}/convert
///
/// Converts an AccountId or Public Key (hex) to an SS58 address.
///
/// Path Parameters:
/// - `accountId`: The AccountId or Public Key as hex string (with or without 0x prefix)
///
/// Query Parameters:
/// - `scheme` (optional): Cryptographic scheme - "ed25519", "sr25519", or "ecdsa" (default: "sr25519")
/// - `prefix` (optional): SS58 prefix number (default: 42)
/// - `publicKey` (optional): If true, treat the input as a public key (default: false)
#[utoipa::path(
    get,
    path = "/v1/accounts/{accountId}/convert",
    tag = "accounts",
    summary = "Convert account format",
    description = "Converts an account address between different SS58 formats and key types.",
    params(
        ("accountId" = String, Path, description = "SS58-encoded account address or hex public key"),
        ("scheme" = Option<String>, Query, description = "Cryptographic scheme: ed25519, sr25519, or ecdsa (default: sr25519)"),
        ("prefix" = Option<u16>, Query, description = "SS58 prefix number (default: 42)"),
        ("publicKey" = Option<bool>, Query, description = "If true, treat input as a public key")
    ),
    responses(
        (status = 200, description = "Converted account information", body = AccountConvertResponse),
        (status = 400, description = "Invalid parameters"),
        (status = 503, description = "Service unavailable"),
        (status = 500, description = "Internal server error")
    )
)]
pub async fn get_convert(
    Path(account_id): Path<String>,
    JsonQuery(params): JsonQuery<AccountConvertQueryParams>,
) -> Result<Response, AccountsError> {
    // Get scheme with default, validate
    let scheme = params
        .scheme
        .unwrap_or_else(|| "sr25519".to_string())
        .to_lowercase();
    if scheme != "ed25519" && scheme != "sr25519" && scheme != "ecdsa" {
        return Err(AccountsError::InvalidScheme);
    }

    // Get prefix with default
    let prefix = params.prefix.unwrap_or(42);

    // Validate that account_id is valid hex
    let account_id_clean = account_id.trim_start_matches("0x");
    if !is_valid_hex(account_id_clean) {
        return Err(AccountsError::InvalidHexAccountId);
    }

    // Get the network name for this prefix
    let network = get_network_name(prefix).ok_or(AccountsError::InvalidPrefix)?;

    // Decode the hex to bytes
    let account_bytes =
        hex::decode(account_id_clean).map_err(|_| AccountsError::InvalidHexAccountId)?;

    // For ecdsa with public key > 32 bytes, we need to hash it first
    let final_bytes = if params.public_key && scheme == "ecdsa" && account_bytes.len() > 32 {
        // Hash with blake2_256
        sp_core::blake2_256(&account_bytes).to_vec()
    } else {
        account_bytes
    };

    // Convert to AccountId32 (requires exactly 32 bytes)
    if final_bytes.len() != 32 {
        return Err(AccountsError::EncodingFailed(format!(
            "Expected 32 bytes, got {}",
            final_bytes.len()
        )));
    }

    let mut account_id_bytes = [0u8; 32];
    account_id_bytes.copy_from_slice(&final_bytes);

    let account_id32 = AccountId32::new(account_id_bytes);

    // Encode to SS58
    let ss58_format = Ss58AddressFormat::custom(prefix);
    let address = account_id32.to_ss58check_with_version(ss58_format);

    let response = AccountConvertResponse {
        ss58_prefix: prefix,
        network,
        address,
        // The derived id, not the input. For an ECDSA public key these differ: the id is the
        // blake2_256 of the key, and it is what `address` above encodes.
        account_id: format!("0x{}", hex::encode(account_id_bytes)),
        scheme: scheme.to_string(),
        public_key: params.public_key,
    };

    Ok(Json(response).into_response())
}

// ================================================================================================
// Helper Functions
// ================================================================================================

/// Check if a string is valid hexadecimal
fn is_valid_hex(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn convert(account_id: &str, params: AccountConvertQueryParams) -> serde_json::Value {
        let response = get_convert(Path(account_id.to_string()), JsonQuery(params))
            .await
            .expect("convert should succeed");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn ecdsa_public_key_reports_the_derived_account_id() {
        let pubkey = format!("0x02{}", "b3".repeat(32));
        let body = convert(
            &pubkey,
            AccountConvertQueryParams {
                scheme: Some("ecdsa".to_string()),
                prefix: Some(0),
                public_key: true,
            },
        )
        .await;

        // blake2_256 of the 33 byte key, which is what the address encodes. Reporting the input
        // here instead gave a 33 byte "accountId" that disagreed with its own address.
        let expected = "0x414b193e125bd32221a2e2ae32fb2400fd49db5d223992626acefcd92a59c972";
        assert_eq!(body["accountId"], expected);
        assert_eq!(
            body["address"],
            "12UcRSm7oWYMB859zqk2LCWa1nMv2wjpjtyXv9mtKFTto2is"
        );

        let decoded = hex::decode(&expected[2..]).unwrap();
        assert_eq!(decoded.len(), 32, "an account id is 32 bytes");
    }

    #[tokio::test]
    async fn hex_is_reported_lowercase() {
        let key = format!("0x{}", "AB".repeat(32));
        let body = convert(
            &key,
            AccountConvertQueryParams {
                scheme: Some("sr25519".to_string()),
                prefix: Some(0),
                public_key: true,
            },
        )
        .await;

        // The id is re-encoded from the decoded bytes rather than echoed, so it comes back
        // lowercase. The rest of the API emits lowercase hex too.
        assert_eq!(body["accountId"], format!("0x{}", "ab".repeat(32)));
    }

    #[tokio::test]
    async fn a_32_byte_key_is_reported_unchanged() {
        let key = format!("0x{}", "11".repeat(32));
        let body = convert(
            &key,
            AccountConvertQueryParams {
                scheme: Some("sr25519".to_string()),
                prefix: Some(0),
                public_key: true,
            },
        )
        .await;

        // Nothing is derived for a key that is already 32 bytes, so the id is the input.
        assert_eq!(body["accountId"], key);
    }
}
