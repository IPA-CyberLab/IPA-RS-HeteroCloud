export type UserStatus = "active" | "suspended";

export interface CloudUser {
  id: string;
  email: string;
  display_name: string;
  status: UserStatus;
  created_at: string;
}

export interface Membership {
  organization_id: string;
  organization_slug: string;
  organization_name: string;
  principal_id: string;
  role: "owner" | "admin" | "member";
}

export interface Session {
  user: CloudUser;
  memberships: Membership[];
  csrf_token: string;
  owner_console: boolean;
  active_role?: {
    session_id: string;
    organization_id: string;
    account_number: string;
    account_name: string;
    principal_id: string;
    role_arn: string;
    session_name: string;
    expires_at: string;
    active: boolean;
  };
}

export interface CliDeviceAuthorization {
  user_code: string;
  organization: Membership;
  expires_at: string;
}

export interface FlowQuotaLimits {
  max_services: number;
  max_rooms_per_service: number;
  max_total_rooms: number;
  max_participants_per_service: number;
  max_rate_limit_requests_per_second: number;
  max_rate_limit_burst: number;
  max_developer_credentials_per_service: number;
}

export interface FlashQuotaLimits {
  max_services: number;
  max_replicas_per_service: number;
  max_cpu_millis_per_vm: number;
  max_memory_mib_per_vm: number;
  max_disk_gib_per_vm: number;
  max_total_replicas: number;
  max_total_cpu_millis: number;
  max_total_memory_mib: number;
  max_total_disk_gib: number;
  max_weekly_cpu_millicore_seconds: number;
  max_weekly_memory_mib_seconds: number;
  max_weekly_gpu_seconds: number;
}

export interface FlashRuntimeUsage {
  cpu_millicore_seconds: number;
  memory_mib_seconds: number;
  gpu_seconds: number;
}

export interface FlashCurrentAllocation {
  active_services: number;
  ready_replicas: number;
  cpu_millis: number;
  memory_mib: number;
  gpus: number;
}

export interface FlashWeeklyUsage extends FlashRuntimeUsage {
  week_started_at: number;
  last_metered_at: number;
  max_cpu_millicore_seconds: number;
  max_memory_mib_seconds: number;
  max_gpu_seconds: number;
}

export interface FlashUsageService {
  organization_id: string;
  project_id: string;
  service_instance_id: string;
  display_name: string;
  active: boolean;
  ready_replicas: number;
  cpu_millis: number;
  memory_mib: number;
  gpu_count: number;
  weekly_usage: FlashWeeklyUsage;
}

export interface FlashCostManagement {
  generated_at: number;
  week_started_at: number;
  week_ends_at: number;
  limits: FlashQuotaLimits;
  usage: FlashRuntimeUsage;
  current: FlashCurrentAllocation;
  services: FlashUsageService[];
  estimate?: FlashEstimate;
  can_manage_budget?: boolean;
}

export interface FlashRateCardInput {
  currency: string;
  cpu_microunits_per_vcpu_hour: number;
  memory_microunits_per_gib_hour: number;
  gpu_microunits_per_gpu_hour: number;
}

export interface FlashRateCard extends FlashRateCardInput {
  effective_week_start: number;
}

export interface FlashWeeklyBudgetInput {
  currency: string;
  amount_microunits: number;
  warning_percentage: number;
}

export interface FlashWeeklyBudget extends FlashWeeklyBudgetInput {
  organization_id: string;
}

export interface FlashEstimate {
  rate_card: FlashRateCard | null;
  budget: FlashWeeklyBudget | null;
  amount_microunits: number | null;
  warning_reached: boolean | null;
}

export interface OwnerFlashCostTenant {
  organization: Organization;
  limits: FlashQuotaLimits;
  usage: FlashRuntimeUsage;
  current: FlashCurrentAllocation;
  services: FlashUsageService[];
  estimate?: FlashEstimate;
}

export interface OwnerFlashCostManagement {
  generated_at: number;
  week_started_at: number;
  week_ends_at: number;
  usage: FlashRuntimeUsage;
  current: FlashCurrentAllocation;
  tenants: OwnerFlashCostTenant[];
}

