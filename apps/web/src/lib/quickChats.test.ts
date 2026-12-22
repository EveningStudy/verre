import { describe, expect, it } from "vitest";
import { isQuickChatFolder } from "./quickChats";

describe("isQuickChatFolder", () => {
  it.each([
    "C:\\Users\\a\\AppData\\Local\\Claude-Data\\claude-pzs8sxrjxfjjc\\scratch-workspaces\\id\\id\\scratch-2026-11-05-4d04d9",
    "C:\\Users\\a\\AppData\\Roaming\\Claude\\scratch-workspaces\\id\\id\\scratch-2026-11-05-4d04d9",
    "/Users/a/Library/Application Support/Claude/scratch-workspaces/id/id/scratch-2026-11-05-4d04d9",
    "/Users/a/Library/Application Support/Claude-3p/scratch-workspaces/id/id/scratch-2026-11-05-4d04d9",
    "/home/a/.config/Claude/scratch-workspaces/id/id/scratch-2026-11-05-4d04d9",
  ])("lists %s under quick chats", (path) => {
    expect(isQuickChatFolder(path, [])).toBe(true);
  });

  it.each(["/home/a/Claude/app", "/home/a/dev/scratch-workspaces/app", "/home/a/myclaude/scratch-workspaces/app"])("keeps %s a project", (path) => {
    expect(isQuickChatFolder(path, [])).toBe(false);
  });
});
