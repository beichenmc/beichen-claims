use serde::{Deserialize, Serialize};

use crate::model::ClaimFlags;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub struct ClaimsConfig {
    pub prefix: String,
    pub claim_tool: String,
    pub inspect_tool: String,
    pub initial_blocks: i64,
    pub blocks_per_hour: i64,
    pub max_accrued_blocks: i64,
    pub min_claim_width: i32,
    pub min_claim_area: i64,
    pub max_claims_per_player: usize,
    pub allowed_worlds: Vec<String>,
    pub default_flags: ClaimFlags,
    pub autosave_seconds: u32,
}

impl Default for ClaimsConfig {
    fn default() -> Self {
        Self {
            prefix: "<gold>[Claims]</gold> ".to_string(),
            claim_tool: "minecraft:golden_shovel".to_string(),
            inspect_tool: "minecraft:stick".to_string(),
            initial_blocks: 256,
            blocks_per_hour: 100,
            max_accrued_blocks: 80_000,
            min_claim_width: 5,
            min_claim_area: 25,
            max_claims_per_player: 32,
            allowed_worlds: vec![
                "minecraft:overworld".to_string(),
                "minecraft:the_nether".to_string(),
                "minecraft:the_end".to_string(),
            ],
            default_flags: ClaimFlags::default(),
            autosave_seconds: 30,
        }
    }
}

impl ClaimsConfig {
    pub fn from_yaml(text: &str) -> Result<Self, serde_yaml::Error> {
        serde_yaml::from_str(text)
    }

    pub fn to_yaml(&self) -> String {
        serde_yaml::to_string(self).unwrap_or_default()
    }

    pub fn is_world_allowed(&self, world: &str) -> bool {
        self.allowed_worlds.is_empty() || self.allowed_worlds.iter().any(|w| w == world)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_roundtrips_yaml() {
        let cfg = ClaimsConfig::default();
        let yaml = cfg.to_yaml();
        let parsed = ClaimsConfig::from_yaml(&yaml).expect("valid yaml");
        assert_eq!(cfg, parsed);
        assert!(parsed.is_world_allowed("minecraft:overworld"));
        assert!(!parsed.is_world_allowed("minecraft:custom_arena"));
    }
}
