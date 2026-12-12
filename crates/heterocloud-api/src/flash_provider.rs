use std::{collections::HashSet, time::Duration};

use axum::extract::ws::{Message as BrowserMessage, WebSocket};
use chrono::{DateTime, SecondsFormat, Utc};
use futures_util::{SinkExt, StreamExt, stream};
use heterocloud_domain::{
    OrganizationId, PrincipalId, ProjectId, ServiceInstance, ServiceInstanceId, ServiceState,
};
use heterocloud_provider::{ProviderContext, ProviderSigner};
use heterocloud_store::{GpuCatalogDevice, GpuVisibility};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as ProviderMessage, client::IntoClientRequest},
};
use url::Url;

const LIST_CONTAINERS_ACTION: &str = "flash.containers.list";
const GET_LOGS_ACTION: &str = "flash.logs.get";
const MAX_LOG_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_LOG_LINES: u16 = 500;
const EXEC_ACTION: &str = "flash.exec";
const STATUS_ACTION: &str = "flash.status.get";
const LIVE_STATUS_BUDGET: Duration = Duration::from_secs(2);
const LIVE_STATUS_CONCURRENCY: usize = 4;
const MAX_LIVE_STATUS_BYTES: usize = 64 * 1024;
const GPU_CATALOG_ACTION: &str = "flash.gpus.catalog.list";
const GPU_ACCESS_UPDATE_ACTION: &str = "flash.gpus.access.update";
const GPU_CATALOG_BUDGET: Duration = Duration::from_secs(3);
const MAX_GPU_CATALOG_BYTES: usize = 512 * 1024;
const USAGE_LIST_ACTION: &str = "flash.usage.list";
const USAGE_LIST_BUDGET: Duration = Duration::from_secs(3);
const MAX_USAGE_LIST_BYTES: usize = 4 * 1024 * 1024;

pub type ProviderWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FlashLogsQuery {
    pub pod: Option<String>,
    #[serde(default)]
    pub previous: bool,
    pub tail_lines: Option<u16>,
    pub since_time: Option<DateTime<Utc>>,
}

pub struct FlashProviderProxy {
    endpoint: Url,
    signer: ProviderSigner,
    client: Client,
}

impl FlashProviderProxy {
    /// Destination credentials are transported to the provider only in the
    /// authenticated request body. They are never included in errors.
    pub async fn backup_destination_request(
        &self,
        context: FlashProviderContext,
        method: reqwest::Method,
        body: Option<&Value>,
    ) -> Result<Value, FlashProviderError> {
        let action = if method == reqwest::Method::GET {
            "flash.backups.destination.get"
        } else {
            "flash.backups.destination.write"
        };
        let url = self.endpoint.join(&format!(
            "internal/v1/organizations/{}/backup-destinations/{}",
            context.organization_id, context.service_instance_id
        ))?;
        let mut request = self
            .client
            .request(method, url)
            .bearer_auth(self.sign(&context, action)?)
            .timeout(Duration::from_secs(10));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(response.json().await?)
    }

