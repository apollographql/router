use std::collections::BTreeSet;
use std::sync::LazyLock;

use apollo_compiler::Node;
use apollo_compiler::ast::Value;
use apollo_compiler::collections::HashSet;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::Type;
use apollo_compiler::ty;
use itertools::Itertools;

use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::schema::FederationSchema;

#[derive(Clone, Copy, Debug)]
pub(crate) enum ArgumentCompositionStrategy {
    Max,
    #[allow(dead_code)]
    Min,
    // Sum,
    #[allow(dead_code)]
    Intersection,
    #[allow(dead_code)]
    Union,
    NullableAnd,
    NullableMax,
    NullableUnion,
    DnfConjunction,
}

pub(crate) static MAX_STRATEGY: LazyLock<MaxArgumentCompositionStrategy> =
    LazyLock::new(MaxArgumentCompositionStrategy::new);
pub(crate) static MIN_STRATEGY: LazyLock<MinArgumentCompositionStrategy> =
    LazyLock::new(MinArgumentCompositionStrategy::new);
// pub(crate) static SUM_STRATEGY: LazyLock<SumArgumentCompositionStrategy> =
//     LazyLock::new(SumArgumentCompositionStrategy::new);
pub(crate) static INTERSECTION_STRATEGY: LazyLock<IntersectionArgumentCompositionStrategy> =
    LazyLock::new(|| IntersectionArgumentCompositionStrategy {});
pub(crate) static UNION_STRATEGY: LazyLock<UnionArgumentCompositionStrategy> =
    LazyLock::new(|| UnionArgumentCompositionStrategy {});
pub(crate) static NULLABLE_AND_STRATEGY: LazyLock<NullableAndArgumentCompositionStrategy> =
    LazyLock::new(NullableAndArgumentCompositionStrategy::new);
pub(crate) static NULLABLE_MAX_STRATEGY: LazyLock<NullableMaxArgumentCompositionStrategy> =
    LazyLock::new(NullableMaxArgumentCompositionStrategy::new);
pub(crate) static NULLABLE_UNION_STRATEGY: LazyLock<NullableUnionArgumentCompositionStrategy> =
    LazyLock::new(|| NullableUnionArgumentCompositionStrategy {});
pub(crate) static DNF_CONJUNCTION_STRATEGY: LazyLock<DnfConjunctionArgumentCompositionStrategy> =
    LazyLock::new(|| DnfConjunctionArgumentCompositionStrategy {});

impl ArgumentCompositionStrategy {
    fn get_impl(&self) -> &dyn ArgumentComposition {
        match self {
            Self::Max => &*MAX_STRATEGY,
            Self::Min => &*MIN_STRATEGY,
            // Self::Sum => &*SUM_STRATEGY,
            Self::Intersection => &*INTERSECTION_STRATEGY,
            Self::Union => &*UNION_STRATEGY,
            Self::NullableAnd => &*NULLABLE_AND_STRATEGY,
            Self::NullableMax => &*NULLABLE_MAX_STRATEGY,
            Self::NullableUnion => &*NULLABLE_UNION_STRATEGY,
            Self::DnfConjunction => &*DNF_CONJUNCTION_STRATEGY,
        }
    }

    pub(crate) fn name(&self) -> &str {
        self.get_impl().name()
    }

    pub(crate) fn is_type_supported(
        &self,
        schema: &FederationSchema,
        ty: &Type,
    ) -> Result<(), String> {
        self.get_impl().is_type_supported(schema, ty)
    }

    /// Merges the argument values by the specified strategy.
    /// - `None` return value indicates that the merged value is undefined (meaning the argument
    ///   should be omitted).
    /// - PORT_NOTE: The JS implementation could handle `undefined` input values. However, in Rust,
    ///   undefined values should be omitted in `values`, instead.
    pub(crate) fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        self.get_impl().merge_values(values)
    }
}

//////////////////////////////////////////////////////////////////////////////
// Implementation of ArgumentCompositionStrategy's

