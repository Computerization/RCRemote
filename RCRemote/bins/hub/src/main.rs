use axum::extract::{ConnectInfo, DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::{
    routing::{get, post},
    Json, Router,
};
use rcremote::hub::{SyncReply, SyncRequest, API};
use rcremote::relay;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod admin_console;
mod boot_presence;
mod directory;
mod identity;
mod location;
mod oauth;
mod relay_probes;
mod relay_removals;
mod relay_updates;
mod store;
mod telemetry;

use directory::{AccessRule, Directory, Node, NodeConfig, RelayPolicy, RotateStatus};
use relay_updates::catalog::Catalog;

const USAGE: &str = "rcrhub --config hub.json [--check | --join-code URL | --devices | \
    --revoke DEVICE_ID | --audit | --relay-update NODE VERSION | --relay-updates | \
    --cancel-relay-update NODE]";

#[derive(Deserialize)]
struct Config {
    listen: SocketAddr,
    github_client_id: String,
    database: PathBuf,
    admin_key_file: Option<PathBuf>,
    diagnostics_reader_key_file: Option<PathBuf>,
    operations_reader_key_file: Option<PathBuf>,
    join_key_file: Option<PathBuf>,
    #[serde(default = "directory::enabled")]
    same_account_connections: bool,
    #[serde(default)]
    github_users: HashSet<u64>,
    #[serde(default)]
    admin_github_users: HashSet<u64>,
    #[serde(default)]
    allow_any_github_user: bool,
    #[serde(default)]
    access_rules: Vec<AccessRule>,
    #[serde(default)]
    boot_presence: boot_presence::Registrations,
    identity: Option<identity::Config>,
    max_session_mbps: u32,
    #[serde(default)]
    relay_policy: RelayPolicy,
    egress_location: Option<location::Config>,
    relays: Vec<NodeConfig>,
}

#[derive(Clone)]
struct App {
    directory: Arc<Mutex<Directory>>,
    pending: Arc<Mutex<HashMap<String, oauth::Pending>>>,
    oauth_requests: Arc<tokio::sync::Semaphore>,
    http: reqwest::Client,
    relay_catalog: reqwest::Client,
    github_client_id: String,
    github_users: Arc<HashSet<u64>>,
    admin_github_users: Arc<HashSet<u64>>,
    allow_any_github_user: bool,
    admin_hash: Option<[u8; 32]>,
    diagnostics_reader: Option<[u8; 32]>,
    operations_reader: Option<[u8; 32]>,
    join_hash: Option<[u8; 32]>,
    geoip: Option<Arc<location::GeoIp>>,
}

impl App {
    fn admin_enabled(&self, directory: &Directory) -> bool {
        self.admin_hash.is_some()
            || !self.admin_github_users.is_empty()
            || directory.owner_github_user().is_some()
    }

    fn is_administrator(&self, directory: &Directory, account: u64) -> bool {
        directory.owner_github_user() == Some(account) || self.admin_github_users.contains(&account)
    }

    fn admits(&self, account: u64) -> bool {
        self.allow_any_github_user || self.github_users.contains(&account)
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let path = match args.next().as_deref() {
        Some("--config") => args.next().ok_or("--config 需要配置文件路径")?,
        Some("--version") => {
            println!("rcrhub {}", rcremote::VERSION_STR);
            return Ok(());
        }
        None | Some("--help" | "-h") => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => return Err(format!("用法：{USAGE}")),
    };
    let command = (args.next(), args.next(), args.next());
    if args.next().is_some() {
        return Err(format!("用法：{USAGE}"));
    }
    if command.0.is_none() {
        rcremote::rcu::require_managed_launch()?;
    }
    let path = Path::new(&path);
    let bytes = std::fs::read(path).map_err(|error| format!("无法读取服务端配置 / {error}"))?;
    let config: Config =
        serde_json::from_slice(&bytes).map_err(|error| format!("服务端配置格式无效 / {error}"))?;
    let identity = identity::Settings::new(config.identity.as_ref())?;
    let root = path.parent().unwrap_or_else(|| Path::new("."));
    let join_key = config.join_key_file.as_ref()
        .map(|path| read_key(&root.join(path))).transpose()?;
    let admin_key = config.admin_key_file.as_ref()
        .map(|path| read_key(&root.join(path))).transpose()?;
    let reader = config.diagnostics_reader_key_file.as_ref()
        .map(|path| read_key(&root.join(path))).transpose()?;
    let operations_reader = config.operations_reader_key_file.as_ref()
        .map(|path| read_key(&root.join(path))).transpose()?;
    if let Some(key) = &reader {
        if admin_key.is_none() || [admin_key.as_ref(), join_key.as_ref()].into_iter().flatten()
            .any(|other| other.eq_ignore_ascii_case(key)) {
            return Err("只读诊断需要独立密钥并启用管理员接口".into());
        }
        for relay in &config.relays {
            if read_key(&root.join(&relay.key_file))?.eq_ignore_ascii_case(key) {
                return Err("诊断密钥不能与中继密钥相同".into());
            }
        }
    }
    if let Some(key) = &operations_reader {
        if admin_key.is_none()
            || [admin_key.as_ref(), join_key.as_ref(), reader.as_ref()]
                .into_iter()
                .flatten()
                .any(|other| other.eq_ignore_ascii_case(key))
        {
            return Err("只读运维需要启用管理员接口，且密钥须与管理、组织接入和诊断密钥分开".into());
        }
        for relay in &config.relays {
            if read_key(&root.join(&relay.key_file))?.eq_ignore_ascii_case(key) {
                return Err("运维密钥不能与中继密钥相同".into());
            }
        }
    }
    if let Some(key) = &join_key {
        if admin_key.as_ref().is_some_and(|admin| admin.eq_ignore_ascii_case(key))
            || config.relays.iter().any(|node| {
                read_key(&root.join(&node.key_file)).is_ok_and(|node_key| node_key.eq_ignore_ascii_case(key))
            })
        {
            return Err("组织接入密钥必须与管理和中继密钥分开".into());
        }
    }
    if let (Some("--join-code"), Some(url), None) = (command.0.as_deref(), &command.1, &command.2) {
        println!("{}", rcremote::hub::join_code(url, join_key.as_deref())?);
        return Ok(());
    }
    let database = root.join(&config.database);
    if matches!(
        (command.0.as_deref(), &command.1, &command.2),
        (Some("--check"), None, None)
    ) {
        let revoked = store::Store::read_relay_revocations(&database)
            .map_err(|error| error.to_string())?;
        load_nodes(root, &config, &revoked)?;
        location::GeoIp::load(root, config.egress_location.as_ref())?;
        println!("组织服务配置有效");
        return Ok(());
    }
    let mut store = store::Store::open(&database).map_err(|error| error.to_string())?;
    match (command.0.as_deref(), command.1, command.2) {
        (Some("--devices"), None, None) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&store.devices().map_err(|e| e.to_string())?).unwrap()
            );
            return Ok(());
        }
        (Some("--revoke"), Some(id), None) if relay::valid_secret(&id) => {
            let revoked = store
                .revoke(&id, "device_revoked")
                .map_err(|error| error.to_string())?;
            if !revoked {
                return Err("找不到该设备".into());
            }
            println!("设备接入权限已撤销");
            return Ok(());
        }
        (Some("--audit"), None, None) => {
            for event in store.recent_audit().map_err(|error| error.to_string())? {
                println!("{event}");
            }
            return Ok(());
        }
        (Some("--relay-update"), Some(id), Some(version)) => {
            let revoked = store.relay_revocations().map_err(|error| error.to_string())?;
            let mut nodes = load_nodes(root, &config, &revoked)?;
            Directory::restore_node_overrides(&store, &mut nodes)?;
            let credential = relay_updates::require_opt_in(&nodes, &id)
                .map_err(|(_, message)| message.to_string())?
                .credential_fingerprint();
            let version = Catalog::target_version(&version).map_err(|error| error.message())?;
            store
                .check_relay_update_target(&id, &credential, version)
                .map_err(|error| error.to_string())?;
            let client = relay_updates::catalog::client().map_err(|error| error.to_string())?;
            let catalog = Catalog::fetch(&client, version)
                .await
                .map_err(|error| error.message())?;
            let update = store
                .queue_relay_update(&id, &credential, &catalog)
                .map_err(|error| error.to_string())?;
            println!("{}", serde_json::to_string_pretty(&update).unwrap());
            return Ok(());
        }
        (Some("--relay-updates"), None, None) => {
            let updates = store.relay_updates().map_err(|error| error.to_string())?;
            println!("{}", serde_json::to_string_pretty(&updates).unwrap());
            return Ok(());
        }
        (Some("--cancel-relay-update"), Some(id), None) => {
            let revoked = store.relay_revocations().map_err(|error| error.to_string())?;
            let nodes = load_nodes(root, &config, &revoked)?;
            let credential = relay_updates::find_node(&nodes, &id)
                .ok_or("找不到该中继节点")?
                .credential_fingerprint();
            if !store
                .cancel_relay_update(&id, &credential)
                .map_err(|error| error.to_string())?
            {
                return Err("找不到该节点待执行的更新".into());
            }
            println!("已取消中继更新");
            return Ok(());
        }
        (None, None, None) => {}
        _ => return Err(format!("用法：{USAGE}")),
    }
    let mut lock_path = database.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| error.to_string())?;
    lock.try_lock()
        .map_err(|error| format!("无法锁定组织服务数据库 / {error}"))?;
    let revoked = store.relay_revocations().map_err(|error| error.to_string())?;
    let nodes = load_nodes(root, &config, &revoked)?;
    let admin_hash = admin_key.as_deref().map(store::token_hash);
    let join_hash = join_key.as_deref().map(store::token_hash);
    let geoip = location::GeoIp::load(root, config.egress_location.as_ref())?.map(Arc::new);
    let mut directory = Directory::new(
        store,
        nodes,
        config.access_rules,
        config.same_account_connections,
        config.max_session_mbps * 1000,
        config.relay_policy,
    );
    directory.boot_registrations = config.boot_presence;
    directory.load_relay_overrides()?;
    directory.load_relay_removals().map_err(|error| error.to_string())?;
    directory.load_policy_override()?;
    let app = App {
        directory: Arc::new(Mutex::new(directory)),
        pending: Arc::default(),
        oauth_requests: Arc::new(tokio::sync::Semaphore::new(8)),
        http: reqwest::Client::builder()
            .user_agent("RCRemote-Hub")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|error| error.to_string())?,
        relay_catalog: relay_updates::catalog::client().map_err(|error| error.to_string())?,
        github_client_id: config.github_client_id,
        github_users: Arc::new(config.github_users),
        allow_any_github_user: config.allow_any_github_user,
        admin_github_users: Arc::new(config.admin_github_users),
        admin_hash,
        diagnostics_reader: reader.as_deref().map(store::token_hash),
        operations_reader: operations_reader.as_deref().map(store::token_hash),
        join_hash,
        geoip,
    };
    let identity_routes = identity.routes(&database)?;
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(|error| error.to_string())?;
    relay_probes::start(&app.directory);
    tokio::spawn(refresh_authorizations(app.clone()));
    tokio::spawn(telemetry::expire(app.clone()));
    println!(
        "RCRemote Hub {}  {}",
        rcremote::VERSION_STR,
        listener.local_addr().map_err(|error| error.to_string())?
    );
    axum::serve(
        listener,
        router_with_identity(app, identity_routes)
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
fn router(app: App) -> Router {
    router_with_identity(app, Router::new())
}

fn router_with_identity(app: App, identity: Router<App>) -> Router {
    let api = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/login", post(oauth::begin))
        .route("/login/poll", post(oauth::poll))
        .route("/sync", post(sync).layer(DefaultBodyLimit::max(rcremote::hub::HD_SYNC_BYTES)))
        .route("/direct-candidate", post(directory::exchange_direct_candidate))
        .route("/device/boot-heartbeat", post(boot_presence::heartbeat))
        .route("/device/rotate-token", post(rotate_token))
        .route("/logout", post(logout))
        .route("/device/details", post(device_details))
        .route("/device/remove", post(remove_owned_device))
        .route("/admin/relays", get(relay_status))
        .route("/admin/telemetry", get(telemetry::overview).post(telemetry::change))
        .route("/admin/telemetry/codecs", get(telemetry::codecs))
        .route("/admin/telemetry/logs", get(telemetry::logs))
        .route("/admin/relay-versions", get(relay_updates::versions))
        .route("/relay/update/{node}", post(relay_updates::poll))
        .route("/relay/removal/{node}", post(relay_removals::relay_action))
        .route("/admin/relay-updates", get(relay_updates::list))
        .route(
            "/admin/relay-updates/{node}",
            post(relay_updates::queue).delete(relay_updates::cancel),
        )
        .nest("/admin", admin_console::routes())
        .merge(identity)
        .layer(DefaultBodyLimit::max(16 * 1024));
    Router::new().nest(API, api).with_state(app)
}

fn load_nodes(root: &Path, config: &Config, revoked: &HashSet<[u8; 32]>) -> Result<Vec<Node>, String> {
    if !config.listen.ip().is_loopback() {
        return Err("listen 须绑定环回地址，远程客户端请通过 HTTPS 反向代理接入".into());
    }
    if config.github_client_id.is_empty()
        || !config
            .github_client_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err("github_client_id 须为已启用 Device Flow 的 GitHub OAuth 应用 ID".into());
    }
    if config.github_users.is_empty() && !config.allow_any_github_user {
        return Err("请配置 github_users，或明确开启 allow_any_github_user".into());
    }
    if config
        .admin_github_users
        .iter()
        .any(|id| *id == 0 || i64::try_from(*id).is_err())
    {
        return Err("admin_github_users 须为有效的正整数 GitHub ID".into());
    }
    if !(1..=150).contains(&config.max_session_mbps) {
        return Err("max_session_mbps 须为 1–150".into());
    }
    config.relay_policy.validate(config.max_session_mbps * 1000)?;
    let mut ids = HashSet::new();
    let mut addresses = HashSet::new();
    let mut keys = HashSet::new();
    let mut nodes = Vec::new();
    for relay in &config.relays {
        let id = &relay.public.id;
        let key = read_key(&root.join(&relay.key_file))
            .map_err(|error| format!("节点 {id} / {error}"))?;
        // Leave the old key file alongside its static configuration until the
        // administrator removes that entry. The same ID with a new key can enroll.
        if revoked.contains(&store::relay_revocation(id, &key)) {
            continue;
        }
        if nodes.len() == 32 {
            return Err("当前支持最多 32 个托管中继节点".into());
        }
        if id.is_empty()
            || id.len() > 32
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            || !ids.insert(id)
            || !addresses.insert(&relay.public.address)
            || !(1..=100_000).contains(&relay.capacity)
            || !(1..=100_000).contains(&relay.ingress_mbps)
            || !(1..=100_000).contains(&relay.egress_mbps)
            || relay.public.region.trim().is_empty()
            || relay.public.region.len() > 32
            || relay.public.country.len() != 2
            || !relay
                .public
                .country
                .bytes()
                .all(|byte| byte.is_ascii_uppercase())
            || relay.public.city.trim().is_empty()
            || relay.public.city.len() > 64
        {
            return Err(format!("节点 ID、地区、地址或容量无效 / {id}"));
        }
        let display = &relay.public.display;
        let large_region = display.large_region.trim();
        if [&display.name_zh, &display.name_en, &display.city_en]
            .iter()
            .any(|label| label.chars().count() > 64 || label.chars().any(char::is_control))
            || (!large_region.is_empty()
                && (large_region.len() > 32
                    || large_region.split('-').any(|part| {
                        part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_alphanumeric())
                    })))
        {
            return Err(format!("节点展示名称或大区代码无效 / {id}"));
        }
        relay::validate_address(&relay.public.address)?;
        if let Some(probe_address) = &relay.probe_address {
            relay::validate_address(probe_address)?;
        }
        if !keys.insert(key.clone()) {
            return Err(format!("节点 {id} 需要独立密钥"));
        }
        nodes.push(Node {
            config: relay.clone(),
            root_key: key,
            health: None,
        });
    }
    Ok(nodes)
}

