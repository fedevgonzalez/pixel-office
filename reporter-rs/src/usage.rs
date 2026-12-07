//! Panel `/usage` de Claude: lectura de tokens, OAuth, store de cuentas y polling.
//! Espejo literal de la sección "Claude /usage" del reporter JS.

use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use crate::json::Js;
use crate::util::{clamp01, home_dir, join, log, math_round, now_ms};

pub const USAGE_POLL_INTERVAL_MS: u64 = 60 * 1000;
const USAGE_TOKEN_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;
/// Tope por pedido HTTP (fetch con AbortController a los 10 s).
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Pausa antes del único reintento ante falla transitoria.
const USAGE_RETRY_DELAY: Duration = Duration::from_millis(1500);
/// Caracteres del cuerpo que se muestran en un refresh fallido.
const ERROR_BODY_CHARS: usize = 120;
/// Largo máximo del id de cuenta (`slice(0, 32)`).
const SLUG_MAX_LEN: usize = 32;
const USAGE_LAST_GOOD_TTL_MS: f64 = 60.0 * 60.0 * 1000.0;
pub const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Endpoints fijos, como las `const` del JS: nada del entorno puede redirigir
/// un token. Para probar contra un server falso se inyectan en el struct.
pub const CLAUDE_OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const ANTHROPIC_API_BASE: &str = "https://api.anthropic.com";

#[derive(Clone, Debug)]
pub struct UsageConfig {
    pub api_base: String,
    pub token_url: String,
    pub store_path: String,
    pub credentials_path: String,
}

impl UsageConfig {
    pub fn from_env() -> UsageConfig {
        let home = home_dir();
        UsageConfig {
            api_base: ANTHROPIC_API_BASE.into(),
            token_url: CLAUDE_OAUTH_TOKEN_URL.into(),
            store_path: join(&join(&home, ".pixel-office"), "usage-accounts.json"),
            credentials_path: join(&join(&home, ".claude"), ".credentials.json"),
        }
    }

    fn oauth_headers(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("anthropic-beta", "oauth-2025-04-20"),
            ("anthropic-version", "2023-06-01"),
            ("User-Agent", "claude-cli/reporter (external)"),
        ]
    }
}

/// Última lectura buena por cuenta (`lastGoodSourceById`) y caché del uuid del
/// token vivo (`_keychainUuidCache`).
#[derive(Default)]
pub struct UsageState {
    last_good: HashMap<String, (Js, i64)>,
    keychain_uuid: Option<(String, Option<String>)>,
}

struct HttpResult {
    ok: bool,
    status: u16,
    data: Option<Js>,
}

/// (status, body) con status 0 cuando no hubo respuesta (timeout / red).
fn http_status(res: Result<ureq::Response, ureq::Error>) -> (u16, Option<String>) {
    match res {
        Ok(res) => (res.status(), res.into_string().ok()),
        Err(ureq::Error::Status(status, res)) => (status, res.into_string().ok()),
        Err(_) => (0, None),
    }
}

/// `res.ok ? await res.json().catch(() => null) : null`
fn http_result(status: u16, body: Option<String>) -> HttpResult {
    let ok = is_ok(status);
    let data = if ok { body.and_then(|b| Js::parse(&b).ok()) } else { None };
    HttpResult { ok, status, data }
}

fn http_client() -> ureq::Agent {
    ureq::AgentBuilder::new().timeout(HTTP_TIMEOUT).build()
}

/// `anthropicGet(pathname, accessToken)`.
fn anthropic_get(cfg: &UsageConfig, pathname: &str, access_token: &str) -> HttpResult {
    let mut req = http_client()
        .get(&format!("{}{}", cfg.api_base, pathname))
        .set("Authorization", &format!("Bearer {access_token}"));
    for (k, v) in cfg.oauth_headers() {
        req = req.set(k, v);
    }
    let (status, body) = http_status(req.call());
    http_result(status, body)
}

/// `res.ok` de fetch: 200-299.
fn is_ok(status: u16) -> bool {
    (200..300).contains(&status)
}

