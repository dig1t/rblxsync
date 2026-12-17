//! Experience images: the icon and the game page carousel (the root place's
//! `icon` and `previews` in the Assets API) and the home page tiles (the
//! thumbnail personalization API).

use super::{send_with_retry, truncate_body, RobloxClient};
use anyhow::{anyhow, Context, Result};
use reqwest::multipart::{Form, Part};
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Value};

/// A thumbnail (image or video) on the game page.
#[derive(Debug, Clone, PartialEq)]
pub struct GamePageThumbnail {
    pub id: u64,
    /// Empty when it has none.
    pub alt_text: String,
}

/// The images the Assets API keeps on a place.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlaceImages {
    /// Image asset id of the icon, if one was ever set.
    pub icon: Option<u64>,
    /// The game page thumbnails, in display order.
    pub previews: Vec<GamePageThumbnail>,
}

/// The id in an asset path: `assets/123` or `assets/123/versions/1`.
fn asset_id(path: &str) -> Option<u64> {
    path.strip_prefix("assets/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

/// A home page thumbnail.
#[derive(Debug, Clone, PartialEq)]
pub struct HomePageThumbnail {
    /// Homepage thumbnail id.
    pub id: String,
    /// `Reviewing`, `Approved`, `Rejected` or `Unspecified`.
    pub moderation_status: String,
    /// `Active`, or `Spammy` once Roblox flags it as spam.
    pub status: String,
}

/// The home page personalization Roblox is serving.
#[derive(Debug, Clone, PartialEq)]
pub struct PersonalizedConfig {
    pub id: String,
    /// The thumbnails it serves.
    pub thumbnail_ids: Vec<String>,
}

/// A scalar these endpoints send as a string in some places and a number in
/// others (ids, statuses), as text.
fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Content type of a thumbnail image, by file extension.
fn image_mime(filename: &str) -> &'static str {
    let ext = filename.rsplit('.').next().unwrap_or_default();
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tga" => "image/tga",
        _ => "image/png",
    }
}

/// An image file as one multipart part.
fn image_part((bytes, filename): &(Vec<u8>, String)) -> Part {
    Part::bytes(bytes.clone())
        .file_name(filename.clone())
        .mime_str(image_mime(filename))
        .expect("image MIME types are valid")
}

impl RobloxClient {
    /// Sends a request, retrying 429s, and returns the body of a 2xx
    /// response. Some of these endpoints answer with a bare string, which
    /// `execute` would fail to parse after the change went through.
    async fn send_text(&self, build: impl Fn() -> RequestBuilder) -> Result<String> {
        let response = send_with_retry(build).await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        log::debug!(
            "Thumbnail API response status: {}, body: {}",
            status,
            truncate_body(&text)
        );
        if !status.is_success() {
            return Err(anyhow!(
                "Open Cloud API request failed: {} - {}",
                status,
                text
            ));
        }
        Ok(text)
    }

