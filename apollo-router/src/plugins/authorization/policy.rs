//! Authorization plugin
//!
//! Implementation of the `@policy` directive:
//!
//! ```graphql
//! scalar federation__Policy
//! directive @policy(policies: [[federation__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
//! ```
use std::collections::HashMap;
use std::collections::HashSet;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::executable;
use apollo_compiler::schema;
use apollo_compiler::schema::Implementers;
use apollo_federation::utils::field_selections;
use tower::BoxError;

use crate::json_ext::Path;
use crate::json_ext::PathElement;
use crate::plugins::authorization::is_requirement_met;
use crate::plugins::authorization::requirement_names;
use crate::spec::TYPENAME;
use crate::spec::query::transform;
use crate::spec::query::transform::TransformState;
use crate::spec::query::traverse;

pub(crate) struct PolicyExtractionVisitor<'a> {
    schema: &'a schema::Schema,
    fragments: HashMap<&'a Name, &'a Node<executable::Fragment>>,
    pub(crate) extracted_policies: HashSet<String>,
    policy_directive_name: &'a str,
    entity_query: bool,
}

impl<'a> PolicyExtractionVisitor<'a> {
    #[allow(dead_code)]
    pub(crate) fn new(
        schema: &'a schema::Schema,
        executable: &'a executable::ExecutableDocument,
        entity_query: bool,
        policy_directive_name: &'a str,
    ) -> Self {
        Self {
            schema,
            entity_query,
            fragments: executable.fragments.iter().collect(),
            extracted_policies: HashSet::new(),
            policy_directive_name,
        }
    }

    fn get_policies_from_field(&mut self, field: &schema::FieldDefinition) {
        self.extracted_policies.extend(policy_argument(
            field.directives.get(self.policy_directive_name),
        ));

        if let Some(ty) = self.schema.types.get(field.ty.inner_named_type()) {
            self.get_policies_from_type(ty)
        }
    }

    fn get_policies_from_type(&mut self, ty: &schema::ExtendedType) {
        self.extracted_policies.extend(policy_argument(
            ty.directives().get(self.policy_directive_name),
        ));
    }

    fn entities_operation(&mut self, node: &executable::Operation) -> Result<(), BoxError> {
        use crate::spec::query::traverse::Visitor;

        if node.selection_set.selections.len() != 1 {
            return Err("invalid number of selections for _entities query".into());
        }

        match node.selection_set.selections.first() {
            Some(executable::Selection::Field(field)) => {
                if field.name.as_str() != "_entities" {
                    return Err("expected _entities field".into());
                }

                for selection in field_selections(field) {
                    match selection {
                        executable::Selection::InlineFragment(f) => {
                            match f.type_condition.as_ref() {
                                None => {
                                    return Err("expected type condition".into());
                                }
                                Some(condition) => self.inline_fragment(condition.as_str(), f)?,
                            };
                        }
                        _ => return Err("expected inline fragment".into()),
                    }
                }
                Ok(())
            }
            _ => Err("expected _entities field".into()),
        }
    }
}

fn policy_argument(
    opt_directive: Option<&impl AsRef<ast::Directive>>,
) -> impl Iterator<Item = String> + '_ {
    opt_directive
        .into_iter()
        .flat_map(|directive| requirement_names(directive.as_ref(), "policies"))
}

impl traverse::Visitor for PolicyExtractionVisitor<'_> {
    fn operation(&mut self, root_type: &str, node: &executable::Operation) -> Result<(), BoxError> {
        if let Some(ty) = self.schema.types.get(root_type) {
            self.extracted_policies.extend(policy_argument(
                ty.directives().get(self.policy_directive_name),
            ));
        }

        if !self.entity_query {
            traverse::operation(self, root_type, node)
        } else {
            self.entities_operation(node)
        }
    }

    fn field(
        &mut self,
        _parent_type: &str,
        field_def: &ast::FieldDefinition,
        node: &executable::Field,
    ) -> Result<(), BoxError> {
        self.get_policies_from_field(field_def);
        traverse::field(self, field_def, node)
    }

    fn fragment(&mut self, node: &executable::Fragment) -> Result<(), BoxError> {
        if let Some(ty) = self.schema.types.get(node.type_condition()) {
            self.get_policies_from_type(ty);
        }
        traverse::fragment(self, node)
    }

    fn fragment_spread(&mut self, node: &executable::FragmentSpread) -> Result<(), BoxError> {
        let type_condition = self
            .fragments
            .get(&node.fragment_name)
            .ok_or("MissingFragment")?
            .type_condition();

        if let Some(ty) = self.schema.types.get(type_condition) {
            self.get_policies_from_type(ty);
        }
        traverse::fragment_spread(self, node)
    }

    fn inline_fragment(
        &mut self,
        parent_type: &str,
        node: &executable::InlineFragment,
    ) -> Result<(), BoxError> {
        if let Some(type_condition) = &node.type_condition
            && let Some(ty) = self.schema.types.get(type_condition)
        {
            self.get_policies_from_type(ty);
        }
        traverse::inline_fragment(self, parent_type, node)
    }

    fn schema(&self) -> &apollo_compiler::Schema {
        self.schema
    }
}

