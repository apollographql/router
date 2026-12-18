use std::collections::HashMap;
use std::sync::LazyLock;

use strum::IntoEnumIterator;

use crate::error::ConnectorsCode;
use crate::supergraph::HintCodeDefinition;
use crate::supergraph::HintLevel;

#[derive(Clone, Debug)]
pub enum HintCode {
    /// A warning raised by the connectors (`@source`/`@connect`) subgraph validations.
    ConnectorsHint(ConnectorsCode),
    InconsistentButCompatibleFieldType,
    InconsistentButCompatibleArgumentType,
    InconsistentDefaultValuePresence,
    InconsistentEntity,
    InconsistentObjectValueTypeField,
    InconsistentInterfaceValueTypeField,
    InconsistentInputObjectField,
    InconsistentOneOfInputObject,
    InconsistentUnionMember,
    InconsistentEnumValueForInputEnum,
    InconsistentEnumValueForOutputEnum,
    InconsistentTypeSystemDirectiveRepeatable,
    InconsistentTypeSystemDirectiveLocations,
    InconsistentExecutableDirectivePresence,
    NoExecutableDirectiveLocationsIntersection,
    InconsistentExecutableDirectiveRepeatable,
    InconsistentExecutableDirectiveLocations,
    InconsistentDescription,
    InconsistentArgumentPresence,
    FromSubgraphDoesNotExist,
    OverriddenFieldCanBeRemoved,
    OverrideDirectiveCanBeRemoved,
    OverrideMigrationInProgress,
    UnusedEnumType,
    InconsistentNonRepeatableDirectiveArguments,
    MergedNonRepeatableDirectiveArguments,
    DirectiveCompositionInfo,
    DirectiveCompositionWarn,
    InconsistentRuntimeTypesForShareableReturn,
    ImplicitlyUpgradedFederationVersion,
    ContextualArgumentNotContextualInAllSubgraphs,
    InterfaceKeyMissingImplementationType,
    LookupReturnsNonNullableType,
    ImplicitlyCoercedAccessControlArgument,
    IgnoredFederationDirectiveRedefinition,
}