    /// [`send_text`](Self::send_text), parsed as JSON. An empty body is `null`.
    async fn send_json(&self, build: impl Fn() -> RequestBuilder) -> Result<Value> {
        let text = self.send_text(build).await?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("Failed to parse response: {}", text))
    }

    // --- Game page and icon (Assets API) ---

    /// The place's icon and game page thumbnails, as the Assets API holds them.
    pub async fn get_place_images(&self, place_id: u64) -> Result<PlaceImages> {
        let url = format!("{}/assets/v1/assets/{}", self.base_url, place_id);
        let body = self
            .send_json(|| {
                self.request(Method::GET, &url)
                    .query(&[("readMask", "icon,previews")])
            })
            .await
            .context("Failed to read the place's images (needs asset:read)")?;
        Ok(PlaceImages {
            icon: body["icon"].as_str().and_then(asset_id),
            previews: body["previews"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    Some(GamePageThumbnail {
                        id: p["asset"].as_str().and_then(asset_id)?,
                        alt_text: as_text(&p["altText"]).unwrap_or_default(),
                    })
                })
                .collect(),
        })
    }

    /// Replaces the place's whole game page list, in display order.
    pub async fn set_game_page(&self, place_id: u64, page: &[GamePageThumbnail]) -> Result<()> {
        let previews: Vec<Value> = page
            .iter()
            .map(|t| {
                let mut preview = json!({ "asset": format!("assets/{}", t.id) });
                if !t.alt_text.is_empty() {
                    preview["altText"] = json!(t.alt_text);
                }
                preview
            })
            .collect();
        self.update_place_asset(place_id, "previews", json!(previews))
            .await
            .context("Failed to set the game page thumbnails")
    }

    /// Points the place's icon at an uploaded image.
    pub async fn set_place_icon(&self, place_id: u64, image_id: u64) -> Result<()> {
        self.update_place_asset(place_id, "icon", json!(format!("assets/{}", image_id)))
            .await
            .context("Failed to set the experience icon")
    }

    async fn update_place_asset(&self, place_id: u64, field: &str, value: Value) -> Result<()> {
        let url = format!("{}/assets/v1/assets/{}", self.base_url, place_id);
        let request = json!({ "assetId": place_id, field: value }).to_string();
        let operation = self
            .send_json(|| {
                self.request(Method::PATCH, &url)
                    .query(&[("updateMask", field)])
                    .multipart(Form::new().text("request", request.clone()))
            })
            .await?;
        self.wait_for_asset(operation).await?;
        Ok(())
    }

    /// Uploads an Open Use image and returns its asset id. Icons and game page
    /// thumbnails refuse an image with any other privacy setting. `owner` is
    /// the universe's owner, `users/<id>` or `groups/<id>`.
    pub async fn upload_image(
        &self,
        owner: &str,
        name: &str,
        image: (Vec<u8>, String),
    ) -> Result<u64> {
        let creator = match owner.split_once('/') {
            Some(("users", id)) => json!({ "userId": id }),
            Some(("groups", id)) => json!({ "groupId": id }),
            _ => return Err(anyhow!("Can't tell who owns the experience: '{}'", owner)),
        };
        let url = format!("{}/assets/v1/assets", self.base_url);
        let request = json!({
            "assetType": "Image",
            "displayName": name.chars().take(50).collect::<String>(),
            "description": "Uploaded by rblxsync",
            "creationContext": { "creator": creator, "assetPrivacy": "openUse" },
        })
        .to_string();
        let operation = self
            .send_json(|| {
                let form = Form::new()
                    .text("request", request.clone())
                    .part("fileContent", image_part(&image));
                self.request(Method::POST, &url).multipart(form)
            })
            .await?;
        let asset = self.wait_for_asset(operation).await?;
        let state = asset["moderationResult"]["moderationState"].as_str();
        if state == Some("Rejected") {
            return Err(anyhow!("Roblox moderation rejected the image"));
        }
        as_text(&asset["assetId"])
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| anyhow!("Uploaded image has no id. Response: {}", asset))
    }

    /// Waits for an Assets API operation (up to a minute) and returns its response.
    async fn wait_for_asset(&self, mut operation: Value) -> Result<Value> {
        let path = as_text(&operation["path"]).unwrap_or_default();
        let url = format!("{}/assets/v1/{}", self.base_url, path);
        for _ in 0..30 {
            if operation["done"].as_bool() == Some(true) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            operation = self.send_json(|| self.request(Method::GET, &url)).await?;
        }
        if operation["done"].as_bool() != Some(true) {
            return Err(anyhow!("{} didn't finish within a minute", path));
        }
        if !operation["error"].is_null() {
            // The top-level error is often only "Unknown"; the reasons are in
            // the metadata.
            let reasons: Vec<&str> = operation["metadata"]["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| e["error"]["message"].as_str())
                .collect();
            return Err(match reasons.is_empty() {
                true => anyhow!("Roblox refused it: {}", operation["error"]),
                false => anyhow!("Roblox refused it: {}", reasons.join("; ")),
            });
        }
        Ok(operation["response"].take())
    }

    // --- Home page (thumbnail personalization, experimental) ---

    fn personalization_url(&self, universe_id: u64, rest: &str) -> String {
        format!(
            "{}/thumbnail-personalization-api/v1/universes/{}/{}",
            self.base_url, universe_id, rest
        )
    }

    /// Every home page thumbnail the experience has, active or not.
    pub async fn list_home_page_thumbnails(
        &self,
        universe_id: u64,
    ) -> Result<Vec<HomePageThumbnail>> {
        let url = self.personalization_url(universe_id, "thumbnails");
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .send_json(|| {
                    let req = self.request(Method::GET, &url);
                    match &cursor {
                        Some(c) => req.query(&[("nextCursor", c)]),
                        None => req,
                    }
                })
                .await
                .context("Failed to list home page thumbnails")?;
            all.extend(
                page["homepageThumbnails"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| {
                        Some(HomePageThumbnail {
                            id: as_text(&t["homepageThumbnailId"])?,
                            moderation_status: as_text(&t["moderationStatus"]).unwrap_or_default(),
                            status: as_text(&t["homepageThumbnailStatus"]).unwrap_or_default(),
                        })
                    }),
            );
            match as_text(&page["nextCursor"]) {
                Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
                _ => break,
            }
        }
        Ok(all)
    }

    /// Starts processing one home page thumbnail and returns the operation id
    /// to wait on with [`wait_for_home_page_upload`](Self::wait_for_home_page_upload).
    pub async fn upload_home_page_thumbnail(
        &self,
        universe_id: u64,
        image: (Vec<u8>, String),
    ) -> Result<String> {
        let url = self.personalization_url(universe_id, "thumbnails/uploads");
        let body = self
            .send_json(|| {
                let form = Form::new().part("files", image_part(&image));
                self.request(Method::POST, &url).multipart(form)
            })
            .await?;
        // `fileToOperationIdDict` maps each file name to its operation; a
        // null operation means Roblox didn't take the file.
        body["fileToOperationIdDict"]
            .as_object()
            .and_then(|ops| ops.values().find_map(as_text))
            .ok_or_else(|| anyhow!("Roblox did not accept the image. Response: {}", body))
    }

    /// Waits for a home page upload to finish processing (up to a minute) and
    /// returns the new thumbnail.
    pub async fn wait_for_home_page_upload(
        &self,
        universe_id: u64,
        operation_id: &str,
    ) -> Result<HomePageThumbnail> {
        let url = self.personalization_url(universe_id, "thumbnails/uploads/status");
        let mut last = Value::Null;
        for _ in 0..30 {
            let status = self
                .send_json(|| {
                    self.request(Method::GET, &url)
                        .query(&[("operationIds", operation_id)])
                })
                .await;
            // The upload already exists on Roblox, so one failed read doesn't
            // give up on it (giving up leaves it untracked).
            match status {
                Ok(status) => last = status,
                Err(e) => {
                    log::warn!(
                        "Reading the home page upload status failed, trying again: {:#}",
                        e
                    );
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    continue;
                }
            }
            // The dict only holds finished operations. `uploadStatus` is an
            // undocumented 1/2 enum, so it isn't read.
            let done = &last["uploadThumbnailStatusDict"][operation_id];
            if let Some(id) = as_text(&done["homepageThumbnailId"]) {
                return Ok(HomePageThumbnail {
                    id,
                    moderation_status: as_text(&done["moderationStatus"]).unwrap_or_default(),
                    status: String::new(),
                });
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        Err(anyhow!(
            "Home page upload {} didn't finish within a minute. Roblox may still finish it, so check the experience's home page thumbnails in the Creator Hub before running again. Last status: {}",
            operation_id,
            last
        ))
    }

    /// The personalization Roblox is serving on the home page, if any.
    pub async fn get_active_personalization(
        &self,
        universe_id: u64,
    ) -> Result<Option<PersonalizedConfig>> {
        let url = self.personalization_url(universe_id, "personalization");
        let body = self
            .send_json(|| {
                self.request(Method::GET, &url)
                    .query(&[("status", "Active")])
            })
            .await
            .context("Failed to read the home page personalization")?;
        let active = |v: &Value, key: &str| v[key].as_str() != Some("Inactive");
        Ok(body["personalizedConfigs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| active(c, "personalizedConfigStatus"))
            .find_map(|c| {
                Some(PersonalizedConfig {
                    id: as_text(&c["id"])?,
                    thumbnail_ids: c["thumbnails"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|t| active(t, "personalizedThumbnailStatus"))
                        .filter_map(|t| as_text(&t["homepageThumbnailId"]))
                        .collect(),
                })
            }))
    }

    /// Starts a new personalization serving `ids`. Roblox deactivates the
    /// current one; the new one starts its own statistics.
    pub async fn create_personalization(&self, universe_id: u64, ids: &[String]) -> Result<()> {
        let url = self.personalization_url(universe_id, "personalization/create");
        let body = json!({ "homepageThumbnailIds": ids });
        self.send_text(|| self.request(Method::POST, &url).json(&body))
            .await
            .context("Failed to create the home page personalization")?;
        Ok(())
    }

    /// Swaps the thumbnails of the active personalization `config_id`,
    /// keeping its id and statistics.
    pub async fn update_personalization(
        &self,
        universe_id: u64,
        config_id: &str,
        ids: &[String],
    ) -> Result<()> {
        let url = self.personalization_url(universe_id, "personalization/update");
        let body = json!({ "id": config_id, "homepageThumbnailIds": ids });
        self.send_text(|| self.request(Method::POST, &url).json(&body))
            .await
            .context("Failed to update the home page personalization")?;
        Ok(())
    }

    /// Deletes home page thumbnails and returns the ids Roblox answered
    /// `false` for.
    pub async fn delete_home_page_thumbnails(
        &self,
        universe_id: u64,
        ids: &[String],
    ) -> Result<Vec<String>> {
        let url = self.personalization_url(universe_id, "thumbnails");
        let query: Vec<(&str, &str)> = ids
            .iter()
            .map(|id| ("homepageThumbnailIds", id.as_str()))
            .collect();
        let body = self
            .send_json(|| self.request(Method::DELETE, &url).query(&query))
            .await
            .context("Failed to delete home page thumbnails")?;
        Ok(ids
            .iter()
            .filter(|id| body[id.as_str()] == Value::Bool(false))
            .cloned()
            .collect())
    }
}
