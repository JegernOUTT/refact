import React from "react";
import * as DropdownMenuPrimitive from "@radix-ui/react-dropdown-menu";
import { Anchor as MenuAnchor } from "@radix-ui/react-menu";
import classNames from "classnames";

import { Portal } from "../../Portal";
import { useIsInsideModalOverlay } from "../ModalOverlayContext";
import { overlayStyle } from "../overlayTypes";
import type {
  AnchoredOverlayContentProps,
  OverlayRootProps,
} from "../overlayTypes";
import styles from "./Menu.module.css";

export interface MenuProps extends OverlayRootProps {
  modal?: boolean;
}
export type MenuTriggerProps = DropdownMenuPrimitive.DropdownMenuTriggerProps;
export type MenuContentProps = AnchoredOverlayContentProps &
  Pick<DropdownMenuPrimitive.DropdownMenuContentProps, "onCloseAutoFocus">;
export type MenuItemProps = DropdownMenuPrimitive.DropdownMenuItemProps;
export type MenuLabelProps = DropdownMenuPrimitive.DropdownMenuLabelProps;
export type MenuSeparatorProps =
  DropdownMenuPrimitive.DropdownMenuSeparatorProps;

const useDropdownScope = DropdownMenuPrimitive.createDropdownMenuScope();
const AnchorScope =
  React.createContext<
    ReturnType<typeof useDropdownScope>["__scopeDropdownMenu"]
  >(undefined);

const MenuRoot: React.FC<MenuProps> = ({
  modal = true,
  children,
  ...props
}) => {
  const scope = useDropdownScope(undefined);
  return (
    <AnchorScope.Provider value={scope.__scopeDropdownMenu}>
      <DropdownMenuPrimitive.Root modal={modal} {...scope} {...props}>
        {children}
      </DropdownMenuPrimitive.Root>
    </AnchorScope.Provider>
  );
};

function VirtualMenuAnchor(props: React.ComponentProps<typeof MenuAnchor>) {
  const scope = { __scopeMenu: React.useContext(AnchorScope) };
  return <MenuAnchor {...props} {...scope} />;
}

function useMenuScope() {
  return { __scopeDropdownMenu: React.useContext(AnchorScope) };
}

const MenuTrigger = React.forwardRef<HTMLButtonElement, MenuTriggerProps>(
  (props, ref) => {
    const scope = useMenuScope();
    return <DropdownMenuPrimitive.Trigger ref={ref} {...props} {...scope} />;
  },
);

const MenuContent = React.forwardRef<HTMLDivElement, MenuContentProps>(
  (
    {
      className,
      maxWidth,
      maxHeight,
      side = "bottom",
      align = "start",
      sideOffset = 8,
      collisionPadding = 12,
      onCloseAutoFocus,
      children,
    },
    ref,
  ) => {
    const isInsideModalOverlay = useIsInsideModalOverlay();
    const scope = useMenuScope();

    return (
      <DropdownMenuPrimitive.Portal container={document.body} {...scope}>
        <Portal>
          <DropdownMenuPrimitive.Content
            {...scope}
            ref={ref}
            side={side}
            align={align}
            sideOffset={sideOffset}
            collisionPadding={collisionPadding}
            onCloseAutoFocus={onCloseAutoFocus}
            className={classNames(
              styles.content,
              isInsideModalOverlay && styles.contentInModal,
              "rf-popover-motion",
              className,
            )}
            style={overlayStyle(maxWidth, maxHeight)}
          >
            {children}
          </DropdownMenuPrimitive.Content>
        </Portal>
      </DropdownMenuPrimitive.Portal>
    );
  },
);

const MenuItem = React.forwardRef<HTMLDivElement, MenuItemProps>(
  ({ className, ...props }, ref) => {
    const scope = useMenuScope();
    return (
      <DropdownMenuPrimitive.Item
        ref={ref}
        className={classNames(styles.item, className)}
        {...props}
        {...scope}
      />
    );
  },
);

const MenuLabel = React.forwardRef<HTMLDivElement, MenuLabelProps>(
  ({ className, ...props }, ref) => {
    const scope = useMenuScope();
    return (
      <DropdownMenuPrimitive.Label
        ref={ref}
        className={classNames(styles.label, className)}
        {...props}
        {...scope}
      />
    );
  },
);

const MenuSeparator = React.forwardRef<HTMLDivElement, MenuSeparatorProps>(
  ({ className, ...props }, ref) => {
    const scope = useMenuScope();
    return (
      <DropdownMenuPrimitive.Separator
        ref={ref}
        className={classNames(styles.separator, className)}
        {...props}
        {...scope}
      />
    );
  },
);

MenuTrigger.displayName = "Menu.Trigger";
MenuContent.displayName = "Menu.Content";
MenuItem.displayName = "Menu.Item";
MenuLabel.displayName = "Menu.Label";
MenuSeparator.displayName = "Menu.Separator";

export const Menu = Object.assign(MenuRoot, {
  Trigger: MenuTrigger,
  Anchor: VirtualMenuAnchor,
  Content: MenuContent,
  Item: MenuItem,
  Label: MenuLabel,
  Separator: MenuSeparator,
});
