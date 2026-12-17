import { describe, expect, it } from "vitest";
import type { Question } from "~/api/types";
import {
  buildQuestionAnswers,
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

  it("keeps choices and custom text together for multi-select questions and deduplicates matching text", () => {
    const one = selectQuestionChoice(requiredMulti, undefined, "/auth/*");
    const withText = setQuestionFreeText(requiredMulti, one, "/webhooks/*");
    const two = selectQuestionChoice(requiredMulti, withText, "/search");
    expect(resolveQuestionAnswer(requiredMulti, two)).toEqual(["/auth/*", "/search", "/webhooks/*"]);

    const duplicateText = setQuestionFreeText(requiredMulti, two, "/search");
    expect(resolveQuestionAnswer(requiredMulti, duplicateText)).toEqual(["/auth/*", "/search"]);

    const toggledOff = selectQuestionChoice(requiredMulti, two, "/auth/*");
    expect(resolveQuestionAnswer(requiredMulti, toggledOff)).toEqual(["/search", "/webhooks/*"]);
  });

  it("lets optional single-select choices be deselected while keeping required choices selected", () => {
    const pickedRequired = selectQuestionChoice(requiredSingle, undefined, "Redis");
    expect(selectQuestionChoice(requiredSingle, pickedRequired, "Redis")).toEqual({
      selected: ["Redis"],
      freeText: "",
    });

    const pickedOptional = selectQuestionChoice(optionalSingle, undefined, "staging");
    expect(pickedOptional).toEqual({ selected: ["staging"], freeText: "" });
    const cleared = selectQuestionChoice(optionalSingle, pickedOptional, "staging");
    expect(cleared).toEqual({ selected: [], freeText: "" });
    expect(resolveQuestionAnswer(optionalSingle, cleared)).toBeNull();
    expect(buildQuestionAnswers([optionalSingle], { q1: cleared })).toEqual({});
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

    const onlyQ1Typed = {
      q1: setQuestionFreeText(optionalSingle, undefined, "canary"),
    };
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
