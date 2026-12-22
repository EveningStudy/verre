use std::{path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand};
use verre_core::{
    home::Home,
    registry::Registry,
    server::{self, Server},
    Core,
};
use verre_proto::rpc::{AuthenticateParams, SearchParams, ThreadsListParams};

mod probe;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        open: bool,
        /// Allow device pairing through this HTTPS reverse proxy origin.
        #[arg(long, value_name = "HTTPS_ORIGIN", requires = "port")]
        remote_url: Option<String>,
    },
    /// Print a code that pairs another device with the Verre running on this machine.
    Pair {
        /// Let the device browse this machine's folders, start chats and change settings.
        #[arg(long)]
        manage: bool,
    },
    Agents,
    Probe(probe::Args),
    Threads {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        search: Option<String>,
        #[arg(long)]
        children_of: Option<String>,
        /// Also list automated and internal background sessions.
        #[arg(long)]
        include_internal: bool,
    },
    Links,
    Show {
        thread_id: String,
        #[arg(long)]
        limit: Option<u32>,
        #[arg(long, value_name = "METHOD", num_args = 0..=1)]
        auth: Option<Option<String>>,
    },
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("verre: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    if let Command::Pair { manage } = cli.command {
        let pairing = server::pair(manage).await?;
        if let Some(url) = &pairing.url {
            let address = url.split(['#', '?']).next().unwrap_or(url);
            println!("Address:  {}", address.trim_end_matches('/'));
            println!("Link:     {url}");
        }
        println!("Code:     {}", pairing.code);
        println!("Works once, within 10 minutes.");
        return Ok(());
    }
    let home = Home::discover()?;
    let registry = Registry::from_settings(&home.settings())?;
    let core = Core::new(home, registry);
    let result = match cli.command {
        Command::Serve {
            port,
            open,
            remote_url,
        } => {
            let mut server = Server::bind(core.clone(), port).await?;
            if let Some(origin) = remote_url {
                server.enable_remote_proxy(&origin)?;
            }
            let url = server.local_url();
            println!("{url}");
            if open {
                if let Err(error) = open::that_detached(&url) {
                    eprintln!("Could not open browser: {error}");
                }
            }
            #[cfg(target_os = "linux")]
            return serve_and_update(core, server).await;
            #[cfg(not(target_os = "linux"))]
            {
                server.serve(shutdown()).await?;
                return Ok(());
            }
        }
        Command::Pair { .. } => unreachable!("handled before opening the data folder"),
        Command::Agents => {
            println!("{:<16} {:<12} {:<12} PATH", "AGENT", "STATUS", "VERSION");
            for agent in core.agents(false).await {
                println!(
                    "{:<16} {:<12} {:<12} {}",
                    agent.id,
                    if agent.installed {
                        "installed"
                    } else {
                        "unavailable"
                    },
                    agent.version.as_deref().unwrap_or("-"),
                    agent.path.as_deref().unwrap_or("-")
                );
                if let Some(error) = agent.error {
                    println!("  {error}");
                }
            }
            Ok(())
        }
        Command::Probe(args) => probe::run(&core, args).await,
        Command::Threads {
            agent,
            search,
            children_of,
            include_internal,
        } => list_threads(&core, agent, search, children_of, include_internal).await,
        Command::Links => links(&core).await,
        Command::Show {
            thread_id,
            limit,
            auth,
        } => show_thread(&core, &thread_id, limit, auth).await,
    };
    core.shutdown().await;
    result
}

async fn show_thread(
    core: &std::sync::Arc<Core>,
    id: &str,
    limit: Option<u32>,
    auth: Option<Option<String>>,
) -> Result<()> {
    if auth.is_some() {
        let (agent, _) = id
            .split_once(':')
            .ok_or("Expected a thread id of the form agent:native-id")?;
        let method = match auth.flatten() {
            Some(method) => method,
            None => core
                .agents(false)
                .await
                .into_iter()
                .find(|info| info.id == agent)
                .and_then(|info| info.auth.methods.into_iter().next())
                .map(|method| method.id)
                .ok_or("No authentication methods available")?,
        };
        probe::show_auth(
            core.authenticate(AuthenticateParams {
                agent_id: agent.into(),
                method_id: method,
            })
            .await?,
        );
    }
    core.refresh_history().await;
    let thread = core.open_thread(id, limit).await?;
    println!("{}", serde_json::to_string_pretty(&thread)?);
    Ok(())
}

