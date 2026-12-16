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

		// Layer 0 (leaf services with zero service dependencies)
		ctx.register(config::Service::build(&ctx)?);
		ctx.register(globals::Service::build(&ctx)?);
		ctx.register(client::Service::build(&ctx)?);
		ctx.register(mailer::Service::build(&ctx)?);
		ctx.insert(rendezvous::Service::build()?);
		ctx.insert(sync::Service::build()?);
		ctx.insert(rooms::directory::Service::build(&ctx)?);
		ctx.insert(rooms::lazy_loading::Service::build(&ctx)?);
		ctx.insert(rooms::outlier::Service::build(&ctx)?);

		// Layer 1 (depend only on Layer 0 / earlier Layer 1)
		ctx.insert(rooms::short::Service::build(&ctx)?);
		ctx.insert(rooms::metadata::Service::build(&ctx)?);
		ctx.register(rooms::state_compressor::Service::build(&ctx)?);
		ctx.insert(rooms::timeline::Data::new(&ctx));
		ctx.insert(rooms::auth_chain::Service::build(&ctx)?);
		ctx.insert(rooms::user::Service::build(&ctx)?);
		ctx.insert(account_data::Service::build(&ctx)?);
		ctx.insert(users::Data::new(&ctx));
		ctx.insert(oauth::Data::new(&ctx));
		ctx.insert(sending::Data::new(&ctx));
		ctx.insert(appservice::Registry::new());
		ctx.insert(rooms::read_receipt::Data::new(&ctx));
		ctx.insert(rooms::alias::Data::new(&ctx));
		ctx.insert(rooms::state::Data::new(&ctx));
		ctx.insert(rooms::state_cache::Data::new(&ctx));
		ctx.insert(rooms::threads::Data::new(&ctx));
		ctx.insert(moderation::Service::build(&ctx)?);
		ctx.insert(antispam::Service::build(&ctx)?);
		ctx.insert(key_backups::Service::build(&ctx)?);
		ctx.insert(threepid::Service::build(&ctx)?);
		ctx.register(transactions::Service::build(&ctx)?);

		let (keypair, verify_keys) = server_keys::keypair::init(&db)?;
		ctx.insert(keypair);
		ctx.register(federation::Service::build(&ctx)?);
		ctx.register(server_keys::Service::build(&ctx, verify_keys)?);

		ctx.register(media::Service::build(&ctx)?);
		ctx.insert(rooms::state_accessor::Service::build(&ctx)?);
		ctx.insert(rooms::state_cache::Service::build(&ctx)?);
		ctx.insert(rooms::pdu_metadata::Service::build(&ctx)?);
		ctx.register(rooms::state::Service::build(&ctx)?);
		ctx.insert(pusher::Service::build(&ctx)?);
		ctx.insert(rooms::threads::Service::build(&ctx)?);
		ctx.insert(rooms::search::Service::build(&ctx)?);
		ctx.register(sending::Service::build(&ctx)?);
		ctx.insert(rooms::read_receipt::Service::build(&ctx)?);
		ctx.register(presence::Service::build(&ctx)?);
		let (admin_handle, admin_receiver) = admin::Handle::new(&ctx);
		ctx.insert(admin_handle);
		ctx.insert(rooms::alias::Service::build(&ctx)?);
		ctx.register(rooms::timeline::Service::build(&ctx)?);
		ctx.register(rooms::event_handler::Service::build(&ctx)?);
		ctx.insert(rooms::membership::Service::build(&ctx)?);
		ctx.register(rooms::delayed_events::Service::build(&ctx)?);
		ctx.register(admin::Service::build(&ctx, admin_receiver)?);
		ctx.register(firstrun::Service::build(&ctx)?);
		ctx.insert(registration_tokens::Service::build(&ctx)?);
		ctx.insert(users::Service::build(&ctx)?);
		ctx.register(appservice::Service::build(&ctx)?);
		ctx.insert(oauth::Service::build(&ctx)?);
		ctx.register(announcements::Service::build(&ctx)?);
		ctx.register(emergency::Service::build(&ctx)?);
		ctx.register(oidc::Service::build(&ctx)?);
		ctx.insert(uiaa::Service::build(&ctx)?);
		ctx.insert(rooms::summary::Service::build(&ctx)?);
		ctx.insert(rooms::typing::Service::build(&ctx)?);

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
