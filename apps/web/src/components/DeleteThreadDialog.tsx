import { useEffect, useState } from "react";
import { client } from "~/api/client";
import type { ThreadSummary } from "~/api/types";
import { useT } from "~/i18n";
import { actions, useStore } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Button } from "./ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle } from "./ui/overlay";

/** Asks before a session is deleted through its agent, naming what goes and what stays. */
export function DeleteThreadDialog({ thread, onOpenChange }: { thread: ThreadSummary; onOpenChange: (open: boolean) => void }) {
  const t = useT();
  const agent = useStore((s) => s.agents.find((candidate) => candidate.id === thread.agentId)?.name ?? thread.agentId);
  const [deleting, setDeleting] = useState(false);
  const [children, setChildren] = useState<string[] | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [error, setError] = useState("");
  useEffect(() => {
    let current = true;
    setChildren(null);
    setError("");
    void client().request("threads.deletePreview", { threadId: thread.id }).then(
      (ids) => { if (current) setChildren(ids); },
      (err) => { if (current) setError(errorMessage(err)); },
    );
    return () => { current = false; };
  }, [thread.id, attempt]);
  const remove = () => {
    if (!children) return;
    setDeleting(true);
    void actions.deleteThread(thread.id, children).then((done) => {
      setDeleting(false);
      if (!done) { setAttempt((n) => n + 1); return; }
      onOpenChange(false);
      toast.success(t("thread.deleted"));
    });
  };
  return (
    <Dialog open onOpenChange={(open) => !deleting && onOpenChange(open)}>
      <DialogPopup className="max-w-md">
        <div className="flex flex-col gap-4 p-5">
          <div className="flex flex-col gap-1.5 pe-8">
            <DialogTitle>{t("thread.deleteTitle")}</DialogTitle>
            <DialogDescription className="[overflow-wrap:anywhere]">“{thread.title}”</DialogDescription>
            <DialogDescription>{t("thread.deleteBody", { agent })}</DialogDescription>
            {children?.length ? <DialogDescription>{t("thread.deleteChildren", { count: children.length })}</DialogDescription> : null}
            {error ? <DialogDescription role="alert">{error}</DialogDescription> : null}
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="ghost" disabled={deleting} onClick={() => onOpenChange(false)}>
              {t("common.cancel")}
            </Button>
            {error ? (
              <Button onClick={() => setAttempt((n) => n + 1)}>{t("common.retry")}</Button>
            ) : (
              <Button variant="destructive" disabled={deleting || !children} onClick={remove}>
                {children ? t("thread.deleteConfirm") : t("common.loading")}
              </Button>
            )}
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}
