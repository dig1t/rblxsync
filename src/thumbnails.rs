//! Experience images: the icon, the game page carousel and the home page tiles.
//!
//! Each configured image is paired with an earlier upload of the same bytes
//! (the lock file keeps each upload's SHA-256), so only new and edited images
//! are uploaded. An upload that drops out of the config leaves the page it was
//! on. Thumbnails rblxsync didn't upload always stay.

use crate::api::{
    root_place_id, GamePageThumbnail, HomePageThumbnail, PersonalizedConfig, RobloxClient,
};
use crate::commands::{calculate_file_hash, read_icon};
use crate::config::{RblxSyncConfig, ThumbnailConfig, ThumbnailsConfig};
use crate::state::{SyncState, ThumbnailState};
use anyhow::{anyhow, Context, Result};
use log::{info, warn};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Roblox shows at most this many images on a game page.
const GAME_PAGE_MAX: usize = 10;
/// A home page personalization serves at most this many thumbnails.
const HOME_PAGE_MAX: usize = 5;

/// Checks that need no files or network.
pub fn validate(thumbnails: &ThumbnailsConfig) -> Result<()> {
    if thumbnails.game_page.len() > GAME_PAGE_MAX {
        return Err(anyhow!(
            "thumbnails.game_page lists {} images; a game page shows at most {}",
            thumbnails.game_page.len(),
            GAME_PAGE_MAX
        ));
    }
    if thumbnails.home_page.len() > HOME_PAGE_MAX {
        return Err(anyhow!(
            "thumbnails.home_page lists {} images; the home page serves at most {}",
            thumbnails.home_page.len(),
            HOME_PAGE_MAX
        ));
    }
    if let Some(t) = thumbnails.home_page.iter().find(|t| t.alt_text.is_some()) {
        return Err(anyhow!(
            "thumbnails.home_page '{}': alt_text only works on game_page thumbnails",
            t.image
        ));
    }
    Ok(())
}

/// Preflight problems: configured images that aren't files.
pub fn missing_images(config: &RblxSyncConfig) -> Vec<String> {
    let assets_dir = Path::new(&config.assets_dir);
    let wanted = &config.thumbnails;
    let thumbnails = wanted.game_page.iter().chain(&wanted.home_page);
    (config.universe.icon.iter())
        .map(|icon| ("Experience icon", assets_dir.join(icon)))
        .chain(thumbnails.map(|t| ("Thumbnail image", assets_dir.join(&t.image))))
        .filter(|(_, path)| !path.is_file())
        .map(|(kind, path)| format!("{} not found at {}", kind, path.display()))
        .collect()
}

/// A configured image and the upload it maps to (`None` until uploaded).
struct Slot<Id> {
    image: String,
    hash: String,
    alt_text: Option<String>,
    id: Option<Id>,
}

/// The icon and the game page both live on the root place, and their images
/// belong to whoever owns the experience.
#[derive(Clone)]
struct PlaceTarget {
    root_place: u64,
    /// `users/<id>` or `groups/<id>`.
    owner: String,
}

impl PlaceTarget {
    fn new(universe: &serde_json::Value) -> Result<Self> {
        let owner = universe["group"]
            .as_str()
            .or_else(|| universe["user"].as_str())
            .ok_or_else(|| anyhow!("The universe resource names no owner"))?;
        Ok(Self {
            root_place: root_place_id(universe)?,
            owner: owner.to_string(),
        })
    }
}

struct IconPlan {
    /// `None` when a dry run couldn't read it.
    target: Option<PlaceTarget>,
    slot: Slot<u64>,
    /// The image Roblox shows now, when known.
    current: Option<u64>,
}

struct GamePagePlan {
    /// `None` when a dry run couldn't read it.
    target: Option<PlaceTarget>,
    slots: Vec<Slot<u64>>,
    /// Uploads that dropped out: a removed entry, or a file that changed.
    stale: Vec<ThumbnailState<u64>>,
    /// The page as Roblox shows it now. `None` when a dry run couldn't read it.
    page: Option<Vec<GamePageThumbnail>>,
    /// Images and videos on the page rblxsync didn't upload, in page order.
    unmanaged: Vec<GamePageThumbnail>,
}

struct HomePagePlan {
    slots: Vec<Slot<String>>,
    stale: Vec<ThumbnailState<String>>,
    /// `None` when a dry run couldn't read them.
    remote: Option<Vec<HomePageThumbnail>>,
    active: Option<PersonalizedConfig>,
}

/// What a run does to the thumbnails, worked out before it changes anything.
pub struct ThumbnailPlan {
    universe_id: u64,
    assets_dir: PathBuf,
    dry_run: bool,
    /// The run's environment, whose lock file each change is saved to.
    env: Option<String>,
    icon: Option<IconPlan>,
    game_page: Option<GamePagePlan>,
    home_page: Option<HomePagePlan>,
}

