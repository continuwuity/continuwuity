use std::{
	any::Any,
	panic::{RefUnwindSafe, UnwindSafe},
};

use super::Error;

impl UnwindSafe for Error {}
impl RefUnwindSafe for Error {}

impl Error {
	#[must_use]
	#[inline]
	pub fn from_panic(e: Box<dyn Any + Send>) -> Self { Self::Panic(e) }

	#[inline]
	pub fn into_panic(self) -> Box<dyn Any + Send + 'static> {
		match self {
			| Self::Panic(e) => e,
			| Self::JoinError(e) => e.into_panic(),
			| _ => Box::new(self),
		}
	}

	/// Check if the Error is trafficking a panic object.
	#[inline]
	pub fn is_panic(&self) -> bool {
		match &self {
			| Self::Panic(..) => true,
			| Self::JoinError(e) => e.is_panic(),
			| _ => false,
		}
	}
}