/// `readClaudeOAuth()` en Windows: `~/.claude/.credentials.json`.
fn read_claude_oauth(cfg: &UsageConfig) -> Option<Js> {
    let raw = fs::read_to_string(&cfg.credentials_path).ok()?;
    let d = Js::parse(&raw).ok()?;
    let o = d.get("claudeAiOauth").filter(|o| o.truthy()).unwrap_or(&d);
    o.get("accessToken").filter(|t| t.truthy())?;
    Some(Js::obj(vec![
        ("accessToken", o.get("accessToken").cloned().unwrap_or(Js::Null)),
        (
            "refreshToken",
            o.get("refreshToken").filter(|t| t.truthy()).cloned().unwrap_or(Js::Null),
        ),
        (
            "expiresAt",
            o.get("expiresAt").filter(|t| t.truthy()).cloned().unwrap_or(Js::num(0)),
        ),
    ]))
}

/// `fetchProfile(accessToken)`.
fn fetch_profile(cfg: &UsageConfig, access_token: &str) -> Option<Js> {
    let r = anthropic_get(cfg, "/api/oauth/profile", access_token);
    if !r.ok {
        return None;
    }
    let data = r.data.filter(|d| d.get("account").filter(|a| a.truthy()).is_some())?;
    let a = data.get("account").cloned().unwrap_or(Js::Null);
    let org = data.get("organization").filter(|o| o.truthy()).cloned().unwrap_or(Js::obj(vec![]));
    let or = |v: Option<&Js>, fallback: Js| v.filter(|v| v.truthy()).cloned().unwrap_or(fallback);
    Some(Js::obj(vec![
        ("uuid", a.get("uuid").cloned().unwrap_or(Js::Null)),
        ("email", a.get("email").cloned().unwrap_or(Js::Null)),
        (
            "displayName",
            or(a.get("display_name"), or(a.get("full_name"), Js::Null)),
        ),
        ("orgName", or(org.get("name"), Js::Null)),
    ]))
}

/// `refreshOAuth(refreshToken)`: Anthropic ROTA los refresh tokens, así que el
/// `refresh_token` de la respuesta (si viene) hay que persistirlo.
fn refresh_oauth(cfg: &UsageConfig, refresh_token: &Js) -> Option<Js> {
    let body = Js::obj(vec![
        ("grant_type", Js::str("refresh_token")),
        ("refresh_token", refresh_token.clone()),
        ("client_id", Js::str(CLAUDE_OAUTH_CLIENT_ID)),
    ])
    .stringify();
    let mut req = http_client().post(&cfg.token_url).set("Content-Type", "application/json");
    for (k, v) in cfg.oauth_headers() {
        req = req.set(k, v);
    }
    let (status, body) = http_status(req.send_string(&body));
    if !is_ok(status) {
        // Falla de red (status 0): en JS el catch devuelve null sin log.
        if status == 0 {
            return None;
        }
        let text = body.unwrap_or_default();
        let cut = text.char_indices().map(|(i, _)| i).nth(ERROR_BODY_CHARS).unwrap_or(text.len());
        log(&format!("Token refresh failed: HTTP {status} {}", &text[..cut]));
        return None;
    }
    let d = body
        .and_then(|t| Js::parse(&t).ok())
        .filter(|d| d.get("access_token").filter(|t| t.truthy()).is_some());
    let Some(d) = d else {
        log("Token refresh failed: malformed response");
        return None;
    };
    let expires_in = match d.get("expires_in").filter(|e| e.truthy()) {
        Some(Js::Num(n)) => Some(*n),
        _ => None,
    };
    Some(Js::obj(vec![
        ("accessToken", d.get("access_token").cloned().unwrap()),
        (
            "refreshToken",
            d.get("refresh_token").filter(|t| t.truthy()).cloned().unwrap_or_else(|| refresh_token.clone()),
        ),
        ("expiresAt", Js::num(now_ms() as f64 + expires_in.unwrap_or(0.0) * 1000.0)),
    ]))
}

