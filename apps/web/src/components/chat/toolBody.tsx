import { useEffect, useState } from "react";
import { useT } from "~/i18n";
import { actions } from "~/state/store";
import { errorMessage } from "~/state/toast";
import { Button } from "../ui/button";
import { Spinner } from "../ui/primitives";

/** Reads tool bodies the history page left out, once something that shows them is open. The items
 * change in the store, so this unmounts when they arrive. */
export function ToolBodyLoader({ threadId, itemIds }: { threadId: string; itemIds: string[] }) {
  const t = useT();
  const key = itemIds.join("\n");
  const [attempt, setAttempt] = useState(0);
  const [error, setError] = useState<string | null>(null);
  useEffect(() => {
    let current = true;
    setError(null);
    Promise.all(key.split("\n").map((itemId) => actions.loadToolBody(threadId, itemId))).catch((reason: unknown) => {
      if (current) setError(errorMessage(reason));
    });
    return () => {
      current = false;
    };
  }, [threadId, key, attempt]);
  if (error === null) return <Spinner className="my-1 size-3.5 text-muted-foreground" />;
  return (
    <div className="flex flex-wrap items-center gap-2 text-xs text-destructive-foreground">
      <span className="min-w-0 wrap-anywhere">{error}</span>
      <Button size="xs" variant="outline" onClick={() => setAttempt((value) => value + 1)}>
        {t("common.retry")}
      </Button>
    </div>
  );
}
