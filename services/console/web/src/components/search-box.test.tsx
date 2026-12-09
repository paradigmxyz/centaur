import { fireEvent, render, screen } from "@testing-library/react";
import { createMemoryRouter, RouterProvider } from "react-router";
import { describe, expect, it } from "vitest";

import { SearchBox } from "@/components/search-box";

function renderSearchBox(url: string, props?: { param?: string; pageParam?: string }) {
  const router = createMemoryRouter(
    [
      {
        path: "/principals/prn_1",
        element: (
          <SearchBox
            param={props?.param}
            pageParam={props?.pageParam}
            placeholder="Search names or foreign IDs"
            label="Search effective grants"
          />
        ),
      },
    ],
    { initialEntries: [url] },
  );
  render(<RouterProvider router={router} />);
  return router;
}

describe("SearchBox", () => {
  it("sets its custom param and resets only its pageParam", () => {
    const router = renderSearchBox("/principals/prn_1?grants_page=2&effective_grants_page=3", {
      param: "effective_grants_q",
      pageParam: "effective_grants_page",
    });

    const input = screen.getByRole("searchbox", { name: "Search effective grants" });
    fireEvent.change(input, { target: { value: "  github  " } });
    fireEvent.submit(screen.getByRole("search"));

    expect(router.state.location.search).toBe("?grants_page=2&effective_grants_q=github");
  });

  it("clears its param and resets its pageParam while keeping other params", () => {
    const router = renderSearchBox("/principals/prn_1?grants_page=2&effective_grants_page=4&effective_grants_q=github", {
      param: "effective_grants_q",
      pageParam: "effective_grants_page",
    });

    fireEvent.click(screen.getByRole("button", { name: "Clear" }));

    expect(router.state.location.search).toBe("?grants_page=2");
  });
});
