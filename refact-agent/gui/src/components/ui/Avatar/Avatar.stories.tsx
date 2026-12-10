import type { Meta, StoryObj } from "@storybook/react";
import { Fragment } from "react";
import { Avatar, type AvatarSize } from "./Avatar";
import type { AvatarKind } from "./avatarArt";
import styles from "./Avatar.stories.module.css";

const sizes: AvatarSize[] = ["xs", "sm", "md", "lg", "xl"];

const identities: { name: string; kind: AvatarKind }[] = [
  { name: "maria.k", kind: "person" },
  { name: "sam.lee", kind: "person" },
  { name: "alex", kind: "person" },
  { name: "otter-41", kind: "agent" },
  { name: "otter-42", kind: "agent" },
  { name: "falcon-7", kind: "agent" },
];

function AvatarGallery() {
  return (
    <div className={styles.storyShell}>
      {(["light", "dark"] as const).map((appearance) => (
        <section
          className={styles.panel}
          data-appearance={appearance}
          key={appearance}
        >
          <div className={styles.header}>
            <h2 className={styles.title}>{appearance}</h2>
            <p className={styles.description}>
              People get seeded shapes in a rounded square; agents get a
              mirrored pixel glyph in a circle.
            </p>
          </div>
          <div className={styles.grid}>
            <span className={styles.axisLabel}>Name</span>
            {sizes.map((size) => (
              <span className={styles.axisLabel} key={size}>
                {size}
              </span>
            ))}
            {identities.map(({ name, kind }) => (
              <Fragment key={name}>
                <div className={styles.rowLabel}>
                  <Avatar decorative kind={kind} name={name} />
                  <span className={styles.name}>{name}</span>
                  <span className={styles.kind}>{kind}</span>
                </div>
                {sizes.map((size) => (
                  <div className={styles.cell} key={`${name}-${size}`}>
                    <Avatar kind={kind} name={name} size={size} />
                  </div>
                ))}
              </Fragment>
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}

const meta = {
  title: "UI/Avatar",
  component: Avatar,
  parameters: {
    layout: "fullscreen",
  },
} satisfies Meta<typeof Avatar>;

export default meta;

type Story = StoryObj<typeof meta>;

export const PeopleAndAgents: Story = {
  args: {
    name: "maria.k",
    kind: "person",
  },
  render: () => <AvatarGallery />,
};

export const Playground: Story = {
  args: {
    name: "otter-41",
    kind: "agent",
    size: "lg",
  },
};
