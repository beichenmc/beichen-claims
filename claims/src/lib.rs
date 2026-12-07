#![deny(unsafe_code)]
//! `claims` — Independent Rust/WASM land-claiming plugin for BeichenMC.
//!
//! Features:
//! - Two-corner tool claiming (default golden shovel) + `/claim` chunk claiming
//! - `/unclaim`, `/abandonclaim`, `/abandonallclaims`, `/claimslist`, `/subdivideclaims`, `/extendclaim`
//! - Playtime-accrued claim blocks + `/adjustbonusclaimblocks`
//! - Hierarchical trust (`/trust`, `/accesstrust`, `/containertrust`, `/permissiontrust`, `/untrust`, `/trustlist`)
//! - Per-claim flags (`/claimflag pvp|explosions|fire-spread|mob-griefing|public-containers <true|false>`)
//! - Admin overrides (`/ignoreclaims`, `/adminclaims`) + particle border visualization on inspect (default stick)
//!
//! Performance gate (50+ players, 20.0 TPS):
//! - O(1) chunk-indexed spatial lookup (`(world, cx, cz) -> Vec<claim_id>`) on every hot event.
//! - Zero allocations on unclaimed blocks; explosion filtering runs in-place.
//! - Playtime accrual & dirty YAML flush run on a low-frequency 60s timer.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use beichen_plugin_bindings::Guest;
use beichen_plugin_bindings::bindings;
use beichen_plugin_bindings::bindings::beichenmc::plugin::commands::{CommandSender, SenderKind};
use beichen_plugin_bindings::bindings::beichenmc::plugin::events::{
    self, EntityRef, Event, EventKind, InteractAction,
};
use beichen_plugin_bindings::bindings::beichenmc::plugin::types::{
    ChatTarget, Priority, Vec3,
};
use beichen_plugin_bindings::bindings::beichenmc::plugin::{
    clock, inventory, log, player, scheduler, server, storage, world,
};
use claims_core::config::ClaimsConfig;
use claims_core::model::{CardinalDir, Claim, ClaimRect, TrustLevel};
use claims_core::store::{ClaimsStore, border_sample_points};
use parking_lot::Mutex;

const CONFIG_FILE: &str = "config.yml";
const DATA_FILE: &str = "claims.yml";
const ACCRUAL_PERIOD_TICKS: u32 = 1200; // 60 seconds

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShovelMode {
    Basic,
    Subdivide,
    Admin,
}

#[derive(Debug, Clone)]
struct PendingCorner {
    world: String,
    x: i32,
    z: i32,
}

#[derive(Debug, Default)]
struct Handlers {
    player_join: u32,
    player_quit: u32,
    block_break: u32,
    block_place: u32,
    player_interact: u32,
    explode: u32,
    entity_damage: u32,
}

struct Runtime {
    config: ClaimsConfig,
    store: ClaimsStore,
    handlers: Handlers,
    /// Player UUID -> first corner selected with the claim tool.
    pending_corners: HashMap<String, PendingCorner>,
    /// Player UUID -> active shovel mode (Basic / Subdivide / Admin).
    shovel_mode: HashMap<String, ShovelMode>,
    /// Admin UUIDs currently ignoring claim protections (`/ignoreclaims`).
    ignoring_claims: HashSet<String>,
    accrual_task: u32,
    last_save_ms: i64,
}

static RUNTIME: LazyLock<Mutex<Option<Runtime>>> = LazyLock::new(|| Mutex::new(None));

fn mm_json(mm: &str) -> String {
    beichen_plugin_fmt::minimessage_to_json(mm)
}

fn send_mm(target: &ChatTarget, mm: &str) {
    server::send_chat(target, &mm_json(mm));
}

fn sender_target(sender: &CommandSender) -> ChatTarget {
    match sender.kind {
        SenderKind::Player => match &sender.player {
            Some(uid) => ChatTarget::Player(uid.clone()),
            None => ChatTarget::Console,
        },
        SenderKind::Console => ChatTarget::Console,
    }
}

fn escape_mm(s: &str) -> String {
    s.replace('<', "\\<")
}

fn has_perm(sender: &CommandSender, node: &str) -> bool {
    if sender.kind == SenderKind::Console {
        return true;
    }
    let Some(uid) = sender.player.as_deref() else {
        return false;
    };
    player::has_permission(uid, &format!("claims.{node}"))
        || player::has_permission(uid, &format!("griefprevention.{node}"))
        || player::has_permission(uid, "claims.admin")
}

fn require_player<'a>(sender: &'a CommandSender, prefix: &str) -> Option<&'a str> {
    if sender.kind != SenderKind::Player {
        send_mm(
            &ChatTarget::Console,
            &format!("{prefix}<red>This command can only be used by players.</red>"),
        );
        return None;
    }
    sender.player.as_deref()
}

fn is_container_block(state: &str) -> bool {
    let base = state.split('[').next().unwrap_or(state);
    base.contains("chest")
        || base.contains("shulker_box")
        || base.contains("barrel")
        || base.contains("furnace")
        || base.contains("smoker")
        || base.contains("hopper")
        || base.contains("dispenser")
        || base.contains("dropper")
        || base.contains("brewing_stand")
        || base.contains("crafter")
        || base.contains("chiseled_bookshelf")
        || base.contains("decorated_pot")
}