impl HintCode {
    pub fn definition(&self) -> &'static HintCodeDefinition {
        match self {
            HintCode::ConnectorsHint(code) => connectors_hint_definition(*code),
            HintCode::InconsistentButCompatibleFieldType => &INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE,
            HintCode::InconsistentButCompatibleArgumentType => {
                &INCONSISTENT_BUT_COMPATIBLE_ARGUMENT_TYPE
            }
            HintCode::InconsistentDefaultValuePresence => &INCONSISTENT_DEFAULT_VALUE_PRESENCE,
            HintCode::InconsistentEntity => &INCONSISTENT_ENTITY,
            HintCode::InconsistentObjectValueTypeField => &INCONSISTENT_OBJECT_VALUE_TYPE_FIELD,
            HintCode::InconsistentInterfaceValueTypeField => {
                &INCONSISTENT_INTERFACE_VALUE_TYPE_FIELD
            }
            HintCode::InconsistentInputObjectField => &INCONSISTENT_INPUT_OBJECT_FIELD,
            HintCode::InconsistentOneOfInputObject => &INCONSISTENT_ONE_OF_INPUT_OBJECT,
            HintCode::InconsistentUnionMember => &INCONSISTENT_UNION_MEMBER,
            HintCode::InconsistentEnumValueForInputEnum => &INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM,
            HintCode::InconsistentEnumValueForOutputEnum => {
                &INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM
            }
            HintCode::InconsistentTypeSystemDirectiveRepeatable => {
                &INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_REPEATABLE
            }
            HintCode::InconsistentTypeSystemDirectiveLocations => {
                &INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_LOCATIONS
            }
            HintCode::InconsistentExecutableDirectivePresence => {
                &INCONSISTENT_EXECUTABLE_DIRECTIVE_PRESENCE
            }
            HintCode::NoExecutableDirectiveLocationsIntersection => {
                &NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION
            }
            HintCode::InconsistentExecutableDirectiveRepeatable => {
                &INCONSISTENT_EXECUTABLE_DIRECTIVE_REPEATABLE
            }
            HintCode::InconsistentExecutableDirectiveLocations => {
                &INCONSISTENT_EXECUTABLE_DIRECTIVE_LOCATIONS
            }
            HintCode::InconsistentDescription => &INCONSISTENT_DESCRIPTION,
            HintCode::InconsistentArgumentPresence => &INCONSISTENT_ARGUMENT_PRESENCE,
            HintCode::FromSubgraphDoesNotExist => &FROM_SUBGRAPH_DOES_NOT_EXIST,
            HintCode::OverriddenFieldCanBeRemoved => &OVERRIDDEN_FIELD_CAN_BE_REMOVED,
            HintCode::OverrideDirectiveCanBeRemoved => &OVERRIDE_DIRECTIVE_CAN_BE_REMOVED,
            HintCode::OverrideMigrationInProgress => &OVERRIDE_MIGRATION_IN_PROGRESS,
            HintCode::UnusedEnumType => &UNUSED_ENUM_TYPE,
            HintCode::InconsistentNonRepeatableDirectiveArguments => {
                &INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS
            }
            HintCode::MergedNonRepeatableDirectiveArguments => {
                &MERGED_NON_REPEATABLE_DIRECTIVE_ARGUMENTS
            }
            HintCode::DirectiveCompositionInfo => &DIRECTIVE_COMPOSITION_INFO,
            HintCode::DirectiveCompositionWarn => &DIRECTIVE_COMPOSITION_WARN,
            HintCode::InconsistentRuntimeTypesForShareableReturn => {
                &INCONSISTENT_RUNTIME_TYPES_FOR_SHAREABLE_RETURN
            }
            HintCode::ImplicitlyUpgradedFederationVersion => {
                &IMPLICITLY_UPGRADED_FEDERATION_VERSION
            }
            HintCode::ContextualArgumentNotContextualInAllSubgraphs => {
                &CONTEXTUAL_ARGUMENT_NOT_CONTEXTUAL_IN_ALL_SUBGRAPHS
            }
            HintCode::InterfaceKeyMissingImplementationType => {
                &INTERFACE_KEY_MISSING_IMPLEMENTATION_TYPE
            }
            HintCode::LookupReturnsNonNullableType => &LOOKUP_RETURNS_NON_NULLABLE_TYPE,
            HintCode::ImplicitlyCoercedAccessControlArgument => {
                &IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT
            }
            HintCode::IgnoredFederationDirectiveRedefinition => {
                &IGNORED_FEDERATION_DIRECTIVE_REDEFINITION
            }
        }
    }

    pub fn code(&self) -> &str {
        self.definition().code()
    }
}

/// Like the connectors error codes, connectors warnings reuse the connectors code enum rather than
/// duplicating a [`HintCode`] variant per code.
static CONNECTORS_HINT_DEFINITIONS: LazyLock<HashMap<ConnectorsCode, HintCodeDefinition>> =
    LazyLock::new(|| {
        ConnectorsCode::iter()
            .map(|code| {
                let definition = HintCodeDefinition::new(
                    <&'static str>::from(code),
                    HintLevel::Warn,
                    "A connectors (`@source`/`@connect`) validation warning.",
                );
                (code, definition)
            })
            .collect()
    });

static UNKNOWN_CONNECTORS_HINT: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "UNKNOWN_CONNECTORS_WARNING",
        HintLevel::Warn,
        "A connectors (`@source`/`@connect`) validation warning with an unknown code.",
    )
});

fn connectors_hint_definition(code: ConnectorsCode) -> &'static HintCodeDefinition {
    CONNECTORS_HINT_DEFINITIONS
        .get(&code)
        .unwrap_or(&UNKNOWN_CONNECTORS_HINT)
}

pub(crate) static LOOKUP_RETURNS_NON_NULLABLE_TYPE: LazyLock<HintCodeDefinition> = LazyLock::new(
    || {
        HintCodeDefinition::new(
            "LOOKUP_RETURNS_NON_NULLABLE_TYPE",
            HintLevel::Warn,
            "A `@lookup` field returns a non-nullable type; lookups should return nullable types so a missing entity resolves to null",
        )
    },
);

