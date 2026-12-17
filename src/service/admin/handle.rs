use std::sync::Arc;

use conduwuit_core::{Event, Result, Server, err};
use futures::TryFutureExt;
use loole::{Receiver, Sender};
use ruma::{OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId};

use super::{COMMAND_QUEUE_LIMIT, CommandInput, InvocationSource};
use crate::{globals, rooms};

/// Lightweight handle to the admin subsystem.
///
/// Split out from [`admin::Service`](super::Service) so lower-layer services
/// (such as timeline, alias, and state handling) can query admin room/user
/// status and enqueue commands without depending on the full admin service,
/// breaking what would otherwise be a dependency cycle.
pub(crate) struct Handle {
	server: Arc<Server>,
	alias: Arc<rooms::alias::Data>,
	globals: Arc<globals::Service>,
	state_cache: Arc<rooms::state_cache::Service>,
	sender: Sender<CommandInput>,
}

impl Handle {
	/// Create a new [`Handle`] and its paired command [`Receiver`].
	///
	/// The handle is registered in [`BuildCtx`] for lower-layer services, while
	/// the receiver is consumed later when building [`admin::Service`](super::Service).
	pub(crate) fn new(ctx: &crate::BuildCtx) -> (Arc<Self>, Receiver<CommandInput>) {
		let (sender, receiver) = loole::bounded(COMMAND_QUEUE_LIMIT);
		let handle = Arc::new(Self {
			server: ctx.get(),
			alias: ctx.get(),
			globals: ctx.get(),
			state_cache: ctx.get(),
			sender,
		});
		(handle, receiver)
	}

	/// Return the underlying command queue [`Sender`] (used for shutdown).
	pub(super) fn sender(&self) -> &Sender<CommandInput> { &self.sender }

	/// Enqueue an admin command attributed to `sender`.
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

	/// Resolve the local admin room ID and verify the server user is joined.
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

	/// Return `true` if `room_id_` is the configured local admin room.
	#[must_use]
	pub(crate) async fn is_admin_room(&self, room_id_: &RoomId) -> bool {
		self.get_admin_room()
			.map_ok(|room_id| room_id == room_id_)
			.await
			.unwrap_or(false)
	}

	/// Return `true` if `user_id` is an administrator (either the server user,
	/// listed in `admins_list`, or joined to the admin room when
	/// `admins_from_room` is enabled).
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

	/// Determine whether `event` with text `body` is an authorized admin
	/// command, returning its [`InvocationSource`].
	///
	/// Distinguishes between [`InvocationSource::AdminRoom`] (commands sent
	/// inside the admin room prefixed with `!admin` or the server user) and
	/// [`InvocationSource::EscapedCommand`] (local `\!admin` commands in public
	/// rooms when `admin_escape_commands` is enabled).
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
