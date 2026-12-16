use std::{any::Any, collections::BTreeMap, sync::Arc};

use conduwuit::{
	Result, Server, SyncRwLock, debug, debug_info, error, info, trace, utils::stream::IterStream,
};
use database::Database;
use futures::{Stream, StreamExt, TryStreamExt};
use tokio::sync::Mutex;

use crate::{
	account_data, admin, announcements, antispam, appservice, client, config, emergency,
	federation, firstrun, globals, key_backups, mailer,
	manager::Manager,
	media, moderation, oauth, oidc, presence, pusher, registration_tokens, rendezvous, rooms,
	sending, server_keys,
	service::{self, Args, Map, Service},
	sync, threepid, transactions, uiaa, users,
};

pub struct Services {
	pub account_data: Arc<account_data::Service>,
	pub admin: Arc<admin::Service>,
	pub appservice: Arc<appservice::Service>,
	pub config: Arc<config::Service>,
	pub client: Arc<client::Service>,
	pub emergency: Arc<emergency::Service>,
	pub globals: Arc<globals::Service>,
	pub key_backups: Arc<key_backups::Service>,
	pub media: Arc<media::Service>,
	pub oauth: Arc<oauth::Service>,
	pub oidc: Arc<oidc::Service>,
	pub mailer: Arc<mailer::Service>,
	pub presence: Arc<presence::Service>,
	pub pusher: Arc<pusher::Service>,
	pub registration_tokens: Arc<registration_tokens::Service>,
	pub rendezvous: Arc<rendezvous::Service>,
	pub rooms: rooms::Service,
	pub federation: Arc<federation::Service>,
	pub firstrun: Arc<firstrun::Service>,
	pub sending: Arc<sending::Service>,
	pub server_keys: Arc<server_keys::Service>,
	pub sync: Arc<sync::Service>,
	pub transactions: Arc<transactions::Service>,
	pub threepid: Arc<threepid::Service>,
	pub uiaa: Arc<uiaa::Service>,
	pub users: Arc<users::Service>,
	pub moderation: Arc<moderation::Service>,
	pub announcements: Arc<announcements::Service>,
	pub antispam: Arc<antispam::Service>,

	manager: Mutex<Option<Arc<Manager>>>,
	pub(crate) service: Arc<Map>,
	pub server: Arc<Server>,
	pub db: Arc<Database>,
}

