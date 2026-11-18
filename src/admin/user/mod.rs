mod commands;

use clap::Subcommand;
use conduwuit::Result;
use ruma::{OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId};

use crate::admin_command_dispatch;

#[admin_command_dispatch]
#[derive(Debug, Subcommand)]
pub enum UserCommand {
	/// Create a new user
	#[command(name = "create", alias = "create-user")]
	CreateUser {
		/// Username of the new user
		username: String,
		/// Password of the new user, if unspecified one is generated
		password: Option<String>,
	},

	/// Issue an access token for a user. This command will not work on
	/// shadow users, such as appservice puppets or accounts imported from
	/// an identity provider.
	#[clap(name = "issue-token")]
	IssueAccessToken {
		username: String,
		password: String,
	},

	/// Reset user password
	ResetPassword {
		/// Log out existing sessions
		#[arg(short, long)]
		logout: bool,
		/// Username of the user for whom the password should be reset
		username: String,
		/// New password for the user, if unspecified one is generated
		password: Option<String>,

		#[arg(long)]
		convert_to_local_account: bool,
	},

	/// Get a user's associated email address.
	GetEmail {
		user_id: String,
	},

	/// Get the user with the given email address.
	GetUserByEmail {
		email: String,
	},

	/// Update or remove a user's email address.
	///
	/// If `email` is not supplied, the user's existing address will be removed.
	ChangeEmail {
		user_id: String,
		email: Option<String>,
	},

	/// Deactivate a user
	///
	/// User will be removed from all rooms by default.
	/// Use --no-leave-rooms to not leave all rooms by default.
	Deactivate {
		#[arg(short, long)]
		no_leave_rooms: bool,
		user_id: String,
	},

	/// Deactivate a list of users
	///
	/// Recommended to use in conjunction with list-local-users.
	///
	/// Users will be removed from joined rooms by default.
	///
	/// Can be overridden with --no-leave-rooms.
	///
	/// Removing a mass amount of users from a room may cause a significant
	/// amount of leave events. The time to leave rooms may depend significantly
	/// on joined rooms and servers.
	///
	/// This command needs a newline separated list of users provided in a
	/// Markdown code block below the command.
	DeactivateAll {
		#[arg(short, long)]
		/// Does not leave any rooms the user is in on deactivation
		no_leave_rooms: bool,
		#[arg(short, long)]
		/// Also deactivate admin accounts and will assume leave all rooms too
		force: bool,
	},

	/// Forcefully log a user out of their devices.
	///
	/// By default, this requires a list of device IDs to be specified in a
	/// Markdown code block below the command and will only log out the
	/// specified devices.
	///
	/// This will invalidate all access tokens for the specified user,
	/// effectively logging them out from the specified sessions.
	/// Note that this is destructive and may result in data loss for the user,
	/// such as encryption keys. Use with caution. Can only be used in the admin
	/// room.
	Logout {
		/// Username of the user to log out
		user_id: String,
		/// Log the user out of all of their devices
		#[arg(short, long)]
		all_devices: bool,
	},

	/// Suspend a user
	///
	/// Suspended users are able to log in, sync, and read messages, but are not
	/// able to send events nor redact them, cannot change their profile, and
	/// are unable to join, invite to, or knock on rooms.
	///
	/// Suspended users can still leave rooms and deactivate their account.
	/// Suspending them effectively makes them read-only.
	Suspend {
		/// Username of the user to suspend
		user_id: String,
	},

	/// Unsuspend a user
	///
	/// Reverses the effects of the `suspend` command, allowing the user to send
	/// messages, change their profile, create room invites, etc.
	Unsuspend {
		/// Username of the user to unsuspend
		user_id: String,
	},

	/// Lock a user
	///
	/// Locked users are unable to use their accounts beyond logging out. This
	/// is akin to a temporary deactivation that does not change the user's
	/// password. This can be used to quickly prevent a user from accessing
	/// their account.
	Lock {
		/// Username of the user to lock
		user_id: String,
	},

