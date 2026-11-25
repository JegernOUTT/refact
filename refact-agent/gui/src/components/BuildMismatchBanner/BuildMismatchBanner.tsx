import React, { useCallback, useState } from "react";
import { Flex, Text } from "@radix-ui/themes";
import { Callout } from "../Callout";
import { Button } from "../ui";
import { detectBuildMismatch } from "./buildMismatch";
import styles from "./BuildMismatchBanner.module.css";

export const BuildMismatchBanner: React.FC = () => {
  const [mismatch] = useState(detectBuildMismatch);

  const reload = useCallback(() => {
    window.location.reload();
  }, []);

  if (!mismatch) return null;

  return (
    <div className={styles.region}>
      <Callout
        type="warning"
        role="alert"
        preventClose
        className={styles.banner}
        data-element="build-mismatch-banner"
      >
        <Flex direction="column" align="start" gap="2">
          <Text as="span">
            The Refact UI was updated while this page was open. Reload to finish
            updating.
          </Text>
          <Button variant="soft" size="sm" onClick={reload}>
            Reload
          </Button>
        </Flex>
      </Callout>
    </div>
  );
};
