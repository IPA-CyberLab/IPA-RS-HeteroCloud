import { fireEvent, render, screen } from "@testing-library/react";
import { useState } from "react";
import { describe, expect, it, vi } from "vitest";
import type { FlashGpuType, FlashQuotaLimits, RegistryImage, VpcNetwork } from "@/lib/api-types";
import {
  defaultFlashQuotaLimits,
  defaultFlashServiceFormValue,
  FlashServiceForm,
  flashFormValidationError,
  flashFormFromService,
  flashFormWithGpuType,
  flashGpuTypeOptions,
  flashRegistryImageOptions,
  flashSpecFromForm,
  parseFlashDestinationCidrs,
  parseFlashEnvironment,
  parseFlashSourceCidrs,
  type FlashServiceFormValue,
} from "./flash-service-form";

vi.mock("@/components/shared/resource-selectors", () => ({
  ProjectSelector: () => <div>Project selector</div>,
}));

function FormHarness({
  quota,
  initial = {},
  gpuTypes = [],
  vpcs = [],
}: {
  quota?: FlashQuotaLimits;
  initial?: Partial<FlashServiceFormValue>;
  gpuTypes?: FlashGpuType[];
  vpcs?: VpcNetwork[];
}) {
  const [value, setValue] = useState<FlashServiceFormValue>({
    ...defaultFlashServiceFormValue,
    projectId: "project-1",
    name: "game-server",
    image: "ghcr.io/example/game-server:v1",
    ...initial,
  });
  return (
    <>
      <FlashServiceForm
        value={value}
        onChange={setValue}
        onSubmit={(event) => event.preventDefault()}
        quota={quota}
        gpuTypes={gpuTypes}
        vpcs={vpcs}
      >
        <button type="submit">保存</button>
      </FlashServiceForm>
      <output data-testid="gpu-type">{value.gpuType}</output>
      <output data-testid="security-groups">{value.securityGroups}</output>
      <output data-testid="deployment">{JSON.stringify(flashSpecFromForm(value).deployment)}</output>
    </>
  );
}

describe("Flash SSH setting", () => {
  it("defaults to disabled and preserves an explicit setting when editing", () => {
    const disabled = flashSpecFromForm(defaultFlashServiceFormValue);
    expect(disabled.ssh_enabled).toBe(false);
    const enabled = flashSpecFromForm({...defaultFlashServiceFormValue, sshEnabled: true});
    expect(enabled.ssh_enabled).toBe(true);
    const edited = flashFormFromService({project_id: "p", name: "n", spec: {...enabled, ports: enabled.ports.map(port => ({...port, service_port: 0}))}});
    expect(edited.sshEnabled).toBe(true);
    expect(flashSpecFromForm({...edited, sshEnabled: false}).ssh_enabled).toBe(false);
  });
});

const registryImage: RegistryImage = {
  reference: "registry.example.com/hc-tenant/game/server:v2",
  repository: "game/server",
  tag: "v2",
  digest: "sha256:0123456789abcdef",
  size_bytes: 128 * 1024 * 1024,
  pushed_at: "2026-08-22T12:00:00Z",
};

const untaggedRegistryImage: RegistryImage = {
  ...registryImage,
  reference: "registry.example.com/hc-tenant/game/server@sha256:fedcba9876543210",
  tag: null,
  digest: "sha256:fedcba9876543210",
};

const gpuTypes: FlashGpuType[] = [
  {
    gpu_type: "nvidia-geforce-gtx-1080-ti",
    display_name: "NVIDIA GeForce GTX 1080 Ti",
    access: "open",
    total: 2,
    available: 1,
  },
  {
    gpu_type: "nvidia-a100",
    display_name: "NVIDIA A100",
    access: "private",
    total: 1,
    available: 0,
  },
];

function RegistryImageFormHarness() {
  const [value, setValue] = useState<FlashServiceFormValue>({
    ...defaultFlashServiceFormValue,
    projectId: "project-1",
    name: "game-server",
  });
  return (
    <>
      <FlashServiceForm
        value={value}
        onChange={setValue}
        onSubmit={(event) => event.preventDefault()}
        registryImages={[registryImage]}
      >
        <button type="submit">保存</button>
      </FlashServiceForm>
      <output data-testid="selected-image">{value.image}</output>
    </>
  );
}

