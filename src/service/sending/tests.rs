use std::{iter::once, time::Duration};

use futures::StreamExt;
use ruma::{room_id, server_name, user_id};

use super::{Destination, EduBuf, SendingEvent, restart_delay};
use crate::test_utils::test_services;

#[tokio::test]
async fn queued_destinations_lists_each_destination_with_unsent_requests() {
	let (services, path, _database) = test_services().await;
	let db = &services.sending.db;
	let queued_sub = Destination::Federation(server_name!("queued.example.org").to_owned());
	let queued = Destination::Federation(server_name!("queued.example").to_owned());
	let appservice = Destination::Appservice("bridge".to_owned());
	let active = Destination::Federation(server_name!("active.example").to_owned());
	let event = SendingEvent::Edu(EduBuf::from_slice(br#"{"edu_type":"m.typing"}"#));

	db.queue_requests(once((&event, &queued)));
	db.queue_requests(once((&event, &queued)));
	db.queue_requests(once((&event, &queued_sub)));
	db.queue_requests(once((&event, &appservice)));
	db.queue_requests(once((&event, &active)));
	let in_flight: Vec<_> = db.queued_requests(&active).collect().await;
	db.mark_as_active(in_flight.iter());

	let dests = db.queued_destinations().await;

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
	assert_eq!(dests, [appservice, queued_sub, queued]);
}

#[tokio::test]
async fn room_edu_skips_unhealthy_servers() {
	let (services, path, _database) = test_services().await;
	let room_id = room_id!("!room:test.example");
	let up = server_name!("up.example");
	let down = server_name!("down.example");
	let state_cache = &services.rooms.state_cache;
	state_cache.mark_as_joined(user_id!("@a:up.example"), room_id);
	state_cache.mark_as_joined(user_id!("@b:down.example"), room_id);
	state_cache.update_joined_count(room_id).await;
	services.federation.hit_unhealthy(down.to_owned(), None);

	let edu = EduBuf::from_slice(br#"{"edu_type":"m.typing"}"#);
	services.sending.send_edu_room(room_id, edu).await.unwrap();

	let db = &services.sending.db;
	let to_up = db
		.queued_requests(&Destination::Federation(up.to_owned()))
		.count()
		.await;
	let to_down = db
		.queued_requests(&Destination::Federation(down.to_owned()))
		.count()
		.await;

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
	assert_eq!(to_up, 1);
	assert_eq!(to_down, 0);
}

#[test]
fn restart_delay_doubles_up_to_the_cap() {
	assert_eq!(restart_delay(1), Duration::from_millis(2500));
	assert_eq!(restart_delay(2), Duration::from_secs(5));
	assert_eq!(restart_delay(4), Duration::from_secs(20));
	assert_eq!(restart_delay(5), Duration::from_secs(30));
	assert_eq!(restart_delay(u32::MAX), Duration::from_secs(30));
}