export interface RegistryQuotaLimits {
  storage_gib: number;
  max_credentials: number;
}

export interface SyouyuQuotaLimits {
  max_buckets: number;
  max_bytes_per_bucket: number;
  max_objects_per_bucket: number;
  max_total_bytes: number;
  max_credentials_per_bucket: number;
  max_total_credentials: number;
}

export interface ResourceQuotaLimits {
  flow: FlowQuotaLimits;
  flash: FlashQuotaLimits;
  registry: RegistryQuotaLimits;
  syouyu: SyouyuQuotaLimits;
}

export interface ResourceQuotaUsage {
  flow_services: number;
  flow_max_rooms_per_service: number;
  flow_configured_rooms: number;
  flow_max_participants_per_service: number;
  flow_max_rate_limit_requests_per_second: number;
  flow_max_rate_limit_burst: number;
  flow_developer_credentials: number;
  flow_max_developer_credentials_per_service: number;
  flash_services: number;
  flash_max_replicas_per_service: number;
  flash_max_cpu_millis_per_vm: number;
  flash_max_memory_mib_per_vm: number;
  flash_max_disk_gib_per_vm: number;
  flash_replicas: number;
  flash_cpu_millis: number;
  flash_memory_mib: number;
  flash_disk_gib: number;
  registry_storage_bytes: number | null;
  registry_credentials: number;
  syouyu_buckets: number;
  syouyu_max_bytes_per_bucket: number;
  syouyu_max_objects_per_bucket: number;
  syouyu_configured_bytes: number;
  syouyu_storage_bytes: number | null;
  syouyu_credentials: number;
}

export interface ResourceQuotaTenant {
  organization: Organization;
  cloud_organization_id?: string;
  cloud_organization_name?: string;
  management_account_id?: string;
  override_limits: ResourceQuotaLimits | null;
  effective_limits: ResourceQuotaLimits;
  usage: ResourceQuotaUsage;
}

export interface OrganizationMemberQuota {
  user_id: string;
  principal_id: string;
  display_name: string;
  email: string;
  role: "owner" | "admin" | "member";
  override_limits: ResourceQuotaLimits | null;
  effective_limits: ResourceQuotaLimits;
  usage: Omit<ResourceQuotaUsage, "flow_developer_credentials" | "flow_max_developer_credentials_per_service" | "registry_credentials" | "syouyu_credentials"> & {
    flow_developer_credentials: null;
    flow_max_developer_credentials_per_service: null;
    registry_credentials: null;
    syouyu_credentials: null;
  };
}

export interface OrganizationQuotaOverview {
  organization: ResourceQuotaTenant | null;
  cloud_organization?: {
    id: string;
    name: string;
    management_account_number: string;
    effective_limits: ResourceQuotaLimits;
    service_quotas_enabled: boolean;
    flash_weekly_quotas_enabled: boolean;
    registry_credentials_enabled?: boolean;
  } | null;
  member: OrganizationMemberQuota;
  members: OrganizationMemberQuota[];
}

export interface IdentityCenterUser { id: string; email: string; display_name: string }
export interface IdentityCenterGroup { id: string; name: string; users: string[]; created_at: string }
export interface IdentityCenterPermissionSet {
  id: string; name: string; document: Record<string, unknown>; session_duration_seconds: number;
  created_at: string; updated_at: string;
}
export interface IdentityCenterAssignment {
  id: string; permission_set_id: string; permission_set_name: string; account_id: string;
  account_number: string; account_name: string; role_principal_id: string; role_arn: string;
  subject_type: "user" | "group"; subject_id: string; session_duration_seconds: number; created_at: string;
}

export interface UnassignedQuotaResource {
  id: string;
  name: string;
  provider: "flow" | "flash" | "syouyu" | "service_account";
}

export interface OwnerQuotaOverview {
  defaults: ResourceQuotaLimits;
  tenants: ResourceQuotaTenant[];
  organization_service_quotas_enabled?: boolean;
  organization_flash_weekly_quotas_enabled?: boolean;
  organization_registry_credentials_enabled?: boolean;
}

