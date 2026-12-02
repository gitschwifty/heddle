use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Developer runtimes selected by the caller's Bash policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeveloperRuntime {
    Rust,
    Python,
    Node,
    Go,
}

impl DeveloperRuntime {
    pub const DEFAULT: [Self; 4] = [Self::Rust, Self::Python, Self::Node, Self::Go];
}

/// Named, enforced Bash policies. `strict` is the eval/headless baseline;
/// `developer` retains the compatible interactive developer environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxProfile {
    Strict,
    #[default]
    Developer,
}

impl SandboxProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Developer => "developer",
        }
    }

    #[cfg_attr(not(target_os = "macos"), expect(dead_code))]
    pub(crate) fn network_open(self) -> bool {
        matches!(self, Self::Developer)
    }
}

impl std::str::FromStr for SandboxProfile {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "strict" => Ok(Self::Strict),
            "developer" => Ok(Self::Developer),
            _ => Err(()),
        }
    }
}