/// Argument composition strategy for directives.
///
/// Determines how to compose the merged argument value from directive
/// applications across subgraph schemas.
pub(crate) trait ArgumentComposition {
    /// The name of the validator.
    fn name(&self) -> &str;
    /// Is the type `ty`  supported by this validator?
    fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String>;
    /// Merges the argument values.
    /// - Assumes that schemas are validated by `is_type_supported`.
    /// - Returns a `DirectiveCompositionError` if the merged value would be too large to build.
    /// - `None` return value indicates that the merged value is undefined (meaning the argument
    ///   should be omitted).
    /// - PORT_NOTE: The JS implementation could handle `undefined` input values. However, in Rust,
    ///   undefined values should be omitted in `values`, instead.
    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError>;
}

#[derive(Clone)]
pub(crate) struct FixedTypeSupportValidator {
    pub(crate) supported_types: Vec<Type>,
}

impl FixedTypeSupportValidator {
    fn is_type_supported(&self, _schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        if self.supported_types.contains(ty) {
            return Ok(());
        }

        let expected_types: Vec<String> = self
            .supported_types
            .iter()
            .map(|ty| ty.to_string())
            .collect();
        Err(format!("type(s) {}", expected_types.join(", ")))
    }
}

fn support_any_non_null_array(ty: &Type) -> Result<(), String> {
    if !ty.is_non_null() || !ty.is_list() {
        Err("non-nullable list types of any type".to_string())
    } else {
        Ok(())
    }
}

/// Support for nullable or non-nullable list types of any type.
fn support_any_array(ty: &Type) -> Result<(), String> {
    if ty.is_list() {
        Ok(())
    } else {
        Err("list types of any type".to_string())
    }
}

/// Support for doubly nested non-nullable list types of any non-nullable type `[[Foo!]!]!`.
/// PORT_NOTE: This differs slightly from JS behavior, which would allow the innermost type to be
/// nullable.
fn support_any_non_null_nested_array(ty: &Type) -> Result<(), String> {
    if matches!(ty, Type::NonNullList(_))
        && matches!(ty.item_type(), Type::NonNullList(_))
        && ty.item_type().item_type().is_non_null()
    {
        Ok(())
    } else {
        Err("non-nullable doubly nested list of any type".to_string())
    }
}

fn max_int_value<'a>(values: impl Iterator<Item = &'a Value>) -> Value {
    values
        .filter_map(|val| match val {
            // project the value to i32 (GraphQL `Int` scalar type is a signed 32-bit integer)
            Value::Int(i) => i.try_to_i32().ok().map(|i| (val, i)),
            _ => None, // Shouldn't happen
        })
        .max_by(|x, y| x.1.cmp(&y.1))
        .map(|(val, _)| val)
        .cloned()
        // PORT_NOTE: JS uses `Math.max` which returns `-Infinity` for empty values.
        //            Here, we use `i32::MIN`.
        .unwrap_or_else(|| Value::Int(i32::MIN.into()))
}

fn min_int_value<'a>(values: impl Iterator<Item = &'a Value>) -> Value {
    values
        .filter_map(|val| match val {
            // project the value to i32 (GraphQL `Int` scalar type is a signed 32-bit integer)
            Value::Int(i) => i.try_to_i32().ok().map(|i| (val, i)),
            _ => None, // Shouldn't happen
        })
        .min_by(|x, y| x.1.cmp(&y.1))
        .map(|(val, _)| val)
        .cloned()
        // PORT_NOTE: JS uses `Math.min` which returns `+Infinity` for empty values.
        //            Here, we use `i32::MAX` as default value.
        .unwrap_or_else(|| Value::Int(i32::MAX.into()))
}

fn union_list_values<'a>(values: impl Iterator<Item = &'a Value>) -> Value {
    // Each item in `values` must be a Value::List(...).
    // Using `IndexSet` to maintain order and uniqueness.
    // TODO: port `valueEquals` from JS to Rust
    let mut result = IndexSet::default();
    for val in values {
        result.extend(val.as_list().unwrap_or_default().iter().cloned());
    }
    Value::List(result.into_iter().collect())
}

