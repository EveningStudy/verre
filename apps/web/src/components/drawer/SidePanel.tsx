import { ArrowUpIcon, CircleAlertIcon, Trash2Icon, XIcon } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { useT } from "~/i18n";
import { actions, type SideQuestion, useStore } from "~/state/store";
import { Markdown } from "../chat/Markdown";
import { Button } from "../ui/button";
import { Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { useHeaderChromeClass, useWindowDragProps } from "../WindowChrome";

const NONE: SideQuestion[] = [];

export function SidePanel({ threadId }: { threadId: string }) {
  const t = useT();
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("drawer");
  const entries = useStore((s) => s.sideQuestions[threadId] ?? NONE);
  const supported = useStore((s) => {
    const summary = s.threads[threadId] ?? s.open[threadId]?.summary;
    return !!summary?.resumable && !!s.agents.find((agent) => agent.id === summary.agentId)?.capabilities.sideQuestion;
  });
  const [text, setText] = useState("");
  const listRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const pending = entries.some((entry) => entry.answer === null && entry.error === null);

  useEffect(() => {
    if (matchMedia("(pointer: fine)").matches) inputRef.current?.focus();
  }, [threadId]);

  useEffect(() => {
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [entries]);

  const canAsk = supported && !pending && text.trim() !== "";
  const ask = () => {
    if (!canAsk) return;
    actions.askSide(threadId, text);
    setText("");
  };

  return (
    <>
      <div {...drag} className={`flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 border-b ps-4 pe-2 ${chromeClass}`}>
        <span className="min-w-0 flex-1 truncate text-sm font-medium">{t("side.title")}</span>
        {entries.length > 0 ? (
          <Tip label={t("side.clear")}>
            <Button size="icon-sm" variant="ghost" aria-label={t("side.clear")} disabled={pending} onClick={() => actions.clearSide(threadId)}>
              <Trash2Icon />
            </Button>
          </Tip>
        ) : null}
        <Tip label={t("common.close")}>
          <Button size="icon-sm" variant="ghost" aria-label={t("common.close")} onClick={actions.closeDrawer}>
            <XIcon />
          </Button>
        </Tip>
      </div>
      <div ref={listRef} className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-4">
        {entries.length === 0 ? <p className="m-auto max-w-64 text-center text-sm text-muted-foreground">{t("side.empty")}</p> : null}
        {entries.map((entry) => (
          <div key={entry.id} data-side-question className="flex flex-col gap-2">
            <div className="max-w-[85%] self-end rounded-2xl bg-message px-3.5 py-2 text-sm leading-relaxed break-words whitespace-pre-wrap text-message-foreground">
              {entry.question}
            </div>
            {entry.answer !== null ? (
              <div className="min-w-0 text-sm leading-relaxed">
                <Markdown text={entry.answer} />
              </div>
            ) : entry.error !== null ? (
              <div className="flex items-start gap-2 text-sm text-error-foreground">
                <CircleAlertIcon className="mt-1 size-3.5 shrink-0" />
                <span className="min-w-0 break-words">{entry.error}</span>
              </div>
            ) : (
              <Spinner className="size-3.5 text-muted-foreground" />
            )}
          </div>
        ))}
      </div>
      <div className="shrink-0 px-3 pb-[calc(0.75rem+env(safe-area-inset-bottom))]">
        <div className="flex items-end gap-1.5 rounded-2xl border bg-card/60 p-1.5 focus-within:border-ring/50">
          <textarea
            ref={inputRef}
            value={text}
            rows={1}
            disabled={!supported}
            aria-label={t("side.placeholder")}
            placeholder={t("side.placeholder")}
            onChange={(event) => setText(event.target.value)}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              if (event.key === "Enter" && !event.shiftKey && !matchMedia("(pointer: coarse)").matches) {
                event.preventDefault();
                ask();
              }
            }}
            className="field-sizing-content block max-h-40 min-h-8 min-w-0 flex-1 resize-none bg-transparent px-2 py-1.5 text-base leading-relaxed outline-none placeholder:text-placeholder disabled:cursor-not-allowed sm:text-sm"
          />
          <Button size="icon-sm" aria-label={t("side.ask")} disabled={!canAsk} onClick={ask}>
            <ArrowUpIcon />
          </Button>
        </div>
      </div>
    </>
  );
}
