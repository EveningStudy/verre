import { CircleAlertIcon, CircleCheckIcon, CircleDashedIcon } from "lucide-react";
import type { Item, ItemOf, ThreadSummary } from "~/api/types";
import { type Translate, useT } from "~/i18n";
import { Spinner } from "../ui/primitives";

type Call = ItemOf<"tool_call">;

export function exitCodeOf(call: Call): number | null {
  for (const block of call.content) if ((block.type === "terminal" || block.type === "omitted") && block.exitCode !== null) return block.exitCode;
  return null;
}

export function callOfChild(items: Item[], childId: string): Call | undefined {
  return items.findLast((item): item is Call => item.type === "tool_call" && item.childThreadIds.includes(childId));
}

function failureLabel(call: Call, t: Translate) {
  const code = exitCodeOf(call);
  return code === null ? t("item.launchFailed") : `${t("item.launchFailed")} · ${t("item.exitCode", { code })}`;
}

/** An idle session says nothing about how it ended, so the call that started it decides. */
export function ChildOutcome({ child, call, callRunning }: { child: ThreadSummary | undefined; call: Call | undefined; callRunning: boolean }) {
  const t = useT();
  if (call?.status === "failed") {
    const label = failureLabel(call, t);
    return (
      <span role="img" aria-label={label} title={label} className="inline-flex shrink-0">
        <CircleAlertIcon className="size-3.5 text-error" />
      </span>
    );
  }
  if (child?.status === "error") return <CircleAlertIcon aria-label={t("item.failed")} className="size-3.5 shrink-0 text-error" />;
  if (call?.status === "cancelled") {
    return <CircleDashedIcon aria-label={t("item.stop.cancelled")} className="size-3.5 shrink-0 text-muted-foreground" />;
  }
  if (child?.status === "running" || child?.status === "awaiting_input" || callRunning) {
    return <Spinner className="size-3.5 shrink-0 text-info-foreground" />;
  }
  if (call?.status === "completed") return <CircleCheckIcon className="size-3.5 shrink-0 text-success" />;
  return null;
}
