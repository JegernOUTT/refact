import { navigate } from "@storybook/addon-links";
import type { Meta, StoryObj } from "@storybook/react";
import { useState } from "react";

import { Flex, Text } from "../../components/ui";
import { MultiuserWalkthrough } from "./preview/MultiuserWalkthrough";
import { SignInForm, type SignInFormProps } from "./SignInForm";

function SignInPreview(props: SignInFormProps) {
  const [blocked, setBlocked] = useState(false);

  return (
    <Flex
      direction="column"
      gap="3"
      onSubmitCapture={(event) => {
        event.preventDefault();
        setBlocked(true);
      }}
    >
      <Text align="center" as="p" color="gray" size="1">
        Storybook preview of the multi-user sign-in screen. This is not a login
        service.
      </Text>
      {blocked && (
        <Text align="center" as="p" role="status" weight="medium">
          Preview only: sign-in was blocked. No account was checked and no
          request was submitted.
        </Text>
      )}
      <SignInForm {...props} />
    </Flex>
  );
}

const meta = {
  title: "Multi-user/Sign in",
  component: SignInForm,
  args: { failed: false },
  render: (args) => <SignInPreview {...args} />,
} satisfies Meta<typeof SignInForm>;

export default meta;
type Story = StoryObj<typeof meta>;

export const Default: Story = {};

export const LoginError: Story = {
  args: { failed: true },
};

export const Walkthrough: Story = {
  name: "Join, reset, users and sharing",
  parameters: { controls: { disable: true } },
  render: () => (
    <div
      onClick={(event) => {
        if (
          event.target instanceof Element &&
          event.target.closest('a[href="#/sign-in"]')
        ) {
          event.preventDefault();
          navigate({ kind: meta.title, story: "Default" });
        }
      }}
    >
      <MultiuserWalkthrough />
    </div>
  ),
};