pub(crate) static INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_BUT_COMPATIBLE_FIELD_TYPE",
            HintLevel::Info,
            "Field has inconsistent but compatible type across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_BUT_COMPATIBLE_ARGUMENT_TYPE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_BUT_COMPATIBLE_ARGUMENT_TYPE",
            HintLevel::Info,
            "Argument has inconsistent but compatible type across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_DEFAULT_VALUE_PRESENCE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_DEFAULT_VALUE_PRESENCE",
            HintLevel::Warn,
            "Default value presence is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_ENTITY: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "INCONSISTENT_ENTITY",
        HintLevel::Info,
        "Entity definition is inconsistent across subgraphs",
    )
});

pub(crate) static INCONSISTENT_OBJECT_VALUE_TYPE_FIELD: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_OBJECT_VALUE_TYPE_FIELD",
            HintLevel::Debug,
            "Object value type field is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_INTERFACE_VALUE_TYPE_FIELD: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_INTERFACE_VALUE_TYPE_FIELD",
            HintLevel::Debug,
            "Interface value type field is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_INPUT_OBJECT_FIELD: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_INPUT_OBJECT_FIELD",
            HintLevel::Warn,
            "Input object field is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_ONE_OF_INPUT_OBJECT: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_ONE_OF_INPUT_OBJECT",
            HintLevel::Warn,
            "Input object type is marked @oneOf in some but not all subgraphs",
        )
    });

pub(crate) static INCONSISTENT_UNION_MEMBER: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "INCONSISTENT_UNION_MEMBER",
        HintLevel::Debug,
        "Union member is inconsistent across subgraphs",
    )
});

pub(crate) static INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_ENUM_VALUE_FOR_INPUT_ENUM",
            HintLevel::Warn,
            "Enum value for input enum is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_ENUM_VALUE_FOR_OUTPUT_ENUM",
            HintLevel::Debug,
            "Enum value for output enum is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_REPEATABLE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_REPEATABLE",
            HintLevel::Debug,
            "Type system directive repeatable property is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_LOCATIONS: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_TYPE_SYSTEM_DIRECTIVE_LOCATIONS",
            HintLevel::Debug,
            "Type system directive locations are inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_EXECUTABLE_DIRECTIVE_PRESENCE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_PRESENCE",
            HintLevel::Warn,
            "Executable directive presence is inconsistent across subgraphs",
        )
    });

pub(crate) static NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "NO_EXECUTABLE_DIRECTIVE_LOCATIONS_INTERSECTION",
            HintLevel::Warn,
            "No intersection between executable directive locations across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_EXECUTABLE_DIRECTIVE_REPEATABLE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_REPEATABLE",
            HintLevel::Warn,
            "Executable directive repeatable property is inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_EXECUTABLE_DIRECTIVE_LOCATIONS: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_EXECUTABLE_DIRECTIVE_LOCATIONS",
            HintLevel::Warn,
            "Executable directive locations are inconsistent across subgraphs",
        )
    });

pub(crate) static INCONSISTENT_DESCRIPTION: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "INCONSISTENT_DESCRIPTION",
        HintLevel::Warn,
        "Description is inconsistent across subgraphs",
    )
});

pub(crate) static INCONSISTENT_ARGUMENT_PRESENCE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_ARGUMENT_PRESENCE",
            HintLevel::Warn,
            "Argument presence is inconsistent across subgraphs",
        )
    });

pub(crate) static FROM_SUBGRAPH_DOES_NOT_EXIST: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "FROM_SUBGRAPH_DOES_NOT_EXIST",
            HintLevel::Warn,
            "From subgraph does not exist",
        )
    });

pub(crate) static OVERRIDDEN_FIELD_CAN_BE_REMOVED: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "OVERRIDDEN_FIELD_CAN_BE_REMOVED",
            HintLevel::Info,
            "Overridden field can be removed",
        )
    });

