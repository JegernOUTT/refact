import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, test, vi } from "vitest";
import { SkillAuthorEditorTests } from "./SkillAuthorEditorTests";

const { evaluate, save } = vi.hoisted(() => ({
  evaluate: vi.fn(),
  save: vi.fn(),
}));
vi.mock("../../../services/refact/extensions", () => ({
  useEvaluateSkillMutation: () => [evaluate],
  useSaveSkillMutation: () => [save],
}));
vi.mock("../../../hooks/useAppSelector", () => ({
  useAppSelector: () => ({ chat_models: { "test/model": { enabled: true } } }),
}));

const content =
  "---\nname: review\ndescription: review rust code\n---\nUnsaved draft";

function editor(content: string) {
  return (
    <SkillAuthorEditorTests
      name="review"
      draftId="buddy-draft"
      draft={{ kind: "raw", content }}
      installedContent="Installed"
      shipped={false}
    />
  );
}

function addPrompt() {
  fireEvent.click(screen.getByRole("button", { name: "Add positive prompt" }));
  fireEvent.change(screen.getByRole("textbox", { name: "Positive prompt 1" }), {
    target: { value: "review rust code" },
  });
}

test("submits the unsaved Buddy snapshot to the offline lane without saving", async () => {
  const reset = vi.fn();
  evaluate.mockReturnValueOnce({
    abort: vi.fn(),
    reset,
    unwrap: () =>
      Promise.resolve({ report: { variants: [], comparisons: [] } }),
  });
  render(editor(content));
  addPrompt();
  expect(screen.queryByRole("button", { name: "Run Live" })).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Run Offline" }));
  expect(evaluate).toHaveBeenLastCalledWith({
    name: "review",
    body: {
      cases: [
        { id: "positive-1", prompt: "review rust code", should_trigger: true },
      ],
      include_baseline: false,
      draft: { kind: "raw", content },
      draft_id: "buddy-draft",
      live: undefined,
    },
  });
  await waitFor(() => expect(reset).toHaveBeenCalledOnce());
  expect(
    screen.getByRole("region", { name: "Offline results" }),
  ).toBeInTheDocument();
  expect(save).not.toHaveBeenCalled();
});

test("cancels an in-flight comparison when the unsaved snapshot changes", () => {
  const abort = vi.fn();
  const reset = vi.fn();
  evaluate.mockReturnValueOnce({
    abort,
    reset,
    unwrap: () => new Promise(() => undefined),
  });
  const { rerender } = render(editor(content));
  addPrompt();
  fireEvent.click(screen.getByRole("button", { name: "Run Offline" }));
  expect(
    screen.getByRole("button", { name: "Cancel run" }),
  ).toBeInTheDocument();
  rerender(editor(`${content} edited`));
  expect(abort).toHaveBeenCalledOnce();
  expect(reset).toHaveBeenCalledOnce();
  rerender(editor(content));
  expect(screen.queryByRole("button", { name: "Cancel run" })).toBeNull();
  expect(screen.getByRole("button", { name: "Run Offline" })).toBeEnabled();
});
