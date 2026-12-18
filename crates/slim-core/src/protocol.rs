use serde::{Deserialize, Deserializer, Serialize};

/// Autonomous operating mode with full workspace permissions.
/// Legacy serialized values (`"read_only"`, `"plan"`, `"code"`) deserialize to
/// `Auto` so existing durable session files remain readable.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatingMode {
    #[default]
    Auto,
}

impl<'de> Deserialize<'de> for OperatingMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "auto" | "read_only" | "plan" | "code" => Ok(Self::Auto),
            other => Err(serde::de::Error::unknown_variant(
                other,
                &["auto", "read_only", "plan", "code"],
            )),
        }
    }
}

impl OperatingMode {
    pub fn allows_mutation(self) -> bool {
        true
    }

    pub fn next(self) -> Self {
        Self::Auto
    }
}
