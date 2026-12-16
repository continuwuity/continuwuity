use std::sync::Arc;

use conduwuit::{Err, Result, Server, err, info};
use lettre::{
	AsyncSmtpTransport, AsyncTransport, Tokio1Executor,
	message::{Mailbox, MessageBuilder, header::ContentType},
};

use crate::mailer::messages::MessageTemplate;

pub mod messages;

type Transport = AsyncSmtpTransport<Tokio1Executor>;
type TransportError = lettre::transport::smtp::Error;

pub struct Service {
	transport: Option<(Mailbox, Transport)>,
}

#[async_trait::async_trait]
impl crate::Service for Service {
	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }

	async fn worker(self: Arc<Self>) -> Result<()> {
		if let Some((_, ref transport)) = self.transport {
			match transport.test_connection().await {
				| Ok(true) => {
					info!("SMTP connection test successful");
					Ok(())
				},
				| Ok(false) => {
					Err!("SMTP connection test failed")
				},
				| Err(err) => {
					Err!("SMTP connection test failed: {err}")
				},
			}
		} else {
			info!("SMTP is not configured, email functionality will be unavailable");
			Ok(())
		}
	}
}

impl Service {
	pub(crate) fn build(server: &Arc<Server>) -> Result<Arc<Self>> {
		let transport = server
			.config
			.smtp
			.as_ref()
			.map(|config| -> Result<_> {
				let connection_uri = match (&config.connection_uri, &config.connection_uri_file) {
					| (Some(uri), _) => uri.clone(),
					| (None, Some(path)) => std::fs::read_to_string(path)
						.map_err(|err| err!("Failed to read SMTP connection URI file: {err}"))?,
					| (None, None) => unreachable!(
						"Config validation should guarantee one SMTP connection source."
					),
				};
				let transport = Transport::from_url(&connection_uri)
					.map_err(|err| err!("Failed to set up SMTP transport: {err}"))?
					.build();

				Ok((config.sender.clone(), transport))
			})
			.transpose()?;

		Ok(Arc::new(Self { transport }))
	}

	/// Returns a mailer which allows email to be sent, if SMTP is configured.
	#[must_use]
	pub fn mailer(&self) -> Option<Mailer<'_>> {
		self.transport
			.as_ref()
			.map(|(sender, transport)| Mailer { sender, transport })
	}

	pub fn expect_mailer(&self) -> Result<Mailer<'_>> {
		self.mailer().ok_or_else(|| {
			err!(Request(Unrecognized("This homeserver is not configured to send email.")))
		})
	}
}

pub struct Mailer<'a> {
	sender: &'a Mailbox,
	transport: &'a Transport,
}

impl Mailer<'_> {
	/// Sends an email.
	pub async fn send<Template: MessageTemplate>(
		&self,
		recipient: Mailbox,
		message: Template,
	) -> Result<()> {
		let subject = message.subject();
		let body = message
			.render()
			.map_err(|err| err!("Failed to render message template: {err}"))?;

		let message = MessageBuilder::new()
			.from(self.sender.clone())
			.to(recipient.clone())
			.subject(subject.clone())
			.date_now()
			.header(ContentType::TEXT_PLAIN)
			.body(body)
			.expect("should have been able to construct message");

		self.transport
			.send(message)
			.await
			.map_err(|err: TransportError| err!("Failed to send message: {err}"))?;

		info!(recipient = recipient.to_string(), ?subject, "Email sent");

		Ok(())
	}
}
