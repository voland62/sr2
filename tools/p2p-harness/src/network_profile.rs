use serde::{Deserialize, Serialize};

/// Reproducible network condition presets defined in Phase 1.5 Task 1.5.8.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProfile {
    #[default]
    Local,
    Good,
    Normal,
    Poor,
    Extreme,
}

/// Explicit impairment injection mechanism (never silently interchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpairmentMode {
    #[default]
    None,
    /// Harness application-layer delivery scheduler (seeded delay/jitter/drop).
    App,
    /// Real Linux kernel `tc netem` on an isolated network path.
    Netem,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NetworkProfileSpec {
    pub profile: NetworkProfile,
    pub one_way_delay_ms: u32,
    pub jitter_ms: u32,
    pub loss_percent: f32,
}

impl NetworkProfile {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "good" => Ok(Self::Good),
            "normal" => Ok(Self::Normal),
            "poor" => Ok(Self::Poor),
            "extreme" => Ok(Self::Extreme),
            other => Err(format!(
                "unknown network profile '{other}' (expected: local, good, normal, poor, extreme)"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Good => "good",
            Self::Normal => "normal",
            Self::Poor => "poor",
            Self::Extreme => "extreme",
        }
    }

    pub fn spec(self) -> NetworkProfileSpec {
        match self {
            Self::Local => NetworkProfileSpec {
                profile: self,
                one_way_delay_ms: 0,
                jitter_ms: 0,
                loss_percent: 0.0,
            },
            Self::Good => NetworkProfileSpec {
                profile: self,
                one_way_delay_ms: 25,
                jitter_ms: 5,
                loss_percent: 0.0,
            },
            Self::Normal => NetworkProfileSpec {
                profile: self,
                one_way_delay_ms: 60,
                jitter_ms: 15,
                loss_percent: 0.5,
            },
            Self::Poor => NetworkProfileSpec {
                profile: self,
                one_way_delay_ms: 150,
                jitter_ms: 50,
                loss_percent: 2.0,
            },
            Self::Extreme => NetworkProfileSpec {
                profile: self,
                one_way_delay_ms: 300,
                jitter_ms: 100,
                loss_percent: 5.0,
            },
        }
    }
}

impl ImpairmentMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" => Ok(Self::None),
            "app" | "application" => Ok(Self::App),
            "netem" | "tc" | "tc-netem" => Ok(Self::Netem),
            other => Err(format!(
                "unknown impairment mode '{other}' (expected: none, app, netem)"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::App => "app",
            Self::Netem => "netem",
        }
    }
}