pub(crate) struct PolicyFilteringVisitor<'a> {
    schema: &'a schema::Schema,
    state: TransformState,
    implementers_map: &'a apollo_compiler::collections::HashMap<Name, Implementers>,
    dry_run: bool,
    request_policies: HashSet<String>,
    pub(crate) query_requires_policies: bool,
    pub(crate) unauthorized_paths: Vec<Path>,
    // store the error paths from fragments so we can  add them at
    // the point of application
    fragments_unauthorized_paths: HashMap<String, Vec<Path>>,
    current_path: Path,
    policy_directive_name: &'a str,
}

impl<'a> PolicyFilteringVisitor<'a> {
    pub(crate) fn new(
        schema: &'a schema::Schema,
        implementers_map: &'a apollo_compiler::collections::HashMap<Name, Implementers>,
        successful_policies: HashSet<String>,
        dry_run: bool,
        policy_directive_name: &'a str,
    ) -> Self {
        Self {
            schema,
            state: TransformState::new(),
            implementers_map,
            dry_run,
            request_policies: successful_policies,
            query_requires_policies: false,
            unauthorized_paths: vec![],
            fragments_unauthorized_paths: HashMap::new(),
            current_path: Path::default(),
            policy_directive_name,
        }
    }

    fn is_field_authorized(&self, field: &schema::FieldDefinition) -> bool {
        if let Some(directive) = field.directives.get(self.policy_directive_name)
            && !is_requirement_met(directive, "policies", &self.request_policies)
        {
            return false;
        }

        if let Some(ty) = self.schema.types.get(field.ty.inner_named_type()) {
            self.is_type_authorized(ty)
        } else {
            false
        }
    }

    fn is_type_authorized(&self, ty: &schema::ExtendedType) -> bool {
        ty.directives()
            .get(self.policy_directive_name)
            .is_none_or(|directive| {
                is_requirement_met(directive, "policies", &self.request_policies)
            })
    }