impl Services {
	#[allow(clippy::cognitive_complexity)]
	pub async fn build(server: Arc<Server>) -> Result<Arc<Self>> {
		let db = Database::open(&server).await?;
		let service: Arc<Map> = Arc::new(SyncRwLock::new(BTreeMap::new()));
		macro_rules! build {
			($tyname:ty) => {{
				let built = <$tyname>::build(Args {
					db: &db,
					server: &server,
					service: &service,
				})?;
				add_service(&service, built.clone(), built.clone());
				built
			}};
		}
		#[allow(unused_macros)]
		macro_rules! register {
			($expr:expr) => {{
				let built = $expr?;
				add_service(&service, built.clone(), built.clone());
				built
			}};
		}

		let config = register!(config::Service::build(&server));
		let globals = register!(globals::Service::build(&server, &db));
		let client = register!(client::Service::build(&server));
		let mailer = register!(mailer::Service::build(&server));
		let rendezvous = register!(rendezvous::Service::build());
		let sync = register!(sync::Service::build());
		let rooms_directory = register!(rooms::directory::Service::build(&db));
		let rooms_lazy_loading = register!(rooms::lazy_loading::Service::build(&db));
		let rooms_outlier = register!(rooms::outlier::Service::build(&db));

		// Layer 1
		let rooms_short = register!(rooms::short::Service::build(&db, globals.clone()));
		let rooms_metadata = register!(rooms::metadata::Service::build(&db, rooms_short.clone()));
		let rooms_state_compressor = register!(rooms::state_compressor::Service::build(
			&server,
			&db,
			globals.clone(),
			rooms_short.clone(),
		));
		let pdu_store = rooms::timeline::Data::new(&db, rooms_short.clone());
		let rooms_auth_chain = register!(rooms::auth_chain::Service::build(
			&server,
			&db,
			rooms_short.clone(),
			pdu_store.clone(),
		));
		let rooms_user = register!(rooms::user::Service::build(&db, globals.clone()));
		let account_data =
			register!(account_data::Service::build(&db, globals.clone(), sync.clone()));
		let users_store = users::Data::new(&db, globals.clone(), account_data.clone());
		let oauth_store = oauth::Data::new(&db);
		let sending_store = sending::Data::new(&db, globals.clone());
		let appservice_registry = appservice::Registry::new();
		let read_receipt_store = rooms::read_receipt::Data::new(&db, globals.clone());
		let alias_store = rooms::alias::Data::new(&db);
		let state_store = rooms::state::Data::new(&db);
		let state_cache_store = rooms::state_cache::Data::new(&db);
		let threads_store = rooms::threads::Data::new(&db, pdu_store.clone());
		let moderation = register!(moderation::Service::build(config.clone()));
		let antispam =
			register!(antispam::Service::build(&server, client.clone(), config.clone()));
		let key_backups = register!(key_backups::Service::build(&db, globals.clone()));
		let threepid = register!(threepid::Service::build(&db, config.clone(), mailer.clone()));
		let transactions = register!(transactions::Service::build(&db, config.clone()));

		let (keypair, verify_keys) = server_keys::keypair::init(&db)?;
		let federation = register!(federation::Service::build(
			&server,
			client.clone(),
			moderation.clone(),
			keypair.clone(),
		));
		let server_keys = register!(server_keys::Service::build(
			&server,
			&db,
			globals.clone(),
			federation.clone(),
			keypair,
			verify_keys,
		));
		let media = register!(media::Service::build(
			&server,
			&db,
			client.clone(),
			globals.clone(),
			federation.clone(),
			moderation.clone(),
		));
		let rooms_state_accessor = register!(rooms::state_accessor::Service::build(
			rooms_short.clone(),
			state_store.clone(),
			state_cache_store.clone(),
			rooms_state_compressor.clone(),
			pdu_store.clone(),
		));
		let rooms_state_cache = register!(rooms::state_cache::Service::build(
			state_cache_store,
			account_data.clone(),
			config.clone(),
			globals.clone(),
			rooms_metadata.clone(),
			rooms_state_accessor.clone(),
			users_store.clone(),
		));
		let rooms_pdu_metadata = register!(rooms::pdu_metadata::Service::build(
			&server,
			&db,
			rooms_short.clone(),
			rooms_state_accessor.clone(),
			threads_store.clone(),
			pdu_store.clone(),
			users_store.clone(),
		));
		let rooms_state = register!(rooms::state::Service::build(
			state_store,
			rooms_auth_chain.clone(),
			globals.clone(),
			rooms_pdu_metadata.clone(),
			rooms_short.clone(),
			rooms_state_cache.clone(),
			rooms_state_accessor.clone(),
			rooms_state_compressor.clone(),
			sync.clone(),
			pdu_store.clone(),
		));
		let rooms_threads = register!(rooms::threads::Service::build(
			threads_store,
			rooms_short.clone(),
			rooms_pdu_metadata.clone(),
			rooms_state_accessor.clone(),
			pdu_store.clone(),
		));
		let rooms_search = register!(rooms::search::Service::build(
			&db,
			rooms_short.clone(),
			rooms_state_accessor.clone(),
			rooms_pdu_metadata.clone(),
			pdu_store.clone(),
		));
		let pusher = register!(pusher::Service::build(
			&server,
			&db,
			globals.clone(),
			account_data.clone(),
			client.clone(),
			config.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
			users_store.clone(),
			sending_store.clone(),
		));
		let sending = register!(sending::Service::build(
			&server,
			sending_store.clone(),
			alias_store.clone(),
			client.clone(),
			globals.clone(),
			rooms_state_cache.clone(),
			rooms_user.clone(),
			users_store.clone(),
			read_receipt_store.clone(),
			pdu_store.clone(),
			account_data.clone(),
			appservice_registry.clone(),
			pusher.clone(),
			federation.clone(),
		));
		let rooms_read_receipt = register!(rooms::read_receipt::Service::build(
			read_receipt_store,
			sending.clone(),
			rooms_short.clone(),
			rooms_state_cache.clone(),
			sync.clone(),
			pdu_store.clone(),
		));
		let presence = register!(presence::Service::build(
			&server,
			&db,
			globals.clone(),
			users_store.clone(),
			account_data.clone(),
			sending.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
			config.clone(),
		));
		let (admin_handle, admin_receiver) = admin::Handle::new(
			&server,
			alias_store.clone(),
			globals.clone(),
			rooms_state_cache.clone(),
		);
		let rooms_alias = register!(rooms::alias::Service::build(
			alias_store,
			admin_handle.clone(),
			appservice_registry.clone(),
			globals.clone(),
			sending.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
		));
		let rooms_timeline = register!(rooms::timeline::Service::build(
			&server,
			pdu_store,
			account_data.clone(),
			appservice_registry.clone(),
			admin_handle.clone(),
			rooms_alias.clone(),
			config.clone(),
			globals.clone(),
			rooms_pdu_metadata.clone(),
			pusher.clone(),
			rooms_read_receipt.clone(),
			rooms_search.clone(),
			sending.clone(),
			server_keys.clone(),
			rooms_short.clone(),
			rooms_state.clone(),
			rooms_state_accessor.clone(),
			rooms_state_compressor.clone(),
			rooms_state_cache.clone(),
			sync.clone(),
			rooms_threads.clone(),
			rooms_user.clone(),
			users_store.clone(),
		));
		let rooms_event_handler = register!(rooms::event_handler::Service::build(
			&server,
			globals.clone(),
			sending.clone(),
			rooms_auth_chain.clone(),
			rooms_metadata.clone(),
			rooms_outlier.clone(),
			rooms_pdu_metadata.clone(),
			server_keys.clone(),
			rooms_short.clone(),
			rooms_state.clone(),
			rooms_state_cache.clone(),
			rooms_state_accessor.clone(),
			rooms_timeline.clone(),
		));
		let rooms_membership = register!(rooms::membership::Service::build(
			&server,
			&db,
			antispam.clone(),
			rooms_event_handler.clone(),
			globals.clone(),
			rooms_metadata.clone(),
			rooms_outlier.clone(),
			rooms_pdu_metadata.clone(),
			sending.clone(),
			server_keys.clone(),
			rooms_short.clone(),
			rooms_state.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
			rooms_state_compressor.clone(),
			sync.clone(),
			rooms_timeline.clone(),
			users_store.clone(),
		));
		let rooms_delayed_events = register!(rooms::delayed_events::Service::build(
			&server,
			&db,
			config.clone(),
			rooms_state.clone(),
			rooms_timeline.clone(),
			transactions.clone(),
			users_store.clone(),
		));
		let admin = register!(admin::Service::build(
			&server,
			admin_handle,
			admin_receiver,
			config.clone(),
			globals.clone(),
			rooms_timeline.clone(),
			rooms_state.clone(),
			rooms_state_cache.clone(),
			rooms_state_accessor.clone(),
			account_data.clone(),
			media.clone(),
		));
		let firstrun = register!(firstrun::Service::build(
			config.clone(),
			users_store.clone(),
			globals.clone(),
			admin.clone(),
		));
		let registration_tokens = register!(registration_tokens::Service::build(
			&server,
			&db,
			config.clone(),
			firstrun.clone(),
		));
		let users = register!(users::Service::build(
			users_store,
			account_data.clone(),
			admin.clone(),
			rooms_alias.clone(),
			appservice_registry.clone(),
			config.clone(),
			rooms_delayed_events.clone(),
			firstrun.clone(),
			globals.clone(),
			rooms_membership.clone(),
			oauth_store.clone(),
			presence.clone(),
			rooms_state.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
			sync.clone(),
			threepid.clone(),
			rooms_timeline.clone(),
		));
		let appservice = register!(appservice::Service::build(
			&db,
			appservice_registry,
			globals.clone(),
			sending_store,
			users.clone(),
		));
		let oauth = register!(oauth::Service::build(
			oauth_store,
			admin.clone(),
			users.clone(),
			config.clone(),
		));
		let announcements = register!(announcements::Service::build(
			&server,
			&db,
			admin.clone(),
			client.clone(),
			globals.clone(),
		));
		let emergency = register!(emergency::Service::build(
			account_data.clone(),
			config.clone(),
			globals.clone(),
			users.clone(),
		));
		let oidc = register!(oidc::Service::build(
			&server,
			&db,
			&client,
			config.clone(),
			globals.clone(),
			media.clone(),
			threepid.clone(),
			users.clone(),
		));
		let uiaa = register!(uiaa::Service::build(
			config.clone(),
			client.clone(),
			firstrun.clone(),
			globals.clone(),
			oauth.clone(),
			registration_tokens.clone(),
			threepid.clone(),
			users.clone(),
		));
		let rooms_summary = register!(rooms::summary::Service::build(
			rooms_event_handler.clone(),
			globals.clone(),
			rooms_membership.clone(),
			sending.clone(),
			rooms_state.clone(),
			rooms_state_accessor.clone(),
			rooms_state_cache.clone(),
			rooms_timeline.clone(),
		));
		let rooms_typing = register!(rooms::typing::Service::build(
			&server,
			globals.clone(),
			sending.clone(),
			rooms_state_cache.clone(),
			sync.clone(),
			users.clone(),
		));

		let services = Arc::new(Self {
			// firstrun service should be built first so other services
			// can check first-run state
			firstrun,
			account_data,
			admin,
			appservice,
			client,
			config,
			emergency,
			globals,
			key_backups,
			media,
			oauth,
			oidc,
			mailer,
			presence,
			pusher,
			registration_tokens,
			rendezvous,
			rooms: rooms::Service {
				alias: rooms_alias,
				auth_chain: rooms_auth_chain,
				delayed_events: rooms_delayed_events,
				directory: rooms_directory,
				event_handler: rooms_event_handler,
				lazy_loading: rooms_lazy_loading,
				membership: rooms_membership,
				metadata: rooms_metadata,
				outlier: rooms_outlier,
				pdu_metadata: rooms_pdu_metadata,
				read_receipt: rooms_read_receipt,
				search: rooms_search,
				short: rooms_short,
				state: rooms_state,
				state_accessor: rooms_state_accessor,
				state_cache: rooms_state_cache,
				state_compressor: rooms_state_compressor,
				summary: rooms_summary,
				threads: rooms_threads,
				timeline: rooms_timeline,
				typing: rooms_typing,
				user: rooms_user,
			},
			federation,
			sending,
			server_keys,
			sync,
			threepid,
			transactions,
			uiaa,
			users,
			moderation,
			announcements,
			antispam,

			manager: Mutex::new(None),
			service,
			server,
			db,
		});

		services.register_metrics();

		Ok(services)
	}

