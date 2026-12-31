//! Every app's domains and healthy replicas, kept in memory so a request never
//! waits for the database. The database stays the saved copy: the table is read
//! from it at startup and again after every change.
use anyhow::Result;
use sqlx::{ConnectOptions, SqlitePool};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, RwLock,
    },
    time::Duration,
};

/// How often the database is asked whether anything changed. The question is
/// answered from memory, so it costs next to nothing.
const CHANGE_CHECK: Duration = Duration::from_millis(250);

/// What a request is counted under in Reports.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Site {
    pub process: String,
    pub application: String,
    pub server: String,
    /// Empty when the request didn't use one of the app's domains.
    pub domain: String,
}

pub struct Target {
    pub site: Arc<Site>,
    addresses: Vec<String>,
    /// Kept when the table is read again, so replicas go on taking turns.
    next: Arc<AtomicUsize>,
}
impl Target {
    /// The next healthy replica.
    pub fn address(&self) -> Option<&str> {
        if self.addresses.is_empty() {
            return None;
        }
        let turn = self.next.fetch_add(1, Ordering::Relaxed);
        Some(&self.addresses[turn % self.addresses.len()])
    }
}

#[derive(Clone)]
pub struct Route {
    pub target: Arc<Target>,
    pub site: Arc<Site>,
}

#[derive(Default)]
struct Table {
    processes: HashMap<String, Arc<Target>>,
    domains: HashMap<String, Route>,
    /// Matched by everything below the domain.
    wildcards: HashMap<String, Route>,
}
impl Table {
    /// An exact domain wins, then the most specific wildcard.
    fn find(&self, host: &str) -> Option<&Route> {
        self.domains.get(host).or_else(|| {
            std::iter::successors(host.split_once('.'), |(_, rest)| rest.split_once('.'))
                .find_map(|(_, parent)| self.wildcards.get(parent))
        })
    }
}

#[derive(Clone)]
pub struct Routes {
    db: SqlitePool,
    table: Arc<RwLock<Arc<Table>>>,
    /// One read at a time, so an older one can't replace a newer one.
    reading: Arc<tokio::sync::Mutex<()>>,
}
impl Routes {
    pub fn new(db: SqlitePool) -> Self {
        Self { db, table: Default::default(), reading: Default::default() }
    }

    fn table(&self) -> Arc<Table> {
        self.table.read().unwrap().clone()
    }

    pub fn for_host(&self, host: &str) -> Option<Route> {
        self.table().find(host).cloned()
    }

    /// For a request on a process's own port, whatever domain it names.
    pub fn for_process(&self, process: &str, host: &str) -> Option<Route> {
        let table = self.table();
        let target = table.processes.get(process)?.clone();
        let site = table
            .find(host)
            .filter(|route| route.site.process == process)
            .map_or_else(|| target.site.clone(), |route| route.site.clone());
        Some(Route { target, site })
    }

    /// Reads the table again. Await this before stopping a container, so no new
    /// request is sent to it.
    pub async fn refresh(&self) -> Result<()> {
        let _reading = self.reading.lock().await;
        let mut tx = self.db.begin().await?;
        let processes: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT p.id,a.id,a.server_id FROM processes p JOIN applications a ON a.id=p.application_id WHERE p.kind='http'",
        )
        .fetch_all(&mut *tx)
        .await?;
        let replicas: Vec<(String, String)> = sqlx::query_as(
            "SELECT p.id,r.address FROM replicas r JOIN processes p ON p.id=r.process_id WHERE p.enabled=1 AND r.release_id=p.active_release_id AND r.status='healthy' AND r.address IS NOT NULL ORDER BY r.id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let domains: Vec<(String, bool, String)> =
            sqlx::query_as("SELECT domain,wildcard,COALESCE(process_id,application_id) FROM domains")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;

        let mut addresses: HashMap<String, Vec<String>> = HashMap::new();
        for (process, address) in replicas {
            addresses.entry(process).or_default().push(address);
        }
        let old = self.table();
        let mut new = Table::default();
        for (process, application, server) in processes {
            let target = Target {
                addresses: addresses.remove(&process).unwrap_or_default(),
                next: old.processes.get(&process).map(|t| t.next.clone()).unwrap_or_default(),
                site: Arc::new(Site { process: process.clone(), application, server, domain: String::new() }),
            };
            new.processes.insert(process, Arc::new(target));
        }
        for (domain, wildcard, process) in domains {
            let Some(target) = new.processes.get(&process) else { continue };
            let route = Route {
                site: Arc::new(Site { domain: domain.clone(), ..(*target.site).clone() }),
                target: target.clone(),
            };
            let host = domain.to_lowercase();
            if wildcard {
                new.wildcards.insert(host.clone(), route.clone());
            }
            new.domains.insert(host, route);
        }
        *self.table.write().unwrap() = Arc::new(new);
        Ok(())
    }

