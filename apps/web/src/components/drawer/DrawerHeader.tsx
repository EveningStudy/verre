import type * as React from "react";
import { cn } from "~/lib/utils";
import { useHeaderChromeClass, useWindowDragProps } from "../WindowChrome";

/** Top bar of a right drawer. It shares the window's title strip, so it keeps clear of the window's
 * own buttons and moves the window from its empty parts. It is also a size container whose width
 * excludes the room kept for those buttons: children use `@max-[…]` variants to give way in a
 * narrow drawer instead of running under them. */
export function DrawerHeader({ className, children }: { className?: string; children: React.ReactNode }) {
  const drag = useWindowDragProps();
  const chromeClass = useHeaderChromeClass("drawer");
  return (
    <div {...drag} className={cn("@container flex h-(--workspace-topbar-height) shrink-0 items-center gap-2 border-b ps-4 pe-2", className, chromeClass)}>
      {children}
    </div>
  );
}