export interface UserExternalIdentity {
  issuer: string;
  subject: string;
  created_at: string;
}

export interface UserLoginEvent {
  id: number;
  user_id: string;
  source_ip: string | null;
  authentication_method: "local" | "oidc";
  occurred_at: string;
}

export interface OwnerAccount {
  user: CloudUser;
  has_local_password: boolean;
  external_identities: UserExternalIdentity[];
  memberships: Membership[];
  last_login: UserLoginEvent | null;
  login_count: number;
}

export type GpuAccess = "open" | "private";

/** GPU種類ごとの利用者向け集約。物理GPUの識別情報は含めない。 */
export interface FlashGpuType {
  gpu_type: string;
  display_name: string;
  access: GpuAccess;
  total: number;
  available: number;
}

export interface OwnerGpu {
  id: string;
  management_id: string;
  gpu_type: string;
  display_name: string;
  available: boolean;
  visibility: GpuAccess;
  assigned_user_ids: string[];
  created_at: string;
  updated_at: string;
}

export interface UpdateOwnerGpuAccessRequest {
  visibility: GpuAccess;
  assigned_user_ids: string[];
}

export interface RegistryCredential {
  id: string;
  name: string;
  username: string | null;
  status: "active";
  created_at: string;
}

export interface RegistryStatus {
  endpoint: string;
  project: string;
  image_prefix: string;
  storage_limit_bytes: number;
  storage_used_bytes: number;
  max_credentials: number;
  credentials: RegistryCredential[];
}

export interface RegistryImage {
  reference: string;
  repository: string;
  tag: string | null;
  digest: string;
  size_bytes: number;
  pushed_at: string | null;
}

export interface RegistryImageDeleteResult {
  storage_used_bytes: number;
}

export interface RegistryCredentialSecret {
  credential: RegistryCredential;
  username: string;
  password: string;
  login_host: string;
  login_command: string;
  image_prefix: string;
}

export interface LoginRequest {
  email: string;
  password: string;
}

export interface RegisterRequest {
  invitation_code: string;
  email: string;
  display_name: string;
  password: string;
}

export interface CollectionResponse<T> {
  items: T[];
}

export interface Organization {
  id: string;
  slug: string;
  name: string;
  created_at: string;
}

export interface CloudOrganization {
  id: string;
  name: string;
  management_account_id: string;
  management_account_number: string;
  root_id: string;
  current_account_id: string;
  current_account_number: string;
}

export interface CloudOrganizationTree {
  organization: CloudOrganization;
  units: { id: string; parent_id: string | null; name: string; created_at: string }[];
  accounts: { id: string; account_number: string; name: string; slug: string; parent_id: string; is_management_account: boolean; created_at: string }[];
}

export interface CloudServiceControlPolicy {
  id: string;
  name: string;
  document: PolicyDocument;
  is_managed: boolean;
  created_at: string;
}

export interface CloudServiceControlPolicies {
  enabled: boolean;
  policies: CloudServiceControlPolicy[];
  attachments: { target_type: "unit" | "account"; target_id: string; policy_id: string }[];
}

export interface Project {
  id: string;
  organization_id: string;
  slug: string;
  name: string;
  created_at: string;
}

export interface CreateProjectRequest {
  slug: string;
  name: string;
}

export type PrincipalKind = "user" | "service_account";

export interface Principal {
  id: string;
  organization_id: string;
  kind: PrincipalKind;
  name: string;
  user_id: string | null;
  enabled: boolean;
  created_at: string;
}

export interface CreateServiceAccountRequest {
  name: string;
}

export type PolicyEffect = "Allow" | "Deny";

export interface PolicyStatement {
  effect: PolicyEffect;
  sid?: string;
  actions: string[];
  not_actions?: string[];
  resources: string[];
  not_resources?: string[];
  conditions?: Record<string, Record<string, string[]>>;
}

export interface PolicyDocument {
  version: "2026-07-31";
  statements: PolicyStatement[];
}

export interface IamPolicy {
  id: string;
  organization_id: string;
  name: string;
  document: PolicyDocument;
  semantics_digest: string;
  created_at: string;
  updated_at: string;
}

