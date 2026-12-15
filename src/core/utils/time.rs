pub mod jitter;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use jitter::jitter;

use crate::{Result, err};

#[inline]
#[must_use]
#[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
pub fn now_millis() -> u64 {
	UNIX_EPOCH
		.elapsed()
		.expect("positive duration after epoch")
		.as_millis() as u64
}

/// Returns a capped linear retry delay for a failed attempt.
#[must_use]
pub fn linear_backoff(base: Duration, limit: Duration, attempt: u32) -> Duration {
	base.saturating_mul(attempt).min(limit)
}

/// Returns a saturated Unix-millisecond deadline after `duration`.
#[must_use]
pub fn millis_from_now(duration: Duration) -> u64 { add_millis(now_millis(), duration) }

fn add_millis(now: u64, duration: Duration) -> u64 {
	now.saturating_add(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

#[inline]
pub fn parse_timepoint_ago(ago: &str) -> Result<SystemTime> {
	timepoint_ago(parse_duration(ago)?)
}

#[inline]
pub fn timepoint_ago(duration: Duration) -> Result<SystemTime> {
	SystemTime::now()
		.checked_sub(duration)
		.ok_or_else(|| err!(Arithmetic("Duration {duration:?} is too large")))
}

#[inline]
pub fn timepoint_from_now(duration: Duration) -> Result<SystemTime> {
	SystemTime::now()
		.checked_add(duration)
		.ok_or_else(|| err!(Arithmetic("Duration {duration:?} is too large")))
}

#[inline]
pub fn parse_duration(duration: &str) -> Result<Duration> {
	use jiff::{Timestamp, fmt::friendly::SpanParser, tz::TimeZone};

	let span = SpanParser::new()
		.parse_span(duration)
		.map_err(|error| err!("'{duration:?}' is not a valid duration string: {error:?}"))?;
	let now = TimeZone::UTC.to_datetime(Timestamp::now());
	let signed = span
		.to_duration(now)
		.map_err(|error| err!("'{duration:?}' is not a valid duration string: {error:?}"))?;

	Duration::try_from(signed)
		.map_err(|error| err!("'{duration:?}' is not a valid duration string: {error:?}"))
}

#[must_use]
pub fn rfc2822_from_seconds(epoch: i64) -> String {
	use jiff::fmt::rfc2822::DateTimePrinter;
	let ts = jiff::Timestamp::from_second(epoch).unwrap_or_default();
	DateTimePrinter::new()
		.timestamp_to_string(&ts)
		.unwrap_or_default()
}

#[must_use]
pub fn rfc2822_from_system_time(ts: SystemTime) -> String {
	use jiff::fmt::rfc2822::DateTimePrinter;
	let ts = jiff_from_system_time(ts);
	DateTimePrinter::new()
		.timestamp_to_string(&ts)
		.unwrap_or_default()
}

#[must_use]
pub fn iso8601_from_system_time(ts: SystemTime) -> String {
	jiff_from_system_time(ts).to_string()
}

fn jiff_from_system_time(ts: SystemTime) -> jiff::Timestamp {
	let micros_since_unix = ts
		.duration_since(SystemTime::UNIX_EPOCH)
		.unwrap_or_default()
		.as_micros();
	jiff::Timestamp::from_microsecond(micros_since_unix.try_into().unwrap_or_default())
		.unwrap_or_default()
}

#[must_use]
#[allow(clippy::as_conversions, clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn pretty(d: Duration) -> String {
	use Unit::*;

	let fmt = |w, u| {
		if w == 1 {
			format!("{w} {u}")
		} else {
			format!("{w} {u}s")
		}
	};
	let gen64 = |w, u| fmt(w, u);
	let gen128 = |w, u| gen64(u64::try_from(w).expect("u128 to u64"), u);
	match whole_and_frac(d) {
		| (Days(whole), _) => gen64(whole, "day"),
		| (Hours(whole), _) => gen64(whole, "hour"),
		| (Mins(whole), _) => gen64(whole, "minute"),
		| (Secs(whole), _) => gen64(whole, "second"),
		| (Millis(whole), _) => gen128(whole, "millisecond"),
		| (Micros(whole), _) => gen128(whole, "microsecond"),
		| (Nanos(whole), _) => gen128(whole, "nanosecond"),
	}
}

/// Return a pair of (whole part, frac part) from a duration where. The whole
/// part is the largest Unit containing a non-zero value, the frac part is a
/// rational remainder left over.
#[must_use]
#[allow(clippy::as_conversions, clippy::cast_precision_loss)]
pub fn whole_and_frac(d: Duration) -> (Unit, f64) {
	use Unit::*;

	let whole = whole_unit(d);
	(whole, match whole {
		| Days(_) => (d.as_secs() % 86_400) as f64 / 86_400.0,
		| Hours(_) => (d.as_secs() % 3_600) as f64 / 3_600.0,
		| Mins(_) => (d.as_secs() % 60) as f64 / 60.0,
		| Secs(_) => f64::from(d.subsec_millis()) / 1000.0,
		| Millis(_) => f64::from(d.subsec_micros()) / 1000.0,
		| Micros(_) => f64::from(d.subsec_nanos()) / 1000.0,
		| Nanos(_) => 0.0,
	})
}

/// Return the largest Unit which represents the duration. The value is
/// rounded-down, but never zero.
#[must_use]
pub fn whole_unit(d: Duration) -> Unit {
	use Unit::*;

	match d.as_secs() {
		| 86_400.. => Days(d.as_secs() / 86_400),
		| 3_600..=86_399 => Hours(d.as_secs() / 3_600),
		| 60..=3_599 => Mins(d.as_secs() / 60),
		| _ => match d.as_micros() {
			| 1_000_000.. => Secs(d.as_secs()),
			| 1_000..=999_999 => Millis(d.subsec_millis().into()),
			| _ => match d.as_nanos() {
				| 1_000.. => Micros(d.subsec_micros().into()),
				| _ => Nanos(d.subsec_nanos().into()),
			},
		},
	}
}

#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum Unit {
	Days(u64),
	Hours(u64),
	Mins(u64),
	Secs(u64),
	Millis(u128),
	Micros(u128),
	Nanos(u128),
}

