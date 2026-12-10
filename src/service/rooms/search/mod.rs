use std::sync::Arc;

use conduwuit::{
	PduCount, PduEvent, Result,
	arrayvec::ArrayVec,
	debug_warn,
	matrix::event::{Event, Matches},
	result::LogErr,
	utils::{
		ArrayVecExt, IterStream, ReadyExt, set,
		stream::{TryIgnore, WidebandExt},
	},
};
use database::{Map, keyval::Val};
use futures::{Stream, StreamExt};
use ruma::{RoomId, UserId, api::client::search::search_events::v3::Criteria};

use crate::{
	Dep, rooms,
	rooms::{
		short::ShortRoomId,
		timeline::{PduId, RawPduId},
	},
};

pub struct Service {
	db: Data,
	services: Services,
}

struct Data {
	tokenids: Arc<Map>,
}

struct Services {
	short: Dep<rooms::short::Service>,
	state_accessor: Dep<rooms::state_accessor::Service>,
	timeline: Dep<rooms::timeline::Service>,
	pdu_metadata: Dep<rooms::pdu_metadata::Service>,
}

#[derive(Clone, Debug)]
pub struct RoomQuery<'a> {
	pub room_id: &'a RoomId,
	pub user_id: &'a UserId,
	pub criteria: &'a Criteria,
	pub limit: usize,
	pub skip: usize,
	pub count_limit: usize,
}

type TokenId = ArrayVec<u8, TOKEN_ID_MAX_LEN>;

const TOKEN_ID_MAX_LEN: usize =
	size_of::<ShortRoomId>() + WORD_MAX_LEN + 1 + size_of::<RawPduId>();
