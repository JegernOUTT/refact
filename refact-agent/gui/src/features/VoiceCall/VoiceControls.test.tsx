import { describe, expect, it, vi } from "vitest";
import { render, screen } from "../../utils/test-utils";
import { VoiceBar, VoiceStart, type VoiceView } from "./VoiceControls";

function voice(overrides: Partial<VoiceView> = {}): VoiceView {
  return {
    phase: "listening",
    muted: false,
    speakerMuted: false,
    paused: false,
    level: 0.4,
    elapsed: 65,
    captions: false,
    disabled: false,
    start: vi.fn(),
    end: vi.fn(),
    mute: vi.fn(),
    toggleSpeaker: vi.fn(),
    interrupt: vi.fn(),
    toggleCaptions: vi.fn(),
    ...overrides,
  };
}

const button = (name: string) => screen.getByRole("button", { name });
const captions = () => screen.getByRole("switch", { name: "Live captions" });

describe("VoiceStart", () => {
  it("discloses sharing and automatic handoff before explicit start, without submitting the composer", async () => {
    const view = voice({ phase: "idle" });
    const submit = vi.fn();
    const onOpenChange = vi.fn();
    const { user } = render(
      <form onSubmit={submit}>
        <VoiceStart view={view} onOpenChange={onOpenChange} />
      </form>,
    );
    const trigger = button("Voice");
    expect(screen.getByText("Voice")).toHaveAttribute("data-shrink-at", "1");
    await user.click(trigger);
    expect(trigger).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByRole("dialog", { name: "Codex Voice" })).toBeVisible();
    expect(
      screen.getByText(/local Codex CLI signed in with ChatGPT/),
    ).toHaveTextContent(/speech goes to OpenAI.*ChatGPT plan limits/);
    expect(
      screen.getByText(/Final transcripts are saved in this chat/),
    ).toHaveTextContent(
      /requests are sent here automatically.*replies go to OpenAI to be read aloud.*\/ or @ commands wait for your confirmation/,
    );
    expect(onOpenChange).toHaveBeenCalledWith(true);
    expect(captions()).not.toBeChecked();
    await user.click(captions());
    expect(view.toggleCaptions).toHaveBeenCalledOnce();
    expect(view.start).not.toHaveBeenCalled();
    await user.click(button("Start voice"));
    expect(view.start).toHaveBeenCalledOnce();
    expect(onOpenChange.mock.calls).toEqual([[true], [false]]);
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(submit).not.toHaveBeenCalled();
  });

  it("dismisses without starting and unpins even if disabled or removed while open", async () => {
    const view = voice({ phase: "idle" });
    const onOpenChange = vi.fn();
    const setup = (disabled: boolean) => (
      <VoiceStart view={{ ...view, disabled }} onOpenChange={onOpenChange} />
    );
    const { user, rerender, unmount } = render(setup(false));
    await user.click(button("Voice"));
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    await user.click(button("Voice"));
    rerender(setup(true));
    expect(button("Voice")).toBeDisabled();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    rerender(setup(false));
    await user.click(button("Voice"));
    unmount();
    expect(onOpenChange.mock.calls.flat()).toEqual([
      true,
      false,
      true,
      false,
      true,
      false,
    ]);
    expect(view.start).not.toHaveBeenCalled();
  });
});

