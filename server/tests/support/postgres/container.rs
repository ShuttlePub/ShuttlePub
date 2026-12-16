//! The PostgreSQL container `shuttlepub-test-postgres` every test process
//! shares when `SHUTTLEPUB_TEST_DATABASE_URL` is not set.

use std::{
    error::Error,
    process::{Command, Output},
    time::Duration,
};

/// Pinned by digest, so a moving tag cannot change what a green run means.
/// A container of this name running another image is replaced.
const POSTGRES_IMAGE: &str =
    "postgres:17-alpine@sha256:18cfe3ef5e6815560c98237d6216d1e5119702fb0f3894c8785dd58b8bbe5d73";

pub(super) const CONTAINER_NAME: &str = "shuttlepub-test-postgres";

/// How long a process may take to find the container ready, starting it if
/// need be, before its test fails.
const CONTAINER_DEADLINE: Duration = Duration::from_secs(90);

const CONTAINER_POLL: Duration = Duration::from_millis(250);

/// How often the shared container's health check runs once it has started.
/// While it starts, the check runs every [`CONTAINER_POLL`], as often as a
/// process looks at it.
const HEALTH_INTERVAL: Duration = Duration::from_secs(30);

/// The container `CONTAINER_NAME` as Docker reports it.
struct Container {
    id: String,
    status: String,
    image: String,
    /// `None` for a container run without a health check.
    health: Option<String>,
}

/// The URL of the server in the container `CONTAINER_NAME`, once it is ready.
///
/// A container that runs the pinned image is used as it is, and one of it
/// that was created but not started is started. A container that is stopped,
/// of another image, or failing to start is removed by its id and the
/// container started anew. One that runs the pinned image is never removed:
/// other runs may be using it, so one that is not healthy is waited for until
/// the deadline, which reports the state it was left in. Processes that race
/// to start it all try; Docker lets one have the name, and the others wait for
/// that one to be ready. A container is only ever removed by the id it was
/// seen with, so a process never removes the one another process has just
/// started under the same name.
pub(super) async fn shared_container() -> Result<String, Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + CONTAINER_DEADLINE;
    let mut last_seen = String::from("no container");
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "it was not ready within {CONTAINER_DEADLINE:?}; last seen: {last_seen}"
            )
            .into());
        }
        let Some(container) = inspect().await? else {
            run().await?;
            continue;
        };
        last_seen = format!(
            "status {}, health {}",
            container.status,
            container.health.as_deref().unwrap_or("not checked")
        );
        // Another process is removing it; the name is free once that is done.
        if container.status == "removing" {
            tokio::time::sleep(CONTAINER_POLL).await;
            continue;
        }
        if container.image != POSTGRES_IMAGE {
            remove(&container.id).await?;
            continue;
        }
        match (container.status.as_str(), container.health.as_deref()) {
            ("running", Some("healthy")) => return url_of(&container.id).await,
            // Running, not yet healthy, unhealthy, or run without a health
            // check: it is the container other runs use, so it is waited for.
            // The deadline reports what it was left as.
            ("running", _) => {}
            // `docker run` creates the container and then starts it, so this
            // may be one another process is starting, which `docker start`
            // waits for. Docker reports no health before the start.
            ("created", _) => {
                if !start(&container.id).await? {
                    remove(&container.id).await?;
                }
                continue;
            }
            ("exited" | "dead", _) => {
                remove(&container.id).await?;
                continue;
            }
            // Paused or restarting: not stopped, so not removed.
            _ => {}
        }
        tokio::time::sleep(CONTAINER_POLL).await;
    }
}

/// Runs `docker` with `args` off the async runtime.
async fn docker(args: Vec<String>) -> Result<Output, Box<dyn Error>> {
    let output = tokio::task::spawn_blocking(move || Command::new("docker").args(&args).output())
        .await?
        .map_err(|error| format!("docker could not be run: {error}"))?;
    Ok(output)
}