export interface IamGroup {
  id: string;
  name: string;
  created_at: string;
  members: string[];
  policies: string[];
}

export interface IamRole {
  principal_id: string;
  organization_id: string;
  name: string;
  arn: string;
  trust_policy: Record<string, unknown>;
  max_session_seconds: number;
  managed_by_identity_center?: boolean;
  created_at: string;
}

export interface IamRoleCredentials {
  access_token: string;
  token_type: "Bearer";
  session_id: string;
  role_arn: string;
  account_id: string;
  principal_id: string;
  expires_at: string;
}

export interface IamRoleSessionInfo {
  id: string;
  source_arn: string;
  session_name: string;
  expires_at: string;
  revoked_at: string | null;
  created_at: string;
}

export interface CreatePolicyRequest {
  name: string;
  document: PolicyDocument | Record<string, unknown>;
}

export interface CreateBindingRequest {
  principal_id: string;
  policy_id: string;
}

export interface BindingResponse {
  id: string;
}

export interface CreateInvitationRequest {
  expires_in_hours: number;
}

export interface InvitationResponse {
  id: string;
  code: string;
  max_uses: number;
  expires_at: string;
}

export type ServiceState =
  | "provisioning"
  | "ready"
  | "updating"
  | "deleting"
  | "error";

export interface RealtimeServiceSpec {
  region: string;
  max_participants: number;
  max_rooms: number;
  rate_limit: {
    requests_per_second: number;
    burst: number;
  };
  metadata: Record<string, unknown>;
}

export interface RealtimeServiceEndpoints {
  api: string[];
  signaling: string[];
  livekit: string[];
  stun: string[];
  turn: string[];
}

export interface RealtimeService {
  id: string;
  organization_id: string;
  project_id: string;
  provider: "flow";
  name: string;
  generation: number;
  state: ServiceState;
  spec: RealtimeServiceSpec;
  status: Record<string, unknown>;
  created_at: string;
  updated_at: string;
}

export interface CreateRealtimeServiceRequest {
  project_id: string;
  name: string;
  spec: RealtimeServiceSpec;
}

export interface UpdateRealtimeServiceRequest {
  name?: string;
  spec?: RealtimeServiceSpec;
}

export type FlashPortProtocol = "tcp" | "udp";

export interface FlashPortInput {
  name: string;
  protocol: FlashPortProtocol;
  container_port: number;
}

export interface FlashPort extends FlashPortInput {
  service_port: number;
}

export interface FlashOidcAuthentication {
  issuer_url: string;
  client_id: string;
  client_secret_ref: string;
  scopes?: string[];
}

export interface FlashExposure {
  type: "internal" | "public";
  traffic_mode: "forwarded" | "direct";
  endpoint_mode?: "ip" | "load_balancer" | "web";
  authentication?: FlashOidcAuthentication | null;
  allowed_source_cidrs?: string[];
  denied_source_cidrs?: string[];
}

export type FlashEgressMode = "disabled" | "restricted" | "internet";

export interface FlashPeerRule {
  mode: "disabled" | "same_organization" | "selected" | "all";
  service_ids?: string[];
}

export interface FlashPublicPeers {
  ingress?: FlashPeerRule;
  egress?: FlashPeerRule;
}

export interface FlashEgress {
  mode: FlashEgressMode;
  allow_same_organization: boolean;
  allowed_destination_cidrs: string[];
  denied_destination_cidrs: string[];
}

export interface FlashAutoscaling {
  min_replicas: number;
  max_replicas: number;
  target_cpu_utilization_percent?: number;
  target_memory_utilization_percent?: number;
  idle_timeout_seconds?: number;
}

export interface FlashServiceSpec {
  deployment?: FlashDeploymentPolicy;
  task_role?: string | null;
  region: string;
  image: string;
  replicas: number;
  stopped?: boolean;
  ssh_enabled?: boolean;
  autoscaling?: FlashAutoscaling;
  cpu_millis: number;
  memory_mib: number;
  gpu_type?: string;
  ephemeral_storage_gib: number;
  rootfs_storage_gib?: number;
  persistent_storage_gib?: number;
  readonly restore_from_backup_id?: string;
  ports: FlashPort[];
  exposure: FlashExposure;
  egress?: FlashEgress;
  public_peers?: FlashPublicPeers;
  network?: FlashVpcAttachment;
  env: Record<string, string>;
  secret_env?: Record<string, string>;
  /** Existing services may still have this legacy field. */
  secret_files?: Record<string, string>;
  command: string[];
  args: string[];
  metadata: Record<string, unknown>;
}

