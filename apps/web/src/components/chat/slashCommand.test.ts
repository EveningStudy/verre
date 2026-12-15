import { describe, expect, it } from "vitest";
import { unlistedCommand } from "./slashCommand";

const commands = [{ name: "compact", description: null, inputHint: null }];

describe("unlistedCommand", () => {
  it("names a command the agent did not report", () => {
    expect(unlistedCommand("/research the bug", commands)).toBe("research");
    expect(unlistedCommand("  /plugins:list", commands)).toBe("plugins:list");
    expect(unlistedCommand("/anything", [])).toBe("anything");
  });

  it("only treats exact text-only native commands as actions", () => {
    const native = [{ ...commands[0]!, native: true }, { name: "review", native: true, inputHint: "[instructions]", description: null }];
    expect(unlistedCommand(" /compact ", native)).toBeNull();
    expect(unlistedCommand("/Compact", native)).toBe("Compact");
    expect(unlistedCommand("/compact now", native)).toBe("compact");
    expect(unlistedCommand("/review this", native)).toBeNull();
    expect(unlistedCommand("/review", native, 1)).toBe("review");
  });

  it("stays quiet for reported commands, paths and ordinary text", () => {
    expect(unlistedCommand("/compact", commands)).toBeNull();
    expect(unlistedCommand("/Compact now", commands)).toBeNull();
    expect(unlistedCommand("/usr/bin/env is missing", commands)).toBeNull();
    expect(unlistedCommand("see /compact", commands)).toBeNull();
    expect(unlistedCommand("/", commands)).toBeNull();
    expect(unlistedCommand("/2024 plans", commands)).toBeNull();
  });
});
