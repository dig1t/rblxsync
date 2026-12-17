use anyhow::{anyhow, Context, Result};
use reqwest::{Client, Method, RequestBuilder};
use serde::{de::DeserializeOwned, Deserialize};
use std::path::Path;

mod thumbnails;
pub use thumbnails::{GamePageThumbnail, HomePageThumbnail, PersonalizedConfig, PlaceImages};

const BASE_URL: &str = "https://apis.roblox.com";
const BADGES_BASE_URL: &str = "https://badges.roblox.com";
const DEVELOP_BASE_URL: &str = "https://develop.roblox.com";
/// Roblox's Baseplate template, which a new place starts as.
const BASEPLATE_PLACE_ID: u64 = 95206881;

/// The root place id in a universe resource: the last segment of its
/// `rootPlace` path (`universes/{u}/places/{placeId}`).
pub fn root_place_id(universe: &serde_json::Value) -> Result<u64> {
    universe["rootPlace"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| anyhow!("The universe has no root place: {}", universe["rootPlace"]))
}

/// Truncates a response body for logging to reduce sensitive data spill in CI logs.
fn truncate_body(text: &str) -> String {
    const MAX_LEN: usize = 1000;
    if text.len() > MAX_LEN {
        // Cut on a char boundary: slicing inside a multi-byte one panics.
        let end = (0..=MAX_LEN)
            .rev()
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        format!(
            "{}... [truncated, {} bytes total]",
            &text[..end],
            text.len()
        )
    } else {
        text.to_string()
    }
}

/// Sends a request, retrying on HTTP 429 honoring the Retry-After header
/// (falling back to exponential backoff, each delay capped at 30s, up to
/// 10 retries — total ~3 minutes of patience before bailing).
///
/// The previous 3-retry / 1-2-4s budget was too short for Roblox's
/// monetization endpoints, which can stay rate-limited for tens of seconds
/// per bucket during a sync that touches many resources.
async fn send_with_retry(build: impl Fn() -> RequestBuilder) -> Result<reqwest::Response> {
    const MAX_RETRIES: u32 = 10;
    const MAX_DELAY_SECS: u64 = 30;
    let mut attempt = 0;
    loop {
        let response = build().send().await?;
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            let backoff = std::cmp::min(1u64 << attempt, MAX_DELAY_SECS);
            let delay = retry_after.unwrap_or(backoff).min(MAX_DELAY_SECS);
            log::warn!(
                "Rate limited (429), retrying in {}s (attempt {}/{})",
                delay,
                attempt + 1,
                MAX_RETRIES
            );
            tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
            attempt += 1;
            continue;
        }
        return Ok(response);
    }
}

#[derive(Clone)]
pub struct RobloxClient {
    client: Client,
    api_key: String,
    base_url: String,
    badges_base_url: String,
    develop_base_url: String,
}

impl RobloxClient {
    pub fn new(api_key: String) -> Self {
        Self {
            client: Client::new(),
            api_key,
            base_url: BASE_URL.to_string(),
            badges_base_url: BADGES_BASE_URL.to_string(),
            develop_base_url: DEVELOP_BASE_URL.to_string(),
        }
    }

    /// Construct a client pointed at custom base URLs (used by tests to target a mock server).
    #[cfg(test)]
    pub fn with_base_url(api_key: String, base_url: String) -> Self {
        Self {
            client: Client::new(),
            api_key,
            base_url: base_url.clone(),
            badges_base_url: base_url.clone(),
            develop_base_url: base_url,
        }
    }

    fn request(&self, method: Method, url: &str) -> RequestBuilder {
        self.client
            .request(method, url)
            .header("x-api-key", &self.api_key)
    }

    async fn execute<T: DeserializeOwned>(&self, builder: RequestBuilder) -> Result<T> {
        let response = match builder.try_clone() {
            Some(_) => {
                send_with_retry(|| builder.try_clone().expect("request is cloneable")).await?
            }
            // Multipart/stream bodies can't be cloned; send once without 429
            // retry. Hot endpoints (game pass create / dev product update /
            // badge create) should use `execute_factory` instead.
            None => builder.send().await?,
        };
        Self::handle_response(response).await
    }

