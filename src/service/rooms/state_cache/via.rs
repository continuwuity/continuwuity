use std::collections::HashSet;

use conduwuit::utils::StreamTools;
use database::Deserialized;
use itertools::Itertools;
use ruma::{
	OwnedServerName, RoomId,
	events::{StateEventType, room::power_levels::RoomPowerLevelsEventContent},
	int,
};

impl super::Service {
	/// Adds N servers that are likely to be in the room in the future.
	pub async fn add_servers_invite_via(
		&self,
		room_id: &RoomId,
		new_servers: HashSet<OwnedServerName>,
	) {
		let mut servers = self.servers_invite_via(room_id).await;

		servers.extend(new_servers);

		self.db.roomid_inviteviaservers.raw_put(room_id, servers);
	}

	/// Gets up to five servers that are likely to be in the room in the
	/// distant future.
	///
	/// See <https://spec.matrix.org/latest/appendices/#routing>
	pub async fn routing_servers(&self, room_id: &RoomId) -> Vec<OwnedServerName> {
		let most_powerful_user_server = self
			.services
			.state_accessor
			.room_state_get_content(room_id, &StateEventType::RoomPowerLevels, "")
			.await
			.map(|content: RoomPowerLevelsEventContent| {
				content
					.users
					.iter()
					.max_by_key(|(_, power)| *power)
					.and_then(|x| (x.1 >= &int!(50)).then_some(x))
					.map(|(user, _power)| user.server_name().to_owned())
			});

		let mut servers: Vec<OwnedServerName> = self
			.room_members(room_id)
			.counts_by(|user| user.server_name().to_owned())
			.await
			.into_iter()
			.sorted_by_key(|(_, users)| *users)
			.map(|(server, _)| server)
			.rev()
			.take(5)
			.collect();

		if let Ok(Some(server)) = most_powerful_user_server {
			servers.insert(0, server);
			servers.truncate(5);
		}

		servers
	}

	/// Fetches a list of servers that may be in the room as of an invite.
	pub async fn servers_invite_via<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> HashSet<OwnedServerName> {
		self.db
			.roomid_inviteviaservers
			.get(room_id)
			.await
			.deserialized()
			.unwrap_or_default()
	}
}