describe("FlashServiceForm", () => {
  it("保存するデプロイ設定に自動再起動の確認を追加し、解除できる", () => {
    render(<FormHarness />);
    const port = screen.getByRole("spinbutton", { name: "自動再起動の確認ポート" });
    const deployment = screen.getByTestId("deployment");
    expect(deployment).toBeEmptyDOMElement();

    fireEvent.change(port, { target: { value: "9090" } });
    fireEvent.change(screen.getByRole("textbox", { name: "自動再起動のHTTP確認パス" }), {
      target: { value: "/live" },
    });
    fireEvent.change(screen.getByRole("spinbutton", { name: "確認間隔（秒）" }), {
      target: { value: "20" },
    });
    expect(JSON.parse(deployment.textContent ?? "{}").liveness_check)
      .toEqual({ port: 9090, path: "/live", period_seconds: 20 });

    fireEvent.change(port, { target: { value: "" } });
    expect(JSON.parse(deployment.textContent ?? "{}")).not.toHaveProperty("liveness_check");
  });

  it("稼働中の確認のタイムアウトが確認間隔を超える設定を拒否する", () => {
    const value: FlashServiceFormValue = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "game-server",
      image: "ghcr.io/example/game-server:v1",
      deployment: {
        strategy: "auto",
        stateless: false,
        deadline_seconds: 600,
        auto_rollback: true,
        liveness_check: { port: 9090, period_seconds: 2, timeout_seconds: 3 },
      },
    };
    expect(flashFormValidationError(value, defaultFlashQuotaLimits)).toBe(
      "応答の制限時間は確認間隔以下にしてください。",
    );
  });

  it("コンテナ書き込み領域を検証し、編集フォームで保持する", () => {
    const value = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "build-runner",
      image: "ghcr.io/actions/actions-runner:2.337.0",
      ephemeralStorageGib: 30,
      rootfsStorageGib: 20,
      persistentStorageGib: 8,
    };
    expect(flashFormValidationError(value, { ...defaultFlashQuotaLimits, max_disk_gib_per_vm: 30 })).toBeNull();
    expect(flashFormValidationError({ ...value, rootfsStorageGib: 30 }, { ...defaultFlashQuotaLimits, max_disk_gib_per_vm: 30 })).not.toBeNull();
    const spec = flashSpecFromForm(value);
    expect(spec.rootfs_storage_gib).toBe(20);
    expect(spec.persistent_storage_gib).toBe(8);
    const edited = flashFormFromService({
      project_id: value.projectId,
      name: value.name,
      spec: { ...spec, ports: spec.ports.map((port) => ({ ...port, service_port: 30001 })) },
    });
    expect(flashSpecFromForm(edited).rootfs_storage_gib).toBe(20);
    expect(flashSpecFromForm(edited).persistent_storage_gib).toBe(8);
    expect(flashFormValidationError({ ...value, persistentStorageGib: 10 }, { ...defaultFlashQuotaLimits, max_disk_gib_per_vm: 30 })).not.toBeNull();
  });

  it("編集時にも一時領域と永続ディスクを変更できる", () => {
    render(<FlashServiceForm value={{ ...defaultFlashServiceFormValue, projectId: "project-1", name: "workspace", image: "example/workspace", ephemeralStorageGib: 40, rootfsStorageGib: 3, persistentStorageGib: 26 }} onChange={vi.fn()} onSubmit={vi.fn()} editing>{null}</FlashServiceForm>);
    expect(screen.getByRole("spinbutton", { name: "コンテナの書き込み領域" })).toBeEnabled();
    expect(screen.getByRole("spinbutton", { name: "永続ディスク" })).toBeEnabled();
    expect(screen.queryByText("GiB。作成後は変更できません。")).not.toBeInTheDocument();
  });

  it("自動公開ポートとリソース上限を適用する", () => {
    render(<FormHarness />);

    expect(screen.queryByText(/gVisor/)).not.toBeInTheDocument();
    expect(screen.queryByText("実行ランタイム")).not.toBeInTheDocument();
    expect(screen.getByRole("spinbutton", { name: "レプリカ" })).toHaveValue(1);
    expect(screen.getByRole("spinbutton", { name: "CPU" })).toHaveValue(500);
    expect(screen.getByRole("spinbutton", { name: "メモリ" })).toHaveValue(512);
    expect(
      screen.getByRole("combobox", { name: "GPU種類" }),
    ).toHaveValue("");
    expect(screen.getByRole("combobox", { name: "udpのプロトコル" })).toHaveValue("udp");
    expect(screen.queryByRole("spinbutton", { name: "サービスポート" })).not.toBeInTheDocument();
    expect(screen.getByRole("spinbutton", { name: "CPU" })).toHaveAttribute("max", "4000");
    expect(screen.getByRole("spinbutton", { name: "メモリ" })).toHaveAttribute("max", "8128");
    expect(
      screen.getByRole("button", { name: "エンドポイントを追加" }),
    ).toBeInTheDocument();

    fireEvent.change(screen.getByRole("spinbutton", { name: "レプリカ" }), {
      target: { value: "4" },
    });
    expect(screen.getByRole("spinbutton", { name: "レプリカ" })).toHaveValue(4);
  });

  it("Ownerが設定したアカウント別VM上限を入力へ反映する", () => {
    const quota = {
      ...defaultFlashQuotaLimits,
      max_cpu_millis_per_vm: 8_000,
      max_memory_mib_per_vm: 16_384,
      max_disk_gib_per_vm: 20,
      max_total_cpu_millis: 40_000,
      max_total_memory_mib: 65_536,
      max_total_disk_gib: 200,
    };
    render(<FormHarness quota={quota} />);

    expect(screen.getByRole("spinbutton", { name: "CPU" })).toHaveAttribute(
      "max",
      "8000",
    );
    expect(screen.getByRole("spinbutton", { name: "メモリ" })).toHaveAttribute(
      "max",
      "16384",
    );
    expect(
      screen.getByRole("spinbutton", { name: "ディスク上限" }),
    ).toHaveAttribute("max", "20");
    expect(
      flashFormValidationError(
        {
          ...defaultFlashServiceFormValue,
          projectId: "project-1",
          name: "large-vm",
          image: "ghcr.io/example/large:v1",
          ephemeralStorageGib: 20,
        },
        quota,
      ),
    ).toBeNull();
  });

  it("物理GPUを公開せず種類だけを要求して編集時にも保持する", () => {
    render(
      <FormHarness
        initial={{ gpuType: "nvidia-geforce-gtx-1080-ti" }}
        gpuTypes={gpuTypes}
      />,
    );
    expect(
      screen.getByRole("combobox", { name: "GPU種類" }),
    ).toHaveValue("nvidia-geforce-gtx-1080-ti");
    expect(screen.getByTestId("gpu-type")).toHaveTextContent(
      "nvidia-geforce-gtx-1080-ti",
    );

    expect(flashGpuTypeOptions(gpuTypes)).toMatchObject([
      { value: "", label: "GPUなし" },
      {
        value: "nvidia-geforce-gtx-1080-ti",
        labelTag: "Open",
        description: "空き 1 / 2",
      },
      {
        value: "nvidia-a100",
        labelTag: "Private",
        description: "空き 0 / 1・開始まで待機",
      },
    ]);
    expect(flashGpuTypeOptions(gpuTypes)[2]).not.toHaveProperty("disabled");

    const spec = flashSpecFromForm({
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "gpu-service",
      image: "example/cuda:v1",
      gpuType: "nvidia-geforce-gtx-1080-ti",
    });
    expect(spec.gpu_type).toBe("nvidia-geforce-gtx-1080-ti");
    expect(spec).not.toHaveProperty("gpu_count");
    const form = flashFormFromService({
      project_id: "project-1",
      name: "gpu-service",
      spec: { ...spec, ports: spec.ports.map((port) => ({ ...port, service_port: 30_001 })) },
    });
    expect(form.gpuType).toBe("nvidia-geforce-gtx-1080-ti");
    expect(flashSpecFromForm(form).gpu_type).toBe(
      "nvidia-geforce-gtx-1080-ti",
    );

    const adjusted = flashFormWithGpuType(
      {
        ...defaultFlashServiceFormValue,
        projectId: "project-1",
        name: "gpu-service",
        image: "example/cuda:v1",
        replicas: 5,
        minReplicas: 2,
        maxReplicas: 8,
      },
      "nvidia-geforce-gtx-1080-ti",
    );
    expect(adjusted).toMatchObject({
      gpuType: "nvidia-geforce-gtx-1080-ti",
      replicas: 1,
      minReplicas: 1,
      maxReplicas: 1,
    });
    expect(
      flashFormValidationError({ ...adjusted, replicas: 2 }),
    ).toBe("GPUを使用するサービスのレプリカは1にしてください。");
    expect(
      flashFormValidationError({
        ...adjusted,
        scaleMode: "auto",
        maxReplicas: 2,
      }),
    ).toBe("GPUを使用するサービスの最大レプリカは1にしてください。");
  });

  it("Flash Registryと直接入力からコンテナイメージを指定できる", () => {
    render(<RegistryImageFormHarness />);

    expect(flashRegistryImageOptions([registryImage])[0]).toMatchObject({
      value: registryImage.reference,
      label: "game/server:v2",
    });
    expect(
      screen.getByRole("combobox", { name: "Flash Registryイメージ" }),
    ).toBeInTheDocument();

    fireEvent.click(screen.getByText("直接入力"));
    const manualInput = screen.getByPlaceholderText(
      "ghcr.io/example/game-server:v1",
    );
    fireEvent.change(manualInput, {
      target: { value: "ghcr.io/example/manual:v1" },
    });
    expect(screen.getByTestId("selected-image")).toHaveTextContent(
      "ghcr.io/example/manual:v1",
    );
  });

  it("タグなしartifactをFlashの実行候補に含めない", () => {
    expect(
      flashRegistryImageOptions([registryImage, untaggedRegistryImage]),
    ).toHaveLength(1);
  });

  it("環境変数、command、argsをAPI specへ変換する", () => {
    const value: FlashServiceFormValue = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "game-server",
      image: "ghcr.io/example/game-server:v1",
      environment: "GAME_MODE=production\nEMPTY=\nTOKEN=a=b",
      processMode: "custom",
      command: "/app/server\n--foreground",
      args: "--listen\n0.0.0.0:7777",
      allowedSourceCidrs: "203.0.113.10\n2001:db8::/48",
      deniedSourceCidrs: "198.51.100.0/24",
      egressMode: "restricted",
      allowSameOrganization: true,
      allowedDestinationCidrs: "8.8.8.8/32\n2606:4700:4700::1111/128",
      deniedDestinationCidrs: "8.8.8.9/32",
    };

    expect(flashFormValidationError(value)).toBeNull();
    expect(flashSpecFromForm(value)).toMatchObject({
      env: { GAME_MODE: "production", EMPTY: "", TOKEN: "a=b" },
      command: ["/app/server", "--foreground"],
      args: ["--listen", "0.0.0.0:7777"],
      exposure: {
        type: "public",
        traffic_mode: "forwarded",
        allowed_source_cidrs: ["203.0.113.10", "2001:db8::/48"],
        denied_source_cidrs: ["198.51.100.0/24"],
      },
      egress: {
        mode: "restricted",
        allow_same_organization: true,
        allowed_destination_cidrs: ["8.8.8.8/32", "2606:4700:4700::1111/128"],
        denied_destination_cidrs: ["8.8.8.9/32"],
      },
      ports: [
        {
          name: "udp",
          protocol: "udp",
          container_port: 7777,
        },
      ],
    });
  });

  it("編集フォームで最後のエンドポイントまで追加・削除できる", () => {
    render(<FormHarness />);

    const add = screen.getByRole("button", { name: "エンドポイントを追加" });
    fireEvent.click(add);
    expect(screen.getAllByRole("button", { name: /を削除/ })).toHaveLength(2);

    fireEvent.click(screen.getByRole("button", { name: "port-2を削除" }));
    expect(screen.getAllByRole("button", { name: /を削除/ })).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: "udpを削除" }));
    expect(screen.queryByRole("button", { name: /を削除/ })).not.toBeInTheDocument();

    const withoutEndpoints: FlashServiceFormValue = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "private-worker",
      image: "ghcr.io/example/worker:v1",
      ports: [],
    };
    expect(flashFormValidationError(withoutEndpoints)).toBeNull();
    expect(flashSpecFromForm(withoutEndpoints).ports).toEqual([]);
  });

  it("Web Shell待機モードを常駐プロセスへ変換する", () => {
    const spec = flashSpecFromForm({
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "workspace",
      image: "ubuntu:24.04",
      processMode: "workspace",
    });

    expect(spec.command).toEqual(["/bin/sh", "-c"]);
    expect(spec.args).toEqual([
      "trap 'exit 0' TERM INT; while :; do sleep 3600 & wait $!; done",
    ]);
  });

  it("不正または重複した環境変数とポート名を拒否する", () => {
    expect(parseFlashEnvironment("INVALID LINE").error).toContain("KEY=value");
    expect(parseFlashEnvironment("PORT=1\nPORT=2").error).toContain("重複");
    expect(parseFlashSourceCidrs("203.0.113.1\ninvalid").error).toContain(
      "有効なIPv4 / IPv6",
    );
    expect(parseFlashDestinationCidrs("10.250.0.1/32", true).error).toContain(
      "保護された内部ネットワーク",
    );

    const value: FlashServiceFormValue = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "game-server",
      image: "ghcr.io/example/game-server:v1",
      ports: [
        ...defaultFlashServiceFormValue.ports,
        { ...defaultFlashServiceFormValue.ports[0] },
      ],
    };
    expect(flashFormValidationError(value)).toContain("ポート名 udp");
  });

  it("送信アクセスは公開インターネットを既定にして内部通信を拒否する", () => {
    const spec = flashSpecFromForm({
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "isolated-worker",
      image: "ubuntu:24.04",
    });

    expect(spec.egress).toEqual({
      mode: "internet",
      allow_same_organization: false,
      allowed_destination_cidrs: [],
      denied_destination_cidrs: [],
    });
  });

  it("内部公開を転送モードへ固定する", () => {
    const value: FlashServiceFormValue = {
      ...defaultFlashServiceFormValue,
      projectId: "project-1",
      name: "internal-service",
      image: "ghcr.io/example/internal:v1",
      exposureType: "internal",
      trafficMode: "direct",
    };

    expect(flashFormValidationError(value)).toContain("転送モード");
    expect(flashSpecFromForm(value).exposure).toEqual({
      type: "internal",
      endpoint_mode: "ip",
      traffic_mode: "forwarded",
      allowed_source_cidrs: [],
      denied_source_cidrs: [],
    });
  });
});