/// Reads what Roblox has and pairs it with the config, so a problem (no room
/// on the game page, a listing the API key can't read) stops the run before
/// it changes anything. An empty list in the config skips that set.
pub async fn plan(
    config: &RblxSyncConfig,
    state: &SyncState,
    client: &RobloxClient,
    dry_run: bool,
) -> Result<ThumbnailPlan> {
    let universe_id = config.universe.id;
    let assets_dir = PathBuf::from(&config.assets_dir);
    let wanted = &config.thumbnails;
    let locked = &state.thumbnails;

    let mut target = None;
    let mut images = None;
    if config.universe.icon.is_some() || !wanted.game_page.is_empty() {
        target = readable(
            client
                .get_universe(universe_id)
                .await
                .and_then(|universe| PlaceTarget::new(&universe)),
            dry_run,
            "the experience",
        )?;
        if let Some(target) = &target {
            images = readable(
                client.get_place_images(target.root_place).await,
                dry_run,
                "the experience's icon and game page",
            )?;
        }
    }

    // An image asset outlives its place on the page, so one taken off in the
    // Creator Hub goes back without another upload.
    let uploaded = |_: &u64| true;
    let icon = match &config.universe.icon {
        None => None,
        Some(image) => {
            let entry = ThumbnailConfig {
                image: image.clone(),
                alt_text: None,
            };
            let (mut slots, _) =
                pair(&assets_dir, &[entry], locked.icon.as_slice(), uploaded).await?;
            Some(IconPlan {
                target: target.clone(),
                slot: slots.remove(0),
                current: images.as_ref().and_then(|i| i.icon),
            })
        }
    };

    let game_page = if wanted.game_page.is_empty() {
        None
    } else {
        let page = images.map(|i| i.previews);
        let (slots, stale) =
            pair(&assets_dir, &wanted.game_page, &locked.game_page, uploaded).await?;
        let unmanaged: Vec<GamePageThumbnail> = page
            .iter()
            .flatten()
            .filter(|t| !locked.game_page.iter().any(|l| l.id == t.id))
            .cloned()
            .collect();
        if slots.len() + unmanaged.len() > GAME_PAGE_MAX {
            return Err(anyhow!(
                "The game page holds at most {} images and videos, and this run would leave {}: {} from rblxsync.yml plus {} rblxsync didn't upload ({:?}). Delete some in the Creator Hub or list fewer under thumbnails.game_page. No changes were made.",
                GAME_PAGE_MAX,
                slots.len() + unmanaged.len(),
                slots.len(),
                unmanaged.len(),
                unmanaged.iter().map(|t| t.id).collect::<Vec<_>>()
            ));
        }
        Some(GamePagePlan {
            target,
            slots,
            stale,
            page,
            unmanaged,
        })
    };

    let home_page = if wanted.home_page.is_empty() {
        None
    } else {
        let remote = readable(
            client.list_home_page_thumbnails(universe_id).await,
            dry_run,
            "the home page thumbnails",
        )?;
        let active = readable(
            client.get_active_personalization(universe_id).await,
            dry_run,
            "the home page personalization",
        )?
        .flatten();
        let exists = |id: &String| {
            remote
                .as_ref()
                .is_none_or(|r| r.iter().any(|t| &t.id == id))
        };
        let (slots, stale) =
            pair(&assets_dir, &wanted.home_page, &locked.home_page, exists).await?;
        Some(HomePagePlan {
            slots,
            stale,
            remote,
            active,
        })
    };

    Ok(ThumbnailPlan {
        universe_id,
        assets_dir,
        dry_run,
        env: config.env.clone(),
        icon,
        game_page,
        home_page,
    })
}

