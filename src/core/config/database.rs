use std::{fmt::Debug, path::PathBuf};

use conduwuit_macros::config_example_generator;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[config_example_generator(filename = "conduwuit-example.toml", section = "global.database")]
pub struct Database {
	/// This is the only directory where continuwuity will save its data,
	/// including media.
	///
	/// YOU NEED TO EDIT THIS, UNLESS you are running continuwuity as a
	/// `systemd` service. The service file sets it to `/var/lib/conduwuit`
	/// using an environment variable and also grants write access.
	///
	/// example: "/var/lib/conduwuit"
	pub path: PathBuf,

	/// continuwuity supports online database backups using RocksDB's Backup
	/// engine API. To use this, set a database backup path that continuwuity
	/// can write to.
	///
	/// If you are using systemd, you will need to add the path to
	/// ReadWritePaths in the service file, preferably via a drop-in file
	/// through `systemctl edit`.
	///
	/// For more information, see:
	/// https://continuwuity.org/maintenance.html#backups
	///
	/// example: "/opt/continuwuity-db-backups"
	///
	/// default: none
	pub backup_path: Option<PathBuf>,

	/// The amount of online RocksDB database backups to keep/retain, if using
	/// "database_backup_path", before deleting the oldest one.
	///
	/// default: 1
	#[serde(default = "default_backups_to_keep")]
	pub backups_to_keep: i16,

	/// Set this to any float value in megabytes for continuwuity to tell the
	/// database engine that this much memory is available for database read
	/// caches.
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// Similar to the individual LRU caches, this is scaled up with your CPU
	/// core count.
	///
	/// This defaults to 128.0 + (64.0 * CPU core count).
	///
	/// default: varies by system
	///
	/// display: hidden
	#[serde(default = "default_db_cache_capacity_mb")]
	pub cache_capacity_mb: f64,

	/// Set this to any float value in megabytes for continuwuity to tell the
	/// database engine that this much memory is available for database write
	/// caches.
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// Similar to the individual LRU caches, this is scaled up with your CPU
	/// core count.
	///
	/// This defaults to 48.0 + (4.0 * CPU core count).
	///
	/// default: varies by system
	///
	/// display: hidden
	#[serde(default = "default_db_write_buffer_capacity_mb")]
	pub write_buffer_capacity_mb: f64,

	/// display: nested
	pub rocksdb: RocksDB,

	/// display: nested
	pub caches: Caches,
}

config_defaults! {
	default_backups_to_keep: i16 = 1;
	default_db_write_buffer_capacity_mb: f64 = 48.0 + super::parallelism_scaled_f64(4.0);
	default_db_cache_capacity_mb: f64 = 128.0 + super::parallelism_scaled_f64(64.0);
}

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.database.caches",
	header = "\n# Options specifically relating to the database caches (advanced)"
)]
pub struct Caches {
	/// Set this to any float value to multiply continuwuity's in-memory LRU
	/// caches with such as "auth_chain_cache_capacity".
	///
	/// May be useful if you have significant memory to spare to increase
	/// performance.
	///
	/// If you have low memory, reducing this may be viable.
	///
	/// By default, the individual caches such as "auth_chain_cache_capacity"
	/// are scaled by your CPU core count.
	///
	/// default: 1.0
	#[serde(default = "default_cache_capacity_modifier")]
	pub cache_capacity_modifier: f64,

	/// The maximum number of Persisted Data Units (PDUs) to cache.
	/// Accepts any 32-bit integer.
	///
	/// PDUs are events broadcast from one homeserver to any others that have
	/// joined the same room (identified by Room ID). They are persisted in
	/// long-term storage and record the history of messages and state
	/// for a room.
	///
	/// An example of a PDU would be a message or joining a room.
	///
	/// Setting this higher might be useful if the server has a large memory
	/// capacity and is noticeably I/O limited.
	///
	/// default: 100,000 + (10,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_pdu_cache_capacity")]
	pub pdu_cache_capacity: u32,

	/// The maximum number of auth chains to cache.
	/// Accepts any 32-bit integer.
	///
	/// When determining is a user is authorized to send an event,
	/// the server will first check the cache for an auth chain.
	/// If the auth chain is not present in the cache,
	/// The server will read the auth chain from the database
	/// and add it to the cache.
	///
	/// default: 100,000 + (10,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_auth_chain_cache_capacity")]
	pub auth_chain_cache_capacity: u32,

