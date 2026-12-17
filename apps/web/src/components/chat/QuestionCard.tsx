import { CheckIcon, ChevronDownIcon, XIcon } from "lucide-react";
import { memo, useEffect, useRef, useState } from "react";
import type { ItemOf, Question } from "~/api/types";
import { useT } from "~/i18n";
import { cn } from "~/lib/utils";
import { actions } from "~/state/store";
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

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (target.isContentEditable) return true;
  return Boolean(target.closest('input, textarea, select, [contenteditable="true"], [contenteditable=""]'));
}

function isOverlayTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return Boolean(target.closest('[role="dialog"], [aria-modal="true"], [role="menu"], [role="combobox"], [data-slot$="popup"]'));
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
  const [drafts, setDrafts] = useState<Record<string, QuestionDraft>>({});
  const [questionIndex, setQuestionIndex] = useState(0);
  const [collapsed, setCollapsed] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const autoAdvanceTimerRef = useRef<number | null>(null);

  const safeIndex = questions.length === 0 ? 0 : Math.max(0, Math.min(questionIndex, questions.length - 1));
  const activeQuestion = questions[safeIndex] ?? null;
  const activeDraft = activeQuestion ? (drafts[activeQuestion.id] ?? EMPTY_QUESTION_DRAFT) : EMPTY_QUESTION_DRAFT;
  const isLastQuestion = questions.length <= 1 || safeIndex >= questions.length - 1;

  const resolvedAnswers = buildQuestionAnswers(questions, drafts);
  const canAdvance = activeQuestion !== null && isQuestionSatisfied(activeQuestion, activeDraft);
  const isComplete = resolvedAnswers !== null;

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
    setDrafts((current) => ({
      ...current,
      [question.id]: selectQuestionChoice(question, current[question.id], label),
    }));
    if (!question.multiSelect && !isLastQuestion) {
      autoAdvanceTimerRef.current = window.setTimeout(() => {
        autoAdvanceTimerRef.current = null;
        setQuestionIndex((index) => Math.min(index + 1, questions.length - 1));
      }, 200);
    }
  };

  const handleChoiceSelectRef = useRef(handleChoiceSelect);
  handleChoiceSelectRef.current = handleChoiceSelect;

  useEffect(() => {
    if (!activeQuestion || activeQuestion.choices.length === 0 || collapsed || submitting) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
      if (event.isComposing || event.keyCode === 229) return;
      if (isEditableTarget(event.target) || isOverlayTarget(event.target)) return;
      if (!/^[1-9]$/.test(event.key)) return;
      const choice = activeQuestion.choices[Number(event.key) - 1];
      if (!choice) return;
      event.preventDefault();
      if (event.repeat) return;
      handleChoiceSelectRef.current(activeQuestion, choice.label);
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [activeQuestion, collapsed, submitting]);

  const handleFreeTextChange = (question: Question, value: string) => {
    clearAutoAdvance();
    setDrafts((current) => ({
      ...current,
      [question.id]: setQuestionFreeText(question, current[question.id], value),
    }));
  };

  const handlePrevious = () => {
    clearAutoAdvance();
    setQuestionIndex((index) => Math.max(0, index - 1));
  };

  const handlePrimaryAction = () => {
    if (submitting) return;
    clearAutoAdvance();
    if (!isLastQuestion) {
      if (!canAdvance) return;
      setQuestionIndex((index) => Math.min(index + 1, questions.length - 1));
      return;
    }
    if (resolvedAnswers === null) return;
    submitAnswers(resolvedAnswers);
  };

  const headerLabel = activeQuestion?.header
    ? activeQuestion.header
    : questions.length > 1
      ? t("request.questionNumber", { n: safeIndex + 1 })
      : item.title;

  const primaryDisabled = submitting || (isLastQuestion ? !isComplete : !canAdvance);
  const customActive = activeQuestion?.allowFreeText && !activeQuestion.multiSelect && activeDraft.freeText.trim().length > 0;
  const showDetail = Boolean(item.detail && item.detail !== activeQuestion?.text && safeIndex === 0);

  return (
    <div
      data-question-card
      className="overflow-hidden rounded-2xl border border-(--composer-outline) bg-card/90 shadow-composer backdrop-blur-[var(--glass-blur)] dark:bg-surface-raised/90 dark:shadow-[inset_0_1px_var(--composer-highlight),0_14px_32px_-18px_rgb(0_0_0/75%)]"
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
                <Markdown
                  text={activeQuestion.text}
                  className="[--chat-font-size:inherit] text-sm leading-relaxed text-foreground/90"
                />
                {showDetail ? (
                  <pre className="mt-2 max-h-28 overflow-auto whitespace-pre-wrap break-words rounded-lg border border-border/60 bg-muted/40 px-2.5 py-1.5 font-mono text-xs text-muted-foreground">
                    {item.detail}
                  </pre>
                ) : null}
                {activeQuestion.choices.length > 0 ? (
                  <div className="-mx-1.5 mt-2 flex flex-col gap-0.5">
                    {activeQuestion.choices.map((choice, index) => {
                      const selected = !customActive && activeDraft.selected.includes(choice.label);
                      return (
                        <button
                          key={choice.label}
                          type="button"
                          aria-pressed={selected}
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
                            <span className="flex h-5 shrink-0 items-center">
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
            ) : (
              <div className="text-sm text-foreground/90">{item.title}</div>
            )}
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
