import { memo, useEffect, useState } from "react";
import { formatCallDuration } from "./formatCallDuration";

export const ElapsedTime = memo(function ElapsedTime({
  started,
}: {
  started: number;
}) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, []);
  return <>{formatCallDuration(Math.max(0, now - started))}</>;
});
