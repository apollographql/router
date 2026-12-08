//! # GraphQL subgraph query optimization.
//!
//! This module contains the logic to optimize (or "compress") a subgraph query by using fragments
//! (either reusing existing ones in the original query or generating new ones).
//!
//! ## Add __typename field for abstract types in named fragment definitions
//!
//! ## Selection/SelectionSet intersection/minus operations
//! These set-theoretic operation methods are used to compute the optimized selection set.
//!
//! ## Collect applicable fragments at given type.
//! This is only the first filtering step. Further validation is needed to check if they can merge
//! with other fields and fragment selections.
//!
//! ## Field validation
//! `FieldsConflictMultiBranchValidator` (and `FieldsConflictValidator`) are used to check if
//! modified subgraph GraphQL queries are still valid, since adding fragments can introduce
//! conflicts.
//!
//! ## Matching fragments with selection set
//! `try_apply_fragments` tries to match all applicable fragments one by one.
//! They are expanded into selection sets in order to match against given selection set.
//! Set-intersection/-minus/-containment operations are used to narrow down to fewer number of
//! fragments that can be used to optimize the selection set. If there is a single fragment that
//! covers the full selection set, then that fragment is used. Otherwise, we attempted to reduce
//! the number of fragments applied (but optimality is not guaranteed yet).
//!
//! ## Retain certain fragments in selection sets while expanding the rest
//! Unlike the `expand_all_fragments` method, this methods retains the listed fragments.
//!
//! ## Optimize (or reduce) the named fragments in the query
//! Optimization of named fragment definitions in query documents based on the usage of
//! fragments in (optimized) operations.
//!
//! ## `reuse_fragments` methods (putting everything together)
//! Recursive optimization of selection and selection sets.

use std::hash::Hash;
use std::hash::Hasher;
use std::ops::Deref;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::executable;
use apollo_compiler::executable::Fragment;
use apollo_compiler::executable::FragmentMap;
use apollo_compiler::validation::Valid;
use hashbrown::HashTable;

use super::FieldSelection;
use super::HasSelectionKey;
use super::InlineFragmentSelection;
use super::Operation;
use super::Selection;
use super::SelectionMapperReturn;
use super::SelectionOrSet;
use super::SelectionSet;
use crate::compat::coerce_executable_values;
use crate::error::FederationError;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::INTROSPECTION_TYPENAME_FIELD_NAME;
//=============================================================================
// Selection/SelectionSet minus operation

impl Selection {
    // PORT_NOTE: The definition of `minus` and `intersection` functions when either `self` or
    // `other` has no sub-selection seems unintuitive. Why `apple.minus(orange) = None` and
    // `apple.intersection(orange) = apple`?

    /// Computes the set-subtraction (self - other) and returns the result (the difference between
    /// self and other).
    /// If there are respective sub-selections, then we compute their diffs and add them (if not
    /// empty). Otherwise, we have no diff.
    fn minus(&self, other: &Selection) -> Result<Option<Selection>, FederationError> {
        if let (Some(self_sub_selection), Some(other_sub_selection)) =
            (self.selection_set(), other.selection_set())
        {
            let diff = self_sub_selection.minus(other_sub_selection)?;
            if !diff.is_empty() {
                return self
                    .with_updated_selections(self_sub_selection.type_position.clone(), diff)
                    .map(Some);
            }
        }
        Ok(None)
    }
}

impl SelectionSet {
    /// Performs set-subtraction (self - other) and returns the result (the difference between self
    /// and other).
    pub(crate) fn minus(&self, other: &SelectionSet) -> Result<SelectionSet, FederationError> {
        let iter = self
            .selections
            .values()
            .map(|v| {
                if let Some(other_v) = other.selections.get(v.key()) {
                    v.minus(other_v)
                } else {
                    Ok(Some(v.clone()))
                }
            })
            .collect::<Result<Vec<_>, _>>()? // early break in case of Err
            .into_iter()
            .flatten();
        Ok(SelectionSet::from_raw_selections(
            self.schema.clone(),
            self.type_position.clone(),
            iter,
        ))
    }
}

impl From<SelectionOrSet> for SelectionMapperReturn {
    fn from(value: SelectionOrSet) -> Self {
        match value {
            SelectionOrSet::Selection(selection) => selection.into(),
            SelectionOrSet::SelectionSet(selections) => {
                // The items in a selection set needs to be cloned here, since it's sub-selections
                // are contained in an `Arc`.
                Vec::from_iter(selections.selections.values().cloned()).into()
            }
        }
    }
}