/// Merge nullable values.
/// - Returns `None` if all values are `null` or values are empty.
/// - Otherwise, calls `merge_values` argument with all the non-null values and returns the result.
// NOTE: This function makes the assumption that for the directive argument
// being merged, it is not "nullable with non-null default" in the supergraph
// schema (this kind of type/default combo is confusing and should be avoided,
// if possible). This assumption allows this function to replace null with
// None, which makes for a cleaner supergraph schema.
fn merge_nullable_values(
    values: &[Value],
    merge_values: impl Fn(&[&Value]) -> Value,
) -> Option<Value> {
    // Filter out `null` values.
    let values = values.iter().filter(|v| !v.is_null()).collect::<Vec<_>>();
    if values.is_empty() {
        return None; // No values to merge, return None (instead of null)
    }
    merge_values(&values).into()
}

/// Performs conjunction of 2d arrays that represent conditions in Disjunctive Normal Form.
///
/// Each 2D array is interpreted as follows
///  * Inner array is interpreted as the conjunction (an AND) of the conditions in the array.
///  * Outer array is interpreted as the disjunction (an OR) of the inner arrays.
///
/// Algorithm
///  * filter out duplicate entries to limit the amount of necessary computations
///  * calculate cartesian product of the arrays to find all possible combinations
///    * simplify combinations by dropping duplicate conditions (i.e. p ^ p = p, p ^ q = q ^ p)
///  * eliminate entries that are subsumed by others (i.e. (p ^ q) subsumes (p ^ q ^ r))
///
/// PORT_NOTE: While JS has a poor representation for sets, that's not true in Rust, and accordingly
/// data structures here have been changed to account for that. As part of this change, this
/// function will now always deduplicate elements of a conjunction, whereas the JS code would only
/// sometimes deduplicate that.
///
/// Returns a `DirectiveCompositionError` if a value or a product would exceed
/// `MAX_DNF_ALTERNATIVES` or `MAX_DNF_NAMES`. Callers add the directive and position to its
/// message.
pub(crate) fn dnf_conjunction(values: &[Value]) -> Result<Value, FederationError> {
    // Copy the 2D arrays to sort them and remove duplicates. Note that we assume the arrays here
    // are lists-of-lists-of-values, as GraphQL validation should have already verified this.
    let filtered = values
        .iter()
        .flat_map(Value::as_list)
        .map(|disjunction| {
            // Normally for DNF, you'd consider [] to be always false and [[]] to be always true,
            // and code that uses any()/all() needs no special-casing to work with these
            // definitions. However, router special-cases [] to also mean true, and so if we're
            // about to do any evaluation on DNFs, we need to do these conversions beforehand.
            if disjunction.is_empty() {
                std::iter::once(Default::default()).collect()
            } else {
                disjunction
                    .iter()
                    .map(Node::as_ref)
                    .flat_map(Value::as_list)
                    .map(|conjunction| conjunction.iter().cloned().map(DnfMember::from).collect())
                    .collect()
            }
        })
        .collect::<IndexSet<BTreeSet<BTreeSet<DnfMember>>>>();
    for disjunction in &filtered {
        check_dnf_size(disjunction.len(), count_dnf_names(disjunction))?;
    }
    let mut filtered = filtered.into_iter();

    // Initialize with the first entry.
    let Some(first) = filtered
        .next()
        .map(|first| first.into_iter().collect::<IndexSet<BTreeSet<DnfMember>>>())
    else {
        // Should never be the case this is empty, but if it occurs, we effectively echo the input.
        return Ok(Value::List(vec![]));
    };

    // Perform cartesian product to find all possible entries
    let result = filtered.try_fold(first, |result_disjunction, current_disjunction| {
        conjoin_disjunctions(result_disjunction, &current_disjunction)
    })?;
    Ok(Value::List(
        result
            .into_iter()
            .map(|conjunction| {
                Node::new(Value::List(
                    conjunction.into_iter().map(Node::<Value>::from).collect(),
                ))
            })
            .collect(),
    ))
}

/// Each merged value multiplies the number of alternatives, and removing subsumed alternatives is
/// quadratic in that number. Without a limit, a few kilobytes of `@policy` or `@requiresScopes`
/// can keep composition busy for minutes. Each value is limited as well as each product, so
/// removing the subsumed alternatives of a value before combining it is cheap, and a value is
/// rejected whether or not there is anything to combine it with.
const MAX_DNF_ALTERNATIVES: usize = 1_000;
/// Bounds the total number of names across alternatives. Without it, many alternatives merged with
/// many single-name values grow by one name per alternative per value, so the supergraph grows
/// quadratically in the subgraph.
const MAX_DNF_NAMES: usize = 10_000;

