//! Private, Unix-socket-only Phase 5 service. The worker has no listener.

mod access;
mod api;
mod evidence;
mod history;
mod recovery;

use anyhow::{ensure, Context};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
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
    permits: Semaphore,
    quota_bytes: i64,
}

async fn connect(config: &Config) -> Result<Client, tokio_postgres::Error> {
    let (client, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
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

fn private_dir(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = path.symlink_metadata()?;
    ensure!(
        path.is_absolute() && meta.is_dir() && meta.mode() & 0o077 == 0,
        "use an absolute, private directory (mode 0700)"
    );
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
    let mut client = connect(&db).await.context("connect to private database")?;
    let privileged: bool = client
        .query_one(
            "SELECT rolsuper OR rolbypassrls FROM pg_roles WHERE rolname=current_user",
            &[],
        )
        .await?
        .get(0);
    ensure!(
        !privileged,
        "use a PostgreSQL role without SUPERUSER or BYPASSRLS"
    );
    if matches!(args.action, Action::Init) {
        client
            .batch_execute(include_str!("../../migrations/001.sql"))
            .await?;
        return Ok(());
    }
    let version: i32 = client
        .query_one("SELECT v FROM darc.version", &[])
        .await?
        .get(0);
    ensure!(version == 1, "unsupported control plane schema");
    match args.action {
        Action::Init => unreachable!(),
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
            private_dir(socket.parent().context("missing socket directory")?)?;
            private_dir(&objects)?;
            let listener = tokio::net::UnixListener::bind(&socket)?;
            let service = Arc::new(Service {
                db,
                objects,
                permits: Semaphore::new(8),
                quota_bytes: team_quota_mib * 1024 * 1024,
            });
            drop(client);
            let router = axum::Router::new()
                .fallback(api::handle)
                .with_state(service);
            axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
            std::fs::remove_file(socket)?;
        }
        Action::Work { objects, watch } => {
            private_dir(&objects)?;
            loop {
                let count = history::process_round(&mut client, &objects).await?;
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
