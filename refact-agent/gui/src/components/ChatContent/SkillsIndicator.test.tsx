import { describe, test, expect } from "vitest";
import { render } from "../../utils/test-utils";
import { SkillsIndicator } from "./SkillsIndicator";
import type { RootState } from "../../app/store";
import {
  topicKeyId,
  type ProjectionFrame,
} from "../../services/refact/eventBus/protocol";

function makeSkillsState(data: {
  skills_available: number;
  skills_included: string[];
  skills_enabled: boolean;
  active_skill: string | null;
}): Partial<RootState> {
  const frame: ProjectionFrame = {
    v: 1,
    topic: "chat.skills",
    scope: { kind: "project", project_id: "fixture", chat_id: "test-chat-id" },
    epoch: "test",
    seq: "0",
    subscription_revision: 1,
    type: "snapshot",
    payload: data,
  };
  return {
    eventBus: {
      status: "connected",
      identity: { kind: "worker", project_id: "fixture", instance_id: "test" },
      byKey: { [topicKeyId(frame)]: { frame } },
    },
  };
}

describe("SkillsIndicator", () => {
  test("renders null when no skills available and no active skill", () => {
    const preloadedState = makeSkillsState({
      skills_available: 0,
      skills_included: [],
      skills_enabled: false,
      active_skill: null,
    });

    const { queryByTestId } = render(
      <SkillsIndicator chatId="test-chat-id" />,
      {
        preloadedState,
      },
    );
    expect(queryByTestId("chat-skills-indicator")).toBeNull();
  });

  test("clicking navigates to extensions page", async () => {
    const preloadedState = makeSkillsState({
      skills_available: 3,
      skills_included: [],
      skills_enabled: true,
      active_skill: null,
    });

    const { getByRole, store, user } = render(
      <SkillsIndicator chatId="test-chat-id" />,
      { preloadedState },
    );

    const manage = getByRole("button", { name: "Manage skills" });
    await user.click(manage);

    const pages = store.getState().pages;
    const lastPage = pages[pages.length - 1];
    expect(lastPage).toEqual({ name: "extensions", tab: "skills" });
  });

  test("renders the active skill name and the available count", () => {
    const preloadedState = makeSkillsState({
      skills_available: 3,
      skills_included: [],
      skills_enabled: true,
      active_skill: "review-skill",
    });

    const { getByRole, getByText } = render(
      <SkillsIndicator chatId="test-chat-id" />,
      { preloadedState },
    );

    expect(getByRole("button", { name: "Manage skills" })).toBeTruthy();
    expect(getByText("review-skill")).toBeTruthy();
    expect(getByText(/3 available/)).toBeTruthy();
    expect(
      getByText("review-skill is active, 3 skills available"),
    ).toBeTruthy();
  });

  test("renders only available count when no active skill", () => {
    const preloadedState = makeSkillsState({
      skills_available: 4,
      skills_included: [],
      skills_enabled: true,
      active_skill: null,
    });

    const { getByRole, getByText, queryByText } = render(
      <SkillsIndicator chatId="test-chat-id" />,
      { preloadedState },
    );

    expect(getByRole("button", { name: "Manage skills" })).toBeTruthy();
    expect(getByText("Skills")).toBeTruthy();
    expect(getByText(/4 available/)).toBeTruthy();
    expect(queryByText(/is active/)).toBeNull();
  });
});