describe("Flash autoscaling and domain publishing", () => {
  const value: FlashServiceFormValue = {
    ...defaultFlashServiceFormValue,
    projectId: "project-1", name: "autoscaled", image: "example/server:v1",
    scaleMode: "auto", replicas: 2, minReplicas: 2, maxReplicas: 5,
    endpointMode: "load_balancer", memoryTargetEnabled: true,
    environment: "MODE=production", command: "/app/server", args: "--verbose", processMode: "custom",
    allowedSourceCidrs: "203.0.113.0/24", deniedSourceCidrs: "203.0.113.1",
    egressMode: "restricted", allowedDestinationCidrs: "8.8.8.8", allowSameOrganization: true,
  };

  it("round-trips autoscaling, LB, and unrelated fields", () => {
    const spec = flashSpecFromForm(value, { owner: "test" });
    expect(spec.autoscaling).toEqual({
      min_replicas: 2,
      max_replicas: 5,
      target_cpu_utilization_percent: 80,
      target_memory_utilization_percent: 80,
      idle_timeout_seconds: 900,
    });
    const form = flashFormFromService({ project_id: value.projectId, name: value.name,
      spec: { ...spec, ports: spec.ports.map((port) => ({ ...port, service_port: 30001 })) } });
    expect(flashSpecFromForm({ ...form, name: "renamed" }, spec.metadata)).toEqual(spec);
    expect(flashFormValidationError(form)).toBeNull();
    expect(flashSpecFromForm({ ...form, scaleMode: "fixed" })).not.toHaveProperty("autoscaling");
    expect(flashSpecFromForm({ ...form, cpuTargetEnabled: false }).autoscaling).toEqual({
      min_replicas: 2,
      max_replicas: 5,
      target_memory_utilization_percent: 80,
      idle_timeout_seconds: 900,
    });
    const legacy = { ...spec, autoscaling: undefined, exposure: { ...spec.exposure, endpoint_mode: undefined }, ports: [] };
    expect(flashFormFromService({ project_id: "p", name: "n", spec: legacy })).toMatchObject({ scaleMode: "fixed", endpointMode: "ip" });
  });

  it("allows web services to scale to zero with a cold-start timeout", () => {
    const cold = {
      ...value,
      endpointMode: "web" as const,
      minReplicas: 0,
      replicas: 1,
      allowedSourceCidrs: "",
      deniedSourceCidrs: "",
      idleTimeoutSeconds: 600,
      ports: [{ name: "http", protocol: "tcp" as const, container_port: 8080 }],
    };
    expect(flashFormValidationError(cold)).toBeNull();
    expect(flashSpecFromForm(cold).autoscaling).toMatchObject({
      min_replicas: 0,
      idle_timeout_seconds: 600,
    });
  });

  it.each([
    { minReplicas: 0 }, { minReplicas: 6 }, { maxReplicas: 101 }, { maxReplicas: 2.5 },
    { replicas: 1 }, { replicas: 6 }, { replicas: NaN },
    { cpuTargetEnabled: false, memoryTargetEnabled: false },
    { cpuTarget: 0 }, { cpuTarget: 101 }, { memoryTarget: 1.5 }, { memoryTarget: NaN },
    { exposureType: "internal" as const }, { trafficMode: "direct" as const },
  ])("rejects invalid contract values %j", (change) => {
    expect(flashFormValidationError({ ...value, ...change })).not.toBeNull();
  });

  it("accepts target boundaries and ignores disabled targets", () => {
    expect(flashFormValidationError({ ...value, cpuTarget: 1, memoryTarget: 100 })).toBeNull();
    expect(flashFormValidationError({ ...value, cpuTargetEnabled: false, cpuTarget: 0 })).toBeNull();
  });

  it("switches scale and publishing modes without losing other input", () => {
    render(<FormHarness />);
    fireEvent.click(screen.getByText("自動", { exact: true }));
    fireEvent.change(screen.getByRole("spinbutton", { name: "最小レプリカ" }), { target: { value: "2" } });
    expect(screen.getByRole("spinbutton", { name: "初期レプリカ" })).toHaveValue(2);
    expect(screen.getByRole("spinbutton", { name: "メモリ目標使用率 (%)" })).toBeDisabled();
    fireEvent.click(screen.getByRole("checkbox", { name: "メモリ目標使用率 (%)" }));
    expect(screen.getByRole("spinbutton", { name: "メモリ目標使用率 (%)" })).toBeEnabled();
    fireEvent.click(screen.getByText("ダイレクト", { exact: true }));
    fireEvent.click(screen.getByText("ドメイン (LB)", { exact: true }));
    expect(screen.getByRole("button", { name: "ダイレクト" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "転送" })).toHaveAttribute("aria-pressed", "true");
    fireEvent.click(screen.getByText("内部", { exact: true }));
    fireEvent.click(screen.getByText("公開", { exact: true }));
    expect(screen.getByRole("button", { name: /^IP$/ })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("textbox", { name: "サービス名" })).toHaveValue("game-server");
  });
});

