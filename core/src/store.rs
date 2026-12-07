use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::config::ClaimsConfig;
use crate::model::{
    CardinalDir, Claim, ClaimRect, PlayerClaimAccount, Subdivision, TrustLevel,
};

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedState {
    next_id: u64,
    claims: BTreeMap<u64, Claim>,
    accounts: BTreeMap<String, PlayerClaimAccount>,
}

/// Pure-Rust claims store with an O(1) spatial chunk index `(world, cx, cz) -> Vec<claim_id>`.
#[derive(Debug, Default)]
pub struct ClaimsStore {
    next_id: u64,
    pub claims: BTreeMap<u64, Claim>,
    pub accounts: BTreeMap<String, PlayerClaimAccount>,
    /// Spatial chunk index for O(1) lookup on hot block/interact/damage events.
    chunk_index: HashMap<(String, i32, i32), Vec<u64>>,
    /// Lowercase player name -> UUID.
    name_index: BTreeMap<String, String>,
    pub dirty: bool,
}

impl ClaimsStore {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    pub fn load_yaml(&mut self, yaml: &str) -> Result<(), serde_yaml::Error> {
        let state: PersistedState = serde_yaml::from_str(yaml)?;
        self.next_id = state.next_id.max(
            state
                .claims
                .keys()
                .copied()
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        );
        self.claims = state.claims;
        self.accounts = state.accounts;
        self.rebuild_indexes();
        self.dirty = false;
        Ok(())
    }

    pub fn save_yaml(&self) -> String {
        let state = PersistedState {
            next_id: self.next_id,
            claims: self.claims.clone(),
            accounts: self.accounts.clone(),
        };
        serde_yaml::to_string(&state).unwrap_or_default()
    }

    fn rebuild_indexes(&mut self) {
        self.chunk_index.clear();
        self.name_index.clear();
        for (&id, claim) in &self.claims {
            Self::index_claim_into(&mut self.chunk_index, id, &claim.world, claim.rect);
        }
        for (uid, acc) in &self.accounts {
            if !acc.name.is_empty() {
                self.name_index
                    .insert(acc.name.to_ascii_lowercase(), uid.clone());
            }
        }
    }

    fn index_claim_into(
        index: &mut HashMap<(String, i32, i32), Vec<u64>>,
        id: u64,
        world: &str,
        rect: ClaimRect,
    ) {
        let (min_cx, max_cx, min_cz, max_cz) = rect.chunk_bounds();
        for cx in min_cx..=max_cx {
            for cz in min_cz..=max_cz {
                let bucket = index.entry((world.to_string(), cx, cz)).or_default();
                if !bucket.contains(&id) {
                    bucket.push(id);
                }
            }
        }
    }