export interface FlashServiceSpecInput extends Omit<FlashServiceSpec, "ports"> {
  ports: FlashPortInput[];
}

export interface FlashServiceEndpoint {
  name?: string;
  protocol?: FlashPortProtocol | Uppercase<FlashPortProtocol>;
  host?: string;
  address?: string;
  port?: number;
  url?: string;
}

export interface FlashServiceStatus {
  capacity_wait?: FlashCapacityWait;
  serving_replicas?: number;
  allocated_cpu_millis?: number;
  allocated_memory_mib?: number;
  allocated_gpu_count?: number;
  diagnostics?: FlashDiagnostic[];
  disk_usage?: { capacity_bytes: number; used_bytes: number; available_bytes: number; measured_at: string };
  [key: string]: unknown;
  operation_id?: string;
  status?: FlashServiceStatus;
  observed_generation?: number;
  ready_replicas?: number;
  desired_replicas?: number;
  stopped?: boolean;
  oidc_callback_url?: string;
  rootfs_storage_bytes?: number;
  persistent_storage_bytes?: number;
  persistent_storage_capacity_bytes?: number;
  storage_resize_pending?: boolean;
  available_replicas?: number;
  runtime_class?: string;
  message?: string;
  gpu_scheduling?: {
    phase:
      | "queued"
      | "reserved"
      | "running"
      | "retry"
      | "cancelled"
      | "released"
      | "rejected";
    gpu_type?: string;
    display_name?: string;
  };
  endpoints?: FlashServiceEndpoint[] | Record<string, unknown>;
  private_endpoints?: FlashServiceEndpoint[];
}

export interface FlashCapacityWait {
  id: string;
  generation: number;
  state: "waiting" | "starting" | "ready" | "cancelled" | "expired" | "rejected" | "superseded";
  reason: string | null;
  requested_at: string;
  expires_at: string;
}

export interface FlashService {
  id: string;
  organization_id: string;
  project_id: string;
  provider: "flash";
  name: string;
  generation: number;
  state: ServiceState;
  spec: FlashServiceSpec;
  status: FlashServiceStatus;
  created_at: string;
  updated_at: string;
}

export interface SyouyuBucketSpec {
  region: string;
  bucket_name: string;
  quota_bytes: number;
  quota_objects: number;
  metadata: Record<string, unknown>;
}

export interface SyouyuBucketStatus {
  [key: string]: unknown;
  phase?: "provisioning" | "ready" | "degraded" | "error" | "deleting";
  observed_generation?: number;
  operation_id?: string;
  endpoint?: string;
  bucket_id?: string;
  bucket_name?: string;
  bytes?: number;
  objects?: number;
  credentials?: number;
  message?: string;
}

export interface SyouyuBucket {
  id: string;
  organization_id: string;
  project_id: string;
  provider: "syouyu";
  name: string;
  generation: number;
  state: ServiceState;
  spec: SyouyuBucketSpec;
  status: SyouyuBucketStatus;
  created_at: string;
  updated_at: string;
}

export interface CreateSyouyuBucketRequest {
  project_id: string;
  name: string;
  spec: SyouyuBucketSpec;
}

export interface UpdateSyouyuBucketRequest {
  name: string;
  spec: SyouyuBucketSpec;
}

export type SyouyuPermission = "read" | "write";

export interface SyouyuCredential {
  id: string;
  service_instance_id: string;
  name: string;
  access_key_id: string;
  permissions: SyouyuPermission[];
  status: "active" | "revoked";
  created_at: string;
  revoked_at: string | null;
}

export interface CreateSyouyuCredentialRequest {
  name: string;
  permissions: SyouyuPermission[];
}