const WORD_MAX_LEN: usize = 50;
const SEARCH_SCAN_LIMIT: usize = 10_000;

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data { tokenids: args.db["tokenids"].clone() },
			services: Services {
				short: args.depend::<rooms::short::Service>("rooms::short"),
				state_accessor: args
					.depend::<rooms::state_accessor::Service>("rooms::state_accessor"),
				timeline: args.depend::<rooms::timeline::Service>("rooms::timeline"),
				pdu_metadata: args.depend::<rooms::pdu_metadata::Service>("rooms::pdu_metadata"),
			},
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	/// Adds a single PDU to the search index.
	pub fn index_pdu(&self, shortroomid: ShortRoomId, pdu_id: &RawPduId, message_body: &str) {
		let batch = tokenize(message_body)
			.map(|word| {
				let mut key = shortroomid.to_be_bytes().to_vec();
				key.extend_from_slice(word.as_bytes());
				key.push(0xFF);
				key.extend_from_slice(pdu_id.as_ref()); // TODO: currently we save the room id a second time here
				key
			})
			.collect::<Vec<_>>();

		self.db
			.tokenids
			.insert_batch(batch.iter().map(|k| (k.as_slice(), &[])));
	}

	/// Removes a single PDU from the search index.
	pub fn deindex_pdu(&self, shortroomid: ShortRoomId, pdu_id: &RawPduId, message_body: &str) {
		let batch = tokenize(message_body).map(|word| {
			let mut key = shortroomid.to_be_bytes().to_vec();
			key.extend_from_slice(word.as_bytes());
			key.push(0xFF);
			key.extend_from_slice(pdu_id.as_ref()); // TODO: currently we save the room id a second time here
			key
		});

		for token in batch {
			self.db.tokenids.remove(&token);
		}
	}

	/// Searches through the search index to find PDUs matching the query.
	/// Filters history visibility based on what the sender can see, and bundles
	/// aggregations before returning.
	pub async fn search_pdus<'a>(
		&'a self,
		query: &'a RoomQuery<'_>,
	) -> Result<(usize, impl Stream<Item = PduEvent> + Send + 'a + use<'a>)> {
		let filter = &query.criteria.filter;
		let count_limit = query
			.count_limit
			.max(query.skip.saturating_add(query.limit));
		let (count, page) = self
			.search_pdu_ids(query)
			.await?
			.take(SEARCH_SCAN_LIMIT)
			.wide_filter_map(async move |result_pdu_id: RawPduId| {
				self.services
					.timeline
					.get_pdu_from_id(&result_pdu_id)
					.await
					.ok()
			})
			.ready_filter(|pdu| !pdu.is_redacted())
			.ready_filter(move |pdu| filter.matches(pdu))
			.wide_filter_map(async move |pdu| {
				self.services
					.state_accessor
					.user_can_see_event(query.user_id, query.room_id, pdu.event_id())
					.await
					.then_some(pdu)
			})
			.take(count_limit)
			.ready_fold(
				(0_usize, Vec::with_capacity(query.limit)),
				|(mut count, mut page), pdu| {
					if count >= query.skip && page.len() < query.limit {
						page.push(pdu);
					}
					count = count.saturating_add(1);
					(count, page)
				},
			)
			.await;

		let pdus = page
			.into_iter()
			.stream()
			.wide_filter_map(async move |mut pdu| {
				let ctx = self
					.services
					.timeline
					.get_unsigned_context(&pdu, Some(query.user_id))
					.await;
				pdu.set_unsigned(Some(ctx)).log_err().ok();

				Some(pdu)
			})
			.then(async move |mut pdu| {
				if let Err(e) = self
					.services
					.pdu_metadata
					.add_bundled_aggregations_to_pdu(query.user_id, &mut pdu)
					.await
				{
					debug_warn!("Failed to add bundled aggregations: {e}");
				}
				pdu
			});

		Ok((count, pdus))
	}

	// TODO: The next 4 functions can be, theoretically, squashed into one.
	/// Same as search_pdus (searches the search index for matching PDUs), but
	/// only returns their short IDs with no filtering or bundled aggregations.
	pub async fn search_pdu_ids<'a>(
		&'a self,
		query: &'a RoomQuery<'_>,
	) -> Result<impl Stream<Item = RawPduId> + Send + 'a + use<'a>> {
		// result is modeled as a stream such that callers don't have to be
		// refactored though an additional async/wrap still exists for now
		let shortroomid = self.services.short.get_shortroomid(query.room_id).await?;

		let pdu_ids = self.search_pdu_ids_query_room(query, shortroomid).await;

		let iters = pdu_ids.into_iter().map(IntoIterator::into_iter);

		Ok(set::intersection(iters).stream())
	}

	async fn search_pdu_ids_query_room(
		&self,
		query: &RoomQuery<'_>,
		shortroomid: ShortRoomId,
	) -> Vec<Vec<RawPduId>> {
		tokenize(&query.criteria.search_term)
			.stream()
			.wide_then(|word| async move {
				self.search_pdu_ids_query_words(shortroomid, &word)
					.collect::<Vec<_>>()
					.await
			})
			.collect::<Vec<_>>()
			.await
	}

	/// Iterate over PduId's containing a word
	fn search_pdu_ids_query_words<'a>(
		&'a self,
		shortroomid: ShortRoomId,
		word: &'a str,
	) -> impl Stream<Item = RawPduId> + Send + 'a {
		self.search_pdu_ids_query_word(shortroomid, word)
			.map(move |key| -> RawPduId {
				let key = &key[prefix_len(word)..];
				key.into()
			})
	}

	/// Iterate over raw database results for a word
	fn search_pdu_ids_query_word<'a>(
		&'a self,
		shortroomid: ShortRoomId,
		word: &'a str,
	) -> impl Stream<Item = Val<'a>> + Send + 'a + use<'a> {
		// rustc says const'ing this not yet stable
		let end_id: RawPduId = PduId {
			shortroomid,
			shorteventid: PduCount::max(),
		}
		.into();

		// Newest pdus first
		let end = make_tokenid(shortroomid, word, &end_id);
		let prefix = make_prefix(shortroomid, word);
		self.db
			.tokenids
			.rev_raw_keys_from(&end)
			.ignore_err()
			.ready_take_while(move |key| key.starts_with(&prefix))
	}
}

/// Splits a string into tokens used as keys in the search inverted index
///
/// This may be used to tokenize both message bodies (for indexing) or search
/// queries (for querying).
fn tokenize(body: &str) -> impl Iterator<Item = String> + Send + '_ {
	body.split_terminator(|c: char| !c.is_alphanumeric())
		.filter(|s| !s.is_empty())
		.filter(|word| word.len() <= WORD_MAX_LEN)
		.map(str::to_lowercase)
}

fn make_tokenid(shortroomid: ShortRoomId, word: &str, pdu_id: &RawPduId) -> TokenId {
	let mut key = make_prefix(shortroomid, word);
	key.extend_from_slice(pdu_id.as_ref());
	key
}

fn make_prefix(shortroomid: ShortRoomId, word: &str) -> TokenId {
	let mut key = TokenId::new();
	key.extend_from_slice(&shortroomid.to_be_bytes());
	key.extend_from_slice(word.as_bytes());
	key.push(database::SEP);
	key
}

fn prefix_len(word: &str) -> usize {
	size_of::<ShortRoomId>()
		.saturating_add(word.len())
		.saturating_add(1)
}