	/// Unlock a user
	///
	/// Reverses the effects of the `lock` command, allowing the user to use
	/// their account again.
	Unlock {
		/// Username of the user to unlock
		user_id: String,
	},

	/// Enable login for a user
	EnableLogin {
		/// Username of the user to enable login for
		user_id: String,
	},

	/// Disable login for a user
	///
	/// Disables login for the specified user without deactivating or locking
	/// their account. This prevents the user from obtaining new access tokens,
	/// but does not invalidate existing sessions.
	DisableLogin {
		/// Username of the user to disable login for
		user_id: String,
	},

	/// List local users in the database
	#[command(name = "list", alias = "list-users")]
	ListUsers {
		// Include deactivated users in the user list
		#[arg(long)]
		show_deactivated: bool,
		// Hide suspended accounts from the user list
		#[arg(long)]
		hide_suspended: bool,
		// Hide locked accounts from the user list
		#[arg(long)]
		hide_locked: bool,
	},

	/// Lists all the rooms (local and remote) that the specified user is
	///   invited to
	ListInvitedRooms {
		user_id: String,
	},

	/// Manually make a user reject all current invites
	RejectAllInvites {
		user_id: String,
	},

	/// Lists all the rooms (local and remote) that the specified user is
	///   joined in
	ListJoinedRooms {
		user_id: String,
	},

	/// Manually join a local user to a room.
	ForceJoinRoom {
		/// The user to join
		user_id: String,
		/// The room to join
		room_id: OwnedRoomOrAliasId,
		/// The server name to join via.
		///
		/// This server will always be tried first, however if more are
		/// available, they may be tried after.
		via: Option<String>,
	},

	/// Manually leave a local user from a room.
	ForceLeaveRoom {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	},

	/// Manually leave a remote room for a local user.
	ForceLeaveRemoteRoom {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
		via: Option<String>,
	},

	/// Forces the specified user to drop their power levels to the room
	///   default, if their permissions allow and the auth check permits
	ForceDemote {
		user_id: String,
		room_id: OwnedRoomOrAliasId,
	},

	/// Grant server-admin privileges to a user.
	MakeUserAdmin {
		user_id: String,
	},

	/// Puts a room tag for the specified user and room ID.
	///
	/// This is primarily useful if you'd like to set your admin room
	/// to the special "System Alerts" section in Element as a way to
	/// permanently see your admin room without it being buried away in your
	/// favourites or rooms. To do this, you would pass your user, your admin
	/// room's internal ID, and the tag name `m.server_notice`.
	PutRoomTag {
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	},

	/// Deletes the room tag for the specified user and room ID
	DeleteRoomTag {
		user_id: String,
		room_id: OwnedRoomId,
		tag: String,
	},

	/// Gets all the room tags for the specified user and room ID
	GetRoomTags {
		user_id: String,
		room_id: OwnedRoomId,
	},

	/// Attempts to forcefully redact the specified event ID from the sender
	///   user
	///
	/// This is only valid for local users
	RedactEvent {
		event_id: OwnedEventId,
	},

	/// Force joins a specified list of local users to join the specified
	///   room.
	///
	/// Specify a codeblock of usernames.
	///
	/// At least 1 server admin must be in the room to reduce abuse.
	///
	/// Requires the `--yes-i-want-to-do-this` flag.
	ForceJoinListOfLocalUsers {
		room_id: OwnedRoomOrAliasId,

		#[arg(long)]
		yes_i_want_to_do_this: bool,
	},

	/// Force joins all local users to the specified room.
	///
	/// At least 1 server admin must be in the room to reduce abuse.
	///
	/// Requires the `--yes-i-want-to-do-this` flag.
	ForceJoinAllLocalUsers {
		room_id: OwnedRoomOrAliasId,

		#[arg(long)]
		yes_i_want_to_do_this: bool,
	},

	/// Resets the push-rules (notification settings) of the target user to the
	/// server defaults.
	ResetPushRules {
		user_id: String,
	},
}