    fn unindex_claim(&mut self, id: u64, world: &str, rect: ClaimRect) {
        let (min_cx, max_cx, min_cz, max_cz) = rect.chunk_bounds();
        for cx in min_cx..=max_cx {
            for cz in min_cz..=max_cz {
                let key = (world.to_string(), cx, cz);
                if let Some(bucket) = self.chunk_index.get_mut(&key) {
                    bucket.retain(|&cid| cid != id);
                    if bucket.is_empty() {
                        self.chunk_index.remove(&key);
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Accounts & Claim Block Accrual
    // -----------------------------------------------------------------------

    pub fn ensure_account(&mut self, uuid: &str, name: &str, cfg: &ClaimsConfig) {
        let entry = self
            .accounts
            .entry(uuid.to_string())
            .or_insert_with(|| PlayerClaimAccount {
                name: name.to_string(),
                accrued_blocks: cfg.initial_blocks,
                bonus_blocks: 0,
                playtime_seconds: 0,
            });
        if !name.is_empty() && entry.name != name {
            entry.name = name.to_string();
        }
        if !name.is_empty() {
            self.name_index
                .insert(name.to_ascii_lowercase(), uuid.to_string());
        }
    }

    pub fn resolve_uuid_by_name(&self, name: &str) -> Option<&str> {
        self.name_index
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// Accrue claim blocks based on elapsed online seconds.
    pub fn accrue_playtime(&mut self, uuid: &str, elapsed_secs: u64, cfg: &ClaimsConfig) -> i64 {
        let Some(acc) = self.accounts.get_mut(uuid) else {
            return 0;
        };
        let prev_total = acc.playtime_seconds;
        acc.playtime_seconds = acc.playtime_seconds.saturating_add(elapsed_secs);
        if cfg.blocks_per_hour <= 0 || acc.accrued_blocks >= cfg.max_accrued_blocks {
            return 0;
        }
        let prev_earned = (prev_total as i128 * i128::from(cfg.blocks_per_hour)) / 3600;
        let next_earned = (acc.playtime_seconds as i128 * i128::from(cfg.blocks_per_hour)) / 3600;
        let delta = (next_earned - prev_earned).max(0) as i64;
        if delta > 0 {
            let before = acc.accrued_blocks;
            acc.accrued_blocks = acc
                .accrued_blocks
                .saturating_add(delta)
                .min(cfg.max_accrued_blocks);
            let added = acc.accrued_blocks - before;
            if added > 0 {
                self.dirty = true;
            }
            added
        } else {
            0
        }
    }

    pub fn adjust_bonus_blocks(&mut self, uuid: &str, delta: i64) -> Result<i64, String> {
        let acc = self
            .accounts
            .get_mut(uuid)
            .ok_or_else(|| "Player account not found.".to_string())?;
        acc.bonus_blocks = acc.bonus_blocks.saturating_add(delta);
        self.dirty = true;
        Ok(acc.bonus_blocks)
    }

    pub fn used_blocks(&self, uuid: &str) -> i64 {
        self.claims
            .values()
            .filter(|c| !c.is_admin && c.owner_uuid.as_deref() == Some(uuid))
            .map(|c| c.rect.area())
            .sum()
    }

    pub fn total_blocks(&self, uuid: &str, cfg: &ClaimsConfig) -> i64 {
        self.accounts
            .get(uuid)
            .map(|a| a.accrued_blocks.saturating_add(a.bonus_blocks))
            .unwrap_or(cfg.initial_blocks)
    }

    pub fn remaining_blocks(&self, uuid: &str, cfg: &ClaimsConfig) -> i64 {
        self.total_blocks(uuid, cfg)
            .saturating_sub(self.used_blocks(uuid))
    }

    pub fn player_claims(&self, uuid: &str) -> Vec<&Claim> {
        self.claims
            .values()
            .filter(|c| !c.is_admin && c.owner_uuid.as_deref() == Some(uuid))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Spatial Lookup (O(1))
    // -----------------------------------------------------------------------

    /// O(1) lookup of the claim containing `(world, x, z)`.
    pub fn claim_at(&self, world: &str, x: i32, z: i32) -> Option<&Claim> {
        let key = (world.to_string(), x >> 4, z >> 4);
        let bucket = self.chunk_index.get(&key)?;
        for &id in bucket {
            if let Some(claim) = self.claims.get(&id) {
                if claim.rect.contains(x, z) {
                    return Some(claim);
                }
            }
        }
        None
    }

    /// Check if `rect` overlaps any existing claim in `world` (excluding optional `ignore_id`).
    pub fn find_overlap(&self, world: &str, rect: ClaimRect, ignore_id: Option<u64>) -> Option<u64> {
        let (min_cx, max_cx, min_cz, max_cz) = rect.chunk_bounds();
        for cx in min_cx..=max_cx {
            for cz in min_cz..=max_cz {
                if let Some(bucket) = self.chunk_index.get(&(world.to_string(), cx, cz)) {
                    for &id in bucket {
                        if ignore_id == Some(id) {
                            continue;
                        }
                        if let Some(existing) = self.claims.get(&id) {
                            if existing.rect.overlaps(&rect) {
                                return Some(id);
                            }
                        }
                    }
                }
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // Claim Creation, Extension, Subdivisions & Abandonment
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn create_claim(
        &mut self,
        world: &str,
        owner_uuid: Option<String>,
        owner_name: String,
        rect: ClaimRect,
        is_admin: bool,
        now_ms: i64,
        cfg: &ClaimsConfig,
    ) -> Result<u64, String> {
        if !cfg.is_world_allowed(world) {
            return Err("Claiming is not allowed in this world.".to_string());
        }
        if rect.width() < i64::from(cfg.min_claim_width)
            || rect.length() < i64::from(cfg.min_claim_width)
        {
            return Err(format!(
                "Claim must be at least {}x{} blocks.",
                cfg.min_claim_width, cfg.min_claim_width
            ));
        }
        let area = rect.area();
        if area < cfg.min_claim_area {
            return Err(format!(
                "Claim area ({area}) is below the minimum ({}).",
                cfg.min_claim_area
            ));
        }
        if self.find_overlap(world, rect, None).is_some() {
            return Err("This area overlaps an existing claim.".to_string());
        }

        if !is_admin {
            let uid = owner_uuid
                .as_deref()
                .ok_or_else(|| "Owner UUID required.".to_string())?;
            let owned = self.player_claims(uid).len();
            if owned >= cfg.max_claims_per_player {
                return Err(format!(
                    "You have reached the maximum number of claims ({}).",
                    cfg.max_claims_per_player
                ));
            }
            let remaining = self.remaining_blocks(uid, cfg);
            if area > remaining {
                return Err(format!(
                    "Not enough claim blocks! Need {area}, have {remaining} remaining."
                ));
            }
        }

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let claim = Claim {
            id,
            world: world.to_string(),
            owner_uuid,
            owner_name,
            rect,
            is_admin,
            trusts: BTreeMap::new(),
            public_trust: None,
            flags: cfg.default_flags.clone(),
            subdivisions: Vec::new(),
            created_ms: now_ms,
        };
        Self::index_claim_into(&mut self.chunk_index, id, world, rect);
        self.claims.insert(id, claim);
        self.dirty = true;
        Ok(id)
    }

    pub fn extend_claim(
        &mut self,
        claim_id: u64,
        actor_uuid: &str,
        bypass: bool,
        dir: CardinalDir,
        amount: i32,
        cfg: &ClaimsConfig,
    ) -> Result<ClaimRect, String> {
        if amount <= 0 {
            return Err("Extension amount must be positive.".to_string());
        }
        let claim = self
            .claims
            .get(&claim_id)
            .ok_or_else(|| "Claim not found.".to_string())?
            .clone();
        if !bypass && (claim.is_admin || claim.owner_uuid.as_deref() != Some(actor_uuid)) {
            return Err("You do not own this claim.".to_string());
        }
        let new_rect = claim.rect.extended(dir, amount);
        if self
            .find_overlap(&claim.world, new_rect, Some(claim_id))
            .is_some()
        {
            return Err("Extending in that direction overlaps another claim.".to_string());
        }
        let extra_blocks = new_rect.area().saturating_sub(claim.rect.area());
        if !claim.is_admin && !bypass {
            let remaining = self.remaining_blocks(actor_uuid, cfg);
            if extra_blocks > remaining {
                return Err(format!(
                    "Not enough claim blocks! Need {extra_blocks} more, have {remaining}."
                ));
            }
        }
        self.unindex_claim(claim_id, &claim.world, claim.rect);
        Self::index_claim_into(&mut self.chunk_index, claim_id, &claim.world, new_rect);
        if let Some(c) = self.claims.get_mut(&claim_id) {
            c.rect = new_rect;
        }
        self.dirty = true;
        Ok(new_rect)
    }

    pub fn create_subdivision(
        &mut self,
        parent_id: u64,
        actor_uuid: &str,
        bypass: bool,
        rect: ClaimRect,
    ) -> Result<u64, String> {
        let claim = self
            .claims
            .get_mut(&parent_id)
            .ok_or_else(|| "Parent claim not found.".to_string())?;
        if !bypass && claim.owner_uuid.as_deref() != Some(actor_uuid) {
            return Err("Only the claim owner can create subdivisions.".to_string());
        }
        if !claim.rect.contains_rect(&rect) {
            return Err("Subdivision must be completely inside the parent claim.".to_string());
        }
        if claim.subdivisions.iter().any(|s| s.rect.overlaps(&rect)) {
            return Err("Subdivision overlaps an existing subdivision.".to_string());
        }
        let sub_id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        claim.subdivisions.push(Subdivision {
            id: sub_id,
            rect,
            trusts: BTreeMap::new(),
            public_trust: None,
        });
        self.dirty = true;
        Ok(sub_id)
    }

    pub fn abandon_claim(
        &mut self,
        claim_id: u64,
        actor_uuid: &str,
        bypass: bool,
    ) -> Result<Claim, String> {
        let claim = self
            .claims
            .get(&claim_id)
            .ok_or_else(|| "Claim not found.".to_string())?
            .clone();
        if !bypass && (claim.is_admin || claim.owner_uuid.as_deref() != Some(actor_uuid)) {
            return Err("You do not own this claim.".to_string());
        }
        self.claims.remove(&claim_id);
        self.unindex_claim(claim_id, &claim.world, claim.rect);
        self.dirty = true;
        Ok(claim)
    }

    pub fn abandon_all_claims(&mut self, owner_uuid: &str) -> usize {
        let ids: Vec<(u64, String, ClaimRect)> = self
            .claims
            .values()
            .filter(|c| !c.is_admin && c.owner_uuid.as_deref() == Some(owner_uuid))
            .map(|c| (c.id, c.world.clone(), c.rect))
            .collect();
        let count = ids.len();
        for (id, world, rect) in ids {
            self.claims.remove(&id);
            self.unindex_claim(id, &world, rect);
        }
        if count > 0 {
            self.dirty = true;
        }
        count
    }

    // -----------------------------------------------------------------------
    // Trust & Flags
    // -----------------------------------------------------------------------

    pub fn effective_trust(claim: &Claim, uuid: &str, x: i32, z: i32) -> Option<TrustLevel> {
        if !claim.is_admin && claim.owner_uuid.as_deref() == Some(uuid) {
            return Some(TrustLevel::Permission);
        }
        // Check subdivision override first.
        if let Some(sub) = claim.subdivisions.iter().find(|s| s.rect.contains(x, z)) {
            let direct = sub.trusts.get(uuid).copied();
            let pub_t = sub.public_trust;
            let sub_best = match (direct, pub_t) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if sub_best.is_some() {
                return sub_best;
            }
        }
        let direct = claim.trusts.get(uuid).copied();
        let pub_t = claim.public_trust;
        match (direct, pub_t) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn has_trust(claim: &Claim, uuid: &str, x: i32, z: i32, required: TrustLevel) -> bool {
        Self::effective_trust(claim, uuid, x, z)
            .map(|lvl| lvl >= required)
            .unwrap_or(false)
    }

    pub fn set_trust(
        &mut self,
        claim_id: u64,
        actor_uuid: &str,
        bypass: bool,
        target_uuid: Option<&str>, // None => public
        level: TrustLevel,
    ) -> Result<(), String> {
        let claim = self
            .claims
            .get_mut(&claim_id)
            .ok_or_else(|| "Claim not found.".to_string())?;
        let can_manage = bypass
            || (!claim.is_admin && claim.owner_uuid.as_deref() == Some(actor_uuid))
            || claim.trusts.get(actor_uuid).copied() == Some(TrustLevel::Permission);
        if !can_manage {
            return Err("You do not have permission to manage trust in this claim.".to_string());
        }
        match target_uuid {
            Some(uid) => {
                claim.trusts.insert(uid.to_string(), level);
            }
            None => {
                claim.public_trust = Some(level);
            }
        }
        self.dirty = true;
        Ok(())
    }

    pub fn untrust(
        &mut self,
        claim_id: u64,
        actor_uuid: &str,
        bypass: bool,
        target_uuid: Option<&str>, // None => public
    ) -> Result<bool, String> {
        let claim = self
            .claims
            .get_mut(&claim_id)
            .ok_or_else(|| "Claim not found.".to_string())?;
        let can_manage = bypass
            || (!claim.is_admin && claim.owner_uuid.as_deref() == Some(actor_uuid))
            || claim.trusts.get(actor_uuid).copied() == Some(TrustLevel::Permission);
        if !can_manage {
            return Err("You do not have permission to manage trust in this claim.".to_string());
        }
        let changed = match target_uuid {
            Some(uid) => claim.trusts.remove(uid).is_some(),
            None => claim.public_trust.take().is_some(),
        };
        if changed {
            self.dirty = true;
        }
        Ok(changed)
    }

    pub fn set_flag(
        &mut self,
        claim_id: u64,
        actor_uuid: &str,
        bypass: bool,
        flag: &str,
        value: bool,
    ) -> Result<(), String> {
        let claim = self
            .claims
            .get_mut(&claim_id)
            .ok_or_else(|| "Claim not found.".to_string())?;
        if !bypass && (claim.is_admin || claim.owner_uuid.as_deref() != Some(actor_uuid)) {
            return Err("Only the claim owner can change claim flags.".to_string());
        }
        claim.flags.set_by_name(flag, value)?;
        self.dirty = true;
        Ok(())
    }
}

/// Generate perimeter `(x, z)` sample points for particle border visualization (bounded for performance).
pub fn border_sample_points(rect: ClaimRect, max_points: usize) -> Vec<(f64, f64)> {
    let perim = (rect.width() + rect.length()) * 2;
    let step = ((perim as usize) / max_points.max(16)).max(1) as i32;
    let mut pts = Vec::with_capacity(max_points.min(128));

    // Four corners always included
    let x0 = f64::from(rect.min_x) + 0.5;
    let x1 = f64::from(rect.max_x) + 0.5;
    let z0 = f64::from(rect.min_z) + 0.5;
    let z1 = f64::from(rect.max_z) + 0.5;

    let mut x = rect.min_x;
    while x <= rect.max_x {
        pts.push((f64::from(x) + 0.5, z0));
        pts.push((f64::from(x) + 0.5, z1));
        x = x.saturating_add(step);
    }
    let mut z = rect.min_z + step;
    while z < rect.max_z {
        pts.push((x0, f64::from(z) + 0.5));
        pts.push((x1, f64::from(z) + 0.5));
        z = z.saturating_add(step);
    }
    pts.truncate(max_points.max(16));
    pts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_lookup_overlap_and_abandon() {
        let cfg = ClaimsConfig::default();
        let mut store = ClaimsStore::new();
        store.ensure_account("u1", "Alice", &cfg);

        // Too small rejected
        assert!(
            store
                .create_claim(
                    "minecraft:overworld",
                    Some("u1".into()),
                    "Alice".into(),
                    ClaimRect::from_corners(0, 0, 2, 2),
                    false,
                    1000,
                    &cfg,
                )
                .is_err()
        );

        // Valid 10x10 = 100 blocks
        let id = store
            .create_claim(
                "minecraft:overworld",
                Some("u1".into()),
                "Alice".into(),
                ClaimRect::from_corners(0, 0, 9, 9),
                false,
                1000,
                &cfg,
            )
            .unwrap();
        assert_eq!(store.remaining_blocks("u1", &cfg), cfg.initial_blocks - 100);
        assert_eq!(store.claim_at("minecraft:overworld", 5, 5).unwrap().id, id);
        assert!(store.claim_at("minecraft:overworld", 10, 5).is_none());

        // Overlap rejected
        store.adjust_bonus_blocks("u1", 500).unwrap();
        assert!(
            store
                .create_claim(
                    "minecraft:overworld",
                    Some("u1".into()),
                    "Alice".into(),
                    ClaimRect::from_corners(8, 8, 15, 15),
                    false,
                    1000,
                    &cfg,
                )
                .is_err()
        );

        // Abandon frees blocks and clears spatial index
        store.abandon_claim(id, "u1", false).unwrap();
        assert!(store.claim_at("minecraft:overworld", 5, 5).is_none());
        assert_eq!(store.remaining_blocks("u1", &cfg), cfg.initial_blocks + 500);
    }

    #[test]
    fn playtime_accrual_and_cap() {
        let mut cfg = ClaimsConfig::default();
        cfg.initial_blocks = 100;
        cfg.blocks_per_hour = 120;
        cfg.max_accrued_blocks = 200;

        let mut store = ClaimsStore::new();
        store.ensure_account("u1", "Alice", &cfg);

        // 30 min => 60 blocks
        assert_eq!(store.accrue_playtime("u1", 1800, &cfg), 60);
        assert_eq!(store.total_blocks("u1", &cfg), 160);

        // Another 60 min => capped at 200 (+40)
        assert_eq!(store.accrue_playtime("u1", 3600, &cfg), 40);
        assert_eq!(store.total_blocks("u1", &cfg), 200);
    }

    #[test]
    fn extend_claim_and_subdivision_and_trust() {
        let cfg = ClaimsConfig::default();
        let mut store = ClaimsStore::new();
        store.ensure_account("u1", "Alice", &cfg);
        store.adjust_bonus_blocks("u1", 1000).unwrap();

        let id = store
            .create_claim(
                "minecraft:overworld",
                Some("u1".into()),
                "Alice".into(),
                ClaimRect::from_corners(0, 0, 9, 9),
                false,
                1000,
                &cfg,
            )
            .unwrap();

        let extended = store
            .extend_claim(id, "u1", false, CardinalDir::East, 5, &cfg)
            .unwrap();
        assert_eq!(extended.max_x, 14);
        assert_eq!(store.claim_at("minecraft:overworld", 14, 5).unwrap().id, id);

        // Subdivision inside claim
        let sub_id = store
            .create_subdivision(id, "u1", false, ClaimRect::from_corners(2, 2, 5, 5))
            .unwrap();
        assert!(sub_id > 0);
        // Overlapping subdivision rejected
        assert!(
            store
                .create_subdivision(id, "u1", false, ClaimRect::from_corners(4, 4, 7, 7))
                .is_err()
        );

        // Trust hierarchy
        store
            .set_trust(id, "u1", false, Some("u2"), TrustLevel::Container)
            .unwrap();
        let claim = store.claims.get(&id).unwrap();
        assert!(ClaimsStore::has_trust(claim, "u2", 5, 5, TrustLevel::Access));
        assert!(ClaimsStore::has_trust(claim, "u2", 5, 5, TrustLevel::Container));
        assert!(!ClaimsStore::has_trust(claim, "u2", 5, 5, TrustLevel::Build));
        assert!(ClaimsStore::has_trust(claim, "u1", 5, 5, TrustLevel::Permission));
    }

    #[test]
    fn yaml_roundtrip_rebuilds_chunk_index() {
        let cfg = ClaimsConfig::default();
        let mut store = ClaimsStore::new();
        store.ensure_account("u1", "Alice", &cfg);
        store.adjust_bonus_blocks("u1", 500).unwrap();
        let id = store
            .create_claim(
                "minecraft:overworld",
                Some("u1".into()),
                "Alice".into(),
                ClaimRect::from_chunk(3, -2),
                false,
                1000,
                &cfg,
            )
            .unwrap();

        let yaml = store.save_yaml();
        let mut loaded = ClaimsStore::new();
        loaded.load_yaml(&yaml).unwrap();
        assert_eq!(loaded.claim_at("minecraft:overworld", 50, -20).unwrap().id, id);
        assert_eq!(loaded.resolve_uuid_by_name("alice"), Some("u1"));
    }

    #[test]
    fn border_points_bounded() {
        let rect = ClaimRect::from_corners(0, 0, 500, 500);
        let pts = border_sample_points(rect, 64);
        assert!(!pts.is_empty());
        assert!(pts.len() <= 64);
    }
}
