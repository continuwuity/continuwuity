use std::{fmt::Debug, path::PathBuf};

use conduwuit_macros::config_example_generator;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[config_example_generator(filename = "conduwuit-example.toml", section = "global.database")]
pub struct Database {
	/// This is the only directory where continuwuity will save its data,
	/// including media. Note: this was previously "/var/lib/matrix-conduit".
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
	default_backups_to_keep: i16 = 1;
	default_db_write_buffer_capacity_mb: f64 = 48.0 + super::parallelism_scaled_f64(4.0);
	default_db_cache_capacity_mb: f64 = 128.0 + super::parallelism_scaled_f64(64.0);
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
