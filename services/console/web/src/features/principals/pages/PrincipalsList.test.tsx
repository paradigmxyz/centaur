import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { createMemoryRouter, RouterProvider, useSearchParams } from "react-router";
import { describe, expect, it } from "vitest";

import { parseKindParams } from "../principal-kinds";
import { PrincipalFilters } from "./PrincipalsList";

function Harness() {
  const [params] = useSearchParams();
  return <PrincipalFilters q={params.get("q") ?? ""} kinds={parseKindParams(params)} />;
}

function renderFilters(url: string) {
  const router = createMemoryRouter([{ path: "/console/principals", element: <Harness /> }], {
    initialEntries: [url],
  });
  render(<RouterProvider router={router} />);
  return router;
}

describe("parseKindParams", () => {
  it("ignores unknown kinds, deduplicates, and returns canonical order", () => {
    const params = new URLSearchParams("kind=bot&kind=nope&kind=user&kind=bot");
    expect(parseKindParams(params)).toEqual(["user", "bot"]);
  });
});

describe("PrincipalFilters", () => {
  it("toggles multiple kind checkboxes in the dropdown and resets page", async () => {
    const user = userEvent.setup();
    const router = renderFilters("/console/principals?q=alice&page=3");

    const trigger = screen.getByRole("button", { name: "Filter principals by kind" });
    await user.click(trigger);

    const userCheckbox = screen.getByRole("checkbox", { name: "User" });
    const channelCheckbox = screen.getByRole("checkbox", { name: "Slack channel" });
    expect(userCheckbox).not.toBeChecked();

    await user.click(userCheckbox);
    expect(router.state.location.search).toBe("?q=alice&kind=user");
    expect(screen.getByRole("checkbox", { name: "User" })).toBeChecked();
    expect(trigger).toHaveTextContent("User");

    await user.click(channelCheckbox);
    expect(router.state.location.search).toBe("?q=alice&kind=user&kind=slack_channel");
    expect(trigger).toHaveTextContent("2 selected");

    await user.click(screen.getByRole("checkbox", { name: "User" }));
    expect(router.state.location.search).toBe("?q=alice&kind=slack_channel");
    expect(trigger).toHaveTextContent("Slack channel");
  });

  it("clears only kind filters from the dropdown and clears all filters from the bar", async () => {
    const user = userEvent.setup();
    const router = renderFilters("/console/principals?q=alice&kind=user&kind=bot&page=2");

    await user.click(screen.getByRole("button", { name: "Filter principals by kind" }));
    await user.click(screen.getByRole("button", { name: "Clear selection" }));
    expect(router.state.location.search).toBe("?q=alice");

    await user.click(screen.getByRole("checkbox", { name: "Bot" }));
    expect(router.state.location.search).toBe("?q=alice&kind=bot");

    await user.click(screen.getByRole("button", { name: "Clear" }));
    expect(router.state.location.search).toBe("");
  });

  it("preserves selected kinds when submitting a search query", async () => {
    const user = userEvent.setup();
    const router = renderFilters("/console/principals?kind=workflow&page=4");

    const search = screen.getByRole("searchbox", { name: "Search principals" });
    await user.type(search, "deploy");
    await user.click(screen.getByRole("button", { name: "Search" }));

    expect(router.state.location.search).toBe("?kind=workflow&q=deploy");
  });
});