	/// Determines the cache size for eventid data references.
	/// Accepts any 32-bit integer.
	///
	/// Each matrix event can be referenced in the database via either
	/// an eventid (string) or a shorteventid (64-bit integer).
	/// This caps the capacity of cached eventids referenced
	/// by their shorteventid.
	///
	/// default: 100,000 + (50,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_shorteventid_cache_capacity")]
	pub shorteventid_cache_capacity: u32,

	/// Determines the cache size for eventid data references.
	/// Accepts any 32-bit integer.
	///
	/// Each matrix event can be referenced in the database via either
	/// an eventid (string) or a shorteventid (64-bit integer).
	/// This caps the capacity of cached shorteventids referenced
	/// by their eventid.
	///
	/// This defaults to
	///
	/// default: 100,000 + (25,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_eventidshort_cache_capacity")]
	pub eventidshort_cache_capacity: u32,

	/// Determines the cache size for pdu data references.
	/// Accepts any 32-bit integer.
	///
	/// This caps the capacity of cached pdus referenced
	/// by their eventid.
	///
	/// default: 100,000 + (25,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_eventid_pdu_cache_capacity")]
	pub eventid_pdu_cache_capacity: u32,

	/// Determines the cache size for state key data references.
	/// Accepts any 32-bit integer.
	///
	/// State keys are used by the server to verify that a token
	/// from a third-party invite event was actually generated
	/// by the server where the room resides.
	///
	/// These state keys can be referenced in the database via either
	/// a statekey (string) or a shortstatekey (64-bit integer).
	/// This caps the capacity of cached statekeys referenced
	/// by shortstatekeys.
	///
	/// default: 100,000 + (10,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_shortstatekey_cache_capacity")]
	pub shortstatekey_cache_capacity: u32,

	/// Determines the cache size for state key data references.
	/// Accepts any 32-bit integer.
	///
	/// State keys are used by the server to verify that a token
	/// from a third-party invite event was actually generated
	/// by the server where the room resides.
	///
	/// These state keys can be referenced in the database via either
	/// a statekey (string) or a shortstatekey (64-bit integer).
	/// This caps the capacity of cached shortstatekeys referenced
	/// by statekeys.
	///
	/// default: 100,000 + (10,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_statekeyshort_cache_capacity")]
	pub statekeyshort_cache_capacity: u32,

	/// Determines the cache size for event_data references scoped
	/// by server_name.
	/// Accepts any 32-bit integer.
	///
	/// Event data can be referenced in the database by server name.
	/// This is useful if the server needs to clear all events associated
	/// with a particular federated server, for example.
	/// This caps the capacity of cached event_data referenced
	/// by server_name.
	///
	/// default: 500,000 + (100,000 * CPU core count)
	///
	/// display: hidden
	#[serde(default = "default_servernameevent_data_cache_capacity")]
	pub servernameevent_data_cache_capacity: u32,

	/// Determines the cache size for room states.
	/// Accepts any 32-bit integer.
	///
	/// To ensure data integrity of room events across asynchronous
	/// requests from federated servers, Matrix tracks the state
	/// of a room using a statehash and the changes since the
	/// previous (parent) statehash.
	/// This caps the capacity of cached room state data.
	///
	/// default: 100 * CPU core count
	///
	/// display: hidden
	#[serde(default = "default_stateinfo_cache_capacity")]
	pub stateinfo_cache_capacity: u32,
}

config_defaults! {
	default_cache_capacity_modifier: f64 = 1.0;
	default_pdu_cache_capacity: u32 = super::parallelism_scaled_u32(10_000).saturating_add(100_000);
	default_auth_chain_cache_capacity: u32 = super::parallelism_scaled_u32(10_000).saturating_add(100_000);
	default_shorteventid_cache_capacity: u32 = super::parallelism_scaled_u32(50_000).saturating_add(100_000);
	default_eventidshort_cache_capacity: u32 = super::parallelism_scaled_u32(25_000).saturating_add(100_000);
	default_eventid_pdu_cache_capacity: u32 = super::parallelism_scaled_u32(25_000).saturating_add(100_000);
	default_shortstatekey_cache_capacity: u32 = super::parallelism_scaled_u32(10_000).saturating_add(100_000);
	default_statekeyshort_cache_capacity: u32 = super::parallelism_scaled_u32(10_000).saturating_add(100_000);
	default_servernameevent_data_cache_capacity: u32 = super::parallelism_scaled_u32(100_000).saturating_add(500_000);
	default_stateinfo_cache_capacity: u32 = super::parallelism_scaled_u32(100);
}

