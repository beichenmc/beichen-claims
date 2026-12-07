use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Hierarchical trust levels (higher levels imply all lower levels).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum TrustLevel {
    /// Buttons, levers, doors, beds, pressure plates.
    Access = 1,
    /// Containers, chests, barrels, furnaces, animals/crops.
    Container = 2,
    /// Full block placement/breaking.
    Build = 3,
    /// Manage trust for other players on this claim.
    Permission = 4,
}

impl TrustLevel {
    pub fn label(self) -> &'static str {
        match self {
            TrustLevel::Access => "Access",
            TrustLevel::Container => "Container",
            TrustLevel::Build => "Build",
            TrustLevel::Permission => "Permission",
        }
    }
}

/// Per-claim protection flags.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "kebab-case")]
pub struct ClaimFlags {
    pub pvp: bool,
    pub explosions: bool,
    pub fire_spread: bool,
    pub mob_griefing: bool,
    pub public_containers: bool,
}

impl Default for ClaimFlags {
    fn default() -> Self {
        Self {
            pvp: false,
            explosions: false,
            fire_spread: false,
            mob_griefing: false,
            public_containers: false,
        }
    }
}

impl ClaimFlags {
    pub fn set_by_name(&mut self, flag: &str, value: bool) -> Result<(), String> {
        match flag.to_ascii_lowercase().as_str() {
            "pvp" => self.pvp = value,
            "explosions" | "explosion" | "tnt" => self.explosions = value,
            "fire-spread" | "fire" => self.fire_spread = value,
            "mob-griefing" | "mobs" => self.mob_griefing = value,
            "public-containers" | "containers" => self.public_containers = value,
            _ => {
                return Err(
                    "Unknown flag. Valid flags: pvp, explosions, fire-spread, mob-griefing, public-containers."
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

/// Inclusive 2D axis-aligned rectangle `(min_x..=max_x, min_z..=max_z)`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimRect {
    pub min_x: i32,
    pub max_x: i32,
    pub min_z: i32,
    pub max_z: i32,
}

impl ClaimRect {
    pub fn from_corners(x1: i32, z1: i32, x2: i32, z2: i32) -> Self {
        Self {
            min_x: x1.min(x2),
            max_x: x1.max(x2),
            min_z: z1.min(z2),
            max_z: z1.max(z2),
        }
    }

    pub fn from_chunk(cx: i32, cz: i32) -> Self {
        let min_x = cx.saturating_mul(16);
        let min_z = cz.saturating_mul(16);
        Self {
            min_x,
            max_x: min_x.saturating_add(15),
            min_z,
            max_z: min_z.saturating_add(15),
        }
    }

    pub fn width(&self) -> i64 {
        i64::from(self.max_x) - i64::from(self.min_x) + 1
    }

    pub fn length(&self) -> i64 {
        i64::from(self.max_z) - i64::from(self.min_z) + 1
    }

    pub fn area(&self) -> i64 {
        self.width().saturating_mul(self.length())
    }

    pub fn contains(&self, x: i32, z: i32) -> bool {
        x >= self.min_x && x <= self.max_x && z >= self.min_z && z <= self.max_z
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.min_x <= other.max_x
            && self.max_x >= other.min_x
            && self.min_z <= other.max_z
            && self.max_z >= other.min_z
    }

    pub fn contains_rect(&self, inner: &Self) -> bool {
        inner.min_x >= self.min_x
            && inner.max_x <= self.max_x
            && inner.min_z >= self.min_z
            && inner.max_z <= self.max_z
    }

    /// Inclusive chunk coordinates `(min_cx, max_cx, min_cz, max_cz)`.
    pub fn chunk_bounds(&self) -> (i32, i32, i32, i32) {
        (
            self.min_x >> 4,
            self.max_x >> 4,
            self.min_z >> 4,
            self.max_z >> 4,
        )
    }

    pub fn extended(&self, dir: CardinalDir, amount: i32) -> Self {
        let mut next = *self;
        match dir {
            CardinalDir::North => next.min_z = next.min_z.saturating_sub(amount),
            CardinalDir::South => next.max_z = next.max_z.saturating_add(amount),
            CardinalDir::West => next.min_x = next.min_x.saturating_sub(amount),
            CardinalDir::East => next.max_x = next.max_x.saturating_add(amount),
        }
        next
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardinalDir {
    North,
    South,
    East,
    West,
}

impl CardinalDir {
    /// Derive cardinal direction from Minecraft yaw degrees (`0` = South, `90` = West, `180` = North, `270` = East).
    pub fn from_yaw(yaw: f32) -> Self {
        let norm = ((yaw % 360.0) + 360.0) % 360.0;
        if (45.0..135.0).contains(&norm) {
            CardinalDir::West
        } else if (135.0..225.0).contains(&norm) {
            CardinalDir::North
        } else if (225.0..315.0).contains(&norm) {
            CardinalDir::East
        } else {
            CardinalDir::South
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Subdivision {
    pub id: u64,
    pub rect: ClaimRect,
    pub trusts: BTreeMap<String, TrustLevel>,
    pub public_trust: Option<TrustLevel>,
}

impl Default for Subdivision {
    fn default() -> Self {
        Self {
            id: 0,
            rect: ClaimRect {
                min_x: 0,
                max_x: 0,
                min_z: 0,
                max_z: 0,
            },
            trusts: BTreeMap::new(),
            public_trust: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Claim {
    pub id: u64,
    pub world: String,
    pub owner_uuid: Option<String>,
    pub owner_name: String,
    pub rect: ClaimRect,
    pub is_admin: bool,
    pub trusts: BTreeMap<String, TrustLevel>,
    pub public_trust: Option<TrustLevel>,
    pub flags: ClaimFlags,
    pub subdivisions: Vec<Subdivision>,
    pub created_ms: i64,
}

impl Default for Claim {
    fn default() -> Self {
        Self {
            id: 0,
            world: "minecraft:overworld".to_string(),
            owner_uuid: None,
            owner_name: "Admin".to_string(),
            rect: ClaimRect {
                min_x: 0,
                max_x: 0,
                min_z: 0,
                max_z: 0,
            },
            is_admin: false,
            trusts: BTreeMap::new(),
            public_trust: None,
            flags: ClaimFlags::default(),
            subdivisions: Vec::new(),
            created_ms: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct PlayerClaimAccount {
    pub name: String,
    pub accrued_blocks: i64,
    pub bonus_blocks: i64,
    pub playtime_seconds: u64,
}

impl Default for PlayerClaimAccount {
    fn default() -> Self {
        Self {
            name: String::new(),
            accrued_blocks: 100,
            bonus_blocks: 0,
            playtime_seconds: 0,
        }
    }
}
