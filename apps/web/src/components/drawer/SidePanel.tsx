import { ArrowUpIcon, CircleAlertIcon, Trash2Icon, XIcon } from "lucide-react";
import { useEffect, useRef } from "react";
import type { SideAnswer } from "~/api/types";
import { useT } from "~/i18n";
import { actions, canAskSide, type SideQuestion, useStore } from "~/state/store";
import { Markdown } from "../chat/Markdown";
import { Button } from "../ui/button";
import { Tip } from "../ui/overlay";
import { Spinner } from "../ui/primitives";
import { DrawerHeader } from "./DrawerHeader";

const NO_QUESTIONS: SideQuestion[] = [];
const NO_ANSWERS: SideAnswer[] = [];

export function SidePanel({ threadId }: { threadId: string }) {
  const t = useT();
  const answers = useStore((s) => s.open[threadId]?.sideAnswers ?? NO_ANSWERS);
  const questions = useStore((s) => s.sideQuestions[threadId] ?? NO_QUESTIONS);
  const agent = useStore((s) => {
    const agentId = (s.threads[threadId] ?? s.open[threadId]?.summary)?.agentId;
    return s.agents.find((entry) => entry.id === agentId);
  });
  const supported = useStore((s) => canAskSide(s, threadId));
  const text = useStore((s) => s.sideDrafts[threadId] ?? "");
  const setText = (value: string) => actions.setSideDraft(threadId, value);
  const listRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const pending = questions.some((entry) => entry.error === null);

  useEffect(() => {
    const input = inputRef.current;
    if (!input || !matchMedia("(pointer: fine)").matches) return;
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
  }, [threadId]);

  useEffect(() => {
    const list = listRef.current;
    if (list) list.scrollTop = list.scrollHeight;
  }, [answers, questions]);

  const canAsk = supported && !pending && text.trim() !== "";
  const ask = () => {
    if (!canAsk) return;
    actions.askSide(threadId, text);
    setText("");
  };

  return (
    <>
      <DrawerHeader>
        <span className="min-w-0 flex-1 truncate text-sm font-medium">{t("side.title")}</span>
        {answers.length + questions.length > 0 ? (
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
      </DrawerHeader>
      <div ref={listRef} className="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto p-4">
        {answers.length + questions.length === 0 ? <p className="m-auto max-w-64 text-center text-sm text-muted-foreground">{t("side.empty")}</p> : null}
        {answers.map((entry) => (
          <div key={entry.id} data-side-question className="flex flex-col gap-2">
            <Asked question={entry.question} />
            <div className="min-w-0 text-sm leading-relaxed">
              <Markdown text={entry.answer} />
            </div>
          </div>
        ))}
        {questions.map((entry) => (
          <div key={entry.id} data-side-question className="flex flex-col gap-2">
            <Asked question={entry.question} />
            {entry.error !== null ? (
              <div className="flex items-start gap-2 text-sm text-error-foreground">
                <CircleAlertIcon className="mt-1 size-3.5 shrink-0" />
                <span className="min-w-0 break-words">{entry.error}</span>
              </div>
            ) : (
              <Spinner className="size-3.5 text-muted-foreground" />
            )}
          </div>
        ))}
        {agent && !agent.capabilities.sideQuestionHistory && answers.length > 0 ? (
          <p className="text-center text-xs text-muted-foreground">{t("side.separate", { agent: agent.name })}</p>
        ) : null}
      </div>
      <div className="shrink-0 px-3 pb-[calc(0.75rem+env(safe-area-inset-bottom))]">
        <div className="flex items-end gap-1.5 rounded-2xl border bg-card/60 p-1.5 focus-within:border-ring/50">
          <textarea
            ref={inputRef}
            data-side-input={threadId}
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

function Asked({ question }: { question: string }) {
  return (
    <div className="max-w-[85%] self-end rounded-2xl bg-message px-3.5 py-2 text-sm leading-relaxed break-words whitespace-pre-wrap text-message-foreground">
      {question}
    </div>
  );
}
