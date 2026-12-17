import { publicPeerLabel } from "./flash-public-peers";
import { vpcsQueryOptions } from "@/lib/queries";
import { Alert } from "@/components/ui";
import { Box } from "@/components/ui";
import { Button } from "@/components/ui";
import { ColumnLayout } from "@/components/ui";
import { Container } from "@/components/ui";
import { Header } from "@/components/ui";
import { KeyValuePairs } from "@/components/ui";
import { Modal } from "@/components/ui";
import { Select } from "@/components/ui";
import { SpaceBetween } from "@/components/ui";
import { StatusIndicator, type StatusIndicatorProps } from "@/components/ui";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { ColumnDef } from "@tanstack/react-table";
import { type FormEvent, useState } from "react";
import { useNavigate, useParams } from "react-router-dom";
import { DataTable } from "@/components/shared/data-table";
import { ErrorState } from "@/components/shared/error-state";
import { FormError } from "@/components/shared/form-error";
import { PageHeader } from "@/components/shared/page-header";
import { PageLoading } from "@/components/shared/page-loading";
import { RouterLink } from "@/components/shared/router-link";
import { StatusBadge } from "@/components/shared/status-badge";
import { useActiveOrganization } from "@/features/organizations/organization-context";
import { api, getApiErrorMessage } from "@/lib/api-client";
import type { FlashPort } from "@/lib/api-types";
import {
  flashGpuTypesQueryOptions,
  iamPrincipalsQueryOptions,
  flashQuotaQueryOptions,
  flashServiceQueryOptions,
  projectsQueryOptions,
  registryImagesQueryOptions,
} from "@/lib/queries";
import { formatDateTime, formatNumber } from "@/lib/utils";
import { FlashBackupsPanel } from "./flash-backups-panel";
import { FlashOperationsPanel } from "./flash-operations-panel";
import { FlashDomainsPanel } from "./flash-domains-panel";
import { FlashSshPanel } from "./flash-ssh-panel";
import { FlashEndpoints } from "./flash-endpoints";
import { FlashSecretsPanel } from "./flash-secrets-panel";
import {
  FlashServiceForm,
  flashFormFromService,
  flashFormValidationError,
  flashSpecFromForm,
  parseFlashEnvironment,
  type FlashServiceFormValue,
} from "./flash-service-form";
import {
  FlashWebShell,
  type FlashShellConnectionState,
} from "./flash-web-shell";
import {
  flashExposureLabel,
  activeCapacityWait,
  capacityWaitMessage,
  defaultCapacityWaitSeconds,
  flashDisplayState,
  flashGpuQueueMessage,
  flashProviderStatus,
  flashProtocolLabel,
  flashServiceEndpoints,
  readyReplicas,
  requestedReplicas,
  flashScaleLabel,
} from "./flash-service-utils";

const portColumns: ColumnDef<FlashPort, unknown>[] = [
  { accessorKey: "name", header: "名前" },
  {
    accessorKey: "protocol",
    header: "プロトコル",
    cell: ({ getValue }) => flashProtocolLabel(getValue<FlashPort["protocol"]>()),
  },
  { accessorKey: "container_port", header: "コンテナポート" },
  { accessorKey: "service_port", header: "サービスポート" },
];

const shellStatuses: Record<
  FlashShellConnectionState,
  { type: StatusIndicatorProps.Type; label: string }
> = {
  connecting: { type: "loading", label: "接続中" },
  connected: { type: "success", label: "接続済み" },
  closed: { type: "stopped", label: "切断済み" },
  error: { type: "error", label: "接続エラー" },
};

