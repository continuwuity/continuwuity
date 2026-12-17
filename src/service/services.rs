use std::sync::{Arc, Weak};

use conduwuit::{
	Result, Server, debug, debug_info, error, info, trace, utils::stream::IterStream,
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
	service::{BuildCtx, FromDeps, Service},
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
	pub(crate) lifecycle: Arc<[Weak<dyn Service>]>,
	pub server: Arc<Server>,
	pub db: Arc<Database>,
}

impl Services {
	pub async fn build(server: Arc<Server>) -> Result<Arc<Self>> {
		let db = Database::open(&server).await?;
		let mut ctx = BuildCtx::new();
		ctx.insert(server.clone());
		ctx.insert(db.clone());

		// We must construct dependencies in a topological ordering
		// i.e. We have to construct a service before any service that
		// depends on it, otherwise it will panic.
		// Try to keep this file organised!

		// Layer 0 (leaf services with zero service dependencies)
		ctx.build_service::<config::Service>()?;
		ctx.build_service::<globals::Service>()?;
		ctx.build_service::<client::Service>()?;
		ctx.build_service::<mailer::Service>()?;
		ctx.build::<rendezvous::Service>()?;
		ctx.build::<sync::Service>()?;
		ctx.build::<rooms::directory::Service>()?;
		ctx.build::<rooms::lazy_loading::Service>()?;
		ctx.build::<rooms::outlier::Service>()?;

		// Layer 1 (depend only on Layer 0 / earlier Layer 1)
		ctx.build::<rooms::short::Service>()?;
		ctx.build::<rooms::metadata::Service>()?;
		ctx.build_service::<rooms::state_compressor::Service>()?;
		ctx.build::<rooms::timeline::Data>()?;
		ctx.build::<rooms::auth_chain::Service>()?;
		ctx.build::<rooms::user::Service>()?;
		ctx.build::<account_data::Service>()?;
		ctx.build::<users::Data>()?;
		ctx.build::<oauth::Data>()?;
		ctx.build::<sending::Data>()?;
		ctx.insert(appservice::Registry::new());
		ctx.build::<rooms::read_receipt::Data>()?;
		ctx.build::<rooms::alias::Data>()?;
		ctx.build::<rooms::state::Data>()?;
		ctx.build::<rooms::state_cache::Data>()?;
		ctx.build::<rooms::threads::Data>()?;
		ctx.build::<moderation::Service>()?;
		ctx.build::<antispam::Service>()?;
		ctx.build::<key_backups::Service>()?;
		ctx.build::<threepid::Service>()?;
		ctx.build_service::<transactions::Service>()?;

		let (keypair, verify_keys) = server_keys::keypair::init(&db)?;
		ctx.insert(keypair);
		ctx.insert(verify_keys);
		ctx.build_service::<federation::Service>()?;
		ctx.build_service::<server_keys::Service>()?;

		ctx.build_service::<media::Service>()?;
		ctx.build::<rooms::state_accessor::Service>()?;
		ctx.build::<rooms::state_cache::Service>()?;
		ctx.build::<rooms::pdu_metadata::Service>()?;
		ctx.build_service::<rooms::state::Service>()?;
		ctx.build::<pusher::Service>()?;
		ctx.build::<rooms::threads::Service>()?;
		ctx.build::<rooms::search::Service>()?;
		ctx.build_service::<sending::Service>()?;
		ctx.build::<rooms::read_receipt::Service>()?;
		ctx.build_service::<presence::Service>()?;
		let (admin_handle, admin_receiver) = admin::Handle::new(&ctx);
		ctx.insert(admin_handle);
		ctx.insert(admin_receiver);
		ctx.build::<rooms::alias::Service>()?;
		ctx.build_service::<rooms::timeline::Service>()?;
		ctx.build_service::<rooms::event_handler::Service>()?;
		ctx.build::<rooms::membership::Service>()?;
		ctx.build_service::<rooms::delayed_events::Service>()?;
		ctx.build_service::<admin::Service>()?;
		ctx.build_service::<firstrun::Service>()?;
		ctx.build::<registration_tokens::Service>()?;
		ctx.build::<users::Service>()?;
		ctx.build_service::<appservice::Service>()?;
		ctx.build::<oauth::Service>()?;
		ctx.build_service::<announcements::Service>()?;
		ctx.build_service::<emergency::Service>()?;
		ctx.build_service::<oidc::Service>()?;
		ctx.build::<uiaa::Service>()?;
		ctx.build::<rooms::summary::Service>()?;
		ctx.build::<rooms::typing::Service>()?;

		let services = Arc::new(Self {
			firstrun: ctx.get(),
			account_data: ctx.get(),
			admin: ctx.get(),
			appservice: ctx.get(),
			client: ctx.get(),
			config: ctx.get(),
			emergency: ctx.get(),
			globals: ctx.get(),
			key_backups: ctx.get(),
			media: ctx.get(),
			oauth: ctx.get(),
			oidc: ctx.get(),
			mailer: ctx.get(),
			presence: ctx.get(),
			pusher: ctx.get(),
			registration_tokens: ctx.get(),
			rendezvous: ctx.get(),
			rooms: rooms::Service::from_deps(&ctx),
			federation: ctx.get(),
			sending: ctx.get(),
			server_keys: ctx.get(),
			sync: ctx.get(),
			threepid: ctx.get(),
			transactions: ctx.get(),
			uiaa: ctx.get(),
			users: ctx.get(),
			moderation: ctx.get(),
			announcements: ctx.get(),
			antispam: ctx.get(),

			manager: Mutex::new(None),
			lifecycle: ctx.into_lifecycle(),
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
		for service in self.lifecycle.iter().filter_map(Weak::upgrade) {
			trace!("Interrupting {}", service.name());
			service.interrupt();
		}
	}

	/// Iterate over lifecycle services
	fn services(&self) -> impl Stream<Item = Arc<dyn Service>> + Send {
		self.lifecycle
			.iter()
			.filter_map(Weak::upgrade)
			.collect::<Vec<_>>()
			.into_iter()
			.stream()
	}
}
