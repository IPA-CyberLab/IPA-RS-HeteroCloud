use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
    time::Duration,
};

use chrono::{DateTime, FixedOffset, SecondsFormat};
use clap::{Args, Subcommand, ValueEnum};
use reqwest::{
    Client, Method, Response, StatusCode, Url,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep, timeout_at};
use uuid::Uuid;

use crate::CliError;

const USER_AGENT: &str = concat!("heterocloud-cli/", env!("CARGO_PKG_VERSION"));
const API_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum ApiOutputFormat {
    #[default]
    Json,
    Table,
}

#[derive(Debug, Args)]
pub struct AuditArgs {
    #[command(subcommand)]
    pub command: AuditCommand,
}

#[derive(Debug, Subcommand)]
pub enum AuditCommand {
    /// Read one page of events, newest first.
    List {
        /// Inclusive RFC 3339 timestamp.
        #[arg(long)]
        start_time: Option<DateTime<FixedOffset>>,
        /// Exclusive RFC 3339 timestamp.
        #[arg(long)]
        end_time: Option<DateTime<FixedOffset>>,
        /// Exact action name, such as flash:UpdateInstance.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        action: Option<String>,
        /// Filter by authorization decision.
        #[arg(long, value_parser = ["allow", "deny", "error"])]
        decision: Option<String>,
        /// Exact actor principal UUID.
        #[arg(long)]
        principal_id: Option<Uuid>,
        /// Exact resource as recorded in the audit event.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        resource: Option<String>,
        /// Maximum number of events on this page.
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
        /// Continue from a previous next_cursor using the same filters.
        #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
        cursor: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(Debug, Args)]
pub struct FlashArgs {
    #[command(subcommand)]
    pub command: FlashCommand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerMode {
    Disabled,
    #[value(alias = "same_organization")]
    SameOrganization,
    Selected,
    All,
}

#[derive(Debug, Args)]
pub struct PublicPeersArgs {
    #[arg(value_name = "SERVICE_ID")]
    id: Uuid,
    /// Permit clients of this public TCP/UDP endpoint.
    #[arg(long, value_enum)]
    ingress: Option<PeerMode>,
    /// Repeat for each client service in selected mode.
    #[arg(long, requires = "ingress", value_delimiter = ',')]
    ingress_service: Vec<Uuid>,
    /// Permit connections to other public TCP/UDP endpoints.
    #[arg(long, value_enum)]
    egress: Option<PeerMode>,
    /// Repeat for each server in selected mode.
    #[arg(long, requires = "egress", value_delimiter = ',')]
    egress_service: Vec<Uuid>,
}

fn public_peer_settings(spec: &Value) -> Value {
    let rule = |key: &str| {
        spec["public_peers"]
            .get(key)
            .cloned()
            .unwrap_or_else(|| json!({"mode":"disabled"}))
    };
    json!({"ingress":rule("ingress"),"egress":rule("egress")})
}

impl PublicPeersArgs {
    fn update(&self, spec: &Value, generation: i64) -> Result<Option<Value>, CliError> {
        let mut peers = public_peer_settings(spec);
        if self.ingress.is_none() && self.egress.is_none() {
            return Ok(None);
        }
        for (key, mode, ids) in [
            ("ingress", self.ingress, &self.ingress_service),
            ("egress", self.egress, &self.egress_service),
        ] {
            let Some(mode) = mode else { continue };
            let mut unique = std::collections::BTreeSet::new();
            if (mode == PeerMode::Selected) == ids.is_empty()
                || ids.len() > 64
                || ids.iter().any(|id| id.is_nil() || !unique.insert(*id))
            {
                return Err(CliError::InvalidManifest(format!(
                    "--{key} selected requires 1 to 64 distinct non-nil --{key}-service IDs. Omit IDs in other modes."
                )));
            }
            peers[key] = json!({"mode":mode});
            if !ids.is_empty() {
                peers[key]["service_ids"] = json!(ids);
            }
        }
        Ok(Some(
            json!({"expected_generation":generation,"public_peers":peers}),
        ))
    }
}

async fn execute_public_peers(
    args: PublicPeersArgs,
    settings: ApiSettings,
) -> Result<(), CliError> {
    let format = settings.output;
    let client = ApiClient::new(settings)?;
    let kind = ServiceKind::Flash;
    let mut service = client
        .get(kind, args.id)
        .await?
        .ok_or_else(|| not_found(args.id))?;
    ensure_provider(kind, &service)?;
    if let Some(update) = args.update(&service.spec, service.generation)? {
        service = serde_json::from_value(
            client
                .send_json(
                    Method::PUT,
                    client.service_url(kind, args.id)?,
                    Some(&update),
                )
                .await?,
        )?;
        ensure_provider(kind, &service)?;
    }
    let peers = public_peer_settings(&service.spec);
    match format {
        ApiOutputFormat::Json => println!("{}", serde_json::to_string_pretty(&peers)?),
        ApiOutputFormat::Table => {
            for key in ["ingress", "egress"] {
                let mode = peers[key]["mode"].as_str().unwrap_or("disabled");
                let ids = peers[key]["service_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(",");
                println!("{key}\t{mode}\t{ids}");
            }
        }
    }
    Ok(())
}

#[derive(Debug, Subcommand)]
pub enum FlashCommand {
    /// Show public Flash peer rules or change one or both directions.
    PublicPeers(PublicPeersArgs),
    /// Open an SSH session to a Flash service using an assigned public key.
    Ssh {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        /// Path to the local SSH private key.
        #[arg(short = 'i', long)]
        identity_file: Option<PathBuf>,
        /// Use a specific OpenSSH known-hosts file for host-key verification.
        #[arg(long)]
        known_hosts_file: Option<PathBuf>,
        /// Command to run instead of an interactive shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Internal SSH ProxyCommand transport over HTTPS.
    #[command(hide = true)]
    SshProxy { id: Uuid },
    /// List service containers or read a container's recent workload logs.
    Logs {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        /// Container name from an earlier logs request without --pod.
        #[arg(long)]
        pod: Option<String>,
        /// Read the previous terminated container, if available.
        #[arg(long, requires = "pod")]
        previous: bool,
        /// Maximum number of lines to read, from 1 to 500 (default 500).
        #[arg(long, requires = "pod", value_parser = clap::value_parser!(u16).range(1..=500))]
        tail_lines: Option<u16>,
        /// Read logs since this RFC 3339 timestamp, at whole-second precision.
        #[arg(long, requires = "pod")]
        since_time: Option<DateTime<FixedOffset>>,
    },
    /// List immutable deployment history (without historical environment values).
    Revisions { id: Uuid },
    /// Show resource, startup, capacity and recovery notifications.
    Events { id: Uuid },
    /// Check placement for a new, edited, or stopped Flash service without reserving resources.
    Preflight {
        #[arg(value_name = "SERVICE_ID", required_unless_present = "file")]
        id: Option<Uuid>,
        /// The same JSON manifest used by create or update. Omit to check the stored configuration.
        #[arg(long)]
        file: Option<String>,
    },
    /// Restore execution settings from a healthy revision; retain current access controls and data.
    Rollback {
        id: Uuid,
        #[arg(long)]
        generation: i64,
        #[arg(long)]
        expected_generation: Option<i64>,
        #[arg(long)]
        no_wait: bool,
    },
    /// Configure scheduled disk backups, retention and restore verification.
    BackupPolicy {
        #[command(subcommand)]
        command: FlashBackupPolicyCommand,
    },
    /// Back up persistent disks and restore into a new stopped private service.
    Backups {
        #[command(subcommand)]
        command: FlashBackupCommand,
    },
    /// List or configure organization backup storage destinations.
    BackupDestinations {
        #[command(subcommand)]
        command: FlashBackupDestinationCommand,
    },
    /// View the Flash spending estimate or manage the organization's weekly budget.
    Budget {
        #[command(subcommand)]
        command: FlashBudgetCommand,
    },
    /// Manage custom hostnames without restarting the container.
    Domains {
        #[command(subcommand)]
        command: FlashDomainCommand,
    },
    /// Write or remove credentials for optional HTTP load balancer OIDC.
    LoadBalancerSecret {
        #[command(subcommand)]
        command: LoadBalancerSecretCommand,
    },
    /// Start a stopped service with its existing settings and persistent home.
    Start {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        #[arg(long)]
        no_wait: bool,
        /// Enqueue until capacity is available and return the request ID immediately.
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(30..=900))]
        wait_for_capacity: Option<u32>,
    },
    /// Cancel a specific queued start without deleting the service or its data.
    CancelStart {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        #[arg(value_name = "REQUEST_ID")]
        request_id: Uuid,
    },
    /// Stop all replicas and retain the service, secrets and persistent home.
    Stop {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        #[arg(long)]
        no_wait: bool,
    },
    #[command(flatten)]
    Service(ServiceCommand),
}

#[derive(Debug, Subcommand)]
pub enum FlashBudgetCommand {
    /// Show this week's estimate, price and configured budget.
    Get,
    /// Read currency, amount_microunits and warning_percentage as JSON.
    Set {
        #[arg(short, long, default_value = "-", value_name = "PATH")]
        file: String,
    },
    /// Remove the budget without changing usage limits.
    Delete {
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum FlashBackupCommand {
    /// Restore a disposable isolated disk, verify reads, and clean it up.
    Verify {
        id: Uuid,
        #[arg(long)]
        no_wait: bool,
    },
    List {
        #[arg(long)]
        service_id: Option<Uuid>,
    },
    Get {
        id: Uuid,
    },
    Create {
        service_id: Uuid,
        #[arg(long)]
        name: String,
        #[arg(long)]
        request_id: Option<Uuid>,
        /// Omit for the managed Syouyu destination.
        #[arg(long)]
        destination_id: Option<Uuid>,
        #[arg(long)]
        no_wait: bool,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        no_wait: bool,
    },
    Restore {
        id: Uuid,
        #[arg(long)]
        project_id: Uuid,
        #[arg(long)]
        name: String,
        #[arg(long)]
        request_id: Option<Uuid>,
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum FlashBackupDestinationCommand {
    List,
    /// Read S3 settings and credentials as JSON from stdin or a private file.
    Create {
        #[arg(short, long, default_value = "-", value_name = "PATH")]
        file: String,
    },
    /// Read replacement access_key and secret_key as JSON from stdin or a private file.
    RotateCredentials {
        id: Uuid,
        #[arg(short, long, default_value = "-", value_name = "PATH")]
        file: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum FlashBackupPolicyCommand {
    /// Enqueue an immediate policy run without changing its normal interval.
    Run {
        id: Uuid,
    },
    Get {
        id: Uuid,
    },
    /// JSON: enabled, interval_seconds (3600..604800), retention_count (1..8), verify_restore.
    Set {
        id: Uuid,
        #[arg(short, long, default_value = "-")]
        file: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum FlashDomainCommand {
    List {
        id: Uuid,
    },
    Add {
        id: Uuid,
        #[arg(long)]
        hostname: String,
    },
    Delete {
        id: Uuid,
        domain_id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum LoadBalancerSecretCommand {
    /// Read the client secret from a file or stdin, never a command line argument.
    Set {
        id: Uuid,
        name: String,
        #[arg(short, long, default_value = "-", value_name = "PATH")]
        file: String,
    },
    /// Remove a detached client secret from both credential stores.
    Delete {
        id: Uuid,
        name: String,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct IamArgs {
    #[command(subcommand)]
    pub command: IamCommand,
}
#[derive(Debug, Subcommand)]
pub enum IamCommand {
    /// Show the current user, service account, or workload identity.
    Whoami,
    ServiceAccounts {
        #[command(subcommand)]
        command: IamAccountCommand,
    },
    Policies {
        #[command(subcommand)]
        command: IamPolicyCommand,
    },
    Bindings {
        #[command(subcommand)]
        command: IamBindingCommand,
    },
    ApiKeys {
        #[command(subcommand)]
        command: IamApiKeyCommand,
    },
    /// Manage organization-wide permission sets and account assignments.
    IdentityCenter {
        #[command(subcommand)]
        command: IdentityCenterCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum IdentityCenterCommand {
    Users,
    Groups {
        #[command(subcommand)]
        command: IdentityCenterGroupCommand,
    },
    PermissionSets {
        #[command(subcommand)]
        command: IdentityCenterPermissionSetCommand,
    },
    Assignments {
        #[command(subcommand)]
        command: IdentityCenterAssignmentCommand,
    },
    /// List account assignments available to the current user.
    MyAssignments,
    /// Save a short-lived role token to a new private file.
    StartSession {
        id: Uuid,
        #[arg(long)]
        output_file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum IdentityCenterGroupCommand {
    List,
    Create {
        #[arg(long)]
        name: String,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
    AddUser {
        group: Uuid,
        user: Uuid,
    },
    RemoveUser {
        group: Uuid,
        user: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum IdentityCenterPermissionSetCommand {
    List,
    Create {
        #[arg(short, long, default_value = "-")]
        file: String,
    },
    Update {
        id: Uuid,
        #[arg(short, long, default_value = "-")]
        file: String,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum IdentityCenterAssignmentCommand {
    List,
    Create {
        #[arg(short, long, default_value = "-")]
        file: String,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Debug, Subcommand)]
pub enum IamAccountCommand {
    List,
    Create {
        #[arg(long)]
        name: String,
    },
    SetEnabled {
        id: Uuid,
        #[arg(long, action=clap::ArgAction::Set)]
        enabled: bool,
    },
}
#[derive(Debug, Subcommand)]
pub enum IamPolicyCommand {
    List,
    Create {
        #[arg(short, long, default_value = "-")]
        file: String,
    },
}
#[derive(Debug, Subcommand)]
pub enum IamBindingCommand {
    List,
    Create {
        #[arg(long)]
        principal_id: Uuid,
        #[arg(long)]
        policy_id: Uuid,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}
#[derive(Debug, Subcommand)]
pub enum IamApiKeyCommand {
    List {
        principal_id: Uuid,
    },
    Create {
        principal_id: Uuid,
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t=30, value_parser=clap::value_parser!(u16).range(1..=365))]
        expires_in_days: u16,
        /// Save the one-time response to a new private file; never print its key.
        #[arg(long)]
        output_file: PathBuf,
    },
    Revoke {
        principal_id: Uuid,
        id: Uuid,
        #[arg(long)]
        yes: bool,
    },
}

pub(crate) async fn execute_iam(args: IamArgs, settings: ApiSettings) -> Result<(), CliError> {
    let client = ApiClient::new(settings)?;
    let mut output_file = None;
    let mut role_session_output = false;
    let (method, path, body) = match args.command {
        IamCommand::Whoami => (Method::GET, "api/v1/auth/identity".into(), None),
        IamCommand::ServiceAccounts { command } => match command {
            IamAccountCommand::List => (Method::GET, "iam/principals".into(), None),
            IamAccountCommand::Create { name } => (
                Method::POST,
                "iam/principals".into(),
                Some(json!({"name":name})),
            ),
            IamAccountCommand::SetEnabled { id, enabled } => (
                Method::PATCH,
                format!("iam/principals/{id}"),
                Some(json!({"enabled":enabled})),
            ),
        },
        IamCommand::Policies { command } => match command {
            IamPolicyCommand::List => (Method::GET, "iam/policies".into(), None),
            IamPolicyCommand::Create { file } => (
                Method::POST,
                "iam/policies".into(),
                Some(read_manifest::<Value>(&file)?),
            ),
        },
        IamCommand::Bindings { command } => match command {
            IamBindingCommand::List => (Method::GET, "iam/bindings".into(), None),
            IamBindingCommand::Create {
                principal_id,
                policy_id,
            } => (
                Method::POST,
                "iam/bindings".into(),
                Some(json!({"principal_id":principal_id,"policy_id":policy_id})),
            ),
            IamBindingCommand::Delete { id, yes } => {
                require_yes(yes)?;
                (Method::DELETE, format!("iam/bindings/{id}"), None)
            }
        },
        IamCommand::ApiKeys { command } => match command {
            IamApiKeyCommand::List { principal_id } => (
                Method::GET,
                format!("iam/principals/{principal_id}/api-keys"),
                None,
            ),
            IamApiKeyCommand::Create {
                principal_id,
                name,
                expires_in_days,
                output_file: file,
            } => {
                if file.exists() {
                    return Err(CliError::InvalidManifest(
                        "output file already exists".into(),
                    ));
                }
                output_file = Some(file);
                (
                    Method::POST,
                    format!("iam/principals/{principal_id}/api-keys"),
                    Some(json!({"name":name,"expires_in_days":expires_in_days})),
                )
            }
            IamApiKeyCommand::Revoke {
                principal_id,
                id,
                yes,
            } => {
                require_yes(yes)?;
                (
                    Method::DELETE,
                    format!("iam/principals/{principal_id}/api-keys/{id}"),
                    None,
                )
            }
        },
        IamCommand::IdentityCenter { command } => match command {
            IdentityCenterCommand::Users => (Method::GET, "identity-center/users".into(), None),
            IdentityCenterCommand::MyAssignments => {
                (Method::GET, "identity-center/my-assignments".into(), None)
            }
            IdentityCenterCommand::StartSession {
                id,
                output_file: file,
            } => {
                if file.exists() {
                    return Err(CliError::InvalidManifest(
                        "output file already exists".into(),
                    ));
                }
                output_file = Some(file);
                role_session_output = true;
                (
                    Method::POST,
                    format!("identity-center/my-assignments/{id}/session"),
                    Some(json!({"switch_console":false})),
                )
            }
            IdentityCenterCommand::Groups { command } => match command {
                IdentityCenterGroupCommand::List => {
                    (Method::GET, "identity-center/groups".into(), None)
                }
                IdentityCenterGroupCommand::Create { name } => (
                    Method::POST,
                    "identity-center/groups".into(),
                    Some(json!({"name":name})),
                ),
                IdentityCenterGroupCommand::Delete { id, yes } => {
                    require_yes(yes)?;
                    (Method::DELETE, format!("identity-center/groups/{id}"), None)
                }
                IdentityCenterGroupCommand::AddUser { group, user } => (
                    Method::PUT,
                    format!("identity-center/groups/{group}/users/{user}"),
                    None,
                ),
                IdentityCenterGroupCommand::RemoveUser { group, user, yes } => {
                    require_yes(yes)?;
                    (
                        Method::DELETE,
                        format!("identity-center/groups/{group}/users/{user}"),
                        None,
                    )
                }
            },
            IdentityCenterCommand::PermissionSets { command } => match command {
                IdentityCenterPermissionSetCommand::List => {
                    (Method::GET, "identity-center/permission-sets".into(), None)
                }
                IdentityCenterPermissionSetCommand::Create { file } => (
                    Method::POST,
                    "identity-center/permission-sets".into(),
                    Some(read_manifest::<Value>(&file)?),
                ),
                IdentityCenterPermissionSetCommand::Update { id, file } => (
                    Method::PUT,
                    format!("identity-center/permission-sets/{id}"),
                    Some(read_manifest::<Value>(&file)?),
                ),
                IdentityCenterPermissionSetCommand::Delete { id, yes } => {
                    require_yes(yes)?;
                    (
                        Method::DELETE,
                        format!("identity-center/permission-sets/{id}"),
                        None,
                    )
                }
            },
            IdentityCenterCommand::Assignments { command } => match command {
                IdentityCenterAssignmentCommand::List => {
                    (Method::GET, "identity-center/assignments".into(), None)
                }
                IdentityCenterAssignmentCommand::Create { file } => (
                    Method::POST,
                    "identity-center/assignments".into(),
                    Some(read_manifest::<Value>(&file)?),
                ),
                IdentityCenterAssignmentCommand::Delete { id, yes } => {
                    require_yes(yes)?;
                    (
                        Method::DELETE,
                        format!("identity-center/assignments/{id}"),
                        None,
                    )
                }
            },
        },
    };
    let path = if path.starts_with("api/") {
        path
    } else {
        format!("api/v1/organizations/{}/{path}", client.organization_id)
    };
    let url = client
        .endpoint
        .join(&path)
        .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
    let value = client.send_json(method, url, body.as_ref()).await?;
    if let Some(path) = output_file {
        use std::io::Write;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let mut file =
            tempfile::NamedTempFile::new_in(parent).map_err(|source| CliError::InputFile {
                path: path.display().to_string(),
                source,
            })?;
        let contents = if role_session_output {
            let token = value
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|token| {
                    token.starts_with("hcr_")
                        && token.len() <= 256
                        && !token.chars().any(char::is_whitespace)
                })
                .ok_or_else(|| CliError::InvalidManifest("invalid role session response".into()))?;
            token.to_owned()
        } else {
            serde_json::to_string_pretty(&value)?
        };
        file.write_all(contents.as_bytes())
            .map_err(|source| CliError::InputFile {
                path: path.display().to_string(),
                source,
            })?;
        file.as_file()
            .sync_all()
            .map_err(|source| CliError::InputFile {
                path: path.display().to_string(),
                source,
            })?;
        file.persist_noclobber(&path)
            .map_err(|e| CliError::InputFile {
                path: path.display().to_string(),
                source: e.error,
            })?;
        if role_session_output {
            println!(
                "{}",
                json!({"saved":true,"account_id":value["session"]["account_id"],"expires_at":value["session"]["expires_at"]})
            );
        } else {
            println!("{{\"saved\":true}}");
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}
fn require_yes(yes: bool) -> Result<(), CliError> {
    if yes {
        Ok(())
    } else {
        Err(CliError::InvalidManifest("operation requires --yes".into()))
    }
}

#[derive(Debug, Args)]
pub struct VpcArgs {
    #[command(subcommand)]
    command: VpcCommand,
}

#[derive(Debug, Subcommand)]
enum VpcCommand {
    /// Evaluate saved rules for a new private connection between Flash services.
    Reachability {
        #[arg(value_name = "VPC_ID")]
        id: Uuid,
        #[arg(long)]
        source: Uuid,
        #[arg(long)]
        destination: Uuid,
        #[arg(long, value_parser = ["tcp", "udp"])]
        protocol: String,
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=65535))]
        port: u16,
    },
    #[command(flatten)]
    Service(ServiceCommand),
}

pub(crate) async fn execute_vpc(args: VpcArgs, settings: ApiSettings) -> Result<(), CliError> {
    let (id, source, destination, protocol, port) = match args.command {
        VpcCommand::Service(command) => {
            return execute(ServiceKind::Vpc, ServiceArgs { command }, settings).await;
        }
        VpcCommand::Reachability {
            id,
            source,
            destination,
            protocol,
            port,
        } => (id, source, destination, protocol, port),
    };
    let client = ApiClient::new(settings)?;
    let mut url = client
        .endpoint
        .join(&format!(
            "{}/{id}/reachability",
            ServiceKind::Vpc.collection_path(client.organization_id),
        ))
        .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
    url.query_pairs_mut()
        .append_pair("source_service_id", &source.to_string())
        .append_pair("destination_service_id", &destination.to_string())
        .append_pair("protocol", &protocol)
        .append_pair("port", &port.to_string());
    let result = client.send_json(Method::GET, url, None::<&Value>).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// List service instances, optionally within one project.
    List {
        #[arg(long, value_name = "UUID")]
        project_id: Option<Uuid>,
    },
    /// Read one service instance.
    Get {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
    },
    /// Create a service from a JSON manifest or `-` for stdin.
    Create {
        #[arg(short, long, value_name = "PATH", default_value = "-")]
        file: String,
        /// Return after the API accepts the operation.
        #[arg(long)]
        no_wait: bool,
    },
    /// Replace a service name and specification from a JSON manifest or stdin.
    Update {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        #[arg(short, long, value_name = "PATH", default_value = "-")]
        file: String,
        /// Return after the API accepts the operation.
        #[arg(long)]
        no_wait: bool,
    },
    /// Delete a service instance.
    Delete {
        #[arg(value_name = "SERVICE_ID")]
        id: Uuid,
        /// Confirm destructive deletion.
        #[arg(long)]
        yes: bool,
        /// Return after the API accepts the operation.
        #[arg(long)]
        no_wait: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ServiceKind {
    Flow,
    Flash,
    Vpc,
    Syouyu,
}

impl ServiceKind {
    fn collection_path(self, organization_id: Uuid) -> String {
        let suffix = match self {
            Self::Flow => "realtime/services",
            Self::Flash => "flash/services",
            Self::Vpc => "vpc/networks",
            Self::Syouyu => "syouyu/buckets",
        };
        format!("api/v1/organizations/{organization_id}/{suffix}")
    }

    const fn provider(self) -> &'static str {
        match self {
            Self::Flow => "flow",
            Self::Flash => "flash",
            Self::Vpc => "vpc",
            Self::Syouyu => "syouyu",
        }
    }
}

pub(crate) struct ApiSettings {
    pub endpoint: String,
    pub bearer_token: String,
    pub organization_id: Uuid,
    pub wait_timeout_seconds: u64,
    pub allow_insecure_http: bool,
    pub output: ApiOutputFormat,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CreateManifest {
    project_id: Uuid,
    name: String,
    spec: Value,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UpdateManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<Uuid>,
    name: String,
    spec: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ManagedService {
    id: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    provider: String,
    name: String,
    generation: i64,
    state: String,
    spec: Value,
    status: Value,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
struct ServiceCollection {
    items: Vec<ManagedService>,
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    code: String,
    message: String,
}

struct ApiClient {
    http: Client,
    endpoint: Url,
    organization_id: Uuid,
    wait_timeout: Duration,
    workload: Option<crate::workload::WorkloadCredentials>,
}

pub(crate) async fn execute_audit(args: AuditArgs, settings: ApiSettings) -> Result<(), CliError> {
    let AuditCommand::List {
        start_time,
        end_time,
        action,
        decision,
        principal_id,
        resource,
        limit,
        cursor,
    } = args.command;
    if let (Some(start), Some(end)) = (start_time, end_time)
        && start >= end
    {
        return Err(CliError::InvalidAuditQuery(
            "--start-time must be earlier than --end-time".into(),
        ));
    }

    let output = settings.output;
    let client = ApiClient::new(settings)?;
    let mut url = client
        .endpoint
        .join(&format!(
            "/api/v1/organizations/{}/audit-events",
            client.organization_id
        ))
        .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
    let format_time =
        |time: DateTime<FixedOffset>| time.to_rfc3339_opts(SecondsFormat::AutoSi, true);
    url.query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .extend_pairs(
            [
                ("start_time", start_time.map(format_time)),
                ("end_time", end_time.map(format_time)),
                ("action", action),
                ("decision", decision),
                ("principal_id", principal_id.map(|id| id.to_string())),
                ("resource", resource),
                ("cursor", cursor),
            ]
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
    let page = client.send_json(Method::GET, url, None::<&Value>).await?;
    let items = page["items"]
        .as_array()
        .ok_or_else(|| CliError::InvalidAuditResponse("expected an items array".into()))?;
    let next_cursor = match page.get("next_cursor") {
        Some(Value::Null) => None,
        Some(Value::String(cursor)) if !cursor.is_empty() => Some(cursor),
        _ => {
            return Err(CliError::InvalidAuditResponse(
                "expected next_cursor. Use a HeteroCloud server with audit history pagination."
                    .into(),
            ));
        }
    };

    match output {
        ApiOutputFormat::Json => println!("{}", serde_json::to_string_pretty(&page)?),
        ApiOutputFormat::Table => {
            println!("TIME\tACTION\tDECISION\tRESOURCE\tPRINCIPAL ID\tREQUEST ID");
            for item in items {
                let value = |key: &str| item[key].as_str().unwrap_or("-").escape_debug();
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    value("occurred_at"),
                    value("action"),
                    value("decision"),
                    value("resource"),
                    value("principal_id"),
                    value("request_id"),
                );
            }
            if let Some(cursor) = next_cursor {
                eprintln!("Next cursor: {}", cursor.escape_debug());
            }
        }
    }
    Ok(())
}

pub(crate) async fn execute(
    kind: ServiceKind,
    args: ServiceArgs,
    settings: ApiSettings,
) -> Result<(), CliError> {
    let output = settings.output;
    let client = ApiClient::new(settings)?;
    match args.command {
        ServiceCommand::List { project_id } => {
            let services = client.list(kind, project_id).await?;
            write_services(&services, output)
        }
        ServiceCommand::Get { id } => {
            let service = client.get(kind, id).await?.ok_or_else(|| not_found(id))?;
            ensure_provider(kind, &service)?;
            write_service(&service, output)
        }
        ServiceCommand::Create { file, no_wait } => {
            let manifest: CreateManifest = read_manifest(&file)?;
            validate_manifest(&manifest.name, &manifest.spec)?;
            let service = client.create(kind, &manifest).await?;
            ensure_provider(kind, &service)?;
            let service = if no_wait {
                service
            } else {
                client.wait_ready(kind, service.id).await?
            };
            write_service(&service, output)
        }
        ServiceCommand::Update { id, file, no_wait } => {
            let manifest: UpdateManifest = read_manifest(&file)?;
            validate_manifest(&manifest.name, &manifest.spec)?;
            let service = client.update(kind, id, &manifest).await?;
            ensure_provider(kind, &service)?;
            let service = if no_wait {
                service
            } else {
                client.wait_ready(kind, service.id).await?
            };
            write_service(&service, output)
        }
        ServiceCommand::Delete { id, yes, no_wait } => {
            if !yes {
                return Err(CliError::InvalidManifest(
                    "delete requires --yes to confirm the operation".into(),
                ));
            }
            let service = client.delete(kind, id).await?;
            ensure_provider(kind, &service)?;
            if no_wait {
                write_service(&service, output)
            } else {
                client.wait_deleted(kind, id).await?;
                write_deleted(id, output)
            }
        }
    }
}

pub(crate) async fn execute_flash(args: FlashArgs, settings: ApiSettings) -> Result<(), CliError> {
    let (id, stopped, no_wait, capacity_wait) = match args.command {
        FlashCommand::PublicPeers(args) => return execute_public_peers(args, settings).await,
        FlashCommand::Preflight { id, file } => {
            let output = settings.output;
            let client = ApiClient::new(settings)?;
            let collection = ServiceKind::Flash.collection_path(client.organization_id);
            let path = match id {
                Some(id) => format!("{collection}/{id}/preflight"),
                None => format!("{collection}/preflight"),
            };
            let url = client
                .endpoint
                .join(&path)
                .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
            let body = file.as_deref().map(read_manifest::<Value>).transpose()?;
            let result: Value = client.send_json(Method::POST, url, body.as_ref()).await?;
            let status = result
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            let reason = result
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("capacity_metrics_unavailable");
            if output == ApiOutputFormat::Json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else if status == "feasible" {
                println!("Flash placement is feasible with current capacity.");
            }
            if status != "feasible" {
                return Err(CliError::FlashPlacement(format!("{status} ({reason})")));
            }
            return Ok(());
        }
        FlashCommand::Ssh { .. } | FlashCommand::SshProxy { .. } => {
            return Err(CliError::Authentication(
                "SSH command dispatch failed".into(),
            ));
        }
        FlashCommand::Logs {
            id,
            pod,
            previous,
            tail_lines,
            since_time,
        } => {
            let client = ApiClient::new(settings)?;
            let mut url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/logs",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
            if let Some(pod) = pod.as_deref() {
                url.query_pairs_mut().append_pair("pod", pod);
            }
            if previous {
                url.query_pairs_mut().append_pair("previous", "true");
            }
            if let Some(lines) = tail_lines {
                url.query_pairs_mut()
                    .append_pair("tail_lines", &lines.to_string());
            }
            if let Some(since) = since_time {
                url.query_pairs_mut().append_pair(
                    "since_time",
                    &since.to_rfc3339_opts(SecondsFormat::Secs, true),
                );
            }
            let value: Value = client.send_json(Method::GET, url, None::<&Value>).await?;
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(());
        }
        FlashCommand::Revisions { id } | FlashCommand::Events { id } => {
            let suffix = if matches!(args.command, FlashCommand::Revisions { .. }) {
                "revisions"
            } else {
                "events"
            };
            let client = ApiClient::new(settings)?;
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/{suffix}",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let value: Value = client.send_json(Method::GET, url, None::<&Value>).await?;
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(());
        }
        FlashCommand::BackupPolicy { command } => {
            let (id, method, body, suffix) = match command {
                FlashBackupPolicyCommand::Run { id } => (id, Method::POST, None, "/run"),
                FlashBackupPolicyCommand::Get { id } => (id, Method::GET, None, ""),
                FlashBackupPolicyCommand::Set { id, file } => {
                    (id, Method::PUT, Some(read_manifest::<Value>(&file)?), "")
                }
            };
            let client = ApiClient::new(settings)?;
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/backup-policy{suffix}",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let value: Value = client.send_json(method, url, body.as_ref()).await?;
            println!("{}", serde_json::to_string_pretty(&value)?);
            return Ok(());
        }
        FlashCommand::BackupDestinations { command } => {
            let client = ApiClient::new(settings)?;
            let base = format!(
                "api/v1/organizations/{}/flash/backup-destinations",
                client.organization_id
            );
            let (path, method, body) = match command {
                FlashBackupDestinationCommand::List => (base, Method::GET, None),
                FlashBackupDestinationCommand::Create { file } => {
                    let mut input = read_backup_destination_input(&file)?;
                    let object = input.as_object_mut().ok_or_else(|| {
                        CliError::InvalidManifest("destination JSON must be an object".into())
                    })?;
                    let request_id = match object.get("request_id") {
                        Some(value) => value
                            .as_str()
                            .and_then(|s| Uuid::parse_str(s).ok())
                            .filter(|id| !id.is_nil())
                            .ok_or_else(|| {
                                CliError::InvalidManifest(
                                    "request_id must be a nonzero UUID".into(),
                                )
                            })?,
                        None => Uuid::now_v7(),
                    };
                    object.insert("request_id".into(), json!(request_id));
                    eprintln!("Destination request ID: {request_id}");
                    (base, Method::POST, Some(input))
                }
                FlashBackupDestinationCommand::RotateCredentials { id, file } => {
                    let input = read_backup_destination_input(&file)?;
                    (format!("{base}/{id}/credentials"), Method::PUT, Some(input))
                }
            };
            let url = client
                .endpoint
                .join(&path)
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let result: Value = client.send_json(method, url, body.as_ref()).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        FlashCommand::Budget { command } => {
            let client = ApiClient::new(settings)?;
            let base = format!("api/v1/organizations/{}/flash", client.organization_id);
            let (path, method, body) = match command {
                FlashBudgetCommand::Get => (format!("{base}/usage"), Method::GET, None),
                FlashBudgetCommand::Set { file } => (
                    format!("{base}/weekly-budget"),
                    Method::PUT,
                    Some(read_manifest::<Value>(&file)?),
                ),
                FlashBudgetCommand::Delete { yes } => {
                    if !yes {
                        return Err(CliError::InvalidManifest(
                            "budget delete requires --yes".into(),
                        ));
                    }
                    (format!("{base}/weekly-budget"), Method::DELETE, None)
                }
            };
            let is_usage = method == Method::GET;
            let url = client
                .endpoint
                .join(&path)
                .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
            let result = client.send_json(method, url, body.as_ref()).await?;
            let result = if is_usage {
                result.get("estimate").cloned().ok_or_else(|| {
                    CliError::InvalidManifest(
                        "The server does not expose a Flash budget estimate.".into(),
                    )
                })?
            } else {
                result
            };
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        FlashCommand::Rollback {
            id,
            generation,
            expected_generation,
            no_wait,
        } => {
            let output = settings.output;
            let client = ApiClient::new(settings)?;
            let expected = match expected_generation {
                Some(n) => n,
                None => {
                    client
                        .get(ServiceKind::Flash, id)
                        .await?
                        .ok_or_else(|| not_found(id))?
                        .generation
                }
            };
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/rollback",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let value = client
                .send_json(
                    Method::POST,
                    url,
                    Some(&json!({"generation":generation,"expected_generation":expected})),
                )
                .await?;
            let service: ManagedService = serde_json::from_value(value)?;
            let service = if no_wait {
                service
            } else {
                client.wait_ready(ServiceKind::Flash, id).await?
            };
            return write_service(&service, output);
        }
        FlashCommand::Backups { command } => return execute_backups(command, settings).await,
        FlashCommand::Domains { command } => {
            let client = ApiClient::new(settings)?;
            let (id, method, suffix, body) = match command {
                FlashDomainCommand::List { id } => (id, Method::GET, "domains".to_owned(), None),
                FlashDomainCommand::Add { id, hostname } => (
                    id,
                    Method::POST,
                    "domains".to_owned(),
                    Some(
                        json!({"hostname":hostname.trim().trim_end_matches('.').to_ascii_lowercase()}),
                    ),
                ),
                FlashDomainCommand::Delete { id, domain_id, yes } => {
                    if !yes {
                        return Err(CliError::InvalidManifest(
                            "domain delete requires --yes".into(),
                        ));
                    }
                    (id, Method::DELETE, format!("domains/{domain_id}"), None)
                }
            };
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/{suffix}",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let result = client.send_json(method, url, body.as_ref()).await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            return Ok(());
        }
        FlashCommand::LoadBalancerSecret { command } => {
            let client = ApiClient::new(settings)?;
            let (id, name, value) = match command {
                LoadBalancerSecretCommand::Set { id, name, file } => {
                    (id, name, Some(read_client_secret(&file)?))
                }
                LoadBalancerSecretCommand::Delete { id, name, yes } => {
                    if !yes {
                        return Err(CliError::InvalidManifest(
                            "secret delete requires --yes".into(),
                        ));
                    }
                    (id, name, None)
                }
            };
            if name.is_empty()
                || name.len() > 63
                || !name.as_bytes()[0].is_ascii_alphanumeric()
                || !name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
                || name
                    .bytes()
                    .any(|b| !b.is_ascii_lowercase() && !b.is_ascii_digit() && b != b'-')
            {
                return Err(CliError::InvalidManifest(
                    "client secret reference must be a lowercase DNS label".into(),
                ));
            }
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{id}/load-balancer/secrets/{name}",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let (method, body) = match value {
                Some(value) => (Method::PUT, Some(json!({"value":value}))),
                None => (Method::DELETE, None),
            };
            client.send_json(method, url, body.as_ref()).await?;
            println!("{{\"updated\":true}}");
            return Ok(());
        }
        FlashCommand::Service(command) => {
            return execute(ServiceKind::Flash, ServiceArgs { command }, settings).await;
        }
        FlashCommand::CancelStart { id, request_id } => {
            let output = settings.output;
            let client = ApiClient::new(settings)?;
            let service: ManagedService = serde_json::from_value(
                client
                    .send_json(
                        Method::PUT,
                        client.service_url(ServiceKind::Flash, id)?,
                        Some(&json!({"cancel_capacity_wait_id":request_id})),
                    )
                    .await?,
            )?;
            return write_capacity_wait(&service, output);
        }
        FlashCommand::Start {
            id,
            no_wait,
            wait_for_capacity,
        } => (id, false, no_wait, wait_for_capacity),
        FlashCommand::Stop { id, no_wait } => (id, true, no_wait, None),
    };
    let output = settings.output;
    let client = ApiClient::new(settings)?;
    let service = client.set_flash_stopped(id, stopped, capacity_wait).await?;
    ensure_provider(ServiceKind::Flash, &service)?;
    if capacity_wait.is_some() {
        return write_capacity_wait(&service, output);
    }
    let service = if no_wait {
        service
    } else {
        client.wait_ready(ServiceKind::Flash, service.id).await?
    };
    write_service(&service, output)
}

async fn execute_backups(
    command: FlashBackupCommand,
    settings: ApiSettings,
) -> Result<(), CliError> {
    let output = settings.output;
    let client = ApiClient::new(settings)?;
    let base = format!(
        "api/v1/organizations/{}/flash/backups",
        client.organization_id
    );
    let make_url = |suffix: &str| {
        client
            .endpoint
            .join(&format!("{base}{suffix}"))
            .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))
    };
    let result = match command {
        FlashBackupCommand::Verify { id, no_wait } => {
            let value: Value = client
                .send_json(
                    Method::POST,
                    make_url(&format!("/{id}/verify"))?,
                    None::<&Value>,
                )
                .await?;
            if no_wait {
                value
            } else {
                let deadline = Instant::now() + client.wait_timeout;
                loop {
                    if Instant::now() >= deadline {
                        return Err(CliError::InvalidManifest("Restore verification is still running; inspect flash backups get or increase --wait-timeout-seconds.".into()));
                    }
                    let current: Value = client
                        .send_json(Method::GET, make_url(&format!("/{id}"))?, None::<&Value>)
                        .await?;
                    match current["status"]["restore_verification"]["phase"].as_str() {
                        Some("passed")
                            if current["status"]["restore_verification"]["cleanup_verified"]
                                == true =>
                        {
                            break current;
                        }
                        Some("failed") => {
                            return Err(CliError::InvalidManifest(
                                "Backup restore verification failed; inspect flash backups get."
                                    .into(),
                            ));
                        }
                        _ => sleep(POLL_INTERVAL).await,
                    }
                }
            }
        }
        FlashBackupCommand::List { service_id } => {
            let mut url = make_url("")?;
            if let Some(id) = service_id {
                url.query_pairs_mut()
                    .append_pair("service_instance_id", &id.to_string());
            }
            client.send_json(Method::GET, url, None::<&Value>).await?
        }
        FlashBackupCommand::Get { id } => {
            client
                .send_json(Method::GET, make_url(&format!("/{id}"))?, None::<&Value>)
                .await?
        }
        FlashBackupCommand::Create {
            service_id,
            name,
            request_id,
            destination_id,
            no_wait,
        } => {
            let request_id = request_id.unwrap_or_else(Uuid::now_v7);
            eprintln!("Backup request ID: {request_id}");
            let url = client
                .endpoint
                .join(&format!(
                    "{}/{service_id}/backups",
                    ServiceKind::Flash.collection_path(client.organization_id)
                ))
                .map_err(|e| CliError::InvalidApiEndpoint(e.to_string()))?;
            let mut body = json!({"name":name,"request_id":request_id});
            if let Some(destination) = destination_id {
                body["destination_id"] = json!(destination);
            }
            let value: Value = client.send_json(Method::POST, url, Some(&body)).await?;
            let id = value["id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or_else(|| {
                    CliError::InvalidManifest("backup response has no identifier".into())
                })?;
            if no_wait {
                value
            } else {
                wait_backup(&client, make_url(&format!("/{id}"))?, id, false).await?
            }
        }
        FlashBackupCommand::Delete { id, yes, no_wait } => {
            if !yes {
                return Err(CliError::InvalidManifest(
                    "backup delete requires --yes".into(),
                ));
            }
            let value = client
                .send_json(Method::DELETE, make_url(&format!("/{id}"))?, None::<&Value>)
                .await?;
            if no_wait {
                value
            } else {
                wait_backup(&client, make_url(&format!("/{id}"))?, id, true).await?
            }
        }
        FlashBackupCommand::Restore {
            id,
            project_id,
            name,
            request_id,
            no_wait,
        } => {
            let request_id = request_id.unwrap_or_else(Uuid::now_v7);
            eprintln!("Restore request ID: {request_id}");
            let value: Value = client
                .send_json(
                    Method::POST,
                    make_url(&format!("/{id}/restore"))?,
                    Some(&json!({"project_id":project_id,"name":name,"request_id":request_id})),
                )
                .await?;
            let service: ManagedService = serde_json::from_value(value)?;
            let service = if no_wait {
                service
            } else {
                client.wait_ready(ServiceKind::Flash, service.id).await?
            };
            return write_service(&service, output);
        }
    };
    if output == ApiOutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else {
        println!("ID\tNAME\tSTATE\tSOURCE\tVOLUME_BYTES");
        let rows = result
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| vec![result]);
        for row in rows {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                row["id"].as_str().unwrap_or("—"),
                row["name"].as_str().unwrap_or("—"),
                row["phase"].as_str().unwrap_or("—"),
                row["source_name"].as_str().unwrap_or("—"),
                row["volume_size_bytes"]
            );
        }
    }
    Ok(())
}

async fn wait_backup(
    client: &ApiClient,
    url: Url,
    id: Uuid,
    deleted: bool,
) -> Result<Value, CliError> {
    let deadline = Instant::now() + client.wait_timeout;
    loop {
        let result = timeout_at(deadline, client.get_json_with_retry(url.clone(), true)).await;
        match result {
            Ok(Ok(None)) if deleted => return Ok(json!({"id":id,"deleted":true})),
            Ok(Ok(None)) => return Err(not_found(id)),
            Ok(Ok(Some(value))) if !deleted && value["phase"] == "ready" => return Ok(value),
            Ok(Ok(Some(value))) if !deleted && value["phase"] == "error" => {
                return Err(CliError::ServiceFailed {
                    id,
                    detail: compact_json(&value["status"]),
                });
            }
            Ok(Err(error)) if !is_transient(&error) => return Err(error),
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(CliError::ServiceTimeout {
                id,
                seconds: client.wait_timeout.as_secs(),
            });
        }
        sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

fn read_backup_destination_input(path: &str) -> Result<Value, CliError> {
    let mut reader: Box<dyn Read> = if path == "-" {
        Box::new(io::stdin())
    } else {
        let file = fs::File::open(path).map_err(|source| CliError::InputFile {
            path: path.into(),
            source,
        })?;
        let metadata = file.metadata().map_err(|source| CliError::InputFile {
            path: path.into(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(CliError::InvalidManifest(
                "credential input must be a regular file or stdin".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(CliError::InvalidManifest(
                    "credential file must not be accessible to group or others (chmod 600)".into(),
                ));
            }
        }
        Box::new(file)
    };
    let mut input = Vec::new();
    reader
        .by_ref()
        .take(16_385)
        .read_to_end(&mut input)
        .map_err(|source| CliError::InputFile {
            path: path.into(),
            source,
        })?;
    if input.is_empty() || input.len() > 16_384 {
        return Err(CliError::InvalidManifest(
            "credential JSON must contain 1 to 16384 bytes".into(),
        ));
    }
    serde_json::from_slice(&input)
        .map_err(|_| CliError::InvalidManifest("invalid credential JSON".into()))
}

fn read_client_secret(path: &str) -> Result<String, CliError> {
    let mut reader: Box<dyn Read> = if path == "-" {
        Box::new(io::stdin())
    } else {
        Box::new(fs::File::open(path).map_err(|source| CliError::InputFile {
            path: path.into(),
            source,
        })?)
    };
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(16_385)
        .read_to_end(&mut bytes)
        .map_err(|source| CliError::InputFile {
            path: path.into(),
            source,
        })?;
    if bytes.is_empty() || bytes.len() > 16_384 || bytes.contains(&0) {
        return Err(CliError::InvalidManifest(
            "client secret must contain 1 to 16384 bytes without NUL".into(),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| CliError::InvalidManifest("client secret must be UTF-8".into()))
}

impl ApiClient {
    fn new(settings: ApiSettings) -> Result<Self, CliError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut endpoint = Url::parse(&settings.endpoint)
            .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
        if endpoint.host_str().is_none()
            || endpoint.cannot_be_a_base()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(CliError::InvalidApiEndpoint(
                "use an absolute origin without credentials, query, or fragment".into(),
            ));
        }
        match endpoint.scheme() {
            "https" => {}
            "http" if settings.allow_insecure_http => {}
            "http" => {
                return Err(CliError::InvalidApiEndpoint(
                    "plain HTTP requires --allow-insecure-http".into(),
                ));
            }
            scheme => {
                return Err(CliError::InvalidApiEndpoint(format!(
                    "unsupported URL scheme {scheme}"
                )));
            }
        }
        endpoint.set_path("/");

        let mut headers = HeaderMap::new();
        let workload = if settings.bearer_token.is_empty() {
            Some(crate::workload::WorkloadCredentials::from_environment(
                &endpoint,
                settings.organization_id,
            )?)
        } else {
            let mut authorization =
                HeaderValue::from_str(&format!("Bearer {}", settings.bearer_token))
                    .map_err(|_| CliError::InvalidApiKey)?;
            authorization.set_sensitive(true);
            headers.insert(AUTHORIZATION, authorization);
            None
        };
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .user_agent(USER_AGENT)
            .connect_timeout(API_CONNECT_TIMEOUT)
            .timeout(API_REQUEST_TIMEOUT)
            .build()
            .map_err(CliError::ApiTransport)?;
        Ok(Self {
            http,
            endpoint,
            organization_id: settings.organization_id,
            wait_timeout: Duration::from_secs(settings.wait_timeout_seconds),
            workload,
        })
    }

    async fn authorized_request(
        &self,
        method: Method,
        url: Url,
    ) -> Result<reqwest::RequestBuilder, CliError> {
        let request = self.http.request(method, url);
        if let Some(workload) = &self.workload {
            Ok(request.bearer_auth(workload.token(&self.http).await?))
        } else {
            Ok(request)
        }
    }
    fn collection_url(&self, kind: ServiceKind) -> Result<Url, CliError> {
        self.endpoint
            .join(&kind.collection_path(self.organization_id))
            .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))
    }

    fn service_url(&self, kind: ServiceKind, id: Uuid) -> Result<Url, CliError> {
        self.endpoint
            .join(&format!(
                "{}/{id}",
                kind.collection_path(self.organization_id)
            ))
            .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))
    }

    async fn list(
        &self,
        kind: ServiceKind,
        project_id: Option<Uuid>,
    ) -> Result<Vec<ManagedService>, CliError> {
        let mut url = self.collection_url(kind)?;
        if let Some(project_id) = project_id {
            url.query_pairs_mut()
                .append_pair("project_id", &project_id.to_string());
        }
        let value =
            self.get_json_with_retry(url, false)
                .await?
                .ok_or_else(|| CliError::ApiResponse {
                    status: 404,
                    code: "not_found".into(),
                    message: "service collection was not found".into(),
                })?;
        serde_json::from_value::<ServiceCollection>(value)
            .map(|collection| collection.items)
            .map_err(CliError::Json)
    }

    async fn get(&self, kind: ServiceKind, id: Uuid) -> Result<Option<ManagedService>, CliError> {
        let value = self
            .get_json_with_retry(self.service_url(kind, id)?, true)
            .await?;
        value
            .map(serde_json::from_value)
            .transpose()
            .map_err(CliError::Json)
    }

    async fn create(
        &self,
        kind: ServiceKind,
        manifest: &CreateManifest,
    ) -> Result<ManagedService, CliError> {
        let value = self
            .send_json(Method::POST, self.collection_url(kind)?, Some(manifest))
            .await?;
        serde_json::from_value(value).map_err(CliError::Json)
    }

    async fn update(
        &self,
        kind: ServiceKind,
        id: Uuid,
        manifest: &UpdateManifest,
    ) -> Result<ManagedService, CliError> {
        if kind != ServiceKind::Flash && manifest.project_id.is_some() {
            return Err(CliError::InvalidManifest(
                "project_id can only be changed for Flash services".into(),
            ));
        }
        let method = match kind {
            ServiceKind::Flow => Method::PATCH,
            ServiceKind::Flash | ServiceKind::Syouyu | ServiceKind::Vpc => Method::PUT,
        };
        let value = self
            .send_json(method, self.service_url(kind, id)?, Some(manifest))
            .await?;
        serde_json::from_value(value).map_err(CliError::Json)
    }

    async fn set_flash_stopped(
        &self,
        id: Uuid,
        stopped: bool,
        capacity_wait: Option<u32>,
    ) -> Result<ManagedService, CliError> {
        let action = if stopped { "stop" } else { "start" };
        let mut url = self
            .endpoint
            .join(&format!(
                "{}/{id}/{action}",
                ServiceKind::Flash.collection_path(self.organization_id)
            ))
            .map_err(|error| CliError::InvalidApiEndpoint(error.to_string()))?;
        if let Some(seconds) = capacity_wait {
            url.query_pairs_mut()
                .append_pair("wait_for_capacity_seconds", &seconds.to_string());
        }
        let value = self.send_json::<Value>(Method::POST, url, None).await?;
        serde_json::from_value(value).map_err(CliError::Json)
    }

    async fn delete(&self, kind: ServiceKind, id: Uuid) -> Result<ManagedService, CliError> {
        let value = self
            .send_json::<Value>(Method::DELETE, self.service_url(kind, id)?, None)
            .await?;
        serde_json::from_value(value).map_err(CliError::Json)
    }

    async fn wait_ready(&self, kind: ServiceKind, id: Uuid) -> Result<ManagedService, CliError> {
        let deadline = Instant::now() + self.wait_timeout;
        loop {
            match self.get_before_deadline(kind, id, deadline).await {
                Ok(Some(service)) if service.state == "ready" => return Ok(service),
                Ok(Some(service)) if service.state == "error" => {
                    return Err(CliError::ServiceFailed {
                        id,
                        detail: compact_json(&service.status),
                    });
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err(not_found(id)),
                Err(error) if is_transient(&error) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(CliError::ServiceTimeout {
                    id,
                    seconds: self.wait_timeout.as_secs(),
                });
            }
            sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
    }

    async fn wait_deleted(&self, kind: ServiceKind, id: Uuid) -> Result<(), CliError> {
        let deadline = Instant::now() + self.wait_timeout;
        loop {
            match self.get_before_deadline(kind, id, deadline).await {
                Ok(None) => return Ok(()),
                Ok(Some(service)) if service.state == "error" => {
                    return Err(CliError::ServiceFailed {
                        id,
                        detail: compact_json(&service.status),
                    });
                }
                Ok(Some(_)) => {}
                Err(error) if is_transient(&error) => {}
                Err(error) => return Err(error),
            }
            if Instant::now() >= deadline {
                return Err(CliError::ServiceTimeout {
                    id,
                    seconds: self.wait_timeout.as_secs(),
                });
            }
            sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()))).await;
        }
    }

    async fn get_before_deadline(
        &self,
        kind: ServiceKind,
        id: Uuid,
        deadline: Instant,
    ) -> Result<Option<ManagedService>, CliError> {
        let expired = || CliError::ServiceTimeout {
            id,
            seconds: self.wait_timeout.as_secs(),
        };
        if Instant::now() >= deadline {
            return Err(expired());
        }
        // Bound the whole read, including HTTP retries, by the operation deadline.
        timeout_at(deadline, self.get(kind, id))
            .await
            .map_err(|_| expired())?
    }

    async fn get_json_with_retry(
        &self,
        url: Url,
        allow_not_found: bool,
    ) -> Result<Option<Value>, CliError> {
        let mut attempts = 0_u8;
        loop {
            attempts += 1;
            let response = self
                .authorized_request(Method::GET, url.clone())
                .await?
                .send()
                .await
                .map_err(CliError::ApiTransport);
            match response {
                Ok(response) if allow_not_found && response.status() == StatusCode::NOT_FOUND => {
                    return Ok(None);
                }
                Ok(response) => match decode_response(response).await {
                    Ok(value) => return Ok(Some(value)),
                    Err(error) if attempts < 3 && is_transient(&error) => {}
                    Err(error) => return Err(error),
                },
                Err(error) if attempts < 3 => {
                    let _ = error;
                }
                Err(error) => return Err(error),
            }
            sleep(Duration::from_millis(250 * u64::from(attempts))).await;
        }
    }

    async fn send_json<T: Serialize + ?Sized>(
        &self,
        method: Method,
        url: Url,
        body: Option<&T>,
    ) -> Result<Value, CliError> {
        let mut request = self.authorized_request(method, url).await?;
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(CliError::ApiTransport)?;
        decode_response(response).await
    }
}

async fn decode_response(response: Response) -> Result<Value, CliError> {
    let status = response.status();
    let bytes = response.bytes().await.map_err(CliError::ApiTransport)?;
    if status.is_success() {
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        return serde_json::from_slice(&bytes).map_err(CliError::Json);
    }
    let (code, message) = serde_json::from_slice::<ErrorEnvelope>(&bytes)
        .map(|envelope| (envelope.error.code, envelope.error.message))
        .unwrap_or_else(|_| {
            let body = String::from_utf8_lossy(&bytes);
            let message = body.trim().chars().take(512).collect::<String>();
            (
                "unexpected_response".to_owned(),
                if message.is_empty() {
                    status
                        .canonical_reason()
                        .unwrap_or("request failed")
                        .to_owned()
                } else {
                    message
                },
            )
        });
    Err(CliError::ApiResponse {
        status: status.as_u16(),
        code,
        message,
    })
}

fn read_manifest<T>(path: &str) -> Result<T, CliError>
where
    T: for<'de> Deserialize<'de>,
{
    let mut input = String::new();
    if path == "-" {
        io::stdin()
            .read_to_string(&mut input)
            .map_err(|source| CliError::InputFile {
                path: "stdin".into(),
                source,
            })?;
    } else {
        input = fs::read_to_string(PathBuf::from(path)).map_err(|source| CliError::InputFile {
            path: path.to_owned(),
            source,
        })?;
    }
    serde_json::from_str(&input).map_err(|error| CliError::InvalidManifest(error.to_string()))
}

fn validate_manifest(name: &str, spec: &Value) -> Result<(), CliError> {
    if name.trim() != name || name.is_empty() || name.len() > 128 {
        return Err(CliError::InvalidManifest(
            "name must contain 1 to 128 trimmed characters".into(),
        ));
    }
    if !spec.is_object() {
        return Err(CliError::InvalidManifest(
            "spec must be a JSON object".into(),
        ));
    }
    Ok(())
}

fn ensure_provider(kind: ServiceKind, service: &ManagedService) -> Result<(), CliError> {
    if service.provider == kind.provider() {
        return Ok(());
    }
    Err(CliError::ApiResponse {
        status: 409,
        code: "provider_mismatch".into(),
        message: format!(
            "service {} belongs to provider {}, not {}",
            service.id,
            service.provider,
            kind.provider()
        ),
    })
}

fn write_services(services: &[ManagedService], format: ApiOutputFormat) -> Result<(), CliError> {
    match format {
        ApiOutputFormat::Json => println!("{}", serde_json::to_string_pretty(services)?),
        ApiOutputFormat::Table => {
            println!("ID\tNAME\tSTATE\tPROJECT\tUPDATED");
            for service in services {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    service.id,
                    service.name,
                    display_state(service),
                    service.project_id,
                    service.updated_at
                );
            }
        }
    }
    Ok(())
}

fn write_service(service: &ManagedService, format: ApiOutputFormat) -> Result<(), CliError> {
    match format {
        ApiOutputFormat::Json => println!("{}", serde_json::to_string_pretty(service)?),
        ApiOutputFormat::Table => {
            println!("FIELD\tVALUE");
            println!("id\t{}", service.id);
            println!("name\t{}", service.name);
            println!("provider\t{}", service.provider);
            println!("state\t{}", display_state(service));
            println!("project_id\t{}", service.project_id);
            println!("generation\t{}", service.generation);
            println!("spec\t{}", compact_json(&service.spec));
            println!("status\t{}", compact_json(&service.status));
            println!("updated_at\t{}", service.updated_at);
        }
    }
    Ok(())
}

fn write_deleted(id: Uuid, format: ApiOutputFormat) -> Result<(), CliError> {
    match format {
        ApiOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({"id": id, "deleted": true}))?
        ),
        ApiOutputFormat::Table => {
            println!("ID\tDELETED");
            println!("{id}\ttrue");
        }
    }
    Ok(())
}

fn write_capacity_wait(service: &ManagedService, format: ApiOutputFormat) -> Result<(), CliError> {
    let wait = &service.status["capacity_wait"];
    match format {
        ApiOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"service_id": service.id, "capacity_wait":wait, "state":display_state(service)}),
            )?
        ),
        ApiOutputFormat::Table => {
            println!("SERVICE ID\tREQUEST ID\tSTATE\tREASON\tDEADLINE");
            println!(
                "{}\t{}\t{}\t{}\t{}",
                service.id,
                wait["id"].as_str().unwrap_or("-"),
                wait["state"]
                    .as_str()
                    .unwrap_or_else(|| display_state(service)),
                wait["reason"].as_str().unwrap_or("-"),
                wait["expires_at"].as_str().unwrap_or("-")
            );
        }
    }
    Ok(())
}

fn display_state(service: &ManagedService) -> &str {
    let wait = &service.status["capacity_wait"];
    if service.state != "deleting" && wait["generation"].as_i64() == Some(service.generation) {
        match wait["state"].as_str() {
            Some("waiting") => return "waiting_for_capacity",
            Some("starting") => return "starting",
            _ => {}
        }
    }
    if service.provider == "flash"
        && service.spec.get("stopped").and_then(Value::as_bool) == Some(true)
        && !matches!(service.state.as_str(), "error" | "deleting")
    {
        let status = service.status.get("status").unwrap_or(&service.status);
        if service.state == "ready" && status.get("stopped").and_then(Value::as_bool) == Some(true)
        {
            "stopped"
        } else {
            "stopping"
        }
    } else {
        &service.state
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

fn not_found(id: Uuid) -> CliError {
    CliError::ApiResponse {
        status: 404,
        code: "not_found".into(),
        message: format!("service {id} was not found"),
    }
}

fn is_transient(error: &CliError) -> bool {
    matches!(
        error,
        CliError::ApiTransport(_)
            | CliError::ApiResponse {
                status: 429 | 502 | 503 | 504,
                ..
            }
    )
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        thread,
    };

    use super::*;

    #[test]
    fn public_peers_cli_preserves_the_other_direction() -> Result<(), Box<dyn std::error::Error>> {
        use clap::Parser;
        let id = Uuid::from_u128(10);
        let target = Uuid::from_u128(11);
        crate::Cli::try_parse_from([
            "heterocloud",
            "flash",
            "public-peers",
            &id.to_string(),
            "--egress",
            "selected",
            "--egress-service",
            &target.to_string(),
        ])?;
        let mut args = PublicPeersArgs {
            id,
            ingress: None,
            ingress_service: vec![],
            egress: Some(PeerMode::Selected),
            egress_service: vec![target],
        };
        let prior = json!({"public_peers":{"ingress":{"mode":"same_organization"}}});
        assert_eq!(
            args.update(&prior, 4)?,
            Some(
                json!({"expected_generation":4,"public_peers":{"ingress":{"mode":"same_organization"},"egress":{"mode":"selected","service_ids":[target]}}})
            )
        );
        args.egress_service.clear();
        assert!(args.update(&prior, 4).is_err());
        args.egress = None;
        assert_eq!(args.update(&prior, 4)?, None);
        Ok(())
    }

    #[test]
    fn flash_lifecycle_commands_do_not_leak_to_other_providers() {
        use clap::Parser;
        for action in ["stop", "start"] {
            assert!(
                crate::Cli::try_parse_from([
                    "heterocloud",
                    "flash",
                    action,
                    "00000000-0000-0000-0000-000000000007",
                    "--no-wait"
                ])
                .is_ok()
            );
            assert!(
                crate::Cli::try_parse_from([
                    "heterocloud",
                    "flow",
                    action,
                    "00000000-0000-0000-0000-000000000007"
                ])
                .is_err()
            );
        }
        assert!(crate::Cli::try_parse_from(["heterocloud", "flash", "list"]).is_ok());
    }

    #[test]
    fn flash_logs_require_a_pod_for_the_previous_container() {
        use clap::Parser;
        let id = "00000000-0000-0000-0000-000000000007";
        assert!(crate::Cli::try_parse_from(["heterocloud", "flash", "logs", id]).is_ok());
        assert!(
            crate::Cli::try_parse_from([
                "heterocloud",
                "flash",
                "logs",
                id,
                "--pod",
                "pod-a",
                "--previous"
            ])
            .is_ok()
        );
        assert!(
            crate::Cli::try_parse_from(["heterocloud", "flash", "logs", id, "--previous"]).is_err()
        );
        assert!(crate::Cli::try_parse_from(["heterocloud", "flow", "logs", id]).is_err());
    }

    #[test]
    fn flash_budget_commands_are_available_only_under_flash() {
        use clap::Parser;
        for arguments in [
            vec!["heterocloud", "flash", "budget", "get"],
            vec![
                "heterocloud",
                "flash",
                "budget",
                "set",
                "--file",
                "budget.json",
            ],
            vec!["heterocloud", "flash", "budget", "delete", "--yes"],
        ] {
            assert!(crate::Cli::try_parse_from(arguments).is_ok());
        }
        assert!(crate::Cli::try_parse_from(["heterocloud", "flow", "budget", "get"]).is_err());
    }

    fn settings(endpoint: &str, allow_insecure_http: bool) -> ApiSettings {
        ApiSettings {
            endpoint: endpoint.into(),
            bearer_token: "hc_0123456789_secret".into(),
            organization_id: Uuid::nil(),
            wait_timeout_seconds: 30,
            allow_insecure_http,
            output: ApiOutputFormat::Json,
        }
    }

    #[test]
    fn rejects_plain_http_without_explicit_opt_in() {
        assert!(matches!(
            ApiClient::new(settings("http://127.0.0.1:8080", false)),
            Err(CliError::InvalidApiEndpoint(_))
        ));
        assert!(ApiClient::new(settings("http://127.0.0.1:8080", true)).is_ok());
    }

    #[test]
    fn builds_stable_service_paths() -> Result<(), Box<dyn std::error::Error>> {
        let client = ApiClient::new(settings("https://cloud.example.test", false))?;
        let id = Uuid::parse_str("0198a118-073f-79e4-9ca4-0c1c2501c031")?;
        assert_eq!(
            client.service_url(ServiceKind::Flash, id)?.as_str(),
            "https://cloud.example.test/api/v1/organizations/00000000-0000-0000-0000-000000000000/flash/services/0198a118-073f-79e4-9ca4-0c1c2501c031"
        );
        assert_eq!(
            client.collection_url(ServiceKind::Flow)?.as_str(),
            "https://cloud.example.test/api/v1/organizations/00000000-0000-0000-0000-000000000000/realtime/services"
        );
        assert_eq!(
            client.collection_url(ServiceKind::Syouyu)?.as_str(),
            "https://cloud.example.test/api/v1/organizations/00000000-0000-0000-0000-000000000000/syouyu/buckets"
        );
        Ok(())
    }

    #[test]
    fn validates_manifest_shape() {
        assert!(validate_manifest("game", &json!({"region": "heteronet-global"})).is_ok());
        assert!(validate_manifest(" game", &json!({})).is_err());
        assert!(validate_manifest("game", &json!([])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn backup_destination_credentials_require_a_private_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), br#"{"access_key":"test","secret_key":"test"}"#)?;
        let path = file.path().to_str().ok_or("path is not UTF-8")?;
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644))?;
        assert!(read_backup_destination_input(path).is_err());
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600))?;
        assert_eq!(read_backup_destination_input(path)?["access_key"], "test");
        Ok(())
    }

    #[test]
    fn flash_manifests_preserve_fixed_and_autoscaling_specs()
    -> Result<(), Box<dyn std::error::Error>> {
        for source in [
            include_str!("../../../examples/cli/flash.json"),
            include_str!("../../../examples/cli/flash-autoscaling.json"),
            include_str!("../../../examples/cli/flash-web.json"),
        ] {
            let original: Value = serde_json::from_str(source)?;
            let create: CreateManifest = serde_json::from_str(source)?;
            validate_manifest(&create.name, &create.spec)?;
            assert_eq!(serde_json::to_value(&create)?, original);
            let update = UpdateManifest {
                project_id: Some(create.project_id),
                name: create.name,
                spec: create.spec,
            };
            assert_eq!(serde_json::to_value(update)?["spec"], original["spec"]);
        }
        Ok(())
    }

    #[tokio::test]
    async fn sends_service_account_authorization_and_project_filter()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || -> io::Result<String> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut buffer = vec![0_u8; 16 * 1024];
            let length = stream.read(&mut buffer)?;
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let body = r#"{"items":[{"id":"0198a118-073f-79e4-9ca4-0c1c2501c031","organization_id":"00000000-0000-0000-0000-000000000000","project_id":"0198a118-073f-79e4-9ca4-0c1c2501c031","provider":"flow","name":"conference","generation":1,"state":"ready","spec":{},"status":{},"created_at":"2026-09-06T00:00:00Z","updated_at":"2026-09-06T00:00:00Z"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )?;
            Ok(request)
        });

        let client = ApiClient::new(settings(&format!("http://{address}"), true))?;
        let project_id = Uuid::parse_str("0198a118-073f-79e4-9ca4-0c1c2501c031")?;
        let services = client.list(ServiceKind::Flow, Some(project_id)).await?;
        let request = server.join().map_err(|_| "mock server panicked")??;

        assert_eq!(services.len(), 1);
        assert!(request.starts_with(&format!(
            "GET /api/v1/organizations/00000000-0000-0000-0000-000000000000/realtime/services?project_id={project_id} HTTP/1.1"
        )));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer hc_0123456789_secret\r\n")
        );
        Ok(())
    }

    #[tokio::test]
    async fn flash_logs_request_is_scoped_and_encodes_the_selected_pod()
    -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || -> io::Result<String> {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut buffer = vec![0_u8; 16 * 1024];
            let length = stream.read(&mut buffer)?;
            let request = String::from_utf8_lossy(&buffer[..length]).into_owned();
            let body =
                r#"{"items":[],"pod":"pod-a","previous":true,"text":"test","truncated":false}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )?;
            Ok(request)
        });
        let id = Uuid::from_u128(7);
        execute_flash(
            FlashArgs {
                command: FlashCommand::Logs {
                    id,
                    pod: Some("pod-a".into()),
                    previous: true,
                    tail_lines: Some(25),
                    since_time: Some("2026-12-01T12:00:00+09:00".parse()?),
                },
            },
            settings(&format!("http://{address}"), true),
        )
        .await?;
        let request = server.join().map_err(|_| "mock server panicked")??;
        assert!(request.starts_with(&format!("GET /api/v1/organizations/{}/flash/services/{id}/logs?pod=pod-a&previous=true&tail_lines=25&since_time=2026-12-01T12%3A00%3A00%2B09%3A00 HTTP/1.1", Uuid::nil())));
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer hc_0123456789_secret\r\n")
        );
        Ok(())
    }
}
