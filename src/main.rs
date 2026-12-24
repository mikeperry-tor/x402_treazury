// The deployment startup future includes the HTTP/TLS dependency stack. This
// bounds compiler type traversal only; it does not change runtime work limits.
#![recursion_limit = "256"]

use anyhow::{Context, Result, ensure};
use clap::{CommandFactory, FromArgMatches};
use rmcp::ServiceExt;
use std::{collections::BTreeMap, time::Duration};
use x402_treazury::{
    catalog::{self, Config},
    payment::{PaidClient, Payer, SpendPolicy},
    server::{Server, host::HostPolicy, serve_http_with_signals},
    shutdown::ShutdownSignals,
};

mod cli;
mod stdio;
#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;

#[derive(Clone, Copy, Default, PartialEq, clap::ValueEnum)]
enum Transport {
    #[default]
    Stdio,
    Http,
}

#[derive(Default)]
struct Args {
    meta_config: Option<std::path::PathBuf>,
    qualification_no_new_funding: bool,
    qualification_unsigned: bool,
    qualification_managed: bool,
    qualification_parent_stdin: bool,
    network_config: Option<std::path::PathBuf>,
    check: bool,
    explain_routing: bool,
    qualification_snapshot: bool,
    qualification_config_sha256: Option<String>,
    qualification_binding: Option<std::path::PathBuf>,
    show_config: bool,
    config: Option<String>,
    spec: Option<String>,
    base_url: Option<String>,
    prefix: Option<String>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    tags: Option<Vec<String>>,
    exclude_tags: Option<Vec<String>>,
    env_file: Option<String>,
    max_api_payment_usdc: Option<String>,
    max_response_bytes: Option<usize>,
    max_help_bytes: Option<usize>,
    max_spec_bytes: Option<usize>,
    read_timeout_seconds: Option<f64>,
    transport: Transport,
    host: String,
    port: u16,
    bearer_token: Option<String>,
    no_auth: bool,
    allowed_hosts: Option<Vec<String>>,
    disable_host_check: bool,
    list_tools: bool,
    all_tools: bool,
    list_tags: bool,
    route_tool: Option<String>,
    args: String,
}
#[tokio::main]
async fn main() -> std::process::ExitCode {
    finish(run().await)
}
fn finish(result: Result<()>) -> std::process::ExitCode {
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            report_terminal_failure(&error);
            // TOML diagnostics can quote a whole source line or a rejected value.
            if let Some(parse) = error.downcast_ref::<toml::de::Error>() {
                let kind = match parse.message() {
                    message if message.starts_with("unknown field") => "unknown field",
                    message if message.ends_with("expected a boolean") => "expected a boolean",
                    message if message.starts_with("SOCKS endpoint must be") => {
                        "SOCKS endpoint must be an IP literal or network name with a nonzero port, or unix:/absolute/path"
                    }
                    _ => "invalid syntax or value",
                };
                if let Some(span) = parse.span() {
                    eprintln!("error: TOML {kind} at byte offset {}", span.start);
                } else {
                    eprintln!("error: TOML {kind}");
                }
            } else {
                eprintln!("error: {error:#}");
            }
            if error.is::<x402_treazury::server::ForcedShutdown>() {
                // The operator explicitly chose force. Returning from tokio::main
                // would still join blocking store/scan/proving work indefinitely.
                // Atomic snapshots and journals remain authoritative on restart;
                // do not run cleanup that releases unfinished liabilities here.
                std::process::exit(1);
            }
            std::process::ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
struct ServingFailure;
impl std::fmt::Display for ServingFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MCP serving unavailable")
    }
}
impl std::error::Error for ServingFailure {}

fn report_terminal_failure(error: &anyhow::Error) {
    if error.is::<x402_treazury::server::ForcedShutdown>() {
        tracing::warn!(
            category = "forced_shutdown",
            "{}",
            x402_treazury::server::FORCE_SHUTDOWN_MESSAGE
        );
        return;
    }
    // CLI cause-chain display remains separate. Tracing receives only safe kinds,
    // never upstream prose, destinations, configuration values or credentials.
    let category = if error.is::<catalog::IncompleteCatalog>() {
        "catalog_incomplete"
    } else if error.is::<std::io::Error>() {
        "io_failure"
    } else if error.is::<serde_json::Error>() {
        "invalid_json"
    } else {
        "operation_failed"
    };
    let io_kind = error
        .downcast_ref::<std::io::Error>()
        .map(|cause| cause.kind());
    if error.is::<ServingFailure>() {
        tracing::error!(
            category,
            ?io_kind,
            "MCP serving could not start or continue; service is unavailable; see the accompanying CLI error for details"
        );
    } else {
        tracing::warn!(
            category,
            ?io_kind,
            "The requested CLI operation could not complete; see the accompanying CLI error for details"
        );
    }
}