fn is_access_block(state: &str) -> bool {
    let base = state.split('[').next().unwrap_or(state);
    base.contains("door")
        || base.contains("fence_gate")
        || base.contains("button")
        || base.contains("lever")
        || base.contains("pressure_plate")
        || base.contains("bed")
        || base.contains("repeater")
        || base.contains("comparator")
        || base.contains("note_block")
        || base.contains("bell")
        || base.contains("anvil")
}

fn is_hostile_mob(kind: &str) -> bool {
    let base = kind.strip_prefix("minecraft:").unwrap_or(kind);
    matches!(
        base,
        "zombie"
            | "skeleton"
            | "creeper"
            | "spider"
            | "cave_spider"
            | "enderman"
            | "witch"
            | "slime"
            | "magma_cube"
            | "blaze"
            | "ghast"
            | "wither_skeleton"
            | "pillager"
            | "vindicator"
            | "evoker"
            | "ravager"
            | "phantom"
            | "drowned"
            | "husk"
            | "stray"
            | "hoglin"
            | "piglin_brute"
            | "warden"
            | "breeze"
            | "bogged"
            | "silverfish"
            | "endermite"
            | "guardian"
            | "elder_guardian"
            | "shulker"
            | "vex"
            | "wither"
            | "ender_dragon"
    )
}

fn visualize_claim(uid: &str, claim: &Claim, y: f64) {
    let pts = border_sample_points(claim.rect, 64);
    let particle = if claim.is_admin {
        "minecraft:soul_fire_flame"
    } else {
        "minecraft:happy_villager"
    };
    let offset = Vec3 {
        x: 0.0,
        y: 0.2,
        z: 0.0,
    };
    for (x, z) in pts {
        server::spawn_particle_to(
            uid,
            &claim.world,
            Vec3 { x, y: y + 0.6, z },
            particle,
            2,
            offset,
            0.0,
            false,
        );
    }
}

impl Runtime {
    fn save_if_dirty(&mut self, force: bool) {
        if !self.store.dirty && !force {
            return;
        }
        let yaml = self.store.save_yaml();
        let _ = storage::write_file(DATA_FILE, yaml.as_bytes());
        self.store.dirty = false;
        self.last_save_ms = clock::now_millis();
    }

    fn resolve_target_uuid(&self, query: &str) -> Option<(String, String)> {
        if let Some(info) = server::get_player_info(query) {
            return Some((info.uuid, info.name));
        }
        if let Some(uid) = self.store.resolve_uuid_by_name(query) {
            let name = self
                .store
                .accounts
                .get(uid)
                .map(|a| a.name.clone())
                .unwrap_or_else(|| query.to_string());
            return Some((uid.to_string(), name));
        }
        player::offline_player(query)
    }

    fn claim_at_player(&self, uid: &str) -> Option<(u64, Claim)> {
        let loc = player::position(uid)?;
        let x = loc.pos.x.floor() as i32;
        let z = loc.pos.z.floor() as i32;
        let claim = self.store.claim_at(&loc.world, x, z)?;
        Some((claim.id, claim.clone()))
    }

    fn handle_trust_cmd(
        &mut self,
        sender: &CommandSender,
        args: &[String],
        level: TrustLevel,
    ) -> bool {
        let target = sender_target(sender);
        let prefix = self.config.prefix.clone();
        if !has_perm(sender, "trust") {
            send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
            return true;
        }
        let Some(uid) = require_player(sender, &prefix) else {
            return true;
        };
        let Some(who) = args.first() else {
            send_mm(&target, &format!("{prefix}<yellow>Usage: /trust <player|public></yellow>"));
            return true;
        };
        let Some((claim_id, _)) = self.claim_at_player(uid) else {
            send_mm(&target, &format!("{prefix}<red>Stand inside a claim first.</red>"));
            return true;
        };
        let bypass = self.ignoring_claims.contains(uid);
        let (target_uuid, display) = if who.eq_ignore_ascii_case("public") || who == "*" {
            (None, "public".to_string())
        } else {
            match self.resolve_target_uuid(who) {
                Some((u, n)) => (Some(u), n),
                None => {
                    send_mm(&target, &format!("{prefix}<red>Player not found.</red>"));
                    return true;
                }
            }
        };
        match self
            .store
            .set_trust(claim_id, uid, bypass, target_uuid.as_deref(), level)
        {
            Ok(()) => send_mm(
                &target,
                &format!(
                    "{prefix}<green>Granted <white>{}</white> trust to <white>{}</white> in claim #{claim_id}.</green>",
                    level.label(),
                    escape_mm(&display)
                ),
            ),
            Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
        }
        true
    }