impl Operation {
    /// Optimize the parsed size of the operation by generating fragments from selection sets that
    /// occur multiple times in the operation.
    pub(crate) fn generate_fragments(
        self,
    ) -> Result<Valid<executable::ExecutableDocument>, FederationError> {
        self.generate_fragments_inner(true)
    }

    /// Like `generate_fragments` but skips document validation, which is
    /// redundant for structurally-constructed operations. Debug builds still
    /// validate to catch construction bugs early.
    pub(crate) fn generate_fragments_unchecked(
        self,
    ) -> Result<Valid<executable::ExecutableDocument>, FederationError> {
        self.generate_fragments_inner(false)
    }

    fn generate_fragments_inner(
        self,
        validate: bool,
    ) -> Result<Valid<executable::ExecutableDocument>, FederationError> {
        let (minified_selection, fragments) = {
            let mut generator = FragmentGenerator::new(&self.selection_set);
            let minified_selection = generator.minify(&self.selection_set)?;
            let fragments = generator.into_inner();
            (minified_selection, fragments)
        };

        let operation_type: executable::OperationType = self.root_kind.into();
        let operation = executable::Operation {
            operation_type,
            name: self.name,
            variables: Arc::unwrap_or_clone(self.variables),
            directives: self.directives.iter().cloned().collect(),
            selection_set: minified_selection,
            description: self.description,
        };
        let mut document = executable::ExecutableDocument::new();
        document.operations.insert(operation);
        document.fragments = fragments;
        coerce_executable_values(self.schema.schema(), &mut document);
        if validate {
            Ok(document.validate(self.schema.schema())?)
        } else {
            super::assume_generated_document_valid(
                document,
                self.schema.schema(),
                super::VALIDATE_GENERATED_DOCUMENTS,
                "generate_fragments_unchecked",
            )
        }
    }
}

struct SelectionCountEntry<'a> {
    hash: u64,
    type_position: &'a CompositeTypeDefinitionPosition,
    selection_set: &'a SelectionSet,
    first_ptr: usize,
    count: usize,
    duplicate_id: Option<usize>,
}

#[derive(Default)]
struct FragmentGenerator<'a> {
    selection_counts: HashTable<SelectionCountEntry<'a>>,
    duplicate_ptrs: hashbrown::HashMap<usize, usize>,
    fragment_for_dup: Vec<Option<usize>>,
    minimized_fragments: Vec<Fragment>,
}

fn is_plain_typename_field(field_selection: &FieldSelection) -> bool {
    field_selection.selection_set.is_none()
        && field_selection.field.name() == &*INTROSPECTION_TYPENAME_FIELD_NAME
        && field_selection.field.directives.is_empty()
        && field_selection.field.alias.is_none()
}

/// Returns a consistent GraphQL name for the given index.
fn fragment_name(mut index: usize) -> Name {
    /// https://spec.graphql.org/draft/#NameContinue
    const NAME_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_";
    /// https://spec.graphql.org/draft/#NameStart
    const NAME_START_CHARS: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_";

    if index < NAME_START_CHARS.len() {
        Name::new_static_unchecked(&NAME_START_CHARS[index..index + 1])
    } else {
        let mut s = String::new();

        let i = index % NAME_START_CHARS.len();
        s.push(NAME_START_CHARS.as_bytes()[i].into());
        index /= NAME_START_CHARS.len();

        while index > 0 {
            let i = index % NAME_CHARS.len();
            s.push(NAME_CHARS.as_bytes()[i].into());
            index /= NAME_CHARS.len();
        }

        Name::new_unchecked(&s)
    }
}

impl<'a> FragmentGenerator<'a> {
    fn next_name(&self) -> Name {
        fragment_name(self.minimized_fragments.len())
    }

    fn new(selection_set: &'a SelectionSet) -> Self {
        let mut generator = FragmentGenerator::default();
        generator.collect_root_usages(selection_set);
        generator
    }