/// Combines two disjunctions. An alternative that contains an alternative of the other side
/// subsumes all of its own combinations, so it is kept as is and only the remaining alternatives
/// are combined. This keeps overlapping requirements, such as the same roles listed in several
/// subgraphs, from counting against the limits. Subsumed alternatives within each side are removed
/// first for the same reason.
fn conjoin_disjunctions(
    left: IndexSet<BTreeSet<DnfMember>>,
    right: &BTreeSet<BTreeSet<DnfMember>>,
) -> Result<IndexSet<BTreeSet<DnfMember>>, FederationError> {
    let left = deduplicate_subsumed_values(left);
    let right = deduplicate_subsumed_values(right.iter().cloned().collect());
    let (right_kept, right_rest): (Vec<_>, Vec<_>) = right
        .iter()
        .partition(|r| left.iter().any(|l| l.is_subset(r)));
    let (left_kept, left_rest): (Vec<_>, Vec<_>) = left
        .into_iter()
        .partition(|l| right.iter().any(|r| r.is_subset(l)));
    let mut accumulated: IndexSet<BTreeSet<DnfMember>> = left_kept
        .into_iter()
        .chain(right_kept.into_iter().cloned())
        .collect();
    check_dnf_product_size(&accumulated, &left_rest, &right_rest)?;
    accumulated.extend(
        left_rest
            .iter()
            .cartesian_product(right_rest.iter())
            .map(|(l, r)| l.union(r).cloned().collect()),
    );
    Ok(deduplicate_subsumed_values(accumulated))
}

/// Checks the size of a combination before building it. The counts are upper bounds, since
/// repeated names and subsumed alternatives are only removed afterwards.
fn check_dnf_product_size(
    kept: &IndexSet<BTreeSet<DnfMember>>,
    left: &[BTreeSet<DnfMember>],
    right: &[&BTreeSet<DnfMember>],
) -> Result<(), FederationError> {
    let alternatives = left
        .len()
        .saturating_mul(right.len())
        .saturating_add(kept.len());
    let names = count_dnf_names(left)
        .saturating_mul(right.len())
        .saturating_add(count_dnf_names(right.iter().copied()).saturating_mul(left.len()))
        .saturating_add(count_dnf_names(kept));
    check_dnf_size(alternatives, names)
}

fn check_dnf_size(alternatives: usize, names: usize) -> Result<(), FederationError> {
    if alternatives > MAX_DNF_ALTERNATIVES {
        return Err(dnf_too_large(format!(
            "{alternatives} alternatives, more than the limit of {MAX_DNF_ALTERNATIVES}"
        )));
    }
    if names > MAX_DNF_NAMES {
        return Err(dnf_too_large(format!(
            "{names} scope or policy names, more than the limit of {MAX_DNF_NAMES}"
        )));
    }
    Ok(())
}

fn count_dnf_names<'a>(disjunction: impl IntoIterator<Item = &'a BTreeSet<DnfMember>>) -> usize {
    disjunction.into_iter().map(BTreeSet::len).sum()
}

fn dnf_too_large(size: String) -> FederationError {
    SingleFederationError::DirectiveCompositionError {
        message: format!("combining its requirements could give up to {size}"),
    }
    .into()
}

/// Deduplicate subsumed values from 2D arrays.
///
/// Given that
/// - outer array implies OR requirements
/// - inner array implies AND requirements
///
/// We can filter out any inner arrays that fully contain other inner arrays, i.e.
///   A OR B OR (A AND B) OR (A AND B AND C) => A OR B
fn deduplicate_subsumed_values(
    mut value: IndexSet<BTreeSet<DnfMember>>,
) -> IndexSet<BTreeSet<DnfMember>> {
    // We first sort by length as the longer ones might be dropped
    value.sort_by_key(BTreeSet::len);

    value
        .into_iter()
        .fold(Default::default(), |mut result, candidate| {
            // if `r` is a subset of a `candidate` then it means `candidate` is redundant
            if !result.iter().any(|r| r.is_subset(&candidate)) {
                result.insert(candidate);
            }
            result
        })
}

