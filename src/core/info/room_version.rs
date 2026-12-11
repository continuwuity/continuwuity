//! Room version support

use std::iter::once;

use ruma::{RoomVersionId, api::client::discovery::get_capabilities::v3::RoomVersionStability};

use crate::{at, config::experiments::ToggledExperiment, is_equal_to};

/// Supported and stable room versions
pub const STABLE_ROOM_VERSIONS: &[RoomVersionId] = &[
	RoomVersionId::V6,
	RoomVersionId::V7,
	RoomVersionId::V8,
	RoomVersionId::V9,
	RoomVersionId::V10,
	RoomVersionId::V11,
	RoomVersionId::V12,
];

/// Experimental, partially supported room versions
pub const UNSTABLE_ROOM_VERSIONS: &[RoomVersionId] =
	&[RoomVersionId::V3, RoomVersionId::V4, RoomVersionId::V5, RoomVersionId::MSC4600];

type RoomVersion = (RoomVersionId, RoomVersionStability);

impl crate::Server {
	pub fn supported_room_version(&self, version: &RoomVersionId) -> bool {
		self.supported_room_versions().any(is_equal_to!(*version))
	}

	pub fn supported_room_versions(&self) -> impl Iterator<Item = RoomVersionId> + '_ {
		Self::available_room_versions()
			.filter(|(version, stability)| self.version_is_enabled(version, stability))
			.map(at!(0))
	}

	pub fn available_room_versions() -> impl Iterator<Item = RoomVersion> {
		available_room_versions()
	}

	fn version_is_enabled(
		&self,
		version: &RoomVersionId,
		stability: &RoomVersionStability,
	) -> bool {
		if *stability == RoomVersionStability::Stable {
			true
		} else if self.config.allow_unstable_room_versions {
			if *version == RoomVersionId::MSC4600 {
				self.config.experiments.msc4600.is_enabled()
			} else {
				true
			}
		} else {
			false
		}
	}
}

pub fn available_room_versions() -> impl Iterator<Item = RoomVersion> {
	let unstable_room_versions = UNSTABLE_ROOM_VERSIONS
		.iter()
		.cloned()
		.zip(once(RoomVersionStability::Unstable).cycle());

	STABLE_ROOM_VERSIONS
		.iter()
		.cloned()
		.zip(once(RoomVersionStability::Stable).cycle())
		.chain(unstable_room_versions)
}
