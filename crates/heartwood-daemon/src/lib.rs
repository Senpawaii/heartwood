pub mod eval;
pub mod pipeline;
pub mod pr;
pub mod sync;

use std::path::Path;

use heartwood_core::{Seed, SeedError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LoadError {
    #[error("could not read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("{path} is not a valid seed: {message}")]
    Parse { path: String, message: String },
    #[error("seed has {} problem(s):\n{}", .0.len(), .0.iter().map(|e| format!("  - {e}")).collect::<Vec<_>>().join("\n"))]
    Invalid(Vec<SeedError>),
}

/// Reads a seed file and checks the whole contract, so a bad seed fails before any agent runs.
pub fn load_seed(path: &Path) -> Result<Seed, LoadError> {
    let shown = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|source| LoadError::Read {
        path: shown.clone(),
        source,
    })?;
    let seed: Seed = serde_json::from_str(&text).map_err(|e| LoadError::Parse {
        path: shown,
        message: e.to_string(),
    })?;
    seed.validate().map_err(LoadError::Invalid)?;
    Ok(seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(name: &str, body: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("heartwood-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let path = dir.join("seed.json");
        std::fs::write(&path, body).unwrap_or_else(|e| panic!("{e}"));
        path
    }

    const GOOD: &str = r#"{"id":"s1","goal":"g","done_when":[{"name":"t","argv":["true"]}],"repo":{"url":"https://example.com/r.git","base_ref":"main"}}"#;

    #[test]
    fn loads_a_valid_seed() {
        let seed = load_seed(&write("good", GOOD)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(seed.id, "s1");
    }

    #[test]
    fn a_missing_file_names_the_path() {
        let err = load_seed(Path::new("/nonexistent/seed.json")).unwrap_err();
        assert!(err.to_string().contains("/nonexistent/seed.json"));
    }

    #[test]
    fn malformed_json_is_a_parse_error() {
        assert!(matches!(
            load_seed(&write("bad", "{")),
            Err(LoadError::Parse { .. })
        ));
    }

    #[test]
    fn contract_violations_are_listed_one_per_line() {
        let body = GOOD.replace(
            r#""done_when":[{"name":"t","argv":["true"]}]"#,
            r#""done_when":[]"#,
        );
        let message = load_seed(&write("invalid", &body)).unwrap_err().to_string();
        assert!(
            message.contains("1 problem(s)") && message.contains("done_when is empty"),
            "{message}"
        );
    }
}
