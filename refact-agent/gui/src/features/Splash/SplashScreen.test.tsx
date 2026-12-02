import { describe, expect, it } from "vitest";
import { screen, within } from "@testing-library/react";
import { render } from "../../utils/test-utils";
import { setUpStore } from "../../app/store";
import { updateConfig } from "../Config/configSlice";
import { SplashScreen } from "./SplashScreen";

describe("startup diagnostics", () => {
  it.each([
    ["backend_connecting", "Connecting to Refact"],
    ["backend_installing", "Setting up Refact"],
  ] as const)(
    "opens diagnostics while %s with no engine",
    async (status, title) => {
      const store = setUpStore();
      store.dispatch(
        updateConfig({ host: "vscode", backendReady: false, lspPort: 0 }),
      );
      const { user } = render(<SplashScreen status={status} />, { store });
      expect(screen.getAllByRole("heading")).toHaveLength(1);
      expect(screen.getByRole("heading", { name: title })).toBeInTheDocument();
      const region = screen.getByRole("status");
      expect(region).toHaveTextContent(title);
      expect(region).not.toHaveAttribute("aria-busy");
      expect(within(region).queryAllByRole("button")).toHaveLength(0);
      expect(screen.getByRole("main")).toBeInTheDocument();
      await user.click(
        screen.getByRole("button", { name: "Open daemon diagnostics" }),
      );
      expect(store.getState().pages.at(-1)).toEqual({ name: "refact daemon" });
      await user.click(
        screen.getByRole("button", { name: "Component versions" }),
      );
      expect(screen.getByText("Plugin UI")).toBeInTheDocument();
      expect(screen.getByText("Project engine")).toBeInTheDocument();
    },
  );

  it("keeps the grace splash calm when the first connection attempt fails", () => {
    const store = setUpStore();
    render(<SplashScreen status="backend_offline" />, { store });
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.queryByText(/not reachable|Connection Problem/i)).toBeNull();
    expect(screen.getAllByRole("heading")).toHaveLength(1);
    expect(
      screen.getByRole("heading", { name: "Connecting to Refact" }),
    ).toBeInTheDocument();
  });
});
