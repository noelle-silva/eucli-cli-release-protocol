//! Eucli CLI channel catalog rules (`eucli-cli-release/catalog.json`).
//!
//! Validates the catalog document shape used by offline `verify --catalog`
//! and constructs the standardized catalog entry template passed to
//! `eucli-release publish --entry`. Placeholders (`{{id}}`, `{{version}}`,
//! `{{tag}}`, `{{generatedAt}}`, `{{assets}}`) are expanded by `eucli-release`
//! once the GitHub Release assets exist.

use serde_json::{json, Map, Value};

use crate::error::{CliReleaseError, Result};
use crate::manifest::ManifestFacts;

/// Assert that `catalog` is a valid `eucli-cli` catalog document (`{ "tools": [...] }`).
pub fn assert_cli_catalog_shape(catalog: &Value) -> Result<()> {
    let object = catalog
        .as_object()
        .ok_or_else(|| CliReleaseError::Catalog("catalog 必须是 JSON 对象".to_string()))?;
    if !object.get("tools").is_some_and(Value::is_array) {
        return Err(CliReleaseError::Catalog(
            "catalog.tools 必须是数组".to_string(),
        ));
    }
    Ok(())
}

/// Build the standardized `eucli-cli` catalog entry template for `eucli-release publish`.
pub fn build_cli_catalog_entry(manifest: &ManifestFacts) -> Value {
    let mut entry = Map::new();
    entry.insert("id".to_string(), json!("{{id}}"));
    entry.insert(
        "name".to_string(),
        json!(format!("{} v{{{{version}}}}", manifest.name)),
    );
    entry.insert("version".to_string(), json!("{{version}}"));
    entry.insert("tag".to_string(), json!("{{tag}}"));
    entry.insert("description".to_string(), json!(manifest.description));
    entry.insert("updatedAt".to_string(), json!("{{generatedAt}}"));
    entry.insert("assets".to_string(), json!("{{assets}}"));
    Value::Object(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::parse_manifest_facts;

    #[test]
    fn accepts_valid_cli_catalog_shape_and_rejects_malformed() {
        assert!(assert_cli_catalog_shape(&json!({
            "generatedAt": "2026-12-05T00:00:00.000Z",
            "tools": []
        }))
        .is_ok());

        assert!(assert_cli_catalog_shape(&json!([]))
            .unwrap_err()
            .to_string()
            .contains("JSON 对象"));
        assert!(assert_cli_catalog_shape(&json!({ "apps": [] }))
            .unwrap_err()
            .to_string()
            .contains("tools 必须是数组"));
    }

    #[test]
    fn builds_standardized_entry_template_with_eucli_release_placeholders() {
        let facts = parse_manifest_facts(&json!({
            "id": "eucli-cf",
            "name": "eucli-cf",
            "description": "Code factory CLI",
            "versionSource": "release.json",
            "package": { "windowsExecutable": "eucli-cf.exe" }
        }))
        .unwrap();

        let entry = build_cli_catalog_entry(&facts);
        assert_eq!(
            entry,
            json!({
                "id": "{{id}}",
                "name": "eucli-cf v{{version}}",
                "version": "{{version}}",
                "tag": "{{tag}}",
                "description": "Code factory CLI",
                "updatedAt": "{{generatedAt}}",
                "assets": "{{assets}}"
            })
        );
    }
}
