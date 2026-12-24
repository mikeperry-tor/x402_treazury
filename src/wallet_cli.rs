//! Wallet administration. Only explicit reconcile --rebroadcast can submit saved bytes.
use anyhow::Context;
use anyhow::Result;
use clap::{Parser, Subcommand};
mod output;
mod preview;
mod sync;
use std::path::PathBuf;

#[derive(Parser)]
pub struct WalletArgs {
    /// Deployment configuration; bootstrap also consumes wallet and funding settings.
    #[arg(long, env = "X402_TREAZURY_CONFIG", global = true, conflicts_with_all = ["state_dir", "key_file", "treasury_id"])]
    config: Option<PathBuf>,
    #[arg(long, global = true)]
    network_config: Option<PathBuf>,
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Defaults to wallet.key inside the state directory.
    #[arg(long, global = true)]
    key_file: Option<PathBuf>,
    /// Optional expected treasury UUID; normally read from existing state.
    #[arg(long, global = true)]
    treasury_id: Option<String>,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Compare deployment wallet bindings with saved state without changing it.
    Preview {
        /// Print versioned machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Rename an existing managed group offline; stop serving first.
    Rename {
        old: String,
        new: String,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Fund captured enabled reserve claims; wait for initial USDC credit without discovery.
    Bootstrap {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a new treasury; discovers its birthday unless supplied.
    Init {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
        #[arg(long)]
        birthday: Option<u32>,
        #[arg(long, conflicts_with = "birthday")]
        indexer_url_env: Option<String>,
        #[arg(long, requires = "birthday")]
        mnemonic_file: Option<PathBuf>,
    },
    /// Display saved receive addresses without deriving new ones.
    Addresses,
    /// Inspect saved shielded notes as JSON without syncing or changing wallet state.
    Notes {
        /// Include only notes received by this transaction ID.
        #[arg(long)]
        txid: Option<String>,
    },
    /// Derive and save a new shielded receive address.
    Address,
    /// Read saved status and the primary receive address without network access.
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Make an offline backup, including the encryption key.
    Backup {
        #[arg(long)]
        destination: PathBuf,
    },
    /// Refresh the treasury and configured managed USDC wallets; never starts funding.
    Sync {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
        #[arg(long, hide = true)]
        qualification_parent_stdin: bool,
    },
    /// Observe an existing transaction, optionally resubmitting the same saved bytes.
    Reconcile {
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        rebroadcast: bool,
    },
    /// Classify existing funding jobs and perform one guarded recovery pass; never submits funds.
    Recover {
        /// Release the reserve held by a current or archived managed operation.
        #[arg(long, requires = "operation_id", group = "offline_recovery")]
        replace_reserve: bool,
        /// Waive the global preparation fence for an outgoing source with unreadable inputs.
        #[arg(long, requires = "operation_id", group = "offline_recovery")]
        quarantine_source: bool,
        /// Operation to release or quarantine.
        #[arg(long, requires = "offline_recovery", value_name = "UUID")]
        operation_id: Option<uuid::Uuid>,
    },
    /// Release an expired operation after proving canonical absence and unspent inputs.
    #[command(hide = true)]
    RecoverExpired {
        #[arg(long)]
        operation_id: String,
    },
    /// Close proven-unprepared work; use configured recover for another attempt.
    #[command(hide = true)]
    RecoverUnprepared {
        #[arg(long)]
        job_id: String,
    },
}

impl Action {
    fn local_only(&self) -> bool {
        self.offline_recovery()
            || matches!(
                self,
                Self::Status { .. }
                    | Self::Notes { .. }
                    | Self::Addresses
                    | Self::Address
                    | Self::Backup { .. }
                    | Self::Rename { .. }
                    | Self::RecoverUnprepared { .. }
            )
    }

    fn offline_recovery(&self) -> bool {
        matches!(
            self,
            Self::Recover {
                replace_reserve: true,
                ..
            } | Self::Recover {
                quarantine_source: true,
                ..
            }
        )
    }
}

fn network_override(args: &WalletArgs) -> Result<Option<crate::network::NetworkConfig>> {
    if args.command.local_only() {
        return Ok(None);
    }
    anyhow::ensure!(
        args.network_config.is_none()
            || !matches!(
                args.command,
                Action::Sync {
                    qualification_parent_stdin: true,
                    ..
                }
            ),
        "supervised wallet sync requires the network policy in its deployment configuration"
    );
    args.network_config
        .as_ref()
        .map(|path| crate::network::NetworkConfig::load(path))
        .transpose()
}

#[cfg(test)]
fn resolve_args(args: WalletArgs) -> Result<Command> {
    let policy = network_override(&args)?;
    resolve_args_with_network(args, policy.as_ref())
}

fn resolve_args_with_network(
    args: WalletArgs,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<Command> {
    use anyhow::Context;
    if matches!(args.command, Action::Preview { .. }) {
        return Ok(Command::Preview {
            meta_config: args
                .config
                .context("wallet preview requires --config FILE")?,
        });
    }
    if args.command.offline_recovery() {
        return configured_command(&args.command, args.config.as_ref())?
            .context("missing offline recovery operation");
    }
    let settings = load_wallet_settings(args.config.as_ref(), policy, &args.command)?;
    if let Some(command) = configured_command(&args.command, args.config.as_ref())? {
        return Ok(command);
    }
    let state_dir = settings
        .as_ref()
        .map(|t| t.state_dir.clone())
        .or(args.state_dir)
        .context("supply --config FILE or --state-dir PATH")?;
    let key_file = settings
        .as_ref()
        .map(|t| t.key_file.clone())
        .or(args.key_file)
        .unwrap_or_else(|| state_dir.join("wallet.key"));
    let expected = settings
        .as_ref()
        .map(|t| t.id.clone())
        .filter(|s| !s.is_empty())
        .or(args.treasury_id);
    if let Action::Init {
        birthday,
        indexer_url_env,
        mnemonic_file,
        ..
    } = args.command
    {
        let indexer_url = resolve_init_endpoint(
            settings.as_ref(),
            expected.as_deref(),
            birthday,
            indexer_url_env.as_deref(),
        )?;
        return Ok(Command::Init {
            state_dir,
            key_file,
            birthday,
            indexer_url,
            mnemonic_file,
        });
    }
    let treasury_id = resolve_administrative_identity(&args.command, &state_dir, expected)?;
    Ok(match args.command {
        Action::Status { .. } => Command::Status {
            state_dir,
            key_file,
            treasury_id: (!treasury_id.is_empty()).then_some(treasury_id),
        },
        Action::Rename { old, new, .. } => Command::Rename {
            state_dir,
            key_file,
            treasury_id,
            old,
            new,
        },
        Action::Notes { txid } => Command::Notes {
            state_dir,
            key_file,
            treasury_id: (!treasury_id.is_empty()).then_some(treasury_id),
            txid,
        },
        Action::Addresses => Command::Addresses {
            state_dir,
            key_file,
            treasury_id: (!treasury_id.is_empty()).then_some(treasury_id),
        },
        Action::Address => Command::Address {
            state_dir,
            key_file,
            treasury_id,
        },
        Action::Backup { destination } => Command::Backup {
            state_dir,
            key_file,
            treasury_id,
            destination,
        },
        Action::RecoverUnprepared { job_id } => Command::RecoverUnprepared {
            state_dir,
            key_file,
            treasury_id,
            job_id,
        },
        _ => unreachable!(),
    })
}

fn load_wallet_settings(
    config_path: Option<&PathBuf>,
    policy: Option<&crate::network::NetworkConfig>,
    action: &Action,
) -> Result<Option<crate::rotation::config::TreasuryConfig>> {
    use anyhow::{Context, ensure};
    if action.local_only() {
        return config_path.map(|path| local_treasury(path)).transpose();
    }
    let settings = if let Some(path) = config_path {
        let config = crate::deployment::MetaConfig::parse_with_network(
            &std::fs::read_to_string(path).with_context(|| {
                format!("failed to read deployment config file '{}'", path.display())
            })?,
            policy,
        )?;
        ensure!(config.version == 1, "unsupported deployment version");
        crate::network::install(config.network)?;
        let mut treasury = config.treasury.context("missing [treasury]")?;
        if matches!(action, Action::Sync { .. }) {
            treasury.validate_shared()?;
        } else {
            treasury.validate()?;
        }
        treasury.resolve(path);
        Some(treasury)
    } else {
        if let Some(policy) = policy {
            crate::network::install(policy.network.clone())?;
        }
        None
    };
    Ok(settings)
}

fn configured_command(action: &Action, config: Option<&PathBuf>) -> Result<Option<Command>> {
    use anyhow::Context;
    let configured_path = || {
        config
            .cloned()
            .context("this wallet command requires --config FILE")
    };
    match action {
        Action::Bootstrap { .. } => {
            return Ok(Some(Command::Bootstrap {
                meta_config: configured_path()?,
            }));
        }
        Action::Sync {
            qualification_parent_stdin,
            ..
        } => {
            return Ok(Some(Command::Sync {
                meta_config: configured_path()?,
                qualification_parent_stdin: *qualification_parent_stdin,
            }));
        }
        Action::Reconcile {
            operation_id,
            rebroadcast,
        } => {
            return Ok(Some(Command::Reconcile {
                meta_config: configured_path()?,
                operation_id: operation_id.clone(),
                rebroadcast: *rebroadcast,
            }));
        }
        Action::Recover {
            replace_reserve,
            quarantine_source,
            operation_id,
        } => {
            let meta_config = configured_path()?;
            return Ok(Some(if *replace_reserve || *quarantine_source {
                Command::OfflineRecovery {
                    meta_config,
                    operation_id: operation_id
                        .context("missing offline recovery operation ID")?
                        .to_string(),
                    quarantine_source: *quarantine_source,
                }
            } else {
                Command::Recover { meta_config }
            }));
        }
        Action::RecoverExpired { operation_id } => {
            return Ok(Some(Command::RecoverExpired {
                meta_config: configured_path()?,
                operation_id: operation_id.clone(),
            }));
        }
        _ => {}
    }
    Ok(None)
}

fn resolve_init_endpoint(
    settings: Option<&crate::rotation::config::TreasuryConfig>,
    expected: Option<&str>,
    birthday: Option<u32>,
    indexer_url_env: Option<&str>,
) -> Result<Option<String>> {
    use anyhow::{Context, ensure};
    ensure!(
        settings.is_none() || indexer_url_env.is_none(),
        "configure the indexer in the deployment file"
    );
    ensure!(
        expected.is_none(),
        "init creates a new treasury identity; omit the expected treasury ID"
    );
    let indexer_url = if birthday.is_some() {
        None
    } else if let Some(t) = settings {
        Some(t.indexer_endpoint(|name| std::env::var(name).ok())?)
    } else if let Some(name) = indexer_url_env {
        Some(std::env::var(name).ok().with_context(|| {
            let name = crate::config_io::diagnostic_env_name(name);
            format!("missing birthday indexer environment variable {name}")
        })?)
    } else {
        None
    };
    Ok(indexer_url)
}

fn resolve_administrative_identity(
    action: &Action,
    state_dir: &std::path::Path,
    expected: Option<String>,
) -> Result<String> {
    use anyhow::ensure;
    let treasury_id = if let Some(expected) = expected {
        let actual = crate::rotation::store::treasury_id(state_dir)?;
        ensure!(
            expected == actual,
            "treasury ID does not match state (state identity mismatch); use the treasury_id from `wallet status` (it is a UUID, not an account number)"
        );
        expected
    } else if matches!(
        action,
        Action::Status { .. } | Action::Addresses | Action::Notes { .. }
    ) {
        String::new()
    } else {
        crate::rotation::store::treasury_id(state_dir)?
    };
    Ok(treasury_id)
}

enum Command {
    Preview {
        meta_config: PathBuf,
    },
    Rename {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: String,
        old: String,
        new: String,
    },
    Notes {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: Option<String>,
        txid: Option<String>,
    },
    Recover {
        meta_config: PathBuf,
    },
    OfflineRecovery {
        meta_config: PathBuf,
        operation_id: String,
        quarantine_source: bool,
    },
    Bootstrap {
        meta_config: PathBuf,
    },
    /// Release an expired operation only after proving canonical absence and unspent inputs.
    RecoverExpired {
        meta_config: PathBuf,
        operation_id: String,
    },
    /// Close proven-unprepared work without authorizing a new funding attempt.
    RecoverUnprepared {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: String,
        job_id: String,
    },
    /// Back up encrypted wallet, EVM keys, journals and encryption key offline.
    Backup {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: String,
        /// New owner-only directory; existing destinations are never overwritten.
        destination: PathBuf,
    },
    /// Reconcile an existing durable transaction; never constructs a replacement.
    Reconcile {
        meta_config: PathBuf,
        operation_id: String,
        /// May submit the SAME saved bytes while quote deadline and expiry permit.
        rebroadcast: bool,
    },
    /// Sync an existing treasury using its deployment settings; no API specs are loaded.
    Sync {
        meta_config: PathBuf,
        /// Internal supervisor lifetime pipe; EOF cancels and checkpoints sync.
        qualification_parent_stdin: bool,
    },
    /// Read last persisted metadata and an optional authenticated receive address.
    Status {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: Option<String>,
    },
    /// Initialize an encrypted treasury; discover a new wallet birthday unless supplied.
    Init {
        state_dir: PathBuf,
        key_file: PathBuf,
        /// Required for imports; an explicit height keeps initialization offline.
        birthday: Option<u32>,
        /// Resolved birthday indexer URL; standalone initialization may use its default.
        indexer_url: Option<String>,
        /// Owner-only mnemonic file; omit to generate a new seed inside zingolib.
        mnemonic_file: Option<PathBuf>,
    },
    /// Display existing receive addresses without deriving new ones or contacting the network.
    Addresses {
        state_dir: PathBuf,
        key_file: PathBuf,
        /// Optional identity check; defaults to the treasury UUID stored in this state.
        treasury_id: Option<String>,
    },
    /// Derive and durably save a NEW shielded receive address, offline. Use addresses to display existing ones.
    Address {
        state_dir: PathBuf,
        key_file: PathBuf,
        treasury_id: String,
    },
}
#[derive(serde::Serialize)]
struct RenameOutput {
    old_name: String,
    new_name: String,
    group_id: String,
}

pub async fn run(args: WalletArgs) -> Result<()> {
    run_args(args, crate::rotation::store::TreasuryNetwork::Mainnet).await
}
async fn run_args(
    args: WalletArgs,
    network: crate::rotation::store::TreasuryNetwork,
) -> Result<()> {
    let json = match &args.command {
        Action::Init { json, .. }
        | Action::Sync { json, .. }
        | Action::Status { json }
        | Action::Rename { json, .. }
        | Action::Preview { json }
        | Action::Bootstrap { json } => *json,
        _ => true,
    };
    let policy = network_override(&args)?;
    let command = resolve_args_with_network(args, policy.as_ref())?;
    if let Command::Preview { meta_config } = command {
        let report = preview::report(&meta_config, policy.as_ref())?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", report.human());
        }
        anyhow::ensure!(
            report.startup_conflicts.is_empty(),
            "wallet preview found managed/static name conflicts that prevent startup"
        );
        return Ok(());
    }
    if let Command::Rename {
        state_dir,
        key_file,
        treasury_id,
        old,
        new,
    } = command
    {
        let result = tokio::task::spawn_blocking(move || {
            let mut store =
                crate::rotation::store::Store::open(&state_dir, &key_file, &treasury_id)?;
            let id = store.rename_capacity_group(&old, &new)?;
            Ok::<_, anyhow::Error>(RenameOutput {
                old_name: old,
                new_name: new,
                group_id: id,
            })
        })
        .await??;
        if json {
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            println!(
                "Renamed wallet group {} to {} (unchanged UUID: {}). Update configuration references before restarting serving.",
                result.old_name, result.new_name, result.group_id
            );
        }
        return Ok(());
    }
    if let Command::Sync {
        meta_config,
        qualification_parent_stdin,
    } = command
    {
        return sync::run(
            meta_config,
            network,
            qualification_parent_stdin,
            json,
            policy.as_ref(),
        )
        .await;
    }
    if let Command::Bootstrap { meta_config } = command {
        let summary =
            crate::deployment::bootstrap_wallets_with_network(&meta_config, policy.as_ref())
                .await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        } else {
            print!("{}", output::bootstrap(&summary));
        }
        return Ok(());
    }
    if let Command::Recover { meta_config } = command {
        return recover_funding(meta_config, network, policy.as_ref()).await;
    }
    if let Command::OfflineRecovery {
        meta_config,
        operation_id,
        quarantine_source,
    } = command
    {
        return offline_recovery(meta_config, operation_id, network, quarantine_source).await;
    }
    if let Command::Status {
        state_dir,
        key_file,
        treasury_id,
    } = command
    {
        return show_status(state_dir, key_file, treasury_id, json).await;
    }
    if let Command::Notes {
        state_dir,
        key_file,
        treasury_id,
        txid,
    } = command
    {
        let output = tokio::task::spawn_blocking(move || {
            crate::treasury::inspect_notes(
                &state_dir,
                &key_file,
                treasury_id.as_deref(),
                txid.as_deref(),
            )
        })
        .await??;
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    if let Command::Addresses {
        state_dir,
        key_file,
        treasury_id,
    } = command
    {
        let output =
            crate::treasury::Treasury::inspect_addresses(state_dir, key_file, treasury_id).await?;
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    if let Command::Backup {
        state_dir,
        key_file,
        treasury_id,
        destination,
    } = command
    {
        tokio::task::spawn_blocking(move || {
            let store = crate::rotation::store::Store::open(&state_dir, &key_file, &treasury_id)?;
            store.backup(&destination)
        })
        .await??;
        println!("{}", serde_json::json!({"backup_complete":true}));
        return Ok(());
    }
    if let Command::RecoverUnprepared {
        state_dir,
        key_file,
        treasury_id,
        job_id,
    } = command
    {
        tokio::task::spawn_blocking(move || {
            let mut store =
                crate::rotation::store::Store::open(&state_dir, &key_file, &treasury_id)?;
            store.close_unprepared_funding(&job_id)
        })
        .await??;
        println!("{}", serde_json::json!({"funding_attempt_closed":true}));
        return Ok(());
    }
    let initializing = matches!(&command, Command::Init { .. });
    let treasury = execute_wallet_command(command, network, policy.as_ref()).await?;
    if initializing && !json {
        let addresses = treasury.addresses().await?;
        let address = addresses[0]["encoded_address"]
            .as_str()
            .context("initialized wallet has no primary receive address")?;
        treasury.close().await?;
        println!(
            "Zcash wallet initialized.\n\nPrimary ZEC address:\n{address}\n\nSend ZEC to this address to fund your wallet."
        );
        return Ok(());
    }
    let report = async {
        serde_json::to_string_pretty(&serde_json::json!({
            "state":treasury.status().await?, "receive_addresses":treasury.addresses().await?
        }))
        .map_err(anyhow::Error::from)
    }
    .await
    .context("wallet work may have completed; journals preserved; status report unavailable");
    treasury.close().await?;
    println!("{}", report?);
    Ok(())
}

async fn show_status(
    state_dir: PathBuf,
    key_file: PathBuf,
    treasury_id: Option<String>,
    json: bool,
) -> Result<()> {
    let metadata = |state_dir: PathBuf, treasury_id: Option<String>| {
        tokio::task::spawn_blocking(move || {
            crate::rotation::store::preview_status(&state_dir, treasury_id.as_deref())
        })
    };
    if json {
        let status = metadata(state_dir, treasury_id).await??;
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    let inspected =
        crate::treasury::Treasury::inspect_status(state_dir.clone(), key_file, treasury_id.clone())
            .await
            .ok();
    let (status, addresses, balances) = match inspected {
        Some(inspected) => inspected,
        None => (
            metadata(state_dir, treasury_id).await??,
            serde_json::Value::Null,
            None,
        ),
    };
    print!("{}", output::status(&status, balances.as_ref()));
    if let Some(address) = addresses[0]["encoded_address"].as_str() {
        println!("\nPrimary shielded ZEC receive address:\n{address}");
    } else {
        println!(
            "\nPrimary shielded ZEC receive address: unavailable (requires a readable wallet key and saved snapshot)"
        );
    }
    Ok(())
}

async fn execute_wallet_command(
    command: Command,
    network: crate::rotation::store::TreasuryNetwork,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<crate::treasury::Treasury> {
    use crate::treasury::Treasury;
    let treasury = match command {
        Command::RecoverExpired {
            meta_config,
            operation_id,
        } => recover_expired(meta_config, operation_id, network, policy).await?,

        Command::Reconcile {
            meta_config,
            operation_id,
            rebroadcast,
        } => reconcile(meta_config, operation_id, rebroadcast, network, policy).await?,

        Command::Sync { .. } => unreachable!("sync owns its per-asset output"),

        Command::Init {
            state_dir,
            key_file,
            birthday,
            indexer_url,
            mnemonic_file,
        } => init(state_dir, key_file, birthday, indexer_url, mnemonic_file).await?,

        Command::Address {
            state_dir,
            key_file,
            treasury_id,
        } => {
            let mut treasury = Treasury::open(state_dir, key_file, treasury_id).await?;
            treasury.derive_address().await?;
            treasury
        }
        Command::Bootstrap { .. }
        | Command::Preview { .. }
        | Command::Rename { .. }
        | Command::Notes { .. }
        | Command::Addresses { .. }
        | Command::Status { .. }
        | Command::Backup { .. }
        | Command::RecoverUnprepared { .. }
        | Command::OfflineRecovery { .. }
        | Command::Recover { .. } => {
            unreachable!()
        }
    };
    Ok(treasury)
}

async fn recover_funding(
    path: PathBuf,
    network: crate::rotation::store::TreasuryNetwork,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<()> {
    let config = read_deployment(&path, policy).await?;
    let allow_new_attempt = config
        .funding
        .as_ref()
        .is_some_and(|funding| funding.auto_fund);
    let wallets = config.validate()?.wallets;
    let (mut treasury, settings) = configured_from_deployment(&path, network, &config).await?;
    let indexer = settings.indexer_endpoint(|name| std::env::var(name).ok())?;
    let mut sender = crate::treasury::submission::GrpcSubmission::with_network(
        indexer.clone(),
        indexer,
        network,
    )?;
    let stop = tokio_util::sync::CancellationToken::new();
    let result = finish_on_shutdown(
        "wallet_recovery",
        &stop,
        funding_recovery_reports(&mut treasury, &mut sender, &stop, |job| {
            allow_new_attempt
                && wallets
                    .get(&job.pool_name)
                    .is_some_and(crate::rotation::config::WalletConfig::managed)
        }),
    )
    .await;
    if result
        .as_ref()
        .is_err_and(|e| e.is::<crate::server::ForcedShutdown>())
    {
        return result.map(|_| ());
    }
    treasury.close().await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({"recovery":result?}))?
    );
    Ok(())
}

pub(crate) async fn funding_recovery_reports(
    treasury: &mut crate::treasury::Treasury,
    sender: &mut impl crate::rotation::transaction::TransactionSubmission,
    stop: &tokio_util::sync::CancellationToken,
    allow_new_attempt: impl Fn(&crate::rotation::store::funding::FundingJob) -> bool,
) -> Result<Vec<serde_json::Value>> {
    use crate::treasury::recovery::{
        RecoveryOutcome, local_funding_recovery_outcome, shared_recovery_failure,
    };

    let store = treasury.store_handle();
    let ids = store.call(|s| s.funding_recovery_ids()).await?;
    let mut reports = Vec::new();
    for id in ids {
        if stop.is_cancelled() {
            break;
        }
        let id = match id {
            Ok(id) => id,
            Err(rowid) => {
                reports.push(serde_json::json!({
                    "job_rowid":rowid,
                    "outcome":RecoveryOutcome::OperatorRequired("malformed_funding_inventory"),
                }));
                continue;
            }
        };
        let lookup = id.clone();
        let job = store
            .call(move |s| match s.funding_job(&lookup) {
                Ok(Some(job)) => Ok(Ok(job)),
                Ok(None) => Ok(Err((
                    s.funding_current_operation(&lookup)?,
                    RecoveryOutcome::OperatorRequired("malformed_funding_inventory"),
                ))),
                Err(error) => {
                    let outcome = local_funding_recovery_outcome(&error).ok_or(error)?;
                    Ok(Err((s.funding_current_operation(&lookup)?, outcome)))
                }
            })
            .await?;
        let job = match job {
            Ok(job) => job,
            Err((operation, outcome)) => {
                reports.push(
                    serde_json::json!({"job_id":id, "operation_id":operation, "outcome":outcome}),
                );
                continue;
            }
        };
        let result = match treasury.recovery_needed(&job).await {
            Ok(false) => continue,
            Ok(true) => {
                treasury
                    .recover_funding_job(id.clone(), allow_new_attempt(&job), sender, stop)
                    .await
            }
            Err(error) => Ok(local_funding_recovery_outcome(&error).ok_or(error)?),
        };
        let outcome = match result {
            Ok(outcome) => serde_json::to_value(outcome)?,
            Err(error) => {
                if let Some(outcome) = local_funding_recovery_outcome(&error) {
                    serde_json::to_value(outcome)?
                } else if shared_recovery_failure(&error) {
                    return Err(error);
                } else {
                    serde_json::json!({
                        "status":"check_failed",
                        "reason":crate::treasury::diagnostics::sync_failure(&error),
                    })
                }
            }
        };
        reports.push(serde_json::json!({
            "job_id":id, "operation_id":job.operation_id, "pool_name":job.pool_name,
            "previous_error":job.last_error, "outcome":outcome,
        }));
    }
    anyhow::ensure!(
        !stop.is_cancelled(),
        "wallet recovery interrupted; accepted recovery results retained"
    );
    Ok(reports)
}

fn local_treasury(path: &std::path::Path) -> Result<crate::rotation::config::TreasuryConfig> {
    #[derive(serde::Deserialize)]
    struct OfflineConfig {
        version: u32,
        treasury: crate::rotation::config::TreasuryConfig,
    }
    let config: OfflineConfig =
        crate::config_io::parse_toml(&std::fs::read_to_string(path).with_context(|| {
            format!("failed to read deployment config file '{}'", path.display())
        })?)
        .context("invalid meta-config")?;
    anyhow::ensure!(config.version == 1, "unsupported deployment version");
    let mut settings = config.treasury;
    settings.validate_shared()?;
    settings.resolve(path);
    Ok(settings)
}

async fn offline_recovery(
    path: PathBuf,
    operation_id: String,
    network: crate::rotation::store::TreasuryNetwork,
    quarantine_source: bool,
) -> Result<()> {
    let result = tokio::task::spawn_blocking(move || {
        let settings = local_treasury(&path)?;
        let mut store = crate::rotation::store::Store::open_with_network(
            &settings.state_dir,
            &settings.key_file,
            &settings.runtime_id()?,
            network,
        )?;
        if quarantine_source {
            let changed = store.quarantine_source(&operation_id)?;
            return Ok(serde_json::json!({
                "operation_id": operation_id,
                "status": if changed { "quarantined" } else { "already_quarantined" },
                "message": "The SDK may select unknown inputs again if its current wallet snapshot does not track them.",
            }));
        }
        let (receipt, pool_name, status) = store.release_reserve(&operation_id)?;
        Ok::<_, anyhow::Error>(serde_json::json!({
            "operation_id": operation_id,
            "released_operation_id": receipt.operation_id,
            "job_id": receipt.job_id,
            "pool_name": pool_name,
            "status": status,
            "message": "The original swap and a future replacement can both settle and consume treasury funds.",
        }))
    })
    .await??;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn recover_expired(
    meta_config: PathBuf,
    operation_id: String,
    network: crate::rotation::store::TreasuryNetwork,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<crate::treasury::Treasury> {
    let (mut treasury, _) = configured(&meta_config, network, policy).await?;
    let stop = tokio_util::sync::CancellationToken::new();
    let result = finish_on_shutdown(
        "wallet_command",
        &stop,
        treasury.recover_expired(operation_id, &stop),
    )
    .await;
    if let Err(error) = result {
        if error.is::<crate::server::ForcedShutdown>() {
            return Err(error);
        }
        treasury.close().await?;
        return Err(error);
    }
    Ok(treasury)
}

async fn reconcile(
    meta_config: PathBuf,
    operation_id: String,
    rebroadcast: bool,
    network: crate::rotation::store::TreasuryNetwork,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<crate::treasury::Treasury> {
    let (mut treasury, settings) = configured(&meta_config, network, policy).await?;
    let indexer = settings.indexer_endpoint(|name| std::env::var(name).ok())?;
    // Read-only reconciliation needs no submission secret.
    let submission = if rebroadcast {
        settings.submission_endpoint(|name| std::env::var(name).ok())?
    } else {
        indexer.clone()
    };
    let mut sender =
        crate::treasury::submission::GrpcSubmission::with_network(submission, indexer, network)?;
    let stop = tokio_util::sync::CancellationToken::new();
    let result = {
        let work = async {
            let presence = treasury
                .reconcile_prepared(operation_id.clone(), &mut sender, &stop)
                .await?;
            if rebroadcast
                && !matches!(
                    presence,
                    crate::rotation::transaction::TransactionPresence::Confirmed { .. }
                )
            {
                treasury
                    .submit_prepared(operation_id, &mut sender, true, &stop)
                    .await?;
            }
            anyhow::Ok(())
        };
        finish_on_shutdown("wallet_command", &stop, work).await
    };
    if let Err(error) = result {
        if error.is::<crate::server::ForcedShutdown>() {
            return Err(error);
        }
        treasury.close().await?;
        return Err(error);
    }
    Ok(treasury)
}

async fn init(
    state_dir: PathBuf,
    key_file: PathBuf,
    birthday: Option<u32>,
    indexer_url: Option<String>,
    mnemonic_file: Option<PathBuf>,
) -> Result<crate::treasury::Treasury> {
    anyhow::ensure!(
        !state_dir.exists() && !key_file.exists(),
        "treasury state or key already exists; init only creates a new wallet. Use `wallet addresses --state-dir PATH --key-file PATH` to display existing receive addresses, or `wallet status --state-dir PATH` for its treasury ID"
    );
    tracing::info!("wallet init: new state and key locations verified");
    // Imports must never infer a recent birthday and skip historical funds.
    anyhow::ensure!(
        mnemonic_file.is_none() || birthday.is_some(),
        "seed import requires --birthday"
    );
    let birthday = match birthday {
        Some(height) => {
            tracing::info!(
                birthday = height,
                "wallet init: using explicit birthday; indexer discovery skipped"
            );
            height
        }
        None => {
            let endpoint = if let Some(endpoint) = indexer_url {
                endpoint
            } else {
                match std::env::var("ZCASH_INDEXER_URL") {
                    Ok(endpoint) => endpoint,
                    Err(std::env::VarError::NotPresent) => {
                        crate::treasury::birthday::DEFAULT_INDEXER.into()
                    }
                    Err(_) => {
                        anyhow::bail!("invalid birthday indexer environment variable")
                    }
                }
            };
            crate::treasury::birthday::discover(&endpoint).await?
        }
    };
    let seed = if let Some(path) = mnemonic_file {
        tracing::info!("wallet init: validating and reading mnemonic file");
        use std::io::Read;
        let mut file =
            crate::private_fs::open_file(&path, false).context("opening private mnemonic file")?;
        let mut seed = zeroize::Zeroizing::new(String::new());
        file.read_to_string(&mut seed)
            .context("reading mnemonic file")?;
        Some(seed)
    } else {
        None
    };
    tracing::info!("wallet init: preparing state parent directory");
    if let Some(parent) = state_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
    }
    crate::treasury::Treasury::create(state_dir, key_file, birthday, seed).await
}

async fn configured(
    path: &std::path::Path,
    network: crate::rotation::store::TreasuryNetwork,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<(
    crate::treasury::Treasury,
    crate::rotation::config::TreasuryConfig,
)> {
    let config = read_deployment(path, policy).await?;
    configured_from_deployment(path, network, &config).await
}

async fn configured_from_deployment(
    path: &std::path::Path,
    network: crate::rotation::store::TreasuryNetwork,
    config: &crate::deployment::MetaConfig,
) -> Result<(
    crate::treasury::Treasury,
    crate::rotation::config::TreasuryConfig,
)> {
    crate::network::install(config.network.clone())?;
    anyhow::ensure!(config.version == 1, "unsupported deployment version");
    let mut settings = config.treasury.clone().context("missing [treasury]")?;
    settings.validate()?;
    settings.resolve(path);
    let endpoint = settings.indexer_endpoint(|name| std::env::var(name).ok())?;
    let sync = crate::treasury::SyncSettings::new(endpoint, settings.confirmations)?;
    let mut treasury = crate::treasury::Treasury::open_with_network(
        settings.state_dir.clone(),
        settings.key_file.clone(),
        settings.runtime_id()?,
        network,
    )
    .await?;
    treasury.configure_sync(sync);
    Ok((treasury, settings))
}

async fn read_deployment(
    path: &std::path::Path,
    policy: Option<&crate::network::NetworkConfig>,
) -> Result<crate::deployment::MetaConfig> {
    crate::deployment::MetaConfig::parse_with_network(
        &tokio::fs::read_to_string(path).await.with_context(|| {
            format!("failed to read deployment config file '{}'", path.display())
        })?,
        policy,
    )
}

pub(crate) async fn finish_on_shutdown<T>(
    stage: &'static str,
    stop: &tokio_util::sync::CancellationToken,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let mut signals = crate::shutdown::ShutdownSignals::new()?;
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => result,
        signal = signals.recv() => { stop.cancel(); let result = crate::server::drain_or_force(stage, work, &mut signals).await; signal?; result }
    }
}

// The only non-mainnet CLI adapter exists in the unit-test executable. Enabling
// zcash-regtest on the shipped executable does not enable this entry point.
#[cfg(all(test, feature = "zcash-regtest"))]
#[tokio::test]
#[ignore = "subprocess helper invoked by treasury::regtest::recovery_cli_lifecycle"]
async fn regtest_command_child() {
    let arguments: Vec<String> = serde_json::from_str(
        &std::env::var("TREAZURY_TEST_WALLET_ARGS").expect("fixture arguments"),
    )
    .unwrap();
    let result = match WalletArgs::try_parse_from(arguments) {
        Ok(args) => run_args(args, crate::rotation::store::TreasuryNetwork::Regtest).await,
        Err(error) => Err(error.into()),
    };
    if let Err(error) = result {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(all(test, unix))]
mod shutdown_tests {
    use super::*;

    #[test]
    fn signal_drain_child() {
        let Ok(directory) = std::env::var("X402_TEST_WALLET_DRAIN") else {
            return;
        };
        let directory = PathBuf::from(directory);
        let stage = match std::env::var("X402_TEST_DRAIN_STAGE").unwrap().as_str() {
            "bootstrap" => "bootstrap",
            "signal_handoff" => "signal_handoff",
            _ => "wallet_command",
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(async {
            // A separate runtime worker witnesses signal delivery while the
            // drain work deliberately holds its current poll behind stdin.
            let mut witness =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
            let witness_directory = directory.clone();
            tokio::spawn(async move {
                for marker in ["first_observed", "second_observed"] {
                    witness.recv().await.unwrap();
                    std::fs::write(witness_directory.join(marker), "observed").unwrap();
                }
            });
            let stop = tokio_util::sync::CancellationToken::new();
            let (_retain, receive) = std::sync::mpsc::channel::<()>();
            let blocked = tokio::task::spawn_blocking(move || {
                let _ = receive.recv();
            });
            if stage == "signal_handoff" {
                let mut signals = crate::shutdown::ShutdownSignals::new()?;
                std::fs::write(directory.join("ready"), "ready").unwrap();
                signals.recv().await?;
                std::fs::write(directory.join("draining"), "accepted work retained").unwrap();
                // Hold the handoff before the force receiver's first poll.
                // The witness proves that the second signal was broadcast,
                // rather than merely sent, before the parent releases us.
                use std::io::Read as _;
                std::io::stdin().read_exact(&mut [0]).unwrap();
                return crate::server::drain_or_force(
                    stage,
                    async {
                        blocked.await.unwrap();
                        Ok(())
                    },
                    &mut signals,
                )
                .await;
            }
            finish_on_shutdown(stage, &stop, async {
                // Production registration precedes even the first work poll.
                std::fs::write(directory.join("ready"), "ready").unwrap();
                stop.cancelled().await;
                std::fs::write(directory.join("draining"), "accepted work retained").unwrap();
                // The parent sends the second signal and confirms its broadcast
                // before allowing this poll to return. Re-registering a force
                // receiver after this point would miss that signal.
                use std::io::Read as _;
                std::io::stdin().read_exact(&mut [0]).unwrap();
                blocked.await.unwrap();
                Ok(())
            })
            .await
        });
        assert!(result.unwrap_err().is::<crate::server::ForcedShutdown>());
        eprintln!("{}", crate::server::FORCE_SHUTDOWN_MESSAGE);
        // The executable's finish() separately tests immediate exit with an
        // owned blocking worker. Do not join this deliberately blocked fixture.
        std::process::exit(17);
    }

    #[tokio::test]
    async fn wallet_and_bootstrap_drain_accept_a_second_signal() {
        use std::{process::Stdio, time::Duration};
        use tokio::io::AsyncWriteExt;
        for stage in ["wallet_command", "bootstrap", "signal_handoff"] {
            let dir = tempfile::tempdir().unwrap();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "wallet_cli::shutdown_tests::signal_drain_child",
                    "--nocapture",
                ])
                .env("X402_TEST_WALLET_DRAIN", dir.path())
                .env("X402_TEST_DRAIN_STAGE", stage)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            for (marker, send_signal) in [
                ("ready", true),
                ("first_observed", false),
                ("draining", true),
                ("second_observed", false),
            ] {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !dir.path().join(marker).exists() {
                        assert!(
                            child.try_wait().unwrap().is_none(),
                            "child stopped before {marker}"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                if send_signal {
                    assert!(
                        std::process::Command::new("/bin/kill")
                            .args(["-TERM", &child.id().unwrap().to_string()])
                            .status()
                            .unwrap()
                            .success()
                    );
                }
            }
            child.stdin.take().unwrap().write_all(b"x").await.unwrap();
            let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(output.status.code(), Some(17));
            assert!(
                String::from_utf8(output.stderr)
                    .unwrap()
                    .contains(crate::server::FORCE_SHUTDOWN_MESSAGE)
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("draining")).unwrap(),
                "accepted work retained"
            );
        }
    }
}

#[cfg(test)]
#[path = "wallet_cli/resolution_tests.rs"]
mod resolution_tests;

#[cfg(test)]
mod notes_resolution_tests {
    use super::*;

    #[test]
    fn notes_routes_offline_without_opening_state_or_resolving_endpoints() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("must-not-be-created");
        let txid = "ab".repeat(32);
        let args = WalletArgs::try_parse_from([
            "wallet",
            "notes",
            "--state-dir",
            state.to_str().unwrap(),
            "--txid",
            &txid,
        ])
        .unwrap();
        let command = resolve_args(args).unwrap();
        let Command::Notes {
            state_dir,
            key_file,
            treasury_id,
            txid: selected,
        } = command
        else {
            panic!("notes resolved to a mutating command");
        };
        assert_eq!(state_dir, state);
        assert_eq!(key_file, state.join("wallet.key"));
        assert_eq!(treasury_id, None);
        assert_eq!(selected, Some(txid));
        assert!(!state.exists());
    }
}
