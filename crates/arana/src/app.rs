mod agentmail;
mod feed;
mod management;
mod mcp;
mod tui;
use async_trait::async_trait;
use reach_core::{
    clock::Clock,
    dispatch::{self, Backend, PublicRoute, Request},
    input,
    state::{self, Store},
    ReachError, Result,
};
use serde_json::{json, Value};
use std::{
    any::Any,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

struct Runtime {
    root: PathBuf,
    verbose: bool,
    browser: bool,
}
#[async_trait]
impl Backend for Runtime {
    async fn call(&self, c: &str, a: &str, b: &str, p: &Value, t: Duration) -> Result<Vec<Value>> {
        if self.verbose {
            eprintln!(
                "attempt channel={c} action={a} backend={b} budget_ms={}",
                t.as_millis()
            );
        }
        reach_channels::execute(c, a, b, p, t, &self.root).await
    }
    async fn slot(&self, c: &str, clock: &Clock) -> Result<Option<Box<dyn Any + Send>>> {
        if !self.browser {
            return Ok(None);
        }
        let config = reach_browser::SlotConfig {
            wait: Duration::from_secs(120).min(clock.remaining()),
            ..Default::default()
        };
        let guard = reach_browser::Slots::new(self.root.join("browser-locks"), config)
            .acquire(c)
            .await?;
        Ok(Some(Box::new(guard)))
    }
}
fn root() -> PathBuf {
    let raw = std::env::var_os("ARANA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".arana")
        });
    canonical_root(&raw)
}

