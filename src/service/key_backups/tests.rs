use database::Json;
use ruma::{
	RoomId, UserId,
	api::client::backup::{BackupAlgorithm, KeyBackupData},
	serde::Raw,
};
use serde_json::{json, value::to_raw_value};

use crate::{migrations::migrate_backupid_metadata, test_utils::test_services};

fn dummy_algorithm(key: &str) -> Raw<BackupAlgorithm> {
	Raw::from_json(
		to_raw_value(&json!({
			"algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
			"auth_data": { "public_key": key },
		}))
		.unwrap(),
	)
}

fn dummy_key_data(index: u32) -> Raw<KeyBackupData> {
	Raw::from_json(
		to_raw_value(&json!({
			"first_message_index": index,
			"forwarded_count": 0,
			"is_verified": false,
			"session_data": {
				"ephemeral": "test",
				"ciphertext": "test",
				"mac": "test",
			},
		}))
		.unwrap(),
	)
}

#[tokio::test]
async fn backup_metadata_count_and_batched_operations() {
	let (services, path, _database) = test_services().await;
	let backups = &services.key_backups;
	let alice = UserId::parse("@alice:test.example").unwrap();
	let room_a = RoomId::parse("!rooma:test.example").unwrap();
	let room_b = RoomId::parse("!roomb:test.example").unwrap();

	let version = backups
		.create_backup(&alice, &dummy_algorithm("pub1"))
		.unwrap();
	let initial = backups.get_backup(&alice, &version).await.unwrap();
	assert_eq!(initial.count, 0);

	// Empty batch does not error or change count/etag.
	let (count, etag) = backups.add_keys(&alice, &version, []).await.unwrap();
	assert_eq!(count, 0);
	assert_eq!(etag, initial.etag);

	// Nonexistent backup fails.
	let k1 = dummy_key_data(1);
	backups
		.add_keys(&alice, "nonexistent", [(room_a.as_ref(), "s1", &k1)])
		.await
		.unwrap_err();

	// Batch insert across two rooms.
	let k2 = dummy_key_data(2);
	let k3 = dummy_key_data(3);
	let (count, etag) = backups
		.add_keys(&alice, &version, [
			(room_a.as_ref(), "s1", &k1),
			(room_a.as_ref(), "s2", &k2),
			(room_b.as_ref(), "s3", &k3),
		])
		.await
		.unwrap();
	assert_eq!(count, 3);
	assert_ne!(etag, initial.etag);

	// Mixed overwrite (s1) + new key (s4) only increments count by 1.
	let k1_updated = dummy_key_data(0);
	let k4 = dummy_key_data(4);
	let (count, etag_after_mix) = backups
		.add_keys(&alice, &version, [
			(room_a.as_ref(), "s1", &k1_updated),
			(room_b.as_ref(), "s4", &k4),
		])
		.await
		.unwrap();
	assert_eq!(count, 4);
	assert_ne!(etag_after_mix, etag);

	// update_backup preserves count and updates algorithm & etag.
	backups
		.update_backup(&alice, &version, &dummy_algorithm("pub2"))
		.await
		.unwrap();
	let (latest_ver, latest_meta) = backups.get_latest_backup(&alice).await.unwrap();
	assert_eq!(latest_ver, version);
	assert_eq!(latest_meta.count, 4);
	assert_ne!(latest_meta.etag, etag_after_mix);
	assert!(latest_meta.algorithm.json().get().contains("pub2"));

	// Deleting nonexistent key leaves count unchanged; existing key decrements
	// by 1.
	let (count, _) = backups
		.delete_room_key(&alice, &version, &room_a, "missing")
		.await
		.unwrap();
	assert_eq!(count, 4);

	let (count, _) = backups
		.delete_room_key(&alice, &version, &room_a, "s1")
		.await
		.unwrap();
	assert_eq!(count, 3);

	// Deleting all keys in room_b removes 2 keys (s3, s4).
	let (count, _) = backups
		.delete_room_keys(&alice, &version, &room_b)
		.await
		.unwrap();
	assert_eq!(count, 1);

	// Deleting all keys resets count to 0.
	let (count, _) = backups.delete_all_keys(&alice, &version).await.unwrap();
	assert_eq!(count, 0);

	// Deleting backup removes it completely.
	backups.delete_backup(&alice, &version).await;
	backups.get_backup(&alice, &version).await.unwrap_err();

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn migrate_backupid_metadata_consolidates_legacy_tables() {
	let (services, path, _database) = test_services().await;
	let alice = UserId::parse("@alice:test.example").unwrap();
	let bob = UserId::parse("@bob:test.example").unwrap();
	let room_a = RoomId::parse("!rooma:test.example").unwrap();

	let alg = dummy_algorithm("legacy_key");
	let key_data = dummy_key_data(0);

	// Populate legacy tables directly.
	services.db["backupid_algorithm"].put((&alice, "1"), Json(&alg));
	services.db["backupid_etag"].put((&alice, "1"), 42_u64);
	services.db["backupkeyid_backup"]
		.put_raw((&alice, "1", &room_a, "s1"), key_data.json().get());
	services.db["backupkeyid_backup"]
		.put_raw((&alice, "1", &room_a, "s2"), key_data.json().get());

	// Backup with zero keys.
	services.db["backupid_algorithm"].put((&bob, "2"), Json(&alg));
	services.db["backupid_etag"].put((&bob, "2"), 99_u64);

	migrate_backupid_metadata(&services).await.unwrap();

	let alice_meta = services.key_backups.get_backup(&alice, "1").await.unwrap();
	assert_eq!(alice_meta.etag, 42);
	assert_eq!(alice_meta.count, 2);
	assert!(alice_meta.algorithm.json().get().contains("legacy_key"));

	let bob_meta = services.key_backups.get_backup(&bob, "2").await.unwrap();
	assert_eq!(bob_meta.etag, 99);
	assert_eq!(bob_meta.count, 0);

	drop(services);
	std::fs::remove_dir_all(path).unwrap();
}
