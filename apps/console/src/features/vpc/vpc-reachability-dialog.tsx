import { useState } from "react";
import { useMutation } from "@tanstack/react-query";
import { Alert, Button, ColumnLayout, FormField, Input, Modal, Select, SpaceBetween } from "@/components/ui";
import { api, getApiErrorMessage } from "@/lib/api-client";
import type { FlashService, VpcNetwork, VpcReachabilityQuery } from "@/lib/api-types";

const protocols = [
  { value: "tcp", label: "TCP" },
  { value: "udp", label: "UDP" },
] as const;

export function VpcReachabilityDialog({
  organizationId, network, services, onDismiss,
}: {
  organizationId: string;
  network: VpcNetwork;
  services: Pick<FlashService, "id" | "name" | "generation">[];
  onDismiss: () => void;
}) {
  const [source, setSource] = useState("");
  const [destination, setDestination] = useState("");
  const [protocol, setProtocol] = useState<VpcReachabilityQuery["protocol"]>("tcp");
  const [port, setPort] = useState("");
  const options = services.map(({ id, name }) => ({ value: id, label: name }));
  const from = options.find((option) => option.value === source);
  const to = options.find((option) => option.value === destination);
  const portNumber = Number(port);
  const validPort = Number.isInteger(portNumber) && portNumber >= 1 && portNumber <= 65535;
  const preview = useMutation({
    mutationFn: (query: VpcReachabilityQuery) =>
      api.vpc.checkReachability(organizationId, network.id, query),
  });
  const result = preview.data;
  const outdated = result && (
    result.vpc_generation !== network.generation ||
    result.source_generation !== services.find(({ id }) => id === source)?.generation ||
    result.destination_generation !== services.find(({ id }) => id === destination)?.generation
  );

  return (
    <Modal visible onDismiss={onDismiss} header={`${network.name} の到達性診断`}>
      <SpaceBetween size="m">
        <p>保存済みの設定から、VPC 内の新規接続がルールで許可されるかを判定します。</p>
        <ColumnLayout columns={2}>
          <FormField label="送信元サービス">
            <Select options={options} selectedOption={from} disabled={preview.isPending}
              onChange={({ detail }) => { setSource(detail.selectedOption.value ?? ""); preview.reset(); }} />
          </FormField>
          <FormField label="宛先サービス">
            <Select options={options} selectedOption={to} disabled={preview.isPending}
              onChange={({ detail }) => { setDestination(detail.selectedOption.value ?? ""); preview.reset(); }} />
          </FormField>
          <FormField label="プロトコル">
            <Select options={protocols} selectedOption={protocols.find(({ value }) => value === protocol)}
              disabled={preview.isPending}
              onChange={({ detail }) => {
                setProtocol(detail.selectedOption.value === "udp" ? "udp" : "tcp");
                preview.reset();
              }} />
          </FormField>
          <FormField label="宛先コンテナポート">
            <Input type="number" value={port} disabled={preview.isPending}
              nativeInputAttributes={{ min: 1, max: 65535 }}
              onChange={({ detail }) => { setPort(detail.value); preview.reset(); }} />
          </FormField>
        </ColumnLayout>
        <Button variant="primary" loading={preview.isPending}
          disabled={preview.isPending || !from || !to || !validPort}
          onClick={() => preview.mutate({
            source_service_id: source,
            destination_service_id: destination,
            protocol,
            port: portNumber,
          })}>
          診断する
        </Button>
        {preview.error && <Alert type="error">{getApiErrorMessage(preview.error)}</Alert>}
        {outdated ? (
          <Alert type="warning">診断後に設定が更新されました。もう一度診断してください。</Alert>
        ) : result && (
          <Alert type={result.allowed ? "success" : "warning"}>
            {result.reason === "matching_rule"
              ? `設定上許可されています。該当ルール ${result.matched_rule_numbers.join("、")}`
              : result.reason === "port_not_declared"
                ? "宛先サービスに指定のプロトコルとポートが宣言されていません。"
                : result.reason === "not_attached"
                  ? "送信元または宛先は、この VPC の有効な接続サービスではありません。"
                  : "この接続を許可するルールがありません。"}
          </Alert>
        )}
      </SpaceBetween>
    </Modal>
  );
}
