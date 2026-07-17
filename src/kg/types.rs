use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum KgError {
    #[error("Invalid predicate '{raw}': {reason}")]
    InvalidPredicate { raw: String, reason: String },
    #[error("Invalid timestamp '{raw}': {reason}")]
    InvalidTimestamp { raw: String, reason: String },
    #[error("Entity not found: {0}")]
    EntityNotFound(String),
    #[error("Database error: {reason}")]
    Database { reason: String },
    #[error("Invalid fact: {reason}")]
    InvalidFact { reason: String },
}

macro_rules! uuid_newtype {
    ($name:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);

        impl $name {
            pub fn new_random() -> Self {
                Self(Uuid::new_v4())
            }
            pub fn as_uuid(&self) -> Uuid {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

uuid_newtype!(EntityId);
uuid_newtype!(FactId);

/// Normalized snake_case predicate. Validated on construction and on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct PredicateName(String);

impl PredicateName {
    fn validate(s: &str) -> Result<(), KgError> {
        let mut chars = s.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase());
        let rest_ok = s
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if first_ok && rest_ok && s.len() <= 64 {
            Ok(())
        } else {
            Err(KgError::InvalidPredicate {
                raw: s.to_string(),
                reason: "must match [a-z][a-z0-9_]{0,63}".to_string(),
            })
        }
    }

    /// Normalize free text (lowercase, spaces/hyphens -> `_`) then validate.
    pub fn new(raw: impl AsRef<str>) -> Result<Self, KgError> {
        let s: String = raw
            .as_ref()
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '-' { '_' } else { c })
            .collect();
        Self::validate(&s)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PredicateName {
    type Error = KgError;
    fn try_from(value: String) -> Result<Self, KgError> {
        Self::new(value)
    }
}

impl fmt::Display for PredicateName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a fact came from. Wire-stable snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactSource {
    AgentTool,
    AutoExtract,
    Import,
}

impl FactSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AgentTool => "agent_tool",
            Self::AutoExtract => "auto_extract",
            Self::Import => "import",
        }
    }
}

/// A fact's object: another entity or a literal value (XOR, enforced by type).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactObject {
    Entity(EntityId),
    Literal(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicate_normalizes_and_validates() {
        assert_eq!(PredicateName::new("Lives In").unwrap().as_str(), "lives_in");
        assert_eq!(
            PredicateName::new("runs-model").unwrap().as_str(),
            "runs_model"
        );
        assert!(PredicateName::new("").is_err());
        assert!(PredicateName::new("9starts_with_digit").is_err());
    }

    #[test]
    fn fact_source_wire_format() {
        assert_eq!(
            serde_json::to_string(&FactSource::AutoExtract).unwrap(),
            "\"auto_extract\""
        );
    }
}
