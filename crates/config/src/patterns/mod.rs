//! Standalone typed flow documents. Existing [patterns] templates keep their
//! ordered launch semantics.
use crate::load::read_limited;
use poimen_domain::flow::{Flow, MAX_DOCUMENT_BYTES};
use std::path::Path;

pub fn load(path: &Path) -> Result<Flow, String> {
    let source = read_limited(path, MAX_DOCUMENT_BYTES as u64, None)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => Flow::from_json(source.as_bytes()),
        Some("toml") => {
            let flow: Flow = toml::from_str(&source).map_err(|e| e.message().to_string())?;
            flow.validate()?;
            Ok(flow)
        }
        _ => Err("expected a .json or .toml flow".into()),
    }
}
