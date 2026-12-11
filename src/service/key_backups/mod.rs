use std::{collections::BTreeMap, sync::Arc};

use conduwuit::{
	Result, err,
	utils::{
		IterStream, MutexMap,
		stream::{ReadyExt, TryIgnore},
	},
};
use database::{Database, Deserialized, Get, Ignore, Interfix, Json, Map};
use futures::StreamExt;
use ruma::{
	OwnedRoomId, OwnedUserId, RoomId, UserId,
	api::client::backup::{BackupAlgorithm, KeyBackupData, RoomKeyBackup},
	serde::Raw,
};
use serde::{Deserialize, Serialize};

use crate::{Dep, globals};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupMetadata {
	pub algorithm: Raw<BackupAlgorithm>,
	pub etag: u64,
	pub count: u64,
}

pub struct Service {
	db: Data,
	services: Services,
	mutex: MutexMap<OwnedUserId, ()>,
}

struct Data {
	db: Arc<Database>,
	backupid_metadata: Arc<Map>,
	backupkeyid_backup: Arc<Map>,
}

struct Services {
	globals: Dep<globals::Service>,
}

impl crate::Service for Service {
	fn build(args: crate::Args<'_>) -> Result<Arc<Self>> {
		Ok(Arc::new(Self {
			db: Data {
				db: args.db.clone(),
				backupid_metadata: args.db["backupid_metadata"].clone(),
				backupkeyid_backup: args.db["backupkeyid_backup"].clone(),
			},
			services: Services {
				globals: args.depend::<globals::Service>("globals"),
			},
			mutex: MutexMap::new(),
		}))
	}

	fn name(&self) -> &str { crate::service::make_name(std::module_path!()) }
}

impl Service {
	pub fn create_backup(
		&self,
		user_id: &UserId,
		backup_metadata: &Raw<BackupAlgorithm>,
	) -> Result<String> {
		let version = self.services.globals.next_count()?.to_string();
		let etag = self.services.globals.next_count()?;

		let key = (user_id, &version);
		let metadata = BackupMetadata {
			algorithm: backup_metadata.clone(),
			etag,
			count: 0,
		};
		self.db.backupid_metadata.put(key, Json(metadata));

		Ok(version)
	}

	pub async fn delete_backup(&self, user_id: &UserId, version: &str) {
		let _lock = self.mutex.lock(user_id).await;
		let _cork = self.db.db.cork_and_flush();

		let key = (user_id, version);
		self.db.backupid_metadata.del(key);

		let key = (user_id, version, Interfix);
		self.db
			.backupkeyid_backup
			.keys_prefix_raw(&key)
			.ignore_err()
			.ready_for_each(|outdated_key| {
				self.db.backupkeyid_backup.remove(outdated_key);
			})
			.await;
	}

