#[path = "flash_backup_destination_routes.rs"]
mod backup_destination_routes;
#[path = "flash_backup_routes.rs"]
mod backup_routes;
#[path = "flash_capacity_waits.rs"]
pub mod flash_capacity_waits;
#[path = "identity_center_routes.rs"]
mod identity_center_routes;
#[path = "flash_operation_routes.rs"]
mod operation_routes;
#[path = "flash_ssh_gateway.rs"]
mod ssh_gateway;
#[path = "flash_ssh_routes.rs"]
mod ssh_routes;
#[path = "vpc_reachability_routes.rs"]
mod vpc_reachability_routes;
use identity_center_routes::{
    add_identity_center_group_user, create_identity_center_assignment,
    create_identity_center_group, create_identity_center_permission_set,
    delete_identity_center_group, delete_identity_center_permission_set, identity_center_users,
    list_identity_center_assignments, list_identity_center_groups,
    list_identity_center_permission_sets, my_identity_center_assignments,
    remove_identity_center_group_user, revoke_identity_center_assignment,
    start_identity_center_session, update_identity_center_permission_set,
};
pub use ssh_gateway::FlashSshGateway;
use std::{
    collections::{BTreeSet, HashMap},
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, State, ws::WebSocketUpgrade,
    },
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use axum_extra::extract::cookie::{Cookie, CookieJar, SameSite};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use email_address::EmailAddress;
use futures_util::{StreamExt, stream};
use heterocloud_auth::{
    constant_time_token_eq, csrf_token, generate_token, hash_password, token_hash, verify_password,
};
use heterocloud_domain::{
    DEFAULT_FLOW_MAX_ROOMS, DEFAULT_FLOW_RATE_LIMIT_BURST,
    DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND, FlashQuotaLimits, FlashSpec, FlowRateLimit,
    FlowSpec, MAX_FLOW_RATE_LIMIT_BURST, MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND, MAX_FLOW_ROOMS,
    Organization, OrganizationId, PolicyDocument, PolicyId, PrincipalId, ProjectId,
    ResourceQuotaLimits, ServiceInstance, ServiceInstanceId, ServiceState, SyouyuQuotaLimits,
    SyouyuSpec, UserId, UserStatus, VpcSpec,
};
use heterocloud_iam::{
    AuthorizationRequest, Decision, RoleTrustDocument, authorize_with_administrator,
    enforce_permissions_boundary, enforce_service_control_policies, enforce_session_policy,
    semantics_digest,
};
use heterocloud_store::{
    AuditEvent, AuthorizationContext, CliAccessTokenPrincipal, CliDeviceApprovalOutcome,
    CliDeviceExchangeOutcome, DeveloperCredentialMint, DeveloperCredentialMintOutcome,
    FlashCapacityWaitOptions, FlashPlacementInput, FlashRateCard, FlashWeeklyBudget,
    FlowDeveloperCredentialRecord, GpuVisibility, MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE,
    MAX_FLOW_DEVELOPER_CREDENTIAL_LIST_SIZE, MAX_REALTIME_METRIC_HISTORY_SAMPLES,
    MAX_USER_LOGIN_EVENTS_PER_USER, NewFlashRateCard, NewFlashWeeklyBudget, NewFlowAccessContext,
    NewFlowDeveloperCredential, NewIamRoleSession, OidcUser, RealtimeMetricCollectionTarget,
    RegisterWithInvitation, SessionUser, Store,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::Duration as CookieDuration;
use tokio::sync::Semaphore;
use url::Url;
use uuid::Uuid;

use crate::{
    config::RuntimeConfig,
    error::ApiError,
    flash_provider::{
        FlashContainerList, FlashPlacementResult, FlashPlacementUnavailable, FlashProviderContext,
        FlashProviderError, FlashProviderProxy, FlashUsageItem, bridge_websockets,
        refresh_autoscaled_status, refresh_autoscaled_statuses,
    },
    flow_access::{FlowAccessInput, SignedFlowAccessContext},
    metrics::fetch_and_record_realtime_metrics,
    oidc::{
        OIDC_TRANSACTION_COOKIE, OidcCallbackQuery, OidcError, OidcLoginIntent,
        clear_transaction_cookie,
    },
    registry::RegistryClient,
    secret_manager::{SecretManagerClient, SecretManagerError},
    syouyu_provider::{
        IssuedSyouyuProviderCredential, SyouyuCredentialLimits, SyouyuProviderContext,
        SyouyuProviderCredential, SyouyuProviderError, SyouyuProviderPermissions,
        SyouyuProviderProxy, SyouyuProviderRejection,
    },
};

const SESSION_COOKIE: &str = "hc_session";
const CSRF_HEADER: &str = "x-heterocloud-csrf";
const CLI_DEVICE_AUTHORIZATION_TTL_SECONDS: i64 = 600;
const CLI_DEVICE_POLL_INTERVAL_SECONDS: i32 = 5;

struct PeerAddress(Option<SocketAddr>);

impl<S> FromRequestParts<S> for PeerAddress
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(address)| *address),
        ))
    }
}

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub config: RuntimeConfig,
    pub flow_client: reqwest::Client,
    pub flash_provider: Option<Arc<FlashProviderProxy>>,
    pub vpc_provider: Option<Arc<crate::vpc_provider::VpcProviderProxy>>,
    pub syouyu_provider: Option<Arc<SyouyuProviderProxy>>,
    pub registry: Option<Arc<RegistryClient>>,
    pub registration_limiter: Arc<Semaphore>,
    pub workload_identity: Option<Arc<crate::workload_identity::WorkloadIdentity>>,
    pub ssh_gateway: Option<Arc<FlashSshGateway>>,
}

pub fn api_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/auth/login", post(login))
        .route("/auth/register", post(register))
        .route("/auth/oidc/start", get(oidc_start))
        .route("/auth/oidc/callback", get(oidc_callback))
        .route("/auth/session", get(session))
        .route("/auth/profile", axum::routing::patch(rename_profile))
        .route("/auth/logout", post(logout))
        .route("/auth/role/exit", post(exit_browser_role))
        .route("/auth/cli/device", post(create_cli_device_authorization))
        .route("/auth/cli/token", post(exchange_cli_device_authorization))
        .route(
            "/auth/cli/device/{user_code}",
            get(get_cli_device_authorization),
        )
        .route(
            "/auth/cli/device/approve",
            post(approve_cli_device_authorization),
        )
        .route("/auth/workload/token", post(exchange_workload_identity))
        .route("/auth/identity", get(identity_context))
        .route("/auth/cli/session", get(cli_session))
        .route("/auth/cli/logout", post(cli_logout))
        .route("/owner/quotas", get(owner_quota_overview))
        .route("/owner/cost-management", get(owner_cost_management))
        .route("/owner/flash/rate-cards", get(owner_flash_rate_cards).put(schedule_owner_flash_rate_card))
        .route("/owner/flash/events",get(operation_routes::owner_events))
        .route("/owner/accounts", get(list_owner_accounts))
        .route("/owner/gpus", get(list_owner_gpus))
        .route(
            "/owner/gpus/{gpu_device_id}",
            axum::routing::put(update_owner_gpu_access),
        )
        .route(
            "/owner/accounts/{user_id}/logins",
            get(list_owner_account_logins),
        )
        .route(
            "/owner/quotas/defaults",
            axum::routing::put(update_owner_quota_defaults),
        )
        .route(
            "/owner/quotas/organizations/{organization_id}",
            axum::routing::put(update_owner_organization_quota)
                .delete(clear_owner_organization_quota),
        )
        .route(
            "/owner/quotas/organizations/{organization_id}/members",
            get(owner_organization_member_quotas),
        )
        .route("/organizations", get(list_organizations).post(create_organization))
        .route("/organizations/join", post(join_organization))
        .route("/organizations/{organization_id}", axum::routing::patch(rename_account))
        .route("/organizations/{organization_id}/organization", get(describe_cloud_organization).patch(rename_cloud_organization))
        .route("/organizations/{organization_id}/organization/tree", get(cloud_organization_tree))
        .route("/organizations/{organization_id}/organization/units", post(create_cloud_organizational_unit))
        .route("/organizations/{organization_id}/organization/units/{unit_id}", axum::routing::patch(rename_cloud_unit))
        .route("/organizations/{organization_id}/organization/accounts", post(create_cloud_member_account))
        .route("/organizations/{organization_id}/organization/accounts/{account_id}", axum::routing::patch(rename_cloud_account))
        .route("/organizations/{organization_id}/organization/accounts/{account_id}/parent", axum::routing::put(move_cloud_member_account))
        .route("/organizations/{organization_id}/organization/policies", get(list_service_control_policies).post(create_service_control_policy))
        .route("/organizations/{organization_id}/organization/policies/{policy_id}/targets/{target_type}/{target_id}", axum::routing::put(attach_service_control_policy).delete(detach_service_control_policy))
        .route("/organizations/{organization_id}/quotas", get(organization_quotas))
        .route("/organizations/{organization_id}/flash/weekly-budget", axum::routing::put(set_flash_weekly_budget).delete(delete_flash_weekly_budget))
        .route("/organizations/{organization_id}/quota-unassigned", get(unassigned_quota_resources))
        .route(
            "/organizations/{organization_id}/quota-unassigned/{kind}/{resource_id}",
            axum::routing::put(assign_quota_resource),
        )
        .route(
            "/organizations/{organization_id}/members/{user_id}/quota",
            axum::routing::put(update_member_quota).delete(clear_member_quota),
        )
        .route(
            "/organizations/{organization_id}/members/{user_id}/role",
            axum::routing::put(update_member_role),
        )
        .route(
            "/organizations/{organization_id}/projects",
            get(list_projects).post(create_project),
        )
        .route("/organizations/{organization_id}/projects/{project_id}", axum::routing::patch(rename_project))
        .route("/organizations/{organization_id}/iam/principals/{principal_id}", axum::routing::patch(set_service_account_enabled))
        .route("/organizations/{organization_id}/iam/users/{principal_id}", axum::routing::patch(rename_iam_user))
        .route("/organizations/{organization_id}/iam/bindings/{binding_id}", axum::routing::delete(delete_iam_binding))
        .route("/organizations/{organization_id}/iam/groups", get(list_iam_groups).post(create_iam_group))
        .route("/organizations/{organization_id}/iam/groups/{group_id}", axum::routing::delete(delete_iam_group))
        .route("/organizations/{organization_id}/iam/groups/{group_id}/users/{principal_id}", axum::routing::put(change_iam_group_member).delete(change_iam_group_member))
        .route("/organizations/{organization_id}/iam/groups/{group_id}/policies/{policy_id}", axum::routing::put(change_iam_group_policy).delete(change_iam_group_policy))
        .route("/organizations/{organization_id}/iam/permissions-boundaries", get(list_permissions_boundaries))
        .route("/organizations/{organization_id}/iam/principals/{principal_id}/permissions-boundary", axum::routing::put(put_permissions_boundary).delete(delete_permissions_boundary))
        .route("/organizations/{organization_id}/iam/roles", get(list_iam_roles).post(create_iam_role))
        .route("/organizations/{organization_id}/iam/roles/{principal_id}", axum::routing::delete(delete_iam_role))
        .route("/organizations/{organization_id}/iam/roles/{principal_id}/trust", axum::routing::put(update_iam_role_trust))
        .route("/organizations/{organization_id}/iam/roles/{principal_id}/sessions", get(list_iam_role_sessions))
        .route("/organizations/{organization_id}/iam/roles/{principal_id}/sessions/{session_id}", axum::routing::delete(revoke_iam_role_session))
        .route("/organizations/{organization_id}/sts/assume-role", post(assume_iam_role))
        .route("/organizations/{organization_id}/sts/caller-identity", get(iam_caller_identity))
        .route("/organizations/{organization_id}/identity-center/users", get(identity_center_users))
        .route("/organizations/{organization_id}/identity-center/groups", get(list_identity_center_groups).post(create_identity_center_group))
        .route("/organizations/{organization_id}/identity-center/groups/{group_id}", axum::routing::delete(delete_identity_center_group))
        .route("/organizations/{organization_id}/identity-center/groups/{group_id}/users/{user_id}", axum::routing::put(add_identity_center_group_user).delete(remove_identity_center_group_user))
        .route("/organizations/{organization_id}/identity-center/permission-sets", get(list_identity_center_permission_sets).post(create_identity_center_permission_set))
        .route("/organizations/{organization_id}/identity-center/permission-sets/{permission_set_id}", axum::routing::put(update_identity_center_permission_set).delete(delete_identity_center_permission_set))
        .route("/organizations/{organization_id}/identity-center/assignments", get(list_identity_center_assignments).post(create_identity_center_assignment))
        .route("/organizations/{organization_id}/identity-center/assignments/{assignment_id}", axum::routing::delete(revoke_identity_center_assignment))
        .route("/organizations/{organization_id}/identity-center/my-assignments", get(my_identity_center_assignments))
        .route("/organizations/{organization_id}/identity-center/my-assignments/{assignment_id}/session", post(start_identity_center_session))
        .route(
            "/organizations/{organization_id}/iam/principals",
            get(list_principals).post(create_service_account),
        )
        .route(
            "/organizations/{organization_id}/iam/policies",
            get(list_policies).post(create_policy),
        )
        .route(
            "/organizations/{organization_id}/iam/bindings",
            get(list_iam_bindings).post(create_binding),
        )
        .route("/organizations/{organization_id}/iam/principals/{principal_id}/api-keys/{key_id}", axum::routing::delete(revoke_iam_api_key))
        .route(
            "/organizations/{organization_id}/iam/principals/{principal_id}/api-keys",
            get(list_api_keys).post(create_api_key),
        )
        .route(
            "/organizations/{organization_id}/invitations",
            post(create_invitation),
        )
        .route(
            "/organizations/{organization_id}/realtime/services",
            get(list_realtime_services).post(create_realtime_service),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}",
            get(get_realtime_service)
                .patch(update_realtime_service)
                .delete(delete_realtime_service),
        )
        .route(
            "/organizations/{organization_id}/vpc/networks",
            get(list_vpcs).post(create_vpc),
        )
        .route(
            "/organizations/{organization_id}/vpc/networks/{vpc_id}",
            get(get_vpc).put(update_vpc).delete(delete_vpc),
        )
        .route(
            "/organizations/{organization_id}/vpc/networks/{vpc_id}/reachability",
            get(vpc_reachability_routes::check),
        )
        .route(
            "/organizations/{organization_id}/flash/services",
            get(list_flash_services).post(create_flash_service),
        )
        .route("/organizations/{organization_id}/flash/backups",get(backup_routes::list_backups))
        .route("/organizations/{organization_id}/flash/backup-destinations",get(backup_destination_routes::list).post(backup_destination_routes::create))
        .route("/organizations/{organization_id}/flash/backup-destinations/{destination_id}/credentials",axum::routing::put(backup_destination_routes::rotate_credentials))
        .route("/organizations/{organization_id}/flash/backups/{backup_id}",get(backup_routes::get_backup).delete(backup_routes::delete_backup))
        .route("/organizations/{organization_id}/flash/backups/{backup_id}/restore",post(backup_routes::restore_backup))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/backups",post(backup_routes::create_backup))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/revisions",get(operation_routes::revisions))
        .route("/organizations/{organization_id}/flash/services/preflight", post(preflight_new_flash_service))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/preflight", post(preflight_existing_flash_service))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/rollback",post(operation_routes::rollback))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/events",get(operation_routes::events))
        .route("/organizations/{organization_id}/flash/events",get(operation_routes::list_events))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/backup-policy",get(operation_routes::get_policy).put(operation_routes::put_policy))
        .route("/organizations/{organization_id}/flash/services/{service_instance_id}/backup-policy/run",post(operation_routes::run_policy))
        .route("/organizations/{organization_id}/flash/backups/{backup_id}/verify",post(operation_routes::verify_backup))
        .route("/flash/gpu-types", get(list_accessible_gpu_types))
        .route(
            "/organizations/{organization_id}/flash/quota",
            get(get_flash_quota),
        )
        .route(
            "/organizations/{organization_id}/flash/usage",
            get(get_flash_usage),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}",
            get(get_flash_service)
                .put(update_flash_service)
                .delete(delete_flash_service),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/secrets",
            get(list_flash_secrets),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/stop",
            post(stop_flash_service),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/start",
            post(start_flash_service),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/load-balancer/secrets/{name}",
            axum::routing::put(put_flash_load_balancer_secret).delete(delete_flash_secret),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/secrets/{name}",
            axum::routing::put(put_flash_secret).delete(delete_flash_secret),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/containers",
            get(list_flash_containers),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/logs",
            get(get_flash_logs),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/domains",
            get(list_flash_domains).post(add_flash_domain),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/domains/{domain_id}",
            axum::routing::delete(remove_flash_domain),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/exec",
            get(exec_flash_container),
        )
        .route(
            "/organizations/{organization_id}/flash/ssh-keys",
            get(ssh_routes::list_keys).post(ssh_routes::create_key),
        )
        .route(
            "/organizations/{organization_id}/flash/ssh-info",
            get(ssh_routes::gateway_info),
        )
        .route(
            "/organizations/{organization_id}/flash/ssh-keys/github-preview",
            post(ssh_routes::github_preview),
        )
        .route(
            "/organizations/{organization_id}/flash/ssh-keys/{key_id}",
            axum::routing::delete(ssh_routes::delete_key),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/ssh-keys",
            get(ssh_routes::service_keys),
        )
        .route(
            "/organizations/{organization_id}/flash/services/{service_instance_id}/ssh-keys/{key_id}",
            axum::routing::put(ssh_routes::attach_service_key).delete(ssh_routes::detach_service_key),
        )
        .route(
            "/flash-ssh/{organization_id}/{service_instance_id}",
            get(ssh_gateway::websocket),
        )
        .route(
            "/organizations/{organization_id}/syouyu/buckets",
            get(list_syouyu_buckets).post(create_syouyu_bucket),
        )
        .route(
            "/organizations/{organization_id}/syouyu/quota",
            get(get_syouyu_quota),
        )
        .route(
            "/organizations/{organization_id}/syouyu/buckets/{service_instance_id}",
            get(get_syouyu_bucket)
                .put(update_syouyu_bucket)
                .delete(delete_syouyu_bucket),
        )
        .route(
            "/organizations/{organization_id}/syouyu/buckets/{service_instance_id}/usage",
            get(get_syouyu_bucket_usage),
        )
        .route(
            "/organizations/{organization_id}/syouyu/buckets/{service_instance_id}/credentials",
            get(list_syouyu_credentials)
                .post(create_syouyu_credential)
                .layer(DefaultBodyLimit::max(SYOUYU_CREDENTIAL_BODY_LIMIT_BYTES)),
        )
        .route(
            "/organizations/{organization_id}/syouyu/buckets/{service_instance_id}/credentials/{credential_id}",
            axum::routing::delete(revoke_syouyu_credential),
        )
        .route(
            "/organizations/{organization_id}/registry",
            get(get_registry),
        )
        .route(
            "/organizations/{organization_id}/registry/images",
            get(list_registry_images),
        )
        .route(
            "/organizations/{organization_id}/registry/images/{digest}",
            axum::routing::delete(delete_registry_image),
        )
        .route(
            "/organizations/{organization_id}/registry/credentials",
            post(create_registry_credential),
        )
        .route(
            "/organizations/{organization_id}/registry/credentials/{credential_id}",
            axum::routing::delete(delete_registry_credential),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/access-credentials",
            post(create_realtime_access_credential)
                .layer(DefaultBodyLimit::max(FLOW_CREDENTIAL_BODY_LIMIT_BYTES)),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/developer-credentials",
            get(list_realtime_developer_credentials)
                .post(create_realtime_developer_credential)
                .layer(DefaultBodyLimit::max(FLOW_CREDENTIAL_BODY_LIMIT_BYTES)),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/developer-credentials/{credential_id}",
            axum::routing::delete(revoke_realtime_developer_credential),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/developer-credentials/{credential_id}/rotate",
            post(rotate_realtime_developer_credential)
                .layer(DefaultBodyLimit::max(FLOW_CREDENTIAL_BODY_LIMIT_BYTES)),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/access-contexts",
            get(list_realtime_access_contexts),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/access-contexts/{context_id}",
            axum::routing::delete(revoke_realtime_access_context),
        )
        .route(
            "/flow/v1/access-credentials",
            get(list_developer_access_contexts)
                .post(create_developer_access_credential)
                .layer(DefaultBodyLimit::max(FLOW_CREDENTIAL_BODY_LIMIT_BYTES)),
        )
        .route(
            "/flow/v1/access-credentials/{context_id}",
            axum::routing::delete(revoke_developer_access_context),
        )
        .route(
            "/organizations/{organization_id}/realtime/services/{service_instance_id}/metrics",
            get(get_realtime_service_metrics),
        )
        .route(
            "/organizations/{organization_id}/projects/{project_id}/realtime/services/{service_instance_id}/metrics/history",
            get(get_realtime_service_metrics_history),
        )
        .route(
            "/organizations/{organization_id}/audit-events",
            get(list_audit_events),
        )
        .with_state(state)
}

async fn live() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn ready(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, ApiError> {
    state.store.ping().await.map_err(ApiError::from_store)?;
    Ok((StatusCode::OK, Json(json!({ "status": "ready" }))))
}

#[derive(Clone, Debug, Default, Serialize)]
struct FlashRuntimeUsage {
    cpu_millicore_seconds: u64,
    memory_mib_seconds: u64,
    gpu_seconds: u64,
}

impl FlashRuntimeUsage {
    fn add(&mut self, item: &FlashUsageItem) {
        self.cpu_millicore_seconds = self
            .cpu_millicore_seconds
            .saturating_add(item.weekly_usage.cpu_millicore_seconds);
        self.memory_mib_seconds = self
            .memory_mib_seconds
            .saturating_add(item.weekly_usage.memory_mib_seconds);
        self.gpu_seconds = self
            .gpu_seconds
            .saturating_add(item.weekly_usage.gpu_seconds);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
struct FlashCurrentAllocation {
    active_services: u64,
    ready_replicas: u64,
    cpu_millis: u64,
    memory_mib: u64,
    gpus: u64,
}

impl FlashCurrentAllocation {
    fn add(&mut self, item: &FlashUsageItem) {
        if item.active {
            self.active_services = self.active_services.saturating_add(1);
        }
        let replicas = u64::from(item.ready_replicas);
        self.ready_replicas = self.ready_replicas.saturating_add(replicas);
        self.cpu_millis = self
            .cpu_millis
            .saturating_add(replicas.saturating_mul(u64::from(item.cpu_millis)));
        self.memory_mib = self
            .memory_mib
            .saturating_add(replicas.saturating_mul(u64::from(item.memory_mib)));
        self.gpus = self
            .gpus
            .saturating_add(replicas.saturating_mul(u64::from(item.gpu_count)));
    }
}

fn summarize_flash_usage(items: &[FlashUsageItem]) -> (FlashRuntimeUsage, FlashCurrentAllocation) {
    let mut usage = FlashRuntimeUsage::default();
    let mut current = FlashCurrentAllocation::default();
    for item in items {
        usage.add(item);
        current.add(item);
    }
    (usage, current)
}

#[derive(Debug, Serialize)]
struct FlashCostManagement {
    generated_at: i64,
    week_started_at: i64,
    week_ends_at: i64,
    limits: FlashQuotaLimits,
    usage: FlashRuntimeUsage,
    current: FlashCurrentAllocation,
    services: Vec<FlashUsageItem>,
    estimate: FlashEstimate,
    can_manage_budget: bool,
}

#[derive(Debug, Serialize)]
struct OwnerFlashCostTenant {
    organization: Organization,
    limits: FlashQuotaLimits,
    usage: FlashRuntimeUsage,
    current: FlashCurrentAllocation,
    services: Vec<FlashUsageItem>,
    estimate: FlashEstimate,
}

/// An estimate is based only on the current week's metered Flash allocations.
/// It deliberately does not claim to be an invoice or a complete cloud bill.
#[derive(Debug, Serialize)]
struct FlashEstimate {
    rate_card: Option<FlashRateCard>,
    budget: Option<FlashWeeklyBudget>,
    amount_microunits: Option<u64>,
    warning_reached: Option<bool>,
}

fn estimate_flash_cost(usage: &FlashRuntimeUsage, rate: &FlashRateCard) -> Option<u64> {
    // Use a common denominator and round once, avoiding floating point and
    // discrepancies caused by rounding each resource separately.
    const DENOMINATOR: u128 = 460_800_000;
    let cpu = u128::from(usage.cpu_millicore_seconds)
        .checked_mul(u128::try_from(rate.cpu_microunits_per_vcpu_hour).ok()?)?
        .checked_mul(128)?;
    let memory = u128::from(usage.memory_mib_seconds)
        .checked_mul(u128::try_from(rate.memory_microunits_per_gib_hour).ok()?)?
        .checked_mul(125)?;
    let gpu = u128::from(usage.gpu_seconds)
        .checked_mul(u128::try_from(rate.gpu_microunits_per_gpu_hour).ok()?)?
        .checked_mul(128_000)?;
    let amount = cpu
        .checked_add(memory)?
        .checked_add(gpu)?
        .checked_add(DENOMINATOR / 2)?
        / DENOMINATOR;
    // JSON clients commonly use IEEE-754 numbers. Return unknown rather than
    // silently losing monetary precision beyond the safe integer range.
    u64::try_from(amount)
        .ok()
        .filter(|amount| *amount <= 9_007_199_254_740_991)
}

fn flash_estimate(
    usage: &FlashRuntimeUsage,
    rate_card: Option<FlashRateCard>,
    budget: Option<FlashWeeklyBudget>,
) -> FlashEstimate {
    let amount_microunits = rate_card
        .as_ref()
        .and_then(|rate| estimate_flash_cost(usage, rate));
    let warning_reached = rate_card
        .as_ref()
        .zip(budget.as_ref())
        .and_then(|(rate, limit)| {
            if rate.currency != limit.currency {
                return None;
            }
            let amount = amount_microunits?;
            let budget = u128::try_from(limit.amount_microunits).ok()?;
            let threshold = u128::try_from(limit.warning_percentage).ok()?;
            Some(u128::from(amount) * 100 >= budget * threshold)
        });
    FlashEstimate {
        rate_card,
        budget,
        amount_microunits,
        warning_reached,
    }
}

fn utc_week_start(epoch: i64) -> i64 {
    (epoch - 345_600).div_euclid(604_800) * 604_800 + 345_600
}

async fn owner_flash_rate_cards(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let items = state
        .store
        .flash_rate_cards()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({"items": items})))
}

async fn schedule_owner_flash_rate_card(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(input): Json<NewFlashRateCard>,
) -> Result<Json<FlashRateCard>, ApiError> {
    let owner = require_owner(&state, &headers, &jar, peer, true).await?;
    let next_week = utc_week_start(Utc::now().timestamp()) + 604_800;
    let rate = state
        .store
        .schedule_flash_rate_card(&input, owner.user.user.id, next_week)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(rate))
}

async fn flash_budget_administrator(
    state: &AppState,
    actor: &AuthenticatedActor,
    org: OrganizationId,
    audit: bool,
) -> Result<(), ApiError> {
    let (_, context) = quota_human_context(state, actor, org).await?;
    let identity_center = matches!(actor, AuthenticatedActor::RoleSession { session, .. } if session.identity_center_user_id.is_some());
    if !identity_center && !matches!(context.role.as_str(), "owner" | "admin") {
        return Err(ApiError::Forbidden);
    }
    authorize_actor_impl(
        state,
        actor,
        org,
        "billing:ManageBudget",
        &organization_resource(org.0, "billing/flash-weekly-budget"),
        false,
        audit,
    )
    .await?;
    Ok(())
}

async fn set_flash_weekly_budget(
    State(state): State<Arc<AppState>>,
    Path(org): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<NewFlashWeeklyBudget>,
) -> Result<Json<FlashWeeklyBudget>, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let org = OrganizationId(org);
    flash_budget_administrator(&state, &actor, org, true).await?;
    Ok(Json(
        state
            .store
            .set_flash_weekly_budget(org, &input)
            .await
            .map_err(ApiError::from_store)?,
    ))
}