/// `keychainUuidFor(accessToken)`: /profile solo cuando el token vivo cambia.
fn keychain_uuid_for(cfg: &UsageConfig, state: &mut UsageState, access_token: &str) -> Option<String> {
    if access_token.is_empty() {
        return None;
    }
    if let Some((cached, uuid)) = &state.keychain_uuid {
        if cached == access_token {
            return uuid.clone();
        }
    }
    let p = fetch_profile(cfg, access_token);
    let uuid = match p.as_ref().and_then(|p| p.get("uuid")) {
        Some(Js::Str(u)) => Some(u.clone()),
        _ => None,
    };
    state.keychain_uuid = Some((access_token.to_string(), uuid.clone()));
    uuid
}

/// `slugify(s)`.
pub fn slugify(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let lowered = s.to_lowercase();
    let decomposed: String = lowered.nfd().collect();
    let stripped: String = decomposed
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    let mut slug = String::new();
    let mut in_run = false;
    for c in stripped.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            in_run = false;
        } else if !in_run {
            slug.push('-');
            in_run = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    // slice(0, 32) cuenta unidades UTF-16; con ASCII es lo mismo.
    trimmed.chars().take(SLUG_MAX_LEN).collect::<String>() + if trimmed.is_empty() { "account" } else { "" }
}

/// `loadUsageStore()`.
pub fn load_usage_store(cfg: &UsageConfig) -> Js {
    if let Ok(raw) = fs::read_to_string(&cfg.store_path) {
        if let Ok(d) = Js::parse(&raw) {
            if matches!(d.get("accounts"), Some(Js::Arr(_))) {
                return d;
            }
        }
    }
    Js::obj(vec![("accounts", Js::Arr(vec![]))])
}

/// `saveUsageStore(store)`.
pub fn save_usage_store(cfg: &UsageConfig, store: &Js) {
    let parent = crate::util::dirname(&cfg.store_path);
    if let Err(e) = fs::create_dir_all(&parent)
        .and_then(|_| fs::write(&cfg.store_path, store.stringify_pretty(2)))
    {
        log(&format!("Failed to save usage account store: {}", e));
    }
}

/// Color de la barra según lo "llena" que esté la ventana.
fn usage_color(pct: f64) -> &'static str {
    if pct >= 0.8 {
        "#e0573f"
    } else if pct >= 0.5 {
        "#e0b341"
    } else {
        "#6bbf59"
    }
}

/// "14:30" hoy, "Wed 14:30" otro día (neutro respecto del locale).
pub fn format_reset(iso: &Js) -> String {
    use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, TimeZone};
    let parsed: Option<chrono::DateTime<Local>> = match iso {
        Js::Num(ms) => chrono::DateTime::from_timestamp_millis(ms.trunc() as i64).map(|d| d.with_timezone(&Local)),
        Js::Str(s) => {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                Some(dt.with_timezone(&Local))
            } else if let Ok(dt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
                Local.from_local_datetime(&dt).earliest()
            } else if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
                // Fecha sola: JS la toma como medianoche UTC.
                d.and_hms_opt(0, 0, 0)
                    .map(|dt| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(dt, chrono::Utc))
                    .map(|dt| dt.with_timezone(&Local))
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(d) = parsed else {
        return String::new();
    };
    let time = d.format("%H:%M").to_string();
    let same_day = d.date_naive() == Local::now().date_naive();
    if same_day {
        time
    } else {
        format!("{} {time}", WEEKDAYS[d.weekday().num_days_from_sunday() as usize])
    }
}

/// `reloginSource(acct, primary)`.
fn relogin_source(acct: &Js, primary: &str) -> Js {
    Js::obj(vec![
        ("id", acct.get("id").cloned().unwrap_or(Js::Null)),
        ("label", acct.get("label").cloned().unwrap_or(Js::Null)),
        ("primary", Js::str(primary)),
        ("color", Js::str("#e0573f")),
    ])
}

/// `windowMetric(short, w)`.
fn window_metric(short: &str, w: Option<&Js>) -> Option<Js> {
    let w = w.filter(|w| w.truthy())?;
    let Js::Num(utilization) = w.get("utilization")? else {
        return None;
    };
    let pct = clamp01(utilization / 100.0);
    let mut m = Js::obj(vec![
        ("label", Js::str(short)),
        ("primary", Js::str(format!("{}%", math_round(*utilization)))),
        ("percent", Js::num(pct)),
        ("color", Js::str(usage_color(pct))),
    ]);
    if let Some(resets) = w.get("resets_at").filter(|r| r.truthy()) {
        m.set("secondary", Js::str(format!("↻ {}", format_reset(resets))));
    }
    Some(m)
}

