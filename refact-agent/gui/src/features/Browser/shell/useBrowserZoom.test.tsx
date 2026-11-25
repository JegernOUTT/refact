import { afterEach, describe, expect, it } from "vitest";
import { act } from "react-dom/test-utils";
import { screen } from "../../../utils/test-utils";
import { createShellCommandBus, ShellCommandsContext } from "./shellCommands";
import { renderWithShell } from "./testUtils";
import { useBrowserZoomPreference } from "./useBrowserZoom";

function Preference({
  projectId = "p",
  url,
  override = false,
}: {
  projectId?: string;
  url: string;
  override?: boolean;
}) {
  const zoom = useBrowserZoomPreference(projectId, url, override);
  return <output aria-label="Zoom preference">{zoom}</output>;
}

const zoom = () => screen.getByLabelText("Zoom preference");
afterEach(() => localStorage.clear());

describe("browser zoom preference", () => {
  it("shares zoom within an origin, persists across mounts, and isolates each project", () => {
    const commands = createShellCommandBus();
    const show = (url: string, projectId?: string) =>
      renderWithShell(<Preference url={url} projectId={projectId} />, {
        commands,
      });
    const first = show("https://a.example/path");
    act(() => {
      commands.dispatch("zoomIn");
      commands.dispatch("zoomIn");
    });
    expect(zoom()).toHaveTextContent(/^1.25$/);
    first.unmount();
    const sameOrigin = show("https://a.example/elsewhere");
    expect(zoom()).toHaveTextContent(/^1.25$/);
    sameOrigin.unmount();
    const otherOrigin = show("https://a.example:444/elsewhere");
    expect(zoom()).toHaveTextContent(/^1$/);
    otherOrigin.unmount();
    const otherProject = show(
      "https://a.example/elsewhere",
      "different-project",
    );
    expect(zoom()).toHaveTextContent(/^1$/);
    otherProject.unmount();
    show("https://a.example/elsewhere");
    expect(zoom()).toHaveTextContent(/^1.25$/);
    act(() => {
      commands.dispatch("zoomReset");
    });
    expect(zoom()).toHaveTextContent(/^1$/);
  });

  it("restores zoom after same-tab navigation and evicts the least-recently-used origin", () => {
    const commands = createShellCommandBus();
    const at = (index: number) => (
      <ShellCommandsContext.Provider value={commands}>
        <Preference url={`https://${index}.example/`} />
      </ShellCommandsContext.Provider>
    );
    const view = renderWithShell(at(0));
    const increase = () =>
      act(() => {
        commands.dispatch("zoomIn");
      });
    increase();
    for (let index = 1; index < 128; index += 1) {
      view.rerender(at(index));
      increase();
    }
    view.rerender(at(0));
    expect(zoom()).toHaveTextContent(/^1.1$/);
    view.rerender(at(128));
    expect(zoom()).toHaveTextContent(/^1$/);
    increase();
    view.rerender(at(1));
    expect(zoom()).toHaveTextContent(/^1$/);
    view.rerender(at(0));
    expect(zoom()).toHaveTextContent(/^1.1$/);
  });

  it("does not change a remembered zoom during a tool override", () => {
    const commands = createShellCommandBus();
    const show = (override: boolean) =>
      renderWithShell(
        <Preference url="https://a.example/" override={override} />,
        { commands },
      );
    const enabled = show(false);
    act(() => {
      commands.dispatch("zoomIn");
    });
    enabled.unmount();
    show(true);
    act(() => {
      expect(commands.dispatch("zoomIn")).toBe(false);
      expect(commands.dispatch("zoomOut")).toBe(false);
      expect(commands.dispatch("zoomReset")).toBe(false);
    });
    expect(zoom()).toHaveTextContent(/^1.1$/);
  });
});
