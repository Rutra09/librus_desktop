use anyhow::{Context, Result};
use base64::Engine;
use directories::ProjectDirs;
use hmac::{Hmac, Mac};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

type HmacSha512 = Hmac<Sha512>;

/// The web app talks to this API from `jakdojade.pl`, so every request carries
/// that origin. Cloudflare has a rule on `/api/jd/*` that rejects anything
/// arriving without it — the registration endpoint is lax, route search is not.
const JD_ORIGIN: &str = "https://jakdojade.pl";
const JD_REFERER: &str = "https://jakdojade.pl/";
const JD_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:129.0) Gecko/20100101 Firefox/129.0";

/// The 401 recovery registers a new anonymous profile. The server throttles
/// that hard, so the whole process gets exactly one attempt.
static AUTH_RETRY_SPENT: AtomicBool = AtomicBool::new(false);

fn base64_url(input: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(input);
    b64.replace('+', "-").replace('/', "_").replace('=', "")
}

fn sha256_base64_url(data: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data.as_bytes());
    let result = hasher.finalize();
    base64_url(&result)
}

fn hmac_sha512_base64_url(key: &str, data: &str) -> String {
    let mut mac = HmacSha512::new_from_slice(key.as_bytes()).expect("HMAC key length");
    mac.update(data.as_bytes());
    let result = mac.finalize().into_bytes();
    base64_url(&result)
}

pub fn generate_signature(
    path: &str,
    body_json: Option<&str>,
    params_str: Option<&str>,
    profile_login: &str,
    password_hash: &str,
    timestamp: &str,
) -> String {
    let body_hash = match body_json {
        Some(b) if !b.is_empty() => sha256_base64_url(b),
        _ => String::new(),
    };
    let params_hash = match params_str {
        Some(p) if !p.is_empty() => sha256_base64_url(p),
        _ => String::new(),
    };

    let payload = format!(
        "{}_{}_{}_{}_{}",
        path.to_lowercase(),
        timestamp,
        profile_login,
        body_hash,
        params_hash
    );

    hmac_sha512_base64_url(password_hash, &payload)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationConfig {
    pub city_symbol: String,
    pub location_name: String,
    pub location_type: String, // "ADDRESS" or "STOP_POINT"
    pub location_code: String,
    pub y_lat: f64,
    pub x_lon: f64,
}

impl Default for LocationConfig {
    fn default() -> Self {
        Self {
            city_symbol: "WARSZAWA".to_string(),
            location_name: "Plac Defilad 1".to_string(),
            location_type: "ADDRESS".to_string(),
            location_code: "".to_string(),
            y_lat: 52.2319,
            x_lon: 21.0067,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JakdojadeConfig {
    pub enabled: bool,
    pub profile_login: String,
    pub password_hash: String,
    pub device_id: String,
    pub start_location: LocationConfig,
    pub dest_location: LocationConfig,
    pub buffer_minutes: i32,
    #[serde(default)]
    pub avoid_lines: String,
    #[serde(default)]
    pub avoid_changes: bool,
    #[serde(default)]
    pub prefer_metro: bool,
    #[serde(default)]
    pub preferred_lines: String,
}

impl Default for JakdojadeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            profile_login: "".to_string(),
            password_hash: "".to_string(),
            device_id: format!("device-web-{}", Uuid::new_v4()),
            start_location: LocationConfig {
                city_symbol: "WARSZAWA".to_string(),
                location_name: "Plac Defilad 1".to_string(),
                location_type: "ADDRESS".to_string(),
                location_code: "".to_string(),
                y_lat: 52.2319,
                x_lon: 21.0067,
            },
            dest_location: LocationConfig {
                city_symbol: "WARSZAWA".to_string(),
                location_name: "Międzynarodowa".to_string(),
                location_type: "STOP_POINT".to_string(),
                location_code: "209802".to_string(),
                y_lat: 52.2299,
                x_lon: 21.0687,
            },
            buffer_minutes: 5,
            avoid_lines: "".to_string(),
            avoid_changes: false,
            prefer_metro: false,
            preferred_lines: "".to_string(),
        }
    }
}


pub fn get_config_path() -> Result<PathBuf> {
    let project_dirs = ProjectDirs::from("com", "librus_desktop", "librus-front")
        .context("Could not determine project directories")?;
    let config_dir = project_dirs.config_dir();
    if !config_dir.exists() {
        fs::create_dir_all(config_dir)?;
    }
    Ok(config_dir.join("jakdojade_config.json"))
}

pub fn save_config(config: &JakdojadeConfig) -> Result<()> {
    let path = get_config_path()?;
    let json = serde_json::to_string_pretty(config)?;
    fs::write(path, json)?;
    Ok(())
}

pub fn load_config() -> Result<JakdojadeConfig> {
    let path = get_config_path()?;
    if !path.exists() {
        let default_cfg = JakdojadeConfig::default();
        let _ = save_config(&default_cfg);
        return Ok(default_cfg);
    }
    let json = fs::read_to_string(path)?;
    let config: JakdojadeConfig = serde_json::from_str(&json)?;
    Ok(config)
}

/// Cloudflare hands back a full HTML page instead of a JSON error. Anything that
/// is going to be shown to a human has to be cut down to one line first.
fn is_waf_block(res: &reqwest::Response) -> bool {
    let status = res.status();
    if status != reqwest::StatusCode::FORBIDDEN
        && status != reqwest::StatusCode::TOO_MANY_REQUESTS
        && status != reqwest::StatusCode::SERVICE_UNAVAILABLE
    {
        return false;
    }
    res.headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false)
}