async fn delete_flash_weekly_budget(
    State(state): State<Arc<AppState>>,
    Path(org): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let org = OrganizationId(org);
    flash_budget_administrator(&state, &actor, org, true).await?;
    state
        .store
        .delete_flash_weekly_budget(org)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn provider_flash_usage(
    state: &AppState,
) -> Result<crate::flash_provider::FlashUsageSnapshot, ApiError> {
    let provider = state
        .flash_provider
        .as_deref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    provider.list_usage().await.map_err(|error| {
        tracing::warn!(error = %error, "Flash usage lookup failed");
        ApiError::FlashProviderUnavailable
    })
}

async fn owner_cost_management(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let (tenants, snapshot) = tokio::try_join!(
        async {
            state
                .store
                .list_resource_quota_tenants()
                .await
                .map_err(ApiError::from_store)
        },
        provider_flash_usage(&state)
    )?;
    let (usage, current) = summarize_flash_usage(&snapshot.items);
    let (rate, budgets) = tokio::try_join!(
        async {
            state
                .store
                .flash_rate_for_week(snapshot.week_started_at)
                .await
                .map_err(ApiError::from_store)
        },
        async {
            state
                .store
                .all_flash_weekly_budgets()
                .await
                .map_err(ApiError::from_store)
        },
    )?;
    let mut budgets_by_organization = budgets
        .into_iter()
        .map(|budget| (budget.organization_id, budget))
        .collect::<HashMap<_, _>>();
    let mut usage_by_organization = HashMap::<OrganizationId, Vec<FlashUsageItem>>::new();
    for item in snapshot.items {
        usage_by_organization
            .entry(item.organization_id)
            .or_default()
            .push(item);
    }
    let tenants = tenants
        .into_iter()
        .map(|tenant| {
            let services = usage_by_organization
                .remove(&tenant.organization.id)
                .unwrap_or_default();
            let (usage, current) = summarize_flash_usage(&services);
            OwnerFlashCostTenant {
                estimate: flash_estimate(
                    &usage,
                    rate.clone(),
                    budgets_by_organization.remove(&tenant.organization.id.0),
                ),
                organization: tenant.organization,
                limits: tenant.effective_limits.flash,
                usage,
                current,
                services,
            }
        })
        .collect::<Vec<_>>();
    Ok(Json(json!({
        "generated_at": snapshot.generated_at,
        "week_started_at": snapshot.week_started_at,
        "week_ends_at": snapshot.week_started_at.saturating_add(7 * 24 * 60 * 60),
        "usage": usage,
        "current": current,
        "tenants": tenants,
    })))
}

async fn owner_quota_overview(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    let owner = require_owner(&state, &headers, &jar, peer, false).await?;
    let defaults = state
        .store
        .resource_quota_defaults()
        .await
        .map_err(ApiError::from_store)?;
    let mut tenants = state
        .store
        .list_resource_quota_tenants()
        .await
        .map_err(ApiError::from_store)?;
    if let Some(registry) = state.registry.as_ref() {
        let organization_ids = tenants
            .iter()
            .map(|tenant| tenant.organization.id)
            .collect::<Vec<_>>();
        let storage_results = stream::iter(organization_ids)
            .map(|organization_id| {
                let registry = Arc::clone(registry);
                async move {
                    (
                        organization_id,
                        registry.organization_storage_usage(organization_id).await,
                    )
                }
            })
            .buffer_unordered(8)
            .collect::<Vec<_>>()
            .await;
        let mut storage_by_organization = HashMap::with_capacity(storage_results.len());
        for (organization_id, result) in storage_results {
            match result {
                Ok(storage_bytes) => {
                    storage_by_organization.insert(organization_id, storage_bytes);
                }
                Err(error) => tracing::warn!(
                    %organization_id,
                    error = %error,
                    "owner registry usage lookup failed"
                ),
            }
        }
        for tenant in &mut tenants {
            tenant.usage.registry_storage_bytes =
                storage_by_organization.remove(&tenant.organization.id);
        }
    }
    let syouyu_targets = state
        .store
        .list_syouyu_usage_targets()
        .await
        .map_err(ApiError::from_store)?;
    crate::quota_usage::populate_syouyu_usage(
        &mut tenants,
        syouyu_targets,
        state.syouyu_provider.as_deref(),
        PrincipalId(owner.user.user.id.0),
    )
    .await;
    let organization_service_quotas_enabled = state
        .store
        .organization_service_quotas_enabled()
        .await
        .map_err(ApiError::from_store)?;
    let organization_flash_weekly_quotas_enabled = state
        .store
        .organization_flash_weekly_quotas_enabled()
        .await
        .map_err(ApiError::from_store)?;
    let organization_registry_credentials_enabled = state
        .store
        .organization_registry_credentials_enabled()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({
        "defaults": defaults,
        "tenants": tenants,
        "organization_service_quotas_enabled": organization_service_quotas_enabled,
        "organization_flash_weekly_quotas_enabled": organization_flash_weekly_quotas_enabled,
        "organization_registry_credentials_enabled": organization_registry_credentials_enabled,
    })))
}

async fn owner_organization_member_quotas(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let members = state
        .store
        .organization_member_quotas(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": members })))
}

async fn list_owner_accounts(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let items = state
        .store
        .list_owner_accounts()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

async fn list_owner_gpus(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let items = sync_gpu_catalog_from_provider(&state).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateGpuAccessRequest {
    visibility: GpuVisibility,
    #[serde(default)]
    assigned_user_ids: Vec<Uuid>,
}

async fn update_owner_gpu_access(
    State(state): State<Arc<AppState>>,
    Path(gpu_device_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(request): Json<UpdateGpuAccessRequest>,
) -> Result<Json<heterocloud_store::GpuDeviceRecord>, ApiError> {
    require_owner(&state, &headers, &jar, peer, true).await?;
    state
        .store
        .validate_gpu_access_update(request.visibility, &request.assigned_user_ids)
        .await
        .map_err(ApiError::from_store)?;
    let device = state
        .store
        .gpu_device(gpu_device_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::NotFound)?;
    let provider = state
        .flash_provider
        .as_deref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    provider
        .update_gpu_access(
            &device.management_id,
            &device.gpu_type,
            &device.display_name,
            request.visibility,
            &request.assigned_user_ids,
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "Flash GPU access update failed");
            ApiError::FlashProviderUnavailable
        })?;
    let devices = sync_gpu_catalog_from_provider(&state).await?;
    let updated = devices
        .into_iter()
        .find(|candidate| candidate.id == gpu_device_id)
        .ok_or(ApiError::NotFound)?;
    Ok(Json(updated))
}

async fn sync_gpu_catalog_from_provider(
    state: &AppState,
) -> Result<Vec<heterocloud_store::GpuDeviceRecord>, ApiError> {
    let provider = state
        .flash_provider
        .as_deref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    let catalog = provider.list_gpu_catalog().await.map_err(|error| {
        tracing::warn!(error = %error, "Flash GPU catalog synchronization failed");
        ApiError::FlashProviderUnavailable
    })?;
    match state.store.sync_gpu_catalog(&catalog).await {
        Ok(devices) => Ok(devices),
        Err(heterocloud_store::StoreError::RequestRejected(message)) => {
            tracing::warn!(error = %message, "Flash GPU catalog validation failed");
            Err(ApiError::FlashProviderUnavailable)
        }
        Err(error) => Err(ApiError::from_store(error)),
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerLoginHistoryQuery {
    limit: Option<i64>,
}

async fn list_owner_account_logins(
    State(state): State<Arc<AppState>>,
    Path(user_id): Path<Uuid>,
    Query(query): Query<OwnerLoginHistoryQuery>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<Value>, ApiError> {
    require_owner(&state, &headers, &jar, peer, false).await?;
    let limit = validate_list_limit(query.limit, MAX_USER_LOGIN_EVENTS_PER_USER)?;
    let items = state
        .store
        .list_user_login_events(heterocloud_domain::UserId(user_id), limit)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

async fn update_owner_quota_defaults(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(limits): Json<ResourceQuotaLimits>,
) -> Result<Json<ResourceQuotaLimits>, ApiError> {
    require_owner(&state, &headers, &jar, peer, true).await?;
    let limits = state
        .store
        .update_resource_quota_defaults(&limits)
        .await
        .map_err(ApiError::from_store)?;
    schedule_registry_quota_reconcile(Arc::clone(&state), None);
    Ok(Json(limits))
}

async fn update_owner_organization_quota(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(limits): Json<ResourceQuotaLimits>,
) -> Result<Json<ResourceQuotaLimits>, ApiError> {
    require_owner(&state, &headers, &jar, peer, true).await?;
    let limits = state
        .store
        .set_organization_resource_quota(OrganizationId(organization_id), &limits)
        .await
        .map_err(ApiError::from_store)?;
    schedule_registry_quota_reconcile(
        Arc::clone(&state),
        Some((OrganizationId(organization_id), limits.clone())),
    );
    Ok(Json(limits))
}

async fn clear_owner_organization_quota(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<ResourceQuotaLimits>, ApiError> {
    require_owner(&state, &headers, &jar, peer, true).await?;
    let limits = state
        .store
        .clear_organization_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    schedule_registry_quota_reconcile(
        Arc::clone(&state),
        Some((OrganizationId(organization_id), limits.clone())),
    );
    Ok(Json(limits))
}

fn schedule_registry_quota_reconcile(
    state: Arc<AppState>,
    target: Option<(OrganizationId, ResourceQuotaLimits)>,
) {
    let Some(registry) = state.registry.clone() else {
        return;
    };
    tokio::spawn(async move {
        let targets = match target {
            Some(target) => vec![target],
            None => match state.store.list_resource_quota_tenants().await {
                Ok(tenants) => tenants
                    .into_iter()
                    .map(|tenant| (tenant.organization.id, tenant.effective_limits))
                    .collect(),
                Err(error) => {
                    tracing::warn!(error = %error, "failed to list registry quota reconciliation targets");
                    return;
                }
            },
        };
        for (organization_id, limits) in targets {
            if let Err(error) = registry.ensure_project(organization_id, &limits).await {
                tracing::warn!(
                    %organization_id,
                    error = %error,
                    "registry quota reconciliation failed"
                );
            }
        }
    });
}

async fn get_registry(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "registry:GetRegistry",
        &organization_resource(organization_id, "registry/*"),
    )
    .await?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    let registry = state
        .registry
        .as_deref()
        .ok_or(ApiError::RegistryProviderUnavailable)?;
    let project = registry
        .ensure_project(OrganizationId(organization_id), &limits)
        .await
        .map_err(|error| {
            tracing::warn!(%organization_id, error = %error, "registry project reconciliation failed");
            ApiError::RegistryProviderUnavailable
        })?;
    let credentials = state
        .store
        .list_registry_credentials(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    let image_prefix = project
        .image_prefix()
        .map_err(|_| ApiError::RegistryProviderUnavailable)?;
    Ok(Json(json!({
        "endpoint": project.endpoint,
        "project": project.name,
        "image_prefix": image_prefix,
        "storage_limit_bytes": project.storage_limit_bytes,
        "storage_used_bytes": project.storage_used_bytes,
        "max_credentials": limits.registry.max_credentials,
        "credentials": credentials,
    })))
}

async fn list_registry_images(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "registry:GetRegistry",
        &organization_resource(organization_id, "registry/*"),
    )
    .await?;
    let registry = state
        .registry
        .as_deref()
        .ok_or(ApiError::RegistryProviderUnavailable)?;
    let organization = OrganizationId(organization_id);
    let images = match registry.list_organization_images(organization).await {
        Ok(images) => images,
        Err(error) if error.is_not_found() => {
            let limits = state
                .store
                .effective_resource_quota(organization)
                .await
                .map_err(ApiError::from_store)?;
            let project = registry
                .ensure_project(organization, &limits)
                .await
                .map_err(|error| {
                    tracing::warn!(%organization_id, error = %error, "registry project reconciliation failed");
                    ApiError::RegistryProviderUnavailable
                })?;
            registry.list_images(&project).await.map_err(|error| {
                tracing::warn!(%organization_id, error = %error, "registry image listing failed");
                ApiError::RegistryProviderUnavailable
            })?
        }
        Err(error) => {
            tracing::warn!(%organization_id, error = %error, "registry image listing failed");
            return Err(ApiError::RegistryProviderUnavailable);
        }
    };
    Ok(Json(json!({ "items": images })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteRegistryImageQuery {
    repository: String,
}

async fn delete_registry_image(
    State(state): State<Arc<AppState>>,
    Path((organization_id, digest)): Path<(Uuid, String)>,
    Query(query): Query<DeleteRegistryImageQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "registry:DeleteImage",
        &organization_resource(organization_id, &format!("registry/image/{digest}")),
    )
    .await?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    let registry = state
        .registry
        .as_deref()
        .ok_or(ApiError::RegistryProviderUnavailable)?;
    let project = registry
        .ensure_project(OrganizationId(organization_id), &limits)
        .await
        .map_err(|error| {
            tracing::warn!(%organization_id, error = %error, "registry project reconciliation failed");
            ApiError::RegistryProviderUnavailable
        })?;
    let images = registry.list_images(&project).await.map_err(|error| {
        tracing::warn!(%organization_id, error = %error, "registry image lookup before deletion failed");
        ApiError::RegistryProviderUnavailable
    })?;
    if !images
        .iter()
        .any(|image| image.repository == query.repository && image.digest == digest)
    {
        return Err(ApiError::NotFound);
    }
    let deleted = registry
        .delete_image(&project, &query.repository, &digest)
        .await
        .map_err(|error| {
            tracing::warn!(
                %organization_id,
                repository = %query.repository,
                %digest,
                error = %error,
                "registry image deletion failed"
            );
            ApiError::RegistryProviderUnavailable
        })?;
    if !deleted {
        return Err(ApiError::NotFound);
    }
    let storage_used_bytes = registry.storage_usage(&project).await.map_err(|error| {
        tracing::warn!(
            %organization_id,
            error = %error,
            "registry usage lookup after image deletion failed"
        );
        ApiError::RegistryProviderUnavailable
    })?;
    Ok(Json(json!({ "storage_used_bytes": storage_used_bytes })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRegistryCredential {
    name: String,
}

async fn create_registry_credential(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateRegistryCredential>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "registry:CreateCredential",
        &organization_resource(organization_id, "registry/credential/*"),
    )
    .await?;
    require_durable_credential_issuer(&actor)?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    let registry = state
        .registry
        .as_deref()
        .ok_or(ApiError::RegistryProviderUnavailable)?;
    let project = registry
        .ensure_project(OrganizationId(organization_id), &limits)
        .await
        .map_err(|error| {
            tracing::warn!(%organization_id, error = %error, "registry project reconciliation failed");
            ApiError::RegistryProviderUnavailable
        })?;
    let reservation = state
        .store
        .reserve_registry_credential(
            OrganizationId(organization_id),
            authorization.principal_id,
            request.name.trim(),
        )
        .await
        .map_err(ApiError::from_store)?;
    let robot_name = format!("hc-{}", reservation.id.simple());
    let secret = match registry.create_push_credential(&project, &robot_name).await {
        Ok(secret) => secret,
        Err(error) => {
            let _ = state
                .store
                .cancel_registry_credential_reservation(
                    OrganizationId(organization_id),
                    reservation.id,
                )
                .await;
            tracing::warn!(%organization_id, error = %error, "registry credential creation failed");
            return Err(ApiError::RegistryProviderUnavailable);
        }
    };
    let credential = match state
        .store
        .activate_registry_credential(
            OrganizationId(organization_id),
            reservation.id,
            secret.robot_id,
            &secret.username,
        )
        .await
    {
        Ok(credential) => credential,
        Err(error) => {
            let _ = registry.delete_credential(secret.robot_id).await;
            let _ = state
                .store
                .cancel_registry_credential_reservation(
                    OrganizationId(organization_id),
                    reservation.id,
                )
                .await;
            return Err(ApiError::from_store(error));
        }
    };
    let login_host = project
        .authority()
        .map_err(|_| ApiError::RegistryProviderUnavailable)?;
    let image_prefix = project
        .image_prefix()
        .map_err(|_| ApiError::RegistryProviderUnavailable)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "credential": credential,
            "username": secret.username,
            "password": secret.password,
            "login_host": login_host,
            "login_command": format!("docker login {login_host} --username '{}' --password-stdin", credential.username.as_deref().unwrap_or("")),
            "image_prefix": image_prefix,
        })),
    ))
}

async fn delete_registry_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, credential_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "registry:DeleteCredential",
        &organization_resource(
            organization_id,
            &format!("registry/credential/{credential_id}"),
        ),
    )
    .await?;
    let credential = state
        .store
        .registry_credential_for_delete(OrganizationId(organization_id), credential_id)
        .await
        .map_err(ApiError::from_store)?;
    let robot_id = credential.harbor_robot_id.ok_or(ApiError::Internal)?;
    let registry = state
        .registry
        .as_deref()
        .ok_or(ApiError::RegistryProviderUnavailable)?;
    registry
        .delete_credential(robot_id)
        .await
        .map_err(|error| {
            tracing::warn!(%organization_id, %credential_id, error = %error, "registry credential deletion failed");
            ApiError::RegistryProviderUnavailable
        })?;
    state
        .store
        .delete_registry_credential(OrganizationId(organization_id), credential_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
    email: String,
    password: SecretString,
}

async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(request): Json<LoginRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_same_origin(&state.config, &headers)?;
    if !EmailAddress::is_valid(&request.email) {
        return Err(ApiError::BadRequest("Invalid email address.".into()));
    }
    let password_user = state
        .store
        .password_user_by_email(&request.email)
        .await
        .map_err(ApiError::from_store)?;
    let Some(password_user) = password_user else {
        return Err(ApiError::Unauthorized);
    };
    if password_user.user.status != UserStatus::Active
        || !verify_password(&request.password, &password_user.password_hash)
    {
        return Err(ApiError::Unauthorized);
    }

    let token = generate_token().map_err(|_| ApiError::Internal)?;
    let token_digest = token_hash(token.expose_secret());
    let expires_at = Utc::now()
        + ChronoDuration::from_std(state.config.session_ttl).map_err(|_| ApiError::Internal)?;
    let source_ip = request_source_ip(
        state.config.owner_console_mode,
        &state.config.trusted_proxy_networks,
        &headers,
        peer,
    )
    .map(|address| address.to_string());
    state
        .store
        .create_session(
            password_user.user.id,
            &token_digest,
            expires_at,
            source_ip.as_deref(),
            "local",
        )
        .await
        .map_err(ApiError::from_store)?;
    let session_user = state
        .store
        .session_user(password_user.user.id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Internal)?;
    let csrf = csrf_token(token.expose_secret(), &state.config.csrf_key)
        .map_err(|_| ApiError::Internal)?;
    let cookie = session_cookie(
        token.expose_secret().to_owned(),
        state.config.secure_cookie,
        state.config.session_ttl.as_secs(),
    );
    Ok((
        jar.add(cookie),
        Json(SessionResponse::new(session_user, csrf, false)),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterRequest {
    invitation_code: SecretString,
    email: String,
    display_name: String,
    password: SecretString,
}

async fn register(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
    Json(request): Json<RegisterRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_same_origin(&state.config, &headers)?;
    if !EmailAddress::is_valid(&request.email) {
        return Err(ApiError::BadRequest("Invalid email address.".into()));
    }
    validate_name(&request.display_name)?;
    let invitation_hash = token_hash(request.invitation_code.expose_secret());
    if !state
        .store
        .invitation_available(&invitation_hash)
        .await
        .map_err(ApiError::from_store)?
    {
        return Err(ApiError::from_store(
            heterocloud_store::StoreError::InvitationUnavailable,
        ));
    }
    let _permit = state
        .registration_limiter
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::TooManyRequests)?;
    let password_hash = hash_password(&request.password)
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    let session_user = state
        .store
        .register_with_invitation(RegisterWithInvitation {
            code_hash: &invitation_hash,
            email: &request.email,
            display_name: &request.display_name,
            password_hash: &password_hash,
        })
        .await
        .map_err(ApiError::from_store)?;
    let source_ip = request_source_ip(
        state.config.owner_console_mode,
        &state.config.trusted_proxy_networks,
        &headers,
        peer,
    )
    .map(|address| address.to_string());
    issue_session(&state, jar, session_user, source_ip.as_deref(), "local").await
}

async fn oidc_start(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OidcStartQuery>,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let oidc = state.config.oidc.as_ref().ok_or(ApiError::NotFound)?;
    let start = oidc
        .begin_login(
            &state.config.csrf_key,
            state.config.secure_cookie,
            query.intent.unwrap_or(OidcLoginIntent::Authenticate),
        )
        .await
        .map_err(oidc_api_error)?;
    Ok((
        jar.add(start.transaction_cookie),
        Redirect::to(start.authorization_url.as_str()),
    ))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct OidcStartQuery {
    intent: Option<OidcLoginIntent>,
}

async fn oidc_callback(
    State(state): State<Arc<AppState>>,
    Query(query): Query<OidcCallbackQuery>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Response {
    let transaction_cookie = jar
        .get(OIDC_TRANSACTION_COOKIE)
        .map(|cookie| cookie.value().to_owned());
    let jar = jar.remove(clear_transaction_cookie(state.config.secure_cookie));
    let result = async {
        let oidc = state.config.oidc.as_ref().ok_or(ApiError::NotFound)?;
        let identity = oidc
            .complete_login(
                &query,
                transaction_cookie.as_deref(),
                &state.config.csrf_key,
            )
            .await
            .map_err(oidc_api_error)?;
        if !EmailAddress::is_valid(&identity.email) {
            return Err(ApiError::Unauthorized);
        }
        validate_name(&identity.display_name)?;
        let session_user = state
            .store
            .find_or_create_oidc_user(OidcUser {
                issuer: &identity.issuer,
                subject: &identity.subject,
                email: &identity.email,
                display_name: &identity.display_name,
            })
            .await
            .map_err(ApiError::from_store)?;
        if session_user.user.status != UserStatus::Active {
            return Err(ApiError::Unauthorized);
        }
        let source_ip = request_source_ip(
            state.config.owner_console_mode,
            &state.config.trusted_proxy_networks,
            &headers,
            peer,
        )
        .map(|address| address.to_string());
        let (cookie, _) =
            create_session_cookie(&state, session_user.user.id, source_ip.as_deref(), "oidc")
                .await?;
        Ok::<_, ApiError>((jar.clone().add(cookie), Redirect::to("/console")).into_response())
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => (jar, error).into_response(),
    }
}

async fn session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    PeerAddress(peer): PeerAddress,
) -> Result<Json<SessionResponse>, ApiError> {
    let authenticated = authenticated_session(&state, &jar).await?;
    let active_role = state
        .store
        .browser_active_role(&authenticated.token_hash)
        .await
        .map_err(ApiError::from_store)?;
    let owner_console = active_role.is_none()
        && owner_request_allowed(
            &state.config,
            &headers,
            peer,
            &authenticated.user.user.email,
        );
    let mut response = SessionResponse::new(authenticated.user, authenticated.csrf, owner_console);
    response.active_role = active_role;
    Ok(Json(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameRequest {
    name: String,
}

async fn rename_profile(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<StatusCode, ApiError> {
    let session = authenticated_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    let request_id = Uuid::now_v7().to_string();
    for membership in &session.user.memberships {
        let resource = organization_resource(
            membership.organization_id.0,
            &format!("users/{}/profile", session.user.user.id),
        );
        state
            .store
            .append_audit(&AuditEvent {
                organization_id: Some(membership.organization_id),
                principal_id: Some(membership.principal_id),
                user_id: Some(session.user.user.id),
                request_id: &request_id,
                source_ip: None,
                action: "user:UpdateProfile",
                resource: &resource,
                decision: "allow",
                reason: "self_service_allow",
                metadata: json!({"authentication": {"actor": "user"}}),
            })
            .await
            .map_err(ApiError::from_store)?;
    }
    state
        .store
        .rename_user(session.user.user.id, name)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    require_same_origin(&state.config, &headers)?;
    let authenticated = authenticated_session(&state, &jar).await?;
    require_csrf(&headers, &authenticated.csrf)?;
    state
        .store
        .delete_session(&authenticated.token_hash)
        .await
        .map_err(ApiError::from_store)?;
    let removal = Cookie::build((SESSION_COOKIE, ""))
        .path("/")
        .http_only(true)
        .secure(state.config.secure_cookie)
        .same_site(SameSite::Lax)
        .max_age(CookieDuration::ZERO)
        .build();
    Ok((jar.remove(removal), StatusCode::NO_CONTENT))
}

async fn exit_browser_role(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(ApiError::Forbidden);
    }
    require_same_origin(&state.config, &headers)?;
    let browser = authenticated_session(&state, &jar).await?;
    require_csrf(&headers, &browser.csrf)?;
    state
        .store
        .clear_browser_role(&browser.token_hash)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliDeviceAuthorizationRequest {
    organization_id: Uuid,
}

#[derive(Serialize)]
struct CliDeviceAuthorizationResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    expires_in: i64,
    interval: i32,
}

async fn create_cli_device_authorization(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CliDeviceAuthorizationRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let device_secret = generate_token().map_err(|_| ApiError::Internal)?;
    let device_code = format!("hcd_{}", device_secret.expose_secret());
    let user_code = generate_cli_user_code()?;
    let device_code_hash = token_hash(&device_code);
    let user_code_hash = token_hash(&user_code);
    let expires_at = Utc::now() + ChronoDuration::seconds(CLI_DEVICE_AUTHORIZATION_TTL_SECONDS);
    state
        .store
        .create_cli_device_authorization(
            &device_code_hash,
            &user_code_hash,
            OrganizationId(request.organization_id),
            CLI_DEVICE_POLL_INTERVAL_SECONDS,
            expires_at,
        )
        .await
        .map_err(ApiError::from_store)?;

    let mut verification_uri = state.config.public_origin.clone();
    verification_uri.set_path("/cli/authorize");
    verification_uri.set_query(None);
    verification_uri.set_fragment(None);
    let mut verification_uri_complete = verification_uri.clone();
    verification_uri_complete
        .query_pairs_mut()
        .append_pair("user_code", &user_code);
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(CliDeviceAuthorizationResponse {
            device_code,
            user_code,
            verification_uri: verification_uri.to_string(),
            verification_uri_complete: verification_uri_complete.to_string(),
            expires_in: CLI_DEVICE_AUTHORIZATION_TTL_SECONDS,
            interval: CLI_DEVICE_POLL_INTERVAL_SECONDS,
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CliDeviceTokenRequest {
    device_code: SecretString,
}

async fn exchange_cli_device_authorization(
    State(state): State<Arc<AppState>>,
    Json(request): Json<CliDeviceTokenRequest>,
) -> Result<Response, ApiError> {
    let raw_device_code = request.device_code.expose_secret();
    if !valid_cli_device_code(raw_device_code) {
        return Ok(cli_device_token_error(
            "invalid_grant",
            "The device code is invalid or has already been used.",
        ));
    }
    let token_prefix = Uuid::new_v4().simple().to_string()[..16].to_owned();
    let token_secret = generate_token().map_err(|_| ApiError::Internal)?;
    let access_token = format!("hcu_{token_prefix}_{}", token_secret.expose_secret());
    let access_token_hash = token_hash(&access_token);
    let expires_at = Utc::now()
        + ChronoDuration::from_std(state.config.cli_token_ttl).map_err(|_| ApiError::Internal)?;
    let outcome = state
        .store
        .exchange_cli_device_authorization(
            &token_hash(raw_device_code),
            &token_prefix,
            &access_token_hash,
            expires_at,
        )
        .await
        .map_err(ApiError::from_store)?;
    let (user_id, organization_id, expires_at) = match outcome {
        CliDeviceExchangeOutcome::Pending => {
            return Ok(cli_device_token_error(
                "authorization_pending",
                "Authorization is still pending in the browser.",
            ));
        }
        CliDeviceExchangeOutcome::SlowDown => {
            return Ok(cli_device_token_error(
                "slow_down",
                "Polling is too frequent.",
            ));
        }
        CliDeviceExchangeOutcome::Expired => {
            return Ok(cli_device_token_error(
                "expired_token",
                "The device authorization has expired.",
            ));
        }
        CliDeviceExchangeOutcome::Denied => {
            return Ok(cli_device_token_error(
                "access_denied",
                "The device authorization was denied.",
            ));
        }
        CliDeviceExchangeOutcome::InvalidDeviceCode => {
            return Ok(cli_device_token_error(
                "invalid_grant",
                "The device code is invalid or has already been used.",
            ));
        }
        CliDeviceExchangeOutcome::Issued {
            user_id,
            organization_id,
            expires_at,
            ..
        } => (user_id, organization_id, expires_at),
    };
    let session_user = state
        .store
        .session_user(user_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Internal)?;
    let membership = session_user
        .memberships
        .iter()
        .find(|membership| membership.organization_id == organization_id)
        .ok_or(ApiError::Internal)?;
    let expires_in = (expires_at - Utc::now()).num_seconds().max(0);
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "access_token": access_token,
            "token_type": "Bearer",
            "expires_in": expires_in,
            "expires_at": expires_at,
            "user": session_user.user,
            "organization": membership,
        })),
    )
        .into_response())
}

async fn get_cli_device_authorization(
    State(state): State<Arc<AppState>>,
    Path(user_code): Path<String>,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let authenticated = authenticated_session(&state, &jar).await?;
    let user_code = normalize_cli_user_code(&user_code)?;
    let authorization = state
        .store
        .cli_device_authorization_by_user_code(&token_hash(&user_code))
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::NotFound)?;
    if authorization.expires_at <= Utc::now() {
        return Err(ApiError::BadRequest(
            "The CLI authorization request has expired.".into(),
        ));
    }
    if authorization.status != "pending" {
        return Err(ApiError::Conflict);
    }
    let membership = authenticated
        .user
        .memberships
        .iter()
        .find(|membership| membership.organization_id == authorization.organization_id)
        .ok_or(ApiError::Forbidden)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "user_code": user_code,
            "organization": membership,
            "expires_at": authorization.expires_at,
        })),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveCliDeviceAuthorizationRequest {
    user_code: String,
}

async fn approve_cli_device_authorization(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<ApproveCliDeviceAuthorizationRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let authenticated = authenticated_mutation(&state, &headers, &jar).await?;
    let user_code = normalize_cli_user_code(&request.user_code)?;
    match state
        .store
        .approve_cli_device_authorization(&token_hash(&user_code), authenticated.user.user.id)
        .await
        .map_err(ApiError::from_store)?
    {
        CliDeviceApprovalOutcome::Approved => Ok(StatusCode::NO_CONTENT),
        CliDeviceApprovalOutcome::NotFound => Err(ApiError::NotFound),
        CliDeviceApprovalOutcome::Expired => Err(ApiError::BadRequest(
            "The CLI authorization request has expired.".into(),
        )),
        CliDeviceApprovalOutcome::InvalidState => Err(ApiError::Conflict),
        CliDeviceApprovalOutcome::Forbidden => Err(ApiError::Forbidden),
    }
}

async fn cli_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let authenticated = authenticated_cli_access_token(&state, &headers).await?;
    let membership = authenticated
        .user
        .memberships
        .iter()
        .find(|membership| membership.organization_id == authenticated.organization_id)
        .ok_or(ApiError::Forbidden)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "user": authenticated.user.user,
            "organization": membership,
            "expires_at": authenticated.expires_at,
        })),
    ))
}