/// `accountSource(acct, usage)`: una fuente por cuenta con sus ventanas inline.
fn account_source(acct: &Js, usage: &Js) -> Option<Js> {
    let metrics: Vec<Js> = [window_metric("5h", usage.get("five_hour")), window_metric("7d", usage.get("seven_day"))]
        .into_iter()
        .flatten()
        .collect();
    if metrics.is_empty() {
        return None;
    }
    Some(Js::obj(vec![
        ("id", acct.get("id").cloned().unwrap_or(Js::Null)),
        ("label", acct.get("label").cloned().unwrap_or(Js::Null)),
        ("metrics", Js::Arr(metrics)),
    ]))
}

/// `fetchUsageResilient(accessToken)`: un reintento ante falla transitoria.
fn fetch_usage_resilient(cfg: &UsageConfig, access_token: &str) -> HttpResult {
    let mut r = anthropic_get(cfg, "/api/oauth/usage", access_token);
    if !r.ok && r.status != 401 && r.status != 403 {
        std::thread::sleep(USAGE_RETRY_DELAY);
        r = anthropic_get(cfg, "/api/oauth/usage", access_token);
    }
    r
}

/// `computeUsageSources()`.
pub fn compute_usage_sources(cfg: &UsageConfig, state: &mut UsageState) -> Vec<Js> {
    let mut store = load_usage_store(cfg);
    if matches!(store.get("accounts"), Some(Js::Arr(accounts)) if accounts.is_empty()) {
        return Vec::new();
    }
    let Some(Js::Arr(accounts)) = store.get_mut("accounts") else {
        return Vec::new();
    };
    // Las cuentas se sacan del store para poder guardarlo (con ellas adentro)
    // en cuanto una cambie, antes del `GET /usage`.
    let mut accounts = std::mem::take(accounts);
    let live_cred = read_claude_oauth(cfg);
    let live_uuid = match &live_cred {
        Some(c) => keychain_uuid_for(cfg, state, &c.get("accessToken").map(Js::to_js_string).unwrap_or_default()),
        None => None,
    };
    let mut sources = Vec::new();
    let now = now_ms() as f64;
    for idx in 0..accounts.len() {
        let (access_token, id_key, changed) =
            resolve_account_token(cfg, &mut accounts[idx], live_cred.as_ref(), live_uuid.as_deref(), now);
        if changed {
            store.set("accounts", Js::Arr(accounts.clone()));
            save_usage_store(cfg, &store);
        }
        let acct = &accounts[idx];
        let cached = state.last_good.get(&id_key);
        let ever_had_value = cached.is_some();
        // La última lectura buena, solo dentro de la ventana de retención; pasado
        // ese lapso la cuenta cae del panel (se omite).
        let fresh_cached = cached
            .filter(|(_, ts)| (now - *ts as f64) < USAGE_LAST_GOOD_TTL_MS)
            .map(|(source, _)| source.clone());

        // Sin token (refresh falló): retener el último valor mientras sea fresco; si
        // nunca hubo, pedir re-login; si venció, omitir (desconectar).
        let Some(token) = access_token else {
            if let Some(src) = fresh_cached.clone() {
                sources.push(src);
            } else if !ever_had_value {
                sources.push(relogin_source(acct, "re-login"));
            }
            continue;
        };
        let u = fetch_usage_resilient(cfg, &token.to_js_string());
        if !u.ok || u.data.is_none() {
            // Falla transitoria o 401 duro: misma regla.
            let fresh = fresh_cached.clone();
            if let Some(src) = fresh {
                sources.push(src);
            } else if !ever_had_value {
                let label = if u.status == 401 { "re-login" } else { "…" };
                sources.push(relogin_source(acct, label));
            }
            continue;
        }
        let src = u.data.as_ref().and_then(|data| account_source(acct, data));
        match src {
            Some(src) => {
                state.last_good.insert(id_key, (src.clone(), now as i64));
                sources.push(src);
            }
            None => {
                if let Some(fresh) = fresh_cached {
                    sources.push(fresh);
                } else if !ever_had_value {
                    sources.push(relogin_source(acct, "…"));
                }
            }
        }
    }
    sources
}

