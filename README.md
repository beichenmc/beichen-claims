# beichen-claims

Independent Rust/WASM land-claiming plugin for BeichenMC with GriefPrevention-compatible commands, O(1) spatial chunk indexing, playtime-accrued claim blocks, hierarchical trust levels, per-claim flags, and particle border visualization.

Target runtime: **BeichenMC `v0.3.0-mc26.4`** (`beichenmc:plugin@0.14.0` WIT / `wasm32-wasip2`).

## Features

- **Two-Corner & Chunk Claiming**: Right-click two corners with the claim tool (default `minecraft:golden_shovel`) or run `/claim` to claim the current 16x16 chunk.
- **Claim Management**: `/unclaim`, `/abandonclaim`, `/abandonallclaims`, `/claimslist`, `/subdivideclaims`, `/extendclaim <blocks>`.
- **Playtime-Accrued Claim Blocks**: Configurable initial blocks, blocks per hour, cap, and admin adjustments via `/adjustbonusclaimblocks <player> <delta>`.
- **Hierarchical Trust**: `/trust` (Build), `/accesstrust`, `/containertrust`, `/permissiontrust`, `/untrust`, `/trustlist` (supports individual players and `public`).
- **Per-Claim Flags**: `/claimflag <pvp|explosions|fire-spread|mob-griefing|public-containers> <true|false>`.
- **Admin Tools & Inspection**: `/ignoreclaims`, `/adminclaims`, and right-click with the inspect tool (default `minecraft:stick`) for claim info + particle border visualization.
- **Performance Gate**: O(1) `(world, cx, cz)` chunk index for all hot `BlockBreak`, `BlockPlace`, `PlayerInteract`, `Explode`, and `EntityDamage` events.

## Build

```bash
rustup target add wasm32-wasip2
cargo build --release -p claims --target wasm32-wasip2
```

Output component: `target/wasm32-wasip2/release/claims.wasm`

### Host Unit Tests (`claims-core`)

```bash
cargo test --target x86_64-pc-windows-gnu -p claims-core
```

## Interoperability Notice

This is an independent Rust implementation built for BeichenMC. No upstream source code is copied or bundled. Not affiliated with or endorsed by GriefPrevention, Lands, or their authors.

## License

MIT License (see `LICENSE`).
