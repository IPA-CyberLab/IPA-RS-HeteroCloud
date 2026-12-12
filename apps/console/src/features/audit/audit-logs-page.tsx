import { Box, Button, FormField, Input, Select, SpaceBetween } from "@/components/ui";
import { useQuery } from "@tanstack/react-query";
import type { ColumnDef } from "@tanstack/react-table";
import { useMemo, useState, type SubmitEvent } from "react";
import { DataTable } from "@/components/shared/data-table";
import { ErrorState } from "@/components/shared/error-state";
import { PageHeader } from "@/components/shared/page-header";
import { PageLoading } from "@/components/shared/page-loading";
import { StatusBadge } from "@/components/shared/status-badge";
import { useActiveOrganization } from "@/features/organizations/organization-context";
import type { AuditDecision, AuditEvent, AuditEventFilters } from "@/lib/api-types";
import { auditEventsQueryOptions } from "@/lib/queries";
import { formatDateTime } from "@/lib/utils";

export function AuditLogsPage() {
  const { activeOrganization } = useActiveOrganization();
  return (
    <AuditHistory
      key={activeOrganization.organization_id}
      organizationId={activeOrganization.organization_id}
      organizationName={activeOrganization.organization_name}
    />
  );
}

const decisions = [
  { value: "", label: "すべて" },
  { value: "allow", label: "許可" },
  { value: "deny", label: "拒否" },
  { value: "error", label: "エラー" },
] as const;

function AuditHistory({
  organizationId,
  organizationName,
}: {
  organizationId: string;
  organizationName: string;
}) {
  const [start, setStart] = useState("");
  const [end, setEnd] = useState("");
  const [action, setAction] = useState("");
  const [decision, setDecision] = useState<AuditDecision | "">("");
  const [principalId, setPrincipalId] = useState("");
  const [principalError, setPrincipalError] = useState("");
  const [resource, setResource] = useState("");
  const [rangeError, setRangeError] = useState("");
  const [filters, setFilters] = useState<AuditEventFilters>({});
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors.at(-1);
  const events = useQuery(auditEventsQueryOptions(organizationId, { ...filters, cursor }));

  function applyFilters(event: SubmitEvent<HTMLFormElement>) {
    event.preventDefault();
    const startDate = start ? new Date(start) : undefined;
    const endDate = end ? new Date(end) : undefined;
    if ([startDate, endDate].some((date) => date && Number.isNaN(date.getTime()))) {
      setRangeError("有効な日時を指定してください。");
      return;
    }
    if (startDate && endDate && startDate >= endDate) {
      setRangeError("終了日時は開始日時より後にしてください。");
      return;
    }

    setRangeError("");
    const principal = principalId.trim();
    if (principal && !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(principal)) {
      setPrincipalError("プリンシパル ID を UUID 形式で入力してください。");
      return;
    }
    setPrincipalError("");
    setCursors([]);
    setFilters({
      start_time: startDate?.toISOString(),
      end_time: endDate?.toISOString(),
      action: action.trim() || undefined,
      decision: decision || undefined,
      principal_id: principal || undefined,
      resource: resource.trim() || undefined,
    });
  }

  const columns = useMemo<ColumnDef<AuditEvent, unknown>[]>(
    () => [
      {
        accessorKey: "occurred_at",
        header: "日時",
        cell: ({ getValue }) => formatDateTime(getValue<string>()),
      },
      {
        id: "actor",
        accessorFn: (event) => `${event.principal_id ?? ""} ${event.user_id ?? ""}`,
        header: "実行者",
        cell: ({ row }) => (
          <SpaceBetween size="xxs">
            <Box variant="code">{row.original.principal_id ?? "system"}</Box>
            {row.original.user_id ? (
              <Box color="text-body-secondary">user: {row.original.user_id}</Box>
            ) : null}
          </SpaceBetween>
        ),
      },
      {
        accessorKey: "action",
        header: "アクション",
        cell: ({ getValue }) => <Box variant="code">{getValue<string>()}</Box>,
      },
      {
        accessorKey: "resource",
        header: "リソース",
        cell: ({ getValue }) => <Box variant="code">{getValue<string>()}</Box>,
      },
      {
        accessorKey: "decision",
        header: "判定",
        cell: ({ getValue }) => <StatusBadge status={getValue<AuditEvent["decision"]>()} />,
      },
      { accessorKey: "reason", header: "理由" },
      {
        accessorKey: "source_ip",
        header: "送信元IP",
        cell: ({ getValue }) => getValue<string | null>() ?? "-",
      },
      {
        accessorKey: "request_id",
        header: "リクエストID",
        cell: ({ getValue }) => <Box variant="code">{getValue<string>()}</Box>,
      },
    ],
    [],
  );

  const nextCursor = events.data?.next_cursor;

  return (
    <SpaceBetween size="l">
      <PageHeader
        title="監査ログ"
        description={`${organizationName} のIAM判定とリソース操作を確認します。`}
      />
      <form onSubmit={applyFilters} className="flex flex-wrap items-end gap-3">
        <FormField label="開始日時（現地時刻）">
          <Input
            type="datetime-local"
            value={start}
            onChange={({ detail }) => setStart(detail.value)}
          />
        </FormField>
        <FormField label="終了日時（現地時刻・指定時刻を除く）" errorText={rangeError}>
          <Input
            type="datetime-local"
            value={end}
            onChange={({ detail }) => setEnd(detail.value)}
          />
        </FormField>
        <FormField label="アクション（完全一致）">
          <Input value={action} onChange={({ detail }) => setAction(detail.value)} />
        </FormField>
        <FormField label="判定">
          <Select
            options={decisions}
            selectedOption={decisions.find((option) => option.value === decision)}
            onChange={({ detail }) => {
              const option = decisions.find(({ value }) => value === detail.selectedOption.value);
              setDecision(option?.value ?? "");
            }}
          />
        </FormField>
        <FormField label="プリンシパル ID" errorText={principalError}>
          <Input value={principalId} onChange={({ detail }) => setPrincipalId(detail.value)} />
        </FormField>
        <FormField label="リソース（完全一致）">
          <Input value={resource} onChange={({ detail }) => setResource(detail.value)} />
        </FormField>
        <Button variant="primary" formAction="submit">
          絞り込む
        </Button>
      </form>
      <SpaceBetween direction="horizontal" size="s">
        <Button disabled={cursors.length === 0} onClick={() => setCursors(cursors.slice(0, -1))}>
          前のページ
        </Button>
        <Box color="text-body-secondary">{cursors.length + 1} ページ</Box>
        <Button
          disabled={!nextCursor}
          onClick={() => {
            if (nextCursor) setCursors([...cursors, nextCursor]);
          }}
        >
          次のページ
        </Button>
      </SpaceBetween>
      {events.isPending ? (
        <PageLoading label="監査イベントを読み込んでいます" />
      ) : events.isError ? (
        <ErrorState
          description="監査イベントを取得できませんでした。"
          onRetry={() => void events.refetch()}
        />
      ) : (
        <DataTable
          key={JSON.stringify([filters, cursor])}
          columns={columns}
          data={events.data.items}
          getRowId={(event) => String(event.id)}
          paginate={false}
          searchPlaceholder="このページ内で検索"
          emptyTitle="監査イベントがありません"
          emptyDescription="条件に一致する監査イベントはありません。"
        />
      )}
    </SpaceBetween>
  );
}
