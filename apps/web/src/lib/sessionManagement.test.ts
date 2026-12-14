import { describe, expect, it } from "vitest";
import type { AgentInfo, SessionManagement } from "~/api/types";
import { managementOf, resumeCommand } from "./sessionManagement";

const manage = (resume?: string[]): SessionManagement => ({
  rename: true,
  delete: true,
  archive: false,
  autoTitle: false,
  ...(resume ? { resumeCommand: resume } : {}),
});

describe("resumeCommand", () => {
  it("puts the session ID where the agent's command expects it", () => {
    expect(resumeCommand(manage(["codex", "resume", "{id}"]), "019a7f3e-0000")).toBe("codex resume 019a7f3e-0000");
    expect(resumeCommand(manage(["kiro-cli", "chat", "--resume-id", "{id}"]), "abc")).toBe("kiro-cli chat --resume-id abc");
  });

  it("quotes an ID a shell would split or expand", () => {
    expect(resumeCommand(manage(["agy", "--conversation", "{id}"]), "a b$c")).toBe('agy --conversation "a b\\$c"');
  });

  it("has nothing to offer without a command or an ID", () => {
    expect(resumeCommand(manage(), "abc")).toBeNull();
    expect(resumeCommand(manage(["codex", "resume", "{id}"]), "")).toBeNull();
  });
});

describe("managementOf", () => {
  it("falls back to nothing for an agent that is not listed", () => {
    const agents = [{ id: "codex", capabilities: { sessionManagement: manage() } }] as unknown as AgentInfo[];
    expect(managementOf(agents, "codex").delete).toBe(true);
    expect(managementOf(agents, "claude")).toEqual({ rename: false, delete: false, archive: false, autoTitle: false });
  });
});