#[derive(Eq, PartialEq, Clone, Copy, Debug)]
pub enum TimeDirection {
	Before,
	After,
}

/// Checks if `item_time` is before or after `time_boundary`.
/// If both times are the same, it will return true for both directions, as the
/// matching is inclusive.
#[must_use]
pub fn is_within_bounds(
	item_time: SystemTime,
	time_boundary: SystemTime,
	direction: TimeDirection,
) -> bool {
	match direction {
		| TimeDirection::Before => item_time <= time_boundary,
		| TimeDirection::After => item_time >= time_boundary,
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::{add_millis, linear_backoff, parse_duration, parse_timepoint_ago};

	#[test]
	fn linear_backoff_scales_and_caps() {
		let base = Duration::from_secs(10);
		let limit = Duration::from_secs(25);

		assert_eq!(linear_backoff(base, limit, 0), Duration::ZERO);
		assert_eq!(linear_backoff(base, limit, 1), Duration::from_secs(10));
		assert_eq!(linear_backoff(base, limit, 2), Duration::from_secs(20));
		assert_eq!(linear_backoff(base, limit, 3), limit);
		assert_eq!(linear_backoff(base, limit, u32::MAX), limit);
	}

	#[test]
	fn millis_deadline_saturates() {
		assert_eq!(add_millis(10, Duration::from_millis(20)), 30);
		assert_eq!(add_millis(u64::MAX, Duration::from_millis(1)), u64::MAX);
		assert_eq!(add_millis(0, Duration::from_secs(u64::MAX)), u64::MAX);
	}

	#[test]
	fn parse_duration_supports_time_and_calendar_units() {
		assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
		assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
		assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7_200));
		assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));

		assert_eq!(parse_duration("3d").unwrap(), Duration::from_hours(72));
		assert_eq!(parse_duration("7d").unwrap(), Duration::from_hours(168));
		assert_eq!(parse_duration("2w").unwrap(), Duration::from_hours(336));

		let one_month = parse_duration("1mo").unwrap();
		assert!(one_month >= Duration::from_hours(672));
		assert!(one_month <= Duration::from_hours(744));

		let one_year = parse_duration("1y").unwrap();
		assert!(one_year >= Duration::from_hours(8_760));
		assert!(one_year <= Duration::from_hours(8_784));

		parse_duration("1y 2mo 3d").unwrap();
		parse_timepoint_ago("3d").unwrap();
		parse_timepoint_ago("1y").unwrap();
	}

	#[test]
	fn parse_duration_rejects_negative_and_invalid() {
		parse_duration("-5d").unwrap_err();
		parse_duration("5d ago").unwrap_err();
		parse_duration("not a duration").unwrap_err();
		parse_duration("").unwrap_err();
	}
}