#[derive(Clone, Debug)]
struct DnfMember(Node<str>, Node<Value>);

impl PartialEq for DnfMember {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq(&other.0)
    }
}

impl Eq for DnfMember {}

impl std::hash::Hash for DnfMember {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialOrd for DnfMember {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DnfMember {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl From<Node<Value>> for DnfMember {
    fn from(node: Node<Value>) -> Self {
        Self(node.to_string().into(), node)
    }
}

impl From<DnfMember> for Node<Value> {
    fn from(node: DnfMember) -> Self {
        node.1
    }
}

// MAX
#[derive(Clone)]
pub(crate) struct MaxArgumentCompositionStrategy {
    validator: FixedTypeSupportValidator,
}

impl MaxArgumentCompositionStrategy {
    fn new() -> Self {
        Self {
            validator: FixedTypeSupportValidator {
                supported_types: vec![ty!(Int!)],
            },
        }
    }
}

impl ArgumentComposition for MaxArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "MAX"
    }

    fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        self.validator.is_type_supported(schema, ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(max_int_value(values.iter()).into())
    }
}

// MIN
#[derive(Clone)]
pub(crate) struct MinArgumentCompositionStrategy {
    validator: FixedTypeSupportValidator,
}

impl MinArgumentCompositionStrategy {
    fn new() -> Self {
        Self {
            validator: FixedTypeSupportValidator {
                supported_types: vec![ty!(Int!)],
            },
        }
    }
}

impl ArgumentComposition for MinArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "MIN"
    }

    fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        self.validator.is_type_supported(schema, ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(min_int_value(values.iter()).into())
    }
}

// NOTE: This doesn't work today because directive applications are de-duped
// before being merged, we'd need to modify merge logic if we need this kind
// of behavior.
// SUM
// #[derive(Clone)]
// pub(crate) struct SumArgumentCompositionStrategy {
//     validator: FixedTypeSupportValidator,
// }

// impl SumArgumentCompositionStrategy {
//     fn new() -> Self {
//         Self {
//             validator: FixedTypeSupportValidator {
//                 supported_types: vec![ty!(Int!)],
//             },
//         }
//     }
// }

// impl ArgumentComposition for SumArgumentCompositionStrategy {
//     fn name(&self) -> &str {
//         "SUM"
//     }

//     fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String> {
//         self.validator.is_type_supported(schema, ty)
//     }

//     fn merge_values(&self, values: &[Value]) -> Value {
//         values
//             .iter()
//             .map(|val| match val {
//                 // project the value to i32 (GraphQL `Int` scalar type is a signed 32-bit integer)
//                 Value::Int(i) => i.try_to_i32().unwrap_or(0),
//                 _ => 0, // Shouldn't happen
//             })
//             // Note: `.sum()` would panic if the sum overflows.
//             .fold(0_i32, |acc, i| acc.saturating_add(i))
//             .into()
//     }
// }

// INTERSECTION
#[derive(Clone)]
pub(crate) struct IntersectionArgumentCompositionStrategy {}

impl ArgumentComposition for IntersectionArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "INTERSECTION"
    }

    fn is_type_supported(&self, _schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        support_any_non_null_array(ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        // Each item in `values` must be a Value::List(...).
        let Some((first, rest)) = values.split_first() else {
            return Ok(Value::List(Vec::new()).into()); // Fallback for empty list
        };

        let mut result = first.as_list().unwrap_or_default().to_owned();
        for val in rest {
            // TODO: port `valueEquals` from JS to Rust
            let val_set: HashSet<&Value> = val
                .as_list()
                .unwrap_or_default()
                .iter()
                .map(|v| v.as_ref())
                .collect();
            result.retain(|result_item| val_set.contains(result_item.as_ref()));
        }
        Ok(Value::List(result).into())
    }
}

// UNION
#[derive(Clone)]
pub(crate) struct UnionArgumentCompositionStrategy {}

impl ArgumentComposition for UnionArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "UNION"
    }

    fn is_type_supported(&self, _schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        support_any_non_null_array(ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(union_list_values(values.iter()).into())
    }
}

// NULLABLE_AND
#[derive(Clone)]
pub(crate) struct NullableAndArgumentCompositionStrategy {
    type_validator: FixedTypeSupportValidator,
}