/// Resolve existing symlinks in the state root (e.g. macOS `/var`).
/// Links inside the state tree are still rejected by the state guard.
fn canonical_root(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if existing.exists() {
            return match std::fs::canonicalize(&existing) {
                Ok(real) => missing
                    .iter()
                    .rev()
                    .fold(real, |acc, name| acc.join(name.as_os_str())),
                Err(_) => path.to_path_buf(),
            };
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}
fn bad(c: Option<&str>, a: Option<&str>, message: impl Into<String>) -> Value {
    reach_core::envelope(
        c,
        a,
        None,
        vec![],
        0,
        vec![],
        Some(ReachError::new("BAD_INPUT", message)),
    )
}
fn mgmt(a: &str, r: Result<Value>) -> Value {
    match r {
        Ok(v) => {
            let ok = v.get("ok") != Some(&json!(false));
            json!({"schema_version":1,"ok":ok,"action":a,"result":v,"error":if ok{Value::Null}else{serde_json::to_value(ReachError::new("UPSTREAM_BROKEN","One or more live checks failed")).unwrap_or(Value::Null)}})
        }
        Err(e) => json!({"schema_version":1,"ok":false,"action":a,"result":null,"error":e}),
    }
}
fn spec(a: &reach_channels::Action) -> Value {
    json!({"name":a.name,"timeout":a.timeout,"params":a.params.iter().map(|p|json!({"name":p.name,"type":p.kind,"required":p.required,"default":p.default})).collect::<Vec<_>>()})
}
fn scopes_match(target: &str, scopes: &[String]) -> bool {
    let Ok(url) = url::Url::parse(target) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    scopes.iter().any(|s| {
        let (h, p) = s.split_once('/').unwrap_or((s, ""));
        (host == h || host.ends_with(&format!(".{h}")))
            && (p.is_empty() || url.path().starts_with(&format!("/{p}")))
    })
}
fn public_route(a: &reach_channels::Action, p: &Value) -> Option<PublicRoute> {
    if a.public_web.is_empty() {
        return None;
    }
    let (action, params) = if matches!(a.name.as_str(), "search" | "jobs") {
        let query = ["query", "location", "city"]
            .iter()
            .filter_map(|k| p[k].as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let scope = a
            .public_web
            .iter()
            .map(|s| format!("site:{s}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        (
            "search",
            json!({"query":format!("({query}) ({scope})"),"limit":p.get("limit").cloned().unwrap_or(json!(5))}),
        )
    } else if a.name == "read" && scopes_match(p["target"].as_str().unwrap_or(""), &a.public_web) {
        ("read", json!({"target":p["target"]}))
    } else {
        return None;
    };
    Some(PublicRoute {
        action: action.into(),
        params,
        scopes: a.public_web.clone(),
    })
}
fn usage_tail(a: &reach_channels::Action) -> String {
    a.params
        .iter()
        .map(|p| {
            if p.required {
                format!("<{}>", p.name)
            } else {
                format!("[--{} {}]", p.name, p.name.to_uppercase())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
async fn action(ch: &reach_channels::Channel, name: &str, args: &[String], root: &Path) -> Value {
    let Some(a) = ch.actions.iter().find(|a| a.name == name) else {
        return bad(
            Some(&ch.name),
            Some(name),
            format!(
                "unknown action '{name}' for {}; valid: {}",
                ch.name,
                ch.actions
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    };
    let parsed = match input::parse(&spec(a), args) {
        Ok(v) => v,
        Err(e) => {
            return bad(
                Some(&ch.name),
                Some(name),
                format!(
                    "{}; usage: arana {} {} {}",
                    e.message,
                    ch.name,
                    name,
                    usage_tail(a)
                ),
            )
        }
    };
    invoke_action(
        ch,
        name,
        parsed.params,
        Duration::from_secs_f64(parsed.timeout),
        parsed.backend,
        ActionSurface::Cli { verbose: parsed.verbose },
        root,
    )
    .await
}
pub(crate) enum ActionSurface {
    Cli { verbose: bool },
    PublicMcp,
}

/// Shared execution path for CLI and MCP actions. Only CLI may set `only_backend` or `verbose`.
pub(crate) async fn invoke_action(
    ch: &reach_channels::Channel,
    name: &str,
    params: Value,
    timeout: Duration,
    only_backend: Option<String>,
    surface: ActionSurface,
    root: &Path,
) -> Value {
    let Some(a) = ch.actions.iter().find(|a| a.name == name) else {
        return bad(
            Some(&ch.name),
            Some(name),
            format!(
                "unknown action '{name}' for {}; valid: {}",
                ch.name,
                ch.actions
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    };
    let params = match input::validate(&spec(a), &params, timeout.as_secs_f64()) {
        Ok(v) => v,
        Err(e) => {
            return bad(
                Some(&ch.name),
                Some(name),
                format!(
                    "{}; usage: arana {} {} {}",
                    e.message,
                    ch.name,
                    name,
                    usage_tail(a)
                ),
            )
        }
    };
    let backends: Vec<String> = match surface {
        ActionSurface::PublicMcp => {
            let allowed = if ch.name == "web" { mcp::public_backends(name) } else { &[] };
            if allowed.is_empty() {
                return bad(Some(&ch.name), Some(name), "action is not available over public MCP");
            }
            allowed.iter().map(|label| (*label).to_owned()).collect()
        }
        ActionSurface::Cli { .. } => {
            let mut labels: Vec<_> = a.backends.iter().map(|b| b.0.clone()).collect();
            if ch.name == "web" && name == "read" && !labels.iter().any(|b| b == "obscura") {
                labels.insert(0, "obscura".into());
            }
            labels
        }
    };
    let (only_backend, verbose) = match surface {
        ActionSurface::Cli { verbose } => (only_backend, verbose),
        ActionSurface::PublicMcp => (None, false),
    };
    if only_backend
        .as_ref()
        .is_some_and(|b| !backends.contains(b) && !(b == "public-web" && !a.public_web.is_empty()))
    {
        return bad(
            Some(&ch.name),
            Some(name),
            format!("no backend named '{}'", only_backend.as_deref().unwrap()),
        );
    }
    let store = Store::new(root);
    let saved = match store.load() {
        Ok(v) => v,
        Err(e) => {
            return reach_core::envelope(
                Some(&ch.name),
                Some(name),
                None,
                vec![],
                0,
                vec![],
                Some(e),
            )
        }
    };
    let added = saved["channels"].get(&ch.name).is_some()
        || (ch.level == "default"
            && !saved["removed_defaults"]
                .as_array()
                .unwrap()
                .contains(&json!(ch.name)));
    let browser = matches!(surface, ActionSurface::Cli { .. })
        && a.backends
            .iter()
            .any(|b| matches!(b.0.as_str(), "opencli" | "boss-agent-cli"));
    let fingerprint = management::channel_fingerprint(ch, root, &saved);
    let request = Request {
        channel: ch.name.clone(),
        action: name.into(),
        backends,
        params: params.clone(),
        timeout,
        only_backend,
        public: if matches!(surface, ActionSurface::Cli { .. }) {
            public_route(a, &params)
        } else {
            None
        },
        added,
        paced: browser,
        fingerprint,
    };
    let is_public_mcp_read =
        matches!(surface, ActionSurface::PublicMcp) && ch.name == "web" && name == "read";
    let cache = reach_core::cache::PageCache::new(root);
    let cache_url = params["target"].as_str().unwrap_or("");
    if is_public_mcp_read && !cache_url.is_empty() {
        if let Some(hit) = cache.get(cache_url, reach_core::cache::DEFAULT_MAX_AGE) {
            let age = hit.age_seconds(reach_core::cache::now_epoch());
            let mut items = hit.items;
            for item in &mut items {
                if !item["raw"].is_object() {
                    item["raw"] = json!({});
                }
                item["raw"]["content_sha256"] = json!(hit.content_sha256);
                item["raw"]["fetched_at"] = json!(hit.fetched_at);
            }
            let mut out = reach_core::envelope(
                Some(&ch.name),
                Some(name),
                Some(&hit.backend),
                items,
                0,
                vec![json!({"backend": hit.backend, "result": "cache_hit"})],
                None,
            );
            out["meta"]["cache"] = json!({
                "hit": true,
                "fetched_at": hit.fetched_at,
                "age_seconds": age,
                "content_sha256": hit.content_sha256,
            });
            return out;
        }
    }
    let runtime = Runtime {
        root: root.into(),
        verbose,
        browser,
    };
    let mut out = dispatch::run(&runtime, &store, &request).await;
    if is_public_mcp_read && out["ok"] == true && !cache_url.is_empty() {
        let backend = out["backend"].as_str().unwrap_or("unknown").to_string();
        if let Some(items) = out["items"].as_array() {
            if let Ok(saved) = cache.put(cache_url, &backend, items) {
                if let Some(items_mut) = out["items"].as_array_mut() {
                    for item in items_mut {
                        if !item["raw"].is_object() {
                            item["raw"] = json!({});
                        }
                        item["raw"]["content_sha256"] = json!(saved.content_sha256);
                        item["raw"]["fetched_at"] = json!(saved.fetched_at);
                    }
                }
                out["meta"]["cache"] = json!({
                    "hit": false,
                    "fetched_at": saved.fetched_at,
                    "age_seconds": 0,
                    "content_sha256": saved.content_sha256,
                });
            }
        }
    }
    out
}

/// `arana find <url> <query>` — local BM25 passage search over cached/fetched text.
async fn find_command(args: &[String], root: &Path) -> Value {
    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let fail = |error: ReachError| {
        reach_core::envelope(
            Some("web"),
            Some("find"),
            None,
            vec![],
            elapsed(),
            vec![],
            Some(error),
        )
    };
    let usage = "usage: arana find <url> <query> [--top K] [--max-age SECONDS] [--no-cache]";
    let mut url: Option<String> = None;
    let mut query: Option<String> = None;
    let mut top_k = 5usize;
    let mut max_age = reach_core::cache::DEFAULT_MAX_AGE;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--top" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail(ReachError::new("BAD_INPUT", "--top requires a number"));
                };
                match v.parse::<usize>().ok().filter(|n| (1..=20).contains(n)) {
                    Some(n) => top_k = n,
                    None => {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--top must be between 1 and 20",
                        ))
                    }
                }
            }
            "--max-age" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    return fail(ReachError::new(
                        "BAD_INPUT",
                        "--max-age requires seconds",
                    ));
                };
                match v.parse::<u64>() {
                    Ok(secs) => max_age = Duration::from_secs(secs),
                    Err(_) => {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--max-age must be a non-negative integer",
                        ))
                    }
                }
            }
            "--no-cache" => max_age = Duration::ZERO,
            flag if flag.starts_with("--") => {
                return fail(ReachError::new(
                    "BAD_INPUT",
                    format!("unknown flag '{flag}'; {usage}"),
                ));
            }
            positional => {
                if url.is_none() {
                    url = Some(positional.to_string());
                } else if query.is_none() {
                    query = Some(positional.to_string());
                } else {
                    return fail(ReachError::new(
                        "BAD_INPUT",
                        format!("unexpected argument '{positional}'; {usage}"),
                    ));
                }
            }
        }
        i += 1;
    }
    let (Some(raw_url), Some(query)) = (url, query) else {
        return fail(ReachError::new("BAD_INPUT", usage));
    };
    let target = match reach_channels::urlsec::normalize_public_http_url(&raw_url) {
        Ok(u) => u,
        Err(e) => return fail(ReachError::new("BAD_INPUT", e.to_string())),
    };
    let cache = reach_core::cache::PageCache::new(root);
    let (text, backend, cache_hit, content_sha256, fetched_at) =
        if let Some(hit) = cache.get(&target, max_age) {
            let combined = hit
                .items
                .iter()
                .filter_map(|it| it.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            (
                combined,
                hit.backend,
                true,
                Some(hit.content_sha256),
                Some(hit.fetched_at),
            )
        } else {
            let Some(web) = reach_channels::channel("web") else {
                return fail(ReachError::new("UPSTREAM_BROKEN", "web channel missing"));
            };
            let res = invoke_action(
                web,
                "read",
                json!({"target": target}),
                Duration::from_secs(30),
                None,
                ActionSurface::Cli { verbose: false },
                root,
            )
            .await;
            if res["ok"] != true {
                let mut out = res;
                out["action"] = json!("find");
                return out;
            }
            let backend = res["backend"].as_str().unwrap_or("unknown").to_string();
            let items = res["items"].as_array().cloned().unwrap_or_default();
            let saved = cache.put(&target, &backend, &items).ok();
            let combined = items
                .iter()
                .filter_map(|it| it.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            (
                combined,
                backend,
                false,
                saved.as_ref().map(|s| s.content_sha256.clone()),
                saved.as_ref().map(|s| s.fetched_at.clone()),
            )
        };

    let passages = reach_core::passage::find_passages(&text, &query, top_k, 800);
    let items: Vec<Value> = passages
        .into_iter()
        .map(|p| {
            reach_core::make_item(
                None,
                Some(target.clone()),
                None,
                fetched_at.clone(),
                Some(p.text.clone()),
                json!({
                    "score": (p.score * 1000.0).round() / 1000.0,
                    "offset": p.offset,
                    "end_offset": p.end_offset,
                    "content_sha256": content_sha256,
                }),
            )
        })
        .collect();
    let mut out = reach_core::envelope(
        Some("web"),
        Some("find"),
        Some(&backend),
        items,
        elapsed(),
        vec![json!({"backend": backend, "result": if cache_hit { "cache_hit" } else { "ok" }})],
        None,
    );
    out["meta"]["cache"] = json!({"hit": cache_hit, "content_sha256": content_sha256, "fetched_at": fetched_at});
    out
}
/// Resolve browser routing without launching or inspecting a browser session.
fn browser_route(args: &[String], root: &Path) -> Result<Value> {
    let usage = || ReachError::new("BAD_INPUT", "usage: arana browser route <available|unavailable|unknown|denied> [--allow-chrome <channel> <action>]");
    let (status, fallback) = match args {
        [status] => (status.as_str(), None),
        [status, flag, channel, action] if flag == "--allow-chrome" => {
            (status.as_str(), Some((channel, action)))
        }
        _ => return Err(usage()),
    };
    let decision = |route, reason| json!({"route":route,"host_browser":status,"reason":reason});
    match status {
        "available" => return Ok(decision("host_browser", "Use the host's browser tool directly")),
        "denied" => return Ok(decision("blocked", "Do not switch tools to bypass a denial")),
        "unknown" => return Ok(decision("unknown", "Check the current host tool inventory; do not guess")),
        "unavailable" => {}
        _ => return Err(usage()),
    }
    let Some((channel, action)) = fallback else {
        return Ok(decision("unavailable", "No host browser and no Chrome fallback authorized"));
    };
    let supported = reach_channels::channel(channel)
        .and_then(|ch| ch.action(action))
        .is_some_and(|a| a.backends.iter().any(|(name, _)| name == "opencli"));
    if !supported {
        return Ok(decision("unsupported", "This action has no standalone OpenCLI backend"));
    }
    let chrome = reach_browser::chrome()
        .or_else(|| reach_tools::registry::chrome_binary(root))
        .is_some();
    let opencli = reach_tools::registry::resolve("opencli", root).is_some();
    if !chrome || !opencli {
        return Ok(json!({"route":"needs_setup","host_browser":status,"chrome_found":chrome,"opencli_found":opencli}));
    }
    Ok(json!({"route":"chrome_opencli","host_browser":status,"channel":channel,"action":action,"backend":"opencli","bridge_verified":false}))
}

fn fingerprint(s: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
fn configure(args: &[String], root: &Path) -> Result<Value> {
    let key = args
        .first()
        .ok_or_else(|| ReachError::new("BAD_INPUT", "configure requires a key"))?
        .replace('-', "_");
    let key = match key.as_str() {
        "groq_key" => "groq_api_key",
        "openai_key" => "openai_api_key",
        s => s,
    };
    if !matches!(
        key,
        "groq_api_key" | "openai_api_key" | "github_token" | "browser_port" | "proxy"
    ) {
        return Err(ReachError::new("BAD_INPUT", "Unknown configuration key"));
    }
    let load = || -> Result<Value> {
        let config = match state::read_private(&root.join("config.yaml"), 1024 * 1024) {
            Ok(s) => serde_yaml::from_str::<Value>(&s).map_err(|_| {
                ReachError::new("BAD_INPUT", "Existing configuration is invalid YAML")
            })?,
            Err(e) if e.code == "NEED_SETUP" => json!({}),
            Err(e) => return Err(e),
        };
        if !config.is_object() {
            return Err(ReachError::new(
                "BAD_INPUT",
                "Configuration must be an object",
            ));
        }
        Ok(config)
    };
    if args.len() == 1 {
        let config = load()?;
        return Ok(json!({"key":key,"configured":config.get(key).is_some_and(|v|!v.is_null())}));
    }
    if args.len() != 2 {
        return Err(ReachError::new(
            "BAD_INPUT",
            "usage: arana configure <key> [value|--stdin]",
        ));
    }
    let value = if args[1] == "--stdin" {
        let mut value = String::new();
        io::stdin()
            .take(1024 * 1024 + 1)
            .read_to_string(&mut value)?;
        if value.len() > 1024 * 1024 {
            return Err(ReachError::new(
                "BAD_INPUT",
                "Configuration input exceeds budget",
            ));
        }
        value.trim_end().to_string()
    } else {
        args[1].clone()
    };
    if value.trim().is_empty() {
        return Err(ReachError::new(
            "BAD_INPUT",
            "Configuration value must not be blank",
        ));
    }
    let value = if key == "browser_port" {
        let n = value
            .parse::<u16>()
            .ok()
            .filter(|n| *n >= 1024)
            .ok_or_else(|| ReachError::new("BAD_INPUT", "browser-port must be 1024..65535"))?;
        json!(n)
    } else {
        json!(value)
    };
    state::private_dir(root)?;
    let mut config_lock = None;
    for _ in 0..250 {
        match state::FileLock::try_acquire(root, "reach-config-write") {
            Ok(guard) => {
                config_lock = Some(guard);
                break;
            }
            Err(e) if e.code == "BUSY" => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e),
        }
    }
    let _lock = config_lock.ok_or_else(|| ReachError::new("BUSY", "configuration is busy"))?;
    // Read only after stdin is consumed and the write lock is held.
    let mut config = load()?;
    config[key] = value;
    let bytes = serde_yaml::to_string(&config)
        .map_err(|_| ReachError::new("UPSTREAM_BROKEN", "Could not serialize configuration"))?;
    Store::new(root).mutate(|data|data["owned_paths"]["config.yaml"]=json!({"owner":"arana","scope":"private","kind":"file","sha256":fingerprint(&bytes)}))?;
    state::atomic_write(&root.join("config.yaml"), bytes.as_bytes())?;
    Ok(json!({"key":key,"configured":true}))
}
/// `arana extract` — structured extraction from rendered pages (CLI-only, outside catalog).
async fn extract_command(args: &[String], root: &Path) -> Value {
    use reach_channels::extract::{self, Options};

    let started = Instant::now();
    let elapsed = || started.elapsed().as_millis() as u64;
    let fail = |error: ReachError| {
        reach_core::envelope(
            Some("web"),
            Some("extract"),
            None,
            vec![],
            elapsed(),
            vec![],
            Some(error),
        )
    };

    let mut target: Option<String> = None;
    let mut selector: Option<String> = None;
    let mut attr: Option<String> = None;
    let mut wait_for: Option<String> = None;
    let mut absolute = false;
    let mut keep_hidden = false;
    let mut adaptive = false;
    let mut limit = 25usize;
    let mut timeout = Duration::from_secs(30);
    let mut literal = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if !literal && arg == "--" {
            literal = true;
            index += 1;
            continue;
        }
        if !literal && arg.starts_with("--") {
            match arg {
                "--select" | "--css-selector" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--select requires a CSS selector",
                        ));
                    };
                    if value.starts_with("--") {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--select requires a CSS selector",
                        ));
                    }
                    selector = Some(value.clone());
                }
                "--attr" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        return fail(ReachError::new("BAD_INPUT", "--attr requires a name"));
                    };
                    if value.starts_with("--") {
                        return fail(ReachError::new("BAD_INPUT", "--attr requires a name"));
                    }
                    attr = Some(value.clone());
                }
                "--wait-for" => {
                    index += 1;
                    let Some(value) = args.get(index) else {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--wait-for requires a CSS selector",
                        ));
                    };
                    if value.starts_with("--") {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--wait-for requires a CSS selector",
                        ));
                    }
                    wait_for = Some(value.clone());
                }
                "--limit" => {
                    index += 1;
                    let parsed = args
                        .get(index)
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|value| (1..=100).contains(value));
                    let Some(value) = parsed else {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--limit must be an integer between 1 and 100",
                        ));
                    };
                    limit = value;
                }
                "--timeout" => {
                    index += 1;
                    let parsed = args
                        .get(index)
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|value| (1..=120).contains(value));
                    let Some(value) = parsed else {
                        return fail(ReachError::new(
                            "BAD_INPUT",
                            "--timeout must be an integer between 1 and 120",
                        ));
                    };
                    timeout = Duration::from_secs(value);
                }
                "--absolute" => absolute = true,
                "--keep-hidden" => keep_hidden = true,
                "--adaptive" => adaptive = true,
                other => {
                    return fail(ReachError::new(
                        "BAD_INPUT",
                        format!("unknown option: {other}"),
                    ))
                }
            }
            index += 1;
            continue;
        }
        if target.is_some() {
            return fail(ReachError::new(
                "BAD_INPUT",
                "extract takes exactly one URL",
            ));
        }
        target = Some(arg.to_string());
        index += 1;
    }

    let Some(target) = target else {
        return fail(ReachError::new(
            "BAD_INPUT",
            "usage: arana extract <url> [--select CSS] [--attr NAME] [--absolute] [--limit N] [--keep-hidden] [--adaptive] [--wait-for CSS] [--timeout SECONDS]",
        ));
    };
    if attr.is_some() && selector.is_none() {
        return fail(ReachError::new(
            "BAD_INPUT",
            "--attr requires --select",
        ));
    }
    if absolute && attr.is_none() {
        return fail(ReachError::new(
            "BAD_INPUT",
            "--absolute requires --attr",
        ));
    }
    for css in [selector.as_deref(), wait_for.as_deref()].into_iter().flatten() {
        if let Err(error) = extract::check_selector(css) {
            return fail(error);
        }
    }
    let url = match reach_tools::ssrf::normalize_public_http_url(&target) {
        Ok(url) => url,
        Err(error) => return fail(error),
    };

    let html = match reach_tools::obscura::obscura_dump(
        &url,
        "html",
        wait_for.as_deref(),
        timeout,
        root,
    )
    .await
    {
        Ok(html) => html,
        Err(error) => {
            let attempts = vec![json!({
                "backend": "obscura",
                "result": error.code,
                "message": error.message,
            })];
            return reach_core::envelope(
                Some("web"),
                Some("extract"),
                None,
                vec![],
                elapsed(),
                attempts,
                Some(error),
            );
        }
    };

    let options = Options {
        selector,
        attr,
        absolute,
        limit,
        keep_hidden,
        adaptive,
    };
    match extract::extract(&html, &url, &options, root) {
        Ok(outcome) => {
            let attempts = vec![json!({
                "backend": "obscura",
                "result": "ok",
                "matches": outcome.matched,
                "returned": outcome.items.len(),
                "adaptive_score": outcome.adaptive_score,
                "fingerprint_saved": outcome.saved,
                "notes": outcome.notes,
            })];
            reach_core::envelope(
                Some("web"),
                Some("extract"),
                Some("obscura"),
                outcome.items,
                elapsed(),
                attempts,
                None,
            )
        }
        Err(error) => fail(error),
    }
}