    pub async fn backup_request(
        &self,
        context: FlashProviderContext,
        action: &str,
        method: reqwest::Method,
        backup: Option<uuid::Uuid>,
        body: Option<&Value>,
    ) -> Result<Value, FlashProviderError> {
        let suffix = if action == "flash.backups.source" {
            "backup-source".to_owned()
        } else {
            format!(
                "backups{}",
                backup
                    .map(|id| format!(
                        "/{id}{}",
                        if action == "flash.backups.verify" {
                            "/verify"
                        } else {
                            ""
                        }
                    ))
                    .unwrap_or_default()
            )
        };
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/{suffix}",
            context.service_instance_id
        ))?;
        let mut request = self
            .client
            .request(method, url)
            .bearer_auth(self.sign(&context, action)?)
            .timeout(Duration::from_secs(5));
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(response.json().await?)
    }
    pub async fn list_custom_domains(
        &self,
        context: FlashProviderContext,
    ) -> Result<Value, FlashProviderError> {
        let signed = self.sign(&context, "flash.domains.list")?;
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/domains",
            context.service_instance_id
        ))?;
        let response = self
            .client
            .get(url)
            .bearer_auth(signed)
            .timeout(Duration::from_secs(2))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(response.json().await?)
    }

    pub async fn put_custom_domain(
        &self,
        context: FlashProviderContext,
        hostname: &str,
        binding_id: uuid::Uuid,
        verification: &str,
    ) -> Result<(), FlashProviderError> {
        let signed = self.sign(&context, "flash.domains.write")?;
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/domains",
            context.service_instance_id
        ))?;
        let response=self.client.post(url).bearer_auth(signed).json(&json!({"hostname":hostname,"binding_id":binding_id,"verification_value":verification})).timeout(Duration::from_secs(5)).send().await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(())
    }

    pub async fn delete_custom_domain(
        &self,
        context: FlashProviderContext,
        hostname: &str,
    ) -> Result<bool, FlashProviderError> {
        let signed = self.sign(&context, "flash.domains.write")?;
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/domains/{hostname}",
            context.service_instance_id
        ))?;
        let response = self
            .client
            .delete(url)
            .bearer_auth(signed)
            .timeout(Duration::from_secs(5))
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
            return Err(FlashProviderError::ProviderStatus(status.as_u16()));
        }
        Ok(status == reqwest::StatusCode::NO_CONTENT || status == reqwest::StatusCode::NOT_FOUND)
    }
    pub fn new(endpoint: Url, signer: ProviderSigner, client: Client) -> Self {
        Self {
            endpoint,
            signer,
            client,
        }
    }

    /// Transfer an OIDC credential to the namespace-scoped load balancer store.
    /// The response and provider errors never include the credential value.
    pub async fn write_load_balancer_secret(
        &self,
        context: FlashProviderContext,
        name: &str,
        value: Option<&str>,
    ) -> Result<(), FlashProviderError> {
        let signed = self.sign(&context, "flash.load-balancer.secret.write")?;
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/load-balancer/secrets/{}",
            context.service_instance_id, name
        ))?;
        let request = match value {
            Some(value) => self.client.put(url).json(&json!({"value":value})),
            None => self.client.delete(url),
        };
        let response = request
            .bearer_auth(signed)
            .timeout(Duration::from_secs(10))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(())
    }

    pub async fn list_containers(
        &self,
        context: FlashProviderContext,
    ) -> Result<FlashContainerList, FlashProviderError> {
        let signed = self.sign(&context, LIST_CONTAINERS_ACTION)?;
        let mut url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/containers",
            context.service_instance_id
        ))?;
        url.query_pairs_mut()
            .append_pair("generation", &context.generation.to_string());
        let response = self.client.get(url).bearer_auth(signed).send().await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(response.json().await?)
    }

    pub(crate) async fn get_logs(
        &self,
        context: FlashProviderContext,
        options: &FlashLogsQuery,
    ) -> Result<FlashLogs, FlashProviderError> {
        let signed = self.sign(&context, GET_LOGS_ACTION)?;
        let mut url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/logs",
            context.service_instance_id
        ))?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("generation", &context.generation.to_string());
            if let Some(pod) = options.pod.as_deref() {
                query.append_pair("pod", pod);
            }
            if options.previous {
                query.append_pair("previous", "true");
            }
            if let Some(tail_lines) = options.tail_lines {
                query.append_pair("tail_lines", &tail_lines.to_string());
            }
            if let Some(since_time) = options.since_time {
                query.append_pair(
                    "since_time",
                    &since_time.to_rfc3339_opts(SecondsFormat::Secs, true),
                );
            }
        }
        let mut response = self
            .client
            .get(url)
            .bearer_auth(signed)
            .timeout(Duration::from_secs(12))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_LOG_RESPONSE_BYTES.saturating_sub(body.len()) {
                return Err(FlashProviderError::InvalidLogs);
            }
            body.extend_from_slice(&chunk);
        }
        let logs: FlashLogs =
            serde_json::from_slice(&body).map_err(|_| FlashProviderError::InvalidLogs)?;
        if logs.pod != options.pod
            || logs.previous != options.previous
            || logs.items.len() > 4096
            || (options.pod.is_some() != logs.text.is_some())
        {
            return Err(FlashProviderError::InvalidLogs);
        }
        Ok(logs)
    }

    pub async fn list_gpu_catalog(&self) -> Result<Vec<GpuCatalogDevice>, FlashProviderError> {
        let signed = self.sign_administrative(GPU_CATALOG_ACTION)?;
        let url = self.endpoint.join("internal/v1/gpus")?;
        let mut response = self
            .client
            .get(url)
            .bearer_auth(signed)
            .timeout(GPU_CATALOG_BUDGET)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_GPU_CATALOG_BYTES.saturating_sub(body.len()) {
                return Err(FlashProviderError::InvalidGpuCatalog);
            }
            body.extend_from_slice(&chunk);
        }
        let catalog: FlashGpuCatalog =
            serde_json::from_slice(&body).map_err(|_| FlashProviderError::InvalidGpuCatalog)?;
        Ok(catalog.items)
    }

    pub async fn update_gpu_access(
        &self,
        management_id: &str,
        gpu_type: &str,
        display_name: &str,
        visibility: GpuVisibility,
        assigned_user_ids: &[uuid::Uuid],
    ) -> Result<(), FlashProviderError> {
        let signed = self.sign_administrative(GPU_ACCESS_UPDATE_ACTION)?;
        let url = self.endpoint.join("internal/v1/gpus/access")?;
        let response = self
            .client
            .put(url)
            .bearer_auth(signed)
            .timeout(GPU_CATALOG_BUDGET)
            .json(&FlashGpuAccessUpdate {
                management_id,
                gpu_type,
                display_name,
                visibility,
                assigned_user_ids,
            })
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        Ok(())
    }

    pub async fn list_usage(&self) -> Result<FlashUsageSnapshot, FlashProviderError> {
        let signed = self.sign_administrative(USAGE_LIST_ACTION)?;
        let url = self.endpoint.join("internal/v1/usage")?;
        let mut response = self
            .client
            .get(url)
            .bearer_auth(signed)
            .timeout(USAGE_LIST_BUDGET)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_USAGE_LIST_BYTES.saturating_sub(body.len()) {
                return Err(FlashProviderError::InvalidUsageSnapshot);
            }
            body.extend_from_slice(&chunk);
        }
        let snapshot: FlashUsageSnapshot =
            serde_json::from_slice(&body).map_err(|_| FlashProviderError::InvalidUsageSnapshot)?;
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub async fn get_status(
        &self,
        context: FlashProviderContext,
    ) -> Result<Value, FlashProviderError> {
        let signed = self.sign(&context, STATUS_ACTION)?;
        let mut url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}",
            context.service_instance_id
        ))?;
        url.query_pairs_mut()
            .append_pair("generation", &context.generation.to_string());
        let mut response = self
            .client
            .get(url)
            .bearer_auth(signed)
            .timeout(LIVE_STATUS_BUDGET)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_LIVE_STATUS_BYTES - body.len() {
                return Err(FlashProviderError::InvalidLiveStatus);
            }
            body.extend_from_slice(&chunk);
        }
        let status: Value =
            serde_json::from_slice(&body).map_err(|_| FlashProviderError::InvalidLiveStatus)?;
        if status.get("observed_generation").and_then(Value::as_i64) != Some(context.generation)
            || status
                .get("desired_replicas")
                .and_then(Value::as_u64)
                .is_none()
            || status
                .get("ready_replicas")
                .and_then(Value::as_u64)
                .is_none()
            || status.get("phase").and_then(Value::as_str).is_none()
            || status.get("endpoints").and_then(Value::as_array).is_none()
        {
            return Err(FlashProviderError::InvalidLiveStatus);
        }
        Ok(status)
    }

    pub async fn preflight(
        &self,
        context: FlashProviderContext,
        name: &str,
        spec: &Value,
        existing: bool,
    ) -> Result<FlashPlacementResult, FlashProviderError> {
        let url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/preflight",
            context.service_instance_id
        ))?;
        let mut response = self
            .client
            .post(url)
            .bearer_auth(self.sign(&context, "flash.placement.check")?)
            .json(&json!({"name": name, "spec": spec, "existing": existing}))
            .timeout(Duration::from_secs(20))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FlashProviderError::ProviderStatus(
                response.status().as_u16(),
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > 1024 - body.len() {
                return Err(FlashProviderError::InvalidPlacementResult);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| FlashProviderError::InvalidPlacementResult)
    }

    pub async fn connect_exec(
        &self,
        context: FlashProviderContext,
        pod: &str,
    ) -> Result<ProviderWebSocket, FlashProviderError> {
        self.connect_exec_path(context, pod, "exec", None).await
    }

    pub async fn connect_ssh_exec(
        &self,
        context: FlashProviderContext,
        pod: &str,
    ) -> Result<ProviderWebSocket, FlashProviderError> {
        self.connect_exec_path(context, pod, "ssh-exec", None).await
    }

    pub async fn connect_ssh_forward(
        &self,
        context: FlashProviderContext,
        pod: &str,
        port: u16,
    ) -> Result<ProviderWebSocket, FlashProviderError> {
        self.connect_exec_path(context, pod, "ssh-forward", Some(port))
            .await
    }

    async fn connect_exec_path(
        &self,
        context: FlashProviderContext,
        pod: &str,
        path: &str,
        port: Option<u16>,
    ) -> Result<ProviderWebSocket, FlashProviderError> {
        let signed = self.sign(&context, EXEC_ACTION)?;
        let mut url = self.endpoint.join(&format!(
            "internal/v1/service-instances/{}/{path}",
            context.service_instance_id
        ))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("generation", &context.generation.to_string())
                .append_pair("pod", pod);
            if let Some(port) = port {
                query.append_pair("port", &port.to_string());
            }
        }
        let websocket_scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            _ => return Err(FlashProviderError::InvalidEndpoint),
        };
        url.set_scheme(websocket_scheme)
            .map_err(|_| FlashProviderError::InvalidEndpoint)?;
        let mut request = url.as_str().into_client_request()?;
        request.headers_mut().insert(
            http::header::AUTHORIZATION,
            format!("Bearer {signed}").parse()?,
        );
        let (socket, _) = connect_async(request).await?;
        Ok(socket)
    }

    fn sign(
        &self,
        context: &FlashProviderContext,
        action: &str,
    ) -> Result<String, FlashProviderError> {
        Ok(self
            .signer
            .sign(ProviderContext {
                principal_id: context.principal_id,
                user_id: context.user_id,
                organization_id: context.organization_id,
                project_id: context.project_id,
                service_instance_id: context.service_instance_id,
                action: action.into(),
                generation: context.generation,
            })?
            .token)
    }

    fn sign_administrative(&self, action: &str) -> Result<String, FlashProviderError> {
        Ok(self
            .signer
            .sign(ProviderContext {
                principal_id: PrincipalId(uuid::Uuid::nil()),
                user_id: None,
                organization_id: OrganizationId(uuid::Uuid::nil()),
                project_id: ProjectId(uuid::Uuid::nil()),
                service_instance_id: ServiceInstanceId(uuid::Uuid::nil()),
                action: action.into(),
                generation: 1,
            })?
            .token)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FlashGpuCatalog {
    items: Vec<GpuCatalogDevice>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashUsageSnapshot {
    pub generated_at: i64,
    pub week_started_at: i64,
    pub items: Vec<FlashUsageItem>,
}

impl FlashUsageSnapshot {
    fn validate(&self) -> Result<(), FlashProviderError> {
        const WEEK_SECONDS: i64 = 7 * 24 * 60 * 60;
        if self.generated_at < self.week_started_at
            || self.generated_at >= self.week_started_at.saturating_add(WEEK_SECONDS)
        {
            return Err(FlashProviderError::InvalidUsageSnapshot);
        }
        let mut service_ids = HashSet::new();
        for item in &self.items {
            if !service_ids.insert(item.service_instance_id)
                || item.weekly_usage.week_started_at != self.week_started_at
                || item.weekly_usage.last_metered_at < self.week_started_at
                || item.weekly_usage.last_metered_at > self.generated_at.saturating_add(5)
            {
                return Err(FlashProviderError::InvalidUsageSnapshot);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashUsageItem {
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
    pub service_instance_id: ServiceInstanceId,
    pub display_name: String,
    pub active: bool,
    pub ready_replicas: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub gpu_count: u32,
    pub weekly_usage: FlashWeeklyUsage,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashWeeklyUsage {
    pub week_started_at: i64,
    pub cpu_millicore_seconds: u64,
    pub memory_mib_seconds: u64,
    pub gpu_seconds: u64,
    pub last_metered_at: i64,
    pub max_cpu_millicore_seconds: u64,
    pub max_memory_mib_seconds: u64,
    pub max_gpu_seconds: u64,
}

#[derive(Serialize)]
struct FlashGpuAccessUpdate<'a> {
    management_id: &'a str,
    gpu_type: &'a str,
    display_name: &'a str,
    visibility: GpuVisibility,
    assigned_user_ids: &'a [uuid::Uuid],
}

pub async fn refresh_autoscaled_status(
    provider: Option<&FlashProviderProxy>,
    principal_id: PrincipalId,
    instance: ServiceInstance,
) -> ServiceInstance {
    refresh_status_before(
        provider,
        principal_id,
        instance,
        Instant::now() + LIVE_STATUS_BUDGET,
    )
    .await
}

pub async fn refresh_autoscaled_statuses(
    provider: Option<&FlashProviderProxy>,
    principal_id: PrincipalId,
    instances: Vec<ServiceInstance>,
) -> Vec<ServiceInstance> {
    // One deadline includes queue time: a large/unavailable fleet cannot extend the request.
    let deadline = Instant::now() + LIVE_STATUS_BUDGET;
    stream::iter(instances)
        .map(|instance| refresh_status_before(provider, principal_id, instance, deadline))
        .buffered(LIVE_STATUS_CONCURRENCY)
        .collect()
        .await
}

async fn refresh_status_before(
    provider: Option<&FlashProviderProxy>,
    principal_id: PrincipalId,
    mut instance: ServiceInstance,
    deadline: Instant,
) -> ServiceInstance {
    let autoscaled = instance
        .spec
        .get("autoscaling")
        .is_some_and(Value::is_object);
    let oidc = instance.spec["exposure"]["authentication"].is_object();
    // A fixed-size OIDC service may wait for its client credentials before it
    // becomes ready. Expose the live callback URL during that setup as well.
    if instance.provider != "flash" || !(autoscaled || oidc) {
        return instance;
    }
    if !instance.status.is_object() {
        instance.status = json!({});
    }
    if !instance.status["status"].is_object() {
        instance.status["status"] = json!({});
    }
    let inner = instance.status["status"].as_object_mut();
    if let Some(inner) = inner {
        inner.insert("live_status_unavailable".into(), json!(true));
        inner.remove("desired_replicas");
        inner.remove("ready_replicas");
    }
    let Some(provider) = provider else {
        return instance;
    };
    if instance.state == ServiceState::Deleting || Instant::now() >= deadline {
        return instance;
    }
    let context = FlashProviderContext {
        principal_id,
        user_id: None,
        organization_id: instance.organization_id,
        project_id: instance.project_id,
        service_instance_id: instance.id,
        generation: instance.generation,
    };
    if let Ok(Ok(mut status)) = timeout_at(deadline, provider.get_status(context)).await {
        if let Some(status) = status.as_object_mut() {
            status.remove("live_status_unavailable");
        }
        // Response-only overlay: never reconcile or change persisted lifecycle/generation.
        instance.status["status"] = status;
    }
    instance
}

#[derive(Clone, Copy, Debug)]
pub struct FlashProviderContext {
    pub principal_id: PrincipalId,
    pub user_id: Option<heterocloud_domain::UserId>,
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
    pub service_instance_id: ServiceInstanceId,
    pub generation: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum FlashPlacementResult {
    Feasible,
    Blocked { reason: FlashPlacementBlock },
    Unavailable { reason: FlashPlacementUnavailable },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashPlacementBlock {
    InsufficientComputeCapacity,
    InsufficientPodCapacity,
    InsufficientDiskCapacity,
    InsufficientInodes,
    InsufficientReplicatedStorage,
    InsufficientTopologyCapacity,
    NoEligibleNode,
    ImageExceedsDiskBudget,
    ImageUnavailable,
    InvalidDiskLayout,
    InvalidDeployment,
    PersistentDiskCannotShrink,
    PersistentStorageUnavailable,
    GpuUnavailable,
}

impl FlashPlacementBlock {
    pub fn message(self) -> &'static str {
        match self {
            Self::InsufficientComputeCapacity => {
                "No eligible host has enough CPU or memory for the requested Flash deployment."
            }
            Self::InsufficientPodCapacity => {
                "The eligible Flash hosts have too few free container slots."
            }
            Self::InsufficientDiskCapacity => {
                "The eligible Flash hosts have too little disk space for the image and writable storage."
            }
            Self::InsufficientInodes => {
                "The eligible Flash hosts have too few free filesystem inodes."
            }
            Self::InsufficientReplicatedStorage => {
                "There is insufficient free storage for the required Flash disk replicas."
            }
            Self::InsufficientTopologyCapacity => {
                "The eligible Flash hosts cannot satisfy the configured replica spread."
            }
            Self::NoEligibleNode => "No host is eligible for the requested Flash deployment.",
            Self::ImageExceedsDiskBudget => "The Flash image exceeds the requested disk budget.",
            Self::ImageUnavailable => {
                "The Flash image could not be read. Check the image reference and registry access."
            }
            Self::InvalidDiskLayout => {
                "The Flash disk budget cannot fit the image, writable storage and retained persistent disk."
            }
            Self::InvalidDeployment => {
                "The requested update strategy is incompatible with this Flash workload."
            }
            Self::PersistentDiskCannotShrink => {
                "The existing Flash persistent disk cannot be shrunk."
            }
            Self::PersistentStorageUnavailable => {
                "Persistent disk storage is unavailable for this Flash workload."
            }
            Self::GpuUnavailable => {
                "No GPU of the requested type is currently available to this principal."
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashPlacementUnavailable {
    CapacityMetricsUnavailable,
    ImageCapacityUnknown,
    StorageReplicaPolicyUnavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FlashContainerList {
    pub items: Vec<FlashContainer>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FlashContainer {
    pub name: String,
    pub phase: String,
    pub ready: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FlashLogs {
    pub items: Vec<FlashContainer>,
    pub pod: Option<String>,
    pub previous: bool,
    pub text: Option<String>,
    pub truncated: bool,
}

pub async fn bridge_websockets(browser: WebSocket, provider: ProviderWebSocket) {
    let (mut browser_send, mut browser_receive) = browser.split();
    let (mut provider_send, mut provider_receive) = provider.split();
    loop {
        tokio::select! {
            message = browser_receive.next() => {
                let Some(Ok(message)) = message else {
                    let _result = provider_send.send(ProviderMessage::Close(None)).await;
                    break;
                };
                let outbound = match message {
                    BrowserMessage::Text(value) => ProviderMessage::Text(value.as_str().into()),
                    BrowserMessage::Binary(value) => ProviderMessage::Binary(value.to_vec().into()),
                    BrowserMessage::Ping(value) => ProviderMessage::Ping(value.to_vec().into()),
                    BrowserMessage::Pong(value) => ProviderMessage::Pong(value.to_vec().into()),
                    BrowserMessage::Close(_) => {
                        let _result = provider_send.send(ProviderMessage::Close(None)).await;
                        break;
                    }
                };
                if provider_send.send(outbound).await.is_err() {
                    break;
                }
            }
            message = provider_receive.next() => {
                let Some(Ok(message)) = message else {
                    let _result = browser_send.send(BrowserMessage::Close(None)).await;
                    break;
                };
                let outbound = match message {
                    ProviderMessage::Text(value) => BrowserMessage::Text(value.as_str().into()),
                    ProviderMessage::Binary(value) => BrowserMessage::Binary(value.to_vec().into()),
                    ProviderMessage::Ping(value) => BrowserMessage::Ping(value.to_vec().into()),
                    ProviderMessage::Pong(value) => BrowserMessage::Pong(value.to_vec().into()),
                    ProviderMessage::Close(_) => {
                        let _result = browser_send.send(BrowserMessage::Close(None)).await;
                        break;
                    }
                    ProviderMessage::Frame(_) => continue,
                };
                if browser_send.send(outbound).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FlashProviderError {
    #[error("Flash provider endpoint is invalid")]
    InvalidEndpoint,
    #[error("Flash provider returned HTTP {0}")]
    ProviderStatus(u16),
    #[error("Flash provider live status is malformed or has a different observed generation")]
    InvalidLiveStatus,
    #[error("Flash provider placement result is malformed or too large")]
    InvalidPlacementResult,
    #[error("Flash provider GPU catalog is malformed or too large")]
    InvalidGpuCatalog,
    #[error("Flash provider log response is malformed or too large")]
    InvalidLogs,
    #[error("Flash provider usage snapshot is malformed or too large")]
    InvalidUsageSnapshot,
    #[error(transparent)]
    Header(#[from] http::header::InvalidHeaderValue),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Provider(#[from] heterocloud_provider::ProviderError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, routing::any};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use chrono::Utc;
    use http::{HeaderMap, Method, StatusCode, Uri};
    use tokio::{net::TcpListener, task::JoinHandle};
    use uuid::Uuid;

    use super::*;

    const TEST_KEY: &[u8] = b"-----BEGIN PRIVATE KEY-----\n\
MC4CAQAwBQYDK2VwBCIEIG45L/crBYvUcHKXo1ZbNr3YBSD3wPhsGq7IKyuU2+ei\n\
-----END PRIVATE KEY-----\n";

    struct MockProvider {
        proxy: FlashProviderProxy,
        requests: Arc<Mutex<Vec<(Method, Uri, HeaderMap)>>>,
        peak: Arc<AtomicUsize>,
        task: JoinHandle<()>,
    }

    impl Drop for MockProvider {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn mock_provider(
        code: StatusCode,
        body: String,
        delay: Duration,
    ) -> Result<MockProvider, Box<dyn std::error::Error>> {
        let _installed = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(any({
            let requests = requests.clone();
            let peak = peak.clone();
            move |method: Method, uri: Uri, headers: HeaderMap| {
                let requests = requests.clone();
                let active = active.clone();
                let peak = peak.clone();
                let body = body.clone();
                async move {
                    if let Ok(mut requests) = requests.lock() {
                        requests.push((method, uri, headers));
                    }
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    (
                        code,
                        [(http::header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                }
            }
        }));
        let task = tokio::spawn(async move {
            let _result = axum::serve(listener, app).await;
        });
        Ok(MockProvider {
            proxy: FlashProviderProxy::new(
                endpoint,
                ProviderSigner::from_ed25519_pem(
                    "heterocloud",
                    "heterocloud-flash",
                    "test",
                    TEST_KEY,
                )?,
                Client::builder().no_proxy().build()?,
            ),
            requests,
            peak,
            task,
        })
    }

    fn service(id: u128) -> ServiceInstance {
        ServiceInstance {
            id: ServiceInstanceId(Uuid::from_u128(id)),
            organization_id: OrganizationId(Uuid::from_u128(2)),
            project_id: ProjectId(Uuid::from_u128(3)),
            provider: "flash".into(),
            name: "scaling".into(),
            generation: 7,
            state: ServiceState::Ready,
            spec: json!({"replicas": 1, "autoscaling": {"min_replicas": 1, "max_replicas": 8, "target_cpu_utilization_percent": 70}}),
            status: json!({"operation_id": "original", "status": {
                "phase": "ready", "observed_generation": 7,
                "desired_replicas": 1, "ready_replicas": 1,
                "endpoints": [{"hostname": "cached.example.test"}]
            }}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn live_status() -> Value {
        json!({"observed_generation": 7, "desired_replicas": 6, "ready_replicas": 4,
            "phase": "provisioning", "endpoints": [{"hostname": "live.example.test"}],
            "runtime_class": "gvisor", "message": "scaling"})
    }

    fn assert_stale(instance: &ServiceInstance, original: &ServiceInstance) {
        assert_eq!(instance.status["status"]["live_status_unavailable"], true);
        assert!(instance.status["status"].get("desired_replicas").is_none());
        assert!(instance.status["status"].get("ready_replicas").is_none());
        assert_eq!(
            instance.status["status"]["endpoints"],
            original.status["status"]["endpoints"]
        );
        assert_eq!(instance.state, original.state);
        assert_eq!(instance.generation, original.generation);
        assert_eq!(instance.spec, original.spec);
        assert_eq!(instance.updated_at, original.updated_at);
    }

    #[tokio::test]
    async fn live_status_uses_signed_get_and_only_overlays_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut status = live_status();
        status["live_status_unavailable"] = json!(true);
        let mock = mock_provider(StatusCode::OK, status.to_string(), Duration::ZERO).await?;
        let original = service(1);
        let principal = PrincipalId(Uuid::from_u128(4));
        let refreshed =
            refresh_autoscaled_status(Some(&mock.proxy), principal, original.clone()).await;
        assert_eq!(refreshed.status["status"], live_status());
        assert_eq!(refreshed.status["operation_id"], "original");
        let mut expected = serde_json::to_value(&original)?;
        expected["status"] = refreshed.status.clone();
        assert_eq!(serde_json::to_value(&refreshed)?, expected);
        let requests = mock.requests.lock().map_err(|_| "request lock poisoned")?;
        let (method, uri, headers) = requests.first().ok_or("missing request")?;
        assert_eq!(*method, Method::GET);
        assert_eq!(
            uri.path(),
            format!("/internal/v1/service-instances/{}", original.id)
        );
        assert_eq!(uri.query(), Some("generation=7"));
        let token = headers
            .get(http::header::AUTHORIZATION)
            .ok_or("missing authorization")?
            .to_str()?
            .strip_prefix("Bearer ")
            .ok_or("not bearer")?;
        let payload = token.split('.').nth(1).ok_or("missing JWT payload")?;
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
        assert_eq!(claims["action"], "flash.status.get");
        assert_eq!(claims["generation"], 7);
        assert_eq!(claims["sub"], principal.to_string());
        assert_eq!(
            claims["organization_id"],
            original.organization_id.to_string()
        );
        assert_eq!(claims["project_id"], original.project_id.to_string());
        assert_eq!(claims["service_instance_id"], original.id.to_string());
        assert_eq!(claims["aud"], "heterocloud-flash");
        Ok(())
    }

    #[tokio::test]
    async fn logs_use_scoped_action_and_reject_invalid_or_oversized_responses()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = service(1);
        let principal = PrincipalId(Uuid::from_u128(4));
        let context = super::FlashProviderContext {
            principal_id: principal,
            user_id: None,
            organization_id: original.organization_id,
            project_id: original.project_id,
            service_instance_id: original.id,
            generation: original.generation,
        };
        let body = json!({"items":[{"name":"flash-pod-1","phase":"Running","ready":true}],
            "pod":"flash-pod-1","previous":true,"text":"fixture log","truncated":false});
        let mock = mock_provider(StatusCode::OK, body.to_string(), Duration::ZERO).await?;
        let options = super::FlashLogsQuery {
            pod: Some("flash-pod-1".into()),
            previous: true,
            tail_lines: Some(25),
            since_time: Some("2026-12-01T21:00:00+09:00".parse()?),
        };
        let logs = mock.proxy.get_logs(context, &options).await?;
        assert_eq!(logs.text.as_deref(), Some("fixture log"));
        {
            let requests = mock.requests.lock().map_err(|_| "request lock poisoned")?;
            let (method, uri, headers) = requests.first().ok_or("missing request")?;
            assert_eq!(*method, Method::GET);
            assert_eq!(
                uri.path(),
                format!("/internal/v1/service-instances/{}/logs", original.id)
            );
            assert_eq!(
                uri.query(),
                Some(
                    "generation=7&pod=flash-pod-1&previous=true&tail_lines=25&since_time=2026-12-01T12%3A00%3A00Z"
                )
            );
            let token = headers
                .get(http::header::AUTHORIZATION)
                .ok_or("missing auth")?
                .to_str()?
                .strip_prefix("Bearer ")
                .ok_or("not bearer")?;
            let payload = token.split('.').nth(1).ok_or("missing JWT payload")?;
            let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
            assert_eq!(claims["action"], "flash.logs.get");
            assert_eq!(
                claims["organization_id"],
                original.organization_id.to_string()
            );
            assert_eq!(claims["project_id"], original.project_id.to_string());
            assert_eq!(claims["service_instance_id"], original.id.to_string());
        }

        let mismatch = mock_provider(StatusCode::OK, body.to_string(), Duration::ZERO).await?;
        assert!(matches!(
            mismatch
                .proxy
                .get_logs(
                    context,
                    &super::FlashLogsQuery {
                        pod: Some("foreign-pod".into()),
                        previous: true,
                        ..Default::default()
                    }
                )
                .await,
            Err(super::FlashProviderError::InvalidLogs)
        ));
        let large = mock_provider(
            StatusCode::OK,
            "x".repeat(super::MAX_LOG_RESPONSE_BYTES + 1),
            Duration::ZERO,
        )
        .await?;
        assert!(matches!(
            large.proxy.get_logs(context, &options).await,
            Err(super::FlashProviderError::InvalidLogs)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn fixed_oidc_service_exposes_callback_while_setup_is_pending()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut status = live_status();
        let callback = "https://service.example.test/_heterocloud/oidc/callback";
        status["oidc_callback_url"] = json!(callback);
        status["endpoints"] = json!([]);
        let mock = mock_provider(StatusCode::OK, status.to_string(), Duration::ZERO).await?;
        let mut original = service(1);
        original.state = ServiceState::Updating;
        original.spec = json!({"replicas":1,"exposure":{"endpoint_mode":"web","authentication":{"issuer_url":"https://id.example.test","client_id":"web","client_secret_ref":"credential"}}});
        original.status = json!({});
        let refreshed = refresh_autoscaled_status(
            Some(&mock.proxy),
            PrincipalId(Uuid::from_u128(4)),
            original.clone(),
        )
        .await;
        assert_eq!(refreshed.status["status"]["oidc_callback_url"], callback);
        assert_eq!(refreshed.status["status"]["phase"], "provisioning");
        assert_eq!(refreshed.state, original.state);
        assert_eq!(refreshed.generation, original.generation);
        assert_eq!(refreshed.spec, original.spec);
        assert_eq!(refreshed.updated_at, original.updated_at);
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_invalid_and_wrong_generation_statuses_are_stale_not_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = service(1);
        let mut old = live_status();
        old["observed_generation"] = json!(6);
        let mut future = live_status();
        future["observed_generation"] = json!(8);
        let mut missing = live_status();
        missing["ready_replicas"] = Value::Null;
        for (code, body) in [
            (StatusCode::SERVICE_UNAVAILABLE, live_status().to_string()),
            (StatusCode::FORBIDDEN, live_status().to_string()),
            (StatusCode::NOT_FOUND, live_status().to_string()),
            (StatusCode::OK, "not json".into()),
            (StatusCode::OK, old.to_string()),
            (StatusCode::OK, future.to_string()),
            (StatusCode::OK, missing.to_string()),
            (StatusCode::OK, " ".repeat(MAX_LIVE_STATUS_BYTES + 1)),
        ] {
            let mock = mock_provider(code, body, Duration::ZERO).await?;
            let refreshed = refresh_autoscaled_status(
                Some(&mock.proxy),
                PrincipalId(Uuid::nil()),
                original.clone(),
            )
            .await;
            assert_stale(&refreshed, &original);
        }
        let refreshed =
            refresh_autoscaled_status(None, PrincipalId(Uuid::nil()), original.clone()).await;
        assert_stale(&refreshed, &original);
        Ok(())
    }

    #[tokio::test]
    async fn fixed_services_are_unchanged_and_deleting_services_are_not_fetched()
    -> Result<(), Box<dyn std::error::Error>> {
        let mock = mock_provider(StatusCode::OK, live_status().to_string(), Duration::ZERO).await?;
        let mut fixed = service(1);
        fixed.spec = json!({"replicas": 1});
        let refreshed =
            refresh_autoscaled_status(Some(&mock.proxy), PrincipalId(Uuid::nil()), fixed.clone())
                .await;
        assert_eq!(
            serde_json::to_value(refreshed)?,
            serde_json::to_value(fixed)?
        );
        let mut deleting = service(2);
        deleting.state = ServiceState::Deleting;
        let refreshed = refresh_autoscaled_status(
            Some(&mock.proxy),
            PrincipalId(Uuid::nil()),
            deleting.clone(),
        )
        .await;
        assert_stale(&refreshed, &deleting);
        assert!(
            mock.requests
                .lock()
                .map_err(|_| "request lock poisoned")?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn list_refresh_is_concurrent_and_preserves_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let mock = mock_provider(
            StatusCode::OK,
            live_status().to_string(),
            Duration::from_millis(30),
        )
        .await?;
        let originals: Vec<_> = (1..=12).map(service).collect();
        let refreshed = refresh_autoscaled_statuses(
            Some(&mock.proxy),
            PrincipalId(Uuid::nil()),
            originals.clone(),
        )
        .await;
        assert_eq!(mock.peak.load(Ordering::SeqCst), LIVE_STATUS_CONCURRENCY);
        for (current, original) in refreshed.iter().zip(&originals) {
            assert_eq!(current.id, original.id);
            assert_eq!(current.status["status"], live_status());
        }
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_large_list_has_one_absolute_two_second_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let mock = mock_provider(
            StatusCode::OK,
            live_status().to_string(),
            Duration::from_secs(10),
        )
        .await?;
        let originals: Vec<_> = (1..=100).map(service).collect();
        let started = Instant::now();
        let refreshed = refresh_autoscaled_statuses(
            Some(&mock.proxy),
            PrincipalId(Uuid::nil()),
            originals.clone(),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(refreshed.len(), 100);
        assert_eq!(
            mock.requests
                .lock()
                .map_err(|_| "request lock poisoned")?
                .len(),
            LIVE_STATUS_CONCURRENCY
        );
        for (current, original) in refreshed.iter().zip(&originals) {
            assert_eq!(current.id, original.id);
            assert_stale(current, original);
        }
        Ok(())
    }

    #[test]
    fn container_list_contract_is_stable() -> Result<(), Box<dyn std::error::Error>> {
        let list: FlashContainerList = serde_json::from_value(serde_json::json!({
            "items": [{"name": "flash-a-1", "phase": "Running", "ready": true}]
        }))?;
        assert_eq!(
            list.items,
            vec![FlashContainer {
                name: "flash-a-1".into(),
                phase: "Running".into(),
                ready: true,
            }]
        );
        Ok(())
    }

    #[tokio::test]
    async fn usage_list_uses_scoped_admin_token_and_validates_week()
    -> Result<(), Box<dyn std::error::Error>> {
        let organization_id = Uuid::from_u128(2);
        let project_id = Uuid::from_u128(3);
        let service_instance_id = Uuid::from_u128(4);
        let body = json!({
            "generated_at": 345_720,
            "week_started_at": 345_600,
            "items": [{
                "organization_id": organization_id,
                "project_id": project_id,
                "service_instance_id": service_instance_id,
                "display_name": "worker",
                "active": true,
                "ready_replicas": 2,
                "cpu_millis": 500,
                "memory_mib": 512,
                "gpu_count": 0,
                "weekly_usage": {
                    "week_started_at": 345_600,
                    "cpu_millicore_seconds": 60_000,
                    "memory_mib_seconds": 61_440,
                    "gpu_seconds": 0,
                    "last_metered_at": 345_710,
                    "max_cpu_millicore_seconds": 3_245_760_000_u64,
                    "max_memory_mib_seconds": 2_836_280_317_u64,
                    "max_gpu_seconds": 40_320
                }
            }]
        });
        let mock = mock_provider(StatusCode::OK, body.to_string(), Duration::ZERO).await?;
        let snapshot = mock.proxy.list_usage().await?;
        assert_eq!(snapshot.items.len(), 1);
        assert_eq!(snapshot.items[0].weekly_usage.cpu_millicore_seconds, 60_000);
        let requests = mock.requests.lock().map_err(|_| "request lock poisoned")?;
        let (method, uri, headers) = requests.first().ok_or("missing request")?;
        assert_eq!(*method, Method::GET);
        assert_eq!(uri.path(), "/internal/v1/usage");
        let token = headers
            .get(http::header::AUTHORIZATION)
            .ok_or("missing authorization")?
            .to_str()?
            .strip_prefix("Bearer ")
            .ok_or("not bearer")?;
        let payload = token.split('.').nth(1).ok_or("missing JWT payload")?;
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
        assert_eq!(claims["action"], USAGE_LIST_ACTION);
        assert_eq!(claims["sub"], Uuid::nil().to_string());
        assert_eq!(claims["organization_id"], Uuid::nil().to_string());
        Ok(())
    }

    #[test]
    fn usage_snapshot_rejects_duplicates_and_mismatched_weeks()
    -> Result<(), Box<dyn std::error::Error>> {
        let item = FlashUsageItem {
            organization_id: OrganizationId(Uuid::from_u128(1)),
            project_id: ProjectId(Uuid::from_u128(2)),
            service_instance_id: ServiceInstanceId(Uuid::from_u128(3)),
            display_name: "worker".into(),
            active: true,
            ready_replicas: 1,
            cpu_millis: 500,
            memory_mib: 512,
            gpu_count: 0,
            weekly_usage: FlashWeeklyUsage {
                week_started_at: 345_600,
                cpu_millicore_seconds: 1,
                memory_mib_seconds: 1,
                gpu_seconds: 0,
                last_metered_at: 345_610,
                max_cpu_millicore_seconds: 10,
                max_memory_mib_seconds: 10,
                max_gpu_seconds: 10,
            },
        };
        let duplicate = FlashUsageSnapshot {
            generated_at: 345_620,
            week_started_at: 345_600,
            items: vec![item.clone(), item.clone()],
        };
        assert!(matches!(
            duplicate.validate(),
            Err(FlashProviderError::InvalidUsageSnapshot)
        ));
        let mut wrong_week = item;
        wrong_week.weekly_usage.week_started_at = 0;
        assert!(matches!(
            FlashUsageSnapshot {
                generated_at: 345_620,
                week_started_at: 345_600,
                items: vec![wrong_week],
            }
            .validate(),
            Err(FlashProviderError::InvalidUsageSnapshot)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn gpu_catalog_and_access_update_use_scoped_administrative_actions()
    -> Result<(), Box<dyn std::error::Error>> {
        let user_id = Uuid::from_u128(71);
        let mock = mock_provider(
            StatusCode::OK,
            json!({"items": [{
                "management_id": "example-node-5/GPU-a",
                "gpu_type": "nvidia-geforce-gtx-1080-ti",
                "display_name": "NVIDIA GeForce GTX 1080 Ti",
                "available": true,
                "visibility": "private",
                "assigned_user_ids": [user_id]
            }]})
            .to_string(),
            Duration::ZERO,
        )
        .await?;
        let catalog = mock.proxy.list_gpu_catalog().await?;
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].management_id, "example-node-5/GPU-a");
        assert_eq!(catalog[0].visibility, GpuVisibility::Private);
        assert!(catalog[0].available);
        assert_eq!(catalog[0].assigned_user_ids, vec![user_id]);
        assert_eq!(
            serde_json::to_value(FlashGpuAccessUpdate {
                management_id: "example-node-5/GPU-a",
                gpu_type: "nvidia-geforce-gtx-1080-ti",
                display_name: "NVIDIA GeForce GTX 1080 Ti",
                visibility: GpuVisibility::Private,
                assigned_user_ids: &[],
            })?,
            json!({
                "management_id": "example-node-5/GPU-a",
                "gpu_type": "nvidia-geforce-gtx-1080-ti",
                "display_name": "NVIDIA GeForce GTX 1080 Ti",
                "visibility": "private",
                "assigned_user_ids": []
            })
        );
        mock.proxy
            .update_gpu_access(
                "example-node-5/GPU-a",
                "nvidia-geforce-gtx-1080-ti",
                "NVIDIA GeForce GTX 1080 Ti",
                GpuVisibility::Private,
                &[],
            )
            .await?;

        let requests = mock.requests.lock().map_err(|_| "request lock poisoned")?;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, Method::GET);
        assert_eq!(requests[0].1.path(), "/internal/v1/gpus");
        assert_eq!(requests[1].0, Method::PUT);
        assert_eq!(requests[1].1.path(), "/internal/v1/gpus/access");
        for ((_, _, headers), expected_action) in requests
            .iter()
            .zip([GPU_CATALOG_ACTION, GPU_ACCESS_UPDATE_ACTION])
        {
            let token = headers
                .get(http::header::AUTHORIZATION)
                .ok_or("missing authorization")?
                .to_str()?
                .strip_prefix("Bearer ")
                .ok_or("not bearer")?;
            let payload = token.split('.').nth(1).ok_or("missing JWT payload")?;
            let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?;
            assert_eq!(claims["action"], expected_action);
            assert_eq!(claims["sub"], Uuid::nil().to_string());
            assert_eq!(claims["organization_id"], Uuid::nil().to_string());
            assert_eq!(claims["project_id"], Uuid::nil().to_string());
            assert_eq!(claims["service_instance_id"], Uuid::nil().to_string());
            assert_eq!(claims["generation"], 1);
            assert!(claims.get("user_id").is_none());
        }
        Ok(())
    }
}