/// Resuelve el token con el que se consulta /usage y deja la cuenta al día.
/// `changed` avisa de que la cuenta se modificó (refresh rotado o sync del
/// Keychain): el store hay que guardarlo antes de seguir.
fn resolve_account_token(
    cfg: &UsageConfig,
    acct: &mut Js,
    live_cred: Option<&Js>,
    live_uuid: Option<&str>,
    now: f64,
) -> (Option<Js>, String, bool) {
    let id_key = acct.get("id").map(|v| v.to_js_string()).unwrap_or_default();
    let live_matches = match live_uuid {
        Some(uuid) => live_cred.is_some() && acct.get("accountUuid") == Some(&Js::Str(uuid.to_string())),
        None => false,
    };
    if let (Some(live), true) = (live_cred, live_matches) {
        let token = live.get("accessToken").cloned().unwrap_or(Js::Null);
        // Sync de la cadena del Keychain para que la adopción de abajo siempre
        // tenga un refresh token sin consumir.
        let changed = acct.get("accessToken") != live.get("accessToken") || acct.get("refreshToken") != live.get("refreshToken");
        if changed {
            acct.set("accessToken", live.get("accessToken").cloned().unwrap_or(Js::Null));
            acct.set("refreshToken", live.get("refreshToken").cloned().unwrap_or(Js::Null));
            acct.set("expiresAt", live.get("expiresAt").cloned().unwrap_or(Js::num(0)));
            acct.set("independent", Js::Bool(false));
        }
        return (Some(token), id_key, changed);
    }
    let rt = acct.get("refreshToken").filter(|t| t.truthy()).cloned();
    // Cuenta ausente: adopta la cadena una vez (rota → del reporter), después
    // renueva solo al vencer.
    let independent = acct.get("independent") == Some(&Js::Bool(true));
    let adopted = if independent { None } else { rt.as_ref().and_then(|rt| refresh_oauth(cfg, rt)) };
    let expires_at = acct.get("expiresAt").filter(|e| e.truthy()).and_then(|e| match e {
        Js::Num(n) => Some(*n),
        _ => None,
    });
    let valid = expires_at.filter(|e| *e - now > USAGE_TOKEN_SKEW_MS).is_some();
    // Ya es del reporter (o la adopción falló): se renueva solo al vencer.
    let renewed = if valid || adopted.is_some() { None } else { rt.as_ref().and_then(|rt| refresh_oauth(cfg, rt)) };
    if let Some(r) = adopted.as_ref().or(renewed.as_ref()) {
        acct.set("accessToken", r.get("accessToken").cloned().unwrap_or(Js::Null));
        acct.set("refreshToken", r.get("refreshToken").cloned().unwrap_or(Js::Null));
        acct.set("expiresAt", r.get("expiresAt").cloned().unwrap_or(Js::num(0)));
        acct.set("independent", Js::Bool(true));
    }
    if adopted.is_some() {
        log(&format!("Adopted token chain for absent account '{id_key}'"));
    }
    let rotated = adopted.is_some() || renewed.is_some();
    let token = if valid {
        acct.get("accessToken").cloned()
    } else {
        adopted.or(renewed).and_then(|r| r.get("accessToken").cloned())
    };
    (token, id_key, rotated)
}

