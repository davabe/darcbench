//! Private, Unix-socket-only Phase 5 service. The worker has no listener.

mod access;
mod api;
mod evidence;
mod history;
mod local;
mod recovery;
mod retention;

use anyhow::{ensure, Context};
use clap::{Parser, Subcommand};
use local::{private_dir, Access};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Semaphore;
use tokio_postgres::{Client, Config, NoTls, Transaction};

#[derive(Parser)]
#[command(version, about = "Private DARCBench history on local PostgreSQL")]
struct Args {
    /// Absolute directory containing the PostgreSQL Unix socket.
    #[arg(long, env = "DARC_PG_SOCKET")]
    pg_socket: PathBuf,
    #[arg(long, env = "DARC_PG_USER", default_value = "darc")]
    user: String,
    #[arg(long, env = "DARC_PG_DATABASE", default_value = "darc")]
    database: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create the schema once, in an empty dedicated database.
    Init,
    /// Upgrade an existing private database in place with old services stopped.
    Migrate,
    /// Create a team and print its owner's only copy of the API key.
    Provision {
        #[arg(long)]
        org: String,
        #[arg(long)]
        team: String,
        #[arg(long)]
        owner: String,
    },
    /// Preview local owner recovery. Re-run with the preview code and a fresh output path.
    RecoverOwner {
        #[arg(long)]
        org: String,
        #[arg(long)]
        team: String,
        #[arg(long)]
        owner: String,
        /// Code from the latest preview for this owner.
        #[arg(long, requires = "output")]
        confirm: Option<String>,
        /// New owner JSON in an existing private directory (absolute path).
        #[arg(long, requires = "confirm")]
        output: Option<PathBuf>,
    },
    /// Listen on a private Unix socket inside a mode 0700 directory.
    Serve {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        objects: PathBuf,
        /// Logical capacity per team, including in-flight bundle reservations.
        #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(i64).range(1..=1048576))]
        team_quota_mib: i64,
    },
    /// Process queued jobs until idle, or keep polling.
    Work {
        #[arg(long)]
        objects: PathBuf,
        #[arg(long)]
        watch: bool,
    },
}

struct Service {
    db: Config,
    objects: PathBuf,
    permits: Arc<Semaphore>,
    quota_bytes: i64,
}

const CONCURRENT_REQUESTS: u32 = 8;
const RETRY_DELAY: Duration = Duration::from_secs(5);

async fn connect(config: &Config, initializing: bool) -> anyhow::Result<Client> {
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    // The API opens a fresh session for each request. Enforce the same
    // restrictions on every session, including the one creating the schema.
    let settings = client
        .query_one(
            "SELECT rolsuper OR rolbypassrls, current_setting('server_encoding')
             FROM pg_catalog.pg_roles WHERE rolname=current_user",
            &[],
        )
        .await?;
    ensure!(
        !settings.try_get::<_, bool>(0)?,
        "use a PostgreSQL role without SUPERUSER or BYPASSRLS"
    );
    ensure!(
        settings.try_get::<_, &str>(1)? == "UTF8",
        "use a UTF-8 PostgreSQL database"
    );
    if !initializing {
        let version: i32 = client
            .query_one("SELECT v FROM darc.version", &[])
            .await?
            .try_get(0)?;
        ensure!(
            version == 2,
            "expected schema 2, stop older services and run darcbench-control migrate"
        );
    }
    Ok(client)
}

async fn migrate(client: &mut Client) -> anyhow::Result<()> {
    let tx = client.transaction().await?;
    tx.batch_execute("LOCK TABLE darc.version IN ACCESS EXCLUSIVE MODE")
        .await?;
    let version: i32 = tx
        .query_one("SELECT v FROM darc.version", &[])
        .await?
        .try_get(0)?;
    match version {
        1 => {
            tx.query_one(
                "SELECT set_config('darc.migration_validator',$1,true)",
                &[&darcbench_report::validate::VALIDATOR_VERSION],
            )
            .await?;
            tx.batch_execute(include_str!("../../migrations/002.sql"))
                .await?;
        }
        2 => {}
        _ => anyhow::bail!("unsupported control plane schema"),
    }
    tx.commit().await?;
    Ok(())
}

async fn scope(tx: &Transaction<'_>, team: i64) -> Result<(), tokio_postgres::Error> {
    tx.query_one(
        "SELECT set_config('darc.team',$1,true)",
        &[&team.to_string()],
    )
    .await?;
    Ok(())
}