impl NullableAndArgumentCompositionStrategy {
    fn new() -> Self {
        Self {
            type_validator: FixedTypeSupportValidator {
                supported_types: vec![ty!(Boolean), ty!(Boolean!)],
            },
        }
    }
}

impl ArgumentComposition for NullableAndArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "NULLABLE_AND"
    }

    fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        self.type_validator.is_type_supported(schema, ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(merge_nullable_values(values, |values| {
            values
                .iter()
                .all(|v| {
                    if let Value::Boolean(b) = v {
                        *b
                    } else {
                        false // shouldn't happen
                    }
                })
                .into()
        }))
    }
}

// NULLABLE_MAX
#[derive(Clone)]
pub(crate) struct NullableMaxArgumentCompositionStrategy {
    type_validator: FixedTypeSupportValidator,
}

impl NullableMaxArgumentCompositionStrategy {
    fn new() -> Self {
        Self {
            type_validator: FixedTypeSupportValidator {
                supported_types: vec![ty!(Int), ty!(Int!)],
            },
        }
    }
}

impl ArgumentComposition for NullableMaxArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "NULLABLE_MAX"
    }

    fn is_type_supported(&self, schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        self.type_validator.is_type_supported(schema, ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(merge_nullable_values(values, |values| {
            max_int_value(values.iter().copied())
        }))
    }
}

// NULLABLE_UNION
#[derive(Clone)]
pub(crate) struct NullableUnionArgumentCompositionStrategy {}

impl ArgumentComposition for NullableUnionArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "NULLABLE_UNION"
    }

    fn is_type_supported(&self, _schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        support_any_array(ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(merge_nullable_values(values, |values| {
            union_list_values(values.iter().copied())
        }))
    }
}

// DNF_CONJUNCTION
#[derive(Clone)]
pub(crate) struct DnfConjunctionArgumentCompositionStrategy {}

impl ArgumentComposition for DnfConjunctionArgumentCompositionStrategy {
    fn name(&self) -> &str {
        "DNF_CONJUNCTION"
    }

    fn is_type_supported(&self, _schema: &FederationSchema, ty: &Type) -> Result<(), String> {
        support_any_non_null_nested_array(ty)
    }

