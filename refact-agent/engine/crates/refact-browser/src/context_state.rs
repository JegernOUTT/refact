use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use headless_chrome::protocol::cdp::types::Method;
use headless_chrome::protocol::cdp::{Browser, Emulation, Network, Storage, Target};
use headless_chrome::{Browser as Chrome, Tab};
use refact_integrations::browser_models::{
    BrowserContextSummary, BrowserCookie, BrowserCookieSameSite, BrowserIndexedDbDatabase,
    BrowserIndexedDbRecord, BrowserIndexedDbStore, BrowserPermissionState, BrowserStorageItem,
    BrowserStorageKind, BrowserStorageOrigin, BrowserStorageState,
};

pub const MAX_INDEXED_DB_RECORDS_PER_STORE: usize = 200;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ViewportState {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
    pub is_mobile: bool,
    pub has_touch: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaState {
    pub color_scheme: Option<String>,
    pub reduced_motion: Option<String>,
    pub forced_colors: Option<String>,
    pub contrast: Option<String>,
    pub media: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NetworkConditions {
    pub latency_ms: f64,
    pub download_kbps: f64,
    pub upload_kbps: f64,
}

impl NetworkConditions {
    pub const PRESET_NAMES: &'static [&'static str] = &["slow-3g", "fast-3g", "slow-4g"];

    pub const UNLIMITED: Self = Self {
        latency_ms: 0.0,
        download_kbps: -1.0,
        upload_kbps: -1.0,
    };

    pub fn resolve(
        preset: Option<&str>,
        latency_ms: Option<f64>,
        download_kbps: Option<f64>,
        upload_kbps: Option<f64>,
    ) -> Result<Option<Self>, String> {
        if preset.is_none()
            && latency_ms.is_none()
            && download_kbps.is_none()
            && upload_kbps.is_none()
        {
            return Ok(None);
        }
        let base = preset
            .map(Self::preset)
            .transpose()?
            .unwrap_or(Self::UNLIMITED);
        let resolved = Self {
            latency_ms: latency_ms.unwrap_or(base.latency_ms),
            download_kbps: download_kbps.unwrap_or(base.download_kbps),
            upload_kbps: upload_kbps.unwrap_or(base.upload_kbps),
        };
        if resolved.latency_ms < 0.0 {
            return Err(format!(
                "latency_ms must not be negative, got {}",
                resolved.latency_ms
            ));
        }
        for (label, value) in [
            ("download_kbps", download_kbps),
            ("upload_kbps", upload_kbps),
        ] {
            if value.is_some_and(|value| value <= 0.0) {
                return Err(format!(
                    "{label} must be positive; omit it for unlimited bandwidth or use offline"
                ));
            }
        }
        Ok(Some(resolved))
    }

    pub fn preset(name: &str) -> Result<Self, String> {
        match name {
            "slow-3g" => Ok(Self {
                latency_ms: 2000.0,
                download_kbps: 400.0,
                upload_kbps: 400.0,
            }),
            "fast-3g" | "slow-4g" => Ok(Self {
                latency_ms: 562.5,
                download_kbps: 1440.0,
                upload_kbps: 675.0,
            }),
            other => Err(format!(
                "Unknown network preset '{other}'. Use one of {}",
                Self::PRESET_NAMES.join(", ")
            )),
        }
    }

    pub fn download_bytes_per_second(&self) -> f64 {
        kbps_to_bytes_per_second(self.download_kbps)
    }

    pub fn upload_bytes_per_second(&self) -> f64 {
        kbps_to_bytes_per_second(self.upload_kbps)
    }

    pub fn summary(&self) -> String {
        format!(
            "{}ms latency, {} down, {} up",
            self.latency_ms,
            bandwidth_label(self.download_kbps),
            bandwidth_label(self.upload_kbps)
        )
    }
}

fn bandwidth_label(kbps: f64) -> String {
    if kbps < 0.0 {
        "unlimited".to_string()
    } else {
        format!("{kbps}kbps")
    }
}

fn kbps_to_bytes_per_second(kbps: f64) -> f64 {
    if kbps < 0.0 {
        -1.0
    } else {
        kbps * 1000.0 / 8.0
    }
}

#[derive(Clone, Debug, Default)]
pub struct ContextState {
    pub viewport: Option<ViewportState>,
    pub media: MediaState,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub user_agent: Option<(String, Option<String>)>,
    pub geolocation: Option<(f64, f64, f64)>,
    pub offline: bool,
    pub network_conditions: Option<NetworkConditions>,
    pub extra_http_headers: BTreeMap<String, String>,
    pub permissions: Vec<String>,
    pub http_credentials: Option<(String, String)>,
    pub block_service_workers: bool,
}

impl ContextState {
    /// Commit only after every intended live target accepted the candidate. A failed
    /// apply cannot be rolled back honestly: retain known-good state and mark dirty.
    pub fn apply_candidate(
        &mut self,
        candidate: Self,
        dirty: &mut bool,
        apply: impl FnOnce(&Self) -> Result<(), String>,
    ) -> Result<(), String> {
        match apply(&candidate) {
            Ok(()) => {
                *self = candidate;
                Ok(())
            }
            Err(error) => {
                *dirty = true;
                Err(error)
            }
        }
    }

    pub fn apply_to_tab(&self, tab: &Tab) -> Result<(), String> {
        self.apply_to_tab_with_user_agent(tab, true)
    }

    pub fn apply_to_tab_with_user_agent(
        &self,
        tab: &Tab,
        update_user_agent: bool,
    ) -> Result<(), String> {
        if let Some(viewport) = &self.viewport {
            apply_viewport(tab, viewport)?;
        }
        if self.media.media.is_some()
            || self.media.color_scheme.is_some()
            || self.media.reduced_motion.is_some()
            || self.media.forced_colors.is_some()
            || self.media.contrast.is_some()
        {
            apply_media(tab, &self.media)?;
        }
        if let Some(locale) = &self.locale {
            tab.call_method(Emulation::SetLocaleOverride {
                locale: Some(locale.clone()),
            })
            .map_err(|error| format!("Failed to set locale: {error}"))?;
        }
        if let Some(timezone) = &self.timezone {
            tab.call_method(Emulation::SetTimezoneOverride {
                timezone_id: timezone.clone(),
            })
            .map_err(|error| format!("Failed to set timezone: {error}"))?;
        }
        let accept_language = self
            .user_agent
            .as_ref()
            .and_then(|(_, accept_language)| accept_language.clone())
            .or_else(|| self.locale.clone());
        if update_user_agent && (self.user_agent.is_some() || accept_language.is_some()) {
            let user_agent = self
                .user_agent
                .as_ref()
                .map(|(ua, _)| ua.clone())
                .unwrap_or_default();
            apply_user_agent(tab, user_agent, accept_language)?;
        }
        if let Some((latitude, longitude, accuracy)) = self.geolocation {
            tab.call_method(Emulation::SetGeolocationOverride {
                latitude: Some(latitude),
                longitude: Some(longitude),
                accuracy: Some(accuracy),
                altitude: None,
                altitude_accuracy: None,
                heading: None,
                speed: None,
            })
            .map_err(|error| format!("Failed to set geolocation: {error}"))?;
        }
        apply_block_service_workers(tab, self.block_service_workers)?;
        apply_network_conditions(tab, self.offline, self.network_conditions.as_ref())?;
        apply_extra_http_headers(tab, &self.extra_http_headers)?;
        if let Some((username, password)) = &self.http_credentials {
            tab.authenticate(Some(username.clone()), Some(password.clone()))
                .map_err(|error| format!("Failed to set HTTP credentials: {error}"))?;
        }
        Ok(())
    }

    pub fn clear_overrides(
        &mut self,
        tabs: &[std::sync::Arc<Tab>],
        launch: &LaunchEmulation,
    ) -> Result<(), String> {
        let mut candidate = self.clone();
        candidate.viewport = None;
        candidate.media = MediaState::default();
        candidate.locale = None;
        candidate.timezone = None;
        candidate.user_agent = None;
        candidate.geolocation = None;
        candidate.offline = false;
        candidate.network_conditions = None;
        candidate.permissions.clear();
        candidate.block_service_workers = false;
        for tab in tabs {
            restore_viewport(tab, launch.viewport.as_ref())?;
            apply_media(tab, &candidate.media)?;
            clear_locale(tab)?;
            clear_timezone(tab)?;
            apply_user_agent(tab, launch.user_agent.clone().unwrap_or_default(), None)?;
            tab.call_method(Emulation::ClearGeolocationOverride(None))
                .map_err(|error| format!("Failed to clear geolocation: {error}"))?;
            apply_block_service_workers(tab, candidate.block_service_workers)?;
            apply_network_conditions(
                tab,
                candidate.offline,
                candidate.network_conditions.as_ref(),
            )?;
            apply_cpu_throttling(tab, None)?;
            clear_permissions(tab)?;
        }
        *self = candidate;
        Ok(())
    }

    pub fn summary(
        &self,
        cookie_count: usize,
        local_storage_count: usize,
        session_storage_count: usize,
    ) -> BrowserContextSummary {
        BrowserContextSummary {
            viewport: self.viewport.as_ref().map(|viewport| {
                format!(
                    "{}x{} @{}x{}{}",
                    viewport.width,
                    viewport.height,
                    viewport.device_scale_factor,
                    if viewport.is_mobile { " mobile" } else { "" },
                    if viewport.has_touch { " touch" } else { "" }
                )
            }),
            locale: self.locale.clone(),
            timezone: self.timezone.clone(),
            color_scheme: self.media.color_scheme.clone(),
            permissions: self.permissions.clone(),
            cookie_count,
            local_storage_count,
            session_storage_count,
            offline: self.offline,
            http_credentials: self.http_credentials.is_some(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LaunchEmulation {
    pub viewport: Option<ViewportState>,
    pub user_agent: Option<String>,
}

impl LaunchEmulation {
    pub fn has_overrides(&self) -> bool {
        self.viewport.is_some() || self.user_agent.is_some()
    }
}

pub fn apply_user_agent(
    tab: &Tab,
    user_agent: String,
    accept_language: Option<String>,
) -> Result<(), String> {
    tab.call_method(Emulation::SetUserAgentOverride {
        user_agent,
        accept_language,
        platform: None,
        user_agent_metadata: None,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set user agent: {error}"))
}

pub fn clear_locale(tab: &Tab) -> Result<(), String> {
    tab.call_method(Emulation::SetLocaleOverride {
        locale: None,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to clear locale: {error}"))
}

pub fn clear_timezone(tab: &Tab) -> Result<(), String> {
    tab.call_method(Emulation::SetTimezoneOverride {
        timezone_id: String::new(),
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to clear timezone: {error}"))
}

pub fn current_user_agent(tab: &Tab) -> Result<String, String> {
    tab.evaluate("navigator.userAgent", false)
        .map_err(|error| format!("Failed to read the current user agent: {error}"))?
        .value
        .and_then(|value| value.as_str().map(str::to_string))
        .filter(|user_agent| !user_agent.is_empty())
        .ok_or_else(|| "Failed to read the current user agent".to_string())
}

pub fn restore_viewport(tab: &Tab, launch: Option<&ViewportState>) -> Result<(), String> {
    if let Some(viewport) = launch {
        return apply_viewport(tab, viewport);
    }
    tab.call_method(Emulation::ClearDeviceMetricsOverride(None))
        .map_err(|error| format!("Failed to clear viewport: {error}"))?;
    tab.call_method(Emulation::SetTouchEmulationEnabled {
        enabled: false,
        max_touch_points: None,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to clear touch emulation: {error}"))
}

pub fn apply_viewport(tab: &Tab, viewport: &ViewportState) -> Result<(), String> {
    tab.call_method(Emulation::SetDeviceMetricsOverride {
        width: viewport.width,
        height: viewport.height,
        device_scale_factor: viewport.device_scale_factor,
        mobile: viewport.is_mobile,
        scale: None,
        screen_width: None,
        screen_height: None,
        position_x: None,
        position_y: None,
        dont_set_visible_size: None,
        screen_orientation: None,
        viewport: None,
        display_feature: None,
        device_posture: None,
    })
    .map_err(|error| format!("Failed to set viewport: {error}"))?;
    tab.call_method(Emulation::SetTouchEmulationEnabled {
        enabled: viewport.has_touch,
        max_touch_points: viewport.has_touch.then_some(1),
    })
    .map_err(|error| format!("Failed to set touch emulation: {error}"))?;
    Ok(())
}

pub fn apply_media(tab: &Tab, media: &MediaState) -> Result<(), String> {
    let features = [
        ("prefers-color-scheme", media.color_scheme.as_ref()),
        ("prefers-reduced-motion", media.reduced_motion.as_ref()),
        ("forced-colors", media.forced_colors.as_ref()),
        ("prefers-contrast", media.contrast.as_ref()),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        value.map(|value| Emulation::MediaFeature {
            name: name.to_string(),
            value: value.clone(),
        })
    })
    .collect::<Vec<_>>();
    tab.call_method(Emulation::SetEmulatedMedia {
        media: Some(media.media.clone().unwrap_or_default()),
        features: Some(features),
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to emulate media: {error}"))
}

pub fn apply_network_conditions(
    tab: &Tab,
    offline: bool,
    conditions: Option<&NetworkConditions>,
) -> Result<(), String> {
    tab.call_method(Network::EmulateNetworkConditions {
        offline,
        latency: conditions.map_or(0.0, |conditions| conditions.latency_ms),
        download_throughput: conditions.map_or(-1.0, NetworkConditions::download_bytes_per_second),
        upload_throughput: conditions.map_or(-1.0, NetworkConditions::upload_bytes_per_second),
        connection_Type: None,
        packet_loss: None,
        packet_queue_length: None,
        packet_reordering: None,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set network conditions: {error}"))
}

pub fn apply_cpu_throttling(tab: &Tab, rate: Option<f64>) -> Result<(), String> {
    tab.call_method(Emulation::SetCPUThrottlingRate {
        rate: rate.unwrap_or(1.0),
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set CPU throttling: {error}"))
}

pub fn apply_block_service_workers(tab: &Tab, block: bool) -> Result<(), String> {
    tab.call_method(Network::SetBypassServiceWorker {
        bypass: block,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set service worker bypass: {error}"))
}

pub fn apply_extra_http_headers(
    tab: &Tab,
    headers: &BTreeMap<String, String>,
) -> Result<(), String> {
    tab.call_method(Network::SetExtraHTTPHeaders {
        headers: Network::Headers(Some(
            serde_json::to_value(headers)
                .map_err(|error| format!("Failed to serialize extra HTTP headers: {error}"))?,
        )),
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set extra HTTP headers: {error}"))
}

pub fn get_cookies(tab: &Tab, urls: Option<Vec<String>>) -> Result<Vec<BrowserCookie>, String> {
    tab.call_method(Network::GetCookies {
        urls,
    })
    .map_err(|error| format!("Failed to get cookies: {error}"))
    .map(|response| response.cookies.into_iter().map(cookie_from_cdp).collect())
}

#[derive(Clone, Copy)]
pub enum CookieScope<'a> {
    PageUrls,
    /// Only for a caller authorized to access the selected tab's entire context.
    OwnedContext(&'a Chrome),
}

#[derive(Debug, serde::Serialize)]
struct GetContextCookies {
    #[serde(rename = "browserContextId")]
    browser_context_id: Browser::BrowserContextID,
}

#[derive(Debug, serde::Deserialize)]
struct GetContextCookiesResult {
    cookies: Vec<Network::Cookie>,
}

// The vendored Storage.getCookies binding expects a single cookie instead of an array.
impl Method for GetContextCookies {
    const NAME: &'static str = "Storage.getCookies";
    type ReturnObject = GetContextCookiesResult;
}

fn owned_cookie_context(browser: &Chrome, tab: &Tab) -> Result<Browser::BrowserContextID, String> {
    browser
        .call_method(Target::GetTargetInfo {
            target_id: Some(tab.get_target_id().clone()),
        })
        .map_err(|error| format!("Failed to identify the tab's cookie context: {error}"))?
        .target_info
        .browser_context_id
        .filter(|context_id| !context_id.is_empty())
        .ok_or_else(|| "The tab has no browser context ID for cookie access".to_string())
}

fn get_context_cookies(
    browser: &Chrome,
    browser_context_id: Browser::BrowserContextID,
) -> Result<Vec<Network::Cookie>, String> {
    browser
        .call_method(GetContextCookies {
            browser_context_id,
        })
        .map(|response| response.cookies)
        .map_err(|error| format!("Failed to get context cookies: {error}"))
}

pub fn set_cookies(tab: &Tab, cookies: &[BrowserCookie]) -> Result<(), String> {
    tab.call_method(Network::SetCookies {
        cookies: cookies.iter().map(cookie_to_cdp).collect(),
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to set cookies: {error}"))
}

pub fn clear_cookies(
    tab: &Tab,
    scope: CookieScope<'_>,
    name: Option<&str>,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<usize, String> {
    if name.is_none() && domain.is_none() && path.is_none() {
        if let CookieScope::OwnedContext(browser) = scope {
            let browser_context_id = owned_cookie_context(browser, tab)?;
            let count = get_context_cookies(browser, browser_context_id.clone())?.len();
            browser
                .call_method(Storage::ClearCookies {
                    browser_context_id: Some(browser_context_id),
                })
                .map_err(|error| format!("Failed to clear context cookies: {error}"))?;
            return Ok(count);
        }
    }
    let cookies = get_cookies(tab, None)?;
    let matching = cookies
        .into_iter()
        .filter(|cookie| name.is_none_or(|name| cookie.name == name))
        .filter(|cookie| domain.is_none_or(|domain| cookie.domain == domain))
        .filter(|cookie| path.is_none_or(|path| cookie.path == path))
        .collect::<Vec<_>>();
    for cookie in &matching {
        tab.call_method(Network::DeleteCookies {
            name: cookie.name.clone(),
            url: None,
            domain: Some(cookie.domain.clone()),
            path: Some(cookie.path.clone()),
            partition_key: None,
        })
        .map_err(|error| format!("Failed to clear cookie {}: {error}", cookie.name))?;
    }
    Ok(matching.len())
}

pub fn get_storage(
    tab: &Tab,
    kind: BrowserStorageKind,
    origin: Option<&str>,
) -> Result<Vec<BrowserStorageItem>, String> {
    with_origin(tab, origin, || {
        let storage = match kind {
            BrowserStorageKind::Local => "localStorage",
            BrowserStorageKind::Session => "sessionStorage",
        };
        let value = tab
            .evaluate(
                &format!(
                    "JSON.stringify(Object.entries({storage}).map(([name,value]) => ({{name,value}})))"
                ),
                false,
            )
            .map_err(|error| format!("Failed to read storage: {error}"))?
            .value
            .and_then(|value| value.as_str().map(str::to_string))
            .ok_or_else(|| "Storage read returned no value".to_string())?;
        serde_json::from_str(&value).map_err(|error| format!("Failed to parse storage: {error}"))
    })
}

pub fn set_storage(
    tab: &Tab,
    kind: BrowserStorageKind,
    items: &[BrowserStorageItem],
) -> Result<(), String> {
    let storage = match kind {
        BrowserStorageKind::Local => "localStorage",
        BrowserStorageKind::Session => "sessionStorage",
    };
    let items = serde_json::to_string(items)
        .map_err(|error| format!("Failed to serialize storage items: {error}"))?;
    tab.evaluate(
        &format!("for (const item of {items}) {storage}.setItem(item.name, item.value)"),
        false,
    )
    .map(|_| ())
    .map_err(|error| format!("Failed to set storage: {error}"))
}

pub fn clear_storage(tab: &Tab, kind: BrowserStorageKind) -> Result<(), String> {
    let storage = match kind {
        BrowserStorageKind::Local => "localStorage",
        BrowserStorageKind::Session => "sessionStorage",
    };
    tab.evaluate(&format!("{storage}.clear()"), false)
        .map(|_| ())
        .map_err(|error| format!("Failed to clear storage: {error}"))
}

pub fn storage_state(
    tab: &Tab,
    scope: CookieScope<'_>,
    indexed_db: bool,
) -> Result<BrowserStorageState, String> {
    let cookies = match scope {
        CookieScope::PageUrls => get_cookies(tab, None)?,
        CookieScope::OwnedContext(browser) => {
            get_context_cookies(browser, owned_cookie_context(browser, tab)?)?
                .into_iter()
                .map(cookie_from_cdp)
                .collect()
        }
    };
    let origin = current_origin(tab)?;
    let local_storage = get_storage(tab, BrowserStorageKind::Local, None).unwrap_or_default();
    let origins = if origin == "null" {
        Vec::new()
    } else {
        vec![BrowserStorageOrigin {
            origin,
            local_storage,
            indexed_db: if indexed_db {
                get_indexed_db(tab)?
            } else {
                Vec::new()
            },
        }]
    };
    Ok(BrowserStorageState {
        cookies,
        origins,
    })
}

pub fn get_indexed_db(tab: &Tab) -> Result<Vec<BrowserIndexedDbDatabase>, String> {
    let value = tab
        .evaluate(&indexed_db_snapshot_js(), true)
        .map_err(|error| format!("Failed to read IndexedDB: {error}"))?
        .value
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| "IndexedDB read returned no value".to_string())?;
    serde_json::from_str(&value).map_err(|error| format!("Failed to parse IndexedDB: {error}"))
}

pub fn set_indexed_db(tab: &Tab, databases: &[BrowserIndexedDbDatabase]) -> Result<(), String> {
    if databases.is_empty() {
        return Ok(());
    }
    let payload = serde_json::to_string(databases)
        .map_err(|error| format!("Failed to serialize IndexedDB: {error}"))?;
    let value = tab
        .evaluate(&indexed_db_restore_js(&payload), true)
        .map_err(|error| format!("Failed to restore IndexedDB: {error}"))?
        .value
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| "IndexedDB restore returned no value".to_string())?;
    if value.is_empty() {
        Ok(())
    } else {
        Err(format!("Failed to restore IndexedDB: {value}"))
    }
}

fn indexed_db_snapshot_js() -> String {
    format!(
        r#"(async () => {{
  if (!self.indexedDB || !indexedDB.databases) return JSON.stringify([]);
  const open = (name) => new Promise((resolve, reject) => {{
    const request = indexedDB.open(name);
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
    request.onblocked = () => reject(new Error('blocked'));
  }});
  const readAll = (store, method) => new Promise((resolve, reject) => {{
    const request = store[method](undefined, {MAX_INDEXED_DB_RECORDS_PER_STORE} + 1);
    request.onsuccess = () => resolve(request.result || []);
    request.onerror = () => reject(request.error);
  }});
  const databases = [];
  for (const info of await indexedDB.databases()) {{
    if (!info.name) continue;
    const db = await open(info.name);
    const stores = [];
    for (const storeName of Array.from(db.objectStoreNames)) {{
      const store = db.transaction(storeName, 'readonly').objectStore(storeName);
      const values = await readAll(store, 'getAll');
      const keys = store.keyPath === null ? await readAll(store, 'getAllKeys') : [];
      const truncated = values.length > {MAX_INDEXED_DB_RECORDS_PER_STORE};
      const records = values.slice(0, {MAX_INDEXED_DB_RECORDS_PER_STORE}).map((value, index) => (
        store.keyPath === null ? {{key: keys[index], value}} : {{value}}
      ));
      stores.push({{
        name: storeName,
        key_path: store.keyPath,
        auto_increment: store.autoIncrement,
        records,
        truncated,
      }});
    }}
    db.close();
    databases.push({{name: info.name, version: db.version, stores}});
  }}
  return JSON.stringify(databases);
}})()"#
    )
}

fn indexed_db_restore_js(payload: &str) -> String {
    format!(
        r#"(async () => {{
  if (!self.indexedDB) return 'IndexedDB is unavailable';
  const databases = {payload};
  try {{
    for (const database of databases) {{
      await new Promise((resolve, reject) => {{
        const request = indexedDB.deleteDatabase(database.name);
        request.onsuccess = () => resolve();
        request.onerror = () => reject(request.error);
        request.onblocked = () => resolve();
      }});
      const db = await new Promise((resolve, reject) => {{
        const request = indexedDB.open(database.name, database.version);
        request.onupgradeneeded = () => {{
          for (const store of database.stores) {{
            request.result.createObjectStore(store.name, {{
              keyPath: store.key_path === null ? undefined : store.key_path,
              autoIncrement: store.auto_increment,
            }});
          }}
        }};
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
      }});
      for (const store of database.stores) {{
        if (!store.records.length) continue;
        const target = db.transaction(store.name, 'readwrite').objectStore(store.name);
        for (const record of store.records) {{
          target.put(record.value, 'key' in record ? record.key : undefined);
        }}
      }}
      db.close();
    }}
  }} catch (error) {{
    return String(error);
  }}
  return '';
}})()"#
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct StorageStateArtifact {
    pub path: PathBuf,
    pub bytes: usize,
}

pub fn save_storage_state(
    state: &BrowserStorageState,
    artifacts_dir: &Path,
    save_as: &str,
) -> Result<StorageStateArtifact, String> {
    let file_name = Path::new(save_as)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| *value == save_as && !value.is_empty())
        .ok_or_else(|| {
            "save_as must be a file name inside the runtime artifact directory".to_string()
        })?;
    std::fs::create_dir_all(artifacts_dir).map_err(|error| {
        format!(
            "Failed to create browser artifacts directory {}: {error}",
            artifacts_dir.display()
        )
    })?;
    let path = artifacts_dir.join(file_name);
    let body = serde_json::to_vec_pretty(state)
        .map_err(|error| format!("Failed to serialize storage state: {error}"))?;
    std::fs::write(&path, &body).map_err(|error| {
        format!(
            "Failed to save storage state artifact {}: {error}",
            path.display()
        )
    })?;
    Ok(StorageStateArtifact {
        path,
        bytes: body.len(),
    })
}

pub fn set_storage_state(
    tab: &Tab,
    state: &BrowserStorageState,
    indexed_db: bool,
) -> Result<(), String> {
    set_cookies(tab, &state.cookies)?;
    for origin in &state.origins {
        with_origin(tab, Some(&origin.origin), || {
            clear_storage(tab, BrowserStorageKind::Local)?;
            set_storage(tab, BrowserStorageKind::Local, &origin.local_storage)?;
            if indexed_db {
                set_indexed_db(tab, &origin.indexed_db)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub fn grant_permissions(
    tab: &Tab,
    permissions: &[String],
    origin: Option<String>,
    state: BrowserPermissionState,
) -> Result<(), String> {
    let setting = match state {
        BrowserPermissionState::Granted => Browser::PermissionSetting::Granted,
        BrowserPermissionState::Denied => Browser::PermissionSetting::Denied,
        BrowserPermissionState::Prompt => Browser::PermissionSetting::Prompt,
    };
    for permission in permissions {
        tab.call_method(Browser::SetPermission {
            permission: Browser::PermissionDescriptor {
                name: permission.clone(),
                sysex: None,
                user_visible_only: None,
                allow_without_sanitization: None,
                allow_without_gesture: None,
                pan_tilt_zoom: None,
            },
            setting: setting.clone(),
            origin: origin.clone(),
            embedding_origin: None,
            browser_context_id: None,
        })
        .map_err(|error| {
            format!(
                "Failed to set permission {permission} to {}: {error}",
                state.label()
            )
        })?;
    }
    Ok(())
}

pub fn clear_permissions(tab: &Tab) -> Result<(), String> {
    tab.call_method(Browser::ResetPermissions {
        browser_context_id: None,
    })
    .map(|_| ())
    .map_err(|error| format!("Failed to clear permissions: {error}"))
}

pub fn mask_cookies(cookies: &[BrowserCookie]) -> Vec<BrowserCookie> {
    cookies
        .iter()
        .cloned()
        .map(|mut cookie| {
            cookie.value = "[REDACTED]".to_string();
            cookie
        })
        .collect()
}

pub fn mask_storage_state(state: &BrowserStorageState) -> BrowserStorageState {
    BrowserStorageState {
        cookies: mask_cookies(&state.cookies),
        origins: state
            .origins
            .iter()
            .map(|origin| BrowserStorageOrigin {
                origin: origin.origin.clone(),
                local_storage: origin
                    .local_storage
                    .iter()
                    .map(|item| BrowserStorageItem {
                        name: item.name.clone(),
                        value: "[REDACTED]".to_string(),
                    })
                    .collect(),
                indexed_db: origin
                    .indexed_db
                    .iter()
                    .map(|database| BrowserIndexedDbDatabase {
                        name: database.name.clone(),
                        version: database.version,
                        stores: database
                            .stores
                            .iter()
                            .map(|store| BrowserIndexedDbStore {
                                records: store
                                    .records
                                    .iter()
                                    .map(|record| BrowserIndexedDbRecord {
                                        key: record.key.clone(),
                                        value: serde_json::Value::String("[REDACTED]".to_string()),
                                    })
                                    .collect(),
                                ..store.clone()
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn current_origin(tab: &Tab) -> Result<String, String> {
    tab.evaluate("location.origin", false)
        .map_err(|error| format!("Failed to read page origin: {error}"))?
        .value
        .and_then(|value| value.as_str().map(str::to_string))
        .ok_or_else(|| "Page origin returned no value".to_string())
}

fn with_origin<T>(
    tab: &Tab,
    origin: Option<&str>,
    operation: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let previous = tab.get_url();
    if let Some(origin) = origin {
        if current_origin(tab).ok().as_deref() != Some(origin) {
            tab.navigate_to(origin)
                .and_then(|tab| tab.wait_until_navigated())
                .map_err(|error| {
                    format!("Failed to navigate to storage origin {origin}: {error}")
                })?;
        }
    }
    let result = operation();
    if origin.is_some() && previous != tab.get_url() {
        let _ = tab
            .navigate_to(&previous)
            .and_then(|tab| tab.wait_until_navigated());
    }
    result
}

fn cookie_from_cdp(cookie: Network::Cookie) -> BrowserCookie {
    BrowserCookie {
        name: cookie.name,
        value: cookie.value,
        domain: cookie.domain,
        path: cookie.path,
        expires: (cookie.expires >= 0.0).then_some(cookie.expires),
        http_only: cookie.http_only,
        secure: cookie.secure,
        same_site: cookie.same_site.map(|value| match value {
            Network::CookieSameSite::Strict => BrowserCookieSameSite::Strict,
            Network::CookieSameSite::Lax => BrowserCookieSameSite::Lax,
            Network::CookieSameSite::None => BrowserCookieSameSite::None,
        }),
        url: None,
    }
}

fn cookie_to_cdp(cookie: &BrowserCookie) -> Network::CookieParam {
    Network::CookieParam {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        url: cookie.url.clone(),
        domain: (!cookie.domain.is_empty()).then(|| cookie.domain.clone()),
        path: Some(cookie.path.clone()),
        secure: Some(cookie.secure),
        http_only: Some(cookie.http_only),
        same_site: cookie.same_site.map(|value| match value {
            BrowserCookieSameSite::Strict => Network::CookieSameSite::Strict,
            BrowserCookieSameSite::Lax => Network::CookieSameSite::Lax,
            BrowserCookieSameSite::None => Network::CookieSameSite::None,
        }),
        expires: cookie.expires,
        priority: None,
        same_party: None,
        source_scheme: None,
        source_port: None,
        partition_key: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_state() -> BrowserStorageState {
        BrowserStorageState {
            cookies: vec![BrowserCookie {
                name: "session".to_string(),
                value: "cookie-secret".to_string(),
                domain: "example.test".to_string(),
                path: "/".to_string(),
                expires: None,
                http_only: true,
                secure: true,
                same_site: Some(BrowserCookieSameSite::Lax),
                url: None,
            }],
            origins: vec![BrowserStorageOrigin {
                origin: "https://example.test".to_string(),
                local_storage: vec![BrowserStorageItem {
                    name: "token".to_string(),
                    value: "storage-secret".to_string(),
                }],
                indexed_db: Vec::new(),
            }],
        }
    }

    fn state_with_indexed_db() -> BrowserStorageState {
        let mut state = sample_state();
        state.origins[0].indexed_db = vec![BrowserIndexedDbDatabase {
            name: "app".to_string(),
            version: 3.0,
            stores: vec![BrowserIndexedDbStore {
                name: "sessions".to_string(),
                key_path: Some(serde_json::json!("id")),
                auto_increment: false,
                records: vec![BrowserIndexedDbRecord {
                    key: None,
                    value: serde_json::json!({"id": 1, "refresh": "indexeddb-secret"}),
                }],
                truncated: true,
            }],
        }];
        state
    }

    #[test]
    fn managed_candidate_commits_only_after_complete_live_apply() {
        let mut state = ContextState::default();
        state.locale = Some("en-US".to_string());
        let mut candidate = state.clone();
        candidate.locale = Some("fr-FR".to_string());
        let mut dirty = false;
        let applied_targets = std::cell::Cell::new(0);
        let result = state.apply_candidate(candidate.clone(), &mut dirty, |_| {
            applied_targets.set(applied_targets.get() + 1);
            Err("second intended tab disconnected after first tab changed".to_string())
        });
        assert!(result.is_err());
        assert_eq!(applied_targets.get(), 1);
        assert_eq!(state.locale.as_deref(), Some("en-US"));
        assert!(
            dirty,
            "partial live apply must not claim rollback/equivalence"
        );
        state
            .apply_candidate(candidate, &mut dirty, |candidate| {
                assert_eq!(candidate.locale.as_deref(), Some("fr-FR"));
                applied_targets.set(applied_targets.get() + 1);
                Ok(())
            })
            .unwrap();
        assert_eq!(applied_targets.get(), 2);
        assert_eq!(state.locale.as_deref(), Some("fr-FR"));
        assert!(
            dirty,
            "a later managed setter cannot prove other dirty state restored"
        );
    }

    #[test]
    fn cookie_and_storage_state_are_redacted_for_reports() {
        let state = sample_state();
        let serialized = serde_json::to_string(&mask_storage_state(&state)).unwrap();
        assert!(!serialized.contains("cookie-secret"));
        assert!(!serialized.contains("storage-secret"));
        assert!(serialized.contains("[REDACTED]"));
    }

    #[test]
    #[ignore = "launches an isolated owned Chrome"]
    fn chrome_context_cookie_scope() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let (stop, shutdown) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let _ = socket.read(&mut [0u8; 4096]);
                    let _ = socket.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if shutdown.recv_timeout(Duration::from_millis(5))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
                Err(error) => panic!("Cookie fixture listener failed: {error}"),
            }
        });
        let profile = tempfile::tempdir().unwrap();
        let browser = Chrome::new(headless_chrome::LaunchOptions {
            headless: true,
            sandbox: false,
            enable_gpu: false,
            user_data_dir: Some(profile.path().to_path_buf()),
            ..Default::default()
        })
        .unwrap();
        let separate = browser.new_context().unwrap();
        let owned_tab = separate.new_tab().unwrap();
        let default_tab = browser.new_tab().unwrap();
        let active_url = format!("{origin}/a");
        let scoped_url = format!("{origin}/scoped");
        let cookie = |name: &str, path: &str| BrowserCookie {
            name: name.into(),
            value: format!("{name}-test-value"),
            domain: String::new(),
            path: path.into(),
            http_only: true,
            secure: false,
            same_site: None,
            expires: None,
            url: Some(active_url.clone()),
        };
        for tab in [&owned_tab, &default_tab] {
            tab.navigate_to(&active_url)
                .unwrap()
                .wait_until_navigated()
                .unwrap();
        }
        set_cookies(
            &owned_tab,
            &[cookie("visible", "/"), cookie("owned", "/scoped")],
        )
        .unwrap();
        set_cookies(&default_tab, &[cookie("other", "/scoped")]).unwrap();
        let cookie_names = |cookies: Vec<BrowserCookie>| {
            let mut names = cookies
                .into_iter()
                .map(|cookie| cookie.name)
                .collect::<Vec<_>>();
            names.sort();
            names
        };
        let owned_scope = CookieScope::OwnedContext(&browser);
        let page_scope = CookieScope::PageUrls;

        assert_eq!(
            cookie_names(get_cookies(&owned_tab, None).unwrap()),
            ["visible"]
        );
        assert_eq!(
            cookie_names(get_cookies(&owned_tab, Some(vec![scoped_url.clone()])).unwrap()),
            ["owned", "visible"]
        );
        let state = storage_state(&owned_tab, owned_scope, false).unwrap();
        let masked = mask_storage_state(&state);
        assert!(masked
            .cookies
            .iter()
            .all(|cookie| cookie.value == "[REDACTED]"));
        assert_eq!(cookie_names(state.cookies), ["owned", "visible"]);
        assert_eq!(
            cookie_names(
                storage_state(&owned_tab, page_scope, false)
                    .unwrap()
                    .cookies
            ),
            ["visible"]
        );
        assert_eq!(
            clear_cookies(&owned_tab, owned_scope, Some("owned"), None, None).unwrap(),
            0
        );
        assert_eq!(
            clear_cookies(&owned_tab, page_scope, None, None, None).unwrap(),
            1
        );
        assert_eq!(
            clear_cookies(&owned_tab, owned_scope, None, None, None).unwrap(),
            1
        );
        assert!(get_cookies(&owned_tab, Some(vec![scoped_url.clone()]))
            .unwrap()
            .is_empty());

        assert_eq!(
            cookie_names(
                storage_state(&default_tab, owned_scope, false)
                    .unwrap()
                    .cookies
            ),
            ["other"]
        );
        assert_eq!(
            clear_cookies(&default_tab, page_scope, None, None, None).unwrap(),
            0
        );
        assert_eq!(
            cookie_names(get_cookies(&default_tab, Some(vec![scoped_url.clone()])).unwrap()),
            ["other"]
        );
        assert_eq!(
            clear_cookies(&default_tab, owned_scope, None, None, None).unwrap(),
            1
        );
        assert!(get_cookies(&default_tab, Some(vec![scoped_url]))
            .unwrap()
            .is_empty());

        drop(stop);
        server.join().unwrap();
    }

    #[test]
    fn indexed_db_records_are_redacted_for_reports_but_keep_their_shape() {
        let state = state_with_indexed_db();
        let masked = mask_storage_state(&state);
        let store = &masked.origins[0].indexed_db[0].stores[0];

        assert_eq!(masked.origins[0].indexed_db[0].name, "app");
        assert_eq!(masked.origins[0].indexed_db[0].version, 3.0);
        assert_eq!(store.name, "sessions");
        assert_eq!(store.key_path, Some(serde_json::json!("id")));
        assert!(store.truncated);
        assert_eq!(store.records[0].value, serde_json::json!("[REDACTED]"));
        assert!(!serde_json::to_string(&masked)
            .unwrap()
            .contains("indexeddb-secret"));
    }

    #[test]
    fn storage_state_without_indexed_db_omits_the_field_entirely() {
        let json = serde_json::to_value(sample_state()).unwrap();
        assert!(json["origins"][0].get("indexed_db").is_none());

        let restored: BrowserStorageState = serde_json::from_value(json).unwrap();
        assert!(restored.origins[0].indexed_db.is_empty());

        let with_db = serde_json::to_value(state_with_indexed_db()).unwrap();
        assert_eq!(
            with_db["origins"][0]["indexed_db"][0]["stores"][0]["truncated"],
            true
        );
        assert_eq!(
            serde_json::from_value::<BrowserStorageState>(with_db).unwrap(),
            state_with_indexed_db()
        );
    }

    #[test]
    fn saved_storage_state_artifact_round_trips_unredacted_while_report_stays_masked() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts_dir = dir.path().join("artifacts");
        let state = sample_state();
        let artifact = save_storage_state(&state, &artifacts_dir, "auth.json").unwrap();

        assert_eq!(artifact.path, artifacts_dir.join("auth.json"));
        let body = std::fs::read(&artifact.path).unwrap();
        assert_eq!(artifact.bytes, body.len());
        let restored: BrowserStorageState = serde_json::from_slice(&body).unwrap();
        assert_eq!(restored, state);
        assert_eq!(restored.cookies[0].value, "cookie-secret");
        assert_eq!(restored.origins[0].local_storage[0].value, "storage-secret");

        let report = serde_json::to_string(&mask_storage_state(&state)).unwrap();
        assert!(!report.contains("cookie-secret"));
        assert!(!report.contains("storage-secret"));
    }

    #[test]
    fn saved_storage_state_rejects_paths_outside_the_artifact_directory() {
        let dir = tempfile::tempdir().unwrap();
        let artifacts_dir = dir.path().join("artifacts");
        let state = sample_state();
        for save_as in ["../x.json", "nested/x.json", "/tmp/x.json", "..", ""] {
            let error = save_storage_state(&state, &artifacts_dir, save_as).unwrap_err();
            assert!(error.contains("save_as must be a file name"), "{error}");
            assert!(!error.contains("cookie-secret"));
            assert!(!error.contains("storage-secret"));
        }
        assert!(!artifacts_dir.join("x.json").exists());
    }
}