pub(crate) static OVERRIDE_DIRECTIVE_CAN_BE_REMOVED: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "OVERRIDE_DIRECTIVE_CAN_BE_REMOVED",
            HintLevel::Info,
            "Override directive can be removed",
        )
    });

pub(crate) static OVERRIDE_MIGRATION_IN_PROGRESS: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "OVERRIDE_MIGRATION_IN_PROGRESS",
            HintLevel::Info,
            "Override migration is in progress",
        )
    });

pub(crate) static UNUSED_ENUM_TYPE: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new("UNUSED_ENUM_TYPE", HintLevel::Debug, "Enum type is unused")
});

pub(crate) static INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            HintLevel::Warn,
            "Non-repeatable directive arguments are inconsistent across subgraphs",
        )
    });

pub(crate) static MERGED_NON_REPEATABLE_DIRECTIVE_ARGUMENTS: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "MERGED_NON_REPEATABLE_DIRECTIVE_ARGUMENTS",
            HintLevel::Info,
            "Non-repeatable directive arguments have been merged",
        )
    });

pub(crate) static DIRECTIVE_COMPOSITION_INFO: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "DIRECTIVE_COMPOSITION_INFO",
        HintLevel::Info,
        "Directive composition information",
    )
});

pub(crate) static DIRECTIVE_COMPOSITION_WARN: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "DIRECTIVE_COMPOSITION_WARN",
        HintLevel::Warn,
        "Directive composition warning",
    )
});

pub(crate) static INCONSISTENT_RUNTIME_TYPES_FOR_SHAREABLE_RETURN: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INCONSISTENT_RUNTIME_TYPES_FOR_SHAREABLE_RETURN",
            HintLevel::Warn,
            "Runtime types for shareable return are inconsistent across subgraphs",
        )
    });

pub(crate) static IMPLICITLY_UPGRADED_FEDERATION_VERSION: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "IMPLICITLY_UPGRADED_FEDERATION_VERSION",
            HintLevel::Info,
            "Federation version has been implicitly upgraded",
        )
    });

pub(crate) static CONTEXTUAL_ARGUMENT_NOT_CONTEXTUAL_IN_ALL_SUBGRAPHS: LazyLock<
    HintCodeDefinition,
> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "CONTEXTUAL_ARGUMENT_NOT_CONTEXTUAL_IN_ALL_SUBGRAPHS",
        HintLevel::Info,
        "Contextual argument is not contextual in all subgraphs",
    )
});

pub(crate) static INTERFACE_KEY_MISSING_IMPLEMENTATION_TYPE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "INTERFACE_KEY_MISSING_IMPLEMENTATION_TYPE",
            HintLevel::Warn,
            "Interface key missing implementation type",
        )
    });

pub(crate) static IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "IMPLICITLY_COERCED_ACCESS_CONTROL_ARGUMENT",
            HintLevel::Warn,
            "An access control directive argument is not a list of lists and has been coerced into one",
        )
    });

pub(crate) static IGNORED_FEDERATION_DIRECTIVE_REDEFINITION: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "IGNORED_FEDERATION_DIRECTIVE_REDEFINITION",
            HintLevel::Warn,
            "A subgraph defines a directive with the name of a federation directive without importing it, and its definition does not match the federation one, so its applications are not part of the supergraph",
        )
    });

pub(crate) static DEPRECATED_REASON_NULL: LazyLock<HintCodeDefinition> = LazyLock::new(|| {
    HintCodeDefinition::new(
        "DEPRECATED_REASON_NULL",
        HintLevel::Warn,
        "`@deprecated(reason: null)` is invalid in the 2025 GraphQL spec; `reason: null` stripped for Router 3 compatibility",
    )
});

pub(crate) static DEPRECATED_IMPLEMENTING_FIELD_WITHOUT_INTERFACE: LazyLock<HintCodeDefinition> =
    LazyLock::new(|| {
        HintCodeDefinition::new(
            "DEPRECATED_IMPLEMENTING_FIELD_WITHOUT_INTERFACE",
            HintLevel::Warn,
            "Implementing field is `@deprecated` but interface field is not; invalid in the 2025 GraphQL spec",
        )
    });