async fn list_threads(
    core: &std::sync::Arc<Core>,
    agent: Option<String>,
    search: Option<String>,
    children_of: Option<String>,
    include_internal: bool,
) -> Result<()> {
    if let Some(agent) = agent.as_deref() {
        core.registry().get(agent)?;
    }
    core.refresh_history().await;
    if let Some(query) = search {
        for hit in core
            .search_threads(
                SearchParams {
                    query,
                    limit: Some(500),
                    include_hidden: None,
                    include_internal: Some(include_internal),
                },
                agent.as_deref(),
                children_of.as_deref(),
            )?
            .hits
        {
            println!(
                "{}\t{}\t{}",
                hit.thread.id,
                field(&hit.thread.title),
                field(&hit.snippet)
            );
        }
        return Ok(());
    }
    let mut params = ThreadsListParams {
        agent_ids: agent.map(|id| vec![id]),
        parent_id: children_of,
        include_internal: Some(include_internal),
        include_archived: Some(true),
        ..Default::default()
    };
    loop {
        let page = core.threads(params.clone())?;
        for thread in page.threads {
            println!(
                "{}\t{}\t{}\t{}",
                thread.id,
                field(&thread.title),
                thread.cwd.unwrap_or_default(),
                serde_json::to_string(&thread.source)?.trim_matches('"'),
            );
        }
        let Some(cursor) = page.next_cursor else {
            return Ok(());
        };
        params.cursor = Some(cursor);
    }
}

async fn links(core: &std::sync::Arc<Core>) -> Result<()> {
    core.refresh_history().await;
    for (child, parent) in core.links()? {
        let child_title = core
            .indexed_thread(&child)?
            .map(|thread| thread.title)
            .unwrap_or_default();
        let parent_title = core
            .indexed_thread(&parent.thread_id)?
            .map(|thread| thread.title)
            .unwrap_or_default();
        println!(
            "{}\t{}\t{}\t{}\t{}",
            serde_json::to_string(&parent.confidence)?.trim_matches('"'),
            parent.thread_id,
            field(&parent_title),
            child,
            field(&child_title)
        );
    }
    Ok(())
}

fn field(value: &str) -> String {
    value.replace(['\t', '\n', '\r'], " ")
}

/// Serves until stopped, or until an update put a new binary in place and this process goes on
/// as that one.
#[cfg(target_os = "linux")]
async fn serve_and_update(core: std::sync::Arc<Core>, server: Server) -> Result<()> {
    use verre_core::self_update::SelfUpdater;

    let updater = match SelfUpdater::new(&core, option_env!("VERRE_UPDATER_PUBKEY")) {
        Ok(updater) => updater,
        Err(error) => {
            eprintln!("Built-in updates are off: {error}");
            return Ok(server.serve(shutdown()).await?);
        }
    };
    core.set_updater(updater.clone());
    drop(core);
    let (restart, restarting) = tokio::sync::oneshot::channel();
    let serving = server.serve({
        let updater = updater.clone();
        async move {
            tokio::select! {
                () = shutdown() => {}
                () = updater.restart_requested() => { let _ = restart.send(()); }
            }
        }
    });
    let stuck = async {
        updater.restart_requested().await;
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    };
    tokio::select! {
        served = serving => served?,
        () = stuck => {}
    }
    if restarting.await.is_err() {
        return Ok(());
    }
    Err(updater.restart(std::env::args_os().skip(1)).into())
}

async fn shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn cwd(path: Option<PathBuf>) -> std::io::Result<PathBuf> {
    match path {
        Some(path) => std::path::absolute(path),
        None => std::env::current_dir(),
    }
}