fn cf_ray(res: &reqwest::Response) -> Option<String> {
    res.headers()
        .get("cf-ray")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// jakdojade returns `2026-11-26T22:16:00.000+0100` — an offset without a colon,
/// which is not RFC3339, so chrono's RFC3339 parser refuses it. Both formats are
/// tried, plus a naive fallback treated as UTC.
fn parse_jd_time(raw: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(dt);
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%dT%H:%M:%S%z"] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(raw, fmt) {
            return Some(dt);
        }
    }
    let naive_src = raw.strip_suffix('Z').unwrap_or(raw);
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(naive_src, fmt) {
            return Some(chrono::DateTime::from_naive_utc_and_offset(
                ndt,
                chrono::FixedOffset::east_opt(0)?,
            ));
        }
    }
    None
}

fn format_time(raw: &str) -> String {
    if let Some(dt) = parse_jd_time(raw) {
        return dt
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
    }
    // Last resort: the clock digits are still in there somewhere.
    if let Some(t) = raw.split('T').nth(1) {
        let clock: String = t.chars().take(5).collect();
        if clock.len() == 5 {
            return clock;
        }
    }
    raw.to_string()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn describe_failure(
    status: reqwest::StatusCode,
    ray: Option<&str>,
    body: &str,
) -> String {
    let head = truncate(body, 400).to_ascii_lowercase();
    let looks_html =
        head.contains("<!doctype") || head.contains("<html") || head.contains("cloudflare");
    let ray_suffix = ray.map(|r| format!(", cf-ray {}", r)).unwrap_or_default();

    if looks_html {
        return format!(
            "Jakdojade: Cloudflare zablokował zapytanie (HTTP {}{})",
            status.as_u16(),
            ray_suffix
        );
    }

    if status == reqwest::StatusCode::UNAUTHORIZED {
        return format!(
            "Jakdojade: profil odrzucony przez auth (AUTH_UNKNOWN_USER{}) — \
             limit rejestracji anonimowych z tego IP, spróbuj później",
            ray_suffix
        );
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("Jakdojade: HTTP {}{}", status.as_u16(), ray_suffix)
    } else {
        format!(
            "Jakdojade: HTTP {}{} — {}",
            status.as_u16(),
            ray_suffix,
            truncate(trimmed, 200)
        )
    }
}

#[derive(Debug, Clone)]
pub struct ParsedRouteResult {
    pub departure_time: String, // "07:25"
    pub arrival_time: String,   // "07:52"
    pub total_minutes: i32,     // 27
    pub changes: i32,           // 0
    pub lines_text: String,     // "516 -> 509"
    pub summary_text: String,   // "Pieszo 4m -> 516 -> Pieszo 5m -> 509"
}


#[derive(Clone)]
pub struct JakdojadeClient {
    http: reqwest::Client,
    config: JakdojadeConfig,
}

impl JakdojadeClient {
    pub fn new(config: JakdojadeConfig) -> Self {
        Self {
            http: reqwest::Client::new(),
            config,
        }
    }

    pub fn get_config(&self) -> &JakdojadeConfig {
        &self.config
    }

    fn build_base_headers(device_id: &str, timestamp: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static(JD_UA));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        headers.insert(
            ACCEPT_LANGUAGE,
            HeaderValue::from_static("pl-PL,pl;q=0.9,en;q=0.5"),
        );
        headers.insert(ORIGIN, HeaderValue::from_static(JD_ORIGIN));
        headers.insert(REFERER, HeaderValue::from_static(JD_REFERER));

        // Firefox-shaped fetch metadata. Without these the request is an
        // XHR-less POST from a non-browser process, which is exactly the
        // shape the WAF rule was written to stop.
        headers.insert("Sec-Fetch-Dest", HeaderValue::from_static("empty"));
        headers.insert("Sec-Fetch-Mode", HeaderValue::from_static("cors"));
        headers.insert("Sec-Fetch-Site", HeaderValue::from_static("same-site"));
        headers.insert("Sec-GPC", HeaderValue::from_static("1"));
        headers.insert("DNT", HeaderValue::from_static("1"));
        headers.insert("Priority", HeaderValue::from_static("u=0"));

        headers.insert(
            "X-jd-param-app-platform",
            HeaderValue::from_static("web"),
        );
        headers.insert(
            "X-jd-param-app-version",
            HeaderValue::from_static("1.0.0"),
        );
        headers.insert("X-jd-param-locale", HeaderValue::from_static("pl"));
        headers.insert("X-jd-security-version", HeaderValue::from_static("4"));
        headers.insert(
            "X-jd-ticket-system-version",
            HeaderValue::from_static("28"),
        );
        if let Ok(v) = HeaderValue::from_str(device_id) {
            headers.insert("X-jd-param-user-device-id", v);
        }
        if let Ok(v) = HeaderValue::from_str(timestamp) {
            headers.insert("X-jd-timestamp", v);
        }
        headers
    }

    /// Wipe the anonymous profile and mint a new device id. Used when the WAF
    /// has decided this particular device is not welcome any more.
    fn reset_identity(&mut self) -> Result<()> {
        self.config.profile_login.clear();
        self.config.password_hash.clear();
        self.config.device_id = format!("device-web-{}", Uuid::new_v4());
        save_config(&self.config)?;
        Ok(())
    }

    /// Drop the credentials but keep the device id, so the next registration
    /// lands on the same device. Used when auth forgot the profile.
    fn clear_profile(&mut self) -> Result<()> {
        self.config.profile_login.clear();
        self.config.password_hash.clear();
        save_config(&self.config)?;
        Ok(())
    }

    pub async fn register_anonymous(&mut self) -> Result<()> {
        if !self.config.profile_login.is_empty() && !self.config.password_hash.is_empty() {
            return Ok(());
        }

        let timestamp = chrono::Utc::now().timestamp().to_string();
        let headers = Self::build_base_headers(&self.config.device_id, &timestamp);
        let url = "https://api.jakdojade.pl/api/profiles/v2/register-anonymous";

        let res = self
            .http
            .post(url)
            .headers(headers)
            .json(&serde_json::json!({}))
            .send()
            .await?;

        if !res.status().is_success() {
            let status = res.status();
            let ray = cf_ray(&res);
            let body = res.text().await.unwrap_or_default();
            log::error!(
                "Jakdojade registration HTTP {} ray={} body: {}",
                status,
                ray.as_deref().unwrap_or("-"),
                truncate(&body, 2000)
            );
            anyhow::bail!(
                "Rejestracja urządzenia: {}",
                describe_failure(status, ray.as_deref(), &body)
            );
        }

        let json: serde_json::Value = res.json().await?;
        if let (Some(login), Some(hash)) = (
            json["profileLogin"].as_str(),
            json["passwordHash"].as_str(),
        ) {
            self.config.profile_login = login.to_string();
            self.config.password_hash = hash.to_string();
            save_config(&self.config)?;
            log::info!("Registered new anonymous Jakdojade device: {}", login);
        }
        Ok(())
    }

    async fn post_route_once(
        &self,
        endpoint: &str,
        body_str: &str,
    ) -> Result<reqwest::Response> {
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let signature = generate_signature(
            endpoint,
            Some(body_str),
            None,
            &self.config.profile_login,
            &self.config.password_hash,
            &timestamp,
        );

        let mut headers = Self::build_base_headers(&self.config.device_id, &timestamp);
        headers.insert(
            "X-jd-param-profile-login",
            HeaderValue::from_str(&self.config.profile_login)?,
        );
        headers.insert("X-jd-sign", HeaderValue::from_str(&signature)?);

        let res = self
            .http
            .post(format!("https://api.jakdojade.pl{}", endpoint))
            .headers(headers)
            .body(body_str.to_string())
            .send()
            .await?;

        Ok(res)
    }

    pub async fn find_route(
        &mut self,
        target_arrival_iso: &str, // e.g. "2026-09-02T08:00:00.000Z"
    ) -> Result<ParsedRouteResult> {
        self.register_anonymous().await?;

        let endpoint = "/api/jd/v3/routes";

        let avoid_lines_vec: Vec<String> = self
            .config
            .avoid_lines
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let avoid_changes_str = if self.config.avoid_changes {
            "AVOID_CHANGES"
        } else {
            "DEFAULT"
        };

        let mut preferred_lines_vec: Vec<String> = self
            .config
            .preferred_lines
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if self.config.prefer_metro {
            if !preferred_lines_vec.iter().any(|l| l.eq_ignore_ascii_case("M1")) {
                preferred_lines_vec.push("M1".to_string());
            }
            if !preferred_lines_vec.iter().any(|l| l.eq_ignore_ascii_case("M2")) {
                preferred_lines_vec.push("M2".to_string());
            }
        }

        let payload = serde_json::json!({
            "engine": "DEFAULT",
            "fetchType": "SYNC",
            "routesCorrelation": "NONE",
            "userLocation": null,
            "searchQuery": {
                "start": {
                    "citySymbol": self.config.start_location.city_symbol,
                    "coordinate": {
                        "y_lat": self.config.start_location.y_lat,
                        "x_lon": self.config.start_location.x_lon
                    },
                    "locationType": self.config.start_location.location_type,
                    "locationName": self.config.start_location.location_name,
                    "locationCode": self.config.start_location.location_code
                },
                "destination": {
                    "citySymbol": self.config.dest_location.city_symbol,
                    "coordinate": {
                        "y_lat": self.config.dest_location.y_lat,
                        "x_lon": self.config.dest_location.x_lon
                    },
                    "locationType": self.config.dest_location.location_type,
                    "locationName": self.config.dest_location.location_name,
                    "locationCode": self.config.dest_location.location_code
                },
                "timeOptions": {
                    "dateTime": target_arrival_iso,
                    "queryTimeType": "ARRIVAL"
                },
                "realtimeSearchMode": "REALTIME_ENABLED",
                "routesCount": 3,
                "userConnectionTypePreference": "OPTIMAL",
                "publicTransportOptions": {
                    "avoidChanges": avoid_changes_str,
                    "avoidVehicles": [],
                    "prohibitedVehicles": [],
                    "prohibitedOperators": [],
                    "avoidLineTypes": [],
                    "accessibilityOptions": "NONE",
                    "preferredLines": preferred_lines_vec,
                    "avoidLines": avoid_lines_vec,
                    "forcedChangeTime": null
                }
            }
        });


        let body_str = serde_json::to_string(&payload)?;

        let mut res = self.post_route_once(endpoint, &body_str).await?;

        // Two recoverable failures, one retry each:
        //   403 + HTML  -> Cloudflare refused the request outright
        //   401         -> the stored anonymous profile is no longer known
        // The 401 path is rate limited by the server (too many anonymous
        // registrations from one IP start coming back as AUTH_UNKNOWN_USER),
        // so it is attempted once per process, never once per refresh.
        for attempt in 0..2 {
            let waf = is_waf_block(&res);
            let unauth = res.status() == reqwest::StatusCode::UNAUTHORIZED;
            if attempt == 1 || !(waf || unauth) {
                break;
            }
            if unauth && AUTH_RETRY_SPENT.swap(true, Ordering::SeqCst) {
                break;
            }

            let status = res.status();
            let ray = cf_ray(&res);
            let body = res.text().await.unwrap_or_default();
            log::warn!(
                "Jakdojade {} (ray {}) — rotating anonymous identity: {}",
                status,
                ray.as_deref().unwrap_or("-"),
                truncate(body.trim(), 200)
            );

            if waf {
                self.reset_identity()?;
            } else {
                self.clear_profile()?;
            }
            self.register_anonymous().await?;
            res = self.post_route_once(endpoint, &body_str).await?;
        }

        if !res.status().is_success() {
            let status = res.status();
            let ray = cf_ray(&res);
            let body = res.text().await.unwrap_or_default();
            log::error!(
                "Jakdojade route search HTTP {} ray={} body: {}",
                status,
                ray.as_deref().unwrap_or("-"),
                truncate(&body, 2000)
            );
            anyhow::bail!("{}", describe_failure(status, ray.as_deref(), &body));
        }

        let json: serde_json::Value = res.json().await?;
        let routes = json["routes"]
            .as_array()
            .context("No routes field in response")?;

        if routes.is_empty() {
            anyhow::bail!("No routes found for specified locations");
        }

        let route = &routes[0];
        let parts = route["routeParts"]
            .as_array()
            .context("No routeParts found")?;

        if parts.is_empty() {
            anyhow::bail!("Route has no parts");
        }

        // Extract departure & arrival times
        let first_part = &parts[0];
        let last_part = &parts[parts.len() - 1];

        let dep_time_raw = first_part["startDeparture"]["dateTime"]
            .as_str()
            .or_else(|| first_part["startDeparture"].as_str())
            .unwrap_or("");
        let arr_time_raw = last_part["targetArrival"]["dateTime"]
            .as_str()
            .or_else(|| last_part["targetArrival"].as_str())
            .unwrap_or("");

        let departure_time = format_time(dep_time_raw);
        let arrival_time = format_time(arr_time_raw);

        // Build route segments summary and vehicle lines list
        let mut segments = Vec::new();
        let mut vehicle_lines = Vec::new();
        let mut changes = 0;

        for part in parts {
            let part_type = part["routePartType"].as_str().unwrap_or("");
            if part_type == "WALK" {
                let duration_sec = part["durationSeconds"].as_i64().unwrap_or(0);
                let dur_min = (duration_sec as f32 / 60.0).round() as i32;
                if dur_min > 0 {
                    segments.push(format!("Pieszo {}m", dur_min));
                }
            } else if part_type == "VEHICLE_TRANSPORT" {
                let line_name = part["routeVehicle"]["routeLine"]["line"]["lineDisplayName"]["lineName"]
                    .as_str()
                    .or_else(|| part["routeVehicle"]["routeLine"]["line"]["lineDisplayName"]["name"].as_str())
                    .unwrap_or("?");

                segments.push(line_name.to_string());
                vehicle_lines.push(line_name.to_string());
                changes += 1;
            }
        }

        let changes_count = (changes as i32 - 1).max(0);
        let lines_text = if vehicle_lines.is_empty() {
            "Trasa piesza".to_string()
        } else {
            vehicle_lines.join(" -> ")
        };

        let summary_text = if segments.is_empty() {
            "Trasa piesza".to_string()
        } else {
            segments.join(" -> ")
        };




        // Calculate total minutes
        let total_minutes = match (parse_jd_time(dep_time_raw), parse_jd_time(arr_time_raw)) {
            (Some(dep), Some(arr)) => (arr - dep).num_minutes().max(0) as i32,
            _ => 0,
        };

        Ok(ParsedRouteResult {
            departure_time,
            arrival_time,
            total_minutes,
            changes: changes_count,
            lines_text,
            summary_text,
        })

    }
}

pub async fn geocode_address(city: &str, address: &str) -> Option<(f64, f64)> {
    let query = format!("{}, {}", address.trim(), city.trim());
    if query.trim().len() < 3 {
        return None;
    }
    let client = reqwest::Client::new();
    let fmt = "json".to_string();
    let limit = "1".to_string();
    let url = reqwest::Url::parse_with_params(
        "https://nominatim.openstreetmap.org/search",
        &[("q", &query), ("format", &fmt), ("limit", &limit)],
    )
    .ok()?;


    let res = client
        .get(url)
        .header("User-Agent", "LibrusFrontApp/1.0")
        .send()
        .await
        .ok()?;

    if !res.status().is_success() {
        return None;
    }

    let json: serde_json::Value = res.json().await.ok()?;
    let first = json.as_array()?.first()?;
    let lat = first["lat"].as_str()?.parse::<f64>().ok()?;
    let lon = first["lon"].as_str()?.parse::<f64>().ok()?;

    Some((lat, lon))
}

