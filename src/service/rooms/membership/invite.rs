use conduwuit::{
	Err, Event, Result, err, error, info, metrics::KeyValue, pdu::PartialPdu,
	utils::to_canonical_object, warn,
};
use ruma::{
	RoomId, UserId,
	api::{error::ErrorKind, federation::membership::create_invite},
	assign,
	events::room::member::MembershipState,
};
use ruminuwuity::invite_permission_config::FilterLevel;

use crate::rooms::membership::RemoteSelfSignedEvent;

impl super::Service {
	/// Invite another user to a room. We must be a resident of the room
	/// already.
	#[tracing::instrument(skip(self), level = "info")]
	pub async fn invite_to_room(
		&self,
		sender_user: &UserId,
		recipient_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		is_direct: bool,
	) -> Result<()> {
		let result = self
			.send_invite(sender_user, recipient_user, room_id, reason, is_direct)
			.await;

		let destination = if self.services.globals.user_is_local(recipient_user) {
			"local"
		} else {
			"remote"
		};

		self.services.server.metrics.instruments.invites.add(1, &[
			KeyValue::new("direction", "outgoing"),
			KeyValue::new("destination", destination),
			KeyValue::new("outcome", if result.is_ok() { "success" } else { "failure" }),
		]);

		result
	}

	async fn send_invite(
		&self,
		sender_user: &UserId,
		recipient_user: &UserId,
		room_id: &RoomId,
		reason: Option<String>,
		is_direct: bool,
	) -> Result<()> {
		assert!(self.services.globals.user_is_local(sender_user), "invite sender must be local");

		if !self.services.users.is_admin(sender_user).await
			&& self.services.config.block_non_admin_invites
		{
			info!("Invite blocked, inviting user is not an admin");
			return Err!(Request(Forbidden("Invites are not allowed on this server.")));
		}

		if let Err(err) = self
			.services
			.antispam
			.user_may_invite(
				sender_user.to_owned(),
				recipient_user.to_owned(),
				room_id.to_owned(),
			)
			.await
		{
			info!("Invite blocked by antispam service: {err}");
			return Err!(Request(Forbidden("Invite blocked by antispam service.")));
		}

		// Silently drop invites to users the sender has ignored.
		if self
			.services
			.users
			.user_is_ignored(recipient_user, sender_user)
			.await
		{
			return Ok(());
		}

		// Check for blocked invites if the recipient is a local user.
		if self.services.globals.user_is_local(recipient_user) {
			let recipient_filter_level = self
				.services
				.users
				.invite_filter_level(sender_user, recipient_user)
				.await;

			// Ignored invites aren't handled here
			// since the recipient's membership should still be changed to
			// `invite`. They're filtered out in the individual /sync
			// handlers.
			if matches!(recipient_filter_level, FilterLevel::Block) {
				return Err!(Request(InviteBlocked(
					"{recipient_user} has blocked invites from you."
				)));
			}
		}

		let room_version_id = self
			.services
			.state
			.get_room_version(room_id)
			.await
			.map_err(|_| {
				err!(Request(NotFound("Room {room_id} is not known to this server.")))
			})?;

		let state_lock = self.services.state.mutex.lock(room_id).await;

		let content = assign!(
			self.create_member_event_content_with_profile(MembershipState::Invite, recipient_user, reason).await,
			{ is_direct: Some(is_direct) }
		);

		let (invite_event, mut invite_event_json) = self
			.services
			.timeline
			.create_hash_and_sign_event(
				PartialPdu::state(recipient_user.to_string(), &content),
				sender_user,
				Some(room_id),
				&state_lock,
			)
			.await?;

		if !self.services.globals.user_is_local(recipient_user) {
			// If the recipient isn't on our server, we need to ask their server
			// to sign our invite event.

			let recipient_server = recipient_user.server_name();

			info!(?recipient_server, "Requesting recipient server's signature on this invite");

			let invite_room_state = self
				.services
				.state
				.room_stripped_state(&invite_event, room_id, recipient_user, true)
				.await;

			let invite_vias = self.services.state_cache.routing_servers(room_id).await;

			let signature_response = self.services.sending.send_federation_request(
                recipient_server,
                assign!(
                    create_invite::v2::Request::new(
                        room_id.to_owned(),
                        invite_event.event_id().to_owned(),
                        room_version_id,
                        self.services.sending.convert_to_outgoing_federation_event(invite_event_json.clone()).await,
                        invite_room_state,
                    ),
                    {
                        via: Some(invite_vias)
                    }
                )
            )
            .await
            .map_err(|err| {
				match err.kind() {
					ErrorKind::InviteBlocked => {
						err!(Request(InviteBlocked(error!("{recipient_user} has blocked invites from you."))))
					},
					ErrorKind::Forbidden => {
						err!(Request(Forbidden(error!("{recipient_server} refused the invite: {err}"))))
					},
					_ => {
						err!(BadServerResponse(error!("Failed to ask {recipient_server} to approve the invite: {err}")))
					}
				}
			})?;

			let RemoteSelfSignedEvent { mut signatures } =
				serde_json::from_str(signature_response.event.get()).map_err(|err| {
					err!(BadServerResponse(error!(
						"{recipient_server} provided a malformed self-signed invite event: {err}"
					)))
				})?;

			let Some(recipient_server_signatures) = signatures.remove(recipient_server) else {
				return Err!(BadServerResponse(error!(
					"{recipient_server} did not sign the invite event"
				)));
			};

			let recipient_server_signatures = to_canonical_object(recipient_server_signatures)
				.expect("should be able to serialize signatures");

			// TODO: it looks like nothing ever reads Pdu::signatures, so we
			// don't need to write to it
			invite_event_json
				.get_mut("signatures")
				.expect("event should be well-formed")
				.as_object_mut()
				.expect("event should be well-formed")
				.insert(recipient_server.to_string(), recipient_server_signatures.into());
		}

		self.services
			.timeline
			.append_local_pdu(invite_event, invite_event_json, &state_lock)
			.await
			.inspect_err(|err| error!("Failed to send invite: {err}"))?;

		info!("Successfully sent invite");

		Ok(())
	}
}
