import { ColumnLayout, FormField, Header, Select, SpaceBetween, TagInput } from "@/components/ui";
import type { FlashPeerRule, FlashPublicPeers } from "@/lib/api-types";

const choices: {value: FlashPeerRule["mode"]; label: string}[] = [
  { value: "disabled", label: "追加の許可なし" },
  { value: "same_organization", label: "同じ組織のサービス" },
  { value: "selected", label: "指定したサービス" },
  { value: "all", label: "他の組織を含むすべてのサービス" },
];

export function publicPeerLabel(rule?: FlashPeerRule) {
  const mode = rule?.mode ?? "disabled";
  const label = choices.find((choice) => choice.value === mode)?.label;
  return mode === "selected" ? rule?.service_ids?.join(", ") : label;
}

export function peerRuleError(rule?: FlashPeerRule): string | undefined {
  if (rule?.mode !== "selected") return;
  const ids = rule.service_ids ?? [];
  if (!ids.length || ids.length > 64 || new Set(ids).size !== ids.length) {
    return "重複しないサービスIDを1〜64件指定してください。";
  }
  if (ids.some((id) => !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(id)
    || id === "00000000-0000-0000-0000-000000000000")) {
    return "サービスIDは小文字のUUIDで入力してください。";
  }
}

export function PublicPeerFields({ value, onChange, disabled, canReceive, canSend }: {
  value?: FlashPublicPeers;
  onChange: (value: FlashPublicPeers) => void;
  disabled?: boolean;
  canReceive: boolean;
  canSend: boolean;
}) {
  return (
    <SpaceBetween size="m">
      <Header variant="h3" description="送信元と受信先の両方が許可したときに、公開済みのTCP・UDPポートへ接続できます。VPCの通信ルールとインターネット向けのIP制限は引き続き適用されます。">
        Flash間の公開ポート通信
      </Header>
      <ColumnLayout columns={2}>
        {(["egress", "ingress"] as const).map((direction) => {
          const sending = direction === "egress";
          const label = sending ? "公開Flashへの送信" : "他のFlashからの受信";
          const available = sending ? canSend : canReceive;
          const rule = value?.[direction] ?? {mode: "disabled"};
          const update = (next: FlashPeerRule) => onChange({...value, [direction]: next});
          return (
            <SpaceBetween key={direction} size="s">
              <FormField label={label} description={available ? undefined : sending
                ? "外部ネットワークを有効にしてください。"
                : "IPまたはロードバランサーでTCP・UDPポートを公開すると設定できます。"}>
                <Select
                  disabled={disabled || !available}
                  options={choices}
                  selectedOption={choices.find((choice) => choice.value === rule.mode) ?? null}
                  onChange={({detail}) => update({mode: detail.selectedOption.value as FlashPeerRule["mode"]})}
                />
              </FormField>
              {rule.mode === "selected" && (
                <FormField label={sending ? "送信先サービスID" : "送信元サービスID"}
                  errorText={peerRuleError(rule)} constraintText="複数のIDはカンマで区切って入力できます。">
                  <TagInput values={rule.service_ids ?? []} disabled={disabled || !available}
                    ariaLabel={sending ? "送信先サービスID" : "送信元サービスID"} placeholder="サービスのUUID"
                    onChange={(service_ids) => update({mode: "selected", service_ids})} />
                </FormField>
              )}
            </SpaceBetween>
          );
        })}
      </ColumnLayout>
    </SpaceBetween>
  );
}
