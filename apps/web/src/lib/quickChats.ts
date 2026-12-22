import type { AppInfo, Project } from "~/api/types";
import { normalizePathKey as normalize } from "~/lib/format";

const QUICK_CHAT_PATHS = [
  /(?:^|[\\/])Documents[\\/]Codex[\\/]\d{4}-\d{2}-\d{2}(?:[\\/]|$)/i,
  /(?:^|[\\/])\.codex[\\/]worktrees[\\/]/i,
  // `scratch-workspaces` in Claude Desktop's data folder: Claude, Claude-3p or Claude-Data/<profile>.
  /(?:^|[\\/])Claude(?:[- ][^\\/]+)?[\\/](?:[^\\/]+[\\/])?scratch-workspaces[\\/]/i,
  /(?:^|[\\/])\.(?:verre|vetro)[\\/]scratch(?:[\\/]|$)/i,
];

/** Folders an agent's desktop app or Verre creates for a one-off quick chat, and the home folder
 * agents fall back to when no project was chosen. */
function isQuickChatPath(path: string | null, app?: Pick<AppInfo, "quickChatDirs" | "homeDir"> | null) {
  if (!path || !path.trim()) return true;
  if (QUICK_CHAT_PATHS.some((pattern) => pattern.test(path))) return true;
  if (app && normalize(path) === normalize(app.homeDir)) return true;
  const clean = (value: string) => value.replace(/^\\\\\?\\/, "").replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  const target = clean(path);
  return (app?.quickChatDirs ?? []).some((dir) => {
    const root = clean(dir);
    return target === root || target.startsWith(`${root}/`);
  });
}

/** Threads in quick chat folders are listed flat under Quick chats instead of as one-thread
 * projects, unless the user pinned, hid or added that folder, which keeps it a project. */
export function isQuickChatFolder(
  path: string | null,
  projects: readonly Pick<Project, "path" | "pinned" | "hidden" | "added">[],
  app?: Pick<AppInfo, "quickChatDirs" | "homeDir"> | null,
) {
  if (!isQuickChatPath(path, app)) return false;
  const key = normalize(path);
  return !projects.some((project) => (project.pinned || project.hidden || project.added) && normalize(project.path) === key);
}

/** Throwaway checkouts and temp folders: kept out of the main list unless something is happening there. */
export function isScratchOrTempPath(path: string) {
  const p = path.replace(/^\\\\\?\\/, "").replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  const base = p.split("/").at(-1) ?? "";
  if (base.startsWith("tmp.") || base.startsWith("scratch-") || base.startsWith("temp-")) return true;
  return (
    /(^|\/)\.orchestra(\/|$)/.test(p) ||
    /(^|\/)\.(?:verre|vetro)(\/|$)/.test(p) ||
    /(^|\/)temp(\/|$)/.test(p) ||
    /^(\/private)?\/tmp(\/|$)/.test(p) ||
    /^\/var\/folders\//.test(p)
  );
}