fn read_key(path: &Path) -> Result<String, String> {
    let key = std::fs::read_to_string(path).map_err(|error| format!("无法读取密钥 / {error}"))?;
    if !relay::valid_secret(key.trim()) {
        return Err("密钥格式无效".into());
    }
    Ok(key.trim().into())
}

async fn sync(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(mut request): Json<SyncRequest>,
) -> Result<Json<SyncReply>, axum::response::Response> {
    use axum::response::IntoResponse;
    let token = bearer(&headers).map_err(IntoResponse::into_response)?;
    let egress = app.geoip.as_ref().and_then(|geoip| geoip.locate(peer, &headers));
    if request.region.trim().is_empty() {
        if let Some(location) = &egress {
            request.region = location.relay_region_hint().into();
        }
    }
    let mut reply = {
        let mut directory = app.directory.lock().unwrap();
        let Some(mut reply) = directory
            .sync(token, request, Instant::now(), |account| app.admits(account))
            .map_err(|e| database_error(e).into_response())? else {
                let mut denied = StatusCode::UNAUTHORIZED.into_response();
                if directory.forced_signout(token).unwrap_or(false) {
                    denied.headers_mut().insert("x-rcr-device-removed", header::HeaderValue::from_static("1"));
                }
                return Err(denied);
            };
        // Sync sets github_id from the authenticated device in the store.
        reply.administrator = app.is_administrator(&directory, reply.github_id);
        reply
    };
    reply.supports_direct_candidates = location::observed_public_ipv4(peer, &headers, app.geoip.is_some()).is_some();
    reply.egress_location = egress;
    Ok(Json(reply))
}

