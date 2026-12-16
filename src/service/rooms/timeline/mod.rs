mod append;
mod build;
mod create;
mod data;
mod helpers;
mod policy_server;
mod redact;

use std::{fmt::Write, sync::Arc, time::Duration};

use async_trait::async_trait;
pub use conduwuit_core::matrix::pdu::{PduId, RawPduId};
use conduwuit_core::{
	Err, Result, Server, at, debug, err,
	matrix::{
		event::Event,
		pdu::{PduCount, PduEvent},
	},
	utils::{self, MutexMap, MutexMapGuard, future::TryExtExt, stream::TryIgnore},
	validated, warn,
};
use futures::{Future, Stream, TryStreamExt, pin_mut};
use ruma::{
	CanonicalJsonObject, EventId, MilliSecondsSinceUnixEpoch, OwnedRoomId, RoomId,
	api::Direction, events::TimelineEventType,
};
use serde::Deserialize;
use serde_json::value::RawValue as RawJsonValue;
use tokio::{
	sync::Notify,
	time::{MissedTickBehavior, interval},
};

pub(crate) use self::data::Data;
pub use self::{
	create::pdu_fits,
	data::{PdusIterItem, TIMESTAMP_INDEX_MIGRATION, roomts_key},
};
use crate::{
	account_data, admin, appservice, config, federation, globals, pusher, rooms, sending,
	server_keys, sync, users,
};

#[derive(Deserialize)]
struct ExtractBody {
	body: Option<String>,
}

pub struct Service {
	interrupt: Notify,
	services: Services,
	db: Arc<Data>,
	pub mutex_insert: RoomMutexMap,
}

struct Services {
	server: Arc<Server>,
	account_data: Arc<account_data::Service>,
	appservice: Arc<appservice::Registry>,
	admin: Arc<admin::Handle>,
	alias: Arc<rooms::alias::Service>,
	config: Arc<config::Service>,
	globals: Arc<globals::Service>,
	pdu_metadata: Arc<rooms::pdu_metadata::Service>,
	pusher: Arc<pusher::Service>,
	read_receipt: Arc<rooms::read_receipt::Service>,
	search: Arc<rooms::search::Service>,
	federation: Arc<federation::Service>,
	sending: Arc<sending::Service>,
	server_keys: Arc<server_keys::Service>,
	short: Arc<rooms::short::Service>,
	state: Arc<rooms::state::Service>,
	state_accessor: Arc<rooms::state_accessor::Service>,
	state_compressor: Arc<rooms::state_compressor::Service>,
	state_cache: Arc<rooms::state_cache::Service>,
	sync: Arc<sync::Service>,
	threads: Arc<rooms::threads::Service>,
	user: Arc<rooms::user::Service>,
	users: Arc<users::Data>,
}

const PURGE_INTERVAL_SECS: u64 = 3600;

type RoomMutexMap = MutexMap<OwnedRoomId, ()>;
pub type RoomMutexGuard = MutexMapGuard<OwnedRoomId, ()>;

#[async_trait]
impl crate::Service for Service {
	#[tracing::instrument(skip_all, name = "unredacted_content_purge", level = "debug")]
	async fn worker(self: Arc<Self>) -> Result<()> {
		// Runs while disabled too, so old retained content still ages out.
		let mut i = interval(Duration::from_secs(PURGE_INTERVAL_SECS));
		i.set_missed_tick_behavior(MissedTickBehavior::Delay);
		loop {
			tokio::select! {
				() = self.interrupt.notified() => break,
				_ = i.tick() => (),
			}

			let purged = self
				.db
				.purge_unredacted_content(self.unredacted_content_cutoff())
				.await;
			if purged > 0 {
				debug!("Purged {purged} expired unredacted event contents");
			}
		}

		Ok(())
	}

	fn interrupt(&self) { self.interrupt.notify_waiters(); }

