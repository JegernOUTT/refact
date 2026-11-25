import { createRef, useState } from "react";
import { screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { render } from "../../../utils/test-utils";
import { Combobox } from "./Combobox";

it("can render ranked external matches with controlled visibility and report the active option on a key", async () => {
  const action = vi.fn();
  const input = createRef<HTMLInputElement>();
  const change = vi.fn();
  const choose = vi.fn();
  function Harness() {
    const [open, setOpen] = useState(false);
    return (
      <>
        <button
          onClick={() => {
            input.current?.focus();
            setOpen(true);
          }}
        >
          Open matches
        </button>
        <Combobox
          aria-label="Search"
          inputRef={input}
          value="query"
          onValueChange={change}
          onSelect={choose}
          items={[{ value: "unrelated", label: "A ranked result" }]}
          open={open}
          onOpenChange={setOpen}
          filterItems={false}
          unstyledControl
          selectValueOnClick={false}
          onInputKeyDown={(event, item) => {
            if (event.key === "Delete") action(item?.value);
          }}
        />
      </>
    );
  }
  const { user } = render(<Harness />);
  expect(screen.queryByRole("option")).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "Open matches" }));
  expect(screen.getByRole("combobox", { name: "Search" })).toHaveFocus();
  expect(
    await screen.findByRole("option", { name: "A ranked result" }),
  ).toBeInTheDocument();
  await user.keyboard("{ArrowDown}{Delete}");
  expect(action).toHaveBeenCalledWith("unrelated");
  await user.keyboard("{Escape}");
  expect(screen.queryByRole("option")).not.toBeInTheDocument();
  expect(
    screen
      .getByRole("combobox", { name: "Search" })
      .parentElement?.querySelector("svg"),
  ).toBeNull();
  await user.click(screen.getByRole("button", { name: "Open matches" }));
  await user.click(screen.getByRole("option", { name: "A ranked result" }));
  expect(choose).toHaveBeenCalledWith(
    expect.objectContaining({ value: "unrelated" }),
  );
  expect(change).not.toHaveBeenCalled();
  expect(input.current).toHaveValue("query");
});
