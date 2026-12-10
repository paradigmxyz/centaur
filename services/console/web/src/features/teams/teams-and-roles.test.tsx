import { screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";

import RoleDetailPage from "@/features/roles/pages/RoleDetail";
import { TeamForm } from "@/features/teams/sections/TeamForm";
import { apiResponse, mockApi, operatorMe, renderRoute } from "@/test/utils";

const roleDetailFixture = {
  id: "role_1",
  foreign_id: null,
  name: "Checkout",
  labels: {},
  slack_channel_permissions: [],
  assign_by_default: false,
  team: { id: "team_1", slug: "checkout", name: "Checkout Team" },
  created_at: "2026-12-08T18:00:00.000Z",
  updated_at: "2026-12-08T18:00:00.000Z",
};

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("TeamForm", () => {
  it("auto-derives slug from name and uses a valid Unicode-sets HTML5 pattern", async () => {
    const user = userEvent.setup();
    const onSubmit = vi.fn().mockResolvedValue(undefined);
    renderRoute(<TeamForm onSubmit={onSubmit} onCancel={() => undefined} />, { path: "/console/teams/new" });

    const slugInput = screen.getByLabelText("Slug") as HTMLInputElement;
    // Browsers compile HTML5 input patterns with the `v` flag.
    const re = new RegExp(`^(?:${slugInput.pattern})$`, "v");
    expect(re.test("ai-enablement-1")).toBe(true);
    expect(re.test("bad\\slash")).toBe(false);

    await user.type(screen.getByLabelText("Name"), "AI Enablement!");
    expect(slugInput.value).toBe("ai-enablement");
  });
});

describe("RoleDetail", () => {
  it("renders read-only views for team members without fetching admin endpoints", async () => {
    const api = mockApi({
      "GET /api/v1/console/roles/role_1": { data: roleDetailFixture },
      "GET /api/v1/console/roles/role_1/grants": apiResponse(500, { error: { message: "grants unavailable" } }),
    });

    renderRoute(<RoleDetailPage />, {
      path: "/console/roles/:id",
      url: "/console/roles/role_1",
      me: operatorMe({ nav: { ...operatorMe().nav, teams: true } }),
    });

    expect(await screen.findByRole("heading", { name: "Checkout" })).toBeInTheDocument();
    expect(screen.getByText("Checkout Team")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Edit" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Grant secret" })).not.toBeInTheDocument();
    expect(await screen.findByText(/grants unavailable/)).toBeInTheDocument();
    expect(api.calls("GET /api/v1/console/secrets")).toHaveLength(0);
  });
});