describe("Flash web publishing", () => {
  const web: FlashServiceFormValue = {
    ...defaultFlashServiceFormValue,
    projectId: "project-1", name: "web-service", image: "example/web:v1",
    endpointMode: "web", ports: [{ name: "http", protocol: "tcp", container_port: 8080 }],
    environment: "MODE=production", processMode: "custom", command: "/app/server", args: "--http",
  };

  it("round-trips web without changing container or autoscaling settings", () => {
    const value = { ...web, scaleMode: "auto" as const, minReplicas: 1, maxReplicas: 4 };
    const spec = flashSpecFromForm(value, { keep: true });
    const form = flashFormFromService({ project_id: value.projectId, name: value.name,
      spec: { ...spec, ports: spec.ports.map((port) => ({ ...port, service_port: 30000 })) } });
    expect(form.endpointMode).toBe("web");
    expect(flashFormValidationError(form)).toBeNull();
    expect(flashSpecFromForm(form, spec.metadata)).toEqual(spec);
    expect(spec.exposure).toMatchObject({ type: "public", traffic_mode: "forwarded", endpoint_mode: "web" });
    expect(spec.ports).toEqual(web.ports);
  });

  it.each([
    { exposureType: "internal" as const }, { trafficMode: "direct" as const },
    { ports: [] }, { ports: [...web.ports, { ...web.ports[0], name: "second" }] },
    { ports: [{ ...web.ports[0], protocol: "udp" as const }] },
    ...[0, 65536, 1.5, NaN].map((container_port) => ({ ports: [{ ...web.ports[0], container_port }] })),
  ])("rejects unsupported web exposure or ports %j", (change) => {
    expect(flashFormValidationError({ ...web, ...change })).not.toBeNull();
  });

  it.each(["allowedSourceCidrs", "deniedSourceCidrs"] as const)("rejects but retains %s", (key) => {
    const value = { ...web, [key]: "203.0.113.0/24" };
    expect(flashFormValidationError(value)).toContain("未対応");
    expect(flashSpecFromForm(value).exposure).toMatchObject({
      [key === "allowedSourceCidrs" ? "allowed_source_cidrs" : "denied_source_cidrs"]: ["203.0.113.0/24"],
    });
    expect(flashFormValidationError({ ...value, endpointMode: "load_balancer" })).toBeNull();
    expect(flashFormValidationError({ ...value, [key]: " \n " })).toBeNull();
  });

  it("switches to forwarded web without dropping existing ports or CIDRs", () => {
    render(<FormHarness initial={{ ...web, endpointMode: "ip", trafficMode: "direct", allowedSourceCidrs: "203.0.113.0/24" }} />);
    fireEvent.click(screen.getByRole("button", { name: "HTTP/HTTPS ドメイン" }));
    expect(screen.getByRole("button", { name: "転送" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: "ダイレクト" })).toBeDisabled();
    expect(screen.getByRole("spinbutton", { name: "コンテナポート" })).toHaveValue(8080);
    expect(screen.getByRole("button", { name: "203.0.113.0/24 を削除" })).toBeInTheDocument();
    expect(screen.getByText(/設定を削除するか/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "エンドポイントを追加" })).toBeDisabled();
    expect(screen.queryByRole("spinbutton", { name: "サービスポート" })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "httpを削除" }));
    fireEvent.click(screen.getByRole("button", { name: "エンドポイントを追加" }));
    expect(screen.getByRole("combobox", { name: "port-1のプロトコル" })).toHaveValue("tcp");
  });
});

