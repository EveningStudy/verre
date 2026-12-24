import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { AgentSettings } from "~/api/types";
import { useAgentDraft } from "./agentDraft";

const container = vi.hoisted(() => {
  const node = { nodeType: 1, nodeName: "DIV", tagName: "DIV", addEventListener: () => undefined };
  const document = { nodeType: 9, addEventListener: () => undefined, activeElement: null };
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true, document, window: globalThis, HTMLIFrameElement: class {} });
  return Object.assign(node, { ownerDocument: document }) as unknown as Element;
});

const saved: AgentSettings = { enabled: true, binaryPath: null, extraArgs: ["--one"], env: { KEY: "value" } };
let draft: ReturnType<typeof useAgentDraft>;
let root: ReturnType<typeof createRoot>;

function Card({ settings }: { settings: AgentSettings }) {
  draft = useAgentDraft(settings);
  return null;
}
/** Settings always arrive as a new object, whatever changed in them. */
const receive = (settings: AgentSettings) => act(() => root.render(<Card settings={structuredClone(settings)} />));

beforeEach(() => {
  root = createRoot(container);
  receive(saved);
});
afterEach(() => act(() => root.unmount()));

it("keeps unsaved edits when settings are replaced without changing them", () => {
  act(() => {
    draft.setBinary("/opt/agent");
    draft.setArgs("--one\n--two");
    draft.setEnv("KEY=value\nTOKEN=typed");
  });
  receive(saved);
  receive({ ...saved, enabled: false });
  expect(draft).toMatchObject({ binary: "/opt/agent", args: "--one\n--two", env: "KEY=value\nTOKEN=typed" });
});

it("shows what was saved, and only replaces the field that changed", () => {
  act(() => {
    draft.setArgs("--one\n\n --two");
    draft.setEnv("KEY=typed");
  });
  receive({ ...saved, extraArgs: ["--one", "--two"] });
  expect(draft).toMatchObject({ binary: "", args: "--one\n--two", env: "KEY=typed" });
});
