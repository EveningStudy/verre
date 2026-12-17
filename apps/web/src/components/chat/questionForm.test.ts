import { describe, expect, it } from "vitest";
import type { Question } from "~/api/types";
import {
  buildQuestionAnswers,
  hasQuestionInput,
  isQuestionSatisfied,
  resolveQuestionAnswer,
  selectQuestionChoice,
  setQuestionFreeText,
} from "./questionForm";

const requiredSingle: Question = {
  id: "store",
  header: "Store",
  text: "Where should counters live?",
  choices: [
    { label: "In memory", description: "Simple" },
    { label: "Redis", description: "Shared" },
  ],
  multiSelect: false,
  allowFreeText: true,
  required: true,
};

const requiredMulti: Question = {
  id: "routes",
  header: "Routes",
  text: "Which routes need limits?",
  choices: [
    { label: "/auth/*", description: null },
    { label: "/search", description: null },
  ],
  multiSelect: true,
  allowFreeText: true,
  required: true,
};

const optionalSingle: Question = {
  id: "q1",
  header: null,
  text: "Which deploy target should we use?",
  choices: [
    { label: "staging", description: null },
    { label: "production", description: null },
  ],
  multiSelect: false,
  allowFreeText: true,
  required: false,
};

const optionalMulti: Question = {
  id: "q2",
  header: null,
  text: "Which stages should run?",
  choices: [
    { label: "Type checking", description: null },
    { label: "Unit tests", description: null },
  ],
  multiSelect: true,
  allowFreeText: true,
  required: false,
};

const choiceOnly: Question = {
  id: "confirm",
  header: "Confirm",
  text: "Proceed?",
  choices: [
    { label: "true", description: null },
    { label: "false", description: null },
  ],
  multiSelect: false,
  allowFreeText: false,
  required: true,
};

describe("questionForm", () => {
  it("replaces single-select choice with custom text and vice versa", () => {
    const picked = selectQuestionChoice(requiredSingle, undefined, "Redis");
    expect(picked).toEqual({ selected: ["Redis"], freeText: "" });
    expect(resolveQuestionAnswer(requiredSingle, picked)).toEqual(["Redis"]);

    const typed = setQuestionFreeText(requiredSingle, picked, "Postgres");
    expect(typed).toEqual({ selected: [], freeText: "Postgres" });
    expect(resolveQuestionAnswer(requiredSingle, typed)).toEqual(["Postgres"]);

    const repicked = selectQuestionChoice(requiredSingle, typed, "In memory");
    expect(repicked).toEqual({ selected: ["In memory"], freeText: "" });
    expect(resolveQuestionAnswer(requiredSingle, repicked)).toEqual(["In memory"]);
  });

  it("keeps choices and custom text together for multi-select questions", () => {
    const one = selectQuestionChoice(requiredMulti, undefined, "/auth/*");
    const withText = setQuestionFreeText(requiredMulti, one, "/webhooks/*");
    const two = selectQuestionChoice(requiredMulti, withText, "/search");
    expect(resolveQuestionAnswer(requiredMulti, two)).toEqual(["/auth/*", "/search", "/webhooks/*"]);

    const toggledOff = selectQuestionChoice(requiredMulti, two, "/auth/*");
    expect(resolveQuestionAnswer(requiredMulti, toggledOff)).toEqual(["/search", "/webhooks/*"]);
  });

  it("ignores free text when allowFreeText is false", () => {
    const draft = setQuestionFreeText(choiceOnly, undefined, "maybe");
    expect(draft).toEqual({ selected: [], freeText: "" });
    expect(isQuestionSatisfied(choiceOnly, draft)).toBe(false);
    expect(buildQuestionAnswers([choiceOnly], { confirm: draft })).toBeNull();
  });

  it("allows submitting optional AGY-style questions with a choice, custom text, or skipped fields", () => {
    expect(isQuestionSatisfied(optionalSingle, undefined)).toBe(true);
    expect(isQuestionSatisfied(optionalMulti, undefined)).toBe(true);
    expect(hasQuestionInput(optionalSingle, undefined)).toBe(false);

    const onlyQ1Typed = {
      q1: setQuestionFreeText(optionalSingle, undefined, "canary"),
    };
    expect(hasQuestionInput(optionalSingle, onlyQ1Typed.q1)).toBe(true);
    expect(buildQuestionAnswers([optionalSingle, optionalMulti], onlyQ1Typed)).toEqual({
      q1: ["canary"],
    });

    const onlyQ1Choice = {
      q1: selectQuestionChoice(optionalSingle, undefined, "staging"),
    };
    expect(buildQuestionAnswers([optionalSingle, optionalMulti], onlyQ1Choice)).toEqual({
      q1: ["staging"],
    });

    const bothSkipped = buildQuestionAnswers([optionalSingle, optionalMulti], {});
    expect(bothSkipped).toEqual({});
  });

  it("blocks submission until all required questions are answered", () => {
    const partial = {
      store: selectQuestionChoice(requiredSingle, undefined, "Redis"),
    };
    expect(buildQuestionAnswers([requiredSingle, requiredMulti], partial)).toBeNull();

    const complete = {
      ...partial,
      routes: setQuestionFreeText(requiredMulti, undefined, "/api/*"),
    };
    expect(buildQuestionAnswers([requiredSingle, requiredMulti], complete)).toEqual({
      store: ["Redis"],
      routes: ["/api/*"],
    });
  });

  it("treats whitespace-only custom text as unanswered for required questions", () => {
    const blank = setQuestionFreeText(requiredSingle, undefined, "   ");
    expect(resolveQuestionAnswer(requiredSingle, blank)).toBeNull();
    expect(isQuestionSatisfied(requiredSingle, blank)).toBe(false);
    expect(buildQuestionAnswers([requiredSingle], { store: blank })).toBeNull();
  });
});
