import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";

import { apiResponse, mockApi, renderRoute } from "@/test/utils";

import SecretEditPage from "../pages/SecretEdit";
import SecretNewPage from "../pages/SecretNew";

vi.mock("sonner", () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

afterEach(() => {
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

const CREDENTIALS = [
  {
    id: "bcr_alpha",
    foreign_id: "gmail-shared",
    name: "Shared Gmail",
    status: "live",
    provider_email: "ops@example.com",
  },
  {
    id: "bcr_beta",
    foreign_id: null,
    name: "GitHub App",
    status: "bootstrapping",
    provider_email: null,
  },
];

describe("BrokerCredentialField on static secret create page", () => {
  it("renders a typeahead credential dropdown when Token Broker is selected and submits the picked credential ID", async () => {
    const api = mockApi({
      "GET /api/v1/console/broker_credentials": ({ url }: { url: URL }) => {
        const q = (url.searchParams.get("q") ?? "").toLowerCase();
        const filtered = q
          ? CREDENTIALS.filter(
              (c) =>
                (c.name ?? "").toLowerCase().includes(q) ||
                (c.foreign_id ?? "").toLowerCase().includes(q) ||
                c.id.toLowerCase().includes(q),
            )
          : CREDENTIALS;
        return { data: filtered, meta: { page: 1, limit: 200, total: filtered.length, pages: 1 } };
      },
      "POST /api/v1/console/static_secrets": { data: { id: "ssr_new" } },
    });

    renderRoute(<SecretNewPage />, {
      path: "/console/secrets/:kind/new",
      url: "/console/secrets/static/new",
      routes: [{ path: "/console/secrets/:kind/:id", element: <p>saved</p> }],
    });

    await userEvent.type(screen.getByLabelText("Header"), "Authorization");
    await userEvent.click(screen.getByRole("combobox", { name: "Backend" }));
    await userEvent.click(await screen.findByRole("option", { name: "Token Broker" }));

    const picker = screen.getByRole("combobox", { name: "Credential" });
    expect(picker).toHaveTextContent("Select a credential");

    await userEvent.click(picker);
    const search = await screen.findByPlaceholderText("Search credentials");
    expect(await screen.findByText("Shared Gmail")).toBeInTheDocument();
    expect(screen.getByText("GitHub App")).toBeInTheDocument();

    await userEvent.type(search, "gmail");
    await waitFor(() => {
      expect(screen.queryByText("GitHub App")).not.toBeInTheDocument();
    });
    expect(screen.getByText("Shared Gmail")).toBeInTheDocument();

    await userEvent.click(screen.getByText("Shared Gmail"));
    expect(picker).toHaveTextContent("Shared Gmail (bcr_alpha)");

    await userEvent.click(screen.getByRole("button", { name: "Create secret" }));
    expect(await screen.findByText("saved")).toBeInTheDocument();

    const posts = api.calls("POST /api/v1/console/static_secrets");
    expect(posts).toHaveLength(1);
    expect(posts[0]?.body).toMatchObject({
      data: {
        source: {
          source_type: "token_broker",
          config: { credential_id: "bcr_alpha" },
        },
      },
    });
  });

  it("shows an error alert in the dropdown when loading credentials fails", async () => {
    mockApi({
      "GET /api/v1/console/broker_credentials": apiResponse(500, { error: { message: "boom" } }),
    });

    renderRoute(<SecretNewPage />, {
      path: "/console/secrets/:kind/new",
      url: "/console/secrets/static/new",
    });

    await userEvent.click(screen.getByRole("combobox", { name: "Backend" }));
    await userEvent.click(await screen.findByRole("option", { name: "Token Broker" }));
    await userEvent.click(screen.getByRole("combobox", { name: "Credential" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(/Could not load credentials: boom/);
  });

  it("resolves and displays the saved credential title when editing an existing token_broker secret", async () => {
    mockApi({
      "GET /api/v1/console/secrets/static/ssr_1": {
        data: {
          id: "ssr_1",
          kind: "static",
          kind_label: "Static",
          foreign_id: "gmail-token",
          name: "Gmail token",
          description: null,
          labels: {},
          managed_by: null,
          grants: [],
          role_grants: [],
          created_at: "2026-01-01T00:00:00Z",
          updated_at: "2026-01-01T00:00:00Z",
        },
      },
      "GET /api/v1/console/static_secrets/ssr_1": {
        data: {
          id: "ssr_1",
          foreign_id: "gmail-token",
          name: "Gmail token",
          description: null,
          labels: {},
          kind: "custom",
          inject_config: { header: "Authorization", formatter: "Bearer {{ .Value }}" },
          replace_config: null,
          source: { source_type: "token_broker", config: { credential_id: "bcr_alpha" } },
          rules: [],
          created_at: "2026-01-01T00:00:00Z",
          updated_at: "2026-01-01T00:00:00Z",
        },
      },
      "GET /api/v1/console/broker_credentials": ({ url }: { url: URL }) => {
        const q = (url.searchParams.get("q") ?? "").toLowerCase();
        const filtered = q ? CREDENTIALS.filter((c) => c.id.toLowerCase() === q) : CREDENTIALS;
        return { data: filtered, meta: { page: 1, limit: 200, total: filtered.length, pages: 1 } };
      },
    });

    renderRoute(<SecretEditPage />, {
      path: "/console/secrets/:kind/:id/edit",
      url: "/console/secrets/static/ssr_1/edit",
    });

    const picker = await screen.findByRole("combobox", { name: "Credential" });
    await waitFor(() => {
      expect(picker).toHaveTextContent("Shared Gmail (bcr_alpha)");
    });
  });
});
