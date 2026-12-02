//! `@override` settled under the labels a plan was planned with.
//!
//! Port of `Supergraph.settleOverrides`. A field a subgraph has overridden under the labels
//! (`overriddenUnder`) is read as `@external` there, with no `@provides`: another subgraph's
//! `@override` that is enabled takes the field from it, or its own that takes effect is disabled.
//!
//! Extraction already settles an `@override` without a label, marking the field it takes
//! `@external` with reason `[overridden]` in the source, or dropping it, so the source no longer
//! resolves it and the `@override` takes effect nowhere here. One with a label it leaves to the
//! planner: the field stays plain in the source and keeps `@override(from:, label:)` where it is
//! taken, and the planner gives the two field edges the label's two values
//! (`handle_progressive_overrides`). Those are the ones settled here.

use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;

use super::ComparisonError;
use super::subgraph::Subgraph;
use crate::schema::ValidFederationSchema;

/// The fields each subgraph has overridden, by subgraph name, as `(type, field)`.
pub(super) type OverriddenFields = IndexMap<Arc<str>, IndexSet<(Name, Name)>>;

/// The fields each subgraph has overridden under `labels`, the labels turned on, by an `@override`
/// with a label. A label not in `labels` is off, `percent(…)` labels included. An `@override`
/// without a label is left out: extraction has already settled it.
pub(super) fn overridden_fields_under_labels(
    subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    labels: &IndexSet<String>,
) -> Result<OverriddenFields, ComparisonError> {
    let mut overridden = OverriddenFields::default();
    for (overrider, schema) in subgraphs_by_name {
        for directive in Subgraph::new(schema)?.overrides()? {
            let Some(label) = &directive.label else {
                continue;
            };
            // `overrideTakesEffect`: the field is taken from another subgraph that resolves it.
            if directive.from == **overrider {
                continue;
            }
            let Some((source_name, source_schema)) =
                subgraphs_by_name.get_key_value(directive.from.as_str())
            else {
                continue;
            };
            let source = Subgraph::new(source_schema)?;
            if !source.declares_object_field(&directive.type_name, &directive.field_name)
                || source.is_external(&directive.type_name, &directive.field_name)
            {
                continue;
            }
            let loser = if labels.contains(label) {
                source_name
            } else {
                overrider
            };
            overridden
                .entry(loser.clone())
                .or_default()
                .insert((directive.type_name, directive.field_name));
        }
    }
    Ok(overridden)
}
