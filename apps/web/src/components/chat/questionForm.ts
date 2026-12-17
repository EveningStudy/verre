import type { Question } from "~/api/types";

export interface QuestionDraft {
  selected: string[];
  freeText: string;
}

export const EMPTY_QUESTION_DRAFT: QuestionDraft = { selected: [], freeText: "" };

export function isQuestionRequired(question: Question): boolean {
  return question.required !== false;
}

export function selectQuestionChoice(
  question: Question,
  draft: QuestionDraft | undefined,
  label: string,
): QuestionDraft {
  const current = draft ?? EMPTY_QUESTION_DRAFT;
  if (question.multiSelect) {
    const selected = current.selected.includes(label)
      ? current.selected.filter((entry) => entry !== label)
      : [...current.selected, label];
    return { selected, freeText: current.freeText };
  }
  return { selected: [label], freeText: "" };
}

export function setQuestionFreeText(
  question: Question,
  draft: QuestionDraft | undefined,
  freeText: string,
): QuestionDraft {
  if (!question.allowFreeText) return draft ?? EMPTY_QUESTION_DRAFT;
  const current = draft ?? EMPTY_QUESTION_DRAFT;
  if (question.multiSelect) {
    return { selected: current.selected, freeText };
  }
  return {
    selected: freeText.trim().length > 0 ? [] : current.selected,
    freeText,
  };
}

export function resolveQuestionAnswer(
  question: Question,
  draft: QuestionDraft | undefined,
): string[] | null {
  const current = draft ?? EMPTY_QUESTION_DRAFT;
  const text = question.allowFreeText ? current.freeText.trim() : "";
  if (question.multiSelect) {
    const combined = [...current.selected, ...(text ? [text] : [])];
    if (combined.length > 0) return combined;
    return isQuestionRequired(question) ? null : [];
  }
  if (text) return [text];
  if (current.selected.length > 0) return [current.selected[0]!];
  return null;
}

export function isQuestionSatisfied(
  question: Question,
  draft: QuestionDraft | undefined,
): boolean {
  return !isQuestionRequired(question) || resolveQuestionAnswer(question, draft) !== null;
}

export function hasQuestionInput(
  question: Question,
  draft: QuestionDraft | undefined,
): boolean {
  const answer = resolveQuestionAnswer(question, draft);
  return answer !== null && answer.length > 0;
}

export function buildQuestionAnswers(
  questions: readonly Question[],
  drafts: Record<string, QuestionDraft>,
): Record<string, string[]> | null {
  const result: Record<string, string[]> = {};
  for (const question of questions) {
    const answer = resolveQuestionAnswer(question, drafts[question.id]);
    if (answer === null) {
      if (isQuestionRequired(question)) return null;
      continue;
    }
    if (answer.length > 0) {
      result[question.id] = answer;
    }
  }
  return result;
}