/// A read the plan needs. A dry run carries on without it and trusts the
/// lock file, so a preview works offline or before the API key has the
/// thumbnail permissions.
fn readable<T>(read: Result<T>, dry_run: bool, what: &str) -> Result<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(e) if dry_run => {
            warn!(
                "Dry Run: could not read {} (trusting rblxsync-lock.yml): {:#}",
                what, e
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Pairs each configured image with an earlier upload of the same bytes
/// that Roblox still has. Lock entries left unpaired are stale.
async fn pair<Id: Clone>(
    assets_dir: &Path,
    wanted: &[ThumbnailConfig],
    locked: &[ThumbnailState<Id>],
    exists: impl Fn(&Id) -> bool,
) -> Result<(Vec<Slot<Id>>, Vec<ThumbnailState<Id>>)> {
    let mut unpaired: Vec<&ThumbnailState<Id>> = locked.iter().collect();
    let mut slots = Vec::with_capacity(wanted.len());
    for entry in wanted {
        let hash = calculate_file_hash(&assets_dir.join(&entry.image)).await?;
        let id = unpaired
            .iter()
            .position(|l| l.hash == hash && exists(&l.id))
            .map(|i| unpaired.remove(i).id.clone());
        slots.push(Slot {
            image: entry.image.clone(),
            hash,
            alt_text: entry.alt_text.clone(),
            id,
        });
    }
    Ok((slots, unpaired.into_iter().cloned().collect()))
}

impl ThumbnailPlan {
    /// Makes Roblox match the plan. Each upload and delete is written to the
    /// lock file as it happens, so a run that fails partway loses none.
    pub async fn apply(
        mut self,
        state: &mut SyncState,
        client: &RobloxClient,
        lock_dir: &Path,
    ) -> Result<()> {
        if let Some(plan) = self.icon.take() {
            self.apply_icon(plan, state, client, lock_dir).await?;
        }
        if let Some(plan) = self.game_page.take() {
            self.apply_game_page(plan, state, client, lock_dir).await?;
        }
        if let Some(plan) = self.home_page.take() {
            self.apply_home_page(plan, state, client, lock_dir).await?;
        }
        Ok(())
    }

    async fn apply_icon(
        &self,
        plan: IconPlan,
        state: &mut SyncState,
        client: &RobloxClient,
        lock_dir: &Path,
    ) -> Result<()> {
        info!("Syncing Experience Icon...");
        let IconPlan {
            target,
            slot,
            current,
        } = plan;
        if slot.id.is_some() && (current == slot.id || (self.dry_run && current.is_none())) {
            info!("  [SKIP] Icon '{}' - no changes detected", slot.image);
            return Ok(());
        }
        let (false, Some(target)) = (self.dry_run, target) else {
            info!("  [UPDATE] Icon '{}' - would set", slot.image);
            return Ok(());
        };
        let id = match slot.id {
            Some(id) => id,
            None => {
                let image = read_icon(&self.assets_dir.join(&slot.image)).await?;
                let id = client
                    .upload_image(&target.owner, &slot.image, image)
                    .await
                    .with_context(|| format!("Failed to upload the icon '{}'", slot.image))?;
                state.thumbnails.icon = Some(ThumbnailState {
                    image: slot.image.clone(),
                    id,
                    hash: slot.hash,
                });
                state.save(lock_dir, self.env.as_deref())?;
                id
            }
        };
        client.set_place_icon(target.root_place, id).await?;
        info!("  [UPDATED] Icon '{}' (ID: {})", slot.image, id);
        Ok(())
    }

    /// Uploads what's missing, then replaces the page's list in one call. An
    /// upload that dropped out leaves the page by not being in that list; its
    /// image asset stays on Roblox, which has no API to delete one.
    async fn apply_game_page(
        &self,
        plan: GamePagePlan,
        state: &mut SyncState,
        client: &RobloxClient,
        lock_dir: &Path,
    ) -> Result<()> {
        info!("Syncing Game Page Thumbnails...");
        let GamePagePlan {
            target,
            mut slots,
            stale,
            page,
            unmanaged,
        } = plan;
        let on_page = |id: u64| page.iter().flatten().find(|t| t.id == id);

        let mut uploaded = 0;
        for slot in slots.iter_mut().filter(|s| s.id.is_none()) {
            uploaded += 1;
            let (false, Some(target)) = (self.dry_run, &target) else {
                info!(
                    "  [UPLOAD] Game page thumbnail '{}' - would upload",
                    slot.image
                );
                continue;
            };
            let image = read_icon(&self.assets_dir.join(&slot.image)).await?;
            let id = client
                .upload_image(&target.owner, &slot.image, image)
                .await
                .with_context(|| {
                    format!("Failed to upload game page thumbnail '{}'", slot.image)
                })?;
            info!(
                "  [UPLOADED] Game page thumbnail '{}' (ID: {})",
                slot.image, id
            );
            slot.id = Some(id);
            state.thumbnails.game_page.push(ThumbnailState {
                image: slot.image.clone(),
                id,
                hash: slot.hash.clone(),
            });
            state.save(lock_dir, self.env.as_deref())?;
        }

        let mut removed = 0;
        for old in stale.iter().filter(|old| on_page(old.id).is_some()) {
            removed += 1;
            info!(
                "  [REMOVE] Game page thumbnail {} (from '{}')",
                old.id, old.image
            );
        }

        // The configured images in config order, then everything else the
        // page has. An entry without alt text keeps what Roblox has.
        let want: Vec<GamePageThumbnail> = slots
            .iter()
            .filter_map(|slot| {
                let id = slot.id?;
                let alt_text = slot
                    .alt_text
                    .clone()
                    .or_else(|| on_page(id).map(|t| t.alt_text.clone()))
                    .unwrap_or_default();
                Some(GamePageThumbnail { id, alt_text })
            })
            .chain(unmanaged.iter().cloned())
            .collect();
        let changed = uploaded > 0 || page.as_ref().is_some_and(|page| *page != want);
        match target {
            Some(target) if changed && !self.dry_run => {
                client.set_game_page(target.root_place, &want).await?;
                info!("  [UPDATED] Game page - {} thumbnail(s)", want.len());
            }
            _ if changed => info!(
                "  [UPDATE] Game page - would show {} thumbnail(s)",
                slots.len() + unmanaged.len()
            ),
            _ => info!("  [SKIP] Game page - no changes detected"),
        }

        if !self.dry_run {
            state.thumbnails.game_page = slots
                .iter()
                .filter_map(|s| {
                    Some(ThumbnailState {
                        image: s.image.clone(),
                        id: s.id?,
                        hash: s.hash.clone(),
                    })
                })
                .collect();
            state.save(lock_dir, self.env.as_deref())?;
        }

        if !unmanaged.is_empty() {
            warn!(
                "{} game page thumbnail(s) rblxsync didn't upload stay after yours: {:?}. Delete them in the Creator Hub if you don't want them.",
                unmanaged.len(),
                unmanaged.iter().map(|t| t.id).collect::<Vec<_>>()
            );
        }
        info!(
            "Game Page Thumbnails Summary: {} uploaded, {} removed, {} unchanged",
            uploaded,
            removed,
            slots.len() - uploaded
        );
        Ok(())
    }

    async fn apply_home_page(
        &self,
        plan: HomePagePlan,
        state: &mut SyncState,
        client: &RobloxClient,
        lock_dir: &Path,
    ) -> Result<()> {
        info!("Syncing Home Page Thumbnails...");
        let HomePagePlan {
            mut slots,
            stale,
            remote,
            active,
        } = plan;
        let (universe_id, dry_run) = (self.universe_id, self.dry_run);
        // Moderation and spam status by id, joined by each finished upload.
        let mut status: HashMap<String, HomePageThumbnail> = remote
            .iter()
            .flatten()
            .map(|t| (t.id.clone(), t.clone()))
            .collect();

        let mut uploaded = 0;
        for slot in slots.iter_mut().filter(|s| s.id.is_none()) {
            uploaded += 1;
            if dry_run {
                info!(
                    "  [UPLOAD] Home page thumbnail '{}' - would upload",
                    slot.image
                );
                continue;
            }
            let image = read_icon(&self.assets_dir.join(&slot.image)).await?;
            let done = async {
                let operation = client
                    .upload_home_page_thumbnail(universe_id, image)
                    .await?;
                client
                    .wait_for_home_page_upload(universe_id, &operation)
                    .await
            }
            .await
            .with_context(|| format!("Failed to upload home page thumbnail '{}'", slot.image))?;
            info!(
                "  [UPLOADED] Home page thumbnail '{}' (ID: {}, moderation: {})",
                slot.image, done.id, done.moderation_status
            );
            state.thumbnails.home_page.push(ThumbnailState {
                image: slot.image.clone(),
                id: done.id.clone(),
                hash: slot.hash.clone(),
            });
            state.save(lock_dir, self.env.as_deref())?;
            slot.id = Some(done.id.clone());
            status.insert(done.id.clone(), done);
        }

        // Warned before the personalization call, which may fail over them.
        for slot in &slots {
            let Some(t) = slot.id.as_ref().and_then(|id| status.get(id)) else {
                continue;
            };
            if t.moderation_status == "Rejected" {
                warn!(
                    "Home page thumbnail '{}' was rejected by Roblox moderation and won't show. Replace the image.",
                    slot.image
                );
            }
            if t.status == "Spammy" {
                warn!(
                    "Roblox flagged home page thumbnail '{}' as spam. Replace the image.",
                    slot.image
                );
            }
        }

        // Serve exactly these: update the active personalization (it keeps
        // its statistics), or start one.
        let want: Vec<String> = slots.iter().filter_map(|s| s.id.clone()).collect();
        let wanted: HashSet<&String> = want.iter().collect();
        let serving: Option<HashSet<&String>> =
            active.as_ref().map(|a| a.thumbnail_ids.iter().collect());
        let stops = serving
            .as_ref()
            .map_or(0, |s| s.difference(&wanted).count());
        match &active {
            _ if uploaded == 0 && serving.as_ref() == Some(&wanted) => info!(
                "  [SKIP] Home page personalization - already serves these {} thumbnail(s)",
                want.len()
            ),
            Some(config) if dry_run => info!(
                "  [UPDATE] Home page personalization {} - would serve {} thumbnail(s) and stop serving {}, keeping its statistics",
                config.id,
                slots.len(),
                stops
            ),
            Some(config) => {
                client
                    .update_personalization(universe_id, &config.id, &want)
                    .await?;
                info!(
                    "  [UPDATED] Home page personalization {} - serves {} thumbnail(s), statistics kept",
                    config.id,
                    want.len()
                );
            }
            None if dry_run => info!(
                "  [CREATE] Home page personalization - would serve {} thumbnail(s)",
                slots.len()
            ),
            None => {
                client.create_personalization(universe_id, &want).await?;
                info!(
                    "  [CREATED] Home page personalization - serves {} thumbnail(s)",
                    want.len()
                );
            }
        }

        // Delete stale uploads now that nothing serves them.
        let doomed: Vec<&ThumbnailState<String>> = stale
            .iter()
            .filter(|t| {
                remote
                    .as_ref()
                    .is_none_or(|r| r.iter().any(|r| r.id == t.id))
            })
            .collect();
        let mut failed: Vec<String> = Vec::new();
        if dry_run {
            for t in &doomed {
                info!(
                    "  [DELETE] Home page thumbnail {} (from '{}') - would delete",
                    t.id, t.image
                );
            }
        } else if !doomed.is_empty() {
            let ids: Vec<String> = doomed.iter().map(|t| t.id.clone()).collect();
            failed = client
                .delete_home_page_thumbnails(universe_id, &ids)
                .await?;
            for t in &doomed {
                if failed.contains(&t.id) {
                    warn!(
                        "Roblox didn't delete home page thumbnail {} (from '{}'); the next run tries again",
                        t.id, t.image
                    );
                } else {
                    info!(
                        "  [DELETED] Home page thumbnail {} (from '{}')",
                        t.id, t.image
                    );
                }
            }
        }
        if !dry_run {
            state.thumbnails.home_page = slots
                .iter()
                .filter_map(|s| {
                    Some(ThumbnailState {
                        image: s.image.clone(),
                        id: s.id.clone()?,
                        hash: s.hash.clone(),
                    })
                })
                .chain(stale.iter().filter(|t| failed.contains(&t.id)).cloned())
                .collect();
            state.save(lock_dir, self.env.as_deref())?;
        }

        info!(
            "Home Page Thumbnails Summary: {} uploaded, {} deleted, {} unchanged",
            uploaded,
            doomed.len() - failed.len(),
            slots.len() - uploaded
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::multipart_field;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    /// The root place's asset, which holds the icon and the game page.
    const PLACE: &str = "/assets/v1/assets/9";
    const ASSETS: &str = "/assets/v1/assets";
    const HOME: &str = "/thumbnail-personalization-api/v1/universes/1";

    fn client(server: &MockServer) -> RobloxClient {
        RobloxClient::with_base_url("test-key".to_string(), server.uri())
    }

    fn sha(content: &str) -> String {
        format!("{:x}", Sha256::digest(content.as_bytes()))
    }

    /// An assets dir holding `files`, each written with `<stem>-png` bytes.
    fn assets(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in files {
            let stem = file.trim_end_matches(".png");
            std::fs::write(dir.path().join(file), format!("{}-png", stem)).unwrap();
        }
        dir
    }

    fn config(assets_dir: &Path, thumbnails: &str) -> RblxSyncConfig {
        serde_yaml::from_str(&format!(
            "assets_dir: {:?}\nuniverse:\n  id: 1\nthumbnails:\n{}",
            assets_dir, thumbnails
        ))
        .unwrap()
    }
    fn icon_config(assets_dir: &Path, icon: &str) -> RblxSyncConfig {
        serde_yaml::from_str(&format!(
            "assets_dir: {:?}\nuniverse:\n  id: 1\n  icon: {}\n",
            assets_dir, icon
        ))
        .unwrap()
    }
    fn lock<Id>(image: &str, id: Id, content: &str) -> ThumbnailState<Id> {
        ThumbnailState {
            image: image.to_string(),
            id,
            hash: sha(content),
        }
    }

    async fn sync(
        config: &RblxSyncConfig,
        mut state: SyncState,
        server: &MockServer,
        dry_run: bool,
        lock_dir: &Path,
    ) -> Result<SyncState> {
        let client = client(server);
        plan(config, &state, &client, dry_run)
            .await?
            .apply(&mut state, &client, lock_dir)
            .await?;
        Ok(state)
    }

    /// JSON bodies of the requests the mock server got for `verb` on `url_path`.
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

    fn json_body(body: &[u8]) -> Value {
        serde_json::from_slice(body).unwrap()
    }

    /// Every request that wasn't a GET, as "METHOD path".
    async fn writes(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    /// A group's experience whose root place 9 holds `images` (`icon`,
    /// `previews`). Uploading `a.png` makes image 11, anything else 22.
    async fn mount_place(server: &MockServer, images: Value) {
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"rootPlace": "universes/1/places/9", "group": "groups/7"}),
                ),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(PLACE))
            .and(query_param("readMask", "icon,previews"))
            .respond_with(ResponseTemplate::new(200).set_body_json(images))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path(ASSETS))
            .respond_with(|req: &Request| {
                let is_a = String::from_utf8_lossy(&req.body).contains("a-png");
                let id = if is_a { "11" } else { "22" };
                ResponseTemplate::new(200).set_body_json(
                    json!({"path": "operations/1", "done": true, "response": {"assetId": id}}),
                )
            })
            .mount(server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(PLACE))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"path": "operations/2", "done": true, "response": {}})),
            )
            .mount(server)
            .await;
    }
    /// What each PATCH of the root place sent in its `request` part.
    async fn place_patches(server: &MockServer) -> Vec<Value> {
        bodies(server, "PATCH", PLACE)
            .await
            .iter()
            .map(|body| json_body(multipart_field(body, "request").unwrap().as_bytes()))
            .collect()
    }
    async fn mount_home_page(server: &MockServer, thumbnails: Value, configs: Value) {
        Mock::given(method("GET"))
            .and(path(format!("{}/thumbnails", HOME)))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"homepageThumbnails": thumbnails, "nextCursor": null})),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{}/personalization", HOME)))
            .and(query_param("status", "Active"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"personalizedConfigs": configs, "nextCursor": null})),
            )
            .mount(server)
            .await;
    }

    /// Home page uploads answer `op-<stem>`, which finishes as `h-<stem>`.
    async fn mount_home_page_uploads(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path(format!("{}/thumbnails/uploads", HOME)))
            .respond_with(|req: &Request| {
                let body = String::from_utf8_lossy(&req.body);
                let stem = body
                    .split("filename=\"")
                    .nth(1)
                    .unwrap()
                    .split('.')
                    .next()
                    .unwrap();
                ResponseTemplate::new(200).set_body_json(
                    json!({"fileToOperationIdDict": {"upload.png": format!("op-{}", stem)}}),
                )
            })
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{}/thumbnails/uploads/status", HOME)))
            .respond_with(|req: &Request| {
                let (_, op) = req.url.query_pairs().find(|(k, _)| k == "operationIds").unwrap();
                let id = op.replace("op-", "h-");
                ResponseTemplate::new(200).set_body_json(json!({
                    "uploadStatus": 2,
                    "uploadThumbnailStatusDict": {
                        op.to_string(): {"homepageThumbnailId": id, "assetId": 5, "moderationStatus": "Reviewing"}
                    }
                }))
            })
            .mount(server)
            .await;
    }

    #[test]
    fn validate_caps_both_pages() {
        let dir = assets(&[]);
        let eleven = "  game_page:\n".to_string() + &"    - image: a.png\n".repeat(11);
        let msg = validate(&config(dir.path(), &eleven).thumbnails)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("at most 10"), "msg: {}", msg);
        let six = "  home_page:\n".to_string() + &"    - image: a.png\n".repeat(6);
        let msg = validate(&config(dir.path(), &six).thumbnails)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("at most 5"), "msg: {}", msg);

        let alt = "  home_page:\n    - image: a.png\n      alt_text: Hi\n";
        let msg = validate(&config(dir.path(), alt).thumbnails)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("alt_text"), "msg: {}", msg);
    }

    // New images go up as the group's Open Use assets, and one call lists them
    // in config order.
    #[tokio::test]
    async fn game_page_uploads_new_images_in_config_order() {
        let server = MockServer::start().await;
        mount_place(&server, json!({})).await;
        let dir = assets(&["a.png", "b.png"]);
        let config = config(
            dir.path(),
            "  game_page:\n    - image: a.png\n      alt_text: Lobby\n    - image: b.png\n",
        );
        let state = sync(&config, SyncState::default(), &server, false, dir.path())
            .await
            .unwrap();
        let uploads = bodies(&server, "POST", ASSETS).await;
        assert_eq!(uploads.len(), 2);
        let request = json_body(multipart_field(&uploads[0], "request").unwrap().as_bytes());
        assert_eq!(
            request["creationContext"],
            json!({"creator": {"groupId": "7"}, "assetPrivacy": "openUse"})
        );
        assert_eq!(
            multipart_field(&uploads[0], "fileContent").as_deref(),
            Some("a-png")
        );
        assert_eq!(
            place_patches(&server).await,
            vec![json!({"assetId": 9, "previews": [
                {"asset": "assets/11", "altText": "Lobby"},
                {"asset": "assets/22"},
            ]})]
        );
        assert_eq!(
            SyncState::load(dir.path(), None).unwrap().thumbnails,
            state.thumbnails
        );
        assert_eq!(
            state.thumbnails.game_page,
            vec![lock("a.png", 11, "a-png"), lock("b.png", 22, "b-png")]
        );
    }
    // A dropped upload leaves the page, an image or video rblxsync didn't
    // upload stays with its alt text, and one taken off in the Creator Hub
    // goes back without a new upload.
    #[tokio::test]
    async fn game_page_replaces_only_its_own_images() {
        let server = MockServer::start().await;
        mount_place(
            &server,
            json!({"previews": [
                {"asset": "assets/99", "altText": "Trailer"},
                {"asset": "assets/33"},
            ]}),
        )
        .await;
        let dir = assets(&["a.png"]);
        let config = config(dir.path(), "  game_page:\n    - image: a.png\n");
        let mut state = SyncState::default();
        state.thumbnails.game_page =
            vec![lock("a.png", 11, "a-png"), lock("old.png", 33, "old-png")];
        let state = sync(&config, state, &server, false, dir.path())
            .await
            .unwrap();
        assert_eq!(writes(&server).await, vec![format!("PATCH {}", PLACE)]);
        assert_eq!(
            place_patches(&server).await,
            vec![json!({"assetId": 9, "previews": [
                {"asset": "assets/11"},
                {"asset": "assets/99", "altText": "Trailer"},
            ]})]
        );
        assert_eq!(state.thumbnails.game_page, vec![lock("a.png", 11, "a-png")]);
    }
    // Alt text set in the Creator Hub isn't a change when the config has none.
    #[tokio::test]
    async fn game_page_already_in_place_is_left_alone() {
        let server = MockServer::start().await;
        mount_place(
            &server,
            json!({"previews": [{"asset": "assets/11/versions/1", "altText": "By hand"}]}),
        )
        .await;
        let dir = assets(&["a.png"]);
        let config = config(dir.path(), "  game_page:\n    - image: a.png\n");
        let mut state = SyncState::default();
        state.thumbnails.game_page = vec![lock("a.png", 11, "a-png")];
        sync(&config, state, &server, false, dir.path())
            .await
            .unwrap();
        assert!(writes(&server).await.is_empty());
    }
    // Uploaded once; after that the same file is only pointed at again, and
    // only when Roblox shows another image.
    #[tokio::test]
    async fn icon_uploads_once_and_is_put_back_without_an_upload() {
        let server = MockServer::start().await;
        mount_place(&server, json!({"icon": "assets/5"})).await;
        let dir = assets(&["a.png"]);
        let config = icon_config(dir.path(), "a.png");
        let state = sync(&config, SyncState::default(), &server, false, dir.path())
            .await
            .unwrap();
        assert_eq!(state.thumbnails.icon, Some(lock("a.png", 11, "a-png")));
        let set = json!({"assetId": 9, "icon": "assets/11"});
        assert_eq!(place_patches(&server).await, vec![set.clone()]);
        sync(&config, state.clone(), &server, false, dir.path())
            .await
            .unwrap();
        assert_eq!(bodies(&server, "POST", ASSETS).await.len(), 1);
        assert_eq!(place_patches(&server).await, vec![set.clone(), set]);
        let settled = MockServer::start().await;
        mount_place(&settled, json!({"icon": "assets/11"})).await;
        sync(&config, state, &settled, false, dir.path())
            .await
            .unwrap();
        assert!(writes(&settled).await.is_empty());
    }
    // The Assets API puts the reason in the metadata; the error is "Unknown".
    #[tokio::test]
    async fn a_refused_upload_says_why() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(ASSETS))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "path": "operations/1", "done": true,
                "error": {"code": 2, "message": "Unknown"},
                "metadata": {"errors": [{"error": {"message": "Image is too large"}}]},
            })))
            .mount(&server)
            .await;
        let image = (b"a-png".to_vec(), "a.png".to_string());
        let msg = client(&server)
            .upload_image("users/3", "a.png", image)
            .await
            .unwrap_err()
            .to_string();
        assert!(msg.contains("Image is too large"), "msg: {}", msg);
    }
    #[tokio::test]
    async fn game_page_cap_counts_images_rblxsync_did_not_upload() {
        let server = MockServer::start().await;
        let by_hand: Vec<Value> = (1..=8)
            .map(|id| json!({"asset": format!("assets/{}", id)}))
            .collect();
        mount_place(&server, json!({"previews": by_hand})).await;

        let dir = assets(&["a.png", "b.png", "c.png"]);
        let config = config(
            dir.path(),
            "  game_page:\n    - image: a.png\n    - image: b.png\n    - image: c.png\n",
        );
        let msg = plan(&config, &SyncState::default(), &client(&server), false)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(msg.contains("would leave 11"), "msg: {}", msg);
    }

    #[tokio::test]
    async fn home_page_uploads_then_starts_a_personalization() {
        let server = MockServer::start().await;
        mount_home_page(&server, json!([]), json!([])).await;
        mount_home_page_uploads(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("{}/personalization/create", HOME)))
            .respond_with(ResponseTemplate::new(200).set_body_string("\"cfg-1\""))
            .mount(&server)
            .await;

        let dir = assets(&["a.png", "b.png"]);
        let config = config(
            dir.path(),
            "  home_page:\n    - image: a.png\n    - image: b.png\n",
        );
        let state = sync(&config, SyncState::default(), &server, false, dir.path())
            .await
            .unwrap();

        let uploads = bodies(&server, "POST", &format!("{}/thumbnails/uploads", HOME)).await;
        assert_eq!(
            multipart_field(&uploads[0], "files").as_deref(),
            Some("a-png")
        );
        let create = bodies(&server, "POST", &format!("{}/personalization/create", HOME)).await;
        assert_eq!(
            json_body(&create[0]),
            json!({"homepageThumbnailIds": ["h-a", "h-b"]})
        );
        assert_eq!(
            state.thumbnails.home_page,
            vec![
                lock("a.png", "h-a".to_string(), "a-png"),
                lock("b.png", "h-b".to_string(), "b-png")
            ]
        );
    }

    // The active personalization is updated in place (keeping its
    // statistics), and the upload it stopped serving is deleted after.
    #[tokio::test]
    async fn home_page_updates_the_active_set_then_deletes_the_dropped_upload() {
        let server = MockServer::start().await;
        let thumb = |id: &str| json!({"homepageThumbnailId": id, "moderationStatus": "Approved", "homepageThumbnailStatus": "Active"});
        let serving =
            |id: &str| json!({"homepageThumbnailId": id, "personalizedThumbnailStatus": "Active"});
        mount_home_page(
            &server,
            json!([thumb("h-a"), thumb("h-old")]),
            json!([{"id": "cfg-1", "personalizedConfigStatus": "Active", "thumbnails": [serving("h-a"), serving("h-old")]}]),
        )
        .await;
        mount_home_page_uploads(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("{}/personalization/update", HOME)))
            .respond_with(ResponseTemplate::new(200).set_body_string("cfg-1"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("{}/thumbnails", HOME)))
            .and(query_param("homepageThumbnailIds", "h-old"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"h-old": true})))
            .mount(&server)
            .await;

        let dir = assets(&["a.png", "b.png"]);
        let config = config(
            dir.path(),
            "  home_page:\n    - image: a.png\n    - image: b.png\n",
        );
        let mut state = SyncState::default();
        state.thumbnails.home_page = vec![
            lock("a.png", "h-a".to_string(), "a-png"),
            lock("old.png", "h-old".to_string(), "old-png"),
        ];
        let state = sync(&config, state, &server, false, dir.path())
            .await
            .unwrap();

        assert_eq!(
            writes(&server).await,
            vec![
                format!("POST {}/thumbnails/uploads", HOME),
                format!("POST {}/personalization/update", HOME),
                format!("DELETE {}/thumbnails", HOME),
            ]
        );
        let update = bodies(&server, "POST", &format!("{}/personalization/update", HOME)).await;
        assert_eq!(
            json_body(&update[0]),
            json!({"id": "cfg-1", "homepageThumbnailIds": ["h-a", "h-b"]})
        );
        assert_eq!(
            state.thumbnails.home_page,
            vec![
                lock("a.png", "h-a".to_string(), "a-png"),
                lock("b.png", "h-b".to_string(), "b-png")
            ]
        );
    }

    // Serving the same set in another order is no change.
    #[tokio::test]
    async fn home_page_already_serving_the_set_is_left_alone() {
        let server = MockServer::start().await;
        let thumb = |id: &str| json!({"homepageThumbnailId": id, "moderationStatus": "Approved", "homepageThumbnailStatus": "Active"});
        let serving =
            |id: &str| json!({"homepageThumbnailId": id, "personalizedThumbnailStatus": "Active"});
        mount_home_page(
            &server,
            json!([thumb("h-a"), thumb("h-b")]),
            json!([{"id": "cfg-1", "thumbnails": [serving("h-b"), serving("h-a")]}]),
        )
        .await;

        let dir = assets(&["a.png", "b.png"]);
        let config = config(
            dir.path(),
            "  home_page:\n    - image: a.png\n    - image: b.png\n",
        );
        let mut state = SyncState::default();
        state.thumbnails.home_page = vec![
            lock("a.png", "h-a".to_string(), "a-png"),
            lock("b.png", "h-b".to_string(), "b-png"),
        ];
        sync(&config, state, &server, false, dir.path())
            .await
            .unwrap();

        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn dry_run_only_reads() {
        let server = MockServer::start().await;
        mount_place(&server, json!({"previews": [{"asset": "assets/33"}]})).await;
        mount_home_page(&server, json!([]), json!([])).await;

        let dir = assets(&["a.png"]);
        let mut config = config(
            dir.path(),
            "  game_page:\n    - image: a.png\n      alt_text: Lobby\n  home_page:\n    - image: a.png\n",
        );
        config.universe.icon = Some("a.png".to_string());
        let mut state = SyncState::default();
        state.thumbnails.game_page = vec![lock("old.png", 33, "old-png")];
        let after = sync(&config, state.clone(), &server, true, dir.path())
            .await
            .unwrap();

        assert!(writes(&server).await.is_empty());
        assert_eq!(after.thumbnails, state.thumbnails);
        assert!(!dir.path().join("rblxsync-lock.yml").exists());
    }
}
