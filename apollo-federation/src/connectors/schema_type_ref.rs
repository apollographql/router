use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast::FieldDefinition;
use apollo_compiler::ast::Type;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::ExtendedType;
#[cfg(test)]
use apollo_compiler::schema::ObjectType;
use shape::Shape;

/// A [`SchemaTypeRef`] is a `Copy`able reference to a named type within a
/// [`Schema`]. Because [`SchemaTypeRef`] holds a `&'schema Schema` reference to
/// the schema in question, it can perform operations like finding all the
/// concrete types of an interface or union, which requires full-schema
/// awareness. Other reference-like types, such as [`ExtendedType`], only
/// provide access to a single element, not the rest of the schema. In fact, as
/// you can get an [`&ExtendedType`] by calling [`SchemaTypeRef::extended`], you
/// can pretty much always safely use a [`SchemaTypeRef`] where you would have
/// previously used an [`ExtendedType`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SchemaTypeRef<'schema> {
    schema: &'schema Schema,
    name: &'schema Name,
    ext: &'schema ExtendedType,
}

/// Two refs are equal when they name the same type in the same schema. A derived
/// `PartialEq` would compare the referenced `Schema` and `ExtendedType` by value,
/// making every comparison walk the whole schema.
impl PartialEq for SchemaTypeRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.schema, other.schema) && self.name == other.name
    }
}

impl Eq for SchemaTypeRef<'_> {}

/// State for [`SchemaTypeRef::shape`]: the types on the current path, which
/// become [`Shape::name`] references to break cycles, and every type's shape
/// computed so far. Reusing a computed shape (shapes are reference-counted)
/// keeps a type reachable through many fields from being rebuilt once per path,
/// which is exponential in depth. A memoized shape may carry a cycle reference
/// cut where it was first built rather than where it is reused; those
/// references resolve through `shape_lookup` like any other, and
/// `validation::expression` expands them along `$this`/`$batch` paths so
/// errors still name the full path.
#[derive(Default)]
struct ShapeWalk {
    visited: IndexSet<String>,
    memo: IndexMap<(String, bool), Shape>,
}

impl<'schema> SchemaTypeRef<'schema> {
    pub(super) fn new(schema: &'schema Schema, name: &str) -> Option<Self> {
        schema
            .types
            .get_full(name)
            .map(|(_index, name, ext)| Self { schema, name, ext })
    }

    #[cfg(test)]
    pub(super) fn from_node(
        schema: &'schema Schema,
        node: &'schema Node<ObjectType>,
    ) -> Option<Self> {
        SchemaTypeRef::new(schema, node.name.as_str())
    }

    pub(super) fn shape(&self) -> Shape {
        self.shape_with_visited(&mut ShapeWalk::default(), false)
    }

