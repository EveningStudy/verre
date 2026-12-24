import { ArrowUpIcon, ChevronRightIcon, FileIcon, FolderIcon, FolderOpenIcon, HardDriveIcon } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { client } from "~/api/client";
import type { FsListResult } from "~/api/bindings/FsListResult";
import { useT } from "~/i18n";
import { pickSystemFolder, useDesktopChrome } from "~/lib/desktopChrome";
import { cn } from "~/lib/utils";
import { useIsLocalDesktop } from "~/state/store";
import { errorMessage, toast } from "~/state/toast";
import { Button } from "./ui/button";
import { Dialog, DialogPopup, DialogTitle } from "./ui/overlay";
import { Input, Spinner } from "./ui/primitives";

export function FolderBrowser({ open, onOpenChange, onChoose }: { open: boolean; onOpenChange: (open: boolean) => void; onChoose: (path: string) => void }) {
  const t = useT();
  const local = useIsLocalDesktop();
  const { chrome } = useDesktopChrome();
  const [listing, setListing] = useState<FsListResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [typed, setTyped] = useState("");
  const latest = useRef(0);

  /** Shows a folder. Resolves to null when it cannot be read or something else was asked for since. */
  const show = async (path: string | undefined) => {
    const id = ++latest.current;
    setLoading(true);
    try {
      const result = await client().request("fs.list", path === undefined ? {} : { path });
      if (id !== latest.current) return null;
      setListing(result);
      setTyped(result.path);
      return result;
    } catch (error) {
      if (id === latest.current) toast.error(errorMessage(error));
      return null;
    } finally {
      if (id === latest.current) setLoading(false);
    }
  };

  useEffect(() => {
    if (!open) return;
    void show(listing?.path);
    return () => {
      latest.current += 1;
    };
  }, [open]);

  /** The path field is what the user sees as the choice, so a typed path is opened before it is chosen. */
  const choose = async () => {
    const folder = listing?.path === typed ? listing : await show(typed.trim());
    if (!folder?.path) return;
    onChoose(folder.path);
    onOpenChange(false);
  };

  const atRoots = listing?.path === "";
  const canSystemPick = local && chrome !== "web";

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogPopup className="max-w-xl" position="top">
        <div className="flex items-center px-5 pt-5 pe-12">
          <DialogTitle>{t("folder.title")}</DialogTitle>
        </div>
        <form
          className="flex items-center gap-2 px-5 pt-4"
          onSubmit={(event) => {
            event.preventDefault();
            void show(typed.trim());
          }}
        >
          <Button
            size="icon-sm"
            variant="outline"
            aria-label={t("folder.up")}
            disabled={listing?.parent === null || listing?.parent === undefined}
            onClick={() => listing?.parent !== null && listing?.parent !== undefined && void show(listing.parent)}
          >
            <ArrowUpIcon />
          </Button>
          <Input
            aria-label={t("folder.path")}
            value={typed}
            placeholder={t("folder.drives")}
            onChange={(event) => setTyped(event.target.value)}
            className="font-mono text-xs sm:text-xs"
          />
        </form>
        <div className="mx-5 mt-3 h-80 overflow-y-auto rounded-lg border bg-background/50 p-1">
          {loading ? (
            <div className="flex h-full items-center justify-center">
              <Spinner className="text-muted-foreground" />
            </div>
          ) : listing && listing.entries.length === 0 ? (
            <div className="flex h-full items-center justify-center text-sm text-muted-foreground">{t("folder.empty")}</div>
          ) : (
            listing?.entries.map((entry) => (
              <button
                key={entry.path}
                type="button"
                disabled={!entry.isDir}
                onClick={() => void show(entry.path)}
                className={cn(
                  "flex h-8 w-full items-center gap-2 rounded-md px-2 text-left text-sm",
                  entry.isDir ? "hover:bg-accent" : "cursor-default text-muted-foreground/70",
                )}
              >
                {atRoots ? (
                  <HardDriveIcon className="size-4 shrink-0 text-muted-foreground" />
                ) : entry.isDir ? (
                  <FolderIcon className="size-4 shrink-0 text-muted-foreground" />
                ) : (
                  <FileIcon className="size-4 shrink-0 text-muted-foreground/60" />
                )}
                <span className="min-w-0 flex-1 truncate">{entry.name}</span>
                {entry.isDir ? <ChevronRightIcon className="size-3.5 shrink-0 text-muted-foreground/70" /> : null}
              </button>
            ))
          )}
        </div>
        <div className="mt-4 flex items-center justify-between gap-2 rounded-b-2xl border-t bg-muted/60 px-5 py-3">
          <div>
            {canSystemPick ? (
              <Button
                variant="ghost"
                size="sm"
                type="button"
                onClick={async () => {
                  const chosen = await pickSystemFolder(listing && !atRoots ? listing.path : undefined);
                  if (chosen) {
                    onChoose(chosen);
                    onOpenChange(false);
                  }
                }}
              >
                <FolderOpenIcon />
                {t("folder.systemPicker")}
              </Button>
            ) : null}
          </div>
          <div className="flex items-center gap-2">
            <Button variant="ghost" onClick={() => onOpenChange(false)}>
              {t("common.cancel")}
            </Button>
            <Button
              disabled={loading || !typed.trim()}
              onClick={() => void choose()}
            >
              {t("folder.choose")}
            </Button>
          </div>
        </div>
      </DialogPopup>
    </Dialog>
  );
}