export interface SyouyuCredentialSecret {
  credential: SyouyuCredential;
  secret_access_key: string;
  endpoint: string;
  region: string;
  bucket: string;
}

export interface SyouyuUsage {
  quota_bytes: number;
  quota_objects: number;
  used_bytes: number;
  object_count: number;
  unfinished_upload_bytes: number;
  credential_count: number;
}

export interface FlashSshKey {
  id: string;
  organization_id: string;
  user_id: string;
  name: string;
  public_key: string;
  fingerprint: string;
  github_username: string | null;
  created_at: string;
}

export interface FlashSshKeyPreview {
  public_key: string;
  fingerprint: string;
}

export interface FlashContainer {
  name: string;
  phase: string;
  ready: boolean;
}

export interface FlashContainerList {
  items: FlashContainer[];
}

export interface FlashLogFilters {
  tail_lines?: number;
  since_time?: string;
}

export interface FlashLogs extends FlashContainerList {
  pod: string | null;
  previous: boolean;
  text: string | null;
  truncated: boolean;
}

export interface CreateFlashServiceRequest {
  project_id: string;
  name: string;
  spec: FlashServiceSpecInput;
}

export interface UpdateFlashServiceRequest {
  project_id?: string;
  name: string;
  spec: FlashServiceSpecInput;
}

export type FlashPlacementResult =
  | { status: "feasible" }
  | { status: "blocked" | "unavailable"; reason: string };

export interface RealtimeServiceMetrics {
  active_rooms: number;
  concurrent_connections: number;
  ingress_bytes: number;
  egress_bytes: number;
  transferred_bytes: number;
  measured_at: string;
  sfu_participants: number;
  p2p_connections: number;
  room_limit: number | null;
  endpoints: RealtimeServiceEndpoints;
}

export type RealtimeMetricsRange = "1h" | "6h" | "24h" | "7d" | "30d";

export interface RealtimeServiceMetricSample {
  sampled_at: string;
  active_rooms: number;
  concurrent_connections: number;
  ingress_bytes: number;
  egress_bytes: number;
  transferred_bytes: number;
}

export interface RealtimeServiceMetricHistory {
  range: RealtimeMetricsRange;
  step_seconds: number;
  samples: RealtimeServiceMetricSample[];
}

export interface CreateRealtimeAccessCredentialRequest {
  permissions: string[];
  expires_in_seconds?: number;
}

export interface RealtimeAccessCredential {
  context_id: string;
  organization_id: string;
  project_id: string;
  service_instance_id: string;
  principal_id: string;
  issued_at: string | number;
  expires_at: string | number;
  headers: Record<string, string>;
  endpoints: string[];
  rate_limit: {
    requests_per_second: number;
    burst: number;
  };
}

export interface RealtimeDeveloperCredential {
  id: string;
  name: string;
  prefix: string;
  permissions: string[];
  expires_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
  created_at: string;
}

export interface CreateRealtimeDeveloperCredentialRequest {
  name: string;
  expires_in_days: number;
  permissions: string[];
}

export interface RealtimeDeveloperCredentialSecret
  extends RealtimeDeveloperCredential {
  credential: string;
  mint_endpoint: string;
}

export interface RealtimeAccessContext {
  context_id: string;
  credential_id: string | null;
  principal_id: string;
  permissions: string[];
  issued_at: string;
  expires_at: string;
  revoked_at: string | null;
}

export type AuditDecision = "allow" | "deny" | "error";

export interface AuditEventFilters {
  start_time?: string;
  end_time?: string;
  action?: string;
  decision?: AuditDecision;
  principal_id?: string;
  resource?: string;
  cursor?: string;
}

export interface AuditEventPage extends CollectionResponse<AuditEvent> {
  next_cursor?: string | null;
}

export interface AuditEvent {
  id: number;
  occurred_at: string;
  organization_id: string | null;
  principal_id: string | null;
  user_id: string | null;
  request_id: string;
  source_ip: string | null;
  action: string;
  resource: string;
  decision: AuditDecision;
  reason: string;
  metadata: Record<string, unknown>;
}

export interface ErrorEnvelope {
  error: {
    code: string;
    message: string;
  };
}

