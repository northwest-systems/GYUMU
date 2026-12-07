use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

use crate::core::error::{GyumuError, Result};

fn validate_slug(value: &str, label: &str) -> Result<()> {
    if value.is_empty() || value.len() > 64 {
        return Err(GyumuError::InvalidArgument(format!(
            "{label} must be 1..=64 chars"
        )));
    }
    if !value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(GyumuError::InvalidArgument(format!(
            "{label} contains invalid characters: {value}"
        )));
    }
    Ok(())
}

pub(crate) fn validate_path_element(value: &str, label: &str) -> Result<()> {
    validate_slug(value, label)?;
    let upper = value.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
        })
    {
        return Err(GyumuError::InvalidArgument(format!(
            "{label} is a reserved path name"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IndividualId(String);

impl IndividualId {
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        validate_slug(&s, "individual_id")?;
        Ok(Self(s))
    }

    pub fn from_seq(prefix: &str, seq: u32) -> Self {
        Self(format!("{prefix}-{seq:03}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IndividualId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProfileId(String);

impl ProfileId {
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        validate_slug(&s, "profile_id")?;
        Ok(Self(s))
    }

    pub fn default_profile() -> Self {
        Self("default".to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OperationId(String);

impl OperationId {
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        if s.is_empty() || s.len() > 128 {
            return Err(GyumuError::InvalidArgument(
                "operation_id must be 1..=128 chars".to_string(),
            ));
        }
        Ok(Self(s))
    }

    pub fn generate(prefix: &str) -> Self {
        let short = Uuid::new_v4().simple().to_string();
        Self(format!("{prefix}-{}", &short[..12]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkScopeId(String);

impl WorkScopeId {
    pub fn parse(raw: impl Into<String>) -> Result<Self> {
        let s = raw.into();
        validate_slug(&s, "work_scope")?;
        Ok(Self(s))
    }

    pub fn generate() -> Self {
        let short = Uuid::new_v4().simple().to_string();
        Self(format!("scope-{}", &short[..8]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkScopeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageId(String);

impl MessageId {
    pub fn generate() -> Self {
        let short = Uuid::new_v4().simple().to_string();
        Self(format!("msg-{}", &short[..12]))
    }

    pub fn from_raw(raw: String) -> Self {
        Self(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