    /// Like `execute` but takes a factory closure that builds a fresh request
    /// on every retry attempt. Use this for multipart / stream bodies where
    /// `reqwest::RequestBuilder::try_clone()` returns `None` and the plain
    /// `execute` would fail on the first 429 instead of waiting through it.
    async fn execute_factory<T: DeserializeOwned, F>(&self, build: F) -> Result<T>
    where
        F: Fn() -> RequestBuilder,
    {
        let response = send_with_retry(build).await?;
        Self::handle_response(response).await
    }

    async fn handle_response<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();

        log::debug!(
            "Open Cloud API response status: {}, body: {}",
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

        // Handle empty response (common for PATCH/PUT endpoints)
        if text.is_empty() || text.trim().is_empty() {
            // Try to deserialize from empty JSON object or null
            if let Ok(val) = serde_json::from_str::<T>("{}") {
                return Ok(val);
            }
            if let Ok(val) = serde_json::from_str::<T>("null") {
                return Ok(val);
            }
            // If both fail, return an empty JSON value if T is serde_json::Value
            if std::any::type_name::<T>() == "serde_json::value::Value" {
                return serde_json::from_str("{}").context("Failed to create empty response");
            }
        }

        serde_json::from_str(&text).context(format!("Failed to parse response: {}", text))
    }

    // --- Universe (Open Cloud v2, read-only) ---

    /// Fetches a universe's metadata via the Open Cloud v2 endpoint
    /// `GET {base_url}/cloud/v2/universes/{universe_id}`.
    ///
    /// Returns the raw JSON object. Fields the import command reads:
    /// - `displayName` (string): the universe name
    /// - `description` (string)
    /// - `rootPlace` (string): resource path `universes/{u}/places/{placeId}`,
    ///   used by `list_places` to recover the root place ID.
    /// - `desktopEnabled` ... `vrEnabled`, `privateServerPriceRobux` (unset
    ///   when private servers are off): what `run` diffs universe settings against.
    pub async fn get_universe(&self, universe_id: u64) -> Result<serde_json::Value> {
        let url = format!("{}/cloud/v2/universes/{}", self.base_url, universe_id);
        log::debug!("Fetching universe at: {}", url);
        self.execute(self.request(Method::GET, &url))
            .await
            .context("Failed to fetch universe")
    }

    /// Change universe settings via Open Cloud (`cloud/v2`, scope
    /// `universe:write`). `fields` holds only the `Universe` fields to change;
    /// their names are the update mask. A `null` value clears the field, which
    /// for `privateServerPriceRobux` turns private servers off: it's sent as a
    /// mask entry with no value, since Roblox refuses a JSON `null`.
    pub async fn update_universe(
        &self,
        universe_id: u64,
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/cloud/v2/universes/{}", self.base_url, universe_id);
        let mask = fields.keys().cloned().collect::<Vec<_>>().join(",");
        let mut body = fields.clone();
        body.retain(|_, value| !value.is_null());
        self.execute(
            self.request(Method::PATCH, &url)
                .query(&[("updateMask", mask)])
                .json(&body),
        )
        .await
    }

    // --- Game Passes ---

    /// Lists game passes for a universe (thin list endpoint).
    ///
    /// Note: this list does NOT reliably include `description` / `isForSale`.
    /// For import, fetch each pass's full detail with [`get_game_pass`].
    pub async fn list_game_passes(
        &self,
        universe_id: u64,
        cursor: Option<String>,
    ) -> Result<ListResponse<serde_json::Value>> {
        let url = format!(
            "{}/game-passes/v1/universes/{}/game-passes",
            self.base_url, universe_id
        );
        let mut all_data = Vec::new();
        let mut cursor = cursor;
        loop {
            let mut req = self.request(Method::GET, &url).query(&[("limit", "100")]);
            if let Some(c) = &cursor {
                req = req.query(&[("cursor", c)]);
            }
            let page: ListResponse<serde_json::Value> = self.execute(req).await?;
            all_data.extend(page.data);
            match page.next_page_cursor {
                Some(c) if !c.is_empty() => cursor = Some(c),
                _ => break,
            }
        }
        Ok(ListResponse {
            data: all_data,
            next_page_cursor: None,
        })
    }