async fn audit(
    tx: &Transaction<'_>,
    team: i64,
    actor: Option<i64>,
    event: &str,
    subject: &str,
) -> Result<(), tokio_postgres::Error> {
    tx.execute(
        "INSERT INTO audit(team,actor,event,subject) VALUES ($1,$2,$3,$4)",
        &[&team, &actor, &event, &subject],
    )
    .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    ensure!(
        args.pg_socket.is_absolute(),
        "PostgreSQL requires a local socket directory"
    );
    let mut db = Config::new();
    db.host_path(&args.pg_socket)
        .user(args.user)
        .dbname(args.database)
        .options("-c search_path=pg_catalog,darc -c statement_timeout=10000 -c lock_timeout=3000");
    let initializing = matches!(args.action, Action::Init | Action::Migrate);
    let mut client = connect(&db, initializing)
        .await
        .context("connect to private database")?;
    if matches!(args.action, Action::Init) {
        client
            .batch_execute(include_str!("../../migrations/001.sql"))
            .await?;
    }
    match args.action {
        Action::Init | Action::Migrate => migrate(&mut client).await?,
        Action::Provision { org, team, owner } => {
            let result = provision(&mut client, &org, &team, &owner).await?;
            println!("{result}");
        }
        Action::RecoverOwner {
            org,
            team,
            owner,
            confirm,
            output,
        } => {
            let result = recovery::recover(
                &mut client,
                &org,
                &team,
                &owner,
                confirm.as_deref().zip(output.as_deref()),
            )
            .await?;
            println!("{result}");
        }
        Action::Serve {
            socket,
            objects,
            team_quota_mib,
        } => {
            private_dir(
                socket.parent().context("missing socket directory")?,
                Access::Bind,
            )?;
            private_dir(&objects, Access::Persist)?;
            let mut terminate = signal(SignalKind::terminate())?;
            let mut interrupt = signal(SignalKind::interrupt())?;
            let listener = tokio::net::UnixListener::bind(&socket)?;
            let identity = local::socket_identity(&socket)?;
            let service = Arc::new(Service {
                db,
                objects,
                permits: Arc::new(Semaphore::new(CONCURRENT_REQUESTS as usize)),
                quota_bytes: team_quota_mib * 1024 * 1024,
            });
            drop(client);
            let router = axum::Router::new()
                .fallback(api::handle)
                .with_state(service.clone());
            let result = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    tokio::select! {
                        _ = interrupt.recv() => {},
                        _ = terminate.recv() => {},
                    }
                })
                .await;
            local::remove_socket(&socket, identity)?;
            // A client can leave while its request is being committed.
            let _ = tokio::time::timeout(
                api::REQUEST_LIMIT,
                service.permits.acquire_many(CONCURRENT_REQUESTS),
            )
            .await;
            result?;
        }
        Action::Work { objects, watch } => {
            private_dir(&objects, Access::Search)?;
            loop {
                let round = history::process_round(&mut client, &objects).await;
                if let (true, Err(error)) = (watch, &round) {
                    // A restarted database or a lock held for too long must
                    // not end a long-lived worker. An unfinished job rolled
                    // back and is still queued.
                    eprintln!("worker round failed, will retry ({error:#})");
                    tokio::time::sleep(RETRY_DELAY).await;
                    if let Ok(fresh) = connect(&db, false).await {
                        client = fresh;
                    }
                    continue;
                }
                let count = round?;
                if count == 0 {
                    if !watch {
                        break;
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
    Ok(())
}

async fn provision(
    client: &mut Client,
    org: &str,
    team: &str,
    owner: &str,
) -> anyhow::Result<Value> {
    ensure!(
        [org, team, owner].into_iter().all(access::label),
        "invalid name"
    );
    let tx = client.transaction().await?;
    let org_id: i64 = tx
        .query_one(
            "INSERT INTO organisations(name) VALUES($1)
        ON CONFLICT(name) DO UPDATE SET name=EXCLUDED.name RETURNING id",
            &[&org],
        )
        .await?
        .get(0);
    let team_id: i64 = tx
        .query_one(
            "INSERT INTO teams(org,name) VALUES($1,$2) RETURNING id",
            &[&org_id, &team],
        )
        .await?
        .get(0);
    scope(&tx, team_id).await?;
    let secret = access::secret()?;
    let owner_id: i64 = tx
        .query_one(
            "INSERT INTO principals(team,name,kind,secret_hash)
        VALUES($1,$2,'owner',$3) RETURNING id",
            &[&team_id, &owner, &access::hash(&secret)],
        )
        .await?
        .get(0);
    audit(&tx, team_id, None, "team.created", &owner_id.to_string()).await?;
    tx.commit().await?;
    Ok(json!({"org":org_id,"team":team_id,"id":owner_id,"token":secret}))
}
