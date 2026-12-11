use clap::Subcommand;
use conduwuit::Result;
use futures::StreamExt;
use ruma::{OwnedRoomId, OwnedUserId};

use crate::admin_command_dispatch;

#[admin_command_dispatch]
#[derive(Debug, Subcommand)]
/// All the getters and iterators from src/database/key_value/account_data.rs
pub enum AccountDataCommand {
	/// Returns all changes to the account data that happened after `since`.
	ChangesSince {
		/// Full user ID
		user_id: OwnedUserId,
		/// UNIX timestamp since (u64)
		since: u64,
		/// Optional room ID of the account data
		room_id: Option<OwnedRoomId>,
	},

	/// Searches the account data for a specific kind.
	AccountDataGet {
		/// Full user ID
		user_id: OwnedUserId,
		/// Account data event type
		kind: String,
		/// Optional room ID of the account data
		room_id: Option<OwnedRoomId>,
	},
}

impl crate::Context<'_> {
	async fn changes_since(
		&self,
		user_id: OwnedUserId,
		since: u64,
		room_id: Option<OwnedRoomId>,
	) -> Result {
		let timer = tokio::time::Instant::now();
		let results: Vec<_> = self
			.services
			.account_data
			.changes_since(&user_id, room_id.as_deref(), Some(since), None)
			.collect()
			.await;
		let query_time = timer.elapsed();

		self.write_str(&format!("Query completed in {query_time:?}:\n\n```rs\n{results:#?}\n```"))
			.await
	}

	async fn account_data_get(
		&self,
		user_id: OwnedUserId,
		kind: String,
		room_id: Option<OwnedRoomId>,
	) -> Result {
		let timer = tokio::time::Instant::now();
		let result = self
			.services
			.account_data
			.get_deserialized::<serde_json::Value>(&user_id, room_id.as_deref(), kind)
			.await;
		let query_time = timer.elapsed();

		let json = serde_json::to_string_pretty(&result)?;

		self.write_str(&format!("Query completed in {query_time:?}:\n\n```rs\n{json}\n```"))
			.await
	}
}