    /// Creates a game pass. `image_data` is sent as the `imageFile` part;
    /// the create endpoint has no field that takes an existing asset id.
    pub async fn create_game_pass(
        &self,
        universe_id: u64,
        data: &serde_json::Value,
        image_data: Option<(Vec<u8>, String)>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/game-passes/v1/universes/{}/game-passes",
            self.base_url, universe_id
        );
        log::debug!("Creating game pass at: {}", url);
        let result: serde_json::Value = self
            .execute_factory(|| {
                self.request(Method::POST, &url)
                    .multipart(multipart_with_image(data, image_data.as_ref()))
            })
            .await?;
        log::info!("Create game pass response: {}", result);
        Ok(result)
    }

    pub async fn update_game_pass(
        &self,
        universe_id: u64,
        game_pass_id: u64,
        data: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/game-passes/v1/universes/{}/game-passes/{}",
            self.base_url, universe_id, game_pass_id
        );
        log::debug!("Updating game pass at URL: {} with data: {}", url, data);
        self.execute_factory(|| {
            self.request(Method::PATCH, &url)
                .multipart(json_to_multipart(data))
        })
        .await
    }

    /// Update a game pass with an optional image file upload
    pub async fn update_game_pass_with_icon(
        &self,
        universe_id: u64,
        game_pass_id: u64,
        data: &serde_json::Value,
        image_data: Option<(Vec<u8>, String)>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/game-passes/v1/universes/{}/game-passes/{}",
            self.base_url, universe_id, game_pass_id
        );
        log::debug!(
            "Updating game pass with icon at URL: {} with data: {}",
            url,
            data
        );

        self.execute_factory(|| {
            self.request(Method::PATCH, &url)
                .multipart(multipart_with_image(data, image_data.as_ref()))
        })
        .await
    }

    /// Fetches a single game pass's full detail via
    /// `GET {base_url}/game-passes/v1/universes/{universe_id}/game-passes/{game_pass_id}/creator`.
    ///
    /// Unlike the thin [`list_game_passes`] response, this is documented to
    /// include the fields the import command needs:
    /// - `gamePassId` (integer)
    /// - `name` (string)
    /// - `description` (string)
    /// - `isForSale` (boolean)
    /// - `iconAssetId` (integer)
    /// - `priceInformation` (object, nullable): `{ defaultPriceInRobux, enabledFeatures }`
    pub async fn get_game_pass(
        &self,
        universe_id: u64,
        game_pass_id: u64,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/game-passes/v1/universes/{}/game-passes/{}/creator",
            self.base_url, universe_id, game_pass_id
        );
        log::debug!("Fetching game pass detail at: {}", url);
        self.execute(self.request(Method::GET, &url))
            .await
            .context("Failed to fetch game pass detail")
    }

    // --- Developer Products ---

    pub async fn list_developer_products(
        &self,
        universe_id: u64,
        page_token: Option<String>,
    ) -> Result<ListResponse<serde_json::Value>> {
        let url = format!(
            "{}/developer-products/v2/universes/{}/developer-products/creator",
            self.base_url, universe_id
        );
        let mut all_data = Vec::new();
        let mut page_token = page_token;
        loop {
            let mut req = self.request(Method::GET, &url).query(&[("pageSize", "50")]);
            if let Some(token) = &page_token {
                req = req.query(&[("pageToken", token)]);
            }
            let page: ListResponse<serde_json::Value> = self.execute(req).await?;
            all_data.extend(page.data);
            match page.next_page_cursor {
                Some(t) if !t.is_empty() => page_token = Some(t),
                _ => break,
            }
        }
        Ok(ListResponse {
            data: all_data,
            next_page_cursor: None,
        })
    }

    /// Creates a developer product. `image_data` is sent as the `imageFile`
    /// part; the create endpoint has no field that takes an existing asset id.
    pub async fn create_developer_product(
        &self,
        universe_id: u64,
        data: &serde_json::Value,
        image_data: Option<(Vec<u8>, String)>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/developer-products/v2/universes/{}/developer-products",
            self.base_url, universe_id
        );
        log::debug!("Creating developer product at: {}", url);
        let result: serde_json::Value = self
            .execute_factory(|| {
                self.request(Method::POST, &url)
                    .multipart(multipart_with_image(data, image_data.as_ref()))
            })
            .await?;
        log::info!("Create developer product response: {}", result);
        Ok(result)
    }

    pub async fn update_developer_product(
        &self,
        universe_id: u64,
        product_id: u64,
        data: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/developer-products/v2/universes/{}/developer-products/{}",
            self.base_url, universe_id, product_id
        );
        log::debug!(
            "Updating developer product at URL: {} with data: {}",
            url,
            data
        );
        self.execute_factory(|| {
            self.request(Method::PATCH, &url)
                .multipart(json_to_multipart(data))
        })
        .await
    }

    /// Update a developer product with an optional image file upload
    pub async fn update_developer_product_with_icon(
        &self,
        universe_id: u64,
        product_id: u64,
        data: &serde_json::Value,
        image_data: Option<(Vec<u8>, String)>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/developer-products/v2/universes/{}/developer-products/{}",
            self.base_url, universe_id, product_id
        );
        log::debug!(
            "Updating developer product with icon at URL: {} with data: {}",
            url,
            data
        );

        self.execute_factory(|| {
            self.request(Method::PATCH, &url)
                .multipart(multipart_with_image(data, image_data.as_ref()))
        })
        .await
    }

    // --- Badges ---
    // Note: Badges API is on badges.roblox.com for v1? The user query says:
    // https://badges.roblox.com/v1/universes/{universeId}/badges
    // Actually, Open Cloud might be apis.roblox.com now?
    // User query explicitly says: https://badges.roblox.com/v1/universes/{universeId}/badges
    // Wait, the new Open Cloud APIs for badges are usually apis.roblox.com/badges/v1...
    // Checking references... User provided: "New Monetization APIs (Dec 2025)..."
    // But for Badges, they listed: https://badges.roblox.com/v1/universes/{universeId}/badges
    // I will use the URL provided by the user.

    pub async fn list_badges(
        &self,
        universe_id: u64,
        cursor: Option<String>,
    ) -> Result<ListResponse<serde_json::Value>> {
        // List badges uses badges.roblox.com, not apis.roblox.com
        let url = format!(
            "{}/v1/universes/{}/badges",
            self.badges_base_url, universe_id
        );
        let mut all_data = Vec::new();
        let mut cursor = cursor;
        loop {
            let mut req = self.request(Method::GET, &url).query(&[("limit", "100")]);
            if let Some(c) = &cursor {
                req = req.query(&[("cursor", c)]);
            }
            let page: ListResponse<serde_json::Value> = self.execute(req).await?;
            all_data.extend(page.data);
            match page.next_page_cursor {
                Some(c) if !c.is_empty() => cursor = Some(c),
                _ => break,
            }
        }
        Ok(ListResponse {
            data: all_data,
            next_page_cursor: None,
        })
    }

    /// Free badges the universe can still create today (UTC), from
    /// `GET badges.roblox.com/v1/universes/{universe_id}/free-badges-quota`.
    /// The body is a bare integer and the endpoint needs no auth. Past the
    /// quota, each new badge costs Robux.
    pub async fn get_free_badges_quota(&self, universe_id: u64) -> Result<u64> {
        let url = format!(
            "{}/v1/universes/{}/free-badges-quota",
            self.badges_base_url, universe_id
        );
        log::debug!("Reading free badge quota at: {}", url);
        self.execute(self.request(Method::GET, &url))
            .await
            .context("Failed to read the free badge quota")
    }

    /// Creates a badge. `expected_cost` is the Robux the caller expects the
    /// badge to cost: 0 inside the free daily quota. Roblox refuses the create
    /// (403, code 18) without charging when the real cost differs, and answers
    /// 500 when the field is missing.
    pub async fn create_badge(
        &self,
        universe_id: u64,
        name: &str,
        description: &str,
        image_data: Option<(Vec<u8>, String)>,
        payment_source_type: Option<&str>,
        expected_cost: u64,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/legacy-badges/v1/universes/{}/badges",
            self.base_url, universe_id
        );
        log::debug!("Creating badge at: {}", url);

        self.execute_factory(|| {
            let mut form = reqwest::multipart::Form::new()
                .text("name", name.to_string())
                .text("description", description.to_string())
                .text("expectedCost", expected_cost.to_string());

            // Payment source type (1 = User, 2 = Group)
            if let Some(source_type) = payment_source_type {
                let type_id = match source_type.to_lowercase().as_str() {
                    "user" => "1",
                    "group" => "2",
                    _ => "1",
                };
                form = form.text("paymentSourceType", type_id.to_string());
            }

            if let Some((data, filename)) = &image_data {
                let file_part = reqwest::multipart::Part::bytes(data.clone())
                    .file_name(filename.clone())
                    .mime_str("image/png")
                    .expect("image/png is a valid MIME type");
                form = form.part("files", file_part);
            }

            self.request(Method::POST, &url).multipart(form)
        })
        .await
    }

    pub async fn update_badge(
        &self,
        badge_id: u64,
        data: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        // Update badge config
        let url = format!("{}/legacy-badges/v1/badges/{}", self.base_url, badge_id);
        log::debug!("Updating badge at URL: {} with data: {}", url, data);
        self.execute(self.request(Method::PATCH, &url).json(data))
            .await
    }

    pub async fn update_badge_icon(
        &self,
        badge_id: u64,
        image_data: Vec<u8>,
        filename: &str,
    ) -> Result<serde_json::Value> {
        // Update badge icon uses legacy-publish endpoint
        let url = format!(
            "{}/legacy-publish/v1/badges/{}/icon",
            self.base_url, badge_id
        );
        log::debug!("Updating badge icon at URL: {}", url);

        self.execute_factory(|| {
            let file_part = reqwest::multipart::Part::bytes(image_data.clone())
                .file_name(filename.to_string())
                .mime_str("image/png")
                .expect("image/png is a valid MIME type");
            let form = reqwest::multipart::Form::new().part("request.files", file_part);
            self.request(Method::POST, &url).multipart(form)
        })
        .await
    }

    // --- Places ---

    /// The universe's root place id.
    pub async fn get_root_place_id(&self, universe_id: u64) -> Result<u64> {
        root_place_id(&self.get_universe(universe_id).await?)
    }

    /// Every place of a universe as `(id, name)`. Public endpoint: no API key
    /// is sent, and it answers for private experiences too.
    pub async fn list_places(&self, universe_id: u64) -> Result<Vec<(u64, String)>> {
        let url = format!(
            "{}/v1/universes/{}/places",
            self.develop_base_url, universe_id
        );
        let mut places = Vec::new();
        let mut cursor = String::new();
        loop {
            let request = self
                .client
                .get(&url)
                .query(&[("limit", "100"), ("cursor", cursor.as_str())]);
            let page: ListResponse<serde_json::Value> = self
                .execute(request)
                .await
                .context("Failed to list the experience's places")?;
            places.extend(page.data.iter().filter_map(|p| {
                let name = p["name"].as_str().unwrap_or_default().to_string();
                Some((p["id"].as_u64()?, name))
            }));
            match page.next_page_cursor {
                Some(next) if !next.is_empty() => cursor = next,
                _ => return Ok(places),
            }
        }
    }

    /// Adds a place to the universe, a copy of Roblox's Baseplate, and returns
    /// its id. Roblox has no endpoint that deletes a place.
    pub async fn create_place(&self, universe_id: u64) -> Result<u64> {
        let url = format!(
            "{}/universes/v1/user/universes/{}/places",
            self.base_url, universe_id
        );
        let body = serde_json::json!({ "templatePlaceId": BASEPLATE_PLACE_ID });
        let response: serde_json::Value = self
            .execute(self.request(Method::POST, &url).json(&body))
            .await?;
        response["placeId"]
            .as_u64()
            .ok_or_else(|| anyhow!("Created place has no id. Response: {}", response))
    }

    /// Fetch a single place via Open Cloud (`cloud/v2`). Universe-scoped, so a
    /// place id that does not belong to `universe_id` returns a 404 — this is
    /// how `import` validates user-supplied `--place-id` values. Returns the
    /// `Place` resource (`displayName`, `description`, `root`, ...).
    pub async fn get_place(&self, universe_id: u64, place_id: u64) -> Result<serde_json::Value> {
        let url = format!(
            "{}/cloud/v2/universes/{}/places/{}",
            self.base_url, universe_id, place_id
        );
        self.execute(self.request(Method::GET, &url)).await
    }

    /// Change a place's settings via Open Cloud (`cloud/v2`, scope
    /// `universe.place:write`). `fields` holds only the `Place` fields to
    /// change (`displayName`, `description`, `serverSize`); their names are
    /// the update mask, so nothing else is touched. Roblox answers 409 while
    /// the place is open in a Team Create session.
    pub async fn update_place(
        &self,
        universe_id: u64,
        place_id: u64,
        fields: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/cloud/v2/universes/{}/places/{}",
            self.base_url, universe_id, place_id
        );
        let mask = fields.keys().cloned().collect::<Vec<_>>().join(",");
        self.execute(
            self.request(Method::PATCH, &url)
                .query(&[("updateMask", mask)])
                .json(fields),
        )
        .await
    }

    /// Fetch a single badge by id (`badges.roblox.com/v1/badges/{id}`). Unlike
    /// the universe badge LIST, this returns DISABLED badges too — the list
    /// endpoint silently omits them. `import --badge-id` uses this to adopt a
    /// disabled badge by id. Response includes `name`, `description`, `enabled`,
    /// and `awardingUniverse.id` (used to verify it belongs to the universe).
    pub async fn get_badge(&self, badge_id: u64) -> Result<serde_json::Value> {
        let url = format!("{}/v1/badges/{}", self.badges_base_url, badge_id);
        self.execute(self.request(Method::GET, &url)).await
    }

    pub async fn publish_place(
        &self,
        universe_id: u64,
        place_id: u64,
        file_path: &Path,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/universes/v1/{}/places/{}/versions",
            self.base_url, universe_id, place_id
        );

        let file_content = tokio::fs::read(file_path).await?;
        // A binary place (.rbxl) is octet-stream; an XML one (.rbxlx) is XML.
        let content_type = match file_path.extension().and_then(|e| e.to_str()) {
            Some("rbxlx") => "application/xml",
            _ => "application/octet-stream",
        };

        let response = send_with_retry(|| {
            self.client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .query(&[("versionType", "Published")])
                .header("Content-Type", content_type)
                .body(file_content.clone())
        })
        .await?;

        let status = response.status();
        let text = response.text().await.unwrap_or_default();

        log::debug!(
            "Publish place response status: {}, body: {}",
            status,
            truncate_body(&text)
        );

        if !status.is_success() {
            return Err(anyhow!(
                "Open Cloud publish place request failed: {} - {}",
                status,
                text
            ));
        }

        serde_json::from_str(&text)
            .context(format!("Failed to parse publish place response: {}", text))
    }
}