describe("VoiceBar", () => {
  it("reflects independent microphone and speaker states and never submits the composer", async () => {
    const view = voice();
    const submit = vi.fn();
    const bar = (state: VoiceView) => (
      <form onSubmit={submit}>
        <VoiceBar view={state} />
      </form>
    );
    const { user, rerender } = render(bar(view));
    expect(screen.getByRole("timer")).toHaveTextContent("01:05");
    expect(screen.getByRole("status")).toHaveTextContent("Listening");
    expect(
      screen.queryByRole("button", { name: "Interrupt spoken reply" }),
    ).not.toBeInTheDocument();
    await user.click(button("Mute microphone"));
    expect(view.mute).toHaveBeenCalledOnce();
    expect(view.toggleSpeaker).not.toHaveBeenCalled();
    rerender(bar({ ...view, muted: true }));
    expect(screen.getByRole("status")).toHaveTextContent("Muted");
    expect(button("Mute microphone")).toHaveAttribute("aria-pressed", "true");
    await user.click(button("Mute microphone"));
    await user.click(button("Mute speaker"));
    expect(view.toggleSpeaker).toHaveBeenCalledOnce();
    rerender(bar({ ...view, speakerMuted: true, phase: "speaking" }));
    expect(screen.getByRole("status")).toHaveTextContent("Speaking");
    expect(button("Mute speaker")).toHaveAttribute("aria-pressed", "true");
    await user.click(button("Mute speaker"));
    await user.click(button("Interrupt spoken reply"));
    expect(view.interrupt).toHaveBeenCalledOnce();
    expect(view.end).not.toHaveBeenCalled();
    await user.click(button("End voice"));
    expect(view.end).toHaveBeenCalledOnce();
    expect(submit).not.toHaveBeenCalled();
  });

  it("shows only enabled live captions for the current speaker and exposes the toggle mid-call", async () => {
    const view = voice({
      caption: { role: "user", text: "Where is the test?" },
    });
    const { user, rerender } = render(<VoiceBar view={view} />);
    expect(screen.queryByText("Where is the test?")).not.toBeInTheDocument();
    await user.click(button("Listening, voice options"));
    expect(screen.getByRole("dialog", { name: "Codex Voice" })).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Start voice" }),
    ).not.toBeInTheDocument();
    await user.click(captions());
    expect(view.toggleCaptions).toHaveBeenCalledOnce();
    rerender(<VoiceBar view={{ ...view, captions: true }} />);
    expect(captions()).toBeChecked();
    await user.click(button("Close voice options"));
    expect(screen.getByText("You")).toBeVisible();
    expect(screen.getByText("Where is the test?")).toBeVisible();
    rerender(
      <VoiceBar
        view={{
          ...view,
          phase: "speaking",
          captions: true,
          caption: { role: "assistant", text: "In the same folder." },
        }}
      />,
    );
    expect(screen.getByText("Codex")).toBeVisible();
    expect(screen.getByText("In the same folder.")).toBeVisible();
    expect(screen.queryByText("Where is the test?")).not.toBeInTheDocument();
  });

  it("blocks microphone changes while connecting or paused but keeps End available", async () => {
    const view = voice({ phase: "connecting" });
    const { user, rerender } = render(<VoiceBar view={view} />);
    expect(screen.getByRole("status")).toHaveTextContent("Connecting");
    expect(button("Mute microphone")).toBeDisabled();
    expect(button("End voice")).toBeEnabled();
    rerender(
      <VoiceBar
        view={{ ...view, phase: "speaking", muted: true, paused: true }}
      />,
    );
    expect(screen.getByRole("status")).toHaveTextContent("Paused");
    expect(button("Microphone paused")).toBeDisabled();
    expect(
      screen.queryByRole("button", { name: "Interrupt spoken reply" }),
    ).not.toBeInTheDocument();
    await user.click(button("End voice"));
    expect(view.end).toHaveBeenCalledOnce();
  });

  it("keeps disconnect errors actionable without allowing a disabled retry", async () => {
    const view = voice({
      phase: "disconnected",
      error: "Microphone access was denied.",
      disabled: true,
    });
    const { user, rerender } = render(<VoiceBar view={view} />);
    expect(screen.getByRole("status")).toHaveTextContent("Disconnected");
    expect(screen.getByRole("alert")).toHaveTextContent(
      "Microphone access was denied.",
    );
    expect(
      screen.queryByRole("button", { name: "Mute microphone" }),
    ).not.toBeInTheDocument();
    expect(button("Retry")).toBeDisabled();
    await user.click(button("Retry"));
    expect(view.start).not.toHaveBeenCalled();
    rerender(<VoiceBar view={{ ...view, disabled: false }} />);
    await user.click(button("Retry"));
    expect(view.start).toHaveBeenCalledOnce();
    await user.click(button("Dismiss"));
    expect(view.end).toHaveBeenCalledOnce();
  });
});
