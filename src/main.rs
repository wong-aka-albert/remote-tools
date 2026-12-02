mod console;
mod files;
mod sandbox;

use anyhow::{Context, Result, ensure};
use axum::{
    Router, middleware,
    routing::{get, post},
};
use clap::Parser;
use files::{Args, Workspace};
use rmcp::{
    ErrorData, ServerHandler,
    model::*,
    service::{RequestContext, RoleServer},
    transport::{
        StreamableHttpServerConfig, StreamableHttpService,
        streamable_http_server::session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
};
use tokio::{net::TcpListener, sync::Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    version,
    about = "Workspace files and sandboxed commands over MCP Streamable HTTP"
)]
struct Options {
    #[arg(long)]
    root: PathBuf,
    #[arg(long, default_value_t = 8765)]
    port: u16,
    #[arg(long)]
    allowed_host: Vec<String>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    container: bool,
    #[arg(long, requires = "container")]
    console_gateway: Option<Ipv4Addr>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Policy {
    allow_command_execution: bool,
    disabled_tools: HashSet<String>,
}

struct App {
    workspace: Workspace,
    tools: Vec<Tool>,
    enabled: RwLock<HashSet<String>>,
    allow_exec: bool,
    resident: bool,
    local_hosts: Vec<String>,
    gateway: Option<Ipv4Addr>,
    gate: Arc<Mutex<()>>,
}

#[derive(Clone)]
struct Service(Arc<App>);

impl Service {
    async fn execute(
        &self,
        name: String,
        args: Args,
        cancel: CancellationToken,
    ) -> Result<CallToolResult> {
        let app = self.0.clone();
        let guard = tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("Call cancelled."),
            lock = app.gate.clone().lock_owned() => lock,
        };
        ensure!(
            app.enabled.read().unwrap().contains(&name),
            "Tool disabled or unknown."
        );
        if name == "exec_command" {
            sandbox::execute(&app.workspace, args, app.resident, cancel).await
        } else {
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                app.workspace.call(&name, args)
            })
            .await?
        }
    }
}

impl ServerHandler for Service {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_prompts().enable_resources().enable_tools().build())
            .with_server_info(Implementation::new("Workspace Files",env!("CARGO_PKG_VERSION")))
            .with_instructions("Use workspace-relative paths for text and image tools and command working directories.")
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.is_some_and(|r| r.cursor.is_some()) {
            return Err(ErrorData::invalid_params("Invalid cursor", None));
        }
        let enabled = self.0.enabled.read().unwrap();
        Ok(ListToolsResult::with_all_items(
            self.0
                .tools
                .iter()
                .filter(|t| enabled.contains(t.name.as_ref()))
                .cloned()
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let service = self.clone();
        let cancel = context.ct.child_token();
        // Dropping a disconnected request signals the worker. It keeps the workspace lock
        // until the child has exited and any native-host container has been removed.
        let _cancel_on_drop = cancel.clone().drop_guard();
        let result = tokio::spawn(async move {
            service
                .execute(
                    request.name.into_owned(),
                    Args(serde_json::Value::Object(
                        request.arguments.unwrap_or_default(),
                    )),
                    cancel,
                )
                .await
        })
        .await
        .map_err(|_| ErrorData::internal_error("Workspace worker failed", None))?;
        Ok(result
            .unwrap_or_else(|e| CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]))
            .into())
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let opts = Options::parse();
    let root = opts.root.canonicalize().context("Workspace must exist")?;
    ensure!(
        root.is_dir() && !std::env::current_exe()?.canonicalize()?.starts_with(&root),
        "Keep the service executable outside the workspace directory."
    );
    if opts.container {
        ensure!(cfg!(target_os = "linux"), "Resident mode requires Linux.");
        // SAFETY: geteuid takes no arguments.
        ensure!(
            unsafe { libc::geteuid() } != 0,
            "Run the resident container as a non-root user."
        );
        let mounts = std::process::Command::new("findmnt")
            .arg("--mountpoint")
            .arg(&root)
            .args([
                "--submounts",
                "--list",
                "--noheadings",
                "--output",
                "TARGET",
            ])
            .output()?;
        ensure!(
            mounts.status.success() && String::from_utf8_lossy(&mounts.stdout).lines().count() == 1,
            "The workspace must be a dedicated mount without nested mounts."
        );
    }
    let policy: Policy = if let Some(path) = opts.config {
        let path = path.canonicalize()?;
        ensure!(
            !path.starts_with(&root),
            "Keep the startup configuration outside the workspace."
        );
        serde_json::from_slice(&std::fs::read(path)?)?
    } else {
        Policy::default()
    };
    let version = std::process::Command::new("rg")
        .arg("--version")
        .output()
        .context("ripgrep (rg) is required")?;
    ensure!(version.status.success(), "Cannot start ripgrep.");
    let tools: Vec<Tool> = serde_json::from_str(include_str!("tools.json"))?;
    let mut enabled: HashSet<String> = tools.iter().map(|t| t.name.to_string()).collect();
    ensure!(
        policy.disabled_tools.is_subset(&enabled),
        "Startup policy mentions an unknown tool."
    );
    enabled.retain(|t| !policy.disabled_tools.contains(t));
    if !policy.allow_command_execution {
        enabled.remove("exec_command");
    }
    let local_hosts = vec![
        format!("localhost:{}", opts.port),
        format!("127.0.0.1:{}", opts.port),
    ];
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_allowed_hosts(local_hosts.iter().cloned().chain(opts.allowed_host))
        .with_allowed_origins(local_hosts.iter().map(|h| format!("http://{h}")))
        .with_max_request_body_bytes(files::MAX_BASE64 + 65536);
    let app = Arc::new(App {
        workspace: Workspace::open(root)?,
        tools,
        enabled: RwLock::new(enabled),
        allow_exec: policy.allow_command_execution,
        resident: opts.container,
        local_hosts,
        gateway: opts.console_gateway,
        gate: Arc::new(Mutex::new(())),
    });
    let service = Service(app.clone());
    let mcp = StreamableHttpService::new(
        move || Ok(service.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let router = Router::new()
        .route_service("/mcp", mcp)
        .route("/", get(console::page))
        .route("/tools/{name}/{action}", post(console::toggle))
        .layer(middleware::from_fn_with_state(
            app.clone(),
            console::ingress,
        ))
        .with_state(app);
    let ip = if opts.container {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    let listener = TcpListener::bind((IpAddr::V4(ip), opts.port)).await?;
    eprintln!(
        "{} {} listening on {}",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        listener.local_addr()?
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
