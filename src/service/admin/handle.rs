use std::sync::Arc;

use conduwuit_core::{Event, Result, Server, err};
use futures::TryFutureExt;
use loole::{Receiver, Sender};
use ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId};

use super::{COMMAND_QUEUE_LIMIT, CommandInput, InvocationSource};
use crate::{globals, rooms};

pub(crate) struct Handle {
	server: Arc<Server>,
	alias: Arc<rooms::alias::Data>,
	globals: Arc<globals::Service>,
	state_cache: Arc<rooms::state_cache::Service>,
	sender: Sender<CommandInput>,
}

impl Handle {
	pub(crate) fn new(
		server: &Arc<Server>,
		alias: Arc<rooms::alias::Data>,
		globals: Arc<globals::Service>,
		state_cache: Arc<rooms::state_cache::Service>,
	) -> (Arc<Self>, Receiver<CommandInput>) {
		let (sender, receiver) = loole::bounded(COMMAND_QUEUE_LIMIT);
		let handle = Arc::new(Self {
			server: server.clone(),
			alias,
			globals,
			state_cache,
			sender,
		});
		(handle, receiver)
	}

	pub(super) fn sender(&self) -> &Sender<CommandInput> { &self.sender }

	pub(crate) fn command_with_sender(
		&self,
		command: String,
		reply_id: Option<OwnedEventId>,
		source: InvocationSource,
		sender: OwnedUserId,
	) -> Result<()> {
		self.sender
			.send(CommandInput {
				command,
				reply_id,
				source,
				sender: Some(sender),
			})
			.map_err(|e| err!("Failed to enqueue admin command: {e:?}"))
	}

	pub(crate) async fn get_admin_room(&self) -> Result<OwnedRoomId> {
		let room_id = self
			.alias
			.resolve_local_alias(&self.globals.admin_alias)
			.await?;

		self.state_cache
			.is_joined(&self.globals.server_user, &room_id)
			.await
			.then_some(room_id)
			.ok_or_else(|| err!(Request(NotFound("Admin user not joined to admin room"))))
	}

	#[must_use]
	pub(crate) async fn is_admin_room(&self, room_id_: &RoomId) -> bool {
		self.get_admin_room()
			.map_ok(|room_id| room_id == room_id_)
			.await
			.unwrap_or(false)
	}

	pub(crate) async fn user_is_admin(&self, user_id: &UserId) -> bool {
		if self.globals.server_user == user_id {
			return true;
		}

		if self.server.config.admins_list.contains(&user_id.to_owned()) {
			return true;
		}

		if self.server.config.admins_from_room {
			if let Ok(admin_room) = self.get_admin_room().await {
				return self.state_cache.is_joined(user_id, &admin_room).await;
			}
		}

		false
	}

	pub(crate) async fn is_admin_command<E>(
		&self,
		event: &E,
		body: &str,
		sent_locally: bool,
	) -> Option<InvocationSource>
	where
		E: Event + Send + Sync,
	{
		if !self.user_is_admin(event.sender()).await {
			return None;
		}

		let trimmed_body: &str = body.trim_start();
		if let Some(room_id) = event.room_id()
			&& self.is_admin_room(room_id).await
		{
			let server_user = &self.globals.server_user;
			if !(trimmed_body.starts_with("!admin")
				|| trimmed_body.starts_with(server_user.as_str()))
			{
				return None;
			}

			let emergency_password_set = self.server.config.emergency_password.is_some();
			if event.sender() == server_user && !emergency_password_set {
				return None;
			}

			Some(InvocationSource::AdminRoom)
		} else {
			let is_public_escape = trimmed_body.starts_with('\\')
				&& trimmed_body.trim_start_matches('\\').starts_with("!admin");

			if !is_public_escape {
				return None;
			}

			if !self.globals.user_is_local(event.sender()) {
				return None;
			}

			if !self.server.config.admin_escape_commands {
				return None;
			}

			if !sent_locally {
				conduwuit::warn!(
					"Ignoring escaped admin command from {} that arrived via federation",
					event.sender()
				);
				return None;
			}

			Some(InvocationSource::EscapedCommand)
		}
	}
}
