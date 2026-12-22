import { CheckIcon, ChevronDownIcon, XIcon } from "lucide-react";
import { type KeyboardEvent as ReactKeyboardEvent, memo, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { ItemOf, Question } from "~/api/types";
import { useT } from "~/i18n";
import { cn } from "~/lib/utils";
import { actions, useStore } from "~/state/store";
import { Button } from "../ui/button";
import { Kbd } from "../ui/primitives";
import { Markdown } from "./Markdown";
import {
  EMPTY_QUESTION_DRAFT,
  type QuestionDraft,
  buildQuestionAnswers,
  isQuestionRequired,
  isQuestionSatisfied,
  selectQuestionChoice,
  setQuestionFreeText,
} from "./questionForm";
import { keepQuestionProgress, questionProgress } from "./questionProgress";
import { questionShortcutIndex } from "./questionShortcuts";

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  return Boolean(target.closest('input, textarea, select, [contenteditable="true"], [contenteditable=""]'));
}

function isOverlayTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return Boolean(target.closest('[role="dialog"], [aria-modal="true"], [role="menu"], [role="combobox"], [data-slot$="popup"]'));
}

/** What a request with questions is called: the agent's own words when it gave some. */
export function useQuestionTitle(item: ItemOf<"request">, threadId: string) {
  const t = useT();
  const agentId = useStore((s) => (s.open[threadId]?.summary ?? s.threads[threadId])?.agentId);
  const agent = useStore((s) => s.agents.find((info) => info.id === agentId)?.name) ?? agentId;
  return !agent || (item.detail && item.detail === item.title) ? item.title : t("request.agentQuestion", { agent });
}

