import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { api } from "@/lib/api-client";
import { AuditLogsPage } from "./audit-logs-page";

vi.mock("@/features/organizations/organization-context", () => ({
  useActiveOrganization: () => ({
    activeOrganization: {
      organization_id: "organization-1",
      organization_name: "Example",
    },
  }),
}));

it("監査ログをページ送りし、条件を変更したら先頭に戻る", async () => {
  const list = vi.spyOn(api.auditEvents, "list").mockImplementation(
    async (_organizationId, _limit, _signal, filters) => ({
      items: [],
      next_cursor: filters?.cursor || filters?.action ? null : "older",
    }),
  );
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const user = userEvent.setup();
  try {
    render(
      <QueryClientProvider client={queryClient}>
        <AuditLogsPage />
      </QueryClientProvider>,
    );

    const next = screen.getByRole("button", { name: "次のページ" });
    const previous = screen.getByRole("button", { name: "前のページ" });
    expect(previous).toBeDisabled();
    await waitFor(() => expect(next).toBeEnabled());
    await user.click(next);
    await waitFor(() => expect(list).toHaveBeenLastCalledWith(
      "organization-1", 50, expect.any(AbortSignal), { cursor: "older" },
    ));
    expect(previous).toBeEnabled();

    await user.type(screen.getByRole("textbox", { name: "アクション（完全一致）" }), "flash:UpdateInstance");
    const principalId = "00000000-0000-4000-8000-000000000001";
    const resource = "hc:resource/example+test";
    await user.type(screen.getByRole("textbox", { name: "プリンシパル ID" }), principalId);
    await user.type(screen.getByRole("textbox", { name: "リソース（完全一致）" }), resource);
    await user.click(screen.getByRole("button", { name: "絞り込む" }));
    await waitFor(() => expect(list).toHaveBeenLastCalledWith(
      "organization-1", 50, expect.any(AbortSignal),
      { action: "flash:UpdateInstance", principal_id: principalId, resource, cursor: undefined },
    ));
    expect(previous).toBeDisabled();
    expect(screen.getByText("1 ページ")).toBeInTheDocument();
  } finally {
    list.mockRestore();
  }
});