async fn device_details(
    State(app): State<App>, headers: HeaderMap, Json(device): Json<rcremote::hub::DeviceSelection>,
) -> Result<Json<rcremote::hub::DeviceDetails>, StatusCode> {
    app.directory.lock().unwrap()
        .manage_device(bearer(&headers)?, &device, false, |account| app.admits(account), Instant::now())
        .map_err(database_error)?.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn remove_owned_device(
    State(app): State<App>, headers: HeaderMap, Json(device): Json<rcremote::hub::DeviceSelection>,
) -> Result<StatusCode, StatusCode> {
    app.directory.lock().unwrap()
        .manage_device(bearer(&headers)?, &device, true, |account| app.admits(account), Instant::now())
        .map_err(database_error)?.map(|_| StatusCode::NO_CONTENT).ok_or(StatusCode::CONFLICT)
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Result<StatusCode, StatusCode> {
    app.directory
        .lock()
        .unwrap()
        .logout(bearer(&headers)?)
        .map_err(database_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotateTokenRequest {
    new_token: String,
}

async fn rotate_token(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<RotateTokenRequest>,
) -> Result<StatusCode, StatusCode> {
    let status = app
        .directory
        .lock()
        .unwrap()
        .rotate_token(bearer(&headers)?, &request.new_token, |account| {
            app.admits(account)
        })
        .map_err(database_error)?;
    match status {
        RotateStatus::Success => Ok(StatusCode::NO_CONTENT),
        RotateStatus::Unauthorized => Err(StatusCode::UNAUTHORIZED),
        RotateStatus::Invalid => Err(StatusCode::BAD_REQUEST),
    }
}

fn database_error(error: rusqlite::Error) -> StatusCode {
    eprintln!("组织服务数据库异常 / {error}");
    StatusCode::SERVICE_UNAVAILABLE
}

async fn relay_status(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<([(header::HeaderName, &'static str); 1], Json<serde_json::Value>), StatusCode> {
    let directory = app.directory.lock().unwrap();
    let operations = match management_reader(&app, &headers, &directory)? {
        ManagementReader::Admin => false,
        ManagementReader::Operations => true,
        ManagementReader::Diagnostics => return Err(StatusCode::UNAUTHORIZED),
    };
    let relays = if operations {
        serde_json::json!(directory.relay_health())
    } else {
        serde_json::json!(directory.node_status())
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"version": rcremote::VERSION_STR, "relays": relays})),
    ))
}

enum ManagementReader {
    Admin,
    Operations,
    Diagnostics,
}

fn management_reader(app: &App, headers: &HeaderMap, directory: &Directory) -> Result<ManagementReader, StatusCode> {
    let token = bearer_value(headers).unwrap_or_default();
    let (role, key, expected) = if let Some(key) = token.strip_prefix("rcr-ops-") {
        (ManagementReader::Operations, key, app.operations_reader)
    } else if let Some(key) = token.strip_prefix("rcr-metrics-") {
        (ManagementReader::Diagnostics, key, app.diagnostics_reader)
    } else {
        require_admin_locked(app, headers, directory)?;
        return Ok(ManagementReader::Admin);
    };
    let expected = expected.ok_or(StatusCode::UNAUTHORIZED)?;
    if !relay::valid_secret(key) || !rcremote::crypto::ct_eq(&expected, &store::token_hash(key)) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(role)
}

fn require_admin(app: &App, headers: &HeaderMap) -> Result<Option<u64>, StatusCode> {
    require_admin_locked(app, headers, &app.directory.lock().unwrap())
}

fn require_admin_locked(
    app: &App,
    headers: &HeaderMap,
    directory: &Directory,
) -> Result<Option<u64>, StatusCode> {
    if !app.admin_enabled(directory) {
        return Err(StatusCode::NOT_FOUND);
    }
    let hash = store::token_hash(bearer(headers)?);
    if app.admin_hash.is_some_and(|expected| rcremote::crypto::ct_eq(&expected, &hash)) {
        return Ok(None);
    }
    let account = directory.store.user(&hash).map_err(database_error)?
        .ok_or(StatusCode::UNAUTHORIZED)?.account;
    if !app.admits(account) || !app.is_administrator(directory, account) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(Some(account))
}

fn admin_audit_actor(account: Option<u64>) -> String {
    account.map_or_else(|| "admin".into(), |id| format!("github:{id}"))
}

fn bearer(headers: &HeaderMap) -> Result<&str, StatusCode> {
    bearer_value(headers)
        .filter(|token| relay::valid_secret(token))
        .ok_or(StatusCode::UNAUTHORIZED)
}

fn bearer_value(headers: &HeaderMap) -> Option<&str> {
    let values = headers.get_all(header::AUTHORIZATION);
    let mut values = values.iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    value.to_str().ok()?.strip_prefix("Bearer ")
}

async fn refresh_authorizations(app: App) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        app.directory
            .lock()
            .unwrap()
            .refresh_authorizations(Instant::now(), |account| app.admits(account));
    }
}
