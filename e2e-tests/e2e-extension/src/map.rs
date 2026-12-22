use bson::Document;
use extension_sdk_mongodb::host;
use std::sync::OnceLock;

static PARAM: OnceLock<String> = OnceLock::new();

fn parameter(text: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_saphyr::from_str(text).map_err(|e| e.to_string())?;
    let options = value.get("extensionOptions").unwrap_or(&value);
    options
        .get("e2eExtensionParam")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing e2eExtensionParam".into())
}

unsafe fn initialize(
    _: *const extension_sdk_mongodb::sys::MongoExtensionHostPortal,
) -> Result<(), String> {
    let bytes = host::extension_options_snapshot().ok_or("missing SDK extension options")?;
    let value = parameter(std::str::from_utf8(&bytes).map_err(|e| e.to_string())?)?;
    PARAM
        .set(value)
        .map_err(|_| "duplicate initialization".into())
}
fn transform(row: &Document, args: &Document) -> Result<Document, String> {
    let mut out = row.clone();
    out.insert(
        "rustSdkE2eExtensionParam",
        PARAM.get().ok_or("missing parameter")?.clone(),
    );
    if let Some(probe) = args.get("probe") {
        out.insert("probe", probe.clone());
    }
    Ok(out)
}
fn eof(args: &Document) -> Result<Document, String> {
    transform(&Document::new(), args)
}
extension_sdk_mongodb::export_map_transform_stage!(
    "$rustSdkE2e",
    false,
    transform,
    eof,
    initialize
);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn yaml_options() {
        assert_eq!(parameter("e2eExtensionParam: custom").unwrap(), "custom")
    }
    #[test]
    fn nested_json_options() {
        assert_eq!(
            parameter(r#"{"extensionOptions":{"e2eExtensionParam":"configured"}}"#).unwrap(),
            "configured"
        )
    }
    #[test]
    fn missing_configuration_fails() {
        assert!(parameter("other: x").is_err())
    }
    #[test]
    fn blank_configuration_fails() {
        assert!(parameter("e2eExtensionParam: '   '").is_err())
    }
    #[test]
    fn wrong_type_fails() {
        assert!(parameter("e2eExtensionParam: [1]").is_err())
    }
    #[test]
    fn malformed_configuration_fails() {
        assert!(parameter("e2eExtensionParam: [").is_err())
    }
}