    fn record_selection_usage(&mut self, selection_set: &'a SelectionSet, sub_hash: u64) {
        let mut h = ahash::AHasher::default();
        selection_set.type_position.hash(&mut h);
        sub_hash.hash(&mut h);
        let hash = h.finish();
        let ptr = std::ptr::from_ref(selection_set) as usize;

        if let Some(entry) = self.selection_counts.find_mut(hash, |e| {
            e.hash == hash
                && e.type_position == &selection_set.type_position
                && (Arc::ptr_eq(&e.selection_set.selections, &selection_set.selections)
                    || e.selection_set == selection_set)
        }) {
            entry.count += 1;
            let dup_id = match entry.duplicate_id {
                Some(id) => id,
                None => {
                    let id = self.fragment_for_dup.len();
                    self.fragment_for_dup.push(None);
                    entry.duplicate_id = Some(id);
                    self.duplicate_ptrs.insert(entry.first_ptr, id);
                    id
                }
            };
            self.duplicate_ptrs.insert(ptr, dup_id);
        } else {
            self.selection_counts.insert_unique(
                hash,
                SelectionCountEntry {
                    hash,
                    type_position: &selection_set.type_position,
                    selection_set,
                    first_ptr: ptr,
                    count: 1,
                    duplicate_id: None,
                },
                |e| e.hash,
            );
        }
    }

    /// Recursively iterate over all selections to capture counts of how many times given selection
    /// occurs within the operation.
    fn collect_root_usages(&mut self, selection_set: &'a SelectionSet) {
        for selection in selection_set.selections.values() {
            match selection {
                Selection::Field(field) => {
                    if let Some(field_selection_set) = &field.selection_set {
                        let sub_hash = self.collect_nested_usages(field_selection_set);
                        self.record_selection_usage(field_selection_set, sub_hash);
                    }
                }
                Selection::InlineFragment(frag) => {
                    let sub_hash = self.collect_nested_usages(&frag.selection_set);
                    self.record_selection_usage(&frag.selection_set, sub_hash);
                }
            }
        }
    }

    fn collect_nested_usages(&mut self, selection_set: &'a SelectionSet) -> u64 {
        let mut sum: u64 = 0;
        let mut xor: u64 = 0;
        for selection in selection_set.selections.values() {
            let mut hasher = ahash::AHasher::default();
            match selection {
                Selection::Field(field) => {
                    0u8.hash(&mut hasher);
                    field.field.hash(&mut hasher);
                    if let Some(field_selection_set) = &field.selection_set {
                        let sub_hash = self.collect_nested_usages(field_selection_set);
                        self.record_selection_usage(field_selection_set, sub_hash);
                        1u8.hash(&mut hasher);
                        sub_hash.hash(&mut hasher);
                    } else {
                        0u8.hash(&mut hasher);
                    }
                }
                Selection::InlineFragment(frag) => {
                    1u8.hash(&mut hasher);
                    frag.inline_fragment.hash(&mut hasher);
                    let sub_hash = self.collect_nested_usages(&frag.selection_set);
                    self.record_selection_usage(&frag.selection_set, sub_hash);
                    sub_hash.hash(&mut hasher);
                }
            }
            let h = hasher.finish();
            sum = sum.wrapping_add(h);
            xor ^= h;
        }
        let mut set_hasher = ahash::AHasher::default();
        selection_set.selections.len().hash(&mut set_hasher);
        sum.hash(&mut set_hasher);
        xor.hash(&mut set_hasher);
        set_hasher.finish()
    }

    fn lookup_duplicate_id(&self, selection_set: &'a SelectionSet) -> Option<usize> {
        if self.duplicate_ptrs.is_empty() {
            return None;
        }
        let ptr = std::ptr::from_ref(selection_set) as usize;
        self.duplicate_ptrs.get(&ptr).copied()
    }

    /// Recursively iterates over all selections to check if their selection sets are used multiple
    /// times within the operation. Every selection set that is used more than once will be extracted
    /// as a named fragment.
    fn minify(
        &mut self,
        selection_set: &'a SelectionSet,
    ) -> Result<executable::SelectionSet, FederationError> {
        let mut new_selection_set =
            executable::SelectionSet::new(selection_set.type_position.type_name().clone());
        let selections = selection_set.selections.values().as_slice();
        let mut new_selections = Vec::with_capacity(selections.len());

        let iter_selections = if selections.len() > 1
            && let Selection::Field(last_field) = &selections[selections.len() - 1]
            && is_plain_typename_field(last_field)
        {
            new_selections.push(self.minify_field_selection(last_field)?);
            &selections[..selections.len() - 1]
        } else {
            selections
        };

        for selection in iter_selections {
            match selection {
                Selection::Field(field) => {
                    let minified_field_selection = self.minify_field_selection(field)?;
                    if let executable::Selection::Field(field) = &minified_field_selection
                        && field.name == *INTROSPECTION_TYPENAME_FIELD_NAME
                        && field.directives.is_empty()
                        && field.alias.is_none()
                    {
                        // Move the plain __typename to the start of the selection set.
                        // This looks nicer, and matches existing tests.
                        // Note: The plain-ness is also defined in `Field::is_plain_typename_field`.
                        // PORT_NOTE: JS does this in `selectionsInPrintOrder`
                        new_selections.insert(0, minified_field_selection);
                        continue;
                    }
                    new_selections.push(minified_field_selection);
                }
                Selection::InlineFragment(inline_fragment) => {
                    let minified_selection =
                        self.minify_inline_fragment_selection(&new_selection_set, inline_fragment)?;
                    new_selections.push(minified_selection);
                }
            }
        }
        new_selection_set.selections = new_selections;
        Ok(new_selection_set)
    }