/// Multipart form for the game pass and developer product endpoints: each
/// field of `data` as text, plus the icon as the `imageFile` part, the name
/// both the create and update endpoints read.
///
/// Built per attempt from cloned bytes: reqwest multipart bodies can be sent
/// once, and the 429 retry layer builds a fresh request every time.
fn multipart_with_image(
    data: &serde_json::Value,
    image_data: Option<&(Vec<u8>, String)>,
) -> reqwest::multipart::Form {
    let form = json_to_multipart(data);
    match image_data {
        Some((file_bytes, filename)) => {
            let file_part = reqwest::multipart::Part::bytes(file_bytes.clone())
                .file_name(filename.clone())
                .mime_str("image/png")
                .expect("image/png is a valid MIME type");
            form.part("imageFile", file_part)
        }
        None => form,
    }
}

/// Text value of the multipart field `name` in a request body a test captured.
#[cfg(test)]
pub(crate) fn multipart_field(body: &[u8], name: &str) -> Option<String> {
    let body = String::from_utf8_lossy(body);
    let header = body.find(&format!("form-data; name=\"{}\"", name))?;
    let rest = &body[header..];
    let start = rest.find("\r\n\r\n")? + 4;
    let len = rest[start..].find("\r\n")?;
    Some(rest[start..start + len].to_string())
}