it("VPC attachment preserves private naming and disables legacy organization-wide grants", () => {
  const spec = flashSpecFromForm({ ...defaultFlashServiceFormValue,
    image: "example.test/child:1", vpcId: "00000000-0000-0000-0000-000000000001",
    securityGroups: "workspaces\nssh", privateName: "child-one", allowSameOrganization: true,
    exposureType: "internal",
  });
  expect(spec.network).toEqual({vpc_id:"00000000-0000-0000-0000-000000000001",security_groups:["workspaces","ssh"],private_name:"child-one"});
  expect(spec.egress?.allow_same_organization).toBe(false);
  expect(spec.exposure.type).toBe("internal");
  expect(spec.exposure.endpoint_mode).toBe("ip");
});


it("VPC groups are selectable without losing existing unknown memberships", () => {
  const vpc: VpcNetwork = {id:"vpc-1",organization_id:"org-1",project_id:"project-1",provider:"vpc",name:"coder",generation:1,state:"ready",spec:{region:"heteronet-global",description:"",nat:{enabled:true},security_groups:["coder","workspaces"],rules:[]},status:{},created_at:"2026-01-01T00:00:00Z",updated_at:"2026-01-01T00:00:00Z"};
  render(<FormHarness vpcs={[vpc]} initial={{vpcId:"vpc-1",securityGroups:"coder\nlegacy"}} />);
  fireEvent.click(screen.getByRole("button", {name:"セキュリティグループ"}));
  fireEvent.click(screen.getByRole("option", {name:"workspaces"}));
  expect(screen.getByTestId("security-groups")).toHaveTextContent(/coder\s+legacy\s+workspaces/);
  fireEvent.click(screen.getByRole("button", {name:"legacy を削除"}));
  expect(screen.getByTestId("security-groups")).toHaveTextContent(/coder\s+workspaces/);
});

