import type {
  AuditEventFilters, AuditEventPage, VpcNetwork, VpcSpec,
  BindingResponse,
  CliDeviceAuthorization,
  CollectionResponse,
  CreateBindingRequest,
  CreateFlashServiceRequest,
  CreateInvitationRequest,
  CreatePolicyRequest,
  CreateProjectRequest,
  CreateRealtimeAccessCredentialRequest,
  CreateRealtimeDeveloperCredentialRequest,
  CreateRealtimeServiceRequest,
  CreateServiceAccountRequest,
  CreateSyouyuBucketRequest,
  CreateSyouyuCredentialRequest,
  ErrorEnvelope,
  FlashCostManagement,
  FlashQuotaLimits,
  FlashGpuType,
  IdentityCenterAssignment,
  IdentityCenterGroup,
  IdentityCenterPermissionSet,
  IdentityCenterUser,
  FlashService,
  FlashPlacementResult,
  FlashContainerList,
  FlashLogFilters,
  FlashLogs,
  IamPolicy,
  InvitationResponse,
  LoginRequest,
  Organization,
  OrganizationMemberQuota,
  OrganizationQuotaOverview,
  UnassignedQuotaResource,
  OwnerAccount,
  OwnerGpu,
  OwnerFlashCostManagement,
  OwnerQuotaOverview,
  Principal,
  Project,
  RealtimeAccessCredential,
  RealtimeAccessContext,
  RealtimeDeveloperCredential,
  RealtimeDeveloperCredentialSecret,
  RealtimeService,
  RealtimeServiceMetricHistory,
  RealtimeServiceMetrics,
  RealtimeMetricsRange,
  RegisterRequest,
  ResourceQuotaLimits,
  RegistryCredentialSecret,
  RegistryImage,
  RegistryImageDeleteResult,
  RegistryStatus,
  Session,
  SyouyuBucket,
  SyouyuCredential,
  SyouyuCredentialSecret,
  SyouyuQuotaLimits,
  SyouyuUsage,
  UpdateSyouyuBucketRequest,
  UpdateOwnerGpuAccessRequest,
  UpdateRealtimeServiceRequest,
  UpdateFlashServiceRequest,
  UserLoginEvent,
} from "@/lib/api-types";

const API_BASE_URL = "/api/v1";
const CSRF_HEADER = "x-heterocloud-csrf";

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(
    message: string,
    {
      status = 0,
      code = "unknown_error",
    }: {
      status?: number;
      code?: string;
    } = {},
  ) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
  }
}

type RequestOptions = Omit<RequestInit, "body"> & {
  body?: unknown;
};

function queryString(params: Record<string, string | number | undefined>) {
  const search = new URLSearchParams();
  Object.entries(params).forEach(([key, value]) => {
    if (value !== undefined) search.set(key, String(value));
  });
  const query = search.toString();
  return query ? `?${query}` : "";
}

function organizationPath(organizationId: string, suffix: string): string {
  return `/organizations/${encodeURIComponent(organizationId)}/${suffix}`;
}

async function parseError(
  response: Response,
): Promise<ErrorEnvelope["error"] | null> {
  const contentType = response.headers.get("content-type") ?? "";
  if (
    !contentType.includes("application/json") &&
    !contentType.includes("+json")
  ) {
    return null;
  }

  try {
    const value = (await response.json()) as unknown;
    if (
      typeof value === "object" &&
      value !== null &&
      "error" in value &&
      typeof value.error === "object" &&
      value.error !== null &&
      "code" in value.error &&
      typeof value.error.code === "string" &&
      "message" in value.error &&
      typeof value.error.message === "string"
    ) {
      return {
        code: value.error.code,
        message: value.error.message,
      };
    }
    return null;
  } catch {
    return null;
  }
}

export class HeteroCloudApiClient {
  private csrfToken: string | null = null;

  constructor(
    private readonly baseUrl = API_BASE_URL,
    private readonly fetcher: typeof fetch = globalThis.fetch.bind(globalThis),
  ) {}

  private rememberSession(session: Session): Session {
    this.csrfToken = session.csrf_token;
    return session;
  }

  private async request<T>(path: string, options: RequestOptions = {}): Promise<T> {
    const requestOptions = options;
    const headers = new Headers(requestOptions.headers);
    headers.set("Accept", "application/json");
    headers.set("X-Requested-With", "XMLHttpRequest");

    const method = (requestOptions.method ?? "GET").toUpperCase();
    const mutation = !["GET", "HEAD", "OPTIONS"].includes(method);
    const publicAuthMutation =
      path === "/auth/login" || path === "/auth/register";
    if (mutation && !publicAuthMutation) {
      if (!this.csrfToken) {
        throw new ApiError("CSRFトークンがありません。再ログインしてください。", {
          code: "missing_csrf_token",
        });
      }
      headers.set(CSRF_HEADER, this.csrfToken);
    }

    let body: BodyInit | undefined;
    if (options.body !== undefined) {
      headers.set("Content-Type", "application/json");
      body = JSON.stringify(options.body);
    }

    let response: Response;
    try {
      response = await this.fetcher(`${this.baseUrl}${path}`, {
        ...requestOptions,
        headers,
        body,
        cache: requestOptions.cache ?? (method === "GET" ? "no-store" : "default"),
        credentials: "include",
        // The browser owns the Origin header and emits it for same-origin POSTs.
        mode: "same-origin",
      });
    } catch {
      throw new ApiError("APIに接続できませんでした。接続状態を確認してください。", {
        code: "network_error",
      });
    }

    if (!response.ok) {
      if (response.status === 401) this.csrfToken = null;
      const error = await parseError(response);
      throw new ApiError(
        error?.message ?? `APIがエラーを返しました (${response.status})`,
        {
          status: response.status,
          code: error?.code ?? "api_error",
        },
      );
    }

    if (response.status === 204) return undefined as T;

    const contentType = response.headers.get("content-type") ?? "";
    if (
      !contentType.includes("application/json") &&
      !contentType.includes("+json")
    ) {
      throw new ApiError("APIレスポンスの形式が正しくありません。", {
        status: response.status,
        code: "invalid_response",
      });
    }

    try {
      return (await response.json()) as T;
    } catch {
      throw new ApiError("APIレスポンスを読み取れませんでした。", {
        status: response.status,
        code: "invalid_response",
      });
    }
  }