async fn cli_logout(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let authenticated = authenticated_cli_access_token(&state, &headers).await?;
    state
        .store
        .revoke_cli_access_token(authenticated.token_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

fn generate_cli_user_code() -> Result<String, ApiError> {
    let secret = generate_token().map_err(|_| ApiError::Internal)?;
    let characters = secret
        .expose_secret()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .map(|character| character.to_ascii_uppercase())
        .collect::<String>();
    if characters.len() != 12 {
        return Err(ApiError::Internal);
    }
    Ok(format!(
        "{}-{}-{}",
        &characters[0..4],
        &characters[4..8],
        &characters[8..12]
    ))
}

fn normalize_cli_user_code(value: &str) -> Result<String, ApiError> {
    let characters = value
        .trim()
        .chars()
        .filter(|character| *character != '-')
        .map(|character| character.to_ascii_uppercase())
        .collect::<String>();
    if characters.len() != 12
        || !characters
            .chars()
            .all(|character| character.is_ascii_alphanumeric())
    {
        return Err(ApiError::BadRequest(
            "Invalid CLI authorization code.".into(),
        ));
    }
    Ok(format!(
        "{}-{}-{}",
        &characters[0..4],
        &characters[4..8],
        &characters[8..12]
    ))
}

fn valid_cli_device_code(value: &str) -> bool {
    value.strip_prefix("hcd_").is_some_and(|secret| {
        secret.len() >= 32
            && secret.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
    })
}

fn cli_device_token_error(code: &'static str, description: &'static str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "error": code,
            "error_description": description,
        })),
    )
        .into_response()
}

async fn list_organizations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let organizations = match actor {
        AuthenticatedActor::User(session) => state
            .store
            .list_organizations(session.user.user.id)
            .await
            .map_err(ApiError::from_store)?,
        AuthenticatedActor::RoleSession { session, .. } => state
            .store
            .organization(OrganizationId(session.organization_id))
            .await
            .map_err(ApiError::from_store)?
            .into_iter()
            .collect(),
        _ => return Err(ApiError::Forbidden),
    };
    Ok(Json(json!({ "items": organizations })))
}

async fn rename_account(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "account:PutAccountName",
        &organization_resource(account_id, "account/*"),
    )
    .await?;
    let account = state
        .store
        .rename_account(OrganizationId(account_id), name)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(account))
}

