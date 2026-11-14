use ruma::{OwnedEventId, events::relation::RelationType};
use serde::Deserialize;

use super::Event;

#[derive(Deserialize)]
struct ExtractRelatesTo {
	#[serde(rename = "m.relates_to")]
	relates_to: Relation,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Relation {
	pub event_id: OwnedEventId,
	pub rel_type: RelationType,
}

/// The relation of an event, if it has one
pub fn relation<E: Event>(event: &E) -> Option<Relation> {
	event
		.get_content::<ExtractRelatesTo>()
		.ok()
		.map(|content| content.relates_to)
		.filter(|relation| !relation.rel_type.as_str().is_empty())
}