    fn implementors<'s>(&'s self, type_name: &str) -> impl Iterator<Item = &'s Name> + use<'s> {
        self.implementers_map
            .get(type_name)
            .map(|implementers| implementers.iter())
            .into_iter()
            .flatten()
    }

    fn implementors_with_missing_requirements(
        &self,
        field_def: &ast::FieldDefinition,
        node: &ast::Field,
    ) -> bool {
        // we can request __typename outside of fragments even if the types have different
        // authorization requirements
        if node.name.as_str() == TYPENAME {
            return false;
        }
        // if all selections under the interface field are __typename or fragments with type conditions
        // then we don't need to check that they have the same authorization requirements
        if node
            .selection_set
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|sel| match sel {
                ast::Selection::Field(f) => f.name == TYPENAME,
                ast::Selection::FragmentSpread(_) | ast::Selection::InlineFragment(_) => true,
            })
        {
            return false;
        }

        let type_name = field_def.ty.inner_named_type();
        if let Some(type_definition) = self.schema.types.get(type_name)
            && self.implementors_with_missing_type_requirements(type_name, type_definition)
        {
            return true;
        }
        false
    }

    fn implementors_with_missing_type_requirements(
        &self,
        type_name: &str,
        t: &schema::ExtendedType,
    ) -> bool {
        if t.is_interface() {
            // we are querying the interface directly so we need to check if all implementations
            // have right policies
            for ty in self
                .implementors(type_name)
                .filter_map(|ty| self.schema.types.get(ty))
            {
                // verify whether the type specifies policies that match the requirements
                if !self.is_type_authorized(ty) {
                    return true;
                };
            }
        }

        false
    }

    fn implementors_with_missing_field_requirements(
        &self,
        parent_type: &str,
        field: &ast::Field,
    ) -> bool {
        // we are querying the interface directly so we need to check if all implementations
        // have right policies
        if let Some(t) = self.schema.types.get(parent_type)
            && t.is_interface()
        {
            for ty in self.implementors(parent_type) {
                if let Ok(f) = self.schema.type_field(ty, &field.name) {
                    // verify whether target field specifies policies that match the requirements
                    if !self.is_field_authorized(f) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

impl transform::Visitor for PolicyFilteringVisitor<'_> {
    fn operation(
        &mut self,
        root_type: &str,
        node: &ast::OperationDefinition,
    ) -> Result<Option<ast::OperationDefinition>, BoxError> {
        let is_authorized = self.schema.get_object(root_type).is_some_and(|ty| {
            ty.directives
                .get(self.policy_directive_name)
                .is_none_or(|directive| {
                    is_requirement_met(directive, "policies", &self.request_policies)
                })
        });

        if is_authorized {
            transform::operation(self, root_type, node)
        } else {
            self.unauthorized_paths.push(self.current_path.clone());
            self.query_requires_policies = true;

            if self.dry_run {
                transform::operation(self, root_type, node)
            } else {
                Ok(None)
            }
        }
    }

    fn field(
        &mut self,
        parent_type: &str,
        field_def: &ast::FieldDefinition,
        node: &ast::Field,
    ) -> Result<Option<ast::Field>, BoxError> {
        let field_name = &node.name;
        let is_field_list = field_def.ty.is_list();

        let is_authorized = self.is_field_authorized(field_def);

        let implementors_with_missing_requirements =
            self.implementors_with_missing_requirements(field_def, node);

        let implementors_with_missing_field_requirements =
            self.implementors_with_missing_field_requirements(parent_type, node);
        self.current_path
            .push(PathElement::Key(field_name.as_str().into(), None));
        if is_field_list {
            self.current_path.push(PathElement::Flatten(None));
        }

        let res = if !is_authorized
            || implementors_with_missing_requirements
            || implementors_with_missing_field_requirements
        {
            self.unauthorized_paths.push(self.current_path.clone());
            self.query_requires_policies = true;

            if self.dry_run {
                transform::field(self, field_def, node)
            } else {
                Ok(None)
            }
        } else {
            transform::field(self, field_def, node)
        };

        if is_field_list {
            self.current_path.pop();
        }
        self.current_path.pop();

        res
    }

    fn fragment_definition(
        &mut self,
        node: &ast::FragmentDefinition,
    ) -> Result<Option<ast::FragmentDefinition>, BoxError> {
        let fragment_is_authorized = self
            .schema
            .types
            .get(&node.type_condition)
            .is_some_and(|ty| self.is_type_authorized(ty));

        let current_unauthorized_paths_index = self.unauthorized_paths.len();

        let res = if fragment_is_authorized || self.dry_run {
            transform::fragment_definition(self, node)
        } else {
            self.unauthorized_paths.push(self.current_path.clone());
            Ok(None)
        };

        if self.unauthorized_paths.len() > current_unauthorized_paths_index {
            self.fragments_unauthorized_paths.insert(
                node.name.as_str().to_string(),
                self.unauthorized_paths
                    .split_off(current_unauthorized_paths_index),
            );
        }

        res
    }

    fn fragment_spread(
        &mut self,
        node: &ast::FragmentSpread,
    ) -> Result<Option<ast::FragmentSpread>, BoxError> {
        // record the fragment errors at the point of application
        if let Some(paths) = self
            .fragments_unauthorized_paths
            .get(node.fragment_name.as_str())
        {
            for path in paths {
                let path = self.current_path.join(path);
                self.unauthorized_paths.push(path);
            }
        }

        let condition = match self
            .state()
            .fragments()
            .get(node.fragment_name.as_str())
            .map(|fragment| fragment.fragment.type_condition.clone())
        {
            Some(condition) => condition,
            None => {
                // fragment_definition dropped this fragment as unauthorized. The spread is
                // removed with it, and the query has to be marked so the filtered document is
                // used instead of the original.
                if self
                    .fragments_unauthorized_paths
                    .contains_key(node.fragment_name.as_str())
                {
                    self.query_requires_policies = true;
                }
                return Ok(None);
            }
        };

        let fragment_is_authorized = self
            .schema
            .types
            .get(condition.as_str())
            .is_some_and(|ty| self.is_type_authorized(ty));

        self.current_path
            .push(PathElement::Fragment(condition.as_str().into()));

        let res = if !fragment_is_authorized {
            self.query_requires_policies = true;
            self.unauthorized_paths.push(self.current_path.clone());

            if self.dry_run {
                transform::fragment_spread(self, node)
            } else {
                Ok(None)
            }
        } else {
            transform::fragment_spread(self, node)
        };

        self.current_path.pop();
        res
    }

    fn inline_fragment(
        &mut self,
        parent_type: &str,
        node: &ast::InlineFragment,
    ) -> Result<Option<ast::InlineFragment>, BoxError> {
        match &node.type_condition {
            None => {
                self.current_path.push(PathElement::Fragment(String::new()));
                let res = transform::inline_fragment(self, parent_type, node);
                self.current_path.pop();
                res
            }
            Some(name) => {
                self.current_path
                    .push(PathElement::Fragment(name.as_str().into()));

                let fragment_is_authorized = self
                    .schema
                    .types
                    .get(name)
                    .is_some_and(|ty| self.is_type_authorized(ty));

                let res = if !fragment_is_authorized {
                    self.query_requires_policies = true;
                    self.unauthorized_paths.push(self.current_path.clone());

                    if self.dry_run {
                        transform::inline_fragment(self, parent_type, node)
                    } else {
                        Ok(None)
                    }
                } else {
                    transform::inline_fragment(self, parent_type, node)
                };

                self.current_path.pop();

                res
            }
        }
    }

    fn schema(&self) -> &apollo_compiler::Schema {
        self.schema
    }

    fn state(&mut self) -> &mut TransformState {
        &mut self.state
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::collections::HashSet;

    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::Schema;
    use apollo_compiler::ast;
    use apollo_compiler::ast::Document;

    use crate::json_ext::Path;
    use crate::plugins::authorization::policy::PolicyExtractionVisitor;
    use crate::plugins::authorization::policy::PolicyFilteringVisitor;
    use crate::spec::query::transform;
    use crate::spec::query::traverse;

    static BASIC_SCHEMA: &str = r#"
    schema
      @link(url: "https://specs.apollo.dev/link/v1.0")
      @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
      @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
    {
      query: Query
      mutation: Mutation
    }
    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
    directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
    scalar policy__Policy
    scalar link__Import
      enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

    type Query {
      topProducts: Product
      customer: User @policy(policies: [["read user", "internal"], ["admin"]])
      me: User @policy(policies: [["profile"]])
      itf: I
    }

    type Mutation @policy(policies: [["mut"]]) {
        ping: User @policy(policies: [["ping"]])
        other: String
    }

    interface I {
        id: ID
    }

    type Product {
      type: String
      price(setPrice: Int): Int
      reviews: [Review]
      internal: Internal
      publicReviews: [Review]
    }

    scalar Internal @policy(policies: [["internal"]]) @specifiedBy(url: "http///example.com/test")

    type Review @policy(policies: [["review"]]) {
        body: String
        author: User
    }

    type User implements I @policy(policies: [["read user"]]) {
      id: ID
      name: String @policy(policies: [["read username"]])
    }
    "#;

    fn extract(schema: &str, query: &str) -> BTreeSet<String> {
        extract_with_directive(schema, query, "policy")
    }

    fn extract_with_directive(schema: &str, query: &str, directive_name: &str) -> BTreeSet<String> {
        let schema = Schema::parse_and_validate(schema, "schema.graphql").unwrap();
        let doc = ExecutableDocument::parse(&schema, query, "query.graphql").unwrap();
        let mut visitor = PolicyExtractionVisitor::new(&schema, &doc, false, directive_name);
        traverse::document(&mut visitor, &doc, None).unwrap();

        visitor.extracted_policies.into_iter().collect()
    }

    #[test]
    fn extract_policies() {
        static QUERY: &str = r#"
        {
            topProducts {
                type
                internal
            }

            me {
                name
            }
        }
        "#;

        let doc = extract(BASIC_SCHEMA, QUERY);
        insta::assert_debug_snapshot!(doc);
    }

    #[track_caller]
    fn filter(schema: &str, query: &str, policies: HashSet<String>) -> (ast::Document, Vec<Path>) {
        filter_with_directive(schema, query, policies, "policy")
    }

    #[track_caller]
    fn filter_with_directive(
        schema: &str,
        query: &str,
        policies: HashSet<String>,
        directive_name: &str,
    ) -> (ast::Document, Vec<Path>) {
        let schema = Schema::parse_and_validate(schema, "schema.graphql").unwrap();
        let doc = ast::Document::parse(query, "query.graphql").unwrap();
        doc.to_executable_validate(&schema).unwrap();
        let map = schema.implementers_map();
        let mut visitor =
            PolicyFilteringVisitor::new(&schema, &map, policies, false, directive_name);
        (
            transform::document(&mut visitor, &doc).unwrap(),
            visitor.unauthorized_paths,
        )
    }

    struct TestResult<'a> {
        query: &'a str,
        extracted_policies: &'a BTreeSet<String>,
        result: Document,
        successful_policies: Vec<String>,
        paths: Vec<Path>,
    }

    impl std::fmt::Display for TestResult<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "query:\n{}\nextracted_policies: {:?}\nsuccessful policies: {:?}\nfiltered:\n{}\npaths: {:?}",
                self.query,
                self.extracted_policies,
                self.successful_policies,
                self.result,
                self.paths.iter().map(|p| p.to_string()).collect::<Vec<_>>()
            )
        }
    }

    #[test]
    fn filter_basic_query() {
        static QUERY: &str = r#"
        {
            topProducts {
                type
                internal
            }

            me {
                id
                name
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            ["profile".to_string(), "internal".to_string()]
                .into_iter()
                .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["profile".to_string(), "internal".to_string()]
                .into_iter()
                .collect(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            [
                "profile".to_string(),
                "read user".to_string(),
                "internal".to_string(),
            ]
            .into_iter()
            .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: [
                "profile".to_string(),
                "read user".to_string(),
                "internal".to_string()
            ]
            .into_iter()
            .collect(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            [
                "profile".to_string(),
                "read user".to_string(),
                "read username".to_string(),
            ]
            .into_iter()
            .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: [
                "profile".to_string(),
                "read user".to_string(),
                "read username".to_string(),
            ]
            .into_iter()
            .collect(),
            result: doc,
            paths
        });
    }

    // Authorization directives take precedence over `@include`/`@skip`: `internal` requires
    // policies the request doesn't have, so it is reported as unauthorized even though the
    // operation excludes it from the response. Whether a client may request a field is a
    // separate question from whether the field is ultimately fetched. This precedence is
    // documented in `docs/source/routing/security/authorization.mdx`; if it is ever changed
    // deliberately, that documentation needs to change with it.
    #[test]
    fn include_skip_does_not_bypass_policy_requirements() {
        static INCLUDE_FALSE: &str = r#"
        query {
            topProducts {
                type
                internal @include(if: false)
            }
        }
        "#;

        let (_doc, paths) = filter(BASIC_SCHEMA, INCLUDE_FALSE, HashSet::new());
        assert_eq!(
            paths.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            vec!["/topProducts/internal"]
        );

        static SKIP_TRUE: &str = r#"
        query {
            topProducts {
                type
                internal @skip(if: true)
            }
        }
        "#;

        let (_doc, paths) = filter(BASIC_SCHEMA, SKIP_TRUE, HashSet::new());
        assert_eq!(
            paths.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            vec!["/topProducts/internal"]
        );

        // The same holds when the condition is a variable rather than a literal.
        static INCLUDE_VARIABLE: &str = r#"
        query($shouldInclude: Boolean!) {
            topProducts {
                type
                internal @include(if: $shouldInclude)
            }
        }
        "#;

        let (_doc, paths) = filter(BASIC_SCHEMA, INCLUDE_VARIABLE, HashSet::new());
        assert_eq!(
            paths.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            vec!["/topProducts/internal"]
        );
    }

    #[test]
    fn mutation() {
        static QUERY: &str = r#"
        mutation {
            ping {
                name
            }
            other
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());

        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn query_field() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
            }

            me {
                name
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());

        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn query_field_alias() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
            }

            moi: me {
                name
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn scalar() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
                internal
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn array() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
                publicReviews {
                    body
                    author {
                        name
                    }
                }
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn interface_inline_fragment() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
            }
            itf {
                id
                ... on User {
                    name
                }
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn interface_fragment() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
            }
            itf {
                id
                ...F
            }
        }

        fragment F on User {
            name
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            ["read user".to_string(), "read username".to_string()]
                .into_iter()
                .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["read user".to_string(), "read username".to_string()]
                .into_iter()
                .collect(),
            result: doc,
            paths
        });
    }

    #[test]
    fn fragment_fields() {
        static QUERY: &str = r#"
        query {
            topProducts {
                type
                ...F
            }
        }

        fragment F on Product {
            reviews {
                body
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());

        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn or_and() {
        static QUERY: &str = r#"
        {
            customer {
                id
            }
        }
        "#;

        let extracted_policies = extract(BASIC_SCHEMA, QUERY);
        let (doc, paths) = filter(BASIC_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            ["read user".to_string(), "internal".to_string()]
                .into_iter()
                .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["read user".to_string(), "internal".to_string()]
                .into_iter()
                .collect(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            ["read user".to_string()].into_iter().collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["read user".to_string(),].into_iter().collect(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            BASIC_SCHEMA,
            QUERY,
            ["admin".to_string(), "read user".to_string()]
                .into_iter()
                .collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["admin".to_string(), "read user".to_string()]
                .into_iter()
                .collect(),
            result: doc,
            paths
        });
    }

    static INTERFACE_SCHEMA: &str = r#"
    schema
      @link(url: "https://specs.apollo.dev/link/v1.0")
      @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
      @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
    {
      query: Query
    }
    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
    directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
    scalar policy__Policy
    directive @defer on INLINE_FRAGMENT | FRAGMENT_SPREAD
    scalar link__Import
      enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

    type Query {
        test: String
        itf: I!
    }
    interface I {
        id: ID
    }
    type A implements I @policy(policies: [["a"]]) {
        id: ID
        a: String
    }
    type B implements I @policy(policies: [["b"]]) {
        id: ID
        b: String
    }
    "#;

    #[test]
    fn interface_type() {
        static QUERY: &str = r#"
        query {
            test
            itf {
                id
            }
        }
        "#;

        let extracted_policies = extract(INTERFACE_SCHEMA, QUERY);
        let (doc, paths) = filter(INTERFACE_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        static QUERY2: &str = r#"
        query {
            test
            itf {
                ... on A {
                    id
                }
                ... on B {
                    id
                }
            }
        }
        "#;

        let extracted_policies = extract(INTERFACE_SCHEMA, QUERY2);
        let (doc, paths) = filter(INTERFACE_SCHEMA, QUERY2, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY2,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        let (doc, paths) = filter(
            INTERFACE_SCHEMA,
            QUERY2,
            ["a".to_string()].into_iter().collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY2,
            extracted_policies: &extracted_policies,
            successful_policies: ["a".to_string()].into_iter().collect(),
            result: doc,
            paths
        });
    }

    static INTERFACE_FIELD_SCHEMA: &str = r#"
    schema
      @link(url: "https://specs.apollo.dev/link/v1.0")
      @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
      @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
    {
      query: Query
    }
    directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
    directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
    scalar policy__Policy
    directive @defer on INLINE_FRAGMENT | FRAGMENT_SPREAD
    scalar link__Import
      enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

    type Query {
        test: String
        itf: I!
    }
    interface I {
        id: ID
        other: String
    }
    type A implements I {
        id: ID @policy(policies: [["a"]])
        other: String
        a: String
    }
    type B implements I {
        id: ID @policy(policies: [["b"]])
        other: String
        b: String
    }
    "#;

    #[test]
    fn implementations_with_different_field_policies() {
        static SCHEMA: &str = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
          @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
        {
          query: Query
        }
        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
        directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
        scalar policy__Policy
        scalar link__Import
        enum link__Purpose {
          """
          `SECURITY` features provide metadata necessary to securely resolve fields.
          """
          SECURITY
        
          """
          `EXECUTION` features provide metadata necessary for operation execution.
          """
          EXECUTION
        }
        type Query {
          index(id: ID!): ParentInterface
        }
        interface ParentInterface {
          index: Int
        }
        type LeftChildInterface implements ParentInterface {
          index: Int @policy(policies: [["read"]])
        }
        type RightSiblingInterface implements ParentInterface {
          index: Int @policy(policies: [["read"]])
        }
        # NOTE: this doesn't have a field-level @policy
        type ChildInterface implements ParentInterface {
          index: Int 
        }
    "#;

        static QUERY: &str = r#"
        query TestIssue {
          index(id: "1") {
            index
          }
        }
    "#;
        let extracted_policies = extract(SCHEMA, QUERY);
        // an empty set of policies represents a request with _no_ policies
        let (doc, paths) = filter(SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: vec![],
            result: doc,
            paths
        });

        let read_policy: HashSet<String> = ["read".to_string()].into_iter().collect();
        let (doc, paths) = filter(SCHEMA, QUERY, read_policy);
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            // this should have `read` as the extracted policy
            extracted_policies: &extracted_policies,
            successful_policies: vec!["read".to_string()],
            result: doc,
            paths
        });
    }

    #[test]
    fn implementations_with_different_type_policies() {
        static SCHEMA: &str = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
          @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
        {
          query: Query
        }
        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
        directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
        scalar policy__Policy
        scalar link__Import
        enum link__Purpose {
          """
          `SECURITY` features provide metadata necessary to securely resolve fields.
          """
          SECURITY
        
          """
          `EXECUTION` features provide metadata necessary for operation execution.
          """
          EXECUTION
        }
        type Query {
          index(id: ID!): ParentInterface
        }
        interface ParentInterface {
          index: Int
        }
        type LeftChildInterface implements ParentInterface @policy(policies: [["read"]]){
          index: Int
        }
        type RightSiblingInterface implements ParentInterface @policy(policies: [["read"]]){
          index: Int
        }
        # NOTE: this doesn't have a type-level @policy
        type ChildInterface implements ParentInterface {
          index: Int 
        }
    "#;

        static QUERY: &str = r#"
        query TestIssue {
          index(id: "1") {
            index
          }
        }
    "#;
        let extracted_policies = extract(SCHEMA, QUERY);
        let (doc, paths) = filter(SCHEMA, QUERY, HashSet::default());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            // this should have `read` as the extracted policy
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        let read_policy: HashSet<String> = ["read".to_string()].into_iter().collect();
        let (doc, paths) = filter(SCHEMA, QUERY, read_policy);
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            // this should have `read` as the extracted policy
            extracted_policies: &extracted_policies,
            successful_policies: vec!["read".to_string()],
            result: doc,
            paths
        });
    }

    #[test]
    fn interface_field() {
        static QUERY: &str = r#"
        query {
            test
            itf {
                id
                other
            }
        }
        "#;

        let extracted_policies = extract(INTERFACE_FIELD_SCHEMA, QUERY);
        let (doc, paths) = filter(INTERFACE_FIELD_SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });

        static QUERY2: &str = r#"
        query {
            test
            itf {
                ... on A {
                    id
                    other
                }
                ... on B {
                    id
                    other
                }
            }
        }
        "#;

        let extracted_policies = extract(INTERFACE_FIELD_SCHEMA, QUERY2);
        let (doc, paths) = filter(INTERFACE_FIELD_SCHEMA, QUERY2, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY2,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn union() {
        static UNION_MEMBERS_SCHEMA: &str = r#"
        schema
          @link(url: "https://specs.apollo.dev/link/v1.0")
          @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
          @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
        {
          query: Query
        }
        directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
        directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
        scalar policy__Policy
        directive @defer on INLINE_FRAGMENT | FRAGMENT_SPREAD
        scalar link__Import
          enum link__Purpose {
    """
    `SECURITY` features provide metadata necessary to securely resolve fields.
    """
    SECURITY
  
    """
    `EXECUTION` features provide metadata necessary for operation execution.
    """
    EXECUTION
  }

        type Query {
            test: String
            uni: I!
        }
        union I = A | B
        type A @policy(policies: [["a"]]) {
            id: ID
        }
        type B @policy(policies: [["b"]]) {
            id: ID
        }
        "#;

        static QUERY: &str = r#"
        query {
            test
            uni {
                ... on A {
                    id
                }
                ... on B {
                    id
                }
            }
        }
        "#;

        let extracted_policies = extract(UNION_MEMBERS_SCHEMA, QUERY);
        let (doc, paths) = filter(
            UNION_MEMBERS_SCHEMA,
            QUERY,
            ["a".to_string()].into_iter().collect(),
        );
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: ["a".to_string()].into_iter().collect(),
            result: doc,
            paths
        });
    }

    static RENAMED_SCHEMA: &str = r#"
      schema
        @link(url: "https://specs.apollo.dev/link/v1.0")
        @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        @link(
          url: "https://specs.apollo.dev/policy/v0.1"
          import: [{ name: "@policy", as: "@policies" }]
          for: SECURITY
        )
      {
          query: Query
          mutation: Mutation
      }
      directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
      directive @policies(policies: [[String!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
      scalar link__Import
        enum link__Purpose {
      """
      `SECURITY` features provide metadata necessary to securely resolve fields.
      """
      SECURITY

      """
      `EXECUTION` features provide metadata necessary for operation execution.
      """
      EXECUTION
    }

      type Query {
        topProducts: Product
        customer: User
        me: User @policies(policies: [["profile"]])
        itf: I
      }
      type Mutation @policies(policies: [["mut"]]) {
          ping: User @policies(policies: [["ping"]])
          other: String
      }
      interface I {
          id: ID
      }
      type Product {
        type: String
        price(setPrice: Int): Int
        reviews: [Review]
        internal: Internal
        publicReviews: [Review]
      }
      scalar Internal @policies(policies: [["internal"], ["test"]]) @specifiedBy(url: "http///example.com/test")
      type Review @policies(policies: ["review"]) {
          body: String
          author: User
      }
      type User implements I @policies(policies: [["read:user"]]) {
        id: ID
        name: String @policies(policies: [["read:username"]])
      }
      "#;

    #[test]
    fn renamed_directive() {
        static QUERY: &str = r#"
          query {
              topProducts {
                  type
              }
              me {
                  name
              }
          }
          "#;

        let extracted_policies = extract_with_directive(RENAMED_SCHEMA, QUERY, "policies");
        let (doc, paths) = filter_with_directive(RENAMED_SCHEMA, QUERY, HashSet::new(), "policies");

        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    #[test]
    fn interface_typename() {
        static SCHEMA: &str = r#"
        schema
        @link(url: "https://specs.apollo.dev/link/v1.0")
        @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
      {
        query: Query
      }
      directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
      directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
      scalar policy__Policy
      directive @defer on INLINE_FRAGMENT | FRAGMENT_SPREAD
      scalar link__Import
        enum link__Purpose {
  """
  `SECURITY` features provide metadata necessary to securely resolve fields.
  """
  SECURITY

  """
  `EXECUTION` features provide metadata necessary for operation execution.
  """
  EXECUTION
}

        type Query {
            post(id: ID!): Post
          }
          
          interface Post {
            id: ID!
            author: String!
            title: String!
            content: String!
          }
          
          type Stats {
            views: Int
          }
          
          type PublicBlog implements Post {
            id: ID!
            author: String!
            title: String!
            content: String!
            stats: Stats @policy(policies: [["a"]])
          }
          
          type PrivateBlog implements Post @policy(policies: [["b"]]) {
            id: ID!
            author: String!
            title: String!
            content: String!
            publishAt: String
          }
        "#;

        static QUERY: &str = r#"
        query Anonymous {
            post(id: "1") {
              ... on PublicBlog {
                __typename
                title
              }
            }
          }
        "#;

        let (doc, paths) = filter(SCHEMA, QUERY, HashSet::new());

        insta::assert_snapshot!(doc);
        insta::assert_debug_snapshot!(paths);

        static QUERY2: &str = r#"
        query Anonymous {
            post(id: "1") {
              __typename
              ... on PublicBlog {
                __typename
                title
              }
            }
          }
        "#;

        let (doc, paths) = filter(SCHEMA, QUERY2, HashSet::new());

        insta::assert_snapshot!(doc);
        insta::assert_debug_snapshot!(paths);
    }

    #[test]
    fn implementations_with_same_policies() {
        static SCHEMA: &str = r#"
      schema
        @link(url: "https://specs.apollo.dev/link/v1.0")
        @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
        @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
      {
        query: Query
      }
      directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
      directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
      scalar policy__Policy
      directive @defer on INLINE_FRAGMENT | FRAGMENT_SPREAD
      scalar link__Import
      enum link__Purpose {
        """
        `SECURITY` features provide metadata necessary to securely resolve fields.
        """
        SECURITY

        """
        `EXECUTION` features provide metadata necessary for operation execution.
        """
        EXECUTION
      }

      type Query {
        test: String
        itf: I!
      }
      interface I {
        id: ID
        other: String
      }
      type A implements I {
        id: ID @policy(policies: [["a"]])
        other: String
        a: String
      }
      type B implements I {
        id: ID @policy(policies: [["a"]])
        other: String
        b: String
      }
    "#;

        static QUERY: &str = r#"
      query {
        test
        itf {
          id
          other
        }
      }
    "#;

        let extracted_policies = extract(SCHEMA, QUERY);
        let (doc, paths) = filter(SCHEMA, QUERY, HashSet::new());
        insta::assert_snapshot!(TestResult {
            query: QUERY,
            extracted_policies: &extracted_policies,
            successful_policies: Vec::new(),
            result: doc,
            paths
        });
    }

    /// A schema where a field and a type have the given value as their requirement. The argument's
    /// item type is a custom scalar, as it is in supergraph schemas, so that GraphQL validation
    /// accepts any value for it.
    fn schema_with_requirement(policies: &str) -> String {
        format!(
            r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/policy/v0.1", for: SECURITY)
            {{
              query: Query
            }}
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA
            directive @policy(policies: [[policy__Policy!]!]!) on OBJECT | FIELD_DEFINITION | INTERFACE | SCALAR | ENUM
            scalar policy__Policy
            scalar link__Import
            enum link__Purpose {{
              SECURITY
              EXECUTION
            }}
            type Query {{
              open: String
              onField: String @policy(policies: {policies})
              onType: T
            }}
            type T @policy(policies: {policies}) {{
              id: ID
            }}
            "#
        )
    }

    static REQUIREMENT_QUERY: &str = "{ open onField onType { id } }";

    struct RequirementCase {
        /// The argument value as written in the schema.
        written: &'static str,
        /// What is extracted from that value as being of interest for a request.
        extracted: &'static [&'static str],
        /// What a request has, and whether that meets the requirement.
        requests: &'static [(&'static [&'static str], bool)],
    }

    /// Checks extraction and filtering against a schema with the case's value, returning the
    /// filtered query and unauthorized paths for each of the case's requests.
    #[track_caller]
    fn check_requirement(case: &RequirementCase) -> Vec<(String, Vec<String>)> {
        let schema = schema_with_requirement(case.written);

        let expected_extracted: BTreeSet<String> =
            case.extracted.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            extract(&schema, REQUIREMENT_QUERY),
            expected_extracted,
            "extracting from {}",
            case.written
        );

        let mut results = Vec::new();
        for (request, authorized) in case.requests {
            let request: HashSet<String> = request.iter().map(|s| s.to_string()).collect();
            let (doc, paths) = filter(&schema, REQUIREMENT_QUERY, request.clone());
            let doc = doc.serialize().no_indent().to_string();
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();

            let (expected_doc, expected_paths): (&str, &[&str]) = if *authorized {
                ("{ open onField onType { id } }", &[])
            } else {
                ("{ open }", &["/onField", "/onType"])
            };
            assert_eq!(
                doc, expected_doc,
                "filtered query for {} with {request:?}",
                case.written
            );
            assert_eq!(
                paths, expected_paths,
                "unauthorized paths for {} with {request:?}",
                case.written
            );
            results.push((doc, paths));
        }
        results
    }

    /// GraphQL list input coercion lets a non-list value be written for a list type. Such a value
    /// must be enforced as the list of lists it stands for, rather than being ignored.
    #[test]
    fn non_list_values_are_coerced() {
        // Each value as written, and what list input coercion turns it into.
        let cases = [
            (
                r#"[["a"]]"#,
                RequirementCase {
                    written: r#""a""#,
                    extracted: &["a"],
                    requests: &[(&[], false), (&["b"], false), (&["a"], true)],
                },
            ),
            (
                r#"[["a"]]"#,
                RequirementCase {
                    written: r#"["a"]"#,
                    extracted: &["a"],
                    requests: &[(&[], false), (&["b"], false), (&["a"], true)],
                },
            ),
            // A list of non-lists is an OR of single requirements.
            (
                r#"[["a"], ["b"]]"#,
                RequirementCase {
                    written: r#"["a", "b"]"#,
                    extracted: &["a", "b"],
                    requests: &[
                        (&[], false),
                        (&["c"], false),
                        (&["a"], true),
                        (&["b"], true),
                    ],
                },
            ),
            (
                r#"[["a", "b"], ["c"]]"#,
                RequirementCase {
                    written: r#"[["a", "b"], "c"]"#,
                    extracted: &["a", "b", "c"],
                    requests: &[
                        (&[], false),
                        (&["a"], false),
                        (&["a", "b"], true),
                        (&["c"], true),
                    ],
                },
            ),
        ];

        for (coerced, case) in cases {
            // The coerced spelling of the same value behaves identically.
            let coerced_case = RequirementCase {
                written: coerced,
                extracted: case.extracted,
                requests: case.requests,
            };
            assert_eq!(check_requirement(&case), check_requirement(&coerced_case));
        }
    }

    /// Only a string can be matched against what a request has. An alternative with anything else
    /// in it can't be met by any request, and must not be read as a weaker requirement (like one
    /// with the other item left out, or one that every request meets).
    #[test]
    fn alternatives_with_non_strings_are_never_met() {
        // Nothing meets these, including having what the strings in them name.
        for written in [
            "1",
            "admin",
            "[1]",
            "[admin]",
            "[[1]]",
            "[[admin]]",
            "[[1.5]]",
            "[[true]]",
            r#"[[{k: "v"}]]"#,
            // A further level of lists isn't a string either.
            r#"[[["admin"]]]"#,
            r#"[[[["admin"]]]]"#,
        ] {
            check_requirement(&RequirementCase {
                written,
                extracted: &[],
                requests: &[(&[], false), (&["admin"], false), (&["1"], false)],
            });
        }

        // The strings beside a non-string don't become the requirement.
        for written in [
            r#"[["a", 1]]"#,
            r#"[["a", admin]]"#,
            r#"[["a", ["b"]]]"#,
            r#"[["a", [["b"]]]]"#,
        ] {
            check_requirement(&RequirementCase {
                written,
                extracted: &[],
                requests: &[
                    (&[], false),
                    (&["a"], false),
                    (&["a", "b"], false),
                    (&["a", "admin"], false),
                ],
            });
        }

        // Other alternatives still apply, and are the only way to meet the requirement.
        for written in [
            r#"[["admin"], 1]"#,
            r#"[["admin"], admin]"#,
            r#"[["admin"], {k: "v"}]"#,
            r#"[["admin"], [1]]"#,
            r#"[["admin"], [["other"]]]"#,
            r#"[1, ["admin"]]"#,
            r#"["admin", 1]"#,
        ] {
            check_requirement(&RequirementCase {
                written,
                extracted: &["admin"],
                requests: &[
                    (&[], false),
                    (&["other"], false),
                    (&["1"], false),
                    (&["admin"], true),
                ],
            });
        }
    }

    /// A requirement with no alternatives, or with an alternative that asks for nothing, is met by
    /// every request.
    #[test]
    fn empty_requirements_are_met_by_every_request() {
        for written in ["[]", "[[]]"] {
            check_requirement(&RequirementCase {
                written,
                extracted: &[],
                requests: &[(&[], true), (&["admin"], true)],
            });
        }
        check_requirement(&RequirementCase {
            written: r#"[["admin"], []]"#,
            extracted: &["admin"],
            requests: &[(&[], true), (&["admin"], true)],
        });
    }
}