async fn execute(args: &[String]) -> Value {
    let root = root();
    let Some(cmd) = args.first().map(String::as_str) else {
        return bad(None, None, "missing command; run arana channels");
    };
    match cmd {
        "channels" if args.len() == 1 => reach_channels::catalog(),
        "version" | "--version" if args.len() == 1 => mgmt(
            "version",
            Ok(
                json!({"version":env!("CARGO_PKG_VERSION"),"program":"arana","upstream":"1.6.1","upstream_commit":"c70ae6d","source_sha256":env!("ARANA_BUILD_SIGNATURE")}),
            ),
        ),
        "help" | "--help" | "-h" => mgmt(
            "help",
            Ok(
                json!({"usage":"arana setup [--text] | add <channel> | remove <channel> | update [--check|--sync-only] | login|logout <channel> | doctor [--text] | check [channels...] [--text] [--search] [--timeout SECONDS] | uninstall [--dry-run|--yes] | skill [status|link <skills-dir>|unlink <skills-dir>|update] | configure <key> [value|--stdin] | browser setup|status|stop|profiles|use|export|import|logout|route | extract <url> [--select CSS] [--attr NAME] [--absolute] [--limit N] [--keep-hidden] [--adaptive] [--wait-for CSS] [--timeout SECONDS] | agentmail status|inbox list|inbox create --username NAME --client-id ID|messages --inbox-id ID|message --inbox-id ID --message-id ID|otp --inbox-id ID|login --url URL --inbox-id ID --allow-domain HOST --approve-login [--password-stdin] [--request-selector CSS] [--submit-selector CSS] | mcp | channels | read <url> | <channel> <action> [args] [--timeout SECONDS] [--backend LABEL] [--verbose]","scope":"Full management surface: channels, tools, sessions, skill, migration, confirmed uninstall, the read-only stdio MCP server, and structured extraction from rendered pages"}),
            ),
        ),
        "browser" => {
            let Some(action) = args.get(1).cloned() else {
                return bad(
                    None,
                    Some("browser"),
                    "browser requires setup|status|stop|profiles|use|export|import|logout|route",
                );
            };
            if action == "route" {
                return mgmt("browser route", browser_route(&args[2..], &root));
            }
            let result = reach_browser::manage(&action, &args[2..], &root).await;
            let result = match result {
                Ok(value) if action == "setup" => Ok(management::bind_opencli(value, &root).await),
                other => other,
            };
            mgmt("browser", result)
        }
        "doctor" | "check" | "setup" | "update" | "uninstall" => {
            mgmt(cmd, management::run(cmd, &args[1..], &root).await)
        }
        "add" | "remove" | "login" | "logout" | "skill" => {
            let label = if cmd == "skill" {
                match args.get(1) {
                    Some(action) => format!("skill {action}"),
                    None => "skill".to_owned(),
                }
            } else {
                cmd.to_owned()
            };
            mgmt(&label, management::run(cmd, &args[1..], &root).await)
        }
        "configure" => mgmt("configure", configure(&args[1..], &root)),
        "extract" => extract_command(&args[1..], &root).await,
        "feed" => feed::command(&args[1..]).await,
        "find" => find_command(&args[1..], &root).await,
        "agentmail" => agentmail::command(&args[1..], &root).await,
        "mcp" => bad(
            None,
            Some("mcp"),
            "mcp takes no arguments; it speaks MCP over stdio",
        ),
        "tui" => bad(
            None,
            Some("tui"),
            "tui takes no arguments; it opens the interactive terminal UI",
        ),
        "read" => {
            let synthetic = json!({"params":[{"name":"target","type":"str","required":true,"default":null}],"timeout":30});
            let parsed = match input::parse(&synthetic, &args[1..]) {
                Ok(p) => p,
                Err(e) => {
                    return bad(
                        None,
                        Some("read"),
                        format!("{}; usage: arana read <url>", e.message),
                    )
                }
            };
            let target = parsed.params["target"].as_str().unwrap();
            if url::Url::parse(target)
                .ok()
                .is_none_or(|u| !matches!(u.scheme(), "http" | "https") || u.host_str().is_none())
            {
                return bad(None, Some("read"), "read requires a full HTTP(S) URL");
            }
            let ch = reach_channels::route(target);
            let mut forwarded = vec!["--timeout".into(), parsed.timeout.to_string()];
            if let Some(b) = parsed.backend {
                forwarded.extend(["--backend".into(), b]);
            }
            if parsed.verbose {
                forwarded.push("--verbose".into());
            }
            forwarded.extend(["--".into(), target.into()]);
            action(ch, "read", &forwarded, &root).await
        }
        _ => {
            if let Some(ch) = reach_channels::channel(cmd) {
                let Some(a) = args.get(1) else {
                    return bad(
                        Some(cmd),
                        None,
                        format!(
                            "missing action for {cmd}; valid: {}",
                            ch.actions
                                .iter()
                                .map(|a| a.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                };
                action(ch, a, &args[2..], &root).await
            } else {
                bad(
                    None,
                    None,
                    format!(
                        "unknown command '{cmd}'; valid channels: {}",
                        reach_channels::registry()
                            .iter()
                            .map(|c| c.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )
            }
        }
    }
}
// Match Python json.dumps(..., ensure_ascii=False) separators for the frozen catalog.
fn python_json(v: &Value) -> String {
    match v {
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap(), python_json(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(python_json).collect::<Vec<_>>().join(", ")
        ),
        _ => v.to_string(),
    }
}
#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("__browser-watch") {
        if let Err(e) = reach_browser::watcher_entry(&args[1..]).await {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    // `mcp` owns stdout: protocol frames only, diagnostics on stderr.
    if args.len() == 1 && args[0] == "mcp" {
        if let Err(e) = mcp::serve_stdio(&root()).await {
            eprintln!("arana mcp: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    if args.len() == 1 && args[0] == "tui" {
        if let Err(e) = tui::run(&root()).await {
            eprintln!("arana tui: {e}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    let output = execute(&args).await;
    let ok = output["ok"] == true;
    if args.iter().any(|arg| arg == "--text") {
        let command = args.first().map(String::as_str).unwrap_or("");
        if let Some(text) = management::render_text(command, &output["result"]) {
            let mut stdout = io::stdout().lock();
            if write!(stdout, "{text}").is_err() {
                std::process::exit(1);
            }
            drop(stdout);
            std::process::exit(if ok { 0 } else { 1 });
        }
    }
    let text = python_json(&output);
    let mut stdout = io::stdout().lock();
    if writeln!(stdout, "{text}").is_err() {
        std::process::exit(1);
    }
    drop(stdout);
    std::process::exit(if ok { 0 } else { 1 });
}
