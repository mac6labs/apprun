use super::*;
use crate::{app_state::AppState, auth::middleware::auth_middleware};
use apprun_proxy::CaddyClient;
use axum::middleware::from_fn_with_state;

fn config(secret: &str) -> AppConfig {
    let mut config = AppConfig::default();
    config.auth.jwt_secret = secret.into();
    config.docker.socket_path = "/nowhere/docker.sock".into();
    config
}
const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn names(config: &AppConfig, password: Option<&str>) -> Vec<&'static str> {
    environment_problems(config, password).iter().map(|p| p.name).collect()
}

#[test]
fn finds_everything_wrong_at_once() {
    assert!(names(&config(SECRET), Some("long enough")).is_empty());
    assert_eq!(names(&config(""), None), ["APPRUN_JWT_SECRET", "APPRUN_ADMIN_PASSWORD"]);
    assert_eq!(names(&config("change-me-in-production"), Some("short")), ["APPRUN_JWT_SECRET", "APPRUN_ADMIN_PASSWORD"]);
    let mut wrong = config(SECRET);
    wrong.server.public_url = "apprun.example.com".into();
    wrong.gateway.trusted_proxies = "caddy".into();
    wrong.gateway.proxy_mode = "nginx".into();
    wrong.gateway.ingress_port = wrong.server.port;
    assert_eq!(
        names(&wrong, Some("long enough")),
        ["APPRUN_PUBLIC_URL", "APPRUN_TRUSTED_PROXIES", "APPRUN_PROXY_MODE", "APPRUN_INGRESS_PORT"]
    );
}

#[test]
fn compares_the_console_address() {
    let ok = |public, opened| address(public, opened).0;
    assert!(ok("http://localhost:3001", "localhost:3001"));
    assert!(ok("http://localhost:3001", "127.0.0.1:3001"));
    assert!(ok("http://localhost:3001", "[::1]:3001"));
    assert!(!ok("http://localhost:3001", "203.0.113.9:3001"));
    assert!(!ok("http://localhost:3001", "apprun.example.com"));
    // Through a tunnel, for example.
    assert!(ok("https://apprun.example.com", "localhost:3001"));
}

async fn state(db: sqlx::SqlitePool, secret: &str) -> SharedState {
    let caddy = CaddyClient::new("http://127.0.0.1:1", "/dev/null");
    AppState::new(db, None, caddy, config(secret), Default::default())
}

async fn database(dir: &std::path::Path) -> sqlx::SqlitePool {
    let db = apprun_db::create_pool(&format!("sqlite://{}/t.db", dir.display())).await.unwrap();
    apprun_db::run_migrations(&db).await.unwrap();
    crate::routes::auth::initialize(&db, "long enough", false).await.unwrap();
    db
}

#[tokio::test]
async fn notices_a_changed_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = database(dir.path()).await;
    let old = state(db.clone(), SECRET).await;
    assert_eq!(key(&old).await.unwrap(), Key::Unused);

    // Saved before the check existed.
    let saved = crypto::encrypt("x", &old.config.get_secret_key()).unwrap();
    sqlx::query("INSERT INTO credentials(id,name,kind,username,secret_encrypted) VALUES('c','c','git_token','',?)")
        .bind(saved).execute(&db).await.unwrap();
    let new = state(db.clone(), "another secret that is long enough").await;
    assert_eq!(key(&old).await.unwrap(), Key::Matches);
    assert_eq!(key(&new).await.unwrap(), Key::Changed);

    settings(&old).set(DONE, "1").await.unwrap();
    remember_key(&old).await.unwrap();
    load(&old).await.unwrap();
    load(&new).await.unwrap();
    assert!(old.setup.ready());
    assert!(!new.setup.ready());
    accept_key(&new).await.unwrap();
    assert!(new.setup.ready());
}

#[tokio::test]
async fn nothing_works_until_setup_is_finished() {
    let dir = tempfile::tempdir().unwrap();
    let state = state(database(dir.path()).await, SECRET).await;
    load(&state).await.unwrap();
    let app = Router::new()
        .nest("/api/v1", crate::routes::api_router())
        .layer(from_fn_with_state(state.clone(), auth_middleware))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let code = async |path: &str| http.get(format!("{base}{path}")).header("cookie", "apprun_session=t").send().await.unwrap().status().as_u16();

    assert_eq!(code("/setup").await, 401);
    sqlx::query("INSERT INTO sessions(token_hash,expires_at) VALUES(?,?)")
        .bind(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"t"))).bind(i64::MAX)
        .execute(&state.db).await.unwrap();
    for (path, expected) in [("/setup", 200), ("/auth/me", 200), ("/proxy/caddy-daddy", 200), ("/health", 200), ("/applications", 409), ("/settings", 409), ("/setup/", 409)] {
        assert_eq!(code(path).await, expected, "{path}");
    }
    // Docker can't be reached here, so it can't be finished.
    let stuck = finish(&state, "localhost:3001", "later").await.unwrap().unwrap_err();
    assert!(stuck.starts_with("Docker: "), "{stuck}");
    assert!(!state.setup.ready());

    state.setup.set_ready(true);
    assert_eq!(code("/applications").await, 200);
}
