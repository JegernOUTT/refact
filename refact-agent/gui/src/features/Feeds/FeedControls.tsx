import { ArrowRightToLine, BellRing, MessageSquareText } from "lucide-react";
import {
  Icon,
  IconButton,
  SegmentedControl,
  Tooltip,
  type IconButtonProps,
  type SegmentedControlProps,
} from "../../components/ui";
import type { FeedModelMode } from "./automation";
import styles from "./Feeds.module.css";

const deliveryIcons = {
  off: MessageSquareText,
  next: ArrowRightToLine,
  wake: BellRing,
};

type DeliveryProps = Omit<SegmentedControlProps, "options"> & {
  options: readonly { value: FeedModelMode; label: string }[];
  disabled: boolean;
};

export function FeedDelivery({ options, disabled, ...props }: DeliveryProps) {
  return (
    <SegmentedControl
      {...props}
      className={styles.delivery}
      size="sm"
      layout="content"
      options={options.map(({ value, label }) => ({
        value,
        ariaLabel: label,
        tooltip: label,
        label: <Icon icon={deliveryIcons[value]} size="sm" />,
        disabled,
      }))}
    />
  );
}

export function FeedButton(props: IconButtonProps) {
  return (
    <Tooltip content={props["aria-label"]}>
      <IconButton
        size="sm"
        variant="plain"
        className={styles.feedButton}
        {...props}
      />
    </Tooltip>
  );
}