fn failure(what: &str, output: &Output) -> Box<dyn Error> {
    format!(
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into()
}

/// The container `CONTAINER_NAME`, or `None` when there is none.
///
/// `docker inspect` fails the same way, with the same output, for a container
/// that is not there and for a daemon it cannot reach; only its message,
/// which is not a contract, tells them apart. So a failure is looked at again
/// by listing the containers of that name, which succeeds with none listed
/// only when there is none. One listed there was made by another process
/// between the two looks, starting the container at the same time, so it is
/// inspected once more for this process to wait on it; a second failure is a
/// failure.
async fn inspect() -> Result<Option<Container>, Box<dyn Error>> {
    let mut output = docker_inspect().await?;
    if !output.status.success() {
        let listed = docker(vec![
            "container".into(),
            "ls".into(),
            "--all".into(),
            "--quiet".into(),
            "--no-trunc".into(),
            "--filter".into(),
            format!("name=^/{CONTAINER_NAME}$"),
        ])
        .await?;
        if !listed.status.success() {
            return Err(failure("docker inspect", &output));
        }
        if listed.stdout.trim_ascii().is_empty() {
            return Ok(None);
        }
        output = docker_inspect().await?;
        if !output.status.success() {
            return Err(failure("docker inspect", &output));
        }
    }
    let inspected: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let container = &inspected[0];
    let field = |pointer: &str| {
        container
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    Ok(Some(Container {
        id: field("/Id").ok_or("docker inspect reported no container id")?,
        status: field("/State/Status").ok_or("docker inspect reported no container status")?,
        image: field("/Config/Image").ok_or("docker inspect reported no container image")?,
        health: field("/State/Health/Status"),
    }))
}

async fn docker_inspect() -> Result<Output, Box<dyn Error>> {
    docker(vec![
        "inspect".into(),
        "--type".into(),
        "container".into(),
        CONTAINER_NAME.into(),
    ])
    .await
}

/// Starts the container. Losing the name to another process that started it
/// first is not a failure: that process's container is the one to use, and
/// a failed `docker run` is taken for that when a container has the name.
///
/// The health check runs every [`CONTAINER_POLL`] while the container starts,
/// for the processes waiting on it, and every [`HEALTH_INTERVAL`] once it has
/// started, so a container left running between runs is not checked several
/// times a second.
async fn run() -> Result<(), Box<dyn Error>> {
    let args = [
        "run".to_owned(),
        "--detach".to_owned(),
        "--name".to_owned(),
        CONTAINER_NAME.to_owned(),
        "--env".to_owned(),
        "POSTGRES_USER=postgres".to_owned(),
        "--env".to_owned(),
        "POSTGRES_PASSWORD=postgres".to_owned(),
        "--env".to_owned(),
        "POSTGRES_DB=postgres".to_owned(),
        "--publish".to_owned(),
        "127.0.0.1::5432".to_owned(),
        // The official image first runs a temporary server on a unix socket
        // only; TCP readiness is what tells the real server apart.
        "--health-cmd".to_owned(),
        "pg_isready -h localhost -p 5432 -U postgres".to_owned(),
        "--health-start-period".to_owned(),
        format!("{}s", CONTAINER_DEADLINE.as_secs()),
        "--health-start-interval".to_owned(),
        format!("{}ms", CONTAINER_POLL.as_millis()),
        "--health-interval".to_owned(),
        format!("{}s", HEALTH_INTERVAL.as_secs()),
        "--health-timeout".to_owned(),
        "5s".to_owned(),
        "--health-retries".to_owned(),
        "3".to_owned(),
        POSTGRES_IMAGE.to_owned(),
    ];
    let output = docker(args.into()).await?;
    if output.status.success() || inspect().await?.is_some() {
        return Ok(());
    }
    Err(failure("docker run", &output))
}

/// Starts the container `id` if it is not running; whether it runs now.
async fn start(id: &str) -> Result<bool, Box<dyn Error>> {
    let output = docker(vec!["start".into(), id.into()]).await?;
    if !output.status.success() {
        eprintln!("{}", failure("docker start", &output));
    }
    Ok(output.status.success())
}

/// Removes the container `id`; one already gone, or that another process is
/// removing, counts as removed: either way the name is about to be free, and
/// the caller looks at the container again. A failed `docker rm` is taken
/// for one of those when the name, looked at again, is not held by `id` or
/// is held by `id` being removed.
async fn remove(id: &str) -> Result<(), Box<dyn Error>> {
    let output = docker(vec![
        "rm".into(),
        "--force".into(),
        "--volumes".into(),
        id.into(),
    ])
    .await?;
    if output.status.success() {
        return Ok(());
    }
    match inspect().await? {
        None => Ok(()),
        Some(container) if container.id != id || container.status == "removing" => Ok(()),
        Some(_) => Err(failure("docker rm", &output)),
    }
}

async fn url_of(id: &str) -> Result<String, Box<dyn Error>> {
    let output = docker(vec!["port".into(), id.into(), "5432/tcp".into()]).await?;
    if !output.status.success() {
        return Err(failure("docker port", &output));
    }
    let published = String::from_utf8(output.stdout)?;
    let address = published
        .lines()
        .next()
        .ok_or("the container publishes no port for 5432")?;
    Ok(format!("postgres://postgres:postgres@{address}/postgres"))
}