async fn run() -> Result<()> {
    let matches = cli::Cli::command().get_matches();
    let command = cli::Cli::from_arg_matches(&matches)?.command;
    let serving = matches!(&command, cli::Command::Serve(_));
    let result = run_command(command, &matches).await;
    if serving {
        result.context(ServingFailure)
    } else {
        result
    }
}

async fn run_command(command: cli::Command, matches: &clap::ArgMatches) -> Result<()> {
    let default_filter = "warn,x402_treazury=info";
    let filter = match std::env::var("RUST_LOG") {
        Ok(value) => {
            tracing_subscriber::EnvFilter::try_new(value).context("invalid RUST_LOG filter")
        }
        Err(std::env::VarError::NotPresent) => {
            Ok(tracing_subscriber::EnvFilter::new(default_filter))
        }
        Err(error) => Err(anyhow::Error::new(error).context("invalid RUST_LOG environment value")),
    };
    let (filter, filter_error) = match filter {
        Ok(filter) => (filter, None),
        Err(error) => (
            tracing_subscriber::EnvFilter::new(default_filter),
            Some(error),
        ),
    };
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .init();
    // Invalid directives still get the default subscriber's terminal diagnostic.
    if let Some(error) = filter_error {
        return Err(error);
    }
    let args: Args = match command {
        cli::Command::Wallet(args) => return x402_treazury::wallet_cli::run(args).await,
        cli::Command::Sources(cli::Sources::Inspect { config }) => {
            return x402_treazury::discovery::inspect_cli(&config).await;
        }
        cli::Command::Sources(cli::Sources::Remove {
            config,
            server,
            source,
            all,
        }) => {
            if all {
                return x402_treazury::discovery::remove_all_cli(&config, &server).await;
            }
            return x402_treazury::discovery::maintain_cli(
                &config,
                &server,
                &source.context("source selection is required")?,
                false,
            )
            .await;
        }
        cli::Command::Sources(cli::Sources::Refresh {
            config,
            network_config,
            server,
            source,
        }) => {
            let policy = network_config
                .as_deref()
                .map(x402_treazury::network::NetworkConfig::load)
                .transpose()?;
            return x402_treazury::discovery::maintain_cli_with_network(
                &config,
                &server,
                &source,
                true,
                policy.as_ref(),
            )
            .await;
        }
        cli::Command::BuildInfo => {
            println!(
                "{}",
                serde_json::to_string_pretty(&x402_treazury::build_identity::current())?
            );
            return Ok(());
        }
        cli::Command::Catalog(cli::Catalog::Warm(args)) => {
            let policy = args
                .network_config
                .as_deref()
                .map(x402_treazury::network::NetworkConfig::load)
                .transpose()?;
            let summary = x402_treazury::deployment::warm_cache_with_network(
                &args.config,
                &args.source,
                args.direct,
                policy.as_ref(),
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            return Ok(());
        }
        cli::Command::Serve(args) => args.into(),
        cli::Command::Catalog(args) => args.into(),
        cli::Command::Config(args) => args.into(),
    };
    let definition = cli::Cli::command();
    let mut leaf_definition = &definition;
    let mut matches = matches;
    while let Some((name, nested)) = matches.subcommand() {
        leaf_definition = leaf_definition
            .find_subcommand(name)
            .expect("parsed command exists");
        matches = nested;
    }
    validate_meta_arguments(&args, matches, leaf_definition)?;
    ensure!(
        !args.no_auth || args.transport == Transport::Http,
        "--no-auth requires --transport http"
    );
    ensure!(
        (args.allowed_hosts.is_none() && !args.disable_host_check)
            || args.transport == Transport::Http,
        "--allowed-hosts and --disable-host-check require --transport http"
    );
    let host_policy = HostPolicy::new(args.allowed_hosts.clone(), args.disable_host_check)?;
    let network_override = args
        .network_config
        .as_deref()
        .map(x402_treazury::network::NetworkConfig::load)
        .transpose()?;
    if args.show_config {
        return show_config(&args, network_override.as_ref()).await;
    }
    if args.meta_config.is_none()
        && let Some(policy) = &network_override
    {
        x402_treazury::network::install(policy.network.clone())?;
    }
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    if let Some(path) = &args.env_file {
        for item in dotenvy::from_path_iter(path)? {
            let (k, v) = item?;
            env.insert(k, v);
        }
    }
    if let Some(path) = &args.meta_config {
        return run_deployment(&args, &env, path, network_override.as_ref()).await;
    }
    run_standalone(args, env, host_policy).await
}

async fn run_standalone(
    args: Args,
    env: BTreeMap<String, String>,
    host_policy: HostPolicy,
) -> Result<()> {
    let inspecting = args.list_tools || args.list_tags || args.check || args.route_tool.is_some();
    let policy = standalone_spend_policy(&args, &env)?;
    let http = match args.transport {
        Transport::Stdio => None,
        Transport::Http => {
            let token = if args.no_auth {
                None
            } else {
                Some(args.bearer_token.clone()
                    .or_else(|| env.get("X402_MCP_BEARER_TOKEN").cloned())
                    .context("HTTP transport requires X402_MCP_BEARER_TOKEN or --bearer-token; use --no-auth to explicitly disable authentication")?)
            };
            host_policy.validate_auth(token.as_deref())?;
            let addresses =
                x402_treazury::network::listener_addresses(&args.host, args.port).await?;
            Some((addresses, token))
        }
    };
    let mut cfg = standalone_config(&args, &env).await?;
    if !inspecting {
        x402_treazury::provider_status::warn(cfg.name.as_deref().unwrap_or("standalone"), &cfg);
    }
    ensure!(
        cfg.read_timeout_seconds
            .map(Duration::from_secs_f64)
            .is_none_or(|t| t >= Duration::from_millis(1)),
        "HTTP read inactivity timeout must be at least 1ms"
    );
    if args.all_tools {
        cfg.use_recommended_tools = false;
    }
    let mut root =
        catalog::load_json_discovery_bounded(&cfg, x402_treazury::network::global(), None).await?;
    if args.list_tags {
        let tags = catalog::tag_counts(&root)?;
        root.commit().await;
        println!("{}", serde_json::to_string_pretty(&tags)?);
        return Ok(());
    }
    let base = cfg
        .base_url
        .clone()
        .or_else(|| {
            root.pointer("/servers/0/url")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .context("base_url is required for digests/specs without servers")?;
    cfg.resolve_cover(
        &base,
        x402_treazury::network::global().policy.cover_enabled(),
    )?;
    let prefix = cfg
        .prefix
        .clone()
        .unwrap_or(catalog::default_prefix(&base)?);
    x402_treazury::config::validate(&cfg)?;
    let built = catalog::build_catalog(&cfg, &root, &prefix)?;
    ensure!(
        built
            .tools
            .iter()
            .all(|tool| !tool.name.starts_with(catalog::BUILTIN_TOOL_PREFIX)),
        "Provider tool uses the reserved {} namespace. Configure a distinct provider prefix",
        catalog::BUILTIN_TOOL_PREFIX
    );
    let issues = built.issues.clone();
    let mut tools = match (inspecting, built.tools.is_empty()) {
        (true, _) => built.complete_strict()?,
        (false, true) => built.complete()?,
        (false, false) => built.tools,
    };
    catalog::append_omissions(&mut cfg.instructions_text, "standalone", &issues);
    root.commit().await;
    root.configure_pricing(&mut cfg);
    for tool in &mut tools {
        tool.catalog_hints = root.hints.clone();
        if let Some(expires) = root.advertised_expires {
            tool.advertised_pricing.set_expires(expires);
        }
    }
    tracing::info!(target: "x402_treazury::startup", tools = tools.len(), "Catalog ready");
    if inspect_standalone(&args, &cfg, &base, &tools).await? {
        return Ok(());
    }
    catalog::enrich_pricing(&cfg, &root.document, &base, &mut tools, None);
    let server = prepare_standalone_server(host_policy, &env, cfg, base, tools, policy)?;
    if let Some((addresses, token)) = http {
        if args.bearer_token.is_some() {
            tracing::warn!(
                "Passing the MCP bearer token on the command line exposes it to process inspection; set X402_MCP_BEARER_TOKEN instead"
            );
        }
        let signals = ShutdownSignals::new()?;
        let listener = tokio::net::TcpListener::bind(addresses.as_slice()).await?;
        tracing::info!(address = %listener.local_addr()?, "MCP listening at /mcp");
        serve_http_with_signals(listener, server, token, signals).await?;
    } else {
        serve_standalone_stdio(server).await?;
    }
    Ok(())
}

async fn inspect_standalone(
    args: &Args,
    cfg: &Config,
    base: &str,
    tools: &[catalog::ToolSpec],
) -> Result<bool> {
    if args.list_tools {
        let recommended = cfg.recommendation_matcher()?;
        let inventory: Vec<_> = tools
            .iter()
            .map(|tool| catalog::ToolInspection {
                tool,
                recommended: recommended(&tool.name),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&inventory)?);
        return Ok(true);
    }
    if let Some(name) = &args.route_tool {
        let tool = tools
            .iter()
            .find(|t| t.name == *name)
            .context("unknown tool")?;
        println!(
            "{}",
            serde_json::to_string_pretty(&tool.route(base, &serde_json::from_str(&args.args)?)?)?
        );
        return Ok(true);
    }
    if args.check {
        println!("{} tools validated", tools.len());
        return Ok(true);
    }
    Ok(false)
}

fn standalone_spend_policy(args: &Args, env: &BTreeMap<String, String>) -> Result<SpendPolicy> {
    SpendPolicy::dollars(
        args.max_api_payment_usdc
            .as_deref()
            .or_else(|| env.get("X402_MAX_PRICE_USD").map(String::as_str))
            .unwrap_or("1.00"),
    )
}

fn prepare_standalone_server(
    host_policy: HostPolicy,
    env: &BTreeMap<String, String>,
    cfg: Config,
    base: String,
    tools: Vec<catalog::ToolSpec>,
    policy: SpendPolicy,
) -> Result<Server> {
    let payer = Payer::new(
        env.get("EVM_PRIVATE_KEY")
            .context("EVM_PRIVATE_KEY required")?,
        policy,
    )?;
    let mut server = Server::new(
        tools,
        PaidClient::new(payer)
            .with_transport(cfg.transport())
            .with_x402_version(cfg.x402_version)
            .with_cover(
                cfg.cover_traffic.clone(),
                x402_treazury::cover::Scope {
                    listener: "standalone".into(),
                    source: "standalone".into(),
                },
            )
            .with_timeout(cfg.read_timeout_seconds.map(Duration::from_secs_f64))
            .with_download_limits(cfg.max_response_bytes, cfg.max_help_bytes),
        base,
        cfg.instructions_text,
    );
    if let Some(name) = cfg.name {
        server.name = name;
    }
    server.host_policy = host_policy;
    Ok(server)
}

// SDK initialization errors can contain the entire untrusted first message.
fn mcp_initialization_error(error: rmcp::service::ServerInitializeError) -> anyhow::Error {
    use rmcp::service::ServerInitializeError;
    let reason = match error {
        ServerInitializeError::ExpectedInitializeRequest(_) => {
            "the client did not send the expected initialize request"
        }
        ServerInitializeError::ConnectionClosed(_) => {
            "the connection closed before initialization completed"
        }
        ServerInitializeError::UnexpectedInitializeResponse(_) => {
            "the handler returned an unexpected initialization response"
        }
        ServerInitializeError::InitializeFailed(_) => "the initialization request was rejected",
        ServerInitializeError::TransportError { .. } => "the initialization transport failed",
        ServerInitializeError::Cancelled => "initialization was cancelled",
        _ => "the initialization protocol failed",
    };
    anyhow::anyhow!("MCP initialization failed: {reason}")
}

async fn serve_standalone_stdio(server: Server) -> Result<()> {
    let mut signals = ShutdownSignals::new()?;
    let work = server.work.clone();
    let service = server
        .serve(stdio::transport()?)
        .await
        .map_err(mcp_initialization_error)?;
    let cancel = service.cancellation_token();
    let waiting = service.waiting();
    tokio::pin!(waiting);
    let result = tokio::select! {
        result = &mut waiting => Some(result),
        signal = signals.recv() => { signal?; None }
    };
    work.close();
    cancel.cancel();
    tracing::info!("Stdio stopping: draining accepted calls; signal to force exit");
    let result = tokio::select! {
        result = async {
            if let Some(engine) = &x402_treazury::network::global().cover {
                engine.stop_ranges().await;
            }
            let (result, ()) = tokio::join!(async {
                match result { Some(result) => result, None => waiting.await }
            }, work.drain());
            result
        } => result,
        signal = signals.recv() => { signal?; anyhow::bail!(x402_treazury::server::ForcedShutdown); }
    };
    result?;
    if let Some(engine) = &x402_treazury::network::global().cover {
        engine.emit_summary();
    }
    Ok(())
}

fn validate_meta_arguments(
    args: &Args,
    matches: &clap::ArgMatches,
    command: &clap::Command,
) -> Result<()> {
    ensure!(
        args.network_config.is_none()
            || !(args.qualification_snapshot || args.qualification_parent_stdin),
        "qualification requires network policy in the pinned deployment; --network-config is unavailable"
    );
    if args.meta_config.is_some() {
        for argument in command.get_arguments() {
            let id = argument.get_id();
            if matches.value_source(id.as_str()) == Some(clap::parser::ValueSource::CommandLine) {
                ensure!(
                    [
                        "meta_config",
                        "network_config",
                        "all_tools",
                        "explain_routing",
                        "env_file",
                        "qualification_no_new_funding",
                        "qualification_unsigned",
                        "qualification_managed",
                        "qualification_parent_stdin",
                        "qualification_snapshot",
                        "qualification_config_sha256",
                        "qualification_binding"
                    ]
                    .contains(&id.as_str()),
                    "--config cannot be combined with --{}; configure it in the TOML file",
                    if id.as_str() == "config" {
                        "provider".to_owned()
                    } else {
                        id.as_str().replace('_', "-")
                    }
                );
            }
        }
    }
    Ok(())
}

async fn show_config(
    args: &Args,
    network_override: Option<&x402_treazury::network::NetworkConfig>,
) -> Result<()> {
    let mut value = if let Some(path) = &args.meta_config {
        x402_treazury::deployment::Deployment::show_config_with_network(path, network_override)
            .await?
    } else {
        let path = args
            .config
            .as_ref()
            .context("config show requires --provider or --config")?;
        serde_json::to_value(x402_treazury::config::load(std::path::Path::new(path)).await?)?
    };
    if args.meta_config.is_none() {
        value["network"] = network_override
            .map(|config| &config.network)
            .cloned()
            .unwrap_or_default()
            .inspection();
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

async fn run_deployment(
    args: &Args,
    env: &BTreeMap<String, String>,
    path: &std::path::Path,
    network_override: Option<&x402_treazury::network::NetworkConfig>,
) -> Result<()> {
    let mut parent =
        x402_treazury::supervision::Parent::from_stdin(args.qualification_parent_stdin)?;
    if let Some(binding) = &args.qualification_binding {
        ensure!(
            args.qualification_unsigned || args.qualification_managed,
            "qualification binding requires an explicit unsigned or managed mode"
        );
        if args.qualification_managed {
            x402_treazury::qualification::install_managed(binding, path)?;
        } else {
            x402_treazury::qualification::install(binding, path)?;
        }
    }
    if args.qualification_snapshot {
        return inspect_deployment_snapshot(
            path,
            args.qualification_config_sha256.as_deref(),
            &mut parent,
        )
        .await;
    }
    let loading = load_deployment(args, env, path, network_override);
    let mut deployment = tokio::select! {
        result = loading => result?,
        closed = parent.closed() => { closed?; anyhow::bail!("qualification supervisor closed during catalog startup; no server started"); }
    };
    if print_deployment_inspection(args, &mut deployment).await? {
        return Ok(());
    }
    let restriction = if args.qualification_no_new_funding {
        x402_treazury::rotation::restriction::FundingRestriction::DenyNewFunding
    } else {
        Default::default()
    };
    let binding = async {
        if args.qualification_unsigned {
            deployment.bind_unsigned(env).await
        } else {
            deployment.bind_restricted(env, restriction).await
        }
    };
    let running = tokio::select! {
        result = binding => result?,
        closed = parent.closed() => { closed?; anyhow::bail!("qualification supervisor closed during binding; startup cancelled"); }
    };
    serve_deployment(running, &mut parent).await
}

async fn inspect_deployment_snapshot(
    path: &std::path::Path,
    digest: Option<&str>,
    parent: &mut x402_treazury::supervision::Parent,
) -> Result<()> {
    let (result, stages) = tokio::select! {
        result = x402_treazury::deployment::Deployment::inspect_catalogs(path, digest) => result,
        closed = parent.closed() => { closed?; anyhow::bail!("qualification supervisor closed during catalog inspection"); }
    };
    let mut snapshot = match &result {
        Ok(deployment) => deployment.qualification_snapshot(),
        Err(_) => serde_json::json!({"version":1,"preparation_failed":true}),
    };
    snapshot["catalog_stages"] = serde_json::to_value(stages)?;
    let bytes = serde_json::to_vec(&snapshot)?;
    ensure!(
        bytes.len() < x402_treazury::deployment::QUALIFICATION_SNAPSHOT_BYTES,
        "qualification snapshot exceeds {}-byte limit including newline; split the deployment into smaller qualification runs",
        x402_treazury::deployment::QUALIFICATION_SNAPSHOT_BYTES
    );
    println!("{}", std::str::from_utf8(&bytes)?);
    result?;
    Ok(())
}

async fn load_deployment(
    args: &Args,
    env: &BTreeMap<String, String>,
    path: &std::path::Path,
    network_override: Option<&x402_treazury::network::NetworkConfig>,
) -> Result<x402_treazury::deployment::Deployment> {
    if args.list_tags || args.list_tools || args.check {
        x402_treazury::deployment::Deployment::load_for_inspection_with_network(
            path,
            args.all_tools,
            network_override,
        )
        .await
    } else if args.qualification_unsigned {
        x402_treazury::deployment::Deployment::load_for_unsigned_serving(path).await
    } else {
        x402_treazury::deployment::Deployment::load_for_serving_with_relay_and_network(
            path,
            env,
            // Supervised startup can be cancelled by parent EOF. Keep its
            // funding lifecycle in the existing post-bind supervisor; ordinary
            // startup bootstrap handles signals and drains before returning.
            if args.qualification_no_new_funding || args.qualification_parent_stdin {
                x402_treazury::rotation::restriction::FundingRestriction::DenyNewFunding
            } else {
                Default::default()
            },
            network_override,
        )
        .await
    }
}

async fn print_deployment_inspection(
    args: &Args,
    deployment: &mut x402_treazury::deployment::Deployment,
) -> Result<bool> {
    if args.list_tags {
        println!(
            "{}",
            serde_json::to_string_pretty(&deployment.tag_inventory()?)?
        );
        return Ok(true);
    }
    if args.list_tools {
        println!("{}", serde_json::to_string_pretty(&deployment.inventory())?);
        return Ok(true);
    }
    if args.check {
        let summary = deployment.wallet_summary();
        if args.explain_routing {
            let result = serde_json::json!({
                "wallet_summary": summary,
                "servers": deployment.inventory(),
                "routing": deployment.explain_routing()?,
            });
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(true);
        }
        println!(
            "{} managed pools ({} automatic); initial inventory range: {} to {} USDC",
            summary.managed_pool_count,
            summary.generated_pool_count,
            summary.initial_inventory_target_usdc,
            summary.initial_inventory_maximum_usdc
        );
        for server in deployment.inventory() {
            println!(
                "{}: {} provider tools on {}",
                server.server,
                server.tools.len(),
                server.listen
            );
            if !server.management_tools.is_empty() {
                println!("  {} built-in tools", server.management_tools.len());
            }
            for (source, binding) in server.wallet_bindings {
                println!("  {source}: wallet {} ({})", binding.wallet, binding.origin);
            }
        }
        return Ok(true);
    }
    Ok(false)
}

async fn serve_deployment(
    running: x402_treazury::deployment::RunningDeployment,
    parent: &mut x402_treazury::supervision::Parent,
) -> Result<()> {
    let mut signals = ShutdownSignals::new()?;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let serving = running.serve(shutdown.clone());
    tokio::pin!(serving);
    let result = tokio::select! {
        result = &mut serving => result,
        closed = parent.closed() => {
            shutdown.cancel();
            let result = tokio::select! {
                result = &mut serving => result,
                force = signals.recv() => { force?; anyhow::bail!(x402_treazury::server::ForcedShutdown); }
            };
            closed?;
            result
        }
        signal = signals.recv() => {
            shutdown.cancel();
            let result = tokio::select! {
                result = &mut serving => result,
                force = signals.recv() => {
                    force?;
                    anyhow::bail!(x402_treazury::server::ForcedShutdown);
                }
            };
            signal.context("shutdown signal handler failed")?;
            result
        }
    };
    result
}

async fn standalone_config(args: &Args, env: &BTreeMap<String, String>) -> Result<Config> {
    let mut cfg: Config = if let Some(path) = &args.config {
        let resolved = x402_treazury::config::load(std::path::Path::new(path)).await?;
        resolved.settings
    } else {
        Config::default()
    };
    // Same precedence as Python for the supported generic settings.
    macro_rules! string_field {
        ($field:ident, $key:literal) => {
            if let Some(value) = env.get($key) {
                cfg.$field = Some(value.clone());
            }
        };
    }
    if let Some(value) = env.get("X402_MCP_GENERIC_SPEC") {
        cfg.spec = value.clone();
    }
    string_field!(base_url, "X402_MCP_GENERIC_BASE_URL");
    string_field!(prefix, "X402_MCP_GENERIC_PREFIX");
    string_field!(name, "X402_MCP_GENERIC_NAME");
    if let Some(key) = env.get("X402_MCP_GENERIC_PRICING_KEY") {
        cfg.pricing = Some(catalog::Config::catalog_pricing(key)?);
    }
    if let Some(value) = env.get("X402_MCP_GENERIC_MAX_DESCRIPTION_CHARS") {
        cfg.max_description_chars = Some(value.parse().context("invalid max_description_chars")?);
    }
    ensure!(
        cfg.max_description_chars != Some(0),
        "max_description_chars must be positive"
    );
    string_field!(instructions_text, "X402_MCP_GENERIC_INSTRUCTIONS_TEXT");
    string_field!(help_url, "X402_MCP_GENERIC_HELP_URL");
    macro_rules! filter {
        ($field:ident, $key:literal) => {
            if let Some(value) = env.get($key) {
                cfg.$field = value
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            if let Some(value) = &args.$field {
                cfg.$field = value.clone();
            }
        };
    }
    filter!(include, "X402_MCP_GENERIC_INCLUDE");
    filter!(exclude, "X402_MCP_GENERIC_EXCLUDE");
    filter!(tags, "X402_MCP_GENERIC_TAGS");
    filter!(exclude_tags, "X402_MCP_GENERIC_EXCLUDE_TAGS");
    if let Some(spec) = &args.spec {
        cfg.spec = spec.clone();
    }
    if let Some(base) = &args.base_url {
        cfg.base_url = Some(base.clone());
    }
    if let Some(prefix) = &args.prefix {
        cfg.prefix = Some(prefix.clone());
    }
    ensure!(!cfg.spec.is_empty(), "--spec or config spec is required");
    if let Some(timeout) = args.read_timeout_seconds {
        cfg.read_timeout_seconds = Some(timeout);
    }
    if let Some(value) = args.max_response_bytes {
        cfg.max_response_bytes = value;
    }
    if let Some(value) = args.max_help_bytes {
        cfg.max_help_bytes = value;
    }
    if let Some(value) = args.max_spec_bytes {
        cfg.max_spec_bytes = value;
    }
    x402_treazury::config::validate(&cfg)?;
    Ok(cfg)
}

#[cfg(test)]
mod mcp_diagnostic_tests {
    #[test]
    fn initialization_failure_does_not_format_original_request() {
        let message = serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"x402_treazury_raw_call","arguments":{"headers":{"Authorization":"initialization-secret"}}}})).unwrap();
        let error = super::mcp_initialization_error(
            rmcp::service::ServerInitializeError::ExpectedInitializeRequest(Some(message)),
        );
        assert!(!format!("{error:#?}").contains("initialization-secret"));
        assert!(error.to_string().contains("expected initialize request"));
    }
}
