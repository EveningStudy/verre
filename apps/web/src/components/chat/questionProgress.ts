import { hostKey } from "~/api/hosts";
import type { Question } from "~/api/types";
import type { QuestionDraft } from "./questionForm";

/** How far the user got with a question card, kept while they look at something else. */
export interface QuestionProgress {
  answers: Record<string, QuestionDraft>;
  index: number;
}

interface Stored extends QuestionProgress {
  /** An agent may number its requests anew after a restart, so the id alone could name another. */
  asked: string;
}

const KEY = hostKey("verre:question-progress");
const MAX_KEPT = 20;

const entryKey = (threadId: string, requestId: string) => `${threadId}\n${requestId}`;
const askedBy = (questions: readonly Question[]) => JSON.stringify(questions.map(({ id, text }) => [id, text]));

let kept: Map<string, Stored> | undefined;

function entries() {
  if (kept) return kept;
  try {
    kept = new Map(JSON.parse(sessionStorage.getItem(KEY) ?? "[]") as [string, Stored][]);
  } catch {
    kept = new Map();
  }
  return kept;
}

function save() {
  try {
    if (entries().size) sessionStorage.setItem(KEY, JSON.stringify([...entries()]));
    else sessionStorage.removeItem(KEY);
  } catch {
    // Without storage it lasts until the page reloads.
  }
}

export function questionProgress(threadId: string, requestId: string, questions: readonly Question[]): QuestionProgress | null {
  const stored = entries().get(entryKey(threadId, requestId));
  return stored?.asked === askedBy(questions) ? stored : null;
}

export function keepQuestionProgress(threadId: string, requestId: string, questions: readonly Question[], progress: QuestionProgress) {
  const key = entryKey(threadId, requestId);
  const all = entries();
  all.delete(key);
  all.set(key, { ...progress, asked: askedBy(questions) });
  for (const oldest of all.keys()) {
    if (all.size <= MAX_KEPT) break;
    all.delete(oldest);
  }
  save();
}

export function forgetQuestionProgress(threadId: string, requestId: string) {
  if (entries().delete(entryKey(threadId, requestId))) save();
}
