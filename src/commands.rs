use crate::api::{root_place_id, RobloxClient};
use crate::config::{
    check_environment, BadgeConfig, DeveloperProductConfig, GamePassConfig, PlaceConfig,
    PrivateServerCost, RblxSyncConfig, UniverseConfig,
};
use crate::output;
use crate::state::{ResourceState, SyncState, UniverseState};
use crate::yml_edit;
use anyhow::{anyhow, bail, Context, Result};
use log::{error, info, warn};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Robux Roblox charges for a badge once the universe's free daily quota is
/// used up.
const BADGE_COST_ROBUX: u64 = 100;

/// What the badges a run creates may cost: how many are free today, and
/// whether the rest may be bought.
#[derive(Debug, Clone, Copy, Default)]
struct BadgeBudget {
    /// Free badges left today (UTC). `None` when it wasn't read: no badge to
    /// create, or a dry run that couldn't reach the quota endpoint.
    free_left: Option<u64>,
    /// `--allow-paid-badges`: badges past the free quota may cost Robux.
    allow_paid: bool,
}

impl BadgeBudget {
    /// Robux the next badge costs, or `None` when the quota wasn't read.
    fn next_cost(&self) -> Option<u64> {
        self.free_left
            .map(|left| if left > 0 { 0 } else { BADGE_COST_ROBUX })
    }

    /// Counts one badge against the free quota.
    fn spend_one(&mut self) {
        self.free_left = self.free_left.map(|left| left.saturating_sub(1));
    }
}

/// Validate the configuration for errors (including case-insensitive duplicate names)
pub fn validate(config: &RblxSyncConfig) -> Result<()> {
    // Check for duplicate game pass names (case-insensitive)
    let game_pass_names: Vec<&str> = config.game_passes.iter().map(|p| p.name.as_str()).collect();
    check_for_duplicates(&game_pass_names, "game pass")?;

    // Check for duplicate developer product names (case-insensitive)
    let product_names: Vec<&str> = config
        .developer_products
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    check_for_duplicates(&product_names, "developer product")?;

    // Check for duplicate badge names (case-insensitive)
    let badge_names: Vec<&str> = config.badges.iter().map(|b| b.name.as_str()).collect();
    check_for_duplicates(&badge_names, "badge")?;

    // Roblox refuses a price below 1, even on a pass that isn't for sale, and
    // would stop the run partway.
    if let Some(pass) = config.game_passes.iter().find(|p| p.price == Some(0)) {
        return Err(anyhow!(
            "Game pass '{}': price must be at least 1. Leave `price` out for a pass that isn't for sale",
            pass.name
        ));
    }
    if let Some(product) = config.developer_products.iter().find(|p| p.price == 0) {
        return Err(anyhow!(
            "Developer product '{}': price must be at least 1",
            product.name
        ));
    }

    // Every environment names its own universe. Checked on the top level only:
    // a resolved config's `universe` is already its environment's, and
    // `resolve` checked that one.
    if config.env.is_none() {
        let mut env_universes: HashMap<u64, &str> = HashMap::new();
        for (name, overlay) in &config.environments {
            let universe_id = check_environment(name, overlay, config.universe.id)?;
            if let Some(other) = env_universes.insert(universe_id, name) {
                return Err(anyhow!(
                    "environments.{} and environments.{} both use universe {}",
                    other,
                    name,
                    universe_id
                ));
            }
        }
    }
    // Every `ids` key names an environment (a typo would otherwise sync that
    // entry by name forever).
    let entries = (config.game_passes.iter())
        .map(|p| ("Game pass", format!("'{}'", p.name), &p.ids))
        .chain(
            (config.developer_products.iter())
                .map(|p| ("Developer product", format!("'{}'", p.name), &p.ids)),
        )
        .chain((config.badges.iter()).map(|b| ("Badge", format!("'{}'", b.name), &b.ids)))
        .chain((config.places.iter()).map(|p| ("Place", p.label(), &p.ids)));
    for (kind, label, ids) in entries {
        if let Some(env) = ids
            .keys()
            .find(|env| !config.environments.contains_key(*env))
        {
            return Err(anyhow!(
                "{} {}: `ids` has '{}', which isn't in `environments:`",
                kind,
                label,
                env
            ));
        }
    }

    let new_places: Vec<&str> = (config.places.iter())
        .filter(|p| p.create)
        .filter_map(|p| p.name.as_deref())
        .collect();
    check_for_duplicates(&new_places, "place")?;
    for place in &config.places {
        if place.create && place.place_id.is_none() && place.name.is_none() {
            return Err(anyhow!(
                "Place {}: `create: true` needs a `name`",
                place.label()
            ));
        }
        // Only the top level: a place missing from one environment is fine.
        if config.env.is_none() && place.place_id.is_none() && place.ids.is_empty() && !place.create
        {
            return Err(anyhow!(
                "Place {}: needs a `place_id`, `ids` for the environments it is in, or `create: true` to add it to the experience",
                place.label()
            ));
        }
        if place.publish && place.file_path.is_empty() {
            return Err(anyhow!(
                "Place {}: `publish: true` needs a `file_path`",
                place.label()
            ));
        }
    }

    if config.creator.is_some() {
        warn!("creator is no longer used: icons go up with the pass or product itself. Remove it from the config");
    }
    if config.universe.genre.is_some() {
        warn!("universe.genre is no longer synced: Roblox allows a genre change only once every 3 months, so set it in the Creator Hub. Remove it from the config");
    }
    if let Some(devices) = &config.universe.playable_devices {
        if devices.is_empty() {
            return Err(anyhow!(
                "universe.playable_devices: list at least one device, or leave it out"
            ));
        }
        if let Some(bad) = devices.iter().find(|d| {
            !DEVICE_FIELDS
                .iter()
                .any(|(device, _)| d.eq_ignore_ascii_case(device))
        }) {
            return Err(anyhow!(
                "universe.playable_devices: unknown device '{}'. Use computer, phone, tablet, console or vr",
                bad
            ));
        }
    }

    crate::thumbnails::validate(&config.thumbnails)
}

/// Collect the lowercased `name` values from a list response, tolerating a
/// failed listing only in dry-run (where bad creds shouldn't block a preview).
fn remote_name_set(
    list: Result<crate::api::ListResponse<serde_json::Value>>,
    dry_run: bool,
    kind: &str,
) -> Result<HashSet<String>> {
    match list {
        Ok(r) => Ok(r
            .data
            .iter()
            .filter_map(|i| i["name"].as_str().map(|s| s.to_lowercase()))
            .collect()),
        Err(e) if dry_run => {
            warn!(
                "Preflight: could not list {} (dry-run; assuming none exist): {}",
                kind, e
            );
            Ok(HashSet::new())
        }
        Err(e) => Err(e.context(format!("Preflight: failed to list {}", kind))),
    }
}

/// Read-only preflight run before any mutation. Validates everything knowable up
/// front so a destructive `run` never half-applies: referenced icon files must
/// exist, and a badge that would be CREATED needs an icon (Roblox rejects creation without one), a payment
/// source, and a free slot in today's badge quota unless paid badges are
/// allowed. Aborts listing every problem; makes no changes. Returns the badge
/// budget `sync_badges` creates against.
async fn preflight(
    universe_id: u64,
    config: &RblxSyncConfig,
    state: &SyncState,
    client: &RobloxClient,
    dry_run: bool,
    allow_paid_badges: bool,
) -> Result<BadgeBudget> {
    let assets_dir = Path::new(&config.assets_dir);
    let mut errors: Vec<String> = Vec::new();

    // Passes / products: a referenced icon file must exist.
    for p in &config.game_passes {
        if let Some(icon) = &p.icon {
            let path = assets_dir.join(icon);
            if !path.exists() {
                errors.push(format!(
                    "Game pass '{}': icon file not found at {}",
                    p.name,
                    path.display()
                ));
            }
        }
    }
    for p in &config.developer_products {
        if let Some(icon) = &p.icon {
            let path = assets_dir.join(icon);
            if !path.exists() {
                errors.push(format!(
                    "Developer product '{}': icon file not found at {}",
                    p.name,
                    path.display()
                ));
            }
        }
    }

    // Badges: need the live list to know which entries would be CREATED.
    let badge_remote = remote_name_set(
        client.list_badges(universe_id, None).await,
        dry_run,
        "badges",
    )?;
    let mut new_badges: Vec<&str> = Vec::new();
    for b in &config.badges {
        if let Some(icon) = &b.icon {
            let path = assets_dir.join(icon);
            if !path.exists() {
                errors.push(format!(
                    "Badge '{}': icon file not found at {}",
                    b.name,
                    path.display()
                ));
            }
        }
        let is_new = b.id.is_none()
            && state.find_badge_by_name(&b.name).is_none()
            && !badge_remote.contains(&b.name.to_lowercase());
        if is_new {
            if b.icon.is_none() {
                errors.push(format!(
                    "Badge '{}': new badges require an `icon:` - Roblox rejects creation without one",
                    b.name
                ));
            }
            if config.badge_payment_source.is_none() {
                errors.push(format!(
                    "Badge '{}': new badges require `badge_payment_source: \"user\"` or `\"group\"` (the wallet a badge past the free daily quota is paid from)",
                    b.name
                ));
            }
            new_badges.push(&b.name);
        }
    }

    let mut budget = BadgeBudget {
        free_left: None,
        allow_paid: allow_paid_badges,
    };
    if !new_badges.is_empty() {
        match client.get_free_badges_quota(universe_id).await {
            Ok(left) => {
                info!(
                    "Badges: {} to create; universe {} has {} free badge(s) left today (resets 00:00 UTC), then {} Robux each",
                    new_badges.len(),
                    universe_id,
                    left,
                    BADGE_COST_ROBUX
                );
                // Config order decides which badges get the free slots, the
                // same order sync_badges creates them in.
                let free = usize::try_from(left).unwrap_or(usize::MAX);
                let paid: Vec<&str> = new_badges.iter().skip(free).copied().collect();
                if !paid.is_empty() {
                    if allow_paid_badges {
                        warn!(
                            "{} badge(s) past the free quota will cost {} Robux each (--allow-paid-badges): {}",
                            paid.len(),
                            BADGE_COST_ROBUX,
                            paid.join(", ")
                        );
                    } else {
                        for name in paid {
                            errors.push(format!(
                                "Badge '{}': would cost {} Robux, past today's free badge quota. Wait for the reset at 00:00 UTC, or rerun with --allow-paid-badges to pay",
                                name, BADGE_COST_ROBUX
                            ));
                        }
                    }
                }
                budget.free_left = Some(left);
            }
            Err(e) if dry_run => warn!(
                "Preflight: could not read the free badge quota (dry-run; badge costs unknown): {}",
                e
            ),
            Err(e) => errors.push(format!(
                "Could not read today's free badge quota, so the cost of new badges is unknown: {:#}",
                e
            )),
        }
    }

    // `universe:` sets its name, description and max players on the root
    // place. Set one in both, and the two syncs would undo each other.
    let root_clash = |p: &PlaceConfig| -> Vec<&str> {
        let mut fields = Vec::new();
        if p.name.is_some() && config.universe.name.is_some() {
            fields.push("name");
        }
        if p.description.is_some() && config.universe.description.is_some() {
            fields.push("description");
        }
        if p.server_size.is_some() && config.universe.max_players.is_some() {
            fields.push("server size");
        }
        fields
    };
    if config
        .places
        .iter()
        .any(|p| p.place_id.is_some() && !root_clash(p).is_empty())
    {
        match client.get_root_place_id(universe_id).await {
            Ok(root) => {
                for place in &config.places {
                    let clash = root_clash(place);
                    if place.place_id == Some(root) && !clash.is_empty() {
                        errors.push(format!(
                            "Place {} is the root place, so its {} is the experience's, which `universe:` already sets. Set it in one of the two",
                            place.label(),
                            clash.join(" and ")
                        ));
                    }
                }
            }
            Err(e) if dry_run => warn!(
                "Preflight: could not read the root place (dry-run; skipping its check): {}",
                e
            ),
            Err(e) => errors.push(format!(
                "Could not read the root place to check its settings against `universe:`: {:#}",
                e
            )),
        }
    }
    errors.extend(crate::thumbnails::missing_images(config));

    if !errors.is_empty() {
        let joined = errors
            .iter()
            .map(|e| format!("  - {}", e))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow!(
            "Preflight found {} problem(s); no changes were made:\n{}",
            errors.len(),
            joined
        ));
    }

    info!("Preflight checks passed.");
    Ok(budget)
}

/// `allow_paid_badges` lets badges past the free daily quota be created at
/// [`BADGE_COST_ROBUX`] each; without it the run stops before changing anything.
pub async fn run(
    config: RblxSyncConfig,
    mut state: SyncState,
    client: RobloxClient,
    dry_run: bool,
    allow_paid_badges: bool,
    config_path: &Path,
) -> Result<()> {
    match &config.env {
        Some(env) => info!(
            "Starting sync of environment '{}' (universe {})... (dry_run: {})",
            env, config.universe.id, dry_run
        ),
        None => info!("Starting sync... (dry_run: {})", dry_run),
    }

    // Validate config before proceeding
    validate(&config)?;

    let universe_id = config.universe.id;
    check_place_write_back(&config, config_path)?;

    // Preflight: catch everything knowable BEFORE any mutation, so a failed
    // run never half-applies (no resources created, no Robux spent on a config
    // that can't fully succeed). Runs in dry-run too, so previews surface these.
    let badge_budget = preflight(
        universe_id,
        &config,
        &state,
        &client,
        dry_run,
        allow_paid_badges,
    )
    .await?;
    let thumbnail_plan = crate::thumbnails::plan(&config, &state, &client, dry_run).await?;

    // Each sync writes a new resource's id into the yml the moment it exists
    // (see write_back_id) and saves the lock file after every change, so a
    // step that fails keeps everything before it, and the next run matches by
    // id instead of making a duplicate.
    // Settings go after the items: Roblox refuses a place update while the
    // place is open in Team Create, and that shouldn't hold up a new product.
    let synced = async {
        sync_game_passes(
            universe_id,
            &config,
            &mut state,
            &client,
            dry_run,
            config_path,
        )
        .await?;
        sync_developer_products(
            universe_id,
            &config,
            &mut state,
            &client,
            dry_run,
            config_path,
        )
        .await?;
        sync_badges(
            universe_id,
            &config,
            &mut state,
            &client,
            dry_run,
            config_path,
            badge_budget,
        )
        .await?;
        if config.universe.has_settings() {
            sync_universe_settings(universe_id, &config, &mut state, &client, dry_run).await?;
        }
        sync_places(universe_id, &config, &client, dry_run, config_path).await?;
        thumbnail_plan
            .apply(&mut state, &client, lock_root(config_path))
            .await
    }
    .await;

    if dry_run {
        info!("Dry Run: Would save state.");
        if let Some(output_path) = &config.output_path {
            info!("Dry Run: Would generate config file at {}", output_path);
        }
        synced?;
        info!("Sync complete!");
        return Ok(());
    }

    // Saved even when a step failed, so the lock file (next to the config,
    // where it's loaded from) and the generated config hold every change that
    // did go through.
    let saved = state
        .save(lock_root(config_path), config.env.as_deref())
        .and_then(|()| match &config.output_path {
            Some(output_path) => output::generate_config(&state, universe_id, output_path),
            None => Ok(()),
        });
    if let Err(e) = synced {
        match saved {
            Ok(()) => warn!("Sync stopped partway. Everything it changed before the error below is saved, so run again to finish."),
            Err(save_err) => error!("Sync stopped partway, and saving its progress failed too: {:#}", save_err),
        }
        return Err(e);
    }
    saved?;

    info!("Sync complete!");
    Ok(())
}

pub async fn publish(config: RblxSyncConfig, client: RobloxClient) -> Result<()> {
    let universe_id = config.universe.id;

    // One place failing doesn't stop the others; the command fails at the end.
    let mut failed: Vec<u64> = Vec::new();
    for place in &config.places {
        if place.publish {
            let Some(place_id) = place.place_id else {
                warn!(
                    "Skipping place {}: {}",
                    place.label(),
                    missing_place_id(&config, place)
                );
                continue;
            };
            info!("Publishing place {} from {}", place_id, place.file_path);
            let path = Path::new(&place.file_path);
            if !path.exists() {
                error!("File not found: {}", place.file_path);
                failed.push(place_id);
                continue;
            }
            match client.publish_place(universe_id, place_id, path).await {
                Ok(_) => info!("Published place {}", place_id),
                Err(e) => {
                    error!("Failed to publish place {}: {:#}", place_id, e);
                    failed.push(place_id);
                }
            }
        }
    }
    if !failed.is_empty() {
        bail!("{} place(s) failed to publish: {:?}", failed.len(), failed);
    }
    Ok(())
}

/// Why a place entry has no id in this run's universe.
fn missing_place_id(config: &RblxSyncConfig, place: &PlaceConfig) -> String {
    if place.create {
        return "it doesn't exist yet. `rblxsync run` creates it".to_string();
    }
    match &config.env {
        Some(env) => format!(
            "it has no id for environment '{}' (add `ids: {{ {}: <place id> }}`)",
            env, env
        ),
        None => "it has no `place_id`".to_string(),
    }
}