export function FlashServiceDetailPage() {
  const { serviceId = "" } = useParams<{ serviceId: string }>();
  const { activeOrganization } = useActiveOrganization();
  const organizationId = activeOrganization.organization_id;
  const vpcs = useQuery(vpcsQueryOptions(organizationId));
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const service = useQuery({
    ...flashServiceQueryOptions(organizationId, serviceId),
    enabled: Boolean(serviceId),
    refetchInterval: (query) => activeCapacityWait(query.state.data) ? 5_000 : 15_000,
  });
  const quota = useQuery(flashQuotaQueryOptions(organizationId));
  const projects = useQuery(projectsQueryOptions(organizationId));
  const [editOpen, setEditOpen] = useState(false);
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [shellOpen, setShellOpen] = useState(false);
  const [shellPod, setShellPod] = useState<string | null>(null);
  const [shellSession, setShellSession] = useState(0);
  const [shellState, setShellState] =
    useState<FlashShellConnectionState>("closed");
  const [editForm, setEditForm] = useState<FlashServiceFormValue | null>(null);
  const [editSecretEnv, setEditSecretEnv] = useState<Record<string, string>>({});
  const [secretBusy, setSecretBusy] = useState(false);
  const registryImages = useQuery({
    ...registryImagesQueryOptions(organizationId),
    enabled: editOpen,
  });
  const taskPrincipals = useQuery({...iamPrincipalsQueryOptions(organizationId),enabled:editOpen});
  const gpuTypes = useQuery({
    ...flashGpuTypesQueryOptions(),
    enabled: editOpen,
  });
  const containers = useQuery({
    queryKey: [
      "organizations",
      organizationId,
      "flash",
      "services",
      serviceId,
      "containers",
    ],
    queryFn: ({ signal }) =>
      api.flash.services.listContainers(organizationId, serviceId, signal),
    enabled:
      Boolean(serviceId) && shellOpen && Boolean(service.data) && service.data?.state !== "deleting",
    refetchInterval: shellOpen ? 10_000 : false,
  });
  const updateInput = (value: FlashServiceFormValue) => ({
    project_id: value.projectId,
    name: value.name.trim(),
    spec: {
      ...flashSpecFromForm(value, service.data?.spec.metadata ?? {}),
      ...(service.data?.spec.stopped ? { stopped: true } : {}),
      secret_env: editSecretEnv,
      secret_files: {},
    },
  });
  const updateService = useMutation({
    mutationFn: async (value: FlashServiceFormValue) => {
      if (value.authenticationMode === "oidc" && value.oidcClientSecret) {
        await api.flash.services.putLoadBalancerSecret(organizationId,serviceId,value.oidcSecretRef,value.oidcClientSecret);
      }
      return api.flash.services.update(organizationId, serviceId, updateInput(value));
    },
    onSuccess: async (updated) => {
      queryClient.setQueryData(
        flashServiceQueryOptions(organizationId, serviceId).queryKey,
        updated,
      );
      setEditOpen(false);
      setEditForm(null);
      await queryClient.invalidateQueries({
        queryKey: ["organizations", organizationId, "flash", "services"],
      });
    },
  });
  const deleteService = useMutation({
    mutationFn: () => api.flash.services.delete(organizationId, serviceId),
    onSuccess: async () => {
      await queryClient.invalidateQueries({
        queryKey: ["organizations", organizationId, "flash", "services"],
      });
      navigate("/flash/services", { replace: true });
    },
  });
  const changeExecution = useMutation({
    mutationFn: (action: "start" | "stop" | "wait" | { cancel: string }) => {
      if (typeof action === "object") return api.flash.services.cancelStart(organizationId, serviceId, action.cancel);
      if (action === "stop") return api.flash.services.stop(organizationId, serviceId);
      if (action === "wait") return api.flash.services.start(organizationId, serviceId, defaultCapacityWaitSeconds);
      return api.flash.services.start(organizationId, serviceId);
    },
    onSuccess: async (updated) => {
      queryClient.setQueryData(flashServiceQueryOptions(organizationId, serviceId).queryKey, updated);
      setShellOpen(false);
      await queryClient.invalidateQueries({ queryKey: ["organizations", organizationId, "flash", "services"] });
    },
  });

  if (!serviceId) {
    return (
      <ErrorState
        title="サービスを指定してください"
        description="サービスIDがURLに含まれていません。"
      />
    );
  }
  if (service.isPending || projects.isPending || quota.isPending) {
    return <PageLoading label="Flashサービス詳細を読み込んでいます" />;
  }
  if (service.isError || projects.isError || quota.isError) {
    return (
      <ErrorState
        title="Flashサービスを取得できませんでした"
        description="サービスが存在しないか、参照権限がありません。"
        onRetry={() => {
          void service.refetch();
          void projects.refetch();
          void quota.refetch();
        }}
      />
    );
  }

  const item = service.data;
  const pendingStart = activeCapacityWait(item);
  const capacityMessage = capacityWaitMessage(item);
  const endpoints = flashServiceEndpoints(item.status, item.spec.exposure.endpoint_mode);
  const projectName =
    projects.data.items.find((project) => project.id === item.project_id)?.name ??
    item.project_id;
  const disabled = item.state === "deleting";
  const providerStatus = flashProviderStatus(item.status);
  const gpuQueueMessage = flashGpuQueueMessage(item.status);
  const statusMessage = gpuQueueMessage ??
    (typeof providerStatus.message === "string" ? providerStatus.message : null);
  const plainEnvNames = editForm
    ? Object.keys(parseFlashEnvironment(editForm.environment).env)
    : [];
  const secretCollision = Object.keys(editSecretEnv).find((name) => plainEnvNames.includes(name));
  const validationError = editForm
    ? flashFormValidationError(editForm, quota.data) ??
      (secretCollision ? `${secretCollision} は通常の環境変数とシークレットの両方に設定されています。` : null)
    : null;
  const environmentKeys = [...new Set([
    ...Object.keys(item.spec.env),
    ...Object.keys(item.spec.secret_env ?? {}),
    ...Object.keys(item.spec.secret_files ?? {}).map((name) => name.toUpperCase().replaceAll("-", "_")),
  ])];
  const runningContainers = (containers.data?.items ?? []).filter(
    (container) => container.phase === "Running" && container.ready,
  );
  const selectedPod =
    runningContainers.find((container) => container.name === shellPod)?.name ??
    runningContainers[0]?.name ??
    null;
  const shellStatus = shellStatuses[shellState];
  const submitEdit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (editForm && !validationError && !secretBusy) updateService.mutate(editForm);
  };
  const openEditor = () => {
    setEditForm(flashFormFromService(item, registryImages.data?.items));
    setEditSecretEnv({
      ...Object.fromEntries(Object.entries(item.spec.secret_files ?? {}).map(
        ([fileName, secretName]) => [fileName.toUpperCase().replaceAll("-", "_"), secretName],
      )),
      ...(item.spec.secret_env ?? {}),
    });
    setSecretBusy(false);
    updateService.reset();
    setEditOpen(true);
  };
  const allowedSources = item.spec.exposure.allowed_source_cidrs ?? [];
  const deniedSources = item.spec.exposure.denied_source_cidrs ?? [];
  const egress = item.spec.egress ?? {
    mode: "internet" as const,
    allow_same_organization: false,
    allowed_destination_cidrs: [],
    denied_destination_cidrs: [],
  };
  const egressLabel = {
    disabled: "無効",
    restricted: "許可リスト",
    internet: "公開インターネット",
  }[egress.mode];

  return (
    <SpaceBetween size="l">
      <RouterLink to="/flash/services">Flash</RouterLink>
      <PageHeader
        title={item.name}
        description={`サービスID: ${item.id}`}
        actions={
          <SpaceBetween direction="horizontal" size="xs">
            <Button
              disabled={disabled || editOpen || updateService.isPending || deleteService.isPending}
              loading={changeExecution.isPending}
              onClick={() => changeExecution.mutate(pendingStart ? { cancel: pendingStart.id } : item.spec.stopped ? "start" : "stop")}
            >
              {pendingStart ? "起動を取り消す" : item.spec.stopped ? "開始" : "停止"}
            </Button>
            {item.spec.stopped && !pendingStart && (
              <Button disabled={disabled || editOpen || updateService.isPending || deleteService.isPending || changeExecution.isPending}
                onClick={() => changeExecution.mutate("wait")}>
                空きを待って起動
              </Button>
            )}
            <Button
              variant="icon"
              iconName="refresh"
              ariaLabel="更新"
              onClick={() => void service.refetch()}
            />
            <Button
              iconName="script"
              disabled={disabled || Boolean(item.spec.stopped) || Boolean(pendingStart) || Boolean(gpuQueueMessage)}
              onClick={() => {
                setShellPod(null);
                setShellSession(0);
                setShellState("closed");
                setShellOpen(true);
              }}
            >
              Web Shell
            </Button>
            <Button
              iconName="edit"
              disabled={disabled}
              onClick={openEditor}
            >
              編集
            </Button>
            <Button
              iconName="remove"
              disabled={disabled}
              onClick={() => {
                deleteService.reset();
                setDeleteOpen(true);
              }}
            >
              削除
            </Button>
          </SpaceBetween>
        }
      />
      {changeExecution.isError && <Alert type="error">{getApiErrorMessage(changeExecution.error)}</Alert>}
      {capacityMessage && (
        <Alert type={pendingStart ? "info" : "warning"}
          header={pendingStart?.state === "waiting" ? "空き容量待ち" : pendingStart ? "起動中" : "前回の起動要求"}>
          <SpaceBetween size="xs">
            <div>{capacityMessage}</div>
            {pendingStart && <div>期限 {formatDateTime(pendingStart.expires_at)}</div>}
          </SpaceBetween>
        </Alert>
      )}
      {item.spec.stopped && !pendingStart && <Alert type="info">サービスを停止しています。ホーム領域・シークレット・設定は保持され、開始すると同じホーム領域を使用します。コンテナの書き込み領域は再作成されます。</Alert>}
      <Container>
        <ColumnLayout columns={3} variant="text-grid">
          {[
            ["稼働レプリカ", readyReplicas(item)],
            ["要求レプリカ", requestedReplicas(item)],
            ["エンドポイント", endpoints.length],
          ].map(([label, value]) => (
            <div key={label}>
              <Box variant="field-label">{label}</Box>
              <Box variant="metric-value">{value === null ? "-" : formatNumber(Number(value))}</Box>
            </div>
          ))}
        </ColumnLayout>
      </Container>
      {statusMessage ? (
        <Alert
          type={item.state === "error" ? "error" : "info"}
          header={gpuQueueMessage ? "GPUジョブは待機中です" : undefined}
        >
          {statusMessage}
        </Alert>
      ) : null}
      <Container header={<Header variant="h2">エンドポイント</Header>}>
        <FlashEndpoints endpoints={endpoints} />
      </Container>
      {item.spec.network && <Container header={<Header variant="h2">VPCのプライベート接続</Header>}>
        <SpaceBetween size="s">
          <div>VPC: <a href="/vpc/networks">{item.spec.network.vpc_id}</a></div>
          <div>セキュリティグループ: {item.spec.network.security_groups.join(", ")}</div>
          {(item.status.status?.private_endpoints ?? item.status.private_endpoints ?? []).map((endpoint, index) => <Box variant="code" key={index}>{endpoint.protocol?.toUpperCase()} {endpoint.host}:{endpoint.port}</Box>)}
          <Box variant="small">接続元はVPCの通信ルールで許可してください。外部への接続にはVPCのNATと送信アクセスの両方の許可が必要です。</Box>
        </SpaceBetween>
      </Container>}
      <Container header={<Header variant="h2">ネットワークアクセス</Header>}>
        <KeyValuePairs
          columns={3}
          items={[
            { label: "接続", value: flashExposureLabel(item.spec.exposure) },
            {label:"タスクIAM",value:item.spec.task_role ?? "なし"},
            {label:"ロードバランサー認証",value:item.spec.exposure.authentication ? "OIDC" : "認証なし"},
            ...(item.spec.exposure.authentication ? [
              {label:"Issuer URL",value:item.spec.exposure.authentication.issuer_url},
              {label:"Client ID",value:item.spec.exposure.authentication.client_id},
              {label:"コールバックURL",value:providerStatus.oidc_callback_url ?? "公開アドレス確定待ち"},
            ] : []),
            {
              label: "受信許可元IP / CIDR",
              value: allowedSources.length ? (
                <Box variant="code">{allowedSources.join(", ")}</Box>
              ) : (
                "すべて"
              ),
            },
            {
              label: "受信拒否元IP / CIDR",
              value: deniedSources.length ? (
                <Box variant="code">{deniedSources.join(", ")}</Box>
              ) : (
                "-"
              ),
            },
            { label: "外部ネットワーク", value: egressLabel },
            { label: "公開Flashへの送信", value: publicPeerLabel(item.spec.public_peers?.egress) },
            { label: "他のFlashからの受信", value: publicPeerLabel(item.spec.public_peers?.ingress) },
            {
              label: "同一組織のFlashサービス",
              value: egress.allow_same_organization ? "許可" : "拒否",
            },
            {
              label: "送信許可先IP / CIDR",
              value: egress.allowed_destination_cidrs.length ? (
                <Box variant="code">{egress.allowed_destination_cidrs.join(", ")}</Box>
              ) : (
                "-"
              ),
            },
            {
              label: "送信拒否先IP / CIDR",
              value: egress.denied_destination_cidrs.length ? (
                <Box variant="code">{egress.denied_destination_cidrs.join(", ")}</Box>
              ) : (
                "-"
              ),
            },
          ]}
        />
      </Container>
      <ColumnLayout columns={2}>
        <Container header={<Header variant="h2">サービス設定</Header>}>
          <KeyValuePairs
            columns={2}
            items={[
              { label: "状態", value: <StatusBadge status={flashDisplayState(item)} /> },
              { label: "プロジェクト", value: projectName },
              { label: "リージョン", value: item.spec.region },
              { label: "スケーリング", value: flashScaleLabel(item.spec) },
              ...(item.spec.autoscaling ? [{ label: "目標使用率", value: [
                item.spec.autoscaling.target_cpu_utilization_percent !== undefined ? `CPU ${item.spec.autoscaling.target_cpu_utilization_percent}%` : null,
                item.spec.autoscaling.target_memory_utilization_percent !== undefined ? `メモリ ${item.spec.autoscaling.target_memory_utilization_percent}%` : null,
              ].filter(Boolean).join(" / ") }] : []),
              { label: "CPU", value: `${formatNumber(item.spec.cpu_millis)} millicores` },
              { label: "メモリ", value: `${formatNumber(item.spec.memory_mib)} MiB` },
              {
                label: "GPU",
                value:
                  providerStatus.gpu_scheduling?.display_name ??
                  item.spec.gpu_type ??
                  "なし",
              },
              { label: "ディスク上限（イメージ込み）", value: `${formatNumber(item.spec.ephemeral_storage_gib)} GiB` },
              { label: "コンテナの書き込み領域", value: item.spec.rootfs_storage_gib === undefined ? "自動配分" : `${formatNumber(item.spec.rootfs_storage_gib)} GiB` },
              { label: "永続ディスク", value: typeof providerStatus.persistent_storage_bytes === "number" ? `${formatNumber(providerStatus.persistent_storage_bytes / 2 ** 30)} GiB` : item.spec.persistent_storage_gib === undefined ? "自動配分" : `${formatNumber(item.spec.persistent_storage_gib)} GiB` },
              { label: "ディスク拡張", value: providerStatus.storage_resize_pending ? "反映中" : "-" },
              { label: "更新日時", value: formatDateTime(item.updated_at) },
            ]}
          />
        </Container>
        <Container header={<Header variant="h2">コンテナ</Header>}>
          <KeyValuePairs
            columns={1}
            items={[
              { label: "イメージ", value: <Box variant="code">{item.spec.image}</Box> },
              { label: "Command", value: item.spec.command.length ? <Box variant="code">{item.spec.command.join(" ")}</Box> : "-" },
              { label: "Args", value: item.spec.args.length ? <Box variant="code">{item.spec.args.join(" ")}</Box> : "-" },
              { label: "環境変数", value: environmentKeys.length ? environmentKeys.join(", ") : "-" },
            ]}
          />
        </Container>
      </ColumnLayout>
      <Container header={<Header variant="h2">エンドポイント設定</Header>}>
        <DataTable
          columns={item.spec.exposure.endpoint_mode === "web"
            ? portColumns.filter((column) => !("accessorKey" in column && column.accessorKey === "service_port"))
            : portColumns}
          data={item.spec.ports}
          getRowId={(port) => `${port.protocol}-${port.name}-${port.service_port}`}
          mobileVisibleColumns={["name", "protocol", item.spec.exposure.endpoint_mode === "web" ? "container_port" : "service_port"]}
          searchPlaceholder="名前、プロトコル、ポート番号で検索"
          emptyTitle="エンドポイントがありません"
          emptyDescription="編集画面からエンドポイントを追加してください。"
        />
      </Container>
      <FlashDomainsPanel organizationId={organizationId} serviceId={serviceId} oidc={Boolean(item.spec.exposure.authentication)} />
      <FlashSshPanel organizationId={organizationId} serviceId={serviceId} sshEnabled={item.spec.ssh_enabled === true} />
      <FlashOperationsPanel organizationId={organizationId} service={item} />
      <FlashBackupsPanel key={`${organizationId}/${serviceId}`} organizationId={organizationId} serviceId={serviceId} editable={false} />
      <Modal
        visible={shellOpen}
        onDismiss={() => {
          setShellSession(0);
          setShellOpen(false);
        }}
        size="max"
        header={`${item.name} Web Shell`}
        footer={
          <Box float="right">
            <Button
              onClick={() => {
                setShellSession(0);
                setShellOpen(false);
              }}
            >
              閉じる
            </Button>
          </Box>
        }
      >
        <SpaceBetween size="m">
          <SpaceBetween direction="horizontal" size="xs" alignItems="end">
            <Box>
              <Box variant="field-label">コンテナ</Box>
              <Select
                ariaLabel="コンテナ"
                selectedOption={
                  selectedPod
                    ? { value: selectedPod, label: selectedPod }
                    : null
                }
                options={runningContainers.map((container) => ({
                  value: container.name,
                  label: container.name,
                }))}
                placeholder={containers.isPending ? "取得中" : "稼働中のコンテナなし"}
                loadingText="コンテナを取得しています"
                statusType={containers.isPending ? "loading" : "finished"}
                disabled={containers.isPending || runningContainers.length === 0}
                onChange={({ detail }) => {
                  setShellSession(0);
                  setShellState("closed");
                  setShellPod(detail.selectedOption.value ?? null);
                }}
              />
            </Box>
            <Button
              variant="primary"
              iconName="script"
              disabled={!selectedPod || containers.isPending}
              onClick={() => {
                setShellState("connecting");
                setShellSession((session) => session + 1);
              }}
            >
              {shellSession > 0 ? "再接続" : "接続"}
            </Button>
            <Button
              disabled={shellSession === 0}
              onClick={() => {
                setShellSession(0);
                setShellState("closed");
              }}
            >
              切断
            </Button>
            <StatusIndicator type={shellStatus.type}>
              {shellStatus.label}
            </StatusIndicator>
          </SpaceBetween>
          {containers.isError ? (
            <Alert type="error">コンテナ一覧を取得できませんでした。</Alert>
          ) : null}
          {shellSession > 0 && selectedPod ? (
            <FlashWebShell
              key={`${selectedPod}-${shellSession}`}
              url={api.flash.services.execWebSocketUrl(
                organizationId,
                serviceId,
                selectedPod,
              )}
              onStateChange={setShellState}
            />
          ) : null}
        </SpaceBetween>
      </Modal>
      <Modal
        visible={editOpen}
        onDismiss={() => setEditOpen(false)}
        size="max"
        header="Flashサービスを編集"
        footer={
          <Box float="right">
            <SpaceBetween direction="horizontal" size="xs">
              <Button onClick={() => setEditOpen(false)}>キャンセル</Button>
              <Button
                variant="primary"
                loading={updateService.isPending}
                disabled={!editForm || Boolean(validationError) || secretBusy}
                onClick={() => editForm && updateService.mutate(editForm)}
              >
                変更を保存
              </Button>
            </SpaceBetween>
          </Box>
        }
      >
        {editOpen && editForm ? (
          <SpaceBetween size="l">
            <Alert type="info">公開鍵・独自ドメイン・シークレット・バックアップの操作は、それぞれのボタンで直ちに反映されます。</Alert>
            <FlashServiceForm
            vpcs={vpcs.data?.items ?? []}
            principals={taskPrincipals.data?.items ?? []}
              value={editForm}
              onChange={setEditForm}
              onSubmit={submitEdit}
              onPreflight={(value) => api.flash.services.preflight(organizationId, serviceId, updateInput(value))}
              preflightDisabled={Boolean(validationError) || secretBusy}
              disabled={updateService.isPending}
              editing
              oidcCallbackUrl={providerStatus.oidc_callback_url}
              registryImages={registryImages.data?.items}
              registryImagesStatus={
                registryImages.isError
                  ? "error"
                  : registryImages.isPending
                    ? "loading"
                    : "finished"
              }
              gpuTypes={gpuTypes.data?.items}
              gpuTypesStatus={
                gpuTypes.isError
                  ? "error"
                  : gpuTypes.isPending
                    ? "loading"
                    : "finished"
              }
              quota={quota.data}
            >
              <FormError
                message={
                  updateService.isError
                    ? getApiErrorMessage(updateService.error)
                    : validationError
                }
              />
            </FlashServiceForm>
            <FlashDomainsPanel organizationId={organizationId} serviceId={serviceId} editable oidc={editForm.authenticationMode === "oidc"} />
            <FlashSshPanel organizationId={organizationId} serviceId={serviceId} sshEnabled={item.spec.ssh_enabled === true} editable />
            <FlashOperationsPanel organizationId={organizationId} service={item} editable />
            <FlashBackupsPanel organizationId={organizationId} serviceId={serviceId} editable />
            <FlashSecretsPanel
              organizationId={organizationId}
              service={item}
              secretEnv={editSecretEnv}
              onSecretEnvChange={setEditSecretEnv}
              plainEnvNames={plainEnvNames}
              onBusyChange={setSecretBusy}
              disabled={updateService.isPending}
            />
          </SpaceBetween>
        ) : null}
      </Modal>
      <Modal
        visible={deleteOpen}
        onDismiss={() => setDeleteOpen(false)}
        header="Flashサービスを削除"
        footer={
          <Box float="right">
            <SpaceBetween direction="horizontal" size="xs">
              <Button onClick={() => setDeleteOpen(false)}>キャンセル</Button>
              <Button
                variant="primary"
                iconName="remove"
                loading={deleteService.isPending}
                onClick={() => deleteService.mutate()}
              >
                削除する
              </Button>
            </SpaceBetween>
          </Box>
        }
      >
        <SpaceBetween size="l">
          <Alert type="warning" header="この操作は取り消せません">
            {item.name} のコンテナ、Service、公開エンドポイントを削除します。
            登録済みのシークレットがある場合は、先に接続解除して削除してください。
          </Alert>
          <FormError
            message={
              deleteService.isError
                ? getApiErrorMessage(deleteService.error)
                : null
            }
          />
        </SpaceBetween>
      </Modal>
    </SpaceBetween>
  );
}