export interface FlashVpcAttachment { vpc_id: string; security_groups: string[]; private_name?: string; }
export type VpcPeer = {type: "security_group"; name: string} | {type: "service"; service_id: string} | {type: "all"};
export interface VpcRule { description: string; source: VpcPeer; destination: VpcPeer; protocol: "tcp" | "udp"; port: number; end_port?: number; }
export interface VpcSpec { region: string; description: string; nat: {enabled: boolean}; security_groups: string[]; rules: VpcRule[]; }
export interface VpcReachabilityQuery {
  source_service_id: string;
  destination_service_id: string;
  protocol: "tcp" | "udp";
  port: number;
}

export interface VpcReachabilityResult {
  allowed: boolean;
  reason: "matching_rule" | "not_attached" | "port_not_declared" | "no_matching_rule";
  matched_rule_numbers: number[];
  vpc_generation: number;
  source_generation: number;
  destination_generation: number;
}

export interface VpcNetwork { id: string; organization_id: string; project_id: string; provider: "vpc"; name: string; generation: number; state: ServiceState; spec: VpcSpec; status: {observation?: string; status?: {phase?: string; dns_suffix?: string; nat_gateway_node?: string; message?: string}}; created_at: string; updated_at: string; }

export interface FlashDomain {
  id: string;
  hostname: string;
  phase: "queued" | "pending_dns" | "pending_certificate" | "pending_gateway" | "routing" | "ready" | "deleting" | "error";
  cname_target: string | null;
  verification: { type: "TXT"; name: string; value: string };
  oidc_callback_url: string;
  certificate_expires_at?: string | null;
  message?: string | null;
}
export interface FlashBackup {
  id: string;
  organization_id: string;
  project_id: string;
  service_instance_id: string;
  destination_id?: string | null;
  name: string;
  source_name: string;
  volume_size_bytes: number;
  phase: "pending" | "creating" | "ready" | "error" | "deleting";
  status: { message?: string | null; completed_at?: number | null; provider_unavailable?: boolean; last_verified_at?: string; restore_verification?: FlashRestoreVerification | null };
  delete_requested: boolean;
  created_at: string;
  updated_at: string;
}

export interface FlashLivenessCheck {
  port: number;
  path?: string;
  period_seconds?: number;
  timeout_seconds?: number;
  failure_threshold?: number;
}

export interface FlashDeploymentPolicy {
  strategy: "auto" | "rolling" | "recreate";
  stateless: boolean;
  deadline_seconds: number;
  auto_rollback: boolean;
  health_check?: { port: number; path?: string };
  liveness_check?: FlashLivenessCheck;
}
export interface FlashDiagnostic { code: string; severity: "info" | "warning" | "error"; message: string; resource?: string }
export interface FlashRevision { service_instance_id: string; generation: number; name: string; phase: "pending" | "ready" | "failed" | "rolled_back"; created_at: string; ready_at: string | null }
export interface FlashEvent extends FlashDiagnostic { id: string; service_instance_id: string; generation: number; created_at: string; last_observed_at: string; resolved_at: string | null; acknowledged_at: string | null }
export interface FlashBackupDestination { id: string; organization_id: string; name: string; endpoint: string; bucket: string; region: string; prefix: string; virtual_hosted: boolean; state: "pending" | "ready" | "error"; created_at: string; updated_at: string }
export interface FlashBackupDestinationInput { name: string; request_id: string; endpoint: string; bucket: string; region: string; prefix: string; virtual_hosted: boolean; access_key: string; secret_key: string }
export interface FlashBackupPolicyInput { enabled: boolean; interval_seconds: number; retention_count: number; verify_restore: boolean; destination_id?: string | null }
export interface FlashBackupPolicy extends FlashBackupPolicyInput { service_instance_id: string; next_run_at: string; last_run_at: string | null; last_error: string | null; last_backup_id: string | null }
export interface FlashRestoreVerification { phase: "queued" | "restoring" | "cleaning" | "passed" | "failed"; completed_at?: string | null; cleanup_verified?: boolean; sampled_files?: number; sampled_bytes?: number; sha256?: string }