    fn merge_values(&self, values: &[Value]) -> Result<Option<Value>, FederationError> {
        Ok(Some(dnf_conjunction(values)?))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use apollo_compiler::Node;
    use apollo_compiler::ast::Type;
    use apollo_compiler::ast::Value;
    use apollo_compiler::collections::IndexSet;

    use crate::schema::argument_composition_strategies::ArgumentComposition;
    use crate::schema::argument_composition_strategies::DnfConjunctionArgumentCompositionStrategy;
    use crate::schema::argument_composition_strategies::DnfMember;
    use crate::schema::argument_composition_strategies::deduplicate_subsumed_values;
    use crate::schema::argument_composition_strategies::dnf_conjunction;
    use crate::schema::argument_composition_strategies::support_any_non_null_nested_array;

    #[test]
    fn verify_support_any_non_null_nested_array() {
        for unsupported_type in [
            "String",
            "String!",
            "[String]",
            "[String!]",
            "[String]!",
            "[String!]!",
            "[[String]]",
            "[[String!]]",
            "[[String]!]",
            "[[String!]!]",
            "[[String]]!",
            "[[String!]]!",
            "[[String]!]!", // this one is incorrectly allowed by JS
        ] {
            let _type = Type::parse(unsupported_type, "schema.graphql").expect("valid type");
            assert!(support_any_non_null_nested_array(&_type).is_err());
        }

        for supported_type in ["[[String!]!]!", "[[Foo!]!]!"] {
            let _type = Type::parse(supported_type, "schema.graphql").expect("valid type");
            assert!(support_any_non_null_nested_array(&_type).is_ok());
        }
    }

    #[test]
    fn verify_deduplicate_subsumed_values() {
        let value = parse_for_deduplicate_subsumed_values(vec![
            vec!["A", "B", "C"],
            vec!["A", "B"],
            vec!["A"],
        ]);
        let result = deduplicate_subsumed_values(value);
        assert_eq!(
            parse_for_deduplicate_subsumed_values(vec![vec!["A"]]),
            result
        );

        let value = parse_for_deduplicate_subsumed_values(vec![
            vec!["A", "B"],
            vec!["A", "B", "C"],
            vec!["A", "B", "C", "D"],
            vec!["A", "B", "D"],
            vec!["A", "B"],
            vec!["A", "D"],
            vec!["A", "B"],
        ]);
        let result = deduplicate_subsumed_values(value);
        assert_eq!(
            parse_for_deduplicate_subsumed_values(vec![vec!["A", "B"], vec!["A", "D"]]),
            result
        );
    }

    #[test]
    fn dnf_conjunction_of_empty_values() {
        let strategy = DnfConjunctionArgumentCompositionStrategy {};
        let value = strategy
            .merge_values(&[])
            .expect("successfully computed DNF conjunction value")
            .expect("DNF conjunction has a value");
        assert_eq!(parse_into_ast_value_list(vec![]), value);
    }

    #[test]
    fn dnf_conjunction_of_multiple_lists() {
        let strategy = DnfConjunctionArgumentCompositionStrategy {};
        let values = parse_into_ast_vec_value_list(vec![
            vec![vec!["C", "B", "D"], vec!["B", "A"]],
            vec![vec!["A", "D"]],
            vec![vec!["A"]],
            vec![vec!["A"], vec!["B"]],
            vec![vec!["C", "B"]],
            vec![vec!["A", "D"]],
            vec![vec!["A", "A"]],
        ]);
        let result = strategy
            .merge_values(&values)
            .expect("computed DNF conjunction value")
            .expect("DNF conjunction has a value");
        assert_eq!(
            parse_into_ast_value_list(vec![vec!["A", "B", "C", "D"]]),
            result
        );
    }

    #[test]
    fn dnf_conjunction_name_limit() {
        // Two values of one alternative each, so only the name count can exceed its limit.
        let single_alternative = |prefix: &str, count: usize| {
            Value::List(vec![Node::new(Value::List(
                (0..count)
                    .map(|i| Node::new(Value::String(format!("{prefix}{i}"))))
                    .collect(),
            ))])
        };

        dnf_conjunction(&[
            single_alternative("a", 5_000),
            single_alternative("b", 5_000),
        ])
        .expect("10000 names are within the limit");

        let error = dnf_conjunction(&[
            single_alternative("a", 5_000),
            single_alternative("b", 5_001),
        ])
        .expect_err("10001 names are over the limit");
        assert_eq!(
            error.to_string(),
            "combining its requirements could give up to 10001 scope or policy names, more than the limit of 10000"
        );

        let error = dnf_conjunction(&[single_alternative("a", 10_001)])
            .expect_err("a single value with 10001 names is over the limit");
        assert_eq!(
            error.to_string(),
            "combining its requirements could give up to 10001 scope or policy names, more than the limit of 10000"
        );
    }

    /// A single value is limited too, so the cost of removing its subsumed alternatives is bounded
    /// before it's combined with anything.
    #[test]
    fn dnf_conjunction_alternative_limit_on_single_value() {
        let alternatives = |count: usize| {
            Value::List(
                (0..count)
                    .map(|i| {
                        Node::new(Value::List(vec![Node::new(Value::String(format!("s{i}")))]))
                    })
                    .collect(),
            )
        };

        dnf_conjunction(&[alternatives(1_000)]).expect("1000 alternatives are within the limit");

        let error = dnf_conjunction(&[alternatives(1_001)])
            .expect_err("1001 alternatives are over the limit");
        assert_eq!(
            error.to_string(),
            "combining its requirements could give up to 1001 alternatives, more than the limit of 1000"
        );
    }

    /// `[["a"], ["a", "b0"], ..., ["a", "b998"]]` is just `[["a"]]`, so its subsumed alternatives
    /// must not count against the limit when it's combined with another value.
    #[test]
    fn dnf_conjunction_ignores_subsumed_alternatives_of_each_value() {
        let mut redundant = vec![vec!["a".to_string()]];
        redundant.extend((0..999).map(|i| vec!["a".to_string(), format!("b{i}")]));
        let redundant: Vec<Vec<&str>> = redundant
            .iter()
            .map(|alt| alt.iter().map(String::as_str).collect())
            .collect();
        let values = parse_into_ast_vec_value_list(vec![redundant, vec![vec!["b0"], vec!["c"]]]);

        let result = dnf_conjunction(&values).expect("subsumed alternatives are removed first");
        assert_eq!(
            parse_into_ast_value_list(vec![vec!["a", "b0"], vec!["a", "c"]]),
            result
        );
    }

    /// Keeping alternatives that already contain an alternative of the other side is only a
    /// shortcut. It must give what the full product gives once subsumed alternatives are removed.
    #[test]
    fn dnf_conjunction_matches_full_product() {
        type Dnf = BTreeSet<BTreeSet<String>>;
        let to_dnf = |value: &[Vec<&str>]| -> Dnf {
            value
                .iter()
                .map(|alt| alt.iter().map(|name| name.to_string()).collect())
                .collect()
        };
        let full_product = |values: &[Vec<Vec<&str>>]| -> Dnf {
            let mut values = values.iter().map(|value| to_dnf(value));
            let first = values.next().expect("at least one value");
            values.fold(first, |left, right| {
                let product: Dnf = left
                    .iter()
                    .flat_map(|l| right.iter().map(move |r| l.union(r).cloned().collect()))
                    .collect();
                product
                    .iter()
                    .filter(|alt| !product.iter().any(|o| o != *alt && o.is_subset(alt)))
                    .cloned()
                    .collect()
            })
        };
        let from_value = |value: Value| -> Dnf {
            value
                .as_list()
                .expect("list of alternatives")
                .iter()
                .map(|alt| {
                    alt.as_list()
                        .expect("list of names")
                        .iter()
                        .map(|name| name.as_str().expect("string name").to_string())
                        .collect()
                })
                .collect()
        };
        let cases: Vec<Vec<Vec<Vec<&str>>>> = vec![
            vec![vec![vec!["a"], vec!["b"]], vec![vec!["a"], vec!["c"]]],
            vec![
                vec![vec!["a"], vec!["b", "c"]],
                vec![vec!["a", "b"], vec!["c"]],
            ],
            vec![vec![vec!["a", "b"]], vec![vec!["a"], vec!["b"], vec!["c"]]],
            vec![vec![vec![]], vec![vec!["a"], vec!["b"]]],
            vec![vec![vec!["a"], vec!["b"]], vec![vec!["c"], vec!["d"]]],
            vec![
                vec![vec!["a"], vec!["b"], vec!["c", "d"]],
                vec![vec!["b", "c"], vec!["d"]],
                vec![vec!["a", "d"], vec!["c"]],
            ],
        ];
        for case in cases {
            let values = parse_into_ast_vec_value_list(case.clone());
            let result = dnf_conjunction(&values).expect("within the limits");
            assert_eq!(from_value(result), full_product(&case), "for {case:?}");
        }
    }

    fn parse_into_ast_vec_value_list(values: Vec<Vec<Vec<&str>>>) -> Vec<Value> {
        let mut result = vec![];
        // each outer_array is a specific directive application value of [[Policy!]!]! and/or [[Scope!]!]!
        for outer_array in values {
            result.push(parse_into_ast_value_list(outer_array));
        }
        result
    }

    fn parse_into_ast_value_list(value: Vec<Vec<&str>>) -> Value {
        // outer array is interpreted as the disjunction (an OR) of the inner arrays.
        let mut disjunctions = vec![];
        for inner_array in value {
            // inner array is interpreted as the conjunction (an AND) of the conditions in the array.
            let mut conjunctions = vec![];
            for value in inner_array {
                conjunctions.push(Node::new(Value::String(value.to_string())));
            }
            disjunctions.push(Node::new(Value::List(conjunctions)));
        }
        Value::List(disjunctions)
    }

    fn parse_for_deduplicate_subsumed_values(
        value: Vec<Vec<&str>>,
    ) -> IndexSet<BTreeSet<DnfMember>> {
        parse_into_ast_value_list(value)
            .as_list()
            .expect("Test unexpectedly provided a non-list value")
            .iter()
            .map(Node::as_ref)
            .flat_map(Value::as_list)
            .map(|conjunction| conjunction.iter().cloned().map(DnfMember::from).collect())
            .collect()
    }
}