describe("load balancer authentication and task IAM", () => {
  const form = {
    ...defaultFlashServiceFormValue, projectId: "project-1", name: "web", image: "nginx:alpine",
    endpointMode: "web" as const, ports: [{name:"http", protocol:"tcp" as const, container_port:80}],
  };
  it("keeps authentication opt-in and never serializes the client secret", () => {
    expect(flashSpecFromForm(form).exposure?.authentication).toBeUndefined();
    const configured = {...form, authenticationMode:"oidc" as const,
      oidcIssuer:"https://identity.example.test/realms/test", oidcClientId:"web-client",
      oidcClientSecret:"must-stay-out-of-spec", taskRoleId:"00000000-0000-0000-0000-000000000001"};
    const spec=flashSpecFromForm(configured);
    expect(spec.exposure?.authentication?.client_secret_ref).toBe("oidc-client-secret");
    expect(JSON.stringify(spec)).not.toContain("must-stay-out-of-spec");
    expect(spec.task_role).toBe(configured.taskRoleId);
    expect(flashFormValidationError(configured)).toBeNull();
    expect(flashFormValidationError({...configured,oidcIssuer:"http://identity.example.test"})).toContain("HTTPS");
    expect(flashFormValidationError({...configured,endpointMode:"ip"})).toBeTruthy();
  });
});