	pub async fn start(self: &Arc<Self>) -> Result<Arc<Self>> {
		info!("Starting services...");

		self.admin.set_services(Some(Arc::clone(self)).as_ref());
		super::migrations::migrations(self)
			.await
			.inspect_err(|e| error!("Migrations failed: {e}"))?;
		let manager = self.manager.lock().await.insert(Manager::new(self)).clone();
		manager.start().await?;

		// reset dormant online/away statuses to offline, and set the server
		// user as online
		if self.server.config.allow_local_presence {
			self.presence.unset_all_presence().await;
			_ = self
				.presence
				.ping_presence(&self.globals.server_user, &ruma::presence::PresenceState::Online)
				.await;
		}

		info!("Services startup complete.");

		Ok(Arc::clone(self))
	}

	pub async fn stop(&self) {
		info!("Shutting down services...");

		// set the server user as offline
		if self.server.config.allow_local_presence {
			_ = self
				.presence
				.ping_presence(&self.globals.server_user, &ruma::presence::PresenceState::Offline)
				.await;
		}

		self.interrupt();
		let manager = self.manager.lock().await.clone();
		if let Some(manager) = manager {
			manager.stop().await;
		}

		self.admin.set_services(None);

		debug_info!("Services shutdown complete.");
	}

	pub async fn poll(&self) -> Result<()> {
		let manager = self.manager.lock().await.clone();
		if let Some(manager) = manager {
			return manager.poll().await;
		}

		Ok(())
	}

