import { describe, expect, it } from "vitest";
import { unlistedCommand } from "./slashCommand";

const commands = [{ name: "compact", description: null, inputHint: null }];

describe("unlistedCommand", () => {
  it("names a command the agent did not report", () => {
    expect(unlistedCommand("/research the bug", commands)).toBe("research");
    expect(unlistedCommand("  /plugins:list", commands)).toBe("plugins:list");
    expect(unlistedCommand("/anything", [])).toBe("anything");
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