describe("Flash間の公開ポート通信", () => {
  const id = "00000000-0000-0000-0000-000000000007";
  const input = {
    ...defaultFlashServiceFormValue, projectId: "project-1", name: "server",
    image: "registry.example.com/game:v1",
  };

  it("既存の未設定サービスを変更せず、編集した両方向のルールを復元する", () => {
    expect(flashSpecFromForm(input).public_peers).toBeUndefined();
    const publicPeers = {
      ingress: {mode: "selected" as const, service_ids: [id]},
      egress: {mode: "same_organization" as const},
    };
    const form = {...input, publicPeers};
    expect(flashFormValidationError(form, defaultFlashQuotaLimits)).toBeNull();
    const spec = flashSpecFromForm(form);
    expect(spec.public_peers).toEqual(publicPeers);
    const edited = flashFormFromService({
      name: input.name,
      project_id: input.projectId,
      spec: {...spec, ports: spec.ports.map((port) => ({...port, service_port: 30000}))},
    });
    expect(edited.publicPeers).toEqual(publicPeers);
    expect(flashSpecFromForm({...edited, publicPeers: {}}).public_peers).toEqual({});
  });

  it("指定サービスのみの選択には有効かつ一意なIDが必要", () => {
    for (const service_ids of [[], ["invalid"], [id, id]]) {
      const form = {...input, publicPeers: {egress: {mode: "selected" as const, service_ids}}};
      expect(flashFormValidationError(form, defaultFlashQuotaLimits)).toContain("サービスID");
    }
  });

  it("公開サービスの受信と送信を別々に表示する", () => {
    render(<FormHarness initial={{publicPeers: {
      egress: {mode: "selected", service_ids: [id]}, ingress: {mode: "all"},
    }}} />);
    expect(screen.getByText("公開Flashへの送信")).toBeInTheDocument();
    expect(screen.getByText("他のFlashからの受信")).toBeInTheDocument();
    expect(screen.getByText(id)).toBeInTheDocument();
  });
});
