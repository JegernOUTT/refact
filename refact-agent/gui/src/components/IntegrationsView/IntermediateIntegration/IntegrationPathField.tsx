import React from "react";
import * as RadioGroupPrimitive from "@radix-ui/react-radio-group";
import { CircleHelp } from "lucide-react";

import { type ProjectLabelInfo } from "../../../utils/createProjectLabelsWithConflictMarkers";
import { Icon, Tooltip } from "../../ui";
import styles from "./IntermediateIntegration.module.css";

export type IntegrationPathFieldProps = {
  configPath: string;
  projectPath: string;
  projectLabels: ProjectLabelInfo[];
  shouldBeFormatted: boolean;
  globalLabel?: string;
};

export const IntegrationPathField: React.FC<IntegrationPathFieldProps> = ({
  configPath,
  projectPath,
  projectLabels,
  shouldBeFormatted,
  globalLabel = "Global, available for all projects",
}) => {
  if (!shouldBeFormatted) {
    return (
      <span className={styles.pathOption}>
        <RadioGroupPrimitive.Item
          value={configPath}
          className={styles.pathRadio}
        >
          <RadioGroupPrimitive.Indicator
            className={styles.pathRadioIndicator}
          />
        </RadioGroupPrimitive.Item>{" "}
        {globalLabel}
      </span>
    );
  }

  const projectInfo = projectLabels.find((info) => info.path === projectPath);

  if (!projectInfo) {
    return (
      <span className={styles.pathOption}>
        <RadioGroupPrimitive.Item
          value={configPath}
          className={styles.pathRadio}
        >
          <RadioGroupPrimitive.Indicator
            className={styles.pathRadioIndicator}
          />
        </RadioGroupPrimitive.Item>{" "}
        {projectPath}
      </span>
    );
  }

  const content = (
    <span className={styles.pathOption}>
      <RadioGroupPrimitive.Item value={configPath} className={styles.pathRadio}>
        <RadioGroupPrimitive.Indicator className={styles.pathRadioIndicator} />
      </RadioGroupPrimitive.Item>{" "}
      {projectInfo.label}
    </span>
  );

  if (projectInfo.hasConflict) {
    return (
      <span className={styles.pathOption}>
        {content}
        <Tooltip>
          <Tooltip.Trigger asChild>
            <span
              className={styles.pathHelp}
              tabIndex={0}
              role="img"
              aria-label="Full project path"
            >
              <Icon icon={CircleHelp} size="sm" tone="muted" />
            </span>
          </Tooltip.Trigger>
          <Tooltip.Content side="right">
            Full project path:
            <br />
            {projectInfo.fullPath}
          </Tooltip.Content>
        </Tooltip>
      </span>
    );
  }

  return content;
};