    /// Fills the table, then reads it again whenever the database changes, no
    /// matter which part of AppRun changed it.
    pub async fn watch(&self) -> Result<()> {
        // SQLite counts changes made by other connections, so this one is kept
        // out of the pool and never writes.
        let options = self.db.connect_options();
        let mut watcher = options.connect().await?;
        let mut seen: i64 = sqlx::query_scalar("PRAGMA data_version").fetch_one(&mut watcher).await?;
        self.refresh().await?;
        let routes = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(CHANGE_CHECK);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let version = match sqlx::query_scalar("PRAGMA data_version").fetch_one(&mut watcher).await {
                    Ok(version) => version,
                    Err(e) => {
                        tracing::warn!("Route watcher: {}", e);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        if let Ok(fresh) = routes.db.connect_options().connect().await {
                            watcher = fresh;
                        }
                        // A new connection counts from its own start.
                        seen = -1;
                        continue;
                    }
                };
                if version == seen {
                    continue;
                }
                // Until it works, the last known routes keep serving.
                match routes.refresh().await {
                    Ok(()) => seen = version,
                    Err(e) => tracing::warn!("Routes could not be read: {}", e),
                }
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn database(dir: &std::path::Path) -> SqlitePool {
        let db = apprun_db::create_pool(&format!("sqlite://{}/t.db", dir.display())).await.unwrap();
        apprun_db::run_migrations(&db).await.unwrap();
        for sql in [
            "INSERT INTO servers(id,name,host,is_local) VALUES('s','s','localhost',1)",
            "INSERT INTO applications(id,name,server_id) VALUES('a','a','s'),('b','b','s')",
            "INSERT INTO deployments(id,application_id,server_id,status,image_tag) VALUES('old','a','s','rolled_back','x'),('new','a','s','running','x'),('b1','b','s','running','x')",
            "INSERT INTO processes(id,application_id,name,kind,container_port,active_release_id) VALUES('a','a','main','http',80,'old'),('b','b','main','http',80,'b1')",
            "INSERT INTO domains(id,application_id,domain,wildcard) VALUES('1','a','Example.com',1),('2','b','app.example.com',0),('3','b','deep.example.com',1)",
            "INSERT INTO replicas(id,process_id,release_id,container_id,address,status) VALUES('1','a','old','c1','10.0.0.1:80','healthy'),('2','a','old','c2','10.0.0.2:80','healthy'),('3','a','new','c3','10.0.0.3:80','healthy'),('4','b','b1','c4','10.0.0.4:80','unhealthy')",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
        }
        db
    }

    fn process(routes: &Routes, host: &str) -> Option<String> {
        routes.for_host(host).map(|r| r.site.process.clone())
    }

    #[tokio::test]
    async fn finds_apps_by_domain() {
        let dir = tempfile::tempdir().unwrap();
        let routes = Routes::new(database(dir.path()).await);
        routes.refresh().await.unwrap();
        assert_eq!(process(&routes, "example.com").as_deref(), Some("a"));
        assert_eq!(process(&routes, "x.y.example.com").as_deref(), Some("a"));
        assert_eq!(process(&routes, "app.example.com").as_deref(), Some("b"));
        assert_eq!(process(&routes, "x.app.example.com").as_deref(), Some("a"));
        assert_eq!(process(&routes, "x.deep.example.com").as_deref(), Some("b"));
        assert_eq!(process(&routes, "notexample.com"), None);
        assert_eq!(process(&routes, ""), None);

        let own_port = |host| routes.for_process("a", host).unwrap().site.domain.clone();
        assert_eq!(own_port("example.com"), "Example.com");
        assert_eq!(own_port("app.example.com"), "");
        assert_eq!(own_port("localhost"), "");
        assert!(routes.for_process("gone", "example.com").is_none());
    }

    #[tokio::test]
    async fn healthy_replicas_take_turns_across_reads() {
        let dir = tempfile::tempdir().unwrap();
        let routes = Routes::new(database(dir.path()).await);
        let mut seen = vec![];
        for _ in 0..4 {
            routes.refresh().await.unwrap();
            seen.push(routes.for_host("example.com").unwrap().target.address().unwrap().to_owned());
        }
        assert_eq!(seen, ["10.0.0.1:80", "10.0.0.2:80", "10.0.0.1:80", "10.0.0.2:80"]);
        assert!(routes.for_host("app.example.com").unwrap().target.address().is_none());
    }

    #[tokio::test]
    async fn follows_every_change_on_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path()).await;
        let routes = Routes::new(db.clone());
        routes.watch().await.unwrap();
        let settle = || tokio::time::sleep(CHANGE_CHECK * 4);

        sqlx::query("UPDATE processes SET active_release_id='new' WHERE id='a'").execute(&db).await.unwrap();
        settle().await;
        for _ in 0..3 {
            assert_eq!(routes.for_host("example.com").unwrap().target.address(), Some("10.0.0.3:80"));
        }
        sqlx::query("UPDATE processes SET enabled=0 WHERE id='a'").execute(&db).await.unwrap();
        settle().await;
        assert!(routes.for_host("example.com").unwrap().target.address().is_none());
        // Its domains go with it, through the database's own rules.
        sqlx::query("DELETE FROM applications WHERE id='b'").execute(&db).await.unwrap();
        settle().await;
        assert_eq!(process(&routes, "app.example.com").as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn keeps_serving_when_the_database_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path()).await;
        let routes = Routes::new(db.clone());
        routes.refresh().await.unwrap();
        db.close().await;
        assert!(routes.refresh().await.is_err());
        assert!(routes.for_host("example.com").unwrap().target.address().is_some());
    }
}
