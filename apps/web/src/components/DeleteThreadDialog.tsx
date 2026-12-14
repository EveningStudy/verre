import { useState } from "react";
import type { ThreadSummary } from "~/api/types";
import { useT } from "~/i18n";
import { actions, useStore } from "~/state/store";
import { toast } from "~/state/toast";
import { Button } from "./ui/button";
import { Dialog, DialogDescription, DialogPopup, DialogTitle } from "./ui/overlay";

/** Asks before a session is deleted through its agent, naming what goes and what stays. */
export function DeleteThreadDialog({ thread, onOpenChange }: { thread: ThreadSummary; onOpenChange: (open: boolean) => void }) {
  const t = useT();
  const agent = useStore((s) => s.agents.find((candidate) => candidate.id === thread.agentId)?.name ?? thread.agentId);
  const [deleting, setDeleting] = useState(false);
  const remove = () => {
    setDeleting(true);
    void actions.deleteThread(thread.id).then((done) => {
      setDeleting(false);
      if (!done) return;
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
          </div>
          <div className="flex justify-end gap-2">
            <Button variant="ghost" disabled={deleting} onClick={() => onOpenChange(false)}>
              {t("common.cancel")}
            </Button>
            <Button variant="destructive" disabled={deleting} onClick={remove}>
              {t("thread.deleteConfirm")}
            </Button>
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}
