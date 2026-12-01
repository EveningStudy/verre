import { create } from "zustand";
import { RpcFailure } from "~/api/protocol";

export interface ToastAction {
  label: string;
  onClick: () => void;
}

export interface Toast {
  id: number;
  kind: "error" | "info" | "success";
  text: string;
  action?: ToastAction;
}

export const useToasts = create<{ toasts: Toast[] }>(() => ({ toasts: [] }));

let nextId = 1;

function push(kind: Toast["kind"], text: string, action?: ToastAction) {
  if (kind === "error" && !action && useToasts.getState().toasts.some((toast) => toast.kind === kind && toast.text === text)) return;
  const id = nextId++;
  useToasts.setState((state) => ({ toasts: [...state.toasts.slice(-3), { id, kind, text, action }] }));
  setTimeout(() => dismiss(id), action ? 5500 : kind === "error" ? 6000 : 3000);
}

export function dismiss(id: number) {
  useToasts.setState((state) => ({ toasts: state.toasts.filter((toast) => toast.id !== id) }));
}

export const toast = {
  error: (text: string, action?: ToastAction) => push("error", text, action),
  info: (text: string, action?: ToastAction) => push("info", text, action),
  success: (text: string, action?: ToastAction) => push("success", text, action),
};

export function errorMessage(error: unknown) {
  if (error instanceof RpcFailure) return error.message;
  if (error instanceof Error) return error.message;
  return String(error);
}
