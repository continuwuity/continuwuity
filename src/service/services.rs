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

		let services = Arc::new(Self {
			// firstrun service should be built first so other services
			// can check first-run state
			firstrun: build!(firstrun::Service),
			account_data,
			admin: build!(admin::Service),
			appservice: build!(appservice::Service),
			client,
			config,
			emergency: build!(emergency::Service),
			globals,
			key_backups,
			media,
			oauth: build!(oauth::Service),
			oidc: build!(oidc::Service),
			mailer,
			presence: build!(presence::Service),
			pusher: build!(pusher::Service),
			registration_tokens: build!(registration_tokens::Service),
			rendezvous,
			rooms: rooms::Service {
				alias: build!(rooms::alias::Service),
				auth_chain: rooms_auth_chain,
				delayed_events: build!(rooms::delayed_events::Service),
				directory: rooms_directory,
				event_handler: build!(rooms::event_handler::Service),
				lazy_loading: rooms_lazy_loading,
				membership: build!(rooms::membership::Service),
				metadata: rooms_metadata,
				outlier: rooms_outlier,
				pdu_metadata: build!(rooms::pdu_metadata::Service),
				read_receipt: build!(rooms::read_receipt::Service),
				search: build!(rooms::search::Service),
				short: rooms_short,
				state: build!(rooms::state::Service),
				state_accessor: build!(rooms::state_accessor::Service),
				state_cache: build!(rooms::state_cache::Service),
				state_compressor: rooms_state_compressor,
				summary: build!(rooms::summary::Service),
				threads: build!(rooms::threads::Service),
				timeline: build!(rooms::timeline::Service),
				typing: build!(rooms::typing::Service),
				user: rooms_user,
			},
			federation,
			sending: build!(sending::Service),
			server_keys,
			sync,
			threepid,
			transactions,
			uiaa: build!(uiaa::Service),
			users: build!(users::Service),
			moderation,
			announcements: build!(announcements::Service),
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