#[derive(Debug, Deserialize)]
#[config_example_generator(
	filename = "conduwuit-example.toml",
	section = "global.database.rocksdb",
	header = "\n# Options specifically relating to the rocksdb engine (advanced)"
)]
pub struct RocksDB {
	/// Sets the RocksDB log level.
	///
	/// This is not the same as continuwuity's log level!
	/// This is the log level for the RocksDB engine/library which show up in
	/// your database directory as `LOG` files. continuwuity will always log
	/// RocksDB errors as normal through tracing or panics if severe, for
	/// safety.
	///
	/// examples: "debug", "info", "warn", "fatal", "error"
	/// Unrecognised values default to "error". "debug" is the most verbose.
	///
	/// default: "warn"
	#[serde(default = "default_rocksdb_log_level")]
	pub log_level: String,

	/// Max RocksDB `LOG` file size before rotating in bytes. Defaults to 4MB in
	/// bytes.
	///
	/// default: 4194304
	#[serde(default = "default_rocksdb_max_log_file_size")]
	pub max_log_file_size: usize,

	/// Maximum number of LOG files RocksDB will keep. This must *not* be set to
	/// 0. It must be at least 1. Defaults to 3 as these are not very useful
	/// unless troubleshooting/debugging a RocksDB bug.
	///
	/// default: 3
	#[serde(default = "default_rocksdb_max_log_files")]
	pub max_log_files: usize,

	/// Enables direct-io to increase database performance via unbuffered I/O.
	///
	/// For more details about direct I/O and RockDB, see:
	/// https://github.com/facebook/rocksdb/wiki/Direct-IO
	///
	/// Set this option to false if the database resides on a filesystem which
	/// does not support direct-io like FUSE, or any form of complex filesystem
	/// setup such as possibly ZFS. Since this is uncommon, it is enabled by
	/// default.
	///
	/// default: true
	#[serde(default = "true_")]
	pub direct_io: bool,

	/// Level of compression the specified compression algorithm for RocksDB to
	/// use.
	///
	/// Default is 32767, which is internally read by RocksDB as the default
	/// magic number and translated to the library's default compression level
	/// as they all differ. See their `kDefaultCompressionLevel`.
	///
	/// Note when using the default value we may override it with a setting
	/// tailored specifically for continuwuity.
	///
	/// default: 32767
	///
	/// display: hidden
	#[serde(default = "default_rocksdb_compression_level")]
	pub compression_level: i32,

	/// Level of compression the specified compression algorithm for the
	/// bottommost level/data for RocksDB to use. Default is 32767, which is
	/// internally read by RocksDB as the default magic number and translated to
	/// the library's default compression level as they all differ. See their
	/// `kDefaultCompressionLevel`.
	///
	/// Since this is the bottommost level (generally old and least used data),
	/// it may be desirable to have a very high compression level here as it's
	/// less likely for this data to be used. Research your chosen compression
	/// algorithm.
	///
	/// Note when using the default value we may override it with a setting
	/// tailored specifically for continuwuity.
	///
	/// default: 32767
	///
	/// display: hidden
	#[serde(default = "default_rocksdb_bottommost_compression_level")]
	pub bottommost_compression_level: i32,

	/// Enables or disables paranoid SST file checks. This can improve RocksDB
	/// database consistency at a potential performance impact due to further
	/// safety checks ran.
	///
	/// For more information, see:
	/// https://github.com/facebook/rocksdb/wiki/Online-Verification#columnfamilyoptionsparanoid_file_checks
	///
	/// default: false
	///
	/// display: hidden
	#[serde(default)]
	pub paranoid_file_checks: bool,
}

config_defaults! {
	true_: bool = true;
	default_rocksdb_log_level: String = "warn".to_owned();
	default_rocksdb_max_log_file_size: usize = 4 * 1024 * 1024;
	default_rocksdb_max_log_files: usize = 3;
	default_rocksdb_compression_level: i32 = 32767;
	default_rocksdb_bottommost_compression_level: i32 = 32767;
	// Default RocksDB compression level is 32767, which is internally read by
	// RocksDB as the default magic number and translated to the library's default
	// compression level as they all differ. See their `kDefaultCompressionLevel`.
	// default_rocksdb_compression_level: i32 = 32767;
	// default_rocksdb_bottommost_compression_level: i32 = 32767;
}