  readonly auth = {
    session: async (signal?: AbortSignal) => {
      const session = await this.request<Session>("/auth/session", { signal });
      return this.rememberSession(session);
    },
    renameProfile: (name: string) =>
      this.request<void>("/auth/profile", { method: "PATCH", body: { name } }),
    login: async (input: LoginRequest) => {
      const session = await this.request<Session>("/auth/login", {
        method: "POST",
        body: input,
      });
      return this.rememberSession(session);
    },
    register: async (input: RegisterRequest) => {
      const session = await this.request<Session>("/auth/register", {
        method: "POST",
        body: input,
      });
      return this.rememberSession(session);
    },
    logout: async () => {
      await this.request<void>("/auth/logout", {
        method: "POST",
      });
      this.csrfToken = null;
    },
    exitRole: () => this.request<void>("/auth/role/exit", { method: "POST" }),
    cliDevice: {
      get: (userCode: string, signal?: AbortSignal) =>
        this.request<CliDeviceAuthorization>(
          `/auth/cli/device/${encodeURIComponent(userCode)}`,
          { signal },
        ),
      approve: (userCode: string) =>
        this.request<void>("/auth/cli/device/approve", {
          method: "POST",
          body: { user_code: userCode },
        }),
    },
  };

  readonly organizations = {
    list: (signal?: AbortSignal) =>
      this.request<CollectionResponse<Organization>>("/organizations", {
        signal,
      }),
    create: (input: { name: string; slug: string }) =>
      this.request<Organization>("/organizations", { method: "POST", body: input }),
    renameAccount: (accountId: string, name: string) =>
      this.request<Organization>(`/organizations/${encodeURIComponent(accountId)}`, { method: "PATCH", body: { name } }),
    join: (invitationCode: string) =>
      this.request<Organization>("/organizations/join", {
        method: "POST", body: { invitation_code: invitationCode },
      }),
    describeCloudOrganization: (accountId: string, signal?: AbortSignal) =>
      this.request<import("./api-types").CloudOrganization>(organizationPath(accountId, "organization"), { signal }),
    renameCloudOrganization: (accountId: string, name: string) =>
      this.request<void>(organizationPath(accountId, "organization"), { method: "PATCH", body: { name } }),
    tree: (accountId: string, signal?: AbortSignal) =>
      this.request<import("./api-types").CloudOrganizationTree>(organizationPath(accountId, "organization/tree"), { signal }),
    createUnit: (accountId: string, input: { name: string; parent_id: string }) =>
      this.request<void>(organizationPath(accountId, "organization/units"), { method: "POST", body: input }),
    renameUnit: (accountId: string, unitId: string, name: string) =>
      this.request<void>(organizationPath(accountId, `organization/units/${encodeURIComponent(unitId)}`), { method: "PATCH", body: { name } }),
    createMemberAccount: (accountId: string, input: { name: string; slug: string; parent_id: string }) =>
      this.request<Organization>(organizationPath(accountId, "organization/accounts"), { method: "POST", body: input }),
    renameMemberAccount: (accountId: string, memberId: string, name: string) =>
      this.request<void>(organizationPath(accountId, `organization/accounts/${encodeURIComponent(memberId)}`), { method: "PATCH", body: { name } }),
    moveMemberAccount: (accountId: string, memberId: string, parentId: string) =>
      this.request<void>(organizationPath(accountId, `organization/accounts/${encodeURIComponent(memberId)}/parent`), { method: "PUT", body: { parent_id: parentId } }),
    serviceControlPolicies: (accountId: string, signal?: AbortSignal) =>
      this.request<import("./api-types").CloudServiceControlPolicies>(organizationPath(accountId, "organization/policies"), { signal }),
    createServiceControlPolicy: (accountId: string, input: { name: string; document: Record<string, unknown> }) =>
      this.request<import("./api-types").CloudServiceControlPolicy>(organizationPath(accountId, "organization/policies"), { method: "POST", body: input }),
    changeServiceControlPolicyAttachment: (accountId: string, policyId: string, targetType: "unit" | "account", targetId: string, attach: boolean) =>
      this.request<void>(organizationPath(accountId, `organization/policies/${encodeURIComponent(policyId)}/targets/${targetType}/${encodeURIComponent(targetId)}`), { method: attach ? "PUT" : "DELETE" }),
    quotas: (organizationId: string, signal?: AbortSignal) =>
      this.request<OrganizationQuotaOverview>(organizationPath(organizationId, "quotas"), { signal }),
    unassignedQuotaResources: (organizationId: string, signal?: AbortSignal) =>
      this.request<CollectionResponse<UnassignedQuotaResource>>(organizationPath(organizationId, "quota-unassigned"), { signal }),
    assignQuotaResource: (organizationId: string, resource: UnassignedQuotaResource, userId: string) =>
      this.request<void>(organizationPath(organizationId, `quota-unassigned/${resource.provider === "service_account" ? "service-account" : "service"}/${encodeURIComponent(resource.id)}`), { method: "PUT", body: { user_id: userId } }),
    updateMemberQuota: (organizationId: string, userId: string, limits: ResourceQuotaLimits) =>
      this.request<ResourceQuotaLimits>(organizationPath(organizationId, `members/${encodeURIComponent(userId)}/quota`), { method: "PUT", body: limits }),
    clearMemberQuota: (organizationId: string, userId: string) =>
      this.request<ResourceQuotaLimits>(organizationPath(organizationId, `members/${encodeURIComponent(userId)}/quota`), { method: "DELETE" }),
    updateMemberRole: (organizationId: string, userId: string, role: "admin" | "member") =>
      this.request<void>(organizationPath(organizationId, `members/${encodeURIComponent(userId)}/role`), { method: "PUT", body: { role } }),
  };