/// Directory the lock file (`rblxsync-lock.yml`) lives in: the config file's
/// parent, falling back to the current directory for a bare filename.
fn lock_root(config_path: &Path) -> &Path {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The config text with `id` added to the entry named `name`, or `None` when
/// the entry can't be found or the result no longer loads (the edit is textual).
fn with_id(yaml: &str, env: Option<&str>, section: &str, name: &str, id: u64) -> Option<String> {
    match env {
        Some(env) => yml_edit::insert_env_id(yaml, section, name, env, id),
        None => yml_edit::insert_id(yaml, section, name, id),
    }
    .filter(|text| serde_yaml::from_str::<RblxSyncConfig>(text).is_ok())
}

/// Stops a run that would create a place whose id it couldn't write into the
/// config: the next run would create it again, and a place can't be deleted.
fn check_place_write_back(config: &RblxSyncConfig, config_path: &Path) -> Result<()> {
    let env = config.env.as_deref();
    for (i, place) in config.places.iter().enumerate() {
        let (None, true, Some(name)) = (place.place_id, place.create, &place.name) else {
            continue;
        };
        let yaml = std::fs::read_to_string(config_path)
            .with_context(|| format!("Failed to read config {:?}", config_path))?;
        let probe = u64::MAX;
        let lands = with_id(&yaml, env, "places", config.name_in_file(name), probe)
            .and_then(|text| serde_yaml::from_str::<RblxSyncConfig>(&text).ok())
            .and_then(|written| written.resolve(env).ok())
            .is_some_and(|written| written.places[i].place_id == Some(probe));
        if !lands {
            bail!(
                "Place {}: rblxsync can't write an id into its entry in {:?}, so it won't create the place (it would create another on the next run). Write the entry in block style, one `- name: ...` per place, each name used once. No changes were made.",
                place.label(),
                config_path
            );
        }
    }
    Ok(())
}

/// Immediately write a newly-created (or name-matched) resource's id back into
/// its `rblxsync.yml` entry, via a surgical comment-preserving insert
/// ([`yml_edit::insert_id`]): its `id`, or `ids.<env>` for an environment.
///
/// Called the instant a resource is created — not batched at the end — so the
/// yml is the durable record of identity even if the run later fails or the lock
/// file is never written. Combined with id-first matching, the next run adopts
/// the resource by id instead of creating a duplicate. If the entry can't be
/// located, warn (the id was already logged on create); on success the file is
/// read and rewritten once.
fn write_back_id(
    config_path: &Path,
    env: Option<&str>,
    section: &str,
    name: &str,
    id: u64,
) -> Result<()> {
    if !config_path.exists() {
        return Ok(());
    }

    let yaml = std::fs::read_to_string(config_path)
        .with_context(|| format!("Failed to read config for id write-back: {:?}", config_path))?;

    match (with_id(&yaml, env, section, name, id), env) {
        (Some(updated), _) => crate::fsutil::atomic_write(config_path, updated.as_bytes())
            .context("Failed to write config after id write-back")?,
        (None, Some(env)) => warn!(
            "Could not write id {} for \"{}\" into {:?} - add `ids: {{ {}: {} }}` to its entry",
            id, name, config_path, env, id
        ),
        (None, None) => warn!(
            "Could not write id for \"{}\" into {:?} - run `rblxsync import` to backfill ids",
            name, config_path
        ),
    }
    Ok(())
}

/// Compute a non-clobbering backup path for `path`: `<stem>.old.<ext>`, then
/// `<stem>.old1.<ext>`, `<stem>.old2.<ext>`, ... using the first that does not
/// already exist.
fn backup_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or(Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().to_string());

    let build = |suffix: &str| -> PathBuf {
        let filename = match &ext {
            Some(ext) => format!("{}.{}.{}", stem, suffix, ext),
            None => format!("{}.{}", stem, suffix),
        };
        parent.join(filename)
    };

    let first = build("old");
    if !first.exists() {
        return first;
    }
    let mut n = 1;
    loop {
        let candidate = build(&format!("old{}", n));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Parse the universe (experience) id from a Place resource path of the form
/// `universes/{universe_id}/places/{place_id}`.
fn parse_universe_id_from_place_path(path: &str) -> Option<u64> {
    let mut segs = path.split('/');
    while let Some(seg) = segs.next() {
        if seg == "universes" {
            return segs.next().and_then(|s| s.parse().ok());
        }
    }
    None
}

/// Import an existing experience's metadata from Roblox into the local
/// `rblxsync.yml` and `rblxsync-lock.yml`. Remote is authoritative on
/// conflicts; local-only entries are preserved.
pub async fn import(
    client: RobloxClient,
    config_path: &Path,
    universe_id_override: Option<u64>,
    place_ids: Vec<u64>,
    badge_ids: Vec<u64>,
) -> Result<()> {
    // Load existing config + state if present.
    let existing_config: Option<RblxSyncConfig> = if config_path.exists() {
        Some(RblxSyncConfig::load(config_path).context("Failed to load existing config")?)
    } else {
        None
    };
    let root = config_path.parent().unwrap_or(Path::new("."));
    let existing_state = SyncState::load(root, None).unwrap_or_default();

    // Resolve universe id.
    let universe_id = universe_id_override
        .or_else(|| existing_config.as_ref().map(|c| c.universe.id))
        .ok_or_else(|| {
            anyhow!(
                "No universe id available. Pass --universe-id or add universe.id to {:?}",
                config_path
            )
        })?;

    info!("Importing universe {}...", universe_id);

    // --- Fetch remote ---
    let remote_universe = client
        .get_universe(universe_id)
        .await
        .context("Failed to fetch universe")?;
    let remote_name = remote_universe
        .get("displayName")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let remote_description = remote_universe
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    // Game passes: list (thin) then fetch full detail per pass.
    let pass_list = client.list_game_passes(universe_id, None).await?;
    let mut remote_passes: Vec<RemoteResource> = Vec::new();
    for item in &pass_list.data {
        let id = item["id"]
            .as_u64()
            .or_else(|| item["gamePassId"].as_u64())
            .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
            .or_else(|| item["gamePassId"].as_str().and_then(|s| s.parse().ok()));
        let Some(id) = id else { continue };
        let detail = client.get_game_pass(universe_id, id).await?;
        let name = detail["name"]
            .as_str()
            .or_else(|| item["name"].as_str())
            .unwrap_or_default()
            .to_string();
        let description = detail["description"].as_str().map(|s| s.to_string());
        let is_for_sale = detail["isForSale"].as_bool();
        let price = detail["priceInformation"]["defaultPriceInRobux"].as_u64();
        remote_passes.push(RemoteResource {
            id,
            name,
            description,
            price,
            is_for_sale,
            is_enabled: None,
        });
    }

    // Developer products: list already carries detail.
    let product_list = client.list_developer_products(universe_id, None).await?;
    let mut remote_products: Vec<RemoteResource> = Vec::new();
    for item in &product_list.data {
        let id = item["id"]
            .as_u64()
            .or_else(|| item["productId"].as_u64())
            .or_else(|| item["developerProductId"].as_u64())
            .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
            .or_else(|| item["productId"].as_str().and_then(|s| s.parse().ok()));
        let Some(id) = id else { continue };
        let name = item["name"].as_str().unwrap_or_default().to_string();
        let description = item["description"].as_str().map(|s| s.to_string());
        let price = item["priceInformation"]["defaultPriceInRobux"].as_u64();
        remote_products.push(RemoteResource {
            id,
            name,
            description,
            price,
            is_for_sale: item["isForSale"].as_bool(),
            is_enabled: None,
        });
    }

    // Badges: list carries full objects.
    let badge_list = client.list_badges(universe_id, None).await?;
    let mut remote_badges: Vec<RemoteResource> = Vec::new();
    for item in &badge_list.data {
        let Some(id) = item["id"].as_u64() else {
            continue;
        };
        let name = item["name"].as_str().unwrap_or_default().to_string();
        let description = item["description"].as_str().map(|s| s.to_string());
        let is_enabled = item["enabled"].as_bool();
        remote_badges.push(RemoteResource {
            id,
            name,
            description,
            price: None,
            is_for_sale: None,
            is_enabled,
        });
    }
    // Roblox's badge LIST omits disabled badges, so pull any --badge-id in by id
    // via the detail endpoint (which does return disabled badges). Each is
    // validated to belong to this universe (a wrong id/universe is skipped).
    for bid in &badge_ids {
        if remote_badges.iter().any(|b| b.id == *bid) {
            continue;
        }
        match client.get_badge(*bid).await {
            Ok(badge) => {
                let badge_universe = badge["awardingUniverse"]["id"].as_u64();
                if badge_universe != Some(universe_id) {
                    warn!(
                        "Skipping badge {}: it belongs to experience {:?}, not {} - mismatched badge.",
                        bid, badge_universe, universe_id
                    );
                    continue;
                }
                let name = badge["name"].as_str().unwrap_or_default().to_string();
                info!("  Importing badge {} (\"{}\")", bid, name);
                remote_badges.push(RemoteResource {
                    id: *bid,
                    name,
                    description: badge["description"].as_str().map(|s| s.to_string()),
                    price: None,
                    is_for_sale: None,
                    is_enabled: badge["enabled"].as_bool(),
                });
            }
            Err(e) => warn!("Skipping badge {}: not found or unreadable: {}", bid, e),
        }
    }
    if badge_ids.is_empty() {
        warn!("Roblox's API does not list DISABLED badges, so they are not auto-imported. Re-run with `--badge-id <id>` for any disabled badge you want rblxsync to manage.");
    }

    // Places: every one Roblox lists for the universe. If the list can't be
    // read, the root place and any --place-id still come in.
    let root_place = root_place_id(&remote_universe).ok();
    let listed: Vec<u64> = match client.list_places(universe_id).await {
        Ok(places) => places.into_iter().map(|(id, _)| id).collect(),
        Err(e) => {
            warn!(
                "Could not list the experience's places, so only the root place is imported. Pass `--place-id <id>` (repeatable) for the others: {:#}",
                e
            );
            root_place.into_iter().collect()
        }
    };
    let mut remote_places: Vec<(u64, serde_json::Value)> = Vec::new();
    for pid in listed {
        // It's this universe's place; reading it only adds its settings, so a
        // failed read keeps it without them.
        let place = client
            .get_place(universe_id, pid)
            .await
            .unwrap_or_else(|e| {
                warn!("Could not read place {}'s settings: {}", pid, e);
                serde_json::Value::Null
            });
        remote_places.push((pid, place));
    }
    for pid in &place_ids {
        if remote_places.iter().any(|(id, _)| id == pid) {
            continue;
        }
        match client.get_place(universe_id, *pid).await {
            Ok(place) => {
                // Safety: the place's experience (universe) id must match the
                // universe being imported (the one written to rblxsync.yml).
                // The GET is universe-scoped, but verify the returned resource
                // path too, so a place from a different experience can never be
                // pulled in.
                let place_universe_id = place
                    .get("path")
                    .and_then(|v| v.as_str())
                    .and_then(parse_universe_id_from_place_path);
                if let Some(puid) = place_universe_id {
                    if puid != universe_id {
                        warn!(
                            "Skipping place {}: it belongs to experience {}, not {} - mismatched place.",
                            pid, puid, universe_id
                        );
                        continue;
                    }
                }
                let name = place
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<unnamed>");
                info!("  Importing place {} (\"{}\")", pid, name);
                remote_places.push((*pid, place));
            }
            Err(e) => warn!(
                "Skipping place {}: not found in universe {} (or unreadable): {}",
                pid, universe_id, e
            ),
        }
    }

    // --- Build merged config ---
    // Settings the config already manages come from Roblox too, so the next
    // run doesn't put back a value changed in the Creator Hub (a private
    // server price change cancels every subscription). Unmanaged ones stay
    // unmanaged. The root place's server size is the experience's max players.
    let existing_universe = existing_config.as_ref().map(|c| &c.universe);
    let remote_devices: Vec<String> = DEVICE_FIELDS
        .iter()
        .filter(|(_, field)| remote_universe[*field].as_bool() == Some(true))
        .map(|(device, _)| device.to_string())
        .collect();
    let remote_private_servers = match remote_universe["privateServerPriceRobux"].as_u64() {
        None => Some(PrivateServerCost::Disabled),
        Some(0) => Some(PrivateServerCost::Free),
        Some(price) => u32::try_from(price).ok().map(PrivateServerCost::Paid),
    };
    let root_size = remote_places
        .iter()
        .find(|(id, _)| Some(*id) == root_place)
        .and_then(|(_, place)| place["serverSize"].as_u64())
        .and_then(|size| u32::try_from(size).ok());
    let universe = UniverseConfig {
        id: universe_id,
        name: remote_name.clone(),
        description: remote_description.clone(),
        // Not imported (there's no local file to point at), so it carries over.
        icon: existing_universe.and_then(|u| u.icon.clone()),
        genre: None,
        playable_devices: existing_universe
            .and_then(|u| u.playable_devices.clone())
            .map(|local| {
                if remote_devices.is_empty() {
                    local
                } else {
                    remote_devices
                }
            }),
        max_players: existing_universe
            .and_then(|u| u.max_players)
            .map(|local| root_size.unwrap_or(local)),
        private_server_cost: existing_universe
            .and_then(|u| u.private_server_cost.clone())
            .map(|local| remote_private_servers.unwrap_or(local)),
    };

    // Game passes reconciliation.
    let mut game_passes: Vec<GamePassConfig> = Vec::new();
    let mut kept_passes: Vec<&GamePassConfig> = Vec::new();
    if let Some(cfg) = &existing_config {
        for local in &cfg.game_passes {
            let matched = remote_passes
                .iter()
                .any(|r| local_matches(local.id, &local.name, r));
            if !matched {
                game_passes.push(local.clone());
                kept_passes.push(local);
            }
        }
    }
    // A matched entry keeps its environment ids: they aren't on this universe.
    let locals = existing_config.iter();
    for r in &remote_passes {
        game_passes.push(GamePassConfig {
            id: Some(r.id),
            ids: (locals.clone().flat_map(|c| &c.game_passes))
                .find(|l| local_matches(l.id, &l.name, r))
                .map(|l| l.ids.clone())
                .unwrap_or_default(),
            name: r.name.clone(),
            description: r.description.clone(),
            price: r.price.map(|p| p as u32),
            icon: None,
            is_for_sale: r.is_for_sale,
        });
    }

    // Developer products reconciliation.
    let mut developer_products: Vec<DeveloperProductConfig> = Vec::new();
    let mut kept_products: Vec<&DeveloperProductConfig> = Vec::new();
    if let Some(cfg) = &existing_config {
        for local in &cfg.developer_products {
            let matched = remote_products
                .iter()
                .any(|r| local_matches(local.id, &local.name, r));
            if !matched {
                developer_products.push(local.clone());
                kept_products.push(local);
            }
        }
    }
    for r in &remote_products {
        developer_products.push(DeveloperProductConfig {
            id: Some(r.id),
            ids: (locals.clone().flat_map(|c| &c.developer_products))
                .find(|l| local_matches(l.id, &l.name, r))
                .map(|l| l.ids.clone())
                .unwrap_or_default(),
            name: r.name.clone(),
            description: r.description.clone(),
            price: r.price.unwrap_or(0) as u32,
            icon: None,
            is_active: None,
        });
    }

    // Badges reconciliation.
    let mut badges: Vec<BadgeConfig> = Vec::new();
    let mut kept_badges: Vec<&BadgeConfig> = Vec::new();
    if let Some(cfg) = &existing_config {
        for local in &cfg.badges {
            let matched = remote_badges
                .iter()
                .any(|r| local_matches(local.id, &local.name, r));
            if !matched {
                badges.push(local.clone());
                kept_badges.push(local);
            }
        }
    }
    for r in &remote_badges {
        badges.push(BadgeConfig {
            id: Some(r.id),
            ids: (locals.clone().flat_map(|c| &c.badges))
                .find(|l| local_matches(l.id, &l.name, r))
                .map(|l| l.ids.clone())
                .unwrap_or_default(),
            name: r.name.clone(),
            description: r.description.clone(),
            icon: None,
            is_enabled: r.is_enabled,
        });
    }

    // Places: keep every local entry (its file, publish flag and ids) and take
    // each imported place's settings from Roblox. The root place's name and
    // description are the experience's, which `universe:` already holds.
    let mut places: Vec<PlaceConfig> = existing_config
        .as_ref()
        .map(|c| c.places.clone())
        .unwrap_or_default();
    for (pid, remote) in &remote_places {
        // An entry waiting for its place takes the id of the one with its name.
        let remote_name = remote["displayName"].as_str().map(str::to_lowercase);
        let same_name = |p: &PlaceConfig| {
            p.place_id.is_none()
                && p.name.is_some()
                && p.name.as_ref().map(|n| n.to_lowercase()) == remote_name
        };
        let index = places
            .iter()
            .position(|p| p.place_id == Some(*pid))
            .or_else(|| places.iter().position(same_name));
        let index = match index {
            Some(index) => {
                places[index].place_id = Some(*pid);
                index
            }
            None => {
                places.push(PlaceConfig {
                    place_id: Some(*pid),
                    ..Default::default()
                });
                places.len() - 1
            }
        };
        if remote.is_null() {
            continue;
        }
        let place = &mut places[index];
        let subplace = Some(*pid) != root_place;
        let text = |key: &str| {
            remote[key]
                .as_str()
                .filter(|s| subplace && !s.is_empty())
                .map(str::to_string)
        };
        place.name = text("displayName");
        place.description = text("description");
        // With `universe.max_players` set, that's where the root's size is.
        place.server_size = remote["serverSize"]
            .as_u64()
            .and_then(|size| u32::try_from(size).ok())
            .filter(|_| subplace || universe.max_players.is_none());
    }
    let merged_config = RblxSyncConfig {
        assets_dir: existing_config
            .as_ref()
            .map(|c| c.assets_dir.clone())
            .unwrap_or_else(|| "assets".to_string()),
        creator: None,
        universe,
        environments: existing_config
            .as_ref()
            .map(|c| c.environments.clone())
            .unwrap_or_default(),
        env: None,
        game_passes,
        developer_products,
        badges,
        places,
        // Thumbnails aren't imported (there's no local file to point at), so
        // the configured ones carry over as they are.
        thumbnails: existing_config
            .as_ref()
            .map(|c| c.thumbnails.clone())
            .unwrap_or_default(),
        badge_payment_source: existing_config
            .as_ref()
            .and_then(|c| c.badge_payment_source.clone()),
        output_path: existing_config.as_ref().and_then(|c| c.output_path.clone()),
    };

    // --- Build merged state (rebuilt from scratch so stale entries drop) ---
    let mut merged_state = SyncState {
        thumbnails: existing_state.thumbnails.clone(),
        ..Default::default()
    };
    merged_state.universe = Some(UniverseState {
        name: remote_name,
        description: remote_description,
        playable_devices: merged_config.universe.playable_devices.clone(),
        max_players: merged_config.universe.max_players,
        private_server_cost: (merged_config.universe.private_server_cost.as_ref())
            .map(private_server_state),
    });

    for r in &remote_passes {
        merged_state.game_passes.insert(
            r.id,
            ResourceState {
                name: r.name.clone(),
                description: r.description.clone(),
                price: r.price,
                is_for_sale: r.is_for_sale,
                is_enabled: None,
                icon_hash: None,
                icon_asset_id: None,
            },
        );
    }
    for local in &kept_passes {
        if let Some((id, st)) = find_kept_state(&existing_state.game_passes, local.id, &local.name)
        {
            merged_state.game_passes.insert(id, st);
        }
    }

    for r in &remote_products {
        merged_state.developer_products.insert(
            r.id,
            ResourceState {
                name: r.name.clone(),
                description: r.description.clone(),
                price: r.price,
                is_for_sale: None,
                is_enabled: None,
                icon_hash: None,
                icon_asset_id: None,
            },
        );
    }
    for local in &kept_products {
        if let Some((id, st)) =
            find_kept_state(&existing_state.developer_products, local.id, &local.name)
        {
            merged_state.developer_products.insert(id, st);
        }
    }

    for r in &remote_badges {
        merged_state.badges.insert(
            r.id,
            ResourceState {
                name: r.name.clone(),
                description: r.description.clone(),
                price: None,
                is_for_sale: None,
                is_enabled: r.is_enabled,
                icon_hash: None,
                icon_asset_id: None,
            },
        );
    }
    for local in &kept_badges {
        if let Some((id, st)) = find_kept_state(&existing_state.badges, local.id, &local.name) {
            merged_state.badges.insert(id, st);
        }
    }

    // --- Backup + write ---
    let mut backup_name: Option<String> = None;
    if config_path.exists() {
        let backup = backup_path(config_path);
        std::fs::rename(config_path, &backup)
            .with_context(|| format!("Failed to back up config to {:?}", backup))?;
        backup_name = Some(backup.to_string_lossy().to_string());
    }

    let yaml =
        serde_yaml::to_string(&merged_config).context("Failed to serialize merged config")?;
    crate::fsutil::atomic_write(config_path, yaml.as_bytes())
        .with_context(|| format!("Failed to write config to {:?}", config_path))?;
    merged_state
        .save(root, None)
        .context("Failed to save lock file")?;

    // Regenerate the Luau output if the (carried-over) config requests it, so
    // the imported data is immediately usable in game code — same as `run`.
    if let Some(output_path) = &merged_config.output_path {
        output::generate_config(&merged_state, universe_id, output_path)?;
    }

    info!(
        "Import complete: {} game passes, {} developer products, {} badges, {} places.",
        remote_passes.len(),
        remote_products.len(),
        remote_badges.len(),
        remote_places.len()
    );
    if let Some(name) = backup_name {
        info!("Previous config backed up to {}", name);
    }

    Ok(())
}

/// A normalized remote resource used during import reconciliation.
struct RemoteResource {
    id: u64,
    name: String,
    description: Option<String>,
    price: Option<u64>,
    is_for_sale: Option<bool>,
    is_enabled: Option<bool>,
}

/// Does a local config entry (with optional id + name) match a remote resource?
/// Match by id when the local entry has one, else by case-insensitive name.
fn local_matches(local_id: Option<u64>, local_name: &str, remote: &RemoteResource) -> bool {
    match local_id {
        Some(id) => id == remote.id,
        None => local_name.to_lowercase() == remote.name.to_lowercase(),
    }
}

/// Look up a kept local entry's existing state (by id if set, else by name) and
/// return the (id, state) to carry into the rebuilt lock file.
fn find_kept_state(
    map: &BTreeMap<u64, ResourceState>,
    local_id: Option<u64>,
    local_name: &str,
) -> Option<(u64, ResourceState)> {
    if let Some(id) = local_id {
        if let Some(st) = map.get(&id) {
            return Some((id, st.clone()));
        }
    }
    map.iter()
        .find(|(_, s)| s.name.to_lowercase() == local_name.to_lowercase())
        .map(|(id, s)| (*id, s.clone()))
}

/// Universe fields each `playable_devices` value turns on. A device left out
/// of the list is turned off.
const DEVICE_FIELDS: [(&str, &str); 5] = [
    ("computer", "desktopEnabled"),
    ("phone", "mobileEnabled"),
    ("tablet", "tabletEnabled"),
    ("console", "consoleEnabled"),
    ("vr", "vrEnabled"),
];

/// How the lock file (and so `Config.luau`) records a private server cost.
fn private_server_state(cost: &PrivateServerCost) -> String {
    match cost {
        PrivateServerCost::Disabled => "disabled".to_string(),
        PrivateServerCost::Free => "0".to_string(),
        PrivateServerCost::Paid(price) => price.to_string(),
    }
}

/// Syncs `universe:` through Open Cloud with the API key. Devices and the
/// private server price are universe fields; the name, description and max
/// players are the root place's. Roblox is read first and only fields that
/// differ are sent: a private server price change cancels every subscription.
async fn sync_universe_settings(
    universe_id: u64,
    config: &RblxSyncConfig,
    state: &mut SyncState,
    client: &RobloxClient,
    dry_run: bool,
) -> Result<()> {
    info!("Syncing Universe Settings...");
    let universe = &config.universe;
    let remote = match client.get_universe(universe_id).await {
        Ok(remote) => remote,
        Err(e) if dry_run => {
            warn!(
                "Dry Run: Failed to read universe {} (likely due to invalid credentials): {}",
                universe_id, e
            );
            serde_json::Value::Null
        }
        Err(e) => return Err(e.context(format!("Failed to read universe {}", universe_id))),
    };

    let mut fields = serde_json::Map::new();
    if let Some(devices) = &universe.playable_devices {
        for (device, field) in DEVICE_FIELDS {
            let on = devices.iter().any(|d| d.eq_ignore_ascii_case(device));
            if remote[field].as_bool() != Some(on) {
                fields.insert(field.to_string(), on.into());
            }
        }
    }
    if let Some(cost) = &universe.private_server_cost {
        let price = match cost {
            PrivateServerCost::Disabled => None,
            PrivateServerCost::Free => Some(0),
            PrivateServerCost::Paid(price) => Some(*price),
        };
        if remote["privateServerPriceRobux"].as_u64() != price.map(u64::from) {
            fields.insert(
                "privateServerPriceRobux".to_string(),
                serde_json::json!(price),
            );
        }
    }

    let changed = fields.keys().cloned().collect::<Vec<_>>().join(", ");
    if fields.is_empty() {
        info!("  [SKIP] Universe {} - no changes detected", universe_id);
    } else if dry_run {
        info!(
            "  [UPDATE] Universe {} - would update: {}",
            universe_id, changed
        );
    } else {
        client
            .update_universe(universe_id, &fields)
            .await
            .map_err(|e| {
                let hint = if e.to_string().contains("403") {
                    ": the API key needs the universe:write scope"
                } else {
                    ""
                };
                e.context(format!("Failed to update universe {}{}", universe_id, hint))
            })?;
        info!(
            "  [UPDATED] Universe {} - updated: {}",
            universe_id, changed
        );
    }

    let root = PlaceConfig {
        name: universe.name.clone(),
        description: universe.description.clone(),
        server_size: universe.max_players,
        ..Default::default()
    };
    if root.has_settings() {
        match remote["rootPlace"]
            .as_str()
            .and_then(|path| path.rsplit('/').next()?.parse::<u64>().ok())
        {
            Some(root_id) => {
                let root = PlaceConfig {
                    place_id: Some(root_id),
                    ..root
                };
                sync_place(universe_id, root_id, &root, client, dry_run).await?;
            }
            None if dry_run => warn!(
                "  [SKIP] Root place - unknown, so the experience's name, description and max players weren't checked"
            ),
            None => bail!(
                "Universe {} has no root place, so its name, description and max players can't be set",
                universe_id
            ),
        }
    }

    if !dry_run {
        state.update_universe(
            universe.name.clone(),
            universe.description.clone(),
            universe.playable_devices.clone(),
            universe.max_players,
            universe
                .private_server_cost
                .as_ref()
                .map(private_server_state),
        );
    }
    Ok(())
}

async fn sync_game_passes(
    universe_id: u64,
    config: &RblxSyncConfig,
    state: &mut SyncState,
    client: &RobloxClient,
    dry_run: bool,
    config_path: &Path,
) -> Result<()> {
    info!("Syncing Game Passes...");

    let mut created_count = 0;
    let mut updated_count = 0;
    let mut skipped_count = 0;

    // Fetch existing to handle initial discovery
    let existing = if !dry_run {
        client.list_game_passes(universe_id, None).await?
    } else {
        match client.list_game_passes(universe_id, None).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Dry Run: Failed to list game passes (likely due to invalid credentials/universe): {}", e);
                crate::api::ListResponse {
                    data: vec![],
                    next_page_cursor: None,
                }
            }
        }
    };

    let mut remote_map: HashMap<String, (String, u64)> = HashMap::new();
    for item in &existing.data {
        log::debug!("Game pass item from API: {}", item);
        let id = item["id"]
            .as_u64()
            .or_else(|| item["gamePassId"].as_u64())
            .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
            .or_else(|| item["gamePassId"].as_str().and_then(|s| s.parse().ok()));

        if let (Some(name), Some(id)) = (item["name"].as_str(), id) {
            log::debug!("Found game pass: {} with ID: {}", name, id);
            remote_map.insert(name.to_lowercase(), (name.to_string(), id));
        }
    }

    for pass in &config.game_passes {
        // Match precedence: an explicit `id` is authoritative (never create);
        // otherwise fall back to case-insensitive name matching.
        let state_lookup = match pass.id {
            Some(id) => state.game_passes.get(&id).map(|s| (id, s)),
            None => state.find_game_pass_by_name(&pass.name),
        };
        let state_entry = state_lookup.map(|(_, s)| s);
        // True when the entry has an explicit id but no lockfile state yet
        // (adopting a known remote resource): reconcile all configured fields.
        let id_adopt = pass.id.is_some() && state_entry.is_none();
        let mut did_create = false;
        let mut asset_id = None;
        let mut icon_hash = None;
        let mut icon_changed = false;
        let mut changes: Vec<&str> = Vec::new();

        // Check for metadata changes (name, description, price, is_for_sale)
        if let Some(entry) = state_entry {
            if entry.name != pass.name {
                changes.push("name");
            }
            if entry.description.as_ref() != pass.description.as_ref() {
                changes.push("description");
            }
            if entry.price != pass.price.map(|p| p as u64) {
                changes.push("price");
            }
            if entry.is_for_sale != pass.is_for_sale {
                changes.push("is_for_sale");
            }
        } else if id_adopt || remote_map.contains_key(&pass.name.to_lowercase()) {
            // Adopting a pre-existing remote resource with no state entry: we cannot know the
            // remote values, so reconcile by treating all configured fields as changes.
            changes.push("name");
            if pass.description.is_some() {
                changes.push("description");
            }
            if pass.price.is_some() {
                changes.push("price");
            }
            if pass.is_for_sale.is_some() {
                changes.push("is_for_sale");
            }
        }

        // Determine ID. An explicit config `id` is authoritative and never
        // creates; otherwise fall back to state-by-name -> remote-by-name ->
        // create (case-insensitive matching).
        let state_id = state_lookup.map(|(id, _)| id);
        let remote_entry = remote_map.get(&pass.name.to_lowercase());
        let is_new = pass.id.is_none() && state_id.is_none() && remote_entry.is_none();

        // Handle Icon - calculate hash and check for changes
        if let Some(icon_path_str) = &pass.icon {
            let icon_path = Path::new(&config.assets_dir).join(icon_path_str);
            let current_hash = calculate_file_hash(&icon_path).await?;
            let stored_hash = state_entry.and_then(|s| s.icon_hash.as_ref());

            if stored_hash == Some(&current_hash) {
                asset_id = state_entry.and_then(|s| s.icon_asset_id);
                icon_hash = Some(current_hash);
                icon_changed = false;
            } else {
                // Sent as a file with the create or update request below,
                // which makes Roblox's own icon asset.
                icon_hash = Some(current_hash);
                icon_changed = true;
                changes.push("icon");
            }
        }
        let has_changes = !changes.is_empty();

        let id = if let Some(cid) = pass.id {
            cid
        } else if let Some(sid) = state_id {
            sid
        } else if let Some((_, rid)) = remote_entry {
            *rid
        } else if dry_run {
            info!(
                "  [CREATE] Game Pass '{}' - would create with: {}",
                pass.name,
                new_pass_fields(pass)
            );
            created_count += 1;
            0
        } else {
            // No price is no price: Roblox refuses `price: 0`.
            let mut body = serde_json::json!({
                "name": pass.name,
                "description": pass.description.clone().unwrap_or_default(),
            });
            if let Some(price) = pass.price {
                body["price"] = price.into();
            }
            if let Some(for_sale) = new_pass_for_sale(pass) {
                body["isForSale"] = for_sale.into();
            }
            let image = match &pass.icon {
                Some(icon) => Some(read_icon(&Path::new(&config.assets_dir).join(icon)).await?),
                None => None,
            };

            let resp = client
                .create_game_pass(universe_id, &body, image)
                .await
                .with_context(|| format!("Failed to create game pass '{}'", pass.name))?;
            // Roblox's create-game-pass endpoint returns `gamePassId`, not `id`.
            // Without this fallback the resource is created on Roblox but
            // sync reports failure — the lock file misses the ID and the
            // next `rblxsync run` creates a duplicate under the same name.
            let new_id = resp["id"]
                .as_u64()
                .or_else(|| resp["gamePassId"].as_u64())
                .or_else(|| resp["gamePassId"].as_str().and_then(|s| s.parse().ok()))
                .ok_or_else(|| anyhow!("Created game pass has no ID. Response: {}", resp))?;
            if pass.icon.is_some() {
                asset_id = resp["iconAssetId"].as_u64();
            }
            info!(
                "  [CREATED] Game Pass '{}' (ID: {}) - created with: {}",
                pass.name,
                new_id,
                new_pass_fields(pass)
            );
            created_count += 1;
            did_create = true;
            new_id
        };
        // Persist the id into the yml right now, whether this run created the
        // pass or matched it by name, so a duplicate can never be created even
        // if a later step fails before state is saved, or the pass is renamed.
        // Only an id Roblox confirmed (just created, or in its list): a stale
        // lock entry must never turn into a permanent id.
        let confirmed = did_create || remote_map.values().any(|(_, rid)| *rid == id);
        if pass.id.is_none() && id != 0 && !dry_run && confirmed {
            write_back_id(
                config_path,
                config.env.as_deref(),
                "game_passes",
                &pass.name,
                id,
            )?;
        }

        // Update Remote (Idempotent PATCH) - only if newly created or has changes
        if is_new {
            // Already created above
        } else if dry_run {
            if has_changes {
                info!(
                    "  [UPDATE] Game Pass '{}' (ID: {}) - would update: {}",
                    pass.name,
                    id,
                    changes.join(", ")
                );
                updated_count += 1;
            } else {
                info!(
                    "  [SKIP] Game Pass '{}' (ID: {}) - no changes detected",
                    pass.name, id
                );
                skipped_count += 1;
            }
        } else if has_changes {
            let mut patch = serde_json::Map::new();
            patch.insert("name".to_string(), pass.name.clone().into());
            if let Some(d) = &pass.description {
                patch.insert("description".to_string(), d.clone().into());
            }
            if let Some(p) = pass.price {
                patch.insert("price".to_string(), p.into());
            }
            if let Some(s) = pass.is_for_sale {
                patch.insert("isForSale".to_string(), s.into());
            }

            // Read image file if icon changed
            let image_data = if icon_changed {
                if let Some(icon_path_str) = &pass.icon {
                    let icon_path = Path::new(&config.assets_dir).join(icon_path_str);
                    if icon_path.exists() {
                        let data = tokio::fs::read(&icon_path).await?;
                        let filename = icon_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        Some((data, filename))
                    } else {
                        warn!("Game pass icon not found: {:?}", icon_path);
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            client
                .update_game_pass_with_icon(
                    universe_id,
                    id,
                    &serde_json::Value::Object(patch),
                    image_data,
                )
                .await
                .with_context(|| format!("Failed to update game pass '{}'", pass.name))?;
            info!(
                "  [UPDATED] Game Pass '{}' (ID: {}) - updated: {}",
                pass.name,
                id,
                changes.join(", ")
            );
            updated_count += 1;
        } else {
            info!(
                "  [SKIP] Game Pass '{}' (ID: {}) - no changes detected",
                pass.name, id
            );
            skipped_count += 1;
        }

        // Update State after successful sync
        if !dry_run && id != 0 {
            state.update_game_pass(
                id,
                pass.name.clone(),
                pass.description.clone(),
                pass.price.map(|p| p as u64),
                pass.is_for_sale,
                icon_hash.clone(),
                asset_id,
            );
            // Saved after every create or update, so a later failure can't
            // lose it (the yml already has the id).
            if did_create || has_changes {
                state
                    .save(lock_root(config_path), config.env.as_deref())
                    .context("Failed to save the lock file")?;
            }
        }
    }

    info!(
        "Game Passes Summary: {} created, {} updated, {} skipped (unchanged)",
        created_count, updated_count, skipped_count
    );
    Ok(())
}

async fn sync_developer_products(
    universe_id: u64,
    config: &RblxSyncConfig,
    state: &mut SyncState,
    client: &RobloxClient,
    dry_run: bool,
    config_path: &Path,
) -> Result<()> {
    info!("Syncing Developer Products...");

    let mut created_count = 0;
    let mut updated_count = 0;
    let mut skipped_count = 0;

    let existing = if !dry_run {
        client.list_developer_products(universe_id, None).await?
    } else {
        match client.list_developer_products(universe_id, None).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Dry Run: Failed to list developer products: {}", e);
                crate::api::ListResponse {
                    data: vec![],
                    next_page_cursor: None,
                }
            }
        }
    };

    let mut remote_map: HashMap<String, (String, u64)> = HashMap::new();
    for item in &existing.data {
        log::debug!("Developer product item from API: {}", item);
        let id = item["id"]
            .as_u64()
            .or_else(|| item["productId"].as_u64())
            .or_else(|| item["developerProductId"].as_u64())
            .or_else(|| item["id"].as_str().and_then(|s| s.parse().ok()))
            .or_else(|| item["productId"].as_str().and_then(|s| s.parse().ok()));

        if let (Some(name), Some(id)) = (item["name"].as_str(), id) {
            log::debug!("Found developer product: {} with ID: {}", name, id);
            remote_map.insert(name.to_lowercase(), (name.to_string(), id));
        }
    }

    for prod in &config.developer_products {
        // Match precedence: an explicit `id` is authoritative (never create);
        // otherwise fall back to case-insensitive name matching.
        let state_lookup = match prod.id {
            Some(id) => state.developer_products.get(&id).map(|s| (id, s)),
            None => state.find_developer_product_by_name(&prod.name),
        };
        let state_entry = state_lookup.map(|(_, s)| s);
        let id_adopt = prod.id.is_some() && state_entry.is_none();
        let mut did_create = false;
        let mut asset_id = None;
        let mut icon_hash = None;
        let mut icon_changed = false;
        let mut changes: Vec<&str> = Vec::new();

        // Check for metadata changes (name, description, price)
        if let Some(entry) = state_entry {
            if entry.name != prod.name {
                changes.push("name");
            }
            if entry.description.as_ref() != prod.description.as_ref() {
                changes.push("description");
            }
            if entry.price != Some(prod.price as u64) {
                changes.push("price");
            }
        } else if id_adopt || remote_map.contains_key(&prod.name.to_lowercase()) {
            // Adopting a pre-existing remote resource with no state entry: reconcile all
            // configured fields with a single PATCH since remote values are unknown.
            changes.push("name");
            changes.push("price");
            if prod.description.is_some() {
                changes.push("description");
            }
        }

        // Determine ID. An explicit config `id` is authoritative and never
        // creates; otherwise state-by-name -> remote-by-name -> create.
        let state_id = state_lookup.map(|(id, _)| id);
        let remote_entry = remote_map.get(&prod.name.to_lowercase());
        let is_new = prod.id.is_none() && state_id.is_none() && remote_entry.is_none();

        if let Some(icon_path_str) = &prod.icon {
            let icon_path = Path::new(&config.assets_dir).join(icon_path_str);
            let current_hash = calculate_file_hash(&icon_path).await?;
            let stored_hash = state_entry.and_then(|s| s.icon_hash.as_ref());

            if stored_hash == Some(&current_hash) {
                asset_id = state_entry.and_then(|s| s.icon_asset_id);
                icon_hash = Some(current_hash);
                icon_changed = false;
            } else {
                // Sent as a file with the create or update request below,
                // which makes Roblox's own icon asset.
                icon_hash = Some(current_hash);
                icon_changed = true;
                changes.push("icon");
            }
        }
        let has_changes = !changes.is_empty();

        let id = if let Some(cid) = prod.id {
            cid
        } else if let Some(sid) = state_id {
            sid
        } else if let Some((_, rid)) = remote_entry {
            *rid
        } else if dry_run {
            info!(
                "  [CREATE] Developer Product '{}' - would create with: name, price, description{}",
                prod.name,
                if prod.icon.is_some() { ", icon" } else { "" }
            );
            created_count += 1;
            0
        } else {
            let body = serde_json::json!({
                "name": prod.name,
                "price": prod.price,
                "description": prod.description.clone().unwrap_or_default(),
            });
            let image = match &prod.icon {
                Some(icon) => Some(read_icon(&Path::new(&config.assets_dir).join(icon)).await?),
                None => None,
            };
            let resp = client
                .create_developer_product(universe_id, &body, image)
                .await
                .with_context(|| format!("Failed to create developer product '{}'", prod.name))?;
            // Same as game-pass create: the endpoint returns `productId`.
            // Legacy field shapes covered for resilience.
            let new_id = resp["id"]
                .as_u64()
                .or_else(|| resp["productId"].as_u64())
                .or_else(|| resp["developerProductId"].as_u64())
                .or_else(|| resp["ProductId"].as_u64())
                .ok_or_else(|| anyhow!("Created product has no ID. Response: {}", resp))?;
            if prod.icon.is_some() {
                asset_id = resp["iconImageAssetId"].as_u64();
            }
            info!("  [CREATED] Developer Product '{}' (ID: {}) - created with: name, price, description{}",
                prod.name, new_id,
                if prod.icon.is_some() { ", icon" } else { "" });
            created_count += 1;
            did_create = true;
            new_id
        };
        // Persist a confirmed id right away (see passes).
        let confirmed = did_create || remote_map.values().any(|(_, rid)| *rid == id);
        if prod.id.is_none() && id != 0 && !dry_run && confirmed {
            write_back_id(
                config_path,
                config.env.as_deref(),
                "developer_products",
                &prod.name,
                id,
            )?;
        }

        // Update Remote (Idempotent PATCH) - only if has changes
        if is_new {
            // Already created above
        } else if dry_run {
            if has_changes {
                info!(
                    "  [UPDATE] Developer Product '{}' (ID: {}) - would update: {}",
                    prod.name,
                    id,
                    changes.join(", ")
                );
                updated_count += 1;
            } else {
                info!(
                    "  [SKIP] Developer Product '{}' (ID: {}) - no changes detected",
                    prod.name, id
                );
                skipped_count += 1;
            }
        } else if has_changes {
            let mut patch = serde_json::Map::new();
            patch.insert("name".to_string(), prod.name.clone().into());
            patch.insert("price".to_string(), prod.price.into());
            if let Some(d) = &prod.description {
                patch.insert("description".to_string(), d.clone().into());
            }

            // Read image file if icon changed
            let image_data = if icon_changed {
                if let Some(icon_path_str) = &prod.icon {
                    let icon_path = Path::new(&config.assets_dir).join(icon_path_str);
                    if icon_path.exists() {
                        let data = tokio::fs::read(&icon_path).await?;
                        let filename = icon_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        Some((data, filename))
                    } else {
                        warn!("Developer product icon not found: {:?}", icon_path);
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            client
                .update_developer_product_with_icon(
                    universe_id,
                    id,
                    &serde_json::Value::Object(patch),
                    image_data,
                )
                .await
                .with_context(|| format!("Failed to update developer product '{}'", prod.name))?;
            info!(
                "  [UPDATED] Developer Product '{}' (ID: {}) - updated: {}",
                prod.name,
                id,
                changes.join(", ")
            );
            updated_count += 1;
        } else {
            info!(
                "  [SKIP] Developer Product '{}' (ID: {}) - no changes detected",
                prod.name, id
            );
            skipped_count += 1;
        }

        // Update State after successful sync
        if !dry_run && id != 0 {
            state.update_developer_product(
                id,
                prod.name.clone(),
                prod.description.clone(),
                Some(prod.price as u64),
                icon_hash,
                asset_id,
            );
            if did_create || has_changes {
                state
                    .save(lock_root(config_path), config.env.as_deref())
                    .context("Failed to save the lock file")?;
            }
        }
    }

    info!(
        "Developer Products Summary: {} created, {} updated, {} skipped (unchanged)",
        created_count, updated_count, skipped_count
    );
    Ok(())
}

/// `budget` is what [`preflight`] read: badges are created free while
/// `free_left` lasts, then at [`BADGE_COST_ROBUX`] only with `allow_paid`.
async fn sync_badges(
    universe_id: u64,
    config: &RblxSyncConfig,
    state: &mut SyncState,
    client: &RobloxClient,
    dry_run: bool,
    config_path: &Path,
    mut budget: BadgeBudget,
) -> Result<()> {
    info!("Syncing Badges...");

    let mut created_count = 0;
    let mut updated_count = 0;
    let mut skipped_count = 0;

    let existing = if !dry_run {
        client.list_badges(universe_id, None).await?
    } else {
        match client.list_badges(universe_id, None).await {
            Ok(r) => r,
            Err(e) => {
                warn!("Dry Run: Failed to list badges: {}", e);
                crate::api::ListResponse {
                    data: vec![],
                    next_page_cursor: None,
                }
            }
        }
    };

    let mut remote_map: HashMap<String, (String, u64)> = HashMap::new();
    for item in existing.data {
        if let (Some(name), Some(id)) = (item["name"].as_str(), item["id"].as_u64()) {
            remote_map.insert(name.to_lowercase(), (name.to_string(), id));
        }
    }
    log::debug!(
        "Badges: {} found remotely: {:?}",
        remote_map.len(),
        remote_map
            .values()
            .map(|(n, id)| (n, id))
            .collect::<Vec<_>>()
    );

    for badge in &config.badges {
        // Match precedence: an explicit `id` is authoritative (never create);
        // otherwise fall back to case-insensitive name matching.
        let state_lookup = match badge.id {
            Some(id) => state.badges.get(&id).map(|s| (id, s)),
            None => state.find_badge_by_name(&badge.name),
        };
        let state_entry = state_lookup.map(|(_, s)| s);
        let id_adopt = badge.id.is_some() && state_entry.is_none();
        let mut did_create = false;
        let mut changes: Vec<&str> = Vec::new();

        // Check for metadata changes (name, description, is_enabled)
        if let Some(entry) = state_entry {
            if entry.name != badge.name {
                changes.push("name");
            }
            if entry.description.as_ref() != badge.description.as_ref() {
                changes.push("description");
            }
            if entry.is_enabled != badge.is_enabled {
                changes.push("is_enabled");
            }
        } else if id_adopt || remote_map.contains_key(&badge.name.to_lowercase()) {
            // Adopting a pre-existing remote resource with no state entry: reconcile all
            // configured fields with a single PATCH since remote values are unknown.
            changes.push("name");
            if badge.description.is_some() {
                changes.push("description");
            }
            if badge.is_enabled.is_some() {
                changes.push("is_enabled");
            }
        }

        // Prepare icon data if provided
        let icon_data = if let Some(icon_path_str) = &badge.icon {
            let icon_path = Path::new(&config.assets_dir).join(icon_path_str);
            if icon_path.exists() {
                let data = tokio::fs::read(&icon_path).await?;
                let filename = icon_path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();

                let mut hasher = Sha256::new();
                hasher.update(&data);
                let hash = format!("{:x}", hasher.finalize());

                Some((data, filename, hash))
            } else {
                warn!("Badge icon not found: {:?}", icon_path);
                None
            }
        } else {
            None
        };

        // Check if icon has changed
        let icon_changed = if let Some((_, _, new_hash)) = &icon_data {
            let stored_hash = state_entry.and_then(|s| s.icon_hash.as_ref());
            if stored_hash != Some(new_hash) {
                changes.push("icon");
                true
            } else {
                false
            }
        } else {
            false
        };

        // Determine ID. An explicit config `id` is authoritative and never
        // creates; otherwise state-by-name -> remote-by-name -> create.
        let state_id = state_lookup.map(|(id, _)| id);
        let remote_entry = remote_map.get(&badge.name.to_lowercase());
        let is_new = badge.id.is_none() && state_id.is_none() && remote_entry.is_none();
        let has_changes = !changes.is_empty();
        log::debug!(
            "Badge match '{}' (lowercased key {:?}): config_id={:?} lock_match={} remote_match={} -> {}",
            badge.name,
            badge.name.to_lowercase(),
            badge.id,
            state_id.is_some(),
            remote_entry.is_some(),
            if is_new { "CREATE" } else { "adopt/patch" }
        );
        // Roblox's badge list omits DISABLED badges, so a same-named disabled
        // badge already on Roblox is invisible here and we'd create a duplicate.
        // Warn so the user can adopt it by id instead (run `import --badge-id`).
        if is_new {
            let adopt = match &config.env {
                Some(env) => format!("add `ids: {{ {}: <id> }}` to its entry", env),
                None => {
                    "add its `id:` to rblxsync.yml (e.g. via `rblxsync import --badge-id <id>`)"
                        .to_string()
                }
            };
            warn!(
                "Badge '{}' looks new and will be created. NOTE: Roblox cannot list disabled badges, so if a badge with this name already exists but is disabled, this WILL create a duplicate. To adopt the existing one, {}.",
                badge.name, adopt
            );
        }

        let id = if let Some(cid) = badge.id {
            cid
        } else if let Some(sid) = state_id {
            sid
        } else if let Some((_, rid)) = remote_entry {
            *rid
        } else if dry_run {
            let cost = budget.next_cost();
            refuse_unpaid_badge(&badge.name, cost, budget.allow_paid)?;
            info!(
                "  [CREATE] Badge '{}' - would create with: name, description{} ({})",
                badge.name,
                if badge.icon.is_some() { ", icon" } else { "" },
                badge_cost_label(cost)
            );
            budget.spend_one();
            created_count += 1;
            0
        } else {
            // Roblox requires an icon to CREATE a badge: the legacy create
            // endpoint rejects a missing/empty image with code 11 ("The badge
            // icon is invalid."). Fail early with a clear, badge-named message
            // instead of forwarding the cryptic 400.
            if icon_data.is_none() {
                return Err(anyhow!(
                    "Badge '{}' cannot be created without an icon - Roblox requires one. \
                     Set its `icon:` to an existing image file under assets_dir ('{}').",
                    badge.name,
                    config.assets_dir
                ));
            }

            // Sent as `expectedCost`: Roblox refuses, without charging, a
            // create whose real cost differs, so a stale quota can't spend
            // Robux.
            let expected_cost = budget.next_cost().ok_or_else(|| {
                anyhow!(
                    "Badge '{}' was not created: today's free badge quota wasn't read, so its cost is unknown. Run again.",
                    badge.name
                )
            })?;
            refuse_unpaid_badge(&badge.name, Some(expected_cost), budget.allow_paid)?;

            let image_for_create = icon_data
                .as_ref()
                .map(|(data, filename, _)| (data.clone(), filename.clone()));

            let result = client
                .create_badge(
                    universe_id,
                    &badge.name,
                    badge.description.as_deref().unwrap_or(""),
                    image_for_create,
                    config.badge_payment_source.as_deref(),
                    expected_cost,
                )
                .await;

            let resp = match result {
                Ok(r) => r,
                Err(e) => {
                    let err_str = e.to_string();
                    if err_str.contains("Payment source is invalid")
                        || err_str.contains("code\":16")
                    {
                        error!(
                            "Badge '{}' creation failed: Payment source is required.",
                            badge.name
                        );
                        error!("");
                        error!("New badges need a payment source, the wallet a badge past the free daily quota is paid from. Add one of these to your rblxsync.yml:");
                        error!("");
                        error!("  badge_payment_source: \"user\"   # Pay from your user account");
                        error!("  # OR");
                        error!("  badge_payment_source: \"group\"  # Pay from group funds");
                        error!("");
                        return Err(anyhow!(
                            "Badge '{}' creation requires badge_payment_source configuration",
                            badge.name
                        ));
                    }
                    if err_str.contains("badge icon is invalid") || err_str.contains("code\":11") {
                        return Err(anyhow!(
                            "Badge '{}' creation failed: Roblox rejected the icon. Provide a valid \
                             square image (PNG/JPEG, e.g. 512x512) via its `icon:` field. ({})",
                            badge.name,
                            e
                        ));
                    }
                    if err_str.contains("code\":18") {
                        return Err(anyhow!(
                            "Badge '{}' was not created: Roblox says it doesn't cost the {} Robux rblxsync expected, so nothing was charged. \
                             The free badge quota may have changed during the run; run again to read it. ({})",
                            badge.name,
                            expected_cost,
                            e
                        ));
                    }
                    if err_str.contains("code\":17") {
                        return Err(anyhow!(
                            "Badge '{}' was not created: the payment source doesn't have the {} Robux it costs. ({})",
                            badge.name,
                            expected_cost,
                            e
                        ));
                    }
                    return Err(anyhow!("Badge '{}' creation failed: {}", badge.name, e));
                }
            };

            // Badge create response shapes: `id` historically; legacy badge
            // upload paths return `badgeId` or `assetId`. Covering all so
            // future Roblox changes don't silently leak the create.
            let new_id = resp["id"]
                .as_u64()
                .or_else(|| resp["badgeId"].as_u64())
                .or_else(|| resp["assetId"].as_u64())
                .ok_or_else(|| anyhow!("Created badge has no ID. Response: {}", resp))?;
            budget.spend_one();
            info!(
                "  [CREATED] Badge '{}' (ID: {}) - created with: name, description{} ({})",
                badge.name,
                new_id,
                if badge.icon.is_some() { ", icon" } else { "" },
                badge_cost_label(Some(expected_cost))
            );
            created_count += 1;
            // Roblox's badge create endpoint 500s when called back-to-back
            // while it's still processing the per-badge 100 Robux charge
            // and asset commits server-side. A short breather between
            // creates lets the loop keep moving instead of failing on
            // every-other badge and requiring multiple sync reruns to
            // get through a wave.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            did_create = true;
            new_id
        };
        // Persist a confirmed id right away (see passes).
        let confirmed = did_create || remote_map.values().any(|(_, rid)| *rid == id);
        if badge.id.is_none() && id != 0 && !dry_run && confirmed {
            write_back_id(
                config_path,
                config.env.as_deref(),
                "badges",
                &badge.name,
                id,
            )?;
        }

        // Update state with icon hash
        let icon_hash = icon_data.as_ref().map(|(_, _, hash)| hash.clone());

        // Update Remote (Idempotent PATCH) - only if has changes
        if is_new {
            // Already created above
        } else if dry_run {
            if has_changes {
                info!(
                    "  [UPDATE] Badge '{}' (ID: {}) - would update: {}",
                    badge.name,
                    id,
                    changes.join(", ")
                );
                updated_count += 1;
            } else {
                info!(
                    "  [SKIP] Badge '{}' (ID: {}) - no changes detected",
                    badge.name, id
                );
                skipped_count += 1;
            }
        } else if has_changes {
            let mut patch = serde_json::Map::new();
            patch.insert("name".to_string(), badge.name.clone().into());
            if let Some(d) = &badge.description {
                patch.insert("description".to_string(), d.clone().into());
            }
            if let Some(e) = badge.is_enabled {
                patch.insert("enabled".to_string(), e.into());
            }

            client
                .update_badge(id, &serde_json::Value::Object(patch))
                .await
                .with_context(|| format!("Failed to update badge '{}'", badge.name))?;

            // Update icon if it changed
            if icon_changed {
                if let Some((data, filename, _)) = &icon_data {
                    client
                        .update_badge_icon(id, data.clone(), filename)
                        .await
                        .with_context(|| {
                            format!("Failed to update the icon of badge '{}'", badge.name)
                        })?;
                }
            }
            info!(
                "  [UPDATED] Badge '{}' (ID: {}) - updated: {}",
                badge.name,
                id,
                changes.join(", ")
            );
            updated_count += 1;
        } else {
            info!(
                "  [SKIP] Badge '{}' (ID: {}) - no changes detected",
                badge.name, id
            );
            skipped_count += 1;
        }

        // Update State after successful sync
        if !dry_run && id != 0 {
            state.update_badge(
                id,
                badge.name.clone(),
                badge.description.clone(),
                badge.is_enabled,
                icon_hash.clone(),
                None,
            );
            if did_create || has_changes {
                state
                    .save(lock_root(config_path), config.env.as_deref())
                    .context("Failed to save the lock file")?;
            }
        }
    }

    info!(
        "Badges Summary: {} created, {} updated, {} skipped (unchanged)",
        created_count, updated_count, skipped_count
    );
    if created_count > 0 {
        if let Some(left) = budget.free_left {
            info!(
                "Free badges left today{}: {} (resets 00:00 UTC)",
                if dry_run { " after a real run" } else { "" },
                left
            );
        }
    }
    Ok(())
}

/// Syncs each place's name, description and server size. An entry with no id in
/// this universe is created with `create: true`, else skipped. Each place is
/// read first and only the fields that differ are sent: Roblox refuses any
/// update while a place is open in Team Create, so a PATCH that changes
/// nothing could still fail the run.
async fn sync_places(
    universe_id: u64,
    config: &RblxSyncConfig,
    client: &RobloxClient,
    dry_run: bool,
    config_path: &Path,
) -> Result<()> {
    let places: Vec<&PlaceConfig> = config.places.iter().filter(|p| p.has_settings()).collect();
    if places.is_empty() {
        return Ok(());
    }
    info!("Syncing Places...");

    let mut updated_count = 0;
    let mut skipped_count = 0;
    for place in places {
        let place_id = match (place.place_id, &place.name) {
            (Some(id), _) => id,
            (None, Some(name)) if place.create => {
                match add_place(universe_id, name, config, client, dry_run, config_path).await? {
                    Some(id) => id,
                    None => {
                        updated_count += 1;
                        continue;
                    }
                }
            }
            _ => {
                warn!(
                    "  [SKIP] Place {} - {}",
                    place.label(),
                    missing_place_id(config, place)
                );
                skipped_count += 1;
                continue;
            }
        };
        if sync_place(universe_id, place_id, place, client, dry_run).await? {
            updated_count += 1;
        } else {
            skipped_count += 1;
        }
    }

    info!(
        "Places Summary: {} updated, {} skipped (unchanged)",
        updated_count, skipped_count
    );
    Ok(())
}

/// Finds or creates the place of a `create: true` entry and writes its id into
/// the config. A place already called that, and listed by no other entry, is
/// taken over instead of making a second one. Returns `None` when a dry run
/// would create it.
async fn add_place(
    universe_id: u64,
    name: &str,
    config: &RblxSyncConfig,
    client: &RobloxClient,
    dry_run: bool,
    config_path: &Path,
) -> Result<Option<u64>> {
    let existing = match client.list_places(universe_id).await {
        Ok(places) => places,
        Err(e) if dry_run => {
            warn!(
                "Dry Run: could not list places (assuming '{}' is new): {:#}",
                name, e
            );
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    let claimed = |id: u64| config.places.iter().any(|p| p.place_id == Some(id));
    let found = existing
        .iter()
        .find(|(id, n)| n.to_lowercase() == name.to_lowercase() && !claimed(*id))
        .map(|(id, _)| *id);

    let id = match found {
        Some(id) => {
            info!("  [FOUND] Place '{}' (ID: {}) - matched by name", name, id);
            id
        }
        None if dry_run => {
            info!("  [CREATE] Place '{}' - would create", name);
            return Ok(None);
        }
        None => {
            let id = client.create_place(universe_id).await.with_context(|| {
                format!(
                    "Failed to create place '{}' (needs universe.place:write)",
                    name
                )
            })?;
            info!("  [CREATED] Place '{}' (ID: {})", name, id);
            id
        }
    };
    if !dry_run {
        write_back_id(
            config_path,
            config.env.as_deref(),
            "places",
            config.name_in_file(name),
            id,
        )?;
    }
    // A new place answers 404 for a moment.
    if found.is_none() {
        for _ in 0..15 {
            if client.get_place(universe_id, id).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }
    Ok(Some(id))
}

/// Syncs one place's name, description and server size: reads it, then sends
/// only the fields that differ. Returns whether anything changed (or would,
/// in a dry run).
async fn sync_place(
    universe_id: u64,
    place_id: u64,
    place: &PlaceConfig,
    client: &RobloxClient,
    dry_run: bool,
) -> Result<bool> {
    let label = place.label();
    let remote = match client.get_place(universe_id, place_id).await {
        Ok(remote) => remote,
        Err(e) if dry_run => {
            warn!(
                "Dry Run: Failed to read place {} (likely due to invalid credentials/universe): {}",
                place_id, e
            );
            serde_json::Value::Null
        }
        Err(e) => {
            return Err(e.context(format!(
                "Failed to read place {} in universe {}",
                place_id, universe_id
            )))
        }
    };

    let mut fields = serde_json::Map::new();
    let mut changes: Vec<&str> = Vec::new();
    if let Some(name) = &place.name {
        if remote["displayName"].as_str() != Some(name.as_str()) {
            fields.insert("displayName".to_string(), name.clone().into());
            changes.push("name");
        }
    }
    if let Some(description) = &place.description {
        if remote["description"].as_str() != Some(description.as_str()) {
            fields.insert("description".to_string(), description.clone().into());
            changes.push("description");
        }
    }
    if let Some(size) = place.server_size {
        if remote["serverSize"].as_u64() != Some(u64::from(size)) {
            fields.insert("serverSize".to_string(), size.into());
            changes.push("server_size");
        }
    }

    if fields.is_empty() {
        info!(
            "  [SKIP] Place {} (ID: {}) - no changes detected",
            label, place_id
        );
        return Ok(false);
    }
    if dry_run {
        info!(
            "  [UPDATE] Place {} (ID: {}) - would update: {}",
            label,
            place_id,
            changes.join(", ")
        );
        return Ok(true);
    }
    if let Err(e) = client.update_place(universe_id, place_id, &fields).await {
        let hint = match e.to_string() {
            s if s.contains("409") => ": it's open in Team Create. Close the session and run again",
            s if s.contains("403") => ": the API key needs the universe.place:write scope",
            _ => "",
        };
        return Err(e.context(format!(
            "Failed to update place {} (ID: {}){}",
            label, place_id, hint
        )));
    }
    info!(
        "  [UPDATED] Place {} (ID: {}) - updated: {}",
        label,
        place_id,
        changes.join(", ")
    );
    Ok(true)
}

/// Refuses a badge that would cost Robux unless `--allow-paid-badges` was
/// passed.
fn refuse_unpaid_badge(name: &str, cost: Option<u64>, allow_paid: bool) -> Result<()> {
    match cost {
        Some(robux) if robux > 0 && !allow_paid => Err(anyhow!(
            "Badge '{}' would cost {} Robux, past today's free badge quota, so it was not created. \
             Wait for the reset at 00:00 UTC, or rerun with --allow-paid-badges to pay",
            name,
            robux
        )),
        _ => Ok(()),
    }
}

/// How a badge create is paid for, for the create log lines.
fn badge_cost_label(cost: Option<u64>) -> String {
    match cost {
        Some(0) => "free, from today's quota".to_string(),
        Some(robux) => format!("costs {} Robux", robux),
        None => "cost unknown: the free badge quota wasn't read".to_string(),
    }
}

/// Sale state a new game pass is created with. Roblox creates a pass off sale
/// unless the request says otherwise, so a priced pass goes on sale unless the
/// config sets `is_for_sale: false`.
fn new_pass_for_sale(pass: &GamePassConfig) -> Option<bool> {
    pass.is_for_sale.or(match pass.price {
        Some(price) if price > 0 => Some(true),
        _ => None,
    })
}

/// Fields a new game pass is created with, for the create log lines.
fn new_pass_fields(pass: &GamePassConfig) -> String {
    let mut fields = String::from("name, description");
    if pass.price.is_some() {
        fields.push_str(", price");
    }
    match new_pass_for_sale(pass) {
        Some(true) => fields.push_str(", on sale"),
        Some(false) => fields.push_str(", off sale"),
        None => {}
    }
    if pass.icon.is_some() {
        fields.push_str(", icon");
    }
    fields
}

/// An icon file's bytes and file name, for a multipart upload.
pub(crate) async fn read_icon(path: &Path) -> Result<(Vec<u8>, String)> {
    let data = tokio::fs::read(path)
        .await
        .with_context(|| format!("Failed to read icon {:?}", path))?;
    let filename = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    Ok((data, filename))
}

/// Check for duplicate names (case-insensitive) in a list
fn check_for_duplicates(names: &[&str], resource_type: &str) -> Result<()> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut duplicates: Vec<String> = Vec::new();

    for name in names {
        let lower = name.to_lowercase();
        if seen.contains(&lower) {
            duplicates.push((*name).to_string());
        } else {
            seen.insert(lower);
        }
    }

    if !duplicates.is_empty() {
        return Err(anyhow!(
            "Duplicate {} names found (names must be unique, case-insensitive): {:?}",
            resource_type,
            duplicates
        ));
    }

    Ok(())
}

/// Calculate SHA-256 hash of a file
pub(crate) async fn calculate_file_hash(path: &Path) -> Result<String> {
    if !path.exists() {
        return Err(anyhow!("File not found: {:?}", path));
    }
    let content = tokio::fs::read(path).await?;
    let mut hasher = Sha256::new();
    hasher.update(&content);
    Ok(format!("{:x}", hasher.finalize()))
}

/// Escape special characters for embedding in a Luau/Lua string literal.
/// Mirrors `escape_luau_string` in `src/output.rs`.
fn escape_lua_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

pub async fn export(
    config: RblxSyncConfig,
    client: RobloxClient,
    output: Option<String>,
    format_lua: bool,
) -> Result<()> {
    let universe_id = config.universe.id;

    info!("Exporting universe {}...", universe_id);
    // Fetch all data
    let passes = client.list_game_passes(universe_id, None).await?;
    let products = client.list_developer_products(universe_id, None).await?;
    let badges = client.list_badges(universe_id, None).await?;

    // Generate output
    // Simple Luau table generation
    let mut lua = String::from("return {\n");

    lua.push_str("  game_passes = {\n");
    for item in passes.data {
        lua.push_str("    {\n");
        if let Some(n) = item["name"].as_str() {
            lua.push_str(&format!("      name = \"{}\",\n", escape_lua_string(n)));
        }
        if let Some(id) = item["id"].as_u64() {
            lua.push_str(&format!("      id = {},\n", id));
            // The list has no prices; each pass's detail does.
            let detail = client.get_game_pass(universe_id, id).await?;
            if let Some(p) = detail["priceInformation"]["defaultPriceInRobux"].as_u64() {
                lua.push_str(&format!("      price = {},\n", p));
            }
        }
        lua.push_str("    },\n");
    }
    lua.push_str("  },\n");

    lua.push_str("  developer_products = {\n");
    for item in products.data {
        lua.push_str("    {\n");
        if let Some(n) = item["name"].as_str() {
            lua.push_str(&format!("      name = \"{}\",\n", escape_lua_string(n)));
        }
        // The product list names its id `productId`.
        if let Some(id) = item["productId"].as_u64().or(item["id"].as_u64()) {
            lua.push_str(&format!("      id = {},\n", id));
        }
        if let Some(p) = item["priceInformation"]["defaultPriceInRobux"].as_u64() {
            lua.push_str(&format!("      price = {},\n", p));
        }
        lua.push_str("    },\n");
    }
    lua.push_str("  },\n");

    lua.push_str("  badges = {\n");
    for item in badges.data {
        lua.push_str("    {\n");
        if let Some(n) = item["name"].as_str() {
            lua.push_str(&format!("      name = \"{}\",\n", escape_lua_string(n)));
        }
        if let Some(id) = item["id"].as_u64() {
            lua.push_str(&format!("      id = {},\n", id));
        }
        lua.push_str("    },\n");
    }
    lua.push_str("  },\n");

    lua.push_str("}\n");

    let out_path = output.unwrap_or_else(|| {
        if format_lua {
            "config.lua".to_string()
        } else {
            "config.luau".to_string()
        }
    });
    std::fs::write(&out_path, lua)?;
    info!("Exported to {}", out_path);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::multipart_field;
    use crate::config::{BadgeConfig, GamePassConfig, UniverseConfig};
    use serde_json::json;
    use wiremock::matchers::{body_json, body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> RobloxClient {
        RobloxClient::with_base_url("test-key".to_string(), server.uri())
    }

    fn base_config() -> RblxSyncConfig {
        RblxSyncConfig {
            assets_dir: "assets".to_string(),
            creator: None,
            universe: UniverseConfig {
                id: 1,
                name: None,
                description: None,
                icon: None,
                genre: None,
                playable_devices: None,
                max_players: None,
                private_server_cost: None,
            },
            game_passes: vec![],
            developer_products: vec![],
            badges: vec![],
            places: vec![],
            thumbnails: Default::default(),
            badge_payment_source: None,
            output_path: None,
            environments: Default::default(),
            env: None,
        }
    }

    fn game_pass(name: &str, price: Option<u32>) -> GamePassConfig {
        GamePassConfig {
            id: None,
            ids: Default::default(),
            name: name.to_string(),
            description: None,
            price,
            icon: None,
            is_for_sale: None,
        }
    }

    /// Empty game-passes list endpoint (so list_game_passes returns no remote entries).
    async fn mount_empty_game_pass_list(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": [], "nextPageCursor": null})),
            )
            .mount(server)
            .await;
    }

    // (a) Adopting a remotely-existing game pass with no state entry triggers a
    // reconciling PATCH (not SKIP).
    #[tokio::test]
    async fn adopt_remote_game_pass_triggers_patch() {
        let server = MockServer::start().await;
        let lock_dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": [{"id": 42, "name": "VIP Pass"}], "nextPageCursor": null}),
            ))
            .mount(&server)
            .await;
        let patch = Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 42})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut config = base_config();
        config.game_passes = vec![game_pass("VIP Pass", Some(100))];
        let mut state = SyncState::default();

        sync_game_passes(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            &lock_dir.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        // The PATCH must have happened, and state now records the adopted ID.
        drop(patch);
        assert!(state.find_game_pass_by_name("VIP Pass").is_some());
        assert_eq!(state.find_game_pass_by_name("VIP Pass").unwrap().0, 42);
    }

    // (b) A no-change run (state already matches config) produces no PATCH.
    #[tokio::test]
    async fn no_change_game_pass_does_not_patch() {
        let server = MockServer::start().await;
        mount_empty_game_pass_list(&server).await;
        // Any PATCH would 500 and fail the run.
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let mut config = base_config();
        config.game_passes = vec![game_pass("VIP Pass", Some(100))];
        let mut state = SyncState::default();
        // Seed state to exactly match config.
        state.update_game_pass(7, "VIP Pass".to_string(), None, Some(100), None, None, None);

        sync_game_passes(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            Path::new("/nonexistent/rblxsync.yml"),
        )
        .await
        .unwrap();
    }

    // (c) Universe settings go through Open Cloud: only the fields that differ
    // from Roblox are sent, and the name lands on the root place.
    #[tokio::test]
    async fn universe_settings_patch_only_changed_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rootPlace": "universes/1/places/777",
                "desktopEnabled": true,
                "mobileEnabled": false,
                "tabletEnabled": false,
                "consoleEnabled": false,
                "vrEnabled": false,
                "privateServerPriceRobux": 50
            })))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/cloud/v2/universes/1"))
            .and(query_param(
                "updateMask",
                "mobileEnabled,privateServerPriceRobux",
            ))
            // In the mask but not the body: Roblox clears it, and refuses `null`.
            .and(body_json(json!({"mobileEnabled": true})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1/places/777"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"displayName": "Old", "serverSize": 20})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/cloud/v2/universes/1/places/777"))
            .and(query_param("updateMask", "displayName"))
            .and(body_json(json!({"displayName": "My Game"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = base_config();
        config.universe.name = Some("My Game".to_string());
        config.universe.max_players = Some(20);
        config.universe.playable_devices = Some(vec!["Computer".into(), "phone".into()]);
        config.universe.private_server_cost = Some(PrivateServerCost::Disabled);
        let mut state = SyncState::default();
        sync_universe_settings(1, &config, &mut state, &client(&server), false)
            .await
            .unwrap();

        let u = state.universe.as_ref().unwrap();
        assert_eq!(u.max_players, Some(20));
        assert_eq!(u.private_server_cost.as_deref(), Some("disabled"));
    }

    // A private server price that already matches is never resent: any price
    // change cancels every private server subscription.
    #[tokio::test]
    async fn universe_settings_skip_unchanged_private_server_price() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"privateServerPriceRobux": 0})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(0)
            .mount(&server)
            .await;

        let mut config = base_config();
        config.universe.private_server_cost = Some(PrivateServerCost::Free);
        sync_universe_settings(
            1,
            &config,
            &mut SyncState::default(),
            &client(&server),
            false,
        )
        .await
        .unwrap();
    }

    #[test]
    fn validate_rejects_unknown_device() {
        let mut config = base_config();
        config.universe.playable_devices = Some(vec!["computer".into(), "fridge".into()]);
        let msg = validate(&config).unwrap_err().to_string();
        assert!(msg.contains("fridge"), "{}", msg);
    }

    // Roblox refuses price 0 on create, so validate stops it before a run.
    #[test]
    fn validate_rejects_a_zero_price() {
        let mut config = base_config();
        config.game_passes = vec![game_pass("Free Pass", Some(0))];
        let msg = validate(&config).unwrap_err().to_string();
        assert!(
            msg.contains("Free Pass") && msg.contains("at least 1"),
            "{}",
            msg
        );

        let mut config = base_config();
        config.developer_products = vec![DeveloperProductConfig {
            id: None,
            ids: Default::default(),
            name: "Nothing".to_string(),
            description: None,
            price: 0,
            icon: None,
            is_active: None,
        }];
        let msg = validate(&config).unwrap_err().to_string();
        assert!(
            msg.contains("Nothing") && msg.contains("at least 1"),
            "{}",
            msg
        );
    }

    // A pass with no price is created without one: Roblox refuses `price: 0`.
    #[tokio::test]
    async fn create_game_pass_without_a_price_sends_none() {
        let server = MockServer::start().await;
        mount_empty_game_pass_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"gamePassId": 6})))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let mut config = base_config();
        config.game_passes = vec![game_pass("Supporter", None)];
        sync_game_passes(
            1,
            &config,
            &mut SyncState::default(),
            &client(&server),
            false,
            &dir.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        let creates = bodies(&server, "POST", "/game-passes/v1/universes/1/game-passes").await;
        assert_eq!(
            multipart_field(&creates[0], "name").as_deref(),
            Some("Supporter")
        );
        assert_eq!(multipart_field(&creates[0], "price"), None);
        assert_eq!(multipart_field(&creates[0], "isForSale"), None);
    }

    // (d) export escapes quotes and backslashes in resource names.
    #[tokio::test]
    async fn export_escapes_quotes_and_backslashes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [{"id": 1, "name": "Quote\"And\\Slash"}],
                "nextPageCursor": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes/1/creator"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"gamePassId": 1, "priceInformation": {"defaultPriceInRobux": 5}}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products/creator",
            ))
            // Real list shape: the id is `productId`, the price is nested.
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "developerProducts": [{
                    "productId": 7,
                    "name": "Coins",
                    "priceInformation": {"defaultPriceInRobux": 25}
                }],
                "nextPageToken": null
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("Config.luau");
        let mut config = base_config();
        config.universe.id = 1;

        export(
            config,
            client(&server),
            Some(out.to_string_lossy().to_string()),
            false,
        )
        .await
        .unwrap();

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains(r#"name = "Quote\"And\\Slash","#),
            "contents: {}",
            contents
        );
        assert!(
            contents.contains("      id = 1,\n      price = 5,"),
            "contents: {}",
            contents
        );
        assert!(
            contents.contains("name = \"Coins\",\n      id = 7,\n      price = 25,"),
            "contents: {}",
            contents
        );
    }

    // (e) dry-run makes no mutating HTTP calls (only the GET list, no PATCH/POST).
    #[tokio::test]
    async fn dry_run_makes_no_mutating_calls() {
        let server = MockServer::start().await;
        // List badges (the only call dry-run should make).
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"badges": [{"id": 9, "name": "First Win"}], "nextPageCursor": null}),
            ))
            .mount(&server)
            .await;
        // Any mutating verb fails the test.
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let mut config = base_config();
        config.badges = vec![BadgeConfig {
            id: None,
            ids: Default::default(),
            name: "First Win".to_string(),
            description: Some("changed".to_string()),
            icon: None,
            is_enabled: Some(true),
        }];
        let mut state = SyncState::default();

        sync_badges(
            1,
            &config,
            &mut state,
            &client(&server),
            true,
            Path::new("/nonexistent/rblxsync.yml"),
            BadgeBudget::default(),
        )
        .await
        .unwrap();

        // Dry run must not persist state.
        assert!(state.badges.is_empty());
    }

    // Creating a new badge without an icon fails early with a clear message that
    // names the badge (Roblox requires an icon to create a badge).
    #[tokio::test]
    async fn create_badge_without_icon_errors_with_badge_name() {
        let server = MockServer::start().await;
        // Empty badge list -> the badge is treated as new (create path).
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;
        // A create POST must never be reached; if it is, fail loudly.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let mut config = base_config();
        config.badges = vec![BadgeConfig {
            id: None,
            ids: Default::default(),
            name: "No Icon Badge".to_string(),
            description: None,
            icon: None,
            is_enabled: None,
        }];
        let mut state = SyncState::default();

        let err = sync_badges(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            Path::new("/nonexistent/rblxsync.yml"),
            BadgeBudget::default(),
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("No Icon Badge"),
            "msg should name the badge: {}",
            msg
        );
        assert!(
            msg.to_lowercase().contains("icon"),
            "msg should mention the icon requirement: {}",
            msg
        );
    }

    // Preflight aborts before any mutation when a to-be-created badge has no icon.
    #[tokio::test]
    async fn preflight_flags_new_badge_without_icon() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;

        let mut config = base_config();
        config.badge_payment_source = Some("user".to_string());
        config.badges = vec![BadgeConfig {
            id: None,
            ids: Default::default(),
            name: "Newbie".to_string(),
            description: None,
            icon: None,
            is_enabled: None,
        }];
        let state = SyncState::default();

        let err = preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Newbie"), "msg: {}", msg);
        assert!(msg.to_lowercase().contains("icon"), "msg: {}", msg);
    }

    // Preflight passes for a fully-valid config (no mutation needed).
    #[tokio::test]
    async fn preflight_passes_for_valid_config() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;
        mount_free_badges_quota(&server, 5).await;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vip.png"), b"img").unwrap();
        std::fs::write(dir.path().join("badge.png"), b"img").unwrap();
        let mut config = base_config();
        config.assets_dir = dir.path().to_string_lossy().to_string();
        config.badge_payment_source = Some("user".to_string());
        config.game_passes = vec![GamePassConfig {
            id: None,
            ids: Default::default(),
            name: "VIP".to_string(),
            description: None,
            price: Some(100),
            icon: Some("vip.png".to_string()),
            is_for_sale: None,
        }];
        config.badges = vec![BadgeConfig {
            id: None,
            ids: Default::default(),
            name: "Win".to_string(),
            description: None,
            icon: Some("badge.png".to_string()),
            is_enabled: None,
        }];
        let state = SyncState::default();

        let budget = preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap();
        assert_eq!(budget.free_left, Some(5));
    }

    // --- import command tests ---

    /// Mount a minimal but complete remote-universe surface for import.
    /// `passes` / `products` / `badges` are the list payloads; `detail` maps a
    /// game-pass id to its `/creator` detail body.
    async fn mount_universe(
        server: &MockServer,
        root_place: Option<&str>,
        passes: serde_json::Value,
        pass_detail: Vec<(u64, serde_json::Value)>,
        products: serde_json::Value,
        badges: serde_json::Value,
    ) {
        let mut universe = json!({
            "displayName": "Imported Game",
            "description": "Imported description"
        });
        if let Some(rp) = root_place {
            universe["rootPlace"] = json!(rp);
        }
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(universe))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(passes))
            .mount(server)
            .await;
        for (id, body) in pass_detail {
            Mock::given(method("GET"))
                .and(path(format!(
                    "/game-passes/v1/universes/1/game-passes/{}/creator",
                    id
                )))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products/creator",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(products))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(200).set_body_json(badges))
            .mount(server)
            .await;
    }

    // Remote entry overwrites a differing local entry in both yml and lockfile.
    #[tokio::test]
    async fn import_remote_overwrites_local() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [{"id": 42, "name": "VIP Pass"}], "nextPageCursor": null}),
            vec![(
                42,
                json!({
                    "gamePassId": 42,
                    "name": "VIP Pass",
                    "description": "Remote desc",
                    "isForSale": true,
                    "priceInformation": {"defaultPriceInRobux": 200}
                }),
            )],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\ngame_passes:\n  - name: VIP Pass\n    price: 50\n",
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let written = std::fs::read_to_string(&cfg).unwrap();
        let parsed: RblxSyncConfig = serde_yaml::from_str(&written).unwrap();
        assert_eq!(parsed.game_passes.len(), 1);
        assert_eq!(parsed.game_passes[0].id, Some(42));
        assert_eq!(parsed.game_passes[0].price, Some(200));

        let state = SyncState::load(dir.path(), None).unwrap();
        assert_eq!(state.game_passes.get(&42).unwrap().price, Some(200));
    }

    // A local-only yml entry (not on remote) is preserved.
    #[tokio::test]
    async fn import_preserves_local_only_entry() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\ngame_passes:\n  - name: Local Only\n    price: 25\n",
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let parsed: RblxSyncConfig =
            serde_yaml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed.game_passes.len(), 1);
        assert_eq!(parsed.game_passes[0].name, "Local Only");
        assert_eq!(parsed.game_passes[0].id, None);
    }

    // A lockfile-only stale entry (not in yml, not remote) is dropped.
    #[tokio::test]
    async fn import_drops_stale_lockfile_entry() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(&cfg, "universe:\n  id: 1\n").unwrap();
        // Seed a stale lock entry not present in yml or remote.
        let mut state = SyncState::default();
        state.update_game_pass(999, "Stale".to_string(), None, Some(10), None, None, None);
        state.save(dir.path(), None).unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let new_state = SyncState::load(dir.path(), None).unwrap();
        assert!(!new_state.game_passes.contains_key(&999));
        assert!(new_state.game_passes.is_empty());
    }

    // Backup rename picks `.old`, then `.old1` when `.old` already exists.
    #[tokio::test]
    async fn import_backup_rename_increments() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(&cfg, "universe:\n  id: 1\n").unwrap();

        // First import -> creates rblxsync.old.yml
        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();
        assert!(dir.path().join("rblxsync.old.yml").exists());

        // Second import -> .old taken, so .old1.yml
        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();
        assert!(dir.path().join("rblxsync.old1.yml").exists());
    }

    // The written yml contains `id:` for imported passes / products / badges.
    #[tokio::test]
    async fn import_writes_ids_for_all_types() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [{"id": 11, "name": "Pass A"}], "nextPageCursor": null}),
            vec![(
                11,
                json!({"gamePassId": 11, "name": "Pass A", "priceInformation": {"defaultPriceInRobux": 100}}),
            )],
            json!({"developerProducts": [{"productId": 22, "name": "Prod B", "priceInformation": {"defaultPriceInRobux": 50}}], "nextPageToken": null}),
            json!({"badges": [{"id": 33, "name": "Badge C", "enabled": true}], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");

        import(client(&server), &cfg, Some(1), vec![], vec![])
            .await
            .unwrap();

        let parsed: RblxSyncConfig =
            serde_yaml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(parsed.game_passes[0].id, Some(11));
        assert_eq!(parsed.developer_products[0].id, Some(22));
        assert_eq!(parsed.badges[0].id, Some(33));
    }

    // Root place imported with placeholder; existing place file_path preserved.
    #[tokio::test]
    async fn import_places_root_and_preserve_existing() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            Some("universes/1/places/777"),
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\nplaces:\n  - place_id: 500\n    file_path: places/main.rbxl\n    publish: true\n",
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let parsed: RblxSyncConfig =
            serde_yaml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let existing = parsed
            .places
            .iter()
            .find(|p| p.place_id == Some(500))
            .unwrap();
        assert_eq!(existing.file_path, "places/main.rbxl");
        assert!(existing.publish);
        let root = parsed
            .places
            .iter()
            .find(|p| p.place_id == Some(777))
            .unwrap();
        assert_eq!(root.file_path, "");
        assert!(!root.publish);
    }

    // Import regenerates the Luau output when output_path is set.
    #[tokio::test]
    async fn import_generates_output_when_output_path_set() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [{"id": 11, "name": "Pass A"}], "nextPageCursor": null}),
            vec![(
                11,
                json!({"gamePassId": 11, "name": "Pass A", "priceInformation": {"defaultPriceInRobux": 100}}),
            )],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        let out = dir.path().join("Config.luau");
        std::fs::write(
            &cfg,
            format!(
                "universe:\n  id: 1\noutput_path: \"{}\"\n",
                out.to_string_lossy()
            ),
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        assert!(out.exists(), "Config.luau should be generated by import");
        let content = std::fs::read_to_string(&out).unwrap();
        assert!(content.contains("Id = 1"), "universe id: {}", content);
        assert!(content.contains("Id = 11"), "game pass id: {}", content);
        assert!(content.contains("Pass A"), "game pass name: {}", content);
    }

    // --place-id: a valid extra place is fetched + imported; an invalid one is
    // skipped (warned) without aborting the import.
    #[tokio::test]
    async fn import_place_id_flag_validates_and_skips_bad() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            Some("universes/1/places/777"),
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;
        // Valid extra place 888 resolves; bogus 999 returns 404 and is skipped.
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1/places/888"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"displayName": "Lobby", "path": "universes/1/places/888"}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1/places/999"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;
        // Place 555 returns 200 but its path reports a DIFFERENT experience -
        // the safety check must skip it even though the fetch succeeded.
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1/places/555"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"displayName": "Wrong Game", "path": "universes/2/places/555"}),
            ))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(&cfg, "universe:\n  id: 1\n").unwrap();

        import(client(&server), &cfg, None, vec![888, 999, 555], vec![])
            .await
            .unwrap();

        let parsed: RblxSyncConfig =
            serde_yaml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let ids: Vec<u64> = parsed.places.iter().filter_map(|p| p.place_id).collect();
        assert!(ids.contains(&777)); // root, auto-discovered
        assert!(ids.contains(&888)); // valid --place-id
        assert!(!ids.contains(&999)); // invalid id skipped, not aborted
        assert!(!ids.contains(&555)); // mismatched experience id skipped
        let extra = parsed
            .places
            .iter()
            .find(|p| p.place_id == Some(888))
            .unwrap();
        assert_eq!(extra.file_path, "");
        assert!(!extra.publish);
    }

    // --badge-id: a disabled badge (omitted from the list) is pulled in by id;
    // a badge from a different experience is skipped.
    #[tokio::test]
    async fn import_badge_id_pulls_disabled_and_skips_mismatch() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            None,
            json!({"data": [], "nextPageCursor": null}),
            vec![],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}), // list omits disabled
        )
        .await;
        // Disabled badge 700 belongs to universe 1 -> imported.
        Mock::given(method("GET"))
            .and(path("/v1/badges/700"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 700, "name": "Secret", "description": "hidden", "enabled": false,
                "awardingUniverse": {"id": 1}
            })))
            .mount(&server)
            .await;
        // Badge 800 belongs to a different universe -> skipped.
        Mock::given(method("GET"))
            .and(path("/v1/badges/800"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": 800, "name": "Wrong", "awardingUniverse": {"id": 2}
            })))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(&cfg, "universe:\n  id: 1\n").unwrap();

        import(client(&server), &cfg, None, vec![], vec![700, 800])
            .await
            .unwrap();

        let parsed: RblxSyncConfig =
            serde_yaml::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        let badge = parsed
            .badges
            .iter()
            .find(|b| b.id == Some(700))
            .expect("disabled badge should be imported by id");
        assert_eq!(badge.name, "Secret");
        assert_eq!(badge.is_enabled, Some(false));
        assert!(
            !parsed.badges.iter().any(|b| b.id == Some(800)),
            "mismatched-universe badge must be skipped"
        );
    }

    // run rename: config entry with id set + changed name issues a PATCH, no create.
    #[tokio::test]
    async fn run_id_rename_patches_no_create() {
        let server = MockServer::start().await;
        let lock_dir = tempfile::tempdir().unwrap();
        mount_empty_game_pass_list(&server).await;
        // A create POST would fail the test.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let patch = Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 77})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut config = base_config();
        let mut gp = game_pass("New Name", Some(100));
        gp.id = Some(77);
        config.game_passes = vec![gp];
        // Lockfile has the old name under id 77.
        let mut state = SyncState::default();
        state.update_game_pass(
            77,
            "Old Name".to_string(),
            None,
            Some(100),
            None,
            None,
            None,
        );

        sync_game_passes(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            &lock_dir.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        drop(patch);
        assert_eq!(state.game_passes.get(&77).unwrap().name, "New Name");
    }

    // run adopt: config entry with id set but absent from lockfile adopts (PATCH), no create.
    #[tokio::test]
    async fn run_id_adopt_patches_no_create() {
        let server = MockServer::start().await;
        let lock_dir = tempfile::tempdir().unwrap();
        mount_empty_game_pass_list(&server).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let patch = Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/88"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 88})))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        let mut config = base_config();
        let mut gp = game_pass("Adopt Me", Some(100));
        gp.id = Some(88);
        config.game_passes = vec![gp];
        let mut state = SyncState::default();

        sync_game_passes(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            &lock_dir.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        drop(patch);
        assert!(state.game_passes.contains_key(&88));
    }

    // run write-back: creating an entry with no id inserts id: into the yml,
    // preserving an adjacent comment.
    #[tokio::test]
    async fn run_write_back_inserts_id_preserving_comment() {
        let server = MockServer::start().await;
        mount_empty_game_pass_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"gamePassId": 5005})))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\ngame_passes:\n  # the premium pass\n  - name: VIP Pass\n    price: 100\n",
        )
        .unwrap();

        let mut config = base_config();
        config.game_passes = vec![game_pass("VIP Pass", Some(100))];
        let mut state = SyncState::default();

        // Passing the real config path makes the create write the id back
        // in-place, immediately.
        sync_game_passes(1, &config, &mut state, &client(&server), false, &cfg)
            .await
            .unwrap();
        let written = std::fs::read_to_string(&cfg).unwrap();
        assert!(written.contains("# the premium pass"), "got: {}", written);
        assert!(written.contains("id: 5005"), "got: {}", written);
    }

    // --- create payloads: sale state, icons, badge cost ---

    async fn mount_free_badges_quota(server: &MockServer, left: u64) {
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/free-badges-quota"))
            .respond_with(ResponseTemplate::new(200).set_body_string(left.to_string()))
            .mount(server)
            .await;
    }

    /// Bodies of the requests the mock server got for `verb` on `url_path`.
    async fn bodies(server: &MockServer, verb: &str, url_path: &str) -> Vec<Vec<u8>> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == verb && r.url.path() == url_path)
            .map(|r| r.body)
            .collect()
    }

    /// An assets dir holding `files`, each written with `<stem>-png` bytes.
    fn assets_with(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let stem = file.trim_end_matches(".png");
            std::fs::write(dir.path().join(file), format!("{}-png", stem)).unwrap();
        }
        dir
    }

    fn badge(name: &str, icon: &str) -> BadgeConfig {
        BadgeConfig {
            id: None,
            ids: Default::default(),
            name: name.to_string(),
            description: Some("Earned it".to_string()),
            icon: Some(icon.to_string()),
            is_enabled: Some(true),
        }
    }

    #[test]
    fn new_pass_for_sale_follows_price_unless_set() {
        assert_eq!(
            new_pass_for_sale(&game_pass("Priced", Some(199))),
            Some(true)
        );
        assert_eq!(new_pass_for_sale(&game_pass("No price", None)), None);
        assert_eq!(new_pass_for_sale(&game_pass("Zero", Some(0))), None);

        let mut held_back = game_pass("Held back", Some(199));
        held_back.is_for_sale = Some(false);
        assert_eq!(new_pass_for_sale(&held_back), Some(false));
    }

    // A new pass is created on sale with its icon file, without a separate
    // asset upload whose id the create endpoint would ignore.
    #[tokio::test]
    async fn create_game_pass_sends_sale_state_and_icon() {
        let server = MockServer::start().await;
        mount_empty_game_pass_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"gamePassId": 5005, "iconAssetId": 777})),
            )
            .mount(&server)
            .await;
        // Any other POST (an asset upload) fails the run.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let assets = assets_with(&["vip.png"]);
        let mut config = base_config();
        config.assets_dir = assets.path().to_string_lossy().to_string();
        let mut pass = game_pass("VIP", Some(199));
        pass.icon = Some("vip.png".to_string());
        config.game_passes = vec![pass];
        let mut state = SyncState::default();

        sync_game_passes(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            &assets.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        let creates = bodies(&server, "POST", "/game-passes/v1/universes/1/game-passes").await;
        assert_eq!(creates.len(), 1);
        let body = &creates[0];
        assert_eq!(multipart_field(body, "isForSale").as_deref(), Some("true"));
        assert_eq!(multipart_field(body, "price").as_deref(), Some("199"));
        assert_eq!(
            multipart_field(body, "imageFile").as_deref(),
            Some("vip-png")
        );
        assert_eq!(multipart_field(body, "iconAssetId"), None);
        assert!(bodies(&server, "POST", "/assets/v1/assets")
            .await
            .is_empty());

        let created = state.game_passes.get(&5005).unwrap();
        assert_eq!(created.icon_asset_id, Some(777));
        assert!(created.icon_hash.is_some());
    }

    #[tokio::test]
    async fn create_developer_product_sends_icon() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products/creator",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"developerProducts": [], "nextPageToken": null})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"productId": 7007, "iconImageAssetId": 888})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let assets = assets_with(&["coins.png"]);
        let mut config = base_config();
        config.assets_dir = assets.path().to_string_lossy().to_string();
        config.developer_products = vec![DeveloperProductConfig {
            id: None,
            ids: Default::default(),
            name: "400 Coins".to_string(),
            description: Some("A small pouch of coins".to_string()),
            price: 49,
            icon: Some("coins.png".to_string()),
            is_active: None,
        }];
        let mut state = SyncState::default();

        sync_developer_products(
            1,
            &config,
            &mut state,
            &client(&server),
            false,
            &assets.path().join("rblxsync.yml"),
        )
        .await
        .unwrap();

        let creates = bodies(
            &server,
            "POST",
            "/developer-products/v2/universes/1/developer-products",
        )
        .await;
        assert_eq!(creates.len(), 1);
        let body = &creates[0];
        assert_eq!(multipart_field(body, "price").as_deref(), Some("49"));
        assert_eq!(
            multipart_field(body, "imageFile").as_deref(),
            Some("coins-png")
        );
        assert_eq!(multipart_field(body, "iconAssetId"), None);
        assert_eq!(
            state.developer_products.get(&7007).unwrap().icon_asset_id,
            Some(888)
        );
    }

    async fn mount_empty_badge_list(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [], "nextPageCursor": null})),
            )
            .mount(server)
            .await;
    }

    async fn sync_one_badge(
        server: &MockServer,
        assets: &tempfile::TempDir,
        dry_run: bool,
        budget: BadgeBudget,
    ) -> Result<SyncState> {
        let mut config = base_config();
        config.assets_dir = assets.path().to_string_lossy().to_string();
        config.badge_payment_source = Some("user".to_string());
        config.badges = vec![badge("First Focus", "badge.png")];
        let mut state = SyncState::default();
        sync_badges(
            1,
            &config,
            &mut state,
            &client(server),
            dry_run,
            &assets.path().join("rblxsync.yml"),
            budget,
        )
        .await
        .map(|_| state)
    }

    #[tokio::test]
    async fn create_badge_inside_free_quota_expects_cost_zero() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/legacy-badges/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 9001})))
            .mount(&server)
            .await;

        let assets = assets_with(&["badge.png"]);
        let budget = BadgeBudget {
            free_left: Some(2),
            allow_paid: false,
        };
        let state = sync_one_badge(&server, &assets, false, budget)
            .await
            .unwrap();

        let creates = bodies(&server, "POST", "/legacy-badges/v1/universes/1/badges").await;
        assert_eq!(creates.len(), 1);
        let body = &creates[0];
        assert_eq!(multipart_field(body, "expectedCost").as_deref(), Some("0"));
        assert_eq!(
            multipart_field(body, "paymentSourceType").as_deref(),
            Some("1")
        );
        assert_eq!(multipart_field(body, "files").as_deref(), Some("badge-png"));
        assert!(state.badges.contains_key(&9001));
    }

    // Past the free quota, a badge is refused in a real run and a dry run
    // alike unless paid badges are allowed, and no create is sent.
    #[tokio::test]
    async fn create_badge_past_free_quota_is_refused_without_flag() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        let assets = assets_with(&["badge.png"]);
        let budget = BadgeBudget {
            free_left: Some(0),
            allow_paid: false,
        };

        for dry_run in [false, true] {
            let msg = sync_one_badge(&server, &assets, dry_run, budget)
                .await
                .unwrap_err()
                .to_string();
            assert!(msg.contains("First Focus"), "msg: {}", msg);
            assert!(msg.contains("100 Robux"), "msg: {}", msg);
            assert!(msg.contains("--allow-paid-badges"), "msg: {}", msg);
        }
        assert!(
            bodies(&server, "POST", "/legacy-badges/v1/universes/1/badges")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn create_badge_past_free_quota_with_flag_expects_full_cost() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/legacy-badges/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 9002})))
            .mount(&server)
            .await;

        let assets = assets_with(&["badge.png"]);
        let budget = BadgeBudget {
            free_left: Some(0),
            allow_paid: true,
        };
        sync_one_badge(&server, &assets, false, budget)
            .await
            .unwrap();

        let creates = bodies(&server, "POST", "/legacy-badges/v1/universes/1/badges").await;
        assert_eq!(
            multipart_field(&creates[0], "expectedCost").as_deref(),
            Some("100")
        );
    }

    // Roblox's code 18 means the badge's real cost differs from expectedCost;
    // it refuses before charging.
    #[tokio::test]
    async fn create_badge_cost_mismatch_says_nothing_was_charged() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/legacy-badges/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "errors": [{
                    "code": 18,
                    "message": "Expected badge cost is different from the actual badge cost."
                }]
            })))
            .mount(&server)
            .await;

        let assets = assets_with(&["badge.png"]);
        let budget = BadgeBudget {
            free_left: Some(1),
            allow_paid: false,
        };
        let msg = sync_one_badge(&server, &assets, false, budget)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("First Focus"), "msg: {}", msg);
        assert!(msg.contains("nothing was charged"), "msg: {}", msg);
    }

    fn two_new_badges(assets: &tempfile::TempDir) -> RblxSyncConfig {
        let mut config = base_config();
        config.assets_dir = assets.path().to_string_lossy().to_string();
        config.badge_payment_source = Some("user".to_string());
        config.badges = vec![badge("Alpha", "badge.png"), badge("Beta", "badge.png")];
        config
    }

    // Preflight reads the quota, and without --allow-paid-badges refuses the
    // badges past it (in config order) before anything is changed.
    #[tokio::test]
    async fn preflight_refuses_badges_past_free_quota() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        mount_free_badges_quota(&server, 1).await;
        let assets = assets_with(&["badge.png"]);
        let config = two_new_badges(&assets);
        let state = SyncState::default();

        let msg = preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("'Beta'"), "msg: {}", msg);
        assert!(!msg.contains("'Alpha'"), "msg: {}", msg);
        assert!(msg.contains("--allow-paid-badges"), "msg: {}", msg);

        let budget = preflight(1, &config, &state, &client(&server), false, true)
            .await
            .unwrap();
        assert_eq!(budget.free_left, Some(1));
        assert!(budget.allow_paid);
    }

    // An unreadable quota blocks a real run that would create a badge, but a
    // dry run carries on with the cost unknown.
    #[tokio::test]
    async fn preflight_unreadable_quota_blocks_only_real_runs() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/free-badges-quota"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let assets = assets_with(&["badge.png"]);
        let config = two_new_badges(&assets);
        let state = SyncState::default();

        let msg = preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("free badge quota"), "msg: {}", msg);

        let budget = preflight(1, &config, &state, &client(&server), true, false)
            .await
            .unwrap();
        assert_eq!(budget.free_left, None);
    }

    // --- environments ---

    fn parse(yaml: &str) -> RblxSyncConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn validate_checks_environments_and_ids() {
        let ok = "universe: { id: 1 }\nenvironments:\n  dev: { universe: { id: 2 } }\n\
                  game_passes:\n  - name: VIP\n    ids: { dev: 5 }\n";
        validate(&parse(ok)).unwrap();

        let typo = ok.replace("ids: { dev: 5 }", "ids: { deb: 5 }");
        let msg = validate(&parse(&typo)).unwrap_err().to_string();
        assert!(msg.contains("'deb'"), "{}", msg);

        let shared = "universe: { id: 1 }\nenvironments:\n  dev: { universe: { id: 2 } }\n  test: { universe: { id: 2 } }\n";
        let msg = validate(&parse(shared)).unwrap_err().to_string();
        assert!(msg.contains("both use universe 2"), "{}", msg);
    }

    #[test]
    fn validate_checks_place_ids_and_files() {
        let config = parse(
            "universe: { id: 1 }\nenvironments:\n  dev: { universe: { id: 2 } }\n\
             places:\n  - place_id: 5\n    name: Live only\n",
        );
        validate(&config).unwrap();
        // Missing from dev is fine: dev runs skip it.
        validate(&config.resolve(Some("dev")).unwrap()).unwrap();

        let no_id = parse("universe: { id: 1 }\nplaces:\n  - name: Lobby\n");
        let msg = validate(&no_id).unwrap_err().to_string();
        assert!(msg.contains("needs a `place_id`"), "{}", msg);

        validate(&parse(
            "universe: { id: 1 }\nplaces:\n  - name: Lobby\n    create: true\n",
        ))
        .unwrap();
        let unnamed = parse("universe: { id: 1 }\nplaces:\n  - create: true\n");
        let msg = validate(&unnamed).unwrap_err().to_string();
        assert!(msg.contains("needs a `name`"), "{}", msg);

        let no_file = parse("universe: { id: 1 }\nplaces:\n  - place_id: 5\n    publish: true\n");
        let msg = validate(&no_file).unwrap_err().to_string();
        assert!(msg.contains("needs a `file_path`"), "{}", msg);
    }

    // A dev run creates in the dev universe, writes the new id into the
    // entry's `ids`, and keeps its own lock file.
    #[tokio::test]
    async fn run_env_creates_in_its_universe_and_writes_ids() {
        let server = MockServer::start().await;
        for list in [
            "/game-passes/v1/universes/2/game-passes",
            "/developer-products/v2/universes/2/developer-products/creator",
            "/v1/universes/2/badges",
        ] {
            Mock::given(method("GET"))
                .and(path(list))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/game-passes/v1/universes/2/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"gamePassId": 7})))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\nenvironments:\n  dev:\n    universe:\n      id: 2\n\
             game_passes:\n  # the premium pass\n  - name: VIP\n    id: 10\n    price: 100\n",
        )
        .unwrap();

        let config = RblxSyncConfig::load(&cfg)
            .unwrap()
            .resolve(Some("dev"))
            .unwrap();
        run(
            config,
            SyncState::default(),
            client(&server),
            false,
            false,
            &cfg,
        )
        .await
        .unwrap();

        let written = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            written
                .contains("  # the premium pass\n  - name: VIP\n    id: 10\n    ids: { dev: 7 }\n"),
            "{}",
            written
        );
        assert!(!dir.path().join("rblxsync-lock.yml").exists());
        let dev = SyncState::load(dir.path(), Some("dev")).unwrap();
        assert_eq!(dev.game_passes.get(&7).unwrap().name, "VIP");

        // The next dev run finds the pass by its dev id.
        let config = RblxSyncConfig::load(&cfg)
            .unwrap()
            .resolve(Some("dev"))
            .unwrap();
        assert_eq!(config.game_passes[0].id, Some(7));
    }

    // An entry matched by name gets its id written back, not just a created one.
    // A run that stops partway keeps what it did: the badge it created before
    // the failure is in the yml, the lock file and the generated config, so a
    // rerun creates only the rest.
    #[tokio::test]
    async fn run_that_fails_partway_saves_what_it_created() {
        let server = MockServer::start().await;
        for list in [
            "/game-passes/v1/universes/1/game-passes",
            "/developer-products/v2/universes/1/developer-products/creator",
        ] {
            Mock::given(method("GET"))
                .and(path(list))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
                .mount(&server)
                .await;
        }
        mount_empty_badge_list(&server).await;
        mount_free_badges_quota(&server, 5).await;
        Mock::given(method("POST"))
            .and(path("/legacy-badges/v1/universes/1/badges"))
            .and(body_string_contains("Second"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/legacy-badges/v1/universes/1/badges"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 11})))
            .mount(&server)
            .await;

        let assets = assets_with(&["a.png", "b.png"]);
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        let luau = dir.path().join("Config.luau");
        std::fs::write(
            &cfg,
            format!(
                "assets_dir: {}\nuniverse:\n  id: 1\nbadge_payment_source: user\noutput_path: {}\n\
                 badges:\n  - name: First\n    icon: a.png\n  - name: Second\n    icon: b.png\n",
                assets.path().display(),
                luau.display()
            ),
        )
        .unwrap();

        let config = RblxSyncConfig::load(&cfg).unwrap().resolve(None).unwrap();
        let err = run(
            config,
            SyncState::default(),
            client(&server),
            false,
            false,
            &cfg,
        )
        .await
        .unwrap_err();
        assert!(format!("{:#}", err).contains("Second"), "{:#}", err);

        let yaml = std::fs::read_to_string(&cfg).unwrap();
        assert!(yaml.contains("  - name: First\n    id: 11\n"), "{}", yaml);
        let lock = SyncState::load(dir.path(), None).unwrap();
        assert_eq!(lock.badges.get(&11).unwrap().name, "First");
        let luau = std::fs::read_to_string(&luau).unwrap();
        assert!(luau.contains("Id = 11"), "{}", luau);
    }

    // A write-back that would leave rblxsync.yml unloadable isn't saved.
    #[test]
    fn write_back_never_saves_a_broken_config() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        let yaml = "universe:\n  id: 1\ngame_passes:\n  - name: VIP\n    ids: { dev: 1, }\n";
        std::fs::write(&cfg, yaml).unwrap();
        write_back_id(&cfg, Some("staging"), "game_passes", "VIP", 2).unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), yaml);
    }

    // A lock entry matched by name whose id Roblox doesn't list (stale lock,
    // deleted pass) is never written into the yml as a permanent id.
    #[tokio::test]
    async fn stale_lock_id_is_not_written_back() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": [{"id": 42, "name": "VIP Pass"}], "nextPageCursor": null}),
            ))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        let yaml = "universe:\n  id: 1\ngame_passes:\n  - name: VIP Pass\n    price: 100\n";
        std::fs::write(&cfg, yaml).unwrap();
        let mut config = base_config();
        config.game_passes = vec![game_pass("VIP Pass", Some(100))];
        let mut state = SyncState::default();
        state.update_game_pass(10, "VIP Pass".into(), None, Some(100), None, None, None);

        sync_game_passes(1, &config, &mut state, &client(&server), false, &cfg)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), yaml);
    }

    #[tokio::test]
    async fn adopting_by_name_writes_the_id_back() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"data": [{"id": 42, "name": "VIP Pass"}], "nextPageCursor": null}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/42"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\ngame_passes:\n  - name: VIP Pass\n    price: 100\n",
        )
        .unwrap();
        let mut config = base_config();
        config.game_passes = vec![game_pass("VIP Pass", Some(100))];

        sync_game_passes(
            1,
            &config,
            &mut SyncState::default(),
            &client(&server),
            false,
            &cfg,
        )
        .await
        .unwrap();
        let written = std::fs::read_to_string(&cfg).unwrap();
        assert!(written.contains("    id: 42\n"), "{}", written);

        // A dry run writes nothing.
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\ngame_passes:\n  - name: VIP Pass\n    price: 100\n",
        )
        .unwrap();
        sync_game_passes(
            1,
            &config,
            &mut SyncState::default(),
            &client(&server),
            true,
            &cfg,
        )
        .await
        .unwrap();
        assert!(!std::fs::read_to_string(&cfg).unwrap().contains("id: 42"));
    }

    // --- places ---

    fn place(id: Option<u64>, name: Option<&str>, server_size: Option<u32>) -> PlaceConfig {
        PlaceConfig {
            place_id: id,
            name: name.map(str::to_string),
            server_size,
            ..Default::default()
        }
    }

    // A place that can't publish doesn't stop the others, and the command
    // fails at the end so CI doesn't report it as published.
    #[tokio::test]
    async fn publish_fails_after_publishing_the_rest() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/universes/v1/1/places/20/versions"))
            .and(query_param("versionType", "Published"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versionNumber": 3})))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("arena.rbxl");
        std::fs::write(&good, b"place").unwrap();
        let mut config = base_config();
        config.places = vec![
            PlaceConfig {
                file_path: dir
                    .path()
                    .join("missing.rbxl")
                    .to_string_lossy()
                    .to_string(),
                publish: true,
                ..place(Some(10), None, None)
            },
            PlaceConfig {
                file_path: good.to_string_lossy().to_string(),
                publish: true,
                ..place(Some(20), None, None)
            },
        ];

        let err = publish(config, client(&server)).await.unwrap_err();
        assert!(err.to_string().contains("[10]"), "{}", err);
    }

    /// The public place list of `universe`.
    async fn mount_place_list(server: &MockServer, universe: u64, places: &[(u64, &str)]) {
        let data: Vec<_> = (places.iter())
            .map(|(id, name)| json!({"id": id, "name": name}))
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/v1/universes/{}/places", universe)))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": data, "nextPageCursor": null})),
            )
            .mount(server)
            .await;
    }

    // A dev run adds the place to the dev universe, names it with the
    // environment's prefix and writes its id under `ids`. The next one finds
    // it there. A dry run only says so.
    #[tokio::test]
    async fn create_adds_a_missing_place_once() {
        let server = MockServer::start().await;
        mount_place_list(&server, 2, &[(20, "[dev] Game")]).await;
        Mock::given(method("POST"))
            .and(path("/universes/v1/user/universes/2/places"))
            .and(body_json(json!({"templatePlaceId": 95206881})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"placeId": 21})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/2/places/21"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"displayName": "Baseplate"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/cloud/v2/universes/2/places/21"))
            .and(body_json(json!({"displayName": "[dev] Lobby"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\nenvironments:\n  dev:\n    name_prefix: \"[dev] \"\n    universe:\n      id: 2\n\
             places:\n  - name: Lobby # where players wait\n    place_id: 10\n    create: true\n",
        )
        .unwrap();
        let load = || {
            let config = RblxSyncConfig::load(&cfg).unwrap();
            config.resolve(Some("dev")).unwrap()
        };
        check_place_write_back(&load(), &cfg).unwrap();

        let before = std::fs::read_to_string(&cfg).unwrap();
        sync_places(2, &load(), &client(&server), true, &cfg)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

        sync_places(2, &load(), &client(&server), false, &cfg)
            .await
            .unwrap();
        assert_eq!(load().places[0].place_id, Some(21));
        let written = std::fs::read_to_string(&cfg).unwrap();
        assert!(
            written.contains("# where players wait\n    place_id: 10\n    ids: { dev: 21 }\n"),
            "{}",
            written
        );
    }

    // A place that already has the name is taken over, unless another entry
    // lists it.
    #[tokio::test]
    async fn create_takes_over_a_place_with_the_same_name() {
        let server = MockServer::start().await;
        mount_place_list(&server, 1, &[(5, "lobby"), (6, "Lobby")]).await;
        mount_place(&server, 5, json!({"displayName": "Main"})).await;
        mount_place(&server, 6, json!({"displayName": "Lobby"})).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\nplaces:\n  - place_id: 5\n  - name: Lobby\n    create: true\n",
        )
        .unwrap();
        let config = RblxSyncConfig::load(&cfg).unwrap();
        sync_places(1, &config, &client(&server), false, &cfg)
            .await
            .unwrap();
        let written = RblxSyncConfig::load(&cfg).unwrap();
        assert_eq!(written.places[1].place_id, Some(6));
    }

    // A place can't be deleted, so a run that couldn't record the new id stops
    // before it sends anything.
    #[tokio::test]
    async fn create_needs_an_entry_it_can_write_the_id_into() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        for places in [
            "places: [{ name: Lobby, create: true }]\n",
            "places:\n  - place_id: 5\n    name: Lobby\n  - name: Lobby\n    create: true\n",
        ] {
            std::fs::write(&cfg, format!("universe:\n  id: 1\n{}", places)).unwrap();
            let config = RblxSyncConfig::load(&cfg).unwrap();
            let state = SyncState::default();
            let msg = run(config, state, client(&server), false, false, &cfg)
                .await
                .unwrap_err()
                .to_string();
            assert!(msg.contains("can't write an id"), "{}", msg);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    async fn mount_place(server: &MockServer, id: u64, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!("/cloud/v2/universes/1/places/{}", id)))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    // Only the fields that differ go out, named in the update mask.
    #[tokio::test]
    async fn sync_places_patches_only_changed_fields() {
        let server = MockServer::start().await;
        mount_place(
            &server,
            5,
            json!({"displayName": "Old", "description": "", "serverSize": 30}),
        )
        .await;
        Mock::given(method("PATCH"))
            .and(path("/cloud/v2/universes/1/places/5"))
            .and(wiremock::matchers::query_param("updateMask", "displayName"))
            .and(wiremock::matchers::body_json(
                json!({"displayName": "Lobby"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;

        let mut config = base_config();
        config.places = vec![place(Some(5), Some("Lobby"), Some(30))];
        sync_places(1, &config, &client(&server), false, Path::new("unused.yml"))
            .await
            .unwrap();
    }

    // Matching settings, a dry run, or a place missing from this universe send
    // no PATCH (one could fail while the place is open in Team Create).
    #[tokio::test]
    async fn sync_places_sends_nothing_without_a_change() {
        let server = MockServer::start().await;
        mount_place(
            &server,
            5,
            json!({"displayName": "Lobby", "serverSize": 30}),
        )
        .await;
        mount_place(&server, 6, json!({"displayName": "Old"})).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;

        let mut config = base_config();
        config.places = vec![
            place(Some(5), Some("Lobby"), Some(30)),
            place(None, Some("Not here"), None),
        ];
        sync_places(1, &config, &client(&server), false, Path::new("unused.yml"))
            .await
            .unwrap();

        config.places = vec![place(Some(6), Some("New"), None)];
        sync_places(1, &config, &client(&server), true, Path::new("unused.yml"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sync_places_explains_a_team_create_refusal() {
        let server = MockServer::start().await;
        mount_place(&server, 5, json!({"displayName": "Old"})).await;
        Mock::given(method("PATCH"))
            .and(path("/cloud/v2/universes/1/places/5"))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;

        let mut config = base_config();
        config.places = vec![place(Some(5), Some("Lobby"), None)];
        let msg = sync_places(1, &config, &client(&server), false, Path::new("unused.yml"))
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("Team Create"), "{}", msg);
    }

    // The root place's name is the experience's: setting it there and in
    // `universe:` stops the run before anything changes.
    #[tokio::test]
    async fn preflight_refuses_root_place_name_set_twice() {
        let server = MockServer::start().await;
        mount_empty_badge_list(&server).await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"rootPlace": "universes/1/places/777"})),
            )
            .mount(&server)
            .await;

        let mut config = base_config();
        config.universe.name = Some("My Game".to_string());
        config.places = vec![place(Some(888), Some("Lobby"), None)];
        let state = SyncState::default();
        preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap();

        config
            .places
            .push(place(Some(777), Some("Other name"), None));
        let msg = preflight(1, &config, &state, &client(&server), false, false)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("root place"), "{}", msg);
        assert!(!msg.contains("Lobby"), "{}", msg);
    }

    // Import names each subplace, takes server sizes, and keeps the
    // environments and each entry's environment ids.
    // Import refreshes the universe settings the config manages, so a run
    // right after it can't revert a Creator Hub change, and it keeps the root
    // place's size in `max_players` only (preflight refuses it in both).
    #[tokio::test]
    async fn import_refreshes_managed_universe_settings() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "displayName": "Game",
                "rootPlace": "universes/1/places/777",
                "desktopEnabled": true,
                "mobileEnabled": true,
                "tabletEnabled": false,
                "consoleEnabled": false,
                "vrEnabled": false,
                "privateServerPriceRobux": 150
            })))
            .mount(&server)
            .await;
        for list in [
            "/game-passes/v1/universes/1/game-passes",
            "/developer-products/v2/universes/1/developer-products/creator",
            "/v1/universes/1/badges",
        ] {
            Mock::given(method("GET"))
                .and(path(list))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
                .mount(&server)
                .await;
        }
        mount_place(&server, 777, json!({"serverSize": 12, "root": true})).await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\n  playable_devices: [computer]\n  max_players: 50\n  private_server_cost: 100\n",
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let parsed = RblxSyncConfig::load(&cfg).unwrap();
        assert_eq!(
            parsed.universe.playable_devices,
            Some(vec!["computer".to_string(), "phone".to_string()])
        );
        assert_eq!(
            parsed.universe.private_server_cost,
            Some(PrivateServerCost::Paid(150))
        );
        assert_eq!(parsed.universe.max_players, Some(12));
        assert_eq!(parsed.places[0].place_id, Some(777));
        assert_eq!(parsed.places[0].server_size, None);
    }

    // Every place Roblox lists comes in, and an entry waiting for its place
    // takes the id instead of a second entry.
    #[tokio::test]
    async fn import_lists_every_place() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            Some("universes/1/places/777"),
            json!({"data": []}),
            vec![],
            json!({"developerProducts": []}),
            json!({"data": []}),
        )
        .await;
        mount_place_list(&server, 1, &[(777, "Game"), (888, "Lobby"), (889, "Arena")]).await;
        mount_place(&server, 777, json!({"displayName": "Game"})).await;
        mount_place(&server, 888, json!({"displayName": "Lobby"})).await;
        mount_place(&server, 889, json!({"displayName": "Arena"})).await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\n  icon: icon.png\nplaces:\n  - name: lobby\n    create: true\n    file_path: lobby.rbxl\n",
        )
        .unwrap();
        import(client(&server), &cfg, None, vec![], vec![])
            .await
            .unwrap();

        let parsed = RblxSyncConfig::load(&cfg).unwrap();
        let ids: Vec<_> = parsed.places.iter().map(|p| p.place_id).collect();
        assert_eq!(ids, vec![Some(888), Some(777), Some(889)]);
        assert_eq!(parsed.places[0].file_path, "lobby.rbxl");
        assert_eq!(parsed.places[2].name.as_deref(), Some("Arena"));
        assert_eq!(parsed.universe.icon.as_deref(), Some("icon.png"));
        validate(&parsed).unwrap();
    }

    #[tokio::test]
    async fn import_pulls_place_settings_and_keeps_environment_ids() {
        let server = MockServer::start().await;
        mount_universe(
            &server,
            Some("universes/1/places/777"),
            json!({"data": [{"id": 42, "name": "VIP Pass"}], "nextPageCursor": null}),
            vec![(42, json!({"gamePassId": 42, "name": "VIP Pass"}))],
            json!({"developerProducts": [], "nextPageToken": null}),
            json!({"badges": [], "nextPageCursor": null}),
        )
        .await;
        mount_place(
            &server,
            777,
            json!({"displayName": "Imported Game", "description": "Imported description", "serverSize": 50, "root": true}),
        )
        .await;
        mount_place(
            &server,
            888,
            json!({"displayName": "Lobby", "description": "", "serverSize": 12, "path": "universes/1/places/888"}),
        )
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("rblxsync.yml");
        std::fs::write(
            &cfg,
            "universe:\n  id: 1\nenvironments:\n  dev:\n    universe:\n      id: 2\n\
             game_passes:\n  - name: VIP Pass\n    ids: { dev: 99 }\n\
             places:\n  - place_id: 888\n    ids: { dev: 98 }\n    file_path: lobby.rbxl\n    publish: true\n",
        )
        .unwrap();

        import(client(&server), &cfg, None, vec![888], vec![])
            .await
            .unwrap();

        let parsed = RblxSyncConfig::load(&cfg).unwrap();
        assert!(parsed.environments.contains_key("dev"));
        assert_eq!(parsed.game_passes[0].id, Some(42));
        assert_eq!(parsed.game_passes[0].ids.get("dev"), Some(&99));

        let lobby = parsed
            .places
            .iter()
            .find(|p| p.place_id == Some(888))
            .unwrap();
        assert_eq!(lobby.name.as_deref(), Some("Lobby"));
        assert_eq!(lobby.description, None);
        assert_eq!(lobby.server_size, Some(12));
        assert_eq!(lobby.ids.get("dev"), Some(&98));
        assert_eq!(lobby.file_path, "lobby.rbxl");

        // The root's name and description stay in `universe:` only.
        let root = parsed
            .places
            .iter()
            .find(|p| p.place_id == Some(777))
            .unwrap();
        assert_eq!(root.name, None);
        assert_eq!(root.description, None);
        assert_eq!(root.server_size, Some(50));
        assert_eq!(parsed.universe.name.as_deref(), Some("Imported Game"));
        validate(&parsed).unwrap();
    }
}