    fn minify_field_selection(
        &mut self,
        field_selection: &'a Arc<FieldSelection>,
    ) -> Result<executable::Selection, FederationError> {
        let field = &field_selection.field;
        let definition = field.field_position.get(field.schema.schema())?.clone();
        let mut minified_field = executable::Field::new(field.name().to_owned(), definition)
            .with_opt_alias(field.alias.to_owned())
            .with_arguments(field.arguments.deref().to_owned())
            .with_directives(field.directives.iter().cloned());

        if let Some(field_selection_set) = &field_selection.selection_set {
            if let Some(dup_id) = self.lookup_duplicate_id(field_selection_set) {
                // extract named fragment OR use one that already exists
                let fragment_name =
                    self.get_or_create_fragment_name(dup_id, field_selection_set)?;
                // create new field selection set with just a fragment spread
                let fragment_spread = executable::FragmentSpread::new(fragment_name);
                let mut selection_set = executable::SelectionSet::new(
                    field_selection_set.type_position.type_name().clone(),
                );
                selection_set.selections.push(
                    executable::Selection::FragmentSpread(Node::new(fragment_spread)),
                );
                minified_field.selection_set = Some(selection_set);
            } else {
                // minify current sub selection as it cannot be updated with a fragment reference
                let minified_selection_set = self.minify(field_selection_set)?;
                minified_field.selection_set = Some(minified_selection_set);
            }
        }
        Ok(executable::Selection::from(minified_field))
    }

    fn minify_inline_fragment_selection(
        &mut self,
        parent_selection_set: &executable::SelectionSet,
        inline_fragment: &'a Arc<InlineFragmentSelection>,
    ) -> Result<executable::Selection, FederationError> {
        let minified_selection = if let Some(dup_id) =
            self.lookup_duplicate_id(&inline_fragment.selection_set)
        {
            // extract named fragment OR use one that already exists
            let fragment_name =
                self.get_or_create_fragment_name(dup_id, &inline_fragment.selection_set)?;

            let directives = &inline_fragment.inline_fragment.directives;
            let skip_include_only = directives
                .iter()
                .all(|d| matches!(d.name.as_str(), "skip" | "include"));

            if skip_include_only {
                // convert inline fragment selection to a fragment spread
                let spread = executable::FragmentSpread::new(fragment_name)
                    .with_directives(directives.iter().cloned());
                executable::Selection::from(spread)
            } else {
                // cannot lift out inline selection directly as it has directives
                // extract named fragment from inline fragment selections
                let fragment_spread = executable::FragmentSpread::new(fragment_name);
                let type_condition = inline_fragment
                    .inline_fragment
                    .type_condition_position
                    .clone()
                    .map(|type_condition| type_condition.type_name().clone());
                let minified_inline_fragment = parent_selection_set
                    .new_inline_fragment(type_condition)
                    .with_selection(fragment_spread)
                    .with_directives(directives.iter().cloned());
                executable::Selection::from(minified_inline_fragment)
            }
        } else {
            // inline fragment is only used once so we should keep it
            // still need to minify its sub selections
            let new_inline_selection_set = self.minify(&inline_fragment.selection_set)?;
            let type_condition = inline_fragment
                .inline_fragment
                .type_condition_position
                .clone()
                .map(|type_condition| type_condition.type_name().clone());
            let mut minified_inline_fragment = parent_selection_set
                .new_inline_fragment(type_condition)
                .with_directives(inline_fragment.inline_fragment.directives.iter().cloned());
            minified_inline_fragment.selection_set.selections = new_inline_selection_set.selections;
            executable::Selection::from(minified_inline_fragment)
        };
        Ok(minified_selection)
    }

