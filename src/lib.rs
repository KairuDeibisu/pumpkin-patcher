//! Patcher: small in-game fixes for server bugs.
//!
//! `/patch beds` resets the `occupied` flag on every bed within RADIUS blocks of
//! the player, for beds left stuck as "occupied" after a sleeper vanished.
//! `/patch player sync` re-sends every player's position to the clients.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use pumpkin_plugin_api::{
    Context, Player, Plugin, PluginMetadata, Server,
    command::{Command, CommandError, CommandNode, CommandSender, ConsumedArgs},
    commands::CommandHandler,
    common::BlockPos,
    host::world::BlockFlags,
    permission::{Permission, PermissionDefault},
    scheduler,
    text::TextComponent,
    uuid,
};

const PUBLIC: &str = "patcher:command.patch";
const RADIUS: i32 = 128;

// Every bed block (all colours, plus straw_bed) is one contiguous run of state ids
// in this data version. Each bed has 16 states laid out as
// facing(4) x occupied(true, false) x part(head, foot), so bit 1 of the offset
// is clear when occupied=true, and +2 gives the same state with occupied=false.
// Checked against assets/blocks.json for the deployed server build.
const BED_FIRST: u16 = 2030;
const BED_LAST: u16 = 2301;

fn occupied_bed(id: u16) -> bool {
    (BED_FIRST..=BED_LAST).contains(&id) && (id - BED_FIRST) & 0b10 == 0
}

fn running() -> &'static Mutex<HashSet<String>> {
    static RUNNING: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

fn msg(player: &Player, text: &str) {
    player.send_system_message(TextComponent::text(text), false);
}

/// One scan, advanced one chunk column per tick so a 128-block radius never
/// stalls the server.
struct Job {
    player: String,
    dimension: String,
    center: (i32, i32),
    y: (i32, i32),
    columns: Vec<(i32, i32)>,
    next: usize,
    fixed: u32,
}

impl Job {
    fn finish(self, server: &Server, text: &str) {
        running().lock().unwrap().remove(&self.player);
        if let Some(player) = uuid::parse(&self.player).and_then(|id| server.get_player_by_uuid(id)) {
            msg(&player, text);
        }
    }
}

fn schedule(job: Job) {
    scheduler::schedule_delayed_task(1, move |server| async move { step(server, job).await });
}

async fn step(server: Server, mut job: Job) {
    let Some(player) = uuid::parse(&job.player).and_then(|id| server.get_player_by_uuid(id)) else {
        running().lock().unwrap().remove(&job.player);
        return;
    };
    let world = player.get_world();
    if world.get_dimension() != job.dimension {
        let text = format!("[Patch] Stopped: you changed dimension. Reset {} bed blocks before that.", job.fixed);
        job.finish(&server, &text);
        return;
    }
    if let Some(&(cx, cz)) = job.columns.get(job.next) {
        job.next += 1;
        // Only chunks that are already loaded; never load or generate terrain.
        if let Some(chunk) = world.get_chunk(cx, cz) {
            let mut found = Vec::new();
            for lx in 0..16 {
                let x = cx * 16 + lx;
                if (x - job.center.0).abs() > RADIUS {
                    continue;
                }
                for lz in 0..16 {
                    let z = cz * 16 + lz;
                    if (z - job.center.1).abs() > RADIUS {
                        continue;
                    }
                    for y in job.y.0..=job.y.1 {
                        let id = chunk.get_block_state_id(BlockPos { x: lx, y, z: lz });
                        if occupied_bed(id) {
                            found.push((BlockPos { x, y, z }, id));
                        }
                    }
                }
            }
            for (pos, id) in found {
                world.set_block_state(pos, id + 2, BlockFlags::NOTIFY_LISTENERS).await;
                job.fixed += 1;
            }
        }
        schedule(job);
        return;
    }
    let text = match job.fixed {
        0 => format!("[Patch] No occupied beds within {RADIUS} blocks."),
        1 => "[Patch] Reset 1 bed block to unoccupied.".to_owned(),
        n => format!("[Patch] Reset {n} bed blocks to unoccupied (each bed is 2 blocks)."),
    };
    job.finish(&server, &text);
}

struct PatchBeds;
impl CommandHandler for PatchBeds {
    async fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let player = sender.as_player().ok_or_else(|| {
            CommandError::CommandFailed(TextComponent::text("This command requires a player."))
        })?;
        let id = uuid::to_string(player.get_id());
        if !running().lock().unwrap().insert(id.clone()) {
            return Err(CommandError::CommandFailed(TextComponent::text(
                "Your last /patch beds is still running.",
            )));
        }
        let world = player.get_world();
        let (px, py, pz) = player.get_position();
        let (x, y, z) = (px.floor() as i32, py.floor() as i32, pz.floor() as i32);
        let min_y = world.get_min_y();
        let max_y = min_y + world.get_height() as i32 - 1;
        let y_range = ((y - RADIUS).max(min_y), (y + RADIUS).min(max_y));
        let mut columns = Vec::new();
        let (c0x, c1x) = ((x - RADIUS).div_euclid(16), (x + RADIUS).div_euclid(16));
        let (c0z, c1z) = ((z - RADIUS).div_euclid(16), (z + RADIUS).div_euclid(16));
        for cx in c0x..=c1x {
            for cz in c0z..=c1z {
                columns.push((cx, cz));
            }
        }
        // Nearest chunks first, so beds close to the player are fixed right away.
        let (pcx, pcz) = (x.div_euclid(16), z.div_euclid(16));
        columns.sort_by_key(|&(cx, cz)| (cx - pcx).pow(2) + (cz - pcz).pow(2));
        msg(&player, &format!("[Patch] Resetting beds within {RADIUS} blocks; this takes about 15 seconds..."));
        schedule(Job {
            player: id,
            dimension: world.get_dimension(),
            center: (x, z),
            y: y_range,
            columns,
            next: 0,
            fixed: 0,
        });
        Ok(1)
    }
}

/// `/patch player sync`: re-send every online player's server-side position to
/// their client (and to everyone watching them) by teleporting them in place.
struct PlayerSync;
impl CommandHandler for PlayerSync {
    async fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let players = server.get_all_players();
        let count = players.len() as i32;
        for player in players {
            let world = player.get_world();
            let pos = player.get_position();
            player
                .teleport(pos, Some(player.get_yaw()), Some(player.get_pitch()), world)
                .await;
        }
        let who = sender.get_name();
        for player in server.get_all_players() {
            msg(&player, &format!("[Patch] {who} re-synced every player's position with the server."));
        }
        if sender.as_player().is_none() {
            sender.send_message(TextComponent::text(&format!("[Patch] Re-synced {count} players.")));
        }
        Ok(count)
    }
}

struct Patcher;
impl Plugin for Patcher {
    fn new() -> Self {
        Self
    }
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "patcher".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            authors: vec!["Toolbelts".into()],
            description: "In-game fixes for server bugs (/patch beds, /patch player sync)".into(),
            dependencies: vec![],
            permissions: vec![],
        }
    }
    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        context.register_permission(&Permission {
            node: PUBLIC.into(),
            description: "Use /patch".into(),
            default: PermissionDefault::Allow,
            children: vec![],
        })?;
        let patch = Command::new(&["patch".into()], "Fix common server bugs")
            .then(CommandNode::literal("beds").execute(PatchBeds))
            .then(CommandNode::literal("player").then(CommandNode::literal("sync").execute(PlayerSync)));
        context.register_command(patch, PUBLIC.to_owned()).await;
        Ok(())
    }
}

pumpkin_plugin_api::register_plugin!(Patcher);
