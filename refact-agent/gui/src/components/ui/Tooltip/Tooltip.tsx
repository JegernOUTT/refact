import React from "react";
import * as TooltipPrimitive from "@radix-ui/react-tooltip";
import classNames from "classnames";

import { Portal } from "../../Portal";
import { crossingHoverGap, onHoverInterrupt } from "../hover";
import { useIsInsideModalOverlay } from "../ModalOverlayContext";
import { overlayStyle } from "../overlayTypes";
import type {
  AnchoredOverlayContentProps,
  OverlayRootProps,
} from "../overlayTypes";
import styles from "./Tooltip.module.css";

export interface TooltipProps extends OverlayRootProps {
  delayDuration?: number;
  skipDelayDuration?: number;
  content?: React.ReactNode;
}
export type TooltipTriggerProps = TooltipPrimitive.TooltipTriggerProps;
export type TooltipContentProps = AnchoredOverlayContentProps;

const PointerInput = React.createContext<React.RefObject<boolean> | null>(null);

export function TooltipInputProvider({ children }: React.PropsWithChildren) {
  const pointer = React.useRef(false);
  React.useEffect(() => {
    const remember = (event: Event) => {
      pointer.current =
        event.type === "pointerdown" &&
        Boolean(
          document.activeElement?.closest(
            '[role="menu"], [role="dialog"], [role="listbox"]',
          ),
        );
    };
    document.addEventListener("pointerdown", remember, true);
    document.addEventListener("keydown", remember, true);
    return () => {
      document.removeEventListener("pointerdown", remember, true);
      document.removeEventListener("keydown", remember, true);
    };
  }, []);
  return (
    <PointerInput.Provider value={pointer}>{children}</PointerInput.Provider>
  );
}

type TooltipSession = {
  track: (node: Element | null) => void;
  dismiss: (() => void) | undefined;
  surface: React.MutableRefObject<HTMLDivElement | null>;
};
const Session = React.createContext<TooltipSession | null>(null);

const TooltipTrigger = React.forwardRef<HTMLButtonElement, TooltipTriggerProps>(
  (
    {
      onFocus,
      onKeyDown,
      onPointerDown,
      onPointerMove,
      onPointerLeave,
      onBlur,
      ...props
    },
    ref,
  ) => {
    const pointer = React.useContext(PointerInput);
    const session = React.useContext(Session);
    return (
      <TooltipPrimitive.Trigger
        {...props}
        ref={ref}
        onFocus={(event) => {
          onFocus?.(event);
          if (pointer?.current && !event.relatedTarget) event.preventDefault();
        }}
        onKeyDown={(event) => {
          onKeyDown?.(event);
          if (
            event.key === "Escape" &&
            !event.defaultPrevented &&
            event.target === event.currentTarget &&
            event.currentTarget ===
              event.currentTarget.ownerDocument.activeElement &&
            session?.surface.current &&
            session.dismiss
          ) {
            event.preventDefault();
            session.dismiss();
          }
        }}
        onPointerDown={(event) => {
          onPointerDown?.(event);
          session?.track(null);
        }}
        onPointerMove={(event) => {
          onPointerMove?.(event);
          if (event.defaultPrevented || event.pointerType === "touch") return;
          // Radix's private delay cannot be cancelled on window blur.
          event.preventDefault();
          if (!event.buttons) session?.track(event.currentTarget);
        }}
        onPointerLeave={(event) => {
          onPointerLeave?.(event);
          const body = session?.surface.current;
          if (
            body?.hasAttribute("data-scrollable") &&
            crossingHoverGap(event, event.currentTarget, body)
          ) {
            event.preventDefault();
          } else session?.track(null);
        }}
        onBlur={(event) => {
          onBlur?.(event);
          session?.track(null);
        }}
      />
    );
  },
);
TooltipTrigger.displayName = "Tooltip.Trigger";