	pub async fn clear_cache(&self) {
		self.services()
			.for_each(|service| async move {
				service.clear_cache().await;
			})
			.await;
	}

	pub async fn memory_usage(&self) -> Result<String> {
		self.services()
			.map(Ok)
			.try_fold(String::new(), |mut out, service| async move {
				service.memory_usage(&mut out).await?;
				Ok(out)
			})
			.await
	}

	fn interrupt(&self) {
		debug!("Interrupting services...");
		for (name, (service, ..)) in self.service.read().iter() {
			if let Some(service) = service.upgrade() {
				trace!("Interrupting {name}");
				service.interrupt();
			}
		}
	}

	/// Iterate from snapshot of the services map
	fn services(&self) -> impl Stream<Item = Arc<dyn Service>> + Send {
		self.service
			.read()
			.values()
			.filter_map(|val| val.0.upgrade())
			.collect::<Vec<_>>()
			.into_iter()
			.stream()
	}

	#[inline]
	pub fn try_get<T>(&self, name: &str) -> Result<Arc<T>>
	where
		T: Any + Send + Sync + Sized,
	{
		service::try_get::<T>(&self.service, name)
	}

	#[inline]
	pub fn get<T>(&self, name: &str) -> Option<Arc<T>>
	where
		T: Any + Send + Sync + Sized,
	{
		service::get::<T>(&self.service, name)
	}
}

#[allow(clippy::needless_pass_by_value)]
fn add_service(map: &Arc<Map>, s: Arc<dyn Service>, a: Arc<dyn Any + Send + Sync>) {
	let name = s.name();
	let len = map.read().len();

	trace!("built service #{len}: {name:?}");
	map.write()
		.insert(name.to_owned(), (Arc::downgrade(&s), Arc::downgrade(&a)));
}