async fn rename_cloud_organization(
    State(state): State<Arc<AppState>>,
    Path(management_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(management_id),
        "organizations:UpdateOrganization",
        &organization_resource(management_id, "organization/*"),
    )
    .await?;
    state
        .store
        .rename_cloud_organization(OrganizationId(management_id), name)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_cloud_account(
    State(state): State<Arc<AppState>>,
    Path((management_id, account_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(management_id),
        "account:PutAccountName",
        &organization_resource(
            management_id,
            &format!("organization/accounts/{account_id}"),
        ),
    )
    .await?;
    state
        .store
        .rename_cloud_account(
            OrganizationId(management_id),
            OrganizationId(account_id),
            name,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_cloud_unit(
    State(state): State<Arc<AppState>>,
    Path((management_id, unit_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(management_id),
        "organizations:UpdateOrganizationalUnit",
        &organization_resource(management_id, &format!("organization/units/{unit_id}")),
    )
    .await?;
    state
        .store
        .rename_cloud_unit(OrganizationId(management_id), unit_id, name)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn describe_cloud_organization(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:DescribeOrganization",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    let organization = state
        .store
        .cloud_organization_for_account(OrganizationId(account_id))
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(json!(organization)))
}

async fn cloud_organization_tree(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:ListAccounts",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    let tree = state
        .store
        .cloud_organization_tree(OrganizationId(account_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!(tree)))
}

async fn list_service_control_policies(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:ListPolicies",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    let (policies, attachments) = state
        .store
        .list_service_control_policies(OrganizationId(account_id))
        .await
        .map_err(ApiError::from_store)?;
    let enabled = state
        .store
        .service_control_enabled()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(
        json!({ "enabled": enabled, "policies": policies, "attachments": attachments }),
    ))
}

async fn require_service_control_enabled(state: &AppState) -> Result<(), ApiError> {
    if !state
        .store
        .service_control_enabled()
        .await
        .map_err(ApiError::from_store)?
    {
        return Err(ApiError::ServiceControlUnavailable);
    }
    Ok(())
}

async fn create_service_control_policy(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreatePolicy>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    let policy_size = serde_json::to_string(&request.document)
        .map_err(|_| ApiError::Internal)?
        .chars()
        .count();
    if policy_size > 10_240 {
        return Err(ApiError::BadRequest(
            "Service control policies are limited to 10,240 characters.".into(),
        ));
    }
    let document = parse_policy_document(request.document)?;
    require_policy_conditions_enabled(&state, &document).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:CreatePolicy",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    require_service_control_enabled(&state).await?;
    let policy = state
        .store
        .create_service_control_policy(OrganizationId(account_id), &request.name, &document)
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(policy)))
}

async fn modify_service_control_policy_attachment(
    state: &AppState,
    actor: &AuthenticatedActor,
    account_id: Uuid,
    policy_id: Uuid,
    target_type: &str,
    target_id: Uuid,
    attach: bool,
) -> Result<StatusCode, ApiError> {
    authorize_actor(
        state,
        actor,
        OrganizationId(account_id),
        if attach {
            "organizations:AttachPolicy"
        } else {
            "organizations:DetachPolicy"
        },
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    require_service_control_enabled(state).await?;
    state
        .store
        .change_service_control_attachment(
            OrganizationId(account_id),
            target_type,
            target_id,
            policy_id,
            attach,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn attach_service_control_policy(
    State(state): State<Arc<AppState>>,
    Path((account_id, policy_id, target_type, target_id)): Path<(Uuid, Uuid, String, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    modify_service_control_policy_attachment(
        &state,
        &actor,
        account_id,
        policy_id,
        &target_type,
        target_id,
        true,
    )
    .await
}

async fn detach_service_control_policy(
    State(state): State<Arc<AppState>>,
    Path((account_id, policy_id, target_type, target_id)): Path<(Uuid, Uuid, String, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    modify_service_control_policy_attachment(
        &state,
        &actor,
        account_id,
        policy_id,
        &target_type,
        target_id,
        false,
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateOrganizationalUnit {
    parent_id: Uuid,
    name: String,
}

async fn create_cloud_organizational_unit(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateOrganizationalUnit>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:CreateOrganizationalUnit",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    let unit = state
        .store
        .create_cloud_organizational_unit(
            OrganizationId(account_id),
            request.parent_id,
            &request.name,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(unit)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateCloudMemberAccount {
    parent_id: Uuid,
    name: String,
    slug: String,
}

async fn create_cloud_member_account(
    State(state): State<Arc<AppState>>,
    Path(account_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateCloudMemberAccount>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_slug(&request.slug)?;
    validate_name(&request.name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account_id),
        "organizations:CreateAccount",
        &organization_resource(account_id, "organization/*"),
    )
    .await?;
    let user_id = match &actor {
        AuthenticatedActor::User(session) => session.user.user.id,
        AuthenticatedActor::CliToken(token) => token.user.user.id,
        AuthenticatedActor::Workload(_)
        | AuthenticatedActor::RoleSession { .. }
        | AuthenticatedActor::ApiKey { .. } => {
            return Err(ApiError::Forbidden);
        }
    };
    let account = state
        .store
        .create_cloud_member_account(
            OrganizationId(account_id),
            request.parent_id,
            user_id,
            &request.slug,
            &request.name,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(account)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveCloudAccount {
    parent_id: Uuid,
}

async fn move_cloud_member_account(
    State(state): State<Arc<AppState>>,
    Path((management_id, account_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<MoveCloudAccount>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(management_id),
        "organizations:MoveAccount",
        &organization_resource(management_id, "organization/*"),
    )
    .await?;
    state
        .store
        .move_cloud_member_account(
            OrganizationId(management_id),
            OrganizationId(account_id),
            request.parent_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateOrganization {
    slug: String,
    name: String,
}

async fn create_organization(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateOrganization>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_slug(&request.slug)?;
    validate_name(&request.name)?;
    let user_id = match actor {
        AuthenticatedActor::User(session) => session.user.user.id,
        // CLI and workload credentials are scoped to an existing organization;
        // they must not create a separate tenant outside that scope.
        AuthenticatedActor::CliToken(_)
        | AuthenticatedActor::Workload(_)
        | AuthenticatedActor::RoleSession { .. }
        | AuthenticatedActor::ApiKey { .. } => {
            return Err(ApiError::Forbidden);
        }
    };
    let organization = state
        .store
        .create_organization(user_id, &request.slug, &request.name)
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(organization)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JoinOrganization {
    invitation_code: SecretString,
}

async fn join_organization(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<JoinOrganization>,
) -> Result<impl IntoResponse, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(ApiError::Forbidden);
    }
    let authenticated = authenticated_mutation(&state, &headers, &jar).await?;
    let code = request.invitation_code.expose_secret();
    if code.is_empty() || code.len() > 256 {
        return Err(ApiError::BadRequest(
            "The invitation is invalid or no longer available.".into(),
        ));
    }
    let organization = state
        .store
        .join_organization_with_invitation(authenticated.user.user.id, &token_hash(code))
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::OK, Json(organization)))
}

async fn quota_human_context(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization: OrganizationId,
) -> Result<(UserId, AuthorizationContext), ApiError> {
    let user_id = match actor {
        AuthenticatedActor::User(session) => session.user.user.id,
        AuthenticatedActor::CliToken(token) if token.organization_id == organization => {
            token.user.user.id
        }
        AuthenticatedActor::RoleSession { session, .. }
            if session.organization_id == organization.0 =>
        {
            session
                .identity_center_user_id
                .map(UserId)
                .ok_or(ApiError::Forbidden)?
        }
        _ => return Err(ApiError::Forbidden),
    };
    let context = state
        .store
        .authorization_context(user_id, organization)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Forbidden)?;
    Ok((user_id, context))
}

async fn quota_user_for_actor(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization: OrganizationId,
) -> Result<Option<UserId>, ApiError> {
    match actor {
        AuthenticatedActor::User(session) => Ok(Some(session.user.user.id)),
        AuthenticatedActor::CliToken(token) if token.organization_id == organization => {
            Ok(Some(token.user.user.id))
        }
        AuthenticatedActor::Workload(token) if token.organization_id == organization.0 => state
            .store
            .service_quota_user(organization, ServiceInstanceId(token.service_instance_id))
            .await
            .map_err(ApiError::from_store),
        AuthenticatedActor::ApiKey {
            organization_id,
            principal_id,
            ..
        } if *organization_id == organization => state
            .store
            .principal_quota_user(organization, *principal_id)
            .await
            .map_err(ApiError::from_store),
        AuthenticatedActor::RoleSession { session: token, .. }
            if token.organization_id == organization.0 =>
        {
            if let Some(user) = token.identity_center_user_id {
                return Ok(Some(UserId(user)));
            }
            state
                .store
                .principal_quota_user(organization, PrincipalId(token.principal_id))
                .await
                .map_err(ApiError::from_store)
        }
        _ => Err(ApiError::Forbidden),
    }
}

async fn quota_administrator(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization: OrganizationId,
    action: &str,
) -> Result<AuthorizationContext, ApiError> {
    let (_, context) = quota_human_context(state, actor, organization).await?;
    let identity_center = matches!(actor, AuthenticatedActor::RoleSession { session, .. } if session.identity_center_user_id.is_some());
    if !identity_center && !matches!(context.role.as_str(), "owner" | "admin") {
        return Err(ApiError::Forbidden);
    }
    // Use the regular authorization path for its audit record.
    authorize_actor(
        state,
        actor,
        organization,
        action,
        &organization_resource(organization.0, "identity/member-quota/*"),
    )
    .await
}

async fn organization_quotas(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    let (user_id, context) = quota_human_context(&state, &actor, organization).await?;
    let members = state
        .store
        .organization_member_quotas(organization)
        .await
        .map_err(ApiError::from_store)?;
    let own = members
        .iter()
        .find(|member| member.user_id == user_id)
        .ok_or(ApiError::Forbidden)?;
    let identity_center = matches!(&actor, AuthenticatedActor::RoleSession { session, .. } if session.identity_center_user_id.is_some());
    let is_admin = if identity_center {
        match authorize_actor(
            &state,
            &actor,
            organization,
            "identity:ListMemberQuotas",
            &organization_resource(organization_id, "identity/member-quota/*"),
        )
        .await
        {
            Ok(_) => true,
            Err(ApiError::Forbidden) => false,
            Err(error) => return Err(error),
        }
    } else {
        matches!(context.role.as_str(), "owner" | "admin")
    };
    if is_admin {
        if !identity_center {
            authorize_actor(
                &state,
                &actor,
                organization,
                "identity:ListMemberQuotas",
                &organization_resource(organization_id, "identity/member-quota/*"),
            )
            .await?;
        }
        let tenant = state
            .store
            .list_resource_quota_tenants()
            .await
            .map_err(ApiError::from_store)?
            .into_iter()
            .find(|tenant| tenant.organization.id == organization)
            .ok_or(ApiError::NotFound)?;
        let cloud_organization = state
            .store
            .cloud_organization_for_account(organization)
            .await
            .map_err(ApiError::from_store)?
            .ok_or(ApiError::NotFound)?;
        let shared_limits = state
            .store
            .effective_resource_quota(OrganizationId(cloud_organization.management_account_id))
            .await
            .map_err(ApiError::from_store)?;
        let service_quotas_enabled = state
            .store
            .organization_service_quotas_enabled()
            .await
            .map_err(ApiError::from_store)?;
        let weekly_quotas_enabled = state
            .store
            .organization_flash_weekly_quotas_enabled()
            .await
            .map_err(ApiError::from_store)?;
        let registry_credentials_enabled = state
            .store
            .organization_registry_credentials_enabled()
            .await
            .map_err(ApiError::from_store)?;
        Ok(Json(
            json!({ "organization": tenant, "member": own, "members": members,
                "cloud_organization": {"id":cloud_organization.id, "name":cloud_organization.name,
                    "management_account_number":cloud_organization.management_account_number,
                    "effective_limits":shared_limits, "service_quotas_enabled":service_quotas_enabled,
                    "flash_weekly_quotas_enabled":weekly_quotas_enabled,
                    "registry_credentials_enabled":registry_credentials_enabled} }),
        ))
    } else {
        authorize_actor_with_implicit_allow(
            &state,
            &actor,
            organization,
            "identity:GetOwnQuota",
            &organization_resource(organization_id, &format!("identity/member-quota/{user_id}")),
            true,
        )
        .await?;
        Ok(Json(
            json!({ "organization": null, "cloud_organization": null, "member": own, "members": [] }),
        ))
    }
}

async fn update_member_quota(
    State(state): State<Arc<AppState>>,
    Path((organization_id, user_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(limits): Json<ResourceQuotaLimits>,
) -> Result<Json<ResourceQuotaLimits>, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    quota_administrator(&state, &actor, organization, "identity:UpdateMemberQuota").await?;
    let limits = state
        .store
        .set_member_resource_quota(organization, UserId(user_id), Some(&limits))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(limits))
}

async fn unassigned_quota_resources(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    quota_administrator(
        &state,
        &actor,
        organization,
        "identity:ListUnassignedQuotaResources",
    )
    .await?;
    let items = state
        .store
        .unassigned_quota_resources(organization)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({"items": items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignQuotaResource {
    user_id: UserId,
}

async fn assign_quota_resource(
    State(state): State<Arc<AppState>>,
    Path((organization_id, kind, resource_id)): Path<(Uuid, String, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<AssignQuotaResource>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    quota_administrator(&state, &actor, organization, "identity:AssignQuotaResource").await?;
    let service_account = match kind.as_str() {
        "service" => false,
        "service-account" => true,
        _ => return Err(ApiError::NotFound),
    };
    state
        .store
        .assign_quota_resource(organization, resource_id, request.user_id, service_account)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_member_quota(
    State(state): State<Arc<AppState>>,
    Path((organization_id, user_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<ResourceQuotaLimits>, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    quota_administrator(&state, &actor, organization, "identity:UpdateMemberQuota").await?;
    let limits = state
        .store
        .set_member_resource_quota(organization, UserId(user_id), None)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(limits))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMemberRole {
    role: String,
}

async fn update_member_role(
    State(state): State<Arc<AppState>>,
    Path((organization_id, user_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<UpdateMemberRole>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let organization = OrganizationId(organization_id);
    let (_, context) = quota_human_context(&state, &actor, organization).await?;
    if context.role != "owner" {
        return Err(ApiError::Forbidden);
    }
    quota_administrator(&state, &actor, organization, "identity:UpdateMemberRole").await?;
    state
        .store
        .set_organization_member_role(organization, UserId(user_id), &request.role)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_projects(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "project:List",
        &organization_resource(organization_id, "project/*"),
    )
    .await?;
    let projects = state
        .store
        .list_projects(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": projects })))
}

async fn rename_project(
    State(state): State<Arc<AppState>>,
    Path((organization_id, project_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "project:Update",
        &organization_resource(organization_id, &format!("project/{project_id}")),
    )
    .await?;
    let project = state
        .store
        .rename_project(OrganizationId(organization_id), ProjectId(project_id), name)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(project))
}

async fn rename_iam_user(
    State(state): State<Arc<AppState>>,
    Path((organization_id, principal_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<RenameRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = request.name.trim();
    validate_name(name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:UpdateUser",
        &organization_resource(organization_id, &format!("iam/users/{principal_id}")),
    )
    .await?;
    let principal = state
        .store
        .rename_iam_user(
            OrganizationId(organization_id),
            PrincipalId(principal_id),
            name,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(principal))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProject {
    slug: String,
    name: String,
}

async fn create_project(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateProject>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_slug(&request.slug)?;
    validate_name(&request.name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "project:Create",
        &organization_resource(organization_id, "project/*"),
    )
    .await?;
    let project = state
        .store
        .create_project(
            OrganizationId(organization_id),
            &request.slug,
            &request.name,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(project)))
}

async fn require_roles_enabled(state: &AppState) -> Result<(), ApiError> {
    if !state
        .store
        .roles_enabled()
        .await
        .map_err(ApiError::from_store)?
    {
        return Err(ApiError::ServiceControlUnavailable);
    }
    Ok(())
}

fn validate_iam_role_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b))
    {
        return Err(ApiError::BadRequest(
            "Role names must use 1 to 64 ASCII letters, numbers, or +=,.@_-".into(),
        ));
    }
    Ok(())
}

fn validate_role_trust(value: &Value) -> Result<RoleTrustDocument, ApiError> {
    let size = serde_json::to_string(value)
        .map_err(|_| ApiError::Internal)?
        .chars()
        .count();
    if size > 4096 {
        return Err(ApiError::BadRequest(
            "Role trust policies are limited to 4,096 characters.".into(),
        ));
    }
    let trust: RoleTrustDocument = serde_json::from_value(value.clone())
        .map_err(|error| ApiError::BadRequest(format!("Invalid role trust policy: {error}")))?;
    trust
        .validate()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok(trust)
}

async fn list_iam_roles(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:ListRoles",
        &organization_resource(account, "iam/role/*"),
    )
    .await?;
    let items = state
        .store
        .list_iam_roles(OrganizationId(account))
        .await
        .map_err(ApiError::from_store)?;
    let enabled = state
        .store
        .roles_enabled()
        .await
        .map_err(ApiError::from_store)?;
    let browser_switch_enabled = state
        .store
        .browser_roles_enabled()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(
        json!({"items":items,"enabled":enabled,"browser_switch_enabled":browser_switch_enabled}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIamRole {
    name: String,
    trust_policy: Value,
    #[serde(default = "default_role_duration")]
    max_session_seconds: i32,
}
const fn default_role_duration() -> i32 {
    3600
}

async fn create_iam_role(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<CreateIamRole>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_iam_role_name(&input.name)?;
    validate_role_trust(&input.trust_policy)?;
    if !(3600..=43200).contains(&input.max_session_seconds) {
        return Err(ApiError::BadRequest(
            "Maximum session duration must be between one and twelve hours.".into(),
        ));
    }
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:CreateRole",
        &organization_resource(account, "iam/role/*"),
    )
    .await?;
    require_roles_enabled(&state).await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(account)).await?;
    let role = state
        .store
        .create_iam_role(
            OrganizationId(account),
            &input.name,
            &input.trust_policy,
            input.max_session_seconds,
            quota_user,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(role)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateIamRoleTrust {
    trust_policy: Value,
}

async fn update_iam_role_trust(
    State(state): State<Arc<AppState>>,
    Path((account, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<UpdateIamRoleTrust>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_role_trust(&input.trust_policy)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:UpdateAssumeRolePolicy",
        &organization_resource(account, &format!("iam/role/{principal}")),
    )
    .await?;
    require_roles_enabled(&state).await?;
    state
        .store
        .update_iam_role_trust(
            OrganizationId(account),
            PrincipalId(principal),
            &input.trust_policy,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_iam_role(
    State(state): State<Arc<AppState>>,
    Path((account, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:DeleteRole",
        &organization_resource(account, &format!("iam/role/{principal}")),
    )
    .await?;
    require_roles_enabled(&state).await?;
    state
        .store
        .delete_iam_role(OrganizationId(account), PrincipalId(principal))
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_iam_role_sessions(
    State(state): State<Arc<AppState>>,
    Path((account, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:ListRoleSessions",
        &organization_resource(account, &format!("iam/role/{principal}")),
    )
    .await?;
    require_roles_enabled(&state).await?;
    let sessions = state
        .store
        .list_iam_role_sessions(OrganizationId(account), PrincipalId(principal))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({"items":sessions})))
}

async fn revoke_iam_role_session(
    State(state): State<Arc<AppState>>,
    Path((account, principal, session)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:RevokeRoleSession",
        &organization_resource(account, &format!("iam/role/{principal}")),
    )
    .await?;
    require_roles_enabled(&state).await?;
    state
        .store
        .revoke_iam_role_session(OrganizationId(account), PrincipalId(principal), session)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

fn parse_iam_role_arn(arn: &str) -> Result<(&str, &str), ApiError> {
    let rest = arn
        .strip_prefix("arn:heterocloud:iam::")
        .or_else(|| arn.strip_prefix("arn:aws:iam::"))
        .ok_or_else(|| ApiError::BadRequest("Invalid role ARN.".into()))?;
    let (account, name) = rest
        .split_once(":role/")
        .ok_or_else(|| ApiError::BadRequest("Invalid role ARN.".into()))?;
    if account.len() != 12 || !account.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::BadRequest("Invalid role ARN.".into()));
    }
    validate_iam_role_name(name)?;
    Ok((account, name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AssumeIamRole {
    role_arn: String,
    session_name: String,
    #[serde(default = "default_role_duration")]
    duration_seconds: i32,
    #[serde(default)]
    session_policy: Option<Value>,
    #[serde(default)]
    switch_console: bool,
}

async fn assume_iam_role(
    State(state): State<Arc<AppState>>,
    Path(source_account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<AssumeIamRole>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    // Chaining must retain the assigned user's quota and revocation lineage.
    // Until delegated sessions carry that lineage, deny the operation.
    if matches!(&actor, AuthenticatedActor::RoleSession { session, .. } if session.identity_center_user_id.is_some())
    {
        return Err(ApiError::Forbidden);
    }
    require_roles_enabled(&state).await?;
    let browser_switch = if input.switch_console {
        if !state
            .store
            .browser_roles_enabled()
            .await
            .map_err(ApiError::from_store)?
        {
            return Err(ApiError::ServiceControlUnavailable);
        }
        match &actor {
            AuthenticatedActor::User(browser) => Some((browser, None)),
            AuthenticatedActor::RoleSession {
                session,
                browser: Some(browser),
            } => Some((browser, Some(session.id))),
            _ => return Err(ApiError::Forbidden),
        }
    } else {
        None
    };
    let (target_number, role_name) = parse_iam_role_arn(&input.role_arn)?;
    if input.session_name.len() < 2
        || input.session_name.len() > 64
        || !input
            .session_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+=,.@_-".contains(&b))
    {
        return Err(ApiError::BadRequest(
            "Session names must use 2 to 64 ASCII letters, numbers, or +=,.@_-".into(),
        ));
    }
    if !(900..=43200).contains(&input.duration_seconds)
        || (matches!(&actor, AuthenticatedActor::RoleSession { .. })
            && input.duration_seconds > 3600)
    {
        return Err(ApiError::BadRequest(
            "Invalid role session duration.".into(),
        ));
    }
    let session_policy = input
        .session_policy
        .map(|value| {
            let size = serde_json::to_string(&value)
                .map_err(|_| ApiError::Internal)?
                .chars()
                .count();
            if size > 2048 {
                return Err(ApiError::BadRequest(
                    "Session policies are limited to 2,048 characters.".into(),
                ));
            }
            parse_policy_document(value)
        })
        .transpose()?;
    if let Some(document) = &session_policy {
        require_policy_conditions_enabled(&state, document).await?;
    }
    let source = OrganizationId(source_account);
    let context =
        authorize_actor(&state, &actor, source, "sts:AssumeRole", &input.role_arn).await?;
    let (source_number, source_arn) = state
        .store
        .iam_principal_arn(source, context.principal_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Forbidden)?;
    let role = state
        .store
        .find_iam_role(target_number, role_name)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::NotFound)?;
    if state
        .store
        .is_identity_center_role(
            OrganizationId(role.organization_id),
            PrincipalId(role.principal_id),
        )
        .await
        .map_err(ApiError::from_store)?
    {
        return Err(ApiError::Forbidden);
    }
    let trust = validate_role_trust(&role.trust_policy)?;
    let trusted = trust
        .permits(&source_number, &source_arn)
        .map_err(|_| ApiError::Internal)?;
    state.store.append_audit(&AuditEvent {
        organization_id: Some(source), principal_id: Some(context.principal_id), user_id: None,
        request_id: &Uuid::now_v7().to_string(), source_ip: None, action: "sts:AssumeRole",
        resource: &input.role_arn, decision: if trusted { "allow" } else { "deny" },
        reason: if trusted { "role_trust_allow" } else { "role_trust_deny" },
        metadata: json!({"stage":"trust", "source_arn":source_arn, "target_account_id":role.organization_id}),
    }).await.map_err(ApiError::from_store)?;
    if !trusted {
        return Err(ApiError::Forbidden);
    }
    let secret = generate_token().map_err(|_| ApiError::Internal)?;
    let token = format!("hcr_{}", secret.expose_secret());
    let expires_at = Utc::now() + ChronoDuration::seconds(i64::from(input.duration_seconds));
    let id = state
        .store
        .create_iam_role_session(NewIamRoleSession {
            organization_id: OrganizationId(role.organization_id),
            role_principal_id: PrincipalId(role.principal_id),
            source_organization_id: source,
            source_principal_id: context.principal_id,
            source_arn: &source_arn,
            session_name: &input.session_name,
            session_policy: session_policy.as_ref(),
            token_hash: &token_hash(&token),
            expires_at,
            duration_seconds: input.duration_seconds,
            expected_trust_policy: &role.trust_policy,
        })
        .await
        .map_err(ApiError::from_store)?;
    if let Some((browser, previous)) = browser_switch {
        if let Err(error) = state
            .store
            .switch_browser_role(&browser.token_hash, previous, id)
            .await
        {
            let _ = state
                .store
                .revoke_iam_role_session(
                    OrganizationId(role.organization_id),
                    PrincipalId(role.principal_id),
                    id,
                )
                .await;
            return Err(ApiError::from_store(error));
        }
        return Ok((
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::PRAGMA, "no-cache"),
            ],
            Json(json!({"switched":true,"session_id":id,"role_arn":role.arn,
                "account_id":role.organization_id,"principal_id":role.principal_id,"expires_at":expires_at})),
        ));
    }
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(
            json!({"access_token":token,"token_type":"Bearer","session_id":id,"role_arn":role.arn,
            "account_id":role.organization_id,"principal_id":role.principal_id,"expires_at":expires_at}),
        ),
    ))
}

async fn iam_caller_identity(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    require_roles_enabled(&state).await?;
    let context = authorize_actor_with_implicit_allow(
        &state,
        &actor,
        OrganizationId(account),
        "sts:GetCallerIdentity",
        "*",
        true,
    )
    .await?;
    let (account_number, principal_arn) = state
        .store
        .iam_principal_arn(OrganizationId(account), context.principal_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Forbidden)?;
    Ok(Json(
        json!({"account_id":account_number,"arn":principal_arn,"principal_id":context.principal_id}),
    ))
}

async fn list_permissions_boundaries(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:ListPermissionsBoundaries",
        &organization_resource(account, "iam/principal/*"),
    )
    .await?;
    let items = state
        .store
        .list_permissions_boundaries(OrganizationId(account))
        .await
        .map_err(ApiError::from_store)?;
    let enabled = state
        .store
        .service_control_enabled()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({"items":items,"enabled":enabled})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutPermissionsBoundary {
    policy_id: Uuid,
}

async fn change_permissions_boundary(
    state: &AppState,
    actor: &AuthenticatedActor,
    account: Uuid,
    principal: Uuid,
    policy: Option<Uuid>,
) -> Result<StatusCode, ApiError> {
    authorize_actor(
        state,
        actor,
        OrganizationId(account),
        if policy.is_some() {
            "iam:PutPermissionsBoundary"
        } else {
            "iam:DeletePermissionsBoundary"
        },
        &organization_resource(account, &format!("iam/principal/{principal}")),
    )
    .await?;
    require_service_control_enabled(state).await?;
    state
        .store
        .set_permissions_boundary(OrganizationId(account), PrincipalId(principal), policy)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_permissions_boundary(
    State(state): State<Arc<AppState>>,
    Path((account, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<PutPermissionsBoundary>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    change_permissions_boundary(&state, &actor, account, principal, Some(input.policy_id)).await
}

async fn delete_permissions_boundary(
    State(state): State<Arc<AppState>>,
    Path((account, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    change_permissions_boundary(&state, &actor, account, principal, None).await
}

async fn list_iam_groups(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:ListGroups",
        &organization_resource(account, "iam/group/*"),
    )
    .await?;
    let items = state
        .store
        .list_iam_groups(OrganizationId(account))
        .await
        .map_err(ApiError::from_store)?;
    let enabled = state
        .store
        .service_control_enabled()
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items, "enabled": enabled })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateIamGroup {
    name: String,
}

async fn create_iam_group(
    State(state): State<Arc<AppState>>,
    Path(account): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(input): Json<CreateIamGroup>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&input.name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:CreateGroup",
        &organization_resource(account, "iam/group/*"),
    )
    .await?;
    require_service_control_enabled(&state).await?;
    let id = state
        .store
        .create_iam_group(OrganizationId(account), &input.name)
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(json!({"id":id}))))
}

async fn delete_iam_group(
    State(state): State<Arc<AppState>>,
    Path((account, group)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        "iam:DeleteGroup",
        &organization_resource(account, &format!("iam/group/{group}")),
    )
    .await?;
    require_service_control_enabled(&state).await?;
    state
        .store
        .delete_iam_group(OrganizationId(account), group)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn change_iam_group_member(
    State(state): State<Arc<AppState>>,
    Path((account, group, principal)): Path<(Uuid, Uuid, Uuid)>,
    method: axum::http::Method,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let add = method == axum::http::Method::PUT;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        if add {
            "iam:AddUserToGroup"
        } else {
            "iam:RemoveUserFromGroup"
        },
        &organization_resource(account, &format!("iam/group/{group}")),
    )
    .await?;
    require_service_control_enabled(&state).await?;
    state
        .store
        .change_iam_group_member(OrganizationId(account), group, principal, add)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn change_iam_group_policy(
    State(state): State<Arc<AppState>>,
    Path((account, group, policy)): Path<(Uuid, Uuid, Uuid)>,
    method: axum::http::Method,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let attach = method == axum::http::Method::PUT;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(account),
        if attach {
            "iam:AttachGroupPolicy"
        } else {
            "iam:DetachGroupPolicy"
        },
        &organization_resource(account, &format!("iam/group/{group}")),
    )
    .await?;
    require_service_control_enabled(&state).await?;
    state
        .store
        .change_iam_group_policy(OrganizationId(account), group, policy, attach)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_principals(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:ListPrincipals",
        &organization_resource(organization_id, "iam/principal/*"),
    )
    .await?;
    let items = state
        .store
        .list_principals(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateServiceAccount {
    name: String,
}

async fn create_service_account(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateServiceAccount>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:CreatePrincipal",
        &organization_resource(organization_id, "iam/principal/*"),
    )
    .await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(organization_id)).await?;
    let principal = state
        .store
        .create_service_account_owned(OrganizationId(organization_id), &request.name, quota_user)
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(principal)))
}

async fn list_policies(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:ListPolicies",
        &organization_resource(organization_id, "iam/policy/*"),
    )
    .await?;
    let items = state
        .store
        .list_policies(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePolicy {
    name: String,
    document: Value,
}

fn parse_policy_document(value: Value) -> Result<PolicyDocument, ApiError> {
    let document = if value.get("Statement").is_some() {
        PolicyDocument::from_aws_json(value)
            .map_err(|error| ApiError::BadRequest(error.to_string()))?
    } else {
        serde_json::from_value::<PolicyDocument>(value)
            .map_err(|error| ApiError::BadRequest(format!("Invalid policy: {error}")))?
    };
    document
        .validate()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    Ok(document)
}

async fn require_policy_conditions_enabled(
    state: &AppState,
    document: &PolicyDocument,
) -> Result<(), ApiError> {
    if document
        .statements
        .iter()
        .any(|statement| !statement.conditions.is_empty())
        && !state
            .store
            .iam_conditions_enabled()
            .await
            .map_err(ApiError::from_store)?
    {
        return Err(ApiError::BadRequest(
            "IAM policy conditions are not enabled yet.".into(),
        ));
    }
    Ok(())
}

async fn create_policy(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreatePolicy>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    let document = parse_policy_document(request.document)?;
    require_policy_conditions_enabled(&state, &document).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:CreatePolicy",
        &organization_resource(organization_id, "iam/policy/*"),
    )
    .await?;
    let policy = state
        .store
        .create_policy(
            OrganizationId(organization_id),
            &request.name,
            &document,
            &semantics_digest(),
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(policy)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBinding {
    principal_id: Uuid,
    policy_id: Uuid,
}

async fn create_binding(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateBinding>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:CreateBinding",
        &organization_resource(organization_id, "iam/binding/*"),
    )
    .await?;
    let id = state
        .store
        .create_binding(
            OrganizationId(organization_id),
            PrincipalId(request.principal_id),
            PolicyId(request.policy_id),
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::CREATED, Json(json!({ "id": id }))))
}

async fn list_api_keys(
    State(state): State<Arc<AppState>>,
    Path((organization_id, principal_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:ListApiKeys",
        &organization_resource(organization_id, "iam/api-key/*"),
    )
    .await?;
    let items = state
        .store
        .list_api_keys(OrganizationId(organization_id), PrincipalId(principal_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateApiKey {
    name: String,
    expires_in_days: Option<i64>,
}

async fn create_api_key(
    State(state): State<Arc<AppState>>,
    Path((organization_id, principal_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateApiKey>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    if request
        .expires_in_days
        .is_some_and(|days| !(1..=365).contains(&days))
    {
        return Err(ApiError::BadRequest(
            "expires_in_days must be between 1 and 365".into(),
        ));
    }
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "iam:CreateApiKey",
        &organization_resource(organization_id, "iam/api-key/*"),
    )
    .await?;
    authorize_task_role(&state, &actor, organization_id, Some(principal_id)).await?;
    let prefix = Uuid::now_v7().simple().to_string()[..16].to_owned();
    let secret = generate_token().map_err(|_| ApiError::Internal)?;
    let api_key = format!("hc_{prefix}_{}", secret.expose_secret());
    let api_key_hash = token_hash(&api_key);
    let expires_at = request
        .expires_in_days
        .map(|days| Utc::now() + ChronoDuration::days(days));
    let id = state
        .store
        .create_api_key(
            OrganizationId(organization_id),
            PrincipalId(principal_id),
            &request.name,
            &prefix,
            &api_key_hash,
            expires_at,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "name": request.name,
            "prefix": prefix,
            "api_key": api_key,
            "expires_at": expires_at,
        })),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInvitation {
    #[serde(default = "default_invitation_ttl_hours")]
    expires_in_hours: i64,
}

async fn create_invitation(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateInvitation>,
) -> Result<impl IntoResponse, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(ApiError::Forbidden);
    }
    let authenticated = authenticated_mutation(&state, &headers, &jar).await?;
    validate_invitation_ttl(request.expires_in_hours)?;
    authorize_organization(
        &state,
        &authenticated.user,
        OrganizationId(organization_id),
        "identity:CreateInvitation",
        &organization_resource(organization_id, "identity/invitation/*"),
    )
    .await?;
    let code = generate_token().map_err(|_| ApiError::Internal)?;
    let code_hash = token_hash(code.expose_secret());
    let expires_at = Utc::now() + ChronoDuration::hours(request.expires_in_hours);
    let id = state
        .store
        .create_invitation(
            OrganizationId(organization_id),
            authenticated.user.user.id,
            &code_hash,
            expires_at,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "code": code.expose_secret(),
            "max_uses": 1,
            "expires_at": expires_at,
        })),
    ))
}

#[derive(Default, Deserialize)]
struct FlowListQuery {
    project_id: Option<Uuid>,
}

async fn list_realtime_services(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    Query(query): Query<FlowListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:ListServices",
        &organization_resource(organization_id, "realtime/*"),
    )
    .await?;
    let items = state
        .store
        .list_service_instances(
            OrganizationId(organization_id),
            query.project_id.map(ProjectId),
            Some("flow"),
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRealtimeService {
    project_id: Uuid,
    name: String,
    spec: FlowSpec,
}

async fn create_realtime_service(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateRealtimeService>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    validate_flow_spec(&request.spec)?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:CreateService",
        &organization_resource(organization_id, "realtime/*"),
    )
    .await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(organization_id)).await?;
    let instance = state
        .store
        .create_service_instance_for_user(
            OrganizationId(organization_id),
            ProjectId(request.project_id),
            authorization.principal_id,
            "flow",
            &request.name,
            serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
            quota_user,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn get_realtime_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<ServiceInstance>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:GetService",
        &realtime_service_resource(organization_id, service_instance_id),
    )
    .await?;
    Ok(Json(
        realtime_service(&state, organization_id, service_instance_id).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateRealtimeService {
    name: Option<String>,
    spec: Option<FlowSpec>,
}

async fn update_realtime_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<UpdateRealtimeService>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    if request.name.is_none() && request.spec.is_none() {
        return Err(ApiError::BadRequest("name or spec must be supplied".into()));
    }
    let current = realtime_service(&state, organization_id, service_instance_id).await?;
    let name = request.name.unwrap_or(current.name);
    validate_name(&name)?;
    let spec = match request.spec {
        Some(spec) => spec,
        None => deserialize_stored_flow_spec(current.spec)?,
    };
    validate_flow_spec(&spec)?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:UpdateService",
        &realtime_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let service = state
        .store
        .update_service_instance(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "flow",
            authorization.principal_id,
            &name,
            serde_json::to_value(spec).map_err(|_| ApiError::Internal)?,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(service)))
}

async fn delete_realtime_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:DeleteService",
        &realtime_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let service = state
        .store
        .begin_delete_service_instance(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "flow",
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(service)))
}

#[derive(Default, Deserialize)]
struct FlashListQuery {
    project_id: Option<Uuid>,
}

async fn list_accessible_gpu_types(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    sync_gpu_catalog_from_provider(&state).await?;
    let user_id = match &actor {
        AuthenticatedActor::Workload(_) | AuthenticatedActor::RoleSession { .. } => None,
        AuthenticatedActor::User(session) => Some(session.user.user.id),
        AuthenticatedActor::CliToken(token) => Some(token.user.user.id),
        AuthenticatedActor::ApiKey { principal_id, .. } => state
            .store
            .principal_user_id(*principal_id)
            .await
            .map_err(ApiError::from_store)?,
    };
    let items = state
        .store
        .list_accessible_gpu_types(user_id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

async fn get_flash_quota(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<FlashQuotaLimits>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:ListInstances",
        &flash_collection_resource(organization_id),
    )
    .await?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(limits.flash))
}

async fn get_flash_usage(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<FlashCostManagement>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let organization_id = OrganizationId(organization_id);
    authorize_actor(
        &state,
        &actor,
        organization_id,
        "flash:ListInstances",
        &flash_collection_resource(organization_id.0),
    )
    .await?;
    let (limits, snapshot) = tokio::try_join!(
        async {
            state
                .store
                .effective_resource_quota(organization_id)
                .await
                .map_err(ApiError::from_store)
        },
        provider_flash_usage(&state)
    )?;
    let services = snapshot
        .items
        .into_iter()
        .filter(|item| item.organization_id == organization_id)
        .collect::<Vec<_>>();
    let (usage, current) = summarize_flash_usage(&services);
    let (rate, budget) = tokio::try_join!(
        async {
            state
                .store
                .flash_rate_for_week(snapshot.week_started_at)
                .await
                .map_err(ApiError::from_store)
        },
        async {
            state
                .store
                .flash_weekly_budget(organization_id)
                .await
                .map_err(ApiError::from_store)
        },
    )?;
    let estimate = flash_estimate(&usage, rate, budget);
    // Preserve the full IAM decision without a second audit write on each
    // periodic usage refresh. Actual budget changes are always audited.
    let can_manage_budget =
        match flash_budget_administrator(&state, &actor, organization_id, false).await {
            Ok(()) => true,
            Err(ApiError::Forbidden) => false,
            Err(error) => return Err(error),
        };
    Ok(Json(FlashCostManagement {
        generated_at: snapshot.generated_at,
        week_started_at: snapshot.week_started_at,
        week_ends_at: snapshot.week_started_at.saturating_add(7 * 24 * 60 * 60),
        limits: limits.flash,
        usage,
        current,
        services,
        estimate,
        can_manage_budget,
    }))
}

fn vpc_resource(org: Uuid, id: Option<Uuid>) -> String {
    organization_resource(
        org,
        &id.map_or_else(|| "vpc/*".into(), |id| format!("vpc/network/{id}")),
    )
}

async fn authorize_vpc_attachment(
    state: &AppState,
    actor: &AuthenticatedActor,
    org: Uuid,
    spec: &FlashSpec,
) -> Result<(), ApiError> {
    if let Some(network) = &spec.network {
        for group in &network.security_groups {
            authorize_actor(
                state,
                actor,
                OrganizationId(org),
                "vpc:AttachSecurityGroup",
                &format!(
                    "{}/security-group/{group}",
                    vpc_resource(org, Some(network.vpc_id))
                ),
            )
            .await?;
        }
    }
    Ok(())
}

async fn list_vpcs(
    State(state): State<Arc<AppState>>,
    Path(org): Path<Uuid>,
    Query(query): Query<FlashListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:ListNetworks",
        &vpc_resource(org, None),
    )
    .await?;
    let items = state
        .store
        .list_service_instances(
            OrganizationId(org),
            query.project_id.map(ProjectId),
            Some("vpc"),
        )
        .await
        .map_err(ApiError::from_store)?;
    let items = crate::vpc_provider::refresh_many(
        state.vpc_provider.as_deref(),
        authorization.principal_id,
        items,
    )
    .await;
    Ok(Json(json!({"items": items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateVpc {
    project_id: Uuid,
    name: String,
    spec: VpcSpec,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateVpc {
    name: String,
    spec: VpcSpec,
}

async fn vpc_instance(state: &AppState, org: Uuid, id: Uuid) -> Result<ServiceInstance, ApiError> {
    let instance = state
        .store
        .service_instance(ServiceInstanceId(id))
        .await
        .map_err(ApiError::from_store)?
        .filter(|i| i.organization_id == OrganizationId(org) && i.provider == "vpc")
        .ok_or(ApiError::NotFound)?;
    Ok(instance)
}

async fn get_vpc(
    State(state): State<Arc<AppState>>,
    Path((org, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<ServiceInstance>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:GetNetwork",
        &vpc_resource(org, Some(id)),
    )
    .await?;
    let instance = vpc_instance(&state, org, id).await?;
    Ok(Json(
        crate::vpc_provider::refresh(
            state.vpc_provider.as_deref(),
            authorization.principal_id,
            instance,
        )
        .await,
    ))
}

async fn create_vpc(
    State(state): State<Arc<AppState>>,
    Path(org): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateVpc>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    request
        .spec
        .validate()
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let auth = authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:CreateNetwork",
        &vpc_resource(org, None),
    )
    .await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(org)).await?;
    let instance = state
        .store
        .create_service_instance_for_user(
            OrganizationId(org),
            ProjectId(request.project_id),
            auth.principal_id,
            "vpc",
            &request.name,
            serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
            quota_user,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn update_vpc(
    State(state): State<Arc<AppState>>,
    Path((org, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<UpdateVpc>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    request
        .spec
        .validate()
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let auth = authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:UpdateNetwork",
        &vpc_resource(org, Some(id)),
    )
    .await?;
    let instance = state
        .store
        .update_service_instance(
            OrganizationId(org),
            ServiceInstanceId(id),
            "vpc",
            auth.principal_id,
            &request.name,
            serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn delete_vpc(
    State(state): State<Arc<AppState>>,
    Path((org, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let auth = authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:DeleteNetwork",
        &vpc_resource(org, Some(id)),
    )
    .await?;
    let instance = state
        .store
        .begin_delete_service_instance(
            OrganizationId(org),
            ServiceInstanceId(id),
            "vpc",
            auth.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn list_flash_services(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    Query(query): Query<FlashListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:ListInstances",
        &flash_collection_resource(organization_id),
    )
    .await?;
    let items = state
        .store
        .list_service_instances(
            OrganizationId(organization_id),
            query.project_id.map(ProjectId),
            Some("flash"),
        )
        .await
        .map_err(ApiError::from_store)?;
    let mut items = refresh_autoscaled_statuses(
        state.flash_provider.as_deref(),
        authorization.principal_id,
        items,
    )
    .await;
    flash_capacity_waits::attach(&state, OrganizationId(organization_id), &mut items).await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateFlashService {
    project_id: Uuid,
    name: String,
    spec: FlashSpec,
}

#[derive(Deserialize)]
struct FlashPlacementQuery {
    #[serde(default)]
    check_placement: bool,
    wait_for_capacity_seconds: Option<u32>,
}

impl FlashPlacementQuery {
    fn wait(
        &self,
        actor: &AuthenticatedActor,
    ) -> Result<Option<FlashCapacityWaitOptions>, ApiError> {
        self.wait_for_capacity_seconds
            .map(|seconds| {
                if !(30..=900).contains(&seconds) {
                    return Err(ApiError::BadRequest(
                        "wait_for_capacity_seconds must be between 30 and 900.".into(),
                    ));
                }
                let role_session_id = match actor {
                    AuthenticatedActor::RoleSession { session, .. } => Some(session.id),
                    _ => None,
                };
                Ok(FlashCapacityWaitOptions {
                    seconds,
                    role_session_id,
                })
            })
            .transpose()
    }
}

fn validate_new_flash_spec(spec: &FlashSpec) -> Result<(), ApiError> {
    validate_flash_spec(spec)?;
    if spec.restore_from_backup_id.is_some() {
        return Err(ApiError::BadRequest(
            "Use the backup restore endpoint to create a restored service.".into(),
        ));
    }
    if !spec.secret_env.is_empty() || !spec.secret_files.is_empty() {
        return Err(ApiError::BadRequest(
            "Create the Flash service before attaching secrets.".into(),
        ));
    }
    Ok(())
}

async fn create_flash_service(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    Query(query): Query<FlashPlacementQuery>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateFlashService>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let wait = query.wait(&actor)?.filter(|_| !request.spec.stopped);
    validate_name(&request.name)?;
    validate_new_flash_spec(&request.spec)?;
    authorize_vpc_attachment(&state, &actor, organization_id, &request.spec).await?;
    authorize_task_role(&state, &actor, organization_id, request.spec.task_role).await?;
    if request.spec.gpu_type.is_some() {
        sync_gpu_catalog_from_provider(&state).await?;
    }
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:CreateInstance",
        &flash_collection_resource(organization_id),
    )
    .await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(organization_id)).await?;
    let spec = serde_json::to_value(&request.spec).map_err(|_| ApiError::Internal)?;
    if let Some(wait) = wait {
        let instance = state
            .store
            .create_flash_service_waiting(
                OrganizationId(organization_id),
                ProjectId(request.project_id),
                authorization.principal_id,
                &request.name,
                spec,
                quota_user,
                wait,
            )
            .await
            .map_err(ApiError::from_store)?;
        return Ok((StatusCode::ACCEPTED, Json(instance)));
    }
    if query.check_placement && !request.spec.stopped {
        let input = FlashPlacementInput {
            organization_id: OrganizationId(organization_id),
            project_id: ProjectId(request.project_id),
            principal_id: authorization.principal_id,
            service_instance_id: ServiceInstanceId(Uuid::now_v7()),
            existing_generation: None,
            quota_user_id: quota_user,
            spec: spec.clone(),
        };
        check_flash_placement(&state, &request.name, input).await?;
    }
    let instance = state
        .store
        .create_service_instance_for_user(
            OrganizationId(organization_id),
            ProjectId(request.project_id),
            authorization.principal_id,
            "flash",
            &request.name,
            spec,
            quota_user,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn get_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<ServiceInstance>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:GetInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = flash_service(&state, organization_id, service_instance_id).await?;
    let mut instance = refresh_autoscaled_status(
        state.flash_provider.as_deref(),
        authorization.principal_id,
        instance,
    )
    .await;
    flash_capacity_waits::attach(
        &state,
        OrganizationId(organization_id),
        std::slice::from_mut(&mut instance),
    )
    .await?;
    Ok(Json(instance))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateFlashService {
    #[serde(default)]
    project_id: Option<Uuid>,
    name: String,
    spec: FlashSpec,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelFlashCapacityWait {
    cancel_capacity_wait_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdatePublicPeers {
    expected_generation: i64,
    public_peers: heterocloud_domain::FlashPublicPeers,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FlashServiceWrite {
    Edit(FlashServiceEdit),
    Cancel(CancelFlashCapacityWait),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FlashServiceEdit {
    Peers(UpdatePublicPeers),
    Replace(Box<UpdateFlashService>),
}

fn prepare_flash_replacement(spec: &mut FlashSpec, prior: &FlashSpec) -> Result<(), ApiError> {
    // Omission by older clients retains both grants. An explicit {} revokes them.
    if spec.public_peers.is_none() {
        spec.public_peers.clone_from(&prior.public_peers);
    }
    if spec.ssh_enabled.is_none() {
        spec.ssh_enabled = prior.ssh_enabled;
    }
    if spec.restore_from_backup_id.is_some()
        && spec.restore_from_backup_id != prior.restore_from_backup_id
    {
        return Err(ApiError::BadRequest(
            "The disk restore source is immutable.".into(),
        ));
    }
    spec.restore_from_backup_id = prior.restore_from_backup_id;
    validate_flash_spec(spec)
}

async fn preflight_new_flash_service(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(mut request): Json<CreateFlashService>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let org = OrganizationId(organization_id);
    let authorization = authorize_actor(
        &state,
        &actor,
        org,
        "flash:CreateInstance",
        &flash_collection_resource(organization_id),
    )
    .await?;
    validate_name(&request.name)?;
    validate_new_flash_spec(&request.spec)?;
    authorize_vpc_attachment(&state, &actor, organization_id, &request.spec).await?;
    authorize_task_role(&state, &actor, organization_id, request.spec.task_role).await?;
    request.spec.stopped = false;
    let input = FlashPlacementInput {
        organization_id: org,
        principal_id: authorization.principal_id,
        project_id: ProjectId(request.project_id),
        service_instance_id: ServiceInstanceId(Uuid::now_v7()),
        existing_generation: None,
        quota_user_id: quota_user_for_actor(&state, &actor, org).await?,
        spec: serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
    };
    let result = evaluate_flash_placement(&state, &request.name, input).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn preflight_existing_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let org = OrganizationId(organization_id);
    let authorization = authorize_actor(
        &state,
        &actor,
        org,
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, id),
    )
    .await?;
    let existing = flash_service(&state, organization_id, id).await?;
    let prior: FlashSpec = serde_json::from_value(existing.spec).map_err(|_| ApiError::Internal)?;
    // Some clients send Content-Type: application/json on every POST, including
    // requests that deliberately have no manifest.
    let (name, project_id, mut spec) = if body.is_empty() {
        (existing.name, existing.project_id, prior)
    } else {
        let mut request: UpdateFlashService = serde_json::from_slice(&body)
            .map_err(|_| ApiError::BadRequest("Invalid Flash placement manifest.".into()))?;
        validate_name(&request.name)?;
        prepare_flash_replacement(&mut request.spec, &prior)?;
        authorize_vpc_attachment(&state, &actor, organization_id, &request.spec).await?;
        authorize_task_role(&state, &actor, organization_id, request.spec.task_role).await?;
        (
            request.name,
            request
                .project_id
                .map(ProjectId)
                .unwrap_or(existing.project_id),
            request.spec,
        )
    };
    spec.stopped = false;
    let input = FlashPlacementInput {
        organization_id: org,
        principal_id: authorization.principal_id,
        project_id,
        service_instance_id: existing.id,
        existing_generation: Some(existing.generation),
        quota_user_id: None,
        spec: serde_json::to_value(spec).map_err(|_| ApiError::Internal)?,
    };
    let result = evaluate_flash_placement(&state, &name, input).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result)))
}

async fn evaluate_flash_placement(
    state: &AppState,
    name: &str,
    input: FlashPlacementInput,
) -> Result<FlashPlacementResult, ApiError> {
    let existing = input.existing_generation.is_some();
    let mut context = FlashProviderContext {
        principal_id: input.principal_id,
        user_id: None,
        organization_id: input.organization_id,
        project_id: input.project_id,
        service_instance_id: input.service_instance_id,
        generation: input.existing_generation.unwrap_or(1),
    };
    let (spec, subject) = state
        .store
        .preview_flash_placement(input)
        .await
        .map_err(ApiError::from_store)?;
    context.user_id = subject;
    let unavailable = FlashPlacementResult::Unavailable {
        reason: FlashPlacementUnavailable::CapacityMetricsUnavailable,
    };
    Ok(if let Some(provider) = &state.flash_provider {
        provider
            .preflight(context, name, &spec, existing)
            .await
            .unwrap_or(unavailable)
    } else {
        unavailable
    })
}

async fn check_flash_placement(
    state: &AppState,
    name: &str,
    input: FlashPlacementInput,
) -> Result<(), ApiError> {
    if let FlashPlacementResult::Blocked { reason } =
        evaluate_flash_placement(state, name, input).await?
    {
        return Err(ApiError::FlashPlacementBlocked(reason.message()));
    }
    Ok(())
}

async fn update_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FlashPlacementQuery>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(write): Json<FlashServiceWrite>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let edit = match write {
        FlashServiceWrite::Cancel(cancel) => {
            let instance = state
                .store
                .cancel_flash_capacity_wait(
                    OrganizationId(organization_id),
                    ServiceInstanceId(service_instance_id),
                    authorization.principal_id,
                    cancel.cancel_capacity_wait_id,
                )
                .await
                .map_err(ApiError::from_store)?;
            return Ok((StatusCode::ACCEPTED, Json(instance)));
        }
        FlashServiceWrite::Edit(edit) => edit,
    };
    let existing = flash_service(&state, organization_id, service_instance_id).await?;
    let prior: FlashSpec = serde_json::from_value(existing.spec).map_err(|_| ApiError::Internal)?;
    let peers_only = matches!(&edit, FlashServiceEdit::Peers(_));
    let mut request = match edit {
        FlashServiceEdit::Replace(request) => request,
        FlashServiceEdit::Peers(peers) => {
            if peers.expected_generation != existing.generation {
                return Err(ApiError::Conflict);
            }
            let mut spec = prior.clone();
            spec.public_peers = Some(peers.public_peers);
            Box::new(UpdateFlashService {
                name: existing.name.clone(),
                project_id: None,
                spec,
            })
        }
    };
    let wait = query.wait(&actor)?;
    validate_name(&request.name)?;
    prepare_flash_replacement(&mut request.spec, &prior)?;
    authorize_vpc_attachment(&state, &actor, organization_id, &request.spec).await?;
    authorize_task_role(&state, &actor, organization_id, request.spec.task_role).await?;
    if request.spec.gpu_type.is_some() {
        sync_gpu_catalog_from_provider(&state).await?;
    }
    let attached_secrets = request
        .spec
        .effective_secret_env()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?;
    if !attached_secrets.is_empty() {
        let manager = flash_secret_manager(&state).await?;
        let available = manager
            .list(service_instance_id)
            .await
            .map_err(map_secret_error)?;
        if attached_secrets
            .values()
            .any(|name| !available.contains(name))
        {
            return Err(ApiError::BadRequest(
                "Create each referenced secret before attaching it to the service.".into(),
            ));
        }
    }
    let spec = serde_json::to_value(&request.spec).map_err(|_| ApiError::Internal)?;
    let project_id = request.project_id.map(ProjectId);
    let wait = wait.filter(|_| prior.stopped && !request.spec.stopped);
    let check_placement = query.check_placement && !request.spec.stopped && wait.is_none();
    if check_placement {
        let input = FlashPlacementInput {
            organization_id: OrganizationId(organization_id),
            project_id: project_id.unwrap_or(existing.project_id),
            principal_id: authorization.principal_id,
            service_instance_id: existing.id,
            existing_generation: Some(existing.generation),
            quota_user_id: None,
            spec: spec.clone(),
        };
        check_flash_placement(&state, &request.name, input).await?;
    }
    let instance = state
        .store
        .update_service_instance_with_capacity_wait(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "flash",
            authorization.principal_id,
            project_id,
            &request.name,
            spec,
            (peers_only || check_placement || wait.is_some()).then_some(existing.generation),
            wait,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn stop_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    set_flash_service_execution(
        state,
        organization_id,
        service_instance_id,
        headers,
        jar,
        true,
        None,
    )
    .await
}

async fn start_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FlashPlacementQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    set_flash_service_execution(
        state,
        organization_id,
        service_instance_id,
        headers,
        jar,
        false,
        query.wait_for_capacity_seconds,
    )
    .await
}

async fn set_flash_service_execution(
    state: Arc<AppState>,
    organization_id: Uuid,
    service_instance_id: Uuid,
    headers: HeaderMap,
    jar: CookieJar,
    stopped: bool,
    wait_for_capacity_seconds: Option<u32>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let query = FlashPlacementQuery {
        check_placement: false,
        wait_for_capacity_seconds,
    };
    if let Some(wait) = query.wait(&actor)? {
        let instance = state
            .store
            .enqueue_flash_capacity_wait(
                OrganizationId(organization_id),
                ServiceInstanceId(service_instance_id),
                authorization.principal_id,
                wait,
            )
            .await
            .map_err(ApiError::from_store)?;
        return Ok((StatusCode::ACCEPTED, Json(instance)));
    }
    let instance = state
        .store
        .set_flash_service_stopped(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            authorization.principal_id,
            stopped,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

fn validate_flash_secret_name(name: &str) -> Result<(), ApiError> {
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-');
    if valid {
        Ok(())
    } else {
        Err(ApiError::BadRequest(
            "Secret names must be lowercase DNS labels (up to 63 characters).".into(),
        ))
    }
}

fn map_secret_error(error: SecretManagerError) -> ApiError {
    match error {
        SecretManagerError::Missing => ApiError::NotFound,
        SecretManagerError::Unavailable => ApiError::SecretManagerUnavailable,
    }
}

async fn flash_secret_manager(state: &AppState) -> Result<SecretManagerClient, ApiError> {
    let origin = state
        .config
        .secret_manager_origin
        .as_ref()
        .ok_or(ApiError::SecretManagerUnavailable)?;
    SecretManagerClient::login(origin)
        .await
        .map_err(map_secret_error)
}

async fn list_flash_secrets(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:GetInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    flash_service(&state, organization_id, service_instance_id).await?;
    let items = flash_secret_manager(&state)
        .await?
        .list(service_instance_id)
        .await
        .map_err(map_secret_error)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutFlashSecret {
    value: String,
}

async fn put_flash_secret(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, name)): Path<(Uuid, Uuid, String)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<PutFlashSecret>,
) -> Result<StatusCode, ApiError> {
    put_flash_secret_value(
        state,
        organization_id,
        service_instance_id,
        name,
        headers,
        jar,
        request,
        false,
    )
    .await
}

async fn put_flash_load_balancer_secret(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, name)): Path<(Uuid, Uuid, String)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<PutFlashSecret>,
) -> Result<StatusCode, ApiError> {
    put_flash_secret_value(
        state,
        organization_id,
        service_instance_id,
        name,
        headers,
        jar,
        request,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn put_flash_secret_value(
    state: Arc<AppState>,
    organization_id: Uuid,
    service_instance_id: Uuid,
    name: String,
    headers: HeaderMap,
    jar: CookieJar,
    request: PutFlashSecret,
    for_load_balancer: bool,
) -> Result<StatusCode, ApiError> {
    validate_flash_secret_name(&name)?;
    if request.value.is_empty() || request.value.len() > 16_384 || request.value.contains('\0') {
        return Err(ApiError::BadRequest(
            "Secret values must contain 1 to 16384 bytes and cannot contain NUL.".into(),
        ));
    }
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let service = flash_service(&state, organization_id, service_instance_id).await?;
    let spec: FlashSpec =
        serde_json::from_value(service.spec.clone()).map_err(|_| ApiError::Internal)?;
    let manager = flash_secret_manager(&state).await?;
    let existing = manager
        .list(service_instance_id)
        .await
        .map_err(map_secret_error)?;
    if !existing.contains(&name) && existing.len() >= 32 {
        return Err(ApiError::BadRequest(
            "A Flash service can store at most 32 secrets.".into(),
        ));
    }
    let attached_oidc = spec
        .exposure
        .authentication
        .as_ref()
        .is_some_and(|auth| auth.client_secret_ref == name);
    if for_load_balancer || attached_oidc {
        // The signed command is bound to this organization/project/service. Store
        // first, then materialize; a failed transfer is retryable and stays closed.
        manager
            .put(service_instance_id, &name, &request.value)
            .await
            .map_err(map_secret_error)?;
        state
            .flash_provider
            .as_ref()
            .ok_or(ApiError::FlashProviderUnavailable)?
            .write_load_balancer_secret(
                flash_provider_context(&service, authorization.principal_id),
                &name,
                Some(&request.value),
            )
            .await
            .map_err(|_| ApiError::FlashProviderUnavailable)?;
    } else {
        manager
            .put(service_instance_id, &name, &request.value)
            .await
            .map_err(map_secret_error)?;
    }
    if spec
        .effective_secret_env()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?
        .values()
        .any(|attached| attached == &name)
    {
        state
            .store
            .update_service_instance(
                OrganizationId(organization_id),
                ServiceInstanceId(service_instance_id),
                "flash",
                authorization.principal_id,
                &service.name,
                service.spec,
            )
            .await
            .map_err(ApiError::from_store)?;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_flash_secret(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, name)): Path<(Uuid, Uuid, String)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    validate_flash_secret_name(&name)?;
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let service = flash_service(&state, organization_id, service_instance_id).await?;
    let spec: FlashSpec =
        serde_json::from_value(service.spec.clone()).map_err(|_| ApiError::Internal)?;
    if spec
        .effective_secret_env()
        .map_err(|error| ApiError::BadRequest(error.to_string()))?
        .values()
        .any(|attached| attached == &name)
    {
        return Err(ApiError::Conflict);
    }
    if spec
        .exposure
        .authentication
        .as_ref()
        .is_some_and(|auth| auth.client_secret_ref == name)
    {
        return Err(ApiError::Conflict);
    }
    state
        .flash_provider
        .as_ref()
        .ok_or(ApiError::FlashProviderUnavailable)?
        .write_load_balancer_secret(
            flash_provider_context(&service, authorization.principal_id),
            &name,
            None,
        )
        .await
        .map_err(|_| ApiError::FlashProviderUnavailable)?;
    flash_secret_manager(&state)
        .await?
        .delete(service_instance_id, &name)
        .await
        .map_err(map_secret_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_flash_service(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    flash_service(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:DeleteInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    if state.config.secret_manager_origin.is_some()
        && !flash_secret_manager(&state)
            .await?
            .list(service_instance_id)
            .await
            .map_err(map_secret_error)?
            .is_empty()
    {
        return Err(ApiError::BadRequest(
            "Detach and delete the service secrets before deleting the Flash service.".into(),
        ));
    }
    let instance = state
        .store
        .begin_delete_service_instance(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "flash",
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

#[derive(Default, Deserialize)]
struct SyouyuListQuery {
    project_id: Option<Uuid>,
}

async fn get_syouyu_quota(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<SyouyuQuotaLimits>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:ListBuckets",
        &syouyu_collection_resource(organization_id),
    )
    .await?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(limits.syouyu))
}

async fn list_syouyu_buckets(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    Query(query): Query<SyouyuListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:ListBuckets",
        &syouyu_collection_resource(organization_id),
    )
    .await?;
    let items = state
        .store
        .list_service_instances(
            OrganizationId(organization_id),
            query.project_id.map(ProjectId),
            Some("syouyu"),
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSyouyuBucket {
    project_id: Uuid,
    name: String,
    spec: SyouyuSpec,
}

async fn create_syouyu_bucket(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateSyouyuBucket>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_name(&request.name)?;
    validate_syouyu_spec(&request.spec)?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:CreateBucket",
        &syouyu_collection_resource(organization_id),
    )
    .await?;
    let quota_user = quota_user_for_actor(&state, &actor, OrganizationId(organization_id)).await?;
    let instance = state
        .store
        .create_service_instance_for_user(
            OrganizationId(organization_id),
            ProjectId(request.project_id),
            authorization.principal_id,
            "syouyu",
            &request.name,
            serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
            quota_user,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn get_syouyu_bucket(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<ServiceInstance>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:GetBucket",
        &syouyu_bucket_resource(organization_id, service_instance_id),
    )
    .await?;
    Ok(Json(
        syouyu_bucket(&state, organization_id, service_instance_id).await?,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateSyouyuBucket {
    name: String,
    spec: SyouyuSpec,
}

async fn update_syouyu_bucket(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<UpdateSyouyuBucket>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    syouyu_bucket(&state, organization_id, service_instance_id).await?;
    validate_name(&request.name)?;
    validate_syouyu_spec(&request.spec)?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:UpdateBucket",
        &syouyu_bucket_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = state
        .store
        .update_service_instance(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "syouyu",
            authorization.principal_id,
            &request.name,
            serde_json::to_value(request.spec).map_err(|_| ApiError::Internal)?,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

async fn delete_syouyu_bucket(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    syouyu_bucket(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "syouyu:DeleteBucket",
        &syouyu_bucket_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = state
        .store
        .begin_delete_service_instance(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            "syouyu",
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::ACCEPTED, Json(instance)))
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum SyouyuCredentialPermission {
    Read,
    Write,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSyouyuCredential {
    name: String,
    permissions: BTreeSet<SyouyuCredentialPermission>,
}

#[derive(Serialize)]
struct SyouyuCredentialResponse {
    id: Uuid,
    service_instance_id: Uuid,
    name: String,
    access_key_id: String,
    permissions: Vec<SyouyuCredentialPermission>,
    status: String,
    created_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct SyouyuCredentialSecretResponse<'a> {
    credential: SyouyuCredentialResponse,
    secret_access_key: &'a str,
    endpoint: String,
    region: String,
    bucket: String,
}

#[derive(Serialize)]
struct SyouyuUsageResponse {
    quota_bytes: u64,
    quota_objects: u64,
    used_bytes: u64,
    object_count: u64,
    unfinished_upload_bytes: u64,
    credential_count: u64,
}

struct AuthorizedSyouyuProvider {
    provider: Arc<SyouyuProviderProxy>,
    instance: ServiceInstance,
    spec: SyouyuSpec,
    credential_limits: SyouyuCredentialLimits,
    principal_id: PrincipalId,
}

impl AuthorizedSyouyuProvider {
    fn context(&self, permission: &str) -> SyouyuProviderContext {
        SyouyuProviderContext {
            principal_id: self.principal_id,
            organization_id: self.instance.organization_id,
            project_id: self.instance.project_id,
            service_instance_id: self.instance.id,
            permissions: BTreeSet::from([permission.to_owned()]),
            credential_limits: self.credential_limits,
        }
    }
}

async fn get_syouyu_bucket_usage(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let target = authorized_syouyu_provider(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        "syouyu:GetBucketUsage",
        &syouyu_bucket_resource(organization_id, service_instance_id),
    )
    .await?;
    let usage_context = target.context("syouyu.usage.read");
    let overview_context = target.context("syouyu.overview.read");
    let (usage, overview) = tokio::try_join!(
        target.provider.usage(&usage_context),
        target.provider.service_overview(&overview_context),
    )
    .map_err(map_syouyu_provider_error)?;
    if usage.service_instance_id != service_instance_id
        || overview.service_instance_id != service_instance_id
        || usage.quota_bytes != target.spec.quota_bytes
        || usage.quota_objects != target.spec.quota_objects
        || overview.region != target.spec.region
        || overview.bucket_name != target.spec.bucket_name
    {
        tracing::warn!(service_instance_id = %service_instance_id, "Syouyu returned a mismatched service scope");
        return Err(ApiError::SyouyuProviderUnavailable);
    }
    Ok(no_store_response(Json(SyouyuUsageResponse {
        quota_bytes: usage.quota_bytes,
        quota_objects: usage.quota_objects,
        used_bytes: usage.bytes_used,
        object_count: usage.objects_used,
        unfinished_upload_bytes: usage.unfinished_upload_bytes,
        credential_count: overview.active_credentials,
    })))
}

async fn list_syouyu_credentials(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let target = authorized_syouyu_provider(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        "syouyu:ListCredentials",
        &syouyu_credential_collection_resource(organization_id, service_instance_id),
    )
    .await?;
    let credentials = target
        .provider
        .list_credentials(&target.context("syouyu.credential.read"))
        .await
        .map_err(map_syouyu_provider_error)?
        .into_iter()
        .map(|credential| syouyu_credential_response(service_instance_id, credential))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(no_store_response(Json(json!({ "items": credentials }))))
}

async fn create_syouyu_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateSyouyuCredential>,
) -> Result<Response, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let idempotency_key = required_syouyu_idempotency_key(&headers)?;
    validate_syouyu_credential_name(&request.name)?;
    let permissions = syouyu_provider_permissions(&request.permissions)?;
    let target = authorized_syouyu_provider(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        "syouyu:CreateCredential",
        &syouyu_credential_collection_resource(organization_id, service_instance_id),
    )
    .await?;
    let issued = target
        .provider
        .create_credential(
            &target.context("syouyu.credential.create"),
            idempotency_key,
            &request.name,
            permissions,
        )
        .await
        .map_err(map_syouyu_provider_error)?;
    let IssuedSyouyuProviderCredential {
        credential,
        secret_access_key,
        bucket_name,
        endpoint,
    } = issued;
    let credential_id = credential.id;
    let credential = syouyu_credential_response(service_instance_id, credential);
    if bucket_name != target.spec.bucket_name
        || !valid_syouyu_endpoint(&endpoint)
        || credential.is_err()
    {
        tracing::warn!(service_instance_id = %service_instance_id, "Syouyu returned invalid credential scope metadata");
        compensate_syouyu_credential(&target, credential_id, idempotency_key).await;
        return Err(ApiError::SyouyuProviderUnavailable);
    }
    let credential = credential.map_err(|_| ApiError::SyouyuProviderUnavailable)?;
    let response = (
        StatusCode::CREATED,
        Json(SyouyuCredentialSecretResponse {
            credential,
            secret_access_key: secret_access_key.expose_secret(),
            endpoint,
            region: target.spec.region,
            bucket: bucket_name,
        }),
    )
        .into_response();
    Ok(no_store_response(response))
}

async fn revoke_syouyu_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, credential_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let idempotency_key = required_syouyu_idempotency_key(&headers)?;
    let target = authorized_syouyu_provider(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        "syouyu:RevokeCredential",
        &syouyu_credential_resource(organization_id, service_instance_id, credential_id),
    )
    .await?;
    target
        .provider
        .revoke_credential(
            &target.context("syouyu.credential.revoke"),
            credential_id,
            idempotency_key,
        )
        .await
        .map_err(map_syouyu_provider_error)?;
    Ok(no_store_response(StatusCode::NO_CONTENT))
}

async fn authorized_syouyu_provider(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: Uuid,
    service_instance_id: Uuid,
    action: &str,
    resource: &str,
) -> Result<AuthorizedSyouyuProvider, ApiError> {
    let authorization = authorize_actor(
        state,
        actor,
        OrganizationId(organization_id),
        action,
        resource,
    )
    .await?;
    if action == "syouyu:CreateCredential" {
        require_durable_credential_issuer(actor)?;
    }
    let instance = syouyu_bucket(state, organization_id, service_instance_id).await?;
    if instance.state != ServiceState::Ready {
        return Err(ApiError::SyouyuBucketNotReady);
    }
    let spec = serde_json::from_value::<SyouyuSpec>(instance.spec.clone())
        .map_err(|_| ApiError::Internal)?;
    validate_syouyu_spec(&spec)?;
    let limits = state
        .store
        .effective_resource_quota(OrganizationId(organization_id))
        .await
        .map_err(ApiError::from_store)?;
    let provider = state
        .syouyu_provider
        .as_ref()
        .cloned()
        .ok_or(ApiError::SyouyuProviderUnavailable)?;
    Ok(AuthorizedSyouyuProvider {
        provider,
        instance,
        spec,
        credential_limits: SyouyuCredentialLimits {
            max_credentials_per_bucket: limits.syouyu.max_credentials_per_bucket,
            max_total_credentials: limits.syouyu.max_total_credentials,
        },
        principal_id: authorization.principal_id,
    })
}

fn syouyu_provider_permissions(
    permissions: &BTreeSet<SyouyuCredentialPermission>,
) -> Result<SyouyuProviderPermissions, ApiError> {
    if permissions.is_empty() {
        return Err(ApiError::BadRequest(
            "permissions must include read, write, or both".into(),
        ));
    }
    Ok(SyouyuProviderPermissions {
        read: permissions.contains(&SyouyuCredentialPermission::Read),
        write: permissions.contains(&SyouyuCredentialPermission::Write),
    })
}

fn syouyu_credential_response(
    service_instance_id: Uuid,
    credential: SyouyuProviderCredential,
) -> Result<SyouyuCredentialResponse, ApiError> {
    let mut permissions = Vec::with_capacity(2);
    if credential.permissions.read {
        permissions.push(SyouyuCredentialPermission::Read);
    }
    if credential.permissions.write {
        permissions.push(SyouyuCredentialPermission::Write);
    }
    if permissions.is_empty() || !matches!(credential.status.as_str(), "active" | "revoked") {
        return Err(ApiError::SyouyuProviderUnavailable);
    }
    Ok(SyouyuCredentialResponse {
        id: credential.id,
        service_instance_id,
        name: credential.name,
        access_key_id: credential.access_key_id,
        permissions,
        status: credential.status,
        created_at: credential.created_at,
        revoked_at: credential.revoked_at,
    })
}

fn required_syouyu_idempotency_key(headers: &HeaderMap) -> Result<Uuid, ApiError> {
    let raw = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::BadRequest("Idempotency-Key must be a canonical UUID".into()))?;
    let key = Uuid::parse_str(raw)
        .map_err(|_| ApiError::BadRequest("Idempotency-Key must be a canonical UUID".into()))?;
    if key.is_nil() || key.to_string() != raw {
        return Err(ApiError::BadRequest(
            "Idempotency-Key must be a canonical UUID".into(),
        ));
    }
    Ok(key)
}

async fn compensate_syouyu_credential(
    target: &AuthorizedSyouyuProvider,
    credential_id: Uuid,
    create_idempotency_key: Uuid,
) {
    if let Err(error) = target
        .provider
        .revoke_credential(
            &target.context("syouyu.credential.revoke"),
            credential_id,
            syouyu_compensation_idempotency_key(create_idempotency_key),
        )
        .await
    {
        tracing::error!(
            error = %error,
            service_instance_id = %target.instance.id.0,
            credential_id = %credential_id,
            "failed to compensate invalid Syouyu credential response"
        );
    }
}

fn syouyu_compensation_idempotency_key(create_idempotency_key: Uuid) -> Uuid {
    let digest = Sha256::digest(
        [
            b"heterocloud-syouyu-create-compensation:".as_slice(),
            create_idempotency_key.as_bytes(),
        ]
        .concat(),
    );
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn validate_syouyu_credential_name(name: &str) -> Result<(), ApiError> {
    if name.trim() != name || name.is_empty() || name.len() > 120 || name.contains('\0') {
        return Err(ApiError::BadRequest(
            "name must contain between 1 and 120 bytes without surrounding whitespace".into(),
        ));
    }
    Ok(())
}

fn valid_syouyu_endpoint(endpoint: &str) -> bool {
    Url::parse(endpoint).is_ok_and(|endpoint| {
        matches!(endpoint.scheme(), "http" | "https")
            && endpoint.has_host()
            && endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
            && matches!(endpoint.path(), "" | "/")
    })
}

fn map_syouyu_provider_error(error: SyouyuProviderError) -> ApiError {
    let mapped = match &error {
        SyouyuProviderError::Rejected(SyouyuProviderRejection::InvalidRequest) => {
            ApiError::BadRequest("The Syouyu request is invalid.".into())
        }
        SyouyuProviderError::Rejected(SyouyuProviderRejection::NotFound) => ApiError::NotFound,
        SyouyuProviderError::Rejected(SyouyuProviderRejection::Conflict) => ApiError::Conflict,
        SyouyuProviderError::Rejected(SyouyuProviderRejection::RateLimited) => {
            ApiError::TooManyRequests
        }
        SyouyuProviderError::Rejected(
            SyouyuProviderRejection::Authentication | SyouyuProviderRejection::Unavailable,
        )
        | SyouyuProviderError::InvalidConfiguration(_)
        | SyouyuProviderError::InvalidContext
        | SyouyuProviderError::InvalidSystemTime
        | SyouyuProviderError::InvalidResponse
        | SyouyuProviderError::Http(_)
        | SyouyuProviderError::Json(_)
        | SyouyuProviderError::Url(_) => ApiError::SyouyuProviderUnavailable,
    };
    if matches!(mapped, ApiError::SyouyuProviderUnavailable) {
        tracing::warn!(error = %error, "Syouyu provider request failed");
    }
    mapped
}

fn no_store_response(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
        .headers_mut()
        .insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    response
}

async fn list_flash_containers(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<FlashContainerList>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:ExecInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = flash_service(&state, organization_id, service_instance_id).await?;
    if instance.state == ServiceState::Deleting {
        return Err(ApiError::ServiceInstanceNotReady);
    }
    let provider = state
        .flash_provider
        .as_ref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    let containers = provider
        .list_containers(flash_provider_context(
            &instance,
            authorization.principal_id,
        ))
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "Flash container discovery failed");
            ApiError::FlashProviderUnavailable
        })?;
    Ok(Json(containers))
}

async fn get_flash_logs(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<crate::flash_provider::FlashLogsQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, ApiError> {
    if query
        .pod
        .as_deref()
        .is_some_and(|pod| !valid_kubernetes_name(pod))
    {
        return Err(ApiError::BadRequest("pod is invalid".into()));
    }
    if query.pod.is_none()
        && (query.previous || query.tail_lines.is_some() || query.since_time.is_some())
    {
        return Err(ApiError::BadRequest("log options require a pod".into()));
    }
    if query
        .tail_lines
        .is_some_and(|lines| !(1..=crate::flash_provider::MAX_LOG_LINES).contains(&lines))
    {
        return Err(ApiError::BadRequest(format!(
            "tail_lines must be between 1 and {}",
            crate::flash_provider::MAX_LOG_LINES,
        )));
    }
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:GetLogs",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = flash_service(&state, organization_id, service_instance_id).await?;
    if instance.state == ServiceState::Deleting {
        return Err(ApiError::ServiceInstanceNotReady);
    }
    let provider = state
        .flash_provider
        .as_ref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    let logs = provider
        .get_logs(
            flash_provider_context(&instance, authorization.principal_id),
            &query,
        )
        .await
        .map_err(flash_logs_provider_error)?;
    Ok(no_store_response(Json(logs)))
}

fn flash_logs_provider_error(error: FlashProviderError) -> ApiError {
    match error {
        // A replica may disappear during a rollout; the provider does not
        // reveal whether a pod with that name belongs to another service.
        FlashProviderError::ProviderStatus(404) => ApiError::NotFound,
        error => {
            tracing::warn!(error = %error, "Flash log retrieval failed");
            ApiError::FlashProviderUnavailable
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FlashExecQuery {
    pod: String,
}

async fn exec_flash_container(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FlashExecQuery>,
    headers: HeaderMap,
    jar: CookieJar,
    upgrade: WebSocketUpgrade,
) -> Result<impl IntoResponse, ApiError> {
    require_same_origin(&state.config, &headers)?;
    if !valid_kubernetes_name(&query.pod) {
        return Err(ApiError::BadRequest("pod is invalid".into()));
    }
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:ExecInstance",
        &flash_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let instance = flash_service(&state, organization_id, service_instance_id).await?;
    if instance.state == ServiceState::Deleting {
        return Err(ApiError::ServiceInstanceNotReady);
    }
    let provider = state
        .flash_provider
        .as_ref()
        .ok_or(ApiError::FlashProviderUnavailable)?;
    let provider_socket = provider
        .connect_exec(
            flash_provider_context(&instance, authorization.principal_id),
            &query.pod,
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "Flash exec connection failed");
            ApiError::FlashProviderUnavailable
        })?;
    Ok(upgrade
        .max_message_size(64 * 1024)
        .on_upgrade(move |browser_socket| bridge_websockets(browser_socket, provider_socket)))
}

fn flash_provider_context(
    instance: &ServiceInstance,
    principal_id: PrincipalId,
) -> FlashProviderContext {
    FlashProviderContext {
        principal_id,
        user_id: None,
        organization_id: instance.organization_id,
        project_id: instance.project_id,
        service_instance_id: instance.id,
        generation: instance.generation,
    }
}

fn valid_kubernetes_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'.')
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRealtimeAccessCredential {
    permissions: BTreeSet<String>,
    expires_in_seconds: Option<u64>,
}

#[derive(Serialize)]
struct FlowAccessHeaders {
    #[serde(rename = "x-flow-principal")]
    principal: String,
    #[serde(rename = "x-flow-timestamp")]
    timestamp: String,
    #[serde(rename = "x-flow-signature")]
    signature: String,
}

#[derive(Serialize)]
struct FlowAccessContextResponse {
    headers: FlowAccessHeaders,
    endpoints: Vec<Url>,
    issued_at: u64,
    expires_at: u64,
    context_id: Uuid,
    organization_id: OrganizationId,
    project_id: ProjectId,
    service_instance_id: ServiceInstanceId,
    principal_id: PrincipalId,
    rate_limit: FlowRateLimit,
}

async fn create_realtime_access_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateRealtimeAccessCredential>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    validate_flow_permissions(&request.permissions)?;
    let expires_in_seconds = validate_flow_access_ttl(request.expires_in_seconds)?;

    let instance = state
        .store
        .service_instance(ServiceInstanceId(service_instance_id))
        .await
        .map_err(ApiError::from_store)?;
    let instance = validate_flow_access_target(
        instance,
        OrganizationId(organization_id),
        ServiceInstanceId(service_instance_id),
    )?;
    let rate_limit = deserialize_stored_flow_spec(instance.spec.clone())?.rate_limit;
    let resource = realtime_service_resource(organization_id, service_instance_id);
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:IssueAccessCredential",
        &resource,
    )
    .await?;
    for permission in &request.permissions {
        let action = flow_permission_iam_action(permission).ok_or(ApiError::Internal)?;
        authorize_actor(
            &state,
            &actor,
            OrganizationId(organization_id),
            action,
            &resource,
        )
        .await?;
    }

    let (issued_at, expires_at, issued_at_time, expires_at_time) =
        flow_access_window(expires_in_seconds)?;
    let context_id = Uuid::now_v7();
    let signed = state
        .config
        .flow_access_signer
        .sign(
            FlowAccessInput {
                organization_id: instance.organization_id,
                project_id: instance.project_id,
                service_instance_id: instance.id,
                principal_id: authorization.principal_id,
                permissions: request.permissions,
            },
            issued_at,
            expires_at,
            context_id,
        )
        .map_err(|_| ApiError::Internal)?;
    let stored_permissions = signed
        .context
        .permissions
        .iter()
        .cloned()
        .collect::<Vec<_>>();
    state
        .store
        .record_flow_access_context(&NewFlowAccessContext {
            context_id,
            organization_id: instance.organization_id,
            project_id: instance.project_id,
            service_instance_id: instance.id,
            credential_id: None,
            principal_id: authorization.principal_id,
            permissions: &stored_permissions,
            issued_at: issued_at_time,
            expires_at: expires_at_time,
        })
        .await
        .map_err(ApiError::from_store)?;
    let response = flow_access_response(signed, &state.config.flow_public_endpoints, rate_limit);
    Ok((
        StatusCode::CREATED,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(response),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRealtimeDeveloperCredential {
    name: String,
    permissions: BTreeSet<String>,
    expires_in_days: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RotateRealtimeDeveloperCredential {}

#[derive(Serialize)]
struct FlowDeveloperCredentialResponse {
    id: Uuid,
    name: String,
    prefix: String,
    permissions: Vec<String>,
    expires_at: DateTime<Utc>,
    last_used_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl From<FlowDeveloperCredentialRecord> for FlowDeveloperCredentialResponse {
    fn from(record: FlowDeveloperCredentialRecord) -> Self {
        Self {
            id: record.id,
            name: record.name,
            prefix: record.prefix,
            permissions: record.permissions,
            expires_at: record.expires_at,
            last_used_at: record.last_used_at,
            revoked_at: record.revoked_at,
            created_at: record.created_at,
        }
    }
}

#[derive(Serialize)]
struct FlowDeveloperCredentialCreationResponse {
    #[serde(flatten)]
    item: FlowDeveloperCredentialResponse,
    credential: String,
    mint_endpoint: Url,
}

#[derive(Serialize)]
struct CollectionResponse<T> {
    items: Vec<T>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FlowCredentialListQuery {
    limit: Option<i64>,
}

async fn list_realtime_developer_credentials(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FlowCredentialListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        None,
    )
    .await?;
    let limit = validate_list_limit(query.limit, MAX_FLOW_DEVELOPER_CREDENTIAL_LIST_SIZE)?;
    let items = state
        .store
        .list_flow_developer_credentials(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            limit,
        )
        .await
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(FlowDeveloperCredentialResponse::from)
        .collect();
    Ok((
        sensitive_response_headers(),
        Json(CollectionResponse { items }),
    ))
}

async fn create_realtime_developer_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<CreateRealtimeDeveloperCredential>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let name = validate_developer_credential_name(&request.name)?;
    validate_flow_permissions(&request.permissions)?;
    validate_developer_credential_expiry(request.expires_in_days)?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        Some(&request.permissions),
    )
    .await?;
    require_durable_credential_issuer(&actor)?;
    let (prefix, credential, credential_hash) = generate_flow_developer_credential()?;
    let permissions = request.permissions.into_iter().collect::<Vec<_>>();
    let created_at = Utc::now();
    let expires_at = created_at + ChronoDuration::days(request.expires_in_days);
    let record = state
        .store
        .create_flow_developer_credential(NewFlowDeveloperCredential {
            organization_id: OrganizationId(organization_id),
            service_instance_id: ServiceInstanceId(service_instance_id),
            created_by: authorization.principal_id,
            name,
            prefix: &prefix,
            secret_hash: &credential_hash,
            permissions: &permissions,
            expires_at,
            created_at,
        })
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::CREATED,
        sensitive_response_headers(),
        Json(FlowDeveloperCredentialCreationResponse {
            item: record.into(),
            credential: credential.expose_secret().to_owned(),
            mint_endpoint: flow_developer_mint_endpoint(&state.config)?,
        }),
    ))
}

async fn revoke_realtime_developer_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, credential_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        None,
    )
    .await?;
    let _revocation = state
        .store
        .revoke_flow_developer_credential(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            credential_id,
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::NO_CONTENT, sensitive_response_headers()))
}

async fn rotate_realtime_developer_credential(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, credential_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(_request): Json<RotateRealtimeDeveloperCredential>,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        None,
    )
    .await?;
    let existing = state
        .store
        .flow_developer_credential(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            credential_id,
        )
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::NotFound)?;
    let permissions = existing
        .permissions
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    authorize_flow_permissions(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        &permissions,
    )
    .await?;
    require_durable_credential_issuer(&actor)?;
    let (prefix, credential, credential_hash) = generate_flow_developer_credential()?;
    let rotation = state
        .store
        .rotate_flow_developer_credential(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            credential_id,
            &prefix,
            &credential_hash,
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::CREATED,
        sensitive_response_headers(),
        Json(FlowDeveloperCredentialCreationResponse {
            item: rotation.credential.into(),
            credential: credential.expose_secret().to_owned(),
            mint_endpoint: flow_developer_mint_endpoint(&state.config)?,
        }),
    ))
}

async fn list_realtime_access_contexts(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<FlowCredentialListQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        None,
    )
    .await?;
    let limit = validate_list_limit(query.limit, MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE)?;
    let items = state
        .store
        .list_flow_access_contexts(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            limit,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        sensitive_response_headers(),
        Json(CollectionResponse { items }),
    ))
}

async fn revoke_realtime_access_context(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id, context_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    realtime_service(&state, organization_id, service_instance_id).await?;
    let authorization = authorize_flow_credential_management(
        &state,
        &actor,
        organization_id,
        service_instance_id,
        None,
    )
    .await?;
    state
        .store
        .revoke_flow_access_context(
            OrganizationId(organization_id),
            ServiceInstanceId(service_instance_id),
            context_id,
            authorization.principal_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((StatusCode::NO_CONTENT, sensitive_response_headers()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDeveloperAccessCredential {
    principal_id: Uuid,
    permissions: BTreeSet<String>,
    expires_in_seconds: u64,
}

async fn create_developer_access_credential(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<CreateDeveloperAccessCredential>,
) -> Result<impl IntoResponse, ApiError> {
    let (prefix, secret_hash) = authenticate_flow_developer_bearer(&headers)?;
    validate_flow_permissions(&request.permissions)?;
    let expires_in_seconds = validate_flow_access_ttl(Some(request.expires_in_seconds))?;
    authorize_flow_developer_credential(&state, prefix, &secret_hash, &request.permissions).await?;
    let (issued_at, expires_at, issued_at_time, expires_at_time) =
        flow_access_window(expires_in_seconds)?;
    let context_id = Uuid::now_v7();
    let permissions = request.permissions.iter().cloned().collect::<Vec<_>>();
    let outcome = state
        .store
        .mint_flow_access_context_with_developer_credential(&DeveloperCredentialMint {
            prefix,
            secret_hash: &secret_hash,
            context_id,
            principal_id: PrincipalId(request.principal_id),
            permissions: &permissions,
            issued_at: issued_at_time,
            expires_at: expires_at_time,
        })
        .await
        .map_err(ApiError::from_store)?;
    let scope = match outcome {
        DeveloperCredentialMintOutcome::Issued(scope) => scope,
        DeveloperCredentialMintOutcome::InvalidCredential => return Err(ApiError::Unauthorized),
        DeveloperCredentialMintOutcome::PermissionDenied => return Err(ApiError::Forbidden),
        DeveloperCredentialMintOutcome::ServiceInstanceNotReady => {
            return Err(ApiError::ServiceInstanceNotReady);
        }
    };
    let rate_limit = deserialize_stored_flow_spec(scope.service_spec)?.rate_limit;
    let signed = state
        .config
        .flow_access_signer
        .sign(
            FlowAccessInput {
                organization_id: scope.organization_id,
                project_id: scope.project_id,
                service_instance_id: scope.service_instance_id,
                principal_id: PrincipalId(request.principal_id),
                permissions: request.permissions,
            },
            issued_at,
            expires_at,
            context_id,
        )
        .map_err(|_| ApiError::Internal)?;
    Ok((
        StatusCode::CREATED,
        sensitive_response_headers(),
        Json(flow_access_response(
            signed,
            &state.config.flow_public_endpoints,
            rate_limit,
        )),
    ))
}

async fn list_developer_access_contexts(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FlowCredentialListQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let (prefix, secret_hash) = authenticate_flow_developer_bearer(&headers)?;
    let limit = validate_list_limit(query.limit, MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE)?;
    authorize_flow_developer_credential(&state, prefix, &secret_hash, &BTreeSet::new()).await?;
    let items = state
        .store
        .list_flow_access_contexts_for_developer_credential(prefix, &secret_hash, limit)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Unauthorized)?;
    Ok((
        sensitive_response_headers(),
        Json(CollectionResponse { items }),
    ))
}

async fn revoke_developer_access_context(
    State(state): State<Arc<AppState>>,
    Path(context_id): Path<Uuid>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let (prefix, secret_hash) = authenticate_flow_developer_bearer(&headers)?;
    authorize_flow_developer_credential(&state, prefix, &secret_hash, &BTreeSet::new()).await?;
    state
        .store
        .revoke_flow_access_context_with_developer_credential(prefix, &secret_hash, context_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Unauthorized)?;
    Ok((StatusCode::NO_CONTENT, sensitive_response_headers()))
}

// Developer credentials are independent application credentials, but their
// issuer's present account, IAM policies, boundaries, and SCPs still apply.
// Re-evaluate at each use; the resulting Flow access context lasts at most
// five minutes and has its own revocation mechanism.
async fn authorize_flow_developer_credential(
    state: &AppState,
    prefix: &str,
    secret_hash: &[u8; 32],
    permissions: &BTreeSet<String>,
) -> Result<(), ApiError> {
    let issuer = state
        .store
        .flow_developer_credential_issuer(prefix, secret_hash)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Unauthorized)?;
    // Historical role-issued secrets have no recoverable session policy or
    // session lifetime, so they cannot be authorized safely.
    if issuer.is_iam_role {
        return Err(ApiError::Forbidden);
    }
    let organization_id = OrganizationId(issuer.organization_id);
    let principal_id = PrincipalId(issuer.principal_id);
    let context = if let Some(user_id) = issuer.user_id {
        state
            .store
            .authorization_context(UserId(user_id), organization_id)
            .await
    } else {
        state
            .store
            .authorization_context_for_principal(principal_id, organization_id)
            .await
    }
    .map_err(ApiError::from_store)?
    .filter(|context| context.principal_id == principal_id)
    .ok_or(ApiError::Forbidden)?;
    let resource = realtime_service_resource(issuer.organization_id, issuer.service_instance_id);
    let mut actions = vec!["realtime:IssueAccessCredential"];
    for permission in permissions {
        actions.push(flow_permission_iam_action(permission).ok_or(ApiError::Internal)?);
    }
    let evaluated_at = Utc::now();
    for action in actions {
        let evaluation = evaluate_account_permissions(
            state,
            &context,
            organization_id,
            action,
            &resource,
            false,
            evaluated_at,
        )
        .await?;
        if evaluation.decision == Decision::Deny {
            state
                .store
                .append_audit(&AuditEvent {
                    organization_id: Some(organization_id),
                    principal_id: Some(principal_id),
                    user_id: issuer.user_id.map(UserId),
                    request_id: &Uuid::now_v7().to_string(),
                    source_ip: None,
                    action,
                    resource: &resource,
                    decision: "deny",
                    reason: evaluation.reason,
                    metadata: json!({"semantics_digest":semantics_digest(),
                        "authentication":{"actor":"flow_developer_credential", "credential_id":issuer.credential_id}}),
                })
                .await
                .map_err(ApiError::from_store)?;
            return Err(ApiError::Forbidden);
        }
    }
    Ok(())
}

async fn get_realtime_service_metrics(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_instance_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let instance = validate_flow_access_target(
        state
            .store
            .service_instance(ServiceInstanceId(service_instance_id))
            .await
            .map_err(ApiError::from_store)?,
        OrganizationId(organization_id),
        ServiceInstanceId(service_instance_id),
    )?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:GetMetrics",
        &realtime_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let target = RealtimeMetricCollectionTarget {
        service_instance_id: instance.id,
        organization_id: instance.organization_id,
        project_id: instance.project_id,
    };
    let metrics =
        fetch_and_record_realtime_metrics(&state, &target, authorization.principal_id).await?;
    Ok(Json(metrics))
}

#[derive(Deserialize)]
struct RealtimeMetricHistoryQuery {
    range: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RealtimeMetricHistoryRange {
    OneHour,
    SixHours,
    OneDay,
    SevenDays,
    ThirtyDays,
}

impl RealtimeMetricHistoryRange {
    fn parse(value: &str) -> Result<Self, ApiError> {
        match value {
            "1h" => Ok(Self::OneHour),
            "6h" => Ok(Self::SixHours),
            "24h" => Ok(Self::OneDay),
            "7d" => Ok(Self::SevenDays),
            "30d" => Ok(Self::ThirtyDays),
            _ => Err(ApiError::BadRequest(
                "range must be one of 1h, 6h, 24h, 7d, or 30d".into(),
            )),
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::OneHour => "1h",
            Self::SixHours => "6h",
            Self::OneDay => "24h",
            Self::SevenDays => "7d",
            Self::ThirtyDays => "30d",
        }
    }

    const fn duration(self) -> ChronoDuration {
        match self {
            Self::OneHour => ChronoDuration::hours(1),
            Self::SixHours => ChronoDuration::hours(6),
            Self::OneDay => ChronoDuration::hours(24),
            Self::SevenDays => ChronoDuration::days(7),
            Self::ThirtyDays => ChronoDuration::days(30),
        }
    }

    const fn step_seconds(self) -> i64 {
        match self {
            Self::OneHour => 15,
            Self::SixHours => 90,
            Self::OneDay => 360,
            Self::SevenDays => 2_520,
            Self::ThirtyDays => 10_800,
        }
    }
}

#[derive(Serialize)]
struct RealtimeMetricHistoryResponse {
    service_instance_id: ServiceInstanceId,
    range: &'static str,
    step_seconds: i64,
    max_samples: i64,
    samples: Vec<heterocloud_store::RealtimeMetricHistorySample>,
}

async fn get_realtime_service_metrics_history(
    State(state): State<Arc<AppState>>,
    Path((organization_id, project_id, service_instance_id)): Path<(Uuid, Uuid, Uuid)>,
    Query(query): Query<RealtimeMetricHistoryQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<RealtimeMetricHistoryResponse>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let instance = validate_flow_access_target(
        state
            .store
            .service_instance(ServiceInstanceId(service_instance_id))
            .await
            .map_err(ApiError::from_store)?,
        OrganizationId(organization_id),
        ServiceInstanceId(service_instance_id),
    )?;
    if instance.project_id != ProjectId(project_id) {
        return Err(ApiError::NotFound);
    }
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "realtime:GetMetrics",
        &realtime_service_resource(organization_id, service_instance_id),
    )
    .await?;
    let range = RealtimeMetricHistoryRange::parse(&query.range)?;
    let samples = state
        .store
        .realtime_metric_history(
            instance.id,
            Utc::now() - range.duration(),
            range.step_seconds(),
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(RealtimeMetricHistoryResponse {
        service_instance_id: instance.id,
        range: range.label(),
        step_seconds: range.step_seconds(),
        max_samples: MAX_REALTIME_METRIC_HISTORY_SAMPLES,
        samples,
    }))
}

async fn authorize_flow_credential_management(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: Uuid,
    service_instance_id: Uuid,
    permissions: Option<&BTreeSet<String>>,
) -> Result<AuthorizationContext, ApiError> {
    let resource = realtime_service_resource(organization_id, service_instance_id);
    let authorization = authorize_actor(
        state,
        actor,
        OrganizationId(organization_id),
        "realtime:IssueAccessCredential",
        &resource,
    )
    .await?;
    if let Some(permissions) = permissions {
        authorize_flow_permissions(
            state,
            actor,
            organization_id,
            service_instance_id,
            permissions,
        )
        .await?;
    }
    Ok(authorization)
}

async fn authorize_flow_permissions(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: Uuid,
    service_instance_id: Uuid,
    permissions: &BTreeSet<String>,
) -> Result<(), ApiError> {
    let resource = realtime_service_resource(organization_id, service_instance_id);
    for permission in permissions {
        let action = flow_permission_iam_action(permission).ok_or(ApiError::Internal)?;
        authorize_actor(
            state,
            actor,
            OrganizationId(organization_id),
            action,
            &resource,
        )
        .await?;
    }
    Ok(())
}

fn generate_flow_developer_credential() -> Result<(String, SecretString, [u8; 32]), ApiError> {
    let fragment = Uuid::now_v7().simple().to_string()[..16].to_owned();
    let prefix = format!("hcf_{fragment}");
    let secret = generate_token().map_err(|_| ApiError::Internal)?;
    let credential = SecretString::from(format!("{prefix}_{}", secret.expose_secret()));
    let digest = token_hash(credential.expose_secret());
    Ok((prefix, credential, digest))
}

fn authenticate_flow_developer_bearer(headers: &HeaderMap) -> Result<(&str, [u8; 32]), ApiError> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Unauthorized)?;
    let token = authorization
        .strip_prefix("Bearer ")
        .ok_or(ApiError::Unauthorized)?;
    let prefix = parse_flow_developer_credential_prefix(token)?;
    Ok((prefix, token_hash(token)))
}

fn parse_flow_developer_credential_prefix(token: &str) -> Result<&str, ApiError> {
    let rest = token.strip_prefix("hcf_").ok_or(ApiError::Unauthorized)?;
    let (fragment, secret) = rest.split_once('_').ok_or(ApiError::Unauthorized)?;
    if fragment.len() != FLOW_DEVELOPER_CREDENTIAL_FRAGMENT_LENGTH
        || !fragment
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || secret.len() != FLOW_DEVELOPER_CREDENTIAL_SECRET_LENGTH
        || !secret
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(ApiError::Unauthorized);
    }
    let prefix_length = "hcf_".len() + FLOW_DEVELOPER_CREDENTIAL_FRAGMENT_LENGTH;
    token.get(..prefix_length).ok_or(ApiError::Unauthorized)
}

fn flow_access_window(
    expires_in_seconds: u64,
) -> Result<(u64, u64, DateTime<Utc>, DateTime<Utc>), ApiError> {
    let issued_at_seconds = Utc::now().timestamp();
    let expires_in_seconds = i64::try_from(expires_in_seconds).map_err(|_| ApiError::Internal)?;
    let expires_at_seconds = issued_at_seconds
        .checked_add(expires_in_seconds)
        .ok_or(ApiError::Internal)?;
    let issued_at = u64::try_from(issued_at_seconds).map_err(|_| ApiError::Internal)?;
    let expires_at = u64::try_from(expires_at_seconds).map_err(|_| ApiError::Internal)?;
    let issued_at_time =
        DateTime::from_timestamp(issued_at_seconds, 0).ok_or(ApiError::Internal)?;
    let expires_at_time =
        DateTime::from_timestamp(expires_at_seconds, 0).ok_or(ApiError::Internal)?;
    Ok((issued_at, expires_at, issued_at_time, expires_at_time))
}

fn flow_developer_mint_endpoint(config: &RuntimeConfig) -> Result<Url, ApiError> {
    let origin = config.public_origin.origin().ascii_serialization();
    Url::parse(&format!("{origin}/api/v1/flow/v1/access-credentials"))
        .map_err(|_| ApiError::Internal)
}

fn sensitive_response_headers() -> [(header::HeaderName, &'static str); 2] {
    [
        (header::CACHE_CONTROL, "no-store"),
        (header::PRAGMA, "no-cache"),
    ]
}

fn validate_developer_credential_name(name: &str) -> Result<&str, ApiError> {
    if name.trim() != name || name.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(
            "name must not contain surrounding whitespace or control characters".into(),
        ));
    }
    validate_name(name)?;
    Ok(name)
}

fn validate_developer_credential_expiry(expires_in_days: i64) -> Result<(), ApiError> {
    if !(FLOW_DEVELOPER_CREDENTIAL_MIN_TTL_DAYS..=FLOW_DEVELOPER_CREDENTIAL_MAX_TTL_DAYS)
        .contains(&expires_in_days)
    {
        return Err(ApiError::BadRequest(format!(
            "expires_in_days must be {FLOW_DEVELOPER_CREDENTIAL_MIN_TTL_DAYS}..{FLOW_DEVELOPER_CREDENTIAL_MAX_TTL_DAYS}"
        )));
    }
    Ok(())
}

fn validate_list_limit(limit: Option<i64>, maximum: i64) -> Result<i64, ApiError> {
    let limit = limit.unwrap_or(maximum);
    if !(1..=maximum).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "limit must be between 1 and {maximum}"
        )));
    }
    Ok(limit)
}

fn flow_access_response(
    signed: SignedFlowAccessContext,
    flow_public_endpoints: &[Url],
    rate_limit: FlowRateLimit,
) -> FlowAccessContextResponse {
    FlowAccessContextResponse {
        endpoints: flow_public_endpoints.to_vec(),
        issued_at: signed.context.issued_at,
        expires_at: signed.context.expires_at,
        context_id: signed.context.context_id,
        organization_id: signed.context.organization_id,
        project_id: signed.context.project_id,
        service_instance_id: signed.context.service_instance_id,
        principal_id: signed.context.principal_id,
        rate_limit,
        headers: FlowAccessHeaders {
            principal: signed.encoded,
            timestamp: signed.timestamp,
            signature: signed.signature,
        },
    }
}

fn validate_flow_permissions(permissions: &BTreeSet<String>) -> Result<(), ApiError> {
    if permissions.is_empty() {
        return Err(ApiError::BadRequest(
            "permissions must contain at least one permission".into(),
        ));
    }
    if permissions
        .iter()
        .any(|permission| permission.contains('*'))
    {
        return Err(ApiError::BadRequest(
            "wildcard Flow permissions are not allowed".into(),
        ));
    }
    if permissions
        .iter()
        .any(|permission| flow_permission_iam_action(permission).is_none())
    {
        return Err(ApiError::BadRequest(
            "permissions contains an unsupported Flow permission".into(),
        ));
    }
    Ok(())
}

fn flow_permission_iam_action(permission: &str) -> Option<&'static str> {
    match permission {
        "flow.queue.read" => Some("flow:QueueRead"),
        "flow.queue.write" => Some("flow:QueueWrite"),
        "flow.room.create" => Some("flow:RoomCreate"),
        "flow.room.read" => Some("flow:RoomRead"),
        "flow.room.join" => Some("flow:RoomJoin"),
        "flow.turn.issue" => Some("flow:TurnIssue"),
        "flow.signal.connect" => Some("flow:SignalConnect"),
        "flow.metrics.read" => Some("realtime:GetMetrics"),
        _ => None,
    }
}

fn validate_flow_access_ttl(expires_in_seconds: Option<u64>) -> Result<u64, ApiError> {
    let expires_in_seconds = expires_in_seconds.unwrap_or(FLOW_ACCESS_DEFAULT_TTL_SECONDS);
    if !(FLOW_ACCESS_MIN_TTL_SECONDS..=FLOW_ACCESS_MAX_TTL_SECONDS).contains(&expires_in_seconds) {
        return Err(ApiError::BadRequest(format!(
            "expires_in_seconds must be {FLOW_ACCESS_MIN_TTL_SECONDS}..{FLOW_ACCESS_MAX_TTL_SECONDS}"
        )));
    }
    Ok(expires_in_seconds)
}

fn validate_flow_access_target(
    instance: Option<ServiceInstance>,
    organization_id: OrganizationId,
    service_instance_id: ServiceInstanceId,
) -> Result<ServiceInstance, ApiError> {
    let instance = instance
        .filter(|instance| {
            instance.id == service_instance_id
                && instance.organization_id == organization_id
                && instance.provider == "flow"
        })
        .ok_or(ApiError::NotFound)?;
    if instance.state != ServiceState::Ready {
        return Err(ApiError::ServiceInstanceNotReady);
    }
    Ok(instance)
}

async fn realtime_service(
    state: &AppState,
    organization_id: Uuid,
    service_instance_id: Uuid,
) -> Result<ServiceInstance, ApiError> {
    state
        .store
        .service_instance(ServiceInstanceId(service_instance_id))
        .await
        .map_err(ApiError::from_store)?
        .filter(|service| {
            service.organization_id == OrganizationId(organization_id) && service.provider == "flow"
        })
        .ok_or(ApiError::NotFound)
}

async fn flash_service(
    state: &AppState,
    organization_id: Uuid,
    service_instance_id: Uuid,
) -> Result<ServiceInstance, ApiError> {
    state
        .store
        .service_instance(ServiceInstanceId(service_instance_id))
        .await
        .map_err(ApiError::from_store)?
        .filter(|service| {
            service.organization_id == OrganizationId(organization_id)
                && service.provider == "flash"
        })
        .ok_or(ApiError::NotFound)
}

async fn syouyu_bucket(
    state: &AppState,
    organization_id: Uuid,
    service_instance_id: Uuid,
) -> Result<ServiceInstance, ApiError> {
    state
        .store
        .service_instance(ServiceInstanceId(service_instance_id))
        .await
        .map_err(ApiError::from_store)?
        .filter(|service| {
            service.organization_id == OrganizationId(organization_id)
                && service.provider == "syouyu"
        })
        .ok_or(ApiError::NotFound)
}

#[derive(Default, Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
    action: Option<String>,
    decision: Option<String>,
    principal_id: Option<Uuid>,
    resource: Option<String>,
    cursor: Option<String>,
}

impl AuditQuery {
    fn into_filter(self) -> Result<heterocloud_store::AuditEventFilter, ApiError> {
        if let (Some(start), Some(end)) = (self.start_time, self.end_time)
            && start >= end
        {
            return Err(ApiError::BadRequest(
                "start_time must be earlier than end_time".into(),
            ));
        }
        if let Some(decision) = self.decision.as_deref()
            && !matches!(decision, "allow" | "deny" | "error")
        {
            return Err(ApiError::BadRequest(
                "decision must be allow, deny, or error".into(),
            ));
        }
        let before = self
            .cursor
            .as_deref()
            .map(|cursor| {
                parse_audit_cursor(cursor)
                    .ok_or_else(|| ApiError::BadRequest("Invalid audit cursor".into()))
            })
            .transpose()?;
        Ok(heterocloud_store::AuditEventFilter {
            start_time: self.start_time,
            end_time: self.end_time,
            action: self.action.filter(|action| !action.is_empty()),
            decision: self.decision,
            principal_id: self.principal_id,
            resource: self.resource.filter(|resource| !resource.is_empty()),
            before,
        })
    }
}

fn parse_audit_cursor(cursor: &str) -> Option<(DateTime<Utc>, i64)> {
    let (timestamp, id) = cursor.split_once(',')?;
    let timestamp = timestamp.parse().ok()?;
    let id = id.parse().ok()?;
    (id > 0).then_some((timestamp, id))
}

async fn list_audit_events(
    State(state): State<Arc<AppState>>,
    Path(organization_id): Path<Uuid>,
    Query(query): Query<AuditQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "audit:ListEvents",
        &organization_resource(organization_id, "audit/*"),
    )
    .await?;
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let filter = query.into_filter()?;
    let mut items = state
        .store
        .list_audit_events(OrganizationId(organization_id), &filter, limit + 1)
        .await
        .map_err(ApiError::from_store)?;
    let next_cursor = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items
            .last()
            .map(|event| format!("{},{}", event.occurred_at.to_rfc3339(), event.id))
    } else {
        None
    };
    Ok(Json(json!({ "items": items, "next_cursor": next_cursor })))
}

struct AuthenticatedSession {
    user: SessionUser,
    csrf: SecretString,
    token_hash: [u8; 32],
}

enum AuthenticatedActor {
    User(AuthenticatedSession),
    Workload(heterocloud_store::WorkloadTokenPrincipal),
    CliToken(CliAccessTokenPrincipal),
    RoleSession {
        session: Box<heterocloud_store::IamRoleSession>,
        browser: Option<AuthenticatedSession>,
    },
    ApiKey {
        organization_id: OrganizationId,
        principal_id: PrincipalId,
        api_key_id: Uuid,
    },
}

// These provider credentials are independent of the issuing session and can
// otherwise remain usable after a role is revoked or a workload is stopped.
fn require_durable_credential_issuer(actor: &AuthenticatedActor) -> Result<(), ApiError> {
    match actor {
        AuthenticatedActor::RoleSession { .. } | AuthenticatedActor::Workload(_) => {
            Err(ApiError::TemporaryCredentialCannotIssueDurable)
        }
        _ => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkloadExchange {
    grant_type: String,
    subject_token_type: String,
    subject_token: String,
}

async fn exchange_workload_identity(
    State(state): State<Arc<AppState>>,
    axum::Form(request): axum::Form<WorkloadExchange>,
) -> Result<impl IntoResponse, ApiError> {
    if request.grant_type != "urn:ietf:params:oauth:grant-type:token-exchange"
        || request.subject_token_type != "urn:ietf:params:oauth:token-type:jwt"
    {
        return Err(ApiError::BadRequest(
            "Use a workload JWT with the token-exchange grant".into(),
        ));
    }
    let verifier = state
        .workload_identity
        .as_ref()
        .ok_or(ApiError::Unauthorized)?;
    let workload = verifier
        .verify(&request.subject_token)
        .await
        .map_err(|_| ApiError::Unauthorized)?;
    let secret = generate_token().map_err(|_| ApiError::Internal)?;
    let access_token = format!("hcw_{}", secret.expose_secret());
    let expires_at = Utc::now() + ChronoDuration::minutes(15);
    let identity = state
        .store
        .mint_workload_token(
            workload.service_id,
            workload.task_role,
            workload.pod_uid,
            &token_hash(&access_token),
            expires_at,
        )
        .await
        .map_err(ApiError::from_store)?;
    state
        .store
        .append_audit(&AuditEvent {
            organization_id: Some(OrganizationId(identity.organization_id)),
            principal_id: Some(PrincipalId(identity.principal_id)),
            user_id: None,
            request_id: &Uuid::now_v7().to_string(),
            source_ip: None,
            action: "iam:AssumeTaskRole",
            resource: &flash_service_resource(
                identity.organization_id,
                identity.service_instance_id,
            ),
            decision: "allow",
            reason: "verified_pod_bound_identity",
            metadata: json!({"pod_uid":identity.pod_uid,"token_id":identity.token_id}),
        })
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(json!({
            "access_token":access_token,"token_type":"Bearer","expires_in":900,
            "issued_token_type":"urn:ietf:params:oauth:token-type:access_token",
            "organization_id":identity.organization_id,"principal_id":identity.principal_id,
            "service_instance_id":identity.service_instance_id,"expires_at":expires_at,
        })),
    ))
}

async fn identity_context(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let context = match actor {
        AuthenticatedActor::Workload(identity) => {
            json!({"type":"workload","principal_id":identity.principal_id,"organization_id":identity.organization_id,"service_instance_id":identity.service_instance_id,"pod_uid":identity.pod_uid})
        }
        AuthenticatedActor::ApiKey {
            organization_id,
            principal_id,
            ..
        } => {
            json!({"type":"service_account","organization_id":organization_id,"principal_id":principal_id})
        }
        AuthenticatedActor::CliToken(token) => {
            json!({"type":"cli_oauth","organization_id":token.organization_id,"user_id":token.user.user.id})
        }
        AuthenticatedActor::RoleSession { session, .. } => {
            json!({"type":"role_session","organization_id":session.organization_id,"principal_id":session.principal_id,"session_id":session.id,"source_arn":session.source_arn,"expires_at":session.expires_at})
        }
        AuthenticatedActor::User(session) => json!({"type":"user","user_id":session.user.user.id}),
    };
    Ok(Json(context))
}

async fn authorize_task_role(
    state: &AppState,
    actor: &AuthenticatedActor,
    org: Uuid,
    role: Option<Uuid>,
) -> Result<(), ApiError> {
    if let Some(role) = role {
        authorize_actor(
            state,
            actor,
            OrganizationId(org),
            "iam:PassRole",
            &organization_resource(org, &format!("iam/principal/{role}")),
        )
        .await?;
        if !state
            .store
            .enabled_task_role(OrganizationId(org), PrincipalId(role))
            .await
            .map_err(ApiError::from_store)?
        {
            return Err(ApiError::BadRequest(
                "task_role must be an enabled service account in this organization".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetPrincipalEnabled {
    enabled: bool,
}
async fn list_iam_bindings(
    State(state): State<Arc<AppState>>,
    Path(org): Path<Uuid>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "iam:ListBindings",
        &organization_resource(org, "iam/binding/*"),
    )
    .await?;
    Ok(Json(
        json!({"items":state.store.list_iam_bindings(OrganizationId(org)).await.map_err(ApiError::from_store)?}),
    ))
}
async fn revoke_iam_api_key(
    State(state): State<Arc<AppState>>,
    Path((org, principal, id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "iam:RevokeApiKey",
        &organization_resource(org, &format!("iam/api-key/{id}")),
    )
    .await?;
    state
        .store
        .revoke_iam_api_key(OrganizationId(org), PrincipalId(principal), id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn set_service_account_enabled(
    State(state): State<Arc<AppState>>,
    Path((org, principal)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<SetPrincipalEnabled>,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "iam:UpdatePrincipal",
        &organization_resource(org, &format!("iam/principal/{principal}")),
    )
    .await?;
    state
        .store
        .set_service_account_enabled(OrganizationId(org), PrincipalId(principal), request.enabled)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn delete_iam_binding(
    State(state): State<Arc<AppState>>,
    Path((org, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<StatusCode, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "iam:DeleteBinding",
        &organization_resource(org, &format!("iam/binding/{id}")),
    )
    .await?;
    state
        .store
        .delete_binding(OrganizationId(org), id)
        .await
        .map_err(ApiError::from_store)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn issue_session(
    state: &AppState,
    jar: CookieJar,
    session_user: SessionUser,
    source_ip: Option<&str>,
    authentication_method: &str,
) -> Result<(CookieJar, Json<SessionResponse>), ApiError> {
    let (cookie, csrf) = create_session_cookie(
        state,
        session_user.user.id,
        source_ip,
        authentication_method,
    )
    .await?;
    Ok((
        jar.add(cookie),
        Json(SessionResponse::new(session_user, csrf, false)),
    ))
}

async fn create_session_cookie(
    state: &AppState,
    user_id: heterocloud_domain::UserId,
    source_ip: Option<&str>,
    authentication_method: &str,
) -> Result<(Cookie<'static>, SecretString), ApiError> {
    let token = generate_token().map_err(|_| ApiError::Internal)?;
    let digest = token_hash(token.expose_secret());
    let expires_at = Utc::now()
        + ChronoDuration::from_std(state.config.session_ttl).map_err(|_| ApiError::Internal)?;
    state
        .store
        .create_session(
            user_id,
            &digest,
            expires_at,
            source_ip,
            authentication_method,
        )
        .await
        .map_err(ApiError::from_store)?;
    let csrf = csrf_token(token.expose_secret(), &state.config.csrf_key)
        .map_err(|_| ApiError::Internal)?;
    let cookie = session_cookie(
        token.expose_secret().to_owned(),
        state.config.secure_cookie,
        state.config.session_ttl.as_secs(),
    );
    Ok((cookie, csrf))
}

fn oidc_api_error(error: OidcError) -> ApiError {
    match error {
        OidcError::InvalidRequest => {
            ApiError::BadRequest("Invalid or expired OIDC login transaction.".into())
        }
        OidcError::AuthorizationRejected | OidcError::InvalidToken => ApiError::Unauthorized,
        OidcError::ProviderUnavailable => ApiError::IdentityProviderUnavailable,
        OidcError::Internal => ApiError::Internal,
    }
}

async fn authenticated_session(
    state: &AppState,
    jar: &CookieJar,
) -> Result<AuthenticatedSession, ApiError> {
    let raw_token = jar
        .get(SESSION_COOKIE)
        .map(Cookie::value)
        .ok_or(ApiError::Unauthorized)?;
    let digest = token_hash(raw_token);
    let user = state
        .store
        .session_user_by_token_hash(&digest)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Unauthorized)?;
    let csrf = csrf_token(raw_token, &state.config.csrf_key).map_err(|_| ApiError::Internal)?;
    Ok(AuthenticatedSession {
        user,
        csrf,
        token_hash: digest,
    })
}

async fn authenticated_mutation(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<AuthenticatedSession, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(ApiError::Forbidden);
    }
    require_same_origin(&state.config, headers)?;
    let authenticated = authenticated_session(state, jar).await?;
    require_csrf(headers, &authenticated.csrf)?;
    if state
        .store
        .browser_active_role(&authenticated.token_hash)
        .await
        .map_err(ApiError::from_store)?
        .is_some()
    {
        return Err(ApiError::Forbidden);
    }
    Ok(authenticated)
}

async fn require_owner(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
    peer: Option<SocketAddr>,
    mutation: bool,
) -> Result<AuthenticatedSession, ApiError> {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(ApiError::Forbidden);
    }
    let authenticated = if mutation {
        authenticated_mutation(state, headers, jar).await?
    } else {
        authenticated_session(state, jar).await?
    };
    if state
        .store
        .browser_active_role(&authenticated.token_hash)
        .await
        .map_err(ApiError::from_store)?
        .is_some()
    {
        return Err(ApiError::Forbidden);
    }
    if !owner_request_allowed(&state.config, headers, peer, &authenticated.user.user.email) {
        return Err(ApiError::Forbidden);
    }
    Ok(authenticated)
}

fn owner_request_allowed(
    config: &RuntimeConfig,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    email: &str,
) -> bool {
    let (Some(origin), Some(owner_email)) =
        (config.owner_origin.as_ref(), config.owner_email.as_deref())
    else {
        return false;
    };
    if !email.eq_ignore_ascii_case(owner_email)
        || !owner_network_boundary_allows(
            config.owner_console_mode,
            &config.owner_allowed_networks,
            peer,
        )
    {
        return false;
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let Some(expected_host) = origin.host_str() else {
        return false;
    };
    let expected_authority = match origin.port() {
        Some(port) => format!("{expected_host}:{port}"),
        None => expected_host.to_owned(),
    };
    host.eq_ignore_ascii_case(&expected_authority)
}

fn owner_network_boundary_allows(
    owner_console_mode: bool,
    allowed_networks: &[ipnet::IpNet],
    peer: Option<SocketAddr>,
) -> bool {
    // The owner-only Kubernetes deployment is already restricted by a
    // NetworkPolicy. Its ClusterIP Service may SNAT the TCP peer before Axum
    // sees it, so the application cannot repeat that CIDR check reliably.
    owner_console_mode
        || peer.is_some_and(|peer| {
            allowed_networks
                .iter()
                .any(|network| network.contains(&peer.ip()))
        })
}

fn request_source_ip(
    owner_console_mode: bool,
    trusted_proxy_networks: &[ipnet::IpNet],
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Option<IpAddr> {
    let peer_ip = peer?.ip();
    let peer_is_trusted_proxy = !owner_console_mode
        && trusted_proxy_networks
            .iter()
            .any(|network| network.contains(&peer_ip));
    if !peer_is_trusted_proxy {
        return Some(peer_ip);
    }
    headers
        .get("x-envoy-external-address")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<IpAddr>().ok())
        .or(Some(peer_ip))
}

async fn authenticated_actor(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<AuthenticatedActor, ApiError> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let authorization = value.to_str().map_err(|_| ApiError::Unauthorized)?;
        let token = authorization
            .strip_prefix("Bearer ")
            .ok_or(ApiError::Unauthorized)?;
        if token.starts_with("hcw_") {
            if token.len() > 256 || token.chars().any(char::is_whitespace) {
                return Err(ApiError::Unauthorized);
            }
            let identity = state
                .store
                .authenticate_workload_token(&token_hash(token))
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Unauthorized)?;
            return Ok(AuthenticatedActor::Workload(identity));
        }
        if token.starts_with("hcr_") {
            if token.len() > 256 || token.chars().any(char::is_whitespace) {
                return Err(ApiError::Unauthorized);
            }
            let session = state
                .store
                .authenticate_iam_role_session(&token_hash(token))
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Unauthorized)?;
            return Ok(AuthenticatedActor::RoleSession {
                session: Box::new(session),
                browser: None,
            });
        }
        if token.starts_with("hcu_") {
            return authenticated_cli_access_token_value(state, token)
                .await
                .map(AuthenticatedActor::CliToken);
        }
        let prefix = parse_api_key_prefix(token)?;
        let digest = token_hash(token);
        let principal = state
            .store
            .authenticate_api_key(prefix, &digest)
            .await
            .map_err(ApiError::from_store)?
            .ok_or(ApiError::Unauthorized)?;
        return Ok(AuthenticatedActor::ApiKey {
            organization_id: OrganizationId(principal.organization_id),
            principal_id: PrincipalId(principal.principal_id),
            api_key_id: principal.api_key_id,
        });
    }
    let browser = authenticated_session(state, jar).await?;
    if let Some(active) = state
        .store
        .browser_active_role(&browser.token_hash)
        .await
        .map_err(ApiError::from_store)?
    {
        if !active.active {
            return Err(ApiError::BrowserRoleSessionExpired);
        }
        let session = state
            .store
            .authenticate_browser_role_session(active.session_id)
            .await
            .map_err(ApiError::from_store)?
            .ok_or(ApiError::BrowserRoleSessionExpired)?;
        return Ok(AuthenticatedActor::RoleSession {
            session: Box::new(session),
            browser: Some(browser),
        });
    }
    Ok(AuthenticatedActor::User(browser))
}

async fn authenticated_actor_mutation(
    state: &AppState,
    headers: &HeaderMap,
    jar: &CookieJar,
) -> Result<AuthenticatedActor, ApiError> {
    let actor = authenticated_actor(state, headers, jar).await?;
    let browser_session = match &actor {
        AuthenticatedActor::User(session) => Some(session),
        AuthenticatedActor::RoleSession {
            browser: Some(session),
            ..
        } => Some(session),
        _ => None,
    };
    if let Some(session) = browser_session {
        require_same_origin(&state.config, headers)?;
        require_csrf(headers, &session.csrf)?;
    }
    Ok(actor)
}

pub(crate) async fn evaluate_account_permissions(
    state: &AppState,
    context: &AuthorizationContext,
    organization_id: OrganizationId,
    action: &str,
    resource: &str,
    implicit_allow: bool,
    evaluated_at: DateTime<Utc>,
) -> Result<heterocloud_iam::Evaluation, ApiError> {
    let request = AuthorizationRequest {
        principal_organization_id: organization_id,
        resource_organization_id: organization_id,
        action,
        resource,
        evaluated_at,
    };
    let mut identity = authorize_with_administrator(
        &request,
        &context.policies,
        implicit_allow || matches!(context.role.as_str(), "owner" | "admin"),
    )
    .map_err(|_| ApiError::Internal)?;
    if implicit_allow
        && !matches!(context.role.as_str(), "owner" | "admin")
        && identity.reason == "administrator_allow"
    {
        identity.reason = "self_service_allow";
    }
    let identity =
        enforce_permissions_boundary(&request, identity, context.permissions_boundary.as_ref())
            .map_err(|_| ApiError::Internal)?;
    let levels = state
        .store
        .service_control_levels(organization_id)
        .await
        .map_err(ApiError::from_store)?;
    enforce_service_control_policies(&request, identity, &levels).map_err(|_| ApiError::Internal)
}

async fn authorize_organization(
    state: &AppState,
    session: &SessionUser,
    organization_id: OrganizationId,
    action: &str,
    resource: &str,
) -> Result<AuthorizationContext, ApiError> {
    let context = state
        .store
        .authorization_context(session.user.id, organization_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Forbidden)?;
    let evaluation = evaluate_account_permissions(
        state,
        &context,
        organization_id,
        action,
        resource,
        false,
        Utc::now(),
    )
    .await?;
    let (decision, reason) = (evaluation.decision, evaluation.reason);
    let request_id = Uuid::now_v7().to_string();
    state
        .store
        .append_audit(&AuditEvent {
            organization_id: Some(organization_id),
            principal_id: Some(context.principal_id),
            user_id: Some(session.user.id),
            request_id: &request_id,
            source_ip: None,
            action,
            resource,
            decision: match decision {
                Decision::Allow => "allow",
                Decision::Deny => "deny",
            },
            reason,
            metadata: json!({ "semantics_digest": semantics_digest() }),
        })
        .await
        .map_err(ApiError::from_store)?;
    if decision == Decision::Deny {
        return Err(ApiError::Forbidden);
    }
    Ok(context)
}

async fn authorize_actor(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: OrganizationId,
    action: &str,
    resource: &str,
) -> Result<AuthorizationContext, ApiError> {
    authorize_actor_with_implicit_allow(state, actor, organization_id, action, resource, false)
        .await
}

async fn authorize_actor_with_implicit_allow(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: OrganizationId,
    action: &str,
    resource: &str,
    implicit_allow: bool,
) -> Result<AuthorizationContext, ApiError> {
    authorize_actor_impl(
        state,
        actor,
        organization_id,
        action,
        resource,
        implicit_allow,
        true,
    )
    .await
}

async fn authorize_actor_impl(
    state: &AppState,
    actor: &AuthenticatedActor,
    organization_id: OrganizationId,
    action: &str,
    resource: &str,
    implicit_allow: bool,
    audit: bool,
) -> Result<AuthorizationContext, ApiError> {
    let (context, user_id, metadata) = match actor {
        AuthenticatedActor::User(session) => {
            let context = state
                .store
                .authorization_context(session.user.user.id, organization_id)
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Forbidden)?;
            (
                context,
                Some(session.user.user.id),
                json!({ "actor": "user" }),
            )
        }
        AuthenticatedActor::RoleSession { session, browser } => {
            if session.organization_id != organization_id.0 {
                return Err(ApiError::Forbidden);
            }
            let context = state
                .store
                .authorization_context_for_principal(
                    PrincipalId(session.principal_id),
                    organization_id,
                )
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Forbidden)?;
            (
                context,
                browser
                    .as_ref()
                    .map(|browser| browser.user.user.id)
                    .or(session.identity_center_user_id.map(UserId)),
                json!({"actor":"role_session","session_id":session.id,"source_arn":session.source_arn}),
            )
        }
        AuthenticatedActor::CliToken(token) => {
            if token.organization_id != organization_id {
                return Err(ApiError::Forbidden);
            }
            let context = state
                .store
                .authorization_context(token.user.user.id, organization_id)
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Forbidden)?;
            (
                context,
                Some(token.user.user.id),
                json!({ "actor": "cli_oauth_token", "token_id": token.token_id }),
            )
        }
        AuthenticatedActor::Workload(identity) => {
            if identity.organization_id != organization_id.0 {
                return Err(ApiError::Forbidden);
            }
            let context = state
                .store
                .authorization_context_for_principal(
                    PrincipalId(identity.principal_id),
                    organization_id,
                )
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Forbidden)?;
            (
                context,
                None,
                json!({"actor":"workload", "token_id":identity.token_id,"service_instance_id":identity.service_instance_id,"pod_uid":identity.pod_uid}),
            )
        }
        AuthenticatedActor::ApiKey {
            organization_id: key_organization_id,
            principal_id,
            api_key_id,
        } => {
            if *key_organization_id != organization_id {
                return Err(ApiError::Forbidden);
            }
            let context = state
                .store
                .authorization_context_for_principal(*principal_id, organization_id)
                .await
                .map_err(ApiError::from_store)?
                .ok_or(ApiError::Forbidden)?;
            (
                context,
                None,
                json!({ "actor": "api_key", "api_key_id": api_key_id }),
            )
        }
    };
    let evaluated_at = Utc::now();
    let evaluation = evaluate_account_permissions(
        state,
        &context,
        organization_id,
        action,
        resource,
        implicit_allow,
        evaluated_at,
    )
    .await?;
    let session_policy = match actor {
        AuthenticatedActor::RoleSession { session, .. } => session.session_policy.as_ref(),
        _ => None,
    };
    let evaluation = enforce_session_policy(
        &AuthorizationRequest {
            principal_organization_id: organization_id,
            resource_organization_id: organization_id,
            action,
            resource,
            evaluated_at,
        },
        evaluation,
        session_policy,
    )
    .map_err(|_| ApiError::Internal)?;
    let (decision, reason) = (evaluation.decision, evaluation.reason);
    if audit {
        let request_id = Uuid::now_v7().to_string();
        state
            .store
            .append_audit(&AuditEvent {
                organization_id: Some(organization_id),
                principal_id: Some(context.principal_id),
                user_id,
                request_id: &request_id,
                source_ip: None,
                action,
                resource,
                decision: match decision {
                    Decision::Allow => "allow",
                    Decision::Deny => "deny",
                },
                reason,
                metadata: json!({
                    "semantics_digest": semantics_digest(),
                    "authentication": metadata,
                }),
            })
            .await
            .map_err(ApiError::from_store)?;
    }
    if decision == Decision::Deny {
        return Err(ApiError::Forbidden);
    }
    Ok(context)
}

fn require_same_origin(config: &RuntimeConfig, headers: &HeaderMap) -> Result<(), ApiError> {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Forbidden)?;
    if !config
        .allowed_origins
        .iter()
        .any(|allowed| allowed == origin)
    {
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

fn require_csrf(headers: &HeaderMap, expected: &SecretString) -> Result<(), ApiError> {
    let supplied = headers
        .get(CSRF_HEADER)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Forbidden)?;
    if !constant_time_token_eq(supplied, expected.expose_secret()) {
        return Err(ApiError::Forbidden);
    }
    Ok(())
}

fn parse_api_key_prefix(token: &str) -> Result<&str, ApiError> {
    let mut segments = token.splitn(3, '_');
    if segments.next() != Some("hc") {
        return Err(ApiError::Unauthorized);
    }
    let prefix = segments.next().ok_or(ApiError::Unauthorized)?;
    let secret = segments.next().ok_or(ApiError::Unauthorized)?;
    if prefix.len() != 16 || secret.len() < 32 {
        return Err(ApiError::Unauthorized);
    }
    Ok(prefix)
}

async fn authenticated_cli_access_token(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<CliAccessTokenPrincipal, ApiError> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Unauthorized)?;
    let token = authorization
        .strip_prefix("Bearer ")
        .ok_or(ApiError::Unauthorized)?;
    authenticated_cli_access_token_value(state, token).await
}

async fn authenticated_cli_access_token_value(
    state: &AppState,
    token: &str,
) -> Result<CliAccessTokenPrincipal, ApiError> {
    let prefix = parse_cli_access_token_prefix(token)?;
    state
        .store
        .authenticate_cli_access_token(prefix, &token_hash(token))
        .await
        .map_err(ApiError::from_store)?
        .ok_or(ApiError::Unauthorized)
}

fn parse_cli_access_token_prefix(token: &str) -> Result<&str, ApiError> {
    let value = token.strip_prefix("hcu_").ok_or(ApiError::Unauthorized)?;
    let prefix = value.get(..16).ok_or(ApiError::Unauthorized)?;
    let secret = value
        .get(16..)
        .and_then(|value| value.strip_prefix('_'))
        .ok_or(ApiError::Unauthorized)?;
    if secret.len() < 32
        || !prefix
            .chars()
            .chain(secret.chars())
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(ApiError::Unauthorized);
    }
    Ok(prefix)
}

fn session_cookie(value: String, secure: bool, ttl_seconds: u64) -> Cookie<'static> {
    Cookie::build((SESSION_COOKIE, value))
        .path("/")
        .http_only(true)
        .secure(secure)
        .same_site(SameSite::Lax)
        .max_age(CookieDuration::seconds(
            i64::try_from(ttl_seconds).unwrap_or(i64::MAX),
        ))
        .build()
}

fn validate_name(name: &str) -> Result<(), ApiError> {
    let length = name.trim().chars().count();
    if !(1..=120).contains(&length) {
        return Err(ApiError::BadRequest(
            "name must contain between 1 and 120 characters".into(),
        ));
    }
    Ok(())
}

fn validate_slug(slug: &str) -> Result<(), ApiError> {
    let bytes = slug.as_bytes();
    let valid_length = (3..=63).contains(&bytes.len());
    let valid_start = bytes.first().is_some_and(u8::is_ascii_lowercase);
    let valid_end = bytes
        .last()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let valid_chars = bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-');
    if !valid_length || !valid_start || !valid_end || !valid_chars {
        return Err(ApiError::BadRequest(
            "slug must be a 3..63 character lowercase DNS label".into(),
        ));
    }
    Ok(())
}

fn organization_resource(organization_id: Uuid, suffix: &str) -> String {
    format!("hc:org:{organization_id}:{suffix}")
}

fn realtime_service_resource(organization_id: Uuid, service_instance_id: Uuid) -> String {
    organization_resource(
        organization_id,
        &format!("realtime/service/{service_instance_id}"),
    )
}

fn flash_collection_resource(organization_id: Uuid) -> String {
    organization_resource(organization_id, "flash/*")
}

fn flash_service_resource(organization_id: Uuid, service_instance_id: Uuid) -> String {
    organization_resource(
        organization_id,
        &format!("flash/instance/{service_instance_id}"),
    )
}

fn syouyu_collection_resource(organization_id: Uuid) -> String {
    organization_resource(organization_id, "syouyu/bucket/*")
}

fn syouyu_bucket_resource(organization_id: Uuid, service_instance_id: Uuid) -> String {
    organization_resource(
        organization_id,
        &format!("syouyu/bucket/{service_instance_id}"),
    )
}

fn syouyu_credential_collection_resource(
    organization_id: Uuid,
    service_instance_id: Uuid,
) -> String {
    organization_resource(
        organization_id,
        &format!("syouyu/bucket/{service_instance_id}/credential/*"),
    )
}

fn syouyu_credential_resource(
    organization_id: Uuid,
    service_instance_id: Uuid,
    credential_id: Uuid,
) -> String {
    organization_resource(
        organization_id,
        &format!("syouyu/bucket/{service_instance_id}/credential/{credential_id}"),
    )
}

fn deserialize_stored_flow_spec(mut value: Value) -> Result<FlowSpec, ApiError> {
    let object = value.as_object_mut().ok_or(ApiError::Internal)?;
    object
        .entry("max_rooms")
        .or_insert_with(|| json!(DEFAULT_FLOW_MAX_ROOMS));
    object.entry("rate_limit").or_insert_with(|| {
        json!({
            "requests_per_second": DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
            "burst": DEFAULT_FLOW_RATE_LIMIT_BURST,
        })
    });
    serde_json::from_value(value).map_err(|_| ApiError::Internal)
}

fn validate_flow_spec(spec: &FlowSpec) -> Result<(), ApiError> {
    if !(1..=MAX_FLOW_ROOMS).contains(&spec.max_rooms) {
        return Err(ApiError::BadRequest(format!(
            "max_rooms must be between 1 and {MAX_FLOW_ROOMS}"
        )));
    }
    if spec.max_participants == 0 || spec.max_participants > 100_000 {
        return Err(ApiError::BadRequest(
            "max_participants must be between 1 and 100000".into(),
        ));
    }
    if !(1..=MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND).contains(&spec.rate_limit.requests_per_second)
    {
        return Err(ApiError::BadRequest(format!(
            "rate_limit.requests_per_second must be between 1 and {MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND}"
        )));
    }
    if !(1..=MAX_FLOW_RATE_LIMIT_BURST).contains(&spec.rate_limit.burst) {
        return Err(ApiError::BadRequest(format!(
            "rate_limit.burst must be between 1 and {MAX_FLOW_RATE_LIMIT_BURST}"
        )));
    }
    if spec.region.trim().is_empty() || spec.region.len() > 64 {
        return Err(ApiError::BadRequest(
            "region must contain between 1 and 64 characters".into(),
        ));
    }
    if !spec.metadata.is_object() {
        return Err(ApiError::BadRequest("metadata must be an object".into()));
    }
    Ok(())
}

fn validate_flash_spec(spec: &FlashSpec) -> Result<(), ApiError> {
    spec.validate_request()
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

fn validate_syouyu_spec(spec: &SyouyuSpec) -> Result<(), ApiError> {
    spec.validate()
        .map_err(|error| ApiError::BadRequest(error.to_string()))
}

fn validate_invitation_ttl(expires_in_hours: i64) -> Result<(), ApiError> {
    if !(1..=INVITATION_MAX_TTL_HOURS).contains(&expires_in_hours) {
        return Err(ApiError::BadRequest(format!(
            "expires_in_hours must be 1..{INVITATION_MAX_TTL_HOURS}"
        )));
    }
    Ok(())
}

const fn default_invitation_ttl_hours() -> i64 {
    INVITATION_MAX_TTL_HOURS
}

const INVITATION_MAX_TTL_HOURS: i64 = 24;
const FLOW_CREDENTIAL_BODY_LIMIT_BYTES: usize = 16 * 1024;
const SYOUYU_CREDENTIAL_BODY_LIMIT_BYTES: usize = 8 * 1024;
const FLOW_ACCESS_DEFAULT_TTL_SECONDS: u64 = 300;
const FLOW_ACCESS_MIN_TTL_SECONDS: u64 = 30;
const FLOW_ACCESS_MAX_TTL_SECONDS: u64 = 300;
const FLOW_DEVELOPER_CREDENTIAL_FRAGMENT_LENGTH: usize = 16;
const FLOW_DEVELOPER_CREDENTIAL_SECRET_LENGTH: usize = 43;
const FLOW_DEVELOPER_CREDENTIAL_MIN_TTL_DAYS: i64 = 1;
const FLOW_DEVELOPER_CREDENTIAL_MAX_TTL_DAYS: i64 = 365;

#[derive(Serialize)]
struct SessionResponse {
    user: heterocloud_domain::User,
    memberships: Vec<heterocloud_store::Membership>,
    csrf_token: String,
    owner_console: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_role: Option<heterocloud_store::BrowserRoleSession>,
}

impl SessionResponse {
    fn new(session: SessionUser, csrf_token: SecretString, owner_console: bool) -> Self {
        Self {
            user: session.user,
            memberships: session.memberships,
            csrf_token: csrf_token.expose_secret().to_owned(),
            owner_console,
            active_role: None,
        }
    }
}

#[allow(dead_code)]
fn _service_id_type_guard(id: Uuid) -> ServiceInstanceId {
    ServiceInstanceId(id)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        net::{IpAddr, SocketAddr},
    };

    use axum::http::{HeaderMap, HeaderValue};
    use chrono::Utc;
    use heterocloud_domain::{
        FlashEgress, FlashExposure, FlashExposureType, FlashPort, FlashProtocol, FlashSpec,
        FlashTrafficMode, FlowRateLimit, FlowSpec, MAX_FLOW_ROOMS, OrganizationId, ProjectId,
        ServiceInstance, ServiceInstanceId, ServiceState,
    };
    use ipnet::IpNet;
    use serde_json::{Value, json};
    use url::Url;
    use uuid::Uuid;

    use super::{
        FlashRateCard, FlashRuntimeUsage, FlashWeeklyBudget, estimate_flash_cost, flash_estimate,
        utc_week_start,
    };
    use crate::error::ApiError;
    use crate::flash_provider::{FlashUsageItem, FlashWeeklyUsage};
    use crate::syouyu_provider::{SyouyuProviderCredential, SyouyuProviderPermissions};

    #[test]
    fn audit_query_validates_filters_and_preserves_cursor_precision()
    -> Result<(), Box<dyn std::error::Error>> {
        let cursor = "2026-01-02T00:00:00.123456+00:00,9007199254740993";
        let query_string = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("cursor", cursor)
            .append_pair("start_time", "2026-01-01T00:00:00Z")
            .append_pair("action", "flash:UpdateInstance")
            .append_pair("decision", "deny")
            .append_pair("principal_id", "00000000-0000-4000-8000-000000000001")
            .append_pair("resource", "hc:resource/example+test")
            .finish();
        let uri = format!("/audit-events?{query_string}").parse()?;
        let axum::extract::Query(query) =
            axum::extract::Query::<super::AuditQuery>::try_from_uri(&uri)?;
        let filter = query.into_filter()?;
        assert_eq!(
            filter.start_time.ok_or("missing start time")?.to_rfc3339(),
            "2026-01-01T00:00:00+00:00"
        );
        assert_eq!(filter.action.as_deref(), Some("flash:UpdateInstance"));
        assert_eq!(filter.decision.as_deref(), Some("deny"));
        assert_eq!(
            filter.principal_id,
            Some(Uuid::from_u128(0x00000000_0000_4000_8000_000000000001))
        );
        assert_eq!(filter.resource.as_deref(), Some("hc:resource/example+test"));
        let (timestamp, id) = filter.before.ok_or("missing cursor")?;
        assert_eq!(format!("{},{id}", timestamp.to_rfc3339()), cursor);

        let timestamp = "2026-01-02T00:00:00Z".parse()?;
        for query in [
            super::AuditQuery {
                cursor: Some("invalid".into()),
                ..Default::default()
            },
            super::AuditQuery {
                decision: Some("unknown".into()),
                ..Default::default()
            },
            super::AuditQuery {
                start_time: Some(timestamp),
                end_time: Some(timestamp),
                ..Default::default()
            },
        ] {
            assert!(matches!(query.into_filter(), Err(ApiError::BadRequest(_))));
        }
        Ok(())
    }

    #[test]
    fn missing_log_replica_is_not_a_provider_outage() {
        use crate::flash_provider::FlashProviderError;
        assert!(matches!(
            super::flash_logs_provider_error(FlashProviderError::ProviderStatus(404)),
            ApiError::NotFound
        ));
        assert!(matches!(
            super::flash_logs_provider_error(FlashProviderError::ProviderStatus(503)),
            ApiError::FlashProviderUnavailable
        ));
        assert!(matches!(
            super::flash_logs_provider_error(FlashProviderError::ProviderStatus(403)),
            ApiError::FlashProviderUnavailable
        ));
    }

    use super::{
        CSRF_HEADER, CreateDeveloperAccessCredential, CreateInvitation,
        FLOW_DEVELOPER_CREDENTIAL_MAX_TTL_DAYS, FLOW_DEVELOPER_CREDENTIAL_MIN_TTL_DAYS,
        FlowDeveloperCredentialCreationResponse, FlowDeveloperCredentialResponse,
        INVITATION_MAX_TTL_HOURS, RealtimeMetricHistoryRange, RealtimeMetricHistoryResponse,
        SESSION_COOKIE, deserialize_stored_flow_spec, flash_collection_resource,
        flash_service_resource, flow_permission_iam_action, owner_network_boundary_allows,
        parse_api_key_prefix, parse_cli_access_token_prefix,
        parse_flow_developer_credential_prefix, request_source_ip, required_syouyu_idempotency_key,
        summarize_flash_usage, syouyu_compensation_idempotency_key, syouyu_credential_response,
        valid_kubernetes_name, validate_developer_credential_expiry,
        validate_developer_credential_name, validate_flash_spec, validate_flow_access_target,
        validate_flow_access_ttl, validate_flow_permissions, validate_flow_spec,
        validate_invitation_ttl, validate_list_limit, validate_slug,
    };

    #[test]
    fn public_security_names_are_stable() {
        assert_eq!(SESSION_COOKIE, "hc_session");
        assert_eq!(CSRF_HEADER, "x-heterocloud-csrf");
    }

    #[test]
    fn flash_cost_summary_counts_history_without_treating_it_as_current_capacity() {
        let organization_id = OrganizationId(Uuid::from_u128(1));
        let project_id = ProjectId(Uuid::from_u128(2));
        let usage = |service_instance_id, active, ready_replicas, cpu_seconds| FlashUsageItem {
            organization_id,
            project_id,
            service_instance_id: ServiceInstanceId(Uuid::from_u128(service_instance_id)),
            display_name: format!("flash-{service_instance_id}"),
            active,
            ready_replicas,
            cpu_millis: 500,
            memory_mib: 1_024,
            gpu_count: 1,
            weekly_usage: FlashWeeklyUsage {
                week_started_at: 345_600,
                cpu_millicore_seconds: cpu_seconds,
                memory_mib_seconds: cpu_seconds.saturating_mul(2),
                gpu_seconds: cpu_seconds / 500,
                last_metered_at: 345_700,
                max_cpu_millicore_seconds: 10_000,
                max_memory_mib_seconds: 20_000,
                max_gpu_seconds: 30_000,
            },
        };
        let items = vec![usage(3, true, 2, 1_000), usage(4, false, 0, 3_000)];

        let (total, current) = summarize_flash_usage(&items);

        assert_eq!(total.cpu_millicore_seconds, 4_000);
        assert_eq!(total.memory_mib_seconds, 8_000);
        assert_eq!(total.gpu_seconds, 8);
        assert_eq!(current.active_services, 1);
        assert_eq!(current.ready_replicas, 2);
        assert_eq!(current.cpu_millis, 1_000);
        assert_eq!(current.memory_mib, 2_048);
        assert_eq!(current.gpus, 2);
    }

    #[test]
    fn flash_estimate_uses_exact_units_and_keeps_missing_or_mismatched_data_unknown() {
        let usage = FlashRuntimeUsage {
            cpu_millicore_seconds: 3_600_000,
            memory_mib_seconds: 3_686_400,
            gpu_seconds: 3_600,
        };
        let rate = FlashRateCard {
            effective_week_start: 345_600,
            currency: "USD".into(),
            cpu_microunits_per_vcpu_hour: 1_000_000,
            memory_microunits_per_gib_hour: 2_000_000,
            gpu_microunits_per_gpu_hour: 3_000_000,
        };
        assert_eq!(estimate_flash_cost(&usage, &rate), Some(6_000_000));
        assert_eq!(utc_week_start(345_600), 345_600);
        assert_eq!(utc_week_start(345_599), -259_200);
        let budget = FlashWeeklyBudget {
            organization_id: Uuid::from_u128(1),
            currency: "USD".into(),
            amount_microunits: 7_500_000,
            warning_percentage: 80,
        };
        let estimated = flash_estimate(&usage, Some(rate.clone()), Some(budget.clone()));
        assert_eq!(estimated.amount_microunits, Some(6_000_000));
        assert_eq!(estimated.warning_reached, Some(true));
        let mismatch = FlashWeeklyBudget {
            currency: "JPY".into(),
            ..budget
        };
        assert_eq!(
            flash_estimate(&usage, Some(rate.clone()), Some(mismatch)).warning_reached,
            None
        );
        assert_eq!(flash_estimate(&usage, None, None).amount_microunits, None);
        let huge = FlashRuntimeUsage {
            cpu_millicore_seconds: u64::MAX,
            memory_mib_seconds: u64::MAX,
            gpu_seconds: u64::MAX,
        };
        assert_eq!(estimate_flash_cost(&huge, &rate), None);
        let half = FlashRuntimeUsage {
            cpu_millicore_seconds: 1_800_000,
            memory_mib_seconds: 0,
            gpu_seconds: 0,
        };
        let unit_rate = FlashRateCard {
            cpu_microunits_per_vcpu_hour: 1,
            memory_microunits_per_gib_hour: 0,
            gpu_microunits_per_gpu_hour: 0,
            ..rate
        };
        assert_eq!(estimate_flash_cost(&half, &unit_rate), Some(1));
    }

    #[test]
    fn owner_only_deployment_relies_on_its_network_policy_after_service_snat()
    -> Result<(), Box<dyn std::error::Error>> {
        let allowed_networks = ["10.250.0.0/24".parse::<IpNet>()?];
        let vpn_peer = "10.250.0.42:12345".parse::<SocketAddr>()?;
        let snat_peer = "10.244.3.1:12345".parse::<SocketAddr>()?;

        assert!(owner_network_boundary_allows(
            true,
            &allowed_networks,
            Some(snat_peer),
        ));
        assert!(owner_network_boundary_allows(
            false,
            &allowed_networks,
            Some(vpn_peer),
        ));
        assert!(!owner_network_boundary_allows(
            false,
            &allowed_networks,
            Some(snat_peer),
        ));
        assert!(!owner_network_boundary_allows(
            false,
            &allowed_networks,
            None,
        ));
        Ok(())
    }

    #[test]
    fn login_ip_uses_only_the_canonical_header_from_a_trusted_proxy()
    -> Result<(), Box<dyn std::error::Error>> {
        let trusted = ["10.244.0.0/16".parse::<IpNet>()?];
        let proxy = "10.244.2.7:43120".parse::<SocketAddr>()?;
        let direct = "198.51.100.8:43120".parse::<SocketAddr>()?;
        let client = "203.0.113.42".parse::<IpAddr>()?;
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-envoy-external-address",
            HeaderValue::from_static("203.0.113.42"),
        );

        assert_eq!(
            request_source_ip(false, &trusted, &headers, Some(proxy)),
            Some(client)
        );
        assert_eq!(
            request_source_ip(false, &trusted, &headers, Some(direct)),
            Some(direct.ip())
        );
        assert_eq!(
            request_source_ip(true, &trusted, &headers, Some(proxy)),
            Some(proxy.ip())
        );
        assert_eq!(request_source_ip(false, &trusted, &headers, None), None);
        Ok(())
    }

    #[test]
    fn validates_dns_slugs() {
        assert!(validate_slug("realtime-prod").is_ok());
        assert!(validate_slug("-invalid").is_err());
        assert!(validate_slug("Invalid").is_err());
    }

    #[test]
    fn validates_flash_exec_pod_names() {
        assert!(valid_kubernetes_name("flash-api-7bdbd985d7-x8k2m"));
        assert!(valid_kubernetes_name("flash.worker-1"));
        assert!(!valid_kubernetes_name(""));
        assert!(!valid_kubernetes_name("-flash-worker"));
        assert!(!valid_kubernetes_name("flash-worker-"));
        assert!(!valid_kubernetes_name("Flash-worker"));
        assert!(!valid_kubernetes_name("flash_worker"));
        assert!(!valid_kubernetes_name(&"a".repeat(254)));
    }

    #[test]
    fn flow_room_limit_is_positive_and_old_rows_get_the_conservative_default() {
        let mut spec = FlowSpec {
            region: "heteronet-global".into(),
            max_participants: 100,
            max_rooms: 1,
            rate_limit: FlowRateLimit {
                requests_per_second: 20,
                burst: 40,
            },
            metadata: json!({}),
        };
        assert!(validate_flow_spec(&spec).is_ok());
        spec.max_rooms = 0;
        assert!(validate_flow_spec(&spec).is_err());
        spec.max_rooms = MAX_FLOW_ROOMS;
        assert!(validate_flow_spec(&spec).is_ok());
        spec.max_rooms = MAX_FLOW_ROOMS + 1;
        assert!(validate_flow_spec(&spec).is_err());
        spec.max_rooms = 100;
        spec.rate_limit.requests_per_second = 0;
        assert!(validate_flow_spec(&spec).is_err());
        spec.rate_limit.requests_per_second = 1_000;
        spec.rate_limit.burst = 5_001;
        assert!(validate_flow_spec(&spec).is_err());

        let stored = deserialize_stored_flow_spec(json!({
            "region": "heteronet-global",
            "max_participants": 100,
            "metadata": {}
        }));
        assert_eq!(
            stored.ok().map(|spec| (
                spec.max_rooms,
                spec.rate_limit.requests_per_second,
                spec.rate_limit.burst,
            )),
            Some((100, 20, 40))
        );
    }

    #[test]
    fn flash_validation_and_iam_resources_are_provider_scoped() {
        let organization_id = Uuid::from_u128(1);
        let service_id = Uuid::from_u128(2);
        assert_eq!(
            flash_collection_resource(organization_id),
            format!("hc:org:{organization_id}:flash/*")
        );
        assert_eq!(
            flash_service_resource(organization_id, service_id),
            format!("hc:org:{organization_id}:flash/instance/{service_id}")
        );
        let spec = FlashSpec {
            stopped: false,
            ssh_enabled: None,
            region: "heteronet-global".into(),
            image: "ghcr.io/example/udp-server:v1".into(),
            task_role: None,
            replicas: 2,
            autoscaling: None,
            cpu_millis: 500,
            memory_mib: 512,
            gpu_type: None,
            ephemeral_storage_gib: 10,
            rootfs_storage_gib: None,
            persistent_storage_gib: None,
            deployment: None,
            restore_from_backup_id: None,
            ports: vec![FlashPort {
                name: "game-udp".into(),
                protocol: FlashProtocol::Udp,
                container_port: 7777,
                service_port: 0,
            }],
            exposure: FlashExposure {
                authentication: None,
                exposure_type: FlashExposureType::Public,
                traffic_mode: FlashTrafficMode::Direct,
                endpoint_mode: heterocloud_domain::FlashEndpointMode::Ip,
                allowed_source_cidrs: Vec::new(),
                denied_source_cidrs: Vec::new(),
            },
            egress: FlashEgress::default(),
            public_peers: None,
            network: None,
            env: Default::default(),
            secret_files: Default::default(),
            secret_env: Default::default(),
            command: Vec::new(),
            args: Vec::new(),
            metadata: Default::default(),
        };
        assert!(validate_flash_spec(&spec).is_ok());
    }

    #[test]
    fn flash_public_peers_are_optional_preserved_and_revocable()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/cli/flash.json"))?;
        manifest["spec"]["egress"]["mode"] = json!("internet");
        let legacy: super::CreateFlashService = serde_json::from_value(manifest.clone())?;
        let client = Uuid::from_u128(12);
        let peers = json!({"ingress":{"mode":"selected","service_ids":[client]},"egress":{"mode":"same_organization"}});
        manifest["spec"]["public_peers"] = peers.clone();
        let create: super::CreateFlashService = serde_json::from_value(manifest.clone())?;
        validate_flash_spec(&create.spec)?;
        let mut edit = legacy.spec;
        super::prepare_flash_replacement(&mut edit, &create.spec)?;
        assert_eq!(serde_json::to_value(&edit)?["public_peers"], peers);
        let command = serde_json::from_value::<super::FlashServiceWrite>(
            json!({"expected_generation":4,"public_peers":{}}),
        )?;
        let super::FlashServiceWrite::Edit(super::FlashServiceEdit::Peers(update)) = command else {
            return Err("wrong update variant".into());
        };
        edit.public_peers = Some(update.public_peers);
        super::prepare_flash_replacement(&mut edit, &create.spec)?;
        assert_eq!(
            serde_json::to_value(&edit)?["public_peers"]["ingress"]["mode"],
            "disabled"
        );
        for invalid in [
            json!({"mode":"selected"}),
            json!({"mode":"selected","service_ids":[Uuid::nil()]}),
            json!({"mode":"selected","service_ids":[client,client]}),
            json!({"mode":"all","service_ids":[client]}),
        ] {
            manifest["spec"]["public_peers"]["ingress"] = invalid;
            let create: super::CreateFlashService = serde_json::from_value(manifest.clone())?;
            assert!(validate_flash_spec(&create.spec).is_err());
        }
        let mut invalid = create.spec;
        invalid.egress.mode = heterocloud_domain::FlashEgressMode::Disabled;
        assert!(validate_flash_spec(&invalid).is_err());
        Ok(())
    }

    #[test]
    fn flash_api_accepts_autoscaling_manifests_and_rejects_invalid_combinations()
    -> Result<(), Box<dyn std::error::Error>> {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/cli/flash-autoscaling.json"))?;
        let create: super::CreateFlashService = serde_json::from_value(manifest.clone())?;
        validate_flash_spec(&create.spec)?;
        assert_eq!(create.spec.reserved_replicas(), 4);
        assert_eq!(
            serde_json::to_value(&create.spec)?["autoscaling"],
            manifest["spec"]["autoscaling"]
        );
        let update: super::UpdateFlashService = serde_json::from_value(json!({
            "name": manifest["name"], "spec": manifest["spec"]
        }))?;
        validate_flash_spec(&update.spec)?;
        for (field, invalid) in [
            ("autoscaling", json!({"min_replicas": 1, "max_replicas": 4})),
            (
                "exposure",
                json!({"type": "public", "traffic_mode": "direct", "endpoint_mode": "load_balancer"}),
            ),
        ] {
            let mut value = manifest.clone();
            value["spec"][field] = invalid;
            let request: super::CreateFlashService = serde_json::from_value(value)?;
            assert!(validate_flash_spec(&request.spec).is_err());
        }
        let fixed: super::CreateFlashService =
            serde_json::from_str(include_str!("../../../examples/cli/flash.json"))?;
        validate_flash_spec(&fixed.spec)?;
        assert!(
            serde_json::to_value(fixed.spec)?
                .get("autoscaling")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn flash_web_api_validates_create_and_update_manifests()
    -> Result<(), Box<dyn std::error::Error>> {
        let manifest: Value =
            serde_json::from_str(include_str!("../../../examples/cli/flash-web.json"))?;
        let create: super::CreateFlashService = serde_json::from_value(manifest.clone())?;
        validate_flash_spec(&create.spec)?;
        assert_eq!(
            serde_json::to_value(&create.spec)?["exposure"],
            manifest["spec"]["exposure"]
        );
        let update: super::UpdateFlashService = serde_json::from_value(json!({
            "name": manifest["name"], "spec": manifest["spec"]
        }))?;
        validate_flash_spec(&update.spec)?;

        for (field, value) in [
            ("type", json!("internal")),
            ("traffic_mode", json!("direct")),
            ("allowed_source_cidrs", json!(["0.0.0.0/0"])),
            ("denied_source_cidrs", json!(["192.0.2.0/24"])),
        ] {
            let mut invalid = manifest.clone();
            invalid["spec"]["exposure"][field] = value;
            let create: super::CreateFlashService = serde_json::from_value(invalid.clone())?;
            assert!(validate_flash_spec(&create.spec).is_err());
            let update: super::UpdateFlashService = serde_json::from_value(json!({
                "name": invalid["name"], "spec": invalid["spec"]
            }))?;
            assert!(validate_flash_spec(&update.spec).is_err());
        }
        Ok(())
    }

    #[test]
    fn syouyu_credential_contract_is_prefix_free_and_uses_only_read_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let service_id = Uuid::from_u128(40);
        let credential = syouyu_credential_response(
            service_id,
            SyouyuProviderCredential {
                id: Uuid::from_u128(41),
                name: "application backend".into(),
                access_key_id: "GK-test".into(),
                permissions: SyouyuProviderPermissions {
                    read: true,
                    write: true,
                },
                status: "active".into(),
                created_at: Utc::now(),
                revoked_at: None,
            },
        )?;
        let value = serde_json::to_value(credential)?;
        assert_eq!(value["permissions"], json!(["read", "write"]));
        assert_eq!(value["service_instance_id"], service_id.to_string());
        assert!(value.get("prefix").is_none());
        Ok(())
    }

    #[test]
    fn syouyu_mutation_idempotency_key_must_be_canonical_and_compensation_is_stable()
    -> Result<(), Box<dyn std::error::Error>> {
        let canonical = "01890abc-def0-7abc-8def-0123456789ab";
        let expected = Uuid::parse_str(canonical)?;
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", HeaderValue::from_str(canonical)?);
        assert_eq!(required_syouyu_idempotency_key(&headers)?, expected);
        let first = syouyu_compensation_idempotency_key(expected);
        let second = syouyu_compensation_idempotency_key(expected);
        assert_eq!(first, second);
        assert_ne!(first, expected);

        for invalid in [
            "01890ABC-DEF0-7ABC-8DEF-0123456789AB",
            "01890abcdef07abc8def0123456789ab",
            "00000000-0000-0000-0000-000000000000",
        ] {
            headers.insert("idempotency-key", HeaderValue::from_str(invalid)?);
            assert!(required_syouyu_idempotency_key(&headers).is_err());
        }
        headers.remove("idempotency-key");
        assert!(required_syouyu_idempotency_key(&headers).is_err());
        Ok(())
    }

    #[test]
    fn metric_history_ranges_are_fixed_and_bounded_to_240_buckets() {
        for (label, duration_seconds, bucket_seconds) in [
            ("1h", 3_600, 15),
            ("6h", 21_600, 90),
            ("24h", 86_400, 360),
            ("7d", 604_800, 2_520),
            ("30d", 2_592_000, 10_800),
        ] {
            let range = RealtimeMetricHistoryRange::parse(label);
            assert_eq!(range.as_ref().ok().map(|range| range.label()), Some(label));
            assert_eq!(
                range
                    .as_ref()
                    .ok()
                    .map(|range| range.duration().num_seconds()),
                Some(duration_seconds)
            );
            assert_eq!(
                range.ok().map(RealtimeMetricHistoryRange::step_seconds),
                Some(bucket_seconds)
            );
            assert_eq!(duration_seconds / bucket_seconds, 240);
        }
        assert!(RealtimeMetricHistoryRange::parse("2h").is_err());
    }

    #[test]
    fn metric_history_response_uses_console_step_seconds_contract() {
        let response = RealtimeMetricHistoryResponse {
            service_instance_id: ServiceInstanceId(Uuid::from_u128(7)),
            range: "1h",
            step_seconds: 15,
            max_samples: 240,
            samples: Vec::new(),
        };
        let rendered = serde_json::to_value(response).ok();
        assert_eq!(
            rendered.as_ref().map(|value| &value["step_seconds"]),
            Some(&json!(15))
        );
        assert!(
            rendered
                .as_ref()
                .is_some_and(|value| value.get("bucket_seconds").is_none())
        );
    }

    #[test]
    fn api_key_prefix_is_strictly_parsed() {
        let token = "hc_0123456789abcdef_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";
        assert_eq!(parse_api_key_prefix(token).ok(), Some("0123456789abcdef"));
        assert!(parse_api_key_prefix("not-a-key").is_err());
    }

    #[test]
    fn cli_token_prefix_uses_a_fixed_length_boundary() {
        let token = format!("hcu_0123456789abc_de_{}", "A".repeat(43));
        assert_eq!(
            parse_cli_access_token_prefix(&token).ok(),
            Some("0123456789abc_de")
        );
        assert!(parse_cli_access_token_prefix("hcu_short_secret").is_err());
    }

    #[test]
    fn flow_developer_credential_format_and_requests_are_strict() {
        let credential = format!("hcf_0123456789abcdef_{}", "A".repeat(43));
        assert_eq!(
            parse_flow_developer_credential_prefix(&credential).ok(),
            Some("hcf_0123456789abcdef")
        );
        assert!(
            parse_flow_developer_credential_prefix(&format!(
                "hcf_0123456789abcdeF_{}",
                "A".repeat(43)
            ))
            .is_err()
        );
        assert!(
            parse_flow_developer_credential_prefix(&format!(
                "hcf_0123456789abcdef_{}",
                "A".repeat(42)
            ))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CreateDeveloperAccessCredential>(json!({
                "principal_id": Uuid::nil(),
                "permissions": ["flow.room.join"]
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CreateDeveloperAccessCredential>(json!({
                "principal_id": Uuid::nil(),
                "permissions": ["flow.room.join"],
                "expires_in_seconds": 60,
                "credential": "must-not-be-accepted"
            }))
            .is_err()
        );
    }

    #[test]
    fn flow_developer_credential_names_expiry_and_lists_are_bounded() {
        assert_eq!(
            validate_developer_credential_name("application backend").ok(),
            Some("application backend")
        );
        assert!(validate_developer_credential_name(" application backend").is_err());
        assert!(validate_developer_credential_name(&"x".repeat(121)).is_err());
        assert!(
            validate_developer_credential_expiry(FLOW_DEVELOPER_CREDENTIAL_MIN_TTL_DAYS).is_ok()
        );
        assert!(
            validate_developer_credential_expiry(FLOW_DEVELOPER_CREDENTIAL_MAX_TTL_DAYS).is_ok()
        );
        assert!(validate_developer_credential_expiry(0).is_err());
        assert!(validate_developer_credential_expiry(366).is_err());
        assert_eq!(validate_list_limit(None, 100).ok(), Some(100));
        assert_eq!(validate_list_limit(Some(1), 100).ok(), Some(1));
        assert!(validate_list_limit(Some(0), 100).is_err());
        assert!(validate_list_limit(Some(101), 100).is_err());
    }

    #[test]
    fn flow_developer_credential_creation_response_has_stable_public_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let timestamp = chrono::DateTime::from_timestamp(1_785_480_000, 0)
            .ok_or("test timestamp is invalid")?;
        let response = FlowDeveloperCredentialCreationResponse {
            item: FlowDeveloperCredentialResponse {
                id: Uuid::from_u128(1),
                name: "application backend".into(),
                prefix: "hcf_0123456789abcdef".into(),
                permissions: vec!["flow.room.join".into()],
                expires_at: timestamp,
                last_used_at: None,
                revoked_at: None,
                created_at: timestamp,
            },
            credential: format!("hcf_0123456789abcdef_{}", "A".repeat(43)),
            mint_endpoint: Url::parse(
                "https://heterocloud.example.test/api/v1/flow/v1/access-credentials",
            )?,
        };
        let value = serde_json::to_value(response)?;
        let object = value.as_object().ok_or("response is not an object")?;
        assert_eq!(object.len(), 10);
        for field in [
            "id",
            "name",
            "prefix",
            "permissions",
            "expires_at",
            "last_used_at",
            "revoked_at",
            "created_at",
            "credential",
            "mint_endpoint",
        ] {
            assert!(object.contains_key(field), "missing response field {field}");
        }
        Ok(())
    }

    #[test]
    fn invitation_creation_is_single_use_and_short_lived() {
        let default_request = serde_json::from_value::<CreateInvitation>(json!({}))
            .map_err(|error| format!("default invitation request should deserialize: {error}"));
        assert_eq!(
            default_request.ok().map(|request| request.expires_in_hours),
            Some(INVITATION_MAX_TTL_HOURS)
        );
        assert!(
            serde_json::from_value::<CreateInvitation>(
                json!({"max_uses": 2, "expires_in_hours": 1})
            )
            .is_err()
        );
        assert!(validate_invitation_ttl(1).is_ok());
        assert!(validate_invitation_ttl(INVITATION_MAX_TTL_HOURS).is_ok());
        assert!(validate_invitation_ttl(0).is_err());
        assert!(validate_invitation_ttl(INVITATION_MAX_TTL_HOURS + 1).is_err());
    }

    #[test]
    fn flow_permissions_are_exact_and_never_wildcarded() {
        assert!(
            validate_flow_permissions(&BTreeSet::from([
                "flow.room.join".to_owned(),
                "flow.turn.issue".to_owned(),
            ]))
            .is_ok()
        );
        assert!(validate_flow_permissions(&BTreeSet::new()).is_err());
        assert!(validate_flow_permissions(&BTreeSet::from(["flow.room.*".to_owned()])).is_err());
        assert!(
            validate_flow_permissions(&BTreeSet::from(["flow.room.delete".to_owned()])).is_err()
        );
    }

    #[test]
    fn every_flow_permission_maps_to_one_least_privilege_iam_action() {
        assert_eq!(
            [
                "flow.queue.read",
                "flow.queue.write",
                "flow.room.create",
                "flow.room.read",
                "flow.room.join",
                "flow.turn.issue",
                "flow.signal.connect",
            ]
            .map(flow_permission_iam_action),
            [
                Some("flow:QueueRead"),
                Some("flow:QueueWrite"),
                Some("flow:RoomCreate"),
                Some("flow:RoomRead"),
                Some("flow:RoomJoin"),
                Some("flow:TurnIssue"),
                Some("flow:SignalConnect"),
            ]
        );
        assert_eq!(flow_permission_iam_action("flow.room.*"), None);
    }

    #[test]
    fn flow_access_lifetime_defaults_to_five_minutes_and_is_bounded() {
        assert_eq!(validate_flow_access_ttl(None).ok(), Some(300));
        assert_eq!(validate_flow_access_ttl(Some(30)).ok(), Some(30));
        assert_eq!(validate_flow_access_ttl(Some(300)).ok(), Some(300));
        assert!(validate_flow_access_ttl(Some(29)).is_err());
        assert!(validate_flow_access_ttl(Some(301)).is_err());
    }

    #[test]
    fn flow_access_target_requires_ready_same_organization_flow_instance() {
        let organization_id = OrganizationId(Uuid::from_u128(1));
        let service_instance_id = ServiceInstanceId(Uuid::from_u128(2));
        let instance = ServiceInstance {
            id: service_instance_id,
            organization_id,
            project_id: ProjectId(Uuid::from_u128(3)),
            provider: "flow".into(),
            name: "flow-test".into(),
            generation: 1,
            state: ServiceState::Ready,
            spec: Value::Null,
            status: Value::Null,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        assert!(
            validate_flow_access_target(
                Some(instance.clone()),
                organization_id,
                service_instance_id,
            )
            .is_ok()
        );
        assert!(
            validate_flow_access_target(
                Some(instance.clone()),
                OrganizationId(Uuid::from_u128(4)),
                service_instance_id,
            )
            .is_err()
        );
        assert!(matches!(
            validate_flow_access_target(
                Some(ServiceInstance {
                    state: ServiceState::Provisioning,
                    ..instance.clone()
                }),
                organization_id,
                service_instance_id,
            ),
            Err(ApiError::ServiceInstanceNotReady)
        ));
        assert!(
            validate_flow_access_target(
                Some(ServiceInstance {
                    provider: "other".into(),
                    ..instance
                }),
                organization_id,
                service_instance_id,
            )
            .is_err()
        );
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddFlashDomain {
    hostname: String,
}

async fn list_flash_domains(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Json<Value>, ApiError> {
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:GetInstance",
        &flash_service_resource(organization_id, service_id),
    )
    .await?;
    let service = flash_service(&state, organization_id, service_id).await?;
    let bindings = state
        .store
        .flash_domain_bindings(
            OrganizationId(organization_id),
            ServiceInstanceId(service_id),
        )
        .await
        .map_err(ApiError::from_store)?;
    let remote = if bindings.is_empty() {
        json!({"items":[]})
    } else if let Some(provider) = &state.flash_provider {
        provider
            .list_custom_domains(flash_provider_context(&service, authorization.principal_id))
            .await
            .unwrap_or_else(|_| json!({"items":[],"provider_unavailable":true}))
    } else {
        json!({"items":[],"provider_unavailable":true})
    };
    let items: Vec<Value> = bindings
        .iter()
        .map(|binding| {
            let mut value = remote["items"]
                .as_array()
                .and_then(|a| a.iter().find(|x| x["hostname"] == binding.hostname))
                .cloned()
                .unwrap_or_else(|| crate::flash_domains::pending_status(binding));
            value["id"] = json!(binding.id);
            if binding.delete_requested {
                value["phase"] = json!("deleting");
            }
            value
        })
        .collect();
    Ok(Json(
        json!({"items":items,"provider_unavailable":remote.get("provider_unavailable").and_then(Value::as_bool).unwrap_or(false)}),
    ))
}

async fn add_flash_domain(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
    Json(request): Json<AddFlashDomain>,
) -> Result<impl IntoResponse, ApiError> {
    crate::flash_domains::validate_hostname(&request.hostname)
        .map_err(|s| ApiError::BadRequest(s.into()))?;
    let names = std::env::var("HETEROCLOUD_CUSTOM_DOMAIN_RESERVED_NAMES").unwrap_or_default();
    let suffixes = std::env::var("HETEROCLOUD_CUSTOM_DOMAIN_RESERVED_SUFFIXES").unwrap_or_default();
    if crate::flash_domains::reserved_hostname(&request.hostname, &names, &suffixes) {
        return Err(ApiError::BadRequest(
            "This hostname is reserved by the platform.".into(),
        ));
    }
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    let authorization = authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_id),
    )
    .await?;
    flash_service(&state, organization_id, service_id).await?;
    let binding = state
        .store
        .reserve_flash_domain(
            OrganizationId(organization_id),
            ServiceInstanceId(service_id),
            authorization.principal_id,
            &request.hostname,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(crate::flash_domains::pending_status(&binding)),
    ))
}

async fn remove_flash_domain(
    State(state): State<Arc<AppState>>,
    Path((organization_id, service_id, domain_id)): Path<(Uuid, Uuid, Uuid)>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<impl IntoResponse, ApiError> {
    let actor = authenticated_actor_mutation(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(organization_id),
        "flash:UpdateInstance",
        &flash_service_resource(organization_id, service_id),
    )
    .await?;
    flash_service(&state, organization_id, service_id).await?;
    state
        .store
        .request_flash_domain_delete(
            OrganizationId(organization_id),
            ServiceInstanceId(service_id),
            domain_id,
        )
        .await
        .map_err(ApiError::from_store)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"id":domain_id,"phase":"deleting"})),
    ))
}