    #[allow(dead_code)]
    fn shape_with_visited(&self, walk: &mut ShapeWalk, from_abstract: bool) -> Shape {
        let type_name = self.name().to_string();
        if let Some(shape) = walk.memo.get(&(type_name.clone(), from_abstract)) {
            return shape.clone();
        }
        if walk.visited.contains(&type_name) {
            return Shape::name(&type_name, []);
        }
        walk.visited.insert(type_name.clone());

        let result = match self.extended() {
            ExtendedType::Object(o) => {
                // Generate __typename field based on context
                let typename_shape = if from_abstract {
                    // Required typename when accessed via interface/union
                    Shape::string_value(self.name().as_str(), [])
                } else {
                    // Optional typename when accessed directly
                    Shape::one(
                        [Shape::string_value(self.name().as_str(), []), Shape::none()],
                        [],
                    )
                };

                // Build fields map with __typename first
                let mut fields = Shape::empty_map();
                fields.insert("__typename".to_string(), typename_shape);

                // Add all the object's declared fields
                for (name, field) in &o.fields {
                    fields.insert(
                        name.to_string(),
                        self.shape_from_type_with_visited(&field.ty, walk),
                    );
                }

                Shape::closed_record(fields, [])
            }
            ExtendedType::Scalar(s) => match s.name.as_str() {
                "String" => Shape::string([]),
                "Int" => Shape::int([]),
                "Float" => Shape::float([]),
                "Boolean" => Shape::bool([]),
                "ID" => Shape::one([Shape::string([]), Shape::int([])], []),
                // All other custom scalars (including JSON)
                _ => Shape::unknown([]),
            },

            ExtendedType::Enum(e) => {
                // Enums are unions of their string values
                Shape::one(
                    e.values
                        .keys()
                        .map(|value| Shape::string_value(value.as_str(), [])),
                    [],
                )
            }
            ExtendedType::Interface(i) => Shape::one(
                self.schema.types.values().filter_map(|extended_type| {
                    if let ExtendedType::Object(object_type) = extended_type {
                        if object_type.implements_interfaces.contains(&i.name) {
                            SchemaTypeRef::new(self.schema, object_type.name.as_str())
                                .map(|type_ref| type_ref.shape_with_visited(walk, true))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }),
                [],
            ),
            ExtendedType::Union(u) => Shape::one(
                u.members.iter().filter_map(|member_name| {
                    SchemaTypeRef::new(self.schema, member_name.as_str())
                        .map(|type_ref| type_ref.shape_with_visited(walk, true))
                }),
                [],
            ),
            ExtendedType::InputObject(i) => Shape::closed_record(
                i.fields
                    .iter()
                    .map(|(name, field)| {
                        (
                            name.to_string(),
                            self.shape_from_type_with_visited(&field.ty, walk),
                        )
                    })
                    .collect(),
                [],
            ),
        };

        walk.visited.swap_remove(&type_name);
        walk.memo.insert((type_name, from_abstract), result.clone());
        result
    }

    /// Helper to make a shape nullable (can be null)
    fn nullable(&self, shape: Shape) -> Shape {
        Shape::one([shape, Shape::null([])], [])
    }

    fn shape_from_type_with_visited(&self, ty: &Type, walk: &mut ShapeWalk) -> Shape {
        let inner_type_name = ty.inner_named_type();
        let base_shape = if walk.visited.contains(inner_type_name.as_str()) {
            // Avoid infinite recursion for circular references
            Shape::name(inner_type_name.as_str(), [])
        } else if let Some(named_type) = SchemaTypeRef::new(self.schema, inner_type_name.as_str()) {
            named_type.shape_with_visited(walk, false)
        } else {
            Shape::name(inner_type_name.as_str(), [])
        };

        match ty {
            Type::Named(_) => self.nullable(base_shape),
            Type::NonNullNamed(_) => base_shape,
            Type::List(inner) => self.nullable(Shape::list(
                self.shape_from_type_with_visited(inner, walk),
                [],
            )),
            Type::NonNullList(inner) => {
                Shape::list(self.shape_from_type_with_visited(inner, walk), [])
            }
        }
    }

    // We don't currently have code that uses this getter method, but it
    // seems like an important core method of the SchemaTypeRef struct
    // to keep around. Using #[allow(dead_code)] rather than
    // #[expect(dead_code)] to avoid interfering with future usage.
    #[allow(dead_code)]
    pub(super) fn schema(&self) -> &'schema Schema {
        self.schema
    }

    pub(super) fn name(&self) -> &'schema Name {
        self.name
    }

    pub(super) fn extended(&self) -> &'schema ExtendedType {
        self.ext
    }

    pub(super) fn is_object(&self) -> bool {
        self.ext.is_object()
    }

    #[allow(dead_code)]
    pub(super) fn is_interface(&self) -> bool {
        self.ext.is_interface()
    }

    #[allow(dead_code)]
    pub(super) fn is_union(&self) -> bool {
        self.ext.is_union()
    }

    pub(super) fn get_fields(
        &self,
        field_name: &str,
    ) -> IndexMap<String, &'schema Node<FieldDefinition>> {
        self.schema
            .types
            .get(self.name)
            .into_iter()
            .flat_map(|ty| match ty {
                ExtendedType::Object(o) => o
                    .fields
                    .get(field_name)
                    .map(|field_def| {
                        std::iter::once((o.name.to_string(), field_def)).collect::<IndexMap<_, _>>()
                    })
                    .unwrap_or_default(),

                ExtendedType::Interface(i) => self
                    .schema
                    .implementers_map()
                    .get(i.name.as_str())
                    .map(|implementers| {
                        implementers
                            .objects
                            .iter()
                            .chain(&implementers.interfaces)
                            .filter_map(|name| SchemaTypeRef::new(self.schema, name.as_str()))
                            .flat_map(|type_ref| type_ref.get_fields(field_name))
                            .collect::<IndexMap<_, _>>()
                    })
                    // Nothing implements the interface, so only its own fields are left.
                    .unwrap_or_else(|| {
                        i.fields
                            .get(field_name)
                            .map(|field_def| (i.name.to_string(), field_def))
                            .into_iter()
                            .collect()
                    }),

                ExtendedType::Union(u) => u
                    .members
                    .iter()
                    .flat_map(|m| {
                        SchemaTypeRef::new(self.schema, m.as_str())
                            .map(|type_ref| type_ref.get_fields(field_name))
                            .unwrap_or_default()
                    })
                    .collect(),

                _ => IndexMap::default(),
            })
            .collect()
    }
}
