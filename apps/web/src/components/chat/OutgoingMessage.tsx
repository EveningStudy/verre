import type { ItemOf } from "~/api/types";
import { useT } from "~/i18n";
import { type Outgoing, useStore } from "~/state/store";
import { useNow } from "../hooks";
import { Spinner } from "../ui/primitives";
import { UserMessage } from "./Items";
import { WorkLogRow } from "./WorkLog";

const SLOW_MS = 10_000;

/** The message just sent, with what it is waiting for, until the thread itself shows it. */
export function OutgoingMessage({ message, agentName }: { message: Outgoing; agentName: string }) {
  const t = useT();
  const now = useNow(1000);
  const connected = useStore((s) => s.connection === "open");
  const { draft, since, stage } = message;
  const item: ItemOf<"user_message"> = {
    id: `outgoing:${message.id}`,
    ordinal: Number.MAX_SAFE_INTEGER,
    ts: since,
    turnId: null,
    type: "user_message",
    content: [
      ...(draft.text.trim() ? [{ type: "text" as const, text: draft.text }] : []),
      ...draft.attachments.map(({ mimeType, url }) => ({ type: "image" as const, mimeType, data: "", uri: url })),
    ],
  };
  const starting = connected && message.starting && stage === "requested";
  const label = !connected ? t("composer.waitingConnection") : starting ? t("composer.starting", { agent: agentName }) : t("composer.sending");
  return (
    <div data-outgoing className="mt-6 first:mt-0">
      <UserMessage item={item} />
      <div className="mt-2" role="status">
        <WorkLogRow icon={<Spinner className="size-3.5" />} label={<span className="live-tool-shine">{label}</span>} />
        {starting && now - since >= SLOW_MS ? (
          <p className="ps-6 text-xs text-muted-foreground">{t("composer.startingSlow", { agent: agentName })}</p>
        ) : null}
      </div>
    </div>
  );
}