	async fn memory_usage(&self, out: &mut (dyn Write + Send)) -> Result {
		let mutex_insert = self.mutex_insert.len();
		writeln!(out, "insert_mutex: {mutex_insert}")?;

		Ok(())
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	#[allow(clippy::too_many_arguments)]
	pub(crate) fn build(
		server: &Arc<Server>,
		db: Arc<Data>,
		account_data: Arc<account_data::Service>,
		appservice: Arc<appservice::Registry>,
		admin: Arc<admin::Handle>,
		alias: Arc<rooms::alias::Service>,
		config: Arc<config::Service>,
		globals: Arc<globals::Service>,
		pdu_metadata: Arc<rooms::pdu_metadata::Service>,
		pusher: Arc<pusher::Service>,
		read_receipt: Arc<rooms::read_receipt::Service>,
		search: Arc<rooms::search::Service>,
		federation: Arc<federation::Service>,
		sending: Arc<sending::Service>,
		server_keys: Arc<server_keys::Service>,
		short: Arc<rooms::short::Service>,
		state: Arc<rooms::state::Service>,
		state_accessor: Arc<rooms::state_accessor::Service>,
		state_compressor: Arc<rooms::state_compressor::Service>,
		state_cache: Arc<rooms::state_cache::Service>,
		sync: Arc<sync::Service>,
		threads: Arc<rooms::threads::Service>,
		user: Arc<rooms::user::Service>,
		users: Arc<users::Data>,
	) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			services: Services {
				server: server.clone(),
				account_data,
				appservice,
				admin,
				alias,
				config,
				globals,
				pdu_metadata,
				pusher,
				read_receipt,
				search,
				federation,
				sending,
				server_keys,
				short,
				state,
				state_accessor,
				state_compressor,
				state_cache,
				sync,
				threads,
				user,
				users,
			},
			db,
			mutex_insert: RoomMutexMap::new(),
			interrupt: Notify::new(),
		}))
	}

	pub(crate) async fn prepend_backfill_pdu(
		&self,
		room_id: &RoomId,
		shortroomid: rooms::short::ShortRoomId,
		event_id: &EventId,
		value: &CanonicalJsonObject,
		pdu: &PduEvent,
	) -> Result<()> {
		let insert_lock = self.mutex_insert.lock(room_id.as_str()).await;
		let count: i64 = self.services.globals.next_count()?.try_into()?;
		let pdu_id: RawPduId = PduId {
			shortroomid,
			shorteventid: PduCount::Backfilled(validated!(0 - count)),
		}
		.into();
		self.db
			.prepend_backfill_pdu(&pdu_id, event_id, value, pdu.origin_server_ts());
		drop(insert_lock);

		if pdu.kind == TimelineEventType::RoomMessage
			&& let Ok(content) = pdu.get_content::<ExtractBody>()
			&& let Some(body) = content.body
		{
			self.services.search.index_pdu(shortroomid, &pdu_id, &body);
		}

		Ok(())
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn first_pdu_in_room(&self, room_id: &RoomId) -> Result<impl Event> {
		self.first_item_in_room(room_id).await.map(at!(1))
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn first_item_in_room(&self, room_id: &RoomId) -> Result<(PduCount, impl Event)> {
		let pdus = self.pdus(room_id, None);

		pin_mut!(pdus);
		pdus.try_next()
			.await?
			.ok_or_else(|| err!(Request(NotFound("No PDU found in room"))))
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn latest_pdu_in_room(&self, room_id: &RoomId) -> Result<impl Event> {
		self.db.latest_pdu_in_room(room_id).await
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn last_timeline_count(&self, room_id: &RoomId) -> Result<PduCount> {
		self.db.last_timeline_count(room_id).await
	}

	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn room_activity(&self, room_id: &RoomId) -> Result<u64> {
		self.db.room_activity(room_id).await
	}

	/// Returns the `count` of this pdu's id.
	pub async fn get_pdu_count(&self, event_id: &EventId) -> Result<PduCount> {
		self.db.get_pdu_count(event_id).await
	}

	/// Returns the json of a pdu.
	pub async fn get_pdu_json(&self, event_id: &EventId) -> Result<CanonicalJsonObject> {
		self.db.get_pdu_json(event_id).await
	}

	/// Returns the json of a pdu.
	#[inline]
	pub async fn get_non_outlier_pdu_json(
		&self,
		event_id: &EventId,
	) -> Result<CanonicalJsonObject> {
		self.db.get_non_outlier_pdu_json(event_id).await
	}

	pub async fn non_outlier_pdu_exists(&self, event_id: &EventId) -> bool {
		self.db.non_outlier_pdu_exists(event_id).await.is_ok()
	}

	/// Returns the pdu's id.
	#[inline]
	pub async fn get_pdu_id(&self, event_id: &EventId) -> Result<RawPduId> {
		self.db.get_pdu_id(event_id).await
	}

	/// Returns the pdu.
	#[inline]
	pub async fn get_non_outlier_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
		self.db.get_non_outlier_pdu(event_id).await
	}

	/// Returns the pdu.
	///
	/// Checks the `eventid_outlierpdu` Tree if not found in the timeline.
	#[inline]
	pub async fn get_pdu(&self, event_id: &EventId) -> Result<PduEvent> {
		self.db.get_pdu(event_id).await
	}

	/// Returns the pdu.
	///
	/// This does __NOT__ check the outliers `Tree`.
	#[inline]
	pub async fn get_pdu_from_id(&self, pdu_id: &RawPduId) -> Result<PduEvent> {
		self.db.get_pdu_from_id(pdu_id).await
	}

	/// Returns the pdu as a `BTreeMap<String, CanonicalJsonValue>`.
	#[inline]
	pub async fn get_pdu_json_from_id(&self, pdu_id: &RawPduId) -> Result<CanonicalJsonObject> {
		self.db.get_pdu_json_from_id(pdu_id).await
	}

	/// Checks if pdu exists
	///
	/// Checks the `eventid_outlierpdu` Tree if not found in the timeline.
	#[inline]
	pub fn pdu_exists<'a>(
		&'a self,
		event_id: &'a EventId,
	) -> impl Future<Output = bool> + Send + 'a {
		self.db.pdu_exists(event_id).is_ok()
	}

	/// Removes a pdu and creates a new one with the same id.
	#[tracing::instrument(skip(self), level = "debug")]
	pub async fn replace_pdu(&self, pdu_id: &RawPduId, pdu_json: &CanonicalJsonObject) -> Result {
		self.db.replace_pdu(pdu_id, pdu_json).await
	}

	pub async fn get_unredacted_content(&self, pdu_id: &RawPduId) -> Result<Box<RawJsonValue>> {
		let entry = self.db.get_unredacted_content(pdu_id).await?;

		if entry.created < self.unredacted_content_cutoff() {
			return Err!(Request(NotFound("Unredacted content has expired.")));
		}

		Ok(entry.content)
	}

	fn unredacted_content_cutoff(&self) -> u64 {
		let max_age = self
			.services
			.config
			.experiments
			.msc2815
			.map_or_default(|c| c.unredacted_content_max_age_secs);

		utils::millis_since_unix_epoch().saturating_sub(max_age.saturating_mul(1000))
	}

	/// Returns an iterator over all PDUs in a room. Unknown rooms produce no
	/// items.
	#[inline]
	pub fn all_pdus<'a>(
		&'a self,
		room_id: &'a RoomId,
	) -> impl Stream<Item = PdusIterItem> + Send + 'a {
		self.pdus(room_id, None).ignore_err()
	}

	pub fn pdus_by_timestamp<'a>(
		&'a self,
		room_id: &'a RoomId,
		timestamp: MilliSecondsSinceUnixEpoch,
		dir: Direction,
	) -> impl Stream<Item = Result<PdusIterItem>> + Send + 'a {
		self.db.pdus_by_timestamp(room_id, timestamp, dir)
	}

	pub async fn timestamp_index_ready(&self) -> bool { self.db.timestamp_index_ready().await }

	/// Reverse iteration starting after `until`.
	#[tracing::instrument(skip(self), level = "debug")]
	pub fn pdus_rev<'a>(
		&'a self,
		room_id: &'a RoomId,
		until: Option<PduCount>,
	) -> impl Stream<Item = Result<PdusIterItem>> + Send + 'a {
		self.db
			.pdus_rev(room_id, until.unwrap_or_else(PduCount::max))
	}

	/// Forward iteration starting after `from`.
	#[tracing::instrument(skip(self), level = "debug")]
	pub fn pdus<'a>(
		&'a self,
		room_id: &'a RoomId,
		from: Option<PduCount>,
	) -> impl Stream<Item = Result<PdusIterItem>> + Send + 'a {
		self.db.pdus(room_id, from.unwrap_or_else(PduCount::min))
	}
}
