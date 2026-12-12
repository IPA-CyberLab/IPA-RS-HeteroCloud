import { useState, type FormEvent } from "react";
import { useQuery } from "@tanstack/react-query";
import { Alert, Box, Button, ColumnLayout, FormField, Input, Select, SpaceBetween, Toggle } from "@/components/ui";
import { api, getApiErrorMessage } from "@/lib/api-client";
import type { FlashLogFilters } from "@/lib/api-types";

export function FlashLogsPanel({ organizationId, serviceId }: { organizationId: string; serviceId: string }) {
  const [selected, setSelected] = useState("");
  const [previous, setPrevious] = useState(false);
  const [tailLines, setTailLines] = useState("");
  const [sinceTime, setSinceTime] = useState("");
  const [filters, setFilters] = useState<FlashLogFilters>({});
  const [filterError, setFilterError] = useState("");
  const base = ["organizations", organizationId, "flash", "services", serviceId, "logs"];
  const containers = useQuery({
    queryKey: [...base, "containers"],
    queryFn: ({ signal }) => api.flash.services.getLogs(organizationId, serviceId, undefined, false, signal),
    retry: false, gcTime: 0, refetchOnWindowFocus: false,
  });
  const options = (containers.data?.items ?? []).map(item => ({ label: `${item.name} (${item.phase})`, value: item.name }));
  const pod = options.some(item => item.value === selected) ? selected : options[0]?.value ?? "";
  const logs = useQuery({
    queryKey: [...base, pod, previous, filters],
    queryFn: ({ signal }) => api.flash.services.getLogs(organizationId, serviceId, pod, previous, signal, filters),
    enabled: Boolean(pod), retry: false, gcTime: 0, refetchOnWindowFocus: false,
  });
  function refresh(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const tail = tailLines === "" ? undefined : Number(tailLines);
    if (tail !== undefined && (!Number.isInteger(tail) || tail < 1 || tail > 500)) {
      setFilterError("取得行数は1〜500の整数で指定してください。");
      return;
    }
    const since = sinceTime === "" ? undefined : new Date(sinceTime);
    if (since && Number.isNaN(since.getTime())) {
      setFilterError("有効な開始日時を指定してください。");
      return;
    }
    const timestamp = since?.toISOString();
    setFilterError("");
    void containers.refetch();
    if (filters.tail_lines === tail && filters.since_time === timestamp) {
      void logs.refetch();
    } else {
      setFilters({ tail_lines: tail, since_time: timestamp });
    }
  }

  return <SpaceBetween size="m">
    <Box>実行中または直前のコンテナのログを最大256 KiBまで表示します。</Box>
    {containers.isError && <Alert type="error">{getApiErrorMessage(containers.error)}</Alert>}
    {containers.isPending && <Box>コンテナを取得しています。</Box>}
    {containers.data && !options.length && <Box>現在表示できるコンテナはありません。</Box>}
    {Boolean(options.length) && <>
      <FormField label="コンテナ"><Select ariaLabel="ログを表示するコンテナ" options={options} selectedOption={options.find(item => item.value === pod) ?? null} onChange={({ detail }) => setSelected(detail.selectedOption.value ?? "")} /></FormField>
      <Toggle checked={previous} onChange={({ detail }) => setPrevious(detail.checked)}>前回終了したコンテナのログ</Toggle>
      <form onSubmit={refresh}>
        <SpaceBetween size="s">
          <ColumnLayout columns={2}>
            <FormField label="取得行数" description="1〜500行。空欄は500行です。">
              <Input type="number" value={tailLines} nativeInputAttributes={{ min: 1, max: 500 }}
                onChange={({ detail }) => setTailLines(detail.value)} />
            </FormField>
            <FormField label="開始日時（現地時刻）">
              <Input type="datetime-local" value={sinceTime} onChange={({ detail }) => setSinceTime(detail.value)} />
            </FormField>
          </ColumnLayout>
          {filterError && <Alert type="error">{filterError}</Alert>}
          <Button formAction="submit" loading={logs.isFetching}>更新</Button>
        </SpaceBetween>
      </form>
      {logs.isError && <Alert type="error">ログを取得できませんでした。前回のログがない場合もあります。{getApiErrorMessage(logs.error)}</Alert>}
      {logs.data?.truncated && <Alert type="warning">ログの一部のみを表示しています。</Alert>}
      {logs.data?.text !== null && logs.data?.text !== undefined && <pre style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere", maxHeight: "32rem", overflow: "auto" }}>{logs.data.text || "ログはありません。"}</pre>}
    </>}
  </SpaceBetween>;
}