  readonly owner = {
    accounts: {
      list: (signal?: AbortSignal) =>
        this.request<CollectionResponse<OwnerAccount>>("/owner/accounts", { signal }),
      logins: (userId: string, limit = 100, signal?: AbortSignal) =>
        this.request<CollectionResponse<UserLoginEvent>>(
          `/owner/accounts/${encodeURIComponent(userId)}/logins${queryString({ limit })}`,
          { signal },
        ),
    },
    quotas: {
      overview: (signal?: AbortSignal) =>
        this.request<OwnerQuotaOverview>("/owner/quotas", { signal }),
      members: (organizationId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<OrganizationMemberQuota>>(`/owner/quotas/organizations/${encodeURIComponent(organizationId)}/members`, { signal }),
      updateDefaults: (limits: ResourceQuotaLimits) =>
        this.request<ResourceQuotaLimits>("/owner/quotas/defaults", {
          method: "PUT",
          body: limits,
        }),
      updateOrganization: (organizationId: string, limits: ResourceQuotaLimits) =>
        this.request<ResourceQuotaLimits>(
          `/owner/quotas/organizations/${encodeURIComponent(organizationId)}`,
          { method: "PUT", body: limits },
        ),
      clearOrganization: (organizationId: string) =>
        this.request<ResourceQuotaLimits>(
          `/owner/quotas/organizations/${encodeURIComponent(organizationId)}`,
          { method: "DELETE" },
        ),
    },
    costManagement: (signal?: AbortSignal) =>
      this.request<OwnerFlashCostManagement>("/owner/cost-management", {
        signal,
      }),
    flashRateCards: {
      list: (signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashRateCard>>("/owner/flash/rate-cards", { signal }),
      schedule: (input: import("./api-types").FlashRateCardInput) => this.request<import("./api-types").FlashRateCard>("/owner/flash/rate-cards", { method: "PUT", body: input }),
    },
    gpus: {
      list: (signal?: AbortSignal) =>
        this.request<CollectionResponse<OwnerGpu>>("/owner/gpus", { signal }),
      update: (gpuId: string, input: UpdateOwnerGpuAccessRequest) =>
        this.request<OwnerGpu>(`/owner/gpus/${encodeURIComponent(gpuId)}`, {
          method: "PUT",
          body: input,
        }),
    },
  };

  readonly registry = {
    get: (organizationId: string, signal?: AbortSignal) =>
      this.request<RegistryStatus>(organizationPath(organizationId, "registry"), {
        signal,
      }),
    listImages: (organizationId: string, signal?: AbortSignal) =>
      this.request<CollectionResponse<RegistryImage>>(
        organizationPath(organizationId, "registry/images"),
        { signal },
      ),
    deleteImage: (organizationId: string, repository: string, digest: string) =>
      this.request<RegistryImageDeleteResult>(
        `${organizationPath(
          organizationId,
          `registry/images/${encodeURIComponent(digest)}`,
        )}${queryString({ repository })}`,
        { method: "DELETE" },
      ),
    createCredential: (organizationId: string, name: string) =>
      this.request<RegistryCredentialSecret>(
        organizationPath(organizationId, "registry/credentials"),
        { method: "POST", body: { name } },
      ),
    deleteCredential: (organizationId: string, credentialId: string) =>
      this.request<void>(
        organizationPath(
          organizationId,
          `registry/credentials/${encodeURIComponent(credentialId)}`,
        ),
        { method: "DELETE" },
      ),
  };

  readonly projects = {
    list: (organizationId: string, signal?: AbortSignal) =>
      this.request<CollectionResponse<Project>>(
        organizationPath(organizationId, "projects"),
        { signal },
      ),
    create: (organizationId: string, input: CreateProjectRequest) =>
      this.request<Project>(organizationPath(organizationId, "projects"), {
        method: "POST",
        body: input,
      }),
    rename: (organizationId: string, projectId: string, name: string) =>
      this.request<Project>(organizationPath(organizationId, `projects/${encodeURIComponent(projectId)}`), {
        method: "PATCH",
        body: { name },
      }),
  };

  readonly identityCenter = {
    users: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<IdentityCenterUser>>(organizationPath(account, "identity-center/users"), { signal }),
    groups: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<IdentityCenterGroup>>(organizationPath(account, "identity-center/groups"), { signal }),
    createGroup: (account: string, name: string) => this.request<IdentityCenterGroup>(organizationPath(account, "identity-center/groups"), { method: "POST", body: { name } }),
    deleteGroup: (account: string, group: string) => this.request<void>(organizationPath(account, `identity-center/groups/${encodeURIComponent(group)}`), { method: "DELETE" }),
    groupUser: (account: string, group: string, user: string, add: boolean) => this.request<void>(organizationPath(account, `identity-center/groups/${encodeURIComponent(group)}/users/${encodeURIComponent(user)}`), { method: add ? "PUT" : "DELETE" }),
    permissionSets: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<IdentityCenterPermissionSet>>(organizationPath(account, "identity-center/permission-sets"), { signal }),
    createPermissionSet: (account: string, body: { name: string; document: Record<string, unknown>; session_duration_seconds: number }) => this.request<IdentityCenterPermissionSet>(organizationPath(account, "identity-center/permission-sets"), { method: "POST", body }),
    updatePermissionSet: (account: string, id: string, body: { document: Record<string, unknown>; session_duration_seconds: number }) => this.request<IdentityCenterPermissionSet>(organizationPath(account, `identity-center/permission-sets/${encodeURIComponent(id)}`), { method: "PUT", body }),
    deletePermissionSet: (account: string, id: string) => this.request<void>(organizationPath(account, `identity-center/permission-sets/${encodeURIComponent(id)}`), { method: "DELETE" }),
    assignments: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<IdentityCenterAssignment>>(organizationPath(account, "identity-center/assignments"), { signal }),
    myAssignments: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<IdentityCenterAssignment>>(organizationPath(account, "identity-center/my-assignments"), { signal }),
    assign: (account: string, body: { permission_set_id: string; account_id: string; subject_type: "user" | "group"; subject_id: string }) => this.request<IdentityCenterAssignment>(organizationPath(account, "identity-center/assignments"), { method: "POST", body }),
    revoke: (account: string, id: string) => this.request<void>(organizationPath(account, `identity-center/assignments/${encodeURIComponent(id)}`), { method: "DELETE" }),
    switchConsole: (account: string, id: string) => this.request<{ switched: true }>(organizationPath(account, `identity-center/my-assignments/${encodeURIComponent(id)}/session`), { method: "POST", body: { switch_console: true } }),
  };

  readonly iam = {
    roles: {
      list: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").IamRole> & { enabled: boolean; browser_switch_enabled: boolean }>(organizationPath(account, "iam/roles"), { signal }),
      create: (account: string, input: { name: string; trust_policy: Record<string, unknown>; max_session_seconds: number }) => this.request<import("./api-types").IamRole>(organizationPath(account, "iam/roles"), { method: "POST", body: input }),
      delete: (account: string, role: string) => this.request<void>(organizationPath(account, `iam/roles/${encodeURIComponent(role)}`), { method: "DELETE" }),
      updateTrust: (account: string, role: string, trust: Record<string, unknown>) => this.request<void>(organizationPath(account, `iam/roles/${encodeURIComponent(role)}/trust`), { method: "PUT", body: { trust_policy: trust } }),
      sessions: (account: string, role: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").IamRoleSessionInfo>>(organizationPath(account, `iam/roles/${encodeURIComponent(role)}/sessions`), { signal }),
      revokeSession: (account: string, role: string, session: string) => this.request<void>(organizationPath(account, `iam/roles/${encodeURIComponent(role)}/sessions/${encodeURIComponent(session)}`), { method: "DELETE" }),
      assume: (account: string, input: { role_arn: string; session_name: string; duration_seconds: number; session_policy?: Record<string, unknown> }) => this.request<import("./api-types").IamRoleCredentials>(organizationPath(account, "sts/assume-role"), { method: "POST", body: input }),
      switchConsole: (account: string, input: { role_arn: string; session_name: string; duration_seconds: number; session_policy?: Record<string, unknown> }) => this.request<{ switched: true; role_arn: string; account_id: string; principal_id: string; session_id: string; expires_at: string }>(organizationPath(account, "sts/assume-role"), { method: "POST", body: { ...input, switch_console: true } }),
      caller: (account: string, signal?: AbortSignal) => this.request<{ account_id: string; arn: string; principal_id: string }>(organizationPath(account, "sts/caller-identity"), { signal }),
    },
    boundaries: {
      list: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<{ principal_id: string; policy_id: string }> & { enabled: boolean }>(organizationPath(account, "iam/permissions-boundaries"), { signal }),
      put: (account: string, principal: string, policy: string) => this.request<void>(organizationPath(account, `iam/principals/${encodeURIComponent(principal)}/permissions-boundary`), { method: "PUT", body: { policy_id: policy } }),
      delete: (account: string, principal: string) => this.request<void>(organizationPath(account, `iam/principals/${encodeURIComponent(principal)}/permissions-boundary`), { method: "DELETE" }),
    },
    groups: {
      list: (account: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").IamGroup> & { enabled: boolean }>(organizationPath(account, "iam/groups"), { signal }),
      create: (account: string, name: string) => this.request<{ id: string }>(organizationPath(account, "iam/groups"), { method: "POST", body: { name } }),
      delete: (account: string, group: string) => this.request<void>(organizationPath(account, `iam/groups/${encodeURIComponent(group)}`), { method: "DELETE" }),
      member: (account: string, group: string, user: string, add: boolean) => this.request<void>(organizationPath(account, `iam/groups/${encodeURIComponent(group)}/users/${encodeURIComponent(user)}`), { method: add ? "PUT" : "DELETE" }),
      policy: (account: string, group: string, policy: string, add: boolean) => this.request<void>(organizationPath(account, `iam/groups/${encodeURIComponent(group)}/policies/${encodeURIComponent(policy)}`), { method: add ? "PUT" : "DELETE" }),
    },
    principals: {
      setEnabled: (organizationId:string,principalId:string,enabled:boolean)=>this.request<void>(organizationPath(organizationId,`iam/principals/${encodeURIComponent(principalId)}`),{method:"PATCH",body:{enabled}}),
      renameUser: (organizationId: string, principalId: string, name: string) =>
        this.request<Principal>(organizationPath(organizationId, `iam/users/${encodeURIComponent(principalId)}`), { method: "PATCH", body: { name } }),
      list: (organizationId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<Principal>>(
          organizationPath(organizationId, "iam/principals"),
          { signal },
        ),
      createServiceAccount: (
        organizationId: string,
        input: CreateServiceAccountRequest,
      ) =>
        this.request<Principal>(
          organizationPath(organizationId, "iam/principals"),
          {
            method: "POST",
            body: input,
          },
        ),
    },
    policies: {
      list: (organizationId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<IamPolicy>>(
          organizationPath(organizationId, "iam/policies"),
          { signal },
        ),
      create: (organizationId: string, input: CreatePolicyRequest) =>
        this.request<IamPolicy>(
          organizationPath(organizationId, "iam/policies"),
          {
            method: "POST",
            body: input,
          },
        ),
    },
    bindings: {
      list: (organizationId:string,signal?:AbortSignal)=>this.request<CollectionResponse<{id:string;principal_id:string;policy_id:string}>>(organizationPath(organizationId,"iam/bindings"),{signal}),
      delete: (organizationId:string,id:string)=>this.request<void>(organizationPath(organizationId,`iam/bindings/${encodeURIComponent(id)}`),{method:"DELETE"}),
      create: (organizationId: string, input: CreateBindingRequest) =>
        this.request<BindingResponse>(
          organizationPath(organizationId, "iam/bindings"),
          {
            method: "POST",
            body: input,
          },
        ),
    },
  };

  readonly invitations = {
    create: (organizationId: string, input: CreateInvitationRequest) =>
      this.request<InvitationResponse>(
        organizationPath(organizationId, "invitations"),
        {
          method: "POST",
          body: input,
        },
      ),
  };

  readonly realtime = {
    services: {
      list: (
        organizationId: string,
        projectId?: string,
        signal?: AbortSignal,
      ) =>
        this.request<CollectionResponse<RealtimeService>>(
          `${organizationPath(organizationId, "realtime/services")}${queryString({
            project_id: projectId,
          })}`,
          { signal },
        ),
      create: (
        organizationId: string,
        input: CreateRealtimeServiceRequest,
      ) =>
        this.request<RealtimeService>(
          organizationPath(organizationId, "realtime/services"),
          {
            method: "POST",
            body: input,
          },
        ),
      get: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<RealtimeService>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}`,
          ),
          { signal },
        ),
      update: (
        organizationId: string,
        serviceId: string,
        input: UpdateRealtimeServiceRequest,
      ) =>
        this.request<RealtimeService>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}`,
          ),
          {
            method: "PATCH",
            body: input,
          },
        ),
      delete: (organizationId: string, serviceId: string) =>
        this.request<RealtimeService>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}`,
          ),
          { method: "DELETE" },
        ),
      issueAccessCredential: (
        organizationId: string,
        serviceId: string,
        input: CreateRealtimeAccessCredentialRequest,
      ) =>
        this.request<RealtimeAccessCredential>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/access-credentials`,
          ),
          {
            method: "POST",
            body: input,
          },
        ),
      listDeveloperCredentials: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<CollectionResponse<RealtimeDeveloperCredential>>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/developer-credentials`,
          ),
          { signal },
        ),
      createDeveloperCredential: (
        organizationId: string,
        serviceId: string,
        input: CreateRealtimeDeveloperCredentialRequest,
      ) =>
        this.request<RealtimeDeveloperCredentialSecret>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/developer-credentials`,
          ),
          { method: "POST", body: input },
        ),
      rotateDeveloperCredential: (
        organizationId: string,
        serviceId: string,
        credentialId: string,
      ) =>
        this.request<RealtimeDeveloperCredentialSecret>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/developer-credentials/${encodeURIComponent(credentialId)}/rotate`,
          ),
          { method: "POST", body: {} },
        ),
      revokeDeveloperCredential: (
        organizationId: string,
        serviceId: string,
        credentialId: string,
      ) =>
        this.request<void>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/developer-credentials/${encodeURIComponent(credentialId)}`,
          ),
          { method: "DELETE" },
        ),
      listAccessContexts: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<CollectionResponse<RealtimeAccessContext>>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/access-contexts?limit=100`,
          ),
          { signal },
        ),
      revokeAccessContext: (
        organizationId: string,
        serviceId: string,
        contextId: string,
      ) =>
        this.request<void>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/access-contexts/${encodeURIComponent(contextId)}`,
          ),
          { method: "DELETE" },
        ),
      metrics: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<RealtimeServiceMetrics>(
          organizationPath(
            organizationId,
            `realtime/services/${encodeURIComponent(serviceId)}/metrics`,
          ),
          { signal },
        ),
      metricsHistory: (
        organizationId: string,
        projectId: string,
        serviceId: string,
        range: RealtimeMetricsRange,
        signal?: AbortSignal,
      ) =>
        this.request<RealtimeServiceMetricHistory>(
          `${organizationPath(
            organizationId,
            `projects/${encodeURIComponent(projectId)}/realtime/services/${encodeURIComponent(serviceId)}/metrics/history`,
          )}${queryString({ range })}`,
          { signal },
        ),
    },
  };

  readonly vpc = {
    checkReachability: (org: string, id: string, query: import("./api-types").VpcReachabilityQuery) =>
      this.request<import("./api-types").VpcReachabilityResult>(
        organizationPath(org, `vpc/networks/${encodeURIComponent(id)}/reachability`) +
          queryString({ ...query }),
        { cache: "no-store" },
      ),
    list: (org: string, signal?: AbortSignal) => this.request<CollectionResponse<VpcNetwork>>(organizationPath(org,"vpc/networks"), {signal}),
    create: (org: string, input: {project_id: string; name: string; spec: VpcSpec}) => this.request<VpcNetwork>(organizationPath(org,"vpc/networks"), {method:"POST",body:input}),
    get: (org: string, id: string, signal?: AbortSignal) => this.request<VpcNetwork>(organizationPath(org,`vpc/networks/${encodeURIComponent(id)}`), {signal}),
    update: (org: string, id: string, input: {name: string; spec: VpcSpec}) => this.request<VpcNetwork>(organizationPath(org,`vpc/networks/${encodeURIComponent(id)}`), {method:"PUT",body:input}),
    delete: (org: string, id: string) => this.request<VpcNetwork>(organizationPath(org,`vpc/networks/${encodeURIComponent(id)}`), {method:"DELETE"}),
  };

  readonly flash = {
    sshKeys: {
      info: (org: string, signal?: AbortSignal) =>
        this.request<{enabled: boolean; host_key_fingerprint: string | null; tcp: {host: string; port: number} | null}>(organizationPath(org, "flash/ssh-info"), {signal}),
      list: (org: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<import("./api-types").FlashSshKey>>(organizationPath(org, "flash/ssh-keys"), { signal }),
      create: (org: string, input: {name: string; public_key: string; github_username?: string}) =>
        this.request<import("./api-types").FlashSshKey>(organizationPath(org, "flash/ssh-keys"), {method: "POST", body: input}),
      previewGithub: (org: string, username: string) =>
        this.request<{username: string; items: import("./api-types").FlashSshKeyPreview[]}>(organizationPath(org, "flash/ssh-keys/github-preview"), {method: "POST", body: {username}}),
      delete: (org: string, id: string) =>
        this.request<void>(organizationPath(org, `flash/ssh-keys/${encodeURIComponent(id)}`), {method: "DELETE"}),
      forService: (org: string, service: string, signal?: AbortSignal) =>
        this.request<{key_ids: string[]}>(organizationPath(org, `flash/services/${encodeURIComponent(service)}/ssh-keys`), {signal}),
      setForService: (org: string, service: string, key: string, enabled: boolean) =>
        this.request<{key_ids: string[]}>(organizationPath(org, `flash/services/${encodeURIComponent(service)}/ssh-keys/${encodeURIComponent(key)}`), {method: enabled ? "PUT" : "DELETE"}),
    },
    operations: {
      alerts: (org:string, signal?:AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashEvent>>(organizationPath(org,"flash/events"),{signal}),
      ownerAlerts: (signal?:AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashEvent>>("/owner/flash/events",{signal}),
      revisions: (org: string, id: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashRevision>>(organizationPath(org, "flash/services/"+encodeURIComponent(id)+"/revisions"), { signal }),
      events: (org: string, id: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashEvent>>(organizationPath(org, "flash/services/"+encodeURIComponent(id)+"/events"), { signal }),
      rollback: (org: string, id: string, generation: number, expectedGeneration: number) => this.request<FlashService>(organizationPath(org, "flash/services/"+encodeURIComponent(id)+"/rollback"), { method: "POST", body: { generation, expected_generation: expectedGeneration } }),
      backupPolicy: (org: string, id: string, signal?: AbortSignal) => this.request<import("./api-types").FlashBackupPolicy | null>(organizationPath(org, "flash/services/"+encodeURIComponent(id)+"/backup-policy"), { signal }),
      putBackupPolicy: (org: string, id: string, input: import("./api-types").FlashBackupPolicyInput) => this.request<import("./api-types").FlashBackupPolicy>(organizationPath(org, "flash/services/"+encodeURIComponent(id)+"/backup-policy"), { method: "PUT", body: input }),
    },
    backups: {
      verify: (organizationId: string, backupId: string) => this.request<{verification_requested: boolean}>(organizationPath(organizationId, "flash/backups/"+encodeURIComponent(backupId)+"/verify"), { method: "POST" }),
      list: (organizationId: string, serviceId?: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<import("./api-types").FlashBackup>>(organizationPath(organizationId, "flash/backups") + (serviceId ? `?service_instance_id=${encodeURIComponent(serviceId)}` : ""), { signal }),
      create: (organizationId: string, serviceId: string, name: string, requestId: string, destinationId?: string | null) =>
        this.request<import("./api-types").FlashBackup>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/backups`), { method: "POST", body: { name, request_id: requestId, ...(destinationId ? {destination_id: destinationId} : {}) } }),
      get: (organizationId: string, backupId: string, signal?: AbortSignal) =>
        this.request<import("./api-types").FlashBackup>(organizationPath(organizationId, `flash/backups/${encodeURIComponent(backupId)}`), { signal }),
      delete: (organizationId: string, backupId: string) =>
        this.request<import("./api-types").FlashBackup>(organizationPath(organizationId, `flash/backups/${encodeURIComponent(backupId)}`), { method: "DELETE" }),
      restore: (organizationId: string, backupId: string, input: { project_id: string; name: string; request_id: string }) =>
        this.request<FlashService>(organizationPath(organizationId, `flash/backups/${encodeURIComponent(backupId)}/restore`), { method: "POST", body: input }),
    },
    backupDestinations: {
      list: (organizationId: string, signal?: AbortSignal) => this.request<CollectionResponse<import("./api-types").FlashBackupDestination>>(organizationPath(organizationId, "flash/backup-destinations"), { signal }),
      create: (organizationId: string, input: import("./api-types").FlashBackupDestinationInput) => this.request<import("./api-types").FlashBackupDestination>(organizationPath(organizationId, "flash/backup-destinations"), { method: "POST", body: input }),
      rotate: (organizationId: string, id: string, input: { access_key: string; secret_key: string }) => this.request<import("./api-types").FlashBackupDestination>(organizationPath(organizationId, `flash/backup-destinations/${encodeURIComponent(id)}/credentials`), { method: "PUT", body: input }),
    },
    gpuTypes: (signal?: AbortSignal) =>
      this.request<CollectionResponse<FlashGpuType>>("/flash/gpu-types", {
        signal,
      }),
    quota: (organizationId: string, signal?: AbortSignal) =>
      this.request<FlashQuotaLimits>(
        organizationPath(organizationId, "flash/quota"),
        { signal },
      ),
    usage: (organizationId: string, signal?: AbortSignal) =>
      this.request<FlashCostManagement>(
        organizationPath(organizationId, "flash/usage"),
        { signal },
      ),
    weeklyBudget: {
      set: (organizationId: string, input: import("./api-types").FlashWeeklyBudgetInput) =>
        this.request<import("./api-types").FlashWeeklyBudget>(organizationPath(organizationId, "flash/weekly-budget"), { method: "PUT", body: input }),
      remove: (organizationId: string) =>
        this.request<void>(organizationPath(organizationId, "flash/weekly-budget"), { method: "DELETE" }),
    },
    services: {
      list: (organizationId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<FlashService>>(
          organizationPath(organizationId, "flash/services"),
          { signal },
        ),
      create: (organizationId: string, input: CreateFlashServiceRequest, waitSeconds?: number) =>
        this.request<FlashService>(
          organizationPath(organizationId, `flash/services${waitSeconds === undefined ? "" : `?wait_for_capacity_seconds=${waitSeconds}`}`),
          {
            method: "POST",
            body: input,
          },
        ),
      preflightCreate: (organizationId: string, input: CreateFlashServiceRequest) =>
        this.request<FlashPlacementResult>(organizationPath(organizationId, "flash/services/preflight"), {
          method: "POST", body: input,
        }),
      preflight: (organizationId: string, serviceId: string, input?: UpdateFlashServiceRequest) =>
        this.request<FlashPlacementResult>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/preflight`), {
          method: "POST", body: input,
        }),
      get: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<FlashService>(
          organizationPath(
            organizationId,
            `flash/services/${encodeURIComponent(serviceId)}`,
          ),
          { signal },
        ),
      update: (
        organizationId: string,
        serviceId: string,
        input: UpdateFlashServiceRequest,
      ) =>
        this.request<FlashService>(
          organizationPath(
            organizationId,
            `flash/services/${encodeURIComponent(serviceId)}`,
          ),
          {
            method: "PUT",
            body: input,
          },
        ),
      delete: (organizationId: string, serviceId: string) =>
        this.request<FlashService>(
          organizationPath(
            organizationId,
            `flash/services/${encodeURIComponent(serviceId)}`,
          ),
          { method: "DELETE" },
        ),
      stop: (organizationId: string, serviceId: string) =>
        this.request<FlashService>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/stop`), { method: "POST" }),
      start: (organizationId: string, serviceId: string, waitSeconds?: number) =>
        this.request<FlashService>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/start${waitSeconds === undefined ? "" : `?wait_for_capacity_seconds=${waitSeconds}`}`),
          { method: "POST" },
        ),
      cancelStart: (organizationId: string, serviceId: string, requestId: string) =>
        this.request<FlashService>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}`),
          { method: "PUT", body: { cancel_capacity_wait_id: requestId } },
        ),
      listDomains: (organizationId: string, serviceId: string, signal?: AbortSignal) =>
        this.request<{ items: import("./api-types").FlashDomain[]; provider_unavailable: boolean }>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/domains`), { signal }),
      addDomain: (organizationId: string, serviceId: string, hostname: string) =>
        this.request<import("./api-types").FlashDomain>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/domains`), { method: "POST", body: { hostname } }),
      deleteDomain: (organizationId: string, serviceId: string, domainId: string) =>
        this.request(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/domains/${encodeURIComponent(domainId)}`), { method: "DELETE" }),
      listSecrets: (organizationId: string, serviceId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<string>>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/secrets`),
          { signal },
        ),
      putSecret: (organizationId: string, serviceId: string, name: string, value: string) =>
        this.request<void>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/secrets/${encodeURIComponent(name)}`),
          { method: "PUT", body: { value } },
        ),
      putLoadBalancerSecret: (organizationId: string, serviceId: string, name: string, value: string) =>
        this.request<void>(organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/load-balancer/secrets/${encodeURIComponent(name)}`),
          { method: "PUT", body: { value } }),
      deleteSecret: (organizationId: string, serviceId: string, name: string) =>
        this.request<void>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/secrets/${encodeURIComponent(name)}`),
          { method: "DELETE" },
        ),
      listContainers: (
        organizationId: string,
        serviceId: string,
        signal?: AbortSignal,
      ) =>
        this.request<FlashContainerList>(
          organizationPath(
            organizationId,
            `flash/services/${encodeURIComponent(serviceId)}/containers`,
          ),
          { signal },
        ),
      getLogs: (
        organizationId: string, serviceId: string, pod?: string, previous?: boolean,
        signal?: AbortSignal, filters?: FlashLogFilters,
      ) =>
        this.request<FlashLogs>(
          organizationPath(organizationId, `flash/services/${encodeURIComponent(serviceId)}/logs`) +
            queryString({ pod, previous: previous ? "true" : undefined, ...filters }),
          { signal, cache: "no-store" },
        ),
      execWebSocketUrl: (
        organizationId: string,
        serviceId: string,
        pod: string,
      ) => {
        const path = organizationPath(
          organizationId,
          `flash/services/${encodeURIComponent(serviceId)}/exec`,
        );
        const url = new URL(`${this.baseUrl}${path}`, window.location.href);
        url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
        url.searchParams.set("pod", pod);
        return url.toString();
      },
    },
  };

  readonly syouyu = {
    quota: (organizationId: string, signal?: AbortSignal) =>
      this.request<SyouyuQuotaLimits>(
        organizationPath(organizationId, "syouyu/quota"),
        { signal },
      ),
    buckets: {
      list: (organizationId: string, signal?: AbortSignal) =>
        this.request<CollectionResponse<SyouyuBucket>>(
          organizationPath(organizationId, "syouyu/buckets"),
          { signal },
        ),
      create: (organizationId: string, input: CreateSyouyuBucketRequest) =>
        this.request<SyouyuBucket>(
          organizationPath(organizationId, "syouyu/buckets"),
          { method: "POST", body: input },
        ),
      get: (organizationId: string, bucketId: string, signal?: AbortSignal) =>
        this.request<SyouyuBucket>(
          organizationPath(
            organizationId,
            `syouyu/buckets/${encodeURIComponent(bucketId)}`,
          ),
          { signal },
        ),
      update: (
        organizationId: string,
        bucketId: string,
        input: UpdateSyouyuBucketRequest,
      ) =>
        this.request<SyouyuBucket>(
          organizationPath(
            organizationId,
            `syouyu/buckets/${encodeURIComponent(bucketId)}`,
          ),
          { method: "PUT", body: input },
        ),
      delete: (organizationId: string, bucketId: string) =>
        this.request<SyouyuBucket>(
          organizationPath(
            organizationId,
            `syouyu/buckets/${encodeURIComponent(bucketId)}`,
          ),
          { method: "DELETE" },
        ),
      usage: (
        organizationId: string,
        bucketId: string,
        signal?: AbortSignal,
      ) =>
        this.request<SyouyuUsage>(
          organizationPath(
            organizationId,
            `syouyu/buckets/${encodeURIComponent(bucketId)}/usage`,
          ),
          { signal },
        ),
      credentials: {
        list: (
          organizationId: string,
          bucketId: string,
          signal?: AbortSignal,
        ) =>
          this.request<CollectionResponse<SyouyuCredential>>(
            organizationPath(
              organizationId,
              `syouyu/buckets/${encodeURIComponent(bucketId)}/credentials`,
            ),
            { signal },
          ),
        create: (
          organizationId: string,
          bucketId: string,
          input: CreateSyouyuCredentialRequest,
          idempotencyKey: string,
        ) =>
          this.request<SyouyuCredentialSecret>(
            organizationPath(
              organizationId,
              `syouyu/buckets/${encodeURIComponent(bucketId)}/credentials`,
            ),
            {
              method: "POST",
              body: input,
              headers: { "Idempotency-Key": idempotencyKey },
            },
          ),
        revoke: (
          organizationId: string,
          bucketId: string,
          credentialId: string,
          idempotencyKey: string,
        ) =>
          this.request<void>(
            organizationPath(
              organizationId,
              `syouyu/buckets/${encodeURIComponent(bucketId)}/credentials/${encodeURIComponent(credentialId)}`,
            ),
            {
              method: "DELETE",
              headers: { "Idempotency-Key": idempotencyKey },
            },
          ),
      },
    },
  };

  readonly auditEvents = {
    list: (
      organizationId: string,
      limit = 500,
      signal?: AbortSignal,
      filters?: AuditEventFilters,
    ) =>
      this.request<AuditEventPage>(
        `${organizationPath(organizationId, "audit-events")}${queryString({
          limit,
          ...filters,
        })}`,
        { signal },
      ),
  };
}

export const api = new HeteroCloudApiClient();

export function getApiErrorMessage(error: unknown): string {
  if (error instanceof ApiError) return error.message;
  return "予期しないエラーが発生しました。";
}