    fn get_or_create_fragment_name(
        &mut self,
        dup_id: usize,
        selection_set: &'a SelectionSet,
    ) -> Result<Name, FederationError> {
        if let Some(frag_idx) = self.fragment_for_dup[dup_id] {
            return Ok(self.minimized_fragments[frag_idx].name.clone());
        }
        // minify current selection set and extract named fragment
        let minified_selection_set = self.minify(selection_set)?;
        let name = self.next_name();
        let new_fragment = Fragment {
            name: name.clone(),
            selection_set: minified_selection_set,
            directives: Default::default(),
            description: None,
        };

        let frag_idx = self.minimized_fragments.len();
        self.minimized_fragments.push(new_fragment);
        self.fragment_for_dup[dup_id] = Some(frag_idx);
        Ok(name)
    }

    /// Consumes the generator and returns the fragments it generated.
    fn into_inner(self) -> FragmentMap {
        let mut fragments = FragmentMap::default();
        for fragment in self.minimized_fragments {
            fragments.insert(fragment.name.clone(), Node::new(fragment));
        }
        fragments
    }
}

//=============================================================================
// Tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operation::tests::*;

    #[test]
    fn generated_fragment_names() {
        assert_eq!(fragment_name(0), "a");
        assert_eq!(fragment_name(100), "Vb");
        assert_eq!(fragment_name(usize::MAX), "oS5Uz8g3Iqw");
    }

    ///
    /// empty branches removal
    ///
    mod test_empty_branch_removal {
        use apollo_compiler::name;

        use super::*;
        use crate::operation::SelectionKey;

        const TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL: &str = r#"
            type Query {
                t: T
                u: Int
            }

            type T {
                a: Int
                b: Int
                c: C
            }

            type C {
                x: String
                y: String
            }
        "#;

        fn operation_without_empty_branches(operation: &Operation) -> Option<String> {
            operation
                .selection_set
                .without_empty_branches()
                .map(|s| s.to_string())
        }

        fn without_empty_branches(query: &str) -> Option<String> {
            let operation =
                parse_operation(&parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL), query);
            operation_without_empty_branches(&operation)
        }

        // To test `without_empty_branches` method, we need to test operations with empty selection
        // sets. However, such operations can't be constructed from strings, since the parser will
        // reject them. Thus, we first create a valid query with non-empty selection sets and then
        // clear some of them.
        // PORT_NOTE: The JS tests use `astSSet` function to construct queries with
        // empty selection sets using graphql-js's SelectionSetNode API. In Rust version,
        // instead of re-creating such API, we will selectively clear selection sets.

        fn clear_selection_set_at_path(
            ss: &mut SelectionSet,
            path: &[Name],
        ) -> Result<(), FederationError> {
            match path.split_first() {
                None => {
                    // Base case
                    ss.selections = Default::default();
                    Ok(())
                }

                Some((first, rest)) => {
                    let result = Arc::make_mut(&mut ss.selections).get_mut(SelectionKey::Field {
                        response_name: first,
                        directives: &Default::default(),
                    });
                    let Some(mut value) = result else {
                        return Err(FederationError::internal("No matching field found"));
                    };
                    match value.get_selection_set_mut() {
                        None => Err(FederationError::internal(
                            "Sub-selection expected, but not found.",
                        )),
                        Some(sub_selection_set) => {
                            // Recursive case
                            clear_selection_set_at_path(sub_selection_set, rest)?;
                            Ok(())
                        }
                    }
                }
            }
        }

        #[test]
        fn operation_not_modified_if_no_empty_branches() {
            let test_vec = vec!["{ t { a } }", "{ t { a b } }", "{ t { a c { x y } } }"];
            for query in test_vec {
                assert_eq!(without_empty_branches(query).unwrap(), query);
            }
        }

        #[test]
        fn removes_simple_empty_branches() {
            {
                // query to test: "{ t { a c { } } }"
                let expected = "{ t { a } }";

                // Since the parser won't accept empty selection set, we first create
                // a valid query and then clear the selection set.
                let valid_query = r#"{ t { a c { x } } }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(
                    &mut operation.selection_set,
                    &[name!("t"), name!("c")],
                )
                .unwrap();
                // Note: Unfortunately, this assertion won't work since SelectionSet.to_string() can't
                // display empty selection set.
                // assert_eq!(operation.selection_set.to_string(), "{ t { a c { } } }");
                assert_eq!(
                    operation_without_empty_branches(&operation).unwrap(),
                    expected
                );
            }

            {
                // query to test: "{ t { c { } a } }"
                let expected = "{ t { a } }";

                let valid_query = r#"{ t { c { x } a } }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(
                    &mut operation.selection_set,
                    &[name!("t"), name!("c")],
                )
                .unwrap();
                assert_eq!(
                    operation_without_empty_branches(&operation).unwrap(),
                    expected
                );
            }

            {
                // query to test: "{ t { } }"
                let expected = None;

                let valid_query = r#"{ t { a } }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(&mut operation.selection_set, &[name!("t")]).unwrap();
                assert_eq!(operation_without_empty_branches(&operation), expected);
            }
        }

        #[test]
        fn removes_cascading_empty_branches() {
            {
                // query to test: "{ t { c { } } }"
                let expected = None;

                let valid_query = r#"{ t { c { x } } }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(
                    &mut operation.selection_set,
                    &[name!("t"), name!("c")],
                )
                .unwrap();
                assert_eq!(operation_without_empty_branches(&operation), expected);
            }

            {
                // query to test: "{ u t { c { } } }"
                let expected = "{ u }";

                let valid_query = r#"{ u t { c { x } } }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(
                    &mut operation.selection_set,
                    &[name!("t"), name!("c")],
                )
                .unwrap();
                assert_eq!(
                    operation_without_empty_branches(&operation).unwrap(),
                    expected
                );
            }

            {
                // query to test: "{ t { c { } } u }"
                let expected = "{ u }";

                let valid_query = r#"{ t { c { x } } u }"#;
                let mut operation = parse_operation(
                    &parse_schema(TEST_SCHEMA_FOR_EMPTY_BRANCH_REMOVAL),
                    valid_query,
                );
                clear_selection_set_at_path(
                    &mut operation.selection_set,
                    &[name!("t"), name!("c")],
                )
                .unwrap();
                assert_eq!(
                    operation_without_empty_branches(&operation).unwrap(),
                    expected
                );
            }
        }
    }

    mod fragment_generation {
        use apollo_compiler::ExecutableDocument;
        use apollo_compiler::validation::Valid;

        use crate::correctness::compare_operations;
        use crate::operation::tests::assert_equal_ops;
        use crate::operation::tests::parse_and_expand;
        use crate::operation::tests::parse_operation;
        use crate::operation::tests::parse_schema;

        #[test]
        fn extracts_common_selections() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    c
                  }
                  t2 {
                    a
                    b
                    c
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                ...a
              }
              t2 {
                ...a
              }
            }

            fragment a on T {
              a
              b
              c
            }
            "###);

            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn extracts_common_order_independent_selections() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    c
                  }
                  t2 {
                    c
                    b
                    a
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                ...a
              }
              t2 {
                ...a
              }
            }

            fragment a on T {
              a
              b
              c
            }
            "###);

            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn does_not_extract_different_sub_selections() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                  }
                  t2 {
                    a
                    b
                    c
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("no fragments were generated");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                a
                b
              }
              t2 {
                a
                b
                c
              }
            }
            "###);

            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn does_not_extract_selections_on_different_types() {
            let schema_doc = r#"
              type Query {
                t1: T1
                t2: T2
              }

              type T1 {
                a: String
                b: String
                c: Int
              }

              type T2 {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    c
                  }
                  t2 {
                    a
                    b
                    c
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("no fragments were generated");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                a
                b
                c
              }
              t2 {
                a
                b
                c
              }
            }
            "###);

            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn extracts_common_inline_fragment_selections() {
            let schema_doc = r#"
              type Query {
                i1: I
                i2: I
              }

              interface I {
                a: String
              }

              type T implements I {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  i1 {
                    ... on T {
                      a
                      b
                      c
                    }
                  }
                  i2 {
                    ... on T {
                      a
                      b
                      c
                    }
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              i1 {
                ...b
              }
              i2 {
                ...b
              }
            }

            fragment a on T {
              a
              b
              c
            }

            fragment b on I {
              ...a
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn extracts_common_field_and_inline_fragment_selections() {
            let schema_doc = r#"
              type Query {
                i: I
                t: T
              }

              interface I {
                a: String
              }

              type T implements I {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  i {
                    ... on T {
                      a
                      b
                      c
                    }
                  }
                  t {
                    a
                    b
                    c
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              i {
                ...a
              }
              t {
                ...a
              }
            }

            fragment a on T {
              a
              b
              c
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn extracts_common_sub_selections() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
                v: V
              }

              type V {
                x: String
                y: String
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    v {
                      x
                      y
                    }
                  }
                  t2 {
                    a
                    b
                    c
                    v {
                      x
                      y
                    }
                  }
                }
                "#,
            );

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                a
                b
                v {
                  ...a
                }
              }
              t2 {
                a
                b
                c
                v {
                  ...a
                }
              }
            }

            fragment a on V {
              x
              y
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn extracts_common_complex_selections() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
                v: V
              }

              type V {
                x: String
                y: String
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_and_expand(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    c
                    v {
                      x
                      y
                    }
                  }
                  t2 {
                    a
                    b
                    c
                    v {
                      ...FragmentV
                    }
                  }
                }

                fragment FragmentV on V {
                  x
                  y
                }
                "#,
            )
            .expect("query is valid");

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                ...b
              }
              t2 {
                ...b
              }
            }

            fragment a on V {
              x
              y
            }

            fragment b on T {
              a
              b
              c
              v {
                ...a
              }
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn handles_include_skip() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
              }

              type T {
                a: String
                b: String
                c: Int
                v: V
              }

              type V {
                x: String
                y: String
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_and_expand(
                &schema,
                r#"
                query {
                  t1 {
                    a
                    b
                    c
                    v @include(if: true) {
                      x
                      y
                    }
                  }
                  t2 {
                    a
                    b
                    c
                    v {
                      ...FragmentV @skip(if: false)
                    }
                  }
                }

                fragment FragmentV on V {
                  x
                  y
                }
                "#,
            )
            .expect("query is valid");

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              t1 {
                a
                b
                c
                v @include(if: true) {
                  ...a
                }
              }
              t2 {
                a
                b
                c
                v {
                  ...a @skip(if: false)
                }
              }
            }

            fragment a on V {
              x
              y
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn handles_skip_on_inline_fragments() {
            let schema_doc = r#"
              type Query {
                i1: I
                i2: I
              }

              interface I {
                a: String
              }

              type T implements I {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_and_expand(
                &schema,
                r#"
                query {
                  i1 {
                    ... on T @skip(if: false) {
                      a
                      b
                      c
                    }
                  }
                  i2 {
                    ... on T {
                      a
                      b
                      c
                    }
                  }
                }
                "#,
            )
            .expect("query is valid");

            let original: Valid<ExecutableDocument> =
                query.clone().try_into().expect("valid document");
            let minified = query
                .generate_fragments()
                .expect("successfully generated fragments");
            insta::assert_snapshot!(minified, @r###"
            {
              i1 {
                ...a @skip(if: false)
              }
              i2 {
                ...a
              }
            }

            fragment a on T {
              a
              b
              c
            }
            "###);
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn zero_duplicate_fast_path_preserves_flat_nested_and_inline_fragments() {
            let schema_doc = r#"
              type Query {
                leaf: String
                i: I
                t: T
              }

              interface I {
                a: String
              }

              type T implements I {
                a: String
                b: String
                v: V
              }

              type V {
                x: String
                y: String
              }
            "#;
            let schema = parse_schema(schema_doc);

            let flat = parse_operation(&schema, "query { leaf }");
            let flat_original: Valid<ExecutableDocument> = flat.clone().try_into().unwrap();
            let flat_minified = flat.generate_fragments().unwrap();
            assert!(flat_minified.fragments.is_empty());
            assert_eq!(flat_minified.to_string(), flat_original.to_string());

            let nested = parse_operation(
                &schema,
                r#"
                query {
                  leaf
                  i {
                    a
                    ... on T {
                      b
                      v {
                        x
                      }
                    }
                  }
                  t {
                    a
                    v {
                      y
                    }
                  }
                }
                "#,
            );
            let nested_original: Valid<ExecutableDocument> = nested.clone().try_into().unwrap();
            let nested_minified = nested.generate_fragments().unwrap();
            assert!(nested_minified.fragments.is_empty());
            assert_eq!(nested_minified.to_string(), nested_original.to_string());
            assert_equal_ops!(&schema, &nested_original, &nested_minified);
        }

        #[test]
        fn extracts_order_independent_and_triple_duplicate_selection_sets() {
            let schema_doc = r#"
              type Query {
                t1: T
                t2: T
                t3: T
              }

              type T {
                a: String
                b: String
                c: Int
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query {
                  t1 {
                    b
                    a
                    c
                  }
                  t2 {
                    c
                    b
                    a
                  }
                  t3 {
                    a
                    c
                    b
                  }
                }
                "#,
            );
            let original: Valid<ExecutableDocument> = query.clone().try_into().unwrap();
            let minified = query.generate_fragments().unwrap();
            assert_eq!(minified.fragments.len(), 1);
            assert_eq!(
                minified.to_string(),
                "{\n  t1 {\n    ...a\n  }\n  t2 {\n    ...a\n  }\n  t3 {\n    ...a\n  }\n}\n\nfragment a on T {\n  b\n  a\n  c\n}\n"
            );
            assert_equal_ops!(&schema, &original, &minified);
        }

        #[test]
        fn typename_ordering_in_zero_duplicate_and_extracted_fragments() {
            let schema_doc = r#"
              type Query {
                trailing: T
                middle: T
                leading: T
                aliasedAndDirected(flag: Boolean!): T
                dup1: V
                dup2: V
              }

              type T {
                a: String
                b: String
                c: String
              }

              type V {
                x: String
                y: String
              }
            "#;
            let schema = parse_schema(schema_doc);

            // Zero-duplicate path: each selection set is distinct, exercising trailing/middle/leading __typename
            let zero_dup = parse_operation(
                &schema,
                r#"
                query($flag: Boolean!) {
                  trailing {
                    a
                    b
                    __typename
                  }
                  middle {
                    a
                    __typename
                    c
                  }
                  leading {
                    __typename
                    b
                    c
                  }
                  aliasedAndDirected(flag: $flag) {
                    a
                    t: __typename
                    __typename @include(if: $flag)
                    b
                  }
                }
                "#,
            );
            let zero_dup_original: Valid<ExecutableDocument> = zero_dup.clone().try_into().unwrap();
            let zero_dup_minified = zero_dup.generate_fragments().unwrap();
            assert!(zero_dup_minified.fragments.is_empty());
            assert_eq!(
                zero_dup_minified.to_string(),
                "query($flag: Boolean!) {\n  trailing {\n    __typename\n    a\n    b\n  }\n  middle {\n    __typename\n    a\n    c\n  }\n  leading {\n    __typename\n    b\n    c\n  }\n  aliasedAndDirected(flag: $flag) {\n    a\n    t: __typename\n    __typename @include(if: $flag)\n    b\n  }\n}\n"
            );
            assert_equal_ops!(&schema, &zero_dup_original, &zero_dup_minified);

            // Duplicate extraction path: trailing __typename inside extracted fragment is hoisted to index 0
            let with_dup = parse_operation(
                &schema,
                r#"
                query {
                  dup1 {
                    x
                    y
                    __typename
                  }
                  dup2 {
                    y
                    __typename
                    x
                  }
                }
                "#,
            );
            let with_dup_original: Valid<ExecutableDocument> = with_dup.clone().try_into().unwrap();
            let with_dup_minified = with_dup.generate_fragments().unwrap();
            assert_eq!(
                with_dup_minified.to_string(),
                "{\n  dup1 {\n    ...a\n  }\n  dup2 {\n    ...a\n  }\n}\n\nfragment a on V {\n  __typename\n  x\n  y\n}\n"
            );
            assert_equal_ops!(&schema, &with_dup_original, &with_dup_minified);
        }

        #[test]
        fn nested_inline_fragments_with_custom_and_conditional_directives() {
            let schema_doc = r#"
              directive @custom on INLINE_FRAGMENT

              type Query {
                u1: U
                u2: U
              }

              union U = A | B

              interface I {
                id: ID!
              }

              type A implements I {
                id: ID!
                name: String
              }

              type B {
                other: String
              }
            "#;
            let schema = parse_schema(schema_doc);
            let query = parse_operation(
                &schema,
                r#"
                query($flag: Boolean!) {
                  u1 {
                    ... on I {
                      ... on A @custom {
                        id
                        name
                      }
                    }
                  }
                  u2 {
                    ... on I {
                      ... on A @include(if: $flag) {
                        id
                        name
                      }
                    }
                  }
                }
                "#,
            );
            let original: Valid<ExecutableDocument> = query.clone().try_into().unwrap();
            let minified = query.generate_fragments().unwrap();
            assert_eq!(
                minified.to_string(),
                "query($flag: Boolean!) {\n  u1 {\n    ... on I {\n      ... on A @custom {\n        ...a\n      }\n    }\n  }\n  u2 {\n    ... on I {\n      ...a @include(if: $flag)\n    }\n  }\n}\n\nfragment a on A {\n  id\n  name\n}\n"
            );
            assert_equal_ops!(&schema, &original, &minified);
        }
    }
}