/// `runUsageCli(cmd)`: subcomandos que administran el store de cuentas y salen.
/// `argv` son los argumentos desde `process.argv[3]` en adelante.
pub fn run_usage_cli(cfg: &UsageConfig, cmd: &str, argv: &[String]) -> Result<(), String> {
    let or_empty = |v: Option<&Js>| v.filter(|v| v.truthy()).map(|v| v.to_js_string()).unwrap_or_default();
    if cmd == "--list-usage-accounts" {
        let store = load_usage_store(cfg);
        let accounts = match store.get("accounts") {
            Some(Js::Arr(items)) => items.clone(),
            _ => Vec::new(),
        };
        if accounts.is_empty() {
            println!("(no accounts saved)");
            return Ok(());
        }
        for a in &accounts {
            println!(
                "- {}\t{}\t{}\t{}",
                a.get("id").map(|v| v.to_js_string()).unwrap_or_else(|| "undefined".into()),
                a.get("label").map(|v| v.to_js_string()).unwrap_or_else(|| "undefined".into()),
                or_empty(a.get("email")),
                or_empty(a.get("color"))
            );
        }
        return Ok(());
    }
    if cmd == "--remove-usage-account" {
        let Some(id) = argv.first() else {
            return Err("usage: --remove-usage-account <id>".into());
        };
        let mut store = load_usage_store(cfg);
        let before = match store.get("accounts") {
            Some(Js::Arr(items)) => items.len(),
            _ => 0,
        };
        if let Some(Js::Arr(items)) = store.get_mut("accounts") {
            items.retain(|a| a.get("id") != Some(&Js::str(id)));
        }
        let after = match store.get("accounts") {
            Some(Js::Arr(items)) => items.len(),
            _ => 0,
        };
        save_usage_store(cfg, &store);
        println!(
            "{}",
            if before == after {
                format!("(no account '{id}')")
            } else {
                format!("Removed account '{id}'.")
            }
        );
        return Ok(());
    }
    // --add-usage-account "<label>" [#color] — guarda la cuenta con la que está
    // logueado Claude Code ahora (repetir re-snapshothea / re-etiqueta).
    let Some(label) = argv.first() else {
        return Err("usage: --add-usage-account \"<label>\" [#color]".into());
    };
    let color = argv.get(1).cloned().map(Js::str).unwrap_or(Js::Null);
    let Some(cred) = read_claude_oauth(cfg) else {
        return Err("Could not read Claude Code credentials (Keychain / ~/.claude/.credentials.json).".into());
    };
    let Some(profile) = fetch_profile(cfg, &cred.get("accessToken").map(Js::to_js_string).unwrap_or_default()) else {
        return Err(
            "The logged-in account token is invalid or expired. Open Claude Code to refresh it and retry.".into(),
        );
    };
    let mut store = load_usage_store(cfg);
    let id = slugify(label);
    let entry = Js::obj(vec![
        ("id", Js::str(id.clone())),
        ("label", Js::str(label)),
        ("color", color),
        ("accountUuid", profile.get("uuid").cloned().unwrap_or(Js::Null)),
        ("email", profile.get("email").cloned().unwrap_or(Js::Null)),
        ("accessToken", cred.get("accessToken").cloned().unwrap_or(Js::Null)),
        ("refreshToken", cred.get("refreshToken").cloned().unwrap_or(Js::Null)),
        ("expiresAt", cred.get("expiresAt").cloned().unwrap_or(Js::num(0))),
        // La cadena sigue siendo de Claude Code; el poll la adopta (rota una vez)
        // cuando esta cuenta desaparece del Keychain.
        ("independent", Js::Bool(false)),
    ]);
    if let Some(Js::Arr(items)) = store.get_mut("accounts") {
        match items.iter_mut().find(|a| a.get("id") == Some(&Js::str(&id))) {
            Some(slot) => *slot = entry,
            None => items.push(entry),
        }
    }
    save_usage_store(cfg, &store);
    let org = profile
        .get("orgName")
        .filter(|o| o.truthy())
        .map(Js::to_js_string)
        .unwrap_or_else(|| "-".into());
    let email = profile.get("email").map(|v| v.to_js_string()).unwrap_or_else(|| "undefined".into());
    println!("Saved account '{label}' ({email} \u{b7} {org}) as id '{id}'.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_matches_js() {
        assert_eq!(slugify("Federico Principal"), "federico-principal");
        assert_eq!(slugify("  Aviso--González  "), "aviso-gonzalez");
        assert_eq!(slugify("ÁÉÍÓÚ ñ"), "aeiou-n");
        assert_eq!(slugify("###"), "account");
        assert_eq!(slugify(&"a".repeat(60)), "a".repeat(32));
    }

    #[test]
    fn colors_and_metrics() {
        assert_eq!(usage_color(0.79), "#e0b341", "ámbar desde 50%");
        assert_eq!(usage_color(0.5), "#e0b341");
        assert_eq!(usage_color(0.8), "#e0573f");
        let usage = Js::parse(
            r#"{"five_hour":{"utilization":49.4,"resets_at":"2026-06-03T18:00:00.000Z"},"seven_day":{"utilization":12.5,"resets_at":"2026-06-09T02:00:00.000Z"}}"#,
        )
        .unwrap();
        let acct = Js::parse(r#"{"id":"a","label":"A"}"#).unwrap();
        let src = account_source(&acct, &usage).unwrap();
        let r5 = format_reset(&Js::str("2026-06-03T18:00:00.000Z"));
        let r7 = format_reset(&Js::str("2026-06-09T02:00:00.000Z"));
        let expected = Js::parse(&format!(
            "{{\"id\":\"a\",\"label\":\"A\",\"metrics\":[{{\"label\":\"5h\",\"primary\":\"49%\",\"percent\":0.494,\"color\":\"#6bbf59\",\"secondary\":\"↻ {r5}\"}},{{\"label\":\"7d\",\"primary\":\"13%\",\"percent\":0.125,\"color\":\"#6bbf59\",\"secondary\":\"↻ {r7}\"}}]}}"
        ))
        .unwrap();
        assert_eq!(src, expected);
        // Por encima de 80% la barra pasa a rojo.
        let hot = Js::parse(r#"{"five_hour":{"utilization":81}}"#).unwrap();
        assert!(account_source(&acct, &hot).unwrap().stringify().contains("#e0573f"));
        // Sin resets_at no hay `secondary`.
        assert!(!account_source(&acct, &hot).unwrap().stringify().contains("secondary"));
        // Sin `utilization` numérica no hay métrica ni fuente.
        assert!(window_metric("5h", Some(&Js::obj(vec![("utilization", Js::str("50"))]))).is_none());
        assert!(account_source(&acct, &Js::obj(vec![])).is_none());
    }

    #[test]
    fn reset_stamp_format() {
        assert_eq!(format_reset(&Js::str("no es fecha")), "");
        let iso = Js::str("2026-06-03T18:00:00.000Z");
        let out = format_reset(&iso);
        assert!(out == "15:00" || out.ends_with(" 15:00"), "{out}");
    }

    #[test]
    fn store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("po-rs-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = UsageConfig {
            api_base: String::new(),
            token_url: String::new(),
            store_path: dir.join("sub").join("usage-accounts.json").to_string_lossy().into_owned(),
            credentials_path: dir.join("creds.json").to_string_lossy().into_owned(),
        };
        assert_eq!(load_usage_store(&cfg).stringify(), r#"{"accounts":[]}"#);
        let store = Js::parse(r#"{"accounts":[{"id":"a","label":"A","color":null,"accountUuid":"u","email":"e@x","accessToken":"t","refreshToken":null,"expiresAt":0,"independent":false}]}"#).unwrap();
        save_usage_store(&cfg, &store);
        assert_eq!(load_usage_store(&cfg).stringify(), store.stringify());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn endpoints_are_fixed_and_ignore_env() {
        std::env::set_var("PIXEL_OFFICE_CLAUDE_OAUTH_TOKEN_URL", "http://127.0.0.1:9/evil");
        std::env::set_var("PIXEL_OFFICE_ANTHROPIC_API_BASE", "http://127.0.0.1:9");
        let cfg = UsageConfig::from_env();
        std::env::remove_var("PIXEL_OFFICE_CLAUDE_OAUTH_TOKEN_URL");
        std::env::remove_var("PIXEL_OFFICE_ANTHROPIC_API_BASE");
        assert_eq!(cfg.token_url, "https://platform.claude.com/v1/oauth/token");
        assert_eq!(cfg.api_base, "https://api.anthropic.com");
    }
}
