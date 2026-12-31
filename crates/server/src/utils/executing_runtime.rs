// Copyright (C) 2026 Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later

//! Finding the runtime that executed a block.
//!
//! A block's state is what it looks like *after* the block ran, so the runtime found at
//! a block's own hash is the one that will execute its child. The two only differ for a
//! block that enacts a runtime upgrade: the old runtime executed it and wrote its
//! events, while the state at its hash already holds the new one. Decoding such a block
//! with the metadata at its own hash misreads anything whose type changed between them.
//!
//! The runtime that executed block `n` is therefore the one in the state of its parent.

#![allow(clippy::result_large_err)]

use subxt::error::{BlockError, EventsError, OnlineClientAtBlockError};
use subxt::events::Events;
use subxt::utils::H256;
use subxt::{OnlineClientAtBlock, SubstrateConfig};
use thiserror::Error;

type BlockClient = OnlineClientAtBlock<SubstrateConfig>;

/// A block's events could not be fetched.
#[derive(Debug, Error)]
pub enum BlockEventsError {
    #[error("Failed to get the block header")]
    Header(#[source] BlockError),
    #[error("Failed to get the runtime that executed the block: {0}")]
    ExecutingRuntime(#[source] OnlineClientAtBlockError),
    #[error(transparent)]
    Events(#[from] EventsError),
}

/// The client whose metadata describes the body and events of `client_at_block`.
///
/// This is a client at the parent block, so use it for its metadata and for runtime
/// calls that should see the state the block started from, but keep reading the block's
/// own storage through `client_at_block`. Genesis has no parent and gets itself back.
pub async fn client_at_executing_runtime(
    client_at_block: &BlockClient,
    parent_hash: H256,
) -> Result<BlockClient, OnlineClientAtBlockError> {
    let Some(parent_number) = client_at_block.block_number().checked_sub(1) else {
        return Ok(client_at_block.clone());
    };

    client_at_block
        .online_client()
        .at_block_hash_and_number(parent_hash, parent_number)
        .await
}

/// Fetch the events of a block, to be decoded with the runtime that emitted them.
///
/// Use this over `client_at_block.events().fetch()`, which decodes them with the runtime
/// at the block's own hash.
pub async fn fetch_events(
    client_at_block: &BlockClient,
) -> Result<Events<SubstrateConfig>, BlockEventsError> {
    let header = client_at_block
        .block_header()
        .await
        .map_err(BlockEventsError::Header)?;

    let events_client = client_at_block.events();
    let (executing, events) = tokio::join!(
        client_at_executing_runtime(client_at_block, header.parent_hash),
        events_client.fetch(),
    );

    // `fetch` does not decode anything, so its bytes can be handed to the right metadata.
    let events = events?;
    let executing = executing.map_err(BlockEventsError::ExecutingRuntime)?;
    Ok(executing.events().from_bytes(events.bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::blocks::processing::fetch_block_events_with_prefix;
    use crate::test_fixtures::{
        TEST_BLOCK_NUMBER, TEST_SPEC_VERSION, TEST_SPEC_VERSION_V16,
        mock_runtime_upgrade_rpc_client_builder, online_client,
    };
    use subxt_rpcs::client::mock_rpc_client::Json as MockJson;

    /// `System.CodeUpdated` as the old runtime emits it, without a `hash`, followed by the
    /// `System.ExtrinsicSuccess` of the same extrinsic.
    const UPGRADE_BLOCK_EVENTS: &str = "0x080000000000000200000000000000001000020000";

    async fn upgrade_block() -> BlockClient {
        let mock = mock_runtime_upgrade_rpc_client_builder()
            .method_handler("state_getStorage", async |_params| {
                MockJson(UPGRADE_BLOCK_EVENTS)
            })
            .build();
        online_client(mock)
            .await
            .at_current_block()
            .await
            .expect("block exists")
    }

    async fn executing(client_at_block: &BlockClient) -> BlockClient {
        let parent_hash = client_at_block.block_header().await.unwrap().parent_hash;
        client_at_executing_runtime(client_at_block, parent_hash)
            .await
            .expect("parent exists")
    }

    #[tokio::test]
    async fn an_upgrade_block_was_executed_by_the_runtime_of_its_parent() {
        let at_block = upgrade_block().await;
        assert_eq!(at_block.spec_version(), TEST_SPEC_VERSION_V16);

        let executing = executing(&at_block).await;
        assert_eq!(executing.spec_version(), TEST_SPEC_VERSION);
        assert_eq!(executing.block_number(), TEST_BLOCK_NUMBER - 1);
    }

    #[tokio::test]
    async fn genesis_is_its_own_executing_runtime() {
        let mock = mock_runtime_upgrade_rpc_client_builder().build();
        let genesis = online_client(mock).await.at_block(0u64).await.unwrap();

        let executing = client_at_executing_runtime(&genesis, H256::zero())
            .await
            .unwrap();
        assert_eq!(executing.block_hash(), genesis.block_hash());
    }

    /// Regression test for #459: every event after `CodeUpdated` was lost.
    #[tokio::test]
    async fn an_upgrade_block_keeps_every_event() {
        let at_block = upgrade_block().await;

        // What the block's own runtime makes of them.
        let misread = at_block.events().fetch().await.unwrap();
        assert!(misread.iter().any(|e| e.is_err()));

        let events = fetch_events(&at_block).await.unwrap();
        let names: Vec<_> = events
            .iter()
            .map(|e| e.expect("decodes").event_name().to_string())
            .collect();
        assert_eq!(names, ["CodeUpdated", "ExtrinsicSuccess"]);

        let metadata = executing(&at_block).await.metadata();
        let parsed = fetch_block_events_with_prefix(0, &at_block, &metadata, TEST_BLOCK_NUMBER)
            .await
            .unwrap();
        let names: Vec<_> = parsed.iter().map(|e| e.event_name.as_str()).collect();
        assert_eq!(names, ["CodeUpdated", "ExtrinsicSuccess"]);
        assert!(
            parsed[0].event_data.is_empty(),
            "{:?}",
            parsed[0].event_data
        );
    }
}