/// Converts a JSON object to multipart form data
fn json_to_multipart(json: &serde_json::Value) -> reqwest::multipart::Form {
    let mut form = reqwest::multipart::Form::new();
    if let Some(obj) = json.as_object() {
        for (key, value) in obj {
            let str_value = match value {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Null => String::new(),
                _ => value.to_string(),
            };
            form = form.text(key.clone(), str_value);
        }
    }
    form
}

#[derive(Debug, Deserialize)]
pub struct ListResponse<T> {
    #[serde(alias = "gamePasses")]
    #[serde(alias = "developerProducts")]
    #[serde(alias = "badges")]
    pub data: Vec<T>,
    #[serde(alias = "nextPageCursor")]
    #[serde(alias = "nextPageToken")]
    pub next_page_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> RobloxClient {
        RobloxClient::with_base_url("test-key".to_string(), server.uri())
    }

    #[test]
    fn truncate_body_cuts_on_a_char_boundary() {
        // 3-byte characters: byte 1000 falls inside one.
        let body = "\u{20ac}".repeat(400);
        assert!(truncate_body(&body).starts_with(&"\u{20ac}".repeat(333)));
    }

    #[tokio::test]
    async fn update_game_pass_success() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": 2, "name": "Pass"})),
            )
            .mount(&server)
            .await;

        let result = client(&server)
            .update_game_pass(1, 2, &json!({"name": "Pass"}))
            .await
            .unwrap();
        assert_eq!(result["id"], 2);
    }

    #[tokio::test]
    async fn execute_non_2xx_returns_err_with_status() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/2"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let err = client(&server)
            .update_game_pass(1, 2, &json!({"name": "Pass"}))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("Open Cloud"), "msg: {}", msg);
        assert!(msg.contains("404"), "msg: {}", msg);
    }

    #[tokio::test]
    async fn execute_429_retries_then_succeeds() {
        // update_badge uses a JSON (cloneable) body, so send_with_retry applies.
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/legacy-badges/v1/badges/5"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/legacy-badges/v1/badges/5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 5})))
            .mount(&server)
            .await;

        let result = client(&server)
            .update_badge(5, &json!({"name": "Badge"}))
            .await
            .unwrap();
        assert_eq!(result["id"], 5);
    }

    #[tokio::test]
    async fn execute_429_exhausts_retries_fails() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/legacy-badges/v1/badges/5"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .mount(&server)
            .await;

        let err = client(&server)
            .update_badge(5, &json!({"name": "Badge"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("429"), "msg: {}", err);
    }

    #[tokio::test]
    async fn empty_body_patch_deserializes_to_default() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/2"))
            .respond_with(ResponseTemplate::new(200).set_body_string(""))
            .mount(&server)
            .await;

        let result = client(&server)
            .update_game_pass(1, 2, &json!({"name": "Pass"}))
            .await
            .unwrap();
        assert!(result.is_object());
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn list_game_passes_paginates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .and(query_param("cursor", "page2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"data": [{"id": 3}], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;
        // Page 1 has no cursor query param; return cursor pointing to page 2.
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"data": [{"id": 1}, {"id": 2}], "nextPageCursor": "page2"}),
                ),
            )
            .mount(&server)
            .await;

        let result = client(&server).list_game_passes(1, None).await.unwrap();
        assert_eq!(result.data.len(), 3);
        assert!(result.next_page_cursor.is_none());
    }

    #[tokio::test]
    async fn list_developer_products_paginates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products/creator",
            ))
            .and(query_param("pageToken", "tok2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"developerProducts": [{"id": 3}], "nextPageToken": null}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/developer-products/v2/universes/1/developer-products/creator",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"developerProducts": [{"id": 1}, {"id": 2}], "nextPageToken": "tok2"}),
            ))
            .mount(&server)
            .await;

        let result = client(&server)
            .list_developer_products(1, None)
            .await
            .unwrap();
        assert_eq!(result.data.len(), 3);
    }

    #[tokio::test]
    async fn list_badges_paginates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .and(query_param("cursor", "b2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"badges": [{"id": 3}], "nextPageCursor": null})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/badges"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"badges": [{"id": 1}, {"id": 2}], "nextPageCursor": "b2"}),
                ),
            )
            .mount(&server)
            .await;

        let result = client(&server).list_badges(1, None).await.unwrap();
        assert_eq!(result.data.len(), 3);
    }

    #[tokio::test]
    async fn publish_place_non_2xx_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/universes/v1/1/places/2/versions"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad place"))
            .mount(&server)
            .await;

        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"placedata").unwrap();

        let err = client(&server)
            .publish_place(1, 2, file.path())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("publish place"), "msg: {}", msg);
        assert!(msg.contains("400"), "msg: {}", msg);
    }

    #[tokio::test]
    async fn get_universe_returns_name_and_description() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "path": "universes/1",
                "displayName": "My Game",
                "description": "A great game",
                "rootPlace": "universes/1/places/42"
            })))
            .mount(&server)
            .await;

        let result = client(&server).get_universe(1).await.unwrap();
        assert_eq!(result["displayName"], "My Game");
        assert_eq!(result["description"], "A great game");
        assert_eq!(result["rootPlace"], "universes/1/places/42");
    }

    #[tokio::test]
    async fn get_universe_non_2xx_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud/v2/universes/1"))
            .respond_with(ResponseTemplate::new(404).set_body_string("no universe"))
            .mount(&server)
            .await;

        let err = client(&server).get_universe(1).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("fetch universe"), "msg: {}", msg);
    }

    #[tokio::test]
    async fn get_game_pass_returns_detail_fields() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes/2/creator"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "gamePassId": 2,
                "name": "VIP",
                "description": "VIP perks",
                "isForSale": true,
                "iconAssetId": 999,
                "priceInformation": {"defaultPriceInRobux": 100, "enabledFeatures": []}
            })))
            .mount(&server)
            .await;

        let result = client(&server).get_game_pass(1, 2).await.unwrap();
        assert_eq!(result["gamePassId"], 2);
        assert_eq!(result["description"], "VIP perks");
        assert_eq!(result["isForSale"], true);
        assert_eq!(result["priceInformation"]["defaultPriceInRobux"], 100);
    }

    #[tokio::test]
    async fn get_game_pass_non_2xx_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/game-passes/v1/universes/1/game-passes/2/creator"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&server)
            .await;

        let err = client(&server).get_game_pass(1, 2).await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("game pass detail"), "msg: {}", msg);
    }

    // The list is public, so the API key stays out of it.
    #[tokio::test]
    async fn list_places_pages_without_the_api_key() {
        let server = MockServer::start().await;
        for (cursor, id, next) in [("", 42, json!("more")), ("more", 43, json!(null))] {
            Mock::given(method("GET"))
                .and(path("/v1/universes/1/places"))
                .and(query_param("cursor", cursor))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{"id": id, "universeId": 1, "name": format!("Place {}", id)}],
                    "nextPageCursor": next,
                })))
                .mount(&server)
                .await;
        }

        let places = client(&server).list_places(1).await.unwrap();
        assert_eq!(
            places,
            vec![(42, "Place 42".to_string()), (43, "Place 43".to_string())]
        );
        let requests = server.received_requests().await.unwrap();
        assert!(requests
            .iter()
            .all(|r| !r.headers.contains_key("x-api-key")));
    }

    #[tokio::test]
    async fn get_free_badges_quota_reads_bare_integer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/universes/1/free-badges-quota"))
            .respond_with(ResponseTemplate::new(200).set_body_string("3"))
            .mount(&server)
            .await;

        let left = client(&server).get_free_badges_quota(1).await.unwrap();
        assert_eq!(left, 3);
    }

    #[tokio::test]
    async fn update_game_pass_with_icon_sends_image_file() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/game-passes/v1/universes/1/game-passes/2"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        client(&server)
            .update_game_pass_with_icon(
                1,
                2,
                &json!({"isForSale": true}),
                Some((b"vip-png".to_vec(), "vip.png".to_string())),
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let body = &requests[0].body;
        assert_eq!(multipart_field(body, "isForSale").as_deref(), Some("true"));
        assert_eq!(
            multipart_field(body, "imageFile").as_deref(),
            Some("vip-png")
        );
    }

    #[test]
    fn root_place_id_reads_the_path() {
        let universe = json!({"rootPlace": "universes/1/places/42"});
        assert_eq!(root_place_id(&universe).unwrap(), 42);
        assert!(root_place_id(&json!({})).is_err());
    }
}