    fn handle_command(&mut self, sender: &CommandSender, label: &str, args: &[String]) -> bool {
        let cmd = label.to_ascii_lowercase();
        let target = sender_target(sender);
        let prefix = self.config.prefix.clone();

        match cmd.as_str() {
            "claim" => {
                if !has_perm(sender, "claim") {
                    send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
                    return true;
                }
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let Some(loc) = player::position(uid) else {
                    return true;
                };
                let cx = (loc.pos.x.floor() as i32) >> 4;
                let cz = (loc.pos.z.floor() as i32) >> 4;
                let rect = ClaimRect::from_chunk(cx, cz);
                let is_admin = self.shovel_mode.get(uid) == Some(&ShovelMode::Admin)
                    && has_perm(sender, "adminclaims");
                let now = clock::now_millis();
                match self.store.create_claim(
                    &loc.world,
                    if is_admin { None } else { Some(uid.to_string()) },
                    if is_admin {
                        "Admin".to_string()
                    } else {
                        sender.name.clone()
                    },
                    rect,
                    is_admin,
                    now,
                    &self.config,
                ) {
                    Ok(id) => {
                        if let Some(claim) = self.store.claims.get(&id) {
                            visualize_claim(uid, claim, loc.pos.y);
                        }
                        let rem = self.store.remaining_blocks(uid, &self.config);
                        send_mm(
                            &target,
                            &format!(
                                "{prefix}<green>Claimed chunk ({cx}, {cz}) as claim <white>#{id}</white> (256 blocks). Remaining: <white>{rem}</white>.</green>"
                            ),
                        );
                    }
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            "unclaim" | "abandonclaim" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let Some((claim_id, _)) = self.claim_at_player(uid) else {
                    send_mm(&target, &format!("{prefix}<red>You are not standing in a claim.</red>"));
                    return true;
                };
                let bypass = self.ignoring_claims.contains(uid);
                match self.store.abandon_claim(claim_id, uid, bypass) {
                    Ok(c) => {
                        let rem = self.store.remaining_blocks(uid, &self.config);
                        send_mm(
                            &target,
                            &format!(
                                "{prefix}<yellow>Abandoned claim <white>#{}</white> ({} blocks freed). Remaining: <white>{rem}</white>.</yellow>",
                                c.id,
                                c.rect.area()
                            ),
                        );
                    }
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            "abandonallclaims" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let removed = self.store.abandon_all_claims(uid);
                let rem = self.store.remaining_blocks(uid, &self.config);
                send_mm(
                    &target,
                    &format!(
                        "{prefix}<yellow>Abandoned <white>{removed}</white> claim(s). Remaining blocks: <white>{rem}</white>.</yellow>"
                    ),
                );
                true
            }
            "claimslist" => {
                let (uid, name) = if let Some(other) = args.first() {
                    if !has_perm(sender, "admin") {
                        send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
                        return true;
                    }
                    match self.resolve_target_uuid(other) {
                        Some(pair) => pair,
                        None => {
                            send_mm(&target, &format!("{prefix}<red>Player not found.</red>"));
                            return true;
                        }
                    }
                } else {
                    match require_player(sender, &prefix) {
                        Some(u) => (u.to_string(), sender.name.clone()),
                        None => return true,
                    }
                };
                let total = self.store.total_blocks(&uid, &self.config);
                let used = self.store.used_blocks(&uid);
                let rem = self.store.remaining_blocks(&uid, &self.config);
                let owned = self.store.player_claims(&uid);
                let mut lines = vec![format!(
                    "{prefix}<gold>Claims for <white>{}</white></gold> <gray>(Blocks: <white>{used}</white>/{total} used, <green>{rem}</green> remaining)</gray>",
                    escape_mm(&name)
                )];
                if owned.is_empty() {
                    lines.push("<gray>- No claims.</gray>".to_string());
                } else {
                    for c in owned {
                        lines.push(format!(
                            "<gray>- #{}:</gray> <white>{}</white> ({}, {}) -> ({}, {}) <gray>[{} blocks]</gray>",
                            c.id,
                            c.world,
                            c.rect.min_x,
                            c.rect.min_z,
                            c.rect.max_x,
                            c.rect.max_z,
                            c.rect.area()
                        ));
                    }
                }
                send_mm(&target, &lines.join("\n"));
                true
            }
            "subdivideclaims" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let next = if self.shovel_mode.get(uid) == Some(&ShovelMode::Subdivide) {
                    ShovelMode::Basic
                } else {
                    ShovelMode::Subdivide
                };
                self.shovel_mode.insert(uid.to_string(), next);
                self.pending_corners.remove(uid);
                let mode_str = if next == ShovelMode::Subdivide {
                    "Subdivision"
                } else {
                    "Basic Claim"
                };
                send_mm(
                    &target,
                    &format!("{prefix}<yellow>Claim tool mode set to <white>{mode_str}</white>.</yellow>"),
                );
                true
            }
            "extendclaim" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let Some(amount) = args.first().and_then(|s| s.parse::<i32>().ok()) else {
                    send_mm(&target, &format!("{prefix}<yellow>Usage: /extendclaim <blocks></yellow>"));
                    return true;
                };
                let Some(loc) = player::position(uid) else {
                    return true;
                };
                let Some((claim_id, _)) = self.claim_at_player(uid) else {
                    send_mm(&target, &format!("{prefix}<red>Stand inside the claim you want to extend.</red>"));
                    return true;
                };
                let dir = CardinalDir::from_yaw(loc.yaw);
                let bypass = self.ignoring_claims.contains(uid);
                match self
                    .store
                    .extend_claim(claim_id, uid, bypass, dir, amount, &self.config)
                {
                    Ok(rect) => {
                        if let Some(claim) = self.store.claims.get(&claim_id) {
                            visualize_claim(uid, claim, loc.pos.y);
                        }
                        send_mm(
                            &target,
                            &format!(
                                "{prefix}<green>Extended claim #{claim_id} {dir:?} by {amount} blocks (new area: <white>{}</white>).</green>",
                                rect.area()
                            ),
                        );
                    }
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            "trust" => self.handle_trust_cmd(sender, args, TrustLevel::Build),
            "accesstrust" => self.handle_trust_cmd(sender, args, TrustLevel::Access),
            "containertrust" => self.handle_trust_cmd(sender, args, TrustLevel::Container),
            "permissiontrust" => self.handle_trust_cmd(sender, args, TrustLevel::Permission),
            "untrust" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let Some(who) = args.first() else {
                    send_mm(&target, &format!("{prefix}<yellow>Usage: /untrust <player|public></yellow>"));
                    return true;
                };
                let Some((claim_id, _)) = self.claim_at_player(uid) else {
                    send_mm(&target, &format!("{prefix}<red>Stand inside a claim first.</red>"));
                    return true;
                };
                let bypass = self.ignoring_claims.contains(uid);
                let target_uuid = if who.eq_ignore_ascii_case("public") || who == "*" {
                    None
                } else {
                    match self.resolve_target_uuid(who) {
                        Some((u, _)) => Some(u),
                        None => {
                            send_mm(&target, &format!("{prefix}<red>Player not found.</red>"));
                            return true;
                        }
                    }
                };
                match self
                    .store
                    .untrust(claim_id, uid, bypass, target_uuid.as_deref())
                {
                    Ok(true) => send_mm(
                        &target,
                        &format!("{prefix}<green>Removed trust for <white>{who}</white> in claim #{claim_id}.</green>"),
                    ),
                    Ok(false) => send_mm(
                        &target,
                        &format!("{prefix}<gray>{who} had no explicit trust in claim #{claim_id}.</gray>"),
                    ),
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            "trustlist" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let Some((_, claim)) = self.claim_at_player(uid) else {
                    send_mm(&target, &format!("{prefix}<red>Stand inside a claim first.</red>"));
                    return true;
                };
                let mut lines = vec![format!(
                    "{prefix}<gold>Trust list for claim #{} (Owner: <white>{}</white>)</gold>",
                    claim.id,
                    escape_mm(&claim.owner_name)
                )];
                if let Some(pt) = claim.public_trust {
                    lines.push(format!("<gray>- Public:</gray> <white>{}</white>", pt.label()));
                }
                if claim.trusts.is_empty() && claim.public_trust.is_none() {
                    lines.push("<gray>- No trusted players.</gray>".to_string());
                } else {
                    for (tuid, lvl) in &claim.trusts {
                        let name = self
                            .store
                            .accounts
                            .get(tuid)
                            .map(|a| a.name.clone())
                            .unwrap_or_else(|| tuid.clone());
                        lines.push(format!(
                            "<gray>- {}:</gray> <white>{}</white>",
                            escape_mm(&name),
                            lvl.label()
                        ));
                    }
                }
                send_mm(&target, &lines.join("\n"));
                true
            }
            "claimflag" => {
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                if args.len() < 2 {
                    send_mm(
                        &target,
                        &format!("{prefix}<yellow>Usage: /claimflag <pvp|explosions|fire-spread|mob-griefing|public-containers> <true|false></yellow>"),
                    );
                    return true;
                }
                let Some((claim_id, _)) = self.claim_at_player(uid) else {
                    send_mm(&target, &format!("{prefix}<red>Stand inside a claim first.</red>"));
                    return true;
                };
                let Ok(val) = args[1].parse::<bool>() else {
                    send_mm(&target, &format!("{prefix}<red>Value must be true or false.</red>"));
                    return true;
                };
                let bypass = self.ignoring_claims.contains(uid);
                match self.store.set_flag(claim_id, uid, bypass, &args[0], val) {
                    Ok(()) => send_mm(
                        &target,
                        &format!(
                            "{prefix}<green>Set flag <white>{}</white> to <white>{val}</white> on claim #{claim_id}.</green>",
                            args[0]
                        ),
                    ),
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            "ignoreclaims" => {
                if !has_perm(sender, "ignoreclaims") {
                    send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
                    return true;
                }
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let on = if self.ignoring_claims.remove(uid) {
                    false
                } else {
                    self.ignoring_claims.insert(uid.to_string());
                    true
                };
                let st = if on { "now ignoring" } else { "now respecting" };
                send_mm(&target, &format!("{prefix}<yellow>You are <white>{st}</white> claims.</yellow>"));
                true
            }
            "adminclaims" => {
                if !has_perm(sender, "adminclaims") {
                    send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
                    return true;
                }
                let Some(uid) = require_player(sender, &prefix) else {
                    return true;
                };
                let next = if self.shovel_mode.get(uid) == Some(&ShovelMode::Admin) {
                    ShovelMode::Basic
                } else {
                    ShovelMode::Admin
                };
                self.shovel_mode.insert(uid.to_string(), next);
                self.pending_corners.remove(uid);
                let label = if next == ShovelMode::Admin {
                    "Admin Claims"
                } else {
                    "Basic Claims"
                };
                send_mm(
                    &target,
                    &format!("{prefix}<yellow>Claim tool mode switched to <white>{label}</white>.</yellow>"),
                );
                true
            }
            "adjustbonusclaimblocks" => {
                if !has_perm(sender, "adjustclaimblocks") {
                    send_mm(&target, &format!("{prefix}<red>No permission.</red>"));
                    return true;
                }
                if args.len() < 2 {
                    send_mm(
                        &target,
                        &format!("{prefix}<yellow>Usage: /adjustbonusclaimblocks <player> <delta></yellow>"),
                    );
                    return true;
                }
                let Some((to_uid, to_name)) = self.resolve_target_uuid(&args[0]) else {
                    send_mm(&target, &format!("{prefix}<red>Player not found.</red>"));
                    return true;
                };
                let Ok(delta) = args[1].parse::<i64>() else {
                    send_mm(&target, &format!("{prefix}<red>Delta must be an integer.</red>"));
                    return true;
                };
                self.store.ensure_account(&to_uid, &to_name, &self.config);
                match self.store.adjust_bonus_blocks(&to_uid, delta) {
                    Ok(new_bonus) => send_mm(
                        &target,
                        &format!(
                            "{prefix}<green>Adjusted <white>{}</white>'s bonus blocks by {delta} (total bonus: <white>{new_bonus}</white>).</green>",
                            escape_mm(&to_name)
                        ),
                    ),
                    Err(e) => send_mm(&target, &format!("{prefix}<red>{e}</red>")),
                }
                true
            }
            _ => false,
        }
    }
}

fn load_config() -> ClaimsConfig {
    match storage::read_config(CONFIG_FILE) {
        Some(text) => ClaimsConfig::from_yaml(&text).unwrap_or_default(),
        None => {
            let cfg = ClaimsConfig::default();
            let _ = storage::write_file(CONFIG_FILE, cfg.to_yaml().as_bytes());
            cfg
        }
    }
}

fn load_store() -> ClaimsStore {
    let mut store = ClaimsStore::new();
    if let Some(bytes) = storage::read_file(DATA_FILE) {
        if let Ok(s) = std::str::from_utf8(&bytes) {
            let _ = store.load_yaml(s);
        }
    }
    store
}

struct ClaimsPlugin;

impl Guest for ClaimsPlugin {
    fn on_enable() {
        let config = load_config();
        let store = load_store();
        let handlers = Handlers {
            player_join: events::register(EventKind::PlayerJoin, Priority::Monitor, false),
            player_quit: events::register(EventKind::PlayerQuit, Priority::Monitor, false),
            block_break: events::register(EventKind::BlockBreak, Priority::Low, true),
            block_place: events::register(EventKind::BlockPlace, Priority::Low, true),
            player_interact: events::register(EventKind::PlayerInteract, Priority::Low, true),
            explode: events::register(EventKind::Explode, Priority::Low, true),
            entity_damage: events::register(EventKind::EntityDamage, Priority::Low, true),
        };
        let accrual_task = scheduler::run_task_timer(ACCRUAL_PERIOD_TICKS, ACCRUAL_PERIOD_TICKS);
        let claim_count = store.claims.len();
        *RUNTIME.lock() = Some(Runtime {
            config,
            store,
            handlers,
            pending_corners: HashMap::new(),
            shovel_mode: HashMap::new(),
            ignoring_claims: HashSet::new(),
            accrual_task,
            last_save_ms: clock::now_millis(),
        });
        log::log(
            log::Level::Info,
            &format!("[claims] enabled ({claim_count} claims loaded)"),
        );
    }

    fn on_disable() {
        if let Some(mut rt) = RUNTIME.lock().take() {
            scheduler::cancel_task(rt.accrual_task);
            rt.save_if_dirty(true);
        }
    }

    fn on_event(handler: u32, mut event: Event) -> Event {
        let mut guard = RUNTIME.lock();
        let Some(rt) = guard.as_mut() else {
            return event;
        };

        match &mut event {
            Event::PlayerJoin(ev) if handler == rt.handlers.player_join => {
                let name = server::get_player_info(&ev.player)
                    .map(|i| i.name)
                    .unwrap_or_else(|| ev.player.clone());
                rt.store.ensure_account(&ev.player, &name, &rt.config);
            }
            Event::PlayerQuit(ev) if handler == rt.handlers.player_quit => {
                rt.pending_corners.remove(&ev.player);
                rt.shovel_mode.remove(&ev.player);
                rt.ignoring_claims.remove(&ev.player);
            }
            Event::BlockBreak(ev) if handler == rt.handlers.block_break => {
                if rt.ignoring_claims.contains(&ev.player) {
                    return event;
                }
                let Some(w) = player::world_of(&ev.player) else {
                    return event;
                };
                if let Some(claim) = rt.store.claim_at(&w, ev.pos.x, ev.pos.z) {
                    if !ClaimsStore::has_trust(claim, &ev.player, ev.pos.x, ev.pos.z, TrustLevel::Build) {
                        ev.cancelled = true;
                        send_mm(
                            &ChatTarget::Player(ev.player.clone()),
                            &format!(
                                "{}<red>You don't have build permission in <white>{}</white>'s claim.</red>",
                                rt.config.prefix,
                                escape_mm(&claim.owner_name)
                            ),
                        );
                    }
                }
            }
            Event::BlockPlace(ev) if handler == rt.handlers.block_place => {
                if rt.ignoring_claims.contains(&ev.player) {
                    return event;
                }
                let Some(w) = player::world_of(&ev.player) else {
                    return event;
                };
                if let Some(claim) = rt.store.claim_at(&w, ev.pos.x, ev.pos.z) {
                    if !ClaimsStore::has_trust(claim, &ev.player, ev.pos.x, ev.pos.z, TrustLevel::Build) {
                        ev.cancelled = true;
                        send_mm(
                            &ChatTarget::Player(ev.player.clone()),
                            &format!(
                                "{}<red>You don't have build permission in <white>{}</white>'s claim.</red>",
                                rt.config.prefix,
                                escape_mm(&claim.owner_name)
                            ),
                        );
                    }
                }
            }
            Event::PlayerInteract(ev) if handler == rt.handlers.player_interact => {
                let Some(pos) = ev.pos else {
                    return event;
                };
                let Some(w) = player::world_of(&ev.player) else {
                    return event;
                };
                let held_name = ev
                    .item
                    .as_ref()
                    .and_then(|stack| inventory::item_name(stack));

                // Tool actions on right-click block
                if ev.action == InteractAction::RightClickBlock {
                    if held_name.as_deref() == Some(rt.config.inspect_tool.as_str()) {
                        ev.cancelled = true;
                        let py = player::position(&ev.player)
                            .map(|l| l.pos.y)
                            .unwrap_or(f64::from(pos.y) + 1.0);
                        if let Some(claim) = rt.store.claim_at(&w, pos.x, pos.z).cloned() {
                            visualize_claim(&ev.player, &claim, py);
                            send_mm(
                                &ChatTarget::Player(ev.player.clone()),
                                &format!(
                                    "{}<yellow>Claim <white>#{}</white> owned by <white>{}</white> ({}x{}, {} blocks).</yellow>",
                                    rt.config.prefix,
                                    claim.id,
                                    escape_mm(&claim.owner_name),
                                    claim.rect.width(),
                                    claim.rect.length(),
                                    claim.rect.area()
                                ),
                            );
                        } else {
                            send_mm(
                                &ChatTarget::Player(ev.player.clone()),
                                &format!("{}<gray>This block is not claimed.</gray>", rt.config.prefix),
                            );
                        }
                        return event;
                    }

                    if held_name.as_deref() == Some(rt.config.claim_tool.as_str()) {
                        ev.cancelled = true;
                        let uid = ev.player.clone();
                        let py = player::position(&uid)
                            .map(|l| l.pos.y)
                            .unwrap_or(f64::from(pos.y) + 1.0);
                        if let Some(first) = rt.pending_corners.remove(&uid) {
                            if first.world != w {
                                rt.pending_corners.insert(
                                    uid.clone(),
                                    PendingCorner {
                                        world: w,
                                        x: pos.x,
                                        z: pos.z,
                                    },
                                );
                                send_mm(
                                    &ChatTarget::Player(uid),
                                    &format!("{}<yellow>First corner set at ({}, {}).</yellow>", rt.config.prefix, pos.x, pos.z),
                                );
                                return event;
                            }
                            let rect = ClaimRect::from_corners(first.x, first.z, pos.x, pos.z);
                            let mode = rt.shovel_mode.get(&uid).copied().unwrap_or(ShovelMode::Basic);
                            if mode == ShovelMode::Subdivide {
                                if let Some(parent_id) = rt.store.claim_at(&w, first.x, first.z).map(|c| c.id) {
                                    let bypass = rt.ignoring_claims.contains(&uid);
                                    match rt.store.create_subdivision(parent_id, &uid, bypass, rect) {
                                        Ok(sub_id) => send_mm(
                                            &ChatTarget::Player(uid),
                                            &format!("{}<green>Created subdivision <white>#{sub_id}</white> inside claim #{parent_id}.</green>", rt.config.prefix),
                                        ),
                                        Err(e) => send_mm(
                                            &ChatTarget::Player(uid),
                                            &format!("{}<red>{e}</red>", rt.config.prefix),
                                        ),
                                    }
                                } else {
                                    send_mm(
                                        &ChatTarget::Player(uid),
                                        &format!("{}<red>Subdivision corners must be inside a claim.</red>", rt.config.prefix),
                                    );
                                }
                                return event;
                            }
                            let is_admin = mode == ShovelMode::Admin;
                            let name = server::get_player_info(&uid)
                                .map(|i| i.name)
                                .unwrap_or_else(|| uid.clone());
                            let now = clock::now_millis();
                            match rt.store.create_claim(
                                &w,
                                if is_admin { None } else { Some(uid.clone()) },
                                if is_admin { "Admin".to_string() } else { name },
                                rect,
                                is_admin,
                                now,
                                &rt.config,
                            ) {
                                Ok(id) => {
                                    if let Some(claim) = rt.store.claims.get(&id) {
                                        visualize_claim(&uid, claim, py);
                                    }
                                    let rem = rt.store.remaining_blocks(&uid, &rt.config);
                                    send_mm(
                                        &ChatTarget::Player(uid),
                                        &format!(
                                            "{}<green>Created claim <white>#{id}</white> ({}x{}, {} blocks). Remaining: <white>{rem}</white>.</green>",
                                            rt.config.prefix,
                                            rect.width(),
                                            rect.length(),
                                            rect.area()
                                        ),
                                    );
                                }
                                Err(e) => send_mm(
                                    &ChatTarget::Player(uid),
                                    &format!("{}<red>{e}</red>", rt.config.prefix),
                                ),
                            }
                        } else {
                            rt.pending_corners.insert(
                                uid.clone(),
                                PendingCorner {
                                    world: w,
                                    x: pos.x,
                                    z: pos.z,
                                },
                            );
                            send_mm(
                                &ChatTarget::Player(uid),
                                &format!(
                                    "{}<yellow>Corner 1 set at <white>({}, {})</white>. Right-click opposite corner to finish.</yellow>",
                                    rt.config.prefix, pos.x, pos.z
                                ),
                            );
                        }
                        return event;
                    }
                }

                // Protection check on claimed block interaction
                if rt.ignoring_claims.contains(&ev.player) {
                    return event;
                }
                if let Some(claim) = rt.store.claim_at(&w, pos.x, pos.z) {
                    let state = world::get_block(&w, pos);
                    if is_container_block(&state) {
                        if !claim.flags.public_containers
                            && !ClaimsStore::has_trust(
                                claim,
                                &ev.player,
                                pos.x,
                                pos.z,
                                TrustLevel::Container,
                            )
                        {
                            ev.cancelled = true;
                            send_mm(
                                &ChatTarget::Player(ev.player.clone()),
                                &format!(
                                    "{}<red>You don't have container trust in <white>{}</white>'s claim.</red>",
                                    rt.config.prefix,
                                    escape_mm(&claim.owner_name)
                                ),
                            );
                        }
                    } else if is_access_block(&state)
                        && !ClaimsStore::has_trust(
                            claim,
                            &ev.player,
                            pos.x,
                            pos.z,
                            TrustLevel::Access,
                        )
                    {
                        ev.cancelled = true;
                        send_mm(
                            &ChatTarget::Player(ev.player.clone()),
                            &format!(
                                "{}<red>You don't have access trust in <white>{}</white>'s claim.</red>",
                                rt.config.prefix,
                                escape_mm(&claim.owner_name)
                            ),
                        );
                    }
                }
            }
            Event::Explode(ev) if handler == rt.handlers.explode => {
                // Protect claimed blocks where explosions flag is false (overworld default when world unknown).
                let w = "minecraft:overworld";
                ev.blocks.retain(|pos| {
                    rt.store
                        .claim_at(w, pos.x, pos.z)
                        .map(|c| c.flags.explosions)
                        .unwrap_or(true)
                });
            }
            Event::EntityDamage(ev) if handler == rt.handlers.entity_damage => {
                let Some(EntityRef::Player(ref attacker_uid)) = ev.damager else {
                    return event;
                };
                if rt.ignoring_claims.contains(attacker_uid) {
                    return event;
                }
                match &ev.victim {
                    EntityRef::Player(victim_uid) => {
                        if let Some(loc) = player::position(victim_uid) {
                            let x = loc.pos.x.floor() as i32;
                            let z = loc.pos.z.floor() as i32;
                            if let Some(claim) = rt.store.claim_at(&loc.world, x, z) {
                                if !claim.flags.pvp {
                                    ev.cancelled = true;
                                }
                            }
                        }
                    }
                    EntityRef::Entity(_) => {
                        if !is_hostile_mob(&ev.entity_type) {
                            if let Some(loc) = player::position(attacker_uid) {
                                let x = loc.pos.x.floor() as i32;
                                let z = loc.pos.z.floor() as i32;
                                if let Some(claim) = rt.store.claim_at(&loc.world, x, z) {
                                    if !ClaimsStore::has_trust(
                                        claim,
                                        attacker_uid,
                                        x,
                                        z,
                                        TrustLevel::Container,
                                    ) {
                                        ev.cancelled = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }

        event
    }

    fn on_command(sender: CommandSender, label: String, args: Vec<String>) -> bool {
        let mut guard = RUNTIME.lock();
        let Some(rt) = guard.as_mut() else {
            return false;
        };
        rt.handle_command(&sender, &label, &args)
    }

    fn on_tab_complete(_sender: CommandSender, label: String, args: Vec<String>) -> Vec<String> {
        let pfx = args
            .last()
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let filter = |items: Vec<String>| -> Vec<String> {
            items
                .into_iter()
                .filter(|s| s.to_ascii_lowercase().starts_with(&pfx))
                .collect()
        };
        match label.to_ascii_lowercase().as_str() {
            "trust" | "accesstrust" | "containertrust" | "permissiontrust" | "untrust" => {
                if args.len() <= 1 {
                    let mut opts: Vec<String> = server::online_players()
                        .into_iter()
                        .map(|p| p.name)
                        .collect();
                    opts.push("public".to_string());
                    return filter(opts);
                }
                Vec::new()
            }
            "claimflag" => {
                if args.len() <= 1 {
                    return filter(
                        [
                            "pvp",
                            "explosions",
                            "fire-spread",
                            "mob-griefing",
                            "public-containers",
                        ]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                    );
                }
                if args.len() == 2 {
                    return filter(vec!["true".to_string(), "false".to_string()]);
                }
                Vec::new()
            }
            "adjustbonusclaimblocks" | "claimslist" => {
                if args.len() <= 1 {
                    return filter(
                        server::online_players()
                            .into_iter()
                            .map(|p| p.name)
                            .collect(),
                    );
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn on_task(task_id: u32) {
        let mut guard = RUNTIME.lock();
        let Some(rt) = guard.as_mut() else {
            return;
        };
        if task_id == rt.accrual_task {
            for info in server::online_players() {
                rt.store.ensure_account(&info.uuid, &info.name, &rt.config);
                rt.store.accrue_playtime(&info.uuid, 60, &rt.config);
            }
            rt.save_if_dirty(false);
        }
    }
}

bindings::export!(ClaimsPlugin with_types_in bindings);

#[allow(unsafe_code)]
mod block_physics {
    wit_bindgen::generate!({
        world: "block-physics-extension",
        pub_export_macro: true,
        export_macro_name: "export_block_physics",
        inline: r#"
            package beichenmc:block-physics@0.1.0;

            interface block-physics {
                record block-pos {
                    x: s32,
                    y: s32,
                    z: s32,
                }

                on-block-piston: func(
                    %world: string,
                    piston: block-pos,
                    direction: u8,
                    extending: bool,
                    moved-from: list<block-pos>,
                    moved-to: list<block-pos>,
                    destroyed: list<block-pos>,
                ) -> bool;

                on-block-from-to: func(
                    %world: string,
                    from-pos: block-pos,
                    to-pos: block-pos,
                    fluid: string,
                ) -> bool;

                on-block-spread: func(
                    %world: string,
                    source: block-pos,
                    target: block-pos,
                    block: string,
                ) -> bool;
            }

            world block-physics-extension {
                export block-physics;
            }
        "#,
    });

    pub use exports::beichenmc::block_physics::block_physics::{
        BlockPos, Guest as BlockPhysicsGuest,
    };
}

impl block_physics::BlockPhysicsGuest for ClaimsPlugin {
    fn on_block_piston(
        world: String,
        piston: block_physics::BlockPos,
        _direction: u8,
        _extending: bool,
        moved_from: Vec<block_physics::BlockPos>,
        moved_to: Vec<block_physics::BlockPos>,
        destroyed: Vec<block_physics::BlockPos>,
    ) -> bool {
        let guard = RUNTIME.lock();
        let Some(rt) = guard.as_ref() else {
            return false;
        };
        let piston_claim = rt.store.claim_at(&world, piston.x, piston.z).map(|c| c.id);
        for pos in moved_from.iter().chain(moved_to.iter()).chain(destroyed.iter()) {
            if let Some(target_claim) = rt.store.claim_at(&world, pos.x, pos.z)
                && piston_claim != Some(target_claim.id)
            {
                return true;
            }
        }
        false
    }

    fn on_block_from_to(
        world: String,
        from_pos: block_physics::BlockPos,
        to_pos: block_physics::BlockPos,
        _fluid: String,
    ) -> bool {
        let guard = RUNTIME.lock();
        let Some(rt) = guard.as_ref() else {
            return false;
        };
        let Some(to_claim) = rt.store.claim_at(&world, to_pos.x, to_pos.z) else {
            return false;
        };
        let from_claim = rt
            .store
            .claim_at(&world, from_pos.x, from_pos.z)
            .map(|c| c.id);
        from_claim != Some(to_claim.id)
    }

    fn on_block_spread(
        world: String,
        _source: block_physics::BlockPos,
        target: block_physics::BlockPos,
        _block: String,
    ) -> bool {
        let guard = RUNTIME.lock();
        let Some(rt) = guard.as_ref() else {
            return false;
        };
        rt.store
            .claim_at(&world, target.x, target.z)
            .is_some_and(|c| !c.flags.fire_spread)
    }
}

#[allow(unsafe_code)]
const _: () = {
    block_physics::export_block_physics!(ClaimsPlugin with_types_in block_physics);
};