export const QuestionCard = memo(function QuestionCard({
  item,
  questions,
  threadId,
}: {
  item: ItemOf<"request">;
  questions: Question[];
  threadId: string;
}) {
  const t = useT();
  const title = useQuestionTitle(item, threadId);
  const [restored] = useState(() => questionProgress(threadId, item.requestId, questions));
  const [drafts, setDrafts] = useState<Record<string, QuestionDraft>>(restored?.answers ?? {});
  const [questionIndex, setQuestionIndex] = useState(restored?.index ?? 0);
  const [collapsed, setCollapsed] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const autoAdvanceTimerRef = useRef<number | null>(null);
  const cardRef = useRef<HTMLDivElement | null>(null);
  const restoreFocusRef = useRef(false);

  const safeIndex = questions.length === 0 ? 0 : Math.max(0, Math.min(questionIndex, questions.length - 1));
  const activeQuestion = questions[safeIndex] ?? null;
  const activeDraft = activeQuestion ? (drafts[activeQuestion.id] ?? EMPTY_QUESTION_DRAFT) : EMPTY_QUESTION_DRAFT;
  const isLastQuestion = questions.length <= 1 || safeIndex >= questions.length - 1;

  const resolvedAnswers = buildQuestionAnswers(questions, drafts);
  const canAdvance = activeQuestion !== null && isQuestionSatisfied(activeQuestion, activeDraft);
  const isComplete = resolvedAnswers !== null;

  useEffect(() => {
    if (questionIndex === 0 && Object.keys(drafts).length === 0) return;
    keepQuestionProgress(threadId, item.requestId, questions, { answers: drafts, index: questionIndex });
    // The questions of a request never change, only the object that carries them.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [threadId, item.requestId, drafts, questionIndex]);

  const clearAutoAdvance = () => {
    if (autoAdvanceTimerRef.current !== null) {
      window.clearTimeout(autoAdvanceTimerRef.current);
      autoAdvanceTimerRef.current = null;
    }
  };

  useEffect(() => {
    return () => {
      if (autoAdvanceTimerRef.current !== null) {
        window.clearTimeout(autoAdvanceTimerRef.current);
        autoAdvanceTimerRef.current = null;
      }
    };
  }, [activeQuestion?.id]);

  useLayoutEffect(() => {
    if (!restoreFocusRef.current) return;
    restoreFocusRef.current = false;
    const card = cardRef.current;
    if (!card || (document.activeElement && card.contains(document.activeElement))) return;
    if (activeQuestion && activeQuestion.choices.length === 0 && activeQuestion.allowFreeText) {
      const input = card.querySelector<HTMLInputElement>("input:not(:disabled)");
      if (input) {
        input.focus({ preventScroll: true });
        return;
      }
    }
    card.focus({ preventScroll: true });
  }, [safeIndex, activeQuestion]);

  const stepTo = (computeNext: (index: number) => number) => {
    clearAutoAdvance();
    const card = cardRef.current;
    restoreFocusRef.current = Boolean(card && document.activeElement && card.contains(document.activeElement));
    setQuestionIndex(computeNext);
  };

  const submitAnswers = (answers: Record<string, string[]>) => {
    if (submitting) return;
    clearAutoAdvance();
    setSubmitting(true);
    void actions
      .respond(threadId, item.requestId, { type: "answered", answers })
      .finally(() => setSubmitting(false));
  };

  const dismiss = () => {
    if (submitting) return;
    clearAutoAdvance();
    setSubmitting(true);
    void actions
      .respond(threadId, item.requestId, { type: "cancelled" })
      .finally(() => setSubmitting(false));
  };

  const handleChoiceSelect = (question: Question, label: string) => {
    if (submitting) return;
    clearAutoAdvance();
    const nextDraft = selectQuestionChoice(question, drafts[question.id], label);
    setDrafts((current) => ({
      ...current,
      [question.id]: selectQuestionChoice(question, current[question.id], label),
    }));
    if (!question.multiSelect && !isLastQuestion && nextDraft.selected.length > 0) {
      autoAdvanceTimerRef.current = window.setTimeout(() => {
        autoAdvanceTimerRef.current = null;
        stepTo((index) => Math.min(index + 1, questions.length - 1));
      }, 200);
    }
  };

  const handleShortcut = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (!activeQuestion || collapsed || submitting) return;
    if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
    if (event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (isEditableTarget(event.target) || isOverlayTarget(event.target)) return;

    const index = questionShortcutIndex(event.nativeEvent, event.currentTarget);
    if (index === null) return;
    const choice = activeQuestion.choices[index];
    if (!choice) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.repeat) return;
    handleChoiceSelect(activeQuestion, choice.label);
  };

  const handleFreeTextChange = (question: Question, value: string) => {
    clearAutoAdvance();
    setDrafts((current) => ({
      ...current,
      [question.id]: setQuestionFreeText(question, current[question.id], value),
    }));
  };

  const handlePrevious = () => {
    stepTo((index) => Math.max(0, index - 1));
  };

  const handlePrimaryAction = () => {
    if (submitting) return;
    clearAutoAdvance();
    if (!isLastQuestion) {
      if (!canAdvance) return;
      stepTo((index) => Math.min(index + 1, questions.length - 1));
      return;
    }
    if (resolvedAnswers === null) return;
    submitAnswers(resolvedAnswers);
  };

  const headerLabel = activeQuestion?.header
    ? activeQuestion.header
    : questions.length > 1
      ? t("request.questionNumber", { n: safeIndex + 1 })
      : title;

  const primaryDisabled = submitting || (isLastQuestion ? !isComplete : !canAdvance);
  const customActive = activeQuestion?.allowFreeText && !activeQuestion.multiSelect && activeDraft.freeText.trim().length > 0;
  const showDetail = Boolean(
    item.detail && item.detail !== headerLabel && item.detail !== activeQuestion?.text && safeIndex === 0,
  );

  return (
    <div
      ref={cardRef}
      tabIndex={-1}
      data-question-card
      onKeyDown={handleShortcut}
      className="group/question-card overflow-hidden rounded-2xl border border-(--composer-outline) bg-card/90 shadow-composer outline-none backdrop-blur-[var(--glass-blur)] dark:bg-surface-raised/90 dark:shadow-[inset_0_1px_var(--composer-highlight),0_14px_32px_-18px_rgb(0_0_0/75%)]"
    >
      <div className="flex items-center gap-1 px-2 py-1.5">
        <button
          type="button"
          onClick={() => setCollapsed((open) => !open)}
          aria-expanded={!collapsed}
          title={collapsed ? t("request.showQuestion") : t("request.hideQuestion")}
          className="flex min-w-0 flex-1 items-center gap-1.5 rounded-xl px-2 py-1 text-left text-xs transition-colors hover:bg-foreground/[0.05] focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
        >
          <span className={cn("min-w-0 font-medium text-muted-foreground", collapsed ? "max-w-1/2 truncate" : "wrap-anywhere")}>
            {headerLabel}
          </span>
          {collapsed && activeQuestion ? (
            <>
              <span aria-hidden className="shrink-0 text-muted-foreground/40">
                ·
              </span>
              <span className="min-w-0 flex-1 truncate text-secondary-label">{activeQuestion.text}</span>
            </>
          ) : null}
          {questions.length > 1 ? (
            <span className="ms-auto shrink-0 ps-1.5 font-medium text-muted-foreground tabular-nums">
              {safeIndex + 1}/{questions.length}
            </span>
          ) : null}
          <span className={cn("inline-flex size-5 shrink-0 items-center justify-center text-muted-foreground", questions.length <= 1 && "ms-auto")}>
            <ChevronDownIcon className={cn("size-3.5 transition-transform duration-150", collapsed && "rotate-180")} />
          </span>
        </button>
        <Button
          size="icon-xs"
          variant="ghost-muted"
          disabled={submitting}
          aria-label={t("request.dismiss")}
          title={t("request.dismiss")}
          onClick={dismiss}
        >
          <XIcon className="size-3.5" />
        </Button>
      </div>

      {!collapsed ? (
        <>
          <div className="max-h-[min(22rem,36dvh)] overflow-y-auto px-4 pt-0.5 pb-3">
            {activeQuestion ? (
              <>
                {showDetail ? (
                  <p className="mb-1.5 max-h-24 overflow-auto whitespace-pre-wrap break-words text-xs leading-relaxed text-muted-foreground">
                    {item.detail}
                  </p>
                ) : null}
                <Markdown
                  text={activeQuestion.text}
                  className="[--chat-font-size:0.875rem] text-sm leading-relaxed text-foreground/90"
                />
                {activeQuestion.choices.length > 0 ? (
                  <div className="-mx-1.5 mt-2 flex flex-col gap-0.5">
                    {activeQuestion.choices.map((choice, index) => {
                      const selected = !customActive && activeDraft.selected.includes(choice.label);
                      return (
                        <button
                          key={choice.label}
                          type="button"
                          aria-pressed={selected}
                          aria-keyshortcuts={index < 9 ? String(index + 1) : undefined}
                          disabled={submitting}
                          onClick={() => handleChoiceSelect(activeQuestion, choice.label)}
                          className={cn(
                            "group flex w-full items-start gap-2.5 rounded-lg px-2 py-1.5 text-left outline-none transition-colors duration-150 focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring",
                            selected
                              ? "bg-accent/55 text-foreground"
                              : "text-foreground/75 hover:bg-muted/60 dark:hover:bg-accent/40",
                            submitting && "cursor-not-allowed opacity-50",
                          )}
                        >
                          <span className="pointer-events-none flex h-5 shrink-0 items-center">
                            {activeQuestion.multiSelect ? (
                              <CheckboxMark checked={selected} />
                            ) : (
                              <OptionRadio checked={selected} />
                            )}
                          </span>
                          <span className="flex min-w-0 flex-1 flex-col gap-0.5">
                            <span className="text-sm font-medium leading-5">{choice.label}</span>
                            {choice.description && choice.description !== choice.label ? (
                              <span className="text-xs leading-snug text-muted-foreground">{choice.description}</span>
                            ) : null}
                          </span>
                          {index < 9 ? (
                            <span className="hidden h-5 shrink-0 items-center group-focus-within/question-card:sm:inline-flex group-has-[input:focus]/question-card:sm:hidden">
                              <Kbd className="h-4.5 min-w-4.5 px-1 text-[11px]">{index + 1}</Kbd>
                            </span>
                          ) : null}
                        </button>
                      );
                    })}
                  </div>
                ) : null}
                {activeQuestion.allowFreeText ? (
                  <div className={activeQuestion.choices.length > 0 ? "mt-2" : "mt-2.5"}>
                    <input
                      type="text"
                      value={activeDraft.freeText}
                      disabled={submitting}
                      onChange={(event) => handleFreeTextChange(activeQuestion, event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key !== "Enter" || event.nativeEvent.isComposing || event.keyCode === 229) return;
                        event.preventDefault();
                        handlePrimaryAction();
                      }}
                      placeholder={
                        activeQuestion.choices.length > 0
                          ? t("request.customAnswerPlaceholder")
                          : t("request.otherPlaceholder")
                      }
                      className="h-9 w-full rounded-lg border border-input/80 bg-background/70 px-3 text-sm text-foreground outline-none transition-colors placeholder:text-placeholder focus-visible:border-ring focus-visible:ring-2 focus-visible:ring-ring/20 disabled:opacity-50 dark:bg-input/24 sm:h-8"
                    />
                  </div>
                ) : null}
              </>
            ) : item.detail && item.detail !== headerLabel ? (
              <p className="max-h-24 overflow-auto whitespace-pre-wrap break-words text-sm leading-relaxed text-foreground/90">
                {item.detail}
              </p>
            ) : null}
          </div>
          <div className="flex items-center justify-between gap-2 border-t border-border/50 px-3.5 py-2">
            {activeQuestion && !isQuestionRequired(activeQuestion) ? (
              <span className="text-xs text-muted-foreground">{t("request.optional")}</span>
            ) : null}
            <div className="ms-auto flex items-center gap-2">
              {safeIndex > 0 ? (
                <Button size="sm" variant="outline" disabled={submitting} onClick={handlePrevious}>
                  {t("request.previous")}
                </Button>
              ) : null}
              <button
                type="button"
                disabled={primaryDisabled}
                onClick={handlePrimaryAction}
                className="inline-flex h-8 shrink-0 cursor-pointer items-center justify-center gap-1.5 whitespace-nowrap rounded-full bg-message-action px-4 text-sm font-medium text-message-action-foreground shadow-xs shadow-message-action/24 outline-none transition-colors hover:bg-message-action-hover focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-1 focus-visible:ring-offset-background disabled:pointer-events-none disabled:opacity-50 disabled:shadow-none sm:h-7"
              >
                {submitting
                  ? t("request.submitting")
                  : isLastQuestion
                    ? t("request.submit")
                    : t("request.next")}
              </button>
            </div>
          </div>
        </>
      ) : null}
    </div>
  );
});

function OptionRadio({ checked }: { checked: boolean }) {
  return (
    <span
      aria-hidden
      className={cn(
        "relative inline-flex size-4 shrink-0 items-center justify-center rounded-full border border-foreground/45 bg-background not-dark:bg-clip-padding dark:bg-input/32",
        checked ? "border-primary shadow-none" : "shadow-xs/5",
      )}
    >
      {checked ? (
        <span className="absolute -inset-px flex items-center justify-center rounded-full bg-primary before:size-1.5 before:rounded-full before:bg-primary-foreground" />
      ) : null}
    </span>
  );
}

function CheckboxMark({ checked }: { checked: boolean }) {
  return (
    <span
      aria-hidden
      className={cn(
        "inline-flex size-4 shrink-0 items-center justify-center rounded-[4px] border border-foreground/45 bg-background not-dark:bg-clip-padding transition-colors dark:bg-input/32",
        checked && "border-primary bg-primary text-primary-foreground",
      )}
    >
      {checked ? <CheckIcon className="size-3 stroke-[2.5]" /> : null}
    </span>
  );
}