const TooltipRoot: React.FC<TooltipProps> = ({
  delayDuration = 350,
  skipDelayDuration = 150,
  children,
  content,
  defaultOpen = false,
  open,
  onOpenChange,
}) => {
  const [localOpen, setLocalOpen] = React.useState(defaultOpen);
  const shown = open ?? localOpen;
  const [trigger, track] = React.useState<Element | null>(null);
  const surface = React.useRef<HTMLDivElement | null>(null);
  const skipUntil = React.useRef(0);
  const change = React.useCallback(
    (next: boolean) => {
      if (!next) {
        track(null);
        skipUntil.current = Date.now() + skipDelayDuration;
      }
      if (open === undefined) setLocalOpen(next);
      onOpenChange?.(next);
    },
    [open, onOpenChange, skipDelayDuration],
  );
  const session = React.useMemo(
    () => ({
      track,
      surface,
      dismiss: shown ? () => change(false) : undefined,
    }),
    [change, shown],
  );

  React.useLayoutEffect(() => {
    if (!trigger) return;
    let timer: number | undefined;
    const dismiss = () => {
      window.clearTimeout(timer);
      if (shown) change(false);
      else track(null);
      skipUntil.current = 0;
    };
    const move = (event: PointerEvent) => {
      const path = event.composedPath();
      const body = surface.current;
      if (path.includes(trigger) || (body && path.includes(body))) {
        if (shown) window.clearTimeout(timer);
        return;
      }
      if (
        body?.hasAttribute("data-scrollable") &&
        crossingHoverGap(event, trigger, body)
      ) {
        window.clearTimeout(timer);
        timer = window.setTimeout(dismiss, 150);
      } else dismiss();
    };
    if (!shown) {
      timer = window.setTimeout(
        () => change(true),
        Date.now() < skipUntil.current ? 0 : delayDuration,
      );
      document.addEventListener("keydown", dismiss, true);
      document.addEventListener("pointerdown", dismiss, true);
    }
    const stop = onHoverInterrupt(dismiss);
    document.addEventListener("pointermove", move, true);
    return () => {
      window.clearTimeout(timer);
      stop();
      document.removeEventListener("pointermove", move, true);
      document.removeEventListener("pointerdown", dismiss, true);
      document.removeEventListener("keydown", dismiss, true);
    };
  }, [trigger, shown, change, delayDuration]);

  return (
    <TooltipPrimitive.Provider disableHoverableContent>
      <TooltipPrimitive.Root
        open={shown}
        onOpenChange={(next) => {
          if (next) track(document.activeElement);
          change(next);
        }}
      >
        <Session.Provider value={session}>
          {content ? (
            <>
              <TooltipTrigger asChild>{children}</TooltipTrigger>
              <TooltipContent>{content}</TooltipContent>
            </>
          ) : (
            children
          )}
        </Session.Provider>
      </TooltipPrimitive.Root>
    </TooltipPrimitive.Provider>
  );
};

const TooltipContent = React.forwardRef<HTMLDivElement, TooltipContentProps>(
  (
    {
      className,
      maxWidth,
      maxHeight,
      side = "top",
      align = "center",
      sideOffset = 6,
      collisionPadding = 12,
      children,
    },
    ref,
  ) => {
    const isInsideModalOverlay = useIsInsideModalOverlay();
    const session = React.useContext(Session);
    const observer = React.useRef<ResizeObserver>();
    const setSurface = React.useCallback(
      (node: HTMLDivElement | null) => {
        observer.current?.disconnect();
        if (session) session.surface.current = node;
        if (typeof ref === "function") ref(node);
        else if (ref) ref.current = node;
        if (!node) return;
        const measure = () =>
          node.toggleAttribute(
            "data-scrollable",
            node.scrollHeight > node.clientHeight,
          );
        observer.current = new ResizeObserver(measure);
        observer.current.observe(node);
      },
      [ref, session],
    );

    return (
      <TooltipPrimitive.Portal container={document.body}>
        <Portal className={styles.portal}>
          <TooltipPrimitive.Content
            ref={setSurface}
            side={side}
            align={align}
            sideOffset={sideOffset}
            collisionPadding={collisionPadding}
            className={classNames(
              styles.content,
              isInsideModalOverlay && styles.contentInModal,
              className,
            )}
            style={overlayStyle(maxWidth, maxHeight)}
          >
            {children}
          </TooltipPrimitive.Content>
        </Portal>
      </TooltipPrimitive.Portal>
    );
  },
);

TooltipContent.displayName = "Tooltip.Content";

export const Tooltip = Object.assign(TooltipRoot, {
  Trigger: TooltipTrigger,
  Content: TooltipContent,
});
