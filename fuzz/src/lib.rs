// The fuzzer won't compile on windows as of 1.63.0
#![cfg(not(windows))]
use std::fs;

use apollo_compiler::ast::Document;
use apollo_smith::DocumentBuilder;
use libfuzzer_sys::arbitrary::Result;
use libfuzzer_sys::arbitrary::Unstructured;
use log::debug;

/// This generate an arbitrary valid GraphQL operation
pub fn generate_valid_operation(
    input: &[u8],
    schema_path: &'static str,
) -> Result<(String, String)> {
    drop(env_logger::try_init());

    let contents = fs::read_to_string(schema_path).expect("cannot read file");
    let document = Document::parse(contents, schema_path).unwrap_or_else(|invalid| {
        debug!("parser errors ========== \n{}", invalid.errors);
        debug!("========================");
        panic!("cannot parse the supergraph");
    });

    let mut u = Unstructured::new(input);
    let mut gql_doc = DocumentBuilder::with_document(&mut u, document)?;
    let operation_def = gql_doc.operation_definition()?.unwrap().to_string();
    let doc = gql_doc.build()?.to_string();

    Ok((operation_def, doc))
}
