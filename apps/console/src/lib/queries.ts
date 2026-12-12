import { queryOptions } from "@tanstack/react-query";
import { api } from "@/lib/api-client";
import type { AuditEventFilters, RealtimeMetricsRange } from "@/lib/api-types";

export const organizationsQueryOptions = queryOptions({
  queryKey: ["organizations"],
  queryFn: ({ signal }) => api.organizations.list(signal),
});

export function projectsQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "projects"],
    queryFn: ({ signal }) => api.projects.list(organizationId, signal),
  });
}

export function iamPrincipalsQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "iam", "principals"],
    queryFn: ({ signal }) => api.iam.principals.list(organizationId, signal),
  });
}

export function iamPoliciesQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "iam", "policies"],
    queryFn: ({ signal }) => api.iam.policies.list(organizationId, signal),
  });
}

export function realtimeServicesQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "realtime", "services"],
    queryFn: ({ signal }) =>
      api.realtime.services.list(organizationId, undefined, signal),
  });
}

export function realtimeServiceQueryOptions(
  organizationId: string,
  serviceId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "realtime",
      "services",
      serviceId,
    ],
    queryFn: ({ signal }) =>
      api.realtime.services.get(organizationId, serviceId, signal),
  });
}

export function realtimeServiceMetricsQueryOptions(
  organizationId: string,
  serviceId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "realtime",
      "services",
      serviceId,
      "metrics",
    ],
    queryFn: ({ signal }) =>
      api.realtime.services.metrics(organizationId, serviceId, signal),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

export function realtimeServiceMetricHistoryQueryOptions(
  organizationId: string,
  projectId: string,
  serviceId: string,
  range: RealtimeMetricsRange,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "projects",
      projectId,
      "realtime",
      "services",
      serviceId,
      "metrics",
      "history",
      range,
    ],
    queryFn: ({ signal }) =>
      api.realtime.services.metricsHistory(
        organizationId,
        projectId,
        serviceId,
        range,
        signal,
      ),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

export function realtimeDeveloperCredentialsQueryOptions(
  organizationId: string,
  serviceId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "realtime",
      "services",
      serviceId,
      "developer-credentials",
    ],
    queryFn: ({ signal }) =>
      api.realtime.services.listDeveloperCredentials(
        organizationId,
        serviceId,
        signal,
      ),
  });
}

export function realtimeAccessContextsQueryOptions(
  organizationId: string,
  serviceId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "realtime",
      "services",
      serviceId,
      "access-contexts",
    ],
    queryFn: ({ signal }) =>
      api.realtime.services.listAccessContexts(
        organizationId,
        serviceId,
        signal,
      ),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

export function flashServicesQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "flash", "services"],
    queryFn: ({ signal }) => api.flash.services.list(organizationId, signal),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

/** Keep the GPU catalog endpoint behind this adapter so its wire shape stays local. */
export function flashGpuTypesQueryOptions() {
  return queryOptions({
    queryKey: ["flash", "gpu-types"],
    queryFn: ({ signal }) => api.flash.gpuTypes(signal),
    staleTime: 15_000,
  });
}

export const ownerGpusQueryOptions = queryOptions({
  queryKey: ["owner", "gpus"],
  queryFn: ({ signal }) => api.owner.gpus.list(signal),
  staleTime: 5_000,
});

export const ownerAccountsQueryOptions = queryOptions({
  queryKey: ["owner", "accounts"],
  queryFn: ({ signal }) => api.owner.accounts.list(signal),
  staleTime: 30_000,
});

export function flashQuotaQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "flash", "quota"],
    queryFn: ({ signal }) => api.flash.quota(organizationId, signal),
    staleTime: 30_000,
  });
}

export function flashCostManagementQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "flash", "usage"],
    queryFn: ({ signal }) => api.flash.usage(organizationId, signal),
    refetchInterval: 30_000,
    staleTime: 10_000,
  });
}

export const ownerFlashCostManagementQueryOptions = queryOptions({
  queryKey: ["owner", "flash", "usage"],
  queryFn: ({ signal }) => api.owner.costManagement(signal),
  refetchInterval: 30_000,
  staleTime: 10_000,
});

export function flashServiceQueryOptions(
  organizationId: string,
  serviceId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "flash",
      "services",
      serviceId,
    ],
    queryFn: ({ signal }) =>
      api.flash.services.get(organizationId, serviceId, signal),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

export function syouyuBucketsQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "syouyu", "buckets"],
    queryFn: ({ signal }) => api.syouyu.buckets.list(organizationId, signal),
  });
}

export function syouyuQuotaQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["organizations", organizationId, "syouyu", "quota"],
    queryFn: ({ signal }) => api.syouyu.quota(organizationId, signal),
    staleTime: 30_000,
  });
}

export function syouyuBucketQueryOptions(
  organizationId: string,
  bucketId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "syouyu",
      "buckets",
      bucketId,
    ],
    queryFn: ({ signal }) =>
      api.syouyu.buckets.get(organizationId, bucketId, signal),
    refetchInterval: 15_000,
    staleTime: 5_000,
  });
}

export function syouyuUsageQueryOptions(
  organizationId: string,
  bucketId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "syouyu",
      "buckets",
      bucketId,
      "usage",
    ],
    queryFn: ({ signal }) =>
      api.syouyu.buckets.usage(organizationId, bucketId, signal),
    refetchInterval: 30_000,
    staleTime: 10_000,
  });
}

export function syouyuCredentialsQueryOptions(
  organizationId: string,
  bucketId: string,
) {
  return queryOptions({
    queryKey: [
      "organizations",
      organizationId,
      "syouyu",
      "buckets",
      bucketId,
      "credentials",
    ],
    queryFn: ({ signal }) =>
      api.syouyu.buckets.credentials.list(organizationId, bucketId, signal),
  });
}

export function registryImagesQueryOptions(organizationId: string) {
  return queryOptions({
    queryKey: ["registry", organizationId, "images"],
    queryFn: ({ signal }) => api.registry.listImages(organizationId, signal),
    staleTime: 30_000,
  });
}

export function auditEventsQueryOptions(
  organizationId: string,
  filters?: AuditEventFilters,
) {
  const baseKey = ["organizations", organizationId, "audit-events"];
  return queryOptions({
    queryKey: filters ? [...baseKey, filters] : baseKey,
    queryFn: ({ signal }) =>
      api.auditEvents.list(organizationId, filters ? 50 : 500, signal, filters),
  });
}

export function vpcsQueryOptions(organizationId: string) {
  return queryOptions({queryKey:["organizations",organizationId,"vpc","networks"],queryFn:({signal}) => api.vpc.list(organizationId,signal),refetchInterval:5000});
}
