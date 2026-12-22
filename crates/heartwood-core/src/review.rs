use serde::{Deserialize, Deserializer, Serialize};

/// One problem a verifier says a change has. Read leniently, because a model wrote it: an odd line
/// number must not cost us the finding.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    #[serde(default, deserialize_with = "text")]
    pub file: String,
    #[serde(default, deserialize_with = "line")]
    pub line: Option<u32>,
    #[serde(default, deserialize_with = "text")]
    pub summary: String,
    /// The input or state, and what goes wrong with it.
    #[serde(default, deserialize_with = "text")]
    pub scenario: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Fail,
    /// The verifier could not tell, or did not answer in a usable way. Never counts as a pass.
    Inconclusive,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Inconclusive => "inconclusive",
        }
    }
}

fn text<'de, D: Deserializer<'de>>(from: D) -> Result<String, D::Error> {
    Ok(match serde_json::Value::deserialize(from)? {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    })
}

/// The first number in it: `12`, `"12"` or `"12-15"`.
fn line<'de, D: Deserializer<'de>>(from: D) -> Result<Option<u32>, D::Error> {
    let text = text(from)?;
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    Ok(digits.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finding_with_odd_fields_is_still_read() {
        let read = |text: &str| serde_json::from_str::<Finding>(text).unwrap();
        assert_eq!(read(r#"{"summary":"s","line":"10-12"}"#).line, Some(10));
        let odd = read(r#"{"summary":"s","file":null,"line":null,"scenario":["a"]}"#);
        assert_eq!((odd.file.as_str(), odd.line), ("", None));
        let finding = read(r#"{"summary":"s","file":"a","line":3,"scenario":"x"}"#);
        let again = read(&serde_json::to_string(&finding).unwrap());
        assert_eq!(finding, again);
    }
}
