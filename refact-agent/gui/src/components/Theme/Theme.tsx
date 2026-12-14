import React, { useMemo } from "react";
import { Theme as RadixTheme } from "@radix-ui/themes";
import "@radix-ui/themes/styles.css";
import "../../styles/tokens.css";
import "../../styles/base.css";
import "../../styles/glass.css";
import "../../styles/motion.css";
import "../../styles/responsive.css";
import "../../styles/scrollbar.css";
import "./theme-config.css";
import "../shared/tokens.css";
import { useAppearance } from "../../hooks/useAppearance";
import { useConfig } from "../../hooks/useConfig";
import { TooltipInputProvider } from "../ui/Tooltip/Tooltip";
import {
  ThemePropsContext,
  type ResolvedThemeProps,
} from "./ThemePropsContext";

export type ThemeProps = React.ComponentPropsWithoutRef<typeof RadixTheme>;

export const Theme = React.forwardRef<HTMLDivElement, ThemeProps>(
  (props, ref) => {
    const { host, themeProps } = useConfig();
    const { appearance } = useAppearance();

    const resolved = useMemo<ResolvedThemeProps>(
      () => ({ host, themeProps, appearance }),
      [host, themeProps, appearance],
    );

    return (
      <ThemePropsContext.Provider value={resolved}>
        <TooltipInputProvider>
          <RadixTheme
            {...themeProps}
            {...props}
            ref={ref}
            appearance={appearance}
            data-host={host}
            data-appearance={appearance}
          />
        </TooltipInputProvider>
      </ThemePropsContext.Provider>
    );
  },
);

Theme.displayName = "Theme";
