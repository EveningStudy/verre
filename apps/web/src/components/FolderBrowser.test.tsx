import { act, isValidElement, type ReactElement, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FolderBrowser } from "./FolderBrowser";
import { Button } from "./ui/button";
import { Input } from "./ui/primitives";

const { container, popup, request, error } = vi.hoisted(() => {
  const document = { nodeType: 9, addEventListener: () => undefined, activeElement: null };
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true, document, window: globalThis, HTMLIFrameElement: class {} });
  const node = { nodeType: 1, nodeName: "DIV", tagName: "DIV", addEventListener: () => undefined, ownerDocument: document };
  return { container: node as unknown as Element, popup: { children: null as ReactNode }, request: vi.fn(), error: vi.fn() };
});
vi.mock("~/api/client", () => ({ client: () => ({ request }) }));
vi.mock("~/state/store", () => ({ useIsLocalDesktop: () => false }));
vi.mock("~/state/toast", () => ({ toast: { error }, errorMessage: (failure: Error) => failure.message }));
vi.mock("~/lib/desktopChrome", () => ({ useDesktopChrome: () => ({ chrome: "web" }), pickSystemFolder: vi.fn() }));
vi.mock("~/i18n", () => ({ useT: () => (key: string) => key }));
vi.mock("./ui/overlay", () => ({
  Dialog: ({ children }: { children: ReactNode }) => children,
  DialogTitle: () => null,
  // The content is inspected as elements, so no DOM is needed.
  DialogPopup: ({ children }: { children: ReactNode }) => {
    popup.children = children;
    return null;
  },
}));

type Props = { children?: ReactNode; onClick?: () => void; onChange?: (event: unknown) => void; disabled?: boolean; value?: string };
function find(node: ReactNode, type: unknown, label?: string): ReactElement<Props> | null {
  if (Array.isArray(node)) {
    for (const child of node) {
      const found = find(child, type, label);
      if (found) return found;
    }
    return null;
  }
  if (!isValidElement<Props>(node)) return null;
  if (node.type === type && (!label || node.props.children === label)) return node;
  return find(node.props.children, type, label);
}
const field = () => find(popup.children, Input)!.props;
const select = () => find(popup.children, Button, "folder.choose")!.props;
const type = (value: string) => act(async () => field().onChange!({ target: { value } }));
const press = () => act(async () => select().onClick!());

const folders = ["/home", "/work/app"];
const onChoose = vi.fn();
const onOpenChange = vi.fn();
let root: ReturnType<typeof createRoot>;
const draw = (open: boolean) =>
  act(async () => root.render(<FolderBrowser open={open} onOpenChange={onOpenChange} onChoose={onChoose} />));

beforeEach(async () => {
  vi.clearAllMocks();
  request.mockImplementation(async (_: string, { path = "/home" }: { path?: string }) => {
    if (!folders.includes(path)) throw new Error("not found");
    return { path, parent: "/", entries: [] };
  });
  root = createRoot(container);
  await draw(true);
});
afterEach(() => act(() => root.unmount()));

it("selects the folder that is shown", async () => {
  expect(field().value).toBe("/home");
  await press();
  expect(onChoose.mock.calls).toEqual([["/home"]]);
  expect(onOpenChange).toHaveBeenCalledWith(false);
});

it("selects a typed path that was not opened first", async () => {
  await type(" /work/app ");
  await press();
  expect(onChoose.mock.calls).toEqual([["/work/app"]]);
});

it("selects nothing when the typed path cannot be opened, and tries again when asked", async () => {
  await type("/work/new");
  await press();
  expect(error).toHaveBeenCalledWith("not found");
  expect(onChoose).not.toHaveBeenCalled();
  expect(field().value).toBe("/work/new");
  expect(select().disabled).toBe(false);
  folders.push("/work/new");
  await press();
  expect(onChoose.mock.calls).toEqual([["/work/new"]]);
});

it("selects nothing once the dialog is closed", async () => {
  let answer = (_: unknown) => undefined as void;
  request.mockImplementationOnce(() => new Promise((resolve) => (answer = resolve)));
  await type("/work/app");
  await press();
  await draw(false);
  await act(async () => answer({ path: "/work/app", parent: "/work", entries: [] }));
  expect(onChoose).not.toHaveBeenCalled();
});