	pub async fn update_backup<'a>(
		&self,
		user_id: &UserId,
		version: &'a str,
		backup_metadata: &Raw<BackupAlgorithm>,
	) -> Result<&'a str> {
		let _lock = self.mutex.lock(user_id).await;

		let key = (user_id, version);
		let mut metadata: BackupMetadata = self
			.db
			.backupid_metadata
			.qry(&key)
			.await
			.deserialized()
			.map_err(|_| err!(Request(NotFound("Tried to update nonexistent backup."))))?;

		metadata.algorithm = backup_metadata.clone();
		metadata.etag = self.services.globals.next_count()?;
		self.db.backupid_metadata.put(key, Json(metadata));

		Ok(version)
	}

	pub async fn get_latest_backup_version(&self, user_id: &UserId) -> Result<String> {
		type Key<'a> = (OwnedUserId, &'a str);

		let last_possible_key = (user_id, u64::MAX);
		self.db
			.backupid_metadata
			.rev_keys_from(&last_possible_key)
			.ignore_err()
			.ready_take_while(|(user_id_, _): &Key<'_>| *user_id_ == user_id)
			.map(|(_, version): Key<'_>| version.to_owned())
			.next()
			.await
			.ok_or_else(|| err!(Request(NotFound("No backup versions found"))))
	}

	pub async fn get_latest_backup(&self, user_id: &UserId) -> Result<(String, BackupMetadata)> {
		type Key<'a> = (OwnedUserId, &'a str);
		type KeyVal<'a> = (Key<'a>, BackupMetadata);

		let last_possible_key = (user_id, u64::MAX);
		self.db
			.backupid_metadata
			.rev_stream_from(&last_possible_key)
			.ignore_err()
			.ready_take_while(|((user_id_, _), _): &KeyVal<'_>| *user_id_ == user_id)
			.map(|((_, version), metadata): KeyVal<'_>| (version.to_owned(), metadata))
			.next()
			.await
			.ok_or_else(|| err!(Request(NotFound("No backup found"))))
	}

	pub async fn get_backup(&self, user_id: &UserId, version: &str) -> Result<BackupMetadata> {
		let key = (user_id, version);
		self.db.backupid_metadata.qry(&key).await.deserialized()
	}

	pub async fn add_key(
		&self,
		user_id: &UserId,
		version: &str,
		room_id: &RoomId,
		session_id: &str,
		key_data: &Raw<KeyBackupData>,
	) -> Result<(u64, u64)> {
		self.add_keys(user_id, version, [(room_id, session_id, key_data)])
			.await
	}

	pub async fn add_keys<'a, I>(
		&self,
		user_id: &UserId,
		version: &str,
		keys: I,
	) -> Result<(u64, u64)>
	where
		I: IntoIterator<Item = (&'a RoomId, &'a str, &'a Raw<KeyBackupData>)>,
	{
		let _lock = self.mutex.lock(user_id).await;

		let backup_key = (user_id, version);
		let mut metadata: BackupMetadata = self
			.db
			.backupid_metadata
			.qry(&backup_key)
			.await
			.deserialized()
			.map_err(|_| err!(Request(NotFound("Tried to update nonexistent backup."))))?;

		let entries: Vec<_> = keys
			.into_iter()
			.map(|(room_id, session_id, key_data)| {
				let db_key = database::serialize_key((user_id, version, room_id, session_id))
					.expect("failed to serialize backup key");
				(db_key, key_data.json().get().as_bytes())
			})
			.collect();

		if entries.is_empty() {
			return Ok((metadata.count, metadata.etag));
		}

		let new_keys = entries
			.iter()
			.map(|(k, _)| k.as_slice())
			.stream()
			.get(&self.db.backupkeyid_backup)
			.ready_filter(Result::is_err)
			.count()
			.await;

		metadata.etag = self.services.globals.next_count()?;
		metadata.count = metadata
			.count
			.saturating_add(new_keys.try_into().unwrap_or(u64::MAX));

		let _cork = self.db.db.cork_and_flush();
		self.db
			.backupkeyid_backup
			.insert_batch(entries.iter().map(|(k, v)| (k.as_slice(), *v)));
		self.db.backupid_metadata.put(backup_key, Json(&metadata));

		Ok((metadata.count, metadata.etag))
	}

	pub async fn get_all(
		&self,
		user_id: &UserId,
		version: &str,
	) -> BTreeMap<OwnedRoomId, RoomKeyBackup> {
		type Key<'a> = (Ignore, Ignore, OwnedRoomId, &'a str);
		type KeyVal<'a> = (Key<'a>, Raw<KeyBackupData>);

		let mut rooms = BTreeMap::<OwnedRoomId, RoomKeyBackup>::new();
		let default = || RoomKeyBackup::new(BTreeMap::new());

		let prefix = (user_id, version, Interfix);
		self.db
			.backupkeyid_backup
			.stream_prefix(&prefix)
			.ignore_err()
			.ready_for_each(|((_, _, room_id, session_id), key_backup_data): KeyVal<'_>| {
				rooms
					.entry(room_id)
					.or_insert_with(default)
					.sessions
					.insert(session_id.into(), key_backup_data);
			})
			.await;

		rooms
	}

	pub async fn get_room(
		&self,
		user_id: &UserId,
		version: &str,
		room_id: &RoomId,
	) -> BTreeMap<String, Raw<KeyBackupData>> {
		type KeyVal<'a> = ((Ignore, Ignore, Ignore, &'a str), Raw<KeyBackupData>);

		let prefix = (user_id, version, room_id, Interfix);
		self.db
			.backupkeyid_backup
			.stream_prefix(&prefix)
			.ignore_err()
			.map(|((.., session_id), key_backup_data): KeyVal<'_>| {
				(session_id.to_owned(), key_backup_data)
			})
			.collect()
			.await
	}

	pub async fn get_session(
		&self,
		user_id: &UserId,
		version: &str,
		room_id: &RoomId,
		session_id: &str,
	) -> Result<Raw<KeyBackupData>> {
		let key = (user_id, version, room_id, session_id);

		self.db.backupkeyid_backup.qry(&key).await.deserialized()
	}

	pub async fn delete_all_keys(&self, user_id: &UserId, version: &str) -> Result<(u64, u64)> {
		let _lock = self.mutex.lock(user_id).await;

		let backup_key = (user_id, version);
		let mut metadata: BackupMetadata = self
			.db
			.backupid_metadata
			.qry(&backup_key)
			.await
			.deserialized()
			.map_err(|_| {
				err!(Request(NotFound("Key backup does not exist at version {version:?}")))
			})?;

		let _cork = self.db.db.cork_and_flush();
		let key = (user_id, version, Interfix);
		self.db
			.backupkeyid_backup
			.keys_prefix_raw(&key)
			.ignore_err()
			.ready_for_each(|outdated_key| self.db.backupkeyid_backup.remove(outdated_key))
			.await;

		if metadata.count > 0 {
			metadata.count = 0;
			metadata.etag = self.services.globals.next_count()?;
			self.db.backupid_metadata.put(backup_key, Json(&metadata));
		}

		Ok((metadata.count, metadata.etag))
	}

	pub async fn delete_room_keys(
		&self,
		user_id: &UserId,
		version: &str,
		room_id: &RoomId,
	) -> Result<(u64, u64)> {
		let _lock = self.mutex.lock(user_id).await;

		let backup_key = (user_id, version);
		let mut metadata: BackupMetadata = self
			.db
			.backupid_metadata
			.qry(&backup_key)
			.await
			.deserialized()
			.map_err(|_| {
				err!(Request(NotFound("Key backup does not exist at version {version:?}")))
			})?;

		let _cork = self.db.db.cork_and_flush();
		let mut deleted = 0_u64;
		let key = (user_id, version, room_id, Interfix);
		self.db
			.backupkeyid_backup
			.keys_prefix_raw(&key)
			.ignore_err()
			.ready_for_each(|outdated_key| {
				self.db.backupkeyid_backup.remove(outdated_key);
				deleted = deleted.saturating_add(1);
			})
			.await;

		if deleted > 0 {
			metadata.count = metadata.count.saturating_sub(deleted);
			metadata.etag = self.services.globals.next_count()?;
			self.db.backupid_metadata.put(backup_key, Json(&metadata));
		}

		Ok((metadata.count, metadata.etag))
	}

	pub async fn delete_room_key(
		&self,
		user_id: &UserId,
		version: &str,
		room_id: &RoomId,
		session_id: &str,
	) -> Result<(u64, u64)> {
		let _lock = self.mutex.lock(user_id).await;

		let backup_key = (user_id, version);
		let mut metadata: BackupMetadata = self
			.db
			.backupid_metadata
			.qry(&backup_key)
			.await
			.deserialized()
			.map_err(|_| {
				err!(Request(NotFound("Key backup does not exist at version {version:?}")))
			})?;

		let key = (user_id, version, room_id, session_id);
		if self.db.backupkeyid_backup.contains(&key).await {
			let _cork = self.db.db.cork_and_flush();
			self.db.backupkeyid_backup.del(key);
			metadata.count = metadata.count.saturating_sub(1);
			metadata.etag = self.services.globals.next_count()?;
			self.db.backupid_metadata.put(backup_key, Json(&metadata));
		}

		Ok((metadata.count, metadata.etag))
	}
}
