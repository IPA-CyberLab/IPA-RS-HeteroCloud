import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { api } from "@/lib/api-client";
import type { VpcNetwork } from "@/lib/api-types";
import { VpcReachabilityDialog } from "./vpc-reachability-dialog";

afterEach(() => vi.restoreAllMocks());

it("evaluates the selected path and clears the verdict when the input changes", async () => {
  const check = vi.spyOn(api.vpc, "checkReachability").mockResolvedValue({
    allowed: true,
    reason: "matching_rule",
    matched_rule_numbers: [2],
    vpc_generation: 3,
    source_generation: 4,
    destination_generation: 5,
  });
  const network = { id: "vpc", name: "Private network", generation: 3 } as VpcNetwork;
  const services = [
    { id: "client", name: "Client", generation: 4 },
    { id: "server", name: "Server", generation: 5 },
  ];
  render(
    <QueryClientProvider client={new QueryClient()}>
      <VpcReachabilityDialog organizationId="org" network={network} services={services} onDismiss={vi.fn()} />
    </QueryClientProvider>,
  );
  const submit = screen.getByRole("button", { name: "診断する" });
  expect(submit).toBeDisabled();
  fireEvent.change(screen.getByLabelText("送信元サービス"), { target: { value: "client" } });
  fireEvent.change(screen.getByLabelText("宛先サービス"), { target: { value: "server" } });
  const port = screen.getByLabelText("宛先コンテナポート");
  fireEvent.change(port, { target: { value: "8080" } });
  fireEvent.click(submit);
  expect(await screen.findByText("設定上許可されています。該当ルール 2")).toBeInTheDocument();
  expect(check).toHaveBeenCalledWith("org", "vpc", {
    source_service_id: "client", destination_service_id: "server", protocol: "tcp", port: 8080,
  });
  fireEvent.change(port, { target: { value: "8081" } });
  expect(screen.queryByText("設定上許可されています。該当ルール 2")).toBeNull();
});
